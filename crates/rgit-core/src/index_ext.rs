//! Clean-room codecs for optional index extensions described in Git's public
//! `index-format` documentation: the split-index `link` extension with its
//! `sharedindex.<oid>` base file, and the untracked-cache `UNTR` extension.
//!
//! Both extensions are encoded with network-order 64-bit EWAH bitmaps and the
//! index v4 variable-width integers.

use rgit_kernel::oid::{HashKind, Oid};

use crate::Error;
use crate::inspection::{Stat, StoredEntry, store_corrupt};

pub mod policy;

/// Name prefix of the shared base index next to `index`.
pub(crate) const SHARED_PREFIX: &[u8] = b"sharedindex.";
/// The sanity limit applied to shared index files, matching the index limit.
pub(crate) const SHARED_LIMIT: u64 = 128 * 1024 * 1024;

const RUN_MASK: u64 = (1 << 32) - 1;
const MAX_LITERALS: usize = (1 << 31) - 1;

fn corrupt(message: &'static str) -> Error {
    store_corrupt(message)
}

fn take<'a>(input: &mut &'a [u8], length: usize) -> Result<&'a [u8], Error> {
    let (bytes, tail) = input
        .split_at_checked(length)
        .ok_or_else(|| corrupt("truncated index extension"))?;
    *input = tail;
    Ok(bytes)
}

fn take_u32(input: &mut &[u8]) -> Result<u32, Error> {
    let bytes = take(input, 4)?;
    Ok(u32::from_be_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]))
}

fn take_u64(input: &mut &[u8]) -> Result<u64, Error> {
    let bytes = take(input, 8)?;
    let mut word = [0; 8];
    word.copy_from_slice(bytes);
    Ok(u64::from_be_bytes(word))
}

fn take_cstr<'a>(input: &mut &'a [u8]) -> Result<&'a [u8], Error> {
    let end = input
        .iter()
        .position(|&byte| byte == 0)
        .ok_or_else(|| corrupt("unterminated index extension string"))?;
    let value = take(input, end)?;
    take(input, 1)?;
    Ok(value)
}

/// Index v4 offset-style variable-width integer.
pub(crate) fn read_varint(input: &mut &[u8]) -> Result<usize, Error> {
    let mut byte = take(input, 1)?[0];
    let mut value = usize::from(byte & 127);
    while byte & 128 != 0 {
        byte = take(input, 1)?[0];
        value = value
            .checked_add(1)
            .and_then(|v| v.checked_mul(128))
            .and_then(|v| v.checked_add(usize::from(byte & 127)))
            .ok_or_else(|| corrupt("index varint overflow"))?;
    }
    Ok(value)
}

pub(crate) fn write_varint(mut value: usize, bytes: &mut Vec<u8>) {
    let mut encoded = [0; usize::BITS.div_ceil(7) as usize];
    let mut position = encoded.len() - 1;
    encoded[position] = (value & 127) as u8;
    while value >= 128 {
        value = (value >> 7) - 1;
        position -= 1;
        encoded[position] = (value & 127) as u8 | 128;
    }
    bytes.extend_from_slice(&encoded[position..]);
}

/// Encode a strictly ascending set of bit positions as Git writes index
/// bitmaps: the bit size is one past the highest set bit, full words of ones
/// or zeros become runs, and the trailing word records the last run word.
pub(crate) fn ewah_encode(set: &[usize], out: &mut Vec<u8>) -> Result<(), Error> {
    let bits = set.last().map_or(0, |&bit| bit + 1);
    let size = u32::try_from(bits).map_err(|_| corrupt("bitmap too large"))?;
    let mut plain = vec![0u64; bits.div_ceil(64)];
    for &bit in set {
        plain[bit / 64] |= 1 << (bit % 64);
    }
    let mut words = vec![0u64];
    let mut marker = 0usize;
    let mut cursor = 0;
    while cursor < plain.len() {
        let start = cursor;
        let run_word = plain[cursor];
        if matches!(run_word, 0 | u64::MAX) {
            while plain.get(cursor) == Some(&run_word) && cursor - start < RUN_MASK as usize {
                cursor += 1;
            }
        }
        let run = cursor - start;
        let literal_start = cursor;
        while plain
            .get(cursor)
            .is_some_and(|word| !matches!(*word, 0 | u64::MAX))
            && cursor - literal_start < MAX_LITERALS
        {
            cursor += 1;
        }
        words[marker] = u64::from(run != 0 && run_word == u64::MAX)
            | ((run as u64) << 1)
            | (((cursor - literal_start) as u64) << 33);
        words.extend_from_slice(&plain[literal_start..cursor]);
        if cursor < plain.len() {
            marker = words.len();
            words.push(0);
        }
    }
    out.extend_from_slice(&size.to_be_bytes());
    let count = u32::try_from(words.len()).map_err(|_| corrupt("bitmap too large"))?;
    out.extend_from_slice(&count.to_be_bytes());
    for word in words {
        out.extend_from_slice(&word.to_be_bytes());
    }
    let marker = u32::try_from(marker).map_err(|_| corrupt("bitmap too large"))?;
    out.extend_from_slice(&marker.to_be_bytes());
    Ok(())
}

