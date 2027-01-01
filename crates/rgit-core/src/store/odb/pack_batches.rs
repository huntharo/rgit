//! Verify independent incremental packs in parallel. Each worker keeps a
//! pack's delta chains together and consumes exactly the bytes it checked.
use super::{
    Catalog, CatalogError, DELTA_BUDGET, DELTA_LIMIT, Error, Object, ObjectDatabase, Oid,
    ReadSession, add_scan_perf, bump_delta_apply, object_limit_for_kind, odb_perf_counters, pack,
};
use crate::store::{bitmap, loose};
use rgit_kernel::oid::ObjectKind;
use std::collections::{BTreeSet, HashSet};

#[derive(Clone, Copy)]
pub(super) enum Batch<'a> {
    Bitmap(&'a bitmap::Inventory),
    Disjoint {
        offsets: bool,
    },
    Reuse {
        ids: &'a BTreeSet<Oid>,
        offsets: bool,
    },
}

struct BatchWorkerScratch {
    pack_buf: Vec<u8>,
    decode: pack::DecodeBuffers,
    inflated: Vec<u8>,
    leaf_buf: Vec<u8>,
    headers: Vec<(pack::Kind, usize, usize, u32)>,
    is_base: Vec<bool>,
    bases: Vec<Option<(ObjectKind, Vec<u8>)>>,
    depths: Vec<u16>,
    delta_bytes: Vec<usize>,
}

impl BatchWorkerScratch {
    fn new() -> Self {
        Self {
            pack_buf: Vec::new(),
            decode: pack::DecodeBuffers::default(),
            inflated: Vec::new(),
            leaf_buf: Vec::new(),
            headers: Vec::new(),
            is_base: Vec::new(),
            bases: Vec::new(),
            depths: Vec::new(),
            delta_bytes: Vec::new(),
        }
    }
}

impl<D: std::borrow::Borrow<ObjectDatabase>> ReadSession<D> {
    pub(crate) fn complete_pack_chunks(
        &mut self,
        ids: &BTreeSet<Oid>,
        offsets: bool,
    ) -> Result<Option<Vec<Vec<u8>>>, Error> {
        if self.shards().0 != [0; 4] {
            return Ok(None);
        }
        self.with_catalog(|db, catalog| {
            let Some(catalog) = catalog else {
                return Ok(None);
            };
            if !db.replacements.is_empty() || !db.alternates.is_empty() || catalog.midx.is_empty() {
                return Ok(None);
            }
            Self::pack_batches(catalog, Batch::Reuse { ids, offsets })
        })
    }

