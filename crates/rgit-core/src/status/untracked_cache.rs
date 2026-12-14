//! Read-only use of the untracked cache (`UNTR` index extension).
//!
//! C Git records, per directory it visited, the untracked names it found and
//! the directory's stat data. When the stat data (or a precise filesystem
//! monitor reply) shows that a directory's listing cannot have changed, its
//! recorded names are reused without reading the directory. Directories that
//! may have changed are listed again. Anything this reader does not model
//! exactly returns `None`, and status performs its ordinary full walk.

use std::borrow::Cow;
use std::collections::BTreeSet;

use rgit_kernel::oid::{HashKind, Oid};

use crate::ObjectId;
use crate::fsx::Meta;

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

/// One directory of the cache, borrowing its bytes from the extension.
pub(crate) struct CachedDir<'a> {
    /// The last path component; the root's is empty.
    name: &'a [u8],
    /// Position of the enclosing directory; `None` for the root.
    pub(crate) parent: Option<u32>,
    /// Untracked names directly below this directory, each followed by NUL;
    /// directories end with `/`.
    untracked: &'a [u8],
    pub(crate) valid: bool,
    pub(crate) check_only: bool,
    /// Offsets in the extension of the recorded stat data (valid
    /// directories) and of the `.gitignore` blob ID, when present.
    stat_at: Option<u32>,
    ignore_at: Option<u32>,
}

impl<'a> CachedDir<'a> {
    pub(crate) fn untracked(&self) -> impl Iterator<Item = &'a [u8]> + use<'a> {
        let names = self.untracked;
        names
            .strip_suffix(b"\0")
            .map(|names| names.split(|&byte| byte == 0))
            .into_iter()
            .flatten()
    }
}

pub(crate) struct UntrackedCache<'a> {
    data: &'a [u8],
    hash: HashKind,
    ident: &'a [u8],
    pub(crate) flags: u32,
    pub(crate) info_exclude: Option<ObjectId>,
    excludes_file: Option<ObjectId>,
    exclude_name: &'a [u8],
    /// Depth-first order; the root is first.
    pub(crate) dirs: Vec<CachedDir<'a>>,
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

impl<'a> UntrackedCache<'a> {
    /// Parse the extension; malformed data yields `None` (full walk).
    pub(crate) fn parse(input: &'a [u8], hash: HashKind) -> Option<Self> {
        let mut data = input;
        let at = |rest: &[u8]| u32::try_from(input.len() - rest.len()).ok();
        let ident_len = varint(&mut data)?;
        let ident = take(&mut data, ident_len)?;
        take(&mut data, STAT_LEN * 2)?;
        let flags = u32::from_be_bytes(take(&mut data, 4)?.try_into().ok()?);
        let info_exclude = object_id(&mut data, hash)?;
        let excludes_file = object_id(&mut data, hash)?;
        let exclude_name = string(&mut data)?;
        let count = varint(&mut data)?;
        let mut cache = Self {
            data: input,
            hash,
            ident,
            flags,
            info_exclude,
            excludes_file,
            exclude_name,
            dirs: Vec::new(),
        };
        if count == 0 {
            take(&mut data, 1).filter(|byte| byte == &[0])?;
            return data.is_empty().then_some(cache);
        }
        if count > MAX_DIRECTORIES || count > data.len() {
            return None;
        }
        let mut dirs: Vec<CachedDir<'a>> = Vec::with_capacity(count);
        // (position, children still to read) for each open ancestor.
        let mut open: Vec<(usize, usize)> = Vec::new();
        for position in 0..count {
            let untracked_count = varint(&mut data)?;
            let children = varint(&mut data)?;
            let name = string(&mut data)?;
            let parent = match open.last_mut() {
                None if position == 0 && name.is_empty() => None,
                Some((parent, remaining)) if !name.is_empty() && !name.contains(&b'/') => {
                    *remaining -= 1;
                    Some(u32::try_from(*parent).ok()?)
                }
                _ => return None,
            };
            // The parent's components were accepted when it was read, and
            // path rules apply per component.
            if parent.is_some() && !crate::inspection::native_component_ok(name) {
                return None;
            }
            if untracked_count > data.len() {
                return None;
            }
            let names = data;
            for _ in 0..untracked_count {
                let entry = string(&mut data)?;
                let name = entry.strip_suffix(b"/").unwrap_or(entry);
                if name.is_empty() || name.contains(&b'/') {
                    return None;
                }
            }
            if children > count {
                return None;
            }
            dirs.push(CachedDir {
                name,
                parent,
                untracked: &names[..names.len() - data.len()],
                valid: false,
                check_only: false,
                stat_at: None,
                ignore_at: None,
            });
            open.push((position, children));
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
            dir.stat_at = Some(at(data)?);
            DirStat::parse(take(&mut data, STAT_LEN)?)?;
        }
        for (index, dir) in dirs.iter_mut().enumerate() {
            if hashed.has(index) {
                dir.ignore_at = Some(at(data)?);
                object_id(&mut data, hash)??;
            }
        }
        take(&mut data, 1).filter(|byte| byte == &[0])?;
        cache.dirs = dirs;
        data.is_empty().then_some(cache)
    }

