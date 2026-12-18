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
    store::{
        attributes::{Attribute, AttributeCache},
        ignore::IgnoreCache,
        index::IndexView,
    },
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
            .saturating_add(self.lines.capacity().saturating_mul(size_of::<Line>()))
            .saturating_add(
                self.lines
                    .iter()
                    .map(|line| line.bytes.capacity())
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
    /// Paths scanned by scoped workers (excludes the caller).
    pub worker_paths: usize,
    /// Partial batches delivered because the retained output reached its limit.
    pub worker_flushes: usize,
    /// Lines copied directly from the literal search without rescanning.
    pub direct_lines: usize,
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
    worker_paths: AtomicUsize,
    worker_flushes: AtomicUsize,
    direct_lines: AtomicUsize,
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
            worker_paths: self.worker_paths.load(Ordering::Relaxed),
            worker_flushes: self.worker_flushes.load(Ordering::Relaxed),
            direct_lines: self.direct_lines.load(Ordering::Relaxed),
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
            search.worktree(&root, paths, Some(self))?;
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
    search.worktree(&root, paths, None)?;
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
    // Each lane retains its own directory chain and bounded output queue.
    // Extra lanes hide blocking worktree reads on wide checkouts.
    if query.threads == 0 {
        threads.min(12)
    } else {
        threads.min(4)
    }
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
        // Sorted siblings belong to one read pass. Each new component is
        // opened no-follow from its held parent, as for status and diff.
        #[cfg(unix)]
        let anchor = if directory.iter().filter(|&&b| b == b'/').count() < DIR_CACHE_LIMIT {
            self.inner.get_held(directory)?.clone()
        } else {
            // Beyond the retained chain resolve the uncached suffix normally.
            self.inner.get(directory)?
        };
        #[cfg(not(unix))]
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
) -> Result<Option<(usize, Anchor)>, Error> {
    let (parent_rel, leaf) = split_parent_leaf(rel);
    let parent = match parent_rel {
        Some(dir) => match dirs.get(dir, stats) {
            Ok(anchor) => anchor,
            Err(Error::Io(error)) if error.kind() == std::io::ErrorKind::NotFound => {
                return Ok(None);
            }
            Err(error) => return Err(error),
        },
        None => root.clone(),
    };
    if let Some(stats) = stats {
        stats.file_opens.fetch_add(1, Ordering::Relaxed);
        // Only the calling thread installs ACTIVE_STATS. Workers receive the
        // same counters explicitly, so caller-side rescans cannot count here.
        if ACTIVE_STATS.with_borrow(Option::is_none) {
            stats.worker_paths.fetch_add(1, Ordering::Relaxed);
        }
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
    Ok(Some((len, parent)))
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

/// Partition sorted paths into small contiguous batches, snapping boundaries
/// to parent-directory transitions when nearby so workers rarely open the same
/// directory twice.
fn partition_by_dir<'a>(mut paths: &'a [&'a [u8]]) -> Vec<&'a [&'a [u8]]> {
    const TARGET: usize = PARALLEL_FILE_MIN / 4;
    let mut batches = Vec::with_capacity(paths.len().div_ceil(TARGET));
    while paths.len() >= PARALLEL_FILE_MIN {
        // Keep medium-sized siblings together even with the smaller target.
        let split = (0..=PARALLEL_FILE_MIN * 5 / 8 - TARGET)
            .flat_map(|d| [TARGET.saturating_sub(d), TARGET + d])
            .find(|&i| {
                (TARGET * 3 / 4..=PARALLEL_FILE_MIN * 5 / 8).contains(&i)
                    && parent_dir(paths[i]) != parent_dir(paths[i - 1])
            })
            .unwrap_or(TARGET);
        let (batch, rest) = paths.split_at(split);
        batches.push(batch);
        paths = rest;
    }
    batches.push(paths);
    batches
}

/// Each worker has a bounded rule cache. Missing worktree files consult only
/// the matching stage-zero row, opening the object store lazily on the first hit.
#[derive(Clone, Copy, Default)]
struct AttributeSource<'a> {
    repo: Option<&'a Repository>,
    index: Option<&'a IndexView>,
}

#[derive(Default)]
struct DiffAttributes<'a> {
    source: AttributeSource<'a>,
    cache: AttributeCache,
    objects: Option<Box<InspectionObjects>>,
}

impl DiffAttributes<'_> {
    fn binary(
        &mut self,
        query: &Query<'_>,
        path: &[u8],
        data: &[u8],
        held: Option<&Anchor>,
    ) -> Result<bool, Error> {
        if query.binary == Binary::Text {
            return Ok(false);
        }
        if let Some(repo) = self.source.repo {
            let (attrs, _) =
                self.cache
                    .query_with_parent(&repo.inner, path, false, held, |name| {
                        let Some(entry) = self
                            .source
                            .index
                            .and_then(|index| index.stage_zero(name))
                            .filter(|entry| regular(entry.mode))
                        else {
                            return Ok(None);
                        };
                        let objects = match &mut self.objects {
                            Some(objects) => objects,
                            None => self.objects.insert(Box::new(InspectionObjects::new(
                                repo,
                                &repo.common_anchor()?,
                            )?)),
                        };
                        Ok(Some(blob(objects, entry.id)?))
                    })?;
            match attrs.get(b"diff".as_slice()) {
                Some(Attribute::Unset) => return Ok(true),
                Some(Attribute::Set) => return Ok(false),
                None | Some(Attribute::Unspecified | Attribute::Value(_)) => {}
            }
        }
        Ok(data[..data.len().min(8000)].find_byte(0).is_some())
    }
}

