//! Byte-oriented worktree, index and object database search.

use std::{
    cell::RefCell,
    collections::BTreeSet,
    fs::File,
    io::Read,
    path::Path,
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
};

use bstr::ByteSlice;

use crate::{
    Error, ObjectKind, Repository,
    fsx::{Anchor, Kind, Root},
    inspection::InspectionObjects,
    status::{UntrackedMode, untracked_paths, walk_worktree},
    store::ignore::IgnoreCache,
};

pub(crate) mod extended;

const FILE_LIMIT: usize = 512 * 1024 * 1024;
const SINGLE_READ_CAP: usize = 16 * 1024 * 1024;
const SCRATCH_RETAIN_CAP: usize = 4 * 1024 * 1024;
const READ_CHUNK: usize = 64 * 1024;
const DIR_CACHE_LIMIT: usize = 12;
const PARALLEL_FILE_MIN: usize = 64;
const WORKER_RETAIN_BYTES: usize = 8 * 1024 * 1024;

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Source {
    Worktree,
    Index,
    Untracked,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Binary {
    Report,
    Text,
    Skip,
}

pub struct Query<'a> {
    pub binary: Binary,
    pub threads: usize,
    pub recurse_submodules: bool,
    pub patterns: &'a [Vec<u8>],
    pub fixed: bool,
    pub extended: bool,
    pub ignore_case: bool,
    pub invert: bool,
    pub word: bool,
    pub without_match: bool,
    pub summary: bool,
    pub before: usize,
    pub after: usize,
    pub paths: &'a [Vec<u8>],
    pub revisions: &'a [Vec<u8>],
}

pub struct Matches {
    pub revision: Vec<u8>,
    pub path: Vec<u8>,
    pub binary: bool,
    pub count: usize,
    pub lines: Vec<Line>,
}

impl Matches {
    fn estimated_bytes(&self) -> usize {
        size_of::<Self>()
            .saturating_add(self.revision.capacity())
            .saturating_add(self.path.capacity())
            .saturating_add(
                self.lines
                    .iter()
                    .map(|line| size_of::<Line>().saturating_add(line.bytes.capacity()))
                    .sum::<usize>(),
            )
    }
}

pub struct Line {
    pub number: usize,
    pub selected: bool,
    pub bytes: Vec<u8>,
}

/// Deterministic worktree I/O and scan counters recorded during `grep`.
#[doc(hidden)]
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct WorktreeStats {
    /// Directory opens issued on `DirCache` prefix transitions.
    pub dir_opens: usize,
    /// Parent-directory resolutions performed through `DirCache`.
    pub dir_lookups: usize,
    /// Regular-file `open_read` attempts issued through anchored parents.
    pub file_opens: usize,
    /// Pre-open `lstat` calls on regular tracked files (zero on the hot path).
    pub pre_open_lstats: usize,
    /// Cold-path fallback `lstat` calls issued only after a non-`NotFound` open error.
    pub cold_lstats: usize,
    /// Total `File::read` calls issued across worktree files.
    pub read_calls: usize,
    /// Scratch buffer capacity growths across workers.
    pub buffer_allocs: usize,
    /// Files rejected by the whole-buffer literal pre-filter without line splitting.
    pub prefilter_skips: usize,
}

#[derive(Default)]
struct AtomicStats {
    dir_opens: AtomicUsize,
    dir_lookups: AtomicUsize,
    file_opens: AtomicUsize,
    pre_open_lstats: AtomicUsize,
    cold_lstats: AtomicUsize,
    read_calls: AtomicUsize,
    buffer_allocs: AtomicUsize,
    prefilter_skips: AtomicUsize,
}

impl AtomicStats {
    fn snapshot(&self) -> WorktreeStats {
        WorktreeStats {
            dir_opens: self.dir_opens.load(Ordering::Relaxed),
            dir_lookups: self.dir_lookups.load(Ordering::Relaxed),
            file_opens: self.file_opens.load(Ordering::Relaxed),
            pre_open_lstats: self.pre_open_lstats.load(Ordering::Relaxed),
            cold_lstats: self.cold_lstats.load(Ordering::Relaxed),
            read_calls: self.read_calls.load(Ordering::Relaxed),
            buffer_allocs: self.buffer_allocs.load(Ordering::Relaxed),
            prefilter_skips: self.prefilter_skips.load(Ordering::Relaxed),
        }
    }
}

thread_local! {
    static ACTIVE_STATS: RefCell<Option<Arc<AtomicStats>>> = const { RefCell::new(None) };
}

/// Execute `f` while recording deterministic worktree grep I/O counters on this
/// thread and any scoped grep worker threads it spawns.
#[doc(hidden)]
pub fn with_worktree_stats<R>(f: impl FnOnce() -> R) -> (R, WorktreeStats) {
    struct Guard(Option<Arc<AtomicStats>>);
    impl Drop for Guard {
        fn drop(&mut self) {
            ACTIVE_STATS.with(|slot| *slot.borrow_mut() = self.0.take());
        }
    }
    let stats = Arc::new(AtomicStats::default());
    let previous = ACTIVE_STATS.with(|slot| slot.borrow_mut().replace(Arc::clone(&stats)));
    let _guard = Guard(previous);
    let result = f();
    let snapshot = stats.snapshot();
    (result, snapshot)
}

fn current_stats() -> Option<Arc<AtomicStats>> {
    ACTIVE_STATS.with(|slot| slot.borrow().clone())
}

impl Repository {
    pub fn grep(
        &self,
        query: &Query<'_>,
        source: Source,
        mut visit: impl FnMut(Matches) -> Result<(), Error>,
    ) -> Result<bool, Error> {
        let mut search = Search::new(query, &mut visit, current_stats())?;
        if source == Source::Untracked {
            if query.recurse_submodules {
                return Err(Error::UnsupportedCapability("recursive untracked grep"));
            }
            let root = self.worktree_anchor()?;
            let entries = self.index_entries()?;
            let mut paths: BTreeSet<_> = entries
                .iter()
                .filter(|entry| regular(entry.mode))
                .map(|entry| entry.path.clone())
                .collect();
            let mut ignored = IgnoreCache::default();
            let (others, _) = untracked_paths(
                &entries,
                UntrackedMode::All,
                false,
                &walk_worktree(&root)?,
                self.inner.settings().ignore_case,
                |path, directory| {
                    Ok(ignored
                        .matching(&self.inner, path, directory)?
                        .is_some_and(|rule| rule.ignored))
                },
            )?;
            paths.extend(others);
            search.worktree(&root, paths)?;
        } else if query.revisions.is_empty() {
            search.repository(self, source, &[], None, &[], 0)?;
        } else {
            for rev in query.revisions {
                let id = self.resolve(rev.as_bstr())?;
                search.repository(self, source, rev, Some(id), &[], 0)?;
            }
        }
        Ok(search.found)
    }
}