/// Decode one EWAH bitmap into ascending set positions. Bits beyond the
/// declared size, sizes above `limit`, an inconsistent final run-word
/// position and truncated words are all refused.
pub(crate) fn ewah_decode(input: &mut &[u8], limit: usize) -> Result<Vec<usize>, Error> {
    let bits = take_u32(input)? as usize;
    let count = take_u32(input)? as usize;
    if bits > limit || count == 0 || count > input.len() / 8 {
        return Err(corrupt("index bitmap dimensions"));
    }
    let mut words = Vec::with_capacity(count);
    for _ in 0..count {
        words.push(take_u64(input)?);
    }
    let marker = take_u32(input)? as usize;
    let capacity = bits.div_ceil(64);
    let mut set = Vec::new();
    let mut cursor = 0usize;
    let mut offset = 0usize;
    let mut last = 0usize;
    while offset < words.len() {
        last = offset;
        let rlw = words[offset];
        let run = ((rlw >> 1) & RUN_MASK) as usize;
        let literals = (rlw >> 33) as usize;
        if cursor
            .checked_add(run)
            .and_then(|end| end.checked_add(literals))
            .is_none_or(|end| end > capacity)
            || offset + literals >= words.len()
        {
            return Err(corrupt("index bitmap run length"));
        }
        if rlw & 1 != 0 && run != 0 {
            let end = (cursor + run) * 64;
            if end > bits {
                return Err(corrupt("index bitmap exceeds its size"));
            }
            set.extend(cursor * 64..end);
        }
        cursor += run;
        for literal in &words[offset + 1..offset + 1 + literals] {
            for bit in 0..64 {
                if literal >> bit & 1 != 0 {
                    let position = cursor * 64 + bit;
                    if position >= bits {
                        return Err(corrupt("index bitmap exceeds its size"));
                    }
                    set.push(position);
                }
            }
            cursor += 1;
        }
        offset += 1 + literals;
    }
    if last != marker {
        return Err(corrupt("index bitmap run-word position"));
    }
    Ok(set)
}

/// The split-index `link` extension.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Link {
    pub base: Oid,
    pub delete: Vec<usize>,
    pub replace: Vec<usize>,
}

impl Link {
    pub(crate) fn decode(mut data: &[u8], hash: HashKind) -> Result<Self, Error> {
        let base = Oid::from_bytes(hash, take(&mut data, hash.byte_len())?)
            .map_err(|_| corrupt("split index base"))?;
        let (delete, replace) = if data.is_empty() {
            (Vec::new(), Vec::new())
        } else {
            let delete = ewah_decode(&mut data, u32::MAX as usize)?;
            let replace = ewah_decode(&mut data, u32::MAX as usize)?;
            (delete, replace)
        };
        if !data.is_empty() {
            return Err(corrupt("trailing split index link data"));
        }
        Ok(Self {
            base,
            delete,
            replace,
        })
    }

    pub(crate) fn encode(&self, out: &mut Vec<u8>) -> Result<(), Error> {
        out.extend_from_slice(self.base.as_bytes());
        ewah_encode(&self.delete, out)?;
        ewah_encode(&self.replace, out)
    }

    pub(crate) fn has_base(&self) -> bool {
        self.base.as_bytes().iter().any(|&byte| byte != 0)
    }
}

