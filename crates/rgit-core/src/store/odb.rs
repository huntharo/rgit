//! Bounded object reads and tag/commit peeling.
use std::{
    collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque},
    fs::File,
    sync::Arc,
};

use crate::fsx::{Anchor, Kind};

mod header_scan;
mod id_scan;
mod pack_batches;

use super::{
    Error, HashKind, ObjectKind, Oid, Repository, alternates, loose,
    midx::{Midx, PointMidx, idx_oid, valid_idx, valid_midx_idx},
    oid_from_hex,
    pack::{self, CompressedRecord, Entry, Index, Pack},
    read_optional,
};

/// Maximum uncompressed byte size for structured metadata objects (`Commit`,
/// `Tree`, `Tag`) and delta instruction streams (64 MiB). Keeping structured
/// objects strictly capped prevents malicious oversized metadata from OOMing
/// parsers while blobs up to `BLOB_OBJECT_LIMIT` remain supported.
pub(super) const OBJECT_LIMIT: usize = 64 * 1024 * 1024;
/// Maximum uncompressed byte size for `Blob` objects (256 MiB — accommodates
/// GitHub's 100 MiB blob cap and large historical fixtures while keeping
/// `MAX_PACK_OBJECTS * BLOB_OBJECT_LIMIT` well inside `u64`).
pub(super) const BLOB_OBJECT_LIMIT: usize = 256 * 1024 * 1024;

/// Kind-aware uncompressed object size ceiling.
#[inline]
pub(super) const fn object_limit_for_kind(kind: ObjectKind) -> usize {
    match kind {
        ObjectKind::Blob => BLOB_OBJECT_LIMIT,
        ObjectKind::Commit | ObjectKind::Tree | ObjectKind::Tag => OBJECT_LIMIT,
    }
}

/// Effective uncompressed object size limit combining a kind's structural
/// ceiling with an optional tighter caller cap.
#[inline]
pub(super) const fn limit_for_kind(kind: ObjectKind, caller_limit: Option<usize>) -> usize {
    let kind_limit = object_limit_for_kind(kind);
    match caller_limit {
        Some(cap) if cap < kind_limit => cap,
        _ => kind_limit,
    }
}

/// Coordinates of a streaming-verified packed non-delta `Blob` record that can
/// be copied directly from its source packfile in bounded chunks without full
/// compressed or uncompressed buffering.
#[derive(Clone, Copy, Debug)]
pub(crate) struct VerifiedRawBase {
    pub(crate) slot: usize,
    pub(crate) pack_hash: Oid,
    pub(crate) record_offset: u64,
    pub(crate) data_offset: u64,
    pub(crate) comp_len: u32,
    pub(crate) raw_len: u32,
    pub(crate) expected_crc: u32,
}
// The largest supported MIDX has a SHA-256 OID, pack/offset pair,
// large offset and reverse row per object, plus names and chunk tables.
pub(crate) const PACK_INDEX_LIMIT: usize = pack::MAX_PACK_OBJECTS * (32 + 8 + 8 + 4) + 1024 * 1024;
const INDEX_BUDGET: usize = 2048 * 1024 * 1024;
const DELTA_BUDGET: usize = 64 * 1024 * 1024;
/// Maximum number of packs in one object store. Partial clones routinely
/// accumulate hundreds to thousands of small promisor packs; open file
/// descriptors stay independently capped by `OPEN_PACK_LIMIT`.
pub(crate) const PACK_LIMIT: usize = 4_096;
/// Maximum concurrently open `.pack` or `PointIndex` handles per catalog.
const OPEN_PACK_LIMIT: usize = 96;
const INDEX_POINT_THRESHOLD: u64 = 64 * 1024;
const MIDX_POINT_THRESHOLD: u64 = 1024 * 1024;
enum CopyChecks<'a, E> {
    Inventory,
    Outgoing(&'a mut dyn FnMut(Oid, &Object) -> Result<(), E>),
    Quarantine(&'a dyn Fn() -> Result<(), E>),
}

fn auto_abbrev_digits(count: usize) -> usize {
    (usize::BITS - count.leading_zeros()).div_ceil(2).max(7) as usize
}
const PACK_CATALOG_RELOADS: usize = 2;
pub(super) const DELTA_LIMIT: usize = 512;
const PEEL_LIMIT: usize = 64;
const DELTA_CACHE_MAX_BYTES: usize = 16 * 1024 * 1024;
const DELTA_CACHE_MAX_ENTRIES: usize = 256;
const LONG_WALK_DELTA_CACHE_MAX_BYTES: usize = 32 * 1024 * 1024;
const LONG_WALK_DELTA_CACHE_MAX_ENTRIES: usize = 65_536;
const LONG_WALK_INDEX_PROMOTE_BUDGET: usize = 512 * 1024 * 1024;
const SHARED_BASE_MIN: usize = 256 * 1024;
// Leave room for neighboring roots even after one oversized object.
const SHARED_BASE_MAX: usize = DELTA_CACHE_MAX_BYTES * 3 / 4;
const HEADER_CACHE_MAX_ENTRIES: usize = 32_768;
/// Record reuse checks a selection record by record, instead of verifying
/// whole packs, when the packs hold at least this many times more objects.
const SPARSE_REUSE_RATIO: usize = 8;
const PACK_BLOOM_MAX_BYTES: usize = 256 * 1024;
const PACK_BLOOM_MAX_ITEMS: usize = 524_288;
const LOOSE_SHARD_BLOOM_MAX_BYTES: usize = 16 * 1024;
const LOOSE_SHARD_BLOOM_MAX_ENTRIES: usize = 8_192;

/// Deterministic work counters for sliding pack windows, delta-base LRU cache,
/// and negative-lookup Bloom filters (PWR-772). Kept separate from
/// `RGIT_TEST_COUNT_IO` / `rgit-test-io` so `fsx` operation logs stay untouched.
#[doc(hidden)]
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct OdbPerfCounters {
    pub parallel_header_chunks: usize,
    pub direct_header_bytes: usize,
    pub point_index_bytes: usize,
    pub point_resident_bytes: usize,
    pub pack_file_reads: usize,
    pub pack_window_bytes: usize,
    pub pack_window_fills: usize,
    pub pack_window_hits: usize,
    pub delta_cache_hits: usize,
    pub delta_cache_misses: usize,
    pub delta_cache_evictions: usize,
    pub delta_applies: usize,
    pub pack_bloom_skips: usize,
    pub pack_idx_searches: usize,
    pub point_crc_reads: usize,
    pub loose_bloom_skips: usize,
    pub loose_probes: usize,
    pub loose_shard_scans: usize,
    /// Index rows decoded in physical pack order.
    pub pack_index_rows: usize,
    /// Commits decoded sequentially from a pack run without `.idx` lookup.
    pub commit_run_hits: usize,
}

std::thread_local! {
    static ODB_PERF_COUNTERS: std::cell::Cell<OdbPerfCounters> =
        const { std::cell::Cell::new(OdbPerfCounters {
            parallel_header_chunks: 0,
            direct_header_bytes: 0,
            point_index_bytes: 0,
            point_resident_bytes: 0,
            pack_file_reads: 0,
            pack_window_bytes: 0,
            pack_window_fills: 0,
            pack_window_hits: 0,
            delta_cache_hits: 0,
            delta_cache_misses: 0,
            delta_cache_evictions: 0,
            delta_applies: 0,
            pack_bloom_skips: 0,
            pack_idx_searches: 0,
            point_crc_reads: 0,
            loose_bloom_skips: 0,
            loose_probes: 0,
            loose_shard_scans: 0,
            pack_index_rows: 0,
            commit_run_hits: 0,
        }) };
}

#[doc(hidden)]
pub fn reset_odb_perf_counters() {
    ODB_PERF_COUNTERS.set(OdbPerfCounters::default());
}

#[doc(hidden)]
pub fn odb_perf_counters() -> OdbPerfCounters {
    ODB_PERF_COUNTERS.get()
}

pub(super) fn count_bytes(update: impl FnOnce(&mut OdbPerfCounters)) {
    let mut perf = odb_perf_counters();
    update(&mut perf);
    ODB_PERF_COUNTERS.set(perf);
}

pub(super) fn bump_pack_file_read() {
    ODB_PERF_COUNTERS.with(|c| {
        let mut v = c.get();
        v.pack_file_reads = v.pack_file_reads.saturating_add(1);
        c.set(v);
    });
}

pub(super) fn bump_pack_window_fill(bytes: usize) {
    ODB_PERF_COUNTERS.with(|c| {
        let mut v = c.get();
        v.pack_window_bytes = v.pack_window_bytes.saturating_add(bytes);
        v.pack_window_fills = v.pack_window_fills.saturating_add(1);
        c.set(v);
    });
}

/// Add a scan worker's thread-local counts to the calling thread's.
pub(crate) fn add_scan_perf(counters: &OdbPerfCounters) {
    // Name every field, so that a new counter cannot be left out.
    let &OdbPerfCounters {
        parallel_header_chunks,
        direct_header_bytes,
        point_index_bytes,
        point_resident_bytes,
        pack_file_reads,
        pack_window_bytes,
        pack_window_fills,
        pack_window_hits,
        delta_cache_hits,
        delta_cache_misses,
        delta_cache_evictions,
        delta_applies,
        pack_bloom_skips,
        pack_idx_searches,
        point_crc_reads,
        loose_bloom_skips,
        loose_probes,
        loose_shard_scans,
        pack_index_rows,
        commit_run_hits,
    } = counters;
    let mut total = odb_perf_counters();
    total.parallel_header_chunks += parallel_header_chunks;
    total.direct_header_bytes += direct_header_bytes;
    total.point_index_bytes += point_index_bytes;
    total.point_resident_bytes += point_resident_bytes;
    total.pack_file_reads += pack_file_reads;
    total.pack_window_bytes += pack_window_bytes;
    total.pack_window_fills += pack_window_fills;
    total.pack_window_hits += pack_window_hits;
    total.delta_cache_hits += delta_cache_hits;
    total.delta_cache_misses += delta_cache_misses;
    total.delta_cache_evictions += delta_cache_evictions;
    total.delta_applies += delta_applies;
    total.pack_bloom_skips += pack_bloom_skips;
    total.pack_idx_searches += pack_idx_searches;
    total.point_crc_reads += point_crc_reads;
    total.loose_bloom_skips += loose_bloom_skips;
    total.loose_probes += loose_probes;
    total.loose_shard_scans += loose_shard_scans;
    total.pack_index_rows += pack_index_rows;
    total.commit_run_hits += commit_run_hits;
    ODB_PERF_COUNTERS.set(total);
}

fn bump_commit_run_hit() {
    ODB_PERF_COUNTERS.with(|c| {
        let mut v = c.get();
        v.commit_run_hits = v.commit_run_hits.saturating_add(1);
        c.set(v);
    });
}

pub(super) fn bump_point_crc_read() {
    let mut work = odb_perf_counters();
    work.point_crc_reads += 1;
    ODB_PERF_COUNTERS.set(work);
}

pub(super) fn bump_pack_index_row() {
    ODB_PERF_COUNTERS.with(|c| {
        let mut v = c.get();
        v.pack_index_rows = v.pack_index_rows.saturating_add(1);
        c.set(v);
    });
}

pub(super) fn bump_pack_window_hit() {
    ODB_PERF_COUNTERS.with(|c| {
        let mut v = c.get();
        v.pack_window_hits = v.pack_window_hits.saturating_add(1);
        c.set(v);
    });
}

fn bump_delta_cache_hit() {
    ODB_PERF_COUNTERS.with(|c| {
        let mut v = c.get();
        v.delta_cache_hits = v.delta_cache_hits.saturating_add(1);
        c.set(v);
    });
}

fn bump_delta_cache_miss() {
    ODB_PERF_COUNTERS.with(|c| {
        let mut v = c.get();
        v.delta_cache_misses = v.delta_cache_misses.saturating_add(1);
        c.set(v);
    });
}

fn bump_delta_cache_eviction() {
    ODB_PERF_COUNTERS.with(|c| {
        let mut v = c.get();
        v.delta_cache_evictions = v.delta_cache_evictions.saturating_add(1);
        c.set(v);
    });
}

fn bump_delta_apply() {
    ODB_PERF_COUNTERS.with(|c| {
        let mut v = c.get();
        v.delta_applies = v.delta_applies.saturating_add(1);
        c.set(v);
    });
}

fn bump_pack_bloom_skip() {
    ODB_PERF_COUNTERS.with(|c| {
        let mut v = c.get();
        v.pack_bloom_skips = v.pack_bloom_skips.saturating_add(1);
        c.set(v);
    });
}

fn bump_pack_idx_search() {
    ODB_PERF_COUNTERS.with(|c| {
        let mut v = c.get();
        v.pack_idx_searches = v.pack_idx_searches.saturating_add(1);
        c.set(v);
    });
}

fn bump_loose_bloom_skip() {
    ODB_PERF_COUNTERS.with(|c| {
        let mut v = c.get();
        v.loose_bloom_skips = v.loose_bloom_skips.saturating_add(1);
        c.set(v);
    });
}

pub(crate) fn bump_loose_probe() {
    ODB_PERF_COUNTERS.with(|c| {
        let mut v = c.get();
        v.loose_probes = v.loose_probes.saturating_add(1);
        c.set(v);
    });
}

fn bump_loose_shard_scan() {
    ODB_PERF_COUNTERS.with(|c| {
        let mut v = c.get();
        v.loose_shard_scans = v.loose_shard_scans.saturating_add(1);
        c.set(v);
    });
}

/// Compact 2-probe L1 negative-lookup Bloom filter over raw Git OID bytes.
/// Uses bytes `[1..9]` directly (cryptographic hashes need no re-hashing, and
/// skipping byte `0` keeps probes independent of the 256-way fanout shard).
///
/// Safety invariant: `may_contain(oid) == false` guarantees 0% false negatives;
/// `true` is always verified against the exact index or filesystem.
struct OidBloom {
    words: Vec<u64>,
    mask: usize,
}

impl OidBloom {
    fn empty() -> Self {
        Self {
            words: Vec::new(),
            mask: 0,
        }
    }

    fn is_empty(&self) -> bool {
        self.words.is_empty()
    }

    fn with_capacity(items: usize, max_bytes: usize) -> Self {
        if items == 0 {
            return Self::empty();
        }
        let max_bits = max_bytes.saturating_mul(8).max(64);
        let max_pow2 = if max_bits.is_power_of_two() {
            max_bits
        } else {
            (max_bits.next_power_of_two() >> 1).max(64)
        };
        let target_bits = items.saturating_mul(10).clamp(64, max_pow2);
        let bits = target_bits.next_power_of_two().min(max_pow2).max(64);
        Self {
            words: vec![0u64; bits / 64],
            mask: bits - 1,
        }
    }

    fn from_pack_index(index: &Index, hash: HashKind) -> Option<Self> {
        let count = index.object_count();
        if count == 0 || count > PACK_BLOOM_MAX_ITEMS {
            return None;
        }
        let mut bloom = Self::with_capacity(count, PACK_BLOOM_MAX_BYTES);
        if bloom.is_empty() {
            return None;
        }
        let width = hash.byte_len();
        for oid_bytes in index.raw_oids().chunks_exact(width) {
            bloom.insert_bytes(oid_bytes);
        }
        Some(bloom)
    }

    #[inline]
    fn probes(&self, oid_bytes: &[u8]) -> (usize, usize) {
        let h1 =
            u32::from_le_bytes([oid_bytes[1], oid_bytes[2], oid_bytes[3], oid_bytes[4]]) as usize;
        let h2 =
            u32::from_le_bytes([oid_bytes[5], oid_bytes[6], oid_bytes[7], oid_bytes[8]]) as usize;
        (h1 & self.mask, h2 & self.mask)
    }

    #[inline]
    fn insert_bytes(&mut self, oid_bytes: &[u8]) {
        if self.words.is_empty() || oid_bytes.len() < 9 {
            return;
        }
        let (b1, b2) = self.probes(oid_bytes);
        self.words[b1 >> 6] |= 1u64 << (b1 & 63);
        self.words[b2 >> 6] |= 1u64 << (b2 & 63);
    }

    #[inline]
    fn may_contain(&self, oid: Oid) -> bool {
        if self.words.is_empty() {
            return false;
        }
        let bytes = oid.as_bytes();
        let (b1, b2) = self.probes(bytes);
        (self.words[b1 >> 6] & (1u64 << (b1 & 63))) != 0
            && (self.words[b2 >> 6] & (1u64 << (b2 & 63))) != 0
    }
}

enum ShardFilter {
    Unscanned,
    Bloom(OidBloom),
    Bypass,
}

/// Per-shard negative-lookup Bloom filters for `objects/<xx>` directories.
/// Populated lazily on the first loose miss in an existing shard so subsequent
/// packed reads in that shard avoid `ENOENT` `openat` syscalls.
pub(crate) struct LooseShardBloomCache {
    shards: Box<[ShardFilter]>,
}

impl LooseShardBloomCache {
    pub(crate) fn new() -> Self {
        let shards = (0..256)
            .map(|_| ShardFilter::Unscanned)
            .collect::<Vec<_>>()
            .into_boxed_slice();
        Self { shards }
    }

    pub(crate) fn may_contain(&self, oid: Oid) -> bool {
        let first = usize::from(oid.as_bytes()[0]);
        match &self.shards[first] {
            ShardFilter::Unscanned | ShardFilter::Bypass => true,
            ShardFilter::Bloom(bloom) => {
                if bloom.may_contain(oid) {
                    true
                } else {
                    bump_loose_bloom_skip();
                    false
                }
            }
        }
    }

    pub(crate) fn populate_on_miss(&mut self, objects: &Anchor, oid: Oid) {
        let first_byte = oid.as_bytes()[0];
        let first = usize::from(first_byte);
        if !matches!(self.shards[first], ShardFilter::Unscanned) {
            return;
        }
        bump_loose_shard_scan();
        let fanout = rgit_kernel::oid::hex_byte(first_byte);
        let Ok(entries) = objects.read_dir_types(&fanout) else {
            self.shards[first] = ShardFilter::Bypass;
            return;
        };
        if entries.len() > LOOSE_SHARD_BLOOM_MAX_ENTRIES {
            self.shards[first] = ShardFilter::Bypass;
            return;
        }
        let hex_len = oid.kind().byte_len() * 2;
        let suffix_len = hex_len - 2;
        let mut parsed = Vec::new();
        let mut hex = [0u8; 64];
        hex[0] = fanout[0];
        hex[1] = fanout[1];
        for (name, _kind) in entries {
            if name.len() != suffix_len {
                continue;
            }
            hex[2..hex_len].copy_from_slice(&name);
            hex[2..hex_len].make_ascii_lowercase();
            if let Ok(entry_oid) = Oid::from_hex(&hex[..hex_len]) {
                parsed.push(entry_oid);
            }
        }
        let mut bloom = OidBloom::with_capacity(parsed.len(), LOOSE_SHARD_BLOOM_MAX_BYTES);
        for entry_oid in parsed {
            bloom.insert_bytes(entry_oid.as_bytes());
        }
        self.shards[first] = ShardFilter::Bloom(bloom);
    }

    pub(crate) fn record_present(&mut self, oid: Oid) {
        let first = usize::from(oid.as_bytes()[0]);
        if let ShardFilter::Bloom(bloom) = &mut self.shards[first] {
            if bloom.is_empty() {
                let mut next = OidBloom::with_capacity(1, LOOSE_SHARD_BLOOM_MAX_BYTES);
                next.insert_bytes(oid.as_bytes());
                *bloom = next;
            } else {
                bloom.insert_bytes(oid.as_bytes());
            }
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Object {
    pub kind: ObjectKind,
    pub data: Vec<u8>,
}

impl Repository {
    pub fn object_database(&self) -> Result<ObjectDatabase, Error> {
        let mut db = self.raw_object_database()?;
        // A point probe of the replacement namespace avoids a complete
        // ref listing for each object reader on a large reftable stack.
        // A possible hit still uses the normal configured snapshot.
        if !self.format().reftable || !self.head_view()?.no_table_replacements()? {
            db.replacements = crate::replace::for_reads(self)?;
        }
        Ok(db)
    }

    pub(crate) fn raw_object_database(&self) -> Result<ObjectDatabase, Error> {
        let mut db = if self.read_alternates.is_empty() {
            self.local_object_database()?
        } else {
            ObjectDatabase::open_with(self.shared(), self.format().hash, &self.read_alternates)?
        };
        if crate::transport::promisor::configured(self) {
            db.promisor = Some(Box::new(self.clone()));
        }
        Ok(db)
    }

    pub(crate) fn local_object_database(&self) -> Result<ObjectDatabase, Error> {
        ObjectDatabase::open(self.shared(), self.format().hash)
    }
}

/// An anchored view of the local object directory. Loose objects take
/// precedence. The pack catalog is loaded only when a packed read is needed.
/// Objects absent from the local directory are read from the alternate
/// object directories listed in `objects/info/alternates`, flattened in
/// breadth-first order, before any promisor fetch.
pub struct ObjectDatabase {
    objects: Anchor,
    kind: HashKind,
    promisor: Option<Box<Repository>>,
    replacements: std::collections::BTreeMap<Oid, Oid>,
    alternates: Vec<Arc<ObjectDatabase>>,
}

impl ObjectDatabase {
    /// Reuse the preflight anchors and replacement snapshot. Publication
    /// must never trigger a lazy network fetch while locks are held.
    pub(crate) fn checkout_reader(&self) -> Self {
        Self {
            objects: self.objects.clone(),
            kind: self.kind,
            replacements: self.replacements.clone(),
            alternates: self.alternates.clone(),
            promisor: None,
        }
    }

    pub(crate) fn open(shared: &Anchor, kind: HashKind) -> Result<Self, Error> {
        Self::open_with(shared, kind, &[])
    }

    fn open_with(
        shared: &Anchor,
        kind: HashKind,
        paths: &[std::path::PathBuf],
    ) -> Result<Self, Error> {
        super::count_work(|work| work.odb_opens += 1);
        let mut db = Self::own(shared.sub(b"objects")?, kind);
        db.alternates = alternates::load_with(&db.objects, paths)?
            .into_iter()
            .map(|objects| Arc::new(Self::own(objects, kind)))
            .collect();
        Ok(db)
    }

    fn own(objects: Anchor, kind: HashKind) -> Self {
        Self {
            objects,
            kind,
            promisor: None,
            replacements: Default::default(),
            alternates: Vec::new(),
        }
    }

    /// Check the existence of all graph rows actually visited. A graph
    /// checksum cannot tell us if a pack or a loose parent was retired.
    /// Merge sorted positions with each physical index, then check any
    /// remainder loose. Unproven coverage requests the ordinary ODB walk.
    pub(crate) fn covers_graph_positions(
        &self,
        graph: &super::commit_graph::WalkGraph,
        positions: &[u32],
    ) -> Result<bool, Error> {
        if positions.is_empty() {
            return Ok(true);
        }
        let mut pending: Vec<u32> = positions.to_vec();
        ReadSession::new(self).with_points(|_, catalog| {
            let Some(catalog) = catalog else {
                return Ok(());
            };
            graph.sort_by_id(&mut pending);
            pending.dedup();
            // First check MIDX layers (bounded O(log n) positional or in-memory),
            // verifying pack trailers for every pack that satisfied a pending ID.
            if !catalog.midx.is_empty() {
                let mut base = 0usize;
                for layer_idx in 0..catalog.midx.len() {
                    if pending.is_empty() {
                        break;
                    }
                    catalog.ensure_midx_open(layer_idx)?;
                    let layer_packs = catalog.midx[layer_idx].pack_names().len();
                    let touched =
                        catalog.midx[layer_idx].mark_present(&mut pending, |pos| graph.id(pos))?;
                    match touched {
                        Some(local_slots) => {
                            for local_slot in local_slots {
                                let global_slot = base + local_slot;
                                if let Some(slot_info) = catalog.slots.get(global_slot) {
                                    let name = pack_name(&slot_info.idx_name)?;
                                    let expected = idx_oid(&slot_info.idx_name, self.kind)?;
                                    pack::check_pack_trailer(&catalog.pack_dir, &name, expected)?;
                                }
                            }
                        }
                        None => {
                            for global_slot in base..base + layer_packs {
                                if let Some(slot_info) = catalog.slots.get(global_slot) {
                                    let name = pack_name(&slot_info.idx_name)?;
                                    let expected = idx_oid(&slot_info.idx_name, self.kind)?;
                                    pack::check_pack_trailer(&catalog.pack_dir, &name, expected)?;
                                }
                            }
                        }
                    }
                    pending.retain(|&pos| pos != u32::MAX);
                    base += layer_packs;
                }
            }
            // Check any remaining positions against uncovered physical indexes.
            let mut budget = INDEX_BUDGET;
            for slot_idx in catalog.probe_order.clone() {
                if pending.is_empty() {
                    break;
                }
                if !catalog.slots[slot_idx].has_index {
                    continue;
                }
                if catalog.positional {
                    catalog.open_slot_index_positional(slot_idx)?;
                }
                let before = pending.len();
                if let Some(point) = &mut catalog.slots[slot_idx].point {
                    // Small walks need only a handful of index pages. For
                    // large walks merge the sorted names in bounded blocks.
                    point.mark_present(&mut pending, |pos| graph.id(pos))?;
                    let pack_hash = point.pack_hash;
                    pending.retain(|&pos| pos != u32::MAX);
                    if pending.len() < before || !catalog.positional {
                        pack::check_pack_trailer(
                            &catalog.pack_dir,
                            &pack_name(&catalog.slots[slot_idx].idx_name)?,
                            pack_hash,
                        )?;
                    }
                    continue;
                }
                if let Some(index) = &catalog.slots[slot_idx].index {
                    let pack_hash = index.pack_hash();
                    for pos in &mut pending {
                        if index.find(graph.id(*pos))?.is_some() {
                            *pos = u32::MAX;
                        }
                    }
                    pending.retain(|&pos| pos != u32::MAX);
                    if pending.len() < before || !catalog.positional {
                        pack::check_pack_trailer(
                            &catalog.pack_dir,
                            &pack_name(&catalog.slots[slot_idx].idx_name)?,
                            pack_hash,
                        )?;
                    }
                    continue;
                }
                let mut cursor = 0;
                let hash = Index::visit_ids(
                    &catalog.pack_dir,
                    &catalog.slots[slot_idx].idx_name,
                    self.kind,
                    &mut budget,
                    |id| {
                        while let Some(&pos) = pending.get(cursor) {
                            match graph.id(pos).as_bytes().cmp(id) {
                                std::cmp::Ordering::Less => cursor += 1,
                                std::cmp::Ordering::Equal => {
                                    pending[cursor] = u32::MAX;
                                    cursor += 1;
                                    break;
                                }
                                std::cmp::Ordering::Greater => break,
                            }
                        }
                    },
                )?;
                pack::check_pack_trailer(
                    &catalog.pack_dir,
                    &pack_name(&catalog.slots[slot_idx].idx_name)?,
                    hash,
                )?;
                pending.retain(|&pos| pos != u32::MAX);
            }
            Ok(())
        })?;
        for pos in pending {
            let path = loose_path(graph.id(pos))?;
            if !self
                .objects
                .lstat(&path)?
                .is_some_and(|meta| matches!(meta.kind, Kind::File { .. }) && meta.len > 0)
            {
                return Ok(false);
            }
        }
        Ok(true)
    }

    /// Whether batch header resolution (`read_headers_batch`) is beneficial
    /// for multi-object metadata queries (`ls-tree -l`, `merge-tree`,
    /// `checkout-index` / `archive` Bomb Guard, `history_filter`).
    pub(crate) fn parallel_headers(&self) -> bool {
        if self.promisor.is_some() {
            return false;
        }
        self.has_pack_dir() || self.alternates.iter().any(|alt| alt.has_pack_dir())
    }

    fn has_pack_dir(&self) -> bool {
        let Ok(dir) = self.objects.sub(b"pack") else {
            return false;
        };
        let Ok(files) = dir.read_dir_types(b"") else {
            return false;
        };
        files.iter().any(|(name, _)| {
            super::midx::valid_idx(name, self.kind)
                || name.as_slice() == b"multi-pack-index"
                || name.as_slice() == b"multi-pack-index.d"
        })
    }

    /// Number of reachable alternate object directories.
    pub(crate) fn alternate_count(&self) -> usize {
        self.alternates.len()
    }

    pub(crate) fn prefetch(&self, ids: impl IntoIterator<Item = Oid>) -> Result<(), Error> {
        ReadSession::new(self).prefetch(ids)
    }

    /// Internal point lookup. The selected record and reconstructed ID are
    /// checked, as are the pack header and trailer against its index.
    pub(crate) fn read_one(&self, oid: Oid) -> Result<Object, Error> {
        self.point_read(oid, false)
    }

    pub(crate) fn local_only(&self) -> bool {
        self.promisor.is_none() && self.alternates.is_empty() && self.replacements.is_empty()
    }

    pub(crate) fn can_order_by_pack(&self) -> bool {
        self.promisor.is_none() && self.replacements.is_empty()
    }

    pub(crate) fn has_replacements(&self) -> bool {
        !self.replacements.is_empty()
    }

    pub(crate) fn has_promisor(&self) -> bool {
        self.promisor.is_some()
    }

    /// Object metadata only. Payload identity requires a full read.
    pub fn read_header(&self, oid: Oid) -> Result<(ObjectKind, u64), Error> {
        ReadSession::new(self).read_header(oid)
    }

    pub(crate) fn loose_header(&self, oid: Oid) -> Result<Option<(ObjectKind, u64)>, Error> {
        bump_loose_probe();
        // Count the candidate stat even on a miss. Only a regular file
        // reaches the header probe. Reuse the checked path for the open.
        let Some(rel) = crate::write::object::check_loose_path(&self.objects, &oid.into())? else {
            return Ok(None);
        };
        super::count_work(|w| w.loose_header_probes += 1);
        Ok(crate::write::object::loose_header_at(&self.objects, &rel)?
            .map(|(kind, size)| (kind.kernel(), size)))
    }

    /// Preserve the public one-shot API's whole-pack corruption contract.
    pub fn read(&self, oid: Oid) -> Result<Object, Error> {
        self.point_read(oid, true)
    }

    fn point_read(&self, oid: Oid, verify_packs: bool) -> Result<Object, Error> {
        let mut session = ReadSession::new(self);
        // One-shot reads cannot amortize a shard listing. Probe directly.
        session.verify_packs = verify_packs;
        session.loose_shards = Some(LooseShards([u64::MAX; 4]));
        session.disable_loose_bloom = true;
        session.read(oid)
    }

    /// Open a reusable ODB read session for integration tests.
    #[doc(hidden)]
    pub fn open_session(&self) -> OdbSession<'_> {
        OdbSession(ReadSession::new(self))
    }

    /// Peel a tag chain, and a commit to its tree when a tree is requested.
    pub fn peel(&self, oid: Oid, expected: ObjectKind) -> Result<(Oid, Object), Error> {
        let mut session = ReadSession::new(self);
        session.peel(oid, Some(expected))
    }

    /// Dereference annotated tags, stopping at any non-tag object.
    pub fn peel_tags(&self, oid: Oid) -> Result<(Oid, Object), Error> {
        let mut session = ReadSession::new(self);
        session.peel(oid, None)
    }

    /// A physical pack with no loose object overlay or MIDX-only entries.
    /// The caller must verify the copied pack against the returned index.
    pub(crate) fn single_pack(&self, max_bytes: u64) -> Result<Option<(File, Vec<u8>)>, Error> {
        if !self.alternates.is_empty()
            || self.objects.lstat(b"pack/multi-pack-index")?.is_some()
            || self
                .objects
                .lstat(b"pack/multi-pack-index.d/multi-pack-index-chain")?
                .is_some()
        {
            // The local pack alone may omit objects borrowed from alternates
            // or indexed by a MIDX.
            return Ok(None);
        }
        let Some(catalog) = Catalog::open(&self.objects, self.kind)? else {
            return Ok(None);
        };
        let [slot] = catalog.slots.as_slice() else {
            return Ok(None);
        };
        if !catalog.midx.is_empty() || !slot.has_index {
            return Ok(None);
        }
        for (name, kind) in self.objects.read_dir(b"")? {
            if name.len() == 2
                && name.iter().all(u8::is_ascii_hexdigit)
                && (kind != Kind::Dir || !self.objects.read_dir(&name)?.is_empty())
            {
                return Ok(None);
            }
        }
        let name = pack_name(&slot.idx_name)?;
        let stem = &name[..name.len() - b".pack".len()];
        if catalog
            .pack_dir
            .lstat(&[stem, b".promisor"].concat())?
            .is_some()
            || catalog
                .pack_dir
                .lstat(&[stem, b".mtimes"].concat())?
                .is_some()
        {
            return Ok(None);
        }
        let (file, meta) = match catalog.pack_dir.open_read(&name) {
            Ok(opened) => opened,
            Err(crate::Error::Io(error)) if error.kind() == std::io::ErrorKind::NotFound => {
                return Ok(None);
            }
            Err(error) => return Err(error.into()),
        };
        if meta.len > max_bytes {
            return Ok(None);
        }
        Ok(pack::read_index(
            &catalog.pack_dir,
            &slot.idx_name,
            catalog.hash,
            PACK_INDEX_LIMIT,
        )?
        .map(|index| (file, index)))
    }
}

fn loose_path(oid: Oid) -> Result<Vec<u8>, Error> {
    let mut path = oid.to_hex()?;
    path.insert(2, b'/');
    Ok(path)
}

#[derive(Default)]
pub(crate) struct LoosePrefixes {
    fanouts: BTreeMap<[u8; 2], Vec<(Vec<u8>, Kind)>>,
}

/// Snapshot names, including symlinks and non-directories, so malformed
/// shards still go through the anchored loose reader. Accept uppercase
/// aliases on case-insensitive filesystems.
#[derive(Clone, Copy, Default)]
struct LooseShards([u64; 4]);

impl LooseShards {
    fn scan(objects: &Anchor) -> Self {
        let Ok(entries) = objects.read_dir_types(b"") else {
            // A searchable directory need not be listable.
            return Self([u64::MAX; 4]);
        };
        let mut shards = Self::default();
        for (name, _) in entries {
            if name.len() == 2
                && name.iter().all(u8::is_ascii_hexdigit)
                && let Ok(hex) = std::str::from_utf8(&name)
                && let Ok(index) = u8::from_str_radix(hex, 16)
            {
                shards.mark(index);
            }
        }
        shards
    }

    fn mark(&mut self, index: u8) {
        self.0[usize::from(index / 64)] |= 1 << (index % 64);
    }

    fn is_empty(self) -> bool {
        self.0 == [0; 4]
    }

    fn contains(self, oid: Oid) -> bool {
        let index = oid.as_bytes()[0];
        self.0[usize::from(index / 64)] & (1 << (index % 64)) != 0
    }
}

/// Reusable ODB read session exposed only for deterministic perf/parity tests.
#[doc(hidden)]
pub struct OdbSession<'a>(ReadSession<&'a ObjectDatabase>);

impl OdbSession<'_> {
    #[doc(hidden)]
    pub fn read(&mut self, oid: Oid) -> Result<Object, Error> {
        self.0.read(oid)
    }

    #[doc(hidden)]
    pub fn read_header(&mut self, oid: Oid) -> Result<(ObjectKind, u64), Error> {
        self.0.read_header(oid)
    }

    #[doc(hidden)]
    pub fn read_headers_batch(
        &mut self,
        oids: &[Oid],
    ) -> Result<Vec<Option<(ObjectKind, u64)>>, Error> {
        self.0.read_headers_batch(oids)
    }

    #[doc(hidden)]
    pub fn contains_local(&mut self, oid: Oid) -> Result<bool, Error> {
        self.0.contains_local(oid)
    }

    #[doc(hidden)]
    pub fn expect_long_walk(&mut self) {
        self.0.expect_long_walk();
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct FileStamp {
    id: crate::fsx::FileId,
    len: u64,
    mtime: (i64, u32),
    ctime: (i64, u32),
}

impl FileStamp {
    fn from_meta(meta: crate::fsx::Meta) -> Self {
        Self {
            id: meta.id,
            len: meta.len,
            mtime: meta.mtime,
            ctime: meta.ctime,
        }
    }
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
struct PackDirStamp {
    pack_dir: Option<FileStamp>,
    midx: Option<FileStamp>,
    has_midx_dir: bool,
    midx_chain: Option<FileStamp>,
}

fn observe_pack_dir_stamp(objects: &Anchor) -> Result<PackDirStamp, Error> {
    let Some(pack_meta) = objects.lstat(b"pack")? else {
        return Ok(PackDirStamp::default());
    };
    if pack_meta.kind != Kind::Dir {
        return Ok(PackDirStamp::default());
    }
    let midx = objects
        .lstat(b"pack/multi-pack-index")?
        .map(FileStamp::from_meta);
    let has_midx_dir = objects
        .lstat(b"pack/multi-pack-index.d")?
        .is_some_and(|meta| meta.kind == Kind::Dir);
    let midx_chain = if has_midx_dir {
        objects
            .lstat(b"pack/multi-pack-index.d/multi-pack-index-chain")?
            .map(FileStamp::from_meta)
    } else {
        None
    };
    Ok(PackDirStamp {
        pack_dir: Some(FileStamp::from_meta(pack_meta)),
        midx,
        has_midx_dir,
        midx_chain,
    })
}

pub(crate) struct ReadSession<D> {
    verify_packs: bool,
    pinned: bool,
    pub(crate) long_walk: bool,
    pub(crate) inspection: bool,
    connectivity: bool,
    stream_tip: bool,
    cached_tip: Option<(Oid, Object)>,
    recent_commits: Vec<(Oid, Object)>,
    loose_shards: Option<LooseShards>,
    header_loose_probes: u8,
    loose_blooms: Option<LooseShardBloomCache>,
    disable_loose_bloom: bool,
    db: D,
    catalog: Option<Option<Catalog>>,
    pack_dir_stamp: Option<PackDirStamp>,
    racy_pack_dir_checked: bool,
    alternates: Vec<ReadSession<Arc<ObjectDatabase>>>,
    object_limit: Option<usize>,
}

#[derive(Clone)]
struct Resolved {
    object: Arc<Object>,
    depth: usize,
    delta_bytes: usize,
    verified_oid: Option<Oid>,
}

impl Resolved {
    fn from_verified(object: Object, verified_oid: Option<Oid>) -> Self {
        Self {
            object: Arc::new(object),
            depth: 0,
            delta_bytes: 0,
            verified_oid,
        }
    }
}

/// Bounded LRU cache of reconstructed pack delta bases for a single `Catalog`.
/// Fast non-cryptographic hasher for `(slot, offset)`, `(usize, usize)`, and
/// cryptographic `Oid` / `ObjectId` keys.
#[derive(Clone, Copy, Default)]
pub(crate) struct OdbKeyBuildHasher;

/// Fast hashable wrapper around `Oid`: since `Oid` is already a cryptographic
/// SHA-1/SHA-256 digest, mixing the leading 8 bytes gives uniform distribution
/// in a single `u64` hash op.
#[derive(Clone, Copy, Eq, PartialEq)]
struct OidKey(Oid);

impl std::hash::Hash for OidKey {
    #[inline]
    fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
        let b = self.0.as_bytes();
        state.write_u64(u64::from_ne_bytes([
            b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7],
        ]));
    }
}

/// Compact parent OID list: inline `[Oid; 2]` avoids heap allocation for
/// normal commits and 2-parent merges, falling back to `Vec<Oid>` for octopus
/// merges (`>= 3` parents).
pub(crate) enum SmallParents {
    Inline { ids: [Oid; 2], len: u8 },
    Many(Vec<Oid>),
}

impl SmallParents {
    #[inline]
    pub(crate) fn new() -> Self {
        Self::Inline {
            ids: [Oid::Sha1([0; 20]), Oid::Sha1([0; 20])],
            len: 0,
        }
    }

    #[inline]
    pub(crate) fn push(&mut self, oid: Oid) {
        match self {
            Self::Inline { ids, len } => {
                if (*len as usize) < 2 {
                    ids[*len as usize] = oid;
                    *len += 1;
                } else {
                    let mut v = Vec::with_capacity(4);
                    v.push(ids[0]);
                    v.push(ids[1]);
                    v.push(oid);
                    *self = Self::Many(v);
                }
            }
            Self::Many(v) => v.push(oid),
        }
    }

    #[inline]
    pub(crate) fn as_slice(&self) -> &[Oid] {
        match self {
            Self::Inline { ids, len } => &ids[..usize::from(*len)],
            Self::Many(v) => v.as_slice(),
        }
    }

    #[inline]
    pub(crate) fn len(&self) -> usize {
        match self {
            Self::Inline { len, .. } => usize::from(*len),
            Self::Many(v) => v.len(),
        }
    }
}

#[derive(Default)]
pub(crate) struct OdbKeyHasher(u64);

impl std::hash::BuildHasher for OdbKeyBuildHasher {
    type Hasher = OdbKeyHasher;

    #[inline]
    fn build_hasher(&self) -> Self::Hasher {
        OdbKeyHasher(0)
    }
}

impl std::hash::Hasher for OdbKeyHasher {
    #[inline]
    fn finish(&self) -> u64 {
        self.0
    }

    #[inline]
    fn write(&mut self, bytes: &[u8]) {
        const K: u64 = 0x517c_c1b7_2722_0a95;
        let mut h = self.0;
        let (chunks, rem) = bytes.as_chunks::<8>();
        for &c in chunks {
            h = (h.rotate_left(5) ^ u64::from_le_bytes(c)).wrapping_mul(K);
        }
        for &b in rem {
            h = (h.rotate_left(5) ^ u64::from(b)).wrapping_mul(K);
        }
        self.0 = h;
    }

    #[inline]
    fn write_usize(&mut self, i: usize) {
        self.0 = (self.0.rotate_left(5) ^ (i as u64)).wrapping_mul(0x517c_c1b7_2722_0a95);
    }

    #[inline]
    fn write_u64(&mut self, i: u64) {
        self.0 = (self.0.rotate_left(5) ^ i).wrapping_mul(0x517c_c1b7_2722_0a95);
    }
}

const LRU_NONE: u32 = u32::MAX;

struct LruNode {
    key: (usize, u64),
    value: Option<Resolved>,
    prev: u32,
    next: u32,
}

/// Enforces both a strict total-byte cap (`DELTA_CACHE_MAX_BYTES`) and an entry
/// count cap (`DELTA_CACHE_MAX_ENTRIES`) so peak RSS stays bounded.
/// O(1) array-backed intrusive doubly-linked LRU with zero BTreeMap allocations.
struct DeltaBaseCache {
    index: HashMap<(usize, u64), u32, OdbKeyBuildHasher>,
    nodes: Vec<LruNode>,
    head: u32,
    tail: u32,
    free: u32,
    bytes: usize,
    max_bytes: usize,
    max_entries: usize,
}

impl Default for DeltaBaseCache {
    fn default() -> Self {
        Self {
            index: HashMap::with_hasher(OdbKeyBuildHasher),
            nodes: Vec::new(),
            head: LRU_NONE,
            tail: LRU_NONE,
            free: LRU_NONE,
            bytes: 0,
            max_bytes: DELTA_CACHE_MAX_BYTES,
            max_entries: DELTA_CACHE_MAX_ENTRIES,
        }
    }
}

impl DeltaBaseCache {
    #[cfg(test)]
    fn with_limits(max_bytes: usize, max_entries: usize) -> Self {
        Self {
            max_bytes,
            max_entries,
            ..Self::default()
        }
    }

    #[inline]
    fn unlink(&mut self, idx: u32) {
        let prev = self.nodes[idx as usize].prev;
        let next = self.nodes[idx as usize].next;
        if prev != LRU_NONE {
            self.nodes[prev as usize].next = next;
        } else {
            self.head = next;
        }
        if next != LRU_NONE {
            self.nodes[next as usize].prev = prev;
        } else {
            self.tail = prev;
        }
        self.nodes[idx as usize].prev = LRU_NONE;
        self.nodes[idx as usize].next = LRU_NONE;
    }

    #[inline]
    fn push_tail(&mut self, idx: u32) {
        let old_tail = self.tail;
        self.nodes[idx as usize].prev = old_tail;
        self.nodes[idx as usize].next = LRU_NONE;
        if old_tail != LRU_NONE {
            self.nodes[old_tail as usize].next = idx;
        } else {
            self.head = idx;
        }
        self.tail = idx;
    }

    #[inline]
    fn touch(&mut self, idx: u32) {
        if self.tail != idx {
            self.unlink(idx);
            self.push_tail(idx);
        }
    }

    fn get(&mut self, key: (usize, u64)) -> Option<Resolved> {
        if let Some(&idx) = self.index.get(&key) {
            self.touch(idx);
            bump_delta_cache_hit();
            self.nodes[idx as usize].value.clone()
        } else {
            bump_delta_cache_miss();
            None
        }
    }

    fn insert(&mut self, key: (usize, u64), value: &Resolved) {
        let len = value.object.data.len();
        if len > self.max_bytes || self.max_entries == 0 {
            return;
        }
        if let Some(&idx) = self.index.get(&key) {
            self.touch(idx);
            if let Some(existing) = &mut self.nodes[idx as usize].value
                && existing.verified_oid.is_none()
                && value.verified_oid.is_some()
            {
                existing.verified_oid = value.verified_oid;
            }
            return;
        }
        while self.bytes + len > self.max_bytes || self.index.len() >= self.max_entries {
            let evict_idx = self.head;
            if evict_idx == LRU_NONE {
                return;
            }
            self.unlink(evict_idx);
            let evict_key = self.nodes[evict_idx as usize].key;
            self.index.remove(&evict_key);
            if let Some(old) = self.nodes[evict_idx as usize].value.take() {
                self.bytes -= old.object.data.len();
                bump_delta_cache_eviction();
            }
            self.nodes[evict_idx as usize].next = self.free;
            self.free = evict_idx;
        }
        let idx = if self.free != LRU_NONE {
            let slot = self.free;
            self.free = self.nodes[slot as usize].next;
            let node = &mut self.nodes[slot as usize];
            node.key = key;
            node.value = Some(value.clone());
            node.prev = LRU_NONE;
            node.next = LRU_NONE;
            slot
        } else {
            let slot = self.nodes.len() as u32;
            self.nodes.push(LruNode {
                key,
                value: Some(value.clone()),
                prev: LRU_NONE,
                next: LRU_NONE,
            });
            slot
        };
        self.push_tail(idx);
        self.index.insert(key, idx);
        self.bytes += len;
    }

    fn mark_verified(&mut self, key: (usize, u64), oid: Oid) {
        if let Some(&idx) = self.index.get(&key)
            && let Some(existing) = &mut self.nodes[idx as usize].value
        {
            existing.verified_oid = Some(oid);
        }
    }
}

// A large, frequently copied delta can cost more to reconstruct than
// its root. Keep these in separate bounded LRUs so neither evicts the
// other. No lock is held while following dependencies.
struct SharedBases {
    roots: std::sync::Mutex<DeltaBaseCache>,
    deltas: std::sync::Mutex<DeltaBaseCache>,
}

impl Default for SharedBases {
    fn default() -> Self {
        Self {
            roots: Default::default(),
            deltas: std::sync::Mutex::new(DeltaBaseCache {
                max_bytes: DELTA_CACHE_MAX_BYTES / 2,
                ..Default::default()
            }),
        }
    }
}

enum BaseCache<'a> {
    None,
    Session,
    Connectivity,
    Batch(&'a mut ResolvedBases),
}

impl BaseCache<'_> {
    fn get(&mut self, catalog: &mut Catalog, key: (usize, u64), is_top: bool) -> Option<Resolved> {
        match self {
            Self::None => None,
            Self::Session => catalog.delta_cache.get(key),
            Self::Connectivity => catalog
                .delta_cache
                .get(key)
                .or_else(|| catalog.shared_bases.as_ref()?.deltas.lock().ok()?.get(key)),
            Self::Batch(bases) => {
                let cached = bases.entries.get(&key).cloned()?;
                if is_top {
                    bases.finish_self(key);
                } else {
                    bases.consume_base(key);
                }
                Some(cached)
            }
        }
    }

    fn insert(&mut self, catalog: &mut Catalog, key: (usize, u64), value: &Resolved) {
        match self {
            Self::None => {}
            // Large intermediate images can evict their own shared root.
            // A later sibling then has to inflate the root all over again.
            Self::Connectivity
                if catalog.connectivity
                    && value.depth != 0
                    && value.object.data.len() > SHARED_BASE_MIN => {}
            Self::Connectivity
                if value.depth != 0 && value.object.data.len() > DELTA_CACHE_MAX_BYTES / 4 => {}
            Self::Session | Self::Connectivity => catalog.delta_cache.insert(key, value),
            Self::Batch(bases) => bases.insert(key, value),
        }
    }

    fn mark_verified(&mut self, catalog: &mut Catalog, key: (usize, u64), oid: Oid) {
        if let Self::Session | Self::Connectivity = self {
            catalog.delta_cache.mark_verified(key, oid);
        }
    }
}

/// Decoded, verified bases from this catalog only. Both limits matter for
/// repositories containing many tiny objects or a few large ones. When
/// `remaining` is populated from a pack header pass, bases are evicted
/// immediately once their last dependent delta has been resolved.
#[derive(Default)]
struct ResolvedBases {
    entries: HashMap<(usize, u64), Resolved>,
    fifo: VecDeque<(usize, u64)>,
    bytes: usize,
    remaining: Option<HashMap<(usize, u64), u32>>,
    current_offset: u64,
    /// A batch names a delta base outside its own pack.
    external: bool,
}

impl ResolvedBases {
    fn insert(&mut self, key: (usize, u64), value: &Resolved) {
        // Streaming receivers do not have the inventory pass's last-use
        // map. Bound speculative retention of inflated objects separately.
        let limit = if self.remaining.is_some() {
            32 * 1024 * 1024
        } else {
            4 * 1024 * 1024
        };
        const MAX_ENTRIES: usize = 16_384;
        let len = value.object.data.capacity();
        if len > limit || self.entries.contains_key(&key) {
            return;
        }
        if let Some(remaining) = &self.remaining {
            let needed_later =
                remaining.get(&key).is_some_and(|&count| count > 0) || key.1 > self.current_offset;
            if !needed_later {
                return;
            }
        }
        while self.bytes + len > limit || self.entries.len() >= MAX_ENTRIES {
            let Some(evict_key) = self.fifo.pop_front() else {
                return;
            };
            if let Some(old) = self.entries.remove(&evict_key) {
                self.bytes -= old.object.data.capacity();
            }
        }
        self.fifo.push_back(key);
        self.entries.insert(key, value.clone());
        self.bytes += len;
    }

    fn consume_base(&mut self, key: (usize, u64)) {
        let Some(remaining) = &mut self.remaining else {
            return;
        };
        let mut evict = false;
        if let Some(count) = remaining.get_mut(&key) {
            *count = count.saturating_sub(1);
            if *count == 0 {
                remaining.remove(&key);
                evict = key.1 <= self.current_offset;
            }
        }
        if evict && let Some(old) = self.entries.remove(&key) {
            self.bytes -= old.object.data.capacity();
        }
    }

    fn finish_self(&mut self, key: (usize, u64)) {
        let Some(remaining) = &self.remaining else {
            return;
        };
        if remaining.get(&key).copied().unwrap_or(0) == 0
            && let Some(old) = self.entries.remove(&key)
        {
            self.bytes -= old.object.data.capacity();
        }
    }
}

impl ReadSession<Arc<ObjectDatabase>> {
    pub(crate) fn shared_database(&self) -> Arc<ObjectDatabase> {
        Arc::clone(&self.db)
    }
}

#[cfg(unix)]
impl ReadSession<ObjectDatabase> {
    /// Independent cursors over an already opened local pack catalog.
    /// Never speculate on a database that can trigger a promisor fetch.
    #[cfg(unix)]
    pub(crate) fn set_delta_cache_limit(&mut self, max_bytes: usize) {
        if let Some(Some(catalog)) = &mut self.catalog {
            catalog.delta_cache.max_bytes = max_bytes;
        }
    }

    #[cfg(unix)]
    pub(crate) fn prepare_parallel_reads(&mut self, expected_lookups: usize) {
        self.expect_long_walk();
        if let Some(Some(catalog)) = &mut self.catalog {
            for layer in &mut catalog.midx {
                let _ = layer.promote_if_beneficial(expected_lookups);
            }
            for slot in &mut catalog.slots {
                if let Some(point) = slot.point.as_deref_mut() {
                    let _ = point.promote_if_beneficial(expected_lookups);
                }
            }
        }
    }

    pub(crate) fn history_reader(&self) -> Option<Self> {
        let mut reader = Self::with_limit(
            ObjectDatabase::own(self.db.objects.clone(), self.db.kind),
            self.object_limit,
        );
        reader.catalog = Some(Some(self.fork_catalog(8)?));
        Some(reader)
    }
}

impl<'a> ReadSession<&'a ObjectDatabase> {
    /// The database this session reads, for opening another one beside it.
    pub(crate) fn source(&self) -> &'a ObjectDatabase {
        self.db
    }
}

impl ReadSession<&ObjectDatabase> {
    /// Speculative tree reads must use the same local pack snapshot.
    /// Decline alternate and lazy stores and leave wide trees to the
    /// ordinary reader. Selections of 128 trees retain at most 4 MiB.
    #[cfg(unix)]
    pub(crate) fn tree_reader(&self) -> Option<Self> {
        let mut catalog = self.fork_catalog(OPEN_PACK_LIMIT)?;
        catalog.connectivity = true;
        catalog.delta_cache.max_bytes = 512 * 1024;
        let mut reader = Self::bounded(self.db, 32 * 1024);
        reader.connectivity = true;
        reader.catalog = Some(Some(catalog));
        Some(reader)
    }

    /// Clone a lightweight parallel reader sharing the same already-opened
    /// catalog slots (`PointIndex` / `Arc<Index>`) so multi-threaded bulk
    /// readers (`shortlog`, `cherry`) avoid re-opening the pack catalog per lane.
    #[cfg(unix)]
    pub(crate) fn parallel_pack_reader(&self) -> Option<Self> {
        let mut catalog = self.fork_catalog_any(8)?;
        catalog.long_walk = true;
        let mut reader = Self::with_limit(self.db, self.object_limit);
        reader.long_walk = true;
        reader.catalog = Some(Some(catalog));
        Some(reader)
    }

    /// The ordering pass has already populated the point indexes. Workers
    /// can share immutable tables but must keep their own file cursors.
    pub(crate) fn connectivity_reader(&mut self) -> Self {
        let mut reader = Self::new(self.db);
        reader.connectivity = true;
        #[cfg(unix)]
        if let Some(mut catalog) = self.fork_catalog(OPEN_PACK_LIMIT) {
            catalog.connectivity = true;
            catalog.long_walk = false;
            // Only forks of this catalog generation share physical keys.
            // A retry after pack retirement opens a fresh, private cache.
            if let Some(Some(parent)) = &mut self.catalog {
                catalog.shared_bases = Some(parent.shared_bases.get_or_insert_default().clone());
                catalog.delta_cache.max_bytes = SHARED_BASE_MIN;
            }
            reader.catalog = Some(Some(catalog));
        }
        reader
    }
}

#[cfg(unix)]
impl<D: std::borrow::Borrow<ObjectDatabase>> ReadSession<D> {
    fn fork_catalog(&self, max_slots: usize) -> Option<Catalog> {
        let c = self.catalog.as_ref()?.as_ref()?;
        if c.midx.is_empty() && !c.slots.iter().any(|slot| slot.point.is_some()) {
            return None;
        }
        self.fork_catalog_any(max_slots)
    }

    fn fork_catalog_any(&self, max_slots: usize) -> Option<Catalog> {
        let c = self.catalog.as_ref()?.as_ref()?;
        let uncovered = c.slots.len().saturating_sub(c.midx_covered_slots);
        if !self.long_walk
            || self.verify_packs
            || self.db.borrow().promisor.is_some()
            || !self.db.borrow().alternates.is_empty()
            || !self.db.borrow().replacements.is_empty()
            || uncovered > max_slots
            || c.midx.len() > 8
            || c.slots.is_empty()
        {
            return None;
        }
        let midx = c
            .midx
            .iter()
            .map(MidxLayer::history_reader)
            .collect::<Option<Vec<_>>>()?;
        let mut slots = Vec::with_capacity(c.slots.len());
        let mut recent_points = VecDeque::new();
        for (i, slot) in c.slots.iter().enumerate() {
            let point = match &slot.point {
                Some(point) => {
                    recent_points.push_back(i);
                    Some(Box::new(point.history_reader().ok()?))
                }
                None => None,
            };
            slots.push(Slot {
                idx_name: slot.idx_name.clone(),
                has_index: slot.has_index,
                index: slot.index.clone(),
                point,
                point_charged: slot.point_charged,
                bloom: PackBloom::Unbuilt,
                evicted: false,
                pack: None,
            });
        }
        let mut recent_midx = VecDeque::new();
        for (i, layer) in midx.iter().enumerate() {
            if layer.is_handle_open() {
                recent_midx.push_back(i);
            }
        }
        Some(Catalog {
            open_limit: c.open_limit,
            recent: Default::default(),
            recent_points,
            recent_midx,
            pack_dir: c.pack_dir.clone(),
            hash: c.hash,
            midx,
            midx_covered_slots: c.midx_covered_slots,
            slots,
            probe_order: c.probe_order.clone(),
            #[cfg(test)]
            probes: 0,
            index_budget: c.index_budget,
            point_budget: c.point_budget,
            promote_budget: 0,
            positional: c.positional,
            verified: false,
            decode: None,
            headers: HashMap::with_hasher(OdbKeyBuildHasher),
            header_chain: Vec::new(),
            header_stream: None,
            delta_cache: DeltaBaseCache::default(),
            long_walk: true,
            inspection: c.inspection,
            connectivity: false,
            bulk_transfer: false,
            shared_bases: None,
            reuse_positions: None,
        })
    }
}

struct LocalReadFast {
    found: Option<(Arc<Object>, bool)>,
    shard_present: bool,
    checked_loose: bool,
}

enum StreamPackedBlob {
    Streamed,
    NotFound,
    NeedsFallback,
}

impl<D: std::borrow::Borrow<ObjectDatabase>> ReadSession<D> {
    pub(crate) fn new(db: D) -> Self {
        Self::with_limit(db, None)
    }

    /// Enable long-walk read tuning (lazy `PointIndex` promotion up to a bounded
    /// catalog budget, larger history pack windows, and expanded delta-base LRU).
    /// Safe to call either before or after the first catalog open.
    pub(crate) fn expect_long_walk(&mut self) {
        self.long_walk = true;
        if let Some(Some(catalog)) = &mut self.catalog
            && !catalog.long_walk
        {
            catalog.enable_long_walk();
        }
        for alternate in &mut self.alternates {
            alternate.expect_long_walk();
        }
    }

    /// Writers look up a bounded set of known IDs. Building a Bloom filter
    /// from a shard would charge each commit for unrelated loose history.
    /// Keep the 256-way fanout snapshot and the retry on a packed miss.
    pub(crate) fn for_writes(db: D) -> Self {
        let mut session = Self::new(db);
        session.disable_shard_scans();
        session
    }

    fn disable_shard_scans(&mut self) {
        self.disable_loose_bloom = true;
        for alternate in &mut self.alternates {
            alternate.disable_shard_scans();
        }
    }

    pub(crate) fn database(&self) -> &ObjectDatabase {
        self.db.borrow()
    }

    pub(crate) fn bounded(db: D, object_limit: usize) -> Self {
        Self::with_limit(db, Some(object_limit))
    }

    fn with_limit(db: D, object_limit: Option<usize>) -> Self {
        let alternates = db
            .borrow()
            .alternates
            .iter()
            .cloned()
            .map(|db| ReadSession::with_limit(db, object_limit))
            .collect();
        Self {
            db,
            catalog: None,
            pack_dir_stamp: None,
            racy_pack_dir_checked: false,
            verify_packs: false,
            pinned: false,
            long_walk: false,
            inspection: false,
            connectivity: false,
            stream_tip: false,
            cached_tip: None,
            recent_commits: Vec::new(),
            loose_shards: None,
            header_loose_probes: 0,
            loose_blooms: None,
            disable_loose_bloom: false,
            alternates,
            object_limit,
        }
    }

    fn shards(&mut self) -> LooseShards {
        *self
            .loose_shards
            .get_or_insert_with(|| LooseShards::scan(&self.db.borrow().objects))
    }

    /// Fast local object read: checks pre-existing loose shard+Bloom and local
    /// packs only, without post-miss loose fallback or alternates/promisor.
    fn read_local_fast_arc(&mut self, oid: Oid) -> Result<LocalReadFast, Error> {
        let shard_present = self.shards().contains(oid);
        let check_loose = shard_present
            && (self.disable_loose_bloom
                || self
                    .loose_blooms
                    .as_ref()
                    .is_none_or(|blooms| blooms.may_contain(oid)));
        if check_loose {
            bump_loose_probe();
            if let Some(object) =
                loose::read_bounded(&self.db.borrow().objects, oid, self.object_limit)?
            {
                return Ok(LocalReadFast {
                    found: Some((Arc::new(object), true)),
                    shard_present,
                    checked_loose: true,
                });
            }
            if !self.disable_loose_bloom {
                let objects = &self.db.borrow().objects;
                self.loose_blooms
                    .get_or_insert_with(LooseShardBloomCache::new)
                    .populate_on_miss(objects, oid);
            }
        }
        match self.read_packed_local_arc(oid) {
            Ok(object) => Ok(LocalReadFast {
                found: Some((object, false)),
                shard_present,
                checked_loose: check_loose,
            }),
            Err(Error::MissingObject(missing)) if missing == oid => Ok(LocalReadFast {
                found: None,
                shard_present,
                checked_loose: check_loose,
            }),
            Err(error) => Err(error),
        }
    }

    /// Deferred loose object read executed only on a true miss across local
    /// packs and all alternates, preserving visibility of concurrently written
    /// loose objects or newly materialized fanout shards.
    fn retry_loose_read_on_miss(
        &mut self,
        oid: Oid,
        shard_present: bool,
    ) -> Result<Option<Object>, Error> {
        let first = oid.as_bytes()[0];
        let objects = &self.db.borrow().objects;
        let should_probe = if !shard_present {
            if objects.lstat(&rgit_kernel::oid::hex_byte(first))?.is_some() {
                if let Some(shards) = &mut self.loose_shards {
                    shards.mark(first);
                }
                true
            } else {
                false
            }
        } else {
            true
        };
        if !should_probe {
            return Ok(None);
        }
        bump_loose_probe();
        if let Some(object) = loose::read_bounded(objects, oid, self.object_limit)? {
            if let Some(blooms) = &mut self.loose_blooms {
                blooms.record_present(oid);
            }
            return Ok(Some(object));
        }
        Ok(None)
    }

    /// Read `oid` from the first alternate object directory holding it,
    /// deferring post-miss loose rechecks across alternates until every
    /// alternate's fast loose+packed pass has missed.
    fn read_alternate_arc(&mut self, oid: Oid) -> Result<Option<Arc<Object>>, Error> {
        let mut alt_shard = [0u64; 4];
        let mut alt_checked = [0u64; 4];
        for (idx, alternate) in self.alternates.iter_mut().enumerate() {
            let fast = alternate.read_local_fast_arc(oid)?;
            if idx < 256 {
                if fast.shard_present {
                    alt_shard[idx / 64] |= 1u64 << (idx % 64);
                }
                if fast.checked_loose {
                    alt_checked[idx / 64] |= 1u64 << (idx % 64);
                }
            }
            if let Some((object, _)) = fast.found {
                return Ok(Some(object));
            }
        }
        for (idx, alternate) in self.alternates.iter_mut().enumerate() {
            let checked = idx < 256 && (alt_checked[idx / 64] & (1u64 << (idx % 64))) != 0;
            if !checked {
                let shard_present = idx < 256 && (alt_shard[idx / 64] & (1u64 << (idx % 64))) != 0;
                if let Some(object) = alternate.retry_loose_read_on_miss(oid, shard_present)? {
                    return Ok(Some(Arc::new(object)));
                }
            }
        }
        Ok(None)
    }

    /// Read `oid` from the first alternate object directory holding it.
    fn read_alternate(&mut self, oid: Oid) -> Result<Option<Object>, Error> {
        self.read_alternate_arc(oid)
            .map(|opt| opt.map(Arc::unwrap_or_clone))
    }

    pub(crate) fn replacement_oid(&self, oid: Oid) -> Result<Oid, Error> {
        crate::replace::resolve(&self.db.borrow().replacements, oid)
    }

    pub(crate) fn read(&mut self, oid: Oid) -> Result<Object, Error> {
        self.read_with_origin(oid).map(|(object, _)| object)
    }

    /// Zero-copy object read returning an `Arc<Object>` directly from the
    /// session's delta base cache when packed, avoiding redundant payload clones.
    pub(crate) fn read_arc(&mut self, oid: Oid) -> Result<Arc<Object>, Error> {
        self.read_arc_with_origin(oid).map(|(object, _)| object)
    }

    /// Shared implementation for `read_arc` and `read_with_origin`.
    /// Returns `(object, is_local_loose)`.
    fn read_arc_with_origin(&mut self, oid: Oid) -> Result<(Arc<Object>, bool), Error> {
        let oid = self.replacement_oid(oid)?;
        if oid.kind() != self.db.borrow().kind {
            return Err(Error::Malformed("object ID for this repository"));
        }
        let local = self.read_local_fast_arc(oid)?;
        if let Some((object, is_loose)) = local.found {
            super::bump_odb_object_read(object.kind);
            return Ok((object, is_loose));
        }
        let mut alt_shard = [0u64; 4];
        let mut alt_checked = [0u64; 4];
        for (idx, alternate) in self.alternates.iter_mut().enumerate() {
            let alt = alternate.read_local_fast_arc(oid)?;
            if idx < 256 {
                if alt.shard_present {
                    alt_shard[idx / 64] |= 1u64 << (idx % 64);
                }
                if alt.checked_loose {
                    alt_checked[idx / 64] |= 1u64 << (idx % 64);
                }
            }
            if let Some((object, _)) = alt.found {
                super::bump_odb_object_read(object.kind);
                return Ok((object, false));
            }
        }
        // A fetch or concurrent loose writer can materialize a new loose
        // object or shard during a session. On a true miss across local packs
        // and all alternates, recheck loose storage in precedence order (local
        // first, then alternates) before any promisor prefetch.
        if !local.checked_loose
            && let Some(object) = self.retry_loose_read_on_miss(oid, local.shard_present)?
        {
            super::bump_odb_object_read(object.kind);
            return Ok((Arc::new(object), true));
        }
        for (idx, alternate) in self.alternates.iter_mut().enumerate() {
            let checked = idx < 256 && (alt_checked[idx / 64] & (1u64 << (idx % 64))) != 0;
            if !checked {
                let alt_shard_present =
                    idx < 256 && (alt_shard[idx / 64] & (1u64 << (idx % 64))) != 0;
                if let Some(object) = alternate.retry_loose_read_on_miss(oid, alt_shard_present)? {
                    super::bump_odb_object_read(object.kind);
                    return Ok((Arc::new(object), false));
                }
            }
        }
        // A concurrent repack or fetch can also publish a brand-new packfile
        // after this session opened its catalog. Refresh only stores whose
        // `objects/pack/` index list actually changed before giving up.
        if self.refresh_catalog_if_changed()? {
            match self.read_packed_local_arc(oid) {
                Ok(object) => {
                    super::bump_odb_object_read(object.kind);
                    return Ok((object, false));
                }
                Err(Error::MissingObject(missing)) if missing == oid => {}
                Err(error) => return Err(error),
            }
        }
        for alternate in &mut self.alternates {
            if alternate.refresh_catalog_if_changed()? {
                match alternate.read_packed_local_arc(oid) {
                    Ok(object) => {
                        super::bump_odb_object_read(object.kind);
                        return Ok((object, false));
                    }
                    Err(Error::MissingObject(missing)) if missing == oid => {}
                    Err(error) => return Err(error),
                }
            }
        }
        if self.db.borrow().promisor.is_none() {
            return Err(Error::MissingObject(oid));
        }
        let object = self.read_after_promisor_prefetch_arc(oid)?;
        super::bump_odb_object_read(object.kind);
        Ok((object, false))
    }

    fn read_after_promisor_prefetch_arc(&mut self, oid: Oid) -> Result<Arc<Object>, Error> {
        self.prefetch([oid])?;
        if let Some(object) =
            loose::read_bounded(&self.db.borrow().objects, oid, self.object_limit)?
        {
            return Ok(Arc::new(object));
        }
        self.read_packed_local_arc(oid)
    }

    fn read_packed_local_arc(&mut self, oid: Oid) -> Result<Arc<Object>, Error> {
        if let Some((id, object)) = self.cached_tip.take()
            && id == oid
        {
            return Ok(Arc::new(object));
        }
        if std::mem::take(&mut self.stream_tip)
            && self.catalog.is_none()
            && let Ok(Some(object)) = self.read_tip(oid)
        {
            self.cached_tip = Some((oid, object.clone()));
            return Ok(Arc::new(object));
        }
        let limit = self.object_limit;
        let verify = self.verify_packs;
        self.with_points(|db, catalog| {
            let catalog = catalog.ok_or(Error::MissingObject(oid))?;
            let (slot, entry) = catalog.lookup(oid)?.ok_or(Error::MissingObject(oid))?;
            if verify {
                catalog.open_pack(slot)?.verify()?;
            }
            let object = Self::resolve_entry(
                Some(db),
                catalog,
                slot,
                entry,
                BaseCache::Session,
                None,
                limit,
            )?
            .object;
            Ok(object)
        })
    }

    /// Use the same no-follow fanout snapshot as payload reads. On a pack
    /// miss always recheck the loose path, including newly created shards.
    pub(crate) fn may_be_loose(&mut self, oid: Oid) -> bool {
        if !self.shards().contains(oid) {
            return false;
        }
        if self.disable_loose_bloom {
            return true;
        }
        let blooms = self
            .loose_blooms
            .get_or_insert_with(LooseShardBloomCache::new);
        blooms.populate_on_miss(&self.db.borrow().objects, oid);
        blooms.may_contain(oid)
    }

    /// Resolve a packed-only header `(ObjectKind, uncompressed_size)` across
    /// primary and alternate stores, refusing to shortcut when any store may
    /// hold a loose copy of `oid` (so loose blobs in primary or alternate
    /// stores always undergo full payload authentication).
    pub(crate) fn read_packed_header(
        &mut self,
        oid: Oid,
    ) -> Result<Option<(ObjectKind, u64)>, Error> {
        if oid.kind() != self.db.borrow().kind {
            return Err(Error::Malformed("object ID for this repository"));
        }
        if self.may_be_loose(oid) {
            return Ok(None);
        }
        super::count_work(|w| w.header_lookups += 1);
        let mut header = self.local_packed_header(oid)?;
        for alternate in &mut self.alternates {
            if header.is_some() {
                break;
            }
            if alternate.may_be_loose(oid) {
                return Ok(None);
            }
            header = alternate.local_packed_header(oid)?;
        }
        let Some((kind, size)) = header else {
            return Ok(None);
        };
        if let Some(cap) = self.object_limit
            && size > cap as u64
        {
            return Err(Error::Limit("object size"));
        }
        Ok(Some((kind, size)))
    }

    fn local_packed_header(&mut self, oid: Oid) -> Result<Option<(ObjectKind, u64)>, Error> {
        self.with_points(|db, catalog| {
            let Some(catalog) = catalog else {
                return Ok(None);
            };
            let Some((slot, entry)) = catalog.lookup_entry(oid, false)? else {
                return Ok(None);
            };
            catalog.resolve_header(db, slot, entry).map(Some)
        })
    }

    pub(crate) fn read_header(&mut self, oid: Oid) -> Result<(ObjectKind, u64), Error> {
        let oid = self.replacement_oid(oid)?;
        if oid.kind() != self.db.borrow().kind {
            return Err(Error::Malformed("object ID for this repository"));
        }
        super::count_work(|w| w.header_lookups += 1);
        let (mut header, local_probed) = self.local_header_fast(oid)?;
        // Alternates are bounded by `alternates::MAX_STORES` (256), so a
        // 256-bit stack mask avoids heap allocation on every lookup.
        let mut alt_probed = [0u64; 4];
        if header.is_none() {
            for (idx, alternate) in self.alternates.iter_mut().enumerate() {
                let (alt_header, probed) = alternate.local_header_fast(oid)?;
                if probed && idx < 256 {
                    alt_probed[idx / 64] |= 1u64 << (idx % 64);
                }
                if alt_header.is_some() {
                    header = alt_header;
                    break;
                }
            }
        }
        // Only after local packs and every alternate's fast loose+packed pass
        // have missed do we recheck loose storage for concurrently created
        // loose objects or newly materialized fanout shards.
        if header.is_none() {
            if !local_probed {
                header = self.retry_loose_header_on_miss(oid)?;
            }
            if header.is_none() {
                for (idx, alternate) in self.alternates.iter_mut().enumerate() {
                    let already_probed =
                        idx < 256 && (alt_probed[idx / 64] & (1u64 << (idx % 64))) != 0;
                    if !already_probed {
                        header = alternate.retry_loose_header_on_miss(oid)?;
                        if header.is_some() {
                            break;
                        }
                    }
                }
            }
            if header.is_none() && self.refresh_catalog_if_changed()? {
                header = self.local_packed_header(oid)?;
            }
            if header.is_none() {
                for alternate in &mut self.alternates {
                    if alternate.refresh_catalog_if_changed()? {
                        header = alternate.local_packed_header(oid)?;
                        if header.is_some() {
                            break;
                        }
                    }
                }
            }
        }
        if header.is_none() && self.db.borrow().promisor.is_some() {
            self.prefetch([oid])?;
            let (fetched, probed) = self.local_header_fast(oid)?;
            header = match fetched {
                Some(h) => Some(h),
                None if !probed => self.retry_loose_header_on_miss(oid)?,
                None => None,
            };
        }
        let (kind, size) = header.ok_or(Error::MissingObject(oid))?;
        // The default limit bounds pack reconstruction. A staged loose
        // blob header can describe a larger file without allocating its body.
        if let Some(cap) = self.object_limit
            && size > cap as u64
        {
            return Err(Error::Limit("object size"));
        }
        Ok((kind, size))
    }

    /// Fast local header lookup: checks pre-existing loose shards (or the
    /// cold 1-2 probe shortcut) and local packs, without performing a post-miss
    /// loose fallback. Returns `(header, probed_loose)`.
    fn local_header_fast(&mut self, oid: Oid) -> Result<(Option<(ObjectKind, u64)>, bool), Error> {
        // On the first 1-2 header lookups of a cold session (e.g. `rev-parse`,
        // `for-each-ref --count=100` where all refs share a few commits), avoid
        // paying 4 syscalls (`openat(".")` + 2x `getdents64` + `close`) to scan
        // `objects/` when a single direct `loose_header` probe is 1 syscall.
        let probe = if self.loose_shards.is_none() && self.header_loose_probes < 2 {
            self.header_loose_probes += 1;
            true
        } else {
            self.may_be_loose(oid)
        };
        if probe && let Some(header) = self.db.borrow().loose_header(oid)? {
            return Ok((Some(header), true));
        }
        let packed = self.local_packed_header(oid)?;
        Ok((packed, probe))
    }

    /// Deferred loose-header recheck executed only on a true miss across local
    /// packs and all alternates, preserving visibility of concurrently written
    /// loose objects and updating cached shard/Bloom state on hit.
    fn retry_loose_header_on_miss(&mut self, oid: Oid) -> Result<Option<(ObjectKind, u64)>, Error> {
        let header = self.db.borrow().loose_header(oid)?;
        if header.is_some() {
            if let Some(shards) = &mut self.loose_shards {
                shards.mark(oid.as_bytes()[0]);
            }
            if let Some(blooms) = &mut self.loose_blooms {
                blooms.record_present(oid);
            }
        }
        Ok(header)
    }

    fn has_local_packs(&mut self) -> Result<bool, Error> {
        self.with_points(|_, catalog| Ok(catalog.is_some()))
    }

    fn invalidate_catalog(&mut self) {
        self.catalog = None;
        self.pack_dir_stamp = None;
        self.racy_pack_dir_checked = false;
    }

    /// Check whether `objects/pack` or its MIDX publication files changed since
    /// the cached catalog was discovered (for example from a concurrent repack,
    /// fetch, or MIDX replacement/chain growth). Uses O(1) metadata stamps so
    /// repeated misses against an unchanged store never enumerate `objects/pack`
    /// in O(N × P), and skips MIDX probes when `objects/pack` is unchanged and
    /// held no MIDX / `multi-pack-index.d` at discovery (with a one-shot
    /// per-stamp directory check guarding same-tick coarse-mtime additions).
    fn refresh_catalog_if_changed(&mut self) -> Result<bool, Error> {
        if self.pinned || self.catalog.is_none() {
            return Ok(false);
        }
        let pack_dir = {
            let db = self.db.borrow();
            db.objects
                .lstat(b"pack")?
                .filter(|meta| meta.kind == Kind::Dir)
                .map(FileStamp::from_meta)
        };
        if let Some(prev) = self.pack_dir_stamp
            && pack_dir == prev.pack_dir
            && self.racy_pack_dir_checked
        {
            if prev.midx.is_some() {
                let midx = self
                    .db
                    .borrow()
                    .objects
                    .lstat(b"pack/multi-pack-index")?
                    .map(FileStamp::from_meta);
                if midx != prev.midx {
                    self.invalidate_catalog();
                    return Ok(true);
                }
            }
            if prev.has_midx_dir || prev.midx_chain.is_some() {
                let midx_chain = self
                    .db
                    .borrow()
                    .objects
                    .lstat(b"pack/multi-pack-index.d/multi-pack-index-chain")?
                    .map(FileStamp::from_meta);
                if midx_chain != prev.midx_chain {
                    self.invalidate_catalog();
                    return Ok(true);
                }
            }
            return Ok(false);
        }
        let Some(pack_stamp) = pack_dir else {
            self.pack_dir_stamp = Some(PackDirStamp::default());
            self.racy_pack_dir_checked = true;
            return Ok(false);
        };
        let (changed, next_stamp) = {
            let db = self.db.borrow();
            let pack_anchor = match db.objects.sub(b"pack") {
                Ok(dir) => dir,
                Err(crate::Error::Io(err)) if err.kind() == std::io::ErrorKind::NotFound => {
                    self.pack_dir_stamp = Some(PackDirStamp::default());
                    self.racy_pack_dir_checked = true;
                    return Ok(false);
                }
                Err(err) => return Err(err.into()),
            };
            let entries = pack_anchor.read_dir_types(b"")?;
            let has_midx_entry = entries
                .iter()
                .any(|(name, _)| name.as_slice() == b"multi-pack-index");
            let has_midx_dir = entries
                .iter()
                .any(|(name, _)| name.as_slice() == b"multi-pack-index.d")
                && pack_anchor
                    .lstat(b"multi-pack-index.d")?
                    .is_some_and(|meta| meta.kind == Kind::Dir);
            let midx = if has_midx_entry {
                pack_anchor
                    .lstat(b"multi-pack-index")?
                    .map(FileStamp::from_meta)
            } else {
                None
            };
            let midx_chain = if has_midx_dir {
                pack_anchor
                    .lstat(b"multi-pack-index.d/multi-pack-index-chain")?
                    .map(FileStamp::from_meta)
            } else {
                None
            };
            let next_stamp = PackDirStamp {
                pack_dir: Some(pack_stamp),
                midx,
                has_midx_dir,
                midx_chain,
            };
            let midx_changed = self
                .pack_dir_stamp
                .is_some_and(|prev| prev.midx != midx || prev.midx_chain != midx_chain);
            let hash = db.kind;
            let catalog_changed = midx_changed
                || match &self.catalog {
                    None => false,
                    Some(None) => entries.iter().any(|(name, _)| {
                        valid_idx(name, hash)
                            || name.as_slice() == b"multi-pack-index"
                            || name.as_slice() == b"multi-pack-index.d"
                    }),
                    Some(Some(cat)) => {
                        let known_set: Option<HashSet<&[u8]>> = (cat.slots.len() > 16)
                            .then(|| cat.slots.iter().map(|s| s.idx_name.as_slice()).collect());
                        let mut any_new_idx = false;
                        for (name, _) in &entries {
                            if valid_idx(name, hash) {
                                let known = match &known_set {
                                    Some(set) => set.contains(name.as_slice()),
                                    None => cat.slots.iter().any(|slot| slot.idx_name == *name),
                                };
                                if !known {
                                    any_new_idx = true;
                                    break;
                                }
                            }
                        }
                        any_new_idx
                    }
                };
            (catalog_changed, next_stamp)
        };
        if changed {
            self.invalidate_catalog();
            return Ok(true);
        }
        self.pack_dir_stamp = Some(next_stamp);
        self.racy_pack_dir_checked = true;
        Ok(false)
    }

    /// Resolve a batch of `(oid, result_slot)` candidates against this store's
    /// local packs only, writing hits into `results[result_slot]` and returning
    /// the number of resolved entries.
    fn resolve_local_packed_candidates(
        &mut self,
        candidates: &mut [(Oid, usize)],
        results: &mut [Option<(ObjectKind, u64)>],
    ) -> Result<usize, Error> {
        if candidates.is_empty() || !self.has_local_packs()? {
            return Ok(0);
        }
        candidates.sort_unstable_by_key(|&(oid, _)| oid);
        let mut unique_oids: Vec<Oid> = Vec::with_capacity(candidates.len());
        let mut unique_groups: Vec<(usize, usize)> = Vec::with_capacity(candidates.len());
        {
            let mut start = 0usize;
            while start < candidates.len() {
                let oid = candidates[start].0;
                let mut end = start + 1;
                while end < candidates.len() && candidates[end].0 == oid {
                    end += 1;
                }
                unique_oids.push(oid);
                unique_groups.push((start, end));
                start = end;
            }
        }
        let unique_headers = self.resolve_packed_headers_sorted(&unique_oids)?;
        let mut resolved = 0usize;
        for ((start, end), header) in unique_groups.into_iter().zip(unique_headers) {
            if let Some(hdr) = header {
                resolved += end - start;
                for &(_, orig_idx) in &candidates[start..end] {
                    results[orig_idx] = Some(hdr);
                }
            }
        }
        Ok(resolved)
    }

    /// Resolve headers `(ObjectKind, uncompressed_size)` for a batch of exact OIDs
    /// in original request order using sorted/parallel `.idx` lookups and ascending
    /// pack-offset header resolution (zero CRC reads, zero payload inflation).
    pub(crate) fn read_headers_batch(
        &mut self,
        oids: &[Oid],
    ) -> Result<Vec<Option<(ObjectKind, u64)>>, Error> {
        if oids.is_empty() {
            return Ok(Vec::new());
        }
        let expected_kind = self.db.borrow().kind;
        let no_replacements = self.db.borrow().replacements.is_empty();
        let no_loose_shards = self.shards().is_empty();
        let mut results: Vec<Option<(ObjectKind, u64)>> = vec![None; oids.len()];
        let mut resolved_oids: Vec<Oid> = if no_replacements {
            Vec::new()
        } else {
            Vec::with_capacity(oids.len())
        };
        let mut loose_probed: Vec<bool> = if no_loose_shards {
            Vec::new()
        } else {
            vec![false; oids.len()]
        };
        let mut packed_candidates: Vec<(Oid, usize)> = Vec::with_capacity(oids.len());

        if no_replacements && no_loose_shards {
            for (i, &oid) in oids.iter().enumerate() {
                if oid.kind() != expected_kind {
                    return Err(Error::Malformed("object ID for this repository"));
                }
                packed_candidates.push((oid, i));
            }
            super::count_work(|w| w.header_lookups += oids.len());
        } else {
            for (i, &raw_oid) in oids.iter().enumerate() {
                let oid = if no_replacements {
                    raw_oid
                } else {
                    let r = self.replacement_oid(raw_oid)?;
                    resolved_oids.push(r);
                    r
                };
                if oid.kind() != expected_kind {
                    return Err(Error::Malformed("object ID for this repository"));
                }
                super::count_work(|w| w.header_lookups += 1);
                if !no_loose_shards && self.may_be_loose(oid) {
                    loose_probed[i] = true;
                    if let Some(header) = self.db.borrow().loose_header(oid)? {
                        results[i] = Some(header);
                        continue;
                    }
                }
                packed_candidates.push((oid, i));
            }
        }

        let mut unresolved = packed_candidates.len();
        unresolved -= self.resolve_local_packed_candidates(&mut packed_candidates, &mut results)?;

        if unresolved == 0 && self.object_limit.is_none() {
            return Ok(results);
        }

        let check_oids = if no_replacements {
            oids
        } else {
            &resolved_oids
        };

        // Fast-path batch resolution across alternates (pre-existing loose
        // shards + sorted/batched alternate pack lookups) BEFORE any post-miss
        // local loose recheck, so alternate-backed objects pay zero redundant
        // local ENOENT loose probes.
        //
        // Track per-alternate loose probes with a lazily allocated, compacted
        // 256-bit mask parallel to `remaining` (`MAX_STORES == 256`): 0 bytes
        // when alternates have no loose misses, and strictly O(|remaining|)
        // independent of alternate count otherwise (dropping resolved rows).
        let mut remaining: Vec<usize> = if unresolved > 0 {
            (0..check_oids.len())
                .filter(|&i| results[i].is_none())
                .collect()
        } else {
            Vec::new()
        };
        let mut alt_probed: Vec<[u64; 4]> = Vec::new();
        if unresolved > 0 && !self.alternates.is_empty() {
            let mut alt_candidates: Vec<(Oid, usize)> = Vec::with_capacity(remaining.len());
            for (alt_idx, alternate) in self.alternates.iter_mut().enumerate() {
                if remaining.is_empty() {
                    break;
                }
                let alt_no_loose = alternate.shards().is_empty();
                alt_candidates.clear();
                for (pos, &i) in remaining.iter().enumerate() {
                    let oid = check_oids[i];
                    if !alt_no_loose && alternate.may_be_loose(oid) {
                        if let Some(header) = alternate.db.loose_header(oid)? {
                            results[i] = Some(header);
                            unresolved -= 1;
                            continue;
                        }
                        if alt_idx < 256 {
                            if alt_probed.is_empty() {
                                alt_probed.resize(remaining.len(), [0u64; 4]);
                            }
                            alt_probed[pos][alt_idx / 64] |= 1u64 << (alt_idx % 64);
                        }
                    }
                    alt_candidates.push((oid, i));
                }
                unresolved -=
                    alternate.resolve_local_packed_candidates(&mut alt_candidates, &mut results)?;
                if unresolved == 0 {
                    remaining.clear();
                    alt_probed.clear();
                    break;
                }
                // Compact `remaining` and `alt_probed` together so resolved rows
                // drop their probe masks immediately.
                let mut write = 0usize;
                for read in 0..remaining.len() {
                    let orig_idx = remaining[read];
                    if results[orig_idx].is_none() {
                        remaining[write] = orig_idx;
                        if !alt_probed.is_empty() {
                            alt_probed[write] = alt_probed[read];
                        }
                        write += 1;
                    }
                }
                remaining.truncate(write);
                if !alt_probed.is_empty() {
                    alt_probed.truncate(write);
                }
            }
        }

        // Deferred fallbacks ONLY for true misses after local + all alternates'
        // fast paths: concurrent loose writes (local first, then alternates),
        // at-most-once catalog refresh per changed store, and promisor prefetch.
        if !remaining.is_empty() {
            let mut still_missing: Vec<(Oid, usize)> = Vec::new();
            for (pos, &i) in remaining.iter().enumerate() {
                let oid = check_oids[i];
                let mut header = if no_loose_shards || !loose_probed[i] {
                    self.retry_loose_header_on_miss(oid)?
                } else {
                    None
                };
                if header.is_none() {
                    let mask = alt_probed.get(pos).copied().unwrap_or([0u64; 4]);
                    for (alt_idx, alternate) in self.alternates.iter_mut().enumerate() {
                        let already_probed =
                            alt_idx < 256 && (mask[alt_idx / 64] & (1u64 << (alt_idx % 64))) != 0;
                        if !already_probed {
                            header = alternate.retry_loose_header_on_miss(oid)?;
                            if header.is_some() {
                                break;
                            }
                        }
                    }
                }
                if let Some(hdr) = header {
                    results[i] = Some(hdr);
                } else {
                    still_missing.push((oid, i));
                }
            }
            if !still_missing.is_empty() {
                if self.refresh_catalog_if_changed()? {
                    self.resolve_local_packed_candidates(&mut still_missing, &mut results)?;
                    still_missing.retain(|&(_, i)| results[i].is_none());
                }
                for alternate in &mut self.alternates {
                    if still_missing.is_empty() {
                        break;
                    }
                    if alternate.refresh_catalog_if_changed()? {
                        alternate
                            .resolve_local_packed_candidates(&mut still_missing, &mut results)?;
                        still_missing.retain(|&(_, i)| results[i].is_none());
                    }
                }
            }
            if !still_missing.is_empty() && self.db.borrow().promisor.is_some() {
                for (oid, i) in still_missing {
                    self.prefetch([oid])?;
                    let (fetched, probed) = self.local_header_fast(oid)?;
                    results[i] = match fetched {
                        Some(h) => Some(h),
                        None if !probed => self.retry_loose_header_on_miss(oid)?,
                        None => None,
                    };
                }
            }
        }

        if let Some(cap) = self.object_limit {
            for (_, size) in results.iter().flatten() {
                if *size > cap as u64 {
                    return Err(Error::Limit("object size"));
                }
            }
        }
        Ok(results)
    }

    /// Resolve packed headers for a strictly sorted, deduplicated slice of OIDs
    /// using sorted/parallel index lookup (`need_crc = false`) and ascending
    /// `(slot, offset)` pack header reads.
    fn resolve_packed_headers_sorted(
        &mut self,
        sorted_oids: &[Oid],
    ) -> Result<Vec<Option<(ObjectKind, u64)>>, Error> {
        let mut out: Vec<Option<(ObjectKind, u64)>> = vec![None; sorted_oids.len()];
        self.with_points(|db, catalog| {
            let Some(catalog) = catalog else {
                return Ok(());
            };
            // Phase 1: Batch index lookup in OID order (zero CRC reads).
            // Keep compact `(slot, offset, u_idx)` tuples (16 bytes vs 64 bytes for `Entry`).
            let mut located: Vec<(u32, u64, u32)> = Vec::with_capacity(sorted_oids.len());
            let mut remaining: Vec<(Oid, u32)> = sorted_oids
                .iter()
                .copied()
                .enumerate()
                .map(|(u_idx, oid)| (oid, u_idx as u32))
                .collect();
            if !catalog.midx.is_empty() {
                let mut base = 0usize;
                for layer_idx in 0..catalog.midx.len() {
                    if remaining.is_empty() {
                        break;
                    }
                    catalog.ensure_midx_open(layer_idx)?;
                    let layer_packs = catalog.midx[layer_idx].pack_names().len();
                    let ids_only: Vec<Oid> = remaining.iter().map(|&(id, _)| id).collect();
                    for _ in 0..ids_only.len() {
                        bump_pack_idx_search();
                    }
                    let hits = catalog.midx[layer_idx].find_sorted(&ids_only)?;
                    let mut next = Vec::new();
                    for ((oid, u_idx), hit) in remaining.into_iter().zip(hits) {
                        if let Some((local_slot, offset)) = hit {
                            located.push(((base + local_slot) as u32, offset, u_idx));
                        } else {
                            next.push((oid, u_idx));
                        }
                    }
                    remaining = next;
                    base += layer_packs;
                }
            }
            if !remaining.is_empty() {
                let use_bloom = catalog.probe_order.len() >= 2;
                for slot in catalog.probe_order.clone() {
                    if remaining.is_empty() {
                        break;
                    }
                    let mut bloom_skips = Vec::new();
                    let mut to_search = Vec::with_capacity(remaining.len());
                    if use_bloom && let PackBloom::Filter(bloom) = &catalog.slots[slot].bloom {
                        for (oid, u_idx) in remaining {
                            if bloom.may_contain(oid) {
                                to_search.push((oid, u_idx));
                            } else {
                                bump_pack_bloom_skip();
                                bloom_skips.push((oid, u_idx));
                            }
                        }
                    } else {
                        to_search = remaining;
                    }
                    if to_search.is_empty() {
                        remaining = bloom_skips;
                        continue;
                    }
                    if catalog.positional {
                        catalog.open_slot_index_positional(slot)?;
                    }
                    let mut search_misses = Vec::new();
                    if let Some(point) = &mut catalog.slots[slot].point {
                        let ids_only: Vec<Oid> = to_search.iter().map(|&(id, _)| id).collect();
                        for _ in 0..ids_only.len() {
                            bump_pack_idx_search();
                        }
                        let hits = point.find_sorted(&ids_only, false)?;
                        for ((oid, u_idx), hit) in to_search.into_iter().zip(hits) {
                            if let Some(entry) = hit {
                                located.push((slot as u32, entry.offset, u_idx));
                            } else {
                                search_misses.push((oid, u_idx));
                            }
                        }
                    } else {
                        for (oid, u_idx) in to_search {
                            let found = if let Some(index) = catalog.index(slot)? {
                                bump_pack_idx_search();
                                index.find(oid)?
                            } else {
                                None
                            };
                            if let Some(entry) = found {
                                located.push((slot as u32, entry.offset, u_idx));
                            } else {
                                search_misses.push((oid, u_idx));
                            }
                        }
                        if use_bloom
                            && matches!(catalog.slots[slot].bloom, PackBloom::Unbuilt)
                            && let Some(index) = catalog.slots[slot].index.as_deref()
                        {
                            catalog.slots[slot].bloom =
                                match OidBloom::from_pack_index(index, catalog.hash) {
                                    Some(bloom) => PackBloom::Filter(bloom),
                                    None => PackBloom::Bypass,
                                };
                        }
                    }
                    // Preserve strict ascending OID order across Bloom skips and
                    // index misses so the next slot's `find_sorted` stays valid.
                    if bloom_skips.is_empty() {
                        remaining = search_misses;
                    } else if search_misses.is_empty() {
                        remaining = bloom_skips;
                    } else {
                        let mut merged =
                            Vec::with_capacity(bloom_skips.len() + search_misses.len());
                        let (mut a, mut b) = (0usize, 0usize);
                        while a < bloom_skips.len() && b < search_misses.len() {
                            if bloom_skips[a].0 <= search_misses[b].0 {
                                merged.push(bloom_skips[a]);
                                a += 1;
                            } else {
                                merged.push(search_misses[b]);
                                b += 1;
                            }
                        }
                        merged.extend_from_slice(&bloom_skips[a..]);
                        merged.extend_from_slice(&search_misses[b..]);
                        remaining = merged;
                    }
                }
            }

            if located.is_empty() {
                return Ok(());
            }

            // Phase 2: Sort by ascending (slot, offset) so window fills stream
            // monotonically and OFS_DELTA bases resolve before their deltas.
            located.sort_unstable_by_key(|&(slot, offset, _)| (slot, offset));

            let mut start = 0usize;
            while start < located.len() {
                let slot = located[start].0 as usize;
                let mut end = start + 1;
                while end < located.len() && located[end].0 as usize == slot {
                    end += 1;
                }
                let slice = &located[start..end];
                start = end;

                let first_off = slice[0].1;
                let last_off = slice[slice.len() - 1].1;
                let span = last_off.saturating_sub(first_off);
                let avg_gap = span / (slice.len().max(1) as u64);

                // Only spawn parallel header workers on genuinely large pack spans
                // (>= 32 MiB and >= 1,024 lookups, e.g. Linux/VSCode). On smaller
                // spans, single-threaded ascending-offset streaming avoids thread
                // spawn and glibc arena mprotect overhead completely.
                #[cfg(unix)]
                let parallel = slice.len() >= 1024 && span >= 32 * 1024 * 1024;
                #[cfg(not(unix))]
                let parallel = false;

                if parallel {
                    #[cfg(unix)]
                    {
                        let workers = std::thread::available_parallelism()
                            .map_or(1, |n| n.get().min(8))
                            .min(slice.len() / 256);
                        if workers >= 2 {
                            let pack = catalog.open_pack(slot)?;
                            let mut readers = Vec::with_capacity(workers);
                            for _ in 0..workers {
                                readers.push(pack.header_only_reader(avg_gap)?);
                            }
                            let chunk_len = slice.len().div_ceil(workers);
                            let io_scope = crate::fsx::current_io_scope();
                            let run_chunk =
                                |mut pack: Pack, chunk: &[(u32, u64, u32)]| -> Result<HeaderWorkerBatch, Error> {
                                    let mut stream: Option<zlib_rs::Inflate> = None;
                                    let mut local_headers: HashMap<
                                        u64,
                                        ResolvedHeader,
                                        OdbKeyBuildHasher,
                                    > = HashMap::with_capacity_and_hasher(
                                        chunk.len().min(4096),
                                        OdbKeyBuildHasher,
                                    );
                                    let mut chain: Vec<(u64, usize, (u64, u64))> =
                                        Vec::with_capacity(16);
                                    let mut resolved = Vec::with_capacity(chunk.len());
                                    let mut deferred = Vec::new();
                                    for &(_, offset, u_idx) in chunk {
                                        let entry = Entry::from_offset(offset, None);
                                        match resolve_header_local_pack(
                                            &mut pack,
                                            entry,
                                            &mut stream,
                                            &mut local_headers,
                                            &mut chain,
                                        )? {
                                            Some(hdr) => {
                                                resolved.push((u_idx as usize, Some(hdr)));
                                            }
                                            None => {
                                                deferred.push((entry, u_idx as usize));
                                            }
                                        }
                                    }
                                    Ok((
                                        resolved,
                                        deferred,
                                        super::hotpath_counters(),
                                        odb_perf_counters(),
                                    ))
                                };
                            let mut chunks = slice.chunks(chunk_len);
                            let first_chunk = chunks.next().unwrap_or(&[]);
                            let mut reader_iter = readers.into_iter();
                            let first_reader = reader_iter.next();
                            let worker_results: Vec<Result<HeaderWorkerBatch, Error>> =
                                std::thread::scope(|scope| {
                                    let mut tasks = Vec::with_capacity(workers.saturating_sub(1));
                                    for (reader, chunk) in reader_iter.zip(chunks) {
                                        let io = io_scope.clone();
                                        tasks.push(std::thread::Builder::new().spawn_scoped(
                                            scope,
                                            move || {
                                                let _guard = crate::fsx::enter_io_scope(io);
                                                run_chunk(reader, chunk)
                                            },
                                        ));
                                    }
                                    let mut collected = Vec::with_capacity(workers);
                                    if let Some(reader) = first_reader {
                                        collected.push(run_chunk(reader, first_chunk));
                                    }
                                    for task in tasks {
                                        let handle = match task {
                                            Ok(h) => h,
                                            Err(e) => {
                                                collected.push(Err(Error::Io(e)));
                                                continue;
                                            }
                                        };
                                        match handle.join() {
                                            Ok(res) => collected.push(res),
                                            Err(_) => collected.push(Err(Error::Malformed(
                                                "pack header worker failed",
                                            ))),
                                        }
                                    }
                                    collected
                                });
                            let mut deferred_all = Vec::new();
                            for (idx, res) in worker_results.into_iter().enumerate() {
                                let (resolved, deferred, hot, perf) = res?;
                                // Chunk 0 ran on the main thread whose counters are already live.
                                if idx > 0 {
                                    super::count_work(|w| {
                                        w.pack_headers += hot.pack_headers;
                                        w.delta_header_bytes += hot.delta_header_bytes;
                                    });
                                    add_scan_perf(&perf);
                                }
                                for (u_idx, hdr) in resolved {
                                    out[u_idx] = hdr;
                                }
                                deferred_all.extend(deferred);
                            }
                            for (entry, u_idx) in deferred_all {
                                out[u_idx] = Some(catalog.resolve_header(db, slot, entry)?);
                            }
                            continue;
                        }
                    }
                }

                if slice.len() >= 16 {
                    catalog.open_pack(slot)?.configure_header_batch(avg_gap);
                }
                for &(_, offset, u_idx) in slice {
                    let entry = Entry::from_offset(offset, None);
                    out[u_idx as usize] = Some(catalog.resolve_header(db, slot, entry)?);
                }
            }
            Ok(())
        })?;
        Ok(out)
    }

    /// Pre-locate a batch of exact OIDs in local packs (`need_crc = true`) using
    /// sorted/parallel `.idx` lookup so `cat-file --batch` avoids random `.idx`
    /// syscalls while still streaming full payloads one object at a time.
    pub(crate) fn batch_locate_packed_for_read(
        &mut self,
        oids: &[Oid],
    ) -> Result<Vec<Option<(usize, Entry)>>, Error> {
        if oids.is_empty() || !self.db.borrow().replacements.is_empty() {
            return Ok(vec![None; oids.len()]);
        }
        let shards = self.shards();
        let mut out = vec![None; oids.len()];
        let mut candidates: Vec<(Oid, usize)> = Vec::with_capacity(oids.len());
        for (i, &oid) in oids.iter().enumerate() {
            if shards.contains(oid) {
                continue;
            }
            candidates.push((oid, i));
        }
        if candidates.is_empty() {
            return Ok(out);
        }
        candidates.sort_unstable_by_key(|&(oid, _)| oid);
        let mut unique_oids: Vec<Oid> = Vec::with_capacity(candidates.len());
        let mut unique_groups: Vec<(usize, usize)> = Vec::with_capacity(candidates.len());
        {
            let mut start = 0usize;
            while start < candidates.len() {
                let oid = candidates[start].0;
                let mut end = start + 1;
                while end < candidates.len() && candidates[end].0 == oid {
                    end += 1;
                }
                unique_oids.push(oid);
                unique_groups.push((start, end));
                start = end;
            }
        }
        let located_unique = self.with_points(|_, catalog| {
            let mut hits_out: Vec<Option<(usize, Entry)>> = vec![None; unique_oids.len()];
            let Some(catalog) = catalog else {
                return Ok(hits_out);
            };
            let mut remaining: Vec<(Oid, usize)> = unique_oids
                .iter()
                .copied()
                .enumerate()
                .map(|(u_idx, oid)| (oid, u_idx))
                .collect();
            if !catalog.midx.is_empty() {
                let mut base = 0usize;
                for layer_idx in 0..catalog.midx.len() {
                    if remaining.is_empty() {
                        break;
                    }
                    catalog.ensure_midx_open(layer_idx)?;
                    let layer_packs = catalog.midx[layer_idx].pack_names().len();
                    let ids_only: Vec<Oid> = remaining.iter().map(|&(id, _)| id).collect();
                    let hits = catalog.midx[layer_idx].find_sorted(&ids_only)?;
                    let mut next = Vec::new();
                    for ((oid, u_idx), hit) in remaining.into_iter().zip(hits) {
                        if let Some((local_slot, offset)) = hit {
                            let slot = base + local_slot;
                            let entry = catalog.at(slot, offset, Some(oid))?;
                            hits_out[u_idx] = Some((slot, entry));
                        } else {
                            next.push((oid, u_idx));
                        }
                    }
                    remaining = next;
                    base += layer_packs;
                }
            }
            for slot in catalog.probe_order.clone() {
                if remaining.is_empty() {
                    break;
                }
                if catalog.positional {
                    catalog.open_slot_index_positional(slot)?;
                }
                let mut next = Vec::new();
                if let Some(point) = &mut catalog.slots[slot].point {
                    let ids_only: Vec<Oid> = remaining.iter().map(|&(id, _)| id).collect();
                    let hits = point.find_sorted(&ids_only, true)?;
                    for ((oid, u_idx), hit) in remaining.into_iter().zip(hits) {
                        if let Some(entry) = hit {
                            hits_out[u_idx] = Some((slot, entry));
                        } else {
                            next.push((oid, u_idx));
                        }
                    }
                } else {
                    for (oid, u_idx) in remaining {
                        if let Some(index) = catalog.index(slot)?
                            && let Some(entry) = index.find(oid)?
                        {
                            hits_out[u_idx] = Some((slot, entry));
                        } else {
                            next.push((oid, u_idx));
                        }
                    }
                }
                remaining = next;
            }
            Ok(hits_out)
        })?;
        for ((start, end), hit) in unique_groups.into_iter().zip(located_unique) {
            if let Some(loc) = hit {
                for &(_, orig_idx) in &candidates[start..end] {
                    out[orig_idx] = Some(loc);
                }
            }
        }
        Ok(out)
    }

    /// Read a previously located packed object, falling back to `self.read(oid)`
    /// if the catalog was refreshed or the pack retired concurrently.
    pub(crate) fn read_located_packed(
        &mut self,
        oid: Oid,
        slot: usize,
        entry: Entry,
    ) -> Result<Object, Error> {
        let limit = self.object_limit;
        let verify = self.verify_packs;
        let attempt = if let Some(Some(catalog)) = self.catalog.as_mut()
            && slot < catalog.slots.len()
        {
            let db = self.db.borrow();
            let res: Result<Object, CatalogError> = (|| {
                if verify {
                    catalog.open_pack(slot)?.verify()?;
                }
                let resolved = Self::resolve_entry(
                    Some(db),
                    catalog,
                    slot,
                    entry,
                    BaseCache::Session,
                    None,
                    limit,
                )?;
                Ok(Arc::unwrap_or_clone(resolved.object))
            })();
            Some(res)
        } else {
            None
        };
        match attempt {
            Some(Ok(object)) => {
                super::bump_odb_object_read(object.kind);
                Ok(object)
            }
            Some(Err(CatalogError::Store(err))) => Err(err),
            Some(Err(CatalogError::Unavailable(_))) | None => self.read(oid),
        }
    }

    /// Only local loose copies need a durability barrier at checkout.
    pub(crate) fn read_with_origin(&mut self, oid: Oid) -> Result<(Object, bool), Error> {
        let (object, loose) = self.read_arc_with_origin(oid)?;
        Ok((Arc::unwrap_or_clone(object), loose))
    }

    pub(crate) fn read_packed(&mut self, oid: Oid) -> Result<Object, Error> {
        match self.read_packed_local(oid) {
            Err(Error::MissingObject(missing)) if missing == oid => {
                if let Some(object) = self.read_alternate(oid)? {
                    return Ok(object);
                }
                if self.db.borrow().promisor.is_none() {
                    return Err(Error::MissingObject(oid));
                }
                self.read_after_promisor_prefetch_arc(oid)
                    .map(Arc::unwrap_or_clone)
            }
            result => result,
        }
    }

    pub(crate) fn prefetch(&mut self, ids: impl IntoIterator<Item = Oid>) -> Result<(), Error> {
        if self.db.borrow().promisor.is_none() {
            return Ok(());
        }
        // Another process may already have installed a promised pack.
        self.catalog = None;
        self.pack_dir_stamp = None;
        self.racy_pack_dir_checked = false;
        self.loose_shards = None;
        self.loose_blooms = None;
        let mut missing = BTreeSet::new();
        for oid in ids {
            if !self.contains_local(oid)? {
                missing.insert(oid);
            }
        }
        if let Some(repo) = &self.db.borrow().promisor {
            crate::transport::promisor::fetch_missing(repo, missing)?;
        }
        self.catalog = None;
        self.pack_dir_stamp = None;
        self.racy_pack_dir_checked = false;
        self.loose_shards = None;
        self.loose_blooms = None;
        Ok(())
    }

    /// Delta records inherit their base type. For type-only formatting
    /// follow offset headers without inflating payloads. Reference deltas
    /// can cross packs, so leave them to the full resolver.
    /// Whether a local pack lists `oid`. Unlike [`Self::packed_kind`] this
    /// reads no pack data, so it suits only IDs whose kind is known.
    pub(crate) fn is_packed(&mut self, oid: Oid) -> Result<bool, Error> {
        self.with_points(|_, catalog| {
            Ok(match catalog {
                Some(catalog) => catalog.contains(oid)?,
                None => false,
            })
        })
    }

    pub(crate) fn packed_kind(&mut self, oid: Oid) -> Result<Option<ObjectKind>, Error> {
        self.with_points(|_, catalog| {
            let Some(catalog) = catalog else {
                return Ok(None);
            };
            let Some((slot, mut entry)) = catalog.lookup(oid)? else {
                return Ok(None);
            };
            for _ in 0..=DELTA_LIMIT {
                match catalog.open_pack(slot)?.point_kind(entry)? {
                    pack::Kind::Object(kind) => return Ok(Some(kind)),
                    pack::Kind::Offset(off) => entry = catalog.at(slot, off, None)?,
                    pack::Kind::Reference(_) => return Ok(None),
                }
            }
            Err(Error::Limit("delta depth").into())
        })
    }

    /// Authenticate an existing blob for connectivity without materializing
    /// the final payload. Preserve loose precedence and the ordinary resolver
    /// for alternates, replacements and cross-pack dependencies.
    pub(crate) fn verify_packed_blob(&mut self, oid: Oid) -> Result<bool, Error> {
        self.stream_packed_blob(oid, &mut std::io::sink())
    }

    /// The catalog is only a scheduling hint. Keep the original order
    /// on discovery or lookup failures: the authoritative resolver can
    /// still satisfy loose objects without consulting any pack.
    pub(crate) fn order_by_pack<E>(
        &mut self,
        ids: &mut [Oid],
        mut check: impl FnMut() -> Result<(), E>,
    ) -> Result<(), E> {
        let mut jobs = Vec::with_capacity(ids.len());
        for chunk in ids.chunks(128) {
            check()?;
            let Ok(keys) = self.pack_positions(chunk) else {
                return Ok(());
            };
            jobs.extend(keys.into_iter().zip(chunk.iter().copied()));
        }
        check()?;
        jobs.sort_unstable();
        let mut previous = None;
        let mut packed = 0;
        let mut rewinds = 0;
        for (id, (position, scheduled)) in ids.iter_mut().zip(jobs) {
            if position.0 != usize::MAX {
                packed += 1;
                rewinds += usize::from(previous.is_some_and(|last| last > position));
                previous = Some(position);
            }
            *id = scheduled;
        }
        super::count_work(|work| {
            work.pack_ordered_objects += packed;
            work.pack_order_rewinds += rewinds;
        });
        Ok(())
    }

    pub(crate) fn reader_lanes(&self, maximum: usize) -> usize {
        let mut any_opened = self.catalog.is_some();
        let mut slots = match &self.catalog {
            Some(Some(catalog)) => catalog.slots.len(),
            Some(None) | None => 0,
        };
        for alternate in &self.alternates {
            if let Some(cat) = &alternate.catalog {
                any_opened = true;
                if let Some(catalog) = cat {
                    slots = slots.saturating_add(catalog.slots.len());
                }
            }
        }
        if !any_opened {
            return 1;
        }
        let budget = reader_budget(crate::fsx::descriptor_limit(), slots);
        std::thread::available_parallelism().map_or(1, |n| n.get().min(maximum).min(budget))
    }

    fn pack_positions(&mut self, ids: &[Oid]) -> Result<Vec<(usize, u64)>, Error> {
        let mut positions = vec![(usize::MAX, 0u64); ids.len()];
        let mut remaining = ids.len();
        self.fill_local_pack_positions(0, ids, &mut positions, &mut remaining)?;
        for (alt_idx, alternate) in self.alternates.iter_mut().enumerate() {
            if remaining == 0 {
                break;
            }
            alternate.fill_local_pack_positions(
                alt_idx + 1,
                ids,
                &mut positions,
                &mut remaining,
            )?;
        }
        Ok(positions)
    }

    fn fill_local_pack_positions(
        &mut self,
        store_idx: usize,
        ids: &[Oid],
        positions: &mut [(usize, u64)],
        remaining: &mut usize,
    ) -> Result<(), Error> {
        if *remaining == 0 {
            return Ok(());
        }
        let store_prefix = store_idx << 16;
        self.with_points(|_, mut catalog| {
            let Some(c) = catalog.as_deref_mut() else {
                return Ok(());
            };
            for (pos, &id) in positions.iter_mut().zip(ids) {
                if pos.0 != usize::MAX {
                    continue;
                }
                if let Some((slot, e)) = c.lookup(id)? {
                    // `PACK_LIMIT` is 4,096 (< 2^16) and `MAX_STORES` is 256,
                    // so `(store_idx << 16) | slot` uniquely identifies every
                    // `(store, pack_slot)` pair without colliding with `usize::MAX`.
                    *pos = (store_prefix | (slot & 0xffff), e.offset);
                    *remaining -= 1;
                    if *remaining == 0 {
                        break;
                    }
                }
            }
            Ok(())
        })
    }

    /// The destination must be discardable on error (including a late hash
    /// mismatch). Return whether the object needs a loose durability barrier.
    pub(crate) fn checkout_blob(
        &mut self,
        oid: Oid,
        out: &mut dyn std::io::Write,
    ) -> Result<bool, Error> {
        if self.replacement_oid(oid)? == oid {
            // Count authenticated streams like read_with_origin below. The
            // fallback already accounts for its own read.
            if self.may_be_loose(oid) && loose::stream_blob(&self.db.borrow().objects, oid, out)? {
                super::bump_odb_object_read(ObjectKind::Blob);
                return Ok(true);
            }
            match self.stream_packed_blob_status(oid, out)? {
                StreamPackedBlob::Streamed => {
                    super::bump_odb_object_read(ObjectKind::Blob);
                    return Ok(false);
                }
                StreamPackedBlob::NeedsFallback => {}
                StreamPackedBlob::NotFound => {
                    for alternate in &mut self.alternates {
                        if alternate.may_be_loose(oid) {
                            if loose::stream_blob(&alternate.db.objects, oid, out)? {
                                super::bump_odb_object_read(ObjectKind::Blob);
                                return Ok(false);
                            }
                            break;
                        }
                        match alternate.stream_packed_blob_status(oid, out)? {
                            StreamPackedBlob::Streamed => {
                                super::bump_odb_object_read(ObjectKind::Blob);
                                return Ok(false);
                            }
                            StreamPackedBlob::NotFound => {}
                            StreamPackedBlob::NeedsFallback => break,
                        }
                    }
                }
            }
        }
        // Replacements, alternate stores and reference deltas use the
        // ordinary bounded resolver, including its concurrent-writer retry.
        let (object, loose) = self.read_with_origin(oid)?;
        if object.kind != ObjectKind::Blob {
            return Err(Error::Malformed("checkout blob type"));
        }
        out.write_all(&object.data)?;
        Ok(loose)
    }

    /// Authenticate a stored blob without returning its content. A file's
    /// delta chain rarely serves another file, so large images of it are
    /// not kept: they would dominate the memory of an otherwise streamed add.
    pub(crate) fn authenticate_large_blob(&mut self, oid: Oid) -> Result<(), Error> {
        self.limit_delta_cache()?;
        self.checkout_blob(oid, &mut std::io::sink()).map(drop)
    }

    fn limit_delta_cache(&mut self) -> Result<(), Error> {
        self.with_points(|_, catalog| {
            if let Some(catalog) = catalog {
                catalog.delta_cache.max_bytes = SHARED_BASE_MIN;
            }
            Ok(())
        })?;
        for alternate in &mut self.alternates {
            alternate.limit_delta_cache()?;
        }
        Ok(())
    }

    fn stream_packed_blob(
        &mut self,
        oid: Oid,
        out: &mut dyn std::io::Write,
    ) -> Result<bool, Error> {
        Ok(matches!(
            self.stream_packed_blob_status(oid, out)?,
            StreamPackedBlob::Streamed
        ))
    }

    fn stream_packed_blob_status(
        &mut self,
        oid: Oid,
        out: &mut dyn std::io::Write,
    ) -> Result<StreamPackedBlob, Error> {
        if self.replacement_oid(oid)? != oid
            || self.may_be_loose(oid)
            || self.verify_packs
            || self.object_limit.is_some()
        {
            return Ok(StreamPackedBlob::NeedsFallback);
        }
        self.with_points(|db, catalog| {
            let Some(catalog) = catalog else {
                return Ok(StreamPackedBlob::NotFound);
            };
            let Some((slot, entry)) = catalog.lookup(oid)? else {
                return Ok(StreamPackedBlob::NotFound);
            };
            let mut decode = catalog.decode.take().unwrap_or_default();
            let direct =
                catalog
                    .open_pack(slot)?
                    .stream_direct_blob(entry, oid, &mut decode, out)?;
            catalog.decode = Some(decode);
            if direct.is_some() {
                return Ok(StreamPackedBlob::Streamed);
            }
            let (kind, delta) = catalog.read(slot, entry, None)?;
            let pack::Kind::Offset(offset) = kind else {
                return Ok(StreamPackedBlob::NeedsFallback);
            };
            let base = catalog.at(slot, offset, None)?;
            let resolved = Self::resolve_entry(
                Some(db),
                catalog,
                slot,
                base,
                BaseCache::Connectivity,
                None,
                None,
            )?;
            if resolved.depth >= DELTA_LIMIT {
                return Err(Error::Limit("delta depth").into());
            }
            if resolved.delta_bytes + delta.len() > DELTA_BUDGET {
                return Err(Error::Limit("delta chain instructions").into());
            }
            if resolved.object.kind != ObjectKind::Blob {
                return Ok(StreamPackedBlob::NeedsFallback);
            }
            pack::stream_blob_delta(oid, &resolved.object.data, &delta, out)?;
            Ok(StreamPackedBlob::Streamed)
        })
    }

    pub(crate) fn contains_local(&mut self, oid: Oid) -> Result<bool, Error> {
        let db = self.db.borrow();
        if oid.kind() != db.kind {
            return Err(Error::Malformed("object ID for this repository"));
        }
        if self.shards().contains(oid)
            && self
                .db
                .borrow()
                .objects
                .lstat(&loose_path(oid)?)?
                .is_some_and(|meta| matches!(meta.kind, Kind::File { .. }) && meta.len > 0)
        {
            return Ok(true);
        }
        if self.with_points(|_, catalog| {
            Ok(match catalog {
                Some(catalog) => catalog.lookup(oid)?.is_some(),
                None => false,
            })
        })? {
            return Ok(true);
        }
        for alternate in &mut self.alternates {
            if alternate.contains_local(oid)? {
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// The disk-usage pass authenticates a positional record's exact
    /// compressed interval by CRC. Other storage still needs a normal read.
    pub(crate) fn positional_record(&mut self, oid: Oid) -> Result<bool, Error> {
        if !self.db.borrow().local_only() || self.may_be_loose(oid) {
            return Ok(false);
        }
        self.with_points(|_, catalog| {
            let Some(catalog) = catalog else {
                return Ok(false);
            };
            Ok(catalog.lookup(oid)?.is_some_and(|(slot, entry)| {
                catalog.slots[slot].point.is_some() && entry.has_crc()
            }))
        })
    }

    /// Bytes `oid` occupies in storage: the loose file length, or the length
    /// of its packed record including the record header. Loose copies take
    /// precedence, as they do for reads. Returns `None` for an absent object.
    pub(crate) fn disk_size(&mut self, oid: Oid) -> Result<Option<u64>, Error> {
        let db = self.db.borrow();
        if oid.kind() != db.kind {
            return Err(Error::Malformed("object ID for this repository"));
        }
        if self.shards().contains(oid)
            && let Some(meta) = self.db.borrow().objects.lstat(&loose_path(oid)?)?
            && matches!(meta.kind, Kind::File { .. })
        {
            return Ok(Some(meta.len));
        }
        let local = self.with_points(|_, catalog| {
            let Some(catalog) = catalog else {
                return Ok(None);
            };
            let Some((slot, entry)) = catalog.lookup(oid)? else {
                return Ok(None);
            };
            if catalog.positional
                && catalog.slots[slot].point.is_none()
                && catalog.slots[slot].index.is_none()
            {
                catalog.open_slot_index_positional(slot)?;
            }
            if catalog.slots[slot].point.is_some() {
                // The sorted forward index has no record lengths. Use the
                // optional reverse table or measure just this zlib stream.
                let pack_end = catalog.open_pack(slot)?.data_end();
                let end = catalog.slots[slot]
                    .point
                    .as_mut()
                    .ok_or(Error::Malformed("pack index slot"))?
                    .record_end(&catalog.pack_dir, entry.offset, pack_end)?;
                let mut decode = catalog.decode.take().unwrap_or_default();
                let len = catalog
                    .open_pack(slot)?
                    .point_record_size(entry, end, &mut decode)?;
                catalog.decode = Some(decode);
                return Ok(Some(len));
            }
            let end = match catalog.index(slot)? {
                Some(index) => index.at(entry.offset)?.end(),
                None => None,
            };
            let end = match end {
                Some(end) => end,
                None => catalog.open_pack(slot)?.data_end(),
            };
            end.checked_sub(entry.offset)
                .map(Some)
                .ok_or_else(|| Error::Malformed("pack record bounds").into())
        })?;
        if local.is_some() {
            return Ok(local);
        }
        for alternate in &mut self.alternates {
            if let Some(size) = alternate.disk_size(oid)? {
                return Ok(Some(size));
            }
        }
        Ok(None)
    }

    /// Read a packed object from this repository's own object directory,
    /// without consulting alternates or promisors.
    /// Resolution and peeling may read the same tip twice. Avoid loading
    /// an entire MIDX to verify that one object in a graph-backed walk.
    pub(crate) fn for_graph_tip(db: D) -> Self {
        let mut session = Self::new(db);
        session.stream_tip = true;
        session
    }

    fn read_tip(&self, oid: Oid) -> Result<Option<Object>, Error> {
        let db = self.db.borrow();
        if db
            .objects
            .lstat(b"pack/multi-pack-index")?
            .is_none_or(|m| m.len >= 1024 * 1024)
        {
            return Ok(None);
        }
        let Some(mut catalog) = Catalog::open_with_midx(&db.objects, db.kind, false, false)? else {
            return Ok(None);
        };
        let Some((name, offset)) = Midx::stream_find(&catalog.pack_dir, oid, PACK_LIMIT)? else {
            return Ok(None);
        };
        let Some(slot) = catalog.slots.iter().position(|s| s.idx_name == name) else {
            return Ok(None);
        };
        let entry = catalog.at(slot, offset, Some(oid)).map_err(Error::from)?;
        // Only closed, indexed packs qualify. Retry via normal discovery if
        // the pack disappeared or a reference delta needs an external base.
        let resolved = Self::resolve_entry(
            None,
            &mut catalog,
            slot,
            entry,
            BaseCache::None,
            None,
            self.object_limit,
        )
        .map_err(Error::from)?;
        Ok(Some(Arc::unwrap_or_clone(resolved.object)))
    }

    pub(crate) fn read_packed_local(&mut self, oid: Oid) -> Result<Object, Error> {
        if let Some((id, object)) = self.cached_tip.take()
            && id == oid
        {
            return Ok(object);
        }
        if std::mem::take(&mut self.stream_tip)
            && self.catalog.is_none()
            && let Ok(Some(object)) = self.read_tip(oid)
        {
            self.cached_tip = Some((oid, object.clone()));
            return Ok(object);
        }
        let limit = self.object_limit;
        let verify = self.verify_packs;
        self.with_points(|db, catalog| {
            let catalog = catalog.ok_or(Error::MissingObject(oid))?;
            let (slot, entry) = catalog.lookup(oid)?.ok_or(Error::MissingObject(oid))?;
            if verify {
                catalog.open_pack(slot)?.verify()?;
            }
            let object = Self::resolve_entry(
                Some(db),
                catalog,
                slot,
                entry,
                BaseCache::Session,
                None,
                limit,
            )?
            .object;
            Ok(Arc::unwrap_or_clone(object))
        })
    }

    /// Read those of the `wanted` commits that are stored near each other in
    /// a local pack, and take them out of the set. History that is walked
    /// together is usually packed together, so each index lookup also tries
    /// the records after its own. Such a record has no index entry to trust:
    /// it is identified by hashing its content. The rest stay in `wanted`.
    pub(crate) fn read_packed_commits(
        &mut self,
        wanted: &mut BTreeSet<Oid>,
        order: impl IntoIterator<Item = Oid>,
        mut visit: impl FnMut(Oid, &[u8]) -> Result<bool, Error>,
    ) -> Result<bool, Error> {
        /// Results held before they are handed out.
        const BATCH: usize = 1024;
        let mut scratch = Vec::with_capacity(1024);
        for oid in order {
            if !wanted.contains(&oid) {
                continue;
            }
            let mut next = None;
            loop {
                let remaining_target = wanted.len();
                // For small seed sets (e.g. merge-base checking 2-4 tips),
                // scanning 32 unrelated commits inflates & hashes far more
                // than 1 direct `.idx` lookup costs.
                let max_misses = if remaining_target <= 8 { 4 } else { 32 };
                let (found, resume) = self.with_points(|db, catalog| {
                    let mut found: Vec<(Oid, Vec<u8>)> = Vec::new();
                    let Some(catalog) = catalog else {
                        return Ok((found, None));
                    };
                    let (slot, mut offset) = match next {
                        Some(at) => at,
                        None => match catalog.lookup(oid)? {
                            Some((slot, entry)) if catalog.slots[slot].point.is_some() => {
                                (slot, entry.offset)
                            }
                            _ => return Ok((found, None)),
                        },
                    };
                    let mut misses = 0;
                    let mut unique_hits = 0usize;
                    let mut batch_seen: HashSet<OidKey, OdbKeyBuildHasher> =
                        HashSet::with_hasher(OdbKeyBuildHasher);
                    while found.len() < BATCH {
                        // A bad record ends the run. If a wanted commit is
                        // behind it, reading that by name reports the problem.
                        let Some((id, end)) = catalog.commit_at_into(
                            db,
                            slot,
                            Entry::from_offset(offset, None),
                            &mut scratch,
                        )?
                        else {
                            return Ok((found, None));
                        };
                        if wanted.contains(&id) {
                            if batch_seen.insert(OidKey(id)) {
                                unique_hits += 1;
                                found.push((id, scratch.clone()));
                            }
                            if unique_hits >= remaining_target {
                                return Ok((found, None));
                            }
                            misses = 0;
                        } else {
                            misses += 1;
                            if misses > max_misses {
                                return Ok((found, None));
                            }
                        }
                        offset = end;
                    }
                    Ok((found, Some((slot, offset))))
                })?;
                for (id, data) in found {
                    if wanted.remove(&id) && !visit(id, &data)? {
                        return Ok(false);
                    }
                }
                if resume.is_none() || wanted.is_empty() {
                    break;
                }
                next = resume;
            }
        }
        Ok(true)
    }

    /// Count reachable commits from `seed_commits` without a commit-graph by
    /// streaming consecutive commits directly out of pack windows into a
    /// reusable buffer. Every run-decoded commit is authenticated by its full
    /// cryptographic SHA-1/SHA-256 object ID, while any commit whose loose
    /// shard exists or that misses local packs falls back to `self.read()`.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn walk_unindexed_positive_commits<E>(
        &mut self,
        seed_commits: Vec<(Oid, SmallParents)>,
        parent_limit: usize,
        selects_parent_count: impl Fn(usize) -> bool,
        max_commits: usize,
        max_parent_links: usize,
        mut parse_parents: impl FnMut(Oid, &[u8]) -> Result<SmallParents, E>,
        limit_err: impl Fn(&'static str, usize) -> E,
        kind_err: impl Fn(ObjectKind) -> E,
    ) -> Result<usize, E>
    where
        E: From<Error>,
    {
        const LOOKAHEAD_CAP: usize = 2048;
        const LOOKAHEAD_LINKS_CAP: usize = 4096;
        const LOOKAHEAD_MAX_PARENTS_PER_COMMIT: usize = 8;

        enum RunOutcome<E> {
            Done,
            FallbackSingle,
            UserError(E),
        }

        let mut visited: HashSet<OidKey, OdbKeyBuildHasher> =
            HashSet::with_capacity_and_hasher(seed_commits.len().max(64), OdbKeyBuildHasher);
        let mut wanted: HashSet<OidKey, OdbKeyBuildHasher> =
            HashSet::with_capacity_and_hasher(seed_commits.len().max(64), OdbKeyBuildHasher);
        let mut frontier: Vec<Oid> = Vec::with_capacity(seed_commits.len().max(64));
        let mut lookahead: HashMap<OidKey, SmallParents, OdbKeyBuildHasher> =
            HashMap::with_hasher(OdbKeyBuildHasher);
        let mut lookahead_links = 0usize;
        let mut ready_expand: Vec<(Oid, SmallParents)> = Vec::new();
        let mut scratch: Vec<u8> = Vec::with_capacity(4096);
        let mut commits_visited = 0usize;
        let mut edges = 0usize;
        let mut count = 0usize;

        #[allow(clippy::too_many_arguments)]
        let expand = |first_parents: SmallParents,
                      visited: &mut HashSet<OidKey, OdbKeyBuildHasher>,
                      wanted: &mut HashSet<OidKey, OdbKeyBuildHasher>,
                      frontier: &mut Vec<Oid>,
                      lookahead: &mut HashMap<OidKey, SmallParents, OdbKeyBuildHasher>,
                      lookahead_links: &mut usize,
                      ready_expand: &mut Vec<(Oid, SmallParents)>,
                      commits_visited: &mut usize,
                      edges: &mut usize,
                      count: &mut usize|
         -> Result<(), E> {
            let mut cur = Some(first_parents);
            while let Some(parents) = cur.take().or_else(|| ready_expand.pop().map(|(_, p)| p)) {
                if *commits_visited >= max_commits {
                    return Err(limit_err("commits", max_commits));
                }
                *commits_visited += 1;
                let plen = parents.len();
                *edges = edges.saturating_add(plen);
                if *edges > max_parent_links {
                    return Err(limit_err("parent links", max_parent_links));
                }
                if selects_parent_count(plen) {
                    *count += 1;
                }
                let slice = parents.as_slice();
                let take = slice.len().min(parent_limit);
                // Push in reverse order so LIFO frontier follows first-parent chains first.
                for &parent in slice[..take].iter().rev() {
                    if visited.insert(OidKey(parent)) {
                        if let Some(cached) = lookahead.remove(&OidKey(parent)) {
                            *lookahead_links = lookahead_links.saturating_sub(cached.len());
                            bump_commit_run_hit();
                            ready_expand.push((parent, cached));
                        } else {
                            wanted.insert(OidKey(parent));
                            frontier.push(parent);
                        }
                    }
                }
            }
            Ok(())
        };

        for (oid, parents) in seed_commits {
            if visited.insert(OidKey(oid)) || wanted.remove(&OidKey(oid)) {
                expand(
                    parents,
                    &mut visited,
                    &mut wanted,
                    &mut frontier,
                    &mut lookahead,
                    &mut lookahead_links,
                    &mut ready_expand,
                    &mut commits_visited,
                    &mut edges,
                    &mut count,
                )?;
            }
        }

        while let Some(seed) = frontier.pop() {
            if !wanted.contains(&OidKey(seed)) {
                continue;
            }
            if commits_visited >= 16 && !self.long_walk {
                self.expect_long_walk();
            }
            let shards = self.shards();
            let outcome = if !self.verify_packs && !shards.contains(seed) {
                self.with_points(|db, catalog| {
                    if !wanted.contains(&OidKey(seed)) {
                        return Ok(RunOutcome::Done);
                    }
                    let Some(catalog) = catalog else {
                        return Ok(RunOutcome::FallbackSingle);
                    };
                    let Some((slot, entry)) = catalog.lookup(seed)? else {
                        return Ok(RunOutcome::FallbackSingle);
                    };
                    let Some((id, mut offset)) =
                        catalog.commit_at_into(db, slot, entry, &mut scratch)?
                    else {
                        return Ok(RunOutcome::FallbackSingle);
                    };
                    if id != seed {
                        return Ok(RunOutcome::FallbackSingle);
                    }
                    let parents = match parse_parents(seed, &scratch) {
                        Ok(p) => p,
                        Err(e) => return Ok(RunOutcome::UserError(e)),
                    };
                    wanted.remove(&OidKey(seed));
                    if let Err(e) = expand(
                        parents,
                        &mut visited,
                        &mut wanted,
                        &mut frontier,
                        &mut lookahead,
                        &mut lookahead_links,
                        &mut ready_expand,
                        &mut commits_visited,
                        &mut edges,
                        &mut count,
                    ) {
                        return Ok(RunOutcome::UserError(e));
                    }

                    let mut misses = 0usize;
                    while !wanted.is_empty() {
                        if commits_visited >= 16 && !catalog.long_walk {
                            catalog.enable_long_walk();
                        }
                        let max_misses = if parent_limit == 1 {
                            4
                        } else if wanted.len() <= 2 {
                            8
                        } else {
                            64
                        };
                        let Some((next_id, next_end)) = catalog.commit_at_into(
                            db,
                            slot,
                            Entry::from_offset(offset, None),
                            &mut scratch,
                        )?
                        else {
                            break;
                        };
                        offset = next_end;
                        if shards.contains(next_id) {
                            misses += 1;
                            if misses > max_misses {
                                break;
                            }
                            continue;
                        }
                        if wanted.remove(&OidKey(next_id)) {
                            if frontier.last() == Some(&next_id) {
                                frontier.pop();
                            }
                            bump_commit_run_hit();
                            let parents = match parse_parents(next_id, &scratch) {
                                Ok(p) => p,
                                Err(e) => return Ok(RunOutcome::UserError(e)),
                            };
                            if let Err(e) = expand(
                                parents,
                                &mut visited,
                                &mut wanted,
                                &mut frontier,
                                &mut lookahead,
                                &mut lookahead_links,
                                &mut ready_expand,
                                &mut commits_visited,
                                &mut edges,
                                &mut count,
                            ) {
                                return Ok(RunOutcome::UserError(e));
                            }
                            misses = 0;
                        } else {
                            if parent_limit > 1
                                && wanted.len() > 1
                                && !visited.contains(&OidKey(next_id))
                                && lookahead.len() < LOOKAHEAD_CAP
                                && lookahead_links < LOOKAHEAD_LINKS_CAP
                                && let Ok(parents) = parse_parents(next_id, &scratch)
                            {
                                let plen = parents.len();
                                if plen <= LOOKAHEAD_MAX_PARENTS_PER_COMMIT
                                    && lookahead_links.saturating_add(plen) <= LOOKAHEAD_LINKS_CAP
                                    && lookahead.insert(OidKey(next_id), parents).is_none()
                                {
                                    lookahead_links += plen;
                                }
                            }
                            misses += 1;
                            if misses > max_misses {
                                break;
                            }
                        }
                    }
                    Ok(RunOutcome::Done)
                })
                .map_err(E::from)?
            } else {
                RunOutcome::FallbackSingle
            };

            if commits_visited >= 16 && !self.long_walk {
                self.expect_long_walk();
            }

            match outcome {
                RunOutcome::Done => {}
                RunOutcome::UserError(err) => return Err(err),
                RunOutcome::FallbackSingle => {
                    let obj = self.read(seed).map_err(E::from)?;
                    if obj.kind != ObjectKind::Commit {
                        return Err(kind_err(obj.kind));
                    }
                    let parents = parse_parents(seed, &obj.data)?;
                    wanted.remove(&OidKey(seed));
                    expand(
                        parents,
                        &mut visited,
                        &mut wanted,
                        &mut frontier,
                        &mut lookahead,
                        &mut lookahead_links,
                        &mut ready_expand,
                        &mut commits_visited,
                        &mut edges,
                        &mut count,
                    )?;
                }
            }
        }

        Ok(count)
    }

    pub(crate) fn auto_abbrev(&mut self) -> Result<usize, Error> {
        // Shared clones borrow their packs through a flattened alternates list.
        let mut count = self.local_packed_count()?;
        for alternate in &mut self.alternates {
            count = count.saturating_add(alternate.local_packed_count()?);
        }
        Ok(auto_abbrev_digits(count))
    }

    fn local_packed_count(&mut self) -> Result<usize, Error> {
        self.with_points(|_, catalog| {
            let Some(c) = catalog else { return Ok(0usize) };
            let midx_count: usize = c
                .midx
                .iter()
                .map(MidxLayer::object_count)
                .fold(0usize, usize::saturating_add);
            if !c.midx.is_empty() && c.probe_order.is_empty() {
                return Ok(midx_count);
            }
            let mut uncovered = 0usize;
            for &i in &c.probe_order {
                let n = if let Some(point) = &c.slots[i].point {
                    point.count()
                } else if let Some(index) = &c.slots[i].index {
                    index.object_count()
                } else if c.slots[i].has_index {
                    pack::idx_object_count(&c.pack_dir, &c.slots[i].idx_name, c.hash)?
                } else {
                    0
                };
                uncovered = uncovered.saturating_add(n);
            }
            Ok(midx_count.saturating_add(uncovered))
        })
    }

    pub(super) fn prepare_tag_reads(&mut self, tags: usize) -> Result<(), Error> {
        if tags < 64 {
            return Ok(());
        }
        self.with_points(|_, catalog| {
            if let Some(catalog) = catalog
                && let [slot] = &mut catalog.slots[..]
                && let Some(point) = slot.point.as_mut()
            {
                let mut budget = 2 * 1024 * 1024;
                point.allow_resident(&mut budget);
                point.promote_if_beneficial(tags.saturating_mul(3))?;
            }
            Ok(())
        })
    }

    fn with_points<T>(
        &mut self,
        read: impl FnMut(&ObjectDatabase, Option<&mut Catalog>) -> Result<T, CatalogError>,
    ) -> Result<T, Error> {
        let open = if self.verify_packs {
            Catalog::open
        } else {
            Catalog::open_points
        };
        self.catalog_read(open, read)
    }

    fn with_catalog<T>(
        &mut self,
        read: impl FnMut(&ObjectDatabase, Option<&mut Catalog>) -> Result<T, CatalogError>,
    ) -> Result<T, Error> {
        if self
            .catalog
            .as_ref()
            .and_then(Option::as_ref)
            .is_some_and(|c| {
                c.positional
                    || c.midx.iter().any(MidxLayer::is_point)
                    || c.slots.iter().any(|s| s.point.is_some())
            })
        {
            self.catalog = None;
            self.pack_dir_stamp = None;
            self.racy_pack_dir_checked = false;
        }
        self.catalog_read(Catalog::open, read)
    }

    fn catalog_read<T>(
        &mut self,
        mut open: impl FnMut(&Anchor, HashKind) -> Result<Option<Catalog>, Error>,
        mut read: impl FnMut(&ObjectDatabase, Option<&mut Catalog>) -> Result<T, CatalogError>,
    ) -> Result<T, Error> {
        let db = self.db.borrow();
        let mut reloads = PACK_CATALOG_RELOADS;
        loop {
            let result = (|| {
                if self.catalog.is_none() {
                    // Capture the pack-dir / MIDX stamp BEFORE discovery so any
                    // concurrent pack or MIDX publication racing with discovery
                    // is visible to `refresh_catalog_if_changed`.
                    let stamp = observe_pack_dir_stamp(&db.objects)?;
                    // Positional indexes open during discovery, so a repack
                    // may retire a file before even the first lookup.
                    self.catalog = Some(match open(&db.objects, db.kind) {
                        Err(Error::Filesystem(crate::Error::Io(err)))
                            if err.kind() == std::io::ErrorKind::NotFound =>
                        {
                            return Err(CatalogError::Unavailable("disappearing pack index"));
                        }
                        result => result?,
                    });
                    self.pack_dir_stamp = Some(stamp);
                    self.racy_pack_dir_checked = false;
                    if let Some(Some(catalog)) = &mut self.catalog {
                        catalog.inspection = self.inspection;
                        catalog.connectivity = self.connectivity;
                    }
                    if self.long_walk
                        && let Some(Some(catalog)) = &mut self.catalog
                    {
                        catalog.enable_long_walk();
                    }
                }
                read(db, self.catalog.as_mut().and_then(Option::as_mut))
            })();
            if !self.pinned && matches!(result, Err(CatalogError::Unavailable(_))) {
                // Repack can retire a discovered file before its lazy open.
                // Restart the whole lookup so indexes, MIDX offsets, and
                // delta slots are all from the same refreshed catalog.
                self.catalog = None;
                self.pack_dir_stamp = None;
                self.racy_pack_dir_checked = false;
                self.loose_shards = None;
                self.loose_blooms = None;
                if reloads > 0 {
                    reloads -= 1;
                    continue;
                }
            }
            return result.map_err(Error::from);
        }
    }

    fn resolve_entry(
        db: Option<&ObjectDatabase>,
        catalog: &mut Catalog,
        mut slot: usize,
        mut entry: Entry,
        mut cache: BaseCache<'_>,
        mut first_record: Option<&CompressedRecord<'_>>,
        limit: Option<usize>,
    ) -> Result<Resolved, CatalogError> {
        type DeltaFrame = ((usize, u64), Option<Oid>, Vec<u8>);
        let mut visited: Option<BTreeSet<(usize, u64)>> = None;
        let mut deltas: Vec<DeltaFrame> = Vec::new();
        let mut bytes = 0;
        let mut resolved: Resolved = loop {
            let key = (slot, entry.offset);
            let record = first_record.take();
            if record.is_none()
                && let Some(mut cached) = cache.get(catalog, key, deltas.is_empty())
                // An OFS_DELTA base reached by offset had no index CRC.
                // Inflate it once with its positional row before trusting it.
                && (catalog.slots[slot].point.is_none() || entry.oid.is_none()
                    || cached.verified_oid == entry.oid)
            {
                if cached.depth + deltas.len() > DELTA_LIMIT {
                    return Err(Error::Limit("delta depth").into());
                }
                if cached.delta_bytes + bytes > DELTA_BUDGET {
                    return Err(Error::Limit("delta chain instructions").into());
                }
                if deltas.is_empty() {
                    if cached.object.data.len() > limit_for_kind(cached.object.kind, limit) {
                        return Err(Error::Limit("object size").into());
                    }
                    if let Some(oid) = entry.oid
                        && cached.verified_oid != Some(oid)
                    {
                        loose::verify(oid, &cached.object)?;
                        cached.verified_oid = Some(oid);
                        cache.mark_verified(catalog, key, oid);
                    }
                }
                break cached;
            }
            let is_cycle = if let Some(set) = visited.as_mut() {
                !set.insert(key)
            } else if deltas.iter().any(|&(k, _, _)| k == key) {
                true
            } else {
                if deltas.len() == 16 {
                    let mut set: BTreeSet<(usize, u64)> =
                        deltas.iter().map(|&(k, _, _)| k).collect();
                    set.insert(key);
                    visited = Some(set);
                }
                false
            };
            if is_cycle {
                return Err(Error::DeltaCycle.into());
            }
            // Only share full, positional OFS bases. Indexed reads must
            // still authenticate their own CRC and object ID. Check the
            // header using the worker's window before taking the lock so
            // ordinary blobs and delta instructions decode in parallel.
            let shared = if matches!(cache, BaseCache::Connectivity)
                && entry.oid.is_none()
                && catalog.shared_bases.is_some()
                && catalog.slots[slot].point.is_some()
                && matches!(
                    catalog.open_pack(slot)?.record_header(entry)?,
                    (
                        pack::Kind::Object(ObjectKind::Blob),
                        SHARED_BASE_MIN..=SHARED_BASE_MAX
                    )
                ) {
                catalog.shared_bases.clone()
            } else {
                None
            };
            let mut bases = shared.as_ref().and_then(|cache| cache.roots.lock().ok());
            if let Some(base) = bases.as_mut().and_then(|cache| cache.get(key)) {
                break base;
            }
            let (kind, data) = match record {
                Some(record) => {
                    if deltas.is_empty()
                        && let pack::Kind::Object(obj_kind) = record.kind
                        && record.size > limit_for_kind(obj_kind, limit)
                    {
                        return Err(Error::Limit("object size").into());
                    }
                    record.inflate(catalog.decode.get_or_insert_default())?
                }
                None => catalog.read(slot, entry, if deltas.is_empty() { limit } else { None })?,
            };
            if let pack::Kind::Object(kind) = kind {
                let object = Object { kind, data };
                if let Some(oid) = entry.oid {
                    loose::verify(oid, &object)?;
                }
                let resolved = Resolved::from_verified(object, entry.oid);
                if let Some(mut bases) = bases {
                    bases.insert(key, &resolved);
                } else if !(deltas.is_empty()
                    && entry.oid.is_some()
                    && kind == ObjectKind::Commit
                    && matches!(cache, BaseCache::Session))
                {
                    cache.insert(catalog, key, &resolved);
                }
                break resolved;
            }
            if deltas.len() == DELTA_LIMIT {
                return Err(Error::Limit("delta depth").into());
            }
            bytes += data.len();
            if bytes > DELTA_BUDGET {
                return Err(Error::Limit("delta chain instructions").into());
            }
            deltas.push((key, entry.oid, data));
            match kind {
                pack::Kind::Object(_) => return Err(Error::Malformed("delta kind").into()),
                pack::Kind::Offset(offset) => entry = catalog.at(slot, offset, None)?,
                pack::Kind::Reference(base) => {
                    // A closed pack normally contains its base. Keep this
                    // lookup pack-local first even if MIDX chose a duplicate.
                    let local = catalog.local_base(slot, base)?;
                    if let Some(base_entry) = local {
                        entry = base_entry;
                    } else if let Some(db) = db
                        && let Some(object) = loose::read(&db.objects, base)?
                    {
                        break Resolved::from_verified(object, Some(base));
                    } else if db.is_some() {
                        (slot, entry) = catalog.lookup(base)?.ok_or(Error::MissingObject(base))?;
                    } else {
                        return Err(Error::MissingObject(base).into());
                    }
                }
            }
        };
        let mut deltas = deltas.into_iter().rev().peekable();
        while let Some((key, id, delta)) = deltas.next() {
            bump_delta_apply();
            let kind_limit = if deltas.peek().is_none() {
                limit_for_kind(resolved.object.kind, limit)
            } else {
                object_limit_for_kind(resolved.object.kind)
            };
            let object = Object {
                kind: resolved.object.kind,
                data: pack::apply_delta_bounded(&resolved.object.data, &delta, kind_limit)?,
            };
            if let Some(id) = id {
                loose::verify(id, &object)?;
            }
            resolved = Resolved {
                object: Arc::new(object),
                depth: resolved.depth + 1,
                delta_bytes: resolved.delta_bytes + delta.len(),
                verified_oid: id,
            };
            if matches!(cache, BaseCache::Connectivity)
                && id.is_none()
                && delta.len() >= SHARED_BASE_MIN
                && resolved.object.data.len() <= DELTA_CACHE_MAX_BYTES / 4
                && let Some(shared) = &catalog.shared_bases
                && let Ok(mut cache) = shared.deltas.lock()
            {
                cache.insert(key, &resolved);
            } else {
                cache.insert(catalog, key, &resolved);
            }
        }
        Ok(resolved)
    }

    /// Independent readers over the already-opened pack catalog for parallel
    /// repack workers. Shares parsed `Arc<Index>` tables and a bounded sharded
    /// read-only pack window pool across all workers so they never duplicate
    /// `pread64`s over the same immutable packfile.
    pub(crate) fn repack_workers(
        &mut self,
        count: usize,
        delta_cache_bytes: usize,
        shared_window_budget: usize,
    ) -> Result<Vec<ReadSession<ObjectDatabase>>, Error> {
        let shards = self.shards();
        let can_share = self.db.borrow().promisor.is_none()
            && self.db.borrow().replacements.is_empty()
            && matches!(
                &self.catalog,
                Some(Some(c))
                    if c.slots.len() <= PACK_LIMIT && c.slots.iter().all(|s| s.index.is_some())
            );

        let shared_pools: Vec<Option<Arc<pack::SharedPackWindows>>> = if can_share
            && shared_window_budget > 0
            && let Some(Some(c)) = &self.catalog
        {
            let pack_lens: Vec<u64> = c
                .slots
                .iter()
                .map(|s| s.pack.as_ref().map_or(0, |p| p.len()))
                .collect();
            let budgets = allocate_shared_window_budgets(&pack_lens, shared_window_budget);
            budgets
                .into_iter()
                .map(|budget| {
                    (budget >= pack::SCATTERED_WINDOW_SIZE)
                        .then(|| Arc::new(pack::SharedPackWindows::new(budget)))
                })
                .collect()
        } else {
            Vec::new()
        };

        let mut out = Vec::with_capacity(count);
        for _ in 0..count {
            let worker_db = self.db.borrow().checkout_reader();
            let mut session = ReadSession::new(worker_db);
            session.loose_shards = Some(shards);
            if can_share && let Some(Some(c)) = &self.catalog {
                let mut slots = Vec::with_capacity(c.slots.len());
                for (slot_idx, slot) in c.slots.iter().enumerate() {
                    let pool = shared_pools.get(slot_idx).and_then(Option::as_ref).cloned();
                    let pack = match &slot.pack {
                        Some(pack) => pack.scattered_concurrent_reader(pool).ok(),
                        None => None,
                    };
                    slots.push(Slot {
                        idx_name: slot.idx_name.clone(),
                        has_index: slot.has_index,
                        index: slot.index.clone(),
                        point: None,
                        point_charged: false,
                        bloom: PackBloom::Unbuilt,
                        evicted: false,
                        pack,
                    });
                }
                let delta_cache = DeltaBaseCache {
                    max_bytes: delta_cache_bytes,
                    max_entries: 32_768,
                    ..Default::default()
                };
                session.catalog = Some(Some(Catalog {
                    open_limit: c.open_limit,
                    recent: c.recent.clone(),
                    recent_points: VecDeque::new(),
                    recent_midx: VecDeque::new(),
                    pack_dir: c.pack_dir.clone(),
                    hash: c.hash,
                    midx: Vec::new(),
                    midx_covered_slots: 0,
                    slots,
                    probe_order: (0..c.slots.len()).collect(),
                    #[cfg(test)]
                    probes: 0,
                    index_budget: c.index_budget,
                    point_budget: pack::MAX_POSITIONAL_INDEX_BYTES,
                    promote_budget: 0,
                    positional: false,
                    verified: c.verified,
                    decode: None,
                    headers: HashMap::with_hasher(OdbKeyBuildHasher),
                    header_chain: Vec::new(),
                    header_stream: None,
                    delta_cache,
                    long_walk: false,
                    inspection: c.inspection,
                    connectivity: false,
                    bulk_transfer: true,
                    shared_bases: None,
                    reuse_positions: None,
                }));
            }
            out.push(session);
        }
        Ok(out)
    }

    /// Read raw CRC-checked zlib bytes of an already-packed non-delta base
    /// object whose uncompressed size is at least `min_size`, without full-object
    /// buffering or re-compression. When the catalog was opened without upfront
    /// full-object verification (e.g. `read_checked_trailers` on `repack -f`),
    /// streams the zlib payload through a bounded inflate+OID check so a corrupt
    /// record can never silently enter the output pack.
    pub(crate) fn read_raw_base_zlib(
        &mut self,
        oid: Oid,
        min_size: usize,
        buf: &mut Vec<u8>,
    ) -> Result<Option<(ObjectKind, usize, usize)>, Error> {
        if !self.db.borrow().replacements.is_empty() {
            return Ok(None);
        }
        if self.may_be_loose(oid) && self.db.borrow().objects.lstat(&loose_path(oid)?)?.is_some() {
            return Ok(None);
        }
        self.with_catalog(|_, catalog| {
            let Some(catalog) = catalog else {
                return Ok(None);
            };
            // Probe slots in fixed canonical `0..slots.len()` order without MIDX or
            // `probe_order` rotation so duplicate media/large blobs across packs pick the
            // exact same physical bytes regardless of `pack.threads` or work stealing.
            let Some((slot, entry)) = catalog.lookup_canonical(oid)? else {
                return Ok(None);
            };
            let verified = catalog.verified;
            let mut decode = if verified {
                None
            } else {
                Some(catalog.decode.take().unwrap_or_default())
            };
            let result = (|| {
                let pack = catalog.open_pack(slot)?;
                let (pack::Kind::Object(kind), size) = pack.record_header(entry)? else {
                    return Ok(None);
                };
                if size < min_size {
                    return Ok(None);
                }
                let record = pack.read_compressed(entry, buf)?;
                if let Some(dec) = decode.as_mut() {
                    record.verify_object_id(oid, dec)?;
                }
                let data_offset = record.bytes().len() - record.data().len();
                Ok(Some((kind, record.size, data_offset)))
            })();
            if let Some(dec) = decode {
                catalog.decode = Some(dec);
            }
            result
        })
    }

    /// Verify a packed non-delta `Blob` (`size >= min_size`) in O(1) memory
    /// using bounded 64 KiB streaming chunks (CRC + zlib inflate + exact byte
    /// length + zero trailing bytes + SHA-1/SHA-256 OID match) without
    /// buffering the compressed or inflated payload.
    ///
    /// Probes slots in canonical `0..slots.len()` order so duplicate blobs
    /// across packs select the exact same bytes regardless of thread count.
    pub(crate) fn verify_raw_base_streaming(
        &mut self,
        oid: Oid,
        min_size: usize,
    ) -> Result<Option<VerifiedRawBase>, Error> {
        if !self.db.borrow().replacements.is_empty() {
            return Ok(None);
        }
        if self.may_be_loose(oid) && self.db.borrow().objects.lstat(&loose_path(oid)?)?.is_some() {
            return Ok(None);
        }
        self.with_catalog(|_, catalog| {
            let Some(catalog) = catalog else {
                return Ok(None);
            };
            let Some((slot, entry)) = catalog.lookup_canonical(oid)? else {
                return Ok(None);
            };
            let Some(pack_hash) = catalog.slots[slot]
                .index
                .as_ref()
                .map(|idx| idx.pack_hash())
            else {
                return Ok(None);
            };
            let verified = catalog.verified;
            let mut decode = catalog.decode.take().unwrap_or_default();
            let result = catalog.open_pack(slot)?.verify_raw_base_streaming(
                entry,
                oid,
                min_size,
                verified,
                &mut decode,
            );
            catalog.decode = Some(decode);
            match result? {
                Some((data_offset, comp_len, raw_len, expected_crc)) => Ok(Some(VerifiedRawBase {
                    slot,
                    pack_hash,
                    record_offset: entry.offset,
                    data_offset,
                    comp_len,
                    raw_len,
                    expected_crc,
                })),
                None => Ok(None),
            }
        })
    }

    /// Stream the raw compressed payload bytes of a previously verified
    /// [`VerifiedRawBase`] in bounded 64 KiB chunks, re-checking its full
    /// source-pack CRC32 on the fly.
    pub(crate) fn stream_raw_base_payload(
        &mut self,
        base: VerifiedRawBase,
        out: &mut dyn std::io::Write,
    ) -> Result<(), Error> {
        self.with_catalog(|_, catalog| {
            let catalog = catalog.ok_or(Error::Malformed("missing pack catalog"))?;
            let slot = if catalog
                .slots
                .get(base.slot)
                .and_then(|s| s.index.as_ref())
                .is_some_and(|idx| idx.pack_hash() == base.pack_hash)
            {
                base.slot
            } else {
                let mut matched = None;
                for idx_slot in 0..catalog.slots.len() {
                    if let Some(index) = catalog.index(idx_slot)?
                        && index.pack_hash() == base.pack_hash
                    {
                        matched = Some(idx_slot);
                        break;
                    }
                }
                matched.ok_or(Error::Malformed("source pack disappeared before emission"))?
            };
            catalog.open_pack(slot)?.stream_verified_raw_payload(
                base.record_offset,
                base.data_offset,
                u64::from(base.comp_len),
                base.expected_crc,
                out,
            )?;
            Ok(())
        })
    }

    /// Classify packed object kinds and record physical pack offsets in a single
    /// linear physical-offset pass per pack via 1 MiB sequential sliding windows
    /// (zero per-object `pread64`, zero zlib inflation). Skips packs where
    /// `remaining` has too few matching entries (including untouched packs during
    /// incremental/loose repacks) so callers pay `O(|remaining|)` instead of
    /// scanning every packfile on disk. Any unresolved entry stays `None` for the
    /// caller's fallback `read_header`.
    #[cfg(test)]
    pub(crate) fn classify_packed_kinds(
        &mut self,
        remaining: &[Oid],
        lookup_idx: impl FnMut(Oid) -> Option<u32>,
        kinds: &mut [Option<ObjectKind>],
        pack_offsets: &mut [u64],
    ) -> Result<(), Error> {
        self.classify_packed_kinds_with_large(remaining, lookup_idx, kinds, pack_offsets, None)
    }

    pub(crate) fn classify_packed_kinds_with_large(
        &mut self,
        remaining: &[Oid],
        mut lookup_idx: impl FnMut(Oid) -> Option<u32>,
        kinds: &mut [Option<ObjectKind>],
        pack_offsets: &mut [u64],
        mut large_blobs: Option<(usize, &mut Vec<u32>)>,
    ) -> Result<(), Error> {
        if !self.db.borrow().replacements.is_empty() || remaining.is_empty() {
            return Ok(());
        }
        self.with_catalog(|_, catalog| {
            let Some(catalog) = catalog else {
                return Ok(());
            };
            let bulk = catalog.bulk_transfer;
            let mut unresolved = kinds.iter().filter(|k| k.is_none()).count();
            for slot in 0..catalog.slots.len() {
                if unresolved == 0 {
                    break;
                }
                let Some(index) = catalog.slots[slot].index.clone() else {
                    continue;
                };
                let pack_objs = index.object_count();
                if pack_objs == 0 || unresolved.saturating_mul(16) < pack_objs {
                    continue;
                }
                // Probe the in-memory `.idx` before touching `.pack` disk bytes so
                // untouched packs (e.g. loose-only or geometric repacks) incur zero
                // `.pack` opens, reads, or `offset_kind` allocations.
                if remaining.len() <= 4096 {
                    let mut hits = 0usize;
                    for (i, &oid) in remaining.iter().enumerate() {
                        if kinds[i].is_none() && index.find(oid)?.is_some() {
                            hits += 1;
                        }
                    }
                    if hits == 0 || hits.saturating_mul(16) < pack_objs {
                        continue;
                    }
                } else {
                    let stride = (remaining.len() / 64).max(1);
                    let mut sample_hits = 0usize;
                    let mut k = 0usize;
                    while k < 64 {
                        let i = k * stride;
                        if i >= remaining.len() {
                            break;
                        }
                        if kinds[i].is_none() && index.find(remaining[i])?.is_some() {
                            sample_hits += 1;
                            break;
                        }
                        k += 1;
                    }
                    if sample_hits == 0 {
                        continue;
                    }
                }
                let pack = catalog.open_pack(slot)?;
                pack.sequential_reads();
                let mut offset_kind: Vec<(u64, ObjectKind)> = Vec::with_capacity(pack_objs);
                let slot_tag = (slot as u64) << 48;
                for entry in index.entries_in_pack_order() {
                    let entry = entry?;
                    let (raw_kind, raw_size) = pack.windowed_header(entry)?;
                    let kind_opt = match raw_kind {
                        pack::Kind::Object(k) => Some(k),
                        pack::Kind::Offset(base_off) => offset_kind
                            .binary_search_by_key(&base_off, |&(off, _)| off)
                            .ok()
                            .map(|pos| offset_kind[pos].1),
                        pack::Kind::Reference(_) => None,
                    };
                    if let Some(k) = kind_opt {
                        offset_kind.push((entry.offset, k));
                        if let Some(oid) = entry.oid
                            && let Some(idx) = lookup_idx(oid)
                            && kinds[idx as usize].is_none()
                        {
                            kinds[idx as usize] = Some(k);
                            pack_offsets[idx as usize] =
                                slot_tag | (entry.offset & 0xFFFF_FFFF_FFFF);
                            if let Some((min_sz, large_out)) = &mut large_blobs
                                && matches!(raw_kind, pack::Kind::Object(ObjectKind::Blob))
                                && raw_size >= *min_sz
                            {
                                large_out.push(idx);
                            }
                            unresolved = unresolved.saturating_sub(1);
                        }
                    }
                }
                if bulk {
                    pack.enable_scattered_reads();
                }
            }
            Ok(())
        })
    }

    /// Inventory every on-disk pack index, including duplicate copies the
    /// MIDX would hide. Full verification decodes each physical record.
    pub(crate) fn pack_inventory(&mut self, verify: bool) -> Result<PackInventory, Error> {
        if verify {
            self.pack_inventory_verified()
        } else {
            self.pack_inventory_visiting(false, |_, _| {})
        }
    }

    /// Lock-free verified inventory scan (avoids per-object mutex contention
    /// when no object visitor callback is needed).
    pub(crate) fn pack_inventory_verified(&mut self) -> Result<PackInventory, Error> {
        self.with_catalog(|db, catalog| {
            let Some(catalog) = catalog else {
                return Ok(BTreeMap::new());
            };
            let result = Self::inventory(
                db,
                Some(catalog),
                false,
                true,
                ScanMode::VerifyOnly,
                |_, _| Ok::<(), Error>(()),
            )?;
            Self::verify_inventory(db, catalog, true, ScanMode::VerifyOnly, |_, _| Ok(()))?;
            Ok(result)
        })
    }

    /// Inventory every on-disk pack index and verify every pack trailer checksum
    /// without full-inflating objects up front (used when the caller decodes and
    /// authenticates every selected object itself, e.g. `repack -f`).
    pub(crate) fn pack_inventory_checked_trailers(&mut self) -> Result<PackInventory, Error> {
        self.with_catalog(|db, catalog| {
            let Some(catalog) = catalog else {
                return Ok(BTreeMap::new());
            };
            let result = Self::inventory(
                db,
                Some(catalog),
                false,
                true,
                ScanMode::VerifyOnly,
                |_, _| Ok::<(), Error>(()),
            )?;
            for slot in 0..catalog.slots.len() {
                catalog.open_pack(slot)?.verify()?;
            }
            Ok(result)
        })
    }

    /// Upgrade a trailer-checked catalog to full per-record verification before
    /// taking the pack-retention or record-reuse path. No-op when already verified.
    pub(crate) fn ensure_inventory_verified(&mut self) -> Result<(), Error> {
        self.with_catalog(|db, catalog| {
            let Some(catalog) = catalog else {
                return Ok(());
            };
            if !catalog.verified {
                Self::verify_inventory(db, catalog, true, ScanMode::VerifyOnly, |_, _| Ok(()))?;
            }
            Ok(())
        })
    }

    /// Header-only, zero-inflation `O(packs)` bloat inspection over ONLY the packs
    /// listed in `eligible_packs`. Packs excluded by `.keep`, `--keep-pack`,
    /// `--keep-largest-pack`, or cruft `.mtimes` are never opened or scanned; packs
    /// whose hash is in `planned_packs` contribute their size to `eligible_pack_bytes`
    /// without re-scanning headers.
    pub(crate) fn inspect_pack_bloat(
        &mut self,
        eligible_packs: &BTreeSet<Vec<u8>>,
        planned_packs: &BTreeSet<Oid>,
    ) -> Result<pack::PackBloatReport, Error> {
        let mut report = pack::PackBloatReport::default();
        if eligible_packs.is_empty() {
            return Ok(report);
        }
        self.with_catalog(|_, catalog| {
            let Some(catalog) = catalog else {
                return Ok(());
            };
            let mut buckets = [(0u64, 0u64, 0u64); pack::FULL_BLOB_BUCKETS];
            let overhead = pack::PACK_HEADER.saturating_add(catalog.hash.byte_len() as u64);
            for slot in 0..catalog.slots.len() {
                if !eligible_packs.contains(&catalog.slots[slot].idx_name) {
                    continue;
                }
                let Some(index) = catalog.slots[slot].index.clone() else {
                    continue;
                };
                if planned_packs.contains(&index.pack_hash()) {
                    let pack_len = if let Some(pack) = &catalog.slots[slot].pack {
                        pack.len()
                    } else {
                        let pname = pack_name(&catalog.slots[slot].idx_name)?;
                        catalog
                            .pack_dir
                            .lstat(&pname)
                            .map_err(Error::from)?
                            .map_or(0, |meta| meta.len)
                    };
                    report.eligible_pack_bytes = report
                        .eligible_pack_bytes
                        .saturating_add(pack_len.saturating_sub(overhead));
                    report.skipped_planned_packs = report.skipped_planned_packs.saturating_add(1);
                    continue;
                }
                let pack = catalog.open_pack(slot)?;
                pack.scan_bloat_headers(&index, &mut buckets, &mut report)?;
            }
            pack::finalize_full_blob_buckets(&buckets, &mut report);
            Ok(())
        })?;
        Ok(report)
    }

    pub(crate) fn pack_inventory_visiting(
        &mut self,
        verify: bool,
        mut visit: impl FnMut(Oid, &Object) + Send,
    ) -> Result<PackInventory, Error> {
        self.with_catalog(|db, catalog| {
            Self::inventory(db, catalog, verify, true, ScanMode::Full, |id, object| {
                visit(id, object);
                Ok::<(), Error>(())
            })
        })
    }

    pub(crate) fn pack_inventory_for_bitmap(
        &mut self,
        cache: &mut super::bitmap::Inventory,
    ) -> Result<PackInventory, Error> {
        self.with_catalog(|db, mut catalog| {
            let packs = Self::inventory(
                db,
                catalog.as_deref_mut(),
                false,
                false,
                ScanMode::Full,
                |_, _| Ok(()),
            )?;
            *cache = super::bitmap::Inventory::new(&packs)?;
            if let Some(catalog) = catalog {
                Self::verify_inventory(db, catalog, true, ScanMode::Full, |id, object| {
                    let _ = cache.record(id, object);
                    Ok(())
                })?;
            }
            Ok(packs)
        })
    }

    /// Fsck only needs blob identities. The visitor gets an empty payload
    /// for large direct blobs after streaming size, CRC and hash validation.
    ///
    /// `prepare` sees every validated index before the first object. If a
    /// repack retires the catalog, both start over on the new one. Workers
    /// share the visitor, which can see an object more than once.
    pub(crate) fn fsck_inventory<V: Sync, E: Send>(
        &mut self,
        verify: bool,
        parallel: bool,
        mut prepare: impl FnMut(&FsckIndexes) -> Result<V, E>,
        visit: impl Fn(&V, Oid, &Object) -> Result<(), E> + Sync,
    ) -> Result<(FsckIndexes, V), Result<Error, E>> {
        let callback_err = std::sync::Mutex::new(None);
        const ABORTED: &str = "inventory visit aborted";
        let abort = |err| {
            if let Ok(mut slot) = callback_err.lock() {
                slot.get_or_insert(err);
            }
            Error::Limit(ABORTED)
        };
        let result = self.with_catalog(|db, mut catalog| {
            Self::inventory(
                db,
                catalog.as_deref_mut(),
                false,
                false,
                ScanMode::Fsck,
                |_, _| Ok(()),
            )?;
            let mut indexes = BTreeMap::new();
            for slot in catalog.iter().flat_map(|catalog| &catalog.slots) {
                let index = slot
                    .index
                    .clone()
                    .ok_or(Error::Malformed("missing scan index"))?;
                indexes.insert(slot.idx_name.clone(), FsckIndex(index));
            }
            // An earlier catalog's failure went with its visitor.
            if let Ok(mut slot) = callback_err.lock() {
                *slot = None;
            }
            let visitor = prepare(&indexes).map_err(&abort)?;
            if verify && let Some(catalog) = catalog {
                let visit = |id, object: &Object| visit(&visitor, id, object).map_err(&abort);
                let rest = if parallel {
                    Self::scan_packs(catalog, &visit)?
                } else {
                    (0..catalog.slots.len()).collect()
                };
                for slot in rest {
                    Self::verify_slot(db, catalog, slot, ScanMode::Fsck, visit)?;
                }
                catalog.verified = true;
            }
            Ok((indexes, visitor))
        });
        match (result, callback_err.into_inner()) {
            // A visitor may have recorded part of an object before it failed,
            // so its error stands even if a serial pass then succeeds.
            (Ok(_) | Err(Error::Limit(ABORTED)), Ok(Some(err))) => Err(Err(err)),
            (result, _) => result.map_err(Ok),
        }
    }

    /// Verify every pack with one set of workers, so many small packs share
    /// them as well as one large pack does. Each pack checksum is a job of
    /// its own beside the records it covers. Return the packs with external
    /// delta bases, which need the whole catalog and a serial pass.
    ///
    /// The reported error is the one a serial pass would reach first.
    fn scan_packs(
        catalog: &mut Catalog,
        visit: &(impl Fn(Oid, &Object) -> Result<(), Error> + Sync),
    ) -> Result<Vec<usize>, CatalogError> {
        use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering::Relaxed};

        const MANY_OBJECTS: usize = 1024;
        const MANY_BYTES: u64 = 16 * 1024 * 1024;
        struct Job {
            slot: usize,
            // An empty range is the checksum of the pack itself.
            rows: std::ops::Range<usize>,
        }
        let slots = catalog.slots.len();
        // The parallel checksum queue borrows every pack simultaneously.
        if slots > catalog.open_limit {
            return Ok((0..slots).collect());
        }
        let mut bytes = 0;
        let mut count = 0;
        for slot in 0..slots {
            bytes += catalog.open_pack(slot)?.len();
            count += catalog.scan_index(slot)?.object_count();
        }
        // Concurrent positional reads need a Unix file description.
        let workers = std::thread::available_parallelism().map_or(1, |n| n.get().min(12));
        if !cfg!(unix) || workers < 2 || (count < MANY_OBJECTS && bytes < MANY_BYTES) {
            return Ok((0..slots).collect());
        }
        let mut jobs: Vec<_> = (0..slots).map(|slot| Job { slot, rows: 0..0 }).collect();
        for slot in 0..slots {
            let count = catalog.scan_index(slot)?.object_count();
            let bytes = catalog.open_pack(slot)?.len();
            // Neighbouring records share delta bases. Split them finely only
            // when the objects are large enough to outweigh a repeated base.
            let least = if bytes / 65_536 > count as u64 {
                16
            } else {
                256
            };
            let chunk = count.div_ceil(workers * 8).clamp(least, 8192);
            jobs.extend((0..count).step_by(chunk).map(|first| Job {
                slot,
                rows: first..count.min(first + chunk),
            }));
        }
        let external: Vec<_> = (0..slots).map(|_| AtomicBool::new(false)).collect();
        let next = AtomicUsize::new(0);
        let key = |i: usize, job: &Job| ((job.slot as u64) << 32) | i as u64;
        let failed = AtomicU64::new(u64::MAX);
        let (dir, hash) = (catalog.pack_dir.clone(), catalog.hash);
        let packs = catalog
            .slots
            .iter()
            .map(|slot| Some((slot.pack.as_ref()?, slot.index.as_ref()?)))
            .collect::<Option<Vec<_>>>()
            .ok_or(Error::Malformed("missing scan index"))?;
        let run = |job: &Job, local: &mut Option<(usize, Catalog)>| -> Result<(), Error> {
            let (pack, index) = packs[job.slot];
            if job.rows.is_empty() {
                return pack.check_trailer();
            }
            if external[job.slot].load(Relaxed) {
                return Ok(());
            }
            if local.as_ref().is_none_or(|(slot, _)| *slot != job.slot) {
                let reader = pack.concurrent_reader()?;
                let pack = Catalog::single_pack(&dir, hash, index.clone(), reader);
                *local = Some((job.slot, pack));
            }
            let Some((_, local)) = local else {
                return Err(Error::Malformed("pack slot"));
            };
            let batch = index
                .entries_in(job.rows.clone())
                .collect::<Result<Vec<_>, _>>()?;
            let mut bases = local.delta_cache(0, &batch)?;
            if bases.external {
                external[job.slot].store(true, Relaxed);
                return Ok(());
            }
            for entry in batch {
                match Self::verify_entry(None, local, 0, entry, ScanMode::Fsck, &mut bases, visit) {
                    // A chain can leave the pack through another batch.
                    Err(CatalogError::Store(Error::MissingObject(_))) => {
                        external[job.slot].store(true, Relaxed);
                        return Ok(());
                    }
                    result => result?,
                }
            }
            Ok(())
        };
        let work = || {
            let mut local = None;
            let mut errors = Vec::new();
            loop {
                let i = next.fetch_add(1, Relaxed);
                let Some(job) = jobs.get(i) else { break };
                let key = key(i, job);
                // Anything earlier than a failure can still precede it.
                if key > failed.load(Relaxed) {
                    continue;
                }
                if let Err(error) = run(job, &mut local) {
                    failed.fetch_min(key, Relaxed);
                    errors.push((key, error));
                }
            }
            (errors, super::hotpath_counters(), odb_perf_counters())
        };
        let mut errors = Vec::new();
        std::thread::scope(|scope| {
            let mut handles = Vec::new();
            for _ in 0..workers.min(jobs.len()) {
                match std::thread::Builder::new().spawn_scoped(scope, work) {
                    Ok(handle) => handles.push(handle),
                    // Fewer workers drain the same queue.
                    Err(_) if !handles.is_empty() => break,
                    Err(error) => return Err(Error::from(error)),
                }
            }
            for handle in handles {
                let (found, work, perf) = handle
                    .join()
                    .map_err(|_| Error::Malformed("pack scan worker failed"))?;
                errors.extend(found);
                super::add_scan_work(&work);
                add_scan_perf(&perf);
            }
            Ok(())
        })?;
        let deferred = external.iter().position(|flag| flag.load(Relaxed));
        if let Some((key, error)) = errors.into_iter().min_by_key(|&(key, _)| key) {
            // An earlier error may hide in a batch that waits for the serial
            // pass. Every job before the failure ran, so its flag is set.
            return match deferred {
                Some(slot) if slot as u64 <= key >> 32 => Ok((slot..slots).collect()),
                _ => Err(error.into()),
            };
        }
        for slot in &mut catalog.slots {
            if let Some(pack) = &mut slot.pack {
                pack.mark_verified();
            }
        }
        Ok((0..slots)
            .filter(|&slot| external[slot].load(Relaxed))
            .collect())
    }

    /// Authenticate one physical record and hand its object to `visit`.
    fn verify_entry(
        db: Option<&ObjectDatabase>,
        catalog: &mut Catalog,
        slot: usize,
        entry: Entry,
        mode: ScanMode,
        bases: &mut ResolvedBases,
        visit: impl Fn(Oid, &Object) -> Result<(), Error>,
    ) -> Result<(), CatalogError> {
        bases.current_offset = entry.offset;
        let id = entry.oid.ok_or(Error::Malformed("missing indexed ID"))?;
        if matches!(mode, ScanMode::Fsck | ScanMode::VerifyOnly)
            && catalog.stream_large_blob(slot, entry, id)?.is_some()
        {
            let blob = Object {
                kind: ObjectKind::Blob,
                data: Vec::new(),
            };
            return Ok(visit(id, &blob)?);
        }
        let cache = BaseCache::Batch(bases);
        let verified = Self::resolve_entry(db, catalog, slot, entry, cache, None, None)?;
        Ok(visit(id, &verified.object)?)
    }

    fn verify_slot(
        db: &ObjectDatabase,
        catalog: &mut Catalog,
        slot: usize,
        mode: ScanMode,
        visit: impl Fn(Oid, &Object) -> Result<(), Error>,
    ) -> Result<(), CatalogError> {
        let entries = catalog.pack_order(slot)?;
        let mut bases = catalog.delta_cache(slot, &entries)?;
        for entry in entries {
            Self::verify_entry(Some(db), catalog, slot, entry, mode, &mut bases, &visit)?;
        }
        Ok(())
    }

    /// Keep transfer bitmap validation linear after a full repack.
    /// Additional packs still require the complete inventory checks.
    pub(super) fn validate_bitmap_inventory(
        &self,
        midx: &Midx,
        order: &[usize],
    ) -> Result<Option<DisjointPacks>, Error> {
        let db = self.db.borrow();
        if let [name] = midx.pack_names()
            && let Some(mut catalog) = Catalog::open_with_midx(&db.objects, db.kind, false, false)?
            && catalog.slots.len() == 1
            && catalog.slots[0].idx_name == *name
        {
            let index = catalog
                .index_ordered(0, Some(order))?
                .ok_or(Error::Malformed("MIDX pack has no index"))?;
            if index.pack_hash() != idx_oid(name, db.kind)? {
                return Err(Error::Checksum("pack index name"));
            }
            midx.validate_single_index(index)?;
            return Ok(None);
        }
        if midx.pack_names().len() > 1
            && let Some(mut catalog) = Catalog::open_with_midx(&db.objects, db.kind, false, false)?
            && catalog.slots.len() == midx.pack_names().len()
            && catalog
                .slots
                .iter()
                .map(|s| &s.idx_name)
                .eq(midx.pack_names())
        {
            let count = catalog.slots.len();
            let mut indexes = Vec::with_capacity(count);
            let workers = if cfg!(unix) && count >= 8 {
                std::thread::available_parallelism().map_or(1, |n| n.get().min(4).min(count))
            } else {
                1
            };
            if workers >= 2 {
                let pack_dir = &catalog.pack_dir;
                let hash = db.kind;
                let names = midx.pack_names();
                let parsed: Vec<Result<Arc<Index>, Error>> = std::thread::scope(|scope| {
                    let chunk_len = count.div_ceil(workers);
                    let mut handles = Vec::with_capacity(workers);
                    for chunk in names.chunks(chunk_len) {
                        handles.push(scope.spawn(move || {
                            let mut out = Vec::with_capacity(chunk.len());
                            for name in chunk {
                                let res = (|| -> Result<Arc<Index>, Error> {
                                    let expected = idx_oid(name, hash)?;
                                    let raw =
                                        pack::read_index(pack_dir, name, hash, PACK_INDEX_LIMIT)?
                                            .ok_or(Error::Malformed("MIDX pack has no index"))?;
                                    let index = Index::parse(hash, raw)?;
                                    if index.pack_hash() != expected {
                                        return Err(Error::Checksum("pack index name"));
                                    }
                                    Ok(Arc::new(index))
                                })();
                                out.push(res);
                            }
                            out
                        }));
                    }
                    let mut all = Vec::with_capacity(count);
                    for handle in handles {
                        match handle.join() {
                            Ok(part) => all.extend(part),
                            Err(_) => all.push(Err(Error::Malformed("index parse worker failed"))),
                        }
                    }
                    all
                });
                for (slot, res) in parsed.into_iter().enumerate() {
                    let arc = res?;
                    let len = arc.as_bytes().len();
                    if len > catalog.index_budget {
                        return Err(Error::Limit("repository index size"));
                    }
                    catalog.index_budget -= len;
                    catalog.slots[slot].index = Some(Arc::clone(&arc));
                    catalog.slots[slot].point = None;
                    indexes.push(arc);
                }
            } else {
                for (slot, name) in midx.pack_names().iter().enumerate() {
                    let index = catalog
                        .index(slot)?
                        .ok_or(Error::Malformed("MIDX pack has no index"))?;
                    if index.pack_hash() != idx_oid(name, db.kind)? {
                        return Err(Error::Checksum("pack index name"));
                    }
                    indexes.push(catalog.scan_index(slot)?);
                }
            }
            if indexes.iter().map(|idx| idx.object_count()).sum::<usize>() == midx.object_count() {
                let indexes: Vec<_> = indexes.iter().map(AsRef::as_ref).collect();
                midx.validate_disjoint(db.kind, &indexes)?;
                return Ok(Some(DisjointPacks(catalog)));
            }
        }
        midx.validate_inventory(db.kind, &self.physical_pack_inventory(false)?)?;
        Ok(None)
    }

    pub(crate) fn physical_pack_inventory(&self, verify: bool) -> Result<PackInventory, Error> {
        self.physical_inventory(verify, None)
    }

    /// Rebuild independently of any old MIDX. Capture the verified links
    /// while each pack is open, before dropping its bounded delta cache.
    pub(crate) fn physical_inventory(
        &self,
        verify: bool,
        bitmap: Option<&mut super::bitmap::Inventory>,
    ) -> Result<PackInventory, Error> {
        let db = self.db.borrow();
        let mut catalog = Catalog::open_with_midx(&db.objects, db.kind, false, false)?;
        let inventory = Self::inventory(
            db,
            catalog.as_mut(),
            false,
            false,
            ScanMode::Full,
            |_, _| Ok(()),
        )?;
        if let Some(mut catalog) = catalog {
            if let Some(cache) = bitmap {
                *cache = super::bitmap::Inventory::new(&inventory)?;
                if Self::pack_batches(&mut catalog, pack_batches::Batch::Bitmap(cache))?.is_none() {
                    Self::verify_inventory(
                        db,
                        &mut catalog,
                        true,
                        ScanMode::Full,
                        |id, object| {
                            let _ = cache.record(id, object);
                            Ok(())
                        },
                    )?;
                }
            } else if verify {
                Self::verify_inventory(
                    db,
                    &mut catalog,
                    true,
                    ScanMode::VerifyOnly,
                    |_, _| Ok(()),
                )?;
            }
            for slot in catalog.slots {
                let index = slot
                    .index
                    .ok_or(Error::Malformed("missing physical pack index"))?;
                if index.pack_hash() != idx_oid(&slot.idx_name, db.kind)? {
                    return Err(Error::Checksum("pack index name"));
                }
            }
        }
        Ok(inventory)
    }

    /// Collect IDs in packs with an on-disk keep marker. Check each marker
    /// once, and include MIDX-only slots with no physical index.
    pub(crate) fn kept_ids(&mut self) -> Result<Vec<Oid>, Error> {
        self.with_catalog(|db, catalog| {
            let Some(catalog) = catalog else {
                return Ok(Vec::new());
            };
            let mut ids = Vec::new();
            let mut unindexed = BTreeSet::new();
            for slot in 0..catalog.slots.len() {
                let idx = &catalog.slots[slot].idx_name;
                let keep = [
                    idx.strip_suffix(b".idx")
                        .ok_or(Error::Malformed("pack index name"))?,
                    b".keep",
                ]
                .concat();
                if catalog
                    .pack_dir
                    .lstat(&keep)
                    .map_err(Error::from)?
                    .is_none()
                {
                    continue;
                }
                if let Some(index) = catalog.index(slot)? {
                    for row in index.rows() {
                        ids.push(row?.0);
                    }
                } else {
                    unindexed.insert(slot);
                }
            }
            if !unindexed.is_empty() {
                let mut base = 0;
                for layer in &catalog.midx {
                    let midx = layer
                        .as_full()
                        .ok_or(Error::Malformed("positional MIDX in full catalog"))?;
                    for oid in midx.with_prefix(db.kind, b"", 0) {
                        let oid = oid?;
                        if midx
                            .find(oid)?
                            .is_some_and(|(slot, _)| unindexed.contains(&(base + slot)))
                        {
                            ids.push(oid);
                        }
                    }
                    base += midx.names.len();
                }
            }
            Ok(ids)
        })
    }

    pub(crate) fn packed_ids(&mut self) -> Result<Vec<Oid>, Error> {
        self.with_catalog(|db, catalog| {
            let mut ids = BTreeSet::new();
            if let Some(catalog) = catalog {
                for layer in &catalog.midx {
                    let midx = layer
                        .as_full()
                        .ok_or(Error::Malformed("positional MIDX in full catalog"))?;
                    for id in midx.with_prefix(db.kind, b"", 0) {
                        ids.insert(id?);
                    }
                }
                for slot in 0..catalog.slots.len() {
                    if let Some(index) = catalog.index(slot)? {
                        for row in index.rows() {
                            ids.insert(row?.0);
                        }
                    }
                }
            }
            Ok(ids.into_iter().collect())
        })
    }

    fn inventory(
        db: &ObjectDatabase,
        catalog: Option<&mut Catalog>,
        verify: bool,
        parallel: bool,
        mode: ScanMode,
        mut visit: impl FnMut(Oid, &Object) -> Result<(), Error> + Send,
    ) -> Result<PackInventory, CatalogError> {
        let Some(catalog) = catalog else {
            return Ok(BTreeMap::new());
        };
        catalog.verified = false;
        let mut result = BTreeMap::new();
        for slot in 0..catalog.slots.len() {
            let name = catalog.slots[slot].idx_name.clone();
            let pack_name = pack_name(&name)?;
            let Some(meta) = catalog.pack_dir.lstat(&pack_name).map_err(Error::from)? else {
                return Err(CatalogError::Unavailable(
                    "missing or non-regular indexed pack",
                ));
            };
            if !matches!(meta.kind, Kind::File { .. }) {
                return Err(Error::Malformed("missing or non-regular indexed pack").into());
            }
            // A MIDX can omit duplicate objects and carries neither CRCs nor
            // exact record ends. Rebuild a complete forward index from the
            // bounded stream before validating MIDX locations against it.
            if !catalog.slots[slot].has_index && catalog.slots[slot].index.is_none() {
                let (file, _) = catalog
                    .pack_dir
                    .open_read(&pack_name)
                    .map_err(Error::from)?;
                let rebuilt = pack::index_stream(file, db.kind, || Ok(()))?;
                if rebuilt.hash != idx_oid(&name, db.kind)? {
                    return Err(Error::Checksum("pack name").into());
                }
                catalog.index_budget = catalog
                    .index_budget
                    .checked_sub(rebuilt.index.len())
                    .ok_or(Error::Limit("pack index budget"))?;
                catalog.slots[slot].index = Some(Arc::new(Index::parse(db.kind, rebuilt.index)?));
            }
            let need_rows = mode != ScanMode::Fsck || !catalog.midx.is_empty();
            let index = catalog
                .index(slot)?
                .ok_or(Error::Malformed("MIDX pack has no index"))?;
            if need_rows {
                let rows = index.rows().collect::<Result<BTreeMap<_, _>, _>>()?;
                result.insert(name, rows);
            }
        }
        let full_layers: Vec<&Midx> = catalog
            .midx
            .iter()
            .map(|layer| {
                layer
                    .as_full()
                    .ok_or(Error::Malformed("positional MIDX in full catalog"))
            })
            .collect::<Result<_, _>>()?;
        Midx::validate_layers(&full_layers, db.kind, &result)?;
        if mode == ScanMode::Fsck {
            // The registry reuses the catalog indexes after validation.
            result.clear();
        }
        if verify {
            let visit = std::sync::Mutex::new(&mut visit);
            Self::verify_inventory(db, catalog, parallel, mode, |id, object| {
                let mut inspect = visit
                    .lock()
                    .map_err(|_| Error::Malformed("pack visitor failed"))?;
                inspect(id, object)
            })?;
        }
        Ok(result)
    }

    fn verify_inventory(
        db: &ObjectDatabase,
        catalog: &mut Catalog,
        parallel: bool,
        mode: ScanMode,
        visit: impl Fn(Oid, &Object) -> Result<(), Error> + Sync,
    ) -> Result<(), CatalogError> {
        for slot in 0..catalog.slots.len() {
            if parallel && Self::scan_parallel(catalog, slot, mode, &visit)? {
                continue;
            }
            Self::verify_slot(db, catalog, slot, mode, &visit)?;
        }
        catalog.verified = true;
        Ok(())
    }

    /// Reuse records from the same opened catalog whose physical entries
    /// were verified by pack_inventory. A base must already be in the output
    /// so a record can never introduce an external or forward dependency.
    pub(crate) fn reuse_pack_records<W: std::io::Write>(
        &mut self,
        selected: &BTreeSet<Oid>,
        writer: &mut pack::write::PackWriter<W>,
    ) -> Result<BTreeSet<Oid>, crate::Error> {
        if let Some(Some(catalog)) = &self.catalog
            && !catalog.verified
        {
            return Err(Error::Malformed("pack catalog was not verified").into());
        }
        if let Some(Some(catalog)) = &mut self.catalog
            && self.db.borrow().replacements.is_empty()
            && selected.len() >= 4096
            && catalog
                .slots
                .iter()
                .map(|slot| slot.index.as_ref().map_or(0, |i| i.object_count()))
                .sum::<usize>()
                <= selected.len() * 2
        {
            return Self::reuse_dense(catalog, selected, writer);
        }
        self.copy_selected::<_, crate::Error>(selected, writer, true, CopyChecks::Inventory)
    }

    // Visit the same verified indexes in physical order. Translate each
    // selected OID once to an output row. Duplicate records, forward references
    // and bases outside the selection may be skipped here. The caller encodes
    // every remaining ID from a verified read before publishing the pack.
    fn reuse_dense<W: std::io::Write>(
        catalog: &mut Catalog,
        selected: &BTreeSet<Oid>,
        writer: &mut pack::write::PackWriter<W>,
    ) -> Result<BTreeSet<Oid>, crate::Error> {
        let positions: HashMap<crate::ObjectId, _> = selected
            .iter()
            .enumerate()
            .map(|(i, &id)| (id.into(), i))
            .collect();
        let mut rows = vec![None; selected.len()];
        let mut compressed = Vec::new();
        for slot in 0..catalog.slots.len() {
            let index = catalog.slots[slot]
                .index
                .clone()
                .ok_or(Error::Malformed("missing verified index"))?;
            let pack = catalog.open_pack(slot).map_err(Error::from)?;
            pack.verify()?;
            let mut offsets = None;
            for entry in index.entries_in_pack_order() {
                let entry = entry?;
                let id = entry.oid.ok_or(Error::Malformed("missing indexed ID"))?;
                let Some(&row) = positions.get(&id.into()) else {
                    continue;
                };
                if rows[row].is_some() {
                    continue;
                }
                // Stream oversized non-delta blobs in bounded 64 KiB chunks instead of
                // buffering up to 256 MiB of compressed bytes in `compressed`.
                let rec_len = pack.record_len(entry)?;
                if rec_len > 16 * 1024 * 1024
                    && matches!(
                        pack.record_kind(entry)?,
                        pack::Kind::Object(ObjectKind::Blob)
                    )
                {
                    rows[row] =
                        Some(writer.emit_reused_stream(rec_len, |out| {
                            pack.stream_raw_record(entry, out)
                        })?);
                    continue;
                }
                let record = pack.read_compressed(entry, &mut compressed)?;
                let base = match record.kind {
                    pack::Kind::Object(_) => None,
                    pack::Kind::Offset(offset) => {
                        offsets
                            .get_or_insert_with(|| pack::PackPositions::new(&index))
                            .at(&index, offset)?
                            .oid
                    }
                    pack::Kind::Reference(id) => Some(id),
                }
                .and_then(|base| {
                    let &i = positions.get(&base.into())?;
                    let (offset, _, depth) = rows[i]?;
                    Some((base, offset, depth))
                });
                rows[row] = writer.emit_reused(&record, base)?;
                if compressed.capacity() > 1024 * 1024 {
                    compressed = Vec::new();
                }
            }
        }
        drop(positions);
        let reused = selected
            .iter()
            .zip(rows)
            .filter_map(|(&id, row)| row.map(|(offset, crc, _)| (id, (offset, crc))))
            .collect::<BTreeMap<_, _>>();
        let ids = reused.keys().copied().collect();
        writer.install_reused(reused);
        Ok(ids)
    }

    /// Reuse the full indexes needed for record copying during a large
    /// reachability walk, avoiding random positional reads for every edge.
    pub(crate) fn prepare_bulk_transfer(&mut self) -> Result<(), Error> {
        self.prepare_bulk_transfer_budgeted(96 * 1024 * 1024, 65_536)
    }

    pub(crate) fn prepare_bulk_transfer_budgeted(
        &mut self,
        delta_cache_bytes: usize,
        delta_cache_entries: usize,
    ) -> Result<(), Error> {
        self.with_catalog(|_, catalog| {
            if let Some(catalog) = catalog {
                catalog.bulk_transfer = true;
                for slot in &mut catalog.slots {
                    if let Some(pack) = &mut slot.pack {
                        pack.enable_scattered_reads();
                    }
                }
                catalog.delta_cache = DeltaBaseCache {
                    max_bytes: delta_cache_bytes,
                    max_entries: delta_cache_entries,
                    ..Default::default()
                };
            }
            Ok(())
        })
    }

    pub(crate) fn reset_delta_cache(&mut self, max_bytes: usize, max_entries: usize) {
        if let Some(Some(catalog)) = &mut self.catalog {
            catalog.delta_cache = DeltaBaseCache {
                max_bytes,
                max_entries,
                ..Default::default()
            };
        }
    }

    /// Plan in physical order before emitting anything, so a disappearing
    /// pack can restart catalog discovery without duplicating output. MIDX
    /// offsets alone cannot establish a CRC or an exact record boundary.
    fn reuse_plan(&mut self, selected: &BTreeSet<Oid>) -> Result<Vec<Vec<(u32, u32)>>, Error> {
        let shards = self.shards();
        let mut loose = LooseShardBloomCache::new();
        self.with_catalog(|db, catalog| {
            let mut plan = Vec::new();
            let Some(catalog) = catalog else {
                return Ok(plan);
            };
            if !db.replacements.is_empty() || catalog.slots.is_empty() {
                return Ok(plan);
            }
            if catalog.bulk_transfer {
                catalog.bulk_transfer = false;
                // The physical copy no longer needs the walk's bases.
                catalog.delta_cache = DeltaBaseCache::default();
                for slot in &mut catalog.slots {
                    if let Some(pack) = &mut slot.pack {
                        pack.sequential_reads();
                    }
                }
            }
            plan.resize_with(catalog.slots.len(), Vec::new);
            for (row, &id) in selected.iter().enumerate() {
                if !catalog.verified && shards.contains(id) {
                    // Fresh negative filters per plan. Unreadable or
                    // oversized shards and all positives still use lstat.
                    loose.populate_on_miss(&db.objects, id);
                    if loose.may_contain(id)
                        && db
                            .objects
                            .lstat(&loose_path(id)?)
                            .map_err(Error::from)?
                            .is_some()
                    {
                        continue;
                    }
                }
                if let Some((slot, entry)) = catalog.lookup(id)?
                    && catalog.index(slot)?.is_some()
                {
                    catalog.open_pack(slot)?.verify()?;
                    // Both ordinals fit the pack object limit. A plan
                    // survives sorting without retaining a second OID set.
                    plan[slot].push((entry.position, row as u32));
                }
            }
            for rows in &mut plan {
                rows.sort_unstable();
            }
            Ok(plan)
        })
    }

    /// Share the checked compressed bytes between verification and output.
    /// A pack/index digest and CRC protect framing, but even a self-consistent
    /// index must not be trusted to assign an object ID. Reconstruct and hash
    /// each candidate with the bounded base cache, without recompressing it.
    pub(crate) fn reuse_selected<W: std::io::Write, E: From<Error> + From<crate::Error>>(
        &mut self,
        selected: &BTreeSet<Oid>,
        writer: &mut pack::write::PackWriter<W>,
        deltas: bool,
        mut account: impl FnMut(Oid, &Object) -> Result<(), E>,
    ) -> Result<BTreeSet<Oid>, E> {
        if let Some(reused) = self.reuse_sparse(selected, writer, deltas, &mut account)? {
            return Ok(reused);
        }
        self.copy_selected(selected, writer, deltas, CopyChecks::Outgoing(&mut account))
    }

    /// Reuse records for a selection that is small beside the packs holding
    /// it, such as a few new commits of a long history. Checksumming those
    /// whole packs and parsing their full indexes would cost far more than
    /// the transfer. Each record is instead checked on its own: its CRC from
    /// the positional index, then its object rebuilt and hashed to the
    /// selected name. A delta is reused only after its base record was
    /// emitted the same way, so no unchecked byte reaches the output.
    ///
    /// Returns `None`, having written nothing, when the ordinary planner
    /// should run: replacement objects, no positional index, or a selection
    /// that covers a substantial share of the stored objects.
    fn reuse_sparse<W: std::io::Write, E: From<Error> + From<crate::Error>>(
        &mut self,
        selected: &BTreeSet<Oid>,
        writer: &mut pack::write::PackWriter<W>,
        deltas: bool,
        account: &mut dyn FnMut(Oid, &Object) -> Result<(), E>,
    ) -> Result<Option<BTreeSet<Oid>>, E> {
        if selected.is_empty() || !self.db.borrow().replacements.is_empty() {
            return Ok(None);
        }
        let shards = self.shards();
        let mut loose = LooseShardBloomCache::new();
        let plan = self.with_points(|db, catalog| {
            let Some(catalog) = catalog else {
                return Ok(None);
            };
            if !catalog.slots.iter().any(|slot| slot.point.is_some())
                && !catalog.midx.iter().any(MidxLayer::is_point)
            {
                return Ok(None);
            }
            let mut stored: usize = catalog
                .midx
                .iter()
                .map(MidxLayer::object_count)
                .fold(0usize, usize::saturating_add);
            for &slot in &catalog.probe_order {
                let count = if let Some(point) = &catalog.slots[slot].point {
                    point.count()
                } else if let Some(index) = &catalog.slots[slot].index {
                    index.object_count()
                } else if catalog.slots[slot].has_index {
                    pack::idx_object_count(
                        &catalog.pack_dir,
                        &catalog.slots[slot].idx_name,
                        catalog.hash,
                    )?
                } else {
                    0
                };
                stored = stored.saturating_add(count);
            }
            if selected.len().saturating_mul(SPARSE_REUSE_RATIO) > stored {
                return Ok(None);
            }
            let mut plan = Vec::new();
            let mut candidates: Vec<(Oid, usize)> = Vec::new();
            for (row, &id) in selected.iter().enumerate() {
                // A read prefers a loose copy. Leave it to the writer.
                if shards.contains(id) {
                    loose.populate_on_miss(&db.objects, id);
                    if loose.may_contain(id)
                        && db
                            .objects
                            .lstat(&loose_path(id)?)
                            .map_err(Error::from)?
                            .is_some()
                    {
                        continue;
                    }
                }
                candidates.push((id, row));
            }
            if catalog.midx.is_empty() && candidates.len() >= 32 {
                // `selected` is a BTreeSet, so `candidates` is already sorted by Oid.
                let mut remaining = candidates;
                for slot in catalog.probe_order.clone() {
                    if remaining.is_empty() {
                        break;
                    }
                    if catalog.positional {
                        catalog.open_slot_index_positional(slot)?;
                    }
                    let mut next_remaining = Vec::new();
                    if let Some(point) = &mut catalog.slots[slot].point {
                        let ids_only: Vec<Oid> = remaining.iter().map(|&(id, _)| id).collect();
                        let hits = point.find_sorted(&ids_only, true)?;
                        for ((id, row), hit) in remaining.into_iter().zip(hits) {
                            if let Some(entry) = hit {
                                plan.push((slot, entry, row));
                            } else {
                                next_remaining.push((id, row));
                            }
                        }
                    } else {
                        for (id, row) in remaining {
                            if let Some(index) = catalog.index(slot)?
                                && let Some(entry) = index.find(id)?
                            {
                                plan.push((slot, entry, row));
                            } else {
                                next_remaining.push((id, row));
                            }
                        }
                    }
                    remaining = next_remaining;
                }
            } else {
                for (id, row) in candidates {
                    if let Some((slot, entry)) = catalog.lookup(id)?
                        && entry.has_crc()
                    {
                        plan.push((slot, entry, row));
                    }
                }
            }
            // Physical order emits a base before the deltas made from it.
            plan.sort_unstable_by_key(|&(slot, entry, _)| (slot, entry.offset));
            // A repack can retire a pack between its discovery and its
            // first read. Open each one here, where that restarts the plan
            // on a fresh catalog. No record can be taken back once written.
            let mut opened = None;
            for &(slot, _, _) in &plan {
                if opened != Some(slot) {
                    catalog.open_pack(slot)?;
                    opened = Some(slot);
                }
            }
            Ok(Some(plan))
        })?;
        let Some(plan) = plan else {
            return Ok(None);
        };
        let Some(Some(catalog)) = self.catalog.as_mut() else {
            return Ok(None);
        };
        let ids: Vec<Oid> = selected.iter().copied().collect();
        let mut output = vec![None; ids.len()];
        // Source record to the name, output offset and depth of its copy.
        let mut copied: HashMap<(usize, u64), (Oid, u64, u8)> = HashMap::new();
        let mut compressed = Vec::new();
        for (slot, entry, row) in plan {
            let id = ids[row];
            let mut decode = catalog.decode.take().unwrap_or_default();
            let record = catalog
                .open_pack(slot)
                .map_err(Error::from)
                .and_then(|pack| pack.read_located(entry, &mut decode, &mut compressed));
            catalog.decode = Some(decode);
            let record = record?;
            let base = match record.kind {
                pack::Kind::Object(_) => None,
                _ if !deltas => continue,
                pack::Kind::Offset(offset) => Some(offset),
                pack::Kind::Reference(base) => catalog
                    .local_base(slot, base)
                    .map_err(Error::from)?
                    .map(|base| base.offset),
            };
            let dependency = if matches!(record.kind, pack::Kind::Object(_)) {
                None
            } else {
                // A base outside the selection, or after this record,
                // leaves the object to be written in full.
                let Some(&copy) = base.and_then(|base| copied.get(&(slot, base))) else {
                    continue;
                };
                Some(copy)
            };
            let checked = Self::resolve_entry(
                Some(self.db.borrow()),
                catalog,
                slot,
                entry,
                BaseCache::Session,
                Some(&record),
                self.object_limit,
            )
            .map_err(Error::from)?;
            if checked.verified_oid != Some(id) {
                loose::verify(id, &checked.object)?;
            }
            if let Some((offset, crc, depth)) = writer.emit_reused(&record, dependency)? {
                account(id, &checked.object)?;
                output[row] = Some((offset, crc));
                copied.insert((slot, entry.offset), (id, offset, depth));
            }
            if compressed.capacity() > 1024 * 1024 {
                compressed = Vec::new();
            }
        }
        let entries = ids
            .into_iter()
            .zip(output)
            .filter_map(|(id, row)| row.map(|row| (id, row)))
            .collect::<BTreeMap<_, _>>();
        let reused = entries.keys().copied().collect();
        writer.install_reused(entries);
        Ok(Some(reused))
    }

    // Batch offsets and delta bases are scoped to one catalog generation.
    // A disappearing unopened pack must fail the operation, never remap slots.
    pub(crate) fn pin_batch_catalog(&mut self) {
        self.pinned = true;
    }

    pub(crate) fn check_batch_density(&mut self, selected: usize) -> Result<(), Error> {
        let stored = self.local_packed_count()?;
        if let Some(Some(catalog)) = &mut self.catalog {
            let dense = selected.saturating_mul(SPARSE_REUSE_RATIO) > stored;
            for slot in 0..catalog.slots.len() {
                if (catalog.slots[slot].evicted || catalog.slots[slot].pack.is_some())
                    && (dense || catalog.slots[slot].point.is_none())
                {
                    catalog.open_pack(slot).map_err(Error::from)?.verify()?;
                }
            }
        }
        Ok(())
    }

    /// Look up a sorted slice of OIDs against the local pack catalog without
    /// verifying whole packs. OIDs that also exist as loose objects are
    /// returned as `None` so callers prefer the loose copy.
    pub(crate) fn batch_lookup_packed(
        &mut self,
        ctx: &mut BatchPackContext,
        sorted_ids: &[Oid],
        need_crc: bool,
    ) -> Result<Vec<Option<(usize, pack::Entry)>>, Error> {
        if sorted_ids.is_empty() || !self.db.borrow().replacements.is_empty() {
            return Ok(vec![None; sorted_ids.len()]);
        }
        let shards = self.shards();
        let loose = &mut ctx.loose;
        #[cfg(unix)]
        let pool = &mut ctx.pool;
        self.with_points(|db, catalog| {
            let mut out = vec![None; sorted_ids.len()];
            let Some(catalog) = catalog else {
                return Ok(out);
            };
            let mut remaining: Vec<(Oid, usize)> = Vec::with_capacity(sorted_ids.len());
            for (idx, &id) in sorted_ids.iter().enumerate() {
                if shards.contains(id) {
                    loose.populate_on_miss(&db.objects, id);
                    if loose.may_contain(id)
                        && db
                            .objects
                            .lstat(&loose_path(id)?)
                            .map_err(Error::from)?
                            .is_some()
                    {
                        continue;
                    }
                }
                remaining.push((id, idx));
            }
            let mut touched_slots = BTreeSet::new();
            if !catalog.midx.is_empty() {
                let mut base = 0usize;
                for layer_idx in 0..catalog.midx.len() {
                    if remaining.is_empty() {
                        break;
                    }
                    catalog.ensure_midx_open(layer_idx)?;
                    let layer_packs = catalog.midx[layer_idx].pack_names().len();
                    let ids_only: Vec<Oid> = remaining.iter().map(|&(id, _)| id).collect();
                    let hits = catalog.midx[layer_idx].find_sorted(&ids_only)?;
                    let mut next = Vec::new();
                    for ((id, idx), hit) in remaining.into_iter().zip(hits) {
                        if let Some((local_slot, offset)) = hit {
                            let slot = base + local_slot;
                            let entry = if !need_crc
                                && !catalog.verified
                                && catalog.slots[slot].index.is_none()
                            {
                                Entry::from_offset(offset, Some(id))
                            } else {
                                catalog.at(slot, offset, Some(id))?
                            };
                            out[idx] = Some((slot, entry));
                            touched_slots.insert(slot);
                        } else {
                            next.push((id, idx));
                        }
                    }
                    remaining = next;
                    base += layer_packs;
                }
            }
            for slot in catalog.probe_order.clone() {
                if remaining.is_empty() {
                    break;
                }
                if catalog.positional {
                    catalog.open_slot_index_positional(slot)?;
                }
                let mut next = Vec::new();
                if let Some(point) = &mut catalog.slots[slot].point {
                    let ids_only: Vec<Oid> = remaining.iter().map(|&(id, _)| id).collect();
                    #[cfg(unix)]
                    let hits =
                        if !point.is_resident() && ids_only.len() >= 256 && point.count() >= 16_384
                        {
                            let workers = std::thread::available_parallelism()
                                .map_or(1, |n| n.get().min(8))
                                .min(ids_only.len() / 128);
                            if workers >= 2 {
                                pool.ensure_workers(workers - 1);
                                let actual = (pool.senders.len() + 1).min(workers);
                                if actual >= 2 {
                                    let chunk = ids_only.len().div_ceil(actual);
                                    let slices: Vec<&[Oid]> = ids_only.chunks(chunk).collect();
                                    let bg_count = slices.len().saturating_sub(1);
                                    let mut receivers = Vec::with_capacity(bg_count);
                                    for (i, slice) in slices[..bg_count].iter().enumerate() {
                                        let (file, fanout, count, width, large_rows) =
                                            point.clone_for_batch()?;
                                        let (reply, rx) = std::sync::mpsc::channel();
                                        pool.senders[i]
                                            .send(BatchJob::Lookup {
                                                file,
                                                fanout: Box::new(fanout),
                                                count,
                                                width,
                                                large_rows,
                                                ids: slice.to_vec(),
                                                need_crc,
                                                reply,
                                            })
                                            .map_err(|_| {
                                                Error::Malformed("pack index batch worker failed")
                                            })?;
                                        receivers.push(rx);
                                    }
                                    let (mut local_file, fanout, count, width, large_rows) =
                                        point.clone_for_batch()?;
                                    let last = slices.last().copied().unwrap_or(&[]);
                                    let tail = pack::point::PointIndex::find_sorted_slice(
                                        &mut local_file,
                                        &fanout,
                                        count,
                                        width,
                                        large_rows,
                                        last,
                                        need_crc,
                                    )?;
                                    let mut merged = Vec::with_capacity(ids_only.len());
                                    for rx in receivers {
                                        let part = rx.recv().map_err(|_| {
                                            Error::Malformed("pack index batch worker failed")
                                        })??;
                                        merged.extend(part);
                                    }
                                    merged.extend(tail);
                                    merged
                                } else {
                                    point.find_sorted(&ids_only, need_crc)?
                                }
                            } else {
                                point.find_sorted(&ids_only, need_crc)?
                            }
                        } else {
                            point.find_sorted(&ids_only, need_crc)?
                        };
                    #[cfg(not(unix))]
                    let hits = point.find_sorted(&ids_only, need_crc)?;
                    for ((id, idx), hit) in remaining.into_iter().zip(hits) {
                        if let Some(entry) = hit {
                            out[idx] = Some((slot, entry));
                            touched_slots.insert(slot);
                        } else {
                            next.push((id, idx));
                        }
                    }
                } else {
                    for (id, idx) in remaining {
                        if let Some(index) = catalog.index(slot)?
                            && let Some(entry) = index.find(id)?
                        {
                            out[idx] = Some((slot, entry));
                            touched_slots.insert(slot);
                        } else {
                            next.push((id, idx));
                        }
                    }
                }
                remaining = next;
            }
            for slot in touched_slots {
                catalog.open_pack(slot)?;
            }
            Ok(out)
        })
    }

    /// Resolve, CRC32+OID authenticate, optionally parse tree children, and
    /// optionally capture ready-to-emit compressed records for a batch of
    /// packed objects sorted by `(slot, entry.offset)`.
    pub(crate) fn batch_resolve_packed(
        &mut self,
        ctx: &mut BatchPackContext,
        items: &[(Oid, usize, pack::Entry)],
        want_trees: bool,
        collect_blobs: bool,
        capture: Option<CaptureConfig>,
    ) -> Result<BatchResolveResult, Error> {
        let mut total = BatchResolveResult::default();
        if items.is_empty() {
            return Ok(total);
        }
        let hash = self.db.borrow().kind;
        let object_limit = self.object_limit;
        let Some(Some(catalog)) = self.catalog.as_mut() else {
            return Err(Error::Malformed("missing pack catalog"));
        };
        let mut fallback_items: Vec<(Oid, usize, pack::Entry)> = Vec::new();
        let mut start = 0usize;
        while start < items.len() {
            let slot = items[start].1;
            let mut end = start + 1;
            while end < items.len() && items[end].1 == slot {
                end += 1;
            }
            let slice = &items[start..end];
            start = end;
            let slot_idx_name = catalog.slots[slot].idx_name.clone();
            if ctx
                .slot_names
                .get(&slot)
                .is_some_and(|name| name != &slot_idx_name)
            {
                ctx.reset_caches();
            }
            ctx.slot_names.insert(slot, slot_idx_name);
            let pack = catalog.open_pack(slot).map_err(Error::from)?;
            #[cfg(unix)]
            let parallel = slice.len() >= 192 && self.db.borrow().replacements.is_empty();
            #[cfg(unix)]
            if parallel {
                let workers = std::thread::available_parallelism()
                    .map_or(1, |n| n.get().min(8))
                    .min(slice.len() / 96);
                if workers >= 2 {
                    ctx.pool.ensure_workers(workers - 1);
                    let actual = (ctx.pool.senders.len() + 1).min(workers);
                    if actual >= 2 {
                        const BATCH_WINDOW_SIZE: usize = 16 * 1024;
                        const BATCH_MAX_WINDOWS: usize = 64;
                        let chunk_len = slice.len().div_ceil(actual);
                        let chunks: Vec<&[(Oid, usize, pack::Entry)]> =
                            slice.chunks(chunk_len).collect();
                        let bg_count = chunks.len().saturating_sub(1);
                        let mut receivers = Vec::with_capacity(bg_count);
                        for (i, chunk) in chunks[..bg_count].iter().enumerate() {
                            let need_pack = ctx.pool.worker_slots[i] != Some(slot);
                            let reader =
                                if need_pack {
                                    ctx.pool.worker_slots[i] = Some(slot);
                                    Some(pack.private_window_reader(
                                        BATCH_WINDOW_SIZE,
                                        BATCH_MAX_WINDOWS,
                                    )?)
                                } else {
                                    None
                                };
                            let cap = capture.as_ref().map(|c| CaptureConfig {
                                compression: c.compression,
                                reuse_deltas: c.reuse_deltas,
                                excluded_offsets: Arc::clone(&c.excluded_offsets),
                                budget_bytes: Arc::clone(&c.budget_bytes),
                            });
                            let (reply, rx) = std::sync::mpsc::channel();
                            ctx.pool.senders[i]
                                .send(BatchJob::Resolve {
                                    pack: reader,
                                    slot,
                                    hash,
                                    object_limit,
                                    items: chunk.to_vec(),
                                    want_trees,
                                    collect_blobs,
                                    capture: cap,
                                    reply,
                                })
                                .map_err(|_| Error::Malformed("pack resolve worker failed"))?;
                            receivers.push(rx);
                        }
                        if ctx
                            .main_pack
                            .as_ref()
                            .is_none_or(|(cached_slot, _)| *cached_slot != slot)
                        {
                            let reader =
                                pack.private_window_reader(BATCH_WINDOW_SIZE, BATCH_MAX_WINDOWS)?;
                            ctx.main_pack = Some((slot, reader));
                        }
                        let local_cap = capture.as_ref().map(|c| CaptureConfig {
                            compression: c.compression,
                            reuse_deltas: c.reuse_deltas,
                            excluded_offsets: Arc::clone(&c.excluded_offsets),
                            budget_bytes: Arc::clone(&c.budget_bytes),
                        });
                        let last = chunks.last().copied().unwrap_or(&[]);
                        let local_res = match ctx.main_pack.as_mut() {
                            Some((_, local_reader)) => resolve_pack_chunk(
                                local_reader,
                                slot,
                                hash,
                                object_limit,
                                last,
                                want_trees,
                                collect_blobs,
                                local_cap.as_ref(),
                                &mut ctx.main_state,
                            ),
                            None => Err(Error::Malformed("missing worker pack reader")),
                        };
                        let mut parts = Vec::with_capacity(chunks.len());
                        let mut first_err: Option<Error> = None;
                        for rx in receivers {
                            match rx.recv() {
                                Ok((res, work, perf)) => {
                                    super::add_scan_work(&work);
                                    add_scan_perf(&perf);
                                    match res {
                                        Ok(part) => parts.push(part),
                                        Err(err) if first_err.is_none() => first_err = Some(err),
                                        Err(_) => {}
                                    }
                                }
                                Err(_) if first_err.is_none() => {
                                    first_err =
                                        Some(Error::Malformed("pack resolve worker failed"));
                                }
                                Err(_) => {}
                            }
                        }
                        if let Some(err) = first_err {
                            return Err(err);
                        }
                        parts.push(local_res?);
                        for (part, fb) in parts {
                            total.child_trees.extend(part.child_trees);
                            total.child_blobs.extend(part.child_blobs);
                            total.captured.extend(part.captured);
                            fallback_items.extend(fb);
                        }
                        continue;
                    }
                }
            }
            let (part, fb) = resolve_pack_chunk(
                pack,
                slot,
                hash,
                object_limit,
                slice,
                want_trees,
                collect_blobs,
                capture.as_ref(),
                &mut ctx.main_state,
            )?;
            total.child_trees.extend(part.child_trees);
            total.child_blobs.extend(part.child_blobs);
            total.captured.extend(part.captured);
            fallback_items.extend(fb);
        }

        // Resolve any REF_DELTA / external-base items on the main thread with
        // full catalog access.
        for (oid, slot, entry) in fallback_items {
            let checked = Self::resolve_entry(
                Some(self.db.borrow()),
                catalog,
                slot,
                entry,
                BaseCache::Session,
                None,
                object_limit,
            )
            .map_err(Error::from)?;
            if checked.verified_oid != Some(oid) {
                loose::verify(oid, &checked.object)?;
            }
            if want_trees {
                if checked.object.kind != ObjectKind::Tree {
                    return Err(Error::UnexpectedKind {
                        expected: ObjectKind::Tree,
                        actual: checked.object.kind,
                    });
                }
                extract_tree_children(
                    &checked.object.data,
                    hash,
                    collect_blobs,
                    &mut total.child_trees,
                    &mut total.child_blobs,
                )?;
            }
            if capture.is_some() {
                total.captured.push(CapturedPacked {
                    oid,
                    slot,
                    entry,
                    payload: CapturedPayload::Fallback,
                });
            }
        }
        Ok(total)
    }

    /// Only for private staging. The receiver must resolve every indexed
    /// object, check its expected ID, type, depth and cumulative size, and
    /// validate connectivity before making the pack visible.
    pub(crate) fn stage_selected<W: std::io::Write, E: From<Error> + From<crate::Error>>(
        &mut self,
        selected: &BTreeSet<Oid>,
        writer: &mut pack::write::PackWriter<W>,
        check: impl Fn() -> Result<(), E>,
    ) -> Result<BTreeSet<Oid>, E> {
        self.copy_selected(selected, writer, true, CopyChecks::Quarantine(&check))
    }

    fn copy_selected<W: std::io::Write, E: From<Error> + From<crate::Error>>(
        &mut self,
        selected: &BTreeSet<Oid>,
        writer: &mut pack::write::PackWriter<W>,
        deltas: bool,
        mut checks: CopyChecks<'_, E>,
    ) -> Result<BTreeSet<Oid>, E> {
        let plan = self.reuse_plan(selected)?;
        let Some(Some(catalog)) = self.catalog.as_mut() else {
            return Ok(BTreeSet::new());
        };
        let mut output = vec![None; selected.len()];
        let mut compressed = Vec::new();
        let mut cache = ResolvedBases::default();
        for (slot, mut records) in plan.into_iter().enumerate() {
            if records.is_empty() {
                continue;
            }
            let index = catalog.slots[slot]
                .index
                .clone()
                .ok_or(Error::Malformed("missing reuse index"))?;
            catalog.reuse_positions = None;
            let mut rows = vec![u32::MAX; index.object_count()];
            for &(pos, row) in &records {
                rows[pos as usize] = row;
            }
            // REF_DELTA can point forward. Wake it only when this
            // physical base was emitted. Another pack's copy never
            // authorizes a dependency in the quarantined stream.
            let mut waiting = BTreeMap::<u32, Vec<(u32, u32)>>::new();
            records.reverse();
            while let Some((pos, row)) = records.pop() {
                if let CopyChecks::Quarantine(check) = &checks {
                    check()?;
                }
                let entry = index.entry_at(pos as usize)?;
                let id = entry.oid.ok_or(Error::Malformed("missing indexed ID"))?;
                if self.object_limit.is_none() && !matches!(checks, CopyChecks::Outgoing(_)) {
                    let rec_len = catalog
                        .open_pack(slot)
                        .map_err(Error::from)?
                        .record_len(entry)?;
                    if rec_len > 16 * 1024 * 1024
                        && matches!(
                            catalog
                                .open_pack(slot)
                                .map_err(Error::from)?
                                .record_kind(entry)?,
                            pack::Kind::Object(ObjectKind::Blob)
                        )
                    {
                        if !catalog.verified && matches!(checks, CopyChecks::Inventory) {
                            let mut decode = catalog.decode.take().unwrap_or_default();
                            let verified = catalog.slots[slot]
                                .pack
                                .as_mut()
                                .ok_or(Error::Malformed("missing open pack"))?
                                .verify_raw_base_streaming(entry, id, 0, false, &mut decode);
                            catalog.decode = Some(decode);
                            let _ =
                                verified?.ok_or(Error::Malformed("expected direct blob record"))?;
                        }
                        let pack = catalog.open_pack(slot).map_err(Error::from)?;
                        let result = writer.emit_reused_stream(rec_len, |out| {
                            pack.stream_raw_record(entry, out)
                        })?;
                        output[row as usize] = Some(result);
                        if let Some(pending) = waiting.remove(&pos) {
                            records.extend(pending);
                        }
                        continue;
                    }
                }
                let record = catalog
                    .open_pack(slot)
                    .map_err(Error::from)?
                    .read_compressed(entry, &mut compressed)?;
                let base_offset = match record.kind {
                    pack::Kind::Object(_) => None,
                    _ if !deltas => continue,
                    pack::Kind::Offset(offset) => Some(offset),
                    pack::Kind::Reference(id) => {
                        let Some(offset) = index.find_offset(id)? else {
                            continue;
                        };
                        Some(offset)
                    }
                };
                let dependency = if let Some(offset) = base_offset {
                    let (_, positions) = catalog
                        .reuse_positions
                        .get_or_insert_with(|| (slot, pack::PackPositions::new(&index)));
                    let base = positions.at(&index, offset)?;
                    let base_row = rows[base.position as usize];
                    let base_id = base.oid.ok_or(Error::Malformed("missing indexed base"))?;
                    if base_row == u32::MAX {
                        if matches!(checks, CopyChecks::Quarantine(_))
                            && !selected.contains(&base_id)
                        {
                            // A branch cut can exclude the physical base.
                            // Authenticate the first selected record in full.
                            let resolved = Self::resolve_entry(
                                Some(self.db.borrow()),
                                catalog,
                                slot,
                                entry,
                                BaseCache::Session,
                                Some(&record),
                                self.object_limit,
                            )
                            .map_err(Error::from)?;
                            output[row as usize] = Some(writer.emit_base(&resolved.object)?);
                            if let Some(pending) = waiting.remove(&pos) {
                                records.extend(pending);
                            }
                        }
                        continue;
                    }
                    let Some((offset, _, depth)) = output[base_row as usize] else {
                        waiting.entry(base.position).or_default().push((pos, row));
                        continue;
                    };
                    Some((base_id, offset, depth))
                } else {
                    None
                };
                let verified = if matches!(checks, CopyChecks::Outgoing(_))
                    || (!catalog.verified && matches!(checks, CopyChecks::Inventory))
                {
                    Some(
                        Self::resolve_entry(
                            Some(self.db.borrow()),
                            catalog,
                            slot,
                            entry,
                            BaseCache::Batch(&mut cache),
                            Some(&record),
                            self.object_limit,
                        )
                        .map_err(Error::from)?,
                    )
                } else {
                    None
                };
                if let Some(result) = writer.emit_reused(&record, dependency)? {
                    if let (CopyChecks::Outgoing(visit), Some(checked)) = (&mut checks, verified) {
                        visit(id, &checked.object)?;
                    }
                    output[row as usize] = Some(result);
                    if let Some(pending) = waiting.remove(&pos) {
                        records.extend(pending);
                    }
                }
                if compressed.capacity() > 1024 * 1024 {
                    compressed = Vec::new();
                }
            }
        }
        catalog.reuse_positions = None;
        let entries = selected
            .iter()
            .zip(output)
            .filter_map(|(&id, row)| row.map(|(offset, crc, _)| (id, (offset, crc))))
            .collect::<BTreeMap<_, _>>();
        let reused = entries.keys().copied().collect();
        writer.install_reused(entries);
        Ok(reused)
    }

    /// Inventory has already parsed or reconstructed each forward index.
    /// Reuse those exact rows to check reverse order without a second read.
    pub(crate) fn verify_reverse_indexes(&self, mut report: impl FnMut(Error)) {
        if let Some(Some(catalog)) = &self.catalog {
            for slot in &catalog.slots {
                if let Err(error) = pack::verify_reverse_with_index(
                    &catalog.pack_dir,
                    &slot.idx_name,
                    catalog.hash,
                    slot.index.as_deref(),
                ) {
                    report(error);
                }
            }
        }
    }

    /// Check optional `.mtimes` sidecars for each pack in the opened catalog.
    pub(crate) fn verify_mtimes_files(&self, mut report: impl FnMut(Error)) {
        if let Some(Some(catalog)) = &self.catalog {
            for slot in &catalog.slots {
                if let Err(error) = pack::verify_mtimes_with_index(
                    &catalog.pack_dir,
                    &slot.idx_name,
                    catalog.hash,
                    slot.index.as_deref(),
                ) {
                    report(error);
                }
            }
        }
    }

    pub(crate) fn rebuilt_indexes(&self) -> impl Iterator<Item = &[u8]> {
        self.catalog
            .iter()
            .flatten()
            .flat_map(|catalog| &catalog.slots)
            .filter(|slot| !slot.has_index && slot.index.is_some())
            .map(|slot| slot.idx_name.as_slice())
    }

    /// A pack and its index can retain their names when the verified pack
    /// already contains exactly the requested objects.
    pub(crate) fn verified_single_pack(&self, name: &[u8]) -> Option<(Oid, &[u8])> {
        let catalog = self.catalog.as_ref()?.as_ref()?;
        if !catalog.verified {
            return None;
        }
        let [slot] = catalog.slots.as_slice() else {
            return None;
        };
        let index = slot.index.as_ref()?;
        let hash = index.pack_hash();
        let canonical = format!("pack-{}.idx", crate::ObjectId::from(hash));
        (slot.has_index && slot.idx_name == name && canonical.as_bytes() == name)
            .then_some((hash, index.as_bytes()))
    }

    /// Visit staged physical records without constructing a second inventory
    /// of every OID or retaining a pack's worth of decoded connectivity.
    pub(crate) fn visit_cloned_packs<E: From<Error>>(
        &self,
        mut visit: impl FnMut(Oid, &Object) -> Result<(), E>,
    ) -> Result<(), E> {
        let db = self.db.borrow();
        let Some(mut catalog) = Catalog::open(&db.objects, db.kind)? else {
            return Err(Error::Malformed("missing cloned pack directory").into());
        };
        for slot in 0..catalog.slots.len() {
            catalog.index(slot).map_err(Error::from)?;
            let index = catalog.slots[slot]
                .index
                .clone()
                .ok_or(Error::Malformed("missing cloned index"))?;
            let name = &catalog.slots[slot].idx_name;
            let spelled = idx_oid(name, db.kind)?;
            if index.pack_hash() != spelled {
                return Err(Error::Checksum("cloned pack index name").into());
            }
            catalog.open_pack(slot).map_err(Error::from)?.verify()?;
            Self::visit_index(
                Some(db),
                &mut catalog,
                slot,
                index.entries_in_pack_order(),
                false,
                &mut visit,
            )?;
        }
        Ok(())
    }

    fn visit_index<E: From<Error>>(
        db: Option<&ObjectDatabase>,
        catalog: &mut Catalog,
        slot: usize,
        entries: impl ExactSizeIterator<Item = Result<Entry, Error>>,
        stream_large_blobs: bool,
        mut visit: impl FnMut(Oid, &Object) -> Result<(), E>,
    ) -> Result<u64, E> {
        if entries.len() > pack::MAX_PACK_OBJECTS {
            return Err(Error::Limit("indexed transfer pack object count").into());
        }
        let mut bytes = 0u64;
        let mut bases = ResolvedBases::default();
        for entry in entries {
            let entry = entry?;
            let id = entry.oid.ok_or(Error::Malformed("missing indexed ID"))?;
            if stream_large_blobs
                && let Some(size) = catalog
                    .stream_large_blob(slot, entry, id)
                    .map_err(Error::from)?
            {
                bytes += size as u64;
                if bytes > pack::MAX_STREAM_PACK {
                    return Err(
                        Error::Limit("indexed transfer pack delta depth or inflated size").into(),
                    );
                }
                let blob = Object {
                    kind: ObjectKind::Blob,
                    data: Vec::new(),
                };
                visit(id, &blob)?;
                continue;
            }
            let verified = Self::resolve_entry(
                db,
                catalog,
                slot,
                entry,
                BaseCache::Batch(&mut bases),
                None,
                None,
            )
            .map_err(Error::from)?;
            bytes += verified.object.data.len() as u64;
            if verified.depth > usize::from(pack::transfer::MAX_DEPTH)
                || bytes > pack::MAX_STREAM_PACK
            {
                return Err(
                    Error::Limit("indexed transfer pack delta depth or inflated size").into(),
                );
            }
            visit(id, &verified.object)?;
        }
        Ok(bytes)
    }

    // Split large indexed packs in physical order. Workers use the same
    // immutable index and positional reads on the already verified handle.
    // The callback never retains a queue of reconstructed object bodies.
    fn scan_parallel<E: From<Error> + Send>(
        catalog: &mut Catalog,
        slot: usize,
        mode: ScanMode,
        visit: impl Fn(Oid, &Object) -> Result<(), E> + Sync,
    ) -> Result<bool, E> {
        let transfer = mode == ScanMode::Transfer;
        let index = catalog.slots[slot]
            .index
            .clone()
            .ok_or(Error::Malformed("missing scan index"))?;
        let count = index.object_count();
        if !cfg!(unix) || count < 4096 {
            return Ok(false);
        }
        let cap = match (transfer, count) {
            (true, 65_536..) => 10,
            (false, 100_000..) => 12,
            _ => 6,
        };
        let workers = std::thread::available_parallelism().map_or(1, |n| n.get().min(cap));
        if workers < 2 {
            return Ok(false);
        }
        let dir = catalog.pack_dir.clone();
        let hash = catalog.hash;
        let pack = catalog.open_pack(slot).map_err(Error::from)?;
        pack.verify()?;
        // A maintenance inventory may resolve external REF_DELTA bases.
        // Keep that path on the original multi-pack catalog.
        if !transfer {
            for entry in index.entries_in_pack_order() {
                if let pack::Kind::Reference(id) = pack.record_kind(entry?)?
                    && index.find(id)?.is_none()
                {
                    return Ok(false);
                }
            }
        }
        use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering::Relaxed};
        let next = AtomicUsize::new(0);
        let inflated = AtomicU64::new(0);
        let chunk = count.div_ceil(workers * 8).clamp(1024, 8192);
        let scan = |reader| {
            let mut local = Catalog::single_pack(&dir, hash, index.clone(), reader);
            loop {
                let first = next.fetch_add(chunk, Relaxed);
                if first >= count {
                    break;
                }
                let batch = index
                    .entries_in(first..count.min(first + chunk))
                    .collect::<Result<Vec<_>, _>>()?;
                let mut bases = local.delta_cache(0, &batch).map_err(Error::from)?;
                for entry in batch {
                    bases.current_offset = entry.offset;
                    let id = entry.oid.ok_or(Error::Malformed("missing indexed ID"))?;
                    if matches!(
                        mode,
                        ScanMode::Fsck | ScanMode::VerifyOnly | ScanMode::Transfer
                    ) && let Some(size) =
                        local.stream_large_blob(0, entry, id).map_err(Error::from)?
                    {
                        if transfer
                            && inflated.fetch_add(size as u64, Relaxed) + size as u64
                                > pack::MAX_STREAM_PACK
                        {
                            return Err(Error::Limit(
                                "indexed transfer pack delta depth or inflated size",
                            )
                            .into());
                        }
                        visit(
                            id,
                            &Object {
                                kind: ObjectKind::Blob,
                                data: Vec::new(),
                            },
                        )?;
                        continue;
                    }
                    let object = Self::resolve_entry(
                        None,
                        &mut local,
                        0,
                        entry,
                        BaseCache::Batch(&mut bases),
                        None,
                        None,
                    )
                    .map_err(Error::from)?;
                    if transfer {
                        let len = object.object.data.len() as u64;
                        if object.depth > usize::from(pack::transfer::MAX_DEPTH)
                            || inflated.fetch_add(len, Relaxed) + len > pack::MAX_STREAM_PACK
                        {
                            return Err(Error::Limit(
                                "indexed transfer pack delta depth or inflated size",
                            )
                            .into());
                        }
                    }
                    visit(id, &object.object)?;
                }
            }
            Ok::<_, E>((
                super::hotpath_counters().pack_record_reads,
                odb_perf_counters(),
            ))
        };
        std::thread::scope(|scope| {
            let mut handles = Vec::new();
            for _ in 0..workers {
                let mut reader = pack.scan_reader()?;
                if transfer {
                    reader.scattered_reads();
                }
                let scan = &scan;
                let next_ref = &next;
                handles.push(
                    std::thread::Builder::new()
                        .spawn_scoped(scope, move || {
                            let result = scan(reader);
                            if result.is_err() {
                                next_ref.store(count, Relaxed);
                            }
                            result
                        })
                        .map_err(Error::from)?,
                );
            }
            for handle in handles {
                let (reads, counters) = handle
                    .join()
                    .map_err(|_| Error::Malformed("pack scan worker failed"))??;
                super::count_work(|w| w.pack_record_reads += reads);
                add_scan_perf(&counters);
            }
            Ok(true)
        })
    }

    /// Verify a private pack against its index, keeping only bounded
    /// delta bases in memory. An index never grants trust in an object's ID.
    pub(crate) fn inspect_indexed_pack<E: From<Error> + Send>(
        anchor: &Anchor,
        hash: HashKind,
        index: Vec<u8>,
        visit: impl Fn(Oid, &Object) -> Result<(), E> + Sync,
    ) -> Result<VerifiedPack, E> {
        if index.len() > PACK_INDEX_LIMIT {
            return Err(Error::Limit("pack index size").into());
        }
        let index = Arc::new(Index::parse(hash, index)?);
        let pack_hash = index.pack_hash();
        let mut catalog = Catalog::indexed_transfer(anchor, b"pack", hash, index.clone())?;
        if index.object_count() > pack::MAX_PACK_OBJECTS {
            return Err(Error::Limit("indexed transfer pack object count").into());
        }
        if !Self::scan_parallel(&mut catalog, 0, ScanMode::Transfer, &visit)? {
            Self::visit_index(
                None,
                &mut catalog,
                0,
                index.entries_in_pack_order(),
                true,
                visit,
            )?;
        }
        Ok(VerifiedPack {
            catalog,
            index,
            pack_hash,
        })
    }

    /// Validate a small single pack in parallel, sharing the immutable
    /// index. Each worker keeps only a bounded cache of verified bases.
    pub(crate) fn inspect_local_pack<E: From<Error> + Send>(
        anchor: &Anchor,
        hash: HashKind,
        name: &[u8],
        index_name: &[u8],
        expected: Oid,
        inspect: impl Fn(Oid, &Object) -> Result<(), E> + Sync,
    ) -> Result<(), E> {
        let raw = pack::read_index(anchor, index_name, hash, PACK_INDEX_LIMIT)?
            .ok_or(Error::Malformed("missing cloned index"))?;
        let index = Arc::new(Index::parse(hash, raw)?);
        if index.pack_hash() != expected {
            return Err(Error::Checksum("cloned pack index name").into());
        }
        let count = index.entries_in_pack_order().len();
        if count > pack::MAX_PACK_OBJECTS {
            return Err(Error::Limit("indexed transfer pack object count").into());
        }
        let scan = |start, len| {
            let mut catalog = Catalog::indexed_transfer(anchor, name, hash, index.clone())?;
            let entries = index.entries_in(start..count.min(start + len));
            Self::visit_index(None, &mut catalog, 0, entries, false, &inspect)
        };
        let workers = if count >= 512 {
            std::thread::available_parallelism().map_or(1, |count| count.get().min(4))
        } else {
            1
        };
        if workers == 1 {
            return scan(0, count).map(drop);
        }
        let bytes = std::thread::scope(|scope| {
            let mut handles = Vec::new();
            let mut bytes = 0;
            let len = count.div_ceil(workers);
            for start in (0..count).step_by(len) {
                match std::thread::Builder::new().spawn_scoped(scope, move || scan(start, len)) {
                    Ok(worker) => handles.push(worker),
                    Err(_) => bytes += scan(start, len)?,
                }
            }
            for worker in handles {
                bytes += worker
                    .join()
                    .map_err(|_| Error::Malformed("cloned pack worker failed"))??;
            }
            Ok::<_, E>(bytes)
        })?;
        if bytes > pack::MAX_STREAM_PACK {
            return Err(Error::Limit("indexed transfer pack inflated size").into());
        }
        Ok(())
    }

    pub(crate) fn resolve_prefix(&mut self, hex: &[u8]) -> Result<Option<Oid>, Error> {
        let local = self.with_points(|db, catalog| Self::find_prefix(db, catalog, hex, None))?;
        self.resolve_alternate_prefix(hex, local)
    }

    pub(crate) fn resolve_prefix_cached(
        &mut self,
        hex: &[u8],
        loose: &mut LoosePrefixes,
    ) -> Result<Option<Oid>, Error> {
        let local =
            self.with_points(|db, catalog| Self::find_prefix(db, catalog, hex, Some(loose)))?;
        self.resolve_alternate_prefix(hex, local)
    }

    /// An abbreviation is ambiguous when two stores match different objects.
    fn resolve_alternate_prefix(
        &mut self,
        hex: &[u8],
        mut found: Option<Oid>,
    ) -> Result<Option<Oid>, Error> {
        for alternate in &mut self.alternates {
            if let Some(oid) = alternate.resolve_prefix(hex)? {
                if found.is_some_and(|previous| previous != oid) {
                    return Err(Error::Malformed("ambiguous abbreviated object ID"));
                }
                found = Some(oid);
            }
        }
        Ok(found)
    }

    fn find_prefix(
        db: &ObjectDatabase,
        catalog: Option<&mut Catalog>,
        hex: &[u8],
        loose: Option<&mut LoosePrefixes>,
    ) -> Result<Option<Oid>, CatalogError> {
        let width = db.kind.byte_len();
        let mut full = [b'0'; 64];
        full[..hex.len()].copy_from_slice(hex);
        let lower = Oid::from_hex(&full[..width * 2]).map_err(Error::from)?;
        let prefix = &lower.as_bytes()[..hex.len().div_ceil(2)];
        let mut result = None;
        let mut record = |oid| {
            if result.is_some_and(|previous| previous != oid) {
                return Err(Error::Malformed("ambiguous abbreviated object ID"));
            }
            result = Some(oid);
            Ok(())
        };
        let fanout = [hex[0], hex[1]];
        let load = || -> Result<_, Error> {
            if db.objects.lstat(&fanout)?.is_some() {
                Ok(db.objects.read_dir(&fanout)?)
            } else {
                Ok(Vec::new())
            }
        };
        let sorted = loose.is_some();
        let local;
        let entries = if let Some(loose) = loose {
            match loose.fanouts.entry(fanout) {
                std::collections::btree_map::Entry::Occupied(entry) => entry.into_mut(),
                std::collections::btree_map::Entry::Vacant(entry) => {
                    let mut entries = load()?;
                    entries.sort_unstable_by(|a, b| a.0.cmp(&b.0));
                    entry.insert(entries)
                }
            }
            .as_slice()
        } else {
            local = load()?;
            &local
        };
        let suffix = &hex[2..];
        let start = if sorted {
            entries.partition_point(|(name, _)| name.as_slice() < suffix)
        } else {
            0
        };
        for (name, kind) in &entries[start..] {
            if sorted && !name.starts_with(suffix) {
                break;
            }
            if name.len() != width * 2 - 2 || !name.starts_with(suffix) {
                continue;
            }
            let spelling = [&fanout[..], name].concat();
            if let Ok(oid) = Oid::from_hex(&spelling) {
                if !matches!(kind, Kind::File { .. }) {
                    return Err(Error::Malformed("non-regular loose object").into());
                }
                record(oid)?;
            }
        }
        if let Some(catalog) = catalog {
            for layer_idx in 0..catalog.midx.len() {
                catalog.ensure_midx_open(layer_idx)?;
                catalog.midx[layer_idx].prefix(db.kind, lower, prefix, hex.len(), &mut record)?;
            }
            for slot in catalog.probe_order.clone() {
                if catalog.positional {
                    catalog.open_slot_index_positional(slot)?;
                }
                if let Some(point) = &mut catalog.slots[slot].point {
                    point.prefix(lower, hex.len(), &mut record)?;
                } else if let Some(index) = catalog.index(slot)? {
                    for oid in index.with_prefix(prefix, hex.len()) {
                        record(oid?)?;
                    }
                }
            }
        }
        Ok(result)
    }

    pub(crate) fn peel(
        &mut self,
        mut oid: Oid,
        expected: Option<ObjectKind>,
    ) -> Result<(Oid, Object), Error> {
        // Thousands of branches can alternate between just a few tips.
        // Bound verified direct results to four small commits per session.
        // Tags, failed reads and verification still take the ordinary path.
        let reuse = expected.is_none()
            && !self.verify_packs
            && !self.disable_loose_bloom
            && !self.pinned
            && self.db.borrow().replacements.is_empty();
        if reuse && let Some((_, object)) = self.recent_commits.iter().find(|(id, _)| *id == oid) {
            return Ok((oid, object.clone()));
        }
        let mut declared = None;
        let mut visited = BTreeSet::new();
        for depth in 0..=PEEL_LIMIT {
            if !visited.insert(oid) {
                return Err(Error::Malformed("tag or commit peeling cycle"));
            }
            let object = self.read(oid)?;
            if declared.is_some_and(|kind| object.kind != kind) {
                return Err(Error::Malformed("peeled object kind"));
            }
            if expected == Some(object.kind)
                || (expected.is_none() && object.kind != ObjectKind::Tag)
            {
                if reuse
                    && depth == 0
                    && object.kind == ObjectKind::Commit
                    && object.data.len() <= 4096
                {
                    if self.recent_commits.len() == 4 {
                        self.recent_commits.pop();
                    }
                    self.recent_commits.insert(0, (oid, object.clone()));
                }
                return Ok((oid, object));
            }
            if depth == PEEL_LIMIT {
                return Err(Error::Limit("object peeling depth"));
            }
            let mut lines = object.data.split(|&b| b == b'\n');
            let first = lines.next().ok_or(Error::Malformed("peeling header"))?;
            match (object.kind, expected) {
                (ObjectKind::Commit, Some(ObjectKind::Tree)) => {
                    let id = first
                        .strip_prefix(b"tree ")
                        .ok_or(Error::Malformed("commit tree header"))?;
                    oid = oid_from_hex(self.db.borrow().kind, id)?;
                    declared = Some(ObjectKind::Tree);
                }
                (ObjectKind::Tag, _) => {
                    let id = first
                        .strip_prefix(b"object ")
                        .ok_or(Error::Malformed("tag target header"))?;
                    oid = oid_from_hex(self.db.borrow().kind, id)?;
                    let kind = match lines.next() {
                        Some(b"type commit") => ObjectKind::Commit,
                        Some(b"type tree") => ObjectKind::Tree,
                        Some(b"type blob") => ObjectKind::Blob,
                        Some(b"type tag") => ObjectKind::Tag,
                        _ => return Err(Error::Malformed("tag type header")),
                    };
                    if lines
                        .next()
                        .and_then(|line| line.strip_prefix(b"tag "))
                        .is_none_or(<[u8]>::is_empty)
                    {
                        return Err(Error::Malformed("tag name header"));
                    }
                    declared = Some(kind);
                }
                (actual, Some(expected)) => return Err(Error::UnexpectedKind { expected, actual }),
                _ => return Err(Error::Malformed("peeling kind")),
            }
        }
        Err(Error::Limit("object peeling depth"))
    }
}

/// Share the verified index bytes instead of copying every ID and offset
/// into a second inventory while the fsck registry is resident.
#[derive(Clone)]
pub(crate) struct FsckIndex(Arc<Index>);

/// Validated indexes by file name.
pub(crate) type FsckIndexes = BTreeMap<Vec<u8>, FsckIndex>;

impl FsckIndex {
    /// The sorted object names, back to back.
    pub(crate) fn names(&self) -> &[u8] {
        self.0.raw_oids()
    }

    pub(crate) fn rows(&self) -> impl Iterator<Item = Result<(Oid, u64), Error>> + '_ {
        self.0.rows()
    }

    pub(crate) fn offset(&self, id: Oid) -> Result<Option<u64>, Error> {
        Ok(self.0.find(id)?.map(|entry| entry.offset))
    }
}

/// Retain the exact private catalog for bounded replay before publication.
pub(crate) struct VerifiedPack {
    catalog: Catalog,
    index: Arc<Index>,
    pack_hash: Oid,
}

impl VerifiedPack {
    pub(crate) fn read(&mut self, id: Oid) -> Result<Object, Error> {
        let entry = self.index.find(id)?.ok_or(Error::MissingObject(id))?;
        let resolved = ReadSession::<&ObjectDatabase>::resolve_entry(
            None,
            &mut self.catalog,
            0,
            entry,
            BaseCache::Session,
            None,
            None,
        )
        .map_err(Error::from)?;
        Ok(Arc::unwrap_or_clone(resolved.object))
    }

    pub(crate) fn into_index(self) -> Result<(Oid, Vec<u8>), Error> {
        drop(self.catalog);
        let index =
            Arc::try_unwrap(self.index).map_err(|_| Error::Malformed("shared transfer index"))?;
        Ok((self.pack_hash, index.into_bytes()))
    }
}

pub(crate) type PackInventory = BTreeMap<Vec<u8>, BTreeMap<Oid, u64>>;

enum CatalogError {
    Unavailable(&'static str),
    Store(Error),
}

impl From<Error> for CatalogError {
    fn from(error: Error) -> Self {
        Self::Store(error)
    }
}

impl From<CatalogError> for Error {
    fn from(error: CatalogError) -> Self {
        match error {
            CatalogError::Unavailable(context) => Self::Malformed(context),
            CatalogError::Store(error) => error,
        }
    }
}

enum PackBloom {
    Unbuilt,
    Filter(OidBloom),
    Bypass,
}

enum MidxLayer {
    Full(Arc<Midx>),
    Point(Box<PointMidx>),
}

impl MidxLayer {
    fn pack_names(&self) -> &[Vec<u8>] {
        match self {
            Self::Full(midx) => midx.pack_names(),
            Self::Point(midx) => midx.pack_names(),
        }
    }

    fn object_count(&self) -> usize {
        match self {
            Self::Full(midx) => midx.object_count(),
            Self::Point(midx) => midx.count(),
        }
    }

    fn is_point(&self) -> bool {
        matches!(self, Self::Point(_))
    }

    fn close_handle(&mut self) {
        if let Self::Point(midx) = self {
            midx.close_handle();
        }
    }

    fn is_handle_open(&self) -> bool {
        match self {
            Self::Full(_) => false,
            Self::Point(midx) => midx.is_handle_open(),
        }
    }

    fn ensure_open(&mut self) -> Result<(), Error> {
        match self {
            Self::Full(_) => Ok(()),
            Self::Point(midx) => midx.ensure_open(),
        }
    }

    fn as_full(&self) -> Option<&Midx> {
        match self {
            Self::Full(midx) => Some(midx),
            Self::Point(_) => None,
        }
    }

    fn find(&mut self, oid: Oid) -> Result<Option<(usize, u64)>, Error> {
        match self {
            Self::Full(midx) => midx.find(oid),
            Self::Point(midx) => midx.find(oid),
        }
    }

    fn contains(&mut self, oid: Oid) -> Result<bool, Error> {
        match self {
            Self::Full(midx) => Ok(midx.find(oid)?.is_some()),
            Self::Point(midx) => midx.contains(oid),
        }
    }

    fn find_sorted(&mut self, sorted_ids: &[Oid]) -> Result<Vec<Option<(usize, u64)>>, Error> {
        match self {
            Self::Full(midx) => sorted_ids.iter().map(|&id| midx.find(id)).collect(),
            Self::Point(midx) => midx.find_sorted(sorted_ids),
        }
    }

    fn prefix(
        &mut self,
        hash: HashKind,
        lower: Oid,
        prefix: &[u8],
        digits: usize,
        visit: &mut dyn FnMut(Oid) -> Result<(), Error>,
    ) -> Result<(), Error> {
        match self {
            Self::Full(midx) => {
                for oid in midx.with_prefix(hash, prefix, digits) {
                    visit(oid?)?;
                }
                Ok(())
            }
            Self::Point(midx) => midx.prefix(lower, digits, visit),
        }
    }

    fn mark_present(
        &mut self,
        pending: &mut [u32],
        id_at: impl Fn(u32) -> Oid + Sync,
    ) -> Result<Option<BTreeSet<usize>>, Error> {
        match self {
            Self::Full(midx) => {
                let mut touched = BTreeSet::new();
                for pos in pending {
                    if let Some((slot, _)) = midx.find(id_at(*pos))? {
                        touched.insert(slot);
                        *pos = u32::MAX;
                    }
                }
                Ok(Some(touched))
            }
            Self::Point(midx) => midx.mark_present(pending, id_at),
        }
    }

    fn allow_resident(&mut self, budget: &mut usize) {
        if let Self::Point(midx) = self {
            midx.allow_resident(budget);
        }
    }

    fn promote_if_beneficial(&mut self, lookups: usize) -> Result<(), Error> {
        match self {
            Self::Full(_) => Ok(()),
            Self::Point(midx) => midx.promote_if_beneficial(lookups),
        }
    }

    #[cfg(unix)]
    fn history_reader(&self) -> Option<Self> {
        match self {
            Self::Full(midx) => Some(Self::Full(Arc::clone(midx))),
            Self::Point(midx) => Some(Self::Point(Box::new(midx.history_reader().ok()?))),
        }
    }
}

struct Slot {
    idx_name: Vec<u8>,
    has_index: bool,
    index: Option<Arc<Index>>,
    point: Option<Box<pack::point::PointIndex>>,
    point_charged: bool,
    bloom: PackBloom,
    // A batch can still owe a checksum after its handle leaves the LRU.
    evicted: bool,
    pack: Option<Pack>,
}

#[derive(Clone, Copy)]
struct ResolvedHeader {
    kind: ObjectKind,
    size: u64,
    depth: usize,
    instructions: usize,
}

type HeaderChainLink = ((usize, u64), usize, (u64, u64));

#[cfg(unix)]
type HeaderWorkerBatch = (
    Vec<(usize, Option<(ObjectKind, u64)>)>,
    Vec<(Entry, usize)>,
    super::HotpathCounters,
    OdbPerfCounters,
);

#[derive(Clone, Copy, Eq, PartialEq)]
enum ScanMode {
    Full,
    VerifyOnly,
    Fsck,
    Transfer,
}

// Allow for one positional index and pack per slot, plus the pack
// directory and transient opens. Reserve a serial graph reader in
// addition to repository handles, locks and the transport itself.
fn reader_budget(limit: usize, slots: usize) -> usize {
    (limit.saturating_sub(64) / (2 * slots + 4))
        .saturating_sub(1)
        .max(1)
}

// Allow multiple simultaneous catalogs, positional indexes, workers and
// transient file/ref locks even at a low RLIMIT_NOFILE.
fn open_pack_budget() -> usize {
    (crate::fsx::descriptor_limit() / 8).clamp(1, OPEN_PACK_LIMIT)
}

/// Every MIDX name and offset matches these physical indexes exactly once.
pub(super) struct DisjointPacks(Catalog);

impl DisjointPacks {
    pub(super) fn complete_chunks(
        mut self,
        db: &ObjectDatabase,
        offsets: bool,
    ) -> Result<Option<Vec<Vec<u8>>>, Error> {
        if !db.replacements.is_empty()
            || !db.alternates.is_empty()
            || ReadSession::new(db).shards().0 != [0; 4]
        {
            return Ok(None);
        }
        ReadSession::<&ObjectDatabase>::pack_batches(
            &mut self.0,
            pack_batches::Batch::Disjoint { offsets },
        )
        .map_err(Error::from)
    }
}

struct Catalog {
    open_limit: usize,
    recent: std::collections::VecDeque<usize>,
    recent_points: std::collections::VecDeque<usize>,
    recent_midx: std::collections::VecDeque<usize>,
    // Physical offsets are valid only for this catalog generation.
    headers: HashMap<(usize, u64), ResolvedHeader, OdbKeyBuildHasher>,
    header_chain: Vec<HeaderChainLink>,
    header_stream: Option<zlib_rs::Inflate>,
    pack_dir: Anchor,
    hash: HashKind,
    midx: Vec<MidxLayer>,
    midx_covered_slots: usize,
    slots: Vec<Slot>,
    // Keep physical slot numbers stable for MIDX, delta keys and inventory.
    // When `midx` is non-empty, `probe_order` contains only uncovered slots.
    probe_order: Vec<usize>,
    #[cfg(test)]
    probes: usize,
    index_budget: usize,
    point_budget: u64,
    promote_budget: usize,
    positional: bool,
    verified: bool,
    decode: Option<pack::DecodeBuffers>,
    delta_cache: DeltaBaseCache,
    long_walk: bool,
    inspection: bool,
    connectivity: bool,
    bulk_transfer: bool,
    shared_bases: Option<Arc<SharedBases>>,
    reuse_positions: Option<(usize, pack::PackPositions)>,
}

type PackDirListing = (Anchor, Vec<(Vec<u8>, Kind)>);

impl Catalog {
    fn stream_large_blob(
        &mut self,
        slot: usize,
        entry: Entry,
        id: Oid,
    ) -> Result<Option<usize>, CatalogError> {
        let (kind, size) = self.open_pack(slot)?.record_header(entry)?;
        if size < 1024 * 1024 || !matches!(kind, pack::Kind::Object(ObjectKind::Blob)) {
            return Ok(None);
        }
        let mut decode = self.decode.take().unwrap_or_default();
        let streamed = self.open_pack(slot)?.stream_direct_blob(
            entry,
            id,
            &mut decode,
            &mut std::io::sink(),
        )?;
        self.decode = Some(decode);
        Ok(streamed)
    }

    fn scan_index(&self, slot: usize) -> Result<Arc<Index>, Error> {
        self.slots[slot]
            .index
            .clone()
            .ok_or(Error::Malformed("missing scan index"))
    }

    fn indexed_transfer(
        anchor: &Anchor,
        name: &[u8],
        hash: HashKind,
        index: Arc<Index>,
    ) -> Result<Self, Error> {
        let pack = Pack::open_verified(anchor, name, hash, Some(&index))?;
        Ok(Self::single_pack(anchor, hash, index, pack))
    }

    fn single_pack(anchor: &Anchor, hash: HashKind, index: Arc<Index>, pack: Pack) -> Self {
        Self {
            open_limit: 1,
            recent: Default::default(),
            recent_points: Default::default(),
            recent_midx: Default::default(),
            pack_dir: anchor.clone(),
            hash,
            midx: Vec::new(),
            midx_covered_slots: 0,
            slots: vec![Slot {
                idx_name: Vec::new(),
                has_index: true,
                index: Some(index),
                point: None,
                point_charged: false,
                bloom: PackBloom::Unbuilt,
                evicted: false,
                pack: Some(pack),
            }],
            probe_order: vec![0],
            #[cfg(test)]
            probes: 0,
            index_budget: 0,
            point_budget: pack::MAX_POSITIONAL_INDEX_BYTES,
            promote_budget: 0,
            positional: false,
            verified: false,
            decode: None,
            headers: HashMap::with_hasher(OdbKeyBuildHasher),
            header_chain: Vec::new(),
            header_stream: None,
            delta_cache: DeltaBaseCache::default(),
            long_walk: false,
            inspection: false,
            connectivity: false,
            bulk_transfer: false,
            shared_bases: None,
            reuse_positions: None,
        }
    }

    fn open(objects: &Anchor, hash: HashKind) -> Result<Option<Self>, Error> {
        Self::open_with_midx(objects, hash, true, false)
    }

    fn open_pack_dir(objects: &Anchor) -> Result<Option<PackDirListing>, Error> {
        let pack_dir = match objects.sub(b"pack") {
            Ok(dir) => dir,
            Err(crate::Error::Io(err)) if err.kind() == std::io::ErrorKind::NotFound => {
                return Ok(None);
            }
            Err(err) => return Err(err.into()),
        };
        let entries = pack_dir.read_dir_types(b"")?;
        Ok(Some((pack_dir, entries)))
    }

    // For a large standalone MIDX covering <= 4 physical indexes, point queries
    // search the physical `PointIndex` files directly (preserving direct CRC32
    // and sparse reuse). For multi-pack repositories (> 4 packs) or MIDX chains
    // with large layers (>= 1 MiB), `PointMidx` serves O(log n) positional reads
    // in bounded memory without loading full MIDX or `.idx` tables into RAM.
    fn open_points(objects: &Anchor, hash: HashKind) -> Result<Option<Self>, Error> {
        let Some((pack_dir, entries)) = Self::open_pack_dir(objects)? else {
            return Ok(None);
        };
        let has_midx = entries.iter().any(|(name, _)| name == b"multi-pack-index");
        let has_midx_dir = entries
            .iter()
            .any(|(name, _)| name == b"multi-pack-index.d");
        let no_chain = !has_midx_dir
            || pack_dir
                .lstat(b"multi-pack-index.d/multi-pack-index-chain")?
                .is_none();
        let large_midx = has_midx
            && no_chain
            && pack_dir
                .lstat(b"multi-pack-index")?
                .is_some_and(|m| m.len >= MIDX_POINT_THRESHOLD);
        let mut priority_stems: BTreeSet<Vec<u8>> = BTreeSet::new();
        let mut promisor_stems: BTreeSet<Vec<u8>> = BTreeSet::new();
        if entries.len() > 16 {
            for (name, _) in &entries {
                if let Some(stem) = name
                    .strip_suffix(b".bitmap")
                    .or_else(|| name.strip_suffix(b".rev"))
                {
                    priority_stems.insert(stem.to_vec());
                } else if let Some(stem) = name.strip_suffix(b".promisor") {
                    promisor_stems.insert(stem.to_vec());
                }
            }
        }
        let mut catalog = if large_midx {
            let Some(c) =
                Self::open_with_midx_entries(pack_dir.clone(), entries.clone(), hash, false, true)?
            else {
                return Ok(None);
            };
            if c.slots.len() <= 4
                && Midx::covered_by_indexes(
                    &c.pack_dir,
                    hash,
                    &c.slots.iter().map(|s| s.idx_name.as_slice()).collect(),
                )?
            {
                c
            } else {
                let Some(c) = Self::open_with_midx_entries(pack_dir, entries, hash, true, true)?
                else {
                    return Ok(None);
                };
                c
            }
        } else {
            let Some(c) = Self::open_with_midx_entries(pack_dir, entries, hash, true, true)? else {
                return Ok(None);
            };
            c
        };
        if catalog.probe_order.is_empty() {
            return Ok(Some(catalog));
        }
        // Avoid O(P) cold `lstat` storms on repositories with hundreds or
        // thousands of uncovered promisor packs:
        // - For > 16 uncovered packs, prioritize using zero-syscall `readdir`
        //   sidecars (`.bitmap`/`.rev` first, then non-`.promisor` base packs,
        //   then `.promisor` packs) and cap eager `lstat`+open at 16 slots.
        // - For <= 16 uncovered packs, `lstat` all <= 16 and sort largest-first.
        const EAGER_STAT_CAP: usize = 16;
        if catalog.probe_order.len() > EAGER_STAT_CAP {
            let tier = |slot: usize| -> u8 {
                let stem = catalog.slots[slot]
                    .idx_name
                    .strip_suffix(b".idx")
                    .unwrap_or(&catalog.slots[slot].idx_name);
                if priority_stems.contains(stem) {
                    0
                } else if !promisor_stems.contains(stem) {
                    1
                } else {
                    2
                }
            };
            catalog
                .probe_order
                .sort_unstable_by(|&a, &b| tier(a).cmp(&tier(b)).then_with(|| a.cmp(&b)));
            for slot in catalog.probe_order.iter().copied().take(EAGER_STAT_CAP) {
                if catalog.recent_points.len() >= catalog.open_limit {
                    break;
                }
                if catalog
                    .pack_dir
                    .lstat(&catalog.slots[slot].idx_name)?
                    .is_some_and(|m| m.len >= INDEX_POINT_THRESHOLD)
                {
                    let point = pack::point::PointIndex::open(
                        &catalog.pack_dir,
                        &catalog.slots[slot].idx_name,
                        hash,
                        &mut catalog.point_budget,
                    )?;
                    catalog.slots[slot].point = Some(Box::new(point));
                    catalog.slots[slot].point_charged = true;
                    catalog.recent_points.push_back(slot);
                }
            }
            return Ok(Some(catalog));
        }
        let mut sizes: Vec<(usize, u64)> = Vec::with_capacity(catalog.probe_order.len());
        for &slot in &catalog.probe_order {
            let len = catalog
                .pack_dir
                .lstat(&catalog.slots[slot].idx_name)?
                .map_or(0, |m| m.len);
            sizes.push((slot, len));
        }
        if sizes.len() > 4 {
            sizes.sort_unstable_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
            catalog.probe_order = sizes.iter().map(|&(slot, _)| slot).collect();
        }
        for (slot, len) in sizes {
            if len >= INDEX_POINT_THRESHOLD && catalog.recent_points.len() < catalog.open_limit {
                let point = pack::point::PointIndex::open(
                    &catalog.pack_dir,
                    &catalog.slots[slot].idx_name,
                    hash,
                    &mut catalog.point_budget,
                )?;
                catalog.slots[slot].point = Some(Box::new(point));
                catalog.slots[slot].point_charged = true;
                catalog.recent_points.push_back(slot);
            }
        }
        Ok(Some(catalog))
    }

    fn open_with_midx(
        objects: &Anchor,
        hash: HashKind,
        use_midx: bool,
        positional: bool,
    ) -> Result<Option<Self>, Error> {
        let Some((pack_dir, entries)) = Self::open_pack_dir(objects)? else {
            return Ok(None);
        };
        Self::open_with_midx_entries(pack_dir, entries, hash, use_midx, positional)
    }

    fn open_with_midx_entries(
        pack_dir: Anchor,
        dir_entries: Vec<(Vec<u8>, Kind)>,
        hash: HashKind,
        use_midx: bool,
        positional: bool,
    ) -> Result<Option<Self>, Error> {
        super::bump_pack_catalog_opens();
        let has_midx = dir_entries
            .iter()
            .any(|(name, _)| name == b"multi-pack-index");
        let has_midx_dir = dir_entries
            .iter()
            .any(|(name, _)| name == b"multi-pack-index.d");
        let open_limit = open_pack_budget();
        let mut midx: Vec<MidxLayer> = Vec::new();
        let mut recent_midx: std::collections::VecDeque<usize> = Default::default();
        let mut point_budget = pack::MAX_POSITIONAL_INDEX_BYTES;
        if use_midx
            && has_midx_dir
            && let Some(chain) = read_optional(
                &pack_dir,
                b"multi-pack-index.d/multi-pack-index-chain",
                PACK_LIMIT * (hash.byte_len() * 2 + 1),
            )?
        {
            let mut remaining = PACK_INDEX_LIMIT;
            let mut packs = PACK_LIMIT;
            for hex in chain
                .strip_suffix(b"\n")
                .unwrap_or(&chain)
                .split(|&b| b == b'\n')
            {
                // Validate the exact digest spelling before constructing a path.
                let expected = oid_from_hex(hash, hex)?;
                let name = [
                    b"multi-pack-index.d/multi-pack-index-".as_slice(),
                    hex,
                    b".midx",
                ]
                .concat();
                if positional {
                    let Some(meta) = pack_dir.lstat(&name)? else {
                        return Err(Error::Malformed("missing multi-pack-index layer"));
                    };
                    if !matches!(meta.kind, Kind::File { .. }) {
                        return Err(Error::Malformed("non-regular multi-pack-index"));
                    }
                    if meta.len >= MIDX_POINT_THRESHOLD {
                        while recent_midx.len() >= open_limit {
                            if let Some(old) = recent_midx.pop_front() {
                                midx[old].close_handle();
                            }
                        }
                        let layer = PointMidx::open(
                            &pack_dir,
                            &name,
                            hash,
                            packs,
                            Some(expected),
                            &mut point_budget,
                        )?;
                        packs -= layer.pack_names().len();
                        let layer_idx = midx.len();
                        midx.push(MidxLayer::Point(Box::new(layer)));
                        recent_midx.push_back(layer_idx);
                        continue;
                    }
                }
                let data = super::midx::read(&pack_dir, &name, hash, remaining)?
                    .ok_or(Error::Malformed("missing multi-pack-index layer"))?;
                if !data.ends_with(expected.as_bytes()) {
                    return Err(Error::Checksum("multi-pack-index chain"));
                }
                remaining -= data.len();
                let layer = Midx::parse(hash, data, packs)?;
                packs -= layer.names.len();
                midx.push(MidxLayer::Full(Arc::new(layer)));
            }
        } else if use_midx && has_midx {
            let open_point = if positional {
                match pack_dir.lstat(b"multi-pack-index")? {
                    Some(meta) if !matches!(meta.kind, Kind::File { .. }) => {
                        return Err(Error::Malformed("non-regular multi-pack-index"));
                    }
                    Some(meta) if meta.len >= MIDX_POINT_THRESHOLD => true,
                    _ => false,
                }
            } else {
                false
            };
            if open_point {
                let layer = PointMidx::open(
                    &pack_dir,
                    b"multi-pack-index",
                    hash,
                    PACK_LIMIT,
                    None,
                    &mut point_budget,
                )?;
                let layer_idx = midx.len();
                midx.push(MidxLayer::Point(Box::new(layer)));
                recent_midx.push_back(layer_idx);
            } else if let Some(bytes) =
                super::midx::read(&pack_dir, b"multi-pack-index", hash, PACK_INDEX_LIMIT)?
            {
                midx.push(MidxLayer::Full(Arc::new(Midx::parse(
                    hash, bytes, PACK_LIMIT,
                )?)));
            }
        }
        let mut names = midx
            .iter()
            .flat_map(MidxLayer::pack_names)
            .cloned()
            .collect::<Vec<_>>();
        let midx_covered_slots = names.len();
        let referenced = names.iter().cloned().collect::<BTreeSet<_>>();
        if referenced.len() != names.len() {
            return Err(Error::Malformed("duplicate multi-pack-index pack"));
        }
        let mut on_disk = BTreeMap::new();
        for (name, kind) in dir_entries {
            // A temporary index is a physical index only when MIDX publishes
            // its exact name. Ignore unrelated orphan repack temporary files.
            if valid_idx(&name, hash) || referenced.contains(&name) {
                if !matches!(kind, Kind::File { .. }) {
                    return Err(Error::Malformed("non-regular pack index"));
                }
                on_disk.insert(name, ());
                if on_disk.len() > PACK_LIMIT {
                    return Err(Error::Limit("pack count"));
                }
            }
        }
        let mut slots = Vec::new();
        for name in names.drain(..) {
            if !valid_midx_idx(&name, hash) {
                return Err(Error::Malformed("multi-pack-index pack name"));
            }
            let has_index = on_disk.remove(&name).is_some();
            slots.push(Slot {
                idx_name: name,
                has_index,
                index: None,
                point: None,
                point_charged: false,
                bloom: PackBloom::Unbuilt,
                evicted: false,
                pack: None,
            });
        }
        slots.extend(on_disk.into_keys().map(|idx_name| Slot {
            idx_name,
            has_index: true,
            index: None,
            point: None,
            point_charged: false,
            bloom: PackBloom::Unbuilt,
            evicted: false,
            pack: None,
        }));
        if slots.len() > PACK_LIMIT {
            return Err(Error::Limit("pack count"));
        }
        let probe_order = if midx.is_empty() {
            (0..slots.len()).collect()
        } else {
            (midx_covered_slots..slots.len()).collect()
        };
        Ok(Some(Self {
            open_limit,
            recent: Default::default(),
            recent_points: Default::default(),
            recent_midx,
            pack_dir,
            hash,
            midx,
            midx_covered_slots,
            probe_order,
            #[cfg(test)]
            probes: 0,
            slots,
            index_budget: INDEX_BUDGET,
            point_budget,
            promote_budget: 0,
            positional,
            verified: false,
            decode: None,
            headers: HashMap::with_hasher(OdbKeyBuildHasher),
            header_chain: Vec::new(),
            header_stream: None,
            delta_cache: DeltaBaseCache::default(),
            long_walk: false,
            inspection: false,
            connectivity: false,
            bulk_transfer: false,
            shared_bases: None,
            reuse_positions: None,
        }))
    }

    fn touch_point(&mut self, slot: usize) {
        if self.recent_points.back() == Some(&slot) {
            return;
        }
        if let Some(pos) = self.recent_points.iter().position(|&i| i == slot) {
            self.recent_points.remove(pos);
        }
        self.recent_points.push_back(slot);
    }

    fn ensure_midx_open(&mut self, layer_idx: usize) -> Result<(), CatalogError> {
        let Some(layer) = self.midx.get(layer_idx) else {
            return Err(Error::Malformed("multi-pack-index layer").into());
        };
        if !layer.is_point() {
            return Ok(());
        }
        if layer.is_handle_open() {
            if self.recent_midx.back() != Some(&layer_idx) {
                if let Some(pos) = self.recent_midx.iter().position(|&i| i == layer_idx) {
                    self.recent_midx.remove(pos);
                }
                self.recent_midx.push_back(layer_idx);
            }
            return Ok(());
        }
        while self.recent_midx.len() >= self.open_limit {
            if let Some(old) = self.recent_midx.pop_front() {
                self.midx[old].close_handle();
            }
        }
        match self.midx[layer_idx].ensure_open() {
            Ok(()) => {
                self.recent_midx.push_back(layer_idx);
                Ok(())
            }
            Err(Error::Filesystem(crate::Error::Io(err)))
                if err.kind() == std::io::ErrorKind::NotFound =>
            {
                Err(CatalogError::Unavailable("disappearing multi-pack-index"))
            }
            Err(err) => Err(err.into()),
        }
    }

    /// Lazily open a bounded `PointIndex` for a large `.idx` (`>= 64 KiB`)
    /// under `recent_points` FD LRU control. Small `.idx` files (`< 64 KiB`)
    /// stay `point: None` so `self.index(slot)` caches them in RAM with zero
    /// persistent file descriptors.
    fn open_slot_index_positional(&mut self, slot: usize) -> Result<(), CatalogError> {
        let Some(entry) = self.slots.get(slot) else {
            return Err(Error::Malformed("pack index slot").into());
        };
        if entry.point.is_some() {
            self.touch_point(slot);
            return Ok(());
        }
        if entry.index.is_some() || !entry.has_index {
            return Ok(());
        }
        let Some(meta) = self.pack_dir.lstat(&entry.idx_name).map_err(Error::from)? else {
            return Err(CatalogError::Unavailable("disappearing pack index"));
        };
        if meta.len < INDEX_POINT_THRESHOLD {
            return Ok(());
        }
        while self.recent_points.len() >= self.open_limit {
            if let Some(old) = self.recent_points.pop_front() {
                self.slots[old].point = None;
            }
        }
        let already_charged = self.slots[slot].point_charged;
        let mut scratch_budget = pack::MAX_POSITIONAL_INDEX_BYTES;
        let budget = if already_charged {
            &mut scratch_budget
        } else {
            &mut self.point_budget
        };
        let mut point = match pack::point::PointIndex::open(
            &self.pack_dir,
            &self.slots[slot].idx_name,
            self.hash,
            budget,
        ) {
            Ok(point) => point,
            Err(Error::Filesystem(crate::Error::Io(err)))
                if err.kind() == std::io::ErrorKind::NotFound =>
            {
                return Err(CatalogError::Unavailable("disappearing pack index"));
            }
            Err(err) => return Err(err.into()),
        };
        self.slots[slot].point_charged = true;
        if self.long_walk {
            point.allow_resident(&mut self.promote_budget);
        }
        self.slots[slot].point = Some(Box::new(point));
        self.recent_points.push_back(slot);
        Ok(())
    }

    fn enable_long_walk(&mut self) {
        self.long_walk = true;
        self.delta_cache.max_bytes = LONG_WALK_DELTA_CACHE_MAX_BYTES;
        self.delta_cache.max_entries = LONG_WALK_DELTA_CACHE_MAX_ENTRIES;
        let mut budget = LONG_WALK_INDEX_PROMOTE_BUDGET;
        for layer in &mut self.midx {
            layer.allow_resident(&mut budget);
        }
        for slot in &mut self.slots {
            if let Some(point) = slot.point.as_mut() {
                point.allow_resident(&mut budget);
            }
            if let Some(pack) = slot.pack.as_mut() {
                pack.history_reads();
            }
        }
        self.promote_budget = budget;
    }

    fn index(&mut self, slot: usize) -> Result<Option<&Index>, CatalogError> {
        self.index_ordered(slot, None)
    }

    fn index_ordered(
        &mut self,
        slot: usize,
        order: Option<&[usize]>,
    ) -> Result<Option<&Index>, CatalogError> {
        let slot = self
            .slots
            .get_mut(slot)
            .ok_or(Error::Malformed("pack index slot"))?;
        if slot.has_index && slot.index.is_none() {
            let raw = pack::read_index(
                &self.pack_dir,
                &slot.idx_name,
                self.hash,
                PACK_INDEX_LIMIT.min(self.index_budget),
            )?
            .ok_or(CatalogError::Unavailable("disappearing pack index"))?;
            self.index_budget -= raw.len();
            slot.index = Some(Arc::new(Index::parse_ordered(self.hash, raw, order)?));
        }
        Ok(slot.index.as_deref())
    }

    fn at(&mut self, slot: usize, offset: u64, oid: Option<Oid>) -> Result<Entry, CatalogError> {
        if self.slots[slot].index.is_none() {
            if let Some(id) = oid {
                if !self.slots[slot].has_index {
                    return Ok(Entry::from_offset(offset, Some(id)));
                }
                if self.positional {
                    self.open_slot_index_positional(slot)?;
                }
                if let Some(point) = &mut self.slots[slot].point {
                    let Some(entry) = point.find(id)? else {
                        return Err(
                            Error::Malformed("multi-pack-index does not match pack index").into(),
                        );
                    };
                    if entry.offset != offset {
                        return Err(
                            Error::Malformed("multi-pack-index does not match pack index").into(),
                        );
                    }
                    return Ok(entry);
                }
            } else {
                if self.slots[slot].point.is_some() || self.slots[slot].point_charged {
                    return Ok(Entry::from_offset(offset, None));
                }
                if self.positional && self.slots[slot].has_index {
                    self.open_slot_index_positional(slot)?;
                    if self.slots[slot].point.is_some() {
                        return Ok(Entry::from_offset(offset, None));
                    }
                }
            }
        }
        let entry = if let Some((active, positions)) = &self.reuse_positions
            && *active == slot
            && let Some(index) = &self.slots[slot].index
        {
            positions.at(index, offset)?
        } else if let Some(index) = self.index(slot)? {
            index.at(offset)?
        } else {
            return Ok(Entry::from_offset(offset, oid));
        };
        if oid.is_some() && entry.oid != oid {
            return Err(Error::Malformed("multi-pack-index does not match pack index").into());
        }
        Ok(entry)
    }

    fn pack_order(&mut self, slot: usize) -> Result<Vec<Entry>, CatalogError> {
        self.index(slot)?
            .ok_or(Error::Malformed("MIDX pack has no index"))?
            .entries_in_pack_order()
            .collect::<Result<_, _>>()
            .map_err(CatalogError::from)
    }

    fn delta_cache(
        &mut self,
        slot: usize,
        entries: &[Entry],
    ) -> Result<ResolvedBases, CatalogError> {
        self.open_pack(slot)?.verify()?;
        let mut remaining: HashMap<(usize, u64), u32> = HashMap::new();
        let mut external = false;
        for &entry in entries {
            let base = match self.open_pack(slot)?.record_kind(entry)? {
                pack::Kind::Object(_) => None,
                pack::Kind::Offset(offset) => Some(offset),
                pack::Kind::Reference(id) => {
                    let base = self
                        .index(slot)?
                        .map(|index| index.find(id))
                        .transpose()?
                        .flatten();
                    external |= base.is_none();
                    base.map(|base| base.offset)
                }
            };
            if let Some(offset) = base {
                let count = remaining.entry((slot, offset)).or_default();
                *count = count.saturating_add(1);
            }
        }
        Ok(ResolvedBases {
            remaining: Some(remaining),
            external,
            ..ResolvedBases::default()
        })
    }

    /// Deterministic slot-ordered pack lookup (`0..slots.len()`) without MIDX
    /// shortcuts or adaptive `probe_order` rotation.
    fn lookup_canonical(&mut self, oid: Oid) -> Result<Option<(usize, Entry)>, CatalogError> {
        let use_bloom = self.slots.len() >= 2;
        for slot in 0..self.slots.len() {
            #[cfg(test)]
            {
                self.probes += 1;
            }
            if use_bloom
                && let PackBloom::Filter(bloom) = &self.slots[slot].bloom
                && !bloom.may_contain(oid)
            {
                bump_pack_bloom_skip();
                continue;
            }
            let found = if let Some(point) = &mut self.slots[slot].point {
                bump_pack_idx_search();
                point.find(oid)?
            } else if let Some(index) = self.index(slot)? {
                bump_pack_idx_search();
                index.find(oid)?
            } else {
                None
            };
            if let Some(entry) = found {
                return Ok(Some((slot, entry)));
            }
        }
        Ok(None)
    }

    fn lookup(&mut self, oid: Oid) -> Result<Option<(usize, Entry)>, CatalogError> {
        self.lookup_entry(oid, true)
    }

    fn lookup_entry(
        &mut self,
        oid: Oid,
        with_crc: bool,
    ) -> Result<Option<(usize, Entry)>, CatalogError> {
        let mut base = 0;
        for layer_idx in 0..self.midx.len() {
            self.ensure_midx_open(layer_idx)?;
            let layer_packs = self.midx[layer_idx].pack_names().len();
            if let Some((slot, offset)) = self.midx[layer_idx].find(oid)? {
                let slot = base + slot;
                let entry = if !with_crc && !self.verified && self.slots[slot].index.is_none() {
                    Entry::from_offset(offset, Some(oid))
                } else {
                    self.at(slot, offset, Some(oid))?
                };
                return Ok(Some((slot, entry)));
            }
            base += layer_packs;
        }
        let use_bloom = self.probe_order.len() >= 2;
        for i in 0..self.probe_order.len() {
            let slot = self.probe_order[i];
            #[cfg(test)]
            {
                self.probes += 1;
            }
            if use_bloom
                && let PackBloom::Filter(bloom) = &self.slots[slot].bloom
                && !bloom.may_contain(oid)
            {
                bump_pack_bloom_skip();
                continue;
            }
            if self.positional {
                self.open_slot_index_positional(slot)?;
            }
            let found = if let Some(point) = &mut self.slots[slot].point {
                bump_pack_idx_search();
                point.find_entry(oid, with_crc)?
            } else if let Some(index) = self.index(slot)? {
                bump_pack_idx_search();
                index.find(oid)?
            } else {
                None
            };
            if let Some(entry) = found {
                if i != 0 {
                    self.probe_order[..=i].rotate_right(1);
                }
                return Ok(Some((slot, entry)));
            }
            if use_bloom
                && matches!(self.slots[slot].bloom, PackBloom::Unbuilt)
                && let Some(index) = self.slots[slot].index.as_deref()
            {
                self.slots[slot].bloom = match OidBloom::from_pack_index(index, self.hash) {
                    Some(bloom) => PackBloom::Filter(bloom),
                    None => PackBloom::Bypass,
                };
            }
        }
        Ok(None)
    }

    /// [`Self::lookup`] for membership only. A single positional index or
    /// complete MIDX answers from its OID table without touching offset tables.
    fn contains(&mut self, oid: Oid) -> Result<bool, CatalogError> {
        if self.probe_order.is_empty() && self.midx.len() == 1 {
            self.ensure_midx_open(0)?;
            bump_pack_idx_search();
            return Ok(self.midx[0].contains(oid)?);
        }
        if self.midx.is_empty()
            && let [slot] = self.slots.as_mut_slice()
            && let Some(point) = &mut slot.point
        {
            bump_pack_idx_search();
            return Ok(point.contains(oid)?);
        }
        Ok(self.lookup(oid)?.is_some())
    }

    fn local_base(&mut self, slot: usize, base: Oid) -> Result<Option<Entry>, CatalogError> {
        if self.positional {
            self.open_slot_index_positional(slot)?;
        }
        if let Some(point) = &mut self.slots[slot].point {
            Ok(point.find(base)?)
        } else {
            Ok(self
                .index(slot)?
                .map(|index| index.find(base))
                .transpose()?
                .flatten())
        }
    }

    fn resolve_header(
        &mut self,
        db: &ObjectDatabase,
        mut slot: usize,
        mut entry: Entry,
    ) -> Result<(ObjectKind, u64), CatalogError> {
        let mut visited: Option<BTreeSet<(usize, u64)>> = None;
        let mut chain = std::mem::take(&mut self.header_chain);
        chain.clear();
        let mut bytes = 0;
        let base_res: Result<ResolvedHeader, CatalogError> = loop {
            let key = (slot, entry.offset);
            if let Some(&cached) = self.headers.get(&key) {
                break Ok(cached);
            }
            let mut stream = self.header_stream.take();
            let record = match self.open_pack(slot)?.header(entry, &mut stream) {
                Ok(record) => record,
                Err(err) => {
                    self.header_stream = stream;
                    break Err(err.into());
                }
            };
            self.header_stream = stream;
            if let pack::Kind::Object(kind) = record.kind {
                let hdr = ResolvedHeader {
                    kind,
                    size: record.size as u64,
                    depth: 0,
                    instructions: 0,
                };
                if !chain.is_empty() {
                    if self.headers.len() >= HEADER_CACHE_MAX_ENTRIES {
                        self.headers.clear();
                    }
                    self.headers.insert(key, hdr);
                }
                break Ok(hdr);
            }
            let is_cycle = if let Some(set) = visited.as_mut() {
                !set.insert(key)
            } else if chain.iter().any(|&(k, _, _)| k == key) {
                true
            } else {
                if chain.len() == 16 {
                    let mut set: BTreeSet<(usize, u64)> =
                        chain.iter().map(|&(k, _, _)| k).collect();
                    set.insert(key);
                    visited = Some(set);
                }
                false
            };
            if is_cycle {
                break Err(Error::DeltaCycle.into());
            }
            if chain.len() == DELTA_LIMIT {
                break Err(Error::Limit("delta depth").into());
            }
            bytes += record.size;
            if bytes > DELTA_BUDGET {
                break Err(Error::Limit("delta chain instructions").into());
            }
            let Some(sizes) = record.delta else {
                break Err(Error::Malformed("delta header").into());
            };
            chain.push((key, record.size, sizes));
            match record.kind {
                pack::Kind::Object(_) => break Err(Error::Malformed("delta kind").into()),
                pack::Kind::Offset(offset) => match self.at(slot, offset, None) {
                    Ok(next) => entry = next,
                    Err(err) => break Err(err),
                },
                pack::Kind::Reference(id) => match self.local_base(slot, id) {
                    Ok(Some(local)) => entry = local,
                    Ok(None) => match db.loose_header(id) {
                        Ok(Some((kind, size))) => {
                            break Ok(ResolvedHeader {
                                kind,
                                size,
                                depth: 0,
                                instructions: 0,
                            });
                        }
                        Ok(None) => match self.lookup(id) {
                            Ok(Some(found)) => (slot, entry) = found,
                            Ok(None) => break Err(Error::MissingObject(id).into()),
                            Err(err) => break Err(err),
                        },
                        Err(err) => break Err(err.into()),
                    },
                    Err(err) => break Err(err),
                },
            }
        };
        let mut base = match base_res {
            Ok(base) => base,
            Err(err) => {
                chain.clear();
                self.header_chain = chain;
                return Err(err);
            }
        };
        if base.depth + chain.len() > DELTA_LIMIT {
            chain.clear();
            self.header_chain = chain;
            return Err(Error::Limit("delta depth").into());
        }
        if base.instructions + bytes > DELTA_BUDGET {
            chain.clear();
            self.header_chain = chain;
            return Err(Error::Limit("delta chain instructions").into());
        }
        for &(key, instructions, (source, target)) in chain.iter().rev() {
            if source != base.size {
                chain.clear();
                self.header_chain = chain;
                return Err(Error::Malformed("delta base size").into());
            }
            if target > object_limit_for_kind(base.kind) as u64 {
                chain.clear();
                self.header_chain = chain;
                return Err(Error::Limit("delta result size").into());
            }
            base.size = target;
            base.depth += 1;
            base.instructions += instructions;
            if self.headers.len() >= HEADER_CACHE_MAX_ENTRIES {
                self.headers.clear();
            }
            self.headers.insert(key, base);
        }
        chain.clear();
        self.header_chain = chain;
        Ok((base.kind, base.size))
    }

    fn open_pack(&mut self, slot: usize) -> Result<&mut Pack, CatalogError> {
        if self.slots.len() > 1 && self.recent.back() != Some(&slot) {
            if let Some(pos) = self.recent.iter().position(|&i| i == slot) {
                self.recent.remove(pos);
            } else {
                while self.recent.len() >= self.open_limit {
                    if let Some(old) = self.recent.pop_front() {
                        self.slots[old].evicted = true;
                        self.slots[old].pack = None;
                    }
                }
            }
            self.recent.push_back(slot);
        }
        // A MIDX header-only lookup (`with_crc = false`) leaves `slot.index`
        // and `slot.point` unloaded until the first read. Open a bounded
        // `PointIndex` for large `.idx` files when positional, or load small
        // `.idx` files so `Pack::open_indexed` checks the `.idx` trailer
        // instead of scanning and hashing the entire packfile.
        if self.slots.get(slot).is_some_and(|s| {
            s.pack.is_none() && s.has_index && s.index.is_none() && s.point.is_none()
        }) {
            if self.positional {
                self.open_slot_index_positional(slot)?;
            }
            if self.slots[slot].point.is_none() {
                let _ = self.index(slot)?;
            }
        }
        let slot = self
            .slots
            .get_mut(slot)
            .ok_or(Error::Malformed("pack slot"))?;
        if slot.pack.is_none() {
            let name = pack_name(&slot.idx_name)?;
            let pack = Pack::open_indexed(
                &self.pack_dir,
                &name,
                self.hash,
                slot.index.as_deref(),
                slot.point.as_deref(),
                self.inspection,
                self.connectivity,
            );
            slot.pack = Some(match pack {
                Ok(mut pack) => {
                    // Catalog verification never vouches for a replacement handle.
                    if self.verified {
                        pack.verify()?;
                    }
                    if self.bulk_transfer {
                        pack.scattered_reads();
                    } else if self.long_walk {
                        pack.history_reads();
                    }
                    pack
                }
                Err(Error::Filesystem(crate::Error::Io(error)))
                    if error.kind() == std::io::ErrorKind::NotFound =>
                {
                    return Err(CatalogError::Unavailable("missing indexed pack"));
                }
                Err(error) => return Err(error.into()),
            });
        }
        slot.pack
            .as_mut()
            .ok_or_else(|| Error::Malformed("pack slot").into())
    }

    /// The commit stored at `entry.offset`, decoded into `scratch`, named by
    /// its full cryptographic object ID, and the offset of the next record.
    /// `None` for non-commit records, oversized commits, or damage.
    fn commit_at_into(
        &mut self,
        db: &ObjectDatabase,
        slot: usize,
        entry: Entry,
        scratch: &mut Vec<u8>,
    ) -> Result<Option<(Oid, u64)>, CatalogError> {
        /// Commits are small. Leave an unusual one to the ordinary reader.
        const LIMIT: usize = 1024 * 1024;
        let mut decode = self.decode.take().unwrap_or_default();
        let read =
            self.open_pack(slot)?
                .read_commit_stream_into(entry, &mut decode, LIMIT, scratch);
        self.decode = Some(decode);
        let Ok(Some((kind, end))) = read else {
            return Ok(None);
        };
        match kind {
            pack::Kind::Object(ObjectKind::Commit) => {}
            pack::Kind::Object(_) => return Ok(None),
            pack::Kind::Offset(_) | pack::Kind::Reference(_) => {
                let cache = BaseCache::Session;
                match ReadSession::<ObjectDatabase>::resolve_entry(
                    Some(db),
                    self,
                    slot,
                    entry,
                    cache,
                    None,
                    Some(LIMIT),
                ) {
                    Ok(resolved) if resolved.object.kind == ObjectKind::Commit => {
                        scratch.clear();
                        scratch.extend_from_slice(&resolved.object.data);
                    }
                    Err(error @ CatalogError::Unavailable(_)) => return Err(error),
                    _ => return Ok(None),
                }
            }
        }
        let id = loose::object_id(self.hash, ObjectKind::Commit, scratch)?;
        Ok(Some((id, end)))
    }

    fn read(
        &mut self,
        slot: usize,
        entry: Entry,
        limit: Option<usize>,
    ) -> Result<(pack::Kind, Vec<u8>), CatalogError> {
        let mut decode = self.decode.take().unwrap_or_default();
        let result = self.open_pack(slot)?.read(entry, &mut decode, limit);
        if result.is_ok() {
            self.decode = Some(decode);
        }
        result.map_err(CatalogError::from)
    }
}

/// Worker-local header resolution for `Kind::Object` and `Kind::Offset` delta
/// chains within a single pack. Returns `Ok(None)` if a `Kind::Reference` delta
/// is encountered so the main session resolves cross-pack/loose bases.
#[cfg(unix)]
fn resolve_header_local_pack(
    pack: &mut Pack,
    mut entry: Entry,
    stream: &mut Option<zlib_rs::Inflate>,
    cache: &mut HashMap<u64, ResolvedHeader, OdbKeyBuildHasher>,
    chain: &mut Vec<(u64, usize, (u64, u64))>,
) -> Result<Option<(ObjectKind, u64)>, Error> {
    let mut visited: Option<BTreeSet<u64>> = None;
    chain.clear();
    let mut bytes = 0usize;
    let mut base = loop {
        let off = entry.offset;
        if let Some(&cached) = cache.get(&off) {
            break cached;
        }
        let record = pack.header(entry, stream)?;
        if let pack::Kind::Object(kind) = record.kind {
            let hdr = ResolvedHeader {
                kind,
                size: record.size as u64,
                depth: 0,
                instructions: 0,
            };
            if !chain.is_empty() {
                if cache.len() >= HEADER_CACHE_MAX_ENTRIES {
                    cache.clear();
                }
                cache.insert(off, hdr);
            }
            break hdr;
        }
        let is_cycle = if let Some(set) = visited.as_mut() {
            !set.insert(off)
        } else if chain.iter().any(|&(k, _, _)| k == off) {
            true
        } else {
            if chain.len() == 16 {
                let mut set: BTreeSet<u64> = chain.iter().map(|&(k, _, _)| k).collect();
                set.insert(off);
                visited = Some(set);
            }
            false
        };
        if is_cycle {
            return Err(Error::DeltaCycle);
        }
        if chain.len() == DELTA_LIMIT {
            return Err(Error::Limit("delta depth"));
        }
        bytes += record.size;
        if bytes > DELTA_BUDGET {
            return Err(Error::Limit("delta chain instructions"));
        }
        let sizes = record.delta.ok_or(Error::Malformed("delta header"))?;
        chain.push((off, record.size, sizes));
        match record.kind {
            pack::Kind::Object(_) => return Err(Error::Malformed("delta kind")),
            pack::Kind::Offset(base_off) => entry = Entry::from_offset(base_off, None),
            pack::Kind::Reference(_) => return Ok(None),
        }
    };
    if base.depth + chain.len() > DELTA_LIMIT {
        return Err(Error::Limit("delta depth"));
    }
    if base.instructions + bytes > DELTA_BUDGET {
        return Err(Error::Limit("delta chain instructions"));
    }
    for &(off, instructions, (source, target)) in chain.iter().rev() {
        if source != base.size {
            return Err(Error::Malformed("delta base size"));
        }
        if target > object_limit_for_kind(base.kind) as u64 {
            return Err(Error::Limit("delta result size"));
        }
        base.size = target;
        base.depth += 1;
        base.instructions += instructions;
        if cache.len() >= HEADER_CACHE_MAX_ENTRIES {
            cache.clear();
        }
        cache.insert(off, base);
    }
    Ok(Some((base.kind, base.size)))
}

fn pack_name(index: &[u8]) -> Result<Vec<u8>, Error> {
    let base = index
        .strip_suffix(b".idx")
        .ok_or(Error::Malformed("pack index name"))?;
    Ok([base, b".pack"].concat())
}

/// Distribute `total_budget` across `pack_lens` so the sum across all packs
/// never exceeds `total_budget`, quantized to `SCATTERED_WINDOW_SIZE` windows.
fn allocate_shared_window_budgets(pack_lens: &[u64], total_budget: usize) -> Vec<usize> {
    let win = pack::SCATTERED_WINDOW_SIZE;
    let mut out = vec![0usize; pack_lens.len()];
    if total_budget < win || pack_lens.is_empty() {
        return out;
    }
    let caps: Vec<usize> = pack_lens
        .iter()
        .map(|&len| {
            if len == 0 {
                0
            } else {
                let raw = usize::try_from(len)
                    .unwrap_or(usize::MAX)
                    .saturating_add(win);
                (raw / win).saturating_mul(win).max(win)
            }
        })
        .collect();
    let non_empty = caps.iter().filter(|&&c| c > 0).count();
    if non_empty == 0 {
        return out;
    }

    // Step 1: bounded per-pack floor whose sum across all packs is <= total_budget.
    let floor = ((8 * 1024 * 1024).min(total_budget / non_empty) / win) * win;
    let mut used = 0usize;
    if floor > 0 {
        for (alloc, &cap) in out.iter_mut().zip(&caps) {
            if cap > 0 {
                let grant = cap.min(floor);
                *alloc = grant;
                used = used.saturating_add(grant);
            }
        }
    }

    // Step 2: distribute remaining budget proportionally to unsatisfied pack demand.
    let mut remaining_budget = total_budget.saturating_sub(used);
    let rem_demand: u128 = out
        .iter()
        .zip(&caps)
        .map(|(&alloc, &cap)| cap.saturating_sub(alloc) as u128)
        .sum();
    if remaining_budget >= win && rem_demand > 0 {
        let pool = remaining_budget;
        for (alloc, &cap) in out.iter_mut().zip(&caps) {
            let need = cap.saturating_sub(*alloc);
            if need == 0 || remaining_budget < win {
                continue;
            }
            let raw_share = ((need as u128 * pool as u128) / rem_demand) as usize;
            let share = (raw_share / win) * win;
            let extra = share.min(need).min((remaining_budget / win) * win);
            *alloc = alloc.saturating_add(extra);
            remaining_budget = remaining_budget.saturating_sub(extra);
        }
    }

    // Step 3: assign any remaining whole windows (e.g. when pack count exceeds total
    // windows under small memory limits) deterministically to the largest packs.
    if remaining_budget >= win {
        let mut order: Vec<usize> = (0..pack_lens.len()).filter(|&i| out[i] < caps[i]).collect();
        order.sort_unstable_by(|&a, &b| pack_lens[b].cmp(&pack_lens[a]).then_with(|| a.cmp(&b)));
        for i in order {
            if remaining_budget < win {
                break;
            }
            let need = caps[i].saturating_sub(out[i]);
            if need >= win {
                out[i] = out[i].saturating_add(win);
                remaining_budget = remaining_budget.saturating_sub(win);
            }
        }
    }

    out
}

struct BatchWorkerState {
    decode: pack::DecodeBuffers,
    delta_cache: DeltaBaseCache,
    compressor: Option<(u8, zlib_rs::Deflate)>,
    comp_scratch: Vec<u8>,
}

impl BatchWorkerState {
    fn new(cache_bytes: usize, cache_entries: usize) -> Self {
        Self {
            decode: pack::DecodeBuffers::default(),
            delta_cache: DeltaBaseCache {
                max_bytes: cache_bytes,
                max_entries: cache_entries,
                ..DeltaBaseCache::default()
            },
            compressor: None,
            comp_scratch: Vec::new(),
        }
    }

    fn compressor(&mut self, level: u8) -> (&mut zlib_rs::Deflate, &mut Vec<u8>) {
        if self.comp_scratch.is_empty() {
            self.comp_scratch.resize(64 * 1024, 0);
        }
        if self
            .compressor
            .as_ref()
            .is_some_and(|(lvl, _)| *lvl != level)
        {
            self.compressor = None;
        }
        let (_, comp) = self
            .compressor
            .get_or_insert_with(|| (level, zlib_rs::Deflate::new(i32::from(level), true, 15)));
        comp.reset();
        (comp, &mut self.comp_scratch)
    }
}

type PackedItem = (Oid, usize, pack::Entry);
type ResolveChunkOutput = (BatchResolveResult, Vec<PackedItem>);

#[cfg(unix)]
type ResolveJobReply = (
    Result<ResolveChunkOutput, Error>,
    super::HotpathCounters,
    OdbPerfCounters,
);

#[cfg(unix)]
enum BatchJob {
    Lookup {
        file: File,
        fanout: Box<[usize; 257]>,
        count: usize,
        width: usize,
        large_rows: usize,
        ids: Vec<Oid>,
        need_crc: bool,
        reply: std::sync::mpsc::Sender<Result<Vec<Option<pack::Entry>>, Error>>,
    },
    Resolve {
        pack: Option<Pack>,
        slot: usize,
        hash: HashKind,
        object_limit: Option<usize>,
        items: Vec<PackedItem>,
        want_trees: bool,
        collect_blobs: bool,
        capture: Option<CaptureConfig>,
        reply: std::sync::mpsc::Sender<ResolveJobReply>,
    },
}

#[cfg(unix)]
#[derive(Default)]
struct BatchPool {
    senders: Vec<std::sync::mpsc::Sender<BatchJob>>,
    worker_slots: Vec<Option<usize>>,
    handles: Vec<std::thread::JoinHandle<()>>,
}

#[cfg(unix)]
impl BatchPool {
    fn ensure_workers(&mut self, needed_bg: usize) {
        while self.senders.len() < needed_bg {
            let (tx, rx) = std::sync::mpsc::channel::<BatchJob>();
            let Ok(handle) = std::thread::Builder::new().spawn(move || {
                let mut state = BatchWorkerState::new(16 * 1024 * 1024, 4096);
                let mut cached_pack: Option<(usize, Pack)> = None;
                while let Ok(job) = rx.recv() {
                    match job {
                        BatchJob::Lookup {
                            mut file,
                            fanout,
                            count,
                            width,
                            large_rows,
                            ids,
                            need_crc,
                            reply,
                        } => {
                            let res = pack::point::PointIndex::find_sorted_slice(
                                &mut file, &fanout, count, width, large_rows, &ids, need_crc,
                            );
                            let _ = reply.send(res);
                        }
                        BatchJob::Resolve {
                            pack,
                            slot,
                            hash,
                            object_limit,
                            items,
                            want_trees,
                            collect_blobs,
                            capture,
                            reply,
                        } => {
                            super::reset_hotpath_counters();
                            reset_odb_perf_counters();
                            if let Some(new_pack) = pack {
                                cached_pack = Some((slot, new_pack));
                            }
                            let res = match cached_pack.as_mut() {
                                Some((cached_slot, worker_pack)) if *cached_slot == slot => {
                                    resolve_pack_chunk(
                                        worker_pack,
                                        slot,
                                        hash,
                                        object_limit,
                                        &items,
                                        want_trees,
                                        collect_blobs,
                                        capture.as_ref(),
                                        &mut state,
                                    )
                                }
                                _ => Err(Error::Malformed("missing worker pack reader")),
                            };
                            let _ =
                                reply.send((res, super::hotpath_counters(), odb_perf_counters()));
                        }
                    }
                }
            }) else {
                break;
            };
            self.senders.push(tx);
            self.worker_slots.push(None);
            self.handles.push(handle);
        }
    }
}

#[cfg(unix)]
impl Drop for BatchPool {
    fn drop(&mut self) {
        self.senders.clear();
        for handle in self.handles.drain(..) {
            let _ = handle.join();
        }
    }
}

pub(crate) struct BatchPackContext {
    loose: LooseShardBloomCache,
    slot_names: HashMap<usize, Vec<u8>>,
    main_state: BatchWorkerState,
    #[cfg(unix)]
    main_pack: Option<(usize, Pack)>,
    #[cfg(unix)]
    pool: BatchPool,
}

impl BatchPackContext {
    pub(crate) fn new() -> Self {
        Self {
            loose: LooseShardBloomCache::new(),
            slot_names: HashMap::new(),
            main_state: BatchWorkerState::new(32 * 1024 * 1024, 16_384),
            #[cfg(unix)]
            main_pack: None,
            #[cfg(unix)]
            pool: BatchPool::default(),
        }
    }

    fn reset_caches(&mut self) {
        self.slot_names.clear();
        self.main_state = BatchWorkerState::new(32 * 1024 * 1024, 16_384);
        #[cfg(unix)]
        {
            self.main_pack = None;
            self.pool = BatchPool::default();
        }
    }
}

pub(crate) struct CaptureConfig {
    pub(crate) compression: u8,
    pub(crate) reuse_deltas: bool,
    pub(crate) excluded_offsets: Arc<std::collections::HashSet<(usize, u64)>>,
    pub(crate) budget_bytes: Arc<std::sync::atomic::AtomicUsize>,
}

pub(crate) enum CapturedPayload {
    Raw {
        kind: pack::Kind,
        raw_size: usize,
        source_offset: u64,
        raw_bytes: Vec<u8>,
        data_offset: usize,
    },
    Precompressed {
        kind: ObjectKind,
        raw_size: usize,
        zlib_bytes: Vec<u8>,
    },
    Fallback,
}

pub(crate) struct CapturedPacked {
    pub(crate) oid: Oid,
    pub(crate) slot: usize,
    pub(crate) entry: pack::Entry,
    pub(crate) payload: CapturedPayload,
}

#[derive(Default)]
pub(crate) struct BatchResolveResult {
    pub(crate) child_trees: Vec<Oid>,
    pub(crate) child_blobs: Vec<Oid>,
    pub(crate) captured: Vec<CapturedPacked>,
}

fn extract_tree_children(
    data: &[u8],
    hash: HashKind,
    collect_blobs: bool,
    child_trees: &mut Vec<Oid>,
    child_blobs: &mut Vec<Oid>,
) -> Result<(), Error> {
    use rgit_kernel::tree::TreeMode;
    let entries = crate::inspection::decode_tree(data, hash).map_err(Error::Filesystem)?;
    for entry in entries {
        match entry.mode {
            TreeMode::Gitlink => {}
            TreeMode::Tree => child_trees.push(entry.oid),
            TreeMode::File | TreeMode::Executable | TreeMode::Symlink => {
                if collect_blobs {
                    child_blobs.push(entry.oid);
                }
            }
        }
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn resolve_local_offset_chain(
    pack: &mut Pack,
    slot: usize,
    base_offset: u64,
    leaf_offset: u64,
    leaf_delta: Vec<u8>,
    decode: &mut pack::DecodeBuffers,
    cache: &mut DeltaBaseCache,
    object_limit: Option<usize>,
) -> Result<Option<(Arc<Object>, usize, usize)>, Error> {
    let mut chain: Vec<(u64, Vec<u8>)> = vec![(leaf_offset, leaf_delta)];
    let mut visited = BTreeSet::new();
    visited.insert(leaf_offset);
    let mut delta_bytes = chain[0].1.len();
    let mut cur = base_offset;
    let (mut base, mut depth, mut base_delta_bytes) = loop {
        if let Some(hit) = cache.get((slot, cur)) {
            break (hit.object, hit.depth, hit.delta_bytes);
        }
        if !visited.insert(cur) {
            return Err(Error::DeltaCycle);
        }
        if chain.len() >= DELTA_LIMIT {
            return Err(Error::Limit("delta depth"));
        }
        let (kind, data) = pack.read(pack::Entry::from_offset(cur, None), decode, object_limit)?;
        match kind {
            pack::Kind::Object(obj_kind) => {
                let obj = Arc::new(Object {
                    kind: obj_kind,
                    data,
                });
                cache.insert(
                    (slot, cur),
                    &Resolved {
                        object: obj.clone(),
                        depth: 0,
                        delta_bytes: 0,
                        verified_oid: None,
                    },
                );
                break (obj, 0usize, 0usize);
            }
            pack::Kind::Offset(next) => {
                delta_bytes = delta_bytes.saturating_add(data.len());
                if delta_bytes > DELTA_BUDGET {
                    return Err(Error::Limit("delta chain instructions"));
                }
                chain.push((cur, data));
                cur = next;
            }
            pack::Kind::Reference(_) => return Ok(None),
        }
    };
    let limit = object_limit.unwrap_or_else(|| object_limit_for_kind(base.kind));
    for (at_offset, delta) in chain.into_iter().rev() {
        depth += 1;
        base_delta_bytes = base_delta_bytes.saturating_add(delta.len());
        if depth > DELTA_LIMIT {
            return Err(Error::Limit("delta depth"));
        }
        if base_delta_bytes > DELTA_BUDGET {
            return Err(Error::Limit("delta chain instructions"));
        }
        bump_delta_apply();
        let data = pack::apply_delta_bounded(&base.data, &delta, limit)?;
        base = Arc::new(Object {
            kind: base.kind,
            data,
        });
        if at_offset != leaf_offset {
            cache.insert(
                (slot, at_offset),
                &Resolved {
                    object: base.clone(),
                    depth,
                    delta_bytes: base_delta_bytes,
                    verified_oid: None,
                },
            );
        }
    }
    Ok(Some((base, depth, base_delta_bytes)))
}

#[allow(clippy::too_many_arguments)]
fn resolve_pack_chunk(
    pack: &mut Pack,
    slot: usize,
    hash: HashKind,
    object_limit: Option<usize>,
    items: &[PackedItem],
    want_trees: bool,
    collect_blobs: bool,
    capture: Option<&CaptureConfig>,
    state: &mut BatchWorkerState,
) -> Result<ResolveChunkOutput, Error> {
    let mut out = BatchResolveResult::default();
    let mut fallback = Vec::new();
    let mut raw_buf = Vec::new();

    for &(oid, _, entry) in items {
        let can_capture_raw = capture.is_some_and(|c| c.reuse_deltas) && entry.has_crc();
        let (kind, raw_size, data_offset, data) = if can_capture_raw {
            let (rec, decoded) =
                pack.read_located_with_data(entry, &mut state.decode, &mut raw_buf)?;
            (rec.kind, rec.size, rec.data_offset, decoded)
        } else {
            let (kind, decoded) = pack.read(entry, &mut state.decode, object_limit)?;
            (kind, decoded.len(), 0, decoded)
        };
        let (object, depth, delta_bytes) = match kind {
            pack::Kind::Object(obj_kind) => (
                Arc::new(Object {
                    kind: obj_kind,
                    data,
                }),
                0usize,
                0usize,
            ),
            pack::Kind::Offset(base_offset) => {
                let Some(resolved) = resolve_local_offset_chain(
                    pack,
                    slot,
                    base_offset,
                    entry.offset,
                    data,
                    &mut state.decode,
                    &mut state.delta_cache,
                    object_limit,
                )?
                else {
                    fallback.push((oid, slot, entry));
                    continue;
                };
                resolved
            }
            pack::Kind::Reference(_) => {
                fallback.push((oid, slot, entry));
                continue;
            }
        };
        loose::verify(oid, &object)?;
        super::bump_odb_object_read(object.kind);
        if want_trees {
            if object.kind != ObjectKind::Tree {
                return Err(Error::UnexpectedKind {
                    expected: ObjectKind::Tree,
                    actual: object.kind,
                });
            }
            extract_tree_children(
                &object.data,
                hash,
                collect_blobs,
                &mut out.child_trees,
                &mut out.child_blobs,
            )?;
        }
        state.delta_cache.insert(
            (slot, entry.offset),
            &Resolved {
                object: object.clone(),
                depth,
                delta_bytes,
                verified_oid: Some(oid),
            },
        );
        if let Some(cfg) = capture {
            let payload = if cfg.budget_bytes.load(std::sync::atomic::Ordering::Relaxed) == 0 {
                CapturedPayload::Fallback
            } else if !cfg.reuse_deltas {
                let (comp, comp_scratch) = state.compressor(cfg.compression);
                let mut zlib_bytes = Vec::with_capacity(object.data.len() / 2 + 16);
                crate::write::object::compress_with(
                    &mut zlib_bytes,
                    b"",
                    &object.data,
                    comp,
                    comp_scratch,
                )
                .map_err(Error::Filesystem)?;
                CapturedPayload::Precompressed {
                    kind: object.kind,
                    raw_size: object.data.len(),
                    zlib_bytes,
                }
            } else if !can_capture_raw {
                CapturedPayload::Fallback
            } else {
                match kind {
                    pack::Kind::Object(_) => CapturedPayload::Raw {
                        kind,
                        raw_size,
                        source_offset: entry.offset,
                        raw_bytes: raw_buf.clone(),
                        data_offset,
                    },
                    pack::Kind::Offset(base_off) => {
                        if cfg.excluded_offsets.contains(&(slot, base_off)) {
                            let (comp, comp_scratch) = state.compressor(cfg.compression);
                            let mut zlib_bytes = Vec::with_capacity(object.data.len() / 2 + 16);
                            crate::write::object::compress_with(
                                &mut zlib_bytes,
                                b"",
                                &object.data,
                                comp,
                                comp_scratch,
                            )
                            .map_err(Error::Filesystem)?;
                            CapturedPayload::Precompressed {
                                kind: object.kind,
                                raw_size: object.data.len(),
                                zlib_bytes,
                            }
                        } else {
                            CapturedPayload::Raw {
                                kind,
                                raw_size,
                                source_offset: entry.offset,
                                raw_bytes: raw_buf.clone(),
                                data_offset,
                            }
                        }
                    }
                    pack::Kind::Reference(_) => CapturedPayload::Fallback,
                }
            };
            // All workers, tree levels and cut-delta passes share this limit.
            // Count capacity rather than the compressed length.
            let bytes = match &payload {
                CapturedPayload::Raw { raw_bytes, .. } => raw_bytes.capacity(),
                CapturedPayload::Precompressed { zlib_bytes, .. } => zlib_bytes.capacity(),
                CapturedPayload::Fallback => 0,
            };
            use std::sync::atomic::Ordering::Relaxed;
            let payload = if cfg
                .budget_bytes
                .try_update(Relaxed, Relaxed, |left| left.checked_sub(bytes))
                .is_ok()
            {
                payload
            } else {
                CapturedPayload::Fallback
            };
            out.captured.push(CapturedPacked {
                oid,
                slot,
                entry,
                payload,
            });
            if raw_buf.capacity() > 1024 * 1024 {
                raw_buf = Vec::new();
            }
        }
    }
    Ok((out, fallback))
}

#[cfg(test)]
mod tests {
    use std::{path::Path, process::Command};

    use super::*;

    #[test]
    fn loose_shards_cover_every_byte_and_word_boundary() -> Result<(), Box<dyn std::error::Error>> {
        let dir = tempfile::tempdir()?;
        for first in 0..=u8::MAX {
            if first % 3 == 0 || first % 64 == 0 {
                std::fs::create_dir(dir.path().join(format!("{first:02X}")))?;
            }
        }
        let root = Anchor::open(dir.path(), crate::fsx::Root::CommonDir)?;
        let shards = LooseShards::scan(&root);
        for first in 0..=u8::MAX {
            for id in [Oid::Sha1([first; 20]), Oid::Sha256([first; 32])] {
                assert_eq!(shards.contains(id), first % 3 == 0 || first % 64 == 0);
            }
        }
        Ok(())
    }

    fn git(root: &Path, args: &[&str]) -> Result<Vec<u8>, Box<dyn std::error::Error>> {
        let mut command = Command::new("git");
        for (name, _) in std::env::vars_os() {
            if name.to_string_lossy().starts_with("GIT_") {
                command.env_remove(name);
            }
        }
        let output = command
            .current_dir(root)
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", root.join("absent-global-config"))
            .args([
                "-c",
                "user.name=Fixture",
                "-c",
                "user.email=fixture@example.test",
                "-c",
                "gc.auto=0",
            ])
            .args(args)
            .output()?;
        assert!(output.status.success(), "{args:?}: {output:?}");
        Ok(output.stdout)
    }

    fn packed_commit(root: &Path, hash: &str) -> Result<String, Box<dyn std::error::Error>> {
        git(root, &["init", "-b", "main", "--object-format", hash])?;
        git(root, &["commit", "--allow-empty", "-qm", "first"])?;
        git(root, &["repack", "-ad"])?;
        Ok(String::from_utf8(git(root, &["rev-parse", "HEAD"])?)?
            .trim_end()
            .to_owned())
    }

    // Hand-built records let invalid chains reach the reader with valid
    // outer digests and index offsets, independent of pack writer heuristics.
    fn header_fixture(
        root: &Path,
        hash: HashKind,
        rows: &[(Oid, Vec<u8>)],
    ) -> Result<ObjectDatabase, Box<dyn std::error::Error>> {
        use std::io::Write;
        let dir = root.join("objects/pack");
        std::fs::create_dir_all(&dir)?;
        let mut raw = Vec::new();
        let mut pack = pack::PackStream::start(&mut raw, hash, rows.len())?;
        let mut entries = BTreeMap::new();
        let mut offset = pack::PACK_HEADER;
        for (id, record) in rows {
            entries.insert(*id, (offset, crc32fast::hash(record)));
            pack.write_all(record)?;
            offset += record.len() as u64;
        }
        let digest = pack.finish()?;
        let name = format!(
            "pack-{}",
            String::from_utf8(digest.to_hex().map_err(Error::from)?)?
        );
        std::fs::write(dir.join(format!("{name}.pack")), raw)?;
        std::fs::write(
            dir.join(format!("{name}.idx")),
            pack::transfer::encode_index(digest, &entries)?,
        )?;
        let anchor = Anchor::open(root, crate::fsx::Root::CommonDir)?;
        Ok(ObjectDatabase::open(&anchor, hash)?)
    }

    fn record(mut header: Vec<u8>, data: &[u8]) -> Result<Vec<u8>, crate::Error> {
        crate::write::object::compress_at(&mut header, &[], data, 1)?;
        Ok(header)
    }

    #[test]
    fn pack_order_retains_duplicates_and_checks_bloom_positives()
    -> Result<(), Box<dyn std::error::Error>> {
        for hash in [HashKind::Sha1, HashKind::Sha256] {
            for count in [10u8, 20, 40] {
                let tmp = tempfile::tempdir()?;
                let mut entries = Vec::new();
                for value in 0..count {
                    entries.push((
                        loose::object_id(hash, ObjectKind::Blob, &[value])?,
                        record(vec![0x31], &[value])?,
                    ));
                }
                let db = header_fixture(tmp.path(), hash, &entries)?;
                let mut reader = ReadSession::new(&db);
                let mut ids: Vec<_> = entries.iter().rev().map(|r| r.0).collect();
                ids.push(ids[0]);
                // Both Bloom probes are identical, but only one key exists.
                let mut raw = ids[0].as_bytes().to_vec();
                raw[10] ^= 1;
                let absent = Oid::from_bytes(hash, &raw).map_err(Error::from)?;
                ids.push(absent);
                let positions = reader.pack_positions(&ids)?;
                assert_eq!(positions.len(), ids.len());
                let n = usize::from(count);
                assert_eq!(positions[n + 1], (usize::MAX, 0));
                assert_eq!(positions[n], positions[0]);
                assert!(positions[..n].windows(2).all(|w| w[0] > w[1]));
                let catalog = reader
                    .catalog
                    .as_ref()
                    .and_then(Option::as_ref)
                    .ok_or("missing catalog")?;
                assert_eq!(catalog.probes, n + 2);
                reader.order_by_pack(&mut ids, || Ok::<_, Error>(()))?;
                assert!(ids[..n].iter().copied().eq(entries.iter().map(|r| r.0)));
                assert_eq!(ids[n], ids[n - 1]);
                assert_eq!(ids[n + 1], absent);

                // A first miss builds the real per-slot Blooms only for a
                // multi-pack catalog without a MIDX. Repeat the same miss
                // after checking it is a false positive for the hit slot.
                let extra = loose::object_id(hash, ObjectKind::Blob, b"x")?;
                let two = header_fixture(tmp.path(), hash, &[(extra, record(vec![0x31], b"x")?)])?;
                let mut reader = ReadSession::new(&two);
                let hit = reader.pack_positions(&[absent, ids[n]])?[1];
                let catalog = reader
                    .catalog
                    .as_ref()
                    .and_then(Option::as_ref)
                    .ok_or("missing catalog")?;
                assert_eq!(catalog.slots.len(), 2);
                assert!(catalog.midx.is_empty());
                assert!(matches!(
                    &catalog.slots[hit.0].bloom,
                    PackBloom::Filter(b) if b.may_contain(absent)
                ));
                assert_eq!(
                    reader.pack_positions(&[absent, ids[n]])?,
                    [(usize::MAX, 0), hit]
                );

                // Bypass mode (used for packs > PACK_BLOOM_MAX_ITEMS) must never
                // produce false negatives when locating packed objects.
                let catalog_mut = reader
                    .catalog
                    .as_mut()
                    .and_then(Option::as_mut)
                    .ok_or("missing catalog")?;
                catalog_mut.slots[hit.0].bloom = PackBloom::Bypass;
                assert_eq!(
                    reader.pack_positions(&[absent, ids[n]])?,
                    [(usize::MAX, 0), hit]
                );
            }
        }
        Ok(())
    }

    #[test]
    fn mixed_pack_schedule_matches_fixture_order() -> Result<(), Box<dyn std::error::Error>> {
        // Build the model from each newly written pack name and the
        // original record sequence, independent of index offsets.
        for hash in [HashKind::Sha1, HashKind::Sha256] {
            let tmp = tempfile::tempdir()?;
            let mut files = BTreeSet::new();
            let mut order = BTreeMap::new();
            let mut pool = vec![loose::object_id(hash, ObjectKind::Blob, b"absent")?];
            for pack in 0..8u8 {
                let mut entries = Vec::new();
                for value in 4 * pack..4 * pack + 4 {
                    let id = loose::object_id(hash, ObjectKind::Blob, &[value])?;
                    entries.push((id, record(vec![0x31], &[value])?));
                    pool.push(id);
                }
                let db = header_fixture(tmp.path(), hash, &entries)?;
                let mut names = std::fs::read_dir(tmp.path().join("objects/pack"))?;
                let name = names
                    .find_map(|entry| {
                        let path = entry.ok()?.path();
                        (path.extension()?.to_str()? == "pack" && files.insert(path.clone()))
                            .then_some(path)
                    })
                    .ok_or("missing new pack")?;
                for (ordinal, (id, _)) in entries.iter().enumerate() {
                    order.insert(*id, (name.clone(), ordinal));
                }
                if ![1, 3, 7].contains(&pack) {
                    continue;
                }
                let mut reader = ReadSession::new(&db);
                let rounds = std::env::var("RGIT_MBT_RUNS")
                    .ok()
                    .and_then(|s| s.parse().ok())
                    .unwrap_or(8);
                for seed in 0..rounds {
                    let mut state = seed as u64;
                    let mut jobs = Vec::new();
                    for _ in 0..(64 << (seed % 3)) {
                        state = state.wrapping_mul(6364136223846793005).wrapping_add(1);
                        jobs.push(pool[(state >> 32) as usize % pool.len()]);
                    }
                    let mut expected = jobs.clone();
                    expected.sort_by_key(|id| (id == &pool[0], order.get(id)));
                    reset_odb_perf_counters();
                    reader.order_by_pack(&mut jobs, || Ok::<_, Error>(()))?;
                    let work = odb_perf_counters();
                    assert_eq!(jobs, expected, "{hash:?}, packs {}, seed {seed}", pack + 1);
                    assert_eq!(work.pack_file_reads, 0);
                    assert!(
                        work.pack_idx_searches <= 2 * jobs.len() + files.len(),
                        "{work:?}"
                    );
                }
            }
        }
        Ok(())
    }

    #[test]
    fn pack_order_stops_between_lookup_chunks() -> Result<(), Box<dyn std::error::Error>> {
        let tmp = tempfile::tempdir()?;
        let hash = HashKind::Sha1;
        let id = loose::object_id(hash, ObjectKind::Blob, b"a")?;
        let db = header_fixture(tmp.path(), hash, &[(id, record(vec![0x31], b"a")?)])?;
        let mut reader = ReadSession::new(&db);
        let mut ids = vec![id; 4096];
        let mut checks = 0;
        let result = reader.order_by_pack(&mut ids, || {
            checks += 1;
            if checks == 2 { Err("cancel") } else { Ok(()) }
        });
        assert_eq!(result, Err("cancel"));
        assert_eq!(
            reader
                .catalog
                .as_ref()
                .and_then(Option::as_ref)
                .ok_or("missing catalog")?
                .probes,
            128
        );
        Ok(())
    }

    #[test]
    fn broken_index_cannot_hide_loose_checkout_data() -> Result<(), Box<dyn std::error::Error>> {
        let tmp = tempfile::tempdir()?;
        let hash = HashKind::Sha1;
        let packed = loose::object_id(hash, ObjectKind::Blob, b"a")?;
        let db = header_fixture(tmp.path(), hash, &[(packed, record(vec![0x31], b"a")?)])?;
        let objects = tmp.path().join("objects");
        for entry in std::fs::read_dir(objects.join("pack"))? {
            let path = entry?.path();
            if path.extension().is_some_and(|ext| ext == "idx") {
                std::fs::write(path, b"bad index")?;
            }
        }
        let id = loose::object_id(hash, ObjectKind::Blob, b"b")?;
        let hex = String::from_utf8(id.to_hex().map_err(Error::from)?)?;
        let shard = objects.join(&hex[..2]);
        std::fs::create_dir(&shard)?;
        std::fs::write(shard.join(&hex[2..]), record(vec![], b"blob 1\0b")?)?;
        let mut ids = [packed, id];
        ReadSession::new(&db).order_by_pack(&mut ids, || Ok::<_, Error>(()))?;
        assert_eq!(ids, [packed, id]);
        let mut out = Vec::new();
        let mut reader = ReadSession::new(&db);
        assert!(reader.checkout_blob(id, &mut out)?);
        assert_eq!(out, b"b");
        assert!(reader.checkout_blob(packed, &mut Vec::new()).is_err());
        Ok(())
    }

    #[test]
    fn verification_reserves_a_serial_reader_and_repository_handles() {
        for slots in [1, 11, 22, 44] {
            let workers = reader_budget(256, slots);
            assert!((workers + 1) * (slots * 2 + 4) + 64 <= 256);
            assert!(workers > 0);
        }
        assert_eq!(reader_budget(256, 22), 3);
        assert!(reader_budget(4096, 22) >= 12);
    }

    #[test]
    fn checkout_counts_each_blob_once_across_storage_kinds()
    -> Result<(), Box<dyn std::error::Error>> {
        let root = tempfile::tempdir()?;
        let hash = HashKind::Sha1;
        let id = |byte| loose::object_id(hash, ObjectKind::Blob, &[byte]);
        let base = record(vec![0x31], b"a")?;
        let offset = record(vec![0x64, base.len() as u8], &[1, 1, 1, b'b'])?;
        let mut reference = vec![0x74];
        reference.extend_from_slice(id(b'a')?.as_bytes());
        let rows = [
            (id(b'a')?, base),
            (id(b'b')?, offset),
            (id(b'c')?, record(reference, &[1, 1, 1, b'c'])?),
        ];
        let db = header_fixture(root.path(), hash, &rows)?;
        let hex = String::from_utf8(id(b'd')?.to_hex().map_err(Error::from)?)?;
        let shard = root.path().join("objects").join(&hex[..2]);
        std::fs::create_dir(&shard)?;
        std::fs::write(shard.join(&hex[2..]), record(vec![], b"blob 1\0d")?)?;

        // The reference delta uses read_with_origin. Only the other three stream.
        let mut reader = ReadSession::new(&db);
        for &byte in b"abcd" {
            let mut out = Vec::new();
            super::super::reset_hotpath_counters();
            assert_eq!(reader.checkout_blob(id(byte)?, &mut out)?, byte == b'd');
            assert_eq!(out, [byte]);
            let work = super::super::hotpath_counters();
            assert_eq!((work.object_reads, work.odb_blob_reads), (1, 1));
            assert_eq!(work.streamed_blob_bytes, usize::from(byte != b'c'));
        }
        Ok(())
    }

    #[test]
    fn seeded_partial_reuse_preserves_exact_object_set() -> Result<(), Box<dyn std::error::Error>> {
        let runs = std::env::var("RGIT_MBT_RUNS").map_or(Ok(12), |s| s.parse::<u64>())?;
        for seed in 0..runs {
            let hash = if seed.is_multiple_of(2) {
                HashKind::Sha1
            } else {
                HashKind::Sha256
            };
            let root = tempfile::tempdir()?;
            let id = |byte| loose::object_id(hash, ObjectKind::Blob, &[byte]);
            let mut state = seed;
            let mut next = || {
                state = state.wrapping_add(0x9e37_79b9_7f4a_7c15);
                let mut z = state;
                z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
                z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
                z ^ (z >> 31)
            };
            // Permute physical order independently of the acyclic REF
            // dependencies. Selection can cut at any level in the DAG.
            let mut rows = Vec::new();
            let mut expected = BTreeMap::new();
            for byte in 0..32u8 {
                let data = if byte == 0 {
                    record(vec![0x31], &[byte])?
                } else {
                    let mut header = vec![0x74];
                    header.extend_from_slice(id(next() as u8 % byte)?.as_bytes());
                    record(header, &[1, 1, 1, byte])?
                };
                rows.push((id(byte)?, data));
                let j = next() as usize % rows.len();
                rows.swap(byte as usize, j);
                if !next().is_multiple_of(3) || byte == 31 {
                    expected.insert(id(byte)?, vec![byte]);
                }
            }
            let db = header_fixture(root.path(), hash, &rows)?;
            let mut session = ReadSession::new(&db);
            let selected = expected.keys().copied().collect();
            let file = std::fs::File::create(root.path().join("pack"))?;
            let stream = pack::PackStream::start(file, hash, expected.len())?;
            let mut writer = pack::write::PackWriter::new(stream, u64::MAX);
            let copied =
                session.stage_selected(&selected, &mut writer, || Ok::<_, crate::Error>(()))?;
            assert_eq!(copied, selected, "seed={seed}");
            let (stream, _, entries) = writer.finish()?;
            let index = pack::transfer::encode_index(stream.finish()?, &entries)?;
            let anchor = Anchor::open(root.path(), crate::fsx::Root::CommonDir)?;
            let received = std::sync::Mutex::new(BTreeMap::new());
            ReadSession::<&ObjectDatabase>::inspect_indexed_pack(
                &anchor,
                hash,
                index,
                |oid, object| {
                    received
                        .lock()
                        .map_err(|_| Error::Malformed("test receiver lock"))?
                        .insert(oid, object.data.clone());
                    Ok::<_, Error>(())
                },
            )?;
            assert_eq!(
                received.into_inner().map_err(|_| "test receiver lock")?,
                expected,
                "seed={seed}"
            );
        }
        Ok(())
    }

    #[test]
    fn partial_reuse_positions_scale_with_selected_rows() -> Result<(), Box<dyn std::error::Error>>
    {
        for hash in [HashKind::Sha1, HashKind::Sha256] {
            for n in [32, 64, 128] {
                let root = tempfile::tempdir()?;
                let id = |byte| loose::object_id(hash, ObjectKind::Blob, &[byte]);
                let mut rows = vec![(id(0)?, record(vec![0x31], &[0])?)];
                let mut distance = rows[0].1.len();
                for byte in 1..=n {
                    let mut header = vec![0x64];
                    if distance >= 128 {
                        header.push(0x80 | ((distance >> 7) - 1) as u8);
                    }
                    header.push((distance & 127) as u8);
                    let delta = record(header, &[1, 1, 1, byte])?;
                    distance += delta.len();
                    rows.push((id(byte)?, delta));
                }
                let db = header_fixture(root.path(), hash, &rows)?;
                let selected = rows.iter().step_by(2).map(|r| r.0).collect::<BTreeSet<_>>();
                let mut session = ReadSession::new(&db);
                let stream = pack::PackStream::start(std::io::sink(), hash, selected.len())?;
                let mut writer = pack::write::PackWriter::new(stream, u64::MAX);
                pack::OFFSET_SEARCHES.set(0);
                super::super::reset_hotpath_counters();
                let copied =
                    session.stage_selected(&selected, &mut writer, || Ok::<_, crate::Error>(()))?;
                assert_eq!(copied, selected);
                let hits = pack::OFFSET_SEARCHES.get();
                assert!(hits <= selected.len(), "{hash:?} n={n} searches={hits}");
                let work = super::super::hotpath_counters();
                assert_eq!(
                    (work.pack_record_reads, work.packed_objects),
                    (selected.len(), 0)
                );
            }
        }
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn parallel_scans_decode_each_index_row_once() -> Result<(), Box<dyn std::error::Error>> {
        for n in [4_096u32, 8_192, 16_384] {
            let root = tempfile::tempdir()?;
            let hash = HashKind::Sha1;
            let mut rows = Vec::new();
            for i in 0..n {
                let body = i.to_be_bytes();
                let id = loose::object_id(hash, ObjectKind::Blob, &body)?;
                rows.push((id, record(vec![0x34], &body)?));
            }
            let db = header_fixture(root.path(), hash, &rows)?;
            reset_odb_perf_counters();
            let found = ReadSession::new(&db).pack_inventory(true)?;
            assert_eq!(found.values().map(BTreeMap::len).sum::<usize>(), rows.len());
            // One pass checks for external bases and one hands out batches.
            let decoded = odb_perf_counters().pack_index_rows;
            assert!(
                (rows.len()..=3 * rows.len()).contains(&decoded),
                "{decoded} rows for {n} objects"
            );
        }
        Ok(())
    }

    type FsckRows = Vec<(Oid, Vec<u8>)>;

    /// Small distinct blobs. The second value of each row is its record.
    fn blob_rows(range: std::ops::Range<u32>) -> Result<FsckRows, Box<dyn std::error::Error>> {
        range
            .map(|i| {
                let body = i.to_be_bytes();
                let id = loose::object_id(HashKind::Sha1, ObjectKind::Blob, &body)?;
                Ok((id, record(vec![0x34], &body)?))
            })
            .collect()
    }

    /// Scan for fsck and return each visited ID with its number of visits.
    fn fsck_visits(
        db: &ObjectDatabase,
        parallel: bool,
    ) -> Result<BTreeMap<Oid, usize>, Result<Error, Error>> {
        let visits = std::sync::Mutex::new(BTreeMap::new());
        ReadSession::new(db).fsck_inventory(
            true,
            parallel,
            |_| Ok::<_, Error>(()),
            |(), id, _| {
                let mut visits = visits.lock().map_err(|_| Error::Malformed("poisoned"))?;
                *visits.entry(id).or_default() += 1;
                Ok(())
            },
        )?;
        Ok(visits.into_inner().unwrap_or_default())
    }

    /// Work grows with the objects, however they are split into packs, and
    /// each checksum covers its pack once.
    #[cfg(unix)]
    #[test]
    fn fsck_scan_work_is_linear_across_pack_layouts() -> Result<(), Box<dyn std::error::Error>> {
        for packs in [1u32, 4, 16] {
            for n in [1_024u32, 2_048, 4_096] {
                let root = tempfile::tempdir()?;
                let mut db = None;
                for pack in 0..packs {
                    let rows = blob_rows(n / packs * pack..n / packs * (pack + 1))?;
                    db = Some(header_fixture(root.path(), HashKind::Sha1, &rows)?);
                }
                super::super::reset_hotpath_counters();
                reset_odb_perf_counters();
                let visits =
                    fsck_visits(&db.ok_or("no packs")?, true).map_err(|(Ok(e) | Err(e))| e)?;
                assert_eq!(visits.len(), n as usize);
                assert!(visits.values().all(|&count| count == 1));
                let work = super::super::hotpath_counters();
                assert_eq!(work.pack_record_reads, n as usize);
                assert_eq!(work.pack_verifies, packs as usize);
                let perf = odb_perf_counters();
                assert_eq!(perf.pack_index_rows, n as usize);
                // Workers count the bytes behind the windows they fill.
                assert!(perf.pack_window_fills > 0 && perf.pack_window_bytes > 0);
            }
        }
        Ok(())
    }

    /// A reference delta can name a base in another pack, and a chain can
    /// reach it from any batch. Both scans must visit every object.
    // Also run with RLIMIT_NOFILE=128. Keeping a cloned reader per pack
    // would exhaust the limit before the workers even started.
    #[cfg(unix)]
    #[test]
    fn wave13_batch_many_small_packs() -> Result<(), Box<dyn std::error::Error>> {
        let root = tempfile::tempdir()?;
        let hash = HashKind::Sha1;
        let mut ids = BTreeSet::new();
        for i in 0..80 {
            let rows = blob_rows(i * 16..(i + 1) * 16)?;
            ids.extend(rows.iter().map(|row| row.0));
            header_fixture(root.path(), hash, &rows)?;
        }
        let anchor = Anchor::open(root.path(), crate::fsx::Root::CommonDir)?;
        let db = ObjectDatabase::open(&anchor, hash)?;
        let mut catalog = Catalog::open(&db.objects, hash)?.ok_or("no catalog")?;
        let chunks = ReadSession::<&ObjectDatabase>::pack_batches(
            &mut catalog,
            pack_batches::Batch::Reuse {
                ids: &ids,
                offsets: true,
            },
        )
        .map_err(Error::from)?
        .ok_or("unexpected fallback")?;
        assert_eq!(chunks.len(), 80);
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn wave13_batch_shared_large_base_and_forward_fallback()
    -> Result<(), Box<dyn std::error::Error>> {
        let hash = HashKind::Sha1;
        for forward in [false, true] {
            let root = tempfile::tempdir()?;
            let mut rows = blob_rows(0..512)?;
            let other = blob_rows(512..1024)?;
            let base = vec![b'x'; 5 * 1024 * 1024];
            let base_id = loose::object_id(hash, ObjectKind::Blob, &base)?;
            let mut header = Vec::new();
            pack::transfer::object_header(&mut header, 3, base.len());
            rows[0] = (base_id, record(header, &base)?);
            // REF_DELTA from 5 MiB to a four-byte literal.
            for (n, row) in rows.iter_mut().enumerate().take(17).skip(1) {
                let mut delta = vec![0x80, 0x80, 0xc0, 2, 4, 4];
                delta.extend_from_slice(&(n as u32).to_be_bytes());
                let mut header = vec![0x7a];
                header.extend_from_slice(base_id.as_bytes());
                row.1 = record(header, &delta)?;
            }
            if forward {
                rows.swap(0, 1);
            }
            header_fixture(root.path(), hash, &rows)?;
            let db = header_fixture(root.path(), hash, &other)?;
            let mut catalog = Catalog::open(&db.objects, hash)?.ok_or("no catalog")?;
            if catalog
                .index(0)
                .map_err(Error::from)?
                .ok_or("no index")?
                .find(base_id)?
                .is_none()
            {
                catalog.slots.swap(0, 1);
            }
            let ids = rows.iter().chain(&other).map(|r| r.0).collect();
            crate::store::reset_hotpath_counters();
            let result = ReadSession::<&ObjectDatabase>::pack_batches(
                &mut catalog,
                pack_batches::Batch::Reuse {
                    ids: &ids,
                    offsets: true,
                },
            )
            .map_err(Error::from)?;
            assert_eq!(result.is_none(), forward);
            let reads = crate::store::hotpath_counters().pack_record_reads;
            if !forward {
                assert_eq!(reads, 1024);
            } else if std::thread::available_parallelism()?.get() > 1 {
                assert_eq!(reads, 513, "first record plus the other worker's pack");
            }
        }
        Ok(())
    }

    #[test]
    fn fsck_scan_resolves_delta_bases_in_other_packs() -> Result<(), Box<dyn std::error::Error>> {
        let root = tempfile::tempdir()?;
        let hash = HashKind::Sha1;
        let base = blob_rows(0..5_000)?;
        header_fixture(root.path(), hash, &base)?;
        let mut rows = blob_rows(10_000..15_000)?;
        // Replace two records in different batches: the first leaves the
        // pack and the second reaches it through the first.
        let mut parent = base[7].0;
        for (at, body) in [(4_000, *b"left"), (100, *b"next")] {
            let id = loose::object_id(hash, ObjectKind::Blob, &body)?;
            let mut header = vec![0x77];
            header.extend_from_slice(parent.as_bytes());
            rows[at] = (id, record(header, &[&[4, 4, 4], &body[..]].concat())?);
            parent = id;
        }
        let db = header_fixture(root.path(), hash, &rows)?;
        for parallel in [true, false] {
            let visits = fsck_visits(&db, parallel).map_err(|(Ok(e) | Err(e))| e)?;
            assert_eq!(visits.len(), 10_000, "parallel {parallel}");
            assert!(visits.contains_key(&parent));
        }
        Ok(())
    }

    /// The visitor rejects an object once, and an earlier pack still waits for
    /// its serial pass. That pass skips the object, so the error must stand.
    #[cfg(unix)]
    #[test]
    fn fsck_scan_keeps_a_visitor_error_through_the_serial_pass()
    -> Result<(), Box<dyn std::error::Error>> {
        let hash = HashKind::Sha1;
        for salt in 0..64 {
            let root = tempfile::tempdir()?;
            let packs = || -> std::io::Result<Vec<std::path::PathBuf>> {
                let files = std::fs::read_dir(root.path().join("objects/pack"))?;
                files.map(|entry| Ok(entry?.path())).collect()
            };
            let base = blob_rows(0..1_000)?;
            header_fixture(root.path(), hash, &base)?;
            let base_files = packs()?;
            let mut rows = blob_rows(10_000 * (salt + 1)..10_000 * (salt + 1) + 1_000)?;
            let body = *b"left";
            let mut header = vec![0x77];
            header.extend_from_slice(base[7].0.as_bytes());
            rows[100] = (
                loose::object_id(hash, ObjectKind::Blob, &body)?,
                record(header, &[&[4, 4, 4], &body[..]].concat())?,
            );
            let db = header_fixture(root.path(), hash, &rows)?;
            // The pack with the external base must come first.
            if packs()?.iter().min() == base_files.iter().min() {
                continue;
            }
            let rejected = std::sync::atomic::AtomicBool::new(false);
            let scanned = ReadSession::new(&db).fsck_inventory(
                true,
                true,
                |_| Ok::<_, &str>(()),
                |(), id, _| {
                    let first = id == base[500].0
                        && !rejected.swap(true, std::sync::atomic::Ordering::Relaxed);
                    if first { Err("rejected") } else { Ok(()) }
                },
            );
            assert!(matches!(scanned, Err(Err("rejected"))), "salt {salt}");
            return Ok(());
        }
        Err("no fixture put the external base first".into())
    }

    /// Corruption beside an external delta base leaves the choice of error to
    /// the serial pass, whichever batch a worker reaches first.
    #[test]
    fn fsck_scan_defers_errors_beside_external_bases() -> Result<(), Box<dyn std::error::Error>> {
        let root = tempfile::tempdir()?;
        let hash = HashKind::Sha1;
        let base = blob_rows(0..3_000)?;
        header_fixture(root.path(), hash, &base)?;
        let mut rows = blob_rows(10_000..13_000)?;
        let body = *b"left";
        let mut header = vec![0x77];
        header.extend_from_slice(base[7].0.as_bytes());
        rows[100] = (
            loose::object_id(hash, ObjectKind::Blob, &body)?,
            record(header, &[&[4, 4, 4], &body[..]].concat())?,
        );
        // The first shares a batch with the external base.
        for at in [101, 1_500, 2_900] {
            rows[at].0 = loose::object_id(hash, ObjectKind::Blob, &[1, at as u8])?;
        }
        let db = header_fixture(root.path(), hash, &rows)?;
        let failure = |parallel| match fsck_visits(&db, parallel) {
            Err(Ok(error) | Err(error)) => Ok(format!("{error:?}")),
            Ok(_) => Err("corruption was accepted"),
        };
        let expected = failure(false)?;
        assert!(expected.contains("HashMismatch"), "{expected}");
        for _ in 0..20 {
            assert_eq!(failure(true)?, expected);
        }
        Ok(())
    }

    /// Several records and one pack checksum are wrong. Whichever worker
    /// finishes first, report what a serial scan reaches first.
    #[test]
    fn fsck_scan_reports_the_first_error_in_pack_order() -> Result<(), Box<dyn std::error::Error>> {
        let root = tempfile::tempdir()?;
        let hash = HashKind::Sha1;
        let mut db = None;
        for pack in 0..4 {
            let mut rows = blob_rows(pack * 3_000..(pack + 1) * 3_000)?;
            for at in [2_900, 1_500 + pack as usize, 1_200] {
                rows[at].0 = loose::object_id(hash, ObjectKind::Blob, &[pack as u8, at as u8])?;
            }
            db = Some(header_fixture(root.path(), hash, &rows)?);
        }
        let db = db.ok_or("no packs")?;
        let failure = |parallel| match fsck_visits(&db, parallel) {
            Err(Ok(error) | Err(error)) => Ok(format!("{error:?}")),
            Ok(_) => Err("corruption was accepted"),
        };
        let expected = failure(false)?;
        assert!(expected.contains("HashMismatch"), "{expected}");
        for _ in 0..20 {
            assert_eq!(failure(true)?, expected);
        }
        // Break the last pack's checksum: an earlier record still wins.
        let mut packs: Vec<_> = std::fs::read_dir(root.path().join("objects/pack"))?
            .map(|entry| Ok(entry?.path()))
            .collect::<std::io::Result<_>>()?;
        packs.retain(|path| path.extension().is_some_and(|e| e == "pack"));
        packs.sort();
        for (path, wins) in [(&packs[3], false), (&packs[0], true)] {
            let mut bytes = std::fs::read(path)?;
            bytes[4_000] ^= 1;
            std::fs::write(path, bytes)?;
            let serial = failure(false)?;
            assert_eq!(serial.contains("Checksum"), wins, "{serial}");
            for _ in 0..20 {
                assert_eq!(failure(true)?, serial);
            }
        }
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn partial_reuse_workers_share_one_large_offset_base() -> Result<(), Box<dyn std::error::Error>>
    {
        for hash in [HashKind::Sha1, HashKind::Sha256] {
            let root = tempfile::tempdir()?;
            let base = vec![0; 256 * 1024];
            let mut rows = vec![(
                loose::object_id(hash, ObjectKind::Blob, &base)?,
                record(vec![0xb0, 0x80, 0x80, 1], &base)?,
            )];
            let mut distance = rows[0].1.len();
            for byte in 1..=64 {
                assert!((128..16384).contains(&distance));
                let header = vec![
                    0x66,
                    0x80 | ((distance >> 7) - 1) as u8,
                    (distance & 127) as u8,
                ];
                let delta = record(header, &[0x80, 0x80, 0x10, 1, 1, byte])?;
                distance += delta.len();
                rows.push((loose::object_id(hash, ObjectKind::Blob, &[byte])?, delta));
            }
            let db = header_fixture(root.path(), hash, &rows)?;
            // Force the positional path even on this tiny pack.
            let mut catalog = Catalog::open_points(&db.objects, hash)?.ok_or("no catalog")?;
            let mut budget = INDEX_BUDGET as u64;
            let point = pack::point::PointIndex::open(
                &catalog.pack_dir,
                &catalog.slots[0].idx_name,
                hash,
                &mut budget,
            )?;
            catalog.slots[0].point = Some(Box::new(point));
            let mut hints = ReadSession::new(&db);
            hints.long_walk = true;
            hints.catalog = Some(Some(catalog));
            super::super::reset_hotpath_counters();
            // Independent cursors, deterministic ordering for work counts.
            for group in rows[1..].chunks(8) {
                let mut worker = hints.connectivity_reader();
                for &(oid, _) in group {
                    assert!(worker.verify_packed_blob(oid)?);
                }
            }
            assert_eq!(
                super::super::hotpath_counters().pack_record_reads,
                rows.len()
            );
        }
        Ok(())
    }

    #[test]
    fn selected_delta_suffix_reencodes_only_its_cut_base() -> Result<(), Box<dyn std::error::Error>>
    {
        for hash in [HashKind::Sha1, HashKind::Sha256] {
            for n in [10, 100] {
                let root = tempfile::tempdir()?;
                let id = |byte| loose::object_id(hash, ObjectKind::Blob, &[byte]);
                let delta = |base: Oid, byte| {
                    let mut header = vec![0x74];
                    header.extend_from_slice(base.as_bytes());
                    record(header, &[1, 1, 1, byte])
                };
                let mut rows = vec![
                    (id(0)?, record(vec![0x31], &[0])?),
                    (id(1)?, delta(id(0)?, 1)?),
                ];
                for byte in 2..=n + 1 {
                    rows.push((id(byte)?, delta(id(1)?, byte)?));
                }
                let db = header_fixture(root.path(), hash, &rows)?;
                let mut session = ReadSession::new(&db);
                let selected = rows[1..].iter().map(|row| row.0).collect::<BTreeSet<_>>();
                let file = std::fs::File::create(root.path().join("pack"))?;
                let stream = pack::PackStream::start(file, hash, selected.len())?;
                let mut writer = pack::write::PackWriter::new(stream, u64::MAX);
                super::super::reset_hotpath_counters();
                let copied =
                    session.stage_selected(&selected, &mut writer, || Ok::<_, crate::Error>(()))?;
                let (stream, _, entries) = writer.finish()?;
                let digest = stream.finish()?;
                assert_eq!(copied, selected);
                assert_eq!(super::super::hotpath_counters().packed_objects, 1);
                let index = pack::transfer::encode_index(digest, &entries)?;
                let anchor = Anchor::open(root.path(), crate::fsx::Root::CommonDir)?;
                let received = std::sync::Mutex::new(BTreeSet::new());
                ReadSession::<&ObjectDatabase>::inspect_indexed_pack(
                    &anchor,
                    hash,
                    index,
                    |oid, object| {
                        assert_eq!(oid, id(object.data[0])?);
                        received
                            .lock()
                            .map_err(|_| Error::Malformed("test receiver lock"))?
                            .insert(oid);
                        Ok::<_, Error>(())
                    },
                )?;
                assert_eq!(
                    received.into_inner().map_err(|_| "test receiver lock")?,
                    selected
                );
            }
        }
        Ok(())
    }

    #[test]
    fn header_matches_mixed_delta_chains() -> Result<(), Box<dyn std::error::Error>> {
        for hash in [HashKind::Sha1, HashKind::Sha256] {
            let root = tempfile::tempdir()?;
            let id = |data: &[u8]| loose::object_id(hash, ObjectKind::Blob, data);
            let base = record(vec![0x31], b"a")?;
            // Offset delta produces 128 bytes via two literal instructions.
            let mut delta = vec![1, 128, 1, 127];
            delta.extend_from_slice(&[b'b'; 127]);
            delta.extend_from_slice(&[1, b'b']);
            let ofs = record(vec![0xe5, 8, base.len() as u8], &delta)?;
            let middle = id(&[b'b'; 128])?;
            let mut reference = vec![0x75];
            reference.extend_from_slice(middle.as_bytes());
            let rows = [
                (id(b"a")?, base),
                (middle, ofs),
                (id(b"c")?, record(reference, &[128, 1, 1, 1, b'c'])?),
            ];
            let db = header_fixture(root.path(), hash, &rows)?;
            let mut session = ReadSession::new(&db);
            super::super::reset_hotpath_counters();
            for (oid, _) in rows.iter().rev() {
                let header = session.read_header(*oid)?;
                let full = db.read(*oid)?;
                assert_eq!(header, (full.kind, full.data.len() as u64));
            }
            let w = super::super::hotpath_counters();
            // All three records (ref delta, ofs delta, and shared base) are read once and cached.
            assert_eq!(w.pack_headers, 3);
            assert_eq!(w.delta_header_bytes, 6);
            assert_eq!(w.loose_header_probes, 0);
        }
        Ok(())
    }

    #[test]
    fn headers_reject_cycles_bad_bases_and_truncation() -> Result<(), Box<dyn std::error::Error>> {
        let id = Oid::Sha1([1; 20]);
        let base = Oid::Sha1([2; 20]);
        let read = |bytes| -> Result<_, Box<dyn std::error::Error>> {
            let root = tempfile::tempdir()?;
            let db = header_fixture(
                root.path(),
                HashKind::Sha1,
                &[(base, record(vec![0x31], b"a")?), (id, bytes)],
            )?;
            Ok(db.read_header(id))
        };
        let reference = |oid: Oid, source| {
            let mut header = vec![0x74];
            header.extend_from_slice(oid.as_bytes());
            record(header, &[source, 1, 1, b'b'])
        };
        assert!(matches!(read(reference(id, 1)?)?, Err(Error::DeltaCycle)));
        assert!(matches!(
            read(reference(base, 2)?)?,
            Err(Error::Malformed("delta base size"))
        ));
        assert!(matches!(
            read(reference(Oid::Sha1([3; 20]), 1)?)?,
            Err(Error::MissingObject(_))
        ));
        for bad in [
            vec![0xb0],
            vec![0x31, 0x78],
            vec![0x74, 1],
            record(vec![0x64, 0], &[1, 1, 1, 1])?,
            record(vec![0x61, 10], &[128])?,
            record(vec![0x64, 1], &[1, 1, 1, 1])?,
        ] {
            assert!(read(bad)?.is_err());
        }
        Ok(())
    }

    #[test]
    fn cached_headers_preserve_delta_depth_limit() -> Result<(), Box<dyn std::error::Error>> {
        let root = tempfile::tempdir()?;
        let oid = |i: usize| {
            let mut bytes = [0; 20];
            bytes[..8].copy_from_slice(&(i as u64).to_be_bytes());
            Oid::Sha1(bytes)
        };
        let mut rows = vec![(oid(1), record(vec![0x31], b"a")?)];
        for i in 2..=DELTA_LIMIT + 2 {
            let mut header = vec![0x74];
            header.extend_from_slice(oid(i - 1).as_bytes());
            rows.push((oid(i), record(header, &[1, 1, 1, 1])?));
        }
        let db = header_fixture(root.path(), HashKind::Sha1, &rows)?;
        let mut session = ReadSession::new(&db);
        assert_eq!(
            session.read_header(oid(DELTA_LIMIT + 1))?,
            (ObjectKind::Blob, 1)
        );
        assert!(matches!(
            session.read_header(oid(DELTA_LIMIT + 2)),
            Err(Error::Limit("delta depth"))
        ));
        Ok(())
    }

    #[test]
    fn repeated_pack_hits_take_one_probe() -> Result<(), Box<dyn std::error::Error>> {
        for hash in ["sha1", "sha256"] {
            let root = tempfile::tempdir()?;
            packed_commit(root.path(), hash)?;
            for i in 1..5 {
                git(
                    root.path(),
                    &["commit", "--allow-empty", "-qm", &i.to_string()],
                )?;
                git(root.path(), &["repack", "-d"])?;
            }
            let db = Repository::discover(root.path())?.object_database()?;
            let mut catalog = Catalog::open(&db.objects, db.kind)?.ok_or("catalog")?;
            assert!(catalog.midx.is_empty());
            assert_eq!(catalog.slots.len(), 5);
            // Each incremental pack contains a distinct commit. Pick a
            // unique ID even if an empty tree is repeated across packs.
            let mut ids = BTreeMap::new();
            for slot in 0..5 {
                for row in catalog
                    .index(slot)
                    .map_err(Error::from)?
                    .ok_or("index")?
                    .rows()
                {
                    ids.entry(row?.0).or_insert_with(Vec::new).push(slot);
                }
            }
            for slot in [4, 2, 0, 4] {
                let (&id, _) = ids
                    .iter()
                    .find(|(_, slots)| slots.as_slice() == [slot])
                    .ok_or("id")?;
                let before = catalog.probes;
                let expected = catalog
                    .probe_order
                    .iter()
                    .position(|&s| s == slot)
                    .ok_or("slot")?
                    + 1;
                for _ in 0..101 {
                    assert_eq!(
                        catalog.lookup(id).map_err(Error::from)?.ok_or("hit")?.0,
                        slot
                    );
                }
                assert_eq!(catalog.probes - before, expected + 100);
            }
        }
        Ok(())
    }

    #[test]
    fn orca_positional_index_and_auto_abbrev() -> Result<(), Box<dyn std::error::Error>> {
        for (count, expected) in [(0, 7), (16383, 7), (16384, 8), (65536, 9), (2_215_000, 11)] {
            assert_eq!(auto_abbrev_digits(count), expected);
        }
        for hash in ["sha1", "sha256"] {
            let dir = tempfile::tempdir()?;
            let commit = packed_commit(dir.path(), hash)?;
            let db = Repository::discover(dir.path())?.object_database()?;
            let oid = Oid::from_hex(commit.as_bytes()).map_err(Error::from)?;
            let mut catalog = Catalog::open(&db.objects, db.kind)?.ok_or("catalog")?;
            let mut budget = INDEX_BUDGET as u64;
            let mut point = pack::point::PointIndex::open(
                &catalog.pack_dir,
                &catalog.slots[0].idx_name,
                db.kind,
                &mut budget,
            )?;
            let index = catalog.index(0).map_err(Error::from)?.ok_or("index")?;
            assert_eq!(point.count(), index.object_count());
            for (id, offset) in index.rows().collect::<Result<Vec<_>, _>>()? {
                assert_eq!(point.find(id)?.ok_or("point miss")?.offset, offset);
                let mut hex = id.to_hex().map_err(Error::from)?;
                hex[7..].fill(b'0');
                let lower = Oid::from_hex(&hex).map_err(Error::from)?;
                let mut matches = Vec::new();
                point.prefix(lower, 7, |id| {
                    matches.push(id);
                    Ok(())
                })?;
                assert_eq!(matches, [id]);
            }
            for count in [1, 513] {
                let mut positions: Vec<u32> = (0..count).collect();
                point.mark_present(&mut positions, |_| oid)?;
                assert!(positions.iter().all(|pos| *pos == u32::MAX));
            }
            catalog.slots[0].index = None;
            catalog.slots[0].point = Some(Box::new(point));
            let mut session = ReadSession::new(db);
            session.catalog = Some(Some(catalog));
            assert_eq!(session.read(oid)?.kind, ObjectKind::Commit);
            let catalog = session.catalog.flatten().ok_or("missing point catalog")?;
            assert!(catalog.slots[0].index.is_none());
        }
        Ok(())
    }

    #[test]
    fn positional_cached_offset_base_still_checks_direct_crc()
    -> Result<(), Box<dyn std::error::Error>> {
        for hash in ["sha1", "sha256"] {
            let dir = tempfile::tempdir()?;
            let commit = packed_commit(dir.path(), hash)?;
            let db = Repository::discover(dir.path())?.object_database()?;
            let id = Oid::from_hex(commit.as_bytes()).map_err(Error::from)?;
            let mut catalog = Catalog::open(&db.objects, db.kind)?.ok_or("catalog")?;
            let name = &catalog.slots[0].idx_name;
            let path = dir
                .path()
                .join(".git/objects/pack")
                .join(std::str::from_utf8(name)?);
            let mut bytes = std::fs::read(&path)?;
            let start = 8 + 256 * 4;
            let width = db.kind.byte_len();
            let count = u32::from_be_bytes(bytes[start - 4..start].try_into()?) as usize;
            let row = bytes[start..][..count * width]
                .chunks_exact(width)
                .position(|oid| oid == id.as_bytes())
                .ok_or("missing commit")?;
            bytes[start + count * width + 4 * row] ^= 1;
            std::fs::rename(&path, path.with_extension("original"))?;
            std::fs::write(&path, bytes)?;
            let mut budget = INDEX_BUDGET as u64;
            let mut point =
                pack::point::PointIndex::open(&catalog.pack_dir, name, db.kind, &mut budget)?;
            let offset = point.find(id)?.ok_or("point miss")?.offset;
            catalog.slots[0].point = Some(Box::new(point));
            // Resolve exactly the entry that an OFS_DELTA chain visits.
            let entry = catalog.at(0, offset, None).map_err(Error::from)?;
            ReadSession::<&ObjectDatabase>::resolve_entry(
                Some(&db),
                &mut catalog,
                0,
                entry,
                BaseCache::Session,
                None,
                None,
            )
            .map_err(Error::from)?;
            assert!(catalog.delta_cache.get((0, offset)).is_some());
            let mut session = ReadSession::new(&db);
            session.catalog = Some(Some(catalog));
            assert!(matches!(
                session.read(id),
                Err(Error::Checksum("pack entry"))
            ));
        }
        Ok(())
    }

    #[test]
    fn point_reads_and_full_pack_verification() -> Result<(), Box<dyn std::error::Error>> {
        for hash in ["sha1", "sha256"] {
            let dir = tempfile::tempdir()?;
            let root = dir.path();
            let commit = packed_commit(root, hash)?;
            let db = Repository::discover(root)?.object_database()?;
            let oid = Oid::from_hex(commit.as_bytes()).map_err(Error::from)?;
            let mut catalog = Catalog::open(&db.objects, db.kind)?.ok_or("catalog")?;
            let index = catalog.index(0).map_err(Error::from)?.ok_or("index")?;
            let other = index
                .entries_in_pack_order()
                .collect::<Result<Vec<_>, _>>()?
                .into_iter()
                .find(|entry| entry.oid != Some(oid))
                .ok_or("tree")?;
            let name = String::from_utf8(pack_name(&catalog.slots[0].idx_name)?)?;
            let path = root.join(".git/objects/pack").join(name);
            let mut bytes = std::fs::read(&path)?;
            bytes[other.offset as usize + 1] ^= 1;
            std::fs::rename(&path, path.with_extension("original"))?;
            std::fs::write(&path, bytes)?;
            let mut reader = ReadSession::new(&db);
            assert_eq!(reader.read(oid)?.kind, ObjectKind::Commit);
            assert!(matches!(
                reader.read(other.oid.ok_or("id")?),
                Err(Error::Checksum("pack entry"))
            ));
            assert!(matches!(
                reader.pack_inventory(true),
                Err(Error::Checksum("pack"))
            ));
            assert!(matches!(db.read(oid), Err(Error::Checksum("pack"))));
        }
        Ok(())
    }

    #[test]
    fn reuse_checks_crc_and_identity_even_with_a_valid_index_digest()
    -> Result<(), Box<dyn std::error::Error>> {
        for hash in ["sha1", "sha256"] {
            let fixture = tempfile::tempdir()?;
            let root = fixture.path();
            let commit = packed_commit(root, hash)?;
            let db = Repository::discover(root)?.object_database()?;
            let width = db.kind.byte_len();
            let oid = Oid::from_hex(commit.as_bytes()).map_err(Error::from)?;
            for bad_crc in [true, false] {
                let mut catalog = Catalog::open(&db.objects, db.kind)?.ok_or("catalog")?;
                let index = catalog.index(0).map_err(Error::from)?.ok_or("index")?;
                let mut raw = index.as_bytes().to_vec();
                let names = 8 + 256 * 4;
                let count = index.rows().count();
                let row = raw[names..names + count * width]
                    .chunks_exact(width)
                    .position(|name| name == oid.as_bytes())
                    .ok_or("commit")?;
                let start = names + row * width;
                let byte = if bad_crc {
                    names + count * width + row * 4
                } else {
                    start + width - 1
                };
                raw[byte] ^= 1;
                let selected =
                    Oid::from_bytes(db.kind, &raw[start..start + width]).map_err(Error::from)?;
                let end = raw.len() - width;
                let checksum = loose::checksum(db.kind, &raw[..end])?;
                raw[end..].copy_from_slice(checksum.as_bytes());
                catalog.slots[0].index = Some(Arc::new(Index::parse(db.kind, raw)?));
                let mut reader = ReadSession::new(&db);
                reader.catalog = Some(Some(catalog));
                let mut writer = pack::write::PackWriter::new(Vec::new(), u64::MAX);
                let Err(err) = reader.reuse_selected(
                    &BTreeSet::from([selected]),
                    &mut writer,
                    true,
                    |_, _| Ok::<_, crate::Error>(()),
                ) else {
                    return Err("corrupt index accepted".into());
                };
                let crate::Error::Store(error) = err else {
                    return Err(err.into());
                };
                if bad_crc {
                    assert!(matches!(*error, Error::Checksum("pack entry")));
                } else {
                    assert!(matches!(*error, Error::HashMismatch(id) if id == selected));
                }
                assert!(writer.finish()?.0.is_empty());
            }
        }
        Ok(())
    }

    #[test]
    fn batch_density_checks_evicted_packs() -> Result<(), Box<dyn std::error::Error>> {
        let fixture = tempfile::tempdir()?;
        let root = fixture.path();
        packed_commit(root, "sha1")?;
        git(root, &["commit", "--allow-empty", "-qm", "second"])?;
        git(root, &["repack", "-d"])?;
        let db = Repository::discover(root)?.object_database()?;
        let mut catalog = Catalog::open(&db.objects, db.kind)?.ok_or("missing catalog")?;
        assert_eq!(catalog.slots.len(), 2);
        catalog.open_limit = 1;
        for i in 0..2 {
            catalog.index(i).map_err(Error::from)?;
            catalog.open_pack(i).map_err(Error::from)?;
        }
        assert!(catalog.slots[0].pack.is_none());
        let file = String::from_utf8(pack_name(&catalog.slots[0].idx_name)?)?;
        let path = root.join(".git/objects/pack").join(file);
        let mut corrupt = std::fs::read(&path)?;
        corrupt[13] ^= 1;
        std::fs::rename(&path, root.join("original.pack"))?;
        std::fs::write(&path, corrupt)?;
        let mut reader = ReadSession::new(&db);
        reader.catalog = Some(Some(catalog));
        assert!(reader.check_batch_density(usize::MAX).is_err());
        Ok(())
    }

    #[test]
    fn packed_read_reloads_after_git_retires_a_discovered_index_or_pack()
    -> Result<(), Box<dyn std::error::Error>> {
        for hash in ["sha1", "sha256"] {
            for preload_index in [false, true] {
                let fixture = tempfile::tempdir()?;
                let root = fixture.path();
                let old = packed_commit(root, hash)?;
                let oid = Oid::from_hex(old.as_bytes()).map_err(Error::from)?;
                let expected = git(root, &["cat-file", "commit", &old])?;

                let db = Repository::discover(root)?.object_database()?;
                let mut catalog = Catalog::open(&db.objects, db.kind)?.ok_or("missing catalog")?;
                assert_eq!(catalog.slots.len(), 1);
                let name = catalog.slots[0].idx_name.clone();
                if preload_index {
                    assert!(catalog.index(0).map_err(Error::from)?.is_some());
                }
                assert!(catalog.slots[0].pack.is_none());
                let mut reader = ReadSession::new(&db);
                reader.catalog = Some(Some(catalog));

                // Install the replacement before retiring the files in the
                // reader's snapshot, just as a concurrent Git repack would.
                git(root, &["commit", "--allow-empty", "-qm", "second"])?;
                git(root, &["repack", "-ad"])?;
                let packs = db.objects.sub(b"pack")?;
                assert!(packs.lstat(&name)?.is_none());
                assert!(packs.lstat(&pack_name(&name)?)?.is_none());
                // Model the other interleaving: discovery and lstat saw
                // the old index but the positional open hasn't happened yet.
                let mut opens = 0;
                let mut positional = ReadSession::new(&db);
                positional.catalog_read(
                    |objects, hash| {
                        opens += 1;
                        if opens == 1 {
                            let mut budget = INDEX_BUDGET as u64;
                            pack::point::PointIndex::open(&packs, &name, hash, &mut budget)?;
                        }
                        Catalog::open_points(objects, hash)
                    },
                    |_, catalog| {
                        assert!(
                            catalog
                                .ok_or(Error::MissingObject(oid))?
                                .lookup(oid)?
                                .is_some()
                        );
                        Ok(())
                    },
                )?;
                assert_eq!(opens, 2);
                assert_eq!(positional.read(oid)?.data, expected);
                assert_eq!(git(root, &["cat-file", "commit", &old])?, expected);
                assert_eq!(
                    reader.read(oid)?,
                    Object {
                        kind: ObjectKind::Commit,
                        data: expected
                    },
                    "{hash}, preloaded index = {preload_index}"
                );
            }
        }
        Ok(())
    }

    /// Sparse reuse plans from a positional index, which stays readable
    /// after a repack unlinks it. The pack is opened with the plan, where a
    /// missing one restarts on a fresh catalog, and not at the first copy.
    #[cfg(unix)]
    #[test]
    fn sparse_reuse_reloads_after_git_retires_a_discovered_pack()
    -> Result<(), Box<dyn std::error::Error>> {
        for hash in ["sha1", "sha256"] {
            let fixture = tempfile::tempdir()?;
            let root = fixture.path();
            packed_commit(root, hash)?;
            // Enough stored objects to make one of them a sparse selection.
            for n in 0..SPARSE_REUSE_RATIO {
                git(
                    root,
                    &["commit", "--allow-empty", "-qm", &format!("more {n}")],
                )?;
            }
            git(root, &["repack", "-ad"])?;
            // The empty tree is stored whole, so its record needs no base.
            let tree = String::from_utf8(git(root, &["rev-parse", "HEAD^{tree}"])?)?;
            let oid = Oid::from_hex(tree.trim_end().as_bytes()).map_err(Error::from)?;
            let db = Repository::discover(root)?.object_database()?;
            let mut catalog = Catalog::open(&db.objects, db.kind)?.ok_or("missing catalog")?;
            assert_eq!(catalog.slots.len(), 1);
            let name = catalog.slots[0].idx_name.clone();
            let mut budget = INDEX_BUDGET as u64;
            let point =
                pack::point::PointIndex::open(&catalog.pack_dir, &name, db.kind, &mut budget)?;
            assert!(point.count() >= SPARSE_REUSE_RATIO, "{hash}");
            catalog.slots[0].index = None;
            catalog.slots[0].point = Some(Box::new(point));
            assert!(catalog.slots[0].pack.is_none());
            let mut reader = ReadSession::new(&db);
            reader.catalog = Some(Some(catalog));

            // A concurrent repack installs its pack, then retires this one.
            git(root, &["commit", "--allow-empty", "-qm", "later"])?;
            git(root, &["repack", "-ad"])?;
            let packs = db.objects.sub(b"pack")?;
            assert!(packs.lstat(&pack_name(&name)?)?.is_none());

            let mut writer = pack::write::PackWriter::new(Vec::new(), u64::MAX);
            let reused =
                reader.reuse_selected(&BTreeSet::from([oid]), &mut writer, true, |_, _| {
                    Ok::<_, crate::Error>(())
                })?;
            assert_eq!(reused, BTreeSet::from([oid]), "{hash}");
            assert!(!writer.finish()?.0.is_empty(), "{hash}");
        }
        Ok(())
    }

    /// An unordered scan lists loose objects before it reads a pack. Every
    /// pack is open by then, so a repack that retires them during the scan
    /// neither fails it nor restarts it after rows were reported.
    #[cfg(unix)]
    #[test]
    fn unordered_header_scan_survives_packs_retired_after_its_first_row()
    -> Result<(), Box<dyn std::error::Error>> {
        for hash in ["sha1", "sha256"] {
            let fixture = tempfile::tempdir()?;
            let root = fixture.path();
            packed_commit(root, hash)?;
            git(root, &["commit", "--allow-empty", "-qm", "second"])?;
            git(root, &["repack", "-d"])?;
            git(root, &["commit", "--allow-empty", "-qm", "loose"])?;
            let head = String::from_utf8(git(root, &["rev-parse", "HEAD"])?)?;
            let head = Oid::from_hex(head.trim_end().as_bytes()).map_err(Error::from)?;
            let listed = String::from_utf8(git(
                root,
                &[
                    "cat-file",
                    "--batch-all-objects",
                    "--batch-check=%(objectname)",
                ],
            )?)?;
            let mut expected = BTreeSet::new();
            for line in listed.lines() {
                expected.insert(Oid::from_hex(line.as_bytes()).map_err(Error::from)?);
            }
            // Two commits and their tree in two packs, and one loose commit.
            assert_eq!(expected.len(), 4, "{hash}");
            let dir = root.join(".git/objects/pack");
            let mut files = Vec::new();
            for entry in std::fs::read_dir(&dir)? {
                files.push(entry?.path());
            }
            let packs = files
                .iter()
                .filter(|path| path.extension().is_some_and(|ext| ext == "pack"))
                .count();
            assert_eq!(packs, 2, "{hash}");

            let db = Repository::discover(root)?.object_database()?;
            let mut reader = ReadSession::new(&db);
            let mut seen = BTreeSet::new();
            let scanned = reader.scan_headers::<Error>(
                &BTreeMap::from([(head, 1)]),
                false,
                &mut |header| {
                    if seen.is_empty() {
                        assert_eq!(header.id, head, "{hash}");
                        for file in &files {
                            let _ = std::fs::remove_file(file);
                        }
                    }
                    assert!(seen.insert(header.id), "{hash}: listed twice");
                    Ok(())
                },
            )?;
            assert!(scanned, "{hash}");
            assert!(std::fs::read_dir(&dir)?.next().is_none(), "{hash}");
            assert_eq!(seen, expected, "{hash}");
        }
        Ok(())
    }

    #[test]
    fn persistent_missing_midx_pack_and_malformed_pack_still_fail_closed()
    -> Result<(), Box<dyn std::error::Error>> {
        for hash in ["sha1", "sha256"] {
            let fixture = tempfile::tempdir()?;
            let root = fixture.path();
            let oid = packed_commit(root, hash)?;
            let oid = Oid::from_hex(oid.as_bytes()).map_err(Error::from)?;
            git(root, &["multi-pack-index", "write"])?;

            let db = Repository::discover(root)?.object_database()?;
            let mut catalog = Catalog::open(&db.objects, db.kind)?.ok_or("missing catalog")?;
            let midx = catalog.midx.first_mut().ok_or("missing MIDX")?;
            let (slot, _) = midx.find(oid)?.ok_or("commit absent from MIDX")?;
            let name = pack_name(&catalog.slots[slot].idx_name)?;
            let pack = root
                .join(".git/objects/pack")
                .join(std::str::from_utf8(&name)?);
            let mut bytes = std::fs::read(&pack)?;
            std::fs::rename(&pack, root.join("retired.pack"))?;

            let mut reader = ReadSession::new(&db);
            assert!(matches!(
                reader.read(oid),
                Err(Error::Malformed("missing indexed pack"))
            ));
            assert!(reader.catalog.is_none());

            bytes[0] ^= 1;
            std::fs::write(pack, bytes)?;
            assert!(matches!(
                reader.read(oid),
                Err(Error::Malformed("pack signature"))
            ));
            assert!(reader.catalog.is_some());
        }
        Ok(())
    }

    #[test]
    fn delta_base_cache_enforces_lru_byte_and_entry_caps() {
        reset_odb_perf_counters();
        let mut cache = DeltaBaseCache::with_limits(1024, 3);
        let make = |byte: u8, len: usize| {
            Resolved::from_verified(
                Object {
                    kind: ObjectKind::Blob,
                    data: vec![byte; len],
                },
                None,
            )
        };
        cache.insert((0, 10), &make(1, 300));
        cache.insert((0, 20), &make(2, 300));
        cache.insert((0, 30), &make(3, 300));
        assert_eq!(cache.bytes, 900);
        assert_eq!(cache.index.len(), 3);

        // Touch (0, 10) so (0, 20) becomes LRU.
        assert!(cache.get((0, 10)).is_some());
        // Inserting 300 bytes exceeds both byte cap (1200 > 1024) and entry cap (3).
        cache.insert((0, 40), &make(4, 300));
        assert!(cache.bytes <= 1024);
        assert!(cache.index.len() <= 3);
        assert!(cache.index.contains_key(&(0, 10)));
        assert!(!cache.index.contains_key(&(0, 20)));
        assert!(cache.index.contains_key(&(0, 40)));

        // Oversized entry (> max_bytes) is rejected without evicting existing entries.
        let before = cache.bytes;
        cache.insert((0, 50), &make(5, 2048));
        assert_eq!(cache.bytes, before);
        assert!(!cache.index.contains_key(&(0, 50)));
        assert!(odb_perf_counters().delta_cache_evictions >= 1);
        let mut walked = 0usize;
        let mut cur = cache.head;
        let mut prev = LRU_NONE;
        while cur != LRU_NONE {
            let node = &cache.nodes[cur as usize];
            assert_eq!(node.prev, prev);
            assert_eq!(cache.index.get(&node.key), Some(&cur));
            prev = cur;
            cur = node.next;
            walked += 1;
        }
        assert_eq!(prev, cache.tail);
        assert_eq!(walked, cache.index.len());
    }

    #[test]
    fn expect_long_walk_applies_before_and_after_catalog_open()
    -> Result<(), Box<dyn std::error::Error>> {
        let root = tempfile::tempdir()?;
        let id = loose::object_id(HashKind::Sha1, ObjectKind::Blob, b"hello")?;
        let rows = vec![(id, record(vec![0x35], b"hello")?)];
        let db = header_fixture(root.path(), HashKind::Sha1, &rows)?;

        // Before catalog open.
        let mut before = ReadSession::new(&db);
        before.expect_long_walk();
        let _ = before.read(id)?;
        let catalog = before
            .catalog
            .as_ref()
            .and_then(Option::as_ref)
            .ok_or("catalog missing")?;
        assert!(catalog.long_walk);
        assert_eq!(
            catalog.delta_cache.max_bytes,
            LONG_WALK_DELTA_CACHE_MAX_BYTES
        );
        assert_eq!(
            catalog.delta_cache.max_entries,
            LONG_WALK_DELTA_CACHE_MAX_ENTRIES
        );

        // After catalog open.
        let mut after = ReadSession::new(&db);
        let _ = after.read(id)?;
        after.expect_long_walk();
        let catalog = after
            .catalog
            .as_ref()
            .and_then(Option::as_ref)
            .ok_or("catalog missing")?;
        assert!(catalog.long_walk);
        assert_eq!(
            catalog.delta_cache.max_bytes,
            LONG_WALK_DELTA_CACHE_MAX_BYTES
        );
        assert_eq!(
            catalog.delta_cache.max_entries,
            LONG_WALK_DELTA_CACHE_MAX_ENTRIES
        );

        // Propagation to alternate object databases (both before and after open).
        let alt_root = tempfile::tempdir()?;
        let alt_id = loose::object_id(HashKind::Sha1, ObjectKind::Blob, b"alt-hello")?;
        let alt_rows = vec![(alt_id, record(vec![0x39], b"alt-hello")?)];
        let alt_db =
            std::sync::Arc::new(header_fixture(alt_root.path(), HashKind::Sha1, &alt_rows)?);
        let mut with_alt = ReadSession::new(&db);
        with_alt
            .alternates
            .push(ReadSession::new(std::sync::Arc::clone(&alt_db)));
        with_alt.expect_long_walk();
        assert!(with_alt.alternates[0].long_walk);
        let _ = with_alt.alternates[0].read(alt_id)?;
        let alt_catalog = with_alt.alternates[0]
            .catalog
            .as_ref()
            .and_then(Option::as_ref)
            .ok_or("alternate catalog missing")?;
        assert!(alt_catalog.long_walk);
        assert_eq!(
            alt_catalog.delta_cache.max_bytes,
            LONG_WALK_DELTA_CACHE_MAX_BYTES
        );
        assert_eq!(
            alt_catalog.delta_cache.max_entries,
            LONG_WALK_DELTA_CACHE_MAX_ENTRIES
        );
        Ok(())
    }

    #[test]
    fn oid_bloom_has_zero_false_negatives_for_sha1_and_sha256() -> Result<(), Error> {
        let mut state = 0x517c_c1b7_2722_0a95_u64;
        let mut next_u64 = || {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            state
        };
        for hash in [HashKind::Sha1, HashKind::Sha256] {
            let width = hash.byte_len();
            let mut present = Vec::with_capacity(500);
            let mut bloom = OidBloom::with_capacity(500, PACK_BLOOM_MAX_BYTES);
            for _ in 0..500 {
                let mut raw = [0u8; 32];
                for chunk in raw[..width].chunks_mut(8) {
                    let word = next_u64().to_le_bytes();
                    chunk.copy_from_slice(&word[..chunk.len()]);
                }
                let oid = Oid::from_bytes(hash, &raw[..width])?;
                bloom.insert_bytes(oid.as_bytes());
                present.push(oid);
            }
            for oid in present {
                assert!(bloom.may_contain(oid), "false negative for {oid:?}");
            }
            let mut false_positives = 0usize;
            for _ in 0..2000 {
                let mut raw = [0u8; 32];
                for chunk in raw[..width].chunks_mut(8) {
                    let word = next_u64().to_le_bytes();
                    chunk.copy_from_slice(&word[..chunk.len()]);
                }
                let oid = Oid::from_bytes(hash, &raw[..width])?;
                if bloom.may_contain(oid) {
                    false_positives += 1;
                }
            }
            // At ~16 bits/item with 2 probes, expected FP rate is ~1.4% (< 10%).
            assert!(
                false_positives < 200,
                "unexpectedly high Bloom FP count: {false_positives}/2000"
            );
        }
        Ok(())
    }

    #[test]
    fn shared_window_budget_allocation_never_overshoots_multi_pack_total() {
        // 1. Single large pack uses the full 128 MiB budget.
        let single = allocate_shared_window_budgets(&[512 * 1024 * 1024], 128 * 1024 * 1024);
        assert_eq!(single, vec![128 * 1024 * 1024]);

        // 2. 40 packs of 50 MiB under 128 MiB budget must stay <= 128 MiB (never 320 MiB).
        let forty = vec![50 * 1024 * 1024u64; 40];
        let alloc40 = allocate_shared_window_budgets(&forty, 128 * 1024 * 1024);
        let sum40: usize = alloc40.iter().sum();
        assert!(sum40 <= 128 * 1024 * 1024, "sum40={sum40}");
        assert!(sum40 >= 120 * 1024 * 1024, "underutilized sum40={sum40}");

        // 3. 96 packs under a tight 4 MiB budget (64 windows < 96 packs) must stay <= 4 MiB,
        //    use all 64 windows, and favor the largest packs.
        let ninety_six: Vec<u64> = (1..=96u64).map(|i| i * 1024 * 1024).collect();
        let alloc96 = allocate_shared_window_budgets(&ninety_six, 4 * 1024 * 1024);
        let sum96: usize = alloc96.iter().sum();
        assert_eq!(sum96, 4 * 1024 * 1024);
        assert_eq!(
            alloc96
                .iter()
                .map(|&b| b / pack::SCATTERED_WINDOW_SIZE)
                .sum::<usize>(),
            64
        );
        // Largest pack (index 95) got >= middle >= smallest (index 0).
        assert!(alloc96[95] >= pack::SCATTERED_WINDOW_SIZE);
        assert!(alloc96[95] >= alloc96[0]);
        assert_eq!(alloc96[0], 0);

        // Equal-sized 96 packs under 4 MiB assign 1 window each to 64 packs (exact 4 MiB).
        let equal96 = vec![50 * 1024 * 1024u64; 96];
        let alloc_eq = allocate_shared_window_budgets(&equal96, 4 * 1024 * 1024);
        assert_eq!(alloc_eq.iter().sum::<usize>(), 4 * 1024 * 1024);
        assert_eq!(
            alloc_eq
                .iter()
                .filter(|&&b| b == pack::SCATTERED_WINDOW_SIZE)
                .count(),
            64
        );

        // 4. u64::MAX pack length never overflows or truncates to 0.
        let huge = allocate_shared_window_budgets(&[u64::MAX, 1024 * 1024], 16 * 1024 * 1024);
        let sum_huge: usize = huge.iter().sum();
        assert!(sum_huge <= 16 * 1024 * 1024);
        assert!(huge[0] >= 8 * 1024 * 1024);
    }

    #[test]
    fn classify_packed_kinds_skips_untouched_packs_and_classifies_full_pack()
    -> Result<(), crate::Error> {
        let dir = tempfile::tempdir()?;
        let repo = crate::write::init(dir.path(), &crate::write::InitOptions::default())?;
        let sig = crate::write::Signature {
            name: b"Pack".to_vec(),
            email: b"pack@example.invalid".to_vec(),
            seconds: 1_700_000_000,
            offset_minutes: 0,
        };
        let mut tip = None;
        for step in 0..80usize {
            let body = format!("packed blob payload number {step:04}\n").repeat(8);
            let blob = repo.write_blob(body.as_bytes())?;
            let tree = repo.mktree(
                format!("100644 blob {blob}\tf{step:03}.txt\n").as_bytes(),
                false,
                false,
            )?;
            let req = crate::write::CommitRequest {
                message: format!("p{step}\n").into_bytes(),
                author: sig.clone(),
                committer: sig.clone(),
                allow_empty: false,
            };
            tip = Some(repo.commit_tree(tree, tip.as_slice(), &req)?);
        }
        let head = tip.ok_or_else(|| std::io::Error::other("missing head"))?;
        repo.update_ref(&crate::write::RefUpdate {
            name: b"refs/heads/main".to_vec(),
            new: head,
            expected: crate::write::RefExpectation::MustNotExist,
            log: None,
        })?;
        repo.repack(crate::maintenance::RepackOptions {
            all: true,
            delete: true,
            ..Default::default()
        })?;

        // Write 70 loose objects so `remaining.len() >= 64` enters `classify_packed_kinds`.
        let mut loose_oids = Vec::new();
        for step in 0..70usize {
            let body = format!("loose-only object {step:04}\n");
            loose_oids.push(repo.write_blob(body.as_bytes())?.oid());
        }
        loose_oids.sort_unstable();

        let common = repo.common_anchor()?;
        let db = ObjectDatabase::open(&common, HashKind::Sha1)?;
        let mut read = ReadSession::new(&db);
        let inv = read.pack_inventory(false)?;
        let mut packed_oids: Vec<Oid> = inv.values().flat_map(|r| r.keys().copied()).collect();
        packed_oids.sort_unstable();
        assert!(packed_oids.len() >= 200);

        // 1. Loose-only batch: in-RAM `.idx` probe finds 0 hits and never opens/reads `.pack`.
        reset_odb_perf_counters();
        let mut loose_kinds = vec![None; loose_oids.len()];
        let mut loose_offs = vec![u64::MAX; loose_oids.len()];
        read.classify_packed_kinds(
            &loose_oids,
            |oid| loose_oids.binary_search(&oid).ok().map(|i| i as u32),
            &mut loose_kinds,
            &mut loose_offs,
        )?;
        let perf_loose = odb_perf_counters();
        assert_eq!(perf_loose.pack_window_fills, 0);
        assert_eq!(perf_loose.pack_window_bytes, 0);
        assert_eq!(perf_loose.pack_file_reads, 0);
        assert!(loose_kinds.iter().all(Option::is_none));

        // 2. Tiny subset of packed OIDs (`5 * 16 < 240`): skips sequential pack scan.
        reset_odb_perf_counters();
        let tiny = &packed_oids[..5];
        let mut tiny_kinds = vec![None; tiny.len()];
        let mut tiny_offs = vec![u64::MAX; tiny.len()];
        read.classify_packed_kinds(
            tiny,
            |oid| tiny.binary_search(&oid).ok().map(|i| i as u32),
            &mut tiny_kinds,
            &mut tiny_offs,
        )?;
        let perf_tiny = odb_perf_counters();
        assert_eq!(perf_tiny.pack_window_fills, 0);
        assert_eq!(perf_tiny.pack_file_reads, 0);

        // 3. Full packed batch: scans the pack sequentially and classifies every object.
        reset_odb_perf_counters();
        let mut all_kinds = vec![None; packed_oids.len()];
        let mut all_offs = vec![u64::MAX; packed_oids.len()];
        read.classify_packed_kinds(
            &packed_oids,
            |oid| packed_oids.binary_search(&oid).ok().map(|i| i as u32),
            &mut all_kinds,
            &mut all_offs,
        )?;
        let perf_full = odb_perf_counters();
        assert!(perf_full.pack_window_fills >= 1);
        assert!(all_kinds.iter().all(Option::is_some));
        Ok(())
    }

    #[test]
    fn inspect_pack_bloat_zero_inflation_linear_and_skips_excluded_or_planned()
    -> Result<(), crate::Error> {
        let mut scanned_counts = Vec::new();
        for n in [20usize, 40, 80] {
            let dir = tempfile::tempdir()?;
            let repo = crate::write::init(dir.path(), &crate::write::InitOptions::default())?;
            let sig = crate::write::Signature {
                name: b"Bloat".to_vec(),
                email: b"bloat@example.invalid".to_vec(),
                seconds: 1_700_000_000,
                offset_minutes: 0,
            };
            let mut tip = None;
            for step in 0..n {
                let body = format!("bloat-scan-row-{step:04}\n").repeat(32);
                let blob = repo.write_blob(body.as_bytes())?;
                let tree = repo.mktree(
                    format!("100644 blob {blob}\tfile.txt\n").as_bytes(),
                    false,
                    false,
                )?;
                let req = crate::write::CommitRequest {
                    message: format!("c{step}\n").into_bytes(),
                    author: sig.clone(),
                    committer: sig.clone(),
                    allow_empty: false,
                };
                tip = Some(repo.commit_tree(tree, tip.as_slice(), &req)?);
            }
            let head = tip.ok_or_else(|| std::io::Error::other("missing tip"))?;
            repo.update_ref(&crate::write::RefUpdate {
                name: b"refs/heads/main".to_vec(),
                new: head,
                expected: crate::write::RefExpectation::MustNotExist,
                log: None,
            })?;
            repo.repack(crate::maintenance::RepackOptions {
                all: true,
                delete: true,
                ..Default::default()
            })?;

            let common = repo.common_anchor()?;
            let db = ObjectDatabase::open(&common, HashKind::Sha1)?;
            let mut read = ReadSession::new(&db);
            let inv = read.pack_inventory_checked_trailers()?;
            let eligible: BTreeSet<Vec<u8>> = inv.keys().cloned().collect();
            let total_objects: usize = inv.values().map(BTreeMap::len).sum();
            assert_eq!(eligible.len(), 1);

            // 1. Header-only bloat scan: ZERO object inflations, ZERO delta applies,
            //    ZERO pack_record_reads, exact 1x object count!
            super::super::reset_hotpath_counters();
            reset_odb_perf_counters();
            let report = read.inspect_pack_bloat(&eligible, &BTreeSet::new())?;
            let hot = super::super::hotpath_counters();
            let perf = odb_perf_counters();
            assert_eq!(hot.pack_record_reads, 0, "bloat scan inflated records");
            assert_eq!(hot.object_reads, 0, "bloat scan read full objects");
            assert_eq!(perf.delta_applies, 0, "bloat scan applied deltas");
            assert_eq!(
                perf.pack_window_fills, 0,
                "bloat scan polluted window cache"
            );
            assert_eq!(report.scanned_packs, 1);
            assert_eq!(report.scanned_objects, total_objects as u64);
            assert_eq!(report.commit_count, n as u64);
            scanned_counts.push(report.scanned_objects);

            // 2. Excluded pack: zero packs scanned, zero objects scanned.
            let excluded = read.inspect_pack_bloat(&BTreeSet::new(), &BTreeSet::new())?;
            assert_eq!(excluded.scanned_packs, 0);
            assert_eq!(excluded.scanned_objects, 0);
            assert_eq!(excluded.eligible_pack_bytes, 0);

            // 3. Already-planned pack: skipped with zero header reads while counting pack bytes.
            let pack_hash = idx_oid(
                eligible.iter().next().ok_or(Error::Malformed("pack"))?,
                HashKind::Sha1,
            )?;
            let planned = BTreeSet::from([pack_hash]);
            super::super::reset_hotpath_counters();
            reset_odb_perf_counters();
            let skipped = read.inspect_pack_bloat(&eligible, &planned)?;
            assert_eq!(skipped.scanned_packs, 0);
            assert_eq!(skipped.skipped_planned_packs, 1);
            assert_eq!(skipped.scanned_objects, 0);
            assert_eq!(skipped.eligible_pack_bytes, report.eligible_pack_bytes);
            assert_eq!(super::super::hotpath_counters().pack_record_reads, 0);
            assert_eq!(odb_perf_counters().pack_file_reads, 0);
        }
        // Strictly linear O(n) growth across n / 2n / 4n:
        assert_eq!(scanned_counts[1], scanned_counts[0] * 2);
        assert_eq!(scanned_counts[2], scanned_counts[0] * 4);

        // 4. Large pack (> 9 MiB, above 8 MiB WHOLE_PACK_THRESHOLD) exercises the adaptive
        //    64 KiB / 48-byte positional header scanner with ZERO window fills & ZERO inflations!
        {
            let large_dir = tempfile::tempdir()?;
            let repo = crate::write::init(large_dir.path(), &crate::write::InitOptions::default())?;
            let sig = crate::write::Signature {
                name: b"Media".to_vec(),
                email: b"media@example.invalid".to_vec(),
                seconds: 1_700_000_000,
                offset_minutes: 0,
            };
            let mut rng = 0xfeed_face_cafe_beefu64;
            let mut tree_spec = String::new();
            for i in 0..32usize {
                let mut data = vec![0u8; 300 * 1024];
                for chunk in data.as_chunks_mut::<8>().0 {
                    rng = rng.wrapping_add(0x9e37_79b9_7f4a_7c15);
                    let mut z = rng;
                    z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
                    z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
                    z ^= z >> 31;
                    chunk.copy_from_slice(&z.to_le_bytes());
                }
                let blob = repo.write_blob(&data)?;
                tree_spec.push_str(&format!("100644 blob {blob}\tmedia_{i:02}.mp4\n"));
            }
            let tree = repo.mktree(tree_spec.as_bytes(), false, false)?;
            let commit = repo.commit_tree(
                tree,
                &[],
                &crate::write::CommitRequest {
                    message: b"large media pack\n".to_vec(),
                    author: sig.clone(),
                    committer: sig,
                    allow_empty: false,
                },
            )?;
            repo.update_ref(&crate::write::RefUpdate {
                name: b"refs/heads/main".to_vec(),
                new: commit,
                expected: crate::write::RefExpectation::MustNotExist,
                log: None,
            })?;
            repo.repack(crate::maintenance::RepackOptions {
                all: true,
                delete: true,
                ..Default::default()
            })?;

            let common = repo.common_anchor()?;
            let db = ObjectDatabase::open(&common, HashKind::Sha1)?;
            let mut read = ReadSession::new(&db);
            let inv = read.pack_inventory_checked_trailers()?;
            let eligible: BTreeSet<Vec<u8>> = inv.keys().cloned().collect();
            super::super::reset_hotpath_counters();
            reset_odb_perf_counters();
            let report = read.inspect_pack_bloat(&eligible, &BTreeSet::new())?;
            let hot = super::super::hotpath_counters();
            let perf = odb_perf_counters();
            assert_eq!(report.scanned_packs, 1);
            assert_eq!(report.scanned_objects, 34);
            assert!(report.eligible_pack_bytes > 9 * 1024 * 1024);
            assert!(!report.should_promote(0));
            assert_eq!(hot.pack_record_reads, 0);
            assert_eq!(hot.object_reads, 0);
            assert_eq!(hot.pack_headers, 0);
            assert_eq!(perf.delta_applies, 0);
            assert_eq!(perf.pack_window_fills, 0);
        }
        Ok(())
    }

    #[test]
    fn promisor_loose_fallback_enforces_bounded_session_object_limit()
    -> Result<(), Box<dyn std::error::Error>> {
        for hash in [HashKind::Sha1, HashKind::Sha256] {
            let dir = tempfile::tempdir()?;
            let hash_name = match hash {
                HashKind::Sha1 => "sha1",
                HashKind::Sha256 => "sha256",
            };
            let init = std::process::Command::new("git")
                .current_dir(dir.path())
                .args(["init", "-q", "-b", "main", "--object-format", hash_name])
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .env("GIT_CONFIG_GLOBAL", dir.path().join("no-global"))
                .output()?;
            assert!(init.status.success(), "{init:?}");

            let repo = crate::Repository::discover(dir.path())?;
            let blob_id = repo.write_blob(&vec![b'P'; 2048])?.oid();
            let store_repo = crate::store::Repository::discover(dir.path())?;
            let common = repo.common_anchor()?;
            let mut db = ObjectDatabase::open(&common, hash)?;
            db.promisor = Some(Box::new(store_repo));

            // Both `read_packed` and `read_arc` share `read_after_promisor_prefetch_arc`
            // for post-prefetch loose fallback. A bounded session cap of 1024 bytes MUST
            // fail closed on `read_packed`, `read_arc`, and `read_after_promisor_prefetch_arc`.
            let mut bounded = ReadSession::bounded(&db, 1024);
            let res_packed = bounded.read_packed(blob_id);
            assert!(
                matches!(res_packed, Err(Error::Limit(_))),
                "{hash:?}: read_packed promisor loose fallback bypassed self.object_limit: {res_packed:?}"
            );
            let res_prefetch = bounded.read_after_promisor_prefetch_arc(blob_id);
            assert!(
                matches!(res_prefetch, Err(Error::Limit(_))),
                "{hash:?}: read_after_promisor_prefetch_arc bypassed self.object_limit: {res_prefetch:?}"
            );
            let res_arc = bounded.read_arc(blob_id);
            assert!(
                matches!(res_arc, Err(Error::Limit(_))),
                "{hash:?}: read_arc bypassed self.object_limit: {res_arc:?}"
            );

            // Unbounded session still succeeds through every production path.
            let mut unbounded = ReadSession::new(&db);
            assert_eq!(unbounded.read_packed(blob_id)?.data.len(), 2048);
            assert_eq!(
                unbounded
                    .read_after_promisor_prefetch_arc(blob_id)?
                    .data
                    .len(),
                2048
            );
            assert_eq!(unbounded.read_arc(blob_id)?.data.len(), 2048);
        }
        Ok(())
    }

    /// Helper: write a valid minimal pack + `.idx` containing `blobs` into
    /// `pack_dir`, optionally with a `.promisor` sidecar. Returns `(idx_name, oids)`.
    fn write_fixture_pack(
        pack_dir: &std::path::Path,
        hash: HashKind,
        blobs: &[Vec<u8>],
        promisor: bool,
    ) -> Result<(Vec<u8>, Vec<Oid>), Box<dyn std::error::Error>> {
        use std::io::Write;
        let mut raw = Vec::new();
        let mut stream = pack::PackStream::start(&mut raw, hash, blobs.len())?;
        let mut entries = BTreeMap::new();
        let mut oids = Vec::with_capacity(blobs.len());
        let mut offset = pack::PACK_HEADER;
        for body in blobs {
            let oid = loose::object_id(hash, ObjectKind::Blob, body)?;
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
            let rec = record(hdr, body)?;
            entries.insert(oid, (offset, crc32fast::hash(&rec)));
            stream.write_all(&rec)?;
            offset += rec.len() as u64;
            oids.push(oid);
        }
        let pack_hash = stream.finish()?;
        let idx_bytes = pack::transfer::encode_index(pack_hash, &entries)?;
        let hex = std::str::from_utf8(&pack_hash.to_hex().map_err(Error::from)?)?.to_string();
        let pack_name = format!("pack-{hex}.pack");
        let idx_name = format!("pack-{hex}.idx");
        std::fs::write(pack_dir.join(&pack_name), &raw)?;
        std::fs::write(pack_dir.join(&idx_name), &idx_bytes)?;
        if promisor {
            std::fs::write(pack_dir.join(format!("pack-{hex}.promisor")), b"")?;
        }
        Ok((idx_name.into_bytes(), oids))
    }

    #[test]
    fn over_96_packs_reads_without_and_with_midx_and_matches_c_git()
    -> Result<(), Box<dyn std::error::Error>> {
        for hash in [HashKind::Sha1, HashKind::Sha256] {
            let hash_name = match hash {
                HashKind::Sha1 => "sha1",
                HashKind::Sha256 => "sha256",
            };
            let dir = tempfile::tempdir()?;
            let root = dir.path();
            git(
                root,
                &["init", "-q", "-b", "main", "--object-format", hash_name],
            )?;
            let pack_dir = root.join(".git/objects/pack");
            std::fs::create_dir_all(&pack_dir)?;

            // 1 larger base pack (60 blobs) + 111 tiny promisor packs (1 blob each) = 112 packs (> 96!).
            let base_blobs: Vec<Vec<u8>> = (0..60u32)
                .map(|i| format!("base-pack-blob-{i:04}-payload").into_bytes())
                .collect();
            let (base_idx, base_oids) = write_fixture_pack(&pack_dir, hash, &base_blobs, false)?;
            let mut promisor_oids = Vec::with_capacity(111);
            for p in 0..111u32 {
                let body = format!("promisor-pack-{p:04}-blob").into_bytes();
                let (_, oids) = write_fixture_pack(&pack_dir, hash, &[body], true)?;
                promisor_oids.push(oids[0]);
            }

            let db = Repository::discover(root)?.object_database()?;
            // 1. Without MIDX: >96 packs open cleanly, largest base pack is probed first.
            let mut catalog = Catalog::open_points(&db.objects, db.kind)?.ok_or("catalog")?;
            assert_eq!(catalog.slots.len(), 112);
            assert!(catalog.midx.is_empty());
            assert_eq!(catalog.slots[catalog.probe_order[0]].idx_name, base_idx);

            let before = catalog.probes;
            assert!(catalog.lookup(base_oids[0]).map_err(Error::from)?.is_some());
            assert_eq!(catalog.probes - before, 1, "base pack must hit on probe #1");

            // Reading every promisor pack and base pack succeeds with bounded open FDs.
            let mut session = ReadSession::new(&db);
            for (i, &oid) in base_oids.iter().take(5).enumerate() {
                let obj = session.read(oid)?;
                assert_eq!(obj.data, base_blobs[i]);
            }
            for (p, &oid) in promisor_oids.iter().enumerate() {
                let obj = session.read(oid)?;
                assert_eq!(obj.data, format!("promisor-pack-{p:04}-blob").into_bytes());
                // Spot-check black-box C Git parity.
                if p % 25 == 0 {
                    let hex = std::str::from_utf8(&oid.to_hex().map_err(Error::from)?)?.to_string();
                    let expected = git(root, &["cat-file", "blob", &hex])?;
                    assert_eq!(obj.data, expected);
                }
            }
            let open_packs = session
                .catalog
                .as_ref()
                .and_then(Option::as_ref)
                .map(|c| c.slots.iter().filter(|s| s.pack.is_some()).count())
                .unwrap_or(0);
            assert!(
                open_packs <= OPEN_PACK_LIMIT,
                "open pack handles exceeded cap: {open_packs}"
            );
            assert_eq!(session.local_packed_count()?, 60 + 111);
            assert!(session.disk_size(promisor_oids[110])?.is_some());
            let sample_hex = promisor_oids[55].to_hex().map_err(Error::from)?;
            assert_eq!(
                session.resolve_prefix(&sample_hex[..10])?,
                Some(promisor_oids[55])
            );

            // 2. With MIDX covering all 112 packs: probe_order is empty (0 uncovered probes!).
            git(root, &["multi-pack-index", "write"])?;
            let mut midx_cat = Catalog::open_points(&db.objects, db.kind)?.ok_or("midx catalog")?;
            assert_eq!(midx_cat.slots.len(), 112);
            assert_eq!(midx_cat.midx.len(), 1);
            assert!(midx_cat.probe_order.is_empty());
            let before = midx_cat.probes;
            assert!(
                midx_cat
                    .lookup(promisor_oids[110])
                    .map_err(Error::from)?
                    .is_some()
            );
            let absent = loose::object_id(hash, ObjectKind::Blob, b"absent-object")?;
            assert!(midx_cat.lookup(absent).map_err(Error::from)?.is_none());
            assert_eq!(
                midx_cat.probes - before,
                0,
                "MIDX misses must not re-probe covered slots"
            );

            // 3. Add 2 uncovered packs on top of the MIDX: probe_order holds ONLY the 2 new packs.
            let mut extra_oids = Vec::new();
            for e in 0..2u32 {
                let body = format!("uncovered-extra-{e}").into_bytes();
                let (_, oids) = write_fixture_pack(&pack_dir, hash, &[body], true)?;
                extra_oids.push(oids[0]);
            }
            let mixed_cat = Catalog::open_points(&db.objects, db.kind)?.ok_or("mixed catalog")?;
            assert_eq!(mixed_cat.slots.len(), 114);
            assert_eq!(mixed_cat.midx_covered_slots, 112);
            assert_eq!(mixed_cat.probe_order.len(), 2);
            let mut mixed_session = ReadSession::new(&db);
            assert_eq!(
                mixed_session.read(extra_oids[1])?.data,
                b"uncovered-extra-1"
            );
            assert_eq!(mixed_session.read(base_oids[10])?.data, base_blobs[10]);
            assert_eq!(mixed_session.local_packed_count()?, 60 + 111 + 2);
        }
        Ok(())
    }

    #[test]
    fn multi_pack_scaling_n_2n_4n_with_midx_and_base_pack_first()
    -> Result<(), Box<dyn std::error::Error>> {
        let mut base_probes = Vec::new();
        let mut cold_eager_points = Vec::new();
        let mut midx_hit_probes = Vec::new();
        let mut midx_miss_probes = Vec::new();
        for &n_small in &[32usize, 64, 128] {
            let dir = tempfile::tempdir()?;
            let root = dir.path();
            git(root, &["init", "-q", "-b", "main"])?;
            let pack_dir = root.join(".git/objects/pack");
            std::fs::create_dir_all(&pack_dir)?;
            let base_blobs: Vec<Vec<u8>> = (0..40usize)
                .map(|i| format!("scale-base-{n_small}-{i:04}").into_bytes())
                .collect();
            let (base_idx, base_oids) =
                write_fixture_pack(&pack_dir, HashKind::Sha1, &base_blobs, false)?;
            let mut last_small_oid = base_oids[0];
            for p in 0..n_small {
                let body = format!("scale-small-{n_small}-{p:04}").into_bytes();
                let (_, oids) = write_fixture_pack(&pack_dir, HashKind::Sha1, &[body], true)?;
                last_small_oid = oids[0];
            }
            let db = Repository::discover(root)?.object_database()?;
            // Cold open without MIDX: non-promisor base pack is prioritized via
            // zero-syscall `readdir` sidecars and eager stat+open is capped at 16.
            let mut cat = Catalog::open_points(&db.objects, db.kind)?.ok_or("cat")?;
            assert_eq!(cat.slots[cat.probe_order[0]].idx_name, base_idx);
            cold_eager_points.push(cat.recent_points.len());
            let b0 = cat.probes;
            assert!(cat.lookup(base_oids[7]).map_err(Error::from)?.is_some());
            base_probes.push(cat.probes - b0);

            git(root, &["multi-pack-index", "write"])?;
            let mut mcat = Catalog::open_points(&db.objects, db.kind)?.ok_or("mcat")?;
            assert!(mcat.probe_order.is_empty());
            let m0 = mcat.probes;
            assert!(mcat.lookup(last_small_oid).map_err(Error::from)?.is_some());
            midx_hit_probes.push(mcat.probes - m0);
            let absent = loose::object_id(HashKind::Sha1, ObjectKind::Blob, b"miss-scale")?;
            let m1 = mcat.probes;
            assert!(mcat.lookup(absent).map_err(Error::from)?.is_none());
            midx_miss_probes.push(mcat.probes - m1);
        }
        // Strictly O(1) across n=32, 2n=64, 4n=128 packs!
        assert_eq!(base_probes, [1, 1, 1]);
        assert!(cold_eager_points.iter().all(|&n| n <= 16));
        assert_eq!(midx_hit_probes, [0, 0, 0]);
        assert_eq!(midx_miss_probes, [0, 0, 0]);
        Ok(())
    }

    #[test]
    fn point_midx_catalog_handles_large_multi_pack_midx_and_lru_caps_fds()
    -> Result<(), Box<dyn std::error::Error>> {
        // 6 packs × 7,000 tiny blobs = 42,000 objects -> ~1.18 MiB standalone MIDX (> 1 MiB)
        // AND each `.idx` is ~196 KiB (> 64 KiB INDEX_POINT_THRESHOLD)!
        let dir = tempfile::tempdir()?;
        let root = dir.path();
        git(root, &["init", "-q", "-b", "main"])?;
        let pack_dir = root.join(".git/objects/pack");
        std::fs::create_dir_all(&pack_dir)?;
        let mut pack_samples = Vec::new();
        for p in 0..6u32 {
            let blobs: Vec<Vec<u8>> = (0..7_000u32)
                .map(|i| format!("p{p}-i{i}").into_bytes())
                .collect();
            let (_, oids) = write_fixture_pack(&pack_dir, HashKind::Sha1, &blobs, false)?;
            pack_samples.push((oids[0], blobs[0].clone(), oids[3500], blobs[3500].clone()));
        }
        git(root, &["multi-pack-index", "write"])?;
        let midx_len = std::fs::metadata(pack_dir.join("multi-pack-index"))?.len();
        assert!(
            midx_len >= MIDX_POINT_THRESHOLD,
            "expected >= 1 MiB MIDX, got {midx_len}"
        );

        let db = Repository::discover(root)?.object_database()?;
        let mut session = ReadSession::new(&db);
        // Trigger Catalog::open_points via a point read.
        assert_eq!(session.read(pack_samples[0].0)?.data, pack_samples[0].1);
        {
            let cat = session
                .catalog
                .as_ref()
                .and_then(Option::as_ref)
                .ok_or("missing catalog")?;
            assert_eq!(cat.midx.len(), 1);
            assert!(
                cat.midx[0].is_point(),
                "expected PointMidx for >=1 MiB 6-pack MIDX"
            );
            assert!(cat.probe_order.is_empty());
            // Large `.idx` files must NEVER be loaded into full RAM `Index` on point reads.
            assert!(cat.slots.iter().all(|s| s.index.is_none()));
        }
        // Tighten open_limit to 2 and read across all 6 packs in round-robin order:
        // both `.pack` LRU and `PointIndex` LRU must stay strictly <= 2 and never
        // double-charge `point_budget` across evictions.
        let initial_budget = {
            let cat = session
                .catalog
                .as_mut()
                .and_then(Option::as_mut)
                .ok_or("missing catalog")?;
            cat.open_limit = 2;
            cat.point_budget
        };
        for _round in 0..3 {
            for (oid_a, body_a, oid_b, body_b) in &pack_samples {
                assert_eq!(session.read(*oid_a)?.data, *body_a);
                assert_eq!(session.read(*oid_b)?.data, *body_b);
                let cat = session
                    .catalog
                    .as_ref()
                    .and_then(Option::as_ref)
                    .ok_or("missing catalog")?;
                let open_points = cat.slots.iter().filter(|s| s.point.is_some()).count();
                let open_packs = cat.slots.iter().filter(|s| s.pack.is_some()).count();
                assert!(open_points <= 2, "open_points={open_points}");
                assert!(open_packs <= 2, "open_packs={open_packs}");
                assert!(cat.recent_points.len() <= 2);
                assert!(cat.slots.iter().all(|s| s.index.is_none()));
            }
        }
        let budget_after_round3 = session
            .catalog
            .as_ref()
            .and_then(Option::as_ref)
            .ok_or("missing catalog")?
            .point_budget;
        // One extra round must charge zero additional `point_budget` (all 6 slots already charged).
        for (oid_a, body_a, _, _) in &pack_samples {
            assert_eq!(session.read(*oid_a)?.data, *body_a);
        }
        let budget_after_round4 = session
            .catalog
            .as_ref()
            .and_then(Option::as_ref)
            .ok_or("missing catalog")?
            .point_budget;
        assert!(budget_after_round3 < initial_budget);
        assert_eq!(budget_after_round4, budget_after_round3);

        // Verify auto_abbrev, prefix, header, contains, disk_size, and batch_locate on PointMidx!
        assert_eq!(session.local_packed_count()?, 42_000);
        let sample_oid = pack_samples[4].2;
        assert!(session.contains_local(sample_oid)?);
        assert_eq!(
            session.read_header(sample_oid)?,
            (ObjectKind::Blob, pack_samples[4].3.len() as u64)
        );
        assert!(session.disk_size(sample_oid)?.is_some());
        let hex = sample_oid.to_hex().map_err(Error::from)?;
        assert_eq!(session.resolve_prefix(&hex[..12])?, Some(sample_oid));

        let batch_ids: Vec<Oid> = pack_samples.iter().map(|s| s.2).collect();
        let located = session.batch_locate_packed_for_read(&batch_ids)?;
        assert!(located.iter().all(Option::is_some));

        #[cfg(unix)]
        {
            session.expect_long_walk();
            let mut forked = session.connectivity_reader();
            for (oid_a, body_a, _, _) in &pack_samples {
                assert_eq!(forked.read(*oid_a)?.data, *body_a);
            }
        }
        Ok(())
    }

    /// Audit 1 (model-based-bug-hunt): seeded SplitMix64 randomized scenarios
    /// across SHA-1/SHA-256, 1..=110 packs, v1/v2 MIDX, incremental MIDX
    /// chains, uncovered packs on top of MIDX, duplicate OIDs across packs,
    /// tight FD LRU limits, and mixed point/batch/prefix/header/disk-size
    /// queries compared against an independent BTreeMap oracle + black-box C Git.
    #[test]
    fn mbt_point_midx_and_multi_pack_catalog_oracle() -> Result<(), Box<dyn std::error::Error>> {
        fn splitmix64(state: &mut u64) -> u64 {
            *state = state.wrapping_add(0x9e37_79b9_7f4a_7c15);
            let mut z = *state;
            z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
            z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
            z ^ (z >> 31)
        }
        let runs: usize = std::env::var("RGIT_MBT_RUNS")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(12);
        for seed in 0..runs {
            let mut rng = 0xc0de_5eed_0000_0001u64 ^ (seed as u64).wrapping_mul(0x9e37_79b9);
            let hash = if splitmix64(&mut rng).is_multiple_of(2) {
                HashKind::Sha1
            } else {
                HashKind::Sha256
            };
            let hash_name = match hash {
                HashKind::Sha1 => "sha1",
                HashKind::Sha256 => "sha256",
            };
            let dir = tempfile::tempdir()?;
            let root = dir.path();
            git(
                root,
                &["init", "-q", "-b", "main", "--object-format", hash_name],
            )?;
            let pack_dir = root.join(".git/objects/pack");
            std::fs::create_dir_all(&pack_dir)?;

            // Mix small pack counts (2..8), mid pack counts (12..25), and >96 pack counts.
            let n_packs = match seed % 4 {
                0 => 2 + (splitmix64(&mut rng) as usize % 5),
                1 => 10 + (splitmix64(&mut rng) as usize % 12),
                2 => 98 + (splitmix64(&mut rng) as usize % 10),
                _ => 5 + (splitmix64(&mut rng) as usize % 8),
            };
            let midx_mode = seed % 4; // 0: none, 1: v1 MIDX, 2: v2 MIDX + uncovered, 3: 2-layer chain
            let mut oracle: BTreeMap<Oid, Vec<u8>> = BTreeMap::new();
            let mut all_oids: Vec<Oid> = Vec::new();
            let mut pack_inventories: Vec<(Vec<u8>, BTreeMap<Oid, u64>)> = Vec::new();
            let shared_body = format!("shared-dup-seed-{seed}").into_bytes();

            for p in 0..n_packs {
                let n_blobs = if p == 0 {
                    8 + (splitmix64(&mut rng) as usize % 8)
                } else {
                    1 + (splitmix64(&mut rng) as usize % 3)
                };
                let mut blobs = Vec::with_capacity(n_blobs + 1);
                for b in 0..n_blobs {
                    let payload =
                        format!("mbt-s{seed}-p{p}-b{b}-{:016x}", splitmix64(&mut rng)).into_bytes();
                    blobs.push(payload);
                }
                if p == 0 || (p == n_packs - 1 && splitmix64(&mut rng).is_multiple_of(2)) {
                    blobs.push(shared_body.clone());
                }
                let (idx_name, oids) = write_fixture_pack(&pack_dir, hash, &blobs, p > 0)?;
                let mut inv_rows = BTreeMap::new();
                for (oid, body) in oids.into_iter().zip(blobs) {
                    oracle.insert(oid, body);
                    all_oids.push(oid);
                    inv_rows.insert(oid, pack::PACK_HEADER);
                }
                // Read exact offsets from parsed index for synthetic chain encoding.
                let anchor = Anchor::open(&pack_dir, crate::fsx::Root::CommonDir)?;
                let raw_idx =
                    pack::read_index(&anchor, &idx_name, hash, PACK_INDEX_LIMIT)?.ok_or("idx")?;
                let parsed = Index::parse(hash, raw_idx)?;
                inv_rows.clear();
                for row in parsed.rows() {
                    let (id, off) = row?;
                    inv_rows.insert(id, off);
                }
                pack_inventories.push((idx_name, inv_rows));
            }
            all_oids.sort_unstable();
            all_oids.dedup();

            match midx_mode {
                0 => {}
                1 => {
                    git(root, &["multi-pack-index", "write"])?;
                }
                2 => {
                    // Encode v2 MIDX covering all but last 2 packs.
                    let cover = n_packs.saturating_sub(2).max(1);
                    let mut inv = BTreeMap::new();
                    for (name, rows) in &pack_inventories[..cover] {
                        inv.insert(name.clone(), rows.clone());
                    }
                    let raw = crate::store::midx::encode_v2(hash, &inv)?;
                    std::fs::write(pack_dir.join("multi-pack-index"), raw)?;
                }
                _ => {
                    // 2-layer incremental MIDX chain + 1 uncovered pack when n_packs >= 3.
                    let mid = (n_packs / 2).max(1);
                    let cover2 = n_packs.saturating_sub(1).max(mid);
                    let mut inv1 = BTreeMap::new();
                    for (name, rows) in &pack_inventories[..mid] {
                        inv1.insert(name.clone(), rows.clone());
                    }
                    let layer1 = crate::store::midx::encode_v2(hash, &inv1)?;
                    let c1 = Oid::from_bytes(hash, &layer1[layer1.len() - hash.byte_len()..])
                        .map_err(Error::from)?;
                    let mut inv2 = BTreeMap::new();
                    for (name, rows) in &pack_inventories[mid..cover2] {
                        inv2.insert(name.clone(), rows.clone());
                    }
                    let midx_dir = pack_dir.join("multi-pack-index.d");
                    std::fs::create_dir_all(&midx_dir)?;
                    let h1 = String::from_utf8(c1.to_hex().map_err(Error::from)?)?;
                    std::fs::write(
                        midx_dir.join(format!("multi-pack-index-{h1}.midx")),
                        &layer1,
                    )?;
                    let mut chain = format!("{h1}\n");
                    if !inv2.is_empty() {
                        let layer2 = crate::store::midx::encode_v2(hash, &inv2)?;
                        let c2 = Oid::from_bytes(hash, &layer2[layer2.len() - hash.byte_len()..])
                            .map_err(Error::from)?;
                        let h2 = String::from_utf8(c2.to_hex().map_err(Error::from)?)?;
                        std::fs::write(
                            midx_dir.join(format!("multi-pack-index-{h2}.midx")),
                            &layer2,
                        )?;
                        chain.push_str(&format!("{h2}\n"));
                    }
                    std::fs::write(midx_dir.join("multi-pack-index-chain"), chain)?;
                }
            }

            let db = Repository::discover(root)?.object_database()?;
            let mut session = ReadSession::new(&db);
            // Force tight FD LRU on half the seeds to stress eviction/reopen.
            let _ = session.read(all_oids[0])?;
            if seed % 2 == 1
                && let Some(Some(cat)) = session.catalog.as_mut()
            {
                cat.open_limit = 2;
            }

            // Sample queries against oracle: hits, misses, headers, contains, disk_size, prefix, batch.
            let sample_count = all_oids.len().min(32);
            let mut batch_ids = Vec::with_capacity(sample_count + 2);
            for _ in 0..sample_count {
                let idx = (splitmix64(&mut rng) as usize) % all_oids.len();
                let oid = all_oids[idx];
                let expected = &oracle[&oid];
                assert_eq!(
                    session.read(oid)?.data,
                    *expected,
                    "seed={seed} hash={hash_name} midx_mode={midx_mode} oid={oid:?}"
                );
                assert_eq!(
                    session.read_header(oid)?,
                    (ObjectKind::Blob, expected.len() as u64),
                    "seed={seed}"
                );
                assert!(session.contains_local(oid)?, "seed={seed}");
                assert!(session.disk_size(oid)?.is_some(), "seed={seed}");
                batch_ids.push(oid);
            }
            let absent = loose::object_id(hash, ObjectKind::Blob, b"mbt-absent-sentinel")?;
            assert!(!session.contains_local(absent)?, "seed={seed}");
            assert!(matches!(session.read(absent), Err(Error::MissingObject(_))));
            assert_eq!(session.disk_size(absent)?, None);
            batch_ids.push(absent);

            let located = session.batch_locate_packed_for_read(&batch_ids)?;
            for (oid, loc) in batch_ids.iter().zip(located) {
                assert_eq!(
                    loc.is_some(),
                    oracle.contains_key(oid),
                    "seed={seed} batch_locate mismatch for {oid:?}"
                );
            }

            // Prefix lookup matches unique OID.
            let pref_oid = all_oids[all_oids.len() / 2];
            let hex = pref_oid.to_hex().map_err(Error::from)?;
            assert_eq!(session.resolve_prefix(&hex[..12])?, Some(pref_oid));

            // Spot-check black-box C Git parity on non-chain or valid-MIDX seeds.
            if midx_mode <= 1 {
                let hex_str = std::str::from_utf8(&hex)?;
                assert_eq!(
                    git(root, &["cat-file", "blob", hex_str])?,
                    oracle[&pref_oid],
                    "seed={seed} C Git parity"
                );
            }
        }
        Ok(())
    }

    /// Audit 3 (DST): replayable concurrent pack/MIDX retirement schedules
    /// exercising real `>= 1 MiB` `PointMidx` retirement, covered `.pack`
    /// retirement after `PointMidx` lookup + `PointIndex` LRU eviction, and
    /// persistent missing pack fail-closed behavior.
    #[test]
    fn dst_point_midx_and_lru_concurrent_retirement_schedules()
    -> Result<(), Box<dyn std::error::Error>> {
        for hash in [HashKind::Sha1, HashKind::Sha256] {
            let hash_name = match hash {
                HashKind::Sha1 => "sha1",
                HashKind::Sha256 => "sha256",
            };
            // 6 packs × 7,000 blobs = 42,000 rows -> >= 1 MiB MIDX for both SHA-1 & SHA-256
            // AND each `.idx` is >= 196 KiB (>= 64 KiB INDEX_POINT_THRESHOLD)!
            let dir = tempfile::tempdir()?;
            let root = dir.path();
            git(
                root,
                &["init", "-q", "-b", "main", "--object-format", hash_name],
            )?;
            let pack_dir = root.join(".git/objects/pack");
            std::fs::create_dir_all(&pack_dir)?;
            let mut pack_oids = Vec::new();
            let mut pack_idx_names = Vec::new();
            for p in 0..6u32 {
                let blobs: Vec<Vec<u8>> = (0..7_000u32)
                    .map(|i| format!("dst-{hash_name}-p{p}-i{i:04}").into_bytes())
                    .collect();
                let (idx_name, oids) = write_fixture_pack(&pack_dir, hash, &blobs, false)?;
                let idx_len =
                    std::fs::metadata(pack_dir.join(std::str::from_utf8(&idx_name)?))?.len();
                assert!(
                    idx_len >= INDEX_POINT_THRESHOLD,
                    "expected >=64 KiB idx, got {idx_len}"
                );
                pack_idx_names.push(idx_name);
                pack_oids.push((oids[0], blobs[0].clone()));
            }
            git(root, &["multi-pack-index", "write"])?;
            let midx_len = std::fs::metadata(pack_dir.join("multi-pack-index"))?.len();
            assert!(
                midx_len >= MIDX_POINT_THRESHOLD,
                "{hash_name}: expected >=1 MiB MIDX, got {midx_len}"
            );

            let db = Repository::discover(root)?.object_database()?;

            // Schedule 1: Real `multi-pack-index` disappears between `lstat` and
            // `PointMidx::open` while a replacement pack/MIDX is published.
            {
                let mut opens = 0usize;
                let mut session = ReadSession::new(&db);
                session.catalog_read(
                    |objects, h| {
                        opens += 1;
                        if opens == 1 {
                            let packs = objects.sub(b"pack")?;
                            // Remove the real `multi-pack-index` just before `PointMidx::open`.
                            let midx_path = pack_dir.join("multi-pack-index");
                            let backup = root.join("midx-backup");
                            std::fs::rename(&midx_path, &backup)?;
                            let mut b = pack::MAX_POSITIONAL_INDEX_BYTES;
                            let res = crate::store::midx::PointMidx::open(
                                &packs,
                                b"multi-pack-index",
                                h,
                                PACK_LIMIT,
                                None,
                                &mut b,
                            );
                            // Restore the published replacement before retry.
                            std::fs::rename(&backup, &midx_path)?;
                            let _ = res?;
                        }
                        Catalog::open_points(objects, h)
                    },
                    |_, cat| {
                        let cat = cat.ok_or(Error::Malformed("cat"))?;
                        assert!(cat.midx[0].is_point(), "{hash_name}: expected PointMidx");
                        assert!(cat.lookup(pack_oids[0].0)?.is_some());
                        Ok(())
                    },
                )?;
                assert_eq!(
                    opens, 2,
                    "{hash_name}: Schedule 1 must reload cleanly when PointMidx disappears"
                );
            }

            // Schedule 2: Active `PointMidx` + `PointIndex` LRU evicts slot 0 (`open_limit = 1`),
            // then a concurrent repack replaces all 6 packs with 1 combined pack + fresh MIDX!
            {
                let mut session = ReadSession::new(&db);
                assert_eq!(session.read(pack_oids[0].0)?.data, pack_oids[0].1);
                {
                    let cat = session
                        .catalog
                        .as_mut()
                        .and_then(Option::as_mut)
                        .ok_or("cat")?;
                    assert!(cat.midx[0].is_point(), "{hash_name}: expected PointMidx");
                    cat.open_limit = 1;
                }
                assert_eq!(session.read(pack_oids[1].0)?.data, pack_oids[1].1);
                {
                    let cat = session
                        .catalog
                        .as_ref()
                        .and_then(Option::as_ref)
                        .ok_or("cat")?;
                    assert!(cat.slots.iter().filter(|s| s.point.is_some()).count() <= 1);
                    assert!(cat.slots.iter().filter(|s| s.pack.is_some()).count() <= 1);
                }

                let mut all_blobs = Vec::new();
                for p in 0..6u32 {
                    for i in 0..7_000u32 {
                        all_blobs.push(format!("dst-{hash_name}-p{p}-i{i:04}").into_bytes());
                    }
                }
                let (merged_idx, _) = write_fixture_pack(&pack_dir, hash, &all_blobs, false)?;
                for old_idx in &pack_idx_names {
                    let old_idx_s = std::str::from_utf8(old_idx)?;
                    let old_pack_s = String::from_utf8(pack_name(old_idx)?)?;
                    std::fs::remove_file(pack_dir.join(old_idx_s))?;
                    std::fs::remove_file(pack_dir.join(old_pack_s))?;
                }
                let _ = std::fs::remove_file(pack_dir.join("multi-pack-index"));
                git(root, &["multi-pack-index", "write"])?;

                assert_eq!(
                    session.read(pack_oids[0].0)?.data,
                    pack_oids[0].1,
                    "{hash_name}: Schedule 2 PointMidx + LRU eviction + repack must reload"
                );
                assert_eq!(session.read(pack_oids[5].0)?.data, pack_oids[5].1);

                // Schedule 3: Persistently remove the covered `.pack` -> must fail closed!
                let merged_pack = String::from_utf8(pack_name(&merged_idx)?)?;
                std::fs::remove_file(pack_dir.join(&merged_pack))?;
                let mut missing_session = ReadSession::new(&db);
                assert!(matches!(
                    missing_session.read(pack_oids[0].0),
                    Err(Error::Malformed("missing indexed pack"))
                ));
            }
        }
        Ok(())
    }

    /// Review regressions covering Findings #2, #6, #8, #9, and #10:
    /// - MIDX hits on >=64 KiB `.idx` preserve CRC for `reuse_sparse` & `positional_record` (#2)
    /// - MIDX-only packs (no physical `.idx`) are cleanly excluded from `reuse_sparse` (#9)
    /// - MIDX-published `.tmp-<digits>-pack-<hash>.idx` works through `PointIndex` & `Pack::open_indexed` (#8)
    /// - Bloom-skip + miss merge in `resolve_packed_headers_sorted` preserves OID sort order (#10)
    /// - Multi-layer `PointMidx` chains bound open FDs under `open_limit` (#6)
    #[test]
    fn review_regressions_crc_reuse_tmp_name_bloom_order_and_midx_chain_lru()
    -> Result<(), Box<dyn std::error::Error>> {
        // 1. Findings #2 & #9: >=1 MiB PointMidx with >=64 KiB `.idx` preserves CRC for reuse_sparse,
        //    and removing one pack's `.idx` (MIDX-only) skips it cleanly without `missing pack entry CRC`.
        {
            let dir = tempfile::tempdir()?;
            let root = dir.path();
            git(root, &["init", "-q", "-b", "main"])?;
            let pack_dir = root.join(".git/objects/pack");
            std::fs::create_dir_all(&pack_dir)?;
            let mut pack_info = Vec::new();
            for p in 0..6u32 {
                let blobs: Vec<Vec<u8>> = (0..7_000u32)
                    .map(|i| format!("crc-p{p}-i{i:04}").into_bytes())
                    .collect();
                let (idx_name, oids) =
                    write_fixture_pack(&pack_dir, HashKind::Sha1, &blobs, false)?;
                pack_info.push((idx_name, oids[0], oids[10]));
            }
            git(root, &["multi-pack-index", "write"])?;
            let db = Repository::discover(root)?.object_database()?;
            let mut session = ReadSession::new(&db);
            assert!(session.positional_record(pack_info[0].1)?);
            let mut writer = pack::write::PackWriter::new(Vec::new(), u64::MAX);
            let reused = session.reuse_selected(
                &BTreeSet::from([pack_info[0].1, pack_info[3].1]),
                &mut writer,
                true,
                |_, _| Ok::<_, crate::Error>(()),
            )?;
            assert_eq!(reused, BTreeSet::from([pack_info[0].1, pack_info[3].1]));
            assert!(!writer.finish()?.0.is_empty());

            // Now remove pack 0's physical `.idx` so it becomes MIDX-only (#9):
            // `reuse_sparse` must cleanly skip pack 0's object (leaving it for normal emission)
            // while still reusing pack 3's object that HAS a physical `.idx` CRC!
            let p0_idx = std::str::from_utf8(&pack_info[0].0)?;
            std::fs::remove_file(pack_dir.join(p0_idx))?;
            let mut midx_only_session = ReadSession::new(&db);
            let mut writer2 = pack::write::PackWriter::new(Vec::new(), u64::MAX);
            let reused2 = midx_only_session.reuse_selected(
                &BTreeSet::from([pack_info[0].1, pack_info[3].1]),
                &mut writer2,
                true,
                |_, _| Ok::<_, crate::Error>(()),
            )?;
            assert_eq!(reused2, BTreeSet::from([pack_info[3].1]));
            assert_eq!(
                midx_only_session.read(pack_info[0].1)?.data,
                b"crc-p0-i0000"
            );
        }

        // 2. Finding #8: MIDX-published `.tmp-<digits>-pack-<hash>.idx` (>= 64 KiB) opens cleanly
        //    through `PointIndex::open` + `Pack::open_indexed`, while unpublished `.tmp-*` is ignored.
        {
            let dir = tempfile::tempdir()?;
            let root = dir.path();
            git(root, &["init", "-q", "-b", "main"])?;
            let pack_dir = root.join(".git/objects/pack");
            std::fs::create_dir_all(&pack_dir)?;
            let blobs: Vec<Vec<u8>> = (0..2_600u32)
                .map(|i| format!("tmp-pack-blob-{i:04}").into_bytes())
                .collect();
            let (orig_idx, oids) = write_fixture_pack(&pack_dir, HashKind::Sha1, &blobs, false)?;
            let orig_idx_s = std::str::from_utf8(&orig_idx)?;
            let orig_pack_s = String::from_utf8(pack_name(&orig_idx)?)?;
            let tmp_idx_s = format!(".tmp-12345-{orig_idx_s}");
            let tmp_pack_s = format!(".tmp-12345-{orig_pack_s}");
            std::fs::rename(pack_dir.join(orig_idx_s), pack_dir.join(&tmp_idx_s))?;
            std::fs::rename(pack_dir.join(&orig_pack_s), pack_dir.join(&tmp_pack_s))?;
            // Also plant an unrelated unpublished `.tmp-*` file that must stay ignored.
            std::fs::write(
                pack_dir.join(".tmp-99999-pack-0000000000000000000000000000000000000000.idx"),
                b"junk",
            )?;

            // Build a MIDX publishing `.tmp-12345-pack-<hash>.idx`.
            let anchor = Anchor::open(&pack_dir, crate::fsx::Root::CommonDir)?;
            let raw_idx = pack::read_index(
                &anchor,
                tmp_idx_s.as_bytes(),
                HashKind::Sha1,
                PACK_INDEX_LIMIT,
            )?
            .ok_or("tmp idx")?;
            let parsed = Index::parse(HashKind::Sha1, raw_idx)?;
            let rows: BTreeMap<Oid, u64> = parsed.rows().collect::<Result<_, _>>()?;
            let inv = BTreeMap::from([(tmp_idx_s.as_bytes().to_vec(), rows)]);
            let midx_bytes = crate::store::midx::encode(HashKind::Sha1, &inv)?;
            std::fs::write(pack_dir.join("multi-pack-index"), midx_bytes)?;

            let db = Repository::discover(root)?.object_database()?;
            let mut session = ReadSession::new(&db);
            assert_eq!(session.read(oids[42])?.data, blobs[42]);
        }

        // 3. Finding #10: Warmed Bloom filter on uncovered pack 0 + >=64 KiB positional pack 1
        //    must preserve sorted OID order across `bloom_skips` + `search_misses` so
        //    `resolve_packed_headers_sorted` finds all >=32 objects in pack 1.
        {
            let dir = tempfile::tempdir()?;
            let root = dir.path();
            git(root, &["init", "-q", "-b", "main"])?;
            let pack_dir = root.join(".git/objects/pack");
            std::fs::create_dir_all(&pack_dir)?;
            // Pack A covered by MIDX.
            let (_, _) =
                write_fixture_pack(&pack_dir, HashKind::Sha1, &[b"midx-base".to_vec()], false)?;
            git(root, &["multi-pack-index", "write"])?;
            // Uncovered pack B (small, will build an OidBloom).
            let small_blobs: Vec<Vec<u8>> = (0..120u32)
                .map(|i| format!("uncovered-small-{i:04}").into_bytes())
                .collect();
            let (_, small_oids) =
                write_fixture_pack(&pack_dir, HashKind::Sha1, &small_blobs, false)?;
            // Uncovered pack C (>= 64 KiB PointIndex, >= 2600 blobs).
            let big_blobs: Vec<Vec<u8>> = (0..2_600u32)
                .map(|i| format!("uncovered-big-{i:04}").into_bytes())
                .collect();
            let (_, big_oids) = write_fixture_pack(&pack_dir, HashKind::Sha1, &big_blobs, false)?;

            let db = Repository::discover(root)?.object_database()?;
            let mut session = ReadSession::new(&db);
            // Warm pack B's Bloom filter via a miss lookup (or header batch).
            let _ = session.read_header(big_oids[0])?;
            // Put pack B ahead of pack C in `probe_order` so pack B filters with its
            // Bloom filter and hands remaining misses to pack C's `PointIndex::find_sorted`.
            if let Some(Some(cat)) = session.catalog.as_mut() {
                // Force small pack B (slot with index.is_some() / point.is_none()) first!
                cat.probe_order
                    .sort_by_key(|&s| usize::from(cat.slots[s].point.is_some()));
                // Ensure pack B's Bloom filter is built.
                let first_slot = cat.probe_order[0];
                let idx_ref = cat.index(first_slot).map_err(Error::from)?.ok_or("idx")?;
                let bloom = OidBloom::from_pack_index(idx_ref, HashKind::Sha1)
                    .ok_or("expected OidBloom")?;
                cat.slots[first_slot].bloom = PackBloom::Filter(bloom);
            }
            // Query 200 objects from pack C (+ 1 from pack B): with 200 queries against a
            // ~1.4% FP Bloom filter, several OIDs are false positives in pack B and must
            // merge cleanly in sorted order with Bloom-skipped OIDs for pack C's `find_sorted`!
            let mut query = big_oids[..200].to_vec();
            query.push(small_oids[0]);
            let headers = session.read_headers_batch(&query)?;
            for (i, hdr) in headers.iter().enumerate() {
                assert!(
                    hdr.is_some(),
                    "missing header at index {i} after Bloom merge"
                );
            }
        }

        // 4. Finding #6: Multi-layer incremental `PointMidx` chain bounds open handles under `open_limit`.
        {
            let dir = tempfile::tempdir()?;
            let root = dir.path();
            git(root, &["init", "-q", "-b", "main"])?;
            let pack_dir = root.join(".git/objects/pack");
            std::fs::create_dir_all(&pack_dir)?;
            let midx_dir = pack_dir.join("multi-pack-index.d");
            std::fs::create_dir_all(&midx_dir)?;
            let anchor = Anchor::open(&pack_dir, crate::fsx::Root::CommonDir)?;
            let mut chain_text = String::new();
            let mut layer_samples = Vec::new();
            // Build 2 incremental MIDX layers, each >= 1 MiB (37,500 objects each)!
            for layer_i in 0..2u32 {
                let blobs: Vec<Vec<u8>> = (0..37_500u32)
                    .map(|j| format!("chain-l{layer_i}-j{j:05}").into_bytes())
                    .collect();
                let (idx_name, oids) =
                    write_fixture_pack(&pack_dir, HashKind::Sha1, &blobs, false)?;
                let raw_idx =
                    pack::read_index(&anchor, &idx_name, HashKind::Sha1, PACK_INDEX_LIMIT)?
                        .ok_or("idx")?;
                let parsed = Index::parse(HashKind::Sha1, raw_idx)?;
                let rows: BTreeMap<Oid, u64> = parsed.rows().collect::<Result<_, _>>()?;
                let inv = BTreeMap::from([(idx_name, rows)]);
                let raw_midx = crate::store::midx::encode_v2(HashKind::Sha1, &inv)?;
                assert!(raw_midx.len() as u64 >= MIDX_POINT_THRESHOLD);
                let csum = Oid::from_bytes(HashKind::Sha1, &raw_midx[raw_midx.len() - 20..])
                    .map_err(Error::from)?;
                let hex = String::from_utf8(csum.to_hex().map_err(Error::from)?)?;
                std::fs::write(
                    midx_dir.join(format!("multi-pack-index-{hex}.midx")),
                    &raw_midx,
                )?;
                chain_text.push_str(&format!("{hex}\n"));
                layer_samples.push((oids[0], blobs[0].clone()));
            }
            std::fs::write(midx_dir.join("multi-pack-index-chain"), chain_text)?;

            let db = Repository::discover(root)?.object_database()?;
            let mut session = ReadSession::new(&db);
            assert_eq!(session.read(layer_samples[0].0)?.data, layer_samples[0].1);
            if let Some(Some(cat)) = session.catalog.as_mut() {
                assert_eq!(cat.midx.len(), 2);
                assert!(cat.midx.iter().all(MidxLayer::is_point));
                cat.open_limit = 1;
                // Evict excess handle to simulate open_limit = 1 during chain open.
                cat.midx[1].close_handle();
                cat.recent_midx.retain(|&i| i != 1);
            }
            // Alternate reads across both layers: at most 1 `PointMidx` FD open at any instant!
            for _ in 0..3 {
                for (oid, body) in &layer_samples {
                    assert_eq!(session.read(*oid)?.data, *body);
                    let cat = session
                        .catalog
                        .as_ref()
                        .and_then(Option::as_ref)
                        .ok_or("cat")?;
                    let open_midx = cat.midx.iter().filter(|m| m.is_handle_open()).count();
                    assert!(open_midx <= 1, "open_midx={open_midx}");
                }
            }
        }
        Ok(())
    }

    /// Wave 24 follow-up scaling proof: reading n/2n/4n headers & payloads from
    /// `--shared` / alternate-backed repositories (both 1-alternate and 2-alternate
    /// chains) across SHA-1 and SHA-256 performs strictly O(1) (zero per-object)
    /// local and intermediate-alternate loose probes, while preserving the cold
    /// 1-2 probe shortcut on standalone repos.
    #[test]
    fn shared_alternate_headers_and_reads_scale_with_o1_loose_probes()
    -> Result<(), Box<dyn std::error::Error>> {
        for hash in [HashKind::Sha1, HashKind::Sha256] {
            let hash_name = match hash {
                HashKind::Sha1 => "sha1",
                HashKind::Sha256 => "sha256",
            };
            let dir = tempfile::tempdir()?;
            let alt1 = dir.path().join("alt1");
            let alt0 = dir.path().join("alt0");
            let shared1 = dir.path().join("shared1");
            let shared2 = dir.path().join("shared2");
            std::fs::create_dir_all(&alt1)?;
            std::fs::create_dir_all(&alt0)?;
            std::fs::create_dir_all(&shared1)?;
            std::fs::create_dir_all(&shared2)?;

            git(
                &alt1,
                &["init", "-q", "-b", "main", "--object-format", hash_name],
            )?;
            git(
                &alt0,
                &["init", "-q", "-b", "main", "--object-format", hash_name],
            )?;
            git(
                &shared1,
                &["init", "-q", "-b", "main", "--object-format", hash_name],
            )?;
            git(
                &shared2,
                &["init", "-q", "-b", "main", "--object-format", hash_name],
            )?;

            // Populate alt1 with 400 packed blobs (no loose objects).
            let pack_dir = alt1.join(".git/objects/pack");
            std::fs::create_dir_all(&pack_dir)?;
            let blobs: Vec<Vec<u8>> = (0..400u32)
                .map(|i| format!("shared-scale-{hash_name}-blob-{i:04}\n").into_bytes())
                .collect();
            let (_, oids) = write_fixture_pack(&pack_dir, hash, &blobs, false)?;

            // shared1 -> [alt1]; shared2 -> [alt0 (empty), alt1].
            let alt1_objs = alt1.join(".git/objects");
            let alt0_objs = alt0.join(".git/objects");
            std::fs::create_dir_all(shared1.join(".git/objects/info"))?;
            std::fs::write(
                shared1.join(".git/objects/info/alternates"),
                format!("{}\n", alt1_objs.display()),
            )?;
            std::fs::create_dir_all(shared2.join(".git/objects/info"))?;
            std::fs::write(
                shared2.join(".git/objects/info/alternates"),
                format!("{}\n{}\n", alt0_objs.display(), alt1_objs.display()),
            )?;

            // 1. Standalone cold 1-2 shortcut preserved on alt1 directly.
            {
                let db = Repository::discover(&alt1)?.object_database()?;
                let mut session = ReadSession::new(&db);
                reset_odb_perf_counters();
                super::super::reset_hotpath_counters();
                assert_eq!(
                    session.read_header(oids[0])?,
                    (ObjectKind::Blob, blobs[0].len() as u64)
                );
                assert_eq!(
                    session.read_header(oids[1])?,
                    (ObjectKind::Blob, blobs[1].len() as u64)
                );
                let cold = odb_perf_counters();
                assert_eq!(cold.loose_probes, 2, "{hash_name} cold shortcut: {cold:?}");
                assert!(
                    session.loose_shards.is_none(),
                    "{hash_name}: cold 2 lookups must not scan objects/ dir"
                );
                // Lookups 3..400 scan shards once and do ZERO additional loose probes.
                for (oid, body) in oids[2..].iter().zip(&blobs[2..]) {
                    assert_eq!(
                        session.read_header(*oid)?,
                        (ObjectKind::Blob, body.len() as u64)
                    );
                }
                let after = odb_perf_counters();
                assert_eq!(
                    after.loose_probes, 2,
                    "{hash_name} standalone 400 lookups: {after:?}"
                );
                assert_eq!(super::super::hotpath_counters().loose_header_probes, 0);
            }

            // 2. Scaling n / 2n / 4n on 1-alternate and 2-alternate shared repos.
            for (label, repo_path, max_cold_probes) in
                [("1-alt", &shared1, 4usize), ("2-alt", &shared2, 6usize)]
            {
                let mut header_probes = Vec::new();
                let mut header_lstats = Vec::new();
                let mut batch_lstats = Vec::new();
                let mut read_lstats = Vec::new();
                for n in [100usize, 200, 400] {
                    let db = Repository::discover(repo_path)?.object_database()?;

                    // (a) Single-object `read_header` across n / 2n / 4n.
                    {
                        let mut session = ReadSession::new(&db);
                        reset_odb_perf_counters();
                        super::super::reset_hotpath_counters();
                        let (res, io) = crate::fsx::measure_io(|| -> Result<(), Error> {
                            for (oid, body) in oids[..n].iter().zip(&blobs[..n]) {
                                assert_eq!(
                                    session.read_header(*oid)?,
                                    (ObjectKind::Blob, body.len() as u64)
                                );
                            }
                            Ok(())
                        });
                        res?;
                        let perf = odb_perf_counters();
                        let hp = super::super::hotpath_counters();
                        assert!(
                            perf.loose_probes <= max_cold_probes,
                            "{hash_name} {label} read_header n={n}: expected <= {max_cold_probes} O(1) loose probes, got {perf:?}"
                        );
                        assert_eq!(hp.loose_header_probes, 0);
                        header_probes.push(perf.loose_probes);
                        header_lstats.push(io.lstats);
                    }

                    // (b) Batch `read_headers_batch` across n / 2n / 4n -> strictly ZERO loose probes & O(1) lstats!
                    {
                        let mut session = ReadSession::new(&db);
                        reset_odb_perf_counters();
                        super::super::reset_hotpath_counters();
                        let (headers, io) =
                            crate::fsx::measure_io(|| session.read_headers_batch(&oids[..n]));
                        let headers = headers?;
                        assert_eq!(headers.len(), n);
                        for (hdr, body) in headers.iter().zip(&blobs[..n]) {
                            assert_eq!(*hdr, Some((ObjectKind::Blob, body.len() as u64)));
                        }
                        let perf = odb_perf_counters();
                        let hp = super::super::hotpath_counters();
                        assert_eq!(
                            perf.loose_probes, 0,
                            "{hash_name} {label} read_headers_batch n={n}: expected 0 loose probes, got {perf:?}"
                        );
                        assert_eq!(hp.loose_header_probes, 0);
                        batch_lstats.push(io.lstats);
                    }

                    // (c) `read`, `read_arc`, and streamed `checkout_blob` across n / 2n / 4n:
                    //     strictly O(1) `fsx::IoCounts::lstats` (catches any skipped-shard lstat)
                    //     AND exact `streamed_blob_bytes` (proves streaming instead of buffering)!
                    {
                        let mut session = ReadSession::new(&db);
                        let expected_streamed: usize = blobs[..n].iter().map(Vec::len).sum();
                        reset_odb_perf_counters();
                        super::super::reset_hotpath_counters();
                        let (res, io) = crate::fsx::measure_io(|| -> Result<(), Error> {
                            for (oid, body) in oids[..n].iter().zip(&blobs[..n]) {
                                assert_eq!(session.read(*oid)?.data, *body);
                                assert_eq!(session.read_arc(*oid)?.data, *body);
                                let mut out = Vec::new();
                                let local_loose = session.checkout_blob(*oid, &mut out)?;
                                assert!(!local_loose);
                                assert_eq!(out, *body);
                            }
                            Ok(())
                        });
                        res?;
                        let perf = odb_perf_counters();
                        let hp = super::super::hotpath_counters();
                        assert_eq!(
                            perf.loose_probes, 0,
                            "{hash_name} {label} read/checkout_blob n={n}: expected 0 loose probes, got {perf:?}"
                        );
                        assert_eq!(
                            hp.streamed_blob_bytes, expected_streamed,
                            "{hash_name} {label} checkout_blob n={n}: expected streamed alternate bytes, got {hp:?}"
                        );
                        read_lstats.push(io.lstats);
                    }
                }
                // Strictly constant across n, 2n, 4n!
                assert_eq!(
                    header_probes[0], header_probes[1],
                    "{hash_name} {label}: probes grew from n to 2n: {header_probes:?}"
                );
                assert_eq!(
                    header_probes[1], header_probes[2],
                    "{hash_name} {label}: probes grew from 2n to 4n: {header_probes:?}"
                );
                assert_eq!(
                    header_lstats[0], header_lstats[1],
                    "{hash_name} {label}: read_header lstats grew from n to 2n: {header_lstats:?}"
                );
                assert_eq!(
                    header_lstats[1], header_lstats[2],
                    "{hash_name} {label}: read_header lstats grew from 2n to 4n: {header_lstats:?}"
                );
                assert_eq!(
                    batch_lstats[0], batch_lstats[1],
                    "{hash_name} {label}: read_headers_batch lstats grew from n to 2n: {batch_lstats:?}"
                );
                assert_eq!(
                    batch_lstats[1], batch_lstats[2],
                    "{hash_name} {label}: read_headers_batch lstats grew from 2n to 4n: {batch_lstats:?}"
                );
                assert_eq!(
                    read_lstats[0], read_lstats[1],
                    "{hash_name} {label}: read/checkout_blob lstats grew from n to 2n: {read_lstats:?}"
                );
                assert_eq!(
                    read_lstats[1], read_lstats[2],
                    "{hash_name} {label}: read/checkout_blob lstats grew from 2n to 4n: {read_lstats:?}"
                );
            }

            // Spot-check black-box C Git parity on shared2.
            let sample_hex = String::from_utf8(oids[17].to_hex().map_err(Error::from)?)?;
            assert_eq!(git(&shared2, &["cat-file", "-t", &sample_hex])?, b"blob\n");
            assert_eq!(
                git(&shared2, &["cat-file", "-s", &sample_hex])?,
                format!("{}\n", blobs[17].len()).as_bytes()
            );
            assert_eq!(
                git(&shared2, &["cat-file", "blob", &sample_hex])?,
                blobs[17]
            );
        }
        Ok(())
    }

    /// Verify that loose objects written concurrently AFTER a `ReadSession`
    /// starts and caches `loose_shards` (both into brand-new shards and into
    /// pre-existing shards with a populated Bloom filter) are still found on
    /// true miss across `read_header`, `read_headers_batch`, `read`, `read_arc`,
    /// `checkout_blob`, and subsequent `disk_size` in both standalone and
    /// alternate-backed repos (SHA-1 and SHA-256).
    #[test]
    fn concurrent_loose_object_visibility_standalone_and_shared()
    -> Result<(), Box<dyn std::error::Error>> {
        let write_loose_via_git =
            |repo: &std::path::Path, body: &[u8]| -> Result<Oid, Box<dyn std::error::Error>> {
                let tmp = repo.join(".git/tmp-hash-input");
                std::fs::write(&tmp, body)?;
                let out = git(
                    repo,
                    &["hash-object", "-w", tmp.to_str().ok_or("utf8 path")?],
                )?;
                let _ = std::fs::remove_file(&tmp);
                let hex = std::str::from_utf8(&out)?.trim();
                Ok(Oid::from_hex(hex.as_bytes()).map_err(Error::from)?)
            };

        for hash in [HashKind::Sha1, HashKind::Sha256] {
            let hash_name = match hash {
                HashKind::Sha1 => "sha1",
                HashKind::Sha256 => "sha256",
            };
            for shared in [false, true] {
                let dir = tempfile::tempdir()?;
                let alt = dir.path().join("alt");
                let repo = dir.path().join("repo");
                std::fs::create_dir_all(&alt)?;
                std::fs::create_dir_all(&repo)?;
                git(
                    &repo,
                    &["init", "-q", "-b", "main", "--object-format", hash_name],
                )?;

                let pack_blobs: Vec<Vec<u8>> = (0..16u32)
                    .map(|i| format!("base-{hash_name}-{shared}-{i:02}\n").into_bytes())
                    .collect();
                let packed_oids = if shared {
                    git(
                        &alt,
                        &["init", "-q", "-b", "main", "--object-format", hash_name],
                    )?;
                    let pack_dir = alt.join(".git/objects/pack");
                    std::fs::create_dir_all(&pack_dir)?;
                    let (_, oids) = write_fixture_pack(&pack_dir, hash, &pack_blobs, false)?;
                    std::fs::create_dir_all(repo.join(".git/objects/info"))?;
                    std::fs::write(
                        repo.join(".git/objects/info/alternates"),
                        format!("{}\n", alt.join(".git/objects").display()),
                    )?;
                    oids
                } else {
                    let pack_dir = repo.join(".git/objects/pack");
                    std::fs::create_dir_all(&pack_dir)?;
                    let (_, oids) = write_fixture_pack(&pack_dir, hash, &pack_blobs, false)?;
                    oids
                };

                // Pre-create one local loose object so one shard ALREADY exists.
                let pre_body = format!("preexisting-loose-{hash_name}-{shared}\n").into_bytes();
                let pre_oid = write_loose_via_git(&repo, &pre_body)?;
                let existing_shard = pre_oid.as_bytes()[0];

                // Find two candidate payloads: one landing in `existing_shard`
                // (to test Bloom-filtered shard) and one in a DIFFERENT shard
                // (to test newly created fanout directory).
                let mut same_shard_body = None;
                let mut new_shard_body = None;
                for nonce in 0..20_000u32 {
                    let cand = format!("conc-{hash_name}-{shared}-{nonce}\n").into_bytes();
                    let oid = loose::object_id(hash, ObjectKind::Blob, &cand)?;
                    if oid.as_bytes()[0] == existing_shard && same_shard_body.is_none() {
                        same_shard_body = Some((oid, cand));
                    } else if oid.as_bytes()[0] != existing_shard && new_shard_body.is_none() {
                        new_shard_body = Some((oid, cand));
                    }
                    if same_shard_body.is_some() && new_shard_body.is_some() {
                        break;
                    }
                }
                let (same_oid, same_body) = same_shard_body.ok_or("same-shard candidate")?;
                let (new_oid, new_body) = new_shard_body.ok_or("new-shard candidate")?;

                let db = Repository::discover(&repo)?.object_database()?;
                let mut session_hdr = ReadSession::new(&db);
                let mut session_batch = ReadSession::new(&db);
                let mut session_read = ReadSession::new(&db);

                // Warm all three sessions BEFORE concurrent loose writes so
                // `loose_shards` AND `loose_blooms[existing_shard]` are cached!
                for &oid in &packed_oids[..4] {
                    let _ = session_hdr.read_header(oid)?;
                    let _ = session_read.read(oid)?;
                }
                let _ = session_batch.read_headers_batch(&packed_oids[..4])?;
                // Probe an absent OID in `existing_shard` to force Bloom build on `existing_shard`.
                assert!(matches!(
                    session_hdr.read_header(same_oid),
                    Err(Error::MissingObject(_))
                ));
                assert_eq!(session_batch.read_headers_batch(&[same_oid])?, vec![None]);
                assert!(matches!(
                    session_read.read(same_oid),
                    Err(Error::MissingObject(_))
                ));

                // Concurrently write BOTH local loose objects AND (when shared)
                // an alternate loose object AFTER all sessions cached their shards!
                assert_eq!(write_loose_via_git(&repo, &same_body)?, same_oid);
                assert_eq!(write_loose_via_git(&repo, &new_body)?, new_oid);
                let alt_conc = if shared {
                    let body = format!("conc-alt-loose-{hash_name}\n").into_bytes();
                    let oid = write_loose_via_git(&alt, &body)?;
                    Some((oid, body))
                } else {
                    None
                };

                // 1. `read_header` finds both concurrent local loose objects + alternate loose object
                //    AND updates shard/Bloom caches so subsequent `disk_size` finds them too!
                assert_eq!(
                    session_hdr.read_header(same_oid)?,
                    (ObjectKind::Blob, same_body.len() as u64)
                );
                assert_eq!(
                    session_hdr.read_header(new_oid)?,
                    (ObjectKind::Blob, new_body.len() as u64)
                );
                assert!(session_hdr.disk_size(new_oid)?.is_some());
                assert_eq!(
                    session_hdr.read_header(new_oid)?,
                    (ObjectKind::Blob, new_body.len() as u64)
                );
                if let Some((alt_oid, alt_body)) = &alt_conc {
                    assert_eq!(
                        session_hdr.read_header(*alt_oid)?,
                        (ObjectKind::Blob, alt_body.len() as u64)
                    );
                    assert!(session_hdr.disk_size(*alt_oid)?.is_some());
                }

                // 2. `read_headers_batch` with mixed packed, duplicate concurrent loose,
                //    alternate concurrent loose, and truly missing OID.
                let absent = loose::object_id(hash, ObjectKind::Blob, b"truly-absent-sentinel")?;
                let mut batch_query = vec![
                    packed_oids[0],
                    same_oid,
                    new_oid,
                    new_oid, // duplicate concurrent loose OID
                    absent,
                ];
                if let Some((alt_oid, _)) = &alt_conc {
                    batch_query.push(*alt_oid);
                }
                let batch_res = session_batch.read_headers_batch(&batch_query)?;
                assert_eq!(
                    batch_res[0],
                    Some((ObjectKind::Blob, pack_blobs[0].len() as u64))
                );
                assert_eq!(
                    batch_res[1],
                    Some((ObjectKind::Blob, same_body.len() as u64))
                );
                assert_eq!(
                    batch_res[2],
                    Some((ObjectKind::Blob, new_body.len() as u64))
                );
                assert_eq!(
                    batch_res[3],
                    Some((ObjectKind::Blob, new_body.len() as u64))
                );
                assert_eq!(batch_res[4], None);
                if let Some((_, alt_body)) = &alt_conc {
                    assert_eq!(
                        batch_res[5],
                        Some((ObjectKind::Blob, alt_body.len() as u64))
                    );
                }

                // 3. `read`, `read_arc`, and `checkout_blob` find all concurrent loose objects.
                let (obj_same, is_local_same) = session_read.read_with_origin(same_oid)?;
                assert!(is_local_same);
                assert_eq!(obj_same.data, same_body);
                let (obj_new, is_local_new) = session_read.read_with_origin(new_oid)?;
                assert!(is_local_new);
                assert_eq!(obj_new.data, new_body);
                assert_eq!(session_read.read_arc(new_oid)?.data, new_body);
                let mut checked_out = Vec::new();
                assert!(session_read.checkout_blob(new_oid, &mut checked_out)?);
                assert_eq!(checked_out, new_body);
                if let Some((alt_oid, alt_body)) = &alt_conc {
                    let (obj_alt, is_local_alt) = session_read.read_with_origin(*alt_oid)?;
                    assert!(!is_local_alt);
                    assert_eq!(obj_alt.data, *alt_body);
                }
            }
        }
        Ok(())
    }

    /// Verify precedence across local loose, local pack, alternate loose, and
    /// alternate pack matches black-box C Git (SHA-1 and SHA-256), including
    /// fail-closed handling of corrupt/symlink local loose overrides and
    /// `object_limit` enforcement on alternate objects.
    #[test]
    fn shared_precedence_local_loose_local_pack_alternate_matches_git()
    -> Result<(), Box<dyn std::error::Error>> {
        for hash in [HashKind::Sha1, HashKind::Sha256] {
            let hash_name = match hash {
                HashKind::Sha1 => "sha1",
                HashKind::Sha256 => "sha256",
            };
            let dir = tempfile::tempdir()?;
            let alt = dir.path().join("alt");
            let repo = dir.path().join("repo");
            std::fs::create_dir_all(&alt)?;
            std::fs::create_dir_all(&repo)?;
            git(
                &alt,
                &["init", "-q", "-b", "main", "--object-format", hash_name],
            )?;
            git(
                &repo,
                &["init", "-q", "-b", "main", "--object-format", hash_name],
            )?;

            let alt_blobs = vec![
                b"shared-overlap-blob\n".to_vec(),
                b"alt-only-blob-with-longer-body-0123456789\n".to_vec(),
            ];
            let (_, alt_oids) =
                write_fixture_pack(&alt.join(".git/objects/pack"), hash, &alt_blobs, false)?;
            let local_blobs = vec![
                b"shared-overlap-blob\n".to_vec(),
                b"local-pack-only-blob\n".to_vec(),
            ];
            let (_, local_oids) =
                write_fixture_pack(&repo.join(".git/objects/pack"), hash, &local_blobs, false)?;
            assert_eq!(alt_oids[0], local_oids[0]);

            std::fs::create_dir_all(repo.join(".git/objects/info"))?;
            std::fs::write(
                repo.join(".git/objects/info/alternates"),
                format!("{}\n", alt.join(".git/objects").display()),
            )?;

            // All objects match C Git across single, batch, and read APIs.
            let db = Repository::discover(&repo)?.object_database()?;
            let mut session = ReadSession::new(&db);
            for (oid, body) in [
                (alt_oids[0], &alt_blobs[0]),
                (alt_oids[1], &alt_blobs[1]),
                (local_oids[1], &local_blobs[1]),
            ] {
                let hex = String::from_utf8(oid.to_hex().map_err(Error::from)?)?;
                assert_eq!(
                    git(&repo, &["cat-file", "-s", &hex])?,
                    format!("{}\n", body.len()).as_bytes()
                );
                assert_eq!(
                    session.read_header(oid)?,
                    (ObjectKind::Blob, body.len() as u64)
                );
                assert_eq!(session.read(oid)?.data, *body);
            }
            let batch = session.read_headers_batch(&[alt_oids[0], alt_oids[1], local_oids[1]])?;
            assert_eq!(
                batch,
                vec![
                    Some((ObjectKind::Blob, alt_blobs[0].len() as u64)),
                    Some((ObjectKind::Blob, alt_blobs[1].len() as u64)),
                    Some((ObjectKind::Blob, local_blobs[1].len() as u64)),
                ]
            );

            // `object_limit` enforced on alternate-backed objects for both
            // `read_header` and `read_headers_batch`.
            let mut bounded = ReadSession::bounded(&db, 24);
            assert!(matches!(
                bounded.read_header(alt_oids[1]),
                Err(Error::Limit("object size"))
            ));
            assert!(matches!(
                bounded.read_headers_batch(&[alt_oids[0], alt_oids[1]]),
                Err(Error::Limit("object size"))
            ));

            // A corrupt local loose file for an OID present in alternate pack
            // MUST take precedence and fail closed (never silently fall back to
            // alternate pack), matching Git loose > packed > alternate precedence!
            let hex = String::from_utf8(alt_oids[1].to_hex().map_err(Error::from)?)?;
            let shard_dir = repo.join(".git/objects").join(&hex[..2]);
            std::fs::create_dir_all(&shard_dir)?;
            std::fs::write(shard_dir.join(&hex[2..]), b"not-valid-zlib")?;
            let mut corrupt_session = ReadSession::new(&db);
            assert!(corrupt_session.read_header(alt_oids[1]).is_err());
            assert!(corrupt_session.read_headers_batch(&[alt_oids[1]]).is_err());
            assert!(corrupt_session.read(alt_oids[1]).is_err());
        }
        Ok(())
    }

    /// Audit 1 (model-based-bug-hunt): SplitMix64 seeded sequences over 1..=3
    /// alternates, local/alternate packs, concurrent loose writes into new and
    /// existing shards, mid-session repacks, duplicate batch OIDs, and missing
    /// OIDs across SHA-1 and SHA-256 compared against an independent model and
    /// black-box C Git.
    #[test]
    fn mbt_shared_alternates_concurrent_loose_and_repack_oracle()
    -> Result<(), Box<dyn std::error::Error>> {
        fn splitmix64(state: &mut u64) -> u64 {
            *state = state.wrapping_add(0x9e37_79b9_7f4a_7c15);
            let mut z = *state;
            z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
            z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
            z ^ (z >> 31)
        }
        let write_loose = |repo: &std::path::Path,
                           body: &[u8]|
         -> Result<Oid, Box<dyn std::error::Error>> {
            let tmp = repo.join(".git/tmp-mbt-loose");
            std::fs::write(&tmp, body)?;
            let out = git(repo, &["hash-object", "-w", tmp.to_str().ok_or("utf8")?])?;
            let _ = std::fs::remove_file(&tmp);
            Ok(Oid::from_hex(std::str::from_utf8(&out)?.trim().as_bytes()).map_err(Error::from)?)
        };

        let runs: usize = std::env::var("RGIT_MBT_RUNS")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(12);
        for seed in 0..runs {
            let mut rng = 0x54a2_ed0b_0000_0001u64 ^ (seed as u64).wrapping_mul(0x9e37_79b9);
            let hash = if seed.is_multiple_of(2) {
                HashKind::Sha1
            } else {
                HashKind::Sha256
            };
            let hash_name = match hash {
                HashKind::Sha1 => "sha1",
                HashKind::Sha256 => "sha256",
            };
            let dir = tempfile::tempdir()?;
            let repo = dir.path().join("repo");
            std::fs::create_dir_all(&repo)?;
            git(
                &repo,
                &["init", "-q", "-b", "main", "--object-format", hash_name],
            )?;

            let n_alts = 1 + (splitmix64(&mut rng) as usize % 3);
            let mut alt_dirs = Vec::with_capacity(n_alts);
            let mut alt_lines = String::new();
            let mut oracle: BTreeMap<Oid, Vec<u8>> = BTreeMap::new();
            let mut known: Vec<Oid> = Vec::new();
            let mut last_alt_pack: Option<(Vec<u8>, Vec<Vec<u8>>)> = None;

            for a in 0..n_alts {
                let alt = dir.path().join(format!("alt{a}"));
                std::fs::create_dir_all(&alt)?;
                git(
                    &alt,
                    &["init", "-q", "-b", "main", "--object-format", hash_name],
                )?;
                // Half the time leave an earlier alternate completely empty to
                // exercise multi-alternate fallthrough.
                let populate_pack = a == n_alts - 1 || splitmix64(&mut rng).is_multiple_of(2);
                if populate_pack {
                    let count = 6 + (splitmix64(&mut rng) as usize % 12);
                    let blobs: Vec<Vec<u8>> = (0..count)
                        .map(|i| {
                            format!("mbt-s{seed}-a{a}-b{i}-{:08x}\n", splitmix64(&mut rng))
                                .into_bytes()
                        })
                        .collect();
                    let (idx_name, oids) =
                        write_fixture_pack(&alt.join(".git/objects/pack"), hash, &blobs, false)?;
                    if a == n_alts - 1 {
                        last_alt_pack = Some((idx_name, blobs.clone()));
                    }
                    for (oid, body) in oids.into_iter().zip(blobs) {
                        oracle.insert(oid, body);
                        known.push(oid);
                    }
                }
                if splitmix64(&mut rng).is_multiple_of(2) {
                    let body = format!("mbt-s{seed}-a{a}-loose\n").into_bytes();
                    let oid = write_loose(&alt, &body)?;
                    oracle.insert(oid, body);
                    known.push(oid);
                }
                alt_lines.push_str(&format!("{}\n", alt.join(".git/objects").display()));
                alt_dirs.push(alt);
            }
            std::fs::create_dir_all(repo.join(".git/objects/info"))?;
            std::fs::write(repo.join(".git/objects/info/alternates"), alt_lines)?;

            // Optionally seed local pack or local loose before session open.
            if splitmix64(&mut rng).is_multiple_of(3) {
                let local_blobs = vec![format!("mbt-s{seed}-local-pack\n").into_bytes()];
                let (_, oids) =
                    write_fixture_pack(&repo.join(".git/objects/pack"), hash, &local_blobs, false)?;
                oracle.insert(oids[0], local_blobs[0].clone());
                known.push(oids[0]);
            }
            if splitmix64(&mut rng).is_multiple_of(2) {
                let body = format!("mbt-s{seed}-local-initial-loose\n").into_bytes();
                let oid = write_loose(&repo, &body)?;
                oracle.insert(oid, body);
                known.push(oid);
            }

            let db = Repository::discover(&repo)?.object_database()?;
            let mut session = ReadSession::new(&db);

            // Step 1: initial queries warm shard & catalog caches.
            for &oid in &known {
                let expected = &oracle[&oid];
                assert_eq!(
                    session.read_header(oid)?,
                    (ObjectKind::Blob, expected.len() as u64),
                    "seed={seed}"
                );
                assert_eq!(session.read(oid)?.data, *expected, "seed={seed}");
            }

            // Step 2: mutate concurrently while `session` stays open — write new
            // local loose objects, new alternate loose objects, and repack an alternate!
            let mut concurrent_oids = Vec::new();
            for step in 0..4usize {
                let body =
                    format!("mbt-s{seed}-conc-{step}-{:08x}\n", splitmix64(&mut rng)).into_bytes();
                let target = if step.is_multiple_of(2) {
                    &repo
                } else {
                    &alt_dirs[step % n_alts]
                };
                let oid = write_loose(target, &body)?;
                oracle.insert(oid, body);
                known.push(oid);
                concurrent_oids.push(oid);
            }
            if seed.is_multiple_of(3)
                && let Some((old_idx, mut repacked_blobs)) = last_alt_pack.take()
            {
                let extra = format!("mbt-s{seed}-repacked-extra\n").into_bytes();
                repacked_blobs.push(extra.clone());
                let pack_dir = alt_dirs[n_alts - 1].join(".git/objects/pack");
                let (_, new_oids) = write_fixture_pack(&pack_dir, hash, &repacked_blobs, false)?;
                let old_idx_s = std::str::from_utf8(&old_idx)?;
                let old_pack_s = String::from_utf8(pack_name(&old_idx)?)?;
                std::fs::remove_file(pack_dir.join(old_idx_s))?;
                std::fs::remove_file(pack_dir.join(old_pack_s))?;
                let extra_oid = *new_oids.last().ok_or("extra oid")?;
                oracle.insert(extra_oid, extra);
                known.push(extra_oid);
            }

            // Step 3: randomized single, batch (with duplicates + misses), read,
            // read_arc, and checkout_blob checks against oracle.
            let absent = loose::object_id(hash, ObjectKind::Blob, b"mbt-shared-absent")?;
            let mut batch_ids = Vec::with_capacity(known.len() + 3);
            for &oid in &known {
                let expected = &oracle[&oid];
                assert_eq!(
                    session.read_header(oid)?,
                    (ObjectKind::Blob, expected.len() as u64),
                    "seed={seed} post-mutation read_header"
                );
                assert_eq!(
                    session.read_arc(oid)?.data,
                    *expected,
                    "seed={seed} post-mutation read_arc"
                );
                let mut buf = Vec::new();
                let _ = session.checkout_blob(oid, &mut buf)?;
                assert_eq!(buf, *expected, "seed={seed} checkout_blob");
                batch_ids.push(oid);
            }
            batch_ids.push(concurrent_oids[0]); // duplicate concurrent OID
            batch_ids.push(absent);
            assert!(matches!(
                session.read_header(absent),
                Err(Error::MissingObject(_))
            ));
            let batch_out = session.read_headers_batch(&batch_ids)?;
            for (oid, got) in batch_ids.iter().zip(batch_out) {
                let want = oracle
                    .get(oid)
                    .map(|body| (ObjectKind::Blob, body.len() as u64));
                assert_eq!(got, want, "seed={seed} batch mismatch for {oid:?}");
            }

            // Step 4: spot-check black-box C Git parity on a concurrent loose OID and a packed OID.
            for &spot in &[known[0], concurrent_oids[0]] {
                let hex = String::from_utf8(spot.to_hex().map_err(Error::from)?)?;
                assert_eq!(
                    git(&repo, &["cat-file", "blob", &hex])?,
                    oracle[&spot],
                    "seed={seed} C Git parity"
                );
            }
        }
        Ok(())
    }

    /// Audit 3 (DST): replayable schedules for shared/alternate repositories
    /// under concurrent alternate repack retirement, concurrent local loose
    /// writes, and persistent missing alternate pack fail-closed behavior
    /// across SHA-1 and SHA-256.
    #[test]
    fn dst_shared_alternate_concurrent_repack_and_loose_write_recovery()
    -> Result<(), Box<dyn std::error::Error>> {
        for hash in [HashKind::Sha1, HashKind::Sha256] {
            let hash_name = match hash {
                HashKind::Sha1 => "sha1",
                HashKind::Sha256 => "sha256",
            };
            let dir = tempfile::tempdir()?;
            let alt = dir.path().join("alt");
            let repo = dir.path().join("repo");
            std::fs::create_dir_all(&alt)?;
            std::fs::create_dir_all(&repo)?;
            git(
                &alt,
                &["init", "-q", "-b", "main", "--object-format", hash_name],
            )?;
            git(
                &repo,
                &["init", "-q", "-b", "main", "--object-format", hash_name],
            )?;

            // Build 2 packs in alternate so a repack retires both into 1 new pack.
            let pack_dir = alt.join(".git/objects/pack");
            std::fs::create_dir_all(&pack_dir)?;
            let blobs_a: Vec<Vec<u8>> = (0..64u32)
                .map(|i| format!("dst-alt-a-{hash_name}-{i:03}\n").into_bytes())
                .collect();
            let blobs_b: Vec<Vec<u8>> = (0..64u32)
                .map(|i| format!("dst-alt-b-{hash_name}-{i:03}\n").into_bytes())
                .collect();
            let (idx_a, oids_a) = write_fixture_pack(&pack_dir, hash, &blobs_a, false)?;
            let (idx_b, oids_b) = write_fixture_pack(&pack_dir, hash, &blobs_b, false)?;

            std::fs::create_dir_all(repo.join(".git/objects/info"))?;
            std::fs::write(
                repo.join(".git/objects/info/alternates"),
                format!("{}\n", alt.join(".git/objects").display()),
            )?;

            let db = Repository::discover(&repo)?.object_database()?;
            let mut session = ReadSession::new(&db);

            // Schedule 1: Warm session on pack A + pack B, tighten open_limit=1
            // so pack A is evicted, then concurrently merge both alternate packs
            // into one new pack while retiring the old packs AND creating a new
            // local loose object!
            assert_eq!(
                session.read_header(oids_a[0])?,
                (ObjectKind::Blob, blobs_a[0].len() as u64)
            );
            if let Some(Some(cat)) = session.alternates[0].catalog.as_mut() {
                cat.open_limit = 1;
            }
            assert_eq!(session.read(oids_b[0])?.data, blobs_b[0]);

            let mut merged_blobs = blobs_a.clone();
            merged_blobs.extend(blobs_b.iter().cloned());
            let (merged_idx, _) = write_fixture_pack(&pack_dir, hash, &merged_blobs, false)?;
            for old_idx in [&idx_a, &idx_b] {
                let idx_s = std::str::from_utf8(old_idx)?;
                let pack_s = String::from_utf8(pack_name(old_idx)?)?;
                std::fs::remove_file(pack_dir.join(idx_s))?;
                std::fs::remove_file(pack_dir.join(pack_s))?;
            }
            // Write a concurrent local loose object while the session is open.
            let conc_body = format!("dst-conc-local-{hash_name}\n").into_bytes();
            let tmp = repo.join(".git/tmp-dst-loose");
            std::fs::write(&tmp, &conc_body)?;
            let conc_hex = String::from_utf8(git(
                &repo,
                &["hash-object", "-w", tmp.to_str().ok_or("utf8")?],
            )?)?;
            let _ = std::fs::remove_file(&tmp);
            let conc_oid = Oid::from_hex(conc_hex.trim().as_bytes()).map_err(Error::from)?;

            // Session must transparently reload the alternate catalog AND see the
            // concurrent local loose object across both single & batch APIs!
            assert_eq!(
                session.read_header(oids_a[0])?,
                (ObjectKind::Blob, blobs_a[0].len() as u64)
            );
            assert_eq!(session.read(oids_a[0])?.data, blobs_a[0]);
            assert_eq!(
                session.read_header(conc_oid)?,
                (ObjectKind::Blob, conc_body.len() as u64)
            );
            assert_eq!(
                session.read_headers_batch(&[oids_a[10], oids_b[10], conc_oid])?,
                vec![
                    Some((ObjectKind::Blob, blobs_a[10].len() as u64)),
                    Some((ObjectKind::Blob, blobs_b[10].len() as u64)),
                    Some((ObjectKind::Blob, conc_body.len() as u64)),
                ]
            );

            // Schedule 2: Persistently remove the alternate's `.pack` file ->
            // must fail closed on both `read_header` and `read` (never return MissingObject).
            let merged_pack = String::from_utf8(pack_name(&merged_idx)?)?;
            std::fs::remove_file(pack_dir.join(&merged_pack))?;
            let mut fail_session = ReadSession::new(&db);
            assert!(matches!(
                fail_session.read_header(oids_a[0]),
                Err(Error::Malformed("missing indexed pack"))
            ));
            assert!(matches!(
                fail_session.read(oids_a[0]),
                Err(Error::Malformed("missing indexed pack"))
            ));
        }
        Ok(())
    }

    /// Review Finding #2: repeated point misses against an unchanged multi-pack
    /// store (or bypassed large MIDX) must perform O(1) directory opens across
    /// n / 2n / 4n misses instead of O(N × P) directory enumeration.
    #[test]
    fn repeated_misses_do_not_enumerate_pack_dir_linearly() -> Result<(), Box<dyn std::error::Error>>
    {
        // 1. 20-pack store: `dir_opens` across n=50, 2n=100, 4n=200 absent OIDs stays O(1).
        {
            let dir = tempfile::tempdir()?;
            let root = dir.path();
            git(root, &["init", "-q", "-b", "main"])?;
            let pack_dir = root.join(".git/objects/pack");
            std::fs::create_dir_all(&pack_dir)?;
            let mut first_oid = None;
            for p in 0..20u32 {
                let blobs = vec![format!("miss-scale-p{p}").into_bytes()];
                let (_, oids) = write_fixture_pack(&pack_dir, HashKind::Sha1, &blobs, false)?;
                first_oid.get_or_insert(oids[0]);
            }
            let db = Repository::discover(root)?.object_database()?;
            let absent: Vec<Oid> = (0..200u32)
                .map(|i| {
                    loose::object_id(
                        HashKind::Sha1,
                        ObjectKind::Blob,
                        format!("absent-{i}").as_bytes(),
                    )
                })
                .collect::<Result<_, _>>()?;
            let mut dir_opens = Vec::new();
            for n in [50usize, 100, 200] {
                let mut session = ReadSession::new(&db);
                // Warm catalog & loose_shards before measuring point misses.
                let _ = session.read_header(first_oid.ok_or("first_oid")?)?;
                let _ = session.read_header(first_oid.ok_or("first_oid")?)?;
                let _ = session.read_header(first_oid.ok_or("first_oid")?)?;
                super::super::reset_hotpath_counters();
                let (_, io) = crate::fsx::measure_io(|| {
                    for &oid in &absent[..n] {
                        assert!(matches!(
                            session.read_header(oid),
                            Err(Error::MissingObject(_))
                        ));
                    }
                });
                assert_eq!(
                    super::super::hotpath_counters().pack_catalog_opens,
                    0,
                    "n={n}: unchanged store must not reopen catalog"
                );
                assert!(
                    io.dir_opens <= 1,
                    "n={n}: expected <= 1 pack dir enumeration across {n} misses, got {io:?}"
                );
                assert!(
                    io.lstats <= 2 * n + 20,
                    "n={n}: expected <= 1 loose + 1 pack-dir lstat per miss on non-MIDX store, got {io:?}"
                );
                dir_opens.push(io.dir_opens);
            }
            assert_eq!(dir_opens[0], dir_opens[1], "{dir_opens:?}");
            assert_eq!(dir_opens[1], dir_opens[2], "{dir_opens:?}");
        }

        // 2. Large (>= 1 MiB) covered MIDX with <= 4 packs is deliberately bypassed by
        //    `open_points`, leaving `cat.midx` empty; repeated misses must NOT reopen
        //    the catalog on every miss!
        {
            let dir = tempfile::tempdir()?;
            let root = dir.path();
            git(root, &["init", "-q", "-b", "main"])?;
            let pack_dir = root.join(".git/objects/pack");
            std::fs::create_dir_all(&pack_dir)?;
            let blobs: Vec<Vec<u8>> = (0..38_000u32)
                .map(|i| format!("bypass-midx-blob-{i:05}").into_bytes())
                .collect();
            let (_, oids) = write_fixture_pack(&pack_dir, HashKind::Sha1, &blobs, false)?;
            git(root, &["multi-pack-index", "write"])?;
            assert!(
                std::fs::metadata(pack_dir.join("multi-pack-index"))?.len() >= MIDX_POINT_THRESHOLD
            );
            let db = Repository::discover(root)?.object_database()?;
            let mut session = ReadSession::new(&db);
            for _ in 0..3 {
                let _ = session.read_header(oids[0])?;
            }
            // Confirm `open_points` bypassed the single-pack large MIDX (`cat.midx` empty).
            assert!(
                session
                    .catalog
                    .as_ref()
                    .and_then(Option::as_ref)
                    .is_some_and(|c| c.midx.is_empty())
            );
            super::super::reset_hotpath_counters();
            let (_, io) = crate::fsx::measure_io(|| {
                for i in 0..32u32 {
                    let miss = loose::object_id(
                        HashKind::Sha1,
                        ObjectKind::Blob,
                        format!("bypass-miss-{i}").as_bytes(),
                    )
                    .unwrap_or(Oid::Sha1([0xff; 20]));
                    assert!(matches!(
                        session.read_header(miss),
                        Err(Error::MissingObject(_))
                    ));
                }
            });
            assert_eq!(
                super::super::hotpath_counters().pack_catalog_opens,
                0,
                "bypassed large MIDX must not trigger catalog reopen on misses"
            );
            assert!(io.dir_opens <= 1, "expected <= 1 dir_open, got {io:?}");
        }
        Ok(())
    }

    /// Review Finding #3: warm sessions detect standalone MIDX replacement and
    /// incremental MIDX chain growth publishing MIDX-only packs (no new `.idx`).
    #[test]
    fn midx_replacement_and_chain_growth_refresh_on_miss() -> Result<(), Box<dyn std::error::Error>>
    {
        let dir = tempfile::tempdir()?;
        let root = dir.path();
        git(root, &["init", "-q", "-b", "main"])?;
        let pack_dir = root.join(".git/objects/pack");
        std::fs::create_dir_all(&pack_dir)?;
        let anchor = Anchor::open(&pack_dir, crate::fsx::Root::CommonDir)?;

        let blobs1 = vec![b"midx-refresh-base-1\n".to_vec()];
        let (idx1, oids1) = write_fixture_pack(&pack_dir, HashKind::Sha1, &blobs1, false)?;
        let parsed1 = Index::parse(
            HashKind::Sha1,
            pack::read_index(&anchor, &idx1, HashKind::Sha1, PACK_INDEX_LIMIT)?.ok_or("idx1")?,
        )?;
        let rows1: BTreeMap<Oid, u64> = parsed1.rows().collect::<Result<_, _>>()?;
        let raw_midx1 = crate::store::midx::encode(
            HashKind::Sha1,
            &BTreeMap::from([(idx1.clone(), rows1.clone())]),
        )?;
        std::fs::write(pack_dir.join("multi-pack-index"), &raw_midx1)?;

        let db = Repository::discover(root)?.object_database()?;
        let mut session = ReadSession::new(&db);
        for _ in 0..3 {
            assert_eq!(
                session.read_header(oids1[0])?,
                (ObjectKind::Blob, blobs1[0].len() as u64)
            );
        }

        // 1. Standalone MIDX replacement publishing a MIDX-only pack (remove its `.idx`!).
        let blobs2 = vec![b"midx-refresh-new-standalone\n".to_vec()];
        let (idx2, oids2) = write_fixture_pack(&pack_dir, HashKind::Sha1, &blobs2, false)?;
        let parsed2 = Index::parse(
            HashKind::Sha1,
            pack::read_index(&anchor, &idx2, HashKind::Sha1, PACK_INDEX_LIMIT)?.ok_or("idx2")?,
        )?;
        let rows2: BTreeMap<Oid, u64> = parsed2.rows().collect::<Result<_, _>>()?;
        std::fs::remove_file(pack_dir.join(std::str::from_utf8(&idx2)?))?;
        let raw_midx2 = crate::store::midx::encode(
            HashKind::Sha1,
            &BTreeMap::from([(idx1.clone(), rows1.clone()), (idx2.clone(), rows2.clone())]),
        )?;
        let tmp_midx = pack_dir.join("multi-pack-index.new");
        std::fs::write(&tmp_midx, &raw_midx2)?;
        std::fs::rename(&tmp_midx, pack_dir.join("multi-pack-index"))?;

        assert_eq!(
            session.read_header(oids2[0])?,
            (ObjectKind::Blob, blobs2[0].len() as u64)
        );
        assert_eq!(session.read(oids2[0])?.data, blobs2[0]);

        // 2. Incremental MIDX chain growth publishing a new MIDX-only layer (no new `.idx`).
        let midx_dir = pack_dir.join("multi-pack-index.d");
        std::fs::create_dir_all(&midx_dir)?;
        std::fs::remove_file(pack_dir.join("multi-pack-index"))?;
        let layer1 = crate::store::midx::encode_v2(
            HashKind::Sha1,
            &BTreeMap::from([(idx1.clone(), rows1)]),
        )?;
        let c1 =
            Oid::from_bytes(HashKind::Sha1, &layer1[layer1.len() - 20..]).map_err(Error::from)?;
        let h1 = String::from_utf8(c1.to_hex().map_err(Error::from)?)?;
        std::fs::write(
            midx_dir.join(format!("multi-pack-index-{h1}.midx")),
            &layer1,
        )?;
        std::fs::write(midx_dir.join("multi-pack-index-chain"), format!("{h1}\n"))?;

        let mut chain_session = ReadSession::new(&db);
        for _ in 0..3 {
            assert_eq!(
                chain_session.read_header(oids1[0])?,
                (ObjectKind::Blob, blobs1[0].len() as u64)
            );
        }
        // Now append layer 2 (MIDX-only pack 2) to the chain atomically!
        let layer2 =
            crate::store::midx::encode_v2(HashKind::Sha1, &BTreeMap::from([(idx2, rows2)]))?;
        let c2 =
            Oid::from_bytes(HashKind::Sha1, &layer2[layer2.len() - 20..]).map_err(Error::from)?;
        let h2 = String::from_utf8(c2.to_hex().map_err(Error::from)?)?;
        std::fs::write(
            midx_dir.join(format!("multi-pack-index-{h2}.midx")),
            &layer2,
        )?;
        let tmp_chain = midx_dir.join("multi-pack-index-chain.new");
        std::fs::write(&tmp_chain, format!("{h1}\n{h2}\n"))?;
        std::fs::rename(&tmp_chain, midx_dir.join("multi-pack-index-chain"))?;

        assert_eq!(
            chain_session.read_header(oids2[0])?,
            (ObjectKind::Blob, blobs2[0].len() as u64)
        );
        assert_eq!(
            chain_session.read_headers_batch(&[oids1[0], oids2[0]])?,
            vec![
                Some((ObjectKind::Blob, blobs1[0].len() as u64)),
                Some((ObjectKind::Blob, blobs2[0].len() as u64)),
            ]
        );
        Ok(())
    }

    /// Review Finding #6: independent warm sessions exercise catalog refresh on
    /// a newly published pack (while old packs stay intact) for `read_header`,
    /// `read_arc` / `read`, and `read_headers_batch` as each API's FIRST reader.
    #[test]
    fn catalog_refresh_on_miss_works_independently_for_header_payload_and_batch()
    -> Result<(), Box<dyn std::error::Error>> {
        for shared in [false, true] {
            let dir = tempfile::tempdir()?;
            let alt = dir.path().join("alt");
            let repo = dir.path().join("repo");
            std::fs::create_dir_all(&alt)?;
            std::fs::create_dir_all(&repo)?;
            git(&repo, &["init", "-q", "-b", "main"])?;
            let pack_target = if shared {
                git(&alt, &["init", "-q", "-b", "main"])?;
                std::fs::create_dir_all(repo.join(".git/objects/info"))?;
                std::fs::write(
                    repo.join(".git/objects/info/alternates"),
                    format!("{}\n", alt.join(".git/objects").display()),
                )?;
                alt.join(".git/objects/pack")
            } else {
                repo.join(".git/objects/pack")
            };
            std::fs::create_dir_all(&pack_target)?;

            let init_blobs = vec![format!("init-pack-{shared}\n").into_bytes()];
            let (_, init_oids) =
                write_fixture_pack(&pack_target, HashKind::Sha1, &init_blobs, false)?;

            let db = Repository::discover(&repo)?.object_database()?;
            let mut s_hdr = ReadSession::new(&db);
            let mut s_arc = ReadSession::new(&db);
            let mut s_batch = ReadSession::new(&db);
            // Warm all three independent sessions on the initial pack.
            for _ in 0..3 {
                assert_eq!(
                    s_hdr.read_header(init_oids[0])?,
                    (ObjectKind::Blob, init_blobs[0].len() as u64)
                );
            }
            assert_eq!(s_arc.read_arc(init_oids[0])?.data, init_blobs[0]);
            assert_eq!(
                s_batch.read_headers_batch(&init_oids)?,
                vec![Some((ObjectKind::Blob, init_blobs[0].len() as u64))]
            );

            // Publish a brand-new incremental pack containing a novel OID while
            // keeping the old pack completely intact!
            let novel_blobs = vec![format!("novel-pack-object-{shared}\n").into_bytes()];
            let (_, novel_oids) =
                write_fixture_pack(&pack_target, HashKind::Sha1, &novel_blobs, false)?;

            // Each API is the VERY FIRST reader of `novel_oids[0]` on its own session.
            assert_eq!(
                s_hdr.read_header(novel_oids[0])?,
                (ObjectKind::Blob, novel_blobs[0].len() as u64)
            );
            assert_eq!(s_arc.read_arc(novel_oids[0])?.data, novel_blobs[0]);
            assert_eq!(
                s_batch.read_headers_batch(&[init_oids[0], novel_oids[0]])?,
                vec![
                    Some((ObjectKind::Blob, init_blobs[0].len() as u64)),
                    Some((ObjectKind::Blob, novel_blobs[0].len() as u64)),
                ]
            );
        }
        Ok(())
    }

    /// Review Findings #7 & #10: `checkout_blob` continues streaming from a
    /// later alternate when an earlier alternate has an unrelated pack, AND
    /// handles a retired loose blob cleanly without returning NotFound.
    #[test]
    fn checkout_blob_streams_from_later_alternate_and_handles_retired_loose()
    -> Result<(), Box<dyn std::error::Error>> {
        let dir = tempfile::tempdir()?;
        let alt_a = dir.path().join("alt_a");
        let alt_b = dir.path().join("alt_b");
        let repo = dir.path().join("repo");
        for p in [&alt_a, &alt_b, &repo] {
            std::fs::create_dir_all(p)?;
            git(p, &["init", "-q", "-b", "main"])?;
        }
        // Alt A has an unrelated pack; Alt B holds the target direct blob.
        let (_, _) = write_fixture_pack(
            &alt_a.join(".git/objects/pack"),
            HashKind::Sha1,
            &[b"unrelated-in-alt-a\n".to_vec()],
            false,
        )?;
        let target_body = vec![b'B'; 4096];
        let (_, oids_b) = write_fixture_pack(
            &alt_b.join(".git/objects/pack"),
            HashKind::Sha1,
            std::slice::from_ref(&target_body),
            false,
        )?;
        std::fs::create_dir_all(repo.join(".git/objects/info"))?;
        std::fs::write(
            repo.join(".git/objects/info/alternates"),
            format!(
                "{}\n{}\n",
                alt_a.join(".git/objects").display(),
                alt_b.join(".git/objects").display()
            ),
        )?;

        let db = Repository::discover(&repo)?.object_database()?;
        let mut session = ReadSession::new(&db);
        super::super::reset_hotpath_counters();
        let mut out = Vec::new();
        let local_loose = session.checkout_blob(oids_b[0], &mut out)?;
        assert!(!local_loose);
        assert_eq!(out, target_body);
        assert_eq!(
            super::super::hotpath_counters().streamed_blob_bytes,
            target_body.len(),
            "expected checkout_blob to stream from alt B after alt A pack miss"
        );

        // Finding #10: `loose::stream_blob` returns Ok(false) when the loose file
        // is missing/retired before open, allowing checkout_blob to fall back cleanly
        // to the packed copy in the alternate!
        let alt_b_anchor = Anchor::open(&alt_b.join(".git/objects"), crate::fsx::Root::Alternate)?;
        let mut sink = Vec::new();
        assert!(!loose::stream_blob(&alt_b_anchor, oids_b[0], &mut sink)?);
        assert!(sink.is_empty());
        Ok(())
    }

    /// Review Finding #8: `can_order_by_pack` enables shared-repo ordering and
    /// `order_by_pack` carries unresolved IDs across local + multiple alternates
    /// with distinct `(store, slot)` keys.
    #[test]
    fn order_by_pack_orders_local_and_multi_alternate_stores()
    -> Result<(), Box<dyn std::error::Error>> {
        let dir = tempfile::tempdir()?;
        let alt_a = dir.path().join("alt_a");
        let alt_b = dir.path().join("alt_b");
        let repo = dir.path().join("repo");
        for p in [&alt_a, &alt_b, &repo] {
            std::fs::create_dir_all(p)?;
            git(p, &["init", "-q", "-b", "main"])?;
        }
        let local_blobs: Vec<Vec<u8>> = (0..4u32)
            .map(|i| format!("order-local-{i}\n").into_bytes())
            .collect();
        let alt_a_blobs: Vec<Vec<u8>> = (0..4u32)
            .map(|i| format!("order-alt-a-{i}\n").into_bytes())
            .collect();
        let alt_b_blobs: Vec<Vec<u8>> = (0..4u32)
            .map(|i| format!("order-alt-b-{i}\n").into_bytes())
            .collect();
        let (_, local_oids) = write_fixture_pack(
            &repo.join(".git/objects/pack"),
            HashKind::Sha1,
            &local_blobs,
            false,
        )?;
        let (_, alt_a_oids) = write_fixture_pack(
            &alt_a.join(".git/objects/pack"),
            HashKind::Sha1,
            &alt_a_blobs,
            false,
        )?;
        let (_, alt_b_oids) = write_fixture_pack(
            &alt_b.join(".git/objects/pack"),
            HashKind::Sha1,
            &alt_b_blobs,
            false,
        )?;
        std::fs::create_dir_all(repo.join(".git/objects/info"))?;
        std::fs::write(
            repo.join(".git/objects/info/alternates"),
            format!(
                "{}\n{}\n",
                alt_a.join(".git/objects").display(),
                alt_b.join(".git/objects").display()
            ),
        )?;

        let db = Repository::discover(&repo)?.object_database()?;
        assert!(!db.local_only());
        assert!(db.can_order_by_pack());
        let mut session = ReadSession::new(&db);

        // Interleave IDs in reverse store & reverse offset order.
        let mut ids = vec![
            alt_b_oids[3],
            alt_a_oids[3],
            local_oids[3],
            alt_b_oids[0],
            alt_a_oids[0],
            local_oids[0],
        ];
        super::super::reset_hotpath_counters();
        session.order_by_pack(&mut ids, || Ok::<_, Error>(()))?;
        assert_eq!(super::super::hotpath_counters().pack_ordered_objects, 6);
        // Must group by store (local -> alt_a -> alt_b) and ascending offset within each pack!
        assert_eq!(
            ids,
            vec![
                local_oids[0],
                local_oids[3],
                alt_a_oids[0],
                alt_a_oids[3],
                alt_b_oids[0],
                alt_b_oids[3],
            ]
        );
        Ok(())
    }

    /// Review Finding #9: exercise `InspectionObjects::batch_headers` (the sole
    /// caller of `ObjectDatabase::parallel_headers`) with >= 32 alternate-backed
    /// IDs across SHA-1 and SHA-256, proving the batch path is dispatched.
    #[test]
    fn inspection_batch_headers_dispatches_to_alternate_batch_path()
    -> Result<(), Box<dyn std::error::Error>> {
        for hash in [HashKind::Sha1, HashKind::Sha256] {
            let hash_name = match hash {
                HashKind::Sha1 => "sha1",
                HashKind::Sha256 => "sha256",
            };
            let dir = tempfile::tempdir()?;
            let alt = dir.path().join("alt");
            let shared = dir.path().join("shared");
            std::fs::create_dir_all(&alt)?;
            std::fs::create_dir_all(&shared)?;
            git(
                &alt,
                &["init", "-q", "-b", "main", "--object-format", hash_name],
            )?;
            git(
                &shared,
                &["init", "-q", "-b", "main", "--object-format", hash_name],
            )?;
            let blobs: Vec<Vec<u8>> = (0..64u32)
                .map(|i| format!("dispatch-{hash_name}-{i:03}\n").into_bytes())
                .collect();
            let (_, oids) =
                write_fixture_pack(&alt.join(".git/objects/pack"), hash, &blobs, false)?;
            std::fs::create_dir_all(shared.join(".git/objects/info"))?;
            std::fs::write(
                shared.join(".git/objects/info/alternates"),
                format!("{}\n", alt.join(".git/objects").display()),
            )?;

            let db = Repository::discover(&shared)?.object_database()?;
            assert!(
                db.parallel_headers(),
                "{hash_name}: parallel_headers() must enable batch dispatch on alternate-backed repos"
            );

            let core_repo = crate::Repository::discover(&shared)?;
            let mut objects =
                crate::inspection::InspectionObjects::new(&core_repo, &core_repo.common_anchor()?)?;
            let ids: Vec<crate::ObjectId> = oids.iter().copied().map(Into::into).collect();
            let mut headers = crate::inspection::IdMap::default();
            reset_odb_perf_counters();
            objects.batch_headers(&ids, &mut headers)?;
            // `read_headers_batch` scans shards once and performs ZERO loose probes;
            // reverting `parallel_headers()` would fall back to `self.header(id)` which
            // performs 2+2 cold loose probes!
            assert_eq!(
                odb_perf_counters().loose_probes,
                0,
                "{hash_name}: expected batch_headers to dispatch to read_headers_batch (0 loose probes)"
            );
            assert_eq!(headers.len(), 64);
            for (id, body) in ids.iter().zip(&blobs) {
                assert_eq!(
                    headers.get(id),
                    Some(&(crate::ObjectKind::Blob, body.len() as u64))
                );
            }
        }
        Ok(())
    }

    /// Review Finding #4: `read_headers_batch` with bypassed loose Bloom filters
    /// across multiple populated alternates resolves every OID accurately with
    /// compacted O(|remaining|) bitmask tracking (no unbounded HashSet).
    #[test]
    fn header_batch_probe_tracking_bounded_across_alternates_and_batches()
    -> Result<(), Box<dyn std::error::Error>> {
        let dir = tempfile::tempdir()?;
        let repo = dir.path().join("repo");
        std::fs::create_dir_all(&repo)?;
        git(&repo, &["init", "-q", "-b", "main"])?;
        let mut alt_lines = String::new();
        let mut last_oids = Vec::new();
        let mut last_blobs = Vec::new();
        for a in 0..4usize {
            let alt = dir.path().join(format!("alt{a}"));
            std::fs::create_dir_all(&alt)?;
            git(&alt, &["init", "-q", "-b", "main"])?;
            // Plant a loose object in shard `00`..`ff` for earlier alternates so
            // `alt_no_loose` is false and every lookup probes loose when Bloom is bypassed.
            let tmp = alt.join(".git/tmp-seed");
            std::fs::write(&tmp, format!("seed-loose-alt-{a}\n"))?;
            let _ = git(&alt, &["hash-object", "-w", tmp.to_str().ok_or("utf8")?])?;
            let _ = std::fs::remove_file(&tmp);
            if a == 3 {
                last_blobs = (0..128u32)
                    .map(|i| format!("last-alt-blob-{i:04}\n").into_bytes())
                    .collect();
                let (_, oids) = write_fixture_pack(
                    &alt.join(".git/objects/pack"),
                    HashKind::Sha1,
                    &last_blobs,
                    false,
                )?;
                last_oids = oids;
            }
            alt_lines.push_str(&format!("{}\n", alt.join(".git/objects").display()));
        }
        std::fs::create_dir_all(repo.join(".git/objects/info"))?;
        std::fs::write(repo.join(".git/objects/info/alternates"), alt_lines)?;

        let db = Repository::discover(&repo)?.object_database()?;
        let mut session = ReadSession::for_writes(&db); // disables loose Bloom across all alternates
        let missing = loose::object_id(HashKind::Sha1, ObjectKind::Blob, b"batch-bound-missing")?;
        let mut query = last_oids.clone();
        query.push(missing);
        let got = session.read_headers_batch(&query)?;
        assert_eq!(got.len(), last_oids.len() + 1);
        for (hdr, body) in got[..last_oids.len()].iter().zip(&last_blobs) {
            assert_eq!(*hdr, Some((ObjectKind::Blob, body.len() as u64)));
        }
        assert_eq!(got[last_oids.len()], None);
        Ok(())
    }
}
