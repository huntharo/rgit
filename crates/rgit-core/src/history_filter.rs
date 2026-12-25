//! Shared commit predicates and tree changes for history queries.

use std::{
    cmp::Reverse,
    collections::{BTreeMap, BinaryHeap, HashMap, HashSet},
    sync::atomic::{AtomicBool, Ordering},
};

use crate::{
    BStr, Error, GraphLimits, IndexEntry, ObjectId, ObjectKind, Repository,
    diff::{diff_blob, render_change},
    diff_options::{ContentDiff, TextChanges, is_binary},
    grep::{Pattern, extended::Regex},
    inspection::{
        IdMap, InspectionObjects, decode_tree, store_corrupt, tree_mode_bits, validate_path,
    },
    log_show::{
        Commit, CommitDiff, Decorate, Decoration, DecorationKind, FileChange, HistoryDiff,
        HistoryEntry, HistoryOptions, file_stat,
    },
    mailmap::{Contact, Mailmap},
    rename::{self, Rename},
    rev_list::{PatchEquivalence, RevListOptions, Side},
    store::{
        commit_graph::{BitSet, WalkGraph, bloom_path_keys},
        odb::ReadSession,
    },
};

mod line_trace;
pub use line_trace::LineTrace;

/// Commits chosen by graph-only revision options, with side and patch
/// equivalence.
type GraphSelection = HashMap<ObjectId, (Side, bool)>;

#[derive(Default)]
pub struct FilterOptions {
    pub author: Vec<Vec<u8>>,
    pub committer: Vec<Vec<u8>>,
    pub grep: Vec<Vec<u8>>,
    pub fixed: bool,
    pub ignore_case: bool,
    pub invert_grep: bool,
    pub all_match: bool,
    pub since: Option<i64>,
    /// Lower bound applied at emission only, even across clock skew.
    pub since_as_filter: Option<i64>,
    pub until: Option<i64>,
}

pub(crate) struct Filter {
    author: Vec<Pattern>,
    committer: Vec<Pattern>,
    grep: Vec<Pattern>,
    fold: bool,
    invert: bool,
    all_match: bool,
    since: Option<i64>,
    since_as_filter: Option<i64>,
    until: Option<i64>,
    work: usize,
    states: Vec<bool>,
    folded: Vec<u8>,
}

impl FilterOptions {
    pub(crate) fn compile(&self) -> Result<Filter, Error> {
        let compile = |pats: &[Vec<u8>]| {
            pats.iter()
                .map(|pat| Pattern::compile(pat, self.fixed, self.ignore_case))
                .collect::<Result<Vec<_>, _>>()
        };
        Ok(Filter {
            author: compile(&self.author)?,
            committer: compile(&self.committer)?,
            grep: compile(&self.grep)?,
            fold: self.ignore_case,
            invert: self.invert_grep,
            all_match: self.all_match,
            since: self.since,
            since_as_filter: self.since_as_filter,
            until: self.until,
            work: 512 * 1024 * 1024,
            states: Vec::new(),
            folded: Vec::new(),
        })
    }

    // A bounded output can still require scanning every commit when
    // parent, date or content predicates reject rows.
    fn selective(&self, walk: &RevListOptions) -> bool {
        walk.merges
            || walk.no_merges
            || walk.min_parents.is_some()
            || walk.max_parents.is_some()
            || self.requires_commit()
            || self.since.is_some()
            || self.since_as_filter.is_some()
            || self.until.is_some()
    }

    pub(crate) fn requires_commit(&self) -> bool {
        !(self.author.is_empty() && self.committer.is_empty() && self.grep.is_empty())
    }
}

impl Filter {
    pub(crate) fn too_old(&self, time: i64) -> bool {
        self.since.is_some_and(|since| time < since)
    }

    pub(crate) fn within_date_filter(&self, time: i64) -> bool {
        self.since_as_filter.is_none_or(|since| time >= since)
            && self.until.is_none_or(|until| time <= until)
    }

    pub(crate) fn matches(&mut self, commit: &Commit<'_>) -> Result<bool, Error> {
        self.matches_with_mailmap(commit, None)
    }

    fn matches_with_mailmap(
        &mut self,
        commit: &Commit<'_>,
        mailmap: Option<&Mailmap>,
    ) -> Result<bool, Error> {
        for (patterns, person) in [
            (&self.author, &commit.author),
            (&self.committer, &commit.committer),
        ] {
            if patterns.is_empty() {
                continue;
            }
            let contact = Contact {
                name: person.name,
                email: person.email,
            };
            let mapped = mailmap
                .map(|map| map.resolve(contact))
                .filter(|mapped| mapped.name != contact.name || mapped.email != contact.email)
                .map(|mapped| mapped.display(true));
            let raw = person
                .raw
                .iter()
                .rposition(|&byte| byte == b'>')
                .map_or(person.raw, |end| &person.raw[..=end]);
            if !any_line(
                patterns,
                mapped.as_deref().unwrap_or(raw),
                self.fold,
                &mut self.folded,
                &mut self.states,
                &mut self.work,
            )? {
                return Ok(false);
            }
        }
        if self.grep.is_empty() {
            return Ok(true);
        }
        let message = crate::log_show::Encoding::Utf8.convert(commit.encoding, commit.message);
        if self.all_match && !self.invert {
            for pattern in &self.grep {
                if !any_line(
                    std::slice::from_ref(pattern),
                    &message,
                    self.fold,
                    &mut self.folded,
                    &mut self.states,
                    &mut self.work,
                )? {
                    return Ok(false);
                }
            }
            return Ok(true);
        }
        Ok(self.invert
            != any_line(
                &self.grep,
                &message,
                self.fold,
                &mut self.folded,
                &mut self.states,
                &mut self.work,
            )?)
    }
}

fn any_line(
    patterns: &[Pattern],
    bytes: &[u8],
    fold: bool,
    folded: &mut Vec<u8>,
    states: &mut Vec<bool>,
    work: &mut usize,
) -> Result<bool, Error> {
    for line in bytes.split(|&byte| byte == b'\n') {
        let line = if fold {
            folded.clear();
            folded.extend(line.iter().map(u8::to_ascii_lowercase));
            folded.as_slice()
        } else {
            line
        };
        for pattern in patterns {
            if pattern.matches(line, states, work)? {
                return Ok(true);
            }
        }
    }
    Ok(false)
}

pub(crate) struct Change {
    copied: bool,
    pub(crate) before: Option<IndexEntry>,
    pub(crate) after: Option<IndexEntry>,
}

pub(crate) type Changes = BTreeMap<Vec<u8>, Change>;

pub(crate) struct TreeChanges {
    pub(crate) objects: InspectionObjects,
    tree_rows: usize,
}

impl TreeChanges {
    pub(crate) fn new(repo: &Repository) -> Result<Self, Error> {
        Ok(Self {
            objects: InspectionObjects::new(repo, &repo.common_anchor()?)?,
            tree_rows: 0,
        })
    }

    pub(crate) fn read_tree(&mut self, id: ObjectId) -> Result<Vec<u8>, Error> {
        let (kind, data) = self.objects.read(id)?;
        if kind != ObjectKind::Tree {
            return Err(Error::UnexpectedKind {
                expected: ObjectKind::Tree,
                actual: kind,
            });
        }
        Ok(data)
    }

    /// Compare trees by object ID, walking only unequal directory pairs.
    pub(crate) fn between(
        &mut self,
        before: Option<ObjectId>,
        after: ObjectId,
        paths: &[Vec<u8>],
    ) -> Result<Changes, Error> {
        self.between_with(before, after, &crate::pathspec::Pathspecs::new(paths)?)
    }

    /// [`TreeChanges::between`] with a compiled pathspec list.
    pub(crate) fn between_with(
        &mut self,
        before: Option<ObjectId>,
        after: ObjectId,
        specs: &crate::pathspec::Pathspecs<'_>,
    ) -> Result<Changes, Error> {
        self.between_listing(before, after, specs, false)
    }
    fn between_listing(
        &mut self,
        before: Option<ObjectId>,
        after: ObjectId,
        specs: &crate::pathspec::Pathspecs<'_>,
        trees: bool,
    ) -> Result<Changes, Error> {
        self.walk(before, after, trees, |path| {
            let leaf = specs.matches_in_tree(path)?;
            Ok((leaf, leaf || specs.may_match_below(path)))
        })
    }

    /// Porcelain diff selects files after comparison, using its own
    /// wildcard and attribute semantics. Only prune impossible directories.
    pub(crate) fn for_diff(
        &mut self,
        before: ObjectId,
        after: ObjectId,
        specs: &crate::pathspec::Pathspecs<'_>,
        relative: &[u8],
    ) -> Result<Changes, Error> {
        self.walk(Some(before), after, false, |path| {
            let below = path.starts_with(relative);
            let ancestor = relative
                .strip_prefix(path)
                .is_some_and(|rest| rest.starts_with(b"/"));
            Ok((below, (below || ancestor) && specs.may_select_within(path)))
        })
    }

    fn walk(
        &mut self,
        before: Option<ObjectId>,
        after: ObjectId,
        trees: bool,
        select: impl Fn(&[u8]) -> Result<(bool, bool), Error>,
    ) -> Result<Changes, Error> {
        let hash = after.kind();
        let mut changes = Changes::new();
        let mut pending = vec![(Vec::new(), before, Some(after))];
        while let Some((prefix, before, after)) = pending.pop() {
            if before == after {
                continue;
            }
            let mut rows = BTreeMap::new();
            for (slot, id) in [before, after].into_iter().enumerate() {
                let Some(id) = id else { continue };
                let data = self.read_tree(id)?;
                let entries = decode_tree(&data, hash)?;
                self.tree_rows = self.tree_rows.saturating_add(entries.len());
                if self.tree_rows > 16_000_000 {
                    return Err(Error::GraphLimit {
                        resource: "history tree entries",
                        limit: 16_000_000,
                    });
                }
                for entry in entries {
                    let pair = rows.entry(entry.name.to_vec()).or_insert([None; 2]);
                    pair[slot] = Some((entry.oid.into(), entry.mode));
                }
            }
            for (name, pair) in rows {
                if pair[0] == pair[1] {
                    continue;
                }
                let path = [prefix.as_slice(), &name].concat();
                validate_path(&path)?;
                let (leaf, descend) = select(&path)?;
                if !leaf && !descend {
                    continue;
                }
                let [old, new] = pair.map(|row| {
                    row.filter(|(_, mode)| trees || *mode != rgit_kernel::tree::TreeMode::Tree)
                });
                if leaf && old != new {
                    let entry = |(id, mode)| IndexEntry {
                        path: path.clone(),
                        id,
                        mode: tree_mode_bits(mode),
                        stage: 0,
                        assume_unchanged: false,
                        skip_worktree: false,
                        intent_to_add: false,
                    };
                    changes.insert(
                        path.clone(),
                        Change {
                            copied: false,
                            before: old.map(entry),
                            after: new.map(entry),
                        },
                    );
                }
                let [old, new] = pair.map(|row| {
                    row.filter(|(_, mode)| *mode == rgit_kernel::tree::TreeMode::Tree)
                        .map(|(id, _)| id)
                });
                if descend && old != new {
                    let mut path = path;
                    path.push(b'/');
                    pending.push((path, old, new));
                }
            }
        }
        Ok(changes)
    }