fn same_entry(left: &StoredEntry, right: &StoredEntry) -> bool {
    left.path == right.path
        && left.id == right.id
        && left.mode == right.mode
        && left.stage == right.stage
        && left.assume_valid == right.assume_valid
        && left.skip_worktree == right.skip_worktree
        && left.intent_to_add == right.intent_to_add
        && left.stat == right.stat
}

/// Combine the entries of a split index with its shared base: replace the
/// marked base entries in order, drop deleted ones, then add the remaining
/// main-index entries. The result is checked for order by the caller.
pub(crate) fn merge(
    main: Vec<StoredEntry>,
    link: &Link,
    shared: Vec<StoredEntry>,
) -> Result<Vec<StoredEntry>, Error> {
    let limit = shared.len();
    if link
        .delete
        .iter()
        .chain(&link.replace)
        .any(|&bit| bit >= limit)
        || link.replace.len() > main.len()
    {
        return Err(corrupt("split index bitmap exceeds its shared index"));
    }
    let mut deleted = vec![false; limit];
    for &bit in &link.delete {
        deleted[bit] = true;
    }
    let mut rows: Vec<Option<StoredEntry>> = shared.into_iter().map(Some).collect();
    let mut main = main.into_iter();
    for &bit in &link.replace {
        let Some(mut replacement) = main.next() else {
            return Err(corrupt("split index replacement count"));
        };
        let Some(original) = rows[bit].as_ref() else {
            return Err(corrupt("split index replacement"));
        };
        if deleted[bit] {
            return Err(corrupt("split index entry both replaced and deleted"));
        }
        if replacement.path.is_empty() {
            replacement.path = original.path.clone();
        } else if replacement.path != original.path {
            return Err(corrupt("split index replacement renames its entry"));
        }
        rows[bit] = Some(replacement);
    }
    let mut entries: Vec<StoredEntry> = rows
        .into_iter()
        .zip(deleted)
        .filter_map(|(row, deleted)| (!deleted).then_some(row).flatten())
        .collect();
    for added in main {
        if added.path.is_empty() {
            return Err(corrupt("split index entry without a name"));
        }
        entries.push(added);
    }
    entries.sort_by(|a, b| (&a.path, a.stage).cmp(&(&b.path, b.stage)));
    Ok(entries)
}

/// Main-index rows and the `link` extension that describe `entries`
/// against `shared`. Replacements keep Git's empty-name form.
pub(crate) fn split(
    entries: &[StoredEntry],
    base: Oid,
    shared: &[StoredEntry],
) -> (Vec<StoredEntry>, Link) {
    let mut link = Link {
        base,
        delete: Vec::new(),
        replace: Vec::new(),
    };
    let mut replaced = Vec::new();
    let mut added = Vec::new();
    let (mut left, mut right) = (0, 0);
    while left < shared.len() || right < entries.len() {
        let order = match (shared.get(left), entries.get(right)) {
            (Some(old), Some(new)) => (&old.path, old.stage).cmp(&(&new.path, new.stage)),
            (Some(_), None) => std::cmp::Ordering::Less,
            (None, _) => std::cmp::Ordering::Greater,
        };
        match order {
            std::cmp::Ordering::Less => {
                link.delete.push(left);
                left += 1;
            }
            std::cmp::Ordering::Greater => {
                added.push(entries[right].clone());
                right += 1;
            }
            std::cmp::Ordering::Equal => {
                if !same_entry(&shared[left], &entries[right]) {
                    let mut row = entries[right].clone();
                    row.path.clear();
                    replaced.push(row);
                    link.replace.push(left);
                }
                left += 1;
                right += 1;
            }
        }
    }
    replaced.extend(added);
    (replaced, link)
}

