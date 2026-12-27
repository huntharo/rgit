//! Pure `#![no_std]` bounded-depth hierarchical delta planner, hybrid content sketch,
//! version-path normalizer, and Stage 4 cross-path LSH inverted index for Git packfile v2.
//!
//! 100% deterministic and permutation-invariant: zero floats, zero `RandomState`, zero
//! hash-seed-dependent iteration order, and total canonical `(Oid, ...)` tie-breaking
//! across every sort, MST edge, hub contraction, LSH candidate, DAG attachment, and
//! emission order.

use alloc::vec::Vec;

use crate::KernelError;
use crate::oid::{HashKind, ObjectKind, Oid};

use super::delta::find_byte;

/// Number of Densified One-Permutation MinHash lanes in [`HybridSketch`].
pub const SKETCH_LANES: usize = 32;

/// Default maximum delta chain depth (`<= 40`).
pub const DEFAULT_MAX_DEPTH: u8 = 40;

/// Default commit count defining recent first-parent blob history (`HEAD~32`).
pub const DEFAULT_RECENT_HISTORY_WINDOW: usize = 32;

/// Number of inverted-index / locality views in Stage 4 cross-path root discovery.
pub const CROSS_PATH_VIEWS: usize = 19;

/// Sentinel parent index indicating a depth-0 full base (root).
pub const NO_PARENT: u32 = u32::MAX;

/// Number of MSB bits used by the Stage 4 radix-bucketed CSR sort (`2048` buckets).
const RADIX_BITS: usize = 11;
const RADIX_BUCKETS: usize = 1 << RADIX_BITS;
const RADIX_SHIFT: u32 = 64 - RADIX_BITS as u32;

/// Fixed scratch memory overhead for one 11-bit radix-bucketed CSR view pass.
const RADIX_SCRATCH_FIXED_BYTES: usize = RADIX_BUCKETS * core::mem::size_of::<u32>()
    + (RADIX_BUCKETS * 2 + 1) * core::mem::size_of::<usize>();

/// Estimated memory retained per indexed root base in [`CrossPathIndex`] plus one view's radix scratch.
const CROSS_PATH_BYTES_PER_ROOT: usize = core::mem::size_of::<HybridSketch>()
    + core::mem::size_of::<[u64; 3]>()
    + core::mem::size_of::<u32>()
    + 2 * core::mem::size_of::<(u64, u32)>();

/// Compact 200-byte hybrid 3-tier content sketch for fast similarity and containment
/// estimation across blobs, trees, commits, and tags (SHA-1 and SHA-256).
#[derive(Clone, Copy, Debug, Eq, PartialEq, Ord, PartialOrd)]
pub struct HybridSketch {
    pub size: u32,
    pub feature_count: u32,
    pub lanes: [u32; SKETCH_LANES],
    pub xor_fp: [u64; 4],
    pub bloom: [u64; 4],
}

const _: () = assert!(core::mem::size_of::<HybridSketch>() == 200);

/// Precomputed integer table of `round(-128.0 * ln(1.0 - hd / 128.0) * 1024.0)`
/// for `hd in 0..96`, eliminating floating-point `ln()` in `#![no_std]` while
/// guaranteeing bit-identical scores across all platforms.
const EST_EDITS_X1024: [u32; 96] = [
    0, 1028, 2064, 3109, 4161, 5223, 6293, 7371, 8459, 9556, 10662, 11778, 12903, 14038, 15182,
    16337, 17502, 18678, 19864, 21061, 22269, 23488, 24719, 25961, 27216, 28482, 29761, 31052,
    32356, 33674, 35004, 36349, 37707, 39080, 40467, 41868, 43285, 44718, 46166, 47631, 49112,
    50610, 52125, 53658, 55209, 56779, 58368, 59976, 61604, 63253, 64923, 66614, 68327, 70064,
    71823, 73606, 75414, 77247, 79107, 80993, 82906, 84848, 86819, 88820, 90852, 92916, 95014,
    97145, 99311, 101514, 103755, 106034, 108354, 110716, 113121, 115571, 118068, 120613, 123209,
    125857, 128559, 131319, 134138, 137018, 139964, 142977, 146061, 149220, 152457, 155775, 159180,
    162675, 166266, 169959, 173758, 177671,
];

impl HybridSketch {
    /// Number of matching OPH MinHash lanes (`0..=32`).
    #[inline]
    pub fn jaccard_matches(&self, other: &Self) -> u32 {
        let mut eq = 0u32;
        for i in 0..SKETCH_LANES {
            if self.lanes[i] == other.lanes[i] {
                eq += 1;
            }
        }
        eq
    }

    /// Estimated Jaccard similarity scaled to `[0, 1000]`.
    #[inline]
    pub fn jaccard_per_mille(&self, other: &Self) -> u32 {
        self.jaccard_matches(other) * 1000 / (SKETCH_LANES as u32)
    }

    /// Exact Hamming distance on the 256-bit Feature-XOR parity sketch (`0..=256`).
    #[inline]
    pub fn xor_hamming(&self, other: &Self) -> u32 {
        (self.xor_fp[0] ^ other.xor_fp[0]).count_ones()
            + (self.xor_fp[1] ^ other.xor_fp[1]).count_ones()
            + (self.xor_fp[2] ^ other.xor_fp[2]).count_ones()
            + (self.xor_fp[3] ^ other.xor_fp[3]).count_ones()
    }

    /// Asymmetric Bloom containment counts `(missing_bits, target_bits)` measuring
    /// how many of `target`'s set Bloom bits are absent from `base`.
    #[inline]
    pub fn bloom_missing_counts(base: &Self, target: &Self) -> (u32, u32) {
        let mut tgt_bits = 0u32;
        let mut miss_bits = 0u32;
        for i in 0..4 {
            tgt_bits += target.bloom[i].count_ones();
            miss_bits += (target.bloom[i] & !base.bloom[i]).count_ones();
        }
        (miss_bits, tgt_bits)
    }

    /// Fraction of `target`'s set Bloom bits missing from `base`, scaled to `[0, 1000]`.
    #[inline]
    pub fn bloom_missing_per_mille(base: &Self, target: &Self) -> u32 {
        let (miss, total) = Self::bloom_missing_counts(base, target);
        (miss * 1000).checked_div(total).unwrap_or(0)
    }

    /// Smooth symmetric edit-byte estimate blending XOR parity (low edits),
    /// MinHash Jaccard (high edits), and Bloom asymmetric containment.
    #[inline]
    pub fn est_symmetric_diff_bytes(&self, other: &Self) -> u64 {
        self.est_symmetric_diff_weight_x16(other) >> 4
    }

    /// Symmetric edit-byte estimate in 1/16th-byte fixed-point units for crisp
    /// deterministic MST edge ordering.
    #[inline]
    fn est_symmetric_diff_weight_x16(&self, other: &Self) -> u64 {
        const SCALE: u128 = 1_000_000;
        let sum_sz = u128::from(self.size) + u128::from(other.size);
        let sz_diff = u128::from(self.size.abs_diff(other.size));
        let eq = u128::from(self.jaccard_matches(other));
        let one_minus_j =
            (u128::from(SKETCH_LANES as u32) - eq) * SCALE / u128::from(SKETCH_LANES as u32);

        let (miss_ab_n, miss_ab_d) = Self::bloom_missing_counts(self, other);
        let (miss_ba_n, miss_ba_d) = Self::bloom_missing_counts(other, self);
        let miss_ab = (u128::from(miss_ab_n) * SCALE)
            .checked_div(u128::from(miss_ab_d))
            .unwrap_or(0);
        let miss_ba = (u128::from(miss_ba_n) * SCALE)
            .checked_div(u128::from(miss_ba_d))
            .unwrap_or(0);

        // lsh_bytes * 16 = avg_sz * 16 * ((1 - j) * 0.75 + (miss_ab + miss_ba) * 0.125) + sz_diff * 2.4
        // Note: avg_sz * 16 = sum_sz * 8; 8 * 0.75 = 6; 8 * 0.125 = 1.
        let lsh_x16 =
            (sum_sz * (one_minus_j * 6 + miss_ab + miss_ba)) / SCALE + (sz_diff * 24) / 10;

        let hd = self.xor_hamming(other);
        let blended = if hd < 96 {
            let sum_feat =
                (u128::from(self.feature_count) + u128::from(other.feature_count)).max(2);
            // bytes_per_feat = clamp(avg_sz / avg_feat, 16, 4096) in 1/16th units.
            let bpf_x16 = ((sum_sz * 16) / sum_feat).clamp(16 * 16, 4096 * 16);
            let edits_x1024 = u128::from(EST_EDITS_X1024[hd as usize]);
            let xor_core_x16 = (edits_x1024 * bpf_x16) / 1024;
            let xor_x16 = xor_core_x16.max(sz_diff * 8) + (sz_diff * 8) / 10;

            if hd <= 64 {
                xor_x16.min(lsh_x16 + sz_diff * 16 + 1024 * 16)
            } else {
                let t = u128::from(hd - 64);
                (xor_x16 * (32 - t) + lsh_x16 * t) / 32
            }
        } else {
            lsh_x16
        };
        u64::try_from(blended).unwrap_or(u64::MAX)
    }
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
fn hash_bytes(bytes: &[u8]) -> u64 {
    let mut h: u64 = 0x517c_c1b7_2722_0a95 ^ (bytes.len() as u64);
    let (chunks, rem) = bytes.as_chunks::<8>();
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
fn add_feature(
    lanes: &mut [u32; SKETCH_LANES],
    xor_fp: &mut [u64; 4],
    bloom: &mut [u64; 4],
    feat_cnt: &mut u32,
    h: u64,
) {
    *feat_cnt = feat_cnt.saturating_add(1);
    let bucket = ((h >> 59) as usize) & (SKETCH_LANES - 1);
    let val = (h as u32).min(u32::MAX - 1);
    if val < lanes[bucket] {
        lanes[bucket] = val;
    }
    let xbit = ((h >> 24) as usize) & 255;
    xor_fp[xbit >> 6] ^= 1u64 << (xbit & 63);

    if (h & 0x1F) == 0 {
        let bbit = ((h >> 8) as usize) & 255;
        bloom[bbit >> 6] |= 1u64 << (bbit & 63);
    }
}

fn densify(lanes: &mut [u32; SKETCH_LANES], fallback_hash: u64) {
    if lanes.iter().all(|&v| v == u32::MAX) {
        let mut h = mix64(fallback_hash);
        for slot in lanes.iter_mut() {
            *slot = h as u32;
            h = mix64(h);
        }
        return;
    }
    let orig = *lanes;
    for i in 0..SKETCH_LANES {
        if orig[i] == u32::MAX {
            let mut j = (i + 1) & (SKETCH_LANES - 1);
            while orig[j] == u32::MAX {
                j = (j + 1) & (SKETCH_LANES - 1);
            }
            lanes[i] = mix64((u64::from(orig[j]) << 16) ^ (i as u64)) as u32;
        }
    }
}

const fn build_gear() -> [u64; 256] {
    let mut tbl = [0u64; 256];
    let mut s: u64 = 0x9e37_79b9_7f4a_7c15;
    let mut i = 0;
    while i < 256 {
        s ^= s >> 12;
        s ^= s << 25;
        s ^= s >> 27;
        tbl[i] = s.wrapping_mul(0x2545_f491_4f6c_dd1d);
        i += 1;
    }
    tbl
}

static GEAR: [u64; 256] = build_gear();

/// Compute the 200-byte hybrid content sketch for any Git object (SHA-1 or SHA-256).
pub fn sketch_object(kind: ObjectKind, hash: HashKind, data: &[u8]) -> HybridSketch {
    let mut lanes = [u32::MAX; SKETCH_LANES];
    let mut xor_fp = [0u64; 4];
    let mut bloom = [0u64; 4];
    let mut feat_cnt = 0u32;

    match kind {
        ObjectKind::Tree => {
            let oid_len = hash.byte_len();
            let mut pos = 0usize;
            let n = data.len();
            while pos < n {
                let Some(rel) = find_byte(&data[pos..], 0) else {
                    break;
                };
                let end = pos
                    .saturating_add(rel)
                    .saturating_add(1)
                    .saturating_add(oid_len)
                    .min(n);
                add_feature(
                    &mut lanes,
                    &mut xor_fp,
                    &mut bloom,
                    &mut feat_cnt,
                    hash_bytes(&data[pos..end]),
                );
                pos = end;
            }
        }
        ObjectKind::Commit => {
            let mut in_sig = false;
            for line in data.split(|&b| b == b'\n') {
                if line.starts_with(b"tree ") || line.starts_with(b"parent ") {
                    continue;
                }
                if line.starts_with(b"gpgsig ") {
                    in_sig = true;
                    continue;
                }
                if in_sig {
                    if line.starts_with(b" ") {
                        continue;
                    }
                    in_sig = false;
                }
                if line.starts_with(b"author ") || line.starts_with(b"committer ") {
                    let trimmed = match line.iter().rposition(|&b| b == b'>') {
                        Some(idx) => &line[..=idx],
                        None => line,
                    };
                    add_feature(
                        &mut lanes,
                        &mut xor_fp,
                        &mut bloom,
                        &mut feat_cnt,
                        hash_bytes(trimmed),
                    );
                } else if line.len() >= 4 {
                    add_feature(
                        &mut lanes,
                        &mut xor_fp,
                        &mut bloom,
                        &mut feat_cnt,
                        hash_bytes(line),
                    );
                }
            }
        }
        ObjectKind::Blob | ObjectKind::Tag => {
            let probe = &data[..data.len().min(8192)];
            let nl_cnt = probe.iter().filter(|&&b| b == b'\n').count();
            let nul_cnt = probe.iter().filter(|&&b| b == 0).count();
            if nul_cnt == 0 && nl_cnt >= 3 && (probe.len() / nl_cnt) <= 4096 {
                let mut start = 0usize;
                let mut prev_h = 0u64;
                while start < data.len() {
                    let end = match find_byte(&data[start..], b'\n') {
                        Some(rel) => start + rel,
                        None => data.len(),
                    };
                    let line = &data[start..end];
                    if line.len() >= 3 {
                        let h = hash_bytes(line);
                        let fh = if end < data.len() && line.len() < 16 {
                            mix64(h ^ prev_h.rotate_left(13))
                        } else {
                            h
                        };
                        add_feature(&mut lanes, &mut xor_fp, &mut bloom, &mut feat_cnt, fh);
                        prev_h = h;
                    }
                    start = end + 1;
                }
            } else {
                // Shift-invariant Gear content-defined chunking (~64 B avg chunk).
                let mut start = 0usize;
                let mut h = 0u64;
                for (i, &b) in data.iter().enumerate() {
                    h = (h << 1).wrapping_add(GEAR[usize::from(b)]);
                    let len = i + 1 - start;
                    if (len >= 32 && (h & 0x3F) == 0) || len >= 256 {
                        add_feature(
                            &mut lanes,
                            &mut xor_fp,
                            &mut bloom,
                            &mut feat_cnt,
                            hash_bytes(&data[start..=i]),
                        );
                        start = i + 1;
                        h = 0;
                    }
                }
                if start < data.len() {
                    add_feature(
                        &mut lanes,
                        &mut xor_fp,
                        &mut bloom,
                        &mut feat_cnt,
                        hash_bytes(&data[start..]),
                    );
                }
            }
        }
    }

    densify(&mut lanes, hash_bytes(&data[..data.len().min(256)]));
    for &lane_v in &lanes {
        let bit = (mix64(u64::from(lane_v)) as usize) & 255;
        bloom[bit >> 6] |= 1u64 << (bit & 63);
    }
    HybridSketch {
        size: data.len().min(u32::MAX as usize) as u32,
        feature_count: feat_cnt,
        lanes,
        xor_fp,
        bloom,
    }
}

#[inline]
#[allow(
    clippy::manual_range_contains,
    reason = "Anneal uses scalar MIR comparisons"
)]
fn is_valid_version_char(b: u8) -> bool {
    ((b >= b'0') & (b <= b'9'))
        | ((b >= b'A') & (b <= b'Z'))
        | ((b >= b'a') & (b <= b'z'))
        | (b == b'.')
        | (b == b'-')
        | (b == b'_')
        | (b == b'+')
}

