use std::{
    collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque},
    fs::File,
    io,
    sync::atomic::{AtomicBool, AtomicU16, AtomicUsize, Ordering},
};

use rgit_kernel::{
    oid::{HashKind, ObjectHeader, ObjectKind, Oid},
    pack as pack_codec,
};
use zlib_rs::{Inflate, InflateFlush, Status};

use crate::{
    Error, ObjectId, Repository,
    fsx::{Anchor, Kind, Meta},
    inspection::store_corrupt,
    log_show,
    status::join,
    store::{
        self,
        commit_graph::{
            CHAIN, GRAPH, MAX_FILE, MAX_LAYERS, decode_chain, decode_single, parse_chain,
        },
        loose::{Checksum, checksum},
        odb::{Object, PACK_INDEX_LIMIT, ReadSession},
        pack::{MAX_PACK_OBJECTS, MAX_STREAM_PACK, apply_delta_bounded, read_index},
        read_optional,
    },
    transport::object_links,
    write::{LockFile, failpoint},
};

use super::{MAX_METADATA, MAX_OBJECTS, Storage, boxed, expect_kind, loose_path};

const OBJECT_LIMIT: usize = 64 * 1024 * 1024;
const PACK_HEADER: u64 = pack_codec::HEADER_LEN;
const FANOUT_SIZE: usize = 256 * 4;
const LARGE_OFFSET_BIT: u32 = 1 << 31;
const COMPRESSED_LIMIT: usize = OBJECT_LIMIT + 1024 * 1024;
const DELTA_LIMIT: usize = 512;
const DELTA_BUDGET: usize = 64 * 1024 * 1024;
const INDEX_BUDGET: usize = 2048 * 1024 * 1024;

/// Maximum objects per parallel pack verification chunk.
const CHUNK_MAX_OBJECTS: usize = 8_192;
/// Maximum compressed bytes per contiguous in-memory read slab (4 MiB/worker).
const CHUNK_MAX_BYTES: u64 = 4 * 1024 * 1024;
/// Bounded per-worker delta-base cache for intra-chunk dependencies (8 MiB/worker).
const WORKER_BASE_CACHE_MAX_BYTES: usize = 8 * 1024 * 1024;
/// Bounded per-worker cross-chunk base cache (4 MiB/worker).
const WORKER_CROSS_CACHE_MAX_BYTES: usize = 4 * 1024 * 1024;
const WORKER_CROSS_CACHE_MAX_ENTRIES: usize = 256;
/// Minimum pack objects before spawning parallel verification workers.
const PARALLEL_PACK_MIN_OBJECTS: usize = 512;
/// Maximum parallel pack verification workers (bounds RSS on high-core hosts).
const MAX_PACK_WORKERS: usize = 12;
/// Minimum loose objects before spawning parallel loose inspection workers.
const PARALLEL_LOOSE_MIN_OBJECTS: usize = 32;

/// `git fsck` options. The default checks packs, counts reflogs as roots
/// and reports dangling objects.
#[derive(Clone, Copy, Debug)]
pub struct FsckOptions {
    pub strict: bool,
    pub connectivity_only: bool,
    /// Report unreachable objects that no other unreachable object names.
    pub dangling: bool,
    /// Report every unreachable object (replaces dangling reports).
    pub unreachable: bool,
    /// Treat reflog entries as reachability roots.
    pub reflogs: bool,
    /// Verify packed objects as well as loose ones.
    pub full: bool,
    /// Write dangling objects under `lost-found/` (implies no reflogs).
    pub lost_found: bool,
    /// Name reachable objects by a path from a root.
    pub name_objects: bool,
    /// Report reachable annotated tags.
    pub tags: bool,
    /// Report reachable root commits.
    pub root: bool,
    /// Record each checked object and auxiliary file.
    pub verbose: bool,
}

impl Default for FsckOptions {
    fn default() -> Self {
        Self {
            strict: false,
            connectivity_only: false,
            dangling: true,
            unreachable: false,
            reflogs: true,
            full: true,
            lost_found: false,
            name_objects: false,
            tags: false,
            root: false,
            verbose: false,
        }
    }
}

/// A reachable object that names a missing object.
#[derive(Clone, Debug)]
pub struct BrokenLink {
    pub from: (crate::ObjectKind, ObjectId),
    pub to: (Option<crate::ObjectKind>, ObjectId),
}

/// A reachable annotated tag and the object it names.
#[derive(Clone, Debug)]
pub struct TaggedObject {
    pub kind: crate::ObjectKind,
    pub target: ObjectId,
    pub name: Vec<u8>,
    pub tag: ObjectId,
}

#[derive(Default)]
pub struct FsckReport {
    pub dangling: Vec<(crate::ObjectKind, ObjectId)>,
    pub unreachable: Vec<(crate::ObjectKind, ObjectId)>,
    pub missing: Vec<(Option<crate::ObjectKind>, ObjectId)>,
    pub broken: Vec<BrokenLink>,
    pub roots: Vec<ObjectId>,
    pub tagged: Vec<TaggedObject>,
    /// Names of reachable (and missing) objects with `name_objects`.
    pub names: BTreeMap<ObjectId, Vec<u8>>,
    /// Objects written under `lost-found/`.
    pub lost_found: Vec<(crate::ObjectKind, ObjectId)>,
    /// Objects read and auxiliary files verified, with `verbose`.
    pub checked: Vec<(crate::ObjectKind, ObjectId)>,
    pub auxiliary: Vec<&'static str>,
    pub errors: Vec<Error>,
    pub missing_taggers: Vec<ObjectId>,
    pub tree_modes: Vec<(ObjectId, TreeModeProblem)>,
    /// `.gitmodules` findings, with the kind and ID of the object at fault.
    pub gitmodules: Vec<(crate::ObjectKind, ObjectId, super::GitmodulesProblem)>,
    /// Bits for object/storage (1), connectivity (2), refs (8), and commit-graph (16).
    pub status: u8,
}

impl FsckReport {
    fn error(&mut self, bit: u8, error: Error) {
        self.status |= bit;
        self.errors.push(error);
    }

    fn gitmodules(&mut self, kind: ObjectKind, id: Oid, problem: super::GitmodulesProblem) {
        if problem.error {
            self.status |= 1;
        }
        self.gitmodules.push((kind.into(), id.into(), problem));
    }

    fn missing(&mut self, kind: Option<ObjectKind>, id: Oid) {
        self.status |= 2;
        self.missing.push((kind.map(Into::into), id.into()));
    }

    pub fn name(&self, id: ObjectId) -> Option<&[u8]> {
        self.names.get(&id).map(Vec::as_slice)
    }
}

// Compact bit layout for `PackedRegistry` (2 bytes per packed object):
//   bits  0..3 : actual ObjectKind (0 = None, 1 = Blob, 2 = Tree, 3 = Commit, 4 = Tag)
//   bits  3..7 : expected kind bitmask (`1 << (3 + kind as u8)`)
//   bits  7..10: first expected ObjectKind (0 = None, 1..=4)
//   bit  10    : referenced
//   bit  11    : examined
//   bit  12    : walkable
//   bit  13    : reachable
//   bit  14    : promisor
//   bit  15    : duplicate (non-canonical slot in a multi-pack repository)
const KIND_MASK: u16 = 0x0007;
const EXPECTED_SHIFT: u32 = 3;
const EXPECTED_MASK: u16 = 0x000F << EXPECTED_SHIFT;
const FIRST_SHIFT: u32 = 7;
const FIRST_MASK: u16 = 0x0007 << FIRST_SHIFT;
const FLAG_REFERENCED: u16 = 1 << 10;
const FLAG_EXAMINED: u16 = 1 << 11;
const FLAG_WALKABLE: u16 = 1 << 12;
const FLAG_REACHABLE: u16 = 1 << 13;
const FLAG_PROMISOR: u16 = 1 << 14;
const FLAG_DUPLICATE: u16 = 1 << 15;

const fn encode_kind(kind: ObjectKind) -> u16 {
    match kind {
        ObjectKind::Blob => 1,
        ObjectKind::Tree => 2,
        ObjectKind::Commit => 3,
        ObjectKind::Tag => 4,
    }
}

const fn decode_kind(bits: u16) -> Option<ObjectKind> {
    match bits {
        1 => Some(ObjectKind::Blob),
        2 => Some(ObjectKind::Tree),
        3 => Some(ObjectKind::Commit),
        4 => Some(ObjectKind::Tag),
        _ => None,
    }
}

const fn expected_bit(kind: ObjectKind) -> u16 {
    1u16 << (EXPECTED_SHIFT + kind as u32)
}

// A forward reference and its eventual definition share one record.
// Preserve conflicting expectations even if the definition arrives last.
#[derive(Default)]
struct State {
    kind: Option<ObjectKind>,
    expected: u8,
    first: Option<ObjectKind>,
    referenced: bool,
    examined: bool,
    walkable: bool,
    reachable: bool,
    promised: bool,
    packed: bool,
    promisor: bool,
}

impl State {
    fn reference(&mut self, kind: Option<ObjectKind>) {
        self.referenced = true;
        if let Some(kind) = kind {
            self.expected |= 1 << kind as u8;
            self.first.get_or_insert(kind);
        }
    }

    fn check_kind(&self, report: &mut FsckReport) {
        let Some(actual) = self.kind else { return };
        report_kind_conflicts(actual, self.expected, report);
    }
}

fn report_kind_conflicts(actual: ObjectKind, expected: u8, report: &mut FsckReport) {
    if expected & !(1 << actual as u8) == 0 {
        return;
    }
    for kind in [
        ObjectKind::Blob,
        ObjectKind::Tree,
        ObjectKind::Commit,
        ObjectKind::Tag,
    ] {
        if expected & (1 << kind as u8) != 0
            && let Err(error) = expect_kind(Some(kind), actual)
        {
            report.error(2, error);
        }
    }
}

/// Immutable parsed v2 pack index enabling lock-free parallel OID lookups and
/// physical-order pack iteration without duplicating the OID table.
struct ParsedPackIdx {
    hash: HashKind,
    raw: Vec<u8>,
    oids_start: usize,
    crc_start: usize,
    count: usize,
    base_ordinal: usize,
    offsets: Vec<u64>,
    by_offset: Vec<u32>,
    pack_hash: Oid,
    promisor: bool,
}

#[derive(Clone, Copy)]
struct PhysEntry {
    row: usize,
    oid: Oid,
    offset: u64,
    end: u64,
    crc: u32,
}

impl ParsedPackIdx {
    fn parse(
        hash: HashKind,
        raw: Vec<u8>,
        expected_pack_hash: Oid,
        base_ordinal: usize,
        promisor: bool,
    ) -> Result<Self, store::Error> {
        let width = hash.byte_len();
        let body_end = raw
            .len()
            .checked_sub(width)
            .ok_or(store::Error::Malformed("object index trailer"))?;
        let (body, trailer) = raw.split_at(body_end);
        if checksum(hash, body)?.as_bytes() != trailer {
            return Err(store::Error::Checksum("object index"));
        }
        if !body.starts_with(b"\xfftOc") || read_be_u32(body, 4)? != 2 {
            return Err(store::Error::Unsupported("pack index format other than v2"));
        }
        let fanout = body
            .get(8..8 + FANOUT_SIZE)
            .ok_or(store::Error::Malformed("pack index fanout"))?;
        let count = read_be_u32(fanout, FANOUT_SIZE - 4)? as usize;
        if count > MAX_PACK_OBJECTS {
            return Err(store::Error::Limit("object index count"));
        }
        let oids_start = 8 + FANOUT_SIZE;
        let crc_start = count
            .checked_mul(width)
            .and_then(|n| oids_start.checked_add(n))
            .ok_or(store::Error::Malformed("pack index object count"))?;
        let words = count
            .checked_mul(4)
            .ok_or(store::Error::Malformed("pack index object count"))?;
        let offsets_start = crc_start
            .checked_add(words)
            .ok_or(store::Error::Malformed("pack index CRC table"))?;
        let wide_start = offsets_start
            .checked_add(words)
            .ok_or(store::Error::Malformed("pack index offset table"))?;
        let pack_hash_off = body
            .len()
            .checked_sub(width)
            .ok_or(store::Error::Malformed("pack index trailer"))?;
        let large = body
            .get(wide_start..pack_hash_off)
            .ok_or(store::Error::Malformed("pack index offset table"))?;
        if large.len() % 8 != 0 || large.len() / 8 > count {
            return Err(store::Error::Malformed("pack index large offsets"));
        }
        validate_idx_oids(fanout, &body[oids_start..crc_start], count, width)?;
        let pack_hash = Oid::from_bytes(hash, &body[pack_hash_off..])?;
        if pack_hash != expected_pack_hash {
            return Err(store::Error::Checksum("pack index name"));
        }
        let mut offsets = Vec::with_capacity(count);
        let mut used_large = vec![false; large.len() / 8];
        for row in 0..count {
            let value = read_be_u32(body, offsets_start + row * 4)?;
            let offset = if value & LARGE_OFFSET_BIT == 0 {
                u64::from(value)
            } else {
                let idx = (value & !LARGE_OFFSET_BIT) as usize;
                let used = used_large
                    .get_mut(idx)
                    .ok_or(store::Error::Malformed("pack index large offset index"))?;
                if std::mem::replace(used, true) {
                    return Err(store::Error::Malformed(
                        "duplicate pack index large offset index",
                    ));
                }
                read_be_u64(large, idx * 8)?
            };
            offsets.push(offset);
        }
        if used_large.contains(&false) {
            return Err(store::Error::Malformed("unused pack index large offset"));
        }
        let mut by_offset: Vec<u32> = (0..count as u32).collect();
        by_offset.sort_unstable_by_key(|&row| offsets[row as usize]);
        if by_offset
            .first()
            .is_some_and(|&row| offsets[row as usize] != PACK_HEADER)
            || by_offset
                .windows(2)
                .any(|pair| offsets[pair[0] as usize] >= offsets[pair[1] as usize])
        {
            return Err(store::Error::Malformed("pack index offsets"));
        }
        Ok(Self {
            hash,
            raw,
            oids_start,
            crc_start,
            count,
            base_ordinal,
            offsets,
            by_offset,
            pack_hash,
            promisor,
        })
    }

    fn find_row(&self, oid: Oid) -> Option<usize> {
        let target = oid.as_bytes();
        let width = self.hash.byte_len();
        if target.len() != width || self.count == 0 {
            return None;
        }
        let fanout = &self.raw[8..8 + FANOUT_SIZE];
        let first = usize::from(target[0]);
        let mut lo = if first == 0 {
            0
        } else {
            let bytes = fanout.get((first - 1) * 4..first * 4)?;
            u32::from_be_bytes(bytes.try_into().ok()?) as usize
        };
        let hi_bytes = fanout.get(first * 4..(first + 1) * 4)?;
        let mut hi = u32::from_be_bytes(hi_bytes.try_into().ok()?) as usize;
        if lo > hi || hi > self.count {
            return None;
        }
        let oids = &self.raw[self.oids_start..self.crc_start];
        while lo < hi {
            let mid = lo + (hi - lo) / 2;
            let start = mid * width;
            match oids[start..start + width].cmp(target) {
                std::cmp::Ordering::Less => lo = mid + 1,
                std::cmp::Ordering::Greater => hi = mid,
                std::cmp::Ordering::Equal => return Some(mid),
            }
        }
        None
    }

    fn oid_at_row(&self, row: usize) -> Result<Oid, store::Error> {
        let width = self.hash.byte_len();
        let start = self.oids_start + row * width;
        Ok(Oid::from_bytes(self.hash, &self.raw[start..start + width])?)
    }

    fn crc_at_row(&self, row: usize) -> Result<u32, store::Error> {
        read_be_u32(&self.raw, self.crc_start + row * 4)
    }

    fn phys_offset(&self, pos: usize) -> u64 {
        self.offsets[self.by_offset[pos] as usize]
    }

    fn phys_end(&self, pos: usize, pack_end: u64) -> u64 {
        self.by_offset
            .get(pos + 1)
            .map_or(pack_end, |&row| self.offsets[row as usize])
    }

    fn entry_at_phys(&self, pos: usize, pack_end: u64) -> Result<PhysEntry, store::Error> {
        let row = self.by_offset[pos] as usize;
        let offset = self.offsets[row];
        let end = self.phys_end(pos, pack_end);
        let oid = self.oid_at_row(row)?;
        let crc = self.crc_at_row(row)?;
        Ok(PhysEntry {
            row,
            oid,
            offset,
            end,
            crc,
        })
    }

    fn find_phys_by_offset(&self, offset: u64) -> Option<usize> {
        self.by_offset
            .binary_search_by_key(&offset, |&row| self.offsets[row as usize])
            .ok()
    }
}

/// Lock-free packed object state registry indexed by pack ordinal.
/// Uses 2 bytes per packed object (`AtomicU16`) instead of a `HashMap<ObjectId, State>`.
struct PackedRegistry {
    packs: Vec<ParsedPackIdx>,
    lookup_order: Vec<usize>,
    states: Vec<AtomicU16>,
    unique_objects: usize,
}

impl PackedRegistry {
    fn new(packs: Vec<ParsedPackIdx>) -> Result<Self, Error> {
        let total: usize = packs.iter().map(|p| p.count).sum();
        if total > MAX_OBJECTS {
            return Err(store::Error::Limit("fsck object count").into());
        }
        let mut lookup_order: Vec<usize> = (0..packs.len()).collect();
        lookup_order.sort_by(|&a, &b| packs[b].count.cmp(&packs[a].count).then(a.cmp(&b)));
        let mut states = Vec::with_capacity(total);
        states.resize_with(total, || AtomicU16::new(0));
        let mut registry = Self {
            packs,
            lookup_order,
            states,
            unique_objects: total,
        };
        if registry.packs.len() > 1 {
            // Mark duplicate slots across multi-pack repositories and propagate promisor flags.
            let mut duplicates = 0usize;
            for pack in &registry.packs {
                for row in 0..pack.count {
                    let slot = pack.base_ordinal + row;
                    let oid = pack.oid_at_row(row)?;
                    if let Some(canonical) = registry.find_canonical(oid) {
                        if canonical != slot {
                            registry.states[slot].fetch_or(FLAG_DUPLICATE, Ordering::Relaxed);
                            duplicates += 1;
                        }
                        if pack.promisor {
                            registry.states[canonical].fetch_or(FLAG_PROMISOR, Ordering::Relaxed);
                        }
                    }
                }
            }
            registry.unique_objects = total.saturating_sub(duplicates);
        } else if let Some(pack) = registry.packs.first()
            && pack.promisor
        {
            for state in &registry.states {
                state.store(FLAG_PROMISOR, Ordering::Relaxed);
            }
        }
        Ok(registry)
    }

    fn find_canonical(&self, oid: Oid) -> Option<usize> {
        for &pack_idx in &self.lookup_order {
            let pack = &self.packs[pack_idx];
            if let Some(row) = pack.find_row(oid) {
                return Some(pack.base_ordinal + row);
            }
        }
        None
    }