struct WorkerBatch {
    matched: Vec<Matches>,
    work_used: usize,
    last: bool,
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
            let source_attrs = AttributeSource {
                repo: Some(repo),
                index: Some(&index),
            };
            let mut common: Option<Anchor> = None;
            let mut modules = None;
            let mut batch: Vec<&[u8]> = Vec::new();
            let mut prev_path: Option<&[u8]> = None;
            let mut prefixed = Vec::new();
            for pos in 0..index.len() {
                let path = index.path(pos);
                if prev_path == Some(path) {
                    continue;
                }
                prev_path = Some(path);
                let full_path: &[u8] = if prefix.is_empty() {
                    path
                } else {
                    prefixed.clear();
                    prefixed.extend_from_slice(prefix);
                    prefixed.extend_from_slice(path);
                    &prefixed
                };
                if index.mode(pos) == GITLINK
                    && index.stage(pos) == 0
                    && self.query.recurse_submodules
                    && self.specs.may_select_within(full_path)
                {
                    if !batch.is_empty() {
                        self.search_worktree_paths(&root, prefix, &batch, source_attrs)?;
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
                    let Some(name) = modules.get(path) else {
                        continue;
                    };
                    if !repo.submodule_active(name, path)? {
                        continue;
                    }
                    let common_anchor = match &common {
                        Some(anchor) => anchor,
                        None => common.insert(repo.common_anchor()?),
                    };
                    if let Some(child) = open_child(&root, common_anchor, path)? {
                        let child_prefix = [full_path, b"/"].concat();
                        self.repository(&child, source, revision, None, &child_prefix, depth + 1)?;
                    }
                } else if regular(index.mode(pos)) && self.includes(full_path)? {
                    batch.push(path);
                }
            }
            if !batch.is_empty() {
                self.search_worktree_paths(&root, prefix, &batch, source_attrs)?;
            }
            return Ok(());
        }

