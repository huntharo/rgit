//! Read-only use of the untracked cache (`UNTR` index extension).
//!
//! C Git records, per directory it visited, the untracked names it found and
//! the directory's stat data. When the stat data (or a precise filesystem
//! monitor reply) shows that a directory's listing cannot have changed, its
//! recorded names are reused without reading the directory. Directories that
//! may have changed are listed again. Anything this reader does not model
//! exactly returns `None`, and status performs its ordinary full walk.

use std::collections::{BTreeMap, BTreeSet, HashSet};

use rgit_kernel::oid::{HashKind, Oid};

use crate::fsx::Meta;
use crate::{IndexEntry, ObjectId};

/// `DIR_SHOW_OTHER_DIRECTORIES | DIR_HIDE_EMPTY_DIRECTORIES`: the flags of
/// normal-mode status (`-unormal`), observed in C Git-written caches.
pub(crate) const NORMAL_FLAGS: u32 = 6;
const STAT_LEN: usize = 36;
/// Untracked names are bounded by the extension size; cap directories too.
const MAX_DIRECTORIES: usize = 16 * 1024 * 1024;

/// Directory stat data as C Git records it: ctime, mtime, dev, ino, uid,
/// gid and size, each a big-endian 32-bit word (times as seconds, nanos).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct DirStat {
    ctime: (u32, u32),
    mtime: (u32, u32),
    dev: u32,
    ino: u32,
    size: u32,
}

impl DirStat {
    fn parse(bytes: &[u8]) -> Option<Self> {
        let word = |index: usize| -> Option<u32> {
            Some(u32::from_be_bytes(
                bytes.get(index * 4..index * 4 + 4)?.try_into().ok()?,
            ))
        };
        Some(Self {
            ctime: (word(0)?, word(1)?),
            mtime: (word(2)?, word(3)?),
            dev: word(4)?,
            ino: word(5)?,
            size: word(8)?,
        })
    }

    /// Whether `meta` still matches. UID and GID are not compared: changing
    /// either updates ctime.
    pub(crate) fn matches(&self, meta: &Meta, trust_ctime: bool) -> bool {
        let time = |(seconds, nanos): (i64, u32)| (seconds as u32, nanos);
        self.mtime == time(meta.mtime)
            && (!trust_ctime || self.ctime == time(meta.ctime))
            && self.size == meta.len as u32
            && self.ino == meta.id.index as u32
            && self.dev == meta.id.volume as u32
    }
}

pub(crate) struct CachedDir {
    /// Worktree-relative directory path; the root is empty.
    pub(crate) path: Vec<u8>,
    /// Untracked names directly below `path`; directories end with `/`.
    pub(crate) untracked: Vec<Vec<u8>>,
    pub(crate) valid: bool,
    pub(crate) check_only: bool,
    /// Recorded for valid directories.
    pub(crate) stat: Option<DirStat>,
    /// Blob ID of the directory's `.gitignore` when it had one.
    pub(crate) ignore_id: Option<ObjectId>,
}

pub(crate) struct UntrackedCache {
    ident: Vec<u8>,
    pub(crate) flags: u32,
    pub(crate) info_exclude: Option<ObjectId>,
    excludes_file: Option<ObjectId>,
    exclude_name: Vec<u8>,
    /// Depth-first order; the root is first.
    pub(crate) dirs: Vec<CachedDir>,
}

fn take<'a>(input: &mut &'a [u8], length: usize) -> Option<&'a [u8]> {
    let (head, tail) = input.split_at_checked(length)?;
    *input = tail;
    Some(head)
}

fn varint(input: &mut &[u8]) -> Option<usize> {
    let mut byte = *take(input, 1)?.first()?;
    let mut value = usize::from(byte & 127);
    while byte & 128 != 0 {
        byte = *take(input, 1)?.first()?;
        value = value
            .checked_add(1)?
            .checked_mul(128)?
            .checked_add(usize::from(byte & 127))?;
    }
    Some(value)
}

