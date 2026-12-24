//! Reachability bitmap v1 for pack indexes and standalone multi-pack indexes.

pub(crate) mod ewah;

use std::collections::{BTreeMap, BTreeSet, HashMap};

use crate::fsx::{Anchor, Kind};

use super::{
    Error, HashKind, ObjectKind, Oid, loose,
    midx::Midx,
    odb::{ObjectDatabase, PACK_INDEX_LIMIT, ReadSession},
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

// Assign each indexed ID a slot before verification. Workers can then
// decode and translate links concurrently. Duplicate physical copies still
// undergo full verification, but publish at most one graph row per ID.
pub(crate) struct Inventory {
    ids: HashMap<crate::ObjectId, u32>,
    rows: Vec<std::sync::OnceLock<(ObjectKind, Box<[u32]>)>>,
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
        let mut cache = Self::default();
        for &id in packs.values().flat_map(|pack| pack.keys()) {
            if let std::collections::hash_map::Entry::Vacant(slot) = cache.ids.entry(id.into()) {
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
        let row = &self.rows[*self.ids.get(&id.into())? as usize];
        if row.get().is_some() {
            return Some(());
        }
        let children = crate::transport::object_links(id.kind(), object).ok()?;
        let mut links = Vec::with_capacity(children.len());
        for (child, _) in children {
            // A loose target will be resolved by the ordinary checked read.
            links.push(*self.ids.get(&child.into())?);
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
}

#[derive(Clone, Copy)]
pub(crate) enum Known<'a> {
    Reachable(&'a ObjectLinks),
    Packed(&'a Inventory),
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
    let mut remap = Vec::new();
    if let Some(Known::Packed(cache)) = known {
        remap.resize(cache.rows.len(), u32::MAX);
        for (row, id) in layout.ids.iter().enumerate() {
            if let Some(&slot) = cache.ids.get(&(*id).into()) {
                remap[slot as usize] = row as u32;
            }
        }
    }
    // Rows the inventory could not supply share what is left of its budget.
    let mut room = match known {
        Some(Known::Packed(cache)) => cache.room(),
        _ => link_budget(),
    };
    let mut retained = HashMap::<u32, (ObjectKind, Box<[u32]>)>::new();
    // Count predecessors, then replay one row at a time in topological
    // order. Even MAX_OBJECTS objects of OBJECT_LIMIT bytes fit in u64.
    let mut visit = |read: &mut ReadSession<&ObjectDatabase>,
                     row: usize,
                     emit: &mut dyn FnMut(usize)|
     -> Result<Option<ObjectKind>, crate::Error> {
        let id = layout.ids[row];
        if let Some((kind, links)) = retained.get(&(row as u32)) {
            for &target in links {
                emit(target as usize);
            }
            return Ok(Some(*kind));
        }
        let (kind, children) = match known {
            Some(Known::Packed(cache))
                if let Some(&cached) = cache.ids.get(&id.into())
                    && let Some((kind, links)) = cache.rows[cached as usize].get() =>
            {
                for &child in links {
                    let target = remap[child as usize];
                    if target == u32::MAX {
                        return Ok(None);
                    }
                    emit(target as usize);
                }
                return Ok(Some(*kind));
            }
            Some(Known::Reachable(cache)) if let Some(entry) = cache.get(&id) => {
                (entry.0, entry.1.as_slice())
            }
            _ => {
                #[cfg(test)]
                BITMAP_ROW_LOADS.with(|work| work.set(work.get() + 1));
                let object = read.read(id)?;
                let children = crate::transport::object_links(checksum.kind(), &object)
                    .map_err(|err| crate::Error::Other(Box::new(err)))?;
                let mut links = Vec::with_capacity(children.len());
                for (child, _) in &children {
                    let Ok(target) = layout.ids.binary_search(child) else {
                        return Ok(None);
                    };
                    emit(target);
                    links.push(target as u32);
                }
                if !links.is_empty() && links.len() <= room {
                    room -= links.len();
                    retained.insert(row as u32, (object.kind, links.into_boxed_slice()));
                }
                return Ok(Some(object.kind));
            }
        };
        for (child, _) in children {
            let Ok(index) = layout.ids.binary_search(child) else {
                return Ok(None);
            };
            emit(index);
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
        let (commit, _) = read.peel(*root, None)?;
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
    let mut previous: Option<Bits> = None;
    for (bit, row) in selected.into_iter().enumerate() {
        let mut reached = Bits::new(count);
        for (i, &mask) in masks.iter().enumerate() {
            if mask & (1 << bit) != 0 {
                reached.set(inverse[i]);
            }
        }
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

pub(crate) type ObjectLinks = BTreeMap<Oid, (ObjectKind, Vec<(Oid, ObjectKind)>)>;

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
    rows: BTreeMap<usize, usize>,
    types: [Bits; 4],
}

impl<'a> Bitmap<'a> {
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
        if flags & HASH_CACHE != 0 {
            input = input
                .get(..input.len().saturating_sub(objects * 4))
                .filter(|_| input.len() >= objects * 4)
                .ok_or(Error::Malformed("bitmap name-hash cache"))?;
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
            let mut overlap = union.clone();
            overlap.and(mask);
            if overlap.count() != 0 {
                return Err(Error::Malformed("overlapping bitmap object types"));
            }
            union.or(mask);
        }
        if union.count() != objects {
            return Err(Error::Malformed("incomplete bitmap object types"));
        }
        let mut entries = Vec::with_capacity(length);
        let mut rows = BTreeMap::new();
        let inverse = Layout::invert(order);
        for i in 0..length {
            let offset = entries_end - input.len();
            let row = take_u32(&mut input)? as usize;
            let fields = take(&mut input, 2)?;
            let distance = usize::from(fields[0]);
            if !inverse
                .get(row)
                .is_some_and(|&position| types[0].has(position))
                || rows.insert(row, i).is_some()
                || distance > i
                || distance > 160
                || fields[1] & !1 != 0
            {
                return Err(Error::Malformed("bitmap commit entry"));
            }
            entries.push(Entry {
                offset,
                xor: (distance != 0).then(|| i - distance),
                bits: Ewah::parse(&mut input, objects)?,
            });
        }
        if flags & PSEUDO_MERGES != 0 {
            check_pseudo_merges(input, entries_end - input.len(), objects, &types[0])?;
        } else if !input.is_empty() {
            return Err(Error::Malformed("trailing bitmap data"));
        }
        if flags & LOOKUP_TABLE != 0 {
            let positions: BTreeMap<_, _> = rows
                .values()
                .enumerate()
                .map(|(i, &entry)| (entry, i))
                .collect();
            for ((&row, &entry), record) in rows.iter().zip(lookup.as_chunks::<16>().0) {
                let xor = entries[entry]
                    .xor
                    .map_or(u32::MAX, |base| positions[&base] as u32);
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
        })
    }

    fn add_roots(
        &self,
        db: &ObjectDatabase,
        roots: &[Oid],
        layout: &Layout,
        set: &mut Bits,
    ) -> Result<bool, Error> {
        if roots.is_empty() {
            return Ok(true);
        }
        let objects = layout.ids.len();
        let inverse = layout.inverse();
        let mut work = 0;
        let mut pending_roots = roots.to_vec();
        let mut deferred = Vec::new();
        let mut read = ReadSession::new(db);
        while let Some(root) = pending_roots.pop() {
            let Ok(row) = layout.ids.binary_search(&root) else {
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
            let Some(&entry) = self.rows.get(&row) else {
                deferred.push(position);
                continue;
            };
            let mut pending = Some(entry);
            let mut reach = Bits::new(objects);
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
            set.or(&reach);
        }
        Ok(deferred.into_iter().all(|position| set.has(position)))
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
        if !(self.add_roots(db, positive, layout, &mut included)?
            && self.add_roots(db, negative, layout, &mut excluded)?)
        {
            return Ok(None);
        }
        if matches!(query, Query::Pack) && !negative.is_empty() {
            return Ok(Some(Answer::Objects(self.pack_objects(
                db, layout, positive, negative, included, &excluded,
            )?)));
        }
        included.and_not(&excluded);
        Ok(Some(match query {
            Query::Count { commits_only } => {
                if commits_only {
                    included.and(&self.types[0]);
                }
                Answer::Count(included.count())
            }
            Query::List | Query::Pack | Query::Transfer => {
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
        }))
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
        let inverse = layout.inverse();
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
    Count { commits_only: bool },
    List,
    Pack,
    Transfer,
}

#[derive(Debug)]
pub(crate) enum Answer {
    Count(usize),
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
                let midx = Midx::parse(kind, midx, 96)?;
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
        let layout = Layout::pack(index.rows().collect::<Result<Vec<_>, _>>()?);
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
            .read_dir(b"")?
            .into_iter()
            .filter_map(|(name, _)| name.ends_with(b".bitmap").then_some(name))
            .collect::<Vec<_>>();
        if names.is_empty() {
            return Ok(None);
        }
        names.sort_unstable();
        Ok(Some(Self { pack, names }))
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
                let midx = Midx::parse(kind, midx, 96)?;
                {
                    let order = midx
                        .bitmap_order(kind, &pack, id)?
                        .ok_or(Error::Malformed("MIDX bitmap without a reverse index"))?;
                    let bitmap = Bitmap::parse(id, &bytes, &order)?;
                    let mut indexed = true;
                    for index in &midx.names {
                        let stem = index
                            .strip_prefix(b"pack-")
                            .and_then(|name| name.strip_suffix(b".idx"))
                            .ok_or(Error::Malformed("bitmap MIDX pack name"))?;
                        let oid = super::oid_from_hex(kind, stem)?;
                        let name = [b"pack-".as_slice(), stem, b".pack"].concat();
                        check_pack_trailer(&pack, &name, oid)?;
                        if matches!(query, Query::Pack | Query::Transfer) {
                            indexed &= pack.lstat(index)?.is_some();
                        }
                    }
                    if indexed && matches!(query, Query::Pack | Query::Transfer) {
                        // Check MIDX positions against the physical indexes before
                        // using them to select data for a new pack.
                        ReadSession::new(db).validate_bitmap_inventory(&midx, &order)?;
                    }
                    // The first root examined by add_roots may be loose.
                    // On a miss, avoid expanding the MIDX into a second
                    // array of every OID. All structural checks ran above.
                    if indexed
                        && match positive.last() {
                            Some(&oid) => midx.find(oid)?.is_some(),
                            None => true,
                        }
                    {
                        let layout = midx.layout_for_order(kind, order)?;
                        if let Some(answer) =
                            bitmap.answer(db, &layout, positive, negative, query)?
                        {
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
            let layout = Layout::pack(index.rows().collect::<Result<Vec<_>, _>>()?);
            if let Some(answer) = Bitmap::parse(id, &bytes, &layout.order)?
                .answer(db, &layout, positive, negative, query)?
            {
                return Ok(Some(answer));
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
                let bytes = encode(&db, checksum, &layout, &[head], false, known)?;
                Ok((bytes, BITMAP_ROW_LOADS.get()))
            };
            // The scan decoded every row, whatever its width.
            let (expected, loads) = run(Some(Known::Packed(&inventory)))?;
            assert!(expected.is_some());
            assert_eq!(loads, 0, "{commits} commits");
            // With no inventory each object is decoded once, not once per pass.
            let (bytes, loads) = run(None)?;
            assert_eq!((bytes, loads), (expected.clone(), layout.ids.len()));

            // An exhausted budget still produces the same bitmap. Only rows
            // with links are missing, and each pass has to reload them.
            let linked = |cache: &Inventory| {
                let rows = cache.rows.iter().filter_map(|row| row.get());
                rows.filter(|(_, links)| !links.is_empty()).count()
            };
            let mut bounded = Inventory {
                limit: 0,
                ..Default::default()
            };
            bounded.ids = inventory.ids.clone();
            bounded.rows = (0..inventory.rows.len())
                .map(|_| Default::default())
                .collect();
            let mut read = ReadSession::new(&db);
            for &id in &layout.ids {
                let _ = bounded.record(id, &read.read(id)?);
            }
            assert_eq!((linked(&bounded), bounded.room()), (0, 0));
            let (bytes, loads) = run(Some(Known::Packed(&bounded)))?;
            assert_eq!((bytes, loads), (expected, 2 * linked(&inventory)));
        }
        Ok(())
    }
}