    /// The recorded stat data of directory `index`.
    pub(crate) fn stat(&self, index: usize) -> Option<DirStat> {
        let at = self.dirs.get(index)?.stat_at? as usize;
        DirStat::parse(self.data.get(at..at + STAT_LEN)?)
    }

    /// The `.gitignore` blob ID recorded for directory `index`.
    pub(crate) fn ignore_id(&self, index: usize) -> Option<ObjectId> {
        let at = self.dirs.get(index)?.ignore_at? as usize;
        let mut bytes = self.data.get(at..)?;
        object_id(&mut bytes, self.hash)?
    }

    /// Write the worktree-relative path of directory `index` into `path`.
    pub(crate) fn path_into(&self, index: usize, path: &mut Vec<u8>) {
        path.clear();
        let mut names: Vec<&[u8]> = Vec::new();
        let mut next = Some(index);
        // Parents precede their children, so the walk ends at the root.
        while let Some(at) = next {
            let Some(dir) = self.dirs.get(at) else {
                break;
            };
            if dir.parent.is_some() {
                names.push(dir.name);
            }
            next = dir
                .parent
                .map(|parent| parent as usize)
                .filter(|&parent| parent < at);
        }
        for (offset, name) in names.iter().rev().enumerate() {
            if offset != 0 {
                path.push(b'/');
            }
            path.extend_from_slice(name);
        }
    }

    /// Visit every directory in order with its worktree-relative path,
    /// building each path from its parent's without allocating per entry.
    pub(crate) fn try_each_path<E>(
        &self,
        mut visit: impl FnMut(usize, &CachedDir<'a>, &[u8]) -> Result<(), E>,
    ) -> Result<(), E> {
        let mut path = Vec::new();
        // (position, path length) of each open ancestor.
        let mut open: Vec<(usize, usize)> = Vec::new();
        for (position, dir) in self.dirs.iter().enumerate() {
            if let Some(parent) = dir.parent {
                while open.last().is_some_and(|&(at, _)| at != parent as usize) {
                    open.pop();
                }
                match open.last() {
                    Some(&(_, length)) => {
                        path.truncate(length);
                        if length != 0 {
                            path.push(b'/');
                        }
                        path.extend_from_slice(dir.name);
                    }
                    // Parsing admits only preorder parents; stay correct
                    // regardless.
                    None => self.path_into(position, &mut path),
                }
            } else {
                open.clear();
                path.clear();
            }
            open.push((position, path.len()));
            visit(position, dir, &path)?;
        }
        Ok(())
    }

    #[cfg(test)]
    pub(crate) fn path(&self, index: usize) -> Vec<u8> {
        let mut path = Vec::new();
        self.path_into(index, &mut path);
        path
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
        self.ident == ident.as_slice()
            && self.flags == NORMAL_FLAGS
            && self.excludes_file.is_none()
            && self.exclude_name == b".gitignore"
            && self
                .dirs
                .first()
                .is_some_and(|root| root.parent.is_none() && root.name.is_empty())
    }
}

/// A path folded for a case-insensitive worktree, borrowed when folding
/// changes nothing. Equal in value to `status::untracked_key`.
pub(crate) fn fold_key(path: &[u8], ignorecase: bool) -> Cow<'_, [u8]> {
    if ignorecase
        && path
            .iter()
            .any(|&byte| rgit_kernel::path::fold_ascii(byte) != byte)
    {
        crate::status::untracked_key(path, true)
    } else {
        Cow::Borrowed(path)
    }
}

/// A path that hashes and compares as `fold_key` would spell it, without
/// allocating the folded copy. `fold_ascii` is ASCII lowercasing.
#[derive(Clone, Copy)]
struct Folded<'a> {
    path: &'a [u8],
    ignorecase: bool,
}

