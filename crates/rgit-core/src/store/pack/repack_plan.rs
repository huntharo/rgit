//! Multi-core, deterministic, RSS-bounded hierarchical delta repack planner for `rgit`
//! (100% Git packfile v2 compatible, SHA-1 and SHA-256).
//!
//! All pure planning and delta-encoding algorithms live in `rgit_kernel::pack::{plan, delta}`
//! (ADR-0005). This module handles I/O orchestration, handle-anchored spill storage (`plan.tmp`),
//! compact contiguous path storage (`PathArena`), parallel worker pools, and streaming emission
//! (both single-pack and `--max-pack-size` split-pack).
//!
//! Key guarantees:
//! - **100% deterministic across thread counts**: `pack.threads=1` and `pack.threads=N` produce
//!   byte-identical `.pack`, `.idx`, and `.rev` files via `AtomicU32::fetch_min` rank reduction,
//!   canonical `(commit_rank, path_bytes)` tie-breaking, associative top-K root retention,
//!   stateless Stage-4 delta evaluation, and kernel-canonical Stage-5 emission order.
//! - **Bounded peak RSS**: governed by `repack.plannerMemoryLimit` (default `2 GiB`) and
//!   `pack.windowMemory`, using a 256 KiB 16-bit OID fanout index (replacing hash maps), a
//!   contiguous `PathArena` (zero per-path `Vec` allocs), flat CSR grouping/history structures,
//!   bounded `SharedPackWindows`, bounded `CrossPathConfig`, and anchored `plan.tmp` payload spill.
//! - **Read-path depth protection**: enforces `HEAD` trees (`depth = 0`), `HEAD` blobs
//!   (`depth <= 1`), recent first-parent `HEAD~32` regular-file blobs (`depth <= 2`), commits
//!   (`depth <= 4` with `>=25%` & `>=96 B` savings gate), and general objects (`depth <= 40`).

use std::collections::{BTreeSet, HashMap, HashSet, VecDeque};
use std::fs::File;
use std::hash::{BuildHasher, Hasher};
use std::io::{BufWriter, Write};
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicBool, AtomicU32, AtomicUsize, Ordering},
};

use rgit_kernel::{
    oid::{HashKind, ObjectKind, Oid},
    pack::{
        delta::{DeltaScratch, PreparedBase, encode_delta_with_prepared_into},
        plan::{
            CommitDeltaGate, CrossPathConfig, CrossPathHit, CrossPathIndex, CrossPathRoot,
            CrossPathViewScratch, DEFAULT_MAX_DEPTH, DEFAULT_RECENT_HISTORY_WINDOW, EmissionNode,
            GroupMember, HybridSketch, NO_PARENT, ObjectRole, RoleDepthBudgets,
            accept_cross_path_edges, compute_emission_order, compute_subtree_bounds,
            normalize_version_path, plan_group, sketch_object, validate_delta_forest,
        },
    },
    tree::TreeMode,
};

use crate::{
    Error, ObjectId,
    fsx::Anchor,
    store::odb::{Object, ObjectDatabase, ReadSession, VerifiedRawBase},
    write::{failpoint, object::compress_with},
};

use super::write::PackWriter;

/// Default planner memory cap (`2 GiB`) when `repack.plannerMemoryLimit` is unset.
pub(crate) const DEFAULT_PLANNER_MEMORY_LIMIT: usize = 2 * 1024 * 1024 * 1024;

const PAYLOAD_WRITE_BUF_BYTES: usize = 256 * 1024;
const PAYLOAD_READ_CACHE_BYTES: usize = 256 * 1024;
const WORKER_FLUSH_BYTES: usize = 2 * 1024 * 1024;
const WORKER_FLUSH_RECS: usize = 2048;
const SINGLETON_CHUNK_SIZE: usize = 128;
const SMALL_GROUP_THRESHOLD: usize = 128;
const SMALL_GROUP_CHUNK_OBJECTS: usize = 256;
const SMALL_GROUP_CHUNK_MAX_GROUPS: usize = 16;
const MAX_COMMIT_GROUP_CHUNK: usize = 256;
const MAX_CONTENT_GROUP_CHUNK: usize = 512;
const CONTENT_GROUP_SPLIT_THRESHOLD: usize = 768;
const STAGE4_DEPTH_HEADROOM: u8 = 4;
const MAX_TREE_WALK_DEPTH: usize = 256;
const MAX_DIFF_TREE_DEPTH: usize = 32;
const MAX_RECENT_BLOBS: usize = 16_384;
const MAX_INTERNED_PATH_LEN: usize = 4096;
const LARGE_RAW_COPY_MIN_BYTES: usize = 16 * 1024 * 1024;
pub(crate) const PLAN_SPILL_FILE: &[u8] = b"plan.tmp";

/// Configuration for hierarchical delta planning.
#[derive(Clone, Copy, Debug)]
pub(crate) struct PlannerConfig {
    pub max_depth: u8,
    pub threads: usize,
    pub memory_limit_bytes: usize,
    pub window_memory_bytes: Option<usize>,
    pub spill_threshold_override: Option<usize>,
}

impl Default for PlannerConfig {
    fn default() -> Self {
        Self {
            max_depth: DEFAULT_MAX_DEPTH,
            threads: 1,
            memory_limit_bytes: DEFAULT_PLANNER_MEMORY_LIMIT,
            window_memory_bytes: None,
            spill_threshold_override: None,
        }
    }
}

/// Resolved planner budgets. Output-affecting budgets (`path_arena_max_bytes`,
/// `group_lru_bytes`, `stage4_budget_bytes`, `max_stage4_roots_per_kind`) are
/// strictly independent of `threads` so `threads=1` and `threads=N` produce
/// byte-identical packs.
#[derive(Clone, Copy, Debug)]
struct PlannerBudgets {
    path_arena_max_bytes: usize,
    group_lru_bytes: usize,
    stage4_budget_bytes: usize,
    max_stage4_roots_per_kind: usize,
    payload_spill_threshold: usize,
    shared_window_bytes: usize,
    worker_delta_cache_bytes: usize,
    stage4_lru_bytes: usize,
    main_walk_delta_cache_bytes: usize,
}

impl PlannerBudgets {
    fn compute(cfg: PlannerConfig, pool_size: usize) -> Self {
        let unlimited = cfg.memory_limit_bytes == usize::MAX;
        let budget = cfg.memory_limit_bytes.max(1024 * 1024);

        // At the 2 GiB default: path_arena = 512 MiB, group_lru = 16 MiB,
        // stage4 = 256 MiB / 250_000 roots, payload_spill = 64 MiB,
        // shared_window = 128 MiB, delta_total = 192 MiB, main_walk = 64 MiB.
        // Limits above 2 GiB scale cleanly; `repack.plannerMemoryLimit=0` (`usize::MAX`)
        // removes the arena, Stage-4, and payload-spill caps while still honoring
        // explicit `pack.windowMemory` when set.
        let path_arena_max_bytes = if unlimited {
            usize::MAX
        } else {
            (budget / 4).max(64 * 1024)
        };

        let mut group_lru_bytes = if unlimited {
            256 * 1024 * 1024
        } else if budget <= DEFAULT_PLANNER_MEMORY_LIMIT {
            (budget / 64).clamp(256 * 1024, 16 * 1024 * 1024)
        } else {
            (budget / 128).clamp(16 * 1024 * 1024, 256 * 1024 * 1024)
        };

        let mut stage4_budget_bytes = if unlimited {
            usize::MAX
        } else {
            (budget / 8).max(256 * 1024)
        };
        if let Some(wm) = cfg.window_memory_bytes.filter(|&w| w > 0) {
            group_lru_bytes = group_lru_bytes.min(wm.max(64 * 1024));
            stage4_budget_bytes = stage4_budget_bytes.min(wm.max(64 * 1024));
        }

        let max_stage4_roots_per_kind = if stage4_budget_bytes == usize::MAX {
            usize::MAX
        } else if budget <= DEFAULT_PLANNER_MEMORY_LIMIT {
            (stage4_budget_bytes / 1024).min(250_000)
        } else {
            stage4_budget_bytes / 1024
        };

        let payload_spill_threshold = cfg.spill_threshold_override.unwrap_or_else(|| {
            if unlimited {
                usize::MAX
            } else {
                (budget / 32).max(1024 * 1024)
            }
        });

        let shared_window_bytes = if unlimited {
            1024 * 1024 * 1024
        } else if budget < 32 * 1024 * 1024 {
            (budget / 8).max(512 * 1024)
        } else {
            (budget / 16).clamp(4 * 1024 * 1024, 1024 * 1024 * 1024)
        };

        let delta_total = if unlimited {
            1024 * 1024 * 1024
        } else if budget <= DEFAULT_PLANNER_MEMORY_LIMIT {
            (budget / 8).clamp(2 * 1024 * 1024, 192 * 1024 * 1024)
        } else {
            ((budget / 32).saturating_mul(3)).clamp(192 * 1024 * 1024, 1024 * 1024 * 1024)
        };
        let worker_delta_cap = if unlimited || budget > DEFAULT_PLANNER_MEMORY_LIMIT {
            128 * 1024 * 1024
        } else {
            24 * 1024 * 1024
        };
        let worker_delta_cache_bytes = if let Some(per_worker) = delta_total.checked_div(pool_size)
        {
            let mut per = per_worker.clamp(1024 * 1024, worker_delta_cap);
            if let Some(wm) = cfg.window_memory_bytes.filter(|&w| w > 0) {
                per = per.min(wm.max(256 * 1024));
            }
            per
        } else {
            delta_total.min(if budget <= DEFAULT_PLANNER_MEMORY_LIMIT {
                64 * 1024 * 1024
            } else {
                256 * 1024 * 1024
            })
        };

        let main_walk_delta_cache_bytes = if unlimited {
            512 * 1024 * 1024
        } else if budget <= DEFAULT_PLANNER_MEMORY_LIMIT {
            (budget / 16).clamp(1024 * 1024, 64 * 1024 * 1024)
        } else {
            (budget / 32).clamp(64 * 1024 * 1024, 512 * 1024 * 1024)
        };

        let stage4_lru_budget = if unlimited {
            512 * 1024 * 1024
        } else {
            budget / 16
        };
        let stage4_lru_bytes = if let Some(per_worker) = stage4_lru_budget.checked_div(pool_size) {
            let cap = if budget <= DEFAULT_PLANNER_MEMORY_LIMIT {
                16 * 1024 * 1024
            } else {
                64 * 1024 * 1024
            };
            per_worker.clamp(1024 * 1024, cap)
        } else if unlimited {
            256 * 1024 * 1024
        } else if budget <= DEFAULT_PLANNER_MEMORY_LIMIT {
            (budget / 16).clamp(1024 * 1024, 32 * 1024 * 1024)
        } else {
            (budget / 32).clamp(32 * 1024 * 1024, 256 * 1024 * 1024)
        };

        Self {
            path_arena_max_bytes,
            group_lru_bytes,
            stage4_budget_bytes,
            max_stage4_roots_per_kind,
            payload_spill_threshold,
            shared_window_bytes,
            worker_delta_cache_bytes,
            stage4_lru_bytes,
            main_walk_delta_cache_bytes,
        }
    }
}

/// Telemetry exposed for deterministic audit/scaling/policy tests.
#[cfg(test)]
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct PlanTelemetry {
    pub spilled: bool,
    pub stage4_budget_capped: bool,
    pub max_depth_observed: u8,
    pub max_head_tree_depth: u8,
    pub max_head_blob_depth: u8,
    pub max_recent_blob_depth: u8,
    pub recent_blob_count: usize,
    pub stage4_accepted_edges: usize,
    pub streamed_raw_copies: usize,
}

/// Fast non-cryptographic hasher tuned for already-cryptographic OID keys
/// and short integer/pair keys (zero `RandomState`).
#[derive(Default, Clone, Copy)]
struct OidBuildHasher;

#[derive(Default)]
struct OidHasher(u64);

impl BuildHasher for OidBuildHasher {
    type Hasher = OidHasher;

    #[inline]
    fn build_hasher(&self) -> Self::Hasher {
        OidHasher(0)
    }
}

impl Hasher for OidHasher {
    #[inline]
    fn finish(&self) -> u64 {
        self.0
    }

    #[inline]
    fn write(&mut self, bytes: &[u8]) {
        const K: u64 = 0x517c_c1b7_2722_0a95;
        if bytes.len() == 20 || bytes.len() == 32 {
            let v = u64::from_le_bytes([
                bytes[0], bytes[1], bytes[2], bytes[3], bytes[4], bytes[5], bytes[6], bytes[7],
            ]);
            self.0 = self.0.rotate_left(5).wrapping_mul(K) ^ v;
            return;
        }
        let mut h = self.0;
        let (chunks, rem) = bytes.as_chunks::<8>();
        for &c in chunks {
            let v = u64::from_le_bytes(c);
            h = (h.rotate_left(5) ^ v).wrapping_mul(K);
        }
        for &b in rem {
            h = (h.rotate_left(5) ^ u64::from(b)).wrapping_mul(K);
        }
        self.0 = h;
    }

    #[inline]
    fn write_u8(&mut self, i: u8) {
        self.0 = (self.0.rotate_left(5) ^ u64::from(i)).wrapping_mul(0x517c_c1b7_2722_0a95);
    }

    #[inline]
    fn write_u32(&mut self, i: u32) {
        self.0 = (self.0.rotate_left(5) ^ u64::from(i)).wrapping_mul(0x517c_c1b7_2722_0a95);
    }

    #[inline]
    fn write_u64(&mut self, i: u64) {
        self.0 = (self.0.rotate_left(5) ^ i).wrapping_mul(0x517c_c1b7_2722_0a95);
    }

    #[inline]
    fn write_usize(&mut self, i: usize) {
        self.0 = (self.0.rotate_left(5) ^ (i as u64)).wrapping_mul(0x517c_c1b7_2722_0a95);
    }
}

type OidSet = HashSet<ObjectId, OidBuildHasher>;

#[inline]
fn fx_hash_bytes(bytes: &[u8]) -> u64 {
    const K: u64 = 0x517c_c1b7_2722_0a95;
    let mut h = K ^ (bytes.len() as u64);
    let (chunks, rem) = bytes.as_chunks::<8>();
    for &c in chunks {
        h = (h.rotate_left(5) ^ u64::from_le_bytes(c)).wrapping_mul(K);
    }
    for &b in rem {
        h = (h.rotate_left(5) ^ u64::from(b)).wrapping_mul(K);
    }
    h ^= h >> 30;
    h = h.wrapping_mul(0xbf58_476d_1ce4_e5b9);
    h ^= h >> 27;
    h = h.wrapping_mul(0x94d0_49bb_1331_11eb);
    h ^ (h >> 31)
}

/// 256 KiB exact OID -> index lookup backed by the already-sorted `remaining: &[Oid]`
/// slice (eliminates ~550–750 MiB `HashMap<ObjectId, u32>` on 9M–12M object repos).
struct OidFanout<'a> {
    oids: &'a [Oid],
    buckets: Vec<u32>,
}

impl<'a> OidFanout<'a> {
    fn new(oids: &'a [Oid]) -> Self {
        debug_assert!(oids.windows(2).all(|w| w[0] < w[1]));
        let mut counts = vec![0u32; 65_536];
        for oid in oids {
            counts[Self::prefix16(*oid)] += 1;
        }
        let mut buckets = Vec::with_capacity(65_537);
        let mut acc = 0u32;
        for c in counts {
            buckets.push(acc);
            acc += c;
        }
        buckets.push(acc);
        Self { oids, buckets }
    }

    #[inline]
    fn prefix16(oid: Oid) -> usize {
        let b = oid.as_bytes();
        ((b[0] as usize) << 8) | (b[1] as usize)
    }

    #[inline]
    fn get(&self, oid: Oid) -> Option<u32> {
        let p = Self::prefix16(oid);
        let start = self.buckets[p] as usize;
        let end = self.buckets[p + 1] as usize;
        if start == end {
            return None;
        }
        self.oids[start..end]
            .binary_search(&oid)
            .ok()
            .map(|rel| (start + rel) as u32)
    }

    #[inline]
    fn contains(&self, oid: Oid) -> bool {
        self.get(oid).is_some()
    }
}

/// Compact contiguous byte arena for interning native path bytes with zero per-path
/// `Vec<u8>` heap allocations and zero duplicate key copies.
struct PathArena {
    bytes: Vec<u8>,
    offsets: Vec<u32>,
    slots: Vec<u32>,
    mask: usize,
    max_bytes: usize,
}

impl PathArena {
    fn new(max_bytes: usize) -> Self {
        Self {
            bytes: Vec::new(),
            offsets: vec![0, 0], // ID 0 is always b"".
            slots: Vec::new(),
            mask: 0,
            max_bytes,
        }
    }

    #[inline]
    fn len(&self) -> usize {
        self.offsets.len() - 1
    }

    #[inline]
    fn get(&self, id: u32) -> &[u8] {
        let idx = id as usize;
        let s = self.offsets[idx] as usize;
        let e = self.offsets[idx + 1] as usize;
        &self.bytes[s..e]
    }

    fn ensure_table(&mut self) {
        let count = self.len();
        let cap = self.slots.len();
        if cap == 0 {
            let init = 64usize;
            self.slots = vec![u32::MAX; init];
            self.mask = init - 1;
            return;
        }
        if count.saturating_mul(2) < cap {
            return;
        }
        let new_cap = cap.saturating_mul(2);
        let new_mask = new_cap - 1;
        let mut new_slots = vec![u32::MAX; new_cap];
        for id in 1..count as u32 {
            let h = fx_hash_bytes(self.get(id));
            let mut idx = (h as usize) & new_mask;
            while new_slots[idx] != u32::MAX {
                idx = (idx + 1) & new_mask;
            }
            new_slots[idx] = id;
        }
        self.slots = new_slots;
        self.mask = new_mask;
    }

    fn intern(&mut self, path: &[u8]) -> u32 {
        if path.is_empty() || path.len() > MAX_INTERNED_PATH_LEN {
            return 0;
        }
        self.ensure_table();
        let h = fx_hash_bytes(path);
        let mask = self.mask;
        let mut idx = (h as usize) & mask;
        loop {
            let slot = self.slots[idx];
            if slot == u32::MAX {
                break;
            }
            if self.get(slot) == path {
                return slot;
            }
            idx = (idx + 1) & mask;
        }
        let new_end = self.bytes.len().saturating_add(path.len());
        if new_end > self.max_bytes
            || new_end > u32::MAX as usize
            || self.offsets.len() >= u32::MAX as usize
        {
            return 0;
        }
        let id = self.len() as u32;
        self.bytes.extend_from_slice(path);
        self.offsets.push(self.bytes.len() as u32);
        self.slots[idx] = id;
        id
    }

    fn finish_interning(&mut self) {
        self.slots = Vec::new();
        self.mask = 0;
        self.bytes.shrink_to_fit();
        self.offsets.shrink_to_fit();
    }
}

#[inline]
fn claim_min_rank(ranks: &[AtomicU32], idx: usize, commit_rank: u32) -> bool {
    let slot = &ranks[idx];
    if slot.load(Ordering::Relaxed) <= commit_rank {
        return false;
    }
    slot.fetch_min(commit_rank, Ordering::Relaxed) > commit_rank
}

#[derive(Clone, Copy)]
enum SlotPayload {
    Store { offset: u64 },
    RawPack(VerifiedRawBase),
}

#[derive(Clone, Copy)]
struct EncodedSlot {
    payload: SlotPayload,
    comp_len: u32,
    raw_len: u32,
    parent_idx: u32,
}

impl EncodedSlot {
    const EMPTY: Self = Self {
        payload: SlotPayload::Store { offset: 0 },
        comp_len: 0,
        raw_len: 0,
        parent_idx: NO_PARENT,
    };
}

#[derive(Clone, Copy)]
struct RootBaseInfo {
    global_idx: u32,
    kind: ObjectKind,
    subtree_height: u8,
    max_root_depth: u8,
    role: ObjectRole,
    comp_len: u32,
    sketch: HybridSketch,
}

pub(crate) struct PayloadStore<'a> {
    staging: &'a Anchor,
    threshold: usize,
    mem: Vec<u8>,
    writer: Option<BufWriter<File>>,
    reader: Option<File>,
    read_cache: Vec<u8>,
    read_cache_start: u64,
    read_cache_len: usize,
    file_len: u64,
    spilled: bool,
}

impl<'a> PayloadStore<'a> {
    fn with_threshold(staging: &'a Anchor, threshold: usize) -> Self {
        Self {
            staging,
            threshold,
            mem: Vec::new(),
            writer: None,
            reader: None,
            read_cache: Vec::new(),
            read_cache_start: 0,
            read_cache_len: 0,
            file_len: 0,
            spilled: false,
        }
    }

    fn append(&mut self, bytes: &[u8]) -> Result<u64, Error> {
        if !self.spilled && self.mem.len().saturating_add(bytes.len()) <= self.threshold {
            let off = self.mem.len() as u64;
            self.mem.extend_from_slice(bytes);
            return Ok(off);
        }
        if !self.spilled {
            let f = self.staging.create_new(PLAN_SPILL_FILE, 0o600)?;
            self.spilled = true;
            let mut bw = BufWriter::with_capacity(PAYLOAD_WRITE_BUF_BYTES, f);
            if !self.mem.is_empty() {
                bw.write_all(&self.mem)?;
            }
            self.file_len = self.mem.len() as u64;
            self.mem.clear();
            self.mem.shrink_to_fit();
            self.writer = Some(bw);
            failpoint("maintenance.plan-spill-created")?;
        }
        let Some(bw) = self.writer.as_mut() else {
            return Err(crate::store::Error::Malformed("missing spill file").into());
        };
        let off = self.file_len;
        bw.write_all(bytes)?;
        self.file_len = self.file_len.saturating_add(bytes.len() as u64);
        Ok(off)
    }

    fn finish_writes(&mut self) -> Result<(), Error> {
        if self.spilled {
            if let Some(bw) = self.writer.as_mut() {
                bw.flush()?;
            }
            failpoint("maintenance.plan-spill-before-reopen")?;
            // `Anchor::create_new` opens write-only (`O_WRONLY`); close the write handle
            // and reopen read-only for Stage 5 streaming emission.
            self.writer = None;
            let (rf, _) = self.staging.open_read(PLAN_SPILL_FILE)?;
            self.reader = Some(rf);
            self.read_cache_start = 0;
            self.read_cache_len = 0;
        }
        Ok(())
    }

    fn read_into(&mut self, offset: u64, len: usize, out: &mut Vec<u8>) -> Result<(), Error> {
        out.resize(len, 0);
        if len == 0 {
            return Ok(());
        }
        if !self.spilled {
            let start = offset as usize;
            let end = start.saturating_add(len);
            if end > self.mem.len() {
                return Err(crate::store::Error::Malformed("payload store bounds").into());
            }
            out.copy_from_slice(&self.mem[start..end]);
            return Ok(());
        }
        let end = offset
            .checked_add(len as u64)
            .ok_or(crate::store::Error::Malformed(
                "payload store offset overflow",
            ))?;
        if end > self.file_len {
            return Err(crate::store::Error::Malformed("payload store bounds").into());
        }
        if self.read_cache_len > 0
            && offset >= self.read_cache_start
            && end
                <= self
                    .read_cache_start
                    .saturating_add(self.read_cache_len as u64)
        {
            let rel = (offset - self.read_cache_start) as usize;
            out.copy_from_slice(&self.read_cache[rel..rel + len]);
            return Ok(());
        }
        let Some(f) = self.reader.as_mut() else {
            return Err(crate::store::Error::Malformed("missing spill file").into());
        };
        if len > PAYLOAD_READ_CACHE_BYTES {
            read_exact_at(f, out, offset)?;
            return Ok(());
        }
        if self.read_cache.len() < PAYLOAD_READ_CACHE_BYTES {
            self.read_cache.resize(PAYLOAD_READ_CACHE_BYTES, 0);
        }
        let want = ((self.file_len - offset) as usize).min(PAYLOAD_READ_CACHE_BYTES);
        let filled = read_fill_at(f, &mut self.read_cache[..want], offset, len)?;
        self.read_cache_start = offset;
        self.read_cache_len = filled;
        out.copy_from_slice(&self.read_cache[..len]);
        Ok(())
    }
}

fn read_exact_at(file: &mut File, mut buf: &mut [u8], mut offset: u64) -> Result<(), Error> {
    while !buf.is_empty() {
        let n = super::read_at_file(file, buf, offset)?;
        if n == 0 {
            return Err(std::io::Error::new(
                std::io::ErrorKind::UnexpectedEof,
                "truncated plan spill file",
            )
            .into());
        }
        offset = offset.saturating_add(n as u64);
        buf = &mut buf[n..];
    }
    Ok(())
}

fn read_fill_at(
    file: &mut File,
    buf: &mut [u8],
    offset: u64,
    min_needed: usize,
) -> Result<usize, Error> {
    let mut filled = 0usize;
    while filled < min_needed {
        let n = super::read_at_file(
            file,
            &mut buf[filled..],
            offset.saturating_add(filled as u64),
        )?;
        if n == 0 {
            return Err(std::io::Error::new(
                std::io::ErrorKind::UnexpectedEof,
                "truncated plan spill file",
            )
            .into());
        }
        filled += n;
    }
    Ok(filled)
}

impl Drop for PayloadStore<'_> {
    fn drop(&mut self) {
        self.writer = None;
        self.reader = None;
        if self.spilled {
            let _ = self.staging.unlink(PLAN_SPILL_FILE);
        }
    }
}

struct SharedStage3<'a> {
    store: PayloadStore<'a>,
    slots: Vec<EncodedSlot>,
    blob_roots: Vec<RootBaseInfo>,
    tree_roots: Vec<RootBaseInfo>,
    max_roots_per_kind: usize,
}

impl SharedStage3<'_> {
    /// Associative, commutative top-K truncation by canonical Stage-4 DAG order
    /// `(size DESC, recency ASC, global_idx/oid ASC)` so surviving roots are
    /// mathematically identical across arbitrary worker flush orders and thread counts.
    fn compact_roots(roots: &mut Vec<RootBaseInfo>, cap: usize, recency: &[u32]) {
        if cap == 0 {
            roots.clear();
            return;
        }
        if cap == usize::MAX || roots.len() <= cap {
            return;
        }
        roots.sort_unstable_by(|a, b| {
            b.sketch
                .size
                .cmp(&a.sketch.size)
                .then_with(|| recency[a.global_idx as usize].cmp(&recency[b.global_idx as usize]))
                .then_with(|| a.global_idx.cmp(&b.global_idx))
        });
        roots.truncate(cap);
    }
}

struct ParsedCommit {
    cid: Oid,
    tree: Option<Oid>,
    parent1: Option<Oid>,
    author_hash: u64,
    timestamp: i64,
}

struct Stage4Win {
    child_li: usize,
    base_li: usize,
    raw_len: u32,
    zbytes: Vec<u8>,
}

struct GroupOutRecord {
    global_idx: u32,
    rel_offset: usize,
    raw_pack: Option<VerifiedRawBase>,
    comp_len: u32,
    raw_len: u32,
    parent_idx: u32,
}

#[derive(Default)]
struct WorkerBatch {
    comp: Vec<u8>,
    recs: Vec<GroupOutRecord>,
    roots: Vec<RootBaseInfo>,
}

/// Flat 2-Vec CSR adjacency list for deduplicated commit-parent history edges.
struct HistCsr {
    offsets: Vec<u32>,
    targets: Vec<u32>,
}

impl HistCsr {
    fn from_edge_lists(n: usize, lists: &[Vec<(u32, u32)>]) -> Self {
        let mut counts = vec![0u32; n];
        let mut total = 0usize;
        for list in lists {
            for &(u, v) in list {
                if u != v && (u as usize) < n && (v as usize) < n {
                    counts[u as usize] = counts[u as usize].saturating_add(1);
                    total += 1;
                }
            }
        }
        let mut offsets = vec![0u32; n + 1];
        let mut sum = 0u32;
        for i in 0..n {
            offsets[i] = sum;
            sum = sum.saturating_add(counts[i]);
        }
        offsets[n] = sum;

        let mut targets = vec![0u32; total];
        let mut write_pos = offsets[..n].to_vec();
        for list in lists {
            for &(u, v) in list {
                if u != v && (u as usize) < n && (v as usize) < n {
                    let p = write_pos[u as usize] as usize;
                    targets[p] = v;
                    write_pos[u as usize] += 1;
                }
            }
        }
        // Sort and deduplicate each adjacency list in place so `HistCsr` is
        // bit-for-bit independent of worker edge arrival order.
        let mut compacted_off = vec![0u32; n + 1];
        let mut dst = 0usize;
        for i in 0..n {
            compacted_off[i] = dst as u32;
            let s = offsets[i] as usize;
            let e = offsets[i + 1] as usize;
            if e > s {
                targets[s..e].sort_unstable();
                let mut prev = u32::MAX;
                for pos in s..e {
                    let val = targets[pos];
                    if val != prev {
                        targets[dst] = val;
                        dst += 1;
                        prev = val;
                    }
                }
            }
        }
        compacted_off[n] = dst as u32;
        targets.truncate(dst);
        targets.shrink_to_fit();
        Self {
            offsets: compacted_off,
            targets,
        }
    }

    #[inline]
    fn neighbors(&self, u: u32) -> &[u32] {
        let i = u as usize;
        let s = self.offsets[i] as usize;
        let e = self.offsets[i + 1] as usize;
        &self.targets[s..e]
    }
}

/// Flat CSR group descriptors (eliminates millions of small per-group `Vec<u32>` allocs).
struct GroupTable {
    members: Vec<u32>,
    groups: Vec<GroupDesc>,
}

#[derive(Clone, Copy)]
struct GroupDesc {
    kind: ObjectKind,
    rep_pid: u32,
    start: u32,
    len: u32,
}

impl GroupDesc {
    #[inline]
    fn slice<'a>(&self, members: &'a [u32]) -> &'a [u32] {
        let s = self.start as usize;
        &members[s..s + self.len as usize]
    }
}

enum WorkUnit {
    Group(usize),
    GroupChunk(usize, usize),
    Singletons(usize, usize),
}

struct WorkerScratch {
    deflater: zlib_rs::Deflate,
    z_scratch: Vec<u8>,
    raw_buf: Vec<u8>,
    delta_scratch: DeltaScratch,
    cand_delta: Vec<u8>,
    best_delta: Vec<u8>,
    delta_zbuf: Vec<u8>,
    full_zbuf: Vec<u8>,
    lru: RawObjectLru,
    active_members: Vec<u32>,
    group_members_in: Vec<GroupMember>,
    local_roles: Vec<ObjectRole>,
    g2l: HashMap<u32, u32, OidBuildHasher>,
    local_hist_off: Vec<u32>,
    local_hist_tgt: Vec<u32>,
    local_hist_edges: Vec<(u32, u32)>,
    emitted: Vec<bool>,
    emitted_depth: Vec<u8>,
    emitted_parent_l: Vec<u32>,
    emitted_comp_len: Vec<u32>,
    planned_children: Vec<u32>,
    recent_q: VecDeque<u32>,
}

