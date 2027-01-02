//! Header-only enumeration of every object stored in this object directory.
//!
//! Listing the type and size of all objects needs no payload. Asking for
//! them one name at a time scatters positional reads over the packs and
//! walks each delta chain again. A scan in pack offset order reads every
//! pack once, front to back. An `OFS_DELTA` base always precedes its delta,
//! so a record's type is one table lookup and its size is the result length
//! in its own delta header.

use std::{
    cell::Cell,
    cmp::Reverse,
    collections::{BTreeMap, BinaryHeap, HashMap},
    sync::Arc,
};

use super::{
    Catalog, CatalogError, DELTA_BUDGET, DELTA_LIMIT, Error, Index, ObjectDatabase, ObjectKind,
    Oid, ReadSession, ResolvedHeader, object_limit_for_kind, pack, pack_name,
};

/// The header of one stored object and the bytes its stored copy occupies:
/// a loose file's length, or a packed record's length including its header.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct StoredHeader {
    pub(crate) id: Oid,
    pub(crate) kind: ObjectKind,
    pub(crate) size: u64,
    pub(crate) disk: u64,
}

/// A resolved record in twelve bytes. The scan keeps one per packed object.
#[derive(Clone, Copy, Default)]
struct Row {
    /// The inflated size, or `u32::MAX` when it is in [`Table::large`].
    size: u32,
    /// Delta instruction bytes along the chain. The budget fits `u32`.
    instructions: u32,
    depth: u16,
    /// Zero until the record is resolved.
    kind: u8,
}

/// Resolved headers of one pack, addressed by physical position. A delta's
/// base is usually a few records back, so the scan stays in cache.
#[derive(Default)]
struct Table {
    rows: Vec<Row>,
    large: HashMap<u32, u64>,
}

fn kind_tag(kind: ObjectKind) -> u8 {
    match kind {
        ObjectKind::Commit => 1,
        ObjectKind::Tree => 2,
        ObjectKind::Blob => 3,
        ObjectKind::Tag => 4,
    }
}

impl Table {
    fn new(count: usize) -> Self {
        Self {
            rows: vec![Row::default(); count],
            large: HashMap::new(),
        }
    }

    fn get(&self, order: usize) -> Option<ResolvedHeader> {
        let stored = self.rows.get(order)?;
        let kind = match stored.kind {
            1 => ObjectKind::Commit,
            2 => ObjectKind::Tree,
            3 => ObjectKind::Blob,
            4 => ObjectKind::Tag,
            _ => return None,
        };
        let size = if stored.size == u32::MAX {
            *self.large.get(&(order as u32))?
        } else {
            u64::from(stored.size)
        };
        Some(ResolvedHeader {
            kind,
            size,
            depth: usize::from(stored.depth),
            instructions: stored.instructions as usize,
        })
    }

    fn set(&mut self, order: usize, header: ResolvedHeader) -> Result<(), Error> {
        let size = match u32::try_from(header.size) {
            Ok(size) if size != u32::MAX => size,
            _ => {
                self.large.insert(order as u32, header.size);
                u32::MAX
            }
        };
        // Both were checked against DELTA_LIMIT and DELTA_BUDGET.
        let depth = u16::try_from(header.depth).map_err(|_| Error::Limit("delta depth"))?;
        let instructions = u32::try_from(header.instructions)
            .map_err(|_| Error::Limit("delta chain instructions"))?;
        *self
            .rows
            .get_mut(order)
            .ok_or(Error::Malformed("pack index row"))? = Row {
            size,
            instructions,
            depth,
            kind: kind_tag(header.kind),
        };
        Ok(())
    }
}

/// Offsets of the records just scanned. Most delta bases are among them.
struct Recent {
    offsets: Vec<u64>,
}

impl Recent {
    const WINDOW: usize = 8192;

    fn new() -> Self {
        Self {
            offsets: vec![0; Self::WINDOW],
        }
    }

    fn push(&mut self, order: usize, offset: u64) {
        self.offsets[order % Self::WINDOW] = offset;
    }

    /// The position of the record at `offset` among those before `order`,
    /// or `None` when it is older than the window.
    fn find(&self, order: usize, offset: u64) -> Option<usize> {
        if order > 0 && self.offsets[(order - 1) % Self::WINDOW] == offset {
            return Some(order - 1);
        }
        let (mut low, mut high) = (order.saturating_sub(Self::WINDOW), order);
        while low < high {
            let mid = low + (high - low) / 2;
            match self.offsets[mid % Self::WINDOW].cmp(&offset) {
                std::cmp::Ordering::Less => low = mid + 1,
                std::cmp::Ordering::Greater => high = mid,
                std::cmp::Ordering::Equal => return Some(mid),
            }
        }
        None
    }
}