    /// Lock-free reference recording with read-first fast path that avoids
    /// atomic RMWs and cache-line bouncing on repeated references.
    #[inline]
    fn mark_reference(&self, slot: usize, expected: Option<ObjectKind>) {
        let mut add = FLAG_REFERENCED;
        if let Some(kind) = expected {
            add |= expected_bit(kind);
        }
        let cur = self.states[slot].load(Ordering::Relaxed);
        if (cur & add) == add && (expected.is_none() || (cur & FIRST_MASK) != 0) {
            return;
        }
        let mut prev = cur;
        loop {
            let mut next = prev | add;
            if let Some(kind) = expected
                && (prev & FIRST_MASK) == 0
            {
                next |= encode_kind(kind) << FIRST_SHIFT;
            }
            if next == prev {
                return;
            }
            match self.states[slot].compare_exchange_weak(
                prev,
                next,
                Ordering::Relaxed,
                Ordering::Relaxed,
            ) {
                Ok(_) => return,
                Err(actual) => prev = actual,
            }
        }
    }

    #[inline]
    fn mark_examined(&self, slot: usize, kind: ObjectKind, walkable: bool) {
        let mut add = encode_kind(kind) | FLAG_EXAMINED;
        if walkable {
            add |= FLAG_WALKABLE;
        }
        let mut prev = self.states[slot].load(Ordering::Relaxed);
        loop {
            let next = (prev & !KIND_MASK) | add;
            if next == prev {
                return;
            }
            match self.states[slot].compare_exchange_weak(
                prev,
                next,
                Ordering::Relaxed,
                Ordering::Relaxed,
            ) {
                Ok(_) => return,
                Err(actual) => prev = actual,
            }
        }
    }

    fn slot_bits(&self, slot: usize) -> u16 {
        self.states[slot].load(Ordering::Relaxed)
    }

    fn total_unique_objects(&self) -> usize {
        self.unique_objects
    }
}

fn validate_idx_oids(
    fanout: &[u8],
    oids: &[u8],
    count: usize,
    width: usize,
) -> Result<(), store::Error> {
    if Some(oids.len()) != count.checked_mul(width) {
        return Err(store::Error::Malformed("object index OID table"));
    }
    let mut entries = oids.chunks_exact(width).peekable();
    let mut ordinal = 0usize;
    let mut previous: Option<&[u8]> = None;
    for first in 0..=255usize {
        while entries
            .peek()
            .is_some_and(|oid| usize::from(oid[0]) == first)
        {
            let oid = entries
                .next()
                .ok_or(store::Error::Malformed("object index OID table"))?;
            if previous.is_some_and(|prev| prev >= oid) {
                return Err(store::Error::Malformed("object index OID ordering"));
            }
            previous = Some(oid);
            ordinal += 1;
        }
        if ordinal != read_be_u32(fanout, first * 4)? as usize {
            return Err(store::Error::Malformed("object index fanout"));
        }
    }
    if ordinal != count {
        return Err(store::Error::Malformed("object index OID ordering"));
    }
    Ok(())
}

#[derive(Default)]
struct Scan {
    packed: Option<PackedRegistry>,
    objects: HashMap<ObjectId, State>,
    /// Distinct non-packed objects inserted into `self.objects` (excludes materialized packed slots).
    overflow_unpacked: usize,
    #[cfg(test)]
    references: u64,
}

impl Scan {
    fn with_packed(packed: PackedRegistry) -> Self {
        Self {
            packed: Some(packed),
            objects: HashMap::new(),
            overflow_unpacked: 0,
            #[cfg(test)]
            references: 0,
        }
    }

    fn record(&mut self, id: ObjectId) -> Result<&mut State, Error> {
        let packed_count = self
            .packed
            .as_ref()
            .map_or(0, PackedRegistry::total_unique_objects);
        let count = packed_count + self.overflow_unpacked;
        match self.objects.entry(id) {
            std::collections::hash_map::Entry::Occupied(entry) => Ok(entry.into_mut()),
            std::collections::hash_map::Entry::Vacant(entry) => {
                if count >= MAX_OBJECTS {
                    return Err(store::Error::Limit("fsck object count").into());
                }
                self.overflow_unpacked += 1;
                Ok(entry.insert(State::default()))
            }
        }
    }

    fn kind(&self, id: &ObjectId) -> Option<ObjectKind> {
        if let Some(state) = self.objects.get(id)
            && state.kind.is_some()
        {
            return state.kind;
        }
        if let Some(packed) = &self.packed
            && let Some(slot) = packed.find_canonical(id.oid())
        {
            return decode_kind(packed.slot_bits(slot) & KIND_MASK);
        }
        None
    }

    fn is_known_packed_or_present(&self, id: &ObjectId) -> bool {
        if let Some(packed) = &self.packed
            && packed.find_canonical(id.oid()).is_some()
        {
            return true;
        }
        self.objects
            .get(id)
            .is_some_and(|state| state.packed || state.kind.is_some())
    }

    fn is_examined(&self, id: &ObjectId) -> bool {
        if let Some(state) = self.objects.get(id)
            && state.examined
        {
            return true;
        }
        if let Some(packed) = &self.packed
            && let Some(slot) = packed.find_canonical(id.oid())
        {
            return packed.slot_bits(slot) & FLAG_EXAMINED != 0;
        }
        false
    }

    fn is_walkable(&self, id: &ObjectId) -> bool {
        if let Some(state) = self.objects.get(id) {
            return state.walkable;
        }
        if let Some(packed) = &self.packed
            && let Some(slot) = packed.find_canonical(id.oid())
        {
            return packed.slot_bits(slot) & FLAG_WALKABLE != 0;
        }
        false
    }

    fn is_promisor(&self, id: &ObjectId) -> bool {
        if let Some(state) = self.objects.get(id)
            && state.promisor
        {
            return true;
        }
        if let Some(packed) = &self.packed
            && let Some(slot) = packed.find_canonical(id.oid())
        {
            return packed.slot_bits(slot) & FLAG_PROMISOR != 0;
        }
        false
    }

    fn reference(
        &mut self,
        id: Oid,
        kind: Option<ObjectKind>,
        queue: Option<&mut Vec<Oid>>,
    ) -> Result<(), Error> {
        #[cfg(test)]
        {
            self.references += 1;
        }
        let key = ObjectId::from(id);
        if !self.objects.contains_key(&key)
            && let Some(packed) = &self.packed
            && let Some(slot) = packed.find_canonical(id)
        {
            let before = packed.slot_bits(slot);
            if before & (FLAG_REFERENCED | FLAG_EXAMINED) == 0
                && let Some(queue) = queue
            {
                queue.push(id);
            }
            packed.mark_reference(slot, kind);
            return Ok(());
        }
        let state = self.record(key)?;
        if !state.referenced
            && !state.examined
            && let Some(queue) = queue
        {
            queue.push(id);
        }
        state.reference(kind);
        Ok(())
    }

    fn mark_examined_packed_or_overflow(
        &mut self,
        id: Oid,
        kind: ObjectKind,
        walkable: bool,
    ) -> Result<(), Error> {
        let key = ObjectId::from(id);
        if !self.objects.contains_key(&key)
            && let Some(packed) = &self.packed
            && let Some(slot) = packed.find_canonical(id)
        {
            packed.mark_examined(slot, kind, walkable);
            return Ok(());
        }
        let state = self.record(key)?;
        state.kind = Some(kind);
        state.examined = true;
        if walkable {
            state.walkable = true;
        }
        Ok(())
    }

    /// Promote a packed slot into `self.objects` when a loose object shadows it
    /// or needs mutable `State` fields (`promised`, broken loose copy, etc.).
    fn materialize(&mut self, id: ObjectId) -> Result<&mut State, Error> {
        if !self.objects.contains_key(&id)
            && let Some(packed) = &self.packed
            && let Some(slot) = packed.find_canonical(id.oid())
        {
            let bits = packed.slot_bits(slot);
            let state = State {
                kind: decode_kind(bits & KIND_MASK),
                expected: ((bits & EXPECTED_MASK) >> EXPECTED_SHIFT) as u8,
                first: decode_kind((bits & FIRST_MASK) >> FIRST_SHIFT),
                referenced: bits & FLAG_REFERENCED != 0,
                examined: bits & FLAG_EXAMINED != 0,
                walkable: bits & FLAG_WALKABLE != 0,
                reachable: bits & FLAG_REACHABLE != 0,
                promised: false,
                packed: true,
                promisor: bits & FLAG_PROMISOR != 0,
            };
            self.objects.insert(id, state);
        }
        self.record(id)
    }

    fn discover(&mut self, id: ObjectId, pending: &mut VecDeque<ObjectId>) -> Result<bool, Error> {
        if let Some(state) = self.objects.get_mut(&id) {
            if state.reachable {
                return Ok(false);
            }
            state.reachable = true;
            if state.walkable {
                pending.push_back(id);
            }
            return Ok(true);
        }
        if let Some(packed) = &self.packed
            && let Some(slot) = packed.find_canonical(id.oid())
        {
            let prev = packed.states[slot].fetch_or(FLAG_REACHABLE, Ordering::Relaxed);
            if prev & FLAG_REACHABLE != 0 {
                return Ok(false);
            }
            if prev & FLAG_WALKABLE != 0 {
                pending.push_back(id);
            }
            return Ok(true);
        }
        Err(super::changed("object links"))
    }

    fn check_all_kinds(&self, report: &mut FsckReport) {
        if let Some(packed) = &self.packed {
            for pack in &packed.packs {
                for row in 0..pack.count {
                    let slot = pack.base_ordinal + row;
                    let bits = packed.slot_bits(slot);
                    if bits & FLAG_DUPLICATE != 0 {
                        continue;
                    }
                    if let Ok(oid) = pack.oid_at_row(row)
                        && self.objects.contains_key(&ObjectId::from(oid))
                    {
                        continue;
                    }
                    if let Some(actual) = decode_kind(bits & KIND_MASK) {
                        let expected = ((bits & EXPECTED_MASK) >> EXPECTED_SHIFT) as u8;
                        report_kind_conflicts(actual, expected, report);
                    }
                }
            }
        }
        for state in self.objects.values() {
            state.check_kind(report);
        }
    }

    fn collect_unexamined(&self) -> Result<Vec<Oid>, Error> {
        let mut queue = Vec::new();
        if let Some(packed) = &self.packed {
            for pack in &packed.packs {
                for row in 0..pack.count {
                    let slot = pack.base_ordinal + row;
                    let bits = packed.slot_bits(slot);
                    if bits & (FLAG_DUPLICATE | FLAG_EXAMINED) != 0 {
                        continue;
                    }
                    let oid = pack.oid_at_row(row)?;
                    if !self.objects.contains_key(&ObjectId::from(oid)) {
                        queue.push(oid);
                    }
                }
            }
        }
        for (id, state) in &self.objects {
            if !state.examined {
                queue.push(id.oid());
            }
        }
        Ok(queue)
    }

    fn collect_dangling(&self) -> Result<Vec<(ObjectKind, Oid)>, Error> {
        let mut dangling = Vec::new();
        if let Some(packed) = &self.packed {
            for pack in &packed.packs {
                for row in 0..pack.count {
                    let slot = pack.base_ordinal + row;
                    let bits = packed.slot_bits(slot);
                    if bits & (FLAG_DUPLICATE | FLAG_REFERENCED) != 0 {
                        continue;
                    }
                    let Some(kind) = decode_kind(bits & KIND_MASK) else {
                        continue;
                    };
                    let oid = pack.oid_at_row(row)?;
                    if !self.objects.contains_key(&ObjectId::from(oid)) {
                        dangling.push((kind, oid));
                    }
                }
            }
        }
        for (&id, state) in &self.objects {
            if !state.referenced
                && let Some(kind) = state.kind
            {
                dangling.push((kind, id.oid()));
            }
        }
        dangling.sort_unstable_by_key(|&(_, id)| id);
        Ok(dangling)
    }

    fn collect_unreachable(&self) -> Result<Vec<(crate::ObjectKind, ObjectId)>, Error> {
        let mut unreachable = Vec::new();
        if let Some(packed) = &self.packed {
            for pack in &packed.packs {
                for row in 0..pack.count {
                    let slot = pack.base_ordinal + row;
                    let bits = packed.slot_bits(slot);
                    if bits & (FLAG_DUPLICATE | FLAG_REACHABLE) != 0 {
                        continue;
                    }
                    let Some(kind) = decode_kind(bits & KIND_MASK) else {
                        continue;
                    };
                    let oid = pack.oid_at_row(row)?;
                    let key = ObjectId::from(oid);
                    if !self.objects.contains_key(&key) {
                        unreachable.push((kind.into(), key));
                    }
                }
            }
        }
        for (&id, state) in &self.objects {
            if !state.reachable
                && let Some(kind) = state.kind
            {
                unreachable.push((kind.into(), id));
            }
        }
        unreachable.sort_unstable_by_key(|&(_, id)| id);
        Ok(unreachable)
    }
}

#[derive(Clone, Copy, Debug)]
pub enum TreeModeProblem {
    ZeroPadded { strict: bool },
    BadFilemode,
    Malformed,
}

fn inspect_tree<'a>(
    id: ObjectId,
    data: &'a [u8],
    hash: HashKind,
    options: FsckOptions,
    report: &mut FsckReport,
) -> Result<Vec<rgit_kernel::tree::TreeEntry<'a>>, Error> {
    let mut audit = rgit_kernel::tree::ModeAudit::default();
    let entries = crate::inspection::decode_tree_entries(data, hash, Some(&mut audit))?;
    if !options.connectivity_only {
        if audit.zero_padded {
            let strict = options.strict;
            report
                .tree_modes
                .push((id, TreeModeProblem::ZeroPadded { strict }));
            if strict {
                report.status |= 1;
            }
        }
        if audit.bad_mode || (options.strict && audit.legacy_664) {
            report.tree_modes.push((id, TreeModeProblem::BadFilemode));
        }
    }
    Ok(entries)
}

type DecodedCommits = HashMap<ObjectId, Result<rgit_kernel::commit_graph::Commit, Error>>;

#[allow(clippy::too_many_arguments)]
fn inspect_object(
    id: Oid,
    object: &Object,
    hash: HashKind,
    options: FsckOptions,
    shallow: &BTreeSet<Oid>,
    retain_commit: bool,
    scan: &mut Scan,
    mut queue: Option<&mut Vec<Oid>>,
    gitmodules: &mut BTreeSet<Oid>,
    commits: &mut DecodedCommits,
    report: &mut FsckReport,
) -> Result<(), Error> {
    let key = ObjectId::from(id);
    if scan.packed.is_none() || scan.objects.contains_key(&key) {
        let state = scan.record(key)?;
        state.kind = Some(object.kind);
        state.examined = true;
    } else {
        scan.mark_examined_packed_or_overflow(id, object.kind, false)?;
    }
    if options.verbose {
        report.checked.push((object.kind.into(), key));
    }
    match object.kind {
        ObjectKind::Blob => return Ok(()),
        ObjectKind::Tree => match inspect_tree(key, &object.data, hash, options, report) {
            Ok(entries) => {
                if !options.connectivity_only {
                    for entry in &entries {
                        if !super::gitmodules::is_gitmodules(entry.name) {
                            continue;
                        }
                        if entry.mode == rgit_kernel::tree::TreeMode::Symlink {
                            report.gitmodules(ObjectKind::Tree, id, super::gitmodules::symlink());
                        } else {
                            gitmodules.insert(entry.oid);
                        }
                    }
                }
                for entry in entries {
                    let kind = match entry.mode {
                        rgit_kernel::tree::TreeMode::Tree => ObjectKind::Tree,
                        rgit_kernel::tree::TreeMode::Gitlink => continue,
                        _ => ObjectKind::Blob,
                    };
                    scan.reference(entry.oid, Some(kind), queue.as_deref_mut())?;
                }
                scan.mark_examined_packed_or_overflow(id, ObjectKind::Tree, true)?;
                return Ok(());
            }
            Err(Error::Kernel(rgit_kernel::KernelError::InvalidTreeMode)) => {
                report.tree_modes.push((key, TreeModeProblem::Malformed));
                if !options.connectivity_only {
                    report.status |= 1;
                }
                return Ok(());
            }
            Err(err) => {
                report.error(1, object_error(id, err));
                return Ok(());
            }
        },
        ObjectKind::Commit => {
            if options.strict || retain_commit {
                match log_show::Commit::parse(&object.data, hash) {
                    Ok(commit) => {
                        // Wide octopus commits are reloaded on demand by
                        // verify_commit_graph_cached instead of caching every parent.
                        if retain_commit && commit.parents.len() <= 16 {
                            let converted = u64::try_from(commit.committer.seconds)
                                .map_err(|_| {
                                    Error::UnsupportedCapability("negative commit-graph timestamp")
                                })
                                .map(|time| rgit_kernel::commit_graph::Commit {
                                    id,
                                    tree: commit.tree.oid(),
                                    parents: commit
                                        .parents
                                        .iter()
                                        .map(|parent| parent.oid())
                                        .collect(),
                                    time,
                                });
                            commits.insert(key, converted);
                        }
                        // Confirm strict LF termination on the `tree ` line to
                        // match `object_links`'s exact wire-ID header rules.
                        let tree_lf = object.data.starts_with(b"tree ")
                            && object.data.get(5 + hash.byte_len() * 2) == Some(&b'\n');
                        if tree_lf {
                            scan.reference(
                                commit.tree.oid(),
                                Some(ObjectKind::Tree),
                                queue.as_deref_mut(),
                            )?;
                            if !shallow.contains(&id) {
                                for parent in commit.parents {
                                    scan.reference(
                                        parent.oid(),
                                        Some(ObjectKind::Commit),
                                        queue.as_deref_mut(),
                                    )?;
                                }
                            }
                            scan.mark_examined_packed_or_overflow(id, ObjectKind::Commit, true)?;
                            return Ok(());
                        }
                    }
                    Err(error) => {
                        if options.strict {
                            report.error(1, object_error(id, error));
                        }
                    }
                }
            }
        }
        ObjectKind::Tag => {
            if options.strict
                && let Err(error) = log_show::split_message(&object.data)
            {
                report.error(1, object_error(id, error));
            }
        }
    }
    match object_links(hash, object) {
        Ok(links) => {
            if options.strict
                && object.kind == ObjectKind::Tag
                && object
                    .data
                    .split(|&b| b == b'\n')
                    .nth(3)
                    .is_none_or(|line| !line.starts_with(b"tagger "))
            {
                report.missing_taggers.push(key);
            }
            for (target, kind) in links {
                if kind != ObjectKind::Commit
                    || object.kind != ObjectKind::Commit
                    || !shallow.contains(&id)
                {
                    scan.reference(target, Some(kind), queue.as_deref_mut())?;
                }
            }
            scan.mark_examined_packed_or_overflow(id, object.kind, true)?;
        }
        Err(error) => report.error(1, object_error(id, boxed(error))),
    }
    Ok(())
}

/// Per-worker thread-local output for lock-free parallel pack inspection.
#[derive(Default)]
struct WorkerOutput {
    status: u8,
    errors: Vec<((usize, usize), Error)>,
    tree_modes: Vec<((usize, usize), ObjectId, TreeModeProblem)>,
    missing_taggers: Vec<((usize, usize), ObjectId)>,
    gitmodules: Vec<(
        (usize, usize),
        crate::ObjectKind,
        ObjectId,
        super::GitmodulesProblem,
    )>,
    gitmodules_oids: BTreeSet<Oid>,
    commits: Vec<(ObjectId, Result<rgit_kernel::commit_graph::Commit, Error>)>,
    checked: Vec<((usize, usize), crate::ObjectKind, ObjectId)>,
    overflow_refs: Vec<(Oid, Option<ObjectKind>)>,
    external_deltas: Vec<usize>,
    pack_record_reads: usize,
    streamed_blob_bytes: usize,
}

