//! Revision selection and date-ordered history traversal.
use std::cmp::Reverse;
use std::collections::{BTreeMap, BinaryHeap, HashMap, HashSet};

use crate::history_filter::{Filter, FilterOptions};
use crate::inspection::{
    InspectionObjects, decode_tree, object_link, object_link_line, store_corrupt,
};
use crate::log_show::Commit;
use crate::store::commit_graph::{BitSet, WalkGraph, bloom_path_keys};
use crate::store::odb::{OdbKeyBuildHasher, SmallParents};
use crate::{BStr, Error, GraphLimits, ObjectId, ObjectKind, Repository};
use rgit_kernel::tree::TreeMode;

#[path = "history_simplify.rs"]
pub(crate) mod history_simplify;

#[path = "rev_parse.rs"]
mod rev_parse;
pub use rev_parse::{RefSelection, RevisionTerm};

std::thread_local! {
    pub(crate) static GRAPH_PROMOTIONS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    static TIP_PEELS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// Drain this thread's tip peel and graph page promotion counts.
#[doc(hidden)]
pub fn take_walk_counts() -> (usize, usize) {
    (TIP_PEELS.replace(0), GRAPH_PROMOTIONS.replace(0))
}

/// Range syntax applies only to the revision portion, never a tree path
/// or the regular expression in a commit message search.
pub fn is_range(raw: &[u8]) -> bool {
    range_prefix(raw).windows(2).any(|pair| pair == b"..")
}

/// A selector can expand to thousands of identical full object names.
/// For a count, a run of positive aliases has just one starting point.
/// Leave expressions and exclusions to the normal ordered resolver.
fn count_roots<'a>(revisions: &'a [&'a BStr], hash: crate::store::HashKind) -> &'a [&'a BStr] {
    if let [first, _, ..] = revisions
        && first.len() == hash.byte_len() * 2
        && first.iter().all(u8::is_ascii_hexdigit)
        && revisions[1..].iter().all(|rev| rev == first)
    {
        &revisions[..1]
    } else {
        revisions
    }
}

/// Walk `n` first-parent hops directly over a single-file
/// `objects/info/commit-graph` using targeted `pread64` reads (`FileExt::read_at`)
/// — reading only the header/TOC, 1 KiB `OIDF`, the single `OIDL` fanout bucket
/// for `HEAD`, and `n` tiny 16-byte `CDAT` + `oid_len`-byte `OIDL` records
/// (zero multi-megabyte heap copy, zero commit-object inflates).
/// Returns `Ok(None)` to fall back cleanly on split chains, malformed/stale
/// headers, octopus merges, or tips absent from the graph.
#[cfg(unix)]
#[allow(clippy::too_many_arguments)]
fn fast_first_parent_from_single_graph(
    file: &std::fs::File,
    file_len: u64,
    hash: crate::store::HashKind,
    tip: ObjectId,
    n: usize,
    options: &RevListOptions,
    limits: GraphLimits,
    objects: &mut InspectionObjects,
) -> Result<Option<RevList>, Error> {
    use std::os::unix::fs::FileExt;

    const PARENT_NONE: u32 = 0x7000_0000;
    const EDGE_MASK: u32 = 0x8000_0000;
    const MAX_LEVEL: u64 = crate::store::commit_graph::MAX_LEVEL;

    let oid_len = hash.byte_len();
    let expected_hash_ver: u8 = match hash {
        crate::store::HashKind::Sha1 => 1,
        crate::store::HashKind::Sha256 => 2,
    };
    let min_len = (8 + 12 + oid_len) as u64;
    if file_len < min_len {
        return Ok(None);
    }
    let hdr_cap = (file_len.min(256)) as usize;
    let mut hdr = [0u8; 256];
    if file.read_at(&mut hdr[..hdr_cap], 0).ok() != Some(hdr_cap) {
        return Ok(None);
    }
    if &hdr[..4] != b"CGPH" || hdr[4] != 1 || hdr[5] != expected_hash_ver || hdr[7] != 0 {
        return Ok(None);
    }
    let num_chunks = usize::from(hdr[6]);
    if !(3..=16).contains(&num_chunks) {
        return Ok(None);
    }
    let Some(toc_end) = num_chunks
        .checked_add(1)
        .and_then(|c| c.checked_mul(12))
        .and_then(|bytes| 8usize.checked_add(bytes))
    else {
        return Ok(None);
    };
    let max_body = file_len - oid_len as u64;
    if toc_end > hdr_cap || (toc_end as u64) > max_body {
        return Ok(None);
    }
    let mut oidf_range: Option<(u64, u64)> = None;
    let mut oidl_range: Option<(u64, u64)> = None;
    let mut cdat_range: Option<(u64, u64)> = None;
    for i in 0..num_chunks {
        let off = 8 + i * 12;
        let id = &hdr[off..off + 4];
        let start = u64::from_be_bytes([
            hdr[off + 4],
            hdr[off + 5],
            hdr[off + 6],
            hdr[off + 7],
            hdr[off + 8],
            hdr[off + 9],
            hdr[off + 10],
            hdr[off + 11],
        ]);
        let next = u64::from_be_bytes([
            hdr[off + 16],
            hdr[off + 17],
            hdr[off + 18],
            hdr[off + 19],
            hdr[off + 20],
            hdr[off + 21],
            hdr[off + 22],
            hdr[off + 23],
        ]);
        if start < toc_end as u64 || next < start || next > max_body {
            return Ok(None);
        }
        match id {
            b"OIDF" => oidf_range = Some((start, next)),
            b"OIDL" => oidl_range = Some((start, next)),
            b"CDAT" => cdat_range = Some((start, next)),
            b"BASE" => return Ok(None),
            _ => {}
        }
    }
    let (Some((oidf_s, oidf_e)), Some((oidl_s, oidl_e)), Some((cdat_s, cdat_e))) =
        (oidf_range, oidl_range, cdat_range)
    else {
        return Ok(None);
    };
    if oidf_e - oidf_s != 256 * 4 {
        return Ok(None);
    }
    let mut oidf = [0u8; 256 * 4];
    if file.read_at(&mut oidf, oidf_s).ok() != Some(oidf.len()) {
        return Ok(None);
    }
    let fanout = |idx: usize| -> usize {
        let at = idx * 4;
        u32::from_be_bytes([oidf[at], oidf[at + 1], oidf[at + 2], oidf[at + 3]]) as usize
    };
    let num_commits = fanout(255);
    if num_commits == 0 {
        return Ok(None);
    }
    let cdat_stride = oid_len + 16;
    if (oidl_e - oidl_s) != (num_commits as u64).saturating_mul(oid_len as u64)
        || (cdat_e - cdat_s) != (num_commits as u64).saturating_mul(cdat_stride as u64)
    {
        return Ok(None);
    }
    let tip_bytes = tip.as_bytes();
    let first_byte = usize::from(tip_bytes[0]);
    let mut lo = if first_byte == 0 {
        0
    } else {
        fanout(first_byte - 1)
    };
    let mut hi = fanout(first_byte);
    if lo > hi || hi > num_commits {
        return Ok(None);
    }
    // Locate `tip` in `OIDL` using a single 4 KiB interpolation window (hits in
    // 1 `pread64` for 99.99%+ of repositories, narrowing `[lo, hi]` if needed).
    let mut win_buf = [0u8; 4096];
    let max_per_win = (win_buf.len() / oid_len).max(1);
    let orig_lo = lo;
    let orig_hi = hi;
    let mut first_probe = true;
    let mut pos = None;
    while lo < hi {
        let count = hi - lo;
        let (win_lo, win_count) = if count <= max_per_win {
            (lo, count)
        } else if first_probe {
            first_probe = false;
            let key = u64::from(u16::from_be_bytes([tip_bytes[1], tip_bytes[2]]));
            let est = orig_lo + (((orig_hi - orig_lo) as u64 * key) >> 16) as usize;
            let half = max_per_win / 2;
            let start = est.saturating_sub(half).max(lo).min(hi - max_per_win);
            (start, max_per_win)
        } else {
            let mid = lo + count / 2;
            let half = max_per_win / 2;
            let start = mid.saturating_sub(half).max(lo).min(hi - max_per_win);
            (start, max_per_win)
        };
        let byte_len = win_count * oid_len;
        let file_off = oidl_s + (win_lo as u64) * (oid_len as u64);
        if file.read_at(&mut win_buf[..byte_len], file_off).ok() != Some(byte_len) {
            return Ok(None);
        }
        let first_cand = &win_buf[..oid_len];
        let last_cand = &win_buf[(win_count - 1) * oid_len..byte_len];
        if tip_bytes < first_cand {
            hi = win_lo;
            continue;
        }
        if tip_bytes > last_cand {
            lo = win_lo + win_count;
            continue;
        }
        let mut a = 0usize;
        let mut b = win_count;
        while a < b {
            let mid = a + (b - a) / 2;
            let cand = &win_buf[mid * oid_len..(mid + 1) * oid_len];
            match cand.cmp(tip_bytes) {
                std::cmp::Ordering::Less => a = mid + 1,
                std::cmp::Ordering::Greater => b = mid,
                std::cmp::Ordering::Equal => {
                    pos = Some(win_lo + mid);
                    break;
                }
            }
        }
        break;
    }
    let Some(mut pos) = pos else {
        return Ok(None);
    };
    let tip_pos = pos;

    // Validate `HEAD` against the real object store so a stale or tampered
    // single-file commit-graph cannot silently steer the walk onto wrong
    // parents or missing ancestors.
    let Ok((ObjectKind::Commit, head_data)) = objects.read(tip) else {
        return Ok(None);
    };
    let Ok(head_commit) = Commit::parse(&head_data, hash) else {
        return Ok(None);
    };

    let read_oid = |row: usize| -> Option<ObjectId> {
        let mut raw = [0u8; 32];
        let off = oidl_s + (row as u64) * (oid_len as u64);
        if file.read_at(&mut raw[..oid_len], off).ok() != Some(oid_len) {
            return None;
        }
        crate::store::Oid::from_bytes(hash, &raw[..oid_len])
            .ok()
            .map(ObjectId::from)
    };
    let read_cdat_tail = |row: usize| -> Option<(u32, u32, u64, i64)> {
        let mut tail = [0u8; 16];
        let off = cdat_s + (row as u64) * (cdat_stride as u64) + (oid_len as u64);
        if file.read_at(&mut tail, off).ok() != Some(16) {
            return None;
        }
        let p1 = u32::from_be_bytes([tail[0], tail[1], tail[2], tail[3]]);
        let p2 = u32::from_be_bytes([tail[4], tail[5], tail[6], tail[7]]);
        let gen_time = u64::from_be_bytes([
            tail[8], tail[9], tail[10], tail[11], tail[12], tail[13], tail[14], tail[15],
        ]);
        let level = gen_time >> 34;
        let time = (gen_time & 0x0000_0003_ffff_ffff) as i64;
        Some((p1, p2, level, time))
    };

    // Walk `n` first-parent hops reading ONLY the 16-byte parent/time suffix of
    // each `CDAT` row, checking ADR-0002 generation-level recurrence on every
    // expanded edge and recording every visited row (including the excluded
    // endpoint at `depth == n`) for coalesced `OIDL` reads and object-store
    // coverage verification.
    let mut visited: Vec<(usize, Option<(usize, i64)>)> = Vec::with_capacity(n + 1);
    let mut step_checks: Vec<(u64, usize, Option<u64>)> = Vec::with_capacity(n);
    let mut emitted_count = 0usize;
    let mut skip = options.skip;
    let limit = options.max_count.unwrap_or(usize::MAX);
    let mut edges = 0usize;
    let mut reached = false;
    let mut endpoint_level = 0u64;
    for depth in 0..=n {
        let Some((p1, p2, level, time)) = read_cdat_tail(pos) else {
            return Ok(None);
        };
        if level == 0 || level >= MAX_LEVEL {
            return Ok(None);
        }
        if depth == n {
            endpoint_level = level;
            visited.push((pos, None));
            reached = true;
            break;
        }
        let (first, second, parent_count) = if p1 == PARENT_NONE {
            (None, None, 0usize)
        } else if (p1 as usize) >= num_commits {
            return Ok(None);
        } else if p2 == PARENT_NONE {
            (Some(p1 as usize), None, 1usize)
        } else if (p2 & EDGE_MASK) != 0 || (p2 as usize) >= num_commits {
            return Ok(None);
        } else {
            (Some(p1 as usize), Some(p2 as usize), 2usize)
        };
        if depth == 0 {
            if time != head_commit.committer.seconds || parent_count != head_commit.parents.len() {
                return Ok(None);
            }
            if let Some(p1_row) = first
                && read_oid(p1_row) != Some(head_commit.parents[0])
            {
                return Ok(None);
            }
            if let Some(p2_row) = second
                && read_oid(p2_row) != Some(head_commit.parents[1])
            {
                return Ok(None);
            }
        }
        let p2_level = match second {
            Some(p2_row) => {
                let Some((_, _, l2, _)) = read_cdat_tail(p2_row) else {
                    return Ok(None);
                };
                if l2 == 0 || l2 >= MAX_LEVEL {
                    return Ok(None);
                }
                Some(l2)
            }
            None => None,
        };
        step_checks.push((level, parent_count, p2_level));
        edges = edges.saturating_add(parent_count);
        if edges > limits.max_parent_links {
            return Err(Error::GraphLimit {
                resource: "parent links",
                limit: limits.max_parent_links,
            });
        }
        crate::store::bump_graph_visited_nodes();
        let emitted = if options.selects_parent_count(parent_count) && emitted_count < limit {
            if skip > 0 {
                skip -= 1;
                None
            } else {
                let out_idx = emitted_count;
                emitted_count += 1;
                Some((out_idx, time))
            }
        } else {
            None
        };
        visited.push((pos, emitted));
        let Some(next) = first else {
            break;
        };
        pos = next;
    }
    if !reached {
        return Ok(None);
    }
    // Verify ADR-0002 generation-number recurrence across every traversed edge.
    for (idx, &(level, parent_count, p2_level)) in step_checks.iter().enumerate() {
        let p1_level = if idx + 1 < step_checks.len() {
            step_checks[idx + 1].0
        } else {
            endpoint_level
        };
        let expected = match parent_count {
            0 => 1,
            1 => rgit_kernel::commit_graph::clamp_level(p1_level + 1, MAX_LEVEL),
            2 => rgit_kernel::commit_graph::clamp_level(
                p1_level.max(p2_level.unwrap_or(0)) + 1,
                MAX_LEVEL,
            ),
            _ => return Ok(None),
        };
        if level != expected {
            return Ok(None);
        }
    }

    // Fetch OIDs for every visited row (emitted + skipped + excluded endpoint)
    // from `OIDL` in ascending row order with 16 KiB coalesced windows,
    // eliding `OIDL` only for `tip_pos` itself.
    let mut commits: Vec<ListedCommit> = (0..emitted_count)
        .map(|_| ListedCommit {
            time: 0,
            id: tip,
            side: Side::Right,
            equivalent: false,
        })
        .collect();
    let mut fetch_rows: Vec<(usize, Option<(usize, i64)>)> = Vec::with_capacity(visited.len());
    for (row, emitted) in visited {
        if row == tip_pos {
            if let Some((out_idx, time)) = emitted {
                commits[out_idx] = ListedCommit {
                    time,
                    id: tip,
                    side: Side::Right,
                    equivalent: false,
                };
            }
        } else {
            fetch_rows.push((row, emitted));
        }
    }
    let mut verify_oids: Vec<ObjectId> = Vec::with_capacity(fetch_rows.len());
    let mut oidl_buf = [0u8; 16 * 1024];
    let max_oidl_win = (oidl_buf.len() / oid_len).max(1);
    fetch_rows.sort_unstable_by_key(|&(row, _)| row);
    let mut i = 0usize;
    while i < fetch_rows.len() {
        let start_row = fetch_rows[i].0;
        let mut end_i = i + 1;
        while end_i < fetch_rows.len() && (fetch_rows[end_i].0 - start_row + 1) <= max_oidl_win {
            end_i += 1;
        }
        let span_rows = fetch_rows[end_i - 1].0 - start_row + 1;
        let span_bytes = span_rows * oid_len;
        let off = oidl_s + (start_row as u64) * (oid_len as u64);
        if file.read_at(&mut oidl_buf[..span_bytes], off).ok() != Some(span_bytes) {
            return Ok(None);
        }
        for &(row, emitted) in &fetch_rows[i..end_i] {
            let rel = (row - start_row) * oid_len;
            let Ok(oid) = crate::store::Oid::from_bytes(hash, &oidl_buf[rel..rel + oid_len]) else {
                return Ok(None);
            };
            let id = ObjectId::from(oid);
            verify_oids.push(id);
            if let Some((out_idx, time)) = emitted {
                commits[out_idx] = ListedCommit {
                    time,
                    id,
                    side: Side::Right,
                    equivalent: false,
                };
            }
        }
        i = end_i;
    }
    // Verify object-store commit coverage through the excluded endpoint.
    if !verify_oids.is_empty() {
        let headers = objects.batch_headers_optional(&verify_oids)?;
        if headers
            .iter()
            .any(|h| !matches!(h, Some((ObjectKind::Commit, _))))
        {
            return Ok(None);
        }
    }
    if options.reverse {
        commits.reverse();
    }
    Ok(Some(RevList {
        commits,
        ..Default::default()
    }))
}

/// Extract `(first_parent, parent_count, committer_seconds)` from raw commit
/// bytes using the strict `Commit::parse` header and separator validator.
fn first_parent_header_info(
    data: &[u8],
    hash: crate::store::HashKind,
) -> Option<(Option<ObjectId>, usize, i64)> {
    let parsed = Commit::parse(data, hash).ok()?;
    Some((
        parsed.parents.first().copied(),
        parsed.parents.len(),
        parsed.committer.seconds,
    ))
}

fn head_distance(range: &[u8]) -> Option<usize> {
    let left = range
        .strip_suffix(b"..HEAD")
        .or_else(|| range.strip_suffix(b".."))?;
    let digits = left.strip_prefix(b"HEAD~")?;
    if digits.is_empty() {
        return Some(1);
    }
    if !digits.iter().all(u8::is_ascii_digit) {
        return None;
    }
    std::str::from_utf8(digits).ok()?.parse().ok()
}

fn range_prefix(raw: &[u8]) -> &[u8] {
    if raw.windows(3).any(|p| p == b"^{/") {
        &[]
    } else {
        raw.split(|&byte| byte == b':').next().unwrap_or_default()
    }
}

#[derive(Clone, Default)]
pub struct RevListOptions {
    /// Return effective parents alongside each selected commit.
    pub include_parents: bool,
    pub maximal_only: bool,
    pub no_walk: bool,
    pub exclude_first_parent_only: bool,
    pub ignore_missing: bool,
    pub filter_provided_objects: bool,
    pub object_type: Option<ObjectKind>,
    pub in_commit_order: bool,
    pub no_kept_objects: bool,
    pub unpacked: bool,
    /// Opt in only for explicit read-only listings. Other callers retain
    /// the ancestry contract that rejects rewritten history.
    pub read_grafts: bool,
    pub full_history: bool,
    pub sparse_history: bool,
    pub simplify_merges: bool,
    pub simplify_by_decoration: bool,
    pub paths: Vec<Vec<u8>>,
    pub all: bool,
    pub branches: bool,
    pub tags: bool,
    pub remotes: bool,
    pub first_parent: bool,
    pub merges: bool,
    pub no_merges: bool,
    pub max_count: Option<usize>,
    pub skip: usize,
    pub reverse: bool,
    pub objects: bool,
    /// Plain ID listings need only the presence of tree-referenced blobs.
    /// Pack construction and other library callers keep verified payload reads.
    pub object_ids_only: bool,
    /// Measure selected records in the walk's object session before returning.
    pub disk_usage: bool,
    pub cherry: PatchEquivalence,
    pub order: Order,
    /// Keep only commits from the left side of a symmetric range.
    pub left_only: bool,
    /// Keep only commits from the right side of a symmetric range.
    pub right_only: bool,
    /// Keep only commits descended from an excluded bottom commit.
    pub ancestry_path: bool,
    /// Report excluded parents of listed commits.
    pub boundary: bool,
    /// Report excluded parents of selected commits before the listing.
    pub objects_edge: bool,
    /// Aggressively include explicit excluded tips and mark their trees negative.
    pub objects_edge_aggressive: bool,
    pub filter: Option<ObjectFilter>,
    /// Record objects omitted by `--filter` so the caller can print `~<oid>`.
    pub filter_print_omitted: bool,
    pub missing: MissingAction,
    pub bisect: Option<BisectMode>,
    /// Include the bad tip and exclude good tips of an active bisection.
    pub bisect_refs: bool,
    /// Lower bound on parent count (`--min-parents`); `merges` implies 2.
    pub min_parents: Option<usize>,
    /// Upper bound on parent count (`--max-parents`); `no_merges` implies 1.
    pub max_parents: Option<usize>,
    /// Explicit `--ancestry-path=<commit>` values; empty uses the bottoms.
    pub ancestry_path_commits: Vec<Vec<u8>>,
    /// Mark the left or right side of a symmetric range in log output.
    pub left_right: bool,
    /// The caller prints only how many commits each side selects. A range
    /// answered from the commit-graph then fills [`RevList::side_counts`]
    /// and lists no commit.
    pub count_only: bool,
}

/// Commit output order.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum Order {
    /// Committer-date walk order.
    #[default]
    Default,
    /// Children before parents; lines of history are not interleaved.
    Topo,
    /// Children before parents, otherwise by committer date.
    Date,
    /// Children before parents, otherwise by author date.
    AuthorDate,
}

/// An object filter for `--objects` walks (`--filter=<spec>`).
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum ObjectFilter {
    /// Omit every blob.
    BlobNone,
    /// Omit blobs of at least this many bytes.
    BlobLimit(u64),
    /// Omit trees and blobs at this depth from the root tree or deeper.
    TreeDepth(u64),
    /// Omit blobs outside the non-cone sparse-checkout patterns stored in
    /// the named repository blob (`sparse:oid=<blob-ish>`).
    SparseOid(Vec<u8>),
    /// Omit an object when any sub-filter omits it (`combine:<f1>+<f2>`).
    Combine(Vec<ObjectFilter>),
}

/// Characters a `combine:` sub-filter must percent-encode.
const RESERVED: &[u8] = b"~`!@#$^&*()[]{}\\;'\",<>?";

impl ObjectFilter {
    /// Parse `blob:none`, `blob:limit=<n>[kmg]`, `tree:<depth>`,
    /// `sparse:oid=<blob-ish>` or `combine:<f1>+<f2>[+...]`.
    pub fn parse(spec: &str) -> Option<Self> {
        Self::parse_spec(spec).ok()
    }

    /// Parse a filter specification, returning Git's diagnostic on failure.
    pub fn parse_spec(spec: &str) -> Result<Self, String> {
        Self::parse_nested(spec.as_bytes(), 0)
    }

    pub(crate) fn parse_nested(spec: &[u8], depth: usize) -> Result<Self, String> {
        let invalid = || format!("invalid filter-spec '{}'", String::from_utf8_lossy(spec));
        if depth > 16 {
            return Err(invalid());
        }
        if spec == b"blob:none" {
            return Ok(Self::BlobNone);
        }
        if let Some(limit) = spec.strip_prefix(b"blob:limit=") {
            let (digits, scale) = match limit.last().ok_or_else(invalid)?.to_ascii_lowercase() {
                b'k' => (&limit[..limit.len() - 1], 1024),
                b'm' => (&limit[..limit.len() - 1], 1024 * 1024),
                b'g' => (&limit[..limit.len() - 1], 1024 * 1024 * 1024),
                _ => (limit, 1),
            };
            return std::str::from_utf8(digits)
                .ok()
                .and_then(|digits| digits.parse::<u64>().ok())
                .and_then(|value| value.checked_mul(scale))
                .map(Self::BlobLimit)
                .ok_or_else(invalid);
        }
        if let Some(depth) = spec.strip_prefix(b"tree:") {
            return std::str::from_utf8(depth)
                .ok()
                .and_then(|depth| depth.parse::<u64>().ok())
                .map(Self::TreeDepth)
                .ok_or_else(invalid);
        }
        if let Some(oid) = spec.strip_prefix(b"sparse:oid=") {
            return Ok(Self::SparseOid(oid.to_vec()));
        }
        if spec.starts_with(b"sparse:path=") {
            return Err("sparse:path filters support has been dropped".to_owned());
        }
        if let Some(list) = spec.strip_prefix(b"combine:") {
            if list.is_empty() {
                return Err("expected something after combine:".to_owned());
            }
            let mut filters = Vec::new();
            for part in list.split(|&byte| byte == b'+') {
                if part.is_empty() {
                    continue;
                }
                if let Some(&byte) = part
                    .iter()
                    .find(|&&byte| byte <= b' ' || RESERVED.contains(&byte))
                {
                    return Err(format!(
                        "must escape char in sub-filter-spec: '{}'",
                        char::from(byte)
                    ));
                }
                let decoded = percent_decode(part).ok_or_else(|| {
                    format!("invalid filter-spec '{}'", String::from_utf8_lossy(part))
                })?;
                filters.push(Self::parse_nested(&decoded, depth + 1)?);
            }
            if filters.is_empty() {
                return Err("expected something after combine:".to_owned());
            }
            return Ok(Self::Combine(filters));
        }
        Err(invalid())
    }
}

fn percent_decode(part: &[u8]) -> Option<Vec<u8>> {
    let mut out = Vec::with_capacity(part.len());
    let mut bytes = part.iter();
    while let Some(&byte) = bytes.next() {
        if byte != b'%' {
            out.push(byte);
            continue;
        }
        let digit = |byte: Option<&u8>| char::from(*byte?).to_digit(16);
        let high = digit(bytes.next())?;
        let low = digit(bytes.next())?;
        out.push(u8::try_from(high * 16 + low).ok()?);
    }
    Some(out)
}

/// A filter flattened for the object walk. Combination is an intersection,
/// so the strictest blob size and tree depth win and every sparse rule set
/// must select a blob.
struct CompiledFilter {
    /// Omit blobs of at least this many bytes (`blob:none` is zero).
    blob_limit: Option<u64>,
    max_depth: Option<u64>,
    sparse: Vec<crate::write::SparseFilterRules>,
}

/// The largest sparse pattern blob a `sparse:oid` filter reads.
const SPARSE_FILTER_LIMIT: usize = 8 * 1024 * 1024;

impl CompiledFilter {
    fn compile(repo: &Repository, filter: &ObjectFilter) -> Result<Self, Error> {
        let mut compiled = Self {
            blob_limit: None,
            max_depth: None,
            sparse: Vec::new(),
        };
        compiled.add(repo, filter)?;
        Ok(compiled)
    }

    fn add(&mut self, repo: &Repository, filter: &ObjectFilter) -> Result<(), Error> {
        let min = |slot: &mut Option<u64>, value: u64| {
            *slot = Some(slot.map_or(value, |old| old.min(value)));
        };
        match filter {
            ObjectFilter::BlobNone => min(&mut self.blob_limit, 0),
            ObjectFilter::BlobLimit(limit) => min(&mut self.blob_limit, *limit),
            ObjectFilter::TreeDepth(depth) => min(&mut self.max_depth, *depth),
            ObjectFilter::Combine(filters) => {
                for filter in filters {
                    self.add(repo, filter)?;
                }
            }
            ObjectFilter::SparseOid(spec) => {
                // Git shows no trees when two sparse filters are combined;
                // refuse that combination instead of guessing its output.
                if !self.sparse.is_empty() {
                    return Err(Error::UnsupportedCapability(
                        "combining more than one sparse:oid filter",
                    ));
                }
                self.sparse.push(load_sparse_rules(repo, spec)?);
            }
        }
        Ok(())
    }
}

// Both rev-list and pack selection resolve the pattern expression entirely in
// the local object database. The bounded session also covers packed deltas.
pub(crate) fn load_sparse_rules(
    repo: &Repository,
    spec: &[u8],
) -> Result<crate::write::SparseFilterRules, Error> {
    use crate::store::{Error as StoreError, odb::ReadSession};

    let failure = |message: String| Error::Other(Box::new(RevisionError(message)));
    let spelling = BStr::new(spec);
    let access = || failure(format!("unable to access sparse blob in '{spelling}'"));
    let parse =
        |id: &dyn std::fmt::Display| failure(format!("unable to parse sparse filter data in {id}"));
    let db = repo.inner.local_object_database()?;
    let mut reader = ReadSession::bounded(&db, SPARSE_FILTER_LIMIT);
    let (base, path) = spec
        .iter()
        .position(|&byte| byte == b':')
        .map_or((spec, None), |offset| {
            (&spec[..offset], Some(&spec[offset + 1..]))
        });
    let oid = repo
        .inner
        .resolve_with(base, &mut reader)
        .map_err(|error| {
            if matches!(error, StoreError::Limit(_)) {
                parse(&spelling)
            } else {
                access()
            }
        })?;
    let id = match path {
        Some(path) => repo
            .resolve_tree_path(&mut reader, oid, path)
            .map_err(|_| access())?,
        None => oid.into(),
    };
    let (resolved, object) = reader.peel(id.oid(), None).map_err(|error| {
        if matches!(error, StoreError::Limit(_)) {
            parse(&id)
        } else {
            access()
        }
    })?;
    if object.kind != rgit_kernel::oid::ObjectKind::Blob {
        return Err(parse(&ObjectId::from(resolved)));
    }
    Ok(crate::write::SparseFilterRules::new(object.data))
}

/// What an object walk does when an object is absent.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum MissingAction {
    #[default]
    Error,
    /// Permit only links from locally marked promisor packs.
    AllowPromisor,
    /// Skip absent objects silently.
    AllowAny,
    /// Skip absent objects and report them.
    Print,
}

