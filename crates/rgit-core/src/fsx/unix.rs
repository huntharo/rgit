//! OWNER: WP1. Descriptor-relative backend for Unix (decision 0004).
//!
//! A [`Dir`] holds an open directory descriptor. Every relative path is
//! resolved from that descriptor using Linux openat2 with constrained
//! resolution or one component at a time with openat(O_NOFOLLOW|O_DIRECTORY).
//! The final component is operated on with the
//! `*at` call relative to its parent's descriptor without following it. A
//! path is never re-joined into an ambient pathname for I/O, so swapping an
//! ancestor directory for a symlink after the anchor was opened cannot
//! redirect an operation: the swapped component is refused (`ELOOP`/
//! `ENOTDIR`). I/O stays within the directory identity opened as each root
//! ("descriptor-root identity"); a directory that is moved elsewhere while a
//! descriptor on it is held is still that same directory. This is not a
//! general sandbox (see decision 0004 for the threat model).

use std::fs::File;
use std::os::fd::{AsFd, BorrowedFd, OwnedFd};
use std::path::{Path, PathBuf};

use rustix::fs::{AtFlags, FileType, Mode, OFlags};
use rustix::io::Errno;

use super::{Anchor, FileId, Kind, Meta, OpenRegular};
use crate::Error;

/// This backend anchors every operation (decision 0004).
pub(crate) const HARDENING: super::Hardening = super::Hardening::Anchored;

pub(crate) struct Dir {
    fd: OwnedFd,
    path: PathBuf,
}

/// A directory anchor returned from [`DirCache::get_held`], avoiding an
/// `Arc::clone` on every cached prefix hit.
pub(crate) enum HeldAnchor<'a> {
    Borrowed(&'a Anchor),
    Owned(Anchor),
}

impl std::ops::Deref for HeldAnchor<'_> {
    type Target = Anchor;

    fn deref(&self) -> &Anchor {
        match self {
            Self::Borrowed(anchor) => anchor,
            Self::Owned(anchor) => anchor,
        }
    }
}

/// A single read pass over sorted worktree paths. Keep only the current
/// prefix. Even with four concurrent stat workers and the serial reader
/// we retain at most 60 descriptors. Longer suffixes use Dir::descend.
pub(crate) struct DirCache<'a> {
    root: &'a Anchor,
    held: Vec<(Vec<u8>, Anchor, Option<FileId>)>,
}

impl<'a> DirCache<'a> {
    const LIMIT: usize = 12;

    pub(crate) fn new(root: &'a Anchor) -> Self {
        Self {
            root,
            held: Vec::new(),
        }
    }

    /// Resolve `directory` while revalidating every cached ancestor edge with
    /// a no-follow `lstat` relative to its verified parent.
    pub(crate) fn get(&mut self, directory: &[u8]) -> Result<Anchor, Error> {
        let result = self.resolve(directory);
        if let Err(Error::Io(error)) = &result
            && error.raw_os_error() == Some(Errno::MFILE.raw_os_error())
        {
            // Make room under tight process limits. The retry still walks
            // from the held root with the same no-follow policy.
            self.held.clear();
            return self.root.sub(directory);
        }
        result
    }

    /// Resolve `directory` using held no-follow directory descriptors opened
    /// during this read pass without per-file re-`lstat` syscalls.
    ///
    /// Every new component is opened from its held parent via `Anchor::sub`
    /// (`O_NOFOLLOW | O_DIRECTORY`), preserving ADR-0004 descriptor-root
    /// identity: symlinks are refused on descent, and an already-opened
    /// directory retains its original inode identity even if renamed away.
    pub(crate) fn get_held(&mut self, directory: &[u8]) -> Result<HeldAnchor<'_>, Error> {
        if directory.is_empty() {
            self.held.clear();
            return Ok(HeldAnchor::Borrowed(self.root));
        }
        let mut start = 0;
        let mut used = 0;
        for (depth, name) in directory.split(|&b| b == b'/').enumerate() {
            if depth == Self::LIMIT {
                return match self.held[Self::LIMIT - 1].1.sub(&directory[start..]) {
                    Ok(anchor) => Ok(HeldAnchor::Owned(anchor)),
                    Err(Error::Io(error))
                        if error.raw_os_error() == Some(Errno::MFILE.raw_os_error()) =>
                    {
                        self.held.clear();
                        self.root.sub(directory).map(HeldAnchor::Owned)
                    }
                    Err(error) => Err(error),
                };
            }
            let hit = self
                .held
                .get(depth)
                .is_some_and(|(path, _, _)| path.as_slice() == name);
            if !hit {
                let next = {
                    let parent = self.held[..depth]
                        .last()
                        .map_or(self.root, |entry| &entry.1);
                    parent.sub(name)
                };
                match next {
                    Ok(next) => {
                        self.held.truncate(depth);
                        self.held.push((name.to_vec(), next, None));
                    }
                    Err(Error::Io(error))
                        if error.raw_os_error() == Some(Errno::MFILE.raw_os_error()) =>
                    {
                        self.held.clear();
                        return self.root.sub(directory).map(HeldAnchor::Owned);
                    }
                    Err(error) => return Err(error),
                }
            }
            used = depth + 1;
            start += name.len() + 1;
        }
        self.held.truncate(used);
        Ok(HeldAnchor::Borrowed(
            self.held.last().map_or(self.root, |entry| &entry.1),
        ))
    }

    fn resolve(&mut self, directory: &[u8]) -> Result<Anchor, Error> {
        let mut start = 0;
        let mut used = 0;
        for (depth, name) in directory.split(|&b| b == b'/').enumerate() {
            let parent = self.held[..depth]
                .last()
                .map_or(self.root, |entry| &entry.1);
            if depth == Self::LIMIT {
                return parent.sub(&directory[start..]);
            }
            let end = start + name.len();
            // An open directory may have been renamed away. Check every
            // edge relative to its verified parent, never stat a multi-part
            // name through an unchecked intermediate symlink.
            let hit = if let Some((path, anchor, id)) = self.held.get(depth) {
                if path == name {
                    let expected = match *id {
                        Some(id) => id,
                        None => anchor.id()?,
                    };
                    matches!(parent.lstat(name)?, Some(meta) if meta.kind == Kind::Dir && meta.id == expected)
                } else {
                    false
                }
            } else {
                false
            };
            if !hit {
                let next = parent.sub(name)?;
                let id = next.id()?;
                self.held.truncate(depth);
                self.held.push((name.to_vec(), next, Some(id)));
            }

            used = depth + 1;
            start = end + 1;
        }
        self.held.truncate(used);
        Ok(self.held.last().map_or(self.root, |entry| &entry.1).clone())
    }

    /// A read-only scan over a held prefix. Callers must independently
    /// check the path from the worktree root before publication.
    pub(crate) fn lstat_held(&mut self, path: &[u8]) -> Result<Option<Meta>, Error> {
        match path.iter().rposition(|&b| b == b'/') {
            Some(end) => self.get_held(&path[..end])?.lstat(&path[end + 1..]),
            None => self.root.lstat(path),
        }
    }

    /// [`Self::lstat_held`] that checks every edge of the prefix again.
    #[cfg(any(test, not(target_os = "macos")))]
    pub(crate) fn lstat(&mut self, path: &[u8]) -> Result<Option<Meta>, Error> {
        match path.iter().rposition(|&b| b == b'/') {
            Some(end) => self.get(&path[..end])?.lstat(&path[end + 1..]),
            None => self.root.lstat(path),
        }
    }
}

