//! Reachable tag descriptions based on commit ancestry.
use std::cmp::Reverse;
use std::collections::{BinaryHeap, HashMap, HashSet};
use std::hash::{BuildHasherDefault, Hasher};

/// Fast deterministic hasher for `u32` commit-graph positions.
#[derive(Default)]
struct PosHasher(u64);

impl Hasher for PosHasher {
    #[inline]
    fn finish(&self) -> u64 {
        self.0
    }

    #[inline]
    fn write(&mut self, bytes: &[u8]) {
        for &b in bytes {
            self.0 = self.0.wrapping_mul(0x9e37_79b9_7f4a_7c15) ^ u64::from(b);
        }
    }

    #[inline]
    fn write_u32(&mut self, i: u32) {
        self.0 = u64::from(i).wrapping_mul(0x9e37_79b9_7f4a_7c15);
    }
}

type PosMap<V> = HashMap<u32, V, BuildHasherDefault<PosHasher>>;

use crate::history_filter::LogGraph;
use crate::inspection::InspectionObjects;
use crate::log_show::Person;
use crate::rev_list::QueryWalk;
use crate::store::commit_graph::{BitSet, WalkGraph};
use crate::store::glob;
use crate::store::odb::{ObjectDatabase, ReadSession};
use crate::{BStr, Error, GraphLimits, ObjectId, ObjectKind, Repository};

#[derive(Default)]
pub struct DescribeOptions<'a> {
    pub tags: bool,
    pub all: bool,
    pub first_parent: bool,
    pub always: bool,
    pub exact_match: bool,
    pub candidates: Option<usize>,
    pub broken: Option<&'a [u8]>,
    pub long: bool,
    pub abbrev: Option<usize>,
    pub dirty: Option<&'a [u8]>,
    pub patterns: &'a [&'a BStr],
    pub exclude: &'a [&'a BStr],
}

struct Tag {
    name: Vec<u8>,
    date: Option<i64>,
    priority: u8,
    renamed: bool,
    packed: Option<crate::store::refs::Reference>,
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
struct TagSetKey {
    tags: bool,
    patterns: Vec<Vec<u8>>,
    exclude: Vec<Vec<u8>>,
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
struct DescribeCacheKey {
    tag_set: TagSetKey,
    abbrev: Option<usize>,
    commit: ObjectId,
}

struct TagSet {
    tags: HashMap<ObjectId, Tag>,
    distances: HashMap<ObjectId, Option<(ObjectId, usize)>>,
}

impl TagSet {
    /// A single untagged child adds exactly one to every candidate's
    /// distance. Reuse that suffix across the listing, including negative
    /// results. A merge needs its own frontier and candidate ordering.
    fn nearest(
        &mut self,
        walk: &mut QueryWalk,
        mut id: ObjectId,
    ) -> Result<Option<(&Tag, usize)>, Error> {
        let mut chain = Vec::new();
        let mut seen = HashSet::new();
        let mut found = loop {
            if let Some(&answer) = self.distances.get(&id) {
                break answer;
            }
            if self.tags.contains_key(&id) {
                break Some((id, 0));
            }
            if !seen.insert(id) {
                return Err(Error::GraphCycle);
            }
            #[cfg(test)]
            tests::record_work(1);
            match walk.node(id)?.parents.as_slice() {
                [] => break None,
                [parent] => {
                    chain.push(id);
                    id = *parent;
                }
                _ => break nearest_tag(walk, id, &self.tags, 10)?,
            }
        };
        self.distances.insert(id, found);
        for child in chain.into_iter().rev() {
            found = found.map(|(target, distance)| (target, distance + 1));
            self.distances.insert(child, found);
        }
        Ok(found.map(|(target, distance)| (&self.tags[&target], distance)))
    }
}

/// Reusable describe state across multiple commits in one ref-format listing.
/// Caches collected tag maps per `(tags, match, exclude)` set, reuses a single
/// commit-graph walk, and memoizes formatted descriptions per commit.
#[derive(Default)]
pub(crate) struct DescribeCache {
    walk: Option<QueryWalk>,
    tag_sets: HashMap<TagSetKey, TagSet>,
    results: HashMap<DescribeCacheKey, Option<Vec<u8>>>,
}

/// Reuse one abbreviation view and one tag cache for a pretty listing.
pub struct PrettyDescribe<'a> {
    repo: &'a Repository,
    cache: DescribeCache,
    abbreviations: crate::log_show::Abbreviations,
}

impl<'a> PrettyDescribe<'a> {
    pub fn new(repo: &'a Repository) -> Result<Self, Error> {
        Ok(Self {
            repo,
            cache: DescribeCache::default(),
            abbreviations: repo.abbreviations(None)?,
        })
    }

