//! OWNER: WP1. Staging and index publication.
//!
//! `add` runs in four phases, and every refusal happens in the first:
//!
//! 1. Preflight: capability/config checks, read the index (twice-checked for
//!    a stable snapshot), expand literal pathspecs, read and hash every file
//!    to stage, apply ignore/attribute policy and build the complete new
//!    index in memory. Nothing is written.
//! 2. Store every new blob durably (failpoint `add.objects-written`).
//! 3. Take `index.lock`, verify the index bytes still equal the snapshot
//!    (otherwise release and retry the whole operation once).
//! 4. Serialize the prepared index into the lock (failpoint
//!    `add.index-locked`), sync, rename and sync the directory.
//!
//! Racy-git protection: stat data is taken from the descriptor the content
//! was read from and verified unchanged across the read. Entries this call
//! does not restage whose mtime is not older than the previous index file
//! are compared with the worktree and "smudged" (size 0) unless they are
//! proven unchanged, which forces C Git to compare their content.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::fs;
mod large;
mod slab;
pub(super) mod stat;
use crate::store::index::{EntryRef, IndexView};
use std::io::Read;
use std::sync::atomic::{AtomicUsize, Ordering};

use crate::conversion::{Config as ConversionConfig, Conversion, index_preserves_crlf};
use crate::inspection::{IndexState, InspectionObjects, Stat, StoredEntry, Time};
use crate::store::attributes::Attribute;

use crate::fsx::{Anchor, Kind, Meta};
use crate::pathspec::{Pathspec, Pathspecs};
use crate::{BStr, Error, ObjectId, ObjectKind, Repository};

/// Maximum bytes cached per staged blob between preflight and installation.
const SINGLE_BLOB_CACHE_LIMIT: usize = 4 * 1024 * 1024;
/// Maximum total bytes cached across a staging batch before falling back to re-read.
const TOTAL_BLOB_CACHE_LIMIT: usize = 4 * 1024 * 1024;
/// Minimum candidate count before spawning bounded verification workers.
const PARALLEL_ADD_THRESHOLD: usize = 512;
/// Worker limit for ordinary staging batches.
const PARALLEL_ADD_MAX_WORKERS: usize = 4;

#[cfg(debug_assertions)]
fn observe_io(operation: &str, work: usize) {
    static ENABLED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    if *ENABLED.get_or_init(|| std::env::var_os("RGIT_TEST_COUNT_WRITE_IO").is_some()) {
        eprintln!("rgit-test-write-io {operation} {work}");
    }
}

#[cfg(not(debug_assertions))]
#[inline(always)]
fn observe_io(_operation: &str, _work: usize) {}

#[cfg(not(unix))]
const NON_UNIX_DIR_CACHE_CAPACITY: usize = 16;

/// Anchored directory cache for sorted worktree scans during `add`.
/// Uses `fsx::DirCache` on Unix so parent directory descriptors are reused
/// while still validating every cached ancestor edge against swaps, and a
/// small bounded LRU cache of anchored parent handles on non-Unix platforms.
struct WorktreeDirs<'a> {
    root: &'a Anchor,
    #[cfg(unix)]
    cache: crate::fsx::DirCache<'a>,
    #[cfg(not(unix))]
    cache: Vec<(Vec<u8>, Anchor)>,
}

impl<'a> WorktreeDirs<'a> {
    fn new(root: &'a Anchor) -> Self {
        Self {
            root,
            #[cfg(unix)]
            cache: crate::fsx::DirCache::new(root),
            #[cfg(not(unix))]
            cache: Vec::new(),
        }
    }

    #[cfg(unix)]
    fn get_held(&mut self, dir: &[u8]) -> Result<crate::fsx::HeldAnchor<'_>, Error> {
        if dir.is_empty() {
            return Ok(crate::fsx::HeldAnchor::Borrowed(self.root));
        }
        // Under active failpoints (e.g. `add.before-leaf-open:pause` in
        // ancestor-swap tests), revalidate every ancestor edge on every lookup.
        if super::object::failpoint_active() {
            return self.cache.get(dir).map(crate::fsx::HeldAnchor::Owned);
        }
        self.cache.get_held(dir)
    }

    #[cfg(not(unix))]
    fn get_held(&mut self, dir: &[u8]) -> Result<Anchor, Error> {
        if dir.is_empty() {
            return Ok(self.root.clone());
        }
        // Under active failpoints (e.g. `add.before-leaf-open:pause` in
        // adversarial ancestor-swap tests), do not retain child directory
        // handles on Windows because NTFS denies renaming an ancestor
        // directory (`ERROR_ACCESS_DENIED`) while a descendant handle is open.
        if super::object::failpoint_active() {
            return self.root.sub(dir);
        }
        if let Some(index) = self
            .cache
            .iter()
            .rposition(|(key, _)| key.as_slice() == dir)
        {
            if index + 1 != self.cache.len() {
                let entry = self.cache.remove(index);
                self.cache.push(entry);
            }
            if let Some((_, anchor)) = self.cache.last() {
                return Ok(anchor.clone());
            }
        }
        let anchor = self.root.sub(dir)?;
        if self.cache.len() >= NON_UNIX_DIR_CACHE_CAPACITY {
            self.cache.remove(0);
        }
        self.cache.push((dir.to_vec(), anchor.clone()));
        Ok(anchor)
    }

    fn open_read(&mut self, path: &[u8]) -> Result<(fs::File, Meta), Error> {
        match split_parent_leaf(path) {
            (b"", leaf) => self.root.open_read(leaf),
            (parent, leaf) => self.get_held(parent)?.open_read(leaf),
        }
    }

    fn read_link(&mut self, path: &[u8]) -> Result<Vec<u8>, Error> {
        match split_parent_leaf(path) {
            (b"", leaf) => self.root.read_link(leaf),
            (parent, leaf) => self.get_held(parent)?.read_link(leaf),
        }
    }
}

fn split_parent_leaf(path: &[u8]) -> (&[u8], &[u8]) {
    match path.iter().rposition(|&byte| byte == b'/') {
        Some(slash) => (&path[..slash], &path[slash + 1..]),
        None => (b"", path),
    }
}

pub(super) fn stat_row(entry: &StoredEntry) -> crate::store::index::EntryRef<'_> {
    crate::store::index::EntryRef {
        path: &entry.path,
        mode: entry.mode,
        id: entry.id,
        stage: entry.stage,
        assume_valid: entry.assume_valid,
        skip_worktree: entry.skip_worktree,
        intent_to_add: entry.intent_to_add,
        stat: entry.stat,
    }
}

/// A plain checkout from the index leaves stat-clean files in their
/// current worktree form, even if a new projection would change their EOL.
pub(super) fn skip_stat_clean(
    local: &super::LocalRepository,
    state: &IndexState,
    paths: &mut std::collections::BTreeSet<Vec<u8>>,
) -> Result<(), Error> {
    let repo = Repository {
        inner: local.store.clone(),
    };
    let wt = local.workdir()?;
    let policy = crate::status::StatPolicy::read_with_modes(
        &repo,
        state.modified,
        repo.config_bool("core.filemode")?.unwrap_or(!cfg!(windows)),
        repo.inner.settings().symlinks,
    )?;
    #[cfg(target_os = "macos")]
    let mut apfs = crate::status::apfs::Inspection::new(&repo, wt, &local.git, state.modified);
    let mut racy = stat::Racy::new(Some(state.modified), state.hash, Some((wt, &local.store)));
    for entry in &state.entries {
        if !paths.contains(&entry.path) || !matches!(entry.mode, 0o100644 | 0o100755) {
            continue;
        }
        let row = stat_row(entry);
        let clean = if policy.candidate(&row) {
            lstat_absent(wt, &entry.path)?.is_some_and(|meta| policy.unchanged(&row, &meta))
        } else {
            // C Git compares the content of a racy file before replacing it.
            racy.proven(&row)
        };
        if !clean {
            continue;
        }
        #[cfg(target_os = "macos")]
        if !apfs.permits_stat_match(stat_row(entry)) {
            continue;
        }
        paths.remove(&entry.path);
    }
    Ok(())
}

/// Paths are worktree-relative native bytes, sorted in index order.
///
/// `staged` lists paths whose staged content, mode or presence changed
/// (stat-only refreshes are not listed); `removed` lists tracked paths that
/// were deleted from the worktree, or replaced by a directory/file conflict.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct AddOutcome {
    /// Newly added repositories without a prior gitlink.
    pub embedded: Vec<Vec<u8>>,
    /// Worktree files skipped under --ignore-errors.
    pub skipped: Vec<(Vec<u8>, String)>,
    pub staged: Vec<Vec<u8>>,
    pub removed: Vec<Vec<u8>>,
    pub warnings: Vec<(Vec<u8>, &'static str)>,
}

#[derive(Clone, Copy, Debug, Default)]
pub struct AddOptions {
    /// Stage only an empty-blob placeholder for each new path.
    pub intent_to_add: bool,
    /// Permit explicit resolution of conflicts created by plumbing commands.
    pub resolve_unmerged: bool,
    pub update: bool,
    pub all: bool,
    pub force: bool,
    /// Restage tracked files through the current clean conversion, even
    /// where the staged blob keeps CRLF line endings (`add --renormalize`,
    /// which implies `update`).
    pub renormalize: bool,
    pub chmod: Option<bool>,
    pub resolved: bool,
    pub ignore_errors: bool,
    /// Allow staging paths outside the sparse-checkout definition (`add --sparse`).
    pub sparse: bool,
}

/// Why `add` refused; carried as the source of [`Error::Other`].
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum AddRefusal {
    PathspecNoMatch(Vec<u8>),
    /// Glob characters or `:` magic; only literal paths are supported.
    PathspecMagic(Vec<u8>),
    /// An untracked path that ignore rules exclude was named explicitly.
    Ignored(Vec<u8>),
    BeyondSymlink(Vec<u8>),
    NestedRepository(Vec<u8>),
    Submodule(Vec<u8>),
    InsideSubmodule(Vec<u8>, Vec<u8>),
    SpecialFile(Vec<u8>),
    Unresolved(Vec<u8>),
    SkipWorktree(Vec<u8>),
    AssumeUnchanged(Vec<u8>),
    /// Attributes or config require a conversion rgit does not perform.
    Conversion {
        path: Vec<u8>,
        reason: &'static str,
    },
    /// The path differs only in case/normalization from the on-disk or
    /// existing index spelling.
    Spelling(Vec<u8>),
    /// A path changed while it was being read; nothing was staged.
    ChangedWhileReading(Vec<u8>),
    /// The index was replaced concurrently twice in a row.
    IndexChanged,
}

impl std::fmt::Display for AddRefusal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let show = |path: &Vec<u8>| BStr::new(path).to_string();
        match self {
            Self::Unresolved(path) => write!(f, "still has conflict markers: {}", show(path)),
            Self::PathspecNoMatch(path) => {
                write!(f, "pathspec '{}' did not match any files", show(path))
            }
            Self::PathspecMagic(path) => write!(
                f,
                "pathspec '{}' uses glob or magic syntax; only literal paths are supported",
                show(path)
            ),
            Self::Ignored(path) => write!(
                f,
                "path '{}' is ignored by one of your .gitignore files",
                show(path)
            ),
            Self::BeyondSymlink(path) => {
                write!(f, "pathspec '{}' is beyond a symbolic link", show(path))
            }
            Self::NestedRepository(path) => write!(
                f,
                "'{}' is inside or is a nested repository; staging gitlinks is unsupported",
                show(path)
            ),
            Self::InsideSubmodule(path, module) => write!(
                f,
                "Pathspec '{}' is in submodule '{}'",
                BStr::new(path),
                BStr::new(module)
            ),
            Self::Submodule(path) => write!(
                f,
                "'{}' is a submodule (gitlink); staging submodules is unsupported",
                show(path)
            ),
            Self::SpecialFile(path) => write!(
                f,
                "'{}': can only add regular files and symbolic links",
                show(path)
            ),
            Self::SkipWorktree(path) => write!(
                f,
                "'{}' is outside the sparse checkout or marked skip-worktree",
                show(path)
            ),
            Self::AssumeUnchanged(path) => write!(
                f,
                "'{}' is marked assume-unchanged; refusing to stage it",
                show(path)
            ),
            Self::Conversion { path, reason } => write!(
                f,
                "'{}' requires {reason}, which rgit does not perform",
                show(path)
            ),
            Self::Spelling(path) => write!(
                f,
                "'{}' differs only in case or Unicode normalization from an existing path",
                show(path)
            ),
            Self::ChangedWhileReading(path) => {
                write!(f, "'{}' changed while being added", show(path))
            }
            Self::IndexChanged => write!(f, "the index was changed concurrently"),
        }
    }
}

impl std::error::Error for AddRefusal {}

fn refuse(refusal: AddRefusal) -> Error {
    Error::Other(Box::new(refusal))
}

#[derive(Clone, Copy)]
struct AddConfig {
    sharing: Option<super::sharing::Sharing>,
    intent_to_add: bool,
    /// `core.symlinks=false` (the C Git default on Windows) only matters for
    /// tracked links represented by plain files containing the target text.
    symlinks: bool,
    filemode: bool,
    ignorecase: bool,
    precompose: bool,
    conversion: ConversionConfig,
    resolve_conflicts: bool,
    tracked_only: bool,
    force: bool,
    renormalize: bool,
    chmod: Option<bool>,
    resolved: bool,
    ignore_errors: bool,
    sparse: bool,
}

#[derive(Clone, Copy, Default)]
struct Tracked {
    stage0: Option<usize>,
    conflicted: bool,
}

