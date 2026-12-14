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
//! are "smudged" (size 0), forcing C Git to compare content, which is a
//! conservative form of Git's `ce_smudge_racily_clean_entry`.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::fs;
mod large;
use std::io::Read;

use crate::conversion::{Config as ConversionConfig, Conversion, has_crlf};
use crate::inspection::{IndexState, Stat, StoredEntry, Time};
use crate::store::attributes::Attribute;

use crate::fsx::{Anchor, Kind, Meta};
use crate::pathspec::{Pathspec, Pathspecs};
use crate::{BStr, Error, ObjectId, ObjectKind, Repository};

/// Maximum bytes cached per staged blob between preflight and installation.
const SINGLE_BLOB_CACHE_LIMIT: usize = 4 * 1024 * 1024;
/// Maximum total bytes cached across a staging batch before falling back to re-read.
const TOTAL_BLOB_CACHE_LIMIT: usize = 16 * 1024 * 1024;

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

    fn get(&mut self, dir: &[u8]) -> Result<Anchor, Error> {
        if dir.is_empty() {
            return Ok(self.root.clone());
        }
        #[cfg(unix)]
        {
            self.cache.get(dir)
        }
        #[cfg(not(unix))]
        {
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
    }

    fn open_read(&mut self, path: &[u8]) -> Result<(fs::File, Meta), Error> {
        match split_parent_leaf(path) {
            (b"", leaf) => self.root.open_read(leaf),
            (parent, leaf) => self.get(parent)?.open_read(leaf),
        }
    }

    fn read_link(&mut self, path: &[u8]) -> Result<Vec<u8>, Error> {
        match split_parent_leaf(path) {
            (b"", leaf) => self.root.read_link(leaf),
            (parent, leaf) => self.get(parent)?.read_link(leaf),
        }
    }
}

fn split_parent_leaf(path: &[u8]) -> (&[u8], &[u8]) {
    match path.iter().rposition(|&byte| byte == b'/') {
        Some(slash) => (&path[..slash], &path[slash + 1..]),
        None => (b"", path),
    }
}

/// Opt-in stat-cache trust policy for `add` (`rgit.trustStatCache=true`),
/// matching `status::stat_cache::StatPolicy` with strict non-racy checking.
struct AddStatPolicy {
    index_seconds: i64,
    trust_ctime: bool,
    minimal: bool,
    filemode: bool,
    symlinks: bool,
}

impl AddStatPolicy {
    fn read(
        repo: &Repository,
        index_modified: std::time::SystemTime,
        config: AddConfig,
    ) -> Result<Self, Error> {
        let index_seconds = match index_modified.duration_since(std::time::UNIX_EPOCH) {
            Ok(age) => i64::try_from(age.as_secs()).unwrap_or(i64::MAX),
            Err(_) => i64::MIN,
        };
        let minimal = repo
            .config_value("core.checkstat")
            .is_some_and(|value| value.eq_ignore_ascii_case(b"minimal"));
        Ok(Self {
            index_seconds,
            trust_ctime: repo.config_bool("core.trustctime")?.unwrap_or(true),
            minimal,
            filemode: config.filemode,
            symlinks: config.symlinks,
        })
    }

    fn unchanged(&self, entry: &StoredEntry, meta: &Meta) -> bool {
        let stat = &entry.stat;
        if entry.stage != 0 || entry.intent_to_add || *stat == Stat::default() {
            return false;
        }
        if i64::from(stat.mtime.secs) >= self.index_seconds {
            return false;
        }
        let kind_matches = match (entry.mode, meta.kind) {
            (0o100644 | 0o100755, Kind::File { executable }) => {
                !self.filemode || executable == (entry.mode == 0o100755)
            }
            (0o120000, Kind::Symlink) => self.symlinks,
            (0o120000, Kind::File { .. }) => !self.symlinks,
            _ => false,
        };
        let truncated = |seconds: i64| seconds as u32;
        if !kind_matches
            || stat.size != meta.len as u32
            || stat.mtime.secs != truncated(meta.mtime.0)
        {
            return false;
        }
        if self.minimal {
            return true;
        }
        if stat.mtime.nsecs != meta.mtime.1 {
            return false;
        }
        if self.trust_ctime
            && (stat.ctime.secs != truncated(meta.ctime.0) || stat.ctime.nsecs != meta.ctime.1)
        {
            return false;
        }
        cfg!(not(unix)) || (stat.ino == meta.id.index as u32 && stat.dev == meta.id.volume as u32)
    }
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
    trust_stat_cache: bool,
    conversion: ConversionConfig,
    resolve_conflicts: bool,
    tracked_only: bool,
    force: bool,
    renormalize: bool,
    chmod: Option<bool>,
    resolved: bool,
    ignore_errors: bool,
}

