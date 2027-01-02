//! Reachability bitmap v1 for pack indexes and standalone multi-pack indexes.

pub(crate) mod ewah;

use std::collections::{BTreeMap, BTreeSet, HashMap};

use crate::fsx::{Anchor, Kind};

use super::{
    Error, HashKind, ObjectKind, Oid, loose,
    midx::Midx,
    odb::{ObjectDatabase, PACK_INDEX_LIMIT, PACK_LIMIT, ReadSession},
    pack::{Index, check_pack_trailer, verify_index, wide, word},
};
use ewah::{Bits, Ewah};

const FULL_DAG: u16 = 1;
const HASH_CACHE: u16 = 4;
const LOOKUP_TABLE: u16 = 16;
const PSEUDO_MERGES: u16 = 32;
// Four type bitmaps, up to 32 selections and a four-byte hash per
// object, with room for EWAH framing and reader extensions.
pub(crate) const MAX_BITMAP: usize = 256 * 1024 * 1024;
const MAX_OBJECTS: usize = crate::store::pack::MAX_PACK_OBJECTS;
// Retain at most 1 GiB of four-byte links. This is a cache budget, not a limit
// on the graph: rows past it are decoded again when a pass needs them. Width
// must not decide what is kept. Root trees are wide, and reloading them means
// replaying long delta chains in random order, twice for every tree.
const MAX_CACHED_LINKS: usize = 256 * 1024 * 1024;
const MAX_SELECTED: usize = 32;

#[cfg(test)]
std::thread_local! {
    /// 64-bit words combined while expanding bitmap roots (scaling oracle).
    pub(crate) static BITMAP_WORDS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    /// Object IDs `encode` had to look up to build its graph.
    pub(crate) static BITMAP_ID_LOOKUPS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    /// Objects decoded by `encode` because no pass had retained their links.
    pub(crate) static BITMAP_ROW_LOADS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    /// Exhaust the link cache on small fixtures.
    pub(crate) static LINK_BUDGET: std::cell::Cell<usize> =
        const { std::cell::Cell::new(MAX_CACHED_LINKS) };
}

fn link_budget() -> usize {
    #[cfg(test)]
    return LINK_BUDGET.get();
    #[cfg(not(test))]
    MAX_CACHED_LINKS
}

pub(crate) struct Layout {
    ids: Vec<Oid>,
    /// Index row in bitmap order.
    order: Vec<usize>,
}

impl Layout {
    pub(crate) fn pack(rows: impl IntoIterator<Item = (Oid, u64)>) -> Self {
        let (ids, offsets): (Vec<_>, Vec<_>) = rows.into_iter().unzip();
        let mut order: Vec<_> = (0..ids.len()).collect();
        order.sort_unstable_by_key(|&i| offsets[i]);
        Self { ids, order }
    }

    pub(super) fn from_index(hash: HashKind, index: &Index) -> Result<Self, Error> {
        let count = index.object_count();
        let ids = index
            .raw_oids()
            .chunks_exact(hash.byte_len())
            .map(|id| Oid::from_bytes(hash, id))
            .collect::<Result<Vec<_>, _>>()?;
        let mut order = Vec::with_capacity(count);
        for pos in 0..count {
            order.push(index.row_at_order(pos));
        }
        Ok(Self { ids, order })
    }

    pub(super) fn midx(ids: Vec<Oid>, order: Vec<usize>) -> Self {
        Self { ids, order }
    }

    fn inverse(&self) -> Vec<usize> {
        Self::invert(&self.order)
    }

    fn invert(order: &[usize]) -> Vec<usize> {
        let mut result = vec![0; order.len()];
        for (pos, &row) in order.iter().enumerate() {
            result[row] = pos;
        }
        result
    }
}

/// Decode one index-extension EWAH bitmap (FSMN, UNTR) addressing at most
/// `max` bits; malformed or oversized bitmaps fail.
pub(crate) fn index_bits(input: &mut &[u8], max: usize) -> Result<Bits, Error> {
    let encoded = Ewah::parse(input, max)?;
    let mut bits = Bits::new(max);
    encoded.xor_into(max, &mut bits)?;
    Ok(bits)
}

fn take<'a>(bytes: &mut &'a [u8], count: usize) -> Result<&'a [u8], Error> {
    let (part, rest) = bytes
        .split_at_checked(count)
        .ok_or(Error::Malformed("truncated bitmap"))?;
    *bytes = rest;
    Ok(part)
}

fn take_u32(bytes: &mut &[u8]) -> Result<u32, Error> {
    word(take(bytes, 4)?, 0)
}

fn slot(kind: ObjectKind) -> usize {
    match kind {
        ObjectKind::Commit => 0,
        ObjectKind::Tree => 1,
        ObjectKind::Blob => 2,
        ObjectKind::Tag => 3,
    }
}

/// An object and the positions of its children.
type Row = (ObjectKind, Box<[u32]>);

/// Object IDs are uniform, so eight bytes separate them as well as the whole
/// ID would. The map still mixes them with its own random keys.
#[derive(Clone, PartialEq, Eq)]
struct Key(Oid);

impl std::hash::Hash for Key {
    fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
        let (head, _) = self
            .0
            .as_bytes()
            .split_first_chunk()
            .unwrap_or((&[0; 8], &[]));
        state.write_u64(u64::from_ne_bytes(*head));
    }
}

// Assign each indexed ID a slot before verification. Workers can then
// decode and translate links concurrently. Duplicate physical copies still
// undergo full verification, but publish at most one graph row per ID.
pub(crate) struct Inventory {
    ids: HashMap<Key, u32>,
    rows: Vec<std::sync::OnceLock<Row>>,
    links: std::sync::atomic::AtomicUsize,
    limit: usize,
}

impl Default for Inventory {
    fn default() -> Self {
        Self {
            ids: HashMap::new(),
            rows: Vec::new(),
            links: std::sync::atomic::AtomicUsize::new(0),
            limit: link_budget(),
        }
    }
}

impl Inventory {
    pub(super) fn new(packs: &super::odb::PackInventory) -> Result<Self, Error> {
        let total: usize = packs
            .values()
            .map(BTreeMap::len)
            .sum::<usize>()
            .min(MAX_OBJECTS);
        let mut cache = Self {
            ids: HashMap::with_capacity(total),
            rows: Vec::with_capacity(total),
            links: std::sync::atomic::AtomicUsize::new(0),
            limit: link_budget(),
        };
        for &id in packs.values().flat_map(|pack| pack.keys()) {
            if let std::collections::hash_map::Entry::Vacant(slot) = cache.ids.entry(Key(id)) {
                if cache.rows.len() == MAX_OBJECTS {
                    return Err(Error::Limit("bitmap object count"));
                }
                slot.insert(cache.rows.len() as u32);
                cache.rows.push(std::sync::OnceLock::new());
            }
        }
        Ok(cache)
    }

