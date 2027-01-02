//! Index-only enumeration of every object ID stored in an object database
//! (including alternates), without opening or reading any `.pack` file.
//!
//! Used by `cat-file --batch-all-objects --batch-check=<format>` when the
//! format string only requires `%(objectname)` (and no object type, size, or
//! disk size) and no `--filter` is active.

use std::{
    cmp::Reverse,
    collections::{BTreeSet, BinaryHeap, VecDeque},
    fs::File,
    io::{self, Read, Seek, SeekFrom},
    sync::Arc,
};

use rgit_kernel::commit_graph::hash_version;

use super::{
    Error, HashKind, Index, Midx, ObjectDatabase, Oid, PACK_INDEX_LIMIT, PACK_LIMIT,
    header_scan::mark_all_shadowed, idx_oid, loose, oid_from_hex, open_pack_budget, pack,
    pack_name, read_optional, valid_idx,
};
use crate::{
    ObjectId,
    fsx::{Anchor, Kind},
};

const STREAM_OIDS_PER_CHUNK: usize = 4096;
/// Total RAM cap across all concurrent streaming OID chunk buffers during
/// multi-pack `cat-file --batch-all-objects` merges.
const STREAM_TOTAL_BUF_BUDGET: usize = 8 * 1024 * 1024;

#[inline]
fn lower_hex(byte: u8) -> bool {
    matches!(byte, b'0'..=b'9' | b'a'..=b'f')
}

/// Collect loose object IDs from `objects/[0-9a-f]{2}/[0-9a-f]{38|62}` without
/// opening or inflating any loose object file.
fn collect_loose_ids(objects: &Anchor, hash: HashKind, out: &mut Vec<Oid>) -> Result<(), Error> {
    let suffix_len = hash.byte_len() * 2 - 2;
    let mut hex = [0u8; 64];
    for (prefix, kind) in objects.read_dir_types(b"")? {
        if kind != Kind::Dir || prefix.len() != 2 || !prefix.iter().copied().all(lower_hex) {
            continue;
        }
        hex[..2].copy_from_slice(&prefix);
        let dir = objects.sub(&prefix)?;
        for (suffix, kind) in dir.read_dir_types(b"")? {
            if !matches!(kind, Kind::File { .. })
                || suffix.len() != suffix_len
                || !suffix.iter().copied().all(lower_hex)
            {
                continue;
            }
            hex[2..2 + suffix_len].copy_from_slice(&suffix);
            out.push(oid_from_hex(hash, &hex[..2 + suffix_len])?);
        }
    }
    Ok(())
}

/// Streaming, verified OID reader over a pack v2 `.idx` file.
/// Reads the OID table directly in bounded chunks (~80-128 KiB), validates
/// strict OID ordering and fanout counts on the fly, and verifies the full
/// file checksum and pack-hash filename on EOF without allocating the full
/// index or building a reverse offset map.
struct StreamIdxSource {
    pack_dir: Anchor,
    name: Vec<u8>,
    file: Option<File>,
    file_offset: u64,
    expected_len: u64,
    chunk_oids: usize,
    width: usize,
    expected_pack_hash: Oid,
    fanout: [u32; 256],
    counts: [u32; 256],
    digest: Option<loose::Checksum>,
    remaining_oids: usize,
    tail_bytes_before_trailer: u64,
    prev: Option<[u8; 32]>,
    buf: Vec<u8>,
    pos: usize,
    valid: usize,
    finished: bool,
}

impl StreamIdxSource {
    fn open(
        pack_dir: &Anchor,
        name: &[u8],
        hash: HashKind,
        chunk_oids: usize,
        budget: &mut u64,
    ) -> Result<Self, Error> {
        let expected_pack_hash = idx_oid(name, hash)?;
        let (mut file, meta) = pack_dir.open_read(name)?;
        if meta.len > (*budget).min(pack::MAX_POSITIONAL_INDEX_BYTES) {
            return Err(Error::Limit("repository file size"));
        }
        *budget -= meta.len;
        let width = hash.byte_len();
        let mut header = [0u8; 8 + pack::FANOUT_SIZE];
        file.read_exact(&mut header)?;
        let (count, _) = pack::positional_index_layout(&header, hash, meta.len)?;
        let mut fanout = [0u32; 256];
        for (i, slot) in fanout.iter_mut().enumerate() {
            *slot = pack::word(&header, 8 + i * 4)?;
        }
        let mut digest = loose::Checksum::new(hash);
        digest.update(&header);
        let tail_bytes_before_trailer = meta
            .len
            .checked_sub(header.len() as u64 + count as u64 * width as u64 + 2 * width as u64)
            .ok_or(Error::Malformed("pack index length"))?;
        let cap_oids = chunk_oids.clamp(1, STREAM_OIDS_PER_CHUNK);
        let alloc_oids = count.min(cap_oids).max(1);
        let mut source = Self {
            pack_dir: pack_dir.clone(),
            name: name.to_vec(),
            file: Some(file),
            file_offset: header.len() as u64,
            expected_len: meta.len,
            chunk_oids: cap_oids,
            width,
            expected_pack_hash,
            fanout,
            counts: [0u32; 256],
            digest: Some(digest),
            remaining_oids: count,
            tail_bytes_before_trailer,
            prev: None,
            buf: vec![0u8; alloc_oids * width],
            pos: 0,
            valid: 0,
            finished: false,
        };
        source.refill()?;
        // If the entire index fit in the first chunk, verify trailer now and
        // release the file descriptor immediately so tiny promisor packs hold 0 FDs.
        if source.remaining_oids == 0 {
            source.finish_and_verify()?;
            source.file = None;
        }
        Ok(source)
    }

    fn has_open_file(&self) -> bool {
        self.file.is_some()
    }

    fn close_file(&mut self) {
        self.file = None;
    }

    fn ensure_open(&mut self) -> Result<(), Error> {
        if self.file.is_some() {
            return Ok(());
        }
        let (mut file, meta) = self.pack_dir.open_read(&self.name)?;
        if meta.len != self.expected_len {
            return Err(Error::Checksum("object index"));
        }
        file.seek(SeekFrom::Start(self.file_offset))?;
        self.file = Some(file);
        Ok(())
    }