/// Search ordinary files beneath a held directory without consulting a Git index.
pub fn no_index(
    directory: &Path,
    query: &Query<'_>,
    mut visit: impl FnMut(Matches) -> Result<(), Error>,
) -> Result<bool, Error> {
    let mut search = Search::new(query, &mut visit, current_stats())?;
    let root = Anchor::open(directory, Root::Worktree)?;
    let paths: BTreeSet<_> = walk_worktree(&root)?
        .into_iter()
        .filter(|entry| matches!(entry.kind, Kind::File { .. }))
        .map(|entry| entry.path)
        .collect();
    search.worktree(&root, paths)?;
    Ok(search.found)
}

fn regular(mode: u32) -> bool {
    matches!(mode, 0o100644 | 0o100755)
}

fn blob(objects: &mut InspectionObjects, id: crate::ObjectId) -> Result<Vec<u8>, Error> {
    let (kind, bytes) = objects.read(id)?;
    if kind != ObjectKind::Blob {
        return Err(Error::UnexpectedKind {
            expected: ObjectKind::Blob,
            actual: kind,
        });
    }
    Ok(bytes)
}

fn worker_count(query: &Query<'_>) -> usize {
    if query.threads == 1 {
        return 1;
    }
    let threads = if query.threads == 0 {
        std::thread::available_parallelism().map_or(1, usize::from)
    } else {
        query.threads
    };
    threads.min(4)
}

fn split_parent_leaf(path: &[u8]) -> (Option<&[u8]>, &[u8]) {
    match path.iter().rposition(|&b| b == b'/') {
        Some(end) => (Some(&path[..end]), &path[end + 1..]),
        None => (None, path),
    }
}

fn parent_dir(path: &[u8]) -> &[u8] {
    split_parent_leaf(path).0.unwrap_or(b"")
}

/// Anchored directory cache wrapper: uses `crate::fsx::DirCache` directly on
/// Unix and an equivalent revalidating prefix cache on other platforms.
struct WorktreeDirCache<'a> {
    #[cfg(unix)]
    inner: crate::fsx::DirCache<'a>,
    #[cfg(not(unix))]
    inner: PortableDirCache<'a>,
    tracked_prefix: Vec<Vec<u8>>,
}

impl<'a> WorktreeDirCache<'a> {
    fn new(root: &'a Anchor) -> Self {
        Self {
            #[cfg(unix)]
            inner: crate::fsx::DirCache::new(root),
            #[cfg(not(unix))]
            inner: PortableDirCache::new(root),
            tracked_prefix: Vec::new(),
        }
    }

    fn get(&mut self, directory: &[u8], stats: Option<&AtomicStats>) -> Result<Anchor, Error> {
        if let Some(stats) = stats {
            stats.dir_lookups.fetch_add(1, Ordering::Relaxed);
        }
        let anchor = self.inner.get(directory)?;
        if let Some(stats) = stats {
            let opens = record_dir_transition(&mut self.tracked_prefix, directory);
            if opens != 0 {
                stats.dir_opens.fetch_add(opens, Ordering::Relaxed);
            }
        }
        Ok(anchor)
    }
}

fn record_dir_transition(held: &mut Vec<Vec<u8>>, directory: &[u8]) -> usize {
    let mut opens = 0;
    let mut used = 0;
    for (depth, name) in directory.split(|&b| b == b'/').enumerate() {
        if depth == DIR_CACHE_LIMIT {
            return opens + 1;
        }
        let hit = held
            .get(depth)
            .is_some_and(|cached| cached.as_slice() == name);
        if !hit {
            held.truncate(depth);
            held.push(name.to_vec());
            opens += 1;
        }
        used = depth + 1;
    }
    held.truncate(used);
    opens
}

#[cfg(not(unix))]
struct PortableDirCache<'a> {
    root: &'a Anchor,
    held: Vec<(Vec<u8>, Anchor, crate::fsx::FileId)>,
}

#[cfg(not(unix))]
impl<'a> PortableDirCache<'a> {
    fn new(root: &'a Anchor) -> Self {
        Self {
            root,
            held: Vec::new(),
        }
    }

    fn get(&mut self, directory: &[u8]) -> Result<Anchor, Error> {
        let mut start = 0;
        let mut used = 0;
        for (depth, name) in directory.split(|&b| b == b'/').enumerate() {
            let parent = self.held[..depth]
                .last()
                .map_or(self.root, |entry| &entry.1);
            if depth == DIR_CACHE_LIMIT {
                return parent.sub(&directory[start..]);
            }
            let end = start + name.len();
            let hit = if let Some((path, _, id)) = self.held.get(depth) {
                path == name
                    && matches!(parent.lstat(name)?, Some(meta) if meta.kind == Kind::Dir && meta.id == *id)
            } else {
                false
            };
            if !hit {
                let next = parent.sub(name)?;
                let id = next.id()?;
                self.held.truncate(depth);
                self.held.push((name.to_vec(), next, id));
            }
            used = depth + 1;
            start = end + 1;
        }
        self.held.truncate(used);
        Ok(self.held.last().map_or(self.root, |entry| &entry.1).clone())
    }
}

/// Scratch buffers reused across files within a single thread.
#[derive(Default)]
struct FileScratch {
    data: Vec<u8>,
    folded: Vec<u8>,
    states: Vec<bool>,
}

impl FileScratch {
    fn trim_large_buffer(&mut self) {
        if self.data.capacity() > SCRATCH_RETAIN_CAP {
            self.data = Vec::new();
        }
    }
}

/// Open a regular worktree file through its cached parent anchor without a
/// pre-open `lstat`, and read its contents into `scratch` using `meta.len + 1`
/// so normal regular files complete in one `read()` syscall.
///
/// Returns `Ok(None)` when the entry is absent or is not a regular file
/// (symlink, directory, FIFO, socket, device).
fn open_and_read_worktree_file(
    root: &Anchor,
    dirs: &mut WorktreeDirCache<'_>,
    rel: &[u8],
    scratch: &mut Vec<u8>,
    stats: Option<&AtomicStats>,
) -> Result<Option<usize>, Error> {
    let (parent_rel, leaf) = split_parent_leaf(rel);
    let held_parent;
    let parent = match parent_rel {
        Some(dir) => match dirs.get(dir, stats) {
            Ok(anchor) => {
                held_parent = anchor;
                &held_parent
            }
            Err(Error::Io(error)) if error.kind() == std::io::ErrorKind::NotFound => {
                return Ok(None);
            }
            Err(error) => return Err(error),
        },
        None => root,
    };
    if let Some(stats) = stats {
        stats.file_opens.fetch_add(1, Ordering::Relaxed);
    }
    let (mut file, meta) = match parent.open_read(leaf) {
        Ok(opened) => opened,
        Err(Error::UnsupportedCapability("not a regular file")) => return Ok(None),
        Err(Error::Io(error)) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => {
            // Cold path: distinguish symlinks (ELOOP), directories, FIFOs or
            // concurrently removed entries from real read errors on regular files.
            if let Some(stats) = stats {
                stats.cold_lstats.fetch_add(1, Ordering::Relaxed);
            }
            match parent.lstat(leaf) {
                Ok(Some(meta)) if matches!(meta.kind, Kind::File { .. }) => return Err(error),
                Ok(_) => return Ok(None),
                Err(Error::Io(stat_err)) if stat_err.kind() == std::io::ErrorKind::NotFound => {
                    return Ok(None);
                }
                Err(stat_err) => return Err(stat_err),
            }
        }
    };
    let len = read_regular_file(&mut file, meta.len, scratch, stats)?;
    Ok(Some(len))
}