impl WorkerOutput {
    fn reference(&mut self, registry: &PackedRegistry, oid: Oid, kind: ObjectKind) {
        if let Some(slot) = registry.find_canonical(oid) {
            registry.mark_reference(slot, Some(kind));
        } else {
            self.overflow_refs.push((oid, Some(kind)));
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn inspect_packed_object(
        &mut self,
        order_key: (usize, usize),
        slot: usize,
        id: Oid,
        kind: ObjectKind,
        data: &[u8],
        hash: HashKind,
        options: FsckOptions,
        shallow: &BTreeSet<Oid>,
        retain_commit: bool,
        registry: &PackedRegistry,
    ) {
        let key = ObjectId::from(id);
        if options.verbose {
            self.checked.push((order_key, kind.into(), key));
        }
        match kind {
            ObjectKind::Blob => {
                registry.mark_examined(slot, ObjectKind::Blob, false);
                return;
            }
            ObjectKind::Tree => {
                let mut audit = rgit_kernel::tree::ModeAudit::default();
                match crate::inspection::decode_tree_entries(data, hash, Some(&mut audit)) {
                    Ok(entries) => {
                        if !options.connectivity_only {
                            if audit.zero_padded {
                                let strict = options.strict;
                                self.tree_modes.push((
                                    order_key,
                                    key,
                                    TreeModeProblem::ZeroPadded { strict },
                                ));
                                if strict {
                                    self.status |= 1;
                                }
                            }
                            if audit.bad_mode || (options.strict && audit.legacy_664) {
                                self.tree_modes.push((
                                    order_key,
                                    key,
                                    TreeModeProblem::BadFilemode,
                                ));
                            }
                            for entry in &entries {
                                if !super::gitmodules::is_gitmodules(entry.name) {
                                    continue;
                                }
                                if entry.mode == rgit_kernel::tree::TreeMode::Symlink {
                                    let problem = super::gitmodules::symlink();
                                    if problem.error {
                                        self.status |= 1;
                                    }
                                    self.gitmodules.push((
                                        order_key,
                                        ObjectKind::Tree.into(),
                                        key,
                                        problem,
                                    ));
                                } else {
                                    self.gitmodules_oids.insert(entry.oid);
                                }
                            }
                        }
                        for entry in entries {
                            let target_kind = match entry.mode {
                                rgit_kernel::tree::TreeMode::Tree => ObjectKind::Tree,
                                rgit_kernel::tree::TreeMode::Gitlink => continue,
                                _ => ObjectKind::Blob,
                            };
                            self.reference(registry, entry.oid, target_kind);
                        }
                        registry.mark_examined(slot, ObjectKind::Tree, true);
                        return;
                    }
                    Err(Error::Kernel(rgit_kernel::KernelError::InvalidTreeMode)) => {
                        self.tree_modes
                            .push((order_key, key, TreeModeProblem::Malformed));
                        if !options.connectivity_only {
                            self.status |= 1;
                        }
                        registry.mark_examined(slot, ObjectKind::Tree, false);
                        return;
                    }
                    Err(err) => {
                        self.status |= 1;
                        self.errors.push((order_key, object_error(id, err)));
                        registry.mark_examined(slot, ObjectKind::Tree, false);
                        return;
                    }
                }
            }
            ObjectKind::Commit => {
                if options.strict || retain_commit {
                    match log_show::Commit::parse(data, hash) {
                        Ok(commit) => {
                            if retain_commit && commit.parents.len() <= 16 {
                                let converted = u64::try_from(commit.committer.seconds)
                                    .map_err(|_| {
                                        Error::UnsupportedCapability(
                                            "negative commit-graph timestamp",
                                        )
                                    })
                                    .map(|time| rgit_kernel::commit_graph::Commit {
                                        id,
                                        tree: commit.tree.oid(),
                                        parents: commit
                                            .parents
                                            .iter()
                                            .map(|parent| parent.oid())
                                            .collect(),
                                        time,
                                    });
                                self.commits.push((key, converted));
                            }
                            let tree_lf = data.starts_with(b"tree ")
                                && data.get(5 + hash.byte_len() * 2) == Some(&b'\n');
                            if tree_lf {
                                self.reference(registry, commit.tree.oid(), ObjectKind::Tree);
                                if !shallow.contains(&id) {
                                    for parent in commit.parents {
                                        self.reference(registry, parent.oid(), ObjectKind::Commit);
                                    }
                                }
                                registry.mark_examined(slot, ObjectKind::Commit, true);
                                return;
                            }
                        }
                        Err(error) => {
                            if options.strict {
                                self.status |= 1;
                                self.errors.push((order_key, object_error(id, error)));
                            }
                        }
                    }
                }
            }
            ObjectKind::Tag => {
                if options.strict
                    && let Err(error) = log_show::split_message(data)
                {
                    self.status |= 1;
                    self.errors.push((order_key, object_error(id, error)));
                }
            }
        }
        let object = Object {
            kind,
            data: data.to_vec(),
        };
        match object_links(hash, &object) {
            Ok(links) => {
                if options.strict
                    && kind == ObjectKind::Tag
                    && data
                        .split(|&b| b == b'\n')
                        .nth(3)
                        .is_none_or(|line| !line.starts_with(b"tagger "))
                {
                    self.missing_taggers.push((order_key, key));
                }
                for (target, target_kind) in links {
                    if target_kind != ObjectKind::Commit
                        || kind != ObjectKind::Commit
                        || !shallow.contains(&id)
                    {
                        self.reference(registry, target, target_kind);
                    }
                }
                registry.mark_examined(slot, kind, true);
            }
            Err(error) => {
                self.status |= 1;
                self.errors
                    .push((order_key, object_error(id, boxed(error))));
                registry.mark_examined(slot, kind, false);
            }
        }
    }
}

#[derive(Clone, Copy)]
enum PackKind {
    Object(ObjectKind),
    Offset(u64),
    Reference(Oid),
}

struct CachedBase {
    kind: ObjectKind,
    data: Vec<u8>,
    remaining: u32,
    depth: usize,
    delta_bytes: usize,
}

struct CrossBase {
    kind: ObjectKind,
    data: Vec<u8>,
    depth: usize,
    delta_bytes: usize,
    last_used: u64,
}

#[derive(Default)]
struct CrossBaseCache {
    entries: HashMap<usize, CrossBase>,
    bytes: usize,
    clock: u64,
}

impl CrossBaseCache {
    fn get(&mut self, pos: usize) -> Option<(ObjectKind, usize, usize, &[u8])> {
        self.clock = self.clock.wrapping_add(1);
        let clock = self.clock;
        let entry = self.entries.get_mut(&pos)?;
        entry.last_used = clock;
        Some((entry.kind, entry.depth, entry.delta_bytes, &entry.data))
    }

    fn insert(
        &mut self,
        pos: usize,
        kind: ObjectKind,
        data: Vec<u8>,
        depth: usize,
        delta_bytes: usize,
    ) {
        let len = data.len();
        if len > WORKER_CROSS_CACHE_MAX_BYTES / 2 {
            return;
        }
        if let Some(old) = self.entries.remove(&pos) {
            self.bytes = self.bytes.saturating_sub(old.data.len());
        }
        while (self.bytes + len > WORKER_CROSS_CACHE_MAX_BYTES
            || self.entries.len() >= WORKER_CROSS_CACHE_MAX_ENTRIES)
            && !self.entries.is_empty()
        {
            if let Some((&evict_pos, _)) = self.entries.iter().min_by_key(|(_, v)| v.last_used) {
                if let Some(evicted) = self.entries.remove(&evict_pos) {
                    self.bytes = self.bytes.saturating_sub(evicted.data.len());
                }
            } else {
                break;
            }
        }
        self.clock = self.clock.wrapping_add(1);
        self.bytes += len;
        self.entries.insert(
            pos,
            CrossBase {
                kind,
                data,
                depth,
                delta_bytes,
                last_used: self.clock,
            },
        );
    }
}

enum BaseLookup {
    Resolved {
        kind: ObjectKind,
        data: Vec<u8>,
        depth: usize,
        delta_bytes: usize,
    },
    External,
}

/// Positional read helper using shared `&File` (zero `unsafe`, zero fd cloning).
fn file_read_at(file: &File, buf: &mut [u8], offset: u64) -> io::Result<usize> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::FileExt;
        loop {
            match file.read_at(buf, offset) {
                Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
                result => return result,
            }
        }
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::FileExt;
        loop {
            match file.seek_read(buf, offset) {
                Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
                result => return result,
            }
        }
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = (file, buf, offset);
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "positional reads unavailable",
        ))
    }
}

fn file_read_exact_at(file: &File, mut buf: &mut [u8], mut offset: u64) -> io::Result<()> {
    while !buf.is_empty() {
        let n = file_read_at(file, buf, offset)?;
        if n == 0 {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "unexpected EOF in packfile",
            ));
        }
        buf = &mut buf[n..];
        offset = offset
            .checked_add(n as u64)
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "pack offset overflow"))?;
    }
    Ok(())
}

fn read_be_u32(bytes: &[u8], offset: usize) -> Result<u32, store::Error> {
    let chunk: &[u8; 4] = bytes
        .get(offset..)
        .and_then(|tail| tail.first_chunk())
        .ok_or(store::Error::Malformed("object index word"))?;
    Ok(u32::from_be_bytes(*chunk))
}

fn read_be_u64(bytes: &[u8], offset: usize) -> Result<u64, store::Error> {
    let chunk: &[u8; 8] = bytes
        .get(offset..)
        .and_then(|tail| tail.first_chunk())
        .ok_or(store::Error::Malformed("object index wide word"))?;
    Ok(u64::from_be_bytes(*chunk))
}

fn parse_pack_entry_header(
    input: &mut &[u8],
    offset: u64,
    hash: HashKind,
) -> Result<(PackKind, usize), store::Error> {
    let (&first, mut rest) = input
        .split_first()
        .ok_or(store::Error::Malformed("truncated pack entry header"))?;
    let mut size = u64::from(pack_codec::size_nibble(first));
    let mut shift = 4u32;
    let mut more = pack_codec::varint_continues(first);
    while more {
        let (&next, tail) = rest
            .split_first()
            .ok_or(store::Error::Malformed("truncated pack entry size"))?;
        rest = tail;
        size = pack_codec::append_size_digit(size, next, shift)?;
        shift += 7;
        more = pack_codec::varint_continues(next);
    }
    if size > OBJECT_LIMIT as u64 {
        return Err(store::Error::Limit("pack entry size"));
    }
    let kind = match pack_codec::entry_type(first) {
        1 => PackKind::Object(ObjectKind::Commit),
        2 => PackKind::Object(ObjectKind::Tree),
        3 => PackKind::Object(ObjectKind::Blob),
        4 => PackKind::Object(ObjectKind::Tag),
        6 => {
            let (&mut_first, tail) = rest
                .split_first()
                .ok_or(store::Error::Malformed("truncated OFS_DELTA base"))?;
            rest = tail;
            let mut next = mut_first;
            let mut distance = u64::from(pack_codec::varint_digit(next));
            while pack_codec::varint_continues(next) {
                let (&b, tail) = rest
                    .split_first()
                    .ok_or(store::Error::Malformed("truncated OFS_DELTA base"))?;
                rest = tail;
                next = b;
                distance = pack_codec::append_offset_digit(distance, next)?;
            }
            PackKind::Offset(pack_codec::delta_base(offset, distance)?)
        }
        7 => {
            let width = hash.byte_len();
            let (raw_id, tail) = rest
                .split_at_checked(width)
                .ok_or(store::Error::Malformed("truncated REF_DELTA base"))?;
            rest = tail;
            PackKind::Reference(Oid::from_bytes(hash, raw_id)?)
        }
        _ => return Err(store::Error::Malformed("pack entry kind")),
    };
    *input = rest;
    Ok((kind, size as usize))
}

fn hash_object_bytes(hash: HashKind, kind: ObjectKind, data: &[u8]) -> Result<Oid, store::Error> {
    let header = ObjectHeader {
        kind,
        size: data.len(),
    }
    .encode()?;
    let mut digest = Checksum::new(hash);
    digest.update(&header);
    digest.update(data);
    digest.finish()
}

/// Inflate a complete zlib stream from a contiguous slice into `out`,
/// verifying exact output length and absence of trailing compressed bytes.
fn inflate_slice_into(
    stream: &mut Inflate,
    scratch: &mut [u8],
    input: &[u8],
    size: usize,
    out: &mut Vec<u8>,
) -> Result<(), store::Error> {
    stream.reset(true);
    out.clear();
    if size <= 128 * 1024 {
        out.resize(size + 1, 0);
        let status = stream
            .decompress(input, out, InflateFlush::Finish)
            .map_err(store::Error::Inflate)?;
        let written = stream.total_out() as usize;
        if written > size {
            return Err(store::Error::Limit("inflated object size"));
        }
        if status != Status::StreamEnd {
            return Err(store::Error::Malformed("truncated zlib stream"));
        }
        if stream.total_in() as usize != input.len() {
            return Err(store::Error::Malformed("trailing zlib data"));
        }
        if written != size {
            return Err(store::Error::Malformed("pack entry size"));
        }
        out.truncate(written);
        return Ok(());
    }
    out.try_reserve_exact(size)
        .map_err(|_| store::Error::Limit("inflated object allocation"))?;
    let mut consumed = 0usize;
    let mut total = 0usize;
    loop {
        let before_in = stream.total_in() as usize;
        let before_out = stream.total_out() as usize;
        let room = (size - total + 1).min(scratch.len());
        let status = stream
            .decompress(
                &input[consumed..],
                &mut scratch[..room],
                InflateFlush::NoFlush,
            )
            .map_err(store::Error::Inflate)?;
        let read = stream.total_in() as usize - before_in;
        let written = stream.total_out() as usize - before_out;
        consumed += read;
        if written > size - total {
            return Err(store::Error::Limit("inflated object size"));
        }
        out.extend_from_slice(&scratch[..written]);
        total += written;
        if status == Status::StreamEnd {
            break;
        }
        if read == 0 && written == 0 {
            return Err(store::Error::Malformed("truncated zlib stream"));
        }
    }
    if consumed != input.len() {
        return Err(store::Error::Malformed("trailing zlib data"));
    }
    if total != size {
        return Err(store::Error::Malformed("pack entry size"));
    }
    Ok(())
}

/// Stream-inflate a direct blob straight into `Checksum` with zero payload allocation.
fn stream_inflate_direct_blob(
    stream: &mut Inflate,
    scratch: &mut [u8],
    input: &[u8],
    size: usize,
    oid: Oid,
) -> Result<(), store::Error> {
    let header = ObjectHeader {
        kind: ObjectKind::Blob,
        size,
    }
    .encode()?;
    let mut digest = Checksum::new(oid.kind());
    digest.update(&header);
    stream.reset(true);
    let mut consumed = 0usize;
    let mut total = 0usize;
    loop {
        let before_in = stream.total_in() as usize;
        let before_out = stream.total_out() as usize;
        let room = (size - total + 1).min(scratch.len());
        let status = stream
            .decompress(
                &input[consumed..],
                &mut scratch[..room],
                InflateFlush::NoFlush,
            )
            .map_err(store::Error::Inflate)?;
        let read = stream.total_in() as usize - before_in;
        let written = stream.total_out() as usize - before_out;
        consumed += read;
        if written > size - total {
            return Err(store::Error::Limit("inflated object size"));
        }
        if written > 0 {
            digest.update(&scratch[..written]);
        }
        total += written;
        if status == Status::StreamEnd {
            break;
        }
        if read == 0 && written == 0 {
            return Err(store::Error::Malformed("truncated zlib stream"));
        }
    }
    if consumed != input.len() {
        return Err(store::Error::Malformed("trailing zlib data"));
    }
    if total != size {
        return Err(store::Error::Malformed("pack entry size"));
    }
    if digest.finish()? != oid {
        return Err(store::Error::HashMismatch(oid));
    }
    Ok(())
}

fn read_delta_varint(delta: &mut &[u8]) -> Result<u64, store::Error> {
    let mut value = 0u64;
    let mut shift = 0u32;
    loop {
        let (&b, rest) = delta
            .split_first()
            .ok_or(store::Error::Malformed("truncated delta varint"))?;
        *delta = rest;
        value = pack_codec::append_size_digit(value, b, shift)?;
        if !pack_codec::varint_continues(b) {
            return Ok(value);
        }
        shift += 7;
    }
}

fn read_delta_copy_operand(
    delta: &mut &[u8],
    flags: u8,
    count: u32,
) -> Result<usize, store::Error> {
    let mut value = 0usize;
    for i in 0..count {
        if flags & (1 << i) != 0 {
            let (&b, rest) = delta
                .split_first()
                .ok_or(store::Error::Malformed("truncated delta copy operand"))?;
            *delta = rest;
            value |= usize::from(b) << (i * 8);
        }
    }
    Ok(value)
}

/// Apply a blob delta straight into `Checksum` without allocating the target blob.
/// Returns the verified target blob byte length for streaming work counters.
fn stream_verify_blob_delta(
    base: &[u8],
    mut delta: &[u8],
    oid: Oid,
) -> Result<usize, store::Error> {
    let source = read_delta_varint(&mut delta)?;
    let target = read_delta_varint(&mut delta)?;
    if source != base.len() as u64 {
        return Err(store::Error::Malformed("delta base size"));
    }
    if target > OBJECT_LIMIT as u64 {
        return Err(store::Error::Limit("delta result size"));
    }
    let target = target as usize;
    let header = ObjectHeader {
        kind: ObjectKind::Blob,
        size: target,
    }
    .encode()?;
    let mut digest = Checksum::new(oid.kind());
    digest.update(&header);
    let mut left = target;
    while !delta.is_empty() {
        let (&cmd, rest) = delta
            .split_first()
            .ok_or(store::Error::Malformed("truncated delta instruction"))?;
        delta = rest;
        let slice = if cmd & 0x80 != 0 {
            let offset = read_delta_copy_operand(&mut delta, cmd, 4)?;
            let size = read_delta_copy_operand(&mut delta, cmd >> 4, 3)?;
            let size = if size == 0 { 0x10000 } else { size };
            let (_, tail) = base
                .split_at_checked(offset)
                .ok_or(store::Error::Malformed("delta copy offset"))?;
            tail.get(..size)
                .ok_or(store::Error::Malformed("delta copy length"))?
        } else {
            if cmd == 0 {
                return Err(store::Error::Malformed("reserved delta instruction"));
            }
            let (literal, tail) = delta
                .split_at_checked(usize::from(cmd))
                .ok_or(store::Error::Malformed("truncated delta literal"))?;
            delta = tail;
            literal
        };
        left = left
            .checked_sub(slice.len())
            .ok_or(store::Error::Malformed("delta result length"))?;
        digest.update(slice);
    }
    if left != 0 {
        return Err(store::Error::Malformed("delta result length"));
    }
    if digest.finish()? != oid {
        return Err(store::Error::HashMismatch(oid));
    }
    Ok(target)
}