/// One bit per OID-table row, allocated on the first duplicate.
#[derive(Default)]
pub(super) struct Shadow(Option<Vec<u64>>);

impl Shadow {
    pub(super) fn set(&mut self, row: usize, count: usize) {
        let bits = self.0.get_or_insert_with(|| vec![0; count.div_ceil(64)]);
        bits[row / 64] |= 1 << (row % 64);
    }

    pub(super) fn contains(&self, row: usize) -> bool {
        self.0
            .as_ref()
            .is_some_and(|bits| bits[row / 64] & (1 << (row % 64)) != 0)
    }
}

/// Mark shadowed rows across all `indexes` (and any `loose` OIDs) in a single
/// `O(N log P)` sorted multi-way merge instead of `O(P^2)` pairwise comparisons.
/// Earlier sources shadow later ones: `loose` shadows every pack, and
/// `indexes[i]` shadows `indexes[j]` for all `j > i`.
pub(super) fn mark_all_shadowed<I: std::ops::Deref<Target = Index>>(
    indexes: &[I],
    loose_sorted: &[Oid],
    width: usize,
) -> (Vec<Shadow>, usize) {
    let mut shadows: Vec<Shadow> = (0..indexes.len()).map(|_| Shadow::default()).collect();
    let mut comparisons = 0usize;
    if indexes.is_empty() {
        return (shadows, comparisons);
    }
    // Single-pack fast path: merge `loose_sorted` directly against `indexes[0]`.
    if indexes.len() == 1 {
        let index: &Index = &indexes[0];
        let count = index.object_count();
        if count > 0 && !loose_sorted.is_empty() {
            let oids = index.raw_oids();
            let mut row = 0usize;
            for &id in loose_sorted {
                let target = id.as_bytes();
                while row < count {
                    comparisons += 1;
                    match oids[row * width..][..width].cmp(target) {
                        std::cmp::Ordering::Less => row += 1,
                        std::cmp::Ordering::Equal => {
                            shadows[0].set(row, count);
                            row += 1;
                            break;
                        }
                        std::cmp::Ordering::Greater => break,
                    }
                }
            }
        }
        return (shadows, comparisons);
    }

    // Source 0 = loose objects; source `1 + i` = `indexes[i]`.
    // Ordering the heap key by `(oid_bytes, source_idx)` guarantees the
    // earliest (highest-precedence) owner pops first for any duplicate OID.
    let mut heap: BinaryHeap<Reverse<([u8; 32], usize, usize)>> =
        BinaryHeap::with_capacity(indexes.len() + usize::from(!loose_sorted.is_empty()));
    if !loose_sorted.is_empty() {
        let mut key = [0u8; 32];
        key[..width].copy_from_slice(loose_sorted[0].as_bytes());
        heap.push(Reverse((key, 0, 0)));
    }
    for (i, index) in indexes.iter().enumerate() {
        let idx: &Index = index;
        if idx.object_count() > 0 {
            let mut key = [0u8; 32];
            key[..width].copy_from_slice(&idx.raw_oids()[..width]);
            heap.push(Reverse((key, i + 1, 0)));
        }
    }

    let mut last_oid: Option<[u8; 32]> = None;
    while let Some(Reverse((key, source, row))) = heap.pop() {
        comparisons += 1;
        if last_oid == Some(key) {
            if source > 0 {
                let idx: &Index = &indexes[source - 1];
                shadows[source - 1].set(row, idx.object_count());
            }
        } else {
            last_oid = Some(key);
        }
        let next_row = row + 1;
        if source == 0 {
            if next_row < loose_sorted.len() {
                let mut next_key = [0u8; 32];
                next_key[..width].copy_from_slice(loose_sorted[next_row].as_bytes());
                heap.push(Reverse((next_key, 0, next_row)));
            }
        } else {
            let idx: &Index = &indexes[source - 1];
            if next_row < idx.object_count() {
                let mut next_key = [0u8; 32];
                next_key[..width].copy_from_slice(&idx.raw_oids()[next_row * width..][..width]);
                heap.push(Reverse((next_key, source, next_row)));
            }
        }
    }
    (shadows, comparisons)
}

