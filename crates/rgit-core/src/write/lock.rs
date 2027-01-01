//! Git-compatible `<path>.lock` files with atomic publication.
//!
//! The anchored form holds the parent directory from exclusive creation to
//! publication or cleanup. Unix uses the lock leaf relative to that directory
//! after checking its identity. Windows opens the lock with DELETE access
//! and denies delete sharing, then renames or deletes the held file itself.
//!
//! A post-publication error reports a failed sync or a target observation
//! which could not confirm the new file is still visible from the root.
//! Publication is never rolled back.

use std::fs::{File, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use crate::Error;
use crate::fsx::{Anchor, FsyncComponent};

/// A private writer domain. The kernel releases ownership on process exit.
/// The inode can survive a crash. Its existence never implies ownership.
pub(crate) struct Advisory<'a> {
    root: &'a Anchor,
    name: Vec<u8>,
    identity: Identity,
    _file: File,
    created: bool,
}

impl<'a> Advisory<'a> {
    /// Optional cache readers probe without ever creating a guard.
    #[cfg(target_os = "macos")]
    pub(crate) fn busy(root: &Anchor, target: &[u8]) -> Result<bool, Error> {
        let name = [b".guard-".as_slice(), target].concat();
        let Some(meta) = root.lstat(&name)? else {
            return Ok(false);
        };
        let (file, opened) = root.open_read(&name)?;
        if opened.id != meta.id || file.try_lock_shared().is_err() {
            return Ok(true);
        }
        let current = root.lstat(&name);
        let _ = file.unlock();
        Ok(current?.is_none_or(|current| current.id != opened.id))
    }

    pub(crate) fn acquire(root: &'a Anchor, target: &[u8]) -> Result<Self, Error> {
        // Respect a foreign / older writer. Never break a legacy lock.
        let legacy = [target, b".lock"].concat();
        if root.lstat(&legacy)?.is_some() {
            return Err(Error::Locked(display(root, &legacy)));
        }
        let name = [b".guard-".as_slice(), target].concat();
        #[cfg(not(windows))]
        let (file, created) = root.open_append(&name, 0o666)?;
        #[cfg(windows)]
        let (file, created) = match root.create_new(&name, 0o666) {
            Ok(file) => (file, true),
            Err(Error::AlreadyExists(_)) => (root.open_read(&name)?.0, false),
            Err(error) => return Err(error),
        };
        Self::lock_inode(root, name, file, created)
    }

    /// Hold a known private inode through cleanup without creating a guard
    /// or taking responsibility for unlinking it on drop.
    pub(super) fn claim_existing(
        root: &'a Anchor,
        name: &[u8],
        id: crate::fsx::FileId,
    ) -> Result<Self, Error> {
        let (file, meta) = root.open_read(name)?;
        if meta.id != id {
            return Err(Error::Locked(display(root, name)));
        }
        Self::lock_inode(root, name.to_vec(), file, false)
    }

    fn lock_inode(
        root: &'a Anchor,
        name: Vec<u8>,
        file: File,
        created: bool,
    ) -> Result<Self, Error> {
        let identity = Identity::of_file(&file)?;
        file.try_lock().map_err(|err| match err {
            std::fs::TryLockError::WouldBlock => Error::Locked(display(root, &name)),
            std::fs::TryLockError::Error(e) => Error::Io(e),
        })?;
        let guard = Self {
            root,
            identity,
            name,
            _file: file,
            created,
        };
        // A previous holder may have unlinked the inode after we opened
        // it but before try_lock. Never enter on a detached descriptor.
        guard.confirm_ownership()?;
        Ok(guard)
    }

    pub(crate) fn confirm_ownership(&self) -> Result<(), Error> {
        if self
            .root
            .lstat(&self.name)?
            .is_some_and(|meta| Identity::of_id(meta.id) == Some(self.identity))
        {
            Ok(())
        } else {
            Err(Error::Locked(display(self.root, &self.name)))
        }
    }
}

impl Drop for Advisory<'_> {
    fn drop(&mut self) {
        // While still locked, only remove an inode we created ourselves.
        if self.created && self.confirm_ownership().is_ok() {
            let _ = self.root.unlink(&self.name);
        }
        // A sibling thread's fork can keep flock(2) alive after close until
        // exec. Explicit unlock releases it immediately across duplicates.
        let _ = self._file.unlock();
    }
}

/// An exclusively created `<target>.lock`. Content is written to the lock,
/// flushed to stable storage, then renamed over the target. Dropping an
/// uncommitted lock removes it only if the path still names the file this
/// writer created, so cleanup never unlinks another writer's lock. A crash
/// leaves the lock (as with C Git), which refuses later writers until removed;
/// the target is never partially written.
pub(crate) struct LockFile<'a> {
    location: Location<'a>,
    file: Option<LockHandle>,
    identity: Identity,
    /// Set once the lock path has been renamed away (or must not be touched).
    released: bool,
    private: Option<Arc<Advisory<'a>>>,
    component: FsyncComponent,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Staging {
    Git,
    Private,
    Scratch,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Publication {
    New,
    Replace,
    ReplaceReadOnly,
}

type SuccessorCheck<'a> = &'a dyn Fn(&ObservedTarget) -> bool;

enum LockHandle {
    File(File),
    #[cfg(windows)]
    Native(rgit_fs_win::RenameSource),
}

impl LockHandle {
    fn file(&self) -> &File {
        match self {
            Self::File(file) => file,
            #[cfg(windows)]
            Self::Native(source) => source.file(),
        }
    }

    #[cfg(windows)]
    fn native(&self) -> Result<&rgit_fs_win::RenameSource, Error> {
        match self {
            Self::Native(source) => Ok(source),
            Self::File(_) => Err(Error::Injected(
                "anchored lock is missing its native handle",
            )),
        }
    }
}

enum Location<'a> {
    /// The path form. On Unix it is unused once every caller is anchored.
    #[cfg_attr(any(unix, windows), allow(dead_code))]
    Path { target: PathBuf, lock_path: PathBuf },
    /// The whole anchored lifecycle
    /// (create, identity check, rename, remove, directory sync) runs on one
    /// held parent directory, by leaf name, so a parent swapped after acquire
    /// cannot split it across directories.
    ///
    /// `root` and the full names are kept to verify that the held parent is
    /// still the directory reached from the root anchor (descriptor-root
    /// identity) before and after the rename.
    #[cfg_attr(not(any(unix, windows)), allow(dead_code))]
    Anchored {
        root: &'a Anchor,
        dir: Held<'a>,
        /// Leaf names inside `dir`.
        target: Vec<u8>,
        lock: Vec<u8>,
        /// Full target name below `root`.
        target_rel: Vec<u8>,
        /// For a nested lock: the parent's name below `root` and the identity
        /// of the held parent directory itself (`Anchor::id`, read from its
        /// descriptor at acquire).
        parent: Option<(Vec<u8>, crate::fsx::FileId)>,
    },
}

/// The directory that holds a lock: the caller's anchor when the lock is
/// directly below it, otherwise an owned anchor on the parent directory.
#[cfg_attr(not(any(unix, windows)), allow(dead_code))]
enum Held<'a> {
    Root(&'a Anchor),
    Parent(Anchor),
}

impl Held<'_> {
    fn get(&self) -> &Anchor {
        match self {
            Self::Root(anchor) => anchor,
            Self::Parent(anchor) => anchor,
        }
    }
}

impl crate::store::Repository {
    /// Apply the files backend's retry policy only to ref locks. Never
    /// inspect or remove a contending lock. Every retry uses the same root
    /// and the caller still validates the expected ref after acquisition.
    pub(crate) fn lock_ref<'a>(
        &self,
        anchor: &'a Anchor,
        name: &[u8],
    ) -> Result<LockFile<'a>, Error> {
        let limit = match name {
            b"packed-refs" => self.packed_refs_timeout()?,
            _ if name == b"HEAD" || name.starts_with(b"refs/") => self.files_ref_timeout()?,
            _ => return LockFile::acquire_at(anchor, name, FsyncComponent::Reference),
        };
        LockFile::acquire_ref(anchor, name, limit)
    }

    pub(crate) fn packed_refs_timeout(&self) -> Result<std::time::Duration, Error> {
        self.ref_timeout(b"core", b"packedrefstimeout", 1000)
    }

    pub(crate) fn reftable_timeout(&self) -> Result<std::time::Duration, Error> {
        let table = b"reftable";
        let key = b"locktimeout";
        if self
            .worktree_config()
            .and_then(|config| config.get(table, None, key))
            .or_else(|| self.config().get(table, None, key))
            .is_some()
        {
            self.ref_timeout(table, key, 1000)
        } else {
            self.packed_refs_timeout()
        }
    }

    pub(crate) fn files_ref_timeout(&self) -> Result<std::time::Duration, Error> {
        self.ref_timeout(b"core", b"filesreflocktimeout", 100)
    }

    fn ref_timeout(
        &self,
        section: &[u8],
        key: &[u8],
        default_ms: i32,
    ) -> Result<std::time::Duration, Error> {
        use std::time::Duration;
        let timeout = match self
            .worktree_config()
            .and_then(|config| config.get(section, None, key))
            .or_else(|| self.config().get(section, None, key))
        {
            Some(entry) => entry
                .value
                .as_deref()
                .and_then(crate::store::config::integer)
                .and_then(|v| i32::try_from(v).ok())
                .filter(|&v| v >= -1)
                .ok_or(crate::store::Error::Malformed("ref lock timeout"))?,
            None => default_ms,
        };
        Ok(if timeout == -1 {
            Duration::MAX
        } else {
            Duration::from_millis(timeout as u64)
        })
    }
}

/// Windows NTFS error codes returned by exclusive `FILE_CREATE` (`CREATE_NEW`)
/// when a departing lock holder has marked the lock file for deletion
/// (`ERROR_DELETE_PENDING` = 303) or is still releasing its deny-delete handle
/// (`ERROR_SHARING_VIOLATION` = 32). `ERROR_ACCESS_DENIED` (5) is intentionally
/// excluded so genuine permission failures are never masked as lock contention.
const WINDOWS_ERROR_SHARING_VIOLATION: i32 = 32;
const WINDOWS_ERROR_DELETE_PENDING: i32 = 303;

fn is_lock_contention_io_error(error: &std::io::Error, is_windows: bool) -> bool {
    if error.kind() == std::io::ErrorKind::AlreadyExists {
        return true;
    }
    is_windows
        && matches!(
            error.raw_os_error(),
            Some(WINDOWS_ERROR_DELETE_PENDING | WINDOWS_ERROR_SHARING_VIOLATION)
        )
}

fn classify_lock_create_error_for_platform(
    error: Error,
    lock_path: impl FnOnce() -> PathBuf,
    is_windows: bool,
) -> Error {
    match error {
        Error::AlreadyExists(_) => Error::Locked(lock_path()),
        Error::Io(ref io_error) if is_lock_contention_io_error(io_error, is_windows) => {
            Error::Locked(lock_path())
        }
        other => other,
    }
}

