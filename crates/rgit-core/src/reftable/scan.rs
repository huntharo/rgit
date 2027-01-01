//! Read references without decoding a table's logs, object map or index.
//! [`file::decode`](super::file::decode) remains the complete decoder for
//! updates, compaction and verification.
use std::borrow::Cow;
use std::cell::{OnceCell, RefCell};
use std::cmp::Ordering;
use std::collections::{BTreeSet, HashMap};
use std::fs::File;
use std::ops::Range;
use std::sync::Arc;

use rgit_kernel::{
    oid::Oid,
    reftable::{BlockKind, Header, MAX_BLOCK_SIZE, Sections, block_header, read_u24, read_varint},
};

use super::RefValue;
use super::{
    Anchor, DIR, Error, FormatError, Hash, LIST, Stack, read, reload_after, validate_stack,
};
use crate::store::{HashKind, refs::is_per_worktree};

std::thread_local! {
    static IO: std::cell::Cell<ScanIo> = const { std::cell::Cell::new(ScanIo { reads: 0, bytes: 0, opens: 0 }) };
    static VISITS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// Per-thread I/O on anchored reftable handles, excluding the manifest.
#[derive(Clone, Copy, Debug, Default)]
#[doc(hidden)]
pub struct ScanIo {
    pub reads: usize,
    pub bytes: usize,
    pub opens: usize,
}

#[doc(hidden)]
pub fn take_scan_io() -> ScanIo {
    IO.take()
}

/// Number of physical ref/log records examined by scans, seeks and
/// preimage validation on this thread since the previous sample.
#[doc(hidden)]
pub fn take_record_visits() -> usize {
    VISITS.replace(0)
}

/// One consistent list of tables, oldest first.
pub(crate) struct RefTables {
    pub(super) common: Vec<RefTable>,
    /// The private stack of a linked worktree. It owns `HEAD` and the
    /// per-worktree namespaces, and the common stack owns everything else.
    local: Option<Vec<RefTable>>,
}

// Per immutable file, bounded even when a table advertises huge blocks.
// Ordinary 4 KiB indexes and recently visited leaves share the same cache.
#[derive(Default)]
struct BlockCache {
    entries: Vec<(usize, BlockKind, Arc<Vec<u8>>)>,
    next: usize,
    lookups: usize,
}

impl BlockCache {
    fn insert(&mut self, offset: usize, kind: BlockKind, block: &Arc<Vec<u8>>) {
        const SLOTS: usize = 8;
        if block.capacity() > 16 * 1024 {
            return;
        }
        let entry = (offset, kind, Arc::clone(block));
        if self.entries.len() < SLOTS {
            self.entries.push(entry);
        } else {
            self.entries[self.next] = entry;
            self.next = (self.next + 1) % SLOTS;
        }
    }
}

struct LazyRefFile {
    file: RefCell<File>,
    cache: RefCell<BlockCache>,
    ref_end: usize,
    sections: Sections,
    loaded: OnceCell<(Vec<u8>, Vec<Span>)>,
}

pub(super) struct RefTable {
    pub(super) name: Vec<u8>,
    pub(super) bytes: Vec<u8>,
    pub(super) header: Header,
    file_len: u64,
    file_id: Option<crate::fsx::FileId>,
    blocks: Vec<Span>,
    lazy: Option<LazyRefFile>,
}

type IndexedBlock = (Arc<Vec<u8>>, Span);

struct Span {
    /// Record bytes, after the block header.
    records: Range<usize>,
    /// Block start, which restart offsets are relative to.
    start: usize,
    /// Restart offsets, without the trailing count.
    restarts: Range<usize>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Found {
    Deletion,
    Direct(Oid, Option<Oid>),
    Symbolic(Vec<u8>),
}

impl Found {
    pub(crate) fn into_ref_value(self) -> RefValue {
        match self {
            Self::Deletion => RefValue::Deletion,
            Self::Direct(oid, None) => RefValue::Direct(oid.as_bytes().to_vec()),
            Self::Direct(oid, Some(peeled)) => {
                RefValue::Peeled(oid.as_bytes().to_vec(), peeled.as_bytes().to_vec())
            }
            Self::Symbolic(target) => RefValue::Symbolic(target),
        }
    }
}

/// Live references in name order. Names share one buffer.
#[derive(Default)]
pub(crate) struct RefRows {
    names: Vec<u8>,
    rows: Vec<(Range<usize>, Found)>,
}

impl RefRows {
    pub(crate) fn len(&self) -> usize {
        self.rows.len()
    }

    pub(crate) fn iter(&self) -> impl Iterator<Item = (&[u8], &Found)> {
        self.rows
            .iter()
            .map(|(name, value)| (&self.names[name.clone()], value))
    }

    fn reserve(&mut self, rows: usize, name_bytes: usize) {
        self.rows.reserve(rows);
        self.names.reserve(name_bytes);
    }

    fn push(&mut self, name: &[u8], value: Found) {
        let start = self.names.len();
        self.names.extend_from_slice(name);
        self.rows.push((start..self.names.len(), value));
    }

    fn retain(&mut self, mut keep: impl FnMut(&[u8], &Found) -> bool) {
        let names = &self.names;
        self.rows
            .retain(|(range, value)| keep(&names[range.clone()], value));
    }

    fn merge_sorted(older: &Self, newer: &Self, drop_deletions: bool) -> Self {
        let cap_rows = if drop_deletions {
            older.rows.len().max(newer.rows.len())
        } else {
            older.rows.len() + newer.rows.len()
        };
        let mut out = Self {
            names: Vec::with_capacity(older.names.len().max(newer.names.len())),
            rows: Vec::with_capacity(cap_rows),
        };
        let (mut i, mut j) = (0usize, 0usize);
        while i < older.rows.len() && j < newer.rows.len() {
            let (or, ov) = &older.rows[i];
            let (nr, nv) = &newer.rows[j];
            let oname = &older.names[or.clone()];
            let nname = &newer.names[nr.clone()];
            match oname.cmp(nname) {
                Ordering::Less => {
                    if !drop_deletions || *ov != Found::Deletion {
                        out.push(oname, ov.clone());
                    }
                    i += 1;
                }
                Ordering::Greater => {
                    if !drop_deletions || *nv != Found::Deletion {
                        out.push(nname, nv.clone());
                    }
                    j += 1;
                }
                Ordering::Equal => {
                    if !drop_deletions || *nv != Found::Deletion {
                        out.push(nname, nv.clone());
                    }
                    i += 1;
                    j += 1;
                }
            }
        }
        for (r, v) in &older.rows[i..] {
            if !drop_deletions || *v != Found::Deletion {
                out.push(&older.names[r.clone()], v.clone());
            }
        }
        for (r, v) in &newer.rows[j..] {
            if !drop_deletions || *v != Found::Deletion {
                out.push(&newer.names[r.clone()], v.clone());
            }
        }
        out
    }
}

// Keep ordinary prefix-compressed keys on the stack. Spill once for
// long names, including log keys with their binary update suffix.
struct KeyBuf {
    inline: [u8; 128],
    len: usize,
    spill: Vec<u8>,
}

impl Default for KeyBuf {
    fn default() -> Self {
        Self {
            inline: [0; 128],
            len: 0,
            spill: Vec::new(),
        }
    }
}

impl std::ops::Deref for KeyBuf {
    type Target = [u8];
    fn deref(&self) -> &[u8] {
        self.bytes()
    }
}

impl KeyBuf {
    fn bytes(&self) -> &[u8] {
        if self.spill.is_empty() {
            &self.inline[..self.len]
        } else {
            &self.spill
        }
    }

    fn clear(&mut self) {
        self.len = 0;
        self.spill.clear();
    }

    fn set(&mut self, shared: usize, suffix: &[u8]) {
        let len = shared + suffix.len();
        if self.spill.is_empty() {
            if len <= self.inline.len() {
                self.inline[shared..len].copy_from_slice(suffix);
                self.len = len;
                return;
            }
            self.spill.extend_from_slice(&self.inline[..shared]);
        }
        self.len = 0;
        self.spill.truncate(shared);
        self.spill.extend_from_slice(suffix);
    }
}

struct Cursor<'a>(&'a [u8]);

impl<'a> Cursor<'a> {
    #[inline(always)]
    fn varint(&mut self) -> Result<u64, FormatError> {
        if let Some(&first) = self.0.first()
            && first < 0x80
        {
            self.0 = &self.0[1..];
            return Ok(u64::from(first));
        }
        let (value, used) = read_varint(self.0)?;
        self.0 = &self.0[used..];
        Ok(value)
    }

    #[inline(always)]
    fn take(&mut self, count: usize) -> Result<&'a [u8], FormatError> {
        let (head, tail) = self
            .0
            .split_at_checked(count)
            .ok_or(FormatError::Truncated)?;
        self.0 = tail;
        Ok(head)
    }

    #[inline(always)]
    fn sized(&mut self) -> Result<&'a [u8], FormatError> {
        let count = usize::try_from(self.varint()?).map_err(|_| FormatError::Overflow)?;
        self.take(count)
    }
}

#[inline(always)]
fn memchr_zero(bytes: &[u8]) -> bool {
    bstr::ByteSlice::find_byte(bytes, 0).is_some()
}

#[inline(always)]
fn decode_oid_exact(kind: HashKind, raw: &[u8]) -> Result<Oid, FormatError> {
    match kind {
        HashKind::Sha1 => Ok(Oid::Sha1(raw.try_into().map_err(|_| FormatError::Value)?)),
        HashKind::Sha256 => Ok(Oid::Sha256(raw.try_into().map_err(|_| FormatError::Value)?)),
    }
}

/// Allocation-free per record. Mirror the kernel block decoder's restart,
/// key order, update range and value checks, including across block edges.
pub(super) fn validate_records(
    raw: &[u8],
    header: Header,
    prelude: usize,
    log: bool,
    key: &mut Vec<u8>,
    names: &BTreeSet<&[u8]>,
    keys: &mut super::file::LogKeys,
) -> Result<(), FormatError> {
    let first = prelude + 4;
    let end = raw.len().checked_sub(2).ok_or(FormatError::Restart)?;
    let count = usize::from(u16::from_be_bytes([raw[end], raw[end + 1]]));
    let records = end
        .checked_sub(3 * count)
        .filter(|&n| n > first)
        .ok_or(FormatError::Restart)?;
    let mut restarts = raw[records..end]
        .as_chunks::<3>()
        .0
        .iter()
        .map(|&b| read_u24(b))
        .peekable();
    if restarts.peek() != Some(&first) {
        return Err(FormatError::Restart);
    }
    // Log names are ordered within a block. Seek once and merge the
    // requested names with this block, including repeated log updates.
    let mut requested = None;
    let mut input = Cursor(&raw[first..records]);
    while !input.0.is_empty() {
        VISITS.set(VISITS.get().saturating_add(1));
        let at = records - input.0.len();
        let shared = usize::try_from(input.varint()?).map_err(|_| FormatError::Overflow)?;
        if let Some(&restart) = restarts.peek() {
            if restart < at || (restart == at && shared != 0) {
                return Err(FormatError::Restart);
            }
            if restart == at {
                restarts.next();
            }
        }
        let packed = input.varint()?;
        let len = usize::try_from(packed >> 3).map_err(|_| FormatError::Overflow)?;
        let suffix = input.take(len)?;
        let tail = key.get(shared..).ok_or(FormatError::Key)?;
        if !key.is_empty() && tail >= suffix {
            return Err(FormatError::Order);
        }
        if shared.saturating_add(len) > MAX_BLOCK_SIZE {
            return Err(FormatError::Key);
        }
        key.truncate(shared);
        key.extend_from_slice(suffix);
        let tag = packed & 7;
        if log {
            let (name, update) = super::split_log_key(key)?;
            if update > header.max {
                return Err(FormatError::UpdateRange);
            }
            let cursor = requested.get_or_insert_with(|| {
                names
                    .range::<[u8], _>((std::ops::Bound::Included(name), std::ops::Bound::Unbounded))
                    .peekable()
            });
            while cursor.next_if(|candidate| **candidate < name).is_some() {}
            if cursor.peek().is_some_and(|candidate| **candidate == name) {
                keys.insert(key.clone(), tag != 0);
            }
            match tag {
                0 => (),
                1 => {
                    input.take(2 * header.hash.width())?;
                    input.sized()?;
                    input.sized()?;
                    input.varint()?;
                    input.take(2)?;
                    input.sized()?;
                }
                _ => return Err(FormatError::Value),
            }
        } else {
            if key.is_empty() || suffix.contains(&0) {
                return Err(FormatError::Key);
            }
            if input.varint()? > header.max - header.min {
                return Err(FormatError::UpdateRange);
            }
            match tag {
                0..=2 => {
                    input.take(tag as usize * header.hash.width())?;
                }
                3 => {
                    let target = input.sized()?;
                    if target.is_empty() || target.contains(&0) {
                        return Err(FormatError::Key);
                    }
                }
                _ => return Err(FormatError::Value),
            }
        }
    }
    if restarts.next().is_some() {
        return Err(FormatError::Restart);
    }
    Ok(())
}