/// Stage-zero entries already form a sorted, unique lookup table. Only
/// conflicts and commit -a's additional parent paths need a merged table.
enum TrackedIndex<'a> {
    Direct(&'a [StoredEntry]),
    Slab(&'a IndexView),
    Merged(Vec<(&'a [u8], Tracked)>),
}

impl<'a> TrackedIndex<'a> {
    fn new(entries: &'a [StoredEntry], parent: &'a [crate::IndexEntry]) -> Self {
        if parent.is_empty() && entries.iter().all(|entry| entry.stage == 0) {
            return Self::Direct(entries);
        }
        let mut tracked = BTreeMap::<&[u8], Tracked>::new();
        for (position, entry) in entries.iter().enumerate() {
            let slot = tracked.entry(&entry.path).or_default();
            if entry.stage == 0 {
                slot.stage0 = Some(position);
            } else {
                slot.conflicted = true;
            }
        }
        for row in parent {
            tracked.entry(&row.path).or_default();
        }
        crate::store::count_work(|w| w.add_merged_rows += tracked.len());
        Self::Merged(tracked.into_iter().collect())
    }

    fn len(&self) -> usize {
        match self {
            Self::Direct(rows) => rows.len(),
            Self::Slab(view) => view.len(),
            Self::Merged(rows) => rows.len(),
        }
    }

    fn at(&self, i: usize) -> (&'a [u8], Tracked) {
        match self {
            Self::Direct(rows) => (
                &rows[i].path,
                Tracked {
                    stage0: Some(i),
                    conflicted: false,
                },
            ),
            Self::Slab(view) => (
                view.path(i),
                Tracked {
                    stage0: Some(i),
                    conflicted: false,
                },
            ),
            Self::Merged(rows) => rows[i],
        }
    }

    fn entry(&self, state: &'a IndexState, position: usize) -> Option<EntryRef<'a>> {
        match self {
            Self::Slab(view) => view.get(position),
            _ => state.entries.get(position).map(stat_row),
        }
    }

    fn rows(&self, state: &'a IndexState) -> impl Iterator<Item = EntryRef<'a>> + '_ {
        let len = match self {
            Self::Slab(view) => view.len(),
            _ => state.entries.len(),
        };
        (0..len).filter_map(move |position| self.entry(state, position))
    }

    fn starting_at(&self, path: &[u8]) -> impl ExactSizeIterator<Item = (&'a [u8], Tracked)> + '_ {
        let start = match self {
            Self::Slab(view) => view.lower_bound(path),
            Self::Direct(rows) => rows.partition_point(|row| row.path.as_slice() < path),
            Self::Merged(rows) => rows.partition_point(|row| row.0 < path),
        };
        (start..self.len()).map(|i| self.at(i))
    }

    fn get_key_value(&self, path: &[u8]) -> Option<(&'a [u8], Tracked)> {
        self.starting_at(path).next().filter(|row| row.0 == path)
    }

    fn get(&self, path: &[u8]) -> Option<Tracked> {
        self.get_key_value(path).map(|row| row.1)
    }

    fn contains_key(&self, path: &[u8]) -> bool {
        self.get(path).is_some()
    }
}

enum Change {
    Stage {
        mode: u32,
        id: ObjectId,
        stat: Stat,
        symlink: bool,
        conversion: Conversion,
        keep_crlf: bool,
        filtered: Option<FilteredBlob>,
        cached: Option<Vec<u8>>,
        stream: bool,
        needs_blob: bool,
    },
    /// Tracked stage-0 entry whose OID and mode are unchanged; only its cached
    /// index stat fields need refreshing (never installs or syncs a blob).
    RefreshStat {
        stat: Stat,
    },
    Remove,
}

/// An ordinary add borrows its rows directly from the validated view.
/// Other operations own the rows and retain the original bytes separately.
struct AddIndex {
    state: IndexState,
    slab: Option<IndexView>,
    snapshot: Option<Vec<u8>>,
    policy_uses_snapshot: bool,
}

/// Everything decided in preflight, ready to publish.
pub(super) struct Prepared {
    pub(super) snapshot: Option<Vec<u8>>,
    policy_uses_snapshot: bool,
    dirty_rows: Option<Vec<usize>>,
    slab_image: Option<AddImage>,
    pub(super) state: IndexState,
    /// Blobs to make durable before the index names them.
    pub(super) blobs: Vec<StagedBlob>,
    outcome: AddOutcome,
    pub(super) changed: bool,
}

pub(super) struct StagedBlob {
    path: Vec<u8>,
    pub(super) id: ObjectId,
    symlink: bool,
    conversion: Conversion,
    keep_crlf: bool,
    filtered: Option<FilteredBlob>,
    cached: Option<Vec<u8>>,
    stream: bool,
}

struct FilteredBlob {
    input: ObjectId,
    output: Vec<u8>,
}

impl StagedBlob {
    fn changed(&self) -> Error {
        refuse(AddRefusal::ChangedWhileReading(self.path.clone()))
    }

    fn read(
        &self,
        worktree: &Anchor,
        hash: crate::store::HashKind,
    ) -> Result<std::borrow::Cow<'_, [u8]>, Error> {
        let (data, _, _) = read_worktree(worktree, &self.path, self.symlink)?;
        if let Some(filtered) = &self.filtered {
            if super::hash_object(hash, ObjectKind::Blob, &data)? != filtered.input {
                return Err(self.changed());
            }
            return Ok(std::borrow::Cow::Borrowed(&filtered.output));
        }
        let decoded = self.conversion.encoding.decode(data)?;
        Ok(std::borrow::Cow::Owned(
            self.conversion.clean(decoded, self.keep_crlf, false)?.0,
        ))
    }
}

impl Repository {
    pub(crate) fn big_file_threshold(&self) -> Result<usize, Error> {
        match self.config_value("core.bigfilethreshold") {
            None => Ok(crate::diff_options::ContentDiff::default().big_file_threshold),
            Some(value) => crate::store::config_query::parse_integer(value)
                .ok()
                .and_then(|n| usize::try_from(n).ok())
                .ok_or(Error::UnsupportedCapability("core.bigFileThreshold")),
        }
    }

    /// Stage worktree-relative literal paths (files or directories; `.` is the
    /// whole worktree). Blobs are stored durably first, then the complete new
    /// index is written through `index.lock` and renamed into place.
    ///
    /// Untracked ignored files inside a named directory are skipped; naming
    /// an untracked ignored path is refused. Tracked paths missing from the
    /// worktree are removed from the index. Unsupported capabilities are
    /// refused before any object or index write.
    ///
    /// An error after `index.lock` was renamed into place is returned as
    /// [`LockPublishedUnsyncedError`](super::LockPublishedUnsyncedError) (the
    /// new index was written; its durability is unknown) or
    /// [`LockPublishedUnreachableError`](super::LockPublishedUnreachableError)
    /// (the new index was written inside the original `.git` directory, which
    /// may no longer be reachable at that name). Neither means "unchanged",
    /// and neither is retried.
    pub fn add(&self, paths: &[&BStr]) -> Result<AddOutcome, Error> {
        self.add_with_options(paths, AddOptions::default())
    }

    pub fn add_with_options(
        &self,
        paths: &[&BStr],
        options: AddOptions,
    ) -> Result<AddOutcome, Error> {
        self.add_or_preview(paths, options, false)
    }

    /// Run the same expansion and content checks without installing blobs or publishing the index.
    pub fn preview_add(&self, paths: &[&BStr], options: AddOptions) -> Result<AddOutcome, Error> {
        self.add_or_preview(paths, options, true)
    }

    fn add_or_preview(
        &self,
        paths: &[&BStr],
        options: AddOptions,
        dry_run: bool,
    ) -> Result<AddOutcome, Error> {
        let _fsync = self.enter_fsync_policy()?;
        if self.work_dir().is_none() {
            return Err(Error::UnsupportedCapability("add in a bare repository"));
        }
        let mut config = self.add_preflight_config()?;
        let raw: Vec<Vec<u8>> = paths.iter().map(|path| path.to_vec()).collect();
        // Literal paths keep the strict per-path expansion; glob and magic
        // items expand from their literal directory and filter by the set.
        let filter = if raw.iter().any(|path| needs_pathspec_engine(path)) {
            Some(Pathspecs::with_attributes(&self.inner, &raw)?)
        } else {
            None
        };
        let mut pathspecs = Vec::with_capacity(paths.len());
        let mut lenient = Vec::with_capacity(paths.len());
        if let Some(filter) = &filter {
            for item in filter
                .items()
                .iter()
                .filter(|item| !item.magic.exclude && !item.is_unmatchable())
            {
                if item.is_plain() && !item.has_wildcards() {
                    pathspecs.push(normalize_pathspec(BStr::new(&item.canonical()))?);
                    lenient.push(false);
                } else {
                    pathspecs.push(walk_base(item));
                    lenient.push(true);
                }
            }
        } else {
            for path in paths {
                pathspecs.push(normalize_pathspec(path)?);
                lenient.push(false);
            }
        }
        let update = options.update || options.renormalize || options.resolved;
        if pathspecs.is_empty() {
            if options.all || options.update || options.resolved {
                pathspecs.push(Vec::new());
                lenient.push(false);
            } else {
                return Ok(AddOutcome::default());
            }
        }
        config.tracked_only = update;
        config.force = options.force;
        config.intent_to_add = options.intent_to_add;
        config.renormalize = options.renormalize;
        config.chmod = options.chmod;
        config.resolved = options.resolved;
        config.ignore_errors = options.ignore_errors;
        config.sparse = options.sparse;
        // Every root is opened before the first mutation; all worktree, Git
        // directory and object access below is relative to these handles.
        let worktree = self.worktree_anchor()?;
        let git = self.git_dir_anchor()?;
        let common = self.common_anchor()?;
        let anchors = AddAnchors {
            worktree: &worktree,
            git: &git,
            common: &common,
        };
        super::object::check_object_store(anchors.common)?;
        config.resolve_conflicts = super::am::resolving(self, anchors.git)?
            || super::merge::can_stage_resolution(self, anchors.git)?
            || options.resolve_unmerged
            || options.resolved;
        let sparse = super::sparse_checkout::SparseWorking::open(self, &git)?;
        let selection = AddSelection {
            paths: &pathspecs,
            lenient: &lenient,
            filter: filter.as_ref(),
            parent: &[],
        };
        if dry_run {
            return self
                .prepare_add(&anchors, &selection, config, sparse.as_ref(), false)?
                .map(|prepared| prepared.outcome)
                .ok_or_else(|| refuse(AddRefusal::IndexChanged));
        }
        for _ in 0..2 {
            if let Some(outcome) =
                self.add_attempt(&anchors, &selection, config, sparse.as_ref())?
            {
                return Ok(outcome);
            }
        }
        Err(refuse(AddRefusal::IndexChanged))
    }

    pub(super) fn prepare_commit_all(
        &self,
        anchors: &super::refs::RefAnchors,
        worktree: &Anchor,
        filter: Option<&Pathspecs<'_>>,
        parent: &[crate::IndexEntry],
    ) -> Result<Prepared, Error> {
        let mut config = self.add_preflight_config()?;
        config.tracked_only = true;
        let sparse = super::sparse_checkout::SparseWorking::open(self, &anchors.git)?;
        self.prepare_add(
            &AddAnchors {
                worktree,
                git: &anchors.git,
                common: &anchors.common,
            },
            &AddSelection {
                paths: &[Vec::new()],
                lenient: &[false],
                filter,
                parent,
            },
            config,
            sparse.as_ref(),
            true,
        )?
        .ok_or_else(|| refuse(AddRefusal::IndexChanged))
    }

    pub(super) fn install_commit_all_blobs(
        &self,
        anchors: &super::refs::RefAnchors,
        worktree: &Anchor,
        prepared: &Prepared,
    ) -> Result<(), Error> {
        let mut seen = HashSet::new();
        let mut loose_blobs = Vec::new();
        let mut large_blobs = Vec::new();
        let mut reader = super::object::WriteReader::default();
        for blob in &prepared.blobs {
            if seen.insert(blob.id) {
                if blob.stream {
                    if !self.object_is_durable(&mut reader, &anchors.common, &blob.id)? {
                        large_blobs.push(blob);
                    }
                } else {
                    loose_blobs.push(blob);
                }
            }
        }
        let sharing = super::sharing::Sharing::configured(&self.inner)?;
        install_loose_batch(
            &anchors.common,
            worktree,
            prepared.state.hash,
            &loose_blobs,
            false,
            sharing,
        )?;
        large::install(&anchors.common, worktree, &large_blobs)
    }

    fn add_preflight_config(&self) -> Result<AddConfig, Error> {
        self.inspection_execution_policy()?;
        let flag = |key: &str, default: bool| -> Result<bool, Error> {
            Ok(self.config_bool(key)?.unwrap_or(default))
        };
        Ok(AddConfig {
            sharing: super::sharing::Sharing::configured(&self.inner)?,
            symlinks: flag("core.symlinks", true)?,
            filemode: flag("core.fileMode", true)?,
            ignorecase: flag("core.ignoreCase", false)?,
            precompose: flag("core.precomposeUnicode", false)?,
            conversion: ConversionConfig::read(&self.inner)?,
            intent_to_add: false,
            resolve_conflicts: false,
            tracked_only: false,
            force: false,
            renormalize: false,
            chmod: None,
            resolved: false,
            ignore_errors: false,
            sparse: false,
        })
    }

    /// One complete attempt; `Ok(None)` means the index changed between the
    /// preflight snapshot and taking the lock.
    fn add_attempt(
        &self,
        anchors: &AddAnchors,
        selection: &AddSelection<'_, '_>,
        config: AddConfig,
        sparse: Option<&super::sparse_checkout::SparseWorking<'_>>,
    ) -> Result<Option<AddOutcome>, Error> {
        use rgit_kernel::write_plan::{self, Effect, ObjectAction, Publication, Target};

        let Some(mut prepared) = self.prepare_add(anchors, selection, config, sparse, true)? else {
            return Ok(None);
        };
        let hash = prepared.state.hash;
        // The view already authenticated the index trailer. Use that ID
        // for the plan, retaining the full locked byte comparison even when
        // the trailer was omitted and a digest must be computed here.
        let snapshot_digest = match &prepared.snapshot {
            Some(bytes) => {
                let (_, stored) = rgit_kernel::index::split_checksum(bytes, hash)?;
                Some(if stored.as_bytes().iter().all(|&byte| byte == 0) {
                    crate::inspection::hash_bytes(hash, bytes)?.oid()
                } else {
                    stored
                })
            }
            None => None,
        };
        let mut actions = Vec::new();
        let mut paths = BTreeMap::new();
        for blob in &prepared.blobs {
            let oid = blob.id.oid();
            if paths.insert(oid, blob).is_none() {
                actions.push(ObjectAction::Install(oid));
            }
        }
        let effects = write_plan::plan(
            true,
            hash,
            &actions,
            Publication::Index {
                expected: snapshot_digest,
            },
        )?;
        let mut packed = false;
        let mut loose_installed = false;
        let mut contents = None;
        let mut lock = None;
        let invalid_plan = || Error::from(rgit_kernel::KernelError::InvalidWritePlan);
        for effect in effects {
            match effect {
                Effect::Preflight => {
                    if prepared.changed {
                        use crate::index_ext::policy::{self, IndexPolicy};
                        if let Some(image) = prepared.slab_image.take() {
                            contents = Some(image);
                            continue;
                        }
                        let policy = IndexPolicy::read(&self.inner)?;
                        let snapshot = prepared.snapshot.as_deref();
                        let edits = if !prepared.policy_uses_snapshot && policy.keeps_plain_image()
                        {
                            snapshot.and_then(|bytes| {
                                plain_index_edits(
                                    &prepared.state,
                                    bytes,
                                    prepared.dirty_rows.as_deref()?,
                                )
                            })
                        } else {
                            None
                        };
                        contents = Some(match edits {
                            Some(edits) => AddImage::Edits(edits),
                            None => {
                                let encoded = if let Some(sparse_ref) =
                                    sparse.filter(|s| s.is_sparse_index())
                                    && prepared.state.resolve_undo.is_empty()
                                    && !prepared.state.entries.iter().any(|e| e.stage != 0)
                                {
                                    sparse_ref.encode_stored_index_at(
                                        anchors.common,
                                        hash,
                                        prepared.state.version,
                                        prepared.state.entries.clone(),
                                        &[],
                                    )?
                                } else {
                                    encode_add_index(&prepared.state)?
                                };
                                AddImage::Full(policy::finish(
                                    anchors.git,
                                    hash,
                                    &policy,
                                    snapshot.filter(|_| prepared.policy_uses_snapshot),
                                    encoded,
                                )?)
                            }
                        });
                    }
                }
                Effect::InstallObject(oid) => {
                    let blob = paths.get(&oid).ok_or_else(invalid_plan)?;
                    if blob.stream {
                        // Coalesce all missing large blobs in one self-contained pack.
                        if !packed {
                            let mut large_blobs = Vec::new();
                            let mut reader = super::object::WriteReader::default();
                            for &candidate in paths.values() {
                                if candidate.stream
                                    && !self.object_is_durable(
                                        &mut reader,
                                        anchors.common,
                                        &candidate.id,
                                    )?
                                {
                                    large_blobs.push(candidate);
                                }
                            }
                            large::install(anchors.common, anchors.worktree, &large_blobs)?;
                            packed = true;
                        }
                        continue;
                    }
                    // Coalesce all loose blobs in one batched publication with
                    // deduplicated directory syncs and bounded parallel barriers.
                    if !loose_installed {
                        let loose_blobs: Vec<&StagedBlob> = paths
                            .values()
                            .copied()
                            .filter(|candidate| !candidate.stream)
                            .collect();
                        install_loose_batch(
                            anchors.common,
                            anchors.worktree,
                            hash,
                            &loose_blobs,
                            config.intent_to_add,
                            config.sharing,
                        )?;
                        loose_installed = true;
                    }
                }
                Effect::RequireDurableObject(_) => {
                    // Installation or the already-present check above
                    // synced the loose object and its fan-out directory.
                }
                Effect::AcquireTargetLock(Target::Index) => {
                    super::failpoint("add.objects-written")?;
                    lock = Some(super::LockFile::acquire_shared(
                        anchors.git,
                        b"index",
                        config.sharing,
                        crate::fsx::FsyncComponent::Index,
                    )?);
                }
                Effect::CompareUnderLock {
                    target: Target::Index,
                    expected,
                } => {
                    // The plan names the digest of this exact snapshot. Compare
                    // every byte under lock without allocating a third image.
                    if expected != snapshot_digest
                        || !matches_index_snapshot(anchors.git, prepared.snapshot.as_deref())?
                    {
                        return Ok(None);
                    }
                    if !prepared.changed {
                        return Ok(Some(prepared.outcome));
                    }
                }
                Effect::WriteAndSyncLock {
                    target: Target::Index,
                    ..
                } => {
                    let lock = lock.as_mut().ok_or_else(invalid_plan)?;
                    let image = match contents.take().ok_or_else(invalid_plan)? {
                        AddImage::Full(image) => image,
                        AddImage::Edits(edits) => {
                            // Only now may the compared snapshot become the output buffer.
                            let mut image = prepared.snapshot.take().ok_or_else(invalid_plan)?;
                            edits.apply(&mut image);
                            image
                        }
                    };
                    lock.write_all(&image)?;
                    lock.sync_content()?;
                    super::failpoint("add.index-locked")?;
                }
                Effect::ConfirmLockOwnership(Target::Index) => {
                    lock.as_ref()
                        .ok_or_else(invalid_plan)?
                        .confirm_ownership()?;
                }
                Effect::RenameOwnedLock(Target::Index) => {
                    lock.take().ok_or_else(invalid_plan)?.publish_synced()?;
                }
                Effect::SyncTargetDirectory(Target::Index) => {
                    // The lock performs directory sync as part of publication.
                }
                Effect::AcquireHeadLock
                | Effect::ReadHeadTarget { .. }
                | Effect::AcquireTargetLock(_)
                | Effect::CompareUnderLock { .. }
                | Effect::WriteAndSyncLock { .. }
                | Effect::ConfirmLockOwnership(_)
                | Effect::AppendAndSyncReflog { .. }
                | Effect::AppendAndSyncHeadReflogIfMatched { .. }
                | Effect::RenameOwnedLock(_)
                | Effect::SyncTargetDirectory(_)
                | Effect::ReleaseHeadLock => return Err(invalid_plan()),
            }
        }
        Ok(Some(prepared.outcome))
    }

    /// The slab reader validates the image without first allocating an
    /// intermediate kernel entry for each path. Split/sparse indexes still
    /// require the full reader. Only link and UNTR need the prior image in
    /// index extension policy. The CAS always retains the complete image.
    fn add_index(&self, git: &Anchor, compact: bool) -> Result<AddIndex, Error> {
        use crate::store::index::{Decoded, IndexView};
        let hash = self.object_hash();
        let Some((bytes, modified)) = read_index_bytes(git)? else {
            return Ok(AddIndex {
                state: self.decode_read_index(None)?,
                snapshot: None,
                slab: None,
                policy_uses_snapshot: false,
            });
        };
        let view = match IndexView::read(bytes, hash, modified)? {
            Decoded::Sparse(bytes) => {
                return Ok(AddIndex {
                    state: self.decode_index(&bytes, modified)?,
                    snapshot: Some(bytes),
                    slab: None,
                    policy_uses_snapshot: true,
                });
            }
            Decoded::View(view) => view,
        };
        let extensions = crate::index_ext::extensions(view.extension_bytes())?;
        let untracked = extensions.iter().any(|(tag, _)| tag == b"UNTR");
        let extensions_have_tree = extensions.iter().any(|(tag, _)| tag == b"TREE");
        let borrowed = compact
            && !untracked
            && !extensions.iter().any(|(tag, _)| tag == b"REUC")
            && view.image().starts_with(b"DIRC\0\0\0\x02")
            && self.index_write_version(Some(view.image()))? == 2
            && (0..view.len()).all(|i| view.plain(i))
            && crate::index_ext::policy::IndexPolicy::read(&self.inner)?.keeps_plain_image();
        let entries = if borrowed {
            Vec::new()
        } else {
            view.iter().map(|row| row.to_stored()).collect::<Vec<_>>()
        };
        let state = IndexState {
            hash,
            modified,
            version: 2, // Replaced from config and the snapshot before staging.
            fsmonitor: None,
            resolve_undo: crate::inspection::ResolveUndo::decode(
                view.extension_bytes(),
                hash,
                &entries,
            )?,
            // The slab writer retains the actual directory hierarchy.
            // The owned writer compares the two images at policy::finish.
            cache_tree: Vec::new(),
            entries,
        };
        let (slab, snapshot) = if borrowed {
            (Some(view), None)
        } else {
            (None, Some(view.into_image()))
        };
        Ok(AddIndex {
            state,
            slab,
            snapshot,
            policy_uses_snapshot: untracked || !borrowed && extensions_have_tree,
        })
    }

    fn prepare_add(
        &self,
        anchors: &AddAnchors,
        selection: &AddSelection<'_, '_>,
        config: AddConfig,
        sparse: Option<&super::sparse_checkout::SparseWorking<'_>>,
        cache_blobs: bool,
    ) -> Result<Option<Prepared>, Error> {
        let pathspecs = selection.paths;
        let wt = anchors.worktree;
        // Decode exactly the bytes read through the Git directory anchor;
        // the index is never opened by path (a FIFO swapped in cannot block).
        let AddIndex {
            mut state,
            snapshot,
            slab,
            policy_uses_snapshot,
        } = self.add_index(anchors.git, !config.tracked_only && !config.intent_to_add)?;
        state.version = self.index_write_version(
            snapshot
                .as_deref()
                .or_else(|| slab.as_ref().map(IndexView::image)),
        )?;
        // Like C Git, info/ is read from the common directory only. A
        // symlinked or special info/ is refused rather than read through
        // (or silently treated as absent).
        let (info_exclude, info_attributes) = read_info_metadata(anchors.common)?;

        let tracked = match &slab {
            Some(view) => TrackedIndex::Slab(view),
            None => TrackedIndex::new(&state.entries, selection.parent),
        };
        // Snapshot every metadata file a lookup can consult before use.
        let mut metadata = MetadataSnapshot::new(config.ignorecase, info_exclude, info_attributes);
        for path in pathspecs {
            for ancestor in super::branch::parents(path) {
                if tracked
                    .get(ancestor)
                    .and_then(|slot| slot.stage0)
                    .is_some_and(|i| {
                        tracked
                            .entry(&state, i)
                            .is_some_and(|entry| entry.mode == crate::submodule::GITLINK)
                    })
                {
                    return Err(refuse(AddRefusal::InsideSubmodule(
                        path.clone(),
                        ancestor.to_vec(),
                    )));
                }
            }
        }
        let need_ignore = !config.tracked_only || selection.lenient.iter().any(|&flag| flag);
        let stat_policy = crate::status::StatPolicy::read_with_modes(
            self,
            state.modified,
            config.filemode,
            config.symlinks,
        )?;
        #[cfg(target_os = "macos")]
        let mut preloaded = (tracked.len() >= PARALLEL_ADD_THRESHOLD
            && matches!(pathspecs, [root] if root.is_empty())
            && !config.tracked_only
            && !super::object::failpoint_active()
            && !config.intent_to_add
            && !config.renormalize
            && !config.resolved
            && config.chmod.is_none())
        .then(|| crate::status::apfs::Inspection::new(self, wt, anchors.git, state.modified));
        #[cfg(target_os = "macos")]
        let clean = if preloaded.is_some() && slab.is_some() {
            (0..tracked.len())
                .map(|_| std::sync::atomic::AtomicBool::new(false))
                .collect::<Vec<_>>()
        } else {
            Vec::new()
        };
        #[cfg(target_os = "linux")]
        let clean = if tracked.len() >= PARALLEL_ADD_THRESHOLD
            && matches!(pathspecs, [root] if root.is_empty())
            && slab.is_some()
            && !config.tracked_only
            && !super::object::failpoint_active()
            && !config.intent_to_add
            && !config.renormalize
            && !config.resolved
            && config.chmod.is_none()
        {
            (0..tracked.len())
                .map(|_| std::sync::atomic::AtomicBool::new(false))
                .collect::<Vec<_>>()
        } else {
            Vec::new()
        };
        let listings = metadata.prescan(
            wt,
            pathspecs,
            &tracked,
            config.tracked_only,
            need_ignore,
            #[cfg(target_os = "macos")]
            preloaded.as_mut().map(|inspection| StageScan {
                inspection,
                policy: &stat_policy,
                clean: &clean,
            }),
            #[cfg(target_os = "linux")]
            (!clean.is_empty()).then_some((&stat_policy, clean.as_slice())),
        )?;

        // Expand pathspecs into tracked paths to refresh and new paths.
        let mut selected = Vec::new();
        let mut fresh: BTreeSet<Vec<u8>> = BTreeSet::new();
        let mut expander = Expander {
            listings,
            snapshot: &metadata,
            wt,
            state: &state,
            tracked: &tracked,
            tracked_bloom: None,
            config,
            sparse: sparse
                .map(super::sparse_checkout::SparseWorking::rules)
                .transpose()?,
            selected: &mut selected,
            fresh: &mut fresh,
            filter: selection.filter,
        };
        for (spec, lenient) in pathspecs.iter().zip(selection.lenient) {
            expander.expand(spec, *lenient)?;
        }
        drop(expander);
        if pathspecs.len() > 1 {
            selected.sort_unstable();
            selected.dedup();
        }
        if let Some(filter) = selection.filter {
            let mut hits = vec![false; filter.items().len()];
            for path in selected
                .iter()
                .copied()
                .chain(fresh.iter().map(Vec::as_slice))
            {
                filter.matches_marking(path, &mut hits)?;
            }
            if let Some(item) = filter.first_unmatched(&hits) {
                return Err(refuse(AddRefusal::PathspecNoMatch(item.canonical())));
            }
        }

        let mut reader = super::object::WriteReader::default();
        // Only directories in the metadata snapshot can contribute an
        // indexed attribute fallback. Avoid scanning unrelated rows for
        // literal pathspecs and keep index order for error reporting.
        let mut attributes: Vec<_> = if metadata.scanned.len() < tracked.len() / 8 {
            metadata
                .scanned
                .iter()
                .filter_map(|dir| {
                    let slot = tracked.get(&join(dir, b".gitattributes"))?;
                    tracked.entry(&state, slot.stage0?)
                })
                .collect()
        } else {
            tracked
                .rows(&state)
                .filter(|entry| {
                    let (dir, name) = split_parent_leaf(entry.path);
                    name == b".gitattributes" && metadata.scanned.contains(dir)
                })
                .collect()
        };
        attributes.sort_unstable_by_key(|entry| entry.path);
        for entry in attributes {
            if entry.stage == 0
                && !entry.intent_to_add
                && entry.mode & 0o170000 == 0o100000
                && metadata.bytes(entry.path).is_none()
                && crate::status::tracked_parents(wt, entry.path, |_| Ok(()))?
            {
                let object = reader.read(anchors.common, entry.id)?;
                if object.kind != rgit_kernel::oid::ObjectKind::Blob {
                    return Err(crate::inspection::store_corrupt(
                        "index attribute object is not a blob",
                    ));
                }
                if object.data.len() as u64 > METADATA_LIMIT {
                    return Err(Error::UnsupportedCapability("oversized indexed attributes"));
                }
                metadata.insert(entry.path.to_vec(), object.data);
            }
        }

        // Read, check and hash everything that will be staged.
        let mut outcome = AddOutcome::default();
        let mut changes: BTreeMap<Vec<u8>, Change> = BTreeMap::new();
        let mut proven = Vec::new();
        let big_file_threshold = self.big_file_threshold()?;
        let total_candidates = selected.len() + fresh.len();
        crate::store::count_work(|work| work.add_candidates += total_candidates);
        // The CLI installs a thread-local launcher even when the complete
        // configuration (including command overrides) defines no drivers.
        // A named filter is then a pass-through. Actual drivers, including
        // required filters, must remain on the launcher's thread.
        let no_drivers = total_candidates >= PARALLEL_ADD_THRESHOLD
            && crate::filter::enabled()
            && !crate::filter::checkout_config(&self.inner)?
                .entries()
                .iter()
                .any(|entry| entry.section.as_ref() == b"filter");
        #[cfg(any(target_os = "macos", target_os = "linux"))]
        let fast_skip_clean = !clean.is_empty()
            && !config.intent_to_add
            && !config.renormalize
            && !config.resolved
            && config.chmod.is_none()
            && metadata.stat_clean_skips_attributes(no_drivers);
        #[cfg(any(target_os = "macos", target_os = "linux"))]
        let candidates: Vec<(&[u8], bool)> = if fast_skip_clean {
            let mut next_row = 0usize;
            let mut out = Vec::with_capacity(fresh.len());
            for &path in &selected {
                let slot = if !matches!(tracked, TrackedIndex::Merged(_))
                    && next_row < tracked.len()
                    && tracked.at(next_row).0 == path
                {
                    Some(tracked.at(next_row).1)
                } else {
                    tracked.get(path)
                };
                if let Some(s) = slot
                    && let Some(pos) = s.stage0
                {
                    next_row = pos + 1;
                    if !s.conflicted && clean.get(pos).is_some_and(|f| f.load(Ordering::Relaxed)) {
                        continue;
                    }
                } else {
                    next_row = 0;
                }
                out.push((path, true));
            }
            out.extend(fresh.iter().map(|path| (path.as_slice(), false)));
            out
        } else {
            selected
                .iter()
                .map(|&path| (path, true))
                .chain(fresh.iter().map(|path| (path.as_slice(), false)))
                .collect()
        };
        #[cfg(not(any(target_os = "macos", target_os = "linux")))]
        let candidates: Vec<(&[u8], bool)> = selected
            .iter()
            .map(|&path| (path, true))
            .chain(fresh.iter().map(|path| (path.as_slice(), false)))
            .collect();
        #[cfg(target_os = "macos")]
        let needs_preload = preloaded.is_none();
        let mut verify_ctx = VerifyContext {
            cache_limit: TOTAL_BLOB_CACHE_LIMIT,
            no_drivers,
            repo: self,
            anchors,
            state: &state,
            tracked: &tracked,
            metadata: &metadata,
            config,
            big_file_threshold,
            cache_blobs,
            stat_policy,
            #[cfg(target_os = "macos")]
            apfs_guard: std::sync::RwLock::new(preloaded),
            #[cfg(any(target_os = "macos", target_os = "linux"))]
            clean: &clean,
        };
        let failpoint_active = super::object::failpoint_active();
        let allow_parallel = candidates.len() >= PARALLEL_ADD_THRESHOLD
            && !failpoint_active
            && !config.intent_to_add
            && (!crate::filter::enabled() || no_drivers);
        let workers = if allow_parallel {
            std::thread::available_parallelism()
                .map_or(1, std::num::NonZeroUsize::get)
                .min(if candidates.len() >= 8192 && tracked.len() >= 8192 {
                    12
                } else {
                    PARALLEL_ADD_MAX_WORKERS
                })
        } else {
            1
        };
        // Stat collection does not invoke drivers. Even when a configured
        // driver keeps verification serial, batch the anchored observations.
        #[cfg(target_os = "macos")]
        if needs_preload
            && candidates.len() >= PARALLEL_ADD_THRESHOLD
            && !failpoint_active
            && !config.intent_to_add
            && !config.renormalize
            && !config.resolved
            && config.chmod.is_none()
        {
            let stat_workers = std::thread::available_parallelism().map_or(1, |n| n.get().min(12));
            let mut inspection =
                crate::status::apfs::Inspection::new(self, wt, anchors.git, state.modified);
            inspection.preload(
                tracked
                    .rows(&state)
                    .filter(|entry| {
                        verify_ctx.stat_policy.candidate(entry)
                            && (matches!(pathspecs, [root] if root.is_empty())
                                || selected.binary_search(&entry.path).is_ok())
                    })
                    .map(|entry| split_parent_leaf(entry.path).0),
                stat_workers,
            );
            *verify_ctx
                .apfs_guard
                .write()
                .unwrap_or_else(|e| e.into_inner()) = Some(inspection);
        }
        if workers > 1 {
            let chunks = partition_by_directory(&candidates, workers);
            if chunks.len() > 1 {
                // Bound retained payloads across workers, even before join.
                verify_ctx.cache_limit = TOTAL_BLOB_CACHE_LIMIT / chunks.len();
                observe_io("add-parallel-workers", chunks.len());
                let earliest_err = AtomicUsize::new(usize::MAX);
                let io_scope = crate::fsx::current_io_scope();
                let outputs: Vec<Result<WorkerOutput, Error>> = std::thread::scope(|scope| {
                    let mut handles = Vec::with_capacity(chunks.len() - 1);
                    for (chunk_idx, chunk) in chunks.iter().enumerate().skip(1) {
                        let scope_clone = io_scope.clone();
                        let earliest_ref = &earliest_err;
                        let ctx_ref = &verify_ctx;
                        handles.push(scope.spawn(move || {
                            let _io_guard = crate::fsx::enter_io_scope(scope_clone);
                            let res = verify_candidates_chunk(
                                ctx_ref,
                                chunk,
                                Some((chunk_idx, earliest_ref)),
                            );
                            if res.is_err() {
                                earliest_ref.fetch_min(chunk_idx, Ordering::Relaxed);
                            }
                            res
                        }));
                    }
                    let first =
                        verify_candidates_chunk(&verify_ctx, chunks[0], Some((0, &earliest_err)));
                    if first.is_err() {
                        earliest_err.fetch_min(0, Ordering::Relaxed);
                    }
                    let mut results = Vec::with_capacity(chunks.len());
                    results.push(first);
                    for handle in handles {
                        match handle.join() {
                            Ok(res) => results.push(res),
                            Err(_) => results.push(Err(Error::UnsupportedCapability(
                                "add verification worker panicked",
                            ))),
                        }
                    }
                    results
                });
                let mut filter_bytes = 0usize;
                for result in outputs {
                    let worker = result?;
                    filter_bytes = filter_bytes.saturating_add(worker.filter_bytes);
                    if filter_bytes > crate::filter::OUTPUT_LIMIT {
                        return Err(Error::UnsupportedCapability(
                            "staged filter output exceeds byte limit",
                        ));
                    }
                    outcome.embedded.extend(worker.embedded);
                    outcome.skipped.extend(worker.skipped);
                    outcome.warnings.extend(worker.warnings);
                    changes.extend(worker.changes);
                    proven.extend(worker.proven);
                }
            } else {
                let worker = verify_candidates_chunk(&verify_ctx, &candidates, None)?;
                outcome.embedded = worker.embedded;
                outcome.skipped = worker.skipped;
                outcome.warnings = worker.warnings;
                proven = worker.proven;
                for (path, change) in worker.changes {
                    changes.insert(path, change);
                }
            }
        } else {
            let worker = verify_candidates_chunk(&verify_ctx, &candidates, None)?;
            outcome.embedded = worker.embedded;
            outcome.skipped = worker.skipped;
            outcome.warnings = worker.warnings;
            proven = worker.proven;
            for (path, change) in worker.changes {
                changes.insert(path, change);
            }
        }

        // Release the APFS batches and path selections before building
        // spelling and publication tables for the changed rows.
        #[cfg(target_os = "macos")]
        drop(verify_ctx.apfs_guard);
        drop(candidates);
        drop(selected);
        drop(fresh);
        drop(metadata);

        // Directory/file replacement, as `git add` does with OK_TO_REPLACE.
        let staged_paths: Vec<Vec<u8>> = changes
            .iter()
            .filter(|(_, change)| tracked.len() != 0 && matches!(change, Change::Stage { .. }))
            .map(|(path, _)| path.clone())
            .collect();
        for path in &staged_paths {
            let mut displaced = Vec::new();
            for (offset, byte) in path.iter().enumerate() {
                if *byte == b'/' {
                    displaced.push(path[..offset].to_vec());
                }
            }
            let mut prefix = path.clone();
            prefix.push(b'/');
            displaced.extend(
                tracked
                    .starting_at(&prefix)
                    .take_while(|(candidate, _)| candidate.starts_with(&prefix))
                    .map(|(candidate, _)| candidate.to_vec()),
            );
            for victim in displaced {
                let Some(slot) = tracked.get(victim.as_slice()) else {
                    continue;
                };
                check_replaceable(
                    &tracked,
                    &state,
                    &victim,
                    slot,
                    config.resolve_conflicts,
                    config.sparse,
                )?;
                changes.entry(victim).or_insert(Change::Remove);
            }
        }

        // Classify and drop no-op restages.
        changes.retain(|path, change| {
            let slot = tracked.get(path.as_slice());
            let existing = slot
                .and_then(|slot| slot.stage0)
                .and_then(|position| tracked.entry(&state, position));
            if slot.is_some_and(|slot| slot.conflicted) {
                match change {
                    Change::Remove => outcome.removed.push(path.clone()),
                    Change::Stage { .. } => outcome.staged.push(path.clone()),
                    Change::RefreshStat { .. } => {}
                }
                return true;
            }
            match (change, existing) {
                (Change::Remove, None) => false,
                (Change::Remove, Some(_)) => {
                    outcome.removed.push(path.clone());
                    true
                }
                (Change::RefreshStat { stat }, Some(entry)) => entry.stat != *stat,
                (Change::RefreshStat { .. }, None) => false,
                (Change::Stage { mode, id, stat, .. }, Some(entry))
                    if entry.id == *id && entry.mode == *mode && !entry.intent_to_add =>
                {
                    entry.stat != *stat
                }
                (Change::Stage { .. }, _) => {
                    outcome.staged.push(path.clone());
                    true
                }
            }
        });

        if config.ignorecase || config.precompose {
            check_spelling(&state, &tracked, &changes, config)?;
        }

        drop(tracked);
        let changed = !changes.is_empty()
            || snapshot.as_deref().is_some_and(|bytes| {
                let version = bytes.get(7).copied();
                version != Some(state.version) && (version == Some(4) || state.version != 2)
            });
        let mut slab_image = None;
        let snapshot = if let Some(view) = slab {
            if changed {
                slab_image = Some(slab::encode(
                    &view,
                    &state,
                    &changes,
                    &proven,
                    (anchors.worktree, &self.inner),
                )?);
            }
            Some(view.into_image())
        } else {
            snapshot
        };
        let dirty_rows = if changed && slab_image.is_none() {
            apply_changes(
                &mut state,
                &changes,
                &proven,
                snapshot.is_some(),
                config.intent_to_add,
                (anchors.worktree, &self.inner),
            )
        } else {
            None
        };
        let blobs: Vec<StagedBlob> = changes
            .into_iter()
            .filter_map(|(path, change)| match change {
                // Gitlink commits are owned by the child, never parent blobs.
                Change::Stage {
                    mode: crate::submodule::GITLINK,
                    ..
                }
                | Change::Stage {
                    needs_blob: false, ..
                }
                | Change::RefreshStat { .. }
                | Change::Remove => None,
                Change::Stage {
                    id,
                    symlink,
                    conversion,
                    keep_crlf,
                    filtered,
                    cached,
                    stream,
                    ..
                } => Some(StagedBlob {
                    path,
                    id,
                    symlink,
                    conversion,
                    keep_crlf,
                    filtered,
                    cached,
                    stream,
                }),
            })
            .collect();
        observe_io("add-prepared-blob", blobs.len());
        Ok(Some(Prepared {
            snapshot,
            policy_uses_snapshot,
            dirty_rows,
            slab_image,
            state,
            blobs,
            outcome,
            changed,
        }))
    }

    /// True if `id` is already stored durably: an existing loose object is
    /// verified (inflated and hashed) and synced first; packed/alternate
    /// objects are assumed durable.
    fn object_is_durable(
        &self,
        reader: &mut super::object::WriteReader,
        common: &Anchor,
        id: &ObjectId,
    ) -> Result<bool, Error> {
        if super::object::existing_loose(&common.sub(b"objects")?, id)? {
            return Ok(true);
        }
        Ok(!id.is_empty_tree() && reader.present(common, *id)?)
    }
}

struct StagedFile<'a> {
    worktree: &'a Anchor,
    blob: &'a StagedBlob,
    before: Meta,
}

impl super::object::BlobSource for StagedFile<'_> {
    fn open(&self) -> Result<fs::File, Error> {
        open_regular(self.worktree, &self.blob.path, self.before)
    }

    fn changed(&self) -> Error {
        self.blob.changed()
    }
}

fn install_loose_batch(
    common: &Anchor,
    worktree: &Anchor,
    hash: crate::store::HashKind,
    blobs: &[&StagedBlob],
    intent_to_add: bool,
    sharing: Option<super::sharing::Sharing>,
) -> Result<(), Error> {
    if blobs.is_empty() {
        return Ok(());
    }
    // Stream uncached regular files through the batch's existing verified
    // compression path. Retaining every reread here would defeat the cache
    // budget and keep almost the entire worktree live until publication.
    enum Content<'a> {
        Bytes(std::borrow::Cow<'a, [u8]>),
        File(StagedFile<'a>),
    }
    let mut contents = Vec::with_capacity(blobs.len());
    for &blob in blobs {
        let content = if intent_to_add {
            Content::Bytes(std::borrow::Cow::Borrowed(&[]))
        } else if let Some(cached) = blob.cached.as_deref() {
            Content::Bytes(std::borrow::Cow::Borrowed(cached))
        } else if !blob.symlink && !blob.conversion.active() && blob.filtered.is_none() {
            let before = lstat_absent(worktree, &blob.path)?.ok_or_else(|| blob.changed())?;
            Content::File(StagedFile {
                worktree,
                blob,
                before,
            })
        } else {
            let data = blob.read(worktree, hash)?;
            observe_io("add-blob-hash", 1);
            if super::hash_object(hash, ObjectKind::Blob, &data)? != blob.id {
                return Err(blob.changed());
            }
            Content::Bytes(data)
        };
        contents.push((blob.id, content));
    }
    let mut batch = Vec::with_capacity(contents.len());
    for (id, content) in &contents {
        batch.push(super::object::BatchObject {
            id: *id,
            kind: ObjectKind::Blob,
            data: match content {
                Content::File(source) => super::object::Payload::Stream {
                    size: usize::try_from(source.before.len).map_err(|_| source.blob.changed())?,
                    source,
                },
                Content::Bytes(bytes) => super::object::Payload::Bytes(bytes),
            },
        });
    }
    super::object::install_batch_shared(common, hash, &batch, sharing)
}

/// The policy roots of one `add`, opened before its first mutation.
struct AddAnchors<'a> {
    worktree: &'a Anchor,
    git: &'a Anchor,
    common: &'a Anchor,
}

fn check_replaceable(
    tracked: &TrackedIndex<'_>,
    state: &IndexState,
    path: &[u8],
    slot: Tracked,
    resolve_conflicts: bool,
    allow_sparse: bool,
) -> Result<(), Error> {
    if slot.conflicted && !resolve_conflicts {
        return Err(Error::UnmergedIndex);
    }
    if let Some(position) = slot.stage0 {
        let entry = tracked
            .entry(state, position)
            .ok_or(Error::Injected("missing tracked entry"))?;
        if entry.skip_worktree && !allow_sparse {
            return Err(refuse(AddRefusal::SkipWorktree(path.to_vec())));
        }
        if entry.assume_valid {
            return Err(refuse(AddRefusal::AssumeUnchanged(path.to_vec())));
        }
    }
    Ok(())
}

enum AddImage {
    Full(Vec<u8>),
    Edits(IndexEdits),
}

struct IndexEdits {
    rows: Vec<(usize, Vec<u8>)>,
    end: usize,
    tail: Vec<u8>,
}

impl IndexEdits {
    fn apply(self, image: &mut Vec<u8>) {
        for (offset, bytes) in self.rows {
            image[offset..offset + bytes.len()].copy_from_slice(&bytes);
        }
        image.truncate(self.end);
        image.extend_from_slice(&self.tail);
    }
}

/// IndexView verified v2 flags, lengths, order and zero padding. With
/// unchanged paths and no extended flags the original records are canonical.
/// Re-encode only restaged and smudged rows. Replace the extension area
/// wholesale, just like the full encoder, after the locked byte comparison.
fn plain_index_edits(state: &IndexState, snapshot: &[u8], dirty: &[usize]) -> Option<IndexEdits> {
    use rgit_kernel::index::{Version, encode_body};
    if snapshot.len() < 1024 * 1024
        || state.version != 2
        || !snapshot.starts_with(b"DIRC\0\0\0\x02")
        || !state.resolve_undo.is_empty()
        || snapshot.get(8..12)? != u32::try_from(state.entries.len()).ok()?.to_be_bytes()
    {
        return None;
    }
    let width = state.hash.byte_len();
    let mut rows = Vec::with_capacity(dirty.len());
    let mut offset = 12usize;
    let mut changed = dirty.iter().copied().peekable();
    for (i, row) in state.entries.iter().enumerate() {
        let path = offset + 42 + width;
        if row.skip_worktree
            || row.intent_to_add
            || row.stage != 0
            || snapshot.get(path..path + row.path.len())? != row.path
            || snapshot.get(path + row.path.len())? != &0
        {
            return None;
        }
        let len = (40 + width + 2 + row.path.len() + 1).next_multiple_of(8);
        if changed.peek() == Some(&i) {
            changed.next();
            let body = encode_body(&[row.kernel_entry()], Version::V2, state.hash).ok()?;
            let record = body.get(12..)?;
            if record.len() != len {
                return None;
            }
            rows.push((offset, record.to_vec()));
        }
        offset = offset.checked_add(len)?;
    }
    if offset > snapshot.len().checked_sub(width)? || changed.next().is_some() {
        return None;
    }
    crate::store::count_work(|w| w.add_encoded_rows += rows.len());
    IndexEdits::checksummed(state.hash, snapshot, rows, offset, Vec::new()).ok()
}

impl IndexEdits {
    fn checksummed(
        hash: crate::HashKind,
        snapshot: &[u8],
        rows: Vec<(usize, Vec<u8>)>,
        offset: usize,
        mut tail: Vec<u8>,
    ) -> Result<Self, Error> {
        let mut chunks = Vec::new();
        let mut start = 0;
        for (pos, bytes) in &rows {
            chunks.push(&snapshot[start..*pos]);
            chunks.push(bytes.as_slice());
            start = pos + bytes.len();
        }
        chunks.push(&snapshot[start..offset]);
        chunks.push(&tail);
        let checksum = crate::inspection::hash_chunks(hash, &chunks)?;
        tail.extend_from_slice(checksum.as_slice());
        Ok(IndexEdits {
            rows,
            end: offset,
            tail,
        })
    }
}

fn encode_add_index(state: &IndexState) -> Result<Vec<u8>, Error> {
    crate::store::count_work(|w| w.add_encoded_rows += state.entries.len());
    let entries: Vec<_> = state
        .entries
        .iter()
        .map(StoredEntry::kernel_entry)
        .collect();
    let records = state.resolve_undo.after_entries(&entries);
    let mut image =
        super::switch::encode_index_body(state.hash, state.version, &entries, &records)?;
    drop(entries);
    image.extend_from_slice(crate::inspection::hash_bytes(state.hash, &image)?.as_slice());
    Ok(image)
}

pub(super) fn encode_index(state: &IndexState) -> Result<Vec<u8>, Error> {
    let entries: Vec<_> = state
        .entries
        .iter()
        .map(StoredEntry::kernel_entry)
        .collect();
    let records = state.resolve_undo.after_entries(&entries);
    super::switch::encode_index_with(state.hash, state.version, &entries, &records)
}

pub(super) fn index_write_version(
    configured: Option<&[u8]>,
    many_files: bool,
    current: Option<&[u8]>,
) -> Result<u8, Error> {
    Ok(match configured.map(<[u8]>::trim_ascii) {
        // V3 only adds extended flags. The encoder promotes V2 when needed.
        Some(b"2" | b"3") => 2,
        Some(b"4") => 4,
        Some(_) => return Err(Error::UnsupportedCapability("index.version")),
        None if current.is_some_and(|bytes| bytes.starts_with(b"DIRC\0\0\0\x04")) => 4,
        None if current.is_none() && many_files => 4,
        None => 2,
    })
}

impl Repository {
    /// Return the actual on-disk version, or zero for an absent index.
    pub fn on_disk_index_version(&self) -> Result<u8, Error> {
        let git = self.git_dir_anchor()?;
        let Some((bytes, _)) = read_index_bytes(&git)? else {
            return Ok(0);
        };
        Ok(crate::inspection::decode_raw_index(&bytes, self.object_hash())?.version)
    }

    /// The per-worktree shared index file named by the split-index link.
    pub fn shared_index_name(&self) -> Result<Option<Vec<u8>>, Error> {
        let git = self.git_dir_anchor()?;
        let Some((bytes, _)) = read_index_bytes(&git)? else {
            return Ok(None);
        };
        let raw = crate::inspection::decode_raw_index(&bytes, self.object_hash())?;
        for (signature, data) in crate::index_ext::extensions(raw.extensions)? {
            if &signature == b"link" {
                let link = crate::index_ext::Link::decode(data, self.object_hash())?;
                if link.has_base() {
                    let base = crate::index_ext::policy::read_shared(&git, link.base)?;
                    crate::index_ext::policy::shared_entries(&base, self.object_hash())?;
                    return Ok(Some(crate::index_ext::policy::shared_name(link.base)));
                }
            }
        }
        Ok(None)
    }

    pub(super) fn index_write_version(&self, current: Option<&[u8]>) -> Result<u8, Error> {
        index_write_version(
            self.config_value("index.version"),
            self.config_bool("feature.manyfiles")? == Some(true),
            current,
        )
    }
}

fn apply_changes(
    state: &mut IndexState,
    changes: &BTreeMap<Vec<u8>, Change>,
    proven: &[usize],
    had_index: bool,
    intent_to_add: bool,
    worktree: stat::Worktree<'_>,
) -> Option<Vec<usize>> {
    let mut dirty = Vec::new();
    // This call already compared `proven`, and replaces the changed rows.
    let settled =
        |i: usize, path: &[u8]| proven.binary_search(&i).is_ok() || changes.contains_key(path);
    smudge_with(state, had_index, Some(worktree), settled, |i| {
        if dirty.len() <= 4096 {
            dirty.push(i);
        }
    });
    // Ordinary edits preserve stage-zero row positions and path storage.
    // Decide before mutation so a conflict or insertion takes the general
    // replacement path with the original rows intact.
    if changes.len() <= 128 {
        let edits = changes
            .iter()
            .map(|(path, change)| {
                let position = state
                    .entries
                    .binary_search_by(|entry| entry.path.cmp(path))
                    .ok()?;
                (state.entries[position].stage == 0 && !matches!(change, Change::Remove))
                    .then_some((position, change))
            })
            .collect::<Option<Vec<_>>>();
        if let Some(edits) = edits {
            for (position, change) in edits {
                dirty.push(position);
                let entry = &mut state.entries[position];
                match change {
                    Change::RefreshStat { stat } => entry.stat = *stat,
                    Change::Stage { mode, id, stat, .. } => {
                        entry.mode = *mode;
                        entry.id = *id;
                        entry.stat = *stat;
                        entry.assume_valid = false;
                        entry.skip_worktree = false;
                        entry.intent_to_add = intent_to_add;
                    }
                    Change::Remove => unreachable!(),
                }
            }
            if dirty.len() > 4096 {
                return None;
            }
            dirty.sort_unstable();
            dirty.dedup();
            return Some(dirty);
        }
    }
    let mut needs_sort = false;
    state
        .entries
        .retain_mut(|entry| match changes.get(&entry.path) {
            Some(Change::RefreshStat { stat }) if entry.stage == 0 => {
                entry.stat = *stat;
                true
            }
            Some(Change::Stage { .. } | Change::Remove) => false,
            _ => true,
        });
    for (path, change) in changes {
        if let Change::Stage { mode, id, stat, .. } = change {
            state.entries.push(StoredEntry {
                path: path.clone(),
                mode: *mode,
                id: *id,
                stat: *stat,
                stage: 0,
                assume_valid: false,
                skip_worktree: false,
                intent_to_add,
            });
            needs_sort = true;
        }
    }
    if needs_sort {
        state
            .entries
            .sort_unstable_by(|a, b| (&a.path, a.stage).cmp(&(&b.path, b.stage)));
    }
    None
}

pub(super) fn smudge_racy_entries(
    state: &mut IndexState,
    had_index: bool,
    worktree: Option<stat::Worktree<'_>>,
) {
    smudge_with(state, had_index, worktree, |_, _| false, |_| {});
}

/// [`smudge_racy_entries`] for commands that refresh the index first, as C
/// Git's checkout and merge do. A row whose stat data is missing or out of
/// date gets its file's if the content is unmodified. Otherwise every later
/// command would have to compare that file again.
///
/// The files are examined on another thread while the caller plans from the
/// same rows, whose IDs and modes this never changes.
pub(super) struct Refresh {
    worker: Option<std::thread::JoinHandle<Vec<(usize, Stat)>>>,
    /// Set once nobody wants the answer any more.
    abandoned: std::sync::Arc<std::sync::atomic::AtomicBool>,
}

impl Refresh {
    /// Copying more rows than this costs more memory than the overlap saves.
    const LIMIT: usize = 1 << 18;

    pub(super) fn start(state: &IndexState, (wt, store): stat::Worktree<'_>) -> Self {
        let abandoned = std::sync::Arc::<std::sync::atomic::AtomicBool>::default();
        if state.entries.len() > Self::LIMIT {
            return Self {
                worker: None,
                abandoned,
            };
        }
        let stop = abandoned.clone();
        let (entries, hash, modified) = (state.entries.clone(), state.hash, state.modified);
        let (wt, store) = (wt.clone(), store.clone());
        let io = crate::fsx::current_io_scope();
        let worker = std::thread::Builder::new().spawn(move || {
            let _guard = crate::fsx::enter_io_scope(io);
            judge_entries(
                &entries,
                hash,
                Some(modified),
                Some((&wt, &store)),
                true,
                |_, _| stop.load(std::sync::atomic::Ordering::Relaxed),
            )
        });
        Self {
            worker: worker.ok(),
            abandoned,
        }
    }

    pub(super) fn finish(mut self, state: &mut IndexState, worktree: stat::Worktree<'_>) {
        let judged = self.worker.take().and_then(|worker| worker.join().ok());
        let judged = judged.unwrap_or_else(|| stale_entries(state, worktree));
        apply_stats(state, judged);
    }
}

impl Drop for Refresh {
    fn drop(&mut self) {
        self.abandoned
            .store(true, std::sync::atomic::Ordering::Relaxed);
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

/// The rows a refresh would change, for [`apply_stats`]. Only reads.
pub(super) fn stale_entries(
    state: &IndexState,
    worktree: stat::Worktree<'_>,
) -> Vec<(usize, Stat)> {
    stale_entries_except(state, worktree, |_| false)
}

/// Like [`stale_entries`], skipping rows whose path satisfies `skip` (for
/// example paths a checkout is about to replace anyway).
pub(super) fn stale_entries_except(
    state: &IndexState,
    worktree: stat::Worktree<'_>,
    skip: impl Fn(&[u8]) -> bool + Sync,
) -> Vec<(usize, Stat)> {
    let modified = Some(state.modified);
    judge_entries(
        &state.entries,
        state.hash,
        modified,
        Some(worktree),
        true,
        |_, path| skip(path),
    )
}

/// Refresh/smudge carried-over rows directly from an [`IndexView`] without
/// decoding the whole index into owned `StoredEntry` structs.
pub(super) fn stale_view_entries_except(
    view: &IndexView,
    hash: crate::store::HashKind,
    worktree: stat::Worktree<'_>,
    skip: impl Fn(&[u8]) -> bool + Sync,
) -> Vec<(usize, Stat)> {
    let modified = Some(view.modified());
    let new = || stat::Racy::new(modified, hash, Some(worktree));
    let raw = view.image();
    let max_lanes = if cfg!(target_os = "macos") { 4 } else { 8 };
    let workers = if view.len() >= 1024 && !super::object::failpoint_active() {
        std::thread::available_parallelism().map_or(1, |n| n.get().min(max_lanes))
    } else {
        1
    };
    let suspects: Vec<usize> = if workers <= 1 {
        let mut racy = new();
        (0..view.len())
            .filter(|&i| {
                if !view.plain(i) || view.mode(i) == 0o160000 {
                    return false;
                }
                let path = view.path(i);
                if skip(path) {
                    return false;
                }
                racy.suspects_or_outdated_raw(path, raw, view.record_offset(i))
            })
            .collect()
    } else {
        let ranges = crate::diff::partition_index_by_dir(view, 0, view.len(), workers * 4);
        let active_workers = workers.min(ranges.len().max(1));
        let next_idx = AtomicUsize::new(0);
        let io = crate::fsx::current_io_scope();
        let run_worker = || -> Vec<usize> {
            let _guard = crate::fsx::enter_io_scope(io.clone());
            let mut racy = new();
            let mut local = Vec::new();
            loop {
                let idx = next_idx.fetch_add(1, Ordering::Relaxed);
                let Some(&(lo, hi)) = ranges.get(idx) else {
                    break;
                };
                for i in lo..hi {
                    if !view.plain(i) || view.mode(i) == 0o160000 {
                        continue;
                    }
                    let path = view.path(i);
                    if skip(path) {
                        continue;
                    }
                    if racy.suspects_or_outdated_raw(path, raw, view.record_offset(i)) {
                        local.push(i);
                    }
                }
            }
            local
        };
        let mut per_worker: Vec<Vec<usize>> = std::thread::scope(|scope| {
            let mut handles = Vec::with_capacity(active_workers.saturating_sub(1));
            for _ in 1..active_workers {
                let run_worker = &run_worker;
                handles.push(scope.spawn(run_worker));
            }
            let mut out = Vec::with_capacity(active_workers);
            out.push(run_worker());
            for h in handles {
                out.push(h.join().unwrap_or_default());
            }
            out
        });
        let mut all: Vec<usize> = per_worker.drain(..).flatten().collect();
        all.sort_unstable();
        all
    };
    if suspects.is_empty() {
        return Vec::new();
    }
    in_lanes(&suspects, 32, 8, |rows| {
        let mut racy = new();
        rows.iter()
            .filter_map(|&i| {
                let entry = view.get(i)?;
                if let Ok(Some(stat)) =
                    racy.refreshed(entry.path, &entry.id, entry.mode, &entry.stat)
                {
                    return Some((i, stat));
                }
                racy.must_smudge(entry.path, &entry.id, &entry.stat)
                    .then_some((
                        i,
                        Stat {
                            size: 0,
                            ..entry.stat
                        },
                    ))
            })
            .collect()
    })
}

pub(super) fn apply_stats(state: &mut IndexState, judged: Vec<(usize, Stat)>) {
    for (i, stat) in judged {
        state.entries[i].stat = stat;
    }
}

/// Racy-git: entries we keep but did not restage, modified in the same
/// second as (or after) the old index was written, must not look clean
/// against the newer index file unless they really are unchanged. Size 0
/// forces a content comparison.
fn smudge_with(
    state: &mut IndexState,
    had_index: bool,
    worktree: Option<stat::Worktree<'_>>,
    settled: impl Fn(usize, &[u8]) -> bool + Sync,
    mut changed: impl FnMut(usize),
) {
    let modified = had_index.then_some(state.modified);
    let judged = judge_entries(
        &state.entries,
        state.hash,
        modified,
        worktree,
        false,
        settled,
    );
    for &(i, _) in &judged {
        changed(i);
    }
    apply_stats(state, judged);
}

/// New stat data for the rows that cannot keep what they have. `refresh`
/// looks at every file, otherwise only at those of racy rows. `settled` rows
/// need no answer.
fn judge_entries(
    entries: &[StoredEntry],
    hash: crate::store::HashKind,
    modified: Option<std::time::SystemTime>,
    worktree: Option<stat::Worktree<'_>>,
    refresh: bool,
    settled: impl Fn(usize, &[u8]) -> bool + Sync,
) -> Vec<(usize, Stat)> {
    let new = || stat::Racy::new(modified, hash, worktree);
    let positions: Vec<usize> = (0..entries.len()).collect();
    // One lookup per file is cheap, and more threads mostly contend for the
    // same directories.
    let suspects = in_lanes(
        &positions,
        if refresh { 1024 } else { usize::MAX },
        if cfg!(target_os = "macos") { 4 } else { 8 },
        |rows| {
            let mut racy = new();
            rows.iter()
                .copied()
                .filter(|&i| {
                    let entry = &entries[i];
                    entry.stage == 0
                        && entry.mode != 0o160000
                        && !entry.assume_valid
                        && !entry.skip_worktree
                        && !entry.intent_to_add
                        // A refresh settles rows only to give up early.
                        && !(refresh && settled(i, &entry.path))
                        && (racy.suspects(&entry.stat)
                            || (refresh && racy.outdated(&entry.path, entry.mode, &entry.stat)))
                        && !settled(i, &entry.path)
                })
                .collect()
        },
    );
    // Each of these may have to be read and hashed. After a clone or a large
    // checkout most rows can share the index's second.
    in_lanes(&suspects, 32, 8, |rows| {
        let mut racy = new();
        rows.iter()
            .filter_map(|&i| {
                let entry = &entries[i];
                if refresh
                    && let Ok(Some(stat)) =
                        racy.refreshed(&entry.path, &entry.id, entry.mode, &entry.stat)
                {
                    return Some((i, stat));
                }
                racy.must_smudge(&entry.path, &entry.id, &entry.stat)
                    .then_some((
                        i,
                        Stat {
                            size: 0,
                            ..entry.stat
                        },
                    ))
            })
            .collect()
    })
}

/// Map `items` in order, giving each of at most `limit` threads no fewer
/// than `least` of them.
fn in_lanes<T: Sync, R: Send>(
    items: &[T],
    least: usize,
    limit: usize,
    work: impl Fn(&[T]) -> Vec<R> + Sync,
) -> Vec<R> {
    let lanes = std::thread::available_parallelism()
        .map_or(1, |n| n.get().min(limit))
        .min(items.len() / least)
        .max(1);
    if lanes == 1 {
        return work(items);
    }
    let io = crate::fsx::current_io_scope();
    std::thread::scope(|scope| {
        let mut chunks = items.chunks(items.len().div_ceil(lanes));
        let first = chunks.next().unwrap_or_default();
        let workers: Vec<_> = chunks
            .map(|chunk| {
                let (io, work) = (io.clone(), &work);
                let worker = std::thread::Builder::new().spawn_scoped(scope, move || {
                    let _guard = crate::fsx::enter_io_scope(io);
                    work(chunk)
                });
                (chunk, worker)
            })
            .collect();
        let mut out = work(first);
        for (chunk, worker) in workers {
            // Without a result from the worker, do its share here.
            let result = worker.ok().and_then(|worker| worker.join().ok());
            out.extend(result.unwrap_or_else(|| work(chunk)));
        }
        out
    })
}

/// With `core.ignorecase`/`core.precomposeUnicode`, refuse a new path whose
/// case-folded spelling (or that of a leading directory) matches a different
/// existing spelling, and new names that are not precomposed (NFC).
fn check_spelling(
    state: &IndexState,
    tracked: &TrackedIndex<'_>,
    changes: &BTreeMap<Vec<u8>, Change>,
    config: AddConfig,
) -> Result<(), Error> {
    let new: Vec<&Vec<u8>> = changes
        .iter()
        .filter(|(path, change)| {
            matches!(change, Change::Stage { .. }) && !tracked.contains_key(path.as_slice())
        })
        .map(|(path, _)| path)
        .collect();
    if config.precompose {
        for path in &new {
            if std::str::from_utf8(path).is_ok_and(|name| !unicode_normalization::is_nfc(name)) {
                return Err(refuse(AddRefusal::Spelling((*path).clone())));
            }
        }
    }
    if !config.ignorecase || new.is_empty() {
        return Ok(());
    }
    // Only prefixes of new paths can produce an actionable conflict.
    // Compare the old rows against that small set, reusing one scratch
    // buffer rather than cloning every spelling in the index.
    fn prefixes(path: &[u8]) -> impl Iterator<Item = usize> + '_ {
        path.iter()
            .enumerate()
            .filter(|(_, byte)| **byte == b'/')
            .map(|(end, _)| end)
            .chain(std::iter::once(path.len()))
    }
    let mut requested = HashMap::new();
    let mut conflict = new.len();
    for (position, path) in new.iter().enumerate() {
        for end in prefixes(path) {
            let prefix = &path[..end];
            let (first, _) = requested
                .entry(prefix.to_ascii_lowercase())
                .or_insert((prefix, position));
            if *first != prefix {
                conflict = conflict.min(position);
            }
        }
    }
    let mut folded = Vec::new();
    for entry in tracked.rows(state) {
        if matches!(changes.get(entry.path), Some(Change::Remove)) {
            continue;
        }
        folded.clear();
        folded.extend_from_slice(entry.path);
        folded.make_ascii_lowercase();
        for end in prefixes(entry.path) {
            if let Some(&(spelling, position)) = requested.get(&folded[..end])
                && spelling != &entry.path[..end]
            {
                conflict = conflict.min(position);
            }
        }
    }
    if let Some(path) = new.get(conflict) {
        return Err(refuse(AddRefusal::Spelling((*path).clone())));
    }
    Ok(())
}

/// Shared read-only context passed to candidate verification workers.
struct VerifyContext<'a> {
    cache_limit: usize,
    no_drivers: bool,
    repo: &'a Repository,
    anchors: &'a AddAnchors<'a>,
    state: &'a IndexState,
    tracked: &'a TrackedIndex<'a>,
    metadata: &'a MetadataSnapshot,
    config: AddConfig,
    big_file_threshold: usize,
    cache_blobs: bool,
    stat_policy: crate::status::StatPolicy,
    #[cfg(target_os = "macos")]
    apfs_guard: std::sync::RwLock<Option<crate::status::apfs::Inspection<'a>>>,
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    clean: &'a [std::sync::atomic::AtomicBool],
}

#[derive(Default)]
struct WorkerOutput {
    changes: Vec<(Vec<u8>, Change)>,
    /// Index rows whose file was read and found to match them exactly.
    proven: Vec<usize>,
    embedded: Vec<Vec<u8>>,
    skipped: Vec<(Vec<u8>, String)>,
    warnings: Vec<(Vec<u8>, &'static str)>,
    filter_bytes: usize,
}

/// Partition sorted candidates across up to `workers` contiguous chunks,
/// preferring parent-directory boundaries so each worker's `WorktreeDirs`
/// cache stays hot and directory opens scale with unique directories.
fn partition_by_directory<'a>(
    candidates: &'a [(&'a [u8], bool)],
    workers: usize,
) -> Vec<&'a [(&'a [u8], bool)]> {
    let total = candidates.len();
    if workers <= 1 || total <= 1 {
        return vec![candidates];
    }
    let chunk_target = total / workers;
    if chunk_target == 0 {
        return vec![candidates];
    }
    let mut chunks = Vec::with_capacity(workers);
    let mut start = 0usize;
    for slot in 1..workers {
        let target = slot * total / workers;
        if target <= start || target >= total {
            continue;
        }
        // Search forward then backward within half a chunk for a directory
        // (or tracked/untracked phase) boundary; fall back to `target` for
        // single flat directories so parallelism is never lost.
        let max_shift = (chunk_target / 2).max(1);
        let max_fwd = (target + max_shift).min(total - 1);
        let min_bwd = target.saturating_sub(max_shift).max(start + 1);
        let is_boundary = |idx: usize| -> bool {
            let (prev_path, prev_tracked) = candidates[idx - 1];
            let (curr_path, curr_tracked) = candidates[idx];
            prev_tracked != curr_tracked
                || split_parent_leaf(prev_path).0 != split_parent_leaf(curr_path).0
        };
        let mut split = None;
        for idx in target..=max_fwd {
            if is_boundary(idx) {
                split = Some(idx);
                break;
            }
        }
        if split.is_none() {
            for idx in (min_bwd..target).rev() {
                if is_boundary(idx) {
                    split = Some(idx);
                    break;
                }
            }
        }
        let cut = split.unwrap_or(target);
        if cut > start && cut < total {
            chunks.push(&candidates[start..cut]);
            start = cut;
        }
    }
    if start < total {
        chunks.push(&candidates[start..]);
    }
    chunks
}

