//! Bounded, deterministic pack writer using only backward delta references.

use std::{
    collections::{BTreeMap, BTreeSet, VecDeque},
    io::Write,
};

use rgit_kernel::{
    oid::{ObjectKind, Oid},
    pack::delta::{DeltaScratch, encode_blob_delta, encode_delta_with_prepared_into},
};

use crate::{Error, store::odb::Object, write::object::compress_with};

use super::{
    CompressedRecord, Kind,
    transfer::{full_object_header, object_header},
};

const BATCH: usize = 128;
const WINDOW: usize = 4;
pub(in crate::store) const MAX_DEPTH: u8 = 50;
const MAX_DELTA_INPUT: usize = 16 * 1024 * 1024;
const MAX_PENDING_BYTES: usize = 32 * 1024 * 1024;
const MAX_CACHED_BASE_BYTES: usize = 64 * 1024 * 1024;
const BLOCK: usize = 16;
const MIN_SAVING: usize = 12;
pub(crate) const HEADER: &[u8; 8] = b"PACK\0\0\0\x02";

pub(crate) type Entries = BTreeMap<Oid, (u64, u32)>;
pub(crate) type SortedEntries = Vec<(Oid, u64, u32)>;

pub(crate) struct PackWriter<W> {
    output: W,
    entries: Entries,
    planned_entries: Vec<(Oid, u64, u32)>,
    offset: u64,
    limit: u64,
    compressor: zlib_rs::Deflate,
    scratch: Vec<u8>,
    delta_scratch: DeltaScratch,
    delta_out: Vec<u8>,
    pending_bytes: usize,
    delta: bool,
    window: usize,
    max_depth: u8,
    pending: Vec<(Oid, Object)>,
    bases: [VecDeque<Base>; 4],
    /// Use earlier records as OFS_DELTA bases.
    offset_deltas: bool,
    /// Objects the receiver already has, sorted by size: REF_DELTA bases
    /// for a thin pack that are never written into it.
    thin: [Vec<(Oid, Base)>; 4],
    /// Earlier records of the path group being written by `add_grouped`.
    versions: VecDeque<Version>,
    group: Option<(usize, u32)>,
    best_delta: Vec<u8>,
    #[cfg(test)]
    candidates: usize,
}

/// One earlier version of a path, kept as a delta base for the next ones.
struct Version {
    id: Oid,
    offset: u64,
    depth: u8,
    data: Vec<u8>,
}