    /// Expand a pretty-format describe atom for a commit in this listing.
    pub fn pretty(
        &mut self,
        commit: ObjectId,
        options: &crate::ref_format::DescribeAtom,
    ) -> Result<Vec<u8>, Error> {
        Ok(self
            .cache
            .describe_commit(self.repo, commit, options, |id, length| {
                self.abbreviations.abbreviate_to(id, length)
            })?
            .unwrap_or_default())
    }
}

impl DescribeCache {
    pub(crate) fn describe_commit<F>(
        &mut self,
        repo: &Repository,
        commit: ObjectId,
        options: &crate::ref_format::DescribeAtom,
        mut abbreviate: F,
    ) -> Result<Option<Vec<u8>>, Error>
    where
        F: FnMut(ObjectId, Option<usize>) -> Result<String, Error>,
    {
        let tag_key = TagSetKey {
            tags: options.tags,
            patterns: options.patterns.clone(),
            exclude: options.exclude.clone(),
        };
        let cache_key = DescribeCacheKey {
            tag_set: tag_key.clone(),
            abbrev: options.abbrev,
            commit,
        };
        if let Some(cached) = self.results.get(&cache_key) {
            return Ok(cached.clone());
        }
        let set = match self.tag_sets.entry(tag_key) {
            std::collections::hash_map::Entry::Occupied(set) => set.into_mut(),
            std::collections::hash_map::Entry::Vacant(slot) => {
                let patterns: Vec<_> = options.patterns.iter().map(BStr::new).collect();
                let exclude: Vec<_> = options.exclude.iter().map(BStr::new).collect();
                slot.insert(TagSet {
                    tags: collect_tags(
                        repo,
                        &mut ReadSession::new(repo.inner.object_database()?),
                        false,
                        options.tags,
                        &patterns,
                        &exclude,
                        false,
                        None,
                    )?,
                    distances: HashMap::new(),
                })
            }
        };
        let candidate = if let Some(tag) = set.tags.get(&commit) {
            Some((tag, 0usize))
        } else if set.tags.is_empty() {
            None
        } else {
            if self.walk.is_none() {
                self.walk = Some(QueryWalk::new(repo, GraphLimits::default())?);
            }
            let walk = self.walk.as_mut().ok_or(Error::PeelLimit)?;
            set.nearest(walk, commit)?
        };
        let formatted = match candidate {
            Some((tag, distance)) => {
                let mut name = tag.name.clone();
                if tag.renamed || distance != 0 && options.abbrev != Some(0) {
                    let short = if options.abbrev == Some(0) {
                        commit.to_string()
                    } else {
                        abbreviate(commit, options.abbrev)?
                    };
                    name.extend_from_slice(format!("-{distance}-g{short}").as_bytes());
                }
                Some(name)
            }
            None => None,
        };
        self.results.insert(cache_key, formatted.clone());
        Ok(formatted)
    }
}

#[allow(clippy::too_many_arguments)]
fn collect_tags(
    repo: &Repository,
    reader: &mut ReadSession<ObjectDatabase>,
    all: bool,
    include_lightweight: bool,
    patterns: &[&BStr],
    exclude: &[&BStr],
    defer: bool,
    graph: Option<&WalkGraph>,
) -> Result<HashMap<ObjectId, Tag>, Error> {
    let references = repo
        .inner
        .query_refs(|name| all || name.starts_with(b"refs/tags/"), true)?;
    // Match on ref names before deciding whether every relevant target
    // is packed. An unrelated lightweight tag need not force eager peeling.
    let mut pattern_budget = glob::budget();
    let mut selected = Vec::new();
    for reference in references {
        let pattern_name = reference
            .name
            .strip_prefix(b"refs/tags/")
            .or_else(|| reference.name.strip_prefix(b"refs/heads/"))
            .or_else(|| reference.name.strip_prefix(b"refs/remotes/"));
        let mut matches = |patterns: &[&BStr]| -> Result<bool, Error> {
            let Some(name) = pattern_name else {
                return Ok(false);
            };
            for pattern in patterns {
                pattern_budget = pattern_budget
                    .checked_sub(pattern.len().saturating_mul(name.len() + 1))
                    .ok_or(crate::store::Error::Limit("describe tag matching"))?;
                if glob::wild(pattern, name, false, false) {
                    return Ok(true);
                }
            }
            Ok(false)
        };
        if (!patterns.is_empty() && !matches(patterns)?) || matches(exclude)? {
            continue;
        }
        selected.push(reference);
    }
    let references = selected;
    // With packed peeled IDs (or lightweight tags whose target commit is
    // already indexed in a validated commit-graph), distance depends only on
    // commit identities. Only ties, unindexed refs, and the winning tag need
    // tagger/name object reads.
    let can_defer_all = references.iter().all(|r| r.peeled.is_some());
    let can_defer_with_graph = include_lightweight && graph.is_some();
    if defer
        && !all
        && (can_defer_all || can_defer_with_graph)
        && !reader.database().has_replacements()
    {
        let mut candidates = HashMap::<ObjectId, Tag>::new();
        let mut ties = Vec::new();
        let mut eager = Vec::new();
        for reference in references {
            let (target, priority) = if let Some(peeled) = reference.peeled {
                (peeled, 2u8)
            } else if let Some(g) = graph
                && g.position(reference.oid).is_some()
            {
                (reference.oid, 1u8)
            } else {
                eager.push(reference);
                continue;
            };
            match candidates.entry(target.into()) {
                std::collections::hash_map::Entry::Vacant(slot) => {
                    slot.insert(Tag {
                        name: Vec::new(),
                        date: None,
                        priority,
                        renamed: false,
                        packed: Some(reference),
                    });
                }
                std::collections::hash_map::Entry::Occupied(mut slot) => {
                    if let Some(first) = slot.get_mut().packed.take() {
                        ties.push(first);
                    }
                    ties.push(reference);
                }
            }
        }
        candidates.retain(|_, tag| tag.packed.is_some());
        if !eager.is_empty() {
            for (target, tag) in read_tags(reader, all, include_lightweight, eager)? {
                match candidates.entry(target) {
                    std::collections::hash_map::Entry::Vacant(slot) => {
                        slot.insert(tag);
                    }
                    std::collections::hash_map::Entry::Occupied(mut slot) => {
                        if let Some(first) = slot.get_mut().packed.take() {
                            ties.push(first);
                        }
                        if (tag.priority, tag.date) > (slot.get().priority, slot.get().date) {
                            slot.insert(tag);
                        }
                    }
                }
            }
        }
        if !ties.is_empty() {
            for (target, tag) in read_tags(reader, all, include_lightweight, ties)? {
                match candidates.entry(target) {
                    std::collections::hash_map::Entry::Vacant(slot) => {
                        slot.insert(tag);
                    }
                    std::collections::hash_map::Entry::Occupied(mut slot)
                        if slot.get().packed.is_some()
                            || (tag.priority, tag.date)
                                > (slot.get().priority, slot.get().date) =>
                    {
                        slot.insert(tag);
                    }
                    _ => {}
                }
            }
        }
        return Ok(candidates);
    }
    read_tags(reader, all, include_lightweight, references)
}

fn read_tags(
    reader: &mut ReadSession<ObjectDatabase>,
    all: bool,
    include_lightweight: bool,
    references: Vec<crate::store::refs::Reference>,
) -> Result<HashMap<ObjectId, Tag>, Error> {
    let mut tags = HashMap::<ObjectId, Tag>::new();

    for reference in references {
        let tag = reference.name.strip_prefix(b"refs/tags/");
        let name = if all {
            reference
                .name
                .strip_prefix(b"refs/")
                .unwrap_or(&reference.name)
        } else {
            tag.unwrap_or(&reference.name)
        };
        let raw = reader.read(reference.oid)?;
        let (name, date, priority, target) =
            if tag.is_some() && raw.kind == ObjectKind::Tag.kernel() {
                let mut embedded = tag.unwrap_or_default();
                let mut date = i64::MIN;
                for line in raw
                    .data
                    .split(|&byte| byte == b'\n')
                    .take_while(|line| !line.is_empty())
                {
                    if let Some(value) = line.strip_prefix(b"tag ") {
                        embedded = value;
                    }
                    if let Some(tagger) = line.strip_prefix(b"tagger ") {
                        date = Person::parse(tagger)?.seconds;
                    }
                }
                let (target, object) = reader.peel(reference.oid, None)?;
                if object.kind != ObjectKind::Commit.kernel() {
                    continue;
                }
                (embedded, Some(date), 2, target)
            } else if raw.kind == ObjectKind::Commit.kernel() {
                if tag.is_some() && (include_lightweight || all) {
                    (name, None, 1, reference.oid)
                } else if all {
                    (name, None, 0, reference.oid)
                } else {
                    continue;
                }
            } else if raw.kind == ObjectKind::Tag.kernel() && all {
                let (target, object) = reader.peel(reference.oid, None)?;
                if object.kind != ObjectKind::Commit.kernel() {
                    continue;
                }
                (name, None, 0, target)
            } else {
                continue;
            };
        let renamed = priority == 2 && Some(name) != tag;
        let name = if all && priority == 2 {
            [b"tags/".as_slice(), name].concat()
        } else {
            name.to_vec()
        };
        let candidate = Tag {
            name,
            date,
            priority,
            renamed,
            packed: None,
        };
        let entry = tags.entry(target.into());
        match entry {
            std::collections::hash_map::Entry::Vacant(entry) => {
                entry.insert(candidate);
            }
            std::collections::hash_map::Entry::Occupied(mut entry)
                if (priority, date) > (entry.get().priority, entry.get().date) =>
            {
                entry.insert(candidate);
            }
            _ => {}
        }
    }
    Ok(tags)
}

impl DescribeOptions<'_> {
    pub fn validate_length(&self) -> Result<(), Error> {
        if self.long && self.abbrev == Some(0) {
            return Err(Error::Other(Box::new(crate::rev_list::RevisionError(
                "options '--long' and '--abbrev=0' cannot be used together".into(),
            ))));
        }
        Ok(())
    }
}