fn string<'a>(input: &mut &'a [u8]) -> Option<&'a [u8]> {
    let end = input.iter().position(|&byte| byte == 0)?;
    let value = take(input, end)?;
    take(input, 1)?;
    Some(value)
}

fn object_id(input: &mut &[u8], hash: HashKind) -> Option<Option<ObjectId>> {
    let bytes = take(input, hash.byte_len())?;
    if bytes.iter().all(|&byte| byte == 0) {
        return Some(None);
    }
    Some(Some(Oid::from_bytes(hash, bytes).ok()?.into()))
}

impl UntrackedCache {
    /// Parse the extension; malformed data yields `None` (full walk).
    pub(crate) fn parse(mut data: &[u8], hash: HashKind) -> Option<Self> {
        let ident_len = varint(&mut data)?;
        let ident = take(&mut data, ident_len)?.to_vec();
        take(&mut data, STAT_LEN * 2)?;
        let flags = u32::from_be_bytes(take(&mut data, 4)?.try_into().ok()?);
        let info_exclude = object_id(&mut data, hash)?;
        let excludes_file = object_id(&mut data, hash)?;
        let exclude_name = string(&mut data)?.to_vec();
        let count = varint(&mut data)?;
        if count == 0 {
            take(&mut data, 1).filter(|byte| byte == &[0])?;
            return data.is_empty().then_some(Self {
                ident,
                flags,
                info_exclude,
                excludes_file,
                exclude_name,
                dirs: Vec::new(),
            });
        }
        if count > MAX_DIRECTORIES || count > data.len() {
            return None;
        }
        let mut dirs = Vec::with_capacity(count);
        // (path, children still to read) for each open ancestor.
        let mut open: Vec<(Vec<u8>, usize)> = Vec::new();
        for position in 0..count {
            let untracked_count = varint(&mut data)?;
            let children = varint(&mut data)?;
            let name = string(&mut data)?;
            let path = match open.last_mut() {
                None if position == 0 && name.is_empty() => Vec::new(),
                Some((parent, remaining)) if !name.is_empty() && !name.contains(&b'/') => {
                    *remaining -= 1;
                    crate::status::join(parent, name)
                }
                _ => return None,
            };
            if !path.is_empty() {
                crate::inspection::validate_path(&path).ok()?;
            }
            if untracked_count > data.len() {
                return None;
            }
            let mut untracked = Vec::with_capacity(untracked_count);
            for _ in 0..untracked_count {
                let entry = string(&mut data)?;
                let name = entry.strip_suffix(b"/").unwrap_or(entry);
                if name.is_empty() || name.contains(&b'/') {
                    return None;
                }
                untracked.push(entry.to_vec());
            }
            if children > count {
                return None;
            }
            dirs.push(CachedDir {
                path: path.clone(),
                untracked,
                valid: false,
                check_only: false,
                stat: None,
                ignore_id: None,
            });
            open.push((path, children));
            while open.last().is_some_and(|(_, remaining)| *remaining == 0) {
                open.pop();
            }
            if open.is_empty() && position + 1 != count {
                return None;
            }
        }
        if !open.is_empty() {
            return None;
        }
        let bitmap = |data: &mut &[u8]| crate::store::bitmap::index_bits(data, count).ok();
        let valid = bitmap(&mut data)?;
        let check_only = bitmap(&mut data)?;
        let hashed = bitmap(&mut data)?;
        for (index, dir) in dirs.iter_mut().enumerate() {
            dir.valid = valid.has(index);
            dir.check_only = check_only.has(index);
        }
        for dir in dirs.iter_mut().filter(|dir| dir.valid) {
            dir.stat = Some(DirStat::parse(take(&mut data, STAT_LEN)?)?);
        }
        for (index, dir) in dirs.iter_mut().enumerate() {
            if hashed.has(index) {
                dir.ignore_id = Some(object_id(&mut data, hash)??);
            }
        }
        take(&mut data, 1).filter(|byte| byte == &[0])?;
        data.is_empty().then_some(Self {
            ident,
            flags,
            info_exclude,
            excludes_file,
            exclude_name,
            dirs,
        })
    }