/// Returns `true` if `body` begins with a dotted numeric version (`major.minor` or longer,
/// e.g. `1.0`, `2.10.0`, `131.0.6778.86`) followed either by end-of-segment or an ASCII
/// prerelease/build suffix starting with `-`, `_`, or `+`.
fn has_dotted_version_core(body: &[u8]) -> bool {
    let mut i = 0usize;
    let mut parts = 0usize;
    while i < body.len() {
        let start = i;
        while i < body.len() && body[i].is_ascii_digit() {
            i += 1;
        }
        if i == start {
            return false;
        }
        parts += 1;
        if i == body.len() {
            return parts >= 2;
        }
        if body[i] == b'.' {
            i += 1;
            continue;
        }
        if parts >= 2 && matches!(body[i], b'-' | b'_' | b'+') {
            let tail = &body[i + 1..];
            return !tail.is_empty()
                && tail[0].is_ascii_alphanumeric()
                && tail.iter().all(|&b| is_valid_version_char(b));
        }
        return false;
    }
    false
}

/// Return `true` if `seg` looks like a version, numeric release, semver/prerelease,
/// date, or PR path component suitable for Tier-2 singleton path consolidation.
#[inline]
pub fn is_version_segment(seg: &[u8]) -> bool {
    if seg.len() < 2 || seg.len() > 48 {
        return false;
    }
    if seg.iter().all(u8::is_ascii_digit) {
        return true;
    }
    if let Some(rest) = seg
        .strip_prefix(b"pr-")
        .or_else(|| seg.strip_prefix(b"PR-"))
        && !rest.is_empty()
        && rest.iter().all(u8::is_ascii_digit)
    {
        return true;
    }
    let body = if (seg[0] == b'v' || seg[0] == b'V') && seg[1].is_ascii_digit() {
        &seg[1..]
    } else if seg[0].is_ascii_digit() {
        seg
    } else {
        return false;
    };
    if body.iter().all(u8::is_ascii_digit) {
        return true;
    }
    if has_dotted_version_core(body) {
        return true;
    }
    let mut digits = 0usize;
    let mut has_sep = false;
    for &b in seg {
        if !is_valid_version_char(b) {
            return false;
        }
        if b.is_ascii_digit() {
            digits += 1;
        } else if b == b'.' || b == b'-' || b == b'_' || b == b'+' {
            has_sep = true;
        }
    }
    has_sep && digits * 2 >= seg.len()
}

/// Collapse version/date/PR path segments to `\0V` for Tier-2 singleton consolidation
/// (such as package-manifest repositories like `winget-pkgs`), preserving all other
/// native path bytes verbatim.
///
/// Pass `include_last = false` for blob paths (leaving the filename intact) and
/// `include_last = true` for tree paths (allowing a trailing versioned directory name
/// to normalize). Returns `Ok(None)` if no segment was normalized.
pub fn normalize_version_path(
    path: &[u8],
    include_last: bool,
) -> Result<Option<Vec<u8>>, KernelError> {
    let mut out = Vec::new();
    let mut changed = false;
    let mut segs = path.split(|&b| b == b'/').peekable();
    let mut first = true;
    while let Some(seg) = segs.next() {
        let is_last = segs.peek().is_none();
        if !first {
            if out.capacity() < path.len() {
                out.try_reserve_exact(path.len())
                    .map_err(|_| KernelError::Allocation)?;
            }
            out.push(b'/');
        }
        first = false;
        if (!is_last || include_last) && is_version_segment(seg) {
            if out.capacity() < path.len() {
                out.try_reserve_exact(path.len())
                    .map_err(|_| KernelError::Allocation)?;
            }
            out.extend_from_slice(b"\0V");
            changed = true;
        } else {
            if out.capacity() < path.len() {
                out.try_reserve_exact(path.len())
                    .map_err(|_| KernelError::Allocation)?;
            }
            out.extend_from_slice(seg);
        }
    }
    Ok(changed.then_some(out))
}

/// Semantic object role controlling read-path delta depth budgets and root priority.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Ord, PartialOrd)]
pub enum ObjectRole {
    /// Tree reachable from `HEAD` (default depth `0`, always full base).
    HeadTree,
    /// Blob reachable from `HEAD` (default depth `<= 1`).
    HeadBlob,
    /// Blob touched in recent first-parent history, e.g. `HEAD~32` (default depth `<= 2`).
    RecentBlob,
    /// Commit object (default depth `<= 4`, paired with [`CommitDeltaGate`]).
    Commit,
    /// Any other historical object (default depth `<= max_depth`).
    General,
}

impl ObjectRole {
    #[inline]
    pub const fn priority_rank(self) -> u8 {
        match self {
            Self::HeadTree => 0,
            Self::HeadBlob => 1,
            Self::RecentBlob => 2,
            Self::Commit => 3,
            Self::General => 4,
        }
    }

    #[inline]
    pub const fn is_head(self) -> bool {
        matches!(self, Self::HeadTree | Self::HeadBlob)
    }
}

/// Configurable maximum delta chain depth per [`ObjectRole`].
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct RoleDepthBudgets {
    /// Global hard maximum delta chain depth (default: `40`).
    pub max_depth: u8,
    /// Max depth for `HEAD` trees (default: `0`).
    pub head_tree: u8,
    /// Max depth for `HEAD` blobs (default: `1`).
    pub head_blob: u8,
    /// Max depth for recent first-parent blobs (`HEAD~32`, default: `2`).
    pub recent_blob: u8,
    /// Max depth for commits (default: `4`).
    pub commit: u8,
}

impl Default for RoleDepthBudgets {
    fn default() -> Self {
        Self {
            max_depth: DEFAULT_MAX_DEPTH,
            head_tree: 0,
            head_blob: 1,
            recent_blob: 2,
            commit: 4,
        }
    }
}

impl RoleDepthBudgets {
    /// Create budgets with a custom global `max_depth` while preserving role defaults
    /// clamped to `max_depth`.
    pub const fn with_max_depth(max_depth: u8) -> Self {
        Self {
            max_depth,
            head_tree: 0,
            head_blob: if 1 < max_depth { 1 } else { max_depth },
            recent_blob: if 2 < max_depth { 2 } else { max_depth },
            commit: if 4 < max_depth { 4 } else { max_depth },
        }
    }

    /// Effective depth budget for `role`, always `<= self.max_depth`.
    #[inline]
    pub const fn limit_for(self, role: ObjectRole) -> u8 {
        let role_limit = match role {
            ObjectRole::HeadTree => self.head_tree,
            ObjectRole::HeadBlob => self.head_blob,
            ObjectRole::RecentBlob => self.recent_blob,
            ObjectRole::Commit => self.commit,
            ObjectRole::General => self.max_depth,
        };
        if role_limit < self.max_depth {
            role_limit
        } else {
            self.max_depth
        }
    }
}

/// Minimum delta savings policy for commit objects (`>= 25%` and `>= 96 B` by default).
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct CommitDeltaGate {
    /// Minimum relative savings in basis points (`2500` = `25%`).
    pub min_savings_bps: u16,
    /// Minimum absolute savings in bytes (`96` B).
    pub min_savings_bytes: usize,
}

impl Default for CommitDeltaGate {
    fn default() -> Self {
        Self {
            min_savings_bps: 2500,
            min_savings_bytes: 96,
        }
    }
}

/// Absolute savings, with zero representing an unprofitable delta.
#[allow(
    clippy::implicit_saturating_sub,
    reason = "Anneal proves the explicit scalar subtraction guard"
)]
const fn checked_commit_savings(full: u64, delta: u64) -> u64 {
    if delta < full { full - delta } else { 0 }
}

impl CommitDeltaGate {
    /// Return `true` iff `delta_len` saves at least `min_savings_bytes` AND at least
    /// `min_savings_bps / 10_000` of `full_len`.
    #[inline]
    pub const fn accepts(self, full_len: usize, delta_len: usize) -> bool {
        let saved = checked_commit_savings(full_len as u64, delta_len as u64);
        if saved == 0 {
            return false;
        }
        if saved < self.min_savings_bytes as u64 {
            return false;
        }
        (saved as u128) * 10_000 >= (full_len as u128) * (self.min_savings_bps as u128)
    }
}

/// Input descriptor for one member of a within-group delta planning batch.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct GroupMember {
    pub oid: Oid,
    pub sketch: HybridSketch,
    pub recency: u32,
    pub role: ObjectRole,
}

/// Deterministic operation counters captured during [`plan_group`].
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct GroupPlanStats {
    pub candidate_edges_scored: usize,
    pub mst_edges_selected: usize,
    pub contraction_visits: usize,
    pub role_clamps_applied: usize,
    pub max_depth_observed: u8,
}

/// Planned bounded-depth delta forest for a single group (`0..N` in caller input indices).
///
/// `parent[i] == NO_PARENT` denotes a depth-0 full base.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct GroupPlan {
    pub parent: Vec<u32>,
    pub depth: Vec<u8>,
    pub subtree_height: Vec<u8>,
    /// Maximum depth at which node `i` may be placed (e.g. during Stage 4 cross-path
    /// attachment) without causing `i` or ANY descendant of `i` to exceed its role budget
    /// or `budgets.max_depth`.
    pub max_root_depth: Vec<u8>,
    /// Topological base-before-target light-child-first DFS emission order.
    pub dfs_order: Vec<u32>,
    pub stats: GroupPlanStats,
}

#[inline]
fn try_vec_cap<T>(cap: usize) -> Result<Vec<T>, KernelError> {
    let mut out = Vec::new();
    out.try_reserve_exact(cap)
        .map_err(|_| KernelError::Allocation)?;
    Ok(out)
}

#[inline]
fn try_vec_filled<T: Copy>(len: usize, val: T) -> Result<Vec<T>, KernelError> {
    let mut out = try_vec_cap(len)?;
    out.resize(len, val);
    Ok(out)
}

#[inline]
fn try_push<T>(vec: &mut Vec<T>, val: T) -> Result<(), KernelError> {
    if vec.len() == vec.capacity() {
        vec.try_reserve(1).map_err(|_| KernelError::Allocation)?;
    }
    vec.push(val);
    Ok(())
}

