//! Git index stat comparisons and anchored parent directory reuse.

use std::time::SystemTime;

use crate::fsx::{Anchor, Kind, Meta};
use crate::inspection::Stat;
use crate::store::index::EntryRef;
use crate::{Error, Repository};

/// Repository settings that decide whether recorded stat data still matches.
pub(crate) struct StatPolicy {
    /// Whole seconds of the index file's modification time.
    index_seconds: i64,
    trust_ctime: bool,
    minimal: bool,
    filemode: bool,
    symlinks: bool,
}

impl StatPolicy {
    pub(crate) fn read(repo: &Repository, index_modified: SystemTime) -> Result<Self, Error> {
        Self::read_with_modes(
            repo,
            index_modified,
            repo.config_bool("core.filemode")?.unwrap_or(!cfg!(windows)),
            repo.config_bool("core.symlinks")?.unwrap_or(true),
        )
    }

    pub(crate) fn read_with_modes(
        repo: &Repository,
        index_modified: SystemTime,
        filemode: bool,
        symlinks: bool,
    ) -> Result<Self, Error> {
        let index_seconds = match index_modified.duration_since(SystemTime::UNIX_EPOCH) {
            Ok(age) => i64::try_from(age.as_secs()).unwrap_or(i64::MAX),
            // An index dated before the epoch makes every entry racy.
            Err(_) => i64::MIN,
        };
        let minimal = repo
            .config_cow("core.checkstat")
            .is_some_and(|value| value.eq_ignore_ascii_case(b"minimal"));
        Ok(Self {
            index_seconds,
            trust_ctime: repo.config_bool("core.trustctime")?.unwrap_or(true),
            minimal,
            filemode,
            symlinks,
        })
    }

    /// Avoid even the stat syscall when the row will require a content read.
    pub(crate) fn candidate(&self, entry: &EntryRef<'_>) -> bool {
        entry.stage == 0
            && !entry.intent_to_add
            && entry.stat != Stat::default()
            && i64::from(entry.stat.mtime.secs) < self.index_seconds
    }

    /// Whether `meta` proves `entry` unchanged. Racily clean entries, whose
    /// modification time is not older than the index's, are never trusted:
    /// a same-second write after the index was refreshed leaves them equal.
    pub(crate) fn unchanged(&self, entry: &EntryRef<'_>, meta: &Meta) -> bool {
        self.unchanged_fields(entry, meta.kind, meta.len, meta.id, meta.mtime, meta.ctime)
    }

    pub(super) fn unchanged_fields(
        &self,
        entry: &EntryRef<'_>,
        kind: Kind,
        len: u64,
        id: crate::fsx::FileId,
        mtime: (i64, u32),
        ctime: (i64, u32),
    ) -> bool {
        let stat = &entry.stat;
        if !self.candidate(entry) {
            return false;
        }
        let kind_matches = match (entry.mode, kind) {
            (0o100644 | 0o100755, Kind::File { executable }) => {
                !self.filemode || executable == (entry.mode == 0o100755)
            }
            (0o120000, Kind::Symlink) => self.symlinks,
            (0o120000, Kind::File { .. }) => !self.symlinks,
            _ => false,
        };
        // The index stores the low 32 bits, as C Git does.
        let truncated = |seconds: i64| seconds as u32;
        if !kind_matches || stat.size != len as u32 || stat.mtime.secs != truncated(mtime.0) {
            return false;
        }
        if self.minimal {
            return true;
        }
        if stat.mtime.nsecs != mtime.1 {
            return false;
        }
        if self.trust_ctime
            && (stat.ctime.secs != truncated(ctime.0) || stat.ctime.nsecs != ctime.1)
        {
            return false;
        }
        // Git compares the inode on Unix. Device numbers can change on
        // remount. APFS baseline identity still includes the device.
        cfg!(not(unix)) || stat.ino == id.index as u32
    }

    /// Raw 40-byte big-endian v2 index stat+mode check, bit-identical to
    /// [`Self::unchanged`] without decoding an `EntryRef` or copying the OID.
    #[cfg(not(target_os = "macos"))]
    #[inline]
    pub(crate) fn candidate_raw(&self, raw: &[u8]) -> bool {
        debug_assert!(raw.len() >= 40);
        let mtime_secs = u32::from_be_bytes([raw[8], raw[9], raw[10], raw[11]]);
        if i64::from(mtime_secs) >= self.index_seconds {
            return false;
        }
        // `Stat::default()` has all 9 stat words (bytes 0..24 and 28..40) zero.
        raw[..24].iter().any(|&b| b != 0) || raw[28..40].iter().any(|&b| b != 0)
    }