    pub(super) fn record(&self, id: Oid, object: &super::odb::Object) -> Option<()> {
        let row = &self.rows[*self.ids.get(&Key(id))? as usize];
        if row.get().is_some() {
            return Some(());
        }
        let children = crate::transport::object_links(id.kind(), object).ok()?;
        let mut links = Vec::with_capacity(children.len());
        for (child, _) in children {
            // A loose target will be resolved by the ordinary checked read.
            links.push(*self.ids.get(&Key(child))?);
        }
        // Reserve before publishing. Losing the race, or the budget, returns
        // the reservation so a duplicate copy never displaces another row.
        use std::sync::atomic::Ordering::Relaxed;
        let count = links.len();
        if self.links.fetch_add(count, Relaxed).saturating_add(count) > self.limit
            || row.set((object.kind, links.into_boxed_slice())).is_err()
        {
            self.links.fetch_sub(count, Relaxed);
        }
        Some(())
    }

    fn room(&self) -> usize {
        self.limit
            .saturating_sub(self.links.load(std::sync::atomic::Ordering::Relaxed))
    }

    /// Move every row to its place in `ids` and point its links there too, so
    /// no later step has to look up an ID. A target outside `ids` becomes
    /// `u32::MAX`. The ID table is freed before the graph is walked.
    fn into_graph(self, ids: &[Oid]) -> Vec<Option<Row>> {
        let Self {
            ids: slots,
            mut rows,
            ..
        } = self;
        let mut moved = vec![u32::MAX; rows.len()];
        let mut graph: Vec<_> = ids
            .iter()
            .enumerate()
            .map(|(row, &id)| {
                #[cfg(test)]
                BITMAP_ID_LOOKUPS.set(BITMAP_ID_LOOKUPS.get() + 1);
                let slot = *slots.get(&Key(id))? as usize;
                moved[slot] = row as u32;
                rows[slot].take()
            })
            .collect();
        drop((slots, rows));
        for (_, links) in graph.iter_mut().flatten() {
            for link in links {
                *link = moved[*link as usize];
            }
        }
        graph
    }
}

pub(crate) enum Known<'a> {
    Reachable(&'a ObjectLinks),
    /// Consumed, because `encode` renumbers the links in place.
    Packed(Inventory),
}

pub(crate) fn encode(
    db: &ObjectDatabase,
    checksum: Oid,
    layout: &Layout,
    roots: &[Oid],
    midx: bool,
    known: Option<Known<'_>>,
) -> Result<Option<Vec<u8>>, crate::Error> {
    let count = layout.ids.len();
    if count > MAX_OBJECTS {
        return Err(Error::Limit("bitmap object count").into());
    }
    let mut types = std::array::from_fn::<_, 4, _>(|_| Bits::new(count));
    let inverse = layout.inverse();
    let mut read = ReadSession::new(db);
    let mut incoming = vec![0u64; count];
    // Rows the inventory could not supply share what is left of its budget.
    let mut room = link_budget();
    let mut reachable = None;
    let mut graph = match known {
        Some(Known::Packed(cache)) => {
            room = cache.room();
            cache.into_graph(&layout.ids)
        }
        known => {
            if let Some(Known::Reachable(links)) = known {
                reachable = Some(links);
            }
            std::iter::repeat_with(|| None).take(count).collect()
        }
    };
    // Count predecessors, then replay one row at a time in topological
    // order. Even MAX_OBJECTS objects of OBJECT_LIMIT bytes fit in u64.
    let mut visit = |read: &mut ReadSession<&ObjectDatabase>,
                     row: usize,
                     emit: &mut dyn FnMut(usize)|
     -> Result<Option<ObjectKind>, crate::Error> {
        if let Some((kind, links)) = &graph[row] {
            for &target in links {
                if target == u32::MAX {
                    return Ok(None);
                }
                emit(target as usize);
            }
            return Ok(Some(*kind));
        }
        let id = layout.ids[row];
        let loaded;
        let (kind, children) = match reachable.and_then(|links| links.get(&id)) {
            Some((kind, Some(children))) => (*kind, children.as_slice()),
            _ => {
                #[cfg(test)]
                BITMAP_ROW_LOADS.with(|work| work.set(work.get() + 1));
                let object = match read.read(id) {
                    Ok(object) => object,
                    Err(Error::MissingObject(_)) => return Ok(None),
                    Err(error) => return Err(error.into()),
                };
                loaded = crate::transport::object_links(checksum.kind(), &object)
                    .map_err(|err| crate::Error::Other(Box::new(err)))?;
                (object.kind, loaded.as_slice())
            }
        };
        #[cfg(test)]
        BITMAP_ID_LOOKUPS.set(BITMAP_ID_LOOKUPS.get() + children.len());
        let mut links = Vec::with_capacity(children.len());
        for (child, _) in children {
            let Ok(target) = layout.ids.binary_search(child) else {
                return Ok(None);
            };
            emit(target);
            links.push(target as u32);
        }
        if links.len() <= room {
            room -= links.len();
            graph[row] = Some((kind, links.into_boxed_slice()));
        }
        Ok(Some(kind))
    };
    // Load missing rows in pack order, next to their delta bases.
    for (pos, &row) in layout.order.iter().enumerate() {
        let Some(kind) = visit(&mut read, row, &mut |target| incoming[target] += 1)? else {
            return Ok(None);
        };
        types[slot(kind)].set(pos);
    }
    let mut selected = BTreeSet::new();
    for root in roots {
        let (commit, _) = match read.peel(*root, None) {
            Ok(peeled) => peeled,
            Err(Error::MissingObject(_)) => return Ok(None),
            Err(error) => return Err(error.into()),
        };
        if let Ok(row) = layout.ids.binary_search(&commit)
            && types[0].has(inverse[row])
        {
            selected.insert(row);
            if selected.len() == MAX_SELECTED {
                break;
            }
        }
    }
    if selected.is_empty() {
        return Ok(None);
    }
    let mut out = b"BITM".to_vec();
    out.extend_from_slice(&1u16.to_be_bytes());
    let flags = FULL_DAG | if midx { HASH_CACHE } else { 0 };
    out.extend_from_slice(&flags.to_be_bytes());
    out.extend_from_slice(&(selected.len() as u32).to_be_bytes());
    out.extend_from_slice(checksum.as_bytes());
    for bits in &types {
        bits.encode(&mut out);
    }
    // Propagate all selected tips through the DAG in a single pass.
    let mut masks = vec![0u32; count];
    for (bit, &row) in selected.iter().enumerate() {
        masks[row] = 1 << bit;
    }
    let mut pending: Vec<_> = (0..count).filter(|&i| incoming[i] == 0).collect();
    let mut visited = 0;
    while let Some(row) = pending.pop() {
        visited += 1;
        if types[slot(ObjectKind::Blob)].has(inverse[row]) {
            continue;
        }
        let mask = masks[row];
        let mut inconsistent = false;
        let kind = visit(&mut read, row, &mut |target| {
            masks[target] |= mask;
            if incoming[target] == 0 {
                inconsistent = true;
                return;
            }
            incoming[target] -= 1;
            if incoming[target] == 0 {
                pending.push(target);
            }
        })?;
        if inconsistent || kind.is_none() {
            return Err(Error::Malformed("changed bitmap graph").into());
        }
    }
    if visited != count {
        return Err(Error::Malformed("cyclic bitmap graph").into());
    }
    let mut reached_all: Vec<Bits> = (0..selected.len()).map(|_| Bits::new(count)).collect();
    for (pos, &row) in layout.order.iter().enumerate() {
        let mut m = masks[row];
        while m != 0 {
            let bit = m.trailing_zeros() as usize;
            m &= m - 1;
            reached_all[bit].set(pos);
        }
    }
    let mut previous: Option<Bits> = None;
    for (row, reached) in selected.into_iter().zip(reached_all) {
        let mut full = Vec::new();
        reached.encode(&mut full);
        let mut delta = Vec::new();
        if let Some(base) = &previous {
            let mut difference = reached.clone();
            difference.xor(base);
            difference.encode(&mut delta);
        }
        out.extend_from_slice(&(row as u32).to_be_bytes());
        if !delta.is_empty() && delta.len() < full.len() {
            out.extend_from_slice(&[1, 0]);
            out.extend_from_slice(&delta);
        } else {
            out.extend_from_slice(&[0, 0]);
            out.extend_from_slice(&full);
        }
        previous = Some(reached);
    }
    Ok(Some(finish(
        out,
        checksum.kind(),
        if midx { count } else { 0 },
    )?))
}

