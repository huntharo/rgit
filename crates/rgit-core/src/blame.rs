//! Attribute lines by carrying matching spans back through their commit parents.

use std::collections::VecDeque;
#[cfg(unix)]
use std::sync::mpsc;
use std::{
    cmp::Reverse,
    collections::{BinaryHeap, HashMap, HashSet},
    hash::{BuildHasherDefault, Hasher},
    ops::{Range, RangeInclusive},
    sync::{
        Arc, Weak,
        atomic::{AtomicBool, AtomicUsize, Ordering::Relaxed},
    },
};

/// Fast non-cryptographic hasher for internal blame lookup tables.
#[derive(Default)]
struct FxHasher(u64);

impl FxHasher {
    const K: u64 = 0x517c_c1b7_2722_0a95;

    #[inline]
    fn add_word(&mut self, word: u64) {
        self.0 = (self.0.rotate_left(5) ^ word).wrapping_mul(Self::K);
    }
}

impl Hasher for FxHasher {
    #[inline]
    fn finish(&self) -> u64 {
        self.0
    }

    #[inline]
    fn write(&mut self, bytes: &[u8]) {
        let (chunks, rem) = bytes.as_chunks::<8>();
        for chunk in chunks {
            self.add_word(u64::from_ne_bytes(*chunk));
        }
        if !rem.is_empty() {
            let mut tail = 0u64;
            for (i, &b) in rem.iter().enumerate() {
                tail |= u64::from(b) << (i * 8);
            }
            self.add_word(tail);
        }
    }

    #[inline]
    fn write_u32(&mut self, i: u32) {
        self.add_word(u64::from(i));
    }

    #[inline]
    fn write_u64(&mut self, i: u64) {
        self.add_word(i);
    }

    #[inline]
    fn write_usize(&mut self, i: usize) {
        self.add_word(i as u64);
    }
}

type FxHashMap<K, V> = HashMap<K, V, BuildHasherDefault<FxHasher>>;

#[cfg(test)]
thread_local! {
    static ZERO_OVERLAP_SKIPS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    static PREFETCHED_BLOB_HITS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

#[cfg(test)]
pub(crate) fn blame_perf_counters() -> (usize, usize) {
    (ZERO_OVERLAP_SKIPS.get(), PREFETCHED_BLOB_HITS.get())
}

#[cfg(test)]
pub(crate) fn reset_blame_perf_counters() {
    ZERO_OVERLAP_SKIPS.set(0);
    PREFETCHED_BLOB_HITS.set(0);
}

use rgit_kernel::tree::TreeMode;
use similar::DiffOp;

use crate::{
    BStr, Error, GraphLimits, ObjectId, ObjectKind, Repository,
    diff::WorktreeRead,
    diff_options::{DiffAlgorithm, alignment::align_ids},
    history_filter::LogGraph,
    inspection::{
        IdMap, InspectionObjects, decode_tree, read_tree_mode, store_corrupt, validate_path,
    },
    log_show::Commit,
    store::commit_graph::{BitSet, WalkGraph},
};

pub struct Blame {
    pub origins: Vec<Origin>,
    pub lines: Vec<Line>,
}

pub struct Origin {
    pub id: ObjectId,
    pub path: Vec<u8>,
    pub commit: Option<Vec<u8>>,
    pub boundary: bool,
    /// An explicit range boundary is still shown with --root.
    pub range_boundary: bool,
    pub previous: Option<(ObjectId, Vec<u8>)>,
    /// For the synthetic uncommitted origin, the `--contents` source label.
    /// `None` means the tracked worktree file.
    pub contents: Option<Vec<u8>>,
}

pub struct Line {
    pub origin: usize,
    pub original: usize,
    pub final_number: usize,
    pub text: Vec<u8>,
    /// The line passed through an ignored revision to an older commit.
    pub ignored: bool,
    /// An ignored revision changed the line and no older line resembled it.
    pub unblamable: bool,
}

/// Replacement final contents, as `blame --contents <file>`.
pub struct Contents {
    pub data: Vec<u8>,
    /// Shown in the synthetic summary, normally the user-supplied file name.
    pub label: Vec<u8>,
}

/// Attribution controls beyond the plain line-diff walk.
#[derive(Default)]
pub struct BlameOptions {
    /// Follow lines from the start of the range toward its tip.
    pub reverse: bool,
    pub first_parent: bool,
    pub range: Option<RangeInclusive<usize>>,
    /// Commits whose changes are attributed to their first parent instead.
    pub ignore_revs: HashSet<ObjectId>,
    /// `-w`: compare lines with all whitespace removed.
    pub ignore_whitespace: bool,
    /// `-M[<num>]`: minimum alphanumeric bytes in a block moved within a file.
    pub moves: Option<usize>,
    /// `-C[<num>]` given 1-3 times, with the minimum alphanumeric bytes.
    pub copies: Option<(u8, usize)>,
    pub contents: Option<Contents>,
    /// The line alignment, from `--diff-algorithm`, `--minimal` or
    /// `diff.algorithm`.
    pub diff_algorithm: crate::diff_options::DiffAlgorithm,
    /// `--no-textconv`: blame raw blob bytes even where a text conversion
    /// driver is configured. rgit never runs a textconv program.
    pub no_textconv: bool,
}

/// Default `-M` threshold, in alphanumeric bytes.
pub const DEFAULT_MOVE_SCORE: usize = 20;
/// Default `-C` threshold, in alphanumeric bytes.
pub const DEFAULT_COPY_SCORE: usize = 40;

const IGNORED: u8 = 1;
const UNBLAMABLE: u8 = 2;
const MAX_COPY_SOURCES: usize = 262_144;
const BLOCK_WORK_LIMIT: usize = 64_000_000;
/// Readers resolving one look-ahead batch of tree paths.
#[cfg(unix)]
const BATCH_WORKERS: usize = 4;
/// Root trees in one look-ahead batch. Batches double up to this size, so a
/// walk that ends early has read at most a constant factor too much.
#[cfg(unix)]
const MAX_BATCH: usize = 16 * 1024;
/// Upper bound on prefetched raw blob bytes buffered in the background pipeline.
#[cfg(any(unix, test))]
const MAX_PREFETCH_BYTES: usize = 32 * 1024 * 1024;
/// Upper bound on raw candidate blob bytes retained across `-C` copy detection
/// rounds and adjacent commits.
const MAX_COPY_BLOB_CACHE_BYTES: usize = 32 * 1024 * 1024;

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
enum FileKind {
    Regular,
    Symlink,
}

#[derive(Clone, Copy)]
enum ParentEntry {
    SameKind(ObjectId),
    TypeChange,
    Absent,
}

#[derive(Clone, PartialEq, Eq, Hash)]
struct Source {
    commit: ObjectId,
    path: Arc<[u8]>,
}

struct Revision {
    tree: ObjectId,
    first_parent: Option<ObjectId>,
    extra_parents: Option<Box<[ObjectId]>>,
    time: i64,
    graph_pos: Option<u32>,
}

impl Revision {
    fn from_parents(
        tree: ObjectId,
        parents: Vec<ObjectId>,
        time: i64,
        graph_pos: Option<u32>,
    ) -> Self {
        let mut iter = parents.into_iter();
        let first_parent = iter.next();
        let rest: Vec<ObjectId> = iter.collect();
        let extra_parents = (!rest.is_empty()).then(|| rest.into_boxed_slice());
        Self {
            tree,
            first_parent,
            extra_parents,
            time,
            graph_pos,
        }
    }

    fn single_parent(&self) -> Option<ObjectId> {
        match (self.first_parent, &self.extra_parents) {
            (Some(parent), None) => Some(parent),
            _ => None,
        }
    }

    fn parents_iter(&self) -> impl Iterator<Item = ObjectId> + '_ {
        self.first_parent.into_iter().chain(
            self.extra_parents
                .iter()
                .flat_map(|rest| rest.iter().copied()),
        )
    }

    fn parents_vec(&self, first_only: bool) -> Vec<ObjectId> {
        if first_only {
            self.first_parent.into_iter().collect()
        } else {
            self.parents_iter().collect()
        }
    }
}

/// One version of a blamed file, split into lines with interned keys.
struct File {
    id: ObjectId,
    data: Vec<u8>,
    /// Where each line starts, followed by the length of `data`.
    starts: Vec<u32>,
    /// Equal keys mean equal lines, across every version in one blame.
    keys: Vec<u32>,
    live: Arc<AtomicUsize>,
}

impl File {
    fn len(&self) -> usize {
        self.keys.len()
    }

    fn line(&self, i: usize) -> &[u8] {
        &self.data[self.starts[i] as usize..self.starts[i + 1] as usize]
    }

    fn lines(&self, count: usize) -> Vec<&[u8]> {
        (0..count).map(|i| self.line(i)).collect()
    }
}

impl Drop for File {
    fn drop(&mut self) {
        self.live.fetch_sub(self.data.len(), Relaxed);
    }
}

/// Interns lines so that comparing two versions compares integers.
#[derive(Default)]
struct LineKeys {
    whitespace: bool,
    ids: FxHashMap<Vec<u8>, u32>,
    /// Zeroed between alignments, with one slot for each key.
    counts: Vec<[u32; 2]>,
    /// Bytes held by the versions that are still in memory.
    live: Arc<AtomicUsize>,
    /// Reusable buffer for `-w` whitespace stripping without per-line heap allocs.
    strip_buf: Vec<u8>,
}

#[inline]
fn strip_whitespace_into(line: &[u8], out: &mut Vec<u8>) {
    out.clear();
    for &byte in line {
        if !crate::diff_options::is_space(byte) {
            out.push(byte);
        }
    }
}

fn common_prefix(a: &[u8], b: &[u8]) -> usize {
    const BLOCK: usize = 64;
    let (a_blocks, b_blocks) = (a.as_chunks::<BLOCK>().0, b.as_chunks::<BLOCK>().0);
    let blocks = a_blocks
        .iter()
        .zip(b_blocks)
        .take_while(|(a, b)| a == b)
        .count()
        * BLOCK;
    let rest = a[blocks..].iter().zip(&b[blocks..]);
    blocks + rest.take_while(|(a, b)| a == b).count()
}

fn common_suffix(a: &[u8], b: &[u8]) -> usize {
    const BLOCK: usize = 64;
    let blocks = a
        .rchunks_exact(BLOCK)
        .zip(b.rchunks_exact(BLOCK))
        .take_while(|(a, b)| a == b)
        .count()
        * BLOCK;
    let rest = a[..a.len() - blocks]
        .iter()
        .rev()
        .zip(b[..b.len() - blocks].iter().rev());
    blocks + rest.take_while(|(a, b)| a == b).count()
}

impl LineKeys {
    fn new(whitespace: bool) -> Self {
        Self {
            whitespace,
            ..Self::default()
        }
    }

    /// Split `data` into lines. Neighbouring versions share most of their
    /// bytes, so lines in a prefix or suffix equal to `near` reuse its
    /// boundaries and keys. Only the lines in between are hashed.
    fn file(&mut self, id: ObjectId, data: Vec<u8>, near: Option<&File>) -> Result<File, Error> {
        if u32::try_from(data.len()).is_err() {
            return Err(store_corrupt("Blame content limit exceeded"));
        }
        let mut starts = Vec::new();
        let mut keys = Vec::new();
        let mut middle = 0..data.len();
        let mut tail = None;
        if let Some(near) = near {
            // Whole lines only. The last line may lack its newline and
            // continue in the other version.
            let shared = common_prefix(&near.data, &data);
            let mut head = near.starts.partition_point(|&at| at as usize <= shared) - 1;
            if head > 0 && data[near.starts[head] as usize - 1] != b'\n' {
                head -= 1;
            }
            let begin = near.starts[head] as usize;
            starts.reserve(near.starts.len() + 16);
            keys.reserve(near.keys.len() + 16);
            starts.extend_from_slice(&near.starts[..head]);
            keys.extend_from_slice(&near.keys[..head]);
            let shared = common_suffix(&near.data[begin..], &data[begin..]);
            // The newline before the first shared line is shared as well.
            let cut = near.data.len() - shared;
            let first = near.starts.partition_point(|&at| at as usize <= cut);
            let end = near
                .starts
                .get(first)
                .map_or(near.data.len(), |&at| at as usize);
            middle = begin..data.len() - (near.data.len() - end);
            tail = (first < near.len()).then_some((near, first));
        }
        let mut at = middle.start;
        // Between two distant edits most lines still match `near`. Follow it
        // with a cursor and hash only the lines that differ.
        let mut cursor = keys.len();
        for line in data[middle].split_inclusive(|&b| b == b'\n') {
            starts.push(at as u32);
            at += line.len();
            if let Some(near) = near
                && cursor < near.len()
                && near.line(cursor) == line
            {
                keys.push(near.keys[cursor]);
                cursor += 1;
                continue;
            }
            let key = self.key(line);
            keys.push(key);
            if let Some(near) = near {
                const RESYNC: usize = 32;
                let ahead = near.keys[cursor.min(near.len())..].iter().take(RESYNC);
                if let Some(skip) = ahead.into_iter().position(|&other| other == key) {
                    cursor += skip + 1;
                }
            }
        }
        if let Some((near, first)) = tail {
            let from = near.starts[first];
            let delta = (at as u32).wrapping_sub(from);
            if delta == 0 {
                starts.extend_from_slice(&near.starts[first..near.len()]);
            } else {
                starts.extend(
                    near.starts[first..near.len()]
                        .iter()
                        .map(|&s| s.wrapping_add(delta)),
                );
            }
            keys.extend_from_slice(&near.keys[first..]);
        }
        starts.push(data.len() as u32);
        if keys.len() > 1_000_000 {
            return Err(store_corrupt("Blame line count limit exceeded"));
        }
        self.live.fetch_add(data.len(), Relaxed);
        Ok(File {
            id,
            data,
            starts,
            keys,
            live: Arc::clone(&self.live),
        })
    }

    fn key(&mut self, line: &[u8]) -> u32 {
        if self.whitespace {
            strip_whitespace_into(line, &mut self.strip_buf);
            if let Some(&key) = self.ids.get(self.strip_buf.as_slice()) {
                return key;
            }
            let key = self.ids.len() as u32;
            self.ids.insert(self.strip_buf.clone(), key);
            self.counts.push([0; 2]);
            return key;
        }
        if let Some(&key) = self.ids.get(line) {
            return key;
        }
        let key = self.ids.len() as u32;
        self.ids.insert(line.to_vec(), key);
        self.counts.push([0; 2]);
        key
    }
}

/// One version of the file and the claims to explain there.
type Step = (Source, FileKind, Arc<File>, Vec<Claim>);

/// Files whose claims have not reached their origin, newest commit first.
/// Several children can pass lines to one version of a file. Taking
/// children before parents joins those claims, so that the shared history
/// below is walked once rather than once per branch.
#[derive(Default)]
struct Pending {
    order: BinaryHeap<(Rank, usize)>,
    entries: Vec<Option<Step>>,
    index: FxHashMap<Source, usize>,
}

/// Topological level, then commit time. A commit outside the commit-graph
/// cannot be an ancestor of one inside it and ranks above them all.
type Rank = (u64, i64);

impl Pending {
    fn push(
        &mut self,
        rank: Rank,
        source: Source,
        kind: FileKind,
        file: Arc<File>,
        mut claims: Vec<Claim>,
    ) {
        let mut last = None;
        for claim in &mut claims {
            claim.first = last.is_none_or(|last| !claim.follows(last));
            last = Some(*claim);
        }
        if claims.is_empty() {
            return;
        }
        if let Some(&at) = self.index.get(&source)
            && let Some((_, _, _, waiting)) = &mut self.entries[at]
        {
            waiting.extend(claims);
            return;
        }
        let at = self.entries.len();
        self.index.insert(source.clone(), at);
        self.entries.push(Some((source, kind, file, claims)));
        self.order.push((rank, at));
    }

    fn pop(&mut self) -> Option<Step> {
        let (_, at) = self.order.pop()?;
        let entry = self.entries[at].take()?;
        self.index.remove(&entry.0);
        if self.order.is_empty() {
            self.entries.clear();
        }
        Some(entry)
    }

    fn next_rank(&self) -> Option<Rank> {
        self.order.peek().map(|&(rank, _)| rank)
    }
}

/// A claim follows one final line back through history.
#[derive(Clone, Copy)]
struct Claim {
    /// The line of the file currently held responsible.
    line: u32,
    destination: u32,
    /// Starts a run of its own. Git never joins two runs that reached a
    /// version separately, even where they meet again, and it looks for the
    /// source of moved lines one run at a time.
    first: bool,
}

impl Claim {
    fn at(self, line: usize) -> Self {
        Self {
            line: line as u32,
            ..self
        }
    }

    fn follows(self, last: Self) -> bool {
        !self.first && (self.line, self.destination) == (last.line + 1, last.destination + 1)
    }
}

/// Reads one of several candidate sources for moved lines.
type Load<'a> = dyn FnMut(&mut LineKeys, usize) -> Result<Arc<File>, Error> + 'a;

/// A source that explains moved lines, by position, and their claims.
type Moved = (usize, Arc<File>, Vec<Claim>);

struct Walk<'a> {
    options: &'a BlameOptions,
    lines: LineKeys,
    marks: Vec<u8>,
    first: usize,
    block_work: usize,
}

/// Whether `claims` contains at least one contiguous run with alphanumeric
/// score `>= threshold`. Avoids expensive tree scans (`copy_sources`) and
/// move/copy setup when no remaining run can possibly qualify.
fn has_viable_run(file: &File, claims: &mut [Claim], threshold: usize) -> bool {
    if claims.is_empty() {
        return false;
    }
    if threshold == 0 {
        return true;
    }
    claims.sort_unstable_by_key(|claim| claim.destination);
    let mut run_score = 0usize;
    for i in 0..claims.len() {
        if i > 0 && !claims[i].follows(claims[i - 1]) {
            run_score = 0;
        }
        let line = file.line(claims[i].line as usize);
        run_score += line.iter().filter(|b| b.is_ascii_alphanumeric()).count();
        if run_score >= threshold {
            return true;
        }
    }
    false
}

/// Bounded FIFO cache of raw candidate blob bytes retained across `-C` copy
/// rounds and adjacent commits so repeated blobs are not re-inflated.
#[derive(Default)]
struct CopyBlobCache {
    map: IdMap<Arc<[u8]>>,
    order: VecDeque<ObjectId>,
    bytes: usize,
}

impl CopyBlobCache {
    fn get(&self, id: &ObjectId) -> Option<&Arc<[u8]>> {
        self.map.get(id)
    }

    fn insert(&mut self, id: ObjectId, data: Arc<[u8]>) {
        let len = data.len();
        if len > MAX_COPY_BLOB_CACHE_BYTES / 4 || self.map.contains_key(&id) {
            return;
        }
        while self.bytes.saturating_add(len) > MAX_COPY_BLOB_CACHE_BYTES {
            let Some(oldest) = self.order.pop_front() else {
                break;
            };
            if let Some(evicted) = self.map.remove(&oldest) {
                self.bytes = self.bytes.saturating_sub(evicted.len());
            }
        }
        self.bytes = self.bytes.saturating_add(len);
        self.map.insert(id, data);
        self.order.push_back(id);
    }
}

/// A copy candidate blob that passed exact contiguous-run score screening
/// without interning any of its lines into `LineKeys::ids`.
struct ScreenedCandidate {
    data: Arc<[u8]>,
    starts: Vec<u32>,
    matched: Vec<(u32, u32)>,
}

/// Screen a raw candidate blob against `wanted_map` without interning any
/// lines into `LineKeys::ids`. Returns `Ok(None)` immediately when no active
/// run can reach `threshold`.
#[allow(clippy::too_many_arguments)]
fn screen_copy_blob(
    data: Arc<[u8]>,
    whitespace: bool,
    wanted_map: &FxHashMap<Vec<u8>, u32>,
    key_to_dense: &FxHashMap<u32, usize>,
    runs: &[Range<usize>],
    dense_of_claim: &[usize],
    score: &[usize],
    threshold: usize,
    strip_buf: &mut Vec<u8>,
    present: &mut [u32],
) -> Result<Option<ScreenedCandidate>, Error> {
    if u32::try_from(data.len()).is_err() {
        return Err(store_corrupt("Blame content limit exceeded"));
    }
    let mut matched: Vec<(u32, u32)> = Vec::new();
    let mut line_count = 0usize;
    for line in data.split_inclusive(|&b| b == b'\n') {
        line_count += 1;
        if line_count > 1_000_000 {
            return Err(store_corrupt("Blame line count limit exceeded"));
        }
        let found = if whitespace {
            strip_whitespace_into(line, strip_buf);
            wanted_map.get(strip_buf.as_slice())
        } else {
            wanted_map.get(line)
        };
        if let Some(&key) = found {
            matched.push(((line_count - 1) as u32, key));
            present[key_to_dense[&key]] += 1;
        }
    }
    if matched.is_empty() {
        return Ok(None);
    }
    let mut viable = threshold == 0;
    if !viable {
        for run in runs {
            let mut cur = 0usize;
            for idx in run.clone() {
                if present[dense_of_claim[idx]] > 0 {
                    cur += score[idx];
                    if cur >= threshold {
                        viable = true;
                        break;
                    }
                } else {
                    cur = 0;
                }
            }
            if viable {
                break;
            }
        }
    }
    for &(_, key) in &matched {
        present[key_to_dense[&key]] = 0;
    }
    if !viable {
        return Ok(None);
    }
    let mut starts = Vec::with_capacity(line_count + 1);
    let mut at = 0usize;
    for line in data.split_inclusive(|&b| b == b'\n') {
        starts.push(at as u32);
        at += line.len();
    }
    starts.push(data.len() as u32);
    Ok(Some(ScreenedCandidate {
        data,
        starts,
        matched,
    }))
}

