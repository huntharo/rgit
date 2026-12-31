//! Line alignment that reproduces C Git's default text diff.
//!
//! The search is the linear-space bidirectional algorithm from Myers,
//! "An O(ND) Difference Algorithm and Its Variations" (1986). Every
//! tie-break, limit and scoring weight below was fitted against black-box
//! runs of C Git and is pinned by the tests in this module and by
//! `crates/rgit-cli/tests/diff_alignment_parity.rs`. Two details of the
//! early stop are the simplest reading of that evidence instead: no known
//! input separates them from their neighbours. A comment marks each.

use std::{
    collections::HashMap,
    hash::{BuildHasherDefault, Hash, Hasher},
};

/// Fast non-cryptographic hasher for internal line-interning tables.
/// Avoids SipHash overhead on every line of large diffs without external crates.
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

use similar::DiffOp;

use super::DiffAlgorithm;

std::thread_local! {
    static WORK: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// Cumulative anchor scans, Myers input lines and frontier steps on this
/// thread. Sample before and after a diff to measure its search work.
#[doc(hidden)]
pub fn alignment_work() -> usize {
    WORK.get()
}

fn count_work(steps: usize) {
    WORK.set(WORK.get().saturating_add(steps));
}

/// Patience stops recursing between anchors at this depth.
const MAX_DEPTH: usize = 24;
/// A line occurring more often than this in a range is never an anchor.
const HISTOGRAM_OCCURRENCES: usize = 64;
/// Histogram stays exact for this many scan steps on one pair of files.
/// Git has no such bound. Past it the remaining ranges use the default
/// search, so that a pathological input cannot stall.
const HISTOGRAM_STEPS: usize = u32::MAX as usize;

/// `--minimal` stays exact for this many search steps. Git has no such
/// bound. Past it the default cost limits apply, so that a pathological
/// input cannot stall.
const MINIMAL_STEPS: usize = u32::MAX as usize;
/// A line matching this many lines of the other file is always "frequent".
const FREQUENT_CAP: usize = 1024;
/// How far a frequent line looks for unmatched neighbours on each side.
const NEIGHBOUR_WINDOW: usize = 100;
/// The search gives up exactness once one split costs this much.
const COST_FLOOR: isize = 256;
/// A diagonal run longer than this arms the early split.
const SNAKE_RUN: isize = 20;
/// The early split needs this much progress per unit of cost.
const SNAKE_GAIN: isize = 4;
/// With no context Git drops an identical tail in blocks of this size.
const TAIL_BLOCK: usize = 1024;

pub(crate) fn align<T: Eq + Hash>(old: &[T], new: &[T], kind: DiffAlgorithm) -> Vec<DiffOp> {
    align_text(old, new, kind, &[], None)
}

/// Align two sequences of comparison keys. `text` holds the original
/// lines of both sides; with it, a change that can slide through equal
/// lines is placed by indentation and blank lines like Git's default.
/// Without it the change is moved as late as possible.
pub(crate) fn align_text<T: Eq + Hash>(
    old: &[T],
    new: &[T],
    kind: DiffAlgorithm,
    preferred: &[bool],
    text: Option<[&[&[u8]]; 2]>,
) -> Vec<DiffOp> {
    // Even a pure insertion can change the longest rare run in a histogram.
    // The other algorithms can skip the search and key interning here.
    let prefix = old.iter().zip(new).take_while(|(a, b)| a == b).count();
    let suffix = old[prefix..]
        .iter()
        .rev()
        .zip(new[prefix..].iter().rev())
        .take_while(|(a, b)| a == b)
        .count();
    if prefix + suffix == old.len().min(new.len())
        && (kind != DiffAlgorithm::Histogram || prefix == 0 || suffix == 0)
    {
        let mut changed = Changed::new(old.len(), new.len());
        changed.old[prefix..old.len() - suffix].fill(true);
        changed.new[prefix..new.len() - suffix].fill(true);
        return changed.into_ops(old, new, text, None);
    }
    let mut intern: FxHashMap<_, _> = FxHashMap::with_capacity_and_hasher(
        old.len().max(new.len()).min(65536),
        Default::default(),
    );
    let mut next = 0u32;
    // The matching ends still participate in anchor selection, but their
    // keys are already known after interning the old side.
    let mut key = |line| {
        *intern.entry(line).or_insert_with(|| {
            let key = next;
            next += 1;
            key
        })
    };
    let old = old.iter().map(&mut key).collect::<Vec<_>>();
    let mut new_ids = Vec::with_capacity(new.len());
    new_ids.extend_from_slice(&old[..prefix]);
    new_ids.extend(new[prefix..new.len() - suffix].iter().map(key));
    new_ids.extend_from_slice(&old[old.len() - suffix..]);
    let new = new_ids;
    drop(intern);
    let mut counts = vec![[0; 2]; next as usize];
    align_ids(&old, &new, &mut counts, kind, preferred, text)
}

/// [`align_text`] for lines that already have small integer keys. `counts`
/// is a zeroed table with a slot for every key. It is zeroed again on
/// return, so aligning many versions of one file reuses a single table.
pub(crate) fn align_ids(
    old: &[u32],
    new: &[u32],
    counts: &mut [[u32; 2]],
    kind: DiffAlgorithm,
    preferred: &[bool],
    text: Option<[&[&[u8]]; 2]>,
) -> Vec<DiffOp> {
    let mut changed = Changed::new(old.len(), new.len());
    match kind {
        DiffAlgorithm::Myers | DiffAlgorithm::Minimal => {
            search(
                old,
                new,
                Some(counts),
                (kind == DiffAlgorithm::Minimal).then_some(MINIMAL_STEPS),
                &mut changed.old,
                &mut changed.new,
            );
        }
        DiffAlgorithm::Patience | DiffAlgorithm::Histogram => {
            let mut ops = Vec::new();
            let budget = if kind == DiffAlgorithm::Histogram {
                HISTOGRAM_STEPS
            } else {
                (old.len() + new.len()).saturating_mul(32)
            };
            let mut scan_budget = budget;
            align_range(
                Lines {
                    preferred,
                    old,
                    new,
                    a: 0,
                    b: 0,
                },
                kind,
                [false; 2],
                0,
                &mut scan_budget,
                &mut ops,
            );
            count_work(budget - scan_budget);
            for op in ops {
                if !matches!(op, DiffOp::Equal { .. }) {
                    changed.old[op.old_range()].fill(true);
                    changed.new[op.new_range()].fill(true);
                }
            }
        }
    }
    let refine = (kind == DiffAlgorithm::Histogram).then_some(HistogramRefinement {
        keys: [old, new],
        counts,
    });
    changed.into_ops(old, new, text, refine)
}

/// Number of whole trailing lines Git ignores before a zero-context diff.
/// It compares fixed-size blocks from the end and then gives back the
/// partial line at the cut.
pub(crate) fn common_tail_lines(old: &[u8], new: &[u8]) -> usize {
    let mut trimmed = 0;
    while trimmed + TAIL_BLOCK <= old.len().min(new.len())
        && old[old.len() - trimmed - TAIL_BLOCK..old.len() - trimmed]
            == new[new.len() - trimmed - TAIL_BLOCK..new.len() - trimmed]
    {
        trimmed += TAIL_BLOCK;
    }
    let tail = &old[old.len() - trimmed..];
    match tail.iter().position(|&byte| byte == b'\n') {
        Some(newline) => tail[newline + 1..]
            .split_inclusive(|&byte| byte == b'\n')
            .count(),
        None => 0,
    }
}

struct HistogramRefinement<'a> {
    keys: [&'a [u32]; 2],
    counts: &'a mut [[u32; 2]],
}

struct Changed {
    old: Vec<bool>,
    new: Vec<bool>,
}

impl Changed {
    fn new(old: usize, new: usize) -> Self {
        Self {
            old: vec![false; old],
            new: vec![false; new],
        }
    }

    /// Slide the changes of both sides, then list the operations.
    fn into_ops<T: Eq>(
        mut self,
        old: &[T],
        new: &[T],
        text: Option<[&[&[u8]]; 2]>,
        mut refine: Option<HistogramRefinement<'_>>,
    ) -> Vec<DiffOp> {
        compact(
            old,
            &mut self.old,
            &mut self.new,
            text.map(|[lines, _]| lines),
            refine.as_mut(),
        );
        if let Some(refine) = &mut refine {
            refine.keys.swap(0, 1);
        }
        compact(
            new,
            &mut self.new,
            &mut self.old,
            text.map(|[_, lines]| lines),
            refine.as_mut(),
        );
        let mut ops = Vec::new();
        self.push_ops(0, 0, &mut ops);
        ops
    }

    /// Unchanged lines pair up in order. Adjacent deleted and inserted
    /// runs form one replacement.
    fn push_ops(&self, a: usize, b: usize, ops: &mut Vec<DiffOp>) {
        let (mut i, mut j) = (0, 0);
        while i < self.old.len() || j < self.new.len() {
            let (old_index, new_index) = (i, j);
            while i < self.old.len() && !self.old[i] && j < self.new.len() && !self.new[j] {
                i += 1;
                j += 1;
            }
            if i > old_index {
                ops.push(DiffOp::Equal {
                    old_index: a + old_index,
                    new_index: b + new_index,
                    len: i - old_index,
                });
            }
            let (old_index, new_index) = (i, j);
            while i < self.old.len() && self.old[i] {
                i += 1;
            }
            while j < self.new.len() && self.new[j] {
                j += 1;
            }
            let (old_len, new_len) = (i - old_index, j - new_index);
            let (old_index, new_index) = (a + old_index, b + new_index);
            match (old_len, new_len) {
                // Only malformed flags leave one side without a partner.
                (0, 0) => {
                    self.push_rest(a, b, i, j, ops);
                    return;
                }
                (0, _) => ops.push(DiffOp::Insert {
                    old_index,
                    new_index,
                    new_len,
                }),
                (_, 0) => ops.push(DiffOp::Delete {
                    old_index,
                    old_len,
                    new_index,
                }),
                _ => ops.push(DiffOp::Replace {
                    old_index,
                    old_len,
                    new_index,
                    new_len,
                }),
            }
        }
    }

    fn push_rest(&self, a: usize, b: usize, i: usize, j: usize, ops: &mut Vec<DiffOp>) {
        let lines = Lines {
            preferred: &[],
            old: &[],
            new: &[],
            a: a + i,
            b: b + j,
        };
        ops.extend(lines.replacement_of(self.old.len() - i, self.new.len() - j));
    }
}

/// Smallest power of two above the square root, in steps of four.
fn root_bound(mut n: usize) -> usize {
    let mut bound = 1;
    while n > 0 {
        n >>= 2;
        bound <<= 1;
    }
    bound
}

/// Mark the changed lines of `old` and `new` the way Git's default
/// algorithm does. `counts` is a zeroed table covering every key when the
/// keys are dense. `minimal` asks for a shortest edit script and holds
/// the number of steps to spend on it. Returns the number of search steps.
fn search(
    old: &[u32],
    new: &[u32],
    counts: Option<&mut [[u32; 2]]>,
    minimal: Option<usize>,
    old_changed: &mut [bool],
    new_changed: &mut [bool],
) -> usize {
    count_work(old.len() + new.len());
    let prefix = old.iter().zip(new).take_while(|(a, b)| a == b).count();
    let suffix = old[prefix..]
        .iter()
        .rev()
        .zip(new[prefix..].iter().rev())
        .take_while(|(a, b)| a == b)
        .count();
    let (old_end, new_end) = (old.len() - suffix, new.len() - suffix);
    if prefix == old_end {
        new_changed[prefix..new_end].fill(true);
        return 0;
    }
    if prefix == new_end {
        old_changed[prefix..old_end].fill(true);
        return 0;
    }
    // Occurrences count the whole file, including the common ends.
    let (in_new, in_old) = occurrences(old, new, prefix..old_end, prefix..new_end, counts);
    let frequent = minimal.is_none();
    let old_kept = candidates(&in_new, old.len(), frequent);
    let new_kept = candidates(&in_old, new.len(), frequent);
    let mut kept = vec![false; old_end - prefix];
    for &i in &old_kept {
        kept[i] = true;
    }
    for (slot, kept) in old_changed[prefix..old_end].iter_mut().zip(&kept) {
        *slot = !kept;
    }
    kept.clear();
    kept.resize(new_end - prefix, false);
    for &j in &new_kept {
        kept[j] = true;
    }
    for (slot, kept) in new_changed[prefix..new_end].iter_mut().zip(&kept) {
        *slot = !kept;
    }
    let a: Vec<u32> = old_kept.iter().map(|&i| old[prefix + i]).collect();
    let b: Vec<u32> = new_kept.iter().map(|&j| new[prefix + j]).collect();
    let diagonals = a.len() + b.len() + 3;
    let mut frontiers = Frontiers {
        a: &a,
        b: &b,
        forward: vec![0; diagonals + 1],
        backward: vec![0; diagonals + 1],
        offset: b.len() as isize + 2,
        limit: (root_bound(diagonals) as isize).max(COST_FLOOR),
        exact_steps: minimal.unwrap_or(usize::MAX),
        work: 0,
    };
    let mut pending = vec![(0, a.len() as isize, 0, b.len() as isize, minimal.is_some())];
    while let Some((mut a0, mut a1, mut b0, mut b1, exact)) = pending.pop() {
        while a0 < a1 && b0 < b1 && a[a0 as usize] == b[b0 as usize] {
            a0 += 1;
            b0 += 1;
        }
        while a0 < a1 && b0 < b1 && a[a1 as usize - 1] == b[b1 as usize - 1] {
            a1 -= 1;
            b1 -= 1;
        }
        let mark_old = |changed: &mut [bool], from: isize, to: isize| {
            for &i in &old_kept[from as usize..to as usize] {
                changed[prefix + i] = true;
            }
        };
        let mark_new = |changed: &mut [bool], from: isize, to: isize| {
            for &j in &new_kept[from as usize..to as usize] {
                changed[prefix + j] = true;
            }
        };
        if a0 == a1 {
            mark_new(new_changed, b0, b1);
            continue;
        }
        if b0 == b1 {
            mark_old(old_changed, a0, a1);
            continue;
        }
        let split = frontiers.split(a0, a1, b0, b1, exact);
        let inside = (a0..=a1).contains(&split.x) && (b0..=b1).contains(&split.y);
        if !inside || (split.x, split.y) == (a0, b0) || (split.x, split.y) == (a1, b1) {
            // Unreachable for a consistent search. Never loop on it.
            mark_old(old_changed, a0, a1);
            mark_new(new_changed, b0, b1);
            continue;
        }
        pending.push((a0, split.x, b0, split.y, exact || split.low_exact));
        pending.push((split.x, a1, split.y, b1, exact || split.high_exact));
    }
    count_work(frontiers.work);
    frontiers.work
}

/// For each line of the two changed middles, its number of occurrences
/// in the whole other file.
fn occurrences(
    old: &[u32],
    new: &[u32],
    old_mid: std::ops::Range<usize>,
    new_mid: std::ops::Range<usize>,
    counts: Option<&mut [[u32; 2]]>,
) -> (Vec<u32>, Vec<u32>) {
    if let Some(counts) = counts {
        for &id in old {
            counts[id as usize][0] += 1;
        }
        for &id in new {
            counts[id as usize][1] += 1;
        }
        let of = |ids: &[u32], side: usize| {
            ids.iter()
                .map(|&id| counts[id as usize][side])
                .collect::<Vec<_>>()
        };
        let result = (of(&old[old_mid], 1), of(&new[new_mid], 0));
        for &id in old.iter().chain(new) {
            counts[id as usize] = [0; 2];
        }
        result
    } else {
        let mut counts: FxHashMap<u32, [u32; 2]> = FxHashMap::default();
        for &id in old {
            counts.entry(id).or_default()[0] += 1;
        }
        for &id in new {
            counts.entry(id).or_default()[1] += 1;
        }
        let of = |id: &u32, side: usize| counts.get(id).map_or(0, |count| count[side]);
        (
            old[old_mid].iter().map(|id| of(id, 1)).collect(),
            new[new_mid].iter().map(|id| of(id, 0)).collect(),
        )
    }
}

/// Positions of one changed middle that take part in the search.
/// A line absent from the other file never matches. A frequent line
/// between enough such lines is dropped as well, because matching it
/// would split one large change around an incidental line.
fn candidates(in_other: &[u32], file_lines: usize, frequent: bool) -> Vec<usize> {
    let limit = root_bound(file_lines).min(FREQUENT_CAP);
    let class = |count: u32| match count as usize {
        0 => 0u8,
        count if frequent && count >= limit => 2,
        _ => 1,
    };
    // Unmatched and other frequent lines directly beside a position.
    let beside = |side: &mut dyn Iterator<Item = &u32>| {
        let (mut absent, mut others) = (0, 0);
        for &count in side {
            match class(count) {
                0 => absent += 1,
                2 => others += 1,
                _ => break,
            }
        }
        (absent, others)
    };
    (0..in_other.len())
        .filter(|&i| match class(in_other[i]) {
            0 => false,
            1 => true,
            _ => {
                let window = i.saturating_sub(NEIGHBOUR_WINDOW)..i;
                let (before, others_before) = beside(&mut in_other[window].iter().rev());
                let (after, others_after) =
                    beside(&mut in_other[i + 1..].iter().take(NEIGHBOUR_WINDOW));
                before == 0 || after == 0 || before + after < 3 * (others_before + others_after) + 7
            }
        })
        .collect()
}

struct Frontiers<'a> {
    a: &'a [u32],
    b: &'a [u32],
    /// Furthest `x` per diagonal `x - y`, searching from the box start.
    forward: Vec<isize>,
    /// Nearest `x` per diagonal, searching from the box end.
    backward: Vec<isize>,
    offset: isize,
    limit: isize,
    /// An exact search turns approximate after this many steps.
    exact_steps: usize,
    work: usize,
}