#[cfg(test)]
std::thread_local! {
    pub(crate) static DELTA_BYTES: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    pub(crate) static REUSED_STREAM_CALLS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

struct Base {
    offset: u64,
    depth: u8,
    data: Vec<u8>,
}

impl Base {
    fn new(offset: u64, depth: u8, data: Vec<u8>) -> Self {
        Self {
            offset,
            depth,
            data,
        }
    }
}

fn kind_order(kind: ObjectKind) -> usize {
    match kind {
        ObjectKind::Commit => 0,
        ObjectKind::Tree => 1,
        ObjectKind::Blob => 2,
        ObjectKind::Tag => 3,
    }
}

impl<W: Write> PackWriter<W> {
    /// The caller supplies the pack header and fills in the final count/hash.
    pub(crate) fn new(output: W, limit: u64) -> Self {
        Self {
            output,
            entries: BTreeMap::new(),
            planned_entries: Vec::new(),
            offset: 12,
            limit,
            compressor: zlib_rs::Deflate::new(1, true, 15),
            scratch: vec![0; 64 * 1024],
            delta_scratch: DeltaScratch::new(),
            delta_out: Vec::new(),
            pending_bytes: 0,
            delta: true,
            window: WINDOW,
            max_depth: MAX_DEPTH,
            pending: Vec::new(),
            bases: std::array::from_fn(|_| VecDeque::new()),
            offset_deltas: true,
            thin: std::array::from_fn(|_| Vec::new()),
            versions: VecDeque::new(),
            group: None,
            best_delta: Vec::new(),
            #[cfg(test)]
            candidates: 0,
        }
    }

    pub(crate) fn with_compression(mut self, level: u8) -> Self {
        self.compressor = zlib_rs::Deflate::new(level.into(), true, 15);
        self
    }

    pub(crate) fn with_aggressive_window(mut self, aggressive: bool) -> Self {
        if aggressive {
            self.window = 16;
        }
        self
    }

    pub(crate) fn with_limits(mut self, depth: Option<u32>, window: Option<usize>) -> Self {
        if let Some(depth) = depth {
            self.max_depth = depth.min(u32::from(MAX_DEPTH)) as u8;
        }
        if let Some(window) = window {
            self.window = window.min(16);
        }
        if self.max_depth == 0 || self.window == 0 {
            self = self.without_deltas();
        }
        self
    }

    /// Name every new delta base by ID, for readers without `ofs-delta`.
    pub(crate) fn without_offset_deltas(mut self) -> Self {
        self.offset_deltas = false;
        self
    }

    pub(crate) fn without_deltas(mut self) -> Self {
        self.delta = false;
        self.offset_deltas = false;
        self
    }

    /// Permit REF_DELTA records against `bases`, which the receiver must
    /// already have, and OFS_DELTA records only when `offset_deltas` is set.
    pub(crate) fn with_thin_bases(
        mut self,
        bases: impl IntoIterator<Item = (Oid, Object)>,
        offset_deltas: bool,
    ) -> Self {
        self.delta = true;
        self.offset_deltas = offset_deltas;
        for (id, object) in bases {
            if (BLOCK * 2..=MAX_DELTA_INPUT).contains(&object.data.len()) {
                self.thin[kind_order(object.kind)].push((id, Base::new(0, 0, object.data)));
            }
        }
        for list in &mut self.thin {
            list.sort_unstable_by(|(a, left), (b, right)| {
                (left.data.len(), a).cmp(&(right.data.len(), b))
            });
        }
        self
    }

    pub(crate) fn add(&mut self, id: Oid, object: Object) -> Result<(), Error> {
        if !self.delta || object.data.len() > MAX_DELTA_INPUT {
            return self.record(id, object);
        }
        self.pending_bytes += object.data.len();
        self.pending.push((id, object));
        if self.pending.len() == BATCH || self.pending_bytes >= MAX_PENDING_BYTES {
            self.flush()?;
        }
        Ok(())
    }

    /// Add one version of a path. The caller passes all versions of a
    /// `group` consecutively, so only they are delta candidates: the
    /// smallest raw delta in the window wins and only the winner is
    /// deflated. Without offset deltas the base is named by its ID, which
    /// every reader of a non-thin pack resolves inside the pack.
    pub(crate) fn add_grouped(&mut self, id: Oid, object: Object, group: u32) -> Result<(), Error> {
        if !self.pending.is_empty() {
            self.flush()?;
        }
        let key = (kind_order(object.kind), group);
        if self.group != Some(key) {
            self.group = Some(key);
            self.versions.clear();
        }
        let len = object.data.len();
        let eligible = self.delta && (BLOCK * 2..=MAX_DELTA_INPUT).contains(&len);
        let mut best = None;
        // A delta larger than half the object rarely beats its own deflate.
        let mut limit = len.saturating_sub(MIN_SAVING) / 2;
        for base in self.versions.iter().rev().filter(|_| eligible) {
            if base.depth >= self.max_depth || len.abs_diff(base.data.len()) >= limit {
                continue;
            }
            #[cfg(test)]
            {
                self.candidates += 1;
            }
            let ok = encode_delta_with_prepared_into(
                object.kind,
                id.kind(),
                &base.data,
                None,
                &object.data,
                limit,
                &mut self.delta_scratch,
                &mut self.delta_out,
            )
            .map_err(crate::store::Error::from)?;
            if !ok || self.delta_out.len() >= limit {
                continue;
            }
            limit = self.delta_out.len();
            std::mem::swap(&mut self.best_delta, &mut self.delta_out);
            best = Some((base.id, base.offset, base.depth + 1));
            if limit <= len / 16 {
                break;
            }
        }
        let (record, depth) = match best {
            Some((base, offset, depth)) => {
                let mut record = Vec::new();
                if self.offset_deltas {
                    object_header(&mut record, 6, self.best_delta.len());
                    offset_bytes(&mut record, self.offset - offset);
                } else {
                    object_header(&mut record, 7, self.best_delta.len());
                    record.extend_from_slice(base.as_bytes());
                }
                self.compressor.reset();
                compress_with(
                    &mut record,
                    b"",
                    &self.best_delta,
                    &mut self.compressor,
                    &mut self.scratch,
                )?;
                (record, depth)
            }
            None => (self.full_record(&object)?, 0),
        };
        if eligible {
            let mut cached: usize = self.versions.iter().map(|base| base.data.len()).sum();
            while self.versions.len() >= self.window
                || (!self.versions.is_empty() && cached.saturating_add(len) > MAX_CACHED_BASE_BYTES)
            {
                if let Some(evicted) = self.versions.pop_front() {
                    cached = cached.saturating_sub(evicted.data.len());
                }
            }
            self.versions.push_back(Version {
                id,
                offset: self.offset,
                depth,
                data: object.data,
            });
        }
        self.write_record(id, &record)
    }

    /// Immediately emit an authenticated full object as the new base of
    /// a selected suffix of a delta chain. No external base enters the pack.
    pub(in crate::store) fn emit_base(&mut self, object: &Object) -> Result<(u64, u32, u8), Error> {
        let start = self.offset;
        let record = self.full_record(object)?;
        Ok((start, self.emit_parts(&[], &record)?, 0))
    }

    pub(crate) fn emit_full_object(
        &mut self,
        id: Oid,
        object: &Object,
    ) -> Result<(u64, u32, u8), Error> {
        crate::store::count_work(|work| work.packed_objects += 1);
        let (start, crc, depth) = self.emit_base(object)?;
        self.planned_entries.push((id, start, crc));
        Ok((start, crc, depth))
    }

    /// Emit a checked record. Dense repacks can collect the resulting index
    /// in OID order instead of updating a tree in random physical order.
    pub(in crate::store) fn emit_reused(
        &mut self,
        record: &CompressedRecord<'_>,
        base: Option<(Oid, u64, u8)>,
    ) -> Result<Option<(u64, u32, u8)>, Error> {
        let start = self.offset;
        if matches!(record.kind, Kind::Object(_)) {
            let crc = self.emit_parts(&[], record.bytes())?;
            return Ok(Some((start, crc, 0)));
        }
        let Some((base, offset, depth)) = base.filter(|&(_, _, depth)| depth < self.max_depth)
        else {
            return Ok(None);
        };
        let crc = if matches!(record.kind, Kind::Reference(_))
            || self.offset_deltas
                && matches!(record.kind, Kind::Offset(source)
                if record.offset - source == self.offset - offset)
        {
            self.emit_parts(&[], record.bytes())?
        } else {
            let mut bytes = Vec::with_capacity(48);
            // OFS distances are relative to this output, and peers
            // without ofs-delta must receive a base ID instead.
            if self.offset_deltas {
                object_header(&mut bytes, 6, record.size);
                offset_bytes(&mut bytes, self.offset - offset);
            } else {
                object_header(&mut bytes, 7, record.size);
                bytes.extend_from_slice(base.as_bytes());
            }
            self.emit_parts(&bytes, record.data())?
        };
        Ok(Some((start, crc, depth + 1)))
    }

    /// Emit a pre-compressed record (full base when `base_offset` is `None`, or
    /// `OBJ_OFS_DELTA` against `base_offset`) without re-running zlib compression.
    pub(crate) fn emit_precompressed(
        &mut self,
        id: Oid,
        kind: ObjectKind,
        raw_size: usize,
        base_offset: Option<u64>,
        zlib_payload: &[u8],
    ) -> Result<u64, Error> {
        crate::store::count_work(|work| work.packed_objects += 1);
        let mut header = Vec::with_capacity(32);
        if let Some(base_off) = base_offset {
            if !self.offset_deltas || base_off >= self.offset {
                return Err(crate::store::Error::Malformed("invalid planned delta base").into());
            }
            object_header(&mut header, 6, raw_size);
            offset_bytes(&mut header, self.offset - base_off);
        } else {
            full_object_header(&mut header, kind, raw_size);
        }
        let start = self.offset;
        let crc = self.emit_parts(&header, zlib_payload)?;
        self.planned_entries.push((id, start, crc));
        Ok(start)
    }

    /// Emit a pre-verified raw pack record (full base or delta) directly,
    /// rewriting the delta header when `offset_deltas` or relative distance
    /// differs from the source pack. Returns `(offset, crc, depth)` when
    /// emitted, or `None` if a delta base exceeded `max_depth`.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn emit_raw_verified(
        &mut self,
        id: Oid,
        kind: Kind,
        raw_size: usize,
        source_offset: u64,
        raw_bytes: &[u8],
        data_offset: usize,
        base: Option<(Oid, u64, u8)>,
    ) -> Result<Option<(u64, u32, u8)>, Error> {
        let start = self.offset;
        if matches!(kind, Kind::Object(_)) {
            crate::store::count_work(|work| work.packed_objects += 1);
            let crc = self.emit_parts(&[], raw_bytes)?;
            self.planned_entries.push((id, start, crc));
            return Ok(Some((start, crc, 0)));
        }
        let Some((base_id, base_offset, depth)) = base.filter(|&(_, _, d)| d < self.max_depth)
        else {
            return Ok(None);
        };
        crate::store::count_work(|work| work.packed_objects += 1);
        let crc = if matches!(kind, Kind::Reference(_))
            || self.offset_deltas
                && matches!(kind, Kind::Offset(source) if source_offset - source == self.offset - base_offset)
        {
            self.emit_parts(&[], raw_bytes)?
        } else {
            let mut header = Vec::with_capacity(48);
            if self.offset_deltas {
                object_header(&mut header, 6, raw_size);
                offset_bytes(&mut header, self.offset - base_offset);
            } else {
                object_header(&mut header, 7, raw_size);
                header.extend_from_slice(base_id.as_bytes());
            }
            self.emit_parts(&header, &raw_bytes[data_offset..])?
        };
        self.planned_entries.push((id, start, crc));
        Ok(Some((start, crc, depth + 1)))
    }

    /// Emit a pre-compressed non-delta base record by streaming its verified zlib
    /// payload in bounded chunks without allocating a full-object buffer.
    pub(crate) fn emit_precompressed_stream(
        &mut self,
        id: Oid,
        kind: ObjectKind,
        raw_size: usize,
        payload_len: u64,
        stream_payload: impl FnOnce(&mut dyn Write) -> Result<(), crate::store::Error>,
    ) -> Result<u64, Error> {
        crate::store::count_work(|work| work.packed_objects += 1);
        let mut header = Vec::with_capacity(32);
        full_object_header(&mut header, kind, raw_size);
        let start = self.offset;
        let crc = self.emit_stream_parts(&header, payload_len, stream_payload)?;
        self.planned_entries.push((id, start, crc));
        Ok(start)
    }

    /// Emit a reused non-delta full record by streaming its complete raw bytes
    /// (header + zlib payload) without buffering the full compressed entry.
    pub(in crate::store) fn emit_reused_stream(
        &mut self,
        record_len: u64,
        stream_record: impl FnOnce(&mut dyn Write) -> Result<(), crate::store::Error>,
    ) -> Result<(u64, u32, u8), Error> {
        #[cfg(test)]
        REUSED_STREAM_CALLS.set(REUSED_STREAM_CALLS.get() + 1);
        let start = self.offset;
        let crc = self.emit_stream_parts(&[], record_len, stream_record)?;
        Ok((start, crc, 0))
    }

    fn emit_stream_parts(
        &mut self,
        header: &[u8],
        payload_len: u64,
        stream_payload: impl FnOnce(&mut dyn Write) -> Result<(), crate::store::Error>,
    ) -> Result<u32, Error> {
        let end = self
            .offset
            .checked_add(header.len() as u64)
            .and_then(|n| n.checked_add(payload_len))
            .filter(|&end| end <= self.limit)
            .ok_or(crate::store::Error::Limit("pack size"))?;
        let mut crc = crc32fast::Hasher::new();
        if !header.is_empty() {
            crc.update(header);
            self.output.write_all(header)?;
        }
        struct StreamSink<'a, W> {
            output: &'a mut W,
            crc: &'a mut crc32fast::Hasher,
            written: u64,
            expected: u64,
        }
        impl<W: Write> Write for StreamSink<'_, W> {
            fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
                let next = self.written.checked_add(buf.len() as u64).ok_or_else(|| {
                    std::io::Error::new(
                        std::io::ErrorKind::InvalidInput,
                        "streamed payload overflow",
                    )
                })?;
                if next > self.expected {
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::InvalidData,
                        "streamed payload exceeded declared length",
                    ));
                }
                self.output.write_all(buf)?;
                self.crc.update(buf);
                self.written = next;
                Ok(buf.len())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                self.output.flush()
            }
        }
        let written = {
            let mut sink = StreamSink {
                output: &mut self.output,
                crc: &mut crc,
                written: 0,
                expected: payload_len,
            };
            stream_payload(&mut sink)?;
            sink.written
        };
        if written != payload_len {
            return Err(crate::store::Error::Malformed("streamed pack entry length").into());
        }
        self.offset = end;
        Ok(crc.finalize())
    }

    pub(crate) fn reserve_planned(&mut self, count: usize) {
        self.planned_entries.reserve(count);
    }

    pub(in crate::store) fn install_reused(&mut self, entries: Entries) {
        debug_assert!(self.entries.is_empty());
        self.entries = entries;
    }

    pub(in crate::store) fn push_planned(&mut self, id: Oid, offset: u64, crc: u32) {
        self.planned_entries.push((id, offset, crc));
    }

    fn flush(&mut self) -> Result<(), Error> {
        self.pending_bytes = 0;
        let mut batch = std::mem::take(&mut self.pending);
        let ids: BTreeSet<_> = batch.iter().map(|(id, _)| *id).collect();
        let mut names: BTreeMap<Oid, Vec<u8>> = BTreeMap::new();
        for (id, tree) in &batch {
            if tree.kind != ObjectKind::Tree {
                continue;
            }
            let mut data = tree.data.as_slice();
            // Path hints improve grouping when a tree is in this batch.
            // Repack can also include arbitrary objects for fsck to inspect.
            while let Ok((entry, rest)) = rgit_kernel::tree::parse_entry(data, id.kind()) {
                if ids.contains(&entry.oid)
                    && names
                        .get(&entry.oid)
                        .is_none_or(|name| entry.name < name.as_slice())
                {
                    names.insert(entry.oid, entry.name.to_vec());
                }
                data = rest;
            }
        }
        batch.sort_unstable_by(|(left, a), (right, b)| {
            (kind_order(a.kind), names.get(left), a.data.len(), left).cmp(&(
                kind_order(b.kind),
                names.get(right),
                b.data.len(),
                right,
            ))
        });
        for (id, object) in batch {
            self.record(id, object)?;
        }
        Ok(())
    }

    fn full_record(&mut self, object: &Object) -> Result<Vec<u8>, Error> {
        crate::store::count_work(|work| work.packed_objects += 1);
        let mut record = Vec::new();
        full_object_header(&mut record, object.kind, object.data.len());
        self.compressor.reset();
        compress_with(
            &mut record,
            b"",
            &object.data,
            &mut self.compressor,
            &mut self.scratch,
        )?;
        Ok(record)
    }

    fn record(&mut self, id: Oid, object: Object) -> Result<(), Error> {
        let mut record = self.full_record(&object)?;
        let mut depth = 0;
        let bases = &mut self.bases[kind_order(object.kind)];
        if self.delta && (BLOCK * 2..=MAX_DELTA_INPUT).contains(&object.data.len()) {
            let hash = id.kind();
            let mut candidate = Vec::new();
            let thin = &self.thin[kind_order(object.kind)];
            let near = thin.partition_point(|(_, base)| base.data.len() < object.data.len());
            let first = near.saturating_sub(self.window / 2);
            let mut best_raw_limit = object.data.len().saturating_sub(MIN_SAVING);
            for (base_id, base) in &thin[first..(first + self.window).min(thin.len())] {
                if object.data.len().abs_diff(base.data.len()) >= record.len() {
                    continue;
                }
                let ok = encode_delta_with_prepared_into(
                    object.kind,
                    hash,
                    &base.data,
                    None,
                    &object.data,
                    best_raw_limit,
                    &mut self.delta_scratch,
                    &mut self.delta_out,
                )
                .map_err(crate::store::Error::from)?;
                if !ok || self.delta_out.len().saturating_add(MIN_SAVING) >= object.data.len() {
                    continue;
                }
                candidate.clear();
                object_header(&mut candidate, 7, self.delta_out.len());
                candidate.extend_from_slice(base_id.as_bytes());
                self.compressor.reset();
                compress_with(
                    &mut candidate,
                    b"",
                    &self.delta_out,
                    &mut self.compressor,
                    &mut self.scratch,
                )?;
                if candidate.len() + MIN_SAVING <= record.len() {
                    std::mem::swap(&mut record, &mut candidate);
                    depth = 1;
                    best_raw_limit = best_raw_limit.min(self.delta_out.len());
                }
            }
            let internal = if self.offset_deltas { bases.len() } else { 0 };
            for base in bases.iter().rev().take(internal) {
                if base.depth >= self.max_depth
                    || object.data.len().abs_diff(base.data.len()) >= record.len()
                {
                    continue;
                }
                #[cfg(test)]
                {
                    self.candidates += 1;
                }
                let ok = encode_delta_with_prepared_into(
                    object.kind,
                    hash,
                    &base.data,
                    None,
                    &object.data,
                    best_raw_limit,
                    &mut self.delta_scratch,
                    &mut self.delta_out,
                )
                .map_err(crate::store::Error::from)?;
                #[cfg(test)]
                {
                    let stats = self.delta_scratch.last_stats();
                    DELTA_BYTES.with(|work| {
                        work.set(
                            work.get()
                                + stats.prefix_suffix_bytes
                                + stats.index_entries_built
                                + stats.byte_comparisons,
                        )
                    });
                }
                if !ok || self.delta_out.len().saturating_add(MIN_SAVING) >= object.data.len() {
                    continue;
                }
                candidate.clear();
                object_header(&mut candidate, 6, self.delta_out.len());
                offset_bytes(&mut candidate, self.offset - base.offset);
                self.compressor.reset();
                compress_with(
                    &mut candidate,
                    b"",
                    &self.delta_out,
                    &mut self.compressor,
                    &mut self.scratch,
                )?;
                if candidate.len() + MIN_SAVING <= record.len() {
                    std::mem::swap(&mut record, &mut candidate);
                    depth = base.depth + 1;
                    best_raw_limit = best_raw_limit.min(self.delta_out.len());
                }
            }
            if self.offset_deltas {
                let mut cached_bytes: usize = bases.iter().map(|b| b.data.len()).sum();
                while bases.len() >= self.window
                    || (!bases.is_empty()
                        && cached_bytes.saturating_add(object.data.len()) > MAX_CACHED_BASE_BYTES)
                {
                    if let Some(evicted) = bases.pop_front() {
                        cached_bytes = cached_bytes.saturating_sub(evicted.data.len());
                    }
                }
                if object.data.len() <= MAX_CACHED_BASE_BYTES {
                    bases.push_back(Base::new(self.offset, depth, object.data));
                }
            }
        }
        self.write_record(id, &record)
    }

    fn write_record(&mut self, id: Oid, record: &[u8]) -> Result<(), Error> {
        let start = self.offset;
        let crc = self.emit_parts(&[], record)?;
        self.entries.insert(id, (start, crc));
        Ok(())
    }

    // Rebased delta headers are small. Stream the original compressed
    // payload without copying it into a second record-sized allocation.
    fn emit_parts(&mut self, header: &[u8], record: &[u8]) -> Result<u32, Error> {
        let end = self
            .offset
            .checked_add(header.len() as u64)
            .and_then(|n| n.checked_add(record.len() as u64))
            .filter(|&end| end <= self.limit)
            .ok_or(crate::store::Error::Limit("pack size"))?;
        let mut crc = crc32fast::Hasher::new();
        if !header.is_empty() {
            crc.update(header);
            self.output.write_all(header)?;
        }
        crc.update(record);
        self.output.write_all(record)?;
        self.offset = end;
        Ok(crc.finalize())
    }

    pub(crate) fn finish(mut self) -> Result<(W, u64, Entries), Error> {
        self.flush()?;
        if !self.planned_entries.is_empty() {
            let mut planned = std::mem::take(&mut self.planned_entries);
            if self.entries.is_empty() {
                planned.sort_unstable_by_key(|&(id, _, _)| id);
                self.entries = planned
                    .into_iter()
                    .map(|(id, off, crc)| (id, (off, crc)))
                    .collect();
            } else {
                for (id, off, crc) in planned {
                    self.entries.insert(id, (off, crc));
                }
            }
        }
        Ok((self.output, self.offset, self.entries))
    }

    /// Finish writing and return all entries sorted by OID in a flat `Vec`,
    /// avoiding a per-object `BTreeMap` allocation on large transfers.
    pub(crate) fn finish_sorted(mut self) -> Result<(W, u64, SortedEntries), Error> {
        self.flush()?;
        let mut all = std::mem::take(&mut self.planned_entries);
        if !self.entries.is_empty() {
            all.reserve(self.entries.len());
            for (id, (off, crc)) in self.entries {
                all.push((id, off, crc));
            }
        }
        all.sort_unstable_by_key(|&(id, _, _)| id);
        Ok((self.output, self.offset, all))
    }
}