impl Walk<'_> {
    fn mark(&mut self, destination: usize, flag: u8) {
        self.marks[destination - self.first] |= flag;
    }

    /// Pass claims that a line diff can explain.
    fn pass(&mut self, previous: &File, file: &File, claims: &mut Vec<Claim>) -> Vec<Claim> {
        self.pass_impl(previous, file, claims, false).0
    }

    /// Pass claims explained by a line diff, optionally returning the computed
    /// diff ops so ignored-revision fuzzy matching reuses them without running
    /// a second alignment.
    fn pass_impl(
        &mut self,
        previous: &File,
        file: &File,
        claims: &mut Vec<Claim>,
        keep_ops: bool,
    ) -> (Vec<Claim>, Option<Vec<DiffOp>>) {
        if claims.is_empty() {
            return (Vec::new(), None);
        }
        let fixed = fixed_tail(previous, file, 0..file.len());
        let (a, b) = (previous.len() - fixed, file.len() - fixed);
        // For Myers/Minimal, `search` only marks lines inside `[prefix..end]`
        // and `compact` can only slide a hunk across lines whose keys appear
        // inside the changed middle. When no live claim touches that safely
        // widened window, every claim maps identically without running Myers
        // or building line slice tables.
        if matches!(
            self.options.diff_algorithm,
            DiffAlgorithm::Myers | DiffAlgorithm::Minimal
        ) {
            let old_keys = &previous.keys[..a];
            let new_keys = &file.keys[..b];
            let prefix = old_keys
                .iter()
                .zip(new_keys)
                .take_while(|(x, y)| x == y)
                .count();
            let suffix = old_keys[prefix..]
                .iter()
                .rev()
                .zip(new_keys[prefix..].iter().rev())
                .take_while(|(x, y)| x == y)
                .count();
            let (old_end, new_end) = (a - suffix, b - suffix);
            if !claims
                .iter()
                .any(|claim| (prefix..new_end).contains(&(claim.line as usize)))
            {
                let old_mid = &old_keys[prefix..old_end];
                let new_mid = &new_keys[prefix..new_end];
                let counts = &mut self.lines.counts;
                for &k in old_mid {
                    counts[k as usize][0] = 1;
                }
                for &k in new_mid {
                    counts[k as usize][1] = 1;
                }
                let mut safe_prefix = prefix;
                while safe_prefix > 0 {
                    let c = counts[new_keys[safe_prefix - 1] as usize];
                    if c[0] == 0 && c[1] == 0 {
                        break;
                    }
                    safe_prefix -= 1;
                }
                let mut safe_new_end = new_end;
                while safe_new_end < b {
                    let c = counts[new_keys[safe_new_end] as usize];
                    if c[0] == 0 && c[1] == 0 {
                        break;
                    }
                    safe_new_end += 1;
                }
                for &k in old_mid {
                    counts[k as usize][0] = 0;
                }
                for &k in new_mid {
                    counts[k as usize][1] = 0;
                }
                if !claims
                    .iter()
                    .any(|claim| (safe_prefix..safe_new_end).contains(&(claim.line as usize)))
                {
                    #[cfg(test)]
                    ZERO_OVERLAP_SKIPS.set(ZERO_OVERLAP_SKIPS.get() + 1);
                    let tail_delta = previous.len() as isize - file.len() as isize;
                    let mut passed = Vec::with_capacity(claims.len());
                    for claim in claims.drain(..) {
                        let line = claim.line as usize;
                        let parent_line = if line < safe_prefix {
                            line
                        } else {
                            (line as isize + tail_delta) as usize
                        };
                        passed.push(claim.at(parent_line));
                    }
                    return (passed, None);
                }
            }
        }
        let text = [previous.lines(a), file.lines(b)];
        let ops = align_ids(
            &previous.keys[..a],
            &file.keys[..b],
            &mut self.lines.counts,
            self.options.diff_algorithm,
            &[],
            Some([&text[0], &text[1]]),
        );
        let mut passed = Vec::with_capacity(claims.len());
        let mut op_idx = 0usize;
        let mut prev_line = 0usize;
        claims.retain(|claim| {
            let line = claim.line as usize;
            if line >= b {
                passed.push(claim.at(a + (line - b)));
                return false;
            }
            if line < prev_line {
                op_idx = ops.partition_point(|op| op.new_range().end <= line);
            } else {
                while op_idx < ops.len() && ops[op_idx].new_range().end <= line {
                    op_idx += 1;
                }
            }
            prev_line = line;
            if let Some(DiffOp::Equal {
                old_index,
                new_index,
                len,
            }) = ops.get(op_idx)
                && line >= *new_index
                && line < *new_index + *len
            {
                passed.push(claim.at(*old_index + (line - *new_index)));
                false
            } else {
                true
            }
        });
        let saved = (keep_ops && !claims.is_empty()).then_some(ops);
        (passed, saved)
    }

    /// Pass claims whose lines moved within the file. This comes after every
    /// parent has had its line diff.
    fn moves(
        &mut self,
        previous: &Arc<File>,
        file: &File,
        claims: &mut Vec<Claim>,
    ) -> Result<Vec<Claim>, Error> {
        let threshold = self
            .options
            .moves
            .or(self.options.copies.map(|_| DEFAULT_MOVE_SCORE));
        let Some(threshold) = threshold else {
            return Ok(Vec::new());
        };
        if !has_viable_run(file, claims, threshold) {
            return Ok(Vec::new());
        }
        let load = &mut |_: &mut LineKeys, _| Ok(Arc::clone(previous));
        let mut moved = self.blocks(vec![0], load, file, claims, threshold)?;
        Ok(moved.pop().map_or_else(Vec::new, |(_, _, passed)| passed))
    }

    /// Move claims onto matching blocks of the `sources`, and return the
    /// passed claims with the source that takes them. `load` reads a source.
    ///
    /// Each run of unexplained lines is compared with every source. The block
    /// with the most alphanumeric characters wins, the last one if several
    /// tie. The lines around it are runs of their own in the next round.
    fn blocks(
        &mut self,
        mut sources: Vec<usize>,
        load: &mut Load<'_>,
        file: &File,
        claims: &mut Vec<Claim>,
        threshold: usize,
    ) -> Result<Vec<Moved>, Error> {
        struct Block {
            score: usize,
            at: usize,
            position: usize,
            length: usize,
            source: usize,
            file: Arc<File>,
        }
        claims.sort_unstable_by_key(|claim| claim.destination);
        let keys: Vec<u32> = claims.iter().map(|c| file.keys[c.line as usize]).collect();
        let text: Vec<&[u8]> = claims.iter().map(|c| file.line(c.line as usize)).collect();
        let score: Vec<usize> = text
            .iter()
            .map(|line| line.iter().filter(|b| b.is_ascii_alphanumeric()).count())
            .collect();
        let wanted: FxHashMap<u32, usize> = {
            let mut m = FxHashMap::default();
            for &k in &keys {
                let next = m.len();
                m.entry(k).or_insert(next);
            }
            m
        };
        let dense_of_claim: Vec<usize> = keys.iter().map(|k| wanted[k]).collect();
        // Each run is a maximal stretch of unexplained lines that follow each
        // other both here and in the blamed file.
        let mut runs = Vec::new();
        let mut start = 0;
        for i in 1..=claims.len() {
            if i == claims.len() || !claims[i].follows(claims[i - 1]) {
                runs.push(start..i);
                start = i;
            }
        }
        runs.retain(|run| score[run.clone()].iter().sum::<usize>() >= threshold);
        let mut assigned: Vec<Option<(usize, usize)>> = vec![None; claims.len()];
        let mut passed: Vec<Moved> = Vec::new();
        let mut present = vec![0usize; wanted.len()];
        while !runs.is_empty() {
            let mut best: Vec<Option<Block>> = runs.iter().map(|_| None).collect();
            let mut useful = Vec::new();
            for source in sources {
                let candidate = load(&mut self.lines, source)?;
                let mut any = false;
                for &key in &candidate.keys {
                    if let Some(&d) = wanted.get(&key) {
                        present[d] += 1;
                        any = true;
                    }
                }
                if !any {
                    continue;
                }
                useful.push(source);
                let mut old_lines: Option<Vec<&[u8]>> = None;
                for (run, best) in runs.iter().zip(&mut best) {
                    let mut pairs = 0usize;
                    let mut cur_contig = 0usize;
                    let mut max_contig = 0usize;
                    for idx in run.clone() {
                        let c = present[dense_of_claim[idx]];
                        if c > 0 {
                            pairs += c;
                            cur_contig += score[idx];
                            if cur_contig > max_contig {
                                max_contig = cur_contig;
                            }
                        } else {
                            cur_contig = 0;
                        }
                    }
                    let needed = best.as_ref().map_or(threshold, |b| b.score);
                    if pairs == 0 || max_contig < needed {
                        continue;
                    }
                    let old = old_lines.get_or_insert_with(|| candidate.lines(candidate.len()));
                    self.block_work = self
                        .block_work
                        .saturating_add(pairs + run.len() + old.len() / 64);
                    if self.block_work > BLOCK_WORK_LIMIT {
                        return Err(Error::UnsupportedHistory("blame copy detection limit"));
                    }
                    let first = claims[run.start].line as usize;
                    let fixed = fixed_tail(&candidate, file, first..first + run.len());
                    let (a, b) = (old.len() - fixed, run.end - fixed);
                    let mut ops = align_ids(
                        &candidate.keys[..a],
                        &keys[run.start..b],
                        &mut self.lines.counts,
                        self.options.diff_algorithm,
                        &[],
                        Some([&old[..a], &text[run.start..b]]),
                    );
                    // The fixed tail extends a block that reaches it.
                    match ops.last_mut() {
                        _ if fixed == 0 => {}
                        Some(DiffOp::Equal { len, .. }) => *len += fixed,
                        _ => ops.push(DiffOp::Equal {
                            old_index: a,
                            new_index: b - run.start,
                            len: fixed,
                        }),
                    }
                    for op in ops {
                        let DiffOp::Equal {
                            old_index,
                            new_index,
                            len,
                        } = op
                        else {
                            continue;
                        };
                        let at = run.start + new_index;
                        let score = score[at..at + len].iter().sum();
                        if score >= threshold && best.as_ref().is_none_or(|b| score >= b.score) {
                            *best = Some(Block {
                                score,
                                at,
                                position: old_index,
                                length: len,
                                source,
                                file: Arc::clone(&candidate),
                            });
                        }
                    }
                }
                present.fill(0);
            }
            sources = useful;
            let mut rest = Vec::new();
            for (run, block) in std::mem::take(&mut runs).into_iter().zip(best) {
                let Some(block) = block else {
                    continue;
                };
                let slot = passed
                    .iter()
                    .position(|(source, ..)| *source == block.source)
                    .unwrap_or_else(|| {
                        passed.push((block.source, Arc::clone(&block.file), Vec::new()));
                        passed.len() - 1
                    });
                for offset in 0..block.length {
                    assigned[block.at + offset] = Some((slot, block.position + offset));
                }
                rest.push(run.start..block.at);
                rest.push(block.at + block.length..run.end);
            }
            rest.retain(|run| {
                !run.is_empty() && score[run.clone()].iter().sum::<usize>() >= threshold
            });
            runs = rest;
        }
        let mut targets = assigned.into_iter();
        claims.retain(|claim| match targets.next().flatten() {
            Some((slot, line)) => {
                passed[slot].2.push(claim.at(line));
                false
            }
            None => true,
        });
        Ok(passed)
    }

    /// Zero-interning, parallel copy-source block matcher for `-C`. Screens
    /// candidate blobs in parallel against only the lines currently in `runs`,
    /// uses a single temporary sentinel key for non-matching lines during
    /// alignment, and interns full [`File`]s only for sources that win claims.
    #[allow(clippy::too_many_arguments)]
    fn blocks_copy(
        &mut self,
        objects: &mut InspectionObjects,
        cached_files: &mut IdMap<Weak<File>>,
        copy_blobs: &mut CopyBlobCache,
        sources: &[(Vec<u8>, FileKind, ObjectId)],
        file: &File,
        claims: &mut Vec<Claim>,
        threshold: usize,
    ) -> Result<Vec<Moved>, Error> {
        struct CopyBlock {
            score: usize,
            at: usize,
            position: usize,
            length: usize,
            source: usize,
        }
        if sources.is_empty() || claims.is_empty() {
            return Ok(Vec::new());
        }
        claims.sort_unstable_by_key(|claim| claim.destination);
        let keys: Vec<u32> = claims.iter().map(|c| file.keys[c.line as usize]).collect();
        let text: Vec<&[u8]> = claims.iter().map(|c| file.line(c.line as usize)).collect();
        let score: Vec<usize> = text
            .iter()
            .map(|line| line.iter().filter(|b| b.is_ascii_alphanumeric()).count())
            .collect();
        let mut runs = Vec::new();
        let mut start = 0;
        for i in 1..=claims.len() {
            if i == claims.len() || !claims[i].follows(claims[i - 1]) {
                runs.push(start..i);
                start = i;
            }
        }
        runs.retain(|run| score[run.clone()].iter().sum::<usize>() >= threshold);
        if runs.is_empty() {
            return Ok(Vec::new());
        }

        // Build tiny L1-resident lookup table of ONLY lines in active runs.
        let mut wanted_map: FxHashMap<Vec<u8>, u32> = FxHashMap::default();
        let mut key_to_dense: FxHashMap<u32, usize> = FxHashMap::default();
        let mut strip_buf = Vec::new();
        for run in &runs {
            for idx in run.clone() {
                let key = keys[idx];
                if !key_to_dense.contains_key(&key) {
                    let dense = key_to_dense.len();
                    key_to_dense.insert(key, dense);
                    let raw = text[idx];
                    if self.options.ignore_whitespace {
                        strip_whitespace_into(raw, &mut strip_buf);
                        wanted_map.insert(strip_buf.clone(), key);
                    } else {
                        wanted_map.insert(raw.to_vec(), key);
                    }
                }
            }
        }
        let num_wanted = key_to_dense.len();
        let dense_of_claim: Vec<usize> = keys
            .iter()
            .map(|k| key_to_dense.get(k).copied().unwrap_or(0))
            .collect();

        // Deduplicate unique candidate blob OIDs across `sources`.
        let mut unique_oids = Vec::new();
        let mut seen_oids: IdMap<()> = IdMap::default();
        for &(_, _, oid) in sources {
            if seen_oids.insert(oid, ()).is_none() {
                unique_oids.push(oid);
            }
        }

        // Screen already-cached File/blob hits locally; batch ODB misses in parallel.
        let mut screened: IdMap<ScreenedCandidate> = IdMap::default();
        let mut odb_missing: Vec<ObjectId> = Vec::new();
        let mut present = vec![0u32; num_wanted];
        let whitespace = self.options.ignore_whitespace;

        for oid in unique_oids {
            if let Some(existing) = cached_files.get(&oid).and_then(Weak::upgrade) {
                let mut matched = Vec::new();
                for (line_idx, &k) in existing.keys.iter().enumerate() {
                    if let Some(&dense) = key_to_dense.get(&k) {
                        matched.push((line_idx as u32, k));
                        present[dense] += 1;
                    }
                }
                let mut viable = threshold == 0 && !matched.is_empty();
                if !viable && !matched.is_empty() {
                    for run in &runs {
                        let mut cur = 0usize;
                        for idx in run.clone() {
                            if present[dense_of_claim[idx]] > 0 {
                                cur += score[idx];
                                if cur >= threshold {
                                    viable = true;
                                    break;
                                }
                            } else {
                                cur = 0;
                            }
                        }
                        if viable {
                            break;
                        }
                    }
                }
                for &(_, k) in &matched {
                    present[key_to_dense[&k]] = 0;
                }
                if viable {
                    screened.insert(
                        oid,
                        ScreenedCandidate {
                            data: Arc::from(existing.data.as_slice()),
                            starts: existing.starts.clone(),
                            matched,
                        },
                    );
                }
            } else if let Some(raw) = copy_blobs.get(&oid).cloned() {
                if let Some(cand) = screen_copy_blob(
                    raw,
                    whitespace,
                    &wanted_map,
                    &key_to_dense,
                    &runs,
                    &dense_of_claim,
                    &score,
                    threshold,
                    &mut strip_buf,
                    &mut present,
                )? {
                    screened.insert(oid, cand);
                }
            } else {
                odb_missing.push(oid);
            }
        }

        const MAX_RETAINED_SCREENED_BYTES: usize = 32 * 1024 * 1024;
        const SCREEN_BATCH_SIZE: usize = 256;
        let candidate_bytes = |cand: &ScreenedCandidate| -> usize {
            cand.data
                .len()
                .saturating_add(cand.starts.len().saturating_mul(4))
                .saturating_add(cand.matched.len().saturating_mul(8))
        };
        let mut screened_bytes = 0usize;
        let mut viable_oids: HashSet<ObjectId> = HashSet::new();
        for (&oid, cand) in &screened {
            viable_oids.insert(oid);
            screened_bytes = screened_bytes.saturating_add(candidate_bytes(cand));
        }

        if !odb_missing.is_empty() {
            for batch in odb_missing.chunks(SCREEN_BATCH_SIZE) {
                #[cfg(unix)]
                let ran_parallel = if batch.len() >= 16 {
                    objects.prepare_parallel_reads(batch.len().saturating_mul(2).max(4096));
                    let lanes = std::thread::available_parallelism()
                        .map_or(1, |n| n.get().min(8))
                        .min((batch.len() / 8).max(1));
                    if lanes > 1 {
                        let chunk_size = (batch.len() / (lanes * 4)).clamp(4, 64);
                        let chunks: Vec<&[ObjectId]> = batch.chunks(chunk_size).collect();
                        let active_lanes = lanes.min(chunks.len());
                        let next_chunk = AtomicUsize::new(0);
                        let worker_count = active_lanes.saturating_sub(1);
                        let io = crate::fsx::current_io_scope();
                        type ScreenedBatch = Vec<(ObjectId, Option<ScreenedCandidate>)>;
                        let results: Vec<std::sync::Mutex<ScreenedBatch>> = (0..active_lanes)
                            .map(|_| std::sync::Mutex::new(Vec::new()))
                            .collect();
                        let run_lane =
                            |lane: usize, reader: &mut InspectionObjects| -> Result<(), Error> {
                                let mut local_strip = Vec::new();
                                let mut local_present = vec![0u32; num_wanted];
                                let mut local_out = Vec::new();
                                let mut local_bytes = 0usize;
                                let per_lane_cap =
                                    (MAX_RETAINED_SCREENED_BYTES / active_lanes).max(1024 * 1024);
                                loop {
                                    let idx = next_chunk.fetch_add(1, Relaxed);
                                    let Some(chunk) = chunks.get(idx) else {
                                        break;
                                    };
                                    for &oid in *chunk {
                                        let (actual, data) = reader.read(oid)?;
                                        if actual != ObjectKind::Blob {
                                            return Err(Error::UnexpectedKind {
                                                expected: ObjectKind::Blob,
                                                actual,
                                            });
                                        }
                                        if let Some(cand) = screen_copy_blob(
                                            Arc::from(data),
                                            whitespace,
                                            &wanted_map,
                                            &key_to_dense,
                                            &runs,
                                            &dense_of_claim,
                                            &score,
                                            threshold,
                                            &mut local_strip,
                                            &mut local_present,
                                        )? {
                                            let sz = candidate_bytes(&cand);
                                            if local_bytes.saturating_add(sz) <= per_lane_cap {
                                                local_bytes = local_bytes.saturating_add(sz);
                                                local_out.push((oid, Some(cand)));
                                            } else {
                                                local_out.push((oid, None));
                                            }
                                        }
                                    }
                                }
                                *results[lane]
                                    .lock()
                                    .unwrap_or_else(std::sync::PoisonError::into_inner) = local_out;
                                Ok(())
                            };
                        std::thread::scope(|scope| -> Result<(), Error> {
                            let mut readers = Vec::with_capacity(worker_count);
                            for _ in 0..worker_count {
                                let Some(mut reader) = objects.history_reader() else {
                                    break;
                                };
                                reader.expect_long_walk();
                                reader.set_delta_cache_limit(4 * 1024 * 1024);
                                readers.push(reader);
                            }
                            let mut handles = Vec::with_capacity(readers.len());
                            for (idx, mut reader) in readers.into_iter().enumerate() {
                                let lane = idx + 1;
                                let io = io.clone();
                                let run_lane = &run_lane;
                                handles.push(std::thread::Builder::new().spawn_scoped(
                                    scope,
                                    move || -> Result<crate::store::HotpathCounters, Error> {
                                        let _guard = crate::fsx::enter_io_scope(io);
                                        run_lane(lane, &mut reader)?;
                                        Ok(crate::store::hotpath_counters())
                                    },
                                )?);
                            }
                            let main_res = run_lane(0, objects);
                            let mut worker_err = None;
                            for handle in handles {
                                match handle
                                    .join()
                                    .map_err(|_| store_corrupt("blame copy worker failed"))?
                                {
                                    Ok(counts) => {
                                        crate::store::add_scan_work(&counts);
                                        crate::store::count_work(|work| {
                                            work.pack_catalog_opens += counts.pack_catalog_opens;
                                        });
                                    }
                                    Err(err) => {
                                        if worker_err.is_none() {
                                            worker_err = Some(err);
                                        }
                                    }
                                }
                            }
                            main_res?;
                            if let Some(err) = worker_err {
                                return Err(err);
                            }
                            Ok(())
                        })?;
                        for slot in results {
                            for (oid, cand) in slot
                                .into_inner()
                                .unwrap_or_else(std::sync::PoisonError::into_inner)
                            {
                                viable_oids.insert(oid);
                                if let Some(cand) = cand {
                                    copy_blobs.insert(oid, Arc::clone(&cand.data));
                                    let sz = candidate_bytes(&cand);
                                    if screened_bytes.saturating_add(sz)
                                        <= MAX_RETAINED_SCREENED_BYTES
                                    {
                                        screened_bytes = screened_bytes.saturating_add(sz);
                                        screened.insert(oid, cand);
                                    }
                                }
                            }
                        }
                        true
                    } else {
                        false
                    }
                } else {
                    false
                };
                #[cfg(not(unix))]
                let ran_parallel = false;

                if !ran_parallel {
                    for &oid in batch {
                        let (actual, data) = objects.read(oid)?;
                        if actual != ObjectKind::Blob {
                            return Err(Error::UnexpectedKind {
                                expected: ObjectKind::Blob,
                                actual,
                            });
                        }
                        if let Some(cand) = screen_copy_blob(
                            Arc::from(data),
                            whitespace,
                            &wanted_map,
                            &key_to_dense,
                            &runs,
                            &dense_of_claim,
                            &score,
                            threshold,
                            &mut strip_buf,
                            &mut present,
                        )? {
                            viable_oids.insert(oid);
                            copy_blobs.insert(oid, Arc::clone(&cand.data));
                            let sz = candidate_bytes(&cand);
                            if screened_bytes.saturating_add(sz) <= MAX_RETAINED_SCREENED_BYTES {
                                screened_bytes = screened_bytes.saturating_add(sz);
                                screened.insert(oid, cand);
                            }
                        }
                    }
                }
            }
        }

        if viable_oids.is_empty() {
            return Ok(Vec::new());
        }

        // Reserve one temporary sentinel key for non-matching candidate lines.
        // Because `sentinel` never appears in `new` (`keys[run]`), Myers,
        // Minimal, Patience, Histogram, and compaction behave identically to
        // giving every non-matching line a unique key.
        let sentinel = self.lines.counts.len() as u32;
        self.lines.counts.push([0; 2]);
        let align_result: Result<Vec<(usize, Vec<Claim>)>, Error> = (|| {
            let mut active_sources: Vec<usize> = (0..sources.len())
                .filter(|&s| viable_oids.contains(&sources[s].2))
                .collect();
            let mut assigned: Vec<Option<(usize, usize)>> = vec![None; claims.len()];
            let mut win_slots: Vec<(usize, Vec<Claim>)> = Vec::new();
            let mut cand_keys: Vec<u32> = Vec::new();
            while !runs.is_empty() && !active_sources.is_empty() {
                let mut best: Vec<Option<CopyBlock>> = runs.iter().map(|_| None).collect();
                let mut useful = Vec::new();
                for source in active_sources {
                    let oid = sources[source].2;
                    let reloaded;
                    let cand = if let Some(cached) = screened.get(&oid) {
                        cached
                    } else {
                        let raw = if let Some(raw) = copy_blobs.get(&oid).cloned() {
                            raw
                        } else {
                            let (actual, data) = objects.read(oid)?;
                            if actual != ObjectKind::Blob {
                                return Err(Error::UnexpectedKind {
                                    expected: ObjectKind::Blob,
                                    actual,
                                });
                            }
                            Arc::from(data)
                        };
                        let Some(cand) = screen_copy_blob(
                            raw,
                            whitespace,
                            &wanted_map,
                            &key_to_dense,
                            &runs,
                            &dense_of_claim,
                            &score,
                            threshold,
                            &mut strip_buf,
                            &mut present,
                        )?
                        else {
                            continue;
                        };
                        reloaded = cand;
                        &reloaded
                    };
                    let mut cand_lines: Vec<&[u8]> = Vec::new();
                    for &(_, k) in &cand.matched {
                        present[key_to_dense[&k]] += 1;
                    }
                    useful.push(source);
                    let mut built_arrays = false;
                    let cand_len = cand.starts.len() - 1;
                    for (run, best) in runs.iter().zip(&mut best) {
                        let mut pairs = 0usize;
                        let mut cur_contig = 0usize;
                        let mut max_contig = 0usize;
                        for idx in run.clone() {
                            let c = present[dense_of_claim[idx]] as usize;
                            if c > 0 {
                                pairs += c;
                                cur_contig += score[idx];
                                if cur_contig > max_contig {
                                    max_contig = cur_contig;
                                }
                            } else {
                                cur_contig = 0;
                            }
                        }
                        let needed = best.as_ref().map_or(threshold, |b| b.score);
                        if pairs == 0 || max_contig < needed {
                            continue;
                        }
                        self.block_work = self
                            .block_work
                            .saturating_add(pairs + run.len() + cand_len / 64);
                        if self.block_work > BLOCK_WORK_LIMIT {
                            return Err(Error::UnsupportedHistory("blame copy detection limit"));
                        }
                        if !built_arrays {
                            cand_keys.clear();
                            cand_keys.resize(cand_len, sentinel);
                            for &(line_idx, key) in &cand.matched {
                                cand_keys[line_idx as usize] = key;
                            }
                            cand_lines.clear();
                            cand_lines.reserve(cand_len);
                            for i in 0..cand_len {
                                cand_lines.push(
                                    &cand.data
                                        [cand.starts[i] as usize..cand.starts[i + 1] as usize],
                                );
                            }
                            built_arrays = true;
                        }
                        let first = claims[run.start].line as usize;
                        let fixed = fixed_tail_bytes(&cand.data, file, first..first + run.len());
                        let (a, b) = (cand_len - fixed, run.end - fixed);
                        let mut ops = align_ids(
                            &cand_keys[..a],
                            &keys[run.start..b],
                            &mut self.lines.counts,
                            self.options.diff_algorithm,
                            &[],
                            Some([&cand_lines[..a], &text[run.start..b]]),
                        );
                        match ops.last_mut() {
                            _ if fixed == 0 => {}
                            Some(DiffOp::Equal { len, .. }) => *len += fixed,
                            _ => ops.push(DiffOp::Equal {
                                old_index: a,
                                new_index: b - run.start,
                                len: fixed,
                            }),
                        }
                        for op in ops {
                            let DiffOp::Equal {
                                old_index,
                                new_index,
                                len,
                            } = op
                            else {
                                continue;
                            };
                            let at = run.start + new_index;
                            let blk_score = score[at..at + len].iter().sum();
                            if blk_score >= threshold
                                && best.as_ref().is_none_or(|b| blk_score >= b.score)
                            {
                                *best = Some(CopyBlock {
                                    score: blk_score,
                                    at,
                                    position: old_index,
                                    length: len,
                                    source,
                                });
                            }
                        }
                    }
                    for &(_, k) in &cand.matched {
                        present[key_to_dense[&k]] = 0;
                    }
                }
                active_sources = useful;
                let mut rest = Vec::new();
                for (run, block) in std::mem::take(&mut runs).into_iter().zip(best) {
                    let Some(block) = block else {
                        continue;
                    };
                    let slot = win_slots
                        .iter()
                        .position(|(source, _)| *source == block.source)
                        .unwrap_or_else(|| {
                            win_slots.push((block.source, Vec::new()));
                            win_slots.len() - 1
                        });
                    for offset in 0..block.length {
                        assigned[block.at + offset] = Some((slot, block.position + offset));
                    }
                    rest.push(run.start..block.at);
                    rest.push(block.at + block.length..run.end);
                }
                rest.retain(|run| {
                    !run.is_empty() && score[run.clone()].iter().sum::<usize>() >= threshold
                });
                runs = rest;
            }
            let mut targets = assigned.into_iter();
            claims.retain(|claim| match targets.next().flatten() {
                Some((slot, line)) => {
                    win_slots[slot].1.push(claim.at(line));
                    false
                }
                None => true,
            });
            Ok(win_slots)
        })();
        self.lines.counts.pop();
        let win_slots = align_result?;

        // Materialize full interned `File` ONLY for winning copy sources!
        let mut passed = Vec::with_capacity(win_slots.len());
        for (source, won_claims) in win_slots {
            let oid = sources[source].2;
            let winner_file = if let Some(existing) = cached_files.get(&oid).and_then(Weak::upgrade)
            {
                existing
            } else {
                let raw = if let Some(cand) = screened.get(&oid) {
                    cand.data.to_vec()
                } else if let Some(cached) = copy_blobs.get(&oid) {
                    cached.to_vec()
                } else {
                    let (actual, data) = objects.read(oid)?;
                    if actual != ObjectKind::Blob {
                        return Err(Error::UnexpectedKind {
                            expected: ObjectKind::Blob,
                            actual,
                        });
                    }
                    data
                };
                let materialized = Arc::new(self.lines.file(oid, raw, None)?);
                if self.lines.live.load(Relaxed) > 512 * 1024 * 1024 {
                    return Err(store_corrupt("Blame content limit exceeded"));
                }
                cached_files.insert(oid, Arc::downgrade(&materialized));
                materialized
            };
            passed.push((source, winner_file, won_claims));
        }
        Ok(passed)
    }

    /// Attribute an ignored revision's remaining lines to similar parent lines.
    fn guess(
        &mut self,
        previous: &File,
        file: &File,
        claims: &mut Vec<Claim>,
        cached_ops: Option<&[DiffOp]>,
    ) -> Result<Vec<Claim>, Error> {
        if claims.is_empty() {
            return Ok(Vec::new());
        }
        let computed;
        let ops: &[DiffOp] = if let Some(ops) = cached_ops {
            ops
        } else {
            let fixed = fixed_tail(previous, file, 0..file.len());
            let (a, b) = (previous.len() - fixed, file.len() - fixed);
            let text = [previous.lines(a), file.lines(b)];
            computed = align_ids(
                &previous.keys[..a],
                &file.keys[..b],
                &mut self.lines.counts,
                self.options.diff_algorithm,
                &[],
                Some([&text[0], &text[1]]),
            );
            &computed
        };
        let mut claim_lines: Vec<usize> = claims.iter().map(|c| c.line as usize).collect();
        claim_lines.sort_unstable();
        claim_lines.dedup();
        let guesses = guess_hunks_for_claims(previous, file, ops, &claim_lines);
        let mut passed = Vec::new();
        let mut kept = Vec::new();
        for &claim in claims.iter() {
            let (line, destination) = (claim.line as usize, claim.destination as usize);
            match guesses.get(&line).copied() {
                Some(parent_line) => {
                    self.mark(destination, IGNORED);
                    passed.push(claim.at(parent_line));
                }
                None => kept.push(claim),
            }
        }
        *claims = kept;
        Ok(passed)
    }
}

