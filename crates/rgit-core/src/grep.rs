//! Byte-oriented worktree, index and object database search.

use std::{
    cell::RefCell,
    collections::BTreeSet,
    fs::File,
    io::Read,
    ops::Range,
    path::Path,
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
};

use bstr::ByteSlice;

use crate::{
    Error, ObjectKind, Repository,
    diff_options::heading::{Heading, Headings},
    fsx::{Anchor, Kind, Root},
    inspection::{IndexEntry, InspectionObjects},
    status::{UntrackedMode, untracked_paths, walk_worktree},
    store::{
        attributes::{Attribute, AttributeCache},
        ignore::IgnoreCache,
        index::IndexView,
    },
};

mod context;
mod dfa;
mod expression;
mod perl;
use expression::Program;
pub use expression::{Options, Token};
pub(crate) mod extended;
pub use extended::WordRegex;
mod lines;

use lines::Matcher;

const FILE_LIMIT: usize = 512 * 1024 * 1024;
const SINGLE_READ_CAP: usize = 16 * 1024 * 1024;
const SCRATCH_RETAIN_CAP: usize = 4 * 1024 * 1024;
const READ_CHUNK: usize = 64 * 1024;
const DIR_CACHE_LIMIT: usize = 12;
const PARALLEL_FILE_MIN: usize = 64;
/// Automatic lanes, and the files which justify each. The kernel serializes
/// much of opening a file, so further lanes mostly add processor time.
const MAX_LANES: usize = 8;
const LANE_FILES: usize = 256;
const LANE_OBJECTS: usize = 1024;
/// Objects read by one lane before the others share its pack index.
const WARM_OBJECTS: usize = 256;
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
    /// Selected lines. Reporting a binary file stops at its first.
    pub count: usize,
    /// With only_matching, one row per nonempty span. An empty byte
    /// range marks a silent line for context and separator accounting.
    pub lines: Vec<Line>,
}

impl Matches {
    fn estimated_bytes(&self) -> usize {
        size_of::<Self>()
            .saturating_add(self.revision.capacity())
            .saturating_add(self.path.capacity())
            .saturating_add(self.lines.capacity().saturating_mul(size_of::<Line>()))
            // All lines of one file share a buffer.
            .saturating_add(self.lines.first().map_or(0, |line| line.bytes.data.len()))
    }
}

pub struct Line {
    /// One-based byte column. Unmatched context has no column.
    pub column: Option<usize>,
    pub number: usize,
    pub selected: bool,
    /// An enclosing header shown as context, never a selected match.
    pub function: bool,
    /// A silent -o context line visited both after one hit and before the next.
    pub revisited: bool,
    pub highlights: Vec<Range<usize>>,
    pub bytes: LineBytes,
}

/// The contents of one line, in a buffer shared by the lines of its file.
#[derive(Clone)]
pub struct LineBytes {
    data: Arc<Vec<u8>>,
    range: Range<usize>,
}

impl std::ops::Deref for LineBytes {
    type Target = [u8];

    fn deref(&self) -> &[u8] {
        &self.data[self.range.clone()]
    }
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
    /// Lines classified for function context, including non-headers.
    pub function_lines: usize,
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
    function_lines: AtomicUsize,
}

impl AtomicStats {
    /// Only the calling thread installs ACTIVE_STATS. Workers receive the
    /// same counters explicitly, so paths read by the caller do not count.
    fn count_worker_path(&self) {
        if ACTIVE_STATS.with_borrow(Option::is_none) {
            self.worker_paths.fetch_add(1, Ordering::Relaxed);
        }
    }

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
            function_lines: self.function_lines.load(Ordering::Relaxed),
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

/// Disambiguate a normalized literal grep operand against the same
/// anchored root as the search. Preserve traversal and permission errors.
pub fn path_exists(
    repo: Option<&Repository>,
    directory: &Path,
    path: &[u8],
) -> Result<bool, Error> {
    if path == b"." {
        return Ok(true);
    }
    let opened;
    let root = if let Some(repo) = repo {
        let Some(root) = repo.inner.worktree_anchor() else {
            return Ok(false);
        };
        root
    } else {
        opened = Anchor::open(directory, Root::Worktree)?;
        &opened
    };
    let name = path.strip_suffix(b"/").unwrap_or(path);
    crate::inspection::validate_path(name)?;
    Ok(root
        .lstat(name)?
        .is_some_and(|meta| name == path || meta.kind == Kind::Dir))
}

impl Repository {
    pub fn grep(
        &self,
        query: &Query<'_>,
        source: Source,
        visit: impl FnMut(Matches) -> Result<(), Error>,
    ) -> Result<bool, Error> {
        self.grep_with_options(query, source, &Options::default(), visit)
    }