/// Plan a bounded-depth hierarchical delta forest in `O(N log N)` with exact
/// per-object [`RoleDepthBudgets`] enforcement and 100% permutation-invariant
/// canonical tie-breaking.
pub fn plan_group(
    members: &[GroupMember],
    history_edges: &[(u32, u32)],
    budgets: RoleDepthBudgets,
) -> Result<GroupPlan, KernelError> {
    let n = members.len();
    if n == 0 {
        return Ok(GroupPlan {
            parent: Vec::new(),
            depth: Vec::new(),
            subtree_height: Vec::new(),
            max_root_depth: Vec::new(),
            dfs_order: Vec::new(),
            stats: GroupPlanStats::default(),
        });
    }
    if n >= NO_PARENT as usize {
        return Err(KernelError::Overflow);
    }

    // 0. Canonicalize input indices by `(oid, role, recency, sketch, input_idx)` so the
    //    entire planning pipeline is bit-for-bit invariant under arbitrary input permutations.
    let mut canon_to_input: Vec<u32> = try_vec_cap(n)?;
    for i in 0..n {
        canon_to_input.push(i as u32);
    }
    canon_to_input.sort_unstable_by(|&a, &b| {
        let ma = &members[a as usize];
        let mb = &members[b as usize];
        ma.oid
            .cmp(&mb.oid)
            .then_with(|| ma.role.cmp(&mb.role))
            .then_with(|| ma.recency.cmp(&mb.recency))
            .then_with(|| ma.sketch.cmp(&mb.sketch))
            .then_with(|| a.cmp(&b))
    });

    let mut input_to_canon = try_vec_filled(n, 0u32)?;
    let mut sketches = try_vec_cap::<HybridSketch>(n)?;
    let mut recency = try_vec_cap::<u32>(n)?;
    let mut roles = try_vec_cap::<ObjectRole>(n)?;
    let mut caps = try_vec_cap::<u8>(n)?;
    for (ci, &inp) in canon_to_input.iter().enumerate() {
        input_to_canon[inp as usize] = ci as u32;
        let m = &members[inp as usize];
        sketches.push(m.sketch);
        recency.push(m.recency);
        roles.push(m.role);
        caps.push(budgets.limit_for(m.role));
    }

    // Fast path for singletons or max_depth == 0 (all full bases).
    if n == 1 || budgets.max_depth == 0 {
        let mut c_order: Vec<u32> = try_vec_cap(n)?;
        for ci in 0..n {
            c_order.push(ci as u32);
        }
        c_order.sort_unstable_by_key(|&ci| {
            let idx = ci as usize;
            (roles[idx].priority_rank(), recency[idx], ci)
        });
        let mut dfs_order = try_vec_cap(n)?;
        for ci in c_order {
            dfs_order.push(canon_to_input[ci as usize]);
        }
        let mut max_root_depth = try_vec_filled(n, 0u8)?;
        for (ci, &inp) in canon_to_input.iter().enumerate() {
            max_root_depth[inp as usize] = caps[ci];
        }
        return Ok(GroupPlan {
            parent: try_vec_filled(n, NO_PARENT)?,
            depth: try_vec_filled(n, 0u8)?,
            subtree_height: try_vec_filled(n, 0u8)?,
            max_root_depth,
            dfs_order,
            stats: GroupPlanStats::default(),
        });
    }

    let mut stats = GroupPlanStats::default();
    let edge_cap = n.saturating_mul(16).min(1_048_576);
    let mut edges: Vec<(u64, u32, u32)> = try_vec_cap(edge_cap.min(n.saturating_mul(32)))?;

    // 1a. Canonicalized commit-history edges (0.85 preference bonus for history locality).
    if !history_edges.is_empty() {
        let mut canon_hist: Vec<(u32, u32)> = try_vec_cap(history_edges.len())?;
        for &(u, v) in history_edges {
            if u != v && (u as usize) < n && (v as usize) < n {
                let cu = input_to_canon[u as usize];
                let cv = input_to_canon[v as usize];
                if cu != cv {
                    canon_hist.push((cu.min(cv), cu.max(cv)));
                }
            }
        }
        canon_hist.sort_unstable();
        canon_hist.dedup();
        for (u, v) in canon_hist {
            let w = (sketches[u as usize].est_symmetric_diff_weight_x16(&sketches[v as usize])
                * 85)
                / 100;
            try_push(&mut edges, (w, u, v))?;
            stats.candidate_edges_scored += 1;
        }
    }

    // 1b. Size-sorted neighbors (+1..=8) with total canonical tie-breaking.
    let mut by_size: Vec<(u32, u32, u32)> = try_vec_cap(n)?;
    for ci in 0..n as u32 {
        by_size.push((
            u32::MAX - sketches[ci as usize].size,
            recency[ci as usize],
            ci,
        ));
    }
    by_size.sort_unstable();
    for pos in 0..n {
        let u = by_size[pos].2;
        for step in 1..=8 {
            if let Some(&(_, _, v)) = by_size.get(pos + step) {
                let (a, b) = (u.min(v), u.max(v));
                let w = sketches[a as usize].est_symmetric_diff_weight_x16(&sketches[b as usize]);
                try_push(&mut edges, (w, a, b))?;
                stats.candidate_edges_scored += 1;
            }
        }
    }
    drop(by_size);

    // 1c. Recency-sorted neighbors (+1..=4) with total canonical tie-breaking.
    let mut by_rec: Vec<(u32, u32)> = try_vec_cap(n)?;
    for ci in 0..n as u32 {
        by_rec.push((recency[ci as usize], ci));
    }
    by_rec.sort_unstable();
    for pos in 0..n {
        let u = by_rec[pos].1;
        for step in 1..=4 {
            if let Some(&(_, v)) = by_rec.get(pos + step) {
                let (a, b) = (u.min(v), u.max(v));
                let w = sketches[a as usize].est_symmetric_diff_weight_x16(&sketches[b as usize]);
                try_push(&mut edges, (w, a, b))?;
                stats.candidate_edges_scored += 1;
            }
        }
    }
    drop(by_rec);

    // 1d. Zero-drop Multi-Sort MIH (16 XOR-FP rotations) + OPH MinHash (8 band views).
    if n > 10 {
        collect_multisort_edges(&sketches, &mut edges, &mut stats.candidate_edges_scored)?;
    } else {
        for u in 0..n {
            for v in (u + 1)..n {
                let w = sketches[u].est_symmetric_diff_weight_x16(&sketches[v]);
                try_push(&mut edges, (w, u as u32, v as u32))?;
                stats.candidate_edges_scored += 1;
            }
        }
    }

    // 2. Deterministic Kruskal MST with total canonical edge order `(weight, u, v)`.
    edges.sort_unstable();
    let mut dsu = Dsu::new(n)?;
    let mut adj: Vec<Vec<u32>> = try_vec_cap(n)?;
    for _ in 0..n {
        adj.push(Vec::new());
    }
    for (_w, u, v) in edges {
        if dsu.union(u as usize, v as usize) {
            try_push(&mut adj[u as usize], v)?;
            try_push(&mut adj[v as usize], u)?;
            stats.mst_edges_selected += 1;
        }
    }
    for neighbors in &mut adj {
        neighbors.sort_unstable();
    }

    // 3. Orient each component from its canonical tip/large root, contract depth to
    //    `<= budgets.max_depth`, and clamp each node to its role budget `caps[u]`.
    let mut visited = try_vec_filled(n, false)?;
    let mut c_parent = try_vec_filled(n, NO_PARENT)?;
    let mut c_depth = try_vec_filled(n, 0u8)?;
    let mut g2l = try_vec_filled(n, NO_PARENT)?;
    let mut bfs_q: Vec<u32> = try_vec_cap(n)?;
    let mut comp_roots: Vec<u32> = Vec::new();

    for start in 0..n {
        if visited[start] {
            continue;
        }
        let mut comp: Vec<u32> = Vec::new();
        visited[start] = true;
        bfs_q.clear();
        bfs_q.push(start as u32);
        let mut bfs_head = 0usize;
        while bfs_head < bfs_q.len() {
            let u = bfs_q[bfs_head];
            bfs_head += 1;
            try_push(&mut comp, u)?;
            for &v in &adj[u as usize] {
                if !visited[v as usize] {
                    visited[v as usize] = true;
                    bfs_q.push(v);
                }
            }
        }
        comp.sort_unstable();

        if comp.len() == 1 {
            try_push(&mut comp_roots, comp[0])?;
            continue;
        }

        let max_sz = comp
            .iter()
            .map(|&u| sketches[u as usize].size)
            .max()
            .unwrap_or(0);
        let root = select_component_root(&comp, &sketches, &recency, &roles, &caps, max_sz);

        let cn = comp.len();
        for (li, &g) in comp.iter().enumerate() {
            g2l[g as usize] = li as u32;
        }
        let local_root = g2l[root as usize];
        let mut l_parent = try_vec_filled(cn, NO_PARENT)?;
        let mut comp_children: Vec<Vec<u32>> = try_vec_cap(cn)?;
        for _ in 0..cn {
            comp_children.push(Vec::new());
        }
        let mut seen = try_vec_filled(cn, false)?;
        seen[local_root as usize] = true;
        bfs_q.clear();
        bfs_q.push(local_root);
        let mut bfs_head = 0usize;
        let mut topo_order = try_vec_cap::<u32>(cn)?;
        while bfs_head < bfs_q.len() {
            let lu = bfs_q[bfs_head];
            bfs_head += 1;
            topo_order.push(lu);
            let gu = comp[lu as usize];
            for &gv in &adj[gu as usize] {
                let lv = g2l[gv as usize];
                if !seen[lv as usize] {
                    seen[lv as usize] = true;
                    l_parent[lv as usize] = lu;
                    try_push(&mut comp_children[lu as usize], lv)?;
                    bfs_q.push(lv);
                }
            }
        }

        let mut final_l_parent = enforce_depth_hierarchical(
            &l_parent,
            &comp_children,
            local_root,
            budgets.max_depth,
            &mut stats.contraction_visits,
        )?;

        // Enforce per-object role depth budgets top-down in `topo_order`.
        // Because `enforce_depth_hierarchical` only ever reparents hubs to strict
        // ancestors, `topo_order` remains a valid topological order of `final_l_parent`.
        let mut final_l_depth = try_vec_filled(cn, 0u8)?;
        for &lu in &topo_order {
            let gu = comp[lu as usize];
            let cap = caps[gu as usize];
            let orig_p = final_l_parent[lu as usize];
            if cap == 0 || orig_p == NO_PARENT {
                if orig_p != NO_PARENT {
                    stats.role_clamps_applied += 1;
                }
                final_l_parent[lu as usize] = NO_PARENT;
                final_l_depth[lu as usize] = 0;
            } else {
                let mut cur = orig_p;
                while cur != NO_PARENT && final_l_depth[cur as usize] >= cap {
                    cur = final_l_parent[cur as usize];
                }
                if cur != orig_p {
                    stats.role_clamps_applied += 1;
                }
                final_l_parent[lu as usize] = cur;
                final_l_depth[lu as usize] = if cur == NO_PARENT {
                    0
                } else {
                    final_l_depth[cur as usize].saturating_add(1)
                };
            }
        }

        for (lv, &lp) in final_l_parent.iter().enumerate() {
            let gv = comp[lv];
            c_depth[gv as usize] = final_l_depth[lv];
            if final_l_depth[lv] > stats.max_depth_observed {
                stats.max_depth_observed = final_l_depth[lv];
            }
            if lp == NO_PARENT {
                c_parent[gv as usize] = NO_PARENT;
                try_push(&mut comp_roots, gv)?;
            } else {
                c_parent[gv as usize] = comp[lp as usize];
            }
        }

        // Clear g2l entries touched by this component (`O(|comp|)` total).
        for &g in &comp {
            g2l[g as usize] = NO_PARENT;
        }
    }

    // 4. Build unified light-child-first DFS emission order across all roots in flat CSR.
    let mut child_cnt = try_vec_filled(n, 0u32)?;
    let mut total_edges = 0usize;
    for &p in &c_parent {
        if p != NO_PARENT {
            child_cnt[p as usize] += 1;
            total_edges += 1;
        }
    }
    let mut child_off = try_vec_filled(n + 1, 0u32)?;
    let mut acc = 0u32;
    for i in 0..n {
        child_off[i] = acc;
        acc += child_cnt[i];
    }
    child_off[n] = acc;
    let mut child_list = try_vec_filled(total_edges, 0u32)?;
    let mut write_pos = try_vec_cap::<u32>(n)?;
    write_pos.extend_from_slice(&child_off[..n]);
    for ci in 0..n as u32 {
        let p = c_parent[ci as usize];
        if p != NO_PARENT {
            let pos = write_pos[p as usize] as usize;
            child_list[pos] = ci;
            write_pos[p as usize] += 1;
        }
    }

    comp_roots.sort_unstable_by_key(|&r| {
        let idx = r as usize;
        (roles[idx].priority_rank(), recency[idx], r)
    });

    let mut topo = try_vec_cap::<u32>(n)?;
    let mut stack = try_vec_cap::<u32>(64.min(n))?;
    for &r in &comp_roots {
        try_push(&mut stack, r)?;
        while let Some(u) = stack.pop() {
            topo.push(u);
            let s = child_off[u as usize] as usize;
            let e = child_off[u as usize + 1] as usize;
            for &c in &child_list[s..e] {
                try_push(&mut stack, c)?;
            }
        }
    }

    let mut sub_sz = try_vec_filled(n, 1u32)?;
    for &u in topo.iter().rev() {
        let p = c_parent[u as usize];
        if p != NO_PARENT {
            sub_sz[p as usize] = sub_sz[p as usize].saturating_add(sub_sz[u as usize]);
        }
    }

    for i in 0..n {
        let s = child_off[i] as usize;
        let e = child_off[i + 1] as usize;
        if e - s > 1 {
            child_list[s..e].sort_unstable_by_key(|&c| {
                let idx = c as usize;
                (sub_sz[idx], roles[idx].priority_rank(), recency[idx], c)
            });
        }
    }

    let mut c_dfs = try_vec_cap::<u32>(n)?;
    for &r in &comp_roots {
        try_push(&mut stack, r)?;
        while let Some(u) = stack.pop() {
            c_dfs.push(u);
            let s = child_off[u as usize] as usize;
            let e = child_off[u as usize + 1] as usize;
            for &c in child_list[s..e].iter().rev() {
                try_push(&mut stack, c)?;
            }
        }
    }

    // 5. Exact bottom-up subtree height and role-budget root-depth allowance (`max_root_depth`).
    let mut c_sub_h = try_vec_filled(n, 0u8)?;
    let mut c_max_root_d = try_vec_cap::<u8>(n)?;
    c_max_root_d.extend_from_slice(&caps);
    for &u in c_dfs.iter().rev() {
        let p = c_parent[u as usize];
        if p != NO_PARENT {
            let h = c_sub_h[u as usize].saturating_add(1);
            if h > c_sub_h[p as usize] {
                c_sub_h[p as usize] = h;
            }
            let allowed_p = c_max_root_d[u as usize].saturating_sub(1);
            if allowed_p < c_max_root_d[p as usize] {
                c_max_root_d[p as usize] = allowed_p;
            }
        }
    }

    // 6. Map canonical results back to caller input indices.
    let mut parent = try_vec_filled(n, NO_PARENT)?;
    let mut depth = try_vec_filled(n, 0u8)?;
    let mut subtree_height = try_vec_filled(n, 0u8)?;
    let mut max_root_depth = try_vec_filled(n, 0u8)?;
    for ci in 0..n {
        let inp = canon_to_input[ci] as usize;
        parent[inp] = if c_parent[ci] == NO_PARENT {
            NO_PARENT
        } else {
            canon_to_input[c_parent[ci] as usize]
        };
        depth[inp] = c_depth[ci];
        subtree_height[inp] = c_sub_h[ci];
        max_root_depth[inp] = c_max_root_d[ci];
    }
    let mut dfs_order = try_vec_cap::<u32>(n)?;
    for ci in c_dfs {
        dfs_order.push(canon_to_input[ci as usize]);
    }

    Ok(GroupPlan {
        parent,
        depth,
        subtree_height,
        max_root_depth,
        dfs_order,
        stats,
    })
}