impl WorkerScratch {
    fn new(lru_bytes: usize) -> Self {
        Self {
            deflater: zlib_rs::Deflate::new(6, true, 15),
            z_scratch: vec![0u8; 64 * 1024],
            raw_buf: Vec::new(),
            delta_scratch: DeltaScratch::new(),
            cand_delta: Vec::new(),
            best_delta: Vec::new(),
            delta_zbuf: Vec::new(),
            full_zbuf: Vec::new(),
            lru: RawObjectLru::new(lru_bytes),
            active_members: Vec::new(),
            group_members_in: Vec::new(),
            local_roles: Vec::new(),
            g2l: HashMap::with_hasher(OidBuildHasher),
            local_hist_off: Vec::new(),
            local_hist_tgt: Vec::new(),
            local_hist_edges: Vec::new(),
            emitted: Vec::new(),
            emitted_depth: Vec::new(),
            emitted_parent_l: Vec::new(),
            emitted_comp_len: Vec::new(),
            planned_children: Vec::new(),
            recent_q: VecDeque::with_capacity(32),
        }
    }
}

/// Planned hierarchical delta pack ready for single-pack or split-pack streaming.
pub(crate) struct PlannedPack<'a> {
    remaining: Vec<Oid>,
    kinds: Vec<ObjectKind>,
    slots: Vec<EncodedSlot>,
    emit_order: Vec<u32>,
    store: PayloadStore<'a>,
    #[cfg(test)]
    pub(crate) telemetry: PlanTelemetry,
    #[cfg(test)]
    pub(crate) path_ids: Vec<u32>,
}

/// Plan and stream `remaining` objects directly into `writer` in tip-locality DFS order.
#[allow(clippy::too_many_arguments)]
pub(crate) fn write_planned_pack<W: Write>(
    writer: &mut PackWriter<W>,
    read: &mut ReadSession<&ObjectDatabase>,
    staging: &Anchor,
    hash: HashKind,
    selected: &BTreeSet<Oid>,
    remaining: Vec<Oid>,
    head_oid: Option<Oid>,
    ref_tips: &[Oid],
    config: PlannerConfig,
) -> Result<(), Error> {
    if remaining.is_empty() {
        return Ok(());
    }
    let mut planned = PlannedPack::build(
        read, staging, hash, selected, remaining, head_oid, ref_tips, config,
    )?;
    planned.emit_into(writer, read)
}