/// Apply one delta header to its resolved base, with the same checks and
/// in the same order as a point lookup of the delta.
fn apply_delta(base: ResolvedHeader, record: &pack::RecordHeader) -> Result<ResolvedHeader, Error> {
    let (source, target) = record.delta.ok_or(Error::Malformed("delta header"))?;
    let depth = base.depth + 1;
    if depth > DELTA_LIMIT {
        return Err(Error::Limit("delta depth"));
    }
    let instructions = base.instructions + record.size;
    if instructions > DELTA_BUDGET {
        return Err(Error::Limit("delta chain instructions"));
    }
    if source != base.size {
        return Err(Error::Malformed("delta base size"));
    }
    if target > object_limit_for_kind(base.kind) as u64 {
        return Err(Error::Limit("delta result size"));
    }
    Ok(ResolvedHeader {
        kind: base.kind,
        size: target,
        depth,
        instructions,
    })
}

/// Resolve every record of `slot` in offset order, reporting each once
/// with its physical position, header and record length.
fn scan_slot(
    db: &ObjectDatabase,
    catalog: &mut Catalog,
    slot: usize,
    index: &Index,
    table: &mut Table,
    mut resolved: impl FnMut(usize, ResolvedHeader, u64) -> Result<(), CatalogError>,
) -> Result<(), CatalogError> {
    let count = index.object_count();
    let data_end = {
        let pack = catalog.open_pack(slot)?;
        pack.sequential_reads();
        pack.data_end()
    };
    let mut recent = Recent::new();
    let mut consume = |catalog: &mut Catalog, order: usize, record: pack::RecordHeader| {
        let offset = index.offset_at_order(order);
        let end = index.offset_at_order_end(order, data_end);
        let header = match record.kind {
            pack::Kind::Object(kind) => ResolvedHeader {
                kind,
                size: record.size as u64,
                depth: 0,
                instructions: 0,
            },
            pack::Kind::Offset(base) => {
                let base = match recent.find(order, base) {
                    Some(base) => base,
                    None => index
                        .order_of_offset(base)
                        .ok_or(Error::Malformed("pack offset outside index"))?,
                };
                // The base starts before this record, so it is resolved.
                let base = table.get(base).ok_or(Error::Malformed("delta base"))?;
                apply_delta(base, &record)?
            }
            pack::Kind::Reference(id) => {
                let local = match index.row_of(id)? {
                    Some(base) => index.order_of_row(base).and_then(|base| table.get(base)),
                    None => None,
                };
                if let Some(base) = local {
                    apply_delta(base, &record)?
                } else {
                    // A base later in this pack, in another pack or loose.
                    // The point resolver handles each and bounds the chain.
                    catalog.resolve_header(db, slot, index.entry_at(order)?)?;
                    *catalog
                        .headers
                        .get(&(slot, offset))
                        .ok_or(Error::Malformed("delta header"))?
                }
            }
        };
        recent.push(order, offset);
        table.set(order, header)?;
        resolved(order, header, end - offset)
    };

    #[cfg(unix)]
    if count >= 131_072 && data_end >= 16 * 1024 * 1024 {
        let workers = std::thread::available_parallelism().map_or(1, |n| n.get().min(8));
        if workers > 1 {
            let pack = catalog.open_pack(slot)?;
            let readers = (0..workers)
                .map(|_| pack.private_window_reader(256 * 1024, 2))
                .collect::<Result<Vec<_>, _>>()?;
            return parallel_records(index, data_end, readers, |order, record| {
                consume(catalog, order, record)
            });
        }
    }
    let mut stream = catalog.header_stream.take();
    for order in 0..count {
        let offset = index.offset_at_order(order);
        let end = index.offset_at_order_end(order, data_end);
        let record = catalog
            .open_pack(slot)?
            .scan_header(offset, end, &mut stream)?;
        consume(catalog, order, record)?;
    }
    catalog.header_stream = stream;
    Ok(())
}