fn classify_lock_create_error(error: Error, lock_path: impl FnOnce() -> PathBuf) -> Error {
    classify_lock_create_error_for_platform(error, lock_path, cfg!(windows))
}

pub(super) fn retry_on_lock_contention<T>(
    limit: std::time::Duration,
    mut attempt: impl FnMut() -> Result<T, Error>,
) -> Result<T, Error> {
    use std::{
        sync::atomic::{AtomicU64, Ordering},
        time::{Duration, Instant},
    };

    static CONTENTION_NONCE: AtomicU64 = AtomicU64::new(1);

    let start = Instant::now();
    let mut delay = Duration::from_micros(100);
    let mut state = u64::from(std::process::id())
        ^ CONTENTION_NONCE
            .fetch_add(1, Ordering::Relaxed)
            .wrapping_mul(0x9e37_79b9_7f4a_7c15);
    loop {
        match attempt() {
            Err(error @ Error::Locked(_)) => {
                let remaining = limit.saturating_sub(start.elapsed());
                if remaining.is_zero() {
                    return Err(error);
                }
                // SplitMix64 bounded jitter staggers both competing processes
                // and sibling threads while keeping short critical sections
                // from disappearing into coarse sleeps.
                state = state.wrapping_add(0x9e37_79b9_7f4a_7c15);
                let mut z = state;
                z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
                z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
                z ^= z >> 31;
                let max_jitter = (delay.as_micros() as u64).max(64);
                let jitter = Duration::from_micros(z % max_jitter);
                std::thread::sleep((delay + jitter).min(remaining));
                delay = (delay * 2).min(Duration::from_millis(2));
            }
            result => return result,
        }
    }
}

impl<'a> LockFile<'a> {
    pub(crate) fn acquire_ref(
        anchor: &'a Anchor,
        name: &[u8],
        limit: std::time::Duration,
    ) -> Result<Self, Error> {
        retry_on_lock_contention(limit, || {
            Self::acquire_at(anchor, name, FsyncComponent::Reference)
        })
    }

    /// Anchored form (decision 0004): exclusively create
    /// `<rel>.lock` inside `anchor` without following symlinks (an existing
    /// entry of any kind yields [`Error::Locked`]); commit renames it over
    /// `rel` through the anchor. Platforms without anchoring use the path form.
    pub(crate) fn acquire_at(
        anchor: &'a Anchor,
        rel: &[u8],
        component: FsyncComponent,
    ) -> Result<Self, Error> {
        Self::acquire_with_mode(anchor, rel, 0o666, component)
    }

    /// Borrow an already opened parent but retain the same root-relative
    /// publication checks and error reporting as a nested acquire_at.
    pub(super) fn acquire_pooled(
        root: &'a Anchor,
        rel: &[u8],
        held: &'a Anchor,
    ) -> Result<Self, Error> {
        let Some(slash) = rel.iter().rposition(|&b| b == b'/') else {
            return Self::acquire_at(root, rel, FsyncComponent::Reference);
        };
        let mut lock = Self::acquire_at(held, &rel[slash + 1..], FsyncComponent::Reference)?;
        if let Location::Anchored {
            root: origin,
            target_rel,
            parent,
            ..
        } = &mut lock.location
        {
            *origin = root;
            *target_rel = rel.to_vec();
            *parent = Some((rel[..slash].to_vec(), held.id()?));
        }
        Ok(lock)
    }

    pub(super) fn confirm_deletion_parent(&self) -> Result<(), Error> {
        if let Location::Anchored {
            root, target_rel, ..
        } = &self.location
            && !self.parent_reachable_from_root()
        {
            return Err(Error::Other(Box::new(LockPublishedUnreachableError {
                target: display(root, target_rel),
                observed: None,
            })));
        }
        Ok(())
    }

    pub(super) fn acquire_shared(
        anchor: &'a Anchor,
        rel: &[u8],
        sharing: Option<super::sharing::Sharing>,
        component: FsyncComponent,
    ) -> Result<Self, Error> {
        #[cfg(not(unix))]
        let _ = sharing;
        #[cfg(unix)]
        if let Some(policy) = sharing {
            let lock = Self::acquire_with_mode(anchor, rel, policy.mode(0o666, false), component)?;
            let file = lock
                .file
                .as_ref()
                .ok_or(Error::Injected("lock is closed"))?
                .file();
            policy.adjust_file(file, false)?;
            return Ok(lock);
        }
        Self::acquire_at(anchor, rel, component)
    }

    pub(super) fn acquire_with_mode(
        anchor: &'a Anchor,
        rel: &[u8],
        mode: u32,
        component: FsyncComponent,
    ) -> Result<Self, Error> {
        Self::stage(anchor, rel, mode, Staging::Git, component)
    }

    /// Serialize a private metadata CAS and stage a unique sibling. Keep
    /// this explicit so an arbitrary user path never changes protocols.
    pub(crate) fn private(
        anchor: &'a Anchor,
        rel: &[u8],
        component: FsyncComponent,
    ) -> Result<Self, Error> {
        Self::stage(anchor, rel, 0o666, Staging::Private, component)
    }