    fn finish_and_verify(&mut self) -> Result<(), Error> {
        if self.finished {
            return Ok(());
        }
        self.finished = true;
        self.ensure_open()?;
        let mut total = 0u32;
        for (i, &c) in self.counts.iter().enumerate() {
            total = total
                .checked_add(c)
                .ok_or(Error::Malformed("object index fanout"))?;
            if self.fanout[i] != total {
                return Err(Error::Malformed("object index fanout"));
            }
        }
        let mut digest = self
            .digest
            .take()
            .ok_or(Error::Malformed("object index checksum state"))?;
        let file = self
            .file
            .as_mut()
            .ok_or(Error::Malformed("object index file handle"))?;
        let mut rem = self.tail_bytes_before_trailer;
        let mut scratch = [0u8; 4096];
        while rem != 0 {
            let n = rem.min(scratch.len() as u64) as usize;
            file.read_exact(&mut scratch[..n])?;
            digest.update(&scratch[..n]);
            rem -= n as u64;
            self.file_offset += n as u64;
        }
        let w = self.width;
        let mut trailer = [0u8; 64];
        file.read_exact(&mut trailer[..2 * w])?;
        self.file_offset += (2 * w) as u64;
        digest.update(&trailer[..w]);
        if &trailer[..w] != self.expected_pack_hash.as_bytes() {
            return Err(Error::Checksum("pack index name"));
        }
        let computed = digest.finish()?;
        if computed.as_bytes() != &trailer[w..2 * w] || file.read(&mut [0u8; 1])? != 0 {
            return Err(Error::Checksum("object index"));
        }
        self.file = None;
        Ok(())
    }

    fn refill(&mut self) -> Result<(), Error> {
        if self.remaining_oids == 0 {
            self.pos = 0;
            self.valid = 0;
            self.finish_and_verify()?;
            return Ok(());
        }
        self.ensure_open()?;
        let n = self.remaining_oids.min(self.chunk_oids);
        let bytes_len = n * self.width;
        if self.buf.len() < bytes_len {
            self.buf.resize(bytes_len, 0);
        }
        let block = &mut self.buf[..bytes_len];
        let file = self
            .file
            .as_mut()
            .ok_or(Error::Malformed("object index file handle"))?;
        file.read_exact(block)?;
        self.file_offset += bytes_len as u64;
        if let Some(digest) = &mut self.digest {
            digest.update(block);
        }
        let w = self.width;
        let mut prev = self.prev.as_ref().map(|p| &p[..w]);
        for chunk in block.chunks_exact(w) {
            if let Some(p) = prev
                && p >= chunk
            {
                return Err(Error::Malformed("object index OID ordering"));
            }
            prev = Some(chunk);
            self.counts[usize::from(chunk[0])] = self.counts[usize::from(chunk[0])]
                .checked_add(1)
                .ok_or(Error::Malformed("object index fanout"))?;
        }
        let mut last = [0u8; 32];
        last[..w].copy_from_slice(&block[bytes_len - w..]);
        self.prev = Some(last);
        self.remaining_oids -= n;
        self.pos = 0;
        self.valid = bytes_len;
        Ok(())
    }

    fn needs_refill_on_advance(&self) -> bool {
        self.pos + self.width >= self.valid
    }

    fn current(&self) -> Option<&[u8]> {
        if self.pos < self.valid {
            Some(&self.buf[self.pos..self.pos + self.width])
        } else {
            None
        }
    }

    fn advance(&mut self) -> Result<(), Error> {
        self.pos += self.width;
        if self.pos >= self.valid {
            self.refill()?;
        }
        Ok(())
    }

    fn drain_all(
        &mut self,
        visit: &mut impl FnMut(&[u8]) -> Result<(), crate::Error>,
    ) -> Result<(), crate::Error> {
        while self.pos < self.valid {
            visit(&self.buf[self.pos..self.valid])?;
            self.pos = self.valid;
            self.refill()?;
        }
        Ok(())
    }
}

/// Streaming, verified OID reader over a MIDX file (v1 or v2) whose chunks are
/// in the standard `PNAM -> OIDF -> OIDL` order.
struct StreamMidxSource {
    pack_dir: Anchor,
    name: Vec<u8>,
    file: Option<File>,
    file_offset: u64,
    expected_len: u64,
    chunk_oids: usize,
    width: usize,
    expected_checksum: Option<Oid>,
    fanout: [u32; 256],
    counts: [u32; 256],
    digest: Option<loose::Checksum>,
    remaining_oids: usize,
    tail_bytes_before_trailer: u64,
    prev: Option<[u8; 32]>,
    buf: Vec<u8>,
    pos: usize,
    valid: usize,
    finished: bool,
}

struct OpenedMidxStream {
    names: Vec<Vec<u8>>,
    stream: StreamMidxSource,
}

