//! Pure `#![no_std]` Git packfile v2 delta encoder and applier (SHA-1 and SHA-256).
//!
//! Produces and verifies RFC-compatible Git delta instruction streams (`gitformat-pack`):
//! - [`apply_delta`] / [`apply_delta_bounded`]: checked Git delta applier with two-pass
//!   allocation defense for large target sizes.
//! - [`encode_tree_delta`] / [`encode_tree_delta_into`]: exact `O(|base| + |target|)`
//!   two-pointer merge-diff over canonical Git binary tree entries (20-byte SHA-1 and
//!   32-byte SHA-256).
//! - [`encode_blob_delta`] / [`encode_blob_delta_with_prepared_into`]: adaptive encoder
//!   combining 8-byte word prefix/suffix trimming, Patience unique-line anchoring (using
//!   a deterministic open-addressing table and 2-hash Bloom pre-filter), and a bounded-chain
//!   8-byte hash matcher accelerated by L1/L2 cache-local Bloom pre-filters.
//! - [`PreparedBase`]: hub-gated (`planned_children >= 2`) reusable inverted index so
//!   multi-child hub bases are indexed once and probed in `O(|target_diff|)` across all
//!   children without re-indexing.

use alloc::vec::Vec;
use core::cmp::Ordering;

use crate::KernelError;
use crate::oid::{HashKind, ObjectKind};

/// Minimum planned delta children required before caching persistent inverted
/// indices on a [`PreparedBase`]. Single-child bases use ephemeral [`DeltaScratch`]
/// matching to avoid unnecessary memory and indexing overhead.
pub const HUB_PREPARED_MIN_CHILDREN: u32 = 2;

/// Maximum bytes copied by a single Git packfile v2 COPY instruction (`2^24 - 1`).
pub const MAX_COPY_CHUNK: usize = 0x00FF_FFFF;

/// Length encoded by Git packfile v2's zero-size-byte COPY shorthand (`65,536`).
pub const COPY_SHORTHAND_LEN: usize = 0x10000;

/// Maximum literal bytes emitted by a single Git packfile v2 INSERT instruction.
pub const MAX_INSERT_CHUNK: usize = 127;

/// Maximum hash-chain entries per bucket in the 8-byte hash matcher.
/// Bounds probe work strictly to `O(1)` per target byte even on all-zero or
/// highly repetitive inputs.
const MAX_HASH_CHAIN: u8 = 8;

/// Maximum linear-probe distance in the deterministic open-addressing line table.
const MAX_LINE_PROBES: usize = 32;

/// Threshold above which [`apply_delta_bounded`] validates instructions in a dry pass
/// before reserving the output buffer.
const TWO_PASS_APPLY_THRESHOLD: usize = 128 * 1024;

/// Sentinel offset in [`LineSlot`] indicating an unoccupied hash slot.
const LINE_EMPTY: u32 = u32::MAX;

/// Sentinel offset in [`LineSlot`] indicating a line fingerprint appeared more than once.
const LINE_DUPLICATE: u32 = u32::MAX - 1;

/// Deterministic operation counters recorded by delta encoders for scaling audits
/// and telemetry.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct DeltaStats {
    /// Bytes matched directly by common prefix and suffix trimming.
    pub prefix_suffix_bytes: usize,
    /// Inverted-index entries built (8-byte hash entries plus line-table insertions).
    pub index_entries_built: usize,
    /// Hash-chain and line-table probes performed while encoding the target.
    pub hash_probes: usize,
    /// Bytes compared during match verification and extension.
    pub byte_comparisons: usize,
    /// Binary tree entries parsed by [`encode_tree_delta_into`].
    pub tree_entries_scanned: usize,
    /// Git delta instructions (`COPY` + `INSERT`) emitted.
    pub emitted_ops: usize,
}

#[inline]
fn try_vec_filled<T: Copy>(len: usize, value: T) -> Result<Vec<T>, KernelError> {
    let mut out = Vec::new();
    out.try_reserve_exact(len)
        .map_err(|_| KernelError::Allocation)?;
    out.resize(len, value);
    Ok(out)
}

#[inline]
fn try_resize_filled<T: Copy>(vec: &mut Vec<T>, len: usize, value: T) -> Result<(), KernelError> {
    if vec.len() < len {
        vec.try_reserve(len - vec.len())
            .map_err(|_| KernelError::Allocation)?;
        vec.resize(len, value);
    }
    Ok(())
}

#[inline]
fn try_push<T>(vec: &mut Vec<T>, value: T) -> Result<(), KernelError> {
    if vec.len() == vec.capacity() {
        vec.try_reserve(1).map_err(|_| KernelError::Allocation)?;
    }
    vec.push(value);
    Ok(())
}

#[inline]
fn try_extend_slice(vec: &mut Vec<u8>, bytes: &[u8]) -> Result<(), KernelError> {
    vec.try_reserve(bytes.len())
        .map_err(|_| KernelError::Allocation)?;
    vec.extend_from_slice(bytes);
    Ok(())
}

/// Safe `#![no_std]` SWAR byte search scanning 8 bytes per iteration.
#[inline]
pub(crate) fn find_byte(haystack: &[u8], needle: u8) -> Option<usize> {
    const LO: u64 = 0x0101_0101_0101_0101;
    const HI: u64 = 0x8080_8080_8080_8080;
    let spread = u64::from(needle).wrapping_mul(LO);
    let (chunks, rem) = haystack.as_chunks::<8>();
    for (idx, chunk) in chunks.iter().enumerate() {
        let v = u64::from_le_bytes(*chunk) ^ spread;
        let hit = v.wrapping_sub(LO) & !v & HI;
        if hit != 0 {
            return Some(idx * 8 + ((hit.trailing_zeros() as usize) >> 3));
        }
    }
    let base = chunks.len() * 8;
    for (i, &b) in rem.iter().enumerate() {
        if b == needle {
            return Some(base + i);
        }
    }
    None
}

#[inline]
fn mix64(mut x: u64) -> u64 {
    x ^= x >> 30;
    x = x.wrapping_mul(0xbf58_476d_1ce4_e5b9);
    x ^= x >> 27;
    x = x.wrapping_mul(0x94d0_49bb_1331_11eb);
    x ^ (x >> 31)
}

#[inline]
fn hash_line(line: &[u8]) -> u64 {
    let mut h: u64 = 0x517c_c1b7_2722_0a95 ^ (line.len() as u64);
    let (chunks, rem) = line.as_chunks::<8>();
    for c in chunks {
        let w = u64::from_le_bytes(*c);
        h = (h.rotate_left(5) ^ w).wrapping_mul(0x517c_c1b7_2722_0a95);
    }
    for &b in rem {
        h = (h.rotate_left(5) ^ u64::from(b)).wrapping_mul(0x517c_c1b7_2722_0a95);
    }
    mix64(h)
}

#[inline]
fn hash8_full(slice: &[u8]) -> u64 {
    let w = u64::from_le_bytes([
        slice[0], slice[1], slice[2], slice[3], slice[4], slice[5], slice[6], slice[7],
    ]);
    w.wrapping_mul(0x9e37_79b9_7f4a_7c15)
}

/// Deterministic open-addressing unique-line hash table (zero `RandomState`,
/// `#![no_std]`, fallible allocation, bounded probe distance).
#[derive(Clone, Copy)]
struct LineSlot {
    hash: u64,
    off: u32,
    len: u32,
}

impl LineSlot {
    const EMPTY: Self = Self {
        hash: 0,
        off: LINE_EMPTY,
        len: 0,
    };
}

#[derive(Default)]
struct LineTable {
    slots: Vec<LineSlot>,
    mask: usize,
    occupied: usize,
    unique_cnt: usize,
}

impl LineTable {
    fn reset(&mut self, initial_entries: usize) -> Result<(), KernelError> {
        let table_len = initial_entries
            .saturating_mul(2)
            .next_power_of_two()
            .clamp(64, 1 << 20);
        if self.slots.len() < table_len {
            self.slots
                .try_reserve(table_len - self.slots.len())
                .map_err(|_| KernelError::Allocation)?;
            self.slots.resize(table_len, LineSlot::EMPTY);
        }
        self.slots[..table_len].fill(LineSlot::EMPTY);
        self.mask = table_len - 1;
        self.occupied = 0;
        self.unique_cnt = 0;
        Ok(())
    }

    fn active_len(&self) -> usize {
        if self.slots.is_empty() {
            0
        } else {
            self.mask + 1
        }
    }

    fn grow(&mut self) -> Result<(), KernelError> {
        let old_len = self.active_len();
        let new_len = old_len.checked_mul(2).ok_or(KernelError::Overflow)?;
        if new_len > (1 << 20) {
            return Ok(());
        }
        let mut new_slots = try_vec_filled(new_len, LineSlot::EMPTY)?;
        let new_mask = new_len - 1;
        let mut new_occupied = 0usize;
        let mut new_unique = 0usize;
        for &slot in &self.slots[..old_len] {
            if slot.off == LINE_EMPTY {
                continue;
            }
            let mut idx = (slot.hash as usize) & new_mask;
            for _ in 0..MAX_LINE_PROBES {
                if new_slots[idx].off == LINE_EMPTY {
                    new_slots[idx] = slot;
                    new_occupied += 1;
                    if slot.off != LINE_DUPLICATE {
                        new_unique += 1;
                    }
                    break;
                }
                idx = (idx + 1) & new_mask;
            }
        }
        self.slots = new_slots;
        self.mask = new_mask;
        self.occupied = new_occupied;
        self.unique_cnt = new_unique;
        Ok(())
    }

    fn insert(&mut self, hash: u64, off: u32, len: u32) -> Result<(), KernelError> {
        if self.occupied.saturating_mul(2) >= self.active_len() && self.active_len() < (1 << 20) {
            self.grow()?;
        }
        let mask = self.mask;
        let mut idx = (hash as usize) & mask;
        for _ in 0..MAX_LINE_PROBES {
            let slot = &mut self.slots[idx];
            if slot.off == LINE_EMPTY {
                *slot = LineSlot { hash, off, len };
                self.occupied += 1;
                self.unique_cnt += 1;
                return Ok(());
            }
            if slot.hash == hash {
                if slot.off != LINE_DUPLICATE {
                    slot.off = LINE_DUPLICATE;
                    self.unique_cnt = self.unique_cnt.saturating_sub(1);
                }
                return Ok(());
            }
            idx = (idx + 1) & mask;
        }
        Ok(())
    }

