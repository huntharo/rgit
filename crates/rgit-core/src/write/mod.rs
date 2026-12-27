//! Experimental local write operations.
//!
//! Ownership (G1 milestone, see docs/decisions/0003-local-write-lifecycle.md):
//! - `lock`, `failpoint`, this module: integration owner (shared primitives).
//! - `init`, `object`, `index`: repository init, object storage and staging.
//! - `commit`, `refs`: tree/commit creation and reference publication.
//!
//! Invariants every operation preserves:
//! - Capability checks run before the first mutation; unsupported repositories
//!   are refused with a typed error rather than partially written.
//! - Objects are durable before any index or reference names them, and no
//!   published reference ever points at an unavailable object.
//! - Shared files are replaced only via `<path>.lock` then rename; a file is
//!   never rewritten in place. A held lock refuses the operation.

mod am;
pub use am::{AmAction, AmEmpty, AmOptions, AmWhitespace};
mod apply;
pub use apply::{ApplyTarget, PatchMode, ThreeWayApply};
mod bisect;
mod branch;
mod branch_copy;
pub(crate) use branch::native_bytes;
mod branch_tracking;
pub use branch_tracking::{BranchUpstreamOutcome, CheckoutTracking};
mod carried;
mod checkout;
mod commit;
mod commit_all;
pub(crate) mod config;
pub use config::{
    ConfigEdit, ConfigMatch, config_file_append, config_file_change, config_file_change_matching,
    config_file_remove_section,
};
mod cow;
mod failpoint;
pub mod fast_io;
mod hooks;
pub use hooks::{Hook, HookCall, HookRunner};
mod index;
mod index_plumbing;
pub(crate) mod init;
mod lock;
mod merge;
mod merge_tree;
mod notes;
pub use notes::{NoteConflict, NoteEdit, NotesMerge};
pub(crate) mod object;
mod plumbing_write;
mod rebase;
pub mod reflog_expire;
mod refs;
mod refs_migrate;
mod replace;
pub use replace::Replacement;

mod remote;
mod rerere;
mod reset;
mod restore;
pub use restore::PathspecNoMatch;
pub use rm_mv::{RemovalRefusal, RemoveOptions, RemoveOutcome};
mod rm_mv;
pub mod scalar;
mod sharing;
mod sparse_checkout;
mod stash;
mod submodule;
pub(crate) use sparse_checkout::SparseFilterRules;
pub use sparse_checkout::{SparseAction, SparseOptions};
pub(crate) use submodule::checkout_clone as checkout_gitlink_clone;
pub use submodule::{
    PopulatedModule, SubmoduleAdd, SubmoduleRegistered, SubmoduleUpdate, SubmoduleUpdated,
};
mod switch;
mod symbolic_ref;
mod sys;
mod tag;
mod update_ref;
mod worktree;

pub use crate::fsx::Hardening as FilesystemHardening;
pub use bisect::{BisectAction, BisectMark, BisectOutcome, BisectRunner, BisectTerms};
pub use branch::{LocalBranch, LocalRepository, ReftableBranches, Transfer as BranchTransfer};
pub use checkout::{CheckoutOptions, CheckoutStage, SwitchTarget, Switched};
pub use commit::{
    AmendRequest, CommitHooks, CommitOutcome, CommitRequest, CommitSelection, Signature,
};
pub use index::{AddOptions, AddOutcome, AddRefusal};
pub use index_plumbing::{
    CheckoutIndexOptions, CheckoutIndexOutcome, CheckoutIndexStage, IndexEdit, ReadTreeMode,
    ReadTreeOptions, RefreshIssue, RefreshOptions, UpdateIndexOptions,
};
pub use init::{
    InitOptions, InitPublishedError, ObjectFormat, RefFormat, init, init_with_ref_format,
    init_with_sharing,
};
pub use lock::{
    LockPublishedUnreachableError, LockPublishedUnsyncedError, ObservedTarget,
    RenameOutcomeUncertainError,
};
pub use merge::{
    CommitIdentity, EmptyMode, HistoryAction, HistoryEdit, HistoryKind, HistoryOutcome,
    MainlineError, MergePolicy, MergeRequest, MergeSettings, MergeStrategy, MissingCommitIdentity,
    RebaseOptions, ReplayOptions, StrategyOptions,
};
pub use merge_tree::{MergeTree, MergeTreeMessage};
pub use rebase::interactive::Runner as RebaseRunner;
pub use refs::{
    RefExpectation, RefLog, RefLoggedNotPublishedError, RefPublishedUnreachableError,
    RefPublishedUnsyncedError, RefUpdate, ReflogAppendError,
};
pub use remote::RemoteUrls;
pub use rerere::{RerereAction, with_rerere_session};
pub use reset::ResetMode;
pub use stash::{SavedStash, StashFiles, StashPathspecNoMatch};
pub use update_ref::{RefAction, RefCommand, RefEdit, SymbolicEdit};
pub use worktree::{
    PrunedWorktree, ReshareItem, ReshareReport, ReshareSkip, Worktree, WorktreeTarget,
};