    /// Keep a private writer domain beyond this file's publication.
    pub(super) fn guard(&self) -> Option<Arc<Advisory<'a>>> {
        self.private.clone()
    }

    /// An exclusive temporary hook index, never a publication target.
    pub(super) fn scratch(
        anchor: &'a Anchor,
        rel: &[u8],
        component: FsyncComponent,
    ) -> Result<Self, Error> {
        Self::stage(anchor, rel, 0o666, Staging::Scratch, component)
    }

    /// Create an owner-only anonymous spool through the same anchored,
    /// identity-checked cleanup as a scratch index. Only handles escape.
    pub(super) fn spool(anchor: &'a Anchor) -> Result<(File, File), Error> {
        let name = format!(".rgit-images-{}", super::object::unique_suffix());
        let lock = Self::stage(
            anchor,
            name.as_bytes(),
            0o600,
            Staging::Scratch,
            FsyncComponent::Worktree,
        )?;
        let writer = lock
            .file
            .as_ref()
            .ok_or(Error::Injected("missing spool"))?
            .file()
            .try_clone()?;
        let (reader, _) = anchor.open_read(name.as_bytes())?;
        if Identity::of_file(&reader)? != lock.identity {
            return Err(Error::Injected("checkout spool replaced"));
        }
        lock.confirm_ownership()?;
        drop(lock);
        Ok((writer, reader))
    }

    fn stage(
        anchor: &'a Anchor,
        rel: &[u8],
        mode: u32,
        staging: Staging,
        component: FsyncComponent,
    ) -> Result<Self, Error> {
        #[cfg(not(any(unix, windows)))]
        if staging != Staging::Git {
            return Err(Error::UnsupportedCapability("anchored temporary files"));
        }
        #[cfg(not(unix))]
        let _ = mode;
        if rel.is_empty() || rel.ends_with(b"/") {
            return Err(Error::InvalidPath(rel.to_vec()));
        }
        #[cfg(any(unix, windows))]
        {
            // Hold the parent directory for the whole lifecycle.
            let (dir, leaf, parent) = match rel.iter().rposition(|&byte| byte == b'/') {
                Some(slash) => {
                    let held = anchor.sub(&rel[..slash])?;
                    let parent = (rel[..slash].to_vec(), held.id()?);
                    (Held::Parent(held), &rel[slash + 1..], Some(parent))
                }
                None => (Held::Root(anchor), rel, None),
            };
            let mut lock = leaf.to_vec();
            let private = match staging {
                Staging::Private => {
                    let guard = Advisory::acquire(anchor, rel)?;
                    lock = format!(".tmp-{}", super::object::unique_suffix()).into_bytes();
                    Some(Arc::new(guard))
                }
                Staging::Scratch => None,
                Staging::Git => {
                    lock.extend_from_slice(b".lock");
                    None
                }
            };
            #[cfg(unix)]
            let created = dir.get().create_new(&lock, mode).map(LockHandle::File);
            #[cfg(windows)]
            let created = dir.get().create_lock(&lock).map(LockHandle::Native);
            let file = match created {
                Ok(file) => file,
                Err(error) => {
                    return Err(classify_lock_create_error(error, || {
                        display(dir.get(), &lock)
                    }));
                }
            };
            let identity = match Identity::of_file(file.file()) {
                Ok(identity) => identity,
                Err(error) => {
                    #[cfg(windows)]
                    let _ = crate::fsx::delete_lock(file.file());
                    return Err(error);
                }
            };
            let lock = Self {
                location: Location::Anchored {
                    root: anchor,
                    dir,
                    target: leaf.to_vec(),
                    lock,
                    target_rel: rel.to_vec(),
                    parent,
                },
                file: Some(file),
                identity,
                released: false,
                private,
                component,
            };
            lock.trace("acquire");
            super::failpoint("lock.acquired")?;
            Ok(lock)
        }
        #[cfg(not(any(unix, windows)))]
        {
            let rel_path = std::path::PathBuf::from(
                std::str::from_utf8(rel).map_err(|_| Error::InvalidPath(rel.to_vec()))?,
            );
            Self::acquire(&anchor.display_path().join(rel_path), component)
        }
    }

    /// Path form: create `<target>.lock` with `O_CREAT|O_EXCL`; an existing
    /// lock (or any entry, including a symlink, at that path) yields
    /// [`Error::Locked`]. Used on platforms without anchoring and by tests.
    #[cfg_attr(any(unix, windows), allow(dead_code))]
    pub(crate) fn acquire(target: &Path, component: FsyncComponent) -> Result<Self, Error> {
        let mut lock_name = target
            .file_name()
            .ok_or_else(|| Error::InvalidPath(target.as_os_str().as_encoded_bytes().to_vec()))?
            .to_os_string();
        lock_name.push(".lock");
        let lock_path = target.with_file_name(lock_name);
        let mut options = OpenOptions::new();
        options.write(true).create_new(true);
        // Windows: deny delete/rename sharing while held so no other process
        // can remove or replace the lock under us (std shares DELETE by
        // default).
        #[cfg(windows)]
        {
            use std::os::windows::fs::OpenOptionsExt;
            const FILE_SHARE_READ: u32 = 0x1;
            const FILE_SHARE_WRITE: u32 = 0x2;
            options.share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE);
        }
        let file = match options.open(&lock_path) {
            Ok(file) => file,
            Err(error) => {
                return Err(classify_lock_create_error(Error::Io(error), || lock_path));
            }
        };
        let identity = Identity::of_file(&file)?;
        let lock = Self {
            location: Location::Path {
                target: target.to_owned(),
                lock_path,
            },
            file: Some(LockHandle::File(file)),
            identity,
            released: false,
            private: None,
            component,
        };
        super::failpoint("lock.acquired")?;
        Ok(lock)
    }

    fn trace(&self, event: &str) {
        match &self.location {
            Location::Anchored { target, .. } => crate::fsx::trace_write(event, target),
            Location::Path { target, .. } => crate::fsx::trace_write(
                event,
                target.file_name().unwrap_or_default().as_encoded_bytes(),
            ),
        }
    }

    pub(crate) fn write_all(&mut self, bytes: &[u8]) -> Result<(), Error> {
        let mut file = self
            .file
            .as_ref()
            .ok_or(Error::Injected("lock reused"))?
            .file();
        file.write_all(bytes)?;
        Ok(())
    }

    pub(crate) fn set_permissions(&self, permissions: std::fs::Permissions) -> Result<(), Error> {
        Ok(self
            .file
            .as_ref()
            .ok_or(Error::Injected("lock is closed"))?
            .file()
            .set_permissions(permissions)?)
    }

    /// Hand the lock's content to the drive. [`Self::publish_synced`] and the
    /// other publishing calls flush the drive before they rename, together
    /// with every other write that preceded them.
    pub(crate) fn sync_content(&self) -> Result<(), Error> {
        let mut file = self
            .file
            .as_ref()
            .ok_or(Error::Injected("lock reused"))?
            .file();
        file.flush()?;
        crate::fsx::write_through(file, self.component)
    }

    /// When the content was last written. Publication keeps this time.
    pub(super) fn modified(&self) -> Result<std::time::SystemTime, Error> {
        Ok(self
            .file
            .as_ref()
            .ok_or(Error::Injected("lock is closed"))?
            .file()
            .metadata()?
            .modified()?)
    }

    pub(crate) fn confirm_ownership(&self) -> Result<(), Error> {
        if let Some(guard) = &self.private {
            guard.confirm_ownership()?;
        }
        if self.still_ours() && self.parent_reachable_from_root() {
            Ok(())
        } else {
            Err(Error::Locked(self.lock_display()))
        }
    }

    /// Flush and sync the lock content, rename it over the target, then sync
    /// the containing directory where the platform supports it.
    ///
    /// Errors (anchored form): before the rename, any error (including
    /// [`Error::Locked`] when the lock or its parent is no longer the one
    /// reached from the root) means nothing was published. After the rename,
    /// the error is a post-publication type (see [`after_publication`]):
    /// [`LockPublishedUnsyncedError`] (visible, durability unknown) or
    /// [`LockPublishedUnreachableError`] (renamed inside the held directory,
    /// which the root no longer reaches at that name; state uncertain).
    /// Nothing is ever rolled back. The path form keeps its pre-hardening
    /// errors (an error after its rename is returned as is), except that on
    /// Windows a target that cannot be confirmed to still have our identity
    /// after the rename is [`RenameOutcomeUncertainError`], also a
    /// post-publication type.
    pub(crate) fn commit(self) -> Result<(), Error> {
        self.sync_content()?;
        self.publish_synced()
    }

    /// Rename an already synced lock and sync its parent. Keep the
    /// reachability and ownership rechecks adjacent to the publication.
    pub(crate) fn publish_synced(self) -> Result<(), Error> {
        self.publish(Publication::Replace, None)
    }

    /// Require evidence from a replacement target that it incorporates our
    /// publication. Only an anchored rename in a still-reachable parent is
    /// eligible. An accepted successor still goes through directory sync.
    pub(crate) fn publish_synced_with_successor(
        self,
        check: SuccessorCheck<'_>,
    ) -> Result<(), Error> {
        self.publish(Publication::Replace, Some(check))
    }

    /// Publish a generated file over a prior read-only copy. Windows needs
    /// an explicit rename flag to match Unix's replacement behavior.
    pub(crate) fn publish_replacing_readonly(self) -> Result<(), Error> {
        self.publish(Publication::ReplaceReadOnly, None)
    }

    pub(crate) fn commit_new(self) -> Result<(), Error> {
        self.sync_content()?;
        self.publish(Publication::New, None)
    }

    /// Publish a file that may be lost or damaged without consequence. Its
    /// flush is left to the next durable publication, so a power cut can
    /// expose the new name with old or missing content. The reader must
    /// treat such content as absent, and nothing may depend on it.
    pub(crate) fn commit_hint(self) -> Result<(), Error> {
        self.sync_content()?;
        self.install(Publication::Replace, None)
    }

    fn publish(
        self,
        publication: Publication,
        successor: Option<SuccessorCheck<'_>>,
    ) -> Result<(), Error> {
        // Nothing may be named while content it depends on (objects, this
        // lock, reflog lines) could still be lost from a drive cache.
        crate::fsx::settle()?;
        self.install(publication, successor)
    }

    fn install(
        mut self,
        publication: Publication,
        successor: Option<SuccessorCheck<'_>>,
    ) -> Result<(), Error> {
        super::failpoint("lock.before-rename")?;
        if let Some(guard) = &self.private {
            guard.confirm_ownership()?;
        }
        // Check identity while our descriptor is still open, so the inode
        // cannot have been freed and reused by a replacement lock.
        if !self.still_ours() {
            // Someone removed or replaced our lock; never publish their file.
            self.released = true;
            drop(self.file.take());
            return Err(Error::Locked(self.lock_display()));
        }
        // Descriptor-root identity: the held parent must still be the
        // directory a reader reaches from the root. Refused before the rename
        // (not released, so Drop removes our lock from the held directory).
        if !self.parent_reachable_from_root() {
            return Err(Error::Locked(self.lock_display()));
        }
        match &self.location {
            Location::Anchored {
                root,
                dir,
                target,
                lock: _lock,
                target_rel,
                ..
            } => {
                let target_display = display(root, target_rel);
                #[cfg(not(windows))]
                if publication != Publication::New {
                    dir.get().rename_replace(_lock, target)?;
                } else {
                    dir.get().rename_noreplace(_lock, target)?;
                }
                #[cfg(windows)]
                dir.get().rename_lock(
                    self.file
                        .as_ref()
                        .ok_or(Error::Injected("lock reused"))?
                        .native()?,
                    target,
                    match publication {
                        Publication::New => rgit_fs_win::RenameMode::New,
                        Publication::Replace => rgit_fs_win::RenameMode::Replace,
                        Publication::ReplaceReadOnly => rgit_fs_win::RenameMode::ReplaceReadOnly,
                    },
                )?;
                self.released = true;
                self.trace("publish");
                #[cfg(test)]
                tests::after_rename_hook();
                // The Windows deny-delete handle protects the source through
                // rename. Let a later writer replace it before observation.
                #[cfg(windows)]
                drop(self.file.take());
                super::failpoint("lock.renamed-unverified")
                    .map_err(|source| unsynced(target_display.clone(), source))?;
                #[cfg(windows)]
                let inspect = true;
                #[cfg(not(windows))]
                let inspect = {
                    let observed = root.lstat(target_rel).ok().flatten();
                    // The rename released our lock. A successor can replace
                    // the target without making its parent unreachable
                    // (PWR-504). Only callers requesting evidence need to
                    // inspect the replacement contents on Unix.
                    let changed =
                        observed.and_then(|meta| Identity::of_id(meta.id)) != Some(self.identity);
                    if changed && !self.parent_reachable_from_root() {
                        return Err(Error::Other(Box::new(LockPublishedUnreachableError {
                            target: target_display,
                            observed: observed.map(|meta| (meta.id.volume, meta.id.index)),
                        })));
                    }
                    changed && successor.is_some()
                };
                if inspect
                    && let Some(observed) = observe_anchored(root, target_rel, self.identity)
                    && !successor
                        .is_some_and(|check| self.parent_reachable_from_root() && check(&observed))
                {
                    return Err(uncertain(target_display, self.identity, observed));
                }
                #[cfg(not(windows))]
                drop(self.file.take());
                let synced = super::failpoint("lock.after-rename")
                    .and_then(|()| dir.get().sync_component(self.component));
                synced.map_err(|source| unsynced(target_display, source))
            }
            Location::Path { target, lock_path } => {
                // Windows cannot rename a file this process holds open
                // without delete sharing; close immediately before the
                // rename. Unix keeps the descriptor open across the rename.
                #[cfg(windows)]
                drop(self.file.take());
                if publication != Publication::New {
                    std::fs::rename(lock_path, target)?;
                } else {
                    super::rename_noreplace(lock_path, target)?;
                }
                self.released = true;
                drop(self.file.take());
                // The path form keeps its pre-hardening errors except for
                // this Windows check: the handle was closed before the
                // rename, so check what the rename published (detects some
                // replacement outcomes only; see
                // `RenameOutcomeUncertainError`).
                #[cfg(windows)]
                {
                    // The deny-delete handle protects the source through the
                    // rename. Release it after publication so a later writer
                    // can replace the visible reference while we observe it.
                    drop(self.file.take());
                    super::failpoint("lock.renamed-unverified")?;
                    observe_after_rename(target, self.identity)?;
                }
                super::failpoint("lock.after-rename")?;
                sync_parent(target, self.component)
            }
        }
    }

    /// Whether the root still reaches the held parent: the entry at the
    /// parent's name below the root is a directory with the held directory's
    /// own identity. (Our lock's presence in it is `still_ours`.)
    fn parent_reachable_from_root(&self) -> bool {
        match &self.location {
            Location::Anchored {
                root,
                parent: Some((parent_rel, parent_id)),
                ..
            } => root.lstat(parent_rel).is_ok_and(|meta| {
                meta.is_some_and(|meta| meta.kind == crate::fsx::Kind::Dir && meta.id == *parent_id)
            }),
            Location::Anchored { parent: None, .. } | Location::Path { .. } => true,
        }
    }

    /// Identity of the lock file from its held descriptor.
    pub(crate) fn held_id(&self) -> Result<crate::fsx::FileId, Error> {
        crate::fsx::file_id(
            self.file
                .as_ref()
                .ok_or(Error::Injected("lock reused"))?
                .file(),
        )
    }

    fn still_ours(&self) -> bool {
        match &self.location {
            Location::Anchored { dir, lock, .. } => dir.get().lstat(lock).is_ok_and(|meta| {
                meta.is_some_and(|meta| {
                    matches!(meta.kind, crate::fsx::Kind::File { .. })
                        && Identity::of_id(meta.id) == Some(self.identity)
                })
            }),
            Location::Path { lock_path, .. } => {
                Identity::of_path(lock_path).is_ok_and(|identity| identity == self.identity)
            }
        }
    }

    fn lock_display(&self) -> PathBuf {
        match &self.location {
            Location::Anchored { dir, lock, .. } => display(dir.get(), lock),
            Location::Path { lock_path, .. } => lock_path.clone(),
        }
    }
}