/// The reader's file budget includes the optional name hashes and trailer.
pub(super) fn finish(mut out: Vec<u8>, hash: HashKind, names: usize) -> Result<Vec<u8>, Error> {
    if names > MAX_OBJECTS {
        return Err(Error::Limit("bitmap file size"));
    }
    let body = out.len() + names * 4;
    if body + hash.byte_len() > MAX_BITMAP {
        return Err(Error::Limit("bitmap file size"));
    }
    // Zero is a valid name hash for an unknown name.
    out.resize(body, 0);
    let trailer = loose::checksum(hash, out.as_slice())?;
    out.extend_from_slice(trailer.as_bytes());
    Ok(out)
}

/// A missing child list requires a checked read. An empty one is a known leaf.
pub(crate) type ObjectLinks = BTreeMap<Oid, (ObjectKind, Option<Vec<(Oid, ObjectKind)>>)>;

// Pseudo merges are optional accelerators. Validate the two EWAHs per group
// and their lookup tables, then let ordinary commit bitmaps (or the graph
// walk for uncovered tips) answer the query. File pointers are absolute,
// except the footer's commit-table offset, which is section-relative.
fn check_pseudo_merges(
    section: &[u8],
    base: usize,
    objects: usize,
    commits: &Bits,
) -> Result<(), Error> {
    let bad = || Error::Malformed("bitmap pseudo-merge extension");
    let (data, footer) = section
        .split_at_checked(section.len().checked_sub(24).ok_or_else(bad)?)
        .ok_or_else(bad)?;
    let groups = word(footer, 0)? as usize;
    let rows = word(footer, 4)? as usize;
    let table = usize::try_from(wide(footer, 8)?).map_err(|_| bad())?;
    if wide(footer, 16)? != section.len() as u64 || groups > data.len() / 48 || rows > objects {
        return Err(bad());
    }
    let (data, offsets) = data.split_at(data.len() - groups * 8);
    let (mut pairs, index) = data.split_at_checked(table).ok_or_else(bad)?;
    let mut starts = Vec::with_capacity(groups);
    for offset in offsets.as_chunks::<8>().0 {
        let start = (base + table - pairs.len()) as u64;
        if wide(offset, 0)? != start {
            return Err(bad());
        }
        starts.push(start);
        Ewah::parse(&mut pairs, objects)?;
        Ewah::parse(&mut pairs, objects)?;
    }
    if !pairs.is_empty() {
        return Err(bad());
    }
    let (records, mut extended) = index.split_at_checked(rows * 12).ok_or_else(bad)?;
    let mut last = None;
    for record in records.as_chunks::<12>().0 {
        let pos = word(record, 0)? as usize;
        if pos >= objects || !commits.has(pos) || last.is_some_and(|p| pos <= p) {
            return Err(bad());
        }
        last = Some(pos);
        let pointer = wide(record, 4)?;
        const INDIRECT: u64 = 1 << 63;
        if pointer & INDIRECT == 0 {
            if starts.binary_search(&pointer).is_err() {
                return Err(bad());
            }
        } else {
            if pointer & !INDIRECT != (base + data.len() - extended.len()) as u64 {
                return Err(bad());
            }
            let count = take_u32(&mut extended)? as usize;
            if count < 2 || count > extended.len() / 8 {
                return Err(bad());
            }
            for item in take(&mut extended, count * 8)?.as_chunks::<8>().0 {
                if starts.binary_search(&wide(item, 0)?).is_err() {
                    return Err(bad());
                }
            }
        }
    }
    if !extended.is_empty() {
        return Err(bad());
    }
    Ok(())
}

struct Entry<'a> {
    offset: usize,
    xor: Option<usize>,
    bits: Ewah<'a>,
}

struct Bitmap<'a> {
    entries: Vec<Entry<'a>>,
    /// Sorted by `(row, entry_index)` for fast lookup and lookup-table validation.
    rows: Vec<(usize, usize)>,
    types: [Bits; 4],
    inverse: Vec<usize>,
    has_lookup_table: bool,
    has_nonzero_name_hash: bool,
}

impl<'a> Bitmap<'a> {
    fn entry_for_row(&self, row: usize) -> Option<usize> {
        self.rows
            .binary_search_by_key(&row, |&(r, _)| r)
            .ok()
            .map(|idx| self.rows[idx].1)
    }