#[cfg(test)]
thread_local! {
    static DESCENTS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

const DIRECTORY: OFlags = OFlags::RDONLY
    .union(OFlags::DIRECTORY)
    .union(OFlags::NOFOLLOW)
    .union(OFlags::CLOEXEC);

/// Darwin's `O_NOFOLLOW_ANY` and `AT_SYMLINK_NOFOLLOW_ANY` from
/// `<sys/fcntl.h>`. Kernels without them report `EINVAL`.
#[cfg(target_os = "macos")]
const NOFOLLOW_ANY: u32 = 0x2000_0000;
#[cfg(target_os = "macos")]
const AT_NOFOLLOW_ANY: u32 = 0x0800;
/// Longer names, including NUL, must be walked by component.
#[cfg(target_os = "macos")]
const DARWIN_PATH_MAX: usize = 1024;

/// Split `rel` into components, refusing empty, `.` and `..` components and
/// NUL bytes. The empty path is not a valid entry name.
fn components(rel: &[u8]) -> Result<Vec<&[u8]>, Error> {
    if rel.is_empty() || rel.contains(&0) {
        return Err(Error::InvalidPath(rel.to_vec()));
    }
    let parts: Vec<&[u8]> = rel.split(|&byte| byte == b'/').collect();
    if parts
        .iter()
        .any(|part| part.is_empty() || *part == b"." || *part == b"..")
    {
        return Err(Error::InvalidPath(rel.to_vec()));
    }
    Ok(parts)
}

/// Diagnostic path only (error messages); never used for I/O.
fn shown(base: &Path, rel: &[u8]) -> PathBuf {
    use std::os::unix::ffi::OsStrExt;
    base.join(std::ffi::OsStr::from_bytes(rel))
}

fn io(error: Errno) -> Error {
    Error::Io(error.into())
}

#[cfg(target_os = "linux")]
fn open_beneath(
    base: BorrowedFd<'_>,
    name: &[u8],
    flags: OFlags,
    mode: Mode,
) -> rustix::io::Result<OwnedFd> {
    use rustix::fs::ResolveFlags;
    rustix::fs::openat2(
        base,
        name,
        flags,
        mode,
        ResolveFlags::NO_SYMLINKS | ResolveFlags::BENEATH,
    )
}

fn open_leaf(
    base: BorrowedFd<'_>,
    name: &[u8],
    flags: OFlags,
    mode: Mode,
) -> rustix::io::Result<OwnedFd> {
    #[cfg(target_os = "linux")]
    match open_beneath(base, name, flags, mode) {
        Err(Errno::NOSYS) => {}
        result => return result,
    }
    rustix::fs::openat(base, name, flags, mode)
}

/// The descriptor of an entry's parent directory plus its final name.
struct Parent<'a> {
    owned: Option<OwnedFd>,
    base: BorrowedFd<'a>,
    name: &'a [u8],
}

impl Parent<'_> {
    fn fd(&self) -> BorrowedFd<'_> {
        self.owned.as_ref().map_or(self.base, |fd| fd.as_fd())
    }
}

#[allow(clippy::unnecessary_cast)] // Field widths differ between Unix targets.
fn meta_of(stat: &rustix::fs::Stat) -> Meta {
    let mode = stat.st_mode as u32;
    let kind = match FileType::from_raw_mode(stat.st_mode as rustix::fs::RawMode) {
        FileType::RegularFile => Kind::File {
            executable: mode & 0o111 != 0,
        },
        FileType::Directory => Kind::Dir,
        FileType::Symlink => Kind::Symlink,
        _ => Kind::Other,
    };
    Meta {
        kind,
        len: stat.st_size as u64,
        disk_bytes: (stat.st_blocks as u64).saturating_mul(512),
        id: FileId {
            volume: stat.st_dev as u64,
            index: u128::from(stat.st_ino as u64),
        },
        mtime: (
            stat.st_mtime as i64,
            (stat.st_mtime_nsec as i64).clamp(0, 999_999_999) as u32,
        ),
        ctime: (
            stat.st_ctime as i64,
            (stat.st_ctime_nsec as i64).clamp(0, 999_999_999) as u32,
        ),
        uid: stat.st_uid,
        gid: stat.st_gid,
        links: stat.st_nlink as u64,
    }
}

/// Darwin reports the socket creator's effective UID (soo_stat). Linux
/// reports its filesystem UID (sock_alloc). An unnamed, freshly created
/// socket pair has no filesystem pathname or outside peer.
#[cfg(any(target_os = "linux", target_os = "macos"))]
pub(crate) fn current_owner() -> Result<u32, Error> {
    let (socket, _) = std::os::unix::net::UnixStream::pair()?;
    Ok(rustix::fs::fstat(&socket).map_err(io)?.st_uid)
}

impl Dir {
    /// Open the policy root. The root path itself is resolved by the kernel
    /// (following symlinks, as C Git does); nothing below it is.
    pub(crate) fn open(path: &Path) -> Result<Self, Error> {
        let fd = rustix::fs::open(
            path,
            OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC,
            Mode::empty(),
        )
        .map_err(io)?;
        Ok(Self {
            fd,
            path: path.to_owned(),
        })
    }

    pub(crate) fn display_path(&self) -> &Path {
        &self.path
    }