#[derive(Default)]
struct DebugTrace {
    finished_at: Option<ObjectId>,
    gave_up_at: Option<ObjectId>,
    traversed: usize,
    candidates: Vec<(ObjectId, usize)>,
}

impl Repository {
    pub fn describe(
        &self,
        revision: Option<&BStr>,
        options: &DescribeOptions<'_>,
    ) -> Result<Vec<u8>, Error> {
        if let Some(value) = self.try_describe(revision, options)? {
            return Ok(value);
        }
        self.describe_failure(options, "No tag can describe this commit")
    }

    /// Describe a commit while also collecting Git-compatible `--debug`
    /// diagnostic lines (written by the CLI to stderr).
    pub fn describe_with_debug(
        &self,
        revision: Option<&BStr>,
        options: &DescribeOptions<'_>,
    ) -> Result<(Vec<u8>, Vec<u8>), Error> {
        let mut debug = Vec::new();
        if let Some(value) = self.try_describe_inner(revision, options, Some(&mut debug))? {
            return Ok((value, debug));
        }
        self.describe_failure(options, "No tag can describe this commit")
    }

    fn describe_failure<T>(
        &self,
        options: &DescribeOptions<'_>,
        message: &'static str,
    ) -> Result<T, Error> {
        // Git checks for names (including lightweight tags) before it
        // rejects a dirty/broken mark on an explicit commit.
        let message = if !options.always
            && collect_tags(
                self,
                &mut ReadSession::new(self.inner.object_database()?),
                options.all,
                true,
                options.patterns,
                options.exclude,
                false,
                None,
            )?
            .is_empty()
        {
            "No names found, cannot describe anything."
        } else {
            message
        };
        Err(Error::Other(Box::new(crate::rev_list::RevisionError(
            message.into(),
        ))))
    }

    pub(crate) fn try_describe(
        &self,
        revision: Option<&BStr>,
        options: &DescribeOptions<'_>,
    ) -> Result<Option<Vec<u8>>, Error> {
        self.try_describe_inner(revision, options, None)
    }