    /// Where `--follow` continues once it reaches the commit that added the
    /// path: its rename or copy source, that source's entry, and whether the
    /// source was copied.
    fn follow_origin(
        &mut self,
        parent: ObjectId,
        tree: ObjectId,
        added: &IndexEntry,
        options: &HistoryOptions<'_>,
    ) -> Result<Option<(Rename, IndexEntry, bool)>, Error> {
        let all = self.between(Some(parent), tree, &[])?;
        if let Some(rename) = self.renames(&all)?.remove(&added.path) {
            let source = all
                .get(&rename.from)
                .and_then(|row| row.before.clone())
                .ok_or_else(|| store_corrupt("Missing rename source"))?;
            return Ok(Some((rename, source, false)));
        }
        let threshold = options.similarity.copies.unwrap_or(50);
        Ok(self
            .follow_copy(parent, added, threshold)?
            .map(|(copy, source)| (copy, source, true)))
    }

    // Only a newly added path without a rename needs unchanged sources.
    // Charge the parent scan to the same tree budget as the rest of the walk.
    fn follow_copy(
        &mut self,
        parent: ObjectId,
        added: &IndexEntry,
        threshold: u8,
    ) -> Result<Option<(Rename, IndexEntry)>, Error> {
        let entries = self.between(None, parent, &[])?;
        let sources: Vec<_> = entries
            .values()
            .filter_map(|row| row.after.as_ref())
            .collect();
        let mut copies = rename::copies(&sources, &[added], threshold, |entry| {
            diff_blob(&mut self.objects, entry).map(|blob| blob.data)
        })?;
        let Some(copy) = copies.remove(&added.path) else {
            return Ok(None);
        };
        let source = entries
            .get(&copy.from)
            .and_then(|row| row.after.clone())
            .ok_or_else(|| store_corrupt("Missing copy source"))?;
        Ok(Some((copy, source)))
    }

    pub(crate) fn renames(
        &mut self,
        changes: &Changes,
    ) -> Result<BTreeMap<Vec<u8>, Rename>, Error> {
        let removed = changes
            .values()
            .filter(|row| row.after.is_none())
            .filter_map(|row| row.before.as_ref())
            .collect::<Vec<_>>();
        let added = changes
            .values()
            .filter(|row| row.before.is_none())
            .filter_map(|row| row.after.as_ref())
            .collect::<Vec<_>>();
        rename::detect(&removed, &added, 50, |entry| {
            diff_blob(&mut self.objects, entry).map(|blob| blob.data)
        })
    }
}

pub(crate) struct Pickaxe {
    pattern: Occurrences,
    counts: HashMap<ObjectId, usize>,
    bytes: usize,
}

enum Occurrences {
    Literal {
        needle: Vec<u8>,
        prefix: Vec<usize>,
        fold: bool,
    },
    Regex {
        pattern: Regex,
        fold: bool,
        work: usize,
    },
}

#[derive(Clone, Copy, Default)]
pub struct PickaxeOptions<'a> {
    pub object: Option<ObjectId>,
    pub needle: Option<&'a [u8]>,
    pub regex: bool,
    pub lines: Option<&'a [u8]>,
    pub all: bool,
}

pub(crate) enum ChangeFilter {
    Object(ObjectId),
    Count(Pickaxe),
    Lines {
        pattern: Pattern,
        work: usize,
        bytes: usize,
        states: Vec<bool>,
        folded: Option<Vec<u8>>,
    },
}

const PICKAXE_BYTE_LIMIT: usize = 512 * 1024 * 1024;
const PICKAXE_WORK_LIMIT: usize = 128 * 1024 * 1024;

fn track_blob_bytes(total: &mut usize, count: usize) -> Result<(), Error> {
    *total = total.saturating_add(count);
    if *total > PICKAXE_BYTE_LIMIT {
        return Err(Error::GraphLimit {
            resource: "pickaxe blob bytes",
            limit: PICKAXE_BYTE_LIMIT,
        });
    }
    Ok(())
}

impl Pickaxe {
    pub(crate) fn new(needle: &[u8], fold: bool) -> Result<Self, Error> {
        if needle.is_empty() {
            return Err(Error::UnsupportedCapability(
                "pickaxe requires a nonempty string",
            ));
        }
        let needle = if fold {
            needle.to_ascii_lowercase()
        } else {
            needle.to_vec()
        };
        let mut prefix = vec![0; needle.len()];
        for i in 1..needle.len() {
            let mut n = prefix[i - 1];
            while n > 0 && needle[n] != needle[i] {
                n = prefix[n - 1];
            }
            prefix[i] = n + usize::from(needle[n] == needle[i]);
        }
        Ok(Self {
            pattern: Occurrences::Literal {
                needle,
                prefix,
                fold,
            },
            counts: HashMap::new(),
            bytes: 0,
        })
    }

    pub(crate) fn matches(
        &mut self,
        objects: &mut InspectionObjects,
        old: Option<&IndexEntry>,
        new: Option<&IndexEntry>,
    ) -> Result<bool, Error> {
        if old.map(|entry| entry.id) == new.map(|entry| entry.id) {
            return Ok(false);
        }
        Ok(self.count(objects, old)? != self.count(objects, new)?)
    }

    fn count(
        &mut self,
        objects: &mut InspectionObjects,
        entry: Option<&IndexEntry>,
    ) -> Result<usize, Error> {
        let Some(entry) = entry.filter(|entry| entry.mode != 0o160000) else {
            return Ok(0);
        };
        if let Some(&count) = self.counts.get(&entry.id) {
            return Ok(count);
        }
        let data = diff_blob(objects, entry)?.data;
        let count = self.count_bytes(&data)?;
        self.counts.insert(entry.id, count);
        Ok(count)
    }

    fn count_bytes(&mut self, data: &[u8]) -> Result<usize, Error> {
        track_blob_bytes(&mut self.bytes, data.len())?;
        let count = match &mut self.pattern {
            Occurrences::Regex {
                pattern,
                fold,
                work,
            } => pattern.count(data, *fold, work)?,
            Occurrences::Literal {
                needle,
                prefix,
                fold,
            } => {
                let mut matched = 0;
                let mut count = 0;
                for &byte in data {
                    let byte = if *fold {
                        byte.to_ascii_lowercase()
                    } else {
                        byte
                    };
                    while matched > 0 && needle[matched] != byte {
                        matched = prefix[matched - 1];
                    }
                    matched += usize::from(needle[matched] == byte);
                    if matched == needle.len() {
                        count += 1;
                        matched = 0;
                    }
                }
                count
            }
        };
        Ok(count)
    }
}

impl ChangeFilter {
    fn compile(options: &HistoryOptions<'_>) -> Result<Option<Self>, Error> {
        if let Some(id) = options.find_object {
            return Ok(Some(Self::Object(id)));
        }
        Self::new(
            PickaxeOptions {
                object: options.find_object,
                needle: options.pickaxe,
                regex: options.pickaxe_regex,
                lines: options.pickaxe_lines,
                all: options.pickaxe_all,
            },
            options.filters.ignore_case,
        )
    }

    pub(crate) fn new(options: PickaxeOptions<'_>, fold: bool) -> Result<Option<Self>, Error> {
        if let Some(expression) = options.lines {
            return Ok(Some(Self::Lines {
                pattern: Pattern::Extended(Regex::compile(expression, fold)?),
                work: PICKAXE_WORK_LIMIT,
                bytes: 0,
                states: Vec::new(),
                folded: fold.then(Vec::new),
            }));
        }
        options
            .needle
            .map(|needle| {
                if options.regex {
                    if needle.is_empty() {
                        return Err(Error::UnsupportedCapability(
                            "pickaxe requires a nonempty string",
                        ));
                    }
                    Ok(Self::Count(Pickaxe {
                        pattern: Occurrences::Regex {
                            pattern: Regex::compile(needle, fold)?,
                            fold,
                            work: PICKAXE_WORK_LIMIT,
                        },
                        counts: HashMap::new(),
                        bytes: 0,
                    }))
                } else {
                    Pickaxe::new(needle, fold).map(Self::Count)
                }
            })
            .transpose()
    }

    fn filter(
        &mut self,
        objects: &mut InspectionObjects,
        changes: Changes,
        keep_all: bool,
    ) -> Result<Changes, Error> {
        let mut matching = Changes::new();
        if keep_all {
            for row in changes.values() {
                if self.matches(objects, row)? {
                    return Ok(changes);
                }
            }
        } else {
            for (path, row) in changes {
                if self.matches(objects, &row)? {
                    matching.insert(path, row);
                }
            }
        }
        Ok(matching)
    }

    fn matches(&mut self, objects: &mut InspectionObjects, row: &Change) -> Result<bool, Error> {
        let old = row.before.as_ref();
        let new = row.after.as_ref();
        match self {
            Self::Object(id) => Ok(old.into_iter().chain(new).any(|e| e.id == *id)),
            Self::Count(pickaxe) => pickaxe.matches(objects, old, new),
            Self::Lines { .. } => {
                if old.map(|entry| entry.id) == new.map(|entry| entry.id) {
                    return Ok(false);
                }
                let mut data = |entry: Option<&IndexEntry>| {
                    entry
                        .filter(|entry| entry.mode != 0o160000)
                        .map(|entry| diff_blob(objects, entry).map(|blob| blob.data))
                        .transpose()
                        .map(Option::unwrap_or_default)
                };
                let (old, new) = (data(old)?, data(new)?);
                self.matches_bytes(&old, &new, &ContentDiff::default())
            }
        }
    }

    pub(crate) fn matches_bytes(
        &mut self,
        old: &[u8],
        new: &[u8],
        content: &ContentDiff,
    ) -> Result<bool, Error> {
        match self {
            Self::Object(_) => Err(Error::UnsupportedCapability(
                "object search requires object IDs",
            )),
            Self::Count(pickaxe) => Ok(pickaxe.count_bytes(old)? != pickaxe.count_bytes(new)?),
            Self::Lines {
                pattern,
                work,
                bytes,
                states,
                folded,
            } => {
                track_blob_bytes(bytes, old.len().saturating_add(new.len()))?;
                if !is_binary(old, new) {
                    let diff = TextChanges::new(
                        old,
                        new,
                        &ContentDiff {
                            context: 0,
                            ..*content
                        },
                    );
                    for line in diff.changed_lines() {
                        let line = line.strip_suffix(b"\n").unwrap_or(line);
                        let line = if let Some(buffer) = folded {
                            buffer.clear();
                            buffer.extend(line.iter().map(u8::to_ascii_lowercase));
                            buffer.as_slice()
                        } else {
                            line
                        };
                        if pattern.matches(line, states, work)? {
                            return Ok(true);
                        }
                    }
                }
                Ok(false)
            }
        }
    }
}

struct Node {
    shallow: bool,
    data: Vec<u8>,
    parents: Vec<ObjectId>,
    time: i64,
    tree: ObjectId,
}

type LogTip = (ObjectId, Vec<u8>);

/// Whether `--skip` lets the next selected commit through. Git counts skipped
/// commits before it looks at any diff, so `-S` and `--follow` never see them.
fn past_skip(skip: &mut usize) -> bool {
    let past = *skip == 0;
    *skip = skip.saturating_sub(1);
    past
}

impl Repository {
    pub fn history_filtered(
        &self,
        revisions: &[&BStr],
        options: &HistoryOptions<'_>,
    ) -> Result<Vec<HistoryEntry>, Error> {
        self.history_filtered_with_mailmap(revisions, options, None)
    }