    /// Free bytes available to unprivileged callers on the filesystem backing
    /// this held directory descriptor (`fstatvfs`, zero path re-resolution).
    #[allow(clippy::unnecessary_cast)] // Field widths differ across Unix targets.
    pub(crate) fn available_space(&self) -> Result<Option<u64>, Error> {
        let stat = rustix::fs::fstatvfs(&self.fd).map_err(io)?;
        let unit = if stat.f_frsize > 0 {
            stat.f_frsize as u64
        } else {
            stat.f_bsize as u64
        };
        Ok(Some((stat.f_bavail as u64).saturating_mul(unit)))
    }

    /// Open the validated relative ancestry without following a symlink.
    /// Linux and Darwin can refuse symlinks in every component of a single
    /// call. Older kernels, and other systems, walk one component at a time.
    fn descend(&self, parts: &[&[u8]]) -> Result<Option<OwnedFd>, Error> {
        #[cfg(test)]
        DESCENTS.set(DESCENTS.get() + 1);
        #[cfg(target_os = "linux")]
        if !parts.is_empty() {
            let name = parts.join(&b'/');
            // openat2 accepts at most PATH_MAX bytes including NUL. Longer
            // names can still be walked under the same no-follow policy.
            if name.len() < 4096 {
                match open_beneath(self.fd.as_fd(), &name, DIRECTORY, Mode::empty()) {
                    Ok(fd) => return Ok(Some(fd)),
                    Err(Errno::NOSYS) => {}
                    // The component walk classifies a symlink in a directory
                    // position as ENOTDIR. Keep that classification for callers
                    // such as reflog preflight that distinguish it from other I/O.
                    Err(Errno::LOOP) => return Err(io(Errno::NOTDIR)),
                    Err(error) => return Err(io(error)),
                }
            }
        }
        #[cfg(target_os = "macos")]
        if parts.len() > 1 {
            let name = parts.join(&b'/');
            if name.len() < DARWIN_PATH_MAX {
                let flags = OFlags::RDONLY
                    | OFlags::DIRECTORY
                    | OFlags::CLOEXEC
                    | OFlags::from_bits_retain(NOFOLLOW_ANY);
                match rustix::fs::openat(&self.fd, name, flags, Mode::empty()) {
                    Ok(fd) => return Ok(Some(fd)),
                    Err(Errno::INVAL) => {}
                    Err(Errno::LOOP) => return Err(io(Errno::NOTDIR)),
                    Err(error) => return Err(io(error)),
                }
            }
        }
        self.descend_componentwise(parts)
    }

    fn descend_componentwise(&self, parts: &[&[u8]]) -> Result<Option<OwnedFd>, Error> {
        let mut current: Option<OwnedFd> = None;
        for part in parts {
            let base = current.as_ref().map_or(self.fd.as_fd(), |fd| fd.as_fd());
            let next = rustix::fs::openat(base, *part, DIRECTORY, Mode::empty()).map_err(io)?;
            current = Some(next);
        }
        Ok(current)
    }

    fn parent<'a>(&'a self, rel: &'a [u8]) -> Result<Parent<'a>, Error> {
        let (prefix, name) = match rel.iter().rposition(|&byte| byte == b'/') {
            Some(end) => (Some(&rel[..end]), &rel[end + 1..]),
            None => (None, rel),
        };
        if name.is_empty() || name == b"." || name == b".." || name.contains(&0) {
            return Err(Error::InvalidPath(rel.to_vec()));
        }
        let owned = if let Some(prefix) = prefix {
            let leading = components(prefix).map_err(|_| Error::InvalidPath(rel.to_vec()))?;
            self.descend(&leading)?
        } else {
            None
        };
        Ok(Parent {
            owned,
            base: self.fd.as_fd(),
            name,
        })
    }

    pub(crate) fn sub(&self, rel: &[u8]) -> Result<Self, Error> {
        let parts = components(rel)?;
        let fd = self
            .descend(&parts)?
            .ok_or_else(|| Error::InvalidPath(rel.to_vec()))?;
        Ok(Self {
            fd,
            path: shown(&self.path, rel),
        })
    }