struct Split {
    x: isize,
    y: isize,
    /// The half before or after the split is already known to be cheap,
    /// so it is solved without the early exits. Tests pin this for the
    /// two halves, but not for each kind of early exit on its own.
    low_exact: bool,
    high_exact: bool,
    /// Exact shortest edit distance of the whole box when forward and
    /// backward frontiers met without an early split.
    exact_distance: Option<isize>,
}

impl Frontiers<'_> {
    /// Find a point on a shortest edit path through a box whose first and
    /// last lines differ. Both searches advance by one edit per round.
    /// Diagonals run from high to low, and a forward step prefers the
    /// deletion when both neighbours reach equally far.
    fn split(&mut self, a0: isize, a1: isize, b0: isize, b1: isize, exact: bool) -> Split {
        let (a, b, offset) = (self.a, self.b, self.offset);
        let at = |diagonal: isize| (diagonal + offset) as usize;
        let (low, high) = (a0 - b1, a1 - b0);
        let (start, end) = (a0 - b0, a1 - b1);
        let odd = (start - end) & 1 != 0;
        let (mut fmin, mut fmax, mut bmin, mut bmax) = (start, start, end, end);
        self.forward[at(start)] = a0;
        self.backward[at(end)] = a1;
        let mut cost = 0;
        loop {
            cost += 1;
            let mut long_run = false;
            if fmin > low {
                fmin -= 1;
                self.forward[at(fmin - 1)] = -1;
            } else {
                fmin += 1;
            }
            if fmax < high {
                fmax += 1;
                self.forward[at(fmax + 1)] = -1;
            } else {
                fmax -= 1;
            }
            let mut d = fmax;
            while d >= fmin {
                let (below, above) = (self.forward[at(d - 1)], self.forward[at(d + 1)]);
                let entry = if below >= above { below + 1 } else { above };
                let (mut x, mut y) = (entry, entry - d);
                while x < a1 && y < b1 && a[x as usize] == b[y as usize] {
                    x += 1;
                    y += 1;
                }
                self.work = self.work.saturating_add(1 + (x - entry) as usize);
                long_run |= x - entry > SNAKE_RUN;
                self.forward[at(d)] = x;
                if odd && (bmin..=bmax).contains(&d) && self.backward[at(d)] <= x {
                    return Split {
                        x,
                        y,
                        low_exact: true,
                        high_exact: true,
                        exact_distance: Some(2 * cost - 1),
                    };
                }
                d -= 2;
            }
            if bmin > low {
                bmin -= 1;
                self.backward[at(bmin - 1)] = isize::MAX;
            } else {
                bmin += 1;
            }
            if bmax < high {
                bmax += 1;
                self.backward[at(bmax + 1)] = isize::MAX;
            } else {
                bmax -= 1;
            }
            let mut d = bmax;
            while d >= bmin {
                let (below, above) = (self.backward[at(d - 1)], self.backward[at(d + 1)]);
                let entry = if below < above { below } else { above - 1 };
                let (mut x, mut y) = (entry, entry - d);
                while x > a0 && y > b0 && a[x as usize - 1] == b[y as usize - 1] {
                    x -= 1;
                    y -= 1;
                }
                self.work = self.work.saturating_add(1 + (entry - x) as usize);
                long_run |= entry - x > SNAKE_RUN;
                self.backward[at(d)] = x;
                if !odd && (fmin..=fmax).contains(&d) && x <= self.forward[at(d)] {
                    return Split {
                        x,
                        y,
                        low_exact: true,
                        high_exact: true,
                        exact_distance: Some(2 * cost),
                    };
                }
                d -= 2;
            }
            if exact && self.work < self.exact_steps {
                continue;
            }
            // An expensive search stops early at a diagonal that is far
            // ahead and has just crossed a long run of equal lines.
            // Unpinned: the stop stays `SNAKE_RUN` lines inside the box,
            // give or take one line.
            if cost > COST_FLOOR && long_run {
                let mut best = 0;
                let mut point = (0, 0);
                let mut d = fmax;
                while d >= fmin {
                    let x = self.forward[at(d)];
                    let y = x - d;
                    let gain = (x - a0) + (y - b0) - (d - start).abs();
                    if gain > SNAKE_GAIN * cost
                        && gain > best
                        && (a0 + SNAKE_RUN..a1 - SNAKE_RUN).contains(&x)
                        && (b0 + SNAKE_RUN..b1 - SNAKE_RUN).contains(&y)
                        && (1..=SNAKE_RUN).all(|k| a[(x - k) as usize] == b[(y - k) as usize])
                    {
                        best = gain;
                        point = (x, y);
                    }
                    d -= 2;
                }
                if best > 0 {
                    return Split {
                        x: point.0,
                        y: point.1,
                        low_exact: true,
                        high_exact: false,
                        exact_distance: None,
                    };
                }
                let mut d = bmax;
                while d >= bmin {
                    let x = self.backward[at(d)];
                    let y = x - d;
                    let gain = (a1 - x) + (b1 - y) - (d - end).abs();
                    if gain > SNAKE_GAIN * cost
                        && gain > best
                        && (a0 + 1..=a1 - SNAKE_RUN).contains(&x)
                        && (b0 + 1..=b1 - SNAKE_RUN).contains(&y)
                        && (0..SNAKE_RUN).all(|k| a[(x + k) as usize] == b[(y + k) as usize])
                    {
                        best = gain;
                        point = (x, y);
                    }
                    d -= 2;
                }
                if best > 0 {
                    return Split {
                        x: point.0,
                        y: point.1,
                        low_exact: false,
                        high_exact: true,
                        exact_distance: None,
                    };
                }
            }
            // At the cost limit take whichever search got furthest,
            // clipped to the box. The backward search wins a tie.
            if cost >= self.limit {
                let (mut best_forward, mut forward) = (-1, (a0, b0));
                let mut d = fmax;
                while d >= fmin {
                    let mut x = self.forward[at(d)].min(a1);
                    let mut y = x - d;
                    if y > b1 {
                        x = b1 + d;
                        y = b1;
                    }
                    if x + y > best_forward {
                        best_forward = x + y;
                        forward = (x, y);
                    }
                    d -= 2;
                }
                let (mut best_backward, mut backward) = (isize::MAX, (a1, b1));
                let mut d = bmax;
                while d >= bmin {
                    let mut x = self.backward[at(d)].max(a0);
                    let mut y = x - d;
                    if y < b0 {
                        x = b0 + d;
                        y = b0;
                    }
                    if x + y < best_backward {
                        best_backward = x + y;
                        backward = (x, y);
                    }
                    d -= 2;
                }
                return if best_forward - (a0 + b0) > (a1 + b1) - best_backward {
                    Split {
                        x: forward.0,
                        y: forward.1,
                        low_exact: true,
                        high_exact: false,
                        exact_distance: None,
                    }
                } else {
                    Split {
                        x: backward.0,
                        y: backward.1,
                        low_exact: false,
                        high_exact: true,
                        exact_distance: None,
                    }
                };
            }
        }
    }
}