#[allow(clippy::too_many_arguments)]
fn stage_gitlink(
    wt: &Anchor,
    common: &Anchor,
    hash: crate::store::HashKind,
    config: AddConfig,
    path: &[u8],
    gitlink: bool,
    output: &mut WorkerOutput,
) -> Result<(), Error> {
    if config.intent_to_add {
        return Err(Error::UnsupportedCapability("intent-to-add gitlink"));
    }
    let Some(child) = crate::submodule::open_child(wt, common, path)? else {
        if gitlink && wt.lstat(path)?.is_some() {
            // An unpopulated directory has no HEAD to refresh.
            return Ok(());
        }
        return Err(refuse(AddRefusal::Submodule(path.to_vec())));
    };
    let id = child
        .inner
        .head_id()?
        .map(ObjectId::from)
        .ok_or_else(|| refuse(AddRefusal::NestedRepository(path.to_vec())))?;
    if child.object_hash() != hash {
        return Err(Error::UnsupportedCapability(
            "gitlink object format mismatch",
        ));
    }
    if !gitlink {
        output.embedded.push(path.to_vec());
    }
    output.changes.push((
        path.to_vec(),
        Change::Stage {
            mode: crate::submodule::GITLINK,
            id,
            stat: Stat::default(),
            symlink: false,
            conversion: Conversion::IDENTITY,
            keep_crlf: false,
            filtered: None,
            cached: None,
            stream: false,
            needs_blob: false,
        },
    ));
    Ok(())
}