    /// Whether the cache was written for this worktree, operating system,
    /// normal-mode flags and exclude file name. rgit reads no global excludes
    /// file, so a cache that consulted one is not reused. The caller checks
    /// `info_exclude` against the current file.
    pub(crate) fn applies(&self, work_dir: &[u8]) -> bool {
        let system: &[u8] = if cfg!(target_os = "macos") {
            b"Darwin"
        } else if cfg!(target_os = "linux") {
            b"Linux"
        } else {
            return false;
        };
        let ident = [b"Location ", work_dir, b", system ", system, b"\0"].concat();
        self.ident == ident
            && self.flags == NORMAL_FLAGS
            && self.excludes_file.is_none()
            && self.exclude_name == b".gitignore"
            && self.dirs.first().is_some_and(|root| root.path.is_empty())
    }
}

/// The set of directories holding index entries (ancestors of every path),
/// including the root, folded for a case-insensitive worktree.
pub(crate) fn tracked_directories(entries: &[IndexEntry], ignorecase: bool) -> HashSet<Vec<u8>> {
    let mut directories = HashSet::new();
    directories.insert(Vec::new());
    let mut previous: &[u8] = b"";
    for entry in entries {
        let Some(end) = entry.path.iter().rposition(|&byte| byte == b'/') else {
            continue;
        };
        let parent = &entry.path[..end];
        if parent == previous {
            continue;
        }
        previous = parent;
        let mut directory = crate::status::untracked_key(parent, ignorecase).into_owned();
        while !directory.is_empty() && directories.insert(directory.clone()) {
            match directory.iter().rposition(|&byte| byte == b'/') {
                Some(end) => directory.truncate(end),
                None => directory.clear(),
            }
        }
    }
    directories
}

/// Directories that must be listed again: every ancestor of each changed
/// path and the path itself. `None` when a changed path could alter ignore
/// rules below it.
pub(crate) fn monitor_dirty<'a>(
    paths: impl IntoIterator<Item = &'a [u8]>,
    ignorecase: bool,
) -> Option<BTreeSet<Vec<u8>>> {
    let mut dirty = BTreeSet::new();
    for path in paths {
        dirty.insert(Vec::new());
        let key = crate::status::untracked_key(path, ignorecase).into_owned();
        let leaf = key.rsplit(|&byte| byte == b'/').next().unwrap_or_default();
        if leaf.eq_ignore_ascii_case(b".gitignore") {
            return None;
        }
        let mut directory = key;
        while !directory.is_empty() && dirty.insert(directory.clone()) {
            match directory.iter().rposition(|&byte| byte == b'/') {
                Some(end) => directory.truncate(end),
                None => directory.clear(),
            }
        }
    }
    Some(dirty)
}

/// The nearest listed (not check-only) ancestor-or-self of each check-only
/// directory, by position.
pub(crate) fn listed_owner(dirs: &[CachedDir]) -> Vec<usize> {
    let mut owner = Vec::with_capacity(dirs.len());
    let mut by_path: BTreeMap<&[u8], usize> = BTreeMap::new();
    for (index, dir) in dirs.iter().enumerate() {
        let parent = dir
            .path
            .iter()
            .rposition(|&byte| byte == b'/')
            .map_or(&dir.path[..0], |end| &dir.path[..end]);
        let value = if dir.check_only && !dir.path.is_empty() {
            by_path.get(parent).map_or(0, |&parent| owner[parent])
        } else {
            index
        };
        owner.push(value);
        by_path.insert(&dir.path, index);
    }
    owner
}

#[cfg(test)]
mod tests {
    use super::*;

    fn stat(ino: u32) -> Vec<u8> {
        let mut bytes = Vec::new();
        for word in [1u32, 2, 3, 4, 5, ino, 501, 20, 96] {
            bytes.extend(word.to_be_bytes());
        }
        bytes
    }