    #[inline]
    fn get_unique(&self, hash: u64, probes: &mut usize) -> Option<(u32, u32)> {
        if self.slots.is_empty() {
            return None;
        }
        let mask = self.mask;
        let mut idx = (hash as usize) & mask;
        for _ in 0..MAX_LINE_PROBES {
            *probes += 1;
            let slot = self.slots[idx];
            if slot.off == LINE_EMPTY {
                return None;
            }
            if slot.hash == hash {
                return if slot.off == LINE_DUPLICATE {
                    None
                } else {
                    Some((slot.off, slot.len))
                };
            }
            idx = (idx + 1) & mask;
        }
        None
    }

    fn populate_bloom(&self, bloom: &mut [u64], bloom_mask: usize) {
        let len = self.active_len();
        for slot in &self.slots[..len] {
            if slot.off != LINE_EMPTY && slot.off != LINE_DUPLICATE {
                let h = slot.hash;
                let b1 = (h as usize) & bloom_mask;
                let b2 = ((h >> 19) as usize) & bloom_mask;
                bloom[b1 >> 6] |= 1u64 << (b1 & 63);
                bloom[b2 >> 6] |= 1u64 << (b2 & 63);
            }
        }
    }

    fn mem_bytes(&self) -> usize {
        self.slots.capacity() * core::mem::size_of::<LineSlot>()
    }
}

/// Caller-reusable scratch buffers for ephemeral delta encoding calls, avoiding
/// repeated allocations across objects while recording [`DeltaStats`].
#[derive(Default)]
pub struct DeltaScratch {
    head: Vec<u32>,
    next: Vec<u32>,
    counts: Vec<u8>,
    bloom: Vec<u64>,
    line_table: LineTable,
    line_bloom: Vec<u64>,
    last_stats: DeltaStats,
}

impl DeltaScratch {
    pub fn new() -> Self {
        Self::default()
    }

    /// Operation counters captured during the most recent encode call on this scratch.
    pub const fn last_stats(&self) -> DeltaStats {
        self.last_stats
    }
}

struct BaseHashIndex {
    base_len: usize,
    stride: usize,
    mask: usize,
    head: Vec<u32>,
    next: Vec<u32>,
    bloom: Vec<u64>,
    bloom_bit_mask: usize,
}

impl BaseHashIndex {
    fn build(
        base: &[u8],
        counts_scratch: &mut Vec<u8>,
        stats: &mut DeltaStats,
    ) -> Result<Self, KernelError> {
        let stride: usize = if base.len() <= 16 * 1024 {
            4
        } else if base.len() <= 2 * 1024 * 1024 {
            8
        } else {
            16
        };
        let num_entries = (base.len() - 8) / stride + 1;
        let table_size = (num_entries.saturating_mul(2))
            .next_power_of_two()
            .clamp(64, 1 << 20);
        let mask = table_size - 1;

        let use_bloom = table_size >= 4096;
        let bloom_words = if use_bloom {
            (num_entries / 4).next_power_of_two().clamp(64, 8192)
        } else {
            0
        };
        let bloom_bit_mask = (bloom_words * 64).saturating_sub(1);
        let mut bloom = if use_bloom {
            try_vec_filled(bloom_words, 0u64)?
        } else {
            Vec::new()
        };

        let mut head = try_vec_filled(table_size, u32::MAX)?;
        let mut next = try_vec_filled(num_entries, u32::MAX)?;
        try_resize_filled(counts_scratch, table_size, 0u8)?;
        counts_scratch[..table_size].fill(0);

        for (idx, next_slot) in next.iter_mut().enumerate() {
            let off = idx * stride;
            let h = hash8_full(&base[off..off + 8]);
            let slot = ((h >> 32) as usize) & mask;
            if counts_scratch[slot] < MAX_HASH_CHAIN {
                *next_slot = head[slot];
                head[slot] = idx as u32;
                counts_scratch[slot] += 1;
                if use_bloom {
                    let b1 = (h as usize) & bloom_bit_mask;
                    let b2 = ((h >> 17) as usize) & bloom_bit_mask;
                    bloom[b1 >> 6] |= 1u64 << (b1 & 63);
                    bloom[b2 >> 6] |= 1u64 << (b2 & 63);
                }
            }
        }
        stats.index_entries_built = stats.index_entries_built.saturating_add(num_entries);

        Ok(Self {
            base_len: base.len(),
            stride,
            mask,
            head,
            next,
            bloom,
            bloom_bit_mask,
        })
    }

    fn mem_bytes(&self) -> usize {
        self.head.capacity() * 4 + self.next.capacity() * 4 + self.bloom.capacity() * 8
    }
}

struct BaseLineIndex {
    base_len: usize,
    line_table: LineTable,
    line_bloom: Vec<u64>,
    bloom_mask: usize,
}

impl BaseLineIndex {
    fn build(full_base: &[u8], stats: &mut DeltaStats) -> Result<Option<Self>, KernelError> {
        let est_lines = (full_base.len() / 128).clamp(64, 250_000);
        let mut line_table = LineTable::default();
        line_table.reset(est_lines)?;

        let mut pos = 0usize;
        while pos < full_base.len() {
            let nl = find_byte(&full_base[pos..], b'\n').map_or(full_base.len(), |r| pos + r + 1);
            let len = nl - pos;
            if len >= 12 {
                let Ok(g_off) = u32::try_from(pos) else {
                    return Ok(None);
                };
                if g_off >= LINE_DUPLICATE {
                    return Ok(None);
                }
                let Ok(len32) = u32::try_from(len) else {
                    return Ok(None);
                };
                let h = hash_line(&full_base[pos..nl]);
                line_table.insert(h, g_off, len32)?;
                stats.index_entries_built = stats.index_entries_built.saturating_add(1);
            }
            pos = nl;
        }
        if line_table.unique_cnt < 4 {
            return Ok(None);
        }

        let bloom_words = (line_table.unique_cnt / 4)
            .next_power_of_two()
            .clamp(64, 4096);
        let bloom_mask = (bloom_words * 64).saturating_sub(1);
        let mut line_bloom = try_vec_filled(bloom_words, 0u64)?;
        line_table.populate_bloom(&mut line_bloom, bloom_mask);
        Ok(Some(Self {
            base_len: full_base.len(),
            line_table,
            line_bloom,
            bloom_mask,
        }))
    }

    fn mem_bytes(&self) -> usize {
        self.line_table.mem_bytes() + self.line_bloom.capacity() * 8
    }
}

/// Hub-gated reusable inverted index (8-byte hash index and/or Patience unique-line
/// index) cached alongside a base object so multi-child hub bases are indexed once
/// and probed in `O(|target_diff|)` across all children.
///
/// Construct via [`PreparedBase::for_planned_children`] so single-child bases
/// (`planned_children < 2`) automatically skip persistent index allocation.
pub struct PreparedBase {
    enabled: bool,
    indexed_base_len: Option<usize>,
    hash_idx: Option<BaseHashIndex>,
    line_idx: Option<Option<BaseLineIndex>>,
    mem_bytes: usize,
}

impl Default for PreparedBase {
    fn default() -> Self {
        Self::new()
    }
}

impl PreparedBase {
    /// Create an enabled reusable base index (intended for hub bases).
    pub const fn new() -> Self {
        Self {
            enabled: true,
            indexed_base_len: None,
            hash_idx: None,
            line_idx: None,
            mem_bytes: 0,
        }
    }

    /// Create a hub-gated [`PreparedBase`]: caching is enabled if and only if
    /// `planned_children >= HUB_PREPARED_MIN_CHILDREN` (`2`).
    pub const fn for_planned_children(planned_children: u32) -> Self {
        Self {
            enabled: planned_children >= HUB_PREPARED_MIN_CHILDREN,
            indexed_base_len: None,
            hash_idx: None,
            line_idx: None,
            mem_bytes: 0,
        }
    }

    /// Whether persistent index caching is enabled for this base.
    pub const fn is_enabled(&self) -> bool {
        self.enabled
    }

    /// Byte length of the base object for which cached indices were built, if any.
    pub const fn indexed_base_len(&self) -> Option<usize> {
        self.indexed_base_len
    }

    /// Heap bytes retained by cached inverted indices on this base.
    pub const fn mem_bytes(&self) -> usize {
        self.mem_bytes
    }

    /// Whether the 8-byte hash index has been built and cached.
    pub const fn has_hash_index(&self) -> bool {
        self.hash_idx.is_some()
    }

    /// Whether the Patience unique-line index has been built and cached.
    pub const fn has_line_index(&self) -> bool {
        matches!(self.line_idx, Some(Some(_)))
    }

    #[inline]
    fn check_base_len(&self, base_len: usize) -> Result<(), KernelError> {
        if let Some(expected) = self.indexed_base_len
            && expected != base_len
        {
            return Err(KernelError::InvalidPackDelta);
        }
        Ok(())
    }

    fn ensure_hash_idx(
        &mut self,
        base: &[u8],
        counts_scratch: &mut Vec<u8>,
        stats: &mut DeltaStats,
    ) -> Result<&BaseHashIndex, KernelError> {
        self.check_base_len(base.len())?;
        if self.hash_idx.is_none() {
            let built = BaseHashIndex::build(base, counts_scratch, stats)?;
            self.mem_bytes = self.mem_bytes.saturating_add(built.mem_bytes());
            self.indexed_base_len = Some(base.len());
            return Ok(self.hash_idx.insert(built));
        }
        self.hash_idx.as_ref().ok_or(KernelError::InvalidPackDelta)
    }

    fn ensure_line_idx(
        &mut self,
        base: &[u8],
        stats: &mut DeltaStats,
    ) -> Result<Option<&BaseLineIndex>, KernelError> {
        self.check_base_len(base.len())?;
        if self.line_idx.is_none() {
            let built = BaseLineIndex::build(base, stats)?;
            if let Some(ref idx) = built {
                self.mem_bytes = self.mem_bytes.saturating_add(idx.mem_bytes());
            }
            self.indexed_base_len = Some(base.len());
            self.line_idx = Some(built);
        }
        Ok(self.line_idx.as_ref().and_then(Option::as_ref))
    }
}