pub(crate) use failpoint::hit as failpoint;
pub(crate) use index::{MetadataSnapshot, read_info_metadata};
pub(crate) use lock::{Advisory, LockFile};
pub(crate) use object::{hash_object, read_inspection_loose};
pub(crate) use refs::TransportLog;
#[cfg(not(any(unix, windows)))]
pub(crate) use sys::open_leaf_nofollow;
#[cfg_attr(unix, allow(unused_imports))]
pub(crate) use sys::rename_noreplace;

/// The filesystem guarantee this build's write operations use, selected at
/// compile time: [`FilesystemHardening::Anchored`] on Unix (descriptor-root
/// identity), [`FilesystemHardening::LegacyPath`] elsewhere. There is no
/// runtime fallback between them.
pub fn filesystem_hardening() -> FilesystemHardening {
    crate::fsx::HARDENING
}

/// Publish a user-selected archive or bundle file atomically.
pub fn publish_interchange_file(path: &std::path::Path, bytes: &[u8]) -> Result<(), crate::Error> {
    interchange_file(path, bytes, false)
}

/// Publish a numbered mailbox message without replacing an existing file.
pub fn create_interchange_file(path: &std::path::Path, bytes: &[u8]) -> Result<(), crate::Error> {
    interchange_file(path, bytes, true)
}

fn interchange_file(path: &std::path::Path, bytes: &[u8], new: bool) -> Result<(), crate::Error> {
    use crate::fsx::{Anchor, Kind, Root};

    let leaf = path.file_name().ok_or(crate::Error::UnsupportedCapability(
        "interchange output must name a file",
    ))?;
    let name = branch::native_bytes(leaf)?;
    let parent = path
        .parent()
        .filter(|path| !path.as_os_str().is_empty())
        .unwrap_or(std::path::Path::new("."));
    let directory = Anchor::open(parent, Root::Worktree)?;
    let previous = directory.lstat(&name)?;
    if previous.is_some_and(|meta| !matches!(meta.kind, Kind::File { .. })) {
        return Err(crate::Error::InvalidPath(name));
    }
    let mut lock = LockFile::acquire_at(&directory, &name, crate::fsx::FsyncComponent::Worktree)?;
    if directory.lstat(&name)? != previous {
        return Err(branch::WorkflowError::Conflict(name).into());
    }
    lock.write_all(bytes)?;
    if new {
        return lock.commit_new();
    }
    lock.sync_content()?;
    if directory.lstat(&name)? != previous {
        return Err(branch::WorkflowError::Conflict(name).into());
    }
    lock.publish_synced()
}

/// Publish a diagnostic artifact only if its name is still unused.
pub fn publish_report(
    directory: &std::path::Path,
    name: &str,
    bytes: &[u8],
) -> Result<(), crate::Error> {
    if std::path::Path::new(name).file_name() != Some(std::ffi::OsStr::new(name)) {
        return Err(crate::Error::InvalidPath(name.as_bytes().to_vec()));
    }
    let root = init::open_or_create(directory)?;
    let mut lock = LockFile::acquire_with_mode(
        &root,
        name.as_bytes(),
        0o600,
        crate::fsx::FsyncComponent::Worktree,
    )?;
    lock.write_all(bytes)?;
    lock.commit_new()
}

/// An operator-selected trace sink. Never follow a symlink at the leaf
/// or block opening a FIFO. Trace output is an append-only diagnostic stream.
pub fn open_trace(
    path: &std::path::Path,
    max_files: usize,
) -> Result<Option<(std::fs::File, bool)>, crate::Error> {
    let parent = path
        .parent()
        .filter(|_| path.is_absolute())
        .ok_or(crate::Error::UnsupportedCapability("relative trace path"))?;
    let leaf = path.file_name().ok_or(crate::Error::UnsupportedCapability(
        "missing trace filename",
    ))?;
    let root = crate::fsx::Anchor::open(parent, crate::fsx::Root::ExplicitDiff)?;
    let leaf = branch::native_bytes(leaf)?;
    if matches!(
        root.lstat(&leaf)?.map(|meta| meta.kind),
        Some(crate::fsx::Kind::Dir)
    ) {
        let dir = root.sub(&leaf)?;
        const DISCARD: &[u8] = b"git-trace2-discard";
        if dir.lstat(DISCARD)?.is_some() {
            return Ok(None);
        }
        // Git counts the two dot entries toward the directory limit.
        let full = max_files != 0 && dir.read_dir_types(b"")?.len().saturating_add(2) >= max_files;
        let name = if full {
            DISCARD.to_vec()
        } else {
            format!("rgit-{}", object::unique_suffix()).into_bytes()
        };
        return match dir.create_new(&name, 0o600) {
            Ok(file) => Ok(Some((file, full))),
            Err(crate::Error::AlreadyExists(_)) => Ok(None),
            Err(error) => Err(error),
        };
    }
    let (file, _) = root.open_append(&leaf, 0o600)?;
    Ok(Some((file, false)))
}