    pub fn history_filtered_with_mailmap(
        &self,
        revisions: &[&BStr],
        options: &HistoryOptions<'_>,
        mailmap: Option<&Mailmap>,
    ) -> Result<Vec<HistoryEntry>, Error> {
        let paths = options.paths;
        // Like Git, line history implies topological order (PWR-504).
        let walk = &options.walk;
        use crate::rev_list::Order;
        let topo = match walk.order {
            Order::Default => {
                options.graph || options.line_trace.is_some() || walk.rewrite_merges()
            }
            Order::Topo => true,
            Order::Date | Order::AuthorDate => false,
        };
        let require_children = topo || walk.order != Order::Default;
        let limit = walk.max_count.unwrap_or(usize::MAX);
        let specs = crate::pathspec::Pathspecs::with_attributes(&self.inner, paths)?;
        if options.follow && (paths.len() != 1 || paths[0].ends_with(b"/") || specs.has_magic()) {
            return Err(Error::UnsupportedCapability(
                "--follow requires one file path",
            ));
        }
        if options.graph && walk.boundary {
            return Err(Error::UnsupportedCapability("--graph with --boundary"));
        }
        if options.graph && walk.reverse {
            return Err(Error::UnsupportedCapability(
                "--graph and --reverse are incompatible",
            ));
        }
        let mut filter = options.filters.compile()?;
        let mut pickaxe = ChangeFilter::compile(options)?;
        let common = self.common_anchor()?;
        let limits = GraphLimits::default();
        let mut overrides = self.parent_overrides(&common, limits)?;
        // Loading each node consumes its graft. Keep this decision stable
        // for the later changed-path Bloom check as well.
        let stored_edges = overrides.is_empty();
        if limit == 0 {
            if options.follow || options.line_trace.is_some() {
                let (tips, _) = self.log_tips(revisions, walk)?;
                if options.line_trace.is_some()
                    && (tips.len() != 1
                        || !paths.is_empty()
                        || options.follow
                        || pickaxe.is_some()
                        || matches!(options.diff, HistoryDiff::Stat | HistoryDiff::StatPatch))
                {
                    return Err(Error::UnsupportedCapability(
                        "-L requires one starting revision and no path, follow, pickaxe or stat options",
                    ));
                }
                if options.follow && tips.len() > 1 {
                    return Err(Error::UnsupportedCapability(
                        "--follow requires one starting commit",
                    ));
                }
            }
            return Ok(Vec::new());
        }
        let mut objects = InspectionObjects::new(self, &common)?;
        if !topo
            && !require_children
            && !options.follow
            && !(walk.reverse && walk.max_count.is_some() && pickaxe.is_some())
            && !options.graph
            && !walk.boundary
            && !walk.uses_graph_selection()
            && !walk.left_right
            && !walk.full_history
            && !options.show_pulls
            && !walk.rewrite_merges()
            && !(walk.first_parent && walk.include_parents && !paths.is_empty())
            && options.line_trace.is_none()
            && stored_edges
            && self.config_bool("core.commitgraph")? != Some(false)
            && !objects.has_replacements()
            && let Some(entries) = self.history_walk_graph_fast(
                &common,
                revisions,
                options,
                &specs,
                &mut filter,
                &mut pickaxe,
                mailmap,
                limits,
            )?
        {
            return Ok(entries);
        }
        // All three readers inspect this same repository. Reuse the
        // negative replacement snapshot for the auxiliary readers.
        let replaced = objects.has_replacements();
        let make_changes = || TreeChanges::new(self);
        let mut changes = if replaced {
            make_changes()?
        } else {
            crate::replace::without_objects(make_changes)?
        };
        let (tips, exclude) = if !walk.has_ref_selectors()
            && (revisions.is_empty() || revisions.len() == 1 && revisions[0] == b"HEAD".as_slice())
        {
            (
                vec![(objects.head_commit(self)?, b"HEAD".to_vec())],
                Vec::new(),
            )
        } else {
            self.log_tips(revisions, walk)?
        };
        let selection = self.log_graph_selection(revisions, walk, options.filters.since)?;
        if options.line_trace.is_some()
            && (tips.len() != 1
                || !paths.is_empty()
                || options.follow
                || pickaxe.is_some()
                || matches!(options.diff, HistoryDiff::Stat | HistoryDiff::StatPatch))
        {
            return Err(Error::UnsupportedCapability(
                "-L requires one starting revision and no path, follow, pickaxe or stat options",
            ));
        }
        let mut sources = HashMap::new();
        for (index, (tip, _)) in tips.iter().enumerate() {
            sources.entry(*tip).or_insert(index);
        }
        let abbreviate = || self.abbreviations(options.abbreviation);
        let mut abbreviations = if replaced {
            abbreviate()?
        } else {
            crate::replace::without_objects(abbreviate)?
        };
        if options.follow && tips.len() > 1 {
            return Err(Error::UnsupportedCapability(
                "--follow requires one starting commit",
            ));
        }
        if paths.is_empty()
            && exclude.is_empty()
            && !topo
            && !require_children
            && !options.follow
            && !(walk.reverse && pickaxe.is_some())
            && !options.graph
            && !walk.boundary
            && selection.is_none()
            && options.line_trace.is_none()
            && walk.max_count.is_some()
        {
            return self.history_lazy_odb_fast(
                &tips,
                overrides,
                options,
                &specs,
                &mut objects,
                &mut changes,
                &mut filter,
                &mut pickaxe,
                &mut abbreviations,
                mailmap,
                limits,
            );
        }
        let mut nodes = HashMap::new();
        let mut edges = 0usize;
        let mut bytes = 0usize;
        let mut pending: Vec<_> = tips.iter().map(|(id, _)| *id).collect();
        pending.extend(&exclude);
        while let Some(id) = pending.pop() {
            if nodes.contains_key(&id) {
                continue;
            }
            let (kind, data) = objects.read(id)?;
            if kind != ObjectKind::Commit {
                return Err(Error::UnexpectedKind {
                    expected: ObjectKind::Commit,
                    actual: kind,
                });
            }
            let commit = Commit::parse(&data, self.object_hash())?;
            let time = commit.committer.seconds;
            let tree = commit.tree;
            let parents = overrides.take_parents(id, commit.parents);
            edges = edges.saturating_add(parents.len());
            bytes = bytes.saturating_add(data.len());
            if nodes.len() >= limits.max_commits
                || edges > limits.max_parent_links
                || bytes > 512 * 1024 * 1024
            {
                return Err(store_corrupt("History query limit exceeded"));
            }
            pending.extend(parents.iter().copied());
            nodes.insert(
                id,
                Node {
                    shallow: overrides.is_shallow(id),
                    data,
                    parents,
                    time,
                    tree,
                },
            );
        }
        let mut excluded = HashSet::new();
        let bottoms: HashSet<_> = exclude.iter().copied().collect();
        pending.extend(exclude);
        while let Some(id) = pending.pop() {
            if excluded.insert(id) {
                pending.extend(nodes[&id].parents.iter().copied());
            }
        }

        let mut trace = options
            .line_trace
            .map(|spec| {
                let algorithm = self
                    .config_value("diff.algorithm")
                    .map(crate::diff_options::DiffAlgorithm::parse)
                    .transpose()?
                    .unwrap_or_default();
                line_trace::walk(
                    &mut changes,
                    &nodes,
                    tips[0].0,
                    &excluded,
                    spec,
                    line_trace::TraceOptions {
                        first_parent: walk.first_parent,
                        style: options.diff,
                        algorithm,
                        abbreviation: options.abbreviation.unwrap_or(7),
                    },
                )
            })
            .transpose()?;

        // A negative first-parent filter can replace precisely one tree
        // comparison on a single-parent commit. Never use it for a rewritten
        // path, shallow boundary, replacement object, or wildcard/magic specs.
        let bloom = if let Some(keys) = bloom_path_keys(&specs)
            && !options.follow
            && stored_edges
            && self.config_bool("core.commitgraph")? != Some(false)
            && self.config_bool("commitgraph.readchangedpaths")? != Some(false)
            && !replaced
        {
            match WalkGraph::load_for_paths(&common.sub(b"objects")?, self.object_hash(), &keys) {
                Ok(graph) => graph,
                Err(crate::store::Error::Malformed("missing commit-graph chain layer")) => None,
                Err(error) => return Err(error.into()),
            }
        } else {
            None
        };
        let limiting = if options.follow { &[][..] } else { paths };
        // --ancestry-path leaves out what lies off the path.
        let off_path = |id: &ObjectId| {
            walk.ancestry_path
                && selection
                    .as_ref()
                    .is_some_and(|kept| !kept.contains_key(id))
        };
        if walk.rewrite_merges() && options.line_trace.is_some() {
            return Err(Error::UnsupportedCapability(
                "history simplification with --follow or -L",
            ));
        }
        // Simplification rewrites parents after the commits were put in order,
        // so the unsimplified history decides the order of what remains. With
        // --first-parent, another tip can reach the other parents of a merge.
        let ordered = walk.rewrite_merges()
            || walk.first_parent
                && tips.len() > 1
                && require_children
                && options.line_trace.is_none();
        let mut decisions = if walk.simplifies(paths)
            || (walk.full_history || walk.ancestry_path || options.show_pulls)
                && !limiting.is_empty()
        {
            if options.follow || options.line_trace.is_some() {
                return Err(Error::UnsupportedCapability(
                    "history simplification with --follow or -L",
                ));
            }
            use crate::rev_list::history_simplify::{Mode, Range, simplify_history};
            Some(simplify_history(
                self,
                walk,
                paths,
                tips.iter().map(|t| t.0),
                &Range {
                    excluded: &|id| excluded.contains(&id) || off_path(&id),
                    bottoms: &bottoms,
                },
                |id| {
                    let node = &nodes[&id];
                    let bloom_unchanged = bloom.as_ref().is_some_and(|graph| {
                        graph.position(id.oid()).is_some_and(|pos| {
                            node.parents.len() == 1
                                && graph.parents(pos).len() == 1
                                && graph.unchanged(pos)
                                && graph.tree(pos).ok() == Some(node.tree.oid())
                                && graph.id(graph.parents(pos)[0]) == node.parents[0].oid()
                        })
                    });
                    Ok((node.tree, node.parents.clone(), bloom_unchanged))
                },
                Mode {
                    graph: options.graph || walk.include_parents,
                    show_pulls: options.show_pulls,
                },
            )?)
        } else {
            None
        };
        let mut visible = HashMap::new();
        let mut children = HashMap::<_, usize>::new();
        pending.extend(tips.iter().rev().map(|(id, _)| *id));
        // The path --follow shows at each commit still to come. A rename
        // changes it for one parent only, and it never prunes the walk. A
        // commit whose children were all filtered out takes `current`, the path
        // that the last commit left behind.
        let mut followed: HashMap<ObjectId, Vec<u8>> = HashMap::new();
        let mut current = paths.first().cloned().unwrap_or_default();
        // Following one parent or excluding a range affects the lanes, not the
        // parent IDs in a commit header. Path simplification rewrites those
        // IDs only on request, and then a parent outside the range stays.
        let rewrite = walk.simplifies(paths)
            || (!paths.is_empty() && (options.graph || walk.include_parents));
        let limited = decisions.is_some() || ordered;
        let mut cut: HashMap<ObjectId, Vec<ObjectId>> = HashMap::new();
        while let Some(id) = pending.pop() {
            if excluded.contains(&id) || visible.contains_key(&id) || limited && off_path(&id) {
                continue;
            }
            let node = &nodes[&id];
            if filter.too_old(node.time) {
                continue;
            }
            let mut parents = node.parents.clone();
            if walk.first_parent {
                parents.truncate(1);
            }
            let mut show = true;
            let tree = node.tree;
            if let Some(trace) = &trace {
                let Some(entry) = trace.get(&id) else {
                    continue;
                };
                show = entry.output.is_some();
                parents.clone_from(&entry.parents);
            }
            let mut parent_count = node.parents.len();
            if let Some(decisions) = &mut decisions {
                let decision = decisions.remove(&id).ok_or(Error::GraphCycle)?;
                show = decision.show;
                parents = decision.parents;
                // A pull follows its TREESAME parent in the default walk.
                // Parent bounds see these edges before range exclusions.
                if options.show_pulls && decision.pulls {
                    parent_count = parents.len();
                }
            } else if let Some(graph) = &bloom
                && parents.len() == 1
                && node.parents.len() == 1
                && let Some(pos) = graph.position(id.oid())
                && graph.parents(pos).len() == 1
                && graph.unchanged(pos)
                && graph.tree(pos).ok() == Some(tree.oid())
                && graph.id(graph.parents(pos)[0]) == parents[0].oid()
            {
                show = false;
            } else if !limiting.is_empty() {
                if parents.is_empty() {
                    show = !changes.between_with(None, tree, &specs)?.is_empty();
                }
                for parent in &parents {
                    if changes
                        .between_with(Some(nodes[parent].tree), tree, &specs)?
                        .is_empty()
                    {
                        parents = vec![*parent];
                        show = false;
                        break;
                    }
                }
            }
            let outside =
                |parent: &ObjectId| excluded.contains(parent) || limited && off_path(parent);
            if rewrite {
                // `--first-parent` leaves the other parents of a merge alone.
                let others = match show && walk.first_parent {
                    true => node.parents.get(1..).unwrap_or_default(),
                    false => &[],
                };
                if !others.is_empty() || parents.iter().any(outside) {
                    cut.insert(id, [parents.as_slice(), others].concat());
                }
            }
            parents.retain(|parent| !outside(parent) && !filter.too_old(nodes[parent].time));
            for &parent in &parents {
                *children.entry(parent).or_default() += 1;
            }
            pending.extend(parents.iter().rev().copied());
            visible.insert(id, (parents, show, parent_count));
        }

        let priority = |id: ObjectId| -> Result<i64, Error> {
            let node = &nodes[&id];
            if walk.order == Order::AuthorDate {
                Ok(Commit::parse(&node.data, self.object_hash())?
                    .author
                    .seconds)
            } else {
                Ok(node.time)
            }
        };
        let mut fixed = if ordered {
            let within = |id: &ObjectId| !excluded.contains(id) && !off_path(id);
            let graph = bloom.is_some()
                || walk.orders_first_parents(true)
                    && stored_edges
                    && !replaced
                    && self.config_bool("core.commitgraph")? != Some(false)
                    && WalkGraph::load(&common.sub(b"objects")?, self.object_hash())?.is_some();
            let counted = |id: &ObjectId, first: bool| {
                let parents = nodes[id].parents.iter().copied();
                parents.take(if first { 1 } else { usize::MAX })
            };
            let mut waiting = HashMap::<_, usize>::new();
            let mut reached = HashSet::new();
            let mut pending: Vec<_> = tips.iter().map(|tip| tip.0).filter(within).collect();
            while let Some(id) = pending.pop() {
                if reached.insert(id) {
                    pending.extend(counted(&id, walk.first_parent).filter(within));
                }
            }
            let first = walk.orders_first_parents(graph);
            for parent in reached.iter().flat_map(|id| counted(id, first)) {
                if reached.contains(&parent) {
                    *waiting.entry(parent).or_default() += 1;
                }
            }
            let mut heads = tips.iter().map(|tip| tip.0).collect::<Vec<_>>();
            heads.retain(|id| reached.remove(id) && !waiting.contains_key(id));
            if topo {
                heads.sort_by_key(|id| nodes[id].time);
            }
            let mut queue = BinaryHeap::new();
            let mut serial = 0usize;
            let mut order = Vec::new();
            let mut next = heads;
            loop {
                for id in next.drain(..) {
                    serial += 1;
                    // Topological order takes the latest arrival first.
                    let rank = if topo {
                        (0, serial, Reverse(0))
                    } else {
                        (priority(id)?, 0, Reverse(serial))
                    };
                    queue.push((rank, id));
                }
                let Some((_, id)) = queue.pop() else {
                    break;
                };
                for parent in counted(&id, first) {
                    if let Some(count) = waiting.get_mut(&parent) {
                        *count -= 1;
                        if *count == 0 {
                            next.push(parent);
                        }
                    }
                }
                if visible.contains_key(&id) {
                    order.push(id);
                }
            }
            order.reverse();
            Some(order)
        } else {
            None
        };
        let mut ready = BinaryHeap::new();
        let mut topological = Vec::new();
        let mut queued = HashSet::new();
        let mut entries = Vec::new();
        for &(tip, _) in &tips {
            if visible.contains_key(&tip)
                && (!require_children || !children.contains_key(&tip))
                && queued.insert(tip)
            {
                if topo {
                    topological.push(tip);
                } else {
                    ready.push((priority(tip)?, Reverse(queued.len()), tip));
                }
            }
        }
        // Start with the most recent independent tip. Parents made ready
        // during traversal use the stack to keep each branch together.
        topological.sort_by_key(|id| nodes[id].time);
        let mut skip = walk.skip;
        let mut decorations = self.history_decorations(options.decorate)?;
        let mut traversed = 0;
        let mut simplified = HashMap::new();
        // Git reverses the selected commits before it looks at any diff, so
        // the diff filters neither extend the count nor see newer paths.
        let hold = walk.reverse && (options.follow || pickaxe.is_some());
        let mut held = Vec::new();
        let mut replayed = false;
        let mut full = false;
        loop {
            let next = if replayed || full {
                None
            } else if let Some(fixed) = &mut fixed {
                fixed.pop()
            } else if topo {
                topological.pop()
            } else {
                ready.pop().map(|(_, _, id)| id)
            };
            traversed += usize::from(next.is_some());
            let id = if let Some(id) = next {
                id
            } else {
                replayed = true;
                match held.pop() {
                    Some(id) => id,
                    None => break,
                }
            };
            let (parents, show, parent_count) = &visible[&id];
            let node = &nodes[&id];
            let source = sources[&id];
            let merge = node.parents.len() > 1;
            let mark = selection.as_ref().and_then(|selected| {
                selected.get(&id).and_then(|&(side, equivalent)| {
                    if equivalent {
                        Some(b'=')
                    } else if walk.left_right {
                        Some(if side == Side::Left { b'<' } else { b'>' })
                    } else if walk.cherry == PatchEquivalence::Mark {
                        Some(b'+')
                    } else {
                        None
                    }
                })
            });
            let selected = replayed
                || *show
                    && walk.selects_parent_count(*parent_count)
                    && selection
                        .as_ref()
                        .is_none_or(|selected| selected.contains_key(&id))
                    && filter.within_date_filter(node.time)
                    && filter.matches_with_mailmap(
                        &Commit::parse(&node.data, self.object_hash())?,
                        mailmap,
                    )?
                    && past_skip(&mut skip);
            if selected && hold && !replayed {
                held.push(id);
                full = held.len() == limit;
            } else if selected {
                // Only a commit that got this far passes a rename on.
                let track = options.follow.then(|| {
                    let path = followed.remove(&id);
                    path.unwrap_or_else(|| current.clone())
                });
                let mut renamed = None;
                if let Some(track) = &track {
                    current.clone_from(track);
                    let lines = if walk.first_parent {
                        node.parents.len().min(1)
                    } else {
                        node.parents.len()
                    };
                    for (index, parent) in node.parents[..lines].iter().enumerate() {
                        let old = nodes[parent].tree;
                        let local =
                            changes.between(Some(old), node.tree, std::slice::from_ref(track))?;
                        let mut path = track.clone();
                        if let Some(Change {
                            before: None,
                            after: Some(added),
                            ..
                        }) = local.get(track)
                            && let Some(origin) =
                                changes.follow_origin(old, node.tree, added, options)?
                        {
                            path.clone_from(&origin.0.from);
                            if index == 0 {
                                renamed = Some(origin);
                            }
                        }
                        if lines == 1 {
                            current.clone_from(&path);
                        }
                        followed.insert(*parent, path);
                    }
                }
                let mut pair = if trace.is_none()
                    && (!merge || walk.first_parent)
                    && (options.diff != HistoryDiff::None || pickaxe.is_some() || options.follow)
                {
                    let parent = node.parents.first().map(|id| nodes[id].tree);
                    if let Some(track) = &track {
                        changes.between(parent, node.tree, std::slice::from_ref(track))?
                    } else {
                        changes.between_listing(
                            parent,
                            node.tree,
                            &specs,
                            options.show_trees || options.find_object.is_some(),
                        )?
                    }
                } else {
                    Changes::new()
                };
                let classified = options.similarity.rewrites.is_some()
                    || options.similarity.copies.is_some()
                    || options.similarity.copies_harder;
                let mut detected = if (!classified || pickaxe.is_some() || options.follow)
                    && limiting.is_empty()
                    && !options.follow
                    && (pickaxe.is_some()
                        || matches!(
                            options.diff,
                            HistoryDiff::NameOnly
                                | HistoryDiff::NameStatus
                                | HistoryDiff::Patch
                                | HistoryDiff::StatPatch
                        )) {
                    changes.renames(&pair)?
                } else {
                    BTreeMap::new()
                };
                for (path, rename) in &detected {
                    let before = pair.remove(&rename.from).and_then(|row| row.before);
                    if let Some(after) = pair.get_mut(path) {
                        after.before = before;
                    }
                }
                if let (Some(path), Some((rename, source, copied))) = (&track, renamed)
                    && let Some(row) = pair.get_mut(path)
                {
                    row.before = Some(source);
                    row.copied = copied;
                    detected.insert(path.clone(), rename);
                }
                if let Some(pickaxe) = &mut pickaxe {
                    pair = pickaxe.filter(&mut changes.objects, pair, options.pickaxe_all)?;
                }
                if pickaxe.is_none() && !options.follow || !pair.is_empty() {
                    let (diff, files) = if let Some(trace) = &mut trace {
                        trace
                            .get_mut(&id)
                            .and_then(|row| row.output.take())
                            .ok_or_else(|| store_corrupt("Missing selected line history"))?
                    } else if classified
                        && options.diff != HistoryDiff::None
                        && !options.follow
                        && pickaxe.is_none()
                    {
                        render_classified_history(
                            self,
                            &mut changes.objects,
                            pair,
                            node.parents.first().map(|id| nodes[id].tree),
                            options.diff,
                            options.similarity,
                        )?
                    } else {
                        render_history_diff(
                            &mut changes.objects,
                            pair,
                            &detected,
                            options.diff,
                            Some(&mut abbreviations),
                        )?
                    };
                    let display_parents = if rewrite {
                        rewritten_parents(id, &visible, &cut, &mut simplified)?
                    } else {
                        node.parents.clone()
                    };
                    let lanes: Vec<_> = if rewrite {
                        let shown = display_parents.iter().copied();
                        shown.filter(|id| visible.contains_key(id)).collect()
                    } else {
                        let walked = parents.iter().copied();
                        walked.filter(|id| !off_path(id)).collect()
                    };
                    let graph_parents = (options.graph && lanes != display_parents)
                        .then(|| Box::from(lanes.as_slice()));
                    entries.push(HistoryEntry {
                        id,
                        shallow: node.shallow,
                        abbreviation: abbreviations.abbreviate(id)?,
                        source: tips[source].1.clone(),
                        data: node.data.clone(),
                        display_parents,
                        graph_parents,
                        decorations: decorations.remove(&id).unwrap_or_default(),
                        files,
                        name_status: options.diff == HistoryDiff::NameStatus,
                        diff,
                        mark,
                    });
                    if entries.len() == limit {
                        full = true;
                        break;
                    }
                }
            }
            if replayed {
                continue;
            }
            for &parent in parents {
                sources.entry(parent).or_insert(source);
                if fixed.is_some() {
                    continue;
                }
                let count = children
                    .get_mut(&parent)
                    .ok_or_else(|| store_corrupt("Missing commit parent edge"))?;
                *count -= 1;
                if (!require_children || *count == 0) && queued.insert(parent) {
                    if topo {
                        topological.push(parent);
                    } else {
                        ready.push((priority(parent)?, Reverse(queued.len()), parent));
                    }
                }
            }
        }
        if !full && traversed != visible.len() {
            return Err(store_corrupt("Cyclic commit history"));
        }
        if hold {
            entries.reverse();
        }
        if walk.boundary {
            let shown: HashSet<_> = entries.iter().map(|entry| entry.id).collect();
            let mut seen = HashSet::new();
            let mut uninteresting = Vec::new();
            let mut interesting = Vec::new();
            for entry in &entries {
                for parent in &nodes[&entry.id].parents {
                    if shown.contains(parent) || !seen.insert(*parent) {
                        continue;
                    }
                    if excluded.contains(parent) {
                        uninteresting.push(*parent);
                    } else {
                        interesting.push(*parent);
                    }
                }
            }
            uninteresting.sort_by_key(|id| Reverse(nodes[id].time));
            interesting.reverse();
            for id in uninteresting.into_iter().chain(interesting) {
                let node = nodes
                    .get(&id)
                    .ok_or_else(|| store_corrupt("Missing boundary commit"))?;
                entries.push(HistoryEntry {
                    id,
                    shallow: node.shallow,
                    abbreviation: abbreviations.abbreviate(id)?,
                    source: Vec::new(),
                    data: node.data.clone(),
                    display_parents: node.parents.clone(),
                    graph_parents: None,
                    decorations: decorations.remove(&id).unwrap_or_default(),
                    files: Vec::new(),
                    name_status: false,
                    diff: CommitDiff::default(),
                    mark: Some(b'-'),
                });
            }
        }
        if walk.reverse {
            entries.reverse();
        }
        Ok(entries)
    }