    #[cfg(target_os = "macos")]
    pub(super) fn fd(&self) -> std::os::fd::BorrowedFd<'_> {
        self.fd.as_fd()
    }

    #[allow(clippy::unnecessary_cast)] // st_mode is u16 on Darwin and u32 on Linux.
    pub(super) fn adjust_directory_mode(
        &self,
        adjust: impl FnOnce(u32) -> u32,
    ) -> Result<(), Error> {
        let old = rustix::fs::fstat(&self.fd).map_err(io)?.st_mode;
        let mode = adjust(old as u32);
        rustix::fs::fchmod(&self.fd, Mode::from_raw_mode(mode as rustix::fs::RawMode)).map_err(io)
    }

    pub(crate) fn meta(&self) -> Result<Meta, Error> {
        Ok(meta_of(&rustix::fs::fstat(&self.fd).map_err(io)?))
    }

    pub(crate) fn lstat(&self, rel: &[u8]) -> Result<Option<Meta>, Error> {
        // One call instead of opening the parent. A symlink is still reported
        // as itself in the last position and refused in any other.
        #[cfg(target_os = "macos")]
        if rel.contains(&b'/') && rel.len() < DARWIN_PATH_MAX {
            components(rel)?;
            let flags = AtFlags::from_bits_retain(AT_NOFOLLOW_ANY);
            match rustix::fs::statat(&self.fd, rel, flags) {
                Ok(stat) => return Ok(Some(meta_of(&stat))),
                Err(Errno::NOENT) => return Ok(None),
                Err(Errno::INVAL) => {}
                Err(Errno::LOOP) => return Err(io(Errno::NOTDIR)),
                Err(error) => return Err(io(error)),
            }
        }
        let parent = match self.parent(rel) {
            Ok(parent) => parent,
            Err(Error::Io(error)) if error.kind() == std::io::ErrorKind::NotFound => {
                return Ok(None);
            }
            Err(error) => return Err(error),
        };
        match rustix::fs::statat(parent.fd(), parent.name, AtFlags::SYMLINK_NOFOLLOW) {
            Ok(stat) => Ok(Some(meta_of(&stat))),
            Err(Errno::NOENT) => Ok(None),
            Err(error) => Err(io(error)),
        }
    }

    pub(crate) fn open_observation(&self, rel: &[u8]) -> Result<(File, Meta), Error> {
        let parent = self.parent(rel)?;
        let fd = open_leaf(
            parent.fd(),
            parent.name,
            OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC,
            Mode::empty(),
        )
        .map_err(io)?;
        let meta = meta_of(&rustix::fs::fstat(&fd).map_err(io)?);
        Ok((File::from(fd), meta))
    }

    pub(crate) fn open_read(&self, rel: &[u8]) -> Result<(File, Meta), Error> {
        let (file, meta) = self.open_observation(rel)?;
        if !matches!(meta.kind, Kind::File { .. }) {
            return Err(Error::UnsupportedCapability("not a regular file"));
        }
        Ok((file, meta))
    }

    pub(crate) fn open_regular(&self, rel: &[u8]) -> Result<OpenRegular, Error> {
        let parent = match self.parent(rel) {
            Ok(parent) => parent,
            Err(Error::Io(error)) if error.kind() == std::io::ErrorKind::NotFound => {
                return Ok(OpenRegular::Missing);
            }
            Err(error) => return Err(error),
        };
        match open_leaf(
            parent.fd(),
            parent.name,
            OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC,
            Mode::empty(),
        ) {
            Ok(fd) => {
                let meta = meta_of(&rustix::fs::fstat(&fd).map_err(io)?);
                if matches!(meta.kind, Kind::File { .. }) {
                    Ok(OpenRegular::File(File::from(fd), meta))
                } else {
                    Ok(OpenRegular::Other(meta))
                }
            }
            Err(Errno::NOENT) => Ok(OpenRegular::Missing),
            Err(error) => {
                super::record_lstat();
                match rustix::fs::statat(parent.fd(), parent.name, AtFlags::SYMLINK_NOFOLLOW) {
                    Ok(stat) => {
                        let meta = meta_of(&stat);
                        if matches!(meta.kind, Kind::File { .. }) {
                            Err(io(error))
                        } else {
                            Ok(OpenRegular::Other(meta))
                        }
                    }
                    Err(Errno::NOENT) => Ok(OpenRegular::Missing),
                    Err(_) => Err(io(error)),
                }
            }
        }
    }

    pub(crate) fn read_link(&self, rel: &[u8]) -> Result<Vec<u8>, Error> {
        let parent = self.parent(rel)?;
        let target = rustix::fs::readlinkat(parent.fd(), parent.name, Vec::new()).map_err(io)?;
        Ok(target.into_bytes())
    }

    pub(crate) fn read_dir(&self, rel: &[u8]) -> Result<Vec<(Vec<u8>, Kind)>, Error> {
        let held;
        let fd = if rel.is_empty() {
            self.fd.as_fd()
        } else {
            held = self.sub(rel)?;
            held.fd.as_fd()
        };
        let mut entries = Vec::new();
        for entry in rustix::fs::Dir::read_from(fd).map_err(io)? {
            let entry = entry.map_err(io)?;
            let name = entry.file_name().to_bytes();
            if name == b"." || name == b".." {
                continue;
            }
            // Always stat (no-follow): d_type may be unknown and lacks the
            // executable bit.
            let kind = match rustix::fs::statat(fd, name, AtFlags::SYMLINK_NOFOLLOW) {
                Ok(stat) => meta_of(&stat).kind,
                // Removed since the directory was read.
                Err(Errno::NOENT) => continue,
                Err(error) => return Err(io(error)),
            };
            entries.push((name.to_vec(), kind));
        }
        Ok(entries)
    }

    pub(crate) fn read_dir_types(&self, rel: &[u8]) -> Result<Vec<(Vec<u8>, Kind)>, Error> {
        let held;
        let fd = if rel.is_empty() {
            self.fd.as_fd()
        } else {
            held = self.sub(rel)?;
            held.fd.as_fd()
        };
        let mut entries = Vec::new();
        for entry in rustix::fs::Dir::read_from(fd).map_err(io)? {
            let entry = entry.map_err(io)?;
            let name = entry.file_name().to_bytes();
            if name == b"." || name == b".." {
                continue;
            }
            let kind = match entry.file_type() {
                FileType::RegularFile => Kind::File { executable: false },
                FileType::Directory => Kind::Dir,
                FileType::Symlink => Kind::Symlink,
                FileType::Unknown => {
                    match rustix::fs::statat(fd, name, AtFlags::SYMLINK_NOFOLLOW) {
                        Ok(stat) => meta_of(&stat).kind,
                        Err(Errno::NOENT) => continue,
                        Err(error) => return Err(io(error)),
                    }
                }
                _ => Kind::Other,
            };
            entries.push((name.to_vec(), kind));
        }
        Ok(entries)
    }

    pub(crate) fn create_new(&self, rel: &[u8], mode: u32) -> Result<File, Error> {
        let parent = self.parent(rel)?;
        match open_leaf(
            parent.fd(),
            parent.name,
            OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::NOFOLLOW | OFlags::CLOEXEC,
            Mode::from_raw_mode(mode as rustix::fs::RawMode),
        ) {
            Ok(fd) => Ok(File::from(fd)),
            Err(Errno::EXIST) => Err(Error::AlreadyExists(shown(&self.path, rel))),
            Err(error) => Err(io(error)),
        }
    }

    /// Open a regular file for appending, creating it with `mode` if absent;
    /// returns whether it was created. Never follows the final component,
    /// never blocks, and refuses anything that is not a regular file.
    pub(crate) fn open_append(&self, rel: &[u8], mode: u32) -> Result<(File, bool), Error> {
        let parent = self.parent(rel)?;
        let flags =
            OFlags::WRONLY | OFlags::APPEND | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC;
        let mut created = false;
        let fd = match open_leaf(parent.fd(), parent.name, flags, Mode::empty()) {
            Ok(fd) => fd,
            Err(Errno::NOENT) => {
                match open_leaf(
                    parent.fd(),
                    parent.name,
                    flags | OFlags::CREATE | OFlags::EXCL,
                    Mode::from_raw_mode(mode as rustix::fs::RawMode),
                ) {
                    Ok(fd) => {
                        created = true;
                        fd
                    }
                    // Created concurrently: append to it like any other.
                    Err(Errno::EXIST) => {
                        open_leaf(parent.fd(), parent.name, flags, Mode::empty()).map_err(io)?
                    }
                    Err(error) => return Err(io(error)),
                }
            }
            Err(error) => return Err(io(error)),
        };
        let meta = meta_of(&rustix::fs::fstat(&fd).map_err(io)?);
        if !matches!(meta.kind, Kind::File { .. }) {
            return Err(Error::UnsupportedCapability("not a regular file"));
        }
        Ok((File::from(fd), created))
    }

    pub(crate) fn mkdir(&self, rel: &[u8]) -> Result<bool, Error> {
        let parent = self.parent(rel)?;
        match rustix::fs::mkdirat(parent.fd(), parent.name, Mode::from_raw_mode(0o777)) {
            Ok(()) => Ok(true),
            Err(Errno::EXIST) => {
                match rustix::fs::statat(parent.fd(), parent.name, AtFlags::SYMLINK_NOFOLLOW) {
                    Ok(stat) if meta_of(&stat).kind == Kind::Dir => Ok(false),
                    Ok(_) => Err(Error::AlreadyExists(shown(&self.path, rel))),
                    Err(error) => Err(io(error)),
                }
            }
            Err(error) => Err(io(error)),
        }
    }

    pub(crate) fn rmdir(&self, rel: &[u8]) -> Result<(), Error> {
        let parent = self.parent(rel)?;
        rustix::fs::unlinkat(parent.fd(), parent.name, AtFlags::REMOVEDIR).map_err(io)
    }

    pub(crate) fn symlink(&self, target: &[u8], rel: &[u8]) -> Result<(), Error> {
        let parent = self.parent(rel)?;
        match rustix::fs::symlinkat(target, parent.fd(), parent.name) {
            Ok(()) => Ok(()),
            Err(Errno::EXIST) => Err(Error::AlreadyExists(shown(&self.path, rel))),
            Err(error) => Err(io(error)),
        }
    }

    pub(crate) fn rename_noreplace(&self, from: &[u8], to: &[u8]) -> Result<(), Error> {
        self.rename_to(from, self, to)
    }

    pub(crate) fn rename_to(&self, from: &[u8], target: &Self, to: &[u8]) -> Result<(), Error> {
        let source = self.parent(from)?;
        let destination = target.parent(to)?;
        #[cfg(any(target_os = "linux", target_os = "android", target_vendor = "apple"))]
        {
            use rustix::fs::{RenameFlags, renameat_with};
            match renameat_with(
                source.fd(),
                source.name,
                destination.fd(),
                destination.name,
                RenameFlags::NOREPLACE,
            ) {
                Ok(()) => Ok(()),
                Err(Errno::EXIST) => Err(Error::AlreadyExists(shown(&target.path, to))),
                // NOTSUP and OPNOTSUPP are the same value on some targets.
                Err(error)
                    if [Errno::INVAL, Errno::NOSYS, Errno::NOTSUP, Errno::OPNOTSUPP]
                        .contains(&error) =>
                {
                    Err(Error::UnsupportedCapability(
                        "atomic no-replace rename on this filesystem",
                    ))
                }
                Err(error) => Err(io(error)),
            }
        }
        #[cfg(not(any(target_os = "linux", target_os = "android", target_vendor = "apple")))]
        {
            let _ = (source, destination);
            Err(Error::UnsupportedCapability(
                "atomic no-replace rename on this platform",
            ))
        }
    }

    pub(crate) fn rename_replace(&self, from: &[u8], to: &[u8]) -> Result<(), Error> {
        let source = self.parent(from)?;
        let destination = self.parent(to)?;
        rustix::fs::renameat(source.fd(), source.name, destination.fd(), destination.name)
            .map_err(io)
    }

    pub(crate) fn hard_link(&self, from: &[u8], to: &[u8]) -> Result<(), Error> {
        self.hard_link_to(from, self, to)
    }

    pub(crate) fn hard_link_to(&self, from: &[u8], target: &Self, to: &[u8]) -> Result<(), Error> {
        let source = self.parent(from)?;
        let destination = target.parent(to)?;
        // Without AT_SYMLINK_FOLLOW a symlink at `from` is linked, not followed.
        match rustix::fs::linkat(
            source.fd(),
            source.name,
            destination.fd(),
            destination.name,
            AtFlags::empty(),
        ) {
            Ok(()) => Ok(()),
            Err(Errno::EXIST) => Err(Error::AlreadyExists(shown(&target.path, to))),
            Err(error) => Err(io(error)),
        }
    }

    pub(crate) fn unlink(&self, rel: &[u8]) -> Result<(), Error> {
        let parent = self.parent(rel)?;
        rustix::fs::unlinkat(parent.fd(), parent.name, AtFlags::empty()).map_err(io)
    }

    /// Try the clonefile family on this source and destination volume. A
    /// successful clone creates a new name atomically. The caller owns its
    /// sync and publication and can copy bytes when cloning is unavailable.
    #[cfg(target_os = "macos")]
    pub(crate) fn try_clone_new_file(&self, source: &File, to: &[u8]) -> Result<bool, Error> {
        let dest = self.parent(to)?;
        match rustix::fs::fclonefileat(
            source,
            dest.fd(),
            dest.name,
            // The clone takes the caller's ownership; checkout then resets
            // the permission bits, timestamps and extended attributes.
            rustix::fs::CloneFlags::NOFOLLOW | rustix::fs::CloneFlags::NOOWNERCOPY,
        ) {
            Ok(()) => Ok(true),
            Err(Errno::EXIST) => Err(Error::AlreadyExists(shown(&self.path, to))),
            Err(error) if clone_unavailable(error) => Ok(false),
            Err(error) => Err(io(error)),
        }
    }

    /// Atomically exchange two existing names in this directory
    /// (`RENAME_EXCHANGE` on Linux, `RENAME_SWAP` on macOS). Neither entry is
    /// ever unlinked, so a concurrent replacement is never lost. `Ok(false)`
    /// reports a filesystem without atomic exchange.
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    pub(crate) fn exchange(&self, a: &[u8], b: &[u8]) -> Result<bool, Error> {
        use rustix::fs::{RenameFlags, renameat_with};
        let first = self.parent(a)?;
        let second = self.parent(b)?;
        match renameat_with(
            first.fd(),
            first.name,
            second.fd(),
            second.name,
            RenameFlags::EXCHANGE,
        ) {
            Ok(()) => Ok(true),
            Err(error)
                if [Errno::INVAL, Errno::NOSYS, Errno::NOTSUP, Errno::OPNOTSUPP]
                    .contains(&error) =>
            {
                Ok(false)
            }
            Err(error) => Err(io(error)),
        }
    }

    pub(crate) fn sync(&self, method: super::FsyncMethod) -> Result<bool, Error> {
        #[cfg(target_os = "macos")]
        if method == super::FsyncMethod::Full {
            let owned = self.fd.as_fd().try_clone_to_owned()?;
            File::from(owned).sync_all()?;
            return Ok(true);
        }
        let _ = method;
        rustix::fs::fsync(&self.fd).map_err(io)?;
        Ok(true)
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    pub(crate) fn git_entry_owned_by(&self, uid: u32) -> Result<bool, Error> {
        Ok(
            rustix::fs::statat(&self.fd, ".git", AtFlags::SYMLINK_NOFOLLOW)
                .map_err(io)?
                .st_uid
                == uid,
        )
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    pub(super) fn owned_by(&self, uid: u32) -> Result<bool, Error> {
        Ok(rustix::fs::fstat(&self.fd).map_err(io)?.st_uid == uid)
    }

    /// Identity of the directory this descriptor holds, read with `fstat` so
    /// it does not depend on any path still naming it.
    pub(crate) fn id(&self) -> Result<FileId, Error> {
        Ok(meta_of(&rustix::fs::fstat(&self.fd).map_err(io)?).id)
    }
}

pub(crate) fn file_id(file: &File) -> Result<FileId, Error> {
    Ok(meta_of(&rustix::fs::fstat(file).map_err(io)?).id)
}

/// Copy-on-write relevant metadata of an open regular file (decision 0011).
#[cfg(any(target_os = "linux", target_os = "macos"))]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct CowDetails {
    pub(crate) uid: u32,
    pub(crate) links: u64,
    /// `st_mode & 0o7777`.
    pub(crate) permissions: u32,
    /// BSD file flags (`st_flags`); always zero on Linux.
    pub(crate) flags: u32,
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
#[allow(clippy::unnecessary_cast)] // Field widths differ between Unix targets.
pub(crate) fn cow_details(file: &File) -> Result<CowDetails, Error> {
    let stat = rustix::fs::fstat(file).map_err(io)?;
    #[cfg(target_os = "macos")]
    let flags = stat.st_flags;
    #[cfg(not(target_os = "macos"))]
    let flags = 0;
    Ok(CowDetails {
        uid: stat.st_uid,
        links: stat.st_nlink as u64,
        permissions: (stat.st_mode as u32) & 0o7777,
        flags,
    })
}

/// Attributes the system assigns to every new file by policy, so an ordinary
/// write gets them too: Linux security labels (never copied by `FICLONE`)
/// and the macOS kernel-managed `com.apple.provenance` tag.
#[cfg(any(target_os = "linux", target_os = "macos"))]
fn system_attribute(name: &[u8]) -> bool {
    if cfg!(target_os = "linux") {
        name.starts_with(b"security.")
    } else {
        name == b"com.apple.provenance"
    }
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
pub(crate) fn has_user_attributes(file: &File) -> Result<bool, Error> {
    Ok(attribute_names(file)?
        .iter()
        .any(|name| !system_attribute(name)))
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn attribute_names(file: &File) -> Result<Vec<Vec<u8>>, Error> {
    // Most lists fit in one read, including the Darwin provenance tag.
    let mut small = [0; 256];
    let mut large = Vec::new();
    for _ in 0..4 {
        let buffer = if large.is_empty() {
            &mut small[..]
        } else {
            &mut large[..]
        };
        match rustix::fs::flistxattr(file, &mut *buffer) {
            Ok(len) => {
                return Ok(buffer[..len]
                    .split(|&byte| byte == 0)
                    .filter(|name| !name.is_empty())
                    .map(<[u8]>::to_vec)
                    .collect());
            }
            Err(Errno::RANGE) => {
                let size = rustix::fs::flistxattr_query(file).map_err(io)?;
                if size > 1024 * 1024 {
                    return Err(Error::UnsupportedCapability("extended attribute list size"));
                }
                large.resize(size, 0);
            }
            Err(error) if [Errno::NOTSUP, Errno::OPNOTSUPP].contains(&error) => {
                return Ok(Vec::new());
            }
            Err(error) => return Err(io(error)),
        }
    }
    Err(Error::UnsupportedCapability(
        "changing extended attribute list",
    ))
}

/// Remove every extended attribute a macOS clone copied from its donor, so
/// the private clone carries no metadata an ordinary checkout would not.
#[cfg(target_os = "macos")]
pub(crate) fn purge_extended_attributes(file: &File) -> Result<(), Error> {
    let mut removed = false;
    for name in attribute_names(file)? {
        if system_attribute(&name) {
            continue;
        }
        removed = true;
        match rustix::fs::fremovexattr(file, name.as_slice()) {
            Ok(()) | Err(Errno::NOATTR) => {}
            Err(error) => return Err(io(error)),
        }
    }
    if !removed || !has_user_attributes(file)? {
        Ok(())
    } else {
        Err(Error::UnsupportedCapability(
            "extended attributes on a clone",
        ))
    }
}

#[cfg(any(
    target_os = "macos",
    all(
        target_os = "linux",
        not(any(target_arch = "sparc", target_arch = "sparc64"))
    )
))]
fn clone_unavailable(error: Errno) -> bool {
    [
        Errno::XDEV,
        Errno::NOTSUP,
        Errno::OPNOTSUPP,
        Errno::NOSYS,
        Errno::NOTTY,
    ]
    .contains(&error)
}

