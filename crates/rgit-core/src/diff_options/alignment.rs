use std::{collections::HashMap, hash::Hash};

use similar::{Algorithm, DiffOp, capture_diff_slices};

use super::DiffAlgorithm;

const EXACT_CELLS: usize = 1_000_000;
const MINIMAL_CELLS: usize = 4 * EXACT_CELLS;
const MAX_DEPTH: usize = 24;
const QUICK_DISTANCE: usize = 32;
const HISTOGRAM_OCCURRENCES: usize = 64;

pub(crate) fn align<T: Eq + Hash>(old: &[T], new: &[T], kind: DiffAlgorithm) -> Vec<DiffOp> {
    align_with_anchors(old, new, kind, &[])
}

pub(super) fn align_with_anchors<T: Eq + Hash>(
    old: &[T],
    new: &[T],
    kind: DiffAlgorithm,
    preferred: &[bool],
) -> Vec<DiffOp> {
    let mut intern = HashMap::with_capacity(old.len().max(new.len()).min(65536));
    let mut next = 0;
    let [old, new] = [old, new].map(|lines| {
        lines
            .iter()
            .map(|line| {
                *intern.entry(line).or_insert_with(|| {
                    let key = next;
                    next += 1;
                    key
                })
            })
            .collect::<Vec<_>>()
    });
    let mut ops = Vec::new();
    let mut scan_budget = (old.len() + new.len()).saturating_mul(32);
    align_range(
        Lines {
            preferred,
            old: &old,
            new: &new,
            a: 0,
            b: 0,
        },
        kind,
        0,
        &mut scan_budget,
        &mut ops,
    );
    let mut joined: Vec<DiffOp> = Vec::new();
    for op in ops {
        if let DiffOp::Equal { len, .. } = op
            && let Some(DiffOp::Equal { len: previous, .. }) = joined.last_mut()
        {
            *previous += len;
        } else {
            joined.push(op);
        }
    }
    joined
}

