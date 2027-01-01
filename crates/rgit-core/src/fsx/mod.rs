//! Anchored filesystem access for write operations (PWR-194).
//!
//! Every write-path filesystem operation is expressed relative to an
//! [`Anchor`]: an open handle on one of three policy roots (the worktree, the
//! per-worktree Git directory, the common Git directory). Read-only
//! standalone diffs also anchor explicit operand directories. Relative paths are
//! `/`-separated native bytes; each component is resolved without following
//! symbolic links, so a parent directory swapped for a symlink after the
//! anchor was opened cannot redirect I/O outside its root.
//!
//! Unix and Windows select an anchored backend at compile time. Other
//! platforms select the legacy backend. Anchored operations report errors
//! when safe primitives are unavailable.

use std::fs::File;
use std::path::Path;
use std::sync::Arc;

use crate::Error;

pub(crate) mod fsync;
pub use fsync::{
    ExternalFsyncConfig, FsyncComponent, FsyncComponents, FsyncCounts, FsyncMethod, FsyncPolicy,
    current_fsync_policy, measure_fsync, with_external_fsync_config,
    with_external_fsync_config_and_includes, with_fsync_policy, with_permissive_fsync_config,
};
pub(crate) use fsync::{
    FsyncPolicyGuard, allow_invalid_fsync_config, current_fsync_scope, enter_fsync_policy,
    enter_fsync_scope, external_fsync_config,
};

#[cfg(not(any(unix, windows)))]
mod portable;
#[cfg(unix)]
mod unix;
#[cfg(not(any(unix, windows)))]
use portable as backend;
#[cfg(unix)]
use unix as backend;
#[cfg(unix)]
pub(crate) use unix::{DirCache, HeldAnchor};
#[cfg(windows)]
mod windows;
#[cfg(windows)]
use windows as backend;

#[cfg(any(target_os = "macos", target_os = "linux"))]
pub(crate) use rgit_fs_macos::descriptor_limit;
#[cfg(not(any(target_os = "macos", target_os = "linux")))]
pub(crate) fn descriptor_limit() -> usize {
    256
}

/// Git paths use slash separators and omit Windows verbatim prefixes.
/// This changes spelling only and never resolves an untrusted path.
pub(crate) fn git_path_spelling(bytes: Vec<u8>, windows: bool) -> Vec<u8> {
    if !windows {
        return bytes;
    }
    let bytes = if let Some(unc) = bytes.strip_prefix(br"\\?\UNC\") {
        [br"\\".as_slice(), unc].concat()
    } else if let Some(local) = bytes.strip_prefix(br"\\?\") {
        local.to_vec()
    } else {
        bytes
    };
    bytes
        .into_iter()
        .map(|byte| if byte == b'\\' { b'/' } else { byte })
        .collect()
}

/// Which guarantee the compiled filesystem backend provides for write
/// operations. Exposed as `rgit_core::write::FilesystemHardening`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum Hardening {
    /// Every component below a root is resolved through held directory
    /// descriptors without following symlinks (descriptor-root identity).
    Anchored,
    /// Legacy path-based I/O, selected deliberately for this platform: no
    /// protection against concurrent ancestor or leaf swaps.
    LegacyPath,
}

/// The guarantee of the compiled backend.
pub(crate) const HARDENING: Hardening = backend::HARDENING;

/// Which policy root an anchor represents (for diagnostics and policy).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Root {
    Worktree,
    GitDir,
    CommonDir,
    ExplicitDiff,
    /// A read-only object directory listed in `objects/info/alternates`.
    Alternate,
}

/// Stable identity of a file: `(dev, ino)` on Unix, `(volume serial, file
/// index)` on Windows. Never size or timestamps.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) struct FileId {
    pub(crate) volume: u64,
    pub(crate) index: u128,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Kind {
    File {
        executable: bool,
    },
    Symlink,
    Dir,
    /// FIFO, socket, device or anything else; never opened for content.
    Other,
}

/// Metadata of an entry, observed without following a final symlink.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Meta {
    pub(crate) kind: Kind,
    pub(crate) len: u64,
    pub(crate) disk_bytes: u64,
    pub(crate) id: FileId,
    /// Modification time, `(seconds, nanoseconds)` since the Unix epoch.
    pub(crate) mtime: (i64, u32),
    /// The index stat-data `ctime` field, `(seconds, nanoseconds)`. On Unix it
    /// is the inode status-change time (`st_ctime`). On Windows it is the
    /// creation time (`Metadata::created`), as Git for Windows records it.
    /// Creation time does not change when content is edited in place, so no
    /// check may rely on this field to detect such an edit.
    pub(crate) ctime: (i64, u32),
    #[cfg(unix)]
    pub(crate) uid: u32,
    #[cfg(unix)]
    pub(crate) gid: u32,
    #[cfg(unix)]
    pub(crate) links: u64,
}