/// Radius (in parent lines around the original hunk's proportional center)
/// searched during Pass 1 fuzzy line matching for ignored commits.
const FUZZY_SEARCH_RADIUS: usize = 10;
/// Minimum shared bigrams required for Pass 2 whole-file rescue of an
/// unmatched or inserted line in an ignored commit.
const FUZZY_WHOLE_FILE_MIN_SIM: usize = 10;

#[inline]
fn is_fuzzy_space(byte: u8) -> bool {
    matches!(byte, b' ' | b'\t' | b'\n' | b'\r' | 0x0b | 0x0c)
}

/// Build the sorted multiset of ASCII-lowercased, space-normalized 2-byte
/// bigrams for `line` into `out`.
fn line_fingerprint_into(line: &[u8], out: &mut Vec<u16>) {
    out.clear();
    let mut last_space = true;
    let mut prev = b' ';
    for &raw in line {
        if is_fuzzy_space(raw) {
            if !last_space {
                out.push((u16::from(prev) << 8) | u16::from(b' '));
                prev = b' ';
                last_space = true;
            }
        } else {
            let b = raw.to_ascii_lowercase();
            out.push((u16::from(prev) << 8) | u16::from(b));
            prev = b;
            last_space = false;
        }
    }
    if !last_space {
        out.push((u16::from(prev) << 8) | u16::from(b' '));
    }
    out.sort_unstable();
}

fn line_fingerprint(line: &[u8]) -> Vec<u16> {
    let mut out = Vec::with_capacity(line.len().saturating_add(1));
    line_fingerprint_into(line, &mut out);
    out
}

/// Multiset intersection size of two sorted bigram slices.
#[inline]
fn fp_sim(a: &[u16], b: &[u16]) -> usize {
    let (mut i, mut j, mut shared) = (0usize, 0usize, 0usize);
    while i < a.len() && j < b.len() {
        let av = a[i];
        let bv = b[j];
        if av == bv {
            shared += 1;
            i += 1;
            j += 1;
        } else if av < bv {
            i += 1;
        } else {
            j += 1;
        }
    }
    shared
}

/// Remove the multiset intersection of `matched` from sorted `target` in place.
fn fp_subtract(target: &mut Vec<u16>, matched: &[u16]) {
    let (mut i, mut j, mut write) = (0usize, 0usize, 0usize);
    while i < target.len() && j < matched.len() {
        let tv = target[i];
        let mv = matched[j];
        if tv == mv {
            i += 1;
            j += 1;
        } else if tv < mv {
            target[write] = tv;
            write += 1;
            i += 1;
        } else {
            j += 1;
        }
    }
    while i < target.len() {
        target[write] = target[i];
        write += 1;
        i += 1;
    }
    target.truncate(write);
}

/// Two-pass certainty-driven fuzzy line matcher for ignored commits, processed
/// hunk-by-hunk in top-to-bottom file order against a shared parent-fingerprint
/// table:
/// 1. Within each changed hunk that contains live claims, iteratively match
///    the most certain `(new_line, old_line)` pair (maximizing
///    `2 * best - second`, tie-broken by earlier `new_line`) within `±10` lines
///    of the original hunk's proportional center, subtract matched bigrams from
///    the shared parent line fingerprint, and process left then right
///    sub-ranges via an explicit DFS stack.
/// 2. Immediately after Pass 1 for that hunk, any live claim left unmatched
///    (including pure insertions) whose fingerprint has at least 10 bigrams
///    searches the entire parent file (reflecting Pass 1 subtractions from this
///    and earlier hunks, without further subtracting) for a line sharing at
///    least 10 bigrams (tie-broken by `|old_line - new_line|`, then earlier
///    `old_line`), accelerated by an L1-resident 8 KiB bigram union bitset.
fn guess_hunks_for_claims(
    previous: &File,
    file: &File,
    ops: &[DiffOp],
    claim_lines: &[usize],
) -> FxHashMap<usize, usize> {
    let mut guesses = FxHashMap::default();
    if claim_lines.is_empty() {
        return guesses;
    }
    // Merge any adjacent non-Equal ops defensively into maximal changed hunks.
    let mut hunks: Vec<(Range<usize>, Range<usize>)> = Vec::new();
    for op in ops {
        if matches!(op, DiffOp::Equal { .. }) {
            continue;
        }
        let o = op.old_range();
        let n = op.new_range();
        if let Some((last_o, last_n)) = hunks.last_mut()
            && last_o.end == o.start
            && last_n.end == n.start
        {
            last_o.end = o.end;
            last_n.end = n.end;
        } else {
            hunks.push((o, n));
        }
    }

    struct RescueCandidate {
        new_line: usize,
        fp: Vec<u16>,
        best_s: usize,
        best_j: Option<usize>,
        best_d: usize,
    }

    /// Reusable parent-file inverted bigram index for Pass 2 rescue with exact
    /// `max_tf`-tightened prefix-filtering (rarest bigrams first) and
    /// identical-fingerprint deduplication.
    struct ParentBigramIndex {
        unique_fps: Vec<(Vec<u16>, Vec<usize>)>,
        /// Maps each bigram to `(max_tf_across_parent_lines, posting_uids)`.
        postings: FxHashMap<u16, (usize, Vec<u32>)>,
        is_dirty: Vec<bool>,
        dirty_lines: Vec<usize>,
        seen_gen: Vec<u32>,
        acc: Vec<u32>,
        touched: Vec<u32>,
        stamp: u32,
    }

    impl ParentBigramIndex {
        fn build(previous: &File, shared_old_fps: &mut [Option<Vec<u16>>]) -> Self {
            let mut fp_to_uid: FxHashMap<Vec<u16>, u32> = FxHashMap::default();
            let mut unique_fps: Vec<(Vec<u16>, Vec<usize>)> = Vec::new();
            let mut postings: FxHashMap<u16, (usize, Vec<u32>)> = FxHashMap::default();
            for (j, slot) in shared_old_fps.iter_mut().enumerate() {
                let fp = slot.get_or_insert_with(|| line_fingerprint(previous.line(j)));
                if fp.len() < FUZZY_WHOLE_FILE_MIN_SIM {
                    continue;
                }
                if let Some(&uid) = fp_to_uid.get(fp.as_slice()) {
                    unique_fps[uid as usize].1.push(j);
                } else {
                    let uid = unique_fps.len() as u32;
                    let mut idx = 0usize;
                    while idx < fp.len() {
                        let bg = fp[idx];
                        let start = idx;
                        while idx < fp.len() && fp[idx] == bg {
                            idx += 1;
                        }
                        let tf = idx - start;
                        let entry = postings.entry(bg).or_insert_with(|| (0, Vec::new()));
                        if tf > entry.0 {
                            entry.0 = tf;
                        }
                        entry.1.push(uid);
                    }
                    fp_to_uid.insert(fp.clone(), uid);
                    unique_fps.push((fp.clone(), vec![j]));
                }
            }
            let seen_gen = vec![0u32; unique_fps.len()];
            let acc = vec![0u32; unique_fps.len()];
            Self {
                unique_fps,
                postings,
                is_dirty: vec![false; previous.len()],
                dirty_lines: Vec::new(),
                seen_gen,
                acc,
                touched: Vec::new(),
                stamp: 0,
            }
        }

        fn mark_dirty(&mut self, j: usize) {
            if !self.is_dirty[j] {
                self.is_dirty[j] = true;
                self.dirty_lines.push(j);
            }
        }

        fn closest_clean(&self, lines: &[usize], target: usize) -> Option<(usize, usize)> {
            let pos = lines.partition_point(|&j| j < target);
            let mut best: Option<(usize, usize)> = None;
            // Scan left from `pos` to first non-dirty line.
            for &j in lines[..pos].iter().rev() {
                if !self.is_dirty[j] {
                    let d = target - j;
                    best = Some((d, j));
                    break;
                }
            }
            // Scan right from `pos` to first non-dirty line.
            for &j in &lines[pos..] {
                if !self.is_dirty[j] {
                    let d = j - target;
                    if best.is_none_or(|(bd, bj)| d < bd || (d == bd && j < bj)) {
                        best = Some((d, j));
                    }
                    break;
                }
            }
            best
        }

        fn rescue_candidate(
            &mut self,
            cand: &mut RescueCandidate,
            shared_old_fps: &[Option<Vec<u16>>],
            terms: &mut Vec<(usize, u16, usize)>,
            fuzzy_cmp: &mut usize,
        ) {
            let update = |cand: &mut RescueCandidate, s: usize, j: usize| {
                let d = j.abs_diff(cand.new_line);
                if s > cand.best_s
                    || (s == cand.best_s
                        && (d < cand.best_d
                            || (d == cand.best_d && cand.best_j.is_none_or(|prev| j < prev))))
                {
                    cand.best_s = s;
                    cand.best_j = Some(j);
                    cand.best_d = d;
                }
            };

            // 1. Check any lines mutated by Pass 1 after the index was built.
            for &j in &self.dirty_lines {
                if let Some(of) = shared_old_fps[j].as_deref()
                    && of.len() >= FUZZY_WHOLE_FILE_MIN_SIM
                {
                    *fuzzy_cmp += 1;
                    let s = fp_sim(&cand.fp, of);
                    if s >= FUZZY_WHOLE_FILE_MIN_SIM {
                        update(cand, s, j);
                    }
                }
            }

            // 2. Group `cand.fp` into distinct `(df, bg, capped_mult)` where
            //    `capped_mult = min(tf_cand(bg), max_tf_parent(bg))` is the
            //    exact maximum contribution `bg` can make to any parent line.
            terms.clear();
            let mut rem_mult = 0usize;
            let mut idx = 0usize;
            while idx < cand.fp.len() {
                let bg = cand.fp[idx];
                let start = idx;
                while idx < cand.fp.len() && cand.fp[idx] == bg {
                    idx += 1;
                }
                let mult = idx - start;
                if let Some((max_tf, list)) = self.postings.get(&bg) {
                    let eff = mult.min(*max_tf);
                    if eff > 0 {
                        rem_mult += eff;
                        terms.push((list.len(), bg, eff));
                    }
                }
            }
            terms.sort_unstable_by_key(|&(df, bg, _)| (df, bg));

            self.stamp = self.stamp.wrapping_add(1);
            if self.stamp == 0 {
                self.seen_gen.fill(0);
                self.stamp = 1;
            }
            let stamp = self.stamp;

            // Phase A: accumulate upper-bound hits across up to 8 cheap rare
            // terms (`df <= 64`), then score touched candidates in descending
            // hit order so the true match raises `best_s` first and prunes
            // single-bigram collisions without calling `fp_sim`.
            self.touched.clear();
            let mut next_term = 0usize;
            while next_term < terms.len()
                && next_term < 8
                && terms[next_term].0 <= 64
                && rem_mult >= cand.best_s.max(FUZZY_WHOLE_FILE_MIN_SIM)
            {
                let (_, bg, eff) = terms[next_term];
                if let Some((_, list)) = self.postings.get(&bg) {
                    let add = eff.min(u32::MAX as usize) as u32;
                    for &uid in list {
                        let slot = uid as usize;
                        if self.seen_gen[slot] != stamp {
                            self.seen_gen[slot] = stamp;
                            self.acc[slot] = add;
                            self.touched.push(uid);
                        } else {
                            self.acc[slot] = self.acc[slot].saturating_add(add);
                        }
                    }
                }
                rem_mult -= eff;
                next_term += 1;
            }
            let acc_slice = &self.acc;
            self.touched
                .sort_unstable_by(|&a, &b| acc_slice[b as usize].cmp(&acc_slice[a as usize]));
            for i in 0..self.touched.len() {
                let slot = self.touched[i] as usize;
                let min_now = cand.best_s.max(FUZZY_WHOLE_FILE_MIN_SIM);
                if (self.acc[slot] as usize).saturating_add(rem_mult) < min_now {
                    break;
                }
                let (ref fp, ref lines) = self.unique_fps[slot];
                if fp.len() < min_now {
                    continue;
                }
                *fuzzy_cmp += 1;
                let s = fp_sim(&cand.fp, fp);
                if s >= min_now
                    && let Some((_, j)) = self.closest_clean(lines, cand.new_line)
                {
                    update(cand, s, j);
                }
            }

            // Phase B: continue exact prefix-filtering on remaining terms only
            // if an unseen parent line could still reach `min_needed`.
            for &(_, bg, eff) in &terms[next_term..] {
                let min_needed = cand.best_s.max(FUZZY_WHOLE_FILE_MIN_SIM);
                if rem_mult < min_needed {
                    break;
                }
                if let Some((_, list)) = self.postings.get(&bg) {
                    for &uid in list {
                        let slot = uid as usize;
                        if self.seen_gen[slot] == stamp {
                            continue;
                        }
                        self.seen_gen[slot] = stamp;
                        let (ref fp, ref lines) = self.unique_fps[slot];
                        let min_now = cand.best_s.max(FUZZY_WHOLE_FILE_MIN_SIM);
                        if fp.len() < min_now {
                            continue;
                        }
                        *fuzzy_cmp += 1;
                        let s = fp_sim(&cand.fp, fp);
                        if s >= min_now
                            && let Some((_, j)) = self.closest_clean(lines, cand.new_line)
                        {
                            update(cand, s, j);
                        }
                    }
                }
                rem_mult -= eff;
            }
        }
    }

    // Lazily populated parent fingerprints; Pass 1 subtracts in place as hunks
    // are processed top-to-bottom so Pass 2 sees earlier/current subtractions.
    let mut shared_old_fps: Vec<Option<Vec<u16>>> = vec![None; previous.len()];
    let mut stack: Vec<(usize, usize, usize, usize)> = Vec::new();
    let mut rescue: Vec<RescueCandidate> = Vec::new();
    let mut parent_index: Option<ParentBigramIndex> = None;
    let mut rescue_terms: Vec<(usize, u16, usize)> = Vec::new();
    let mut fuzzy_cmp = 0usize;
    // Hunks without live claims only affect later Pass 2 rescues via Pass 1
    // bigram subtraction; defer them and drain lazily only if Pass 2 triggers.
    let mut pending_dead_hunks: Vec<(Range<usize>, Range<usize>)> = Vec::new();

    #[inline]
    fn better_cand(a: (usize, usize, usize), b: (usize, usize, usize)) -> (usize, usize, usize) {
        if b.0 > a.0 || (b.0 == a.0 && b.0 > 0 && b.1 < a.1) {
            b
        } else {
            a
        }
    }

    let run_pass1_hunk = |o_range: Range<usize>,
                          n_range: Range<usize>,
                          shared_old_fps: &mut [Option<Vec<u16>>],
                          parent_index: &mut Option<ParentBigramIndex>,
                          stack: &mut Vec<(usize, usize, usize, usize)>,
                          fuzzy_cmp: &mut usize,
                          want_result: bool|
     -> (Vec<Vec<u16>>, Vec<Option<usize>>) {
        let (o0, o1) = (o_range.start, o_range.end);
        let (n0, n1) = (n_range.start, n_range.end);
        let (m_orig, n_orig) = (o1 - o0, n1 - n0);
        for (slot, j) in shared_old_fps[o0..o1].iter_mut().zip(o0..o1) {
            if slot.is_none() {
                *slot = Some(line_fingerprint(previous.line(j)));
            }
        }
        let new_fps: Vec<Vec<u16>> = (n0..n1).map(|i| line_fingerprint(file.line(i))).collect();
        let mut hunk_result: Vec<Option<usize>> = vec![None; n_orig];

        let center_of = |i: usize| -> usize { ((2 * i + 1) * m_orig) / (2 * n_orig) };
        let eval_line = |i: usize,
                         ro0: usize,
                         ro1: usize,
                         hunk_result: &[Option<usize>],
                         shared_old_fps: &[Option<Vec<u16>>],
                         fuzzy_cmp: &mut usize|
         -> (usize, usize, usize) {
            if hunk_result[i].is_some() || new_fps[i].is_empty() {
                return (0, i, 0);
            }
            let nf = &new_fps[i];
            let center = center_of(i);
            let lo = ro0.max(center.saturating_sub(FUZZY_SEARCH_RADIUS));
            let hi = ro1.min(center + FUZZY_SEARCH_RADIUS + 1);
            let mut b1_sim = 0usize;
            let mut b1_j = 0usize;
            let mut b1_dist = usize::MAX;
            let mut b2_sim = 0usize;
            for j in lo..hi {
                let Some(of) = shared_old_fps[o0 + j].as_deref() else {
                    continue;
                };
                if of.is_empty() {
                    continue;
                }
                *fuzzy_cmp += 1;
                let s = fp_sim(nf, of);
                let d = j.abs_diff(center);
                if s > b1_sim || (s == b1_sim && s > 0 && d < b1_dist) {
                    if b1_sim > b2_sim {
                        b2_sim = b1_sim;
                    }
                    b1_sim = s;
                    b1_j = j;
                    b1_dist = d;
                } else if s > b2_sim {
                    b2_sim = s;
                }
            }
            if b1_sim > 0 {
                (b1_sim * 2 - b2_sim, i, b1_j)
            } else {
                (0, i, 0)
            }
        };

        // Use an exact max-segment-tree over `[0..n_orig)` for hunks large
        // enough to hit O(N^2) equal-certainty rescoring: interior indices
        // whose `±FUZZY_SEARCH_RADIUS` window is unaffected by `(ro0, ro1)`
        // are queried in O(log N) and updated only around the subtracted `best_j`.
        let use_segtree = n_orig > 32;
        let seg_size = if use_segtree {
            n_orig.next_power_of_two()
        } else {
            0
        };
        let mut seg: Vec<(usize, usize, usize)> = if use_segtree {
            let mut tree = vec![(0, usize::MAX, 0); seg_size * 2];
            for i in 0..n_orig {
                tree[seg_size + i] =
                    eval_line(i, 0, m_orig, &hunk_result, shared_old_fps, fuzzy_cmp);
            }
            for k in (1..seg_size).rev() {
                tree[k] = better_cand(tree[k << 1], tree[(k << 1) | 1]);
            }
            tree
        } else {
            Vec::new()
        };

        let seg_update =
            |seg: &mut [(usize, usize, usize)], idx: usize, val: (usize, usize, usize)| {
                let mut p = seg_size + idx;
                seg[p] = val;
                p >>= 1;
                while p > 0 {
                    seg[p] = better_cand(seg[p << 1], seg[(p << 1) | 1]);
                    p >>= 1;
                }
            };
        let seg_query = |seg: &[(usize, usize, usize)], mut l: usize, mut r: usize| {
            let mut acc = (0, usize::MAX, 0);
            l += seg_size;
            r += seg_size;
            while l < r {
                if l & 1 == 1 {
                    acc = better_cand(acc, seg[l]);
                    l += 1;
                }
                if r & 1 == 1 {
                    r -= 1;
                    acc = better_cand(acc, seg[r]);
                }
                l >>= 1;
                r >>= 1;
            }
            acc
        };

        stack.clear();
        stack.push((0, m_orig, 0, n_orig));
        while let Some((ro0, ro1, rn0, rn1)) = stack.pop() {
            if rn0 >= rn1 || ro0 >= ro1 {
                continue;
            }
            let best = if !use_segtree {
                let mut acc = (0, usize::MAX, 0);
                for i in rn0..rn1 {
                    let cand = eval_line(i, ro0, ro1, &hunk_result, shared_old_fps, fuzzy_cmp);
                    acc = better_cand(acc, cand);
                }
                acc
            } else {
                // Find the contiguous interior `[int_lo, int_hi)` within
                // `[rn0, rn1)` whose `±R` window is strictly inside `[ro0, ro1)`.
                let int_lo = if ro0 == 0 {
                    rn0
                } else {
                    let need = ro0 + FUZZY_SEARCH_RADIUS;
                    let (mut l, mut r) = (rn0, rn1);
                    while l < r {
                        let mid = l + (r - l) / 2;
                        if center_of(mid) < need {
                            l = mid + 1;
                        } else {
                            r = mid;
                        }
                    }
                    l
                };
                let int_hi = if ro1 == m_orig {
                    rn1
                } else {
                    let (mut l, mut r) = (int_lo, rn1);
                    while l < r {
                        let mid = l + (r - l) / 2;
                        if center_of(mid) + FUZZY_SEARCH_RADIUS < ro1 {
                            l = mid + 1;
                        } else {
                            r = mid;
                        }
                    }
                    l
                };
                let mut acc = if int_lo < int_hi {
                    seg_query(&seg, int_lo, int_hi)
                } else {
                    (0, usize::MAX, 0)
                };
                for i in rn0..int_lo {
                    let cand = eval_line(i, ro0, ro1, &hunk_result, shared_old_fps, fuzzy_cmp);
                    acc = better_cand(acc, cand);
                }
                for i in int_hi..rn1 {
                    let cand = eval_line(i, ro0, ro1, &hunk_result, shared_old_fps, fuzzy_cmp);
                    acc = better_cand(acc, cand);
                }
                acc
            };
            if best.0 == 0 {
                continue;
            }
            let (_, best_i, best_j) = best;
            hunk_result[best_i] = Some(best_j);
            let mut old_mutated = false;
            if let Some(target_fp) = shared_old_fps[o0 + best_j].as_mut() {
                let before_len = target_fp.len();
                fp_subtract(target_fp, &new_fps[best_i]);
                if target_fp.len() != before_len {
                    old_mutated = true;
                    if let Some(idx) = parent_index.as_mut() {
                        idx.mark_dirty(o0 + best_j);
                    }
                }
            }
            if use_segtree {
                seg_update(&mut seg, best_i, (0, best_i, 0));
                if old_mutated {
                    // Refresh only the contiguous slice of unmatched lines whose
                    // `±FUZZY_SEARCH_RADIUS` window includes `best_j`.
                    let min_c = best_j.saturating_sub(FUZZY_SEARCH_RADIUS);
                    let max_c = best_j + FUZZY_SEARCH_RADIUS;
                    let (mut aff_lo, mut r) = (0usize, n_orig);
                    while aff_lo < r {
                        let mid = aff_lo + (r - aff_lo) / 2;
                        if center_of(mid) < min_c {
                            aff_lo = mid + 1;
                        } else {
                            r = mid;
                        }
                    }
                    let (mut aff_hi, mut r) = (aff_lo, n_orig);
                    while aff_hi < r {
                        let mid = aff_hi + (r - aff_hi) / 2;
                        if center_of(mid) <= max_c {
                            aff_hi = mid + 1;
                        } else {
                            r = mid;
                        }
                    }
                    for i in aff_lo..aff_hi {
                        if hunk_result[i].is_none() {
                            let val =
                                eval_line(i, 0, m_orig, &hunk_result, shared_old_fps, fuzzy_cmp);
                            seg_update(&mut seg, i, val);
                        }
                    }
                }
            }
            // Push right first so left pops first (exact left-before-right DFS).
            if best_i + 1 < rn1 && best_j < ro1 {
                stack.push((best_j, ro1, best_i + 1, rn1));
            }
            if rn0 < best_i && ro0 < best_j + 1 {
                stack.push((ro0, best_j + 1, rn0, best_i));
            }
        }
        if want_result {
            (new_fps, hunk_result)
        } else {
            (Vec::new(), Vec::new())
        }
    };

    for (o_range, n_range) in hunks {
        if n_range.is_empty() {
            continue;
        }
        let start_idx = claim_lines.partition_point(|&line| line < n_range.start);
        let has_live_claims = claim_lines
            .get(start_idx)
            .is_some_and(|&line| line < n_range.end);
        let (o0, o1) = (o_range.start, o_range.end);
        let (n0, n1) = (n_range.start, n_range.end);
        if !has_live_claims {
            if o0 < o1 {
                pending_dead_hunks.push((o_range, n_range));
            }
            continue;
        }

        if o0 < o1 {
            let (new_fps, hunk_result) = run_pass1_hunk(
                o_range,
                n_range,
                &mut shared_old_fps,
                &mut parent_index,
                &mut stack,
                &mut fuzzy_cmp,
                true,
            );
            rescue.clear();
            for &line in &claim_lines[start_idx..] {
                if line >= n1 {
                    break;
                }
                if let Some(rel_j) = hunk_result[line - n0] {
                    guesses.insert(line, o0 + rel_j);
                } else {
                    let fp = &new_fps[line - n0];
                    if fp.len() >= FUZZY_WHOLE_FILE_MIN_SIM {
                        rescue.push(RescueCandidate {
                            new_line: line,
                            fp: fp.clone(),
                            best_s: FUZZY_WHOLE_FILE_MIN_SIM - 1,
                            best_j: None,
                            best_d: usize::MAX,
                        });
                    }
                }
            }
        } else {
            rescue.clear();
            for &line in &claim_lines[start_idx..] {
                if line >= n1 {
                    break;
                }
                let fp = line_fingerprint(file.line(line));
                if fp.len() >= FUZZY_WHOLE_FILE_MIN_SIM {
                    rescue.push(RescueCandidate {
                        new_line: line,
                        fp,
                        best_s: FUZZY_WHOLE_FILE_MIN_SIM - 1,
                        best_j: None,
                        best_d: usize::MAX,
                    });
                }
            }
        }

        // Pass 2: rescue unmatched live claims in this hunk against the parent
        // file's reusable inverted bigram index (reflecting Pass 1 subtractions).
        if !rescue.is_empty() && previous.len() > 0 {
            for (dead_o, dead_n) in pending_dead_hunks.drain(..) {
                let _ = run_pass1_hunk(
                    dead_o,
                    dead_n,
                    &mut shared_old_fps,
                    &mut parent_index,
                    &mut stack,
                    &mut fuzzy_cmp,
                    false,
                );
            }
            let index = parent_index
                .get_or_insert_with(|| ParentBigramIndex::build(previous, &mut shared_old_fps));
            for cand in &mut rescue {
                index.rescue_candidate(cand, &shared_old_fps, &mut rescue_terms, &mut fuzzy_cmp);
                if let Some(j) = cand.best_j {
                    guesses.insert(cand.new_line, j);
                }
            }
        }
    }
    if fuzzy_cmp > 0 {
        crate::store::bump_blame_fuzzy_comparisons(fuzzy_cmp);
    }
    guesses
}