/// Stream a single huge (> 8 MiB compressed) pack entry straight from `&File`
/// with bounded ~96 KiB RAM when it is a direct blob.
#[allow(clippy::too_many_arguments)]
fn verify_large_pack_entry(
    file: &File,
    pack_idx: usize,
    pos: usize,
    entry: PhysEntry,
    idx: &ParsedPackIdx,
    pack_end: u64,
    hash: HashKind,
    options: FsckOptions,
    shallow: &BTreeSet<Oid>,
    retain_commit: bool,
    loose: &BTreeMap<Oid, Meta>,
    registry: &PackedRegistry,
    stream: &mut Inflate,
    scratch: &mut [u8],
    cross_cache: &mut CrossBaseCache,
    worker: &mut WorkerOutput,
) -> Result<(), store::Error> {
    let raw_len = entry
        .end
        .checked_sub(entry.offset)
        .filter(|&n| n > 0)
        .ok_or(store::Error::Malformed("pack entry range"))?;
    if raw_len > COMPRESSED_LIMIT as u64 {
        return Err(store::Error::Limit("compressed pack entry size"));
    }
    worker.pack_record_reads += 1;

    // Peek entry header (at most 48 bytes).
    let mut hdr_buf = [0u8; 48];
    let hdr_n = raw_len.min(hdr_buf.len() as u64) as usize;
    file_read_exact_at(file, &mut hdr_buf[..hdr_n], entry.offset)?;
    let mut hdr_slice = &hdr_buf[..hdr_n];
    let (kind, size) = parse_pack_entry_header(&mut hdr_slice, entry.offset, hash)?;
    let hdr_len = hdr_n - hdr_slice.len();

    if matches!(kind, PackKind::Object(ObjectKind::Blob)) {
        // Stream compressed bytes in 64 KiB slabs updating CRC32 + inflate + SHA simultaneously!
        let mut crc = crc32fast::Hasher::new();
        crc.update(&hdr_buf[..hdr_len]);
        let obj_header = ObjectHeader {
            kind: ObjectKind::Blob,
            size,
        }
        .encode()?;
        let mut digest = Checksum::new(hash);
        digest.update(&obj_header);
        stream.reset(true);

        let mut io_buf = [0u8; 64 * 1024];
        let mut file_pos = entry.offset + hdr_len as u64;
        let mut remaining_in = raw_len - hdr_len as u64;
        let mut total_out = 0usize;
        let mut finished = false;
        while remaining_in > 0 {
            let chunk_len = remaining_in.min(io_buf.len() as u64) as usize;
            file_read_exact_at(file, &mut io_buf[..chunk_len], file_pos)?;
            crc.update(&io_buf[..chunk_len]);
            file_pos += chunk_len as u64;
            remaining_in -= chunk_len as u64;
            if finished {
                return Err(store::Error::Malformed("trailing zlib data"));
            }
            let mut offset = 0usize;
            while offset < chunk_len {
                let before_in = stream.total_in() as usize;
                let before_out = stream.total_out() as usize;
                let room = (size - total_out + 1).min(scratch.len());
                let status = stream
                    .decompress(
                        &io_buf[offset..chunk_len],
                        &mut scratch[..room],
                        InflateFlush::NoFlush,
                    )
                    .map_err(store::Error::Inflate)?;
                let read = stream.total_in() as usize - before_in;
                let written = stream.total_out() as usize - before_out;
                offset += read;
                if written > size - total_out {
                    return Err(store::Error::Limit("inflated object size"));
                }
                if written > 0 {
                    digest.update(&scratch[..written]);
                }
                total_out += written;
                if status == Status::StreamEnd {
                    finished = true;
                    if offset != chunk_len || remaining_in > 0 {
                        return Err(store::Error::Malformed("trailing zlib data"));
                    }
                    break;
                }
                if read == 0 && written == 0 {
                    return Err(store::Error::Malformed("truncated zlib stream"));
                }
            }
        }
        if !finished {
            return Err(store::Error::Malformed("truncated zlib stream"));
        }
        if total_out != size {
            return Err(store::Error::Malformed("pack entry size"));
        }
        if crc.finalize() != entry.crc {
            return Err(store::Error::Checksum("pack entry"));
        }
        if digest.finish()? != entry.oid {
            return Err(store::Error::HashMismatch(entry.oid));
        }
        worker.streamed_blob_bytes = worker.streamed_blob_bytes.saturating_add(size);
        let slot = idx.base_ordinal + entry.row;
        if registry.slot_bits(slot) & FLAG_DUPLICATE == 0
            && (loose.is_empty() || !loose.contains_key(&entry.oid))
        {
            registry.mark_examined(slot, ObjectKind::Blob, false);
            if options.verbose {
                worker
                    .checked
                    .push(((pack_idx, pos), ObjectKind::Blob.into(), entry.oid.into()));
            }
        }
        return Ok(());
    }

    // Large non-blob or large delta entry: read bounded compressed bytes, verify CRC, resolve.
    let mut raw = vec![0u8; raw_len as usize];
    file_read_exact_at(file, &mut raw, entry.offset)?;
    if crc32fast::hash(&raw) != entry.crc {
        return Err(store::Error::Checksum("pack entry"));
    }
    let compressed = &raw[hdr_len..];
    let mut payload = Vec::new();
    inflate_slice_into(stream, scratch, compressed, size, &mut payload)?;
    let (obj_kind, obj_data) = match kind {
        PackKind::Object(k) => {
            if hash_object_bytes(hash, k, &payload)? != entry.oid {
                return Err(store::Error::HashMismatch(entry.oid));
            }
            (k, payload)
        }
        PackKind::Offset(base_off) => {
            let base_pos = idx
                .find_phys_by_offset(base_off)
                .ok_or(store::Error::Malformed("pack offset outside index"))?;
            match resolve_base_on_demand(
                file,
                idx,
                pack_end,
                hash,
                base_pos,
                &HashMap::new(),
                cross_cache,
                stream,
                scratch,
                &mut worker.pack_record_reads,
            )? {
                BaseLookup::External => {
                    worker.external_deltas.push(pos);
                    return Ok(());
                }
                BaseLookup::Resolved {
                    kind: base_kind,
                    data: base_data,
                    depth,
                    delta_bytes,
                } => {
                    if depth + 1 > DELTA_LIMIT {
                        return Err(store::Error::Limit("delta depth"));
                    }
                    if delta_bytes + payload.len() > DELTA_BUDGET {
                        return Err(store::Error::Limit("delta chain instructions"));
                    }
                    if base_kind == ObjectKind::Blob {
                        let streamed = stream_verify_blob_delta(&base_data, &payload, entry.oid)?;
                        worker.streamed_blob_bytes =
                            worker.streamed_blob_bytes.saturating_add(streamed);
                        let slot = idx.base_ordinal + entry.row;
                        if registry.slot_bits(slot) & FLAG_DUPLICATE == 0
                            && (loose.is_empty() || !loose.contains_key(&entry.oid))
                        {
                            registry.mark_examined(slot, ObjectKind::Blob, false);
                            if options.verbose {
                                worker.checked.push((
                                    (pack_idx, pos),
                                    ObjectKind::Blob.into(),
                                    entry.oid.into(),
                                ));
                            }
                        }
                        return Ok(());
                    }
                    let reconstructed = apply_delta_bounded(&base_data, &payload, OBJECT_LIMIT)?;
                    if hash_object_bytes(hash, base_kind, &reconstructed)? != entry.oid {
                        return Err(store::Error::HashMismatch(entry.oid));
                    }
                    (base_kind, reconstructed)
                }
            }
        }
        PackKind::Reference(base_oid) => {
            let Some(base_row) = idx.find_row(base_oid) else {
                worker.external_deltas.push(pos);
                return Ok(());
            };
            let base_pos = idx
                .find_phys_by_offset(idx.offsets[base_row])
                .ok_or(store::Error::Malformed("pack offset outside index"))?;
            match resolve_base_on_demand(
                file,
                idx,
                pack_end,
                hash,
                base_pos,
                &HashMap::new(),
                cross_cache,
                stream,
                scratch,
                &mut worker.pack_record_reads,
            )? {
                BaseLookup::External => {
                    worker.external_deltas.push(pos);
                    return Ok(());
                }
                BaseLookup::Resolved {
                    kind: base_kind,
                    data: base_data,
                    depth,
                    delta_bytes,
                } => {
                    if depth + 1 > DELTA_LIMIT {
                        return Err(store::Error::Limit("delta depth"));
                    }
                    if delta_bytes + payload.len() > DELTA_BUDGET {
                        return Err(store::Error::Limit("delta chain instructions"));
                    }
                    let reconstructed = apply_delta_bounded(&base_data, &payload, OBJECT_LIMIT)?;
                    if hash_object_bytes(hash, base_kind, &reconstructed)? != entry.oid {
                        return Err(store::Error::HashMismatch(entry.oid));
                    }
                    (base_kind, reconstructed)
                }
            }
        }
    };
    let slot = idx.base_ordinal + entry.row;
    if registry.slot_bits(slot) & FLAG_DUPLICATE == 0
        && (loose.is_empty() || !loose.contains_key(&entry.oid))
    {
        worker.inspect_packed_object(
            (pack_idx, pos),
            slot,
            entry.oid,
            obj_kind,
            &obj_data,
            hash,
            options,
            shallow,
            retain_commit,
            registry,
        );
    }
    Ok(())
}

/// Resolve a delta base that is outside the current chunk (cross-chunk or evicted).
#[allow(clippy::too_many_arguments)]
fn resolve_base_on_demand(
    file: &File,
    idx: &ParsedPackIdx,
    pack_end: u64,
    hash: HashKind,
    start_pos: usize,
    chunk_bases: &HashMap<usize, CachedBase>,
    cross_cache: &mut CrossBaseCache,
    stream: &mut Inflate,
    scratch: &mut [u8],
    pack_record_reads: &mut usize,
) -> Result<BaseLookup, store::Error> {
    let mut visited = HashSet::new();
    let mut chain: Vec<(usize, Oid, Vec<u8>)> = Vec::new();
    let mut delta_bytes = 0usize;
    let mut cur_pos = start_pos;
    let mut raw_buf = Vec::new();

    let (base_kind, mut base_data, mut base_depth, mut base_delta_bytes) = loop {
        if let Some(cached) = chunk_bases.get(&cur_pos) {
            break (
                cached.kind,
                cached.data.clone(),
                cached.depth,
                cached.delta_bytes,
            );
        }
        if let Some((kind, depth, dbytes, data)) = cross_cache.get(cur_pos) {
            break (kind, data.to_vec(), depth, dbytes);
        }
        if !visited.insert(cur_pos) {
            return Err(store::Error::DeltaCycle);
        }
        let entry = idx.entry_at_phys(cur_pos, pack_end)?;
        let raw_len = entry
            .end
            .checked_sub(entry.offset)
            .filter(|&n| n > 0)
            .ok_or(store::Error::Malformed("pack entry range"))?;
        if raw_len > COMPRESSED_LIMIT as u64 {
            return Err(store::Error::Limit("compressed pack entry size"));
        }
        raw_buf.resize(raw_len as usize, 0);
        file_read_exact_at(file, &mut raw_buf, entry.offset)?;
        if crc32fast::hash(&raw_buf) != entry.crc {
            return Err(store::Error::Checksum("pack entry"));
        }
        *pack_record_reads += 1;
        let mut rest = raw_buf.as_slice();
        let (kind, size) = parse_pack_entry_header(&mut rest, entry.offset, hash)?;
        let mut payload = Vec::new();
        inflate_slice_into(stream, scratch, rest, size, &mut payload)?;
        match kind {
            PackKind::Object(obj_kind) => {
                if hash_object_bytes(hash, obj_kind, &payload)? != entry.oid {
                    return Err(store::Error::HashMismatch(entry.oid));
                }
                cross_cache.insert(cur_pos, obj_kind, payload.clone(), 0, 0);
                break (obj_kind, payload, 0, 0);
            }
            PackKind::Offset(base_off) => {
                if chain.len() == DELTA_LIMIT {
                    return Err(store::Error::Limit("delta depth"));
                }
                delta_bytes += payload.len();
                if delta_bytes > DELTA_BUDGET {
                    return Err(store::Error::Limit("delta chain instructions"));
                }
                chain.push((cur_pos, entry.oid, payload));
                cur_pos = idx
                    .find_phys_by_offset(base_off)
                    .ok_or(store::Error::Malformed("pack offset outside index"))?;
            }
            PackKind::Reference(base_oid) => {
                let Some(base_row) = idx.find_row(base_oid) else {
                    return Ok(BaseLookup::External);
                };
                if chain.len() == DELTA_LIMIT {
                    return Err(store::Error::Limit("delta depth"));
                }
                delta_bytes += payload.len();
                if delta_bytes > DELTA_BUDGET {
                    return Err(store::Error::Limit("delta chain instructions"));
                }
                chain.push((cur_pos, entry.oid, payload));
                cur_pos = idx
                    .find_phys_by_offset(idx.offsets[base_row])
                    .ok_or(store::Error::Malformed("pack offset outside index"))?;
            }
        }
    };

    if base_depth + chain.len() > DELTA_LIMIT {
        return Err(store::Error::Limit("delta depth"));
    }
    if base_delta_bytes + delta_bytes > DELTA_BUDGET {
        return Err(store::Error::Limit("delta chain instructions"));
    }
    for (pos, oid, delta) in chain.into_iter().rev() {
        let next = apply_delta_bounded(&base_data, &delta, OBJECT_LIMIT)?;
        if hash_object_bytes(hash, base_kind, &next)? != oid {
            return Err(store::Error::HashMismatch(oid));
        }
        base_depth += 1;
        base_delta_bytes += delta.len();
        base_data = next;
        cross_cache.insert(
            pos,
            base_kind,
            base_data.clone(),
            base_depth,
            base_delta_bytes,
        );
    }

    Ok(BaseLookup::Resolved {
        kind: base_kind,
        data: base_data,
        depth: base_depth,
        delta_bytes: base_delta_bytes,
    })
}

/// Hash the complete packfile bytes `0..pack_end` and validate its trailer and size.
fn verify_pack_file_checksum(
    file: &File,
    pack_end: u64,
    expected: Oid,
    hash: HashKind,
) -> Result<(), store::Error> {
    let mut digest = Checksum::new(hash);
    let mut buf = vec![0u8; 256 * 1024];
    let mut pos = 0u64;
    while pos < pack_end {
        let want = (pack_end - pos).min(buf.len() as u64) as usize;
        let n = file_read_at(file, &mut buf[..want], pos)?;
        if n == 0 {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "unexpected EOF while verifying pack",
            )
            .into());
        }
        digest.update(&buf[..n]);
        pos += n as u64;
    }
    let actual = digest.finish()?;
    let width = hash.byte_len();
    let mut trailer = [0u8; 32];
    file_read_exact_at(file, &mut trailer[..width], pack_end)?;
    if actual != expected || &trailer[..width] != actual.as_bytes() {
        return Err(store::Error::Checksum("pack"));
    }
    if file_read_at(file, &mut [0], pack_end + width as u64)? != 0 {
        return Err(store::Error::Malformed("pack grew during read"));
    }
    Ok(())
}

fn open_and_check_pack_header(
    pack_dir: &Anchor,
    pack_name: &[u8],
    idx: &ParsedPackIdx,
) -> Result<(File, u64), store::Error> {
    let (file, meta) = pack_dir.open_read(pack_name).map_err(store::Error::from)?;
    if meta.len > MAX_STREAM_PACK {
        return Err(store::Error::Limit("pack size"));
    }
    let width = idx.hash.byte_len() as u64;
    let pack_end = meta
        .len
        .checked_sub(width)
        .filter(|&n| n >= PACK_HEADER)
        .ok_or(store::Error::Malformed("pack trailer"))?;
    let mut header = [0u8; PACK_HEADER as usize];
    file_read_exact_at(&file, &mut header, 0)?;
    if !header.starts_with(b"PACK") {
        return Err(store::Error::Malformed("pack signature"));
    }
    if read_be_u32(&header, 4)? != 2 {
        return Err(store::Error::Unsupported("pack format other than v2"));
    }
    let count = read_be_u32(&header, 8)? as usize;
    if count as u64 > pack_end - PACK_HEADER || (count == 0) != (pack_end == PACK_HEADER) {
        return Err(store::Error::Malformed("pack count or bounds"));
    }
    if count != idx.count
        || idx
            .by_offset
            .last()
            .map_or(pack_end != PACK_HEADER, |&row| {
                idx.offsets[row as usize] >= pack_end
            })
    {
        return Err(store::Error::Malformed("pack count or bounds"));
    }
    let mut trailer = [0u8; 32];
    file_read_exact_at(&file, &mut trailer[..width as usize], pack_end)?;
    if idx.pack_hash.as_bytes() != &trailer[..width as usize] {
        return Err(store::Error::Checksum("pack"));
    }
    if file_read_at(&file, &mut [0], meta.len)? != 0 {
        return Err(store::Error::Malformed("pack grew during read"));
    }
    Ok((file, pack_end))
}

fn partition_pack_chunks(
    idx: &ParsedPackIdx,
    pack_end: u64,
    max_workers: usize,
) -> Vec<(usize, usize)> {
    let mut chunks = Vec::new();
    let count = idx.count;
    let max_chunk_objs = if count >= PARALLEL_PACK_MIN_OBJECTS && max_workers > 1 {
        count
            .div_ceil(max_workers * 2)
            .clamp(256, CHUNK_MAX_OBJECTS)
    } else {
        CHUNK_MAX_OBJECTS
    };
    let mut start = 0usize;
    while start < count {
        let start_off = idx.phys_offset(start);
        let first_end = idx.phys_end(start, pack_end);
        if first_end - start_off > CHUNK_MAX_BYTES {
            chunks.push((start, start + 1));
            start += 1;
            continue;
        }
        let mut end = start + 1;
        while end < count && end - start < max_chunk_objs {
            let next_end = idx.phys_end(end, pack_end);
            if next_end - start_off > CHUNK_MAX_BYTES {
                break;
            }
            end += 1;
        }
        chunks.push((start, end));
        start = end;
    }
    chunks
}