/// Decode a Git delta header `(source_len, target_len, header_len)` without
/// allocating or applying instructions.
pub fn decode_delta_header(delta: &[u8]) -> Result<(usize, usize, usize), KernelError> {
    let mut cursor = delta;
    let source = read_delta_varint(&mut cursor)?;
    let target = read_delta_varint(&mut cursor)?;
    let source_len = usize::try_from(source).map_err(|_| KernelError::Overflow)?;
    let target_len = usize::try_from(target).map_err(|_| KernelError::Overflow)?;
    let header_len = delta.len() - cursor.len();
    Ok((source_len, target_len, header_len))
}

/// Apply a standard Git packfile v2 delta stream to `base` and return the reconstructed
/// target bytes.
pub fn apply_delta(base: &[u8], delta: &[u8]) -> Result<Vec<u8>, KernelError> {
    apply_delta_bounded(base, delta, usize::MAX)
}

/// Apply a standard Git packfile v2 delta stream to `base`, refusing any declared
/// target length exceeding `max_target_len`.
///
/// Large target lengths (`> 128 KiB`) run a zero-allocation dry-validation pass first
/// so a malformed header cannot force a large upfront reservation.
pub fn apply_delta_bounded(
    base: &[u8],
    delta: &[u8],
    max_target_len: usize,
) -> Result<Vec<u8>, KernelError> {
    let (source_len, target_len, header_len) = decode_delta_header(delta)?;
    if source_len != base.len() {
        return Err(KernelError::InvalidPackDelta);
    }
    if target_len > max_target_len {
        return Err(KernelError::Overflow);
    }
    let body = &delta[header_len..];
    let mut result = Vec::new();
    if target_len > TWO_PASS_APPLY_THRESHOLD {
        walk_delta(base, body, target_len, |_| Ok(()))?;
        result
            .try_reserve_exact(target_len)
            .map_err(|_| KernelError::Allocation)?;
    }
    walk_delta(base, body, target_len, |chunk| {
        try_extend_slice(&mut result, chunk)
    })?;
    Ok(result)
}

fn read_delta_varint(bytes: &mut &[u8]) -> Result<u64, KernelError> {
    let mut value = 0u64;
    let mut shift = 0u32;
    loop {
        let (&byte, rest) = bytes.split_first().ok_or(KernelError::Truncated)?;
        *bytes = rest;
        value = super::append_size_digit(value, byte, shift)?;
        if !super::varint_continues(byte) {
            return Ok(value);
        }
        shift = shift.checked_add(7).ok_or(KernelError::InvalidPackVarint)?;
    }
}

/// Return the nonempty copy size if it fits in the available base suffix.
/// Zero denotes rejection (copy instructions never have an empty size).
fn checked_copy_span(available: u64, size: u64) -> u64 {
    if size <= available { size } else { 0 }
}

#[allow(
    clippy::manual_range_contains,
    reason = "Anneal uses scalar MIR comparisons"
)]
fn insert_opcode(cmd: u8) -> bool {
    (cmd >= 1) & (cmd <= 127)
}

fn walk_delta(
    base: &[u8],
    mut delta: &[u8],
    target_len: usize,
    mut emit: impl FnMut(&[u8]) -> Result<(), KernelError>,
) -> Result<(), KernelError> {
    let mut remaining = target_len;
    while let Some((&cmd, rest)) = delta.split_first() {
        delta = rest;
        let chunk = if cmd & 0x80 != 0 {
            let offset = read_copy_operand(&mut delta, cmd, 4)?;
            let raw_size = read_copy_operand(&mut delta, cmd >> 4, 3)?;
            let size = if raw_size == 0 {
                COPY_SHORTHAND_LEN
            } else {
                raw_size
            };
            let (_, tail) = base
                .split_at_checked(offset)
                .ok_or(KernelError::InvalidPackDelta)?;
            if checked_copy_span(tail.len() as u64, size as u64) == 0 {
                return Err(KernelError::InvalidPackDelta);
            }
            tail.get(..size).ok_or(KernelError::InvalidPackDelta)?
        } else if !insert_opcode(cmd) {
            return Err(KernelError::InvalidPackDelta);
        } else {
            let (literal, tail) = delta
                .split_at_checked(usize::from(cmd))
                .ok_or(KernelError::Truncated)?;
            delta = tail;
            literal
        };
        remaining = remaining
            .checked_sub(chunk.len())
            .ok_or(KernelError::InvalidPackDelta)?;
        emit(chunk)?;
    }
    if remaining != 0 {
        return Err(KernelError::InvalidPackDelta);
    }
    Ok(())
}

fn read_copy_operand(bytes: &mut &[u8], flags: u8, count: u32) -> Result<usize, KernelError> {
    let mut value = 0u32;
    for shift in 0..count {
        if flags & (1 << shift) != 0 {
            let (&byte, rest) = bytes.split_first().ok_or(KernelError::Truncated)?;
            *bytes = rest;
            value |= u32::from(byte) << (shift * 8);
        }
    }
    usize::try_from(value).map_err(|_| KernelError::Overflow)
}

#[inline]
fn write_varint(out: &mut Vec<u8>, mut size: usize) -> Result<(), KernelError> {
    while size >= 0x80 {
        try_push(out, 0x80 | ((size & 0x7F) as u8))?;
        size >>= 7;
    }
    try_push(out, size as u8)
}

/// Coalescing Git packfile v2 delta opcode builder writing into a caller-owned buffer
/// with a hard output-size abort limit and fallible allocation.
struct DeltaBuilder<'a> {
    out: &'a mut Vec<u8>,
    pending_copy_off: usize,
    pending_copy_len: usize,
    limit: usize,
    aborted: bool,
    emitted_ops: usize,
}

impl<'a> DeltaBuilder<'a> {
    fn new(
        out: &'a mut Vec<u8>,
        src_len: usize,
        tgt_len: usize,
        limit: usize,
    ) -> Result<Self, KernelError> {
        out.clear();
        let want = tgt_len.min(limit).clamp(64, 65_536);
        if out.capacity() < want {
            out.try_reserve(want - out.len())
                .map_err(|_| KernelError::Allocation)?;
        }
        write_varint(out, src_len)?;
        write_varint(out, tgt_len)?;
        let aborted = out.len() > limit;
        Ok(Self {
            out,
            pending_copy_off: 0,
            pending_copy_len: 0,
            limit,
            aborted,
            emitted_ops: 0,
        })
    }

    #[inline]
    fn emit_copy(&mut self, off: usize, len: usize) -> Result<(), KernelError> {
        if len == 0 || self.aborted {
            return Ok(());
        }
        if self.pending_copy_len > 0 && self.pending_copy_off + self.pending_copy_len == off {
            self.pending_copy_len += len;
        } else {
            self.flush_copy()?;
            self.pending_copy_off = off;
            self.pending_copy_len = len;
        }
        Ok(())
    }

    #[inline]
    fn flush_copy(&mut self) -> Result<(), KernelError> {
        if self.pending_copy_len == 0 || self.aborted {
            self.pending_copy_len = 0;
            return Ok(());
        }
        let mut off = self.pending_copy_off;
        let mut rem = self.pending_copy_len;
        self.pending_copy_len = 0;

        while rem > 0 {
            let chunk = rem.min(MAX_COPY_CHUNK);
            let Ok(o) = u32::try_from(off) else {
                self.aborted = true;
                return Ok(());
            };
            let op_idx = self.out.len();
            let mut cmd = 0x80u8;
            try_push(self.out, 0)?;

            if (o & 0xFF) != 0 {
                cmd |= 0x01;
                try_push(self.out, (o & 0xFF) as u8)?;
            }
            if ((o >> 8) & 0xFF) != 0 {
                cmd |= 0x02;
                try_push(self.out, ((o >> 8) & 0xFF) as u8)?;
            }
            if ((o >> 16) & 0xFF) != 0 {
                cmd |= 0x04;
                try_push(self.out, ((o >> 16) & 0xFF) as u8)?;
            }
            if ((o >> 24) & 0xFF) != 0 {
                cmd |= 0x08;
                try_push(self.out, ((o >> 24) & 0xFF) as u8)?;
            }

            if chunk != COPY_SHORTHAND_LEN {
                let s = chunk as u32;
                if (s & 0xFF) != 0 {
                    cmd |= 0x10;
                    try_push(self.out, (s & 0xFF) as u8)?;
                }
                if ((s >> 8) & 0xFF) != 0 {
                    cmd |= 0x20;
                    try_push(self.out, ((s >> 8) & 0xFF) as u8)?;
                }
                if ((s >> 16) & 0xFF) != 0 {
                    cmd |= 0x40;
                    try_push(self.out, ((s >> 16) & 0xFF) as u8)?;
                }
            }
            self.out[op_idx] = cmd;
            self.emitted_ops += 1;
            off += chunk;
            rem -= chunk;
            if self.out.len() > self.limit {
                self.aborted = true;
                return Ok(());
            }
        }
        Ok(())
    }

    #[inline]
    fn emit_literal(&mut self, bytes: &[u8]) -> Result<(), KernelError> {
        if bytes.is_empty() || self.aborted {
            return Ok(());
        }
        self.flush_copy()?;
        if self.aborted {
            return Ok(());
        }
        for chunk in bytes.chunks(MAX_INSERT_CHUNK) {
            try_push(self.out, chunk.len() as u8)?;
            try_extend_slice(self.out, chunk)?;
            self.emitted_ops += 1;
            if self.out.len() > self.limit {
                self.aborted = true;
                return Ok(());
            }
        }
        Ok(())
    }

    fn finish(mut self, stats: &mut DeltaStats) -> Result<bool, KernelError> {
        self.flush_copy()?;
        stats.emitted_ops = self.emitted_ops;
        Ok(!self.aborted && self.out.len() <= self.limit)
    }
}

/// Compare two Git tree entry names using canonical Git tree order
/// (directories sort as if followed by `'/'`, non-directories by `'\0'`).
#[inline]
fn cmp_git_tree_name(a: &[u8], a_is_dir: bool, b: &[u8], b_is_dir: bool) -> Ordering {
    let min_len = a.len().min(b.len());
    match a[..min_len].cmp(&b[..min_len]) {
        Ordering::Equal => {
            let ca = if a.len() > min_len {
                a[min_len]
            } else if a_is_dir {
                b'/'
            } else {
                0
            };
            let cb = if b.len() > min_len {
                b[min_len]
            } else if b_is_dir {
                b'/'
            } else {
                0
            };
            ca.cmp(&cb)
        }
        ord => ord,
    }
}