enum OpenedCandidate {
    File(fs::File, Meta),
    Symlink(Meta),
    UntrackedDir,
    Vanished,
    Skipped(String),
}

/// Open a candidate regular file directly through its held parent directory
/// descriptor (`O_NOFOLLOW | O_NONBLOCK`), avoiding a pre-open `lstat`.
/// Falls back to an explicit ancestor walk only on error paths.
fn open_candidate_direct(
    dirs: &mut WorktreeDirs<'_>,
    path: &[u8],
    tracked: bool,
    expect_symlink: bool,
    ignore_errors: bool,
) -> Result<OpenedCandidate, Error> {
    let vanished = || -> Result<OpenedCandidate, Error> {
        if tracked {
            Ok(OpenedCandidate::Vanished)
        } else {
            Err(refuse(AddRefusal::ChangedWhileReading(path.to_vec())))
        }
    };
    let (parent, leaf) = split_parent_leaf(path);
    if !leaf.is_empty()
        && let Ok(dir) = dirs.get_held(parent)
    {
        if expect_symlink {
            return match lstat_absent(&dir, leaf)? {
                None => vanished(),
                Some(meta) => match meta.kind {
                    Kind::Symlink => Ok(OpenedCandidate::Symlink(meta)),
                    Kind::Dir => {
                        if tracked {
                            Ok(OpenedCandidate::Vanished)
                        } else {
                            Ok(OpenedCandidate::UntrackedDir)
                        }
                    }
                    Kind::Other => Err(refuse(AddRefusal::SpecialFile(path.to_vec()))),
                    Kind::File { .. } => match dir.open_regular(leaf) {
                        Ok(crate::fsx::OpenRegular::File(file, opened)) => {
                            Ok(OpenedCandidate::File(file, opened))
                        }
                        Ok(crate::fsx::OpenRegular::Missing) => vanished(),
                        Ok(crate::fsx::OpenRegular::Other(other)) => match other.kind {
                            Kind::Symlink => Ok(OpenedCandidate::Symlink(other)),
                            Kind::Dir => {
                                if tracked {
                                    Ok(OpenedCandidate::Vanished)
                                } else {
                                    Ok(OpenedCandidate::UntrackedDir)
                                }
                            }
                            Kind::Other => Err(refuse(AddRefusal::SpecialFile(path.to_vec()))),
                            Kind::File { .. } => {
                                Err(refuse(AddRefusal::ChangedWhileReading(path.to_vec())))
                            }
                        },
                        Err(Error::Io(error))
                            if error.kind() == std::io::ErrorKind::NotADirectory =>
                        {
                            vanished()
                        }
                        Err(Error::Io(error))
                            if ignore_errors
                                && error.kind() == std::io::ErrorKind::PermissionDenied =>
                        {
                            Ok(OpenedCandidate::Skipped(error.to_string()))
                        }
                        Err(error) => Err(error),
                    },
                },
            };
        }
        return match dir.open_regular(leaf) {
            Ok(crate::fsx::OpenRegular::File(file, opened)) => {
                Ok(OpenedCandidate::File(file, opened))
            }
            Ok(crate::fsx::OpenRegular::Missing) => vanished(),
            Ok(crate::fsx::OpenRegular::Other(meta)) => match meta.kind {
                Kind::Symlink => Ok(OpenedCandidate::Symlink(meta)),
                Kind::Dir => {
                    if tracked {
                        Ok(OpenedCandidate::Vanished)
                    } else {
                        Ok(OpenedCandidate::UntrackedDir)
                    }
                }
                Kind::Other => Err(refuse(AddRefusal::SpecialFile(path.to_vec()))),
                Kind::File { .. } => Err(refuse(AddRefusal::ChangedWhileReading(path.to_vec()))),
            },
            Err(Error::Io(error)) if error.kind() == std::io::ErrorKind::NotADirectory => {
                vanished()
            }
            Err(Error::Io(error))
                if ignore_errors && error.kind() == std::io::ErrorKind::PermissionDenied =>
            {
                Ok(OpenedCandidate::Skipped(error.to_string()))
            }
            Err(error) => Err(error),
        };
    }
    let parts: Vec<&[u8]> = path.split(|byte| *byte == b'/').collect();
    for position in 0..parts.len() {
        let prefix = parts[..=position].join(&b'/');
        let Some(meta) = lstat_absent(dirs.root, &prefix)? else {
            return vanished();
        };
        if position + 1 < parts.len() {
            match meta.kind {
                Kind::Symlink => return Err(refuse(AddRefusal::BeyondSymlink(path.to_vec()))),
                Kind::Dir => continue,
                _ => return vanished(),
            }
        }
        return match meta.kind {
            Kind::Dir => {
                if tracked {
                    Ok(OpenedCandidate::Vanished)
                } else {
                    Ok(OpenedCandidate::UntrackedDir)
                }
            }
            Kind::Symlink => Ok(OpenedCandidate::Symlink(meta)),
            Kind::Other => Err(refuse(AddRefusal::SpecialFile(path.to_vec()))),
            Kind::File { .. } => match open_regular_with(dirs, path, meta) {
                Ok(file) => Ok(OpenedCandidate::File(file, meta)),
                Err(Error::Io(error))
                    if ignore_errors && error.kind() == std::io::ErrorKind::PermissionDenied =>
                {
                    Ok(OpenedCandidate::Skipped(error.to_string()))
                }
                Err(error) => Err(error),
            },
        };
    }
    vanished()
}