    /// Raw 40-byte big-endian v2 index stat+mode comparison against `meta`.
    #[cfg(not(target_os = "macos"))]
    #[inline]
    pub(crate) fn unchanged_raw(&self, raw: &[u8], meta: &Meta) -> bool {
        debug_assert!(raw.len() >= 40);
        if !self.candidate_raw(raw) {
            return false;
        }
        let mode = u32::from_be_bytes([raw[24], raw[25], raw[26], raw[27]]);
        let kind_matches = match (mode, meta.kind) {
            (0o100644 | 0o100755, Kind::File { executable }) => {
                !self.filemode || executable == (mode == 0o100755)
            }
            (0o120000, Kind::Symlink) => self.symlinks,
            (0o120000, Kind::File { .. }) => !self.symlinks,
            _ => false,
        };
        let size = u32::from_be_bytes([raw[36], raw[37], raw[38], raw[39]]);
        let mtime_secs = u32::from_be_bytes([raw[8], raw[9], raw[10], raw[11]]);
        if !kind_matches || size != meta.len as u32 || mtime_secs != meta.mtime.0 as u32 {
            return false;
        }
        if self.minimal {
            return true;
        }
        let mtime_nsecs = u32::from_be_bytes([raw[12], raw[13], raw[14], raw[15]]);
        if mtime_nsecs != meta.mtime.1 {
            return false;
        }
        if self.trust_ctime {
            let ctime_secs = u32::from_be_bytes([raw[0], raw[1], raw[2], raw[3]]);
            let ctime_nsecs = u32::from_be_bytes([raw[4], raw[5], raw[6], raw[7]]);
            if ctime_secs != meta.ctime.0 as u32 || ctime_nsecs != meta.ctime.1 {
                return false;
            }
        }
        cfg!(not(unix))
            || u32::from_be_bytes([raw[20], raw[21], raw[22], raw[23]]) == meta.id.index as u32
    }
}

/// Directory handles for a sorted path sequence. Each component is opened
/// once, without following symlinks, relative to its held parent.
pub(crate) struct DirCache<'a> {
    root: &'a Anchor,
    held: Vec<(Vec<u8>, Anchor)>,
    spare: Vec<Vec<u8>>,
}

impl<'a> DirCache<'a> {
    #[cfg(not(target_os = "linux"))]
    const LIMIT: usize = 12;
    #[cfg(target_os = "linux")]
    const LINUX_CACHE_CAP: usize = 8;

    pub(crate) fn new(root: &'a Anchor) -> Self {
        Self {
            root,
            held: Vec::new(),
            spare: Vec::new(),
        }
    }