impl StreamMidxSource {
    /// Attempt to open a MIDX file for streaming OID enumeration, returning
    /// its pack names and either a streaming source or `Ok(None)` when the
    /// chunk layout is non-standard and should fall back to `Midx::parse`.
    fn try_open(
        pack_dir: &Anchor,
        name: &[u8],
        hash: HashKind,
        pack_limit: usize,
        expected_checksum: Option<Oid>,
        chunk_oids: usize,
        budget: &mut u64,
    ) -> Result<Option<OpenedMidxStream>, Error> {
        let (mut file, meta) = pack_dir.open_read(name)?;
        if meta.len > (*budget).min(pack::MAX_POSITIONAL_INDEX_BYTES) {
            return Err(Error::Limit("repository file size"));
        }
        let width = hash.byte_len();
        let body_len = meta
            .len
            .checked_sub(width as u64)
            .ok_or(Error::Malformed("multi-pack-index trailer"))?;
        let mut head = [0u8; 12];
        if body_len < head.len() as u64 {
            return Err(Error::Malformed("multi-pack-index header"));
        }
        file.read_exact(&mut head)?;
        let &[b'M', b'I', b'D', b'X', version, h, chunk_count, bases, ..] = &head else {
            return Err(Error::Malformed("multi-pack-index header"));
        };
        if !matches!(version, 1 | 2) || bases != 0 {
            return Err(Error::Unsupported(
                "multi-pack-index version or base indexes",
            ));
        }
        if h != hash_version(hash) {
            return Err(Error::Malformed("multi-pack-index hash type"));
        }
        let packs = pack::word(&head, 8)? as usize;
        if packs > pack_limit {
            return Err(Error::Limit("pack count"));
        }
        let chunk_count = usize::from(chunk_count);
        let table_bytes_len = (chunk_count + 1) * 12;
        let table_end = 12 + table_bytes_len as u64;
        if table_end > body_len {
            return Err(Error::Malformed("multi-pack-index chunk table"));
        }
        let mut table = vec![0u8; table_bytes_len];
        file.read_exact(&mut table)?;
        let mut digest = loose::Checksum::new(hash);
        digest.update(&head);
        digest.update(&table);

        let mut expected_off = table_end;
        let mut pnam = None;
        let mut oidf = None;
        let mut oidl = None;
        let mut ooff = None;
        let mut loff = None;
        let mut seen_ids = BTreeSet::new();
        for row in 0..chunk_count {
            let at = row * 12;
            let id = pack::word(&table, at)?;
            let start = pack::wide(&table, at + 4)?;
            let end = pack::wide(&table, at + 16)?;
            if id == 0
                || start != expected_off
                || end < start
                || end > body_len
                || !seen_ids.insert(id)
            {
                return Err(Error::Malformed("multi-pack-index chunk boundaries"));
            }
            match &table[at..at + 4] {
                b"PNAM" => pnam = Some(start..end),
                b"OIDF" => oidf = Some(start..end),
                b"OIDL" => oidl = Some(start..end),
                b"OOFF" => ooff = Some(start..end),
                b"LOFF" => loff = Some(start..end),
                _ => {}
            }
            expected_off = end;
        }
        if expected_off != body_len || pack::word(&table, chunk_count * 12)? != 0 {
            return Err(Error::Malformed("multi-pack-index chunk terminator"));
        }
        let (Some(pnam), Some(oidf), Some(oidl), Some(ooff)) = (pnam, oidf, oidl, ooff) else {
            return Err(Error::Malformed("missing multi-pack-index chunk"));
        };
        // Standard Git MIDX chunk order: PNAM immediately followed by OIDF, then OIDL.
        if pnam.start != table_end || oidf.start != pnam.end || oidl.start != oidf.end {
            return Ok(None);
        }
        if oidf.end - oidf.start != pack::FANOUT_SIZE as u64 {
            return Err(Error::Malformed("object index fanout"));
        }
        let pnam_len = pnam.end - pnam.start;
        if pnam_len > (packs as u64).saturating_mul(256).saturating_add(4) {
            return Err(Error::Malformed("multi-pack-index pack name"));
        }
        let mut pnam_bytes = vec![0u8; pnam_len as usize];
        file.read_exact(&mut pnam_bytes)?;
        digest.update(&pnam_bytes);
        let names = Midx::parse_names_checked(&pnam_bytes, packs, version, hash)?;

        let mut fanout_raw = [0u8; pack::FANOUT_SIZE];
        file.read_exact(&mut fanout_raw)?;
        digest.update(&fanout_raw);
        let count = pack::positional_object_count(&fanout_raw)?;
        if Some(oidl.end - oidl.start) != (count as u64).checked_mul(width as u64) {
            return Err(Error::Malformed("object index OID table"));
        }
        if Some(ooff.end - ooff.start) != (count as u64).checked_mul(8) {
            return Err(Error::Malformed("multi-pack-index OOFF size"));
        }
        if let Some(loff) = loff {
            let loff_len = loff.end - loff.start;
            if loff_len % 8 != 0 || loff_len / 8 > count as u64 {
                return Err(Error::Malformed("multi-pack-index LOFF size"));
            }
        }
        let mut fanout = [0u32; 256];
        for (i, slot) in fanout.iter_mut().enumerate() {
            *slot = pack::word(&fanout_raw, i * 4)?;
        }
        let tail_bytes_before_trailer = body_len
            .checked_sub(oidl.end)
            .ok_or(Error::Malformed("multi-pack-index chunk boundaries"))?;
        *budget -= meta.len;
        let cap_oids = chunk_oids.clamp(1, STREAM_OIDS_PER_CHUNK);
        let alloc_oids = count.min(cap_oids).max(1);
        let mut source = Self {
            pack_dir: pack_dir.clone(),
            name: name.to_vec(),
            file: Some(file),
            file_offset: oidl.start,
            expected_len: meta.len,
            chunk_oids: cap_oids,
            width,
            expected_checksum,
            fanout,
            counts: [0u32; 256],
            digest: Some(digest),
            remaining_oids: count,
            tail_bytes_before_trailer,
            prev: None,
            buf: vec![0u8; alloc_oids * width],
            pos: 0,
            valid: 0,
            finished: false,
        };
        source.refill()?;
        if source.remaining_oids == 0 {
            source.finish_and_verify()?;
            source.file = None;
        }
        Ok(Some(OpenedMidxStream {
            names,
            stream: source,
        }))
    }

    fn has_open_file(&self) -> bool {
        self.file.is_some()
    }

    fn close_file(&mut self) {
        self.file = None;
    }

    fn ensure_open(&mut self) -> Result<(), Error> {
        if self.file.is_some() {
            return Ok(());
        }
        let (mut file, meta) = self.pack_dir.open_read(&self.name)?;
        if meta.len != self.expected_len {
            return Err(Error::Checksum("object index"));
        }
        file.seek(SeekFrom::Start(self.file_offset))?;
        self.file = Some(file);
        Ok(())
    }

    fn finish_and_verify(&mut self) -> Result<(), Error> {
        if self.finished {
            return Ok(());
        }
        self.finished = true;
        self.ensure_open()?;
        let mut total = 0u32;
        for (i, &c) in self.counts.iter().enumerate() {
            total = total
                .checked_add(c)
                .ok_or(Error::Malformed("object index fanout"))?;
            if self.fanout[i] != total {
                return Err(Error::Malformed("object index fanout"));
            }
        }
        let mut digest = self
            .digest
            .take()
            .ok_or(Error::Malformed("multi-pack-index checksum state"))?;
        let file = self
            .file
            .as_mut()
            .ok_or(Error::Malformed("multi-pack-index file handle"))?;
        let mut rem = self.tail_bytes_before_trailer;
        let mut scratch = [0u8; 4096];
        while rem != 0 {
            let n = rem.min(scratch.len() as u64) as usize;
            file.read_exact(&mut scratch[..n])?;
            digest.update(&scratch[..n]);
            rem -= n as u64;
            self.file_offset += n as u64;
        }
        let w = self.width;
        let mut trailer = [0u8; 32];
        file.read_exact(&mut trailer[..w])?;
        self.file_offset += w as u64;
        if let Some(expected) = self.expected_checksum
            && expected.as_bytes() != &trailer[..w]
        {
            return Err(Error::Checksum("multi-pack-index chain"));
        }
        let computed = digest.finish()?;
        if computed.as_bytes() != &trailer[..w] || file.read(&mut [0u8; 1])? != 0 {
            return Err(Error::Checksum("object index"));
        }
        self.file = None;
        Ok(())
    }