/// Verify and hash one contiguous slice of candidates, producing deterministic
/// changes/warnings/skipped entries for that slice.
fn verify_candidates_chunk(
    ctx: &VerifyContext<'_>,
    candidates: &[(&[u8], bool)],
    abort_guard: Option<(usize, &AtomicUsize)>,
) -> Result<WorkerOutput, Error> {
    let mut reader = super::object::WriteReader::default();
    let wt = ctx.anchors.worktree;
    let config = ctx.config;
    let mut dirs = WorktreeDirs::new(wt);
    let mut read_buf = Vec::new();
    let mut cached_bytes = 0usize;
    let mut output = WorkerOutput::default();
    let direct_open = !super::object::failpoint_active() && !config.intent_to_add;
    let stat_clean_skips_attrs = ctx.metadata.stat_clean_skips_attributes(ctx.no_drivers);

    let mut next_row = 0;
    for &(path, is_tracked) in candidates {
        if let Some((chunk_idx, earliest_err)) = abort_guard
            && earliest_err.load(Ordering::Relaxed) < chunk_idx
        {
            break;
        }
        if config.intent_to_add && is_tracked {
            continue;
        }
        let slot = if !matches!(ctx.tracked, TrackedIndex::Merged(_))
            && next_row < ctx.tracked.len()
            && ctx.tracked.at(next_row).0 == path
        {
            Some(ctx.tracked.at(next_row).1)
        } else {
            ctx.tracked.get(path)
        };
        let row = slot.and_then(|s| s.stage0);
        next_row = row.map_or(0, |i| i + 1);
        let existing_entry = slot
            .and_then(|s| s.stage0)
            .and_then(|position| ctx.tracked.entry(ctx.state, position));
        let conflicted = slot.is_some_and(|s| s.conflicted);
        let gitlink = existing_entry.is_some_and(|entry| entry.mode == crate::submodule::GITLINK);
        if gitlink {
            stage_gitlink(
                wt,
                ctx.anchors.common,
                ctx.state.hash,
                config,
                path,
                true,
                &mut output,
            )?;
            continue;
        }

        let existing_mode = existing_entry.map(|entry| entry.mode);
        // Keep direct reads for new and racily clean files. Only rows that
        // could match the index need a separate no-follow stat before open.
        let candidate = existing_entry.filter(|entry| {
            is_tracked
                && !conflicted
                && !config.renormalize
                && !config.resolved
                && config.chmod.is_none()
                && ctx.stat_policy.candidate(entry)
        });
        // For a positive APFS generation the same bulk row supplies every
        // field of the regular-file stat comparison. Keep attribute and
        // conversion refusals ahead of the shortcut, and leave filters,
        // baselines and uncertain observations on the ordinary probe path.
        #[cfg(target_os = "linux")]
        if candidate.is_some()
            && slot
                .and_then(|s| s.stage0)
                .and_then(|pos| ctx.clean.get(pos))
                .is_some_and(|flag| flag.load(Ordering::Relaxed))
        {
            if stat_clean_skips_attrs {
                continue;
            }
            let attrs = ctx.metadata.attributes(path)?;
            if ctx.no_drivers || !attrs.contains_key(b"filter".as_slice()) {
                Conversion::new(config.conversion, &attrs)?;
                continue;
            }
        }
        #[cfg(target_os = "macos")]
        if let Some(entry) = candidate
            && matches!(entry.mode, 0o100644 | 0o100755)
            && (slot
                .and_then(|s| s.stage0)
                .and_then(|pos| ctx.clean.get(pos))
                .is_some_and(|flag| flag.load(Ordering::Relaxed))
                || ctx
                    .apfs_guard
                    .read()
                    .unwrap_or_else(|e| e.into_inner())
                    .as_ref()
                    .is_some_and(|apfs| {
                        apfs.guarded_match(&ctx.stat_policy, &entry, false) == Some(true)
                    }))
        {
            if stat_clean_skips_attrs {
                continue;
            }
            let attrs = ctx.metadata.attributes(path)?;
            if ctx.no_drivers || !attrs.contains_key(b"filter".as_slice()) {
                Conversion::new(config.conversion, &attrs)?;
                continue;
            }
        }
        let (opened_file, before, symlink) = if direct_open && candidate.is_none() {
            let expect_symlink = config.symlinks && existing_mode == Some(0o120000);
            match open_candidate_direct(
                &mut dirs,
                path,
                is_tracked,
                expect_symlink,
                config.ignore_errors,
            )? {
                OpenedCandidate::File(file, meta) => (Some(file), meta, false),
                OpenedCandidate::Symlink(meta) => (None, meta, true),
                OpenedCandidate::UntrackedDir => {
                    stage_gitlink(
                        wt,
                        ctx.anchors.common,
                        ctx.state.hash,
                        config,
                        path,
                        false,
                        &mut output,
                    )?;
                    continue;
                }
                OpenedCandidate::Vanished => {
                    output.changes.push((path.to_vec(), Change::Remove));
                    continue;
                }
                OpenedCandidate::Skipped(reason) => {
                    output.skipped.push((path.to_vec(), reason));
                    continue;
                }
            }
        } else {
            let Some((kind, meta)) = probe_path(&mut dirs, path, is_tracked)? else {
                output.changes.push((path.to_vec(), Change::Remove));
                continue;
            };
            if kind == DiskKind::Directory {
                stage_gitlink(
                    wt,
                    ctx.anchors.common,
                    ctx.state.hash,
                    config,
                    path,
                    false,
                    &mut output,
                )?;
                continue;
            }
            (None, meta, kind == DiskKind::Symlink)
        };

        // Link emulation changes the index mode, never the way we
        // open the on-disk entry. Read plain target text without filters.
        let link_mode = symlink || (!config.symlinks && existing_mode == Some(0o120000));
        let index_mode = |executable| {
            if link_mode {
                0o120000
            } else {
                match config.chmod {
                    Some(true) => 0o100755,
                    Some(false) => 0o100644,
                    None => file_mode(config, existing_mode, executable),
                }
            }
        };
        if config.intent_to_add {
            let executable = matches!(before.kind, Kind::File { executable: true });
            output.changes.push((
                path.to_vec(),
                Change::Stage {
                    mode: index_mode(executable),
                    id: super::hash_object(ctx.state.hash, ObjectKind::Blob, &[])?,
                    stat: Stat::default(),
                    symlink,
                    conversion: Conversion::IDENTITY,
                    keep_crlf: false,
                    filtered: None,
                    cached: Some(Vec::new()),
                    stream: false,
                    needs_blob: true,
                },
            ));
            continue;
        }

        if stat_clean_skips_attrs
            && let Some(entry) = candidate
            && ctx.stat_policy.unchanged(&entry, &before)
        {
            #[cfg(target_os = "macos")]
            let stat_safe = {
                let mut guard = ctx.apfs_guard.write().unwrap_or_else(|e| e.into_inner());
                let apfs = guard.get_or_insert_with(|| {
                    crate::status::apfs::Inspection::new(
                        ctx.repo,
                        wt,
                        ctx.anchors.git,
                        ctx.state.modified,
                    )
                });
                let row = entry;
                apfs.unchanged(row, config.filemode) || apfs.permits_stat_match(row)
            };
            #[cfg(not(target_os = "macos"))]
            let stat_safe = true;
            if stat_safe {
                continue;
            }
        }

        let mut attributes = BTreeMap::new();
        let conversion = if link_mode {
            Conversion::IDENTITY
        } else {
            attributes = ctx.metadata.attributes(path)?;
            let attr = attributes.get(b"filter".as_slice());
            if !ctx.no_drivers
                && !crate::filter::enabled()
                && matches!(attr, Some(Attribute::Set | Attribute::Value(_)))
            {
                return Err(refuse(AddRefusal::Conversion {
                    path: path.to_vec(),
                    reason: "a filter driver",
                }));
            }
            Conversion::new(config.conversion, &attributes)?
        };
        let has_filter = !ctx.no_drivers && attributes.contains_key(b"filter".as_slice());

        if let Some(entry) = candidate
            && !has_filter
            && ctx.stat_policy.unchanged(&entry, &before)
        {
            #[cfg(target_os = "macos")]
            let stat_safe = {
                // Share one bounded directory cache and one baseline image across workers.
                let mut guard = ctx.apfs_guard.write().unwrap_or_else(|e| e.into_inner());
                let apfs = guard.get_or_insert_with(|| {
                    crate::status::apfs::Inspection::new(
                        ctx.repo,
                        wt,
                        ctx.anchors.git,
                        ctx.state.modified,
                    )
                });
                let row = entry;
                apfs.unchanged(row, config.filemode) || apfs.permits_stat_match(row)
            };
            #[cfg(not(target_os = "macos"))]
            let stat_safe = true;
            if stat_safe {
                continue;
            }
        }

        // A racy checkout may require hashing every file. Keep per-worker
        // scratch bounded for large tracked files without changing the
        // configured loose/pack threshold or the installation recheck.
        let pack = before.len > ctx.big_file_threshold as u64;
        if !symlink
            && !config.resolved
            && !conversion.active()
            && !has_filter
            && (pack
                || (before.len > super::object::STREAM_BLOB
                    && !config.ignore_errors
                    && (is_tracked || !config.intent_to_add)))
        {
            let file = match opened_file {
                Some(file) if !pack => file,
                _ => open_regular(wt, path, before)?,
            };
            let (id, stat, executable) = large::preflight(file, path, before, ctx.state.hash)?;
            let mode = index_mode(executable);
            if is_tracked
                && !conflicted
                && let Some(entry) = existing_entry
                && !entry.intent_to_add
                && entry.id == id
                && entry.mode == mode
            {
                if entry.stat != stat {
                    output
                        .changes
                        .push((path.to_vec(), Change::RefreshStat { stat }));
                } else {
                    output.proven.extend(row);
                }
                continue;
            }
            let needs_blob = !existing_entry
                .is_some_and(|entry| !conflicted && !entry.intent_to_add && entry.id == id);
            output.changes.push((
                path.to_vec(),
                Change::Stage {
                    mode,
                    id,
                    stat,
                    symlink,
                    conversion,
                    keep_crlf: false,
                    filtered: None,
                    cached: None,
                    stream: pack,
                    needs_blob,
                },
            ));
            continue;
        }

        let (stat, executable) = if let Some(mut file) = opened_file {
            observe_io("add-worktree-read", 1);
            match read_regular_file_into(&mut file, before.len, &mut read_buf) {
                Err(error)
                    if config.ignore_errors
                        && error.kind() == std::io::ErrorKind::PermissionDenied =>
                {
                    output.skipped.push((path.to_vec(), error.to_string()));
                    continue;
                }
                Err(error) => return Err(error.into()),
                Ok(()) => {}
            }
            if read_buf.len() as u64 != before.len {
                return Err(refuse(AddRefusal::ChangedWhileReading(path.to_vec())));
            }
            if config.resolved && !link_mode {
                let width = match attributes.get(b"conflict-marker-size".as_slice()) {
                    Some(Attribute::Value(value)) => std::str::from_utf8(value)
                        .ok()
                        .and_then(|s| s.parse().ok())
                        .filter(|n| (1..=1024).contains(n))
                        .unwrap_or(7),
                    _ => 7,
                };
                if super::rerere::has_marker(&read_buf, width) {
                    return Err(refuse(AddRefusal::Unresolved(path.to_vec())));
                }
            }
            // Fast path for clean, unconverted regular files: hash the single-read
            // buffer directly and avoid a post-read `statx` when the verified OID,
            // mode, and descriptor stat already match the index entry.
            if !conversion.active() && !has_filter {
                observe_io("add-blob-hash", 1);
                let id = super::hash_object(ctx.state.hash, ObjectKind::Blob, &read_buf)?;
                let fast_exec: Option<bool> = {
                    #[cfg(unix)]
                    {
                        if !config.filemode || config.chmod.is_some() || link_mode {
                            Some(false)
                        } else if matches!(before.kind, Kind::File { executable: false }) {
                            // `st_mode & 0o111 == 0` guarantees `S_IXUSR == 0`.
                            Some(false)
                        } else {
                            None
                        }
                    }
                    #[cfg(not(unix))]
                    {
                        Some(false)
                    }
                };
                if let Some(exec) = fast_exec
                    && is_tracked
                    && !conflicted
                    && let Some(entry) = existing_entry
                    && !entry.intent_to_add
                    && entry.id == id
                    && entry.mode == index_mode(exec)
                    && entry.stat == stat_of_meta(&before)
                {
                    output.proven.extend(row);
                    continue;
                }
                observe_io("add-post-read-stat", 1);
                let after = file.metadata()?;
                if !unchanged_since(&before, &after) || read_buf.len() as u64 != after.len() {
                    return Err(refuse(AddRefusal::ChangedWhileReading(path.to_vec())));
                }
                let stat = stat_of(&after)?;
                let mode = index_mode(executable(&after));
                if is_tracked
                    && !conflicted
                    && let Some(entry) = existing_entry
                    && !entry.intent_to_add
                    && entry.id == id
                    && entry.mode == mode
                {
                    if entry.stat != stat {
                        output
                            .changes
                            .push((path.to_vec(), Change::RefreshStat { stat }));
                    } else {
                        output.proven.extend(row);
                    }
                    continue;
                }
                let needs_blob = !existing_entry
                    .is_some_and(|entry| !conflicted && !entry.intent_to_add && entry.id == id);
                let cached = if needs_blob
                    && ctx.cache_blobs
                    && read_buf.len() <= SINGLE_BLOB_CACHE_LIMIT
                    && cached_bytes.saturating_add(read_buf.len()) <= ctx.cache_limit
                {
                    cached_bytes += read_buf.len();
                    Some(read_buf.clone())
                } else {
                    None
                };
                output.changes.push((
                    path.to_vec(),
                    Change::Stage {
                        mode,
                        id,
                        stat,
                        symlink,
                        conversion,
                        keep_crlf: false,
                        filtered: None,
                        cached,
                        stream: false,
                        needs_blob,
                    },
                ));
                continue;
            }
            observe_io("add-post-read-stat", 1);
            let after = file.metadata()?;
            if !unchanged_since(&before, &after) || read_buf.len() as u64 != after.len() {
                return Err(refuse(AddRefusal::ChangedWhileReading(path.to_vec())));
            }
            (stat_of(&after)?, executable(&after))
        } else {
            let pair = match read_worktree_into(&mut dirs, path, before, symlink, &mut read_buf) {
                Err(Error::Io(error))
                    if config.ignore_errors
                        && error.kind() == std::io::ErrorKind::PermissionDenied =>
                {
                    output.skipped.push((path.to_vec(), error.to_string()));
                    continue;
                }
                result => result?,
            };
            if config.resolved && !link_mode {
                let width = match attributes.get(b"conflict-marker-size".as_slice()) {
                    Some(Attribute::Value(value)) => std::str::from_utf8(value)
                        .ok()
                        .and_then(|s| s.parse().ok())
                        .filter(|n| (1..=1024).contains(n))
                        .unwrap_or(7),
                    _ => 7,
                };
                if super::rerere::has_marker(&read_buf, width) {
                    return Err(refuse(AddRefusal::Unresolved(path.to_vec())));
                }
            }
            pair
        };

        let mode = index_mode(executable);
        // Fast path: no conversion and no filter driver — hash the reused
        // scratch buffer directly without allocating for unchanged files.
        if !conversion.active() && !has_filter {
            observe_io("add-blob-hash", 1);
            let id = super::hash_object(ctx.state.hash, ObjectKind::Blob, &read_buf)?;
            if is_tracked
                && !conflicted
                && let Some(entry) = existing_entry
                && !entry.intent_to_add
                && entry.id == id
                && entry.mode == mode
            {
                if entry.stat != stat {
                    output
                        .changes
                        .push((path.to_vec(), Change::RefreshStat { stat }));
                } else {
                    output.proven.extend(row);
                }
                continue;
            }
            let needs_blob = !existing_entry
                .is_some_and(|entry| !conflicted && !entry.intent_to_add && entry.id == id);
            let cached = if needs_blob
                && ctx.cache_blobs
                && read_buf.len() <= SINGLE_BLOB_CACHE_LIMIT
                && cached_bytes.saturating_add(read_buf.len()) <= ctx.cache_limit
            {
                cached_bytes += read_buf.len();
                Some(read_buf.clone())
            } else {
                None
            };
            output.changes.push((
                path.to_vec(),
                Change::Stage {
                    mode,
                    id,
                    stat,
                    symlink,
                    conversion,
                    keep_crlf: false,
                    filtered: None,
                    cached,
                    stream: false,
                    needs_blob,
                },
            ));
            continue;
        }
        let data = std::mem::take(&mut read_buf);
        let clean_out = crate::filter::clean(
            &ctx.repo.inner,
            attributes.get(b"filter".as_slice()),
            path,
            &data,
        )?;
        let (data, filter_input) = match clean_out {
            Some(clean_bytes) if clean_bytes != data => {
                let input = super::hash_object(ctx.state.hash, ObjectKind::Blob, &data)?;
                (clean_bytes, Some(input))
            }
            _ => (data, None),
        };
        let decoded = conversion.encoding.decode(data)?;
        let mut keep_crlf = false;
        if !config.renormalize
            && conversion.automatic_crlf(&decoded)
            && let Some(entry) = existing_entry
            && !entry.intent_to_add
            && entry.mode & 0o170000 == 0o100000
        {
            let object = reader.read(ctx.anchors.common, entry.id)?;
            if object.kind != rgit_kernel::oid::ObjectKind::Blob {
                return Err(crate::inspection::store_corrupt(
                    "index conversion object is not a blob",
                ));
            }
            keep_crlf = index_preserves_crlf(&object.data);
        }
        let (canonical, warning) = conversion.clean(decoded, keep_crlf, !config.renormalize)?;
        if let Some(warning) = warning {
            output.warnings.push((path.to_vec(), warning));
        }
        observe_io("add-blob-hash", 1);
        let id = super::hash_object(ctx.state.hash, ObjectKind::Blob, &canonical)?;
        if is_tracked
            && !conflicted
            && let Some(entry) = existing_entry
            && !entry.intent_to_add
            && entry.id == id
            && entry.mode == mode
        {
            if entry.stat != stat {
                output
                    .changes
                    .push((path.to_vec(), Change::RefreshStat { stat }));
            } else {
                output.proven.extend(row);
            }
            continue;
        }
        let needs_blob = !existing_entry
            .is_some_and(|entry| !conflicted && !entry.intent_to_add && entry.id == id);
        let (filtered, cached) = match filter_input {
            Some(input) => {
                output.filter_bytes = output.filter_bytes.saturating_add(canonical.len());
                (
                    Some(FilteredBlob {
                        input,
                        output: canonical,
                    }),
                    None,
                )
            }
            None => {
                let cached = if needs_blob
                    && ctx.cache_blobs
                    && canonical.len() <= SINGLE_BLOB_CACHE_LIMIT
                    && cached_bytes.saturating_add(canonical.len()) <= ctx.cache_limit
                {
                    cached_bytes += canonical.len();
                    Some(canonical)
                } else {
                    None
                };
                (None, cached)
            }
        };
        if output.filter_bytes > crate::filter::OUTPUT_LIMIT {
            return Err(Error::UnsupportedCapability(
                "staged filter output exceeds byte limit",
            ));
        }
        output.changes.push((
            path.to_vec(),
            Change::Stage {
                mode,
                id,
                stat,
                symlink,
                conversion,
                keep_crlf,
                filtered,
                cached,
                stream: false,
                needs_blob,
            },
        ));
    }
    Ok(output)
}

/// Fast deterministic 64-bit path hash with SplitMix64 avalanche finalizer.
#[inline]
fn hash_path_bytes(path: &[u8]) -> u64 {
    let mut h: u64 =
        0xcbf2_9ce4_8422_2325 ^ (path.len() as u64).wrapping_mul(0x9e37_79b9_7f4a_7c15);
    let (chunks, rem) = path.as_chunks::<8>();
    for chunk in chunks {
        let word = u64::from_le_bytes(*chunk);
        h = (h ^ word).wrapping_mul(0x517c_c1b7_2722_0a95);
        h = h.rotate_left(27);
    }
    if !rem.is_empty() {
        let mut tail = [0u8; 8];
        tail[..rem.len()].copy_from_slice(rem);
        let word = u64::from_le_bytes(tail);
        h = (h ^ word).wrapping_mul(0x517c_c1b7_2722_0a95);
    }
    h ^= h >> 30;
    h = h.wrapping_mul(0xbf58_476d_1ce4_e5b9);
    h ^= h >> 27;
    h = h.wrapping_mul(0x94d0_49bb_1331_11eb);
    h ^ (h >> 31)
}

/// Compact L1/L2-resident 2-probe Bloom filter (~10–20 bits/entry) over
/// tracked index paths. `may_contain(path) == false` proves the path is
/// untracked (0% false negatives) without probing the tracked map.
struct TrackedPathBloom {
    words: Vec<u64>,
    word_mask: usize,
}

impl TrackedPathBloom {
    fn build<'a>(paths: impl ExactSizeIterator<Item = &'a [u8]>) -> Self {
        let count = paths.len();
        if count == 0 {
            return Self {
                words: Vec::new(),
                word_mask: 0,
            };
        }
        let target_bits = count.saturating_mul(10).max(64);
        let word_count = target_bits.div_ceil(64).next_power_of_two().min(1 << 20);
        let word_mask = word_count - 1;
        let mut words = vec![0u64; word_count];
        for path in paths {
            let (idx, mask) = Self::slot(path, word_mask);
            words[idx] |= mask;
        }
        Self { words, word_mask }
    }

    #[inline]
    fn slot(path: &[u8], word_mask: usize) -> (usize, u64) {
        let h = hash_path_bytes(path);
        let idx = (h as usize) & word_mask;
        let b1 = ((h >> 32) & 63) as u32;
        let b2 = (b1 + 1 + (((h >> 38) as u32) % 63)) & 63;
        (idx, (1u64 << b1) | (1u64 << b2))
    }

    #[inline]
    fn may_contain(&self, path: &[u8]) -> bool {
        if self.words.is_empty() {
            return false;
        }
        let (idx, mask) = Self::slot(path, self.word_mask);
        (self.words[idx] & mask) == mask
    }
}

#[cfg(target_os = "macos")]
struct StageScan<'a, 'w> {
    inspection: &'a mut crate::status::apfs::Inspection<'w>,
    policy: &'a crate::status::StatPolicy,
    clean: &'a [std::sync::atomic::AtomicBool],
}

type Listings = HashMap<Vec<u8>, Vec<(Vec<u8>, Kind)>>;

struct Expander<'a, 'paths> {
    listings: Listings,
    snapshot: &'a MetadataSnapshot,
    wt: &'a Anchor,
    state: &'a IndexState,
    tracked: &'a TrackedIndex<'paths>,
    tracked_bloom: Option<TrackedPathBloom>,
    config: AddConfig,
    sparse: Option<super::sparse_checkout::SparseMatcher<'a>>,
    selected: &'a mut Vec<&'paths [u8]>,
    fresh: &'a mut BTreeSet<Vec<u8>>,
    /// The whole pathspec list when it uses globs or magic.
    filter: Option<&'a Pathspecs<'a>>,
}

/// Expansion roots for `add`: each path, whether it came from a glob or
/// magic item (so a missing or ignored root is skipped rather than refused),
/// and the compiled list that filters every candidate.
struct AddSelection<'p, 'r> {
    paths: &'p [Vec<u8>],
    lenient: &'p [bool],
    filter: Option<&'p Pathspecs<'r>>,
    /// Partial commits also refresh selected paths deleted from the index.
    parent: &'p [crate::IndexEntry],
}

fn needs_pathspec_engine(path: &[u8]) -> bool {
    path.starts_with(b":") || path.iter().any(|byte| b"*?[\\".contains(byte))
}

/// The deepest directory every path an item can select lies below, spelled
/// exactly (literal and case-sensitive).
fn walk_base(item: &Pathspec) -> Vec<u8> {
    let pattern = item.pattern.strip_suffix(b"/").unwrap_or(&item.pattern);
    let end = if item.has_wildcards() {
        pattern
            .iter()
            .enumerate()
            .skip(item.prefix_len)
            .find(|(_, byte)| matches!(byte, b'*' | b'?' | b'[' | b'\\'))
            .map_or(pattern.len(), |(at, _)| at)
    } else if item.magic.icase {
        item.prefix_len.min(pattern.len())
    } else {
        return pattern.to_vec();
    };
    pattern[..end]
        .iter()
        .rposition(|&byte| byte == b'/')
        .map_or_else(Vec::new, |slash| pattern[..slash].to_vec())
}

impl Expander<'_, '_> {
    fn selects(&self, path: &[u8]) -> Result<bool, Error> {
        self.filter.map_or(Ok(true), |filter| filter.is_match(path))
    }

    fn expand(&mut self, spec: &[u8], lenient: bool) -> Result<(), Error> {
        let mut any_tracked = false;
        let mut any_sparse = false;
        let prefix = {
            let mut prefix = spec.to_vec();
            if !prefix.is_empty() {
                prefix.push(b'/');
            }
            prefix
        };
        let exact = self.tracked.get_key_value(spec);
        let under = self
            .tracked
            .starting_at(&prefix)
            .take_while(|(path, _)| path.starts_with(&prefix));
        for (path, slot) in exact.into_iter().chain(under) {
            if !self.selects(path)? {
                continue;
            }
            if !self.config.sparse
                && self
                    .sparse
                    .as_mut()
                    .map(|rules| rules.includes(path))
                    .transpose()?
                    == Some(false)
                && !slot.conflicted
            {
                if path == spec {
                    return Err(refuse(AddRefusal::SkipWorktree(path.to_vec())));
                }
                any_sparse = true;
                continue;
            }
            any_tracked = true;
            if self.config.resolved && !slot.conflicted {
                continue;
            }
            check_replaceable(
                self.tracked,
                self.state,
                path,
                slot,
                self.config.resolve_conflicts,
                self.config.sparse,
            )?;
            self.selected.push(path);
        }

        let located = self.locate(spec)?;
        if lenient
            && (matches!(located, Located::Missing | Located::Special)
                || self.below_ignored_directory(spec)?
                || (located == Located::Entry(DiskKind::Directory)
                    && !spec.is_empty()
                    && self.excluded(spec, true)?))
        {
            return Ok(());
        }
        if !self.config.sparse
            && !spec.is_empty()
            && !any_tracked
            && let Some(rules) = &mut self.sparse
        {
            let outside = match located {
                Located::Entry(DiskKind::Directory) => !rules.visits_directory(spec)?,
                Located::Missing if any_sparse => true,
                _ => !rules.includes(spec)?,
            };
            if outside {
                return Err(refuse(AddRefusal::SkipWorktree(spec.to_vec())));
            }
        }
        if self.config.tracked_only {
            if !any_tracked && !spec.is_empty() && !lenient {
                return Err(refuse(AddRefusal::PathspecNoMatch(spec.to_vec())));
            }
            return Ok(());
        }
        // A tracked gitlink is a single index entry, even when its
        // checkout directory matches an ignore rule. Never descend into it.
        if located == Located::Entry(DiskKind::Directory)
            && self
                .tracked
                .get(spec)
                .and_then(|slot| slot.stage0)
                .is_some_and(|i| {
                    self.tracked
                        .entry(self.state, i)
                        .is_some_and(|entry| entry.mode == crate::submodule::GITLINK)
                })
        {
            return Ok(());
        }
        // C Git stages tracked content at or below an ignored directory but
        // then fails ("paths are ignored"); rgit refuses the whole call.
        if self.below_ignored_directory(spec)?
            || (located == Located::Entry(DiskKind::Directory)
                && !spec.is_empty()
                && self.excluded(spec, true)?)
        {
            return Err(refuse(AddRefusal::Ignored(spec.to_vec())));
        }
        match located {
            Located::Missing => {
                if !any_tracked {
                    return Err(refuse(AddRefusal::PathspecNoMatch(spec.to_vec())));
                }
            }
            Located::Special => return Err(refuse(AddRefusal::SpecialFile(spec.to_vec()))),
            Located::Entry(DiskKind::File | DiskKind::Symlink) => {
                // A tracked file matching an ignore pattern is still staged.
                if !self.tracked.contains_key(spec) {
                    if lenient && (self.excluded(spec, false)? || !self.selects(spec)?) {
                        return Ok(());
                    }
                    if !self.selects(spec)? {
                        return Ok(());
                    }
                    if self.excluded(spec, false)? {
                        return Err(refuse(AddRefusal::Ignored(spec.to_vec())));
                    }
                    self.fresh.insert(spec.to_vec());
                }
            }
            Located::Entry(DiskKind::Directory) => {
                if !spec.is_empty() && has_git_marker(self.wt, spec)? {
                    if !self.tracked.contains_key(spec) && self.selects(spec)? {
                        self.fresh.insert(spec.to_vec());
                    }
                    return Ok(());
                }
                self.walk(spec)?;
            }
        }
        Ok(())
    }

    /// Walk leading components through the worktree anchor, never following
    /// a symlink.
    fn locate(&mut self, spec: &[u8]) -> Result<Located, Error> {
        if spec.is_empty() {
            return Ok(Located::Entry(DiskKind::Directory));
        }
        let parts: Vec<&[u8]> = spec.split(|byte| *byte == b'/').collect();
        let check_spelling = self.config.ignorecase || self.config.precompose;
        for (position, part) in parts.iter().enumerate() {
            let prefix = parts[..=position].join(&b'/');
            let Some(meta) = lstat_absent(self.wt, &prefix)? else {
                return Ok(Located::Missing);
            };
            if check_spelling {
                let parent = if position == 0 {
                    Vec::new()
                } else {
                    parts[..position].join(&b'/')
                };
                if !directory_has_exact_name(self.wt, &parent, part)? {
                    return Err(refuse(AddRefusal::Spelling(spec.to_vec())));
                }
            }
            if position + 1 == parts.len() {
                return Ok(match disk_kind(meta.kind) {
                    Some(kind) => Located::Entry(kind),
                    None => Located::Special,
                });
            }
            match meta.kind {
                Kind::Symlink => return Err(refuse(AddRefusal::BeyondSymlink(spec.to_vec()))),
                Kind::Dir => {}
                _ => return Ok(Located::Missing),
            }
            if let Some(slot) = self.tracked.get(prefix.as_slice())
                && let Some(position) = slot.stage0
                && self
                    .tracked
                    .entry(self.state, position)
                    .is_some_and(|entry| entry.mode == 0o160000)
            {
                return Err(refuse(AddRefusal::InsideSubmodule(spec.to_vec(), prefix)));
            }
            if has_git_marker(self.wt, &prefix)? {
                return Err(refuse(AddRefusal::NestedRepository(prefix)));
            }
        }
        Ok(Located::Missing)
    }

    /// Git semantics: everything below an excluded directory is excluded.
    fn below_ignored_directory(&mut self, path: &[u8]) -> Result<bool, Error> {
        for (offset, byte) in path.iter().enumerate() {
            if *byte == b'/' && self.excluded(&path[..offset], true)? {
                return Ok(true);
            }
        }
        Ok(false)
    }

    fn excluded(&mut self, path: &[u8], is_dir: bool) -> Result<bool, Error> {
        Ok(!self.config.force && self.snapshot.is_ignored(path, is_dir)?)
    }

    fn ensure_bloom(&mut self) {
        if self.tracked_bloom.is_none() {
            self.tracked_bloom = Some(TrackedPathBloom::build(
                self.tracked.starting_at(b"").map(|(path, _)| path),
            ));
        }
    }

    #[inline]
    fn tracked_contains(&self, path: &[u8]) -> bool {
        if let Some(bloom) = &self.tracked_bloom {
            if !bloom.may_contain(path) {
                observe_io("add-bloom-skip", 1);
                return false;
            }
            observe_io("add-bloom-probe", 1);
        }
        self.tracked.contains_key(path)
    }

    #[inline]
    fn tracked_get(&self, path: &[u8]) -> Option<Tracked> {
        if let Some(bloom) = &self.tracked_bloom {
            if !bloom.may_contain(path) {
                observe_io("add-bloom-skip", 1);
                return None;
            }
            observe_io("add-bloom-probe", 1);
        }
        self.tracked.get(path)
    }