/// Slide every change of one file through equal lines. A change joins
/// the changes it touches, then lines up with a change of the other
/// file if it can, and otherwise takes the best-scoring position, or the
/// latest one without `text`.
fn compact<T: Eq>(
    lines: &[T],
    changed: &mut [bool],
    other: &mut [bool],
    text: Option<&[&[u8]]>,
    refine: Option<&mut HistogramRefinement<'_>>,
) {
    let mut gaps: Vec<[std::ops::Range<usize>; 2]> = Vec::new();
    let scorer = text
        .filter(|text| text.len() == lines.len())
        .map(|lines| Slider { lines });
    let (len, other_len) = (lines.len(), other.len());
    let run_end = |flags: &[bool], mut at: usize| {
        while at < flags.len() && flags[at] {
            at += 1;
        }
        at
    };
    let run_start = |flags: &[bool], mut at: usize| {
        while at > 0 && flags[at - 1] {
            at -= 1;
        }
        at
    };
    // `start..end` is a possibly empty change between two unchanged
    // lines. `other_start..other_end` is the change between the same
    // pair of lines in the other file.
    let (mut start, mut end) = (0, run_end(changed, 0));
    let (mut other_start, mut other_end) = (0usize, run_end(other, 0));
    loop {
        if start != end {
            let original = (start, end);
            let mut earliest;
            let mut beside_other;
            loop {
                let size = end - start;
                beside_other = None;
                while start > 0 && lines[start - 1] == lines[end - 1] {
                    start -= 1;
                    end -= 1;
                    changed[start] = true;
                    changed[end] = false;
                    let Some(previous) = other_start.checked_sub(1) else {
                        return;
                    };
                    other_end = previous;
                    // Sliding into a pending replacement absorbs it. Use
                    // its bounds instead of scanning both runs again.
                    if let Some([a, b]) = gaps.last()
                        && a.end == start
                    {
                        debug_assert_eq!(b.end, other_end);
                        start = a.start;
                        other_start = b.start;
                        gaps.pop();
                    } else {
                        start = run_start(changed, start);
                        other_start = run_start(other, previous);
                    }
                }
                earliest = end;
                if other_end > other_start {
                    beside_other = Some(end);
                }
                while end < len && lines[start] == lines[end] {
                    changed[start] = false;
                    changed[end] = true;
                    start += 1;
                    end = run_end(changed, end + 1);
                    if other_end >= other_len {
                        return;
                    }
                    other_start = other_end + 1;
                    other_end = run_end(other, other_start);
                    if other_end > other_start {
                        beside_other = Some(end);
                    }
                }
                if end - start == size {
                    break;
                }
            }
            let target = if end == earliest {
                end
            } else if let Some(target) = beside_other {
                target
            } else if let Some(scorer) = &scorer {
                scorer.place(earliest, end, end - start)
            } else {
                end
            };
            while end > target && start > 0 {
                start -= 1;
                end -= 1;
                changed[start] = true;
                changed[end] = false;
                let Some(previous) = other_start.checked_sub(1) else {
                    return;
                };
                other_end = previous;
                other_start = run_start(other, previous);
            }
            if refine.is_some() && original != (start, end) && other_start < other_end {
                gaps.push([start..end, other_start..other_end]);
            }
        }
        if end >= len || other_end >= other_len {
            break;
        }
        start = end + 1;
        end = run_end(changed, start);
        other_start = other_end + 1;
        other_end = run_end(other, other_start);
    }
    // Search each disjoint replacement once, after all merges on this
    // side. The moving side goes first to break ties. Git keeps the new
    // matches in place without compacting these sub-hunks again.
    if let Some(HistogramRefinement {
        keys: [here, there],
        counts,
    }) = refine
    {
        for [left, right] in gaps {
            let a = &mut changed[left.clone()];
            let b = &mut other[right.clone()];
            a.fill(false);
            b.fill(false);
            search(&here[left], &there[right], Some(counts), None, a, b);
        }
    }
}

/// Git's indent heuristic for a change that can slide. Each candidate
/// position is judged by the two places where it cuts the file: the
/// lines there, their indentation and the blank lines around them.
struct Slider<'a> {
    lines: &'a [&'a [u8]],
}

/// Only this many positions above the latest one are considered.
const MAX_SLIDE: usize = 100;
/// Blank lines counted on each side of a cut.
const MAX_BLANKS: usize = 20;
/// Indentation is measured up to this column.
const MAX_INDENT: usize = 200;
/// A lower or higher total indentation outweighs this much penalty.
const INDENT_WEIGHT: i64 = 60;
const START_OF_FILE: i64 = 1;
const END_OF_FILE: i64 = 21;
const PER_BLANK: i64 = -30;
const PER_FOLLOWING_BLANK: i64 = 6;
/// Penalties for a cut whose line is indented more than, or less than,
/// the previous text line. The second value applies next to blank lines.
const DEEPER: [i64; 2] = [-4, 10];
/// Shallower than the previous line but followed by a deeper one.
const SHALLOWER_BEFORE_DEEPER: [i64; 2] = [24, 17];
const SHALLOWER: [i64; 2] = [23, 17];

#[derive(Clone, Copy)]
struct Score {
    indent: i64,
    penalty: i64,
}

impl Slider<'_> {
    /// Column of the first text byte. A tab advances to the next multiple
    /// of eight and a carriage return has no width. `None` is a blank
    /// line. Vertical tab and form feed count as text.
    fn indent(line: &[u8]) -> Option<usize> {
        let mut column = 0;
        for &byte in line {
            match byte {
                b' ' => column += 1,
                b'\t' => column += 8 - column % 8,
                b'\n' | b'\r' => {}
                _ => return Some(column.min(MAX_INDENT)),
            }
            if column >= MAX_INDENT {
                return Some(MAX_INDENT);
            }
        }
        None
    }

    fn cut(&self, at: usize) -> Score {
        let line = self.lines.get(at);
        let indent = line.and_then(|line| Self::indent(line));
        // Stop counting blank lines at the limit and treat the line
        // beyond it as unindented text.
        let around = |lines: &mut dyn Iterator<Item = &&[u8]>| {
            let mut blanks = 0;
            for line in lines {
                let indent = Self::indent(line);
                if indent.is_some() {
                    return (blanks, indent);
                }
                blanks += 1;
                if blanks == MAX_BLANKS {
                    return (blanks, Some(0));
                }
            }
            (blanks, None)
        };
        let (blanks_before, indent_before) = around(&mut self.lines[..at].iter().rev());
        let (blanks_after, indent_after) =
            around(&mut self.lines.get(at + 1..).unwrap_or_default().iter());
        let mut penalty = 0;
        if indent_before.is_none() && blanks_before == 0 {
            penalty += START_OF_FILE;
        }
        if line.is_none() {
            penalty += END_OF_FILE;
        }
        // A blank line at the cut belongs to the blank run after it.
        let following = if indent.is_none() {
            1 + blanks_after
        } else {
            0
        };
        let blanks = blanks_before + following;
        penalty += PER_BLANK * blanks as i64 + PER_FOLLOWING_BLANK * following as i64;
        let indent = indent.or(indent_after);
        let blank = usize::from(blanks != 0);
        if let (Some(indent), Some(before)) = (indent, indent_before) {
            if indent > before {
                penalty += DEEPER[blank];
            } else if indent < before {
                penalty += if indent_after.is_some_and(|after| after > indent) {
                    SHALLOWER_BEFORE_DEEPER[blank]
                } else {
                    SHALLOWER[blank]
                };
            }
        }
        Score {
            indent: indent.map_or(-1, |indent| indent as i64),
            penalty,
        }
    }

    /// Choose the end of a change of `size` lines that may end anywhere
    /// in `earliest..=latest`. Later positions win ties.
    fn place(&self, earliest: usize, latest: usize, size: usize) -> usize {
        let first = earliest
            .max(latest.saturating_sub(size + 1))
            .max(latest.saturating_sub(MAX_SLIDE));
        let mut best: Option<(Score, usize)> = None;
        for end in first..=latest {
            let Some(start) = end.checked_sub(size) else {
                continue;
            };
            let (head, tail) = (self.cut(start), self.cut(end));
            let score = Score {
                indent: head.indent + tail.indent,
                penalty: head.penalty + tail.penalty,
            };
            let better = best.is_none_or(|(best, _)| {
                let order =
                    i64::from(score.indent > best.indent) - i64::from(score.indent < best.indent);
                INDENT_WEIGHT * order + score.penalty - best.penalty <= 0
            });
            if better {
                best = Some((score, end));
            }
        }
        best.map_or(latest, |(_, end)| end)
    }
}