impl RefTable {
    /// Check the footer and frame each reference block.
    fn open(name: Vec<u8>, bytes: Vec<u8>, hash: Hash) -> Result<Self, Error> {
        let (header, sections, end) = Sections::decode(&bytes)?;
        if header.hash != hash {
            return Err(FormatError::Hash.into());
        }
        let header_size = header.version.header_size();
        let mut blocks = Vec::new();
        let mut start = 0;
        while start < end && end != header_size {
            let prelude = if start == 0 { header_size } else { 0 };
            let head = bytes[..end]
                .get(start + prelude..)
                .ok_or(FormatError::Truncated)?;
            let (kind, length) = block_header(head)?;
            if kind != BlockKind::Ref {
                break;
            }
            #[cfg(test)]
            super::BLOCK_READS.set(super::BLOCK_READS.get() + 1);
            let next = start + length;
            if length < prelude + 9 || (header.block_size != 0 && length > header.block_size) {
                return Err(FormatError::BlockLength.into());
            }
            if next > end {
                return Err(FormatError::Truncated.into());
            }
            let count = usize::from(u16::from_be_bytes([bytes[next - 2], bytes[next - 1]]));
            let first = start + prelude + 4;
            let table = next
                .checked_sub(2 + 3 * count)
                .filter(|&table| count > 0 && table > first)
                .ok_or(FormatError::Restart)?;
            blocks.push(Span {
                records: first..table,
                start,
                restarts: table..next - 2,
            });
            start = next;
            if next < end && bytes[next] == 0 {
                if header.block_size == 0 {
                    return Err(FormatError::Position.into());
                }
                let aligned = next.next_multiple_of(header.block_size);
                if aligned == next
                    || aligned > end
                    || bytes[next..aligned].iter().any(|&byte| byte != 0)
                {
                    return Err(FormatError::Position.into());
                }
                start = aligned;
            }
        }
        // Unaligned blocks cannot be found without an index.
        if header.block_size == 0 && blocks.len() > 1 && sections.ref_index == 0
            || [sections.objects, sections.logs]
                .iter()
                .any(|&at| at != 0 && at < start as u64)
        {
            return Err(FormatError::Position.into());
        }
        let file_len = bytes.len() as u64;
        Ok(Self {
            name,
            bytes,
            header,
            file_len,
            file_id: None,
            blocks,
            lazy: None,
        })
    }

    /// Open a table for read-only ref queries. For tables larger than 32 KiB,
    /// read only the header and footer upfront so point lookups can follow
    /// `ref_index` via positional reads and scans read only the ref section
    /// (skipping object and log blocks).
    fn open_read_only(dir: &Anchor, name: &[u8], hash: Hash) -> Result<Self, Error> {
        IO.update(|mut counts| {
            counts.opens += 1;
            counts
        });
        let (mut file, meta) = match super::retry_io(|| dir.open_read(name)) {
            Ok(pair) => pair,
            Err(error) if super::missing(&error) => return Err(Error::MissingTable(name.to_vec())),
            Err(error) => return Err(error.into()),
        };
        let len = usize::try_from(meta.len).map_err(|_| FormatError::Truncated)?;
        if len <= 32 * 1024 {
            let mut bytes = Vec::with_capacity(len);
            std::io::Read::read_to_end(&mut file, &mut bytes).map_err(crate::Error::from)?;
            let mut table = Self::open(name.to_vec(), bytes, hash)?;
            table.file_id = Some(meta.id);
            return Ok(table);
        }
        let (header, sections, end) = Self::read_layout(&mut file, len, hash)?;
        let header_size = header.version.header_size();
        let Sections {
            ref_index,
            objects,
            logs,
            log_index,
            ..
        } = sections;
        let mut ref_end = end;
        for pos in [ref_index, objects, logs, log_index] {
            if pos != 0 {
                ref_end = ref_end.min(pos as usize);
            }
        }
        if end > header_size {
            let first_kind = Self::peek_block_kind(&mut file, header, 0, end)?;
            if first_kind != BlockKind::Ref {
                ref_end = header_size;
            }
        }
        Ok(Self {
            name: name.to_vec(),
            bytes: Vec::new(),
            header,
            file_len: meta.len,
            file_id: Some(meta.id),
            blocks: Vec::new(),
            lazy: Some(LazyRefFile {
                file: RefCell::new(file),
                cache: RefCell::default(),
                ref_end,
                sections,
                loaded: OnceCell::new(),
            }),
        })
    }

    pub(super) fn read_layout(
        file: &mut File,
        len: usize,
        hash: Hash,
    ) -> Result<(Header, Sections, usize), Error> {
        let mut head = [0u8; 28];
        let head_len = len.min(head.len());
        read_exact_at(file, &mut head[..head_len], 0).map_err(|e| Error::Filesystem(e.into()))?;
        let header = Header::decode(&head[..head_len])?;
        if header.hash != hash {
            return Err(FormatError::Hash.into());
        }
        let header_size = header.version.header_size();
        let footer_size = header.version.footer_size();
        let end = len.checked_sub(footer_size).ok_or(FormatError::Truncated)?;
        if end < header_size {
            return Err(FormatError::Truncated.into());
        }
        let mut footer = [0u8; 92];
        read_exact_at(file, &mut footer[..footer_size], end as u64)
            .map_err(|e| Error::Filesystem(e.into()))?;
        let (fields, crc) = footer[..footer_size].split_at(footer_size - 4);
        if fields[..header_size] != head[..header_size] || crc32_bytes(fields).to_be_bytes() != crc
        {
            return Err(FormatError::Checksum.into());
        }
        let u64_at = |off: usize| -> u64 {
            u64::from_be_bytes([
                fields[off],
                fields[off + 1],
                fields[off + 2],
                fields[off + 3],
                fields[off + 4],
                fields[off + 5],
                fields[off + 6],
                fields[off + 7],
            ])
        };
        let ref_index = u64_at(header_size);
        let obj_raw = u64_at(header_size + 8);
        let objects = obj_raw >> 5;
        let object_id_len = (obj_raw & 31) as u8;
        let object_index = u64_at(header_size + 16);
        let logs = u64_at(header_size + 24);
        let log_index = u64_at(header_size + 32);
        let sections = Sections {
            ref_index,
            objects,
            object_id_len,
            object_index,
            logs,
            log_index,
        };
        // Validate section monotonicity and bounds identically to Sections::decode.
        let mut previous = 0u64;
        for pos in [ref_index, objects, object_index, logs, log_index] {
            if pos != 0 {
                let offset = usize::try_from(pos).map_err(|_| FormatError::Position)?;
                if pos <= previous || offset < header_size || offset >= end {
                    return Err(FormatError::Position.into());
                }
                previous = pos;
            }
        }
        // Reuse the kernel's object-prefix rules, including the legal
        // nonzero width in a tombstone-only footer.
        sections.encode(header)?;
        Ok((header, sections, end))
    }

    fn loaded_refs(&self) -> Result<(&[u8], &[Span]), FormatError> {
        let Some(lazy) = &self.lazy else {
            return Ok((&self.bytes, &self.blocks));
        };
        if let Some((bytes, blocks)) = lazy.loaded.get() {
            return Ok((bytes.as_slice(), blocks.as_slice()));
        }
        let mut bytes = vec![0u8; lazy.ref_end];
        read_exact_at(&mut lazy.file.borrow_mut(), &mut bytes, 0)
            .map_err(|_| FormatError::Truncated)?;
        let blocks = frame_ref_blocks(&bytes, self.header, lazy.sections, lazy.ref_end)?;
        let _ = lazy.loaded.set((bytes, blocks));
        let (bytes, blocks) = lazy.loaded.get().ok_or(FormatError::Truncated)?;
        Ok((bytes.as_slice(), blocks.as_slice()))
    }

    pub(super) fn file_len(&self) -> u64 {
        self.file_len
    }