impl<'a> PlannedPack<'a> {
    /// Build a complete, validated hierarchical delta plan over `remaining`.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn build(
        read: &mut ReadSession<&ObjectDatabase>,
        staging: &'a Anchor,
        hash: HashKind,
        selected: &BTreeSet<Oid>,
        remaining: Vec<Oid>,
        head_oid: Option<Oid>,
        ref_tips: &[Oid],
        config: PlannerConfig,
    ) -> Result<Self, Error> {
        let n = remaining.len();
        if n == 0 {
            return Ok(Self {
                remaining,
                kinds: Vec::new(),
                slots: Vec::new(),
                emit_order: Vec::new(),
                store: PayloadStore::with_threshold(staging, 64 * 1024 * 1024),
                #[cfg(test)]
                telemetry: PlanTelemetry::default(),
                #[cfg(test)]
                path_ids: Vec::new(),
            });
        }

        let pool_size = if n < 256 || config.threads <= 1 {
            0
        } else {
            config.threads.clamp(1, 32)
        };
        let budgets = PlannerBudgets::compute(config, pool_size);
        let final_budgets = RoleDepthBudgets::with_max_depth(config.max_depth);
        let intra_max_depth = if config.max_depth == 0 {
            0
        } else {
            config
                .max_depth
                .saturating_sub(STAGE4_DEPTH_HEADROOM)
                .max(1)
        };
        let intra_budgets = RoleDepthBudgets::with_max_depth(intra_max_depth);

        if n >= 64 {
            let _ =
                read.prepare_bulk_transfer_budgeted(budgets.main_walk_delta_cache_bytes, 65_536);
        }

        // Build 256 KiB exact OID -> index lookup over sorted `remaining`.
        let oid_index = OidFanout::new(&remaining);

        // Classify packed object kinds AND physical pack offsets in one linear pass
        // when the batch is large enough to amortize sequential pack scanning.
        let mut opt_kinds: Vec<Option<ObjectKind>> = vec![None; n];
        let mut pack_offsets: Vec<u64> = vec![u64::MAX; n];
        let mut large_blob_list: Vec<u32> = Vec::new();
        if n >= 64 {
            read.classify_packed_kinds_with_large(
                &remaining,
                |oid| oid_index.get(oid),
                &mut opt_kinds,
                &mut pack_offsets,
                Some((LARGE_RAW_COPY_MIN_BYTES, &mut large_blob_list)),
            )?;
        }
        let mut kinds: Vec<ObjectKind> = Vec::with_capacity(n);
        for (i, k_opt) in opt_kinds.into_iter().enumerate() {
            let kind = match k_opt {
                Some(k) => k,
                None => {
                    let (k, sz) = read.read_header(remaining[i])?;
                    if k == ObjectKind::Blob && sz >= LARGE_RAW_COPY_MIN_BYTES as u64 {
                        large_blob_list.push(i as u32);
                    }
                    k
                }
            };
            kinds.push(kind);
        }
        let large_blobs: HashSet<u32, OidBuildHasher> = if large_blob_list.is_empty() {
            HashSet::with_hasher(OidBuildHasher)
        } else {
            let mut set = HashSet::with_capacity_and_hasher(large_blob_list.len(), OidBuildHasher);
            set.extend(large_blob_list);
            set
        };

        // Reusable warm worker sessions shared across Stages 1a, 1b+1c, 3, and 4.
        let mut worker_sessions: Vec<ReadSession<ObjectDatabase>> = if pool_size > 0 {
            read.repack_workers(
                pool_size,
                budgets.worker_delta_cache_bytes,
                budgets.shared_window_bytes,
            )?
        } else {
            Vec::new()
        };

        // 1a. Discover commits, author hashes, and canonical chronological order.
        let mut roles: Vec<ObjectRole> = vec![ObjectRole::General; n];
        let mut recency: Vec<u32> = vec![u32::MAX; n];
        let mut commit_author: HashMap<u32, u64, OidBuildHasher> =
            HashMap::with_hasher(OidBuildHasher);
        let mut raw_hist_edges: Vec<Vec<(u32, u32)>> = vec![Vec::new()];

        const NON_FULL_DISCOVERY_MIN_CONTENT: usize = 8;

        let mut commit_oids: Vec<(u64, Oid)> = Vec::new();
        let has_rem_commits = kinds.contains(&ObjectKind::Commit);
        let content_rem_count = kinds
            .iter()
            .filter(|&&k| matches!(k, ObjectKind::Tree | ObjectKind::Blob))
            .count();

        if has_rem_commits {
            for (i, &k) in kinds.iter().enumerate() {
                if k == ObjectKind::Commit {
                    roles[i] = ObjectRole::Commit;
                    commit_oids.push((pack_offsets[i], remaining[i]));
                }
            }
            commit_oids.sort_unstable_by_key(|&(off, oid)| (off, oid));
        } else if content_rem_count >= NON_FULL_DISCOVERY_MIN_CONTENT {
            // Non-full-commit path (e.g. partial reuse where commits were reused):
            // run fair multi-ref BFS across HEAD + all ref tips with a budget
            // proportional to `content_rem_count`, never exhausting HEAD first-parent
            // before visiting non-HEAD branches and never scanning all of `selected`.
            let max_commits = content_rem_count.saturating_mul(64).clamp(512, 8_192);
            discover_selected_commits_bounded(
                read,
                hash,
                selected,
                &oid_index,
                head_oid,
                ref_tips,
                max_commits,
                &mut commit_oids,
            );
        }

        let mut parsed_commits: Vec<ParsedCommit> =
            if commit_oids.len() >= 1024 && !worker_sessions.is_empty() {
                let cw = worker_sessions.len();
                let chunk_sz = commit_oids.len().div_ceil(cw);
                let mut parts: Vec<Vec<ParsedCommit>> = (0..cw).map(|_| Vec::new()).collect();
                std::thread::scope(|scope| {
                    for ((slot, w_read), chunk) in parts
                        .iter_mut()
                        .zip(worker_sessions.iter_mut())
                        .zip(commit_oids.chunks(chunk_sz))
                    {
                        scope.spawn(move || {
                            slot.reserve(chunk.len());
                            for &(_, cid) in chunk {
                                if let Ok(obj) = w_read.read_arc(cid)
                                    && obj.kind == ObjectKind::Commit
                                {
                                    let (tree, parent1, author_hash, timestamp) =
                                        parse_commit_refs(&obj.data, hash);
                                    slot.push(ParsedCommit {
                                        cid,
                                        tree,
                                        parent1,
                                        author_hash,
                                        timestamp,
                                    });
                                }
                            }
                        });
                    }
                });
                let mut all = Vec::with_capacity(commit_oids.len());
                for part in parts {
                    all.extend(part);
                }
                all
            } else {
                let mut all = Vec::with_capacity(commit_oids.len());
                for &(_, cid) in &commit_oids {
                    if let Ok(obj) = read.read_arc(cid)
                        && obj.kind == ObjectKind::Commit
                    {
                        let (tree, parent1, author_hash, timestamp) =
                            parse_commit_refs(&obj.data, hash);
                        all.push(ParsedCommit {
                            cid,
                            tree,
                            parent1,
                            author_hash,
                            timestamp,
                        });
                    }
                }
                all
            };

        // Strict total chronological order: HEAD first, committer timestamp DESC, OID ASC.
        parsed_commits.sort_unstable_by(|a, b| {
            (Some(a.cid) != head_oid)
                .cmp(&(Some(b.cid) != head_oid))
                .then_with(|| b.timestamp.cmp(&a.timestamp))
                .then_with(|| a.cid.cmp(&b.cid))
        });

        // Build sorted `(cid, tree_oid, parent1)` lookup for O(log C) tree resolution (low RSS).
        let mut commit_meta_by_oid: Vec<(Oid, Option<Oid>, Option<Oid>)> =
            Vec::with_capacity(parsed_commits.len());
        let mut commit_walk_order: Vec<(Oid, Oid, Option<Oid>, bool)> =
            Vec::with_capacity(parsed_commits.len());

        for (rank, pc) in parsed_commits.iter().enumerate() {
            let cid = pc.cid;
            if let Some(c_idx) = oid_index.get(cid) {
                commit_author.insert(c_idx, pc.author_hash);
                recency[c_idx as usize] = rank as u32;
                if let Some(p1) = pc.parent1
                    && let Some(p_idx) = oid_index.get(p1)
                {
                    raw_hist_edges[0].push((c_idx, p_idx));
                }
            }
            commit_meta_by_oid.push((cid, pc.tree, pc.parent1));
            if let Some(tree_oid) = pc.tree {
                commit_walk_order.push((cid, tree_oid, pc.parent1, head_oid == Some(cid)));
            }
        }
        drop(parsed_commits);
        commit_meta_by_oid.sort_unstable_by_key(|&(cid, _, _)| cid);

        let lookup_commit_tree = |cid: Oid| -> Option<Oid> {
            commit_meta_by_oid
                .binary_search_by_key(&cid, |&(id, _, _)| id)
                .ok()
                .and_then(|pos| commit_meta_by_oid[pos].1)
        };
        let lookup_commit_parent1 = |cid: Oid| -> Option<Oid> {
            commit_meta_by_oid
                .binary_search_by_key(&cid, |&(id, _, _)| id)
                .ok()
                .and_then(|pos| commit_meta_by_oid[pos].2)
        };

        // 1b + 1c. Deterministic tree path, role (`HeadTree`, `HeadBlob`, `RecentBlob`),
        // recency, and commit-parent history edge discovery.
        let mut global_arena = PathArena::new(budgets.path_arena_max_bytes);
        let mut path_ids = vec![0u32; n];
        let walk_only_remaining = has_rem_commits;

        // First mark HEAD trees (`HeadTree`, depth=0), HEAD blobs (`HeadBlob`, depth<=1),
        // and recent first-parent `HEAD~32` changed regular-file blobs (`RecentBlob`, depth<=2).
        let mut head_count = 0usize;
        let best_rank: Vec<AtomicU32> = (0..n).map(|_| AtomicU32::new(u32::MAX)).collect();
        let mut head_arena = PathArena::new(usize::MAX);
        let mut head_assigned: Vec<(u32, u32, u32)> = Vec::new();
        let mut head_edges: Vec<(u32, u32)> = Vec::new();
        let mut head_diff_pairs: HashSet<(ObjectId, ObjectId), OidBuildHasher> =
            HashSet::with_hasher(OidBuildHasher);

        while head_count < commit_walk_order.len() && commit_walk_order[head_count].3 {
            let (_cid, root_tree, p1_opt, _) = commit_walk_order[head_count];
            let rank = head_count as u32;
            head_count += 1;
            walk_tree_iterative(
                read,
                hash,
                root_tree,
                rank,
                true,
                walk_only_remaining,
                &oid_index,
                &best_rank,
                Some(&mut roles),
                &mut head_arena,
                &mut head_assigned,
            );
            if let Some(p1) = p1_opt
                && let Some(pt) = lookup_commit_tree(p1)
                && pt != root_tree
                && (!walk_only_remaining
                    || (oid_index.contains(root_tree) && oid_index.contains(pt)))
            {
                diff_trees_history(
                    read,
                    hash,
                    root_tree,
                    pt,
                    walk_only_remaining,
                    &oid_index,
                    &mut head_edges,
                    &mut head_diff_pairs,
                    0,
                );
            }
        }
        if !head_edges.is_empty() {
            raw_hist_edges.push(head_edges);
        }
        head_arena.finish_interning();
        drop(head_diff_pairs);

        // Promote regular-file blobs touched in the first-parent window `HEAD..HEAD~32`.
        let recent_blob_count = if let Some(head) = head_oid
            && !commit_walk_order.is_empty()
        {
            mark_recent_first_parent_blobs(
                read,
                hash,
                head,
                walk_only_remaining,
                &oid_index,
                &lookup_commit_tree,
                &lookup_commit_parent1,
                &mut roles,
            )
        } else {
            0
        };
        #[cfg(not(test))]
        let _ = recent_blob_count;

        // Pre-resolve `(root_tree, parent1_tree)` for all remaining commits.
        let rest_walk: Vec<(Oid, Option<Oid>)> = commit_walk_order[head_count..]
            .iter()
            .map(|&(_cid, root_tree, p1_opt, _)| {
                let p_tree = p1_opt.and_then(&lookup_commit_tree).filter(|&pt| {
                    pt != root_tree
                        && (!walk_only_remaining
                            || (oid_index.contains(root_tree) && oid_index.contains(pt)))
                });
                (root_tree, p_tree)
            })
            .collect();
        let total_walk_commits = commit_walk_order.len() as u32;
        drop(commit_meta_by_oid);
        drop(commit_walk_order);

        type S1WorkerOut = (PathArena, Vec<(u32, u32, u32)>, Vec<(u32, u32)>);
        let mut all_s1_outputs: Vec<S1WorkerOut> = Vec::new();
        all_s1_outputs.push((head_arena, head_assigned, Vec::new()));

        if walk_only_remaining && rest_walk.len() >= 128 && !worker_sessions.is_empty() {
            let next_commit = AtomicUsize::new(0);
            let oid_index_ref = &oid_index;
            let best_rank_ref = &best_rank;
            let rest_walk_ref = &rest_walk;
            let next_commit_ref = &next_commit;
            let pw = worker_sessions.len();
            let mut worker_out: Vec<S1WorkerOut> = (0..pw)
                .map(|_| (PathArena::new(usize::MAX), Vec::new(), Vec::new()))
                .collect();

            std::thread::scope(|scope| {
                for (out_slot, w_read) in worker_out.iter_mut().zip(worker_sessions.iter_mut()) {
                    scope.spawn(move || {
                        let (local_arena, local_assigned, local_edges) = out_slot;
                        let mut visited_diff_pairs: HashSet<(ObjectId, ObjectId), OidBuildHasher> =
                            HashSet::with_hasher(OidBuildHasher);
                        loop {
                            let start = next_commit_ref.fetch_add(64, Ordering::Relaxed);
                            if start >= rest_walk_ref.len() {
                                break;
                            }
                            let end = (start + 64).min(rest_walk_ref.len());
                            for (rel, &(root_tree, _)) in
                                rest_walk_ref[start..end].iter().enumerate()
                            {
                                let Some(root_idx) = oid_index_ref.get(root_tree) else {
                                    continue;
                                };
                                let commit_rank = (head_count + start + rel) as u32;
                                if best_rank_ref[root_idx as usize].load(Ordering::Relaxed)
                                    <= commit_rank
                                {
                                    continue;
                                }
                                walk_tree_iterative(
                                    w_read,
                                    hash,
                                    root_tree,
                                    commit_rank,
                                    false,
                                    true,
                                    oid_index_ref,
                                    best_rank_ref,
                                    None,
                                    local_arena,
                                    local_assigned,
                                );
                            }
                            for &(root_tree, p_tree) in &rest_walk_ref[start..end] {
                                if let Some(pt) = p_tree {
                                    diff_trees_history(
                                        w_read,
                                        hash,
                                        root_tree,
                                        pt,
                                        true,
                                        oid_index_ref,
                                        local_edges,
                                        &mut visited_diff_pairs,
                                        0,
                                    );
                                }
                            }
                            if local_assigned.len() >= 65_536 {
                                local_assigned.retain(|&(idx, r, _)| {
                                    best_rank_ref[idx as usize].load(Ordering::Relaxed) >= r
                                });
                            }
                        }
                        local_arena.finish_interning();
                    });
                }
            });
            all_s1_outputs.extend(worker_out);
        } else {
            let mut local_arena = PathArena::new(usize::MAX);
            let mut local_assigned: Vec<(u32, u32, u32)> = Vec::new();
            let mut local_edges: Vec<(u32, u32)> = Vec::new();
            let mut visited_diff_pairs: HashSet<(ObjectId, ObjectId), OidBuildHasher> =
                HashSet::with_hasher(OidBuildHasher);
            let mut visited_non_rem: OidSet = HashSet::with_hasher(OidBuildHasher);
            let mut unassigned_remaining = if walk_only_remaining {
                usize::MAX
            } else {
                (0..n)
                    .filter(|&i| {
                        matches!(kinds[i], ObjectKind::Tree | ObjectKind::Blob)
                            && best_rank[i].load(Ordering::Relaxed) == u32::MAX
                    })
                    .count()
            };
            for (rel, &(root_tree, p_tree)) in rest_walk.iter().enumerate() {
                if !walk_only_remaining && unassigned_remaining == 0 {
                    break;
                }
                let commit_rank = (head_count + rel) as u32;
                if walk_only_remaining {
                    if let Some(root_idx) = oid_index.get(root_tree)
                        && best_rank[root_idx as usize].load(Ordering::Relaxed) > commit_rank
                    {
                        walk_tree_iterative(
                            read,
                            hash,
                            root_tree,
                            commit_rank,
                            false,
                            true,
                            &oid_index,
                            &best_rank,
                            None,
                            &mut local_arena,
                            &mut local_assigned,
                        );
                    }
                } else {
                    walk_tree_incremental(
                        read,
                        hash,
                        root_tree,
                        commit_rank,
                        &oid_index,
                        &best_rank,
                        &mut unassigned_remaining,
                        &mut visited_non_rem,
                        &mut local_arena,
                        &mut local_assigned,
                    );
                }
                if let Some(pt) = p_tree {
                    diff_trees_history(
                        read,
                        hash,
                        root_tree,
                        pt,
                        walk_only_remaining,
                        &oid_index,
                        &mut local_edges,
                        &mut visited_diff_pairs,
                        0,
                    );
                }
            }
            local_arena.finish_interning();
            all_s1_outputs.push((local_arena, local_assigned, local_edges));
        }
        drop(rest_walk);

        // Mixed partial-reuse fallback: if `remaining` contained some commits (e.g. a
        // loose commit on `HEAD`) while other commits in `selected` were reused (e.g.
        // on `refs/remotes/upstream/main`) and left >= NON_FULL_DISCOVERY_MIN_CONTENT
        // trees/blobs in `remaining` without a path, run bounded fair multi-ref BFS
        // across all ref tips and stop as soon as all `remaining` content is assigned.
        if has_rem_commits && remaining.len() < selected.len() && content_rem_count > 0 {
            let mut unassigned_remaining = (0..n)
                .filter(|&i| {
                    matches!(kinds[i], ObjectKind::Tree | ObjectKind::Blob)
                        && best_rank[i].load(Ordering::Relaxed) == u32::MAX
                })
                .count();
            if unassigned_remaining >= NON_FULL_DISCOVERY_MIN_CONTENT {
                let max_commits = unassigned_remaining.saturating_mul(64).clamp(512, 8_192);
                let mut extra_commit_oids: Vec<(u64, Oid)> = Vec::new();
                discover_selected_commits_bounded(
                    read,
                    hash,
                    selected,
                    &oid_index,
                    head_oid,
                    ref_tips,
                    max_commits,
                    &mut extra_commit_oids,
                );
                let mut extra_parsed: Vec<ParsedCommit> =
                    Vec::with_capacity(extra_commit_oids.len());
                for &(_, cid) in &extra_commit_oids {
                    if let Ok(obj) = read.read_arc(cid)
                        && obj.kind == ObjectKind::Commit
                    {
                        let (tree, parent1, author_hash, timestamp) =
                            parse_commit_refs(&obj.data, hash);
                        extra_parsed.push(ParsedCommit {
                            cid,
                            tree,
                            parent1,
                            author_hash,
                            timestamp,
                        });
                    }
                }
                extra_parsed.sort_unstable_by(|a, b| {
                    (Some(a.cid) != head_oid)
                        .cmp(&(Some(b.cid) != head_oid))
                        .then_with(|| b.timestamp.cmp(&a.timestamp))
                        .then_with(|| a.cid.cmp(&b.cid))
                });
                let mut extra_meta: Vec<(Oid, Option<Oid>)> =
                    extra_parsed.iter().map(|pc| (pc.cid, pc.tree)).collect();
                extra_meta.sort_unstable_by_key(|&(cid, _)| cid);
                let mut extra_arena = PathArena::new(usize::MAX);
                let mut extra_assigned: Vec<(u32, u32, u32)> = Vec::new();
                let mut extra_edges: Vec<(u32, u32)> = Vec::new();
                let mut visited_diff_pairs: HashSet<(ObjectId, ObjectId), OidBuildHasher> =
                    HashSet::with_hasher(OidBuildHasher);
                let mut visited_non_rem: OidSet = HashSet::with_hasher(OidBuildHasher);
                for (rel, pc) in extra_parsed.iter().enumerate() {
                    if unassigned_remaining == 0 {
                        break;
                    }
                    let Some(root_tree) = pc.tree else {
                        continue;
                    };
                    let commit_rank = total_walk_commits.saturating_add(rel as u32);
                    walk_tree_incremental(
                        read,
                        hash,
                        root_tree,
                        commit_rank,
                        &oid_index,
                        &best_rank,
                        &mut unassigned_remaining,
                        &mut visited_non_rem,
                        &mut extra_arena,
                        &mut extra_assigned,
                    );
                    if let Some(p1) = pc.parent1
                        && let Ok(pos) = extra_meta.binary_search_by_key(&p1, |&(id, _)| id)
                        && let Some(pt) = extra_meta[pos].1
                        && pt != root_tree
                    {
                        diff_trees_history(
                            read,
                            hash,
                            root_tree,
                            pt,
                            false,
                            &oid_index,
                            &mut extra_edges,
                            &mut visited_diff_pairs,
                            0,
                        );
                    }
                }
                extra_arena.finish_interning();
                all_s1_outputs.push((extra_arena, extra_assigned, extra_edges));
            }
        }
        drop(best_rank);
        drop(oid_index);

        // Deterministic minimum `(commit_rank, path_bytes)` reduction across all workers,
        // followed by canonical `0..n` interning into `global_arena`.
        let mut winner: Vec<(u32, u16, u32)> = vec![(u32::MAX, u16::MAX, 0); n];
        for (w_idx, (_, assigned, _)) in all_s1_outputs.iter().enumerate() {
            for &(obj_idx, rank, lpid) in assigned {
                let i = obj_idx as usize;
                let (cur_rank, cur_w, cur_lpid) = winner[i];
                let better = if cur_rank == u32::MAX {
                    true
                } else {
                    match rank.cmp(&cur_rank) {
                        std::cmp::Ordering::Less => true,
                        std::cmp::Ordering::Greater => false,
                        std::cmp::Ordering::Equal => {
                            let cand_path = all_s1_outputs[w_idx].0.get(lpid);
                            let cur_path = all_s1_outputs[cur_w as usize].0.get(cur_lpid);
                            cand_path < cur_path
                        }
                    }
                };
                if better {
                    winner[i] = (rank, w_idx as u16, lpid);
                }
            }
        }
        for (_, assigned, _) in &mut all_s1_outputs {
            *assigned = Vec::new();
        }
        for i in 0..n {
            let (rank, w_idx, lpid) = winner[i];
            if rank != u32::MAX {
                let path = all_s1_outputs[w_idx as usize].0.get(lpid);
                path_ids[i] = global_arena.intern(path);
                recency[i] = rank;
            }
        }
        drop(winner);
        for (_, _, edges) in all_s1_outputs {
            if !edges.is_empty() {
                raw_hist_edges.push(edges);
            }
        }
        global_arena.finish_interning();

        // Deterministic recency for objects unreachable from walked commits.
        for r in &mut recency {
            if *r == u32::MAX {
                *r = total_walk_commits;
            }
        }

        let history_adj = HistCsr::from_edge_lists(n, &raw_hist_edges);
        drop(raw_hist_edges);

        // Shrink main session delta cache if parallel workers take over Stage 3/4.
        if !worker_sessions.is_empty() {
            read.reset_delta_cache(1024 * 1024, 256);
        }

        // 2. Two-tier flat CSR grouping (zero per-group HashMap<_, Vec> allocations).
        //    Tier 1: exact (ObjectKind, PathId) for trees/blobs, author hash for commits, tags together.
        //    Tier 2: version-normalized path consolidation via `rgit_kernel::pack::plan::normalize_version_path`
        //            strictly for exact-path singleton trees/blobs.
        let mut tier1_keys: Vec<(u8, u64, u32)> = Vec::with_capacity(n);
        for (i, &k) in kinds.iter().enumerate() {
            let gi = i as u32;
            let (kt, key) = match k {
                ObjectKind::Commit => (1u8, commit_author.get(&gi).copied().unwrap_or(0)),
                ObjectKind::Tree => (2u8, u64::from(path_ids[i])),
                ObjectKind::Blob => (3u8, u64::from(path_ids[i])),
                ObjectKind::Tag => (4u8, 0u64),
            };
            tier1_keys.push((kt, key, gi));
        }
        drop(commit_author);
        tier1_keys.sort_unstable();

        let mut small_commits: Vec<u32> = Vec::new();
        let mut versioned_arena = PathArena::new(budgets.path_arena_max_bytes);
        let mut versioned_keys: Vec<(u8, u32, u32)> = Vec::new();
        let mut group_members: Vec<u32> = Vec::with_capacity(n);
        let mut group_descs: Vec<GroupDesc> = Vec::new();
        let mut singletons: Vec<(ObjectKind, u32, u32)> = Vec::new();

        let mut cursor = 0usize;
        while cursor < tier1_keys.len() {
            let (kt, key, _) = tier1_keys[cursor];
            let mut end = cursor + 1;
            while end < tier1_keys.len() && tier1_keys[end].0 == kt && tier1_keys[end].1 == key {
                end += 1;
            }
            let run_len = end - cursor;
            if kt == 1 && run_len < 4 {
                for &(_, _, gi) in &tier1_keys[cursor..end] {
                    small_commits.push(gi);
                }
            } else if (kt == 2 || kt == 3) && run_len == 1 {
                let gi = tier1_keys[cursor].2;
                let pid = path_ids[gi as usize];
                let is_tree = kt == 2;
                let norm = if pid != 0 {
                    normalize_version_path(global_arena.get(pid), is_tree)
                        .map_err(crate::store::Error::from)?
                } else {
                    None
                };
                if let Some(norm_bytes) = norm {
                    let vpid = versioned_arena.intern(&norm_bytes);
                    if vpid != 0 {
                        versioned_keys.push((kt, vpid, gi));
                    } else {
                        let kind = if is_tree {
                            ObjectKind::Tree
                        } else {
                            ObjectKind::Blob
                        };
                        singletons.push((kind, pid, gi));
                    }
                } else {
                    let kind = if is_tree {
                        ObjectKind::Tree
                    } else {
                        ObjectKind::Blob
                    };
                    singletons.push((kind, pid, gi));
                }
            } else {
                let kind = match kt {
                    1 => ObjectKind::Commit,
                    2 => ObjectKind::Tree,
                    3 => ObjectKind::Blob,
                    _ => ObjectKind::Tag,
                };
                let rep_pid = if kt == 2 || kt == 3 { key as u32 } else { 0 };
                if run_len == 1 {
                    singletons.push((kind, rep_pid, tier1_keys[cursor].2));
                } else {
                    let split_cap = match kind {
                        ObjectKind::Commit if run_len > MAX_COMMIT_GROUP_CHUNK => {
                            Some(MAX_COMMIT_GROUP_CHUNK)
                        }
                        ObjectKind::Tree | ObjectKind::Blob
                            if run_len > CONTENT_GROUP_SPLIT_THRESHOLD =>
                        {
                            Some(MAX_CONTENT_GROUP_CHUNK)
                        }
                        _ => None,
                    };
                    if let Some(chunk_cap) = split_cap {
                        // Deterministically split giant monolithic groups (e.g.
                        // single-author commits or root trees) in recency order so
                        // multi-core workers stay saturated and per-group planning
                        // stays bounded, strictly independent of `config.threads`.
                        let mut ordered: Vec<u32> = tier1_keys[cursor..end]
                            .iter()
                            .map(|&(_, _, gi)| gi)
                            .collect();
                        ordered.sort_unstable_by_key(|&gi| (recency[gi as usize], gi));
                        for chunk in ordered.chunks(chunk_cap) {
                            if chunk.len() == 1 {
                                singletons.push((kind, rep_pid, chunk[0]));
                            } else {
                                let start = group_members.len() as u32;
                                group_members.extend_from_slice(chunk);
                                group_descs.push(GroupDesc {
                                    kind,
                                    rep_pid,
                                    start,
                                    len: chunk.len() as u32,
                                });
                            }
                        }
                    } else {
                        let start = group_members.len() as u32;
                        for &(_, _, gi) in &tier1_keys[cursor..end] {
                            group_members.push(gi);
                        }
                        group_descs.push(GroupDesc {
                            kind,
                            rep_pid,
                            start,
                            len: run_len as u32,
                        });
                    }
                }
            }
            cursor = end;
        }
        drop(tier1_keys);
        drop(versioned_arena);

        if !versioned_keys.is_empty() {
            versioned_keys.sort_unstable();
            let mut vc = 0usize;
            while vc < versioned_keys.len() {
                let (kt, vpid, _) = versioned_keys[vc];
                let mut ve = vc + 1;
                while ve < versioned_keys.len()
                    && versioned_keys[ve].0 == kt
                    && versioned_keys[ve].1 == vpid
                {
                    ve += 1;
                }
                let kind = if kt == 2 {
                    ObjectKind::Tree
                } else {
                    ObjectKind::Blob
                };
                let rep_pid = path_ids[versioned_keys[vc].2 as usize];
                if ve - vc == 1 {
                    singletons.push((kind, rep_pid, versioned_keys[vc].2));
                } else {
                    let start = group_members.len() as u32;
                    for &(_, _, gi) in &versioned_keys[vc..ve] {
                        group_members.push(gi);
                    }
                    group_descs.push(GroupDesc {
                        kind,
                        rep_pid,
                        start,
                        len: (ve - vc) as u32,
                    });
                }
                vc = ve;
            }
        }
        drop(versioned_keys);

        if !small_commits.is_empty() {
            small_commits.sort_unstable_by_key(|&gi| (recency[gi as usize], gi));
            for chunk in small_commits.chunks(MAX_COMMIT_GROUP_CHUNK) {
                if chunk.len() == 1 {
                    singletons.push((ObjectKind::Commit, 0, chunk[0]));
                } else {
                    let start = group_members.len() as u32;
                    group_members.extend_from_slice(chunk);
                    group_descs.push(GroupDesc {
                        kind: ObjectKind::Commit,
                        rep_pid: 0,
                        start,
                        len: chunk.len() as u32,
                    });
                }
            }
        }
        drop(small_commits);

        // Sort members within every multi-object group and the global singleton list in
        // physical `pack_offset` ascending order (with canonical `gi` tie-break) so Stage 3
        // decodes source OFS_DELTA chains sequentially in O(D).
        for desc in &group_descs {
            let s = desc.start as usize;
            let e = s + desc.len as usize;
            group_members[s..e].sort_unstable_by_key(|&gi| (pack_offsets[gi as usize], gi));
        }
        singletons.sort_unstable_by_key(|&(_, _, gi)| (pack_offsets[gi as usize], gi));

        let mut large_descs: Vec<GroupDesc> = Vec::new();
        let mut small_descs: Vec<GroupDesc> = Vec::new();
        for desc in group_descs {
            if desc.len as usize > SMALL_GROUP_THRESHOLD {
                large_descs.push(desc);
            } else {
                small_descs.push(desc);
            }
        }
        large_descs.sort_unstable_by(|a, b| {
            b.len
                .cmp(&a.len)
                .then_with(|| (b.kind == ObjectKind::Blob).cmp(&(a.kind == ObjectKind::Blob)))
                .then_with(|| group_members[a.start as usize].cmp(&group_members[b.start as usize]))
        });
        small_descs.sort_unstable_by_key(|d| {
            let first = group_members[d.start as usize];
            (pack_offsets[first as usize], first)
        });
        let large_count = large_descs.len();
        large_descs.extend(small_descs);
        let group_table = GroupTable {
            members: group_members,
            groups: large_descs,
        };

        let mut work_units: Vec<WorkUnit> = Vec::with_capacity(
            large_count
                + (group_table.groups.len() - large_count)
                + singletons.len().div_ceil(SINGLETON_CHUNK_SIZE),
        );
        for i in 0..large_count {
            work_units.push(WorkUnit::Group(i));
        }
        let mut g_pos = large_count;
        while g_pos < group_table.groups.len() {
            let mut g_end = g_pos;
            let mut objs = 0usize;
            while g_end < group_table.groups.len()
                && g_end - g_pos < SMALL_GROUP_CHUNK_MAX_GROUPS
                && (objs == 0 || objs + group_table.groups[g_end].len as usize <= SMALL_GROUP_CHUNK_OBJECTS)
            {
                objs += group_table.groups[g_end].len as usize;
                g_end += 1;
            }
            work_units.push(WorkUnit::GroupChunk(g_pos, g_end));
            g_pos = g_end;
        }
        let mut s_pos = 0usize;
        while s_pos < singletons.len() {
            let s_end = (s_pos + SINGLETON_CHUNK_SIZE).min(singletons.len());
            work_units.push(WorkUnit::Singletons(s_pos, s_end));
            s_pos = s_end;
        }

        // 3. Multi-core fused per-group Read + Sketch + Kernel `plan_group` + Delta + Deflate.
        #[cfg(test)]
        let delta_bytes_total = AtomicUsize::new(0);
        let shared = Mutex::new(SharedStage3 {
            store: PayloadStore::with_threshold(staging, budgets.payload_spill_threshold),
            slots: vec![EncodedSlot::EMPTY; n],
            blob_roots: Vec::new(),
            tree_roots: Vec::new(),
            max_roots_per_kind: budgets.max_stage4_roots_per_kind,
        });

        if worker_sessions.is_empty() || work_units.len() <= 1 {
            let mut ws = WorkerScratch::new(budgets.group_lru_bytes);
            let mut batch = WorkerBatch::default();
            for unit in &work_units {
                match *unit {
                    WorkUnit::Group(idx) => {
                        let desc = group_table.groups[idx];
                        let path = global_arena.get(desc.rep_pid);
                        encode_group(
                            desc.kind,
                            path,
                            desc.slice(&group_table.members),
                            hash,
                            &remaining,
                            &recency,
                            &roles,
                            &large_blobs,
                            &history_adj,
                            intra_budgets,
                            final_budgets,
                            read,
                            &mut ws,
                            &mut batch,
                        )?;
                    }
                    WorkUnit::GroupChunk(start, end) => {
                        for desc in &group_table.groups[start..end] {
                            let path = global_arena.get(desc.rep_pid);
                            encode_group(
                                desc.kind,
                                path,
                                desc.slice(&group_table.members),
                                hash,
                                &remaining,
                                &recency,
                                &roles,
                                &large_blobs,
                                &history_adj,
                                intra_budgets,
                                final_budgets,
                                read,
                                &mut ws,
                                &mut batch,
                            )?;
                        }
                    }
                    WorkUnit::Singletons(start, end) => {
                        for &(kind, rep_pid, gi) in &singletons[start..end] {
                            let path = global_arena.get(rep_pid);
                            encode_singleton(
                                kind,
                                path,
                                gi,
                                hash,
                                &remaining,
                                &roles,
                                final_budgets,
                                read,
                                &mut ws.deflater,
                                &mut ws.z_scratch,
                                &mut ws.raw_buf,
                                &mut batch,
                            )?;
                        }
                    }
                }
                if batch.comp.len() >= WORKER_FLUSH_BYTES || batch.recs.len() >= WORKER_FLUSH_RECS {
                    flush_batch(&shared, &mut batch, &recency)?;
                }
            }
            flush_batch(&shared, &mut batch, &recency)?;
            #[cfg(test)]
            delta_bytes_total.fetch_add(ws.lru.delta_bytes, Ordering::Relaxed);
        } else {
            let next_unit = AtomicUsize::new(0);
            let has_err = AtomicBool::new(false);
            let first_err: Mutex<Option<Error>> = Mutex::new(None);
            let work_units_ref = &work_units;
            let group_table_ref = &group_table;
            let singletons_ref = &singletons;
            let arena_ref = &global_arena;
            let remaining_ref = &remaining;
            let recency_ref = &recency;
            let roles_ref = &roles;
            let large_blobs_ref = &large_blobs;
            let history_adj_ref = &history_adj;
            let shared_ref = &shared;
            let next_unit_ref = &next_unit;
            let has_err_ref = &has_err;
            let first_err_ref = &first_err;
            #[cfg(test)]
            let delta_bytes_ref = &delta_bytes_total;
            let group_lru_bytes = budgets.group_lru_bytes;

            std::thread::scope(|scope| {
                for w_read in worker_sessions.iter_mut() {
                    scope.spawn(move || {
                        let mut ws = WorkerScratch::new(group_lru_bytes);
                        let mut batch = WorkerBatch::default();
                        let mut worker_failed = false;
                        loop {
                            if has_err_ref.load(Ordering::Relaxed) {
                                break;
                            }
                            let uidx = next_unit_ref.fetch_add(1, Ordering::Relaxed);
                            let Some(unit) = work_units_ref.get(uidx) else {
                                break;
                            };
                            let res = match *unit {
                                WorkUnit::Group(idx) => {
                                    let desc = group_table_ref.groups[idx];
                                    let path = arena_ref.get(desc.rep_pid);
                                    encode_group(
                                        desc.kind,
                                        path,
                                        desc.slice(&group_table_ref.members),
                                        hash,
                                        remaining_ref,
                                        recency_ref,
                                        roles_ref,
                                        large_blobs_ref,
                                        history_adj_ref,
                                        intra_budgets,
                                        final_budgets,
                                        w_read,
                                        &mut ws,
                                        &mut batch,
                                    )
                                }
                                WorkUnit::GroupChunk(start, end) => {
                                    let mut r = Ok(());
                                    for desc in &group_table_ref.groups[start..end] {
                                        let path = arena_ref.get(desc.rep_pid);
                                        if let Err(err) = encode_group(
                                            desc.kind,
                                            path,
                                            desc.slice(&group_table_ref.members),
                                            hash,
                                            remaining_ref,
                                            recency_ref,
                                            roles_ref,
                                            large_blobs_ref,
                                            history_adj_ref,
                                            intra_budgets,
                                            final_budgets,
                                            w_read,
                                            &mut ws,
                                            &mut batch,
                                        ) {
                                            r = Err(err);
                                            break;
                                        }
                                        if (batch.comp.len() >= WORKER_FLUSH_BYTES
                                            || batch.recs.len() >= WORKER_FLUSH_RECS)
                                            && let Err(err) =
                                                flush_batch(shared_ref, &mut batch, recency_ref)
                                        {
                                            r = Err(err);
                                            break;
                                        }
                                    }
                                    r
                                }
                                WorkUnit::Singletons(start, end) => {
                                    let mut r = Ok(());
                                    for &(kind, rep_pid, gi) in &singletons_ref[start..end] {
                                        let path = arena_ref.get(rep_pid);
                                        if let Err(err) = encode_singleton(
                                            kind,
                                            path,
                                            gi,
                                            hash,
                                            remaining_ref,
                                            roles_ref,
                                            final_budgets,
                                            w_read,
                                            &mut ws.deflater,
                                            &mut ws.z_scratch,
                                            &mut ws.raw_buf,
                                            &mut batch,
                                        ) {
                                            r = Err(err);
                                            break;
                                        }
                                        if batch.comp.len() >= WORKER_FLUSH_BYTES
                                            && let Err(err) =
                                                flush_batch(shared_ref, &mut batch, recency_ref)
                                        {
                                            r = Err(err);
                                            break;
                                        }
                                    }
                                    r
                                }
                            };
                            if let Err(err) = res {
                                has_err_ref.store(true, Ordering::Relaxed);
                                if let Ok(mut guard) = first_err_ref.lock()
                                    && guard.is_none()
                                {
                                    *guard = Some(err);
                                }
                                worker_failed = true;
                                break;
                            }
                            if (batch.comp.len() >= WORKER_FLUSH_BYTES
                                || batch.recs.len() >= WORKER_FLUSH_RECS)
                                && let Err(err) = flush_batch(shared_ref, &mut batch, recency_ref)
                            {
                                has_err_ref.store(true, Ordering::Relaxed);
                                if let Ok(mut guard) = first_err_ref.lock()
                                    && guard.is_none()
                                {
                                    *guard = Some(err);
                                }
                                worker_failed = true;
                                break;
                            }
                        }
                        if !worker_failed
                            && !has_err_ref.load(Ordering::Relaxed)
                            && let Err(err) = flush_batch(shared_ref, &mut batch, recency_ref)
                        {
                            has_err_ref.store(true, Ordering::Relaxed);
                            if let Ok(mut guard) = first_err_ref.lock()
                                && guard.is_none()
                            {
                                *guard = Some(err);
                            }
                        }
                        #[cfg(test)]
                        delta_bytes_ref.fetch_add(ws.lru.delta_bytes, Ordering::Relaxed);
                    });
                }
            });
            if let Some(err) = first_err
                .into_inner()
                .map_err(|_| crate::store::Error::Malformed("stage3 worker error lock"))?
            {
                return Err(err);
            }
        }

        drop(work_units);
        drop(group_table);
        drop(singletons);
        drop(pack_offsets);
        drop(history_adj);

        let mut state = shared
            .into_inner()
            .map_err(|_| crate::store::Error::Malformed("stage3 shared lock"))?;

        // Final associative top-K normalization on each root bucket so the surviving set
        // is guaranteed identical regardless of worker arrival order.
        SharedStage3::compact_roots(&mut state.blob_roots, state.max_roots_per_kind, &recency);
        SharedStage3::compact_roots(&mut state.tree_roots, state.max_roots_per_kind, &recency);

        #[cfg(test)]
        let mut stage4_budget_capped = false;
        #[cfg(test)]
        let mut stage4_accepted_edges = 0usize;

        // 4. Parallel cross-path multi-hop root-base deduplication using `rgit_kernel::pack::plan`
        //    (`CrossPathIndex`, parallel 19-view scan, stateless delta evaluation, and
        //    `accept_cross_path_edges` enforcing strict `RoleDepthBudgets` + `max_depth`).
        if config.max_depth > 0 {
            let mut root_buckets = [
                (ObjectKind::Blob, std::mem::take(&mut state.blob_roots)),
                (ObjectKind::Tree, std::mem::take(&mut state.tree_roots)),
            ];
            for (target_kind, subset) in &mut root_buckets {
                if subset.len() < 2 {
                    continue;
                }
                // Canonical order matching `CrossPathIndex::build`: `(size DESC, recency ASC, oid ASC)`.
                subset.sort_unstable_by(|a, b| {
                    b.sketch
                        .size
                        .cmp(&a.sketch.size)
                        .then_with(|| {
                            recency[a.global_idx as usize].cmp(&recency[b.global_idx as usize])
                        })
                        .then_with(|| {
                            remaining[a.global_idx as usize].cmp(&remaining[b.global_idx as usize])
                        })
                });

                let cp_roots: Vec<CrossPathRoot<'_>> = subset
                    .iter()
                    .map(|r| CrossPathRoot {
                        oid: remaining[r.global_idx as usize],
                        sketch: r.sketch,
                        path: global_arena.get(path_ids[r.global_idx as usize]),
                        recency: recency[r.global_idx as usize],
                        role: r.role,
                        subtree_height: r.subtree_height,
                        max_root_depth: r.max_root_depth,
                    })
                    .collect();

                let cp_config = CrossPathConfig {
                    top_k: 4,
                    memory_budget_bytes: (budgets.stage4_budget_bytes < usize::MAX)
                        .then_some(budgets.stage4_budget_bytes),
                    max_indexed_roots: (budgets.max_stage4_roots_per_kind < usize::MAX)
                        .then_some(budgets.max_stage4_roots_per_kind),
                    max_total_hits: None,
                };
                let index = CrossPathIndex::build(&cp_roots, cp_config)
                    .map_err(crate::store::Error::from)?;
                #[cfg(test)]
                {
                    stage4_budget_capped |= index.was_budget_capped();
                }

                if index.indexed_count() < 2 {
                    continue;
                }

                let num_views = index.num_views();
                let mut all_hits: Vec<Vec<CrossPathHit>> =
                    (0..num_views).map(|_| Vec::new()).collect();
                let scan_threads = config.threads.clamp(1, num_views);
                if scan_threads <= 1 || index.indexed_count() < 256 {
                    let mut scratch = CrossPathViewScratch::new();
                    for (view_id, slot) in all_hits.iter_mut().enumerate() {
                        let (hits, _vstats) = index
                            .scan_view(view_id, &mut scratch)
                            .map_err(crate::store::Error::from)?;
                        #[cfg(test)]
                        {
                            stage4_budget_capped |= _vstats.hit_budget_capped;
                        }
                        *slot = hits;
                    }
                } else {
                    let next_view = AtomicUsize::new(0);
                    let scan_err: Mutex<Option<Error>> = Mutex::new(None);
                    let capped_flag = AtomicBool::new(false);
                    let index_ref = &index;
                    let next_view_ref = &next_view;
                    let scan_err_ref = &scan_err;
                    let capped_flag_ref = &capped_flag;
                    let hits_out: Vec<Mutex<Vec<CrossPathHit>>> =
                        (0..num_views).map(|_| Mutex::new(Vec::new())).collect();
                    let hits_out_ref = &hits_out;

                    std::thread::scope(|scope| {
                        for _ in 0..scan_threads {
                            scope.spawn(move || {
                                let mut scratch = CrossPathViewScratch::new();
                                loop {
                                    let view_id = next_view_ref.fetch_add(1, Ordering::Relaxed);
                                    if view_id >= num_views {
                                        break;
                                    }
                                    match index_ref.scan_view(view_id, &mut scratch) {
                                        Ok((hits, vstats)) => {
                                            if vstats.hit_budget_capped {
                                                capped_flag_ref.store(true, Ordering::Relaxed);
                                            }
                                            if let Ok(mut guard) = hits_out_ref[view_id].lock() {
                                                *guard = hits;
                                            }
                                        }
                                        Err(err) => {
                                            if let Ok(mut guard) = scan_err_ref.lock()
                                                && guard.is_none()
                                            {
                                                *guard =
                                                    Some(crate::store::Error::from(err).into());
                                            }
                                            break;
                                        }
                                    }
                                }
                            });
                        }
                    });
                    if let Some(err) = scan_err
                        .into_inner()
                        .map_err(|_| crate::store::Error::Malformed("stage4 view scan lock"))?
                    {
                        return Err(err);
                    }
                    #[cfg(test)]
                    {
                        stage4_budget_capped |= capped_flag.load(Ordering::Relaxed);
                    }
                    for (slot, m) in all_hits.iter_mut().zip(hits_out) {
                        *slot = m
                            .into_inner()
                            .map_err(|_| crate::store::Error::Malformed("stage4 hits lock"))?;
                    }
                }

                let cand_lists = index
                    .merge_view_hits(&all_hits)
                    .map_err(crate::store::Error::from)?;
                drop(all_hits);
                drop(index);

                let sub_n = subset.len();
                let mut winners: Vec<Option<(usize, u32, Vec<u8>)>> = vec![None; sub_n];

                if sub_n < 128 || worker_sessions.is_empty() {
                    let mut ws = WorkerScratch::new(budgets.stage4_lru_bytes);
                    for (child_li, slot) in winners.iter_mut().enumerate().skip(1) {
                        *slot = evaluate_cross_path_child(
                            child_li,
                            *target_kind,
                            hash,
                            final_budgets,
                            subset.as_slice(),
                            &cp_roots,
                            &cand_lists[child_li],
                            &remaining,
                            &mut ws,
                            read,
                        )?;
                    }
                    #[cfg(test)]
                    delta_bytes_total.fetch_add(ws.lru.delta_bytes, Ordering::Relaxed);
                } else {
                    let next_child = AtomicUsize::new(1);
                    let has_err = AtomicBool::new(false);
                    let first_err: Mutex<Option<Error>> = Mutex::new(None);
                    let results: Mutex<Vec<Stage4Win>> = Mutex::new(Vec::new());
                    let subset_ref = subset.as_slice();
                    let cp_roots_ref = cp_roots.as_slice();
                    let cand_lists_ref = cand_lists.as_slice();
                    let remaining_ref = remaining.as_slice();
                    let next_child_ref = &next_child;
                    let has_err_ref = &has_err;
                    let first_err_ref = &first_err;
                    let results_ref = &results;
                    #[cfg(test)]
                    let delta_bytes_ref = &delta_bytes_total;
                    let stage4_lru_bytes = budgets.stage4_lru_bytes;
                    let target_kind_val = *target_kind;

                    std::thread::scope(|scope| {
                        for w_read in worker_sessions.iter_mut() {
                            scope.spawn(move || {
                                let mut ws = WorkerScratch::new(stage4_lru_bytes);
                                let mut local_wins: Vec<Stage4Win> = Vec::new();
                                'worker: loop {
                                    if has_err_ref.load(Ordering::Relaxed) {
                                        break;
                                    }
                                    let start = next_child_ref.fetch_add(16, Ordering::Relaxed);
                                    if start >= sub_n {
                                        break;
                                    }
                                    let end = (start + 16).min(sub_n);
                                    for (child_li, cands) in
                                        cand_lists_ref.iter().enumerate().take(end).skip(start)
                                    {
                                        match evaluate_cross_path_child(
                                            child_li,
                                            target_kind_val,
                                            hash,
                                            final_budgets,
                                            subset_ref,
                                            cp_roots_ref,
                                            cands,
                                            remaining_ref,
                                            &mut ws,
                                            w_read,
                                        ) {
                                            Ok(Some((base_li, raw_len, zbytes))) => {
                                                local_wins.push(Stage4Win {
                                                    child_li,
                                                    base_li,
                                                    raw_len,
                                                    zbytes,
                                                });
                                            }
                                            Ok(None) => {}
                                            Err(err) => {
                                                has_err_ref.store(true, Ordering::Relaxed);
                                                if let Ok(mut guard) = first_err_ref.lock()
                                                    && guard.is_none()
                                                {
                                                    *guard = Some(err);
                                                }
                                                break 'worker;
                                            }
                                        }
                                    }
                                }
                                if !local_wins.is_empty()
                                    && let Ok(mut guard) = results_ref.lock()
                                {
                                    guard.extend(local_wins);
                                }
                                #[cfg(test)]
                                delta_bytes_ref.fetch_add(ws.lru.delta_bytes, Ordering::Relaxed);
                            });
                        }
                    });
                    if let Some(err) = first_err
                        .into_inner()
                        .map_err(|_| crate::store::Error::Malformed("stage4 worker error lock"))?
                    {
                        return Err(err);
                    }
                    for win in results
                        .into_inner()
                        .map_err(|_| crate::store::Error::Malformed("stage4 results lock"))?
                    {
                        winners[win.child_li] = Some((win.base_li, win.raw_len, win.zbytes));
                    }
                }

                if let Some(w_read) = worker_sessions.first_mut() {
                    let fb_delta_bytes = resolve_stage4_depth_fallbacks(
                        *target_kind,
                        hash,
                        final_budgets,
                        budgets.stage4_lru_bytes,
                        subset.as_slice(),
                        &cp_roots,
                        &cand_lists,
                        &remaining,
                        &mut winners,
                        w_read,
                    )?;
                    #[cfg(test)]
                    delta_bytes_total.fetch_add(fb_delta_bytes, Ordering::Relaxed);
                    #[cfg(not(test))]
                    let _ = fb_delta_bytes;
                } else {
                    let fb_delta_bytes = resolve_stage4_depth_fallbacks(
                        *target_kind,
                        hash,
                        final_budgets,
                        budgets.stage4_lru_bytes,
                        subset.as_slice(),
                        &cp_roots,
                        &cand_lists,
                        &remaining,
                        &mut winners,
                        read,
                    )?;
                    #[cfg(test)]
                    delta_bytes_total.fetch_add(fb_delta_bytes, Ordering::Relaxed);
                    #[cfg(not(test))]
                    let _ = fb_delta_bytes;
                }

                let mut proposals: Vec<rgit_kernel::pack::plan::CrossPathProposal> = Vec::new();
                for (child_li, win_opt) in winners.iter().enumerate() {
                    if let Some((base_li, _, zbytes)) = win_opt {
                        let saved = (subset[child_li].comp_len as usize)
                            .saturating_sub(zbytes.len())
                            as u64;
                        proposals.push(rgit_kernel::pack::plan::CrossPathProposal {
                            child: child_li as u32,
                            base: *base_li as u32,
                            score: saved,
                        });
                    }
                }

                let acceptance = accept_cross_path_edges(&cp_roots, &proposals, final_budgets)
                    .map_err(crate::store::Error::from)?;
                #[cfg(test)]
                {
                    stage4_accepted_edges += acceptance.accepted_edges;
                }

                for (child_li, win_opt) in winners.into_iter().enumerate() {
                    let accepted_base = acceptance.parent[child_li];
                    if accepted_base == NO_PARENT {
                        continue;
                    }
                    let Some((base_li, raw_len, zbytes)) = win_opt else {
                        continue;
                    };
                    debug_assert_eq!(base_li as u32, accepted_base);
                    let off = state.store.append(&zbytes)?;
                    let child_g = subset[child_li].global_idx;
                    let base_g = subset[base_li].global_idx;
                    state.slots[child_g as usize] = EncodedSlot {
                        payload: SlotPayload::Store { offset: off },
                        comp_len: zbytes.len() as u32,
                        raw_len,
                        parent_idx: base_g,
                    };
                }
            }
        }

        drop(worker_sessions);
        drop(global_arena);
        #[cfg(test)]
        let test_path_ids = path_ids.clone();
        drop(path_ids);
        state.store.finish_writes()?;

        // 5. Validate final delta forest and compute deterministic emission order via kernel.
        let final_parents: Vec<u32> = state.slots.iter().map(|s| s.parent_idx).collect();
        let bounds = validate_delta_forest(&final_parents, &roles, final_budgets)
            .map_err(crate::store::Error::from)?;

        #[cfg(test)]
        let telemetry = {
            let mut max_depth_observed = 0u8;
            let mut max_head_tree_depth = 0u8;
            let mut max_head_blob_depth = 0u8;
            let mut max_recent_blob_depth = 0u8;
            for (i, &d) in bounds.depth.iter().enumerate() {
                max_depth_observed = max_depth_observed.max(d);
                match roles[i] {
                    ObjectRole::HeadTree => max_head_tree_depth = max_head_tree_depth.max(d),
                    ObjectRole::HeadBlob => max_head_blob_depth = max_head_blob_depth.max(d),
                    ObjectRole::RecentBlob => max_recent_blob_depth = max_recent_blob_depth.max(d),
                    ObjectRole::Commit | ObjectRole::General => {}
                }
            }
            let streamed_raw_copies = state
                .slots
                .iter()
                .filter(|s| matches!(s.payload, SlotPayload::RawPack(_)))
                .count();
            PlanTelemetry {
                spilled: state.store.spilled,
                stage4_budget_capped,
                max_depth_observed,
                max_head_tree_depth,
                max_head_blob_depth,
                max_recent_blob_depth,
                recent_blob_count,
                stage4_accepted_edges,
                streamed_raw_copies,
            }
        };
        drop(bounds);

        let emission_nodes: Vec<EmissionNode> = (0..n)
            .map(|i| EmissionNode {
                oid: remaining[i],
                kind: kinds[i],
                recency: recency[i],
                role: roles[i],
            })
            .collect();
        drop(recency);
        drop(roles);

        let emit_order = compute_emission_order(&emission_nodes, &final_parents)
            .map_err(crate::store::Error::from)?;
        drop(emission_nodes);
        drop(final_parents);

        #[cfg(test)]
        {
            let total = delta_bytes_total.load(Ordering::Relaxed);
            crate::store::pack::write::DELTA_BYTES
                .with(|work| work.set(work.get().saturating_add(total)));
        }

        Ok(Self {
            remaining,
            kinds,
            slots: state.slots,
            emit_order,
            store: state.store,
            #[cfg(test)]
            telemetry,
            #[cfg(test)]
            path_ids: test_path_ids,
        })
    }

    /// Stream all planned records into a single `PackWriter`.
    pub(crate) fn emit_into<W: Write>(
        &mut self,
        writer: &mut PackWriter<W>,
        read: &mut ReadSession<&ObjectDatabase>,
    ) -> Result<(), Error> {
        let n = self.remaining.len();
        writer.reserve_planned(n);
        let mut emitted_offset = vec![u64::MAX; n];
        let mut read_buf = Vec::with_capacity(64 * 1024);

        for &u in &self.emit_order {
            let gi = u as usize;
            let slot = self.slots[gi];
            let base_off = if slot.parent_idx != NO_PARENT {
                let bo = emitted_offset[slot.parent_idx as usize];
                if bo == u64::MAX {
                    return Err(
                        crate::store::Error::Malformed("delta base emitted after child").into(),
                    );
                }
                Some(bo)
            } else {
                None
            };
            let off = match slot.payload {
                SlotPayload::Store { offset } => {
                    self.store
                        .read_into(offset, slot.comp_len as usize, &mut read_buf)?;
                    let off = writer.emit_precompressed(
                        self.remaining[gi],
                        self.kinds[gi],
                        slot.raw_len as usize,
                        base_off,
                        &read_buf,
                    )?;
                    if read_buf.capacity() > 1024 * 1024 {
                        read_buf = Vec::with_capacity(64 * 1024);
                    }
                    off
                }
                SlotPayload::RawPack(raw) => {
                    failpoint("maintenance.stream-raw-base-before-emit")?;
                    writer.emit_precompressed_stream(
                        self.remaining[gi],
                        self.kinds[gi],
                        slot.raw_len as usize,
                        u64::from(slot.comp_len),
                        |out| read.stream_raw_base_payload(raw, out),
                    )?
                }
            };
            emitted_offset[gi] = off;
        }
        Ok(())
    }

    /// Stream planned records across self-contained split packs bounded by `max_pack_size`.
    /// Any delta whose base landed in an earlier split pack is promoted to a depth-0 full
    /// base in the new split pack so every split pack has zero cross-pack references and
    /// strictly preserves or lowers delta chain depth.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn emit_split<S, StartFn, WriteFn, WriteStreamFn, FinishFn>(
        &mut self,
        read: &mut ReadSession<&ObjectDatabase>,
        hash: HashKind,
        max_pack_size: u64,
        mut start_pack: StartFn,
        mut write_record: WriteFn,
        mut write_stream: WriteStreamFn,
        mut finish_pack: FinishFn,
    ) -> Result<(), Error>
    where
        StartFn: FnMut() -> Result<S, Error>,
        WriteFn: FnMut(&mut S, Oid, &[u8], &[u8]) -> Result<u64, Error>,
        WriteStreamFn: FnMut(
            &mut S,
            Oid,
            &[u8],
            u64,
            &mut dyn FnMut(&mut dyn Write) -> Result<(), crate::store::Error>,
        ) -> Result<u64, Error>,
        FinishFn: FnMut(S) -> Result<(), Error>,
    {
        let n = self.remaining.len();
        if n == 0 {
            return Ok(());
        }
        let hash_len = hash.byte_len() as u64;
        // `(pack_seq, offset_in_pack)` for each emitted node.
        let mut emitted_loc: Vec<(u32, u64)> = vec![(u32::MAX, u64::MAX); n];
        let mut read_buf = Vec::with_capacity(64 * 1024);
        let mut header_buf = Vec::with_capacity(32);
        let mut promoted_zbuf = Vec::new();
        let mut deflater = zlib_rs::Deflate::new(6, true, 15);
        let mut z_scratch = vec![0u8; 64 * 1024];

        let mut pack_seq = 0u32;
        let mut current = start_pack()?;
        let mut cur_offset = 12u64;
        let mut cur_count = 0usize;

        for &u in &self.emit_order {
            let gi = u as usize;
            let oid = self.remaining[gi];
            let kind = self.kinds[gi];
            let slot = self.slots[gi];

            // Determine whether this record can stay an OFS_DELTA in `current` pack
            // (its base is already in `pack_seq`) or must be emitted as a full base.
            let same_pack_base = if slot.parent_idx != NO_PARENT {
                let (b_seq, b_off) = emitted_loc[slot.parent_idx as usize];
                if b_seq == pack_seq { Some(b_off) } else { None }
            } else {
                None
            };

            let (use_delta, raw_size, payload_len_u64, stream_raw) = if slot.parent_idx == NO_PARENT
            {
                match slot.payload {
                    SlotPayload::Store { offset } => {
                        self.store
                            .read_into(offset, slot.comp_len as usize, &mut read_buf)?;
                        (false, slot.raw_len as usize, read_buf.len() as u64, None)
                    }
                    SlotPayload::RawPack(raw) => {
                        // Compute rollover size from `slot.comp_len` without buffering the
                        // compressed blob payload in RAM; stream 64 KiB chunks directly.
                        (
                            false,
                            slot.raw_len as usize,
                            u64::from(slot.comp_len),
                            Some(raw),
                        )
                    }
                }
            } else if same_pack_base.is_some() {
                match slot.payload {
                    SlotPayload::Store { offset } => {
                        self.store
                            .read_into(offset, slot.comp_len as usize, &mut read_buf)?;
                    }
                    SlotPayload::RawPack(_) => {
                        return Err(crate::store::Error::Malformed(
                            "raw pack slot cannot be delta",
                        )
                        .into());
                    }
                }
                (true, slot.raw_len as usize, read_buf.len() as u64, None)
            } else {
                // Base landed in an earlier split pack: promote to depth-0 full base.
                let obj = read.read_arc(oid)?;
                promoted_zbuf.clear();
                deflater.reset();
                compress_with(
                    &mut promoted_zbuf,
                    b"",
                    &obj.data,
                    &mut deflater,
                    &mut z_scratch,
                )?;
                (false, obj.data.len(), promoted_zbuf.len() as u64, None)
            };

            header_buf.clear();
            if use_delta {
                let base_off = same_pack_base.ok_or(crate::store::Error::Malformed(
                    "missing split delta base offset",
                ))?;
                super::transfer::object_header(&mut header_buf, 6, raw_size);
                super::write::offset_bytes(&mut header_buf, cur_offset - base_off);
            } else {
                super::transfer::full_object_header(&mut header_buf, kind, raw_size);
            }

            let record_len = (header_buf.len() as u64).saturating_add(payload_len_u64);
            let would_end = cur_offset
                .saturating_add(record_len)
                .saturating_add(hash_len);

            if cur_count > 0 && would_end > max_pack_size {
                finish_pack(current)?;
                pack_seq = pack_seq
                    .checked_add(1)
                    .ok_or(crate::store::Error::Limit("pack count"))?;
                current = start_pack()?;
                cur_count = 0;

                // If this record was going to be a delta against the previous pack,
                // promote it to a depth-0 full base at the start of the new split pack!
                if use_delta {
                    let obj = read.read_arc(oid)?;
                    promoted_zbuf.clear();
                    deflater.reset();
                    compress_with(
                        &mut promoted_zbuf,
                        b"",
                        &obj.data,
                        &mut deflater,
                        &mut z_scratch,
                    )?;
                    header_buf.clear();
                    super::transfer::full_object_header(&mut header_buf, kind, obj.data.len());
                    let start_off = write_record(&mut current, oid, &header_buf, &promoted_zbuf)?;
                    cur_offset = start_off + (header_buf.len() + promoted_zbuf.len()) as u64;
                    cur_count += 1;
                    emitted_loc[gi] = (pack_seq, start_off);
                    continue;
                }
            }

            let start_off = if let Some(raw) = stream_raw {
                failpoint("maintenance.stream-raw-base-before-emit")?;
                let mut stream_fn = |out: &mut dyn Write| read.stream_raw_base_payload(raw, out);
                write_stream(
                    &mut current,
                    oid,
                    &header_buf,
                    payload_len_u64,
                    &mut stream_fn,
                )?
            } else {
                let payload = if slot.parent_idx != NO_PARENT && !use_delta {
                    promoted_zbuf.as_slice()
                } else {
                    read_buf.as_slice()
                };
                write_record(&mut current, oid, &header_buf, payload)?
            };
            cur_offset = start_off + record_len;
            cur_count += 1;
            emitted_loc[gi] = (pack_seq, start_off);
            if read_buf.capacity() > 1024 * 1024 {
                read_buf = Vec::with_capacity(64 * 1024);
            }
        }

        if cur_count > 0 {
            finish_pack(current)?;
        }
        Ok(())
    }
}