/// Try cloning from an open regular source into the caller's new private,
/// writable file. The destination must be empty and unpublished. A result
/// of false means those files cannot be cloned and the caller can copy.
#[cfg(all(
    target_os = "linux",
    not(any(target_arch = "sparc", target_arch = "sparc64"))
))]
pub(crate) fn try_clone_file_data(source: &File, destination: &File) -> Result<bool, Error> {
    match rustix::fs::ioctl_ficlone(destination, source) {
        Ok(()) => Ok(true),
        Err(error) if clone_unavailable(error) => Ok(false),
        Err(error) => Err(io(error)),
    }
}

#[cfg(target_os = "macos")]
pub(crate) fn set_checkout_metadata(file: &File, bits: u32) -> Result<(), Error> {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_err(|_| Error::UnsupportedCapability("pre-epoch checkout time"))?;
    Ok(rgit_fs_macos::set_checkout_metadata(
        file.as_fd(),
        bits,
        now,
    )?)
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
pub(crate) fn shares_blocks(a: &File, b: &File, len: u64) -> Result<Option<bool>, Error> {
    Ok(rgit_fs_macos::shares_blocks(a.as_fd(), b.as_fd(), len)?)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scratch(name: &str) -> Result<PathBuf, Error> {
        let dir = std::env::temp_dir().join(format!("rgit-fsx-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir)?;
        Ok(dir)
    }

    #[test]
    fn cached_descents_scale_with_directories() -> Result<(), Error> {
        let tmp = tempfile::tempdir()?;
        let root = Anchor::open(tmp.path(), super::super::Root::Worktree)?;
        for branch in ["one", "two"] {
            let dir = tmp.path().join("a/b").join(branch);
            std::fs::create_dir_all(&dir)?;
            std::fs::write(dir.join("file"), b"data")?;
        }
        for siblings in [10, 20, 40, 100] {
            let mut cache = DirCache::new(&root);
            DESCENTS.set(0);
            for branch in [b"a/b/one", b"a/b/two"] {
                for _ in 0..siblings {
                    let parent = cache.get(branch)?;
                    let stat = parent.lstat(b"file")?;
                    assert_eq!(stat, Some(parent.open_read(b"file")?.1));
                }
            }
            assert_eq!(DESCENTS.get(), 4);
            DESCENTS.set(0);
            for _ in 0..siblings {
                root.lstat(b"a/b/one/file")?;
                root.open_read(b"a/b/one/file")?;
            }
            // Darwin looks up a nested name without opening its parent.
            let opens = if cfg!(target_os = "macos") { 1 } else { 2 };
            assert_eq!(DESCENTS.get(), opens * siblings);
        }
        Ok(())
    }

    #[test]
    fn cache_bounds_deep_paths_and_rejects_invalid_components() -> Result<(), Error> {
        let tmp = tempfile::tempdir()?;
        let root = Anchor::open(tmp.path(), super::super::Root::Worktree)?;
        let mut cache = DirCache::new(&root);
        let path = "d/".repeat(DirCache::LIMIT + 4);
        std::fs::create_dir_all(tmp.path().join(&path))?;
        let deep = path.trim_end_matches('/').as_bytes();
        assert_eq!(cache.get(deep)?.id()?, root.sub(deep)?.id()?);
        assert_eq!(cache.held.len(), DirCache::LIMIT);
        for invalid in ["d/..", "d/.", "d//d", "/d", "d/", "d/\0"] {
            assert!(matches!(
                cache.get(invalid.as_bytes()),
                Err(Error::InvalidPath(_))
            ));
        }
        Ok(())
    }

    #[test]
    fn cached_ancestors_reject_symlink_swaps_and_reopen_replacements() -> Result<(), Error> {
        use std::os::unix::fs::symlink;

        let tmp = tempfile::tempdir()?;
        let outside = tempfile::tempdir()?;
        std::fs::create_dir_all(tmp.path().join("a/b"))?;
        std::fs::create_dir(outside.path().join("b"))?;
        std::fs::write(outside.path().join("b/file"), b"outside")?;
        let root = Anchor::open(tmp.path(), super::super::Root::Worktree)?;
        let mut cache = DirCache::new(&root);
        let held = cache.get(b"a/b")?;
        let a = tmp.path().join("a");
        std::fs::rename(&a, tmp.path().join("moved"))?;
        symlink(outside.path(), &a)?;
        assert!(cache.lstat(b"a/b/file").is_err());
        assert!(cache.get(b"a/b").is_err());
        assert!(held.lstat(b"file")?.is_none());
        std::fs::remove_file(&a)?;
        std::fs::create_dir_all(a.join("b"))?;
        assert_ne!(cache.get(b"a/b")?.id()?, held.id()?);
        symlink(outside.path().join("b/file"), a.join("b/file"))?;
        assert_eq!(
            cache.lstat(b"a/b/file")?.map(|m| m.kind),
            Some(Kind::Symlink)
        );
        assert!(cache.get(b"a/b")?.open_read(b"file").is_err());
        Ok(())
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn component_walk_preserves_no_follow_when_openat2_is_unavailable() -> Result<(), Error> {
        let root = tempfile::tempdir()?;
        std::fs::create_dir(root.path().join("original"))?;
        std::os::unix::fs::symlink("original", root.path().join("link"))?;
        let dir = Dir::open(root.path())?;
        assert!(dir.descend_componentwise(&[b"original"])?.is_some());
        assert!(dir.descend_componentwise(&[b"link"]).is_err());
        assert!(dir.sub(b"link").is_err());
        Ok(())
    }

    #[cfg(any(
        target_os = "macos",
        all(
            target_os = "linux",
            not(any(target_arch = "sparc", target_arch = "sparc64"))
        )
    ))]
    #[test]
    fn clone_capability_preserves_source_when_destination_changes() -> Result<(), Error> {
        use std::io::Write;
        let root = tempfile::tempdir()?;
        let anchor = super::super::Anchor::open(root.path(), super::super::Root::Worktree)?;
        std::fs::write(root.path().join("source"), b"original bytes")?;
        let (source, _) = anchor.open_read(b"source")?;
        #[cfg(target_os = "macos")]
        let cloned = anchor.try_clone_new_file(&source, b"destination")?;
        #[cfg(target_os = "linux")]
        let cloned = {
            let dest = anchor.create_new(b"destination", 0o600)?;
            super::super::try_clone_file_data(&source, &dest)?
        };
        if !cloned {
            eprintln!("SKIP: this test volume does not support CoW file cloning");
            return Ok(());
        }
        assert_eq!(
            std::fs::read(root.path().join("destination"))?,
            b"original bytes"
        );
        let mut dest = std::fs::OpenOptions::new()
            .write(true)
            .open(root.path().join("destination"))?;
        dest.write_all(b"modified")?;
        assert_eq!(
            std::fs::read(root.path().join("source"))?,
            b"original bytes"
        );
        #[cfg(target_os = "macos")]
        assert!(matches!(
            anchor.try_clone_new_file(&source, b"destination"),
            Err(Error::AlreadyExists(_))
        ));
        Ok(())
    }

    #[test]
    fn components_refuse_traversal_and_empty_parts() {
        for bad in [
            &b""[..],
            b".",
            b"..",
            b"a/../b",
            b"a//b",
            b"/a",
            b"a/",
            b"a\0b",
        ] {
            assert!(
                matches!(components(bad), Err(Error::InvalidPath(_))),
                "{bad:?}"
            );
        }
        assert!(components(b"a/b").is_ok());
    }

    #[test]
    fn symlinked_ancestors_are_never_followed() -> Result<(), Error> {
        let root = scratch("ancestors")?;
        let outside = scratch("ancestors-outside")?;
        std::fs::create_dir(root.join("real"))?;
        std::fs::write(outside.join("file"), b"outside")?;
        std::os::unix::fs::symlink(&outside, root.join("link"))?;
        let dir = Dir::open(&root)?;
        assert!(dir.sub(b"link").is_err());
        assert!(dir.lstat(b"link/file").is_err());
        assert!(dir.open_read(b"link/file").is_err());
        assert!(dir.create_new(b"link/new", 0o644).is_err());
        assert!(dir.mkdir(b"link/new").is_err());
        // A symlink to a directory is not "a directory already exists".
        assert!(matches!(dir.mkdir(b"link"), Err(Error::AlreadyExists(_))));
        assert!(dir.open_append(b"link/file", 0o644).is_err());
        assert!(matches!(
            dir.lstat(b"link")?.map(|meta| meta.kind),
            Some(Kind::Symlink)
        ));
        assert_eq!(std::fs::read(outside.join("file"))?, b"outside");
        assert!(!outside.join("new").exists());
        std::fs::remove_dir_all(&root)?;
        std::fs::remove_dir_all(&outside)?;
        Ok(())
    }

    #[test]
    fn a_held_directory_keeps_its_identity_after_a_swap() -> Result<(), Error> {
        let root = scratch("held")?;
        let outside = scratch("held-outside")?;
        std::fs::create_dir(root.join("sub"))?;
        let dir = Dir::open(&root)?;
        let sub = dir.sub(b"sub")?;
        std::fs::rename(root.join("sub"), root.join("moved"))?;
        std::os::unix::fs::symlink(&outside, root.join("sub"))?;
        drop(sub.create_new(b"file", 0o644)?);
        assert!(root.join("moved/file").exists());
        assert!(std::fs::read_dir(&outside)?.next().is_none());
        std::fs::remove_dir_all(&root)?;
        std::fs::remove_dir_all(&outside)?;
        Ok(())
    }

    #[test]
    fn a_held_directory_id_follows_the_descriptor_not_the_name() -> Result<(), Error> {
        let root = scratch("held-id")?;
        std::fs::create_dir(root.join("sub"))?;
        let dir = Dir::open(&root)?;
        let sub = dir.sub(b"sub")?;
        let before = sub.id()?;
        assert_eq!(dir.lstat(b"sub")?.map(|meta| meta.id), Some(before));
        std::fs::rename(root.join("sub"), root.join("moved"))?;
        std::fs::create_dir(root.join("sub"))?;
        assert_eq!(sub.id()?, before);
        assert_eq!(dir.lstat(b"moved")?.map(|meta| meta.id), Some(before));
        let replacement = dir.sub(b"sub")?.id()?;
        assert_ne!(replacement, before);
        assert_eq!(dir.lstat(b"sub")?.map(|meta| meta.id), Some(replacement));
        std::fs::remove_dir_all(&root)?;
        Ok(())
    }

    #[test]
    fn leaves_are_not_followed_and_fifos_do_not_block() -> Result<(), Error> {
        let root = scratch("leaves")?;
        std::fs::write(root.join("file"), b"data")?;
        std::os::unix::fs::symlink(root.join("file"), root.join("link"))?;
        assert!(
            std::process::Command::new("mkfifo")
                .arg(root.join("fifo"))
                .status()?
                .success()
        );
        let dir = Dir::open(&root)?;
        let (_, meta) = dir.open_read(b"file")?;
        assert_eq!(meta.len, 4);
        assert!(dir.open_read(b"link").is_err());
        let (_, fifo) = dir.open_observation(b"fifo")?;
        assert_eq!(fifo.kind, Kind::Other);
        assert_eq!(dir.lstat(b"fifo")?.map(|meta| meta.id), Some(fifo.id));
        assert!(matches!(
            dir.open_read(b"fifo"),
            Err(Error::UnsupportedCapability(_))
        ));
        assert!(dir.open_append(b"fifo", 0o644).is_err());
        assert!(dir.open_append(b"link", 0o644).is_err());
        assert_eq!(
            dir.read_link(b"link")?,
            root.join("file").as_os_str().as_encoded_bytes()
        );
        let (_, created) = dir.open_append(b"log", 0o644)?;
        assert!(created);
        let (_, created) = dir.open_append(b"log", 0o644)?;
        assert!(!created);
        assert!(matches!(
            dir.create_new(b"link", 0o644),
            Err(Error::AlreadyExists(_))
        ));
        let mut names: Vec<_> = dir
            .read_dir(b"")?
            .into_iter()
            .map(|(name, _)| name)
            .collect();
        names.sort();
        assert_eq!(names, [&b"fifo"[..], b"file", b"link", b"log"]);
        std::fs::remove_dir_all(&root)?;
        Ok(())
    }

    #[cfg(any(target_os = "linux", target_os = "android", target_vendor = "apple"))]
    #[test]
    fn publication_never_replaces() -> Result<(), Error> {
        let root = scratch("publish")?;
        std::fs::write(root.join("a"), b"a")?;
        std::fs::write(root.join("b"), b"b")?;
        std::fs::create_dir(root.join("empty"))?;
        std::fs::create_dir(root.join("full"))?;
        std::fs::write(root.join("full/x"), b"x")?;
        let dir = Dir::open(&root)?;
        assert!(matches!(
            dir.rename_noreplace(b"a", b"b"),
            Err(Error::AlreadyExists(_))
        ));
        assert!(matches!(
            dir.rename_noreplace(b"full", b"empty"),
            Err(Error::AlreadyExists(_))
        ));
        assert!(matches!(
            dir.hard_link(b"a", b"b"),
            Err(Error::AlreadyExists(_))
        ));
        assert_eq!(std::fs::read(root.join("b"))?, b"b");
        dir.hard_link(b"a", b"c")?;
        dir.rename_noreplace(b"c", b"d")?;
        dir.unlink(b"d")?;
        assert!(!dir.mkdir(b"empty")?);
        assert!(dir.mkdir(b"made")?);
        dir.rmdir(b"made")?;
        dir.symlink(b"target", b"sym")?;
        assert_eq!(dir.read_link(b"sym")?, b"target");
        dir.sync(crate::FsyncMethod::Fsync)?;
        std::fs::remove_dir_all(&root)?;
        Ok(())
    }
}