    fn try_describe_inner(
        &self,
        revision: Option<&BStr>,
        options: &DescribeOptions<'_>,
        mut debug_out: Option<&mut Vec<u8>>,
    ) -> Result<Option<Vec<u8>>, Error> {
        options.validate_length()?;
        if revision.is_some() {
            if options.dirty.is_some() {
                return self.describe_failure(
                    options,
                    "option '--dirty' and commit-ishes cannot be used together",
                );
            }
            if options.broken.is_some() {
                return self.describe_failure(
                    options,
                    "option '--broken' and commit-ishes cannot be used together",
                );
            }
        }
        // Share the catalog used to peel the requested commit, the tag
        // candidates and the winning tag. A new reader for each phase
        // would parse the same pack index several times.
        let revision = revision.unwrap_or(BStr::new(b"HEAD"));
        if let Some(buf) = debug_out.as_deref_mut() {
            buf.extend_from_slice(b"describe ");
            buf.extend_from_slice(revision.as_ref());
            buf.push(b'\n');
        }
        let refs = if revision.split(|&b| matches!(b, b'^' | b'~')).next() == Some(b"HEAD") {
            self.inner.head_view()?
        } else {
            self.inner.lookup_view()?
        };
        let mut reader = ReadSession::new(self.inner.object_database()?);
        let id = self
            .resolve_commit_with_refs(revision, &refs, &mut reader)?
            .into();
        let common = self.common_anchor()?;
        let can_use_graph = self.config_bool("core.commitgraph")? != Some(false)
            && !self.has_history_overrides(&common, GraphLimits::default())?
            && !reader.database().has_replacements();
        let opened_graph = if can_use_graph {
            WalkGraph::open_query(&common.sub(b"objects")?, self.object_hash(), &[])?
        } else {
            None
        };
        let tags = collect_tags(
            self,
            &mut reader,
            options.all,
            options.tags,
            options.patterns,
            options.exclude,
            true,
            opened_graph.as_ref(),
        )?;
        let limit = options.candidates.unwrap_or(10).min(26);
        let exact = options.exact_match || limit == 0;
        let mut trace = debug_out.as_ref().map(|_| DebugTrace::default());
        let candidate = if tags.contains_key(&id) {
            Some((id, 0))
        } else {
            if let Some(buf) = debug_out.as_deref_mut() {
                buf.extend_from_slice(b"No exact match on refs or tags, searching to describe\n");
            }
            if exact || tags.is_empty() {
                None
            } else if options.first_parent {
                let mut walk = QueryWalk::new(self, GraphLimits::default())?;
                let mut next = Some(id);
                let mut found = None;
                let mut last_seen = id;
                let mut traversed = 0usize;
                for distance in 0..=GraphLimits::default().max_commits {
                    let Some(current) = next else {
                        break;
                    };
                    last_seen = current;
                    traversed += 1;
                    if tags.contains_key(&current) {
                        found = Some((current, distance));
                        break;
                    }
                    next = walk.node(current)?.parents.first().copied();
                }
                if let Some(t) = trace.as_mut() {
                    t.traversed = traversed;
                    t.finished_at = Some(last_seen);
                    if let Some(pair) = found {
                        t.candidates.push(pair);
                    }
                }
                found
            } else {
                self.describe_distance(
                    &mut reader,
                    &common,
                    opened_graph.as_ref(),
                    id,
                    &tags,
                    limit,
                    trace.as_mut(),
                )?
            }
        };
        if let (Some(buf), Some(trace)) = (debug_out, trace)
            && !trace.candidates.is_empty()
        {
            if trace.gave_up_at.is_none()
                && let Some(end) = trace.finished_at
            {
                buf.extend_from_slice(format!("finished search at {end}\n").as_bytes());
            }
            let mut sorted = trace.candidates;
            sorted.sort_by_key(|&(_, dist)| dist);
            for (target, dist) in sorted {
                let tag = &tags[&target];
                let loaded;
                let tag = if let Some(reference) = &tag.packed {
                    loaded = read_tags(
                        &mut reader,
                        options.all,
                        options.tags,
                        vec![reference.clone()],
                    )?;
                    loaded
                        .get(&target)
                        .ok_or(crate::store::Error::Malformed("packed reference peeled ID"))?
                } else {
                    tag
                };
                let kind = match tag.priority {
                    2 => "annotated",
                    1 => "lightweight",
                    _ => "head",
                };
                buf.extend_from_slice(format!(" {kind:<11} {dist:>10} ").as_bytes());
                buf.extend_from_slice(&tag.name);
                buf.push(b'\n');
            }
            buf.extend_from_slice(format!("traversed {} commits\n", trace.traversed).as_bytes());
            if let Some(gave_up) = trace.gave_up_at {
                buf.extend_from_slice(
                    format!("found {limit} tags; gave up search at {gave_up}\n").as_bytes(),
                );
            }
        }

        let mut result = match candidate {
            Some((target, distance)) => {
                let tag = &tags[&target];
                let loaded;
                let tag = if let Some(reference) = &tag.packed {
                    loaded = read_tags(&mut reader, false, options.tags, vec![reference.clone()])?;
                    loaded
                        .get(&target)
                        .ok_or(crate::store::Error::Malformed("packed reference peeled ID"))?
                } else {
                    tag
                };
                let mut name = tag.name.clone();
                if tag.renamed || (options.long || distance != 0) && options.abbrev != Some(0) {
                    let short = if options.abbrev == Some(0) {
                        id.to_string()
                    } else {
                        self.abbreviate_to(id, options.abbrev)?
                    };
                    name.extend_from_slice(format!("-{distance}-g{short}").as_bytes());
                }
                name
            }
            None if options.always && !exact => {
                if options.abbrev == Some(0) {
                    id.to_string().into_bytes()
                } else {
                    self.abbreviate_to(id, options.abbrev)?.into_bytes()
                }
            }
            None => return Ok(None),
        };
        if options.dirty.is_some() || options.broken.is_some() {
            match self.describe_dirty(id) {
                Ok(false) => {}
                Ok(true) => result.extend_from_slice(options.dirty.unwrap_or(b"-dirty")),
                Err(error) => match options.broken {
                    Some(mark) => result.extend_from_slice(mark),
                    None => return Err(error),
                },
            }
        }
        Ok(Some(result))
    }
    /// Use positions immediately for a covered tip. A short object search
    /// can still avoid admitting a long suffix above a stale graph.
    #[allow(clippy::too_many_arguments)]
    fn describe_distance(
        &self,
        reader: &mut ReadSession<ObjectDatabase>,
        common: &crate::fsx::Anchor,
        opened_graph: Option<&WalkGraph>,
        id: ObjectId,
        tags: &HashMap<ObjectId, Tag>,
        limit: usize,
        mut trace: Option<&mut DebugTrace>,
    ) -> Result<Option<(ObjectId, usize)>, Error> {
        let mut walk: Option<QueryWalk> = None;
        if let Some(rows) = opened_graph
            && let Some(result) = rows.run_query(|_| -> Result<_, Error> {
                // Even a tiny graph can have a long unindexed suffix.
                // Try the same bounded search before admitting that suffix.
                if rows.position(id.oid()).is_none() {
                    let w = match &mut walk {
                        Some(w) => w,
                        None => walk.insert(QueryWalk::new(self, GraphLimits::default())?),
                    };
                    if let Some(found) =
                        nearest_objects(w, id, tags, limit, 256, trace.as_deref_mut())?
                    {
                        return Ok(Some(Some(found)));
                    }
                }
                let (graph, tip) = if let Some(pos) = rows.position(id.oid()) {
                    let object = reader.read(id.oid())?;
                    if object.kind != ObjectKind::Commit.kernel()
                        || !crate::rev_list::row_matches(
                            rows,
                            self.object_hash(),
                            pos,
                            &object.data,
                        )?
                    {
                        return Ok(None);
                    }
                    (LogGraph::new(rows), pos)
                } else {
                    let mut objects = InspectionObjects::new(self, common)?;
                    let Some(start) = LogGraph::checked_tip(rows, id, &mut objects)? else {
                        return Ok(None);
                    };
                    start
                };
                // For small tag sets, translate names once up front so
                // single-tag walks and unreachable-floor pruning fire
                // immediately. For larger sets (up to 32k tags, e.g.
                // linux.git's ~1k tags), check `graph.id(pos)` for the
                // first 64 visited commits so nearby tags stay O(1), then
                // translate sorted tag OIDs once into a BitSet + floor to
                // avoid tens of thousands of scattered OIDL reads.
                const EAGER_TAG_LIMIT: usize = 256;
                const ADAPTIVE_TAG_LIMIT: usize = 32_768;
                const ADAPTIVE_SWITCH_AT: usize = 64;
                let translate_tags = |graph: &LogGraph<'_>| -> Result<(BitSet, u64, usize), Error> {
                    let mut sorted: Vec<ObjectId> = tags.keys().copied().collect();
                    sorted.sort_unstable();
                    let mut bits = BitSet::with_bits(graph.len());
                    let mut floor = u64::MAX;
                    let mut count = 0usize;
                    for tag in sorted {
                        if let Some(pos) = graph.position(tag) {
                            floor = floor.min(graph.rank(pos)?);
                            if bits.insert(pos) {
                                count += 1;
                            }
                        }
                    }
                    Ok((bits, floor, count))
                };
                if tags.len() <= EAGER_TAG_LIMIT {
                    let (positions, floor, count) = translate_tags(&graph)?;
                    if count == 0 || graph.rank(tip)? < floor {
                        crate::store::bump_graph_pruned_edges(1);
                        return Ok(Some(None));
                    }
                    // Entry objects were checked above, and the selected
                    // tag is peeled during collection or on return (ADR 0002).
                    if tags.len() == 1
                        && (tip as usize) < rows.len()
                        && let Some(target) = positions.set_positions().first().copied()
                    {
                        return Ok(Some(
                            single_tag_distance(rows, tip, target, floor, trace.as_deref_mut())
                                .map(|distance| (graph.id(target), distance)),
                        ));
                    }
                    let found = nearest_in_graph(
                        &graph,
                        tip,
                        tags,
                        Some((positions, floor)),
                        0,
                        limit,
                        trace.as_deref_mut(),
                    )?;
                    return Ok(Some(found.map(|(pos, distance)| (graph.id(pos), distance))));
                }
                let adaptive_at = if tags.len() <= ADAPTIVE_TAG_LIMIT {
                    ADAPTIVE_SWITCH_AT
                } else {
                    0
                };
                let found = nearest_in_graph(
                    &graph,
                    tip,
                    tags,
                    None,
                    adaptive_at,
                    limit,
                    trace.as_deref_mut(),
                )?;
                Ok(Some(found.map(|(pos, distance)| (graph.id(pos), distance))))
            })??
        {
            return Ok(result);
        }
        let w = match &mut walk {
            Some(w) => w,
            None => walk.insert(QueryWalk::new(self, GraphLimits::default())?),
        };
        nearest_tag_trace(w, id, tags, limit, trace)
    }

    fn describe_dirty(&self, id: ObjectId) -> Result<bool, Error> {
        self.inspection_execution_policy()?;
        let worktree = self.worktree_anchor()?;
        let common = self.common_anchor()?;
        let index = self.index_entries()?;
        let head = self.tree_entries_at(&common, id)?;
        if index.iter().any(|entry| entry.stage != 0)
            || !crate::status::staged_changes(&head, &index).is_empty()
        {
            return Ok(true);
        }
        let mut reader =
            crate::diff::WorktreeRead::new(self, &worktree, &common, &index, std::iter::empty())?;
        for entry in index.iter().filter(|entry| entry.mode != 0o160000) {
            if reader.change(entry)?.is_some() {
                return Ok(true);
            }
        }
        if index.iter().any(|entry| entry.mode == 0o160000) {
            return Ok(self
                .submodule_status(false)?
                .iter()
                .any(|row| row.state == crate::submodule::SubmoduleState::Different));
        }
        Ok(false)
    }
}