#[inline]
fn parse_next_tree_entry(
    data: &[u8],
    pos: usize,
    oid_len: usize,
) -> Option<(usize, usize, usize, bool)> {
    if pos >= data.len() {
        return None;
    }
    let sp = pos + find_byte(&data[pos..], b' ')?;
    let is_dir = data[pos..sp] == *b"40000" || data[pos..sp] == *b"040000";
    let nul = sp + 1 + find_byte(&data[sp + 1..], 0)?;
    let end = nul.checked_add(1)?.checked_add(oid_len)?;
    if end > data.len() {
        return None;
    }
    Some((sp + 1, nul, end, is_dir))
}

/// Exact `O(|base| + |target|)` merge-diff for canonical Git binary tree objects
/// supporting both 20-byte SHA-1 and 32-byte SHA-256 entry hashes.
///
/// Returns `Ok(None)` if `base` or `target` is empty or the encoded delta exceeds `limit`.
pub fn encode_tree_delta(
    base: &[u8],
    target: &[u8],
    hash: HashKind,
    limit: usize,
) -> Result<Option<Vec<u8>>, KernelError> {
    let mut scratch = DeltaScratch::default();
    let mut out = Vec::new();
    let ok = encode_tree_delta_into(base, target, hash, limit, &mut scratch, &mut out)?;
    Ok(ok.then_some(out))
}

/// Exact `O(|base| + |target|)` merge-diff writing into caller-owned `out` and
/// updating `scratch.last_stats()`.
pub fn encode_tree_delta_into(
    base: &[u8],
    target: &[u8],
    hash: HashKind,
    limit: usize,
    scratch: &mut DeltaScratch,
    out: &mut Vec<u8>,
) -> Result<bool, KernelError> {
    scratch.last_stats = DeltaStats::default();
    if base.is_empty() || target.is_empty() {
        return Ok(false);
    }
    let oid_len = hash.byte_len();
    let mut builder = DeltaBuilder::new(out, base.len(), target.len(), limit)?;
    if builder.aborted {
        return Ok(false);
    }

    let mut bi = 0usize;
    let mut ti = 0usize;
    let mut entries_scanned = 0usize;

    let mut cur_b = parse_next_tree_entry(base, bi, oid_len);
    let mut cur_t = parse_next_tree_entry(target, ti, oid_len);
    if cur_b.is_some() {
        entries_scanned += 1;
    }
    if cur_t.is_some() {
        entries_scanned += 1;
    }

    while let (Some((bn_s, bn_e, b_end, b_dir)), Some((tn_s, tn_e, t_end, t_dir))) = (cur_b, cur_t)
    {
        match cmp_git_tree_name(&base[bn_s..bn_e], b_dir, &target[tn_s..tn_e], t_dir) {
            Ordering::Equal => {
                scratch.last_stats.byte_comparisons = scratch
                    .last_stats
                    .byte_comparisons
                    .saturating_add(t_end - ti);
                if base[bi..b_end] == target[ti..t_end] {
                    builder.emit_copy(bi, b_end - bi)?;
                } else if base[bi..=bn_e] == target[ti..=tn_e] {
                    // Same mode + name + NUL: copy header and insert only changed OID bytes.
                    builder.emit_copy(bi, bn_e + 1 - bi)?;
                    builder.emit_literal(&target[tn_e + 1..t_end])?;
                } else {
                    builder.emit_literal(&target[ti..t_end])?;
                }
                bi = b_end;
                ti = t_end;
                cur_b = parse_next_tree_entry(base, bi, oid_len);
                cur_t = parse_next_tree_entry(target, ti, oid_len);
                if cur_b.is_some() {
                    entries_scanned += 1;
                }
                if cur_t.is_some() {
                    entries_scanned += 1;
                }
            }
            Ordering::Less => {
                bi = b_end;
                cur_b = parse_next_tree_entry(base, bi, oid_len);
                if cur_b.is_some() {
                    entries_scanned += 1;
                }
            }
            Ordering::Greater => {
                builder.emit_literal(&target[ti..t_end])?;
                ti = t_end;
                cur_t = parse_next_tree_entry(target, ti, oid_len);
                if cur_t.is_some() {
                    entries_scanned += 1;
                }
            }
        }
        if builder.aborted {
            scratch.last_stats.tree_entries_scanned = entries_scanned;
            return Ok(false);
        }
    }

    if ti < target.len() {
        builder.emit_literal(&target[ti..])?;
    }
    scratch.last_stats.tree_entries_scanned = entries_scanned;
    builder.finish(&mut scratch.last_stats)
}

#[inline]
fn common_prefix(a: &[u8], b: &[u8]) -> usize {
    let n = a.len().min(b.len());
    let mut i = 0usize;
    while i + 8 <= n {
        let wa = u64::from_le_bytes([
            a[i],
            a[i + 1],
            a[i + 2],
            a[i + 3],
            a[i + 4],
            a[i + 5],
            a[i + 6],
            a[i + 7],
        ]);
        let wb = u64::from_le_bytes([
            b[i],
            b[i + 1],
            b[i + 2],
            b[i + 3],
            b[i + 4],
            b[i + 5],
            b[i + 6],
            b[i + 7],
        ]);
        if wa != wb {
            return i + ((wa ^ wb).trailing_zeros() as usize >> 3);
        }
        i += 8;
    }
    while i < n && a[i] == b[i] {
        i += 1;
    }
    i
}

#[inline]
fn common_suffix(a: &[u8], b: &[u8], pre: usize) -> usize {
    let max_s = (a.len() - pre).min(b.len() - pre);
    let mut s = 0usize;
    while s + 8 <= max_s {
        let ai = a.len() - s - 8;
        let bi = b.len() - s - 8;
        let wa = u64::from_le_bytes([
            a[ai],
            a[ai + 1],
            a[ai + 2],
            a[ai + 3],
            a[ai + 4],
            a[ai + 5],
            a[ai + 6],
            a[ai + 7],
        ]);
        let wb = u64::from_le_bytes([
            b[bi],
            b[bi + 1],
            b[bi + 2],
            b[bi + 3],
            b[bi + 4],
            b[bi + 5],
            b[bi + 6],
            b[bi + 7],
        ]);
        if wa != wb {
            return s + ((wa ^ wb).leading_zeros() as usize >> 3);
        }
        s += 8;
    }
    while s < max_s && a[a.len() - 1 - s] == b[b.len() - 1 - s] {
        s += 1;
    }
    s
}

/// Dispatch to exact tree merge-diff or adaptive blob/commit delta encoder.
pub fn encode_delta(
    kind: ObjectKind,
    hash: HashKind,
    base: &[u8],
    target: &[u8],
    limit: usize,
) -> Result<Option<Vec<u8>>, KernelError> {
    let mut scratch = DeltaScratch::default();
    let mut out = Vec::new();
    let ok = encode_delta_with_prepared_into(
        kind,
        hash,
        base,
        None,
        target,
        limit,
        &mut scratch,
        &mut out,
    )?;
    Ok(ok.then_some(out))
}

/// Dispatch to exact tree merge-diff or adaptive blob/commit delta encoder
/// using a hub-gated [`PreparedBase`] inverted index and caller-owned [`DeltaScratch`].
#[allow(clippy::too_many_arguments)]
pub fn encode_delta_with_prepared_into(
    kind: ObjectKind,
    hash: HashKind,
    base: &[u8],
    prepared: Option<&mut PreparedBase>,
    target: &[u8],
    limit: usize,
    scratch: &mut DeltaScratch,
    out: &mut Vec<u8>,
) -> Result<bool, KernelError> {
    if kind == ObjectKind::Tree && encode_tree_delta_into(base, target, hash, limit, scratch, out)?
    {
        return Ok(true);
    }
    encode_blob_delta_with_prepared_into(base, prepared, target, limit, scratch, out)
}

/// Adaptive Git packfile v2 delta encoder for blobs, commits, tags, and non-canonical trees.
pub fn encode_blob_delta(
    base: &[u8],
    target: &[u8],
    limit: usize,
) -> Result<Option<Vec<u8>>, KernelError> {
    let mut scratch = DeltaScratch::default();
    let mut out = Vec::new();
    let ok =
        encode_blob_delta_with_prepared_into(base, None, target, limit, &mut scratch, &mut out)?;
    Ok(ok.then_some(out))
}

/// Adaptive Git packfile v2 blob delta encoder using an optional hub-gated
/// [`PreparedBase`] inverted index and reusable [`DeltaScratch`].
pub fn encode_blob_delta_with_prepared_into(
    base: &[u8],
    prepared: Option<&mut PreparedBase>,
    target: &[u8],
    limit: usize,
    scratch: &mut DeltaScratch,
    out: &mut Vec<u8>,
) -> Result<bool, KernelError> {
    encode_blob_delta_impl(base, prepared, target, limit, true, scratch, out)
}

/// Adaptive blob delta encoder with an explicit Bloom pre-filter toggle for parity testing.
pub fn encode_blob_delta_with_options_into(
    base: &[u8],
    prepared: Option<&mut PreparedBase>,
    target: &[u8],
    limit: usize,
    use_bloom: bool,
    scratch: &mut DeltaScratch,
    out: &mut Vec<u8>,
) -> Result<bool, KernelError> {
    encode_blob_delta_impl(base, prepared, target, limit, use_bloom, scratch, out)
}