pub(crate) fn offset_bytes(out: &mut Vec<u8>, mut distance: u64) {
    let mut bytes = [0; 10];
    let mut start = bytes.len() - 1;
    bytes[start] = (distance & 127) as u8;
    while distance > 127 {
        distance = (distance >> 7) - 1;
        start -= 1;
        bytes[start] = 128 | (distance & 127) as u8;
    }
    out.extend_from_slice(&bytes[start..]);
}

/// Reuse the bounded kernel delta encoder for Git binary patch records.
pub(crate) fn patch_delta(base: &[u8], target: &[u8]) -> Option<Vec<u8>> {
    if base.len().min(target.len()) < BLOCK || base.len().max(target.len()) > MAX_DELTA_INPUT {
        return None;
    }
    encode_blob_delta(base, target, target.len()).ok().flatten()
}

#[cfg(test)]
mod tests {
    use super::super::{Kind, apply_delta, read_header};
    use super::*;
    use rgit_kernel::oid::HashKind;

    fn generated(seed: u64, len: usize) -> Vec<u8> {
        let mut state = seed;
        (0..len)
            .map(|_| {
                state ^= state << 13;
                state ^= state >> 7;
                state ^= state << 17;
                state as u8
            })
            .collect()
    }

    #[test]
    fn seeded_delta_instruction_and_offset_round_trips() -> Result<(), Error> {
        for seed in 1..=128 {
            let bytes = generated(seed, (seed as usize * 593) % 75_013);
            let mut newer = bytes.clone();
            let position = (seed as usize * 199) % newer.len();
            let end = newer.len().min(position + 82);
            newer.splice(position..end, generated(seed + 128, seed as usize % 200));
            let Some(delta) = encode_blob_delta(&bytes, &newer, newer.len())
                .map_err(crate::store::Error::from)?
            else {
                panic!("seeded blob delta failed for seed {seed}");
            };
            assert_eq!(apply_delta(&bytes, &delta)?, newer, "seed {seed}");
        }
        for distance in [
            1,
            127,
            128,
            129,
            16_511,
            16_512,
            16_513,
            1 << 28,
            u64::MAX - 12,
        ] {
            let mut record = Vec::new();
            object_header(&mut record, 6, 1024);
            offset_bytes(&mut record, distance);
            let (kind, size) = read_header(&mut record.as_slice(), distance + 12, HashKind::Sha1)?;
            assert!(matches!(kind, Kind::Offset(12)), "distance {distance}");
            assert_eq!(size, 1024);
        }
        Ok(())
    }