    fn parse(checksum: Oid, raw: &'a [u8], order: &[usize]) -> Result<Self, Error> {
        let body = verify_index(checksum.kind(), raw).map_err(|error| match error {
            Error::Checksum(_) => Error::Checksum("bitmap"),
            error => error,
        })?;
        let mut input = body;
        if take(&mut input, 6)? != b"BITM\0\x01" {
            return Err(Error::Malformed("bitmap header"));
        }
        let flags = u16::from_be_bytes(
            take(&mut input, 2)?
                .try_into()
                .map_err(|_| Error::Malformed("bitmap options"))?,
        );
        if flags & FULL_DAG == 0
            || flags & !(FULL_DAG | HASH_CACHE | LOOKUP_TABLE | PSEUDO_MERGES) != 0
        {
            return Err(Error::Unsupported("bitmap options"));
        }
        let length = take_u32(&mut input)? as usize;
        let objects = order.len();
        if length > objects || objects > MAX_OBJECTS || length > input.len() / 26 {
            return Err(Error::Malformed("bitmap entry count"));
        }
        if take(&mut input, checksum.kind().byte_len())? != checksum.as_bytes() {
            return Err(Error::Checksum("bitmap source"));
        }
        let mut has_nonzero_name_hash = false;
        if flags & HASH_CACHE != 0 {
            let split = input
                .len()
                .checked_sub(objects * 4)
                .ok_or(Error::Malformed("bitmap name-hash cache"))?;
            let (head, cache) = input.split_at(split);
            has_nonzero_name_hash = cache.iter().any(|&b| b != 0);
            input = head;
        }
        let mut lookup = &[][..];
        if flags & LOOKUP_TABLE != 0 {
            let start = input
                .len()
                .checked_sub(length * 16)
                .ok_or(Error::Malformed("bitmap lookup table"))?;
            (input, lookup) = input.split_at(start);
        }
        let entries_end = body.len()
            - lookup.len()
            - if flags & HASH_CACHE != 0 {
                objects * 4
            } else {
                0
            };
        let mut types = std::array::from_fn(|_| Bits::new(objects));
        let mut union = Bits::new(objects);
        for mask in &mut types {
            Ewah::parse(&mut input, objects)?.xor_into(objects, mask)?;
            if union.overlaps(mask) {
                return Err(Error::Malformed("overlapping bitmap object types"));
            }
            union.or(mask);
        }
        if union.count() != objects {
            return Err(Error::Malformed("incomplete bitmap object types"));
        }
        let mut entries = Vec::with_capacity(length);
        let mut rows = Vec::with_capacity(length);
        let inverse = Layout::invert(order);
        for i in 0..length {
            let offset = entries_end - input.len();
            let row = take_u32(&mut input)? as usize;
            let fields = take(&mut input, 2)?;
            let distance = usize::from(fields[0]);
            if !inverse
                .get(row)
                .is_some_and(|&position| types[0].has(position))
                || distance > i
                || distance > 160
                || fields[1] & !1 != 0
            {
                return Err(Error::Malformed("bitmap commit entry"));
            }
            rows.push((row, i));
            entries.push(Entry {
                offset,
                xor: (distance != 0).then(|| i - distance),
                bits: Ewah::parse(&mut input, objects)?,
            });
        }
        rows.sort_unstable_by_key(|&(row, _)| row);
        if rows.windows(2).any(|pair| pair[0].0 == pair[1].0) {
            return Err(Error::Malformed("bitmap commit entry"));
        }
        if flags & PSEUDO_MERGES != 0 {
            check_pseudo_merges(input, entries_end - input.len(), objects, &types[0])?;
        } else if !input.is_empty() {
            return Err(Error::Malformed("trailing bitmap data"));
        }
        if flags & LOOKUP_TABLE != 0 {
            let mut entry_to_pos = vec![0u32; length];
            for (pos, &(_, entry)) in rows.iter().enumerate() {
                entry_to_pos[entry] = pos as u32;
            }
            for (&(row, entry), record) in rows.iter().zip(lookup.as_chunks::<16>().0) {
                let xor = entries[entry]
                    .xor
                    .map_or(u32::MAX, |base| entry_to_pos[base]);
                if word(record, 0)? as usize != row
                    || wide(record, 4)? != entries[entry].offset as u64
                    || word(record, 12)? != xor
                {
                    return Err(Error::Malformed("bitmap commit lookup record"));
                }
            }
        }
        Ok(Self {
            entries,
            rows,
            types,
            inverse,
            has_lookup_table: flags & LOOKUP_TABLE != 0,
            has_nonzero_name_hash,
        })
    }

    fn add_roots(
        &self,
        db: &ObjectDatabase,
        roots: &[Oid],
        layout: &Layout,
        set: &mut Bits,
        omit_blobs: bool,
    ) -> Result<bool, Error> {
        self.add_roots_with(
            db,
            roots,
            layout.ids.len(),
            |oid| Ok(layout.ids.binary_search(&oid).ok()),
            set,
            omit_blobs,
        )
    }

    fn add_roots_with(
        &self,
        db: &ObjectDatabase,
        roots: &[Oid],
        objects: usize,
        mut find_row: impl FnMut(Oid) -> Result<Option<usize>, Error>,
        set: &mut Bits,
        omit_blobs: bool,
    ) -> Result<bool, Error> {
        if roots.is_empty() {
            return Ok(true);
        }
        let inverse = &self.inverse;
        let mut work = 0;
        // Process roots in caller order (branches like refs/heads/main first)
        // so ancestor tags already covered by a branch bitmap short-circuit.
        let mut pending_roots: Vec<Oid> = roots.iter().rev().copied().collect();
        let mut deferred = Vec::new();
        let mut read = ReadSession::new(db);
        let mut reach = Bits::new(objects);
        let mut first_tag = true;
        while let Some(root) = pending_roots.pop() {
            let Some(row) = find_row(root)? else {
                return Ok(false);
            };
            let position = inverse[row];
            if set.has(position) {
                continue;
            }
            if self.types[2].has(position) {
                set.set(position);
                continue;
            }
            if self.types[3].has(position) {
                if first_tag && roots.len() >= 64 {
                    // Annotated tags require authenticated bodies, so
                    // expect a name, offset and CRC probe for each.
                    read.prepare_tag_reads(roots.len().min(self.types[3].count()))?;
                    first_tag = false;
                }
                let object = read.read(root)?;
                if object.kind != ObjectKind::Tag {
                    return Err(Error::Malformed("bitmap tag type"));
                }
                let target = object
                    .data
                    .split(|&b| b == b'\n')
                    .next()
                    .and_then(|line| line.strip_prefix(b"object "))
                    .ok_or(Error::Malformed("bitmap tag target"))?;
                pending_roots.push(super::oid_from_hex(root.kind(), target)?);
                set.set(position);
                continue;
            }
            let Some(entry) = self.entry_for_row(row) else {
                deferred.push(position);
                continue;
            };
            let mut pending = Some(entry);
            reach.clear();
            while let Some(i) = pending {
                work += objects.div_ceil(64);
                #[cfg(test)]
                BITMAP_WORDS.set(BITMAP_WORDS.get() + objects.div_ceil(64));
                if work > 32 * 1024 * 1024 {
                    return Ok(false);
                }
                let entry = &self.entries[i];
                entry.bits.xor_into(objects, &mut reach)?;
                pending = entry.xor;
            }
            if !reach.has(position) {
                return Err(Error::Malformed("bitmap does not include its commit"));
            }
            // Only filter blobs reached through commits. Explicit blobs
            // and tags pointing at blobs are positive roots even with --all.
            if omit_blobs {
                reach.and_not(&self.types[2]);
            }
            set.or(&reach);
        }
        Ok(deferred.into_iter().all(|position| set.has(position)))
    }

    fn answer_count(
        &self,
        db: &ObjectDatabase,
        objects: usize,
        mut find_row: impl FnMut(Oid) -> Result<Option<usize>, Error>,
        positive: &[Oid],
        negative: &[Oid],
        commits_only: bool,
    ) -> Result<Option<Answer>, Error> {
        let mut included = Bits::new(objects);
        let mut excluded = Bits::new(objects);
        if !(self.add_roots_with(db, positive, objects, &mut find_row, &mut included, false)?
            && self.add_roots_with(db, negative, objects, &mut find_row, &mut excluded, false)?)
        {
            return Ok(None);
        }
        included.and_not(&excluded);
        if commits_only {
            included.and(&self.types[0]);
        }
        Ok(Some(Answer::Count(included.count())))
    }