impl PartialEq for Folded<'_> {
    fn eq(&self, other: &Self) -> bool {
        if self.ignorecase {
            self.path.eq_ignore_ascii_case(other.path)
        } else {
            self.path == other.path
        }
    }
}

impl Eq for Folded<'_> {}

impl std::hash::Hash for Folded<'_> {
    fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
        state.write_usize(self.path.len());
        if !self.ignorecase {
            state.write(self.path);
            return;
        }
        let mut chunk = [0u8; 64];
        for part in self.path.chunks(chunk.len()) {
            for (slot, &byte) in chunk.iter_mut().zip(part) {
                *slot = rgit_kernel::path::fold_ascii(byte);
            }
            state.write(&chunk[..part.len()]);
        }
    }
}

/// Directories holding index entries (ancestors of every path), including
/// the root, compared as a case-insensitive worktree folds them. Each key
/// borrows an index path and maps to a dense position.
pub(crate) struct TrackedDirs<'a> {
    keys: std::collections::HashMap<Folded<'a>, usize>,
    ignorecase: bool,
}

impl TrackedDirs<'_> {
    /// Whether `key` names a tracked directory.
    pub(crate) fn contains(&self, key: &[u8]) -> bool {
        self.keys.contains_key(&Folded {
            path: key,
            ignorecase: self.ignorecase,
        })
    }

    /// A check that listed paths name every directory exactly once.
    pub(crate) fn matcher(&self) -> Matcher<'_> {
        Matcher {
            tracked: self,
            seen: vec![false; self.keys.len()],
            matched: 0,
        }
    }

    #[cfg(test)]
    fn sorted(&self) -> Vec<Vec<u8>> {
        let mut keys: Vec<_> = self
            .keys
            .keys()
            .map(|key| fold_key(key.path, self.ignorecase).into_owned())
            .collect();
        keys.sort();
        keys
    }

    #[cfg(test)]
    fn equals<'b>(&self, listed: impl IntoIterator<Item = &'b [u8]>) -> bool {
        let mut matcher = self.matcher();
        listed.into_iter().all(|path| matcher.visit(path)) && matcher.complete()
    }
}

pub(crate) struct Matcher<'t> {
    tracked: &'t TrackedDirs<'t>,
    seen: Vec<bool>,
    matched: usize,
}

impl Matcher<'_> {
    /// Accept a listed path: false when untracked or already listed.
    pub(crate) fn visit(&mut self, path: &[u8]) -> bool {
        let key = Folded {
            path,
            ignorecase: self.tracked.ignorecase,
        };
        let Some(slot) = self
            .tracked
            .keys
            .get(&key)
            .and_then(|&position| self.seen.get_mut(position))
        else {
            return false;
        };
        if std::mem::replace(slot, true) {
            return false;
        }
        self.matched += 1;
        true
    }

    /// Whether every tracked directory was listed.
    pub(crate) fn complete(&self) -> bool {
        self.matched == self.seen.len()
    }
}

/// The directories of sorted index `paths`. Each directory's ancestors that
/// the previous path's directory already contributed are not repeated.
pub(crate) fn tracked_directories<'a>(
    paths: impl IntoIterator<Item = &'a [u8]>,
    ignorecase: bool,
    expected: usize,
) -> TrackedDirs<'a> {
    // `expected` (the cached directory count) avoids rehashing; it is only
    // a hint, bounded by the parser's directory limit.
    let mut keys = std::collections::HashMap::with_capacity(expected.min(MAX_DIRECTORIES));
    let mut insert = |path: &'a [u8]| {
        let next = keys.len();
        keys.entry(Folded { path, ignorecase }).or_insert(next);
    };
    insert(b"");
    let mut previous: Option<&'a [u8]> = None;
    for path in paths {
        let Some(end) = path.iter().rposition(|&byte| byte == b'/') else {
            continue;
        };
        let parent = &path[..end];
        if previous == Some(parent) {
            continue;
        }
        let shared = previous.map_or(0, |previous| {
            let common = previous
                .iter()
                .zip(parent)
                .take_while(|(a, b)| a == b)
                .count();
            if common == previous.len()
                && (common == parent.len() || parent.get(common) == Some(&b'/'))
            {
                common
            } else {
                parent[..common]
                    .iter()
                    .rposition(|&byte| byte == b'/')
                    .unwrap_or(0)
            }
        });
        previous = Some(parent);
        let boundaries = parent
            .iter()
            .enumerate()
            .filter(|&(_, &byte)| byte == b'/')
            .map(|(offset, _)| offset)
            .chain([parent.len()]);
        for boundary in boundaries.filter(|&boundary| boundary > shared) {
            insert(&parent[..boundary]);
        }
    }
    TrackedDirs { keys, ignorecase }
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
/// The index-only part of trusting the cache: parsed, and listing exactly
/// the index's directories. Computed off the main thread while HEAD is
/// resolved; worktree and configuration checks follow later.
pub(crate) struct Prepared<'a> {
    pub(crate) cache: UntrackedCache<'a>,
    pub(crate) tracked: TrackedDirs<'a>,
    /// For each directory, the listed directory whose listing covers it.
    pub(crate) owner: Vec<usize>,
}