fn select_component_root(
    comp: &[u32],
    sketches: &[HybridSketch],
    recency: &[u32],
    roles: &[ObjectRole],
    caps: &[u8],
    max_sz: u32,
) -> u32 {
    comp.iter()
        .copied()
        .filter(|&u| {
            roles[u as usize].is_head()
                && u64::from(sketches[u as usize].size) * 10 >= u64::from(max_sz) * 7
        })
        .min_by_key(|&u| (roles[u as usize].priority_rank(), recency[u as usize], u))
        .or_else(|| {
            comp.iter()
                .copied()
                .filter(|&u| {
                    roles[u as usize] == ObjectRole::RecentBlob
                        && u64::from(sketches[u as usize].size) * 10 >= u64::from(max_sz) * 8
                })
                .min_by_key(|&u| (recency[u as usize], u))
        })
        .or_else(|| {
            comp.iter()
                .copied()
                .filter(|&u| u64::from(sketches[u as usize].size) * 10 >= u64::from(max_sz) * 9)
                .min_by_key(|&u| (caps[u as usize], recency[u as usize], u))
        })
        .or_else(|| {
            comp.iter().copied().min_by_key(|&u| {
                (
                    u32::MAX - sketches[u as usize].size,
                    caps[u as usize],
                    recency[u as usize],
                    u,
                )
            })
        })
        .unwrap_or(comp[0])
}

fn collect_multisort_edges(
    sketches: &[HybridSketch],
    edges: &mut Vec<(u64, u32, u32)>,
    scored: &mut usize,
) -> Result<(), KernelError> {
    let n = sketches.len();
    if n <= 1 {
        return Ok(());
    }
    let mut flat: Vec<(u64, u32)> = try_vec_cap(n)?;

    for rot in 0..4 {
        for shift in [0u32, 16, 32, 48] {
            flat.clear();
            for (i, sk) in sketches.iter().enumerate() {
                flat.push((sk.xor_fp[rot].rotate_left(shift), i as u32));
            }
            flat.sort_unstable();
            for pos in 0..n {
                let u = flat[pos].1;
                let su = &sketches[u as usize];
                let end = (pos + 5).min(n);
                for &(_, v) in &flat[pos + 1..end] {
                    let (a, b) = (u.min(v), u.max(v));
                    let w = su.est_symmetric_diff_weight_x16(&sketches[v as usize]);
                    try_push(edges, (w, a, b))?;
                    *scored += 1;
                }
            }
        }
    }

    for b in 0..8 {
        let off = b * 4;
        flat.clear();
        for (i, sk) in sketches.iter().enumerate() {
            let key = (u64::from(sk.lanes[off]) << 32) | u64::from(sk.lanes[off + 1]);
            flat.push((key, i as u32));
        }
        flat.sort_unstable();
        for pos in 0..n {
            let u = flat[pos].1;
            let su = &sketches[u as usize];
            let end = (pos + 5).min(n);
            for &(_, v) in &flat[pos + 1..end] {
                let (a, b) = (u.min(v), u.max(v));
                let w = su.est_symmetric_diff_weight_x16(&sketches[v as usize]);
                try_push(edges, (w, a, b))?;
                *scored += 1;
            }
        }
    }
    Ok(())
}

/// `O(N)` Hierarchical Multi-Tier Hub Contraction guaranteeing `depth <= max_depth`
/// for every `max_depth >= 0` (including `0` and `1`) without depth-reset cliffs.
fn enforce_depth_hierarchical(
    orig_parent: &[u32],
    orig_children: &[Vec<u32>],
    root: u32,
    max_depth: u8,
    visits: &mut usize,
) -> Result<Vec<u32>, KernelError> {
    let n = orig_parent.len();
    let max_d = usize::from(max_depth);

    if max_d == 0 {
        *visits = visits.saturating_add(n);
        return try_vec_filled(n, NO_PARENT);
    }
    if max_d == 1 {
        *visits = visits.saturating_add(n);
        let mut star = try_vec_filled(n, root)?;
        star[root as usize] = NO_PARENT;
        return Ok(star);
    }

    let mut order = try_vec_cap::<u32>(n)?;
    let mut stack = try_vec_cap::<u32>(64.min(n))?;
    try_push(&mut stack, root)?;
    while let Some(u) = stack.pop() {
        order.push(u);
        *visits = visits.saturating_add(1);
        for &c in &orig_children[u as usize] {
            try_push(&mut stack, c)?;
        }
    }

    let mut height = try_vec_filled(n, 0usize)?;
    for &u in order.iter().rev() {
        let mut h = 0usize;
        for &c in &orig_children[u as usize] {
            h = h.max(height[c as usize] + 1);
        }
        height[u as usize] = h;
    }

    if height[root as usize] <= max_d {
        let mut out = try_vec_cap(n)?;
        out.extend_from_slice(orig_parent);
        return Ok(out);
    }

    let total_h = height[root as usize];
    let step = if max_d <= 6 {
        (max_d / 2).max(1)
    } else if total_h <= (max_d / 2).saturating_mul(max_d / 2) {
        (max_d / 2).max(2)
    } else if total_h <= (max_d / 3).saturating_pow(3) {
        (max_d / 3).max(2)
    } else {
        (max_d / 4).max(2)
    }
    .min(max_d - 1);

    let mut is_hub = try_vec_filled(n, false)?;
    let mut rem_h = try_vec_filled(n, 0usize)?;
    for &u in order.iter().rev() {
        let mut h = 0usize;
        for &c in &orig_children[u as usize] {
            if !is_hub[c as usize] {
                h = h.max(rem_h[c as usize] + 1);
            }
        }
        if h >= step || u == root {
            is_hub[u as usize] = true;
            rem_h[u as usize] = 0;
        } else {
            rem_h[u as usize] = h;
        }
    }

    let mut hub_nodes: Vec<u32> = Vec::new();
    let mut node_to_hub = try_vec_filled(n, NO_PARENT)?;
    for &u in &order {
        if is_hub[u as usize] {
            node_to_hub[u as usize] = hub_nodes.len() as u32;
            try_push(&mut hub_nodes, u)?;
        }
    }
    let hn = hub_nodes.len();
    let mut hub_parent = try_vec_filled(hn, NO_PARENT)?;
    let mut hub_children: Vec<Vec<u32>> = try_vec_cap(hn)?;
    for _ in 0..hn {
        hub_children.push(Vec::new());
    }
    let mut nearest_hub_anc = try_vec_filled(n, NO_PARENT)?;
    for &u in &order {
        let p = orig_parent[u as usize];
        let anc = if p == NO_PARENT {
            NO_PARENT
        } else if is_hub[p as usize] {
            node_to_hub[p as usize]
        } else {
            nearest_hub_anc[p as usize]
        };
        nearest_hub_anc[u as usize] = anc;
        if is_hub[u as usize] && u != root {
            let hu = node_to_hub[u as usize];
            hub_parent[hu as usize] = anc;
            try_push(&mut hub_children[anc as usize], hu)?;
        }
    }

    // Strict progress: `1 <= step <= max_d - 1`, so `1 <= hub_budget < max_d`.
    let hub_budget = (max_d - step) as u8;
    let hub_root = node_to_hub[root as usize];
    let resolved_hub_parent =
        enforce_depth_hierarchical(&hub_parent, &hub_children, hub_root, hub_budget, visits)?;

    let mut final_parent = try_vec_cap(n)?;
    final_parent.extend_from_slice(orig_parent);
    for (hi, &gu) in hub_nodes.iter().enumerate() {
        let hp = resolved_hub_parent[hi];
        final_parent[gu as usize] = if hp == NO_PARENT {
            NO_PARENT
        } else {
            hub_nodes[hp as usize]
        };
    }

    let mut final_depth = try_vec_filled(n, 0u8)?;
    for &u in &order {
        let p = final_parent[u as usize];
        if p == NO_PARENT {
            final_depth[u as usize] = 0;
        } else {
            match final_depth[p as usize].checked_add(1) {
                Some(d) if d <= max_depth => {
                    final_depth[u as usize] = d;
                }
                _ => {
                    final_parent[u as usize] = root;
                    final_depth[u as usize] = 1;
                }
            }
        }
    }

    Ok(final_parent)
}

/// Exact bottom-up depth, subtree height (`actual_sub_h`), and role-budget headroom
/// (`max_root_depth`) for an arbitrary delta forest.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SubtreeBounds {
    pub depth: Vec<u8>,
    pub subtree_height: Vec<u8>,
    pub max_root_depth: Vec<u8>,
    pub topo_order: Vec<u32>,
}

/// Recompute exact depths, bottom-up subtree heights (`actual_sub_h`), and
/// `max_root_depth` for any delta forest (e.g. after Stage 3 opportunistic re-parenting
/// prior to Stage 4 cross-path attachment).
///
/// Rejects out-of-range parents (`KernelError::InvalidGraph`), cycles
/// (`KernelError::Cycle`), and depth overflow beyond `u8::MAX` (`KernelError::Overflow`).
pub fn compute_subtree_bounds(
    parent: &[u32],
    roles: &[ObjectRole],
    budgets: RoleDepthBudgets,
) -> Result<SubtreeBounds, KernelError> {
    let n = parent.len();
    if roles.len() != n {
        return Err(KernelError::InvalidGraph);
    }
    if n == 0 {
        return Ok(SubtreeBounds {
            depth: Vec::new(),
            subtree_height: Vec::new(),
            max_root_depth: Vec::new(),
            topo_order: Vec::new(),
        });
    }

    let mut child_cnt = try_vec_filled(n, 0u32)?;
    let mut roots = Vec::new();
    let mut total_edges = 0usize;
    for (i, &p) in parent.iter().enumerate() {
        if p == NO_PARENT {
            try_push(&mut roots, i as u32)?;
        } else {
            let pu = p as usize;
            if pu >= n {
                return Err(KernelError::InvalidGraph);
            }
            if pu == i {
                return Err(KernelError::Cycle);
            }
            child_cnt[pu] += 1;
            total_edges += 1;
        }
    }

    let mut child_off = try_vec_filled(n + 1, 0u32)?;
    let mut acc = 0u32;
    for i in 0..n {
        child_off[i] = acc;
        acc += child_cnt[i];
    }
    child_off[n] = acc;
    let mut child_list = try_vec_filled(total_edges, 0u32)?;
    let mut write_pos = try_vec_cap::<u32>(n)?;
    write_pos.extend_from_slice(&child_off[..n]);
    for (i, &p) in parent.iter().enumerate() {
        if p != NO_PARENT {
            let pos = write_pos[p as usize] as usize;
            child_list[pos] = i as u32;
            write_pos[p as usize] += 1;
        }
    }

    let mut depth = try_vec_filled(n, 0u8)?;
    let mut topo_order = try_vec_cap::<u32>(n)?;
    let mut stack = try_vec_cap::<u32>(64.min(n))?;
    for &r in &roots {
        try_push(&mut stack, r)?;
        while let Some(u) = stack.pop() {
            topo_order.push(u);
            let s = child_off[u as usize] as usize;
            let e = child_off[u as usize + 1] as usize;
            for &c in child_list[s..e].iter().rev() {
                depth[c as usize] = depth[u as usize]
                    .checked_add(1)
                    .ok_or(KernelError::Overflow)?;
                try_push(&mut stack, c)?;
            }
        }
    }

    if topo_order.len() != n {
        return Err(KernelError::Cycle);
    }

    let mut subtree_height = try_vec_filled(n, 0u8)?;
    let mut max_root_depth = try_vec_cap::<u8>(n)?;
    for &role in roles {
        max_root_depth.push(budgets.limit_for(role));
    }

    for &u in topo_order.iter().rev() {
        let p = parent[u as usize];
        if p != NO_PARENT {
            let h = subtree_height[u as usize].saturating_add(1);
            if h > subtree_height[p as usize] {
                subtree_height[p as usize] = h;
            }
            let allowed_p = max_root_depth[u as usize].saturating_sub(1);
            if allowed_p < max_root_depth[p as usize] {
                max_root_depth[p as usize] = allowed_p;
            }
        }
    }

    Ok(SubtreeBounds {
        depth,
        subtree_height,
        max_root_depth,
        topo_order,
    })
}

/// Validate that a delta forest is acyclic and strictly obeys `depth[u] <= budgets.limit_for(roles[u]) <= budgets.max_depth`
/// for every node `u`.
pub fn validate_delta_forest(
    parent: &[u32],
    roles: &[ObjectRole],
    budgets: RoleDepthBudgets,
) -> Result<SubtreeBounds, KernelError> {
    let bounds = compute_subtree_bounds(parent, roles, budgets)?;
    for i in 0..parent.len() {
        let cap = budgets.limit_for(roles[i]);
        if bounds.depth[i] > cap || bounds.depth[i] > budgets.max_depth {
            return Err(KernelError::InvalidGraph);
        }
    }
    Ok(bounds)
}