    fn answer(
        &self,
        db: &ObjectDatabase,
        layout: &Layout,
        positive: &[Oid],
        negative: &[Oid],
        query: Query,
    ) -> Result<Option<Answer>, Error> {
        let mut included = Bits::new(layout.ids.len());
        let mut excluded = Bits::new(layout.ids.len());
        let omit_blobs = matches!(
            query,
            Query::Pack {
                omit_blobs: true,
                ..
            }
        );
        if !(self.add_roots(db, positive, layout, &mut included, omit_blobs)?
            && self.add_roots(db, negative, layout, &mut excluded, false)?)
        {
            return Ok(None);
        }
        if matches!(query, Query::Pack { .. }) && !negative.is_empty() {
            return Ok(Some(Answer::Objects(self.pack_objects(
                db, layout, positive, negative, included, &excluded,
            )?)));
        }
        included.and_not(&excluded);
        Ok(Some(self.project(layout, included, query)))
    }

    fn project(&self, layout: &Layout, mut included: Bits, query: Query) -> Answer {
        match query {
            Query::Count { commits_only } => {
                if commits_only {
                    included.and(&self.types[0]);
                }
                Answer::Count(included.count())
            }
            Query::Pack { .. } if included.count() * 8 >= layout.ids.len() => {
                // The multi-pack planner needs a sorted set, and a single
                // pack can merge this selection with its sorted index.
                let mut objects = Vec::with_capacity(included.count());
                for (&id, &pos) in layout.ids.iter().zip(&self.inverse) {
                    if included.has(pos) {
                        let kind = if self.types[0].has(pos) {
                            ObjectKind::Commit
                        } else if self.types[1].has(pos) {
                            ObjectKind::Tree
                        } else if self.types[2].has(pos) {
                            ObjectKind::Blob
                        } else {
                            ObjectKind::Tag
                        };
                        objects.push((kind, id));
                    }
                }
                Answer::Objects(objects)
            }
            Query::List | Query::Pack { .. } | Query::Transfer => {
                let mut objects = Vec::with_capacity(included.count());
                // Commits first, then trees, blobs and tags, each in
                // bitmap order, as C Git prints a bitmap traversal.
                for (slot, kind) in [
                    (0, ObjectKind::Commit),
                    (1, ObjectKind::Tree),
                    (2, ObjectKind::Blob),
                    (3, ObjectKind::Tag),
                ] {
                    let mut selected = included.clone();
                    selected.and(&self.types[slot]);
                    for position in selected.positions() {
                        objects.push((kind, layout.ids[layout.order[position]]));
                    }
                }
                Answer::Objects(objects)
            }
        }
    }

    /// Revision-mode pack-objects excludes the trees of boundary parents,
    /// plus explicit non-commit exclusions. Subtracting every object on the
    /// negative side would lose older blobs reintroduced on the positive side.
    fn pack_objects(
        &self,
        db: &ObjectDatabase,
        layout: &Layout,
        positive: &[Oid],
        negative: &[Oid],
        mut selected: Bits,
        excluded: &Bits,
    ) -> Result<Vec<(ObjectKind, Oid)>, Error> {
        let inverse = &self.inverse;
        let mut reader = ReadSession::new(db);
        let mut output = Vec::new();
        let mut pending = positive.to_vec();
        let mut reject = negative.to_vec();
        let mut boundary = BTreeSet::new();
        selected.and_not(excluded);
        selected.and(&self.types[0]);
        for position in selected.positions() {
            let commit = layout.ids[layout.order[position]];
            let object = reader.read(commit)?;
            if object.kind != ObjectKind::Commit {
                return Err(Error::Malformed("bitmap commit type"));
            }
            for (id, kind) in pack_links(commit, &object)? {
                if kind == ObjectKind::Tree {
                    pending.push(id);
                } else if let Ok(row) = layout.ids.binary_search(&id)
                    && excluded.has(inverse[row])
                    && boundary.insert(id)
                {
                    let parent = reader.read(id)?;
                    let links = pack_links(id, &parent)?;
                    reject.extend(
                        links
                            .into_iter()
                            .filter_map(|(id, kind)| (kind == ObjectKind::Tree).then_some(id)),
                    );
                }
            }
            output.push((ObjectKind::Commit, commit));
        }
        let mut seen = Bits::new(layout.ids.len());
        for (mut roots, emit) in [(reject, false), (pending, true)] {
            let mut scheduled = Bits::new(layout.ids.len());
            while let Some(id) = roots.pop() {
                let row = layout
                    .ids
                    .binary_search(&id)
                    .map_err(|_| Error::Malformed("object absent from full bitmap"))?;
                let position = inverse[row];
                if seen.has(position) || self.types[0].has(position) {
                    continue;
                }
                seen.set(position);
                let kind = if self.types[2].has(position) {
                    ObjectKind::Blob
                } else {
                    let object = reader.read(id)?;
                    let links = pack_links(id, &object)?;
                    for (child, _) in links {
                        let row = layout
                            .ids
                            .binary_search(&child)
                            .map_err(|_| Error::Malformed("object absent from full bitmap"))?;
                        if !scheduled.has(row) {
                            scheduled.set(row);
                            roots.push(child);
                        }
                    }
                    object.kind
                };
                if emit {
                    output.push((kind, id));
                }
            }
        }
        Ok(output)
    }
}

fn pack_links(oid: Oid, object: &super::odb::Object) -> Result<Vec<(Oid, ObjectKind)>, Error> {
    crate::transport::object_links(oid.kind(), object)
        .map_err(|_| Error::Malformed("bitmap object links"))
}

/// What a bitmap query computes over the included minus excluded closure.
#[derive(Clone, Copy, Debug)]
pub(crate) enum Query {
    Count {
        commits_only: bool,
    },
    List,
    Pack {
        omit_blobs: bool,
        reuse_offsets: Option<bool>,
    },
    Transfer,
}

#[derive(Debug)]
pub(crate) enum Answer {
    Count(usize),
    Chunks(usize, Vec<Vec<u8>>),
    Objects(Vec<(ObjectKind, Oid)>),
}

/// Complete reachability in the primary object directory. Uncovered roots
/// decline the shortcut. A malformed candidate is an error.
pub(crate) fn objects(
    objects: &Anchor,
    db: &ObjectDatabase,
    kind: HashKind,
    positive: &[Oid],
    negative: &[Oid],
    query: Query,
) -> Result<Option<Vec<(ObjectKind, Oid)>>, Error> {
    Ok(match BitmapFiles::open(objects)? {
        Some(files) => match files.query(db, kind, positive, negative, query)? {
            Some(Answer::Objects(objects)) => Some(objects),
            _ => None,
        },
        None => None,
    })
}

