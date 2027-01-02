//! Shared commit predicates and tree changes for history queries.

use std::{
    cmp::{Ordering, Reverse},
    collections::{BTreeMap, BinaryHeap, HashMap, HashSet},
    rc::Rc,
    sync::atomic::AtomicBool,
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
        commit_graph::{WalkGraph, bloom_path_keys},
        odb::ReadSession,
    },
};

mod line_trace;
mod literal;
mod nodes;
mod walker;

/// Commits keyed by name, hashed as [`IdMap`] hashes them.
pub(crate) type IdSet =
    HashSet<ObjectId, std::hash::BuildHasherDefault<crate::inspection::IdHasher>>;
pub use line_trace::LineTrace;
pub(crate) use walker::LogGraph;
use walker::{Follow, FollowStep, Origin, PathMemo, WalkOptions, Walker};

/// Commits chosen by graph-only revision options, with side and patch
/// equivalence.
type GraphSelection = HashMap<ObjectId, (Side, bool)>;

#[derive(Default)]
pub struct FilterOptions {
    pub author: Vec<Vec<u8>>,
    pub committer: Vec<Vec<u8>>,
    pub grep: Vec<Vec<u8>>,
    pub fixed: bool,
    pub extended: bool,
    pub ignore_case: bool,
    pub invert_grep: bool,
    pub all_match: bool,
    pub since: Option<i64>,
    /// Lower bound applied at emission only, even across clock skew.
    pub since_as_filter: Option<i64>,
    pub until: Option<i64>,
}

/// Matching steps allowed for one commit.
const FILTER_WORK_LIMIT: usize = 512 * 1024 * 1024;