    fn refill(&mut self) -> Result<(), Error> {
        if self.remaining_oids == 0 {
            self.pos = 0;
            self.valid = 0;
            self.finish_and_verify()?;
            return Ok(());
        }
        self.ensure_open()?;
        let n = self.remaining_oids.min(self.chunk_oids);
        let bytes_len = n * self.width;
        if self.buf.len() < bytes_len {
            self.buf.resize(bytes_len, 0);
        }
        let block = &mut self.buf[..bytes_len];
        let file = self
            .file
            .as_mut()
            .ok_or(Error::Malformed("multi-pack-index file handle"))?;
        file.read_exact(block)?;
        self.file_offset += bytes_len as u64;
        if let Some(digest) = &mut self.digest {
            digest.update(block);
        }
        let w = self.width;
        let mut prev = self.prev.as_ref().map(|p| &p[..w]);
        for chunk in block.chunks_exact(w) {
            if let Some(p) = prev
                && p >= chunk
            {
                return Err(Error::Malformed("object index OID ordering"));
            }
            prev = Some(chunk);
            self.counts[usize::from(chunk[0])] = self.counts[usize::from(chunk[0])]
                .checked_add(1)
                .ok_or(Error::Malformed("object index fanout"))?;
        }
        let mut last = [0u8; 32];
        last[..w].copy_from_slice(&block[bytes_len - w..]);
        self.prev = Some(last);
        self.remaining_oids -= n;
        self.pos = 0;
        self.valid = bytes_len;
        Ok(())
    }

    fn needs_refill_on_advance(&self) -> bool {
        self.pos + self.width >= self.valid
    }

    fn current(&self) -> Option<&[u8]> {
        if self.pos < self.valid {
            Some(&self.buf[self.pos..self.pos + self.width])
        } else {
            None
        }
    }

    fn advance(&mut self) -> Result<(), Error> {
        self.pos += self.width;
        if self.pos >= self.valid {
            self.refill()?;
        }
        Ok(())
    }

    fn drain_all(
        &mut self,
        visit: &mut impl FnMut(&[u8]) -> Result<(), crate::Error>,
    ) -> Result<(), crate::Error> {
        while self.pos < self.valid {
            visit(&self.buf[self.pos..self.valid])?;
            self.pos = self.valid;
            self.refill()?;
        }
        Ok(())
    }
}

enum SortedIdSource {
    Loose {
        ids: Vec<Oid>,
        pos: usize,
    },
    Idx(Box<StreamIdxSource>),
    MidxStream(Box<StreamMidxSource>),
    MidxParsed {
        midx: Box<Midx>,
        hash: HashKind,
        pos: usize,
    },
}

impl SortedIdSource {
    fn has_open_file(&self) -> bool {
        match self {
            Self::Idx(idx) => idx.has_open_file(),
            Self::MidxStream(midx) => midx.has_open_file(),
            Self::Loose { .. } | Self::MidxParsed { .. } => false,
        }
    }

    fn close_file(&mut self) {
        match self {
            Self::Idx(idx) => idx.close_file(),
            Self::MidxStream(midx) => midx.close_file(),
            Self::Loose { .. } | Self::MidxParsed { .. } => {}
        }
    }

    fn needs_refill_on_advance(&self) -> bool {
        match self {
            Self::Idx(idx) => idx.needs_refill_on_advance(),
            Self::MidxStream(midx) => midx.needs_refill_on_advance(),
            Self::Loose { .. } | Self::MidxParsed { .. } => false,
        }
    }

    fn current(&self) -> Option<&[u8]> {
        match self {
            Self::Loose { ids, pos } => ids.get(*pos).map(Oid::as_bytes),
            Self::Idx(idx) => idx.current(),
            Self::MidxStream(midx) => midx.current(),
            Self::MidxParsed { midx, hash, pos } => {
                let w = hash.byte_len();
                let oids = midx.oid_bytes();
                if *pos < oids.len() {
                    Some(&oids[*pos..*pos + w])
                } else {
                    None
                }
            }
        }
    }

    fn advance(&mut self) -> Result<(), Error> {
        match self {
            Self::Loose { pos, .. } => {
                *pos += 1;
                Ok(())
            }
            Self::Idx(idx) => idx.advance(),
            Self::MidxStream(midx) => midx.advance(),
            Self::MidxParsed { hash, pos, .. } => {
                *pos += hash.byte_len();
                Ok(())
            }
        }
    }

    fn drain_all(
        &mut self,
        visit: &mut impl FnMut(&[u8]) -> Result<(), crate::Error>,
    ) -> Result<(), crate::Error> {
        match self {
            Self::Loose { ids, pos } => {
                for &oid in &ids[*pos..] {
                    visit(oid.as_bytes())?;
                }
                *pos = ids.len();
                Ok(())
            }
            Self::Idx(idx) => idx.drain_all(visit),
            Self::MidxStream(midx) => midx.drain_all(visit),
            Self::MidxParsed { midx, pos, .. } => {
                let oids = midx.oid_bytes();
                visit(&oids[*pos..])?;
                *pos = oids.len();
                Ok(())
            }
        }
    }
}