pub(crate) fn read(dir: &Anchor, name: &[u8]) -> Result<Option<Vec<u8>>, Error> {
    super::pack::read_metadata(dir, name, MAX_BITMAP, |header, len| {
        let entries = word(header, 8)? as usize;
        if &header[..6] != b"BITM\0\x01"
            || entries > MAX_OBJECTS
            || entries > (len as usize - 12) / 26
        {
            return Err(Error::Malformed("bitmap header"));
        }
        Ok(())
    })
}

/// Validate that an existing standalone MIDX bitmap parses cleanly, matches
/// `midx`'s checksum and reverse order, and covers every commit reachable from
/// `roots` (all of which must already reside in `midx`).
pub(crate) fn midx_bitmap_is_fresh(
    pack: &Anchor,
    db: &ObjectDatabase,
    hash: HashKind,
    midx: &Midx,
    checksum: Oid,
    roots: &[Oid],
) -> Result<Option<bool>, Error> {
    if roots.is_empty() {
        return Ok(None);
    }
    let name = format!(
        "multi-pack-index-{}.bitmap",
        crate::ObjectId::from(checksum)
    );
    let Some(bytes) = read(pack, name.as_bytes())? else {
        return Ok(None);
    };
    let Some(order) = midx.bitmap_order(hash, pack, checksum)? else {
        return Ok(None);
    };
    let bitmap = Bitmap::parse(checksum, &bytes, &order)?;
    if bitmap.entries.is_empty() {
        return Ok(None);
    }
    let objects = order.len();
    let inverse = &bitmap.inverse;
    let mut reader = None;
    let mut covered: Option<Bits> = None;
    let mut checked_commits = 0usize;
    for &root in roots {
        let Some(row) = midx.find_row(root)? else {
            return Ok(None);
        };
        let pos = inverse[row];
        let commit_row = if bitmap.types[0].has(pos) {
            row
        } else if bitmap.types[3].has(pos) {
            let read = reader.get_or_insert_with(|| ReadSession::new(db));
            let (target, _) = read.peel(root, None)?;
            let Some(target_row) = midx.find_row(target)? else {
                return Ok(None);
            };
            if !bitmap.types[0].has(inverse[target_row]) {
                continue;
            }
            target_row
        } else {
            continue;
        };
        checked_commits += 1;
        if bitmap.entry_for_row(commit_row).is_some() {
            continue;
        }
        let all = match &mut covered {
            Some(bits) => bits,
            None => {
                let mut union = Bits::new(objects);
                let mut reach = Bits::new(objects);
                let mut work = 0usize;
                for i in 0..bitmap.entries.len() {
                    reach.clear();
                    let mut pending = Some(i);
                    while let Some(idx) = pending {
                        work += objects.div_ceil(64);
                        if work > 32 * 1024 * 1024 {
                            return Ok(None);
                        }
                        let entry = &bitmap.entries[idx];
                        entry.bits.xor_into(objects, &mut reach)?;
                        pending = entry.xor;
                    }
                    union.or(&reach);
                }
                covered.insert(union)
            }
        };
        if !all.has(inverse[commit_row]) {
            return Ok(None);
        }
    }
    Ok((checked_commits > 0).then_some(
        bitmap.has_lookup_table
            || bitmap.has_nonzero_name_hash
            || bitmap.entries.len() > roots.len(),
    ))
}

/// Parse and checksum every bitmap a reader could use: each pack bitmap with
/// its pack and index, and the MIDX bitmap named by the current MIDX.
pub(crate) fn verify_all(objects: &Anchor, kind: HashKind) -> Result<usize, Error> {
    let Some(files) = BitmapFiles::open(objects)? else {
        return Ok(0);
    };
    let BitmapFiles { pack, names } = files;
    let mut checked = 0;
    let midx_name = match super::midx::read(&pack, b"multi-pack-index", kind, PACK_INDEX_LIMIT)? {
        Some(midx) => {
            let trailer = verify_index(kind, &midx)?.len();
            let id = Oid::from_bytes(kind, &midx[trailer..])?;
            let name = format!("multi-pack-index-{}.bitmap", crate::ObjectId::from(id));
            if let Some(bytes) = read(&pack, name.as_bytes())? {
                let midx = Midx::parse(kind, midx, PACK_LIMIT)?;
                let layout = midx
                    .bitmap_layout(kind, &pack, id)?
                    .ok_or(Error::Malformed("MIDX bitmap without a reverse index"))?;
                Bitmap::parse(id, &bytes, &layout.order)?;
                checked += 1;
            }
            Some(name.into_bytes())
        }
        None => None,
    };
    for name in names {
        if Some(&name) == midx_name.as_ref() {
            continue;
        }
        let Some(hex) = name
            .strip_prefix(b"pack-")
            .and_then(|s| s.strip_suffix(b".bitmap"))
        else {
            continue;
        };
        let id = super::oid_from_hex(kind, hex)?;
        let stem = &name[..name.len() - 7];
        let Some(index) =
            super::pack::read_index(&pack, &[stem, b".idx"].concat(), kind, PACK_INDEX_LIMIT)?
        else {
            continue;
        };
        let bytes =
            read(&pack, &name)?.ok_or(Error::Malformed("bitmap changed during verification"))?;
        let index = Index::parse(kind, index)?;
        if index.pack_hash() != id {
            return Err(Error::Checksum("bitmap pack index"));
        }
        let layout = Layout::from_index(kind, &index)?;
        Bitmap::parse(id, &bytes, &layout.order)?;
        checked += 1;
    }
    Ok(checked)
}

pub(crate) struct BitmapFiles {
    pack: Anchor,
    names: Vec<Vec<u8>>,
}

impl BitmapFiles {
    pub(crate) fn open(objects: &Anchor) -> Result<Option<Self>, Error> {
        if objects.lstat(b"pack")?.is_none() {
            return Ok(None);
        }
        let pack = objects.sub(b"pack")?;
        let mut names = pack
            .read_dir_types(b"")?
            .into_iter()
            .filter_map(|(name, _)| name.ends_with(b".bitmap").then_some(name))
            .collect::<Vec<_>>();
        if names.is_empty() {
            return Ok(None);
        }
        names.sort_unstable();
        Ok(Some(Self { pack, names }))
    }