    pub fn grep_with_options(
        &self,
        query: &Query<'_>,
        source: Source,
        options: &Options<'_>,
        mut visit: impl FnMut(Matches) -> Result<(), Error>,
    ) -> Result<bool, Error> {
        let mut search = Search::new(query, options, &mut visit, current_stats())?;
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
                    Ok(!options.include_ignored
                        && ignored
                            .matching(&self.inner, path, directory)?
                            .is_some_and(|rule| rule.ignored))
                },
            )?;
            paths.extend(others);
            search.worktree(
                &root,
                paths,
                AttributeSource {
                    repo: Some(self),
                    ..Default::default()
                },
            )?;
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
    visit: impl FnMut(Matches) -> Result<(), Error>,
) -> Result<bool, Error> {
    no_index_with_options(directory, query, &Options::default(), visit)
}

pub fn no_index_with_options(
    directory: &Path,
    query: &Query<'_>,
    options: &Options<'_>,
    visit: impl FnMut(Matches) -> Result<(), Error>,
) -> Result<bool, Error> {
    no_index_with_attributes(directory, query, options, None, visit)
}

/// Use the enclosing worktree and directory prefix for function drivers
/// only. Candidate paths and displayed names stay relative to `directory`.
pub fn no_index_with_attributes(
    directory: &Path,
    query: &Query<'_>,
    options: &Options<'_>,
    attributes: Option<(&Repository, &[u8])>,
    mut visit: impl FnMut(Matches) -> Result<(), Error>,
) -> Result<bool, Error> {
    let mut search = Search::new(query, options, &mut visit, current_stats())?;
    let root = Anchor::open(directory, Root::Worktree)?;
    let paths: BTreeSet<_> = walk_worktree(&root)?
        .into_iter()
        .filter(|entry| matches!(entry.kind, Kind::File { .. }))
        .map(|entry| entry.path)
        .collect();
    let source = attributes
        .map(|(repo, prefix)| AttributeSource {
            repo: Some(repo),
            index: None,
            prefix,
        })
        .unwrap_or_default();
    search.worktree(&root, paths, source)?;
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

fn worker_count(query: &Query<'_>, files: usize) -> usize {
    if query.threads == 1 {
        return 1;
    }
    let threads = if query.threads == 0 {
        std::thread::available_parallelism().map_or(1, usize::from)
    } else {
        query.threads
    };
    // Each lane retains its own directory chain and bounded output queue.
    if query.threads == 0 {
        threads.min(MAX_LANES).min(files.div_ceil(LANE_FILES))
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
        stats.count_worker_path();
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

/// One file to search, by path and, unless in the worktree, by blob.
struct Item<'a> {
    path: &'a [u8],
    id: Option<crate::ObjectId>,
}

/// Partition sorted paths into contiguous batches of about `target`, snapping
/// boundaries to parent-directory transitions when nearby so workers rarely
/// open the same directory twice.
fn partition_by_dir<'a, 'p>(mut items: &'a [Item<'p>], target: usize) -> Vec<&'a [Item<'p>]> {
    let limit = target * 5 / 2;
    let mut batches = Vec::with_capacity(items.len().div_ceil(target));
    while items.len() > limit {
        // Keep medium-sized siblings together even with a smaller target.
        let split = (0..=limit - target)
            .flat_map(|d| [target.saturating_sub(d), target + d])
            .find(|&i| {
                (target * 3 / 4..=limit).contains(&i)
                    && parent_dir(items[i].path) != parent_dir(items[i - 1].path)
            })
            .unwrap_or(target);
        let (batch, rest) = items.split_at(split);
        batches.push(batch);
        items = rest;
    }
    batches.push(items);
    batches
}