    /// Collect untracked, unignored files and symlinks below `spec`. Tracked
    /// paths are handled separately, so ignored directories still have their
    /// tracked contents refreshed. Untracked special files are skipped, as Git
    /// does during a directory walk.
    fn walk(&mut self, spec: &[u8]) -> Result<(), Error> {
        // When prescan already pruned tracked regular/symlink files out of the
        // cached directory listings, only a handful of non-directory candidates
        // remain; skip hashing the entire index into a Bloom filter.
        let non_dir_cached = if self.listings.contains_key(spec) {
            let mut total = 0usize;
            for entries in self.listings.values() {
                for &(_, kind) in entries {
                    if !matches!(kind, Kind::Dir) {
                        total += 1;
                        if total >= 256 {
                            break;
                        }
                    }
                }
                if total >= 256 {
                    break;
                }
            }
            total
        } else {
            usize::MAX
        };
        if non_dir_cached >= 256 {
            self.ensure_bloom();
        }
        let mut pending = vec![spec.to_vec()];
        while let Some(directory) = pending.pop() {
            self.snapshot.check(&directory, true)?;
            let entries = match self.listings.remove(&directory) {
                Some(entries) => entries,
                None => self.wt.read_dir_types(&directory)?,
            };
            for (name, kind) in entries {
                if directory.is_empty() && name == b".git" {
                    continue;
                }
                let path = join(&directory, &name);
                match kind {
                    Kind::Dir => {
                        if !self.config.sparse
                            && self
                                .sparse
                                .as_mut()
                                .map(|rules| rules.visits_directory(&path))
                                .transpose()?
                                == Some(false)
                        {
                            continue;
                        }
                        if let Some(slot) = self.tracked_get(&path)
                            && let Some(position) = slot.stage0
                            && self
                                .tracked
                                .entry(self.state, position)
                                .is_some_and(|entry| entry.mode == 0o160000)
                        {
                            // Never descend into a gitlink.
                            continue;
                        }
                        // A tracked file replaced by a directory is removed by
                        // the tracked pass; its new contents are candidates.
                        if self.excluded(&path, true)? {
                            continue;
                        }
                        if let Some(filter) = self.filter {
                            if !filter.may_select_within(&path) {
                                continue;
                            }
                            let mut prefix = path.clone();
                            prefix.push(b'/');
                            let wholly_untracked = !self
                                .tracked
                                .starting_at(&prefix)
                                .next()
                                .is_some_and(|(tracked, _)| tracked.starts_with(&prefix));
                            if wholly_untracked
                                && filter.has_attributes()
                                && !filter.admits_untracked_directory(&path)?
                            {
                                continue;
                            }
                        }
                        crate::inspection::validate_path(&path)?;
                        if !self.listings.contains_key(&path) && has_git_marker(self.wt, &path)? {
                            if self.selects(&path)? {
                                self.fresh.insert(path);
                            }
                            continue;
                        }
                        pending.push(path);
                    }
                    Kind::File { .. } | Kind::Symlink => {
                        if (!self.config.sparse
                            && self
                                .sparse
                                .as_mut()
                                .map(|rules| rules.includes(&path))
                                .transpose()?
                                == Some(false))
                            || self.tracked_contains(&path)
                            || self.excluded(&path, false)?
                            || !self.selects(&path)?
                        {
                            continue;
                        }
                        crate::inspection::validate_path(&path)?;
                        self.fresh.insert(path);
                    }
                    Kind::Other => {}
                }
            }
        }
        Ok(())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Located {
    Missing,
    Special,
    Entry(DiskKind),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DiskKind {
    File,
    Symlink,
    Directory,
}

fn disk_kind(kind: Kind) -> Option<DiskKind> {
    match kind {
        Kind::File { .. } => Some(DiskKind::File),
        Kind::Symlink => Some(DiskKind::Symlink),
        Kind::Dir => Some(DiskKind::Directory),
        Kind::Other => None,
    }
}

/// `lstat` through the anchor, where a missing entry or one below a
/// non-directory is absent. A symlinked ancestor is an error (refusal).
fn lstat_absent(wt: &Anchor, rel: &[u8]) -> Result<Option<Meta>, Error> {
    match wt.lstat(rel) {
        Err(Error::Io(error)) if error.kind() == std::io::ErrorKind::NotADirectory => Ok(None),
        other => other,
    }
}

/// Inspect a path to stage, returning both its disk kind and leaf metadata so
/// callers avoid redundant `lstat` traversals. `None` means it no longer exists
/// as a file or symlink (missing, a directory now, or below a non-directory),
/// which for a tracked path stages its removal.
fn probe_path(
    dirs: &mut WorktreeDirs<'_>,
    path: &[u8],
    tracked: bool,
) -> Result<Option<(DiskKind, Meta)>, Error> {
    super::failpoint("add.before-descend")?;
    let vanished = || -> Result<Option<(DiskKind, Meta)>, Error> {
        if tracked {
            Ok(None)
        } else {
            Err(refuse(AddRefusal::ChangedWhileReading(path.to_vec())))
        }
    };
    let (parent, leaf) = split_parent_leaf(path);
    if !leaf.is_empty()
        && let Ok(dir) = dirs.get_held(parent)
    {
        return match lstat_absent(&dir, leaf)? {
            None => vanished(),
            Some(meta) => match disk_kind(meta.kind) {
                Some(DiskKind::Directory) if tracked => vanished(),
                Some(kind) => Ok(Some((kind, meta))),
                None => Err(refuse(AddRefusal::SpecialFile(path.to_vec()))),
            },
        };
    }
    let parts: Vec<&[u8]> = path.split(|byte| *byte == b'/').collect();
    for position in 0..parts.len() {
        let prefix = parts[..=position].join(&b'/');
        let Some(meta) = lstat_absent(dirs.root, &prefix)? else {
            return vanished();
        };
        if position + 1 < parts.len() {
            match meta.kind {
                Kind::Symlink => return Err(refuse(AddRefusal::BeyondSymlink(path.to_vec()))),
                Kind::Dir => continue,
                _ => return vanished(),
            }
        }
        return match disk_kind(meta.kind) {
            Some(DiskKind::Directory) if tracked => vanished(),
            Some(kind) => Ok(Some((kind, meta))),
            None => Err(refuse(AddRefusal::SpecialFile(path.to_vec()))),
        };
    }
    vanished()
}

/// Read an open regular file whose descriptor metadata reported `expected_len`
/// into `buf`, reusing `buf`'s allocation.
///
/// Requests `expected_len + 1` bytes in one `read()` call for files up to
/// 64 MiB so unchanged regular files complete in a single `read()` syscall
/// instead of `File::read_to_end`'s extra `statx` + `0`-byte EOF `read()`.
/// Short reads, concurrent truncation, and concurrent growth drain to EOF so
/// callers observe the true length and refuse concurrent edits.
fn read_regular_file_into(
    file: &mut fs::File,
    expected_len: u64,
    buf: &mut Vec<u8>,
) -> std::io::Result<()> {
    const MAX_SINGLE_READ: u64 = 64 * 1024 * 1024;
    buf.clear();
    if expected_len > MAX_SINGLE_READ {
        return drain_to_eof(file, buf);
    }
    let expected = expected_len as usize;
    let probe = expected + 1;
    buf.resize(probe, 0);
    let n = loop {
        observe_io("add-read-syscall", 1);
        match file.read(&mut buf[..probe]) {
            Ok(n) => break n,
            Err(err) if err.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(err) => {
                buf.clear();
                return Err(err);
            }
        }
    };
    if n == expected || n == 0 {
        buf.truncate(n);
        return Ok(());
    }
    buf.truncate(n);
    drain_to_eof(file, buf)
}

fn drain_to_eof(file: &mut fs::File, buf: &mut Vec<u8>) -> std::io::Result<()> {
    let mut chunk = [0u8; 8192];
    loop {
        observe_io("add-read-syscall", 1);
        match file.read(&mut chunk) {
            Ok(0) => return Ok(()),
            Ok(n) => buf.extend_from_slice(&chunk[..n]),
            Err(err) if err.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(err) => return Err(err),
        }
    }
}

/// Read a regular file's bytes or a symlink's target through the worktree
/// anchor, returning stat data that describes exactly the bytes read and,
/// for a file, its executable bit as seen on the descriptor that was read.
/// The identity and timestamps must be unchanged across the read; otherwise
/// the path is refused.
fn read_worktree(wt: &Anchor, path: &[u8], symlink: bool) -> Result<(Vec<u8>, Stat, bool), Error> {
    let changed = || refuse(AddRefusal::ChangedWhileReading(path.to_vec()));
    let before = lstat_absent(wt, path)?.ok_or_else(changed)?;
    let mut dirs = WorktreeDirs::new(wt);
    let mut data = Vec::new();
    let (stat, exec) = read_worktree_into(&mut dirs, path, before, symlink, &mut data)?;
    Ok((data, stat, exec))
}

fn read_worktree_into(
    dirs: &mut WorktreeDirs<'_>,
    path: &[u8],
    before: Meta,
    symlink: bool,
    buf: &mut Vec<u8>,
) -> Result<(Stat, bool), Error> {
    observe_io("add-worktree-read", 1);
    let changed = || refuse(AddRefusal::ChangedWhileReading(path.to_vec()));
    buf.clear();
    if symlink {
        if before.kind != Kind::Symlink {
            return Err(changed());
        }
        let target = dirs.read_link(path)?;
        let (parent, leaf) = split_parent_leaf(path);
        let after = dirs
            .get_held(parent)
            .ok()
            .and_then(|dir| lstat_absent(&dir, leaf).ok().flatten());
        if after != Some(before) {
            return Err(changed());
        }
        buf.extend_from_slice(&target);
        return Ok((stat_of_meta(&before), false));
    }
    let mut file = open_regular_with(dirs, path, before)?;
    let opened = before;
    read_regular_file_into(&mut file, opened.len, buf)?;
    observe_io("add-post-read-stat", 1);
    let after = file.metadata()?;
    if !unchanged_since(&opened, &after) || buf.len() as u64 != after.len() {
        return Err(changed());
    }
    Ok((stat_of(&after)?, executable(&after)))
}

fn open_regular(wt: &Anchor, path: &[u8], before: Meta) -> Result<fs::File, Error> {
    let mut dirs = WorktreeDirs::new(wt);
    open_regular_with(&mut dirs, path, before)
}

fn open_regular_with(
    dirs: &mut WorktreeDirs<'_>,
    path: &[u8],
    before: Meta,
) -> Result<fs::File, Error> {
    let changed = || refuse(AddRefusal::ChangedWhileReading(path.to_vec()));
    if !matches!(before.kind, Kind::File { .. }) {
        return Err(changed());
    }
    super::failpoint("add.before-leaf-open")?;
    // Never follow a symlink or wait on a FIFO swapped in after the lstat:
    // the open fails (symlink) or returns at once and is refused, and the
    // descriptor must then be the same regular file the lstat saw.
    let (file, opened) = match dirs.open_read(path) {
        Ok(opened) => opened,
        Err(error) => {
            return Err(match lstat_absent(dirs.root, path) {
                Ok(Some(meta)) if !matches!(meta.kind, Kind::File { .. }) => changed(),
                Ok(None) => changed(),
                _ => error,
            });
        }
    };
    if opened != before {
        return Err(changed());
    }
    Ok(file)
}

/// Like Git without a trusted executable bit, keep a regular entry's mode
/// (otherwise 100644); with one, use the bit seen on the read descriptor.
fn file_mode(config: AddConfig, existing: Option<u32>, executable: bool) -> u32 {
    if !config.filemode {
        return match existing {
            Some(0o100755) => 0o100755,
            _ => 0o100644,
        };
    }
    if executable { 0o100755 } else { 0o100644 }
}

/// Git's executable test (`S_IXUSR`) on the descriptor's own metadata.
#[cfg(unix)]
fn executable(metadata: &fs::Metadata) -> bool {
    use std::os::unix::fs::PermissionsExt;
    metadata.permissions().mode() & 0o100 != 0
}

#[cfg(not(unix))]
fn executable(_metadata: &fs::Metadata) -> bool {
    false
}

/// The descriptor's metadata after the read still matches the [`Meta`] of
/// the open (identity, size and both timestamps).
#[cfg(unix)]
fn unchanged_since(opened: &Meta, after: &fs::Metadata) -> bool {
    use std::os::unix::fs::MetadataExt;
    opened.id
        == (crate::fsx::FileId {
            volume: after.dev(),
            index: u128::from(after.ino()),
        })
        && opened.len == after.len()
        && opened.mtime
            == (
                after.mtime(),
                after.mtime_nsec().clamp(0, 999_999_999) as u32,
            )
        && opened.ctime
            == (
                after.ctime(),
                after.ctime_nsec().clamp(0, 999_999_999) as u32,
            )
}

/// Legacy backend (no inode identity): size and modification time must
/// match; an unreadable timestamp counts as changed, never a size-only check.
#[cfg(not(unix))]
fn unchanged_since(opened: &Meta, after: &fs::Metadata) -> bool {
    since_epoch(after.modified()).is_ok_and(|modified| {
        opened.len == after.len()
            && opened.mtime == (modified.as_secs() as i64, modified.subsec_nanos())
    })
}

#[cfg(not(unix))]
fn since_epoch(time: std::io::Result<std::time::SystemTime>) -> Result<std::time::Duration, Error> {
    time?
        .duration_since(std::time::UNIX_EPOCH)
        .map_err(|error| Error::Other(Box::new(error)))
}

/// Index stat data as C Git records it (`st_ctime`, not birth time).
#[cfg(unix)]
fn stat_of(metadata: &fs::Metadata) -> Result<Stat, Error> {
    use std::os::unix::fs::MetadataExt;
    // Truncation to 32 bits matches Git's on-disk index fields.
    Ok(Stat {
        mtime: Time {
            secs: metadata.mtime() as u32,
            nsecs: metadata.mtime_nsec() as u32,
        },
        ctime: Time {
            secs: metadata.ctime() as u32,
            nsecs: metadata.ctime_nsec() as u32,
        },
        dev: metadata.dev() as u32,
        ino: metadata.ino() as u32,
        uid: metadata.uid(),
        gid: metadata.gid(),
        size: metadata.len() as u32,
    })
}

#[cfg(not(unix))]
fn stat_of(metadata: &fs::Metadata) -> Result<Stat, Error> {
    let time = |time: std::io::Result<std::time::SystemTime>| -> Result<Time, Error> {
        let duration = since_epoch(time)?;
        Ok(Time {
            secs: duration.as_secs() as u32,
            nsecs: duration.subsec_nanos(),
        })
    };
    Ok(Stat {
        mtime: time(metadata.modified())?,
        ctime: time(metadata.created())?,
        size: metadata.len() as u32,
        ..Stat::default()
    })
}

/// Stat data from descriptor [`Meta`] matching [`stat_of`] on every platform.
#[cfg(unix)]
pub(super) fn stat_of_meta(meta: &Meta) -> Stat {
    Stat {
        mtime: Time {
            secs: meta.mtime.0 as u32,
            nsecs: meta.mtime.1,
        },
        ctime: Time {
            secs: meta.ctime.0 as u32,
            nsecs: meta.ctime.1,
        },
        dev: meta.id.volume as u32,
        ino: meta.id.index as u32,
        uid: meta.uid,
        gid: meta.gid,
        size: meta.len as u32,
    }
}

#[cfg(not(unix))]
pub(super) fn stat_of_meta(meta: &Meta) -> Stat {
    Stat {
        mtime: Time {
            secs: meta.mtime.0 as u32,
            nsecs: meta.mtime.1,
        },
        ctime: Time {
            secs: meta.ctime.0 as u32,
            nsecs: meta.ctime.1,
        },
        size: meta.len as u32,
        ..Stat::default()
    }
}

/// Literal worktree-relative pathspec to a normalized index path; `.` (the
/// whole worktree) becomes the empty path.
fn normalize_pathspec(raw: &BStr) -> Result<Vec<u8>, Error> {
    let raw: &[u8] = raw.as_ref();
    let invalid = || Error::InvalidPath(raw.to_vec());
    if raw.is_empty() || raw.starts_with(b"/") {
        return Err(invalid());
    }
    if raw.starts_with(b":") || raw.iter().any(|byte| b"*?[\\".contains(byte)) {
        return Err(refuse(AddRefusal::PathspecMagic(raw.to_vec())));
    }
    let mut parts: Vec<&[u8]> = raw.split(|byte| *byte == b'/').collect();
    while parts.len() > 1 && parts.last().is_some_and(|part| part.is_empty()) {
        parts.pop();
    }
    let mut parts = parts.as_slice();
    while parts.len() > 1 && parts.first() == Some(&&b"."[..]) {
        #[cfg(test)]
        PREFIX_WORK.set(PREFIX_WORK.get() + 1);
        parts = &parts[1..];
    }
    if parts == [&b"."[..]] {
        return Ok(Vec::new());
    }
    if parts
        .iter()
        .any(|part| part.is_empty() || *part == b"." || *part == b"..")
    {
        return Err(invalid());
    }
    let path = parts.join(&b'/');
    crate::inspection::validate_path(&path)?;
    Ok(path)
}

fn join(directory: &[u8], name: &[u8]) -> Vec<u8> {
    if directory.is_empty() {
        name.to_vec()
    } else {
        [directory, b"/", name].concat()
    }
}

fn directory_has_exact_name(wt: &Anchor, directory: &[u8], name: &[u8]) -> Result<bool, Error> {
    Ok(wt
        .read_dir(directory)?
        .iter()
        .any(|(entry, _)| entry.as_slice() == name))
}

/// A `.git` entry of any kind inside `directory` marks a nested repository.
fn has_git_marker(wt: &Anchor, directory: &[u8]) -> Result<bool, Error> {
    Ok(lstat_absent(wt, &join(directory, b".git"))?.is_some())
}

/// Largest `.gitignore`/`.gitattributes` file accepted (as for status).
const METADATA_LIMIT: u64 = 8 * 1024 * 1024;

/// Only worktree diffs can opt into a tree or a configured attributes file.
/// AttributeCache applies the configured, per-directory and info rules as a
/// single stack (including macro expansion). Delay revision lookup until the
/// first path actually needs attributes.
struct DiffAttributes {
    cache: crate::store::attributes::AttributeCache,
    revision: Option<(Vec<u8>, bool)>,
    tree: Option<ConversionTree>,
}

impl DiffAttributes {
    fn configured(
        repo: &Repository,
        settings: Option<&[crate::store::config_stack::Setting]>,
        ignorecase: bool,
    ) -> Result<Option<Self>, Error> {
        let explicit = crate::store::discover::Selection::explicit_attr_source().or_else(|| {
            crate::environment::var_os("GIT_ATTR_SOURCE")
                .map(|value| value.as_encoded_bytes().to_vec())
        });
        let mut cache = crate::store::attributes::AttributeCache::default();
        cache.ignore_case = Some(ignorecase);
        let (configured, file) = if let Some(settings) = settings {
            let setting = |section: &[u8], name: &[u8]| {
                settings.iter().rev().find(|s| {
                    s.entry.subsection.is_none()
                        && s.entry.section.as_ref() == section
                        && s.entry.name == name
                })
            };
            if let Some(setting) = setting(b"core", b"ignorecase") {
                cache.ignore_case = Some(setting.entry.boolean()?);
            }
            let file = setting(b"core", b"attributesfile");
            cache.configure(&repo.inner, file)?;
            (
                setting(b"attr", b"tree").and_then(|s| s.entry.value.clone()),
                file.is_some(),
            )
        } else {
            let overrides = crate::config_overrides();
            let file = overrides
                .as_deref()
                .and_then(|config| config.get(b"core", None, b"attributesfile"))
                .map(|entry| (entry, true))
                .or_else(|| {
                    repo.config_entry("core.attributesfile")
                        .map(|(_, entry)| (entry, false))
                });
            if let Some((entry, protected)) = file {
                cache.configure_entry(&repo.inner, entry, protected)?;
            }
            (repo.config_bytes("attr.tree"), file.is_some())
        };
        let revision = explicit.map(|rev| (rev, true)).or_else(|| {
            configured
                .filter(|rev| !rev.is_empty())
                .map(|rev| (rev, false))
        });
        Ok((file || revision.is_some()).then_some(Self {
            cache,
            revision,
            tree: None,
        }))
    }

    fn resolve(
        &mut self,
        repo: &Repository,
        common: &Anchor,
        objects: &mut Option<InspectionObjects>,
    ) -> Result<(), Error> {
        let Some((revision, explicit)) = self.revision.take() else {
            return Ok(());
        };
        let git = repo.git_dir_anchor()?;
        let id = match repo.inspection_revision(&git, common, BStr::new(&revision)) {
            Ok(id) if !revision.is_empty() => id,
            _ if !explicit => return Ok(()),
            _ => {
                return Err(crate::inspection::store_corrupt(
                    "bad --attr-source or GIT_ATTR_SOURCE",
                ));
            }
        };
        let reader = match objects {
            Some(reader) => reader,
            None => objects.insert(InspectionObjects::new(repo, common)?),
        };
        let root = match reader.tree_id(id, repo.object_hash()) {
            Ok(root) => Some(root),
            Err(Error::UnexpectedKind { .. }) => None,
            Err(_) if !explicit => return Ok(()),
            Err(error) => return Err(error),
        };
        // A resolved non-tree masks worktree and index rules too.
        self.cache.index_only = true;
        self.tree = Some(ConversionTree {
            root,
            children: HashMap::new(),
        });
        Ok(())
    }
}

/// AttributeCache visits parents before children and caches rules and misses.
/// Index the immediate subtrees once per visited directory. A lookup in a wide
/// sibling set never reopens or decodes its parent.
struct ConversionTree {
    root: Option<ObjectId>,
    children: HashMap<Vec<u8>, HashMap<Vec<u8>, ObjectId>>,
}

impl ConversionTree {
    fn read(
        &mut self,
        objects: &mut InspectionObjects,
        name: &[u8],
    ) -> Result<Option<Vec<u8>>, Error> {
        use rgit_kernel::tree::TreeMode;
        let (directory, _) = split_parent_leaf(name);
        let tree = if directory.is_empty() {
            self.root
        } else {
            let (parent, leaf) = split_parent_leaf(directory);
            self.children
                .get(parent)
                .and_then(|entries| entries.get(leaf))
                .copied()
        };
        let Some(id) = tree else { return Ok(None) };
        let (kind, data) = objects.read(id)?;
        if kind != ObjectKind::Tree {
            return Err(Error::UnexpectedKind {
                expected: ObjectKind::Tree,
                actual: kind,
            });
        }
        let mut children = HashMap::new();
        let mut attributes = None;
        for entry in crate::inspection::decode_tree(&data, id.kind())? {
            match entry.mode {
                TreeMode::Tree => {
                    children.insert(entry.name.to_vec(), entry.oid.into());
                }
                TreeMode::File | TreeMode::Executable if entry.name == b".gitattributes" => {
                    attributes = Some(entry.oid.into());
                }
                TreeMode::File | TreeMode::Executable | TreeMode::Symlink | TreeMode::Gitlink => {}
            }
        }
        if !children.is_empty() {
            self.children.insert(directory.to_vec(), children);
        }
        let Some(id) = attributes else {
            return Ok(None);
        };
        let (kind, bytes) = objects.read(id)?;
        if kind != ObjectKind::Blob {
            return Err(Error::UnexpectedKind {
                expected: ObjectKind::Blob,
                actual: kind,
            });
        }
        Ok(Some(bytes))
    }
}

/// Anchored metadata retained for the duration of one operation.
pub(crate) struct MetadataSnapshot {
    diff: Option<Box<DiffAttributes>>,
    fold: bool,
    scanned: HashSet<Vec<u8>>,
    files: BTreeMap<Vec<u8>, Vec<u8>>,
    ignore: BTreeMap<Vec<u8>, crate::store::ignore::IgnoreRules>,
    attributes: BTreeMap<Vec<u8>, crate::store::attributes::AttributeRules>,
    info_exclude: Option<crate::store::ignore::IgnoreRules>,
    info_attributes: Option<crate::store::attributes::AttributeRules>,
}

impl MetadataSnapshot {
    pub(crate) fn for_worktree_diff(
        repo: &Repository,
        settings: Option<&[crate::store::config_stack::Setting]>,
        ignorecase: bool,
    ) -> Result<Option<Self>, Error> {
        let diff = DiffAttributes::configured(repo, settings, ignorecase)?;
        if diff.is_none()
            || repo.config_value("core.attributesfile").is_none()
            || repo.config_value("core.excludesfile").is_some()
        {
            repo.inspection_execution_policy()?;
        } else if !crate::filter::enabled() {
            // Only the custom attribute file refusal is lifted for this
            // anchored reader. Preserve the inspection execution policy.
            for config in std::iter::once(repo.inner.config()).chain(repo.inner.worktree_config()) {
                if config.entries().iter().any(|entry| {
                    entry.section.as_ref() == b"filter"
                        && matches!(entry.name.as_slice(), b"clean" | b"smudge" | b"process")
                }) {
                    return Err(Error::UnsupportedCapability(
                        "external conversion filters require an execution grant",
                    ));
                }
            }
        }
        let Some(diff) = diff else { return Ok(None) };
        let mut snapshot = Self::new(ignorecase, None, None);
        snapshot.diff = Some(Box::new(diff));
        Ok(Some(snapshot))
    }

    pub(crate) fn has_diff_attributes(&self) -> bool {
        self.diff.is_some()
    }

    pub(crate) fn conversion_attributes(
        &mut self,
        repo: &Repository,
        common: &Anchor,
        objects: &mut Option<InspectionObjects>,
        path: &[u8],
        indexed: &BTreeMap<Vec<u8>, crate::IndexEntry>,
    ) -> Result<BTreeMap<Vec<u8>, Attribute>, Error> {
        let Some(diff) = &mut self.diff else {
            return self.attributes(path);
        };
        crate::status::record_attribute_lookup();
        diff.resolve(repo, common, objects)?;
        let (attributes, _) = diff.cache.query(&repo.inner, path, false, |name| {
            if let Some(tree) = &mut diff.tree {
                let reader = objects.as_mut().ok_or(crate::store::Error::Malformed(
                    "missing attribute tree reader",
                ))?;
                return Ok(tree.read(reader, name)?);
            }
            let Some(entry) = indexed.get(name) else {
                return Ok(None);
            };
            let reader = match objects {
                Some(reader) => reader,
                None => objects.insert(InspectionObjects::new(repo, common)?),
            };
            Ok(Some(crate::diff::diff_blob(reader, entry)?.data))
        })?;
        Ok(attributes)
    }

    pub(crate) fn new(
        fold: bool,
        info_exclude: Option<Vec<u8>>,
        info_attributes: Option<Vec<u8>>,
    ) -> Self {
        Self {
            diff: None,
            fold,
            scanned: HashSet::new(),
            files: BTreeMap::new(),
            ignore: BTreeMap::new(),
            attributes: BTreeMap::new(),
            info_exclude: info_exclude
                .map(|bytes| crate::store::ignore::IgnoreRules::new(&bytes, fold)),
            info_attributes: info_attributes
                .map(|bytes| crate::store::attributes::AttributeRules::new(&bytes, fold, true)),
        }
    }

    /// Pre-read the root, every ancestor of each pathspec and of each tracked
    /// path below it, and every directory in a pathspec's subtree (each
    /// nested repository's own files, but not below it).
    #[allow(clippy::too_many_arguments)]
    fn prescan(
        &mut self,
        wt: &Anchor,
        pathspecs: &[Vec<u8>],
        tracked: &TrackedIndex<'_>,
        tracked_only: bool,
        need_ignore: bool,
        #[cfg(target_os = "macos")] inspection: Option<StageScan<'_, '_>>,
        #[cfg(target_os = "linux")] linux_clean: Option<(
            &crate::status::StatPolicy,
            &[std::sync::atomic::AtomicBool],
        )>,
    ) -> Result<Listings, Error> {
        let mut dirs = WorktreeDirs::new(wt);
        let mut checked: HashMap<Vec<u8>, bool> = HashMap::new();
        self.read_directory_in(wt, b"", need_ignore)?;
        checked.insert(Vec::new(), true);
        let mut seen = 0usize;
        let mut listings = Listings::new();
        // The full add already enumerates every directory for metadata.
        // Reuse a bounded prefix of these listings for expansion. Read each
        // directory and metadata through the same held, no-follow handle.
        let whole = !tracked_only && matches!(pathspecs, [root] if root.is_empty());
        if whole {
            let mut pending = vec![Vec::new()];
            let mut budget = 8 * 1024 * 1024usize;
            let workers =
                if tracked.len() >= PARALLEL_ADD_THRESHOLD && !super::object::failpoint_active() {
                    std::thread::available_parallelism().map_or(1, |n| n.get().min(8))
                } else {
                    1
                };
            let io = crate::fsx::current_io_scope();
            #[cfg(target_os = "macos")]
            let (compact, inspection) = match inspection {
                Some(scan) if !scan.clean.is_empty() => (Some(scan), None),
                Some(scan) => (None, Some(std::sync::Mutex::new(scan.inspection))),
                None => (None, None),
            };
            let scanned = AtomicUsize::new(0);
            type MetaFiles = Vec<(Vec<u8>, Vec<u8>)>;
            type DirEntries = Vec<(Vec<u8>, Kind)>;
            type LocalDirs = Vec<(Vec<u8>, Option<DirEntries>)>;
            let scan_handle = |handle: &Anchor,
                               directory: &[u8],
                               meta_out: &mut MetaFiles|
             -> Result<Option<DirEntries>, Error> {
                #[cfg(target_os = "macos")]
                if !directory.is_empty() && has_git_marker(handle, b"")? {
                    if need_ignore && let Some(bytes) = read_metadata_leaf(handle, b".gitignore")? {
                        meta_out.push((join(directory, b".gitignore"), bytes));
                    }
                    if let Some(bytes) = read_metadata_leaf(handle, b".gitattributes")? {
                        meta_out.push((join(directory, b".gitattributes"), bytes));
                    }
                    return Ok(None);
                }
                // Only a complete listing replaces read_dir_types. The same
                // observations still pass the live generation and stat gates.
                #[cfg(target_os = "macos")]
                let entries = if (inspection.is_some() || compact.is_some())
                    && let Some((entries, batch)) = if directory.is_empty() {
                        crate::status::apfs::cached_listing(handle)
                    } else {
                        // The prescan visits each subdirectory exactly once.
                        // Its descriptor has only been used for relative opens.
                        crate::status::apfs::listing(handle)
                    } {
                    if let Some(inspection) = &inspection {
                        inspection
                            .lock()
                            .unwrap_or_else(|e| e.into_inner())
                            .remember(directory, batch);
                        entries
                    } else if let Some(scan) = &compact
                        && let TrackedIndex::Slab(view) = tracked
                    {
                        let mut path = directory.to_vec();
                        if !path.is_empty() {
                            path.push(b'/');
                        }
                        let prefix = path.len();
                        let mut entries = entries;
                        let observed = entries.len();
                        entries.retain(|(name, kind)| {
                            if !matches!(kind, Kind::File { .. }) {
                                return true;
                            }
                            path.truncate(prefix);
                            path.extend_from_slice(name);
                            let pos = view.lower_bound(&path);
                            let Some(entry) = view.get(pos).filter(|row| row.path == path) else {
                                return true;
                            };
                            if scan
                                .inspection
                                .stage_match(scan.policy, &entry, &batch, name)
                            {
                                scan.clean[pos].store(true, Ordering::Relaxed);
                            }
                            name.eq_ignore_ascii_case(b".gitignore")
                                || name.eq_ignore_ascii_case(b".gitattributes")
                        });
                        scanned.fetch_add(observed - entries.len(), Ordering::Relaxed);
                        entries
                    } else {
                        entries
                    }
                } else {
                    handle.read_dir_types(b"")?
                };
                #[cfg(target_os = "linux")]
                let mut entries = handle.read_dir_types(b"")?;
                #[cfg(all(not(target_os = "macos"), not(target_os = "linux")))]
                let entries = handle.read_dir_types(b"")?;
                #[cfg(not(target_os = "macos"))]
                if !directory.is_empty()
                    && entries.iter().any(|(n, _)| n.eq_ignore_ascii_case(b".git"))
                    && has_git_marker(handle, b"")?
                {
                    if need_ignore && let Some(bytes) = read_metadata_leaf(handle, b".gitignore")? {
                        meta_out.push((join(directory, b".gitignore"), bytes));
                    }
                    if let Some(bytes) = read_metadata_leaf(handle, b".gitattributes")? {
                        meta_out.push((join(directory, b".gitattributes"), bytes));
                    }
                    return Ok(None);
                }
                #[cfg(target_os = "linux")]
                if let Some((policy, clean_flags)) = linux_clean
                    && let TrackedIndex::Slab(view) = tracked
                {
                    let (lo, hi) = if directory.is_empty() {
                        (0, view.len())
                    } else {
                        view.directory_range(directory)
                    };
                    if lo < hi {
                        let raw_image = view.image();
                        let mut path = directory.to_vec();
                        if !path.is_empty() {
                            path.push(b'/');
                        }
                        let prefix_len = path.len();
                        let observed = entries.len();
                        entries.retain(|(name, kind)| {
                            if !matches!(kind, Kind::File { .. } | Kind::Symlink) {
                                return true;
                            }
                            path.truncate(prefix_len);
                            path.extend_from_slice(name);
                            let pos = view.lower_bound_in(lo, hi, &path);
                            if pos < hi && view.path(pos) == path.as_slice() {
                                if view.plain(pos) {
                                    let off = view.record_offset(pos);
                                    if let Some(raw) = raw_image.get(off..off + 40) {
                                        let mode = u32::from_be_bytes([
                                            raw[24], raw[25], raw[26], raw[27],
                                        ]);
                                        if matches!(mode, 0o100644 | 0o100755 | 0o120000)
                                            && policy.candidate_raw(raw)
                                            && let Ok(Some(meta)) = handle.lstat(name)
                                            && policy.unchanged_raw(raw, &meta)
                                        {
                                            clean_flags[pos].store(true, Ordering::Relaxed);
                                        }
                                    }
                                }
                                return name.eq_ignore_ascii_case(b".gitignore")
                                    || name.eq_ignore_ascii_case(b".gitattributes");
                            }
                            true
                        });
                        scanned.fetch_add(observed - entries.len(), Ordering::Relaxed);
                    }
                }
                if scanned
                    .fetch_add(entries.len(), Ordering::Relaxed)
                    .saturating_add(entries.len())
                    > 1_000_000
                {
                    return Err(Error::UnsupportedCapability(
                        "worktree metadata preflight entry limit",
                    ));
                }
                for name in [&b".gitignore"[..], b".gitattributes"] {
                    if !entries
                        .iter()
                        .any(|(entry, _)| entry.eq_ignore_ascii_case(name))
                    {
                        continue;
                    }
                    if let Some(bytes) = read_metadata_leaf(handle, name)? {
                        meta_out.push((join(directory, name), bytes));
                    }
                }
                Ok(Some(entries))
            };
            if workers <= 1 {
                let mut meta_out = Vec::new();
                while let Some(directory) = pending.pop() {
                    let handle = dirs.get_held(&directory)?;
                    let entries = scan_handle(&handle, &directory, &mut meta_out)?;
                    self.scanned.insert(directory.clone());
                    checked.insert(directory.clone(), true);
                    let Some(entries) = entries else { continue };
                    let mut bytes = directory.len() + 128;
                    for (name, kind) in &entries {
                        bytes += name.len() + 48;
                        if *kind == Kind::Dir && !(directory.is_empty() && name == b".git") {
                            pending.push(join(&directory, name));
                        }
                    }
                    if bytes <= budget {
                        budget -= bytes;
                        listings.insert(directory, entries);
                    }
                }
                for (path, bytes) in meta_out {
                    self.insert(path, bytes);
                }
            } else {
                // Build a balanced frontier of subtree roots on the calling thread,
                // opening each directory once through its parent handle. Workers
                // then pull subtrees via a lock-free AtomicUsize and run a local
                // parent-handle DFS so every directory is opened at most once with
                // Scan only the root on the calling thread, seed top-level
                // subdirs sorted largest-first (LPT), and let workers run a
                // local parent-handle DFS with demand-driven work stealing
                // (spilling half of a worker's local stack only when another
                // worker is actually waiting). This gives ~zero futex overhead
                // while keeping all cores 100% balanced on skewed trees.
                let dir_weight = |dir: &[u8]| -> usize {
                    match tracked {
                        TrackedIndex::Slab(view) => {
                            let (lo, hi) = view.directory_range(dir);
                            hi.saturating_sub(lo)
                        }
                        _ => 0,
                    }
                };
                let mut seed_dirs: LocalDirs = Vec::new();
                let mut seed_meta: MetaFiles = Vec::new();
                let mut top_dirs: Vec<(usize, Vec<u8>)> = Vec::new();
                let root_entries = scan_handle(wt, b"", &mut seed_meta)?;
                if let Some(entries) = &root_entries {
                    for (name, kind) in entries {
                        if *kind == Kind::Dir && name != b".git" {
                            let w = dir_weight(name);
                            top_dirs.push((w, name.clone()));
                        }
                    }
                }
                seed_dirs.push((Vec::new(), root_entries));
                // Sort ascending so `Vec::pop()` hands out heaviest subtrees first.
                top_dirs.sort_unstable_by_key(|(w, _)| *w);
                // Keep the shared queue path-only and bound total pre-opened
                // child directory handles across all workers so wide trees
                // never exhaust file descriptors (`EMFILE`).
                const MAX_OPEN_PRESCAN_HANDLES: usize = 32;
                let open_handles = std::sync::atomic::AtomicUsize::new(0);
                struct BoundedHandle<'a> {
                    anchor: Anchor,
                    counter: &'a std::sync::atomic::AtomicUsize,
                }
                impl Drop for BoundedHandle<'_> {
                    fn drop(&mut self) {
                        self.counter.fetch_sub(1, Ordering::Relaxed);
                    }
                }
                struct StealState {
                    queue: Vec<Vec<u8>>,
                    waiting: usize,
                    done: bool,
                }
                let active_workers = workers.min(top_dirs.len().max(1));
                let steal = std::sync::Mutex::new(StealState {
                    queue: top_dirs.into_iter().map(|(_, p)| p).collect(),
                    waiting: 0,
                    done: false,
                });
                let ready = std::sync::Condvar::new();
                let has_waiters = std::sync::atomic::AtomicBool::new(false);
                let aborted = std::sync::atomic::AtomicBool::new(false);
                let open_handles_ref = &open_handles;
                let run_worker = || -> Result<(LocalDirs, MetaFiles), Error> {
                    let _guard = crate::fsx::enter_io_scope(io.clone());
                    let mut local_dirs = Vec::new();
                    let mut local_meta = Vec::new();
                    let mut stack: Vec<(Vec<u8>, Option<BoundedHandle<'_>>)> =
                        Vec::with_capacity(32);
                    loop {
                        if aborted.load(Ordering::Relaxed) {
                            return Ok((local_dirs, local_meta));
                        }
                        let root_item = {
                            let mut guard = steal.lock().unwrap_or_else(|e| e.into_inner());
                            loop {
                                if aborted.load(Ordering::Relaxed) || guard.done {
                                    break None;
                                }
                                if let Some(item) = guard.queue.pop() {
                                    break Some(item);
                                }
                                guard.waiting += 1;
                                if guard.waiting >= active_workers {
                                    guard.done = true;
                                    has_waiters.store(false, Ordering::Release);
                                    ready.notify_all();
                                    break None;
                                }
                                has_waiters.store(true, Ordering::Release);
                                guard = ready.wait(guard).unwrap_or_else(|e| e.into_inner());
                                guard.waiting = guard.waiting.saturating_sub(1);
                                if guard.waiting == 0 {
                                    has_waiters.store(false, Ordering::Release);
                                }
                            }
                        };
                        let Some(root_path) = root_item else {
                            break;
                        };
                        stack.push((root_path, None));
                        while let Some((directory, handle)) = stack.pop() {
                            if aborted.load(Ordering::Relaxed) {
                                return Ok((local_dirs, local_meta));
                            }
                            if stack.len() >= 2 && has_waiters.load(Ordering::Acquire) {
                                let mid = stack.len() / 2;
                                let mut guard = steal.lock().unwrap_or_else(|e| e.into_inner());
                                guard
                                    .queue
                                    .extend(stack.drain(mid..).map(|(path, _held)| path));
                                if guard.waiting > 0 {
                                    ready.notify_all();
                                }
                            }
                            let handle_owned: Anchor;
                            let handle_ref: &Anchor = match &handle {
                                Some(h) => &h.anchor,
                                None => match wt.sub(&directory) {
                                    Ok(h) => {
                                        handle_owned = h;
                                        &handle_owned
                                    }
                                    Err(err) => {
                                        aborted.store(true, Ordering::Relaxed);
                                        let mut guard =
                                            steal.lock().unwrap_or_else(|e| e.into_inner());
                                        guard.done = true;
                                        ready.notify_all();
                                        return Err(err);
                                    }
                                },
                            };
                            let entries = match scan_handle(handle_ref, &directory, &mut local_meta)
                            {
                                Ok(entries) => entries,
                                Err(err) => {
                                    aborted.store(true, Ordering::Relaxed);
                                    let mut guard = steal.lock().unwrap_or_else(|e| e.into_inner());
                                    guard.done = true;
                                    ready.notify_all();
                                    return Err(err);
                                }
                            };
                            if let Some(entries) = &entries {
                                for (name, kind) in entries {
                                    if *kind == Kind::Dir
                                        && !(directory.is_empty() && name == b".git")
                                    {
                                        let child_path = join(&directory, name);
                                        let child_handle = if open_handles_ref
                                            .fetch_add(1, Ordering::Relaxed)
                                            < MAX_OPEN_PRESCAN_HANDLES
                                        {
                                            match handle_ref.sub(name) {
                                                Ok(h) => Some(BoundedHandle {
                                                    anchor: h,
                                                    counter: open_handles_ref,
                                                }),
                                                Err(Error::Io(e))
                                                    if e.raw_os_error() == Some(24) =>
                                                {
                                                    open_handles_ref
                                                        .fetch_sub(1, Ordering::Relaxed);
                                                    None
                                                }
                                                Err(err) => {
                                                    open_handles_ref
                                                        .fetch_sub(1, Ordering::Relaxed);
                                                    aborted.store(true, Ordering::Relaxed);
                                                    let mut guard = steal
                                                        .lock()
                                                        .unwrap_or_else(|e| e.into_inner());
                                                    guard.done = true;
                                                    ready.notify_all();
                                                    return Err(err);
                                                }
                                            }
                                        } else {
                                            open_handles_ref.fetch_sub(1, Ordering::Relaxed);
                                            None
                                        };
                                        stack.push((child_path, child_handle));
                                    }
                                }
                            }
                            local_dirs.push((directory, entries));
                        }
                    }
                    Ok((local_dirs, local_meta))
                };
                let worker_results = std::thread::scope(|scope| {
                    let mut handles = Vec::with_capacity(active_workers.saturating_sub(1));
                    for _ in 1..active_workers {
                        let run_worker = &run_worker;
                        match std::thread::Builder::new().spawn_scoped(scope, run_worker) {
                            Ok(h) => handles.push(h),
                            Err(err) => {
                                aborted.store(true, Ordering::Relaxed);
                                let mut guard = steal.lock().unwrap_or_else(|e| e.into_inner());
                                guard.done = true;
                                ready.notify_all();
                                return Err(Error::from(err));
                            }
                        }
                    }
                    let mut all = Vec::with_capacity(active_workers + 1);
                    all.push((seed_dirs, seed_meta));
                    all.push(run_worker()?);
                    for handle in handles {
                        all.push(handle.join().map_err(|_| {
                            Error::UnsupportedCapability("directory scan worker panicked")
                        })??);
                    }
                    Ok::<_, Error>(all)
                })?;
                for (local_dirs, local_meta) in worker_results {
                    for (directory, entries) in local_dirs {
                        self.scanned.insert(directory.clone());
                        checked.insert(directory.clone(), true);
                        let Some(entries) = entries else { continue };
                        let mut bytes = directory.len() + 128;
                        for (name, _) in &entries {
                            bytes += name.len() + 48;
                        }
                        if bytes <= budget {
                            budget -= bytes;
                            listings.insert(directory, entries);
                        }
                    }
                    for (path, bytes) in local_meta {
                        self.insert(path, bytes);
                    }
                }
            }
        }
        for spec in pathspecs {
            if !self.read_ancestors_cached(&mut dirs, &mut checked, spec, true, need_ignore)? {
                continue;
            }
            let mut prefix = spec.clone();
            if !prefix.is_empty() {
                prefix.push(b'/');
            }
            let mut last_dir: Option<&[u8]> = None;
            for (path, _) in tracked
                .starting_at(&prefix)
                .take_while(|(path, _)| path.starts_with(&prefix))
            {
                let dir = split_parent_leaf(path).0;
                if last_dir == Some(dir) {
                    continue;
                }
                last_dir = Some(dir);
                if whole && checked.contains_key(dir) {
                    continue;
                }
                self.read_ancestors_cached(&mut dirs, &mut checked, path, false, need_ignore)?;
            }
            if whole
                || tracked_only
                || !spec.is_empty()
                    && !matches!(lstat_absent(wt, spec)?, Some(meta) if meta.kind == Kind::Dir)
            {
                continue;
            }
            if !spec.is_empty() && has_git_marker(wt, spec)? {
                continue;
            }
            let mut pending = vec![spec.clone()];
            while let Some(directory) = pending.pop() {
                for (name, kind) in wt.read_dir_types(&directory)? {
                    seen += 1;
                    if seen > 1_000_000 {
                        return Err(Error::UnsupportedCapability(
                            "worktree metadata preflight entry limit",
                        ));
                    }
                    if (directory.is_empty() && name == b".git") || kind != Kind::Dir {
                        continue;
                    }
                    let path = join(&directory, &name);
                    if let Ok(handle) = dirs.get_held(&path) {
                        self.read_directory_in(&handle, &path, need_ignore)?;
                        checked.insert(path.clone(), true);
                    } else {
                        self.read_directory(wt, &path)?;
                    }
                    if !has_git_marker(wt, &path)? {
                        pending.push(path);
                    }
                }
            }
        }
        Ok(listings)
    }

    /// Read the leading directories of `path` (and `path` itself when
    /// `include_self`), reusing cached ancestor checks and held directory
    /// handles so each unique directory is opened and read at most once.
    fn read_ancestors_cached(
        &mut self,
        dirs: &mut WorktreeDirs<'_>,
        checked: &mut HashMap<Vec<u8>, bool>,
        path: &[u8],
        include_self: bool,
        need_ignore: bool,
    ) -> Result<bool, Error> {
        if path.is_empty() {
            return Ok(true);
        }
        let target = if include_self {
            path
        } else {
            let (parent, _) = split_parent_leaf(path);
            if parent.is_empty() {
                return Ok(true);
            }
            parent
        };
        if checked.get(target) == Some(&true) {
            return Ok(true);
        }
        let parts: Vec<&[u8]> = path.split(|byte| *byte == b'/').collect();
        let count = if include_self {
            parts.len()
        } else {
            parts.len() - 1
        };
        for position in 0..count {
            let directory = parts[..=position].join(&b'/');
            match checked.get(&directory).copied() {
                Some(true) => continue,
                Some(false) => {
                    for rest in position..parts.len() {
                        self.scanned.insert(parts[..=rest].join(&b'/'));
                    }
                    return Ok(false);
                }
                None => {}
            }
            // Open the directory directly via the held parent descriptor
            // (`O_DIRECTORY | O_NOFOLLOW`), avoiding a separate pre-open `lstat`.
            match dirs.get_held(&directory) {
                Ok(handle) => {
                    checked.insert(directory.clone(), true);
                    self.read_directory_in(&handle, &directory, need_ignore)?;
                }
                Err(_) => {
                    let (parent, leaf) = split_parent_leaf(&directory);
                    let real = dirs
                        .get_held(parent)
                        .ok()
                        .and_then(|parent_handle| lstat_absent(&parent_handle, leaf).ok().flatten())
                        .is_some_and(|meta| meta.kind == Kind::Dir);
                    checked.insert(directory.clone(), real);
                    if real {
                        let handle = dirs.get_held(&directory)?;
                        self.read_directory_in(&handle, &directory, need_ignore)?;
                    } else {
                        // Lookups may still name it; it holds no metadata files.
                        for rest in position..parts.len() {
                            self.scanned.insert(parts[..=rest].join(&b'/'));
                        }
                        return Ok(false);
                    }
                }
            }
        }
        Ok(true)
    }

    fn read_directory_in(
        &mut self,
        handle: &Anchor,
        directory: &[u8],
        need_ignore: bool,
    ) -> Result<(), Error> {
        if !self.scanned.insert(directory.to_vec()) {
            return Ok(());
        }
        if need_ignore && let Some(bytes) = read_metadata_leaf(handle, b".gitignore")? {
            self.insert(join(directory, b".gitignore"), bytes);
        }
        if let Some(bytes) = read_metadata_leaf(handle, b".gitattributes")? {
            self.insert(join(directory, b".gitattributes"), bytes);
        }
        Ok(())
    }

    pub(crate) fn read_directory(&mut self, wt: &Anchor, directory: &[u8]) -> Result<(), Error> {
        if !self.scanned.insert(directory.to_vec()) {
            return Ok(());
        }
        for name in [&b".gitignore"[..], b".gitattributes"] {
            let relative = join(directory, name);
            let Some(bytes) = read_metadata_leaf(wt, &relative)? else {
                continue;
            };
            self.insert(relative, bytes);
        }
        Ok(())
    }

    pub(crate) fn is_scanned(&self, directory: &[u8]) -> bool {
        // A diff-specific attribute cache loads its own sources on demand.
        self.diff.is_some() || self.scanned.contains(directory)
    }

    /// An anchored walk established that this directory cannot contain
    /// worktree metadata. Indexed attributes may still be supplied.
    pub(crate) fn record_absent_directory(&mut self, directory: &[u8]) {
        self.scanned.insert(directory.to_vec());
    }

    /// `read_directory` through a held handle for `directory`. Returns
    /// whether the directory was newly read.
    #[cfg(unix)]
    pub(crate) fn read_directory_held(
        &mut self,
        handle: &Anchor,
        directory: &[u8],
    ) -> Result<bool, Error> {
        if !self.scanned.insert(directory.to_vec()) {
            return Ok(false);
        }
        for name in [&b".gitignore"[..], b".gitattributes"] {
            if let Some(bytes) = read_metadata_leaf(handle, name)? {
                self.insert(join(directory, name), bytes);
            }
        }
        Ok(true)
    }

    /// `read_directory` from a held handle and its listing: a name absent from
    /// the listing (compared ASCII case-insensitively, as a case-insensitive
    /// volume would resolve it) costs no lookup.
    pub(crate) fn read_listed_directory(
        &mut self,
        handle: &Anchor,
        directory: &[u8],
        listing: &[(Vec<u8>, Kind)],
    ) -> Result<bool, Error> {
        if !self.scanned.insert(directory.to_vec()) {
            return Ok(false);
        }
        for name in [&b".gitignore"[..], b".gitattributes"] {
            if !listing
                .iter()
                .any(|(entry, _)| entry.eq_ignore_ascii_case(name))
            {
                continue;
            }
            if let Some(bytes) = read_metadata_leaf(handle, name)? {
                self.insert(join(directory, name), bytes);
            }
        }
        Ok(true)
    }

    pub(crate) fn insert(&mut self, relative: Vec<u8>, bytes: Vec<u8>) {
        let name = relative.rsplit(|&byte| byte == b'/').next();
        match name {
            Some(b".gitignore") => {
                self.ignore.insert(
                    relative.clone(),
                    crate::store::ignore::IgnoreRules::new(&bytes, self.fold),
                );
            }
            Some(b".gitattributes") => {
                self.attributes.insert(
                    relative.clone(),
                    crate::store::attributes::AttributeRules::new(
                        &bytes,
                        self.fold,
                        relative == b".gitattributes",
                    ),
                );
            }
            _ => {}
        }
        self.files.insert(relative, bytes);
    }

    pub(crate) fn bytes(&self, path: &[u8]) -> Option<&[u8]> {
        self.files.get(path).map(Vec::as_slice)
    }

    /// True when no loaded attribute source mentions `working-tree-encoding`
    /// or (if filter drivers may be active) `filter`, so stat-clean files
    /// cannot be refused or need filter evaluation.
    pub(crate) fn stat_clean_skips_attributes(&self, no_drivers: bool) -> bool {
        let sensitive = |rules: &crate::store::attributes::AttributeRules| {
            rules.mentions(b"working-tree-encoding") || (!no_drivers && rules.mentions(b"filter"))
        };
        !self.info_attributes.as_ref().is_some_and(sensitive)
            && !self.attributes.values().any(sensitive)
    }

    pub(crate) fn attributes(&self, path: &[u8]) -> Result<BTreeMap<Vec<u8>, Attribute>, Error> {
        crate::status::record_attribute_lookup();
        self.check(path, false)?;
        if self.attributes.is_empty() && self.info_attributes.is_none() {
            return Ok(BTreeMap::new());
        }
        Ok(crate::store::attributes::from_compiled_snapshot(
            path,
            self.fold,
            self.info_attributes.as_ref(),
            |name, _| self.attributes.get(name),
        )?)
    }

    pub(crate) fn ignored_child(&self, path: &[u8], is_dir: bool) -> Result<bool, Error> {
        self.check(path, false)?;
        Ok(crate::store::ignore::from_visible_parent(
            path,
            is_dir,
            self.fold,
            self.info_exclude.as_ref(),
            |name| self.ignore.get(name),
        )?)
    }

    pub(crate) fn is_ignored(&self, path: &[u8], is_dir: bool) -> Result<bool, Error> {
        self.check(path, false)?;
        Ok(crate::store::ignore::from_snapshot(
            path,
            is_dir,
            self.fold,
            self.info_exclude.as_ref(),
            |name| self.ignore.get(name),
        )?)
    }

    /// Every directory a lookup of `path` consults must have been pre-read.
    pub(crate) fn check(&self, path: &[u8], is_dir: bool) -> Result<(), Error> {
        let parents = path
            .iter()
            .enumerate()
            .filter(|(_, byte)| **byte == b'/')
            .map(|(offset, _)| &path[..offset]);
        if std::iter::once(&path[..0])
            .chain(parents)
            .chain((is_dir && !path.is_empty()).then_some(path))
            .all(|directory| self.scanned.contains(directory))
        {
            Ok(())
        } else {
            Err(Error::UnsupportedCapability(
                "ignore/attribute lookup outside the pre-read directories",
            ))
        }
    }
}

type InfoMetadata = (Option<Vec<u8>>, Option<Vec<u8>>);

pub(crate) fn read_info_metadata(common: &Anchor) -> Result<InfoMetadata, Error> {
    match common.lstat(b"info")? {
        None => Ok((None, None)),
        Some(meta) if meta.kind == Kind::Dir => Ok((
            read_metadata_leaf(common, b"info/exclude")?,
            read_metadata_leaf(common, b"info/attributes")?,
        )),
        Some(_) => Err(Error::UnsupportedCapability(
            "symlink or special .git/info directory",
        )),
    }
}

/// Single-read helper for `.git/` metadata and index files: requests
/// `expected_len + 1` bytes in one `read()` call (up to 64 MiB) and drains to
/// EOF on short reads or concurrent growth, returning `Ok(false)` when
/// `max_bytes` is exceeded. Unlike `fsx::read_regular_into*`, this does not
/// increment worktree `WorktreeIoCounts.file_reads`.
fn read_git_file_into(
    file: &mut fs::File,
    expected_len: u64,
    max_bytes: Option<u64>,
    buf: &mut Vec<u8>,
) -> std::io::Result<bool> {
    const MAX_SINGLE_READ: u64 = 64 * 1024 * 1024;
    buf.clear();
    let max_usize = match max_bytes {
        Some(max) => {
            if expected_len > max {
                return Ok(false);
            }
            Some(usize::try_from(max).unwrap_or(usize::MAX - 1))
        }
        None => None,
    };
    if expected_len > MAX_SINGLE_READ {
        drain_git_file_to_eof(file, buf, max_usize)?;
        if max_usize.is_some_and(|max| buf.len() > max) {
            buf.clear();
            return Ok(false);
        }
        return Ok(true);
    }
    let expected = expected_len as usize;
    let probe = match max_usize {
        Some(max) => expected.saturating_add(1).min(max.saturating_add(1)),
        None => expected + 1,
    };
    buf.resize(probe, 0);
    let n = loop {
        match file.read(&mut buf[..probe]) {
            Ok(n) => break n,
            Err(err) if err.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(err) => {
                buf.clear();
                return Err(err);
            }
        }
    };
    if max_usize.is_some_and(|max| n > max) {
        buf.clear();
        return Ok(false);
    }
    if n == expected || n == 0 {
        buf.truncate(n);
        return Ok(true);
    }
    buf.truncate(n);
    drain_git_file_to_eof(file, buf, max_usize)?;
    if max_usize.is_some_and(|max| buf.len() > max) {
        buf.clear();
        return Ok(false);
    }
    Ok(true)
}

fn drain_git_file_to_eof(
    file: &mut fs::File,
    buf: &mut Vec<u8>,
    max_bytes: Option<usize>,
) -> std::io::Result<()> {
    let mut chunk = [0u8; 8192];
    loop {
        let limit = match max_bytes {
            Some(max) => {
                if buf.len() > max {
                    return Ok(());
                }
                chunk.len().min(max - buf.len() + 1)
            }
            None => chunk.len(),
        };
        match file.read(&mut chunk[..limit]) {
            Ok(0) => return Ok(()),
            Ok(n) => buf.extend_from_slice(&chunk[..n]),
            Err(err) if err.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(err) => {
                buf.clear();
                return Err(err);
            }
        }
    }
}

/// Read one metadata file through `anchor` without following a symlink
/// (final or ancestor) or blocking on a FIFO. Absent is `None`; anything but
/// a regular file within the size limit, as seen on the opened handle, is
/// refused.
fn read_metadata_leaf(anchor: &Anchor, rel: &[u8]) -> Result<Option<Vec<u8>>, Error> {
    let refused =
        || Error::UnsupportedCapability("symlink, special or oversized attribute/ignore file");
    let (mut file, meta) = match anchor.open_regular(rel) {
        Ok(crate::fsx::OpenRegular::File(file, meta)) => (file, meta),
        Ok(crate::fsx::OpenRegular::Missing) => return Ok(None),
        Ok(crate::fsx::OpenRegular::Other(_)) => return Err(refused()),
        Err(Error::Io(error)) if error.kind() == std::io::ErrorKind::NotADirectory => {
            return Ok(None);
        }
        Err(error) => return Err(error),
    };
    if meta.len > METADATA_LIMIT {
        return Err(refused());
    }
    let mut bytes = Vec::new();
    if !read_git_file_into(&mut file, meta.len, Some(METADATA_LIMIT), &mut bytes)? {
        return Err(refused());
    }
    Ok(Some(bytes))
}

fn open_index(git: &Anchor) -> Result<Option<(fs::File, Meta)>, Error> {
    match git.open_regular(b"index") {
        Ok(crate::fsx::OpenRegular::File(file, meta)) => Ok(Some((file, meta))),
        Ok(crate::fsx::OpenRegular::Missing) => Ok(None),
        Ok(crate::fsx::OpenRegular::Other(_)) | Err(Error::UnsupportedCapability(_)) => Err(
            Error::UnsupportedCapability("symlink or special index file"),
        ),
        Err(error) => Err(error),
    }
}

pub(super) fn matches_index_snapshot(git: &Anchor, snapshot: Option<&[u8]>) -> Result<bool, Error> {
    let Some((mut file, _)) = open_index(git)? else {
        return Ok(snapshot.is_none());
    };
    let Some(mut remaining) = snapshot else {
        return Ok(false);
    };
    let mut buffer = [0; 32 * 1024];
    loop {
        let n = match file.read(&mut buffer) {
            Err(err) if err.kind() == std::io::ErrorKind::Interrupted => continue,
            result => result?,
        };
        if n == 0 {
            return Ok(remaining.is_empty());
        }
        let Some(rest) = remaining.strip_prefix(&buffer[..n]) else {
            return Ok(false);
        };
        remaining = rest;
    }
}

/// Raw index bytes and modification time, read through the Git directory
/// anchor (no-follow, non-blocking, regular files only); `None` if there is
/// no index.
pub(crate) fn read_index_bytes(
    git: &Anchor,
) -> Result<Option<(Vec<u8>, std::time::SystemTime)>, Error> {
    let Some((mut file, meta)) = open_index(git)? else {
        return Ok(None);
    };
    let modified = if meta.mtime.0 >= 0 {
        std::time::UNIX_EPOCH + std::time::Duration::new(meta.mtime.0 as u64, meta.mtime.1)
    } else {
        file.metadata()?.modified()?
    };
    let mut bytes = Vec::new();
    let _ = read_git_file_into(&mut file, meta.len, None, &mut bytes)?;
    Ok(Some((bytes, modified)))
}

impl Repository {
    /// The index as read through the Git directory anchor (an absent index
    /// is empty); never opened by path.
    pub(crate) fn read_index_anchored(&self, git: &Anchor) -> Result<IndexState, Error> {
        super::failpoint("inspect.before-index-read")?;
        let read = read_index_bytes(git)?;
        self.decode_read_index(read.as_ref())
    }