fn ensure_scratch_len(scratch: &mut Vec<u8>, min_len: usize, stats: Option<&AtomicStats>) {
    if scratch.len() < min_len {
        let prev_cap = scratch.capacity();
        scratch.resize(min_len, 0);
        if let Some(stats) = stats
            && scratch.capacity() != prev_cap
        {
            stats.buffer_allocs.fetch_add(1, Ordering::Relaxed);
        }
    }
}

fn read_once(file: &mut File, dst: &mut [u8], stats: Option<&AtomicStats>) -> Result<usize, Error> {
    loop {
        if let Some(stats) = stats {
            stats.read_calls.fetch_add(1, Ordering::Relaxed);
        }
        match file.read(dst) {
            Ok(n) => return Ok(n),
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(error) => return Err(error.into()),
        }
    }
}

fn read_regular_file(
    file: &mut File,
    expected_len: u64,
    scratch: &mut Vec<u8>,
    stats: Option<&AtomicStats>,
) -> Result<usize, Error> {
    if expected_len > FILE_LIMIT as u64 {
        return Err(Error::UnsupportedCapability(
            "grep input exceeds file size limit",
        ));
    }
    let expected = expected_len as usize;
    if expected == 0 {
        ensure_scratch_len(scratch, 4096, stats);
        let n = read_once(file, &mut scratch[..4096], stats)?;
        if n == 0 {
            return Ok(0);
        }
        return read_rest_to_limit(file, scratch, n, stats);
    }
    if expected <= SINGLE_READ_CAP {
        let target = expected + 1;
        ensure_scratch_len(scratch, target, stats);
        let n = read_once(file, &mut scratch[..target], stats)?;
        if n == expected || n == 0 {
            return Ok(n);
        }
        return read_rest_to_limit(file, scratch, n, stats);
    }
    let initial_cap = expected.saturating_add(1).min(FILE_LIMIT + 1);
    if scratch.capacity() < initial_cap {
        let prev_cap = scratch.capacity();
        scratch.reserve(initial_cap - scratch.len());
        if let Some(stats) = stats
            && scratch.capacity() != prev_cap
        {
            stats.buffer_allocs.fetch_add(1, Ordering::Relaxed);
        }
    }
    read_rest_to_limit(file, scratch, 0, stats)
}

fn read_rest_to_limit(
    file: &mut File,
    scratch: &mut Vec<u8>,
    mut filled: usize,
    stats: Option<&AtomicStats>,
) -> Result<usize, Error> {
    loop {
        if filled > FILE_LIMIT {
            return Err(Error::UnsupportedCapability(
                "grep input exceeds file size limit",
            ));
        }
        let max_more = (FILE_LIMIT + 1) - filled;
        let step = READ_CHUNK.min(max_more);
        ensure_scratch_len(scratch, filled + step, stats);
        let n = read_once(file, &mut scratch[filled..filled + step], stats)?;
        if n == 0 {
            return Ok(filled);
        }
        filled += n;
    }
}