    /// Direct ordinal-space bitmap selection for an already-opened single
    /// `LocalPack` (no negative roots), returning the unverified selection mask
    /// so the caller can overlap `verify_selected_mask` with snapshot assembly.
    pub(crate) fn select_single_pack_unverified(
        &self,
        db: &ObjectDatabase,
        local: &super::pack::transfer::LocalPack,
        positive: &[Oid],
        omit_blobs: bool,
    ) -> Result<Option<Vec<u8>>, Error> {
        let pack_hash = local.pack_hash();
        let bitmap_name = format!("pack-{}.bitmap", crate::ObjectId::from(pack_hash));
        if self
            .names
            .binary_search_by(|n| n.as_slice().cmp(bitmap_name.as_bytes()))
            .is_err()
        {
            return Ok(None);
        }
        let Some(bytes) = read(&self.pack, bitmap_name.as_bytes())? else {
            return Ok(None);
        };
        let index = local.index();
        let count = index.object_count();
        let order: Vec<usize> = index.by_offset().iter().map(|&r| r as usize).collect();
        let bitmap = Bitmap::parse(pack_hash, &bytes, &order)?;
        let mut included = Bits::new(count);
        if !bitmap.add_roots_with(
            db,
            positive,
            count,
            |oid| index.row_of(oid),
            &mut included,
            omit_blobs,
        )? {
            return Ok(None);
        }
        let mut selected = vec![0u8; count];
        for pos in included.positions() {
            let expected = if bitmap.types[0].has(pos) {
                ObjectKind::Commit
            } else if bitmap.types[1].has(pos) {
                ObjectKind::Tree
            } else if bitmap.types[2].has(pos) {
                ObjectKind::Blob
            } else {
                ObjectKind::Tag
            };
            let actual = local.kind_at(pos)?;
            if actual != expected {
                return Err(Error::UnexpectedKind { expected, actual });
            }
            selected[pos] = 2; // INCLUDED
        }
        Ok(Some(selected))
    }