// Only the independent prefix/zlib work runs ahead. Resolve dependencies,
// check chain budgets and emit in physical order, including the valid prefix
// of a chunk with a corrupt record. Each worker can queue just one chunk.
#[cfg(unix)]
fn parallel_records(
    index: &Index,
    data_end: u64,
    readers: Vec<pack::Pack>,
    mut consume: impl FnMut(usize, pack::RecordHeader) -> Result<(), CatalogError>,
) -> Result<(), CatalogError> {
    const CHUNK: usize = 4096;
    let workers = readers.len();
    let count = index.object_count();
    let io = crate::fsx::current_io_scope();
    std::thread::scope(|scope| {
        let mut tasks = Vec::new();
        let mut inputs = Vec::new();
        for (lane, mut reader) in readers.into_iter().enumerate() {
            let (tx, rx) = std::sync::mpsc::sync_channel(1);
            inputs.push(rx);
            let io = io.clone();
            tasks.push(
                std::thread::Builder::new()
                    .spawn_scoped(scope, move || {
                        let _guard = crate::fsx::enter_io_scope(io);
                        let mut stream = None;
                        for start in (lane * CHUNK..count).step_by(workers * CHUNK) {
                            let end = (start + CHUNK).min(count);
                            let mut records = Vec::with_capacity(end - start);
                            let mut error = None;
                            for order in start..end {
                                let offset = index.offset_at_order(order);
                                let limit = index.offset_at_order_end(order, data_end);
                                match reader.scan_header(offset, limit, &mut stream) {
                                    Ok(record) => records.push(record),
                                    Err(err) => {
                                        error = Some(err);
                                        break;
                                    }
                                }
                            }
                            let failed = error.is_some();
                            if tx.send((records, error)).is_err() || failed {
                                break;
                            }
                        }
                        (crate::store::hotpath_counters(), super::odb_perf_counters())
                    })
                    .map_err(Error::from)?,
            );
        }
        for (chunk, start) in (0..count).step_by(CHUNK).enumerate() {
            let (records, error) = inputs[chunk % workers]
                .recv()
                .map_err(|_| Error::Malformed("header scan worker failed"))?;
            super::count_bytes(|perf| perf.parallel_header_chunks += 1);
            for (i, record) in records.into_iter().enumerate() {
                consume(start + i, record)?;
            }
            if let Some(err) = error {
                return Err(err.into());
            }
        }
        for task in tasks {
            let (work, perf) = task
                .join()
                .map_err(|_| Error::Malformed("header scan worker failed"))?;
            crate::store::count_work(|w| {
                w.pack_headers += work.pack_headers;
                w.delta_header_bytes += work.delta_header_bytes;
            });
            super::add_scan_perf(&perf);
        }
        Ok(())
    })
}

impl<D: std::borrow::Borrow<ObjectDatabase>> ReadSession<D> {
    /// Visit the header of every distinct object in this object directory
    /// without inflating a payload. `loose` maps each loose object to its
    /// file length. A loose copy is reported in preference to a packed one,
    /// and the newest pack in preference to an older one, as a read would.
    ///
    /// With `ordered`, objects arrive in name order. Otherwise loose objects
    /// come first, then each pack from newest to oldest in offset order.
    /// Replacement objects are never substituted: each name reports the
    /// object stored under it.
    ///
    /// Returns `false` before visiting anything when a pack is known only to
    /// a multi-pack index. A caller must then look the objects up by name.
    pub(crate) fn scan_headers<E: From<Error>>(
        &mut self,
        loose: &BTreeMap<Oid, u64>,
        ordered: bool,
        visit: &mut dyn FnMut(StoredHeader) -> Result<(), E>,
    ) -> Result<bool, E> {
        let mut failure = None;
        let visited = Cell::new(false);
        let result = self.with_catalog(|db, catalog| {
            if visited.get() {
                // A retired pack restarts catalog discovery. Rows already
                // reported cannot be taken back.
                return Err(Error::Malformed("pack changed during object enumeration").into());
            }
            scan(db, catalog, loose, ordered, &mut |header| {
                visited.set(true);
                visit(header).map_err(|error| {
                    failure = Some(error);
                    CatalogError::Store(Error::Malformed("object enumeration visitor"))
                })
            })
        });
        match failure {
            Some(error) => Err(error),
            None => Ok(result?),
        }
    }
}