/// Outcome of opening a leaf directly for regular-file inspection without a
/// separate pre-open `lstat`.
pub(crate) enum OpenRegular {
    /// Opened regular file plus metadata observed from the open descriptor.
    File(File, Meta),
    /// Entry does not exist.
    Missing,
    /// Non-regular entry (directory, symlink, FIFO, socket, device) with its
    /// no-follow metadata.
    Other(Meta),
}

/// Deterministic operation counts observed within a single [`measure_io`] scope
/// (including any scoped worker threads that inherit the scope).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct IoCounts {
    pub(crate) dir_opens: usize,
    pub(crate) lstats: usize,
    pub(crate) file_opens: usize,
    pub(crate) file_reads: usize,
}

#[derive(Default)]
pub(crate) struct IoScope {
    dir_opens: std::sync::atomic::AtomicUsize,
    lstats: std::sync::atomic::AtomicUsize,
    file_opens: std::sync::atomic::AtomicUsize,
    file_reads: std::sync::atomic::AtomicUsize,
}

static ACTIVE_IO_SCOPES: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

thread_local! {
    static CURRENT_IO_SCOPE: std::cell::RefCell<Option<Arc<IoScope>>> =
        const { std::cell::RefCell::new(None) };
}

pub(crate) struct IoScopeGuard {
    previous: Option<Arc<IoScope>>,
    active: bool,
}

impl Drop for IoScopeGuard {
    fn drop(&mut self) {
        if self.active {
            CURRENT_IO_SCOPE.with(|slot| {
                *slot.borrow_mut() = self.previous.take();
            });
            ACTIVE_IO_SCOPES.fetch_sub(1, std::sync::atomic::Ordering::Relaxed);
        }
    }
}

pub(crate) fn current_io_scope() -> Option<Arc<IoScope>> {
    if ACTIVE_IO_SCOPES.load(std::sync::atomic::Ordering::Relaxed) == 0 {
        return None;
    }
    CURRENT_IO_SCOPE.with(|slot| slot.borrow().clone())
}

pub(crate) fn enter_io_scope(scope: Option<Arc<IoScope>>) -> IoScopeGuard {
    let Some(scope) = scope else {
        return IoScopeGuard {
            previous: None,
            active: false,
        };
    };
    ACTIVE_IO_SCOPES.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let previous = CURRENT_IO_SCOPE.with(|slot| slot.borrow_mut().replace(scope));
    IoScopeGuard {
        previous,
        active: true,
    }
}

pub(crate) fn measure_io<T>(run: impl FnOnce() -> T) -> (T, IoCounts) {
    let scope = Arc::new(IoScope::default());
    let guard = enter_io_scope(Some(Arc::clone(&scope)));
    let result = run();
    drop(guard);
    let counts = IoCounts {
        dir_opens: scope.dir_opens.load(std::sync::atomic::Ordering::Relaxed),
        lstats: scope.lstats.load(std::sync::atomic::Ordering::Relaxed),
        file_opens: scope.file_opens.load(std::sync::atomic::Ordering::Relaxed),
        file_reads: scope.file_reads.load(std::sync::atomic::Ordering::Relaxed),
    };
    (result, counts)
}

#[inline]
fn record_io(select: impl FnOnce(&IoScope) -> &std::sync::atomic::AtomicUsize) {
    if ACTIVE_IO_SCOPES.load(std::sync::atomic::Ordering::Relaxed) == 0 {
        return;
    }
    CURRENT_IO_SCOPE.with(|slot| {
        if let Some(scope) = slot.borrow().as_ref() {
            select(scope).fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        }
    });
}

#[inline]
pub(super) fn record_lstat() {
    record_io(|scope| &scope.lstats);
}

#[inline]
fn record_dir_open() {
    record_io(|scope| &scope.dir_opens);
}

#[inline]
fn record_file_open() {
    record_io(|scope| &scope.file_opens);
}