    /// Dense `u32` bitset commit-graph walk for `log` in default committer-date
    /// order. Reads zero commit objects for skipped commits and zero tree
    /// objects for Bloom-negative single-parent commits, verifying physical
    /// existence of visited rows via `covers_graph_positions`.
    #[allow(clippy::too_many_arguments)]
    fn history_walk_graph_fast(
        &self,
        common: &crate::fsx::Anchor,
        revisions: &[&BStr],
        options: &HistoryOptions<'_>,
        specs: &crate::pathspec::Pathspecs<'_>,
        filter: &mut Filter,
        pickaxe: &mut Option<ChangeFilter>,
        mailmap: Option<&Mailmap>,
        limits: GraphLimits,
    ) -> Result<Option<Vec<HistoryEntry>>, Error> {
        let walk = &options.walk;
        let paths = options.paths;
        let limit = walk.max_count.unwrap_or(usize::MAX);
        let read_changed_paths = self.config_bool("commitgraph.readchangedpaths")? != Some(false);
        let bloom_keys = if !paths.is_empty() && read_changed_paths {
            bloom_path_keys(specs)
        } else {
            None
        };
        let objects = common.sub(b"objects")?;
        if limit <= 256
            && paths.is_empty()
            && walk.skip == 0
            && !options.filters.selective(walk)
            && pickaxe.is_none()
            && !walk.has_ref_selectors()
            && revisions.len() <= 1
            && revisions.first().is_none_or(|r| *r == b"HEAD".as_slice())
            && WalkGraph::large_base(&objects, self.object_hash())?
        {
            return Ok(None);
        }
        let loaded = match &bloom_keys {
            Some(keys) => WalkGraph::load_deferred_for_paths(&objects, self.object_hash(), keys),
            None => WalkGraph::load_deferred(&objects, self.object_hash()),
        };
        let graph = match loaded {
            Ok(Some(graph)) => graph,
            Ok(None) | Err(crate::store::Error::Malformed("missing commit-graph chain layer")) => {
                return Ok(None);
            }
            Err(error) => return Err(error.into()),
        };
        let use_bloom = bloom_keys.is_some();
        match graph.verified_beside(|damaged| {
            self.history_walk_graph(
                &graph, damaged, use_bloom, common, revisions, options, specs, filter, pickaxe,
                mailmap, limits,
            )
        }) {
            Ok(entries) => entries,
            Err(crate::store::Error::Malformed("missing commit-graph chain layer")) => Ok(None),
            Err(error) => Err(error.into()),
        }
    }