/// Parse `index`'s cache and check it against the index's directories;
/// `None` defers to the full walk.
pub(crate) fn prepare(
    index: &crate::store::index::IndexView,
    hash: HashKind,
    ignorecase: bool,
) -> Option<Prepared<'_>> {
    let cache = UntrackedCache::parse(index.extension(b"UNTR")?, hash)?;
    // Sparse rows may name absent directories; the walk handles them.
    if (0..index.len()).any(|position| index.skip_worktree(position)) {
        return None;
    }
    let tracked = tracked_directories(
        (0..index.len()).map(|position| index.path(position)),
        ignorecase,
        cache.dirs.len(),
    );
    // A directory listed twice, or a set that differs from the index's
    // directories, cannot be trusted.
    let mut matcher = tracked.matcher();
    let listed = cache.try_each_path(|_, dir, path| {
        if dir.check_only || matcher.visit(path) {
            Ok(())
        } else {
            Err(())
        }
    });
    if listed.is_err() || !matcher.complete() {
        return None;
    }
    let owner = listed_owner(&cache.dirs);
    Some(Prepared {
        cache,
        tracked,
        owner,
    })
}

pub(crate) fn listed_owner(dirs: &[CachedDir]) -> Vec<usize> {
    let mut owner: Vec<usize> = Vec::with_capacity(dirs.len());
    for (index, dir) in dirs.iter().enumerate() {
        let value = match dir.parent {
            Some(parent) if dir.check_only => owner.get(parent as usize).copied().unwrap_or(0),
            _ => index,
        };
        owner.push(value);
    }
    owner
}

/// Fast non-cryptographic 64-bit hash (Fx-style u64 chunk mixing + SplitMix64
/// finalizer) yielding two independent 32-bit probe hashes.
#[inline]
fn bloom_hash_pair(bytes: &[u8]) -> (usize, usize) {
    const K: u64 = 0x517c_c1b7_2722_0a95;
    let mut h: u64 = 0xcbf2_9ce4_8422_2325 ^ (bytes.len() as u64);
    let (chunks, rem) = bytes.as_chunks::<8>();
    for chunk in chunks {
        let word = u64::from_le_bytes(*chunk);
        h = (h.rotate_left(5) ^ word).wrapping_mul(K);
    }
    if !rem.is_empty() {
        let mut tail = 0u64;
        for (i, &b) in rem.iter().enumerate() {
            tail |= u64::from(b) << (i * 8);
        }
        h = (h.rotate_left(5) ^ tail).wrapping_mul(K);
    }
    h ^= h >> 30;
    h = h.wrapping_mul(0xbf58_476d_1ce4_e5b9);
    h ^= h >> 27;
    h = h.wrapping_mul(0x94d0_49bb_1331_11eb);
    h ^= h >> 31;
    (h as u32 as usize, (h >> 32) as u32 as usize)
}

/// Compact L1/L2-resident 2-probe Bloom filter (~10 bits/entry) for fast
/// negative lookups over tracked index paths and tracked directory prefixes.
///
/// Guarantees 0% false negatives: `might_contain(key) == false` proves `key`
/// was never inserted. Any `true` result must be verified against the exact
/// `IndexView` or sorted index list.
#[derive(Clone, Debug)]
pub(crate) struct PathBloom {
    words: Vec<u64>,
    bit_mask: usize,
}

impl PathBloom {
    const MIN_BITS: usize = 64;
    const MAX_BITS: usize = 1 << 26; // 8 MiB ceiling for extreme monorepos.