    pub(super) fn full_bytes(&self) -> Result<Cow<'_, [u8]>, Error> {
        let Some(lazy) = &self.lazy else {
            return Ok(Cow::Borrowed(&self.bytes));
        };
        let len = usize::try_from(self.file_len).map_err(|_| FormatError::Truncated)?;
        let mut bytes = vec![0u8; len];
        read_exact_at(&mut lazy.file.borrow_mut(), &mut bytes, 0)
            .map_err(|e| Error::Filesystem(e.into()))?;
        Ok(Cow::Owned(bytes))
    }

    /// Peek the block kind at `offset` (accounting for the file header at 0).
    fn peek_block_kind(
        file: &mut File,
        header: Header,
        offset: usize,
        limit: usize,
    ) -> Result<BlockKind, FormatError> {
        let prelude = if offset == 0 {
            header.version.header_size()
        } else {
            0
        };
        if offset.checked_add(prelude + 4).is_none_or(|e| e > limit) {
            return Err(FormatError::Truncated);
        }
        let mut head = [0u8; 4];
        read_exact_at(file, &mut head, (offset + prelude) as u64)
            .map_err(|_| FormatError::Truncated)?;
        Ok(block_header(&head)?.0)
    }

    /// Walk multi-level `ref_index` blocks to find the byte offset of the first
    /// `Ref` block whose last key is `>= target`, or `None` if `target` is past
    /// all keys. Never mistakes lower-level index blocks for leaf `Ref` blocks.
    fn seek_indexed_ref_block_offset(
        &self,
        lazy: &LazyRefFile,
        target: &[u8],
    ) -> Result<Option<usize>, FormatError> {
        let mut pos = lazy.sections.ref_index as usize;
        let file_end = usize::try_from(self.file_len)
            .map_err(|_| FormatError::Truncated)?
            .checked_sub(self.header.version.footer_size())
            .ok_or(FormatError::Truncated)?;
        let limit = (lazy.sections.objects != 0)
            .then_some(lazy.sections.objects as usize)
            .or_else(|| (lazy.sections.logs != 0).then_some(lazy.sections.logs as usize))
            .map_or(file_end, |v| v.min(file_end));
        let mut prev_pos = usize::MAX;
        for _ in 0..16 {
            if pos >= prev_pos || pos >= limit {
                return Err(FormatError::Position);
            }
            if Self::peek_block_kind(&mut lazy.file.borrow_mut(), self.header, pos, limit)?
                == BlockKind::Ref
            {
                return Ok(Some(pos));
            }
            prev_pos = pos;
            let (kind, buf, prelude) = Self::read_block_at(lazy, self.header, pos, limit)?;
            if kind != BlockKind::Index {
                return Err(FormatError::BlockType);
            }
            let count = usize::from(u16::from_be_bytes([buf[buf.len() - 2], buf[buf.len() - 1]]));
            let first = prelude + 4;
            let table = buf
                .len()
                .checked_sub(2 + 3 * count)
                .filter(|&table| count > 0 && table > first)
                .ok_or(FormatError::Restart)?;
            let span = Span {
                records: first..table,
                start: 0,
                restarts: table..buf.len() - 2,
            };
            match find_index_child(&buf, &span, target)? {
                Some(child) => {
                    pos = usize::try_from(child).map_err(|_| FormatError::Position)?;
                }
                None => return Ok(None),
            }
        }
        Err(FormatError::Position)
    }

    /// Walk multi-level `log_index` blocks to find the byte offset of the first
    /// `Log` block whose last key is `>= target`, or `None` if `target` is past
    /// all log keys.
    fn seek_indexed_log_block_offset(
        &self,
        lazy: &LazyRefFile,
        target: &[u8],
        file_end: usize,
        image: Option<(usize, &[u8])>,
    ) -> Result<Option<usize>, FormatError> {
        let peek = |pos: usize| {
            if let Some((start, bytes)) = image {
                let prelude = if pos == 0 {
                    self.header.version.header_size()
                } else {
                    0
                };
                let offset = pos.checked_sub(start).ok_or(FormatError::Position)?;
                return block_header(bytes.get(offset + prelude..).ok_or(FormatError::Position)?)
                    .map(|b| b.0);
            }
            Self::peek_block_kind(&mut lazy.file.borrow_mut(), self.header, pos, file_end)
        };
        let mut pos = lazy.sections.log_index as usize;
        let mut prev_pos = usize::MAX;
        for _ in 0..32 {
            if pos >= prev_pos || pos >= file_end {
                return Err(FormatError::Position);
            }
            let kind = peek(pos)?;
            if kind == BlockKind::Log {
                return Ok(Some(pos));
            }
            if kind != BlockKind::Index {
                return Err(FormatError::BlockType);
            }
            prev_pos = pos;
            let cached;
            let buf = if let Some((start, bytes)) = image {
                let tail = &bytes[pos - start..];
                let (_, length) = block_header(tail)?;
                if length < 9 || (self.header.block_size != 0 && length > self.header.block_size) {
                    return Err(FormatError::BlockLength);
                }
                tail.get(..length).ok_or(FormatError::Truncated)?
            } else {
                cached = Self::read_block_at(lazy, self.header, pos, file_end)?.1;
                cached.as_slice()
            };
            let count = usize::from(u16::from_be_bytes([buf[buf.len() - 2], buf[buf.len() - 1]]));
            let first = 4;
            let table = buf
                .len()
                .checked_sub(2 + 3 * count)
                .filter(|&table| count > 0 && table > first)
                .ok_or(FormatError::Restart)?;
            let span = Span {
                records: first..table,
                start: 0,
                restarts: table..buf.len() - 2,
            };
            match find_index_child(buf, &span, target)? {
                Some(child) => {
                    pos = usize::try_from(child).map_err(|_| FormatError::Position)?;
                }
                None => {
                    // Git may split the top index level across adjacent blocks.
                    let mut next = pos + buf.len();
                    if self.header.block_size != 0 && next < file_end {
                        let aligned = pos
                            + buf.len().div_ceil(self.header.block_size) * self.header.block_size;
                        if aligned <= file_end {
                            let mut pad = [0u8; 1];
                            if let Some((start, bytes)) = image {
                                pad[0] = bytes[next - start];
                            } else {
                                read_exact_at(&mut lazy.file.borrow_mut(), &mut pad, next as u64)
                                    .map_err(|_| FormatError::Truncated)?;
                            }
                            if pad[0] == 0 {
                                next = aligned;
                            }
                        }
                    }
                    if next < file_end && peek(next) == Ok(BlockKind::Index) {
                        prev_pos = usize::MAX;
                        pos = next;
                        continue;
                    }
                    return Ok(None);
                }
            }
        }
        Err(FormatError::Position)
    }

    /// Collect live/tombstone log keys for `names` in this layer.
    /// Small (eagerly loaded) tables run full preimage validation; large lazy
    /// tables seek directly via `log_index` (or scan only the log section) so
    /// single-ref updates/deletes stay O(log N).
    fn find_log_keys(&self, names: &BTreeSet<&[u8]>) -> Result<super::file::LogKeys, Error> {
        let Some(lazy) = &self.lazy else {
            return super::file::validate(&self.bytes, names);
        };
        let mut keys = super::file::LogKeys::new();
        if names.is_empty() {
            return Ok(keys);
        }
        let header_size = self.header.version.header_size();
        let file_end = usize::try_from(self.file_len)
            .map_err(|_| FormatError::Truncated)?
            .checked_sub(self.header.version.footer_size())
            .ok_or(FormatError::Truncated)?;
        if file_end <= header_size {
            return Ok(keys);
        }
        let log_start = if lazy.sections.logs != 0 {
            usize::try_from(lazy.sections.logs).map_err(|_| FormatError::Position)?
        } else {
            let mut file = lazy.file.borrow_mut();
            if Self::peek_block_kind(&mut file, self.header, 0, file_end)? != BlockKind::Log {
                return Ok(keys);
            }
            0
        };
        let log_limit = if lazy.sections.log_index != 0 {
            usize::try_from(lazy.sections.log_index).map_err(|_| FormatError::Position)?
        } else {
            file_end
        };
        if log_start >= log_limit || log_limit > file_end {
            return Err(FormatError::Position.into());
        }
        let mut inflater = super::file::LogInflater::default();
        if lazy.sections.log_index != 0 {
            // For large batches, locate blocks in one in-memory image instead
            // of inflating every unrelated log or seeking per requested key.
            let mut image = Vec::new();
            if names.len() > 64 && file_end - log_start <= 16 * 1024 * 1024 {
                image.resize(file_end - log_start, 0);
                read_exact_at(&mut lazy.file.borrow_mut(), &mut image, log_start as u64)
                    .map_err(|e| Error::Filesystem(e.into()))?;
            }
            let image = (!image.is_empty()).then_some((log_start, image.as_slice()));
            let mut visited: HashMap<usize, (usize, Vec<u8>)> = HashMap::new();
            let mut target = Vec::new();
            let mut covered = None;
            for &name in names {
                // Validation collects all requested keys in a block. Only
                // its last name may have more history in the next block.
                if let Some((_, last)) = covered.and_then(|pos| visited.get(&pos))
                    && name < super::split_log_key(last)?.0
                {
                    continue;
                }
                target.clear();
                target.extend_from_slice(name);
                target.push(0);
                let Some(mut pos) =
                    self.seek_indexed_log_block_offset(lazy, &target, file_end, image)?
                else {
                    continue;
                };
                while pos < log_limit {
                    if let Some((next_pos, last_key)) = visited.get(&pos) {
                        if last_key.starts_with(&target) {
                            pos = *next_pos;
                            continue;
                        }
                        break;
                    }
                    let Some((next_pos, last_key)) = self.scan_lazy_log_block(
                        lazy,
                        pos,
                        log_limit,
                        names,
                        &mut keys,
                        &mut inflater,
                        image,
                    )?
                    else {
                        break;
                    };
                    let cont = last_key.starts_with(&target);
                    visited.insert(pos, (next_pos, last_key));
                    covered = Some(pos);
                    if cont {
                        pos = next_pos;
                    } else {
                        break;
                    }
                }
            }
            return Ok(keys);
        }
        // Unindexed log section: read only the log section bytes
        // and stop as soon as the first non-Log block (e.g. leaf log_index) appears.
        let mut raw_logs = vec![0u8; log_limit - log_start];
        read_exact_at(&mut lazy.file.borrow_mut(), &mut raw_logs, log_start as u64)
            .map_err(|e| Error::Filesystem(e.into()))?;
        let mut off = 0usize;
        let mut prev_key = Vec::new();
        while off < raw_logs.len() {
            let prelude = if log_start + off == 0 { header_size } else { 0 };
            let leader = off + prelude;
            let head = raw_logs
                .get(leader..leader + 4)
                .ok_or(FormatError::Truncated)?;
            let (kind, length) = block_header(head)?;
            if kind != BlockKind::Log {
                break;
            }
            if length < prelude + 9 {
                return Err(FormatError::BlockLength.into());
            }
            let (inflated, consumed) =
                inflater.inflate(&raw_logs[off..leader + 4], &raw_logs[leader + 4..], length)?;
            validate_records(
                inflated,
                self.header,
                prelude,
                true,
                &mut prev_key,
                names,
                &mut keys,
            )?;
            off = leader + 4 + consumed;
        }
        Ok(keys)
    }

    #[allow(clippy::too_many_arguments)]
    fn scan_lazy_log_block(
        &self,
        lazy: &LazyRefFile,
        pos: usize,
        log_limit: usize,
        names: &BTreeSet<&[u8]>,
        keys: &mut super::file::LogKeys,
        inflater: &mut super::file::LogInflater,
        image: Option<(usize, &[u8])>,
    ) -> Result<Option<(usize, Vec<u8>)>, Error> {
        let mut file = lazy.file.borrow_mut();
        let prelude = if pos == 0 {
            self.header.version.header_size()
        } else {
            0
        };
        let leader = pos + prelude;
        if leader.checked_add(4).is_none_or(|e| e > log_limit) {
            return Err(FormatError::Truncated.into());
        }
        let mut prefix_buf = [0u8; 32];
        let prefix = if let Some((start, bytes)) = image {
            let off = pos.checked_sub(start).ok_or(FormatError::Position)?;
            &bytes[off..off + prelude + 4]
        } else {
            read_exact_at(&mut file, &mut prefix_buf[..prelude + 4], pos as u64)
                .map_err(|e| Error::Filesystem(e.into()))?;
            &prefix_buf[..prelude + 4]
        };
        let head = &prefix[prelude..prelude + 4];
        let (kind, length) = block_header(head)?;
        if kind != BlockKind::Log {
            return Ok(None);
        }
        if length < prelude + 9 {
            return Err(FormatError::BlockLength.into());
        }
        let avail = log_limit - (leader + 4);
        let (inflated, consumed) = if let Some((start, bytes)) = image {
            inflater.inflate(
                prefix,
                &bytes[leader + 4 - start..log_limit - start],
                length,
            )?
        } else {
            let initial = length.saturating_add(256).min(avail);
            let mut comp = vec![0u8; initial];
            read_exact_at(&mut file, &mut comp, (leader + 4) as u64)
                .map_err(|e| Error::Filesystem(e.into()))?;
            match inflater.inflate(prefix, &comp, length) {
                Ok(ok) => ok,
                Err(_) if initial < avail => {
                    comp.resize(avail, 0);
                    read_exact_at(
                        &mut file,
                        &mut comp[initial..],
                        (leader + 4 + initial) as u64,
                    )
                    .map_err(|e| Error::Filesystem(e.into()))?;
                    inflater.inflate(prefix, &comp, length)?
                }
                Err(err) => return Err(err),
            }
        };
        let mut last_key = Vec::new();
        validate_records(
            inflated,
            self.header,
            prelude,
            true,
            &mut last_key,
            names,
            keys,
        )?;
        Ok(Some((leader + 4 + consumed, last_key)))
    }

    /// Read a single block (index or ref) at `offset` via positional read.
    fn read_block_at(
        lazy: &LazyRefFile,
        header: Header,
        offset: usize,
        limit: usize,
    ) -> Result<(BlockKind, Arc<Vec<u8>>, usize), FormatError> {
        let prelude = if offset == 0 {
            header.version.header_size()
        } else {
            0
        };
        let available = limit.checked_sub(offset).ok_or(FormatError::Position)?;
        let need = prelude + 4;
        if available < need {
            return Err(FormatError::Truncated);
        }
        let mut cache = lazy.cache.borrow_mut();
        if let Some((_, kind, bytes)) = cache.entries.iter().find(|entry| entry.0 == offset) {
            if bytes.len() > available {
                return Err(FormatError::BlockLength);
            }
            return Ok((*kind, Arc::clone(bytes), prelude));
        }
        // One positional read normally includes both the header and the body.
        // Unaligned or unusually large blocks can require one more read.
        let initial = header.block_size.clamp(4096, 16 * 1024).min(available);
        let mut buf = vec![0u8; initial];
        let mut file = lazy.file.borrow_mut();
        read_exact_at(&mut file, &mut buf, offset as u64).map_err(|_| FormatError::Truncated)?;
        let (kind, length) = block_header(&buf[prelude..need])?;
        if length < prelude + 9
            || (header.block_size != 0 && length > header.block_size)
            || length > available
        {
            return Err(FormatError::BlockLength);
        }
        buf.resize(length, 0);
        if length > initial {
            read_exact_at(&mut file, &mut buf[initial..], (offset + initial) as u64)
                .map_err(|_| FormatError::Truncated)?;
        }
        let buf = Arc::new(buf);
        cache.insert(offset, kind, &buf);
        Ok((kind, buf, prelude))
    }

    // Promote only after sustained point queries. A short prefix scan or
    // a few point lookups must never pull in a very large reference section.
    fn indexed_lookup(&self) -> Option<&LazyRefFile> {
        let lazy = self.lazy.as_ref()?;
        if lazy.loaded.get().is_some() || lazy.sections.ref_index == 0 {
            return None;
        }
        let mut cache = lazy.cache.borrow_mut();
        cache.lookups = cache.lookups.saturating_add(1);
        (cache.lookups <= 12 || lazy.ref_end > 16 * 1024 * 1024).then_some(lazy)
    }

    /// Walk `ref_index` blocks to find the single `Ref` block that could hold `target`
    /// (the first block whose last key is `>= target`), or `None` if `target` is
    /// greater than every key in this table.
    fn seek_indexed_ref_block(
        &self,
        lazy: &LazyRefFile,
        target: &[u8],
    ) -> Result<Option<IndexedBlock>, FormatError> {
        let mut pos = lazy.sections.ref_index as usize;
        let limit = lazy
            .sections
            .objects
            .checked_sub(0)
            .filter(|&v| v != 0)
            .or_else(|| (lazy.sections.logs != 0).then_some(lazy.sections.logs))
            .map_or(usize::MAX, |v| v as usize);
        let file_end = self.file_len as usize - self.header.version.footer_size();
        let limit = limit.min(file_end);
        let mut prev_pos = usize::MAX;
        for _ in 0..16 {
            if pos >= prev_pos || pos >= limit {
                return Err(FormatError::Position);
            }
            prev_pos = pos;
            let (kind, buf, prelude) = Self::read_block_at(lazy, self.header, pos, limit)?;
            let count = usize::from(u16::from_be_bytes([buf[buf.len() - 2], buf[buf.len() - 1]]));
            let first = prelude + 4;
            let table = buf
                .len()
                .checked_sub(2 + 3 * count)
                .filter(|&table| count > 0 && table > first)
                .ok_or(FormatError::Restart)?;
            let span = Span {
                records: first..table,
                start: 0,
                restarts: table..buf.len() - 2,
            };
            match kind {
                BlockKind::Ref => {
                    return Ok(Some((buf, span)));
                }
                BlockKind::Index => {
                    let next = find_index_child(&buf, &span, target)?;
                    match next {
                        Some(child) => {
                            pos = usize::try_from(child).map_err(|_| FormatError::Position)?
                        }
                        None => return Ok(None),
                    }
                }
                _ => return Err(FormatError::BlockType),
            }
        }
        Err(FormatError::Position)
    }

    /// The first key of a block is stored whole.
    fn first_key<'b>(bytes: &'b [u8], block: &Span) -> Result<&'b [u8], FormatError> {
        let mut input = Cursor(&bytes[block.records.clone()]);
        if input.varint()? != 0 {
            return Err(FormatError::Restart);
        }
        let length = usize::try_from(input.varint()? >> 3).map_err(|_| FormatError::Overflow)?;
        input.take(length)
    }

    /// Return the record byte offset and whole key for restart `index`.
    fn restart_key<'b>(
        bytes: &'b [u8],
        block: &Span,
        index: usize,
    ) -> Result<(usize, &'b [u8]), FormatError> {
        let off = block.restarts.start + index * 3;
        let at = block.start + read_u24([bytes[off], bytes[off + 1], bytes[off + 2]]);
        if at < block.records.start || at >= block.records.end {
            return Err(FormatError::Restart);
        }
        let mut input = Cursor(&bytes[at..block.records.end]);
        if input.varint()? != 0 {
            return Err(FormatError::Restart);
        }
        let length = usize::try_from(input.varint()? >> 3).map_err(|_| FormatError::Overflow)?;
        Ok((at, input.take(length)?))
    }

    /// The last block whose first key is not above `key`.
    fn block_for(bytes: &[u8], blocks: &[Span], key: &[u8]) -> Result<usize, FormatError> {
        let (mut low, mut high) = (0, blocks.len());
        while low < high {
            let middle = low + (high - low) / 2;
            if Self::first_key(bytes, &blocks[middle])? <= key {
                low = middle + 1;
            } else {
                high = middle;
            }
        }
        Ok(low.saturating_sub(1))
    }

    /// Append matching rows in key order.
    /// Returns whether any deletion tombstone was appended.
    fn collect(&self, from: &[u8], out: &mut RefRows) -> Result<bool, FormatError> {
        if !from.is_empty()
            && let Some(lazy) = &self.lazy
            && lazy.loaded.get().is_none()
            && lazy.sections.ref_index != 0
            && !self.has_prefix(from)?
        {
            return Ok(false);
        }
        let (bytes, blocks) = self.loaded_refs()?;
        if blocks.is_empty() {
            return Ok(false);
        }
        let kind = match self.header.hash {
            Hash::Sha1 => HashKind::Sha1,
            Hash::Sha256 => HashKind::Sha256,
        };
        let oid = |raw: &[u8]| Oid::from_bytes(kind, raw).map_err(|_| FormatError::Value);
        let width = kind.byte_len();
        let mut key: Vec<u8> = Vec::with_capacity(64);
        let start_block = if from.is_empty() {
            0
        } else {
            Self::block_for(bytes, blocks, from)?
        };
        if from.is_empty() && out.rows.is_empty() {
            let est_rows = (bytes.len() / (width + 12)).min(1_000_000);
            out.reserve(est_rows, bytes.len() / 2);
        }
        let mut had_deletion = false;
        for (block_idx, block) in blocks[start_block..].iter().enumerate() {
            let restart_chunks = bytes[block.restarts.clone()].as_chunks::<3>().0;
            if restart_chunks.first().map(|&at| block.start + read_u24(at))
                != Some(block.records.start)
            {
                return Err(FormatError::Restart);
            }
            let start_restart = if block_idx == 0 && !from.is_empty() && restart_chunks.len() > 1 {
                let (mut low, mut high) = (0usize, restart_chunks.len());
                while low < high {
                    let mid = low + (high - low) / 2;
                    let (_, rkey) = Self::restart_key(bytes, block, mid)?;
                    if rkey <= from {
                        low = mid + 1;
                    } else {
                        high = mid;
                    }
                }
                low.saturating_sub(1)
            } else {
                0
            };
            let start_offset = if start_restart == 0 {
                block.records.start
            } else {
                Self::restart_key(bytes, block, start_restart)?.0
            };
            let mut r_idx = start_restart;
            let mut next_restart = restart_chunks
                .get(r_idx)
                .map_or(usize::MAX, |&at| block.start + read_u24(at));
            let mut input = Cursor(&bytes[start_offset..block.records.end]);
            let mut first = true;
            if start_restart > 0 {
                key.clear();
            }
            let mut block_visits = 0usize;
            while !input.0.is_empty() {
                block_visits += 1;
                let at = block.records.end - input.0.len();
                let shared = usize::try_from(input.varint()?).map_err(|_| FormatError::Overflow)?;
                if next_restart != usize::MAX {
                    if next_restart < at || (next_restart == at && shared != 0) {
                        VISITS.set(VISITS.get().saturating_add(block_visits));
                        return Err(FormatError::Restart);
                    }
                    if next_restart == at {
                        r_idx += 1;
                        next_restart = restart_chunks
                            .get(r_idx)
                            .map_or(usize::MAX, |&at| block.start + read_u24(at));
                    }
                }
                let packed = input.varint()?;
                let length = usize::try_from(packed >> 3).map_err(|_| FormatError::Overflow)?;
                let suffix = input.take(length)?;
                if shared > if first { 0 } else { key.len() }
                    || shared.saturating_add(length) > MAX_BLOCK_SIZE
                {
                    VISITS.set(VISITS.get().saturating_add(block_visits));
                    return Err(FormatError::Key);
                }
                let tail = key.get(shared..).ok_or(FormatError::Key)?;
                if !key.is_empty() && tail >= suffix {
                    VISITS.set(VISITS.get().saturating_add(block_visits));
                    return Err(FormatError::Order);
                }
                key.truncate(shared);
                key.extend_from_slice(suffix);
                if key.is_empty() || suffix.contains(&0) {
                    VISITS.set(VISITS.get().saturating_add(block_visits));
                    return Err(FormatError::Key);
                }
                first = false;
                let update = self
                    .header
                    .min
                    .checked_add(input.varint()?)
                    .ok_or(FormatError::UpdateRange)?;
                if update > self.header.max {
                    VISITS.set(VISITS.get().saturating_add(block_visits));
                    return Err(FormatError::UpdateRange);
                }
                let value = match packed & 7 {
                    0 => {
                        had_deletion = true;
                        Found::Deletion
                    }
                    1 => Found::Direct(oid(input.take(width)?)?, None),
                    2 => Found::Direct(oid(input.take(width)?)?, Some(oid(input.take(width)?)?)),
                    3 => {
                        let target = input.sized()?;
                        if target.is_empty() || target.contains(&0) {
                            VISITS.set(VISITS.get().saturating_add(block_visits));
                            return Err(FormatError::Key);
                        }
                        Found::Symbolic(target.to_vec())
                    }
                    _ => {
                        VISITS.set(VISITS.get().saturating_add(block_visits));
                        return Err(FormatError::Value);
                    }
                };
                if from.is_empty() || key.starts_with(from) {
                    out.push(&key, value);
                } else if key.as_slice() > from {
                    VISITS.set(VISITS.get().saturating_add(block_visits));
                    return Ok(had_deletion);
                }
            }
            VISITS.set(VISITS.get().saturating_add(block_visits));
            if r_idx != restart_chunks.len() {
                return Err(FormatError::Restart);
            }
        }
        Ok(had_deletion)
    }

    fn find_exact_in_blocks(
        &self,
        bytes: &[u8],
        blocks: &[Span],
        target: &[u8],
    ) -> Result<Option<Found>, FormatError> {
        if blocks.is_empty() {
            return Ok(None);
        }
        let kind = match self.header.hash {
            Hash::Sha1 => HashKind::Sha1,
            Hash::Sha256 => HashKind::Sha256,
        };
        let oid = |raw: &[u8]| Oid::from_bytes(kind, raw).map_err(|_| FormatError::Value);
        let width = kind.byte_len();
        let mut key = KeyBuf::default();
        let start_block = Self::block_for(bytes, blocks, target)?;
        for (block_idx, block) in blocks[start_block..].iter().enumerate() {
            let restart_chunks = bytes[block.restarts.clone()].as_chunks::<3>().0;
            if restart_chunks.first().map(|&at| block.start + read_u24(at))
                != Some(block.records.start)
            {
                return Err(FormatError::Restart);
            }
            let start_restart = if block_idx == 0 && restart_chunks.len() > 1 {
                let (mut low, mut high) = (0usize, restart_chunks.len());
                while low < high {
                    let mid = low + (high - low) / 2;
                    let (_, rkey) = Self::restart_key(bytes, block, mid)?;
                    if rkey <= target {
                        low = mid + 1;
                    } else {
                        high = mid;
                    }
                }
                low.saturating_sub(1)
            } else {
                0
            };
            let start_offset = if start_restart == 0 {
                block.records.start
            } else {
                Self::restart_key(bytes, block, start_restart)?.0
            };
            let mut r_idx = start_restart;
            let mut next_restart = restart_chunks
                .get(r_idx)
                .map_or(usize::MAX, |&at| block.start + read_u24(at));
            let mut input = Cursor(&bytes[start_offset..block.records.end]);
            let mut first = true;
            if start_restart > 0 {
                key.clear();
            }
            let mut block_visits = 0usize;
            while !input.0.is_empty() {
                block_visits += 1;
                let at = block.records.end - input.0.len();
                let shared = usize::try_from(input.varint()?).map_err(|_| FormatError::Overflow)?;
                if next_restart != usize::MAX {
                    if next_restart < at || (next_restart == at && shared != 0) {
                        VISITS.set(VISITS.get().saturating_add(block_visits));
                        return Err(FormatError::Restart);
                    }
                    if next_restart == at {
                        r_idx += 1;
                        next_restart = restart_chunks
                            .get(r_idx)
                            .map_or(usize::MAX, |&at| block.start + read_u24(at));
                    }
                }
                let packed = input.varint()?;
                let length = usize::try_from(packed >> 3).map_err(|_| FormatError::Overflow)?;
                let suffix = input.take(length)?;
                if shared > if first { 0 } else { key.len() }
                    || shared.saturating_add(length) > MAX_BLOCK_SIZE
                {
                    VISITS.set(VISITS.get().saturating_add(block_visits));
                    return Err(FormatError::Key);
                }
                let tail = key.get(shared..).ok_or(FormatError::Key)?;
                if !key.is_empty() && tail >= suffix {
                    VISITS.set(VISITS.get().saturating_add(block_visits));
                    return Err(FormatError::Order);
                }
                key.set(shared, suffix);
                if key.is_empty() || suffix.contains(&0) {
                    VISITS.set(VISITS.get().saturating_add(block_visits));
                    return Err(FormatError::Key);
                }
                first = false;
                let update = self
                    .header
                    .min
                    .checked_add(input.varint()?)
                    .ok_or(FormatError::UpdateRange)?;
                if update > self.header.max {
                    VISITS.set(VISITS.get().saturating_add(block_visits));
                    return Err(FormatError::UpdateRange);
                }
                let tag = packed & 7;
                let raw = match tag {
                    0 => &[][..],
                    1 => input.take(width)?,
                    2 => input.take(width * 2)?,
                    3 => {
                        let target_ref = input.sized()?;
                        if target_ref.is_empty() || target_ref.contains(&0) {
                            VISITS.set(VISITS.get().saturating_add(block_visits));
                            return Err(FormatError::Key);
                        }
                        target_ref
                    }
                    _ => {
                        VISITS.set(VISITS.get().saturating_add(block_visits));
                        return Err(FormatError::Value);
                    }
                };
                match key.bytes().cmp(target) {
                    Ordering::Equal => {
                        VISITS.set(VISITS.get().saturating_add(block_visits));
                        return Ok(Some(match tag {
                            0 => Found::Deletion,
                            1 => Found::Direct(oid(raw)?, None),
                            2 => Found::Direct(oid(&raw[..width])?, Some(oid(&raw[width..])?)),
                            _ => Found::Symbolic(raw.to_vec()),
                        }));
                    }
                    Ordering::Greater => {
                        VISITS.set(VISITS.get().saturating_add(block_visits));
                        return Ok(None);
                    }
                    Ordering::Less => {}
                }
            }
            VISITS.set(VISITS.get().saturating_add(block_visits));
            if r_idx != restart_chunks.len() {
                return Err(FormatError::Restart);
            }
        }
        Ok(None)
    }

    /// Look up one exact key without allocating a [`RefRows`] buffer.
    pub(super) fn find_exact(&self, target: &[u8]) -> Result<Option<Found>, FormatError> {
        if let Some(lazy) = self.indexed_lookup() {
            return match self.seek_indexed_ref_block(lazy, target)? {
                Some((buf, span)) => self.find_exact_in_blocks(&buf, &[span], target),
                None => Ok(None),
            };
        }
        let (bytes, blocks) = self.loaded_refs()?;
        self.find_exact_in_blocks(bytes, blocks, target)
    }

    fn has_prefix_in_blocks(
        &self,
        bytes: &[u8],
        blocks: &[Span],
        prefix: &[u8],
    ) -> Result<bool, FormatError> {
        if blocks.is_empty() {
            return Ok(false);
        }
        let width = self.header.hash.width();
        let mut key = KeyBuf::default();
        let start_block = Self::block_for(bytes, blocks, prefix)?;
        for (block_idx, block) in blocks[start_block..].iter().enumerate() {
            let restart_chunks = bytes[block.restarts.clone()].as_chunks::<3>().0;
            if restart_chunks.first().map(|&at| block.start + read_u24(at))
                != Some(block.records.start)
            {
                return Err(FormatError::Restart);
            }
            let start_restart = if block_idx == 0 && !prefix.is_empty() && restart_chunks.len() > 1
            {
                let (mut low, mut high) = (0usize, restart_chunks.len());
                while low < high {
                    let mid = low + (high - low) / 2;
                    let (_, rkey) = Self::restart_key(bytes, block, mid)?;
                    if rkey <= prefix {
                        low = mid + 1;
                    } else {
                        high = mid;
                    }
                }
                low.saturating_sub(1)
            } else {
                0
            };
            let start_offset = if start_restart == 0 {
                block.records.start
            } else {
                Self::restart_key(bytes, block, start_restart)?.0
            };
            let mut r_idx = start_restart;
            let mut next_restart = restart_chunks
                .get(r_idx)
                .map_or(usize::MAX, |&at| block.start + read_u24(at));
            let mut input = Cursor(&bytes[start_offset..block.records.end]);
            let mut first = true;
            if start_restart > 0 {
                key.clear();
            }
            let mut block_visits = 0usize;
            while !input.0.is_empty() {
                block_visits += 1;
                let at = block.records.end - input.0.len();
                let shared = usize::try_from(input.varint()?).map_err(|_| FormatError::Overflow)?;
                if next_restart != usize::MAX {
                    if next_restart < at || (next_restart == at && shared != 0) {
                        VISITS.set(VISITS.get().saturating_add(block_visits));
                        return Err(FormatError::Restart);
                    }
                    if next_restart == at {
                        r_idx += 1;
                        next_restart = restart_chunks
                            .get(r_idx)
                            .map_or(usize::MAX, |&at| block.start + read_u24(at));
                    }
                }
                let packed = input.varint()?;
                let length = usize::try_from(packed >> 3).map_err(|_| FormatError::Overflow)?;
                let suffix = input.take(length)?;
                if shared > if first { 0 } else { key.len() }
                    || shared.saturating_add(length) > MAX_BLOCK_SIZE
                {
                    VISITS.set(VISITS.get().saturating_add(block_visits));
                    return Err(FormatError::Key);
                }
                let tail = key.get(shared..).ok_or(FormatError::Key)?;
                if !key.is_empty() && tail >= suffix {
                    VISITS.set(VISITS.get().saturating_add(block_visits));
                    return Err(FormatError::Order);
                }
                key.set(shared, suffix);
                if key.is_empty() || suffix.contains(&0) {
                    VISITS.set(VISITS.get().saturating_add(block_visits));
                    return Err(FormatError::Key);
                }
                first = false;
                let update = self
                    .header
                    .min
                    .checked_add(input.varint()?)
                    .ok_or(FormatError::UpdateRange)?;
                if update > self.header.max {
                    VISITS.set(VISITS.get().saturating_add(block_visits));
                    return Err(FormatError::UpdateRange);
                }
                match packed & 7 {
                    0 => {}
                    1 => {
                        input.take(width)?;
                    }
                    2 => {
                        input.take(width * 2)?;
                    }
                    3 => {
                        let target_ref = input.sized()?;
                        if target_ref.is_empty() || target_ref.contains(&0) {
                            VISITS.set(VISITS.get().saturating_add(block_visits));
                            return Err(FormatError::Key);
                        }
                    }
                    _ => {
                        VISITS.set(VISITS.get().saturating_add(block_visits));
                        return Err(FormatError::Value);
                    }
                }
                if key.starts_with(prefix) {
                    VISITS.set(VISITS.get().saturating_add(block_visits));
                    return Ok(true);
                }
                if key.bytes() > prefix {
                    VISITS.set(VISITS.get().saturating_add(block_visits));
                    return Ok(false);
                }
            }
            VISITS.set(VISITS.get().saturating_add(block_visits));
            if r_idx != restart_chunks.len() {
                return Err(FormatError::Restart);
            }
        }
        Ok(false)
    }

    /// Return whether this table contains any record (live or deletion) whose
    /// key starts with `prefix`, without allocating a [`RefRows`] buffer.
    fn has_prefix(&self, prefix: &[u8]) -> Result<bool, FormatError> {
        if let Some(lazy) = self.indexed_lookup()
            && !prefix.is_empty()
        {
            return match self.seek_indexed_ref_block(lazy, prefix)? {
                Some((buf, span)) => self.has_prefix_in_blocks(&buf, &[span], prefix),
                None => Ok(false),
            };
        }
        let (bytes, blocks) = self.loaded_refs()?;
        self.has_prefix_in_blocks(bytes, blocks, prefix)
    }
}