    pub(crate) fn query(
        self,
        db: &ObjectDatabase,
        kind: HashKind,
        positive: &[Oid],
        negative: &[Oid],
        query: Query,
    ) -> Result<Option<Answer>, Error> {
        let Self { pack, names } = self;
        if let Some(midx) = super::midx::read(&pack, b"multi-pack-index", kind, PACK_INDEX_LIMIT)? {
            // Use the trailer only to locate the candidate. Parsing verifies
            // the checksum before any rows are used, including on a miss.
            let trailer = midx
                .len()
                .checked_sub(kind.byte_len())
                .ok_or(Error::Malformed("object index trailer"))?;
            let id = Oid::from_bytes(kind, &midx[trailer..])?;
            let name = format!("multi-pack-index-{}.bitmap", crate::ObjectId::from(id));
            if let Some(bytes) = read(&pack, name.as_bytes())? {
                let midx = Midx::parse(kind, midx, PACK_LIMIT)?;
                {
                    let order = midx
                        .bitmap_order(kind, &pack, id)?
                        .ok_or(Error::Malformed("MIDX bitmap without a reverse index"))?;
                    let bitmap = Bitmap::parse(id, &bytes, &order)?;
                    let mut indexed = true;
                    let check_idx = matches!(query, Query::Pack { .. } | Query::Transfer);
                    for index in &midx.names {
                        let stem = index
                            .strip_prefix(b"pack-")
                            .and_then(|name| name.strip_suffix(b".idx"))
                            .ok_or(Error::Malformed("bitmap MIDX pack name"))?;
                        let oid = super::oid_from_hex(kind, stem)?;
                        let name = [b"pack-".as_slice(), stem, b".pack"].concat();
                        check_pack_trailer(&pack, &name, oid)?;
                        if check_idx {
                            indexed &= pack.lstat(index)?.is_some();
                        }
                    }
                    let disjoint =
                        if indexed && matches!(query, Query::Pack { .. } | Query::Transfer) {
                            // Check MIDX positions against the physical indexes before
                            // using them to select data for a new pack.
                            ReadSession::new(db).validate_bitmap_inventory(&midx, &order)?
                        } else {
                            None
                        };
                    // The first root examined by add_roots may be loose.
                    // On a miss, avoid expanding the MIDX into a second
                    // array of every OID. All structural checks ran above.
                    if indexed
                        && match positive.last() {
                            Some(&oid) => midx.find(oid)?.is_some(),
                            None => true,
                        }
                    {
                        // A full positive closure over validated, disjoint packs
                        // proves exact membership without a second catalog or
                        // a pair of per-object sets. Still verify every record.
                        let answer = match query {
                            Query::Pack {
                                omit_blobs: false,
                                reuse_offsets: Some(offsets),
                            } if negative.is_empty() && disjoint.is_some() => {
                                let mut included = Bits::new(order.len());
                                if !bitmap.add_roots_with(
                                    db,
                                    positive,
                                    order.len(),
                                    |oid| midx.find_row(oid),
                                    &mut included,
                                    false,
                                )? {
                                    None
                                } else if included.count() == order.len()
                                    && let Some(packs) = disjoint
                                    && let Some(chunks) = packs.complete_chunks(db, offsets)?
                                {
                                    return Ok(Some(Answer::Chunks(order.len(), chunks)));
                                } else {
                                    // Partial closure or ineligible pack layout. Keep the
                                    // selected bits, including authenticated tag roots.
                                    let layout = midx.layout_for_order(kind, order)?;
                                    Some(bitmap.project(&layout, included, query))
                                }
                            }
                            Query::Count { commits_only } => bitmap.answer_count(
                                db,
                                order.len(),
                                |oid| midx.find_row(oid),
                                positive,
                                negative,
                                commits_only,
                            )?,
                            _ => {
                                let layout = midx.layout_for_order(kind, order)?;
                                bitmap.answer(db, &layout, positive, negative, query)?
                            }
                        };
                        if let Some(answer) = answer {
                            return Ok(Some(answer));
                        }
                    }
                }
            } else {
                verify_index(kind, &midx)?;
            }
        }
        for name in names {
            let Some(hex) = name
                .strip_prefix(b"pack-")
                .and_then(|s| s.strip_suffix(b".bitmap"))
            else {
                continue;
            };
            let Ok(id) = super::oid_from_hex(kind, hex) else {
                continue;
            };
            let stem = &name[..name.len() - 7];
            let pack_name = [stem, b".pack"].concat();
            if !pack
                .lstat(&pack_name)?
                .is_some_and(|meta| matches!(meta.kind, Kind::File { .. }))
            {
                continue;
            }
            let Some(index) =
                super::pack::read_index(&pack, &[stem, b".idx"].concat(), kind, PACK_INDEX_LIMIT)?
            else {
                continue;
            };
            let Some(bytes) = read(&pack, &name)? else {
                continue;
            };
            let index = Index::parse(kind, index)?;
            check_pack_trailer(&pack, &pack_name, id)?;
            if index.pack_hash() != id {
                return Err(Error::Checksum("bitmap pack index"));
            }
            if let Query::Count { commits_only } = query {
                let count = index.object_count();
                let mut order = Vec::with_capacity(count);
                for pos in 0..count {
                    order.push(index.row_at_order(pos));
                }
                if let Some(answer) = Bitmap::parse(id, &bytes, &order)?.answer_count(
                    db,
                    count,
                    |oid| index.row_of(oid),
                    positive,
                    negative,
                    commits_only,
                )? {
                    return Ok(Some(answer));
                }
            } else {
                let layout = Layout::from_index(kind, &index)?;
                if let Some(answer) = Bitmap::parse(id, &bytes, &layout.order)?
                    .answer(db, &layout, positive, negative, query)?
                {
                    return Ok(Some(answer));
                }
            }
        }
        Ok(None)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::maintenance::test_git as git;

    #[test]
    fn bitmap_size_includes_name_hashes_and_checksum() {
        for hash in [HashKind::Sha1, HashKind::Sha256] {
            let names = (MAX_BITMAP - hash.byte_len()) / 4;
            assert!(matches!(
                finish(vec![0], hash, names),
                Err(Error::Limit("bitmap file size"))
            ));
        }
    }

    /// `commits` versions of trees on both sides of any width cutoff.
    fn wide_history(commits: usize) -> Result<tempfile::TempDir, Box<dyn std::error::Error>> {
        let temp = tempfile::tempdir()?;
        let mut stream = String::new();
        for i in 0..commits {
            stream.push_str(&format!(
                "commit refs/heads/main\ncommitter T <t@example.org> {} +0000\ndata 1\nx\n",
                1_700_000_000 + i
            ));
            for width in [1, 16, 17, 64, 200] {
                for file in (0..width).filter(|file| i == 0 || *file == i % width) {
                    let body = format!("{width} {file} {i}");
                    let len = body.len();
                    stream.push_str(&format!(
                        "M 100644 inline w{width}/f{file:03}\ndata {len}\n{body}\n"
                    ));
                }
            }
        }
        git(temp.path(), &["init", "-qb", "main"], "")?;
        git(temp.path(), &["fast-import", "--quiet"], &stream)?;
        git(temp.path(), &["repack", "-adq"], "")?;
        Ok(temp)
    }

    #[test]
    fn disjoint_reuse_fallback_walks_bitmap_and_tags_once() -> Result<(), Box<dyn std::error::Error>>
    {
        let temp = wide_history(350)?;
        let root = temp.path();
        for i in 0..8 {
            git(
                root,
                &[
                    "-c",
                    "user.name=T",
                    "-c",
                    "user.email=t@example.org",
                    "tag",
                    "-a",
                    &format!("t{i}"),
                    "-m",
                    "tag",
                ],
                "",
            )?;
        }
        git(root, &["repack", "-qd", "--window=0"], "")?;
        git(root, &["multi-pack-index", "write", "--bitmap"], "")?;
        let shared = Anchor::open(&root.join(".git"), crate::fsx::Root::CommonDir)?;
        let db = ObjectDatabase::open(&shared, HashKind::Sha1)?;
        let tips = git(root, &["for-each-ref", "--format=%(objectname)"], "")?;
        let roots = tips
            .lines()
            .map(|line| crate::ObjectId::from_hex(line.as_bytes()).map(|id| id.oid()))
            .collect::<Result<Vec<_>, _>>()?;
        let run = |reuse_offsets| -> Result<_, Box<dyn std::error::Error>> {
            BITMAP_WORDS.set(0);
            crate::store::reset_hotpath_counters();
            let selected = objects(
                &shared.sub(b"objects")?,
                &db,
                HashKind::Sha1,
                &roots,
                &[],
                Query::Pack {
                    omit_blobs: false,
                    reuse_offsets,
                },
            )?
            .ok_or("expected projected objects")?;
            Ok((
                selected,
                BITMAP_WORDS.get(),
                crate::store::hotpath_counters().pack_record_reads,
            ))
        };
        let expected = run(None)?;
        assert!(expected.0.len() > 4096 && expected.1 > 0);
        assert_eq!(expected.2, 8);
        assert_eq!(run(Some(true))?, expected);
        Ok(())
    }

    #[test]
    fn encoding_never_reloads_rows_the_inventory_already_decoded()
    -> Result<(), Box<dyn std::error::Error>> {
        for commits in [10, 20, 40] {
            let temp = wide_history(commits)?;
            let shared = Anchor::open(&temp.path().join(".git"), crate::fsx::Root::CommonDir)?;
            let db = ObjectDatabase::open(&shared, HashKind::Sha1)?;
            let mut inventory = Inventory::default();
            let packs = ReadSession::new(&db).pack_inventory_for_bitmap(&mut inventory)?;
            let layout = Layout::pack(
                packs
                    .values()
                    .flat_map(|rows| rows.iter().map(|(&id, &offset)| (id, offset))),
            );
            let head = git(temp.path(), &["rev-parse", "HEAD"], "")?;
            let head = crate::ObjectId::from_hex(head.trim().as_bytes())?.oid();
            let checksum = Oid::Sha1([7; 20]);
            let run = |known| -> Result<_, crate::Error> {
                BITMAP_ROW_LOADS.set(0);
                BITMAP_ID_LOOKUPS.set(0);
                let bytes = encode(&db, checksum, &layout, &[head], false, known)?;
                Ok((bytes, BITMAP_ROW_LOADS.get(), BITMAP_ID_LOOKUPS.get()))
            };
            // An exhausted budget keeps only the rows without links.
            let mut bounded = Inventory {
                limit: 0,
                ..Default::default()
            };
            bounded.ids = inventory.ids.clone();
            bounded.rows = (0..inventory.rows.len())
                .map(|_| Default::default())
                .collect();
            let mut read = ReadSession::new(&db);
            let mut reachable = ObjectLinks::new();
            for &id in &layout.ids {
                let object = read.read(id)?;
                let _ = bounded.record(id, &object);
                let links = crate::transport::object_links(HashKind::Sha1, &object)?;
                reachable.insert(id, (object.kind, Some(links)));
            }
            let widths = |cache: &Inventory| -> Vec<_> {
                let rows = cache.rows.iter().filter_map(|row| row.get());
                rows.map(|(_, links)| links.len())
                    .filter(|&n| n > 0)
                    .collect()
            };
            assert_eq!((widths(&bounded).len(), bounded.room()), (0, 0));
            let (objects, linked) = (layout.ids.len(), widths(&inventory).len());
            let links: usize = widths(&inventory).iter().sum();

            // The scan decoded every row, whatever its width, and encoding
            // finds each object once instead of following links by ID.
            let (expected, loads, lookups) = run(Some(Known::Packed(inventory)))?;
            assert!(expected.is_some());
            assert_eq!((loads, lookups), (0, objects), "{commits} commits");
            // Without an inventory every object is decoded, and every link
            // resolved, once rather than once per pass.
            assert_eq!(run(None)?, (expected.clone(), objects, links));
            let known = run(Some(Known::Reachable(&reachable)))?;
            assert_eq!(known, (expected.clone(), 0, links));
            let mut partial = reachable.clone();
            for (_, children) in partial.values_mut() {
                if children.as_ref().is_some_and(|row| !row.is_empty()) {
                    *children = None;
                }
            }
            assert_eq!(
                run(Some(Known::Reachable(&partial)))?,
                (expected.clone(), linked, links)
            );
            // Over budget, the bitmap is the same and each pass has to
            // reload the rows with links.
            let work = (expected, 2 * linked, objects + 2 * links);
            assert_eq!(run(Some(Known::Packed(bounded)))?, work);
        }
        Ok(())
    }
}
