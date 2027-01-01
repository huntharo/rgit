//! Index-only enumeration of every object ID stored in an object database
//! (including alternates), without opening or reading any `.pack` file.
//!
//! Used by `cat-file --batch-all-objects --batch-check=<format>` when the
//! format string only requires `%(objectname)` (and no object type, size, or
//! disk size) and no `--filter` is active.

use std::{
    cmp::Reverse,
    collections::{BTreeSet, BinaryHeap},
    fs::File,
    io::{self, Read},
    sync::Arc,
};

use rgit_kernel::commit_graph::hash_version;

use super::{
    Error, HashKind, Index, Midx, ObjectDatabase, Oid, PACK_INDEX_LIMIT, PACK_LIMIT,
    header_scan::{Shadow, mark_shadowed},
    idx_oid, loose, oid_from_hex, pack, pack_name, read_optional, valid_idx,
};
use crate::{
    ObjectId,
    fsx::{Anchor, Kind},
};

const STREAM_OIDS_PER_CHUNK: usize = 4096;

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
    file: File,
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
    fn open(pack_dir: &Anchor, name: &[u8], hash: HashKind) -> Result<Self, Error> {
        let expected_pack_hash = idx_oid(name, hash)?;
        let (mut file, meta) = pack_dir.open_read(name)?;
        if meta.len > pack::MAX_POSITIONAL_INDEX_BYTES {
            return Err(Error::Limit("repository file size"));
        }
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
        let mut source = Self {
            file,
            width,
            expected_pack_hash,
            fanout,
            counts: [0u32; 256],
            digest: Some(digest),
            remaining_oids: count,
            tail_bytes_before_trailer,
            prev: None,
            buf: vec![0u8; STREAM_OIDS_PER_CHUNK * width],
            pos: 0,
            valid: 0,
            finished: false,
        };
        source.refill()?;
        Ok(source)
    }

    fn finish_and_verify(&mut self) -> Result<(), Error> {
        if self.finished {
            return Ok(());
        }
        self.finished = true;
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
        let mut rem = self.tail_bytes_before_trailer;
        while rem != 0 {
            let n = rem.min(self.buf.len() as u64) as usize;
            self.file.read_exact(&mut self.buf[..n])?;
            digest.update(&self.buf[..n]);
            rem -= n as u64;
        }
        let w = self.width;
        let mut trailer = [0u8; 64];
        self.file.read_exact(&mut trailer[..2 * w])?;
        digest.update(&trailer[..w]);
        if &trailer[..w] != self.expected_pack_hash.as_bytes() {
            return Err(Error::Checksum("pack index name"));
        }
        let computed = digest.finish()?;
        if computed.as_bytes() != &trailer[w..2 * w] || self.file.read(&mut [0u8; 1])? != 0 {
            return Err(Error::Checksum("object index"));
        }
        Ok(())
    }

    fn refill(&mut self) -> Result<(), Error> {
        if self.remaining_oids == 0 {
            self.pos = 0;
            self.valid = 0;
            self.finish_and_verify()?;
            return Ok(());
        }
        let n = self.remaining_oids.min(STREAM_OIDS_PER_CHUNK);
        let bytes_len = n * self.width;
        let block = &mut self.buf[..bytes_len];
        self.file.read_exact(block)?;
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
    file: File,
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
    ) -> Result<Option<OpenedMidxStream>, Error> {
        let (mut file, meta) = pack_dir.open_read(name)?;
        if meta.len > pack::MAX_POSITIONAL_INDEX_BYTES {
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
        if pnam_len > (packs as u64).saturating_mul(128).saturating_add(4) {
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
        let mut source = Self {
            file,
            width,
            expected_checksum,
            fanout,
            counts: [0u32; 256],
            digest: Some(digest),
            remaining_oids: count,
            tail_bytes_before_trailer,
            prev: None,
            buf: vec![0u8; STREAM_OIDS_PER_CHUNK * width],
            pos: 0,
            valid: 0,
            finished: false,
        };
        source.refill()?;
        Ok(Some(OpenedMidxStream {
            names,
            stream: source,
        }))
    }

    fn finish_and_verify(&mut self) -> Result<(), Error> {
        if self.finished {
            return Ok(());
        }
        self.finished = true;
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
        let mut rem = self.tail_bytes_before_trailer;
        while rem != 0 {
            let n = rem.min(self.buf.len() as u64) as usize;
            self.file.read_exact(&mut self.buf[..n])?;
            digest.update(&self.buf[..n]);
            rem -= n as u64;
        }
        let w = self.width;
        let mut trailer = [0u8; 32];
        self.file.read_exact(&mut trailer[..w])?;
        if let Some(expected) = self.expected_checksum
            && expected.as_bytes() != &trailer[..w]
        {
            return Err(Error::Checksum("multi-pack-index chain"));
        }
        let computed = digest.finish()?;
        if computed.as_bytes() != &trailer[..w] || self.file.read(&mut [0u8; 1])? != 0 {
            return Err(Error::Checksum("object index"));
        }
        Ok(())
    }

    fn refill(&mut self) -> Result<(), Error> {
        if self.remaining_oids == 0 {
            self.pos = 0;
            self.valid = 0;
            self.finish_and_verify()?;
            return Ok(());
        }
        let n = self.remaining_oids.min(STREAM_OIDS_PER_CHUNK);
        let bytes_len = n * self.width;
        let block = &mut self.buf[..bytes_len];
        self.file.read_exact(block)?;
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
                           covered: &mut BTreeSet<Vec<u8>>,
                           midx_packs: &mut usize,
                           sources: &mut Vec<SortedIdSource>|
     -> Result<(), Error> {
        if !offsets_needed
            && let Some(OpenedMidxStream { names, stream }) =
                StreamMidxSource::try_open(&pack_dir, name, hash, pack_limit, expected_checksum)?
        {
            for pack_idx in names {
                if !covered.insert(pack_idx) {
                    return Err(Error::Malformed("duplicate multi-pack-index pack"));
                }
                *midx_packs += 1;
            }
            sources.push(SortedIdSource::MidxStream(Box::new(stream)));
        } else {
            let bytes = super::super::midx::read(&pack_dir, name, hash, PACK_INDEX_LIMIT)?
                .ok_or(Error::Malformed("missing multi-pack-index layer"))?;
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
        }
        Ok(())
    };

    if let Some(chain) = read_optional(
        &pack_dir,
        b"multi-pack-index.d/multi-pack-index-chain",
        PACK_LIMIT * (hash.byte_len() * 2 + 1),
    )? {
        let mut remaining_packs = PACK_LIMIT;
        for hex in chain
            .strip_suffix(b"\n")
            .unwrap_or(&chain)
            .split(|&b| b == b'\n')
        {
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
                &mut covered_by_midx,
                &mut midx_pack_count,
                sources,
            )?;
            remaining_packs -= midx_pack_count - before;
        }
    } else if pack_dir.lstat(b"multi-pack-index")?.is_some() {
        open_midx_layer(
            b"multi-pack-index",
            PACK_LIMIT,
            None,
            &mut covered_by_midx,
            &mut midx_pack_count,
            sources,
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
    for idx_name in on_disk_idxs {
        sources.push(SortedIdSource::Idx(Box::new(StreamIdxSource::open(
            &pack_dir, &idx_name, hash,
        )?)));
    }
    Ok(())
}

fn scan_sorted(
    db: &ObjectDatabase,
    visit: &mut impl FnMut(&[u8]) -> Result<(), crate::Error>,
) -> Result<(), crate::Error> {
    let hash = db.kind;
    let width = hash.byte_len();
    let mut loose = Vec::new();
    let mut sources = Vec::new();

    for store in std::iter::once(db).chain(db.alternates.iter().map(Arc::as_ref)) {
        collect_loose_ids(&store.objects, hash, &mut loose)?;
        open_pack_dir_sources(&store.objects, hash, &mut sources, None)?;
    }
    if !loose.is_empty() {
        loose.sort_unstable();
        loose.dedup();
        sources.push(SortedIdSource::Loose { ids: loose, pos: 0 });
    }

    match sources.as_mut_slice() {
        [] => Ok(()),
        [single] => single.drain_all(visit),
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
                many[idx].advance()?;
                if let Some(bytes) = many[idx].current() {
                    let mut next_key = [0u8; 32];
                    next_key[..width].copy_from_slice(bytes);
                    heap.push(Reverse((next_key, idx)));
                }
            }
            Ok(())
        }
    }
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
    for (i, index) in indexes.iter().enumerate() {
        let mut shadow = Shadow::default();
        for &id in &loose {
            if let Some(row) = index.row_of(id)? {
                shadow.set(row, index.object_count());
            }
        }
        for earlier in &indexes[..i] {
            mark_shadowed(earlier, index, &mut shadow)?;
        }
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
        open_pack_dir_sources(&store.objects, hash, &mut layers, Some(&mut names))?;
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