/// A single positive revision can be inspected before deciding whether
/// the walk will need an ancestry index. Reuse the reads in the walk.
struct Tip {
    id: ObjectId,
    revision: Revision,
    components: TreeEntryCache,
    new_link: bool,
    use_worktree: bool,
}

/// Worktree index lookup prepared before opening a commit-graph so missing
/// paths fail fast without reading history indexes.
struct PreparedWorktree {
    head_oid: rgit_kernel::oid::Oid,
    index: crate::store::index::IndexView,
    entry: crate::IndexEntry,
}

/// What [`Repository::blame_with_work`] prepares for the walk.
struct BlameWalk<'a> {
    prepared: Option<Tip>,
    prepared_worktree: Option<PreparedWorktree>,
    trailing_slash: bool,
    revision: Option<&'a BStr>,
    path: &'a [u8],
    options: &'a BlameOptions,
    rename_limit: usize,
    common: &'a crate::fsx::Anchor,
    shallow: &'a HashSet<ObjectId>,
    objects: InspectionObjects,
    commit_graph: Option<&'a WalkGraph>,
    use_bloom: bool,
    /// Set when the check beside the walk refuses the commit-graph.
    damaged: &'a AtomicBool,
}

fn find_index_entry(
    index: &crate::store::index::IndexView,
    path: &[u8],
) -> Option<crate::IndexEntry> {
    let start = index.lower_bound(path);
    (start..start + 4)
        .filter_map(|pos| index.get(pos))
        .take_while(|row| row.path == path)
        .min_by_key(|row| match row.stage {
            0 | 2 => 0,
            3 => 1,
            _ => 2,
        })
        .map(|row| row.to_index_entry())
}

fn tree_entry_to_index_entry(
    path: &[u8],
    mode: TreeMode,
    id: ObjectId,
) -> Option<crate::IndexEntry> {
    let mode = match mode {
        TreeMode::File => 0o100644,
        TreeMode::Executable => 0o100755,
        TreeMode::Symlink => 0o120000,
        TreeMode::Tree | TreeMode::Gitlink => return None,
    };
    Some(crate::IndexEntry {
        path: path.to_vec(),
        mode,
        id,
        stage: 0,
        assume_unchanged: false,
        skip_worktree: false,
        intent_to_add: false,
    })
}

/// Invert edges in the same date/arrival order as the object walk.
/// Prepending each edge makes the oldest child the first candidate,
/// including across merges. No object IDs or per-commit vectors are
/// allocated for indexed history.
struct ReverseChildren<'a> {
    graph: LogGraph<'a>,
    heads: Vec<u32>,
    links: Vec<(u32, u32)>,
}

impl<'a> ReverseChildren<'a> {
    fn build(
        repo: &Repository,
        rows: &'a WalkGraph,
        objects: &mut InspectionObjects,
        start: ObjectId,
        end: ObjectId,
        first_parent: bool,
        damaged: &AtomicBool,
    ) -> Result<Option<Self>, Error> {
        let Some(bottom) = rows.position(start.oid()) else {
            return Ok(None);
        };
        // Loading an unindexed tip would admit all its secondary parents.
        // The object walk follows only the requested chain and stops at A.
        if first_parent && rows.position(end.oid()).is_none() {
            return Ok(None);
        }
        let Some((graph, top)) = LogGraph::checked_tip(rows, end, objects)? else {
            return Ok(None);
        };
        let (_, data) = objects.read(start)?;
        if !crate::rev_list::row_matches(rows, start.kind(), bottom, &data)? {
            return Ok(None);
        }
        let floor = graph.rank(bottom)?;
        let mut seen = BitSet::with_bits(graph.len());
        seen.insert(top);
        let mut heads = vec![u32::MAX; graph.len()];
        let mut links = Vec::new();
        let mut pending = BinaryHeap::from([(graph.time(top), Reverse(0usize), top)]);
        while let Some((_, _, child)) = pending.pop() {
            if damaged.load(Relaxed) {
                return Err(store_corrupt("commit-graph changed during blame"));
            }
            if child == bottom {
                continue;
            }
            crate::store::bump_graph_visited_nodes();
            let parents = graph.parents(child);
            for &parent in parents
                .iter()
                .take(if first_parent { 1 } else { parents.len() })
            {
                // Equal v1 generations can tie at saturation.
                if graph.rank(parent)? < floor {
                    crate::store::bump_graph_pruned_edges(1);
                    continue;
                }
                let Ok(link) = u32::try_from(links.len()) else {
                    return Ok(None);
                };
                if link == u32::MAX {
                    return Ok(None);
                }
                links.push((child, std::mem::replace(&mut heads[parent as usize], link)));
                if seen.insert(parent) {
                    pending.push((graph.time(parent), Reverse(links.len()), parent));
                }
            }
        }
        let mut visited = seen.set_positions();
        visited.truncate(visited.partition_point(|&p| (p as usize) < rows.len()));
        if !rows.covered(&repo.inner.object_database()?, &visited)? {
            return Ok(None);
        }
        if !seen.contains(bottom) {
            return Err(Error::UnsupportedHistory(
                "reverse blame start is not an ancestor",
            ));
        }
        Ok(Some(Self {
            graph,
            heads,
            links,
        }))
    }

    fn children(&self, pos: u32) -> impl Iterator<Item = u32> + '_ {
        let mut link = self.heads[pos as usize];
        std::iter::from_fn(move || {
            let &(child, next) = self.links.get(link as usize)?;
            link = next;
            Some(child)
        })
    }
}

impl Repository {
    /// Blame committed data, using the tracked worktree file when no revision is provided.
    pub fn blame(
        &self,
        revision: Option<&BStr>,
        path: &[u8],
        range: Option<RangeInclusive<usize>>,
    ) -> Result<Blame, Error> {
        let options = BlameOptions {
            range,
            ..BlameOptions::default()
        };
        Ok(self.blame_with_work(revision, path, &options)?.0)
    }

    /// Blame with ignored revisions, whitespace, move, copy and contents controls.
    pub fn blame_with_options(
        &self,
        revision: Option<&BStr>,
        path: &[u8],
        options: &BlameOptions,
    ) -> Result<Blame, Error> {
        Ok(self.blame_with_work(revision, path, options)?.0)
    }

    /// Resolve `--ignore-rev <rev>` to the commit it names.
    pub fn blame_ignore_rev(&self, revision: &BStr) -> Result<ObjectId, Error> {
        let missing = || {
            Error::Other(
                format!(
                    "cannot find revision {} to ignore",
                    String::from_utf8_lossy(revision.as_ref())
                )
                .into(),
            )
        };
        let id = self.resolve(revision).map_err(|_| missing())?;
        let object = self.inner.object_database()?.read_one(id.oid())?;
        if ObjectKind::from(object.kind) != ObjectKind::Commit {
            return Err(Error::Other(
                format!("cannot find revision {id} to ignore").into(),
            ));
        }
        Ok(id)
    }

    /// Default ignore list for blame, relative to the worktree root.
    /// A bare repository supplies the same path from HEAD's tree.
    pub fn blame_default_ignore_revs(&self) -> Result<Vec<ObjectId>, Error> {
        const NAME: &[u8] = b".git-blame-ignore-revs";
        let data = if self.work_dir().is_some() {
            let Some(bytes) =
                crate::store::read_optional(&self.worktree_anchor()?, NAME, 16 * 1024 * 1024)?
            else {
                return Ok(Vec::new());
            };
            bytes
        } else {
            let Some(id) = self.inner.head_id()? else {
                return Ok(Vec::new());
            };
            let mut objects = InspectionObjects::new(self, &self.common_anchor()?)?;
            let tree = objects.tree_id(id.into(), self.object_hash())?;
            let Some((TreeMode::File | TreeMode::Executable, id)) =
                crate::inspection::find_tree_entry(&mut objects, tree, NAME)?
            else {
                return Ok(Vec::new());
            };
            let (kind, bytes) = objects.read(id)?;
            if kind != ObjectKind::Blob {
                return Err(Error::UnexpectedKind {
                    expected: ObjectKind::Blob,
                    actual: kind,
                });
            }
            bytes
        };
        self.blame_ignore_revs_file(&data)
    }

    /// Parse an ignore-revs file: one full object name per line. Text after
    /// `#` and surrounding whitespace are ignored.
    pub fn blame_ignore_revs_file(&self, data: &[u8]) -> Result<Vec<ObjectId>, Error> {
        let width = 2 * self.object_hash().byte_len();
        let mut ids = Vec::new();
        for line in data.split(|&b| b == b'\n') {
            let line = line
                .iter()
                .position(|&b| b == b'#')
                .map_or(line, |comment| &line[..comment])
                .trim_ascii();
            if line.is_empty() {
                continue;
            }
            if line.len() != width || !line.iter().all(u8::is_ascii_hexdigit) {
                return Err(Error::Other(
                    format!("invalid object name: {}", String::from_utf8_lossy(line)).into(),
                ));
            }
            ids.push(ObjectId::from_hex(line)?);
        }
        Ok(ids)
    }

    fn resolve_head_oid(&self) -> Result<rgit_kernel::oid::Oid, Error> {
        match self.inner.head_id()? {
            Some(oid) => Ok(oid),
            None => {
                self.commit_id(BStr::new(b"HEAD"))?;
                Err(Error::Other("no such ref: HEAD".into()))
            }
        }
    }

    fn append_merge_heads(&self, parents: &mut Vec<ObjectId>) -> Result<(), Error> {
        if let Some(heads) =
            crate::store::read_optional(&self.git_dir_anchor()?, b"MERGE_HEAD", 64 * 1024)?
        {
            for line in heads.split(|&b| b == b'\n').filter(|line| !line.is_empty()) {
                let id = ObjectId::from_hex(line)?;
                if id.kind() != self.object_hash() || parents.len() >= 128 {
                    return Err(store_corrupt("Invalid blame merge parents"));
                }
                if !parents.contains(&id) {
                    parents.push(id);
                }
            }
        }
        Ok(())
    }

    fn blame_with_work(
        &self,
        revision: Option<&BStr>,
        path: &[u8],
        options: &BlameOptions,
    ) -> Result<(Blame, usize), Error> {
        let trailing_slash = path.ends_with(b"/");
        let checked_path = path.strip_suffix(b"/").unwrap_or(path);
        if validate_path(checked_path).is_err() {
            return Err(Error::InvalidPath(path.to_vec()));
        }
        self.inspection_execution_policy()?;
        for config in std::iter::once(self.inner.config())
            .chain(self.inner.worktree_config())
            .filter(|_| !options.no_textconv)
        {
            if config
                .entries()
                .iter()
                .any(|entry| entry.section.as_ref() == b"diff" && entry.name == b"textconv")
            {
                return Err(Error::UnsupportedCapability("blame text conversion"));
            }
        }
        let rename_limit = match self.config_cow("diff.renamelimit") {
            None => 1000,
            Some(raw) => match crate::store::config_query::parse_integer(&raw) {
                Ok(0) => usize::MAX,
                Ok(n) if n < 0 => 1000,
                Ok(n) => usize::try_from(n).unwrap_or(usize::MAX),
                Err(_) => return Err(Error::UnsupportedCapability("diff.renameLimit")),
            },
        };
        let common = self.common_anchor()?;
        let limits = GraphLimits::default();
        let shallow = self.history_boundaries(&common, limits)?;
        let mut objects = InspectionObjects::new(self, &common)?;
        objects.expect_long_walk();
        let hash = self.object_hash();
        let use_bloom = self.config_bool("commitgraph.readchangedpaths")? != Some(false);
        let use_graph = shallow.is_empty()
            && self.config_bool("core.commitgraph")? != Some(false)
            && !objects.has_replacements();
        let single_rev: Option<&[u8]> =
            if !trailing_slash && !options.reverse && options.contents.is_none() {
                match revision {
                    Some(name) if !name.windows(2).any(|pair| pair == b"..") => Some(name.as_ref()),
                    None if self.work_dir().is_none() => Some(b"HEAD".as_slice()),
                    _ => None,
                }
            } else {
                None
            };
        let mut prepared = if use_graph && let Some(name) = single_rev {
            let (id, revision) = if name == b"HEAD" {
                let head_oid = self.resolve_head_oid()?;
                let (id, data) = objects.peel_commit(head_oid.into(), hash)?;
                (id, parse_commit_revision(id, &data, &shallow)?)
            } else {
                let id = self.commit_id(BStr::new(name))?;
                let revision = read_commit(&mut objects, id, &shallow)?;
                (id, revision)
            };
            let mut components = TreeEntryCache::default();
            let entry =
                find_tree_entry_cached(&mut objects, &mut components, revision.tree, path, hash)?;
            match entry {
                None => {
                    return Err(Error::MissingPath {
                        path: path.to_vec(),
                        revision: name.to_vec(),
                    });
                }
                Some(entry) if blameable_entry(entry).is_none() => {
                    return Err(Error::UnsupportedCapability(
                        "blame requires a regular file or symlink",
                    ));
                }
                _ => {}
            }
            // A link introduced by this commit has no history to walk.
            // Prove it against the actual trees, including exact renames,
            // before paying to open and verify a repository-wide graph.
            let new_link = if options.copies.is_none()
                && let Some((TreeMode::Symlink, target)) = entry
                && let Some(parent) = revision.single_parent()
            {
                let old = read_commit(&mut objects, parent, &shallow)?;
                find_tree_entry_cached(&mut objects, &mut components, old.tree, path, hash)?
                    .is_none()
                    && rename_candidates(
                        &mut objects,
                        revision.tree,
                        old.tree,
                        hash,
                        FileKind::Symlink,
                        target,
                        rename_limit,
                    )?
                    .is_empty()
            } else {
                false
            };
            Some(Tip {
                id,
                revision,
                components,
                new_link,
                use_worktree: false,
            })
        } else {
            None
        };
        let prepared_worktree = if !trailing_slash
            && !options.reverse
            && options.contents.is_none()
            && revision.is_none()
            && self.work_dir().is_some()
        {
            let head_oid = self.resolve_head_oid()?;
            let index = self.read_index_view(&self.git_dir_anchor()?)?;
            let entry = match find_index_entry(&index, path) {
                Some(entry) => {
                    if entry.mode == 0o160000 {
                        return Err(Error::UnsupportedCapability(
                            "blame requires a regular file or symlink",
                        ));
                    }
                    entry
                }
                None => {
                    let (head_commit, head_data) = objects.peel_commit(head_oid.into(), hash)?;
                    let head_rev = parse_commit_revision(head_commit, &head_data, &shallow)?;
                    let mut components = TreeEntryCache::default();
                    let entry = find_tree_entry_cached(
                        &mut objects,
                        &mut components,
                        head_rev.tree,
                        path,
                        hash,
                    )?
                    .and_then(|(mode, oid)| tree_entry_to_index_entry(path, mode, oid))
                    .ok_or_else(|| Error::MissingPath {
                        path: path.to_vec(),
                        revision: b"HEAD".to_vec(),
                    })?;
                    prepared = Some(Tip {
                        id: head_commit,
                        revision: head_rev,
                        components,
                        new_link: false,
                        use_worktree: true,
                    });
                    entry
                }
            };
            Some(PreparedWorktree {
                head_oid,
                index,
                entry,
            })
        } else {
            None
        };
        let commit_graph =
            if use_graph && !trailing_slash && !prepared.as_ref().is_some_and(|tip| tip.new_link) {
                // Only the requested path has filter keys. Each row it answers
                // for skips reading that commit's trees.
                let keys = if use_bloom { &[path][..] } else { &[] };
                WalkGraph::load_deferred_for_paths(&common.sub(b"objects")?, hash, keys)?
            } else {
                None
            };
        // Checksums and generation data are checked beside a long walk, and
        // nothing is returned unless they pass.
        let walk = |damaged: &AtomicBool| {
            self.blame_walk(BlameWalk {
                prepared,
                prepared_worktree,
                trailing_slash,
                revision,
                path,
                options,
                rename_limit,
                common: &common,
                shallow: &shallow,
                objects,
                commit_graph: commit_graph.as_ref(),
                use_bloom,
                damaged,
            })
        };
        match &commit_graph {
            Some(graph) => graph.verified_beside(walk)?,
            None => walk(&AtomicBool::new(false)),
        }
    }