#[allow(clippy::too_many_arguments)]
fn verify_pack_parallel(
    pack_idx: usize,
    file: &File,
    pack_end: u64,
    hash: HashKind,
    options: FsckOptions,
    shallow: &BTreeSet<Oid>,
    retain_commit: bool,
    loose: &BTreeMap<Oid, Meta>,
    registry: &PackedRegistry,
) -> Result<Vec<WorkerOutput>, store::Error> {
    let idx = &registry.packs[pack_idx];
    let max_workers = if idx.count >= PARALLEL_PACK_MIN_OBJECTS {
        std::thread::available_parallelism().map_or(1, |n| n.get().min(MAX_PACK_WORKERS))
    } else {
        1
    };
    let chunks = partition_pack_chunks(idx, pack_end, max_workers);
    let workers = if idx.count >= PARALLEL_PACK_MIN_OBJECTS && chunks.len() > 1 {
        max_workers.min(chunks.len())
    } else {
        1
    };

    let next_group = AtomicUsize::new(0);
    let abort = AtomicBool::new(false);
    // Group consecutive chunks so each worker scans contiguous pack ranges,
    // minimizing cross-worker delta base misses while keeping load balance.
    let group_size = if workers > 1 {
        (chunks.len() / (workers * 2)).max(1)
    } else {
        chunks.len().max(1)
    };
    let num_groups = chunks.len().div_ceil(group_size);

    let run_worker = || -> Result<WorkerOutput, store::Error> {
        let mut worker = WorkerOutput::default();
        let mut chunk_buf: Vec<u8> = Vec::new();
        let mut headers: Vec<(PackKind, usize, usize)> = Vec::new();
        let mut local_refcount: Vec<u32> = Vec::new();
        let mut chunk_bases: HashMap<usize, CachedBase> = HashMap::new();
        let mut cross_cache = CrossBaseCache::default();
        let mut stream = Inflate::new(true, 15);
        let mut scratch = vec![0u8; 32 * 1024];
        let mut inflate_buf: Vec<u8> = Vec::new();
        let mut delta_buf: Vec<u8> = Vec::new();

        while !abort.load(Ordering::Relaxed) {
            let g = next_group.fetch_add(1, Ordering::Relaxed);
            if g >= num_groups {
                break;
            }
            let group_start = g * group_size;
            let group_end = (group_start + group_size).min(chunks.len());
            for &(start, end) in &chunks[group_start..group_end] {
                if abort.load(Ordering::Relaxed) {
                    break;
                }
                let chunk_start_off = idx.phys_offset(start);
                let chunk_end_off = idx.phys_end(end - 1, pack_end);
                let chunk_bytes = chunk_end_off - chunk_start_off;

                if chunk_bytes > CHUNK_MAX_BYTES {
                    let entry = idx.entry_at_phys(start, pack_end)?;
                    verify_large_pack_entry(
                        file,
                        pack_idx,
                        start,
                        entry,
                        idx,
                        pack_end,
                        hash,
                        options,
                        shallow,
                        retain_commit,
                        loose,
                        registry,
                        &mut stream,
                        &mut scratch,
                        &mut cross_cache,
                        &mut worker,
                    )?;
                    continue;
                }

                // Single contiguous positional read for the entire chunk slab.
                chunk_buf.resize(chunk_bytes as usize, 0);
                file_read_exact_at(file, &mut chunk_buf, chunk_start_off)?;

                let len = end - start;
                local_refcount.clear();
                local_refcount.resize(len, 0);
                headers.clear();
                headers.reserve(len);

                // Pass 1 (in-memory): parse headers & count intra-chunk base references.
                for i in 0..len {
                    let pos = start + i;
                    let entry_off = idx.phys_offset(pos);
                    let entry_end = idx.phys_end(pos, pack_end);
                    let rel_start = (entry_off - chunk_start_off) as usize;
                    let rel_end = (entry_end - chunk_start_off) as usize;
                    let raw = &chunk_buf[rel_start..rel_end];
                    let mut rest = raw;
                    let (kind, size) = parse_pack_entry_header(&mut rest, entry_off, hash)?;
                    let data_rel = raw.len() - rest.len();
                    match kind {
                        PackKind::Offset(base_off) => {
                            if base_off >= chunk_start_off
                                && base_off < entry_off
                                && let Some(base_pos) = idx.find_phys_by_offset(base_off)
                                && base_pos >= start
                                && base_pos < pos
                            {
                                local_refcount[base_pos - start] =
                                    local_refcount[base_pos - start].saturating_add(1);
                            }
                        }
                        PackKind::Reference(base_oid) => {
                            if let Some(base_row) = idx.find_row(base_oid) {
                                let base_off = idx.offsets[base_row];
                                if base_off >= chunk_start_off
                                    && base_off < entry_off
                                    && let Some(base_pos) = idx.find_phys_by_offset(base_off)
                                    && base_pos >= start
                                    && base_pos < pos
                                {
                                    local_refcount[base_pos - start] =
                                        local_refcount[base_pos - start].saturating_add(1);
                                }
                            }
                        }
                        PackKind::Object(_) => {}
                    }
                    headers.push((kind, size, data_rel));
                }

                // Pass 2 (in-memory): CRC32 + inflate + delta + hash + lock-free object inspection.
                chunk_bases.clear();
                let mut chunk_bases_bytes: usize = 0;

                for i in 0..len {
                    let pos = start + i;
                    let entry = idx.entry_at_phys(pos, pack_end)?;
                    let rel_start = (entry.offset - chunk_start_off) as usize;
                    let rel_end = (entry.end - chunk_start_off) as usize;
                    let raw = &chunk_buf[rel_start..rel_end];
                    if raw.len() > COMPRESSED_LIMIT {
                        return Err(store::Error::Limit("compressed pack entry size"));
                    }
                    if crc32fast::hash(raw) != entry.crc {
                        return Err(store::Error::Checksum("pack entry"));
                    }
                    worker.pack_record_reads += 1;

                    let (kind, size, data_rel) = headers[i];
                    let compressed = &raw[data_rel..];
                    let refcount = local_refcount[i];
                    let slot = idx.base_ordinal + entry.row;
                    let should_inspect = registry.slot_bits(slot) & FLAG_DUPLICATE == 0
                        && (loose.is_empty() || !loose.contains_key(&entry.oid));

                    match kind {
                        PackKind::Object(ObjectKind::Blob) if refcount == 0 => {
                            // Zero-allocation direct blob streaming!
                            stream_inflate_direct_blob(
                                &mut stream,
                                &mut scratch,
                                compressed,
                                size,
                                entry.oid,
                            )?;
                            worker.streamed_blob_bytes =
                                worker.streamed_blob_bytes.saturating_add(size);
                            if should_inspect {
                                registry.mark_examined(slot, ObjectKind::Blob, false);
                                if options.verbose {
                                    worker.checked.push((
                                        (pack_idx, pos),
                                        ObjectKind::Blob.into(),
                                        entry.oid.into(),
                                    ));
                                }
                            }
                        }
                        PackKind::Object(obj_kind) => {
                            inflate_slice_into(
                                &mut stream,
                                &mut scratch,
                                compressed,
                                size,
                                &mut inflate_buf,
                            )?;
                            if hash_object_bytes(hash, obj_kind, &inflate_buf)? != entry.oid {
                                return Err(store::Error::HashMismatch(entry.oid));
                            }
                            if should_inspect {
                                worker.inspect_packed_object(
                                    (pack_idx, pos),
                                    slot,
                                    entry.oid,
                                    obj_kind,
                                    &inflate_buf,
                                    hash,
                                    options,
                                    shallow,
                                    retain_commit,
                                    registry,
                                );
                            }
                            if refcount > 0
                                && inflate_buf.len() <= WORKER_BASE_CACHE_MAX_BYTES / 2
                                && chunk_bases_bytes + inflate_buf.len()
                                    <= WORKER_BASE_CACHE_MAX_BYTES
                            {
                                let data = std::mem::take(&mut inflate_buf);
                                chunk_bases_bytes += data.len();
                                chunk_bases.insert(
                                    pos,
                                    CachedBase {
                                        kind: obj_kind,
                                        data,
                                        remaining: refcount,
                                        depth: 0,
                                        delta_bytes: 0,
                                    },
                                );
                            } else if inflate_buf.capacity() > 1024 * 1024 {
                                inflate_buf = Vec::new();
                            }
                        }
                        PackKind::Offset(base_off) => {
                            inflate_slice_into(
                                &mut stream,
                                &mut scratch,
                                compressed,
                                size,
                                &mut delta_buf,
                            )?;
                            let base_pos = idx
                                .find_phys_by_offset(base_off)
                                .ok_or(store::Error::Malformed("pack offset outside index"))?;
                            verify_delta_in_chunk(
                                file,
                                pack_idx,
                                pos,
                                slot,
                                entry,
                                base_pos,
                                refcount,
                                should_inspect,
                                idx,
                                pack_end,
                                hash,
                                options,
                                shallow,
                                retain_commit,
                                registry,
                                &delta_buf,
                                &mut chunk_bases,
                                &mut chunk_bases_bytes,
                                &mut cross_cache,
                                &mut stream,
                                &mut scratch,
                                &mut worker,
                            )?;
                            if delta_buf.capacity() > 1024 * 1024 {
                                delta_buf = Vec::new();
                            }
                        }
                        PackKind::Reference(base_oid) => {
                            inflate_slice_into(
                                &mut stream,
                                &mut scratch,
                                compressed,
                                size,
                                &mut delta_buf,
                            )?;
                            let Some(base_row) = idx.find_row(base_oid) else {
                                worker.external_deltas.push(pos);
                                continue;
                            };
                            let base_pos = idx
                                .find_phys_by_offset(idx.offsets[base_row])
                                .ok_or(store::Error::Malformed("pack offset outside index"))?;
                            verify_delta_in_chunk(
                                file,
                                pack_idx,
                                pos,
                                slot,
                                entry,
                                base_pos,
                                refcount,
                                should_inspect,
                                idx,
                                pack_end,
                                hash,
                                options,
                                shallow,
                                retain_commit,
                                registry,
                                &delta_buf,
                                &mut chunk_bases,
                                &mut chunk_bases_bytes,
                                &mut cross_cache,
                                &mut stream,
                                &mut scratch,
                                &mut worker,
                            )?;
                            if delta_buf.capacity() > 1024 * 1024 {
                                delta_buf = Vec::new();
                            }
                        }
                    }
                }
            }
        }
        Ok(worker)
    };

    if workers == 1 {
        verify_pack_file_checksum(file, pack_end, idx.pack_hash, hash)?;
        store::count_work(|w| {
            w.pack_verifies += 1;
            w.pack_verify_bytes += pack_end;
        });
        return Ok(vec![run_worker()?]);
    }

    // Overlap whole-pack SHA-1/256 checksum on a dedicated thread alongside workers!
    std::thread::scope(|scope| {
        let abort_ref = &abort;
        let checksum_handle = std::thread::Builder::new()
            .spawn_scoped(scope, move || {
                let res = verify_pack_file_checksum(file, pack_end, idx.pack_hash, hash);
                if res.is_err() {
                    abort_ref.store(true, Ordering::Relaxed);
                }
                res
            })
            .map_err(store::Error::from)?;

        let mut handles = Vec::with_capacity(workers);
        for _ in 0..workers {
            let worker_fn = &run_worker;
            handles.push(
                std::thread::Builder::new()
                    .spawn_scoped(scope, move || {
                        let res = worker_fn();
                        if res.is_err() {
                            abort_ref.store(true, Ordering::Relaxed);
                        }
                        res
                    })
                    .map_err(store::Error::from)?,
            );
        }

        let mut outputs = Vec::with_capacity(workers);
        let mut first_err: Option<store::Error> = None;
        for handle in handles {
            match handle
                .join()
                .map_err(|_| store::Error::Malformed("pack scan worker failed"))?
            {
                Ok(out) => outputs.push(out),
                Err(err) => {
                    if first_err.is_none() {
                        first_err = Some(err);
                    }
                }
            }
        }
        let checksum_res = checksum_handle
            .join()
            .map_err(|_| store::Error::Malformed("pack checksum worker failed"))?;
        checksum_res?;
        if let Some(err) = first_err {
            return Err(err);
        }
        store::count_work(|w| {
            w.pack_verifies += 1;
            w.pack_verify_bytes += pack_end;
        });
        Ok(outputs)
    })
}

#[allow(clippy::too_many_arguments)]
fn verify_delta_in_chunk(
    file: &File,
    pack_idx: usize,
    pos: usize,
    slot: usize,
    entry: PhysEntry,
    base_pos: usize,
    refcount: u32,
    should_inspect: bool,
    idx: &ParsedPackIdx,
    pack_end: u64,
    hash: HashKind,
    options: FsckOptions,
    shallow: &BTreeSet<Oid>,
    retain_commit: bool,
    registry: &PackedRegistry,
    delta_buf: &[u8],
    chunk_bases: &mut HashMap<usize, CachedBase>,
    chunk_bases_bytes: &mut usize,
    cross_cache: &mut CrossBaseCache,
    stream: &mut Inflate,
    scratch: &mut [u8],
    worker: &mut WorkerOutput,
) -> Result<(), store::Error> {
    if let Some(cached) = chunk_bases.get(&base_pos) {
        let base_kind = cached.kind;
        let next_depth = cached.depth + 1;
        let next_delta_bytes = cached.delta_bytes + delta_buf.len();
        if next_depth > DELTA_LIMIT {
            return Err(store::Error::Limit("delta depth"));
        }
        if next_delta_bytes > DELTA_BUDGET {
            return Err(store::Error::Limit("delta chain instructions"));
        }
        if base_kind == ObjectKind::Blob && refcount == 0 {
            // Zero-allocation streaming blob delta verification!
            let streamed = stream_verify_blob_delta(&cached.data, delta_buf, entry.oid)?;
            worker.streamed_blob_bytes = worker.streamed_blob_bytes.saturating_add(streamed);
            if should_inspect {
                registry.mark_examined(slot, ObjectKind::Blob, false);
                if options.verbose {
                    worker.checked.push((
                        (pack_idx, pos),
                        ObjectKind::Blob.into(),
                        entry.oid.into(),
                    ));
                }
            }
        } else {
            let reconstructed = apply_delta_bounded(&cached.data, delta_buf, OBJECT_LIMIT)?;
            if hash_object_bytes(hash, base_kind, &reconstructed)? != entry.oid {
                return Err(store::Error::HashMismatch(entry.oid));
            }
            if should_inspect {
                worker.inspect_packed_object(
                    (pack_idx, pos),
                    slot,
                    entry.oid,
                    base_kind,
                    &reconstructed,
                    hash,
                    options,
                    shallow,
                    retain_commit,
                    registry,
                );
            }
            if refcount > 0
                && reconstructed.len() <= WORKER_BASE_CACHE_MAX_BYTES / 2
                && *chunk_bases_bytes + reconstructed.len() <= WORKER_BASE_CACHE_MAX_BYTES
            {
                *chunk_bases_bytes += reconstructed.len();
                chunk_bases.insert(
                    pos,
                    CachedBase {
                        kind: base_kind,
                        data: reconstructed,
                        remaining: refcount,
                        depth: next_depth,
                        delta_bytes: next_delta_bytes,
                    },
                );
            }
        }
        if let Some(base_entry) = chunk_bases.get_mut(&base_pos) {
            base_entry.remaining = base_entry.remaining.saturating_sub(1);
            if base_entry.remaining == 0
                && let Some(removed) = chunk_bases.remove(&base_pos)
            {
                *chunk_bases_bytes = chunk_bases_bytes.saturating_sub(removed.data.len());
            }
        }
        return Ok(());
    }

    // Slow path: base is outside the current chunk (or exceeded chunk cache budget).
    match resolve_base_on_demand(
        file,
        idx,
        pack_end,
        hash,
        base_pos,
        chunk_bases,
        cross_cache,
        stream,
        scratch,
        &mut worker.pack_record_reads,
    )? {
        BaseLookup::External => {
            worker.external_deltas.push(pos);
            Ok(())
        }
        BaseLookup::Resolved {
            kind: base_kind,
            data: base_data,
            depth,
            delta_bytes,
        } => {
            let next_depth = depth + 1;
            let next_delta_bytes = delta_bytes + delta_buf.len();
            if next_depth > DELTA_LIMIT {
                return Err(store::Error::Limit("delta depth"));
            }
            if next_delta_bytes > DELTA_BUDGET {
                return Err(store::Error::Limit("delta chain instructions"));
            }
            if base_kind == ObjectKind::Blob && refcount == 0 {
                let streamed = stream_verify_blob_delta(&base_data, delta_buf, entry.oid)?;
                worker.streamed_blob_bytes = worker.streamed_blob_bytes.saturating_add(streamed);
                if should_inspect {
                    registry.mark_examined(slot, ObjectKind::Blob, false);
                    if options.verbose {
                        worker.checked.push((
                            (pack_idx, pos),
                            ObjectKind::Blob.into(),
                            entry.oid.into(),
                        ));
                    }
                }
            } else {
                let reconstructed = apply_delta_bounded(&base_data, delta_buf, OBJECT_LIMIT)?;
                if hash_object_bytes(hash, base_kind, &reconstructed)? != entry.oid {
                    return Err(store::Error::HashMismatch(entry.oid));
                }
                if should_inspect {
                    worker.inspect_packed_object(
                        (pack_idx, pos),
                        slot,
                        entry.oid,
                        base_kind,
                        &reconstructed,
                        hash,
                        options,
                        shallow,
                        retain_commit,
                        registry,
                    );
                }
                if refcount > 0
                    && reconstructed.len() <= WORKER_BASE_CACHE_MAX_BYTES / 2
                    && *chunk_bases_bytes + reconstructed.len() <= WORKER_BASE_CACHE_MAX_BYTES
                {
                    *chunk_bases_bytes += reconstructed.len();
                    chunk_bases.insert(
                        pos,
                        CachedBase {
                            kind: base_kind,
                            data: reconstructed,
                            remaining: refcount,
                            depth: next_depth,
                            delta_bytes: next_delta_bytes,
                        },
                    );
                }
            }
            Ok(())
        }
    }
}

/// Verify an exact pack delta record whose chain terminates at an external
/// `REF_DELTA` base outside `idx`, fetching only the external base OID via
/// `reader` so loose shadows or duplicate copies in other packs cannot mask a
/// corrupt delta payload in `file`.
fn resolve_external_pack_entry(
    file: &File,
    idx: &ParsedPackIdx,
    pack_end: u64,
    hash: HashKind,
    start_pos: usize,
    reader: &mut ReadSession<&store::odb::ObjectDatabase>,
) -> Result<Object, store::Error> {
    let mut visited = HashSet::new();
    let mut chain: Vec<(Oid, Vec<u8>)> = Vec::new();
    let mut delta_bytes = 0usize;
    let mut cur_pos = start_pos;
    let mut raw_buf = Vec::new();
    let mut stream = Inflate::new(true, 15);
    let mut scratch = vec![0u8; 32 * 1024];

    let (base_kind, mut data) = loop {
        if !visited.insert(cur_pos) {
            return Err(store::Error::DeltaCycle);
        }
        let entry = idx.entry_at_phys(cur_pos, pack_end)?;
        let raw_len = entry
            .end
            .checked_sub(entry.offset)
            .filter(|&n| n > 0)
            .ok_or(store::Error::Malformed("pack entry range"))?;
        if raw_len > COMPRESSED_LIMIT as u64 {
            return Err(store::Error::Limit("compressed pack entry size"));
        }
        raw_buf.resize(raw_len as usize, 0);
        file_read_exact_at(file, &mut raw_buf, entry.offset)?;
        if crc32fast::hash(&raw_buf) != entry.crc {
            return Err(store::Error::Checksum("pack entry"));
        }
        let mut rest = raw_buf.as_slice();
        let (kind, size) = parse_pack_entry_header(&mut rest, entry.offset, hash)?;
        let mut payload = Vec::new();
        inflate_slice_into(&mut stream, &mut scratch, rest, size, &mut payload)?;
        match kind {
            PackKind::Object(obj_kind) => {
                if hash_object_bytes(hash, obj_kind, &payload)? != entry.oid {
                    return Err(store::Error::HashMismatch(entry.oid));
                }
                break (obj_kind, payload);
            }
            PackKind::Offset(base_off) => {
                if chain.len() == DELTA_LIMIT {
                    return Err(store::Error::Limit("delta depth"));
                }
                delta_bytes += payload.len();
                if delta_bytes > DELTA_BUDGET {
                    return Err(store::Error::Limit("delta chain instructions"));
                }
                chain.push((entry.oid, payload));
                cur_pos = idx
                    .find_phys_by_offset(base_off)
                    .ok_or(store::Error::Malformed("pack offset outside index"))?;
            }
            PackKind::Reference(base_oid) => {
                if chain.len() == DELTA_LIMIT {
                    return Err(store::Error::Limit("delta depth"));
                }
                delta_bytes += payload.len();
                if delta_bytes > DELTA_BUDGET {
                    return Err(store::Error::Limit("delta chain instructions"));
                }
                chain.push((entry.oid, payload));
                if let Some(base_row) = idx.find_row(base_oid) {
                    cur_pos = idx
                        .find_phys_by_offset(idx.offsets[base_row])
                        .ok_or(store::Error::Malformed("pack offset outside index"))?;
                } else {
                    let external_base = reader.read(base_oid)?;
                    if hash_object_bytes(hash, external_base.kind, &external_base.data)? != base_oid
                    {
                        return Err(store::Error::HashMismatch(base_oid));
                    }
                    break (external_base.kind, external_base.data);
                }
            }
        }
    };

    for (expected_oid, delta) in chain.into_iter().rev() {
        data = apply_delta_bounded(&data, &delta, OBJECT_LIMIT)?;
        if hash_object_bytes(hash, base_kind, &data)? != expected_oid {
            return Err(store::Error::HashMismatch(expected_oid));
        }
    }
    Ok(Object {
        kind: base_kind,
        data,
    })
}

