//! Opt-in stat-cache trust for status (`rgit.trustStatCache`).
//!
//! Matching index stat fields cannot detect all changes through a shared
//! mapping. Default inspection requires verified bytes or a matching APFS
//! generation baseline. The explicit opt-in also permits non-racy stat
//! data and precise monitor replies, subject to the Darwin mmap guard.

use std::time::SystemTime;

use crate::fsx::{Anchor, Kind, Meta};
use crate::inspection::Stat;
use crate::store::index::EntryRef;
use crate::{Error, Repository};

/// How status decides that a stage-zero tracked file is unchanged.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Verification {
    /// Verify tracked content, with verified APFS generation reuse.
    Content,
    /// Trust matching, non-racy stat data and precise monitor replies.
    StatCache,
}

impl Verification {
    pub(crate) fn read(repo: &Repository) -> Result<Self, Error> {
        Ok(
            if repo.config_bool("rgit.truststatcache")?.unwrap_or(false) {
                Self::StatCache
            } else {
                Self::Content
            },
        )
    }
}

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
            filemode: repo.config_bool("core.filemode")?.unwrap_or(!cfg!(windows)),
            symlinks: repo.config_bool("core.symlinks")?.unwrap_or(true),
        })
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
        if entry.stage != 0 || entry.intent_to_add || *stat == Stat::default() {
            return false;
        }
        if i64::from(stat.mtime.secs) >= self.index_seconds {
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
        // Windows records neither field (Git for Windows stores zero).
        cfg!(not(unix)) || (stat.ino == id.index as u32 && stat.dev == id.volume as u32)
    }
}

/// Directory handles for a sorted path sequence. Each component is opened
/// once, without following symlinks, relative to its held parent.
pub(crate) struct DirCache<'a> {
    root: &'a Anchor,
    held: Vec<(Vec<u8>, Anchor)>,
}

impl<'a> DirCache<'a> {
    const LIMIT: usize = 12;

    pub(crate) fn new(root: &'a Anchor) -> Self {
        Self {
            root,
            held: Vec::new(),
        }
    }

    /// The handle for `directory` ("" is the root). Errors (a missing, linked
    /// or special component) leave classification to the caller's slow path.
    pub(crate) fn get(&mut self, directory: &[u8]) -> Result<&Anchor, Error> {
        if directory.is_empty() {
            self.held.clear();
            return Ok(self.root);
        }
        while let Some((path, _)) = self.held.last() {
            if directory == path.as_slice()
                || directory.starts_with(path) && directory.get(path.len()) == Some(&b'/')
            {
                break;
            }
            self.held.pop();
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
                let end = self.held.last().map_or(0, |(path, _)| path.len() + 1) + component.len();
                self.held.push((directory[..end].to_vec(), next));
            }
        }
        Ok(self.held.last().map_or(self.root, |(_, handle)| handle))
    }

    /// No-follow metadata of a worktree path through its held parent.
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

fn is_emfile(error: &std::io::Error) -> bool {
    #[cfg(unix)]
    {
        error.raw_os_error() == Some(rustix::io::Errno::MFILE.raw_os_error())
    }
    #[cfg(not(unix))]
    {
        let _ = error;
        false
    }
}