fn open_pack_dir_sources(
    objects: &Anchor,
    hash: HashKind,
    sources: &mut Vec<SortedIdSource>,
    unordered: Option<&mut Vec<Vec<u8>>>,
    open_limit: usize,
    open_queue: &mut VecDeque<usize>,
    budget: &mut u64,
) -> Result<(), Error> {
    if objects.lstat(b"pack")?.is_none() {
        return Ok(());
    }
    let pack_dir = objects.sub(b"pack")?;
    let mut covered_by_midx = BTreeSet::new();
    let mut midx_pack_count = 0usize;

    let offsets_needed = unordered.is_some();
    let open_midx_layer = |name: &[u8],
                           pack_limit: usize,
                           expected_checksum: Option<Oid>,
                           chunk_oids: usize,
                           covered: &mut BTreeSet<Vec<u8>>,
                           midx_packs: &mut usize,
                           sources: &mut Vec<SortedIdSource>,
                           open_queue: &mut VecDeque<usize>,
                           budget: &mut u64|
     -> Result<(), Error> {
        if !offsets_needed {
            while open_queue.len() >= open_limit {
                if let Some(old) = open_queue.pop_front() {
                    sources[old].close_file();
                }
            }
            if let Some(OpenedMidxStream { names, stream }) = StreamMidxSource::try_open(
                &pack_dir,
                name,
                hash,
                pack_limit,
                expected_checksum,
                chunk_oids,
                budget,
            )? {
                for pack_idx in names {
                    if !covered.insert(pack_idx) {
                        return Err(Error::Malformed("duplicate multi-pack-index pack"));
                    }
                    *midx_packs += 1;
                }
                let still_open = stream.has_open_file();
                let idx = sources.len();
                sources.push(SortedIdSource::MidxStream(Box::new(stream)));
                if still_open {
                    open_queue.push_back(idx);
                }
                return Ok(());
            }
        }
        let max_bytes = usize::try_from((*budget).min(PACK_INDEX_LIMIT as u64)).unwrap_or(0);
        let bytes = super::super::midx::read(&pack_dir, name, hash, max_bytes)?
            .ok_or(Error::Malformed("missing multi-pack-index layer"))?;
        *budget -= bytes.len() as u64;
        if let Some(expected) = expected_checksum
            && !bytes.ends_with(expected.as_bytes())
        {
            return Err(Error::Checksum("multi-pack-index chain"));
        }
        let midx = Midx::parse(hash, bytes, pack_limit)?;
        for pack_idx in &midx.names {
            if !covered.insert(pack_idx.clone()) {
                return Err(Error::Malformed("duplicate multi-pack-index pack"));
            }
            *midx_packs += 1;
        }
        sources.push(SortedIdSource::MidxParsed {
            midx: Box::new(midx),
            hash,
            pos: 0,
        });
        Ok(())
    };

    if let Some(chain) = read_optional(
        &pack_dir,
        b"multi-pack-index.d/multi-pack-index-chain",
        PACK_LIMIT * (hash.byte_len() * 2 + 1),
    )? {
        let chain_lines: Vec<&[u8]> = chain
            .strip_suffix(b"\n")
            .unwrap_or(&chain)
            .split(|&b| b == b'\n')
            .collect();
        let layer_chunk_oids = (STREAM_TOTAL_BUF_BUDGET
            / (chain_lines.len().max(1) * hash.byte_len()))
        .clamp(32, STREAM_OIDS_PER_CHUNK);
        let mut remaining_packs = PACK_LIMIT;
        for hex in chain_lines {
            let expected = oid_from_hex(hash, hex)?;
            let name = [
                b"multi-pack-index.d/multi-pack-index-".as_slice(),
                hex,
                b".midx",
            ]
            .concat();
            let before = midx_pack_count;
            open_midx_layer(
                &name,
                remaining_packs,
                Some(expected),
                layer_chunk_oids,
                &mut covered_by_midx,
                &mut midx_pack_count,
                sources,
                open_queue,
                budget,
            )?;
            remaining_packs -= midx_pack_count - before;
        }
    } else if pack_dir.lstat(b"multi-pack-index")?.is_some() {
        open_midx_layer(
            b"multi-pack-index",
            PACK_LIMIT,
            None,
            STREAM_OIDS_PER_CHUNK,
            &mut covered_by_midx,
            &mut midx_pack_count,
            sources,
            open_queue,
            budget,
        )?;
    }

    let mut on_disk_idxs = Vec::new();
    let mut total_disk = 0usize;
    for (name, kind) in pack_dir.read_dir_types(b"")? {
        if valid_idx(&name, hash) || covered_by_midx.contains(&name) {
            if !matches!(kind, Kind::File { .. }) {
                return Err(Error::Malformed("non-regular pack index"));
            }
            total_disk += 1;
            if total_disk > PACK_LIMIT {
                return Err(Error::Limit("pack count"));
            }
            if !covered_by_midx.contains(&name) {
                on_disk_idxs.push(name);
            }
        }
    }
    if midx_pack_count + on_disk_idxs.len() > PACK_LIMIT {
        return Err(Error::Limit("pack count"));
    }
    if let Some(names) = unordered {
        names.extend(on_disk_idxs);
        return Ok(());
    }
    let total_sources = sources.len() + on_disk_idxs.len();
    let idx_chunk_oids = (STREAM_TOTAL_BUF_BUDGET / (total_sources.max(1) * hash.byte_len()))
        .clamp(32, STREAM_OIDS_PER_CHUNK);
    for idx_name in on_disk_idxs {
        while open_queue.len() >= open_limit {
            if let Some(old) = open_queue.pop_front() {
                sources[old].close_file();
            }
        }
        let stream = StreamIdxSource::open(&pack_dir, &idx_name, hash, idx_chunk_oids, budget)?;
        let still_open = stream.has_open_file();
        let idx = sources.len();
        sources.push(SortedIdSource::Idx(Box::new(stream)));
        if still_open {
            open_queue.push_back(idx);
        }
    }
    Ok(())
}

fn scan_sorted_with_limits(
    db: &ObjectDatabase,
    open_limit: usize,
    mut budget: u64,
    visit: &mut impl FnMut(&[u8]) -> Result<(), crate::Error>,
) -> Result<usize, crate::Error> {
    let hash = db.kind;
    let width = hash.byte_len();
    let open_limit = open_limit.max(1);
    let mut loose = Vec::new();
    let mut sources = Vec::new();
    let mut open_queue = VecDeque::new();
    let mut max_open = 0usize;

    for store in std::iter::once(db).chain(db.alternates.iter().map(Arc::as_ref)) {
        collect_loose_ids(&store.objects, hash, &mut loose)?;
        open_pack_dir_sources(
            &store.objects,
            hash,
            &mut sources,
            None,
            open_limit,
            &mut open_queue,
            &mut budget,
        )?;
        max_open = max_open.max(open_queue.len());
    }
    if !loose.is_empty() {
        loose.sort_unstable();
        loose.dedup();
        sources.push(SortedIdSource::Loose { ids: loose, pos: 0 });
    }

    match sources.as_mut_slice() {
        [] => Ok(max_open),
        [single] => {
            single.drain_all(visit)?;
            Ok(max_open)
        }
        many => {
            let mut heap: BinaryHeap<Reverse<([u8; 32], usize)>> =
                BinaryHeap::with_capacity(many.len());
            for (idx, source) in many.iter().enumerate() {
                if let Some(bytes) = source.current() {
                    let mut key = [0u8; 32];
                    key[..width].copy_from_slice(bytes);
                    heap.push(Reverse((key, idx)));
                }
            }
            let mut last_emitted: Option<[u8; 32]> = None;
            while let Some(Reverse((key, idx))) = heap.pop() {
                if last_emitted != Some(key) {
                    last_emitted = Some(key);
                    visit(&key[..width])?;
                }
                if many[idx].needs_refill_on_advance() && !many[idx].has_open_file() {
                    while open_queue.len() >= open_limit {
                        if let Some(old) = open_queue.pop_front() {
                            many[old].close_file();
                        }
                    }
                }
                let was_open = many[idx].has_open_file();
                many[idx].advance()?;
                let is_open = many[idx].has_open_file();
                if !was_open && is_open {
                    open_queue.push_back(idx);
                } else if was_open && !is_open {
                    if let Some(pos) = open_queue.iter().position(|&s| s == idx) {
                        open_queue.remove(pos);
                    }
                } else if is_open && open_queue.back() != Some(&idx) {
                    if let Some(pos) = open_queue.iter().position(|&s| s == idx) {
                        open_queue.remove(pos);
                    }
                    open_queue.push_back(idx);
                }
                max_open = max_open.max(open_queue.len());
                if let Some(bytes) = many[idx].current() {
                    let mut next_key = [0u8; 32];
                    next_key[..width].copy_from_slice(bytes);
                    heap.push(Reverse((next_key, idx)));
                }
            }
            Ok(max_open)
        }
    }
}