fn scan(
    db: &ObjectDatabase,
    mut catalog: Option<&mut Catalog>,
    loose: &BTreeMap<Oid, u64>,
    ordered: bool,
    visit: &mut dyn FnMut(StoredHeader) -> Result<(), CatalogError>,
) -> Result<bool, CatalogError> {
    // Newest pack first. A MIDX-only pack has no record boundaries.
    let mut slots = Vec::new();
    if let Some(catalog) = catalog.as_deref_mut() {
        if catalog.slots.iter().any(|slot| !slot.has_index) {
            return Ok(false);
        }
        for slot in 0..catalog.slots.len() {
            let name = pack_name(&catalog.slots[slot].idx_name)?;
            let mtime = catalog
                .pack_dir
                .lstat(&name)
                .map_err(Error::from)?
                .ok_or(CatalogError::Unavailable("missing indexed pack"))?
                .mtime;
            slots.push((Reverse(mtime), name, slot));
        }
        slots.sort_unstable();
    }
    let mut indexes: Vec<Arc<Index>> = Vec::with_capacity(slots.len());
    if let Some(catalog) = catalog.as_deref_mut() {
        for &(_, _, slot) in &slots {
            catalog.index(slot)?;
            indexes.push(catalog.scan_index(slot)?);
            // A repack can retire a pack while an earlier one is scanned.
            // Open them all before the first row, while a missing pack can
            // still restart the scan on a fresh catalog.
            catalog.open_pack(slot)?;
        }
    }

    let mut loose_rows = Vec::with_capacity(loose.len());
    for (&id, &disk) in loose {
        if let Some((kind, size)) = db.loose_header(id)? {
            loose_rows.push(StoredHeader {
                id,
                kind,
                size,
                disk,
            });
        } else {
            // Pruned or packed since it was listed. Only a pack can still
            // answer for it.
            let mut packed = false;
            for index in &indexes {
                packed |= index.row_of(id)?.is_some();
            }
            if !packed {
                return Err(Error::MissingObject(id).into());
            }
        }
    }

    let loose_ids: Vec<Oid> = loose_rows.iter().map(|h| h.id).collect();
    let (shadows, _) = mark_all_shadowed(&indexes, &loose_ids, db.kind.byte_len());

    if !ordered {
        for &header in &loose_rows {
            visit(header)?;
        }
    }
    let mut tables = Vec::with_capacity(if ordered { slots.len() } else { 0 });
    let mut data_ends = Vec::with_capacity(tables.capacity());
    if let Some(catalog) = catalog {
        for (i, &(_, _, slot)) in slots.iter().enumerate() {
            let index = &indexes[i];
            let shadow = &shadows[i];
            let mut table = Table::new(index.object_count());
            scan_slot(
                db,
                catalog,
                slot,
                index,
                &mut table,
                |order, header, disk| {
                    if ordered {
                        return Ok(());
                    }
                    let row = index.row_at_order(order);
                    if shadow.contains(row) {
                        return Ok(());
                    }
                    visit(StoredHeader {
                        id: index.oid_at_row(row)?,
                        kind: header.kind,
                        size: header.size,
                        disk,
                    })
                },
            )?;
            if ordered {
                tables.push(table);
                data_ends.push(catalog.open_pack(slot)?.data_end());
            }
        }
    }
    if !ordered {
        return Ok(true);
    }

    // Each object is unshadowed in exactly one source, so a merge of the
    // sorted sources yields every name once. Source 0 is the loose list.
    let orders: Vec<Vec<u32>> = indexes
        .iter()
        .map(|index| {
            let mut orders = vec![0; index.object_count()];
            for order in 0..orders.len() {
                orders[index.row_at_order(order)] = order as u32;
            }
            orders
        })
        .collect();
    let mut cursors = vec![0usize; indexes.len() + 1];
    let mut heap = BinaryHeap::new();
    let next = |source: usize, cursors: &mut [usize]| -> Result<Option<Oid>, Error> {
        if source == 0 {
            return Ok(loose_rows.get(cursors[0]).map(|header| header.id));
        }
        let (index, shadow) = (&indexes[source - 1], &shadows[source - 1]);
        while cursors[source] < index.object_count() && shadow.contains(cursors[source]) {
            cursors[source] += 1;
        }
        if cursors[source] == index.object_count() {
            return Ok(None);
        }
        index.oid_at_row(cursors[source]).map(Some)
    };
    for source in 0..cursors.len() {
        if let Some(id) = next(source, &mut cursors)? {
            heap.push(Reverse((id, source)));
        }
    }
    while let Some(Reverse((id, source))) = heap.pop() {
        let row = cursors[source];
        if source == 0 {
            visit(loose_rows[row])?;
        } else {
            let index = &indexes[source - 1];
            let order = orders[source - 1][row] as usize;
            let header = tables[source - 1]
                .get(order)
                .ok_or(Error::Malformed("pack index row"))?;
            visit(StoredHeader {
                id,
                kind: header.kind,
                size: header.size,
                disk: index.offset_at_order_end(order, data_ends[source - 1])
                    - index.offset_at_order(order),
            })?;
        }
        cursors[source] += 1;
        if let Some(id) = next(source, &mut cursors)? {
            heap.push(Reverse((id, source)));
        }
    }
    Ok(true)
}