    /// The index as a slab view for read-only inspection (an absent index
    /// is empty). A sparse index is expanded through the owned reader.
    pub(crate) fn read_index_view(
        &self,
        git: &Anchor,
    ) -> Result<crate::store::index::IndexView, Error> {
        Ok(self.read_index_view_with(git, || ())?.0)
    }

    /// `read_index_view`, running `overlap` on this thread while a large
    /// index is hashed and decoded. `overlap` runs only once the index bytes
    /// were read, and its result is returned only when the index is valid.
    /// Stream cached index rows directly from the validated index slab without
    /// allocating per-row `IndexEntry` vectors. Returns `Ok(false)` when a
    /// sparse checkout with `skip-worktree` entries needs worktree probing.
    pub fn visit_cached_index(
        &self,
        mut visit: impl FnMut(&[u8], u32, ObjectId, u8, bool, bool) -> Result<(), Error>,
    ) -> Result<bool, Error> {
        let git = self.git_dir_anchor()?;
        let view = match read_index_bytes(&git)? {
            None => IndexView::empty(self.object_hash()),
            Some((bytes, modified)) => {
                crate::write::failpoint("inspect.before-index-read")?;
                let hash = self.object_hash();
                match IndexView::read_inline(bytes, hash, modified)? {
                    crate::store::index::Decoded::View(view) => view,
                    crate::store::index::Decoded::Sparse(bytes) => {
                        IndexView::from_state(self.decode_index(&bytes, modified)?)?
                    }
                }
            }
        };
        if view.has_skip_worktree()
            && self.config_bool("core.sparseCheckout")? == Some(true)
            && self.work_dir().is_some()
        {
            return Ok(false);
        }
        view.visit_rows(|path, mode, id, stage, assume_valid, skip_worktree| {
            visit(path, mode, id, stage, assume_valid, skip_worktree)
        })?;
        Ok(true)
    }