/// Partition sorted paths into `workers` contiguous chunks, snapping boundaries
/// to parent-directory transitions when nearby so workers rarely open the same
/// directory twice.
fn partition_by_dir<'a>(paths: &'a [&'a [u8]], workers: usize) -> Vec<&'a [&'a [u8]]> {
    let workers = workers.min(paths.len() / 32).max(1);
    if workers == 1 {
        return vec![paths];
    }
    let mut chunks = Vec::with_capacity(workers);
    let mut start = 0;
    for chunk_idx in 0..workers {
        let remaining_chunks = workers - chunk_idx;
        if remaining_chunks == 1 {
            if start < paths.len() {
                chunks.push(&paths[start..]);
            }
            break;
        }
        let remaining_items = paths.len() - start;
        let target = start + remaining_items.div_ceil(remaining_chunks);
        let window = (remaining_items / remaining_chunks) / 4;
        let low = target.saturating_sub(window).max(start + 1);
        let high = target.saturating_add(window).min(paths.len() - 1);
        let mut split = target;
        let mut best_dist = usize::MAX;
        for candidate in low..=high {
            if parent_dir(paths[candidate]) != parent_dir(paths[candidate - 1]) {
                let dist = candidate.abs_diff(target);
                if dist < best_dist {
                    best_dist = dist;
                    split = candidate;
                    if dist == 0 {
                        break;
                    }
                }
            }
        }
        if split > start {
            chunks.push(&paths[start..split]);
            start = split;
        }
    }
    chunks
}

struct WorkerOutcome {
    matched: Vec<Matches>,
    work_used: usize,
    stopped_at: usize,
    error: Option<Error>,
}

struct Search<'a, 'visit, F> {
    query: &'a Query<'a>,
    visit: &'visit mut F,
    patterns: Vec<Pattern>,
    found: bool,
    budget: usize,
    specs: crate::pathspec::Pathspecs<'static>,
    wildcard_weight: usize,
    stats: Option<Arc<AtomicStats>>,
}

impl<'a, 'visit, F: FnMut(Matches) -> Result<(), Error>> Search<'a, 'visit, F> {
    fn new(
        query: &'a Query<'a>,
        visit: &'visit mut F,
        stats: Option<Arc<AtomicStats>>,
    ) -> Result<Self, Error> {
        let specs = crate::pathspec::Pathspecs::new(query.paths)?;
        let wildcard_weight = specs
            .items()
            .iter()
            .filter(|item| item.has_wildcards())
            .map(|item| item.pattern.len())
            .sum();
        let patterns = query
            .patterns
            .iter()
            .map(|raw| {
                if query.extended && !query.fixed {
                    Ok(Pattern::Extended(extended::Regex::compile(
                        raw,
                        query.ignore_case,
                    )?))
                } else {
                    let pattern = Pattern::compile(raw, query.fixed, query.ignore_case)?;
                    match pattern {
                        Pattern::Basic { start, end, atoms } if query.word => Ok(
                            Pattern::Extended(extended::Regex::from_basic(start, end, atoms)?),
                        ),
                        pattern => Ok(pattern),
                    }
                }
            })
            .collect::<Result<Vec<_>, Error>>()?;
        Ok(Self {
            query,
            visit,
            patterns,
            found: false,
            budget: FILE_LIMIT,
            specs,
            wildcard_weight,
            stats,
        })
    }

    fn includes(&mut self, path: &[u8]) -> Result<bool, Error> {
        if self.query.paths.is_empty() {
            return Ok(true);
        }
        charge(
            &mut self.budget,
            self.wildcard_weight.saturating_mul(path.len() + 1),
        )?;
        self.specs.matches(path).map(|found| found.is_some())
    }

    // Keep a single matcher, pathspec set and work budget across repositories.
    // Tree searches follow the recorded pin, cached searches the child's index.
    fn repository(
        &mut self,
        repo: &Repository,
        source: Source,
        revision: &[u8],
        tree: Option<crate::ObjectId>,
        prefix: &[u8],
        depth: usize,
    ) -> Result<(), Error> {
        use crate::submodule::{GITLINK, GitModulesSource, open_child};
        if depth > 64 {
            return Err(crate::store::Error::Limit("nested submodules").into());
        }
        let worktree = tree.is_none() && source == Source::Worktree;
        if worktree {
            let git = repo.git_dir_anchor()?;
            let index = repo.read_index_view(&git)?;
            let root = repo.worktree_anchor()?;
            let mut common: Option<Anchor> = None;
            let mut modules = None;
            let mut batch: Vec<&[u8]> = Vec::new();
            let mut prev_path: Option<&[u8]> = None;
            let mut prefixed = Vec::new();
            for entry in index.iter() {
                if prev_path == Some(entry.path) {
                    continue;
                }
                prev_path = Some(entry.path);
                let full_path: &[u8] = if prefix.is_empty() {
                    entry.path
                } else {
                    prefixed.clear();
                    prefixed.extend_from_slice(prefix);
                    prefixed.extend_from_slice(entry.path);
                    &prefixed
                };
                if entry.mode == GITLINK
                    && entry.stage == 0
                    && self.query.recurse_submodules
                    && self.specs.may_select_within(full_path)
                {
                    if !batch.is_empty() {
                        self.search_worktree_paths(&root, prefix, &batch)?;
                        batch.clear();
                    }
                    let modules = match &modules {
                        Some(modules) => modules,
                        None => {
                            let data = repo.gitmodules_bytes(GitModulesSource::Worktree)?;
                            modules
                                .insert(crate::submodule::module_paths(data.unwrap_or_default())?)
                        }
                    };
                    let Some(name) = modules.get(entry.path) else {
                        continue;
                    };
                    if !repo.submodule_active(name, entry.path)? {
                        continue;
                    }
                    let common_anchor = match &common {
                        Some(anchor) => anchor,
                        None => common.insert(repo.common_anchor()?),
                    };
                    if let Some(child) = open_child(&root, common_anchor, entry.path)? {
                        let child_prefix = [full_path, b"/"].concat();
                        self.repository(&child, source, revision, None, &child_prefix, depth + 1)?;
                    }
                } else if regular(entry.mode) && self.includes(full_path)? {
                    batch.push(entry.path);
                }
            }
            if !batch.is_empty() {
                self.search_worktree_paths(&root, prefix, &batch)?;
            }
            return Ok(());
        }

        let common = repo.common_anchor()?;
        let mut objects = InspectionObjects::new(repo, &common)?;
        let mut modules = None;
        let mut scratch = FileScratch::default();
        if let Some(id) = tree {
            let entries = repo.tree_entries_at(&common, id)?;
            for group in entries.chunk_by(|a, b| a.path == b.path) {
                let entry = &group[0];
                let path = [prefix, &entry.path].concat();
                if entry.mode == GITLINK
                    && entry.stage == 0
                    && self.query.recurse_submodules
                    && self.specs.may_select_within(&path)
                {
                    // A tree walk visits gitlinks as leaves. A pathspec rooted
                    // strictly inside the link cannot select it; wildcards that
                    // span the boundary still match the prefixed child paths.
                    let mut includes = self
                        .specs
                        .items()
                        .iter()
                        .filter(|item| !item.magic.exclude)
                        .peekable();
                    if includes.peek().is_some()
                        && includes.all(|item| {
                            item.pattern
                                .strip_prefix(path.as_slice())
                                .is_some_and(|rest| rest.starts_with(b"/") && rest.len() > 1)
                        })
                    {
                        continue;
                    }
                    let modules = match &modules {
                        Some(modules) => modules,
                        None => {
                            let hex = id.to_string();
                            let data = repo
                                .gitmodules_bytes(GitModulesSource::Revision(
                                    hex.as_bytes().as_bstr(),
                                ))?
                                .unwrap_or_default();
                            modules.insert(crate::submodule::module_paths(data)?)
                        }
                    };
                    let Some(name) = modules.get(&entry.path) else {
                        continue;
                    };
                    if !repo.submodule_active(name, &entry.path)? {
                        continue;
                    }
                    if let Some(child) = open_child(&repo.worktree_anchor()?, &common, &entry.path)?
                    {
                        self.repository(
                            &child,
                            source,
                            revision,
                            Some(entry.id),
                            &[path.as_slice(), b"/"].concat(),
                            depth + 1,
                        )?;
                    }
                } else if regular(entry.mode) && entry.stage == 0 && self.includes(&path)? {
                    let bytes = blob(&mut objects, entry.id)?;
                    self.file_with_scratch(revision, &path, &bytes, &mut scratch)?;
                }
            }
            return Ok(());
        }

        // Index (`--cached`) search using zero-copy IndexView.
        let git = repo.git_dir_anchor()?;
        let index = repo.read_index_view(&git)?;
        let mut prev_path: Option<&[u8]> = None;
        let mut prefixed = Vec::new();
        for entry in index.iter() {
            if prev_path == Some(entry.path) {
                continue;
            }
            prev_path = Some(entry.path);
            let full_path: &[u8] = if prefix.is_empty() {
                entry.path
            } else {
                prefixed.clear();
                prefixed.extend_from_slice(prefix);
                prefixed.extend_from_slice(entry.path);
                &prefixed
            };
            if entry.mode == GITLINK
                && entry.stage == 0
                && self.query.recurse_submodules
                && self.specs.may_select_within(full_path)
            {
                let modules = match &modules {
                    Some(modules) => modules,
                    None => {
                        let data = repo
                            .gitmodules_bytes(GitModulesSource::Worktree)?
                            .unwrap_or_default();
                        modules.insert(crate::submodule::module_paths(data)?)
                    }
                };
                let Some(name) = modules.get(entry.path) else {
                    continue;
                };
                if !repo.submodule_active(name, entry.path)? {
                    continue;
                }
                if let Some(child) = open_child(&repo.worktree_anchor()?, &common, entry.path)? {
                    let child_prefix = [full_path, b"/"].concat();
                    self.repository(&child, source, revision, None, &child_prefix, depth + 1)?;
                }
            } else if regular(entry.mode) && entry.stage == 0 && self.includes(full_path)? {
                let bytes = blob(&mut objects, entry.id)?;
                self.file_with_scratch(revision, full_path, &bytes, &mut scratch)?;
            }
        }
        Ok(())
    }

    fn worktree(&mut self, root: &Anchor, paths: BTreeSet<Vec<u8>>) -> Result<(), Error> {
        let mut selected: Vec<&[u8]> = Vec::new();
        for path in &paths {
            if self.includes(path)? {
                selected.push(path.as_slice());
            }
        }
        self.search_worktree_paths(root, &[], &selected)
    }

    fn search_worktree_paths(
        &mut self,
        root: &Anchor,
        prefix: &[u8],
        paths: &[&[u8]],
    ) -> Result<(), Error> {
        if paths.is_empty() {
            return Ok(());
        }
        crate::store::count_work(|work| work.grep_paths += paths.len());
        let workers = worker_count(self.query);
        if paths.len() < PARALLEL_FILE_MIN || workers <= 1 {
            return self.search_worktree_serial(root, prefix, paths);
        }
        let chunks = partition_by_dir(paths, workers);
        if chunks.len() <= 1 {
            return self.search_worktree_serial(root, prefix, paths);
        }
        let query = self.query;
        let patterns = &self.patterns;
        let initial_budget = self.budget;
        let stats = self.stats.as_deref();
        // Drain results in path order while later workers are still scanning.
        // The calling thread counts towards the worker cap. Large result sets
        // continue in bounded batches without spawning intra-file workers.
        let mut emit = |mut paths: &[&[u8]], mut outcome: WorkerOutcome| {
            loop {
                charge(&mut self.budget, outcome.work_used)?;
                for matched in outcome.matched {
                    (self.visit)(matched)?;
                    self.found = true;
                }
                if let Some(error) = outcome.error {
                    return Err(error);
                }
                paths = &paths[outcome.stopped_at..];
                if paths.is_empty() {
                    return Ok(());
                }
                outcome =
                    run_worktree_chunk(root, prefix, paths, query, patterns, self.budget, stats);
            }
        };
        std::thread::scope(|scope| {
            let mut handles = Vec::with_capacity(chunks.len() - 1);
            for &chunk in &chunks[1..] {
                handles.push(std::thread::Builder::new().spawn_scoped(scope, move || {
                    run_worktree_chunk(root, prefix, chunk, query, patterns, initial_budget, stats)
                })?);
            }
            let first = run_worktree_chunk(
                root,
                prefix,
                chunks[0],
                query,
                patterns,
                initial_budget,
                stats,
            );
            let mut result = emit(chunks[0], first);
            for (&chunk, handle) in chunks[1..].iter().zip(handles) {
                let joined = handle.join();
                result = result.and_then(|()| {
                    emit(
                        chunk,
                        joined.map_err(|_| Error::UnsupportedCapability("grep worker failed"))?,
                    )
                });
            }
            result
        })
    }

    fn search_worktree_serial(
        &mut self,
        root: &Anchor,
        prefix: &[u8],
        paths: &[&[u8]],
    ) -> Result<(), Error> {
        let mut dirs = WorktreeDirCache::new(root);
        let mut scratch = FileScratch::default();
        for &rel in paths {
            self.visit_worktree_file(root, &mut dirs, prefix, rel, &mut scratch)?;
        }
        Ok(())
    }

    fn visit_worktree_file(
        &mut self,
        root: &Anchor,
        dirs: &mut WorktreeDirCache<'_>,
        prefix: &[u8],
        rel: &[u8],
        scratch: &mut FileScratch,
    ) -> Result<(), Error> {
        let stats = self.stats.as_deref();
        let Some(len) = open_and_read_worktree_file(root, dirs, rel, &mut scratch.data, stats)?
        else {
            return Ok(());
        };
        let result = match_file(
            self.query,
            &self.patterns,
            &[],
            prefix,
            rel,
            &scratch.data[..len],
            &mut scratch.folded,
            &mut scratch.states,
            &mut self.budget,
            true,
            stats,
        )?;
        scratch.trim_large_buffer();
        if let Some(matched) = result {
            (self.visit)(matched)?;
            self.found = true;
        }
        Ok(())
    }

    fn file_with_scratch(
        &mut self,
        revision: &[u8],
        path: &[u8],
        data: &[u8],
        scratch: &mut FileScratch,
    ) -> Result<(), Error> {
        let stats = self.stats.as_deref();
        if let Some(matched) = match_file(
            self.query,
            &self.patterns,
            revision,
            &[],
            path,
            data,
            &mut scratch.folded,
            &mut scratch.states,
            &mut self.budget,
            true,
            stats,
        )? {
            (self.visit)(matched)?;
            self.found = true;
        }
        Ok(())
    }
}

fn run_worktree_chunk(
    root: &Anchor,
    prefix: &[u8],
    chunk: &[&[u8]],
    query: &Query<'_>,
    patterns: &[Pattern],
    initial_budget: usize,
    stats: Option<&AtomicStats>,
) -> WorkerOutcome {
    let mut dirs = WorktreeDirCache::new(root);
    let mut scratch = FileScratch::default();
    let mut remaining = initial_budget;
    let mut matched = Vec::new();
    let mut retained = 0usize;
    for (idx, &rel) in chunk.iter().enumerate() {
        if retained >= WORKER_RETAIN_BYTES {
            return WorkerOutcome {
                matched,
                work_used: initial_budget - remaining,
                stopped_at: idx,
                error: None,
            };
        }
        match open_and_read_worktree_file(root, &mut dirs, rel, &mut scratch.data, stats) {
            Ok(Some(len)) => {
                let res = match_file(
                    query,
                    patterns,
                    &[],
                    prefix,
                    rel,
                    &scratch.data[..len],
                    &mut scratch.folded,
                    &mut scratch.states,
                    &mut remaining,
                    false,
                    stats,
                );
                scratch.trim_large_buffer();
                match res {
                    Ok(Some(entry)) => {
                        retained = retained.saturating_add(entry.estimated_bytes());
                        matched.push(entry);
                    }
                    Ok(None) => {}
                    Err(error) => {
                        return WorkerOutcome {
                            matched,
                            work_used: initial_budget - remaining,
                            stopped_at: idx,
                            error: Some(error),
                        };
                    }
                }
            }
            Ok(None) => {}
            Err(error) => {
                return WorkerOutcome {
                    matched,
                    work_used: initial_budget - remaining,
                    stopped_at: idx,
                    error: Some(error),
                };
            }
        }
    }
    WorkerOutcome {
        matched,
        work_used: initial_budget - remaining,
        stopped_at: chunk.len(),
        error: None,
    }
}

#[allow(clippy::too_many_arguments)]
fn match_file(
    query: &Query<'_>,
    patterns: &[Pattern],
    revision: &[u8],
    prefix: &[u8],
    rel: &[u8],
    data: &[u8],
    folded: &mut Vec<u8>,
    states: &mut Vec<bool>,
    budget: &mut usize,
    allow_intra_file_threads: bool,
    stats: Option<&AtomicStats>,
) -> Result<Option<Matches>, Error> {
    if data.len() > FILE_LIMIT {
        return Err(Error::UnsupportedCapability(
            "grep input exceeds file size limit",
        ));
    }
    let binary =
        query.binary != Binary::Text && data[..data.len().min(8000)].find_byte(0).is_some();
    if binary && query.binary == Binary::Skip {
        return Ok(None);
    }
    let hits = matches_in_file(
        query,
        patterns,
        data,
        binary,
        folded,
        states,
        budget,
        allow_intra_file_threads,
        stats,
    )?;
    let count = hits.count;
    if (count == 0) != query.without_match {
        return Ok(None);
    }
    let mut selected_lines = Vec::new();
    if !hits.indices.is_empty() {
        let mut spans = Vec::<(usize, usize)>::new();
        for &index in &hits.indices {
            let start = index.saturating_sub(query.before);
            let end = index.saturating_add(query.after);
            if let Some(last) = spans
                .last_mut()
                .filter(|last| start <= last.1.saturating_add(1))
            {
                last.1 = end;
            } else {
                charge(budget, size_of::<(usize, usize)>())?;
                spans.push((start, end));
            }
        }
        let mut spans = spans.into_iter().peekable();
        let mut hit_indices = hits.indices.into_iter().peekable();
        for (index, bytes) in lines(data).enumerate() {
            while spans.peek().is_some_and(|&(_, end)| end < index) {
                spans.next();
            }
            let Some(&(start, _)) = spans.peek() else {
                break;
            };
            if start <= index {
                charge(budget, size_of::<Line>().saturating_add(bytes.len()))?;
                selected_lines.push(Line {
                    number: index + 1,
                    selected: hit_indices.next_if_eq(&index).is_some(),
                    bytes: bytes.to_vec(),
                });
            }
        }
    }
    let path = if prefix.is_empty() {
        rel.to_vec()
    } else {
        [prefix, rel].concat()
    };
    Ok(Some(Matches {
        revision: revision.to_vec(),
        path,
        binary,
        count,
        lines: selected_lines,
    }))
}

#[derive(Default)]
struct Hits {
    indices: Vec<usize>,
    count: usize,
    lines: usize,
}

fn count_newlines(mut slice: &[u8]) -> usize {
    let mut count = 0;
    while let Some(pos) = slice.find_byte(b'\n') {
        count += 1;
        slice = &slice[pos + 1..];
    }
    count
}

fn count_lines(data: &[u8]) -> usize {
    if data.is_empty() {
        return 0;
    }
    count_newlines(data) + usize::from(!data.ends_with(b"\n"))
}

/// Whole-buffer SIMD `memmem` fast path for a single case-sensitive non-empty
/// literal pattern without `-v`. Skips non-matching files with zero line
/// splitting and jumps directly to matches when present.
#[allow(clippy::too_many_arguments)]
fn scan_single_fixed(
    query: &Query<'_>,
    needle: &[u8],
    finder: &bstr::Finder<'static>,
    data: &[u8],
    binary: bool,
    need_lines: bool,
    budget: &mut usize,
    stats: Option<&AtomicStats>,
) -> Result<Hits, Error> {
    if data.is_empty() {
        return Ok(Hits::default());
    }
    charge(budget, data.len().saturating_add(needle.len()).max(1))?;
    let Some(first) = finder.find(data) else {
        if let Some(stats) = stats {
            stats.prefilter_skips.fetch_add(1, Ordering::Relaxed);
        }
        return Ok(Hits {
            lines: if need_lines { count_lines(data) } else { 0 },
            ..Hits::default()
        });
    };
    if query.without_match && !query.word {
        return Ok(Hits {
            count: 1,
            lines: if need_lines { count_lines(data) } else { 0 },
            ..Hits::default()
        });
    }
    let need_indices = !(query.summary || binary);
    let mut hits = Hits::default();
    let mut m = first;
    let mut line_start = 0usize;
    let mut line_idx = 0usize;
    loop {
        let ls = data[line_start..m]
            .rfind_byte(b'\n')
            .map_or(line_start, |i| line_start + i + 1);
        let le = data[m..].find_byte(b'\n').map_or(data.len(), |i| m + i);
        if need_indices && ls > line_start {
            line_idx += count_newlines(&data[line_start..ls]);
        }
        line_start = ls;
        let line = &data[ls..le];
        let matched =
            !query.word || (word_start(line, m - ls) && word_end(line, m - ls + needle.len()));
        if matched {
            hits.count += 1;
            if query.without_match {
                break;
            }
            if need_indices {
                charge(budget, size_of::<usize>())?;
                hits.indices.push(line_idx);
            }
            if le == data.len() {
                break;
            }
            let next_pos = le + 1;
            line_start = next_pos;
            line_idx += 1;
            match finder.find(&data[next_pos..]) {
                Some(rel) => m = next_pos + rel,
                None => break,
            }
        } else {
            charge(budget, needle.len())?;
            let next_pos = m + 1;
            match finder.find(&data[next_pos..]) {
                Some(rel) => m = next_pos + rel,
                None => break,
            }
        }
    }
    if need_lines {
        hits.lines = count_lines(data);
    }
    Ok(hits)
}

/// Whole-buffer quick rejection when all patterns are non-empty literals and
/// `!query.invert`. Returns `Ok(Some(hits))` when the buffer is proven to have
/// zero matches (avoiding all line splitting).
fn prefilter_fixed_none(
    query: &Query<'_>,
    patterns: &[Pattern],
    data: &[u8],
    need_lines: bool,
    budget: &mut usize,
    stats: Option<&AtomicStats>,
) -> Result<Option<Hits>, Error> {
    if query.invert || patterns.is_empty() || data.is_empty() {
        return Ok(None);
    }
    let all_nonempty_fixed = patterns.iter().all(|p| {
        matches!(
            p,
            Pattern::Fixed { needle, .. } if !needle.is_empty() && !needle.contains(&b'\n')
        )
    });
    if !all_nonempty_fixed {
        return Ok(None);
    }
    let any_possible = if !query.ignore_case {
        patterns.iter().any(|p| match p {
            Pattern::Fixed { finder, .. } => finder.find(data).is_some(),
            _ => true,
        })
    } else {
        patterns.iter().any(|p| match p {
            Pattern::Fixed { needle, .. } => {
                let first = needle[0];
                if first.is_ascii_lowercase() {
                    data.find_byteset([first, first.to_ascii_uppercase()])
                        .is_some()
                } else {
                    data.find_byte(first).is_some()
                }
            }
            _ => true,
        })
    };
    if any_possible {
        return Ok(None);
    }
    for p in patterns {
        if let Pattern::Fixed { needle, .. } = p {
            charge(budget, data.len().saturating_add(needle.len()).max(1))?;
        }
    }
    if let Some(stats) = stats {
        stats.prefilter_skips.fetch_add(1, Ordering::Relaxed);
    }
    Ok(Some(Hits {
        lines: if need_lines { count_lines(data) } else { 0 },
        ..Hits::default()
    }))
}

#[allow(clippy::too_many_arguments)]
fn scan(
    query: &Query<'_>,
    patterns: &[Pattern],
    data: &[u8],
    binary: bool,
    need_lines: bool,
    folded: &mut Vec<u8>,
    states: &mut Vec<bool>,
    budget: &mut usize,
    stats: Option<&AtomicStats>,
) -> Result<Hits, Error> {
    if !query.invert
        && !query.ignore_case
        && let [Pattern::Fixed { needle, finder }] = patterns
        && !needle.is_empty()
        && !needle.contains(&b'\n')
    {
        return scan_single_fixed(
            query, needle, finder, data, binary, need_lines, budget, stats,
        );
    }
    if let Some(empty) = prefilter_fixed_none(query, patterns, data, need_lines, budget, stats)? {
        return Ok(empty);
    }
    let mut hits = Hits::default();
    for (index, line) in lines(data).enumerate() {
        hits.lines += 1;
        let line = if query.ignore_case {
            folded.clear();
            folded.extend(line.iter().map(u8::to_ascii_lowercase));
            folded.as_slice()
        } else {
            line
        };
        let mut selected = false;
        for pattern in patterns {
            if pattern.matches_word(line, states, budget, query.word)? {
                selected = true;
                break;
            }
        }
        if selected != query.invert {
            hits.count += 1;
            if query.without_match {
                break;
            }
            if !(query.summary || binary) {
                charge(budget, size_of::<usize>())?;
                hits.indices.push(index);
            }
        }
    }
    Ok(hits)
}

// Split only at line boundaries. Join in file order before coalescing
// context so a match near a worker boundary sees both neighboring lines.
#[allow(clippy::too_many_arguments)]
fn matches_in_file(
    query: &Query<'_>,
    patterns: &[Pattern],
    data: &[u8],
    binary: bool,
    folded: &mut Vec<u8>,
    states: &mut Vec<bool>,
    budget: &mut usize,
    allow_intra_file_threads: bool,
    stats: Option<&AtomicStats>,
) -> Result<Hits, Error> {
    const BLOCK: usize = 256 * 1024;
    if !allow_intra_file_threads
        || data.len() < 2 * BLOCK
        || query.threads == 1
        || query.without_match
    {
        return scan(
            query, patterns, data, binary, false, folded, states, budget, stats,
        );
    }
    let workers = worker_count(query).min(data.len() / BLOCK);
    if workers <= 1 {
        return scan(
            query, patterns, data, binary, false, folded, states, budget, stats,
        );
    }
    let width = data.len().div_ceil(workers);
    let initial = *budget;
    std::thread::scope(|scope| {
        let mut pending = Vec::new();
        let mut rest = data;
        while rest.len() > width {
            let Some(offset) = rest[width..].find_byte(b'\n') else {
                break;
            };
            let (part, tail) = rest.split_at(width + offset + 1);
            rest = tail;
            pending.push(std::thread::Builder::new().spawn_scoped(scope, move || {
                let mut remaining = initial;
                let mut worker_folded = Vec::new();
                let mut worker_states = Vec::new();
                let hits = scan(
                    query,
                    patterns,
                    part,
                    binary,
                    true,
                    &mut worker_folded,
                    &mut worker_states,
                    &mut remaining,
                    stats,
                )?;
                Ok::<_, Error>((hits, initial - remaining))
            })?);
        }
        let tail = scan(
            query, patterns, rest, binary, false, folded, states, budget, stats,
        )?;
        let mut result = Hits::default();
        let mut append = |hits: Hits| {
            result
                .indices
                .extend(hits.indices.into_iter().map(|i| i + result.lines));
            result.lines += hits.lines;
            result.count += hits.count;
        };
        for worker in pending {
            let (hits, work) = worker
                .join()
                .map_err(|_| Error::UnsupportedCapability("grep worker failed"))??;
            charge(budget, work)?;
            append(hits);
        }
        append(tail);
        Ok(result)
    })
}

struct Lines<'a>(&'a [u8]);