impl RevListOptions {
    // A single first-parent lane can reuse log's generation frontier.
    // Keep the general walk for options needing the full negative set.
    fn first_parent_listing(&self) -> bool {
        self.first_parent
            && self.order == Order::Default
            && !self.has_ref_selectors()
            && !self.uses_graph_selection()
            && !self.no_walk
            && !self.maximal_only
            && !self.unpacked
            && !self.no_kept_objects
            && !self.ignore_missing
            && !self.objects
            && !self.disk_usage
            && self.object_type.is_none()
            && !self.rewrite_merges()
            && self.paths.is_empty()
            && self.bisect.is_none()
            && !self.bisect_refs
            && self.missing == MissingAction::Error
    }

    fn bounded_order(&self) -> bool {
        (self.order != Order::Default || !self.paths.is_empty())
            && self.max_count.is_some()
            // Pack exclusions are applied by QueryWalk::select.
            && !self.unpacked
            && !self.no_kept_objects
            && !self.objects
            && !self.no_walk
            && !self.maximal_only
            && !self.exclude_first_parent_only
            && !self.uses_graph_selection()
            && !self.rewrite_merges()
            && (self.paths.is_empty() || !self.include_parents && !self.full_history)
            && self.bisect.is_none()
    }

    pub fn has_ref_selectors(&self) -> bool {
        self.all || self.branches || self.tags || self.remotes
    }

    /// Whether a commit with `count` parents passes the parent bounds.
    pub fn selects_parent_count(&self, count: usize) -> bool {
        let min = self
            .min_parents
            .unwrap_or(0)
            .max(if self.merges { 2 } else { 0 });
        let max = match (self.max_parents, self.no_merges) {
            (Some(max), true) => Some(max.min(1)),
            (None, true) => Some(1),
            (max, false) => max,
        };
        count >= min && max.is_none_or(|max| count <= max)
    }

    /// Options that change which commits are selected beyond plain
    /// reachability, parent counts and limits.
    pub fn uses_graph_selection(&self) -> bool {
        self.ancestry_path
            || self.left_only
            || self.right_only
            || self.boundary
            || self.cherry != PatchEquivalence::Ignore
    }
}

/// A revision option that names an unusable commit or range.
#[derive(Debug)]
pub struct RevisionError(pub String);

impl std::fmt::Display for RevisionError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for RevisionError {}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum PatchEquivalence {
    #[default]
    Ignore,
    Mark,
    Omit,
}

#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub enum Side {
    Left,
    Right,
}

pub struct ListedCommit {
    pub time: i64,
    pub id: ObjectId,
    pub side: Side,
    pub equivalent: bool,
}

pub struct ListedObject {
    pub kind: ObjectKind,
    pub id: ObjectId,
    pub name: Vec<u8>,
}

#[derive(Clone, Copy, Eq, PartialEq)]
pub enum BisectMode {
    Midpoint,
    All,
}

pub struct BisectResult {
    pub revision: ObjectId,
    pub total: usize,
    pub reachable: usize,
    pub steps: usize,
    pub distances: HashMap<ObjectId, usize>,
    pub decorations: HashMap<ObjectId, Vec<Vec<u8>>>,
}

#[derive(Default)]
pub struct RevList {
    /// Storage bytes of the selected objects when requested.
    pub disk_usage: Option<u64>,
    /// A damaged optional graph forced the object walk (REQ-DAG-933).
    pub graph_warning: Option<crate::store::Error>,
    pub parents: HashMap<ObjectId, Vec<ObjectId>>,
    pub bisect: Option<BisectResult>,
    pub commits: Vec<ListedCommit>,
    pub objects: Vec<ListedObject>,
    /// End of each commit's run of newly discovered objects.
    pub object_ends: Vec<usize>,
    pub missing_info: HashMap<ObjectId, (ObjectKind, Vec<u8>)>,
    /// Unlisted parents of listed commits (`--boundary`), in the order C Git
    /// prints them after a forward listing.
    pub boundary: Vec<ObjectId>,
    /// Excluded parents of selected commits (`--objects-edge`).
    pub edges: Vec<ObjectId>,
    /// Objects omitted by `--filter` when `--filter-print-omitted` is set.
    pub omitted: Vec<ObjectId>,
    /// Objects found absent under `MissingAction::Print`.
    pub missing: Vec<ObjectId>,
    /// Selected commits on the left and the right side of a symmetric
    /// range, when [`RevListOptions::count_only`] let the walk skip `commits`.
    pub side_counts: Option<[usize; 2]>,
}

#[derive(Clone, Copy)]
struct Tip {
    id: ObjectId,
    side: Side,
}

#[derive(Clone, Copy, Eq, Ord, PartialEq, PartialOrd)]
enum Visit {
    Row(u32),
    Object(ObjectId),
}

type Pending = BinaryHeap<(i64, Reverse<usize>, Visit, Side)>;

#[derive(Debug)]
pub(crate) struct StaleGraph;

impl std::fmt::Display for StaleGraph {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("commit-graph disagrees with commit")
    }
}

impl std::error::Error for StaleGraph {}

pub(crate) struct CommitNode {
    pub(crate) parents: Vec<ObjectId>,
    pub(crate) time: i64,
    pub(crate) tree: ObjectId,
}

pub(crate) struct CommitLinks {
    pub(crate) tree: ObjectId,
    pub(crate) parents: usize,
    pub(crate) first: Option<ObjectId>,
}

#[cfg(test)]
thread_local! {
    pub(crate) static REACHABILITY_WORK: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    static COMMITS_DECODED: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

struct CommitSet {
    bits: BitSet,
    oids: HashSet<ObjectId>,
    empty: bool,
}

impl CommitSet {
    fn empty() -> Self {
        Self {
            bits: BitSet::default(),
            oids: HashSet::new(),
            empty: true,
        }
    }

    fn from_hash_set(set: &HashSet<ObjectId>, graph: &WalkGraph) -> Self {
        if set.is_empty() {
            return Self::empty();
        }
        let mut bits = BitSet::with_bits(graph.len());
        let mut oids = HashSet::new();
        for &id in set {
            if let Some(pos) = graph.position(id.oid()) {
                bits.insert(pos);
            } else {
                oids.insert(id);
            }
        }
        Self {
            bits,
            oids,
            empty: false,
        }
    }

    #[inline]
    fn contains_row(&self, pos: u32) -> bool {
        !self.empty && self.bits.contains(pos)
    }

    #[inline]
    fn contains_id(&self, graph: &WalkGraph, id: ObjectId) -> bool {
        if self.empty {
            return false;
        }
        if let Some(pos) = graph.position(id.oid()) {
            self.bits.contains(pos)
        } else {
            self.oids.contains(&id)
        }
    }

    fn to_hash_set(&self, graph: &WalkGraph) -> HashSet<ObjectId> {
        if self.empty {
            return HashSet::new();
        }
        let mut set = self.oids.clone();
        for pos in self.bits.set_positions() {
            set.insert(graph.id(pos).into());
        }
        set
    }
}

/// Which graph rows the tips and the exclusions of a range reach. Rows
/// settle in rank order, each after all of its children, so a settled row
/// has its final colors. The walk ends once no waiting row could still
/// belong to the range, which leaves the history below it unread.
#[derive(Default)]
pub(crate) struct RangePaint {
    colors: HashMap<u32, u8>,
    ready: BinaryHeap<(u64, u32)>,
    /// Waiting rows that only the tips have reached so far.
    wanted: usize,
}

impl RangePaint {
    pub(crate) const WANTED: u8 = 1;
    pub(crate) const EXCLUDED: u8 = 2;
    const SETTLED: u8 = 4;

    /// `false` when the row has settled without this color: a parent
    /// outranks its child, and no walk in rank order can use that graph.
    pub(crate) fn paint(&mut self, graph: &WalkGraph, pos: u32, color: u8) -> Result<bool, Error> {
        let bits = self.colors.entry(pos).or_insert(0);
        if *bits & color == color {
            return Ok(true);
        }
        if *bits & Self::SETTLED != 0 {
            return Ok(false);
        }
        if *bits == 0 {
            self.ready.push((graph.rank(pos)?, pos));
        }
        let before = *bits;
        *bits |= color;
        self.wanted =
            self.wanted + usize::from(*bits == Self::WANTED) - usize::from(before == Self::WANTED);
        Ok(true)
    }

    /// Settle rows until the range is complete, reporting each with
    /// whether it belongs to the range. `false` as for [`Self::paint`].
    pub(crate) fn settle(
        &mut self,
        graph: &WalkGraph,
        mut visit: impl FnMut(u32, bool) -> Result<(), Error>,
    ) -> Result<bool, Error> {
        while self.wanted > 0 {
            let Some((_, pos)) = self.ready.pop() else {
                return Ok(false);
            };
            let Some(bits) = self.colors.get_mut(&pos) else {
                return Ok(false);
            };
            let color = *bits & (Self::WANTED | Self::EXCLUDED);
            *bits |= Self::SETTLED;
            self.wanted -= usize::from(color == Self::WANTED);
            visit(pos, color == Self::WANTED)?;
            for &parent in graph.parents(pos).iter() {
                if !self.paint(graph, parent, color)? {
                    return Ok(false);
                }
            }
        }
        Ok(true)
    }

    /// Whether the row settled as part of the range.
    pub(crate) fn selected(&self, pos: u32) -> bool {
        self.colors.get(&pos) == Some(&(Self::WANTED | Self::SETTLED))
    }

    /// The rows that an exclusion reaches, among those painted.
    pub(crate) fn excluded(&self) -> impl Iterator<Item = u32> + '_ {
        let reached = |(&pos, &bits): (&u32, &u8)| (bits & Self::EXCLUDED != 0).then_some(pos);
        self.colors.iter().filter_map(reached)
    }
}

/// Validate commit identity syntax (`<email> <timestamp>`) and extract Unix
/// seconds, matching `log_show::Person::parse_identity(..., true)` exactly.
#[inline]
fn parse_commit_identity_seconds(raw: &[u8]) -> Result<i64, Error> {
    let malformed = || store_corrupt("Malformed object identity");
    let open = raw
        .iter()
        .position(|&byte| byte == b'<')
        .ok_or_else(malformed)?;
    let close = raw
        .iter()
        .position(|&byte| byte == b'>')
        .filter(|close| *close > open)
        .ok_or_else(malformed)?;
    let date = raw[close + 1..].trim_ascii();
    let split = date
        .iter()
        .position(u8::is_ascii_whitespace)
        .unwrap_or(date.len());
    let (seconds, _) = date.split_at(split);
    std::str::from_utf8(seconds)
        .ok()
        .and_then(|s| s.parse::<i64>().ok())
        .ok_or_else(malformed)
}

#[inline]
fn split_header_line(data: &[u8]) -> (&[u8], Option<&[u8]>) {
    match data.iter().position(|&b| b == b'\n') {
        Some(nl) => (&data[..nl], Some(&data[nl + 1..])),
        None => (data, None),
    }
}

/// Single-pass header-only commit decode (`tree`, `parents`, `committer`
/// timestamp) with exact validation parity against `Commit::parse` and zero
/// body scanning when headers end immediately after `committer`.
pub(crate) fn parse_commit_header(
    data: &[u8],
    hash: crate::store::HashKind,
) -> Result<(ObjectId, Vec<ObjectId>, i64), Error> {
    let (tree_line, rest) = split_header_line(data);
    let tree = object_link_line(tree_line, b"tree ", hash)?;
    let mut rest = rest.ok_or_else(|| store_corrupt("Malformed commit identity headers"))?;
    let mut parents = Vec::new();
    let author_line = loop {
        let (line, next) = split_header_line(rest);
        if line.starts_with(b"parent ") {
            parents.push(object_link_line(line, b"parent ", hash)?);
            rest = next.ok_or_else(|| store_corrupt("Malformed commit identity headers"))?;
        } else {
            rest = next.ok_or_else(|| store_corrupt("Malformed commit identity headers"))?;
            break line;
        }
    };
    let author = author_line
        .strip_prefix(b"author ")
        .ok_or_else(|| store_corrupt("Malformed commit identity headers"))?;
    let (committer_line, after_committer) = split_header_line(rest);
    let committer = committer_line
        .strip_prefix(b"committer ")
        .ok_or_else(|| store_corrupt("Malformed commit identity headers"))?;
    let _ = parse_commit_identity_seconds(author)?;
    let seconds = parse_commit_identity_seconds(committer)?;
    let after = after_committer
        .filter(|tail| tail.first() == Some(&b'\n') || tail.windows(2).any(|p| p == b"\n\n"))
        .ok_or_else(|| store_corrupt("Missing object message separator"))?;
    let _ = after;
    Ok((tree, parents, seconds))
}

/// Zero-allocation header-only parent decoder for unindexed `rev-list --count`,
/// validating `tree`, `parent*`, `author`, `committer`, and message separator
/// with exact parity against `Commit::parse`.
fn parse_commit_parents_fast(
    data: &[u8],
    hash: crate::store::HashKind,
) -> Result<SmallParents, Error> {
    let (tree_line, rest) = split_header_line(data);
    let _ = object_link_line(tree_line, b"tree ", hash)?;
    let mut rest = rest.ok_or_else(|| store_corrupt("Malformed commit identity headers"))?;
    let mut parents = SmallParents::new();
    let author_line = loop {
        let (line, next) = split_header_line(rest);
        if line.starts_with(b"parent ") {
            parents.push(object_link_line(line, b"parent ", hash)?.oid());
            rest = next.ok_or_else(|| store_corrupt("Malformed commit identity headers"))?;
        } else {
            rest = next.ok_or_else(|| store_corrupt("Malformed commit identity headers"))?;
            break line;
        }
    };
    let author = author_line
        .strip_prefix(b"author ")
        .ok_or_else(|| store_corrupt("Malformed commit identity headers"))?;
    let (committer_line, after_committer) = split_header_line(rest);
    let committer = committer_line
        .strip_prefix(b"committer ")
        .ok_or_else(|| store_corrupt("Malformed commit identity headers"))?;
    let _ = parse_commit_identity_seconds(author)?;
    let _ = parse_commit_identity_seconds(committer)?;
    if !after_committer
        .is_some_and(|tail| tail.first() == Some(&b'\n') || tail.windows(2).any(|p| p == b"\n\n"))
    {
        return Err(store_corrupt("Missing object message separator"));
    }
    Ok(parents)
}

/// Whether a graph row repeats the date, tree and parents of its commit,
/// returning the validated committer timestamp on match.
pub(crate) fn row_matches_committer_time(
    graph: &WalkGraph,
    hash: crate::store::HashKind,
    pos: u32,
    data: &[u8],
) -> Result<Option<i64>, Error> {
    let (tree, parents, seconds) = parse_commit_header(data, hash)?;
    // Read `tree` first so paged graphs fetch the full `tree + 16B suffix`
    // CDAT row in a single `pread64` and warm `CdatRowCache` for `time`/`parents`.
    let matched = graph.tree(pos)? == tree.oid()
        && graph.time(pos) == seconds
        && graph
            .parents(pos)
            .iter()
            .map(|&p| graph.id(p))
            .eq(parents.iter().map(|id| id.oid()));
    Ok(matched.then_some(seconds))
}

/// Whether a graph row repeats the date, tree and parents of its commit.
pub(crate) fn row_matches(
    graph: &WalkGraph,
    hash: crate::store::HashKind,
    pos: u32,
    data: &[u8],
) -> Result<bool, Error> {
    Ok(row_matches_committer_time(graph, hash, pos, data)?.is_some())
}

/// Scan raw commit headers for the `author ` Unix timestamp without allocating
/// or parsing tree/parent hex OIDs, committer, encoding, or message bodies.
fn commit_author_time(data: &[u8]) -> Option<i64> {
    let mut rest = data;
    while !rest.is_empty() {
        let end = rest.iter().position(|&b| b == b'\n').unwrap_or(rest.len());
        let line = &rest[..end];
        if line.is_empty() {
            break;
        }
        if let Some(author) = line.strip_prefix(b"author ") {
            let gt = author.iter().rposition(|&b| b == b'>')?;
            let after = author.get(gt + 1..)?.strip_prefix(b" ")?;
            let ts_end = after.iter().position(|&b| b == b' ').unwrap_or(after.len());
            let ts = std::str::from_utf8(&after[..ts_end]).ok()?;
            return ts.parse::<i64>().ok();
        }
        rest = rest.get(end + 1..).unwrap_or_default();
    }
    None
}

/// Dense edges into the selected commits only, shared by ordering and
/// bisection. Parents outside the range contribute no weight.
struct OrderedRows {
    order: Vec<usize>,
    offsets: Vec<usize>,
    parents: Vec<usize>,
}

/// Half-open runs of ancestors numbered in parents-first order. A linear
/// chain is one run. A merge combines runs without revisiting graph rows.
#[derive(Clone, Default)]
struct BisectReach {
    runs: Vec<(usize, usize)>,
    weight: usize,
}

impl BisectReach {
    fn append(&mut self, start: usize, end: usize) {
        if let Some((_, last)) = self.runs.last_mut()
            && start <= *last
        {
            self.weight += end.saturating_sub(*last);
            *last = (*last).max(end);
        } else {
            self.runs.push((start, end));
            self.weight += end - start;
        }
    }

    fn union(&mut self, other: &Self, budget: &mut usize) -> Result<(), Error> {
        Self::charge(budget, self.runs.len() + other.runs.len())?;
        let mut merged = Self::default();
        let mut left = self.runs.iter().copied().peekable();
        for &(start, end) in &other.runs {
            while let Some((a, b)) = left.next_if(|&(a, _)| a <= start) {
                merged.append(a, b);
            }
            merged.append(start, end);
        }
        for (a, b) in left {
            merged.append(a, b);
        }
        *self = merged;
        Ok(())
    }

    fn charge(budget: &mut usize, work: usize) -> Result<(), Error> {
        *budget = budget.checked_sub(work).ok_or(Error::UnsupportedHistory(
            "bisect merge reachability exceeds limits",
        ))?;
        Ok(())
    }
}

pub(crate) struct QueryWalk {
    objects: InspectionObjects,
    overrides: crate::graph::ParentOverrides,
    missing: MissingAction,
    missing_commits: Vec<ObjectId>,
    missing_info: HashMap<ObjectId, (ObjectKind, Vec<u8>)>,
    omitted: HashSet<ObjectId, OdbKeyBuildHasher>,
    object_ends: Vec<usize>,
    pub(crate) nodes: HashMap<ObjectId, CommitNode, OdbKeyBuildHasher>,
    graph: std::sync::Arc<WalkGraph>,
    bloom_active: bool,
    checked: BitSet,
    visited: BitSet,
    rows: usize,
    edges: usize,
    limits: GraphLimits,
    hash: crate::store::HashKind,
}

impl QueryWalk {
    pub(crate) fn new(repo: &Repository, limits: GraphLimits) -> Result<Self, Error> {
        Self::open(repo, limits, true)
    }

    fn open(repo: &Repository, limits: GraphLimits, accept_grafts: bool) -> Result<Self, Error> {
        let common = repo.common_anchor()?;
        let overrides = if accept_grafts {
            repo.parent_overrides(&common, limits)?
        } else {
            crate::graph::ParentOverrides::shallow_only(repo.history_boundaries(&common, limits)?)
        };
        let objects = InspectionObjects::new(repo, &common)?;
        Ok(Self {
            objects,
            overrides,
            missing: MissingAction::Error,
            missing_commits: Vec::new(),
            missing_info: HashMap::new(),
            omitted: HashSet::with_hasher(OdbKeyBuildHasher),
            object_ends: Vec::new(),
            nodes: HashMap::with_hasher(OdbKeyBuildHasher),
            graph: Default::default(),
            bloom_active: false,
            checked: BitSet::default(),
            visited: BitSet::default(),
            rows: 0,
            edges: 0,
            limits,
            hash: repo.object_hash(),
        })
    }

    pub(crate) fn uses_stored_edges(&self) -> bool {
        self.overrides.is_empty() && !self.objects.has_replacements()
    }

    pub(crate) fn node(&mut self, id: ObjectId) -> Result<&CommitNode, Error> {
        let nodes_len = self.nodes.len();
        let count = nodes_len + self.rows;
        Ok(match self.nodes.entry(id) {
            std::collections::hash_map::Entry::Occupied(entry) => entry.into_mut(),
            std::collections::hash_map::Entry::Vacant(entry) => {
                if count >= self.limits.max_commits {
                    return Err(Error::GraphLimit {
                        resource: "commits",
                        limit: self.limits.max_commits,
                    });
                }
                if nodes_len == 64 {
                    self.objects.expect_long_walk();
                }
                #[cfg(test)]
                COMMITS_DECODED.with(|work| work.set(work.get() + 1));
                let (actual, data) = self.objects.read(id)?;
                if actual != ObjectKind::Commit {
                    return Err(Error::UnexpectedKind {
                        expected: ObjectKind::Commit,
                        actual,
                    });
                }
                let (tree, commit_parents, time) = parse_commit_header(&data, self.hash)?;
                let parents = self.overrides.take_parents(id, commit_parents);
                self.edges += parents.len();
                if self.edges > self.limits.max_parent_links {
                    return Err(Error::GraphLimit {
                        resource: "parent links",
                        limit: self.limits.max_parent_links,
                    });
                }
                entry.insert(CommitNode {
                    parents,
                    time,
                    tree,
                })
            }
        })
    }

    // Check every tip, including negative tips and each ODB-to-graph
    // transition. A mismatch invalidates the entire walk, even if earlier
    // tips already contributed to exclusions or output.
    fn check_row(&mut self, pos: u32, data: &[u8]) -> Result<(), Error> {
        if !row_matches(&self.graph, self.hash, pos, data)? {
            return Err(Error::Other(Box::new(StaleGraph)));
        }
        self.checked.insert(pos);
        Ok(())
    }

    fn enter(&mut self, id: ObjectId) -> Result<Visit, Error> {
        let Some(pos) = self.graph.position(id.oid()) else {
            return Ok(Visit::Object(id));
        };
        if !self.checked.contains(pos) && !self.visited.contains(pos) {
            let (actual, data) = self.objects.read(id)?;
            if actual != ObjectKind::Commit {
                return Err(Error::UnexpectedKind {
                    expected: ObjectKind::Commit,
                    actual,
                });
            }
            self.check_row(pos, &data)?;
        }
        Ok(Visit::Row(pos))
    }

    fn visit_row(&mut self, pos: u32) -> Result<(), Error> {
        if self.visited.insert(pos) {
            crate::store::bump_graph_visited_nodes();
            self.rows += 1;
            if self.nodes.len() + self.rows > self.limits.max_commits {
                return Err(Error::GraphLimit {
                    resource: "commits",
                    limit: self.limits.max_commits,
                });
            }
            self.edges += self.graph.parents(pos).len();
            if self.edges > self.limits.max_parent_links {
                return Err(Error::GraphLimit {
                    resource: "parent links",
                    limit: self.limits.max_parent_links,
                });
            }
        }
        Ok(())
    }

    fn id(&self, visit: Visit) -> ObjectId {
        match visit {
            Visit::Row(pos) => self.graph.id(pos).into(),
            Visit::Object(id) => id,
        }
    }

    fn summary(&self, id: ObjectId) -> Result<(i64, usize), Error> {
        if let Some(pos) = self.graph.position(id.oid()) {
            return Ok((self.graph.time(pos), self.graph.parents(pos).len()));
        }
        let node = self
            .nodes
            .get(&id)
            .ok_or_else(|| store_corrupt("missing selected commit"))?;
        Ok((node.time, node.parents.len()))
    }

    fn tree(&mut self, id: ObjectId) -> Result<ObjectId, Error> {
        if let Some(pos) = self.graph.position(id.oid()) {
            self.visit_row(pos)?;
            return Ok(self.graph.tree(pos)?.into());
        }
        Ok(self.node(id)?.tree)
    }

    /// The tree and parents of a commit from the graph row or the object.
    pub(crate) fn links(&mut self, id: ObjectId) -> Result<CommitLinks, Error> {
        if let Some(pos) = self.graph.position(id.oid()) {
            self.visit_row(pos)?;
            let parents = self.graph.parents(pos);
            return Ok(CommitLinks {
                tree: self.graph.tree(pos)?.into(),
                parents: parents.len(),
                first: parents.first().map(|&p| self.graph.id(p).into()),
            });
        }
        let node = self.node(id)?;
        Ok(CommitLinks {
            tree: node.tree,
            parents: node.parents.len(),
            first: node.parents.first().copied(),
        })
    }

    /// Without a graph, a single excluded tip is a sufficient cut if
    /// *every* path from the positive tips reaches it. No node above
    /// the cut can also be its ancestor in a DAG. Stop probing on a
    /// separate root or a large cone and reuse the decoded nodes in the
    /// general walk. Replacement edges may introduce cycles.
    fn shortlog_cut(&mut self, tips: &[Tip], bottom: ObjectId) -> Result<bool, Error> {
        if self.objects.has_replacements() {
            return Ok(false);
        }
        let mut pending: Vec<_> = tips.iter().map(|tip| tip.id).collect();
        let mut seen = HashSet::new();
        while let Some(id) = pending.pop() {
            if id == bottom || !seen.insert(id) {
                continue;
            }
            if seen.len() > 4096 {
                return Ok(false);
            }
            crate::store::bump_odb_frontier_visits();
            let node = self.node(id)?;
            if node.parents.is_empty() {
                return Ok(false);
            }
            pending.extend_from_slice(&node.parents);
        }
        Ok(true)
    }

    pub(crate) fn reachable(
        &mut self,
        roots: impl IntoIterator<Item = ObjectId>,
    ) -> Result<HashSet<ObjectId>, Error> {
        self.reachable_parents(roots, false)
    }