    pub(crate) fn read_index_view_with<R>(
        &self,
        git: &Anchor,
        overlap: impl FnOnce() -> R,
    ) -> Result<(crate::store::index::IndexView, R), Error> {
        let slot = std::sync::OnceLock::new();
        let overlapped = self.read_index_view_into(git, &slot, overlap, |_| ())?.1;
        let view = slot
            .into_inner()
            .ok_or_else(|| crate::inspection::store_corrupt("index view was not published"))?;
        Ok((view, overlapped))
    }

    /// `read_index_view_with`, publishing the view to `slot` and also
    /// running `analyze` on it, off this thread for a large index.
    pub(crate) fn read_index_view_into<'v, R, A: Send>(
        &self,
        git: &Anchor,
        slot: &'v std::sync::OnceLock<crate::store::index::IndexView>,
        overlap: impl FnOnce() -> R,
        analyze: impl FnOnce(&'v crate::store::index::IndexView) -> A + Send,
    ) -> Result<(&'v crate::store::index::IndexView, R, A), Error> {
        use crate::store::index::{IndexView, Loaded, publish};
        super::failpoint("inspect.before-index-read")?;
        let hash = self.object_hash();
        let Some((bytes, modified)) = read_index_bytes(git)? else {
            let overlapped = overlap();
            let view = publish(slot, IndexView::empty(hash))?;
            return Ok((view, overlapped, analyze(view)));
        };
        let (loaded, overlapped) =
            IndexView::read_with(slot, bytes, hash, modified, overlap, analyze);
        match loaded? {
            Loaded::View(analysis) => {
                let view = slot.get().ok_or_else(|| {
                    crate::inspection::store_corrupt("index view was not published")
                })?;
                Ok((view, overlapped, analysis))
            }
            Loaded::Sparse(bytes, analyze) => {
                let view = publish(
                    slot,
                    IndexView::from_state(self.decode_index(&bytes, modified)?)?,
                )?;
                Ok((view, overlapped, analyze(view)))
            }
        }
    }

    /// Read the stored rows without expanding sparse directories.
    pub(crate) fn read_index_raw_anchored(&self, git: &Anchor) -> Result<IndexState, Error> {
        super::failpoint("inspect.before-index-read")?;
        match read_index_bytes(git)? {
            Some((bytes, modified)) => {
                crate::inspection::decode_index(&bytes, self.object_hash(), modified, Some(git))
            }
            None => self.decode_read_index(None),
        }
    }

    fn decode_read_index(
        &self,
        read: Option<&(Vec<u8>, std::time::SystemTime)>,
    ) -> Result<IndexState, Error> {
        match read {
            Some((bytes, modified)) => self.decode_index(bytes, *modified),
            None => Ok(IndexState {
                fsmonitor: None,
                resolve_undo: Default::default(),
                cache_tree: Vec::new(),
                entries: Vec::new(),
                hash: self.object_hash(),
                version: 2,
                modified: std::time::UNIX_EPOCH,
            }),
        }
    }
}

#[cfg(test)]
std::thread_local! {static PREFIX_WORK: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };}

#[test]
fn narrow_index_edits_match_full_encoding_across_batches() -> Result<(), Error> {
    use crate::store::HashKind;
    for hash in [HashKind::Sha1, HashKind::Sha256] {
        let mut state = IndexState {
            hash,
            version: 2,
            modified: std::time::UNIX_EPOCH,
            fsmonitor: None,
            resolve_undo: Default::default(),
            cache_tree: Vec::new(),
            entries: (0..4097)
                .map(|n| StoredEntry {
                    path: format!("{n:04}/{}", "x".repeat(200)).into_bytes(),
                    id: ObjectId::null(hash),
                    mode: 0o100644,
                    stat: Stat::default(),
                    stage: 0,
                    assume_valid: false,
                    skip_worktree: false,
                    intent_to_add: false,
                })
                .collect(),
        };
        let mut image = encode_add_index(&state)?;
        state.entries[255].stat.size = 12;
        state.entries[256].mode = 0o100755;
        state.entries[4096].id = crate::inspection::hash_bytes(hash, b"new")?;
        let edits = plain_index_edits(&state, &image, &[255, 256, 4096])
            .ok_or(Error::Injected("fixed layout required a full image"))?;
        assert_eq!(edits.rows.len(), 3);
        edits.apply(&mut image);
        assert_eq!(image, encode_add_index(&state)?);
        state.entries.swap(255, 256);
        assert!(plain_index_edits(&state, &image, &[255, 256, 4096]).is_none());
        state.entries.swap(255, 256);
        state.entries[0].intent_to_add = true;
        assert!(plain_index_edits(&state, &image, &[255, 256, 4096]).is_none());
    }
    Ok(())
}

#[test]
fn streamed_add_reports_the_changed_path_before_publication() -> Result<(), Error> {
    let tmp = tempfile::tempdir()?;
    let repo = super::init(tmp.path(), &super::InitOptions::default())?;
    let common = repo.common_anchor()?;
    let worktree = repo.worktree_anchor()?;
    let hash = repo.object_hash();
    let path = tmp.path().join("dir/file");
    fs::create_dir(tmp.path().join("dir"))?;
    fs::write(&path, b"before")?;
    // Model the uncached entry retained at the end of preflight.
    let blob = StagedBlob {
        path: b"dir/file".to_vec(),
        id: super::hash_object(hash, ObjectKind::Blob, &fs::read(&path)?)?,
        symlink: false,
        conversion: Conversion::IDENTITY,
        keep_crlf: false,
        filtered: None,
        cached: None,
        stream: false,
    };
    let hex = blob.id.to_string();
    let object = tmp
        .path()
        .join(".git/objects")
        .join(&hex[..2])
        .join(&hex[2..]);
    let check = || -> Result<(), Error> {
        let error = install_loose_batch(&common, &worktree, hash, &[&blob], false, None)
            .err()
            .ok_or(Error::Injected("changed worktree accepted"))?;
        assert!(
            matches!(&error, Error::Other(cause)
                if matches!(cause.downcast_ref::<AddRefusal>(),
                    Some(AddRefusal::ChangedWhileReading(path)) if path == &blob.path)),
            "{error:?}"
        );
        assert!(!object.exists());
        Ok(())
    };
    fs::write(&path, b"edited")?;
    check()?;
    fs::remove_file(&path)?;
    check()?;
    fs::remove_dir(tmp.path().join("dir"))?;
    fs::write(tmp.path().join("dir"), "obstruction")?;
    check()
}

#[test]
fn index_snapshot_comparison_checks_presence_every_chunk_and_eof() -> Result<(), Error> {
    let dir = tempfile::tempdir()?;
    let root = Anchor::open(dir.path(), crate::fsx::Root::GitDir)?;
    let path = dir.path().join("index");
    assert!(matches_index_snapshot(&root, None)?);
    assert!(!matches_index_snapshot(&root, Some(&[]))?);
    let mut bytes = vec![b'a'; 96 * 1024 + 1];
    fs::write(&path, &bytes)?;
    assert!(matches_index_snapshot(&root, Some(&bytes))?);
    assert!(!matches_index_snapshot(&root, None)?);
    assert!(!matches_index_snapshot(&root, Some(&bytes[1..]))?);
    for i in [0, 32 * 1024, bytes.len() - 1] {
        bytes[i] = b'b';
        assert!(!matches_index_snapshot(&root, Some(&bytes))?);
        bytes[i] = b'a';
    }
    bytes.push(b'a');
    assert!(!matches_index_snapshot(&root, Some(&bytes))?);
    Ok(())
}

#[test]
fn scaling_dot_prefixes() -> Result<(), Error> {
    let work = |n| -> Result<usize, Error> {
        let input = format!("{}dir/file///", "./".repeat(n));
        PREFIX_WORK.set(0);
        assert_eq!(normalize_pathspec(BStr::new(&input))?, b"dir/file");
        Ok(PREFIX_WORK.get())
    };
    crate::tenfold_budget(
        "path component visits and shifts",
        work(100)?,
        work(1000)?,
        11,
    );
    assert!(normalize_pathspec(BStr::new(b"././dir/./file")).is_err());
    assert!(normalize_pathspec(BStr::new(b"././."))?.is_empty());
    Ok(())
}

#[test]
fn tracked_path_bloom_zero_false_negatives_and_high_rejection() {
    let empty = TrackedPathBloom::build(std::iter::empty::<&[u8]>());
    assert!(!empty.may_contain(b"anything/at/all.txt"));

    let tracked: Vec<Vec<u8>> = (0..4096)
        .map(|i| format!("dir_{:02}/sub/tracked_{:04}.rs", i / 128, i).into_bytes())
        .collect();
    let bloom = TrackedPathBloom::build(tracked.iter().map(Vec::as_slice));
    for path in &tracked {
        assert!(
            bloom.may_contain(path),
            "Bloom filter had a false negative for {}",
            BStr::new(path)
        );
    }
    let mut rejected = 0usize;
    for i in 0..4096 {
        let probe = format!("untracked_{:02}/nested/new_{:04}.rs", i / 128, i).into_bytes();
        if !bloom.may_contain(&probe) {
            rejected += 1;
        }
    }
    // 2-probe register-blocked Bloom at ~10-20 bits/entry rejects >90% of negatives.
    assert!(
        rejected >= 3700,
        "expected >=3700/4096 untracked rejections, got {rejected}"
    );
}

#[test]
fn partition_by_directory_aligns_dirs_and_splits_flat() {
    let multi: Vec<Vec<u8>> = (0..16)
        .flat_map(|d| (0..40).map(move |f| format!("dir_{d:02}/file_{f:03}.txt").into_bytes()))
        .collect();
    let multi_refs: Vec<(&[u8], bool)> = multi.iter().map(|p| (p.as_slice(), true)).collect();
    let chunks = partition_by_directory(&multi_refs, 4);
    assert_eq!(chunks.len(), 4);
    assert_eq!(chunks.iter().map(|c| c.len()).sum::<usize>(), multi.len());
    for pair in chunks.windows(2) {
        let (Some(last_item), Some(first_item)) = (pair[0].last(), pair[1].first()) else {
            panic!("empty partition chunk");
        };
        let last_prev = split_parent_leaf(last_item.0).0;
        let first_next = split_parent_leaf(first_item.0).0;
        assert_ne!(last_prev, first_next, "split crossed a directory boundary");
    }

    // Flat root directory still splits evenly across workers.
    let flat: Vec<Vec<u8>> = (0..600)
        .map(|i| format!("flat_{i:04}.txt").into_bytes())
        .collect();
    let flat_refs: Vec<(&[u8], bool)> = flat.iter().map(|p| (p.as_slice(), true)).collect();
    let flat_chunks = partition_by_directory(&flat_refs, 4);
    assert_eq!(flat_chunks.len(), 4);
    assert_eq!(
        flat_chunks.iter().map(|c| c.len()).sum::<usize>(),
        flat.len()
    );
}