/// Encode index rows without path or order validation, for the main file of
/// a split index whose replacements carry empty names.
pub(crate) fn encode_rows(
    rows: &[StoredEntry],
    version: u8,
    extensions: &[(&[u8; 4], &[u8])],
    hash: HashKind,
) -> Result<Vec<u8>, Error> {
    let extended = rows
        .iter()
        .any(|row| row.skip_worktree || row.intent_to_add);
    let version = if version == 2 && extended { 3 } else { version };
    let mut bytes = b"DIRC".to_vec();
    bytes.extend_from_slice(&u32::from(version).to_be_bytes());
    let count = u32::try_from(rows.len()).map_err(|_| corrupt("index too large"))?;
    bytes.extend_from_slice(&count.to_be_bytes());
    let mut previous: &[u8] = b"";
    for row in rows {
        if row.id.oid().kind() != hash || row.stage > 3 {
            return Err(corrupt("index entry"));
        }
        let start = bytes.len();
        let stat: Stat = row.stat;
        for word in [
            stat.ctime.secs,
            stat.ctime.nsecs,
            stat.mtime.secs,
            stat.mtime.nsecs,
            stat.dev,
            stat.ino,
            row.mode,
            stat.uid,
            stat.gid,
            stat.size,
        ] {
            bytes.extend_from_slice(&word.to_be_bytes());
        }
        bytes.extend_from_slice(row.id.oid().as_bytes());
        let extra = row.skip_worktree || row.intent_to_add;
        let mut flags = row.path.len().min(0x0fff) as u16 | u16::from(row.stage) << 12;
        if row.assume_valid {
            flags |= 0x8000;
        }
        if extra {
            flags |= 0x4000;
        }
        bytes.extend_from_slice(&flags.to_be_bytes());
        if extra {
            let extended =
                (u16::from(row.skip_worktree) * 0x4000) | (u16::from(row.intent_to_add) * 0x2000);
            bytes.extend_from_slice(&extended.to_be_bytes());
        }
        if version == 4 {
            let common = previous
                .iter()
                .zip(&row.path)
                .take_while(|(a, b)| a == b)
                .count();
            write_varint(previous.len() - common, &mut bytes);
            bytes.extend_from_slice(&row.path[common..]);
            bytes.push(0);
            previous = &row.path;
        } else {
            bytes.extend_from_slice(&row.path);
            bytes.resize(bytes.len() + 8 - (bytes.len() - start) % 8, 0);
        }
    }
    for (signature, data) in extensions {
        bytes.extend_from_slice(*signature);
        let size = u32::try_from(data.len()).map_err(|_| corrupt("index extension too large"))?;
        bytes.extend_from_slice(&size.to_be_bytes());
        bytes.extend_from_slice(data);
    }
    let checksum = crate::inspection::hash_bytes(hash, &bytes)?;
    bytes.extend_from_slice(checksum.as_slice());
    Ok(bytes)
}

/// One framed index extension: its signature and payload.
pub(crate) type Extension<'a> = ([u8; 4], &'a [u8]);

/// Iterate `(signature, data)` over the extension area of an index body.
pub(crate) fn extensions(mut area: &[u8]) -> Result<Vec<Extension<'_>>, Error> {
    let mut found = Vec::new();
    while !area.is_empty() {
        let signature: [u8; 4] = take(&mut area, 4)?
            .try_into()
            .map_err(|_| corrupt("index extension signature"))?;
        let size = take_u32(&mut area)? as usize;
        found.push((signature, take(&mut area, size)?));
    }
    Ok(found)
}

pub(crate) const STAT_LEN: usize = 36;

/// One directory block of the untracked cache.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct UntrackedDir {
    pub name: Vec<u8>,
    pub untracked: Vec<Vec<u8>>,
    pub dirs: Vec<UntrackedDir>,
    pub valid: bool,
    pub check_only: bool,
    /// The directory's stat data; Git stores it exactly for valid blocks.
    pub stat: [u8; STAT_LEN],
    /// The per-directory exclude file's object name, when recorded.
    pub exclude: Option<Vec<u8>>,
}

/// The `UNTR` untracked-cache extension.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct UntrackedCache {
    /// The NUL-terminated environment strings, stored verbatim.
    pub idents: Vec<u8>,
    pub info_exclude_stat: [u8; STAT_LEN],
    pub excludes_file_stat: [u8; STAT_LEN],
    pub dir_flags: u32,
    pub info_exclude: Vec<u8>,
    pub excludes_file: Vec<u8>,
    pub exclude_per_dir: Vec<u8>,
    pub root: Option<UntrackedDir>,
}

/// The directory flags Git records for `status`'s default untracked scan.
pub(crate) const DEFAULT_DIR_FLAGS: u32 = 6;