impl Drop for LockFile<'_> {
    fn drop(&mut self) {
        if self.released {
            return;
        }
        #[cfg(windows)]
        if let Location::Anchored { .. } = &self.location {
            if let Some(file) = self.file.take() {
                let _ = crate::fsx::delete_lock(file.file());
            }
            return;
        }
        self.trace("release");
        // Decided while our descriptor is open.
        let ours = self.still_ours();
        drop(self.file.take());
        if ours {
            let _ = match &self.location {
                Location::Anchored { dir, lock, .. } => dir.get().unlink(lock),
                Location::Path { lock_path, .. } => {
                    std::fs::remove_file(lock_path).map_err(Error::from)
                }
            };
        }
    }
}

fn unsynced(target: PathBuf, source: Error) -> Error {
    Error::Other(Box::new(LockPublishedUnsyncedError { target, source }))
}

/// Whether an error from [`LockFile::commit`] happened after the rename, so
/// the new content may be visible (never report it as "unchanged").
// Mapped by the anchored reference writer (WP1, refs.rs).
#[allow(dead_code)]
pub(crate) fn after_publication(error: &Error) -> bool {
    matches!(error, Error::Other(error)
        if error.is::<LockPublishedUnsyncedError>()
            || error.is::<LockPublishedUnreachableError>()
            || error.is::<RenameOutcomeUncertainError>())
}

/// The lock was renamed over its target, but a later step failed (the
/// directory sync, or an injected failure at `lock.after-rename`): the new
/// content is visible and its durability is unknown. Returned inside
/// [`Error::Other`].
#[derive(Debug)]
pub struct LockPublishedUnsyncedError {
    target: PathBuf,
    source: Error,
}

impl LockPublishedUnsyncedError {
    /// The target that now holds the new content (diagnostic path).
    pub fn target(&self) -> &Path {
        &self.target
    }
}

impl std::fmt::Display for LockPublishedUnsyncedError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "{} was published, but a step after the rename failed ({}); its durability is unknown",
            self.target.display(),
            self.source
        )
    }
}

impl std::error::Error for LockPublishedUnsyncedError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(&self.source)
    }
}

/// The lock was renamed over its target inside the held parent directory,
/// but afterwards the root anchor does not reach that directory at its name
/// (it was moved or replaced), so it does not reach our file at the target's
/// name either. A target replaced by a later writer while the held directory
/// stays reachable is not this error: that writer took the lock after our
/// publication. The content was published inside the original directory,
/// which may no longer be reachable at that name; the outcome is uncertain,
/// not "unchanged", and nothing is rolled back. Returned inside
/// [`Error::Other`].
#[derive(Debug)]
pub struct LockPublishedUnreachableError {
    target: PathBuf,
    /// `(volume, index)` of what the root reaches at the target's name.
    observed: Option<(u64, u128)>,
}

impl LockPublishedUnreachableError {
    /// The target's name below the root anchor (diagnostic path).
    pub fn target(&self) -> &Path {
        &self.target
    }

    /// Identity of the entry the root reaches at the target's name, if any.
    pub fn observed(&self) -> Option<(u64, u128)> {
        self.observed
    }
}

impl std::fmt::Display for LockPublishedUnreachableError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "renamed the lock over {} inside its original directory, but that name no \
             longer reaches the published file (the directory was moved or replaced); \
             the outcome is uncertain",
            self.target.display()
        )
    }
}

impl std::error::Error for LockPublishedUnreachableError {}

/// Diagnostic path of `rel` below `anchor`; never used for I/O.
fn display(anchor: &Anchor, rel: &[u8]) -> PathBuf {
    anchor
        .display_path()
        .join(String::from_utf8_lossy(rel).as_ref())
}

/// File identity used to confirm the lock path still names our lock: never
/// size or timestamps.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Identity {
    #[cfg(unix)]
    device: u64,
    #[cfg(unix)]
    inode: u64,
    #[cfg(not(unix))]
    id: crate::fsx::FileId,
}

impl Identity {
    #[cfg(unix)]
    fn of_file(file: &File) -> Result<Self, Error> {
        Self::of_id(crate::fsx::file_id(file)?)
            .ok_or(Error::UnsupportedCapability("lock file identity"))
    }

    /// Identity from an anchored `lstat`.
    #[cfg(unix)]
    fn of_id(id: crate::fsx::FileId) -> Option<Self> {
        Some(Self {
            device: id.volume,
            inode: u64::try_from(id.index).ok()?,
        })
    }

    #[cfg(unix)]
    fn of_path(path: &Path) -> std::io::Result<Self> {
        use std::os::unix::fs::MetadataExt;
        let metadata = std::fs::symlink_metadata(path)?;
        Ok(Self {
            device: metadata.dev(),
            inode: metadata.ino(),
        })
    }

    #[cfg(unix)]
    fn parts(self) -> (u64, u128) {
        (self.device, u128::from(self.inode))
    }

    #[cfg(not(unix))]
    fn of_file(file: &File) -> Result<Self, Error> {
        Ok(Self {
            id: crate::fsx::file_id(file)?,
        })
    }

    #[cfg(not(unix))]
    fn of_id(id: crate::fsx::FileId) -> Option<Self> {
        Some(Self { id })
    }

    /// Identity of the entry at `path` itself: opened with no data access
    /// (exempt from share-mode conflicts, so it coexists with our deny-delete
    /// lock handle), without following a reparse point.
    #[cfg(not(unix))]
    fn of_path(path: &Path) -> std::io::Result<Self> {
        let mut options = OpenOptions::new();
        #[cfg(windows)]
        {
            use std::os::windows::fs::OpenOptionsExt;
            const FILE_FLAG_OPEN_REPARSE_POINT: u32 = 0x0020_0000;
            const FILE_FLAG_BACKUP_SEMANTICS: u32 = 0x0200_0000;
            options
                .access_mode(0)
                .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT | FILE_FLAG_BACKUP_SEMANTICS);
        }
        let probe = options.open(path)?;
        Ok(Self {
            id: crate::fsx::file_id(&probe).map_err(std::io::Error::other)?,
        })
    }

    #[cfg(not(unix))]
    fn parts(self) -> (u64, u128) {
        (self.id.volume, self.id.index)
    }
}

/// Upper bound on the target bytes captured for a report.
const OBSERVED_CONTENT_LIMIT: u64 = 64 * 1024;

/// After a path rename that returned success, check that `target` is the file
/// we created. A mismatch is reported as [`RenameOutcomeUncertainError`] with
/// the independently observed target state; the target is never rolled back
/// or rewritten.
#[cfg_attr(not(windows), allow(dead_code))]
fn observe_after_rename(target: &Path, ours: Identity) -> Result<(), Error> {
    match observe(target, ours) {
        None => Ok(()),
        Some(observed) => Err(uncertain(target.to_owned(), ours, observed)),
    }
}

fn uncertain(target: PathBuf, ours: Identity, observed: ObservedTarget) -> Error {
    Error::Other(Box::new(RenameOutcomeUncertainError {
        target,
        ours: ours.parts(),
        observed,
    }))
}

fn observe_anchored(root: &Anchor, target: &[u8], ours: Identity) -> Option<ObservedTarget> {
    #[cfg(any(unix, windows))]
    let opened = root.open_observation(target);
    #[cfg(not(any(unix, windows)))]
    let opened = root.open_read(target);
    match opened {
        Ok((file, metadata)) => {
            let Some(id) = Identity::of_id(metadata.id) else {
                return Some(ObservedTarget::unavailable(
                    None,
                    &std::io::ErrorKind::InvalidData.into(),
                ));
            };
            if id == ours {
                None
            } else if matches!(metadata.kind, crate::fsx::Kind::File { .. }) {
                Some(read_observed(&file, id))
            } else {
                Some(ObservedTarget::NotRegular { id: id.parts() })
            }
        }
        Err(error) => classify_open_failure(
            into_io(error),
            || {
                root.lstat(target)
                    .map_err(into_io)?
                    .and_then(|meta| Identity::of_id(meta.id))
                    .ok_or_else(|| std::io::ErrorKind::NotFound.into())
            },
            ours,
        ),
    }
}

/// One observation of `target`: a single no-follow open with read access
/// (sharing read, write and delete), whose handle supplies the identity, the
/// kind and the content. `None` means the target is our file.
///
/// If that open fails with anything but `NotFound`, a second, separate probe
/// without data access (which no share mode denies) reads the identity alone,
/// so a sharing conflict on our own published file is not misreported. That
/// probe never contributes content.
#[cfg_attr(not(windows), allow(dead_code))]
fn observe(target: &Path, ours: Identity) -> Option<ObservedTarget> {
    let file = match open_for_observation(target) {
        Ok(file) => file,
        Err(error) => return classify_open_failure(error, || Identity::of_path(target), ours),
    };
    let id = match Identity::of_file(&file) {
        Ok(id) => id,
        Err(error) => {
            return classify_open_failure(into_io(error), || Identity::of_path(target), ours);
        }
    };
    if id == ours {
        return None;
    }
    #[cfg(test)]
    tests::between_open_and_read_hook();
    Some(read_observed(&file, id))
}

/// Kind and content of an opened target whose identity is `id`, all from the
/// same handle.
#[cfg_attr(not(windows), allow(dead_code))]
fn read_observed(file: &File, id: Identity) -> ObservedTarget {
    use std::io::Read;
    let unavailable = |error: std::io::Error| ObservedTarget::unavailable(Some(id.parts()), &error);
    let metadata = match file.metadata() {
        Ok(metadata) => metadata,
        Err(error) => return unavailable(error),
    };
    if !metadata.is_file() {
        return ObservedTarget::NotRegular { id: id.parts() };
    }
    let mut content = Vec::new();
    match file.take(OBSERVED_CONTENT_LIMIT).read_to_end(&mut content) {
        Ok(_) => ObservedTarget::File {
            id: id.parts(),
            content,
            len: metadata.len(),
        },
        Err(error) => unavailable(error),
    }
}

/// The observation open failed. Only `NotFound` is a confirmed absence;
/// anything else (sharing, permission, a symlink refused by no-follow) is
/// unavailable with its error kind kept. The identity, if any, comes from a
/// separate probe; a probe that finds our own file means "ours".
#[cfg_attr(not(windows), allow(dead_code))]
fn classify_open_failure(
    error: std::io::Error,
    probe: impl FnOnce() -> std::io::Result<Identity>,
    ours: Identity,
) -> Option<ObservedTarget> {
    if error.kind() == std::io::ErrorKind::NotFound {
        return Some(ObservedTarget::Absent);
    }
    let probed = probe().ok();
    if probed == Some(ours) {
        return None;
    }
    Some(ObservedTarget::unavailable(
        probed.map(Identity::parts),
        &error,
    ))
}

#[cfg_attr(not(windows), allow(dead_code))]
fn into_io(error: Error) -> std::io::Error {
    match error {
        Error::Io(error) => error,
        other => std::io::Error::other(other),
    }
}