#[derive(Clone, Copy)]
struct Lines<'a> {
    preferred: &'a [bool],
    old: &'a [u32],
    new: &'a [u32],
    a: usize,
    b: usize,
}

impl Lines<'_> {
    fn sub(self, a: usize, b: usize, end_a: usize, end_b: usize) -> Self {
        Self {
            preferred: self.preferred,
            old: &self.old[a..end_a],
            new: &self.new[b..end_b],
            a: self.a + a,
            b: self.b + b,
        }
    }

    fn tail(self, a: usize, b: usize) -> Self {
        self.sub(a, b, self.old.len(), self.new.len())
    }

    fn equal(self, len: usize) -> DiffOp {
        DiffOp::Equal {
            old_index: self.a,
            new_index: self.b,
            len,
        }
    }

    fn replacement(self) -> Option<DiffOp> {
        self.replacement_of(self.old.len(), self.new.len())
    }

    fn replacement_of(self, old_len: usize, new_len: usize) -> Option<DiffOp> {
        match (old_len, new_len) {
            (0, 0) => None,
            (0, new_len) => Some(DiffOp::Insert {
                old_index: self.a,
                new_index: self.b,
                new_len,
            }),
            (old_len, 0) => Some(DiffOp::Delete {
                old_index: self.a,
                old_len,
                new_index: self.b,
            }),
            (old_len, new_len) => Some(DiffOp::Replace {
                old_index: self.a,
                old_len,
                new_index: self.b,
                new_len,
            }),
        }
    }
}

/// Patience and histogram anchors. A range without anchors falls back
/// to the default search.
fn align_range(
    lines: Lines<'_>,
    kind: DiffAlgorithm,
    beside: [bool; 2],
    depth: usize,
    budget: &mut usize,
    ops: &mut Vec<DiffOp>,
) {
    if kind == DiffAlgorithm::Histogram {
        histogram_ranges(lines, budget, ops);
    } else {
        patience_range(lines, beside, depth, budget, ops);
    }
}

/// Split at the longest run of the rarest lines, then do the same on each
/// side of it. Like Git, the recursion has no depth limit and never trims
/// common ends: a file that repeats one line between its edits takes one
/// level for each of them. Pending ranges are kept on the heap and are
/// finished from left to right.
fn histogram_ranges(lines: Lines<'_>, budget: &mut usize, ops: &mut Vec<DiffOp>) {
    enum Step<'a> {
        Range(Lines<'a>),
        Equal(DiffOp),
    }
    let Some(mut index) = HistogramIndex::new(lines) else {
        myers(lines, ops);
        return;
    };
    let mut pending = vec![Step::Range(lines)];
    while let Some(step) = pending.pop() {
        let lines = match step {
            Step::Range(lines) => lines,
            Step::Equal(op) => {
                ops.push(op);
                continue;
            }
        };
        if lines.old.is_empty() || lines.new.is_empty() {
            ops.extend(lines.replacement());
            continue;
        }
        let work = lines.old.len() + lines.new.len();
        if work > *budget {
            myers(lines, ops);
            continue;
        }
        *budget -= work;
        // A single unmatched pair has no anchor. Don't evict the
        // frequency table for the remaining suffix to discover this.
        if lines.old.len() == 1 && lines.new.len() == 1 && lines.old != lines.new {
            ops.extend(lines.replacement());
            continue;
        }
        match index.longest(lines, budget) {
            Some((x, y, length)) => {
                pending.push(Step::Range(lines.tail(x + length, y + length)));
                pending.push(Step::Equal(lines.tail(x, y).equal(length)));
                pending.push(Step::Range(lines.sub(0, 0, x, y)));
            }
            None => myers(lines, ops),
        }
    }
}

fn patience_range(
    lines: Lines<'_>,
    [trim_head, trim_tail]: [bool; 2],
    depth: usize,
    budget: &mut usize,
    ops: &mut Vec<DiffOp>,
) {
    if lines.old.is_empty() || lines.new.is_empty() {
        ops.extend(lines.replacement());
        return;
    }
    let work = lines.old.len() + lines.new.len();
    if depth == MAX_DEPTH || work > *budget {
        myers(lines, ops);
        return;
    }
    *budget -= work;
    // Beside patience anchors, common lines join the anchor. Elsewhere they
    // count towards what is unique. A line that could join either anchor
    // joins the later one.
    let suffix = lines
        .old
        .iter()
        .rev()
        .zip(lines.new.iter().rev())
        .take_while(|(a, b)| trim_tail && a == b)
        .count();
    let shorter = lines.old.len().min(lines.new.len()) - suffix;
    let prefix = lines
        .old
        .iter()
        .zip(lines.new)
        .take(shorter)
        .take_while(|(a, b)| trim_head && a == b)
        .count();
    if prefix != 0 {
        ops.push(lines.equal(prefix));
    }
    let lines = lines.tail(prefix, prefix);
    let center = lines.sub(0, 0, lines.old.len() - suffix, lines.new.len() - suffix);
    if center.old.is_empty() || center.new.is_empty() {
        ops.extend(center.replacement());
    } else {
        let anchors = patience(center);
        if anchors.is_empty() {
            myers(center, ops);
        } else {
            let (mut a, mut b) = (0, 0);
            for (x, y, length) in anchors {
                patience_range(center.sub(a, b, x, y), [true; 2], depth + 1, budget, ops);
                ops.push(center.tail(x, y).equal(length));
                (a, b) = (x + length, y + length);
            }
            patience_range(center.tail(a, b), [true, false], depth + 1, budget, ops);
        }
    }
    if suffix != 0 {
        ops.push(lines.tail(center.old.len(), center.new.len()).equal(suffix));
    }
}

/// Plain Myers diffstat counts (`(insertions, deletions)`) using the exact
/// same frequent-line discarding, frontier limits, and early-split rules as
/// [`search`], without retaining per-line flags, sliding hunks, or building
/// edit scripts.
pub(crate) fn quick_counts(before: &[u8], after: &[u8]) -> Option<(usize, usize)> {
    if before == after {
        return Some((0, 0));
    }
    let lines = |bytes: &[u8]| bytes.split_inclusive(|&b| b == b'\n').count();
    if before.is_empty() || after.is_empty() {
        return Some((lines(after), lines(before)));
    }
    if before.len().saturating_add(after.len()) > 32 * 1024 * 1024 {
        return None;
    }
    let old_lines: Vec<&[u8]> = before.split_inclusive(|&b| b == b'\n').collect();
    let new_lines: Vec<&[u8]> = after.split_inclusive(|&b| b == b'\n').collect();
    let prefix = old_lines
        .iter()
        .zip(&new_lines)
        .take_while(|(a, b)| a == b)
        .count();
    let suffix = old_lines[prefix..]
        .iter()
        .rev()
        .zip(new_lines[prefix..].iter().rev())
        .take_while(|(a, b)| a == b)
        .count();
    let old_end = old_lines.len() - suffix;
    let new_end = new_lines.len() - suffix;
    if prefix == old_end {
        return Some((new_end - prefix, 0));
    }
    if prefix == new_end {
        return Some((0, old_end - prefix));
    }
    let mut intern: FxHashMap<&[u8], u32> = FxHashMap::with_capacity_and_hasher(
        old_lines.len().max(new_lines.len()).min(65536),
        Default::default(),
    );
    let mut next = 0u32;
    let old: Vec<u32> = old_lines
        .iter()
        .map(|&line| {
            *intern.entry(line).or_insert_with(|| {
                let id = next;
                next += 1;
                id
            })
        })
        .collect();
    let mut new = Vec::with_capacity(new_lines.len());
    new.extend_from_slice(&old[..prefix]);
    new.extend(new_lines[prefix..new_end].iter().map(|&line| {
        *intern.entry(line).or_insert_with(|| {
            let id = next;
            next += 1;
            id
        })
    }));
    new.extend_from_slice(&old[old_end..]);
    drop(intern);
    let mut counts = vec![[0u32; 2]; next as usize];
    count_work(old.len() + new.len());
    let (in_new, in_old) = occurrences(
        &old,
        &new,
        prefix..old_end,
        prefix..new_end,
        Some(&mut counts),
    );
    let old_kept = candidates(&in_new, old.len(), true);
    let new_kept = candidates(&in_old, new.len(), true);
    let mut deletions = (old_end - prefix) - old_kept.len();
    let mut insertions = (new_end - prefix) - new_kept.len();
    let a: Vec<u32> = old_kept.iter().map(|&i| old[prefix + i]).collect();
    let b: Vec<u32> = new_kept.iter().map(|&j| new[prefix + j]).collect();
    let diagonals = a.len() + b.len() + 3;
    let mut frontiers = Frontiers {
        a: &a,
        b: &b,
        forward: vec![0; diagonals + 1],
        backward: vec![0; diagonals + 1],
        offset: b.len() as isize + 2,
        limit: (root_bound(diagonals) as isize).max(COST_FLOOR),
        exact_steps: usize::MAX,
        work: 0,
    };
    let mut pending = vec![(0, a.len() as isize, 0, b.len() as isize, false)];
    while let Some((mut a0, mut a1, mut b0, mut b1, exact)) = pending.pop() {
        while a0 < a1 && b0 < b1 && a[a0 as usize] == b[b0 as usize] {
            a0 += 1;
            b0 += 1;
        }
        while a0 < a1 && b0 < b1 && a[a1 as usize - 1] == b[b1 as usize - 1] {
            a1 -= 1;
            b1 -= 1;
        }
        if a0 == a1 {
            insertions += (b1 - b0) as usize;
            continue;
        }
        if b0 == b1 {
            deletions += (a1 - a0) as usize;
            continue;
        }
        let split = frontiers.split(a0, a1, b0, b1, exact);
        if let Some(distance) = split.exact_distance {
            let n = (a1 - a0) as usize;
            let m = (b1 - b0) as usize;
            let d = distance as usize;
            if d >= n.abs_diff(m) && d <= n + m {
                deletions += (d + n - m) / 2;
                insertions += (d + m - n) / 2;
                continue;
            }
        }
        let inside = (a0..=a1).contains(&split.x) && (b0..=b1).contains(&split.y);
        if !inside || (split.x, split.y) == (a0, b0) || (split.x, split.y) == (a1, b1) {
            deletions += (a1 - a0) as usize;
            insertions += (b1 - b0) as usize;
            continue;
        }
        pending.push((a0, split.x, b0, split.y, exact || split.low_exact));
        pending.push((split.x, a1, split.y, b1, exact || split.high_exact));
    }
    count_work(frontiers.work);
    Some((insertions, deletions))
}