impl<'a> Iterator for Lines<'a> {
    type Item = &'a [u8];

    #[inline]
    fn next(&mut self) -> Option<Self::Item> {
        if self.0.is_empty() {
            return None;
        }
        match self.0.find_byte(b'\n') {
            Some(end) => {
                let line = &self.0[..end];
                self.0 = &self.0[end + 1..];
                Some(line)
            }
            None => Some(std::mem::take(&mut self.0)),
        }
    }
}

fn lines(data: &[u8]) -> Lines<'_> {
    Lines(data)
}

fn charge(budget: &mut usize, work: usize) -> Result<(), Error> {
    *budget = budget
        .checked_sub(work)
        .ok_or(Error::UnsupportedCapability("grep pattern work limit"))?;
    Ok(())
}

/// Escapes whose meaning depends on the platform regex library: GNU word and
/// space classes (`\w`, `\s`), anchors (`\b`, `\<`, `` \` ``), macOS enhanced
/// classes (`\d`) and back-references. A literal reading would silently select
/// different lines than Git, so callers refuse them.
fn platform_escape(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || matches!(byte, b'<' | b'>' | b'`' | b'\'')
}

fn word(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || byte == b'_'
}

fn word_start(line: &[u8], offset: usize) -> bool {
    offset == 0 || !word(line[offset - 1])
}