/// Descriptor of a remaining Stage-3 root base entering Stage-4 cross-path deduplication.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct CrossPathRoot<'a> {
    pub oid: Oid,
    pub sketch: HybridSketch,
    pub path: &'a [u8],
    pub recency: u32,
    pub role: ObjectRole,
    /// Exact bottom-up subtree height (`actual_sub_h`) beneath this root.
    pub subtree_height: u8,
    /// Maximum depth at which this root may be placed without causing itself or any
    /// descendant to exceed its role budget or `max_depth`.
    pub max_root_depth: u8,
}

/// Caller-configurable budgets for Stage 4 cross-path LSH candidate discovery.
///
/// PR 2 binds `memory_budget_bytes` to `pack.windowMemory` / `repack.plannerMemoryLimit`
/// to enforce a hard RSS cap.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct CrossPathConfig {
    /// Maximum candidate bases returned per child root (default: `4`).
    pub top_k: usize,
    /// Optional hard memory cap in bytes covering the index, radix scratch, and hit buffers.
    pub memory_budget_bytes: Option<usize>,
    /// Optional cap on the number of indexed roots (selects largest roots first deterministically).
    pub max_indexed_roots: Option<usize>,
    /// Optional cap on total candidate hits retained across all 19 views.
    pub max_total_hits: Option<usize>,
}

impl Default for CrossPathConfig {
    fn default() -> Self {
        Self {
            top_k: 4,
            memory_budget_bytes: None,
            max_indexed_roots: None,
            max_total_hits: None,
        }
    }
}

/// One scored cross-path candidate pair in canonical DAG order (`base_canon < child_canon`).
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct CrossPathHit {
    pub child_canon: u32,
    pub base_canon: u32,
    pub score: u64,
}

/// Per-view operation counters for Stage 4 cross-path discovery.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct CrossPathViewStats {
    pub pair_comparisons: usize,
    pub bloom_rejections: usize,
    pub similarity_rejections: usize,
    pub hits_accepted: usize,
    pub hit_budget_capped: bool,
}

/// Aggregate counters for Stage 4 cross-path discovery.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct CrossPathStats {
    pub indexed_roots: usize,
    pub views_scanned: usize,
    pub pair_comparisons: usize,
    pub bloom_rejections: usize,
    pub similarity_rejections: usize,
    pub hits_accepted: usize,
    pub estimated_memory_bytes: usize,
    pub budget_capped: bool,
}

/// Heap-backed reusable scratch buffers for a single Stage-4 LSH view scan
/// (keeps stack frames small even under a 256 KiB stack budget).
#[derive(Default)]
pub struct CrossPathViewScratch {
    pairs: Vec<(u64, u32)>,
    radix_tmp: Vec<(u64, u32)>,
    counts: Vec<u32>,
    offsets: Vec<usize>,
    write_pos: Vec<usize>,
}

impl CrossPathViewScratch {
    pub fn new() -> Self {
        Self::default()
    }
}

/// Clamp the candidate window before computing pair counts. The caller passes
/// n - 1 only after checking n > 1, so adding one to the result is safe.
const fn checked_window_bound(window: u64, limit: u64) -> u64 {
    if window < limit { window } else { limit }
}

/// Exact maximum number of candidate pair comparisons performed by a sliding
/// window of width `window` over `n` sorted items.
#[inline]
const fn max_window_pairs(n: usize, window: usize) -> usize {
    if n <= 1 {
        return 0;
    }
    let w = checked_window_bound(window as u64, (n - 1) as u64) as usize;
    let full = n - 1 - w;
    full.saturating_mul(w)
        .saturating_add(w.saturating_mul(w + 1) / 2)
}

/// Canonicalized Stage-4 cross-path LSH inverted index supporting both sequential
/// execution ([`discover_cross_path_candidates`]) and parallel per-view execution
/// across caller-managed worker threads (`&self` is `Sync`).
pub struct CrossPathIndex {
    total_roots: usize,
    top_k: usize,
    hit_cap_total: usize,
    estimated_memory_bytes: usize,
    budget_capped: bool,
    canon_to_input: Vec<u32>,
    sketches: Vec<HybridSketch>,
    path_keys: Vec<[u64; 3]>,
}

impl CrossPathIndex {
    /// Build a canonicalized Stage-4 cross-path index sorted in strict cycle-free
    /// DAG order `(size DESC, recency ASC, oid ASC)`, respecting `config` memory
    /// and candidate caps.
    pub fn build(
        roots: &[CrossPathRoot<'_>],
        config: CrossPathConfig,
    ) -> Result<Self, KernelError> {
        let total_roots = roots.len();
        if total_roots >= NO_PARENT as usize {
            return Err(KernelError::Overflow);
        }
        if total_roots < 2 || config.top_k == 0 {
            return Ok(Self {
                total_roots,
                top_k: config.top_k,
                hit_cap_total: 0,
                estimated_memory_bytes: 0,
                budget_capped: false,
                canon_to_input: Vec::new(),
                sketches: Vec::new(),
                path_keys: Vec::new(),
            });
        }

        // Include merge top-k slot overhead per indexed root so `estimated_memory_bytes`
        // accounts for index + radix scratch + top-k merge buffers.
        let bytes_per_root = CROSS_PATH_BYTES_PER_ROOT
            .saturating_add(config.top_k.saturating_mul(16))
            .saturating_add(48);

        // Determine deterministic root and hit caps from memory / explicit budgets.
        let mut root_cap = config
            .max_indexed_roots
            .unwrap_or(total_roots)
            .min(total_roots);
        let mut hit_cap_total = config.max_total_hits.unwrap_or(usize::MAX);
        let mut budget_capped = root_cap < total_roots;

        if let Some(budget) = config.memory_budget_bytes {
            let min_needed =
                RADIX_SCRATCH_FIXED_BYTES.saturating_add(bytes_per_root.saturating_mul(2));
            if budget < min_needed {
                return Ok(Self {
                    total_roots,
                    top_k: config.top_k,
                    hit_cap_total: 0,
                    estimated_memory_bytes: 0,
                    budget_capped: true,
                    canon_to_input: Vec::new(),
                    sketches: Vec::new(),
                    path_keys: Vec::new(),
                });
            }
            let avail = budget - RADIX_SCRATCH_FIXED_BYTES;
            let root_budget = avail.saturating_mul(3) / 4;
            let mem_root_cap = (root_budget / bytes_per_root).max(2);
            if mem_root_cap < root_cap {
                root_cap = mem_root_cap;
                budget_capped = true;
            }
            let rem_for_hits = avail.saturating_sub(root_cap.saturating_mul(bytes_per_root));
            let mem_hit_cap = rem_for_hits / core::mem::size_of::<CrossPathHit>();
            if mem_hit_cap < hit_cap_total {
                hit_cap_total = mem_hit_cap;
            }
        }

        if root_cap < 2 {
            return Ok(Self {
                total_roots,
                top_k: config.top_k,
                hit_cap_total: 0,
                estimated_memory_bytes: 0,
                budget_capped: true,
                canon_to_input: Vec::new(),
                sketches: Vec::new(),
                path_keys: Vec::new(),
            });
        }

        // Canonical strict DAG order: `(size DESC, recency ASC, oid ASC)`.
        let mut order: Vec<u32> = try_vec_cap(total_roots)?;
        for i in 0..total_roots {
            order.push(i as u32);
        }
        order.sort_unstable_by(|&a, &b| {
            let ra = &roots[a as usize];
            let rb = &roots[b as usize];
            rb.sketch
                .size
                .cmp(&ra.sketch.size)
                .then_with(|| ra.recency.cmp(&rb.recency))
                .then_with(|| ra.oid.cmp(&rb.oid))
                .then_with(|| ra.path.cmp(rb.path))
                .then_with(|| ra.sketch.cmp(&rb.sketch))
                .then_with(|| ra.role.cmp(&rb.role))
                .then_with(|| a.cmp(&b))
        });
        order.truncate(root_cap);
        let canon_to_input = if order.len() < order.capacity() {
            let mut shrunk = try_vec_cap::<u32>(order.len())?;
            shrunk.extend_from_slice(&order);
            shrunk
        } else {
            order
        };

        let indexed = canon_to_input.len();
        let mut sketches = try_vec_cap::<HybridSketch>(indexed)?;
        let mut path_keys = try_vec_cap::<[u64; 3]>(indexed)?;
        for &inp in &canon_to_input {
            let r = &roots[inp as usize];
            sketches.push(r.sketch);
            path_keys.push(compute_path_keys(r.path));
        }

        // Exact upper bound on hits across the 19 views: 2 path views with window 6
        // plus 17 views with window 4.
        let max_possible_hits = max_window_pairs(indexed, 6)
            .saturating_mul(2)
            .saturating_add(max_window_pairs(indexed, 4).saturating_mul(17));
        let planned_hits = hit_cap_total.min(max_possible_hits);
        let planned_hit_bytes = planned_hits.saturating_mul(core::mem::size_of::<CrossPathHit>());
        let estimated_memory_bytes = RADIX_SCRATCH_FIXED_BYTES
            .saturating_add(indexed.saturating_mul(bytes_per_root))
            .saturating_add(planned_hit_bytes);

        Ok(Self {
            total_roots,
            top_k: config.top_k,
            hit_cap_total,
            estimated_memory_bytes,
            budget_capped,
            canon_to_input,
            sketches,
            path_keys,
        })
    }

    #[inline]
    fn max_hits_for_view(&self, view_id: usize) -> usize {
        if self.hit_cap_total == usize::MAX {
            usize::MAX
        } else {
            let base = self.hit_cap_total / CROSS_PATH_VIEWS;
            let extra = usize::from(view_id < (self.hit_cap_total % CROSS_PATH_VIEWS));
            base + extra
        }
    }

    pub const fn num_views(&self) -> usize {
        CROSS_PATH_VIEWS
    }

    pub fn indexed_count(&self) -> usize {
        self.sketches.len()
    }

    pub const fn total_roots(&self) -> usize {
        self.total_roots
    }

    pub fn canon_to_input(&self) -> &[u32] {
        &self.canon_to_input
    }

    pub const fn estimated_memory_bytes(&self) -> usize {
        self.estimated_memory_bytes
    }

    pub const fn was_budget_capped(&self) -> bool {
        self.budget_capped
    }

    /// Scan a single Stage-4 LSH view (`0..19`) using the 11-bit MSB radix-bucketed
    /// CSR sort and strictly `AND`-gated Bloom rejection.
    pub fn scan_view(
        &self,
        view_id: usize,
        scratch: &mut CrossPathViewScratch,
    ) -> Result<(Vec<CrossPathHit>, CrossPathViewStats), KernelError> {
        let mut vstats = CrossPathViewStats::default();
        let n = self.sketches.len();
        let view_hit_cap = self.max_hits_for_view(view_id);
        if n < 2 || view_id >= CROSS_PATH_VIEWS || view_hit_cap == 0 {
            if n >= 2 && view_id < CROSS_PATH_VIEWS && view_hit_cap == 0 {
                vstats.hit_budget_capped = true;
            }
            return Ok((Vec::new(), vstats));
        }

        scratch.pairs.clear();
        if scratch.pairs.capacity() < n {
            scratch
                .pairs
                .try_reserve_exact(n - scratch.pairs.len())
                .map_err(|_| KernelError::Allocation)?;
        }

        match view_id {
            0 => {
                for (i, keys) in self.path_keys.iter().enumerate() {
                    scratch.pairs.push((keys[0], i as u32));
                }
            }
            1 => {
                for (i, keys) in self.path_keys.iter().enumerate() {
                    scratch.pairs.push((keys[1], i as u32));
                }
            }
            2 => {
                for (i, keys) in self.path_keys.iter().enumerate() {
                    scratch.pairs.push((keys[2], i as u32));
                }
            }
            3..=10 => {
                let off = (view_id - 3) * 4;
                for (i, sk) in self.sketches.iter().enumerate() {
                    let key = (u64::from(sk.lanes[off]) << 32) | u64::from(sk.lanes[off + 1]);
                    scratch.pairs.push((key, i as u32));
                }
            }
            11..=18 => {
                let x = view_id - 11;
                let rot = x >> 1;
                let shift = if (x & 1) == 0 { 0u32 } else { 32u32 };
                for (i, sk) in self.sketches.iter().enumerate() {
                    scratch
                        .pairs
                        .push((sk.xor_fp[rot].rotate_left(shift), i as u32));
                }
            }
            _ => return Ok((Vec::new(), vstats)),
        }

        radix_sort_pairs(
            &mut scratch.pairs,
            &mut scratch.radix_tmp,
            &mut scratch.counts,
            &mut scratch.offsets,
            &mut scratch.write_pos,
        )?;

        let (window, require_equal_key, path_bonus) = match view_id {
            0 | 1 => (6usize, true, true),
            2 => (4usize, true, true),
            3..=10 => (4usize, true, false),
            _ => (4usize, false, false),
        };

        let mut out_hits: Vec<CrossPathHit> = Vec::new();
        for pos in 0..n {
            let (ku, u) = scratch.pairs[pos];
            let end = (pos + 1 + window).min(n);
            for &(kv, v) in &scratch.pairs[pos + 1..end] {
                if require_equal_key && kv != ku {
                    break;
                }
                vstats.pair_comparisons += 1;
                if let Some(hit) =
                    score_cross_path_pair(&self.sketches, u, v, path_bonus, &mut vstats)
                {
                    if out_hits.len() >= view_hit_cap {
                        vstats.hit_budget_capped = true;
                        return Ok((out_hits, vstats));
                    }
                    try_push(&mut out_hits, hit)?;
                    vstats.hits_accepted += 1;
                }
            }
        }

        Ok((out_hits, vstats))
    }

    /// Deterministically merge candidate hits from all scanned views into per-input-index
    /// ranked base candidate lists (`top_k` per child, highest score first, canonical
    /// base index tie-break).
    pub fn merge_view_hits(
        &self,
        view_hits: &[Vec<CrossPathHit>],
    ) -> Result<Vec<Vec<u32>>, KernelError> {
        let mut out: Vec<Vec<u32>> = try_vec_cap(self.total_roots)?;
        for _ in 0..self.total_roots {
            out.push(Vec::new());
        }
        let indexed = self.sketches.len();
        if indexed < 2 || self.top_k == 0 {
            return Ok(out);
        }

        let mut best: Vec<Vec<(u64, u32)>> = try_vec_cap(indexed)?;
        for _ in 0..indexed {
            best.push(Vec::new());
        }

        for hits in view_hits {
            for &hit in hits {
                let child = hit.child_canon as usize;
                if child >= indexed || hit.base_canon >= hit.child_canon {
                    continue;
                }
                let slot = &mut best[child];
                if let Some(existing) = slot.iter_mut().find(|x| x.1 == hit.base_canon) {
                    if hit.score > existing.0 {
                        existing.0 = hit.score;
                    }
                    continue;
                }
                if slot.len() < self.top_k {
                    try_push(slot, (hit.score, hit.base_canon))?;
                } else if let Some((worst_idx, &(worst_score, worst_base))) =
                    slot.iter().enumerate().min_by(|a, b| {
                        // Worst entry has lowest score; on score tie, largest canonical base index.
                        a.1.0.cmp(&b.1.0).then_with(|| b.1.1.cmp(&a.1.1))
                    })
                    && (hit.score > worst_score
                        || (hit.score == worst_score && hit.base_canon < worst_base))
                {
                    slot[worst_idx] = (hit.score, hit.base_canon);
                }
            }
        }

        for (child_canon, mut cands) in best.into_iter().enumerate() {
            if cands.is_empty() {
                continue;
            }
            // Highest score first; canonical base index ascending on exact ties.
            cands.sort_unstable_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
            let child_input = self.canon_to_input[child_canon] as usize;
            let mapped = &mut out[child_input];
            mapped
                .try_reserve_exact(cands.len())
                .map_err(|_| KernelError::Allocation)?;
            for (_, base_canon) in cands {
                mapped.push(self.canon_to_input[base_canon as usize]);
            }
        }

        Ok(out)
    }
}

/// Results returned by [`discover_cross_path_candidates`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct CrossPathDiscovery {
    /// For each caller input index `i`, up to `config.top_k` candidate base input indices,
    /// guaranteed to lie strictly earlier in canonical DAG order `(size DESC, recency ASC, oid ASC)`.
    pub candidates: Vec<Vec<u32>>,
    pub stats: CrossPathStats,
}