fn myers(lines: Lines<'_>, ops: &mut Vec<DiffOp>) {
    let mut changed = Changed::new(lines.old.len(), lines.new.len());
    search(
        lines.old,
        lines.new,
        None,
        None,
        &mut changed.old,
        &mut changed.new,
    );
    changed.push_ops(lines.a, lines.b, ops);
}

fn unique_positions(lines: &[u32]) -> FxHashMap<u32, Option<usize>> {
    let mut positions = FxHashMap::default();
    for (index, &id) in lines.iter().enumerate() {
        positions
            .entry(id)
            .and_modify(|slot| *slot = None)
            .or_insert(Some(index));
    }
    positions
}

fn patience(lines: Lines<'_>) -> Vec<(usize, usize, usize)> {
    let left = unique_positions(lines.old);
    let right = unique_positions(lines.new);
    let mut chain: Vec<(usize, usize, Option<usize>)> = Vec::new();
    let mut tails: Vec<usize> = Vec::new();
    let mut pinned = 0;
    for (a, id) in lines.old.iter().enumerate() {
        if left[id].is_none() {
            continue;
        }
        let Some(&Some(b)) = right.get(id) else {
            continue;
        };
        let index = tails.partition_point(|&slot| chain[slot].1 < b);
        // A requested unique line pins the prefix of the increasing chain.
        // Later candidates may extend it but cannot displace it.
        if index < pinned {
            continue;
        }
        if lines.preferred.get(lines.a + a) == Some(&true) {
            tails.truncate(index);
            pinned = index + 1;
        }
        let previous = index.checked_sub(1).map(|slot| tails[slot]);
        let slot = chain.len();
        chain.push((a, b, previous));
        if index == tails.len() {
            tails.push(slot);
        } else {
            tails[index] = slot;
        }
    }
    let mut anchors = Vec::new();
    let mut slot = tails.last().copied();
    while let Some(index) = slot {
        let (a, b, previous) = chain[index];
        anchors.push((a, b, 1));
        slot = previous;
    }
    anchors.reverse();
    anchors
}

/// The old lines of one range, listed by key. The tables cover the whole
/// pair of files. Absolute positions let a suffix reuse occurrence
/// chains by retiring just the prefix consumed by the previous anchor.
struct HistogramIndex<'a> {
    old: &'a [u32],
    active: std::ops::Range<usize>,
    /// How often each key occurs among the old lines of the range.
    count: Vec<u32>,
    /// The first old line of each key, counted from one.
    first: Vec<u32>,
    /// For each old line, the next one with its key, counted from one.
    next: Vec<u32>,
    /// The position of the tables' first old line.
    base: usize,
}

impl<'a> HistogramIndex<'a> {
    /// `None` when a line number does not fit the tables.
    fn new(lines: Lines<'a>) -> Option<Self> {
        if lines.old.len() >= u32::MAX as usize {
            return None;
        }
        let keys = lines.old.iter().chain(lines.new).max()?;
        Some(Self {
            old: lines.old,
            active: 0..0,
            count: vec![0; *keys as usize + 1],
            first: vec![0; *keys as usize + 1],
            next: vec![0; lines.old.len()],
            base: lines.a,
        })
    }

    /// The longest common run among those whose rarest line is rarest, as
    /// `(old, new, length)` within the range. Ties keep the first run in
    /// new-file order, then in old-file order. `None` without a usable
    /// run, or when the scan runs out of `budget`.
    fn longest(&mut self, lines: Lines<'_>, budget: &mut usize) -> Option<(usize, usize, usize)> {
        let origin = lines.a - self.base;
        let end = origin + lines.old.len();
        if end == self.active.end && origin >= self.active.start {
            for pos in self.active.start..origin {
                let key = self.old[pos] as usize;
                self.first[key] = self.next[pos];
                self.count[key] -= 1;
            }
        } else {
            for &id in &self.old[self.active.clone()] {
                self.first[id as usize] = 0;
                self.count[id as usize] = 0;
            }
            // Chain from the end so each list is in old-file order.
            for pos in (origin..end).rev() {
                let key = self.old[pos] as usize;
                self.next[pos] = self.first[key];
                self.first[key] = (pos + 1) as u32;
                self.count[key] += 1;
            }
        }
        self.active = origin..end;
        self.scan(lines, origin, budget)
    }

    fn scan(
        &self,
        lines: Lines<'_>,
        origin: usize,
        budget: &mut usize,
    ) -> Option<(usize, usize, usize)> {
        let count = |id: u32| self.count[id as usize] as usize;
        // A line one past the limit is still tried: a rarer neighbour can
        // make its run usable. A run that stays there is not an anchor.
        let (mut best, mut rarity, mut length) = (None, HISTOGRAM_OCCURRENCES + 1, 0);
        // Neither side is searched again inside a region that already matched.
        let mut next = 0;
        while next < lines.new.len() {
            let b = next;
            next += 1;
            let occurrences = count(lines.new[b]);
            if occurrences == 0 || occurrences > rarity {
                continue;
            }
            let mut slot = self.first[lines.new[b] as usize] as usize;
            while slot != 0 {
                let a = slot - 1 - origin;
                *budget = budget.checked_sub(1)?;
                let mut start = 0;
                let mut end = 1;
                let mut rare = occurrences;
                while start < a.min(b) && lines.old[a - start - 1] == lines.new[b - start - 1] {
                    *budget = budget.checked_sub(1)?;
                    start += 1;
                    rare = rare.min(count(lines.old[a - start]));
                }
                while end < (lines.old.len() - a).min(lines.new.len() - b)
                    && lines.old[a + end] == lines.new[b + end]
                {
                    *budget = budget.checked_sub(1)?;
                    rare = rare.min(count(lines.old[a + end]));
                    end += 1;
                }
                next = next.max(b + end);
                if rare < rarity || start + end > length {
                    length = start + end;
                    rarity = rare;
                    best = Some((a - start, b - start, length));
                }
                // The run already covers its own repeats of this line.
                slot = self.next[origin + a] as usize;
                while slot != 0 && slot - 1 < origin + a + end {
                    slot = self.next[slot - 1] as usize;
                }
            }
        }
        best.filter(|_| rarity <= HISTOGRAM_OCCURRENCES)
    }
}

/// Every expectation below was captured from C Git 2.56.0 running
/// `git diff --no-index` on the same input, with `--no-indent-heuristic`
/// where a test passes no text. A digest covers every hunk of a seeded
/// batch, so that a change to any rule shows up.
#[cfg(test)]
mod tests {
    use super::*;
    use similar::DiffTag;

    const MYERS: DiffAlgorithm = DiffAlgorithm::Myers;
    const MINIMAL: DiffAlgorithm = DiffAlgorithm::Minimal;

    struct Lcg(u64);

    impl Lcg {
        fn next(&mut self) -> usize {
            self.0 = self
                .0
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1_442_695_040_888_963_407);
            (self.0 >> 33) as usize
        }