/// `uname` system names by target; Git records the running kernel's name.
pub(crate) const SYSTEM_NAME: &str = if cfg!(target_os = "macos") {
    "Darwin"
} else if cfg!(target_os = "linux") {
    "Linux"
} else if cfg!(target_os = "freebsd") {
    "FreeBSD"
} else if cfg!(windows) {
    "Windows"
} else {
    "unknown"
};

pub(crate) fn untracked_ident(worktree: &[u8]) -> Vec<u8> {
    let mut ident = b"Location ".to_vec();
    ident.extend_from_slice(worktree);
    ident.extend_from_slice(b", system ");
    ident.extend_from_slice(SYSTEM_NAME.as_bytes());
    ident.push(0);
    ident
}

impl UntrackedCache {
    /// An empty cache, as `update-index --untracked-cache` creates it.
    pub(crate) fn fresh(worktree: &[u8], hash: HashKind) -> Self {
        Self {
            idents: untracked_ident(worktree),
            info_exclude_stat: [0; STAT_LEN],
            excludes_file_stat: [0; STAT_LEN],
            dir_flags: DEFAULT_DIR_FLAGS,
            info_exclude: vec![0; hash.byte_len()],
            excludes_file: vec![0; hash.byte_len()],
            exclude_per_dir: b".gitignore".to_vec(),
            root: None,
        }
    }

    pub(crate) fn decode(mut data: &[u8], hash: HashKind) -> Result<Self, Error> {
        let input = &mut data;
        let ident_len = read_varint(input)?;
        let idents = take(input, ident_len)?.to_vec();
        if idents.last().is_some_and(|&byte| byte != 0) {
            return Err(corrupt("untracked cache environment"));
        }
        let stat = |input: &mut &[u8]| -> Result<[u8; STAT_LEN], Error> {
            take(input, STAT_LEN)?
                .try_into()
                .map_err(|_| corrupt("untracked cache stat"))
        };
        let info_exclude_stat = stat(input)?;
        let excludes_file_stat = stat(input)?;
        let dir_flags = take_u32(input)?;
        let info_exclude = take(input, hash.byte_len())?.to_vec();
        let excludes_file = take(input, hash.byte_len())?.to_vec();
        let exclude_per_dir = take_cstr(input)?.to_vec();
        let count = read_varint(input)?;
        let mut cache = Self {
            idents,
            info_exclude_stat,
            excludes_file_stat,
            dir_flags,
            info_exclude,
            excludes_file,
            exclude_per_dir,
            root: None,
        };
        if count == 0 {
            return if input.is_empty() {
                Ok(cache)
            } else {
                Err(corrupt("trailing untracked cache data"))
            };
        }
        // Each block needs at least three bytes, which bounds the count.
        if count > input.len() / 3 {
            return Err(corrupt("untracked cache directory count"));
        }
        let mut seen = 0usize;
        let root = read_dir_block(input, count, &mut seen, 0)?;
        if seen != count {
            return Err(corrupt("untracked cache directory count"));
        }
        let valid = ewah_decode(input, count)?;
        let check_only = ewah_decode(input, count)?;
        let hashed = ewah_decode(input, count)?;
        let mut flags = vec![(false, false, [0; STAT_LEN], None); count];
        for &bit in &valid {
            flags[bit].0 = true;
        }
        for &bit in &check_only {
            flags[bit].1 = true;
        }
        for &bit in &valid {
            flags[bit].2 = stat(input)?;
        }
        for &bit in &hashed {
            flags[bit].3 = Some(take(input, hash.byte_len())?.to_vec());
        }
        let mut root = root;
        let mut position = 0;
        assign(&mut root, &mut position, &mut flags);
        if take(input, 1)? != [0] || !input.is_empty() {
            return Err(corrupt("untracked cache terminator"));
        }
        cache.root = Some(root);
        Ok(cache)
    }