fn read_exact_at(file: &mut File, mut buf: &mut [u8], mut offset: u64) -> std::io::Result<()> {
    #[cfg(unix)]
    use std::os::unix::fs::FileExt;
    #[cfg(windows)]
    use std::os::windows::fs::FileExt;
    while !buf.is_empty() {
        #[cfg(unix)]
        let n = file.read_at(buf, offset)?;
        #[cfg(windows)]
        let n = file.seek_read(buf, offset)?;
        #[cfg(not(any(unix, windows)))]
        let n = {
            use std::io::{Read, Seek, SeekFrom};
            file.seek(SeekFrom::Start(offset))?;
            file.read(buf)?
        };
        if n == 0 {
            return Err(std::io::Error::new(
                std::io::ErrorKind::UnexpectedEof,
                "unexpected EOF",
            ));
        }
        IO.update(|mut counts| {
            counts.reads += 1;
            counts.bytes += n;
            counts
        });
        buf = &mut buf[n..];
        offset += n as u64;
    }
    Ok(())
}

fn crc32_bytes(bytes: &[u8]) -> u32 {
    let mut crc = !0u32;
    for &byte in bytes {
        crc ^= u32::from(byte);
        for _ in 0..8 {
            let mask = (crc & 1).wrapping_neg();
            crc = (crc >> 1) ^ (0xedb8_8320 & mask);
        }
    }
    !crc
}