/// Open the entry at `path` itself for reading: no symlink following (Unix:
/// `O_NOFOLLOW`, non-blocking so a FIFO cannot hang; Windows: the reparse
/// point itself, directories allowed), sharing read, write and delete.
#[cfg_attr(not(windows), allow(dead_code))]
fn open_for_observation(path: &Path) -> std::io::Result<File> {
    let mut options = OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use rustix::fs::OFlags;
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags((OFlags::NOFOLLOW | OFlags::NONBLOCK).bits() as i32);
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        const FILE_FLAG_OPEN_REPARSE_POINT: u32 = 0x0020_0000;
        const FILE_FLAG_BACKUP_SEMANTICS: u32 = 0x0200_0000;
        options.custom_flags(FILE_FLAG_OPEN_REPARSE_POINT | FILE_FLAG_BACKUP_SEMANTICS);
    }
    options.open(path)
}

/// What the post-rename observation found at the target. Identities are
/// `(volume, index)`.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum ObservedTarget {
    /// Confirmed absent: the open reported `NotFound`.
    Absent,
    /// An entry that is not a regular file (a directory, a symlink or other
    /// reparse point, a FIFO), with the identity of the opened handle.
    NotRegular { id: (u64, u128) },
    /// A regular file. Identity, content (at most 64 KiB) and full length all
    /// come from the same opened handle.
    File {
        id: (u64, u128),
        content: Vec<u8>,
        len: u64,
    },
    /// The target could not be observed (sharing violation, permission, a
    /// symlink refused by no-follow, a read error). This is NOT a claim of
    /// absence. `id` is the identity if one was obtained: from the opened
    /// handle when the read failed, or from a separate probe without data
    /// access when the open failed. No content is reported.
    Unavailable {
        id: Option<(u64, u128)>,
        kind: std::io::ErrorKind,
        raw_os_error: Option<i32>,
        message: String,
    },
}

impl ObservedTarget {
    fn unavailable(id: Option<(u64, u128)>, error: &std::io::Error) -> Self {
        Self::Unavailable {
            id,
            kind: error.kind(),
            raw_os_error: error.raw_os_error(),
            message: error.to_string(),
        }
    }

    /// The observed identity, if one was obtained.
    pub fn id(&self) -> Option<(u64, u128)> {
        match self {
            Self::Absent => None,
            Self::NotRegular { id } | Self::File { id, .. } => Some(*id),
            Self::Unavailable { id, .. } => *id,
        }
    }
}

impl std::fmt::Display for ObservedTarget {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Absent => f.write_str("no entry (not found)"),
            Self::NotRegular {
                id: (volume, index),
            } => {
                write!(f, "{volume:x}:{index:x}, not a regular file")
            }
            Self::File {
                id: (volume, index),
                len,
                ..
            } => write!(f, "file {volume:x}:{index:x}, {len} bytes"),
            Self::Unavailable {
                id, kind, message, ..
            } => {
                write!(f, "unavailable, {kind:?}: {message}")?;
                match id {
                    Some((volume, index)) => write!(f, "; probed identity {volume:x}:{index:x}"),
                    None => f.write_str("; identity unknown"),
                }
            }
        }
    }
}

/// A lock rename succeeded, but the target could not be confirmed
/// to still have the lock's identity. The target may already have been
/// replaced, moved, or become unavailable. The error reports what can be
/// observed through the root and no publication is rolled back.
#[derive(Debug)]
pub struct RenameOutcomeUncertainError {
    target: PathBuf,
    /// `(volume, index)` of the lock file we created.
    ours: (u64, u128),
    observed: ObservedTarget,
}

impl RenameOutcomeUncertainError {
    pub fn target(&self) -> &Path {
        &self.target
    }

    /// Identity `(volume, index)` of the lock file this writer created.
    pub fn ours(&self) -> (u64, u128) {
        self.ours
    }

    /// What was observed at the target after the rename.
    pub fn observed(&self) -> &ObservedTarget {
        &self.observed
    }

    /// Up to 64 KiB of the observed target content, read from the same
    /// handle as its identity; only for [`ObservedTarget::File`].
    pub fn observed_content(&self) -> Option<&[u8]> {
        match &self.observed {
            ObservedTarget::File { content, .. } => Some(content),
            ObservedTarget::Absent
            | ObservedTarget::NotRegular { .. }
            | ObservedTarget::Unavailable { .. } => None,
        }
    }

    /// Full length of the observed target; only for [`ObservedTarget::File`].
    pub fn observed_len(&self) -> Option<u64> {
        match &self.observed {
            ObservedTarget::File { len, .. } => Some(*len),
            ObservedTarget::Absent
            | ObservedTarget::NotRegular { .. }
            | ObservedTarget::Unavailable { .. } => None,
        }
    }
}

impl std::fmt::Display for RenameOutcomeUncertainError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // A mismatch is only asserted when it was observed: a different
        // identity, or a confirmed absence. Otherwise our identity simply
        // could not be confirmed.
        let finding = match &self.observed {
            ObservedTarget::Unavailable { id: None, .. } => {
                "could not confirm that the target still has our identity"
            }
            ObservedTarget::Absent
            | ObservedTarget::NotRegular { .. }
            | ObservedTarget::File { .. }
            | ObservedTarget::Unavailable { id: Some(_), .. } => {
                "the target no longer has our identity"
            }
        };
        write!(
            f,
            "rename to {} returned success, but {finding}; \
             the publication outcome is uncertain (observed: {})",
            self.target.display(),
            self.observed
        )
    }
}

impl std::error::Error for RenameOutcomeUncertainError {}