    pub(crate) fn encode(&self) -> Result<Vec<u8>, Error> {
        let mut out = Vec::new();
        write_varint(self.idents.len(), &mut out);
        out.extend_from_slice(&self.idents);
        out.extend_from_slice(&self.info_exclude_stat);
        out.extend_from_slice(&self.excludes_file_stat);
        out.extend_from_slice(&self.dir_flags.to_be_bytes());
        out.extend_from_slice(&self.info_exclude);
        out.extend_from_slice(&self.excludes_file);
        out.extend_from_slice(&self.exclude_per_dir);
        out.push(0);
        let Some(root) = &self.root else {
            write_varint(0, &mut out);
            return Ok(out);
        };
        let mut blocks = Vec::new();
        flatten(root, &mut blocks);
        write_varint(blocks.len(), &mut out);
        for block in &blocks {
            write_varint(block.untracked.len(), &mut out);
            write_varint(block.dirs.len(), &mut out);
            out.extend_from_slice(&block.name);
            out.push(0);
            for name in &block.untracked {
                out.extend_from_slice(name);
                out.push(0);
            }
        }
        let positions = |select: &dyn Fn(&UntrackedDir) -> bool| -> Vec<usize> {
            blocks
                .iter()
                .enumerate()
                .filter(|(_, block)| select(block))
                .map(|(position, _)| position)
                .collect()
        };
        ewah_encode(&positions(&|block| block.valid), &mut out)?;
        ewah_encode(&positions(&|block| block.check_only), &mut out)?;
        ewah_encode(&positions(&|block| block.exclude.is_some()), &mut out)?;
        for block in blocks.iter().filter(|block| block.valid) {
            out.extend_from_slice(&block.stat);
        }
        for block in &blocks {
            if let Some(exclude) = &block.exclude {
                out.extend_from_slice(exclude);
            }
        }
        out.push(0);
        Ok(out)
    }

    /// Mark every cached directory from the root to `path`'s parent as
    /// needing a fresh scan, because the tracked set under it changed.
    pub(crate) fn invalidate(&mut self, path: &[u8]) {
        let Some(mut dir) = self.root.as_mut() else {
            return;
        };
        let mut components = path.split(|&byte| byte == b'/').peekable();
        loop {
            dir.valid = false;
            dir.untracked.clear();
            dir.stat = [0; STAT_LEN];
            let Some(component) = components.next() else {
                return;
            };
            if components.peek().is_none() {
                return;
            }
            match dir.dirs.iter_mut().find(|child| child.name == component) {
                Some(child) => dir = child,
                None => return,
            }
        }
    }
}

fn read_dir_block(
    input: &mut &[u8],
    total: usize,
    seen: &mut usize,
    depth: usize,
) -> Result<UntrackedDir, Error> {
    // Directory nesting is bounded by the number of blocks, and paths by
    // Git's own limits; refuse absurd depth before recursing.
    if depth > 4096 {
        return Err(corrupt("untracked cache depth"));
    }
    *seen += 1;
    if *seen > total {
        return Err(corrupt("untracked cache directory count"));
    }
    let untracked_count = read_varint(input)?;
    let dir_count = read_varint(input)?;
    if untracked_count > input.len() || dir_count > total {
        return Err(corrupt("untracked cache directory block"));
    }
    let name = take_cstr(input)?.to_vec();
    let mut untracked = Vec::with_capacity(untracked_count);
    for _ in 0..untracked_count {
        untracked.push(take_cstr(input)?.to_vec());
    }
    let mut dirs = Vec::with_capacity(dir_count.min(64));
    for _ in 0..dir_count {
        dirs.push(read_dir_block(input, total, seen, depth + 1)?);
    }
    Ok(UntrackedDir {
        name,
        untracked,
        dirs,
        valid: false,
        check_only: false,
        stat: [0; STAT_LEN],
        exclude: None,
    })
}

fn flatten<'a>(dir: &'a UntrackedDir, out: &mut Vec<&'a UntrackedDir>) {
    out.push(dir);
    for child in &dir.dirs {
        flatten(child, out);
    }
}

type BlockFlags = (bool, bool, [u8; STAT_LEN], Option<Vec<u8>>);