/// With a single name, there is no candidate ordering or mask to
/// maintain. A queued position is either still counted or reached from
/// the tag. Do not repaint a popped row retroactively under clock skew.
fn single_tag_distance(
    rows: &WalkGraph,
    tip: u32,
    target: u32,
    floor: u64,
    trace: Option<&mut DebugTrace>,
) -> Option<usize> {
    if rows.level(tip).saturating_sub(rows.level(target)) >= 400 {
        rows.promote_wide_non_path();
    }
    let mut seen = BitSet::with_bits(rows.len());
    let mut done = BitSet::with_bits(rows.len());
    let mut covered = BitSet::with_bits(rows.len());
    seen.insert(tip);
    let mut pending = BinaryHeap::from([(rows.time(tip), Reverse(0usize), tip, true)]);
    let mut sequence = 0;
    let mut possible = 1;
    let mut outstanding = 1;
    let mut found = false;
    let mut distance = 0;
    let mut traversed = 0usize;
    while let Some((_, _, pos, eligible)) = pending.pop() {
        crate::store::bump_graph_visited_nodes();
        traversed += 1;
        done.insert(pos);
        let is_tag = pos == target;
        let painted = covered.contains(pos);
        if !painted {
            outstanding -= 1;
            distance += usize::from(!is_tag);
        }
        found |= is_tag;
        if is_tag && outstanding == 0 {
            if let Some(t) = trace {
                t.traversed = traversed;
                t.finished_at = Some(rows.id(pos).into());
                t.candidates.push((rows.id(target).into(), distance));
            }
            return Some(distance);
        }
        possible -= usize::from(eligible);
        for &parent in rows.parents(pos).iter() {
            if seen.insert(parent) {
                let (rank, time) = rows.rank_and_time(parent);
                let eligible = !found && rank >= floor;
                possible += usize::from(eligible);
                sequence += 1;
                pending.push((time, Reverse(sequence), parent, eligible));
                outstanding += 1;
            }
            if (is_tag || painted) && !done.contains(parent) && covered.insert(parent) {
                outstanding -= 1;
            }
        }
        if found && outstanding == 0 {
            if let Some(t) = trace {
                t.traversed = traversed;
                t.finished_at = Some(rows.id(pos).into());
                t.candidates.push((rows.id(target).into(), distance));
            }
            return Some(distance);
        }
        if !found && possible == 0 {
            crate::store::bump_graph_pruned_edges(pending.len());
            return None;
        }
        // Like the general walk, start the distance-only phase behind
        // the other queued rows of the same timestamp.
        if is_tag && let Some((time, _, pos, eligible)) = pending.pop() {
            sequence += 1;
            pending.push((time, Reverse(sequence), pos, eligible));
        }
    }
    None
}