        let common = repo.common_anchor()?;
        let mut objects = InspectionObjects::new(repo, &common)?;
        let mut modules = None;
        let mut scratch = FileScratch::default();
        if let Some(id) = tree {
            let entries = repo.tree_entries_at(&common, id)?;
            // Git supplies a path for driver selection on commit walks, but
            // treats raw tree operands as anonymous blobs. Neither loads the index.
            let mut attrs = DiffAttributes::default();
            if self.query.binary != Binary::Text && objects.header(id)?.0 != ObjectKind::Tree {
                attrs.source.repo = Some(repo);
            }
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
                    let binary = attrs.binary(self.query, &entry.path, &bytes, None)?;
                    self.file_with_scratch(revision, &path, &bytes, binary, &mut scratch)?;
                }
            }
            return Ok(());
        }

        // Index (`--cached`) search using zero-copy IndexView.
        let git = repo.git_dir_anchor()?;
        let index = repo.read_index_view(&git)?;
        let mut attrs = DiffAttributes {
            source: AttributeSource {
                repo: Some(repo),
                index: Some(&index),
            },
            ..Default::default()
        };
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
                let binary = attrs.binary(self.query, entry.path, &bytes, None)?;
                self.file_with_scratch(revision, full_path, &bytes, binary, &mut scratch)?;
            }
        }
        Ok(())
    }

    fn worktree(
        &mut self,
        root: &Anchor,
        paths: BTreeSet<Vec<u8>>,
        repo: Option<&Repository>,
    ) -> Result<(), Error> {
        let mut selected: Vec<&[u8]> = Vec::new();
        for path in &paths {
            if self.includes(path)? {
                selected.push(path.as_slice());
            }
        }
        self.search_worktree_paths(root, &[], &selected, AttributeSource { repo, index: None })
    }

    fn search_worktree_paths(
        &mut self,
        root: &Anchor,
        prefix: &[u8],
        paths: &[&[u8]],
        source: AttributeSource<'_>,
    ) -> Result<(), Error> {
        crate::store::count_work(|work| work.grep_paths += paths.len());
        let scan = WorktreeScan {
            root,
            prefix,
            source,
            query: self.query,
            patterns: &self.patterns,
            stats: self.stats.as_deref(),
        };
        let workers = worker_count(self.query);
        if paths.len() < PARALLEL_FILE_MIN || workers <= 1 {
            let mut scanner = scan.scanner();
            for &rel in paths {
                if let Some(matched) = scanner.file(rel, &mut self.budget, true)? {
                    (self.visit)(matched)?;
                    self.found = true;
                }
            }
            return Ok(());
        }
        let batches = partition_by_dir(paths);
        let workers = workers.min(batches.len());
        let initial_budget = self.budget;
        let failed = || Error::UnsupportedCapability("grep worker failed");
        std::thread::scope(|scope| {
            let mut handles = Vec::with_capacity(workers);
            let mut receivers = Vec::with_capacity(workers);
            for lane in 0..workers {
                let (tx, rx) = std::sync::mpsc::sync_channel(3);
                receivers.push(rx);
                let io = crate::fsx::current_io_scope();
                let assigned = batches.iter().skip(lane).step_by(workers);
                handles.push(std::thread::Builder::new().spawn_scoped(scope, move || {
                    let _guard = crate::fsx::enter_io_scope(io);
                    let mut scanner = scan.scanner();
                    for batch in assigned {
                        if !scanner.send_batch(batch, initial_budget, &tx) {
                            break;
                        }
                    }
                })?);
            }
            // Each channel has one producer. Drain a whole path batch (including
            // all partial deliveries) before advancing to the next lane.
            let mut result = (|| {
                for lane in (0..workers).cycle().take(batches.len()) {
                    loop {
                        let batch = receivers[lane].recv().map_err(|_| failed())?;
                        charge(&mut self.budget, batch.work_used)?;
                        for matched in batch.matched {
                            (self.visit)(matched)?;
                            self.found = true;
                        }
                        if let Some(error) = batch.error {
                            return Err(error);
                        }
                        if batch.last {
                            break;
                        }
                    }
                }
                Ok(())
            })();
            // Unblock every sender before joining, including on visitor errors.
            drop(receivers);
            for handle in handles {
                result = result.and(handle.join().map_err(|_| failed()));
            }
            result
        })
    }

    fn file_with_scratch(
        &mut self,
        revision: &[u8],
        path: &[u8],
        data: &[u8],
        binary: bool,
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
            binary,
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

#[derive(Clone, Copy)]
struct WorktreeScan<'a> {
    root: &'a Anchor,
    prefix: &'a [u8],
    source: AttributeSource<'a>,
    query: &'a Query<'a>,
    patterns: &'a [Pattern],
    stats: Option<&'a AtomicStats>,
}

impl<'a> WorktreeScan<'a> {
    fn scanner(self) -> Scanner<'a> {
        Scanner {
            scan: self,
            dirs: WorktreeDirCache::new(self.root),
            scratch: FileScratch::default(),
            attrs: DiffAttributes {
                source: self.source,
                ..Default::default()
            },
        }
    }
}

struct Scanner<'a> {
    scan: WorktreeScan<'a>,
    dirs: WorktreeDirCache<'a>,
    scratch: FileScratch,
    attrs: DiffAttributes<'a>,
}