/// Run Stage-4 cross-path LSH candidate discovery sequentially across all 19 views.
pub fn discover_cross_path_candidates(
    roots: &[CrossPathRoot<'_>],
    config: CrossPathConfig,
) -> Result<CrossPathDiscovery, KernelError> {
    let index = CrossPathIndex::build(roots, config)?;
    let mut stats = CrossPathStats {
        indexed_roots: index.indexed_count(),
        estimated_memory_bytes: index.estimated_memory_bytes(),
        budget_capped: index.was_budget_capped(),
        ..CrossPathStats::default()
    };

    if index.indexed_count() < 2 || config.top_k == 0 {
        let mut empty = try_vec_cap(roots.len())?;
        for _ in 0..roots.len() {
            empty.push(Vec::new());
        }
        return Ok(CrossPathDiscovery {
            candidates: empty,
            stats,
        });
    }

    let mut scratch = CrossPathViewScratch::new();
    let mut all_hits: Vec<Vec<CrossPathHit>> = try_vec_cap(CROSS_PATH_VIEWS)?;
    for view_id in 0..CROSS_PATH_VIEWS {
        let (hits, vstats) = index.scan_view(view_id, &mut scratch)?;
        stats.views_scanned += 1;
        stats.pair_comparisons = stats
            .pair_comparisons
            .saturating_add(vstats.pair_comparisons);
        stats.bloom_rejections = stats
            .bloom_rejections
            .saturating_add(vstats.bloom_rejections);
        stats.similarity_rejections = stats
            .similarity_rejections
            .saturating_add(vstats.similarity_rejections);
        stats.hits_accepted = stats.hits_accepted.saturating_add(vstats.hits_accepted);
        stats.budget_capped |= vstats.hit_budget_capped;
        all_hits.push(hits);
    }

    let candidates = index.merge_view_hits(&all_hits)?;
    Ok(CrossPathDiscovery { candidates, stats })
}

fn compute_path_keys(path: &[u8]) -> [u64; 3] {
    let (dir, bn) = match path.iter().rposition(|&b| b == b'/') {
        Some(idx) => (&path[..idx], &path[idx + 1..]),
        None => (&[][..], path),
    };
    let ext = match bn.iter().rposition(|&b| b == b'.') {
        Some(idx) => &bn[idx + 1..],
        None => &[][..],
    };
    let stem_len = bn
        .iter()
        .position(|&b| b == b'@' || b == b'-' || b == b'.')
        .map_or(14, |pos| pos.clamp(4, 16))
        .min(bn.len());
    let h_ext = hash_bytes(ext);
    let h_bn = hash_bytes(bn);
    let h_stem = hash_bytes(&bn[..stem_len]);
    let h_dir = hash_bytes(dir);
    [
        mix64(h_ext ^ h_bn.rotate_left(29)),
        mix64(h_ext ^ h_stem.rotate_left(29)),
        mix64(h_dir ^ h_ext.rotate_left(29)),
    ]
}

#[inline]
fn score_cross_path_pair(
    sketches: &[HybridSketch],
    a: u32,
    b: u32,
    path_bonus: bool,
    stats: &mut CrossPathViewStats,
) -> Option<CrossPathHit> {
    if a == b {
        return None;
    }
    let (base_canon, child_canon) = if a < b { (a, b) } else { (b, a) };
    let sb = &sketches[base_canon as usize];
    let sc = &sketches[child_canon as usize];

    // 1. Strictly AND-gated 256-bit Feature Bloom rejection FIRST (never an OR gate).
    let (miss_bits, tgt_bits) = HybridSketch::bloom_missing_counts(sb, sc);
    let max_miss_pct = if path_bonus { 78u64 } else { 70u64 };
    if tgt_bits > 0 && u64::from(miss_bits) * 100 > u64::from(tgt_bits) * max_miss_pct {
        stats.bloom_rejections += 1;
        return None;
    }

    // 2. Require MinHash Jaccard OR XOR-FP parity similarity (strictly AND with Bloom above).
    let hd = sc.xor_hamming(sb);
    let eq = sc.jaccard_matches(sb);
    let similar = if path_bonus {
        eq >= 3 || hd <= 84
    } else {
        eq >= 5 || hd <= 68
    };
    if !similar {
        stats.similarity_rejections += 1;
        return None;
    }

    // Fixed-point deterministic score in millionths.
    let j_part = u64::from(eq) * 550_000 / (SKETCH_LANES as u64);
    let bloom_part = (u64::from(tgt_bits - miss_bits) * 350_000)
        .checked_div(u64::from(tgt_bits))
        .unwrap_or(350_000);
    let xor_part = if hd < 64 {
        u64::from(64 - hd) * 350_000 / 64
    } else {
        0
    };
    let path_part = if path_bonus { 120_000 } else { 0 };

    Some(CrossPathHit {
        child_canon,
        base_canon,
        score: j_part + bloom_part + xor_part + path_part,
    })
}

/// Cache-local `O(N)` 11-bit MSB radix-bucketed CSR sort for flat `(u64, u32)` keys.
fn radix_sort_pairs(
    pairs: &mut Vec<(u64, u32)>,
    scratch: &mut Vec<(u64, u32)>,
    counts: &mut Vec<u32>,
    offsets: &mut Vec<usize>,
    write_pos: &mut Vec<usize>,
) -> Result<(), KernelError> {
    let n = pairs.len();
    if n < 4096 {
        pairs.sort_unstable();
        return Ok(());
    }

    if counts.len() < RADIX_BUCKETS {
        counts
            .try_reserve_exact(RADIX_BUCKETS - counts.len())
            .map_err(|_| KernelError::Allocation)?;
        counts.resize(RADIX_BUCKETS, 0);
    }
    counts[..RADIX_BUCKETS].fill(0);

    if offsets.len() < RADIX_BUCKETS + 1 {
        offsets
            .try_reserve_exact(RADIX_BUCKETS + 1 - offsets.len())
            .map_err(|_| KernelError::Allocation)?;
        offsets.resize(RADIX_BUCKETS + 1, 0);
    }
    if write_pos.len() < RADIX_BUCKETS {
        write_pos
            .try_reserve_exact(RADIX_BUCKETS - write_pos.len())
            .map_err(|_| KernelError::Allocation)?;
        write_pos.resize(RADIX_BUCKETS, 0);
    }

    for &(k, _) in pairs.iter() {
        counts[(k >> RADIX_SHIFT) as usize] += 1;
    }
    let mut sum = 0usize;
    for b in 0..RADIX_BUCKETS {
        offsets[b] = sum;
        write_pos[b] = sum;
        sum += counts[b] as usize;
    }
    offsets[RADIX_BUCKETS] = sum;

    if scratch.len() < n {
        scratch
            .try_reserve_exact(n - scratch.len())
            .map_err(|_| KernelError::Allocation)?;
        scratch.resize(n, (0, 0));
    }
    for &(k, v) in pairs.iter() {
        let b = (k >> RADIX_SHIFT) as usize;
        let p = write_pos[b];
        scratch[p] = (k, v);
        write_pos[b] = p + 1;
    }
    for b in 0..RADIX_BUCKETS {
        let s = offsets[b];
        let e = offsets[b + 1];
        if e - s > 1 {
            scratch[s..e].sort_unstable();
        }
    }
    pairs.clear();
    pairs.extend_from_slice(&scratch[..n]);
    Ok(())
}

/// Candidate cross-path edge evaluated by the caller (e.g. after delta compression)
/// awaiting deterministic DAG depth acceptance.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct CrossPathProposal {
    /// Caller input index of the child root being re-parented.
    pub child: u32,
    /// Caller input index of the proposed base root.
    pub base: u32,
    /// Higher score wins when multiple valid proposals target the same child.
    pub score: u64,
}

/// Result of deterministic Stage-4 DAG edge acceptance.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct CrossPathAcceptance {
    /// Accepted parent input index per root (`NO_PARENT` if root stayed at depth 0).
    pub parent: Vec<u32>,
    /// Final depth of each root after multi-hop Stage-4 attachment.
    pub depth: Vec<u8>,
    pub accepted_edges: usize,
    pub rejected_depth: usize,
    pub rejected_order: usize,
}

/// Lift u8 subtree depth arithmetic to words. Zero denotes overflow;
/// successful depths are in 1..=255. Role/global caps remain caller checks.
fn checked_cross_path_slack(parent: u64, height: u64) -> u64 {
    if parent <= 254 && height <= 254 - parent {
        parent + height + 1
    } else {
        0
    }
}

/// Deterministically accept Stage-4 cross-path edges in strict canonical DAG order
/// `(size DESC, recency ASC, oid ASC)`, re-validating every root's `subtree_height`,
/// `max_root_depth`, and role budget so NO root or descendant can ever exceed its
/// budget or `budgets.max_depth`.
pub fn accept_cross_path_edges(
    roots: &[CrossPathRoot<'_>],
    proposals: &[CrossPathProposal],
    budgets: RoleDepthBudgets,
) -> Result<CrossPathAcceptance, KernelError> {
    let n = roots.len();
    if n == 0 {
        return Ok(CrossPathAcceptance {
            parent: Vec::new(),
            depth: Vec::new(),
            accepted_edges: 0,
            rejected_depth: 0,
            rejected_order: 0,
        });
    }
    if n >= NO_PARENT as usize {
        return Err(KernelError::Overflow);
    }

    // Canonical DAG order identical to `CrossPathIndex::build`.
    let mut canon_to_input: Vec<u32> = try_vec_cap(n)?;
    for i in 0..n {
        canon_to_input.push(i as u32);
    }
    canon_to_input.sort_unstable_by(|&a, &b| {
        let ra = &roots[a as usize];
        let rb = &roots[b as usize];
        rb.sketch
            .size
            .cmp(&ra.sketch.size)
            .then_with(|| ra.recency.cmp(&rb.recency))
            .then_with(|| ra.oid.cmp(&rb.oid))
            .then_with(|| ra.path.cmp(rb.path))
            .then_with(|| ra.sketch.cmp(&rb.sketch))
            .then_with(|| ra.role.cmp(&rb.role))
            .then_with(|| a.cmp(&b))
    });

    let mut input_to_canon = try_vec_filled(n, 0u32)?;
    for (ci, &inp) in canon_to_input.iter().enumerate() {
        input_to_canon[inp as usize] = ci as u32;
    }

    // Normalize and group valid proposals by `child_canon`.
    let mut by_child: Vec<(u32, u64, u32)> = Vec::new();
    let mut rejected_order = 0usize;
    for &prop in proposals {
        if (prop.child as usize) >= n || (prop.base as usize) >= n {
            rejected_order += 1;
            continue;
        }
        let child_c = input_to_canon[prop.child as usize];
        let base_c = input_to_canon[prop.base as usize];
        if base_c >= child_c {
            // Reject self-loops and backward/cyclic DAG edges.
            rejected_order += 1;
            continue;
        }
        try_push(&mut by_child, (child_c, prop.score, base_c))?;
    }

    // Sort by `(child_canon ASC, score DESC, base_canon ASC)` — strict total order.
    by_child.sort_unstable_by(|a, b| {
        a.0.cmp(&b.0)
            .then_with(|| b.1.cmp(&a.1))
            .then_with(|| a.2.cmp(&b.2))
    });

    let mut c_parent = try_vec_filled(n, NO_PARENT)?;
    let mut c_depth = try_vec_filled(n, 0u8)?;
    let mut accepted_edges = 0usize;
    let mut rejected_depth = 0usize;

    let mut cursor = 0usize;
    while cursor < by_child.len() {
        let child_c = by_child[cursor].0;
        let child_inp = canon_to_input[child_c as usize] as usize;
        let child_root = &roots[child_inp];
        let child_role_cap = budgets.limit_for(child_root.role);
        let child_eff_cap = child_root.max_root_depth.min(child_role_cap);

        let mut accepted = false;
        while cursor < by_child.len() && by_child[cursor].0 == child_c {
            let base_c = by_child[cursor].2;
            cursor += 1;
            if accepted {
                continue;
            }
            let deepest_desc = checked_cross_path_slack(
                u64::from(c_depth[base_c as usize]),
                u64::from(child_root.subtree_height),
            );
            if deepest_desc == 0 {
                rejected_depth += 1;
                continue;
            }
            // The checked slack proves both sums fit in a byte.
            let new_d = c_depth[base_c as usize] + 1;
            if new_d > child_eff_cap || deepest_desc > u64::from(budgets.max_depth) {
                rejected_depth += 1;
                continue;
            }
            c_parent[child_c as usize] = base_c;
            c_depth[child_c as usize] = new_d;
            accepted_edges += 1;
            accepted = true;
        }
    }

    let mut parent = try_vec_filled(n, NO_PARENT)?;
    let mut depth = try_vec_filled(n, 0u8)?;
    for ci in 0..n {
        let inp = canon_to_input[ci] as usize;
        parent[inp] = if c_parent[ci] == NO_PARENT {
            NO_PARENT
        } else {
            canon_to_input[c_parent[ci] as usize]
        };
        depth[inp] = c_depth[ci];
    }

    Ok(CrossPathAcceptance {
        parent,
        depth,
        accepted_edges,
        rejected_depth,
        rejected_order,
    })
}

/// Metadata for Stage-5 unified CSR pack emission ordering.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct EmissionNode {
    pub oid: Oid,
    pub kind: ObjectKind,
    pub recency: u32,
    pub role: ObjectRole,
}