    fn bits(count: u32, word: u64) -> Vec<u8> {
        let mut bytes = Vec::new();
        bytes.extend(count.to_be_bytes());
        bytes.extend(2u32.to_be_bytes());
        bytes.extend((1u64 << 33).to_be_bytes());
        bytes.extend(word.to_be_bytes());
        bytes.extend(0u32.to_be_bytes());
        bytes
    }

    fn sample() -> Vec<u8> {
        let ident = b"Location /w, system Darwin\0";
        let mut data = vec![ident.len() as u8];
        data.extend(ident);
        data.extend(vec![0; STAT_LEN * 2]);
        data.extend(6u32.to_be_bytes());
        data.extend(vec![0; 40]);
        data.extend(b".gitignore\0");
        data.push(3);
        data.extend(b"\x01\x02\x00new/\x00");
        data.extend(b"\x01\x00a\x00u\x00");
        data.extend(b"\x00\x00new\x00");
        data.extend(bits(3, 0b111));
        data.extend(bits(3, 0b100));
        data.extend(bits(1, 0b1));
        for ino in [10, 11, 12] {
            data.extend(stat(ino));
        }
        data.extend([7; 20]);
        data.push(0);
        data
    }

    #[test]
    fn parses_blocks_bitmaps_and_trailer() -> Result<(), Box<dyn std::error::Error>> {
        let data = sample();
        let cache = UntrackedCache::parse(&data, HashKind::Sha1).ok_or("valid cache")?;
        assert!(cache.applies(b"/w") == cfg!(target_os = "macos"));
        assert_eq!(cache.info_exclude, None);
        let paths: Vec<_> = cache.dirs.iter().map(|dir| dir.path.clone()).collect();
        assert_eq!(paths, [b"".to_vec(), b"a".to_vec(), b"new".to_vec()]);
        assert_eq!(cache.dirs[0].untracked, [b"new/".to_vec()]);
        assert_eq!(cache.dirs[1].untracked, [b"u".to_vec()]);
        assert!(cache.dirs.iter().all(|dir| dir.valid));
        assert!(cache.dirs[2].check_only && !cache.dirs[1].check_only);
        assert_eq!(cache.dirs[1].stat.map(|stat| stat.ino), Some(11));
        assert!(cache.dirs[0].ignore_id.is_some() && cache.dirs[1].ignore_id.is_none());
        assert_eq!(listed_owner(&cache.dirs), [0, 1, 0]);
        for end in 0..data.len() {
            assert!(
                UntrackedCache::parse(&data[..end], HashKind::Sha1).is_none(),
                "{end}"
            );
        }
        let mut trailing = data.clone();
        trailing.push(0);
        assert!(UntrackedCache::parse(&trailing, HashKind::Sha1).is_none());
        Ok(())
    }

    #[test]
    fn monitor_paths_dirty_every_ancestor_and_refuse_ignore_changes()
    -> Result<(), Box<dyn std::error::Error>> {
        let dirty = monitor_dirty([&b"a/b/c"[..], b"d"], false).ok_or("no ignore change")?;
        let dirty: Vec<_> = dirty.into_iter().collect();
        assert_eq!(
            dirty,
            [
                b"".to_vec(),
                b"a".to_vec(),
                b"a/b".to_vec(),
                b"a/b/c".to_vec(),
                b"d".to_vec()
            ]
        );
        assert!(monitor_dirty([&b"x/.GitIgnore"[..]], true).is_none());
        let tracked = tracked_directories(
            &[IndexEntry {
                path: b"A/b/f".to_vec(),
                mode: 0o100644,
                id: ObjectId::null(HashKind::Sha1),
                stage: 0,
                assume_unchanged: false,
                skip_worktree: false,
                intent_to_add: false,
            }],
            true,
        );
        let mut tracked: Vec<_> = tracked.into_iter().collect();
        tracked.sort();
        assert_eq!(tracked, [b"".to_vec(), b"a".to_vec(), b"a/b".to_vec()]);
        Ok(())
    }
}