    /// The walk of [`Self::history_walk_graph_fast`]. Its result is valid
    /// only once the graph is verified.
    #[allow(clippy::too_many_arguments)]
    fn history_walk_graph(
        &self,
        graph: &WalkGraph,
        damaged: &AtomicBool,
        use_bloom: bool,
        common: &crate::fsx::Anchor,
        revisions: &[&BStr],
        options: &HistoryOptions<'_>,
        specs: &crate::pathspec::Pathspecs<'_>,
        filter: &mut Filter,
        pickaxe: &mut Option<ChangeFilter>,
        mailmap: Option<&Mailmap>,
        limits: GraphLimits,
    ) -> Result<Option<Vec<HistoryEntry>>, Error> {
        let walk = &options.walk;
        let paths = options.paths;
        let limit = walk.max_count.unwrap_or(usize::MAX);
        let refs = if revisions.iter().all(|r| *r == b"HEAD".as_slice()) {
            self.inner.head_view()?
        } else {
            self.inner.lookup_view()?
        };
        let resolve_pos = |raw: &[u8]| -> Result<Option<u32>, Error> {
            let name = if raw.is_empty() {
                b"HEAD".as_slice()
            } else {
                raw
            };
            if let Ok(id) = ObjectId::from_hex(name)
                && id.kind() == self.object_hash()
            {
                return Ok(graph.position(id.oid()));
            }
            if name.contains(&b':')
                || name.contains(&b'~')
                || name.contains(&b'^')
                || name.contains(&b'@')
            {
                return Ok(None);
            }
            Ok(self
                .inner
                .resolve_name_only(name, &refs)?
                .and_then(|oid| graph.position(oid)))
        };

        let mut tips: Vec<(u32, Vec<u8>)> = Vec::new();
        let mut excludes: Vec<u32> = Vec::new();
        for &revision in revisions {
            let raw: &[u8] = revision.as_ref();
            if raw.contains(&b':') || raw.windows(3).any(|p| p == b"^{/") {
                return Ok(None);
            }
            if let Some(negative) = raw.strip_prefix(b"^") {
                let Some(pos) = resolve_pos(negative)? else {
                    return Ok(None);
                };
                excludes.push(pos);
            } else if let Some(i) = raw.windows(2).position(|pair| pair == b"..") {
                if raw[i..].starts_with(b"...") {
                    return Ok(None);
                }
                let Some(left) = resolve_pos(&raw[..i])? else {
                    return Ok(None);
                };
                excludes.push(left);
                let name = raw
                    .get(i + 2..)
                    .filter(|name| !name.is_empty())
                    .unwrap_or(b"HEAD");
                let Some(right) = resolve_pos(name)? else {
                    return Ok(None);
                };
                tips.push((right, name.to_vec()));
            } else {
                let Some(pos) = resolve_pos(raw)? else {
                    return Ok(None);
                };
                tips.push((pos, raw.to_vec()));
            }
        }
        if revisions.is_empty() && !walk.has_ref_selectors() {
            let Some(pos) = resolve_pos(b"HEAD")? else {
                return Ok(None);
            };
            tips.push((pos, b"HEAD".to_vec()));
        }
        for (id, name) in self.history_refs(walk)? {
            let Some(pos) = graph.position(id.oid()) else {
                return Ok(None);
            };
            tips.push((
                pos,
                if name.is_empty() {
                    b"HEAD".to_vec()
                } else {
                    name
                },
            ));
        }
        let mut seen_tips = BitSet::with_bits(graph.len());
        tips.retain(|(pos, _)| seen_tips.insert(*pos));

        let mut visited = BitSet::with_bits(graph.len());
        let mut rows = 0usize;
        let mut edges = 0usize;
        let mut mark_visited = |pos: u32| -> Result<(), Error> {
            if damaged.load(Ordering::Relaxed) {
                return Err(store_corrupt("damaged commit-graph"));
            }
            if visited.insert(pos) {
                rows += 1;
                edges = edges.saturating_add(graph.parents(pos).len());
                if rows > limits.max_commits || edges > limits.max_parent_links {
                    return Err(store_corrupt("History query limit exceeded"));
                }
            }
            Ok(())
        };

        let mut excluded = if excludes.is_empty() {
            BitSet::default()
        } else {
            BitSet::with_bits(graph.len())
        };
        if !excludes.is_empty() {
            let mut stack = excludes;
            while let Some(pos) = stack.pop() {
                if !excluded.insert(pos) {
                    continue;
                }
                mark_visited(pos)?;
                for &parent in graph.parents(pos).iter() {
                    if !excluded.contains(parent) {
                        stack.push(parent);
                    }
                }
            }
        }

        let mut objects = InspectionObjects::new(self, common)?;
        let mut changes = TreeChanges::new(self)?;
        let mut abbreviations = self.abbreviations(options.abbreviation)?;
        let mut decorations = self.history_decorations(options.decorate)?;
        let mut ready = BinaryHeap::new();
        let mut queued = BitSet::with_bits(graph.len());
        let mut sources = HashMap::new();
        let multi_tip = tips.len() > 1;
        let mut serial = 0usize;
        for (index, &(pos, _)) in tips.iter().enumerate() {
            if multi_tip {
                sources.entry(pos).or_insert(index);
            }
            if !excluded.contains(pos) && !filter.too_old(graph.time(pos)) && queued.insert(pos) {
                serial += 1;
                ready.push((graph.time(pos), Reverse(serial), pos));
            }
        }

        let mut eval_cache: HashMap<u32, (bool, Vec<u32>)> = HashMap::new();
        let mut simplified_cache: HashMap<u32, Option<u32>> = HashMap::new();
        let classified = options.similarity.rewrites.is_some()
            || options.similarity.copies.is_some()
            || options.similarity.copies_harder;
        let mut skip = walk.skip;
        let mut entries = Vec::new();
        let mut commit_bytes = 0usize;

        while let Some((time, _, pos)) = ready.pop() {
            mark_visited(pos)?;
            if filter.too_old(time) {
                continue;
            }
            let raw_parents = graph.parents(pos);
            let (show, follow): (bool, Vec<u32>) = if paths.is_empty() {
                let take = if walk.first_parent {
                    raw_parents.len().min(1)
                } else {
                    raw_parents.len()
                };
                (true, raw_parents[..take].to_vec())
            } else {
                eval_graph_path(
                    graph,
                    pos,
                    walk.first_parent,
                    use_bloom,
                    specs,
                    &mut changes,
                    &mut eval_cache,
                )?
            };
            let source = if multi_tip { sources[&pos] } else { 0 };
            if show
                && walk.selects_parent_count(raw_parents.len())
                && filter.within_date_filter(time)
            {
                let id: ObjectId = graph.id(pos).into();
                let mut loaded_data: Option<Vec<u8>> = None;
                let ensure_commit = |objects: &mut InspectionObjects,
                                     loaded: &mut Option<Vec<u8>>,
                                     bytes: &mut usize|
                 -> Result<Option<()>, Error> {
                    if loaded.is_some() {
                        return Ok(Some(()));
                    }
                    let (kind, data) = objects.read(id)?;
                    if kind != ObjectKind::Commit {
                        return Err(Error::UnexpectedKind {
                            expected: ObjectKind::Commit,
                            actual: kind,
                        });
                    }
                    *bytes = bytes.saturating_add(data.len());
                    if *bytes > 512 * 1024 * 1024 {
                        return Err(store_corrupt("History query limit exceeded"));
                    }
                    let commit = Commit::parse(&data, self.object_hash())?;
                    if commit.committer.seconds != time
                        || commit.tree.oid() != graph.tree(pos)?
                        || !commit
                            .parents
                            .iter()
                            .map(|p| p.oid())
                            .eq(raw_parents.iter().map(|&p| graph.id(p)))
                    {
                        return Ok(None);
                    }
                    *loaded = Some(data);
                    Ok(Some(()))
                };

                let mut matched = true;
                if options.filters.requires_commit() {
                    if ensure_commit(&mut objects, &mut loaded_data, &mut commit_bytes)?.is_none() {
                        return Ok(None);
                    }
                    if let Some(data) = loaded_data.as_deref() {
                        let commit = Commit::parse(data, self.object_hash())?;
                        matched = filter.matches_with_mailmap(&commit, mailmap)?;
                    }
                }
                if matched && past_skip(&mut skip) {
                    let merge = raw_parents.len() > 1;
                    let tree: ObjectId = graph.tree(pos)?.into();
                    let first_parent_tree = raw_parents
                        .first()
                        .map(|&p| graph.tree(p).map(ObjectId::from))
                        .transpose()?;
                    let mut pair = if (!merge || walk.first_parent)
                        && (options.diff != HistoryDiff::None || pickaxe.is_some())
                    {
                        changes.between_listing(
                            first_parent_tree,
                            tree,
                            specs,
                            options.show_trees || options.find_object.is_some(),
                        )?
                    } else {
                        Changes::new()
                    };
                    let detected = if (!classified || pickaxe.is_some())
                        && paths.is_empty()
                        && (pickaxe.is_some()
                            || matches!(
                                options.diff,
                                HistoryDiff::NameOnly
                                    | HistoryDiff::NameStatus
                                    | HistoryDiff::Patch
                                    | HistoryDiff::StatPatch
                            )) {
                        changes.renames(&pair)?
                    } else {
                        BTreeMap::new()
                    };
                    for (path, rename) in &detected {
                        let before = pair.remove(&rename.from).and_then(|row| row.before);
                        if let Some(after) = pair.get_mut(path) {
                            after.before = before;
                        }
                    }
                    if let Some(pickaxe) = pickaxe.as_mut() {
                        pair = pickaxe.filter(&mut changes.objects, pair, options.pickaxe_all)?;
                    }
                    if pickaxe.is_none() || !pair.is_empty() {
                        if ensure_commit(&mut objects, &mut loaded_data, &mut commit_bytes)?
                            .is_none()
                        {
                            return Ok(None);
                        }
                        let Some(data) = loaded_data else {
                            return Ok(None);
                        };
                        let (diff, files) =
                            if classified && options.diff != HistoryDiff::None && pickaxe.is_none()
                            {
                                render_classified_history(
                                    self,
                                    &mut changes.objects,
                                    pair,
                                    first_parent_tree,
                                    options.diff,
                                    options.similarity,
                                )?
                            } else {
                                render_history_diff(
                                    &mut changes.objects,
                                    pair,
                                    &detected,
                                    options.diff,
                                    Some(&mut abbreviations),
                                )?
                            };
                        let display_parents = if paths.is_empty() || !walk.include_parents {
                            raw_parents
                                .iter()
                                .map(|&pos| graph.id(pos).into())
                                .collect()
                        } else {
                            resolve_graph_display_parents(
                                graph,
                                &follow,
                                &excluded,
                                filter,
                                walk.first_parent,
                                use_bloom,
                                specs,
                                &mut changes,
                                &mut eval_cache,
                                &mut simplified_cache,
                                &mut mark_visited,
                            )?
                        };
                        entries.push(HistoryEntry {
                            id,
                            shallow: false,
                            abbreviation: abbreviations.abbreviate(id)?,
                            source: tips[source].1.clone(),
                            data,
                            display_parents,
                            graph_parents: None,
                            decorations: decorations.remove(&id).unwrap_or_default(),
                            files,
                            name_status: options.diff == HistoryDiff::NameStatus,
                            diff,
                            mark: None,
                        });
                        if entries.len() == limit {
                            break;
                        }
                    }
                }
            }
            for &parent in &follow {
                if excluded.contains(parent) || filter.too_old(graph.time(parent)) {
                    continue;
                }
                if multi_tip {
                    sources.entry(parent).or_insert(source);
                }
                if queued.insert(parent) {
                    serial += 1;
                    ready.push((graph.time(parent), Reverse(serial), parent));
                }
            }
        }
        if rows != 0 {
            let db = self.inner.object_database()?;
            if !db.covers_graph_positions(graph, &visited.set_positions())? {
                return Ok(None);
            }
        }
        if walk.reverse {
            entries.reverse();
        }
        Ok(Some(entries))
    }