fn frame_ref_blocks(
    bytes: &[u8],
    header: Header,
    sections: Sections,
    end: usize,
) -> Result<Vec<Span>, FormatError> {
    let header_size = header.version.header_size();
    let mut blocks = Vec::new();
    let mut start = 0;
    while start < end && end != header_size {
        let prelude = if start == 0 { header_size } else { 0 };
        let head = bytes[..end]
            .get(start + prelude..)
            .ok_or(FormatError::Truncated)?;
        let (kind, length) = block_header(head)?;
        if kind != BlockKind::Ref {
            break;
        }
        #[cfg(test)]
        super::BLOCK_READS.set(super::BLOCK_READS.get() + 1);
        let next = start + length;
        if length < prelude + 9 || (header.block_size != 0 && length > header.block_size) {
            return Err(FormatError::BlockLength);
        }
        if next > end {
            return Err(FormatError::Truncated);
        }
        let count = usize::from(u16::from_be_bytes([bytes[next - 2], bytes[next - 1]]));
        let first = start + prelude + 4;
        let table = next
            .checked_sub(2 + 3 * count)
            .filter(|&table| count > 0 && table > first)
            .ok_or(FormatError::Restart)?;
        blocks.push(Span {
            records: first..table,
            start,
            restarts: table..next - 2,
        });
        start = next;
        if next < end && bytes[next] == 0 {
            if header.block_size == 0 {
                return Err(FormatError::Position);
            }
            let aligned = next.next_multiple_of(header.block_size);
            if aligned == next
                || aligned > end
                || bytes[next..aligned].iter().any(|&byte| byte != 0)
            {
                return Err(FormatError::Position);
            }
            start = aligned;
        }
    }
    if header.block_size == 0 && blocks.len() > 1 && sections.ref_index == 0 {
        return Err(FormatError::Position);
    }
    Ok(blocks)
}

/// Find the child block offset for the first index record whose key is `>= target`.
fn find_index_child(bytes: &[u8], block: &Span, target: &[u8]) -> Result<Option<u64>, FormatError> {
    let restart_chunks = bytes[block.restarts.clone()].as_chunks::<3>().0;
    if restart_chunks.first().map(|&at| block.start + read_u24(at)) != Some(block.records.start) {
        return Err(FormatError::Restart);
    }
    let start_restart = if restart_chunks.len() > 1 {
        let (mut low, mut high) = (0usize, restart_chunks.len());
        while low < high {
            let mid = low + (high - low) / 2;
            let (_, rkey) = RefTable::restart_key(bytes, block, mid)?;
            if rkey < target {
                low = mid + 1;
            } else {
                high = mid;
            }
        }
        low.saturating_sub(1)
    } else {
        0
    };
    let start_offset = if start_restart == 0 {
        block.records.start
    } else {
        RefTable::restart_key(bytes, block, start_restart)?.0
    };
    let mut r_idx = start_restart;
    let mut next_restart = restart_chunks
        .get(r_idx)
        .map_or(usize::MAX, |&at| block.start + read_u24(at));
    let mut input = Cursor(&bytes[start_offset..block.records.end]);
    let mut key = KeyBuf::default();
    let mut first = true;
    while !input.0.is_empty() {
        let at = block.records.end - input.0.len();
        let shared = usize::try_from(input.varint()?).map_err(|_| FormatError::Overflow)?;
        if next_restart != usize::MAX {
            if next_restart < at || (next_restart == at && shared != 0) {
                return Err(FormatError::Restart);
            }
            if next_restart == at {
                r_idx += 1;
                next_restart = restart_chunks
                    .get(r_idx)
                    .map_or(usize::MAX, |&at| block.start + read_u24(at));
            }
        }
        let packed = input.varint()?;
        if packed & 7 != 0 {
            return Err(FormatError::Value);
        }
        let length = usize::try_from(packed >> 3).map_err(|_| FormatError::Overflow)?;
        let suffix = input.take(length)?;
        if shared > if first { 0 } else { key.len() }
            || shared.saturating_add(length) > MAX_BLOCK_SIZE
        {
            return Err(FormatError::Key);
        }
        let tail = key.get(shared..).ok_or(FormatError::Key)?;
        if !key.is_empty() && tail >= suffix {
            return Err(FormatError::Order);
        }
        key.set(shared, suffix);
        if key.is_empty() {
            return Err(FormatError::Key);
        }
        first = false;
        let child_pos = input.varint()?;
        if key.bytes() >= target {
            return Ok(Some(child_pos));
        }
    }
    if r_idx != restart_chunks.len() {
        return Err(FormatError::Restart);
    }
    Ok(None)
}

/// Zero-materialization streaming cursor over one table's records for a single
/// prefix. Defers `Oid`/value decoding until a record survives shadowing and
/// tombstones, and reads only blocks overlapping `prefix` on lazy tables.
struct TableStream<'a> {
    table: &'a RefTable,
    prefix: &'a [u8],
    kind: HashKind,
    width: usize,
    // Backing data: either borrowed from a loaded table or chunk-buffered from a lazy file.
    source: StreamSource<'a>,
    chunk_size: usize,
    shared: usize,
    block_idx: usize,
    // Current block decode state:
    rec_pos: usize,
    rec_end: usize,
    restarts_start: usize,
    restarts_len: usize,
    block_start: usize,
    r_idx: usize,
    next_restart: usize,
    first_in_block: bool,
    block_visits: usize,
    // Current decoded record (valid iff `ready` is true):
    key: Vec<u8>,
    val_tag: u8,
    val_start: usize,
    val_end: usize,
    ready: bool,
    done: bool,
}

enum StreamSource<'a> {
    Loaded(&'a [u8], &'a [Span]),
    /// Chunked positional reader over a lazy table starting at `file_off`.
    Chunked {
        lazy: &'a LazyRefFile,
        file_off: usize,
        buf: Vec<u8>,
        buf_file_start: usize,
        block: Span,
    },
}

impl<'a> TableStream<'a> {
    fn open(table: &'a RefTable, prefix: &'a [u8]) -> Result<Option<Self>, Error> {
        Self::open_with_chunk(table, prefix, 64 * 1024)
    }

    fn open_bounded(table: &'a RefTable, prefix: &'a [u8]) -> Result<Option<Self>, Error> {
        Self::open_with_chunk(table, prefix, 16 * 1024)
    }

    fn open_with_chunk(
        table: &'a RefTable,
        prefix: &'a [u8],
        chunk_size: usize,
    ) -> Result<Option<Self>, Error> {
        let kind = match table.header.hash {
            Hash::Sha1 => HashKind::Sha1,
            Hash::Sha256 => HashKind::Sha256,
        };
        let width = kind.byte_len();
        let source = if let Some(lazy) = &table.lazy
            && lazy.loaded.get().is_none()
            && (chunk_size == 16 * 1024 || (!prefix.is_empty() && lazy.sections.ref_index != 0))
        {
            let start_off = if prefix.is_empty() || lazy.sections.ref_index == 0 {
                0
            } else if let Some(offset) = table.seek_indexed_ref_block_offset(lazy, prefix)? {
                offset
            } else {
                return Ok(None);
            };
            if lazy.ref_end <= table.header.version.header_size() {
                return Ok(None);
            }
            StreamSource::Chunked {
                lazy,
                file_off: start_off,
                buf: Vec::new(),
                buf_file_start: start_off,
                block: Span {
                    records: 0..0,
                    start: 0,
                    restarts: 0..0,
                },
            }
        } else {
            let (bytes, blocks) = table.loaded_refs()?;
            if blocks.is_empty() {
                return Ok(None);
            }
            StreamSource::Loaded(bytes, blocks)
        };
        let block_idx = match &source {
            StreamSource::Loaded(bytes, blocks) => {
                if prefix.is_empty() {
                    0
                } else {
                    RefTable::block_for(bytes, blocks, prefix)?
                }
            }
            StreamSource::Chunked { .. } => 0,
        };
        let mut stream = Self {
            table,
            prefix,
            kind,
            width,
            source,
            block_idx,
            chunk_size,
            shared: 0,
            rec_pos: 0,
            rec_end: 0,
            restarts_start: 0,
            restarts_len: 0,
            block_start: 0,
            r_idx: 0,
            next_restart: usize::MAX,
            first_in_block: true,
            block_visits: 0,
            key: Vec::with_capacity(prefix.len().max(64)),
            val_tag: 0,
            val_start: 0,
            val_end: 0,
            ready: false,
            done: false,
        };
        stream.load_next_block(true)?;
        stream.advance()?;
        Ok(stream.ready.then_some(stream))
    }

    #[inline]
    fn current_bytes(&self) -> &[u8] {
        match &self.source {
            StreamSource::Loaded(bytes, _) => bytes,
            StreamSource::Chunked { buf, .. } => buf,
        }
    }

    fn load_next_block(&mut self, first_block: bool) -> Result<(), Error> {
        if self.block_visits != 0 {
            VISITS.set(VISITS.get().saturating_add(self.block_visits));
            self.block_visits = 0;
        }
        match &mut self.source {
            StreamSource::Loaded(bytes, blocks) => {
                if self.block_idx >= blocks.len() {
                    self.done = true;
                    return Ok(());
                }
                let block = &blocks[self.block_idx];
                self.block_idx += 1;
                let restart_chunks = bytes[block.restarts.clone()].as_chunks::<3>().0;
                if restart_chunks.first().map(|&at| block.start + read_u24(at))
                    != Some(block.records.start)
                {
                    return Err(FormatError::Restart.into());
                }
                let start_restart =
                    if first_block && !self.prefix.is_empty() && restart_chunks.len() > 1 {
                        let (mut low, mut high) = (0usize, restart_chunks.len());
                        while low < high {
                            let mid = low + (high - low) / 2;
                            let (_, rkey) = RefTable::restart_key(bytes, block, mid)?;
                            if rkey <= self.prefix {
                                low = mid + 1;
                            } else {
                                high = mid;
                            }
                        }
                        low.saturating_sub(1)
                    } else {
                        0
                    };
                let start_offset = if start_restart == 0 {
                    block.records.start
                } else {
                    RefTable::restart_key(bytes, block, start_restart)?.0
                };
                self.rec_pos = start_offset;
                self.rec_end = block.records.end;
                self.restarts_start = block.restarts.start;
                self.restarts_len = restart_chunks.len();
                self.block_start = block.start;
                self.r_idx = start_restart;
                self.next_restart = restart_chunks
                    .get(start_restart)
                    .map_or(usize::MAX, |&at| block.start + read_u24(at));
                self.first_in_block = true;
                if start_restart > 0 {
                    self.key.clear();
                }
                Ok(())
            }
            StreamSource::Chunked {
                lazy,
                file_off,
                buf,
                buf_file_start,
                block,
            } => {
                let chunk_size = self.chunk_size;
                let header = self.table.header;
                let header_size = header.version.header_size();
                if *file_off >= lazy.ref_end {
                    self.done = true;
                    return Ok(());
                }
                let prelude = if *file_off == 0 { header_size } else { 0 };
                let ensure_buffered = |file_off: usize,
                                       need_end: usize,
                                       buf: &mut Vec<u8>,
                                       buf_file_start: &mut usize|
                 -> Result<(), FormatError> {
                    if *buf_file_start <= file_off
                        && need_end <= buf_file_start.saturating_add(buf.len())
                    {
                        return Ok(());
                    }
                    let want = need_end
                        .max(file_off.saturating_add(chunk_size))
                        .min(lazy.ref_end);
                    let len = want.saturating_sub(file_off);
                    buf.resize(len, 0);
                    for (index, chunk) in buf.chunks_mut(chunk_size).enumerate() {
                        read_exact_at(
                            &mut lazy.file.borrow_mut(),
                            chunk,
                            (file_off + index * chunk_size) as u64,
                        )
                        .map_err(|_| FormatError::Truncated)?;
                    }
                    *buf_file_start = file_off;
                    Ok(())
                };
                if file_off
                    .checked_add(prelude + 4)
                    .is_none_or(|e| e > lazy.ref_end)
                {
                    return Err(FormatError::Truncated.into());
                }
                ensure_buffered(*file_off, *file_off + prelude + 4, buf, buf_file_start)?;
                let rel = *file_off - *buf_file_start;
                let (kind, length) = block_header(&buf[rel + prelude..rel + prelude + 4])?;
                if kind != BlockKind::Ref {
                    self.done = true;
                    return Ok(());
                }
                if length < prelude + 9
                    || (header.block_size != 0 && length > header.block_size)
                    || file_off
                        .checked_add(length)
                        .is_none_or(|e| e > lazy.ref_end)
                {
                    return Err(FormatError::BlockLength.into());
                }
                ensure_buffered(*file_off, *file_off + length, buf, buf_file_start)?;
                let rel = *file_off - *buf_file_start;
                let block_end = rel + length;
                let count =
                    usize::from(u16::from_be_bytes([buf[block_end - 2], buf[block_end - 1]]));
                let first = rel + prelude + 4;
                let table_off = block_end
                    .checked_sub(2 + 3 * count)
                    .filter(|&t| count > 0 && t > first)
                    .ok_or(FormatError::Restart)?;
                *block = Span {
                    records: first..table_off,
                    start: rel,
                    restarts: table_off..block_end - 2,
                };
                *file_off += length;
                // Re-read rel cleanly (guaranteed not shifted since we didn't call ensure_buffered again).
                let restart_chunks = buf[block.restarts.clone()].as_chunks::<3>().0;
                if restart_chunks.first().map(|&at| block.start + read_u24(at))
                    != Some(block.records.start)
                {
                    return Err(FormatError::Restart.into());
                }
                let start_restart =
                    if first_block && !self.prefix.is_empty() && restart_chunks.len() > 1 {
                        let (mut low, mut high) = (0usize, restart_chunks.len());
                        while low < high {
                            let mid = low + (high - low) / 2;
                            let (_, rkey) = RefTable::restart_key(buf, block, mid)?;
                            if rkey <= self.prefix {
                                low = mid + 1;
                            } else {
                                high = mid;
                            }
                        }
                        low.saturating_sub(1)
                    } else {
                        0
                    };
                let start_offset = if start_restart == 0 {
                    block.records.start
                } else {
                    RefTable::restart_key(buf, block, start_restart)?.0
                };
                self.rec_pos = start_offset;
                self.rec_end = block.records.end;
                self.restarts_start = block.restarts.start;
                self.restarts_len = restart_chunks.len();
                self.block_start = block.start;
                self.r_idx = start_restart;
                self.next_restart = restart_chunks
                    .get(start_restart)
                    .map_or(usize::MAX, |&at| block.start + read_u24(at));
                self.first_in_block = true;
                if start_restart > 0 {
                    self.key.clear();
                }
                Ok(())
            }
        }
    }