fn encode_blob_delta_impl(
    base: &[u8],
    prepared: Option<&mut PreparedBase>,
    target: &[u8],
    limit: usize,
    use_bloom: bool,
    scratch: &mut DeltaScratch,
    out: &mut Vec<u8>,
) -> Result<bool, KernelError> {
    scratch.last_stats = DeltaStats::default();
    if let Some(prep) = prepared.as_deref() {
        prep.check_base_len(base.len())?;
    }
    if base.len() < 16 || target.is_empty() {
        return Ok(false);
    }
    // Enforce hub-gating: non-enabled PreparedBase falls back to ephemeral DeltaScratch.
    let mut active_prepared = prepared.filter(|p| p.is_enabled());

    let pre = common_prefix(base, target);
    let suf = common_suffix(base, target, pre);
    scratch.last_stats.prefix_suffix_bytes = pre.saturating_add(suf);

    let t_mid_start = pre;
    let t_mid_end = target.len() - suf;
    let b_mid_start = pre;
    let b_mid_end = base.len() - suf;

    let use_line_anchored = t_mid_start < t_mid_end
        && (b_mid_end - b_mid_start) >= 32 * 1024
        && (t_mid_end - t_mid_start) >= 32 * 1024
        && is_newline_rich(&target[t_mid_start..t_mid_end]);

    if use_line_anchored {
        let t_mid = &target[t_mid_start..t_mid_end];
        {
            let mut builder = DeltaBuilder::new(out, base.len(), target.len(), limit)?;
            if !builder.aborted {
                if pre >= 8 {
                    builder.emit_copy(0, pre)?;
                } else if pre > 0 {
                    builder.emit_literal(&target[..pre])?;
                }
                let ok = if use_bloom && let Some(prep) = active_prepared.as_deref_mut() {
                    if let Some(lidx) = prep.ensure_line_idx(base, &mut scratch.last_stats)? {
                        encode_line_anchored_with_index(
                            base,
                            b_mid_start,
                            b_mid_end,
                            t_mid,
                            lidx,
                            &mut builder,
                            scratch,
                        )?
                    } else {
                        false
                    }
                } else {
                    encode_line_anchored_scratch(
                        base,
                        b_mid_start,
                        b_mid_end,
                        t_mid,
                        &mut builder,
                        use_bloom,
                        scratch,
                    )?
                };
                if ok {
                    if suf >= 8 {
                        builder.emit_copy(base.len() - suf, suf)?;
                    } else if suf > 0 {
                        builder.emit_literal(&target[target.len() - suf..])?;
                    }
                    return builder.finish(&mut scratch.last_stats);
                }
            }
        }
        // Fallback to bounded-chain hash matcher when unique-line anchoring did not cover enough.
        let mut fb = DeltaBuilder::new(out, base.len(), target.len(), limit)?;
        if fb.aborted {
            return Ok(false);
        }
        if pre >= 8 {
            fb.emit_copy(0, pre)?;
        } else if pre > 0 {
            fb.emit_literal(&target[..pre])?;
        }
        if use_bloom
            && base.len() <= 2 * 1024 * 1024
            && let Some(prep) = active_prepared.as_deref_mut()
        {
            let hidx = prep.ensure_hash_idx(base, &mut scratch.counts, &mut scratch.last_stats)?;
            encode_hash_span_with_index(base, hidx, t_mid, &mut fb, &mut scratch.last_stats)?;
        } else {
            encode_hash_span_scratch(base, 0, t_mid, &mut fb, use_bloom, scratch)?;
        }
        if suf >= 8 {
            fb.emit_copy(base.len() - suf, suf)?;
        } else if suf > 0 {
            fb.emit_literal(&target[target.len() - suf..])?;
        }
        return fb.finish(&mut scratch.last_stats);
    }

    let mut builder = DeltaBuilder::new(out, base.len(), target.len(), limit)?;
    if builder.aborted {
        return Ok(false);
    }
    if pre >= 8 {
        builder.emit_copy(0, pre)?;
    } else if pre > 0 {
        builder.emit_literal(&target[..pre])?;
    }

    if t_mid_start < t_mid_end {
        let t_mid = &target[t_mid_start..t_mid_end];
        let b_mid = &base[b_mid_start..b_mid_end];

        if b_mid.len() < 16 {
            if base.len() >= 32 && t_mid.len() >= 16 && base.len() <= 512 * 1024 {
                if use_bloom && let Some(prep) = active_prepared.as_deref_mut() {
                    if let Some(ref hidx) = prep.hash_idx {
                        encode_hash_span_with_index(
                            base,
                            hidx,
                            t_mid,
                            &mut builder,
                            &mut scratch.last_stats,
                        )?;
                    } else if t_mid.len() <= 256 && base.len() > 16 * 1024 {
                        let s = b_mid_start.saturating_sub(4096);
                        let e = (b_mid_end + 4096).min(base.len());
                        encode_hash_span_scratch(
                            &base[s..e],
                            s,
                            t_mid,
                            &mut builder,
                            use_bloom,
                            scratch,
                        )?;
                    } else {
                        let hidx = prep.ensure_hash_idx(
                            base,
                            &mut scratch.counts,
                            &mut scratch.last_stats,
                        )?;
                        encode_hash_span_with_index(
                            base,
                            hidx,
                            t_mid,
                            &mut builder,
                            &mut scratch.last_stats,
                        )?;
                    }
                } else {
                    encode_hash_span_scratch(base, 0, t_mid, &mut builder, use_bloom, scratch)?;
                }
            } else {
                builder.emit_literal(t_mid)?;
            }
        } else if use_bloom
            && base.len() <= 256 * 1024
            && let Some(prep) = active_prepared
        {
            if let Some(ref hidx) = prep.hash_idx {
                encode_hash_span_with_index(
                    base,
                    hidx,
                    t_mid,
                    &mut builder,
                    &mut scratch.last_stats,
                )?;
            } else if t_mid.len() <= 256 && b_mid.len() <= 1024 && base.len() > 16 * 1024 {
                let s = b_mid_start.saturating_sub(4096);
                let e = (b_mid_end + 4096).min(base.len());
                encode_hash_span_scratch(&base[s..e], s, t_mid, &mut builder, use_bloom, scratch)?;
            } else {
                let hidx =
                    prep.ensure_hash_idx(base, &mut scratch.counts, &mut scratch.last_stats)?;
                encode_hash_span_with_index(
                    base,
                    hidx,
                    t_mid,
                    &mut builder,
                    &mut scratch.last_stats,
                )?;
            }
        } else {
            // Non-hub (single-child) or huge base: when prefix+suffix already matched >75%
            // of `base`, index only the local edited neighborhood (`+-8 KiB`).
            let (win_base, win_off) = if base.len() > 16 * 1024
                && (base.len() > 256 * 1024
                    || (b_mid.len().saturating_mul(4) < base.len()
                        && t_mid.len().saturating_mul(4) < base.len()))
            {
                let pad = if base.len() <= 256 * 1024 { 8192 } else { 4096 };
                let s = b_mid_start.saturating_sub(pad);
                let e = (b_mid_end + pad).min(base.len());
                (&base[s..e], s)
            } else {
                (base, 0usize)
            };
            encode_hash_span_scratch(win_base, win_off, t_mid, &mut builder, use_bloom, scratch)?;
        }
    }

    if suf >= 8 {
        builder.emit_copy(base.len() - suf, suf)?;
    } else if suf > 0 {
        builder.emit_literal(&target[target.len() - suf..])?;
    }

    builder.finish(&mut scratch.last_stats)
}

#[inline]
fn is_newline_rich(data: &[u8]) -> bool {
    let probe = &data[..data.len().min(8192)];
    let nl = probe.iter().filter(|&&b| b == b'\n').count();
    let nul = probe.iter().filter(|&&b| b == 0).count();
    nul == 0 && nl >= 4
}

fn encode_line_anchored_with_index(
    full_base: &[u8],
    b_start: usize,
    b_end: usize,
    t_mid: &[u8],
    lidx: &BaseLineIndex,
    builder: &mut DeltaBuilder<'_>,
    scratch: &mut DeltaScratch,
) -> Result<bool, KernelError> {
    if lidx.base_len != full_base.len() {
        return Err(KernelError::InvalidPackDelta);
    }
    let mut t_pos = 0usize;
    let mut unenc_start = 0usize;
    let mut last_base_anchor = b_start;
    let mut matched_bytes = 0usize;
    let bloom_mask = lidx.bloom_mask;
    let line_bloom = &lidx.line_bloom;

    while t_pos < t_mid.len() && !builder.aborted {
        let t_nl = find_byte(&t_mid[t_pos..], b'\n').map_or(t_mid.len(), |r| t_pos + r + 1);
        let t_len = t_nl - t_pos;

        let mut found: Option<usize> = None;
        if t_len >= 12 {
            let h = hash_line(&t_mid[t_pos..t_nl]);
            let b1 = (h as usize) & bloom_mask;
            let b2 = ((h >> 19) as usize) & bloom_mask;
            if (line_bloom[b1 >> 6] & (1u64 << (b1 & 63))) != 0
                && (line_bloom[b2 >> 6] & (1u64 << (b2 & 63))) != 0
                && let Some((off32, len32)) = lidx
                    .line_table
                    .get_unique(h, &mut scratch.last_stats.hash_probes)
                && len32 as usize == t_len
            {
                let off = off32 as usize;
                scratch.last_stats.byte_comparisons =
                    scratch.last_stats.byte_comparisons.saturating_add(t_len);
                if off + t_len <= full_base.len()
                    && full_base[off..off + t_len] == t_mid[t_pos..t_nl]
                {
                    found = Some(off);
                }
            }
        }

        if let Some(mut m_off) = found {
            let mut m_t = t_pos;
            while m_t > unenc_start && m_off > 0 && full_base[m_off - 1] == t_mid[m_t - 1] {
                m_t -= 1;
                m_off -= 1;
            }
            let back_ext = t_pos - m_t;
            let mut m_len = t_len + back_ext;
            let fwd = common_prefix(&full_base[m_off + m_len..], &t_mid[m_t + m_len..]);
            m_len += fwd;
            scratch.last_stats.byte_comparisons = scratch
                .last_stats
                .byte_comparisons
                .saturating_add(back_ext + fwd);
            matched_bytes += m_len;

            if m_t > unenc_start {
                emit_refined_gap(
                    full_base,
                    last_base_anchor,
                    m_off,
                    &t_mid[unenc_start..m_t],
                    builder,
                    true,
                    scratch,
                )?;
            }

            builder.emit_copy(m_off, m_len)?;
            last_base_anchor = m_off + m_len;
            t_pos = m_t + m_len;
            unenc_start = t_pos;
        } else {
            t_pos = t_nl;
        }
    }

    if unenc_start < t_mid.len() && !builder.aborted {
        emit_refined_gap(
            full_base,
            last_base_anchor,
            b_end,
            &t_mid[unenc_start..],
            builder,
            true,
            scratch,
        )?;
    }
    Ok(!builder.aborted
        && (matched_bytes * 5 >= t_mid.len() || builder.out.len() * 2 < t_mid.len()))
}