impl Scanner<'_> {
    fn file(
        &mut self,
        rel: &[u8],
        budget: &mut usize,
        intra_file: bool,
    ) -> Result<Option<Matches>, Error> {
        let scan = self.scan;
        let scratch = &mut self.scratch;
        let Some((len, parent)) = open_and_read_worktree_file(
            scan.root,
            &mut self.dirs,
            rel,
            &mut scratch.data,
            scan.stats,
        )?
        else {
            return Ok(None);
        };
        let data = &scratch.data[..len];
        let binary = self.attrs.binary(scan.query, rel, data, Some(&parent))?;
        let result = match_file(
            scan.query,
            scan.patterns,
            &[],
            scan.prefix,
            rel,
            data,
            binary,
            &mut scratch.folded,
            &mut scratch.states,
            budget,
            intra_file,
            scan.stats,
        );
        scratch.trim_large_buffer();
        result
    }

    fn send_batch(
        &mut self,
        paths: &[&[u8]],
        initial_budget: usize,
        tx: &std::sync::mpsc::SyncSender<WorkerBatch>,
    ) -> bool {
        let mut remaining = initial_budget;
        let mut matched = Vec::new();
        let mut retained = 0usize;
        for (i, &rel) in paths.iter().enumerate() {
            let mut error = None;
            match self.file(rel, &mut remaining, false) {
                Ok(Some(entry)) => {
                    retained = retained.saturating_add(entry.estimated_bytes());
                    matched.push(entry);
                }
                Ok(None) => {}
                Err(err) => error = Some(err),
            }
            let last = i + 1 == paths.len();
            // Three queued and one in progress. Matches for a single file are
            // indivisible and may exceed the target on their own.
            if !last && error.is_none() && retained < WORKER_RETAIN_BYTES / 4 {
                continue;
            }
            if !last
                && error.is_none()
                && let Some(stats) = self.scan.stats
            {
                stats.worker_flushes.fetch_add(1, Ordering::Relaxed);
            }
            let stop = error.is_some();
            if tx
                .send(WorkerBatch {
                    matched: std::mem::take(&mut matched),
                    work_used: initial_budget - remaining,
                    last,
                    error,
                })
                .is_err()
                || stop
            {
                return false;
            }
            retained = 0;
            remaining = initial_budget;
        }
        true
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
    binary: bool,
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
    if binary && query.binary == Binary::Skip {
        return Ok(None);
    }
    let mut selected_lines = Vec::new();
    let hits = if !allow_intra_file_threads
        && query.before == 0
        && query.after == 0
        && let Some((needle, finder)) = single_literal(query, patterns)
    {
        scan_single_fixed(
            query,
            needle,
            finder,
            data,
            binary,
            false,
            budget,
            stats,
            Some(&mut selected_lines),
        )?
    } else {
        matches_in_file(
            query,
            patterns,
            data,
            binary,
            folded,
            states,
            budget,
            allow_intra_file_threads,
            stats,
        )?
    };
    let count = hits.count;
    if (count == 0) != query.without_match {
        return Ok(None);
    }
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
    mut direct: Option<&mut Vec<Line>>,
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
    let mut previous = None;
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
                if let Some(output) = direct.as_deref_mut() {
                    // The finder already identified the exact line. Preserve
                    // the same work charges as the context span builder.
                    if previous != Some(line_idx) {
                        charge(budget, size_of::<(usize, usize)>())?;
                    }
                    previous = Some(line_idx + 1);
                    if let Some(stats) = stats {
                        stats.direct_lines.fetch_add(1, Ordering::Relaxed);
                    }
                    charge(budget, size_of::<Line>().saturating_add(line.len()))?;
                    output.push(Line {
                        number: line_idx + 1,
                        selected: true,
                        bytes: line.to_vec(),
                    });
                } else {
                    hits.indices.push(line_idx);
                }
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

fn single_literal<'a>(
    query: &Query<'_>,
    patterns: &'a [Pattern],
) -> Option<(&'a [u8], &'a bstr::Finder<'static>)> {
    if !query.invert
        && !query.ignore_case
        && let [Pattern::Fixed { needle, finder }] = patterns
        && !needle.is_empty()
        && !needle.contains(&b'\n')
    {
        Some((needle, finder))
    } else {
        None
    }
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
    if let Some((needle, finder)) = single_literal(query, patterns) {
        return scan_single_fixed(
            query, needle, finder, data, binary, need_lines, budget, stats, None,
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
    let workers = worker_count(query).min(4).min(data.len() / BLOCK);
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