    /// Lazy committer-date priority walk when no commit-graph is active and
    /// `max_count` is set, avoiding reading the entire reachable history.
    #[allow(clippy::too_many_arguments)]
    fn history_lazy_odb_fast(
        &self,
        tips: &[LogTip],
        mut overrides: crate::graph::ParentOverrides,
        options: &HistoryOptions<'_>,
        specs: &crate::pathspec::Pathspecs<'_>,
        objects: &mut InspectionObjects,
        changes: &mut TreeChanges,
        filter: &mut Filter,
        pickaxe: &mut Option<ChangeFilter>,
        abbreviations: &mut crate::log_show::Abbreviations,
        mailmap: Option<&Mailmap>,
        limits: GraphLimits,
    ) -> Result<Vec<HistoryEntry>, Error> {
        let walk = &options.walk;
        let limit = walk.max_count.unwrap_or(usize::MAX);
        let mut nodes: IdMap<Node> = IdMap::default();
        let mut edges = 0usize;
        let mut bytes = 0usize;
        let hash = self.object_hash();
        let mut load = |id: ObjectId, nodes: &mut IdMap<Node>| -> Result<(), Error> {
            if nodes.contains_key(&id) {
                return Ok(());
            }
            let (kind, data) = objects.read(id)?;
            if kind != ObjectKind::Commit {
                return Err(Error::UnexpectedKind {
                    expected: ObjectKind::Commit,
                    actual: kind,
                });
            }
            let commit = Commit::parse(&data, hash)?;
            let time = commit.committer.seconds;
            let tree = commit.tree;
            let parents = overrides.take_parents(id, commit.parents);
            edges = edges.saturating_add(parents.len());
            bytes = bytes.saturating_add(data.len());
            if nodes.len() >= limits.max_commits
                || edges > limits.max_parent_links
                || bytes > 512 * 1024 * 1024
            {
                return Err(store_corrupt("History query limit exceeded"));
            }
            nodes.insert(
                id,
                Node {
                    shallow: overrides.is_shallow(id),
                    data,
                    parents,
                    time,
                    tree,
                },
            );
            Ok(())
        };

        let mut sources = IdMap::default();
        let mut ready = BinaryHeap::new();
        let mut queued = IdMap::default();
        for (index, &(tip, _)) in tips.iter().enumerate() {
            sources.entry(tip).or_insert(index);
            load(tip, &mut nodes)?;
            let time = nodes[&tip].time;
            if !filter.too_old(time) && queued.insert(tip, ()).is_none() {
                ready.push((time, Reverse(queued.len()), tip));
            }
        }
        let mut decorations = self.history_decorations(options.decorate)?;
        let classified = options.similarity.rewrites.is_some()
            || options.similarity.copies.is_some()
            || options.similarity.copies_harder;
        let mut skip = walk.skip;
        let mut entries = Vec::new();

        while let Some((time, _, id)) = ready.pop() {
            if filter.too_old(time) {
                continue;
            }
            let source = sources[&id];
            let all_parents = nodes[&id].parents.clone();
            let follow_len = if walk.first_parent {
                all_parents.len().min(1)
            } else {
                all_parents.len()
            };
            let follow = &all_parents[..follow_len];
            let merge = all_parents.len() > 1;
            if walk.selects_parent_count(all_parents.len())
                && filter.within_date_filter(time)
                && (!options.filters.requires_commit()
                    || filter
                        .matches_with_mailmap(&Commit::parse(&nodes[&id].data, hash)?, mailmap)?)
                && past_skip(&mut skip)
            {
                let first_parent_tree = if (!merge || walk.first_parent)
                    && (options.diff != HistoryDiff::None || pickaxe.is_some())
                {
                    if let Some(&p) = all_parents.first() {
                        load(p, &mut nodes)?;
                        Some(nodes[&p].tree)
                    } else {
                        None
                    }
                } else {
                    None
                };
                let mut pair = if (!merge || walk.first_parent)
                    && (options.diff != HistoryDiff::None || pickaxe.is_some())
                {
                    changes.between_listing(
                        first_parent_tree,
                        nodes[&id].tree,
                        specs,
                        options.show_trees || options.find_object.is_some(),
                    )?
                } else {
                    Changes::new()
                };
                let detected = if (!classified || pickaxe.is_some())
                    && (pickaxe.is_some()
                        || matches!(
                            options.diff,
                            HistoryDiff::NameOnly
                                | HistoryDiff::NameStatus
                                | HistoryDiff::Patch
                                | HistoryDiff::StatPatch
                        )) {
                    changes.renames(&pair)?
                } else {
                    BTreeMap::new()
                };
                for (path, rename) in &detected {
                    let before = pair.remove(&rename.from).and_then(|row| row.before);
                    if let Some(after) = pair.get_mut(path) {
                        after.before = before;
                    }
                }
                if let Some(pickaxe) = pickaxe.as_mut() {
                    pair = pickaxe.filter(&mut changes.objects, pair, options.pickaxe_all)?;
                }
                if pickaxe.is_none() || !pair.is_empty() {
                    let (diff, files) =
                        if classified && options.diff != HistoryDiff::None && pickaxe.is_none() {
                            render_classified_history(
                                self,
                                &mut changes.objects,
                                pair,
                                first_parent_tree,
                                options.diff,
                                options.similarity,
                            )?
                        } else {
                            render_history_diff(
                                &mut changes.objects,
                                pair,
                                &detected,
                                options.diff,
                                Some(abbreviations),
                            )?
                        };
                    entries.push(HistoryEntry {
                        id,
                        shallow: nodes[&id].shallow,
                        abbreviation: abbreviations.abbreviate(id)?,
                        source: tips[source].1.clone(),
                        data: std::mem::take(
                            &mut nodes
                                .get_mut(&id)
                                .ok_or_else(|| store_corrupt("missing log node"))?
                                .data,
                        ),
                        display_parents: all_parents.clone(),
                        graph_parents: None,
                        decorations: decorations.remove(&id).unwrap_or_default(),
                        files,
                        name_status: options.diff == HistoryDiff::NameStatus,
                        diff,
                        mark: None,
                    });
                    if entries.len() == limit {
                        break;
                    }
                }
            }
            for &parent in follow {
                sources.entry(parent).or_insert(source);
                if queued.insert(parent, ()).is_none() {
                    load(parent, &mut nodes)?;
                    let parent_time = nodes[&parent].time;
                    if !filter.too_old(parent_time) {
                        ready.push((parent_time, Reverse(queued.len()), parent));
                    }
                }
            }
        }
        if walk.reverse {
            entries.reverse();
        }
        Ok(entries)
    }