#[inline]
fn record_file_read() {
    record_io(|scope| &scope.file_reads);
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
pub(crate) use unix::{cow_details, current_owner, has_user_attributes, shares_blocks};
#[cfg(target_os = "macos")]
pub(crate) use unix::{purge_extended_attributes, set_checkout_metadata};

/// An open directory within one policy root.
#[derive(Clone)]
pub(crate) struct Anchor {
    root: Root,
    inner: Arc<backend::Dir>,
}

// Debug integration tests count actual anchored operations in a fresh CLI
// process, including the width of each directory scan. Never emit paths.
#[cfg(all(feature = "failpoints", debug_assertions))]
pub(crate) fn observe_io(operation: &str, work: usize) {
    static ENABLED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    if *ENABLED.get_or_init(|| std::env::var_os("RGIT_TEST_COUNT_IO").is_some()) {
        eprintln!("rgit-test-io {operation} {work}");
    }
}

impl Anchor {
    /// Open `path` as the anchor for `root`. The root path itself is resolved
    /// once (it may legitimately be reached through a symlink, as C Git
    /// allows); everything below it is resolved through the handle.
    pub(crate) fn open(path: &Path, root: Root) -> Result<Self, Error> {
        Ok(Self {
            root,
            inner: Arc::new(backend::Dir::open(path)?),
        })
    }

    #[allow(dead_code)] // Frozen API (decision 0004); no caller needs the policy root yet.
    pub(crate) fn root(&self) -> Root {
        self.root
    }

    /// Diagnostic path of this anchor; never used for I/O.
    pub(crate) fn display_path(&self) -> &Path {
        self.inner.display_path()
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    pub(crate) fn git_entry_owned_by(&self, uid: u32) -> Result<bool, Error> {
        self.inner.git_entry_owned_by(uid)
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    pub(crate) fn owned_by(&self, uid: u32) -> Result<bool, Error> {
        self.inner.owned_by(uid)
    }

    #[cfg(windows)]
    pub(crate) fn owned_by_current_user(&self) -> Result<bool, Error> {
        self.inner.owned_by_current_user()
    }

    /// Descend to a subdirectory without following symlinks. A missing,
    /// non-directory or symlinked component is an error.
    pub(crate) fn sub(&self, rel: &[u8]) -> Result<Self, Error> {
        #[cfg(all(feature = "failpoints", debug_assertions))]
        observe_io("sub", 1);
        record_dir_open();
        Ok(Self {
            root: self.root,
            inner: Arc::new(self.inner.sub(rel)?),
        })
    }

    /// `lstat` relative to the anchor; `None` when absent.
    /// Metadata of the held directory itself.
    #[cfg(target_os = "macos")]
    pub(crate) fn is_apfs(&self) -> std::io::Result<bool> {
        rgit_fs_macos::is_apfs(self.inner.fd())
    }

    /// Consume a fresh directory stream once. The caller must own the
    /// iteration offset. Relative opens through this anchor are unaffected.
    #[cfg(target_os = "macos")]
    pub(crate) fn apfs_fresh_entries(
        &self,
        limit: usize,
    ) -> Option<Vec<rgit_fs_macos::DirectoryEntry>> {
        let entries = rgit_fs_macos::read_directory(self.inner.fd(), limit).ok()??;
        #[cfg(all(feature = "failpoints", debug_assertions))]
        observe_io("scan", entries.len() + 1);
        Some(entries)
    }

    #[cfg(target_os = "macos")]
    pub(crate) fn apfs_entries(
        &self,
        limit: usize,
    ) -> std::io::Result<Option<Vec<rgit_fs_macos::DirectoryEntry>>> {
        use rustix::fs::{Mode, OFlags, openat};
        use std::os::fd::AsFd;
        // Bulk iteration advances the offset. Reopen the held directory
        // relative to itself to get an independent open file description.
        let fd = openat(
            self.inner.fd(),
            c".",
            OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC,
            Mode::empty(),
        )?;
        rgit_fs_macos::read_directory(fd.as_fd(), limit)
    }

    pub(crate) fn meta(&self) -> Result<Meta, Error> {
        self.inner.meta()
    }

    pub(crate) fn lstat(&self, rel: &[u8]) -> Result<Option<Meta>, Error> {
        #[cfg(all(feature = "failpoints", debug_assertions))]
        observe_io("lstat", 1);
        record_lstat();
        self.inner.lstat(rel)
    }

    /// Open a regular file for reading: final component not followed, FIFOs
    /// never block, and the returned [`Meta`] describes the opened handle.
    /// Anything but a regular file is refused.
    pub(crate) fn open_read(&self, rel: &[u8]) -> Result<(File, Meta), Error> {
        #[cfg(all(feature = "failpoints", debug_assertions))]
        observe_io("open_read", 1);
        record_file_open();
        self.inner.open_read(rel)
    }

    /// Open a regular file for reading without a separate pre-open `lstat`.
    /// Final component is never followed and FIFOs never block. Non-regular
    /// entries and missing paths are classified cleanly without leaking an
    /// open descriptor.
    pub(crate) fn open_regular(&self, rel: &[u8]) -> Result<OpenRegular, Error> {
        #[cfg(all(feature = "failpoints", debug_assertions))]
        observe_io("open_read", 1);
        record_file_open();
        self.inner.open_regular(rel)
    }

    pub(crate) fn read_link(&self, rel: &[u8]) -> Result<Vec<u8>, Error> {
        self.inner.read_link(rel)
    }

    /// Entries of a directory (excluding `.`/`..`), not following symlinks.
    pub(crate) fn read_dir(&self, rel: &[u8]) -> Result<Vec<(Vec<u8>, Kind)>, Error> {
        let entries = self.inner.read_dir(rel)?;
        #[cfg(all(feature = "failpoints", debug_assertions))]
        observe_io("scan", entries.len() + 1);
        Ok(entries)
    }

    /// Entry names and types, like `read_dir`, but a regular file's
    /// `executable` flag is unspecified: backends that report entry types
    /// avoid a per-entry stat.
    pub(crate) fn read_dir_types(&self, rel: &[u8]) -> Result<Vec<(Vec<u8>, Kind)>, Error> {
        let entries = self.inner.read_dir_types(rel)?;
        #[cfg(all(feature = "failpoints", debug_assertions))]
        observe_io("scan", entries.len() + 1);
        Ok(entries)
    }

    /// Create a new file exclusively (fails if anything exists, including a
    /// dangling symlink) with Unix permission bits `mode`.
    pub(crate) fn create_new(&self, rel: &[u8], mode: u32) -> Result<File, Error> {
        crash_cut();
        #[cfg(all(feature = "failpoints", debug_assertions))]
        observe_io("create_new", 1);
        self.inner.create_new(rel, mode)
    }

    /// Create a directory; `Ok(false)` if a directory already exists there.
    pub(crate) fn mkdir(&self, rel: &[u8]) -> Result<bool, Error> {
        crash_cut();
        self.inner.mkdir(rel)
    }

    /// Atomic rename that never replaces an existing entry
    /// ([`Error::AlreadyExists`]) or refuses ([`Error::UnsupportedCapability`]).
    pub(crate) fn rename_noreplace(&self, from: &[u8], to: &[u8]) -> Result<(), Error> {
        crash_cut();
        self.inner.rename_noreplace(from, to)
    }

    /// Atomic no-replace rename between separately anchored directories.
    pub(crate) fn rename_to(
        &self,
        from: &[u8],
        destination: &Self,
        to: &[u8],
    ) -> Result<(), Error> {
        crash_cut();
        self.inner.rename_to(from, &destination.inner, to)
    }

    /// Create a Windows lock with DELETE access and deny delete sharing.
    #[cfg(windows)]
    pub(crate) fn create_lock(&self, rel: &[u8]) -> Result<rgit_fs_win::RenameSource, Error> {
        crash_cut();
        self.inner.create_lock(rel)
    }

    #[cfg(windows)]
    pub(crate) fn rename_lock(
        &self,
        file: &rgit_fs_win::RenameSource,
        to: &[u8],
        mode: rgit_fs_win::RenameMode,
    ) -> Result<(), Error> {
        crash_cut();
        self.inner.rename_lock(file, to, mode)
    }

    /// Observe identity and kind from one handle. Only regular files may
    /// be read for content.
    #[cfg(any(unix, windows))]
    pub(crate) fn open_observation(&self, rel: &[u8]) -> Result<(File, Meta), Error> {
        self.inner.open_observation(rel)
    }

    /// Atomic rename replacing `to` (lock publication only).
    #[cfg(not(windows))]
    pub(crate) fn rename_replace(&self, from: &[u8], to: &[u8]) -> Result<(), Error> {
        crash_cut();
        self.inner.rename_replace(from, to)
    }

    /// Replace a checked worktree leaf with a complete temporary entry.
    pub(crate) fn replace_worktree(&self, from: &[u8], to: &[u8]) -> Result<(), Error> {
        crash_cut();
        self.inner.rename_replace(from, to)
    }

    /// Hard link `to` to `from`; never replaces an existing `to`.
    pub(crate) fn hard_link(&self, from: &[u8], to: &[u8]) -> Result<(), Error> {
        crash_cut();
        self.inner.hard_link(from, to)
    }

    /// Link a leaf between two held directories without following it.
    #[cfg(any(unix, windows))]
    pub(crate) fn hard_link_to(&self, from: &[u8], target: &Self, to: &[u8]) -> Result<(), Error> {
        crash_cut();
        self.inner.hard_link_to(from, &target.inner, to)
    }

    pub(crate) fn unlink(&self, rel: &[u8]) -> Result<(), Error> {
        crash_cut();
        self.inner.unlink(rel)
    }

    /// Open a regular file for appending, creating it with permission bits
    /// `mode` if absent. The final component is never followed, the open
    /// never blocks, and anything but a regular file (as seen on the handle)
    /// is refused. Returns the file and whether it was created.
    pub(crate) fn open_append(&self, rel: &[u8], mode: u32) -> Result<(File, bool), Error> {
        crash_cut();
        self.inner.open_append(rel, mode)
    }

    /// Remove an empty directory; never follows a final symlink.
    pub(crate) fn rmdir(&self, rel: &[u8]) -> Result<(), Error> {
        crash_cut();
        self.inner.rmdir(rel)
    }

    /// Create a symbolic link `rel` with target bytes `target`; never
    /// replaces an existing entry.
    pub(crate) fn symlink(&self, target: &[u8], rel: &[u8]) -> Result<(), Error> {
        crash_cut();
        self.inner.symlink(target, rel)
    }

    /// Atomically exchange two existing entries; `Ok(false)` when the
    /// filesystem has no atomic exchange.
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    pub(crate) fn exchange(&self, a: &[u8], b: &[u8]) -> Result<bool, Error> {
        crash_cut();
        self.inner.exchange(a, b)
    }

    /// Try cloning into a new entry on a macOS filesystem.
    #[cfg(target_os = "macos")]
    pub(crate) fn try_clone_new_file(&self, source: &File, to: &[u8]) -> Result<bool, Error> {
        crash_cut();
        self.inner.try_clone_new_file(source, to)
    }

    /// Adjust the held directory's permissions without resolving its path again.
    #[cfg(unix)]
    pub(crate) fn adjust_directory_mode(
        &self,
        adjust: impl FnOnce(u32) -> u32,
    ) -> Result<(), Error> {
        self.inner.adjust_directory_mode(adjust)
    }

    /// Flush the anchored directory's entries when `component` is enabled in
    /// the active [`FsyncPolicy`] (no-op where unsupported or disabled).
    pub(crate) fn sync_component(&self, component: FsyncComponent) -> Result<(), Error> {
        let policy = current_fsync_policy();
        if !policy.should_sync(component) {
            return Ok(());
        }
        let synced = self.inner.sync(policy.method)?;
        if synced {
            trace_write("dir-sync", component.name().as_bytes());
            let full = cfg!(target_os = "macos") && policy.method == FsyncMethod::Full;
            fsync::record_dir_sync(component, full);
        }
        Ok(())
    }

    /// Identity of the directory this anchor holds. The anchored backend
    /// reads it from the held descriptor (`fstat`), so it names the opened
    /// directory even if a path to it has since been replaced. The legacy
    /// backend reads it by path.
    #[cfg_attr(not(any(unix, windows)), allow(dead_code))]
    pub(crate) fn id(&self) -> Result<FileId, Error> {
        self.inner.id()
    }

    /// Available free space (in bytes) on the filesystem backing this anchor.
    pub(crate) fn available_space(&self) -> Result<Option<u64>, Error> {
        self.inner.available_space()
    }
}

/// Volumes holding data staged by [`FsyncMethod::Batch`] that still owe a
/// barrier in [`settle`]. Process-wide on purpose: a publication must wait for
/// every write that preceded it, even one made by a worker thread or on behalf
/// of a different file.
#[cfg(unix)]
static HAS_UNFLUSHED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
#[cfg(unix)]
static UNFLUSHED: std::sync::Mutex<std::collections::BTreeMap<u64, File>> =
    std::sync::Mutex::new(std::collections::BTreeMap::new());

/// Perform the low-level writeout syscall for [`FsyncMethod::WriteoutOnly`] and
/// the staging phase of [`FsyncMethod::Batch`].
fn writeout_file(file: &File) -> Result<(), Error> {
    #[cfg(target_os = "linux")]
    {
        match rustix::fs::fdatasync(file) {
            Ok(()) => return Ok(()),
            Err(rustix::io::Errno::NOSYS | rustix::io::Errno::INVAL) => {}
            Err(error) => return Err(std::io::Error::from(error).into()),
        }
        rustix::fs::fsync(file).map_err(std::io::Error::from)?;
        Ok(())
    }
    #[cfg(all(unix, not(target_os = "linux")))]
    {
        // On macOS, POSIX fsync(2) flushes the page cache to the drive without
        // issuing F_FULLFSYNC, matching C Git's writeout-only behavior.
        rustix::fs::fsync(file).map_err(std::io::Error::from)?;
        Ok(())
    }
    #[cfg(not(unix))]
    {
        file.sync_all()?;
        Ok(())
    }
}

/// Perform a plain `fsync(2)` (Unix/macOS) or `File::sync_all()` (Windows).
fn plain_fsync_file(file: &File) -> Result<(), Error> {
    #[cfg(unix)]
    {
        rustix::fs::fsync(file).map_err(std::io::Error::from)?;
        Ok(())
    }
    #[cfg(not(unix))]
    {
        file.sync_all()?;
        Ok(())
    }
}

/// Hand a file's data to its drive under the active [`FsyncPolicy`].
///
/// When `component` is disabled in the active policy, this is a zero-syscall
/// no-op. In [`FsyncMethod::Batch`], the file is written out and its volume is
/// queued for the next [`settle`] barrier. In [`FsyncMethod::Fsync`] and
/// [`FsyncMethod::WriteoutOnly`], the file is synced directly without
/// `F_FULLFSYNC`. In [`FsyncMethod::Full`], `File::sync_all()` (`F_FULLFSYNC`
/// on macOS) is issued immediately.
pub(crate) fn write_through(file: &File, component: FsyncComponent) -> Result<(), Error> {
    let policy = current_fsync_policy();
    if !policy.should_sync(component) {
        return Ok(());
    }
    match policy.method {
        FsyncMethod::Fsync => {
            trace_write("handoff", component.name().as_bytes());
            plain_fsync_file(file)?;
            fsync::record_file_sync(component, false);
        }
        FsyncMethod::WriteoutOnly => {
            trace_write("handoff", component.name().as_bytes());
            writeout_file(file)?;
            fsync::record_file_sync(component, false);
        }
        FsyncMethod::Batch => {
            trace_write("handoff", component.name().as_bytes());
            writeout_file(file)?;
            #[cfg(unix)]
            {
                let volume = file_id(file)?.volume;
                let mut unflushed = UNFLUSHED
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                if let std::collections::btree_map::Entry::Vacant(entry) = unflushed.entry(volume) {
                    entry.insert(file.try_clone()?);
                }
                HAS_UNFLUSHED.store(true, std::sync::atomic::Ordering::Release);
            }
            fsync::record_file_sync(component, false);
        }
        FsyncMethod::Full => {
            trace_write("handoff", component.name().as_bytes());
            file.sync_all()?;
            trace_write("flush", component.name().as_bytes());
            fsync::record_file_sync(component, cfg!(target_os = "macos"));
        }
    }
    Ok(())
}

/// Sync a single file completely under the active [`FsyncPolicy`].
///
/// For [`FsyncMethod::Batch`], this writes out the file and settles its drive
/// barrier immediately; for all other methods it delegates to [`write_through`].
pub(crate) fn sync_file(file: &File, component: FsyncComponent) -> Result<(), Error> {
    let policy = current_fsync_policy();
    if !policy.should_sync(component) {
        return Ok(());
    }
    write_through(file, component)?;
    if policy.method == FsyncMethod::Batch {
        settle()?;
    }
    Ok(())
}

/// Flush every drive that still owes a barrier for earlier [`FsyncMethod::Batch`]
/// [`write_through`] calls. One barrier covers all prior writes to its device,
/// however many files they touched.
///
/// When no volumes have pending batch writeouts (including all non-`batch`
/// methods and `core.fsync=none`), this is a single atomic check with zero
/// syscalls and no mutex acquisition.
pub(crate) fn settle() -> Result<(), Error> {
    #[cfg(unix)]
    {
        let policy = current_fsync_policy();
        if policy.method != FsyncMethod::Batch || policy.components.is_empty() {
            return Ok(());
        }
        if !HAS_UNFLUSHED.load(std::sync::atomic::Ordering::Acquire) {
            return Ok(());
        }
        let mut unflushed = UNFLUSHED
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        while let Some(entry) = unflushed.first_entry() {
            trace_write("flush", b"-");
            #[cfg(target_os = "macos")]
            entry.get().sync_all()?;
            #[cfg(not(target_os = "macos"))]
            rustix::fs::fsync(entry.get()).map_err(std::io::Error::from)?;
            entry.remove();
            fsync::record_settle_barrier(cfg!(target_os = "macos"));
        }
        HAS_UNFLUSHED.store(false, std::sync::atomic::Ordering::Release);
    }
    Ok(())
}

/// Sync every file in `files` under `component` before the caller publishes
/// any of them. No-op when `component` is disabled in the active policy.
pub(crate) fn sync_files<'a>(
    files: impl IntoIterator<Item = &'a File>,
    component: FsyncComponent,
) -> Result<(), Error> {
    let policy = current_fsync_policy();
    if !policy.should_sync(component) {
        return Ok(());
    }
    for file in files {
        write_through(file, component)?;
    }
    if policy.method == FsyncMethod::Batch {
        settle()?;
    }
    Ok(())
}

/// Debug integration tests budget durability work and lock hold spans per
/// command from the order of these events. `name` is at most the leaf of a
/// lock target, never a path.
#[cfg(debug_assertions)]
pub(crate) fn trace_write(event: &str, name: &[u8]) {
    static ENABLED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    if *ENABLED.get_or_init(|| std::env::var_os("RGIT_TEST_TRACE_WRITES").is_some()) {
        eprintln!("rgit-test-write {event} {}", String::from_utf8_lossy(name));
    }
}

#[cfg(not(debug_assertions))]
#[inline(always)]
pub(crate) fn trace_write(_event: &str, _name: &[u8]) {}

/// Crash simulation: `RGIT_TEST_CRASH_AT=<n>` aborts the process before its
/// `n`th change to any directory entry, counted from one. Sweeping `n` covers
/// every on-disk state a killed command can leave, including those between
/// named failpoints. Compiled out like `write::failpoint`.
#[cfg(all(feature = "failpoints", debug_assertions))]
fn crash_cut() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    static TARGET: std::sync::OnceLock<Option<usize>> = std::sync::OnceLock::new();
    static CHANGES: AtomicUsize = AtomicUsize::new(0);
    let target = TARGET.get_or_init(|| {
        std::env::var("RGIT_TEST_CRASH_AT")
            .ok()
            .and_then(|value| value.parse().ok())
    });
    if let Some(target) = *target
        && CHANGES.fetch_add(1, Ordering::Relaxed) + 1 == target
    {
        std::process::abort();
    }
}

#[cfg(not(all(feature = "failpoints", debug_assertions)))]
#[inline(always)]
fn crash_cut() {}

/// Identity of an open file handle.
pub(crate) fn file_id(file: &File) -> Result<FileId, Error> {
    backend::file_id(file)
}

/// Read an open regular file whose `fstat` length was `expected_len` into
/// `buf`, reusing `buf`'s allocation.
///
/// For files up to 64 MiB, requests `expected_len + 1` bytes in one `read()`
/// call so unchanged regular files complete in 1 syscall instead of the 2
/// syscalls (`read(len)` + `read() == 0`) performed by `File::read_to_end`.
/// Short reads, concurrent truncations, and concurrent growth all drain to
/// true EOF.
pub(crate) fn read_regular_into(
    file: &mut File,
    expected_len: u64,
    buf: &mut Vec<u8>,
) -> std::io::Result<()> {
    use std::io::Read;

    // Stay well below Linux's MAX_RW_COUNT (0x7fff_f000) and avoid large
    // upfront reservations on huge files.
    const MAX_SINGLE_READ: u64 = 64 * 1024 * 1024;

    buf.clear();
    if expected_len > MAX_SINGLE_READ {
        return read_to_eof(file, buf, None);
    }
    let expected = expected_len as usize;
    let probe = expected + 1;
    buf.resize(probe, 0);
    let n = loop {
        record_file_read();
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
    read_to_eof(file, buf, None)
}

/// Like [`read_regular_into`], but stops and returns `Ok(false)` if the file
/// exceeds `max_bytes`.
pub(crate) fn read_regular_into_bounded(
    file: &mut File,
    expected_len: u64,
    max_bytes: u64,
    buf: &mut Vec<u8>,
) -> std::io::Result<bool> {
    use std::io::Read;

    buf.clear();
    if expected_len > max_bytes {
        return Ok(false);
    }
    let max_usize = usize::try_from(max_bytes).unwrap_or(usize::MAX - 1);
    let expected = expected_len as usize;
    let probe = expected.saturating_add(1).min(max_usize.saturating_add(1));
    buf.resize(probe, 0);
    let n = loop {
        record_file_read();
        match file.read(&mut buf[..probe]) {
            Ok(n) => break n,
            Err(err) if err.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(err) => {
                buf.clear();
                return Err(err);
            }
        }
    };
    if n > max_usize {
        buf.clear();
        return Ok(false);
    }
    if n == expected || n == 0 {
        buf.truncate(n);
        return Ok(true);
    }
    buf.truncate(n);
    read_to_eof(file, buf, Some(max_usize))?;
    if buf.len() > max_usize {
        buf.clear();
        return Ok(false);
    }
    Ok(true)
}

fn read_to_eof(
    file: &mut File,
    buf: &mut Vec<u8>,
    max_bytes: Option<usize>,
) -> std::io::Result<()> {
    use std::io::Read;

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
        record_file_read();
        match file.read(&mut chunk[..limit]) {
            Ok(0) => return Ok(()),
            Ok(n) => buf.extend_from_slice(&chunk[..n]),
            Err(err) if err.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(err) => return Err(err),
        }
    }
}

/// Delete exactly the held Windows lock file, even if its parent moved.
#[cfg(windows)]
pub(crate) fn delete_lock(file: &File) -> Result<(), Error> {
    windows::delete_lock(file)
}

/// Try cloning into an unpublished, empty destination on a Linux filesystem.
#[cfg(all(
    target_os = "linux",
    not(any(target_arch = "sparc", target_arch = "sparc64"))
))]
pub(crate) fn try_clone_file_data(source: &File, destination: &File) -> Result<bool, Error> {
    unix::try_clone_file_data(source, destination)
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
pub(crate) use rgit_fs_macos::Snapshot;
#[cfg(not(any(target_os = "macos", target_os = "linux")))]
pub(crate) type Snapshot = Vec<u8>;

/// `len` private bytes that `fill` initializes before they are shared.
pub(crate) fn filled(
    len: usize,
    fill: impl FnOnce(&mut [u8]) -> std::io::Result<()>,
) -> std::io::Result<Snapshot> {
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    {
        Snapshot::fill(len, fill)
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    {
        let mut bytes = Vec::new();
        bytes
            .try_reserve_exact(len)
            .map_err(std::io::Error::other)?;
        bytes.resize(len, 0);
        fill(&mut bytes)?;
        Ok(bytes)
    }
}

impl Anchor {
    pub(crate) fn snapshot(&self, path: &[u8]) -> Result<Option<Snapshot>, Error> {
        let (file, meta) = match self.open_read(path) {
            Ok(pair) => pair,
            Err(Error::Io(err)) if err.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(err) => return Err(err),
        };
        if meta.len == 0 || meta.len > isize::MAX as u64 {
            return Err(std::io::Error::from(std::io::ErrorKind::InvalidData).into());
        }
        let len = meta.len as usize;
        #[cfg(any(target_os = "macos", target_os = "linux"))]
        let bytes = Snapshot::read(file, len)?;
        #[cfg(not(any(target_os = "macos", target_os = "linux")))]
        let bytes = {
            use std::io::Read;
            let mut bytes = Vec::new();
            bytes
                .try_reserve_exact(len)
                .map_err(std::io::Error::other)?;
            file.take(meta.len).read_to_end(&mut bytes)?;
            if bytes.len() != len {
                return Err(std::io::Error::from(std::io::ErrorKind::UnexpectedEof).into());
            }
            bytes
        };
        Ok(Some(bytes))
    }
}

#[cfg(test)]
mod read_regular_tests {
    use super::*;
    use std::io::Seek;

    #[test]
    fn read_regular_into_handles_exact_empty_growth_and_truncation() -> std::io::Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("sample");
        let mut buf = Vec::new();

        // Empty file: completes in 1 read syscall.
        std::fs::write(&path, b"")?;
        let mut file = File::open(&path)?;
        let (res, counts) = measure_io(|| read_regular_into(&mut file, 0, &mut buf));
        res?;
        assert!(buf.is_empty());
        assert_eq!(counts.file_reads, 1);

        // Exact-size regular file: completes in 1 read syscall.
        let payload = b"hello regular file\n".repeat(200);
        std::fs::write(&path, &payload)?;
        let mut file = File::open(&path)?;
        let (res, counts) =
            measure_io(|| read_regular_into(&mut file, payload.len() as u64, &mut buf));
        res?;
        assert_eq!(buf, payload);
        assert_eq!(counts.file_reads, 1);
        let cap_before = buf.capacity();

        // Reuses buffer capacity across subsequent same-or-smaller reads.
        let small = b"tiny";
        std::fs::write(&path, small)?;
        let mut file = File::open(&path)?;
        let (res, counts) =
            measure_io(|| read_regular_into(&mut file, small.len() as u64, &mut buf));
        res?;
        assert_eq!(buf, small);
        assert_eq!(counts.file_reads, 1);
        assert_eq!(buf.capacity(), cap_before);

        // Simulated concurrent growth (expected_len < actual len): drains to EOF.
        std::fs::write(&path, &payload)?;
        let mut file = File::open(&path)?;
        read_regular_into(&mut file, 10, &mut buf)?;
        assert_eq!(buf, payload);

        // Simulated concurrent growth from empty (expected_len == 0, actual > 0).
        file.rewind()?;
        read_regular_into(&mut file, 0, &mut buf)?;
        assert_eq!(buf, payload);

        // Simulated concurrent truncation (expected_len > actual len).
        std::fs::write(&path, b"short")?;
        let mut file = File::open(&path)?;
        read_regular_into(&mut file, 1024, &mut buf)?;
        assert_eq!(buf, b"short");

        // Bounded helper rejects files exceeding max_bytes (both static and grown).
        std::fs::write(&path, b"0123456789")?;
        let mut file = File::open(&path)?;
        assert!(read_regular_into_bounded(&mut file, 10, 10, &mut buf)?);
        assert_eq!(buf, b"0123456789");
        file.rewind()?;
        assert!(!read_regular_into_bounded(&mut file, 10, 9, &mut buf)?);
        file.rewind()?;
        assert!(!read_regular_into_bounded(&mut file, 4, 9, &mut buf)?);
        Ok(())
    }
}