/// Compiled predicates with reusable per-commit matching buffers.
pub struct Filter {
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
    pub fn compile(&self) -> Result<Filter, Error> {
        let compile = |pats: &[Vec<u8>], allow_choices| {
            pats.iter()
                .map(|pat| {
                    if self.extended {
                        Regex::compile_history(pat, self.ignore_case, allow_choices)
                            .map(Pattern::Extended)
                    } else {
                        Pattern::compile(pat, self.fixed, self.ignore_case)
                    }
                })
                .collect::<Result<Vec<_>, _>>()
        };
        Ok(Filter {
            author: compile(&self.author, true)?,
            committer: compile(&self.committer, true)?,
            grep: compile(&self.grep, !self.all_match || self.grep.len() < 2)?,
            fold: self.ignore_case,
            invert: self.invert_grep,
            all_match: self.all_match,
            since: self.since,
            since_as_filter: self.since_as_filter,
            until: self.until,
            work: FILTER_WORK_LIMIT,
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

    pub(crate) fn has_date_filter(&self) -> bool {
        self.since_as_filter.is_some() || self.until.is_some()
    }

    pub(crate) fn within_date_filter(&self, time: i64) -> bool {
        self.since_as_filter.is_none_or(|since| time >= since)
            && self.until.is_none_or(|until| time <= until)
    }

    pub(crate) fn matches(&mut self, commit: &Commit<'_>) -> Result<bool, Error> {
        self.matches_with_mailmap(commit, None)
    }

    pub(crate) fn matches_with_mailmap(
        &mut self,
        commit: &Commit<'_>,
        mailmap: Option<&Mailmap>,
    ) -> Result<bool, Error> {
        self.work = FILTER_WORK_LIMIT;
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
    /// Entries decoded so far. The limit applies to each comparison.
    tree_rows: usize,
    memo: PathMemo,
    origins: OriginMemo,
    recent: RecentTrees,
    bomb_guard: crate::bomb_guard::BombGuardPolicy,
}

/// Trees read lately, up to a fixed number of bytes. The tree that one commit
/// changed is usually what the next commit is compared with.
#[derive(Default)]
struct RecentTrees {
    newer: IdMap<Rc<Vec<u8>>>,
    older: IdMap<Rc<Vec<u8>>>,
    bytes: usize,
}

impl RecentTrees {
    /// Bytes in each of the two generations.
    const BYTES: usize = 4 * 1024 * 1024;

    fn get(&mut self, id: ObjectId) -> Option<Rc<Vec<u8>>> {
        if let Some(data) = self.newer.get(&id) {
            return Some(data.clone());
        }
        let data = self.older.remove(&id)?;
        self.insert(id, data.clone());
        Some(data)
    }

    fn insert(&mut self, id: ObjectId, data: Rc<Vec<u8>>) {
        if data.len() > Self::BYTES {
            return;
        }
        if self.bytes + data.len() > Self::BYTES {
            self.older = std::mem::take(&mut self.newer);
            self.bytes = 0;
        }
        self.bytes += data.len();
        self.newer.insert(id, data);
    }
}

/// What `--follow` learned about files while looking for one path's source.
/// Merges often repeat that search against nearly the same tree.
#[derive(Default)]
struct OriginMemo {
    sizes: IdMap<(ObjectKind, u64)>,
    destination: Option<(ObjectId, rename::Destination)>,
    /// Similarity of each source to `destination`.
    scores: IdMap<u32>,
    /// A recent large search against another version of this file.
    reference: Option<ReferenceScores>,
    /// A failed copy search rules out every subtree for this same
    /// destination and threshold, even below a different directory name.
    rejected_for: Option<(ObjectId, u32, u8)>,
    rejected: IdSet,
    /// The directories of the last tree listed.
    trees: IdMap<Rc<[TreeRow]>>,
}

struct ReferenceScores {
    id: ObjectId,
    data: Vec<u8>,
    scores: IdMap<u32>,
}

impl ReferenceScores {
    /// A source can share at most its old overlap plus the new span
    /// bytes. changed_bytes counts both additions and removals, hence
    /// bounds the additions even for CRLF. Round the prior score up.
    /// Only use this to prove absence, never to rank competing sources.
    fn ruled_out(&self, id: ObjectId, size: u64, target: u64, delta: usize, threshold: u8) -> bool {
        let Some(&score) = self.scores.get(&id) else {
            return false;
        };
        let previous =
            u128::from(score + 1) * u128::from(size.max(self.data.len() as u64)) / 60_000;
        (previous + delta as u128) * 100 < u128::from(threshold) * u128::from(size.max(target))
    }
}

struct TreeRow {
    name: Vec<u8>,
    mode: u32,
    id: ObjectId,
}

impl OriginMemo {
    /// Files kept from one search to the next.
    const FILES: usize = 1 << 18;
}

impl TreeChanges {
    pub(crate) fn new(repo: &Repository) -> Result<Self, Error> {
        let mut objects = InspectionObjects::new(repo, &repo.common_anchor()?)?;
        objects.expect_long_walk();
        Self::with_reader_for_repo(repo, objects)
    }

    /// Open a tree-diff reader tuned for bounded queries (e.g. `log -n 50`,
    /// `show --cc`, single-commit diffs) that read tens to a few hundred
    /// scattered trees. Keeps 64 KiB pack windows instead of 256 KiB history
    /// windows so pack window reads stay below glibc's `MMAP_THRESHOLD` and
    /// avoid `mmap`/`munmap` TLB churn and 4× over-reading.
    pub(crate) fn new_bounded(repo: &Repository) -> Result<Self, Error> {
        let objects = InspectionObjects::new(repo, &repo.common_anchor()?)?;
        Self::with_reader_for_repo(repo, objects)
    }

    pub(crate) fn with_reader_for_repo(
        repo: &Repository,
        objects: InspectionObjects,
    ) -> Result<Self, Error> {
        let mut changes = Self::with_reader(objects);
        changes.bomb_guard = crate::bomb_guard::BombGuardPolicy::for_repo(repo)?;
        Ok(changes)
    }

    pub(crate) fn with_reader(objects: InspectionObjects) -> Self {
        Self {
            objects,
            tree_rows: 0,
            memo: PathMemo::default(),
            origins: OriginMemo::default(),
            recent: RecentTrees::default(),
            bomb_guard: crate::bomb_guard::BombGuardPolicy::resolve_without_repo(&[])
                .unwrap_or_default(),
        }
    }

    #[cfg(test)]
    pub(crate) fn tree_rows(&self) -> usize {
        self.tree_rows
    }

    pub(crate) fn read_tree(&mut self, id: ObjectId) -> Result<Rc<Vec<u8>>, Error> {
        if let Some(data) = self.recent.get(id) {
            return Ok(data);
        }
        let (kind, data) = self.objects.read(id)?;
        if kind != ObjectKind::Tree {
            return Err(Error::UnexpectedKind {
                expected: ObjectKind::Tree,
                actual: kind,
            });
        }
        let data = Rc::new(data);
        self.recent.insert(id, data.clone());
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
        if !trees
            && let [item] = specs.items()
            && item.is_plain()
            && !item.has_wildcards()
            && !item.pattern.is_empty()
            && !item.pattern.ends_with(b"/")
            && !item.pattern.contains(&b'\\')
            && specs.matches_in_tree(&item.pattern)?
            && let Some(changes) = self.literal_change(before, after, &item.pattern)?
        {
            return Ok(changes);
        }
        self.walk(before, after, trees, |path| {
            let leaf = specs.matches_in_tree(path)?;
            Ok((leaf, leaf || specs.may_match_below(path)))
        })
    }

    /// The change of a followed path between a commit and its first parent.
    fn between_step(
        &mut self,
        before: Option<ObjectId>,
        after: ObjectId,
        step: &FollowStep,
    ) -> Result<Changes, Error> {
        if step.unchanged {
            return Ok(Changes::new());
        }
        self.between(before, after, &[step.path.to_vec()])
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
        let mut guard_before = crate::bomb_guard::DagTracker::new(self.bomb_guard, "diff");
        let mut guard_after = crate::bomb_guard::DagTracker::new(self.bomb_guard, "diff");
        let mut changes = Changes::new();
        let mut pending = vec![(Vec::new(), before, Some(after))];
        let first_row = self.tree_rows;
        while let Some((prefix, before_id, after_id)) = pending.pop() {
            if before_id == after_id {
                continue;
            }
            let data = [before_id, after_id].map(|id| id.map(|id| self.read_tree(id)).transpose());
            let [old, new] = data;
            let data = [old?, new?];
            let mut sides = [Vec::new(), Vec::new()];
            for (side, data) in sides.iter_mut().zip(&data) {
                if let Some(data) = data {
                    *side = decode_tree(data, hash)?;
                }
                self.tree_rows = self.tree_rows.saturating_add(side.len());
            }
            let decoded_total = sides[0].len().max(sides[1].len()) as u64;
            guard_after.charge_entries(decoded_total)?;
            if self.tree_rows - first_row > 16_000_000 {
                return Err(Error::GraphLimit {
                    resource: "history tree entries",
                    limit: 16_000_000,
                });
            }
            // Both sides are in tree order. Pass over the entries they share,
            // usually nearly all, and pair the rest by name. A file and a
            // directory of the same name sort apart.
            let mut rows = BTreeMap::new();
            let [old, new] = &sides;
            let (mut i, mut j) = (0, 0);
            while i < old.len() || j < new.len() {
                let order = match (old.get(i), new.get(j)) {
                    (Some(a), Some(b)) => rgit_kernel::tree::compare(a, b),
                    (Some(_), None) => Ordering::Less,
                    _ => Ordering::Greater,
                };
                let (a, b) = (
                    order.is_le().then(|| &old[i]),
                    order.is_ge().then(|| &new[j]),
                );
                i += usize::from(a.is_some());
                j += usize::from(b.is_some());
                if let (Some(a), Some(b)) = (a, b)
                    && (a.oid, a.mode) == (b.oid, b.mode)
                {
                    continue;
                }
                for (slot, entry) in [a, b].into_iter().enumerate() {
                    if let Some(entry) = entry {
                        let pair = rows.entry(entry.name).or_insert([None; 2]);
                        pair[slot] = Some((entry.oid.into(), entry.mode));
                    }
                }
            }
            for (name, pair) in rows {
                if pair[0] == pair[1] {
                    continue;
                }
                let path = [prefix.as_slice(), name].concat();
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
                    if let (Some(root_b), Some(child_b)) = (before, old) {
                        guard_before.on_tree_edge(root_b, child_b, hash, false, &mut |oid| {
                            self.read_tree(oid).map(|rc| (*rc).clone())
                        })?;
                    }
                    if let Some(child_a) = new {
                        guard_after.on_tree_edge(after, child_a, hash, false, &mut |oid| {
                            self.read_tree(oid).map(|rc| (*rc).clone())
                        })?;
                    }
                    let mut path = path;
                    path.push(b'/');
                    crate::bomb_guard::try_reserve_entries(&mut pending, 1, "diff")?;
                    pending.push((path, old, new));
                }
            }
        }
        Ok(changes)
    }

    /// Where `--follow` continues once it reaches the commit that added the
    /// path: its rename or copy source, that source's entry, and whether the
    /// source was copied.
    ///
    /// Git pairs the followed path alone, so no other added file competes
    /// for a source. The same content wins, then the most similar file that
    /// the commit removed, then the most similar of all the others. A removed
    /// file must be among the four most similar ones.
    fn follow_origin(
        &mut self,
        parent: ObjectId,
        tree: ObjectId,
        added: &IndexEntry,
        threshold: u8,
    ) -> Result<Option<Origin>, Error> {
        let key = (added.id, added.mode, threshold);
        if self.origins.rejected_for != Some(key) || self.origins.rejected.len() > OriginMemo::FILES
        {
            self.origins.rejected.clear();
            self.origins.rejected_for = Some(key);
        }
        // The removed set only breaks ties between viable candidates. Most
        // secondary parents of a new file have none. Avoid diffing all the
        // unrelated changes of the merge, and reuse proven negative trees.
        // A repeated rejection pass needs only modes and object IDs.
        // Leave full path allocation until a source can qualify.
        let named = self.origins.rejected.is_empty();
        let mut entries = self.files(parent, named)?;
        if !entries.iter().any(|entry| entry.id == added.id)
            && self
                .most_similar(&entries, None, added, threshold)?
                .is_none()
        {
            self.origins
                .rejected
                .extend(self.origins.trees.keys().copied());
            return Ok(None);
        }
        if !named {
            // Restore the exact order of offers, including low scores,
            // before resolving equal candidates in Git's slot order.
            self.origins.rejected.clear();
            entries = self.files(parent, true)?;
        }
        let changes = self.between(Some(parent), tree, &[])?;
        let removed: Vec<_> = changes
            .values()
            .filter(|row| row.after.is_none())
            .filter_map(|row| row.before.as_ref())
            .collect();
        let same: Vec<_> = entries.iter().filter(|row| row.id == added.id).collect();
        let origin = match rename::exact_source(&removed, &same, added) {
            Some(origin) => Some(origin),
            None => self.most_similar(&entries, Some(&removed), added, threshold)?,
        };
        let Some(origin) = origin else {
            return Ok(None);
        };
        let source = entries
            .binary_search_by(|entry| entry.path.cmp(&origin.from))
            .map(|index| entries[index].clone())
            .map_err(|_| store_corrupt("Missing rename source"))?;
        let copied = changes
            .get(&origin.from)
            .is_none_or(|row| row.after.is_some());
        Ok(Some((origin, source, copied)))
    }

    /// Every file in a tree, in path order. Directories that the last listing
    /// also held are not read again.
    fn files(&mut self, root: ObjectId, named: bool) -> Result<Vec<IndexEntry>, Error> {
        const LIMIT: usize = 16_000_000;
        let mut guard = crate::bomb_guard::DagTracker::new(self.bomb_guard, "history diff");
        let mut last = std::mem::take(&mut self.origins.trees);
        let mut files = Vec::new();
        let mut pending = vec![(Vec::new(), 0o040000, root)];
        let mut seen = 0;
        while let Some((path, mode, id)) = pending.pop() {
            if mode != 0o040000 {
                crate::bomb_guard::try_reserve_entries(&mut files, 1, "history diff")?;
                files.push(IndexEntry {
                    path,
                    id,
                    mode,
                    stage: 0,
                    assume_unchanged: false,
                    skip_worktree: false,
                    intent_to_add: false,
                });
                continue;
            }
            if self.origins.rejected.contains(&id) {
                continue;
            }
            let known = self.origins.trees.get(&id).cloned();
            let rows = match known.or_else(|| last.remove(&id)) {
                Some(rows) => rows,
                None => {
                    let data = self.read_tree(id)?;
                    let row = |entry: rgit_kernel::tree::TreeEntry<'_>| {
                        validate_path(entry.name)?;
                        Ok(TreeRow {
                            name: entry.name.to_vec(),
                            mode: tree_mode_bits(entry.mode),
                            id: entry.oid.into(),
                        })
                    };
                    decode_tree(&data, id.kind())?
                        .into_iter()
                        .map(row)
                        .collect::<Result<Rc<[_]>, Error>>()?
                }
            };
            seen += rows.len();
            guard.charge_entries(rows.len() as u64)?;
            if seen > LIMIT {
                return Err(Error::GraphLimit {
                    resource: "history tree entries",
                    limit: LIMIT,
                });
            }
            for row in rows.iter().rev() {
                if row.mode == 0o040000 {
                    guard.on_tree_edge(root, row.id, root.kind(), true, &mut |oid| {
                        self.read_tree(oid).map(|rc| (*rc).clone())
                    })?;
                }
                let name = if named {
                    let slash: &[u8] = if path.is_empty() { b"" } else { b"/" };
                    [&path, slash, &row.name].concat()
                } else {
                    Vec::new()
                };
                crate::bomb_guard::try_reserve_entries(&mut pending, 1, "history diff")?;
                pending.push((name, row.mode, row.id));
            }
            self.origins.trees.insert(id, rows);
        }
        Ok(files)
    }

    /// Precompute independent scores once per candidate blob. Workers
    /// retain one payload apiece. Missing readers or incomplete runs leave
    /// uncached candidates for the serial loop in original path order.
    #[cfg(unix)]
    fn score_sources(
        &mut self,
        pending: &[&IndexEntry],
        added: &IndexEntry,
        threshold: u8,
        scores: &mut IdMap<u32>,
    ) -> Result<(), Error> {
        let workers = std::thread::available_parallelism().map_or(1, |n| n.get().min(8));
        if workers < 2 {
            return Ok(());
        }
        let data = diff_blob(&mut self.objects, added)?.data;
        let io = crate::fsx::current_io_scope();
        std::thread::scope(|scope| {
            let mut jobs = Vec::new();
            // Stripe the work so that a directory full of deep pack
            // deltas cannot hold up one worker after the others finish.
            for index in 0..workers {
                let Some(mut reader) = self.objects.history_reader() else {
                    break;
                };
                let io = io.clone();
                let data = &data;
                let job = std::thread::Builder::new().spawn_scoped(scope, move || {
                    let _guard = crate::fsx::enter_io_scope(io);
                    let mut dest = rename::Destination::new(data);
                    let mut results = Vec::with_capacity(pending.len().div_ceil(workers));
                    for entry in pending.chunks(64).skip(index).step_by(workers).flatten() {
                        let Ok(source) = diff_blob(&mut reader, entry) else {
                            break;
                        };
                        results.push((entry.id, dest.score(&source.data, threshold)));
                    }
                    (results, crate::store::hotpath_counters())
                });
                if let Ok(job) = job {
                    jobs.push(job);
                }
            }
            for job in jobs {
                let (values, work) = job
                    .join()
                    .map_err(|_| store_corrupt("history similarity worker failed"))?;
                crate::store::add_scan_work(&work);
                scores.extend(values);
            }
            Ok(())
        })
    }

    /// The source most like `added`, reading one source at a time and only
    /// those whose size allows a match. `removed` keeps the order of `sources`.
    fn most_similar(
        &mut self,
        sources: &[IndexEntry],
        removed: Option<&[&IndexEntry]>,
        added: &IndexEntry,
        threshold: u8,
    ) -> Result<Option<Rename>, Error> {
        let regular = |entry: &IndexEntry| entry.mode & 0o170000 == 0o100000;
        if !regular(added) || sources.is_empty() {
            return Ok(None);
        }
        let mut memo = std::mem::take(&mut self.origins);
        let destination = match memo.destination.take() {
            Some((id, destination)) if id == added.id => destination,
            other => {
                let data = diff_blob(&mut self.objects, added)?.data;
                let reuse = memo.reference.as_ref().is_some_and(|r| r.id == added.id);
                let previous = if reuse { memo.reference.take() } else { None };
                if let Some((id, _)) = other
                    && memo.scores.len() >= 1024
                    && memo.scores.len() <= OriginMemo::FILES
                    && memo.reference.is_none()
                    && self.objects.header(id)?.1 <= 256 * 1024
                {
                    let entry = IndexEntry {
                        id,
                        ..added.clone()
                    };
                    memo.reference = Some(ReferenceScores {
                        id,
                        data: diff_blob(&mut self.objects, &entry)?.data,
                        scores: std::mem::take(&mut memo.scores),
                    });
                }
                memo.scores = previous.map(|r| r.scores).unwrap_or_default();
                rename::Destination::new(&data)
            }
        };
        if memo.sizes.len() > OriginMemo::FILES {
            memo.sizes.clear();
            memo.scores.clear();
        }
        let (_, destination) = memo.destination.insert((added.id, destination));
        let size = self.objects.header(added.id)?.1;
        let unknown: Vec<_> = sources
            .iter()
            .filter(|entry| regular(entry) && !memo.sizes.contains_key(&entry.id))
            .map(|entry| entry.id)
            .collect();
        self.objects.batch_headers(&unknown, &mut memo.sizes)?;
        let bound = if removed.is_none()
            && size <= 256 * 1024
            && let Some(reference) = &memo.reference
        {
            let data = diff_blob(&mut self.objects, added)?.data;
            Some((reference, rename::changed_bytes(&reference.data, &data)))
        } else {
            None
        };
        let possible = |entry: &IndexEntry| {
            regular(entry)
                && memo.sizes.get(&entry.id).is_some_and(|&(_, other)| {
                    rename::sizes_allow(size, other, threshold)
                        && !bound.is_some_and(|(r, delta)| {
                            r.ruled_out(entry.id, other, size, delta, threshold)
                        })
                })
        };
        // Large copy searches can spend most of their time inflating the
        // size-compatible blobs. Fork the already-open local catalog only.
        // The ordered pass below still owns tie breaking and all failures.
        #[cfg(unix)]
        if sources.len() >= 2048 && size <= 256 * 1024 {
            let mut seen = IdSet::default();
            let pending: Vec<_> = sources
                .iter()
                .filter(|entry| {
                    possible(entry) && !memo.scores.contains_key(&entry.id) && seen.insert(entry.id)
                })
                .collect();
            if pending.len() >= 1024 {
                self.score_sources(&pending, added, threshold, &mut memo.scores)?;
            }
        }
        let preflight = removed.is_none();
        let mut scored = Vec::new();
        let mut removed = removed.unwrap_or_default().iter().peekable();
        for entry in sources {
            let gone = removed.next_if(|gone| gone.path == entry.path).is_some();
            let score = match memo.scores.get(&entry.id) {
                _ if !possible(entry) => 0,
                Some(&score) => score,
                None => {
                    let source = diff_blob(&mut self.objects, entry)?.data;
                    let score = destination.score(&source, threshold);
                    memo.scores.insert(entry.id, score);
                    score
                }
            };
            // During the rejection pass only the existence of a
            // qualifying source matters. Replay all slots if one exists.
            if !preflight || score >= (u32::from(threshold) * 600).max(1) {
                scored.push((entry, score, gone));
                if preflight {
                    break;
                }
            }
        }
        self.origins = memo;
        Ok(rename::best_source(&added.path, &scored, threshold))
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
    /// Counts of recently read blobs. A blob is usually the new side of one
    /// commit and the old side of the next, so two generations suffice.
    counts: HashMap<ObjectId, usize>,
    older: HashMap<ObjectId, usize>,
    #[cfg(test)]
    scanned: usize,
}

impl From<Occurrences> for Pickaxe {
    fn from(pattern: Occurrences) -> Self {
        Self {
            pattern,
            counts: HashMap::new(),
            older: HashMap::new(),
            #[cfg(test)]
            scanned: 0,
        }
    }
}

enum Occurrences {
    Literal(Box<bstr::Finder<'static>>),
    /// A needle in lower case, with its failure function.
    Folded {
        needle: Vec<u8>,
        prefix: Vec<usize>,
    },
    Regex {
        pattern: Regex,
        fold: bool,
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
        /// Text that every matching line contains.
        literal: Option<Box<bstr::Finder<'static>>>,
        states: Vec<bool>,
        folded: Option<Vec<u8>>,
    },
}

const PICKAXE_BYTE_LIMIT: usize = 512 * 1024 * 1024;
/// Matching steps allowed for one text, a file or a changed line. The cost
/// of an ordinary expression is linear, so a long text gets more.
fn pickaxe_work(len: usize) -> usize {
    len.saturating_mul(256).max(128 * 1024 * 1024)
}

const PICKAXE_COUNTS: usize = 1 << 16;

/// Bound the blobs in memory for one file. They are dropped before the next
/// file is read, so the number of files or commits searched has no limit.
fn check_blob_bytes(count: usize) -> Result<(), Error> {
    if count > PICKAXE_BYTE_LIMIT {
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
        if !fold {
            let finder = bstr::Finder::new(needle).into_owned();
            return Ok(Occurrences::Literal(Box::new(finder)).into());
        }
        let needle = needle.to_ascii_lowercase();
        let mut prefix = vec![0; needle.len()];
        for i in 1..needle.len() {
            let mut n = prefix[i - 1];
            while n > 0 && needle[n] != needle[i] {
                n = prefix[n - 1];
            }
            prefix[i] = n + usize::from(needle[n] == needle[i]);
        }
        Ok(Occurrences::Folded { needle, prefix }.into())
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
        let count = match self.older.get(&entry.id) {
            Some(&count) => count,
            None => self.count_bytes(&diff_blob(objects, entry)?.data)?,
        };
        if self.counts.len() >= PICKAXE_COUNTS {
            self.older = std::mem::take(&mut self.counts);
        }
        self.counts.insert(entry.id, count);
        Ok(count)
    }

    fn count_bytes(&mut self, data: &[u8]) -> Result<usize, Error> {
        check_blob_bytes(data.len())?;
        #[cfg(test)]
        {
            self.scanned += data.len();
        }
        let count = match &self.pattern {
            Occurrences::Regex { pattern, fold } => {
                pattern.count(data, *fold, &mut pickaxe_work(data.len()))?
            }
            Occurrences::Literal(finder) => {
                let mut rest = data;
                let mut count = 0;
                while let Some(at) = finder.find(rest) {
                    count += 1;
                    rest = &rest[at + finder.needle().len()..];
                }
                count
            }
            Occurrences::Folded { needle, prefix } => {
                let mut matched = 0;
                let mut count = 0;
                for byte in data.iter().map(u8::to_ascii_lowercase) {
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

/// The longest text that every match of a simple extended expression
/// contains. `None` for groups, alternatives, sets and other syntax.
fn required_literal(expression: &[u8]) -> Option<Vec<u8>> {
    let mut best = Vec::new();
    let mut run = Vec::new();
    let mut bytes = expression.iter().copied().peekable();
    while let Some(byte) = bytes.next() {
        let literal = match byte {
            b'\\' => Some(
                bytes
                    .next()
                    .filter(|byte| b".[](){}*+?|^$\\/".contains(byte))?,
            ),
            b'.' | b'^' | b'$' => None,
            b'(' | b')' | b'[' | b'{' | b'}' | b'|' | b'*' | b'+' | b'?' | b'\n' => return None,
            _ => Some(byte),
        };
        let repeat = bytes.next_if(|byte| b"*+?".contains(byte));
        // An interval could allow zero, and repeats may be stacked.
        if bytes.peek().is_some_and(|byte| b"*+?{".contains(byte)) {
            return None;
        }
        if let (Some(byte), None | Some(b'+')) = (literal, repeat) {
            run.push(byte);
        }
        if literal.is_none() || repeat.is_some() {
            if run.len() > best.len() {
                best = std::mem::take(&mut run);
            }
            run.clear();
        }
    }
    if run.len() > best.len() {
        best = run;
    }
    (!best.is_empty()).then_some(best)
}

#[cfg(test)]
#[test]
fn required_literals_are_in_every_match() {
    let cases: [(&[u8], Option<&[u8]>); 18] = [
        (b"mutex_lock\\(", Some(b"mutex_lock(")),
        (b"plain text", Some(b"plain text")),
        (b"ab*cde", Some(b"cde")),
        (b"abc+d", Some(b"abc")),
        (b"abc?d", Some(b"ab")),
        (b"^int .*foo$", Some(b"int ")),
        (b"a.b", Some(b"a")),
        (b"a\\.b", Some(b"a.b")),
        (b"x*", None),
        (b"ab{0}cd", None),
        (b"abc|d", None),
        (b"(abc)?d", None),
        (b"[abc]def", None),
        (b"\\bword", None),
        (b"\\<word", None),
        (b"ab*?cd", None),
        (b"a\nb", None),
        (b"", None),
    ];
    for (expression, expected) in cases {
        assert_eq!(required_literal(expression).as_deref(), expected);
    }
}

struct HistoryPickaxe {
    change: ChangeFilter,
    separate: bool,
}

impl HistoryPickaxe {
    // Admit the commit as soon as any comparison matches. The formatter
    // selects individual parent sections only for commits on the page.
    fn select(
        &mut self,
        changes: &mut TreeChanges,
        pair: &mut Changes,
        parents: impl ExactSizeIterator<Item = Result<ObjectId, Error>>,
        tree: ObjectId,
        specs: &crate::pathspec::Pathspecs<'_>,
        options: &HistoryOptions<'_>,
    ) -> Result<bool, Error> {
        if !self.separate || parents.len() < 2 {
            *pair = self.change.filter(
                &mut changes.objects,
                std::mem::take(pair),
                options.pickaxe_all,
            )?;
            return Ok(!pair.is_empty());
        }
        for parent in parents {
            let mut pair = changes.between_listing(
                Some(parent?),
                tree,
                specs,
                options.show_trees || options.find_object.is_some(),
            )?;
            if options.similarity.history_threshold().is_some() {
                for (path, rename) in changes.renames(&pair)? {
                    let before = pair.remove(&rename.from).and_then(|row| row.before);
                    if let Some(after) = pair.get_mut(&path) {
                        after.before = before;
                    }
                }
            }
            for row in pair.values() {
                if self.change.matches(&mut changes.objects, row)? {
                    return Ok(true);
                }
            }
        }
        Ok(false)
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
                literal: required_literal(expression)
                    .filter(|_| !fold)
                    .map(|text| Box::new(bstr::Finder::new(&text).into_owned())),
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
                    let pattern = Regex::compile(needle, fold)?;
                    Ok(Self::Count(Occurrences::Regex { pattern, fold }.into()))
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
                literal,
                states,
                folded,
            } => {
                check_blob_bytes(old.len().saturating_add(new.len()))?;
                // Without that text there is no need to compare the files.
                if let Some(literal) = literal
                    && [old, new].iter().all(|text| literal.find(text).is_none())
                {
                    return Ok(false);
                }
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
                        if pattern.matches(line, states, &mut pickaxe_work(line.len()))? {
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

/// Boundary commits in the order Git lists them: child before parent within
/// the boundary, even when dates are skewed. Default and topological walks
/// emit the most recently discovered ready boundary first (LIFO); date and
/// author-date walks pick the newest ready boundary by the requested timestamp,
/// breaking ties in reverse discovery order.
fn boundary_order(
    found: Vec<ObjectId>,
    nodes: &IdMap<Node>,
    order: crate::rev_list::Order,
    priority: impl Fn(ObjectId) -> Result<i64, Error>,
) -> Result<Vec<ObjectId>, Error> {
    let members: HashSet<_> = found.iter().copied().collect();
    let parents = |id: &ObjectId| nodes.get(id).map_or(&[][..], |node| &node.parents);
    let mut children = HashMap::<ObjectId, usize>::new();
    for parent in found.iter().flat_map(parents) {
        if members.contains(parent) {
            *children.entry(*parent).or_default() += 1;
        }
    }
    let mut pending = found;
    pending.retain(|id| !children.contains_key(id));
    let mut listed = Vec::with_capacity(members.len());
    match order {
        crate::rev_list::Order::Default | crate::rev_list::Order::Topo => {
            while let Some(id) = pending.pop() {
                listed.push(id);
                for parent in parents(&id) {
                    if let Some(waiting) = children.get_mut(parent) {
                        *waiting -= 1;
                        if *waiting == 0 {
                            pending.push(*parent);
                        }
                    }
                }
            }
        }
        crate::rev_list::Order::Date | crate::rev_list::Order::AuthorDate => {
            let mut serial = 0usize;
            let mut ready = BinaryHeap::new();
            for id in pending.into_iter().rev() {
                ready.push((priority(id)?, Reverse(serial), id));
                serial += 1;
            }
            while let Some((_, _, id)) = ready.pop() {
                listed.push(id);
                for parent in parents(&id) {
                    if let Some(waiting) = children.get_mut(parent) {
                        *waiting -= 1;
                        if *waiting == 0 {
                            ready.push((priority(*parent)?, Reverse(serial), *parent));
                            serial += 1;
                        }
                    }
                }
            }
        }
    }
    if listed.len() != members.len() {
        return Err(Error::GraphCycle);
    }
    Ok(listed)
}

/// Whether `--skip` lets the next selected commit through. Git counts skipped
/// commits before it looks at any diff, so `-S` and `--follow` never see them.
fn past_skip(skip: &mut usize) -> bool {
    let past = *skip == 0;
    *skip = skip.saturating_sub(1);
    past
}

/// Fast deterministic hasher for `u32` commit-graph positions.
#[derive(Default)]
struct GraphPosHasher(u64);

impl std::hash::Hasher for GraphPosHasher {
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

/// One commit row yielded by [`Repository::try_stream_graph_log`] directly
/// from verified commit-graph rows without inflating commit objects or
/// buffering `HistoryEntry` structs.
pub struct GraphLogRow<'a> {
    pub id: ObjectId,
    pub tree: Option<ObjectId>,
    pub parents: &'a [ObjectId],
    pub committer_time: i64,
    pub mark: Option<u8>,
}

impl Repository {
    /// Stream commits for graph-only `--format` templates (`%H`, `%h`, `%P`,
    /// `%p`, `%T`, `%t`, `%ct`, `%m`) directly from a validated commit-graph
    /// without inflating commit objects or buffering `Vec<HistoryEntry>`.
    ///
    /// Returns `Ok(true)` if the entire listing was verified (ADR 0002 entry
    /// row checks + physical ODB coverage) and streamed via `emit`. Returns
    /// `Ok(false)` (before invoking `emit`) if the repository state or options
    /// require the full `history_diff_report` walk.
    pub fn try_stream_graph_log<E>(
        &self,
        revisions: &[&BStr],
        walk: &RevListOptions,
        needs_tree: bool,
        needs_parents: bool,
        mut emit: impl FnMut(GraphLogRow<'_>) -> Result<(), E>,
    ) -> Result<bool, E>
    where
        E: From<Error>,
    {
        use crate::rev_list::{Order, PatchEquivalence, RangePaint, Side};
        use crate::store::commit_graph::BitSet;

        if walk.max_count == Some(0) {
            return Ok(true);
        }
        let common = self.common_anchor().map_err(E::from)?;
        let limits = GraphLimits::default();
        if self
            .has_history_overrides(&common, limits)
            .map_err(E::from)?
            || self.config_bool("core.commitgraph").map_err(E::from)? == Some(false)
        {
            return Ok(false);
        }
        let mut objects = InspectionObjects::new(self, &common).map_err(E::from)?;
        if objects.has_replacements() {
            return Ok(false);
        }
        let hash = self.object_hash();
        let distrusted = |error: &crate::store::Error| {
            matches!(
                error,
                crate::store::Error::Malformed(_)
                    | crate::store::Error::GenerationMismatch(_)
                    | crate::store::Error::Checksum(_)
            )
        };

        // Secondary path: delegate complex graph selectors (--left-right,
        // --cherry-*, --author-date-order, --ancestry-path, --maximal-only)
        // to `rev_list` and stream rows from one open `WalkGraph` without
        // inflating commits or buffering `HistoryEntry`.
        let use_rev_list = walk.left_right
            || walk.left_only
            || walk.right_only
            || walk.cherry != PatchEquivalence::Ignore
            || walk.order == Order::AuthorDate
            || walk.ancestry_path
            || walk.maximal_only
            || (walk.first_parent && walk.order != Order::Default);
        if use_rev_list {
            let rev_args: Vec<&BStr> = if revisions.is_empty() && !walk.has_ref_selectors() {
                vec![BStr::new(b"HEAD")]
            } else {
                revisions.to_vec()
            };
            let listed = self.rev_list(&rev_args, walk, limits).map_err(E::from)?;
            if listed.graph_warning.is_some() {
                return Ok(false);
            }
            let need_graph = needs_tree || needs_parents || !listed.boundary.is_empty();
            let graph = if need_graph {
                match WalkGraph::open_query(&common.sub(b"objects").map_err(E::from)?, hash, &[]) {
                    Ok(Some(g)) => Some(g),
                    Ok(None) => return Ok(false),
                    Err(err) if distrusted(&err) => return Ok(false),
                    Err(err) => return Err(E::from(Error::from(err))),
                }
            } else {
                None
            };
            let mut commit_positions = Vec::new();
            let mut boundary_positions = Vec::new();
            if let Some(g) = graph.as_ref() {
                // ADR-0002 entry verification: `rev_list` may have fallen back
                // to objects on a stale tip row without setting `graph_warning`,
                // so verify entry rows before trusting tree/parent/time fields.
                let (tips, exclude) = self
                    .log_starts(revisions, walk, &mut objects)
                    .map_err(E::from)?;
                let mut entry_positions = Vec::with_capacity(tips.len() + exclude.len());
                for (id, _) in &tips {
                    let Some(pos) = g.position(id.oid()) else {
                        return Ok(false);
                    };
                    entry_positions.push(pos);
                }
                for id in &exclude {
                    let Some(pos) = g.position(id.oid()) else {
                        return Ok(false);
                    };
                    entry_positions.push(pos);
                }
                g.sort_by_id(&mut entry_positions);
                entry_positions.dedup();
                let entry_oids: Vec<_> = entry_positions.iter().map(|&p| g.id(p)).collect();
                let entries_ok = objects
                    .visit_commits(&entry_oids, |id, data| {
                        let Ok(at) =
                            entry_oids.binary_search_by(|e| e.as_bytes().cmp(id.as_bytes()))
                        else {
                            return Ok(false);
                        };
                        crate::rev_list::row_matches(g, hash, entry_positions[at], data)
                    })
                    .map_err(E::from)?;
                if !entries_ok {
                    return Ok(false);
                }

                if needs_tree || needs_parents {
                    commit_positions.reserve(listed.commits.len());
                    for c in &listed.commits {
                        let Some(pos) = g.position(c.id.oid()) else {
                            return Ok(false);
                        };
                        commit_positions.push(pos);
                    }
                }
                boundary_positions.reserve(listed.boundary.len());
                for &id in &listed.boundary {
                    let Some(pos) = g.position(id.oid()) else {
                        return Ok(false);
                    };
                    boundary_positions.push(pos);
                }

                let mut covered_positions =
                    Vec::with_capacity(commit_positions.len() + boundary_positions.len());
                covered_positions.extend_from_slice(&commit_positions);
                covered_positions.extend_from_slice(&boundary_positions);
                if needs_parents {
                    for &pos in commit_positions.iter().chain(&boundary_positions) {
                        covered_positions.extend_from_slice(g.parents(pos).as_ref());
                    }
                }
                if let Err(err) = g.check_query() {
                    if distrusted(&err) {
                        return Ok(false);
                    }
                    return Err(E::from(Error::from(err)));
                }
                covered_positions.sort_unstable();
                covered_positions.dedup();
                if !covered_positions.is_empty() {
                    let db = self
                        .inner
                        .object_database()
                        .map_err(|e| E::from(Error::from(e)))?;
                    if !g
                        .covered(&db, &covered_positions)
                        .map_err(|e| E::from(Error::from(e)))?
                    {
                        return Ok(false);
                    }
                }
            }
            let mut parent_buf = Vec::new();
            let emit_boundary = |emit: &mut dyn FnMut(GraphLogRow<'_>) -> Result<(), E>,
                                 parent_buf: &mut Vec<ObjectId>,
                                 reverse: bool|
             -> Result<(), E> {
                let Some(g) = graph.as_ref() else {
                    return Ok(());
                };
                let mut emit_one = |idx: usize, id: ObjectId| -> Result<(), E> {
                    let pos = boundary_positions[idx];
                    let tree = needs_tree
                        .then(|| g.tree(pos).map(ObjectId::from))
                        .transpose()
                        .map_err(|e| E::from(Error::from(e)))?;
                    if needs_parents {
                        parent_buf.clear();
                        for &p in g.parents(pos).iter() {
                            parent_buf.push(g.id(p).into());
                        }
                    }
                    emit(GraphLogRow {
                        id,
                        tree,
                        parents: parent_buf,
                        committer_time: g.time(pos),
                        mark: Some(b'-'),
                    })
                };
                if reverse {
                    for (idx, &id) in listed.boundary.iter().enumerate().rev() {
                        emit_one(idx, id)?;
                    }
                } else {
                    for (idx, &id) in listed.boundary.iter().enumerate() {
                        emit_one(idx, id)?;
                    }
                }
                Ok(())
            };
            let emit_commits = |emit: &mut dyn FnMut(GraphLogRow<'_>) -> Result<(), E>,
                                parent_buf: &mut Vec<ObjectId>|
             -> Result<(), E> {
                for (idx, c) in listed.commits.iter().enumerate() {
                    let tree = if needs_tree && let Some(g) = graph.as_ref() {
                        let pos = commit_positions[idx];
                        Some(
                            g.tree(pos)
                                .map(ObjectId::from)
                                .map_err(|e| E::from(Error::from(e)))?,
                        )
                    } else {
                        None
                    };
                    if needs_parents && let Some(g) = graph.as_ref() {
                        let pos = commit_positions[idx];
                        parent_buf.clear();
                        for &p in g.parents(pos).iter() {
                            parent_buf.push(g.id(p).into());
                        }
                    }
                    let mark = if c.equivalent {
                        Some(b'=')
                    } else if walk.left_right {
                        Some(if c.side == Side::Left { b'<' } else { b'>' })
                    } else if walk.cherry == PatchEquivalence::Mark {
                        Some(b'+')
                    } else {
                        None
                    };
                    emit(GraphLogRow {
                        id: c.id,
                        tree,
                        parents: parent_buf,
                        committer_time: c.time,
                        mark,
                    })?;
                }
                Ok(())
            };
            if walk.reverse {
                emit_boundary(&mut emit, &mut parent_buf, true)?;
                emit_commits(&mut emit, &mut parent_buf)?;
            } else {
                emit_commits(&mut emit, &mut parent_buf)?;
                emit_boundary(&mut emit, &mut parent_buf, false)?;
            }
            return Ok(true);
        }

        // Primary path: direct `u32` commit-graph position walk with zero
        // commit object inflation and zero `HistoryEntry` / `Node` maps.
        let graph =
            match WalkGraph::open_query(&common.sub(b"objects").map_err(E::from)?, hash, &[]) {
                Ok(Some(g)) => g,
                Ok(None) => return Ok(false),
                Err(err) if distrusted(&err) => return Ok(false),
                Err(err) => return Err(E::from(Error::from(err))),
            };
        let (tips, exclude) = self
            .log_starts(revisions, walk, &mut objects)
            .map_err(E::from)?;
        let Some(tip_positions) = tips
            .iter()
            .map(|(id, _)| graph.position(id.oid()))
            .collect::<Option<Vec<_>>>()
        else {
            return Ok(false);
        };
        let Some(exclude_positions) = exclude
            .iter()
            .map(|id| graph.position(id.oid()))
            .collect::<Option<Vec<_>>>()
        else {
            return Ok(false);
        };
        // ADR-0002 entry verification: verify every tip and exclusion commit
        // object against its commit-graph row.
        let mut entry_positions: Vec<u32> = tip_positions
            .iter()
            .chain(&exclude_positions)
            .copied()
            .collect();
        graph.sort_by_id(&mut entry_positions);
        entry_positions.dedup();
        let entry_oids: Vec<_> = entry_positions.iter().map(|&p| graph.id(p)).collect();
        let entries_ok = objects
            .visit_commits(&entry_oids, |id, data| {
                let Ok(at) = entry_oids.binary_search_by(|e| e.as_bytes().cmp(id.as_bytes()))
                else {
                    return Ok(false);
                };
                crate::rev_list::row_matches(&graph, hash, entry_positions[at], data)
            })
            .map_err(E::from)?;
        if !entries_ok {
            return Ok(false);
        }

        let topo = walk.order == Order::Topo;
        let require_children = walk.order != Order::Default;
        let limit = walk.max_count.unwrap_or(usize::MAX);
        let first_parent = walk.first_parent;

        // Paint excluded commits when a range is specified.
        let mut excluded_bits = BitSet::with_bits(if exclude_positions.is_empty() {
            0
        } else {
            graph.len()
        });
        if !exclude_positions.is_empty() {
            let mut paint = RangePaint::default();
            for &pos in &exclude_positions {
                match paint.paint(&graph, pos, RangePaint::EXCLUDED) {
                    Ok(true) => {}
                    Ok(false) => return Ok(false),
                    Err(err) => return Err(E::from(err)),
                }
            }
            for &pos in &tip_positions {
                match paint.paint(&graph, pos, RangePaint::WANTED) {
                    Ok(true) => {}
                    Ok(false) => return Ok(false),
                    Err(err) => return Err(E::from(err)),
                }
            }
            let mut visits = 0usize;
            let settled = paint
                .settle(&graph, |_, _| {
                    visits += 1;
                    if visits > limits.max_commits {
                        return Err(store_corrupt("History query limit exceeded"));
                    }
                    crate::store::bump_graph_visited_nodes();
                    Ok(())
                })
                .map_err(E::from)?;
            if !settled {
                return Ok(false);
            }
            for pos in paint.excluded() {
                excluded_bits.insert(pos);
            }
        }
        let is_excluded = |pos: u32| !exclude_positions.is_empty() && excluded_bits.contains(pos);

        let mut emitted: Vec<u32> = Vec::new();
        let mut skip = walk.skip;
        if !require_children {
            // Order::Default: priority queue by (committer_time, Reverse(serial))
            // directly on `u32` positions; stops at `skip + limit`.
            let mut seen = BitSet::with_bits(graph.len());
            let mut ready = BinaryHeap::new();
            let mut serial = 0usize;
            for &tip in &tip_positions {
                if !is_excluded(tip) && seen.insert(tip) {
                    ready.push((graph.time(tip), Reverse(serial), tip));
                    serial += 1;
                }
            }
            let mut edges = 0usize;
            let mut count = 0usize;
            while let Some((_, _, pos)) = ready.pop() {
                count += 1;
                if count > limits.max_commits {
                    return Err(E::from(store_corrupt("History query limit exceeded")));
                }
                crate::store::bump_graph_visited_nodes();
                let parents = graph.parents(pos);
                let parent_count = parents.len();
                edges = edges.saturating_add(parent_count);
                if edges > limits.max_parent_links {
                    return Err(E::from(store_corrupt("History query limit exceeded")));
                }
                if walk.selects_parent_count(parent_count) {
                    if skip > 0 {
                        skip -= 1;
                    } else {
                        emitted.push(pos);
                        if emitted.len() == limit {
                            break;
                        }
                    }
                }
                let follow = if first_parent {
                    parent_count.min(1)
                } else {
                    parent_count
                };
                for &parent in &parents[..follow] {
                    if !is_excluded(parent) && seen.insert(parent) {
                        ready.push((graph.time(parent), Reverse(serial), parent));
                        serial += 1;
                    }
                }
            }
        } else {
            // Order::Topo or Order::Date: compute indegrees strictly on `u32` positions.
            let mut visible = BitSet::with_bits(graph.len());
            let mut children = std::collections::HashMap::<
                u32,
                u32,
                std::hash::BuildHasherDefault<GraphPosHasher>,
            >::default();
            let mut stack: Vec<u32> = tip_positions.iter().copied().rev().collect();
            let mut visible_count = 0usize;
            let mut edges = 0usize;
            while let Some(pos) = stack.pop() {
                if is_excluded(pos) || !visible.insert(pos) {
                    continue;
                }
                visible_count += 1;
                if visible_count > limits.max_commits {
                    return Err(E::from(store_corrupt("History query limit exceeded")));
                }
                crate::store::bump_graph_visited_nodes();
                let parents = graph.parents(pos);
                let follow = if first_parent {
                    parents.len().min(1)
                } else {
                    parents.len()
                };
                edges = edges.saturating_add(follow);
                if edges > limits.max_parent_links {
                    return Err(E::from(store_corrupt("History query limit exceeded")));
                }
                for &parent in &parents[..follow] {
                    if !is_excluded(parent) {
                        *children.entry(parent).or_default() += 1;
                    }
                }
                for &parent in parents[..follow].iter().rev() {
                    if !is_excluded(parent) && !visible.contains(parent) {
                        stack.push(parent);
                    }
                }
            }
            let mut queued = BitSet::with_bits(graph.len());
            let mut topological = Vec::new();
            let mut ready = BinaryHeap::new();
            let mut serial = 0usize;
            for &tip in &tip_positions {
                if visible.contains(tip) && !children.contains_key(&tip) && queued.insert(tip) {
                    if topo {
                        topological.push(tip);
                    } else {
                        ready.push((graph.time(tip), Reverse(serial), tip));
                        serial += 1;
                    }
                }
            }
            topological.reverse();
            topological.sort_by_key(|&p| graph.time(p));
            let mut traversed = 0usize;
            while let Some(pos) = if topo {
                topological.pop()
            } else {
                ready.pop().map(|(_, _, p)| p)
            } {
                traversed += 1;
                let parents = graph.parents(pos);
                if walk.selects_parent_count(parents.len()) {
                    if skip > 0 {
                        skip -= 1;
                    } else {
                        emitted.push(pos);
                        if emitted.len() == limit {
                            break;
                        }
                    }
                }
                let follow = if first_parent {
                    parents.len().min(1)
                } else {
                    parents.len()
                };
                for &parent in &parents[..follow] {
                    if is_excluded(parent) {
                        continue;
                    }
                    let Some(c) = children.get_mut(&parent) else {
                        return Err(E::from(store_corrupt("Missing commit parent edge")));
                    };
                    *c -= 1;
                    if *c == 0 && queued.insert(parent) {
                        if topo {
                            topological.push(parent);
                        } else {
                            ready.push((graph.time(parent), Reverse(serial), parent));
                            serial += 1;
                        }
                    }
                }
            }
            if emitted.len() < limit && traversed != visible_count {
                return Err(E::from(store_corrupt("Cyclic commit history")));
            }
        }

        // Boundary commits in `u32` position space, matching `boundary_order`.
        let mut boundary = Vec::new();
        if walk.boundary {
            let mut shown = BitSet::with_bits(graph.len());
            for &pos in &emitted {
                shown.insert(pos);
            }
            let mut seen_b = BitSet::with_bits(graph.len());
            let mut found = Vec::new();
            for &pos in &emitted {
                for &parent in graph.parents(pos).iter() {
                    if !shown.contains(parent) && seen_b.insert(parent) {
                        found.push(parent);
                    }
                }
            }
            if !found.is_empty() {
                let mut members = BitSet::with_bits(graph.len());
                for &pos in &found {
                    members.insert(pos);
                }
                let mut b_children = std::collections::HashMap::<
                    u32,
                    u32,
                    std::hash::BuildHasherDefault<GraphPosHasher>,
                >::default();
                for &pos in &found {
                    for &parent in graph.parents(pos).iter() {
                        if members.contains(parent) {
                            *b_children.entry(parent).or_default() += 1;
                        }
                    }
                }
                let mut pending = found;
                pending.retain(|p| !b_children.contains_key(p));
                boundary.reserve(pending.len());
                match walk.order {
                    Order::Default | Order::Topo => {
                        while let Some(pos) = pending.pop() {
                            boundary.push(pos);
                            for &parent in graph.parents(pos).iter() {
                                if let Some(waiting) = b_children.get_mut(&parent) {
                                    *waiting -= 1;
                                    if *waiting == 0 {
                                        pending.push(parent);
                                    }
                                }
                            }
                        }
                    }
                    Order::Date | Order::AuthorDate => {
                        let mut serial = 0usize;
                        let mut ready = BinaryHeap::new();
                        for pos in pending.into_iter().rev() {
                            ready.push((graph.time(pos), Reverse(serial), pos));
                            serial += 1;
                        }
                        while let Some((_, _, pos)) = ready.pop() {
                            boundary.push(pos);
                            for &parent in graph.parents(pos).iter() {
                                if let Some(waiting) = b_children.get_mut(&parent) {
                                    *waiting -= 1;
                                    if *waiting == 0 {
                                        ready.push((graph.time(parent), Reverse(serial), parent));
                                        serial += 1;
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }

        // Verify graph health AND physical ODB coverage of every emitted row
        // (including parent OIDs printed by `%P`/`%p`) BEFORE streaming any
        // output bytes (ADR 0002).
        let mut all_positions = Vec::with_capacity(emitted.len() + boundary.len());
        all_positions.extend_from_slice(&emitted);
        all_positions.extend_from_slice(&boundary);
        if needs_parents {
            for &pos in emitted.iter().chain(&boundary) {
                all_positions.extend_from_slice(graph.parents(pos).as_ref());
            }
        }
        if let Err(err) = graph.check_query() {
            if distrusted(&err) {
                return Ok(false);
            }
            return Err(E::from(Error::from(err)));
        }
        all_positions.sort_unstable();
        all_positions.dedup();
        let db = self
            .inner
            .object_database()
            .map_err(|e| E::from(Error::from(e)))?;
        if !graph
            .covered(&db, &all_positions)
            .map_err(|e| E::from(Error::from(e)))?
        {
            return Ok(false);
        }

        let mut parent_buf = Vec::new();
        let mut stream_pos = |pos: u32, mark: Option<u8>| -> Result<(), E> {
            let id = ObjectId::from(graph.id(pos));
            let tree = needs_tree
                .then(|| graph.tree(pos).map(ObjectId::from))
                .transpose()
                .map_err(|e| E::from(Error::from(e)))?;
            if needs_parents {
                parent_buf.clear();
                for &p in graph.parents(pos).iter() {
                    parent_buf.push(graph.id(p).into());
                }
            }
            emit(GraphLogRow {
                id,
                tree,
                parents: &parent_buf,
                committer_time: graph.time(pos),
                mark,
            })
        };
        if walk.reverse {
            for &pos in boundary.iter().rev() {
                stream_pos(pos, Some(b'-'))?;
            }
            for &pos in emitted.iter().rev() {
                stream_pos(pos, None)?;
            }
        } else {
            for &pos in &emitted {
                stream_pos(pos, None)?;
            }
            for &pos in &boundary {
                stream_pos(pos, Some(b'-'))?;
            }
        }
        Ok(true)
    }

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
        let mut similarity = options.similarity;
        similarity.configure_limit(self)?;
        similarity
            .with_rename_warnings(|| {
                self.history_filtered_for_log(revisions, options, mailmap, false)
            })
            .map(|(entries, _)| entries)
    }

    pub(crate) fn history_filtered_for_log(
        &self,
        revisions: &[&BStr],
        options: &HistoryOptions<'_>,
        mailmap: Option<&Mailmap>,
        separate: bool,
    ) -> Result<Vec<HistoryEntry>, Error> {
        self.history_filtered_for_log_with_combined(revisions, options, mailmap, separate, None)
    }

    pub(crate) fn history_filtered_for_log_with_combined(
        &self,
        revisions: &[&BStr],
        options: &HistoryOptions<'_>,
        mailmap: Option<&Mailmap>,
        separate: bool,
        mut combined_ctx: Option<&mut Option<crate::combined_diff::CombinedContext>>,
    ) -> Result<Vec<HistoryEntry>, Error> {
        match self.history_filtered_from(
            revisions,
            options,
            mailmap,
            separate,
            true,
            combined_ctx.as_deref_mut(),
        ) {
            // The commits decide whenever a commit-graph row disagrees with
            // one of them, or cannot be read.
            Err(Error::Other(error)) if error.is::<crate::rev_list::StaleGraph>() => {
                if let Some(slot) = combined_ctx {
                    *slot = None;
                }
                self.history_filtered_from(revisions, options, mailmap, separate, false, None)
            }
            result => result,
        }
    }

    /// `rows` lets the general walk take commits from commit-graph rows.
    fn history_filtered_from(
        &self,
        revisions: &[&BStr],
        options: &HistoryOptions<'_>,
        mailmap: Option<&Mailmap>,
        separate: bool,
        rows: bool,
        combined_ctx: Option<&mut Option<crate::combined_diff::CombinedContext>>,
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
        let mut pickaxe =
            ChangeFilter::compile(options)?.map(|change| HistoryPickaxe { change, separate });
        let common = self.common_anchor()?;
        let limits = GraphLimits::default();
        let mut overrides = self.parent_overrides(&common, limits)?;
        // Loading each node consumes its graft. Keep this decision stable
        // for the later changed-path Bloom check as well.
        let stored_edges = overrides.is_empty();
        if limit == 0 {
            if options.follow || options.line_trace.is_some() {
                let (tips, _) =
                    self.log_tips(revisions, walk, &mut InspectionObjects::new(self, &common)?)?;
                if options.line_trace.is_some()
                    && (tips.len() != 1
                        || !paths.is_empty()
                        || options.follow
                        || pickaxe.is_some()
                        || matches!(
                            options.diff,
                            HistoryDiff::Stat
                                | HistoryDiff::StatPatch
                                | HistoryDiff::Dirstat { .. }
                        ))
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
        let replaced = !crate::replace::for_reads(&self.inner)?.is_empty();
        // First parents of several tips need the full order (see `ordered`).
        if !walk.boundary
            && !walk.uses_graph_selection()
            && !walk.left_right
            && !walk.full_history
            && !options.show_pulls
            // Without paths, --simplify-merges requests topological
            // order but never rewrites an edge. Keep the bounded frontier.
            && !walk.simplifies(paths)
            && !(walk.first_parent
                && (walk.include_parents || options.graph)
                && !paths.is_empty()
                && !options.follow)
            && options.line_trace.is_none()
            && stored_edges
            && !replaced
            && let Some(entries) = self.history_walk_graph_fast(
                &common,
                revisions,
                options,
                if topo { Order::Topo } else { walk.order },
                &specs,
                &mut filter,
                &mut pickaxe,
                mailmap,
                limits,
                combined_ctx,
            )?
        {
            return Ok(entries);
        }
        let make_objects = || InspectionObjects::new(self, &common);
        let mut objects = if replaced {
            make_objects()?
        } else {
            crate::replace::without_objects(make_objects)?
        };
        objects.expect_long_walk();
        // Reuse the already-opened object reader for the lazy walk so pack
        // catalogs and delta-base caches are never duplicated.
        let (tips, exclude) = self.log_starts(revisions, walk, &mut objects)?;
        let selection = self.log_graph_selection(revisions, walk, options.filters.since)?;
        if options.line_trace.is_some()
            && (tips.len() != 1
                || !paths.is_empty()
                || options.follow
                || pickaxe.is_some()
                || matches!(
                    options.diff,
                    HistoryDiff::Stat | HistoryDiff::StatPatch | HistoryDiff::Dirstat { .. }
                ))
        {
            return Err(Error::UnsupportedCapability(
                "-L requires one starting revision and no path, follow, pickaxe or stat options",
            ));
        }
        let mut sources = IdMap::default();
        for (index, (tip, _)) in tips.iter().enumerate() {
            sources.entry(*tip).or_insert(index);
        }
        let abbreviate = || self.abbreviations_for(options.abbreviation, walk.max_count);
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
        if exclude.is_empty()
            && !topo
            && !require_children
            && !options.follow
            && !walk.full_history
            && !walk.rewrite_merges()
            && !options.show_pulls
            && !walk.include_parents
            && !(walk.reverse && pickaxe.is_some())
            && !options.graph
            && !walk.boundary
            && selection.is_none()
            && options.line_trace.is_none()
            && walk.max_count.is_some()
        {
            let mut changes = TreeChanges::with_reader_for_repo(self, objects)?;
            return self.history_lazy_odb_fast(
                &tips,
                overrides,
                options,
                &specs,
                &mut changes,
                &mut filter,
                &mut pickaxe,
                &mut abbreviations,
                mailmap,
                limits,
            );
        }
        let make_changes = || TreeChanges::new(self);
        let mut changes = if replaced {
            make_changes()?
        } else {
            crate::replace::without_objects(make_changes)?
        };
        // Stored edges are what a commit-graph row describes. An author-date
        // order needs every commit itself.
        let rows = if rows
            && stored_edges
            && !replaced
            && walk.order != Order::AuthorDate
            && self.config_bool("core.commitgraph")? != Some(false)
        {
            use crate::store::Error as Store;
            match WalkGraph::open_query(&common.sub(b"objects")?, self.object_hash(), &[]) {
                Ok(graph) => graph,
                Err(Store::Malformed(_) | Store::GenerationMismatch(_) | Store::Checksum(_)) => {
                    None
                }
                Err(error) => return Err(error.into()),
            }
        } else {
            None
        };
        let rows = rows.as_ref();
        let stale_rows = |graph: &WalkGraph| {
            use crate::store::Error as Store;
            match graph.check_query() {
                Err(Store::Malformed(_) | Store::GenerationMismatch(_) | Store::Checksum(_)) => {
                    Err(Error::Other(Box::new(crate::rev_list::StaleGraph)))
                }
                result => result.map_err(Error::from),
            }
        };
        let starts: Vec<_> = tips.iter().map(|(id, _)| *id).collect();
        let nodes::Loaded {
            nodes,
            excluded,
            authors,
        } = nodes::load(
            self,
            &mut objects,
            &mut overrides,
            rows,
            &nodes::Request {
                tips: &starts,
                exclude: &exclude,
                // Merge simplification measures the excluded history, and a
                // line trace follows its own parents.
                bounded: !walk.rewrite_merges() && options.line_trace.is_none(),
                author_dates: walk.order == Order::AuthorDate,
                limits,
            },
        )?;
        if let Some(graph) = rows {
            stale_rows(graph)?;
        }
        let bottoms: HashSet<_> = exclude.iter().copied().collect();
        let mut pending = Vec::new();

        let mut trace = options
            .line_trace
            .map(|spec| {
                let algorithm = self
                    .config_value("diff.algorithm")
                    .map(crate::diff_options::DiffAlgorithm::parse)
                    .transpose()?
                    .unwrap_or_default();
                line_trace::walk(
                    self,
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
            match WalkGraph::open_query(&common.sub(b"objects")?, self.object_hash(), &keys) {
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
                    let bloom_unchanged = if let Some(graph) = &bloom
                        && let Some(pos) = graph.position(id.oid())
                    {
                        node.parents.len() == 1
                            && graph.parents(pos).len() == 1
                            && graph.unchanged(pos)
                            && graph.tree(pos)? == node.tree.oid()
                            && graph.id(graph.parents(pos)[0]) == node.parents[0].oid()
                    } else {
                        false
                    };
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
        let mut visible = IdMap::default();
        let mut children = IdMap::<usize>::default();
        pending.extend(tips.iter().rev().map(|(id, _)| *id));
        let mut follow = options
            .follow
            .then(|| paths.first().map(|path| Follow::new(path, false)))
            .flatten();
        // Following one parent or excluding a range affects the lanes, not the
        // parent IDs in a commit header. Path simplification rewrites those
        // IDs only on request, and then a parent outside the range stays.
        let rewrite = walk.simplifies(paths)
            || (!paths.is_empty() && (options.graph || walk.include_parents));
        let limited = decisions.is_some() || ordered;
        let mut cut: IdMap<Vec<ObjectId>> = IdMap::default();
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
                && graph.tree(pos)? == tree.oid()
                && graph.id(graph.parents(pos)[0]) == parents[0].oid()
            {
                show = false;
            } else if !limiting.is_empty() {
                if parents.is_empty() {
                    show = !changes.treesame_opt(None, tree, &specs)?;
                }
                for parent in &parents {
                    if changes.treesame(nodes[parent].tree, tree, &specs)? {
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
            if walk.order == Order::AuthorDate {
                let author = authors.get(&id).copied();
                author.ok_or_else(|| store_corrupt("Missing author date"))
            } else {
                Ok(nodes[&id].time)
            }
        };
        if let Some(graph) = &bloom {
            graph.check_query()?;
        }
        let mut fixed = if ordered {
            let within = |id: &ObjectId| !excluded.contains(id) && !off_path(id);
            let graph = bloom.is_some()
                || walk.orders_first_parents(true)
                    && stored_edges
                    && !replaced
                    && self.config_bool("core.commitgraph")? != Some(false)
                    && WalkGraph::open_query(&common.sub(b"objects")?, self.object_hash(), &[])?
                        .is_some();
            let counted = |id: &ObjectId, first: bool| {
                let parents = nodes[id].parents.iter().copied();
                parents.take(if first { 1 } else { usize::MAX })
            };
            let mut waiting = IdMap::<usize>::default();
            let mut reached = IdSet::default();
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
                heads.reverse();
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
        let mut queued = IdSet::default();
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
        // Start with the most recent independent tip; for equal timestamps,
        // keep earlier tips higher on the stack so they are emitted first.
        topological.reverse();
        topological.sort_by_key(|id| nodes[id].time);
        let mut skip = walk.skip;
        let mut decorations = self.history_decorations(options.decorate)?;
        let mut traversed = 0;
        let mut simplified = IdMap::default();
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
                    && (!options.filters.requires_commit() || {
                        let text = nodes::text(&mut objects, rows, self.object_hash(), id, node)?;
                        let commit = Commit::parse(&text, self.object_hash())?;
                        filter.matches_with_mailmap(&commit, mailmap)?
                    })
                    && past_skip(&mut skip);
            if selected && hold && !replayed {
                held.push(id);
                full = held.len() == limit;
            } else if selected {
                // Only a commit that got this far passes a rename on.
                let step = match &mut follow {
                    Some(follow) => {
                        let lines = if walk.first_parent {
                            node.parents.len().min(1)
                        } else {
                            node.parents.len()
                        };
                        let parents: Vec<_> = node.parents[..lines]
                            .iter()
                            .map(|parent| (*parent, nodes[parent].tree))
                            .collect();
                        Some(follow.step(
                            &mut changes,
                            (id, node.tree),
                            &parents,
                            false,
                            options,
                        )?)
                    }
                    None => None,
                };
                let mut pair = if trace.is_none()
                    && (!merge || walk.first_parent)
                    && (options.diff != HistoryDiff::None || pickaxe.is_some() || options.follow)
                {
                    let parent = node.parents.first().map(|id| nodes[id].tree);
                    if let Some(step) = &step {
                        changes.between_step(parent, node.tree, step)?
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
                    && options
                        .similarity
                        .history_renames
                        .unwrap_or(limiting.is_empty())
                    && !options.follow
                    && (pickaxe.is_some()
                        || matches!(
                            options.diff,
                            HistoryDiff::NameOnly
                                | HistoryDiff::NameStatus
                                | HistoryDiff::Patch
                                | HistoryDiff::Stat
                                | HistoryDiff::StatPatch
                                | HistoryDiff::Dirstat { .. }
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
                if let Some(step) = step {
                    step.apply(&mut pair, &mut detected);
                }
                let matched = match pickaxe.as_mut() {
                    Some(pickaxe) => pickaxe.select(
                        &mut changes,
                        &mut pair,
                        node.parents.iter().map(|p| Ok(nodes[p].tree)),
                        node.tree,
                        &specs,
                        options,
                    )?,
                    None => !options.follow || !pair.is_empty(),
                };
                if matched {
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
                        data: nodes::text(&mut objects, rows, self.object_hash(), id, node)?
                            .into_owned(),
                        display_parents,
                        graph_parents,
                        skipped_graph_rows: Vec::new(),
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
            let mut found = Vec::new();
            for entry in &entries {
                for parent in &nodes[&entry.id].parents {
                    if shown.contains(parent) || !seen.insert(*parent) {
                        continue;
                    }
                    found.push(*parent);
                }
            }
            let listed = boundary_order(found, &nodes, walk.order, priority)?;
            for id in listed {
                let node = nodes
                    .get(&id)
                    .ok_or_else(|| store_corrupt("Missing boundary commit"))?;
                entries.push(HistoryEntry {
                    id,
                    shallow: node.shallow,
                    abbreviation: abbreviations.abbreviate(id)?,
                    source: Vec::new(),
                    data: nodes::text(&mut objects, rows, self.object_hash(), id, node)?
                        .into_owned(),
                    display_parents: node.parents.clone(),
                    graph_parents: None,
                    skipped_graph_rows: Vec::new(),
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
        if let Some(graph) = rows {
            stale_rows(graph)?;
        }
        Ok(entries)
    }

    /// The graph reader binds Bloom keys at open. Retain just one extra
    /// view for a renamed path and guard against concurrent republication
    /// changing the position space. A miss can never cross commit IDs.
    fn renamed_unchanged(
        &self,
        cache: &mut Option<(Rc<[u8]>, WalkGraph)>,
        path: &Rc<[u8]>,
        rows: &WalkGraph,
        pos: u32,
    ) -> Result<bool, Error> {
        if pos as usize >= rows.len()
            || path.iter().any(|b| b"*?[\\".contains(b))
            || path.starts_with(b":")
        {
            return Ok(false);
        }
        if cache.as_ref().is_none_or(|(key, _)| key != path) {
            let objects = self.common_anchor()?.sub(b"objects")?;
            let view = WalkGraph::open_query(&objects, self.object_hash(), &[path])?;
            *cache = Some((path.clone(), view.unwrap_or_default()));
        }
        let Some((_, view)) = cache else {
            return Ok(false);
        };
        let unchanged =
            (pos as usize) < view.len() && view.id(pos) == rows.id(pos) && view.unchanged(pos);
        view.check_query()?;
        Ok(unchanged)
    }

    /// The starting commits of a log and the commits its ranges exclude.
    fn log_starts(
        &self,
        revisions: &[&BStr],
        walk: &RevListOptions,
        objects: &mut InspectionObjects,
    ) -> Result<(Vec<LogTip>, Vec<ObjectId>), Error> {
        if !walk.has_ref_selectors()
            && (revisions.is_empty() || revisions.len() == 1 && revisions[0] == b"HEAD".as_slice())
        {
            let head = objects.head_commit(self)?;
            return Ok((vec![(head, b"HEAD".to_vec())], Vec::new()));
        }
        self.log_tips(revisions, walk, objects)
    }

    /// Walk the commit-graph for `log`. Reads no commit object that the
    /// walk passes over, and no tree of a commit whose changed-path filter
    /// rules out the requested paths. Verifies that visited rows still exist
    /// as objects. `None` leaves the query to the walks that follow.
    #[allow(clippy::too_many_arguments)]
    fn history_walk_graph_fast(
        &self,
        common: &crate::fsx::Anchor,
        revisions: &[&BStr],
        options: &HistoryOptions<'_>,
        order: crate::rev_list::Order,
        specs: &crate::pathspec::Pathspecs<'_>,
        filter: &mut Filter,
        pickaxe: &mut Option<HistoryPickaxe>,
        mailmap: Option<&Mailmap>,
        limits: GraphLimits,
        combined_ctx: Option<&mut Option<crate::combined_diff::CombinedContext>>,
    ) -> Result<Option<Vec<HistoryEntry>>, Error> {
        let walk = &options.walk;
        let paths = options.paths;
        let limit = walk.max_count.unwrap_or(usize::MAX);
        // Without a commit-graph these read the whole history on any path,
        // so the same walk serves them over an empty graph.
        let anywhere = order != crate::rev_list::Order::Default || options.follow;
        let without_graph = |filter: &mut Filter, pickaxe: &mut Option<HistoryPickaxe>| {
            if !anywhere {
                return Ok(None);
            }
            self.history_walk_graph(
                &WalkGraph::default(),
                &AtomicBool::new(false),
                false,
                revisions,
                options,
                order,
                specs,
                filter,
                pickaxe,
                mailmap,
                limits,
                None,
            )
        };
        if self.config_bool("core.commitgraph")? == Some(false) {
            return without_graph(filter, pickaxe);
        }
        let read_changed_paths = self.config_bool("commitgraph.readchangedpaths")? != Some(false);
        let bloom_keys = if !paths.is_empty() && read_changed_paths {
            bloom_path_keys(specs)
        } else {
            None
        };
        let objects = common.sub(b"objects")?;
        if limit <= 256
            && !anywhere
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
        // Report damage for date-ordered pages regardless of graph size,
        // just as for path-limited walks.
        let optional = anywhere
            && order != crate::rev_list::Order::Date
            && (paths.is_empty() || options.follow);
        let damaged = |error: &crate::store::Error| {
            use crate::store::Error as Store;
            matches!(error, Store::Malformed("missing commit-graph chain layer"))
                || optional
                    && matches!(
                        error,
                        Store::Malformed(_) | Store::GenerationMismatch(_) | Store::Checksum(_)
                    )
        };
        match WalkGraph::with_query(
            &objects,
            self.object_hash(),
            bloom_keys.as_deref().unwrap_or_default(),
            |graph, damaged| {
                self.history_walk_graph(
                    graph,
                    damaged,
                    bloom_keys.is_some(),
                    revisions,
                    options,
                    order,
                    specs,
                    filter,
                    pickaxe,
                    mailmap,
                    limits,
                    combined_ctx,
                )
            },
        ) {
            Ok(Some(entries)) => entries,
            Ok(None) => without_graph(filter, pickaxe),
            Err(error) if damaged(&error) => without_graph(filter, pickaxe),
            Err(error) => Err(error.into()),
        }
    }

    /// Resolve plain names without reading a commit. `None` when a revision
    /// needs more than that or names a commit outside the graph.
    #[allow(clippy::type_complexity)]
    fn graph_starts(
        &self,
        graph: &WalkGraph,
        revisions: &[&BStr],
        walk: &RevListOptions,
    ) -> Result<Option<(Vec<(u32, Vec<u8>)>, Vec<u32>)>, Error> {
        if graph.len() == 0 {
            return Ok(None);
        }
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
        let mut seen = HashSet::new();
        tips.retain(|(pos, _)| seen.insert(*pos));
        Ok(Some((tips, excludes)))
    }

    /// The walk of [`Self::history_walk_graph_fast`]. Its result is valid
    /// only after checking for failed graph reads.
    #[allow(clippy::too_many_arguments)]
    fn history_walk_graph(
        &self,
        rows: &WalkGraph,
        damaged: &AtomicBool,
        use_bloom: bool,
        revisions: &[&BStr],
        options: &HistoryOptions<'_>,
        order: crate::rev_list::Order,
        specs: &crate::pathspec::Pathspecs<'_>,
        filter: &mut Filter,
        pickaxe: &mut Option<HistoryPickaxe>,
        mailmap: Option<&Mailmap>,
        limits: GraphLimits,
        combined_ctx: Option<&mut Option<crate::combined_diff::CombinedContext>>,
    ) -> Result<Option<Vec<HistoryEntry>>, Error> {
        let walk = &options.walk;
        let limit = walk.max_count.unwrap_or(usize::MAX);
        let waits = order != crate::rev_list::Order::Default;
        let limited = !options.paths.is_empty() && !options.follow;
        let bounded_page =
            walk.max_count.is_some_and(|n| n <= 256) && !options.follow && pickaxe.is_none();
        let bounded_reader = bounded_page || (!limited && !options.follow && pickaxe.is_none());
        let mut changes = crate::replace::without_objects(|| {
            if bounded_reader {
                TreeChanges::new_bounded(self)
            } else {
                TreeChanges::new(self)
            }
        })?;
        let mut graph = LogGraph::new(rows);
        let (tips, excludes) = match self.graph_starts(rows, revisions, walk)? {
            Some(starts) => starts,
            None => {
                let (tips, excludes) = self.log_starts(revisions, walk, &mut changes.objects)?;
                let mut roots: Vec<_> = tips.iter().map(|tip| tip.0).collect();
                roots.extend(&excludes);
                // The lazy walk reads fewer of the commits outside the graph.
                if !waits
                    && !options.follow
                    && !limited
                    && excludes.is_empty()
                    && walk.max_count.is_some()
                    && !roots.iter().all(|&id| graph.is_indexed(id))
                {
                    return Ok(None);
                }
                let mut roots =
                    graph.load(&roots, &mut changes.objects, self.object_hash(), limits)?;
                let excludes = roots.split_off(tips.len());
                let names = tips.into_iter().map(|(_, name)| name);
                (roots.into_iter().zip(names).collect(), excludes)
            }
        };
        if options.follow && tips.len() > 1 {
            return Err(Error::UnsupportedCapability(
                "--follow requires one starting commit",
            ));
        }
        // Another tip can reach the other parents of a merge, which then
        // decide its place in the order.
        if walk.first_parent && waits && tips.len() > 1 {
            return Ok(None);
        }
        if (options.follow || limited) && !bounded_page {
            changes.objects.expect_long_walk();
        }
        // Promote compact 16B CDAT suffixes for medium non-path graphs on
        // wider pages (`limit > 500`) so deep listings avoid thousands of
        // unbuffered 16-byte `pread64`s without paying a multi-MiB copy on
        // short `-n 50` / `-n 200` pages.
        if !limited && rows.len() <= 250_000 && limit > 500 {
            rows.promote_wide_non_path();
        }
        let positions: Vec<_> = tips.iter().map(|tip| tip.0).collect();
        let mut renamed = None;
        let mut presence = walker::Presence::default();
        let Some(mut walker) = Walker::new(
            self,
            graph,
            changes,
            damaged,
            WalkOptions {
                order,
                first_parent: walk.first_parent,
                since: options.filters.since,
                use_bloom,
                max_count: walk.max_count,
                specs: limited.then_some(specs),
                hash: self.object_hash(),
                limits,
            },
            &positions,
            &excludes,
        )?
        else {
            return Ok(None);
        };

        let mut abbreviations = crate::replace::without_objects(|| {
            self.abbreviations_for(options.abbreviation, walk.max_count)
        })?;
        let mut decorations = self.history_decorations(options.decorate)?;
        let simple_follow = options.follow
            && use_bloom
            && !walk.reverse
            && !options.filters.selective(walk)
            && walk.skip == 0;
        let mut follow = options
            .follow
            .then(|| {
                options
                    .paths
                    .first()
                    .map(|path| Follow::new(path, simple_follow))
            })
            .flatten();
        let classified = options.similarity.rewrites.is_some()
            || options.similarity.copies.is_some()
            || options.similarity.copies_harder;
        let rewrite = limited && (options.graph || walk.include_parents);
        let mut skip = walk.skip;
        let mut entries = Vec::new();
        let mut commit_bytes = 0usize;
        // Git reverses the selected commits before it looks at any diff, so
        // the diff filters neither extend the count nor see newer paths.
        let hold = walk.reverse && (options.follow || pickaxe.is_some());
        let mut held = Vec::new();
        let preselected = if !limited
            && !options.follow
            && !options.graph
            && !walk.first_parent
            && !walk.reverse
            && walk.max_count.is_none()
            && !options.filters.selective(walk)
            && walk.skip == 0
            && options.diff == HistoryDiff::None
            && !options.show_trees
            && !crate::diff::failpoint_active()
            && let Some(needle) = options.pickaxe
            && let Some(HistoryPickaxe {
                change: ChangeFilter::Count(search),
                separate: false,
            }) = pickaxe
            && matches!(search.pattern, Occurrences::Literal(_))
        {
            held = literal::select(&mut walker, options, search, needle)?;
            true
        } else {
            false
        };
        let mut replayed = preselected;
        let batch_commits = !options.filters.requires_commit()
            && options.diff == HistoryDiff::None
            && !options.follow
            && pickaxe.is_none()
            && !options.graph
            && !rewrite
            && !hold
            && !preselected;
        let mut batched_rows: Vec<(u32, walker::WalkParents)> = Vec::new();
        let mut batched_sources: Vec<usize> = Vec::new();
        let has_date_filter = filter.has_date_filter();

        while entries.len() + batched_rows.len() < limit {
            let next = if replayed || held.len() == limit {
                None
            } else {
                walker.next_with_parents()?
            };
            let (pos, raw_parents) = if let Some(pair) = next {
                pair
            } else {
                replayed = true;
                match held.pop() {
                    Some(pos) => {
                        let ps = walker::WalkParents::from_parents(walker.graph.parents(pos));
                        (pos, ps)
                    }
                    None => break,
                }
            };
            // No child counting or display-parent rewrite can revisit a
            // decision here. A negative first-parent comparison needs
            // neither a heap-allocated parent list nor a decision entry.
            if simple_follow
                && let [parent] = *raw_parents.as_slice()
                && let Some(track) = &mut follow
                && track.path(pos).as_ref() == options.paths[0]
                && (presence.unchanged(pos) || walker.graph.unchanged(pos))
            {
                track.carry(pos, &[parent]);
                walker.advance(pos, &[parent])?;
                continue;
            }
            if limited
                && use_bloom
                && !waits
                && !rewrite
                && !replayed
                && let Some(&first) = raw_parents.first()
                && walker.graph.unchanged(pos)
            {
                walker.advance(pos, &[first])?;
                continue;
            }
            let bloom_hit = limited && use_bloom && !waits && !rewrite && !replayed;
            if let Some(max) = walk.max_count {
                walker.set_remaining(Some(max.saturating_sub(entries.len() + batched_rows.len())));
            }
            let (show, following) =
                walker.decide_with_bloom_and_parents(pos, raw_parents.as_slice(), bloom_hit)?;
            let mut data = None;
            let mut selected = replayed
                || show
                    && walk.selects_parent_count(raw_parents.len())
                    && (!has_date_filter || filter.within_date_filter(walker.graph.time(pos)));
            if selected && !replayed {
                if options.filters.requires_commit() {
                    let Some(bytes) = walker.commit(pos)? else {
                        return Ok(None);
                    };
                    let commit = Commit::parse(&bytes, self.object_hash())?;
                    selected = filter.matches_with_mailmap(&commit, mailmap)?;
                    data = Some(bytes);
                }
                selected = selected && past_skip(&mut skip);
                if selected && hold {
                    held.push(pos);
                    selected = false;
                }
            }
            if selected && batch_commits {
                let source = walker.source(pos);
                batched_rows.push((pos, raw_parents));
                batched_sources.push(source);
                if batched_rows.len() < limit {
                    if order == crate::rev_list::Order::Date
                        && walk.max_count.is_some()
                        && tips.len() == 1
                        && excludes.is_empty()
                        && options.paths.is_empty()
                    {
                        walker.queue_dates(&following);
                    } else {
                        walker.advance(pos, &following)?;
                    }
                }
                continue;
            }
            if selected {
                let raw_parents_slice = raw_parents.as_slice();
                let untouched = if let Some(track) = &follow
                    && use_bloom
                    && !raw_parents_slice.is_empty()
                {
                    let path = track.path(pos);
                    if path.as_ref() == options.paths[0] {
                        presence.unchanged(pos) || walker.graph.unchanged(pos)
                    } else {
                        self.renamed_unchanged(&mut renamed, path, rows, pos)?
                    }
                } else {
                    false
                };
                let merge = raw_parents_slice.len() > 1;
                if let Some(track) = &mut follow
                    && (untouched && !merge
                        || merge
                            && use_bloom
                            && !walk.first_parent
                            && excludes.is_empty()
                            && options.filters.since.is_none()
                            && track.path(pos).as_ref() == options.paths[0]
                            && !presence.may_rename(
                                &mut walker,
                                pos,
                                &raw_parents_slice[usize::from(untouched)..],
                                &options.paths[0],
                                if walk.max_count.is_some() {
                                    256
                                } else {
                                    usize::MAX
                                },
                            )?)
                {
                    track.carry(pos, raw_parents_slice);
                    if !replayed {
                        walker.advance(pos, &following)?;
                    }
                    continue;
                }
                let need_trees =
                    follow.is_some() || options.diff != HistoryDiff::None || pickaxe.is_some();
                let (tree, first_parent_tree) = if need_trees {
                    let tree = walker.tree_cached(pos)?;
                    let first_parent_tree = raw_parents_slice
                        .first()
                        .map(|&parent| walker.tree_cached(parent))
                        .transpose()?;
                    (Some(tree), first_parent_tree)
                } else {
                    (None, None)
                };
                let step = match &mut follow {
                    Some(follow) => {
                        let tree = tree.unwrap_or_else(|| ObjectId::null(self.object_hash()));
                        let lines = if walk.first_parent {
                            raw_parents_slice.len().min(1)
                        } else {
                            raw_parents_slice.len()
                        };
                        let parents = raw_parents_slice[..lines]
                            .iter()
                            .map(|&parent| Ok((parent, walker.tree_cached(parent)?)))
                            .collect::<Result<Vec<_>, Error>>()?;
                        Some(follow.step(
                            &mut walker.changes,
                            (pos, tree),
                            &parents,
                            untouched,
                            options,
                        )?)
                    }
                    None => None,
                };
                let changes = &mut walker.changes;
                let mut pair = if !preselected
                    && (!merge || walk.first_parent)
                    && (options.diff != HistoryDiff::None || pickaxe.is_some() || options.follow)
                {
                    let tree = tree.unwrap_or_else(|| ObjectId::null(self.object_hash()));
                    if let Some(step) = &step {
                        changes.between_step(first_parent_tree, tree, step)?
                    } else {
                        changes.between_listing(
                            first_parent_tree,
                            tree,
                            specs,
                            options.show_trees || options.find_object.is_some(),
                        )?
                    }
                } else {
                    Changes::new()
                };
                let mut detected = if (!classified || pickaxe.is_some())
                    && options
                        .similarity
                        .history_renames
                        .unwrap_or(options.paths.is_empty())
                    && (pickaxe.is_some()
                        || matches!(
                            options.diff,
                            HistoryDiff::NameOnly
                                | HistoryDiff::NameStatus
                                | HistoryDiff::Patch
                                | HistoryDiff::Stat
                                | HistoryDiff::StatPatch
                                | HistoryDiff::Dirstat { .. }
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
                if let Some(step) = step {
                    step.apply(&mut pair, &mut detected);
                }
                let matched = match pickaxe.as_mut() {
                    _ if preselected => true,
                    Some(pickaxe) => {
                        let tree = tree.unwrap_or_else(|| ObjectId::null(self.object_hash()));
                        pickaxe.select(
                            changes,
                            &mut pair,
                            raw_parents_slice.iter().map(|&p| walker.graph.tree(p)),
                            tree,
                            specs,
                            options,
                        )?
                    }
                    None => !options.follow || !pair.is_empty(),
                };
                if matched {
                    let data = match data {
                        Some(data) => data,
                        None => match walker.commit(pos)? {
                            Some(data) => data,
                            None => return Ok(None),
                        },
                    };
                    commit_bytes = commit_bytes.saturating_add(data.len());
                    if commit_bytes > 512 * 1024 * 1024 {
                        return Err(store_corrupt("History query limit exceeded"));
                    }
                    let objects = &mut walker.changes.objects;
                    let (diff, files) = if classified
                        && options.diff != HistoryDiff::None
                        && !options.follow
                        && pickaxe.is_none()
                    {
                        render_classified_history(
                            self,
                            objects,
                            pair,
                            first_parent_tree,
                            options.diff,
                            options.similarity,
                        )?
                    } else {
                        render_history_diff(
                            objects,
                            pair,
                            &detected,
                            options.diff,
                            Some(&mut abbreviations),
                        )?
                    };
                    let display = if rewrite {
                        walker.rewritten_parents(&following)?
                    } else {
                        raw_parents.to_vec()
                    };
                    let mut graph_parents = None;
                    if options.graph {
                        let mut lanes = Vec::new();
                        for &parent in if rewrite { &display } else { &following } {
                            if walker.leaves_range(parent)?
                                || !walk.selects_parent_count(walker.graph.parents(parent).len())
                                || (has_date_filter
                                    && !filter.within_date_filter(walker.graph.time(parent)))
                            {
                                continue;
                            }
                            // A lane leads to a commit that the log lists.
                            if options.filters.requires_commit() {
                                let Some(data) = walker.commit(parent)? else {
                                    return Ok(None);
                                };
                                let commit = Commit::parse(&data, self.object_hash())?;
                                if !filter.matches_with_mailmap(&commit, mailmap)? {
                                    continue;
                                }
                            }
                            lanes.push(parent);
                        }
                        graph_parents = (lanes != display).then(|| {
                            let ids = lanes.iter().map(|&pos| walker.graph.id(pos));
                            ids.collect()
                        });
                    }
                    let id = walker.graph.id(pos);
                    entries.push(HistoryEntry {
                        id,
                        shallow: false,
                        abbreviation: abbreviations.abbreviate(id)?,
                        source: tips[walker.source(pos)].1.clone(),
                        data,
                        display_parents: display.iter().map(|&pos| walker.graph.id(pos)).collect(),
                        graph_parents,
                        skipped_graph_rows: Vec::new(),
                        decorations: decorations.remove(&id).unwrap_or_default(),
                        files,
                        name_status: options.diff == HistoryDiff::NameStatus,
                        diff,
                        mark: None,
                    });
                }
            }
            if !replayed && entries.len() < limit {
                if order == crate::rev_list::Order::Date
                    && walk.max_count.is_some()
                    && tips.len() == 1
                    && excludes.is_empty()
                    && options.paths.is_empty()
                {
                    walker.queue_dates(&following);
                } else {
                    walker.advance(pos, &following)?;
                }
            }
        }
        let mut combined_pairs: Vec<(ObjectId, [ObjectId; 2], ObjectId, [u32; 2])> = Vec::new();
        if !batched_rows.is_empty() {
            const MAX_COMMIT_BYTES: usize = 512 * 1024 * 1024;
            let Some(payloads) =
                walker.batch_commits(&batched_rows, &mut commit_bytes, MAX_COMMIT_BYTES)?
            else {
                return Ok(None);
            };
            entries.reserve(payloads.len());
            if combined_ctx.is_some() {
                combined_pairs.reserve(batched_rows.len());
            }
            for (((_, raw_parents), source), (id, display_parents, tree, data)) in
                batched_rows.into_iter().zip(batched_sources).zip(payloads)
            {
                if combined_ctx.is_some()
                    && let [p0, p1] = *raw_parents.as_slice()
                    && let [pid0, pid1] = *display_parents.as_slice()
                {
                    combined_pairs.push((id, [pid0, pid1], tree, [p0, p1]));
                }
                entries.push(HistoryEntry {
                    id,
                    shallow: false,
                    abbreviation: abbreviations.abbreviate(id)?,
                    source: tips[source].1.clone(),
                    data,
                    display_parents,
                    graph_parents: None,
                    skipped_graph_rows: Vec::new(),
                    decorations: decorations.remove(&id).unwrap_or_default(),
                    files: Vec::new(),
                    name_status: false,
                    diff: CommitDiff::default(),
                    mark: None,
                });
            }
        }
        // Every listed commit was read and compared with its row. The tips
        // can stay unlisted, so ask the object store about them. Rows the
        // frontier only settled are not looked up.
        let starts: Vec<u32> = positions
            .iter()
            .copied()
            .filter(|&pos| (pos as usize) < rows.len())
            .collect();
        if let [start] = starts.as_slice() {
            // Reuse the walk's pack catalog. A listed tip has already
            // passed the row check. For a skipped tip, checking one commit
            // is cheaper than scanning the index again for its presence.
            if entries
                .first()
                .is_none_or(|entry| entry.id != walker.graph.id(*start))
                && walker.commit(*start)?.is_none()
            {
                return Ok(None);
            }
        } else if !starts.is_empty() {
            let db = crate::replace::without_objects(|| self.inner.object_database())?;
            if !rows.covered(&db, &starts)? {
                return Ok(None);
            }
        }
        if let Some(slot) = combined_ctx
            && !combined_pairs.is_empty()
            && rows.check_query().is_ok()
        {
            // Seed `known_trees` with the already-verified merge commit trees,
            // and batch-read + verify every unique unlisted parent commit
            // against its real commit object before trusting its tree OID
            // (so a stale CDAT row can never hide a changed file).
            let mut known_trees = IdMap::default();
            known_trees.reserve(combined_pairs.len() * 3);
            for &(id, _, tree, _) in &combined_pairs {
                known_trees.insert(id, tree);
            }
            let mut verify_ids = Vec::new();
            let mut verify_seen = IdSet::default();
            for (_, [pid0, pid1], _, _) in combined_pairs {
                for pid in [pid0, pid1] {
                    if !known_trees.contains_key(&pid) && verify_seen.insert(pid) {
                        verify_ids.push(pid);
                    }
                }
            }
            let mut covered = true;
            if !verify_ids.is_empty() {
                let hash = self.object_hash();
                walker
                    .changes
                    .objects
                    .batch_read_exact::<Error>(&verify_ids, |_, pid, obj| {
                        if !covered {
                            return Ok(());
                        }
                        let Some((ObjectKind::Commit, data)) = obj else {
                            covered = false;
                            return Ok(());
                        };
                        let commit = Commit::parse(&data, hash)?;
                        known_trees.insert(pid, commit.tree);
                        Ok(())
                    })?;
            }
            if covered {
                *slot = Some(crate::combined_diff::CombinedContext::new(
                    walker.changes,
                    known_trees,
                ));
            }
        }
        if hold {
            entries.reverse();
        }
        if walk.reverse {
            entries.reverse();
        }
        Ok(Some(entries))
    }

    /// Lazy committer-date priority walk when no commit-graph is active and
    /// `max_count` is set, avoiding reading the entire reachable history.
    /// Supports both unfiltered and default path-simplified walks with shallow
    /// directory-entry OID comparison (`treesame_opt`) and TREESAME parent
    /// pruning.
    #[allow(clippy::too_many_arguments)]
    fn history_lazy_odb_fast(
        &self,
        tips: &[LogTip],
        mut overrides: crate::graph::ParentOverrides,
        options: &HistoryOptions<'_>,
        specs: &crate::pathspec::Pathspecs<'_>,
        changes: &mut TreeChanges,
        filter: &mut Filter,
        pickaxe: &mut Option<HistoryPickaxe>,
        abbreviations: &mut crate::log_show::Abbreviations,
        mailmap: Option<&Mailmap>,
        limits: GraphLimits,
    ) -> Result<Vec<HistoryEntry>, Error> {
        #[derive(Clone)]
        enum LazyParents {
            Zero,
            One(ObjectId),
            Two([ObjectId; 2]),
            Many(Box<[ObjectId]>),
        }
        impl LazyParents {
            fn from_vec(v: Vec<ObjectId>) -> Self {
                match v.as_slice() {
                    [] => Self::Zero,
                    [a] => Self::One(*a),
                    [a, b] => Self::Two([*a, *b]),
                    _ => Self::Many(v.into_boxed_slice()),
                }
            }
            fn from_slice(s: &[ObjectId]) -> Self {
                match s {
                    [] => Self::Zero,
                    [a] => Self::One(*a),
                    [a, b] => Self::Two([*a, *b]),
                    _ => Self::Many(s.to_vec().into_boxed_slice()),
                }
            }
            fn as_slice(&self) -> &[ObjectId] {
                match self {
                    Self::Zero => &[],
                    Self::One(a) => std::slice::from_ref(a),
                    Self::Two(pair) => pair.as_slice(),
                    Self::Many(many) => many,
                }
            }
            fn len(&self) -> usize {
                self.as_slice().len()
            }
            fn to_vec(&self) -> Vec<ObjectId> {
                self.as_slice().to_vec()
            }
        }
        struct LazyNode {
            shallow: bool,
            data: Option<Vec<u8>>,
            parents: LazyParents,
            time: i64,
            tree: ObjectId,
        }
        // Keep a bounded window of commit payloads so sparse path walks over
        // tens of thousands of commits never accumulate commit bodies in RAM.
        const RETAINED_BUDGET: usize = 4 * 1024 * 1024;

        let walk = &options.walk;
        let limit = walk.max_count.unwrap_or(usize::MAX);
        let limited = !options.paths.is_empty();
        let mut nodes: IdMap<LazyNode> = IdMap::default();
        let mut edges = 0usize;
        let mut retained = 0usize;
        let mut emitted_bytes = 0usize;
        let hash = self.object_hash();
        let mut load = |id: ObjectId,
                        retain_data: bool,
                        nodes: &mut IdMap<LazyNode>,
                        objects: &mut InspectionObjects,
                        retained: &mut usize|
         -> Result<(), Error> {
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
            if nodes.len() >= limits.max_commits || edges > limits.max_parent_links {
                return Err(store_corrupt("History query limit exceeded"));
            }
            let keep = if retain_data && retained.saturating_add(data.len()) <= RETAINED_BUDGET {
                *retained = retained.saturating_add(data.len());
                Some(data)
            } else {
                None
            };
            nodes.insert(
                id,
                LazyNode {
                    shallow: overrides.is_shallow(id),
                    data: keep,
                    parents: LazyParents::from_vec(parents),
                    time,
                    tree,
                },
            );
            Ok(())
        };
        let take_or_read_commit = |id: ObjectId,
                                   nodes: &mut IdMap<LazyNode>,
                                   objects: &mut InspectionObjects,
                                   retained: &mut usize|
         -> Result<Vec<u8>, Error> {
            if let Some(node) = nodes.get_mut(&id)
                && let Some(data) = node.data.take()
            {
                *retained = retained.saturating_sub(data.len());
                return Ok(data);
            }
            let (kind, data) = objects.read(id)?;
            if kind != ObjectKind::Commit {
                return Err(Error::UnexpectedKind {
                    expected: ObjectKind::Commit,
                    actual: kind,
                });
            }
            Ok(data)
        };

        let mut sources = IdMap::default();
        let mut ready = BinaryHeap::new();
        let mut queued = IdMap::default();
        let mut promoted_idx = false;
        for (index, &(tip, _)) in tips.iter().enumerate() {
            sources.entry(tip).or_insert(index);
            load(tip, true, &mut nodes, &mut changes.objects, &mut retained)?;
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
            if limited && !promoted_idx && nodes.len() >= 64 {
                promoted_idx = true;
                changes.objects.expect_long_walk();
                #[cfg(unix)]
                changes.objects.prepare_parallel_reads(4096);
            }
            if filter.too_old(time) {
                if let Some(node) = nodes.get_mut(&id)
                    && let Some(dropped) = node.data.take()
                {
                    retained = retained.saturating_sub(dropped.len());
                }
                continue;
            }
            let source = sources[&id];
            let (all_parents, tree, shallow) = {
                let node = &nodes[&id];
                (node.parents.clone(), node.tree, node.shallow)
            };
            let follow_len = if walk.first_parent {
                all_parents.len().min(1)
            } else {
                all_parents.len()
            };
            let follow_candidates = &all_parents.as_slice()[..follow_len];
            let (show, follow) = if limited {
                if follow_candidates.is_empty() {
                    let changed = !changes.treesame_opt(None, tree, specs)?;
                    (changed, LazyParents::Zero)
                } else {
                    let mut pruned = None;
                    for &parent in follow_candidates {
                        load(
                            parent,
                            true,
                            &mut nodes,
                            &mut changes.objects,
                            &mut retained,
                        )?;
                        let parent_tree = nodes[&parent].tree;
                        if changes.treesame(parent_tree, tree, specs)? {
                            pruned = Some(parent);
                            break;
                        }
                    }
                    match pruned {
                        Some(parent) => (false, LazyParents::One(parent)),
                        None => (true, LazyParents::from_slice(follow_candidates)),
                    }
                }
            } else {
                (true, LazyParents::from_slice(follow_candidates))
            };
            if !show
                && let Some(node) = nodes.get_mut(&id)
                && let Some(dropped) = node.data.take()
            {
                retained = retained.saturating_sub(dropped.len());
            }
            let merge = all_parents.len() > 1;
            let mut commit_data = None;
            let mut selected = show
                && walk.selects_parent_count(all_parents.len())
                && filter.within_date_filter(time);
            if selected && options.filters.requires_commit() {
                let data =
                    take_or_read_commit(id, &mut nodes, &mut changes.objects, &mut retained)?;
                selected = filter.matches_with_mailmap(&Commit::parse(&data, hash)?, mailmap)?;
                commit_data = Some(data);
            }
            if selected && past_skip(&mut skip) {
                let first_parent_tree = if (!merge || walk.first_parent)
                    && (options.diff != HistoryDiff::None || pickaxe.is_some())
                {
                    if let Some(&p) = all_parents.as_slice().first() {
                        load(p, false, &mut nodes, &mut changes.objects, &mut retained)?;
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
                        tree,
                        specs,
                        options.show_trees || options.find_object.is_some(),
                    )?
                } else {
                    Changes::new()
                };
                let detected = if (!classified || pickaxe.is_some())
                    && options
                        .similarity
                        .history_renames
                        .unwrap_or(options.paths.is_empty())
                    && (pickaxe.is_some()
                        || matches!(
                            options.diff,
                            HistoryDiff::NameOnly
                                | HistoryDiff::NameStatus
                                | HistoryDiff::Patch
                                | HistoryDiff::Stat
                                | HistoryDiff::StatPatch
                                | HistoryDiff::Dirstat { .. }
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
                let matched = match pickaxe.as_mut() {
                    Some(pickaxe) => {
                        let mut parent_trees = Vec::with_capacity(all_parents.len());
                        for &p in all_parents.as_slice() {
                            load(p, false, &mut nodes, &mut changes.objects, &mut retained)?;
                            parent_trees.push(Ok(nodes[&p].tree));
                        }
                        pickaxe.select(
                            changes,
                            &mut pair,
                            parent_trees.into_iter(),
                            tree,
                            specs,
                            options,
                        )?
                    }
                    None => true,
                };
                if matched {
                    let data = match commit_data {
                        Some(data) => data,
                        None => take_or_read_commit(
                            id,
                            &mut nodes,
                            &mut changes.objects,
                            &mut retained,
                        )?,
                    };
                    emitted_bytes = emitted_bytes.saturating_add(data.len());
                    if emitted_bytes > 512 * 1024 * 1024 {
                        return Err(store_corrupt("History query limit exceeded"));
                    }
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
                        shallow,
                        abbreviation: abbreviations.abbreviate(id)?,
                        source: tips[source].1.clone(),
                        data,
                        display_parents: all_parents.to_vec(),
                        graph_parents: None,
                        skipped_graph_rows: Vec::new(),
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
            for &parent in follow.as_slice() {
                sources.entry(parent).or_insert(source);
                if queued.insert(parent, ()).is_none() {
                    load(
                        parent,
                        true,
                        &mut nodes,
                        &mut changes.objects,
                        &mut retained,
                    )?;
                    let parent_time = nodes[&parent].time;
                    if !filter.too_old(parent_time) {
                        ready.push((parent_time, Reverse(queued.len()), parent));
                    }
                }
            }
            if let Some(node) = nodes.get_mut(&id)
                && let Some(dropped) = node.data.take()
            {
                retained = retained.saturating_sub(dropped.len());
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
        let limits = GraphLimits::default();
        // Without a date bound this is the listing `rev-list` gives, and a
        // symmetric range can come straight from the commit-graph.
        let listed = match since {
            Some(_) => {
                let filters = FilterOptions {
                    since,
                    ..FilterOptions::default()
                };
                self.rev_list_filtered(revisions, &options, limits, &filters)?
            }
            None => self.rev_list(revisions, &options, limits)?,
        };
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
        objects: &mut InspectionObjects,
    ) -> Result<(Vec<LogTip>, Vec<ObjectId>), Error> {
        let mut tips = Vec::new();
        let mut excludes = Vec::new();
        let mut resolve = |name: &[u8]| {
            self.inspection_commit(
                BStr::new(if name.is_empty() {
                    b"HEAD".as_slice()
                } else {
                    name
                }),
                objects,
            )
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
                        (resolve(left)?, left.to_vec()),
                        (resolve(right)?, right.to_vec()),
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
        for (id, name) in self.history_refs(walk)? {
            let (oid, object) = objects.peel_tags(id)?;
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
        self.collect_decorations(style, None, |label, _| label)
    }

    pub(crate) fn log_decorations_for(
        &self,
        style: Decorate,
        only: &HashSet<ObjectId>,
    ) -> Result<HashMap<ObjectId, Vec<Vec<u8>>>, Error> {
        self.collect_decorations(style, Some(only), |label, _| label)
    }

    /// Collect labels once for a command displaying multiple revisions.
    pub fn history_decorations(
        &self,
        style: Decorate,
    ) -> Result<HashMap<ObjectId, Vec<Decoration>>, Error> {
        self.collect_decorations(style, None, |label, kind| Decoration { label, kind })
    }

    fn collect_decorations<T>(
        &self,
        style: Decorate,
        only: Option<&HashSet<ObjectId>>,
        make: impl Fn(Vec<u8>, DecorationKind) -> T,
    ) -> Result<HashMap<ObjectId, Vec<T>>, Error> {
        let mut result = HashMap::<_, Vec<T>>::new();
        if style == Decorate::No {
            return Ok(result);
        }
        if only.is_some_and(HashSet::is_empty) {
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
        if let Some(head) = head
            && only.is_none_or(|set| set.contains(&head.into()))
        {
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
        crate::store::count_work(|c| c.decoration_refs += refs.len());
        for reference in refs.into_iter().rev() {
            if branch.as_deref() == Some(reference.name.as_slice()) {
                continue;
            }
            if let Some(targets) = only {
                if let Some(peeled) = reference.peeled {
                    if !targets.contains(&peeled.into()) {
                        continue;
                    }
                } else if !reference.name.starts_with(b"refs/tags/")
                    && !targets.contains(&reference.oid.into())
                {
                    continue;
                }
            }
            let (id, object) = reader.peel(reference.oid, None)?;
            if object.kind == ObjectKind::Commit.kernel() {
                if only.is_some_and(|targets| !targets.contains(&id.into())) {
                    continue;
                }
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
    mut options: crate::SimilarityOptions,
) -> Result<(CommitDiff, Vec<FileChange>), Error> {
    options.configure_limit(repo)?;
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
        options.history_threshold(),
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
            HistoryDiff::Patch
            | HistoryDiff::Stat
            | HistoryDiff::StatPatch
            | HistoryDiff::Dirstat { .. } => {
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
                let style =
                    result
                        .diff
                        .history_pair(style, &change.path, before.as_ref(), after.as_ref());
                if style == HistoryDiff::None {
                    continue;
                }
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
                HistoryDiff::Patch
                    | HistoryDiff::Stat
                    | HistoryDiff::StatPatch
                    | HistoryDiff::Dirstat { .. }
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
            HistoryDiff::Patch
            | HistoryDiff::Stat
            | HistoryDiff::StatPatch
            | HistoryDiff::Dirstat { .. } => {
                let (old, new) =
                    crate::diff::diff_blob_pair(objects, row.before.as_ref(), row.after.as_ref())?;
                let style = diff.history_pair(style, &path, old.as_ref(), new.as_ref());
                if style == HistoryDiff::None {
                    continue;
                }
                if matches!(style, HistoryDiff::Stat | HistoryDiff::StatPatch) {
                    if let Some(pair) = rename {
                        // Use the same line tokenizer and bounded Myers counts
                        // as diff --stat, including for edits with bare CRs.
                        let mut report = crate::DiffReport::default();
                        crate::diff::render_classified(
                            &mut report,
                            &crate::DiffChange {
                                path: path.clone(),
                                code: if row.copied { b'C' } else { b'R' },
                                rename: Some(pair.clone()),
                                dissimilarity: None,
                            },
                            old.as_ref(),
                            new.as_ref(),
                            HistoryDiff::Stat,
                            ContentDiff::default(),
                        )?;
                        diff.stats.extend(report.diff.stats);
                    } else {
                        diff.stats
                            .push(file_stat(path.clone(), old.as_ref(), new.as_ref()));
                    }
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

/// The nearest shown commit behind each parent of `id`. `cut` holds the
/// parents of commits at the edge of the range. A parent outside the range
/// ends the search and is kept.
fn rewritten_parents(
    id: ObjectId,
    visible: &IdMap<(Vec<ObjectId>, bool, usize)>,
    cut: &IdMap<Vec<ObjectId>>,
    simplified: &mut IdMap<Option<ObjectId>>,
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

    /// Merges repeat the search for a path's origin against nearly the same
    /// tree. Only files that the last search did not see are read.
    #[test]
    fn repeated_origin_searches_read_only_new_files() -> Result<(), Error> {
        let root = tempfile::tempdir()?;
        let repo = crate::write::init(root.path(), &crate::write::InitOptions::default())?;
        let text = |name: usize, same: usize| -> String {
            let own = (same..100).map(|line| format!("own {name:03} line {line:03}\n"));
            (0..same)
                .map(|line| format!("shared text line {line:03}\n"))
                .chain(own)
                .collect()
        };
        for count in [50, 100, 200] {
            let tree = |changed: usize, added: bool| -> Result<ObjectId, Error> {
                let mut rows = String::new();
                for file in 0..count {
                    // The last file is the closest one.
                    let same = if file + 1 == count { 80 } else { 20 };
                    let name = if file == 0 { changed } else { file };
                    let blob = repo.write_blob(text(name, same).as_bytes())?;
                    rows += &format!("100644 blob {blob}\tfile{file:03}\n");
                }
                if added {
                    let blob = repo.write_blob(text(999, 100).as_bytes())?;
                    rows += &format!("100644 blob {blob}\tnew\n");
                }
                repo.mktree(rows.as_bytes(), false, false)
            };
            let after = tree(0, true)?;
            let mut changes = TreeChanges::new(&repo)?;
            let added = changes
                .between(None, after, &[b"new".to_vec()])?
                .remove(&b"new"[..])
                .and_then(|row| row.after)
                .ok_or(Error::UnsupportedCapability("missing file"))?;
            for search in 0..10 {
                let before = tree(if search == 0 { 0 } else { 500 + search }, false)?;
                let origin = changes.follow_origin(before, after, &added, 50)?;
                let (rename, _, copied) =
                    origin.ok_or(Error::UnsupportedCapability("missing origin"))?;
                assert_eq!(rename.from, format!("file{:03}", count - 1).into_bytes());
                assert!(copied);
                let scored = changes
                    .origins
                    .destination
                    .as_ref()
                    .map(|(_, d)| d.sources());
                assert_eq!(scored, Some(count + search));
            }
        }
        Ok(())
    }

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
            assert_eq!(pickaxe.scanned, 24);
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