#[allow(clippy::too_many_arguments)]
fn encode_singleton<D: std::borrow::Borrow<ObjectDatabase>>(
    kind: ObjectKind,
    path: &[u8],
    gi: u32,
    hash: HashKind,
    remaining: &[Oid],
    roles: &[ObjectRole],
    final_budgets: RoleDepthBudgets,
    read: &mut ReadSession<D>,
    deflater: &mut zlib_rs::Deflate,
    scratch: &mut [u8],
    raw_buf: &mut Vec<u8>,
    batch: &mut WorkerBatch,
) -> Result<(), Error> {
    let oid = remaining[gi as usize];
    if kind == ObjectKind::Blob
        && let Some(raw) = read.verify_raw_base_streaming(oid, LARGE_RAW_COPY_MIN_BYTES)?
    {
        batch.recs.push(GroupOutRecord {
            global_idx: gi,
            rel_offset: 0,
            raw_pack: Some(raw),
            comp_len: raw.comp_len,
            raw_len: raw.raw_len,
            parent_idx: NO_PARENT,
        });
        return Ok(());
    }

    if kind == ObjectKind::Blob && is_already_compressed_ext(path) {
        let rel_offset = batch.comp.len();
        let raw_len = if let Some((ObjectKind::Blob, rsz, hdr_len)) =
            read.read_raw_base_zlib(oid, 0, raw_buf)?
        {
            batch.comp.extend_from_slice(&raw_buf[hdr_len..]);
            if raw_buf.capacity() > 1024 * 1024 {
                *raw_buf = Vec::new();
            }
            u32::try_from(rsz).map_err(|_| crate::store::Error::Limit("object size"))?
        } else {
            let obj = read.read_arc(oid)?;
            deflater.reset();
            compress_with(&mut batch.comp, b"", &obj.data, deflater, scratch)?;
            u32::try_from(obj.data.len()).map_err(|_| crate::store::Error::Limit("object size"))?
        };
        let comp_len = u32::try_from(batch.comp.len() - rel_offset)
            .map_err(|_| crate::store::Error::Limit("compressed pack entry size"))?;
        batch.recs.push(GroupOutRecord {
            global_idx: gi,
            rel_offset,
            raw_pack: None,
            comp_len,
            raw_len,
            parent_idx: NO_PARENT,
        });
        return Ok(());
    }

    let obj = read.read_arc(oid)?;
    let rel_offset = batch.comp.len();
    deflater.reset();
    compress_with(&mut batch.comp, b"", &obj.data, deflater, scratch)?;
    let comp_len = u32::try_from(batch.comp.len() - rel_offset)
        .map_err(|_| crate::store::Error::Limit("compressed pack entry size"))?;
    let raw_len =
        u32::try_from(obj.data.len()).map_err(|_| crate::store::Error::Limit("object size"))?;
    batch.recs.push(GroupOutRecord {
        global_idx: gi,
        rel_offset,
        raw_pack: None,
        comp_len,
        raw_len,
        parent_idx: NO_PARENT,
    });
    if matches!(kind, ObjectKind::Tree | ObjectKind::Blob)
        && obj.data.len() >= 64
        && obj.data.len() < LARGE_RAW_COPY_MIN_BYTES
    {
        let role = roles[gi as usize];
        let sk = sketch_object(kind, hash, &obj.data);
        batch.roots.push(RootBaseInfo {
            global_idx: gi,
            kind,
            subtree_height: 0,
            max_root_depth: final_budgets.limit_for(role),
            role,
            comp_len,
            sketch: sk,
        });
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn encode_group<D: std::borrow::Borrow<ObjectDatabase>>(
    kind: ObjectKind,
    path: &[u8],
    members: &[u32],
    hash: HashKind,
    remaining: &[Oid],
    recency: &[u32],
    roles: &[ObjectRole],
    large_blobs: &HashSet<u32, OidBuildHasher>,
    history_adj: &HistCsr,
    intra_budgets: RoleDepthBudgets,
    final_budgets: RoleDepthBudgets,
    read: &mut ReadSession<D>,
    ws: &mut WorkerScratch,
    batch: &mut WorkerBatch,
) -> Result<(), Error> {
    if kind == ObjectKind::Blob && is_already_compressed_ext(path) {
        for &gi in members {
            let oid = remaining[gi as usize];
            if let Some(raw) = read.verify_raw_base_streaming(oid, LARGE_RAW_COPY_MIN_BYTES)? {
                batch.recs.push(GroupOutRecord {
                    global_idx: gi,
                    rel_offset: 0,
                    raw_pack: Some(raw),
                    comp_len: raw.comp_len,
                    raw_len: raw.raw_len,
                    parent_idx: NO_PARENT,
                });
                continue;
            }
            let rel_offset = batch.comp.len();
            let raw_len = if let Some((ObjectKind::Blob, rsz, hdr_len)) =
                read.read_raw_base_zlib(oid, 0, &mut ws.raw_buf)?
            {
                batch.comp.extend_from_slice(&ws.raw_buf[hdr_len..]);
                if ws.raw_buf.capacity() > 1024 * 1024 {
                    ws.raw_buf = Vec::new();
                }
                u32::try_from(rsz).map_err(|_| crate::store::Error::Limit("object size"))?
            } else {
                let obj = read.read_arc(oid)?;
                ws.deflater.reset();
                compress_with(
                    &mut batch.comp,
                    b"",
                    &obj.data,
                    &mut ws.deflater,
                    &mut ws.z_scratch,
                )?;
                u32::try_from(obj.data.len())
                    .map_err(|_| crate::store::Error::Limit("object size"))?
            };
            let comp_len = u32::try_from(batch.comp.len() - rel_offset)
                .map_err(|_| crate::store::Error::Limit("compressed pack entry size"))?;
            batch.recs.push(GroupOutRecord {
                global_idx: gi,
                rel_offset,
                raw_pack: None,
                comp_len,
                raw_len,
                parent_idx: NO_PARENT,
            });
        }
        return Ok(());
    }

    // Partition out giant (>= 16 MiB) blobs before group LRU delta planning so
    // multi-revision large binaries stream-verify in O(1) memory instead of
    // buffering multiple 64-256 MiB payloads for delta attempts.
    let small_owned: Vec<u32>;
    let members = if kind == ObjectKind::Blob
        && !large_blobs.is_empty()
        && members.iter().any(|gi| large_blobs.contains(gi))
    {
        let mut small = Vec::with_capacity(members.len());
        for &gi in members {
            if large_blobs.contains(&gi) {
                encode_singleton(
                    kind,
                    path,
                    gi,
                    hash,
                    remaining,
                    roles,
                    final_budgets,
                    read,
                    &mut ws.deflater,
                    &mut ws.z_scratch,
                    &mut ws.raw_buf,
                    batch,
                )?;
            } else {
                small.push(gi);
            }
        }
        if small.is_empty() {
            return Ok(());
        }
        small_owned = small;
        small_owned.as_slice()
    } else {
        members
    };

    let gn = members.len();
    if gn == 1 {
        return encode_singleton(
            kind,
            path,
            members[0],
            hash,
            remaining,
            roles,
            final_budgets,
            read,
            &mut ws.deflater,
            &mut ws.z_scratch,
            &mut ws.raw_buf,
            batch,
        );
    }

    ws.lru.clear();
    ws.active_members.clear();
    ws.group_members_in.clear();
    ws.local_roles.clear();
    let mut any_commit_delta_eligible = kind != ObjectKind::Commit;
    for &gi in members {
        let oid = remaining[gi as usize];
        let obj = read.read_arc(oid)?;
        // Giant (>= 16 MiB) blobs that arrived via OFS_DELTA/REF_DELTA or loose storage
        // were omitted from Stage-0 `large_blobs`. Emit them directly as depth-0 full bases
        // without caching them in `ws.lru`, planning deltas against them, or pushing them
        // into `batch.roots`, so they cannot accumulate in RAM or emit >64 MiB OBJ_OFS_DELTA.
        if kind == ObjectKind::Blob && obj.data.len() >= LARGE_RAW_COPY_MIN_BYTES {
            let rel_offset = batch.comp.len();
            ws.deflater.reset();
            compress_with(
                &mut batch.comp,
                b"",
                &obj.data,
                &mut ws.deflater,
                &mut ws.z_scratch,
            )?;
            let comp_len = u32::try_from(batch.comp.len() - rel_offset)
                .map_err(|_| crate::store::Error::Limit("compressed pack entry size"))?;
            let raw_len = u32::try_from(obj.data.len())
                .map_err(|_| crate::store::Error::Limit("object size"))?;
            batch.recs.push(GroupOutRecord {
                global_idx: gi,
                rel_offset,
                raw_pack: None,
                comp_len,
                raw_len,
                parent_idx: NO_PARENT,
            });
            continue;
        }
        if kind == ObjectKind::Commit && obj.data.len() >= 120 {
            any_commit_delta_eligible = true;
        }
        let li = ws.active_members.len() as u32;
        let sk = sketch_object(kind, hash, &obj.data);
        ws.lru.insert_loaded(li, obj);
        let role = roles[gi as usize];
        ws.active_members.push(gi);
        ws.local_roles.push(role);
        ws.group_members_in.push(GroupMember {
            oid,
            sketch: sk,
            recency: recency[gi as usize],
            role,
        });
    }

    let gn = ws.active_members.len();
    if gn == 0 {
        return Ok(());
    }
    if gn == 1 {
        let only_gi = ws.active_members[0];
        return encode_singleton(
            kind,
            path,
            only_gi,
            hash,
            remaining,
            roles,
            final_budgets,
            read,
            &mut ws.deflater,
            &mut ws.z_scratch,
            &mut ws.raw_buf,
            batch,
        );
    }

    // If every commit in this group is shorter than `120` bytes, `best_delta_len`
    // is `< 8` for every member so no commit can ever pass the delta gate.
    if kind == ObjectKind::Commit && !any_commit_delta_eligible {
        for lu in 0..gn {
            let gi = ws.active_members[lu];
            let tgt = ws.lru.get_or_read(lu as u32, remaining[gi as usize], read)?;
            let rel_offset = batch.comp.len();
            ws.deflater.reset();
            compress_with(
                &mut batch.comp,
                b"",
                &tgt.data,
                &mut ws.deflater,
                &mut ws.z_scratch,
            )?;
            let comp_len = (batch.comp.len() - rel_offset) as u32;
            batch.recs.push(GroupOutRecord {
                global_idx: gi,
                rel_offset,
                raw_pack: None,
                comp_len,
                raw_len: tgt.data.len() as u32,
                parent_idx: NO_PARENT,
            });
        }
        return Ok(());
    }

    ws.g2l.clear();
    if ws.g2l.capacity() < gn {
        ws.g2l.reserve(gn - ws.g2l.len());
    }
    for (li, &gi) in ws.active_members.iter().enumerate() {
        ws.g2l.insert(gi, li as u32);
    }

    ws.local_hist_off.clear();
    ws.local_hist_off.reserve(gn + 1);
    ws.local_hist_tgt.clear();
    ws.local_hist_edges.clear();
    for li in 0..gn {
        let gi = ws.active_members[li];
        let start = ws.local_hist_tgt.len();
        ws.local_hist_off.push(start as u32);
        for &nb in history_adj.neighbors(gi) {
            if let Some(&lj) = ws.g2l.get(&nb)
                && lj as usize != li
            {
                ws.local_hist_tgt.push(lj);
                ws.local_hist_edges.push((li as u32, lj));
            }
        }
        let end = ws.local_hist_tgt.len();
        if end - start > 1 {
            let active_ref = &ws.active_members;
            ws.local_hist_tgt[start..end].sort_unstable_by_key(|&lj| active_ref[lj as usize]);
            let mut write = start;
            let mut prev = u32::MAX;
            for read_pos in start..end {
                let v = ws.local_hist_tgt[read_pos];
                if v != prev {
                    ws.local_hist_tgt[write] = v;
                    write += 1;
                    prev = v;
                }
            }
            ws.local_hist_tgt.truncate(write);
        }
    }
    ws.local_hist_off.push(ws.local_hist_tgt.len() as u32);

    let plan = plan_group(&ws.group_members_in, &ws.local_hist_edges, intra_budgets)
        .map_err(crate::store::Error::from)?;
    let commit_gate = CommitDeltaGate::default();

    ws.emitted.clear();
    ws.emitted.resize(gn, false);
    ws.emitted_depth.clear();
    ws.emitted_depth.resize(gn, 0);
    ws.emitted_parent_l.clear();
    ws.emitted_parent_l.resize(gn, NO_PARENT);
    ws.emitted_comp_len.clear();
    ws.emitted_comp_len.resize(gn, 0);
    ws.recent_q.clear();

    ws.planned_children.clear();
    ws.planned_children.resize(gn, 0);
    for &p in &plan.parent {
        if p != NO_PARENT {
            ws.planned_children[p as usize] += 1;
        }
    }

    for &lu_u32 in &plan.dfs_order {
        let lu = lu_u32 as usize;
        let gi = ws.active_members[lu];
        let tgt = ws.lru.get_or_read(lu_u32, remaining[gi as usize], read)?;
        let planned_p = plan.parent[lu];
        let node_max_depth = plan.max_root_depth[lu];
        let is_hub = plan.subtree_height[lu] > 0;

        let (win_parent_l, win_parent_g, win_depth, win_raw_len, win_zbytes_is_delta) =
            if planned_p == NO_PARENT
                || node_max_depth == 0
                || (kind == ObjectKind::Commit && tgt.data.len() < 120)
            {
                ws.full_zbuf.clear();
                ws.deflater.reset();
                compress_with(
                    &mut ws.full_zbuf,
                    b"",
                    &tgt.data,
                    &mut ws.deflater,
                    &mut ws.z_scratch,
                )?;
                (NO_PARENT, NO_PARENT, 0u8, tgt.data.len() as u32, false)
            } else {
                // Commits always need `ws.full_zbuf` to evaluate `CommitDeltaGate`
                // (`>= 96 B` compressed savings). Deflating `tgt.data` once up front
                // lets us skip all delta attempts when `full_zbuf` is too small to
                // ever pass the gate (any valid zlib-wrapped delta is >= 10 bytes).
                let commit_full_ready = if kind == ObjectKind::Commit {
                    ws.full_zbuf.clear();
                    ws.deflater.reset();
                    compress_with(
                        &mut ws.full_zbuf,
                        b"",
                        &tgt.data,
                        &mut ws.deflater,
                        &mut ws.z_scratch,
                    )?;
                    true
                } else {
                    false
                };
                if commit_full_ready && ws.full_zbuf.len() < 106 {
                    (NO_PARENT, NO_PARENT, 0u8, tgt.data.len() as u32, false)
                } else {
                    // Any chosen parent `p` must have `emitted_depth[p] + 1 <= node_max_depth`
                    // so neither `lu` nor any planned descendant exceeds its role budget or `max_depth`.
                    let max_p_depth = node_max_depth - 1;
                    let mut primary = [u32::MAX; 4];
                    let mut primary_len = 0usize;
                    if ws.emitted[planned_p as usize]
                        && ws.emitted_depth[planned_p as usize] <= max_p_depth
                    {
                        primary[primary_len] = planned_p;
                        primary_len += 1;
                    }
                    let h_start = ws.local_hist_off[lu] as usize;
                    let h_end = ws.local_hist_off[lu + 1] as usize;
                    for idx in h_start..h_end {
                        if primary_len >= 4 {
                            break;
                        }
                        let hn = ws.local_hist_tgt[idx];
                        if hn != planned_p
                            && ws.emitted[hn as usize]
                            && ws.lru.contains(hn)
                            && ws.emitted_depth[hn as usize] <= max_p_depth
                            && !primary[..primary_len].contains(&hn)
                        {
                            primary[primary_len] = hn;
                            primary_len += 1;
                        }
                    }

                    let mut best_delta_len = if kind == ObjectKind::Commit {
                        (tgt.data.len().saturating_mul(75) / 100)
                            .min(tgt.data.len().saturating_sub(112))
                    } else {
                        tgt.data.len().saturating_sub(12)
                    }
                    .min(crate::store::odb::OBJECT_LIMIT);
                    let mut best_meta: Option<(u32, u8)> = None;
                    let mut early_exit = false;
                    let mut tried = 0usize;

                    // Phase 1: try `planned_p` and `local_hist` first. Only score `recent_q`
                    // if none of these hit the early-exit threshold (bit-for-bit identical).
                    for &cand in &primary[..primary_len] {
                        let ci = tried;
                        tried += 1;
                        let c_depth = ws.emitted_depth[cand as usize];
                        if c_depth > max_p_depth {
                            continue;
                        }
                        let eff_limit = if is_hub
                            && ci > 0
                            && best_meta.is_some_and(|b| c_depth > b.1.saturating_sub(1))
                        {
                            best_delta_len * 95 / 100
                        } else {
                            best_delta_len
                        };
                        if eff_limit < 8 {
                            early_exit = true;
                            break;
                        }
                        let ok = ws.lru.make_delta_from(
                            cand,
                            remaining[ws.active_members[cand as usize] as usize],
                            kind,
                            hash,
                            &tgt.data,
                            eff_limit,
                            ws.planned_children[cand as usize],
                            read,
                            &mut ws.delta_scratch,
                            &mut ws.cand_delta,
                        )?;
                        if ok && ws.cand_delta.len() < eff_limit {
                            best_delta_len = ws.cand_delta.len();
                            best_meta = Some((cand, c_depth + 1));
                            std::mem::swap(&mut ws.best_delta, &mut ws.cand_delta);
                            if (kind == ObjectKind::Tree && best_delta_len <= 64)
                                || (kind != ObjectKind::Tree
                                    && (best_delta_len * 32 <= tgt.data.len()
                                        || best_delta_len <= 48))
                            {
                                early_exit = true;
                                break;
                            }
                        }
                    }

                    // Phase 2: lazily select top-K (`<= 4`) candidates from `recent_q`
                    // using a stack-allocated fixed buffer (zero heap Vec, zero quicksort).
                    if !early_exit && best_delta_len >= 8 && !ws.recent_q.is_empty() {
                        let extra = if kind == ObjectKind::Tree { 4 } else { 2 };
                        let mut top = [(u64::MAX, u32::MAX, u32::MAX); 4];
                        let mut top_len = 0usize;
                        let lu_sketch = &ws.group_members_in[lu].sketch;
                        for &rn in ws.recent_q.iter().rev() {
                            if rn != planned_p
                                && ws.emitted[rn as usize]
                                && ws.lru.contains(rn)
                                && ws.emitted_depth[rn as usize] <= max_p_depth
                                && !primary[..primary_len].contains(&rn)
                            {
                                let est = lu_sketch.est_symmetric_diff_bytes(
                                    &ws.group_members_in[rn as usize].sketch,
                                );
                                let key = (est, ws.active_members[rn as usize], rn);
                                if top_len < extra {
                                    let mut pos = top_len;
                                    while pos > 0 && key < top[pos - 1] {
                                        top[pos] = top[pos - 1];
                                        pos -= 1;
                                    }
                                    top[pos] = key;
                                    top_len += 1;
                                } else if key < top[extra - 1] {
                                    let mut pos = extra - 1;
                                    while pos > 0 && key < top[pos - 1] {
                                        top[pos] = top[pos - 1];
                                        pos -= 1;
                                    }
                                    top[pos] = key;
                                }
                            }
                        }
                        for &(_, _, cand) in &top[..top_len] {
                            let ci = tried;
                            tried += 1;
                            let c_depth = ws.emitted_depth[cand as usize];
                            if c_depth > max_p_depth {
                                continue;
                            }
                            let eff_limit = if is_hub
                                && ci > 0
                                && best_meta.is_some_and(|b| c_depth > b.1.saturating_sub(1))
                            {
                                best_delta_len * 95 / 100
                            } else {
                                best_delta_len
                            };
                            if eff_limit < 8 {
                                break;
                            }
                            let ok = ws.lru.make_delta_from(
                                cand,
                                remaining[ws.active_members[cand as usize] as usize],
                                kind,
                                hash,
                                &tgt.data,
                                eff_limit,
                                ws.planned_children[cand as usize],
                                read,
                                &mut ws.delta_scratch,
                                &mut ws.cand_delta,
                            )?;
                            if ok && ws.cand_delta.len() < eff_limit {
                                best_delta_len = ws.cand_delta.len();
                                best_meta = Some((cand, c_depth + 1));
                                std::mem::swap(&mut ws.best_delta, &mut ws.cand_delta);
                                if (kind == ObjectKind::Tree && best_delta_len <= 64)
                                    || (kind != ObjectKind::Tree
                                        && (best_delta_len * 32 <= tgt.data.len()
                                            || best_delta_len <= 48))
                                {
                                    break;
                                }
                            }
                        }
                    }

                    if let Some((win_l, win_d)) = best_meta {
                        let d_len = ws.best_delta.len();
                        ws.delta_zbuf.clear();
                        ws.deflater.reset();
                        compress_with(
                            &mut ws.delta_zbuf,
                            b"",
                            &ws.best_delta,
                            &mut ws.deflater,
                            &mut ws.z_scratch,
                        )?;
                        if kind != ObjectKind::Commit && d_len.saturating_mul(4) < tgt.data.len() {
                            (
                                win_l,
                                ws.active_members[win_l as usize],
                                win_d,
                                d_len as u32,
                                true,
                            )
                        } else {
                            if !commit_full_ready {
                                ws.full_zbuf.clear();
                                ws.deflater.reset();
                                compress_with(
                                    &mut ws.full_zbuf,
                                    b"",
                                    &tgt.data,
                                    &mut ws.deflater,
                                    &mut ws.z_scratch,
                                )?;
                            }
                            let accept = if kind == ObjectKind::Commit {
                                commit_gate.accepts(ws.full_zbuf.len(), ws.delta_zbuf.len())
                            } else {
                                ws.delta_zbuf.len().saturating_add(16) <= ws.full_zbuf.len()
                            };
                            if accept {
                                (
                                    win_l,
                                    ws.active_members[win_l as usize],
                                    win_d,
                                    d_len as u32,
                                    true,
                                )
                            } else {
                                (NO_PARENT, NO_PARENT, 0u8, tgt.data.len() as u32, false)
                            }
                        }
                    } else {
                        if !commit_full_ready {
                            ws.full_zbuf.clear();
                            ws.deflater.reset();
                            compress_with(
                                &mut ws.full_zbuf,
                                b"",
                                &tgt.data,
                                &mut ws.deflater,
                                &mut ws.z_scratch,
                            )?;
                        }
                        (NO_PARENT, NO_PARENT, 0u8, tgt.data.len() as u32, false)
                    }
                }
            };

        let rel_offset = batch.comp.len();
        if win_zbytes_is_delta {
            batch.comp.extend_from_slice(&ws.delta_zbuf);
        } else {
            batch.comp.extend_from_slice(&ws.full_zbuf);
        }
        let comp_len = (batch.comp.len() - rel_offset) as u32;

        batch.recs.push(GroupOutRecord {
            global_idx: gi,
            rel_offset,
            raw_pack: None,
            comp_len,
            raw_len: win_raw_len,
            parent_idx: win_parent_g,
        });

        ws.emitted[lu] = true;
        ws.emitted_depth[lu] = win_depth;
        ws.emitted_parent_l[lu] = win_parent_l;
        ws.emitted_comp_len[lu] = comp_len;

        if ws.recent_q.len() == 32 {
            ws.recent_q.pop_front();
        }
        ws.recent_q.push_back(lu_u32);
    }

    // Recompute exact bottom-up `subtree_height` and `max_root_depth` via kernel
    // using `final_budgets` so Stage 4 strictly obeys `max_depth` and all role caps.
    if matches!(kind, ObjectKind::Tree | ObjectKind::Blob) {
        let bounds = compute_subtree_bounds(&ws.emitted_parent_l, &ws.local_roles, final_budgets)
            .map_err(crate::store::Error::from)?;
        for lu in 0..gn {
            if ws.emitted_parent_l[lu] == NO_PARENT
                && ws.group_members_in[lu].sketch.size >= 64
                && (kind != ObjectKind::Blob
                    || (ws.group_members_in[lu].sketch.size as usize) < LARGE_RAW_COPY_MIN_BYTES)
            {
                let gi = ws.active_members[lu];
                batch.roots.push(RootBaseInfo {
                    global_idx: gi,
                    kind,
                    subtree_height: bounds.subtree_height[lu],
                    max_root_depth: bounds.max_root_depth[lu],
                    role: ws.local_roles[lu],
                    comp_len: ws.emitted_comp_len[lu],
                    sketch: ws.group_members_in[lu].sketch,
                });
            }
        }
    }

    Ok(())
}

fn flush_batch(
    shared: &Mutex<SharedStage3<'_>>,
    batch: &mut WorkerBatch,
    recency: &[u32],
) -> Result<(), Error> {
    if batch.recs.is_empty() && batch.roots.is_empty() {
        return Ok(());
    }
    let mut guard = shared
        .lock()
        .map_err(|_| crate::store::Error::Malformed("stage3 lock poisoned"))?;
    let base_off = if batch.comp.is_empty() {
        0
    } else {
        guard.store.append(&batch.comp)?
    };
    for r in &batch.recs {
        let payload = match r.raw_pack {
            Some(raw) => SlotPayload::RawPack(raw),
            None => SlotPayload::Store {
                offset: base_off.saturating_add(r.rel_offset as u64),
            },
        };
        guard.slots[r.global_idx as usize] = EncodedSlot {
            payload,
            comp_len: r.comp_len,
            raw_len: r.raw_len,
            parent_idx: r.parent_idx,
        };
    }
    let cap = guard.max_roots_per_kind;
    for root in batch.roots.drain(..) {
        match root.kind {
            ObjectKind::Blob => guard.blob_roots.push(root),
            ObjectKind::Tree => guard.tree_roots.push(root),
            ObjectKind::Commit | ObjectKind::Tag => {}
        }
    }
    if cap > 0 && cap < usize::MAX && guard.blob_roots.len() >= cap.saturating_mul(2) {
        SharedStage3::compact_roots(&mut guard.blob_roots, cap, recency);
    }
    if cap > 0 && cap < usize::MAX && guard.tree_roots.len() >= cap.saturating_mul(2) {
        SharedStage3::compact_roots(&mut guard.tree_roots, cap, recency);
    }
    drop(guard);
    batch.comp.clear();
    batch.recs.clear();
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn evaluate_cross_path_child<D: std::borrow::Borrow<ObjectDatabase>>(
    child_li: usize,
    target_kind: ObjectKind,
    hash: HashKind,
    final_budgets: RoleDepthBudgets,
    subset: &[RootBaseInfo],
    cp_roots: &[CrossPathRoot<'_>],
    cands: &[u32],
    remaining: &[Oid],
    ws: &mut WorkerScratch,
    read: &mut ReadSession<D>,
) -> Result<Option<(usize, u32, Vec<u8>)>, Error> {
    if cands.is_empty() {
        return Ok(None);
    }
    let child_info = subset[child_li];
    let eff_cap = child_info
        .max_root_depth
        .min(final_budgets.limit_for(child_info.role));
    if eff_cap == 0 || child_info.subtree_height.saturating_add(1) > final_budgets.max_depth {
        return Ok(None);
    }
    if target_kind == ObjectKind::Blob && is_already_compressed_ext(cp_roots[child_li].path) {
        return Ok(None);
    }

    let tgt_obj = ws.lru.get_or_read(
        child_info.global_idx,
        remaining[child_info.global_idx as usize],
        read,
    )?;
    let mut best_base = usize::MAX;
    let mut has_best = false;
    let mut best_len =
        (tgt_obj.data.len().saturating_mul(9) / 10).min(crate::store::odb::OBJECT_LIMIT);

    for &base_li_u32 in cands {
        let base_li = base_li_u32 as usize;
        if base_li >= child_li {
            continue;
        }
        let base_g = subset[base_li].global_idx;
        // Stateless (`planned_children = 0`, no persistent `PreparedBase`) so Stage-4
        // delta encoding is 100% invariant to worker scheduling and LRU eviction order.
        let ok = ws.lru.make_delta_from(
            base_g,
            remaining[base_g as usize],
            target_kind,
            hash,
            &tgt_obj.data,
            best_len,
            0,
            read,
            &mut ws.delta_scratch,
            &mut ws.cand_delta,
        )?;
        if ok
            && ws.cand_delta.len().saturating_add(24) < tgt_obj.data.len()
            && ws.cand_delta.len() < best_len
        {
            best_len = ws.cand_delta.len();
            best_base = base_li;
            has_best = true;
            std::mem::swap(&mut ws.best_delta, &mut ws.cand_delta);
            if best_len.saturating_mul(7) <= tgt_obj.data.len() {
                break;
            }
        }
    }

    if !has_best {
        return Ok(None);
    }
    let mut zbytes = Vec::new();
    ws.deflater.reset();
    compress_with(
        &mut zbytes,
        b"",
        &ws.best_delta,
        &mut ws.deflater,
        &mut ws.z_scratch,
    )?;
    if zbytes.len().saturating_add(16) < child_info.comp_len as usize {
        Ok(Some((best_base, ws.best_delta.len() as u32, zbytes)))
    } else {
        Ok(None)
    }
}

/// Deterministically resolve Stage-4 depth-cap collisions in strict canonical DAG
/// order (`0..subset.len()`).
///
/// When `child_li`'s winning `base_li` itself became a Stage-4 delta whose resulting
/// depth violates `child_li`'s role or subtree budget (for example, a cluster of many
/// near-identical `HeadBlob`s with `max_depth = 1` or `RecentBlob`s with `max_depth = 2`),
/// walk up the accepted Stage-4 ancestor chain to the deepest depth-eligible ancestor
/// (and consider any remaining depth-eligible LSH candidates) and re-evaluate statelessly.
/// Runs strictly in canonical index order so output is 100% invariant across thread counts.
#[allow(clippy::too_many_arguments)]
fn resolve_stage4_depth_fallbacks<D: std::borrow::Borrow<ObjectDatabase>>(
    target_kind: ObjectKind,
    hash: HashKind,
    final_budgets: RoleDepthBudgets,
    stage4_lru_bytes: usize,
    subset: &[RootBaseInfo],
    cp_roots: &[CrossPathRoot<'_>],
    cand_lists: &[Vec<u32>],
    remaining: &[Oid],
    winners: &mut [Option<(usize, u32, Vec<u8>)>],
    read: &mut ReadSession<D>,
) -> Result<usize, Error> {
    let sub_n = subset.len();
    let mut sim_parent = vec![NO_PARENT; sub_n];
    let mut sim_depth = vec![0u8; sub_n];
    let mut fb_ws: Option<WorkerScratch> = None;
    let mut fb_cands: Vec<u32> = Vec::with_capacity(8);

    for child_li in 1..sub_n {
        let Some((base_li, _, _)) = winners[child_li] else {
            continue;
        };
        let child_root = &cp_roots[child_li];
        let child_eff_cap = child_root
            .max_root_depth
            .min(final_budgets.limit_for(child_root.role));
        let can_attach = |base_depth: u8| -> bool {
            base_depth.checked_add(1).is_some_and(|new_d| {
                new_d <= child_eff_cap
                    && new_d
                        .checked_add(child_root.subtree_height)
                        .is_some_and(|deepest| deepest <= final_budgets.max_depth)
            })
        };
        if !can_attach(0) {
            winners[child_li] = None;
            continue;
        }
        if can_attach(sim_depth[base_li]) {
            sim_parent[child_li] = base_li as u32;
            sim_depth[child_li] = sim_depth[base_li] + 1;
            continue;
        }

        // Walk up the accepted Stage-4 chain to the deepest depth-eligible ancestor
        // (guaranteed to terminate at depth 0 at worst since `can_attach(0)` holds).
        let mut anc = base_li;
        while !can_attach(sim_depth[anc]) {
            let p = sim_parent[anc];
            if p == NO_PARENT {
                break;
            }
            anc = p as usize;
        }

        fb_cands.clear();
        if anc < child_li && can_attach(sim_depth[anc]) {
            fb_cands.push(anc as u32);
        }
        for &c in &cand_lists[child_li] {
            let c_idx = c as usize;
            if c_idx < child_li && can_attach(sim_depth[c_idx]) && !fb_cands.contains(&c) {
                fb_cands.push(c);
            }
        }

        let ws = fb_ws.get_or_insert_with(|| WorkerScratch::new(stage4_lru_bytes));
        winners[child_li] = evaluate_cross_path_child(
            child_li,
            target_kind,
            hash,
            final_budgets,
            subset,
            cp_roots,
            &fb_cands,
            remaining,
            ws,
            read,
        )?;
        if let Some((fb_base, _, _)) = winners[child_li] {
            sim_parent[child_li] = fb_base as u32;
            sim_depth[child_li] = sim_depth[fb_base] + 1;
        }
    }

    #[cfg(test)]
    let delta_bytes = fb_ws.map_or(0, |ws| ws.lru.delta_bytes);
    #[cfg(not(test))]
    let delta_bytes = 0usize;
    Ok(delta_bytes)
}

struct LruEntry {
    obj: Arc<Object>,
    prepared: PreparedBase,
}

struct RawObjectLru {
    map: HashMap<u32, LruEntry, OidBuildHasher>,
    order: VecDeque<u32>,
    bytes: usize,
    max_bytes: usize,
    #[cfg(test)]
    delta_bytes: usize,
}

impl RawObjectLru {
    fn new(max_bytes: usize) -> Self {
        Self {
            map: HashMap::with_hasher(OidBuildHasher),
            order: VecDeque::new(),
            bytes: 0,
            max_bytes,
            #[cfg(test)]
            delta_bytes: 0,
        }
    }

    fn clear(&mut self) {
        self.map.clear();
        self.order.clear();
        self.bytes = 0;
    }

    fn contains(&self, idx: u32) -> bool {
        self.map.contains_key(&idx)
    }

    fn evict_to_fit(&mut self, incoming: usize, protect: Option<u32>) {
        while self.bytes.saturating_add(incoming) > self.max_bytes {
            let Some(old) = self.order.pop_front() else {
                break;
            };
            if protect == Some(old) {
                self.order.push_back(old);
                if self.order.len() <= 1 {
                    break;
                }
                continue;
            }
            if let Some(evicted) = self.map.remove(&old) {
                let entry_bytes = evicted
                    .obj
                    .data
                    .len()
                    .saturating_add(evicted.prepared.mem_bytes());
                self.bytes = self.bytes.saturating_sub(entry_bytes);
            }
        }
    }

    fn insert_loaded(&mut self, idx: u32, obj: Arc<Object>) {
        let sz = obj.data.len();
        if sz <= self.max_bytes / 2 {
            self.evict_to_fit(sz, None);
            if self
                .map
                .insert(
                    idx,
                    LruEntry {
                        obj,
                        prepared: PreparedBase::for_planned_children(0),
                    },
                )
                .is_none()
            {
                self.order.push_back(idx);
                self.bytes = self.bytes.saturating_add(sz);
            }
        }
    }

    fn get_or_read<D: std::borrow::Borrow<ObjectDatabase>>(
        &mut self,
        idx: u32,
        oid: Oid,
        read: &mut ReadSession<D>,
    ) -> Result<Arc<Object>, Error> {
        if let Some(hit) = self.map.get(&idx) {
            return Ok(Arc::clone(&hit.obj));
        }
        let obj = read.read_arc(oid)?;
        let sz = obj.data.len();
        if sz <= self.max_bytes / 2 {
            self.evict_to_fit(sz, None);
            if self
                .map
                .insert(
                    idx,
                    LruEntry {
                        obj: Arc::clone(&obj),
                        prepared: PreparedBase::for_planned_children(0),
                    },
                )
                .is_none()
            {
                self.order.push_back(idx);
                self.bytes = self.bytes.saturating_add(sz);
            }
        }
        Ok(obj)
    }

    #[allow(clippy::too_many_arguments)]
    fn make_delta_from<D: std::borrow::Borrow<ObjectDatabase>>(
        &mut self,
        base_idx: u32,
        base_oid: Oid,
        kind: ObjectKind,
        hash: HashKind,
        tgt_data: &[u8],
        limit: usize,
        planned_children: u32,
        read: &mut ReadSession<D>,
        scratch: &mut DeltaScratch,
        out: &mut Vec<u8>,
    ) -> Result<bool, Error> {
        if !self.map.contains_key(&base_idx) {
            let obj = read.read_arc(base_oid)?;
            let sz = obj.data.len();
            if sz <= self.max_bytes / 2 {
                self.evict_to_fit(sz, None);
                if self
                    .map
                    .insert(
                        base_idx,
                        LruEntry {
                            obj,
                            prepared: PreparedBase::for_planned_children(planned_children),
                        },
                    )
                    .is_none()
                {
                    self.order.push_back(base_idx);
                    self.bytes = self.bytes.saturating_add(sz);
                }
            } else {
                let ok = encode_delta_with_prepared_into(
                    kind, hash, &obj.data, None, tgt_data, limit, scratch, out,
                )
                .map_err(crate::store::Error::from)?;
                #[cfg(test)]
                {
                    let stats = scratch.last_stats();
                    self.delta_bytes = self.delta_bytes.saturating_add(
                        stats.prefix_suffix_bytes
                            + stats.index_entries_built
                            + stats.byte_comparisons,
                    );
                }
                return Ok(ok);
            }
        }

        let (ok, added_mem) = {
            let Some(entry) = self.map.get_mut(&base_idx) else {
                return Ok(false);
            };
            if planned_children >= rgit_kernel::pack::delta::HUB_PREPARED_MIN_CHILDREN
                && !entry.prepared.is_enabled()
            {
                entry.prepared = PreparedBase::for_planned_children(planned_children);
            }
            let before = entry.prepared.mem_bytes();
            let prep = (entry.prepared.is_enabled() || before > 0).then_some(&mut entry.prepared);
            let ok = encode_delta_with_prepared_into(
                kind,
                hash,
                &entry.obj.data,
                prep,
                tgt_data,
                limit,
                scratch,
                out,
            )
            .map_err(crate::store::Error::from)?;
            #[cfg(test)]
            {
                let stats = scratch.last_stats();
                self.delta_bytes = self.delta_bytes.saturating_add(
                    stats.prefix_suffix_bytes + stats.index_entries_built + stats.byte_comparisons,
                );
            }
            let after = entry.prepared.mem_bytes();
            (ok, after.saturating_sub(before))
        };
        if added_mem > 0 {
            self.bytes = self.bytes.saturating_add(added_mem);
            self.evict_to_fit(0, Some(base_idx));
        }
        Ok(ok)
    }
}

/// Bounded fair multi-ref BFS discovering commits in `selected \ remaining`
/// across ALL ref tips (HEAD, local branches, remote tracking refs, peeled tags)
/// up to `max_commits`. Seeding every ref tip at BFS distance 0 guarantees that
/// non-HEAD branches (such as `refs/remotes/upstream/main`) are visited even when
/// `HEAD` has > 4,096 commits, while strictly bounding work for partial loose tails
/// without scanning all of `selected`.
#[allow(clippy::too_many_arguments)]
fn discover_selected_commits_bounded(
    read: &mut ReadSession<&ObjectDatabase>,
    hash: HashKind,
    selected: &BTreeSet<Oid>,
    oid_index: &OidFanout<'_>,
    head_oid: Option<Oid>,
    ref_tips: &[Oid],
    max_commits: usize,
    out: &mut Vec<(u64, Oid)>,
) {
    let mut q: VecDeque<Oid> = VecDeque::new();
    let mut seen_c: OidSet = HashSet::with_hasher(OidBuildHasher);
    let mut parents = Vec::with_capacity(4);

    let mut enqueue_seed = |seed: Oid, read: &mut ReadSession<&ObjectDatabase>| {
        let mut cur = seed;
        for _ in 0..16 {
            if !selected.contains(&cur) || seen_c.contains(&cur.into()) {
                return;
            }
            let Ok(obj) = read.read_arc(cur) else {
                return;
            };
            match obj.kind {
                ObjectKind::Commit => {
                    if !oid_index.contains(cur) && seen_c.insert(cur.into()) {
                        q.push_back(cur);
                    }
                    return;
                }
                ObjectKind::Tag => {
                    let Some(target) = parse_tag_target(&obj.data, hash) else {
                        return;
                    };
                    cur = target;
                }
                ObjectKind::Tree | ObjectKind::Blob => return,
            }
        }
    };

    if let Some(head) = head_oid {
        enqueue_seed(head, read);
    }
    let mut sorted_tips: Vec<Oid> = ref_tips.to_vec();
    sorted_tips.sort_unstable();
    sorted_tips.dedup();
    for tip in sorted_tips {
        enqueue_seed(tip, read);
    }

    while let Some(cid) = q.pop_front() {
        if out.len() >= max_commits {
            break;
        }
        out.push((u64::MAX, cid));
        if out.len() >= max_commits {
            break;
        }
        if let Ok(obj) = read.read_arc(cid)
            && obj.kind == ObjectKind::Commit
        {
            parse_commit_all_parents(&obj.data, hash, &mut parents);
            for &p in &parents {
                if selected.contains(&p) && !oid_index.contains(p) && seen_c.insert(p.into()) {
                    q.push_back(p);
                }
            }
        }
    }
    out.sort_unstable_by_key(|&(off, oid)| (off, oid));
}

fn parse_commit_all_parents(raw: &[u8], hash: HashKind, out: &mut Vec<Oid>) {
    out.clear();
    let hex_len = hash.byte_len() * 2;
    for line in raw.split(|&b| b == b'\n') {
        if line.is_empty() {
            break;
        }
        if line.starts_with(b"parent ")
            && line.len() == 7 + hex_len
            && let Ok(oid) = Oid::from_hex(&line[7..])
            && oid.kind() == hash
        {
            out.push(oid);
        }
    }
}

fn parse_tag_target(raw: &[u8], hash: HashKind) -> Option<Oid> {
    let hex_len = hash.byte_len() * 2;
    for line in raw.split(|&b| b == b'\n') {
        if line.is_empty() {
            break;
        }
        if line.starts_with(b"object ")
            && line.len() == 7 + hex_len
            && let Ok(oid) = Oid::from_hex(&line[7..])
            && oid.kind() == hash
        {
            return Some(oid);
        }
    }
    None
}

fn parse_commit_refs(raw: &[u8], hash: HashKind) -> (Option<Oid>, Option<Oid>, u64, i64) {
    let hex_len = hash.byte_len() * 2;
    let mut tree_oid = None;
    let mut parent1 = None;
    let mut author_hash = 0u64;
    let mut timestamp = 0i64;
    for line in raw.split(|&b| b == b'\n') {
        if line.is_empty() {
            break;
        }
        if line.starts_with(b"tree ") && line.len() == 5 + hex_len {
            if let Ok(oid) = Oid::from_hex(&line[5..])
                && oid.kind() == hash
            {
                tree_oid = Some(oid);
            }
        } else if line.starts_with(b"parent ") && line.len() == 7 + hex_len && parent1.is_none() {
            if let Ok(oid) = Oid::from_hex(&line[7..])
                && oid.kind() == hash
            {
                parent1 = Some(oid);
            }
        } else if line.starts_with(b"author ") {
            let trimmed = match line.iter().rposition(|&b| b == b'>') {
                Some(idx) => {
                    if timestamp == 0 {
                        timestamp = parse_ident_timestamp(&line[idx + 1..]);
                    }
                    &line[7..=idx]
                }
                None => &line[7..],
            };
            let mut h = 0x517c_c1b7_2722_0a95u64;
            for &b in trimmed {
                h = (h.rotate_left(5) ^ u64::from(b)).wrapping_mul(0x517c_c1b7_2722_0a95);
            }
            author_hash = h;
        } else if line.starts_with(b"committer ")
            && let Some(idx) = line.iter().rposition(|&b| b == b'>')
        {
            timestamp = parse_ident_timestamp(&line[idx + 1..]);
        }
    }
    (tree_oid, parent1, author_hash, timestamp)
}

fn parse_ident_timestamp(tail: &[u8]) -> i64 {
    let mut it = tail.split(|&b| b == b' ').filter(|s| !s.is_empty());
    let Some(tok) = it.next() else {
        return 0;
    };
    std::str::from_utf8(tok)
        .ok()
        .and_then(|s| s.parse::<i64>().ok())
        .unwrap_or(0)
}

/// Mark regular-file blobs (`100644` / `100755`) touched in the last
/// `DEFAULT_RECENT_HISTORY_WINDOW` (`HEAD~32`) first-parent commits as
/// `ObjectRole::RecentBlob` (`depth <= 2`), preserving `HeadBlob` (`depth <= 1`).
#[allow(clippy::too_many_arguments)]
fn mark_recent_first_parent_blobs<FT, FP>(
    read: &mut ReadSession<&ObjectDatabase>,
    hash: HashKind,
    head_oid: Oid,
    walk_only_remaining: bool,
    oid_index: &OidFanout<'_>,
    lookup_tree: &FT,
    lookup_parent1: &FP,
    roles: &mut [ObjectRole],
) -> usize
where
    FT: Fn(Oid) -> Option<Oid>,
    FP: Fn(Oid) -> Option<Oid>,
{
    let mut seen_commits: OidSet = HashSet::with_hasher(OidBuildHasher);
    let mut visited_diff_pairs: HashSet<(ObjectId, ObjectId), OidBuildHasher> =
        HashSet::with_hasher(OidBuildHasher);
    let mut promoted = 0usize;
    let mut cur = head_oid;

    for _step in 0..DEFAULT_RECENT_HISTORY_WINDOW {
        if promoted >= MAX_RECENT_BLOBS || !seen_commits.insert(cur.into()) {
            break;
        }
        let cur_tree = lookup_tree(cur).or_else(|| {
            if walk_only_remaining {
                return None;
            }
            read.read_arc(cur)
                .ok()
                .filter(|o| o.kind == ObjectKind::Commit)
                .and_then(|o| parse_commit_refs(&o.data, hash).0)
        });
        let parent1 = lookup_parent1(cur).or_else(|| {
            if walk_only_remaining {
                return None;
            }
            read.read_arc(cur)
                .ok()
                .filter(|o| o.kind == ObjectKind::Commit)
                .and_then(|o| parse_commit_refs(&o.data, hash).1)
        });
        let Some(t_cur) = cur_tree else {
            break;
        };
        if walk_only_remaining && !oid_index.contains(t_cur) {
            break;
        }
        let Some(p1) = parent1 else {
            // Reached a root commit within the recent window: promote its regular-file blobs.
            mark_tree_regular_blobs_recent(read, hash, t_cur, oid_index, roles, &mut promoted, 0);
            break;
        };
        let p_tree = lookup_tree(p1).or_else(|| {
            if walk_only_remaining {
                return None;
            }
            read.read_arc(p1)
                .ok()
                .filter(|o| o.kind == ObjectKind::Commit)
                .and_then(|o| parse_commit_refs(&o.data, hash).0)
        });
        if let Some(t_old) = p_tree
            && t_cur != t_old
            && (!walk_only_remaining || oid_index.contains(t_old))
        {
            diff_trees_mark_recent_blobs(
                read,
                hash,
                t_cur,
                t_old,
                oid_index,
                roles,
                &mut promoted,
                &mut visited_diff_pairs,
                0,
            );
        }
        cur = p1;
    }
    promoted
}

#[inline]
fn is_regular_blob_mode(mode: TreeMode) -> bool {
    matches!(mode, TreeMode::File | TreeMode::Executable)
}

#[inline]
fn promote_recent_blob(
    oid: Oid,
    oid_index: &OidFanout<'_>,
    roles: &mut [ObjectRole],
    count: &mut usize,
) {
    if *count >= MAX_RECENT_BLOBS {
        return;
    }
    if let Some(idx) = oid_index.get(oid)
        && roles[idx as usize] == ObjectRole::General
    {
        roles[idx as usize] = ObjectRole::RecentBlob;
        *count += 1;
    }
}

fn mark_tree_regular_blobs_recent(
    read: &mut ReadSession<&ObjectDatabase>,
    hash: HashKind,
    tree_oid: Oid,
    oid_index: &OidFanout<'_>,
    roles: &mut [ObjectRole],
    promoted: &mut usize,
    depth: usize,
) {
    if depth > MAX_DIFF_TREE_DEPTH || *promoted >= MAX_RECENT_BLOBS {
        return;
    }
    let Ok(obj) = read.read_arc(tree_oid) else {
        return;
    };
    if obj.kind != ObjectKind::Tree {
        return;
    }
    let mut subtrees = Vec::new();
    let mut data = obj.data.as_slice();
    while let Ok((entry, rest)) = rgit_kernel::tree::parse_entry(data, hash) {
        data = rest;
        if entry.mode == TreeMode::Tree {
            subtrees.push(entry.oid);
        } else if is_regular_blob_mode(entry.mode) {
            promote_recent_blob(entry.oid, oid_index, roles, promoted);
            if *promoted >= MAX_RECENT_BLOBS {
                return;
            }
        }
    }
    drop(obj);
    for sub in subtrees {
        mark_tree_regular_blobs_recent(read, hash, sub, oid_index, roles, promoted, depth + 1);
        if *promoted >= MAX_RECENT_BLOBS {
            return;
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn diff_trees_mark_recent_blobs(
    read: &mut ReadSession<&ObjectDatabase>,
    hash: HashKind,
    t_new: Oid,
    t_old: Oid,
    oid_index: &OidFanout<'_>,
    roles: &mut [ObjectRole],
    promoted: &mut usize,
    visited_pairs: &mut HashSet<(ObjectId, ObjectId), OidBuildHasher>,
    depth: usize,
) {
    if t_new == t_old
        || depth > MAX_DIFF_TREE_DEPTH
        || *promoted >= MAX_RECENT_BLOBS
        || !visited_pairs.insert((t_new.into(), t_old.into()))
    {
        return;
    }
    let (Ok(o_new), Ok(o_old)) = (read.read_arc(t_new), read.read_arc(t_old)) else {
        return;
    };
    if o_new.kind != ObjectKind::Tree || o_old.kind != ObjectKind::Tree {
        return;
    }

    let mut r1 = o_new.data.as_slice();
    let mut r2 = o_old.data.as_slice();
    let mut e1 = rgit_kernel::tree::parse_entry(r1, hash).ok();
    let mut e2 = rgit_kernel::tree::parse_entry(r2, hash).ok();
    let mut sub_pairs: Vec<(Oid, Oid)> = Vec::new();
    let mut added_or_removed_trees: Vec<Oid> = Vec::new();

    while *promoted < MAX_RECENT_BLOBS {
        match (e1, e2) {
            (Some((a, rest1)), Some((b, rest2))) => {
                let a_dir = a.mode == TreeMode::Tree;
                let b_dir = b.mode == TreeMode::Tree;
                match cmp_tree_name(a.name, a_dir, b.name, b_dir) {
                    std::cmp::Ordering::Equal => {
                        if a.oid != b.oid {
                            if a_dir && b_dir {
                                sub_pairs.push((a.oid, b.oid));
                            } else {
                                if is_regular_blob_mode(a.mode) {
                                    promote_recent_blob(a.oid, oid_index, roles, promoted);
                                } else if a_dir {
                                    added_or_removed_trees.push(a.oid);
                                }
                                if is_regular_blob_mode(b.mode) {
                                    promote_recent_blob(b.oid, oid_index, roles, promoted);
                                } else if b_dir {
                                    added_or_removed_trees.push(b.oid);
                                }
                            }
                        }
                        r1 = rest1;
                        r2 = rest2;
                        e1 = rgit_kernel::tree::parse_entry(r1, hash).ok();
                        e2 = rgit_kernel::tree::parse_entry(r2, hash).ok();
                    }
                    std::cmp::Ordering::Less => {
                        if is_regular_blob_mode(a.mode) {
                            promote_recent_blob(a.oid, oid_index, roles, promoted);
                        } else if a_dir {
                            added_or_removed_trees.push(a.oid);
                        }
                        r1 = rest1;
                        e1 = rgit_kernel::tree::parse_entry(r1, hash).ok();
                    }
                    std::cmp::Ordering::Greater => {
                        if is_regular_blob_mode(b.mode) {
                            promote_recent_blob(b.oid, oid_index, roles, promoted);
                        } else if b_dir {
                            added_or_removed_trees.push(b.oid);
                        }
                        r2 = rest2;
                        e2 = rgit_kernel::tree::parse_entry(r2, hash).ok();
                    }
                }
            }
            (Some((a, rest1)), None) => {
                if is_regular_blob_mode(a.mode) {
                    promote_recent_blob(a.oid, oid_index, roles, promoted);
                } else if a.mode == TreeMode::Tree {
                    added_or_removed_trees.push(a.oid);
                }
                r1 = rest1;
                e1 = rgit_kernel::tree::parse_entry(r1, hash).ok();
            }
            (None, Some((b, rest2))) => {
                if is_regular_blob_mode(b.mode) {
                    promote_recent_blob(b.oid, oid_index, roles, promoted);
                } else if b.mode == TreeMode::Tree {
                    added_or_removed_trees.push(b.oid);
                }
                r2 = rest2;
                e2 = rgit_kernel::tree::parse_entry(r2, hash).ok();
            }
            (None, None) => break,
        }
    }
    drop(o_new);
    drop(o_old);
    for (s1, s2) in sub_pairs {
        diff_trees_mark_recent_blobs(
            read,
            hash,
            s1,
            s2,
            oid_index,
            roles,
            promoted,
            visited_pairs,
            depth + 1,
        );
        if *promoted >= MAX_RECENT_BLOBS {
            return;
        }
    }
    for sub in added_or_removed_trees {
        mark_tree_regular_blobs_recent(read, hash, sub, oid_index, roles, promoted, depth + 1);
        if *promoted >= MAX_RECENT_BLOBS {
            return;
        }
    }
}

/// Deterministic iterative DFS tree walk using `AtomicU32::fetch_min` over `best_rank`.
/// Visits entries in exact canonical Git tree order and records `(obj_idx, commit_rank, lpid)`
/// whenever `commit_rank < prev_best_rank`.
#[allow(clippy::too_many_arguments)]
fn walk_tree_iterative<D: std::borrow::Borrow<ObjectDatabase>>(
    read: &mut ReadSession<D>,
    hash: HashKind,
    root_tree: Oid,
    commit_rank: u32,
    from_head: bool,
    walk_only_remaining: bool,
    oid_index: &OidFanout<'_>,
    best_rank: &[AtomicU32],
    mut roles: Option<&mut [ObjectRole]>,
    local_arena: &mut PathArena,
    local_assigned: &mut Vec<(u32, u32, u32)>,
) {
    struct Frame {
        tree_oid: Oid,
        path_len: usize,
        depth: usize,
        name_start: usize,
        name_len: usize,
    }

    let mut path_buf: Vec<u8> = Vec::with_capacity(256);
    let mut name_arena: Vec<u8> = Vec::with_capacity(1024);
    let mut stack: Vec<Frame> = Vec::with_capacity(32);
    let mut visited_non_rem: OidSet = HashSet::with_hasher(OidBuildHasher);

    stack.push(Frame {
        tree_oid: root_tree,
        path_len: 0,
        depth: 0,
        name_start: 0,
        name_len: 0,
    });

    while let Some(frame) = stack.pop() {
        if frame.depth > MAX_TREE_WALK_DEPTH {
            continue;
        }
        path_buf.truncate(frame.path_len);
        if frame.name_len > 0 {
            if !path_buf.is_empty() {
                path_buf.push(b'/');
            }
            path_buf.extend_from_slice(
                &name_arena[frame.name_start..frame.name_start + frame.name_len],
            );
        }

        if let Some(tree_idx) = oid_index.get(frame.tree_oid) {
            if from_head && let Some(r) = roles.as_deref_mut() {
                r[tree_idx as usize] = ObjectRole::HeadTree;
            }
            if !claim_min_rank(best_rank, tree_idx as usize, commit_rank) {
                continue;
            }
            let lpid = local_arena.intern(&path_buf);
            local_assigned.push((tree_idx, commit_rank, lpid));
        } else if walk_only_remaining || !visited_non_rem.insert(frame.tree_oid.into()) {
            continue;
        }

        let Ok(obj) = read.read_arc(frame.tree_oid) else {
            continue;
        };
        if obj.kind != ObjectKind::Tree {
            continue;
        }

        let base_len = path_buf.len();
        let name_mark = name_arena.len();
        let mut child_trees: Vec<Frame> = Vec::new();
        let mut data = obj.data.as_slice();

        while let Ok((entry, rest)) = rgit_kernel::tree::parse_entry(data, hash) {
            data = rest;
            if entry.mode == TreeMode::Tree {
                let should_enter = match oid_index.get(entry.oid) {
                    Some(c_idx) => best_rank[c_idx as usize].load(Ordering::Relaxed) > commit_rank,
                    None => !walk_only_remaining && !visited_non_rem.contains(&entry.oid.into()),
                };
                if should_enter {
                    let ns = name_arena.len();
                    name_arena.extend_from_slice(entry.name);
                    child_trees.push(Frame {
                        tree_oid: entry.oid,
                        path_len: base_len,
                        depth: frame.depth + 1,
                        name_start: ns,
                        name_len: entry.name.len(),
                    });
                }
            } else if entry.mode != TreeMode::Gitlink
                && let Some(idx) = oid_index.get(entry.oid)
            {
                if from_head
                    && let Some(r) = roles.as_deref_mut()
                    && matches!(
                        r[idx as usize],
                        ObjectRole::General | ObjectRole::RecentBlob
                    )
                {
                    r[idx as usize] = ObjectRole::HeadBlob;
                }
                if claim_min_rank(best_rank, idx as usize, commit_rank) {
                    path_buf.truncate(base_len);
                    if base_len > 0 {
                        path_buf.push(b'/');
                    }
                    path_buf.extend_from_slice(entry.name);
                    let lpid = local_arena.intern(&path_buf);
                    local_assigned.push((idx, commit_rank, lpid));
                }
            }
        }
        drop(obj);
        path_buf.truncate(base_len);
        if child_trees.is_empty() {
            name_arena.truncate(name_mark);
        } else {
            // Push in reverse so stack pop visits subtrees in exact forward canonical Git tree order.
            for child in child_trees.into_iter().rev() {
                stack.push(child);
            }
        }
    }
}

/// Incremental non-commit walk (used only when `remaining` has content objects without commits).
#[allow(clippy::too_many_arguments)]
fn walk_tree_incremental(
    read: &mut ReadSession<&ObjectDatabase>,
    hash: HashKind,
    root_tree: Oid,
    commit_rank: u32,
    oid_index: &OidFanout<'_>,
    best_rank: &[AtomicU32],
    unassigned_remaining: &mut usize,
    visited_trees: &mut OidSet,
    local_arena: &mut PathArena,
    local_assigned: &mut Vec<(u32, u32, u32)>,
) {
    struct Frame {
        tree_oid: Oid,
        path_len: usize,
        depth: usize,
        name_start: usize,
        name_len: usize,
    }
    let mut path_buf: Vec<u8> = Vec::with_capacity(256);
    let mut name_arena: Vec<u8> = Vec::with_capacity(512);
    let mut stack: Vec<Frame> = vec![Frame {
        tree_oid: root_tree,
        path_len: 0,
        depth: 0,
        name_start: 0,
        name_len: 0,
    }];
    while let Some(frame) = stack.pop() {
        if *unassigned_remaining == 0 {
            break;
        }
        if frame.depth > MAX_TREE_WALK_DEPTH {
            continue;
        }
        path_buf.truncate(frame.path_len);
        if frame.name_len > 0 {
            if !path_buf.is_empty() {
                path_buf.push(b'/');
            }
            path_buf.extend_from_slice(
                &name_arena[frame.name_start..frame.name_start + frame.name_len],
            );
        }
        if let Some(idx) = oid_index.get(frame.tree_oid) {
            let was_unassigned = best_rank[idx as usize].load(Ordering::Relaxed) == u32::MAX;
            if claim_min_rank(best_rank, idx as usize, commit_rank) {
                if was_unassigned {
                    *unassigned_remaining = unassigned_remaining.saturating_sub(1);
                }
                let lpid = local_arena.intern(&path_buf);
                local_assigned.push((idx, commit_rank, lpid));
            }
        }
        if !visited_trees.insert(frame.tree_oid.into()) {
            continue;
        }
        let Ok(obj) = read.read_arc(frame.tree_oid) else {
            continue;
        };
        if obj.kind != ObjectKind::Tree {
            continue;
        }
        let base_len = path_buf.len();
        let name_mark = name_arena.len();
        let mut child_trees = Vec::new();
        let mut data = obj.data.as_slice();
        while let Ok((entry, rest)) = rgit_kernel::tree::parse_entry(data, hash) {
            data = rest;
            if entry.mode == TreeMode::Tree {
                if !visited_trees.contains(&entry.oid.into()) {
                    let ns = name_arena.len();
                    name_arena.extend_from_slice(entry.name);
                    child_trees.push(Frame {
                        tree_oid: entry.oid,
                        path_len: base_len,
                        depth: frame.depth + 1,
                        name_start: ns,
                        name_len: entry.name.len(),
                    });
                }
            } else if let Some(idx) = oid_index.get(entry.oid) {
                let was_unassigned = best_rank[idx as usize].load(Ordering::Relaxed) == u32::MAX;
                if claim_min_rank(best_rank, idx as usize, commit_rank) {
                    if was_unassigned {
                        *unassigned_remaining = unassigned_remaining.saturating_sub(1);
                    }
                    path_buf.truncate(base_len);
                    if base_len > 0 {
                        path_buf.push(b'/');
                    }
                    path_buf.extend_from_slice(entry.name);
                    let lpid = local_arena.intern(&path_buf);
                    local_assigned.push((idx, commit_rank, lpid));
                }
            }
        }
        drop(obj);
        path_buf.truncate(base_len);
        if child_trees.is_empty() {
            name_arena.truncate(name_mark);
        } else {
            for child in child_trees.into_iter().rev() {
                stack.push(child);
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn diff_trees_history<D: std::borrow::Borrow<ObjectDatabase>>(
    read: &mut ReadSession<D>,
    hash: HashKind,
    t_new: Oid,
    t_old: Oid,
    walk_only_remaining: bool,
    oid_index: &OidFanout<'_>,
    edges: &mut Vec<(u32, u32)>,
    visited_pairs: &mut HashSet<(ObjectId, ObjectId), OidBuildHasher>,
    depth: usize,
) {
    if t_new == t_old
        || depth > MAX_DIFF_TREE_DEPTH
        || !visited_pairs.insert((t_new.into(), t_old.into()))
    {
        return;
    }
    if let (Some(ni), Some(oi)) = (oid_index.get(t_new), oid_index.get(t_old)) {
        edges.push((ni, oi));
        edges.push((oi, ni));
    }
    let (Ok(o_new), Ok(o_old)) = (read.read_arc(t_new), read.read_arc(t_old)) else {
        return;
    };
    if o_new.kind != ObjectKind::Tree || o_old.kind != ObjectKind::Tree {
        return;
    }

    let mut r1 = o_new.data.as_slice();
    let mut r2 = o_old.data.as_slice();
    let mut e1 = rgit_kernel::tree::parse_entry(r1, hash).ok();
    let mut e2 = rgit_kernel::tree::parse_entry(r2, hash).ok();
    let mut sub_pairs: Vec<(Oid, Oid)> = Vec::new();

    while let (Some((a, rest1)), Some((b, rest2))) = (e1, e2) {
        let a_dir = a.mode == TreeMode::Tree;
        let b_dir = b.mode == TreeMode::Tree;
        match cmp_tree_name(a.name, a_dir, b.name, b_dir) {
            std::cmp::Ordering::Equal => {
                if a.oid != b.oid {
                    if a_dir && b_dir {
                        if !walk_only_remaining
                            || (oid_index.contains(a.oid) && oid_index.contains(b.oid))
                        {
                            sub_pairs.push((a.oid, b.oid));
                        }
                    } else if !a_dir
                        && !b_dir
                        && let (Some(ni), Some(oi)) = (oid_index.get(a.oid), oid_index.get(b.oid))
                    {
                        edges.push((ni, oi));
                        edges.push((oi, ni));
                    }
                }
                r1 = rest1;
                r2 = rest2;
                e1 = rgit_kernel::tree::parse_entry(r1, hash).ok();
                e2 = rgit_kernel::tree::parse_entry(r2, hash).ok();
            }
            std::cmp::Ordering::Less => {
                r1 = rest1;
                e1 = rgit_kernel::tree::parse_entry(r1, hash).ok();
            }
            std::cmp::Ordering::Greater => {
                r2 = rest2;
                e2 = rgit_kernel::tree::parse_entry(r2, hash).ok();
            }
        }
    }
    drop(o_new);
    drop(o_old);
    for (s1, s2) in sub_pairs {
        diff_trees_history(
            read,
            hash,
            s1,
            s2,
            walk_only_remaining,
            oid_index,
            edges,
            visited_pairs,
            depth + 1,
        );
    }
}

#[inline]
fn cmp_tree_name(a: &[u8], a_dir: bool, b: &[u8], b_dir: bool) -> std::cmp::Ordering {
    let m = a.len().min(b.len());
    match a[..m].cmp(&b[..m]) {
        std::cmp::Ordering::Equal => {
            let ca = if a.len() > m {
                a[m]
            } else if a_dir {
                b'/'
            } else {
                0
            };
            let cb = if b.len() > m {
                b[m]
            } else if b_dir {
                b'/'
            } else {
                0
            };
            ca.cmp(&cb)
        }
        ord => ord,
    }
}

fn is_already_compressed_ext(path: &[u8]) -> bool {
    let fname = match path.iter().rposition(|&b| b == b'/') {
        Some(idx) => &path[idx + 1..],
        None => path,
    };
    let Some(dot) = fname.iter().rposition(|&b| b == b'.') else {
        return false;
    };
    let ext = &fname[dot + 1..];
    ext.eq_ignore_ascii_case(b"png")
        || ext.eq_ignore_ascii_case(b"jpg")
        || ext.eq_ignore_ascii_case(b"jpeg")
        || ext.eq_ignore_ascii_case(b"gif")
        || ext.eq_ignore_ascii_case(b"webp")
        || ext.eq_ignore_ascii_case(b"mp4")
        || ext.eq_ignore_ascii_case(b"mov")
        || ext.eq_ignore_ascii_case(b"webm")
        || ext.eq_ignore_ascii_case(b"woff2")
        || ext.eq_ignore_ascii_case(b"zip")
        || ext.eq_ignore_ascii_case(b"gz")
        || ext.eq_ignore_ascii_case(b"tgz")
        || ext.eq_ignore_ascii_case(b"br")
        || ext.eq_ignore_ascii_case(b"zst")
        || ext.eq_ignore_ascii_case(b"avif")
        || ext.eq_ignore_ascii_case(b"heic")
        || ext.eq_ignore_ascii_case(b"mp3")
        || ext.eq_ignore_ascii_case(b"ogg")
        || ext.eq_ignore_ascii_case(b"m4a")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn path_arena_interns_dedups_and_respects_memory_cap() {
        let mut arena = PathArena::new(64);
        let id0 = arena.intern(b"");
        assert_eq!(id0, 0);
        let a = arena.intern(b"src/lib.rs");
        let b = arena.intern(b"src/main.rs");
        let a2 = arena.intern(b"src/lib.rs");
        assert_eq!(a, a2);
        assert_ne!(a, b);
        assert_eq!(arena.get(a), b"src/lib.rs");
        assert_eq!(arena.get(b), b"src/main.rs");

        // Cap exceeded returns empty path ID 0 gracefully without panicking.
        let huge = arena.intern(&[b'x'; 128]);
        assert_eq!(huge, 0);

        arena.finish_interning();
        assert_eq!(arena.get(a), b"src/lib.rs");
        assert_eq!(arena.get(b), b"src/main.rs");
    }

    #[test]
    fn oid_fanout_matches_linear_lookup_for_sha1_and_sha256() -> Result<(), Error> {
        for hash in [HashKind::Sha1, HashKind::Sha256] {
            let mut oids = Vec::new();
            for i in 0u32..512 {
                let mut raw = [0u8; 32];
                raw[0] = (i & 0xFF) as u8;
                raw[1] = ((i >> 8) & 0xFF) as u8;
                raw[4..8].copy_from_slice(&i.to_be_bytes());
                oids.push(
                    Oid::from_bytes(hash, &raw[..hash.byte_len()])
                        .map_err(crate::store::Error::from)?,
                );
            }
            oids.sort();
            let fanout = OidFanout::new(&oids);
            for (idx, &oid) in oids.iter().enumerate() {
                assert_eq!(fanout.get(oid), Some(idx as u32));
            }
            let absent = Oid::from_bytes(hash, &[0xFF; 32][..hash.byte_len()])
                .map_err(crate::store::Error::from)?;
            assert_eq!(fanout.get(absent), None);
        }
        Ok(())
    }

    #[test]
    fn payload_store_spills_reads_back_and_cleans_up() -> Result<(), Error> {
        let dir = tempfile::tempdir()?;
        let anchor = Anchor::open(dir.path(), crate::fsx::Root::GitDir)?;
        {
            let mut store = PayloadStore::with_threshold(&anchor, 16);
            let off1 = store.append(b"hello-world-")?;
            assert!(!store.spilled);
            let off2 = store.append(b"spilled-payload-bytes!")?;
            assert!(store.spilled);
            store.finish_writes()?;

            let mut buf = Vec::new();
            store.read_into(off2, 22, &mut buf)?;
            assert_eq!(buf, b"spilled-payload-bytes!");
            store.read_into(off1, 12, &mut buf)?;
            assert_eq!(buf, b"hello-world-");
        }
        assert!(
            anchor.lstat(PLAN_SPILL_FILE)?.is_none(),
            "plan.tmp must be unlinked on Drop"
        );
        Ok(())
    }

    fn git_fast_import(root: &std::path::Path, hash: &str, stream: &str) -> Result<(), Error> {
        use std::io::Write as _;
        use std::process::{Command, Stdio};

        let init = Command::new("git")
            .current_dir(root)
            .args(["init", "-q", "-b", "main", "--object-format", hash])
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", root.join("no-global-config"))
            .output()?;
        assert!(init.status.success(), "{init:?}");

        let mut child = Command::new("git")
            .current_dir(root)
            .args(["fast-import", "--quiet"])
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", root.join("no-global-config"))
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()?;
        if let Some(mut stdin) = child.stdin.take() {
            stdin.write_all(stream.as_bytes())?;
        }
        let out = child.wait_with_output()?;
        assert!(
            out.status.success(),
            "fast-import failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        Ok(())
    }

    fn build_recent_and_cross_path_stream() -> String {
        let mut s = String::new();
        let base_body: String = (0..180)
            .map(|line| format!("shared-payload-line-{line:04}-abcdefghijklmno\n"))
            .collect();
        for c in 0..44usize {
            s.push_str(&format!(
                "commit refs/heads/main\ncommitter T <t@example.org> {} +0000\ndata 5\nc{c:04}\n",
                1_700_000_000 + c * 60
            ));
            // Modify a tracked file across all 44 commits so HEAD~1..HEAD~31 are RecentBlob
            // and HEAD~32..HEAD~43 are General.
            let body = format!("{base_body}revision={c:04}\n");
            s.push_str(&format!(
                "M 100644 inline src/app.rs\ndata {}\n{body}\n",
                body.len()
            ));
            // On commit 0, also write two distinct paths with nearly identical large blobs
            // to guarantee Stage 4 cross-path edge acceptance.
            if c == 0 {
                let copy_a = format!("{base_body}copy-variant-alpha\n");
                let copy_b = format!("{base_body}copy-variant-beta\n");
                s.push_str(&format!(
                    "M 100644 inline assets/original.dat\ndata {}\n{copy_a}\n",
                    copy_a.len()
                ));
                s.push_str(&format!(
                    "M 100644 inline mirror/cloned.dat\ndata {}\n{copy_b}\n",
                    copy_b.len()
                ));
            }
        }
        s
    }

    #[test]
    fn planned_pack_telemetry_enforces_head_recent32_spill_and_stage4_cap() -> Result<(), Error> {
        let stream = build_recent_and_cross_path_stream();
        for (hash_name, hash_kind) in [("sha1", HashKind::Sha1), ("sha256", HashKind::Sha256)] {
            let dir = tempfile::tempdir()?;
            git_fast_import(dir.path(), hash_name, &stream)?;
            let repo = crate::Repository::discover(dir.path())?;
            let common = repo.common_anchor()?;
            let db = ObjectDatabase::open(&common, hash_kind)?;
            let mut read = ReadSession::new(&db);
            let inv = read.pack_inventory(false)?;
            let selected: BTreeSet<Oid> =
                inv.values().flat_map(|rows| rows.keys().copied()).collect();
            let remaining: Vec<Oid> = selected.iter().copied().collect();
            let head_oid = repo.inner.head_id()?;

            let staging_dir = tempfile::tempdir()?;
            let staging = Anchor::open(staging_dir.path(), crate::fsx::Root::GitDir)?;

            // Force spill via low threshold and verify telemetry invariants.
            let cfg = PlannerConfig {
                max_depth: DEFAULT_MAX_DEPTH,
                threads: 2,
                memory_limit_bytes: 32 * 1024 * 1024,
                window_memory_bytes: None,
                spill_threshold_override: Some(1024),
            };
            {
                let planned = PlannedPack::build(
                    &mut read,
                    &staging,
                    hash_kind,
                    &selected,
                    remaining.clone(),
                    head_oid,
                    &[],
                    cfg,
                )?;
                let t = planned.telemetry;
                assert!(t.spilled, "{hash_name}: expected plan.tmp spill");
                assert_eq!(t.max_head_tree_depth, 0, "{hash_name}: HEAD tree depth > 0");
                assert!(
                    t.max_head_blob_depth <= 1,
                    "{hash_name}: HEAD blob depth > 1"
                );
                assert!(
                    t.max_recent_blob_depth <= 2,
                    "{hash_name}: RecentBlob depth > 2"
                );
                assert!(
                    t.recent_blob_count >= 25,
                    "{hash_name}: expected >=25 HEAD~32 recent blobs, got {}",
                    t.recent_blob_count
                );
                assert!(t.max_depth_observed <= DEFAULT_MAX_DEPTH);
                assert!(
                    t.stage4_accepted_edges >= 1,
                    "{hash_name}: expected >=1 cross-path accepted edge"
                );
                assert!(!t.stage4_budget_capped);
            }
            assert!(
                staging.lstat(PLAN_SPILL_FILE)?.is_none(),
                "{hash_name}: plan.tmp leaked after PlannedPack::drop"
            );
        }
        Ok(())
    }

    #[test]
    fn planner_budgets_honor_above_default_and_unlimited() {
        let low = PlannerBudgets::compute(
            PlannerConfig {
                memory_limit_bytes: 32 * 1024 * 1024,
                ..PlannerConfig::default()
            },
            4,
        );
        let default = PlannerBudgets::compute(PlannerConfig::default(), 8);
        assert_eq!(default.path_arena_max_bytes, 512 * 1024 * 1024);
        assert_eq!(default.group_lru_bytes, 16 * 1024 * 1024);
        assert_eq!(default.stage4_budget_bytes, 256 * 1024 * 1024);
        assert_eq!(default.max_stage4_roots_per_kind, 250_000);
        assert_eq!(default.payload_spill_threshold, 64 * 1024 * 1024);
        assert_eq!(default.shared_window_bytes, 128 * 1024 * 1024);
        assert_eq!(default.main_walk_delta_cache_bytes, 64 * 1024 * 1024);
        assert!(low.stage4_budget_bytes < default.stage4_budget_bytes);

        let large = PlannerBudgets::compute(
            PlannerConfig {
                memory_limit_bytes: 8 * 1024 * 1024 * 1024,
                ..PlannerConfig::default()
            },
            8,
        );
        assert!(large.path_arena_max_bytes > default.path_arena_max_bytes);
        assert!(large.group_lru_bytes > default.group_lru_bytes);
        assert!(large.stage4_budget_bytes > default.stage4_budget_bytes);
        assert!(large.max_stage4_roots_per_kind > default.max_stage4_roots_per_kind);
        assert!(large.payload_spill_threshold > default.payload_spill_threshold);
        assert!(large.shared_window_bytes > default.shared_window_bytes);
        assert!(large.worker_delta_cache_bytes > default.worker_delta_cache_bytes);
        assert!(large.main_walk_delta_cache_bytes > default.main_walk_delta_cache_bytes);

        let unlimited = PlannerBudgets::compute(
            PlannerConfig {
                memory_limit_bytes: usize::MAX,
                ..PlannerConfig::default()
            },
            8,
        );
        assert_eq!(unlimited.path_arena_max_bytes, usize::MAX);
        assert_eq!(unlimited.stage4_budget_bytes, usize::MAX);
        assert_eq!(unlimited.max_stage4_roots_per_kind, usize::MAX);
        assert_eq!(unlimited.payload_spill_threshold, usize::MAX);
        assert!(unlimited.shared_window_bytes > large.shared_window_bytes);

        // Explicit `pack.windowMemory` still constrains Stage-4 & group LRU when unlimited.
        let unlimited_with_wm = PlannerBudgets::compute(
            PlannerConfig {
                memory_limit_bytes: usize::MAX,
                window_memory_bytes: Some(32 * 1024 * 1024),
                ..PlannerConfig::default()
            },
            8,
        );
        assert_eq!(unlimited_with_wm.stage4_budget_bytes, 32 * 1024 * 1024);
        assert_eq!(unlimited_with_wm.group_lru_bytes, 32 * 1024 * 1024);
        assert!(unlimited_with_wm.max_stage4_roots_per_kind < usize::MAX);
        assert_eq!(unlimited_with_wm.payload_spill_threshold, usize::MAX);
    }

    #[test]
    fn emit_split_promotes_boundary_crossing_deltas_to_depth_zero() -> Result<(), Error> {
        let dir = tempfile::tempdir()?;
        let repo = crate::write::init(dir.path(), &crate::write::InitOptions::default())?;

        // Build 12 revisions of one blob sharing a 64 KiB incompressible prefix plus
        // a unique 12 KiB incompressible tail per revision so the planned delta chain
        // is ~210 KiB compressed and MUST cross a 96 KiB split-pack boundary.
        let mut rng = 0x243f_6a88_85a3_08d3u64;
        let mut next_byte = || -> u8 {
            rng ^= rng << 13;
            rng ^= rng >> 7;
            rng ^= rng << 17;
            (rng & 0xFF) as u8
        };
        let mut shared_prefix = vec![0u8; 64 * 1024];
        for b in &mut shared_prefix {
            *b = next_byte();
        }
        let mut selected = BTreeSet::new();
        let mut tip = None;
        let sig = crate::write::Signature {
            name: b"Split".to_vec(),
            email: b"split@example.invalid".to_vec(),
            seconds: 1_700_000_000,
            offset_minutes: 0,
        };
        for rev in 0..12usize {
            let mut body = shared_prefix.clone();
            body.reserve(12 * 1024);
            for _ in 0..(12 * 1024) {
                body.push(next_byte());
            }
            let blob = repo.write_blob(&body)?;
            selected.insert(blob.oid());
            let row = format!("100644 blob {blob}\tdata.bin\n");
            let tree = repo.mktree(row.as_bytes(), false, false)?;
            selected.insert(tree.oid());
            let req = crate::write::CommitRequest {
                message: format!("rev {rev}\n").into_bytes(),
                author: sig.clone(),
                committer: sig.clone(),
                allow_empty: false,
            };
            let commit = repo.commit_tree(tree, tip.as_slice(), &req)?;
            selected.insert(commit.oid());
            tip = Some(commit);
        }
        let head = tip.ok_or_else(|| std::io::Error::other("missing tip"))?;
        repo.update_ref(&crate::write::RefUpdate {
            name: b"refs/heads/main".to_vec(),
            new: head,
            expected: crate::write::RefExpectation::MustNotExist,
            log: None,
        })?;

        let common = repo.common_anchor()?;
        let db = ObjectDatabase::open(&common, HashKind::Sha1)?;
        let mut read = ReadSession::new(&db);
        let remaining: Vec<Oid> = selected.iter().copied().collect();
        let staging_dir = tempfile::tempdir()?;
        let staging = Anchor::open(staging_dir.path(), crate::fsx::Root::GitDir)?;

        let mut planned = PlannedPack::build(
            &mut read,
            &staging,
            HashKind::Sha1,
            &selected,
            remaining,
            Some(head.oid()),
            &[],
            PlannerConfig::default(),
        )?;

        let planned_deltas = planned
            .slots
            .iter()
            .filter(|s| s.parent_idx != NO_PARENT)
            .count();
        assert!(
            planned_deltas >= 8,
            "fixture must plan a multi-revision delta chain (got {planned_deltas})"
        );

        let mut oid_to_gi = std::collections::BTreeMap::new();
        for (gi, &oid) in planned.remaining.iter().enumerate() {
            oid_to_gi.insert(oid, gi);
        }
        let planned_parents: Vec<u32> = planned.slots.iter().map(|s| s.parent_idx).collect();

        struct PackRec {
            pack_seq: usize,
            offset: u64,
            type_code: u8,
        }
        let emitted: std::cell::RefCell<HashMap<usize, PackRec, OidBuildHasher>> =
            std::cell::RefCell::new(HashMap::with_hasher(OidBuildHasher));
        let mut pack_count = 0usize;

        planned.emit_split(
            &mut read,
            HashKind::Sha1,
            96 * 1024,
            || {
                let seq = pack_count;
                pack_count += 1;
                Ok((seq, 12u64))
            },
            |state, oid, header, payload| {
                let start = state.1;
                let type_code = (header[0] >> 4) & 0x7;
                let gi = oid_to_gi[&oid];
                emitted.borrow_mut().insert(
                    gi,
                    PackRec {
                        pack_seq: state.0,
                        offset: start,
                        type_code,
                    },
                );
                state.1 = start + (header.len() + payload.len()) as u64;
                Ok(start)
            },
            |state, oid, header, payload_len, stream_payload| {
                let start = state.1;
                let type_code = (header[0] >> 4) & 0x7;
                let gi = oid_to_gi[&oid];
                let mut sink = Vec::new();
                stream_payload(&mut sink)?;
                assert_eq!(sink.len() as u64, payload_len);
                emitted.borrow_mut().insert(
                    gi,
                    PackRec {
                        pack_seq: state.0,
                        offset: start,
                        type_code,
                    },
                );
                state.1 = start + header.len() as u64 + payload_len;
                Ok(start)
            },
            |_| Ok(()),
        )?;
        let emitted = emitted.into_inner();

        assert!(
            pack_count >= 3,
            "expected >=3 split packs, got {pack_count}"
        );
        assert_eq!(emitted.len(), planned_parents.len());

        let mut in_pack_deltas = 0usize;
        let mut promoted_boundary_deltas = 0usize;
        for (gi, &parent) in planned_parents.iter().enumerate() {
            if parent == NO_PARENT {
                continue;
            }
            let child_rec = &emitted[&gi];
            let base_rec = &emitted[&(parent as usize)];
            if child_rec.pack_seq == base_rec.pack_seq {
                assert_eq!(
                    child_rec.type_code, 6,
                    "same-pack planned delta should emit OBJ_OFS_DELTA"
                );
                assert!(child_rec.offset > base_rec.offset);
                in_pack_deltas += 1;
            } else {
                assert_ne!(
                    child_rec.type_code, 6,
                    "cross-pack planned delta MUST be promoted from OBJ_OFS_DELTA to full base"
                );
                assert_ne!(child_rec.type_code, 7);
                promoted_boundary_deltas += 1;
            }
        }
        assert!(
            in_pack_deltas >= 1,
            "expected >=1 in-pack OFS_DELTA inside split packs"
        );
        assert!(
            promoted_boundary_deltas >= 1,
            "expected >=1 boundary-crossing delta promoted to depth-0 full base"
        );
        Ok(())
    }

    #[test]
    fn stage4_depth_cap_ancestor_fallback_preserves_head_and_recent_blob_density_and_determinism()
    -> Result<(), Error> {
        let dir = tempfile::tempdir()?;
        let repo = crate::write::init(dir.path(), &crate::write::InitOptions::default())?;

        // Build 80 near-identical 4 KiB blobs in HEAD (all `ObjectRole::HeadBlob`, max_depth=1)
        // plus 40 near-identical blobs touched in HEAD~1 (`ObjectRole::RecentBlob`, max_depth=2),
        // all on distinct paths so every blob enters Stage 4 as a cross-path singleton.
        let mut rng: u64 = 913;
        let mut next_u64 = || {
            rng = rng.wrapping_add(0x9e37_79b9_7f4a_7c15);
            let mut z = rng;
            z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
            z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
            z ^ (z >> 31)
        };
        let mut base_bytes: Vec<u8> = (0..512).flat_map(|_| next_u64().to_le_bytes()).collect();
        let mut selected = BTreeSet::new();
        let sig = crate::write::Signature {
            name: b"Stage4 Fallback".to_vec(),
            email: b"stage4@example.invalid".to_vec(),
            seconds: 1_700_000_000,
            offset_minutes: 0,
        };

        // Commit 1 (HEAD~1): 40 recent blobs later modified in HEAD.
        let mut tree1_rows = String::new();
        for i in 0..40u32 {
            base_bytes[1900..1904].copy_from_slice(&(10_000 + i).to_le_bytes());
            let blob = repo.write_blob(&base_bytes)?;
            selected.insert(blob.oid());
            tree1_rows.push_str(&format!("100644 blob {blob}\trecent-{i:04}.bin\n"));
        }
        let tree1 = repo.mktree(tree1_rows.as_bytes(), false, false)?;
        selected.insert(tree1.oid());
        let c1 = repo.commit_tree(
            tree1,
            &[],
            &crate::write::CommitRequest {
                message: b"recent cluster\n".to_vec(),
                author: sig.clone(),
                committer: sig.clone(),
                allow_empty: false,
            },
        )?;
        selected.insert(c1.oid());

        // Commit 2 (HEAD): 80 HEAD blobs with distinct non-versioned paths.
        let mut tree2_rows = String::new();
        for i in 0..80u32 {
            base_bytes[1900..1904].copy_from_slice(&i.to_le_bytes());
            let blob = repo.write_blob(&base_bytes)?;
            selected.insert(blob.oid());
            tree2_rows.push_str(&format!("100644 blob {blob}\thead-{i:04}.bin\n"));
        }
        let tree2 = repo.mktree(tree2_rows.as_bytes(), false, false)?;
        selected.insert(tree2.oid());
        let c2 = repo.commit_tree(
            tree2,
            &[c1],
            &crate::write::CommitRequest {
                message: b"head cluster\n".to_vec(),
                author: sig.clone(),
                committer: sig,
                allow_empty: false,
            },
        )?;
        selected.insert(c2.oid());
        repo.update_ref(&crate::write::RefUpdate {
            name: b"refs/heads/main".to_vec(),
            new: c2,
            expected: crate::write::RefExpectation::MustNotExist,
            log: None,
        })?;

        let common = repo.common_anchor()?;
        let db = ObjectDatabase::open(&common, HashKind::Sha1)?;
        let remaining: Vec<Oid> = selected.iter().copied().collect();

        let build_with_threads =
            |threads: usize| -> Result<(Vec<u32>, Vec<u32>, PlanTelemetry), Error> {
                let mut read = ReadSession::new(&db);
                let staging_dir = tempfile::tempdir()?;
                let staging = Anchor::open(staging_dir.path(), crate::fsx::Root::GitDir)?;
                let planned = PlannedPack::build(
                    &mut read,
                    &staging,
                    HashKind::Sha1,
                    &selected,
                    remaining.clone(),
                    Some(c2.oid()),
                    &[c2.oid()],
                    PlannerConfig {
                        threads,
                        ..PlannerConfig::default()
                    },
                )?;
                let parents: Vec<u32> = planned.slots.iter().map(|s| s.parent_idx).collect();
                Ok((parents, planned.emit_order, planned.telemetry))
            };

        let (p1, o1, t1) = build_with_threads(1)?;
        let (p4, o4, t4) = build_with_threads(4)?;
        assert_eq!(
            p1, p4,
            "Stage-4 fallback parent forest must be thread-invariant"
        );
        assert_eq!(
            o1, o4,
            "Stage-4 fallback emission order must be thread-invariant"
        );
        assert!(
            t1.max_head_blob_depth <= 1,
            "HeadBlob depth cap violated: {t1:?}"
        );
        assert!(
            t1.max_recent_blob_depth <= 2,
            "RecentBlob depth cap violated: {t1:?}"
        );
        assert_eq!(t1.stage4_accepted_edges, t4.stage4_accepted_edges);
        // Out of 120 near-identical blobs (80 HEAD + 40 recent), at least 115 must delta-encode
        // onto depth-0 bases despite every HEAD blob having `max_depth = 1`.
        let blob_deltas = p1.iter().filter(|&&p| p != NO_PARENT).count();
        assert!(
            blob_deltas >= 115,
            "expected >=115 deltas across 120 near-identical Head+Recent blobs, got {blob_deltas} ({t1:?})"
        );
        Ok(())
    }

    #[test]
    fn non_full_commit_path_discovers_non_head_ref_beyond_4096_head_commits() -> Result<(), Error> {
        // Construct a repo where `HEAD` (`refs/heads/main`) has 4,200 first-parent commits
        // (exceeding the legacy 4,096 cap) and a separate branch `refs/remotes/upstream/main`
        // (with OLDER timestamps than HEAD!) holds 12 revisions of `logs/session.tm.jsonl`
        // AND 12 revisions of `other/decoy.json` whose blobs sit in `remaining` WITHOUT their
        // commits (and also mixed with 1 commit on `HEAD`).
        //
        // Falsifiability: we assert DIRECTLY on `planned.path_ids` that every upstream blob
        // receives a non-zero `path_id` (`!= 0`) and that the two paths receive DISTINCT
        // non-zero `path_id`s (impossible if `discover_selected_commits_bounded` were skipped!).
        let mut stream = String::new();
        stream.push_str(
            "commit refs/heads/main\nmark :1\ncommitter Dev <d@example.org> 1700000000 +0000\ndata 4\ninit\nM 100644 inline root.txt\ndata 5\nroot\n",
        );
        for c in 0..4_200usize {
            stream.push_str(&format!(
                "commit refs/heads/main\ncommitter Dev <d@example.org> {} +0000\ndata 5\nh{c:04}\n",
                1_700_000_001 + c
            ));
        }
        let log_base: String = (0..120)
            .map(|i| format!("{{\"seq\":{i:04},\"payload\":\"upstream-branch-json-line\"}}\n"))
            .collect();
        let decoy_base: String = (0..115)
            .map(|i| format!("DECOY_REC[{i:04}]::unrelated_content_block_data\n"))
            .collect();
        for rev in 0..12usize {
            stream.push_str(&format!(
                "commit refs/remotes/upstream/main\ncommitter Up <u@example.org> {} +0000\ndata 5\nu{rev:04}\n{}",
                1_699_000_000 + rev * 10,
                if rev == 0 { "from :1\n" } else { "" },
            ));
            let log_body = format!("{log_base}{{\"rev\":{rev}}}\n");
            let decoy_body = format!("{decoy_base}decoy_rev={rev}\n");
            stream.push_str(&format!(
                "M 100644 inline logs/session.tm.jsonl\ndata {}\n{log_body}\nM 100644 inline other/decoy.json\ndata {}\n{decoy_body}\n",
                log_body.len(),
                decoy_body.len()
            ));
        }

        let dir = tempfile::tempdir()?;
        git_fast_import(dir.path(), "sha1", &stream)?;
        let repo = crate::Repository::discover(dir.path())?;
        let common = repo.common_anchor()?;
        let db = ObjectDatabase::open(&common, HashKind::Sha1)?;
        let mut read = ReadSession::new(&db);
        let inv = read.pack_inventory(false)?;
        let selected: BTreeSet<Oid> = inv.values().flat_map(|r| r.keys().copied()).collect();
        let head_oid = repo.inner.head_id()?;
        let mut ref_tips: Vec<Oid> = repo
            .inner
            .reference_names_and_ids()?
            .into_iter()
            .map(|r| r.oid)
            .collect();
        ref_tips.sort_unstable();
        ref_tips.dedup();
        assert!(
            ref_tips.len() >= 2,
            "expected both main and upstream/main refs"
        );

        let mut log_oids = BTreeSet::new();
        let mut decoy_oids = BTreeSet::new();
        for &oid in &selected {
            if let Ok(obj) = read.read_arc(oid)
                && obj.kind == ObjectKind::Blob
                && obj.data.len() > 2048
            {
                if obj.data.starts_with(b"{\"seq\":") {
                    log_oids.insert(oid);
                } else if obj.data.starts_with(b"DECOY_REC") {
                    decoy_oids.insert(oid);
                }
            }
        }
        assert_eq!(log_oids.len(), 12);
        assert_eq!(decoy_oids.len(), 12);
        let mut upstream_blobs: Vec<Oid> =
            log_oids.iter().chain(decoy_oids.iter()).copied().collect();
        upstream_blobs.sort_unstable();

        let staging_dir = tempfile::tempdir()?;
        let staging = Anchor::open(staging_dir.path(), crate::fsx::Root::GitDir)?;

        let assert_paths_assigned = |planned: &PlannedPack<'_>, label: &str| {
            let mut log_pids = BTreeSet::new();
            let mut decoy_pids = BTreeSet::new();
            for (i, oid) in planned.remaining.iter().enumerate() {
                if log_oids.contains(oid) {
                    assert_ne!(
                        planned.path_ids[i], 0,
                        "{label}: log blob {oid:?} was left unassigned (path_id == 0)!"
                    );
                    log_pids.insert(planned.path_ids[i]);
                } else if decoy_oids.contains(oid) {
                    assert_ne!(
                        planned.path_ids[i], 0,
                        "{label}: decoy blob {oid:?} was left unassigned (path_id == 0)!"
                    );
                    decoy_pids.insert(planned.path_ids[i]);
                }
            }
            assert_eq!(
                log_pids.len(),
                1,
                "{label}: all 12 log blobs must share 1 non-zero path_id"
            );
            assert_eq!(
                decoy_pids.len(),
                1,
                "{label}: all 12 decoy blobs must share 1 non-zero path_id"
            );
            assert_ne!(
                log_pids, decoy_pids,
                "{label}: logs/session.tm.jsonl and other/decoy.json must get DISTINCT path_ids"
            );
        };

        // Case 1: `!has_rem_commits` (only the 24 upstream blobs in `remaining`).
        let planned_blobs = PlannedPack::build(
            &mut read,
            &staging,
            HashKind::Sha1,
            &selected,
            upstream_blobs.clone(),
            head_oid,
            &ref_tips,
            PlannerConfig::default(),
        )?;
        assert_paths_assigned(&planned_blobs, "non-commit");
        let deltas_1 = planned_blobs
            .slots
            .iter()
            .filter(|s| s.parent_idx != NO_PARENT)
            .count();
        assert_eq!(
            deltas_1, 22,
            "expected 11 + 11 deltas across both upstream paths even past 4,200 HEAD commits"
        );
        drop(planned_blobs);

        // Case 2: mixed partial-reuse (`HEAD` commit in `remaining` alongside the 24 upstream blobs).
        let mut mixed = upstream_blobs;
        if let Some(head) = head_oid {
            mixed.push(head);
            mixed.sort_unstable();
        }
        let planned_mixed = PlannedPack::build(
            &mut read,
            &staging,
            HashKind::Sha1,
            &selected,
            mixed,
            head_oid,
            &ref_tips,
            PlannerConfig::default(),
        )?;
        assert_paths_assigned(&planned_mixed, "mixed");
        let deltas_2 = planned_mixed
            .slots
            .iter()
            .filter(|s| s.parent_idx != NO_PARENT)
            .count();
        assert_eq!(
            deltas_2, 22,
            "mixed partial-reuse must assign exact distinct paths and deltify all 22 upstream revisions"
        );
        Ok(())
    }

    fn git_ok(root: &std::path::Path, args: &[&str]) -> Result<Vec<u8>, Error> {
        let out = std::process::Command::new("git")
            .current_dir(root)
            .args(args)
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", root.join("no-global-config"))
            .output()?;
        assert!(
            out.status.success(),
            "git {args:?} failed:\nstdout: {}\nstderr: {}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        Ok(out.stdout)
    }

    /// Stream-compress `size` repeating bytes of `fill` in 64 KiB chunks.
    fn compress_repeating_blob(
        hash: HashKind,
        fill: u8,
        size: usize,
    ) -> Result<(Oid, Vec<u8>), Error> {
        let mut deflater = zlib_rs::Deflate::new(1, true, 15);
        let mut comp = Vec::with_capacity(64 * 1024);
        let mut out_chunk = [0u8; 64 * 1024];
        let in_chunk = [fill; 64 * 1024];
        let mut checksum = crate::store::loose::Checksum::new(hash);
        let hdr = rgit_kernel::oid::ObjectHeader {
            kind: ObjectKind::Blob,
            size,
        }
        .encode()
        .map_err(crate::store::Error::from)?;
        checksum.update(&hdr);

        let mut remaining = size;
        while remaining > 0 {
            let n = remaining.min(in_chunk.len());
            let mut slice = &in_chunk[..n];
            checksum.update(slice);
            while !slice.is_empty() {
                let bi = deflater.total_in();
                let bo = deflater.total_out();
                let _ = deflater.compress(slice, &mut out_chunk, zlib_rs::DeflateFlush::NoFlush);
                let consumed = (deflater.total_in() - bi) as usize;
                let produced = (deflater.total_out() - bo) as usize;
                comp.extend_from_slice(&out_chunk[..produced]);
                slice = &slice[consumed..];
            }
            remaining -= n;
        }
        loop {
            let bo = deflater.total_out();
            let status = deflater.compress(&[], &mut out_chunk, zlib_rs::DeflateFlush::Finish);
            let produced = (deflater.total_out() - bo) as usize;
            comp.extend_from_slice(&out_chunk[..produced]);
            if matches!(status, Ok(zlib_rs::Status::StreamEnd)) {
                break;
            }
        }
        let oid = checksum.finish()?;
        Ok((oid, comp))
    }

    fn tree_entry_bytes(mode: &str, name: &str, oid: Oid) -> Vec<u8> {
        let mut out = Vec::new();
        out.extend_from_slice(mode.as_bytes());
        out.push(b' ');
        out.extend_from_slice(name.as_bytes());
        out.push(0);
        out.extend_from_slice(oid.as_bytes());
        out
    }

    fn new_in_memory_pack_writer() -> PackWriter<Vec<u8>> {
        let mut header = Vec::with_capacity(64 * 1024);
        header.extend_from_slice(b"PACK");
        header.extend_from_slice(&2u32.to_be_bytes());
        header.extend_from_slice(&0u32.to_be_bytes());
        PackWriter::new(header, super::super::MAX_STREAM_PACK)
    }

    fn finish_in_memory_pack(
        writer: PackWriter<Vec<u8>>,
        hash: HashKind,
    ) -> Result<(Vec<u8>, Oid, Vec<u8>), Error> {
        let (mut pack_bytes, _, entries) = writer.finish()?;
        let count = u32::try_from(entries.len())
            .map_err(|_| crate::store::Error::Limit("pack object count"))?;
        pack_bytes[8..12].copy_from_slice(&count.to_be_bytes());
        let pack_hash = crate::store::loose::checksum(hash, pack_bytes.as_slice())?;
        pack_bytes.extend_from_slice(pack_hash.as_bytes());
        let index_bytes = super::super::transfer::encode_index(pack_hash, &entries)?;
        Ok((pack_bytes, pack_hash, index_bytes))
    }

    fn build_large_blob_repo(
        root: &std::path::Path,
        hash: HashKind,
        sizes: &[(u8, usize, &str)],
    ) -> Result<(Vec<Oid>, Oid), Error> {
        let hash_name = match hash {
            HashKind::Sha1 => "sha1",
            HashKind::Sha256 => "sha256",
        };
        git_ok(
            root,
            &["init", "-q", "-b", "main", "--object-format", hash_name],
        )?;

        let mut writer = new_in_memory_pack_writer();
        let mut emitted_bases = std::collections::BTreeMap::new();
        let mut large_oids = Vec::new();
        let mut prev_commit: Option<Oid> = None;

        // Small shared README so normal commits/trees/blobs also participate in planning.
        let readme = b"large-blob streaming fixture\n";
        let readme_oid = crate::store::loose::object_id(hash, ObjectKind::Blob, readme)?;
        let (off, crc, _) = writer.emit_base(&Object {
            kind: ObjectKind::Blob,
            data: readme.to_vec(),
        })?;
        emitted_bases.insert(readme_oid, (off, crc));

        for (i, &(fill, size, name)) in sizes.iter().enumerate() {
            let (blob_oid, zbytes) = compress_repeating_blob(hash, fill, size)?;
            writer.emit_precompressed(blob_oid, ObjectKind::Blob, size, None, &zbytes)?;
            large_oids.push(blob_oid);

            // Sort tree entries in Git canonical order ("README.md" < "a..." < "z...").
            let mut entries = vec![
                (
                    "README.md",
                    tree_entry_bytes("100644", "README.md", readme_oid),
                ),
                (name, tree_entry_bytes("100644", name, blob_oid)),
            ];
            entries.sort_by(|a, b| a.0.as_bytes().cmp(b.0.as_bytes()));
            let mut tree_data = Vec::new();
            for (_, bytes) in entries {
                tree_data.extend_from_slice(&bytes);
            }
            let tree_oid = crate::store::loose::object_id(hash, ObjectKind::Tree, &tree_data)?;
            let (off, crc, _) = writer.emit_base(&Object {
                kind: ObjectKind::Tree,
                data: tree_data,
            })?;
            emitted_bases.insert(tree_oid, (off, crc));

            let tree_hex = String::from_utf8(tree_oid.to_hex()?)
                .map_err(|_| crate::store::Error::Malformed("hex"))?;
            let mut commit_data = format!("tree {tree_hex}\n");
            if let Some(parent) = prev_commit {
                let p_hex = String::from_utf8(parent.to_hex()?)
                    .map_err(|_| crate::store::Error::Malformed("hex"))?;
                commit_data.push_str(&format!("parent {p_hex}\n"));
            }
            let ts = 1_700_000_000 + i * 60;
            commit_data.push_str(&format!(
                "author T <t@example.org> {ts} +0000\ncommitter T <t@example.org> {ts} +0000\n\nrev {i}\n"
            ));
            let commit_oid =
                crate::store::loose::object_id(hash, ObjectKind::Commit, commit_data.as_bytes())?;
            let (off, crc, _) = writer.emit_base(&Object {
                kind: ObjectKind::Commit,
                data: commit_data.into_bytes(),
            })?;
            emitted_bases.insert(commit_oid, (off, crc));
            prev_commit = Some(commit_oid);
        }
        writer.install_reused(emitted_bases);

        let (pack_bytes, pack_hash, index_bytes) = finish_in_memory_pack(writer, hash)?;
        let pack_hex = String::from_utf8(pack_hash.to_hex()?)
            .map_err(|_| crate::store::Error::Malformed("hex"))?;
        let pack_dir = root.join(".git/objects/pack");
        std::fs::create_dir_all(&pack_dir)?;
        std::fs::write(pack_dir.join(format!("pack-{pack_hex}.pack")), &pack_bytes)?;
        std::fs::write(pack_dir.join(format!("pack-{pack_hex}.idx")), &index_bytes)?;

        let head = prev_commit.ok_or(crate::store::Error::Malformed("no commits"))?;
        let head_hex =
            String::from_utf8(head.to_hex()?).map_err(|_| crate::store::Error::Malformed("hex"))?;
        std::fs::write(root.join(".git/refs/heads/main"), format!("{head_hex}\n"))?;
        Ok((large_oids, head))
    }

    #[test]
    fn oversized_blob_streaming_repack_raw_copy_determinism_and_c_git_verify() -> Result<(), Error>
    {
        let blob_17m = 17 * 1024 * 1024;
        let blob_18m = 18 * 1024 * 1024;
        let blob_65m = 65 * 1024 * 1024;
        let specs = [
            (b'1', blob_17m, "singleton.bin"),
            (b'2', blob_65m, "multi.bin"),
            (b'3', blob_65m, "multi.bin"), // second revision of >64 MiB blob at SAME path
            (b'4', blob_18m, "archive.zip"), // already-compressed extension >= 16 MiB
        ];

        for hash in [HashKind::Sha1, HashKind::Sha256] {
            let dir = tempfile::tempdir()?;
            let (large_oids, head) = build_large_blob_repo(dir.path(), hash, &specs)?;
            assert_eq!(large_oids.len(), 4);

            // Baseline C Git verification on initial fixture.
            git_ok(dir.path(), &["fsck", "--strict"])?;

            let repo = crate::Repository::discover(dir.path())?;
            let common = repo.common_anchor()?;
            let db = ObjectDatabase::open(&common, hash)?;
            let mut read = ReadSession::new(&db);

            // `ScanMode::VerifyOnly` must stream the 65 MiB blobs without inflating into RAM.
            let inv = read.pack_inventory_verified()?;
            let selected: BTreeSet<Oid> = inv.values().flat_map(|r| r.keys().copied()).collect();
            let remaining: Vec<Oid> = selected.iter().copied().collect();

            // Plan + emit with threads = 1 and threads = 4 on a fresh unverified session
            // (matching `repack -f` trailer-checked mode) and prove byte-identical output
            // while bounded streaming OID verification scratch stays <= 64 KiB.
            let mut outputs = Vec::new();
            for threads in [1usize, 4usize] {
                let mut fresh_read = ReadSession::new(&db);
                let staging_dir = tempfile::tempdir()?;
                let staging = Anchor::open(staging_dir.path(), crate::fsx::Root::GitDir)?;
                super::super::VERIFY_STREAM_MAX_SCRATCH.set(0);
                super::super::VERIFY_STREAM_CALLS.set(0);

                let cfg = PlannerConfig {
                    threads,
                    ..PlannerConfig::default()
                };
                let mut planned = PlannedPack::build(
                    &mut fresh_read,
                    &staging,
                    hash,
                    &selected,
                    remaining.clone(),
                    Some(head),
                    &[head],
                    cfg,
                )?;
                assert_eq!(
                    planned.telemetry.streamed_raw_copies, 4,
                    "{hash:?} threads={threads}: all 4 >=16 MiB blobs must take RawPack streaming path"
                );
                if threads == 1 {
                    assert!(
                        super::super::VERIFY_STREAM_MAX_SCRATCH.get() <= 64 * 1024,
                        "{hash:?}: streaming verify exceeded 64 KiB scratch: {}",
                        super::super::VERIFY_STREAM_MAX_SCRATCH.get()
                    );
                    assert_eq!(
                        super::super::VERIFY_STREAM_CALLS.get(),
                        4,
                        "{hash:?}: expected exact 4 streaming OID verifications on threads=1"
                    );
                }

                let mut writer = new_in_memory_pack_writer();
                planned.emit_into(&mut writer, &mut fresh_read)?;
                let (pack_bytes, pack_hash, idx_bytes) = finish_in_memory_pack(writer, hash)?;
                outputs.push((pack_bytes, pack_hash, idx_bytes));
            }
            assert_eq!(
                outputs[0].0, outputs[1].0,
                "{hash:?}: pack.threads=1 and pack.threads=4 must emit byte-identical packs"
            );
            assert_eq!(
                outputs[0].2, outputs[1].2,
                "{hash:?}: pack.threads=1 and pack.threads=4 must emit byte-identical idx files"
            );

            // Also verify `reuse_pack_records` (streaming large-blob raw record copy) emits a valid pack.
            let mut reuse_writer = new_in_memory_pack_writer();
            let reused = read.reuse_pack_records(&selected, &mut reuse_writer)?;
            assert_eq!(reused, selected);
            let (reused_pack, _, _) = finish_in_memory_pack(reuse_writer, hash)?;
            let mut reused_tmp = tempfile::tempfile()?;
            std::io::Write::write_all(&mut reused_tmp, &reused_pack)?;
            std::io::Seek::seek(&mut reused_tmp, std::io::SeekFrom::Start(0))?;
            let reused_indexed = super::super::index_stream(reused_tmp, hash, || Ok(()))?;
            let reused_idx = super::super::Index::parse(hash, reused_indexed.index)?;
            assert_eq!(reused_idx.object_count(), selected.len());

            // Swap repacked output into the fixture repo and verify with black-box C Git.
            let pack_dir = dir.path().join(".git/objects/pack");
            for entry in std::fs::read_dir(&pack_dir)? {
                let path = entry?.path();
                std::fs::remove_file(path)?;
            }
            let new_hex = String::from_utf8(outputs[0].1.to_hex()?)
                .map_err(|_| crate::store::Error::Malformed("hex"))?;
            let new_pack = pack_dir.join(format!("pack-{new_hex}.pack"));
            let new_idx = pack_dir.join(format!("pack-{new_hex}.idx"));
            std::fs::write(&new_pack, &outputs[0].0)?;
            std::fs::write(&new_idx, &outputs[0].2)?;

            let pack_arg = new_pack.to_string_lossy().into_owned();
            git_ok(dir.path(), &["verify-pack", "-v", &pack_arg])?;
            git_ok(dir.path(), &["fsck", "--strict"])?;
        }
        Ok(())
    }

    fn resign_pack_and_idx(
        hash: HashKind,
        pack_bytes: &mut [u8],
        idx_bytes: &mut [u8],
        record_offset: usize,
        record_end: usize,
        oid_row: usize,
        obj_count: usize,
    ) -> Result<(), Error> {
        let hash_len = hash.byte_len();
        // Re-sign pack trailer hash.
        let body_len = pack_bytes.len() - hash_len;
        let pack_oid = crate::store::loose::checksum(hash, &pack_bytes[..body_len])?;
        pack_bytes[body_len..].copy_from_slice(pack_oid.as_bytes());

        // Patch CRC32 for `oid_row` and pack hash + idx trailer in v2 `.idx`.
        let crc_off = 8 + 1024 + obj_count * hash_len + oid_row * 4;
        let new_crc = crc32fast::hash(&pack_bytes[record_offset..record_end]);
        idx_bytes[crc_off..crc_off + 4].copy_from_slice(&new_crc.to_be_bytes());

        let idx_len = idx_bytes.len();
        let pack_hash_off = idx_len - 2 * hash_len;
        idx_bytes[pack_hash_off..pack_hash_off + hash_len].copy_from_slice(pack_oid.as_bytes());
        let idx_oid = crate::store::loose::checksum(hash, &idx_bytes[..idx_len - hash_len])?;
        idx_bytes[idx_len - hash_len..].copy_from_slice(idx_oid.as_bytes());
        Ok(())
    }

    #[test]
    fn corrupt_oversized_blob_rejected_fail_closed_during_streaming_repack() -> Result<(), Error> {
        let blob_17m = 17 * 1024 * 1024;
        for hash in [HashKind::Sha1, HashKind::Sha256] {
            let dir = tempfile::tempdir()?;
            let (large_oids, head) =
                build_large_blob_repo(dir.path(), hash, &[(b'Q', blob_17m, "huge.bin")])?;
            let blob_oid = large_oids[0];

            let pack_dir = dir.path().join(".git/objects/pack");
            let mut pack_path = None;
            let mut idx_path = None;
            for entry in std::fs::read_dir(&pack_dir)? {
                let p = entry?.path();
                if p.extension().is_some_and(|e| e == "pack") {
                    pack_path = Some(p);
                } else if p.extension().is_some_and(|e| e == "idx") {
                    idx_path = Some(p);
                }
            }
            let pack_path = pack_path.ok_or(crate::store::Error::Malformed("missing pack"))?;
            let idx_path = idx_path.ok_or(crate::store::Error::Malformed("missing idx"))?;
            let orig_pack = std::fs::read(&pack_path)?;
            let orig_idx = std::fs::read(&idx_path)?;

            // Locate the exact physical record slice and idx row for `blob_oid`.
            let parsed_idx = super::super::Index::parse(hash, orig_idx.clone())?;
            let entry = parsed_idx
                .find(blob_oid)?
                .ok_or(crate::store::Error::MissingObject(blob_oid))?;
            let rec_start = entry.offset as usize;
            let rec_end = entry
                .end
                .unwrap_or((orig_pack.len() - hash.byte_len()) as u64)
                as usize;
            let mut rest = &orig_pack[rec_start..rec_end];
            let (_, _) = super::super::read_header(&mut rest, entry.offset, hash)?;
            let hdr_len = (rec_end - rec_start) - rest.len();
            let obj_count = parsed_idx.object_count();
            let mut oid_row = None;
            for (row_i, row) in parsed_idx.rows().enumerate() {
                if row?.0 == blob_oid {
                    oid_row = Some(row_i);
                    break;
                }
            }
            let oid_row = oid_row.ok_or(crate::store::Error::MissingObject(blob_oid))?;
            let orig_zlen = rec_end - (rec_start + hdr_len);

            // Build all 5 adversarial corruption variants over the exact same record span
            // (preserving subsequent object offsets in the pack).
            let mut cases: Vec<(&str, Vec<u8>, Vec<u8>)> = Vec::new();

            // Case 1: 1-bit flip inside compressed zlib stream (CRC mismatch).
            {
                let mut p = orig_pack.clone();
                let mid = rec_start + hdr_len + orig_zlen / 2;
                p[mid] ^= 0x01;
                cases.push(("bitflip-raw", p, orig_idx.clone()));
            }

            // Case 2: Forged valid zlib stream with different 17 MiB payload, re-signed CRC + trailer
            // (defeats CRC-only verification -> MUST fail with HashMismatch!).
            {
                let (_, alt_z) = compress_repeating_blob(hash, b'R', blob_17m)?;
                assert_eq!(
                    alt_z.len(),
                    orig_zlen,
                    "same-size repeating stream expected"
                );
                let mut p = orig_pack.clone();
                let mut idx = orig_idx.clone();
                p[rec_start + hdr_len..rec_end].copy_from_slice(&alt_z);
                resign_pack_and_idx(
                    hash, &mut p, &mut idx, rec_start, rec_end, oid_row, obj_count,
                )?;
                cases.push(("forged-oid-resigned-crc", p, idx));
            }

            // Case 3: Size header mismatch (`blob_17m - 1` and `blob_17m + 1`) with re-signed CRC + trailer.
            for (label, wrong_sz) in [
                ("size-header-minus-1", blob_17m - 1),
                ("size-header-plus-1", blob_17m + 1),
            ] {
                let mut wrong_hdr = Vec::new();
                super::super::transfer::full_object_header(
                    &mut wrong_hdr,
                    ObjectKind::Blob,
                    wrong_sz,
                );
                assert_eq!(wrong_hdr.len(), hdr_len);
                let mut p = orig_pack.clone();
                let mut idx = orig_idx.clone();
                p[rec_start..rec_start + hdr_len].copy_from_slice(&wrong_hdr);
                resign_pack_and_idx(
                    hash, &mut p, &mut idx, rec_start, rec_end, oid_row, obj_count,
                )?;
                cases.push((label, p, idx));
            }

            // Case 4: Truncated zlib stream (zero-padded header/body replaced so zlib hits early EOF)
            // with re-signed CRC + trailer. Wait: replace compressed stream with truncated prefix +
            // recompute offsets when shrinking record by 2 bytes via rebuilt single-object pack.
            // Better: truncate the valid zlib stream by 4 bytes and overwrite its final 4 bytes with
            // invalid deflate block bytes? Actually if we rebuild a clean 1-object pack with a
            // truncated zlib stream AND trailing-garbage stream we test exact EOF & trailing bytes!
            for (label, mutate_zlib) in [("truncated-zlib", true), ("trailing-garbage", false)] {
                let mut z = orig_pack[rec_start + hdr_len..rec_end].to_vec();
                if mutate_zlib {
                    z.truncate(z.len().saturating_sub(8));
                } else {
                    z.push(0x99);
                }
                let mut bad_pack = Vec::new();
                bad_pack.extend_from_slice(b"PACK");
                bad_pack.extend_from_slice(&2u32.to_be_bytes());
                bad_pack.extend_from_slice(&1u32.to_be_bytes());
                let start = bad_pack.len();
                super::super::transfer::full_object_header(
                    &mut bad_pack,
                    ObjectKind::Blob,
                    blob_17m,
                );
                bad_pack.extend_from_slice(&z);
                let end = bad_pack.len();
                let p_hash = crate::store::loose::checksum(hash, bad_pack.as_slice())?;
                bad_pack.extend_from_slice(p_hash.as_bytes());
                let crc = crc32fast::hash(&bad_pack[start..end]);
                let mut entries = std::collections::BTreeMap::new();
                entries.insert(blob_oid, (start as u64, crc));
                let bad_idx = super::super::transfer::encode_index(p_hash, &entries)?;
                cases.push((label, bad_pack, bad_idx));
            }

            for (label, bad_pack, bad_idx) in cases {
                let case_dir = tempfile::tempdir()?;
                let hash_name = match hash {
                    HashKind::Sha1 => "sha1",
                    HashKind::Sha256 => "sha256",
                };
                git_ok(
                    case_dir.path(),
                    &["init", "-q", "-b", "main", "--object-format", hash_name],
                )?;
                let h_len = hash.byte_len();
                let p_oid = Oid::from_bytes(hash, &bad_pack[bad_pack.len() - h_len..])?;
                let p_hex = String::from_utf8(p_oid.to_hex()?)
                    .map_err(|_| crate::store::Error::Malformed("hex"))?;
                let c_pack_dir = case_dir.path().join(".git/objects/pack");
                std::fs::create_dir_all(&c_pack_dir)?;
                let p_file = c_pack_dir.join(format!("pack-{p_hex}.pack"));
                let i_file = c_pack_dir.join(format!("pack-{p_hex}.idx"));
                std::fs::write(&p_file, &bad_pack)?;
                std::fs::write(&i_file, &bad_idx)?;

                let repo = crate::Repository::discover(case_dir.path())?;
                let common = repo.common_anchor()?;
                let db = ObjectDatabase::open(&common, hash)?;
                let mut read = ReadSession::new(&db);

                // 1. Direct streaming verifier MUST fail closed.
                let verify_res = read.verify_raw_base_streaming(blob_oid, LARGE_RAW_COPY_MIN_BYTES);
                assert!(
                    verify_res.is_err(),
                    "{hash:?} {label}: verify_raw_base_streaming unexpectedly succeeded!"
                );
                if label == "forged-oid-resigned-crc" {
                    assert!(
                        matches!(verify_res, Err(crate::store::Error::HashMismatch(id)) if id == blob_oid),
                        "{hash:?} {label}: expected HashMismatch, got {verify_res:?}"
                    );
                } else if label == "trailing-garbage" {
                    assert!(
                        matches!(
                            verify_res,
                            Err(crate::store::Error::Malformed("trailing zlib data"))
                        ),
                        "{hash:?} {label}: expected trailing zlib data, got {verify_res:?}"
                    );
                }

                // 2. PlannedPack::build MUST fail closed and leave zero temp files.
                let staging_dir = tempfile::tempdir()?;
                let staging = Anchor::open(staging_dir.path(), crate::fsx::Root::GitDir)?;
                let selected = BTreeSet::from([blob_oid]);
                let plan_res = PlannedPack::build(
                    &mut read,
                    &staging,
                    hash,
                    &selected,
                    vec![blob_oid],
                    Some(head),
                    &[head],
                    PlannerConfig::default(),
                );
                assert!(
                    plan_res.is_err(),
                    "{hash:?} {label}: PlannedPack::build unexpectedly succeeded!"
                );
                assert!(
                    staging.lstat(PLAN_SPILL_FILE)?.is_none(),
                    "{hash:?} {label}: leaked plan.tmp after failure"
                );
                // Pack directory must contain only the original corrupted pair, no published pack or tmp files.
                let mut remaining_files: Vec<String> = std::fs::read_dir(&c_pack_dir)?
                    .map(|e| Ok(e?.file_name().to_string_lossy().into_owned()))
                    .collect::<Result<_, std::io::Error>>()?;
                remaining_files.sort();
                assert_eq!(
                    remaining_files,
                    vec![format!("pack-{p_hex}.idx"), format!("pack-{p_hex}.pack")],
                    "{hash:?} {label}: unexpected pack/temp artifacts left behind"
                );
            }
        }
        Ok(())
    }

    #[test]
    fn dst_failpoints_oversized_blob_streaming_repack_and_limit_refusal() -> Result<(), Error> {
        // Child-process re-exec mode for thread-safe failpoint injection (both `:error` and SIGABRT).
        if let Ok(repo_dir) = std::env::var("RGIT_DST_REPACK_CHILD_REPO") {
            let repo = crate::Repository::discover(std::path::Path::new(&repo_dir))?;
            let res = repo.repack(crate::maintenance::RepackOptions {
                all: true,
                delete: true,
                no_reuse_delta: true,
                ..Default::default()
            });
            if std::env::var("RGIT_DST_EXPECT_INJECTED").is_ok() {
                assert!(
                    res.is_err(),
                    "expected injected failpoint error in child repack"
                );
            } else {
                res?;
            }
            return Ok(());
        }

        let blob_17m = 17 * 1024 * 1024;
        for hash in [HashKind::Sha1, HashKind::Sha256] {
            // 1. Always-on ADR-0003 refusal-before-first-write check on a corrupted 17 MiB packed blob
            //    driven through real end-to-end `Repository::repack`.
            {
                let dir = tempfile::tempdir()?;
                let (large_oids, _) =
                    build_large_blob_repo(dir.path(), hash, &[(b'D', blob_17m, "dst.bin")])?;
                let pack_dir = dir.path().join(".git/objects/pack");
                let mut pack_path = None;
                let mut idx_path = None;
                for entry in std::fs::read_dir(&pack_dir)? {
                    let p = entry?.path();
                    if p.extension().is_some_and(|e| e == "pack") {
                        pack_path = Some(p);
                    } else if p.extension().is_some_and(|e| e == "idx") {
                        idx_path = Some(p);
                    }
                }
                let pack_path = pack_path.ok_or(crate::store::Error::Malformed("missing pack"))?;
                let idx_path = idx_path.ok_or(crate::store::Error::Malformed("missing idx"))?;
                let orig_pack = std::fs::read(&pack_path)?;
                let orig_idx = std::fs::read(&idx_path)?;
                let parsed_idx = super::super::Index::parse(hash, orig_idx.clone())?;
                let entry = parsed_idx
                    .find(large_oids[0])?
                    .ok_or(crate::store::Error::MissingObject(large_oids[0]))?;
                let rec_start = entry.offset as usize;
                let rec_end = entry
                    .end
                    .unwrap_or((orig_pack.len() - hash.byte_len()) as u64)
                    as usize;
                let mut rest = &orig_pack[rec_start..rec_end];
                let (_, _) = super::super::read_header(&mut rest, entry.offset, hash)?;
                let hdr_len = (rec_end - rec_start) - rest.len();
                let mut oid_row = None;
                for (row_i, row) in parsed_idx.rows().enumerate() {
                    if row?.0 == large_oids[0] {
                        oid_row = Some(row_i);
                        break;
                    }
                }
                let oid_row = oid_row.ok_or(crate::store::Error::MissingObject(large_oids[0]))?;
                let (_, forged_z) = compress_repeating_blob(hash, b'Z', blob_17m)?;
                let mut bad_pack = orig_pack;
                let mut bad_idx = orig_idx;
                bad_pack[rec_start + hdr_len..rec_end].copy_from_slice(&forged_z);
                resign_pack_and_idx(
                    hash,
                    &mut bad_pack,
                    &mut bad_idx,
                    rec_start,
                    rec_end,
                    oid_row,
                    parsed_idx.object_count(),
                )?;
                let h_len = hash.byte_len();
                let new_p_oid = Oid::from_bytes(hash, &bad_pack[bad_pack.len() - h_len..])?;
                let new_hex = String::from_utf8(new_p_oid.to_hex()?)
                    .map_err(|_| crate::store::Error::Malformed("hex"))?;
                std::fs::remove_file(&pack_path)?;
                std::fs::remove_file(&idx_path)?;
                let new_pack_path = pack_dir.join(format!("pack-{new_hex}.pack"));
                let new_idx_path = pack_dir.join(format!("pack-{new_hex}.idx"));
                std::fs::write(&new_pack_path, &bad_pack)?;
                std::fs::write(&new_idx_path, &bad_idx)?;

                let repo = crate::Repository::discover(dir.path())?;
                let res = repo.repack(crate::maintenance::RepackOptions {
                    all: true,
                    delete: true,
                    no_reuse_delta: true,
                    ..Default::default()
                });
                assert!(
                    res.is_err(),
                    "{hash:?}: Repository::repack must refuse forged 17 MiB blob fail-closed"
                );
                let mut files: Vec<String> = std::fs::read_dir(&pack_dir)?
                    .map(|e| Ok(e?.file_name().to_string_lossy().into_owned()))
                    .collect::<Result<_, std::io::Error>>()?;
                files.sort();
                assert_eq!(
                    files,
                    vec![
                        format!("pack-{new_hex}.idx"),
                        format!("pack-{new_hex}.pack")
                    ],
                    "{hash:?}: refusal-before-write leaked temp/published artifacts: {files:?}"
                );
                assert_eq!(std::fs::read(&new_pack_path)?, bad_pack);
                assert_eq!(std::fs::read(&new_idx_path)?, bad_idx);
            }

            // 2. `--features failpoints` crash-recovery & error-propagation matrix over real
            //    oversized-blob streaming repack (`:error` unwind AND real `:abort` crash).
            #[cfg(all(feature = "failpoints", debug_assertions))]
            {
                let exe = std::env::current_exe()?;
                let test_name = "store::pack::repack_plan::tests::dst_failpoints_oversized_blob_streaming_repack_and_limit_refusal";
                for (fp_spec, is_abort) in [
                    ("maintenance.stream-raw-base-before-emit:error", false),
                    ("maintenance.stream-raw-base-before-emit", true),
                    ("maintenance.temp-pack-synced:error", false),
                    ("maintenance.temp-pack-synced", true),
                    ("maintenance.pack-before-index:error", false),
                ] {
                    let dir = tempfile::tempdir()?;
                    let _ =
                        build_large_blob_repo(dir.path(), hash, &[(b'F', blob_17m, "crash.bin")])?;
                    let pack_dir = dir.path().join(".git/objects/pack");
                    let snapshot_before: std::collections::BTreeMap<String, Vec<u8>> =
                        std::fs::read_dir(&pack_dir)?
                            .map(|e| {
                                let e = e?;
                                Ok((
                                    e.file_name().to_string_lossy().into_owned(),
                                    std::fs::read(e.path())?,
                                ))
                            })
                            .collect::<Result<_, std::io::Error>>()?;

                    let mut cmd = std::process::Command::new(&exe);
                    cmd.args(["--exact", test_name])
                        .env("RGIT_DST_REPACK_CHILD_REPO", dir.path())
                        .env("RGIT_FAILPOINT", fp_spec);
                    if !is_abort {
                        cmd.env("RGIT_DST_EXPECT_INJECTED", "1");
                    }
                    let out = cmd.output()?;
                    if is_abort {
                        assert!(
                            !out.status.success(),
                            "{hash:?} {fp_spec}: expected SIGABRT crash"
                        );
                    } else {
                        assert!(
                            out.status.success(),
                            "{hash:?} {fp_spec}: child error test failed:\nstdout: {}\nstderr: {}",
                            String::from_utf8_lossy(&out.stdout),
                            String::from_utf8_lossy(&out.stderr)
                        );
                    }

                    // Original pack + idx bytes must remain byte-identical after every crash cut!
                    for (name, bytes) in &snapshot_before {
                        assert_eq!(
                            std::fs::read(pack_dir.join(name))?,
                            *bytes,
                            "{hash:?} {fp_spec}: pre-existing pack file {name} was mutated!"
                        );
                    }
                    // On `:error` unwind, zero temp/lock files may be leaked anywhere in pack dir.
                    if !is_abort {
                        let after_names: Vec<String> = std::fs::read_dir(&pack_dir)?
                            .map(|e| Ok(e?.file_name().to_string_lossy().into_owned()))
                            .collect::<Result<_, std::io::Error>>()?;
                        assert!(
                            after_names.iter().all(|name| {
                                !name.starts_with("tmp_")
                                    && !name.ends_with(".tmp")
                                    && !name.ends_with(".lock")
                            }),
                            "{hash:?} {fp_spec}: leaked temp/lock files after error unwind: {after_names:?}"
                        );
                        if fp_spec.starts_with("maintenance.pack-before-index") {
                            // ADR-0003: `.pack` was published before `.idx`; no new `.idx` may be published yet.
                            let idx_count = after_names
                                .iter()
                                .filter(|name| name.ends_with(".idx"))
                                .count();
                            assert_eq!(
                                idx_count, 1,
                                "{hash:?} {fp_spec}: new .idx was published before index cut: {after_names:?}"
                            );
                        } else {
                            assert_eq!(
                                after_names.len(),
                                snapshot_before.len(),
                                "{hash:?} {fp_spec}: leaked files before publication: {after_names:?}"
                            );
                        }
                    }

                    // Fresh-handle C Git fsck MUST pass after every simulated crash!
                    git_ok(dir.path(), &["fsck", "--strict"])?;

                    // Clean recovery repack after the crash MUST succeed and pass C Git verification.
                    let recovered = crate::Repository::discover(dir.path())?;
                    recovered.repack(crate::maintenance::RepackOptions {
                        all: true,
                        delete: true,
                        no_reuse_delta: true,
                        ..Default::default()
                    })?;
                    git_ok(dir.path(), &["fsck", "--strict"])?;
                }
            }
        }
        Ok(())
    }

    /// Encode a valid Git delta instruction stream copying `copy_len` bytes from
    /// offset 0 of a `base_len`-byte base and appending `tail` literal bytes.
    fn encode_copy_and_tail_delta(base_len: usize, copy_len: usize, tail: &[u8]) -> Vec<u8> {
        let mut delta = Vec::new();
        let write_varint = |out: &mut Vec<u8>, mut v: usize| loop {
            let mut b = (v & 0x7f) as u8;
            v >>= 7;
            if v != 0 {
                b |= 0x80;
            }
            out.push(b);
            if v == 0 {
                break;
            }
        };
        write_varint(&mut delta, base_len);
        write_varint(&mut delta, copy_len + tail.len());
        let mut off = 0usize;
        let mut rem = copy_len;
        while rem > 0 {
            let chunk = rem.min(0x00ff_ffff);
            let mut cmd = 0x80u8;
            let mut ops = Vec::with_capacity(7);
            for shift in 0..4 {
                let byte = ((off >> (shift * 8)) & 0xff) as u8;
                if byte != 0 {
                    cmd |= 1 << shift;
                    ops.push(byte);
                }
            }
            if chunk != 0x10000 {
                for shift in 0..3 {
                    let byte = ((chunk >> (shift * 8)) & 0xff) as u8;
                    if byte != 0 {
                        cmd |= 1 << (4 + shift);
                        ops.push(byte);
                    }
                }
            }
            delta.push(cmd);
            delta.extend_from_slice(&ops);
            off += chunk;
            rem -= chunk;
        }
        for lit in tail.chunks(127) {
            delta.push(lit.len() as u8);
            delta.extend_from_slice(lit);
        }
        delta
    }

    #[test]
    fn repack_plan_ofs_delta_large_blobs_in_ge_64_object_repo_never_emit_oversized_deltas()
    -> Result<(), Error> {
        // Construct a repo with >= 64 objects (triggering `classify_packed_kinds_with_large`)
        // containing a 65 MiB direct base blob PLUS two 65 MiB `OBJ_OFS_DELTA` blobs at
        // the exact same path `large.bin`. `encode_group` must keep the OFS_DELTA large
        // blobs out of group delta planning and `batch.roots`, emitting depth-0 full bases
        // (never >64 MiB `OBJ_OFS_DELTA`) that pass both rgit and C Git verification.
        let blob_65m = 65 * 1024 * 1024;
        for hash in [HashKind::Sha1, HashKind::Sha256] {
            let dir = tempfile::tempdir()?;
            let hash_name = match hash {
                HashKind::Sha1 => "sha1",
                HashKind::Sha256 => "sha256",
            };
            git_ok(
                dir.path(),
                &["init", "-q", "-b", "main", "--object-format", hash_name],
            )?;

            let mut writer = new_in_memory_pack_writer();
            let mut emitted_bases = std::collections::BTreeMap::new();
            let mut prev_commit: Option<Oid> = None;

            // Emit 25 small blobs + 1 tree + 40 commits (66 small objects >= 64 threshold).
            let mut small_entries = Vec::new();
            for i in 0..25usize {
                let data = format!("small-padding-object-{i:03}\n").into_bytes();
                let oid = crate::store::loose::object_id(hash, ObjectKind::Blob, &data)?;
                let (off, crc, _) = writer.emit_base(&Object {
                    kind: ObjectKind::Blob,
                    data,
                })?;
                emitted_bases.insert(oid, (off, crc));
                small_entries.push((format!("s{i:02}.txt"), oid));
            }
            let mut base_tree_bytes = Vec::new();
            for (name, oid) in &small_entries {
                base_tree_bytes.extend_from_slice(&tree_entry_bytes("100644", name, *oid));
            }
            let base_tree_oid =
                crate::store::loose::object_id(hash, ObjectKind::Tree, &base_tree_bytes)?;
            let (off, crc, _) = writer.emit_base(&Object {
                kind: ObjectKind::Tree,
                data: base_tree_bytes,
            })?;
            emitted_bases.insert(base_tree_oid, (off, crc));
            let base_tree_hex = String::from_utf8(base_tree_oid.to_hex()?)
                .map_err(|_| crate::store::Error::Malformed("hex"))?;
            for i in 0..40usize {
                let mut cdata = format!("tree {base_tree_hex}\n");
                if let Some(p) = prev_commit {
                    let p_hex = String::from_utf8(p.to_hex()?)
                        .map_err(|_| crate::store::Error::Malformed("hex"))?;
                    cdata.push_str(&format!("parent {p_hex}\n"));
                }
                let ts = 1_700_000_000 + i * 10;
                cdata.push_str(&format!(
                    "author T <t@example.org> {ts} +0000\ncommitter T <t@example.org> {ts} +0000\n\npad {i}\n"
                ));
                let coid =
                    crate::store::loose::object_id(hash, ObjectKind::Commit, cdata.as_bytes())?;
                let (off, crc, _) = writer.emit_base(&Object {
                    kind: ObjectKind::Commit,
                    data: cdata.into_bytes(),
                })?;
                emitted_bases.insert(coid, (off, crc));
                prev_commit = Some(coid);
            }

            // Base 65 MiB blob (OBJ_BLOB) + two 65 MiB revisions encoded as OBJ_OFS_DELTA!
            let (base_oid, base_zlib) = compress_repeating_blob(hash, b'A', blob_65m)?;
            let base_off = writer.emit_precompressed(
                base_oid,
                ObjectKind::Blob,
                blob_65m,
                None,
                &base_zlib,
            )?;

            let mut large_oids = vec![base_oid];
            let mut deflater = zlib_rs::Deflate::new(1, true, 15);
            let mut z_scratch = [0u8; 64 * 1024];
            for tail in [b"REV2_OFS_DELTA!!", b"REV3_OFS_DELTA!!"] {
                let copy_len = blob_65m - tail.len();
                let delta = encode_copy_and_tail_delta(blob_65m, copy_len, tail);
                // Compute exact OID of the reconstructed 65 MiB delta target in O(1) RAM.
                let mut cksum = crate::store::loose::Checksum::new(hash);
                let hdr = rgit_kernel::oid::ObjectHeader {
                    kind: ObjectKind::Blob,
                    size: blob_65m,
                }
                .encode()
                .map_err(crate::store::Error::from)?;
                cksum.update(&hdr);
                let chunk = [b'A'; 64 * 1024];
                let mut rem = copy_len;
                while rem > 0 {
                    let n = rem.min(chunk.len());
                    cksum.update(&chunk[..n]);
                    rem -= n;
                }
                cksum.update(tail);
                let target_oid = cksum.finish()?;

                let mut delta_z = Vec::new();
                deflater.reset();
                compress_with(&mut delta_z, b"", &delta, &mut deflater, &mut z_scratch)?;
                writer.emit_precompressed(
                    target_oid,
                    ObjectKind::Blob,
                    delta.len(),
                    Some(base_off),
                    &delta_z,
                )?;
                large_oids.push(target_oid);
            }

            // Reference all 3 65 MiB blobs at the exact same path `large.bin`.
            for (rev_i, &blob_oid) in large_oids.iter().enumerate() {
                let tree_bytes = tree_entry_bytes("100644", "large.bin", blob_oid);
                let tree_oid = crate::store::loose::object_id(hash, ObjectKind::Tree, &tree_bytes)?;
                let (off, crc, _) = writer.emit_base(&Object {
                    kind: ObjectKind::Tree,
                    data: tree_bytes,
                })?;
                emitted_bases.insert(tree_oid, (off, crc));
                let t_hex = String::from_utf8(tree_oid.to_hex()?)
                    .map_err(|_| crate::store::Error::Malformed("hex"))?;
                let mut cdata = format!("tree {t_hex}\n");
                if let Some(p) = prev_commit {
                    let p_hex = String::from_utf8(p.to_hex()?)
                        .map_err(|_| crate::store::Error::Malformed("hex"))?;
                    cdata.push_str(&format!("parent {p_hex}\n"));
                }
                let ts = 1_700_010_000 + rev_i * 60;
                cdata.push_str(&format!(
                    "author T <t@example.org> {ts} +0000\ncommitter T <t@example.org> {ts} +0000\n\nlarge rev {rev_i}\n"
                ));
                let coid =
                    crate::store::loose::object_id(hash, ObjectKind::Commit, cdata.as_bytes())?;
                let (off, crc, _) = writer.emit_base(&Object {
                    kind: ObjectKind::Commit,
                    data: cdata.into_bytes(),
                })?;
                emitted_bases.insert(coid, (off, crc));
                prev_commit = Some(coid);
            }

            writer.install_reused(emitted_bases);
            let (pack_bytes, pack_hash, index_bytes) = finish_in_memory_pack(writer, hash)?;
            let pack_hex = String::from_utf8(pack_hash.to_hex()?)
                .map_err(|_| crate::store::Error::Malformed("hex"))?;
            let pack_dir = dir.path().join(".git/objects/pack");
            std::fs::create_dir_all(&pack_dir)?;
            std::fs::write(pack_dir.join(format!("pack-{pack_hex}.pack")), &pack_bytes)?;
            std::fs::write(pack_dir.join(format!("pack-{pack_hex}.idx")), &index_bytes)?;
            let head = prev_commit.ok_or(crate::store::Error::Malformed("no commits"))?;
            let head_hex = String::from_utf8(head.to_hex()?)
                .map_err(|_| crate::store::Error::Malformed("hex"))?;
            std::fs::write(
                dir.path().join(".git/refs/heads/main"),
                format!("{head_hex}\n"),
            )?;
            git_ok(dir.path(), &["fsck", "--strict"])?;

            let repo = crate::Repository::discover(dir.path())?;
            let common = repo.common_anchor()?;
            let db = ObjectDatabase::open(&common, hash)?;
            let mut read = ReadSession::new(&db);
            let inv = read.pack_inventory_verified()?;
            let selected: BTreeSet<Oid> = inv.values().flat_map(|r| r.keys().copied()).collect();
            assert!(
                selected.len() >= 64,
                "must exercise >= 64 classify_packed_kinds_with_large"
            );
            let remaining: Vec<Oid> = selected.iter().copied().collect();

            let staging_dir = tempfile::tempdir()?;
            let staging = Anchor::open(staging_dir.path(), crate::fsx::Root::GitDir)?;
            let mut planned = PlannedPack::build(
                &mut read,
                &staging,
                hash,
                &selected,
                remaining,
                Some(head),
                &[head],
                PlannerConfig::default(),
            )?;
            // Every 65 MiB blob (both direct base and OFS_DELTA revisions) MUST be emitted
            // as a depth-0 full base (`parent_idx == NO_PARENT`).
            for &oid in &large_oids {
                let gi = planned
                    .remaining
                    .iter()
                    .position(|&id| id == oid)
                    .ok_or(crate::store::Error::MissingObject(oid))?;
                assert_eq!(
                    planned.slots[gi].parent_idx, NO_PARENT,
                    "{hash:?}: 65 MiB blob {oid:?} was delta-encoded instead of depth-0 full base!"
                );
            }
            let mut out_writer = new_in_memory_pack_writer();
            planned.emit_into(&mut out_writer, &mut read)?;
            let (new_pack, new_hash, new_idx) = finish_in_memory_pack(out_writer, hash)?;
            for entry in std::fs::read_dir(&pack_dir)? {
                std::fs::remove_file(entry?.path())?;
            }
            let new_hex = String::from_utf8(new_hash.to_hex()?)
                .map_err(|_| crate::store::Error::Malformed("hex"))?;
            let new_pack_path = pack_dir.join(format!("pack-{new_hex}.pack"));
            std::fs::write(&new_pack_path, &new_pack)?;
            std::fs::write(pack_dir.join(format!("pack-{new_hex}.idx")), &new_idx)?;
            git_ok(
                dir.path(),
                &["verify-pack", "-v", &new_pack_path.to_string_lossy()],
            )?;
            git_ok(dir.path(), &["fsck", "--strict"])?;
        }
        Ok(())
    }

    #[test]
    fn emit_split_streams_oversized_raw_pack_blobs_without_buffering() -> Result<(), Error> {
        let blob_17m = 17 * 1024 * 1024;
        for hash in [HashKind::Sha1, HashKind::Sha256] {
            let dir = tempfile::tempdir()?;
            let (_, head) = build_large_blob_repo(
                dir.path(),
                hash,
                &[
                    (b'X', blob_17m, "split1.bin"),
                    (b'Y', blob_17m, "split2.bin"),
                ],
            )?;
            let repo = crate::Repository::discover(dir.path())?;
            let common = repo.common_anchor()?;
            let db = ObjectDatabase::open(&common, hash)?;
            let mut read = ReadSession::new(&db);
            let inv = read.pack_inventory_verified()?;
            let selected: BTreeSet<Oid> = inv.values().flat_map(|r| r.keys().copied()).collect();
            let remaining: Vec<Oid> = selected.iter().copied().collect();

            let staging_dir = tempfile::tempdir()?;
            let staging = Anchor::open(staging_dir.path(), crate::fsx::Root::GitDir)?;
            let mut planned = PlannedPack::build(
                &mut read,
                &staging,
                hash,
                &selected,
                remaining,
                Some(head),
                &[head],
                PlannerConfig::default(),
            )?;
            assert_eq!(planned.telemetry.streamed_raw_copies, 2);

            let mut streamed_calls = 0usize;
            let mut max_chunk_seen = 0usize;
            let mut pack_count = 0usize;
            planned.emit_split(
                &mut read,
                hash,
                20 * 1024, // Tiny split threshold forcing rollover across the two 17 MiB blobs.
                || {
                    pack_count += 1;
                    Ok(12u64)
                },
                |off, _, header, payload| {
                    let start = *off;
                    *off += (header.len() + payload.len()) as u64;
                    Ok(start)
                },
                |off, _, header, payload_len, stream_payload| {
                    streamed_calls += 1;
                    struct ChunkProbe {
                        total: u64,
                        max_chunk: usize,
                    }
                    impl Write for ChunkProbe {
                        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
                            self.max_chunk = self.max_chunk.max(buf.len());
                            self.total += buf.len() as u64;
                            Ok(buf.len())
                        }
                        fn flush(&mut self) -> std::io::Result<()> {
                            Ok(())
                        }
                    }
                    let mut probe = ChunkProbe {
                        total: 0,
                        max_chunk: 0,
                    };
                    stream_payload(&mut probe)?;
                    assert_eq!(probe.total, payload_len);
                    max_chunk_seen = max_chunk_seen.max(probe.max_chunk);
                    let start = *off;
                    *off += header.len() as u64 + payload_len;
                    Ok(start)
                },
                |_| Ok(()),
            )?;
            assert_eq!(
                streamed_calls, 2,
                "{hash:?}: both RawPack blobs MUST emit via write_stream callback"
            );
            assert!(
                max_chunk_seen <= 64 * 1024,
                "{hash:?}: emit_split raw stream exceeded 64 KiB chunk bound: {max_chunk_seen}"
            );
            assert!(
                pack_count >= 2,
                "{hash:?}: expected split across >= 2 packs"
            );

            // End-to-end production `Repository::repack` with `max_pack_size` must also stream
            // and pass black-box C Git `fsck --strict`.
            repo.repack(crate::maintenance::RepackOptions {
                all: true,
                delete: true,
                no_reuse_delta: true,
                max_pack_size: Some(1024 * 1024),
                ..Default::default()
            })?;
            git_ok(dir.path(), &["fsck", "--strict"])?;
        }
        Ok(())
    }

    #[test]
    fn streaming_pack_record_reuse_streams_incompressible_blob_and_rejects_corruption()
    -> Result<(), Error> {
        // Build a deterministic incompressible 16 MiB + 128 KiB blob so its compressed
        // record length strictly exceeds the 16 MiB `emit_reused_stream` threshold!
        let size = 16 * 1024 * 1024 + 128 * 1024;
        let mut raw = vec![0u8; size];
        let mut rng = 0x1234_5678_9abc_def0u64;
        for chunk in raw.as_chunks_mut::<8>().0 {
            rng = rng.wrapping_add(0x9e37_79b9_7f4a_7c15);
            let mut z = rng;
            z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
            z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
            z ^= z >> 31;
            chunk.copy_from_slice(&z.to_le_bytes());
        }
        let mut deflater = zlib_rs::Deflate::new(1, true, 15);
        let mut zbytes = Vec::with_capacity(size + 8192);
        let mut z_scratch = [0u8; 64 * 1024];
        compress_with(&mut zbytes, b"", &raw, &mut deflater, &mut z_scratch)?;
        assert!(
            zbytes.len() > 16 * 1024 * 1024,
            "incompressible blob compressed to {} <= 16 MiB",
            zbytes.len()
        );

        for hash in [HashKind::Sha1, HashKind::Sha256] {
            let dir = tempfile::tempdir()?;
            let hash_name = match hash {
                HashKind::Sha1 => "sha1",
                HashKind::Sha256 => "sha256",
            };
            git_ok(
                dir.path(),
                &["init", "-q", "-b", "main", "--object-format", hash_name],
            )?;

            let blob_oid = crate::store::loose::object_id(hash, ObjectKind::Blob, &raw)?;
            let mut writer = new_in_memory_pack_writer();
            writer.emit_precompressed(blob_oid, ObjectKind::Blob, size, None, &zbytes)?;
            let (pack_bytes, pack_hash, idx_bytes) = finish_in_memory_pack(writer, hash)?;
            let pack_hex = String::from_utf8(pack_hash.to_hex()?)
                .map_err(|_| crate::store::Error::Malformed("hex"))?;
            let pack_dir = dir.path().join(".git/objects/pack");
            std::fs::create_dir_all(&pack_dir)?;
            let pack_path = pack_dir.join(format!("pack-{pack_hex}.pack"));
            std::fs::write(&pack_path, &pack_bytes)?;
            std::fs::write(pack_dir.join(format!("pack-{pack_hex}.idx")), &idx_bytes)?;

            let repo = crate::Repository::discover(dir.path())?;
            let common = repo.common_anchor()?;
            let db = ObjectDatabase::open(&common, hash)?;
            let mut read = ReadSession::new(&db);
            let _ = read.pack_inventory_verified()?;
            let selected = BTreeSet::from([blob_oid]);

            // 1. Valid incompressible >16 MiB record MUST execute `emit_reused_stream` + `stream_raw_record`.
            super::super::write::REUSED_STREAM_CALLS.set(0);
            let mut reuse_writer = new_in_memory_pack_writer();
            let reused = read.reuse_pack_records(&selected, &mut reuse_writer)?;
            assert_eq!(reused, selected);
            assert_eq!(
                super::super::write::REUSED_STREAM_CALLS.get(),
                1,
                "{hash:?}: reuse_pack_records failed to execute emit_reused_stream!"
            );
            let (reused_pack, _, _) = finish_in_memory_pack(reuse_writer, hash)?;
            let mut reused_tmp = tempfile::tempfile()?;
            std::io::Write::write_all(&mut reused_tmp, &reused_pack)?;
            std::io::Seek::seek(&mut reused_tmp, std::io::SeekFrom::Start(0))?;
            let indexed = super::super::index_stream(reused_tmp, hash, || Ok(()))?;
            let parsed = super::super::Index::parse(hash, indexed.index)?;
            assert_eq!(parsed.object_count(), 1);
            assert!(parsed.find(blob_oid)?.is_some());

            // 2. 1-bit corruption in on-disk pack MUST be rejected by `stream_raw_record` CRC check.
            let mut corrupt = pack_bytes;
            let mid = corrupt.len() / 2;
            corrupt[mid] ^= 0x01;
            std::fs::write(&pack_path, &corrupt)?;
            let db_bad = ObjectDatabase::open(&common, hash)?;
            let mut read_bad = ReadSession::new(&db_bad);
            let mut bad_writer = new_in_memory_pack_writer();
            let bad_res =
                read_bad.stage_selected(&selected, &mut bad_writer, || Ok::<(), Error>(()));
            assert!(
                bad_res.is_err(),
                "{hash:?}: stream_raw_record failed to reject 1-bit corrupt incompressible blob!"
            );
        }
        Ok(())
    }
}