/// Graph-position specialized nearest-tag search using a dense `BitSet` for
/// `seen` and fast `u32` hashing for `ancestors`, plus adaptive one-time
/// sorted-OID tag translation into a `BitSet` after `adaptive_at` commits so
/// deep walks avoid tens of thousands of scattered `OIDL` reads.
fn nearest_in_graph(
    graph: &LogGraph<'_>,
    tip: u32,
    tags: &HashMap<ObjectId, Tag>,
    mut translated: Option<(BitSet, u64)>,
    adaptive_at: usize,
    limit: usize,
    mut trace: Option<&mut DebugTrace>,
) -> Result<Option<(u32, usize)>, Error> {
    let tip_eligible = match &translated {
        Some((_, floor)) => graph.rank(tip)? >= *floor,
        None => true,
    };
    let mut pending = BinaryHeap::from([(graph.time(tip), Reverse(0usize), tip, tip_eligible)]);
    let mut possible = usize::from(tip_eligible);
    let mut sequence = 0usize;
    let mut seen = BitSet::with_bits(graph.len());
    seen.insert(tip);
    let mut processed = 0usize;
    let mut frontier = [0usize; 32];
    let mut ancestors = PosMap::<u32>::default();
    ancestors.insert(tip, 0);
    let mut candidates = Vec::<(u32, usize)>::new();
    let mut winner = None;
    let mut last_pos = tip;
    let mut gave_up_pos = None;
    let tag_count = tags.len();

    while let Some((time, _, id, eligible)) = pending.pop() {
        if possible == 0 && candidates.is_empty() {
            crate::store::bump_graph_pruned_edges(pending.len() + 1);
            return Ok(None);
        }
        if winner.is_none() && tag_count != 0 && candidates.len() == tag_count {
            winner = candidates
                .iter()
                .enumerate()
                .min_by_key(|(_, (_, covered))| Reverse(*covered))
                .map(|(index, _)| index);
            sequence += 1;
            pending.push((time, Reverse(sequence), id, eligible));
            continue;
        }
        possible -= usize::from(eligible);
        processed += 1;
        last_pos = id;
        #[cfg(test)]
        tests::record_work(1);

        // If a large tag set did not terminate within `adaptive_at` commits,
        // translate all tag OIDs in sorted OIDL order once into a BitSet.
        if translated.is_none() && adaptive_at != 0 && processed == adaptive_at && winner.is_none()
        {
            let mut sorted: Vec<ObjectId> = tags.keys().copied().collect();
            sorted.sort_unstable();
            let mut bits = BitSet::with_bits(graph.len());
            let mut count = 0usize;
            for tag in sorted {
                if let Some(pos) = graph.position(tag)
                    && bits.insert(pos)
                {
                    count += 1;
                }
            }
            if count == 0 && candidates.is_empty() {
                crate::store::bump_graph_pruned_edges(pending.len() + 1);
                return Ok(None);
            }
            // Unrestricted large tag sets typically reach back to the root
            // release, so skip validating ranks on all tag commits.
            translated = Some((bits, 0));
        }

        let mut mask = ancestors.remove(&id).unwrap_or_default();
        for (index, count) in frontier[..candidates.len()].iter_mut().enumerate() {
            *count -= usize::from(mask & (1 << index) != 0);
        }
        let is_named = if winner.is_none() && eligible {
            match &translated {
                Some((bits, _)) => bits.contains(id),
                None => tags.contains_key(&graph.id(id)),
            }
        } else {
            false
        };
        if is_named {
            if candidates.len() == limit {
                gave_up_pos = Some(id);
                winner = candidates
                    .iter()
                    .enumerate()
                    .min_by_key(|(_, (_, covered))| Reverse(*covered))
                    .map(|(index, _)| index);
            } else {
                mask |= 1 << candidates.len();
                candidates.push((id, 0));
            }
        }
        for (index, (_, covered)) in candidates.iter_mut().enumerate() {
            #[cfg(test)]
            tests::record_work(1);
            *covered += usize::from(mask & (1 << index) != 0);
        }
        crate::store::bump_graph_visited_nodes();
        for &parent in graph.parents(id).iter() {
            #[cfg(test)]
            tests::record_work(1);
            if seen.insert(parent) {
                sequence += 1;
                let p_eligible = match &translated {
                    Some((_, floor)) => graph.rank(parent)? >= *floor,
                    None => true,
                };
                possible += usize::from(p_eligible);
                pending.push((graph.time(parent), Reverse(sequence), parent, p_eligible));
                ancestors.insert(parent, 0);
            }
            if let Some(bits) = ancestors.get_mut(&parent) {
                let added = mask & !*bits;
                if added != 0 {
                    for (index, count) in frontier[..candidates.len()].iter_mut().enumerate() {
                        *count += usize::from(added & (1 << index) != 0);
                    }
                    *bits |= mask;
                }
            }
        }
        if let Some(best) = winner.or_else(|| {
            candidates
                .iter()
                .enumerate()
                .min_by_key(|(_, (_, covered))| Reverse(*covered))
                .map(|(index, _)| index)
        }) && frontier[best] == pending.len()
        {
            if let Some(t) = trace.as_deref_mut() {
                t.traversed = processed;
                t.finished_at = Some(graph.id(last_pos));
                t.gave_up_at = gave_up_pos.map(|p| graph.id(p));
                t.candidates = candidates
                    .iter()
                    .map(|&(pos, covered)| (graph.id(pos), processed - covered))
                    .collect();
            }
            let (tag, covered) = candidates[best];
            return Ok(Some((tag, processed - covered)));
        }
    }
    if let Some(t) = trace {
        t.traversed = processed;
        t.finished_at = Some(graph.id(last_pos));
        t.gave_up_at = gave_up_pos.map(|p| graph.id(p));
        t.candidates = candidates
            .iter()
            .map(|&(pos, covered)| (graph.id(pos), processed - covered))
            .collect();
    }
    if let Some(winner) = winner {
        let (tag, covered) = candidates[winner];
        return Ok(Some((tag, processed - covered)));
    }
    Ok(candidates
        .into_iter()
        .map(|(tag, covered)| (tag, processed - covered))
        .min_by_key(|(_, distance)| *distance))
}