    pub(crate) fn with_capacity(expected_items: usize) -> Self {
        if expected_items == 0 {
            return Self {
                words: Vec::new(),
                bit_mask: 0,
            };
        }
        let target = expected_items
            .saturating_mul(10)
            .clamp(Self::MIN_BITS, Self::MAX_BITS);
        let bit_len = target.checked_next_power_of_two().unwrap_or(Self::MAX_BITS);
        Self {
            words: vec![0u64; bit_len >> 6],
            bit_mask: bit_len - 1,
        }
    }

    #[inline]
    pub(crate) fn insert(&mut self, key: &[u8]) {
        if self.words.is_empty() {
            return;
        }
        let (h1, h2) = bloom_hash_pair(key);
        let b1 = h1 & self.bit_mask;
        let b2 = h2 & self.bit_mask;
        self.words[b1 >> 6] |= 1u64 << (b1 & 63);
        self.words[b2 >> 6] |= 1u64 << (b2 & 63);
    }

    #[inline]
    pub(crate) fn might_contain(&self, key: &[u8]) -> bool {
        if self.words.is_empty() {
            return false;
        }
        let (h1, h2) = bloom_hash_pair(key);
        let b1 = h1 & self.bit_mask;
        let b2 = h2 & self.bit_mask;
        ((self.words[b1 >> 6] >> (b1 & 63)) & 1) != 0
            && ((self.words[b2 >> 6] >> (b2 & 63)) & 1) != 0
    }