fn idx_expected_pack_hash(name: &[u8], hash: HashKind) -> Result<Oid, store::Error> {
    let Some(stem) = name.strip_suffix(b".idx") else {
        return Err(store::Error::Malformed("pack index name"));
    };
    let hex = if let Some(hex) = stem.strip_prefix(b"pack-") {
        hex
    } else if let Some(temporary) = stem.strip_prefix(b".tmp-") {
        let Some(separator) = temporary
            .windows(b"-pack-".len())
            .position(|part| part == b"-pack-")
        else {
            return Err(store::Error::Malformed("pack index name"));
        };
        if separator == 0 || !temporary[..separator].iter().all(u8::is_ascii_digit) {
            return Err(store::Error::Malformed("pack index name"));
        }
        &temporary[separator + b"-pack-".len()..]
    } else {
        return Err(store::Error::Malformed("pack index name"));
    };
    let oid = Oid::from_hex(hex).map_err(|_| store::Error::Malformed("pack index name"))?;
    if oid.kind() == hash {
        Ok(oid)
    } else {
        Err(store::Error::Malformed("pack index name"))
    }
}

/// Output of one loose-object parallel verification worker.
#[derive(Default)]
struct LooseWorkerOutput {
    entries: Vec<(Oid, Result<Object, store::Error>, bool)>,
    streamed_blob_bytes: usize,
    object_reads: usize,
    odb_commit_reads: usize,
    odb_tree_reads: usize,
    odb_blob_reads: usize,
}

// Only successfully parsed, non-blob objects are reloaded. Keep the
// original tree order and shallow cut when reconstructing outgoing links.
fn reload_links(
    reader: &mut ReadSession<&store::odb::ObjectDatabase>,
    id: Oid,
    shallow: &BTreeSet<Oid>,
) -> Result<(Object, Vec<(Oid, ObjectKind)>), Error> {
    let object = reader.read(id)?;
    let mut links = object_links(id.kind(), &object).map_err(boxed)?;
    if object.kind == ObjectKind::Commit && shallow.contains(&id) {
        links.retain(|&(_, kind)| kind != ObjectKind::Commit);
    }
    Ok((object, links))
}

impl Repository {
    pub fn fsck(&self, options: FsckOptions) -> Result<FsckReport, Error> {
        // Git reads this repository setting before its fsck walk. Reject a
        // malformed value instead of reporting a clean object graph.
        self.config_bool("core.filemode")?;
        let storage = Storage::open(self)?;
        let shallow = storage.graph_policy()?;
        let reflogs = options.reflogs && !options.lost_found;
        let mut report = FsckReport::default();
        let mut reader = ReadSession::new(&storage.db);
        let loose = storage.loose()?;
        let verify_packs = !options.connectivity_only && options.full;
        let graph_present = !options.connectivity_only
            && [GRAPH, CHAIN]
                .iter()
                .any(|path| storage.objects.lstat(path).is_ok_and(|meta| meta.is_some()));
        let retain_commits = graph_present && shallow.is_empty();
        let mut inventory_complete = true;
        let mut pack_scan = Scan::default();
        let mut pack_gitmodules = BTreeSet::new();
        let mut pack_commits = DecodedCommits::new();

        // Phase 1: Discover and validate pack indexes and MIDX layers (single catalog open).
        let packs = match reader.fsck_inventory(false, false, |_, _| Ok::<(), Error>(())) {
            Ok(packs) => packs,
            Err(Err(limit_error)) => return Err(limit_error),
            Err(Ok(error)) => {
                let bit = if options.connectivity_only {
                    2
                } else if matches!(error, store::Error::Checksum("object index")) {
                    1
                } else {
                    3
                };
                report.error(bit, error.into());
                inventory_complete = false;
                BTreeMap::new()
            }
        };

        let has_rebuilt_midx_only = reader.rebuilt_indexes().next().is_some();

        // Phase 2: Parallel pack verification & inspection.
        let mut sidecars_checked = false;
        if verify_packs && inventory_complete && !packs.is_empty() {
            if !has_rebuilt_midx_only && cfg!(any(unix, windows)) {
                let pack_names: Vec<Vec<u8>> = packs.keys().cloned().collect();
                // Check `.rev`/`.mtimes` sidecars while the Phase 1 catalog is still warm,
                // then drop `packs` and reset `reader` so Phase 2 never holds two copies of
                // every pack index simultaneously.
                let mut sidecar_errors = Vec::new();
                reader.verify_reverse_indexes(|error| sidecar_errors.push(error));
                reader.verify_mtimes_files(|error| sidecar_errors.push(error));
                drop(packs);
                reader = ReadSession::new(&storage.db);
                match self.fsck_packs_parallel(
                    &storage,
                    &pack_names,
                    options,
                    &shallow,
                    retain_commits,
                    &loose,
                    &mut reader,
                    &mut pack_gitmodules,
                    &mut pack_commits,
                    &mut report,
                ) {
                    Ok(scan) => {
                        pack_scan = scan;
                        for error in sidecar_errors {
                            report.error(1, error.into());
                        }
                        sidecars_checked = true;
                    }
                    Err(Err(fatal)) => return Err(fatal),
                    Err(Ok(error)) => {
                        let bit = if matches!(error, store::Error::Checksum("object index")) {
                            1
                        } else {
                            3
                        };
                        report.error(bit, error.into());
                        inventory_complete = false;
                        pack_scan = Scan::default();
                        pack_gitmodules.clear();
                        pack_commits.clear();
                    }
                }
            } else {
                // MIDX-only (rebuilt in-memory index) fallback uses ODB's inventory verifier.
                let mut pre_scanned = false;
                let mut fallback_report = FsckReport::default();
                match reader.fsck_inventory(true, !options.verbose, |id, object| {
                    let key = ObjectId::from(id);
                    if loose.contains_key(&id) || pack_scan.kind(&key).is_some() {
                        return Ok(());
                    }
                    inspect_object(
                        id,
                        object,
                        storage.hash,
                        options,
                        &shallow,
                        retain_commits,
                        &mut pack_scan,
                        None,
                        &mut pack_gitmodules,
                        &mut pack_commits,
                        &mut fallback_report,
                    )
                }) {
                    Ok(_) => {
                        report.status |= fallback_report.status;
                        report.errors.extend(fallback_report.errors);
                        let mut positions = HashMap::new();
                        for &id in fallback_report
                            .missing_taggers
                            .iter()
                            .chain(fallback_report.tree_modes.iter().map(|(id, _)| id))
                        {
                            for (pack, index) in packs.values().enumerate() {
                                if let Some(offset) = index.offset(id.oid())? {
                                    positions.insert(id, (pack, offset));
                                    break;
                                }
                            }
                        }
                        fallback_report
                            .tree_modes
                            .sort_by_key(|(id, _)| positions.get(id));
                        fallback_report
                            .missing_taggers
                            .sort_by_key(|id| positions.get(id));
                        report
                            .missing_taggers
                            .extend(fallback_report.missing_taggers);
                        report.tree_modes.extend(fallback_report.tree_modes);
                        report.gitmodules.extend(fallback_report.gitmodules);
                        report.checked.extend(fallback_report.checked);
                        pre_scanned = true;
                    }
                    Err(Err(limit_error)) => return Err(limit_error),
                    Err(Ok(error)) => {
                        let bit = if matches!(error, store::Error::Checksum("object index")) {
                            1
                        } else {
                            3
                        };
                        report.error(bit, error.into());
                        inventory_complete = false;
                        pack_scan = Scan::default();
                        pack_gitmodules.clear();
                        pack_commits.clear();
                    }
                }
                if inventory_complete {
                    for (name, index) in &packs {
                        let promisor = if let Some(stem) = name.strip_suffix(b".idx") {
                            storage
                                .objects
                                .lstat(&[b"pack/".as_slice(), stem, b".promisor"].concat())?
                                .is_some()
                        } else {
                            false
                        };
                        if promisor || !pre_scanned {
                            for row in index.rows() {
                                let state = pack_scan.record(row?.0.into())?;
                                state.packed = true;
                                state.promisor |= promisor;
                            }
                        }
                    }
                }
            }
        } else if inventory_complete {
            for (name, index) in &packs {
                let promisor = if let Some(stem) = name.strip_suffix(b".idx") {
                    storage
                        .objects
                        .lstat(&[b"pack/".as_slice(), stem, b".promisor"].concat())?
                        .is_some()
                } else {
                    false
                };
                for row in index.rows() {
                    let state = pack_scan.record(row?.0.into())?;
                    state.packed = true;
                    state.promisor |= promisor;
                }
            }
        }

        if inventory_complete && !options.connectivity_only && !sidecars_checked {
            reader.verify_reverse_indexes(|error| report.error(1, error.into()));
            reader.verify_mtimes_files(|error| report.error(1, error.into()));
        }

        let mut roots = Vec::new();
        let mut named: BTreeMap<Oid, Vec<Vec<u8>>> = BTreeMap::new();
        match storage.fsck_refs() {
            Ok((refs, names, defects)) => {
                roots.extend(refs);
                for (name, id) in names {
                    named.entry(id).or_default().push(name);
                }
                for (name, defect) in defects {
                    match defect {
                        store::refs::RefDefect::BadName => {
                            report.error(8, boxed(RefDefectError { name, source: None }));
                        }
                        // As in C Git, an unreadable value is both a refs
                        // error and an invalid (null) object pointer.
                        store::refs::RefDefect::BadContent(source) => report.error(
                            8 | 2,
                            boxed(RefDefectError {
                                name,
                                source: Some(source.into()),
                            }),
                        ),
                    }
                }
            }
            Err(error) => report.error(8, error),
        }
        storage.index_roots(&storage.git, &mut roots)?;
        // Valid cache-tree nodes must name stored trees. As in C Git, a
        // stored node is a reachability root and a missing one is a refs
        // error without a root of its own.
        for id in self.read_index_raw_anchored(&storage.git)?.cache_tree {
            // Without a complete pack inventory a packed node only looks
            // absent; the walk below reports it if it cannot be read.
            let known = loose.contains_key(&id.oid()) || pack_scan.is_known_packed_or_present(&id);
            if known || !inventory_complete {
                roots.push((id.oid(), Some(ObjectKind::Tree)));
            } else {
                report.error(8, boxed(CacheTreeError(id)));
            }
        }
        if let Err(error) = storage.log_and_linked_roots(&mut roots, reflogs) {
            report.error(8, error);
        }
        if !options.connectivity_only {
            self.fsck_auxiliary(
                &storage,
                &shallow,
                graph_present,
                &pack_commits,
                &mut reader,
                &mut report,
            );
        }
        drop(pack_commits);

        let mut scan = pack_scan;
        let mut absent = BTreeSet::new();
        let mut broken: HashSet<ObjectId> = HashSet::new();
        let mut gitmodules = pack_gitmodules;

        // Defer enqueuing forward references until all physical pack
        // copies have been verified. Most placeholders are now resolved.
        let mut queue = scan.collect_unexamined()?;
        for &(id, kind) in &roots {
            scan.reference(id, kind, Some(&mut queue))?;
        }

        // Phase 3: Parallel loose-object inspection when many loose objects exist.
        let mut loose_verified = false;
        let mut dummy_commits = DecodedCommits::new();
        if !options.connectivity_only && loose.len() >= PARALLEL_LOOSE_MIN_OBJECTS {
            let mut regular_loose = Vec::with_capacity(loose.len());
            for (&id, &meta) in &loose {
                if matches!(meta.kind, Kind::File { .. }) {
                    regular_loose.push((id, meta));
                } else {
                    report.error(1, store_corrupt("non-regular loose object"));
                    // Leave `id` unexamined so the queue loop resolves any packed
                    // fallback or marks it absent identically to the `< 32` path.
                    if !scan.is_examined(&ObjectId::from(id)) {
                        queue.push(id);
                    }
                }
            }
            if !regular_loose.is_empty() {
                let loose_workers = std::thread::available_parallelism()
                    .map_or(1, |n| n.get().min(8).min(regular_loose.len() / 16).max(1));
                let chunk_size = regular_loose.len().div_ceil(loose_workers).max(1);
                let objects_anchor = &storage.objects;
                let worker_results: Vec<LooseWorkerOutput> =
                    std::thread::scope(|scope| -> Result<Vec<LooseWorkerOutput>, Error> {
                        let mut handles = Vec::with_capacity(loose_workers);
                        for slice in regular_loose.chunks(chunk_size) {
                            handles.push(scope.spawn(move || {
                                let before = store::hotpath_counters();
                                let mut out = LooseWorkerOutput {
                                    entries: Vec::with_capacity(slice.len()),
                                    ..Default::default()
                                };
                                for &(id, meta) in slice {
                                    let path = loose_path(id);
                                    let loaded = store::loose::inspect(objects_anchor, &path, id);
                                    let changed = if loaded.is_ok() {
                                        objects_anchor.lstat(&path).ok().flatten() != Some(meta)
                                    } else {
                                        false
                                    };
                                    out.entries.push((id, loaded, changed));
                                }
                                let after = store::hotpath_counters();
                                out.streamed_blob_bytes = after
                                    .streamed_blob_bytes
                                    .saturating_sub(before.streamed_blob_bytes);
                                out.object_reads =
                                    after.object_reads.saturating_sub(before.object_reads);
                                out.odb_commit_reads = after
                                    .odb_commit_reads
                                    .saturating_sub(before.odb_commit_reads);
                                out.odb_tree_reads =
                                    after.odb_tree_reads.saturating_sub(before.odb_tree_reads);
                                out.odb_blob_reads =
                                    after.odb_blob_reads.saturating_sub(before.odb_blob_reads);
                                out
                            }));
                        }
                        let mut results = Vec::with_capacity(handles.len());
                        for handle in handles {
                            results.push(handle.join().map_err(|_| {
                                Error::from(store::Error::Malformed("loose scan worker failed"))
                            })?);
                        }
                        Ok(results)
                    })?;
                for res in worker_results {
                    store::count_work(|w| {
                        w.streamed_blob_bytes = w
                            .streamed_blob_bytes
                            .saturating_add(res.streamed_blob_bytes);
                        w.object_reads = w.object_reads.saturating_add(res.object_reads);
                        w.odb_commit_reads =
                            w.odb_commit_reads.saturating_add(res.odb_commit_reads);
                        w.odb_tree_reads = w.odb_tree_reads.saturating_add(res.odb_tree_reads);
                        w.odb_blob_reads = w.odb_blob_reads.saturating_add(res.odb_blob_reads);
                    });
                    for (id, loaded, changed) in res.entries {
                        let key = ObjectId::from(id);
                        let state = scan.materialize(key)?;
                        if state.examined {
                            continue;
                        }
                        state.examined = true;
                        match loaded {
                            Ok(object) => {
                                inspect_object(
                                    id,
                                    &object,
                                    storage.hash,
                                    options,
                                    &shallow,
                                    false,
                                    &mut scan,
                                    Some(&mut queue),
                                    &mut gitmodules,
                                    &mut dummy_commits,
                                    &mut report,
                                )?;
                                if changed {
                                    report
                                        .error(1, object_error(id, super::changed("loose object")));
                                }
                            }
                            Err(store::Error::MissingObject(_)) => {
                                absent.insert(id);
                            }
                            Err(error) => {
                                if !matches!(error, store::Error::Checksum("object index")) {
                                    report.error(1, object_error(id, error.into()));
                                }
                                broken.insert(key);
                            }
                        }
                    }
                }
            }
            loose_verified = true;
        }

        let mut inventory = if loose_verified {
            None
        } else {
            Some(loose.keys().copied())
        };
        while let Some(id) = queue
            .pop()
            .or_else(|| inventory.as_mut().and_then(Iterator::next))
        {
            let key = ObjectId::from(id);
            if scan.is_examined(&key) {
                continue;
            }
            let state = scan.materialize(key)?;
            if state.examined {
                continue;
            }
            state.examined = true;
            let expected = state.first;
            let is_packed = state.packed;
            let is_referenced = state.referenced;
            if options.connectivity_only
                && expected == Some(ObjectKind::Blob)
                && (loose
                    .get(&id)
                    .is_some_and(|meta| matches!(meta.kind, Kind::File { .. }))
                    || is_packed)
            {
                state.kind = Some(ObjectKind::Blob);
                continue;
            }
            let loaded = if loose
                .get(&id)
                .is_some_and(|meta| matches!(meta.kind, Kind::File { .. }))
            {
                store::loose::inspect(&storage.objects, &loose_path(id), id)
            } else {
                reader.read(id)
            };
            let object = match loaded {
                Ok(object) => object,
                Err(store::Error::MissingObject(_)) => {
                    absent.insert(id);
                    continue;
                }
                Err(error) => {
                    // If the catalog already reported this index checksum,
                    // keep its storage bit and avoid a second diagnostic per ref.
                    if !matches!(error, store::Error::Checksum("object index")) {
                        let bit = if loose.contains_key(&id) || !is_referenced {
                            1
                        } else {
                            3
                        };
                        report.error(bit, object_error(id, error.into()));
                    }
                    broken.insert(key);
                    continue;
                }
            };
            inspect_object(
                id,
                &object,
                storage.hash,
                options,
                &shallow,
                false,
                &mut scan,
                Some(&mut queue),
                &mut gitmodules,
                &mut dummy_commits,
                &mut report,
            )?;
        }
        scan.check_all_kinds(&mut report);
        for id in gitmodules {
            match scan.kind(&ObjectId::from(id)) {
                Some(ObjectKind::Blob) => {
                    if let Ok(object) = reader.read(id) {
                        for problem in super::gitmodules::check_blob(&object.data) {
                            report.gitmodules(ObjectKind::Blob, id, problem);
                        }
                    }
                }
                Some(kind) => report.gitmodules(kind, id, super::gitmodules::non_blob()),
                None => {}
            }
        }
        // Check physical loose copies independently of the object resolver.
        if !options.connectivity_only && !loose_verified {
            for (&id, &meta) in &loose {
                if !matches!(meta.kind, Kind::File { .. }) {
                    report.error(1, store_corrupt("non-regular loose object"));
                } else if !broken.contains(&ObjectId::from(id))
                    && storage.objects.lstat(&loose_path(id))? != Some(meta)
                {
                    report.error(1, object_error(id, super::changed("loose object")));
                }
            }
        }
        // Verify cached peeled IDs independently of connectivity.
        if !options.connectivity_only && report.status & 1 == 0 {
            for reference in self.inner.reference_names_and_ids().unwrap_or_default() {
                if let Some(peeled) = reference.peeled {
                    match reader.peel(reference.oid, None) {
                        Ok((actual, _)) if actual == peeled && actual != reference.oid => {}
                        Ok(_) => report.error(8, store_corrupt("incorrect peeled reference ID")),
                        Err(store::Error::MissingObject(oid)) => report.missing(None, oid),
                        Err(error) => report.error(8, error.into()),
                    }
                }
            }
        }

        // Reachability from the selected roots over the scanned links. As
        // in C Git, a missing object reports one broken link: the first edge
        // that reaches it, and none when it is itself a root.
        // Kind and connectivity checks above already visited every edge.
        // Only traverse them again for missing or reachability-based reports.
        let need_reach = !absent.is_empty() || options.root || options.tags || options.unreachable;
        let mut pending = VecDeque::new();
        if need_reach {
            for &(id, _) in &roots {
                scan.discover(id.into(), &mut pending)?;
            }
        }
        while let Some(key) = pending.pop_front() {
            let (object, links) = reload_links(&mut reader, key.oid(), &shallow)?;
            let kind = object.kind;
            if options.root
                && kind == ObjectKind::Commit
                && !links.iter().any(|&(_, kind)| kind == ObjectKind::Commit)
                && !shallow.contains(&key.oid())
            {
                report.roots.push(key);
            }
            if options.tags
                && kind == ObjectKind::Tag
                && let Some(&(target, target_kind)) = links.first()
            {
                let name = object
                    .data
                    .split(|&b| b == b'\n')
                    .take_while(|line| !line.is_empty())
                    .find_map(|line| line.strip_prefix(b"tag "))
                    .unwrap_or_default()
                    .to_vec();
                report.tagged.push(TaggedObject {
                    kind: target_kind.into(),
                    target: target.into(),
                    name,
                    tag: key,
                });
            }
            for (target, expected) in links {
                let target_key = ObjectId::from(target);
                if !scan.discover(target_key, &mut pending)? || !absent.contains(&target) {
                    continue;
                }
                if scan.is_promisor(&key) {
                    scan.materialize(target_key)?.promised = true;
                } else {
                    report.broken.push(BrokenLink {
                        from: (kind.into(), key),
                        to: (Some(expected.into()), target_key),
                    });
                }
            }
        }
        if options.root || options.tags {
            report.roots.sort_unstable();
            report.tagged.sort_unstable_by_key(|tagged| tagged.tag);
        }
        if options.name_objects {
            report.names = self.object_names(&storage, &scan, reflogs, &mut reader, &shallow)?;
        }
        // As in C Git, only an absent object reachable from the selected
        // roots is missing; one named only by unreachable objects, or
        // promised by a promisor-pack object, is not.
        // A reference naming an absent object is reported against the
        // reference, as C Git's "invalid sha1 pointer".
        for id in absent {
            let key = ObjectId::from(id);
            let Some(state) = scan.objects.get(&key) else {
                continue;
            };
            if !state.reachable || state.promised {
                continue;
            }
            match named.get(&id) {
                Some(names) => {
                    for name in names {
                        report.error(
                            2,
                            boxed(InvalidPointerError {
                                name: name.clone(),
                                id: key,
                            }),
                        );
                    }
                }
                None => report.missing(state.first, id),
            }
        }
        report.missing.sort_unstable_by_key(|&(_, id)| id);
        report.missing.dedup_by_key(|&mut (_, id)| id);
        let dangling = if options.dangling || options.lost_found {
            scan.collect_dangling()?
        } else {
            Vec::new()
        };
        if options.unreachable {
            report.unreachable = scan.collect_unreachable()?;
        }
        if options.lost_found {
            report.lost_found = self.write_lost_found(&storage, &mut reader, &dangling)?;
        }
        if options.dangling && !options.unreachable {
            report.dangling = dangling
                .into_iter()
                .map(|(kind, id)| (kind.into(), id.into()))
                .collect();
        }
        Ok(report)
    }