    fn blame_walk(&self, request: BlameWalk<'_>) -> Result<(Blame, usize), Error> {
        use std::collections::hash_map::Entry;

        let BlameWalk {
            prepared,
            prepared_worktree,
            trailing_slash,
            revision,
            path,
            options,
            rename_limit,
            common,
            shallow,
            mut objects,
            mut commit_graph,
            use_bloom,
            damaged,
        } = request;
        let limits = GraphLimits::default();
        let hash = self.object_hash();
        let name: &[u8] = revision.map_or(b"HEAD".as_slice(), AsRef::as_ref);
        let mut children = HashMap::<ObjectId, Vec<ObjectId>>::new();
        let mut indexed_children = None;
        let (mut prepared_revision, mut tree_components, new_link, prepared_tip) = match prepared {
            Some(tip) => (
                Some(tip.revision),
                tip.components,
                tip.new_link,
                Some((tip.id, tip.use_worktree)),
            ),
            None => (None, TreeEntryCache::default(), false, None),
        };
        let (tip, excluded, use_worktree, rev_label): (ObjectId, HashSet<ObjectId>, bool, &[u8]) =
            if let Some((tip_id, use_wt)) = prepared_tip {
                (tip_id, HashSet::new(), use_wt, name)
            } else if options.reverse {
                if revision.is_none() || options.contents.is_some() {
                    return Err(Error::UnsupportedCapability(
                        "reverse blame requires a starting revision",
                    ));
                }
                let (start_name, end) = name
                    .windows(2)
                    .position(|w| w == b"..")
                    .map_or((name, b"HEAD".as_slice()), |i| (&name[..i], &name[i + 2..]));
                let end_ref = if end.is_empty() {
                    b"HEAD".as_slice()
                } else {
                    end
                };
                let endpoints = self.commit_ids(&[BStr::new(start_name), BStr::new(end_ref)])?;
                if trailing_slash {
                    return Err(Error::MissingPath {
                        path: path.to_vec(),
                        revision: start_name.to_vec(),
                    });
                }
                let (start, end) = (endpoints[0], endpoints[1]);
                if let Some(rows) = commit_graph
                    && !self.has_history_overrides(common, limits)?
                {
                    indexed_children = ReverseChildren::build(
                        self,
                        rows,
                        &mut objects,
                        start,
                        end,
                        options.first_parent,
                        damaged,
                    )?;
                }
                if indexed_children.is_none() {
                    commit_graph = None;
                    // Reverse only edges reachable from the requested end. The
                    // normal claim walk then starts at A and can only visit A's
                    // descendants. Stop building the graph at A, even on merges.
                    let mut graph = crate::rev_list::QueryWalk::new(self, limits)?;
                    let mut seen = HashSet::from([end]);
                    let mut pending = BinaryHeap::from([(graph.node(end)?.time, Reverse(0), end)]);
                    while let Some((_, _, child)) = pending.pop() {
                        if child == start {
                            continue;
                        }
                        let mut parents = graph.node(child)?.parents.clone();
                        if options.first_parent {
                            parents.truncate(1);
                        }
                        for parent in parents {
                            children.entry(parent).or_default().push(child);
                            if seen.insert(parent) {
                                let time = graph.node(parent)?.time;
                                pending.push((time, Reverse(seen.len()), parent));
                            }
                        }
                    }
                    // The oldest child comes first.
                    children.values_mut().for_each(|ids| ids.reverse());
                    if !seen.contains(&start) {
                        return Err(Error::UnsupportedHistory(
                            "reverse blame start is not an ancestor",
                        ));
                    }
                }
                (start, HashSet::new(), false, start_name)
            } else if let Some(at) = name.windows(2).position(|pair| pair == b"..") {
                let left = if name[..at].is_empty() {
                    b"HEAD".as_slice()
                } else {
                    &name[..at]
                };
                let right = if name[at + 2..].is_empty() {
                    b"HEAD".as_slice()
                } else {
                    &name[at + 2..]
                };
                let endpoints = self.commit_ids(&[BStr::new(left), BStr::new(right)])?;
                let (start, tip) = (endpoints[0], endpoints[1]);
                if trailing_slash {
                    let rev = if start == tip {
                        self.commit_id(BStr::new(b"HEAD"))?;
                        b"HEAD".as_slice()
                    } else {
                        right
                    };
                    return Err(Error::MissingPath {
                        path: path.to_vec(),
                        revision: rev.to_vec(),
                    });
                }
                // Stop on every edge entering A's ancestry, including a side
                // branch that forked from an ancestor of A.
                let excluded = crate::rev_list::QueryWalk::new(self, limits)?.reachable([start])?;
                // When both ends resolve to the same commit there is no
                // positive revision left. Git uses the normal worktree tip.
                if start == tip {
                    (
                        self.commit_id(BStr::new(b"HEAD"))?,
                        excluded,
                        true,
                        b"HEAD".as_slice(),
                    )
                } else {
                    (tip, excluded, false, right)
                }
            } else {
                let tip = if let Some(ready) = &prepared_worktree {
                    if commit_graph.is_some_and(|g| g.position(ready.head_oid).is_some()) {
                        ObjectId::from(ready.head_oid)
                    } else {
                        let (id, data) = objects.peel_commit(ready.head_oid.into(), hash)?;
                        prepared_revision = Some(parse_commit_revision(id, &data, shallow)?);
                        id
                    }
                } else if revision.is_none() {
                    let head_oid = self.resolve_head_oid()?;
                    if commit_graph.is_some_and(|g| g.position(head_oid).is_some()) {
                        ObjectId::from(head_oid)
                    } else {
                        let (id, data) = objects.peel_commit(head_oid.into(), hash)?;
                        prepared_revision = Some(parse_commit_revision(id, &data, shallow)?);
                        id
                    }
                } else if name == b"HEAD" {
                    let head_oid = self.resolve_head_oid()?;
                    let (id, data) = objects.peel_commit(head_oid.into(), hash)?;
                    prepared_revision = Some(parse_commit_revision(id, &data, shallow)?);
                    id
                } else {
                    self.commit_id(BStr::new(name))?
                };
                (tip, HashSet::new(), revision.is_none(), name)
            };
        if trailing_slash {
            return Err(Error::MissingPath {
                path: path.to_vec(),
                revision: rev_label.to_vec(),
            });
        }
        let mut blame = Blame {
            origins: Vec::new(),
            lines: Vec::new(),
        };
        let mut walk = Walk {
            options,
            lines: LineKeys::new(options.ignore_whitespace),
            marks: Vec::new(),
            first: 0,
            block_work: 0,
        };
        let mut revisions = IdMap::default();
        let mut origin_commits: IdMap<Vec<u8>> = IdMap::default();
        let mut leaf_cache = LeafTreeCache::default();
        #[cfg(unix)]
        let mut prefetched_revs: IdMap<Revision> = IdMap::default();
        let mut graph_seen = BitSet::with_bits(commit_graph.map_or(0, WalkGraph::len));
        let mut seen_commits = 0usize;
        let mut cached_files = IdMap::default();
        let mut copy_blobs = CopyBlobCache::default();
        #[cfg(unix)]
        let mut prefetched_blobs = PrefetchedBlobs::default();
        #[cfg(unix)]
        let mut upcoming_blobs: VecDeque<ObjectId> = VecDeque::new();
        #[cfg(unix)]
        let mut blob_prefetcher: Option<BlobPrefetcher> = None;
        #[cfg(unix)]
        let mut tree_pool: Option<TreeBatchPool> = None;
        #[cfg(unix)]
        let mut batch_ready = 32usize;
        #[cfg(unix)]
        let mut batch = 512usize;
        #[cfg(unix)]
        let mut unindexed_batch = 256usize;
        let mut byte_count = 0usize;
        let mut link_count = 0usize;
        let mut parents = vec![tip];
        let mut in_index = false;
        let working = if let Some(contents) = &options.contents {
            let id =
                crate::write::hash_object(self.object_hash(), ObjectKind::Blob, &contents.data)?;
            // Like C Git, `--contents` inherits the index entry's mode class
            // when the path is in the index, and defaults to a regular file
            // otherwise (including bare repositories).
            let kind = if self.work_dir().is_some() {
                let index = self.read_index_view(&self.git_dir_anchor()?)?;
                let entry = find_index_entry(&index, path);
                in_index = entry.as_ref().is_some_and(|row| row.mode != 0o160000);
                if use_worktree && entry.as_ref().is_some_and(|row| row.stage != 0) {
                    self.append_merge_heads(&mut parents)?;
                }
                if entry.is_some_and(|row| row.mode == 0o120000) {
                    FileKind::Symlink
                } else {
                    FileKind::Regular
                }
            } else {
                FileKind::Regular
            };
            Some((
                Arc::new(walk.lines.file(id, contents.data.clone(), None)?),
                Some(kind),
            ))
        } else if use_worktree && self.work_dir().is_some() {
            let (index, entry) = match prepared_worktree {
                Some(ready) => (ready.index, ready.entry),
                None => {
                    let index = self.read_index_view(&self.git_dir_anchor()?)?;
                    let entry = match find_index_entry(&index, path) {
                        Some(entry) => {
                            if entry.mode == 0o160000 {
                                return Err(Error::UnsupportedCapability(
                                    "blame requires a regular file or symlink",
                                ));
                            }
                            entry
                        }
                        None => {
                            let head_rev = match prepared_revision.take() {
                                Some(rev) => rev,
                                None => read_commit(&mut objects, tip, shallow)?,
                            };
                            let entry = find_tree_entry_cached(
                                &mut objects,
                                &mut tree_components,
                                head_rev.tree,
                                path,
                                hash,
                            )?
                            .and_then(|(mode, oid)| tree_entry_to_index_entry(path, mode, oid))
                            .ok_or_else(|| Error::MissingPath {
                                path: path.to_vec(),
                                revision: rev_label.to_vec(),
                            })?;
                            prepared_revision = Some(head_rev);
                            entry
                        }
                    };
                    (index, entry)
                }
            };
            // A conflict stage supplies mode and path for the anchored
            // worktree read. Only actual commits can supply blame origins.
            if entry.stage != 0 {
                self.append_merge_heads(&mut parents)?;
            }
            let anchor = self.worktree_anchor()?;
            let disk_meta = anchor
                .lstat(&entry.path)?
                .ok_or_else(|| Error::MissingWorktreePath(path.to_vec()))?;
            let (file, kind) = match disk_meta.kind {
                crate::fsx::Kind::Symlink => {
                    // Never follow the symlink target on disk; blame the raw
                    // link target bytes through the handle-anchored worktree.
                    crate::write::failpoint("inspect.before-leaf-open")?;
                    let data = anchor.read_link(&entry.path)?;
                    if anchor.lstat(&entry.path)? != Some(disk_meta) {
                        return Err(Error::UnsupportedCapability(
                            "tracked path changed while opening",
                        ));
                    }
                    let id =
                        crate::write::hash_object(self.object_hash(), ObjectKind::Blob, &data)?;
                    (
                        Arc::new(walk.lines.file(id, data, None)?),
                        FileKind::Symlink,
                    )
                }
                crate::fsx::Kind::Dir => {
                    return Err(Error::UnsupportedCapability(
                        "blame requires a regular file or symlink",
                    ));
                }
                crate::fsx::Kind::Other => {
                    return Err(Error::UnsupportedCapability(
                        "special tracked worktree file",
                    ));
                }
                crate::fsx::Kind::File { .. } => {
                    // Only `.gitattributes` along ancestor directories can affect `path`.
                    let mut attr_entries = Vec::new();
                    let mut push_attr = |attr_path: &[u8]| {
                        if let Some(row) = index.stage_zero(attr_path)
                            && !row.intent_to_add
                            && row.mode & 0o170000 == 0o100000
                        {
                            attr_entries.push(row.to_index_entry());
                        }
                    };
                    push_attr(b".gitattributes");
                    for (offset, &byte) in path.iter().enumerate() {
                        if byte == b'/' {
                            let mut attr_path =
                                Vec::with_capacity(offset + b"/.gitattributes".len());
                            attr_path.extend_from_slice(&path[..offset]);
                            attr_path.extend_from_slice(b"/.gitattributes");
                            push_attr(&attr_path);
                        }
                    }
                    let mut reader = WorktreeRead::new_lazy(self, &anchor, common, attr_entries)?;
                    reader.ensure_metadata(&entry.path)?;
                    // With `core.symlinks = false`, an indexed symlink is stored
                    // as a regular file on disk; read its raw bytes without
                    // text filters and classify the disk entry as regular.
                    let version = if entry.mode == 0o120000 && !self.inner.settings().symlinks {
                        reader.version(&entry)?
                    } else {
                        reader.blame_version(&entry)?
                    }
                    .ok_or_else(|| Error::MissingWorktreePath(path.to_vec()))?;
                    (
                        Arc::new(walk.lines.file(version.id, version.data, None)?),
                        FileKind::Regular,
                    )
                }
            };
            Some((file, Some(kind)))
        } else {
            None
        };
        let mut sources = Vec::new();
        let mut found_in_parents = false;
        for commit in parents {
            let mut parent = match prepared_revision.take() {
                Some(parent) => parent,
                None => read_commit(&mut objects, commit, shallow)?,
            };
            if let Some(graph) = commit_graph
                && let Some(pos) = graph.position(commit.oid())
            {
                let matches = graph.tree(pos)? == parent.tree.oid()
                    && graph
                        .parents(pos)
                        .iter()
                        .map(|&p| graph.id(p))
                        .eq(parent.parents_iter().map(|p| p.oid()));
                if matches {
                    parent.graph_pos = Some(pos);
                } else {
                    commit_graph = None;
                }
            }
            if let Some(entry) =
                find_tree_entry_cached(&mut objects, &mut tree_components, parent.tree, path, hash)?
            {
                let Some((kind, file_id)) = blameable_entry(entry) else {
                    if working.is_none() {
                        return Err(Error::UnsupportedCapability(
                            "blame requires a regular file or symlink",
                        ));
                    }
                    continue;
                };
                found_in_parents = true;
                if let Some((_, Some(working_kind))) = &working
                    && kind != *working_kind
                {
                    continue;
                }
                let file = if let Some((working_file, _)) = &working
                    && working_file.id == file_id
                {
                    Arc::clone(working_file)
                } else {
                    let near = working.as_ref().map(|(file, _)| file.as_ref());
                    read_file(
                        &mut objects,
                        &mut cached_files,
                        #[cfg(unix)]
                        &mut prefetched_blobs,
                        #[cfg(unix)]
                        blob_prefetcher.as_mut(),
                        &mut walk.lines,
                        file_id,
                        near,
                    )?
                };
                sources.push((
                    Source {
                        commit,
                        path: Arc::from(path),
                    },
                    kind,
                    file,
                ));
                if let Some(pos) = parent.graph_pos {
                    if graph_seen.insert(pos) {
                        seen_commits += 1;
                    }
                } else {
                    seen_commits += 1;
                }
                revisions.insert(commit, parent);
            }
        }
        if !found_in_parents && options.contents.is_some() && !in_index {
            return Err(Error::MissingPath {
                path: path.to_vec(),
                revision: rev_label.to_vec(),
            });
        }
        let tip_file = working
            .map(|(file, _)| file)
            .or_else(|| sources.first().map(|(_, _, file)| Arc::clone(file)))
            .ok_or_else(|| Error::MissingPath {
                path: path.to_vec(),
                revision: rev_label.to_vec(),
            })?;
        let slice = if let Some(range) = options.range.clone() {
            let (first, last) = range.into_inner();
            if first < 1 || first > last || first > tip_file.len() {
                return Err(Error::UnsupportedCapability("blame range outside file"));
            }
            first - 1..last.min(tip_file.len())
        } else {
            0..tip_file.len()
        };
        walk.marks = vec![0; slice.len()];
        walk.first = slice.start;
        let mut owners = vec![None; slice.len()];
        let mut claims: Vec<_> = slice
            .clone()
            .map(|i| Claim {
                line: i as u32,
                destination: i as u32,
                first: false,
            })
            .collect();
        let mut pending = Pending::default();
        // Reverse blame moves toward newer commits, so it takes the oldest
        // first. Equal ranks take the latest entry first.
        let rank_of = |revision: &Revision| match revision.graph_pos.zip(commit_graph) {
            _ if options.reverse => (0, revision.time.saturating_neg()),
            Some((pos, graph)) => (graph.level(pos), revision.time),
            None => (u64::MAX, revision.time),
        };
        let previous = sources
            .first()
            .map(|(source, _, _)| (source.commit, source.path.to_vec()));
        for (source, kind, file) in &sources {
            let passed = if tip_file.id == file.id {
                std::mem::take(&mut claims)
            } else {
                walk.pass(file, &tip_file, &mut claims)
            };
            let rank = rank_of(&revisions[&source.commit]);
            pending.push(rank, source.clone(), *kind, Arc::clone(file), passed);
        }
        for (source, kind, file) in sources {
            let passed = walk.moves(&file, &tip_file, &mut claims)?;
            let rank = rank_of(&revisions[&source.commit]);
            pending.push(rank, source, kind, file, passed);
        }
        if !claims.is_empty() {
            let origin = blame.origins.len();
            blame.origins.push(Origin {
                id: ObjectId::null(self.object_hash()),
                path: path.to_vec(),
                commit: None,
                boundary: false,
                range_boundary: false,
                previous,
                contents: options
                    .contents
                    .as_ref()
                    .map(|contents| contents.label.clone()),
            });
            for claim in claims {
                let line = claim.line as usize;
                owners[claim.destination as usize - slice.start] = Some((origin, line));
            }
        }
        let mut origins: FxHashMap<Source, usize> = FxHashMap::default();
        let mut steps = 0usize;
        while let Some((source, kind, file, mut claims)) = pending.pop() {
            if damaged.load(Relaxed) {
                return Err(store_corrupt("commit-graph changed during blame"));
            }
            steps = steps.saturating_add(claims.len());
            let revision = &revisions[&source.commit];
            let tree = revision.tree;
            let graph_pos = revision.graph_pos;
            let first_parent_id = revision.first_parent;
            let range_boundary = excluded.contains(&source.commit);
            leaf_cache.sync_path(&source.path);
            // Stay on dense graph positions while the first parent owns
            // every claim. A filter miss proves this, and otherwise the
            // parent's tree entry decides. Git gives the whole file to the
            // first parent that has it unchanged, so a merge needs no look
            // at its other parents. A changed path falls through to the
            // general case, which finds these lookups cached.
            if (!options.reverse || indexed_children.is_some())
                && !range_boundary
                && (options.reverse || first_parent_id.is_some())
                && let Some(pos) = graph_pos
                && let Some(graph) = commit_graph
            {
                let mut cur_pos = pos;
                let mut current_tree: Option<ObjectId> = Some(tree);
                // Bloom filters describe an edge to the first parent only.
                // On a reverse walk the filter belongs to the child.
                let step = |pos| {
                    if let Some(index) = &indexed_children {
                        let next = index.children(pos).next()?;
                        if next as usize >= graph.len() {
                            return None;
                        }
                        Some((
                            next,
                            graph.parents(next).first() == Some(&pos) && graph.unchanged(next),
                        ))
                    } else {
                        Some((*graph.parents(pos).first()?, graph.unchanged(pos)))
                    }
                };
                while let Some((next, unchanged)) = step(cur_pos) {
                    if cur_pos != pos
                        && !excluded.is_empty()
                        && excluded.contains(&ObjectId::from(graph.id(cur_pos)))
                    {
                        break;
                    }
                    if use_bloom && source.path.as_ref() == path && unchanged {
                        current_tree = None;
                    } else {
                        let cur_tree = match current_tree {
                            Some(t) => t,
                            None => graph.tree(cur_pos)?.into(),
                        };
                        let next_tree: ObjectId = graph.tree(next)?.into();
                        if next_tree != cur_tree {
                            #[cfg(unix)]
                            if seen_commits >= batch_ready
                                && excluded.is_empty()
                                && !leaf_cache.contains_key(&next_tree)
                            {
                                let ran = batch_tree_entries(
                                    &mut objects,
                                    &mut tree_pool,
                                    &mut leaf_cache,
                                    &mut upcoming_blobs,
                                    graph,
                                    cur_pos,
                                    step,
                                    &source.path,
                                    // Filters describe the requested path only.
                                    use_bloom && source.path.as_ref() == path,
                                    batch,
                                    hash,
                                )?;
                                if ran {
                                    batch = (batch * 2).min(MAX_BATCH);
                                    batch_ready = seen_commits + 1;
                                    feed_blob_prefetcher(
                                        &objects,
                                        &mut blob_prefetcher,
                                        &mut upcoming_blobs,
                                        &cached_files,
                                        &mut prefetched_blobs,
                                        file.id,
                                        file.data.len(),
                                    );
                                } else {
                                    // A short merge side-branch should not
                                    // disable batching for `batch` (up to 16k)
                                    // commits on the main line.
                                    batch_ready = seen_commits + 64;
                                }
                            }
                            let found = find_tree_entry_with_leaf(
                                &mut objects,
                                &mut leaf_cache,
                                next_tree,
                                hash,
                            )?;
                            if found.and_then(blameable_entry) != Some((kind, file.id)) {
                                break;
                            }
                        }
                        current_tree = Some(next_tree);
                    }
                    if damaged.load(Relaxed) {
                        return Err(store_corrupt("commit-graph changed during blame"));
                    }
                    cur_pos = next;
                    link_count += 1;
                    if link_count > limits.max_parent_links {
                        return Err(store_corrupt("Blame parent link limit exceeded"));
                    }
                    if graph_seen.insert(cur_pos) {
                        seen_commits += 1;
                        if seen_commits > limits.max_commits {
                            return Err(store_corrupt("Blame history limit exceeded"));
                        }
                    }
                    // Let other branches catch up, so that claims meeting at
                    // a shared ancestor continue together.
                    let next_rank = if options.reverse {
                        (0, graph.time(cur_pos).saturating_neg())
                    } else {
                        (graph.level(cur_pos), graph.time(cur_pos))
                    };
                    if pending.next_rank().is_some_and(|rank| rank >= next_rank) {
                        break;
                    }
                }
                if cur_pos != pos {
                    let parent: ObjectId = graph.id(cur_pos).into();
                    if let Entry::Vacant(entry) = revisions.entry(parent) {
                        entry.insert(graph_revision(graph, cur_pos)?);
                    }
                    let source = Source {
                        commit: parent,
                        path: source.path,
                    };
                    let rank = rank_of(&revisions[&parent]);
                    pending.push(rank, source, kind, file, claims);
                    continue;
                }
            } else if !options.reverse
                && commit_graph.is_none()
                && !range_boundary
                && !new_link
                && let Some(mut next_id) = first_parent_id
            {
                // Unindexed first-parent fast loop: stay off `Pending` (avoiding
                // O(claims) scans per unchanged commit), avoid retaining passed
                // linear commits in `revisions` when no sibling branches exist,
                // and batch tree lookups + blob prefetches in parallel on Unix.
                let mut cur_commit = source.commit;
                let mut cur_tree = tree;
                let mut cur_rev: Option<Revision> = None;
                let mut stepped_count = 0usize;
                #[cfg(unix)]
                let mut ran_batch = false;
                loop {
                    if stepped_count > 0 && !excluded.is_empty() && excluded.contains(&cur_commit) {
                        break;
                    }
                    #[cfg(unix)]
                    let next_rev_opt = prefetched_revs.remove(&next_id);
                    #[cfg(not(unix))]
                    let next_rev_opt: Option<Revision> = None;
                    let (next_tree, next_first, next_time, loaded_next_rev, was_cached) =
                        if let Some(existing) = revisions.get(&next_id) {
                            (
                                existing.tree,
                                existing.first_parent,
                                existing.time,
                                None,
                                true,
                            )
                        } else if let Some(rev) = next_rev_opt {
                            (rev.tree, rev.first_parent, rev.time, Some(rev), false)
                        } else {
                            let rev = read_commit(&mut objects, next_id, shallow)?;
                            (rev.tree, rev.first_parent, rev.time, Some(rev), false)
                        };
                    if next_tree != cur_tree {
                        #[cfg(unix)]
                        if seen_commits >= batch_ready
                            && excluded.is_empty()
                            && !leaf_cache.contains_key(&next_tree)
                        {
                            let ran = batch_unindexed_first_parent(
                                &mut objects,
                                &mut tree_pool,
                                &mut leaf_cache,
                                &mut upcoming_blobs,
                                &revisions,
                                &mut prefetched_revs,
                                next_tree,
                                next_first,
                                &source.path,
                                shallow,
                                pending.next_rank(),
                                unindexed_batch,
                                hash,
                            )?;
                            if ran {
                                ran_batch = true;
                                batch_ready = seen_commits + 1;
                                feed_blob_prefetcher(
                                    &objects,
                                    &mut blob_prefetcher,
                                    &mut upcoming_blobs,
                                    &cached_files,
                                    &mut prefetched_blobs,
                                    file.id,
                                    file.data.len(),
                                );
                            } else {
                                batch_ready = seen_commits + 64;
                            }
                        }
                        let found = find_tree_entry_with_leaf(
                            &mut objects,
                            &mut leaf_cache,
                            next_tree,
                            hash,
                        )?;
                        if found.and_then(blameable_entry) != Some((kind, file.id)) {
                            // Keep the just-read parent revision so the general
                            // path below does not re-read it from ODB.
                            if let Some(rev) = loaded_next_rev {
                                #[cfg(unix)]
                                {
                                    prefetched_revs.insert(next_id, rev);
                                }
                                #[cfg(not(unix))]
                                {
                                    if !revisions.contains_key(&next_id) {
                                        seen_commits += 1;
                                        if seen_commits > limits.max_commits {
                                            return Err(store_corrupt(
                                                "Blame history limit exceeded",
                                            ));
                                        }
                                        revisions.insert(next_id, rev);
                                    }
                                }
                            }
                            break;
                        }
                    }
                    // Commit `next_id` owns the entire file unchanged!
                    if !was_cached {
                        seen_commits += 1;
                        if seen_commits > limits.max_commits {
                            return Err(store_corrupt("Blame history limit exceeded"));
                        }
                    }
                    link_count += 1;
                    if link_count > limits.max_parent_links {
                        return Err(store_corrupt("Blame parent link limit exceeded"));
                    }
                    if let Some(rev) = loaded_next_rev {
                        if pending.order.is_empty() {
                            cur_rev = Some(rev);
                        } else {
                            revisions.insert(next_id, rev);
                            cur_rev = None;
                        }
                    } else {
                        cur_rev = None;
                    }
                    cur_commit = next_id;
                    cur_tree = next_tree;
                    stepped_count += 1;
                    let next_rank = (u64::MAX, next_time);
                    if pending.next_rank().is_some_and(|rank| rank >= next_rank) {
                        break;
                    }
                    let Some(following) = next_first else {
                        break;
                    };
                    next_id = following;
                }
                #[cfg(unix)]
                if ran_batch {
                    if stepped_count >= unindexed_batch {
                        unindexed_batch = (unindexed_batch * 2).min(4096);
                    } else if stepped_count < unindexed_batch / 2 {
                        unindexed_batch = (unindexed_batch / 2).max(128);
                    }
                }
                if stepped_count > 0 {
                    if let Some(rev) = cur_rev {
                        revisions.entry(cur_commit).or_insert(rev);
                    }
                    let source = Source {
                        commit: cur_commit,
                        path: source.path,
                    };
                    let rank = rank_of(&revisions[&cur_commit]);
                    pending.push(rank, source, kind, file, claims);
                    continue;
                }
            }
            let parents = if options.reverse {
                if let Some(index) = &indexed_children {
                    let pos = index
                        .graph
                        .position(source.commit)
                        .ok_or(Error::GraphCycle)?;
                    index.children(pos).map(|p| index.graph.id(p)).collect()
                } else {
                    children.get(&source.commit).cloned().unwrap_or_default()
                }
            } else if range_boundary {
                Vec::new()
            } else {
                revisions[&source.commit].parents_vec(options.first_parent)
            };
            let mut parent_trees = Vec::new();
            // A parent that keeps the path decides before any rename search:
            // the first one with the same content takes every line.
            let mut found = Vec::new();
            let mut whole = None;
            // A proven addition has no candidate, but still has a parent
            // (so the origin must not be marked as a root boundary).
            for parent in parents.iter().filter(|_| !new_link) {
                let previous = match revisions.entry(*parent) {
                    Entry::Occupied(entry) => entry.into_mut(),
                    Entry::Vacant(entry) => {
                        #[cfg(unix)]
                        let revision = match prefetched_revs.remove(parent) {
                            Some(rev) => rev,
                            None => load_revision(&mut objects, commit_graph, *parent, shallow)?,
                        };
                        #[cfg(not(unix))]
                        let revision = load_revision(&mut objects, commit_graph, *parent, shallow)?;
                        let newly_seen = match revision.graph_pos {
                            Some(pos) => graph_seen.insert(pos),
                            None => true,
                        };
                        if newly_seen {
                            seen_commits += 1;
                        }
                        if seen_commits > limits.max_commits {
                            return Err(store_corrupt("Blame history limit exceeded"));
                        }
                        entry.insert(revision)
                    }
                };
                let parent_tree = previous.tree;
                let rank = rank_of(previous);
                parent_trees.push((*parent, parent_tree));
                link_count += 1;
                if link_count > limits.max_parent_links {
                    return Err(store_corrupt("Blame parent link limit exceeded"));
                }
                let entry = if parent_tree == tree {
                    ParentEntry::SameKind(file.id)
                } else {
                    // The leaf + component caches already memoize this exact
                    // lookup, including misses, for each root and subtree.
                    match find_tree_entry_with_leaf(
                        &mut objects,
                        &mut leaf_cache,
                        parent_tree,
                        hash,
                    )? {
                        None | Some((TreeMode::Tree, _)) => ParentEntry::Absent,
                        Some((mode, id)) if file_kind(mode) == Some(kind) => {
                            ParentEntry::SameKind(id)
                        }
                        Some(_) => ParentEntry::TypeChange,
                    }
                };
                if let ParentEntry::SameKind(id) = entry
                    && id == file.id
                {
                    whole = Some((rank, *parent, Arc::clone(&source.path)));
                    break;
                }
                found.push((rank, entry));
            }
            let mut candidates: Vec<(Rank, Source, ObjectId)> = Vec::new();
            if whole.is_none() {
                for (&(parent, parent_tree), (rank, entry)) in parent_trees.iter().zip(found) {
                    let candidate = match entry {
                        ParentEntry::SameKind(id) => Some((Arc::clone(&source.path), id)),
                        ParentEntry::TypeChange => None,
                        ParentEntry::Absent => {
                            let renames = rename_candidates(
                                &mut objects,
                                tree,
                                parent_tree,
                                hash,
                                kind,
                                file.id,
                                rename_limit,
                            )?;
                            renamed_file(&mut objects, &source.path, &file, &renames)?
                                .map(|(p, id)| (Arc::from(p), id))
                        }
                    };
                    let Some((path, id)) = candidate else {
                        continue;
                    };
                    if id == file.id {
                        whole = Some((rank, parent, path));
                        break;
                    }
                    if candidates.iter().any(|(_, existing, existing_id)| {
                        existing.path == path && *existing_id == id
                    }) {
                        continue;
                    }
                    let source = Source {
                        commit: parent,
                        path,
                    };
                    candidates.push((rank, source, id));
                }
            }
            if let Some((rank, commit, path)) = whole {
                pending.push(rank, Source { commit, path }, kind, file, claims);
                continue;
            }
            #[cfg(unix)]
            if !upcoming_blobs.is_empty() {
                feed_blob_prefetcher(
                    &objects,
                    &mut blob_prefetcher,
                    &mut upcoming_blobs,
                    &cached_files,
                    &mut prefetched_blobs,
                    file.id,
                    file.data.len(),
                );
            }
            let is_ignored = options.ignore_revs.contains(&source.commit);
            let mut first_ops = None;
            let mut loaded = Vec::new();
            for (idx, (rank, parent, id)) in candidates.iter().enumerate() {
                if claims.is_empty() {
                    break;
                }
                let previous = read_file(
                    &mut objects,
                    &mut cached_files,
                    #[cfg(unix)]
                    &mut prefetched_blobs,
                    #[cfg(unix)]
                    blob_prefetcher.as_mut(),
                    &mut walk.lines,
                    *id,
                    Some(&file),
                )?;
                let (passed, ops) =
                    walk.pass_impl(&previous, &file, &mut claims, is_ignored && idx == 0);
                if idx == 0 {
                    first_ops = ops;
                }
                loaded.push(Arc::clone(&previous));
                pending.push(*rank, parent.clone(), kind, previous, passed);
            }
            for ((rank, parent, _), previous) in candidates.iter().zip(&loaded) {
                let passed = walk.moves(previous, &file, &mut claims)?;
                pending.push(*rank, parent.clone(), kind, Arc::clone(previous), passed);
            }
            if let Some((level, threshold)) = options.copies
                && has_viable_run(&file, &mut claims, threshold)
            {
                for (parent, parent_tree) in &parent_trees {
                    if !has_viable_run(&file, &mut claims, threshold) {
                        break;
                    }
                    let created_in_parent = !candidates.iter().any(|(_, candidate, _)| {
                        candidate.commit == *parent && candidate.path == source.path
                    });
                    let exclude = (!created_in_parent).then_some(source.path.as_ref());
                    let every_file = level >= 3 || (level >= 2 && created_in_parent);
                    let sources =
                        copy_sources(&mut objects, tree, *parent_tree, exclude, every_file, hash)?;
                    let rank = rank_of(&revisions[parent]);
                    let copied = walk.blocks_copy(
                        &mut objects,
                        &mut cached_files,
                        &mut copy_blobs,
                        &sources,
                        &file,
                        &mut claims,
                        threshold,
                    )?;
                    for (at, previous, passed) in copied {
                        let source = Source {
                            commit: *parent,
                            path: Arc::from(sources[at].0.as_slice()),
                        };
                        pending.push(rank, source, sources[at].1, previous, passed);
                    }
                }
            }
            if is_ignored && !claims.is_empty() {
                if let (Some((rank, parent, _)), Some(previous)) =
                    (candidates.first(), loaded.first())
                {
                    let passed = walk.guess(previous, &file, &mut claims, first_ops.as_deref())?;
                    pending.push(*rank, parent.clone(), kind, Arc::clone(previous), passed);
                }
                for claim in &claims {
                    walk.mark(claim.destination as usize, UNBLAMABLE);
                }
            }
            if !claims.is_empty() {
                let origin = match origins.entry(source.clone()) {
                    Entry::Occupied(entry) => *entry.get(),
                    Entry::Vacant(entry) => {
                        let commit_data = load_commit_data(
                            &mut objects,
                            &mut origin_commits,
                            source.commit,
                            &mut byte_count,
                        )?;
                        let index = blame.origins.len();
                        blame.origins.push(Origin {
                            id: source.commit,
                            path: source.path.to_vec(),
                            commit: Some(commit_data),
                            boundary: !options.reverse && parents.is_empty(),
                            range_boundary: range_boundary
                                || options.reverse && source.commit == tip,
                            previous: candidates
                                .first()
                                .map(|(_, source, _)| (source.commit, source.path.to_vec())),
                            contents: None,
                        });
                        *entry.insert(index)
                    }
                };
                for claim in claims {
                    let line = claim.line as usize;
                    owners[claim.destination as usize - slice.start] = Some((origin, line));
                }
            }
        }
        for ((i, owner), mark) in slice.zip(owners).zip(walk.marks) {
            let (origin, original) = owner.ok_or_else(|| store_corrupt("Unassigned blame line"))?;
            blame.lines.push(Line {
                origin,
                original: original + 1,
                final_number: i + 1,
                text: tip_file.line(i).to_vec(),
                ignored: mark & IGNORED != 0,
                unblamable: mark & UNBLAMABLE != 0,
            });
        }
        Ok((blame, steps))
    }
}