    /// Commits selected by graph-only revision options, with their side
    /// and patch equivalence. `None` when no such option is active.
    fn log_graph_selection(
        &self,
        revisions: &[&BStr],
        walk: &RevListOptions,
        since: Option<i64>,
    ) -> Result<Option<GraphSelection>, Error> {
        if !walk.uses_graph_selection() && !walk.left_right {
            return Ok(None);
        }
        let options = RevListOptions {
            read_grafts: true,
            all: walk.all,
            branches: walk.branches,
            tags: walk.tags,
            remotes: walk.remotes,
            first_parent: walk.first_parent,
            cherry: walk.cherry,
            ancestry_path: walk.ancestry_path,
            ancestry_path_commits: walk.ancestry_path_commits.clone(),
            left_only: walk.left_only,
            right_only: walk.right_only,
            ..RevListOptions::default()
        };
        let head = [BStr::new(b"HEAD")];
        let revisions = if revisions.is_empty() && !walk.has_ref_selectors() {
            &head[..]
        } else {
            revisions
        };
        let filters = FilterOptions {
            since,
            ..FilterOptions::default()
        };
        let limits = GraphLimits::default();
        let listed = self.rev_list_filtered(revisions, &options, limits, &filters)?;
        Ok(Some(
            listed
                .commits
                .into_iter()
                .map(|entry| (entry.id, (entry.side, entry.equivalent)))
                .collect(),
        ))
    }

    fn log_tips(
        &self,
        revisions: &[&BStr],
        walk: &RevListOptions,
    ) -> Result<(Vec<LogTip>, Vec<ObjectId>), Error> {
        let mut tips = Vec::new();
        let mut excludes = Vec::new();
        let resolve = |name: &[u8]| {
            self.commit_id(BStr::new(if name.is_empty() {
                b"HEAD".as_slice()
            } else {
                name
            }))
        };
        for revision in revisions {
            let raw: &[u8] = revision.as_ref();
            if let Some(negative) = raw.strip_prefix(b"^") {
                excludes.push(resolve(negative)?);
            } else if let Some(i) = raw.windows(2).position(|pair| pair == b"..") {
                if raw[i..].starts_with(b"...") {
                    let left = if i == 0 { b"HEAD" } else { &raw[..i] };
                    let right = if raw.len() == i + 3 {
                        b"HEAD"
                    } else {
                        &raw[i + 3..]
                    };
                    let left = BStr::new(left);
                    let right = BStr::new(right);
                    tips.extend([
                        (self.commit_id(left)?, left.to_vec()),
                        (self.commit_id(right)?, right.to_vec()),
                    ]);
                    excludes.extend(self.merge_bases(left, right, GraphLimits::default())?);
                } else {
                    excludes.push(resolve(&raw[..i])?);
                    let name = raw
                        .get(i + 2..)
                        .filter(|name| !name.is_empty())
                        .unwrap_or(b"HEAD");
                    tips.push((resolve(name)?, name.to_vec()));
                }
            } else {
                tips.push((resolve(raw)?, raw.to_vec()));
            }
        }
        if revisions.is_empty() && !walk.has_ref_selectors() {
            tips.push((resolve(b"HEAD")?, b"HEAD".to_vec()));
        }
        let db = self.inner.object_database()?;
        let mut reader = ReadSession::new(&db);
        for (id, name) in self.history_refs(walk)? {
            let (oid, object) = reader.peel(id.oid(), None)?;
            if object.kind == ObjectKind::Commit.kernel() {
                tips.push((
                    oid.into(),
                    if name.is_empty() {
                        b"HEAD".to_vec()
                    } else {
                        name
                    },
                ));
            }
        }
        let mut seen = HashSet::new();
        tips.retain(|(tip, _)| seen.insert(*tip));
        Ok((tips, excludes))
    }

    pub(crate) fn log_decorations(
        &self,
        style: Decorate,
    ) -> Result<HashMap<ObjectId, Vec<Vec<u8>>>, Error> {
        self.collect_decorations(style, |label, _| label)
    }

    pub(crate) fn history_decorations(
        &self,
        style: Decorate,
    ) -> Result<HashMap<ObjectId, Vec<Decoration>>, Error> {
        self.collect_decorations(style, |label, kind| Decoration { label, kind })
    }

    fn collect_decorations<T>(
        &self,
        style: Decorate,
        make: impl Fn(Vec<u8>, DecorationKind) -> T,
    ) -> Result<HashMap<ObjectId, Vec<T>>, Error> {
        let mut result = HashMap::<_, Vec<T>>::new();
        if style == Decorate::No {
            return Ok(result);
        }
        let (branch, head) = self.inner.head_reference()?;
        let shorten = |name: &[u8]| -> Vec<u8> {
            if style == Decorate::Short {
                for prefix in [b"refs/heads/".as_slice(), b"refs/tags/", b"refs/remotes/"] {
                    if let Some(name) = name.strip_prefix(prefix) {
                        return name.to_vec();
                    }
                }
            }
            name.to_vec()
        };
        if let Some(head) = head {
            let label = branch.as_ref().map_or_else(
                || b"HEAD".to_vec(),
                |name| [b"HEAD -> ", shorten(name).as_slice()].concat(),
            );
            result
                .entry(head.into())
                .or_default()
                .push(make(label, DecorationKind::Head));
        }
        let db = self.inner.object_database()?;
        let mut reader = ReadSession::new(&db);
        let refs = self.inner.query_refs(
            |name| {
                [b"refs/heads/".as_slice(), b"refs/tags/", b"refs/remotes/"]
                    .iter()
                    .any(|prefix| name.starts_with(prefix))
                    || name == b"refs/stash"
            },
            true,
        )?;
        for reference in refs.into_iter().rev() {
            if branch.as_deref() == Some(reference.name.as_slice()) {
                continue;
            }
            let (id, object) = reader.peel(reference.oid, None)?;
            if object.kind == ObjectKind::Commit.kernel() {
                let name = shorten(&reference.name);
                let (label, kind) = if reference.name.starts_with(b"refs/tags/") {
                    ([b"tag: ", name.as_slice()].concat(), DecorationKind::Tag)
                } else if reference.name.starts_with(b"refs/remotes/") {
                    (name, DecorationKind::Remote)
                } else if reference.name == b"refs/stash" {
                    (name, DecorationKind::Stash)
                } else {
                    (name, DecorationKind::Branch)
                };
                result.entry(id.into()).or_default().push(make(label, kind));
            }
        }
        Ok(result)
    }
}

pub(crate) fn render_classified_history(
    repo: &Repository,
    objects: &mut InspectionObjects,
    changes: Changes,
    old_tree: Option<ObjectId>,
    style: HistoryDiff,
    options: crate::SimilarityOptions,
) -> Result<(CommitDiff, Vec<FileChange>), Error> {
    use crate::{
        DiffChange, DiffReport,
        diff::{classify_similarity, render_classified},
        diff_options::{ContentDiff, DiffAlgorithm},
    };

    let additional = if options.copies_harder && changes.values().any(|row| row.before.is_none()) {
        old_tree
            .map(|id| repo.tree_entries_at(&repo.common_anchor()?, id))
            .transpose()?
            .unwrap_or_default()
    } else {
        Vec::new()
    };
    let mut old: BTreeMap<_, _> = additional
        .iter()
        .map(|entry| (entry.path.as_slice(), entry))
        .collect();
    let mut new = BTreeMap::new();
    let mut rows = Vec::new();
    for (path, row) in &changes {
        let (before, after) = (row.before.as_ref(), row.after.as_ref());
        old.extend(before.map(|entry| (path.as_slice(), entry)));
        new.extend(after.map(|entry| (path.as_slice(), entry)));
        let code = match (before, after) {
            (None, Some(_)) => b'A',
            (Some(_), None) => b'D',
            (Some(a), Some(b)) if a.mode & 0o170000 != b.mode & 0o170000 => b'T',
            _ => b'M',
        };
        rows.push(DiffChange {
            path: path.clone(),
            code,
            rename: None,
            dissimilarity: None,
        });
    }
    classify_similarity(
        &mut rows,
        &old,
        &new,
        Some(options.copies.unwrap_or(50)),
        options,
        |_| false,
        |entry, _| Ok(diff_blob(objects, entry)?.data),
    )?;
    let mut result = DiffReport::default();
    let mut files = Vec::new();
    let content = ContentDiff {
        algorithm: repo
            .config_value("diff.algorithm")
            .map(DiffAlgorithm::parse)
            .transpose()?,
        abbreviation: Some(7),
        ..ContentDiff::default()
    };
    for change in rows {
        let from = change
            .rename
            .as_ref()
            .map_or(change.path.as_slice(), |pair| &pair.from);
        match style {
            HistoryDiff::None => break,
            HistoryDiff::NameOnly | HistoryDiff::NameStatus => {
                files.push(FileChange {
                    path: change.path,
                    before: change.rename.as_ref().map(|pair| pair.from.clone()),
                    status: change.code,
                    score: change
                        .rename
                        .as_ref()
                        .map(|pair| pair.score)
                        .or(change.dissimilarity)
                        .unwrap_or_default(),
                });
            }
            HistoryDiff::Patch | HistoryDiff::Stat | HistoryDiff::StatPatch => {
                let mut version = |entry: &&IndexEntry| diff_blob(objects, entry);
                let before = old
                    .get(from)
                    .filter(|_| change.code != b'A')
                    .map(&mut version)
                    .transpose()?;
                let after = new
                    .get(change.path.as_slice())
                    .map(&mut version)
                    .transpose()?;
                render_classified(
                    &mut result,
                    &change,
                    before.as_ref(),
                    after.as_ref(),
                    style,
                    content,
                )?;
            }
        }
    }
    Ok((result.diff, files))
}