fn word_end(line: &[u8], offset: usize) -> bool {
    line.get(offset).is_none_or(|&byte| !word(byte))
}

pub(crate) enum Pattern {
    Fixed {
        needle: Vec<u8>,
        finder: Box<bstr::Finder<'static>>,
    },
    Extended(extended::Regex),
    Basic {
        start: bool,
        end: bool,
        atoms: Vec<(Atom, bool)>,
    },
}

#[derive(Clone)]
pub(crate) enum Atom {
    Any,
    Byte(u8),
    Class(Box<[bool; 256]>),
}

impl Atom {
    fn accepts(&self, byte: u8) -> bool {
        match self {
            Self::Any => true,
            Self::Byte(expected) => *expected == byte,
            Self::Class(members) => members[usize::from(byte)],
        }
    }
}

fn invalid() -> Error {
    Error::UnsupportedCapability("invalid or unsupported basic grep expression")
}

impl Pattern {
    /// A POSIX extended expression, as used by `config --get-regexp`.
    pub(crate) fn extended(raw: &[u8]) -> Result<Self, Error> {
        Ok(Self::Extended(extended::Regex::compile(raw, false)?))
    }

    pub(crate) fn compile(raw: &[u8], fixed: bool, fold: bool) -> Result<Self, Error> {
        let normalize = |b: u8| if fold { b.to_ascii_lowercase() } else { b };
        if fixed || !raw.iter().any(|byte| b".*^$[\\".contains(byte)) {
            let needle: Vec<u8> = raw.iter().copied().map(normalize).collect();
            let finder = Box::new(bstr::Finder::new(&needle).into_owned());
            return Ok(Self::Fixed { needle, finder });
        }
        if raw.len() > 4096 {
            return Err(invalid());
        }
        let start = raw.starts_with(b"^");
        let mut rest = &raw[usize::from(start)..];
        let mut atoms = Vec::new();
        let mut end = false;
        while let Some((&byte, tail)) = rest.split_first() {
            rest = tail;
            let atom = match byte {
                b'.' => Atom::Any,
                b'$' if rest.is_empty() => {
                    end = true;
                    break;
                }
                b'\\' => {
                    let (&escaped, tail) = rest.split_first().ok_or_else(invalid)?;
                    if matches!(escaped, b'(' | b')' | b'{' | b'}' | b'+' | b'?' | b'|')
                        || platform_escape(escaped)
                    {
                        return Err(invalid());
                    }
                    rest = tail;
                    Atom::Byte(normalize(escaped))
                }
                b'[' => parse_class(&mut rest, normalize)?,
                byte => Atom::Byte(normalize(byte)),
            };
            let star = byte != b'*' && rest.starts_with(b"*");
            rest = &rest[usize::from(star)..];
            atoms.push((atom, star));
        }
        Ok(Self::Basic { start, end, atoms })
    }