    /// Bound retained compressed bytes and the extra REF_DELTA header
    /// space. Larger packs have their own within-pack scan parallelism.
    pub(super) fn pack_batches(
        catalog: &mut Catalog,
        batch: Batch<'_>,
    ) -> Result<Option<Vec<Vec<u8>>>, CatalogError> {
        let count = catalog.slots.len();
        if count < 2 || count > catalog.open_limit || !cfg!(unix) {
            return Ok(None);
        }
        let mut rows = 0;
        for slot in 0..count {
            let Some(index) = catalog.index(slot)? else {
                return Ok(None);
            };
            if index.object_count() >= 4096 {
                return Ok(None);
            }
            rows += index.object_count();
        }
        if rows < 1024 {
            return Ok(None);
        }
        if let Batch::Reuse { ids, .. } = batch {
            if rows != ids.len() {
                return Ok(None);
            }
            // Equality of counts alone cannot rule out duplicate copies.
            let mut remaining: HashSet<&[u8]> = ids.iter().map(|id| id.as_bytes()).collect();
            for slot in 0..count {
                let index = catalog.scan_index(slot)?;
                for name in index.raw_oids().chunks_exact(catalog.hash.byte_len()) {
                    if !remaining.remove(name) {
                        return Ok(None);
                    }
                }
            }
        }
        let mut bytes = 0;
        for slot in 0..count {
            bytes += catalog.open_pack(slot)?.len();
            if bytes > 32 * 1024 * 1024 {
                return Ok(None);
            }
        }
        let workers = std::thread::available_parallelism().map_or(1, |n| n.get().min(8).min(count));
        let hash = catalog.hash;
        // Pair each slot with its original index and distribute in descending
        // object-count order (LPT) across worker lanes so uneven pack sizes
        // finish simultaneously while preserving exact output chunk order.
        let mut items: Vec<(usize, std::sync::Arc<pack::Index>, pack::Pack)> =
            Vec::with_capacity(count);
        for (slot_idx, slot) in catalog.slots.iter_mut().enumerate() {
            let index = slot
                .index
                .clone()
                .ok_or(Error::Malformed("missing scan index"))?;
            let pack = slot
                .pack
                .take()
                .ok_or(Error::Malformed("missing scan pack"))?;
            items.push((slot_idx, index, pack));
        }
        items.sort_unstable_by_key(|item| std::cmp::Reverse(item.1.object_count()));
        let mut buckets: Vec<Vec<(usize, std::sync::Arc<pack::Index>, pack::Pack)>> =
            (0..workers).map(|_| Vec::new()).collect();
        for (i, item) in items.into_iter().enumerate() {
            buckets[i % workers].push(item);
        }
        std::thread::scope(|scope| {
            let mut handles = Vec::with_capacity(workers);
            for mut bucket in buckets {
                handles.push(
                    std::thread::Builder::new()
                        .spawn_scoped(scope, move || {
                            let mut scratch = BatchWorkerScratch::new();
                            let mut lane_out: Vec<(usize, pack::Pack, Option<Vec<u8>>)> =
                                Vec::with_capacity(bucket.len());
                            let mut err: Option<CatalogError> = None;
                            let mut aborted = false;
                            for (slot_idx, index, mut pack) in bucket.drain(..) {
                                if aborted || err.is_some() {
                                    lane_out.push((slot_idx, pack, None));
                                    continue;
                                }
                                match Self::scan_batch_fast(
                                    &mut pack,
                                    &index,
                                    hash,
                                    batch,
                                    &mut scratch,
                                ) {
                                    Ok(Some(chunk)) => lane_out.push((slot_idx, pack, Some(chunk))),
                                    Ok(None) => {
                                        aborted = true;
                                        lane_out.push((slot_idx, pack, None));
                                    }
                                    Err(e) => {
                                        err = Some(e);
                                        lane_out.push((slot_idx, pack, None));
                                    }
                                }
                            }
                            (
                                lane_out,
                                err,
                                crate::store::hotpath_counters(),
                                odb_perf_counters(),
                            )
                        })
                        .map_err(Error::from)?,
                );
            }
            // Restore packs into `catalog.slots` and drain every worker before
            // interpreting fallback or errors.
            let mut first_err: Option<CatalogError> = None;
            let mut ordered: Vec<Option<Vec<u8>>> = vec![None; count];
            let mut complete = true;
            for handle in handles {
                let (lane_out, err, work, perf) = handle
                    .join()
                    .map_err(|_| Error::Malformed("pack scan worker failed"))?;
                crate::store::add_scan_work(&work);
                add_scan_perf(&perf);
                if first_err.is_none() && err.is_some() {
                    first_err = err;
                }
                for (slot_idx, pack, chunk) in lane_out {
                    catalog.slots[slot_idx].pack = Some(pack);
                    match chunk {
                        Some(data) => ordered[slot_idx] = Some(data),
                        None => complete = false,
                    }
                }
            }
            if let Some(err) = first_err {
                return Err(err);
            }
            if !complete {
                return Ok(None);
            }
            let chunks: Vec<Vec<u8>> = ordered.into_iter().flatten().collect();
            Ok((chunks.len() == count).then_some(chunks))
        })
    }