    #[allow(clippy::too_many_arguments)]
    fn fsck_packs_parallel(
        &self,
        storage: &Storage<'_>,
        pack_names: &[Vec<u8>],
        options: FsckOptions,
        shallow: &BTreeSet<Oid>,
        retain_commits: bool,
        loose: &BTreeMap<Oid, Meta>,
        reader: &mut ReadSession<&store::odb::ObjectDatabase>,
        pack_gitmodules: &mut BTreeSet<Oid>,
        pack_commits: &mut DecodedCommits,
        report: &mut FsckReport,
    ) -> Result<Scan, Result<store::Error, Error>> {
        let pack_dir = storage.objects.sub(b"pack").map_err(Err)?;

        let mut parsed_idxs = Vec::with_capacity(pack_names.len());
        let mut pack_files: Vec<(File, u64)> = Vec::with_capacity(pack_names.len());
        let mut base_ordinal = 0usize;
        let mut index_budget = INDEX_BUDGET;

        for idx_name in pack_names {
            let expected_hash = idx_expected_pack_hash(idx_name, storage.hash).map_err(Ok)?;
            let stem = idx_name
                .strip_suffix(b".idx")
                .ok_or(Ok(store::Error::Malformed("pack index name")))?;
            let promisor = pack_dir
                .lstat(&[stem, b".promisor"].concat())
                .map_err(Err)?
                .is_some();
            let raw = read_index(
                &pack_dir,
                idx_name,
                storage.hash,
                PACK_INDEX_LIMIT.min(index_budget),
            )
            .map_err(Ok)?
            .ok_or(Ok(store::Error::Malformed("missing pack index")))?;
            index_budget = index_budget
                .checked_sub(raw.len())
                .ok_or(Ok(store::Error::Limit("pack index budget")))?;
            let idx =
                ParsedPackIdx::parse(storage.hash, raw, expected_hash, base_ordinal, promisor)
                    .map_err(Ok)?;
            let pack_name = [stem, b".pack"].concat();
            let (file, pack_end) =
                open_and_check_pack_header(&pack_dir, &pack_name, &idx).map_err(Ok)?;
            base_ordinal = base_ordinal
                .checked_add(idx.count)
                .filter(|&n| n <= MAX_OBJECTS)
                .ok_or(Err(store::Error::Limit("fsck object count").into()))?;
            parsed_idxs.push(idx);
            pack_files.push((file, pack_end));
        }

        let registry = PackedRegistry::new(parsed_idxs).map_err(Err)?;

        let mut all_errors: Vec<((usize, usize), Error)> = Vec::new();
        let mut all_tree_modes: Vec<((usize, usize), ObjectId, TreeModeProblem)> = Vec::new();
        let mut all_missing_taggers: Vec<((usize, usize), ObjectId)> = Vec::new();
        let mut all_gitmodules: Vec<(
            (usize, usize),
            crate::ObjectKind,
            ObjectId,
            super::GitmodulesProblem,
        )> = Vec::new();
        let mut all_checked: Vec<((usize, usize), crate::ObjectKind, ObjectId)> = Vec::new();
        let mut all_overflow_refs: Vec<(Oid, Option<ObjectKind>)> = Vec::new();
        let mut all_external: Vec<(usize, usize)> = Vec::new();
        let mut total_record_reads = 0usize;
        let mut total_streamed_bytes = 0usize;

        let mut absorb = |pack_idx: usize, outputs: Vec<WorkerOutput>| {
            for out in outputs {
                report.status |= out.status;
                all_errors.extend(out.errors);
                all_tree_modes.extend(out.tree_modes);
                all_missing_taggers.extend(out.missing_taggers);
                all_gitmodules.extend(out.gitmodules);
                pack_gitmodules.extend(out.gitmodules_oids);
                for (id, commit) in out.commits {
                    pack_commits.insert(id, commit);
                }
                all_checked.extend(out.checked);
                all_overflow_refs.extend(out.overflow_refs);
                for pos in out.external_deltas {
                    all_external.push((pack_idx, pos));
                }
                total_record_reads = total_record_reads.saturating_add(out.pack_record_reads);
                total_streamed_bytes = total_streamed_bytes.saturating_add(out.streamed_blob_bytes);
            }
        };

        let mut small_packs: Vec<usize> = Vec::new();
        for (pack_idx, (file, pack_end)) in pack_files.iter().enumerate() {
            if registry.packs[pack_idx].count < PARALLEL_PACK_MIN_OBJECTS {
                small_packs.push(pack_idx);
                continue;
            }
            let outputs = verify_pack_parallel(
                pack_idx,
                file,
                *pack_end,
                storage.hash,
                options,
                shallow,
                retain_commits,
                loose,
                &registry,
            )
            .map_err(Ok)?;
            absorb(pack_idx, outputs);
        }

        if small_packs.len() >= 2 {
            let small_workers = std::thread::available_parallelism()
                .map_or(1, |n| n.get().min(MAX_PACK_WORKERS).min(small_packs.len()));
            let next_small = AtomicUsize::new(0);
            let small_abort = AtomicBool::new(false);
            let pack_files_ref = &pack_files;
            let small_packs_ref = &small_packs;
            let registry_ref = &registry;
            let results = std::thread::scope(
                |scope| -> Result<Vec<(usize, Vec<WorkerOutput>, u64)>, store::Error> {
                    let mut handles = Vec::with_capacity(small_workers);
                    for _ in 0..small_workers {
                        let next_ref = &next_small;
                        let abort_ref = &small_abort;
                        handles.push(
                            std::thread::Builder::new()
                                .spawn_scoped(scope, move || {
                                    let mut local = Vec::new();
                                    while !abort_ref.load(Ordering::Relaxed) {
                                        let i = next_ref.fetch_add(1, Ordering::Relaxed);
                                        if i >= small_packs_ref.len() {
                                            break;
                                        }
                                        let pack_idx = small_packs_ref[i];
                                        let (ref file, pack_end) = pack_files_ref[pack_idx];
                                        match verify_pack_parallel(
                                            pack_idx,
                                            file,
                                            pack_end,
                                            storage.hash,
                                            options,
                                            shallow,
                                            retain_commits,
                                            loose,
                                            registry_ref,
                                        ) {
                                            Ok(out) => local.push((pack_idx, out, pack_end)),
                                            Err(err) => {
                                                abort_ref.store(true, Ordering::Relaxed);
                                                return Err(err);
                                            }
                                        }
                                    }
                                    Ok::<_, store::Error>(local)
                                })
                                .map_err(store::Error::from)?,
                        );
                    }
                    let mut combined = Vec::new();
                    let mut first_err = None;
                    for handle in handles {
                        match handle
                            .join()
                            .map_err(|_| store::Error::Malformed("small pack worker failed"))?
                        {
                            Ok(part) => combined.extend(part),
                            Err(err) => {
                                if first_err.is_none() {
                                    first_err = Some(err);
                                }
                            }
                        }
                    }
                    if let Some(err) = first_err {
                        return Err(err);
                    }
                    Ok(combined)
                },
            )
            .map_err(Ok)?;
            for (pack_idx, outputs, pack_end) in results {
                store::count_work(|w| {
                    w.pack_verifies += 1;
                    w.pack_verify_bytes += pack_end;
                });
                absorb(pack_idx, outputs);
            }
        } else {
            for pack_idx in small_packs {
                let (ref file, pack_end) = pack_files[pack_idx];
                let outputs = verify_pack_parallel(
                    pack_idx,
                    file,
                    pack_end,
                    storage.hash,
                    options,
                    shallow,
                    retain_commits,
                    loose,
                    &registry,
                )
                .map_err(Ok)?;
                absorb(pack_idx, outputs);
            }
        }

        store::count_work(|w| {
            w.pack_record_reads = w.pack_record_reads.saturating_add(total_record_reads);
            w.streamed_blob_bytes = w.streamed_blob_bytes.saturating_add(total_streamed_bytes);
        });

        // Resolve any rare external REF_DELTA records directly from `pack_files[pack_idx]`
        // (fetching only the external base OID via `reader`) so a loose shadow or healthy
        // duplicate in another pack can never mask a corrupt pack delta record.
        if !all_external.is_empty() {
            all_external.sort_unstable();
            let mut ext_worker = WorkerOutput::default();
            for (pack_idx, pos) in all_external {
                let idx = &registry.packs[pack_idx];
                let entry = idx.entry_at_phys(pos, pack_files[pack_idx].1).map_err(Ok)?;
                let object = resolve_external_pack_entry(
                    &pack_files[pack_idx].0,
                    idx,
                    pack_files[pack_idx].1,
                    storage.hash,
                    pos,
                    reader,
                )
                .map_err(Ok)?;
                let slot = idx.base_ordinal + entry.row;
                let should_inspect = registry.slot_bits(slot) & FLAG_DUPLICATE == 0
                    && (loose.is_empty() || !loose.contains_key(&entry.oid));
                if should_inspect {
                    ext_worker.inspect_packed_object(
                        (pack_idx, pos),
                        slot,
                        entry.oid,
                        object.kind,
                        &object.data,
                        storage.hash,
                        options,
                        shallow,
                        retain_commits,
                        &registry,
                    );
                }
            }
            report.status |= ext_worker.status;
            all_errors.extend(ext_worker.errors);
            all_tree_modes.extend(ext_worker.tree_modes);
            all_missing_taggers.extend(ext_worker.missing_taggers);
            all_gitmodules.extend(ext_worker.gitmodules);
            pack_gitmodules.extend(ext_worker.gitmodules_oids);
            for (id, commit) in ext_worker.commits {
                pack_commits.insert(id, commit);
            }
            all_checked.extend(ext_worker.checked);
            all_overflow_refs.extend(ext_worker.overflow_refs);
        }

        // Emit all diagnostics in deterministic physical pack order.
        all_errors.sort_by_key(|(pos, _)| *pos);
        all_tree_modes.sort_by_key(|(pos, _, _)| *pos);
        all_missing_taggers.sort_by_key(|(pos, _)| *pos);
        all_gitmodules.sort_by_key(|(pos, _, _, _)| *pos);
        all_checked.sort_by_key(|(pos, _, _)| *pos);

        report.errors.extend(all_errors.into_iter().map(|(_, e)| e));
        report
            .tree_modes
            .extend(all_tree_modes.into_iter().map(|(_, id, p)| (id, p)));
        report
            .missing_taggers
            .extend(all_missing_taggers.into_iter().map(|(_, id)| id));
        report
            .gitmodules
            .extend(all_gitmodules.into_iter().map(|(_, k, id, p)| (k, id, p)));
        report
            .checked
            .extend(all_checked.into_iter().map(|(_, k, id)| (k, id)));

        let mut scan = Scan::with_packed(registry);
        for (oid, kind) in all_overflow_refs {
            scan.reference(oid, kind, None).map_err(Err)?;
        }
        Ok(scan)
    }

    /// Verify commit-graph files, the MIDX and every usable bitmap.
    fn fsck_auxiliary(
        &self,
        storage: &Storage<'_>,
        shallow: &BTreeSet<Oid>,
        graph_present: bool,
        commits: &DecodedCommits,
        reader: &mut ReadSession<&store::odb::ObjectDatabase>,
        report: &mut FsckReport,
    ) {
        let (graph_res, bitmap_res) = std::thread::scope(|scope| {
            let objects = &storage.objects;
            let hash = storage.hash;
            let bitmap_handle = scope.spawn(move || store::bitmap::verify_all(objects, hash));
            let graph_res = verify_commit_graph_cached(storage, shallow, commits, reader);
            let bitmap_res = bitmap_handle
                .join()
                .unwrap_or_else(|_| Err(store::Error::Malformed("bitmap verification failed")));
            (graph_res, bitmap_res)
        });
        match graph_res {
            Ok(()) if graph_present => report.auxiliary.push("commit-graph"),
            Ok(()) => {}
            Err(Error::Store(source))
                if matches!(source.as_ref(), store::Error::Checksum("object index")) => {}
            Err(error) => report.error(16, error),
        }
        if storage
            .objects
            .lstat(b"pack/multi-pack-index")
            .is_ok_and(|meta| meta.is_some())
            || storage
                .objects
                .lstat(b"pack/multi-pack-index.d/multi-pack-index-chain")
                .is_ok_and(|meta| meta.is_some())
        {
            report.auxiliary.push("multi-pack-index");
        }
        match bitmap_res {
            Ok(0) => {}
            Ok(_) => report.auxiliary.push("bitmap"),
            // The pack catalog reports index and MIDX checksum failures.
            Err(store::Error::Checksum("object index")) => {}
            Err(error) => report.error(1, boxed(AuxiliaryError("bitmap", error.into()))),
        }
    }

    /// Name reachable objects from refs, reflogs and the index. The first
    /// name wins: roots in that order, then a breadth-first walk where
    /// first parents extend `~<n>`, other parents use `^<n>` and tree
    /// entries append their path.
    fn object_names(
        &self,
        storage: &Storage<'_>,
        scan: &Scan,
        reflogs: bool,
        reader: &mut ReadSession<&store::odb::ObjectDatabase>,
        shallow: &BTreeSet<Oid>,
    ) -> Result<BTreeMap<ObjectId, Vec<u8>>, Error> {
        let mut names: BTreeMap<Oid, Vec<u8>> = BTreeMap::new();
        let mut queue = VecDeque::new();
        let mut name_root = |id: Oid, name: Vec<u8>, queue: &mut VecDeque<Oid>| {
            if !ObjectId::from(id).is_null() && !names.contains_key(&id) {
                names.insert(id, name);
                queue.push_back(id);
            }
        };
        let mut references = self.inner.reference_names_and_ids().unwrap_or_default();
        references.sort_by(|a, b| a.name.cmp(&b.name));
        for reference in references {
            name_root(reference.oid, reference.name.to_vec(), &mut queue);
        }
        if let Some(head) = self.inner.head_id()? {
            name_root(head, b"HEAD".to_vec(), &mut queue);
        }
        if reflogs && storage.stack()?.is_none() {
            for (name, id) in reflog_names(&storage.git, storage.hash)? {
                name_root(id, name, &mut queue);
            }
        }
        let index = self.read_index_raw_anchored(&storage.git)?;
        for entry in index.entries {
            if entry.mode != 0o160000 && !entry.intent_to_add {
                name_root(
                    entry.id.oid(),
                    [b":".as_slice(), &entry.path].concat(),
                    &mut queue,
                );
            }
        }
        // C Git names every stored cache-tree node `:` before the walk.
        for id in index.cache_tree {
            if scan.kind(&id).is_some() {
                name_root(id.oid(), b":".to_vec(), &mut queue);
            }
        }
        while let Some(id) = queue.pop_front() {
            let Some(name) = names.get(&id).cloned() else {
                continue;
            };
            let key = ObjectId::from(id);
            if !scan.is_walkable(&key) {
                continue;
            }
            let mut discover = |target, path| {
                if let std::collections::btree_map::Entry::Vacant(slot) = names.entry(target) {
                    slot.insert(path);
                    queue.push_back(target);
                }
            };
            match scan.kind(&key) {
                Some(ObjectKind::Commit) => {
                    let (_, links) = reload_links(reader, id, shallow)?;
                    let mut parent = 0;
                    for (target, kind) in links {
                        if kind == ObjectKind::Tree {
                            discover(target, [name.as_slice(), b":"].concat());
                        } else {
                            discover(target, parent_name(&name, parent));
                            parent += 1;
                        }
                    }
                }
                Some(ObjectKind::Tree) => {
                    let object = reader.read(id)?;
                    for entry in
                        crate::inspection::decode_tree_entries(&object.data, storage.hash, None)?
                    {
                        if entry.mode == rgit_kernel::tree::TreeMode::Gitlink {
                            continue;
                        }
                        let mut path = [name.as_slice(), entry.name].concat();
                        if entry.mode == rgit_kernel::tree::TreeMode::Tree {
                            path.push(b'/');
                        }
                        discover(entry.oid, path);
                    }
                }
                Some(ObjectKind::Tag) => {
                    for (target, _) in reload_links(reader, id, shallow)?.1 {
                        discover(target, name.clone());
                    }
                }
                _ => {}
            }
        }
        Ok(names
            .into_iter()
            .map(|(id, name)| (id.into(), name))
            .collect())
    }