    /// Settle the negative frontier only down to each positive row.
    /// The validated generation is monotone along every edge, so after
    /// draining ranks >= the candidate (including saturated ties), no
    /// pending negative can reach it. Stop at the first excluded parent
    /// on each path. Selection still uses its normal date/order heap.
    fn object_cut(
        &mut self,
        tips: &[Tip],
        bottoms: &[ObjectId],
    ) -> Result<Option<CommitSet>, Error> {
        if bottoms.is_empty() || tips.is_empty() || self.graph.len() == 0 {
            return Ok(None);
        }
        let mut positive = Vec::new();
        let mut negative = BinaryHeap::new();
        let mut excluded = BitSet::with_bits(self.graph.len());
        for &id in bottoms {
            let Visit::Row(pos) = self.enter(id)? else {
                return Ok(None);
            };
            if excluded.insert(pos) {
                negative.push((self.graph.generation(pos), pos));
            }
        }
        for tip in tips {
            let Visit::Row(pos) = self.enter(tip.id)? else {
                return Ok(None);
            };
            positive.push(pos);
        }
        let mut seen = BitSet::with_bits(self.graph.len());
        while let Some(pos) = positive.pop() {
            if !seen.insert(pos) || excluded.contains(pos) {
                continue;
            }
            let rank = self.graph.generation(pos);
            while let Some(&(top, row)) = negative.peek()
                && top >= rank
                && !excluded.contains(pos)
            {
                negative.pop();
                self.visit_row(row)?;
                for &parent in self.graph.parents(row).iter() {
                    if excluded.insert(parent) {
                        negative.push((self.graph.generation(parent), parent));
                    }
                }
            }
            if !excluded.contains(pos) {
                self.visit_row(pos)?;
                positive.extend_from_slice(&self.graph.parents(pos));
            }
        }
        Ok(Some(CommitSet {
            bits: excluded,
            oids: HashSet::new(),
            empty: false,
        }))
    }

    fn reachable_set(
        &mut self,
        roots: impl IntoIterator<Item = ObjectId>,
        first: bool,
    ) -> Result<CommitSet, Error> {
        let mut pending = roots.into_iter().map(Visit::Object).collect::<Vec<_>>();
        if pending.is_empty() {
            return Ok(CommitSet::empty());
        }
        let limit = if first { 1 } else { usize::MAX };
        let mut bits = BitSet::with_bits(self.graph.len());
        let mut oids = HashSet::new();
        while let Some(next) = pending.pop() {
            #[cfg(test)]
            REACHABILITY_WORK.with(|work| work.set(work.get() + 1));
            let next = match next {
                Visit::Object(id) => self.enter(id)?,
                row => row,
            };
            match next {
                Visit::Row(pos) => {
                    if !bits.insert(pos) {
                        continue;
                    }
                    self.visit_row(pos)?;
                    pending.extend(
                        self.graph
                            .parents(pos)
                            .iter()
                            .take(limit)
                            .copied()
                            .map(Visit::Row),
                    );
                }
                Visit::Object(id) => {
                    if !oids.insert(id) {
                        continue;
                    }
                    pending.extend(
                        self.node(id)?
                            .parents
                            .iter()
                            .take(limit)
                            .copied()
                            .map(Visit::Object),
                    );
                }
            }
        }
        Ok(CommitSet {
            bits,
            oids,
            empty: false,
        })
    }

    /// The excluded commits that a walk from `tips` can meet, without the
    /// history below them. `None` leaves the question to
    /// [`Self::reachable_set`].
    fn excluded_near(
        &mut self,
        exclusions: &[ObjectId],
        tips: &[Tip],
    ) -> Result<Option<CommitSet>, Error> {
        if exclusions.is_empty() || self.graph.len() == 0 {
            return Ok(None);
        }
        let graph = self.graph.clone();
        let mut paint = RangePaint::default();
        // Commits outside the graph are few and are all visited.
        let mut oids = HashSet::new();
        let starts = [
            (exclusions.to_vec(), RangePaint::EXCLUDED),
            (tips.iter().map(|tip| tip.id).collect(), RangePaint::WANTED),
        ];
        for (mut pending, color) in starts {
            let mut seen = HashSet::new();
            while let Some(id) = pending.pop() {
                match self.enter(id)? {
                    Visit::Row(pos) => {
                        if !paint.paint(&graph, pos, color)? {
                            return Ok(None);
                        }
                    }
                    Visit::Object(id) => {
                        if seen.insert(id) {
                            if color == RangePaint::EXCLUDED {
                                oids.insert(id);
                            }
                            pending.extend(self.node(id)?.parents.iter().copied());
                        }
                    }
                }
            }
        }
        if !paint.settle(&graph, |pos, _| self.visit_row(pos))? {
            return Ok(None);
        }
        let mut bits = BitSet::with_bits(graph.len());
        for pos in paint.excluded() {
            bits.insert(pos);
        }
        Ok(Some(CommitSet {
            bits,
            oids,
            empty: false,
        }))
    }

    fn reachable_parents(
        &mut self,
        roots: impl IntoIterator<Item = ObjectId>,
        first: bool,
    ) -> Result<HashSet<ObjectId>, Error> {
        let set = self.reachable_set(roots, first)?;
        Ok(set.to_hash_set(&self.graph))
    }

    #[cfg(test)]
    pub(crate) fn ordered(&mut self, root: ObjectId) -> Result<Vec<ObjectId>, Error> {
        self.ordered_excluding(root, &HashSet::new())
    }

    #[cfg(test)]
    pub(crate) fn ordered_excluding(
        &mut self,
        root: ObjectId,
        excluded: &HashSet<ObjectId>,
    ) -> Result<Vec<ObjectId>, Error> {
        let excluded = CommitSet::from_hash_set(excluded, &self.graph);
        Ok(self
            .select(
                &[Tip {
                    id: root,
                    side: Side::Right,
                }],
                &excluded,
                &RevListOptions::default(),
                None,
                &HashSet::new(),
            )?
            .into_iter()
            .map(|entry| entry.id)
            .collect())
    }

    // Reaching the exclusion along actual first parents proves the cut.
    fn first_parent_cut(
        &mut self,
        tip: ObjectId,
        bottom: ObjectId,
        options: &RevListOptions,
    ) -> Result<RevList, Error> {
        let excluded = CommitSet::from_hash_set(&HashSet::from([bottom]), &self.graph);
        let commits = self.select(
            &[Tip {
                id: tip,
                side: Side::Right,
            }],
            &excluded,
            options,
            None,
            &HashSet::new(),
        )?;
        Ok(RevList {
            commits,
            ..Default::default()
        })
    }

    fn select(
        &mut self,
        tips: &[Tip],
        excluded: &CommitSet,
        options: &RevListOptions,
        mut filter: Option<(&mut Filter, bool)>,
        equivalent: &HashSet<ObjectId>,
    ) -> Result<Vec<ListedCommit>, Error> {
        let mut seen = HashSet::new();
        let mut marked = BitSet::with_bits(self.graph.len());
        let mut pending = Pending::new();
        let mut serial = 0usize;
        let mut insert = |walk: &mut Self, pending: &mut Pending, next, side| {
            let next = match next {
                Visit::Object(id) => {
                    if excluded.contains_id(&walk.graph, id)
                        || (!walk.omitted.is_empty() && walk.omitted.contains(&id))
                    {
                        return Ok(());
                    }
                    walk.enter(id)?
                }
                Visit::Row(pos) => {
                    if excluded.contains_row(pos)
                        || (!walk.omitted.is_empty()
                            && walk.omitted.contains(&walk.graph.id(pos).into()))
                    {
                        return Ok(());
                    }
                    Visit::Row(pos)
                }
            };
            let time = match next {
                Visit::Row(pos) => {
                    if !marked.insert(pos) {
                        return Ok(());
                    }
                    walk.visit_row(pos)?;
                    walk.graph.time(pos)
                }
                Visit::Object(id) => {
                    if !seen.insert(id) {
                        return Ok(());
                    }
                    if walk.missing != MissingAction::Error && !walk.present(id)? {
                        walk.missing_commits.push(id);
                        walk.missing_info
                            .insert(id, (ObjectKind::Commit, Vec::new()));
                        return Ok(());
                    }
                    walk.node(id)?.time
                }
            };
            pending.push((time, Reverse(serial), next, side));
            serial += 1;
            Ok::<_, Error>(())
        };
        let limit = options.max_count.unwrap_or(usize::MAX);
        // The CLI shares this result with --count. Avoid doubling the
        // output buffer for a full traversal of a large indexed history.
        let capacity = if excluded.empty && !options.first_parent && filter.is_none() {
            self.graph.len().min(limit).min(self.limits.max_commits)
        } else {
            0
        };
        let mut result = Vec::with_capacity(capacity);
        if limit == 0 {
            return Ok(result);
        }
        for tip in tips {
            insert(self, &mut pending, Visit::Object(tip.id), tip.side)?;
        }
        // A paged octopus row owns its decoded EDGE vector. Keep it
        // through the expansion, independently of mutable walk state.
        let graph = self.graph.clone();
        let mut skip = options.skip;
        while let Some((time, _, next, side)) = pending.pop() {
            if filter.as_ref().is_some_and(|(f, _)| f.too_old(time)) {
                continue;
            }
            let id = self.id(next);
            let (parents, count) = match next {
                Visit::Row(pos) => {
                    let parents = graph.parents(pos);
                    let count = parents.len();
                    (Some(parents), count)
                }
                Visit::Object(id) => (None, self.nodes[&id].parents.len()),
            };
            let mut selected = options.selects_parent_count(count);
            if selected && let Some((f, needs_commit)) = &mut filter {
                selected = f.within_date_filter(time);
                if selected && *needs_commit {
                    let (_, data) = self.objects.read(id)?;
                    selected = f.matches(&Commit::parse(&data, self.hash)?)?;
                }
            }
            let equivalent = equivalent.contains(&id);
            selected &= (!options.left_only || side == Side::Left)
                && (!options.right_only || side == Side::Right);
            if selected && !(equivalent && options.cherry == PatchEquivalence::Omit) {
                if skip > 0 {
                    skip -= 1;
                } else {
                    result.push(ListedCommit {
                        time,
                        id,
                        side,
                        equivalent,
                    });
                    if result.len() == limit {
                        break;
                    }
                }
            }
            let follow = if options.no_walk {
                0
            } else if options.first_parent {
                count.min(1)
            } else {
                count
            };
            if let Some(parents) = parents {
                for &parent in &parents[..follow] {
                    insert(self, &mut pending, Visit::Row(parent), side)?;
                }
            } else {
                for i in 0..follow {
                    let parent = self.nodes[&id].parents[i];
                    insert(self, &mut pending, Visit::Object(parent), side)?;
                }
            }
        }
        if options.reverse {
            result.reverse();
        }
        Ok(result)
    }

    /// Apply output selection to an already ordered candidate list.
    fn finish(
        &mut self,
        list: Vec<ListedCommit>,
        options: &RevListOptions,
        mut filter: Option<(&mut Filter, bool)>,
        equivalent: &HashSet<ObjectId>,
    ) -> Result<Vec<ListedCommit>, Error> {
        let limit = options.max_count.unwrap_or(usize::MAX);
        let mut result = Vec::new();
        if limit == 0 {
            return Ok(result);
        }
        let mut skip = options.skip;
        let needs_parent_count = options.merges
            || options.no_merges
            || options.min_parents.is_some()
            || options.max_parents.is_some();
        for entry in list {
            let (time, parent_count) = if needs_parent_count {
                self.summary(entry.id)?
            } else {
                (entry.time, 0)
            };
            let mut selected = (!needs_parent_count || options.selects_parent_count(parent_count))
                && (!options.left_only || entry.side == Side::Left)
                && (!options.right_only || entry.side == Side::Right);
            if selected && let Some((f, needs_commit)) = &mut filter {
                selected = !f.too_old(time) && f.within_date_filter(time);
                if selected && *needs_commit {
                    let (_, data) = self.objects.read(entry.id)?;
                    selected = f.matches(&Commit::parse(&data, self.hash)?)?;
                }
            }
            let equivalent = equivalent.contains(&entry.id);
            if !selected || equivalent && options.cherry == PatchEquivalence::Omit {
                continue;
            }
            if skip > 0 {
                skip -= 1;
                continue;
            }
            result.push(ListedCommit {
                equivalent,
                ..entry
            });
            if result.len() == limit {
                break;
            }
        }
        if options.reverse {
            result.reverse();
        }
        Ok(result)
    }

