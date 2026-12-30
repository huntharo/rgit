//! Reachable tag descriptions based on commit ancestry.
use std::cmp::Reverse;
use std::collections::{BinaryHeap, HashMap, HashSet};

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

fn collect_tags(
    repo: &Repository,
    reader: &mut ReadSession<ObjectDatabase>,
    all: bool,
    include_lightweight: bool,
    patterns: &[&BStr],
    exclude: &[&BStr],
    defer: bool,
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
    // With a complete set of packed peeled IDs, distance depends only on
    // commit identities. Only ties and the winner need tagger/name data.
    // Any loose or lightweight entry could tie after peeling.
    if defer
        && !all
        && references.iter().all(|r| r.peeled.is_some())
        && !repo.inner.object_database()?.has_replacements()
    {
        let mut candidates = HashMap::<ObjectId, Tag>::new();
        let mut ties = Vec::new();
        for reference in references {
            let Some(target) = reference.peeled else {
                continue;
            };
            match candidates.entry(target.into()) {
                std::collections::hash_map::Entry::Vacant(slot) => {
                    slot.insert(Tag {
                        name: Vec::new(),
                        date: None,
                        priority: 2,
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
        if !ties.is_empty() {
            candidates.extend(read_tags(reader, all, include_lightweight, ties)?);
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
        let (name, date, priority) = if tag.is_some() && raw.kind == ObjectKind::Tag.kernel() {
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
            (embedded, Some(date), 2)
        } else if tag.is_some() && (include_lightweight || all) {
            (name, None, 1)
        } else if all {
            (name, None, 0)
        } else {
            continue;
        };
        let (target, object) = reader.peel(reference.oid, None)?;
        if object.kind != ObjectKind::Commit.kernel() {
            continue;
        }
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
        let refs = if revision.split(|&b| matches!(b, b'^' | b'~')).next() == Some(b"HEAD") {
            self.inner.head_view()?
        } else {
            self.inner.lookup_view()?
        };
        let mut reader = ReadSession::new(self.inner.object_database()?);
        let id = self
            .resolve_commit_with_refs(revision, &refs, &mut reader)?
            .into();
        let tags = collect_tags(
            self,
            &mut reader,
            options.all,
            options.tags,
            options.patterns,
            options.exclude,
            true,
        )?;
        let limit = options.candidates.unwrap_or(10).min(26);
        let exact = options.exact_match || limit == 0;
        let candidate = if tags.contains_key(&id) {
            Some((id, 0))
        } else if exact || tags.is_empty() {
            None
        } else if options.first_parent {
            let mut walk = QueryWalk::new(self, GraphLimits::default())?;
            let mut next = Some(id);
            let mut found = None;
            for distance in 0..=GraphLimits::default().max_commits {
                let Some(current) = next else {
                    break;
                };
                if tags.contains_key(&current) {
                    found = Some((current, distance));
                    break;
                }
                next = walk.node(current)?.parents.first().copied();
            }
            found
        } else {
            self.describe_distance(&mut reader, id, &tags, limit)?
        };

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
    fn describe_distance(
        &self,
        reader: &mut ReadSession<ObjectDatabase>,
        id: ObjectId,
        tags: &HashMap<ObjectId, Tag>,
        limit: usize,
    ) -> Result<Option<(ObjectId, usize)>, Error> {
        let mut walk: Option<QueryWalk> = None;
        let common = self.common_anchor()?;
        let can_use_graph = self.config_bool("core.commitgraph")? != Some(false)
            && !self.has_history_overrides(&common, GraphLimits::default())?
            && !reader.database().has_replacements();
        if can_use_graph {
            let objects = common.sub(b"objects")?;
            if let Some(result) = WalkGraph::with_query(
                &objects,
                self.object_hash(),
                &[],
                |rows, _| -> Result<_, Error> {
                    // Even a tiny graph can have a long unindexed suffix.
                    // Try the same bounded search before admitting that suffix.
                    if rows.position(id.oid()).is_none() {
                        let w = match &mut walk {
                            Some(w) => w,
                            None => walk.insert(QueryWalk::new(self, GraphLimits::default())?),
                        };
                        if let Some(found) = nearest_objects(w, id, tags, limit, 256)? {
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
                        let mut objects = InspectionObjects::new(self, &common)?;
                        let Some(start) = LogGraph::checked_tip(rows, id, &mut objects)? else {
                            return Ok(None);
                        };
                        start
                    };
                    // For selective matches, translate names once. A name
                    // outside this closed ancestry cannot be reached. Avoid
                    // random graph probes for the unrestricted tag set.
                    let selective = tags.len() <= 256;
                    let mut positions = HashSet::new();
                    let mut floor = u64::MAX;
                    if selective {
                        for &tag in tags.keys() {
                            if let Some(pos) = graph.position(tag) {
                                floor = floor.min(graph.rank(pos)?);
                                positions.insert(pos);
                            }
                        }
                        if positions.is_empty() || graph.rank(tip)? < floor {
                            crate::store::bump_graph_pruned_edges(1);
                            return Ok(Some(None));
                        }
                    }
                    // Entry objects were checked above, and the selected
                    // tag is peeled during collection or on return (ADR 0002).
                    if tags.len() == 1
                        && (tip as usize) < rows.len()
                        && let Some(&target) = positions.iter().next()
                    {
                        return Ok(Some(
                            single_tag_distance(rows, tip, target, floor)
                                .map(|distance| (graph.id(target), distance)),
                        ));
                    }
                    let found = nearest_in(
                        tip,
                        |pos| {
                            if selective {
                                positions.contains(&pos)
                            } else {
                                tags.contains_key(&graph.id(pos))
                            }
                        },
                        tags.len(),
                        limit,
                        |pos, parents| {
                            if let Some(out) = parents {
                                crate::store::bump_graph_visited_nodes();
                                out.extend_from_slice(&graph.parents(pos));
                            }
                            Ok((graph.time(pos), !selective || graph.rank(pos)? >= floor))
                        },
                        usize::MAX,
                    )?;
                    Ok(Some(found.map(|(pos, distance)| (graph.id(pos), distance))))
                },
            )? && let Some(result) = result?
            {
                return Ok(result);
            }
        }
        let w = match &mut walk {
            Some(w) => w,
            None => walk.insert(QueryWalk::new(self, GraphLimits::default())?),
        };
        nearest_tag(w, id, tags, limit)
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
fn single_tag_distance(rows: &WalkGraph, tip: u32, target: u32, floor: u64) -> Option<usize> {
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
    while let Some((_, _, pos, eligible)) = pending.pop() {
        crate::store::bump_graph_visited_nodes();
        done.insert(pos);
        let is_tag = pos == target;
        let painted = covered.contains(pos);
        if !painted {
            outstanding -= 1;
            distance += usize::from(!is_tag);
        }
        found |= is_tag;
        if is_tag && outstanding == 0 {
            return Some(distance);
        }
        possible -= usize::from(eligible);
        for &parent in rows.parents(pos).iter() {
            if seen.insert(parent) {
                let eligible = !found && rows.generation(parent) >= floor;
                possible += usize::from(eligible);
                sequence += 1;
                pending.push((rows.time(parent), Reverse(sequence), parent, eligible));
                outstanding += 1;
            }
            if (is_tag || painted) && !done.contains(parent) && covered.insert(parent) {
                outstanding -= 1;
            }
        }
        if found && outstanding == 0 {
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

fn nearest_tag(
    walk: &mut QueryWalk,
    id: ObjectId,
    tags: &HashMap<ObjectId, Tag>,
    limit: usize,
) -> Result<Option<(ObjectId, usize)>, Error> {
    nearest_objects(walk, id, tags, limit, usize::MAX)
}

fn nearest_objects(
    walk: &mut QueryWalk,
    id: ObjectId,
    tags: &HashMap<ObjectId, Tag>,
    limit: usize,
    budget: usize,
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
    )
}

fn nearest_in<K: Copy + Ord + std::hash::Hash>(
    id: K,
    named: impl Fn(K) -> bool,
    tag_count: usize,
    limit: usize,
    mut read: impl FnMut(K, Option<&mut Vec<K>>) -> Result<(i64, bool), Error>,
    budget: usize,
) -> Result<Option<(K, usize)>, Error> {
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
    let mut ancestors = HashMap::<K, u32>::new();
    let mut candidates = Vec::<(K, usize)>::new();
    let mut winner = None;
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
        #[cfg(test)]
        tests::record_work(1);
        let mut mask = ancestors.remove(&id).unwrap_or_default();
        for (index, count) in frontier[..candidates.len()].iter_mut().enumerate() {
            *count -= usize::from(mask & (1 << index) != 0);
        }
        if winner.is_none() && eligible && named(id) {
            if candidates.len() == limit {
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
            let (tag, covered) = candidates[best];
            return Ok(Some((tag, processed - covered)));
        }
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