// A walk revisits the same few components across thousands of trees.
// Own each component once, including when caching absent entries.
type TreeEntryCache = FxHashMap<Vec<u8>, IdMap<Option<(TreeMode, ObjectId)>>>;

/// Bounded per-path `root_tree -> leaf entry` cache for O(1) lookups without
/// repeating path splitting or component-map hashes on every commit.
const MAX_LEAF_CACHE_ENTRIES: usize = 131_072;
const MAX_COMPONENT_CACHE_ENTRIES: usize = 131_072;

/// Flat per-depth component cache for the active path, stashing component maps
/// by name across path switches (e.g. `-C -C` alternating between files in the
/// same directory) so hot lookups avoid string hashing while preserving shared
/// directory entries across paths.
#[derive(Default)]
struct PathTreeCache {
    path: Option<Arc<[u8]>>,
    components: Vec<Vec<u8>>,
    levels: Vec<IdMap<Option<(TreeMode, ObjectId)>>>,
    stashed: TreeEntryCache,
    stashed_entries: usize,
}

impl PathTreeCache {
    fn sync_path(&mut self, path: &Arc<[u8]>) {
        if self.path.as_deref() == Some(path.as_ref()) {
            return;
        }
        for (name, rows) in self.components.drain(..).zip(self.levels.drain(..)) {
            if !rows.is_empty() {
                if let Some(existing) = self.stashed.get_mut(&name) {
                    let before = existing.len();
                    existing.extend(rows);
                    self.stashed_entries = self
                        .stashed_entries
                        .saturating_add(existing.len().saturating_sub(before));
                } else {
                    self.stashed_entries = self.stashed_entries.saturating_add(rows.len());
                    self.stashed.insert(name, rows);
                }
            }
        }
        self.components
            .extend(path.split(|&b| b == b'/').map(|c| c.to_vec()));
        self.levels.reserve(self.components.len());
        for name in &self.components {
            let rows = self.stashed.remove(name).unwrap_or_default();
            self.stashed_entries = self.stashed_entries.saturating_sub(rows.len());
            self.levels.push(rows);
        }
        self.path = Some(Arc::clone(path));
    }

    fn trim(&mut self) {
        let active: usize = self.levels.iter().map(HashMap::len).sum();
        if active.saturating_add(self.stashed_entries) >= MAX_COMPONENT_CACHE_ENTRIES {
            self.stashed.clear();
            self.stashed_entries = 0;
            if active >= MAX_COMPONENT_CACHE_ENTRIES {
                for rows in &mut self.levels {
                    rows.clear();
                }
            }
        }
    }
}

const MAX_LEAF_CACHE_PATHS: usize = 64;

type LeafEntries = IdMap<Option<(TreeMode, ObjectId)>>;

#[derive(Default)]
struct LeafTreeCache {
    paths: Vec<(Arc<[u8]>, LeafEntries)>,
    active: usize,
    total_entries: usize,
    components: PathTreeCache,
}

impl LeafTreeCache {
    fn sync_path(&mut self, path: &Arc<[u8]>) {
        if self
            .paths
            .get(self.active)
            .is_some_and(|(p, _)| p.as_ref() == path.as_ref())
        {
            return;
        }
        if let Some(pos) = self
            .paths
            .iter()
            .position(|(p, _)| p.as_ref() == path.as_ref())
        {
            self.active = pos;
        } else {
            if self.paths.len() >= MAX_LEAF_CACHE_PATHS {
                let (_, evicted) = self.paths.remove(0);
                self.total_entries = self.total_entries.saturating_sub(evicted.len());
            }
            self.active = self.paths.len();
            self.paths.push((Arc::clone(path), IdMap::default()));
        }
        self.components.sync_path(path);
    }

    #[cfg(unix)]
    fn contains_key(&self, tree: &ObjectId) -> bool {
        self.paths
            .get(self.active)
            .is_some_and(|(_, entries)| entries.contains_key(tree))
    }

    fn get(&self, tree: &ObjectId) -> Option<Option<(TreeMode, ObjectId)>> {
        self.paths
            .get(self.active)
            .and_then(|(_, entries)| entries.get(tree).copied())
    }

    fn insert(&mut self, tree: ObjectId, entry: Option<(TreeMode, ObjectId)>) {
        if self.total_entries >= MAX_LEAF_CACHE_ENTRIES
            && self
                .paths
                .get(self.active)
                .is_none_or(|(_, entries)| !entries.contains_key(&tree))
        {
            self.evict_for(1);
        }
        if let Some((_, entries)) = self.paths.get_mut(self.active)
            && entries.insert(tree, entry).is_none()
        {
            self.total_entries += 1;
        }
    }

    #[cfg(unix)]
    fn prepare_for_batch(&mut self, incoming: usize) {
        if self.total_entries.saturating_add(incoming) > MAX_LEAF_CACHE_ENTRIES {
            self.evict_for(incoming);
        }
        if let Some((_, entries)) = self.paths.get_mut(self.active) {
            entries.reserve(incoming);
        }
    }

    fn evict_for(&mut self, incoming: usize) {
        // Evict inactive path maps first before clearing the active path.
        for (idx, (_, entries)) in self.paths.iter_mut().enumerate() {
            if idx != self.active && !entries.is_empty() {
                self.total_entries = self.total_entries.saturating_sub(entries.len());
                entries.clear();
                if self.total_entries.saturating_add(incoming) <= MAX_LEAF_CACHE_ENTRIES {
                    return;
                }
            }
        }
        if let Some((_, entries)) = self.paths.get_mut(self.active) {
            self.total_entries = self.total_entries.saturating_sub(entries.len());
            entries.clear();
        }
    }
}

/// Persistent work-stealing worker pool for parallel blame tree look-ahead
/// batches. Refreshes workers once whenever the main thread promotes a pack
/// index or MIDX into resident memory so workers share the `Arc` tables with
/// zero unpromoted `.idx` `pread64` syscalls.
#[cfg(unix)]
struct TreeBatchPool {
    workers: Vec<TreeBatchWorker>,
    resident_bytes: usize,
}

#[cfg(unix)]
const TREE_WORK_CHUNK: usize = 64;

#[cfg(unix)]
struct TreeWorkQueue {
    trees: Vec<ObjectId>,
    next: AtomicUsize,
    path: Arc<[u8]>,
    hash: crate::store::HashKind,
}

#[cfg(unix)]
type TreeChunkResult = (
    usize,
    Vec<(ObjectId, Option<(TreeMode, ObjectId)>)>,
    Vec<ObjectId>,
);

#[cfg(unix)]
struct TreeBatchWorker {
    req_tx: Option<mpsc::Sender<Arc<TreeWorkQueue>>>,
    res_rx: mpsc::Receiver<Vec<TreeChunkResult>>,
    handle: Option<std::thread::JoinHandle<crate::store::HotpathCounters>>,
}

#[cfg(unix)]
fn process_tree_queue(
    objects: &mut InspectionObjects,
    cache: &mut PathTreeCache,
    queue: &TreeWorkQueue,
) -> Vec<TreeChunkResult> {
    cache.sync_path(&queue.path);
    cache.trim();
    let mut chunks = Vec::new();
    let total = queue.trees.len();
    loop {
        let start = queue.next.fetch_add(TREE_WORK_CHUNK, Relaxed);
        if start >= total {
            break;
        }
        let end = (start + TREE_WORK_CHUNK).min(total);
        let mut leaves = Vec::with_capacity(end - start);
        let mut blobs = Vec::with_capacity((end - start).min(64));
        for &tree in &queue.trees[start..end] {
            match find_tree_entry_path_cached(objects, cache, tree, queue.hash) {
                Ok(found) => {
                    leaves.push((tree, found));
                    if let Some(entry) = found
                        && let Some((_, id)) = blameable_entry(entry)
                        && blobs.last() != Some(&id)
                    {
                        blobs.push(id);
                    }
                }
                Err(_) => break,
            }
        }
        chunks.push((start, leaves, blobs));
    }
    chunks
}

#[cfg(unix)]
impl TreeBatchPool {
    fn ensure_fresh<'a>(
        pool: &'a mut Option<Self>,
        objects: &mut InspectionObjects,
    ) -> Option<&'a mut Self> {
        let resident_bytes = crate::store::odb::odb_perf_counters().point_resident_bytes;
        if pool
            .as_ref()
            .is_some_and(|p| p.resident_bytes != resident_bytes)
        {
            *pool = None;
        }
        if pool.is_none() {
            *pool = Self::start(objects);
        }
        pool.as_mut()
    }

    fn start(objects: &mut InspectionObjects) -> Option<Self> {
        let total = std::thread::available_parallelism().map_or(1, |n| n.get().min(BATCH_WORKERS));
        let worker_count = total.saturating_sub(1);
        if worker_count == 0 {
            return None;
        }
        objects.prepare_parallel_reads(16_384);
        let resident_bytes = crate::store::odb::odb_perf_counters().point_resident_bytes;
        let io = crate::fsx::current_io_scope();
        let mut workers = Vec::with_capacity(worker_count);
        for _ in 0..worker_count {
            let Some(mut reader) = objects.history_reader() else {
                break;
            };
            reader.expect_long_walk();
            reader.set_delta_cache_limit(16 * 1024 * 1024);
            let (req_tx, req_rx) = mpsc::channel::<Arc<TreeWorkQueue>>();
            let (res_tx, res_rx) = mpsc::channel::<Vec<TreeChunkResult>>();
            let io = io.clone();
            let Ok(handle) = std::thread::Builder::new()
                .name("rgit-blame-tree".into())
                .spawn(move || {
                    let _guard = crate::fsx::enter_io_scope(io);
                    let mut path_cache = PathTreeCache::default();
                    while let Ok(queue) = req_rx.recv() {
                        let chunks = process_tree_queue(&mut reader, &mut path_cache, &queue);
                        if res_tx.send(chunks).is_err() {
                            break;
                        }
                    }
                    crate::store::hotpath_counters()
                })
            else {
                break;
            };
            workers.push(TreeBatchWorker {
                req_tx: Some(req_tx),
                res_rx,
                handle: Some(handle),
            });
        }
        if workers.is_empty() {
            return None;
        }
        Some(Self {
            workers,
            resident_bytes,
        })
    }

    #[allow(clippy::too_many_arguments)]
    fn run_batch_with_hook(
        &mut self,
        objects: &mut InspectionObjects,
        leaf_cache: &mut LeafTreeCache,
        upcoming_blobs: &mut VecDeque<ObjectId>,
        trees: Vec<ObjectId>,
        path: &Arc<[u8]>,
        hash: crate::store::HashKind,
        while_workers_run: impl FnOnce(&mut InspectionObjects, &AtomicUsize, usize),
    ) -> Result<bool, Error> {
        let total = trees.len();
        let queue = Arc::new(TreeWorkQueue {
            trees,
            next: AtomicUsize::new(0),
            path: Arc::clone(path),
            hash,
        });
        let mut dispatched = 0usize;
        for worker in &self.workers {
            if let Some(tx) = &worker.req_tx
                && tx.send(Arc::clone(&queue)).is_ok()
            {
                dispatched += 1;
            }
        }
        if dispatched == 0 {
            return Ok(false);
        }
        while_workers_run(objects, &queue.next, total);
        let mut all_chunks = process_tree_queue(objects, &mut leaf_cache.components, &queue);
        for worker in self.workers.iter().take(dispatched) {
            let chunks = worker
                .res_rx
                .recv()
                .map_err(|_| store_corrupt("blame tree worker failed"))?;
            all_chunks.extend(chunks);
        }
        all_chunks.sort_unstable_by_key(|(start, _, _)| *start);
        leaf_cache.prepare_for_batch(total);
        for (_, leaves, blobs) in all_chunks {
            for (tree, found) in leaves {
                leaf_cache.insert(tree, found);
            }
            for id in blobs {
                if upcoming_blobs.back() != Some(&id) {
                    upcoming_blobs.push_back(id);
                }
            }
        }
        Ok(true)
    }
}

#[cfg(unix)]
impl Drop for TreeBatchPool {
    fn drop(&mut self) {
        for worker in &mut self.workers {
            drop(worker.req_tx.take());
        }
        for worker in &mut self.workers {
            if let Some(handle) = worker.handle.take()
                && let Ok(counts) = handle.join()
            {
                crate::store::count_work(|work| {
                    work.blame_tree_scans += counts.blame_tree_scans;
                    work.odb_tree_reads += counts.odb_tree_reads;
                    work.object_reads += counts.object_reads;
                    work.pack_record_reads += counts.pack_record_reads;
                    work.pack_catalog_opens += counts.pack_catalog_opens;
                });
            }
        }
    }
}

// After a sustained walk, look ahead at most one batch along first parents.
// A root or a negative Bloom filter ends the run. Workers only populate the
// bounded leaf tree cache. The serial walk still owns attribution, limits and
// error ordering, retrying any uncached lookup in history order.
#[cfg(unix)]
#[allow(clippy::too_many_arguments)]
fn batch_tree_entries(
    objects: &mut InspectionObjects,
    pool: &mut Option<TreeBatchPool>,
    leaf_cache: &mut LeafTreeCache,
    upcoming_blobs: &mut VecDeque<ObjectId>,
    graph: &WalkGraph,
    mut pos: u32,
    step: impl Fn(u32) -> Option<(u32, bool)>,
    path: &Arc<[u8]>,
    filtered: bool,
    batch: usize,
    hash: crate::store::HashKind,
) -> Result<bool, Error> {
    let mut trees = Vec::new();
    let max_steps = batch.saturating_mul(64);
    let mut steps = 0usize;
    while trees.len() < batch && steps < max_steps {
        let Some((parent, unchanged)) = step(pos) else {
            break;
        };
        steps += 1;
        if filtered && unchanged {
            pos = parent;
            continue;
        }
        let tree: ObjectId = graph.tree(parent)?.into();
        if leaf_cache.contains_key(&tree) {
            break;
        }
        trees.push(tree);
        pos = parent;
    }
    if trees.len() < 64 {
        return Ok(false);
    }
    let Some(pool) = TreeBatchPool::ensure_fresh(pool, objects) else {
        return Ok(false);
    };
    pool.run_batch_with_hook(
        objects,
        leaf_cache,
        upcoming_blobs,
        trees,
        path,
        hash,
        |_, _, _| {},
    )
}