    /// Selection has already visited these commits. Borrow either source
    /// so reordering, ancestry and bisection need no per-row ID vector.
    fn parents_of(
        &self,
        id: ObjectId,
        first_parent: bool,
    ) -> Result<impl Iterator<Item = ObjectId> + '_, Error> {
        let (indexed, decoded): (Option<_>, &[ObjectId]) =
            if let Some(pos) = self.graph.position(id.oid()) {
                (Some(self.graph.parents(pos)), &[])
            } else {
                let node = self
                    .nodes
                    .get(&id)
                    .ok_or_else(|| store_corrupt("missing selected commit"))?;
                (None, &node.parents)
            };
        Ok(indexed
            .into_iter()
            .flat_map(|parents| (0..parents.len()).map(move |i| parents[i]))
            .map(|p| ObjectId::from(self.graph.id(p)))
            .chain(decoded.iter().copied())
            .take(if first_parent { 1 } else { usize::MAX }))
    }

    /// Keep commits that are a target, have a parent chain inside `list`
    /// that reaches a target, or are in `ancestors` (of explicit targets).
    /// Every parent joins a path, even when --first-parent picked the list.
    fn ancestry_path(
        &mut self,
        list: Vec<ListedCommit>,
        bottoms: &HashSet<ObjectId>,
        ancestors: &HashSet<ObjectId>,
    ) -> Result<Vec<ListedCommit>, Error> {
        let members: HashSet<ObjectId> = list.iter().map(|entry| entry.id).collect();
        let mut kept = HashMap::<ObjectId, bool>::new();
        for entry in &list {
            let mut stack = vec![(entry.id, false)];
            while let Some((id, expanded)) = stack.pop() {
                if kept.contains_key(&id) {
                    continue;
                }
                let mut parents = self.parents_of(id, false)?;
                if expanded {
                    let value = bottoms.contains(&id)
                        || parents.any(|parent| {
                            bottoms.contains(&parent) || kept.get(&parent).copied().unwrap_or(false)
                        });
                    kept.insert(id, value);
                } else {
                    stack.push((id, true));
                    stack.extend(
                        parents
                            .filter(|parent| members.contains(parent) && !kept.contains_key(parent))
                            .map(|parent| (parent, false)),
                    );
                }
            }
        }
        Ok(list
            .into_iter()
            .filter(|entry| {
                ancestors.contains(&entry.id) || kept.get(&entry.id).copied().unwrap_or(false)
            })
            .collect())
    }

    /// Boundaries start in reverse discovery order. A child on the
    /// boundary must precede its parent even when dates are skewed.
    /// Date and author-date walks pick the newest ready boundary by the
    /// requested timestamp, breaking ties in reverse discovery order.
    fn boundary_of(
        &mut self,
        shown: &[ObjectId],
        parents: &HashMap<ObjectId, Vec<ObjectId>>,
        order: Order,
    ) -> Result<Vec<ObjectId>, Error> {
        // Fast path when all shown commits are in `WalkGraph` with no
        // parent rewrites: compute boundary membership and intra-boundary
        // edges entirely in `u32` graph-position space without OID hashing
        // or repeated OIDL binary searches.
        if self.graph.len() > 0 && parents.is_empty() {
            let mut shown_pos = Vec::with_capacity(shown.len());
            let mut all_indexed = true;
            for id in shown {
                if let Some(pos) = self.graph.position(id.oid()) {
                    shown_pos.push(pos);
                } else {
                    all_indexed = false;
                    break;
                }
            }
            if all_indexed {
                let mut seen = BitSet::with_bits(self.graph.len());
                for &pos in &shown_pos {
                    seen.insert(pos);
                }
                let mut pending = Vec::new();
                for &pos in &shown_pos {
                    for &parent in self.graph.parents(pos).iter() {
                        if seen.insert(parent) {
                            pending.push(parent);
                        }
                    }
                }
                if pending.is_empty() {
                    return Ok(Vec::new());
                }
                let total = pending.len();
                let mut index_of = HashMap::<u32, usize>::with_capacity(total);
                for (i, &pos) in pending.iter().enumerate() {
                    index_of.insert(pos, i);
                }
                let mut children = vec![0usize; total];
                let mut offsets = Vec::with_capacity(total + 1);
                offsets.push(0);
                let mut edges = Vec::new();
                for &pos in &pending {
                    for &parent in self.graph.parents(pos).iter() {
                        if let Some(&pidx) = index_of.get(&parent) {
                            children[pidx] += 1;
                            edges.push(pidx);
                        }
                    }
                    offsets.push(edges.len());
                }
                let ids: Vec<ObjectId> = pending
                    .iter()
                    .map(|&pos| ObjectId::from(self.graph.id(pos)))
                    .collect();
                let times: Option<Vec<i64>> = match order {
                    Order::Default | Order::Topo => None,
                    Order::Date => Some(pending.iter().map(|&pos| self.graph.time(pos)).collect()),
                    Order::AuthorDate => {
                        if self.missing == MissingAction::Error {
                            Some(self.batch_author_times_vec(&ids)?)
                        } else {
                            let mut ts = Vec::with_capacity(total);
                            for &id in &ids {
                                ts.push(self.boundary_time(id, order)?);
                            }
                            Some(ts)
                        }
                    }
                };
                let mut result = Vec::with_capacity(total);
                match times {
                    None => {
                        let mut stack: Vec<usize> =
                            (0..total).filter(|&i| children[i] == 0).collect();
                        while let Some(i) = stack.pop() {
                            result.push(ids[i]);
                            for &pidx in &edges[offsets[i]..offsets[i + 1]] {
                                children[pidx] -= 1;
                                if children[pidx] == 0 {
                                    stack.push(pidx);
                                }
                            }
                        }
                    }
                    Some(ts) => {
                        let mut serial = 0usize;
                        let mut ready = BinaryHeap::new();
                        for i in (0..total).rev() {
                            if children[i] == 0 {
                                ready.push((ts[i], Reverse(serial), i));
                                serial += 1;
                            }
                        }
                        while let Some((_, _, i)) = ready.pop() {
                            result.push(ids[i]);
                            for &pidx in &edges[offsets[i]..offsets[i + 1]] {
                                children[pidx] -= 1;
                                if children[pidx] == 0 {
                                    ready.push((ts[pidx], Reverse(serial), pidx));
                                    serial += 1;
                                }
                            }
                        }
                    }
                }
                if result.len() != total {
                    return Err(Error::GraphCycle);
                }
                return Ok(result);
            }
        }
        let mut seen: HashSet<_> = shown.iter().copied().collect();
        let mut pending = Vec::new();
        for id in shown {
            if let Some(ps) = parents.get(id) {
                for &parent in ps {
                    if seen.insert(parent) {
                        pending.push(parent);
                    }
                }
            } else {
                for parent in self.parents_of(*id, false)? {
                    if seen.insert(parent) {
                        pending.push(parent);
                    }
                }
            }
        }
        let mut children = HashMap::<ObjectId, usize>::new();
        let mut edges = HashMap::new();
        let members: HashSet<_> = pending.iter().copied().collect();
        for &id in &pending {
            // A skipped second parent under --first-parent may not have
            // been opened. It contributes no edges in that case.
            if !self.nodes.contains_key(&id) && self.graph.position(id.oid()).is_none() {
                continue;
            }
            let mut links = Vec::new();
            for parent in self.parents_of(id, false)? {
                if members.contains(&parent) {
                    *children.entry(parent).or_default() += 1;
                    links.push(parent);
                }
            }
            edges.insert(id, links);
        }
        let author_times = if order == Order::AuthorDate && self.missing == MissingAction::Error {
            let vals = self.batch_author_times_vec(&pending)?;
            let mut map = crate::inspection::IdMap::default();
            map.reserve(pending.len());
            for (&id, ts) in pending.iter().zip(vals) {
                map.insert(id, ts);
            }
            Some(map)
        } else {
            None
        };
        pending.retain(|id| !children.contains_key(id));
        let mut result = Vec::with_capacity(members.len());
        match order {
            Order::Default | Order::Topo => {
                while let Some(id) = pending.pop() {
                    result.push(id);
                    for parent in edges.remove(&id).unwrap_or_default() {
                        if let Some(n) = children.get_mut(&parent) {
                            *n -= 1;
                            if *n == 0 {
                                pending.push(parent);
                            }
                        }
                    }
                }
            }
            Order::Date | Order::AuthorDate => {
                let mut serial = 0usize;
                let mut ready = BinaryHeap::new();
                for id in pending.into_iter().rev() {
                    let time = match &author_times {
                        Some(map) => map[&id],
                        None => self.boundary_time(id, order)?,
                    };
                    ready.push((time, Reverse(serial), id));
                    serial += 1;
                }
                while let Some((_, _, id)) = ready.pop() {
                    result.push(id);
                    for parent in edges.remove(&id).unwrap_or_default() {
                        if let Some(n) = children.get_mut(&parent) {
                            *n -= 1;
                            if *n == 0 {
                                let time = match &author_times {
                                    Some(map) => map[&parent],
                                    None => self.boundary_time(parent, order)?,
                                };
                                ready.push((time, Reverse(serial), parent));
                                serial += 1;
                            }
                        }
                    }
                }
            }
        }
        if result.len() != members.len() {
            return Err(Error::GraphCycle);
        }
        Ok(result)
    }

    fn boundary_time(&mut self, id: ObjectId, order: Order) -> Result<i64, Error> {
        if order == Order::Date {
            if let Some(node) = self.nodes.get(&id) {
                return Ok(node.time);
            }
            if let Some(pos) = self.graph.position(id.oid()) {
                return Ok(self.graph.time(pos));
            }
        }
        if self.missing != MissingAction::Error && !self.present(id)? {
            return Ok(0);
        }
        let (_, data) = self.objects.read(id)?;
        if order == Order::AuthorDate
            && let Some(ts) = commit_author_time(&data)
        {
            return Ok(ts);
        }
        let commit = Commit::parse(&data, self.hash)?;
        Ok(if order == Order::AuthorDate {
            commit.author.seconds
        } else {
            commit.committer.seconds
        })
    }

    fn author_time(&mut self, id: ObjectId) -> Result<i64, Error> {
        let (_, data) = self.objects.read(id)?;
        if let Some(ts) = commit_author_time(&data) {
            return Ok(ts);
        }
        Ok(Commit::parse(&data, self.hash)?.author.seconds)
    }

    /// Read author timestamps for `ids` in input order using lightweight
    /// zero-allocation header scanning (`commit_author_time`) and parallel
    /// independent pack readers on Unix for medium/large slices.
    fn batch_author_times_vec(&mut self, ids: &[ObjectId]) -> Result<Vec<i64>, Error> {
        if ids.is_empty() {
            return Ok(Vec::new());
        }
        let hash = self.hash;
        #[cfg(unix)]
        if ids.len() >= 256 {
            // Read the first commit up front so the pack catalog is opened
            // before promoting the index and forking parallel readers.
            let first_ts = self.author_time(ids[0])?;
            let rest = &ids[1..];
            self.objects.prepare_parallel_reads(rest.len());
            let lanes = std::thread::available_parallelism().map_or(1, |n| n.get().min(4));
            if lanes >= 2 {
                let mut readers = Vec::with_capacity(lanes - 1);
                for _ in 1..lanes {
                    match self.objects.history_reader() {
                        Some(mut r) => {
                            r.set_delta_cache_limit(512 * 1024);
                            readers.push(r);
                        }
                        None => break,
                    }
                }
                if !readers.is_empty() {
                    let io = crate::fsx::current_io_scope();
                    let worker_count = readers.len() + 1;
                    let chunk_len = rest.len().div_ceil(worker_count);
                    let mut chunks = rest.chunks(chunk_len);
                    let first_chunk = chunks.next().unwrap_or(&[]);
                    let rest_chunks: Vec<&[ObjectId]> = chunks.collect();
                    let read_slice = |reader: &mut InspectionObjects,
                                      slice: &[ObjectId]|
                     -> Result<Vec<i64>, Error> {
                        let mut out = Vec::with_capacity(slice.len());
                        for &id in slice {
                            let (_, data) = reader.read(id)?;
                            let ts = match commit_author_time(&data) {
                                Some(ts) => ts,
                                None => Commit::parse(&data, hash)?.author.seconds,
                            };
                            out.push(ts);
                        }
                        Ok(out)
                    };
                    return std::thread::scope(|scope| {
                        let mut jobs = Vec::with_capacity(rest_chunks.len());
                        for (mut reader, slice) in readers.into_iter().zip(rest_chunks) {
                            let io = io.clone();
                            let job = std::thread::Builder::new().spawn_scoped(scope, move || {
                                let _guard = crate::fsx::enter_io_scope(io);
                                let vals = read_slice(&mut reader, slice)?;
                                Ok::<_, Error>((vals, crate::store::hotpath_counters()))
                            });
                            if let Ok(job) = job {
                                jobs.push(job);
                            } else {
                                return Err(store_corrupt("author-date worker spawn failed"));
                            }
                        }
                        let mut all = Vec::with_capacity(ids.len());
                        all.push(first_ts);
                        all.extend(read_slice(&mut self.objects, first_chunk)?);
                        for job in jobs {
                            let (vals, work) = job
                                .join()
                                .map_err(|_| store_corrupt("author-date worker failed"))??;
                            crate::store::add_scan_work(&work);
                            all.extend(vals);
                        }
                        Ok(all)
                    });
                }
            }
            let mut out = Vec::with_capacity(ids.len());
            out.push(first_ts);
            for &id in rest {
                out.push(self.author_time(id)?);
            }
            return Ok(out);
        }
        let mut out = Vec::with_capacity(ids.len());
        for &id in ids {
            out.push(self.author_time(id)?);
        }
        Ok(out)
    }

    /// Single-pass `u32` `WalkGraph` implementation for ordered `rev-list`
    /// (`--topo-order`, `--date-order`, `--author-date-order`) with optional
    /// `--boundary`. Combines `RangePaint` exclusion, `u32` discovery/Kahn
    /// sorting, and a single parallel `batch_author_times_vec` pass over both
    /// shown and boundary commits when unbounded.
    fn fast_ordered_graph_rev_list(
        &mut self,
        db: &crate::store::odb::ObjectDatabase,
        tip_pos: &[u32],
        exc_pos: &[u32],
        options: &RevListOptions,
    ) -> Result<Option<RevList>, Error> {
        let graph = self.graph.clone();
        let mut excluded_bits = BitSet::with_bits(if exc_pos.is_empty() { 0 } else { graph.len() });
        if !exc_pos.is_empty() {
            let mut paint = RangePaint::default();
            for &pos in exc_pos {
                if !paint.paint(&graph, pos, RangePaint::EXCLUDED)? {
                    return Ok(None);
                }
            }
            for &pos in tip_pos {
                if !paint.paint(&graph, pos, RangePaint::WANTED)? {
                    return Ok(None);
                }
            }
            let mut visits = 0usize;
            let settled = paint.settle(&graph, |_, _| {
                visits += 1;
                if visits > self.limits.max_commits {
                    return Err(Error::GraphLimit {
                        resource: "commits",
                        limit: self.limits.max_commits,
                    });
                }
                crate::store::bump_graph_visited_nodes();
                Ok(())
            })?;
            if !settled {
                return Ok(None);
            }
            for pos in paint.excluded() {
                excluded_bits.insert(pos);
            }
        }
        let is_excluded = |pos: u32| !exc_pos.is_empty() && excluded_bits.contains(pos);

        // Discover commits in exact committer-date newest-first order (matching `select`).
        let mut seen = BitSet::with_bits(graph.len());
        let mut queue = BinaryHeap::<(i64, Reverse<usize>, u32)>::new();
        let mut serial = 0usize;
        for &tip in tip_pos {
            if !is_excluded(tip) && seen.insert(tip) {
                queue.push((graph.time(tip), Reverse(serial), tip));
                serial += 1;
            }
        }
        let mut list_pos: Vec<u32> = Vec::new();
        let mut list_time: Vec<i64> = Vec::new();
        let mut edges_charged = 0usize;
        while let Some((time, _, pos)) = queue.pop() {
            if list_pos.len() >= self.limits.max_commits {
                return Err(Error::GraphLimit {
                    resource: "commits",
                    limit: self.limits.max_commits,
                });
            }
            crate::store::bump_graph_visited_nodes();
            list_pos.push(pos);
            list_time.push(time);
            let raw = graph.parents(pos);
            let follow = if options.first_parent {
                raw.len().min(1)
            } else {
                raw.len()
            };
            edges_charged = edges_charged.saturating_add(follow);
            if edges_charged > self.limits.max_parent_links {
                return Err(Error::GraphLimit {
                    resource: "parent links",
                    limit: self.limits.max_parent_links,
                });
            }
            for &parent in &raw[..follow] {
                if !is_excluded(parent) && seen.insert(parent) {
                    queue.push((graph.time(parent), Reverse(serial), parent));
                    serial += 1;
                }
            }
        }
        let total = list_pos.len();
        if total == 0 {
            return Ok(Some(RevList::default()));
        }

        // Build intra-list CSR parent edges and indegrees strictly in `u32` space.
        let order_first_parent = options.orders_first_parents(true);
        let mut pos_to_idx = HashMap::<u32, usize>::with_capacity(total);
        for (i, &pos) in list_pos.iter().enumerate() {
            pos_to_idx.insert(pos, i);
        }
        let mut indegree = vec![0usize; total];
        let mut offsets = Vec::with_capacity(total + 1);
        offsets.push(0);
        let mut parents = Vec::with_capacity(total);
        for &pos in &list_pos {
            let raw = graph.parents(pos);
            let take = if order_first_parent {
                raw.len().min(1)
            } else {
                raw.len()
            };
            for &p in &raw[..take] {
                if let Some(&idx) = pos_to_idx.get(&p) {
                    indegree[idx] += 1;
                    parents.push(idx);
                }
            }
            offsets.push(parents.len());
        }

        // For unbounded `--boundary` + `--author-date-order`, pre-collect all
        // boundary positions now so we read ALL author timestamps (shown +
        // boundary) in ONE parallel pass instead of spawning workers twice.
        let unbounded_boundary =
            options.boundary && options.skip == 0 && options.max_count.is_none();
        let shown_ids: Vec<ObjectId> = list_pos
            .iter()
            .map(|&pos| ObjectId::from(graph.id(pos)))
            .collect();

        let (mut author_all, pre_boundary_pos): (Option<Vec<i64>>, Option<Vec<u32>>) =
            if options.order == Order::AuthorDate {
                if unbounded_boundary {
                    // Temporarily collect boundary set (exact ordering uses
                    // post-sort shown order below, so we map by position).
                    let mut b_seen = seen.clone();
                    let mut b_pos = Vec::new();
                    for &pos in &list_pos {
                        for &p in graph.parents(pos).iter() {
                            if b_seen.insert(p) {
                                b_pos.push(p);
                            }
                        }
                    }
                    let mut combined = Vec::with_capacity(total + b_pos.len());
                    combined.extend_from_slice(&shown_ids);
                    combined.extend(b_pos.iter().map(|&p| ObjectId::from(graph.id(p))));
                    let vals = self.batch_author_times_vec(&combined)?;
                    (Some(vals), Some(b_pos))
                } else {
                    (Some(self.batch_author_times_vec(&shown_ids)?), None)
                }
            } else {
                (None, None)
            };

        // Kahn sort on `0..total`.
        let mut order_idx = Vec::with_capacity(total);
        match options.order {
            Order::Default | Order::Topo => {
                let mut stack: Vec<usize> = (0..total).filter(|&i| indegree[i] == 0).collect();
                stack.reverse();
                while let Some(i) = stack.pop() {
                    order_idx.push(i);
                    for &p in &parents[offsets[i]..offsets[i + 1]] {
                        indegree[p] -= 1;
                        if indegree[p] == 0 {
                            stack.push(p);
                        }
                    }
                }
            }
            Order::Date | Order::AuthorDate => {
                let times: &[i64] = match &author_all {
                    Some(vals) => &vals[..total],
                    None => &list_time,
                };
                let mut serial = 0usize;
                let mut ready = BinaryHeap::new();
                for i in (0..total).filter(|&i| indegree[i] == 0) {
                    ready.push((times[i], Reverse(serial), i));
                    serial += 1;
                }
                while let Some((_, _, i)) = ready.pop() {
                    order_idx.push(i);
                    for &p in &parents[offsets[i]..offsets[i + 1]] {
                        indegree[p] -= 1;
                        if indegree[p] == 0 {
                            ready.push((times[p], Reverse(serial), p));
                            serial += 1;
                        }
                    }
                }
            }
        }
        if order_idx.len() != total {
            return Err(Error::GraphCycle);
        }

        // Apply skip / max_count in forward order.
        let skip = options.skip.min(order_idx.len());
        let limit = options.max_count.unwrap_or(usize::MAX);
        let kept_idx = &order_idx[skip..order_idx.len().min(skip.saturating_add(limit))];

        // Compute ordered boundary commits directly in `u32` space.
        let mut boundary_ids = Vec::new();
        let mut boundary_pos_out = Vec::new();
        if options.boundary && !kept_idx.is_empty() {
            let mut b_seen = BitSet::with_bits(graph.len());
            for &i in kept_idx {
                b_seen.insert(list_pos[i]);
            }
            let mut pending = Vec::new();
            for &i in kept_idx {
                for &p in graph.parents(list_pos[i]).iter() {
                    if b_seen.insert(p) {
                        pending.push(p);
                    }
                }
            }
            if !pending.is_empty() {
                let b_total = pending.len();
                let mut b_index = HashMap::<u32, usize>::with_capacity(b_total);
                for (bi, &pos) in pending.iter().enumerate() {
                    b_index.insert(pos, bi);
                }
                let mut b_children = vec![0usize; b_total];
                let mut b_offsets = Vec::with_capacity(b_total + 1);
                b_offsets.push(0);
                let mut b_edges = Vec::new();
                for &pos in &pending {
                    for &p in graph.parents(pos).iter() {
                        if let Some(&pidx) = b_index.get(&p) {
                            b_children[pidx] += 1;
                            b_edges.push(pidx);
                        }
                    }
                    b_offsets.push(b_edges.len());
                }
                let b_times: Option<Vec<i64>> = match options.order {
                    Order::Default | Order::Topo => None,
                    Order::Date => Some(pending.iter().map(|&p| graph.time(p)).collect()),
                    Order::AuthorDate => {
                        if let (Some(all_vals), Some(pre_pos)) =
                            (author_all.take(), pre_boundary_pos)
                        {
                            let mut by_pos = HashMap::<u32, i64>::with_capacity(pre_pos.len());
                            for (&p, &ts) in pre_pos.iter().zip(&all_vals[total..]) {
                                by_pos.insert(p, ts);
                            }
                            let mut ts = Vec::with_capacity(b_total);
                            for &p in &pending {
                                if let Some(&v) = by_pos.get(&p) {
                                    ts.push(v);
                                } else {
                                    ts.push(self.author_time(ObjectId::from(graph.id(p)))?);
                                }
                            }
                            Some(ts)
                        } else {
                            let ids: Vec<ObjectId> = pending
                                .iter()
                                .map(|&p| ObjectId::from(graph.id(p)))
                                .collect();
                            Some(self.batch_author_times_vec(&ids)?)
                        }
                    }
                };
                boundary_pos_out.reserve(b_total);
                boundary_ids.reserve(b_total);
                match b_times {
                    None => {
                        let mut stack: Vec<usize> =
                            (0..b_total).filter(|&i| b_children[i] == 0).collect();
                        while let Some(bi) = stack.pop() {
                            let pos = pending[bi];
                            boundary_pos_out.push(pos);
                            boundary_ids.push(ObjectId::from(graph.id(pos)));
                            for &pidx in &b_edges[b_offsets[bi]..b_offsets[bi + 1]] {
                                b_children[pidx] -= 1;
                                if b_children[pidx] == 0 {
                                    stack.push(pidx);
                                }
                            }
                        }
                    }
                    Some(ts) => {
                        let mut serial = 0usize;
                        let mut ready = BinaryHeap::new();
                        for bi in (0..b_total).rev() {
                            if b_children[bi] == 0 {
                                ready.push((ts[bi], Reverse(serial), bi));
                                serial += 1;
                            }
                        }
                        while let Some((_, _, bi)) = ready.pop() {
                            let pos = pending[bi];
                            boundary_pos_out.push(pos);
                            boundary_ids.push(ObjectId::from(graph.id(pos)));
                            for &pidx in &b_edges[b_offsets[bi]..b_offsets[bi + 1]] {
                                b_children[pidx] -= 1;
                                if b_children[pidx] == 0 {
                                    ready.push((ts[pidx], Reverse(serial), pidx));
                                    serial += 1;
                                }
                            }
                        }
                    }
                }
                if boundary_ids.len() != b_total {
                    return Err(Error::GraphCycle);
                }
            }
        }

        // ADR-0002: for non-AuthorDate paths, verify local ODB coverage of
        // emitted rows (AuthorDate already authenticated every commit via ODB).
        if options.order != Order::AuthorDate {
            let mut covered_pos = Vec::with_capacity(kept_idx.len() + boundary_pos_out.len());
            covered_pos.extend(kept_idx.iter().map(|&i| list_pos[i]));
            covered_pos.extend_from_slice(&boundary_pos_out);
            if !graph.covered(db, &covered_pos)? {
                return Ok(None);
            }
        }

        let mut commits: Vec<ListedCommit> = kept_idx
            .iter()
            .map(|&i| ListedCommit {
                time: list_time[i],
                id: shown_ids[i],
                side: Side::Right,
                equivalent: false,
            })
            .collect();
        if options.reverse {
            commits.reverse();
        }
        Ok(Some(RevList {
            commits,
            boundary: boundary_ids,
            ..Default::default()
        }))
    }

    /// Reorder a candidate list so no parent precedes a child. Edges count
    /// only between listed commits. Topological order follows one line of
    /// history at a time; date orders pick the newest available commit.
    fn sort_order(
        &mut self,
        list: Vec<ListedCommit>,
        order: Order,
        first_parent: bool,
    ) -> Result<Vec<ListedCommit>, Error> {
        let output = self.ordered_rows(&list, order, first_parent)?.order;
        let mut slots: Vec<Option<ListedCommit>> = list.into_iter().map(Some).collect();
        Ok(output
            .into_iter()
            .filter_map(|index| slots[index].take())
            .collect())
    }

    fn ordered_rows(
        &mut self,
        list: &[ListedCommit],
        order: Order,
        first_parent: bool,
    ) -> Result<OrderedRows, Error> {
        self.ordered_rows_with_decisions(list, order, first_parent, None)
    }

    fn ordered_rows_with_decisions(
        &mut self,
        list: &[ListedCommit],
        order: Order,
        first_parent: bool,
        decisions: Option<&crate::inspection::IdMap<history_simplify::Decision>>,
    ) -> Result<OrderedRows, Error> {
        let position: HashMap<ObjectId, usize> = list
            .iter()
            .enumerate()
            .map(|(index, entry)| (entry.id, index))
            .collect();
        let mut offsets = vec![0];
        let mut parents = Vec::with_capacity(list.len());
        let mut indegree = vec![0usize; list.len()];
        if let Some(decisions) = decisions {
            enum Resolved {
                None,
                One(usize),
                Many(Vec<usize>),
            }
            let mut resolved = crate::inspection::IdMap::<Resolved>::default();
            let resolve_hidden = |start: ObjectId,
                                  resolved: &mut crate::inspection::IdMap<Resolved>|
             -> Result<(), Error> {
                if resolved.contains_key(&start)
                    || position.contains_key(&start)
                    || !decisions.contains_key(&start)
                {
                    return Ok(());
                }
                // Fast iterative path-compression for single-parent hidden chains
                // (always applies under default history simplification).
                let mut cur = start;
                let mut chain = Vec::new();
                let mut found_single = None;
                let mut split_at = None;
                while let Some(step) = decisions.get(&cur) {
                    if let Some(&idx) = position.get(&cur) {
                        found_single = Some(Resolved::One(idx));
                        break;
                    }
                    if let Some(existing) = resolved.get(&cur) {
                        found_single = Some(match existing {
                            Resolved::None => Resolved::None,
                            Resolved::One(idx) => Resolved::One(*idx),
                            Resolved::Many(list) => Resolved::Many(list.clone()),
                        });
                        break;
                    }
                    if step.parents.is_empty() {
                        chain.push(cur);
                        found_single = Some(Resolved::None);
                        break;
                    }
                    if step.parents.len() == 1 {
                        chain.push(cur);
                        cur = step.parents[0];
                        continue;
                    }
                    split_at = Some(cur);
                    break;
                }
                if let Some(split) = split_at {
                    let mut stack = vec![(split, false)];
                    let mut active = HashSet::new();
                    while let Some((id, done)) = stack.pop() {
                        if resolved.contains_key(&id) || position.contains_key(&id) {
                            continue;
                        }
                        let Some(step) = decisions.get(&id) else {
                            continue;
                        };
                        if !done {
                            if !active.insert(id) {
                                return Err(Error::GraphCycle);
                            }
                            stack.push((id, true));
                            for &p in &step.parents {
                                if !position.contains_key(&p)
                                    && decisions.contains_key(&p)
                                    && !resolved.contains_key(&p)
                                {
                                    stack.push((p, false));
                                }
                            }
                            continue;
                        }
                        active.remove(&id);
                        let mut targets = Vec::new();
                        for &p in &step.parents {
                            if let Some(&idx) = position.get(&p) {
                                if !targets.contains(&idx) {
                                    targets.push(idx);
                                }
                            } else if let Some(res) = resolved.get(&p) {
                                match res {
                                    Resolved::None => {}
                                    Resolved::One(idx) => {
                                        if !targets.contains(idx) {
                                            targets.push(*idx);
                                        }
                                    }
                                    Resolved::Many(list) => {
                                        for &idx in list {
                                            if !targets.contains(&idx) {
                                                targets.push(idx);
                                            }
                                        }
                                    }
                                }
                            }
                        }
                        let value = match targets.as_slice() {
                            [] => Resolved::None,
                            [only] => Resolved::One(*only),
                            _ => Resolved::Many(targets),
                        };
                        resolved.insert(id, value);
                    }
                    let tail = match resolved.get(&split) {
                        Some(Resolved::One(idx)) => Resolved::One(*idx),
                        Some(Resolved::Many(list)) => Resolved::Many(list.clone()),
                        _ => Resolved::None,
                    };
                    for id in chain {
                        let copy = match &tail {
                            Resolved::None => Resolved::None,
                            Resolved::One(idx) => Resolved::One(*idx),
                            Resolved::Many(list) => Resolved::Many(list.clone()),
                        };
                        resolved.insert(id, copy);
                    }
                } else {
                    let tail = found_single.unwrap_or(Resolved::None);
                    for id in chain {
                        let copy = match &tail {
                            Resolved::None => Resolved::None,
                            Resolved::One(idx) => Resolved::One(*idx),
                            Resolved::Many(list) => Resolved::Many(list.clone()),
                        };
                        resolved.insert(id, copy);
                    }
                }
                Ok(())
            };
            let mut row_parents = Vec::new();
            for entry in list {
                row_parents.clear();
                if let Some(step) = decisions.get(&entry.id) {
                    let step_parents = if first_parent {
                        &step.parents[..step.parents.len().min(1)]
                    } else {
                        step.parents.as_slice()
                    };
                    for &p in step_parents {
                        if let Some(&idx) = position.get(&p) {
                            if !row_parents.contains(&idx) {
                                row_parents.push(idx);
                            }
                        } else if decisions.contains_key(&p) {
                            resolve_hidden(p, &mut resolved)?;
                            match resolved.get(&p) {
                                Some(Resolved::One(idx)) => {
                                    if !row_parents.contains(idx) {
                                        row_parents.push(*idx);
                                    }
                                }
                                Some(Resolved::Many(many)) => {
                                    for &idx in many {
                                        if !row_parents.contains(&idx) {
                                            row_parents.push(idx);
                                        }
                                    }
                                }
                                _ => {}
                            }
                        }
                    }
                }
                for &idx in &row_parents {
                    indegree[idx] += 1;
                    parents.push(idx);
                }
                offsets.push(parents.len());
            }
        } else if self.graph.len() > 0 {
            // Fast path when commits are indexed in `WalkGraph`: map each
            // entry once to its `u32` graph position and look up parent edges
            // in `u32` space without `graph.id(p)` OIDL reads or OID hashing.
            let mut pos_of: Vec<Option<u32>> = Vec::with_capacity(list.len());
            let mut pos_to_idx: HashMap<u32, usize> = HashMap::with_capacity(list.len());
            let mut all_indexed = true;
            for (index, entry) in list.iter().enumerate() {
                if let Some(pos) = self.graph.position(entry.id.oid()) {
                    pos_of.push(Some(pos));
                    pos_to_idx.insert(pos, index);
                } else {
                    pos_of.push(None);
                    all_indexed = false;
                }
            }
            if all_indexed {
                for pos in pos_of.into_iter().flatten() {
                    let raw = self.graph.parents(pos);
                    let take = if first_parent {
                        raw.len().min(1)
                    } else {
                        raw.len()
                    };
                    for &p in &raw[..take] {
                        if let Some(&index) = pos_to_idx.get(&p) {
                            indegree[index] += 1;
                            parents.push(index);
                        }
                    }
                    offsets.push(parents.len());
                }
            } else {
                for entry in list {
                    for parent in self.parents_of(entry.id, first_parent)? {
                        if let Some(&index) = position.get(&parent) {
                            indegree[index] += 1;
                            parents.push(index);
                        }
                    }
                    offsets.push(parents.len());
                }
            }
        } else {
            for entry in list {
                for parent in self.parents_of(entry.id, first_parent)? {
                    if let Some(&index) = position.get(&parent) {
                        indegree[index] += 1;
                        parents.push(index);
                    }
                }
                offsets.push(parents.len());
            }
        }
        let mut output = Vec::with_capacity(list.len());
        match order {
            Order::Default | Order::Topo => {
                let mut stack: Vec<usize> = (0..list.len()).filter(|&i| indegree[i] == 0).collect();
                stack.reverse();
                while let Some(index) = stack.pop() {
                    output.push(index);
                    for &parent in &parents[offsets[index]..offsets[index + 1]] {
                        indegree[parent] -= 1;
                        if indegree[parent] == 0 {
                            stack.push(parent);
                        }
                    }
                }
            }
            Order::Date | Order::AuthorDate => {
                let times: Vec<i64> = if order == Order::Date {
                    list.iter().map(|entry| entry.time).collect()
                } else if self.missing == MissingAction::Error {
                    let ids: Vec<ObjectId> = list.iter().map(|e| e.id).collect();
                    self.batch_author_times_vec(&ids)?
                } else {
                    let mut out = Vec::with_capacity(list.len());
                    for entry in list {
                        out.push(self.author_time(entry.id)?);
                    }
                    out
                };
                let mut serial = 0usize;
                let mut queue = BinaryHeap::new();
                for index in (0..list.len()).filter(|&i| indegree[i] == 0) {
                    queue.push((times[index], Reverse(serial), index));
                    serial += 1;
                }
                while let Some((_, _, index)) = queue.pop() {
                    output.push(index);
                    for &parent in &parents[offsets[index]..offsets[index + 1]] {
                        indegree[parent] -= 1;
                        if indegree[parent] == 0 {
                            queue.push((times[parent], Reverse(serial), parent));
                            serial += 1;
                        }
                    }
                }
            }
        }
        if output.len() != list.len() {
            return Err(Error::GraphCycle);
        }
        Ok(OrderedRows {
            order: output,
            offsets,
            parents,
        })
    }

    fn bisect(
        &mut self,
        commits: &mut Vec<ListedCommit>,
        mode: BisectMode,
        first_parent: bool,
        decisions: Option<&crate::inspection::IdMap<history_simplify::Decision>>,
    ) -> Result<Option<BisectResult>, Error> {
        let total = commits.len();
        if total == 0 {
            return Ok(None);
        }
        let rows =
            self.ordered_rows_with_decisions(commits, Order::Date, first_parent, decisions)?;
        Self::finish_bisect(commits, rows, mode, None)
    }

    fn bisect_with_pos_edges(
        &mut self,
        commits: &mut Vec<ListedCommit>,
        shown_pos: &[u32],
        pos_edges: &HashMap<u32, Vec<u32>>,
        mode: BisectMode,
        first_parent: bool,
        defer_midpoint_ids: bool,
    ) -> Result<Option<BisectResult>, Error> {
        let total = commits.len();
        if total == 0 {
            return Ok(None);
        }
        let mut position = HashMap::<u32, usize>::with_capacity(total);
        for (idx, &pos) in shown_pos.iter().enumerate() {
            position.insert(pos, idx);
        }
        enum Resolved {
            None,
            One(usize),
            Many(Vec<usize>),
        }
        let mut resolved = HashMap::<u32, Resolved>::new();
        let resolve_hidden =
            |start: u32, resolved: &mut HashMap<u32, Resolved>| -> Result<(), Error> {
                if resolved.contains_key(&start)
                    || position.contains_key(&start)
                    || !pos_edges.contains_key(&start)
                {
                    return Ok(());
                }
                let mut cur = start;
                let mut chain = Vec::new();
                let mut found_single = None;
                let mut split_at = None;
                while let Some(step_parents) = pos_edges.get(&cur) {
                    if let Some(&idx) = position.get(&cur) {
                        found_single = Some(Resolved::One(idx));
                        break;
                    }
                    if let Some(existing) = resolved.get(&cur) {
                        found_single = Some(match existing {
                            Resolved::None => Resolved::None,
                            Resolved::One(idx) => Resolved::One(*idx),
                            Resolved::Many(list) => Resolved::Many(list.clone()),
                        });
                        break;
                    }
                    if step_parents.is_empty() {
                        chain.push(cur);
                        found_single = Some(Resolved::None);
                        break;
                    }
                    if step_parents.len() == 1 {
                        chain.push(cur);
                        cur = step_parents[0];
                        continue;
                    }
                    split_at = Some(cur);
                    break;
                }
                if let Some(split) = split_at {
                    let mut stack = vec![(split, false)];
                    let mut active = HashSet::new();
                    while let Some((pos, done)) = stack.pop() {
                        if resolved.contains_key(&pos) || position.contains_key(&pos) {
                            continue;
                        }
                        let Some(step_parents) = pos_edges.get(&pos) else {
                            continue;
                        };
                        if !done {
                            if !active.insert(pos) {
                                return Err(Error::GraphCycle);
                            }
                            stack.push((pos, true));
                            for &p in step_parents {
                                if !position.contains_key(&p)
                                    && pos_edges.contains_key(&p)
                                    && !resolved.contains_key(&p)
                                {
                                    stack.push((p, false));
                                }
                            }
                            continue;
                        }
                        active.remove(&pos);
                        let mut targets = Vec::new();
                        for &p in step_parents {
                            if let Some(&idx) = position.get(&p) {
                                if !targets.contains(&idx) {
                                    targets.push(idx);
                                }
                            } else if let Some(res) = resolved.get(&p) {
                                match res {
                                    Resolved::None => {}
                                    Resolved::One(idx) => {
                                        if !targets.contains(idx) {
                                            targets.push(*idx);
                                        }
                                    }
                                    Resolved::Many(list) => {
                                        for &idx in list {
                                            if !targets.contains(&idx) {
                                                targets.push(idx);
                                            }
                                        }
                                    }
                                }
                            }
                        }
                        let val = match targets.as_slice() {
                            [] => Resolved::None,
                            [only] => Resolved::One(*only),
                            _ => Resolved::Many(targets),
                        };
                        resolved.insert(pos, val);
                    }
                    let tail = match resolved.get(&split) {
                        Some(Resolved::One(idx)) => Resolved::One(*idx),
                        Some(Resolved::Many(list)) => Resolved::Many(list.clone()),
                        _ => Resolved::None,
                    };
                    for pos in chain {
                        let copy = match &tail {
                            Resolved::None => Resolved::None,
                            Resolved::One(idx) => Resolved::One(*idx),
                            Resolved::Many(list) => Resolved::Many(list.clone()),
                        };
                        resolved.insert(pos, copy);
                    }
                } else {
                    let tail = found_single.unwrap_or(Resolved::None);
                    for pos in chain {
                        let copy = match &tail {
                            Resolved::None => Resolved::None,
                            Resolved::One(idx) => Resolved::One(*idx),
                            Resolved::Many(list) => Resolved::Many(list.clone()),
                        };
                        resolved.insert(pos, copy);
                    }
                }
                Ok(())
            };
        let mut offsets = vec![0];
        let mut parents = Vec::with_capacity(total);
        let mut indegree = vec![0usize; total];
        let mut row_parents = Vec::new();
        for &pos in shown_pos {
            row_parents.clear();
            if let Some(step_parents) = pos_edges.get(&pos) {
                let slice = if first_parent {
                    &step_parents[..step_parents.len().min(1)]
                } else {
                    step_parents.as_slice()
                };
                for &p in slice {
                    if let Some(&idx) = position.get(&p) {
                        if !row_parents.contains(&idx) {
                            row_parents.push(idx);
                        }
                    } else if pos_edges.contains_key(&p) {
                        resolve_hidden(p, &mut resolved)?;
                        match resolved.get(&p) {
                            Some(Resolved::One(idx)) => {
                                if !row_parents.contains(idx) {
                                    row_parents.push(*idx);
                                }
                            }
                            Some(Resolved::Many(many)) => {
                                for &idx in many {
                                    if !row_parents.contains(&idx) {
                                        row_parents.push(idx);
                                    }
                                }
                            }
                            _ => {}
                        }
                    }
                }
            }
            for &idx in &row_parents {
                indegree[idx] += 1;
                parents.push(idx);
            }
            offsets.push(parents.len());
        }
        let mut output = Vec::with_capacity(total);
        let mut serial = 0usize;
        let mut queue = BinaryHeap::new();
        for index in (0..total).filter(|&i| indegree[i] == 0) {
            queue.push((commits[index].time, Reverse(serial), index));
            serial += 1;
        }
        while let Some((_, _, index)) = queue.pop() {
            output.push(index);
            for &parent in &parents[offsets[index]..offsets[index + 1]] {
                indegree[parent] -= 1;
                if indegree[parent] == 0 {
                    queue.push((commits[parent].time, Reverse(serial), parent));
                    serial += 1;
                }
            }
        }
        if output.len() != total {
            return Err(Error::GraphCycle);
        }
        Self::finish_bisect(
            commits,
            OrderedRows {
                order: output,
                offsets,
                parents,
            },
            mode,
            defer_midpoint_ids.then_some((&self.graph, shown_pos)),
        )
    }

    fn finish_bisect(
        commits: &mut Vec<ListedCommit>,
        rows: OrderedRows,
        mode: BisectMode,
        deferred_ids: Option<(&WalkGraph, &[u32])>,
    ) -> Result<Option<BisectResult>, Error> {
        let total = commits.len();
        let mut children = vec![0usize; total];
        for &parent in &rows.parents {
            children[parent] += 1;
        }
        let mut distances = HashMap::with_capacity(if deferred_ids.is_some() { 1 } else { total });
        let mut live = HashMap::<usize, BisectReach>::new();
        let mut budget = 64_000_000usize;
        struct BestBisect {
            key: (usize, usize),
            row: usize,
            id: ObjectId,
            weight: usize,
            distance: usize,
        }
        let mut best: Option<BestBisect> = None;
        for (number, &row) in rows.order.iter().rev().enumerate() {
            let id = commits[row].id;
            let parents = &rows.parents[rows.offsets[row]..rows.offsets[row + 1]];
            let mut reach = BisectReach::default();
            for (i, &parent) in parents.iter().enumerate() {
                children[parent] -= 1;
                // Transfer the first parent's storage to its last child.
                // Only forks copy runs. Drop other parents at their last use.
                if i == 0 && children[parent] == 0 {
                    reach = live.remove(&parent).ok_or(Error::GraphCycle)?;
                } else {
                    let inherited = live.get(&parent).ok_or(Error::GraphCycle)?;
                    if i == 0 {
                        BisectReach::charge(&mut budget, inherited.runs.len())?;
                        reach = inherited.clone();
                    } else {
                        reach.union(inherited, &mut budget)?;
                    }
                    if children[parent] == 0 {
                        live.remove(&parent);
                    }
                }
            }
            reach.append(number, number + 1);
            let weight = reach.weight;
            if children[row] != 0 {
                live.insert(row, reach);
            }
            let distance = weight.min(total - weight);
            if deferred_ids.is_none() {
                distances.insert(id, distance);
            }
            // Prefer a halving merge, then a halving non-root. Equal
            // candidates retain the reverse traversal order.
            let priority = if (2 * weight).abs_diff(total) <= 1 {
                parents.len().min(2)
            } else {
                0
            };
            let key = (priority, distance);
            let better = best.as_ref().is_none_or(|old| match mode {
                BisectMode::Midpoint => key > old.key,
                BisectMode::All => (distance, Reverse(id)) > (old.key.1, Reverse(old.id)),
            });
            if better {
                best = Some(BestBisect {
                    key,
                    row,
                    id,
                    weight,
                    distance,
                });
            }
        }
        let BestBisect {
            row: winner_row,
            mut id,
            weight: reachable,
            distance: winner_distance,
            ..
        } = best.ok_or(Error::GraphCycle)?;
        if let Some((graph, shown_pos)) = deferred_ids {
            id = ObjectId::from(graph.id(shown_pos[winner_row]));
            distances.insert(id, winner_distance);
            let winner = ListedCommit {
                id,
                ..commits[winner_row]
            };
            commits.clear();
            commits.push(winner);
        } else {
            match mode {
                BisectMode::Midpoint => {
                    commits.retain(|entry| entry.id == id);
                }
                BisectMode::All => {
                    commits.sort_unstable_by_key(|entry| (Reverse(distances[&entry.id]), entry.id))
                }
            }
        }
        let revision = commits[0].id;
        let power = total.ilog2() as usize;
        // Git rounds up at four thirds of the lower power of two.
        let steps = if total * 3 > (4 << power) {
            power
        } else {
            power.saturating_sub(1)
        };
        Ok(Some(BisectResult {
            revision,
            total,
            reachable,
            steps,
            distances,
            decorations: HashMap::new(),
        }))
    }

    /// Whether an object is present without consulting a promisor remote.
    fn present(&mut self, id: ObjectId) -> Result<bool, Error> {
        self.objects.contains_local(id)
    }

    /// Mark uninteresting object IDs directly from authenticated trees.
    /// A blob copied from an unchanged directory must still be suppressed
    /// elsewhere, so membership is global, not relative to a pathname.
    /// No blob contents, paths or discarded listing rows are needed.
    fn mark_boundary(
        &mut self,
        mut pending: Vec<ObjectId>,
        seen: &mut HashSet<ObjectId>,
        blobs: bool,
    ) -> Result<(), Error> {
        while let Some(tree) = pending.pop() {
            if !seen.insert(tree) {
                continue;
            }
            let (kind, data) = self.objects.read(tree)?;
            if kind != ObjectKind::Tree {
                return Err(Error::UnexpectedKind {
                    expected: ObjectKind::Tree,
                    actual: kind,
                });
            }
            for entry in decode_tree(&data, self.hash)? {
                if seen.len() > self.limits.max_parent_links {
                    return Err(Error::GraphLimit {
                        resource: "reachable objects",
                        limit: self.limits.max_parent_links,
                    });
                }
                match entry.mode {
                    TreeMode::Gitlink => {}
                    TreeMode::Tree => pending.push(entry.oid.into()),
                    TreeMode::File | TreeMode::Executable | TreeMode::Symlink => {
                        if blobs {
                            seen.insert(entry.oid.into());
                        }
                    }
                }
            }
        }
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    fn list_objects(
        &mut self,
        pending: Vec<(ListedObject, bool)>,
        seen: &mut HashSet<ObjectId>,
        filter: Option<&CompiledFilter>,
        paths: &crate::pathspec::Pathspecs<'_>,
        options: &RevListOptions,
        absent: &mut Vec<ObjectId>,
        mut omitted_out: Option<&mut Vec<ObjectId>>,
        mut batch: Option<&mut dyn FnMut(ObjectId) -> Result<(), Error>>,
    ) -> Result<Vec<ListedObject>, Error> {
        let mut result = Vec::new();
        let mut depths = HashMap::<ObjectId, u64>::new();
        let mut omitted_trees = HashSet::<ObjectId>::new();
        let mut oversized = HashSet::new();
        let mut stack = Vec::new();
        let max_depth = filter.and_then(|filter| filter.max_depth);
        let blob_limit = filter.and_then(|filter| filter.blob_limit);
        let sparse = filter
            .map(|filter| {
                filter
                    .sparse
                    .iter()
                    .map(|rules| rules.matcher())
                    .collect::<Result<Vec<_>, _>>()
            })
            .transpose()?
            .unwrap_or_default();
        let missing = options.missing;
        // Tree rows supply both path and ID. For a bounded listing the
        // presence check is enough even if paths will be printed.
        let check_blobs = (options.object_ids_only
            || options.read_grafts && (options.max_count.is_some() || batch.is_some()))
            && !options.disk_usage
            && filter.is_none()
            && paths.is_empty()
            && missing == MissingAction::Error;
        let batch_blobs = check_blobs && batch.is_some() && !self.objects.has_replacements();
        for (root, provided) in pending {
            stack.push((root, 0u64, provided && !options.filter_provided_objects));
            while let Some((mut item, depth, explicit)) = stack.pop() {
                if options.unpacked && self.omitted.contains(&item.id) {
                    continue;
                }
                // With no filter or missing-object reporting, a leaf's
                // first visit is final. Claim it with a single table probe.
                let leaf = batch
                    .as_mut()
                    .filter(|_| batch_blobs && item.kind == ObjectKind::Blob && !explicit);
                let revisit = if leaf.is_some() {
                    !seen.insert(item.id)
                } else {
                    seen.contains(&item.id)
                };
                if revisit {
                    // Only a tree reached nearer the root is expanded again.
                    match (max_depth, depths.get(&item.id)) {
                        (Some(_), Some(&old)) if depth < old => {}
                        _ => continue,
                    }
                }
                if seen.len() > self.limits.max_parent_links {
                    return Err(Error::GraphLimit {
                        resource: "reachable objects",
                        limit: self.limits.max_parent_links,
                    });
                }
                if let Some(check) = leaf {
                    check(item.id)?;
                    if options
                        .object_type
                        .is_none_or(|kind| kind == ObjectKind::Blob)
                    {
                        result.push(item);
                    }
                    continue;
                }
                if missing != MissingAction::Error && !self.present(item.id)? {
                    if seen.insert(item.id) && missing != MissingAction::AllowAny {
                        absent.push(item.id);
                        self.missing_info.insert(item.id, (item.kind, item.name));
                    }
                    continue;
                }
                if item.kind == ObjectKind::Blob
                    && !explicit
                    && let Some(limit) = blob_limit
                    && (oversized.contains(&item.id) || self.objects.header(item.id)?.1 >= limit)
                {
                    // Unlike sparse selection, this exclusion is independent
                    // of path. Authenticate the compressed interval once even
                    // though no emitted row will go through the size pass.
                    if !oversized.insert(item.id) {
                        continue;
                    }
                    if self.objects.has_replacements()
                        || !self.objects.positional_record(item.id)?
                    {
                        // Loose lengths and ordinary index offsets cannot
                        // verify an object. Decode it through the normal reader.
                        crate::store::count_work(|work| work.rev_list_blob_reads += 1);
                        self.objects.read(item.id)?;
                    } else {
                        self.objects
                            .disk_size(item.id)?
                            .ok_or(Error::MissingObject(item.id))?;
                    }
                    if let Some(out) = omitted_out.as_deref_mut() {
                        out.push(item.id);
                    }
                    continue;
                }
                let (kind, data) = if check_blobs
                    && item.kind == ObjectKind::Blob
                    && !explicit
                    && !self.objects.has_replacements()
                    && self.objects.contains_local(item.id)?
                {
                    // Missing (including promised) blobs still go through
                    // the normal reader. A file entry has no outgoing edges.
                    (ObjectKind::Blob, Vec::new())
                } else if options.disk_usage
                    && sparse.is_empty()
                    && options
                        .object_type
                        .is_none_or(|kind| kind == ObjectKind::Blob)
                    && !self.objects.has_replacements()
                    && item.kind == ObjectKind::Blob
                    && !explicit
                    && self.objects.positional_record(item.id)?
                {
                    (ObjectKind::Blob, Vec::new())
                } else {
                    crate::store::count_work(|work| match item.kind {
                        ObjectKind::Tree => work.rev_list_tree_reads += 1,
                        ObjectKind::Blob => work.rev_list_blob_reads += 1,
                        ObjectKind::Commit | ObjectKind::Tag => {}
                    });
                    self.objects.read(item.id)?
                };
                // A file entry is a leaf even if its ID happens to identify
                // a tree. Only traversed edges require decoding as that kind.
                if kind != item.kind && item.kind != ObjectKind::Blob {
                    return Err(Error::UnexpectedKind {
                        expected: item.kind,
                        actual: kind,
                    });
                }
                let kind = item.kind;
                let omit_by_type = !explicit && options.object_type.is_some_and(|k| k != kind);
                let mut omit_by_filter = false;
                match kind {
                    ObjectKind::Commit => {
                        return Err(store_corrupt("unexpected commit in object traversal"));
                    }
                    ObjectKind::Tag => {
                        let id = object_link(&data, b"object ", self.hash)?;
                        item.name = data
                            .split(|&byte| byte == b'\n')
                            .take_while(|line| !line.is_empty())
                            .find_map(|line| line.strip_prefix(b"tag "))
                            .ok_or_else(|| store_corrupt("Missing tag name"))?
                            .to_vec();
                        let target = if missing != MissingAction::Error && !self.present(id)? {
                            None
                        } else {
                            Some(self.objects.read(id)?.0)
                        };
                        let expected = match data.split(|&b| b == b'\n').nth(1) {
                            Some(b"type blob") => ObjectKind::Blob,
                            Some(b"type tree") => ObjectKind::Tree,
                            Some(b"type commit") => ObjectKind::Commit,
                            Some(b"type tag") => ObjectKind::Tag,
                            _ => return Err(store_corrupt("invalid tag target type")),
                        };
                        if let Some(actual) = target
                            && actual != expected
                        {
                            return Err(Error::UnexpectedKind { expected, actual });
                        }
                        if target != Some(ObjectKind::Commit) {
                            stack.push((
                                ListedObject {
                                    kind: expected,
                                    id,
                                    name: Vec::new(),
                                },
                                depth,
                                explicit,
                            ));
                        }
                    }
                    ObjectKind::Tree => {
                        let depth_omitted =
                            max_depth.is_some_and(|limit| depth >= limit) && !explicit;
                        if depth_omitted {
                            if let Some(out) = omitted_out.as_deref_mut() {
                                if !omitted_trees.insert(item.id) {
                                    continue;
                                }
                                out.push(item.id);
                                omit_by_filter = true;
                            } else {
                                continue;
                            }
                        } else if max_depth.is_some() {
                            depths.insert(item.id, depth);
                        }
                        for entry in decode_tree(&data, self.hash)?.into_iter().rev() {
                            let child_kind = match entry.mode {
                                TreeMode::Gitlink => continue,
                                TreeMode::Tree => ObjectKind::Tree,
                                TreeMode::File | TreeMode::Executable | TreeMode::Symlink => {
                                    ObjectKind::Blob
                                }
                            };
                            let child_depth = depth + 1;
                            let child_id: ObjectId = entry.oid.into();
                            if max_depth.is_none() && seen.contains(&child_id) {
                                continue;
                            }
                            let skip_by_depth = max_depth.is_some_and(|limit| child_depth >= limit);
                            let skip_by_blob_none =
                                blob_limit == Some(0) && entry.mode != TreeMode::Tree;
                            if skip_by_depth || skip_by_blob_none {
                                if let Some(out) = omitted_out.as_deref_mut() {
                                    if seen.contains(&child_id) {
                                        continue;
                                    }
                                    if child_kind == ObjectKind::Blob {
                                        out.push(child_id);
                                        continue;
                                    }
                                    // Descend omitted subtree so all nested trees and blobs are recorded.
                                } else {
                                    continue;
                                }
                            }
                            let mut name = Vec::new();
                            if !check_blobs || !options.object_ids_only {
                                name.reserve(item.name.len() + 1 + entry.name.len());
                                if !item.name.is_empty() {
                                    name.extend_from_slice(&item.name);
                                    name.push(b'/');
                                }
                                name.extend_from_slice(entry.name);
                            }
                            // Commit simplification selects revisions. The
                            // object walk must also prune unrelated siblings.
                            let selected = paths.is_empty()
                                || if child_kind == ObjectKind::Tree {
                                    paths.may_select_within(&name)
                                } else {
                                    paths.matches_in_tree(&name)?
                                };
                            if !selected {
                                continue;
                            }
                            stack.push((
                                ListedObject {
                                    kind: child_kind,
                                    id: child_id,
                                    name,
                                },
                                child_depth,
                                false,
                            ));
                        }
                        if depth_omitted {
                            continue;
                        }
                    }
                    ObjectKind::Blob => {
                        omit_by_filter |= !explicit
                            && (max_depth.is_some_and(|limit| depth >= limit)
                                || !sparse.is_empty() && {
                                    let mut selected = true;
                                    for rules in &sparse {
                                        if !rules.includes(&item.name)? {
                                            selected = false;
                                            break;
                                        }
                                    }
                                    !selected
                                });
                    }
                }
                let omit = omit_by_type || omit_by_filter;
                // A sparse filter can accept the same blob at another path.
                // Still mark traversed trees even when suppressing their IDs.
                if omit && kind == ObjectKind::Blob {
                    if omit_by_filter && let Some(out) = omitted_out.as_deref_mut() {
                        out.push(item.id);
                    }
                    continue;
                }
                if seen.insert(item.id) {
                    if omit {
                        if omit_by_filter && let Some(out) = omitted_out.as_deref_mut() {
                            out.push(item.id);
                        }
                    } else {
                        result.push(item);
                    }
                }
            }
            if options.in_commit_order && !provided {
                self.object_ends.push(result.len());
            }
        }
        Ok(result)
    }

    fn check_blob(&mut self, id: ObjectId) -> Result<(), Error> {
        if !self.objects.contains_local(id)? {
            crate::store::count_work(|w| w.rev_list_blob_reads += 1);
            self.objects.read(id)?;
        }
        Ok(())
    }
}