fn assign(dir: &mut UntrackedDir, position: &mut usize, flags: &mut [BlockFlags]) {
    if let Some((valid, check_only, stat, exclude)) = flags.get_mut(*position) {
        dir.valid = *valid;
        dir.check_only = *check_only;
        dir.stat = *stat;
        dir.exclude = exclude.take();
    }
    *position += 1;
    for child in &mut dir.dirs {
        assign(child, position, flags);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ObjectId;

    fn unhex(text: &str) -> Vec<u8> {
        (0..text.len())
            .step_by(2)
            .map(|at| u8::from_str_radix(&text[at..at + 2], 16).unwrap_or(0))
            .collect()
    }

    // Bytes C Git 2.56 wrote for `update-index --split-index` followed by
    // replacements and deletions in a 300-entry index.
    const GIT_LINK: &str = "ea7a6f710aa7b011604ae46d54c76de954f60e8d000000c9000000040000000200000002000000100000000000000002000000020000000000000100000000020000012300000005000000000000000300000002000000020000000000c000000000000200000002000000040000000000000003";

    #[test]
    fn link_bitmaps_round_trip_git_bytes() -> Result<(), Error> {
        let bytes = unhex(GIT_LINK);
        let link = Link::decode(&bytes, HashKind::Sha1)?;
        assert_eq!(link.delete, [100, 200]);
        let mut expected: Vec<usize> = (0..64).collect();
        expected.extend([150, 151, 290]);
        assert_eq!(link.replace, expected);
        let mut encoded = Vec::new();
        link.encode(&mut encoded)?;
        assert_eq!(encoded, bytes);
        // An empty bitmap is one zero run word, exactly as Git writes it.
        let mut empty = Vec::new();
        ewah_encode(&[], &mut empty)?;
        assert_eq!(
            empty,
            unhex("000000000000000100000000000000000000000000"[..40].as_ref())
        );
        Ok(())
    }

    #[test]
    fn ewah_rejects_malformed_bitmaps() -> Result<(), Error> {
        for set in [
            &[][..],
            &[0],
            &[63],
            &[64],
            &[0, 1, 2, 3],
            &[5, 700, 701, 9000],
        ] {
            let mut bytes = Vec::new();
            ewah_encode(set, &mut bytes)?;
            assert_eq!(ewah_decode(&mut bytes.as_slice(), usize::MAX)?, set);
            for end in 0..bytes.len() {
                assert!(
                    ewah_decode(&mut &bytes[..end], usize::MAX).is_err(),
                    "{set:?} {end}"
                );
            }
            if let Some(&last) = set.last() {
                assert!(ewah_decode(&mut bytes.as_slice(), last).is_err());
                // A bit beyond the declared size is corruption.
                let mut grown = bytes.clone();
                grown[..4].copy_from_slice(&(last as u32).to_be_bytes());
                assert!(ewah_decode(&mut grown.as_slice(), usize::MAX).is_err());
            }
        }
        let mut wrong_marker = Vec::new();
        ewah_encode(&[1, 200], &mut wrong_marker)?;
        let end = wrong_marker.len();
        wrong_marker[end - 4..].copy_from_slice(&7u32.to_be_bytes());
        assert!(ewah_decode(&mut wrong_marker.as_slice(), usize::MAX).is_err());
        Ok(())
    }

    fn oid(byte: u8) -> Oid {
        match Oid::from_bytes(HashKind::Sha1, &[byte; 20]) {
            Ok(oid) => oid,
            Err(error) => panic!("{error:?}"),
        }
    }

    fn row(path: &str, byte: u8, size: u32) -> StoredEntry {
        StoredEntry {
            path: path.as_bytes().to_vec(),
            id: ObjectId::from(oid(byte)),
            mode: 0o100644,
            stage: 0,
            assume_valid: false,
            skip_worktree: false,
            intent_to_add: false,
            stat: Stat {
                size,
                ..Stat::default()
            },
        }
    }

    fn names(rows: &[StoredEntry]) -> Vec<(Vec<u8>, u32)> {
        rows.iter()
            .map(|row| (row.path.clone(), row.stat.size))
            .collect()
    }

    #[test]
    fn split_and_merge_are_inverse() -> Result<(), Error> {
        let shared: Vec<_> = ["a", "b", "c", "d"].iter().map(|p| row(p, 1, 1)).collect();
        let next = vec![
            row("a", 1, 1),
            row("b", 2, 9),
            row("bb", 3, 3),
            row("d", 1, 1),
            row("e", 4, 4),
        ];
        let base = oid(7);
        let (main, link) = split(&next, base, &shared);
        assert_eq!(link.delete, [2]);
        assert_eq!(link.replace, [1]);
        assert!(main[0].path.is_empty(), "replacements use Git's empty name");
        let merged = merge(main, &link, shared.clone())?;
        assert_eq!(names(&merged), names(&next));

        // A replacement that renames, a bit past the base, and an entry that
        // is both replaced and deleted are corruption.
        let renamed = Link {
            base,
            delete: vec![],
            replace: vec![0],
        };
        assert!(merge(vec![row("z", 1, 1)], &renamed, shared.clone()).is_err());
        let beyond = Link {
            base,
            delete: vec![4],
            replace: vec![],
        };
        assert!(merge(vec![], &beyond, shared.clone()).is_err());
        let both = Link {
            base,
            delete: vec![0],
            replace: vec![0],
        };
        assert!(merge(vec![row("", 1, 1)], &both, shared.clone()).is_err());
        let unnamed = Link {
            base,
            delete: vec![],
            replace: vec![],
        };
        assert!(merge(vec![row("", 1, 1)], &unnamed, shared).is_err());
        Ok(())
    }

    // A populated cache C Git wrote for a worktree with untracked `loose`,
    // `t/untr` and `u/v/w`, all directories valid and `u`, `u/v` check-only.
    const GIT_UNTR: &str = "80154c6f636174696f6e202f707269766174652f746d702f636c617564652d3530312f2d55736572732d68756e746861726f2d2d7077726167656e742d776f726b74726565732d6d7868776c6b6b302d726769742f33623666393631342d343662312d343566372d626162362d3732613133623165343434362f736372617463687061642f75312c2073797374656d2044617277696e006b1af3e72b2b5ff66b1af3e72b2b5ff6010000103430def0000001f500000000000000f069ffc38019fbb4bf689604482d73e26401000010001557b4000001f5000000140000007f00000006cc30ca8b9b10bb92f8e5c96ee94348c6c4ac93e6380645f934a76b32b6ef632a02ddac70ca34450f2e67697469676e6f726500050202006c6f6f736500752f0001017400756e7472000000730001017500762f0001007600770000000005000000020000000200000000000000000000001f000000000000000500000002000000020000000000000000000000180000000000000000000000010000000000000000000000006b1af3ed2fcfb79a6b1af3ed2fcfb79a010000103430deed000001f500000000000000e06b1af3ed2fce2d656b1af3ed2fce2d65010000103430df11000001f500000000000000806b1af3e72b7a50146b1af3e72b7a5014010000103430df12000001f500000000000000606b1af3ed2fc75e8c6b1af3ed2fc75e8c0100001034310769000001f500000000000000606b1af3ed2fcbe2f86b1af3ed2fcbe2f8010000103431076a000001f5000000000000006000";

    #[test]
    fn untracked_cache_round_trips_git_bytes_and_invalidates() -> Result<(), Error> {
        let bytes = unhex(GIT_UNTR);
        let mut cache = UntrackedCache::decode(&bytes, HashKind::Sha1)?;
        assert_eq!(cache.encode()?, bytes);
        let root = cache.root.as_ref().ok_or_else(|| corrupt("root"))?;
        assert_eq!(root.untracked, [b"loose".to_vec(), b"u/".to_vec()]);
        assert_eq!(root.dirs.len(), 2);
        assert!(root.valid && !root.check_only && root.dirs[1].check_only);
        for end in 0..bytes.len() {
            assert!(
                UntrackedCache::decode(&bytes[..end], HashKind::Sha1).is_err(),
                "{end}"
            );
        }

        cache.invalidate(b"t/s/new");
        let root = cache.root.as_ref().ok_or_else(|| corrupt("root"))?;
        assert!(!root.valid && root.untracked.is_empty());
        assert!(!root.dirs[0].valid && root.dirs[0].untracked.is_empty());
        assert!(!root.dirs[0].dirs[0].valid);
        assert!(root.dirs[1].valid, "unrelated directories stay cached");
        let reencoded = cache.encode()?;
        assert_eq!(UntrackedCache::decode(&reencoded, HashKind::Sha1)?, cache);

        let fresh = UntrackedCache::fresh(b"/w", HashKind::Sha256);
        let encoded = fresh.encode()?;
        assert_eq!(
            encoded.len(),
            1 + untracked_ident(b"/w").len() + 72 + 4 + 64 + 11 + 1
        );
        assert_eq!(UntrackedCache::decode(&encoded, HashKind::Sha256)?, fresh);
        Ok(())
    }
}