pub(crate) fn render_history_diff(
    objects: &mut InspectionObjects,
    changes: Changes,
    renames: &BTreeMap<Vec<u8>, crate::Rename>,
    style: HistoryDiff,
    mut abbreviations: Option<&mut crate::log_show::Abbreviations>,
) -> Result<(CommitDiff, Vec<FileChange>), Error> {
    let mut diff = CommitDiff::default();
    let mut files = Vec::new();
    for (path, row) in changes {
        if row
            .before
            .iter()
            .chain(&row.after)
            .any(|e| e.mode == 0o040000)
            && matches!(
                style,
                HistoryDiff::Patch | HistoryDiff::Stat | HistoryDiff::StatPatch
            )
        {
            continue;
        }
        let rename = renames.get(&path);
        match style {
            HistoryDiff::None => break,
            HistoryDiff::NameOnly | HistoryDiff::NameStatus => {
                let status = match (&row.before, &row.after) {
                    _ if row.copied => b'C',
                    _ if rename.is_some() => b'R',
                    (None, Some(_)) => b'A',
                    (Some(_), None) => b'D',
                    (Some(a), Some(b)) if a.mode & 0o170000 != b.mode & 0o170000 => b'T',
                    _ => b'M',
                };
                files.push(FileChange {
                    path,
                    before: rename.map(|r| r.from.clone()),
                    status,
                    score: rename.map_or(0, |r| r.score),
                });
            }
            HistoryDiff::Patch | HistoryDiff::Stat | HistoryDiff::StatPatch => {
                let (old, new) =
                    crate::diff::diff_blob_pair(objects, row.before.as_ref(), row.after.as_ref())?;
                if matches!(style, HistoryDiff::Stat | HistoryDiff::StatPatch) {
                    let mut stat = file_stat(path.clone(), old.as_ref(), new.as_ref());
                    stat.from = rename.map(|r| r.from.clone());
                    diff.stats.push(stat);
                    if style == HistoryDiff::Stat {
                        continue;
                    }
                }
                if rename.is_none()
                    && old
                        .as_ref()
                        .zip(new.as_ref())
                        .is_some_and(|(a, b)| a.mode & 0o170000 != b.mode & 0o170000)
                {
                    render_change(
                        &mut diff.patch,
                        &path,
                        old.as_ref(),
                        None,
                        None,
                        false,
                        abbreviations.as_deref_mut(),
                    )?;
                    render_change(
                        &mut diff.patch,
                        &path,
                        None,
                        new.as_ref(),
                        None,
                        false,
                        abbreviations.as_deref_mut(),
                    )?;
                } else {
                    render_change(
                        &mut diff.patch,
                        &path,
                        old.as_ref(),
                        new.as_ref(),
                        rename,
                        row.copied,
                        abbreviations.as_deref_mut(),
                    )?;
                }
            }
        }
    }
    Ok((diff, files))
}

fn eval_graph_path(
    graph: &WalkGraph,
    pos: u32,
    first_parent: bool,
    use_bloom: bool,
    specs: &crate::pathspec::Pathspecs<'_>,
    changes: &mut TreeChanges,
    cache: &mut HashMap<u32, (bool, Vec<u32>)>,
) -> Result<(bool, Vec<u32>), Error> {
    if let Some(cached) = cache.get(&pos) {
        return Ok(cached.clone());
    }
    let raw_parents = graph.parents(pos);
    let parents = if first_parent {
        &raw_parents[..raw_parents.len().min(1)]
    } else {
        &raw_parents[..]
    };
    let result =
        if parents.len() == 1 && raw_parents.len() == 1 && use_bloom && graph.unchanged(pos) {
            (false, vec![parents[0]])
        } else {
            let tree: ObjectId = graph.tree(pos)?.into();
            if parents.is_empty() {
                let show = !changes.between_with(None, tree, specs)?.is_empty();
                (show, Vec::new())
            } else {
                let mut same_parent = None;
                for &p in parents {
                    let parent_tree: ObjectId = graph.tree(p)?.into();
                    if changes
                        .between_with(Some(parent_tree), tree, specs)?
                        .is_empty()
                    {
                        same_parent = Some(p);
                        break;
                    }
                }
                match same_parent {
                    Some(p) => (false, vec![p]),
                    None => (true, parents.to_vec()),
                }
            }
        };
    cache.insert(pos, result.clone());
    Ok(result)
}

#[allow(clippy::too_many_arguments)]
fn resolve_graph_display_parents(
    graph: &WalkGraph,
    follow: &[u32],
    excluded: &BitSet,
    filter: &Filter,
    first_parent: bool,
    use_bloom: bool,
    specs: &crate::pathspec::Pathspecs<'_>,
    changes: &mut TreeChanges,
    eval_cache: &mut HashMap<u32, (bool, Vec<u32>)>,
    simplified: &mut HashMap<u32, Option<u32>>,
    mark_visited: &mut impl FnMut(u32) -> Result<(), Error>,
) -> Result<Vec<ObjectId>, Error> {
    let mut result = Vec::new();
    let mut seen = HashSet::new();
    for &parent in follow {
        let mut current = parent;
        let mut chain = Vec::new();
        let destination = loop {
            // A parent outside the range ends the search and is kept.
            if excluded.contains(current) {
                break Some(current);
            }
            if filter.too_old(graph.time(current)) {
                break None;
            }
            if let Some(&dest) = simplified.get(&current) {
                break dest;
            }
            mark_visited(current)?;
            let (show, next_parents) = eval_graph_path(
                graph,
                current,
                first_parent,
                use_bloom,
                specs,
                changes,
                eval_cache,
            )?;
            if show {
                break Some(current);
            }
            if next_parents.len() == 1 {
                if chain.len() >= graph.len() {
                    return Err(store_corrupt("Cyclic simplified commit history"));
                }
                chain.push(current);
                current = next_parents[0];
            } else {
                break None;
            }
        };
        simplified.extend(chain.into_iter().map(|p| (p, destination)));
        if let Some(dest) = destination {
            let id: ObjectId = graph.id(dest).into();
            if seen.insert(id) {
                result.push(id);
            }
        }
    }
    Ok(result)
}

/// The nearest shown commit behind each parent of `id`. `cut` holds the
/// parents of commits at the edge of the range. A parent outside the range
/// ends the search and is kept.
fn rewritten_parents(
    id: ObjectId,
    visible: &HashMap<ObjectId, (Vec<ObjectId>, bool, usize)>,
    cut: &HashMap<ObjectId, Vec<ObjectId>>,
    simplified: &mut HashMap<ObjectId, Option<ObjectId>>,
) -> Result<Vec<ObjectId>, Error> {
    let edges = |id: &ObjectId| {
        let (parents, show, _) = visible.get(id)?;
        Some((cut.get(id).unwrap_or(parents).as_slice(), *show))
    };
    let mut result = Vec::new();
    let mut seen = HashSet::new();
    for &parent in edges(&id).map_or(&[][..], |(parents, _)| parents) {
        let mut current = parent;
        let mut chain = Vec::new();
        let destination = loop {
            if let Some(destination) = simplified.get(&current) {
                break *destination;
            }
            match edges(&current) {
                None | Some((_, true)) => break Some(current),
                Some(([next], false)) => {
                    if chain.len() >= visible.len() {
                        return Err(store_corrupt("Cyclic simplified commit history"));
                    }
                    chain.push(current);
                    current = *next;
                }
                _ => break None,
            }
        };
        simplified.extend(chain.into_iter().map(|id| (id, destination)));
        if let Some(id) = destination
            && seen.insert(id)
        {
            result.push(id);
        }
    }
    Ok(result)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bounded_selective_logs_keep_graph_filtering() {
        let mut walk = RevListOptions {
            max_count: Some(1),
            ..Default::default()
        };
        let filters = FilterOptions::default();
        assert!(!filters.selective(&walk));
        walk.merges = true;
        assert!(filters.selective(&walk));
        walk.merges = false;
        walk.max_parents = Some(0);
        assert!(filters.selective(&walk));
        walk.max_parents = None;
        for filter in [
            FilterOptions {
                since: Some(1),
                ..Default::default()
            },
            FilterOptions {
                since_as_filter: Some(1),
                ..Default::default()
            },
            FilterOptions {
                until: Some(1),
                ..Default::default()
            },
            FilterOptions {
                grep: vec![b"rare".to_vec()],
                ..Default::default()
            },
        ] {
            assert!(filter.selective(&walk));
        }
    }

    #[test]
    fn pickaxe_scans_each_blob_once_and_skips_equal_subtrees() -> Result<(), Error> {
        let root = tempfile::tempdir()?;
        let repo = crate::write::init(root.path(), &crate::write::InitOptions::default())?;
        let old = repo.write_blob(b"abababa\n")?;
        let new = repo.write_blob(b"abababab")?;
        let other = repo.write_blob(b"ababxxxx")?;
        for size in [10, 100, 1000] {
            let rows = (0..size)
                .map(|i| format!("100644 blob {old}\t{i:04}\n"))
                .collect::<String>();
            let subtree = repo.mktree(rows.as_bytes(), false, false)?;
            let tree = |id| {
                repo.mktree(
                    format!("040000 tree {subtree}\tstatic\n100644 blob {id}\tedit\n").as_bytes(),
                    false,
                    false,
                )
            };
            let a = tree(old)?;
            let b = tree(new)?;
            let c = tree(other)?;
            let mut changes = TreeChanges::new(&repo)?;
            let mut pickaxe = Pickaxe::new(b"aba", false)?;
            for iteration in 0..size {
                let (from, to) = if iteration % 2 == 0 { (a, b) } else { (a, c) };
                let rows = changes.between(Some(from), to, &[])?;
                assert_eq!(rows.len(), 1);
                for row in rows.values() {
                    assert_eq!(
                        pickaxe.matches(
                            &mut changes.objects,
                            row.before.as_ref(),
                            row.after.as_ref()
                        )?,
                        iteration % 2 == 1,
                    );
                }
            }
            assert_eq!(changes.tree_rows, 4 * size);
            assert_eq!(pickaxe.bytes, 24);
            assert_eq!(pickaxe.counts.len(), 3);
        }
        Ok(())
    }

    #[test]
    fn pickaxe_literal_counts_agree_with_exhaustive_independent_model() -> Result<(), Error> {
        let root = tempfile::tempdir()?;
        let repo = crate::write::init(root.path(), &crate::write::InitOptions::default())?;
        let mut trees = TreeChanges::new(&repo)?;
        let inputs = (0..=6)
            .flat_map(|len| {
                (0..(1 << len)).map(move |mask| {
                    (0..len)
                        .map(|bit| if mask & (1 << bit) == 0 { b'a' } else { b'b' })
                        .collect::<Vec<u8>>()
                })
            })
            .map(|data| {
                let id = repo.write_blob(&data)?;
                let entry = IndexEntry {
                    path: b"test".to_vec(),
                    mode: 0o100644,
                    id,
                    stage: 0,
                    assume_unchanged: false,
                    skip_worktree: false,
                    intent_to_add: false,
                };
                Ok((data, entry))
            })
            .collect::<Result<Vec<_>, Error>>()?;
        for needle in [b"a".as_slice(), b"aa", b"aba", b"abba"] {
            let mut pickaxe = Pickaxe::new(needle, false)?;
            for (bytes, entry) in &inputs {
                let mut pos = 0;
                let mut expected = 0;
                while pos + needle.len() <= bytes.len() {
                    if bytes[pos..].starts_with(needle) {
                        expected += 1;
                        pos += needle.len();
                    } else {
                        pos += 1;
                    }
                }
                assert_eq!(
                    pickaxe.count(&mut trees.objects, Some(entry))?,
                    expected,
                    "{needle:?} {bytes:?}"
                );
            }
        }
        Ok(())
    }
}