/// Probe packed leaves in sorted batches while DFS continues through the
/// next directories. Keep a single outstanding batch. Loose, alternate and
/// promised objects still use the walk's regular presence and retry rules.
fn packed_leaves(
    db: crate::store::odb::ObjectDatabase,
    mut ids: Vec<ObjectId>,
) -> Result<Vec<ObjectId>, Error> {
    use crate::store::odb::{BatchPackContext, ReadSession};
    let mut reader = ReadSession::new(db);
    let mut context = BatchPackContext::new();
    ids.sort_unstable();
    let keys: Vec<_> = ids.iter().map(|id| id.oid()).collect();
    let hits = reader.batch_lookup_packed(&mut context, &keys, false)?;
    Ok(ids
        .into_iter()
        .zip(hits)
        .filter_map(|(id, hit)| hit.is_none().then_some(id))
        .collect())
}

impl Repository {
    pub(crate) fn history_refs(
        &self,
        options: &RevListOptions,
    ) -> Result<Vec<(ObjectId, Vec<u8>)>, Error> {
        self.selected_refs(options, false)
    }

    // A positive commit set needs no second copy of a ref alias. Keep
    // names for object walks and history formatting, and never coalesce
    // explicit revision arguments or missing-object diagnostics here.
    fn selected_refs(
        &self,
        options: &RevListOptions,
        distinct: bool,
    ) -> Result<Vec<(ObjectId, Vec<u8>)>, Error> {
        let mut seen = crate::history_filter::IdSet::default();
        let mut refs = Vec::new();
        if options.has_ref_selectors() {
            let select = |name: &[u8]| {
                options.all
                    || options.branches && name.starts_with(b"refs/heads/")
                    || options.tags && name.starts_with(b"refs/tags/")
                    || options.remotes && name.starts_with(b"refs/remotes/")
            };
            for reference in self.inner.query_refs(select, true)? {
                let id = ObjectId::from(reference.oid);
                if distinct && !seen.insert(id) {
                    continue;
                }
                let mut name = reference.name;
                if name.starts_with(b"refs/tags/") {
                    name.drain(..b"refs/tags/".len());
                }
                refs.push((id, name));
            }
        }
        // A named ref is the source of an attached tip. Keep HEAD as the
        // source only when it contributes a distinct detached commit.
        if options.all
            && let Some(head) = self.inner.head_id()?
            && (!distinct || seen.insert(head.into()))
        {
            refs.push((head.into(), Vec::new()));
        }
        Ok(refs)
    }

    /// Count complete reachability using a bitmap when every selected root
    /// is represented. Without `options.objects` only commits are counted.
    /// Other queries retain the ordinary revision walk.
    pub fn bitmap_object_count(
        &self,
        revisions: &[&BStr],
        options: &RevListOptions,
    ) -> Result<Option<usize>, Error> {
        let query = crate::store::bitmap::Query::Count {
            commits_only: !options.objects,
        };
        Ok(match self.bitmap_query(revisions, options, query)? {
            Some(crate::store::bitmap::Answer::Count(count)) => Some(count),
            _ => None,
        })
    }

    /// List reachable objects from a bitmap: commits, trees, blobs and tags,
    /// each in bitmap order. `None` asks for the ordinary walk.
    pub fn bitmap_objects(
        &self,
        revisions: &[&BStr],
        options: &RevListOptions,
    ) -> Result<Option<Vec<(crate::ObjectKind, ObjectId)>>, Error> {
        if !options.objects || options.reverse {
            return Ok(None);
        }
        Ok(
            match self.bitmap_query(revisions, options, crate::store::bitmap::Query::List)? {
                Some(crate::store::bitmap::Answer::Objects(objects)) => Some(
                    objects
                        .into_iter()
                        .map(|(kind, id)| (kind.into(), id.into()))
                        .collect(),
                ),
                _ => None,
            },
        )
    }

    fn bitmap_query(
        &self,
        revisions: &[&BStr],
        options: &RevListOptions,
        query: crate::store::bitmap::Query,
    ) -> Result<Option<crate::store::bitmap::Answer>, Error> {
        if options.maximal_only
            || options.no_walk
            || options.exclude_first_parent_only
            || options.ignore_missing
            || options.unpacked
            || options.no_kept_objects
            || options.in_commit_order
            || !options.paths.is_empty()
            || options.rewrite_merges()
            || options.first_parent
            || options.merges
            || options.no_merges
            || options.skip != 0
            || options.max_count.is_some()
            || options.cherry != PatchEquivalence::Ignore
            || options.left_only
            || options.right_only
            || options.ancestry_path
            || options.boundary
            || options.min_parents.is_some()
            || options.max_parents.is_some()
            || options.objects_edge
            || options.objects_edge_aggressive
            || options.filter_print_omitted
            || options.bisect_refs
            || options.bisect.is_some()
            || options.missing != MissingAction::Error
        {
            return Ok(None);
        }
        // Only depth zero is path-independent. Sparse and deeper tree
        // filters need the ordinary walk to distinguish occurrences.
        let filtered = options.filter.is_some() || options.object_type.is_some();
        if filtered && !matches!(query, crate::store::bitmap::Query::List) {
            return Ok(None);
        }
        let filter = options
            .filter
            .as_ref()
            .map(|f| CompiledFilter::compile(self, f))
            .transpose()?;
        if filter
            .as_ref()
            .is_some_and(|f| !f.sparse.is_empty() || f.max_depth.is_some_and(|n| n != 0))
        {
            return Ok(None);
        }
        let common = self.common_anchor()?;
        if common.lstat(b"info/grafts")?.is_some_and(|m| m.len > 0) {
            return Ok(None);
        }
        let Some(bitmaps) = crate::store::bitmap::BitmapFiles::open(&common.sub(b"objects")?)?
        else {
            return Ok(None);
        };
        if !self
            .history_boundaries(&common, GraphLimits::default())?
            .is_empty()
            || !crate::replace::for_reads(&self.inner)?.is_empty()
        {
            return Ok(None);
        }
        let mut positive = Vec::new();
        let mut negative = Vec::new();
        // Ref selectors have already supplied full IDs. Avoid rebuilding
        // the ref view for every tip of a packed --all walk.
        let resolve = |name: &[u8]| match ObjectId::from_hex(name) {
            Ok(id) if id.kind() == self.object_hash() => Ok(id),
            _ => self.resolve(BStr::new(if name.is_empty() {
                b"HEAD".as_slice()
            } else {
                name
            })),
        };
        for revision in revisions {
            let raw: &[u8] = revision.as_ref();
            if raw.contains(&b':') {
                return Ok(None);
            }
            if let Some(split) = raw.windows(2).position(|window| window == b"..") {
                if raw.get(split + 2) == Some(&b'.') {
                    return Ok(None);
                }
                negative.push(resolve(&raw[..split])?.oid());
                positive.push(resolve(&raw[split + 2..])?.oid());
            } else if let Some(excluded) = raw.strip_prefix(b"^") {
                negative.push(resolve(excluded)?.oid());
            } else {
                positive.push(resolve(raw)?.oid());
            }
        }
        positive.extend(
            self.history_refs(options)?
                .into_iter()
                .map(|(id, _)| id.oid()),
        );
        let database = self.inner.object_database()?;
        let answer = bitmaps.query(&database, self.object_hash(), &positive, &negative, query)?;
        if !filtered {
            return Ok(answer);
        }
        let Some(crate::store::bitmap::Answer::Objects(objects)) = answer else {
            return Ok(None);
        };
        let mut reader = crate::store::odb::ReadSession::new(&database);
        let mut provided = std::collections::BTreeSet::new();
        if !options.filter_provided_objects {
            for id in positive {
                provided.insert(id);
                provided.insert(reader.peel(id, None)?.0);
            }
        }
        let no_trees = filter.as_ref().is_some_and(|f| f.max_depth == Some(0));
        let blob_limit = filter.as_ref().and_then(|f| f.blob_limit);
        let mut kept = Vec::new();
        for (kind, id) in objects {
            if !provided.contains(&id) {
                if options.object_type.is_some_and(|k| k.kernel() != kind)
                    || no_trees
                        && matches!(
                            kind,
                            crate::store::ObjectKind::Tree | crate::store::ObjectKind::Blob
                        )
                {
                    continue;
                }
                if kind == crate::store::ObjectKind::Blob
                    && let Some(limit) = blob_limit
                    && (limit == 0 || reader.read(id)?.data.len() as u64 >= limit)
                {
                    continue;
                }
            }
            kept.push((kind, id));
        }
        Ok(Some(crate::store::bitmap::Answer::Objects(kept)))
    }

    /// Sum the storage bytes of the given objects (`--disk-usage`).
    pub fn disk_usage(&self, ids: impl IntoIterator<Item = ObjectId>) -> Result<u64, Error> {
        let mut objects = InspectionObjects::new(self, &self.common_anchor()?)?;
        objects.expect_long_walk();
        let mut total = 0u64;
        for id in ids {
            total = total.saturating_add(objects.disk_size(id)?.unwrap_or_default());
        }
        Ok(total)
    }

    /// A short first-parent chain ending at the sole negative tip is
    /// already a proof of the cut. No earlier row on the chain can also
    /// be an ancestor of that tip. Avoid opening a large graph at all.
    fn short_range(&self, revisions: &[&BStr]) -> Result<Option<[ObjectId; 2]>, Error> {
        let [range] = revisions else { return Ok(None) };
        // Expand reflogs and message searches before parsing their ranges.
        if range.iter().any(|byte| matches!(byte, b':' | b'@' | b'{')) {
            return Ok(None);
        }
        let Some(split) = range.windows(2).position(|p| p == b"..") else {
            return Ok(None);
        };
        if range[split..].starts_with(b"...") {
            return Ok(None);
        }
        fn endpoint(name: &[u8]) -> &BStr {
            BStr::new(if name.is_empty() {
                b"HEAD".as_slice()
            } else {
                name
            })
        }
        let ids = self.commit_ids(&[endpoint(&range[..split]), endpoint(&range[split + 2..])])?;
        Ok(Some([ids[0], ids[1]]))
    }

    /// Count reachable commits directly on dense `u32` `WalkGraph` positions
    /// using 1-bit-per-commit bitsets when every tip is covered by the
    /// commit-graph. It reads the commit of each tip to compare it with its
    /// row and no commit that it only counts. Returns `Ok(None)` to fall
    /// back to the full revision walk.
    pub fn rev_list_count(
        &self,
        revisions: &[&BStr],
        options: &RevListOptions,
        limits: GraphLimits,
    ) -> Result<Option<usize>, Error> {
        if options.objects
            || options.maximal_only
            || options.no_walk
            || options.ignore_missing
            || options.unpacked
            || options.no_kept_objects
            || options.rewrite_merges()
            || !options.paths.is_empty()
            || options.max_count.is_some()
            || options.skip != 0
            || options.cherry != PatchEquivalence::Ignore
            || options.left_only
            || options.right_only
            || options.left_right
            || options.ancestry_path
            || options.boundary
            || options.missing != MissingAction::Error
            || options.bisect.is_some()
            || options.bisect_refs
            || options
                .object_type
                .is_some_and(|kind| kind != ObjectKind::Commit)
        {
            return Ok(None);
        }
        let common = self.common_anchor()?;
        if options.read_grafts {
            if self.has_history_overrides(&common, limits)? {
                return Ok(None);
            }
        } else if !self.history_boundaries(&common, limits)?.is_empty() {
            return Ok(None);
        }
        if !crate::replace::for_reads(&self.inner)?.is_empty() {
            return Ok(None);
        }
        let revisions = count_roots(revisions, self.object_hash());
        if self.config_bool("core.commitgraph")? == Some(false) {
            return self.count_unindexed(revisions, options, limits);
        }
        // Resolve both endpoints against one ref view. A miss (for example,
        // an exclusion on a merged side branch) needs full subtraction.
        if options.first_parent
            && !options.has_ref_selectors()
            && let Ok(true) = WalkGraph::large_base(&common.sub(b"objects")?, self.object_hash())
            && let Some([bottom, tip]) = self.short_range(revisions)?
            && let Some(distance) =
                self.first_parent_distance(&common, bottom, tip, limits, Some(options))?
        {
            return Ok(Some(distance));
        }
        match WalkGraph::with_query(
            &common.sub(b"objects")?,
            self.object_hash(),
            &[],
            |graph, _| self.count_graph_rows(graph, revisions, options, limits),
        ) {
            Ok(Some(counted)) => counted,
            // No commit-graph file is present: use the sequential pack-run
            // counter instead of building a CommitNode HashMap + BinaryHeap.
            Ok(None) => self.count_unindexed(revisions, options, limits),
            // The ordinary listing reports the damaged optional graph.
            Err(
                crate::store::Error::Malformed(_)
                | crate::store::Error::GenerationMismatch(_)
                | crate::store::Error::Checksum(_),
            ) => Ok(None),
            Err(error) => Err(error.into()),
        }
    }