fn scan_sorted(
    db: &ObjectDatabase,
    visit: &mut impl FnMut(&[u8]) -> Result<(), crate::Error>,
) -> Result<(), crate::Error> {
    let _ = scan_sorted_with_limits(
        db,
        open_pack_budget(),
        pack::MAX_POSITIONAL_INDEX_BYTES,
        visit,
    )?;
    Ok(())
}

/// Unordered ID-only listing for local stores with physical `.idx` files:
/// loose objects first, then each pack from newest to oldest in pack offset
/// order, without opening or reading any `.pack` file.
fn try_scan_unordered_local(
    db: &ObjectDatabase,
    visit: &mut impl FnMut(ObjectId) -> Result<(), crate::Error>,
) -> Result<bool, crate::Error> {
    if !db.alternates.is_empty() {
        return Ok(false);
    }
    let hash = db.kind;
    let mut loose = Vec::new();
    collect_loose_ids(&db.objects, hash, &mut loose)?;
    loose.sort_unstable();
    loose.dedup();

    let mut idx_slots = Vec::new();
    let pack_dir = if db.objects.lstat(b"pack")?.is_some() {
        let pack_dir = db.objects.sub(b"pack")?;
        // If any MIDX references a pack without a physical `.idx` on disk,
        // fall back to the general streaming scan.
        let mut on_disk = BTreeSet::new();
        for (name, kind) in pack_dir.read_dir_types(b"")? {
            if valid_idx(&name, hash) {
                if !matches!(kind, Kind::File { .. }) {
                    return Err(Error::Malformed("non-regular pack index").into());
                }
                on_disk.insert(name);
                if on_disk.len() > PACK_LIMIT {
                    return Err(Error::Limit("pack count").into());
                }
            }
        }
        if pack_dir
            .lstat(b"multi-pack-index.d/multi-pack-index-chain")?
            .is_some()
        {
            return Ok(false);
        }
        if pack_dir.lstat(b"multi-pack-index")?.is_some() {
            let refs: BTreeSet<&[u8]> = on_disk.iter().map(Vec::as_slice).collect();
            if !Midx::covered_by_indexes(&pack_dir, hash, &refs)? {
                return Ok(false);
            }
        }
        for idx_name in on_disk {
            let pname = pack_name(&idx_name)?;
            let mtime = match pack_dir.lstat(&pname)? {
                Some(meta) => meta.mtime,
                None => {
                    pack_dir
                        .lstat(&idx_name)?
                        .ok_or(Error::Malformed("missing pack index"))?
                        .mtime
                }
            };
            idx_slots.push((Reverse(mtime), pname, idx_name));
        }
        idx_slots.sort_unstable();
        Some(pack_dir)
    } else {
        None
    };

    for &id in &loose {
        visit(id.into())?;
    }
    let Some(pack_dir) = pack_dir else {
        return Ok(true);
    };
    let mut indexes: Vec<Index> = Vec::with_capacity(idx_slots.len());
    for (_, _, idx_name) in &idx_slots {
        let bytes = pack::read_index(&pack_dir, idx_name, hash, PACK_INDEX_LIMIT)?
            .ok_or(Error::Malformed("missing pack index"))?;
        let index = Index::parse(hash, bytes)?;
        if index.pack_hash() != idx_oid(idx_name, hash)? {
            return Err(Error::Checksum("pack index name").into());
        }
        indexes.push(index);
    }
    let index_refs: Vec<&Index> = indexes.iter().collect();
    let (shadows, _) = mark_all_shadowed(&index_refs, &loose, hash.byte_len());
    for (index, shadow) in indexes.iter().zip(&shadows) {
        for order in 0..index.object_count() {
            let row = index.row_at_order(order);
            if !shadow.contains(row) {
                visit(index.oid_at_row(row)?.into())?;
            }
        }
    }
    Ok(true)
}

/// Mixed stores and incremental indexes can include packs without a
/// physical .idx. Use their MIDX locations to preserve physical ordering.
fn scan_unordered_mixed(
    db: &ObjectDatabase,
    visit: &mut impl FnMut(ObjectId) -> Result<(), crate::Error>,
) -> Result<(), crate::Error> {
    let hash = db.kind;
    let mut loose = Vec::new();
    let mut packs = Vec::new();
    for store in std::iter::once(db).chain(db.alternates.iter().map(Arc::as_ref)) {
        collect_loose_ids(&store.objects, hash, &mut loose)?;
        if store.objects.lstat(b"pack")?.is_none() {
            continue;
        }
        let dir = store.objects.sub(b"pack")?;
        let mut layers = Vec::new();
        let mut names = Vec::new();
        let mut open_queue = VecDeque::new();
        let mut budget = pack::MAX_POSITIONAL_INDEX_BYTES;
        open_pack_dir_sources(
            &store.objects,
            hash,
            &mut layers,
            Some(&mut names),
            open_pack_budget(),
            &mut open_queue,
            &mut budget,
        )?;
        let mut enqueue = |name: &[u8], ids: Vec<Oid>| -> Result<(), Error> {
            let pack = pack_name(name)?;
            let mtime = dir.lstat(&pack)?.or(dir.lstat(name)?).map(|m| m.mtime);
            packs.push((Reverse(mtime), pack, ids));
            Ok(())
        };
        for source in layers {
            let SortedIdSource::MidxParsed { midx, .. } = source else {
                return Err(Error::Malformed("missing MIDX locations").into());
            };
            let mut groups = vec![Vec::new(); midx.names.len()];
            for (row, bytes) in midx.oid_bytes().chunks_exact(hash.byte_len()).enumerate() {
                let (slot, offset) = midx.location(row)?;
                let id = Oid::from_bytes(hash, bytes).map_err(Error::from)?;
                groups
                    .get_mut(slot)
                    .ok_or(Error::Malformed("MIDX pack number"))?
                    .push((offset, id));
            }
            for (name, mut rows) in midx.names.iter().zip(groups) {
                rows.sort_unstable();
                enqueue(name, rows.into_iter().map(|(_, id)| id).collect())?;
            }
        }
        for name in names {
            let bytes = pack::read_index(&dir, &name, hash, PACK_INDEX_LIMIT)?
                .ok_or(Error::Malformed("missing pack index"))?;
            let index = Index::parse(hash, bytes)?;
            if index.pack_hash() != idx_oid(&name, hash)? {
                return Err(Error::Checksum("pack index name").into());
            }
            let ids = (0..index.object_count())
                .map(|i| index.oid_at_row(index.row_at_order(i)))
                .collect::<Result<_, _>>()?;
            enqueue(&name, ids)?;
        }
    }
    loose.sort_unstable();
    packs.sort_by(|a, b| (&a.0, &a.1).cmp(&(&b.0, &b.1)));
    let mut seen = BTreeSet::new();
    for id in loose
        .into_iter()
        .chain(packs.into_iter().flat_map(|(_, _, ids)| ids))
    {
        if seen.insert(id) {
            visit(id.into())?;
        }
    }
    Ok(())
}