fn encode_line_anchored_scratch(
    full_base: &[u8],
    b_start: usize,
    b_end: usize,
    t_mid: &[u8],
    builder: &mut DeltaBuilder<'_>,
    use_bloom: bool,
    scratch: &mut DeltaScratch,
) -> Result<bool, KernelError> {
    let b_slice = &full_base[b_start..b_end];
    let est_lines = (b_slice.len() / 128).clamp(64, 250_000);
    scratch.line_table.reset(est_lines)?;

    let mut pos = 0usize;
    while pos < b_slice.len() {
        let nl = find_byte(&b_slice[pos..], b'\n').map_or(b_slice.len(), |r| pos + r + 1);
        let len = nl - pos;
        if len >= 12 {
            let Ok(g_off) = u32::try_from(b_start + pos) else {
                return Ok(false);
            };
            if g_off >= LINE_DUPLICATE {
                return Ok(false);
            }
            let Ok(len32) = u32::try_from(len) else {
                return Ok(false);
            };
            let h = hash_line(&b_slice[pos..nl]);
            scratch.line_table.insert(h, g_off, len32)?;
            scratch.last_stats.index_entries_built =
                scratch.last_stats.index_entries_built.saturating_add(1);
        }
        pos = nl;
    }

    if scratch.line_table.unique_cnt < 4 {
        return Ok(false);
    }

    let bloom_words = if use_bloom {
        (scratch.line_table.unique_cnt / 4)
            .next_power_of_two()
            .clamp(64, 4096)
    } else {
        0
    };
    let bloom_mask = (bloom_words * 64).saturating_sub(1);
    if use_bloom {
        try_resize_filled(&mut scratch.line_bloom, bloom_words, 0u64)?;
        scratch.line_bloom[..bloom_words].fill(0);
        scratch
            .line_table
            .populate_bloom(&mut scratch.line_bloom[..bloom_words], bloom_mask);
    }

    let mut t_pos = 0usize;
    let mut unenc_start = 0usize;
    let mut last_base_anchor = b_start;
    let mut matched_bytes = 0usize;

    while t_pos < t_mid.len() && !builder.aborted {
        let t_nl = find_byte(&t_mid[t_pos..], b'\n').map_or(t_mid.len(), |r| t_pos + r + 1);
        let t_len = t_nl - t_pos;

        let mut found: Option<usize> = None;
        if t_len >= 12 {
            let h = hash_line(&t_mid[t_pos..t_nl]);
            let may_hit = if use_bloom {
                let b1 = (h as usize) & bloom_mask;
                let b2 = ((h >> 19) as usize) & bloom_mask;
                (scratch.line_bloom[b1 >> 6] & (1u64 << (b1 & 63))) != 0
                    && (scratch.line_bloom[b2 >> 6] & (1u64 << (b2 & 63))) != 0
            } else {
                true
            };
            if may_hit
                && let Some((off32, len32)) = scratch
                    .line_table
                    .get_unique(h, &mut scratch.last_stats.hash_probes)
                && len32 as usize == t_len
            {
                let off = off32 as usize;
                scratch.last_stats.byte_comparisons =
                    scratch.last_stats.byte_comparisons.saturating_add(t_len);
                if off + t_len <= full_base.len()
                    && full_base[off..off + t_len] == t_mid[t_pos..t_nl]
                {
                    found = Some(off);
                }
            }
        }

        if let Some(mut m_off) = found {
            let mut m_t = t_pos;
            while m_t > unenc_start && m_off > 0 && full_base[m_off - 1] == t_mid[m_t - 1] {
                m_t -= 1;
                m_off -= 1;
            }
            let back_ext = t_pos - m_t;
            let mut m_len = t_len + back_ext;
            let fwd = common_prefix(&full_base[m_off + m_len..], &t_mid[m_t + m_len..]);
            m_len += fwd;
            scratch.last_stats.byte_comparisons = scratch
                .last_stats
                .byte_comparisons
                .saturating_add(back_ext + fwd);
            matched_bytes += m_len;

            if m_t > unenc_start {
                emit_refined_gap(
                    full_base,
                    last_base_anchor,
                    m_off,
                    &t_mid[unenc_start..m_t],
                    builder,
                    use_bloom,
                    scratch,
                )?;
            }

            builder.emit_copy(m_off, m_len)?;
            last_base_anchor = m_off + m_len;
            t_pos = m_t + m_len;
            unenc_start = t_pos;
        } else {
            t_pos = t_nl;
        }
    }

    if unenc_start < t_mid.len() && !builder.aborted {
        emit_refined_gap(
            full_base,
            last_base_anchor,
            b_end,
            &t_mid[unenc_start..],
            builder,
            use_bloom,
            scratch,
        )?;
    }
    Ok(!builder.aborted
        && (matched_bytes * 5 >= t_mid.len() || builder.out.len() * 2 < t_mid.len()))
}

/// Refine an unmatched gap between Patience line anchors using a base window
/// strictly proportional to `gap.len()`, keeping cumulative gap indexing `O(|target|)`.
fn emit_refined_gap(
    full_base: &[u8],
    anchor_a: usize,
    anchor_b: usize,
    gap: &[u8],
    builder: &mut DeltaBuilder<'_>,
    use_bloom: bool,
    scratch: &mut DeltaScratch,
) -> Result<(), KernelError> {
    if gap.len() < 48 {
        return builder.emit_literal(gap);
    }
    let pad = gap.len().saturating_mul(2).clamp(256, 8192);
    let lo = anchor_a.min(anchor_b).saturating_sub(pad);
    let hi_raw = anchor_a
        .max(anchor_b)
        .saturating_add(pad)
        .min(full_base.len());
    let max_win = gap.len().saturating_mul(4).clamp(512, 2 * 1024 * 1024);
    let hi = hi_raw.min(lo.saturating_add(max_win)).min(full_base.len());
    if hi <= lo + 16 {
        return builder.emit_literal(gap);
    }
    encode_hash_span_scratch(&full_base[lo..hi], lo, gap, builder, use_bloom, scratch)
}

fn encode_hash_span_with_index(
    base: &[u8],
    idx: &BaseHashIndex,
    target: &[u8],
    builder: &mut DeltaBuilder<'_>,
    stats: &mut DeltaStats,
) -> Result<(), KernelError> {
    if idx.base_len != base.len() {
        return Err(KernelError::InvalidPackDelta);
    }
    if base.len() < 16 || target.len() < 12 {
        return builder.emit_literal(target);
    }
    let use_bloom = !idx.bloom.is_empty();
    let bloom = &idx.bloom;
    let bloom_bit_mask = idx.bloom_bit_mask;
    let head = &idx.head;
    let next = &idx.next;
    let mask = idx.mask;
    let stride = idx.stride;

    let mut t_pos = 0usize;
    let mut unenc_start = 0usize;
    let t_end = target.len();

    while t_pos + 8 <= t_end && !builder.aborted {
        let h = hash8_full(&target[t_pos..t_pos + 8]);
        if use_bloom {
            let b1 = (h as usize) & bloom_bit_mask;
            let b2 = ((h >> 17) as usize) & bloom_bit_mask;
            if (bloom[b1 >> 6] & (1u64 << (b1 & 63))) == 0
                || (bloom[b2 >> 6] & (1u64 << (b2 & 63))) == 0
            {
                t_pos += 1;
                continue;
            }
        }
        let slot = ((h >> 32) as usize) & mask;
        let mut cur = head[slot];
        if cur == u32::MAX {
            t_pos += 1;
            continue;
        }

        let mut best_off = 0usize;
        let mut best_t = t_pos;
        let mut best_len = 0usize;

        while cur != u32::MAX {
            stats.hash_probes = stats.hash_probes.saturating_add(1);
            let b_off = (cur as usize).saturating_mul(stride);
            if b_off.saturating_add(8) > base.len() {
                cur = next[cur as usize];
                continue;
            }
            stats.byte_comparisons = stats.byte_comparisons.saturating_add(8);
            if base[b_off..b_off + 8] == target[t_pos..t_pos + 8] {
                let mut back = 0usize;
                let max_back = (t_pos - unenc_start).min(b_off);
                while back < max_back && base[b_off - 1 - back] == target[t_pos - 1 - back] {
                    back += 1;
                }
                let fwd = common_prefix(&base[b_off + 8..], &target[t_pos + 8..]);
                stats.byte_comparisons = stats.byte_comparisons.saturating_add(back + fwd);
                let total = back + 8 + fwd;
                if total > best_len {
                    best_len = total;
                    best_off = b_off - back;
                    best_t = t_pos - back;
                    if total >= 256 {
                        break;
                    }
                }
            }
            cur = next[cur as usize];
        }

        if best_len >= 9 {
            if best_t > unenc_start {
                builder.emit_literal(&target[unenc_start..best_t])?;
            }
            builder.emit_copy(best_off, best_len)?;
            t_pos = best_t + best_len;
            unenc_start = t_pos;
        } else {
            t_pos += 1;
        }
    }

    if unenc_start < t_end && !builder.aborted {
        builder.emit_literal(&target[unenc_start..t_end])?;
    }
    Ok(())
}