#[derive(Clone, Copy)]
struct Lines<'a> {
    preferred: &'a [bool],
    old: &'a [usize],
    new: &'a [usize],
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
        match (self.old.len(), self.new.len()) {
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

fn align_range(
    lines: Lines<'_>,
    kind: DiffAlgorithm,
    depth: usize,
    budget: &mut usize,
    ops: &mut Vec<DiffOp>,
) {
    if lines.old.is_empty() || lines.new.is_empty() {
        ops.extend(lines.replacement());
        return;
    }
    let exact_limit = if kind == DiffAlgorithm::Minimal {
        MINIMAL_CELLS
    } else {
        EXACT_CELLS
    };
    let exact = lines.old.len().saturating_mul(lines.new.len()) <= exact_limit;
    if matches!(kind, DiffAlgorithm::Myers | DiffAlgorithm::Minimal)
        && (exact || small_edit_distance(lines.old, lines.new, budget).is_some())
    {
        myers(lines, ops);
        return;
    }
    let work = lines.old.len() + lines.new.len();
    if depth == MAX_DEPTH || work > *budget {
        if exact {
            myers(lines, ops);
        } else {
            ops.extend(lines.replacement());
        }
        return;
    }
    *budget -= work;
    let equal = |pair: (&usize, &usize)| pair.0 == pair.1;
    let prefix = lines
        .old
        .iter()
        .zip(lines.new)
        .take_while(|&(a, b)| equal((a, b)))
        .count();
    if prefix != 0 {
        ops.push(lines.equal(prefix));
    }
    let lines = lines.tail(prefix, prefix);
    let suffix = lines
        .old
        .iter()
        .rev()
        .zip(lines.new.iter().rev())
        .take_while(|&(a, b)| equal((a, b)))
        .count();
    let center = lines.sub(0, 0, lines.old.len() - suffix, lines.new.len() - suffix);
    if center.old.is_empty() || center.new.is_empty() {
        ops.extend(center.replacement());
    } else {
        let anchors = if kind == DiffAlgorithm::Histogram {
            histogram(center, budget).into_iter().collect()
        } else {
            patience(center)
        };
        if anchors.is_empty() {
            if exact {
                myers(center, ops);
            } else {
                ops.extend(center.replacement());
            }
        } else {
            let (mut a, mut b) = (0, 0);
            for (x, y, length) in anchors {
                align_range(center.sub(a, b, x, y), kind, depth + 1, budget, ops);
                ops.push(center.tail(x, y).equal(length));
                (a, b) = (x + length, y + length);
            }
            align_range(center.tail(a, b), kind, depth + 1, budget, ops);
        }
    }
    if suffix != 0 {
        ops.push(lines.tail(center.old.len(), center.new.len()).equal(suffix));
    }
}

/// The farthest matching diagonal at each distance gives a cheap exact
/// fast path for large files containing only a handful of edits.
fn small_edit_distance<T: Eq>(before: &[T], after: &[T], budget: &mut usize) -> Option<usize> {
    if before.len().abs_diff(after.len()) > QUICK_DISTANCE {
        return None;
    }
    let (old_end, new_end) = (before.len() as isize, after.len() as isize);
    let mut frontier = [0; 2 * QUICK_DISTANCE + 3];
    let center = QUICK_DISTANCE + 1;
    for distance in 0..=QUICK_DISTANCE {
        let low = center - distance;
        let high = center + distance;
        for index in (low..=high).step_by(2) {
            *budget = budget.checked_sub(1)?;
            let mut old =
                if index == low || (index != high && frontier[index - 1] < frontier[index + 1]) {
                    frontier[index + 1]
                } else {
                    frontier[index - 1] + 1
                };
            let mut new = old - (index as isize - center as isize);
            while (0..old_end).contains(&old)
                && (0..new_end).contains(&new)
                && before[old as usize] == after[new as usize]
            {
                *budget = budget.checked_sub(1)?;
                old += 1;
                new += 1;
            }
            if old == old_end && new == new_end {
                return Some(distance);
            }
            frontier[index] = old;
        }
    }
    None
}

/// For a plain Myers diffstat only the shortest edit distance matters.
/// Use the same bounded frontier as the full alignment. Large, similar
/// blobs need no line interning, edit script or hunk grouping.
pub(crate) fn quick_counts(before: &[u8], after: &[u8]) -> Option<(usize, usize)> {
    // The history renderer also splits on bare CR. Let each caller use
    // its own tokenizer when the two line conventions could differ.
    if before.contains(&b'\r') || after.contains(&b'\r') {
        return None;
    }
    let lines = |bytes: &[u8]| bytes.split_inclusive(|&b| b == b'\n').count();
    if before.is_empty() || after.is_empty() {
        return Some((lines(after), lines(before)));
    }
    if before.len().max(after.len()) < 64 * 1024 {
        return None;
    }
    let [old, new] =
        [before, after].map(|bytes| bytes.split_inclusive(|&b| b == b'\n').collect::<Vec<_>>());
    let mut budget = (old.len() + new.len()).saturating_mul(32);
    let distance = small_edit_distance(&old, &new, &mut budget)?;
    let common = (old.len() + new.len() - distance) / 2;
    Some((new.len() - common, old.len() - common))
}

fn myers(lines: Lines<'_>, ops: &mut Vec<DiffOp>) {
    ops.extend(
        capture_diff_slices(Algorithm::Myers, lines.old, lines.new)
            .into_iter()
            .map(|op| {
                let (tag, old, new) = op.as_tag_tuple();
                let (old_index, new_index) = (lines.a + old.start, lines.b + new.start);
                match tag {
                    similar::DiffTag::Equal => DiffOp::Equal {
                        old_index,
                        new_index,
                        len: old.len(),
                    },
                    similar::DiffTag::Insert => DiffOp::Insert {
                        old_index,
                        new_index,
                        new_len: new.len(),
                    },
                    similar::DiffTag::Delete => DiffOp::Delete {
                        old_index,
                        old_len: old.len(),
                        new_index,
                    },
                    similar::DiffTag::Replace => DiffOp::Replace {
                        old_index,
                        old_len: old.len(),
                        new_index,
                        new_len: new.len(),
                    },
                }
            }),
    );
}

fn unique_positions(lines: &[usize]) -> HashMap<usize, Option<usize>> {
    let mut positions = HashMap::new();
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

fn histogram(lines: Lines<'_>, budget: &mut usize) -> Option<(usize, usize, usize)> {
    let mut positions: HashMap<_, (usize, Vec<usize>)> = HashMap::new();
    for (a, &id) in lines.old.iter().enumerate() {
        let (count, indices) = positions.entry(id).or_default();
        *count += 1;
        if *count <= HISTOGRAM_OCCURRENCES {
            indices.push(a);
        }
    }
    let (mut best, mut rarity, mut length) = (None, HISTOGRAM_OCCURRENCES, 0);
    for (b, id) in lines.new.iter().enumerate() {
        let Some((count, indices)) = positions.get(id).filter(|(count, _)| *count <= rarity) else {
            continue;
        };
        for &a in indices {
            *budget = budget.checked_sub(1)?;
            let mut start = 0;
            let mut end = 1;
            let mut rare = *count;
            while start < a.min(b) && lines.old[a - start - 1] == lines.new[b - start - 1] {
                *budget = budget.checked_sub(1)?;
                start += 1;
                rare = rare.min(positions[&lines.old[a - start]].0);
            }
            while end < (lines.old.len() - a).min(lines.new.len() - b)
                && lines.old[a + end] == lines.new[b + end]
            {
                *budget = budget.checked_sub(1)?;
                rare = rare.min(positions[&lines.old[a + end]].0);
                end += 1;
            }
            if rare < rarity || start + end > length {
                length = start + end;
                rarity = rare;
                best = Some((a - start, b - start, length));
            }
        }
    }
    best
}

// Move a pure insertion/deletion through identical context. Prefer a split
// after a blank line and before a less indented line, breaking ties downward.
pub(super) fn shift_blocks(ops: &mut Vec<DiffOp>, old: &[&[u8]], new: &[&[u8]], heuristic: bool) {
    // Zero-length context lets the same slider reach the first and last
    // boundary of a file. Prefer joining adjacent runs over splitting an
    // insertion or deletion around one duplicated line.
    if !matches!(ops.first(), Some(DiffOp::Equal { .. })) {
        ops.insert(
            0,
            DiffOp::Equal {
                old_index: 0,
                new_index: 0,
                len: 0,
            },
        );
    }
    if !matches!(ops.last(), Some(DiffOp::Equal { .. })) {
        ops.push(DiffOp::Equal {
            old_index: old.len(),
            new_index: new.len(),
            len: 0,
        });
    }
    for i in 1..ops.len().saturating_sub(1) {
        let same = |j: usize| {
            matches!(
                (ops.get(i), ops.get(j)),
                (Some(DiffOp::Insert { .. }), Some(DiffOp::Insert { .. }))
                    | (Some(DiffOp::Delete { .. }), Some(DiffOp::Delete { .. }))
            )
        };
        let join_before = i >= 2 && same(i - 2);
        let join_after = same(i + 2);
        let [
            DiffOp::Equal { len: before, .. },
            edit,
            DiffOp::Equal {
                old_index: x,
                new_index: y,
                len: after,
            },
        ] = &mut ops[i - 1..=i + 1]
        else {
            continue;
        };
        let (lines, start, size) = match *edit {
            DiffOp::Insert {
                new_index, new_len, ..
            } => (new, new_index, new_len),
            DiffOp::Delete {
                old_index, old_len, ..
            } => (old, old_index, old_len),
            _ => continue,
        };
        let mut first = start;
        while first > start - *before && lines[first - 1] == lines[first - 1 + size] {
            first -= 1;
        }
        let mut last = start;
        while last < start + *after && lines[last] == lines[last + size] {
            last += 1;
        }
        let score = |p: usize| -> i32 {
            if p == 0 || p == lines.len() {
                return 30;
            }
            let line = lines[p];
            if line.trim_ascii().is_empty() {
                return -10;
            }
            let indent = line
                .iter()
                .take(16)
                .take_while(|b| b.is_ascii_whitespace())
                .count() as i32;
            if lines[p - 1].trim_ascii().is_empty() {
                20 - indent
            } else {
                -indent
            }
        };
        let pos = if join_after && last == start + *after {
            last
        } else if join_before && first == start - *before {
            first
        } else if heuristic {
            (first..=last)
                .max_by_key(|&p| score(p) + score(p + size))
                .unwrap_or(start)
        } else {
            last
        };
        let delta = pos as isize - start as isize;
        *before = before.saturating_add_signed(delta);
        *after = after.saturating_add_signed(-delta);
        *x = x.saturating_add_signed(delta);
        *y = y.saturating_add_signed(delta);
        match edit {
            DiffOp::Insert {
                old_index,
                new_index,
                ..
            }
            | DiffOp::Delete {
                old_index,
                new_index,
                ..
            } => {
                *old_index = old_index.saturating_add_signed(delta);
                *new_index = new_index.saturating_add_signed(delta);
            }
            _ => unreachable!(),
        }
    }
    ops.retain(|op| !matches!(op, DiffOp::Equal { len: 0, .. }));
}

#[cfg(test)]
mod tests {
    use super::*;
    use similar::DiffTag;

    #[test]
    fn bounded_stat_counts_match_full_myers() {
        let mut old = b"unchanged line\n".repeat(5000);
        old.extend_from_slice(b"last");
        for suffix in [b"".as_slice(), b"last\n", b"replacement\nlast", b"last"] {
            let mut new = b"unchanged line\n".repeat(4998);
            new.extend_from_slice(suffix);
            for (a, b) in [(&old, &new), (&new, &old)] {
                let edits = similar::TextDiff::from_lines(a.as_slice(), b.as_slice());
                let mut counts = (0, 0);
                for change in edits.iter_all_changes() {
                    match change.tag() {
                        similar::ChangeTag::Insert => counts.0 += 1,
                        similar::ChangeTag::Delete => counts.1 += 1,
                        similar::ChangeTag::Equal => {}
                    }
                }
                assert_eq!(quick_counts(a, b), Some(counts));
            }
        }
        assert_eq!(quick_counts(&old, b"short"), None);
        assert_eq!(quick_counts(b"", b"a\rb"), None);
        assert_eq!(quick_counts(b"a\nb", b""), Some((0, 2)));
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
    fn repeated_line_alignment_scan_is_bounded_at_four_times_input() {
        for policy in [
            DiffAlgorithm::Myers,
            DiffAlgorithm::Minimal,
            DiffAlgorithm::Patience,
            DiffAlgorithm::Histogram,
        ] {
            let mut smallest = 0;
            for count in [4096, 8192, 16384] {
                let old: Vec<_> = (0..count).map(|index| index % 3).collect();
                let new: Vec<_> = (0..count).map(|index| index % 5 + 3).collect();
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
                    0,
                    &mut remaining,
                    &mut ops,
                );
                let work = bound - remaining;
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
}