    /// Fast unindexed positive commit reachability counter for repositories
    /// without a commit-graph (or with `core.commitgraph = false`). Streams
    /// consecutive packed commits directly out of pack windows with
    /// header-only decoding and zero `CommitNode` retention.
    fn count_unindexed(
        &self,
        revisions: &[&BStr],
        options: &RevListOptions,
        limits: GraphLimits,
    ) -> Result<Option<usize>, Error> {
        let hash = self.object_hash();
        let refs = if revisions.iter().all(|r| *r == b"HEAD".as_slice()) {
            self.inner.head_view()?
        } else {
            self.inner.lookup_view()?
        };
        let resolve_id = |raw: &[u8]| -> Result<Option<ObjectId>, Error> {
            let name = if raw.is_empty() {
                b"HEAD".as_slice()
            } else {
                raw
            };
            if let Ok(id) = ObjectId::from_hex(name)
                && id.kind() == hash
            {
                return Ok(Some(id));
            }
            if name.contains(&b':')
                || name.contains(&b'~')
                || name.contains(&b'^')
                || name.contains(&b'@')
            {
                return Ok(None);
            }
            Ok(self
                .inner
                .resolve_name_only(name, &refs)?
                .map(ObjectId::from))
        };

        let mut raw_tips = Vec::new();
        for &revision in revisions {
            let raw: &[u8] = revision.as_ref();
            if raw.starts_with(b"^")
                || raw.contains(&b':')
                || raw.windows(2).any(|p| p == b"..")
                || raw.windows(3).any(|p| p == b"^{/")
            {
                return Ok(None);
            }
            let Some(id) = resolve_id(raw)? else {
                return Ok(None);
            };
            raw_tips.push(id);
        }
        for (id, _) in self.selected_refs(options, true)? {
            raw_tips.push(id);
        }
        if raw_tips.is_empty() {
            return Ok(Some(0));
        }

        let db = self.inner.object_database()?;
        let mut reader = crate::store::odb::ReadSession::new(&db);
        if raw_tips.len() >= 16 {
            reader.expect_long_walk();
        }
        let mut seen_raw = HashSet::with_capacity_and_hasher(raw_tips.len(), OdbKeyBuildHasher);
        let mut seed_commits = Vec::with_capacity(raw_tips.len());
        for tip in raw_tips {
            if !seen_raw.insert(tip) {
                continue;
            }
            let (oid, object) = reader.peel(tip.oid(), None)?;
            if object.kind == ObjectKind::Commit.kernel() {
                let parents = parse_commit_parents_fast(&object.data, hash)?;
                seed_commits.push((oid, parents));
            }
        }
        if seed_commits.is_empty() {
            return Ok(Some(0));
        }

        let parent_limit = if options.first_parent { 1 } else { usize::MAX };
        let count = reader.walk_unindexed_positive_commits(
            seed_commits,
            parent_limit,
            |n| options.selects_parent_count(n),
            limits.max_commits,
            limits.max_parent_links,
            |_, data| parse_commit_parents_fast(data, hash),
            |resource, limit| Error::GraphLimit { resource, limit },
            |actual| Error::UnexpectedKind {
                expected: ObjectKind::Commit,
                actual: actual.into(),
            },
        )?;
        Ok(Some(count))
    }

    fn count_graph_rows(
        &self,
        graph: &WalkGraph,
        revisions: &[&BStr],
        options: &RevListOptions,
        limits: GraphLimits,
    ) -> Result<Option<usize>, Error> {
        let refs = if revisions.iter().all(|r| *r == b"HEAD".as_slice()) {
            self.inner.head_view()?
        } else {
            self.inner.lookup_view()?
        };
        let resolve_id = |raw: &[u8]| -> Result<Option<ObjectId>, Error> {
            let name = if raw.is_empty() {
                b"HEAD".as_slice()
            } else {
                raw
            };
            if let Ok(id) = ObjectId::from_hex(name)
                && id.kind() == self.object_hash()
            {
                return Ok(Some(id));
            }
            if name.contains(&b':')
                || name.contains(&b'~')
                || name.contains(&b'^')
                || name.contains(&b'@')
            {
                return Ok(None);
            }
            Ok(self
                .inner
                .resolve_name_only(name, &refs)?
                .map(ObjectId::from))
        };
        // Share a catalog for tag peeling and tip validation, keeping
        // covered commits on the inspection path used by the fringe walk.
        let mut reader = InspectionObjects::new(self, &self.common_anchor()?)?;
        let mut peeled = HashSet::new();
        let mut resolve_pos = |name: &[u8]| -> Result<Option<u32>, Error> {
            let Some(id) = resolve_id(name)? else {
                return Ok(None);
            };
            if let Some(pos) = graph.position(id.oid()) {
                return Ok(Some(pos));
            }
            // An annotated release tag is not itself a graph row. Peel
            // only on a miss and check the crossing like an uncovered tip.
            let (oid, object) = reader.peel_tags(id)?;
            let Some(pos) = graph.position(oid) else {
                return Ok(None);
            };
            if !row_matches(graph, self.object_hash(), pos, &object.data)? {
                return Ok(None);
            }
            peeled.insert(pos);
            Ok(Some(pos))
        };
        let mut uncovered = None;
        let mut positive = Vec::new();
        let mut negative = Vec::new();
        for &revision in revisions {
            let raw: &[u8] = revision.as_ref();
            if raw.contains(&b':') || raw.windows(3).any(|p| p == b"^{/") {
                return Ok(None);
            }
            if let Some(offset) = raw.windows(2).position(|pair| pair == b"..") {
                if raw[offset..].starts_with(b"...") {
                    return Ok(None);
                }
                let Some(left) = resolve_pos(&raw[..offset])? else {
                    return Ok(None);
                };
                let Some(right) = resolve_pos(&raw[offset + 2..])? else {
                    return Ok(None);
                };
                negative.push(left);
                positive.push(right);
            } else if let Some(exclude) = raw.strip_prefix(b"^") {
                let Some(pos) = resolve_pos(exclude)? else {
                    return Ok(None);
                };
                negative.push(pos);
            } else {
                let Some(id) = resolve_id(raw)? else {
                    return Ok(None);
                };
                if let Some(pos) = graph.position(id.oid()) {
                    positive.push(pos);
                } else if revisions.len() == 1 && !options.has_ref_selectors() {
                    uncovered = Some(id);
                } else {
                    return Ok(None);
                }
            }
        }
        for (id, _) in self.selected_refs(options, true)? {
            let Some(pos) = graph.position(id.oid()) else {
                return Ok(None);
            };
            positive.push(pos);
        }
        // The walk enters the file at these tips. A row that disagrees
        // with its commit leaves the count to the listing, which reports it.
        if !positive.is_empty() || !negative.is_empty() {
            for &pos in positive.iter().chain(&negative) {
                if peeled.insert(pos) {
                    let (kind, data) = reader.read(graph.id(pos).into())?;
                    if kind != ObjectKind::Commit
                        || !row_matches(graph, self.object_hash(), pos, &data)?
                    {
                        return Ok(None);
                    }
                }
            }
        }
        let mut rows = 0;
        let mut edges = 0usize;
        let mut count = 0;
        let parent_limit = if options.first_parent { 1 } else { usize::MAX };
        let hash = self.object_hash();
        // After a fetch the newest commits may precede the next graph
        // refresh. Walk that fringe once, checking each crossing against
        // the real commit before handing its position to the dense walk.
        if let Some(tip) = uncovered {
            let mut fringe = QueryWalk::open(self, limits, options.read_grafts)?;
            let mut checked = BitSet::with_bits(graph.len());
            let mut pending = vec![tip];
            while let Some(id) = pending.pop() {
                if fringe.nodes.contains_key(&id) {
                    continue;
                }
                if let Some(pos) = graph.position(id.oid()) {
                    if checked.insert(pos) {
                        let (actual, data) = fringe.objects.read(id)?;
                        if actual != ObjectKind::Commit {
                            return Err(Error::UnexpectedKind {
                                expected: ObjectKind::Commit,
                                actual,
                            });
                        }
                        if !row_matches(graph, hash, pos, &data)? {
                            return Ok(None);
                        }
                    }
                    positive.push(pos);
                    continue;
                }
                let node = match fringe.node(id) {
                    Ok(node) => node,
                    // Let the full resolver peel tags and diagnose
                    // missing revision names and object IDs.
                    Err(Error::UnexpectedKind { .. } | Error::MissingObject(_)) => {
                        return Ok(None);
                    }
                    Err(err) => return Err(err),
                };
                count += usize::from(options.selects_parent_count(node.parents.len()));
                pending.extend(node.parents.iter().take(parent_limit).copied());
            }
            rows = fringe.nodes.len();
            edges = fringe.edges;
        }
        // A negative can reach a candidate only from at least its
        // generation. Expand just that part of the negative frontier,
        // including ties (saturated v1). Mark negatives on discovery,
        // so a shared cut stops the positive walk immediately. A
        // positive row already counted cannot subsequently turn
        // negative. Check a row's rank before ordering the frontier.
        let mut visited = BitSet::with_bits(graph.len());
        let mut visit = |parent_count: usize| -> Result<(), Error> {
            crate::store::bump_graph_visited_nodes();
            rows += 1;
            if rows > limits.max_commits {
                return Err(Error::GraphLimit {
                    resource: "commits",
                    limit: limits.max_commits,
                });
            }
            edges = edges.saturating_add(parent_count);
            if edges > limits.max_parent_links {
                return Err(Error::GraphLimit {
                    resource: "parent links",
                    limit: limits.max_parent_links,
                });
            }
            Ok(())
        };
        let negative_limit = if options.exclude_first_parent_only {
            1
        } else {
            usize::MAX
        };
        // A range has checked entry objects at both ends. As with
        // symmetric counts, passed rows need generation validation but
        // do not name commits in the answer (ADR 0002). Keep the full
        // coverage check on unrestricted reachability counts.
        let ranged = !negative.is_empty() && !positive.is_empty() && uncovered.is_none();
        let mut frontier = BinaryHeap::new();
        for pos in negative {
            if visited.insert(pos) {
                let (rank, parents) = graph.ranked_parents(pos);
                visit(parents.len())?;
                frontier.push((rank, pos));
            }
        }
        while let Some(pos) = positive.pop() {
            if visited.contains(pos) {
                continue;
            }
            let parents = if frontier.is_empty() {
                graph.parents(pos)
            } else {
                let (rank, parents) = graph.ranked_parents(pos);
                while let Some(&(top, row)) = frontier.peek()
                    && top >= rank
                    && !visited.contains(pos)
                {
                    frontier.pop();
                    for &parent in graph.parents(row).iter().take(negative_limit) {
                        if visited.insert(parent) {
                            let (rank, links) = graph.ranked_parents(parent);
                            visit(links.len())?;
                            frontier.push((rank, parent));
                        }
                    }
                }
                parents
            };
            if visited.insert(pos) {
                visit(parents.len())?;
                count += usize::from(options.selects_parent_count(parents.len()));
                positive.extend(parents.iter().take(parent_limit).copied());
            }
        }
        if rows != 0 && !ranged {
            // The count path admitted this walk only after checking that
            // replacements are empty. Coverage tests physical IDs only.
            let db = self.inner.raw_object_database()?;
            if !graph.covered(&db, &visited.set_positions())? {
                return Ok(None);
            }
        }
        Ok(Some(count))
    }

    pub fn rev_list(
        &self,
        revisions: &[&BStr],
        options: &RevListOptions,
        limits: GraphLimits,
    ) -> Result<RevList, Error> {
        self.rev_list_impl(revisions, options, limits, None, false)
    }

    pub fn rev_list_filtered(
        &self,
        revisions: &[&BStr],
        options: &RevListOptions,
        limits: GraphLimits,
        filters: &FilterOptions,
    ) -> Result<RevList, Error> {
        self.rev_list_impl(
            revisions,
            options,
            limits,
            Some((&mut filters.compile()?, filters.requires_commit())),
            false,
        )
    }

    // A promise belongs to an object ID, even when the walk first
    // encounters it through a loose tree. Scan the marked packs only on
    // demand and retain just the missing IDs still awaiting evidence.
    fn check_promised(&self, absent: &[ObjectId], limits: GraphLimits) -> Result<(), Error> {
        if absent.is_empty() {
            return Ok(());
        }
        let mut unknown: HashSet<_> = absent.iter().copied().collect();
        if crate::transport::promisor::configured(&self.inner) {
            let objects = self.common_anchor()?.sub(b"objects")?;
            let db = self.inner.local_object_database()?;
            let mut reader = crate::store::odb::ReadSession::new(&db);
            let mut work = 0usize;
            for (name, rows) in reader.pack_inventory(false)? {
                let Some(stem) = name.strip_suffix(b".idx") else {
                    continue;
                };
                if objects
                    .lstat(&[b"pack/".as_slice(), stem, b".promisor"].concat())?
                    .is_none()
                {
                    continue;
                }
                for &id in rows.keys() {
                    let object = reader.read_packed_local(id)?;
                    let links = crate::transport::object_links(self.object_hash(), &object)
                        .map_err(|err| Error::Other(Box::new(err)))?;
                    work = work.saturating_add(1 + links.len());
                    if work > limits.max_parent_links {
                        return Err(Error::GraphLimit {
                            resource: "promisor pack links",
                            limit: limits.max_parent_links,
                        });
                    }
                    for (target, _) in links {
                        unknown.remove(&ObjectId::from(target));
                    }
                    if unknown.is_empty() {
                        return Ok(());
                    }
                }
            }
        }
        if let Some(id) = absent.iter().find(|id| unknown.contains(*id)) {
            return Err(Error::Other(Box::new(RevisionError(format!(
                "unexpected missing object '{id}'"
            )))));
        }
        Ok(())
    }

    /// Shortlog needs only IDs in walk order. Keep revision parsing,
    /// entry checks and fallback to effective object parents in one place.
    pub(crate) fn shortlog_commits(
        &self,
        revisions: &[&BStr],
        options: &RevListOptions,
        filters: Option<&FilterOptions>,
    ) -> Result<Vec<ListedCommit>, Error> {
        let mut compiled = filters.map(FilterOptions::compile).transpose()?;
        let filter = compiled
            .as_mut()
            .zip(filters)
            .map(|(compiled, opts)| (compiled, opts.requires_commit()));
        Ok(self
            .rev_list_impl(revisions, options, GraphLimits::default(), filter, true)?
            .commits)
    }

