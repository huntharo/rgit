//! Verify independent incremental packs in parallel. Each worker keeps a
//! pack's delta chains together and consumes exactly the bytes it checked.
use super::{
    BaseCache, Catalog, CatalogError, Error, ObjectDatabase, Oid, ReadSession, add_scan_perf,
    odb_perf_counters, pack,
};
use crate::store::bitmap;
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
        let dir = &catalog.pack_dir;
        let hash = catalog.hash;
        std::thread::scope(|scope| {
            let mut handles = Vec::new();
            for group in catalog.slots.chunks_mut(count.div_ceil(workers)) {
                handles.push(
                    std::thread::Builder::new()
                        .spawn_scoped(scope, move || {
                            let result = group
                                .iter_mut()
                                .map(|slot| {
                                    // Only one cloned reader per worker at a time.
                                    let index = slot
                                        .index
                                        .clone()
                                        .ok_or(Error::Malformed("missing scan index"))?;
                                    let pack = slot
                                        .pack
                                        .as_mut()
                                        .ok_or(Error::Malformed("missing scan pack"))?;
                                    pack.verify()?;
                                    let reader = pack.scan_reader()?;
                                    let mut local = Catalog::single_pack(dir, hash, index, reader);
                                    Self::scan_batch(&mut local, batch)
                                })
                                .collect::<Result<Option<Vec<_>>, _>>();
                            (
                                result,
                                crate::store::hotpath_counters(),
                                odb_perf_counters(),
                            )
                        })
                        .map_err(Error::from)?,
                );
            }
            // Drain every worker before interpreting fallback or errors.
            let results: Vec<_> = handles
                .into_iter()
                .map(|handle| {
                    let (result, work, perf) = handle
                        .join()
                        .map_err(|_| Error::Malformed("pack scan worker failed"))?;
                    crate::store::add_scan_work(&work);
                    add_scan_perf(&perf);
                    result
                })
                .collect();
            let mut chunks = Vec::with_capacity(count);
            let mut complete = true;
            for result in results {
                match result? {
                    Some(group) => chunks.extend(group),
                    None => complete = false,
                }
            }
            Ok(complete.then_some(chunks))
        })
    }

    fn scan_batch(local: &mut Catalog, batch: Batch<'_>) -> Result<Option<Vec<u8>>, CatalogError> {
        let index = local.scan_index(0)?;
        let entries = index
            .entries_in_pack_order()
            .collect::<Result<Vec<_>, _>>()?;
        let mut bases = local.delta_cache(0, &entries)?;
        let mut bytes = Vec::new();
        let mut output = Vec::with_capacity(match batch {
            Batch::Reuse { .. } | Batch::Disjoint { .. } => local.open_pack(0)?.len() as usize,
            Batch::Bitmap(_) => 0,
        });
        for entry in entries {
            bases.current_offset = entry.offset;
            let id = entry.oid.ok_or(Error::Malformed("missing indexed ID"))?;
            let record = local.open_pack(0)?.read_compressed(entry, &mut bytes)?;
            // Forward or external references need the general planner.
            if let pack::Kind::Reference(base) = record.kind
                && index
                    .find_offset(base)?
                    .is_none_or(|offset| offset >= entry.offset)
            {
                return Ok(None);
            }
            let checked = Self::resolve_entry(
                None,
                local,
                0,
                entry,
                BaseCache::Batch(&mut bases),
                Some(&record),
                None,
            )?;
            match batch {
                Batch::Bitmap(cache) => {
                    let _ = cache.record(id, &checked.object);
                }
                Batch::Reuse { offsets, .. } | Batch::Disjoint { offsets } => {
                    if checked.depth > usize::from(pack::write::MAX_DEPTH) {
                        return Ok(None);
                    }
                    // With every physical record retained, OFS distances
                    // stay valid across concatenation. Otherwise only the
                    // base header changes, never the zlib payload.
                    if !offsets && let pack::Kind::Offset(base) = record.kind {
                        let base = index
                            .at(base)?
                            .oid
                            .ok_or(Error::Malformed("missing indexed base"))?;
                        pack::transfer::object_header(&mut output, 7, record.size);
                        output.extend_from_slice(base.as_bytes());
                        output.extend_from_slice(record.data());
                    } else {
                        output.extend_from_slice(record.bytes());
                    }
                }
            }
        }
        Ok(Some(output))
    }
}