/// Each worker has a bounded rule cache. Missing worktree files consult only
/// the matching stage-zero row, opening the object store lazily on the first hit.
#[derive(Clone, Copy, Default)]
struct AttributeSource<'a> {
    repo: Option<&'a Repository>,
    index: Option<&'a IndexView>,
    prefix: &'a [u8],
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
    last: bool,
    error: Option<Error>,
}

struct Search<'a, 'visit, F> {
    query: &'a Query<'a>,
    visit: &'visit mut F,
    options: &'a Options<'a>,
    program: Program,
    patterns: Vec<lines::Search>,
    found: bool,
    budget: usize,
    specs: crate::pathspec::Pathspecs<'static>,
    wildcard_weight: usize,
    stats: Option<Arc<AtomicStats>>,
}

impl<'a, 'visit, F: FnMut(Matches) -> Result<(), Error>> Search<'a, 'visit, F> {
    fn new(
        query: &'a Query<'a>,
        options: &'a Options<'a>,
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
        let program = Program::compile(query.patterns.len(), options)?;
        let patterns = query
            .patterns
            .iter()
            .map(|raw| lines::Search::compile_grep(raw, query, options))
            .collect::<Result<Vec<_>, Error>>()?;
        Ok(Self {
            query,
            visit,
            options,
            program,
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
        let common = repo.common_anchor()?;
        let worktree = tree.is_none() && source == Source::Worktree;
        let root = worktree.then(|| repo.worktree_anchor()).transpose()?;
        let entries;
        let index;
        let mut attributes = AttributeSource::default();
        let mut reader = match &root {
            Some(root) => Reader::Worktree(root, WorktreeDirCache::new(root)),
            None => {
                let mut objects = InspectionObjects::new(repo, &common)?;
                objects.expect_long_walk();
                Reader::Objects(repo, Box::new(objects))
            }
        };
        let rows = if let Some(id) = tree {
            // Apply pathspecs before opening sibling trees. Submodule
            // pathspecs are relative to the outer repository.
            entries = repo.tree_entries_within(&common, id, |dir| {
                !prefix.is_empty() || self.specs.may_select_within(dir)
            })?;
            // Git supplies a path for driver selection on commit walks, but
            // treats raw tree operands as anonymous blobs. Neither loads the index.
            if let Reader::Objects(_, objects) = &mut reader
                && (self.query.binary != Binary::Text || self.options.functions(self.query))
                && objects.header(id)?.0 != ObjectKind::Tree
            {
                attributes.repo = Some(repo);
            }
            Rows::Tree(&entries)
        } else {
            index = repo.read_index_view(&repo.git_dir_anchor()?)?;
            attributes = AttributeSource {
                repo: Some(repo),
                index: Some(&index),
                prefix: &[],
            };
            Rows::Index(&index)
        };
        let mut modules = None;
        let mut batch: Vec<Item<'_>> = Vec::new();
        let mut previous: Option<&[u8]> = None;
        let mut prefixed = Vec::new();
        for position in 0..rows.len() {
            let path = rows.path(position);
            if previous == Some(path) {
                continue;
            }
            previous = Some(path);
            let (mode, stage) = rows.mode_and_stage(position);
            let full_path: &[u8] = if prefix.is_empty() {
                path
            } else {
                prefixed.clear();
                prefixed.extend_from_slice(prefix);
                prefixed.extend_from_slice(path);
                &prefixed
            };
            if mode == GITLINK
                && stage == 0
                && self.query.recurse_submodules
                && self.specs.may_select_within(full_path)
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
                if tree.is_some()
                    && includes.peek().is_some()
                    && includes.all(|item| {
                        item.pattern
                            .strip_prefix(full_path)
                            .is_some_and(|rest| rest.starts_with(b"/") && rest.len() > 1)
                    })
                {
                    continue;
                }
                let modules = match &modules {
                    Some(modules) => modules,
                    None => {
                        let hex = tree.map(|id| id.to_string());
                        let from = match &hex {
                            Some(hex) => GitModulesSource::Revision(hex.as_bytes().as_bstr()),
                            None => GitModulesSource::Worktree,
                        };
                        let data = repo.gitmodules_bytes(from)?.unwrap_or_default();
                        modules.insert(crate::submodule::module_paths(data)?)
                    }
                };
                let Some(name) = modules.get(path) else {
                    continue;
                };
                if !repo.submodule_active(name, path)? {
                    continue;
                }
                let child = match &root {
                    Some(root) => open_child(root, &common, path)?,
                    None => open_child(&repo.worktree_anchor()?, &common, path)?,
                };
                if let Some(child) = child {
                    reader = self.search_items(reader, revision, prefix, &batch, attributes)?;
                    batch.clear();
                    let pin = tree.is_some().then(|| rows.id(position)).flatten();
                    let child_prefix = [full_path, b"/"].concat();
                    self.repository(&child, source, revision, pin, &child_prefix, depth + 1)?;
                }
            } else if regular(mode) && (worktree || stage == 0) && self.includes(full_path)? {
                let id = if worktree { None } else { rows.id(position) };
                batch.push(Item { path, id });
            }
        }
        self.search_items(reader, revision, prefix, &batch, attributes)?;
        Ok(())
    }

    fn worktree(
        &mut self,
        root: &Anchor,
        paths: BTreeSet<Vec<u8>>,
        attributes: AttributeSource<'_>,
    ) -> Result<(), Error> {
        let mut selected = Vec::new();
        for path in &paths {
            if self.includes(path)? {
                selected.push(Item { path, id: None });
            }
        }
        let reader = Reader::Worktree(root, WorktreeDirCache::new(root));
        self.search_items(reader, &[], &[], &selected, attributes)?;
        Ok(())
    }

    /// Search `items` in order and return the reader for a later call.
    fn search_items<'r>(
        &mut self,
        reader: Reader<'r>,
        revision: &[u8],
        prefix: &[u8],
        items: &[Item<'_>],
        attributes: AttributeSource<'_>,
    ) -> Result<Reader<'r>, Error> {
        if items.is_empty() {
            return Ok(reader);
        }
        crate::store::count_work(|work| work.grep_paths += items.len());
        let scan = Scan {
            revision,
            prefix,
            attributes,
            query: self.query,
            options: self.options,
            program: &self.program,
            patterns: &self.patterns,
            stats: self.stats.as_deref(),
        };
        let mut workers = worker_count(self.query, items.len());
        if items.len() < PARALLEL_FILE_MIN || !reader.concurrent()? {
            workers = 1;
        }
        if matches!(reader, Reader::Objects(..)) {
            // Every lane holds its own object caches.
            workers = workers.min(items.len().div_ceil(LANE_OBJECTS));
        }
        let serial = match &reader {
            _ if workers <= 1 => items.len(),
            Reader::Worktree(..) => 0,
            Reader::Objects(..) => items.len().min(WARM_OBJECTS),
        };
        let (first, items) = items.split_at(serial);
        let mut scanner = scan.scanner(reader, scan.headings());
        for item in first {
            if let Some(matched) = scanner.file(item)? {
                (self.visit)(matched)?;
                self.found = true;
            }
        }
        let reader = scanner.reader;
        if items.is_empty() {
            return Ok(reader);
        }
        // Larger batches reopen fewer shared ancestors. Keep enough of them
        // for lanes of uneven speed to stay busy.
        let target = (items.len() / (workers * 16)).clamp(PARALLEL_FILE_MIN / 4, 128);
        let batches = partition_by_dir(items, target);
        let workers = workers.min(batches.len());
        let failed = || Error::UnsupportedCapability("grep worker failed");
        std::thread::scope(|scope| {
            let mut handles = Vec::with_capacity(workers);
            let mut receivers = Vec::with_capacity(workers);
            for lane in 0..workers {
                let (tx, rx) = std::sync::mpsc::sync_channel(3);
                receivers.push(rx);
                let io = crate::fsx::current_io_scope();
                let assigned = batches.iter().skip(lane).step_by(workers);
                let lane = reader.fork()?;
                // Capture the caller's thread-local --attr-source before spawning.
                let headings = scan.headings();
                handles.push(std::thread::Builder::new().spawn_scoped(scope, move || {
                    let _guard = crate::fsx::enter_io_scope(io);
                    let mut scanner = scan.scanner(lane.open(), headings);
                    for batch in assigned {
                        if !scanner.send_batch(batch, &tx) {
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
        })?;
        Ok(reader)
    }
}

/// Paths of an index or a listed tree, in order.
enum Rows<'a> {
    Index(&'a IndexView),
    Tree(&'a [IndexEntry]),
}

impl<'a> Rows<'a> {
    fn len(&self) -> usize {
        match self {
            Self::Index(index) => index.len(),
            Self::Tree(entries) => entries.len(),
        }
    }

    fn path(&self, position: usize) -> &'a [u8] {
        match self {
            Self::Index(index) => index.path(position),
            Self::Tree(entries) => &entries[position].path,
        }
    }

    fn mode_and_stage(&self, position: usize) -> (u32, u32) {
        match self {
            Self::Index(index) => (index.mode(position), index.stage(position).into()),
            Self::Tree(entries) => (entries[position].mode, entries[position].stage),
        }
    }

    fn id(&self, position: usize) -> Option<crate::ObjectId> {
        match self {
            Self::Index(index) => index.get(position).map(|entry| entry.id),
            Self::Tree(entries) => Some(entries[position].id),
        }
    }
}

/// Where file contents come from.
enum Reader<'a> {
    Worktree(&'a Anchor, WorktreeDirCache<'a>),
    Objects(&'a Repository, Box<InspectionObjects>),
}

/// What a lane needs to open its own [`Reader`].
enum Fork<'a> {
    Worktree(&'a Anchor),
    Objects(&'a Repository, Box<InspectionObjects>),
}

impl<'a> Fork<'a> {
    fn open(self) -> Reader<'a> {
        match self {
            Self::Worktree(root) => Reader::Worktree(root, WorktreeDirCache::new(root)),
            Self::Objects(repo, objects) => Reader::Objects(repo, objects),
        }
    }
}

impl<'a> Reader<'a> {
    /// Lanes must not each fetch a promised blob or follow a replacement
    /// whose object database is not local to the repository.
    fn concurrent(&self) -> Result<bool, Error> {
        match self {
            Self::Worktree(..) => Ok(true),
            Self::Objects(repo, _) => Ok(repo.inner.object_database()?.local_only()),
        }
    }

    fn fork(&self) -> Result<Fork<'a>, Error> {
        match self {
            Self::Worktree(root, _) => Ok(Fork::Worktree(root)),
            Self::Objects(repo, _objects) => {
                #[cfg(unix)]
                if let Some(reader) = _objects.history_reader() {
                    return Ok(Fork::Objects(repo, Box::new(reader)));
                }
                let objects = InspectionObjects::new(repo, &repo.common_anchor()?)?;
                Ok(Fork::Objects(repo, Box::new(objects)))
            }
        }
    }
}

#[derive(Clone, Copy)]
struct Scan<'a> {
    revision: &'a [u8],
    prefix: &'a [u8],
    attributes: AttributeSource<'a>,
    query: &'a Query<'a>,
    options: &'a Options<'a>,
    program: &'a Program,
    patterns: &'a [lines::Search],
    stats: Option<&'a AtomicStats>,
}

impl<'a> Scan<'a> {
    fn headings(&self) -> Option<Box<Headings<'a>>> {
        let repo = self.attributes.repo?;
        self.options.functions(self.query).then(|| {
            Box::new(
                Headings::new(repo, &[], self.options.config_settings, Vec::new(), true)
                    .with_index(self.attributes.index),
            )
        })
    }

    fn scanner<'r>(
        self,
        reader: Reader<'r>,
        headings: Option<Box<Headings<'a>>>,
    ) -> Scanner<'a, 'r> {
        Scanner {
            scan: self,
            reader,
            data: Vec::new(),
            headings,
            attributes: DiffAttributes {
                source: self.attributes,
                ..Default::default()
            },
            matcher: Matcher::new(self.query, self.patterns, Some(self.program)),
        }
    }
}

struct Scanner<'a, 'r> {
    scan: Scan<'a>,
    reader: Reader<'r>,
    data: Vec<u8>,
    headings: Option<Box<Headings<'a>>>,
    attributes: DiffAttributes<'a>,
    matcher: Matcher<'a>,
}

impl Scanner<'_, '_> {
    fn file(&mut self, item: &Item<'_>) -> Result<Option<Matches>, Error> {
        let scan = self.scan;
        let parent;
        let len = match (&mut self.reader, item.id) {
            (Reader::Worktree(root, dirs), _) => {
                let file =
                    open_and_read_worktree_file(root, dirs, item.path, &mut self.data, scan.stats)?;
                let Some((len, held)) = file else {
                    return Ok(None);
                };
                parent = Some(held);
                len
            }
            (Reader::Objects(_, objects), Some(id)) => {
                if let Some(stats) = scan.stats {
                    stats.count_worker_path();
                }
                self.data = blob(objects, id)?;
                parent = None;
                self.data.len()
            }
            (Reader::Objects(..), None) => return Ok(None),
        };
        let attributes = &mut self.attributes;
        let headings = &mut self.headings;
        let result = match_file(
            &scan,
            &mut self.matcher,
            item.path,
            &self.data[..len],
            |data| {
                if let Some(headings) = headings {
                    let full;
                    let path = if scan.attributes.prefix.is_empty() {
                        item.path
                    } else {
                        full = [scan.attributes.prefix, b"/", item.path].concat();
                        &full
                    };
                    let attrs = headings.for_path(path)?;
                    let binary = scan.query.binary != Binary::Text
                        && attrs
                            .binary
                            .unwrap_or_else(|| data[..data.len().min(8000)].find_byte(0).is_some());
                    Ok((binary, attrs.heading))
                } else {
                    Ok((
                        attributes.binary(scan.query, item.path, data, parent.as_ref())?,
                        None,
                    ))
                }
            },
        );
        if self.data.capacity() > SCRATCH_RETAIN_CAP {
            self.data = Vec::new();
        }
        self.matcher.trim(SCRATCH_RETAIN_CAP);
        result
    }

    fn send_batch(
        &mut self,
        items: &[Item<'_>],
        tx: &std::sync::mpsc::SyncSender<WorkerBatch>,
    ) -> bool {
        let mut matched = Vec::new();
        let mut retained = 0usize;
        for (i, item) in items.iter().enumerate() {
            let mut error = None;
            match self.file(item) {
                Ok(Some(entry)) => {
                    retained = retained.saturating_add(entry.estimated_bytes());
                    matched.push(entry);
                }
                Ok(None) => {}
                Err(err) => error = Some(err),
            }
            let last = i + 1 == items.len();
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
            let batch = WorkerBatch {
                matched: std::mem::take(&mut matched),
                last,
                error,
            };
            if tx.send(batch).is_err() || stop {
                return false;
            }
            retained = 0;
        }
        true
    }
}

fn match_file<'h>(
    scan: &Scan<'_>,
    matcher: &mut Matcher<'_>,
    path: &[u8],
    data: &[u8],
    attributes: impl FnOnce(&[u8]) -> Result<(bool, Option<&'h Heading>), Error>,
) -> Result<Option<Matches>, Error> {
    let query = scan.query;
    if data.len() > FILE_LIMIT {
        return Err(Error::UnsupportedCapability(
            "grep input exceeds file size limit",
        ));
    }
    if scan.options.max_count == Some(0) {
        return Ok(None);
    }
    // A fixed-string count needs neither line starts nor retained spans.
    // Skip the rest of a matching line before searching again.
    if query.summary
        && query.fixed
        && !query.word
        && !query.ignore_case
        && !query.invert
        && !query.without_match
        && scan.program.is_empty()
        && let [lines::Search::Literal(needle, finder)] = scan.patterns
    {
        let mut rest = data;
        let mut count = 0;
        while let Some(hit) = finder.find(rest) {
            count += 1;
            if scan.options.max_count == Some(count) {
                break;
            }
            let tail = &rest[hit + needle.len()..];
            let Some(end) = tail.find_byte(b'\n') else {
                break;
            };
            rest = &tail[end + 1..];
        }
        if count == 0 {
            if !data.is_empty()
                && let Some(stats) = scan.stats
            {
                stats.prefilter_skips.fetch_add(1, Ordering::Relaxed);
            }
            return Ok(None);
        }
        let (binary, _) = attributes(data)?;
        return Ok((!binary || query.binary != Binary::Skip).then(|| Matches {
            revision: scan.revision.to_vec(),
            path: [scan.prefix, path].concat(),
            binary,
            count,
            lines: Vec::new(),
        }));
    }
    // Bounds pattern backtracking and retained lines, not bytes scanned.
    let mut budget = FILE_LIMIT;
    let mut lines = matcher.lines(data, &mut budget)?;
    let mut next = lines.next(&mut budget)?;
    if !data.is_empty()
        && lines.literals_absent()
        && let Some(stats) = scan.stats
    {
        stats.prefilter_skips.fetch_add(1, Ordering::Relaxed);
    }
    if next.is_none() != query.without_match {
        return Ok(None);
    }
    // Attributes only matter for a file which would be reported.
    let (binary, heading) = attributes(data)?;
    if binary && query.binary == Binary::Skip {
        return Ok(None);
    }
    let mut count = 0;
    let mut selected = Vec::new();
    let (mut number, mut counted) = (0, 0);
    while let Some(line) = next {
        count += 1;
        if binary && !query.summary && lines.complete() {
            break;
        }
        if !query.summary && !binary {
            charge(&mut budget, size_of::<Line>())?;
            number += count_newlines(&data[counted..line.start]);
            counted = line.start;
            selected.push((number, line));
        }
        if scan.options.max_count == Some(count) {
            // --all-match still requires the remaining terms in this file.
            while !lines.complete() && lines.next(&mut budget)?.is_some() {}
            break;
        }
        next = lines.next(&mut budget)?;
    }
    if !lines.complete() {
        return Ok(None);
    }
    let lines = if !selected.is_empty() && scan.options.functions(query) {
        context::expand(scan, data, &selected, heading, &mut budget)?
    } else if query.before == 0 && query.after == 0 {
        if lines.literal()
            && let Some(stats) = scan.stats
        {
            stats
                .direct_lines
                .fetch_add(selected.len(), Ordering::Relaxed);
        }
        selected
            .into_iter()
            .map(|(n, line)| (n, Row::Match, line))
            .collect()
    } else {
        with_context(query, data, &selected, &mut budget)?
    };
    let mut bytes = Vec::with_capacity(lines.iter().map(|(_, _, line)| line.len()).sum());
    for (_, _, line) in &lines {
        bytes.extend_from_slice(&data[line.clone()]);
    }
    let shared = Arc::new(bytes);
    let mut end = 0;
    let mut result = Vec::with_capacity(lines.len());
    let mut spans = lines::Spans::default();
    let mut after = 0;
    for (number, kind, line) in lines {
        let selected = kind == Row::Match;
        if selected {
            after = number.saturating_add(query.after).saturating_add(1);
        }
        let start = end;
        end += line.len();
        let mut highlights = Vec::new();
        if selected && scan.options.highlight && !query.invert && !scan.options.only_matching {
            spans.emit(
                scan,
                &data[line.clone()],
                selected,
                &mut budget,
                |span, _| {
                    if !span.is_empty() {
                        highlights.push(span);
                    }
                },
            )?;
        }
        let first_column = highlights.first().map_or(1, |span| span.start + 1);
        let mut emit = |range: Range<usize>, column| {
            result.push(Line {
                number: number + 1,
                selected,
                function: kind == Row::Function,
                revisited: kind == Row::Revisited && range.is_empty(),
                column,
                highlights: std::mem::take(&mut highlights),
                bytes: LineBytes {
                    data: Arc::clone(&shared),
                    range: start + range.start..start + range.end,
                },
            });
        };
        // Leading context has no recorded pattern column. Trailing
        // context was searched and can have one even if an AND failed.
        if selected && scan.options.highlight && !query.invert && !scan.options.only_matching {
            emit(0..line.len(), scan.options.column.then_some(first_column));
        } else if scan.options.only_matching && !query.invert
            || scan.options.column && number < after
        {
            spans.emit(scan, &data[line], selected, &mut budget, emit)?;
        } else {
            emit(0..line.len(), None);
        }
    }
    Ok(Some(Matches {
        revision: scan.revision.to_vec(),
        path: [scan.prefix, path].concat(),
        binary,
        count,
        lines: result,
    }))
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Row {
    Match,
    Context,
    Revisited,
    Function,
}

type ContextLine = (usize, Row, Range<usize>);

/// Add the lines around each selected one, once each and in order.
fn with_context(
    query: &Query<'_>,
    data: &[u8],
    selected: &[(usize, Range<usize>)],
    budget: &mut usize,
) -> Result<Vec<ContextLine>, Error> {
    let mut lines = Vec::new();
    // The first line not yet emitted, by number and offset.
    let (mut number, mut at) = (0usize, 0usize);
    let line_from = |at: usize| {
        let rest = &data[at..];
        at..at + rest.find_byte(b'\n').unwrap_or(rest.len())
    };
    for (i, (hit, line)) in selected.iter().enumerate() {
        // Step back over whole lines, but not past those already emitted.
        let mut first = line.start;
        let mut before = hit.saturating_sub(number).min(query.before);
        let mut from = hit - before;
        while before > 0 {
            first = data[at..first - 1]
                .rfind_byte(b'\n')
                .map_or(at, |i| at + i + 1);
            before -= 1;
        }
        while first < line.start {
            charge(budget, size_of::<Line>())?;
            let context = line_from(first);
            first = context.end + 1;
            lines.push((from, Row::Context, context));
            from += 1;
        }
        lines.push((*hit, Row::Match, line.clone()));
        (number, at) = (hit + 1, line.end + 1);
        let limit = selected.get(i + 1).map_or(usize::MAX, |(next, _)| *next);
        let limit = limit.min(hit.saturating_add(query.after).saturating_add(1));
        while number < limit && at < data.len() {
            charge(budget, size_of::<Line>())?;
            let context = line_from(at);
            at = context.end + 1;
            lines.push((number, Row::Context, context));
            number += 1;
        }
    }
    Ok(lines)
}

fn count_newlines(data: &[u8]) -> usize {
    // Blocks short enough for a byte counter vectorize well.
    data.chunks(usize::from(u8::MAX))
        .map(|block| usize::from(block.iter().map(|&b| u8::from(b == b'\n')).sum::<u8>()))
        .sum()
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
                    if matches!(escaped, b'(' | b')' | b'{' | b'}' | b'+' | b'?' | b'|') {
                        return Ok(Self::Extended(extended::Regex::compile_basic(raw, fold)?));
                    }
                    if platform_escape(escaped) {
                        return Err(invalid());
                    }
                    rest = tail;
                    Atom::Byte(normalize(escaped))
                }
                b'*' if !atoms.is_empty() => return Err(invalid()),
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
    fn newline_counts_cross_counter_blocks() {
        for len in [0, 1, 254, 255, 256, 511, 1021] {
            assert_eq!(count_newlines(&vec![b'\n'; len]), len);
            assert_eq!(count_newlines(&b"a\n".repeat(len)), len);
        }
    }
}