fn encode_hash_span_scratch(
    base: &[u8],
    base_global_off: usize,
    target: &[u8],
    builder: &mut DeltaBuilder<'_>,
    allow_bloom: bool,
    scratch: &mut DeltaScratch,
) -> Result<(), KernelError> {
    if base.len() < 16 || target.len() < 12 {
        return builder.emit_literal(target);
    }

    let stride: usize = if base.len() <= 16 * 1024 {
        4
    } else if base.len() <= 2 * 1024 * 1024 {
        8
    } else {
        16
    };
    let num_entries = (base.len() - 8) / stride + 1;
    let table_size = (num_entries.saturating_mul(2))
        .next_power_of_two()
        .clamp(64, 1 << 20);
    let mask = table_size - 1;

    let use_bloom = allow_bloom && table_size >= 4096;
    let bloom_words = if use_bloom {
        (num_entries / 4).next_power_of_two().clamp(64, 8192)
    } else {
        0
    };
    let bloom_bit_mask = (bloom_words * 64).saturating_sub(1);
    if use_bloom {
        try_resize_filled(&mut scratch.bloom, bloom_words, 0u64)?;
        scratch.bloom[..bloom_words].fill(0);
    }

    try_resize_filled(&mut scratch.head, table_size, u32::MAX)?;
    scratch.head[..table_size].fill(u32::MAX);
    try_resize_filled(&mut scratch.next, num_entries, u32::MAX)?;
    try_resize_filled(&mut scratch.counts, table_size, 0u8)?;
    scratch.counts[..table_size].fill(0);

    let head = &mut scratch.head[..table_size];
    let next = &mut scratch.next[..num_entries];
    let counts = &mut scratch.counts[..table_size];
    let bloom = &mut scratch.bloom[..bloom_words];

    for (idx, next_slot) in next.iter_mut().enumerate() {
        let off = idx * stride;
        let h = hash8_full(&base[off..off + 8]);
        let slot = ((h >> 32) as usize) & mask;
        if counts[slot] < MAX_HASH_CHAIN {
            *next_slot = head[slot];
            head[slot] = idx as u32;
            counts[slot] += 1;
            if use_bloom {
                let b1 = (h as usize) & bloom_bit_mask;
                let b2 = ((h >> 17) as usize) & bloom_bit_mask;
                bloom[b1 >> 6] |= 1u64 << (b1 & 63);
                bloom[b2 >> 6] |= 1u64 << (b2 & 63);
            }
        }
    }
    scratch.last_stats.index_entries_built = scratch
        .last_stats
        .index_entries_built
        .saturating_add(num_entries);

    let mut t_pos = 0usize;
    let mut unenc_start = 0usize;
    let t_end = target.len();

    while t_pos + 8 <= t_end && !builder.aborted {
        let h = hash8_full(&target[t_pos..t_pos + 8]);
        if use_bloom {
            let b1 = (h as usize) & bloom_bit_mask;
            let b2 = ((h >> 17) as usize) & bloom_bit_mask;
            if (bloom[b1 >> 6] & (1u64 << (b1 & 63))) == 0
                || (bloom[b2 >> 6] & (1u64 << (b2 & 63))) == 0
            {
                t_pos += 1;
                continue;
            }
        }
        let slot = ((h >> 32) as usize) & mask;
        let mut cur = head[slot];
        if cur == u32::MAX {
            t_pos += 1;
            continue;
        }

        let mut best_off = 0usize;
        let mut best_t = t_pos;
        let mut best_len = 0usize;

        while cur != u32::MAX {
            scratch.last_stats.hash_probes = scratch.last_stats.hash_probes.saturating_add(1);
            let b_off = (cur as usize) * stride;
            scratch.last_stats.byte_comparisons =
                scratch.last_stats.byte_comparisons.saturating_add(8);
            if base[b_off..b_off + 8] == target[t_pos..t_pos + 8] {
                let mut back = 0usize;
                let max_back = (t_pos - unenc_start).min(b_off);
                while back < max_back && base[b_off - 1 - back] == target[t_pos - 1 - back] {
                    back += 1;
                }
                let fwd = common_prefix(&base[b_off + 8..], &target[t_pos + 8..]);
                scratch.last_stats.byte_comparisons = scratch
                    .last_stats
                    .byte_comparisons
                    .saturating_add(back + fwd);
                let total = back + 8 + fwd;
                if total > best_len {
                    best_len = total;
                    best_off = b_off - back;
                    best_t = t_pos - back;
                    if total >= 256 {
                        break;
                    }
                }
            }
            cur = next[cur as usize];
        }

        if best_len >= 9 {
            if best_t > unenc_start {
                builder.emit_literal(&target[unenc_start..best_t])?;
            }
            builder.emit_copy(base_global_off + best_off, best_len)?;
            t_pos = best_t + best_len;
            unenc_start = t_pos;
        } else {
            t_pos += 1;
        }
    }

    if unenc_start < t_end && !builder.aborted {
        builder.emit_literal(&target[unenc_start..t_end])?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    #[test]
    fn formal_copy_insert_vectors_and_operand_framing() -> Result<(), &'static str> {
        for line in include_str!("../../../../formal/spec/model-vectors.txt").lines() {
            if let Some(row) = line.strip_prefix("pack-insert ") {
                let (cmd, result) = row.split_once(' ').ok_or("invalid vector")?;
                assert_eq!(
                    insert_opcode(cmd.parse().map_err(|_| "fixture failed")?),
                    result == "true"
                );
            }
            if let Some(row) = line.strip_prefix("pack-copy ") {
                let fields: Vec<_> = row.split_whitespace().collect();
                let offset: u64 = fields[0].parse().map_err(|_| "fixture failed")?;
                let raw: u64 = fields[1].parse().map_err(|_| "fixture failed")?;
                let size = if raw == 0 { 65536 } else { raw };
                assert_eq!(
                    checked_copy_span(65536 - offset, size) != 0,
                    fields[2] == "true"
                );
            }
        }
        for count in [3, 4] {
            for flags in 0..=255u8 {
                let input = [0x13, 0x27, 0x49, 0x83, 0xaa];
                let mut cursor = input.as_slice();
                let mut expected = 0usize;
                let mut consumed = 0;
                for shift in 0..count {
                    if flags & (1 << shift) != 0 {
                        expected += usize::from(input[consumed]) * (1usize << (8 * shift));
                        consumed += 1;
                    }
                }
                assert_eq!(read_copy_operand(&mut cursor, flags, count), Ok(expected));
                assert_eq!(cursor, &input[consumed..]);
                for len in 0..consumed {
                    assert_eq!(
                        read_copy_operand(&mut &input[..len], flags, count),
                        Err(KernelError::Truncated)
                    );
                }
            }
        }
        Ok(())
    }

    #[test]
    fn header_lengths_and_exact_application() -> Result<(), &'static str> {
        for source in [0, 1, 127, 128, 16383, 16384, 65536, u64::MAX] {
            for target in [0, 1, 127, 128, 65536, u64::MAX] {
                let mut bytes = Vec::new();
                write_varint(&mut bytes, source as usize).map_err(|_| "fixture failed")?;
                write_varint(&mut bytes, target as usize).map_err(|_| "fixture failed")?;
                let header_len = bytes.len();
                for len in 0..header_len {
                    assert!(decode_delta_header(&bytes[..len]).is_err());
                }
                bytes.push(0);
                assert_eq!(
                    decode_delta_header(&bytes),
                    Ok((source as usize, target as usize, header_len))
                );
            }
        }
        for cmd in 0..128u8 {
            let mut delta = vec![0, cmd, cmd];
            delta.extend((0..cmd).map(|i| i.wrapping_mul(3)));
            let result = apply_delta_bounded(&[], &delta, cmd as usize);
            if cmd == 0 {
                assert_eq!(result, Err(KernelError::InvalidPackDelta));
            } else {
                assert_eq!(result.map_err(|_| "fixture failed")?, delta[3..]);
            }
        }
        for (bytes, expected) in [
            (&[3, 3, 0x90, 3][..], Ok(b"abc".to_vec())),
            (&[3, 2, 0x91, 1, 2][..], Ok(b"bc".to_vec())),
            (&[3, 2, 0x91, 2, 2][..], Err(KernelError::InvalidPackDelta)),
            (&[3, 1, 0x90, 2][..], Err(KernelError::InvalidPackDelta)),
            (&[3, 3, 0x90, 2][..], Err(KernelError::InvalidPackDelta)),
            (&[2, 3, 0x90, 3][..], Err(KernelError::InvalidPackDelta)),
        ] {
            assert_eq!(apply_delta_bounded(b"abc", bytes, 3), expected);
        }
        assert_eq!(
            apply_delta_bounded(b"abc", &[3, 3, 0x90, 3], 2),
            Err(KernelError::Overflow)
        );
        Ok(())
    }

    #[test]
    fn tree_name_and_entry_framing_matrix() {
        for a in [b"a".as_slice(), b"a.", b"a-", b"a0", b"b", b"aa"] {
            for b in [b"a".as_slice(), b"a.", b"a-", b"a0", b"b", b"aa"] {
                for ad in [false, true] {
                    for bd in [false, true] {
                        let mut left = a.to_vec();
                        left.push(if ad { b'/' } else { 0 });
                        let mut right = b.to_vec();
                        right.push(if bd { b'/' } else { 0 });
                        assert_eq!(cmp_git_tree_name(a, ad, b, bd), left.cmp(&right));
                    }
                }
            }
        }
        for mode in [b"40000".as_slice(), b"040000", b"100644", b"120000"] {
            for width in [20, 32] {
                let mut bytes = mode.to_vec();
                bytes.extend(b" abc\0");
                bytes.extend(vec![7; width]);
                assert_eq!(
                    parse_next_tree_entry(&bytes, 0, width),
                    Some((
                        mode.len() + 1,
                        mode.len() + 4,
                        bytes.len(),
                        mode == b"40000" || mode == b"040000"
                    ))
                );
                for len in 0..bytes.len() {
                    assert_eq!(parse_next_tree_entry(&bytes[..len], 0, width), None);
                }
                assert_eq!(parse_next_tree_entry(&bytes, bytes.len(), width), None);
            }
        }
    }

    use super::*;
    use alloc::{format, vec};

    fn make_tree_bytes(entries: &[(&str, &str, u8)], hash: HashKind) -> Vec<u8> {
        let mut out = Vec::new();
        let oid_len = hash.byte_len();
        for &(mode, name, fill) in entries {
            out.extend_from_slice(mode.as_bytes());
            out.push(b' ');
            out.extend_from_slice(name.as_bytes());
            out.push(0);
            for _ in 0..oid_len {
                out.push(fill);
            }
        }
        out
    }

    #[test]
    fn swar_find_byte_matches_scalar_across_lengths_and_positions() {
        for len in 0..=33 {
            let mut buf = vec![0xAAu8; len];
            assert_eq!(find_byte(&buf, b'\n'), None);
            for pos in 0..len {
                buf.fill(0xAA);
                buf[pos] = b'\n';
                assert_eq!(find_byte(&buf, b'\n'), Some(pos));
                // Also verify earlier 0x00 and 0xFF bytes do not cause false borrows.
                if pos > 0 {
                    buf[pos - 1] = 0x00;
                    assert_eq!(find_byte(&buf, b'\n'), Some(pos));
                    buf[pos - 1] = 0xFF;
                    assert_eq!(find_byte(&buf, b'\n'), Some(pos));
                }
            }
        }
        // Multiple needles: always returns the FIRST index.
        let mut buf = vec![0u8; 24];
        buf[5] = 0x42;
        buf[7] = 0x42;
        buf[15] = 0x42;
        assert_eq!(find_byte(&buf, 0x42), Some(5));
    }

    #[test]
    fn tree_merge_delta_round_trips_sha1_and_sha256() -> Result<(), KernelError> {
        for hash in [HashKind::Sha1, HashKind::Sha256] {
            let base = make_tree_bytes(
                &[
                    ("100644", "README.md", 0x11),
                    ("40000", "alpha", 0x22),
                    ("100644", "alpha.txt", 0x33),
                    ("100644", "deleted.rs", 0x44),
                    ("100644", "main.rs", 0x55),
                ],
                hash,
            );
            let target = make_tree_bytes(
                &[
                    ("100644", "README.md", 0x11),
                    ("100644", "added.rs", 0x66),
                    ("40000", "alpha", 0x22),
                    ("100644", "alpha.txt", 0x99),
                    ("100644", "main.rs", 0x55),
                ],
                hash,
            );
            let delta = encode_tree_delta(&base, &target, hash, target.len())?
                .ok_or(KernelError::InvalidPackDelta)?;
            assert!(delta.len() < target.len());
            let decoded = apply_delta(&base, &delta)?;
            assert_eq!(decoded, target);
        }
        Ok(())
    }

    #[test]
    fn tree_delta_handles_empty_identical_and_tight_limit() -> Result<(), KernelError> {
        let tree = make_tree_bytes(&[("100644", "a.txt", 0x12)], HashKind::Sha1);
        assert_eq!(encode_tree_delta(b"", &tree, HashKind::Sha1, 1024)?, None);
        assert_eq!(encode_tree_delta(&tree, b"", HashKind::Sha1, 1024)?, None);

        let same = encode_tree_delta(&tree, &tree, HashKind::Sha1, 64)?
            .ok_or(KernelError::InvalidPackDelta)?;
        assert_eq!(apply_delta(&tree, &same)?, tree);
        // Tight limit rejects cleanly without error.
        assert_eq!(encode_tree_delta(&tree, &tree, HashKind::Sha1, 2)?, None);
        Ok(())
    }

    #[test]
    fn blob_delta_handles_shorthand_64k_and_huge_copy_boundaries() -> Result<(), KernelError> {
        for &len in &[
            16usize,
            COPY_SHORTHAND_LEN - 1,
            COPY_SHORTHAND_LEN,
            COPY_SHORTHAND_LEN + 1,
            200_000,
        ] {
            let mut base = Vec::with_capacity(len);
            for i in 0..len {
                base.push(((i.wrapping_mul(31)) ^ (i >> 7)) as u8);
            }
            let delta =
                encode_blob_delta(&base, &base, 64)?.ok_or(KernelError::InvalidPackDelta)?;
            assert!(delta.len() <= 16, "identical copy should be compact");
            assert_eq!(apply_delta(&base, &delta)?, base);
        }
        Ok(())
    }

    #[test]
    fn prepared_base_is_hub_gated_and_reused_across_children() -> Result<(), KernelError> {
        let mut base = Vec::new();
        for i in 0..1600 {
            base.extend_from_slice(
                format!("{{\"id\":{i:05},\"msg\":\"shared payload line number {i}\"}}\n")
                    .as_bytes(),
            );
        }
        // Edit near both ends so `b_mid` and `t_mid` exceed 32 KiB and exercise line indexing.
        let mut child_a = base.clone();
        child_a.splice(0..4, b"HEAD".iter().copied());
        child_a.extend_from_slice(b"{\"id\":90001,\"msg\":\"child a tail\"}\n");

        let mut child_b = base.clone();
        child_b.splice(0..4, b"EDIT".iter().copied());
        let tail_start = child_b.len() - 4;
        child_b.splice(tail_start..tail_start + 4, b"TAIL".iter().copied());

        // Single-child base: hub-gating disables persistent caching.
        let mut single_prep = PreparedBase::for_planned_children(1);
        assert!(!single_prep.is_enabled());
        let mut scratch = DeltaScratch::new();
        let mut out = Vec::new();
        assert!(encode_blob_delta_with_prepared_into(
            &base,
            Some(&mut single_prep),
            &child_b,
            child_b.len(),
            &mut scratch,
            &mut out,
        )?);
        assert_eq!(single_prep.mem_bytes(), 0);
        assert!(!single_prep.has_hash_index());
        assert!(!single_prep.has_line_index());
        assert_eq!(apply_delta(&base, &out)?, child_b);

        // Hub base (>= 2 planned children): caches index once and reuses across children.
        let mut hub_prep = PreparedBase::for_planned_children(2);
        assert!(hub_prep.is_enabled());
        assert!(encode_blob_delta_with_prepared_into(
            &base,
            Some(&mut hub_prep),
            &child_b,
            child_b.len(),
            &mut scratch,
            &mut out,
        )?);
        assert_eq!(apply_delta(&base, &out)?, child_b);
        let mem_after_first = hub_prep.mem_bytes();
        assert!(mem_after_first > 0);
        assert!(hub_prep.has_line_index());
        let built_first = scratch.last_stats().index_entries_built;
        assert!(built_first > 0);

        assert!(encode_blob_delta_with_prepared_into(
            &base,
            Some(&mut hub_prep),
            &child_a,
            child_a.len(),
            &mut scratch,
            &mut out,
        )?);
        assert_eq!(apply_delta(&base, &out)?, child_a);
        assert_eq!(hub_prep.mem_bytes(), mem_after_first);
        // Second child reuses the cached line index without rebuilding it.
        assert_eq!(scratch.last_stats().index_entries_built, 0);
        Ok(())
    }

    #[test]
    fn line_anchored_delta_matches_with_and_without_bloom() -> Result<(), KernelError> {
        let mut base = Vec::new();
        for i in 0..2000 {
            base.extend_from_slice(
                format!(
                    "{{\"cache_key\":\"entry-{i:05}\",\"source\":\"hello world {i}\",\"target\":\"bonjour {i}\"}}\n"
                )
                .as_bytes(),
            );
        }
        let mut target = base.clone();
        let needle = b"\"target\":\"bonjour 1234\"";
        let pos = target
            .windows(needle.len())
            .position(|w| w == needle)
            .ok_or(KernelError::InvalidPackDelta)?;
        target.splice(
            pos..pos + needle.len(),
            b"\"target\":\"salut monde 1234\"".iter().copied(),
        );
        target.extend_from_slice(
            b"{\"cache_key\":\"entry-02000\",\"source\":\"new\",\"target\":\"nouveau\"}\n",
        );

        let mut scratch = DeltaScratch::new();
        let mut out = Vec::new();
        for use_bloom in [true, false] {
            assert!(encode_blob_delta_with_options_into(
                &base,
                None,
                &target,
                target.len(),
                use_bloom,
                &mut scratch,
                &mut out,
            )?);
            assert!(out.len() < 512);
            assert_eq!(apply_delta(&base, &out)?, target);
        }
        Ok(())
    }

    #[test]
    fn apply_delta_rejects_malformed_and_bounded_inputs() {
        // Truncated header.
        assert_eq!(apply_delta(b"abc", b""), Err(KernelError::Truncated));
        assert_eq!(apply_delta(b"abc", b"\x80"), Err(KernelError::Truncated));
        // Wrong source length.
        assert_eq!(
            apply_delta(b"abc", b"\x04\x03\x03xyz"),
            Err(KernelError::InvalidPackDelta)
        );
        // Reserved opcode 0x00.
        assert_eq!(
            apply_delta(b"abc", b"\x03\x03\x00"),
            Err(KernelError::InvalidPackDelta)
        );
        // Copy out of bounds.
        assert_eq!(
            apply_delta(b"abc", b"\x03\x04\x90\x04"),
            Err(KernelError::InvalidPackDelta)
        );
        // Target length exceeds caller bound.
        assert_eq!(
            apply_delta_bounded(b"abc", b"\x03\x05\x05hello", 4),
            Err(KernelError::Overflow)
        );
        // Truncated literal.
        assert_eq!(
            apply_delta(b"abc", b"\x03\x05\x05hel"),
            Err(KernelError::Truncated)
        );
        // Emitted length shorter than declared target length.
        assert_eq!(
            apply_delta(b"abc", b"\x03\x05\x03hel"),
            Err(KernelError::InvalidPackDelta)
        );
        // Bogus multi-gigabyte target header must fail validation without OOM.
        assert_eq!(
            apply_delta_bounded(b"abc", b"\x03\x80\x80\x80\x80\x04\x01a", usize::MAX),
            Err(KernelError::InvalidPackDelta)
        );
    }

    #[test]
    fn prepared_base_rejects_mismatched_base_lengths_without_panicking() -> Result<(), KernelError>
    {
        let mut scratch = DeltaScratch::new();
        let mut out = Vec::new();

        // 1. Hash-indexed PreparedBase (< 32 KiB) reused with shorter and longer base slices.
        let mut base_hash = Vec::new();
        for i in 0..400u32 {
            base_hash.extend_from_slice(&format!("row-{i:04}-payload-abcdef012345\n").into_bytes());
        }
        let mut target_hash = base_hash.clone();
        target_hash[0] ^= 0xFF;
        let last = target_hash.len() - 1;
        target_hash[last] ^= 0xFF;

        let mut prep_hash = PreparedBase::for_planned_children(2);
        assert!(encode_blob_delta_with_prepared_into(
            &base_hash,
            Some(&mut prep_hash),
            &target_hash,
            target_hash.len(),
            &mut scratch,
            &mut out,
        )?);
        assert!(prep_hash.has_hash_index());
        assert_eq!(prep_hash.indexed_base_len(), Some(base_hash.len()));

        for bad_base in [&base_hash[..64], &base_hash[..4], &[0u8; 20_000][..]] {
            assert_eq!(
                encode_blob_delta_with_prepared_into(
                    bad_base,
                    Some(&mut prep_hash),
                    &target_hash,
                    target_hash.len(),
                    &mut scratch,
                    &mut out,
                ),
                Err(KernelError::InvalidPackDelta)
            );
        }

        // 2. Line-indexed PreparedBase (>= 32 KiB) reused with shorter base slice.
        let mut base_line = Vec::new();
        for i in 0..1500u32 {
            base_line.extend_from_slice(&format!("line-{i:05}-unique-anchor-data\n").into_bytes());
        }
        let mut target_line = base_line.clone();
        target_line[0] ^= 0xFF;
        let last_l = target_line.len() - 1;
        target_line[last_l] ^= 0xFF;

        let mut prep_line = PreparedBase::for_planned_children(2);
        assert!(encode_blob_delta_with_prepared_into(
            &base_line,
            Some(&mut prep_line),
            &target_line,
            target_line.len(),
            &mut scratch,
            &mut out,
        )?);
        assert!(prep_line.has_line_index());
        assert_eq!(
            encode_blob_delta_with_prepared_into(
                &base_line[..1024],
                Some(&mut prep_line),
                &target_line,
                target_line.len(),
                &mut scratch,
                &mut out,
            ),
            Err(KernelError::InvalidPackDelta)
        );
        Ok(())
    }
}