    /// The handle for `directory` ("" is the root). Errors (a missing, linked
    /// or special component) leave classification to the caller's slow path.
    pub(crate) fn get(&mut self, directory: &[u8]) -> Result<&Anchor, Error> {
        if directory.is_empty() {
            #[cfg(not(target_os = "linux"))]
            while let Some((buf, _)) = self.held.pop() {
                self.spare.push(buf);
            }
            return Ok(self.root);
        }
        // On Linux `Anchor::sub(directory)` resolves the entire relative path
        // in one kernel-enforced `openat2(RESOLVE_NO_SYMLINKS | RESOLVE_BENEATH)`
        // syscall (falling back to component-wise opens for >= PATH_MAX or
        // ENOSYS). A tiny bounded LRU cache of leaf handles skips opening pure
        // intermediate directories (cutting `openat2` + `close` by >2x on deep
        // trees) while also avoiding re-opens when sorted index paths interleave
        // a directory's direct files with its subdirectories (e.g. `d/a`, `d/sub/b`, `d/z`).
        #[cfg(target_os = "linux")]
        {
            if let Some((last_path, _)) = self.held.last()
                && last_path.as_slice() == directory
            {
                return Ok(&self.held[self.held.len() - 1].1);
            }
            if let Some(idx) = self
                .held
                .iter()
                .rposition(|(path, _)| path.as_slice() == directory)
            {
                let last = self.held.len() - 1;
                if idx != last {
                    let entry = self.held.remove(idx);
                    self.held.push(entry);
                }
                return Ok(&self.held[last].1);
            }
            let next = self.root.sub(directory)?;
            if self.held.len() >= Self::LINUX_CACHE_CAP {
                let (old, _) = self.held.remove(0);
                self.spare.push(old);
            }
            let mut key = self.spare.pop().unwrap_or_default();
            key.clear();
            key.extend_from_slice(directory);
            self.held.push((key, next));
            Ok(&self.held[self.held.len() - 1].1)
        }
        #[cfg(not(target_os = "linux"))]
        {
            while let Some((path, _)) = self.held.last() {
                if directory == path.as_slice()
                    || directory.starts_with(path) && directory.get(path.len()) == Some(&b'/')
                {
                    break;
                }
                if let Some((buf, _)) = self.held.pop() {
                    self.spare.push(buf);
                }
            }
            let start = self.held.last().map_or(0, |(path, _)| path.len() + 1);
            if start <= directory.len() {
                for component in directory[start..].split(|&byte| byte == b'/') {
                    if self.held.len() >= Self::LIMIT {
                        return Err(Error::UnsupportedCapability("directory cache depth"));
                    }
                    let next = self
                        .held
                        .last()
                        .map_or(self.root, |(_, handle)| handle)
                        .sub(component)?;
                    let end =
                        self.held.last().map_or(0, |(path, _)| path.len() + 1) + component.len();
                    let mut key = self.spare.pop().unwrap_or_default();
                    key.clear();
                    key.extend_from_slice(&directory[..end]);
                    self.held.push((key, next));
                }
            }
            Ok(self.held.last().map_or(self.root, |(_, handle)| handle))
        }
    }

    // On Windows, retaining child handles can prevent an ancestor rename
    // between the stat check and the subsequent worktree read.
    #[cfg(not(unix))]
    pub(crate) fn lstat(&mut self, path: &[u8]) -> Result<Option<Meta>, Error> {
        self.root.lstat(path)
    }

    /// No-follow metadata of a worktree path through its held parent.
    #[cfg(unix)]
    pub(crate) fn lstat(&mut self, path: &[u8]) -> Result<Option<Meta>, Error> {
        let (directory, leaf) = match path.iter().rposition(|&byte| byte == b'/') {
            Some(end) => (&path[..end], &path[end + 1..]),
            None => (&path[..0], path),
        };
        match self.get(directory) {
            Ok(parent) => parent.lstat(leaf),
            Err(Error::UnsupportedCapability("directory cache depth")) => {
                // Beyond the descriptor cap, resolve the remaining suffix from
                // the deepest held prefix without retaining extra descriptors.
                if let Some((prefix, handle)) = self.held.last()
                    && path.starts_with(prefix)
                    && path.get(prefix.len()) == Some(&b'/')
                {
                    handle.lstat(&path[prefix.len() + 1..])
                } else {
                    self.root.lstat(path)
                }
            }
            Err(Error::Io(error)) if is_emfile(&error) => {
                self.held.clear();
                self.root.lstat(path)
            }
            Err(error) => Err(error),
        }
    }
}

#[cfg(unix)]
fn is_emfile(error: &std::io::Error) -> bool {
    error.raw_os_error() == Some(rustix::io::Errno::MFILE.raw_os_error())
}

#[cfg(test)]
mod tests {
    use super::{Anchor, DirCache};
    use crate::fsx::Root;

    #[test]
    fn lstat_retains_parents_only_on_unix() -> Result<(), Box<dyn std::error::Error>> {
        let temp = tempfile::tempdir()?;
        std::fs::create_dir_all(temp.path().join("dir/sub"))?;
        std::fs::write(temp.path().join("dir/sub/file"), b"tracked")?;
        let root = Anchor::open(temp.path(), Root::Worktree)?;
        let mut dirs = DirCache::new(&root);
        assert!(dirs.lstat(b"dir/sub/file")?.is_some());
        #[cfg(target_os = "linux")]
        assert_eq!(dirs.held.len(), 1);
        #[cfg(all(unix, not(target_os = "linux")))]
        assert_eq!(dirs.held.len(), 2);
        #[cfg(not(unix))]
        assert!(dirs.held.is_empty());
        Ok(())
    }
}