    pub(crate) fn matches(
        &self,
        line: &[u8],
        states: &mut Vec<bool>,
        budget: &mut usize,
    ) -> Result<bool, Error> {
        self.matches_word(line, states, budget, false)
    }

    fn matches_word(
        &self,
        line: &[u8],
        states: &mut Vec<bool>,
        budget: &mut usize,
        whole_word: bool,
    ) -> Result<bool, Error> {
        match self {
            Self::Fixed { needle, finder } => {
                charge(budget, line.len().saturating_add(needle.len()).max(1))?;
                if !whole_word {
                    return Ok(finder.find(line).is_some());
                }
                if needle.is_empty() {
                    return Ok(false);
                }
                let mut offset = 0;
                while let Some(relative) = finder.find(&line[offset..]) {
                    let start = offset + relative;
                    if word_start(line, start) && word_end(line, start + needle.len()) {
                        return Ok(true);
                    }
                    charge(budget, needle.len())?;
                    offset = start + 1;
                }
                Ok(false)
            }
            Self::Extended(regex) => regex.matches(line, states, budget, whole_word),
            Self::Basic { start, end, atoms } => {
                charge(budget, (line.len() + 1).saturating_mul(atoms.len() + 1))?;
                states.clear();
                states.resize(atoms.len() + 1, false);
                for index in 0..=line.len() {
                    if !start || index == 0 {
                        states[0] = true;
                    }
                    for (i, (_, star)) in atoms.iter().enumerate() {
                        if *star && states[i] {
                            states[i + 1] = true;
                        }
                    }
                    if states[atoms.len()] && (!end || index == line.len()) {
                        return Ok(true);
                    }
                    let Some(&byte) = line.get(index) else { break };
                    for i in (0..states.len()).rev() {
                        let repeat = atoms
                            .get(i)
                            .is_some_and(|(atom, star)| *star && states[i] && atom.accepts(byte));
                        let advance = i > 0
                            && !atoms[i - 1].1
                            && states[i - 1]
                            && atoms[i - 1].0.accepts(byte);
                        states[i] = repeat || advance;
                    }
                }
                Ok(false)
            }
        }
    }
}