/// Look ahead along unindexed first-parent commits, stashing compact parsed
/// revisions in `prefetched_revs` and resolving their root trees in parallel
/// via `TreeBatchPool` while overlapping the next batch's commit reads on the
/// main thread. Stops cleanly on any read/parse error so the serial walk
/// preserves exact error ordering and history limits.
#[cfg(unix)]
#[allow(clippy::too_many_arguments)]
fn batch_unindexed_first_parent(
    objects: &mut InspectionObjects,
    pool: &mut Option<TreeBatchPool>,
    leaf_cache: &mut LeafTreeCache,
    upcoming_blobs: &mut VecDeque<ObjectId>,
    revisions: &IdMap<Revision>,
    prefetched_revs: &mut IdMap<Revision>,
    first_tree: ObjectId,
    mut next_commit: Option<ObjectId>,
    path: &Arc<[u8]>,
    shallow: &HashSet<ObjectId>,
    pending_rank: Option<Rank>,
    batch: usize,
    hash: crate::store::HashKind,
) -> Result<bool, Error> {
    const MAX_PREFETCHED_REVS: usize = 8192;
    const MAX_PREFETCHED_EXTRA_PARENTS: usize = 16_384;
    let mut prefetched_extra_parents: usize = prefetched_revs
        .values()
        .map(|r| r.extra_parents.as_deref().map_or(0, <[ObjectId]>::len))
        .sum();
    let mut trees = Vec::with_capacity(batch.min(4096));
    trees.push(first_tree);
    let mut prev_tree = first_tree;
    let mut steps = 0usize;
    let max_steps = batch.saturating_mul(2);
    while trees.len() < batch
        && steps < max_steps
        && prefetched_revs.len() < MAX_PREFETCHED_REVS
        && prefetched_extra_parents < MAX_PREFETCHED_EXTRA_PARENTS
    {
        let Some(cid) = next_commit else {
            break;
        };
        steps += 1;
        let (ctree, cfirst, ctime) = if let Some(rev) = revisions.get(&cid) {
            (rev.tree, rev.first_parent, rev.time)
        } else if let Some(rev) = prefetched_revs.get(&cid) {
            (rev.tree, rev.first_parent, rev.time)
        } else {
            let Ok(rev) = read_commit(objects, cid, shallow) else {
                break;
            };
            let meta = (rev.tree, rev.first_parent, rev.time);
            let extra = rev.extra_parents.as_deref().map_or(0, <[ObjectId]>::len);
            if prefetched_extra_parents.saturating_add(extra) <= MAX_PREFETCHED_EXTRA_PARENTS {
                prefetched_extra_parents += extra;
                prefetched_revs.insert(cid, rev);
            } else {
                break;
            }
            meta
        };
        if ctree != prev_tree {
            if leaf_cache.contains_key(&ctree) {
                break;
            }
            trees.push(ctree);
            prev_tree = ctree;
        }
        if pending_rank.is_some_and(|rank| rank >= (u64::MAX, ctime)) {
            next_commit = None;
            break;
        }
        next_commit = cfirst;
    }
    if trees.len() < 32 {
        return Ok(false);
    }
    let Some(pool) = TreeBatchPool::ensure_fresh(pool, objects) else {
        return Ok(false);
    };
    pool.run_batch_with_hook(
        objects,
        leaf_cache,
        upcoming_blobs,
        trees,
        path,
        hash,
        |objects, next_idx, total| {
            // Overlap reading the next batch's commits with worker tree
            // resolution so neither commit reading nor tree resolution
            // stalls the other core.
            let mut lookahead = 0usize;
            while lookahead < batch
                && prefetched_revs.len() < MAX_PREFETCHED_REVS
                && prefetched_extra_parents < MAX_PREFETCHED_EXTRA_PARENTS
            {
                if lookahead & 31 == 0 && next_idx.load(Relaxed) >= total {
                    break;
                }
                let Some(cid) = next_commit else {
                    break;
                };
                lookahead += 1;
                let (cfirst, ctime) = if let Some(rev) = revisions.get(&cid) {
                    (rev.first_parent, rev.time)
                } else if let Some(rev) = prefetched_revs.get(&cid) {
                    (rev.first_parent, rev.time)
                } else {
                    let Ok(rev) = read_commit(objects, cid, shallow) else {
                        break;
                    };
                    let meta = (rev.first_parent, rev.time);
                    let extra = rev.extra_parents.as_deref().map_or(0, <[ObjectId]>::len);
                    if prefetched_extra_parents.saturating_add(extra)
                        <= MAX_PREFETCHED_EXTRA_PARENTS
                    {
                        prefetched_extra_parents += extra;
                        prefetched_revs.insert(cid, rev);
                    } else {
                        break;
                    }
                    meta
                };
                if pending_rank.is_some_and(|rank| rank >= (u64::MAX, ctime)) {
                    break;
                }
                next_commit = cfirst;
            }
        },
    )
}

/// Bounded FIFO map of prefetched raw blob payloads. Guarantees resident
/// unconsumed bytes never exceed `MAX_PREFETCH_BYTES` even when history walks
/// skip prefetched lookahead entries or encounter revisions larger than HEAD.
#[cfg(any(unix, test))]
#[derive(Default)]
struct PrefetchedBlobs {
    map: IdMap<Vec<u8>>,
    order: VecDeque<ObjectId>,
    bytes: usize,
}

#[cfg(any(unix, test))]
impl PrefetchedBlobs {
    fn contains_key(&self, id: &ObjectId) -> bool {
        self.map.contains_key(id)
    }

    fn insert(&mut self, id: ObjectId, data: Vec<u8>) {
        let len = data.len();
        if len > MAX_PREFETCH_BYTES || self.map.contains_key(&id) {
            return;
        }
        while self.bytes.saturating_add(len) > MAX_PREFETCH_BYTES {
            let Some(oldest) = self.order.pop_front() else {
                break;
            };
            if let Some(evicted) = self.map.remove(&oldest) {
                self.bytes = self.bytes.saturating_sub(evicted.len());
            }
        }
        self.bytes = self.bytes.saturating_add(len);
        self.map.insert(id, data);
        self.order.push_back(id);
    }

    fn remove(&mut self, id: &ObjectId) -> Option<Vec<u8>> {
        let data = self.map.remove(id)?;
        self.bytes = self.bytes.saturating_sub(data.len());
        Some(data)
    }
}

/// Persistent single-worker background blob prefetcher. Keeping one warm
/// `ReadSession` preserves packfile delta-base cache locality across
/// consecutive versions of the blamed file (zero extra `pread64` or cold delta
/// re-reads) while overlapping blob decompression and SHA-1 verification with
/// `LineKeys` and Myers alignment on the main thread.
#[cfg(unix)]
struct BlobPrefetcher {
    req_tx: Option<mpsc::Sender<ObjectId>>,
    res_rx: Option<mpsc::Receiver<(ObjectId, Option<Vec<u8>>)>>,
    in_flight: FxHashMap<ObjectId, ()>,
    max_in_flight: usize,
    resident_bytes: usize,
    handle: Option<std::thread::JoinHandle<crate::store::HotpathCounters>>,
}

#[cfg(unix)]
impl BlobPrefetcher {
    fn start(objects: &InspectionObjects, approx_blob_len: usize) -> Option<Self> {
        let mut reader = objects.history_reader()?;
        reader.expect_long_walk();
        reader.set_delta_cache_limit(16 * 1024 * 1024);
        let resident_bytes = crate::store::odb::odb_perf_counters().point_resident_bytes;
        let capacity = (MAX_PREFETCH_BYTES / approx_blob_len.max(4096)).clamp(16, 256);
        let (req_tx, req_rx) = mpsc::channel::<ObjectId>();
        let (res_tx, res_rx) = mpsc::sync_channel::<(ObjectId, Option<Vec<u8>>)>(capacity);
        let io = crate::fsx::current_io_scope();
        let handle = std::thread::Builder::new()
            .name("rgit-blame-blob".into())
            .spawn(move || {
                let _guard = crate::fsx::enter_io_scope(io);
                while let Ok(id) = req_rx.recv() {
                    let payload = match reader.read(id) {
                        Ok((ObjectKind::Blob, data)) => Some(data),
                        _ => None,
                    };
                    if res_tx.send((id, payload)).is_err() {
                        break;
                    }
                }
                crate::store::hotpath_counters()
            })
            .ok()?;
        Some(Self {
            req_tx: Some(req_tx),
            res_rx: Some(res_rx),
            in_flight: FxHashMap::default(),
            max_in_flight: capacity,
            resident_bytes,
            handle: Some(handle),
        })
    }

    fn enqueue(&mut self, id: ObjectId) {
        if self.in_flight.len() >= self.max_in_flight || self.in_flight.contains_key(&id) {
            return;
        }
        if let Some(tx) = &self.req_tx
            && tx.send(id).is_ok()
        {
            self.in_flight.insert(id, ());
        }
    }

    fn drain_ready(&mut self, prefetched: &mut PrefetchedBlobs) {
        let Some(rx) = &self.res_rx else {
            return;
        };
        while let Ok((id, payload)) = rx.try_recv() {
            self.in_flight.remove(&id);
            if let Some(data) = payload {
                prefetched.insert(id, data);
            }
        }
    }

    fn wait_for(&mut self, target: ObjectId, prefetched: &mut PrefetchedBlobs) -> Option<Vec<u8>> {
        self.drain_ready(prefetched);
        if let Some(data) = prefetched.remove(&target) {
            return Some(data);
        }
        if !self.in_flight.contains_key(&target) {
            return None;
        }
        let Some(rx) = &self.res_rx else {
            return None;
        };
        while let Ok((id, payload)) = rx.recv() {
            self.in_flight.remove(&id);
            if id == target {
                return payload;
            }
            if let Some(data) = payload {
                prefetched.insert(id, data);
            }
            if !self.in_flight.contains_key(&target) {
                break;
            }
        }
        None
    }
}

#[cfg(unix)]
impl Drop for BlobPrefetcher {
    fn drop(&mut self) {
        drop(self.req_tx.take());
        drop(self.res_rx.take());
        if let Some(handle) = self.handle.take()
            && let Ok(counts) = handle.join()
        {
            crate::store::count_work(|work| {
                work.object_reads += counts.object_reads;
                work.pack_record_reads += counts.pack_record_reads;
                work.pack_catalog_opens += counts.pack_catalog_opens;
            });
        }
    }
}

#[cfg(unix)]
fn feed_blob_prefetcher(
    objects: &InspectionObjects,
    prefetcher: &mut Option<BlobPrefetcher>,
    upcoming_blobs: &mut VecDeque<ObjectId>,
    cached_files: &IdMap<Weak<File>>,
    prefetched: &mut PrefetchedBlobs,
    current_id: ObjectId,
    approx_blob_len: usize,
) {
    let resident_bytes = crate::store::odb::odb_perf_counters().point_resident_bytes;
    if let Some(worker) = prefetcher.as_mut()
        && worker.resident_bytes != resident_bytes
    {
        worker.drain_ready(prefetched);
        *prefetcher = None;
    }
    if prefetcher.is_none() {
        if upcoming_blobs.len() < 4 {
            return;
        }
        *prefetcher = BlobPrefetcher::start(objects, approx_blob_len);
    }
    let Some(worker) = prefetcher.as_mut() else {
        upcoming_blobs.clear();
        return;
    };
    worker.drain_ready(prefetched);
    while worker.in_flight.len() < worker.max_in_flight && prefetched.bytes < MAX_PREFETCH_BYTES {
        let Some(id) = upcoming_blobs.pop_front() else {
            break;
        };
        if id == current_id
            || prefetched.contains_key(&id)
            || cached_files.get(&id).and_then(Weak::upgrade).is_some()
        {
            continue;
        }
        worker.enqueue(id);
    }
}

fn find_tree_entry_with_leaf(
    objects: &mut InspectionObjects,
    leaf_cache: &mut LeafTreeCache,
    tree: ObjectId,
    hash: crate::store::HashKind,
) -> Result<Option<(TreeMode, ObjectId)>, Error> {
    if let Some(cached) = leaf_cache.get(&tree) {
        return Ok(cached);
    }
    leaf_cache.components.trim();
    let found = find_tree_entry_path_cached(objects, &mut leaf_cache.components, tree, hash)?;
    leaf_cache.insert(tree, found);
    Ok(found)
}

fn find_tree_entry_path_cached(
    objects: &mut InspectionObjects,
    cache: &mut PathTreeCache,
    mut tree: ObjectId,
    hash: crate::store::HashKind,
) -> Result<Option<(TreeMode, ObjectId)>, Error> {
    let last = cache.components.len().saturating_sub(1);
    for (depth, name) in cache.components.iter().enumerate() {
        let rows = &mut cache.levels[depth];
        let found = if let Some(cached) = rows.get(&tree) {
            *cached
        } else {
            let (actual, data) = objects.read(tree)?;
            if actual != ObjectKind::Tree {
                return Err(Error::UnexpectedKind {
                    expected: ObjectKind::Tree,
                    actual,
                });
            }
            crate::store::bump_blame_tree_scans();
            let entry = scan_tree_entry(&data, hash, name)?;
            rows.insert(tree, entry);
            entry
        };
        let Some((mode, id)) = found else {
            return Ok(None);
        };
        if depth == last {
            return Ok(Some((mode, id)));
        }
        if mode != TreeMode::Tree {
            return Ok(None);
        }
        tree = id;
    }
    Ok(None)
}

fn find_tree_entry_cached(
    objects: &mut InspectionObjects,
    cache: &mut TreeEntryCache,
    mut tree: ObjectId,
    path: &[u8],
    hash: crate::store::HashKind,
) -> Result<Option<(TreeMode, ObjectId)>, Error> {
    let mut components = path.split(|&b| b == b'/').peekable();
    while let Some(name) = components.next() {
        let rows = match cache.get_mut(name) {
            Some(rows) => rows,
            None => cache.entry(name.to_vec()).or_default(),
        };
        let found = if let Some(cached) = rows.get(&tree) {
            *cached
        } else {
            let (actual, data) = objects.read(tree)?;
            if actual != ObjectKind::Tree {
                return Err(Error::UnexpectedKind {
                    expected: ObjectKind::Tree,
                    actual,
                });
            }
            crate::store::bump_blame_tree_scans();
            let entry = scan_tree_entry(&data, hash, name)?;
            rows.insert(tree, entry);
            entry
        };
        let Some((mode, id)) = found else {
            return Ok(None);
        };
        if components.peek().is_none() {
            return Ok(Some((mode, id)));
        }
        if mode != TreeMode::Tree {
            return Ok(None);
        }
        tree = id;
    }
    Ok(None)
}

/// Zero-allocation lookup of a single entry in raw Git tree bytes, stopping
/// immediately on exact match or once entries sort strictly past `target/`.
fn scan_tree_entry(
    data: &[u8],
    hash: crate::store::HashKind,
    target: &[u8],
) -> Result<Option<(TreeMode, ObjectId)>, Error> {
    let width = hash.byte_len();
    let target_first = target.first().copied();
    let mut rest = data;
    while !rest.is_empty() {
        let space = rest
            .iter()
            .position(|&b| b == b' ')
            .ok_or(rgit_kernel::KernelError::InvalidTreeMode)?;
        let mode_raw = &rest[..space];
        let is_dir = match mode_raw {
            b"100644" | b"100755" | b"120000" | b"160000" => false,
            b"40000" => true,
            _ => read_tree_mode(mode_raw)? == TreeMode::Tree,
        };
        let after_space = &rest[space + 1..];
        let nul = after_space
            .iter()
            .position(|&b| b == 0)
            .ok_or(rgit_kernel::KernelError::InvalidPath)?;
        let name = &after_space[..nul];
        let oid_start = nul + 1;
        let oid_end = oid_start + width;
        let Some(oid_bytes) = after_space.get(oid_start..oid_end) else {
            return Err(rgit_kernel::KernelError::Truncated.into());
        };
        if let (Some(&a0), Some(b0)) = (name.first(), target_first) {
            if a0 < b0 {
                rest = &after_space[oid_end..];
                continue;
            }
            if a0 > b0 {
                return Ok(None);
            }
        }
        if name == target {
            let mode = read_tree_mode(mode_raw)?;
            let oid = rgit_kernel::oid::Oid::from_bytes(hash, oid_bytes)?;
            return Ok(Some((mode, oid.into())));
        }
        if cmp_tree_key(name, is_dir, target, true) == std::cmp::Ordering::Greater {
            return Ok(None);
        }
        rest = &after_space[oid_end..];
    }
    Ok(None)
}

fn cmp_tree_key(a: &[u8], a_is_dir: bool, b: &[u8], b_is_dir: bool) -> std::cmp::Ordering {
    let shared = a.len().min(b.len());
    match a[..shared].cmp(&b[..shared]) {
        std::cmp::Ordering::Equal => {
            let next_a = a.get(shared).copied().or(a_is_dir.then_some(b'/'));
            let next_b = b.get(shared).copied().or(b_is_dir.then_some(b'/'));
            next_a.cmp(&next_b)
        }
        other => other,
    }
}

/// Blameable files (regular files and symlinks) of `parent` that `-C` may
/// copy from, in path order. Reuses the caller's object reader and skips
/// identical subtrees when `every_file` is false.
fn copy_sources(
    objects: &mut InspectionObjects,
    child: ObjectId,
    parent: ObjectId,
    exclude: Option<&[u8]>,
    every_file: bool,
    hash: crate::store::HashKind,
) -> Result<Vec<(Vec<u8>, FileKind, ObjectId)>, Error> {
    let mut sources = Vec::new();
    if every_file {
        collect_tree_files(objects, parent, Vec::new(), exclude, hash, &mut sources)?;
    } else {
        collect_changed_parent_files(
            objects,
            child,
            parent,
            Vec::new(),
            exclude,
            hash,
            &mut sources,
        )?;
    }
    sources.sort();
    Ok(sources)
}

fn read_tree_bytes(objects: &mut InspectionObjects, id: ObjectId) -> Result<Vec<u8>, Error> {
    let (actual, data) = objects.read(id)?;
    if actual != ObjectKind::Tree {
        return Err(Error::UnexpectedKind {
            expected: ObjectKind::Tree,
            actual,
        });
    }
    Ok(data)
}

fn collect_tree_files(
    objects: &mut InspectionObjects,
    tree: ObjectId,
    prefix: Vec<u8>,
    exclude: Option<&[u8]>,
    hash: crate::store::HashKind,
    out: &mut Vec<(Vec<u8>, FileKind, ObjectId)>,
) -> Result<(), Error> {
    let mut pending = vec![(prefix, tree)];
    while let Some((dir, id)) = pending.pop() {
        let data = read_tree_bytes(objects, id)?;
        for entry in decode_tree(&data, hash)? {
            let mut full = dir.clone();
            full.extend_from_slice(entry.name);
            validate_path(&full)?;
            if entry.mode == TreeMode::Tree {
                full.push(b'/');
                pending.push((full, entry.oid.into()));
            } else if let Some(entry_kind) = file_kind(entry.mode)
                && exclude != Some(full.as_slice())
            {
                out.push((full, entry_kind, entry.oid.into()));
                if out.len() > MAX_COPY_SOURCES {
                    return Err(Error::UnsupportedHistory("blame copy source limit"));
                }
            }
        }
    }
    Ok(())
}

fn collect_changed_parent_files(
    objects: &mut InspectionObjects,
    child: ObjectId,
    parent: ObjectId,
    prefix: Vec<u8>,
    exclude: Option<&[u8]>,
    hash: crate::store::HashKind,
    out: &mut Vec<(Vec<u8>, FileKind, ObjectId)>,
) -> Result<(), Error> {
    use std::cmp::Ordering;
    if child == parent {
        return Ok(());
    }
    let mut pending = vec![(prefix, Some(child), parent)];
    while let Some((dir, child_tree, parent_tree)) = pending.pop() {
        let Some(child_id) = child_tree else {
            collect_tree_files(objects, parent_tree, dir, exclude, hash, out)?;
            continue;
        };
        if child_id == parent_tree {
            continue;
        }
        let child_data = read_tree_bytes(objects, child_id)?;
        let parent_data = read_tree_bytes(objects, parent_tree)?;
        let child_entries = decode_tree(&child_data, hash)?;
        let parent_entries = decode_tree(&parent_data, hash)?;
        // Both trees are in canonical Git tree order. Skip identical entries
        // with a zero-allocation two-pointer merge; only differing entries
        // are grouped by raw name to handle file<->directory replacements.
        type TreeDiffPair = [Option<(TreeMode, ObjectId)>; 2];
        let mut diff_rows: std::collections::BTreeMap<&[u8], TreeDiffPair> =
            std::collections::BTreeMap::new();
        let (mut i, mut j) = (0usize, 0usize);
        while i < parent_entries.len() || j < child_entries.len() {
            let order = match (parent_entries.get(i), child_entries.get(j)) {
                (Some(p), Some(c)) => rgit_kernel::tree::compare(p, c),
                (Some(_), None) => Ordering::Less,
                _ => Ordering::Greater,
            };
            let p = order.is_le().then(|| &parent_entries[i]);
            let c = order.is_ge().then(|| &child_entries[j]);
            i += usize::from(p.is_some());
            j += usize::from(c.is_some());
            if let (Some(p), Some(c)) = (p, c)
                && (p.oid, p.mode) == (c.oid, c.mode)
            {
                continue;
            }
            if let Some(p) = p {
                diff_rows.entry(p.name).or_insert([None; 2])[0] = Some((p.mode, p.oid.into()));
            }
            if let Some(c) = c {
                diff_rows.entry(c.name).or_insert([None; 2])[1] = Some((c.mode, c.oid.into()));
            }
        }
        for (name, [parent_row, child_row]) in diff_rows {
            let Some((parent_mode, parent_id)) = parent_row else {
                continue;
            };
            let mut full = Vec::with_capacity(dir.len() + name.len() + 1);
            full.extend_from_slice(&dir);
            full.extend_from_slice(name);
            validate_path(&full)?;
            if parent_mode == TreeMode::Tree {
                let matching_child = match child_row {
                    Some((TreeMode::Tree, cid)) if cid == parent_id => continue,
                    Some((TreeMode::Tree, cid)) => Some(cid),
                    _ => None,
                };
                full.push(b'/');
                pending.push((full, matching_child, parent_id));
            } else if let Some(entry_kind) = file_kind(parent_mode)
                && exclude != Some(full.as_slice())
            {
                // A change of mode alone also offers the file.
                if child_row != Some((parent_mode, parent_id)) {
                    out.push((full, entry_kind, parent_id));
                    if out.len() > MAX_COPY_SOURCES {
                        return Err(Error::UnsupportedHistory("blame copy source limit"));
                    }
                }
            }
        }
    }
    Ok(())
}

fn graph_revision(graph: &WalkGraph, pos: u32) -> Result<Revision, Error> {
    let parents = graph
        .parents(pos)
        .iter()
        .map(|&p| graph.id(p).into())
        .collect();
    Ok(Revision::from_parents(
        graph.tree(pos)?.into(),
        parents,
        graph.time(pos),
        Some(pos),
    ))
}

fn load_revision(
    objects: &mut InspectionObjects,
    commit_graph: Option<&WalkGraph>,
    id: ObjectId,
    shallow: &HashSet<ObjectId>,
) -> Result<Revision, Error> {
    if let Some(graph) = commit_graph
        && let Some(pos) = graph.position(id.oid())
    {
        return graph_revision(graph, pos);
    }
    read_commit(objects, id, shallow)
}

fn load_commit_data(
    objects: &mut InspectionObjects,
    origin_commits: &mut IdMap<Vec<u8>>,
    id: ObjectId,
    byte_count: &mut usize,
) -> Result<Vec<u8>, Error> {
    if let Some(data) = origin_commits.get(&id) {
        return Ok(data.clone());
    }
    let (actual, data) = objects.read(id)?;
    if actual != ObjectKind::Commit {
        return Err(Error::UnexpectedKind {
            expected: ObjectKind::Commit,
            actual,
        });
    }
    *byte_count = byte_count.saturating_add(data.len());
    if *byte_count > 512 * 1024 * 1024 {
        return Err(store_corrupt("Blame history limit exceeded"));
    }
    origin_commits.insert(id, data.clone());
    Ok(data)
}