fn nearest_tag(
    walk: &mut QueryWalk,
    id: ObjectId,
    tags: &HashMap<ObjectId, Tag>,
    limit: usize,
) -> Result<Option<(ObjectId, usize)>, Error> {
    nearest_objects(walk, id, tags, limit, usize::MAX, None)
}

fn nearest_tag_trace(
    walk: &mut QueryWalk,
    id: ObjectId,
    tags: &HashMap<ObjectId, Tag>,
    limit: usize,
    trace: Option<&mut DebugTrace>,
) -> Result<Option<(ObjectId, usize)>, Error> {
    nearest_objects(walk, id, tags, limit, usize::MAX, trace)
}

fn nearest_objects(
    walk: &mut QueryWalk,
    id: ObjectId,
    tags: &HashMap<ObjectId, Tag>,
    limit: usize,
    budget: usize,
    trace: Option<&mut DebugTrace>,
) -> Result<Option<(ObjectId, usize)>, Error> {
    nearest_in(
        id,
        |key| tags.contains_key(&key),
        tags.len(),
        limit,
        |key, parents| {
            let node = walk.node(key)?;
            if let Some(out) = parents {
                out.extend_from_slice(&node.parents);
            }
            Ok((node.time, true))
        },
        budget,
        trace,
    )
}