/// Make a completed rename durable when `component` is enabled in the active
/// [`crate::fsx::FsyncPolicy`] (Unix). Windows has no directory handle sync
/// through std; renames there are visibility-only until the OS flushes.
pub(crate) fn sync_parent(path: &Path, component: FsyncComponent) -> Result<(), Error> {
    let policy = crate::fsx::current_fsync_policy();
    if !policy.should_sync(component) {
        return Ok(());
    }
    #[cfg(unix)]
    if let Some(parent) = path.parent() {
        let dir = File::open(parent)?;
        if policy.method == crate::fsx::FsyncMethod::Full {
            dir.sync_all()?;
            crate::fsx::fsync::record_dir_sync(component, cfg!(target_os = "macos"));
        } else {
            rustix::fs::fsync(&dir).map_err(std::io::Error::from)?;
            crate::fsx::fsync::record_dir_sync(component, false);
        }
    }
    #[cfg(not(unix))]
    let _ = path;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    thread_local! {
        /// Runs once, between the anchored rename and the reachability check.
        static AFTER_RENAME: std::cell::RefCell<Option<Box<dyn FnOnce()>>> =
            std::cell::RefCell::new(None);
    }

    pub(super) fn after_rename_hook() {
        if let Some(hook) = AFTER_RENAME.with(|cell| cell.borrow_mut().take()) {
            hook();
        }
    }

    fn scratch(name: &str) -> Result<PathBuf, Error> {
        let dir = std::env::temp_dir().join(format!("rgit-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir)?;
        Ok(dir)
    }

    #[cfg(unix)]
    #[test]
    fn private_writer_cannot_publish_after_guard_replacement() -> Result<(), Error> {
        let dir = scratch("advisory-replaced")?;
        let anchor = Anchor::open(&dir, crate::fsx::Root::GitDir)?;
        let path = dir.join(".guard-rgit-apply");
        let mut writer = LockFile::private(&anchor, b"rgit-apply", FsyncComponent::Reference)?;
        writer.write_all(b"stale")?;
        std::fs::rename(&path, dir.join("detached"))?;
        std::fs::write(&path, b"successor")?;
        assert!(matches!(writer.commit(), Err(Error::Locked(_))));
        assert!(!dir.join("rgit-apply").exists());
        assert_eq!(std::fs::read(path)?, b"successor");
        std::fs::remove_dir_all(dir)?;
        Ok(())
    }

    #[test]
    fn advisory_drop_unlocks_even_with_an_open_duplicate() -> Result<(), Error> {
        let dir = scratch("advisory-duplicate")?;
        let anchor = Anchor::open(&dir, crate::fsx::Root::GitDir)?;
        // Reuse an existing inode so unlink and recreation cannot mask a stale lock.
        let path = dir.join(".guard-rgit-apply");
        std::fs::write(&path, b"existing")?;
        let owner = Advisory::acquire(&anchor, b"rgit-apply")?;
        let inherited = owner._file.try_clone()?;
        assert!(matches!(
            Advisory::acquire(&anchor, b"rgit-apply"),
            Err(Error::Locked(_))
        ));
        drop(owner);
        let successor = Advisory::acquire(&anchor, b"rgit-apply")?;
        drop(inherited);
        drop(successor);
        assert_eq!(std::fs::read(path)?, b"existing");
        drop(anchor);
        std::fs::remove_dir_all(dir)?;
        Ok(())
    }

    #[test]
    fn private_writer_excludes_live_peers_and_reuses_crash_inode() -> Result<(), Error> {
        let dir = scratch("advisory")?;
        let anchor = Anchor::open(&dir, crate::fsx::Root::GitDir)?;
        let path = dir.join(".guard-rgit-apply");
        std::fs::write(&path, b"existing")?;
        let owner = LockFile::private(&anchor, b"rgit-apply", FsyncComponent::Reference)?;
        assert!(!dir.join("rgit-apply.lock").exists());
        assert!(matches!(
            LockFile::private(&anchor, b"rgit-apply", FsyncComponent::Reference),
            Err(Error::Locked(_))
        ));
        drop(owner);
        let mut next = LockFile::private(&anchor, b"rgit-apply", FsyncComponent::Reference)?;
        next.write_all(b"new")?;
        next.commit()?;
        assert_eq!(std::fs::read(&path)?, b"existing");
        assert_eq!(std::fs::read(dir.join("rgit-apply"))?, b"new");
        std::fs::remove_dir_all(dir)?;
        Ok(())
    }

    #[test]
    fn lock_refuses_second_writer_and_publishes_atomically() -> Result<(), Error> {
        let dir = scratch("lock")?;
        let target = dir.join("index");
        std::fs::write(&target, b"old")?;
        let mut first = LockFile::acquire(&target, FsyncComponent::Index)?;
        assert!(matches!(
            LockFile::acquire(&target, FsyncComponent::Index),
            Err(Error::Locked(_))
        ));
        first.write_all(b"new")?;
        assert_eq!(std::fs::read(&target)?, b"old");
        first.commit()?;
        assert_eq!(std::fs::read(&target)?, b"new");
        assert!(!dir.join("index.lock").exists());
        drop(LockFile::acquire(&target, FsyncComponent::Index)?);
        assert!(!dir.join("index.lock").exists());
        std::fs::remove_dir_all(&dir)?;
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn replaced_lock_is_neither_unlinked_nor_published() -> Result<(), Error> {
        let dir = scratch("lock-replaced")?;
        let target = dir.join("HEAD");
        std::fs::write(&target, b"old")?;
        let lock_path = dir.join("HEAD.lock");

        // Another party removes our lock and a second writer takes the path.
        let abandoned = LockFile::acquire(&target, FsyncComponent::Reference)?;
        std::fs::remove_file(&lock_path)?;
        std::fs::write(&lock_path, b"other writer")?;
        drop(abandoned);
        assert_eq!(std::fs::read(&lock_path)?, b"other writer");

        std::fs::remove_file(&lock_path)?;
        let mut ours = LockFile::acquire(&target, FsyncComponent::Reference)?;
        ours.write_all(b"ours")?;
        std::fs::remove_file(&lock_path)?;
        std::fs::write(&lock_path, b"other writer")?;
        assert!(matches!(ours.confirm_ownership(), Err(Error::Locked(_))));
        assert!(matches!(ours.commit(), Err(Error::Locked(_))));
        assert_eq!(std::fs::read(&target)?, b"old");
        assert_eq!(std::fs::read(&lock_path)?, b"other writer");
        std::fs::remove_dir_all(&dir)?;
        Ok(())
    }

    /// Anchored form: same protocol with all I/O through the anchor; a
    /// replaced lock is neither published nor unlinked, and a symlink at the
    /// lock path is an existing entry that is never followed.
    #[cfg(unix)]
    #[test]
    fn anchored_lock_publishes_and_never_touches_a_replacement() -> Result<(), Error> {
        use crate::fsx::Root;
        let dir = scratch("lock-anchored")?;
        std::fs::create_dir(dir.join("refs"))?;
        std::fs::write(dir.join("refs/main"), b"old")?;
        let anchor = Anchor::open(&dir, Root::GitDir)?;
        let lock_path = dir.join("refs/main.lock");

        let mut first = LockFile::acquire_at(&anchor, b"refs/main", FsyncComponent::Reference)?;
        assert!(matches!(
            LockFile::acquire_at(&anchor, b"refs/main", FsyncComponent::Reference),
            Err(Error::Locked(_))
        ));
        first.write_all(b"new")?;
        first.confirm_ownership()?;
        first.commit()?;
        assert_eq!(std::fs::read(dir.join("refs/main"))?, b"new");
        assert!(!lock_path.exists());

        // Abandoned without commit: removed only while it is still ours.
        drop(LockFile::acquire_at(
            &anchor,
            b"refs/main",
            FsyncComponent::Reference,
        )?);
        assert!(!lock_path.exists());
        let abandoned = LockFile::acquire_at(&anchor, b"refs/main", FsyncComponent::Reference)?;
        std::fs::remove_file(&lock_path)?;
        std::fs::write(&lock_path, b"other writer")?;
        drop(abandoned);
        assert_eq!(std::fs::read(&lock_path)?, b"other writer");

        std::fs::remove_file(&lock_path)?;
        let mut ours = LockFile::acquire_at(&anchor, b"refs/main", FsyncComponent::Reference)?;
        ours.write_all(b"ours")?;
        std::fs::remove_file(&lock_path)?;
        std::fs::write(&lock_path, b"other writer")?;
        assert!(matches!(ours.confirm_ownership(), Err(Error::Locked(_))));
        assert!(matches!(ours.commit(), Err(Error::Locked(_))));
        assert_eq!(std::fs::read(dir.join("refs/main"))?, b"new");
        assert_eq!(std::fs::read(&lock_path)?, b"other writer");

        std::fs::remove_file(&lock_path)?;
        std::os::unix::fs::symlink(dir.join("elsewhere"), &lock_path)?;
        assert!(matches!(
            LockFile::acquire_at(&anchor, b"refs/main", FsyncComponent::Reference),
            Err(Error::Locked(_))
        ));
        assert!(!dir.join("elsewhere").exists());
        assert!(matches!(
            LockFile::acquire_at(&anchor, b"", FsyncComponent::Reference),
            Err(Error::InvalidPath(_))
        ));
        std::fs::remove_dir_all(&dir)?;
        Ok(())
    }

    /// Pre-rename mismatch: if the lock path does not name the file we hold,
    /// commit refuses with Locked and publishes nothing (on Windows the
    /// deny-delete handle prevents setting this up by replacement, so the
    /// held identity is substituted instead).
    #[test]
    fn mismatched_identity_refuses_before_rename() -> Result<(), Error> {
        let dir = scratch("lock-mismatch")?;
        let target = dir.join("HEAD");
        std::fs::write(&target, b"old")?;
        let mut lock = LockFile::acquire(&target, FsyncComponent::Reference)?;
        lock.write_all(b"new")?;
        lock.identity = Identity::of_path(&target)?;
        assert!(matches!(lock.commit(), Err(Error::Locked(_))));
        assert_eq!(std::fs::read(&target)?, b"old");
        assert_eq!(std::fs::read(dir.join("HEAD.lock"))?, b"new");
        std::fs::remove_dir_all(&dir)?;
        Ok(())
    }

    /// Post-rename observation: our file is accepted; any other outcome is
    /// reported as uncertain with the observed state, and never rolled back.
    #[test]
    fn post_rename_observation_reports_uncertain_outcomes() -> Result<(), Error> {
        let dir = scratch("lock-observe")?;
        let ours_path = dir.join("ours");
        std::fs::write(&ours_path, b"ours")?;
        let ours = Identity::of_path(&ours_path)?;
        let target = dir.join("HEAD");

        std::fs::copy(&ours_path, dir.join("copy"))?;
        std::fs::rename(&ours_path, &target)?;
        observe_after_rename(&target, ours)?;

        // Replaced after publication (or published in place of ours). The
        // replacement is written first and renamed over the target, so it
        // never reuses our inode (ext4 can hand a freed inode straight back).
        std::fs::write(dir.join("replacement"), b"someone else")?;
        std::fs::rename(dir.join("replacement"), &target)?;
        let replaced = Identity::of_path(&target)?;
        match observe_after_rename(&target, ours) {
            Err(Error::Other(error)) => {
                let typed = error
                    .downcast_ref::<RenameOutcomeUncertainError>()
                    .ok_or(Error::Injected("type"))?;
                assert_eq!(typed.ours(), ours.parts());
                assert_eq!(
                    typed.observed(),
                    &ObservedTarget::File {
                        id: replaced.parts(),
                        content: b"someone else".to_vec(),
                        len: 12,
                    }
                );
                assert_eq!(typed.observed_content(), Some(&b"someone else"[..]));
                assert_eq!(typed.observed_len(), Some(12));
                assert!(error.to_string().contains("no longer has our identity"));
            }
            other => panic!("expected an uncertain outcome, got {other:?}"),
        }
        assert_eq!(
            std::fs::read(&target)?,
            b"someone else",
            "never rolled back"
        );

        // Nothing at the target.
        std::fs::remove_file(&target)?;
        match observe_after_rename(&target, ours) {
            Err(Error::Other(error)) => {
                let typed = error
                    .downcast_ref::<RenameOutcomeUncertainError>()
                    .ok_or(Error::Injected("type"))?;
                assert_eq!(typed.observed(), &ObservedTarget::Absent);
                assert_eq!(typed.observed_content(), None);
                assert!(error.to_string().contains("no entry (not found)"));
            }
            other => panic!("expected an uncertain outcome, got {other:?}"),
        }
        assert!(!target.exists());
        std::fs::remove_dir_all(&dir)?;
        Ok(())
    }

    /// Classification of a failed observation open, independent of the
    /// filesystem: only `NotFound` is absent; every other error is
    /// unavailable with its kind and OS code kept, with the separately
    /// probed identity when there is one; a probe that finds our file is
    /// "ours", not uncertain.
    #[test]
    fn failed_observation_open_is_classified_by_error_kind() -> Result<(), Error> {
        use std::io::{Error as IoError, ErrorKind};
        let dir = scratch("lock-classify")?;
        std::fs::write(dir.join("ours"), b"ours")?;
        std::fs::write(dir.join("other"), b"other")?;
        let ours = Identity::of_path(&dir.join("ours"))?;
        let other = Identity::of_path(&dir.join("other"))?;
        let probe_fails = || Err(IoError::from(ErrorKind::PermissionDenied));

        assert_eq!(
            classify_open_failure(IoError::from(ErrorKind::NotFound), || Ok(other), ours),
            Some(ObservedTarget::Absent)
        );
        let denied = classify_open_failure(
            IoError::new(ErrorKind::PermissionDenied, "denied"),
            probe_fails,
            ours,
        );
        assert!(
            matches!(
                &denied,
                Some(ObservedTarget::Unavailable {
                    id: None,
                    kind: ErrorKind::PermissionDenied,
                    raw_os_error: None,
                    message,
                }) if message == "denied"
            ),
            "{denied:?}"
        );
        // An OS error (Windows ERROR_SHARING_VIOLATION is 32) keeps its code
        // and the separately probed identity.
        let sharing = classify_open_failure(IoError::from_raw_os_error(32), || Ok(other), ours);
        assert!(
            matches!(
                &sharing,
                Some(ObservedTarget::Unavailable { id: Some(id), raw_os_error: Some(32), .. })
                    if *id == other.parts()
            ),
            "{sharing:?}"
        );
        // Our own file behind a sharing conflict is ours, not uncertain.
        assert_eq!(
            classify_open_failure(IoError::from_raw_os_error(32), || Ok(ours), ours),
            None
        );
        std::fs::remove_dir_all(&dir)?;
        Ok(())
    }

    /// Each observation variant on the real filesystem, with a truthful
    /// message: ours, a regular file, not a regular file, absent and (Unix:
    /// a symlink refused by no-follow) unavailable. Windows sharing denial is
    /// `windows_sharing_denial_is_unavailable_not_absent`.
    #[test]
    fn observation_reports_each_variant() -> Result<(), Error> {
        let dir = scratch("lock-variants")?;
        let target = dir.join("HEAD");
        std::fs::write(dir.join("ours"), b"ours")?;
        // Keep its identity allocated while later entries occupy the same name.
        let ours_file = File::open(dir.join("ours"))?;
        let ours = Identity::of_file(&ours_file)?;
        std::fs::rename(dir.join("ours"), &target)?;
        assert_eq!(observe(&target, ours), None);

        std::fs::write(dir.join("file"), b"file")?;
        std::fs::rename(dir.join("file"), &target)?;
        let file = Identity::of_path(&target)?;
        let observed = observe(&target, ours).ok_or(Error::Injected("file"))?;
        assert_eq!(
            observed,
            ObservedTarget::File {
                id: file.parts(),
                content: b"file".to_vec(),
                len: 4,
            }
        );
        assert!(observed.to_string().ends_with(", 4 bytes"), "{observed}");

        std::fs::remove_file(&target)?;
        std::fs::create_dir(&target)?;
        let directory = Identity::of_path(&target)?;
        let observed = observe(&target, ours).ok_or(Error::Injected("dir"))?;
        assert_eq!(
            observed,
            ObservedTarget::NotRegular {
                id: directory.parts()
            }
        );
        #[cfg(any(unix, windows))]
        {
            let root = Anchor::open(&dir, crate::fsx::Root::GitDir)?;
            assert_eq!(
                observe_anchored(&root, b"HEAD", ours).as_ref(),
                Some(&observed)
            );
            assert!(root.open_read(b"HEAD").is_err());
        }
        assert!(
            observed.to_string().contains("not a regular file"),
            "{observed}"
        );

        std::fs::remove_dir(&target)?;
        let observed = observe(&target, ours).ok_or(Error::Injected("absent"))?;
        assert_eq!(observed, ObservedTarget::Absent);
        assert_eq!(observed.to_string(), "no entry (not found)");

        #[cfg(unix)]
        {
            // No-follow refuses the symlink (ELOOP): it exists, so it is
            // unavailable with the separately probed identity, never absent.
            std::os::unix::fs::symlink("elsewhere", &target)?;
            let link = Identity::of_path(&target)?;
            let observed = observe(&target, ours).ok_or(Error::Injected("link"))?;
            match &observed {
                ObservedTarget::Unavailable {
                    id, raw_os_error, ..
                } => {
                    assert_eq!(*id, Some(link.parts()));
                    assert_eq!(*raw_os_error, Some(rustix::io::Errno::LOOP.raw_os_error()));
                }
                other => panic!("expected unavailable, got {other:?}"),
            }
            assert!(
                observed.to_string().starts_with("unavailable, "),
                "{observed}"
            );
            assert!(!observed.to_string().contains("not found"), "{observed}");
        }
        drop(ours_file);
        std::fs::remove_dir_all(&dir)?;
        Ok(())
    }

    thread_local! {
        /// Runs once, between the observation open and its read.
        static BETWEEN_OPEN_AND_READ: std::cell::RefCell<Option<Box<dyn FnOnce()>>> =
            std::cell::RefCell::new(None);
    }

    pub(super) fn between_open_and_read_hook() {
        if let Some(hook) = BETWEEN_OPEN_AND_READ.with(|cell| cell.borrow_mut().take()) {
            hook();
        }
    }

    /// One observation: the target is swapped between the open and the read,
    /// and the reported identity and bytes still both describe the file that
    /// was opened, never the opened identity with the newcomer's bytes.
    #[test]
    fn observation_takes_identity_and_content_from_one_handle() -> Result<(), Error> {
        let dir = scratch("lock-one-handle")?;
        let target = dir.join("HEAD");
        std::fs::write(dir.join("ours"), b"ours")?;
        let ours = Identity::of_path(&dir.join("ours"))?;
        std::fs::write(dir.join("first"), b"first writer")?;
        std::fs::rename(dir.join("first"), &target)?;
        let first = Identity::of_path(&target)?;
        std::fs::write(dir.join("second"), b"second")?;
        let second = Identity::of_path(&dir.join("second"))?;
        let (swap_target, swap_dir) = (target.clone(), dir.clone());
        BETWEEN_OPEN_AND_READ.with(|cell| {
            *cell.borrow_mut() = Some(Box::new(move || {
                // Move the opened file away (allowed: the observation shares
                // delete), then put another file at the name.
                let swapped = std::fs::rename(&swap_target, swap_dir.join("moved"))
                    .and_then(|()| std::fs::rename(swap_dir.join("second"), &swap_target));
                assert!(swapped.is_ok(), "{swapped:?}");
            }));
        });
        let observed = observe(&target, ours);
        assert_eq!(Identity::of_path(&target)?, second, "the hook swapped");
        assert_eq!(
            observed,
            Some(ObservedTarget::File {
                id: first.parts(),
                content: b"first writer".to_vec(),
                len: 12,
            })
        );
        std::fs::remove_dir_all(&dir)?;
        Ok(())
    }

    /// Windows: a target held open without FILE_SHARE_READ cannot be read.
    /// The observation reports it as unavailable with the sharing-violation
    /// code (and the identity from the no-data-access probe), never absent
    /// or not regular; our own file held that way is still accepted.
    #[cfg(windows)]
    #[test]
    fn windows_sharing_denial_is_unavailable_not_absent() -> Result<(), Error> {
        use std::os::windows::fs::OpenOptionsExt;
        const ERROR_SHARING_VIOLATION: i32 = 32;
        let dir = scratch("lock-sharing")?;
        let target = dir.join("HEAD");
        std::fs::write(dir.join("ours"), b"ours")?;
        let ours = Identity::of_path(&dir.join("ours"))?;
        std::fs::write(&target, b"held")?;
        let held = Identity::of_path(&target)?;
        let holder = OpenOptions::new()
            .read(true)
            .write(true)
            .share_mode(0)
            .open(&target)?;
        let observed = observe(&target, ours).ok_or(Error::Injected("held"))?;
        match &observed {
            ObservedTarget::Unavailable {
                id, raw_os_error, ..
            } => {
                assert_eq!(*raw_os_error, Some(ERROR_SHARING_VIOLATION), "{observed}");
                assert_eq!(*id, Some(held.parts()), "{observed}");
            }
            other => panic!("expected unavailable, got {other:?}"),
        }
        assert!(
            observed.to_string().starts_with("unavailable, "),
            "{observed}"
        );
        drop(holder);

        // Our own published file behind the same denial is accepted.
        let ours_path = dir.join("ours");
        let ours_holder = OpenOptions::new()
            .read(true)
            .write(true)
            .share_mode(0)
            .open(&ours_path)?;
        assert_eq!(observe(&ours_path, ours), None);
        drop(ours_holder);
        std::fs::remove_dir_all(&dir)?;
        Ok(())
    }

    /// An external path operation cannot remove a held lock. Publication
    /// renames the same open file to the target relative to its parent.
    #[cfg(windows)]
    #[test]
    fn windows_held_lock_cannot_be_deleted_or_renamed() -> Result<(), Error> {
        let dir = scratch("lock-windows")?;
        let target = dir.join("HEAD");
        std::fs::write(&target, b"old")?;
        let lock_path = dir.join("HEAD.lock");
        let root = Anchor::open(&dir, crate::fsx::Root::GitDir)?;
        let mut lock = LockFile::acquire_at(&root, b"HEAD", FsyncComponent::Reference)?;
        assert!(std::fs::remove_file(&lock_path).is_err());
        assert!(std::fs::rename(&lock_path, dir.join("moved")).is_err());
        assert!(lock_path.exists());
        let held = lock.identity;
        assert_eq!(Identity::of_path(&lock_path)?, held);
        assert_ne!(Identity::of_path(&target)?, held);
        lock.write_all(b"new")?;
        lock.commit()?;
        assert_eq!(std::fs::read(&target)?, b"new");
        assert_eq!(Identity::of_path(&target)?, held);
        assert!(!lock_path.exists());
        std::fs::remove_dir_all(&dir)?;
        Ok(())
    }

    /// Entries of `dir` with their bytes and inode, for "untouched" checks.
    #[cfg(unix)]
    fn tree(dir: &Path) -> Result<Vec<(std::ffi::OsString, Vec<u8>, u64)>, Error> {
        use std::os::unix::fs::MetadataExt;
        let mut entries = Vec::new();
        for entry in std::fs::read_dir(dir)? {
            let entry = entry?;
            let metadata = std::fs::symlink_metadata(entry.path())?;
            entries.push((
                entry.file_name(),
                std::fs::read(entry.path())?,
                metadata.ino(),
            ));
        }
        entries.sort();
        Ok(entries)
    }

    /// Retained parent anchor and descriptor-root identity: after acquire,
    /// the lock's parent `refs/heads` is renamed away and a decoy
    /// `refs/heads` (holding a foreign `main.lock`) takes its place. The decoy
    /// and the foreign lock are never touched and nothing is published. With
    /// the anchored backend, commit refuses because the root no longer
    /// reaches the held parent, and our lock is removed from the held
    /// (original) directory, so the writer leaves nothing of its own behind;
    /// drop also removes it there. The legacy path backend re-resolves by
    /// name, sees the foreign lock and refuses without touching it.
    #[cfg(unix)]
    #[test]
    fn anchored_lock_retains_its_parent_directory() -> Result<(), Error> {
        use crate::fsx::{HARDENING, Hardening, Root};
        let dir = scratch("lock-parent-swap")?;
        let heads = dir.join("refs/heads");
        let original = dir.join("refs/heads-original");
        std::fs::create_dir_all(&heads)?;
        std::fs::write(heads.join("main"), b"old")?;
        let anchor = Anchor::open(&dir, Root::GitDir)?;
        let anchored = HARDENING == Hardening::Anchored;
        let swap = || -> Result<Vec<(std::ffi::OsString, Vec<u8>, u64)>, Error> {
            std::fs::rename(&heads, &original)?;
            std::fs::create_dir(&heads)?;
            std::fs::write(heads.join("main.lock"), b"foreign")?;
            tree(&heads)
        };
        let restore = || -> Result<(), Error> {
            std::fs::remove_dir_all(&heads)?;
            let _ = std::fs::remove_file(original.join("main.lock"));
            std::fs::rename(&original, &heads)?;
            Ok(())
        };

        // A pooled lock must not publish into the moved directory either.
        if anchored {
            let held = anchor.sub(b"refs/heads")?;
            let mut lock = LockFile::acquire_pooled(&anchor, b"refs/heads/main", &held)?;
            lock.write_all(b"new")?;
            let decoy = swap()?;
            assert!(matches!(lock.commit(), Err(Error::Locked(_))));
            assert_eq!(tree(&heads)?, decoy);
            assert_eq!(std::fs::read(original.join("main"))?, b"old");
            assert!(!original.join("main.lock").exists());
            restore()?;
        }

        // Commit after the swap.
        let mut lock =
            LockFile::acquire_at(&anchor, b"refs/heads/main", FsyncComponent::Reference)?;
        lock.write_all(b"new")?;
        let decoy = swap()?;
        assert!(matches!(lock.confirm_ownership(), Err(Error::Locked(_))));
        let result = lock.commit();
        assert_eq!(tree(&heads)?, decoy, "decoy parent touched by commit");
        assert!(matches!(result, Err(Error::Locked(_))), "{result:?}");
        assert_eq!(std::fs::read(original.join("main"))?, b"old");
        // The anchored writer removes its own lock from the held directory.
        assert_eq!(original.join("main.lock").exists(), !anchored);
        restore()?;

        // Drop after the swap.
        let lock = LockFile::acquire_at(&anchor, b"refs/heads/main", FsyncComponent::Reference)?;
        let decoy = swap()?;
        drop(lock);
        assert_eq!(tree(&heads)?, decoy, "decoy parent touched by drop");
        assert_eq!(original.join("main.lock").exists(), !anchored);
        std::fs::remove_dir_all(&dir)?;
        Ok(())
    }

    /// Post-rename descriptor-root check: the parent is swapped exactly
    /// between the rename and the check (test hook). The content was renamed
    /// inside the original directory; the root no longer reaches it at the
    /// name, so commit reports `LockPublishedUnreachableError` (uncertain,
    /// post-publication), the decoy is untouched and nothing is rolled back.
    #[cfg(unix)]
    #[test]
    fn anchored_lock_reports_publication_the_root_cannot_reach() -> Result<(), Error> {
        use crate::fsx::Root;
        let dir = scratch("lock-unreachable")?;
        let heads = dir.join("refs/heads");
        let original = dir.join("refs/heads-original");
        std::fs::create_dir_all(&heads)?;
        std::fs::write(heads.join("main"), b"old")?;
        let anchor = Anchor::open(&dir, Root::GitDir)?;

        let mut lock =
            LockFile::acquire_at(&anchor, b"refs/heads/main", FsyncComponent::Reference)?;
        lock.write_all(b"new")?;
        let (swap_heads, swap_original) = (heads.clone(), original.clone());
        AFTER_RENAME.with(|cell| {
            *cell.borrow_mut() = Some(Box::new(move || {
                let swapped = std::fs::rename(&swap_heads, &swap_original)
                    .and_then(|()| std::fs::create_dir(&swap_heads))
                    .and_then(|()| std::fs::write(swap_heads.join("main"), b"decoy"));
                assert!(swapped.is_ok(), "{swapped:?}");
            }));
        });
        let decoy_before = || tree(&heads);
        let result = lock.commit();
        let error = match result {
            Err(error) => error,
            Ok(()) => panic!("an unreachable publication was reported as success"),
        };
        assert!(after_publication(&error), "{error:?}");
        match &error {
            Error::Other(inner) => {
                let typed = inner
                    .downcast_ref::<LockPublishedUnreachableError>()
                    .ok_or(Error::Injected("type"))?;
                assert!(typed.observed().is_some());
                assert!(inner.to_string().contains("uncertain"));
            }
            other => panic!("expected a typed post-publication error, got {other:?}"),
        }
        // Published in the original directory; the decoy keeps its content.
        assert_eq!(std::fs::read(original.join("main"))?, b"new");
        assert!(!original.join("main.lock").exists());
        assert_eq!(std::fs::read(heads.join("main"))?, b"decoy");
        assert_eq!(decoy_before()?.len(), 1);
        std::fs::remove_dir_all(&dir)?;
        Ok(())
    }

    /// PWR-504: the rename releases our lock, so a successor writer can take
    /// it and replace (or remove) the target before our post-rename identity
    /// check runs. The successor observed our publication inside the
    /// reachable directory; reporting `LockPublishedUnreachableError` here
    /// was the `reftable_lifecycle` CI flake. The interleaving is forced
    /// deterministically at the exact window with the test-only hook, for a
    /// root-level target and a nested one, replacement and removal.
    #[cfg(unix)]
    #[test]
    fn anchored_lock_superseded_by_successor_after_rename_is_published() -> Result<(), Error> {
        use crate::fsx::Root;
        for (target, remove) in [
            ("index", false),
            ("refs/heads/main", false),
            ("reftable/tables.list", false),
            ("refs/heads/main", true),
        ] {
            let dir = scratch("lock-successor")?;
            let path = dir.join(target);
            if let Some(parent) = path.parent() {
                std::fs::create_dir_all(parent)?;
            }
            std::fs::write(&path, b"old")?;
            let anchor = Anchor::open(&dir, Root::GitDir)?;
            let mut lock =
                LockFile::acquire_at(&anchor, target.as_bytes(), FsyncComponent::Reference)?;
            lock.write_all(b"ours")?;
            let (successor_dir, successor_path) = (dir.clone(), path.clone());
            let successor = std::rc::Rc::new(std::cell::Cell::new(false));
            let ran = successor.clone();
            AFTER_RENAME.with(|cell| {
                *cell.borrow_mut() = Some(Box::new(move || {
                    // The successor read our published content under its lock.
                    let seen = std::fs::read(&successor_path);
                    assert_eq!(seen.ok().as_deref(), Some(&b"ours"[..]));
                    let anchor = Anchor::open(&successor_dir, Root::GitDir);
                    let committed = anchor.and_then(|anchor| {
                        let mut next = LockFile::acquire_at(
                            &anchor,
                            target.as_bytes(),
                            FsyncComponent::Reference,
                        )?;
                        if remove {
                            std::fs::remove_file(&successor_path)?;
                            drop(next);
                            Ok(())
                        } else {
                            next.write_all(b"successor")?;
                            next.commit()
                        }
                    });
                    assert!(committed.is_ok(), "{committed:?}");
                    ran.set(true);
                }));
            });
            let result = lock.commit();
            assert!(successor.get(), "{target}: the interleaving did not run");
            assert!(result.is_ok(), "{target} remove={remove}: {result:?}");
            if remove {
                assert!(!path.exists(), "{target}");
            } else {
                assert_eq!(std::fs::read(&path)?, b"successor", "{target}");
            }
            assert!(!dir.join(format!("{target}.lock")).exists(), "{target}");
            std::fs::remove_dir_all(&dir)?;
        }
        Ok(())
    }

    /// Pre-rename errors are never classified as post-publication.
    #[test]
    fn only_post_rename_errors_are_after_publication() {
        assert!(!after_publication(&Error::Locked(PathBuf::from("x.lock"))));
        assert!(!after_publication(&Error::Injected("lock.before-rename")));
        assert!(after_publication(&unsynced(
            PathBuf::from("x"),
            Error::Injected("lock.after-rename")
        )));
    }

    /// The outer message asserts a mismatch only when one was observed; with
    /// an unavailable observation and no identity it says the identity could
    /// not be confirmed.
    #[test]
    fn uncertain_display_asserts_mismatch_only_when_observed() {
        let error = |observed| RenameOutcomeUncertainError {
            target: PathBuf::from("HEAD"),
            ours: (1, 2),
            observed,
        };
        let denied = std::io::Error::from(std::io::ErrorKind::PermissionDenied);

        let unknown = error(ObservedTarget::unavailable(None, &denied)).to_string();
        assert!(
            unknown.contains("could not confirm that the target still has our identity"),
            "{unknown}"
        );
        assert!(!unknown.contains("no longer has our identity"), "{unknown}");

        let probed = error(ObservedTarget::unavailable(Some((1, 3)), &denied)).to_string();
        assert!(probed.contains("no longer has our identity"), "{probed}");

        let absent = error(ObservedTarget::Absent).to_string();
        assert!(absent.contains("no longer has our identity"), "{absent}");
    }

    #[test]
    fn bounded_retries_only_repeat_contention() -> Result<(), Error> {
        use std::time::Duration;
        for limit in [Duration::ZERO, Duration::from_secs(1)] {
            let mut tries = 0;
            let result = retry_on_lock_contention(limit, || {
                tries += 1;
                if tries < 4 {
                    Err(Error::Locked("tables.list.lock".into()))
                } else {
                    Ok(())
                }
            });
            assert_eq!(tries, if limit.is_zero() { 1 } else { 4 });
            assert_eq!(result.is_ok(), !limit.is_zero());
        }
        let mut calls = 0;
        let result: Result<(), Error> = retry_on_lock_contention(Duration::MAX, || {
            calls += 1;
            Err(Error::Injected("not contention"))
        });
        assert!(matches!(result, Err(Error::Injected(_))));
        assert_eq!(calls, 1);
        Ok(())
    }

    /// Windows NTFS `ERROR_DELETE_PENDING` (303) and `ERROR_SHARING_VIOLATION`
    /// (32) during lock teardown classify as transient lock contention and
    /// trigger retries under timeout, while `PermissionDenied` (`ERROR_ACCESS_DENIED`)
    /// is never masked.
    #[test]
    fn windows_delete_pending_classifies_as_lock_contention_and_retries() {
        use std::io;
        use std::time::Duration;

        let lock_path = || PathBuf::from("packed-refs.lock");

        // Windows ERROR_DELETE_PENDING (303) and ERROR_SHARING_VIOLATION (32) -> Error::Locked.
        for code in [
            WINDOWS_ERROR_DELETE_PENDING,
            WINDOWS_ERROR_SHARING_VIOLATION,
        ] {
            let err = classify_lock_create_error_for_platform(
                Error::Io(io::Error::from_raw_os_error(code)),
                lock_path,
                true,
            );
            assert!(
                matches!(err, Error::Locked(ref p) if p == Path::new("packed-refs.lock")),
                "Windows os error {code} must classify as Error::Locked, got {err:?}"
            );
        }

        // Genuine permission errors (PermissionDenied / ERROR_ACCESS_DENIED=5) must NOT be masked.
        let denied = classify_lock_create_error_for_platform(
            Error::Io(io::Error::from(io::ErrorKind::PermissionDenied)),
            lock_path,
            true,
        );
        assert!(
            matches!(denied, Error::Io(ref e) if e.kind() == io::ErrorKind::PermissionDenied),
            "PermissionDenied must not be masked as Error::Locked: {denied:?}"
        );
        let access_denied = classify_lock_create_error_for_platform(
            Error::Io(io::Error::from_raw_os_error(5)),
            lock_path,
            true,
        );
        assert!(
            matches!(access_denied, Error::Io(_)),
            "ERROR_ACCESS_DENIED (5) must not be masked as Error::Locked: {access_denied:?}"
        );

        // Non-Windows platforms only treat AlreadyExists as contention.
        let non_win = classify_lock_create_error_for_platform(
            Error::Io(io::Error::from_raw_os_error(WINDOWS_ERROR_DELETE_PENDING)),
            lock_path,
            false,
        );
        assert!(
            matches!(non_win, Error::Io(_)),
            "raw os error 303 on non-Windows must remain Error::Io: {non_win:?}"
        );

        // Retry loop retries transient Windows ERROR_DELETE_PENDING (303) until lock clears.
        let mut attempts = 0usize;
        let outcome = retry_on_lock_contention(Duration::from_millis(200), || {
            attempts += 1;
            if attempts < 3 {
                Err(classify_lock_create_error_for_platform(
                    Error::Io(io::Error::from_raw_os_error(WINDOWS_ERROR_DELETE_PENDING)),
                    lock_path,
                    true,
                ))
            } else {
                Ok("acquired")
            }
        });
        assert_eq!(attempts, 3);
        assert_eq!(outcome.ok(), Some("acquired"));

        // Retry loop stops immediately on PermissionDenied without sleeping.
        let mut denied_attempts = 0usize;
        let denied_outcome: Result<(), Error> =
            retry_on_lock_contention(Duration::from_millis(200), || {
                denied_attempts += 1;
                Err(classify_lock_create_error_for_platform(
                    Error::Io(io::Error::from(io::ErrorKind::PermissionDenied)),
                    lock_path,
                    true,
                ))
            });
        assert_eq!(denied_attempts, 1);
        assert!(matches!(denied_outcome, Err(Error::Io(_))));
    }
}