    /// Drop an unknown revision argument as a unit, including both sides
    /// of a range. Keep failures reading or decoding a known object visible.
    pub fn existing_revisions<'a>(&self, revisions: &[&'a BStr]) -> Result<Vec<&'a BStr>, Error> {
        let refs = self.inner.lookup_view()?;
        let mut reader = crate::store::odb::ReadSession::new(self.inner.object_database()?);
        let mut kept = Vec::with_capacity(revisions.len());
        'args: for &revision in revisions {
            let raw = revision.strip_prefix(b"^").unwrap_or(revision);
            let (left, right) = match range_prefix(raw).windows(2).position(|w| w == b"..") {
                Some(i) => (
                    &raw[..i],
                    Some(&raw[i + if raw[i..].starts_with(b"...") { 3 } else { 2 }..]),
                ),
                None => (raw, None),
            };
            for name in std::iter::once(left).chain(right) {
                let name = if name.is_empty() { b"HEAD" } else { name };
                let resolved = self.expand_revision(name).and_then(|expr| {
                    if expr.contains(&b':') {
                        self.resolve(BStr::new(&expr)).map(|_| ())
                    } else {
                        self.inner
                            .resolve_with_refs(&expr, &refs, &mut reader)
                            .map(|_| ())
                            .map_err(Error::from)
                    }
                });
                match resolved {
                    Ok(()) => (),
                    Err(Error::MissingObject(_)) => continue 'args,
                    Err(Error::Store(e))
                        if matches!(
                            e.as_ref(),
                            crate::store::Error::MissingRef(_)
                                | crate::store::Error::Malformed(
                                    "missing commit parent"
                                        | "missing commit parent at shallow boundary"
                                )
                        ) =>
                    {
                        continue 'args;
                    }
                    Err(error) => return Err(error),
                }
            }
            kept.push(revision);
        }
        Ok(kept)
    }

    fn rev_list_impl(
        &self,
        revisions: &[&BStr],
        options: &RevListOptions,
        limits: GraphLimits,
        filter: Option<(&mut Filter, bool)>,
        shortlog: bool,
    ) -> Result<RevList, Error> {
        let revisions = if options.count_only
            && !options.objects
            && options.missing == MissingAction::Error
            && !options.no_walk
        {
            count_roots(revisions, self.object_hash())
        } else {
            revisions
        };
        let kept;
        let revisions = if options.ignore_missing && !revisions.is_empty() {
            kept = self.existing_revisions(revisions)?;
            if kept.is_empty() && !options.has_ref_selectors() && !options.bisect_refs {
                return Ok(RevList::default());
            }
            &kept
        } else {
            revisions
        };
        let mut filter = filter;
        let mut walk = QueryWalk::open(self, limits, options.read_grafts)?;
        // Fast path for short `rev-list --first-parent HEAD~N..HEAD` ranges:
        // 1. When a single-file `objects/info/commit-graph` exists, mmap it
        //    once (`fsx::Snapshot`), validate `HEAD` once against the local
        //    ODB, and chase `n` first-parent indices directly in RAM with zero
        //    `pread64`s and zero commit-object inflates.
        // 2. When no commit-graph exists (neither single-file nor split chain),
        //    walk `n` first-parent commits directly from the packfile without
        //    setting up `WalkGraph` or a general revision heap.
        if filter.is_none()
            && options.missing == MissingAction::Error
            && options.first_parent_listing()
            && !options.include_parents
            && walk.overrides.is_empty()
            && !walk.objects.has_replacements()
            && let [range] = revisions
            && let Some(n) = head_distance(range).filter(|&n| n <= limits.max_commits.min(256))
        {
            let common = self.common_anchor()?;
            let use_graph = self.config_bool("core.commitgraph")? != Some(false);
            #[cfg(unix)]
            if use_graph
                && common.lstat(b"objects/info/alternates")?.is_none()
                && let Ok((cg_file, cg_meta)) = common.open_read(b"objects/info/commit-graph")
                && let Some(head_oid) = self.inner.head_id()?
                && let Some(result) = fast_first_parent_from_single_graph(
                    &cg_file,
                    cg_meta.len,
                    self.object_hash(),
                    head_oid.into(),
                    n,
                    options,
                    limits,
                    &mut walk.objects,
                )?
            {
                return Ok(result);
            }
            if (!use_graph
                || (common.lstat(b"objects/info/commit-graph")?.is_none()
                    && common
                        .lstat(b"objects/info/commit-graphs/commit-graph-chain")?
                        .is_none()))
                && n <= 128
                && let Ok(tip) = walk.objects.head_commit(self)
            {
                let hash = self.object_hash();
                let mut pos = tip;
                let mut commits = Vec::with_capacity(n);
                let mut skip = options.skip;
                let limit = options.max_count.unwrap_or(usize::MAX);
                let mut edges = 0usize;
                let mut reached = false;
                for depth in 0..=n {
                    crate::store::bump_odb_frontier_visits();
                    let Ok((ObjectKind::Commit, data)) = walk.objects.read(pos) else {
                        break;
                    };
                    if depth == n {
                        reached = true;
                        break;
                    }
                    let Some((first_parent, parent_count, time)) =
                        first_parent_header_info(&data, hash)
                    else {
                        break;
                    };
                    edges = edges.saturating_add(parent_count);
                    if edges > limits.max_parent_links {
                        return Err(Error::GraphLimit {
                            resource: "parent links",
                            limit: limits.max_parent_links,
                        });
                    }
                    if options.selects_parent_count(parent_count) && commits.len() < limit {
                        if skip > 0 {
                            skip -= 1;
                        } else {
                            commits.push(ListedCommit {
                                time,
                                id: pos,
                                side: Side::Right,
                                equivalent: false,
                            });
                        }
                    }
                    let Some(next) = first_parent else {
                        break;
                    };
                    pos = next;
                }
                if reached {
                    if options.reverse {
                        commits.reverse();
                    }
                    return Ok(RevList {
                        commits,
                        ..Default::default()
                    });
                }
            }
        }
        if options.missing == MissingAction::Error
            && filter
                .as_ref()
                .is_none_or(|(_, needs_commit)| !needs_commit)
            && walk.overrides.is_empty()
            && self.config_bool("core.commitgraph")? != Some(false)
            && !walk.objects.has_replacements()
        {
            let objects = self.common_anchor()?.sub(b"objects")?;
            let specs = if !options.paths.is_empty()
                && self.config_bool("commitgraph.readchangedpaths")? != Some(false)
            {
                Some(crate::pathspec::Pathspecs::with_attributes(
                    &self.inner,
                    &options.paths,
                )?)
            } else {
                None
            };
            let bloom_keys = specs.as_ref().and_then(bloom_path_keys);
            let loaded = WalkGraph::open_listing(
                &objects,
                self.object_hash(),
                bloom_keys.as_deref().unwrap_or_default(),
                options.paths.is_empty()
                    && options.max_count.is_some_and(|n| n >= 32_768)
                    && !options.no_walk
                    && filter.is_none(),
            );
            let graph = match loaded {
                Ok(Some(graph)) => graph,
                Ok(None) => return self.rev_list_walk(revisions, options, walk, filter, shortlog),
                Err(
                    error @ (crate::store::Error::Malformed(_)
                    | crate::store::Error::GenerationMismatch(_)
                    | crate::store::Error::Checksum(_)),
                ) => {
                    let mut list =
                        self.rev_list_walk(revisions, options, walk, filter, shortlog)?;
                    list.graph_warning = Some(error);
                    return Ok(list);
                }
                Err(error) => return Err(error.into()),
            };
            walk.checked.resize_bits(graph.len());
            walk.visited.resize_bits(graph.len());
            walk.bloom_active = bloom_keys.is_some();
            let graph = std::sync::Arc::new(graph);
            walk.graph = graph.clone();
            let dates = filter.as_mut().map(|(f, _)| (&mut **f, false));
            let result = self.rev_list_walk(revisions, options, walk, dates, shortlog);
            match graph.check_query() {
                Ok(()) => {}
                Err(
                    error @ (crate::store::Error::Malformed(_)
                    | crate::store::Error::GenerationMismatch(_)),
                ) => {
                    walk = QueryWalk::open(self, limits, options.read_grafts)?;
                    let mut list =
                        self.rev_list_walk(revisions, options, walk, filter, shortlog)?;
                    list.graph_warning = Some(error);
                    return Ok(list);
                }
                Err(error) => return Err(error.into()),
            }
            match result {
                Err(Error::Other(err)) if err.is::<StaleGraph>() => {
                    walk = QueryWalk::open(self, limits, options.read_grafts)?;
                }
                result => return result,
            }
        }
        self.rev_list_walk(revisions, options, walk, filter, shortlog)
    }

    fn rev_list_walk(
        &self,
        revisions: &[&BStr],
        options: &RevListOptions,
        mut walk: QueryWalk,
        filter: Option<(&mut Filter, bool)>,
        shortlog: bool,
    ) -> Result<RevList, Error> {
        let limits = walk.limits;
        walk.missing = options.missing;
        // For `rev-list --first-parent HEAD~N..HEAD` on a commit-graph, verify
        // HEAD once against its commit object, walk the `n` first-parent rows
        // purely in the commit-graph (validating generations as we go), and
        // check physical ODB coverage instead of inflating every commit object.
        if walk.graph.len() != 0
            && filter.is_none()
            && options.first_parent_listing()
            && !options.include_parents
            && let [range] = revisions
            && let Some(n) = head_distance(range).filter(|&n| n <= limits.max_commits.min(256))
            && let Ok(tip) = walk.objects.head_commit(self)
            && let Visit::Row(mut pos) = walk.enter(tip)?
        {
            let mut rows = Vec::with_capacity(n + 1);
            let mut commits = Vec::with_capacity(n);
            let mut reached = false;
            let mut skip = options.skip;
            let limit = options.max_count.unwrap_or(usize::MAX);
            for depth in 0..=n {
                rows.push(pos);
                if depth == n {
                    reached = true;
                    break;
                }
                walk.visit_row(pos)?;
                let parents = walk.graph.parents(pos);
                let count = parents.len();
                let first = parents.first().copied();
                if options.selects_parent_count(count) && commits.len() < limit {
                    if skip > 0 {
                        skip -= 1;
                    } else {
                        commits.push(ListedCommit {
                            time: walk.graph.time(pos),
                            id: walk.graph.id(pos).into(),
                            side: Side::Right,
                            equivalent: false,
                        });
                    }
                }
                let Some(next) = first else {
                    break;
                };
                pos = next;
            }
            if reached {
                let covered = if walk.graph.has_alternate() {
                    let db = self.inner.object_database()?;
                    walk.graph.covered(&db, &rows)?
                } else {
                    let mut check = rows[1..].to_vec();
                    walk.graph.sort_by_id(&mut check);
                    let mut all_present = true;
                    for row in check {
                        let id: ObjectId = walk.graph.id(row).into();
                        if !walk.objects.contains_local(id)? {
                            all_present = false;
                            break;
                        }
                    }
                    all_present
                };
                if covered {
                    if options.reverse {
                        commits.reverse();
                    }
                    return Ok(RevList {
                        commits,
                        ..Default::default()
                    });
                }
                return Err(Error::Other(Box::new(StaleGraph)));
            }
        } else if walk.graph.len() == 0
            && filter.is_none()
            && options.first_parent_listing()
            && !options.include_parents
            && let [range] = revisions
            && let Some(n) = head_distance(range).filter(|&n| n <= limits.max_commits.min(256))
            && let Ok(tip) = walk.objects.head_commit(self)
        {
            let mut pos = tip;
            for depth in 0..=n {
                if depth == n {
                    if matches!(walk.objects.read(pos), Ok((ObjectKind::Commit, _))) {
                        return walk.first_parent_cut(tip, pos, options);
                    }
                    break;
                }
                crate::store::bump_odb_frontier_visits();
                let Ok(node) = walk.node(pos) else { break };
                let Some(&first) = node.parents.first() else {
                    break;
                };
                pos = first;
            }
        }
        let mut tips = Vec::new();
        let mut objects = Vec::new();
        let mut negative_objects = Vec::new();
        let mut exclusions = Vec::new();
        let db = self.inner.object_database()?;
        // The CLI consumes the same ordered, side-labelled records for
        // --left-right and --left-right --count. Resolve graph names before
        // the general tag/object path, which would inflate both tips.
        if walk.graph.len() != 0
            && filter.is_none()
            && !shortlog
            && let [revision] = revisions
            && let Some(at) = range_prefix(revision)
                .windows(3)
                .position(|part| part == b"...")
            && !options.has_ref_selectors()
            && !options.ancestry_path
            && !options.boundary
            && !options.left_only
            && !options.right_only
            && !options.include_parents
            && !options.first_parent
            && !options.exclude_first_parent_only
            && !options.maximal_only
            && !options.no_walk
            && !options.objects
            && !options.unpacked
            && !options.no_kept_objects
            && !options.disk_usage
            && !options.rewrite_merges()
            && options.paths.is_empty()
            && options.order == Order::Default
            && options.object_type.is_none()
            && options.bisect.is_none()
            && !options.bisect_refs
        {
            let refs = self.inner.lookup_view()?;
            let position = |name: &[u8]| -> Result<Option<u32>, Error> {
                let name = if name.is_empty() { b"HEAD" } else { name };
                if let Some(pos) = self
                    .inner
                    .resolve_name_only(name, &refs)?
                    .and_then(|id| walk.graph.position(id))
                {
                    return Ok(Some(pos));
                }
                // An annotated tag or a suffix names its commit through
                // objects. Whatever fails here fails again, with its own
                // diagnostic, on the general path below.
                Ok(self
                    .expand_revision(name)
                    .and_then(|name| self.commit_id(BStr::new(&name)))
                    .ok()
                    .and_then(|id| walk.graph.position(id.oid())))
            };
            // Patch equivalence compares the two sides with each other. No
            // commit has an equivalent while one of them is empty, and the
            // listing is then the plain one.
            let one_sided = |ends: [u32; 2]| -> Result<bool, Error> {
                let count = RevListOptions {
                    count_only: true,
                    ..RevListOptions::default()
                };
                Ok(
                    crate::graph::symmetric_listing(&walk.graph, ends, limits, &count)?
                        .is_some_and(|listing| listing.counts.contains(&0)),
                )
            };
            // A listing that leaves nothing out counts both sides itself.
            let complete = options.max_count.is_none()
                && options.skip == 0
                && options.selects_parent_count(0)
                && options.selects_parent_count(usize::MAX);
            if let (Some(left), Some(right)) =
                (position(&revision[..at])?, position(&revision[at + 3..])?)
                && (options.cherry == PatchEquivalence::Ignore
                    || complete
                    || one_sided([left, right])?)
                && let Some(listing) =
                    crate::graph::symmetric_listing(&walk.graph, [left, right], limits, options)?
                && (options.cherry == PatchEquivalence::Ignore
                    || !complete
                    || listing.counts.contains(&0))
            {
                // The object store must hold both ends and every commit this
                // names. Rows the walk only passed over or counted are not
                // looked up: a pruned ancestor changes no answer, and C Git
                // does not look either.
                let mut named = listing.listed;
                named.extend([left, right]);
                // The walk enters the file at its two ends. A row that
                // disagrees with its commit leaves the answer to the walk
                // below, which reports it.
                let mut entered = walk.graph.covered(&db, &named)?;
                for pos in [left, right] {
                    if entered {
                        let (kind, data) = walk.objects.read(walk.graph.id(pos).into())?;
                        entered = kind == ObjectKind::Commit
                            && row_matches(&walk.graph, walk.hash, pos, &data)?;
                    }
                }
                if entered {
                    return Ok(RevList {
                        commits: listing.commits,
                        side_counts: options.count_only.then_some(listing.counts),
                        ..Default::default()
                    });
                }
            }
        }
        use crate::store::odb::{ObjectDatabase, ReadSession};
        let mut reader =
            if walk.graph.len() != 0 && revisions.len() == 1 && !options.has_ref_selectors() {
                ReadSession::for_graph_tip(&db)
            } else {
                ReadSession::new(&db)
            };
        if options.unpacked || options.no_kept_objects {
            let omitted = if options.unpacked {
                reader.packed_ids()?
            } else {
                reader.kept_ids()?
            };
            walk.omitted.extend(omitted.into_iter().map(ObjectId::from));
        }
        let mut missing = Vec::new();
        let graph = walk.graph.clone();
        let mut indexed_midpoint = false;
        // Only memoize successful peels. Replay each occurrence with its own
        // side, name and polarity, including tag and non-commit objects.
        // Keep the first tip inline. A single range can still feed the
        // same object to both sides, even with just one revision argument.
        let mut first = None;
        let mut peeled = crate::inspection::IdMap::default();
        let mut add = |id: ObjectId,
                       name: &[u8],
                       side,
                       negative: bool,
                       reader: &mut ReadSession<&ObjectDatabase>| {
            if options.missing != MissingAction::Error && !reader.contains_local(id.oid())? {
                if !negative && options.missing == MissingAction::Print {
                    missing.push(id);
                }
                return Ok(());
            }
            let (oid, kind) = if let Some((key, hit)) = first
                && key == id
            {
                hit
            } else if let Some(&hit) = peeled.get(&id) {
                hit
            } else {
                TIP_PEELS.set(TIP_PEELS.get() + 1);
                let (oid, object) = reader.peel(id.oid(), None)?;
                if object.kind == ObjectKind::Commit.kernel()
                    && let Some(pos) = walk.graph.position(oid)
                {
                    walk.check_row(pos, &object.data)?;
                }
                if first.is_none() {
                    first = Some((id, (oid, object.kind)));
                } else {
                    peeled.insert(id, (oid, object.kind));
                }
                (oid, object.kind)
            };
            if kind == ObjectKind::Commit.kernel() {
                if negative {
                    exclusions.push(ObjectId::from(oid));
                } else {
                    tips.push(Tip {
                        id: oid.into(),
                        side,
                    });
                }
            } else if !options.objects {
                return Ok::<_, Error>(());
            }
            if options.objects && (oid != id.oid() || kind != ObjectKind::Commit.kernel()) {
                let entry = ListedObject {
                    kind: if oid != id.oid() {
                        ObjectKind::Tag
                    } else {
                        kind.into()
                    },
                    id,
                    name: name.to_vec(),
                };
                if negative {
                    negative_objects.push(entry);
                } else {
                    objects.push(entry);
                }
            }
            Ok(())
        };

        for &revision in revisions {
            let raw: &[u8] = revision.as_ref();
            let range = range_prefix(raw);
            if let Some(offset) = range.windows(2).position(|pair| pair == b"..") {
                let (left, right) = raw.split_at(offset);
                // Both endpoints and subsequent peeling share one catalog.
                // Path expressions still need the general tree resolver.
                let mut endpoint = |raw: &[u8]| -> Result<ObjectId, Error> {
                    let name = self.expand_revision(if raw.is_empty() { b"HEAD" } else { raw })?;
                    if name.contains(&b':') {
                        self.resolve(BStr::new(&name))
                    } else {
                        Ok(self.inner.resolve_with(&name, &mut reader)?.into())
                    }
                };
                let symmetric = right.starts_with(b"...");
                // HEAD~N on a fully indexed chain needs the two entry
                // checks below, not N intermediate pack/delta reads. Each
                // traversed graph edge still validates its generation.
                let right_name = &right[if symmetric { 3 } else { 2 }..];
                let indexed = if options.bisect.is_some()
                    && graph.len() != 0
                    && let Some(n) = head_distance(raw)
                        .filter(|&n| n <= limits.max_commits && n <= limits.max_parent_links)
                    && let Some(oid) = self
                        .inner
                        .resolve_name_only(b"HEAD", &self.inner.head_view()?)?
                    && let Some(mut pos) = graph.position(oid)
                {
                    if n >= 256 {
                        graph.prepare_wide_walk();
                    }
                    (0..n)
                        .try_for_each(|_| {
                            pos = *graph.parents(pos).first()?;
                            Some(())
                        })
                        .map(|()| (ObjectId::from(graph.id(pos)), ObjectId::from(oid)))
                } else {
                    None
                };
                let (left, right) = match indexed {
                    Some(ids) => {
                        indexed_midpoint = options.bisect == Some(BisectMode::Midpoint)
                            && revisions.len() == 1
                            && !options.has_ref_selectors()
                            && !options.bisect_refs
                            && !options.include_parents
                            && !options.boundary
                            && !options.objects
                            && options.missing == MissingAction::Error;
                        ids
                    }
                    None => (endpoint(left)?, endpoint(right_name)?),
                };
                add(left, b"", Side::Left, !symmetric, &mut reader)?;
                add(right, b"", Side::Right, false, &mut reader)?;
            } else if let Some(exclude) = raw.strip_prefix(b"^") {
                let id = match ObjectId::from_hex(exclude) {
                    Ok(id) if id.kind() == self.object_hash() => id,
                    _ => self.resolve(BStr::new(&self.expand_revision(exclude)?))?,
                };
                add(id, exclude, Side::Right, true, &mut reader)?;
            } else {
                let name = raw
                    .iter()
                    .position(|&byte| byte == b':')
                    .map_or(&[][..], |offset| &raw[offset + 1..]);
                // Resolving a full object name normally opens it, potentially
                // triggering a lazy fetch before the missing policy runs.
                let id = if let Ok(id) = ObjectId::from_hex(raw)
                    && id.kind() == self.object_hash()
                {
                    id
                } else {
                    let expr = self.expand_revision(raw)?;
                    if expr.contains(&b':') {
                        self.resolve(BStr::new(&expr))?
                    } else {
                        match self.inner.resolve_with(&expr, &mut reader) {
                            Ok(id) => id.into(),
                            Err(crate::store::Error::MissingObject(id))
                                if options.missing != MissingAction::Error
                                    && !raw.iter().any(|c| b"~^".contains(c)) =>
                            {
                                id.into()
                            }
                            Err(crate::store::Error::MissingRef(_)) if options.ignore_missing => {
                                continue;
                            }
                            Err(e) => return Err(e.into()),
                        }
                    }
                };
                add(id, name, Side::Right, false, &mut reader)?;
            }
        }
        for (id, name) in self.selected_refs(
            options,
            options.count_only && !options.objects && options.missing == MissingAction::Error,
        )? {
            add(id, &name, Side::Right, false, &mut reader)?;
        }

        if options.bisect_refs {
            let refs = self.inner.query_refs(
                |name| name == b"refs/bisect/bad" || name.starts_with(b"refs/bisect/good-"),
                true,
            )?;
            for reference in refs {
                add(
                    reference.oid.into(),
                    b"",
                    Side::Right,
                    reference.name != b"refs/bisect/bad",
                    &mut reader,
                )?;
            }
        }

        drop(reader);
        // A symmetric range excludes the shared ancestors of that pair only.
        for revision in revisions {
            let raw: &[u8] = revision.as_ref();
            let range = range_prefix(raw);
            if let Some(offset) = range.windows(3).position(|part| part == b"...") {
                let (left, right) = (&raw[..offset], &raw[offset + 3..]);
                let resolve = |name: &[u8]| {
                    self.commit_id(BStr::new(&self.expand_revision(if name.is_empty() {
                        b"HEAD".as_slice()
                    } else {
                        name
                    })?))
                };
                let ends = [resolve(left)?, resolve(right)?];
                exclusions.extend(self.hypothetical_merge_bases(&ends, limits)?);
            }
        }
        let mut bottoms: HashSet<ObjectId> = exclusions.iter().copied().collect();
        let mut target_ancestors = HashSet::new();
        if options.ancestry_path {
            if !options.ancestry_path_commits.is_empty() {
                bottoms.clear();
                for name in &options.ancestry_path_commits {
                    let id = self.commit_id(BStr::new(name)).map_err(|_| {
                        Error::Other(Box::new(RevisionError(format!(
                            "could not get commit for --ancestry-path argument {}",
                            String::from_utf8_lossy(name)
                        ))))
                    })?;
                    bottoms.insert(id);
                }
                target_ancestors = walk.reachable(bottoms.iter().copied())?;
            } else if bottoms.is_empty() {
                return Err(Error::Other(Box::new(RevisionError(
                    "--ancestry-path given but there are no bottom commits".into(),
                ))));
            }
        }
        let explicit_exclusions = exclusions.clone();
        let ranged = !exclusions.is_empty();
        // Shortlog consumes only the order and IDs, so a symmetric range
        // can start at both tips without computing per-commit side labels.
        let prefix = if filter.is_none()
            && (shortlog && (ranged || options.max_count.is_some())
                || options.bounded_order()
                    && tips.len() == 1
                    && (options.paths.is_empty() || exclusions.is_empty() && walk.bloom_active)
                || ranged
                    && options.first_parent_listing()
                    && !options.exclude_first_parent_only
                    && tips.len() == 1)
            && let Some(tip) = tips.first()
            && let Some(starts) = tips
                .iter()
                .map(|t| walk.graph.position(t.id.oid()))
                .collect::<Option<Vec<_>>>()
        {
            let (found, objects) = self.ordered_prefix(
                &walk.graph,
                &starts,
                tip.side,
                &explicit_exclusions,
                options,
                limits,
                walk.objects,
                &db,
            )?;
            walk.objects = objects;
            found
        } else {
            None
        };
        let simplify = options.simplify_by_decoration || !options.paths.is_empty();
        let direct_simplify = simplify
            && options.order == Order::Default
            && !options.no_walk
            && !options.ancestry_path
            && !options.maximal_only
            && !options.objects
            && !options.rewrite_merges()
            && !options.full_history
            && !options.left_right
            && !options.left_only
            && !options.right_only
            && options.cherry == PatchEquivalence::Ignore;
        // Single-pass `u32` commit-graph top-down path simplification with a
        // lazy generation-bounded negative frontier: avoids walking excluded
        // non-matching subsystem branches and eliminates OIDL binary searches
        // during simplification (PWR-1309).
        let pos_simplify_starts = if prefix.is_none()
            && direct_simplify
            && !options.simplify_by_decoration
            && !options.include_parents
            && !options.boundary
            && !options.exclude_first_parent_only
            && walk.graph.len() > 0
            && (walk.graph.uses_v2() || explicit_exclusions.is_empty())
        {
            let tip_pos = tips
                .iter()
                .map(|t| walk.graph.position(t.id.oid()))
                .collect::<Option<Vec<_>>>();
            let exc_pos = explicit_exclusions
                .iter()
                .map(|id| walk.graph.position(id.oid()))
                .collect::<Option<Vec<_>>>();
            tip_pos.zip(exc_pos)
        } else {
            None
        };
        // Fast path for `rev-list` over an indexed `WalkGraph` with ordering
        // (`--topo-order`, `--date-order`, `--author-date-order`) and optional
        // `--boundary` (PWR-1317): performs ONE `RangePaint` + ONE `u32` DAG
        // discovery pass + ONE combined parallel `batch_author_times_vec` over
        // shown + boundary commits, avoiding redundant OIDL binary searches.
        if prefix.is_none()
            && !simplify
            && !options.ancestry_path
            && !options.maximal_only
            && !options.objects
            && !options.rewrite_merges()
            && !options.left_right
            && !options.left_only
            && !options.right_only
            && options.cherry == PatchEquivalence::Ignore
            && !options.exclude_first_parent_only
            && !options.no_walk
            && !options.unpacked
            && !options.no_kept_objects
            && options.bisect.is_none()
            && filter.is_none()
            && !options.merges
            && !options.no_merges
            && options.min_parents.is_none()
            && options.max_parents.is_none()
            && !options.include_parents
            && !options.disk_usage
            && options.object_type.is_none()
            && options.missing == MissingAction::Error
            && options.order != Order::Default
            && walk.graph.len() > 0
            && (walk.graph.uses_v2() || explicit_exclusions.is_empty())
            && let Some(tip_pos) = tips
                .iter()
                .map(|t| walk.graph.position(t.id.oid()))
                .collect::<Option<Vec<_>>>()
            && let Some(exc_pos) = explicit_exclusions
                .iter()
                .map(|id| walk.graph.position(id.oid()))
                .collect::<Option<Vec<_>>>()
            && let Some(listed) =
                walk.fast_ordered_graph_rev_list(&db, &tip_pos, &exc_pos, options)?
        {
            return Ok(listed);
        }
        let excluded = if prefix.is_some() || pos_simplify_starts.is_some() {
            // The frontier propagates exclusions lazily by generation.
            // Do not walk them eagerly across pruned side branches.
            CommitSet::empty()
        } else if options.objects
            && options.paths.is_empty()
            && !options.exclude_first_parent_only
            && !options.first_parent
            && !options.no_walk
            && !options.uses_graph_selection()
            && let Some(cut) = walk.object_cut(&tips, &exclusions)?
        {
            cut
        } else if shortlog
            && let [bottom] = exclusions.as_slice()
            && walk.shortlog_cut(&tips, *bottom)?
        {
            CommitSet::from_hash_set(&bottoms, &walk.graph)
        } else if !options.exclude_first_parent_only
            && !options.objects
            && let Some(near) = walk.excluded_near(&exclusions, &tips)?
        {
            near
        } else {
            walk.reachable_set(exclusions, options.exclude_first_parent_only)?
        };
        let equivalent = if options.cherry != PatchEquivalence::Ignore
            && tips.iter().any(|tip| tip.side == Side::Left)
        {
            let candidates = walk.select(
                &tips,
                &excluded,
                &RevListOptions::default(),
                None,
                &HashSet::new(),
            )?;
            crate::cherry::equivalent(self, &mut walk, &candidates)?
        } else {
            HashSet::new()
        };
        let walk_only = RevListOptions {
            no_walk: options.no_walk,
            first_parent: options.first_parent,
            ..RevListOptions::default()
        };
        let reordered = options.maximal_only
            || simplify
            || options.rewrite_merges()
            || options.order != Order::Default
            || options.ancestry_path;
        let candidates = if prefix.is_some() || direct_simplify {
            Vec::new()
        } else if reordered || options.objects && ranged {
            // Only a negative frontier needs the edge pass. In particular,
            // --objects -n N without exclusions must stop at N commits.
            let mut candidates =
                walk.select(&tips, &excluded, &walk_only, None, &HashSet::new())?;
            if options.maximal_only {
                let mut nonmaximal = HashSet::new();
                for entry in &candidates {
                    nonmaximal.extend(walk.parents_of(entry.id, options.first_parent)?);
                }
                candidates.retain(|entry| !nonmaximal.contains(&entry.id));
            }
            if options.ancestry_path {
                // `--since` ends the walk, so no path leads through what it
                // leaves out.
                if let Some((filter, _)) = &filter {
                    candidates.retain(|entry| !filter.too_old(entry.time));
                }
                candidates = walk.ancestry_path(candidates, &bottoms, &target_ancestors)?;
            }
            candidates
        } else {
            Vec::new()
        };
        // Edges are the excluded parents of selected commits. Under
        // `--objects-edge-aggressive`, explicit excluded tips are also added
        // as negative edges so their trees bound the positive object walk.
        let mut edges = Vec::new();
        if options.objects {
            let mut shown = HashSet::new();
            for entry in &candidates {
                for parent in walk.parents_of(entry.id, false)? {
                    if excluded.contains_id(&walk.graph, parent) && shown.insert(parent) {
                        edges.push(parent);
                    }
                }
            }
            if options.objects_edge_aggressive {
                for &id in &explicit_exclusions {
                    if shown.insert(id) {
                        edges.push(id);
                    }
                }
            }
        }
        let unlimited;
        let selection = if options.bisect.is_some() {
            unlimited = RevListOptions {
                max_count: None,
                skip: 0,
                reverse: false,
                ..options.clone()
            };
            &unlimited
        } else {
            options
        };
        let mut parents = HashMap::new();
        let mut simplified_decisions = None;
        let mut pos_bisect_state = None;
        let mut commits = if let Some(prefix) = prefix {
            prefix
        } else if let Some((tip_pos, exc_pos)) = pos_simplify_starts {
            let specs = crate::pathspec::Pathspecs::with_attributes(&self.inner, &options.paths)?;
            let mut changes = crate::history_filter::TreeChanges::new(self)?;
            let graph = walk.graph.clone();
            let mut neg_seen = BitSet::with_bits(if exc_pos.is_empty() { 0 } else { graph.len() });
            let mut neg_heap = BinaryHeap::<(u64, u32)>::new();
            for &e in &exc_pos {
                if neg_seen.insert(e) {
                    neg_heap.push((graph.generation(e), e));
                }
            }
            let is_bottom = |p: u32| exc_pos.contains(&p);
            let mut is_excluded = |p: u32| -> bool {
                if exc_pos.is_empty() {
                    return false;
                }
                if neg_seen.contains(p) {
                    return true;
                }
                if neg_heap.is_empty() {
                    return false;
                }
                let g = graph.generation(p);
                while let Some(&(top_g, _)) = neg_heap.peek() {
                    if top_g < g {
                        break;
                    }
                    if let Some((_, u)) = neg_heap.pop() {
                        for &parent in graph.parents(u).iter() {
                            if neg_seen.insert(parent) {
                                neg_heap.push((graph.generation(parent), parent));
                            }
                        }
                        if neg_seen.contains(p) {
                            return true;
                        }
                    }
                }
                neg_seen.contains(p)
            };
            let track_edges = options.bisect.is_some();
            let literal_path: Option<Vec<u8>> = if specs.items().len() == 1 {
                let item = &specs.items()[0];
                if item.is_plain()
                    && !item.has_wildcards()
                    && !item.pattern.is_empty()
                    && !item.pattern.contains(&b'\\')
                {
                    let trimmed = item.pattern.strip_suffix(b"/").unwrap_or(&item.pattern);
                    if !trimmed.is_empty()
                        && !trimmed.starts_with(b"/")
                        && !trimmed.ends_with(b"/")
                        && !trimmed.windows(2).any(|w| w == b"//")
                    {
                        Some(trimmed.to_vec())
                    } else {
                        None
                    }
                } else {
                    None
                }
            } else {
                None
            };
            let mut tree_cache = HashMap::<u32, ObjectId>::new();
            let mut pos_edges = HashMap::<u32, Vec<u32>>::new();
            let mut shown_pos = Vec::new();
            let mut ordered = Vec::new();
            let mut seen = BitSet::with_bits(graph.len());
            let mut scan_seen = BitSet::with_bits(if literal_path.is_some() {
                graph.len()
            } else {
                0
            });
            let mut queue = BinaryHeap::<(i64, Reverse<usize>, u32)>::new();
            let mut serial = 0usize;
            for &t in &tip_pos {
                if !is_excluded(t) && seen.insert(t) {
                    queue.push((graph.time(t), Reverse(serial), t));
                    serial += 1;
                }
            }
            let bloom_active = walk.bloom_active;
            let defer_midpoint_ids = options.bisect == Some(BisectMode::Midpoint)
                && filter.is_none()
                && equivalent.is_empty()
                && !options.left_only
                && !options.right_only
                && !options.merges
                && !options.no_merges
                && options.min_parents.is_none()
                && options.max_parents.is_none();
            let null_id = ObjectId::null(self.object_hash());
            while let Some((time, _, pos)) = queue.pop() {
                if is_excluded(pos) {
                    continue;
                }
                walk.visit_row(pos)?;
                let raw_parents = graph.parents(pos);
                let parent_slice: &[u32] = if options.first_parent {
                    &raw_parents[..raw_parents.len().min(1)]
                } else {
                    &raw_parents[..]
                };
                let (show, follow): (bool, Vec<u32>) = if parent_slice.is_empty() {
                    let tree = match tree_cache.get(&pos).copied() {
                        Some(t) => t,
                        None => {
                            let t: ObjectId = graph.tree(pos)?.into();
                            tree_cache.insert(pos, t);
                            t
                        }
                    };
                    let show = !changes.between_with(None, tree, &specs)?.is_empty()
                        || options.sparse_history;
                    (show, Vec::new())
                } else if bloom_active
                    && graph.unchanged(pos)
                    && (is_bottom(parent_slice[0]) || !is_excluded(parent_slice[0]))
                {
                    (options.sparse_history, vec![parent_slice[0]])
                } else {
                    let mut tree_opt: Option<ObjectId> = None;
                    let mut relevant_count = 0usize;
                    let mut differs_relevant = false;
                    let mut differs_excluded = false;
                    let mut pruned = None;
                    for (idx, &p) in parent_slice.iter().enumerate() {
                        let same = (idx == 0 && bloom_active && graph.unchanged(pos)) || {
                            let tree = match tree_opt {
                                Some(t) => t,
                                None => {
                                    let t = match tree_cache.get(&pos).copied() {
                                        Some(t) => t,
                                        None => {
                                            let t: ObjectId = graph.tree(pos)?.into();
                                            tree_cache.insert(pos, t);
                                            t
                                        }
                                    };
                                    if bloom_active
                                        && let Some(path) = literal_path.as_deref()
                                        && !changes.has_cached_literal(t, path)
                                    {
                                        // Persistent `scan_seen` BitSet guarantees each
                                        // commit is scanned at most once across the walk.
                                        const MAX_BATCH: usize = 512;
                                        const MAX_SCAN: usize = 2048;
                                        let mut batch = Vec::with_capacity(MAX_BATCH);
                                        let mut seen_trees =
                                            crate::inspection::IdMap::<()>::default();
                                        let mut add_tree = |q: u32,
                                                            tree_cache: &mut HashMap<u32, ObjectId>,
                                                            batch: &mut Vec<ObjectId>| {
                                            if batch.len() >= MAX_BATCH {
                                                return;
                                            }
                                            let qt = match tree_cache.get(&q).copied() {
                                                Some(t) => t,
                                                None => match graph.tree(q) {
                                                    Ok(oid) => {
                                                        let t: ObjectId = oid.into();
                                                        tree_cache.insert(q, t);
                                                        t
                                                    }
                                                    Err(_) => return,
                                                },
                                            };
                                            if !changes.has_cached_literal(qt, path)
                                                && seen_trees.insert(qt, ()).is_none()
                                            {
                                                batch.push(qt);
                                            }
                                        };
                                        add_tree(pos, &mut tree_cache, &mut batch);
                                        for &pp in parent_slice {
                                            add_tree(pp, &mut tree_cache, &mut batch);
                                        }
                                        let mut scan_queue: Vec<u32> =
                                            Vec::with_capacity(MAX_SCAN.min(queue.len() + 2));
                                        for &pp in parent_slice {
                                            if scan_queue.len() >= MAX_SCAN {
                                                break;
                                            }
                                            if !scan_seen.contains(pp) {
                                                scan_queue.push(pp);
                                            }
                                        }
                                        for &(_, _, qpos) in &queue {
                                            if scan_queue.len() >= MAX_SCAN {
                                                break;
                                            }
                                            if !scan_seen.contains(qpos) {
                                                scan_queue.push(qpos);
                                            }
                                        }
                                        let mut steps = 0usize;
                                        while let Some(cur) = scan_queue.pop() {
                                            if batch.len() >= MAX_BATCH || steps >= MAX_SCAN {
                                                break;
                                            }
                                            if !scan_seen.insert(cur) || is_excluded(cur) {
                                                continue;
                                            }
                                            steps += 1;
                                            let ps = graph.parents(cur);
                                            if ps.is_empty() {
                                                continue;
                                            }
                                            if graph.unchanged(cur) {
                                                if !scan_seen.contains(ps[0]) {
                                                    scan_queue.push(ps[0]);
                                                }
                                                continue;
                                            }
                                            add_tree(cur, &mut tree_cache, &mut batch);
                                            let take =
                                                if options.first_parent { 1 } else { ps.len() };
                                            for &pp in &ps[..take] {
                                                add_tree(pp, &mut tree_cache, &mut batch);
                                            }
                                            if (ps.len() == 1 || options.first_parent)
                                                && !scan_seen.contains(ps[0])
                                            {
                                                scan_queue.push(ps[0]);
                                            }
                                        }
                                        if batch.len() >= 16 {
                                            changes.prefetch_literal_trees_batch(&batch, path);
                                        }
                                    }
                                    tree_opt = Some(t);
                                    t
                                }
                            };
                            let ptree = match tree_cache.get(&p).copied() {
                                Some(t) => t,
                                None => {
                                    let t: ObjectId = graph.tree(p)?.into();
                                    tree_cache.insert(p, t);
                                    t
                                }
                            };
                            changes.treesame(ptree, tree, &specs)?
                        };
                        let relevant = is_bottom(p) || !is_excluded(p);
                        if relevant {
                            relevant_count += 1;
                            differs_relevant |= !same;
                        } else {
                            differs_excluded |= !same;
                        }
                        if same && relevant {
                            pruned = Some(p);
                            break;
                        }
                    }
                    if let Some(p) = pruned {
                        (options.sparse_history, vec![p])
                    } else {
                        let differs = if relevant_count == 0 {
                            differs_excluded
                        } else {
                            differs_relevant
                        };
                        (differs || options.sparse_history, parent_slice.to_vec())
                    }
                };
                if show {
                    if track_edges {
                        shown_pos.push(pos);
                    }
                    ordered.push(ListedCommit {
                        time,
                        id: if defer_midpoint_ids {
                            null_id
                        } else {
                            graph.id(pos).into()
                        },
                        side: Side::Right,
                        equivalent: false,
                    });
                }
                for &p in &follow {
                    if !is_excluded(p) && seen.insert(p) {
                        queue.push((graph.time(p), Reverse(serial), p));
                        serial += 1;
                    }
                }
                if track_edges {
                    pos_edges.insert(pos, follow);
                }
            }
            let finished = if defer_midpoint_ids {
                ordered
            } else {
                walk.finish(ordered, selection, filter, &equivalent)?
            };
            if track_edges {
                // Keep `shown_pos` aligned with `finished` after `walk.finish`
                // (e.g. if `--no-merges` or `--grep` filtered any rows).
                if !defer_midpoint_ids && finished.len() != shown_pos.len() {
                    let kept: HashSet<ObjectId> = finished.iter().map(|c| c.id).collect();
                    shown_pos.retain(|&p| kept.contains(&ObjectId::from(graph.id(p))));
                }
                pos_bisect_state = Some((shown_pos, pos_edges, defer_midpoint_ids));
            }
            finished
        } else if reordered {
            let mut ordered = if options.order == Order::Default && !options.rewrite_merges() {
                candidates
            } else {
                let first_parent = options.orders_first_parents(walk.graph.len() > 0);
                walk.sort_order(candidates, options.order, first_parent)?
            };
            if simplify {
                let roots = tips.iter().map(|tip| tip.id);
                let named = explicit_exclusions.iter().copied().collect();
                let on_path: Option<HashSet<_>> = options
                    .ancestry_path
                    .then(|| ordered.iter().map(|entry| entry.id).collect());
                let graph_for_range = walk.graph.clone();
                let range = history_simplify::Range {
                    excluded: &|id| {
                        excluded.contains_id(&graph_for_range, id)
                            || on_path.as_ref().is_some_and(|kept| !kept.contains(&id))
                    },
                    bottoms: &named,
                };
                let decisions = history_simplify::simplify(
                    self,
                    options,
                    &options.paths,
                    roots.clone(),
                    &range,
                    |id| {
                        if let Some(pos) = walk.graph.position(id.oid()) {
                            walk.visit_row(pos)?;
                            let tree = walk.graph.tree(pos)?.into();
                            let raw_parents = walk.graph.parents(pos);
                            let bloom_unchanged = walk.bloom_active
                                && !raw_parents.is_empty()
                                && walk.graph.unchanged(pos);
                            let parent_ids = raw_parents
                                .iter()
                                .map(|&p| ObjectId::from(walk.graph.id(p)))
                                .collect();
                            Ok((tree, parent_ids, bloom_unchanged))
                        } else {
                            let node = walk.node(id)?;
                            Ok((node.tree, node.parents.clone(), false))
                        }
                    },
                    options.include_parents,
                )?;
                if direct_simplify {
                    // Traverse only the simplified DAG in newest-first order,
                    // avoiding a full pre-simplification walk of pruned branches.
                    let mut seen = HashSet::new();
                    let mut queue = BinaryHeap::new();
                    let mut serial = 0usize;
                    let mut push = |walk: &mut QueryWalk,
                                    queue: &mut BinaryHeap<_>,
                                    id: ObjectId|
                     -> Result<(), Error> {
                        if !decisions.contains_key(&id) || !seen.insert(id) {
                            return Ok(());
                        }
                        let (time, _) = walk.summary(id)?;
                        queue.push((time, Reverse(serial), id));
                        serial += 1;
                        Ok(())
                    };
                    for id in roots.clone() {
                        push(&mut walk, &mut queue, id)?;
                    }
                    while let Some((time, _, id)) = queue.pop() {
                        if let Some(step) = decisions.get(&id) {
                            if step.show {
                                ordered.push(ListedCommit {
                                    time,
                                    id,
                                    side: Side::Right,
                                    equivalent: false,
                                });
                            }
                            for &parent in &step.parents {
                                push(&mut walk, &mut queue, parent)?;
                            }
                        }
                    }
                } else {
                    let shown = history_simplify::selected(roots.clone(), &decisions);
                    if options.order == Order::Default
                        && !options.rewrite_merges()
                        && !options.include_parents
                        && !options.boundary
                        && !options.ancestry_path
                        && !ranged
                    {
                        // Nothing limits this walk, so Git reaches each commit
                        // through the parents that simplification kept.
                        let mut waiting: HashMap<_, _> = std::mem::take(&mut ordered)
                            .into_iter()
                            .map(|entry| (entry.id, entry))
                            .collect();
                        let mut queue = BTreeMap::new();
                        let mut next: Vec<_> = roots.collect();
                        loop {
                            // Newest first, then in the order they were reached.
                            for id in next.drain(..) {
                                if let Some(entry) = waiting.remove(&id) {
                                    queue.insert(
                                        (Reverse(entry.time), Reverse(waiting.len())),
                                        entry,
                                    );
                                }
                            }
                            let Some((_, entry)) = queue.pop_first() else {
                                break;
                            };
                            if let Some(step) = decisions.get(&entry.id) {
                                next.extend(&step.parents);
                            }
                            ordered.push(entry);
                        }
                    }
                    ordered.retain(|entry| shown.contains(&entry.id));
                }
                if options.include_parents || options.boundary {
                    for (&id, step) in decisions.iter().filter(|(_, step)| step.show) {
                        let mut kept = step.parents.clone();
                        if options.first_parent && options.include_parents && !options.boundary {
                            // The other parents of a merge stay, even if only
                            // another tip reaches them.
                            for mut parent in walk.parents_of(id, false)?.skip(1) {
                                while let Some(step) = decisions.get(&parent)
                                    && !step.show
                                    && let [next] = step.parents[..]
                                {
                                    parent = next;
                                }
                                if !kept.contains(&parent) {
                                    kept.push(parent);
                                }
                            }
                        }
                        parents.insert(id, kept);
                    }
                }
                if options.bisect.is_some() {
                    simplified_decisions = Some(decisions);
                }
            }
            walk.finish(ordered, selection, filter, &equivalent)?
        } else {
            walk.select(&tips, &excluded, selection, filter, &equivalent)?
        };
        let mut bisect = None;
        if let Some(mode) = options.bisect {
            bisect = if let Some((shown_pos, pos_edges, defer_midpoint_ids)) = &pos_bisect_state {
                walk.bisect_with_pos_edges(
                    &mut commits,
                    shown_pos,
                    pos_edges,
                    mode,
                    options.first_parent,
                    *defer_midpoint_ids,
                )?
            } else {
                walk.bisect(
                    &mut commits,
                    mode,
                    options.first_parent,
                    simplified_decisions.as_ref(),
                )?
            };
            if mode == BisectMode::All
                && let Some(result) = &mut bisect
            {
                let only: HashSet<ObjectId> = commits.iter().map(|c| c.id).collect();
                result.decorations =
                    self.log_decorations_for(crate::log_show::Decorate::Short, &only)?;
                for reference in self
                    .inner
                    .query_refs(|name| name.starts_with(b"refs/bisect/"), true)?
                    .into_iter()
                    .rev()
                {
                    if only.contains(&reference.oid.into()) {
                        result
                            .decorations
                            .entry(reference.oid.into())
                            .or_default()
                            .push(reference.name);
                    }
                }
            }
            commits.drain(..options.skip.min(commits.len()));
            if let Some(limit) = options.max_count {
                commits.truncate(limit);
            }
            if options.reverse {
                commits.reverse();
            }
        }
        if options.include_parents {
            for entry in &commits {
                if let std::collections::hash_map::Entry::Vacant(slot) = parents.entry(entry.id) {
                    slot.insert(walk.parents_of(entry.id, false)?.collect());
                }
            }
        }
        // Boundary commits follow the listing in its forward order; a
        // reversed listing prints them first, reversed.
        let boundary = if options.boundary {
            let forward: Vec<ObjectId> = if options.reverse {
                commits.iter().rev().map(|entry| entry.id).collect()
            } else {
                commits.iter().map(|entry| entry.id).collect()
            };
            let boundary = walk.boundary_of(&forward, &parents, options.order)?;
            if options.include_parents {
                for &id in &boundary {
                    if !options.first_parent
                        || excluded.contains_id(&walk.graph, id)
                        || walk.nodes.contains_key(&id)
                    {
                        if walk.graph.position(id.oid()).is_none() {
                            walk.node(id)?;
                        }
                        parents.insert(id, walk.parents_of(id, false)?.collect());
                    }
                }
            }
            boundary
        } else {
            Vec::new()
        };
        missing.append(&mut walk.missing_commits);
        let mut omitted = Vec::new();
        let objects = if options.objects {
            let compiled = options
                .filter
                .as_ref()
                .map(|filter| CompiledFilter::compile(self, filter))
                .transpose()?;
            let collect_omitted = options.filter_print_omitted && compiled.is_some();
            let paths = crate::pathspec::Pathspecs::with_attributes(&self.inner, &options.paths)?;
            let simple = paths.is_empty()
                && negative_objects.is_empty()
                && objects.is_empty()
                && options.missing == MissingAction::Error;
            let commits_only = simple
                && !collect_omitted
                && compiled.as_ref().and_then(|f| f.max_depth) == Some(0);
            let mut positive: Vec<_> = objects.into_iter().map(|object| (object, true)).collect();
            if commits_only {
                if options.in_commit_order {
                    walk.object_ends.resize(commits.len(), 0);
                }
            } else {
                for entry in &commits {
                    positive.push((
                        ListedObject {
                            kind: ObjectKind::Tree,
                            id: walk.tree(entry.id)?,
                            name: Vec::new(),
                        },
                        false,
                    ));
                }
            }
            let mut seen = HashSet::new();
            if simple {
                if !positive.is_empty() && !edges.is_empty() {
                    let trees = edges
                        .iter()
                        .rev()
                        .map(|&id| walk.tree(id))
                        .collect::<Result<Vec<_>, _>>()?;
                    seen.extend(trees.iter().copied());
                    // If every selected root is excluded, none of their
                    // contents can contribute, even at a different path.
                    if positive.iter().any(|(tree, _)| !seen.contains(&tree.id)) {
                        seen.clear();
                        let blobs = collect_omitted
                            || compiled.as_ref().and_then(|f| f.blob_limit) != Some(0);
                        walk.mark_boundary(trees, &mut seen, blobs)?;
                    }
                }
            } else {
                seen = excluded.to_hash_set(&walk.graph);
                let mut negative: Vec<_> = negative_objects
                    .into_iter()
                    .map(|object| (object, true))
                    .collect();
                for &id in &edges {
                    negative.push((
                        ListedObject {
                            kind: ObjectKind::Tree,
                            id: walk.tree(id)?,
                            name: Vec::new(),
                        },
                        false,
                    ));
                }
                walk.list_objects(
                    negative,
                    &mut seen,
                    None,
                    &paths,
                    &RevListOptions {
                        missing: options.missing,
                        ..Default::default()
                    },
                    &mut Vec::new(),
                    None,
                    None,
                )?;
            }
            std::thread::scope(|scope| {
                let mut job: Option<
                    std::thread::ScopedJoinHandle<'_, Result<Vec<ObjectId>, Error>>,
                > = None;
                let mut leaves = Vec::new();
                let mut remaining = Vec::new();
                let join =
                    |handle: std::thread::ScopedJoinHandle<'_, Result<Vec<ObjectId>, Error>>| {
                        handle
                            .join()
                            .map_err(|_| store_corrupt("object listing worker failed"))?
                    };
                let mut queue = |id| {
                    leaves.push(id);
                    if leaves.len() == 32_768 {
                        if let Some(previous) = job.take() {
                            remaining.extend(join(previous)?);
                        }
                        let db = self.inner.local_object_database()?;
                        let batch = std::mem::take(&mut leaves);
                        let io = crate::fsx::current_io_scope();
                        job = Some(std::thread::Builder::new().spawn_scoped(scope, move || {
                            let _guard = crate::fsx::enter_io_scope(io);
                            packed_leaves(db, batch)
                        })?);
                    }
                    Ok(())
                };
                let listed = walk.list_objects(
                    positive,
                    &mut seen,
                    compiled.as_ref(),
                    &paths,
                    options,
                    &mut missing,
                    collect_omitted.then_some(&mut omitted),
                    if simple
                        && (options.object_ids_only
                            || options.max_count.is_some()
                            || !edges.is_empty())
                    {
                        Some(&mut queue)
                    } else {
                        None
                    },
                );
                if let Some(previous) = job {
                    remaining.extend(join(previous)?);
                }
                let listed = listed?;
                if leaves.len() >= 256 {
                    remaining.extend(packed_leaves(self.inner.local_object_database()?, leaves)?);
                } else {
                    remaining.extend(leaves);
                }
                for id in remaining {
                    walk.check_blob(id)?;
                }
                Ok::<_, Error>(listed)
            })?
        } else {
            Vec::new()
        };
        match options.missing {
            MissingAction::AllowPromisor => {
                self.check_promised(&missing, limits)?;
                missing.clear();
            }
            MissingAction::AllowAny => missing.clear(),
            MissingAction::Print => {
                let mut seen = HashSet::new();
                missing.retain(|id| seen.insert(*id));
            }
            MissingAction::Error => {}
        }
        if !options.objects_edge && !options.objects_edge_aggressive {
            edges.clear();
        }
        // A midpoint names a single answer. Both range tips were
        // checked on entry. Never scan the pack index for every row
        // visited just to compute the weights (ADR 0002).
        if indexed_midpoint {
            if let Some(result) = &bisect {
                let (kind, data) = walk.objects.read(result.revision)?;
                let Some(pos) = graph.position(result.revision.oid()) else {
                    return Err(Error::Other(Box::new(StaleGraph)));
                };
                if kind != ObjectKind::Commit {
                    return Err(Error::Other(Box::new(StaleGraph)));
                }
                walk.check_row(pos, &data)?;
            }
        } else if walk.rows != 0 && !walk.graph.covered(&db, &walk.visited.set_positions())? {
            return Err(Error::Other(Box::new(StaleGraph)));
        }
        if !options.include_parents {
            parents.clear();
        }
        if options.object_type.is_some_and(|k| k != ObjectKind::Commit) {
            let explicit: HashSet<_> = tips.iter().map(|t| t.id).collect();
            commits.retain(|c| !options.filter_provided_objects && explicit.contains(&c.id));
        }
        if !omitted.is_empty() {
            let emitted: HashSet<ObjectId> = commits
                .iter()
                .map(|c| c.id)
                .chain(objects.iter().map(|o| o.id))
                .collect();
            let mut dedup = HashSet::new();
            omitted.retain(|id| !emitted.contains(id) && dedup.insert(*id));
        }
        // Finish positional CRC checks in the same session, before a
        // caller can observe either IDs or a partial total.
        let disk_usage = if options.disk_usage {
            let mut total = 0u64;
            for id in commits
                .iter()
                .map(|c| c.id)
                .chain(objects.iter().map(|o| o.id))
            {
                let size = match walk.objects.disk_size(id)? {
                    Some(size) => size,
                    None if id.is_empty_tree() => 0,
                    None => return Err(Error::MissingObject(id)),
                };
                total = total.saturating_add(size);
            }
            Some(total)
        } else {
            None
        };
        Ok(RevList {
            disk_usage,
            graph_warning: None,
            object_ends: walk.object_ends,
            missing_info: walk.missing_info,
            parents,
            bisect,
            commits,
            objects,
            boundary,
            edges,
            omitted,
            missing,
            side_counts: None,
        })
    }
}