#[inline]
const fn emit_kind_slot(kind: u8) -> u8 {
    if kind == 0 {
        3 // Blob
    } else if kind == 1 {
        2 // Tree
    } else if kind == 3 {
        1 // Tag
    } else {
        0 // Commit, and unused discriminants at the scalar boundary.
    }
}

/// Compute a 100% deterministic, permutation-invariant Stage-5 emission order using a
/// flat 2-Vec CSR children graph (`Commits -> Tags -> Trees -> Blobs`, HEAD/recent tips
/// first, light-child-first DFS, base strictly before every descendant).
///
/// Rejects invalid parent indices or cross-kind delta edges (`KernelError::InvalidGraph`),
/// and cycles (`KernelError::Cycle`).
pub fn compute_emission_order(
    nodes: &[EmissionNode],
    parent: &[u32],
) -> Result<Vec<u32>, KernelError> {
    let n = nodes.len();
    if parent.len() != n {
        return Err(KernelError::InvalidGraph);
    }
    if n == 0 {
        return Ok(Vec::new());
    }
    if n >= NO_PARENT as usize {
        return Err(KernelError::Overflow);
    }

    let mut child_cnt = try_vec_filled(n, 0u32)?;
    let mut roots_by_kind: [Vec<u32>; 4] = [Vec::new(), Vec::new(), Vec::new(), Vec::new()];
    let mut total_edges = 0usize;

    for i in 0..n {
        let p = parent[i];
        if p == NO_PARENT {
            try_push(
                &mut roots_by_kind[usize::from(emit_kind_slot(nodes[i].kind as u8))],
                i as u32,
            )?;
        } else {
            let pu = p as usize;
            if pu >= n {
                return Err(KernelError::InvalidGraph);
            }
            if pu == i {
                return Err(KernelError::Cycle);
            }
            if nodes[i].kind != nodes[pu].kind {
                return Err(KernelError::InvalidGraph);
            }
            child_cnt[pu] += 1;
            total_edges += 1;
        }
    }

    let mut child_off = try_vec_filled(n + 1, 0u32)?;
    let mut acc = 0u32;
    for i in 0..n {
        child_off[i] = acc;
        acc += child_cnt[i];
    }
    child_off[n] = acc;
    let mut child_list = try_vec_filled(total_edges, 0u32)?;
    let mut write_pos = try_vec_cap::<u32>(n)?;
    write_pos.extend_from_slice(&child_off[..n]);
    for (i, &p) in parent.iter().enumerate() {
        if p != NO_PARENT {
            let pos = write_pos[p as usize] as usize;
            child_list[pos] = i as u32;
            write_pos[p as usize] += 1;
        }
    }

    for rk in &mut roots_by_kind {
        rk.sort_unstable_by(|&a, &b| {
            let na = &nodes[a as usize];
            let nb = &nodes[b as usize];
            na.role
                .priority_rank()
                .cmp(&nb.role.priority_rank())
                .then_with(|| na.recency.cmp(&nb.recency))
                .then_with(|| na.oid.cmp(&nb.oid))
                .then_with(|| a.cmp(&b))
        });
    }

    let mut topo_order = try_vec_cap::<u32>(n)?;
    let mut stack = try_vec_cap::<u32>(64.min(n))?;
    for slot in &roots_by_kind {
        for &r in slot {
            try_push(&mut stack, r)?;
            while let Some(u) = stack.pop() {
                topo_order.push(u);
                let s = child_off[u as usize] as usize;
                let e = child_off[u as usize + 1] as usize;
                for &c in &child_list[s..e] {
                    try_push(&mut stack, c)?;
                }
            }
        }
    }

    if topo_order.len() != n {
        return Err(KernelError::Cycle);
    }

    let mut sub_size = try_vec_filled(n, 1u32)?;
    for &u in topo_order.iter().rev() {
        let p = parent[u as usize];
        if p != NO_PARENT {
            sub_size[p as usize] = sub_size[p as usize].saturating_add(sub_size[u as usize]);
        }
    }

    for i in 0..n {
        let s = child_off[i] as usize;
        let e = child_off[i + 1] as usize;
        if e - s > 1 {
            child_list[s..e].sort_unstable_by(|&a, &b| {
                let na = &nodes[a as usize];
                let nb = &nodes[b as usize];
                sub_size[a as usize]
                    .cmp(&sub_size[b as usize])
                    .then_with(|| na.role.priority_rank().cmp(&nb.role.priority_rank()))
                    .then_with(|| na.recency.cmp(&nb.recency))
                    .then_with(|| na.oid.cmp(&nb.oid))
                    .then_with(|| a.cmp(&b))
            });
        }
    }

    let mut emit_order = try_vec_cap::<u32>(n)?;
    for slot in &roots_by_kind {
        for &r in slot {
            try_push(&mut stack, r)?;
            while let Some(u) = stack.pop() {
                emit_order.push(u);
                let s = child_off[u as usize] as usize;
                let e = child_off[u as usize + 1] as usize;
                for &c in child_list[s..e].iter().rev() {
                    try_push(&mut stack, c)?;
                }
            }
        }
    }

    Ok(emit_order)
}

struct Dsu {
    p: Vec<u32>,
    r: Vec<u8>,
}

impl Dsu {
    fn new(n: usize) -> Result<Self, KernelError> {
        let mut p = try_vec_cap(n)?;
        for i in 0..n {
            p.push(i as u32);
        }
        Ok(Self {
            p,
            r: try_vec_filled(n, 0u8)?,
        })
    }

    fn find(&mut self, mut x: usize) -> usize {
        while self.p[x] as usize != x {
            let parent = self.p[x] as usize;
            self.p[x] = self.p[parent];
            x = self.p[x] as usize;
        }
        x
    }

    fn union(&mut self, a: usize, b: usize) -> bool {
        let ra = self.find(a);
        let rb = self.find(b);
        if ra == rb {
            return false;
        }
        if self.r[ra] < self.r[rb] {
            self.p[ra] = rb as u32;
        } else if self.r[ra] > self.r[rb] {
            self.p[rb] = ra as u32;
        } else {
            self.p[rb] = ra as u32;
            self.r[ra] += 1;
        }
        true
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn cross_path_rejects_each_invalid_endpoint_and_counts_proposals() -> Result<(), KernelError> {
        let root = |i, data: &[u8]| CrossPathRoot {
            oid: test_oid(HashKind::Sha1, i),
            sketch: sketch_object(ObjectKind::Blob, HashKind::Sha1, data),
            path: b"path",
            recency: i,
            role: ObjectRole::General,
            subtree_height: 0,
            max_root_depth: 255,
        };
        let mut roots = [root(0, b"long base"), root(1, b"x")];
        let proposals: Vec<_> = [(2, 0), (1, 2), (2, 2), (0, 0), (0, 1), (1, 0), (1, 0)]
            .into_iter()
            .map(|(child, base)| CrossPathProposal {
                child,
                base,
                score: 1,
            })
            .collect();
        let result = accept_cross_path_edges(&roots, &proposals, RoleDepthBudgets::default())?;
        assert_eq!(result.parent, [NO_PARENT, 0]);
        assert_eq!(result.depth, [0, 1]);
        assert_eq!(
            (
                result.accepted_edges,
                result.rejected_order,
                result.rejected_depth
            ),
            (1, 5, 0)
        );
        let empty = accept_cross_path_edges(&[], &[], RoleDepthBudgets::default())?;
        assert!(empty.parent.is_empty() && empty.depth.is_empty());
        roots[1].subtree_height = 255;
        let too_deep = accept_cross_path_edges(
            &roots,
            &proposals[5..6],
            RoleDepthBudgets::with_max_depth(255),
        )?;
        assert_eq!(too_deep.parent, [NO_PARENT, NO_PARENT]);
        assert_eq!((too_deep.accepted_edges, too_deep.rejected_depth), (0, 1));
        Ok(())
    }

    #[test]
    fn validation_rejects_role_caps_below_global_cap() {
        for (role, cap) in [
            (ObjectRole::HeadTree, 0),
            (ObjectRole::HeadBlob, 1),
            (ObjectRole::RecentBlob, 2),
            (ObjectRole::Commit, 4),
        ] {
            for depth in 0..=6usize {
                let mut parent = vec![NO_PARENT; depth + 1];
                for (i, p) in parent.iter_mut().enumerate().skip(1) {
                    *p = (i - 1) as u32;
                }
                let mut roles = vec![ObjectRole::General; depth + 1];
                roles[depth] = role;
                let result = validate_delta_forest(&parent, &roles, RoleDepthBudgets::default());
                assert_eq!(result.is_ok(), depth <= cap, "{role:?} at {depth}");
            }
        }
    }

    #[test]
    fn emission_visits_light_child_before_heavy_child() -> Result<(), KernelError> {
        let nodes: Vec<_> = (0..4)
            .map(|i| EmissionNode {
                oid: test_oid(HashKind::Sha1, i),
                kind: ObjectKind::Blob,
                role: ObjectRole::General,
                recency: 0,
            })
            .collect();
        assert_eq!(
            compute_emission_order(&nodes, &[NO_PARENT, 0, 0, 1])?,
            [0, 2, 1, 3]
        );
        let mut mixed = nodes.clone();
        mixed[1].kind = ObjectKind::Tree;
        assert_eq!(
            compute_emission_order(&mixed, &[NO_PARENT, 0, 0, 1]),
            Err(KernelError::InvalidGraph)
        );
        Ok(())
    }

    #[test]
    fn version_segment_boundary_matrix() {
        for length in 0..=64 {
            let digits = vec![b'1'; length];
            assert_eq!(is_version_segment(&digits), (2..=48).contains(&length));
        }
        for valid in [
            b"pr-1".as_slice(),
            b"PR-1",
            b"v1",
            b"V1",
            b"1.2",
            b"1.2-x",
            b"12-a",
            b"v1.2+build",
            b"1_2",
            b"1+2",
            b"1..2",
            b"123-ab",
        ] {
            assert!(is_version_segment(valid), "{valid:?}");
        }
        for invalid in [
            b"pr-".as_slice(),
            b"PR-",
            b"pr-a",
            b"PR-a",
            b"pr-1a",
            b"vA",
            b"VA",
            b"aa",
            b"1abc",
            b"12ab",
            b"1-a",
            b"1/2",
            b"1.\xff",
            b"V",
            b"v",
        ] {
            assert!(!is_version_segment(invalid), "{invalid:?}");
        }
        for byte in 0..=255u8 {
            let expected = byte.is_ascii_alphanumeric() || b".-_+".contains(&byte);
            assert_eq!(is_valid_version_char(byte), expected);
        }
    }

    #[test]
    fn formal_slack_vectors_and_all_byte_sums() -> Result<(), &'static str> {
        for parent in 0..=255u64 {
            for height in 0..=255u64 {
                let sum = parent + height + 1;
                assert_eq!(
                    checked_cross_path_slack(parent, height),
                    if sum < 256 { sum } else { 0 }
                );
            }
        }
        for line in include_str!("../../../../formal/spec/model-vectors.txt").lines() {
            if let Some(row) = line.strip_prefix("pack-slack ") {
                let fields: Vec<_> = row.split_whitespace().collect();
                let p: u64 = fields[0].parse().map_err(|_| "fixture failed")?;
                let h: u64 = fields[1].parse().map_err(|_| "fixture failed")?;
                let cap: u64 = fields[2].parse().map_err(|_| "fixture failed")?;
                let deepest = checked_cross_path_slack(p, h);
                let actual = if deepest > 0 && p < cap {
                    Some(p + 1)
                } else {
                    None
                };
                let expected = if fields[3] == "-" {
                    None
                } else {
                    Some(fields[3].parse().map_err(|_| "fixture failed")?)
                };
                assert_eq!(actual, expected, "{row}");
            }
        }
        Ok(())
    }