impl crate::Repository {
    /// Visit the object ID of every distinct stored object (including
    /// configured and environment alternates) directly from `.idx` / MIDX OID
    /// tables and loose directories without opening or reading any `.pack`
    /// file.
    ///
    /// With `ordered`, objects arrive in ascending OID order via a bounded-memory
    /// streaming merge. Otherwise loose objects come first, followed by each
    /// pack from newest to oldest in pack offset order (derived from `.idx`).
    pub fn scan_object_ids(
        &self,
        ordered: bool,
        visit: &mut dyn FnMut(ObjectId) -> io::Result<()>,
    ) -> Result<(), crate::Error> {
        let db = self.inner.raw_object_database()?;
        let mut adapter = |id: ObjectId| -> Result<(), crate::Error> {
            visit(id)?;
            Ok(())
        };
        if !ordered {
            if try_scan_unordered_local(&db, &mut adapter)? {
                return Ok(());
            }
            return scan_unordered_mixed(&db, &mut adapter);
        }
        scan_sorted(&db, &mut |block| {
            for name in block.chunks_exact(db.kind.byte_len()) {
                adapter(Oid::from_bytes(db.kind, name).map_err(Error::from)?.into())?;
            }
            Ok(())
        })
    }

    /// Visit sorted, distinct object names in blocks of contiguous binary IDs.
    /// Every block contains a whole number of IDs in the repository hash format.
    /// A single index can lend its checked name pages directly to the visitor.
    pub fn scan_sorted_object_id_blocks(
        &self,
        visit: &mut dyn FnMut(&[u8]) -> io::Result<()>,
    ) -> Result<(), crate::Error> {
        let db = self.inner.raw_object_database()?;
        scan_sorted(&db, &mut |block| Ok(visit(block)?))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;
    use std::io::Write;

    fn write_test_idx(
        pack_dir: &std::path::Path,
        hash: HashKind,
        blobs: &[Vec<u8>],
    ) -> Result<(Vec<u8>, Vec<Oid>), Box<dyn std::error::Error>> {
        let mut raw = Vec::new();
        let mut stream = pack::PackStream::start(&mut raw, hash, blobs.len())?;
        let mut entries = BTreeMap::new();
        let mut oids = Vec::with_capacity(blobs.len());
        let mut offset = pack::PACK_HEADER;
        for body in blobs {
            let oid = loose::object_id(hash, crate::store::ObjectKind::Blob, body)?;
            let mut hdr = Vec::new();
            let mut len = body.len();
            let mut first = (3u8 << 4) | (len & 0x0f) as u8;
            len >>= 4;
            while len > 0 {
                hdr.push(first | 0x80);
                first = (len & 0x7f) as u8;
                len >>= 7;
            }
            hdr.push(first);
            let mut rec = hdr;
            let mut enc = zlib_rs::Deflate::new(0, true, 15);
            let mut out = vec![0u8; body.len() + 64];
            let mut in_pos = 0;
            loop {
                let before_in = enc.total_in();
                let before_out = enc.total_out();
                let status =
                    enc.compress(&body[in_pos..], &mut out[..], zlib_rs::DeflateFlush::Finish);
                in_pos += (enc.total_in() - before_in) as usize;
                let wrote = (enc.total_out() - before_out) as usize;
                rec.extend_from_slice(&out[..wrote]);
                if matches!(status, Ok(zlib_rs::Status::StreamEnd)) {
                    break;
                }
            }
            entries.insert(oid, (offset, crc32fast::hash(&rec)));
            stream.write_all(&rec)?;
            offset += rec.len() as u64;
            oids.push(oid);
        }
        let pack_hash = stream.finish()?;
        let idx_bytes = pack::transfer::encode_index(pack_hash, &entries)?;
        let hex = std::str::from_utf8(&pack_hash.to_hex().map_err(Error::from)?)?.to_string();
        let idx_name = format!("pack-{hex}.idx");
        std::fs::write(pack_dir.join(format!("pack-{hex}.pack")), &raw)?;
        std::fs::write(pack_dir.join(&idx_name), &idx_bytes)?;
        Ok((idx_name.into_bytes(), oids))
    }

    #[test]
    fn scan_sorted_bounds_open_fds_and_cumulative_streaming_budget()
    -> Result<(), Box<dyn std::error::Error>> {
        // 1. 40 packs × 60 blobs each (> chunk size when bounded) under open_limit = 4:
        //    must stay <= 4 open FDs at every instant and emit every distinct OID in order.
        let dir = tempfile::tempdir()?;
        let pack_dir = dir.path().join("objects/pack");
        std::fs::create_dir_all(&pack_dir)?;
        let mut expected = BTreeSet::new();
        for p in 0..40u32 {
            let blobs: Vec<Vec<u8>> = (0..60u32)
                .map(|i| format!("fd-bound-p{p:03}-i{i:03}").into_bytes())
                .collect();
            let (_, oids) = write_test_idx(&pack_dir, HashKind::Sha1, &blobs)?;
            expected.extend(oids);
        }
        let anchor = Anchor::open(dir.path(), crate::fsx::Root::CommonDir)?;
        let db = ObjectDatabase::open(&anchor, HashKind::Sha1)?;
        let mut got = Vec::new();
        let max_open =
            scan_sorted_with_limits(&db, 4, pack::MAX_POSITIONAL_INDEX_BYTES, &mut |block| {
                for chunk in block.as_chunks::<20>().0 {
                    got.push(Oid::from_bytes(HashKind::Sha1, chunk).map_err(Error::from)?);
                }
                Ok(())
            })?;
        assert!(max_open <= 4, "max_open={max_open} exceeded limit 4");
        let expected_vec: Vec<Oid> = expected.into_iter().collect();
        assert_eq!(got, expected_vec);

        // 2a. Cumulative streaming budget rejects a pair of real indexes whose
        //     individual sizes fit under the budget but whose sum exceeds it
        //     (runs on all platforms without requiring sparse 36 GiB NTFS files).
        let cap_dir = tempfile::tempdir()?;
        let cap_pack = cap_dir.path().join("objects/pack");
        std::fs::create_dir_all(&cap_pack)?;
        let (idx_a, _) = write_test_idx(
            &cap_pack,
            HashKind::Sha1,
            &[b"budget-a1".to_vec(), b"budget-a2".to_vec()],
        )?;
        let (idx_b, _) = write_test_idx(
            &cap_pack,
            HashKind::Sha1,
            &[b"budget-b1".to_vec(), b"budget-b2".to_vec()],
        )?;
        let len_a = std::fs::metadata(cap_pack.join(std::str::from_utf8(&idx_a)?))?.len();
        let len_b = std::fs::metadata(cap_pack.join(std::str::from_utf8(&idx_b)?))?.len();
        let tight_budget = len_a.max(len_b) + len_a.min(len_b) / 2;
        assert!(len_a <= tight_budget && len_b <= tight_budget);
        assert!(len_a + len_b > tight_budget);
        let cap_anchor = Anchor::open(cap_dir.path(), crate::fsx::Root::CommonDir)?;
        let cap_db = ObjectDatabase::open(&cap_anchor, HashKind::Sha1)?;
        let cap_res = scan_sorted_with_limits(&cap_db, 4, tight_budget, &mut |_| Ok(()));
        assert!(
            matches!(cap_res, Err(crate::Error::Store(ref e)) if matches!(**e, Error::Limit("repository file size"))),
            "expected cumulative streaming budget refusal, got {cap_res:?}"
        );

        // 2b. On Unix (zero-block sparse files), also verify the literal 32 GiB
        //     default `scan_sorted` ceiling rejects two 18 GiB SHA-256 indexes.
        #[cfg(unix)]
        {
            let big_dir = tempfile::tempdir()?;
            let big_pack = big_dir.path().join("objects/pack");
            std::fs::create_dir_all(&big_pack)?;
            let width = HashKind::Sha256.byte_len();
            let count = 450_000_000u64; // 450M * (32+8) = ~18 GiB each (< 32 GiB single, > 32 GiB pair!)
            let size = 8 + pack::FANOUT_SIZE as u64 + count * (width as u64 + 8) + 2 * width as u64;
            assert!(size <= pack::MAX_POSITIONAL_INDEX_BYTES);
            assert!(size * 2 > pack::MAX_POSITIONAL_INDEX_BYTES);
            for tag in ["00", "11"] {
                let name = format!("pack-{}.idx", tag.repeat(width));
                let mut file = File::create(big_pack.join(&name))?;
                file.write_all(b"\xfftOc\0\0\0\x02")?;
                file.write_all(&[0; pack::FANOUT_SIZE - 4])?;
                file.write_all(&(count as u32).to_be_bytes())?;
                // Populate the first streaming chunk with strictly increasing OIDs
                // so index #1 opens cleanly and index #2 triggers the cumulative budget cap.
                let mut chunk = vec![0u8; STREAM_OIDS_PER_CHUNK * width];
                for (i, slot) in chunk.chunks_exact_mut(width).enumerate() {
                    slot[width - 8..].copy_from_slice(&(i as u64 + 1).to_be_bytes());
                }
                file.write_all(&chunk)?;
                file.set_len(size)?;
            }
            let big_anchor = Anchor::open(big_dir.path(), crate::fsx::Root::CommonDir)?;
            let big_db = ObjectDatabase::open(&big_anchor, HashKind::Sha256)?;
            let res = scan_sorted(&big_db, &mut |_| Ok(()));
            assert!(
                matches!(res, Err(crate::Error::Store(ref e)) if matches!(**e, Error::Limit("repository file size"))),
                "expected cumulative streaming budget refusal, got {res:?}"
            );
        }
        Ok(())
    }

    #[test]
    fn mark_all_shadowed_is_subquadratic_across_n_2n_4n_packs()
    -> Result<(), Box<dyn std::error::Error>> {
        let mut work = Vec::new();
        for &n_packs in &[32usize, 64, 128] {
            let dir = tempfile::tempdir()?;
            let pack_dir = dir.path().join("objects/pack");
            std::fs::create_dir_all(&pack_dir)?;
            let anchor = Anchor::open(&pack_dir, crate::fsx::Root::CommonDir)?;
            let dup_body = b"shared-dup-blob".to_vec();
            let dup_oid =
                loose::object_id(HashKind::Sha1, crate::store::ObjectKind::Blob, &dup_body)?;
            let mut indexes = Vec::with_capacity(n_packs);
            for p in 0..n_packs {
                let mut blobs = vec![format!("unique-pack-{n_packs}-{p:04}").into_bytes()];
                if p == 0 || p == n_packs - 1 {
                    blobs.push(dup_body.clone());
                }
                let (idx_name, _) = write_test_idx(&pack_dir, HashKind::Sha1, &blobs)?;
                let raw = pack::read_index(&anchor, &idx_name, HashKind::Sha1, PACK_INDEX_LIMIT)?
                    .ok_or("idx")?;
                indexes.push(Index::parse(HashKind::Sha1, raw)?);
            }
            let refs: Vec<&Index> = indexes.iter().collect();
            let (shadows, comparisons) = mark_all_shadowed(&refs, &[], 20);
            // Pack 0 owns dup_oid; last pack's dup_oid row MUST be shadowed.
            let first_row = indexes[0].row_of(dup_oid)?.ok_or("first dup")?;
            let last_row = indexes[n_packs - 1].row_of(dup_oid)?.ok_or("last dup")?;
            assert!(!shadows[0].contains(first_row));
            assert!(shadows[n_packs - 1].contains(last_row));
            work.push(comparisons);
        }
        // Strictly linear O(N) heap pops (N = n_packs + 2), NOT O(P^2) pairwise!
        assert_eq!(work, [34, 66, 130]);
        Ok(())
    }
}