/// Fast zero-allocation commit header parser extracting `tree`, `parents`, and
/// `committer.seconds` without retaining the commit body or parsing author
/// details. Falls back to `Commit::parse` for any unusual or malformed header
/// so error reporting and edge-case parsing remain 100% identical.
fn parse_commit_revision_fast(
    id: ObjectId,
    data: &[u8],
    shallow: &HashSet<ObjectId>,
) -> Option<Revision> {
    let hash = id.kind();
    let hex_len = hash.byte_len() * 2;
    let mut rest = data;
    let tree_line = rest.strip_prefix(b"tree ")?;
    if tree_line.len() <= hex_len || tree_line[hex_len] != b'\n' {
        return None;
    }
    let tree = ObjectId::from_hex(&tree_line[..hex_len]).ok()?;
    if tree.kind() != hash {
        return None;
    }
    rest = &tree_line[hex_len + 1..];
    let is_shallow = shallow.contains(&id);
    let mut first_parent = None;
    let mut extra_parents: Option<Vec<ObjectId>> = None;
    while let Some(after) = rest.strip_prefix(b"parent ") {
        if after.len() <= hex_len || after[hex_len] != b'\n' {
            return None;
        }
        let parent = ObjectId::from_hex(&after[..hex_len]).ok()?;
        if parent.kind() != hash {
            return None;
        }
        if !is_shallow {
            if first_parent.is_none() {
                first_parent = Some(parent);
            } else {
                extra_parents.get_or_insert_with(Vec::new).push(parent);
            }
        }
        rest = &after[hex_len + 1..];
    }
    // Validate `author ` line contains `<...>` and an ASCII timestamp.
    let author_after = rest.strip_prefix(b"author ")?;
    let author_nl = author_after.iter().position(|&b| b == b'\n')?;
    let author_line = &author_after[..author_nl];
    let a_open = author_line.iter().position(|&b| b == b'<')?;
    let a_close = author_line.iter().position(|&b| b == b'>')?;
    if a_close <= a_open {
        return None;
    }
    let a_date = author_line[a_close + 1..].strip_prefix(b" ")?;
    let a_sp = a_date.iter().position(|&b| b == b' ')?;
    if a_sp == 0 || !a_date[..a_sp].iter().all(u8::is_ascii_digit) {
        return None;
    }
    let _author_time = std::str::from_utf8(&a_date[..a_sp])
        .ok()?
        .parse::<i64>()
        .ok()?;
    rest = &author_after[author_nl + 1..];
    // Parse `committer ` timestamp.
    let committer_after = rest.strip_prefix(b"committer ")?;
    let committer_nl = committer_after.iter().position(|&b| b == b'\n')?;
    let committer_line = &committer_after[..committer_nl];
    let c_open = committer_line.iter().position(|&b| b == b'<')?;
    let c_close = committer_line.iter().position(|&b| b == b'>')?;
    if c_close <= c_open {
        return None;
    }
    let c_date = committer_line[c_close + 1..].strip_prefix(b" ")?;
    let c_sp = c_date.iter().position(|&b| b == b' ')?;
    if c_sp == 0 || !c_date[..c_sp].iter().all(u8::is_ascii_digit) {
        return None;
    }
    let time = std::str::from_utf8(&c_date[..c_sp])
        .ok()?
        .parse::<i64>()
        .ok()?;
    // Confirm the commit has a header/message separator (`\n\n`).
    let tail = &committer_after[committer_nl..];
    if !tail.starts_with(b"\n\n") && !tail.windows(2).any(|w| w == b"\n\n") {
        return None;
    }
    Some(Revision {
        tree,
        first_parent,
        extra_parents: extra_parents.map(Vec::into_boxed_slice),
        time,
        graph_pos: None,
    })
}

fn parse_commit_revision(
    id: ObjectId,
    data: &[u8],
    shallow: &HashSet<ObjectId>,
) -> Result<Revision, Error> {
    if let Some(rev) = parse_commit_revision_fast(id, data, shallow) {
        return Ok(rev);
    }
    let commit = Commit::parse(data, id.kind())?;
    let parents = if shallow.contains(&id) {
        Vec::new()
    } else {
        commit.parents
    };
    Ok(Revision::from_parents(
        commit.tree,
        parents,
        commit.committer.seconds,
        None,
    ))
}

fn read_commit(
    objects: &mut InspectionObjects,
    id: ObjectId,
    shallow: &HashSet<ObjectId>,
) -> Result<Revision, Error> {
    let (actual, data) = objects.read(id)?;
    if actual != ObjectKind::Commit {
        return Err(Error::UnexpectedKind {
            expected: ObjectKind::Commit,
            actual,
        });
    }
    parse_commit_revision(id, &data, shallow)
}

fn file_kind(mode: TreeMode) -> Option<FileKind> {
    match mode {
        TreeMode::File | TreeMode::Executable => Some(FileKind::Regular),
        TreeMode::Symlink => Some(FileKind::Symlink),
        TreeMode::Tree | TreeMode::Gitlink => None,
    }
}

fn blameable_entry((mode, id): (TreeMode, ObjectId)) -> Option<(FileKind, ObjectId)> {
    file_kind(mode).map(|kind| (kind, id))
}

/// Same-kind entries present in `parent` and absent from `child` (or replaced
/// by a directory), skipping unchanged subtrees in O(1) and reusing the
/// caller's object reader. Symlinks participate only in exact renames, matching
/// Git's diff rename detector.
fn rename_candidates(
    objects: &mut InspectionObjects,
    child: ObjectId,
    parent: ObjectId,
    hash: crate::store::HashKind,
    kind: FileKind,
    target: ObjectId,
    limit: usize,
) -> Result<Vec<crate::IndexEntry>, Error> {
    if child == parent {
        return Ok(Vec::new());
    }
    let mut candidates = Vec::new();
    // Even after exhausting the similarity budget, scan names and IDs
    // for exact matches. Keep only the first in bytewise path order.
    let mut exact: Option<crate::IndexEntry> = None;
    let mut oversized = false;
    let mut pending = vec![(Vec::new(), Some(child), parent)];
    while let Some((dir, child_tree, parent_tree)) = pending.pop() {
        if child_tree == Some(parent_tree) {
            continue;
        }
        let parent_data = read_tree_bytes(objects, parent_tree)?;
        let parent_entries = decode_tree(&parent_data, hash)?;
        let child_data;
        let child_map: HashMap<&[u8], (TreeMode, ObjectId)> = if let Some(cid) = child_tree {
            child_data = read_tree_bytes(objects, cid)?;
            decode_tree(&child_data, hash)?
                .into_iter()
                .map(|entry| (entry.name, (entry.mode, entry.oid.into())))
                .collect()
        } else {
            HashMap::new()
        };
        for entry in parent_entries {
            let mut full = dir.clone();
            full.extend_from_slice(entry.name);
            validate_path(&full)?;
            let parent_id: ObjectId = entry.oid.into();
            if entry.mode == TreeMode::Tree {
                let matching_child = match child_map.get(entry.name) {
                    Some(&(TreeMode::Tree, cid)) if cid == parent_id => continue,
                    Some(&(TreeMode::Tree, cid)) => Some(cid),
                    _ => None,
                };
                full.push(b'/');
                pending.push((full, matching_child, parent_id));
            } else if file_kind(entry.mode) == Some(kind)
                && child_map
                    .get(entry.name)
                    .is_none_or(|&(mode, _)| mode == TreeMode::Tree)
            {
                let candidate = regular_entry(full, parent_id, entry.mode == TreeMode::Executable);
                if parent_id == target {
                    if exact.as_ref().is_none_or(|old| candidate.path < old.path) {
                        exact = Some(candidate);
                    }
                } else if kind == FileKind::Regular && !oversized && exact.is_none() {
                    if candidates.len() == limit {
                        oversized = true;
                        candidates.clear();
                    } else {
                        candidates.push(candidate);
                    }
                }
            }
        }
    }
    if let Some(entry) = exact {
        return Ok(vec![entry]);
    }
    candidates.sort_unstable_by(|a, b| a.path.cmp(&b.path));
    Ok(candidates)
}

/// The candidate that Git's rename detection pairs with `path`, if any.
fn renamed_file(
    objects: &mut InspectionObjects,
    path: &[u8],
    file: &File,
    candidates: &[crate::IndexEntry],
) -> Result<Option<(Vec<u8>, ObjectId)>, Error> {
    let target = regular_entry(path.to_vec(), file.id, false);
    let sources: Vec<_> = candidates.iter().collect();
    let pairs = crate::rename::detect_diff(
        &sources,
        &[&target],
        50,
        crate::rename::Mode::Renames,
        |entry| {
            if entry.id == file.id {
                return Ok(file.data.clone());
            }
            let (actual, data) = objects.read(entry.id)?;
            if actual != ObjectKind::Blob {
                return Err(Error::UnexpectedKind {
                    expected: ObjectKind::Blob,
                    actual,
                });
            }
            Ok(data)
        },
    )?;
    Ok(pairs.into_values().next().and_then(|pair| {
        let source = candidates.iter().find(|entry| entry.path == pair.from)?;
        Some((pair.from, source.id))
    }))
}

fn regular_entry(path: Vec<u8>, id: ObjectId, executable: bool) -> crate::IndexEntry {
    crate::IndexEntry {
        path,
        id,
        mode: if executable { 0o100755 } else { 0o100644 },
        stage: 0,
        assume_unchanged: false,
        skip_worktree: false,
        intent_to_add: false,
    }
}

/// Load one version of the blamed file. `near` is the version it will be
/// compared with. The cache does not keep a version alive: it only joins
/// claims that are waiting on the same content.
fn read_file(
    objects: &mut InspectionObjects,
    cache: &mut IdMap<Weak<File>>,
    #[cfg(unix)] prefetched: &mut PrefetchedBlobs,
    #[cfg(unix)] prefetcher: Option<&mut BlobPrefetcher>,
    lines: &mut LineKeys,
    id: ObjectId,
    near: Option<&File>,
) -> Result<Arc<File>, Error> {
    if let Some(file) = cache.get(&id).and_then(Weak::upgrade) {
        return Ok(file);
    }
    #[cfg(unix)]
    let from_prefetch = if let Some(data) = prefetched.remove(&id) {
        Some(data)
    } else if let Some(worker) = prefetcher {
        worker.wait_for(id, prefetched)
    } else {
        None
    };
    #[cfg(not(unix))]
    let from_prefetch: Option<Vec<u8>> = None;
    let data = if let Some(data) = from_prefetch {
        #[cfg(test)]
        PREFETCHED_BLOB_HITS.set(PREFETCHED_BLOB_HITS.get() + 1);
        data
    } else {
        let (actual, data) = objects.read(id)?;
        if actual != ObjectKind::Blob {
            return Err(Error::UnexpectedKind {
                expected: ObjectKind::Blob,
                actual,
            });
        }
        data
    };
    let file = Arc::new(lines.file(id, data, near)?);
    if lines.live.load(Relaxed) > 512 * 1024 * 1024 {
        return Err(store_corrupt("Blame content limit exceeded"));
    }
    cache.insert(id, Arc::downgrade(&file));
    Ok(file)
}

/// Git's zero-context line comparison leaves complete matching tail
/// blocks outside hunk compaction. Keep the block's first (possibly
/// partial) line in the comparison. This matters for repeated separators.
fn fixed_tail(old: &File, new: &File, lines: Range<usize>) -> usize {
    fixed_tail_bytes(&old.data, new, lines)
}

fn fixed_tail_bytes(old_data: &[u8], new: &File, lines: Range<usize>) -> usize {
    let end = new.starts[lines.end] as usize;
    let data = &new.data[new.starts[lines.start] as usize..end];
    let blocks = old_data
        .rchunks_exact(1024)
        .zip(data.rchunks_exact(1024))
        .take_while(|(a, b)| a == b)
        .count();
    let boundary = end - blocks * 1024;
    let inside = new.starts[lines.clone()].partition_point(|&at| at as usize <= boundary);
    lines.len() - inside
}

/// The line of `old` that each line of `new` came from.
#[cfg(test)]
fn line_matches(
    old: &File,
    new: &File,
    counts: &mut [[u32; 2]],
    algorithm: DiffAlgorithm,
) -> Vec<Option<usize>> {
    // Lines in the fixed tail cannot supply partners. Including their
    // keys can change which lines the search considers.
    let fixed = fixed_tail(old, new, 0..new.len());
    let (a, b) = (old.len() - fixed, new.len() - fixed);
    let text = [old.lines(a), new.lines(b)];
    let ops = align_ids(
        &old.keys[..a],
        &new.keys[..b],
        counts,
        algorithm,
        &[],
        Some([&text[0], &text[1]]),
    );
    let mut mapping = vec![None; new.len()];
    for op in ops {
        if let DiffOp::Equal {
            old_index,
            new_index,
            len,
        } = op
        {
            for offset in 0..len {
                mapping[new_index + offset] = Some(old_index + offset);
            }
        }
    }
    for (i, slot) in mapping[b..].iter_mut().enumerate() {
        *slot = Some(a + i);
    }
    mapping
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{fs, path::Path, process::Command};

    fn git(root: &Path, args: &[&str]) -> Result<(), Error> {
        let output = Command::new("git")
            .current_dir(root)
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", root.join("missing-config"))
            .env("GIT_CONFIG_COUNT", "0")
            .env("GIT_AUTHOR_NAME", "Test")
            .env("GIT_AUTHOR_EMAIL", "test@example.invalid")
            .env("GIT_COMMITTER_NAME", "Test")
            .env("GIT_COMMITTER_EMAIL", "test@example.invalid")
            .env("GIT_AUTHOR_DATE", "2026-01-01T00:00:00Z")
            .env("GIT_COMMITTER_DATE", "2026-01-01T00:00:00Z")
            .args(args)
            .output()?;
        assert!(output.status.success(), "{args:?}: {output:?}");
        Ok(())
    }

    #[test]
    fn repeated_lines_preserve_a_longest_common_subsequence() -> Result<(), Error> {
        // Exhaust every pair of binary strings up to five lines. Use a
        // quadratic DP oracle independent of the bidirectional search.
        let mut files = Vec::new();
        let mut lines = LineKeys::default();
        for bits in 1u32..64 {
            let mut data = Vec::new();
            for i in 0..bits.ilog2() {
                if bits & (1 << i) != 0 {
                    data.push(b'x');
                }
                data.push(b'\n');
            }
            let id = ObjectId::empty_tree(crate::store::HashKind::Sha1);
            files.push(lines.file(id, data, files.last())?);
        }
        for a in &files {
            for b in &files {
                let mut lengths = [[0; 6]; 6];
                for i in 0..a.len() {
                    for j in 0..b.len() {
                        lengths[i + 1][j + 1] = if a.line(i) == b.line(j) {
                            lengths[i][j] + 1
                        } else {
                            lengths[i + 1][j].max(lengths[i][j + 1])
                        };
                    }
                }
                let matches = line_matches(a, b, &mut lines.counts, DiffAlgorithm::Myers);
                let mut next = 0;
                assert_eq!(matches.iter().flatten().count(), lengths[a.len()][b.len()]);
                for (j, i) in matches.iter().enumerate() {
                    if let Some(i) = i {
                        assert!(*i >= next);
                        assert_eq!(a.line(*i), b.line(j));
                        next = *i + 1;
                    }
                }
            }
        }
        Ok(())
    }

    #[test]
    fn blame_line_tracking_scales_with_the_number_of_claims() -> Result<(), Error> {
        for count in [10, 100, 1_000] {
            let fixture = tempfile::tempdir()?;
            let root = fixture.path();
            git(root, &["init", "-q", "-b", "main"])?;
            let source = (0..count)
                .map(|n| format!("original {n:04}\n"))
                .collect::<String>();
            let split = source.len() / 2;
            let edited = format!("{}new line\n{}", &source[..split], &source[split..]);
            fs::write(root.join("file"), source)?;
            git(root, &["add", "file"])?;
            git(root, &["commit", "-qm", "original"])?;
            fs::write(root.join("file"), edited)?;
            git(root, &["commit", "-qam", "insert"])?;
            let repo = Repository::discover(root)?;
            let (blame, visits) =
                repo.blame_with_work(Some(BStr::new(b"HEAD")), b"file", &BlameOptions::default())?;
            assert_eq!(blame.lines.len(), count + 1);
            let inserted = &blame.lines[count / 2];
            assert_eq!(inserted.text, b"new line\n");
            assert!(!blame.origins[inserted.origin].boundary);
            assert_eq!(
                blame
                    .lines
                    .iter()
                    .filter(|line| blame.origins[line.origin].boundary)
                    .count(),
                count
            );
            eprintln!("{count} retained lines: {visits} claim visits");
            assert_eq!(visits, 2 * count + 1);
        }
        Ok(())
    }

    /// Both sides of each merge keep the untouched lines. Claims that meet
    /// again below the merge must be walked once, or every merge would
    /// double the work of the history under it.
    #[test]
    fn claims_that_meet_below_merges_are_walked_once() -> Result<(), Error> {
        const LINES: usize = 40;
        let mut visits = Vec::new();
        for merges in [8, 16, 32] {
            let fixture = tempfile::tempdir()?;
            let root = fixture.path();
            git(root, &["init", "-q", "-b", "main"])?;
            let mut stream = String::new();
            let mut lines: Vec<_> = (0..LINES).map(|n| format!("line {n}\n")).collect();
            let mut commit = |parents: &[usize], lines: &[String], mark: usize| {
                let text = lines.concat();
                let parents: String = parents
                    .iter()
                    .enumerate()
                    .map(|(n, id)| format!("{} :{id}\n", ["from", "merge"][n]))
                    .collect();
                stream += &format!(
                    "commit refs/heads/main\nmark :{mark}\n\
                     committer T <t@example.invalid> {} +0000\ndata 1\nm\n{parents}\
                     M 100644 inline file\ndata {}\n{text}\n",
                    1_767_300_000 + 60 * mark,
                    text.len()
                );
            };
            commit(&[], &lines, 1);
            for n in 0..merges {
                let base = 3 * n + 1;
                let mut left = lines.clone();
                left[n % 20] = format!("left {n}\n");
                commit(&[base], &left, base + 1);
                let mut right = lines.clone();
                right[20 + n % 20] = format!("right {n}\n");
                commit(&[base], &right, base + 2);
                lines[n % 20].clone_from(&left[n % 20]);
                lines[20 + n % 20].clone_from(&right[20 + n % 20]);
                commit(&[base + 1, base + 2], &lines, base + 3);
            }
            let mut child = Command::new("git")
                .current_dir(root)
                .args(["fast-import", "--quiet"])
                .stdin(std::process::Stdio::piped())
                .spawn()?;
            if let Some(mut input) = child.stdin.take() {
                std::io::Write::write_all(&mut input, stream.as_bytes())?;
            }
            assert!(child.wait()?.success());
            for graph in [false, true] {
                if graph {
                    git(root, &["commit-graph", "write", "--reachable"])?;
                }
                let repo = Repository::discover(root)?;
                let head = Some(BStr::new(b"HEAD"));
                let (blame, work) =
                    repo.blame_with_work(head, b"file", &BlameOptions::default())?;
                assert_eq!(blame.lines.len(), LINES);
                // At most each line once per commit.
                assert!(work <= LINES * (3 * merges + 1), "{merges}: {work}");
                visits.push(work);
            }
        }
        eprintln!("claim visits over merges [plain, graph] {visits:?}");
        Ok(())
    }

    #[test]
    fn bloom_merge_first_match_avoids_side_trees() -> Result<(), Error> {
        for merges in [1, 10] {
            let fixture = tempfile::tempdir()?;
            let root = fixture.path();
            git(root, &["init", "-q", "-b", "main"])?;
            fs::write(root.join("file"), b"original\n")?;
            git(root, &["add", "file"])?;
            git(root, &["commit", "-qm", "base"])?;
            for n in 0..merges {
                git(root, &["checkout", "-qB", "side"])?;
                fs::write(root.join("file"), format!("side {n}\n"))?;
                git(root, &["commit", "-qam", "change"])?;
                git(root, &["checkout", "-q", "main"])?;
                git(
                    root,
                    &[
                        "merge",
                        "--no-ff",
                        "-s",
                        "ours",
                        "-qm",
                        "keep first",
                        "side",
                    ],
                )?;
            }
            git(
                root,
                &["commit-graph", "write", "--reachable", "--changed-paths"],
            )?;
            let repo = Repository::discover(root)?;
            crate::store::reset_hotpath_counters();
            let (blame, _) =
                repo.blame_with_work(Some(BStr::new(b"HEAD")), b"file", &BlameOptions::default())?;
            let work = crate::store::hotpath_counters();
            assert_eq!(blame.lines.len(), 1);
            assert!(blame.origins[blame.lines[0].origin].boundary);
            assert_eq!(work.blame_tree_scans, 1);
            assert!(work.odb_tree_reads <= 1);
            assert!(work.odb_commit_reads <= 2);
        }
        Ok(())
    }

    #[test]
    fn zero_overlap_bypass_triggers_on_disjoint_edits() -> Result<(), Error> {
        let fixture = tempfile::tempdir()?;
        let root = fixture.path();
        git(root, &["init", "-q", "-b", "main"])?;
        let mut lines: Vec<String> = (0..40).map(|i| format!("line_{i:02}\n")).collect();
        fs::write(root.join("f.txt"), lines.concat())?;
        git(root, &["add", "f.txt"])?;
        git(root, &["commit", "-qm", "base"])?;
        for step in 0..8usize {
            lines[35 + (step % 4)] = format!("tail_{step}\n");
            fs::write(root.join("f.txt"), lines.concat())?;
            git(root, &["commit", "-qam", &format!("t{step}")])?;
        }
        let repo = Repository::discover(root)?;
        reset_blame_perf_counters();
        let (blame, _) = repo.blame_with_work(
            Some(BStr::new(b"HEAD")),
            b"f.txt",
            &BlameOptions {
                range: Some(1..=5),
                ..Default::default()
            },
        )?;
        let (zero_overlap_skips, _prefetch_hits) = blame_perf_counters();
        assert_eq!(blame.lines.len(), 5);
        assert!(
            zero_overlap_skips >= 8,
            "expected zero-overlap bypass on all 8 disjoint commits, got {zero_overlap_skips}"
        );
        Ok(())
    }

    #[test]
    fn prefetched_blobs_enforces_byte_budget_and_evicts_unconsumed() {
        let mut cache = PrefetchedBlobs::default();
        let chunk_len = 8 * 1024 * 1024; // 8 MiB
        let mut ids = Vec::new();
        for i in 0..8u8 {
            let mut raw = [0u8; 20];
            raw[0] = i + 1;
            let id = ObjectId::from(rgit_kernel::oid::Oid::Sha1(raw));
            ids.push(id);
            cache.insert(id, vec![i; chunk_len]);
            assert!(
                cache.bytes <= MAX_PREFETCH_BYTES,
                "prefetched bytes {} exceeded MAX_PREFETCH_BYTES {}",
                cache.bytes,
                MAX_PREFETCH_BYTES
            );
        }
        // Only the 4 newest 8 MiB chunks fit within the 32 MiB cap.
        assert_eq!(cache.bytes, MAX_PREFETCH_BYTES);
        assert!(!cache.contains_key(&ids[0]));
        assert!(cache.contains_key(&ids[7]));
        // Removing decrements tracked bytes accurately.
        let popped = cache.remove(&ids[7]);
        assert_eq!(popped.as_ref().map(Vec::len), Some(chunk_len));
        assert_eq!(cache.bytes, MAX_PREFETCH_BYTES - chunk_len);
        // Oversized single blobs (> MAX_PREFETCH_BYTES) are dropped immediately.
        let big_id = ObjectId::from(rgit_kernel::oid::Oid::Sha1([0xff; 20]));
        cache.insert(big_id, vec![0u8; MAX_PREFETCH_BYTES + 1]);
        assert!(!cache.contains_key(&big_id));
        assert!(cache.bytes <= MAX_PREFETCH_BYTES);
    }
}