        fn below(&mut self, bound: usize) -> usize {
            self.next() % bound
        }
    }

    /// FNV-1a over the hunks of a batch: start and length on both sides,
    /// then an all-ones word after each pair.
    #[derive(Clone, Copy)]
    struct Digest(u64);

    impl Digest {
        fn new() -> Self {
            Self(0xcbf2_9ce4_8422_2325)
        }

        fn word(&mut self, word: u64) {
            for byte in word.to_le_bytes() {
                self.0 = (self.0 ^ u64::from(byte)).wrapping_mul(0x0100_0000_01b3);
            }
        }

        fn pair(&mut self, ops: &[DiffOp]) {
            for hunk in hunks(ops) {
                for value in hunk {
                    self.word(value as u64);
                }
            }
            self.word(u64::MAX);
        }
    }

    fn hunks(ops: &[DiffOp]) -> Vec<[usize; 4]> {
        ops.iter()
            .filter(|op| op.tag() != DiffTag::Equal)
            .map(|op| {
                let (old, new) = (op.old_range(), op.new_range());
                [old.start, old.len(), new.start, new.len()]
            })
            .collect()
    }

    /// One mark per line of each side: `-` or `+` for a changed line.
    fn marks(old_len: usize, new_len: usize, ops: &[DiffOp]) -> (String, String) {
        let (mut old, mut new) = (vec![b'.'; old_len], vec![b'.'; new_len]);
        for [a, a_len, b, b_len] in hunks(ops) {
            old[a..a + a_len].fill(b'-');
            new[b..b + b_len].fill(b'+');
        }
        let text = |marks: Vec<u8>| marks.into_iter().map(char::from).collect();
        (text(old), text(new))
    }

    fn token_marks(old: &str, new: &str, kind: DiffAlgorithm) -> (String, String) {
        let old: Vec<_> = old.split_whitespace().collect();
        let new: Vec<_> = new.split_whitespace().collect();
        marks(old.len(), new.len(), &align(&old, &new, kind))
    }

    fn with_text<T: AsRef<[u8]>>(
        old: &[T],
        new: &[T],
        kind: DiffAlgorithm,
        heuristic: bool,
    ) -> Vec<DiffOp> {
        let old: Vec<&[u8]> = old.iter().map(AsRef::as_ref).collect();
        let new: Vec<&[u8]> = new.iter().map(AsRef::as_ref).collect();
        align_text(&old, &new, kind, &[], heuristic.then_some([&old, &new]))
    }

    fn text_marks(old: &str, new: &str, heuristic: bool) -> (String, String) {
        let old: Vec<_> = old.split_inclusive('\n').collect();
        let new: Vec<_> = new.split_inclusive('\n').collect();
        marks(
            old.len(),
            new.len(),
            &with_text(&old, &new, MYERS, heuristic),
        )
    }

    /// Random tokens, then either an unrelated sequence or a few deleted,
    /// inserted, repeated and moved blocks.
    fn mixed(seed: u64, tokens: usize, max: usize) -> (Vec<usize>, Vec<usize>) {
        let mut r = Lcg(seed);
        let len = r.below(max);
        let old: Vec<_> = (0..len).map(|_| r.below(tokens)).collect();
        if r.below(3) == 0 {
            let len = r.below(max);
            return (old, (0..len).map(|_| r.below(tokens)).collect());
        }
        let mut new = old.clone();
        for _ in 0..1 + r.below(old.len() / 6 + 1) {
            let op = if new.is_empty() { 1 } else { r.below(4) };
            match op {
                0 => {
                    let at = r.below(new.len());
                    let count = 1 + r.below(4);
                    new.drain(at..(at + count).min(new.len()));
                }
                1 => {
                    let at = r.below(new.len() + 1);
                    let count = 1 + r.below(4);
                    let block: Vec<_> = (0..count).map(|_| r.below(tokens)).collect();
                    new.splice(at..at, block);
                }
                2 => {
                    let at = r.below(new.len());
                    let count = 1 + r.below(4);
                    let block = new[at..(at + count).min(new.len())].to_vec();
                    new.splice(at..at, block);
                }
                _ => {
                    let at = r.below(new.len());
                    let count = 1 + r.below(5);
                    let block: Vec<_> = new.drain(at..(at + count).min(new.len())).collect();
                    let to = r.below(new.len() + 1);
                    new.splice(to..to, block);
                }
            }
        }
        (old, new)
    }

    /// Random lines from `alphabet` with repeated or inserted blocks, so
    /// that most changes can slide.
    fn sliding(seed: u64, alphabet: &[String], max: usize) -> (Vec<String>, Vec<String>) {
        let mut r = Lcg(seed);
        let line = |r: &mut Lcg| alphabet[r.below(alphabet.len())].clone();
        let len = 8 + r.below(max);
        let old: Vec<_> = (0..len).map(|_| line(&mut r)).collect();
        let mut new = old.clone();
        for _ in 0..1 + r.below(3) {
            let at = r.below(new.len());
            let count = 1 + r.below(6);
            let block: Vec<_> = if r.below(5) != 0 {
                new[at..(at + count).min(new.len())].to_vec()
            } else {
                let count = 1 + r.below(3);
                (0..count).map(|_| line(&mut r)).collect()
            };
            new.splice(at..at, block);
        }
        if r.below(2) != 0 {
            (new, old)
        } else {
            (old, new)
        }
    }

    fn alphabet(name: &str) -> Vec<String> {
        let text = |prefixes: &[&str], bodies: &[&str], blanks: &[&str]| {
            let mut lines = Vec::new();
            for prefix in prefixes {
                for body in bodies {
                    lines.push(format!("{prefix}{body}\n"));
                }
            }
            lines.extend(blanks.iter().map(|blank| (*blank).to_owned()));
            lines
        };
        let spaces = |widths: &[usize]| {
            widths
                .iter()
                .map(|&width| " ".repeat(width))
                .collect::<Vec<_>>()
        };
        match name {
            "code" => text(
                &["", " ", "  ", "    ", "\t", "\t\t", "\t    ", "        "],
                &["x", "}"],
                &["\n", "\n", "\n", "\n", "\n", "\n", " \n", "\t\n"],
            ),
            "wide" => {
                let widths = spaces(&[
                    0, 4, 40, 100, 150, 190, 198, 199, 200, 201, 202, 210, 250, 400,
                ]);
                let widths: Vec<_> = widths.iter().map(String::as_str).collect();
                text(&widths, &["x"], &["\n"; 4])
            }
            "blanky" => text(&["", "\t", "\t\t"], &["x"], &["\n"; 30]),
            "ws" => text(
                &[
                    "",
                    " ",
                    "\t",
                    " \t",
                    "  \t",
                    "       \t",
                    "        \t",
                    "\t ",
                    "\r",
                    "\x0c",
                    "\x0b",
                    " \x0c ",
                    "\t\x0b\t",
                    " \r ",
                ],
                &["x"],
                &["\n", "\r\n", "\x0c\n", " \x0b\n", "\n", "\n"],
            ),
            _ => text(&[""], &["a", "b", "c"], &[]),
        }
    }

    fn sliding_digest(
        name: &str,
        max: usize,
        count: u64,
        kind: DiffAlgorithm,
        heuristic: bool,
    ) -> u64 {
        let alphabet = alphabet(name);
        let mut digest = Digest::new();
        for seed in 1000..1000 + count {
            let (old, new) = sliding(seed, &alphabet, max);
            digest.pair(&with_text(&old, &new, kind, heuristic));
        }
        digest.0
    }

    fn mixed_digest(tokens: usize, max: usize, count: u64, kind: DiffAlgorithm) -> u64 {
        let mut digest = Digest::new();
        for seed in 7000..7000 + count {
            let (old, new) = mixed(seed, tokens, max);
            digest.pair(&align(&old, &new, kind));
        }
        digest.0
    }

    /// Two swapped lines, `bulk` common lines, then two random sequences
    /// over `tokens` symbols that share planted runs of 21 to 40 lines.
    fn planted(seed: u64, bulk: u32, core: usize, tokens: usize) -> (Vec<u32>, Vec<u32>) {
        let mut r = Lcg(seed);
        let old: Vec<_> = (0..core).map(|_| r.below(tokens) as u32).collect();
        let mut new: Vec<_> = (0..core).map(|_| r.below(tokens) as u32).collect();
        let mut at = 0;
        loop {
            at += 60 + r.below(340);
            if at + 400 >= core {
                break;
            }
            let len = 21 + r.below(20);
            new[at..at + len].copy_from_slice(&old[at..at + len]);
        }
        let tokens = tokens as u32;
        let file = |head: [u32; 2], core: Vec<u32>| {
            head.into_iter()
                .chain(100..100 + bulk)
                .chain(core)
                .collect::<Vec<_>>()
        };
        (
            file([tokens, tokens + 1], old),
            file([tokens + 1, tokens], new),
        )
    }

    /// Random lines of three symbols. The new side deletes or inserts one
    /// to three lines at 600 places.
    fn scattered_digest(seed: u64) -> u64 {
        let mut r = Lcg(seed);
        let old: Vec<_> = (0..35_000).map(|_| r.below(3) as u32).collect();
        let mut new = old.clone();
        for _ in 0..600 {
            let at = r.below(new.len());
            let count = 1 + r.below(3);
            if r.below(2) != 0 {
                new.drain(at..(at + count).min(new.len()));
            } else {
                let block: Vec<_> = (0..count).map(|_| r.below(3) as u32).collect();
                new.splice(at..at, block);
            }
        }
        let mut digest = Digest::new();
        digest.pair(&align(&old, &new, MYERS));
        digest.0
    }

    fn planted_digest(seed: u64, bulk: u32, core: usize, kind: DiffAlgorithm) -> u64 {
        let (old, new) = planted(seed, bulk, core, 3);
        let mut digest = Digest::new();
        digest.pair(&align(&old, &new, kind));
        digest.0
    }

    #[test]
    fn bounded_stat_counts_match_full_myers() {
        let mut old = b"unchanged line\n".repeat(5000);
        old.extend_from_slice(b"last");
        let count_align = |a: &[u8], b: &[u8]| {
            let old_lines: Vec<_> = a.split_inclusive(|&c| c == b'\n').collect();
            let new_lines: Vec<_> = b.split_inclusive(|&c| c == b'\n').collect();
            let mut ins = 0;
            let mut del = 0;
            for op in align(&old_lines, &new_lines, MYERS) {
                if !matches!(op, DiffOp::Equal { .. }) {
                    ins += op.new_range().len();
                    del += op.old_range().len();
                }
            }
            (ins, del)
        };
        for suffix in [b"".as_slice(), b"last\n", b"replacement\nlast", b"last"] {
            let mut new = b"unchanged line\n".repeat(4998);
            new.extend_from_slice(suffix);
            for (a, b) in [(&old, &new), (&new, &old)] {
                assert_eq!(quick_counts(a, b), Some(count_align(a, b)));
            }
        }
        assert_eq!(
            quick_counts(&old, b"short"),
            Some(count_align(&old, b"short"))
        );
        // Bare CR is not a line separator in Git.
        assert_eq!(quick_counts(b"", b"a\rb"), Some((1, 0)));
        assert_eq!(quick_counts(b"a\nb", b""), Some((0, 2)));
        assert_eq!(quick_counts(b"a\r\nb\n", b"a\nb"), Some((2, 2)));
    }

    #[test]
    fn seeded_alignment_consumes_both_sides_and_reconstructs_new_lines() {
        let policies = [
            DiffAlgorithm::Myers,
            DiffAlgorithm::Minimal,
            DiffAlgorithm::Patience,
            DiffAlgorithm::Histogram,
        ];
        let mut seed = 0x443_u64;
        let mut token = || {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed as usize % 7
        };
        for count in 0..128 {
            let old: Vec<_> = (0..count).map(|_| token()).collect();
            let new: Vec<_> = (0..count / 2 + 5).map(|_| token()).collect();
            for policy in policies {
                let mut reconstructed = Vec::new();
                let mut end = (0, 0);
                for op in align(&old, &new, policy) {
                    let (tag, a, b) = op.as_tag_tuple();
                    assert_eq!((a.start, b.start), end, "{policy:?} seed run {count}");
                    end = (a.end, b.end);
                    if tag == DiffTag::Equal {
                        assert_eq!(old[a.clone()], new[b]);
                        reconstructed.extend_from_slice(&old[a]);
                    } else {
                        reconstructed.extend_from_slice(&new[b]);
                    }
                }
                assert_eq!(end, (old.len(), new.len()), "{policy:?} seed run {count}");
                assert_eq!(reconstructed, new);
            }
        }
    }

    #[test]
    fn repeated_line_anchor_scan_is_bounded_at_four_times_input() {
        for policy in [DiffAlgorithm::Patience, DiffAlgorithm::Histogram] {
            let mut smallest = 0;
            for count in [4096, 8192, 16384] {
                let old: Vec<u32> = (0..count).map(|index| index % 3).collect();
                let new: Vec<u32> = (0..count).map(|index| index % 5 + 3).collect();
                let bound = 32 * (old.len() + new.len());
                let mut remaining = bound;
                let mut ops = Vec::new();
                align_range(
                    Lines {
                        preferred: &[],
                        old: &old,
                        new: &new,
                        a: 0,
                        b: 0,
                    },
                    policy,
                    [false; 2],
                    0,
                    &mut remaining,
                    &mut ops,
                );
                let work = bound - remaining;
                let count = count as usize;
                assert!(
                    work >= 2 * count && work < 8 * count,
                    "{policy:?}/{count}: {work}"
                );
                if smallest == 0 {
                    smallest = work;
                }
                assert!(work <= 4 * smallest, "{policy:?}/{count}: {work}");
            }
        }
    }

    /// Unrelated sequences over three symbols are the costly case. The
    /// cost limit keeps the search linear in the input.
    #[test]
    fn repeated_line_search_grows_linearly() {
        let mut previous = 0;
        for count in [4096_usize, 8192, 16384] {
            let mut r = Lcg(count as u64);
            let old: Vec<_> = (0..count).map(|_| r.below(3) as u32).collect();
            let new: Vec<_> = (0..count).map(|_| r.below(3) as u32).collect();
            let mut changed = Changed::new(count, count);
            let work = search(
                &old,
                &new,
                Some(&mut [[0; 2]; 3]),
                None,
                &mut changed.old,
                &mut changed.new,
            );
            assert!(work < 512 * count, "{count}: {work}");
            assert!(previous == 0 || work < 3 * previous, "{count}: {work}");
            previous = work;
        }
    }

    #[test]
    fn search_order_and_ties_match_git() {
        for (old, new, expected) in [
            ("a b c a b b a", "c b a b a c", ("--.-...", "..+..+")),
            ("a b a c a d", "a c a b a d", (".--...", "...++.")),
            ("b c b a", "b a a", (".--.", ".+.")),
            ("b c a a c", "b b c", (".---.", ".+.")),
        ] {
            for kind in [MYERS, MINIMAL] {
                let (a, b) = token_marks(old, new, kind);
                assert_eq!((a.as_str(), b.as_str()), expected, "{old} / {new}");
            }
        }
        for (tokens, max, count, expected, minimal) in [
            (2, 60, 300, 0x758d_a12a_5deb_e978, 0x758d_a12a_5deb_e978_u64),
            (3, 30, 300, 0x66a8_1ad0_48a9_2846, 0x66a8_1ad0_48a9_2846),
            (6, 60, 300, 0x4c71_2743_fd91_11ab, 0x4c71_2743_fd91_11ab),
            (20, 60, 300, 0x97c2_2cbc_0eac_bf22, 0x97c2_2cbc_0eac_bf22),
            (50, 400, 60, 0x3b87_e1c2_563d_1e34, 0x6f4d_2cd2_63be_1f7d),
        ] {
            assert_eq!(
                mixed_digest(tokens, max, count, MYERS),
                expected,
                "{tokens}"
            );
            assert_eq!(
                mixed_digest(tokens, max, count, MINIMAL),
                minimal,
                "{tokens}"
            );
        }
    }

    /// A change slides as late as it can, joins a change it reaches, and
    /// stops beside a change of the other file.
    #[test]
    fn changes_slide_like_git() {
        for (old, new, expected) in [
            ("a b", "a b b", ("..", "..+")),
            ("x a b a b y", "x a b a b a b y", ("......", ".....++.")),
            ("x a a a y", "x a y", ("..--.", "...")),
            ("a b a b a", "a a", (".---.", "..")),
            ("a b c b a", "a b a", ("..--.", "...")),
            ("a c b", "b b", ("--.", "+.")),
            ("b b b", "b a c b", (".-.", ".++.")),
            ("a a c c", "a a a a c", ("..-.", "..++.")),
        ] {
            let (a, b) = token_marks(old, new, MYERS);
            assert_eq!((a.as_str(), b.as_str()), expected, "{old} / {new}");
        }
    }

    /// `X` is in the other file `copies` times and sits among lines that
    /// are not there at all. Git matches it only while it is rare for the
    /// size of its own file.
    fn frequent_line_is_dropped(pad: u32, copies: usize, after: u32, kind: DiffAlgorithm) -> bool {
        const X: u32 = 0;
        let pad = 100..100 + pad;
        let old: Vec<u32> = pad
            .clone()
            .chain([1, 2, 3, 4, X])
            .chain(10..10 + after)
            .chain([5])
            .collect();
        let new: Vec<u32> = pad
            .chain(std::iter::repeat_n(X, copies))
            .chain([6, 5])
            .collect();
        let at = old.len() - 2 - after as usize;
        let ops = align(&old, &new, kind);
        hunks(&ops)
            .iter()
            .any(|&[start, len, ..]| (start..start + len).contains(&at))
    }

    #[test]
    fn frequent_lines_between_unmatched_lines_are_not_matched() {
        // 63 and 64 lines: the threshold doubles when the size quadruples.
        for (pad, copies, dropped) in [
            (0, 3, false),
            (0, 4, true),
            (54, 8, true),
            (55, 8, false),
            (55, 15, false),
            (55, 16, true),
            (246, 16, true),
            (247, 16, false),
            (247, 32, true),
        ] {
            assert_eq!(
                frequent_line_is_dropped(pad, copies, 3, MYERS),
                dropped,
                "{pad} {copies}"
            );
            assert!(!frequent_line_is_dropped(pad, copies, 3, MINIMAL));
        }
        // Seven unmatched neighbours are needed, on both sides together.
        assert!(!frequent_line_is_dropped(54, 8, 2, MYERS));
        let (old, new) = token_marks("s u1 u2 u3 u4 u5 u6 u7 X e", "s X X X X v e", MYERS);
        assert_eq!((old.as_str(), new.as_str()), (".-------..", "..++++."));
        let (old, new) = token_marks("s u1 u2 u3 u4 X u5 u6 u7 e", "s X X X X v e", MYERS);
        assert_eq!((old.as_str(), new.as_str()), (".--------.", ".+++++."));
        let (old, new) = token_marks("s u1 u2 u3 u4 X u5 u6 u7 e", "s X X X X v e", MINIMAL);
        assert_eq!((old.as_str(), new.as_str()), (".----.---.", "..++++."));
    }

    #[test]
    fn frequent_line_threshold_stops_at_1024() {
        for (lines, copies, dropped) in [
            (262_144, 1023, false),
            (262_144, 1024, true),
            (1_048_576, 1023, false),
            (1_048_576, 1024, true),
        ] {
            assert_eq!(
                frequent_line_is_dropped(lines - 9, copies, 3, MYERS),
                dropped,
                "{lines} {copies}"
            );
        }
    }

    /// Other frequent lines beside `X` raise the number of unmatched
    /// neighbours it needs by three each. Only 100 lines on each side
    /// count.
    #[test]
    fn frequent_line_neighbours_are_counted_within_100_lines() {
        for (before, after, expected) in [
            (99, 3, vec![[1, 99, 1, 0], [101, 0, 2, 47], [133, 3, 81, 0]]),
            (
                100,
                2,
                vec![[1, 100, 1, 0], [102, 0, 2, 47], [134, 2, 81, 0]],
            ),
            (100, 3, vec![[1, 101, 1, 48], [134, 3, 81, 0]]),
            (
                101,
                2,
                vec![[1, 101, 1, 0], [103, 0, 2, 47], [135, 2, 81, 0]],
            ),
            (101, 3, vec![[1, 102, 1, 48], [135, 3, 81, 0]]),
        ] {
            const X: u32 = 0;
            const Y: u32 = 1;
            let old: Vec<u32> = [2]
                .into_iter()
                .chain(1000..1000 + before)
                .chain([X])
                .chain(std::iter::repeat_n(Y, 32))
                .chain(2000..2000 + after)
                .chain([3])
                .collect();
            let new: Vec<u32> = [2]
                .into_iter()
                .chain(std::iter::repeat_n(X, 40))
                .chain(std::iter::repeat_n(Y, 40))
                .chain([3])
                .collect();
            assert_eq!(
                hunks(&align(&old, &new, MYERS)),
                expected,
                "{before} {after}"
            );
        }
    }

    #[test]
    fn expensive_search_stops_at_the_cost_limit() {
        // 2404 lines: the limit is 256.
        assert_eq!(planted_digest(14, 0, 1200, MYERS), 0xb0fc_abcf_9602_81aa);
        assert_eq!(planted_digest(14, 0, 1200, MINIMAL), 0x76d3_d5ef_2234_a584);
        // 65532 lines keep that limit. 65534 lines raise it to 512, and a
        // search costlier than 256 may then stop at a long run of equal
        // lines.
        assert_eq!(
            planted_digest(11, 31564, 1200, MYERS),
            0xbd38_69a2_63b1_8365
        );
        assert_eq!(
            planted_digest(11, 31565, 1200, MYERS),
            0x15fe_af69_e2d9_a545
        );
        assert_eq!(
            planted_digest(11, 31565, 1200, MINIMAL),
            0xa5c6_a56c_860a_4062
        );
        // The step is at 65533 lines that take part in the search.
        let (old, mut new) = planted(12, 31564, 1200, 3);
        let digest = |new: &[u32]| {
            let mut digest = Digest::new();
            digest.pair(&align(&old, new, MYERS));
            digest.0
        };
        assert_eq!(digest(&new), 0xf5e8_6332_c726_63a8);
        new.push(0);
        assert_eq!(digest(&new), 0xaacc_99ed_2388_53d7);
    }

    /// 66004 lines of three symbols with planted runs. Past 256 edits the
    /// search stops at a diagonal that has just crossed more than 20 equal
    /// lines and is more than four times its cost ahead.
    #[test]
    fn costly_search_stops_early_at_a_long_run() {
        assert_eq!(planted_digest(300, 0, 33_000, MYERS), 0xd08a_d582_c5a1_3d59);
        assert_eq!(planted_digest(304, 0, 33_000, MYERS), 0x4905_4271_ef00_867c);
        assert_eq!(planted_digest(418, 0, 33_000, MYERS), 0x29d3_f43c_8c9d_e5a5);
        // About 70000 lines with scattered small edits: the early stop
        // starts right after 256 edits.
        assert_eq!(scattered_digest(1), 0xf9cf_37db_ce17_f9c4);
        assert_eq!(scattered_digest(6), 0x59a7_4ff3_fac6_35a3);
    }

    /// 263004 lines raise the limit to 1024. The part before an early
    /// stop is then costly enough to stop early itself, and must not.
    #[test]
    fn the_explored_side_of_an_early_stop_is_searched_exactly() {
        assert_eq!(
            planted_digest(25, 128_500, 3000, MYERS),
            0x544d_ba19_cd0a_e430
        );
        assert_eq!(
            planted_digest(25, 128_500, 3000, MINIMAL),
            0x3414_bdd6_39a7_b011
        );
        assert_eq!(
            planted_digest(202, 128_500, 3000, MYERS),
            0x78a1_4aed_3cf9_bd29
        );
        assert_eq!(
            planted_digest(213, 128_500, 3000, MYERS),
            0xb386_6e39_2591_3984
        );
        assert_eq!(
            planted_digest(215, 128_500, 3000, MYERS),
            0x5e7e_bd5d_d9d8_8027
        );
    }

    #[test]
    fn minimal_search_falls_back_to_the_limits_when_out_of_steps() {
        let (old, new) = planted(14, 0, 1200, 3);
        let digest = |steps| {
            let mut changed = Changed::new(old.len(), new.len());
            search(&old, &new, None, steps, &mut changed.old, &mut changed.new);
            let mut ops = Vec::new();
            changed.push_ops(0, 0, &mut ops);
            hunks(&ops)
        };
        assert_eq!(digest(Some(0)), digest(None));
        assert_ne!(digest(Some(MINIMAL_STEPS)), digest(None));
    }

    #[test]
    fn sliding_changes_are_placed_by_indentation() {
        for (old, new, expected, latest) in [
            (
                "/*\n * b\n */\nx\n",
                "/*\n * a\n */\n/*\n * b\n */\nx\n",
                "+++....",
                ".+++...",
            ),
            (
                "static int\nf(void)\n{\n\treturn 1;\n}\n",
                "static int\ng(void)\n{\n\treturn 2;\n}\n\nstatic int\nf(void)\n{\n\treturn 1;\n}\n",
                "++++++.....",
                ".++++++....",
            ),
            ("\tx;\n}\n", "\tx;\n}\n\tx;\n}\n", ".++.", "..++"),
            (
                "\tx;\r\n}\r\n",
                "\tx;\r\n}\r\n\tx;\r\n}\r\n",
                ".++.",
                "..++",
            ),
            ("\ta\nb\n", "\ta\nb\n\ta\nb\n", ".++.", "..++"),
            (
                "items = [\n    1,\n    2,\n]\n",
                "items = [\n    1,\n    1,\n    2,\n]\n",
                ".+...",
                "..+..",
            ),
            (
                "  def a\n    one\n  end\n\n  def c\n    one\n  end\n",
                "  def a\n    one\n  end\n\n  def b\n    one\n  end\n\n  def c\n    one\n  end\n",
                "....++++...",
                "....++++...",
            ),
            ("one\n\ntwo\n", "one\n\none\n\ntwo\n", "..++.", "..++."),
        ] {
            let same = ".".repeat(old.lines().count());
            assert_eq!(text_marks(old, new, true), (same.clone(), expected.into()));
            assert_eq!(text_marks(old, new, false), (same.clone(), latest.into()));
            // A deletion is placed like the matching insertion.
            let deleted = |marks: &str| marks.replace('+', "-");
            assert_eq!(
                text_marks(new, old, true),
                (deleted(expected), same.clone())
            );
            assert_eq!(text_marks(new, old, false), (deleted(latest), same));
        }
    }

    /// One slider for each weight of the heuristic. Git's choice changes
    /// when that weight moves by one.
    #[test]
    fn each_indent_weight_decides_a_slider() {
        for (old, new, expected) in [
            // Start of file.
            (
                "\tx\n x\n\n\tx\n\n",
                "\tx\n x\n\tx\n x\n\n\tx\n x\n\n\tx\n\n",
                vec![[0, 0, 0, 5]],
            ),
            (
                " x\n  x\nx\n\t\t\tx\n\n\t\t\tx\n",
                " x\n  x\nx\n\t\t\tx\n\n x\n  x\nx\n\t\t\tx\n\n\t\t\tx\n",
                vec![[5, 0, 5, 5]],
            ),
            // End of file, and a shallower line.
            (
                "  x\ny\n\n\t\tx\n  x\ny\n\n\t\tx\n",
                "  x\ny\n\n\t\tx\n",
                vec![[4, 4, 4, 0]],
            ),
            (
                "    x\n\n\t\t\tx\nx\n\n\t\t\tx\n\tx\n\t\t\tx\n\ny\n x\n",
                "    x\n\n\t\t\tx\nx\n\nx\n\n\t\t\tx\n\tx\n\nx\n\n\t\t\tx\n\tx\n\t\t\tx\n\ny\n x\n",
                vec![[5, 0, 5, 7]],
            ),
            // Blank lines, total indentation and a deeper line.
            ("x\n\n\tx\n", "x\n\n\tx\nx\n\n\tx\n", vec![[2, 0, 2, 3]]),
            (
                "\n\t\tx\n\n\t\tx\n    x\n\t\tx\n x\n",
                "\n\t\tx\n    x\n\t\tx\n x\n",
                vec![[2, 2, 2, 0]],
            ),
            (
                "x\n\n\n\t\t\tx\n",
                "x\n\n\n\t\t\tx\n\n\n\t\t\tx\n",
                vec![[4, 0, 4, 3]],
            ),
            (
                "    x\ny\n    x\n\n\t\t\tx\n    x\n\n\t\t\tx\n",
                "    x\ny\n    x\n\n\t\t\tx\n",
                vec![[4, 3, 4, 0]],
            ),
            (
                "x\n\n  x\n\n\ny\n\n\n\n    x\n x\ny\n",
                "x\n\n  x\n\n\ny\n\n\n\n    x\n x\n\n\n\n    x\n x\ny\n x\ny\n",
                vec![[10, 0, 10, 7]],
            ),
            // A shallower line beside blank lines, before a deeper one or not.
            (
                "  x\n\ny\n  x\n\n  x\n\ny\n  x\n\n\n",
                "  x\n\ny\n  x\n\n\n",
                vec![[2, 5, 2, 0]],
            ),
            (
                "y\n\t\tx\n\n\tx\n\t\t\tx\n\n\t\tx\n\n\t\tx\n\n\tx\n\t\t\tx\n\ny\nx\n\tx\nx\n",
                "y\n\t\tx\n\n\tx\n\t\t\tx\n\ny\nx\n\tx\nx\n",
                vec![[6, 7, 6, 0]],
            ),
            (
                "  x\n  x\nx\n\t\tx\n\n  x\nx\n\t\tx\n\n\n\t\tx\n",
                "  x\n  x\nx\n\t\tx\n\n\n\t\tx\n",
                vec![[1, 4, 1, 0]],
            ),
            (
                "\tx\n  x\n\t\tx\n\n\t\tx\n\n\t\t\tx\n x\n\tx\n",
                "\tx\n  x\n\t\tx\n\n\tx\n  x\n\t\tx\n\n\t\tx\n\n\t\t\tx\n x\n\t\t\tx\n x\n\tx\n",
                vec![[4, 0, 4, 4], [8, 0, 12, 2]],
            ),
        ] {
            let old: Vec<_> = old.split_inclusive('\n').collect();
            let new: Vec<_> = new.split_inclusive('\n').collect();
            assert_eq!(
                hunks(&with_text(&old, &new, MYERS, true)),
                expected,
                "{old:?}"
            );
        }
    }

    #[test]
    fn indent_heuristic_matches_git_on_seeded_sliders() {
        for (name, max, count, expected, latest) in [
            (
                "code",
                40,
                300,
                0xfc1f_7e19_0471_5156,
                0x9ab9_97ea_2f44_9fa8_u64,
            ),
            // Indentation is capped at 200 columns.
            (
                "wide",
                40,
                200,
                0x38f1_d048_5173_e15d,
                0x9bec_3619_d66d_a95b,
            ),
            // Only 20 blank lines count on each side of a cut.
            (
                "blanky",
                150,
                200,
                0x63ce_61bc_be02_f1d5,
                0xff0d_450d_b297_bc63,
            ),
            // Tabs, carriage returns, form feeds and vertical tabs.
            ("ws", 40, 200, 0x0057_dab7_2a42_2814, 0xfc38_daf4_ddca_1daa),
            ("abc", 30, 300, 0x2021_6bf8_3a6f_1aa5, 0x2021_6bf8_3a6f_1aa5),
        ] {
            assert_eq!(
                sliding_digest(name, max, count, MYERS, true),
                expected,
                "{name}"
            );
            assert_eq!(
                sliding_digest(name, max, count, MINIMAL, true),
                expected,
                "{name}"
            );
            assert_eq!(
                sliding_digest(name, max, count, MYERS, false),
                latest,
                "{name}"
            );
        }
    }

    /// A block of 110 lines is repeated. Its only unindented line follows
    /// a blank one, which is the best place to cut, and it is found only
    /// within 100 lines of the latest position.
    #[test]
    fn indent_heuristic_looks_back_100_lines() {
        for (head, expected) in [
            (9, [331, 0, 331, 110]),
            (10, [231, 0, 231, 110]),
            (11, [232, 0, 232, 110]),
            (60, [281, 0, 281, 110]),
        ] {
            let mut block: Vec<_> = (0..110).map(|index| format!("\tp{index}\n")).collect();
            block[head - 1] = "\n".into();
            block[head] = "head\n".into();
            let file = |copies: usize| {
                let mut lines = vec!["top\n".to_owned()];
                for _ in 0..copies {
                    lines.extend(block.iter().cloned());
                }
                lines.push("end\n".into());
                lines
            };
            let ops = with_text(&file(3), &file(4), MYERS, true);
            assert_eq!(hunks(&ops), [expected], "{head}");
        }
    }

    /// `git diff -U0` reports the added line of `count + 1` equal lines
    /// right after the lines this leaves in front.
    #[test]
    fn common_tail_is_dropped_in_blocks_of_1024_bytes() {
        let line = "line of text\n";
        for (count, tail) in [(78, 0), (79, 78), (150, 78), (300, 236)] {
            let (old, new) = (line.repeat(count), line.repeat(count + 1));
            assert_eq!(common_tail_lines(old.as_bytes(), new.as_bytes()), tail);
            assert_eq!(common_tail_lines(new.as_bytes(), old.as_bytes()), tail);
        }
        let (old, new) = (line.repeat(300) + "x\n", line.repeat(301) + "y\n");
        assert_eq!(common_tail_lines(old.as_bytes(), new.as_bytes()), 0);
        // 1023 bytes are not a block. 1024 bytes are one.
        let line = "0123456789\n";
        for (count, tail) in [(93, 0), (94, 93), (186, 93), (187, 186)] {
            let (old, new) = (line.repeat(count), line.repeat(count + 1));
            assert_eq!(common_tail_lines(old.as_bytes(), new.as_bytes()), tail);
        }
        let line = "fifteen chars..\n";
        let (old, new) = (line.repeat(64), line.repeat(65));
        assert_eq!(common_tail_lines(old.as_bytes(), new.as_bytes()), 63);
        assert_eq!(common_tail_lines(b"", b""), 0);
    }
}