#[cfg(test)]
pub(crate) use tests::{merge_chain, test_chain};

#[cfg(test)]
mod tests {
    use super::*;
    use crate::write::InitOptions;
    use std::io::Write;
    use std::path::Path;
    use std::process::{Command, Stdio};

    pub(crate) fn merge_chain(
        root: &Path,
        count: usize,
    ) -> Result<(Repository, Vec<ObjectId>), Box<dyn std::error::Error>> {
        test_chain(root, count, true)
    }

    pub(crate) fn test_chain(
        root: &Path,
        count: usize,
        merges: bool,
    ) -> Result<(Repository, Vec<ObjectId>), Box<dyn std::error::Error>> {
        let repo = crate::write::init(root, &InitOptions::default())?;
        let mut input = tempfile::tempfile()?;
        for i in 1..=count {
            let time = 1_000_000_000 + i;
            write!(
                input,
                "commit refs/heads/main\nmark :{i}\ncommitter Test <test@example.invalid> {time} +0000\ndata 2\nx\n",
            )?;
            if i > 1 {
                writeln!(input, "from :{}", i - 1)?;
            }
            if merges && i > 2 {
                writeln!(input, "merge :{}", i - 2)?;
            }
            writeln!(input)?;
        }
        use std::io::Seek;
        input.rewind()?;
        let result = Command::new("git")
            .current_dir(root)
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", root.join("no-global-config"))
            .env("GIT_CONFIG_COUNT", "0")
            .env_remove("GIT_DIR")
            .env_remove("GIT_WORK_TREE")
            .env_remove("GIT_INDEX_FILE")
            .env_remove("GIT_OBJECT_DIRECTORY")
            .env_remove("GIT_ALTERNATE_OBJECT_DIRECTORIES")
            .args(["fast-import", "--quiet", "--export-marks=marks"])
            .stdin(Stdio::from(input))
            .output()?;
        assert!(result.status.success(), "{result:?}");
        let ids = std::fs::read_to_string(root.join("marks"))?
            .lines()
            .enumerate()
            .map(|(i, line)| {
                let (mark, oid) = line.split_once(' ').ok_or("invalid fast-import marks")?;
                assert_eq!(mark, format!(":{}", i + 1));
                Ok(ObjectId::from_hex(oid.as_bytes())?)
            })
            .collect::<Result<Vec<_>, Box<dyn std::error::Error>>>()?;
        assert_eq!(ids.len(), count);
        Ok((repo, ids))
    }

    #[test]
    fn bitmap_object_counts_do_not_decode_commits_at_each_scale()
    -> Result<(), Box<dyn std::error::Error>> {
        for commits in [32, 64, 128] {
            let root = tempfile::tempdir()?;
            let (repo, _) = merge_chain(root.path(), commits)?;
            repo.repack(crate::maintenance::RepackOptions {
                all: true,
                delete: true,
                write_bitmap: true,
                ..Default::default()
            })?;
            let options = RevListOptions {
                all: true,
                objects: true,
                ..Default::default()
            };
            COMMITS_DECODED.with(|work| work.set(0));
            let expected = repo.rev_list(&[], &options, GraphLimits::default())?;
            let count = expected.commits.len() + expected.objects.len();
            assert_eq!(COMMITS_DECODED.with(std::cell::Cell::get), commits);
            COMMITS_DECODED.with(|work| work.set(0));
            assert_eq!(repo.bitmap_object_count(&[], &options)?, Some(count));
            assert_eq!(COMMITS_DECODED.with(std::cell::Cell::get), 0);
        }
        Ok(())
    }

    #[test]
    fn midx_bitmap_counts_and_lists_without_walking_at_each_scale()
    -> Result<(), Box<dyn std::error::Error>> {
        let mut work = Vec::new();
        for commits in [32, 64, 128] {
            let root = tempfile::tempdir()?;
            let (repo, _) = merge_chain(root.path(), commits)?;
            repo.repack(crate::maintenance::RepackOptions {
                all: true,
                delete: true,
                ..Default::default()
            })?;
            assert!(repo.write_multi_pack_index_with(
                &crate::maintenance::pack_plumbing::MidxWriteOptions {
                    bitmap: true,
                    preferred_pack: None,
                }
            )?);
            let objects = RevListOptions {
                all: true,
                objects: true,
                ..Default::default()
            };
            let walk = repo.rev_list(&[], &objects, GraphLimits::default())?;
            let total = walk.commits.len() + walk.objects.len();
            COMMITS_DECODED.with(|work| work.set(0));
            crate::store::bitmap::BITMAP_WORDS.set(0);
            assert_eq!(repo.bitmap_object_count(&[], &objects)?, Some(total));
            let words = crate::store::bitmap::BITMAP_WORDS.get();
            let commit_only = RevListOptions {
                all: true,
                ..Default::default()
            };
            assert_eq!(repo.bitmap_object_count(&[], &commit_only)?, Some(commits));
            let listed = repo
                .bitmap_objects(&[], &objects)?
                .ok_or("bitmap listing")?;
            assert_eq!(COMMITS_DECODED.with(std::cell::Cell::get), 0);
            let mut expected: Vec<_> = walk
                .commits
                .iter()
                .map(|entry| entry.id)
                .chain(walk.objects.iter().map(|entry| entry.id))
                .collect();
            let mut actual: Vec<_> = listed.iter().map(|&(_, id)| id).collect();
            expected.sort_unstable();
            actual.sort_unstable();
            assert_eq!(actual, expected);
            assert!(words < total, "{words} bitmap words for {total} objects");
            work.push(words);
        }
        eprintln!("MIDX bitmap words combined at n, 2n and 4n commits: {work:?}");
        for pair in work.windows(2) {
            assert!(pair[1] * 2 <= pair[0] * 5, "{work:?}");
        }
        Ok(())
    }

    #[test]
    fn alternate_walk_checks_coverage_without_decoding_history()
    -> Result<(), Box<dyn std::error::Error>> {
        use crate::maintenance::{CommitGraphOptions, SplitStrategy};
        for size in [32, 320] {
            let dir = tempfile::tempdir()?;
            let (source, ids) = merge_chain(dir.path(), size)?;
            let run = |args: &[&str]| -> Result<(), Box<dyn std::error::Error>> {
                let output = Command::new("git")
                    .current_dir(dir.path())
                    .env_remove("GIT_DIR")
                    .env_remove("GIT_WORK_TREE")
                    .env("GIT_CONFIG_GLOBAL", dir.path().join("no-global-config"))
                    .env("GIT_CONFIG_NOSYSTEM", "1")
                    .args(args)
                    .output()?;
                assert!(output.status.success(), "{output:?}");
                Ok(())
            };
            run(&["repack", "-ad"])?;
            run(&["clone", "-q", "--shared", "--bare", ".", "borrow.git"])?;
            let repo = Repository::discover(dir.path().join("borrow.git"))?;
            let walk = || -> Result<usize, Box<dyn std::error::Error>> {
                COMMITS_DECODED.set(0);
                let list = repo.rev_list(
                    &[BStr::new(b"main")],
                    &RevListOptions {
                        max_count: Some(size / 2),
                        ..Default::default()
                    },
                    GraphLimits::default(),
                )?;
                assert!(
                    list.commits
                        .iter()
                        .map(|c| c.id)
                        .eq(ids.iter().rev().copied().take(size / 2))
                );
                Ok(COMMITS_DECODED.get())
            };
            assert!(walk()? >= size / 2);
            source.write_commit_graph()?;
            assert_eq!(walk()?, 0);
            let path = dir.path().join(".git/objects/info/commit-graph");
            let local = dir.path().join("borrow.git/objects/info/commit-graph");
            std::fs::write(&local, b"broken")?;
            assert!(walk()? >= size / 2, "corrupt local graph was bypassed");
            std::fs::remove_file(local)?;
            std::fs::remove_file(path)?;
            source.write_commit_graph_with(&CommitGraphOptions {
                split: Some(SplitStrategy::NoMerge),
                ..Default::default()
            })?;
            assert_eq!(walk()?, 0);

            // Retain the tip in its own pack, but remove every parent from
            // the alternate without changing the valid split graph.
            let tip = dir.path().join("tip");
            std::fs::write(&tip, format!("{}\n", ids.last().ok_or("empty history")?))?;
            let output = Command::new("git")
                .current_dir(dir.path())
                .env_remove("GIT_DIR")
                .env_remove("GIT_WORK_TREE")
                .args(["pack-objects", "borrow.git/objects/pack/pack"])
                .stdin(std::fs::File::open(tip)?)
                .output()?;
            assert!(output.status.success(), "{output:?}");
            std::fs::rename(
                dir.path().join(".git/objects/pack"),
                dir.path().join("retired"),
            )?;
            run(&["-C", "borrow.git", "cat-file", "-e", "main"])?;
            let reopened = Repository::discover(dir.path().join("borrow.git"))?;
            let Err(error) = reopened.rev_list(
                &[BStr::new(b"main")],
                &RevListOptions {
                    max_count: Some(size / 2),
                    ..Default::default()
                },
                GraphLimits::default(),
            ) else {
                return Err("listed a missing alternate ancestor from graph alone".into());
            };
            assert!(
                error.to_string().contains(&ids[size - 2].to_string()),
                "{error}"
            );
        }
        Ok(())
    }

    #[test]
    fn graph_walk_decodes_only_uncovered_commits() -> Result<(), Box<dyn std::error::Error>> {
        use crate::maintenance::{CommitGraphOptions, SplitStrategy};
        for size in [16, 64, 256, 4608] {
            let dir = tempfile::tempdir()?;
            let (repo, ids) = merge_chain(dir.path(), size)?;
            let run = |expected| -> Result<(), Box<dyn std::error::Error>> {
                COMMITS_DECODED.set(0);
                let list = repo.rev_list(
                    &[BStr::new(b"main")],
                    &RevListOptions::default(),
                    GraphLimits::default(),
                )?;
                assert!(
                    list.commits
                        .iter()
                        .map(|c| c.id)
                        .eq(ids.iter().rev().copied())
                );
                assert_eq!(COMMITS_DECODED.get(), expected);
                Ok(())
            };
            run(size)?;
            // Publish a graph with only a prefix, then a second layer.
            let set_tip = |i: usize| -> Result<(), Box<dyn std::error::Error>> {
                let out = Command::new("git")
                    .current_dir(dir.path())
                    .env_remove("GIT_DIR")
                    .env_remove("GIT_WORK_TREE")
                    .env("GIT_CONFIG_NOSYSTEM", "1")
                    .env("GIT_CONFIG_GLOBAL", dir.path().join("no-global-config"))
                    .args(["update-ref", "refs/heads/main", &ids[i].to_string()])
                    .output()?;
                assert!(out.status.success(), "{out:?}");
                Ok(())
            };
            set_tip(size - 3)?;
            let options = CommitGraphOptions {
                split: Some(SplitStrategy::NoMerge),
                ..Default::default()
            };
            repo.write_commit_graph_with(&options)?;
            set_tip(size - 1)?;
            run(2)?;
            // The tip and its first parent lie outside the graph. Their
            // overlapping parent sets must not force a full listing.
            for (options, expected) in [
                (RevListOptions::default(), size),
                (
                    RevListOptions {
                        merges: true,
                        ..Default::default()
                    },
                    size - 2,
                ),
                (
                    RevListOptions {
                        first_parent: true,
                        ..Default::default()
                    },
                    size,
                ),
            ] {
                COMMITS_DECODED.set(0);
                assert_eq!(
                    repo.rev_list_count(&[BStr::new(b"main")], &options, GraphLimits::default())?,
                    Some(expected)
                );
                assert_eq!(COMMITS_DECODED.get(), 2, "size={size}");
            }
            repo.write_commit_graph_with(&options)?;
            run(0)?;
            for limits in [
                GraphLimits {
                    max_commits: size - 1,
                    ..GraphLimits::default()
                },
                GraphLimits {
                    max_parent_links: 2 * size - 4,
                    ..GraphLimits::default()
                },
            ] {
                assert!(matches!(
                    repo.rev_list(&[BStr::new(b"main")], &RevListOptions::default(), limits),
                    Err(Error::GraphLimit { .. })
                ));
            }
            std::fs::OpenOptions::new()
                .append(true)
                .open(dir.path().join(".git/config"))?
                .write_all(b"\n[core]\ncommitGraph = false\n")?;
            let disabled = Repository::discover(dir.path())?;
            COMMITS_DECODED.set(0);
            disabled.rev_list(
                &[BStr::new(b"main")],
                &RevListOptions::default(),
                GraphLimits::default(),
            )?;
            assert_eq!(COMMITS_DECODED.get(), size);
        }
        Ok(())
    }

    #[test]
    fn revision_walk_decodes_each_commit_once_for_shared_ancestry()
    -> Result<(), Box<dyn std::error::Error>> {
        let root = tempfile::tempdir()?;
        let (repo, ids) = merge_chain(root.path(), 1000)?;
        for size in [10, 100, 1000] {
            let limits = GraphLimits {
                max_commits: size,
                max_parent_links: 2 * size,
            };
            let mut walk = QueryWalk::new(&repo, limits)?;
            assert_eq!(
                walk.reachable(ids[size - 2..size].iter().copied())?.len(),
                size
            );
            assert_eq!(walk.ordered(ids[size - 1])?.len(), size);
            assert_eq!(walk.nodes.len(), size);
            assert_eq!(walk.edges, 2 * size - 3);
            eprintln!(
                "{size} commits used {} decodes and {} parent links",
                walk.nodes.len(),
                walk.edges
            );
        }
        Ok(())
    }
}