    /// Single-read, zero-HashMap, ordinal-indexed verified scan over one small
    /// packfile, reusing the worker's buffers across packs to eliminate repeated
    /// `pread64`s and glibc arena `mprotect` TLB shootdowns.
    fn scan_batch_fast(
        pack: &mut pack::Pack,
        index: &pack::Index,
        hash: rgit_kernel::oid::HashKind,
        batch: Batch<'_>,
        scratch: &mut BatchWorkerScratch,
    ) -> Result<Option<Vec<u8>>, CatalogError> {
        pack.read_whole_and_verify(&mut scratch.pack_buf)?;
        let pack_end = pack.end_offset();
        let n = index.object_count();

        scratch.headers.clear();
        scratch.headers.reserve(n);
        scratch.is_base.clear();
        scratch.is_base.resize(n, false);

        // Pass 1: parse in-memory record headers in physical order, mark bases,
        // and detect forward/external REF_DELTA early before inflating anything.
        for pos in 0..n {
            let offset = index.offset_at_order(pos);
            let end = index.offset_at_order_end(pos, pack_end);
            let rec_len = end
                .checked_sub(offset)
                .ok_or(Error::Malformed("pack offset order"))?;
            let raw = scratch
                .pack_buf
                .get(offset as usize..end as usize)
                .ok_or(Error::Malformed("pack record bounds"))?;
            let mut rest = raw;
            let (kind, size) = pack::read_header(&mut rest, offset, hash)?;
            if rec_len > pack::compressed_limit_for_kind(kind) as u64 {
                return Err(Error::Limit("compressed pack entry size").into());
            }
            let hdr_len = raw.len() - rest.len();
            let base_pos = match kind {
                pack::Kind::Object(obj_kind) => {
                    if size > object_limit_for_kind(obj_kind) {
                        return Err(Error::Limit("object size").into());
                    }
                    u32::MAX
                }
                pack::Kind::Offset(base_off) => {
                    let bp = index
                        .order_of_offset(base_off)
                        .ok_or(Error::Malformed("pack offset outside index"))?;
                    if bp >= pos {
                        return Err(Error::DeltaCycle.into());
                    }
                    scratch.is_base[bp] = true;
                    bp as u32
                }
                pack::Kind::Reference(base_oid) => {
                    match index
                        .row_of(base_oid)?
                        .and_then(|row| index.order_of_row(row))
                    {
                        Some(bp) if bp < pos => {
                            scratch.is_base[bp] = true;
                            bp as u32
                        }
                        // Defer fallback to Pass 2 so CRC/record-read accounting
                        // matches the sequential scan up to the first forward/external ref.
                        _ => u32::MAX,
                    }
                }
            };
            scratch.headers.push((kind, size, hdr_len, base_pos));
        }

        scratch.bases.clear();
        scratch.bases.resize_with(n, || None);
        scratch.depths.clear();
        scratch.depths.resize(n, 0);
        scratch.delta_bytes.clear();
        scratch.delta_bytes.resize(n, 0);

        let mut output = Vec::with_capacity(match batch {
            Batch::Reuse { .. } | Batch::Disjoint { .. } => {
                (pack_end as usize).saturating_sub(pack::PACK_HEADER as usize)
            }
            Batch::Bitmap(_) => 0,
        });

        // Pass 2: verify CRC32, inflate, reconstruct deltas in O(1), verify
        // object hash, and emit checked records directly from `scratch.pack_buf`.
        for pos in 0..n {
            let offset = index.offset_at_order(pos);
            let end = index.offset_at_order_end(pos, pack_end);
            let raw = &scratch.pack_buf[offset as usize..end as usize];
            let expected_crc = index.crc_at_order(pos)?;
            if crc32fast::hash(raw) != expected_crc {
                return Err(Error::Checksum("pack entry").into());
            }
            pack::Pack::bump_record_read();
            let id = index.oid_at_order(pos)?;
            let (kind, size, hdr_len, base_pos) = scratch.headers[pos];
            let payload = &raw[hdr_len..];

            let (obj_kind, data, depth) = match kind {
                pack::Kind::Object(obj_kind) => {
                    scratch
                        .decode
                        .inflate_bytes_into(payload, size, &mut scratch.inflated)?;
                    if loose::object_id(hash, obj_kind, &scratch.inflated)? != id {
                        return Err(Error::HashMismatch(id).into());
                    }
                    scratch.depths[pos] = 0;
                    scratch.delta_bytes[pos] = 0;
                    let keep = if scratch.is_base[pos] || matches!(batch, Batch::Bitmap(_)) {
                        Some(std::mem::take(&mut scratch.inflated))
                    } else {
                        None
                    };
                    (obj_kind, keep, 0u16)
                }
                pack::Kind::Offset(_) | pack::Kind::Reference(_) => {
                    if base_pos == u32::MAX {
                        return Ok(None);
                    }
                    let bp = base_pos as usize;
                    let depth = scratch.depths[bp] + 1;
                    if usize::from(depth) > DELTA_LIMIT {
                        return Err(Error::Limit("delta depth").into());
                    }
                    let declared_delta = scratch.delta_bytes[bp].saturating_add(size);
                    if declared_delta > DELTA_BUDGET {
                        return Err(Error::Limit("delta chain instructions").into());
                    }
                    scratch
                        .decode
                        .inflate_bytes_into(payload, size, &mut scratch.inflated)?;
                    let total_delta =
                        scratch.delta_bytes[bp].saturating_add(scratch.inflated.len());
                    if total_delta > DELTA_BUDGET {
                        return Err(Error::Limit("delta chain instructions").into());
                    }
                    let (base_kind, base_data) = scratch.bases[bp]
                        .as_ref()
                        .ok_or(Error::Malformed("missing resolved delta base"))?;
                    let base_kind = *base_kind;
                    bump_delta_apply();
                    let need_owned = scratch.is_base[pos] || matches!(batch, Batch::Bitmap(_));
                    let keep = if need_owned {
                        let resolved = pack::apply_delta_bounded(
                            base_data,
                            &scratch.inflated,
                            object_limit_for_kind(base_kind),
                        )?;
                        if loose::object_id(hash, base_kind, &resolved)? != id {
                            return Err(Error::HashMismatch(id).into());
                        }
                        Some(resolved)
                    } else {
                        pack::apply_delta_bounded_into(
                            base_data,
                            &scratch.inflated,
                            object_limit_for_kind(base_kind),
                            &mut scratch.leaf_buf,
                        )?;
                        if loose::object_id(hash, base_kind, &scratch.leaf_buf)? != id {
                            return Err(Error::HashMismatch(id).into());
                        }
                        if scratch.leaf_buf.capacity() > 1024 * 1024 {
                            scratch.leaf_buf = Vec::new();
                        }
                        None
                    };
                    scratch.depths[pos] = depth;
                    scratch.delta_bytes[pos] = total_delta;
                    (base_kind, keep, depth)
                }
            };

            match batch {
                Batch::Bitmap(cache) => {
                    let Some(bytes) = data else {
                        return Err(Error::Malformed("missing bitmap payload").into());
                    };
                    let obj = Object {
                        kind: obj_kind,
                        data: bytes,
                    };
                    let _ = cache.record(id, &obj);
                    if scratch.is_base[pos] {
                        scratch.bases[pos] = Some((obj.kind, obj.data));
                    }
                }
                Batch::Reuse { offsets, .. } | Batch::Disjoint { offsets } => {
                    if usize::from(depth) > usize::from(pack::write::MAX_DEPTH) {
                        return Ok(None);
                    }
                    if scratch.is_base[pos]
                        && let Some(bytes) = data
                    {
                        scratch.bases[pos] = Some((obj_kind, bytes));
                    }
                    if !offsets && let pack::Kind::Offset(_) = kind {
                        let base_oid = index.oid_at_order(base_pos as usize)?;
                        pack::transfer::object_header(&mut output, 7, size);
                        output.extend_from_slice(base_oid.as_bytes());
                        output.extend_from_slice(payload);
                    } else {
                        output.extend_from_slice(raw);
                    }
                }
            }
            if scratch.inflated.capacity() > 1024 * 1024 {
                scratch.inflated = Vec::new();
            }
        }
        scratch.bases.clear();
        Ok(Some(output))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rgit_kernel::oid::HashKind;
    use std::io::Write;

    #[test]
    fn scan_batch_fast_rejects_oversized_delta_before_inflating()
    -> Result<(), Box<dyn std::error::Error>> {
        let dir = tempfile::tempdir()?;
        let base_data = b"base";
        let base_oid = loose::object_id(HashKind::Sha1, ObjectKind::Blob, base_data)?;

        let mut base_rec = Vec::new();
        pack::transfer::object_header(&mut base_rec, 3, base_data.len());
        crate::write::object::compress_at(&mut base_rec, &[], base_data, 1)?;
        let base_off = pack::PACK_HEADER;
        let base_crc = crc32fast::hash(&base_rec);

        // Entry 1: valid 7-byte OFS_DELTA onto Entry 0 ("base" -> "bas1") so
        // `delta_bytes[1] == 7` after resolving the first delta step.
        let mid_data = b"bas1";
        let mid_oid = loose::object_id(HashKind::Sha1, ObjectKind::Blob, mid_data)?;
        let mid_delta: &[u8] = &[4, 4, 4, b'b', b'a', b's', b'1'];
        let mid_off = base_off + base_rec.len() as u64;
        let mut mid_rec = Vec::new();
        pack::transfer::object_header(&mut mid_rec, 6, mid_delta.len());
        let mid_dist = mid_off - base_off;
        assert!(mid_dist < 128);
        mid_rec.push(mid_dist as u8);
        crate::write::object::compress_at(&mut mid_rec, &[], mid_delta, 1)?;
        let mid_crc = crc32fast::hash(&mid_rec);

        // Entry 2: OFS_DELTA onto Entry 1 declaring inflated size = DELTA_BUDGET
        // (passes Pass 1's single-entry 64 MiB header cap) with truncated zlib
        // bytes [0x00, 0x00]. Because `7 + DELTA_BUDGET > DELTA_BUDGET`, Pass 2
        // must return Error::Limit("delta chain instructions") BEFORE inflating.
        let delta_off = mid_off + mid_rec.len() as u64;
        let mut delta_rec = Vec::new();
        pack::transfer::object_header(&mut delta_rec, 6, DELTA_BUDGET);
        let dist = delta_off - mid_off;
        assert!(dist < 128);
        delta_rec.push(dist as u8);
        delta_rec.extend_from_slice(&[0x00, 0x00]);
        let delta_crc = crc32fast::hash(&delta_rec);

        let mut pack_bytes = Vec::new();
        let pack_oid = {
            let mut stream = pack::PackStream::start(&mut pack_bytes, HashKind::Sha1, 3)?;
            stream.write_all(&base_rec)?;
            stream.write_all(&mid_rec)?;
            stream.write_all(&delta_rec)?;
            stream.finish()?
        };

        let delta_oid = Oid::Sha1([0x11; 20]);
        let mut entries = vec![
            (base_oid, base_off, base_crc),
            (mid_oid, mid_off, mid_crc),
            (delta_oid, delta_off, delta_crc),
        ];
        entries.sort_unstable_by_key(|&(id, _, _)| id);
        let idx_bytes = pack::transfer::encode_index_from_sorted(pack_oid, &entries, None)?;

        std::fs::write(dir.path().join("test.pack"), &pack_bytes)?;
        let anchor = crate::fsx::Anchor::open(dir.path(), crate::fsx::Root::CommonDir)?;
        let index = pack::Index::parse(HashKind::Sha1, idx_bytes)?;
        let mut pack_file = pack::Pack::open(&anchor, b"test.pack", HashKind::Sha1, Some(&index))?;
        let mut scratch = BatchWorkerScratch::new();

        let res = ReadSession::<&ObjectDatabase>::scan_batch_fast(
            &mut pack_file,
            &index,
            HashKind::Sha1,
            Batch::Disjoint { offsets: true },
            &mut scratch,
        );
        match res {
            Err(CatalogError::Store(Error::Limit("delta chain instructions"))) => Ok(()),
            Err(CatalogError::Store(other)) => {
                panic!("expected pre-inflate delta budget limit error, got: {other:?}")
            }
            Err(_) => {
                panic!("expected pre-inflate delta budget limit error, got non-store CatalogError")
            }
            Ok(_) => panic!("oversized delta must fail before inflate"),
        }
    }
}