fn nearest_in(
    id: ObjectId,
    named: impl Fn(ObjectId) -> bool,
    tag_count: usize,
    limit: usize,
    mut read: impl FnMut(ObjectId, Option<&mut Vec<ObjectId>>) -> Result<(i64, bool), Error>,
    budget: usize,
    mut trace: Option<&mut DebugTrace>,
) -> Result<Option<(ObjectId, usize)>, Error> {
    let (time, eligible) = read(id, None)?;
    let mut pending = BinaryHeap::from([(time, Reverse(0usize), id, eligible)]);
    let mut possible = usize::from(eligible);
    let mut sequence = 0usize;
    let mut seen = HashSet::from([id]);
    let mut processed = 0usize;
    // Number of pending commits reached from each candidate. Once the
    // leader covers the entire frontier, all remaining ancestors contribute
    // zero to its distance and no competitor can overtake it.
    let mut frontier = [0usize; 32];
    let mut ancestors = HashMap::<ObjectId, u32>::new();
    let mut candidates = Vec::<(ObjectId, usize)>::new();
    let mut winner = None;
    let mut last_id = id;
    let mut gave_up_id = None;
    let mut parents = Vec::new();
    // Carry the candidate bits to parents as commits are visited in date
    // order. With clock skew, a shared parent may have been visited before
    // its candidate was discovered. That visit contributes to the distance.
    while let Some((time, _, id, eligible)) = pending.pop() {
        // Keep date ordering even on skewed merges. Older side branches
        // still contribute to the winning distance. Only a wholly ineligible
        // frontier with no candidate yet permits a negative answer.
        if possible == 0 && candidates.is_empty() {
            crate::store::bump_graph_pruned_edges(pending.len() + 1);
            return Ok(None);
        }
        // Git 2.56 ends the candidate search once all names have been
        // found. The next row starts the distance-only walk, behind other
        // queued rows of the same date. A tagged branch can then reach a
        // shared ancestor before that ancestor contributes to its distance.
        if winner.is_none() && tag_count != 0 && candidates.len() == tag_count {
            winner = candidates
                .iter()
                .enumerate()
                .min_by_key(|(_, (_, covered))| Reverse(*covered))
                .map(|(index, _)| index);
            sequence += 1;
            pending.push((time, Reverse(sequence), id, eligible));
            continue;
        }
        possible -= usize::from(eligible);
        if processed == budget {
            return Ok(None);
        }
        processed += 1;
        last_id = id;
        #[cfg(test)]
        tests::record_work(1);
        let mut mask = ancestors.remove(&id).unwrap_or_default();
        for (index, count) in frontier[..candidates.len()].iter_mut().enumerate() {
            *count -= usize::from(mask & (1 << index) != 0);
        }
        if winner.is_none() && eligible && named(id) {
            if candidates.len() == limit {
                gave_up_id = Some(id);
                // Rank candidates at the cutoff. Further visits finish the
                // winner's distance without giving it a different rank.
                winner = candidates
                    .iter()
                    .enumerate()
                    .min_by_key(|(_, (_, covered))| std::cmp::Reverse(*covered))
                    .map(|(index, _)| index);
            } else {
                mask |= 1 << candidates.len();
                candidates.push((id, 0));
            }
        }
        for (index, (_, covered)) in candidates.iter_mut().enumerate() {
            #[cfg(test)]
            tests::record_work(1);
            *covered += usize::from(mask & (1 << index) != 0);
        }
        read(id, Some(&mut parents))?;
        for parent in parents.drain(..) {
            #[cfg(test)]
            tests::record_work(1);
            if seen.insert(parent) {
                sequence += 1;
                let (time, eligible) = read(parent, None)?;
                possible += usize::from(eligible);
                pending.push((time, Reverse(sequence), parent, eligible));
                ancestors.insert(parent, 0);
            }
            if let Some(bits) = ancestors.get_mut(&parent) {
                let added = mask & !*bits;
                for (index, count) in frontier[..candidates.len()].iter_mut().enumerate() {
                    *count += usize::from(added & (1 << index) != 0);
                }
                *bits |= mask;
            }
        }
        if let Some(best) = winner.or_else(|| {
            candidates
                .iter()
                .enumerate()
                .min_by_key(|(_, (_, covered))| Reverse(*covered))
                .map(|(index, _)| index)
        }) && frontier[best] == pending.len()
        {
            if let Some(t) = trace.as_deref_mut() {
                t.traversed = processed;
                t.finished_at = Some(last_id);
                t.gave_up_at = gave_up_id;
                t.candidates = candidates
                    .iter()
                    .map(|&(cid, covered)| (cid, processed - covered))
                    .collect();
            }
            let (tag, covered) = candidates[best];
            return Ok(Some((tag, processed - covered)));
        }
    }
    if let Some(t) = trace {
        t.traversed = processed;
        t.finished_at = Some(last_id);
        t.gave_up_at = gave_up_id;
        t.candidates = candidates
            .iter()
            .map(|&(cid, covered)| (cid, processed - covered))
            .collect();
    }
    if let Some(winner) = winner {
        let (tag, covered) = candidates[winner];
        return Ok(Some((tag, processed - covered)));
    }
    Ok(candidates
        .into_iter()
        .map(|(tag, covered)| (tag, processed - covered))
        .min_by_key(|(_, distance)| *distance))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::rev_list::merge_chain;
    use std::cell::Cell;

    thread_local! {
        static WORK: Cell<usize> = const { Cell::new(0) };
    }

    pub(super) fn record_work(units: usize) {
        WORK.set(WORK.get() + units);
    }

    #[test]
    fn sparse_describe_listing_bounds_total_parent_visits() -> Result<(), Box<dyn std::error::Error>>
    {
        let root = tempfile::tempdir()?;
        let (repo, ids) = crate::rev_list::test_chain(root.path(), 256, false)?;
        std::fs::create_dir_all(root.path().join(".git/refs/tags"))?;
        std::fs::write(
            root.path().join(".git/refs/tags/base"),
            format!("{}\n", ids[0]),
        )?;
        let atom = crate::ref_format::parse_describe(Some("tags,abbrev=8"))?;
        let mut counts = Vec::new();
        for n in [64, 128, 256] {
            let mut cache = PrettyDescribe::new(&repo)?;
            WORK.set(0);
            for (i, &id) in ids[..n].iter().enumerate().rev() {
                let expected = if i == 0 {
                    "base".to_string()
                } else {
                    format!("base-{i}-g{}", &id.to_string()[..8])
                };
                assert_eq!(cache.pretty(id, &atom)?, expected.as_bytes());
            }
            counts.push(WORK.get());
        }
        eprintln!("sparse describe 64/128/256: {counts:?}");
        for (n, work) in [64, 128, 256].into_iter().zip(counts) {
            assert!((n - 1..=4 * n).contains(&work), "{n}: {work}");
        }
        Ok(())
    }

    #[test]
    fn describe_candidate_and_parent_work_is_linear_with_dense_tags()
    -> Result<(), Box<dyn std::error::Error>> {
        let root = tempfile::tempdir()?;
        let (repo, ids) = merge_chain(root.path(), 1000)?;
        let mut tags = HashMap::new();
        let mut previous = None;
        for (i, id) in ids.into_iter().enumerate() {
            let size = i + 1;
            if matches!(size, 250 | 500 | 1000) {
                let mut walk = QueryWalk::new(&repo, GraphLimits::default())?;
                WORK.set(0);
                let (tag, distance) =
                    nearest_tag(&mut walk, id, &tags, 10)?.ok_or("missing nearest tag")?;
                assert_eq!(tags[&tag].name, format!("tag-{}", size - 1).as_bytes());
                assert_eq!(distance, 1);
                assert!(walk.nodes.len() <= 4, "walked past a dense tag frontier");
                let work = WORK.get();
                eprintln!("{size} commits used {work} tag-walk operations");
                assert!(work <= 13 * size, "{size} commits used {work} operations");
                if let Some(old) = previous {
                    assert!(
                        work <= 3 * old,
                        "2x commits used {old} -> {work} operations"
                    );
                }
                previous = Some(work);
            }
            tags.insert(
                id,
                Tag {
                    name: format!("tag-{size}").into_bytes(),
                    date: None,
                    priority: 1,
                    renamed: false,
                    packed: None,
                },
            );
        }
        Ok(())
    }
}