fn parse_class(input: &mut &[u8], normalize: impl Fn(u8) -> u8) -> Result<Atom, Error> {
    let mut rest = *input;
    let negated = rest.starts_with(b"^");
    rest = &rest[usize::from(negated)..];
    let mut members = Box::new([negated; 256]);
    let mut first = true;
    loop {
        let (&low, tail) = rest.split_first().ok_or_else(invalid)?;
        rest = tail;
        if low == b']' && !first {
            break;
        }
        first = false;
        if low == b'[' {
            if let Some(class) = rest.strip_prefix(b":") {
                let end = class.find(b":]").ok_or_else(invalid)?;
                let test = ascii_class(&class[..end])?;
                for value in 0..=u8::MAX {
                    if test(&value) {
                        members[usize::from(normalize(value))] = !negated;
                    }
                }
                rest = &class[end + 2..];
                continue;
            }
            if matches!(rest.first(), Some(b'.' | b'=')) {
                return Err(invalid());
            }
        }
        let mut high = low;
        if let [b'-', last, tail @ ..] = rest
            && *last != b']'
        {
            high = *last;
            rest = tail;
        }
        if high < low {
            return Err(invalid());
        }
        for value in low..=high {
            members[usize::from(normalize(value))] = !negated;
        }
    }
    *input = rest;
    Ok(Atom::Class(members))
}

fn ascii_class(name: &[u8]) -> Result<fn(&u8) -> bool, Error> {
    Ok(match name {
        b"alnum" => u8::is_ascii_alphanumeric,
        b"alpha" => u8::is_ascii_alphabetic,
        b"blank" => |b| matches!(b, b' ' | b'\t'),
        b"cntrl" => u8::is_ascii_control,
        b"digit" => u8::is_ascii_digit,
        b"graph" => u8::is_ascii_graphic,
        b"lower" => u8::is_ascii_lowercase,
        b"print" => |b| *b == b' ' || b.is_ascii_graphic(),
        b"punct" => u8::is_ascii_punctuation,
        b"space" => |b| b.is_ascii_whitespace() || *b == 11,
        b"upper" => u8::is_ascii_uppercase,
        b"xdigit" => u8::is_ascii_hexdigit,
        _ => return Err(invalid()),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bounded_basic_matching_scales_with_line_length() -> Result<(), Error> {
        let pattern = Pattern::compile(b"^a*a*a*b$", false, false)?;
        let mut states = Vec::new();
        let costs = [10, 100, 1_000].map(|n| {
            let mut budget = 100_000;
            let matched = pattern.matches(&vec![b'a'; n], &mut states, &mut budget)?;
            assert!(!matched);
            let work = 100_000 - budget;
            eprintln!("{n} input bytes: {work} charged pattern states");
            Ok::<_, Error>(work)
        });
        let [first, second, third] = costs;
        let first = first?;
        let second = second?;
        assert!(second <= first * 10);
        assert!(third? <= second * 10);
        Ok(())
    }

    #[test]
    fn simd_lines_matches_split_inclusive() {
        for sample in [
            b"".as_slice(),
            b"\n",
            b"\n\n",
            b"a",
            b"a\n",
            b"a\nb",
            b"a\r\nb\r\n",
            b"\na\n\nb",
        ] {
            let expected: Vec<&[u8]> = sample
                .split_inclusive(|&b| b == b'\n')
                .map(|line| line.strip_suffix(b"\n").unwrap_or(line))
                .collect();
            let actual: Vec<&[u8]> = lines(sample).collect();
            assert_eq!(actual, expected, "{sample:?}");
            assert_eq!(count_lines(sample), expected.len(), "{sample:?}");
        }
    }
}