    #[test]
    fn delta_candidate_work_scales_with_window_and_object_count() -> Result<(), Error> {
        for hash in [HashKind::Sha1, HashKind::Sha256] {
            let mut previous_candidates = 0;
            let mut previous_bytes = 0;
            for count in [10u32, 100, 1000] {
                let base = generated(17, 256);
                let mut writer = PackWriter::new(Vec::new(), u64::MAX);
                let mut full = PackWriter::new(Vec::new(), u64::MAX).without_deltas();
                DELTA_BYTES.with(|work| work.set(0));
                for version in 0..count {
                    let mut id = [0; 32];
                    id[..4].copy_from_slice(&version.to_be_bytes());
                    let id = Oid::from_bytes(hash, &id[..hash.byte_len()])?;
                    let mut data = base.clone();
                    data[80..84].copy_from_slice(&version.to_le_bytes());
                    full.add(
                        id,
                        Object {
                            kind: ObjectKind::Blob,
                            data: data.clone(),
                        },
                    )?;
                    writer.add(
                        id,
                        Object {
                            kind: ObjectKind::Blob,
                            data,
                        },
                    )?;
                }
                writer.flush()?;
                let bytes = DELTA_BYTES.with(|work| work.get());
                assert!(
                    writer.candidates >= count as usize - 1,
                    "fixture needs similar objects"
                );
                assert!(writer.candidates <= WINDOW * count as usize);
                assert!(bytes <= (1 + WINDOW * BLOCK) * base.len() * count as usize);
                if previous_candidates != 0 {
                    assert!(writer.candidates < previous_candidates * 14);
                    assert!(bytes < previous_bytes * 14);
                }
                assert!(writer.output.len() * 2 < full.output.len());
                let mut depths = BTreeMap::new();
                for &(offset, _) in writer.entries.values() {
                    let mut raw = &writer.output[(offset - 12) as usize..];
                    let (kind, _) = read_header(&mut raw, offset, hash)?;
                    let depth = match kind {
                        Kind::Object(ObjectKind::Blob) => 0,
                        Kind::Offset(base) => 1 + depths[&base],
                        _ => panic!("unexpected pack entry"),
                    };
                    assert!(depth <= MAX_DEPTH);
                    depths.insert(offset, depth);
                }
                assert!(depths.values().any(|&depth| depth != 0));
                eprintln!(
                    "{hash:?}/{count}: {} candidates, {bytes} delta work bytes, {} / {} record bytes",
                    writer.candidates,
                    writer.output.len(),
                    full.output.len()
                );
                previous_candidates = writer.candidates;
                previous_bytes = bytes;
            }
        }
        Ok(())
    }
}