    fn skip_chunked_padding(&mut self) -> Result<(), Error> {
        let StreamSource::Chunked {
            lazy,
            file_off,
            buf,
            buf_file_start,
            ..
        } = &mut self.source
        else {
            return Ok(());
        };
        if *file_off >= lazy.ref_end {
            return Ok(());
        }
        let header = self.table.header;
        if *file_off >= *buf_file_start && *file_off < *buf_file_start + buf.len() {
            if buf[*file_off - *buf_file_start] != 0 {
                return Ok(());
            }
        } else {
            let mut b = [0u8; 1];
            read_exact_at(&mut lazy.file.borrow_mut(), &mut b, *file_off as u64)
                .map_err(|_| FormatError::Truncated)?;
            if b[0] != 0 {
                return Ok(());
            }
        }
        if header.block_size == 0 {
            return Err(FormatError::Position.into());
        }
        let aligned = (*file_off).next_multiple_of(header.block_size);
        if aligned == *file_off || aligned > lazy.ref_end {
            return Err(FormatError::Position.into());
        }
        let buffered_end = aligned.min(*buf_file_start + buf.len());
        if buffered_end > *file_off
            && buf[*file_off - *buf_file_start..buffered_end - *buf_file_start]
                .iter()
                .any(|&b| b != 0)
        {
            return Err(FormatError::Position.into());
        }
        let mut cursor = buffered_end.max(*file_off);
        while cursor < aligned {
            let len = (aligned - cursor).min(self.chunk_size);
            buf.resize(len, 0);
            read_exact_at(&mut lazy.file.borrow_mut(), buf, cursor as u64)
                .map_err(|_| FormatError::Truncated)?;
            if buf.iter().any(|&b| b != 0) {
                return Err(FormatError::Position.into());
            }
            *buf_file_start = cursor;
            cursor += len;
        }
        *file_off = aligned;
        Ok(())
    }

    fn advance(&mut self) -> Result<(), Error> {
        self.ready = false;
        loop {
            if self.done {
                return Ok(());
            }
            if self.rec_pos >= self.rec_end {
                if self.r_idx != self.restarts_len {
                    VISITS.set(VISITS.get().saturating_add(self.block_visits));
                    self.block_visits = 0;
                    return Err(FormatError::Restart.into());
                }
                self.skip_chunked_padding()?;
                self.load_next_block(false)?;
                continue;
            }
            let bytes: &[u8] = match &self.source {
                StreamSource::Loaded(bytes, _) => bytes,
                StreamSource::Chunked { buf, .. } => buf,
            };
            let at = self.rec_pos;
            let mut input = Cursor(&bytes[at..self.rec_end]);
            self.block_visits += 1;
            let shared = usize::try_from(input.varint()?).map_err(|_| FormatError::Overflow)?;
            if self.next_restart != usize::MAX {
                if self.next_restart < at || (self.next_restart == at && shared != 0) {
                    VISITS.set(VISITS.get().saturating_add(self.block_visits));
                    self.block_visits = 0;
                    return Err(FormatError::Restart.into());
                }
                if self.next_restart == at {
                    self.r_idx += 1;
                    self.next_restart = if self.r_idx < self.restarts_len {
                        let off = self.restarts_start + self.r_idx * 3;
                        self.block_start + read_u24([bytes[off], bytes[off + 1], bytes[off + 2]])
                    } else {
                        usize::MAX
                    };
                }
            }
            let packed = input.varint()?;
            let length = usize::try_from(packed >> 3).map_err(|_| FormatError::Overflow)?;
            let suffix = input.take(length)?;
            if shared
                > if self.first_in_block {
                    0
                } else {
                    self.key.len()
                }
                || shared.saturating_add(length) > MAX_BLOCK_SIZE
            {
                VISITS.set(VISITS.get().saturating_add(self.block_visits));
                self.block_visits = 0;
                return Err(FormatError::Key.into());
            }
            let tail = self.key.get(shared..).ok_or(FormatError::Key)?;
            if !self.key.is_empty() && tail >= suffix {
                VISITS.set(VISITS.get().saturating_add(self.block_visits));
                self.block_visits = 0;
                return Err(FormatError::Order.into());
            }
            self.shared = shared;
            self.key.truncate(shared);
            self.key.extend_from_slice(suffix);
            if self.key.is_empty() || suffix.contains(&0) {
                VISITS.set(VISITS.get().saturating_add(self.block_visits));
                self.block_visits = 0;
                return Err(FormatError::Key.into());
            }
            self.first_in_block = false;
            let update = self
                .table
                .header
                .min
                .checked_add(input.varint()?)
                .ok_or(FormatError::UpdateRange)?;
            if update > self.table.header.max {
                VISITS.set(VISITS.get().saturating_add(self.block_visits));
                self.block_visits = 0;
                return Err(FormatError::UpdateRange.into());
            }
            let tag = (packed & 7) as u8;
            let val_start;
            let val_end;
            match tag {
                0 => {
                    val_start = 0;
                    val_end = 0;
                }
                1 => {
                    val_start = self.rec_end - input.0.len();
                    input.take(self.width)?;
                    val_end = val_start + self.width;
                }
                2 => {
                    val_start = self.rec_end - input.0.len();
                    input.take(self.width * 2)?;
                    val_end = val_start + self.width * 2;
                }
                3 => {
                    let target = input.sized()?;
                    if target.is_empty() || target.contains(&0) {
                        VISITS.set(VISITS.get().saturating_add(self.block_visits));
                        self.block_visits = 0;
                        return Err(FormatError::Key.into());
                    }
                    val_end = self.rec_end - input.0.len();
                    val_start = val_end - target.len();
                }
                _ => {
                    VISITS.set(VISITS.get().saturating_add(self.block_visits));
                    self.block_visits = 0;
                    return Err(FormatError::Value.into());
                }
            }
            self.rec_pos = self.rec_end - input.0.len();
            if self.prefix.is_empty() || self.key.starts_with(self.prefix) {
                self.val_tag = tag;
                self.val_start = val_start;
                self.val_end = val_end;
                self.ready = true;
                return Ok(());
            }
            if self.key.as_slice() > self.prefix {
                VISITS.set(VISITS.get().saturating_add(self.block_visits));
                self.block_visits = 0;
                self.done = true;
                return Ok(());
            }
        }
    }

    #[inline]
    fn decode_value(&self) -> Result<Found, FormatError> {
        let bytes = self.current_bytes();
        let slice = &bytes[self.val_start..self.val_end];
        match self.val_tag {
            0 => Ok(Found::Deletion),
            1 => Ok(Found::Direct(decode_oid_exact(self.kind, slice)?, None)),
            2 => Ok(Found::Direct(
                decode_oid_exact(self.kind, &slice[..self.width])?,
                Some(decode_oid_exact(self.kind, &slice[self.width..])?),
            )),
            3 => Ok(Found::Symbolic(slice.to_vec())),
            _ => Err(FormatError::Value),
        }
    }
}

impl Drop for TableStream<'_> {
    fn drop(&mut self) {
        if self.block_visits != 0 {
            VISITS.set(VISITS.get().saturating_add(self.block_visits));
            self.block_visits = 0;
        }
    }
}

fn merge_streaming(
    tables: &[RefTable],
    prefixes: &[&[u8]],
    drop_deletions: bool,
) -> Result<RefRows, Error> {
    let mut out = RefRows::default();
    for &prefix in prefixes {
        let mut streams: Vec<TableStream<'_>> = Vec::with_capacity(tables.len());
        for table in tables {
            if let Some(stream) = TableStream::open(table, prefix)? {
                streams.push(stream);
            }
        }
        // Fast path for the 2-layer stack (e.g. base + tombstones/delta):
        // zero heap overhead and zero copies for shadowed or tombstoned rows.
        if streams.len() == 2 {
            let (left, right) = streams.split_at_mut(1);
            let older = &mut left[0];
            let newer = &mut right[0];
            while older.ready && newer.ready {
                match older.key.cmp(&newer.key) {
                    Ordering::Less => {
                        if !drop_deletions || older.val_tag != 0 {
                            out.push(&older.key, older.decode_value()?);
                        }
                        older.advance()?;
                    }
                    Ordering::Greater => {
                        if !drop_deletions || newer.val_tag != 0 {
                            out.push(&newer.key, newer.decode_value()?);
                        }
                        newer.advance()?;
                    }
                    Ordering::Equal => {
                        if !drop_deletions || newer.val_tag != 0 {
                            out.push(&newer.key, newer.decode_value()?);
                        }
                        older.advance()?;
                        newer.advance()?;
                    }
                }
            }
            while older.ready {
                if !drop_deletions || older.val_tag != 0 {
                    out.push(&older.key, older.decode_value()?);
                }
                older.advance()?;
            }
            while newer.ready {
                if !drop_deletions || newer.val_tag != 0 {
                    out.push(&newer.key, newer.decode_value()?);
                }
                newer.advance()?;
            }
            continue;
        }
        // General k-way streaming merge (older -> newer order preserved).
        while !streams.is_empty() {
            let mut winner = 0usize;
            for i in 1..streams.len() {
                if streams[i].key <= streams[winner].key {
                    winner = i;
                }
            }
            if !drop_deletions || streams[winner].val_tag != 0 {
                let value = streams[winner].decode_value()?;
                out.push(&streams[winner].key, value);
            }
            // Advance all older streams whose key equals winner's key first,
            // then advance winner itself so we never allocate a temporary key.
            let mut i = 0;
            while i < streams.len() {
                if i == winner {
                    i += 1;
                    continue;
                }
                let same = streams[i].key == streams[winner].key;
                if same {
                    streams[i].advance()?;
                }
                i += 1;
            }
            streams[winner].advance()?;
            streams.retain(|s| s.ready);
        }
    }
    Ok(out)
}

fn merged(tables: &[RefTable], prefixes: &[&[u8]], drop_deletions: bool) -> Result<RefRows, Error> {
    if tables.len() >= 2 && tables.len() <= 16 {
        return merge_streaming(tables, prefixes, drop_deletions);
    }
    merge_prefixes(tables, prefixes, drop_deletions)
}

fn merge_prefixes(
    tables: &[RefTable],
    prefixes: &[&[u8]],
    drop_deletions: bool,
) -> Result<RefRows, Error> {
    if tables.is_empty() {
        return Ok(RefRows::default());
    }
    if tables.len() == 1 {
        let mut rows = RefRows::default();
        let mut had_deletion = false;
        for prefix in prefixes {
            had_deletion |= tables[0].collect(prefix, &mut rows)?;
        }
        if drop_deletions && had_deletion {
            rows.retain(|_, value| *value != Found::Deletion);
        }
        return Ok(rows);
    }
    // Balanced merges copy each row at most once per level. Tombstones
    // must survive until the final merge, including in the newer half.
    let (older, newer) = tables.split_at(tables.len() / 2);
    let older = merge_prefixes(older, prefixes, false)?;
    let newer = merge_prefixes(newer, prefixes, false)?;
    Ok(RefRows::merge_sorted(&older, &newer, drop_deletions))
}