    /// Write dangling objects under `<git dir>/lost-found/{commit,other}`.
    /// Blobs keep their content; other objects record their object name.
    fn write_lost_found(
        &self,
        storage: &Storage<'_>,
        reader: &mut ReadSession<&store::odb::ObjectDatabase>,
        dangling: &[(ObjectKind, Oid)],
    ) -> Result<Vec<(crate::ObjectKind, ObjectId)>, Error> {
        let mut written = Vec::new();
        if dangling.is_empty() {
            return Ok(written);
        }
        let git = &storage.git;
        if git.mkdir(b"lost-found")? {
            git.sync()?;
        }
        let dir = git.sub(b"lost-found")?;
        for leaf in [b"commit".as_slice(), b"other"] {
            if dir.mkdir(leaf)? {
                dir.sync()?;
            }
        }
        for &(kind, id) in dangling {
            let leaf: &[u8] = if kind == ObjectKind::Commit {
                b"commit"
            } else {
                b"other"
            };
            let hex = ObjectId::from(id).to_string();
            let content = if kind == ObjectKind::Blob {
                reader.read(id)?.data
            } else {
                format!("{hex}\n").into_bytes()
            };
            let path = join(leaf, hex.as_bytes());
            let mut lock = LockFile::acquire_at(&dir, &path)?;
            lock.write_all(&content)?;
            lock.sync_content()?;
            failpoint("fsck.lost-found-before-publish")?;
            lock.publish_replacing_readonly()?;
            written.push((kind.into(), id.into()));
        }
        Ok(written)
    }
}

fn verify_commit_graph_cached(
    storage: &Storage<'_>,
    shallow: &BTreeSet<Oid>,
    commits: &DecodedCommits,
    reader: &mut ReadSession<&store::odb::ObjectDatabase>,
) -> Result<(), Error> {
    if !shallow.is_empty() {
        return Ok(());
    }
    let mut graphs = Vec::new();
    if let Some(raw) = read_optional(&storage.objects, GRAPH, MAX_FILE)? {
        graphs.push(decode_single(storage.hash, &raw)?);
    }
    if let Some(raw) = read_optional(&storage.objects, CHAIN, 128 * MAX_LAYERS)? {
        let ids = parse_chain(storage.hash, &raw)?;
        graphs.push(decode_chain(&storage.objects, storage.hash, &ids)?);
    }
    for graph in graphs {
        for commit in &graph.commits {
            if let Some(Ok(actual)) = commits.get(&ObjectId::from(commit.id)) {
                if actual != commit {
                    return Err(store_corrupt("commit-graph disagrees with commit object"));
                }
                continue;
            }
            let actual = super::commit_graph::decode_commit(commit.id, &reader.read(commit.id)?)?;
            if actual != *commit {
                return Err(store_corrupt("commit-graph disagrees with commit object"));
            }
        }
    }
    Ok(())
}

fn parent_name(name: &[u8], index: usize) -> Vec<u8> {
    if index > 0 {
        return [name, format!("^{}", index + 1).as_bytes()].concat();
    }
    if let Some(tilde) = name.iter().rposition(|&b| b == b'~') {
        let digits = &name[tilde + 1..];
        if !digits.is_empty()
            && digits.iter().all(u8::is_ascii_digit)
            && let Some(n) = std::str::from_utf8(digits)
                .ok()
                .and_then(|text| text.parse::<u64>().ok())
                .and_then(|n| n.checked_add(1))
        {
            return [&name[..tilde], format!("~{n}").as_bytes()].concat();
        }
    }
    if let Some(prefix) = name.strip_suffix(b"^")
        && !prefix.is_empty()
    {
        return [prefix, b"~2"].concat();
    }
    [name, b"^"].concat()
}

/// `<ref>@{<timestamp>}` names for the new value of each files reflog entry.
fn reflog_names(git: &Anchor, hash: HashKind) -> Result<Vec<(Vec<u8>, Oid)>, Error> {
    let mut result = Vec::new();
    if git.lstat(b"logs")?.is_none() {
        return Ok(result);
    }
    let logs = git.sub(b"logs")?;
    let mut pending = vec![Vec::new()];
    while let Some(dir) = pending.pop() {
        let mut children = logs.read_dir(&dir)?;
        children.sort_by(|a, b| a.0.cmp(&b.0));
        for (name, kind) in children {
            if name.ends_with(b".lock") {
                continue;
            }
            let path = join(&dir, &name);
            if kind == Kind::Dir {
                pending.push(path);
                continue;
            }
            let Some(bytes) = store::read_optional(&logs, &path, MAX_METADATA)? else {
                continue;
            };
            let width = hash.byte_len() * 2;
            for line in bytes.split(|&b| b == b'\n').filter(|line| !line.is_empty()) {
                let Some(new) = line.get(width + 1..2 * width + 1) else {
                    continue;
                };
                let Ok(id) = ObjectId::from_hex(new) else {
                    continue;
                };
                let head = line.split(|&b| b == b'\t').next().unwrap_or_default();
                let Some(close) = head.iter().rposition(|&b| b == b'>') else {
                    continue;
                };
                let time = head[close + 1..]
                    .split(|&b| b == b' ')
                    .find(|field| !field.is_empty())
                    .unwrap_or_default();
                result.push(([path.as_slice(), b"@{", time, b"}"].concat(), id.oid()));
            }
        }
    }
    Ok(result)
}

/// A stored reference with an invalid name (no source) or an unreadable
/// value, named with C Git's fsck message IDs.
#[derive(Debug)]
struct RefDefectError {
    name: Vec<u8>,
    source: Option<Error>,
}

impl std::fmt::Display for RefDefectError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let name = crate::BStr::new(&self.name);
        match &self.source {
            None => write!(f, "{name}: badRefName: invalid refname format"),
            Some(source) => write!(f, "{name}: badRefContent: {source}"),
        }
    }
}

impl std::error::Error for RefDefectError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        self.source
            .as_ref()
            .map(|source| source as &(dyn std::error::Error + 'static))
    }
}

#[derive(Debug)]
struct InvalidPointerError {
    name: Vec<u8>,
    id: ObjectId,
}

impl std::fmt::Display for InvalidPointerError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "{}: invalid sha1 pointer {}",
            crate::BStr::new(&self.name),
            self.id
        )
    }
}

impl std::error::Error for InvalidPointerError {}

#[derive(Debug)]
struct CacheTreeError(ObjectId);

impl std::fmt::Display for CacheTreeError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "{}: invalid sha1 pointer in cache-tree of .git/index",
            self.0
        )
    }
}

impl std::error::Error for CacheTreeError {}

#[derive(Debug)]
struct AuxiliaryError(&'static str, Error);

impl std::fmt::Display for AuxiliaryError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}: {}", self.0, self.1)
    }
}

impl std::error::Error for AuxiliaryError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(&self.1)
    }
}

#[derive(Debug)]
struct ObjectError {
    id: ObjectId,
    source: Error,
}

impl std::fmt::Display for ObjectError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "object {}: {}", self.id, self.source)
    }
}

impl std::error::Error for ObjectError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(&self.source)
    }
}

fn object_error(id: Oid, source: Error) -> Error {
    boxed(ObjectError {
        id: id.into(),
        source,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parent_names_follow_first_parent_generations() {
        assert_eq!(parent_name(b"refs/heads/main", 0), b"refs/heads/main^");
        assert_eq!(parent_name(b"refs/heads/main^", 0), b"refs/heads/main~2");
        assert_eq!(parent_name(b"refs/heads/main~2", 0), b"refs/heads/main~3");
        assert_eq!(parent_name(b"refs/heads/main~9", 0), b"refs/heads/main~10");
        assert_eq!(parent_name(b"refs/heads/main", 1), b"refs/heads/main^2");
        assert_eq!(parent_name(b"refs/heads/main^2", 0), b"refs/heads/main^2^");
        assert_eq!(parent_name(b"HEAD@{1700000000}", 0), b"HEAD@{1700000000}^");
    }

    #[test]
    fn forward_references_keep_kind_conflicts_and_schedule_once() -> Result<(), Error> {
        for forward in [true, false] {
            let mut scan = Scan::default();
            let id = ObjectId::Sha1([2; 20]);
            let mut queue = Vec::new();
            if !forward {
                let state = scan.record(id)?;
                state.kind = Some(ObjectKind::Blob);
                state.examined = true;
            }
            for kind in [ObjectKind::Blob, ObjectKind::Tree, ObjectKind::Blob] {
                scan.reference(id.oid(), Some(kind), Some(&mut queue))?;
            }
            assert_eq!(queue.len(), usize::from(forward));
            let state = scan.record(id)?;
            state.kind = Some(ObjectKind::Blob);
            let mut report = FsckReport::default();
            state.check_kind(&mut report);
            assert_eq!((report.status, report.errors.len()), (2, 1));
            assert!(state.referenced);
            assert_eq!(scan.objects.len(), 1);
        }
        Ok(())
    }

    #[test]
    fn full_fsck_streams_loose_and_packed_blobs() -> Result<(), Error> {
        let temp = tempfile::tempdir()?;
        let repo = crate::write::init(temp.path(), &Default::default())?;
        let data = vec![7; 2 * 1024 * 1024];
        let id = repo.write_blob(&data)?;
        for packed in [false, true] {
            if packed {
                let output = std::process::Command::new("git")
                    .current_dir(temp.path())
                    .args(["update-ref", "refs/tags/blob", &id.to_string()])
                    .output()?;
                assert!(output.status.success());
                assert!(
                    std::process::Command::new("git")
                        .current_dir(temp.path())
                        .args(["repack", "-ad"])
                        .status()?
                        .success()
                );
                assert!(
                    !temp
                        .path()
                        .join(".git/objects")
                        .join(String::from_utf8_lossy(&loose_path(id.oid())).as_ref())
                        .exists()
                );
            }
            store::reset_hotpath_counters();
            let report = repo.fsck(FsckOptions {
                strict: true,
                ..Default::default()
            })?;
            assert_eq!(report.status, 0);
            assert_eq!(store::hotpath_counters().streamed_blob_bytes, data.len());
        }
        Ok(())
    }

    fn fanout(trees: usize, width: usize) -> Result<(u64, usize), Error> {
        let mut scan = Scan::default();
        let mut queue = Vec::new();
        let mut report = FsckReport::default();
        let mut tree = Object {
            kind: ObjectKind::Tree,
            data: Vec::new(),
        };
        for i in 0..width {
            tree.data
                .extend_from_slice(format!("100644 row-{i:06}\0").as_bytes());
            tree.data.extend_from_slice(&[42; 20]);
        }
        for i in 0..trees {
            let mut id = [0; 20];
            id[..8].copy_from_slice(&(i as u64 + 1).to_le_bytes());
            inspect_object(
                Oid::Sha1(id),
                &tree,
                HashKind::Sha1,
                FsckOptions {
                    strict: true,
                    ..Default::default()
                },
                &BTreeSet::new(),
                false,
                &mut scan,
                Some(&mut queue),
                &mut BTreeSet::new(),
                &mut DecodedCommits::new(),
                &mut report,
            )?;
        }
        assert_eq!(report.status, 0);
        assert_eq!(scan.objects.len(), trees + 1);
        assert_eq!(queue, [Oid::Sha1([42; 20])]);
        let mut pending = VecDeque::new();
        for id in scan.objects.keys().copied().collect::<Vec<_>>() {
            assert!(scan.discover(id, &mut pending)?);
            assert!(!scan.discover(id, &mut pending)?);
        }
        assert_eq!(pending.len(), trees);
        Ok((scan.references, scan.objects.capacity()))
    }

    #[test]
    fn repeated_tree_rows_scale_work_but_not_registry_storage() -> Result<(), Error> {
        let (small, capacity) = fanout(64, 10)?;
        assert_eq!(small, 640);
        for scale in [2, 4, 10, 100] {
            let (work, slots) = fanout(64, 10 * scale)?;
            assert_eq!(work, small * scale as u64);
            assert_eq!(slots, capacity);
        }
        Ok(())
    }

    #[test]
    #[ignore = "release scale probe, enumerates over 256 million tree entries"]
    fn strict_scan_crosses_former_pack_link_limit() -> Result<(), Error> {
        assert_eq!(fanout(4096, 65536)?.0, 268_435_456);
        Ok(())
    }

    #[test]
    fn packed_registry_lock_free_bits_preserve_conflicts_under_concurrency() -> Result<(), Error> {
        for kind in [
            ObjectKind::Blob,
            ObjectKind::Tree,
            ObjectKind::Commit,
            ObjectKind::Tag,
        ] {
            assert_eq!(decode_kind(encode_kind(kind)), Some(kind));
        }
        assert_eq!(decode_kind(0), None);

        let states: Vec<AtomicU16> = (0..64).map(|_| AtomicU16::new(0)).collect();
        let registry = PackedRegistry {
            packs: Vec::new(),
            lookup_order: Vec::new(),
            states,
            unique_objects: 64,
        };
        assert_eq!(registry.total_unique_objects(), 64);
        std::thread::scope(|scope| {
            for t in 0..4usize {
                let reg = &registry;
                scope.spawn(move || {
                    for slot in 0..64usize {
                        let expected = match (slot + t) % 4 {
                            0 => ObjectKind::Blob,
                            1 => ObjectKind::Tree,
                            2 => ObjectKind::Commit,
                            _ => ObjectKind::Tag,
                        };
                        reg.mark_reference(slot, Some(expected));
                        if t == 0 {
                            reg.mark_examined(slot, ObjectKind::Blob, slot % 2 == 0);
                        }
                    }
                });
            }
        });
        for slot in 0..64usize {
            let bits = registry.slot_bits(slot);
            assert_eq!(decode_kind(bits & KIND_MASK), Some(ObjectKind::Blob));
            assert_ne!(bits & FLAG_REFERENCED, 0);
            assert_ne!(bits & FLAG_EXAMINED, 0);
            assert_eq!(bits & FLAG_WALKABLE != 0, slot % 2 == 0);
            let mut report = FsckReport::default();
            let expected = ((bits & EXPECTED_MASK) >> EXPECTED_SHIFT) as u8;
            report_kind_conflicts(ObjectKind::Blob, expected, &mut report);
            // All 4 threads referenced each slot with 4 distinct kinds -> 3 conflicts vs Blob.
            assert_eq!(report.status, 2);
            assert_eq!(report.errors.len(), 3);
        }
        Ok(())
    }

    #[test]
    fn partition_pack_chunks_splits_medium_packs_for_parallel_workers() {
        for count in [512usize, 1_280, 4_096] {
            let offsets: Vec<u64> = (0..count).map(|i| PACK_HEADER + (i as u64) * 32).collect();
            let by_offset: Vec<u32> = (0..count as u32).collect();
            let idx = ParsedPackIdx {
                hash: HashKind::Sha1,
                raw: Vec::new(),
                oids_start: 0,
                crc_start: 0,
                count,
                base_ordinal: 0,
                offsets,
                by_offset,
                pack_hash: Oid::Sha1([0; 20]),
                promisor: false,
            };
            let pack_end = PACK_HEADER + (count as u64) * 32;
            let chunks = partition_pack_chunks(&idx, pack_end, 4);
            assert!(
                chunks.len() >= 2,
                "count={count} should split across workers, got {} chunk(s)",
                chunks.len()
            );
            assert_eq!(chunks.first().map(|c| c.0), Some(0));
            assert_eq!(chunks.last().map(|c| c.1), Some(count));
            for pair in chunks.windows(2) {
                assert_eq!(pair[0].1, pair[1].0);
            }
        }
    }

    #[test]
    fn external_ref_delta_corruption_is_not_masked_by_loose_shadow() -> Result<(), Error> {
        use std::io::Write;
        let temp = tempfile::tempdir()?;
        let repo = crate::write::init(temp.path(), &Default::default())?;
        let base_id = repo.write_blob(b"base-payload-bytes\n")?;
        // Write a healthy loose copy of `target_id` to try to mask the corrupt pack delta.
        let target_id = repo.write_blob(b"target-payload-bytes\n")?;

        // Build a pack containing ONLY an external REF_DELTA claiming to reconstruct `target_id`
        // from `base_id`, but whose delta instructions actually produce wrong bytes (`"corrupt"`).
        // Give the pack a valid pack SHA-1 checksum and valid `.idx` CRC32 so only delta
        // reconstruction + object hash verification can catch the corruption!
        let bad_delta = [
            b"base-payload-bytes\n".len() as u8, // source len = 19
            7u8,                                 // target len = 7
            7u8,                                 // insert 7 literal bytes
            b'c',
            b'o',
            b'r',
            b'r',
            b'u',
            b'p',
            b't',
        ];
        let mut record = vec![0x70 | (bad_delta.len() as u8)]; // type 7 (REF_DELTA), size 10
        record.extend_from_slice(base_id.as_bytes());
        crate::write::object::compress_at(&mut record, &[], &bad_delta, 1)?;

        let pack_dir = temp.path().join(".git/objects/pack");
        std::fs::create_dir_all(&pack_dir)?;
        let mut raw_pack = Vec::new();
        let mut stream = store::pack::PackStream::start(&mut raw_pack, HashKind::Sha1, 1)?;
        stream.write_all(&record)?;
        let pack_hash = stream.finish()?;
        let mut entries = BTreeMap::new();
        entries.insert(target_id.oid(), (PACK_HEADER, crc32fast::hash(&record)));
        let idx_bytes = store::pack::transfer::encode_index(pack_hash, &entries)?;
        let stem = format!("pack-{}", ObjectId::from(pack_hash));
        std::fs::write(pack_dir.join(format!("{stem}.pack")), raw_pack)?;
        std::fs::write(pack_dir.join(format!("{stem}.idx")), idx_bytes)?;

        let report = repo.fsck(FsckOptions {
            strict: true,
            ..Default::default()
        })?;
        assert_ne!(
            report.status & 1,
            0,
            "corrupt external REF_DELTA must not be masked by a healthy loose copy: {:?}",
            report.errors
        );
        Ok(())
    }
}