    /// Build paired 2-probe Bloom filters over sorted tracked paths and their
    /// tracked ancestor directory prefixes (without trailing `/`).
    pub(crate) fn build_pair<'a>(
        count: usize,
        paths: impl IntoIterator<Item = &'a [u8]>,
    ) -> (Self, Self) {
        let mut path_bloom = Self::with_capacity(count);
        let mut dirs: Vec<&'a [u8]> = Vec::new();
        let mut previous: Option<&'a [u8]> = None;
        for path in paths {
            path_bloom.insert(path);
            let Some(end) = path.iter().rposition(|&byte| byte == b'/') else {
                continue;
            };
            let parent = &path[..end];
            if previous == Some(parent) {
                continue;
            }
            let shared = previous.map_or(0, |previous| {
                let common = previous
                    .iter()
                    .zip(parent)
                    .take_while(|(a, b)| a == b)
                    .count();
                if common == previous.len()
                    && (common == parent.len() || parent.get(common) == Some(&b'/'))
                {
                    common
                } else {
                    parent[..common]
                        .iter()
                        .rposition(|&byte| byte == b'/')
                        .unwrap_or(0)
                }
            });
            previous = Some(parent);
            for (offset, &byte) in parent.iter().enumerate() {
                if byte == b'/' && offset > shared {
                    dirs.push(&parent[..offset]);
                }
            }
            if parent.len() > shared {
                dirs.push(parent);
            }
        }
        let mut dir_bloom = Self::with_capacity(dirs.len());
        for dir in dirs {
            dir_bloom.insert(dir);
        }
        (path_bloom, dir_bloom)
    }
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
        let paths: Vec<_> = (0..3).map(|index| cache.path(index)).collect();
        assert_eq!(paths, [b"".to_vec(), b"a".to_vec(), b"new".to_vec()]);
        assert_eq!(cache.dirs[0].untracked().collect::<Vec<_>>(), [b"new/"]);
        assert_eq!(cache.dirs[1].untracked().collect::<Vec<_>>(), [b"u"]);
        assert_eq!(cache.dirs[2].untracked().count(), 0);
        assert!(cache.dirs.iter().all(|dir| dir.valid));
        assert!(cache.dirs[2].check_only && !cache.dirs[1].check_only);
        assert_eq!(cache.stat(1).map(|stat| stat.ino), Some(11));
        assert_eq!(cache.ignore_id(0), Some(ObjectId::Sha1([7; 20])));
        assert!(cache.ignore_id(1).is_none());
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
        let tracked = tracked_directories([&b"A/b/f"[..]], true, 0);
        assert_eq!(
            tracked.sorted(),
            [b"".to_vec(), b"a".to_vec(), b"a/b".to_vec()]
        );
        assert!(tracked.contains(b"a/b") && tracked.equals([&b"a"[..], b"", b"A/B"]));
        assert!(!tracked.equals([&b"a"[..], b"", b"a/b", b"A"]));
        assert!(!tracked.equals([&b"a"[..], b""]));
        // Sibling and nested directories after a shared prefix.
        let paths: [&[u8]; 7] = [
            b"a/b/c/f", b"a/b/d/f", b"a/bc/f", b"a/f", b"b", b"c/D/e/f", b"c/d/f",
        ];
        let tracked = tracked_directories(paths, true, 1);
        let expected: [&[u8]; 9] = [
            b"", b"a", b"a/b", b"a/b/c", b"a/b/d", b"a/bc", b"c", b"c/d", b"c/d/e",
        ];
        assert_eq!(tracked.sorted(), expected.map(<[u8]>::to_vec));
        assert!(
            tracked.contains(b"c/d/e") && tracked.contains(b"C/D") && !tracked.contains(b"c/e")
        );
        let exact = tracked_directories(paths, false, 2);
        assert!(exact.contains(b"c/D") && exact.contains(b"c/D/e") && exact.contains(b"c/d"));
        Ok(())
    }

    #[test]
    fn path_bloom_zero_false_negatives_and_low_false_positive_rate() {
        let mut tracked: Vec<Vec<u8>> = Vec::new();
        for d in 0..40usize {
            for f in 0..60usize {
                tracked.push(format!("pkg-{d:02}/sub_{}/file_{f:04}.rs", d % 5).into_bytes());
            }
        }
        // Include tricky boundary/prefix/case/punctuation names.
        for extra in [
            &b"a/b"[..],
            b"a/b-c/x",
            b"a/b.d/x",
            b"a/b/1",
            b"a/b/c/1",
            b"a/b0/1",
            b"root.txt",
            b"UPPER/MixedCase.TXT",
        ] {
            tracked.push(extra.to_vec());
        }
        tracked.sort();
        tracked.dedup();

        for ignorecase in [false, true] {
            let mut folded: Vec<Vec<u8>> = tracked
                .iter()
                .map(|p| fold_key(p, ignorecase).into_owned())
                .collect();
            folded.sort();
            folded.dedup();
            let (path_bloom, dir_bloom) =
                PathBloom::build_pair(folded.len(), folded.iter().map(Vec::as_slice));

            // 1. 0% false negatives on every tracked path and every tracked ancestor dir.
            for path in &folded {
                assert!(
                    path_bloom.might_contain(path),
                    "false negative for tracked path {:?} (ignorecase={ignorecase})",
                    String::from_utf8_lossy(path)
                );
                for (offset, &byte) in path.iter().enumerate() {
                    if byte == b'/' {
                        assert!(
                            dir_bloom.might_contain(&path[..offset]),
                            "false negative for tracked dir {:?} (ignorecase={ignorecase})",
                            String::from_utf8_lossy(&path[..offset])
                        );
                    }
                }
            }

            // 2. Exact parity with sorted binary search + low false-positive rate
            //    on thousands of disjoint untracked paths and directories.
            let mut untracked_path_fps = 0usize;
            let mut untracked_dir_fps = 0usize;
            let probe_count = 3000usize;
            for i in 0..probe_count {
                let probe = format!("untracked_{}/item_{i:05}.tmp", i % 50).into_bytes();
                let key = fold_key(&probe, ignorecase);
                let exact = folded
                    .binary_search_by(|p| p.as_slice().cmp(key.as_ref()))
                    .is_ok();
                assert!(!exact);
                if path_bloom.might_contain(key.as_ref()) {
                    untracked_path_fps += 1;
                }
                let dir_probe = format!("untracked_dir_{i:05}").into_bytes();
                let dir_key = fold_key(&dir_probe, ignorecase);
                let mut prefix = dir_key.to_vec();
                prefix.push(b'/');
                let start = folded.partition_point(|p| p.as_slice() < prefix.as_slice());
                let exact_dir = folded
                    .get(start)
                    .is_some_and(|candidate| candidate.starts_with(&prefix));
                assert!(!exact_dir);
                if dir_bloom.might_contain(dir_key.as_ref()) {
                    untracked_dir_fps += 1;
                }
            }
            // Theoretical FPR for 2 probes at >=10 bits/item is ~3.3%; allow < 10%
            // headroom for hash variance across sizes.
            assert!(
                untracked_path_fps * 10 < probe_count,
                "path Bloom FPR too high: {untracked_path_fps}/{probe_count}"
            );
            assert!(
                untracked_dir_fps * 10 < probe_count,
                "dir Bloom FPR too high: {untracked_dir_fps}/{probe_count}"
            );
        }

        // Empty Bloom filter never returns true.
        let empty = PathBloom::with_capacity(0);
        assert!(!empty.might_contain(b"anything"));
    }
}