    #[test]
    fn exhaustive_small_forests_match_parent_walk_oracle() -> Result<(), &'static str> {
        let n = 4usize;
        let roles = [ObjectRole::General; 4];
        let nodes: Vec<_> = (0..n)
            .map(|i| EmissionNode {
                oid: test_oid(HashKind::Sha1, i as u32),
                kind: ObjectKind::Blob,
                recency: 0,
                role: roles[i],
            })
            .collect();
        for code in 0..625usize {
            let mut digits = code;
            let parent: Vec<_> = (0..n)
                .map(|_| {
                    let p = digits % 5;
                    digits /= 5;
                    if p == 4 { NO_PARENT } else { p as u32 }
                })
                .collect();
            let mut depths = vec![0u8; n];
            let mut cyclic = false;
            for (i, depth) in depths.iter_mut().enumerate() {
                let mut seen = [false; 4];
                let mut cur = i;
                while parent[cur] != NO_PARENT {
                    if seen[cur] {
                        cyclic = true;
                        break;
                    }
                    seen[cur] = true;
                    *depth += 1;
                    cur = parent[cur] as usize;
                }
            }
            let budgets = RoleDepthBudgets::with_max_depth(4);
            let computed = compute_subtree_bounds(&parent, &roles, budgets);
            let emitted = compute_emission_order(&nodes, &parent);
            if cyclic {
                assert_eq!(computed, Err(KernelError::Cycle), "{parent:?}");
                assert_eq!(emitted, Err(KernelError::Cycle), "{parent:?}");
                continue;
            }
            let bounds = computed.map_err(|_| "fixture failed")?;
            assert_eq!(bounds.depth, depths);
            let order = emitted.map_err(|_| "fixture failed")?;
            let mut sorted = order.clone();
            sorted.sort_unstable();
            assert_eq!(sorted, [0, 1, 2, 3]);
            for root in 0..n {
                let mut height = 0;
                for descendant in 0..n {
                    let mut cur = descendant;
                    while cur != root && parent[cur] != NO_PARENT {
                        cur = parent[cur] as usize;
                    }
                    if cur == root {
                        height = height.max(depths[descendant] - depths[root]);
                    }
                }
                assert_eq!(bounds.subtree_height[root], height);
                assert_eq!(bounds.max_root_depth[root], 4 - height);
                if parent[root] != NO_PARENT {
                    assert!(
                        order.iter().position(|&x| x == parent[root])
                            < order.iter().position(|&x| x == root as u32)
                    );
                }
            }
            for cap in 0..=4 {
                let result =
                    validate_delta_forest(&parent, &roles, RoleDepthBudgets::with_max_depth(cap));
                assert_eq!(result.is_ok(), depths.iter().all(|&d| d <= cap));
            }
        }
        assert_eq!(
            compute_subtree_bounds(&[4], &roles[..1], RoleDepthBudgets::default()),
            Err(KernelError::InvalidGraph)
        );
        assert_eq!(
            compute_emission_order(&nodes[..1], &[4]),
            Err(KernelError::InvalidGraph)
        );
        assert_eq!(
            compute_emission_order(&nodes, &[]),
            Err(KernelError::InvalidGraph)
        );
        assert_eq!(
            compute_subtree_bounds(&[], &roles, RoleDepthBudgets::default()),
            Err(KernelError::InvalidGraph)
        );
        Ok(())
    }

    #[test]
    fn window_pairs_and_emission_slots_match_enumeration() {
        for n in 0..100usize {
            for window in 0..105 {
                let expected = (0..n)
                    .flat_map(|i| (i + 1..n).map(move |j| (i, j)))
                    .filter(|&(i, j)| j - i <= window)
                    .count();
                assert_eq!(max_window_pairs(n, window), expected);
            }
        }
        for (slot, kind) in [
            ObjectKind::Commit,
            ObjectKind::Tag,
            ObjectKind::Tree,
            ObjectKind::Blob,
        ]
        .into_iter()
        .enumerate()
        {
            assert_eq!(usize::from(emit_kind_slot(kind as u8)), slot);
        }
    }

    use super::*;
    use alloc::{format, string::String, vec};

    fn test_oid(hash: HashKind, n: u32) -> Oid {
        match hash {
            HashKind::Sha1 => {
                let mut bytes = [0u8; 20];
                bytes[..4].copy_from_slice(&n.to_be_bytes());
                Oid::Sha1(bytes)
            }
            HashKind::Sha256 => {
                let mut bytes = [0u8; 32];
                bytes[..4].copy_from_slice(&n.to_be_bytes());
                Oid::Sha256(bytes)
            }
        }
    }

    #[test]
    fn hybrid_sketch_is_200_bytes_and_symmetric() {
        assert_eq!(core::mem::size_of::<HybridSketch>(), 200);
        let a = sketch_object(
            ObjectKind::Blob,
            HashKind::Sha1,
            b"line one\nline two\nline three\nline four\n",
        );
        let b = sketch_object(
            ObjectKind::Blob,
            HashKind::Sha1,
            b"line one\nline two\nline THREE\nline four\nline five\n",
        );
        assert_eq!(
            a.est_symmetric_diff_bytes(&b),
            b.est_symmetric_diff_bytes(&a)
        );
        assert_eq!(a.est_symmetric_diff_bytes(&a), 0);
        assert_eq!(a.xor_hamming(&a), 0);
        assert_eq!(a.jaccard_matches(&a), SKETCH_LANES as u32);
    }

    #[test]
    fn normalize_version_path_preserves_native_bytes_and_collapses_versions()
    -> Result<(), KernelError> {
        let a = b"manifests/a/Pub/Pkg/1.2.3/Pub.Pkg.yaml";
        let b = b"manifests/a/Pub/Pkg/1.2.4/Pub.Pkg.yaml";
        let na = normalize_version_path(a, false)?;
        let nb = normalize_version_path(b, false)?;
        assert_eq!(na, nb);
        assert_eq!(
            na.as_deref(),
            Some(b"manifests/a/Pub/Pkg/\0V/Pub.Pkg.yaml".as_slice())
        );

        // Tree mode normalizes the final versioned directory component (including prereleases).
        let ta = b"manifests/a/Pub/Pkg/v2.10.0-beta.1";
        let tb = b"manifests/a/Pub/Pkg/v2.11.0-rc.2";
        let expected_tree = Some(b"manifests/a/Pub/Pkg/\0V".as_slice());
        assert_eq!(normalize_version_path(ta, true)?.as_deref(), expected_tree);
        assert_eq!(normalize_version_path(tb, true)?.as_deref(), expected_tree);
        // Blob mode leaves the final component untouched when no earlier segment is versioned.
        assert_eq!(normalize_version_path(ta, false)?, None);
        assert_eq!(normalize_version_path(tb, false)?, None);
        assert_eq!(
            normalize_version_path(b"tree/PR-99/1.0_rc1", true)?.as_deref(),
            Some(b"tree/\0V/\0V".as_slice())
        );
        assert_eq!(
            normalize_version_path(b"tree/PR-99/1.0_rc1", false)?.as_deref(),
            Some(b"tree/\0V/1.0_rc1".as_slice())
        );

        // Non-UTF8 native bytes outside version segments survive untouched.
        let raw = b"pkg/\xff\xfe/2025-12-25/data-\x80.bin";
        assert_eq!(
            normalize_version_path(raw, false)?.as_deref(),
            Some(b"pkg/\xff\xfe/\0V/data-\x80.bin".as_slice())
        );

        // Ordinary source paths and non-version `v*` identifiers are left untouched (`None`).
        assert_eq!(
            normalize_version_path(b"src/gateway/server.ts", false)?,
            None
        );
        assert_eq!(normalize_version_path(b"src/v2_handler/v2.rs", true)?, None);
        assert_eq!(
            normalize_version_path(b"drivers/net/ethernet/intel/e1000/e1000_main.c", false)?,
            None
        );
        Ok(())
    }

    #[test]
    fn commit_delta_gate_enforces_25pct_and_96b_thresholds() {
        let gate = CommitDeltaGate::default();
        assert!(gate.accepts(400, 300)); // 25%, 100 B
        assert!(!gate.accepts(400, 301)); // 24.75% < 25%
        assert!(!gate.accepts(200, 105)); // 47.5%, 95 B < 96 B
        assert!(gate.accepts(200, 104)); // 48%, 96 B
        assert!(!gate.accepts(50, 0)); // 50 B < 96 B
        assert!(!gate.accepts(500, 500));
    }

    #[test]
    fn hierarchical_contraction_handles_depth_0_1_and_40_and_roles() -> Result<(), KernelError> {
        let n = 400usize;
        let mut members = Vec::with_capacity(n);
        let mut hist_edges = Vec::with_capacity(n - 1);
        let mut body = String::new();
        for i in 0..n {
            body.push_str(&format!("line-{i:05}-payload-content-for-version\n"));
            let role = match i {
                0 => ObjectRole::HeadTree,
                1 => ObjectRole::HeadBlob,
                2..=33 => ObjectRole::RecentBlob,
                34..=40 => ObjectRole::Commit,
                _ => ObjectRole::General,
            };
            members.push(GroupMember {
                oid: test_oid(HashKind::Sha1, i as u32),
                sketch: sketch_object(ObjectKind::Blob, HashKind::Sha1, body.as_bytes()),
                recency: i as u32,
                role,
            });
            if i > 0 {
                hist_edges.push((i as u32, (i - 1) as u32));
            }
        }

        for max_depth in [0u8, 1, 4, 40] {
            let budgets = RoleDepthBudgets::with_max_depth(max_depth);
            let plan = plan_group(&members, &hist_edges, budgets)?;
            assert_eq!(plan.dfs_order.len(), n);

            let roles: Vec<ObjectRole> = members.iter().map(|m| m.role).collect();
            let bounds = validate_delta_forest(&plan.parent, &roles, budgets)?;
            assert_eq!(bounds.depth, plan.depth);
            assert_eq!(bounds.subtree_height, plan.subtree_height);
            assert_eq!(bounds.max_root_depth, plan.max_root_depth);

            // Verify strict base-before-target ordering in dfs_order.
            let mut seen = vec![false; n];
            for &u in &plan.dfs_order {
                let p = plan.parent[u as usize];
                if p != NO_PARENT {
                    assert!(seen[p as usize], "parent emitted after child");
                    assert_eq!(plan.depth[u as usize], plan.depth[p as usize] + 1);
                } else {
                    assert_eq!(plan.depth[u as usize], 0);
                }
                assert!(plan.depth[u as usize] <= budgets.limit_for(members[u as usize].role));
                assert!(plan.depth[u as usize] + plan.subtree_height[u as usize] <= max_depth);
                seen[u as usize] = true;
            }
        }
        Ok(())
    }

    #[test]
    fn cross_path_discovery_respects_bloom_gate_and_memory_budget() -> Result<(), KernelError> {
        let mut v1 = String::new();
        for i in 0..300 {
            v1.push_str(&format!(
                "export const key_{i} = \"value-{i}-common-block\";\n"
            ));
        }
        let mut v2 = v1.clone();
        v2.push_str("export const extra_v2 = \"added-in-v2\";\n");
        let unrelated = "completely different binary-like payload ".repeat(100);

        let s_v2 = sketch_object(ObjectKind::Blob, HashKind::Sha256, v2.as_bytes());
        let s_v1 = sketch_object(ObjectKind::Blob, HashKind::Sha256, v1.as_bytes());
        let s_un = sketch_object(ObjectKind::Blob, HashKind::Sha256, unrelated.as_bytes());

        // Deliberately unsorted input order to prove canonicalization works.
        let roots = [
            CrossPathRoot {
                oid: test_oid(HashKind::Sha256, 3),
                sketch: s_un,
                path: b"docs/notes.txt",
                recency: 2,
                role: ObjectRole::General,
                subtree_height: 0,
                max_root_depth: 40,
            },
            CrossPathRoot {
                oid: test_oid(HashKind::Sha256, 2),
                sketch: s_v1,
                path: b"mobile/patches/@xterm__xterm@6.1.0-beta.304.patch",
                recency: 1,
                role: ObjectRole::General,
                subtree_height: 0,
                max_root_depth: 40,
            },
            CrossPathRoot {
                oid: test_oid(HashKind::Sha256, 1),
                sketch: s_v2,
                path: b"config/patches/@xterm__xterm@6.1.0-beta.340.patch",
                recency: 0,
                role: ObjectRole::HeadBlob,
                subtree_height: 0,
                max_root_depth: 1,
            },
        ];

        let disc = discover_cross_path_candidates(&roots, CrossPathConfig::default())?;
        assert_eq!(disc.stats.indexed_roots, roots.len());
        assert!(disc.stats.estimated_memory_bytes > 0);
        assert!(disc.candidates[1].contains(&2));
        assert!(disc.candidates[0].is_empty());

        // Tiny memory budget caps cleanly without error.
        let tiny = discover_cross_path_candidates(
            &roots,
            CrossPathConfig {
                memory_budget_bytes: Some(1024),
                ..CrossPathConfig::default()
            },
        )?;
        assert!(tiny.stats.budget_capped);
        assert_eq!(tiny.stats.indexed_roots, 0);
        assert!(tiny.candidates.iter().all(Vec::is_empty));
        Ok(())
    }

    #[test]
    fn compute_subtree_bounds_rejects_cycles_and_invalid_parents() {
        let roles = [ObjectRole::General; 3];
        let budgets = RoleDepthBudgets::default();
        // Self-loop.
        assert_eq!(
            compute_subtree_bounds(&[0, NO_PARENT, NO_PARENT], &roles, budgets),
            Err(KernelError::Cycle)
        );
        // 2-cycle.
        assert_eq!(
            compute_subtree_bounds(&[1, 0, NO_PARENT], &roles, budgets),
            Err(KernelError::Cycle)
        );
        // Out-of-bounds parent.
        assert_eq!(
            compute_subtree_bounds(&[NO_PARENT, 99, NO_PARENT], &roles, budgets),
            Err(KernelError::InvalidGraph)
        );
    }
}