impl RefTables {
    // Stop after enough direct refs even if preceding symrefs dangle.
    // For a namespace conflict any live record, including a symref, suffices.
    fn bounded_rows(
        &self,
        prefix: &[u8],
        limit: usize,
        direct_only: bool,
    ) -> Result<RefRows, Error> {
        let mut streams =
            Vec::with_capacity(self.common.len() + self.local.as_ref().map_or(0, Vec::len));
        for (private, layers) in [
            (false, self.common.as_slice()),
            (true, self.local.as_deref().unwrap_or_default()),
        ] {
            for layer in layers {
                if let Some(stream) = TableStream::open_bounded(layer, prefix)? {
                    streams.push((private, stream));
                }
            }
        }
        let mut rows = RefRows::default();
        let mut remaining = limit;
        while remaining != 0 && !streams.is_empty() {
            // Last layer wins within the stack owning this name.
            let mut first = 0;
            for i in 1..streams.len() {
                if streams[i].1.key <= streams[first].1.key {
                    first = i;
                }
            }
            let key = &streams[first].1.key;
            if let Some((_, winner)) = streams.iter().rev().find(|(private, stream)| {
                stream.key == *key && (self.local.is_none() || *private == is_per_worktree(key))
            }) && winner.val_tag != 0
            {
                rows.push(key, winner.decode_value()?);
                if !direct_only || winner.val_tag != 3 {
                    remaining -= 1;
                }
            }
            if remaining == 0 {
                break;
            }
            for i in 0..streams.len() {
                if i != first && streams[i].1.key == streams[first].1.key {
                    streams[i].1.advance()?;
                }
            }
            streams[first].1.advance()?;
            streams.retain(|(_, stream)| stream.ready);
        }
        Ok(rows)
    }

    pub(crate) fn first_rows_under(&self, prefix: &[u8], limit: usize) -> Result<RefRows, Error> {
        let prefix = if prefix.is_empty() { b"refs/" } else { prefix };
        self.bounded_rows(prefix, limit.saturating_add(16), true)
    }

    /// Borrow each live name directly from the decoder. No row arena is
    /// needed when there are no overlays, private refs or tombstone merges.
    pub(crate) fn visit_single_common<E>(
        &self,
        map_error: impl Fn(Error) -> E,
        mut visit: impl FnMut(&[u8], usize, Found) -> Result<(), E>,
    ) -> Result<bool, E> {
        let [table] = self.common.as_slice() else {
            return Ok(false);
        };
        if self.local.is_some() {
            return Ok(false);
        }
        let (bytes, blocks) = table
            .loaded_refs()
            .map_err(Error::from)
            .map_err(&map_error)?;
        if blocks.is_empty() {
            return Ok(true);
        }
        let kind = match table.header.hash {
            Hash::Sha1 => HashKind::Sha1,
            Hash::Sha256 => HashKind::Sha256,
        };
        let width = kind.byte_len();
        let min_update = table.header.min;
        let max_update = table.header.max;
        let mut key = KeyBuf::default();
        let mut previous_live = false;
        let mut total_visits = 0usize;
        let flush_visits = |v: &mut usize| {
            if *v != 0 {
                VISITS.set(VISITS.get().saturating_add(*v));
                *v = 0;
            }
        };
        for block in blocks {
            let restart_chunks = bytes[block.restarts.clone()].as_chunks::<3>().0;
            if restart_chunks.first().map(|&at| block.start + read_u24(at))
                != Some(block.records.start)
            {
                flush_visits(&mut total_visits);
                return Err(map_error(FormatError::Restart.into()));
            }
            let mut r_idx = 0usize;
            let mut next_restart = restart_chunks
                .first()
                .map_or(usize::MAX, |&at| block.start + read_u24(at));
            let mut input = Cursor(&bytes[block.records.start..block.records.end]);
            let mut first_in_block = true;
            while !input.0.is_empty() {
                total_visits += 1;
                let at = block.records.end - input.0.len();
                let shared = match input
                    .varint()
                    .and_then(|v| usize::try_from(v).map_err(|_| FormatError::Overflow))
                {
                    Ok(v) => v,
                    Err(e) => {
                        flush_visits(&mut total_visits);
                        return Err(map_error(e.into()));
                    }
                };
                if next_restart != usize::MAX {
                    if next_restart < at || (next_restart == at && shared != 0) {
                        flush_visits(&mut total_visits);
                        return Err(map_error(FormatError::Restart.into()));
                    }
                    if next_restart == at {
                        r_idx += 1;
                        next_restart = restart_chunks
                            .get(r_idx)
                            .map_or(usize::MAX, |&at| block.start + read_u24(at));
                    }
                }
                let packed = match input.varint() {
                    Ok(v) => v,
                    Err(e) => {
                        flush_visits(&mut total_visits);
                        return Err(map_error(e.into()));
                    }
                };
                let length = match usize::try_from(packed >> 3) {
                    Ok(v) => v,
                    Err(_) => {
                        flush_visits(&mut total_visits);
                        return Err(map_error(FormatError::Overflow.into()));
                    }
                };
                let suffix = match input.take(length) {
                    Ok(s) => s,
                    Err(e) => {
                        flush_visits(&mut total_visits);
                        return Err(map_error(e.into()));
                    }
                };
                if shared > if first_in_block { 0 } else { key.len() }
                    || shared.saturating_add(length) > MAX_BLOCK_SIZE
                {
                    flush_visits(&mut total_visits);
                    return Err(map_error(FormatError::Key.into()));
                }
                let Some(tail) = key.get(shared..) else {
                    flush_visits(&mut total_visits);
                    return Err(map_error(FormatError::Key.into()));
                };
                if !key.is_empty() && tail >= suffix {
                    flush_visits(&mut total_visits);
                    return Err(map_error(FormatError::Order.into()));
                }
                key.set(shared, suffix);
                if key.is_empty() || memchr_zero(suffix) {
                    flush_visits(&mut total_visits);
                    return Err(map_error(FormatError::Key.into()));
                }
                first_in_block = false;
                let update_delta = match input.varint() {
                    Ok(v) => v,
                    Err(e) => {
                        flush_visits(&mut total_visits);
                        return Err(map_error(e.into()));
                    }
                };
                if min_update
                    .checked_add(update_delta)
                    .is_none_or(|u| u > max_update)
                {
                    flush_visits(&mut total_visits);
                    return Err(map_error(FormatError::UpdateRange.into()));
                }
                let tag = (packed & 7) as u8;
                let found = match tag {
                    0 => {
                        previous_live = false;
                        continue;
                    }
                    1 => {
                        let raw = match input.take(width) {
                            Ok(s) => s,
                            Err(e) => {
                                flush_visits(&mut total_visits);
                                return Err(map_error(e.into()));
                            }
                        };
                        match decode_oid_exact(kind, raw) {
                            Ok(oid) => Found::Direct(oid, None),
                            Err(e) => {
                                flush_visits(&mut total_visits);
                                return Err(map_error(e.into()));
                            }
                        }
                    }
                    2 => {
                        let raw = match input.take(width * 2) {
                            Ok(s) => s,
                            Err(e) => {
                                flush_visits(&mut total_visits);
                                return Err(map_error(e.into()));
                            }
                        };
                        match (
                            decode_oid_exact(kind, &raw[..width]),
                            decode_oid_exact(kind, &raw[width..]),
                        ) {
                            (Ok(oid), Ok(peeled)) => Found::Direct(oid, Some(peeled)),
                            (Err(e), _) | (_, Err(e)) => {
                                flush_visits(&mut total_visits);
                                return Err(map_error(e.into()));
                            }
                        }
                    }
                    3 => {
                        let target = match input.sized() {
                            Ok(s) => s,
                            Err(e) => {
                                flush_visits(&mut total_visits);
                                return Err(map_error(e.into()));
                            }
                        };
                        if target.is_empty() || memchr_zero(target) {
                            flush_visits(&mut total_visits);
                            return Err(map_error(FormatError::Key.into()));
                        }
                        Found::Symbolic(target.to_vec())
                    }
                    _ => {
                        flush_visits(&mut total_visits);
                        return Err(map_error(FormatError::Value.into()));
                    }
                };
                let effective_shared = if previous_live { shared } else { 0 };
                previous_live = true;
                if let Err(err) = visit(key.bytes(), effective_shared, found) {
                    flush_visits(&mut total_visits);
                    return Err(err);
                }
            }
            if r_idx != restart_chunks.len() {
                flush_visits(&mut total_visits);
                return Err(map_error(FormatError::Restart.into()));
            }
        }
        flush_visits(&mut total_visits);
        Ok(true)
    }

    /// Current references whose names start with one of `prefixes`, which
    /// are in order and do not contain one another.
    pub(crate) fn rows(&self, prefixes: &[&[u8]]) -> Result<RefRows, Error> {
        let Some(local) = &self.local else {
            return merged(&self.common, prefixes, true);
        };
        let mut rows = merged(&self.common, prefixes, false)?;
        rows.retain(|name, _| !is_per_worktree(name));
        let mut private = merged(local, prefixes, false)?;
        private.retain(|name, _| is_per_worktree(name));
        Ok(RefRows::merge_sorted(&rows, &private, true))
    }

    pub(crate) fn find(&self, name: &[u8]) -> Result<Option<Found>, Error> {
        let tables = match &self.local {
            Some(local) if is_per_worktree(name) => local,
            _ => &self.common,
        };
        for table in tables.iter().rev() {
            if let Some(found) = table.find_exact(name)? {
                return Ok((found != Found::Deletion).then_some(found));
            }
        }
        Ok(None)
    }

    /// Return the first live reference strictly below `dir` (which ends in `/`).
    pub(crate) fn first_live_under(&self, dir: &[u8]) -> Result<Option<Vec<u8>>, Error> {
        let mut any = false;
        for table in self.common.iter().chain(self.local.iter().flatten()) {
            // An unindexed lazy table must stream from the start instead
            // of materializing the full section just to test this prefix.
            if table
                .lazy
                .as_ref()
                .is_some_and(|lazy| lazy.sections.ref_index == 0 && lazy.loaded.get().is_none())
                || table.has_prefix(dir)?
            {
                any = true;
                break;
            }
        }
        if !any {
            return Ok(None);
        }
        let rows = self.bounded_rows(dir, 1, false)?;
        Ok(rows.iter().next().map(|(name, _)| name.to_vec()))
    }

    #[cfg(test)]
    fn validate_for_update(
        &self,
        names: &BTreeSet<&[u8]>,
    ) -> Result<Vec<super::file::LogKeys>, Error> {
        self.common
            .iter()
            .map(|layer| {
                let raw = layer.full_bytes()?;
                super::file::validate(&raw, names)
            })
            .collect()
    }

    fn log_keys_for_update(
        &self,
        names: &BTreeSet<&[u8]>,
    ) -> Result<Vec<super::file::LogKeys>, Error> {
        self.common
            .iter()
            .map(|layer| layer.find_log_keys(names))
            .collect()
    }

    pub(super) fn max_update(&self) -> u64 {
        self.common.last().map_or(0, |table| table.header.max)
    }
}

pub(crate) struct Script<'a> {
    pub(super) tables: RefTables,
    pub(super) observed: HashMap<Vec<u8>, Option<RefValue>>,
    pub(super) list: Vec<u8>,
    pub(super) lock: crate::write::LockFile<'a>,
    pub(super) logs: super::file::LogKeys,
}

impl Script<'_> {
    pub(crate) fn tables(&self) -> &RefTables {
        &self.tables
    }

    // Only cache evidence from the immutable post-lock snapshot. The
    // publication CAS can consume these same observations without seeking
    // and reconstructing every restart run a second time.
    pub(crate) fn lookup(&mut self, name: &[u8]) -> Result<Option<RefValue>, Error> {
        if let Some(value) = self.observed.get(name) {
            return Ok(value.clone());
        }
        let value = self.tables.find(name)?.map(Found::into_ref_value);
        self.observed.insert(name.to_vec(), value.clone());
        Ok(value)
    }

    pub(crate) fn log_names(
        &mut self,
        names: &[Vec<u8>],
        requested: &BTreeSet<&[u8]>,
    ) -> Result<BTreeSet<Vec<u8>>, Error> {
        self.tables.log_names(&mut self.logs, names, requested)
    }
}

impl RefTables {
    fn log_names(
        &self,
        logs: &mut super::file::LogKeys,
        names: &[Vec<u8>],
        requested: &BTreeSet<&[u8]>,
    ) -> Result<BTreeSet<Vec<u8>>, Error> {
        // Dereferencing an alias can introduce names not in the original
        // command. Inspect their logs in exactly the same locked snapshot.
        let extra = names
            .iter()
            .map(Vec::as_slice)
            .filter(|n| !requested.contains(n))
            .collect::<BTreeSet<_>>();
        if !extra.is_empty() {
            for layer in self.log_keys_for_update(&extra)? {
                logs.extend(layer);
            }
        }
        logs.retain(|_, live| *live);
        logs.keys()
            .map(|k| Ok(super::split_log_key(k)?.0.to_vec()))
            .collect()
    }
}