#[derive(Clone, Copy, Default)]
struct Tracked {
    stage0: Option<usize>,
    conflicted: bool,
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

/// Everything decided in preflight, ready to publish.
pub(super) struct Prepared {
    pub(super) snapshot: Option<Vec<u8>>,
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
    fn read(
        &self,
        worktree: &Anchor,
        hash: crate::store::HashKind,
    ) -> Result<std::borrow::Cow<'_, [u8]>, Error> {
        let (data, _, _) = read_worktree(worktree, &self.path, self.symlink)?;
        if let Some(filtered) = &self.filtered {
            if super::hash_object(hash, ObjectKind::Blob, &data)? != filtered.input {
                return Err(refuse(AddRefusal::ChangedWhileReading(self.path.clone())));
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
        for blob in &prepared.blobs {
            if seen.insert(blob.id) {
                if blob.stream {
                    if !self.object_is_durable(&anchors.common, &blob.id)? {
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
            trust_stat_cache: flag("rgit.truststatcache", false)?,
            conversion: ConversionConfig::read(&self.inner)?,
            intent_to_add: false,
            resolve_conflicts: false,
            tracked_only: false,
            force: false,
            renormalize: false,
            chmod: None,
            resolved: false,
            ignore_errors: false,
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

        let Some(prepared) = self.prepare_add(anchors, selection, config, sparse, true)? else {
            return Ok(None);
        };
        let hash = prepared.state.hash;
        let expected = prepared
            .snapshot
            .as_ref()
            .map(|bytes| crate::inspection::hash_bytes(hash, bytes).map(ObjectId::oid))
            .transpose()?;
        let mut actions = Vec::new();
        let mut paths = BTreeMap::new();
        for blob in &prepared.blobs {
            let oid = blob.id.oid();
            if paths.insert(oid, blob).is_none() {
                actions.push(ObjectAction::Install(oid));
            }
        }
        let effects = write_plan::plan(true, hash, &actions, Publication::Index { expected })?;
        let mut packed = false;
        let mut loose_installed = false;
        let mut contents = None;
        let mut lock = None;
        let invalid_plan = || Error::from(rgit_kernel::KernelError::InvalidWritePlan);
        for effect in effects {
            match effect {
                Effect::Preflight => {
                    if prepared.changed {
                        contents = Some(crate::index_ext::policy::finish_with(
                            &self.inner,
                            anchors.git,
                            prepared.snapshot.as_deref(),
                            encode_index(&prepared.state)?,
                            crate::SplitRequest::Config,
                            crate::UntrackedRequest::Config,
                        )?);
                    }
                }
                Effect::InstallObject(oid) => {
                    let blob = paths.get(&oid).ok_or_else(invalid_plan)?;
                    if blob.stream {
                        // Coalesce all missing large blobs in one self-contained pack.
                        if !packed {
                            let mut large_blobs = Vec::new();
                            for &candidate in paths.values() {
                                if candidate.stream
                                    && !self.object_is_durable(anchors.common, &candidate.id)?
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
                    )?);
                }
                Effect::CompareUnderLock {
                    target: Target::Index,
                    expected,
                } => {
                    let current = read_index_bytes(anchors.git)?.map(|(bytes, _)| bytes);
                    let actual = current
                        .as_ref()
                        .map(|bytes| crate::inspection::hash_bytes(hash, bytes).map(ObjectId::oid))
                        .transpose()?;
                    if actual != expected || current != prepared.snapshot {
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
                    lock.write_all(contents.as_deref().ok_or_else(invalid_plan)?)?;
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
        let read = read_index_bytes(anchors.git)?;
        let mut state = self.decode_read_index(read.as_ref())?;
        let snapshot = read.map(|(bytes, _)| bytes);
        state.version = self.index_write_version(snapshot.as_deref())?;
        // Like C Git, info/ is read from the common directory only. A
        // symlinked or special info/ is refused rather than read through
        // (or silently treated as absent).
        let (info_exclude, info_attributes) = read_info_metadata(anchors.common)?;

        let mut tracked: BTreeMap<Vec<u8>, Tracked> = BTreeMap::new();
        for (position, entry) in state.entries.iter().enumerate() {
            let slot = tracked.entry(entry.path.clone()).or_default();
            if entry.stage == 0 {
                slot.stage0 = Some(position);
            } else {
                slot.conflicted = true;
            }
        }

        for row in selection.parent {
            // An absent index slot still counts as tracked for this invocation.
            // A missing worktree file remains absent in the published index.
            tracked.entry(row.path.clone()).or_default();
        }
        // Snapshot every metadata file a lookup can consult before use.
        let mut metadata = MetadataSnapshot::new(config.ignorecase, info_exclude, info_attributes);
        for path in pathspecs {
            for ancestor in super::branch::parents(path) {
                if tracked
                    .get(ancestor)
                    .and_then(|slot| slot.stage0)
                    .is_some_and(|i| state.entries[i].mode == crate::submodule::GITLINK)
                {
                    return Err(refuse(AddRefusal::InsideSubmodule(
                        path.clone(),
                        ancestor.to_vec(),
                    )));
                }
            }
        }
        metadata.prescan(wt, pathspecs, &tracked, config.tracked_only)?;

        // Expand pathspecs into tracked paths to refresh and new paths.
        let mut selected: BTreeSet<Vec<u8>> = BTreeSet::new();
        let mut fresh: BTreeSet<Vec<u8>> = BTreeSet::new();
        let mut expander = Expander {
            snapshot: &metadata,
            wt,
            state: &state,
            tracked: &tracked,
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
        if let Some(filter) = selection.filter {
            let mut hits = vec![false; filter.items().len()];
            for path in selected.iter().chain(fresh.iter()) {
                filter.matches_marking(path, &mut hits)?;
            }
            if let Some(item) = filter.first_unmatched(&hits) {
                return Err(refuse(AddRefusal::PathspecNoMatch(item.canonical())));
            }
        }

        for entry in &state.entries {
            if entry.stage == 0
                && !entry.intent_to_add
                && entry.mode & 0o170000 == 0o100000
                && entry.path.rsplit(|&byte| byte == b'/').next() == Some(b".gitattributes")
                && metadata.bytes(&entry.path).is_none()
                && crate::status::tracked_parents(wt, &entry.path, |_| Ok(()))?
            {
                let object = self.read_object_at(anchors.common, entry.id)?;
                if object.kind != rgit_kernel::oid::ObjectKind::Blob {
                    return Err(crate::inspection::store_corrupt(
                        "index attribute object is not a blob",
                    ));
                }
                if object.data.len() as u64 > METADATA_LIMIT {
                    return Err(Error::UnsupportedCapability("oversized indexed attributes"));
                }
                metadata.insert(entry.path.clone(), object.data);
            }
        }

        // Read, check and hash everything that will be staged.
        let mut outcome = AddOutcome::default();
        let mut changes: BTreeMap<Vec<u8>, Change> = BTreeMap::new();
        let big_file_threshold = self.big_file_threshold()?;
        let mut filter_bytes = 0usize;
        let mut cached_bytes = 0usize;
        let mut dirs = WorktreeDirs::new(wt);
        let mut read_buf = Vec::new();
        let stat_policy = if config.trust_stat_cache
            && snapshot.is_some()
            && !config.renormalize
            && !config.resolved
            && config.chmod.is_none()
        {
            Some(AddStatPolicy::read(self, state.modified, config)?)
        } else {
            None
        };
        #[cfg(target_os = "macos")]
        let mut apfs_guard = stat_policy
            .as_ref()
            .map(|_| crate::status::apfs::Inspection::new(self, wt, anchors.git, state.modified));

        let candidates = selected
            .iter()
            .map(|path| (path, true))
            .chain(fresh.iter().map(|path| (path, false)));
        for (path, is_tracked) in candidates {
            if config.intent_to_add && is_tracked {
                continue;
            }
            let slot = tracked.get(path).copied();
            let existing_entry = slot
                .and_then(|s| s.stage0)
                .map(|position| &state.entries[position]);
            let conflicted = slot.is_some_and(|s| s.conflicted);
            let gitlink =
                existing_entry.is_some_and(|entry| entry.mode == crate::submodule::GITLINK);
            if gitlink
                || (!is_tracked && lstat_absent(wt, path)?.is_some_and(|m| m.kind == Kind::Dir))
            {
                if config.intent_to_add {
                    return Err(Error::UnsupportedCapability("intent-to-add gitlink"));
                }
                let Some(child) = crate::submodule::open_child(wt, anchors.common, path)? else {
                    if gitlink && wt.lstat(path)?.is_some() {
                        // An unpopulated directory has no HEAD to refresh.
                        continue;
                    }
                    return Err(refuse(AddRefusal::Submodule(path.clone())));
                };
                let id = child
                    .inner
                    .head_id()?
                    .map(ObjectId::from)
                    .ok_or_else(|| refuse(AddRefusal::NestedRepository(path.clone())))?;
                if child.object_hash() != state.hash {
                    return Err(Error::UnsupportedCapability(
                        "gitlink object format mismatch",
                    ));
                }
                if !gitlink {
                    outcome.embedded.push(path.clone());
                }
                changes.insert(
                    path.clone(),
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
                );
                continue;
            }
            let probe = probe_path(&mut dirs, path, is_tracked)?;
            let Some((kind, before)) = probe else {
                changes.insert(path.clone(), Change::Remove);
                continue;
            };
            let symlink = kind == DiskKind::Symlink;
            let existing_mode = existing_entry.map(|entry| entry.mode);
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
                changes.insert(
                    path.clone(),
                    Change::Stage {
                        mode: index_mode(executable),
                        id: super::hash_object(state.hash, ObjectKind::Blob, &[])?,
                        stat: Stat::default(),
                        symlink,
                        conversion: Conversion::IDENTITY,
                        keep_crlf: false,
                        filtered: None,
                        cached: Some(Vec::new()),
                        stream: false,
                        needs_blob: true,
                    },
                );
                continue;
            }
            let mut attributes = BTreeMap::new();
            let conversion = if link_mode {
                Conversion::IDENTITY
            } else {
                attributes = metadata.attributes(path)?;
                let attr = attributes.get(b"filter".as_slice());
                if !crate::filter::enabled()
                    && matches!(attr, Some(Attribute::Set | Attribute::Value(_)))
                {
                    return Err(refuse(AddRefusal::Conversion {
                        path: path.clone(),
                        reason: "a filter driver",
                    }));
                }
                Conversion::new(config.conversion, &attributes)?
            };
            let has_filter = attributes.contains_key(b"filter".as_slice());
            // Opt-in stat-cache trust (`rgit.trustStatCache=true`): skip reading
            // provably unchanged, non-racy stage-0 tracked files.
            if is_tracked
                && !conflicted
                && !conversion.active()
                && !has_filter
                && let (Some(policy), Some(entry)) = (&stat_policy, existing_entry)
                && policy.unchanged(entry, &before)
            {
                #[cfg(target_os = "macos")]
                let stat_safe = apfs_guard.as_mut().is_some_and(|apfs| {
                    let row = crate::store::index::EntryRef {
                        path: &entry.path,
                        mode: entry.mode,
                        id: entry.id,
                        stage: entry.stage,
                        assume_valid: entry.assume_valid,
                        skip_worktree: entry.skip_worktree,
                        intent_to_add: entry.intent_to_add,
                        stat: entry.stat,
                    };
                    apfs.unchanged(row, config.filemode) || apfs.permits_stat_trust(row)
                });
                #[cfg(not(target_os = "macos"))]
                let stat_safe = true;
                if stat_safe {
                    continue;
                }
            }
            if !symlink
                && !config.resolved
                && !conversion.active()
                && !has_filter
                && before.len > big_file_threshold as u64
            {
                let (id, stat, executable) = large::preflight(wt, path, before, state.hash)?;
                let mode = index_mode(executable);
                if is_tracked
                    && !conflicted
                    && let Some(entry) = existing_entry
                    && !entry.intent_to_add
                    && entry.id == id
                    && entry.mode == mode
                {
                    if entry.stat != stat {
                        changes.insert(path.clone(), Change::RefreshStat { stat });
                    }
                    continue;
                }
                let needs_blob = !existing_entry
                    .is_some_and(|entry| !conflicted && !entry.intent_to_add && entry.id == id);
                changes.insert(
                    path.clone(),
                    Change::Stage {
                        mode,
                        id,
                        stat,
                        symlink,
                        conversion,
                        keep_crlf: false,
                        filtered: None,
                        cached: None,
                        stream: true,
                        needs_blob,
                    },
                );
                continue;
            }
            let (stat, executable) =
                match read_worktree_into(&mut dirs, path, before, symlink, &mut read_buf) {
                    Err(Error::Io(error))
                        if config.ignore_errors
                            && error.kind() == std::io::ErrorKind::PermissionDenied =>
                    {
                        outcome.skipped.push((path.clone(), error.to_string()));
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
                    return Err(refuse(AddRefusal::Unresolved(path.clone())));
                }
            }
            let mode = index_mode(executable);
            // Fast path: no conversion and no filter driver — hash the reused
            // scratch buffer directly without allocating for unchanged files.
            if !conversion.active() && !has_filter {
                observe_io("add-blob-hash", 1);
                let id = super::hash_object(state.hash, ObjectKind::Blob, &read_buf)?;
                if is_tracked
                    && !conflicted
                    && let Some(entry) = existing_entry
                    && !entry.intent_to_add
                    && entry.id == id
                    && entry.mode == mode
                {
                    if entry.stat != stat {
                        changes.insert(path.clone(), Change::RefreshStat { stat });
                    }
                    continue;
                }
                let needs_blob = !existing_entry
                    .is_some_and(|entry| !conflicted && !entry.intent_to_add && entry.id == id);
                let cached = if needs_blob
                    && cache_blobs
                    && read_buf.len() <= SINGLE_BLOB_CACHE_LIMIT
                    && cached_bytes.saturating_add(read_buf.len()) <= TOTAL_BLOB_CACHE_LIMIT
                {
                    cached_bytes += read_buf.len();
                    Some(read_buf.clone())
                } else {
                    None
                };
                changes.insert(
                    path.clone(),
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
                );
                continue;
            }
            let data = read_buf.clone();
            let output = crate::filter::clean(
                &self.inner,
                attributes.get(b"filter".as_slice()),
                path,
                &data,
            )?;
            let (data, filter_input) = match output {
                Some(output) if output != data => {
                    let input = super::hash_object(state.hash, ObjectKind::Blob, &data)?;
                    (output, Some(input))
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
                let object = self.read_object_at(anchors.common, entry.id)?;
                if object.kind != rgit_kernel::oid::ObjectKind::Blob {
                    return Err(crate::inspection::store_corrupt(
                        "index conversion object is not a blob",
                    ));
                }
                keep_crlf = has_crlf(&object.data);
            }
            let (canonical, warning) = conversion.clean(decoded, keep_crlf, true)?;
            if let Some(warning) = warning {
                outcome.warnings.push((path.clone(), warning));
            }
            observe_io("add-blob-hash", 1);
            let id = super::hash_object(state.hash, ObjectKind::Blob, &canonical)?;
            if is_tracked
                && !conflicted
                && let Some(entry) = existing_entry
                && !entry.intent_to_add
                && entry.id == id
                && entry.mode == mode
            {
                if entry.stat != stat {
                    changes.insert(path.clone(), Change::RefreshStat { stat });
                }
                continue;
            }
            let needs_blob = !existing_entry
                .is_some_and(|entry| !conflicted && !entry.intent_to_add && entry.id == id);
            let (filtered, cached) = match filter_input {
                Some(input) => {
                    filter_bytes = filter_bytes.saturating_add(canonical.len());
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
                        && cache_blobs
                        && canonical.len() <= SINGLE_BLOB_CACHE_LIMIT
                        && cached_bytes.saturating_add(canonical.len()) <= TOTAL_BLOB_CACHE_LIMIT
                    {
                        cached_bytes += canonical.len();
                        Some(canonical)
                    } else {
                        None
                    };
                    (None, cached)
                }
            };
            if filter_bytes > crate::filter::OUTPUT_LIMIT {
                return Err(Error::UnsupportedCapability(
                    "staged filter output exceeds byte limit",
                ));
            }
            changes.insert(
                path.clone(),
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
            );
        }

        // Directory/file replacement, as `git add` does with OK_TO_REPLACE.
        let staged_paths: Vec<Vec<u8>> = changes
            .iter()
            .filter(|(_, change)| matches!(change, Change::Stage { .. }))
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
                    .range(prefix.clone()..)
                    .take_while(|(candidate, _)| candidate.starts_with(&prefix))
                    .map(|(candidate, _)| candidate.clone()),
            );
            for victim in displaced {
                let Some(slot) = tracked.get(&victim) else {
                    continue;
                };
                check_replaceable(&state, &victim, *slot, config.resolve_conflicts)?;
                changes.entry(victim).or_insert(Change::Remove);
            }
        }

        // Classify and drop no-op restages.
        changes.retain(|path, change| {
            let existing = tracked
                .get(path)
                .and_then(|slot| slot.stage0)
                .map(|position| &state.entries[position]);
            if tracked.get(path).is_some_and(|slot| slot.conflicted) {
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

        let changed = !changes.is_empty()
            || snapshot.as_deref().is_some_and(|bytes| {
                let version = bytes.get(7).copied();
                version != Some(state.version) && (version == Some(4) || state.version != 2)
            });
        if changed {
            apply_changes(
                &mut state,
                &changes,
                snapshot.is_some(),
                config.intent_to_add,
            );
        }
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
            state,
            blobs,
            outcome,
            changed,
        }))
    }

    /// True if `id` is already stored durably: an existing loose object is
    /// verified (inflated and hashed) and synced first; packed/alternate
    /// objects are assumed durable.
    fn object_is_durable(&self, common: &Anchor, id: &ObjectId) -> Result<bool, Error> {
        if super::object::existing_loose(&common.sub(b"objects")?, id)? {
            return Ok(true);
        }
        Ok(!id.is_empty_tree() && self.object_is_present_at(common, *id)?)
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
    enum Payload<'a> {
        Borrowed(&'a [u8]),
        Owned(Vec<u8>),
    }
    impl Payload<'_> {
        fn as_slice(&self) -> &[u8] {
            match self {
                Self::Borrowed(bytes) => bytes,
                Self::Owned(bytes) => bytes,
            }
        }
    }
    let mut payloads: Vec<(ObjectId, Payload<'_>)> = Vec::with_capacity(blobs.len());
    for &blob in blobs {
        let payload = if intent_to_add {
            Payload::Borrowed(&[])
        } else if let Some(cached) = blob.cached.as_deref() {
            Payload::Borrowed(cached)
        } else {
            let data = blob.read(worktree, hash)?;
            observe_io("add-blob-hash", 1);
            if super::hash_object(hash, ObjectKind::Blob, &data)? != blob.id {
                return Err(refuse(AddRefusal::ChangedWhileReading(blob.path.clone())));
            }
            match data {
                std::borrow::Cow::Borrowed(bytes) => Payload::Borrowed(bytes),
                std::borrow::Cow::Owned(bytes) => Payload::Owned(bytes),
            }
        };
        payloads.push((blob.id, payload));
    }
    let batch: Vec<super::object::BatchObject<'_>> = payloads
        .iter()
        .map(|(id, payload)| super::object::BatchObject {
            id: *id,
            kind: ObjectKind::Blob,
            data: payload.as_slice(),
        })
        .collect();
    super::object::install_batch_shared(common, hash, &batch, sharing)
}

/// The policy roots of one `add`, opened before its first mutation.
struct AddAnchors<'a> {
    worktree: &'a Anchor,
    git: &'a Anchor,
    common: &'a Anchor,
}

fn check_replaceable(
    state: &IndexState,
    path: &[u8],
    slot: Tracked,
    resolve_conflicts: bool,
) -> Result<(), Error> {
    if slot.conflicted && !resolve_conflicts {
        return Err(Error::UnmergedIndex);
    }
    if let Some(position) = slot.stage0 {
        let entry = &state.entries[position];
        if entry.skip_worktree {
            return Err(refuse(AddRefusal::SkipWorktree(path.to_vec())));
        }
        if entry.assume_valid {
            return Err(refuse(AddRefusal::AssumeUnchanged(path.to_vec())));
        }
    }
    Ok(())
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
    had_index: bool,
    intent_to_add: bool,
) {
    smudge_racy_entries(state, had_index);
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
}

pub(super) fn smudge_racy_entries(state: &mut IndexState, had_index: bool) {
    // Racy-git: entries we keep but did not restage, modified in the same
    // second as (or after) the old index was written, must not look clean
    // against the newer index file. Size 0 forces a content comparison.
    let racy_second =
        had_index.then(
            || match state.modified.duration_since(std::time::UNIX_EPOCH) {
                Ok(duration) => duration.as_secs() as i64,
                Err(error) => {
                    -(error.duration().as_secs() as i64)
                        - i64::from(error.duration().subsec_nanos() != 0)
                }
            },
        );
    for entry in &mut state.entries {
        if let Some(second) = racy_second
            && entry.stage == 0
            && entry.mode != 0o160000
            && !entry.assume_valid
            && !entry.skip_worktree
            && !entry.intent_to_add
            && i64::from(entry.stat.mtime.secs) >= second
        {
            entry.stat.size = 0;
        }
    }
}

/// With `core.ignorecase`/`core.precomposeUnicode`, refuse a new path whose
/// case-folded spelling (or that of a leading directory) matches a different
/// existing spelling, and new names that are not precomposed (NFC).
fn check_spelling(
    state: &IndexState,
    tracked: &BTreeMap<Vec<u8>, Tracked>,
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
    if !config.ignorecase {
        return Ok(());
    }
    let mut spellings: HashMap<Vec<u8>, Vec<u8>> = HashMap::new();
    let mut record = |path: &[u8]| -> Result<(), Vec<u8>> {
        let mut prefixes: Vec<&[u8]> = path
            .iter()
            .enumerate()
            .filter(|(_, byte)| **byte == b'/')
            .map(|(offset, _)| &path[..offset])
            .collect();
        prefixes.push(path);
        for prefix in prefixes {
            let folded = prefix.to_ascii_lowercase();
            match spellings.get(&folded) {
                Some(existing) if existing.as_slice() != prefix => return Err(prefix.to_vec()),
                Some(_) => {}
                None => {
                    spellings.insert(folded, prefix.to_vec());
                }
            }
        }
        Ok(())
    };
    for entry in &state.entries {
        let path = &entry.path;
        if changes
            .get(path)
            .is_some_and(|change| matches!(change, Change::Remove))
        {
            continue;
        }
        let _ = record(path);
    }
    for path in new {
        if record(path).is_err() {
            return Err(refuse(AddRefusal::Spelling(path.clone())));
        }
    }
    Ok(())
}

struct Expander<'a> {
    snapshot: &'a MetadataSnapshot,
    wt: &'a Anchor,
    state: &'a IndexState,
    tracked: &'a BTreeMap<Vec<u8>, Tracked>,
    config: AddConfig,
    sparse: Option<super::sparse_checkout::SparseMatcher<'a>>,
    selected: &'a mut BTreeSet<Vec<u8>>,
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

impl Expander<'_> {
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
        let exact = self.tracked.get(spec).map(|slot| (spec.to_vec(), *slot));
        let under = self
            .tracked
            .range(prefix.clone()..)
            .take_while(|(path, _)| path.starts_with(&prefix))
            .map(|(path, slot)| (path.clone(), *slot));
        for (path, slot) in exact.into_iter().chain(under) {
            if !self.selects(&path)? {
                continue;
            }
            if self
                .sparse
                .as_mut()
                .map(|rules| rules.includes(&path))
                .transpose()?
                == Some(false)
                && !slot.conflicted
            {
                if path == spec {
                    return Err(refuse(AddRefusal::SkipWorktree(path)));
                }
                any_sparse = true;
                continue;
            }
            any_tracked = true;
            if self.config.resolved && !slot.conflicted {
                continue;
            }
            check_replaceable(self.state, &path, slot, self.config.resolve_conflicts)?;
            self.selected.insert(path);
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
        if !spec.is_empty()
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
                .is_some_and(|i| self.state.entries[i].mode == crate::submodule::GITLINK)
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
            if let Some(slot) = self.tracked.get(&prefix)
                && let Some(position) = slot.stage0
                && self.state.entries[position].mode == 0o160000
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

    /// Collect untracked, unignored files and symlinks below `spec`. Tracked
    /// paths are handled separately, so ignored directories still have their
    /// tracked contents refreshed. Untracked special files are skipped, as Git
    /// does during a directory walk.
    fn walk(&mut self, spec: &[u8]) -> Result<(), Error> {
        let mut pending = vec![spec.to_vec()];
        while let Some(directory) = pending.pop() {
            self.snapshot.check(&directory, true)?;
            for (name, kind) in self.wt.read_dir(&directory)? {
                if directory.is_empty() && name == b".git" {
                    continue;
                }
                let mut path = directory.clone();
                if !path.is_empty() {
                    path.push(b'/');
                }
                path.extend_from_slice(&name);
                match kind {
                    Kind::Dir => {
                        if self
                            .sparse
                            .as_mut()
                            .map(|rules| rules.visits_directory(&path))
                            .transpose()?
                            == Some(false)
                        {
                            continue;
                        }
                        if let Some(slot) = self.tracked.get(&path)
                            && let Some(position) = slot.stage0
                            && self.state.entries[position].mode == 0o160000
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
                                .range(prefix.clone()..)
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
                        if has_git_marker(self.wt, &path)? {
                            if self.selects(&path)? {
                                self.fresh.insert(path);
                            }
                            continue;
                        }
                        pending.push(path);
                    }
                    Kind::File { .. } | Kind::Symlink => {
                        if self
                            .sparse
                            .as_mut()
                            .map(|rules| rules.includes(&path))
                            .transpose()?
                            == Some(false)
                            || self.tracked.contains_key(&path)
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
        && let Ok(dir) = dirs.get(parent)
    {
        return match lstat_absent(&dir, leaf)? {
            None => vanished(),
            Some(meta) => match disk_kind(meta.kind) {
                Some(DiskKind::Directory) => vanished(),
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
            Some(DiskKind::Directory) => vanished(),
            Some(kind) => Ok(Some((kind, meta))),
            None => Err(refuse(AddRefusal::SpecialFile(path.to_vec()))),
        };
    }
    vanished()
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
            .get(parent)
            .ok()
            .and_then(|dir| lstat_absent(&dir, leaf).ok().flatten());
        if after != Some(before) {
            return Err(changed());
        }
        buf.extend_from_slice(&target);
        return Ok((stat_of_link(&before), false));
    }
    let mut file = open_regular_with(dirs, path, before)?;
    let opened = before;
    if let Ok(len) = usize::try_from(opened.len) {
        buf.reserve(len);
    }
    file.read_to_end(buf)?;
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

/// Stat data for a symlink entry from its no-follow `lstat` through the
/// anchor. Ownership is not part of [`Meta`]; it is recorded as 0, which only
/// makes C Git re-check the link's content.
fn stat_of_link(meta: &Meta) -> Stat {
    // Truncation to 32 bits matches Git's on-disk index fields.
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
        uid: 0,
        gid: 0,
        size: meta.len as u32,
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

/// Anchored metadata retained for the duration of one operation.
pub(crate) struct MetadataSnapshot {
    fold: bool,
    scanned: HashSet<Vec<u8>>,
    files: BTreeMap<Vec<u8>, Vec<u8>>,
    ignore: BTreeMap<Vec<u8>, crate::store::ignore::IgnoreRules>,
    attributes: BTreeMap<Vec<u8>, crate::store::attributes::AttributeRules>,
    info_exclude: Option<crate::store::ignore::IgnoreRules>,
    info_attributes: Option<crate::store::attributes::AttributeRules>,
}

impl MetadataSnapshot {
    pub(crate) fn new(
        fold: bool,
        info_exclude: Option<Vec<u8>>,
        info_attributes: Option<Vec<u8>>,
    ) -> Self {
        Self {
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
    fn prescan(
        &mut self,
        wt: &Anchor,
        pathspecs: &[Vec<u8>],
        tracked: &BTreeMap<Vec<u8>, Tracked>,
        tracked_only: bool,
    ) -> Result<(), Error> {
        let mut dirs = WorktreeDirs::new(wt);
        let mut checked: HashMap<Vec<u8>, bool> = HashMap::new();
        self.read_directory_in(wt, b"")?;
        checked.insert(Vec::new(), true);
        let mut seen = 0usize;
        for spec in pathspecs {
            if !self.read_ancestors_cached(&mut dirs, &mut checked, spec, true)? {
                continue;
            }
            let mut prefix = spec.clone();
            if !prefix.is_empty() {
                prefix.push(b'/');
            }
            for (path, _) in tracked
                .range(prefix.clone()..)
                .take_while(|(path, _)| path.starts_with(&prefix))
            {
                self.read_ancestors_cached(&mut dirs, &mut checked, path, false)?;
            }
            if tracked_only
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
                for (name, kind) in wt.read_dir(&directory)? {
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
                    if let Ok(handle) = dirs.get(&path) {
                        self.read_directory_in(&handle, &path)?;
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
        Ok(())
    }

    /// Read the leading directories of `path` (and `path` itself when
    /// `include_self`), reusing cached ancestor checks and held directory
    /// handles so each unique directory is stat'd and read at most once.
    fn read_ancestors_cached(
        &mut self,
        dirs: &mut WorktreeDirs<'_>,
        checked: &mut HashMap<Vec<u8>, bool>,
        path: &[u8],
        include_self: bool,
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
            let (parent, leaf) = split_parent_leaf(&directory);
            let parent_handle = dirs.get(parent)?;
            let real = matches!(
                lstat_absent(&parent_handle, leaf)?,
                Some(meta) if meta.kind == Kind::Dir
            );
            checked.insert(directory.clone(), real);
            if real {
                let handle = dirs.get(&directory)?;
                self.read_directory_in(&handle, &directory)?;
            } else {
                // Lookups may still name it; it holds no metadata files.
                for rest in position..parts.len() {
                    self.scanned.insert(parts[..=rest].join(&b'/'));
                }
                return Ok(false);
            }
        }
        Ok(true)
    }

    fn read_directory_in(&mut self, handle: &Anchor, directory: &[u8]) -> Result<(), Error> {
        if !self.scanned.insert(directory.to_vec()) {
            return Ok(());
        }
        for name in [&b".gitignore"[..], b".gitattributes"] {
            if let Some(bytes) = read_metadata_leaf(handle, name)? {
                self.insert(join(directory, name), bytes);
            }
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
        self.scanned.contains(directory)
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

    pub(crate) fn attributes(&self, path: &[u8]) -> Result<BTreeMap<Vec<u8>, Attribute>, Error> {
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

/// Read one metadata file through `anchor` without following a symlink
/// (final or ancestor) or blocking on a FIFO. Absent is `None`; anything but
/// a regular file within the size limit, as seen on the opened handle, is
/// refused.
fn read_metadata_leaf(anchor: &Anchor, rel: &[u8]) -> Result<Option<Vec<u8>>, Error> {
    let refused =
        || Error::UnsupportedCapability("symlink, special or oversized attribute/ignore file");
    let (file, meta) = match anchor.open_read(rel) {
        Ok(opened) => opened,
        Err(error) => {
            return match lstat_absent(anchor, rel)? {
                None => Ok(None),
                Some(meta) if !matches!(meta.kind, Kind::File { .. }) => Err(refused()),
                Some(_) => Err(error),
            };
        }
    };
    if meta.len > METADATA_LIMIT {
        return Err(refused());
    }
    let mut bytes = Vec::new();
    file.take(METADATA_LIMIT + 1).read_to_end(&mut bytes)?;
    if bytes.len() as u64 > METADATA_LIMIT {
        return Err(refused());
    }
    Ok(Some(bytes))
}

/// Raw index bytes and modification time, read through the Git directory
/// anchor (no-follow, non-blocking, regular files only); `None` if there is
/// no index.
pub(crate) fn read_index_bytes(
    git: &Anchor,
) -> Result<Option<(Vec<u8>, std::time::SystemTime)>, Error> {
    match git.lstat(b"index")? {
        None => return Ok(None),
        Some(meta) if !matches!(meta.kind, Kind::File { .. }) => {
            return Err(Error::UnsupportedCapability(
                "symlink or special index file",
            ));
        }
        Some(_) => {}
    }
    let (mut file, _) = match git.open_read(b"index") {
        Ok(opened) => opened,
        Err(_) if git.lstat(b"index")?.is_none() => return Ok(None),
        Err(Error::UnsupportedCapability(_)) => {
            return Err(Error::UnsupportedCapability(
                "symlink or special index file",
            ));
        }
        Err(error) => return Err(error),
    };
    let modified = file.metadata()?.modified()?;
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes)?;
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