impl Stack {
    /// Collect preimage log keys (and validate small tables) before taking the
    /// lock. After contention, reuse already-opened unchanged prefix layers by
    /// file identity so large base tables are never re-read under the lock.
    pub(crate) fn lock_script(
        &self,
        observed: (Vec<u8>, RefTables),
        names: &BTreeSet<&[u8]>,
    ) -> Result<Script<'_>, Error> {
        let (mut list, mut tables) = observed;
        let mut keys = tables.log_keys_for_update(names)?;
        let dir = self.git.sub(DIR)?;
        let lock = self.lock(&dir)?;
        let current = read(&dir, LIST)?;
        if current != list {
            let new_names = super::table_names(&current)?;
            let mut shared = 0usize;
            for (new_name, old_layer) in new_names.iter().zip(&tables.common) {
                if old_layer.name.as_slice() != *new_name {
                    break;
                }
                let same_file = match old_layer.file_id {
                    Some(id) => super::retry_io(|| dir.lstat(new_name))?
                        .is_some_and(|meta| meta.id == id && meta.len == old_layer.file_len),
                    None => false,
                };
                if !same_file {
                    break;
                }
                shared += 1;
            }
            tables.common.truncate(shared);
            keys.truncate(shared);
            for &name in &new_names[shared..] {
                let layer = RefTable::open_read_only(&dir, name, self.hash)?;
                keys.push(layer.find_log_keys(names)?);
                tables.common.push(layer);
            }
            validate_stack(tables.common.iter().map(|table| table.header))?;
            list = current;
        }
        let mut logs = super::file::LogKeys::new();
        for layer in keys {
            logs.extend(layer);
        }
        Ok(Script {
            tables,
            observed: HashMap::with_capacity(names.len()),
            list,
            lock,
            logs,
        })
    }

    /// Every reference block of one snapshot of the stack. Rows are decoded
    /// on demand from bytes that no later publication can change.
    pub(crate) fn ref_tables(&self) -> Result<RefTables, Error> {
        let (_, common) = self.physical_ref_tables_with(true)?;
        let Some(local) = &self.local else {
            return Ok(RefTables {
                common,
                local: None,
            });
        };
        let (_, local) = local.physical_ref_tables_with(true)?;
        if common.is_empty() || local.is_empty() {
            return Err(Error::InvalidList);
        }
        Ok(RefTables {
            common,
            local: Some(local),
        })
    }

    /// Open the unlinked physical stack's ref tables alongside the exact
    /// `tables.list` bytes that produced them.
    pub(crate) fn ref_tables_with_list(&self) -> Result<(Vec<u8>, RefTables), Error> {
        debug_assert!(self.local.is_none());
        let (list, common) = self.physical_ref_tables_with(true)?;
        Ok((
            list,
            RefTables {
                common,
                local: None,
            },
        ))
    }

    pub(super) fn physical_ref_tables(&self) -> Result<(Vec<u8>, Vec<RefTable>), Error> {
        self.physical_ref_tables_with(false)
    }

    fn physical_ref_tables_with(&self, read_only: bool) -> Result<(Vec<u8>, Vec<RefTable>), Error> {
        let dir = self.git.sub(DIR)?;
        let mut list = read(&dir, LIST)?;
        for _ in 0..16 {
            let opened = if read_only {
                self.open_ref_tables_read_only(&dir, &list)
            } else {
                self.open_ref_tables(&dir, &list)
            };
            match opened {
                Ok(tables) => return Ok((list, tables)),
                Err(error) if reload_after(&error) => {
                    let next = read(&dir, LIST)?;
                    if next == list {
                        return Err(error);
                    }
                    list = next;
                }
                Err(error) => return Err(error),
            }
        }
        Err(Error::ChangedStack)
    }

    fn open_ref_tables_read_only(&self, dir: &Anchor, list: &[u8]) -> Result<Vec<RefTable>, Error> {
        let mut tables = Vec::new();
        for name in super::table_names(list)? {
            tables.push(RefTable::open_read_only(dir, name, self.hash)?);
        }
        validate_stack(tables.iter().map(|table| table.header))?;
        Ok(tables)
    }

    fn open_ref_tables(&self, dir: &Anchor, list: &[u8]) -> Result<Vec<RefTable>, Error> {
        let mut tables = Vec::new();
        for name in super::table_names(list)? {
            tables.push(RefTable::open(
                name.to_vec(),
                super::read_table(dir, name)?,
                self.hash,
            )?);
        }
        validate_stack(tables.iter().map(|table| table.header))?;
        Ok(tables)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::reftable::{Entry, Record, Table, file};

    fn next(state: &mut u64) -> usize {
        *state = state
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        (*state >> 33) as usize
    }

    fn record_value(found: &Found) -> RefValue {
        match found {
            Found::Deletion => RefValue::Deletion,
            Found::Direct(oid, None) => RefValue::Direct(oid.as_bytes().to_vec()),
            Found::Direct(oid, Some(peeled)) => {
                RefValue::Peeled(oid.as_bytes().to_vec(), peeled.as_bytes().to_vec())
            }
            Found::Symbolic(target) => RefValue::Symbolic(target.clone()),
        }
    }

    /// Random stacks of up to 64 tables with small and large blocks. The
    /// complete decoder and merge are the oracle for listings and lookups.
    #[test]
    fn scans_agree_with_the_complete_decoder() -> Result<(), Error> {
        for seed in 0..120u64 {
            let mut state = seed;
            let hash = [Hash::Sha1, Hash::Sha256][seed as usize % 2];
            let width = [20, 32][seed as usize % 2];
            let tmp = tempfile::tempdir().map_err(crate::Error::from)?;
            std::fs::create_dir(tmp.path().join("reftable")).map_err(crate::Error::from)?;
            let universe: Vec<Vec<u8>> = (0..150)
                .map(|n| match n % 5 {
                    0 => format!("refs/bisect/b{n}"),
                    1 => format!("refs/heads/t{}/b{n}", n % 7),
                    2 => format!("refs/heads/t{}", n + 100),
                    3 => format!("refs/tags/v{n}"),
                    _ => format!("refs/remotes/origin/x{n}"),
                })
                .map(String::into_bytes)
                .collect();
            let mut list = String::new();
            let layers = if seed == 0 {
                64
            } else {
                1 + next(&mut state) as u64 % 4
            };
            for update in 1..=layers {
                let keep = 1 + next(&mut state) % 4;
                let mut refs: Vec<Entry> = Vec::new();
                for key in &universe {
                    if next(&mut state) % 4 >= keep {
                        continue;
                    }
                    let oid = vec![next(&mut state) as u8; width];
                    let value = match next(&mut state) % 8 {
                        0 => RefValue::Deletion,
                        1 => RefValue::Peeled(oid.clone(), oid),
                        2 => RefValue::Symbolic(b"refs/heads/main".to_vec()),
                        _ => RefValue::Direct(oid),
                    };
                    refs.push(Entry {
                        key: key.clone(),
                        record: Record::Ref { update, value },
                    });
                }
                refs.sort_by(|a, b| a.key.cmp(&b.key));
                let table = Table {
                    header: Header::unaligned(hash, update, update),
                    refs,
                    logs: vec![],
                };
                let limit = [None, Some(256), Some(1024)][next(&mut state) % 3];
                let name = format!("{update:04}.ref");
                std::fs::write(
                    tmp.path().join("reftable").join(&name),
                    file::encode_with_limit(&table, limit)?,
                )
                .map_err(crate::Error::from)?;
                list.push_str(&format!("{name}\n"));
            }
            std::fs::write(tmp.path().join("reftable/tables.list"), list)
                .map_err(crate::Error::from)?;
            let stack = Stack::open(tmp.path(), hash)?;
            let oracle: Vec<(Vec<u8>, RefValue)> = stack
                .snapshot()?
                .into_iter()
                .flat_map(|table| table.refs)
                .filter_map(|entry| match entry.record {
                    Record::Ref { value, .. } if value != RefValue::Deletion => {
                        Some((entry.key, value))
                    }
                    _ => None,
                })
                .collect();
            let tables = stack.ref_tables()?;
            for prefixes in [
                &[b"".as_slice()][..],
                &[b"refs/heads/"],
                &[b"refs/heads/t1"],
                &[b"refs/bisect/", b"refs/tags/v1"],
                &[b"refs/zz"],
            ] {
                let expected: Vec<_> = oracle
                    .iter()
                    .filter(|(name, _)| prefixes.iter().any(|p| name.starts_with(p)))
                    .cloned()
                    .collect();
                let rows = tables.rows(prefixes)?;
                let actual: Vec<_> = rows
                    .iter()
                    .map(|(name, value)| (name.to_vec(), record_value(value)))
                    .collect();
                assert_eq!(actual, expected, "seed {seed}");
            }
            for name in universe
                .iter()
                .map(Vec::as_slice)
                .chain([b"HEAD".as_slice()])
            {
                let expected = oracle.iter().find(|row| row.0 == name).map(|row| &row.1);
                let found = tables.find(name)?;
                assert_eq!(
                    found.as_ref().map(record_value).as_ref(),
                    expected,
                    "{seed}"
                );
            }
        }
        Ok(())
    }

    #[test]
    fn write_preimage_rejects_unordered_keys_and_replans_a_stale_list() -> Result<(), Error> {
        let tmp = tempfile::tempdir().map_err(crate::Error::from)?;
        let dir = tmp.path().join("reftable");
        std::fs::create_dir(&dir).map_err(crate::Error::from)?;
        std::fs::write(dir.join("tables.list"), b"").map_err(crate::Error::from)?;
        let stack = Stack::open(tmp.path(), Hash::Sha1)?;
        let change = |name: &[u8]| crate::reftable::Change {
            name: name.to_vec(),
            expected: None,
            value: RefValue::Direct(vec![1; 20]),
        };
        let (list, tables) = stack.ref_tables_with_list()?;
        stack.update(
            &[
                change(b"refs/heads/a"),
                change(b"refs/heads/y"),
                change(b"refs/heads/z"),
            ],
            &[],
        )?;
        let mut called = false;
        let script = stack.lock_script((list, tables), &BTreeSet::new())?;
        stack.update_scripting_observed(
            script,
            &[change(b"refs/heads/b")],
            &[],
            &[],
            true,
            || {
                called = true;
                Ok(())
            },
        )?;
        assert!(called);
        let mut current = stack.ref_tables()?;
        assert_eq!(current.rows(&[b"refs/heads/"])?.iter().count(), 4);
        current.validate_for_update(&BTreeSet::new())?;
        // Only the variable suffix bytes of these two non-restart keys differ.
        let bytes = &mut current.common[0].bytes;
        let y = bytes
            .iter()
            .position(|&b| b == b'y')
            .ok_or(FormatError::Key)?;
        let z = bytes
            .iter()
            .position(|&b| b == b'z')
            .ok_or(FormatError::Key)?;
        bytes.swap(y, z);
        assert!(current.validate_for_update(&BTreeSet::new()).is_err());

        let stale = stack.ref_tables_with_list()?;
        let name = b"refs/heads/a";
        let expected = RefValue::Direct(vec![1; 20]);
        let mut winner = change(name);
        winner.expected = Some(expected);
        winner.value = RefValue::Direct(vec![2; 20]);
        let log = crate::reftable::LogChange {
            name: name.to_vec(),
            value: Some(crate::reftable::LogUpdate {
                old: vec![1; 20],
                new: vec![2; 20],
                name: b"writer".to_vec(),
                email: b"writer@example.test".to_vec(),
                seconds: 1,
                offset_hhmm: 0,
                message: b"winner\n".to_vec(),
            }),
        };
        stack.update(std::slice::from_ref(&winner), std::slice::from_ref(&log))?;
        let mut loser = winner.clone();
        loser.value = RefValue::Direct(vec![3; 20]);
        let mut script = stack.lock_script(stale, &BTreeSet::new())?;
        // Warm the transaction cache after a competing writer replaced
        // the manifest. The losing CAS must see the winner's value.
        assert_eq!(script.lookup(name)?, Some(winner.value.clone()));
        called = false;
        let result = stack.update_scripting_observed(script, &[loser], &[], &[], true, || {
            called = true;
            Ok(())
        });
        assert!(matches!(result,Err(Error::Conflict(key)) if key == name));
        assert!(!called);
        let snapshot = stack.snapshot()?.ok_or(Error::InvalidList)?;
        assert!(snapshot.refs.iter().any(|entry| entry.key == name
            && matches!(&entry.record,Record::Ref {value,..} if value == &winner.value)));
        assert_eq!(snapshot.logs.len(), 1);
        assert_eq!(snapshot.logs[0].record, Record::Log(log.value));
        Ok(())
    }

    #[test]
    fn count_skips_unrequested_rows_and_validates_delete_inputs() -> Result<(), Error> {
        for n in [200, 2000] {
            let mut table = Table {
                header: Header::unaligned(Hash::Sha1, 1, 1),
                refs: Vec::new(),
                logs: Vec::new(),
            };
            for i in 0..n {
                let key = format!("refs/heads/b{i:04}").into_bytes();
                table.logs.push(Entry {
                    key: rgit_kernel::reftable::log_key(&key, 1)?,
                    record: Record::Log(None),
                });
                table.refs.push(Entry {
                    key,
                    record: Record::Ref {
                        update: 1,
                        value: RefValue::Direct(vec![1; 20]),
                    },
                });
            }
            let raw = file::encode(&table)?;
            let tables = RefTables {
                common: vec![RefTable::open(b"large.ref".to_vec(), raw, Hash::Sha1)?],
                local: None,
            };
            let page = tables.first_rows_under(b"", 100)?;
            assert_eq!(page.rows.len(), 116);
            assert_eq!(
                page.iter().nth(99).map(|r| r.0),
                Some(b"refs/heads/b0099".as_slice())
            );
            let names = BTreeSet::from([b"refs/heads/b0050".as_slice()]);
            let keys = tables.validate_for_update(&names)?;
            assert_eq!(keys[0].len(), 1);
        }
        Ok(())
    }

    /// Any flipped byte in a reference block gives an error or rows, never a
    /// panic, and truncation is always an error.
    #[test]
    fn damaged_tables_never_panic() -> Result<(), Error> {
        let refs = (0..40)
            .map(|n| Entry {
                key: format!("refs/heads/branch-{n:03}").into_bytes(),
                record: Record::Ref {
                    update: 1,
                    value: RefValue::Direct(vec![n; 20]),
                },
            })
            .collect();
        let bytes = file::encode_with_limit(
            &Table {
                header: Header::unaligned(Hash::Sha1, 1, 1),
                refs,
                logs: vec![],
            },
            Some(300),
        )?;
        let mut refused = 0;
        for at in 0..bytes.len() {
            for bit in 0..8 {
                let mut bad = bytes.clone();
                bad[at] ^= 1 << bit;
                assert_eq!(
                    file::validate(&bad, &BTreeSet::new()).is_ok(),
                    file::decode(&bad).is_ok(),
                    "{at}:{bit}"
                );
                let result = RefTable::open(b"bad.ref".to_vec(), bad, Hash::Sha1)
                    .and_then(|table| merged(&[table], &[b""], false).map(|rows| rows.rows.len()));
                refused += usize::from(result.is_err());
            }
            assert!(RefTable::open(b"bad.ref".to_vec(), bytes[..at].to_vec(), Hash::Sha1).is_err());
        }
        assert!(refused > bytes.len(), "{refused}");
        Ok(())
    }
}
