//! Git's combined diff format (`diff -c` and the dense `diff --cc`).
//!
//! Each result line carries one column per parent: `+` when the line is not
//! in that parent. Lines a parent had and the result dropped are shown before
//! the result line where they were lost, with `-` in that parent's column.
//! Identical lost lines from several parents share one row. The dense form
//! omits hunks in which the result equals one parent.

use similar::DiffOp;

use crate::diff_options::{DiffAlgorithm, line_ops};

/// One side of a combined comparison.
pub struct CombinedSide<'a> {
    pub data: &'a [u8],
}

#[derive(Clone, Default)]
struct Row<'a> {
    /// Lines lost before this result line, each with a parent bit mask.
    lost: Vec<(&'a [u8], u32)>,
    /// Bit `i` set when the result line is absent from parent `i`.
    added: u32,
}

fn lines(data: &[u8]) -> Vec<&[u8]> {
    data.split_inclusive(|&byte| byte == b'\n').collect()
}

/// Merge lost lines from one more parent into a row, sharing equal lines in
/// longest-common-subsequence order.
fn coalesce<'a>(existing: &mut Vec<(&'a [u8], u32)>, incoming: &[&'a [u8]], bit: u32) {
    if existing.is_empty() {
        existing.extend(incoming.iter().map(|line| (*line, bit)));
        return;
    }
    let (n, m) = (existing.len(), incoming.len());
    if existing
        .iter()
        .map(|&(line, _)| line)
        .eq(incoming.iter().copied())
    {
        for (_, mask) in existing {
            *mask |= bit;
        }
        return;
    }
    // Keep exact small-block tie breaks, but never allocate an unbounded
    // product of parent sizes for a whole-file deletion or rewrite.
    if (n + 1).saturating_mul(m + 1) > 1 << 20 {
        let lines: Vec<_> = existing.iter().map(|&(line, _)| line).collect();
        let mut merged = Vec::with_capacity(n + m);
        for op in line_ops(&lines, incoming, DiffAlgorithm::Myers) {
            let (tag, old, new) = op.as_tag_tuple();
            if tag == similar::DiffTag::Equal {
                merged.extend(existing[old].iter().map(|&(line, mask)| (line, mask | bit)));
            } else {
                merged.extend_from_slice(&existing[old]);
                merged.extend(incoming[new].iter().map(|&line| (line, bit)));
            }
        }
        *existing = merged;
        return;
    }
    let mut table = vec![0u32; (n + 1) * (m + 1)];
    // Match equal lines from the end so a repeated deletion shares the
    // last occurrence. On ties the earlier parent is printed first.
    for i in 1..=n {
        for j in 1..=m {
            table[i * (m + 1) + j] = if existing[i - 1].0 == incoming[j - 1] {
                table[(i - 1) * (m + 1) + j - 1] + 1
            } else {
                table[(i - 1) * (m + 1) + j].max(table[i * (m + 1) + j - 1])
            };
        }
    }
    let mut merged = Vec::with_capacity(n + m);
    let (mut i, mut j) = (n, m);
    while i > 0 || j > 0 {
        if i > 0 && j > 0 && existing[i - 1].0 == incoming[j - 1] {
            i -= 1;
            j -= 1;
            merged.push((existing[i].0, existing[i].1 | bit));
        } else if j > 0 && (i == 0 || table[i * (m + 1) + j - 1] >= table[(i - 1) * (m + 1) + j]) {
            j -= 1;
            merged.push((incoming[j], bit));
        } else {
            i -= 1;
            merged.push(existing[i]);
        }
    }
    merged.reverse();
    *existing = merged;
}

/// Render the hunks of a combined diff. Returns an empty vector when the
/// dense form leaves no interesting hunk.
pub fn combined_hunks(
    parents: &[CombinedSide<'_>],
    result: &[u8],
    dense: bool,
    context: usize,
    algorithm: DiffAlgorithm,
) -> Vec<u8> {
    combined_hunks_with_indent(parents, result, dense, context, algorithm, true)
}

fn combined_hunks_with_indent(
    parents: &[CombinedSide<'_>],
    result: &[u8],
    dense: bool,
    context: usize,
    algorithm: DiffAlgorithm,
    indent: bool,
) -> Vec<u8> {
    let count = parents.len().min(32);
    let result_lines = lines(result);
    let n = result_lines.len();
    let mut rows: Vec<Row<'_>> = vec![Row::default(); n + 1];
    let parent_lines: Vec<Vec<&[u8]>> = parents[..count]
        .iter()
        .map(|parent| lines(parent.data))
        .collect();
    for (index, old) in parent_lines.iter().enumerate() {
        let bit = 1u32 << index;
        // Align each parent as a zero-context diff. The combined renderer
        // adds display context only after collecting all parent changes.
        let tail = crate::diff_options::alignment::common_tail_lines(parents[index].data, result);
        let old = &old[..old.len() - tail];
        let new = &result_lines[..n - tail];
        for op in crate::diff_options::alignment::align_text(
            old,
            new,
            algorithm,
            &[],
            indent.then_some([old, new]),
        ) {
            match op {
                DiffOp::Equal { .. } => {}
                DiffOp::Delete {
                    old_index,
                    old_len,
                    new_index,
                } => coalesce(
                    &mut rows[new_index].lost,
                    &old[old_index..old_index + old_len],
                    bit,
                ),
                DiffOp::Insert {
                    new_index, new_len, ..
                } => {
                    for row in &mut rows[new_index..new_index + new_len] {
                        row.added |= bit;
                    }
                }
                DiffOp::Replace {
                    old_index,
                    old_len,
                    new_index,
                    new_len,
                } => {
                    coalesce(
                        &mut rows[new_index].lost,
                        &old[old_index..old_index + old_len],
                        bit,
                    );
                    for row in &mut rows[new_index..new_index + new_len] {
                        row.added |= bit;
                    }
                }
            }
        }
    }
    // Interesting events: (start, end) result ranges; lost rows are empty.
    let mut events = Vec::new();
    for (j, row) in rows.iter().enumerate() {
        if !row.lost.is_empty() {
            events.push((j, j));
        }
        if j < n && row.added != 0 {
            events.push((j, j + 1));
        }
    }
    if dense {
        // A trivial resolution takes one of two variants throughout the
        // run. Three distinct variants remain interesting even if one parent
        // matches the result (an octopus merge).
        let all = ((1u64 << count) - 1) as u32;
        let mut kept = Vec::with_capacity(events.len());
        let mut run: Vec<(usize, usize)> = Vec::new();
        let flush = |run: &mut Vec<(usize, usize)>, kept: &mut Vec<(usize, usize)>| {
            let mut first = None;
            let mut changed = |mask| mask == all || *first.get_or_insert(mask) != mask;
            let interesting = run.iter().any(|&(start, end)| {
                if start == end {
                    rows[start].lost.iter().any(|&(_, mask)| changed(mask))
                } else {
                    changed(rows[start].added)
                }
            });
            if interesting {
                kept.append(run);
            }
            run.clear();
        };
        for event in events {
            if run
                .last()
                .is_some_and(|&(_, end)| event.0 >= end.saturating_add(context.max(1)))
            {
                flush(&mut run, &mut kept);
            }
            run.push(event);
        }
        flush(&mut run, &mut kept);
        events = kept;
    }
    let mut hunks: Vec<(usize, usize, Vec<usize>)> = Vec::new();
    for (start, end) in events {
        let low = start.saturating_sub(context);
        let high = end.saturating_add(context).min(n);
        match hunks.last_mut() {
            Some((_, last_high, positions)) if low <= *last_high => {
                *last_high = (*last_high).max(high);
                positions.push(start);
            }
            _ => hunks.push((low, high, vec![start])),
        }
    }
    let mut out = Vec::new();
    let mut parent_starts = [0usize; 32];
    let mut scanned = 0;
    let mut previous_end = 0;
    for (low, high, positions) in hunks {
        let mut heading = None;
        // Walk the prefix once across all hunks. Lost lines on the boundary
        // belong to the hunk only when their change was selected.
        for &line in &result_lines[previous_end..low] {
            if line
                .first()
                .is_some_and(|c| c.is_ascii_alphabetic() || matches!(c, b'_' | b'$'))
            {
                // Combined headings use a separate 40-byte buffer. Git
                // trims the line and reserves its final byte.
                let prefix = &line[..line.len().min(40)];
                let end = prefix
                    .iter()
                    .rposition(|c| !c.is_ascii_whitespace())
                    .unwrap_or(0);
                heading = Some(&prefix[..end]);
            }
        }
        previous_end = high;
        let lost_rows = |j: usize| positions.binary_search(&j).is_ok();
        out.extend(std::iter::repeat_n(b'@', count + 1));
        for (index, before) in parent_starts.iter_mut().enumerate().take(count) {
            let bit = 1u32 << index;
            let lost = |j: usize| {
                rows[j]
                    .lost
                    .iter()
                    .filter(|(_, mask)| mask & bit != 0)
                    .count()
            };
            let lines = |j: usize| usize::from(rows[j].added & bit == 0) + lost(j);
            *before += (scanned..low).map(lines).sum::<usize>();
            let inside = (low..high).map(lines).sum::<usize>()
                + if lost_rows(high) { lost(high) } else { 0 };
            out.extend_from_slice(format!(" -{}", range(*before, inside)).as_bytes());
        }
        scanned = low;
        out.extend_from_slice(format!(" +{} ", range(low, high - low)).as_bytes());
        out.extend(std::iter::repeat_n(b'@', count + 1));
        if let Some(text) = heading.filter(|text| !text.is_empty()) {
            out.push(b' ');
            out.extend_from_slice(text);
        }
        out.push(b'\n');
        for j in low..=high {
            if lost_rows(j) {
                for (line, mask) in &rows[j].lost {
                    for index in 0..count {
                        out.push(if mask & (1 << index) != 0 { b'-' } else { b' ' });
                    }
                    push_line(&mut out, line);
                }
            }
            if j < high {
                for index in 0..count {
                    out.push(if rows[j].added & (1 << index) != 0 {
                        b'+'
                    } else {
                        b' '
                    });
                }
                push_line(&mut out, result_lines[j]);
            }
        }
    }
    out
}

/// Combined hunk ranges always carry an explicit count.
fn range(before: usize, count: usize) -> String {
    format!("{},{count}", before + 1)
}

/// Git's combined format ends an unterminated last line without the
/// "\ No newline at end of file" marker that two-way patches carry.
fn push_line(out: &mut Vec<u8>, line: &[u8]) {
    out.extend_from_slice(line);
    if !line.ends_with(b"\n") {
        out.push(b'\n');
    }
}

pub type CombinedPath = (Vec<u8>, Vec<u8>);

/// A path changed from every parent, including missing sides.
pub struct CombinedRow {
    pub parents: Vec<Option<crate::IndexEntry>>,
    pub result: Option<crate::IndexEntry>,
}

impl CombinedRow {
    pub fn path(&self) -> &[u8] {
        self.result
            .as_ref()
            .or_else(|| self.parents.iter().flatten().next())
            .map_or(&[], |entry| &entry.path)
    }

    pub fn statuses(&self) -> impl Iterator<Item = u8> + '_ {
        self.parents.iter().map(|old| match (old, &self.result) {
            (None, _) => b'A',
            (_, None) => b'D',
            (Some(old), Some(new)) if old.path != new.path => b'R',
            (Some(old), Some(new)) if old.mode & 0o170000 != new.mode & 0o170000 => b'T',
            _ => b'M',
        })
    }
}

/// After the first parent, only paths still in the intersection can
/// contribute rows. A topic branch can be thousands of unrelated changes
/// behind the first parent. Read just its directories containing candidates.
fn intersect_parent(
    walk: &mut crate::history_filter::TreeChanges,
    tree: crate::ObjectId,
    common: &mut std::collections::BTreeMap<Vec<u8>, CombinedRow>,
    renames: bool,
) -> Result<bool, crate::Error> {
    use crate::inspection::{decode_tree, tree_mode_bits};
    use std::ops::Bound::{Included, Unbounded};

    let mut found = std::collections::BTreeMap::new();
    let mut pending = vec![(Vec::new(), tree)];
    let mut entries = 0usize;
    while let Some((mut path, id)) = pending.pop() {
        let data = walk.read_tree(id)?;
        let rows = decode_tree(&data, tree.kind())?;
        entries = entries.saturating_add(rows.len());
        if entries > 16_000_000 {
            return Err(crate::Error::GraphLimit {
                resource: "history tree entries",
                limit: 16_000_000,
            });
        }
        let prefix = path.len();
        for entry in rows {
            path.truncate(prefix);
            path.extend_from_slice(entry.name);
            if entry.mode == rgit_kernel::tree::TreeMode::Tree {
                path.push(b'/');
                if common
                    .range::<[u8], _>((Included(path.as_slice()), Unbounded))
                    .next()
                    .is_some_and(|(key, _)| key.starts_with(&path))
                {
                    pending.push((path.clone(), entry.oid.into()));
                }
            } else if common.contains_key(&path) {
                found.insert(
                    path.clone(),
                    crate::IndexEntry {
                        path: path.clone(),
                        mode: tree_mode_bits(entry.mode),
                        id: entry.oid.into(),
                        stage: 0,
                        assume_unchanged: false,
                        skip_worktree: false,
                        intent_to_add: false,
                    },
                );
            }
        }
    }
    // An addition or deletion might be paired with a path outside the
    // intersection. Leave the candidates intact for full rename detection.
    if renames
        && common
            .iter()
            .any(|(path, row)| found.contains_key(path) != row.result.is_some())
    {
        return Ok(false);
    }
    common.retain(|path, row| {
        let old = found.remove(path);
        if old == row.result {
            return false;
        }
        row.parents.push(old);
        true
    });
    Ok(true)
}

/// Pre-warmed object reader and verified commit->tree map handed off from a
/// commit-graph history walk so raw combined-diff rendering reuses the warm
/// pack catalog and delta cache without reopening the commit-graph or
/// re-searching OIDL.
pub struct CombinedContext {
    pub(crate) walk: Box<crate::history_filter::TreeChanges>,
    pub(crate) known_trees: crate::inspection::IdMap<crate::ObjectId>,
}

impl CombinedContext {
    pub(crate) fn new(
        walk: crate::history_filter::TreeChanges,
        known_trees: crate::inspection::IdMap<crate::ObjectId>,
    ) -> Self {
        Self {
            walk: Box::new(walk),
            known_trees,
        }
    }
}

fn history_pair(
    walk: &mut crate::history_filter::TreeChanges,
    entry: &crate::log_show::HistoryEntry,
    known_trees: &crate::inspection::IdMap<crate::ObjectId>,
) -> Result<Vec<CombinedRow>, crate::Error> {
    let [left, right] = entry.display_parents.as_slice() else {
        return Err(crate::Error::UnsupportedCapability(
            "expected a two-parent merge",
        ));
    };
    let hash = entry.id.kind();
    let result = match known_trees.get(&entry.id) {
        Some(&tree) => tree,
        None => crate::log_show::Commit::parse(&entry.data, hash)?.tree,
    };
    let left_tree = match known_trees.get(left) {
        Some(&tree) => tree,
        None => walk.objects.tree_id(*left, hash)?,
    };
    let right_tree = match known_trees.get(right) {
        Some(&tree) => tree,
        None => walk.objects.tree_id(*right, hash)?,
    };
    intersect_pair(walk, [left_tree, right_tree, result])
}

type PendingTriplet = (usize, Vec<u8>, [Option<crate::ObjectId>; 3]);

/// Validate a raw Git tree payload once upon insertion into the tree cache
/// (canonical framing + strict ascending Git tree order) without copying OIDs,
/// so repeated 3-way scans over the same tree never re-verify framing or order.
fn validate_tree_once(data: &[u8], hash: crate::store::HashKind) -> Result<(), crate::Error> {
    let width = hash.byte_len();
    let mut slice = data;
    let mut prev: Option<(&[u8], bool)> = None;
    while !slice.is_empty() {
        let (is_dir, after_space) = if slice.len() > 5 && slice[5] == b' ' {
            if &slice[..5] == b"40000" {
                (true, &slice[6..])
            } else {
                let mode = crate::inspection::read_tree_mode(&slice[..5])?;
                (mode == rgit_kernel::tree::TreeMode::Tree, &slice[6..])
            }
        } else if slice.len() > 6 && slice[6] == b' ' {
            match &slice[..6] {
                b"100644" | b"100755" | b"120000" | b"160000" => (false, &slice[7..]),
                other => {
                    let mode = crate::inspection::read_tree_mode(other)?;
                    (mode == rgit_kernel::tree::TreeMode::Tree, &slice[7..])
                }
            }
        } else {
            let Some(space) = bstr::ByteSlice::find_byte(slice, b' ') else {
                return Err(
                    crate::store::Error::from(rgit_kernel::KernelError::InvalidTreeMode).into(),
                );
            };
            let mode = crate::inspection::read_tree_mode(&slice[..space])?;
            (
                mode == rgit_kernel::tree::TreeMode::Tree,
                &slice[space + 1..],
            )
        };
        let Some(nul) = bstr::ByteSlice::find_byte(after_space, 0) else {
            return Err(crate::store::Error::from(rgit_kernel::KernelError::InvalidPath).into());
        };
        let name = &after_space[..nul];
        rgit_kernel::path::validate_component(name).map_err(crate::store::Error::from)?;
        let oid_end = nul + 1 + width;
        if oid_end > after_space.len() {
            return Err(crate::store::Error::from(rgit_kernel::KernelError::Truncated).into());
        }
        if let Some((prev_name, prev_dir)) = prev {
            let shared = prev_name.len().min(name.len());
            let ord = match prev_name[..shared].cmp(&name[..shared]) {
                std::cmp::Ordering::Equal => {
                    let na = prev_name.get(shared).copied().or(prev_dir.then_some(b'/'));
                    let nb = name.get(shared).copied().or(is_dir.then_some(b'/'));
                    na.cmp(&nb)
                }
                other => other,
            };
            if !ord.is_lt() {
                return Err(crate::inspection::store_corrupt("Unsorted tree entries"));
            }
        }
        prev = Some((name, is_dir));
        slice = &after_space[oid_end..];
    }
    Ok(())
}

/// Fast byte-for-byte common prefix length across three slices, comparing
/// 8-byte words before trailing bytes.
#[inline]
fn common_prefix_3(a: &[u8], b: &[u8], c: &[u8]) -> usize {
    let limit = a.len().min(b.len()).min(c.len());
    let mut i = 0usize;
    while i + 8 <= limit {
        let wa = u64::from_ne_bytes([
            a[i],
            a[i + 1],
            a[i + 2],
            a[i + 3],
            a[i + 4],
            a[i + 5],
            a[i + 6],
            a[i + 7],
        ]);
        let wb = u64::from_ne_bytes([
            b[i],
            b[i + 1],
            b[i + 2],
            b[i + 3],
            b[i + 4],
            b[i + 5],
            b[i + 6],
            b[i + 7],
        ]);
        let wc = u64::from_ne_bytes([
            c[i],
            c[i + 1],
            c[i + 2],
            c[i + 3],
            c[i + 4],
            c[i + 5],
            c[i + 6],
            c[i + 7],
        ]);
        if wa != wb || wa != wc {
            break;
        }
        i += 8;
    }
    while i < limit && a[i] == b[i] && a[i] == c[i] {
        i += 1;
    }
    i
}

#[derive(Clone, Copy)]
struct FastEntry<'a> {
    mode: rgit_kernel::tree::TreeMode,
    name: &'a [u8],
    oid: &'a [u8],
}

#[inline]
fn compare_fast(a: &FastEntry<'_>, b: &FastEntry<'_>) -> std::cmp::Ordering {
    let a_dir = a.mode == rgit_kernel::tree::TreeMode::Tree;
    let b_dir = b.mode == rgit_kernel::tree::TreeMode::Tree;
    let shared = a.name.len().min(b.name.len());
    match a.name[..shared].cmp(&b.name[..shared]) {
        std::cmp::Ordering::Equal => {
            let na = a.name.get(shared).copied().or(a_dir.then_some(b'/'));
            let nb = b.name.get(shared).copied().or(b_dir.then_some(b'/'));
            na.cmp(&nb)
        }
        other => other,
    }
}

/// Compare one validated directory triplet `[left, right, result]` already
/// loaded into memory, emitting leaf combined rows and any differing
/// subdirectory triplets that still need inspection.
fn step_three_way_triplet(
    merge_idx: usize,
    prefix: &[u8],
    slices: [&[u8]; 3],
    hash: crate::store::HashKind,
    budget: &mut usize,
    rows_out: &mut Vec<CombinedRow>,
    next_pending: &mut Vec<PendingTriplet>,
) -> Result<(), crate::Error> {
    use crate::inspection::tree_mode_bits;
    use rgit_kernel::tree::TreeMode;

    let width = hash.byte_len();

    #[inline]
    fn fast_step<'a>(
        slice: &mut &'a [u8],
        width: usize,
        budget: &mut usize,
    ) -> Result<Option<FastEntry<'a>>, crate::Error> {
        let s = *slice;
        if s.is_empty() {
            return Ok(None);
        }
        let (mode, after_space) = if s.len() > 5 && s[5] == b' ' {
            let mode = if &s[..5] == b"40000" {
                TreeMode::Tree
            } else {
                crate::inspection::read_tree_mode(&s[..5])?
            };
            (mode, &s[6..])
        } else if s.len() > 6 && s[6] == b' ' {
            let mode = match &s[..6] {
                b"100644" => TreeMode::File,
                b"100755" => TreeMode::Executable,
                b"120000" => TreeMode::Symlink,
                b"160000" => TreeMode::Gitlink,
                other => crate::inspection::read_tree_mode(other)?,
            };
            (mode, &s[7..])
        } else {
            let Some(space) = bstr::ByteSlice::find_byte(s, b' ') else {
                return Err(crate::inspection::store_corrupt("Malformed tree entry"));
            };
            let mode = crate::inspection::read_tree_mode(&s[..space])?;
            (mode, &s[space + 1..])
        };
        let Some(nul) = bstr::ByteSlice::find_byte(after_space, 0) else {
            return Err(crate::inspection::store_corrupt("Malformed tree entry"));
        };
        let oid_start = nul + 1;
        let oid_end = oid_start + width;
        if oid_end > after_space.len() {
            return Err(crate::inspection::store_corrupt("Truncated tree entry"));
        }
        *slice = &after_space[oid_end..];
        *budget = budget.checked_sub(1).ok_or(crate::Error::GraphLimit {
            resource: "history tree entries",
            limit: 16_000_000,
        })?;
        Ok(Some(FastEntry {
            mode,
            name: &after_space[..nul],
            oid: &after_space[oid_start..oid_end],
        }))
    }

    #[inline]
    fn skip_identical_prefix(
        iters: &mut [&[u8]; 3],
        width: usize,
        budget: &mut usize,
    ) -> Result<(), crate::Error> {
        let common = common_prefix_3(iters[0], iters[1], iters[2]);
        if common < width + 8 {
            return Ok(());
        }
        let s = iters[0];
        let mut p = 0usize;
        let mut skipped = 0usize;
        while p < common {
            let rest = &s[p..];
            let mode_end = if rest.len() > 5 && rest[5] == b' ' {
                6
            } else if rest.len() > 6 && rest[6] == b' ' {
                7
            } else if let Some(sp) = bstr::ByteSlice::find_byte(rest, b' ') {
                sp + 1
            } else {
                break;
            };
            let Some(nul) = bstr::ByteSlice::find_byte(&rest[mode_end..], 0) else {
                break;
            };
            let entry_len = mode_end + nul + 1 + width;
            if p + entry_len > common {
                break;
            }
            p += entry_len;
            skipped += 1;
        }
        if p > 0 {
            let charge = skipped.saturating_mul(3);
            *budget = budget.checked_sub(charge).ok_or(crate::Error::GraphLimit {
                resource: "history tree entries",
                limit: 16_000_000,
            })?;
            iters[0] = &iters[0][p..];
            iters[1] = &iters[1][p..];
            iters[2] = &iters[2][p..];
        }
        Ok(())
    }

    let mut iters = slices;
    skip_identical_prefix(&mut iters, width, budget)?;
    let mut heads: [Option<FastEntry<'_>>; 3] = [
        fast_step(&mut iters[0], width, budget)?,
        fast_step(&mut iters[1], width, budget)?,
        fast_step(&mut iters[2], width, budget)?,
    ];
    loop {
        // Fast path for the overwhelmingly common case: all three trees are
        // aligned on the same entry and result matches at least one parent.
        if let [Some(h0), Some(h1), Some(h2)] = heads
            && h0.name == h2.name
            && h1.name == h2.name
            && h0.mode == h2.mode
            && h1.mode == h2.mode
            && (h0.oid == h2.oid || h1.oid == h2.oid)
        {
            skip_identical_prefix(&mut iters, width, budget)?;
            heads[0] = fast_step(&mut iters[0], width, budget)?;
            heads[1] = fast_step(&mut iters[1], width, budget)?;
            heads[2] = fast_step(&mut iters[2], width, budget)?;
            continue;
        }
        let Some(first) = heads
            .iter()
            .flatten()
            .min_by(|a, b| compare_fast(a, b))
            .copied()
        else {
            break;
        };
        let mut row = [None; 3];
        for i in 0..3 {
            if let Some(head) = heads[i]
                && head.name == first.name
                && (head.mode == TreeMode::Tree) == (first.mode == TreeMode::Tree)
            {
                let oid =
                    crate::store::Oid::from_bytes(hash, head.oid).map_err(crate::Error::from)?;
                row[i] = Some((crate::ObjectId::from(oid), head.mode));
                heads[i] = fast_step(&mut iters[i], width, budget)?;
            }
        }
        if row[..2].contains(&row[2]) {
            continue;
        }
        let mut path = Vec::with_capacity(prefix.len() + first.name.len() + 1);
        path.extend_from_slice(prefix);
        path.extend_from_slice(first.name);
        crate::inspection::validate_path(&path)?;
        if first.mode == TreeMode::Tree {
            path.push(b'/');
            next_pending.push((merge_idx, path, row.map(|slot| slot.map(|(id, _)| id))));
        } else {
            let [left, right, result] = row.map(|slot| {
                slot.map(|(id, mode)| crate::IndexEntry {
                    path: path.clone(),
                    id,
                    mode: tree_mode_bits(mode),
                    stage: 0,
                    assume_unchanged: false,
                    skip_worktree: false,
                    intent_to_add: false,
                })
            });
            rows_out.push(CombinedRow {
                parents: vec![left, right],
                result,
            });
        }
    }
    Ok(())
}

/// Stream three trees in Git tree order without allocating per-directory entry
/// vectors. A directory equal to either parent cannot contribute a combined
/// row. File/directory replacements sort as distinct entries and therefore
/// compare against a missing side.
fn intersect_pair(
    walk: &mut crate::history_filter::TreeChanges,
    roots: [crate::ObjectId; 3],
) -> Result<Vec<CombinedRow>, crate::Error> {
    let hash = roots[0].kind();
    let mut out = Vec::new();
    let mut pending = vec![(0usize, Vec::new(), roots.map(Some))];
    let mut budget = 16_000_000usize;
    while let Some((_, prefix, ids)) = pending.pop() {
        if ids[..2].contains(&ids[2]) {
            continue;
        }
        let d0 = ids[0].map(|id| walk.read_tree(id)).transpose()?;
        if let Some(d) = &d0 {
            validate_tree_once(d, hash)?;
        }
        let d1 = if ids[1] == ids[0] {
            d0.clone()
        } else {
            let d = ids[1].map(|id| walk.read_tree(id)).transpose()?;
            if let Some(bytes) = &d {
                validate_tree_once(bytes, hash)?;
            }
            d
        };
        let d2 = ids[2].map(|id| walk.read_tree(id)).transpose()?;
        if let Some(d) = &d2 {
            validate_tree_once(d, hash)?;
        }
        let slices: [&[u8]; 3] = [
            d0.as_deref().map_or(&[], Vec::as_slice),
            d1.as_deref().map_or(&[], Vec::as_slice),
            d2.as_deref().map_or(&[], Vec::as_slice),
        ];
        step_three_way_triplet(
            0,
            &prefix,
            slices,
            hash,
            &mut budget,
            &mut out,
            &mut pending,
        )?;
    }
    out.sort_unstable_by(|a, b| a.path().cmp(b.path()));
    Ok(out)
}

#[cfg(unix)]
struct SharedTrees {
    cache: std::sync::RwLock<(crate::inspection::IdMap<std::sync::Arc<Vec<u8>>>, usize)>,
}

#[cfg(unix)]
impl SharedTrees {
    const MAX_BYTES: usize = 64 * 1024 * 1024;

    fn from_cache(
        cache: &mut crate::inspection::IdMap<std::sync::Arc<Vec<u8>>>,
        bytes: &mut usize,
    ) -> Self {
        let taken = std::mem::take(cache);
        let taken_bytes = std::mem::replace(bytes, 0);
        Self {
            cache: std::sync::RwLock::new((taken, taken_bytes)),
        }
    }

    fn into_cache(
        self,
        cache: &mut crate::inspection::IdMap<std::sync::Arc<Vec<u8>>>,
        bytes: &mut usize,
    ) {
        if let Ok((map, len)) = self.cache.into_inner() {
            *cache = map;
            *bytes = len;
        }
    }

    const LOCAL_MAX_BYTES: usize = 8 * 1024 * 1024;
    const MAX_CACHEABLE_BYTES: usize = 2 * 1024 * 1024;
}

#[cfg(unix)]
fn run_triplet_chunk(
    chunk: &[(usize, [crate::ObjectId; 3])],
    reader: &mut crate::inspection::InspectionObjects,
    shared: &SharedTrees,
    hash: crate::HashKind,
) -> Result<Vec<(usize, Vec<CombinedRow>)>, crate::Error> {
    let mut local: crate::inspection::IdMap<std::sync::Arc<Vec<u8>>> = Default::default();
    let mut local_bytes = 0usize;
    let mut outs: Vec<Vec<CombinedRow>> = (0..chunk.len()).map(|_| Vec::new()).collect();
    let mut budgets: Vec<usize> = vec![16_000_000; chunk.len()];
    let mut pending: Vec<PendingTriplet> = chunk
        .iter()
        .enumerate()
        .map(|(local_idx, &(_, [l, r, res]))| {
            (local_idx, Vec::new(), [Some(l), Some(r), Some(res)])
        })
        .collect();
    let mut missing_trees = Vec::new();
    let mut seen_trees = crate::history_filter::IdSet::default();
    const LEVEL_BATCH: usize = 512;
    const MAX_BATCH_TREE_BYTES: usize = 16 * 1024 * 1024;
    while !pending.is_empty() {
        let mut next_pending: Vec<PendingTriplet> = Vec::new();
        let mut cursor = 0usize;
        while cursor < pending.len() {
            let window_end = (cursor + LEVEL_BATCH).min(pending.len());
            let mut batch_end = cursor + 1;
            if window_end > batch_end {
                let mut probe_seen = crate::history_filter::IdSet::default();
                let mut probe_ids = Vec::new();
                for (_, _, ids) in &pending[cursor..window_end] {
                    for id in ids.iter().flatten() {
                        if !id.is_empty_tree() && !local.contains_key(id) && probe_seen.insert(*id)
                        {
                            probe_ids.push(*id);
                        }
                    }
                }
                let mut uncached_sizes: crate::inspection::IdMap<usize> = Default::default();
                if !probe_ids.is_empty() {
                    if let Ok(guard) = shared.cache.read() {
                        probe_ids.retain(|id| {
                            if let Some(hit) = guard.0.get(id) {
                                uncached_sizes.insert(*id, hit.len());
                                false
                            } else {
                                true
                            }
                        });
                    }
                    if !probe_ids.is_empty() {
                        let headers = reader.batch_headers_optional(&probe_ids)?;
                        for (id, hdr) in probe_ids.into_iter().zip(headers) {
                            let sz = hdr
                                .map(|(_, s)| usize::try_from(s).unwrap_or(usize::MAX))
                                .unwrap_or(0);
                            uncached_sizes.insert(id, sz);
                        }
                    }
                }
                let mut counted = crate::history_filter::IdSet::default();
                let mut batch_bytes = 0usize;
                for (offset, (_, _, ids)) in pending[cursor..window_end].iter().enumerate() {
                    let mut delta = 0usize;
                    for id in ids.iter().flatten() {
                        if !id.is_empty_tree() && counted.insert(*id) {
                            let sz = local
                                .get(id)
                                .map(|arc| arc.len())
                                .or_else(|| uncached_sizes.get(id).copied())
                                .unwrap_or(0);
                            delta = delta.saturating_add(sz);
                        }
                    }
                    if offset > 0 && batch_bytes.saturating_add(delta) > MAX_BATCH_TREE_BYTES {
                        break;
                    }
                    batch_bytes = batch_bytes.saturating_add(delta);
                    batch_end = cursor + offset + 1;
                }
            }
            let batch = &pending[cursor..batch_end];
            cursor = batch_end;
            missing_trees.clear();
            seen_trees.clear();
            let mut batch_trees: crate::inspection::IdMap<std::sync::Arc<Vec<u8>>> =
                Default::default();
            for (_, _, ids) in batch {
                for id in ids.iter().flatten() {
                    if id.is_empty_tree() || !seen_trees.insert(*id) {
                        continue;
                    }
                    if let Some(hit) = local.get(id) {
                        batch_trees.insert(*id, std::sync::Arc::clone(hit));
                    } else if let Ok(guard) = shared.cache.read()
                        && let Some(hit) = guard.0.get(id)
                    {
                        let arc = std::sync::Arc::clone(hit);
                        let len = arc.len();
                        if len <= SharedTrees::MAX_CACHEABLE_BYTES {
                            if local.len() >= 4096
                                || local_bytes.saturating_add(len) > SharedTrees::LOCAL_MAX_BYTES
                            {
                                local.clear();
                                local_bytes = 0;
                            }
                            if local.insert(*id, std::sync::Arc::clone(&arc)).is_none() {
                                local_bytes = local_bytes.saturating_add(len);
                            }
                        }
                        batch_trees.insert(*id, arc);
                    } else {
                        missing_trees.push(*id);
                    }
                }
            }
            if !missing_trees.is_empty() {
                let mut fetched: Vec<(crate::ObjectId, std::sync::Arc<Vec<u8>>)> =
                    Vec::with_capacity(missing_trees.len());
                reader.batch_read_exact::<crate::Error>(&missing_trees, |_, id, obj| {
                    let Some((kind, data)) = obj else {
                        return Err(crate::Error::MissingObject(id));
                    };
                    if kind != crate::ObjectKind::Tree {
                        return Err(crate::Error::UnexpectedKind {
                            expected: crate::ObjectKind::Tree,
                            actual: kind,
                        });
                    }
                    validate_tree_once(&data, hash)?;
                    let arc = std::sync::Arc::new(data);
                    let len = arc.len();
                    if len <= SharedTrees::MAX_CACHEABLE_BYTES {
                        if local.len() >= 4096
                            || local_bytes.saturating_add(len) > SharedTrees::LOCAL_MAX_BYTES
                        {
                            local.clear();
                            local_bytes = 0;
                        }
                        if local.insert(id, std::sync::Arc::clone(&arc)).is_none() {
                            local_bytes = local_bytes.saturating_add(len);
                        }
                        fetched.push((id, std::sync::Arc::clone(&arc)));
                    }
                    batch_trees.insert(id, arc);
                    Ok(())
                })?;
                reader.set_delta_cache_limit(32 * 1024 * 1024);
                if !fetched.is_empty()
                    && let Ok(mut guard) = shared.cache.write()
                {
                    for (id, arc) in fetched {
                        let len = arc.len();
                        if guard.1.saturating_add(len) > SharedTrees::MAX_BYTES {
                            guard.0.clear();
                            guard.1 = 0;
                        }
                        if guard.0.insert(id, arc).is_none() {
                            guard.1 = guard.1.saturating_add(len);
                        }
                    }
                }
            }
            for (local_idx, prefix, ids) in batch {
                if ids[..2].contains(&ids[2]) {
                    continue;
                }
                let slices: [&[u8]; 3] = [
                    ids[0]
                        .filter(|id| !id.is_empty_tree())
                        .and_then(|id| batch_trees.get(&id))
                        .map_or(&[], |v| v.as_slice()),
                    ids[1]
                        .filter(|id| !id.is_empty_tree())
                        .and_then(|id| batch_trees.get(&id))
                        .map_or(&[], |v| v.as_slice()),
                    ids[2]
                        .filter(|id| !id.is_empty_tree())
                        .and_then(|id| batch_trees.get(&id))
                        .map_or(&[], |v| v.as_slice()),
                ];
                step_three_way_triplet(
                    *local_idx,
                    prefix,
                    slices,
                    hash,
                    &mut budgets[*local_idx],
                    &mut outs[*local_idx],
                    &mut next_pending,
                )?;
            }
        }
        pending = next_pending;
    }
    let mut results = Vec::with_capacity(chunk.len());
    for (&(merge_idx, _), mut out) in chunk.iter().zip(outs) {
        if out.len() > 1 {
            out.sort_unstable_by(|a, b| a.path().cmp(b.path()));
        }
        results.push((merge_idx, out));
    }
    Ok(results)
}

/// Reuse the object reader, verified commit->tree map, and bounded tree cache
/// for pages of raw combined history. The walk already resolved the commit and
/// effective parent IDs, including grafts.
pub struct CombinedHistory<'a> {
    repo: &'a crate::Repository,
    walk: Option<Box<crate::history_filter::TreeChanges>>,
    known_trees: crate::inspection::IdMap<crate::ObjectId>,
    tree_cache: crate::inspection::IdMap<std::sync::Arc<Vec<u8>>>,
    tree_cache_bytes: usize,
}

impl<'a> CombinedHistory<'a> {
    const MAX_TREE_CACHE_BYTES: usize = 64 * 1024 * 1024;

    pub fn new(repo: &'a crate::Repository) -> Self {
        Self {
            repo,
            walk: None,
            known_trees: Default::default(),
            tree_cache: Default::default(),
            tree_cache_bytes: 0,
        }
    }

    pub fn with_context(repo: &'a crate::Repository, context: CombinedContext) -> Self {
        Self {
            repo,
            walk: Some(context.walk),
            known_trees: context.known_trees,
            tree_cache: Default::default(),
            tree_cache_bytes: 0,
        }
    }

    /// Compare two-parent merges selected by `indices` in one batched pass
    /// without splitting on interspersed octopus merges.
    pub fn pairs_indexed(
        &mut self,
        all_entries: &[crate::log_show::HistoryEntry],
        indices: &[usize],
        selection: &crate::log_show::ShowDiff<'_>,
    ) -> Result<Option<Vec<Vec<CombinedRow>>>, crate::Error> {
        let refs: Vec<&crate::log_show::HistoryEntry> =
            indices.iter().map(|&i| &all_entries[i]).collect();
        self.pairs_refs(&refs, selection)
    }

    /// Compare consecutive two-parent merges using level-by-level sorted `.idx`
    /// tree batching (`batch_read_exact`) on one warm reader and parallel
    /// in-memory 3-way tree scanning on multi-core hosts.
    pub fn pairs(
        &mut self,
        entries: &[crate::log_show::HistoryEntry],
        selection: &crate::log_show::ShowDiff<'_>,
    ) -> Result<Option<Vec<Vec<CombinedRow>>>, crate::Error> {
        let refs: Vec<&crate::log_show::HistoryEntry> = entries.iter().collect();
        self.pairs_refs(&refs, selection)
    }

    fn pairs_refs(
        &mut self,
        entries: &[&crate::log_show::HistoryEntry],
        selection: &crate::log_show::ShowDiff<'_>,
    ) -> Result<Option<Vec<Vec<CombinedRow>>>, crate::Error> {
        if entries.is_empty()
            || !selection.paths.is_empty()
            || selection.filter.is_some()
            || selection.similarity.active()
            || selection.similarity.history_threshold().is_some()
            || entries.iter().any(|entry| entry.display_parents.len() != 2)
        {
            return Ok(None);
        }
        let hash = self.repo.object_hash();
        let repo = self.repo;
        let walk = match &mut self.walk {
            Some(walk) => walk,
            None => self
                .walk
                .insert(Box::new(crate::history_filter::TreeChanges::new_bounded(
                    repo,
                )?)),
        };
        if entries.len() >= 1024 {
            walk.objects.expect_long_walk();
        }
        #[cfg(unix)]
        walk.objects.set_delta_cache_limit(32 * 1024 * 1024);

        // 1. Collect result trees from already-loaded commit payloads and
        //    resolve any parent commits missing from `known_trees` in a single
        //    sorted `.idx` batch pass.
        self.known_trees.reserve(entries.len() * 2);
        let mut missing_commits = Vec::new();
        let mut seen_missing = crate::history_filter::IdSet::default();
        for entry in entries {
            if let std::collections::hash_map::Entry::Vacant(slot) =
                self.known_trees.entry(entry.id)
            {
                let tree = crate::log_show::Commit::parse(&entry.data, hash)?.tree;
                slot.insert(tree);
            }
        }
        for entry in entries {
            for &parent in &entry.display_parents {
                if !self.known_trees.contains_key(&parent) && seen_missing.insert(parent) {
                    missing_commits.push(parent);
                }
            }
        }
        if !missing_commits.is_empty() {
            let mut peel_tags = Vec::new();
            let known = &mut self.known_trees;
            walk.objects
                .batch_read_exact::<crate::Error>(&missing_commits, |_, id, obj| {
                    let Some((kind, data)) = obj else {
                        return Err(crate::Error::MissingObject(id));
                    };
                    match kind {
                        crate::ObjectKind::Commit => {
                            let tree = crate::inspection::object_link(&data, b"tree ", hash)?;
                            known.insert(id, tree);
                        }
                        crate::ObjectKind::Tree => {
                            known.insert(id, id);
                        }
                        crate::ObjectKind::Tag => {
                            peel_tags.push(id);
                        }
                        actual => {
                            return Err(crate::Error::UnexpectedKind {
                                expected: crate::ObjectKind::Tree,
                                actual,
                            });
                        }
                    }
                    Ok(())
                })?;
            for tag_id in peel_tags {
                let tree = walk.objects.tree_id(tag_id, hash)?;
                self.known_trees.insert(tag_id, tree);
            }
        }

        // 2. Build root triplets. When we have enough merges and multiple CPU
        //    cores, run parallel workers with cloned readers sharing promoted
        //    pack indexes plus zero-copy `Arc<Vec<u8>>` L1/L2 tree caches so
        //    both `.idx` lookups and zlib decompression scale across cores.
        //    For small batches or single-core hosts, stay on the warm reader
        //    using level-by-level sorted `.idx` `batch_read_exact`.
        let mut triplets: Vec<(usize, [crate::ObjectId; 3])> = Vec::with_capacity(entries.len());
        for (idx, entry) in entries.iter().enumerate() {
            let left = self.known_trees[&entry.display_parents[0]];
            let right = self.known_trees[&entry.display_parents[1]];
            let result = self.known_trees[&entry.id];
            if result != left && result != right {
                triplets.push((idx, [left, right, result]));
            }
        }
        let mut out: Vec<Vec<CombinedRow>> = (0..entries.len()).map(|_| Vec::new()).collect();
        if triplets.is_empty() {
            return Ok(Some(out));
        }

        #[cfg(unix)]
        let workers = std::thread::available_parallelism()
            .map_or(1, |n| n.get().min(8).min(triplets.len() / 4));
        #[cfg(not(unix))]
        let workers = 1usize;

        #[cfg(unix)]
        if triplets.len() >= 16 && workers >= 2 {
            // Only call `prepare_parallel_reads` (which switches to 256 KiB pack
            // windows) for very large merge batches; smaller batches keep 16 KiB
            // scattered pack windows to avoid 256 KiB mmap/munmap churn.
            if triplets.len() >= 1024 {
                walk.objects
                    .prepare_parallel_reads(triplets.len().saturating_mul(4));
            }
            let shared = SharedTrees::from_cache(&mut self.tree_cache, &mut self.tree_cache_bytes);
            let common = repo.common_anchor().ok();
            let io = crate::fsx::current_io_scope();
            let chunk_len = triplets.len().div_ceil(workers);
            let chunks: Vec<&[(usize, [crate::ObjectId; 3])]> =
                triplets.chunks(chunk_len).collect();
            let mut spawned_workers = false;
            type ChunkBatch = Vec<(usize, Vec<CombinedRow>)>;
            let partials: Result<Vec<ChunkBatch>, crate::Error> = std::thread::scope(|scope| {
                let mut handles = Vec::with_capacity(chunks.len().saturating_sub(1));
                let first_chunk = chunks[0];
                for chunk in &chunks[1..] {
                    let reader = walk.objects.history_reader().or_else(|| {
                        common
                            .as_ref()
                            .and_then(|c| crate::inspection::InspectionObjects::new(repo, c).ok())
                    });
                    let Some(mut reader) = reader else {
                        break;
                    };
                    reader.set_delta_cache_limit(32 * 1024 * 1024);
                    let shared_ref = &shared;
                    let io = io.clone();
                    let chunk = *chunk;
                    match std::thread::Builder::new().spawn_scoped(scope, move || {
                        let _guard = crate::fsx::enter_io_scope(io);
                        let res = run_triplet_chunk(chunk, &mut reader, shared_ref, hash);
                        (res, crate::store::hotpath_counters())
                    }) {
                        Ok(handle) => {
                            spawned_workers = true;
                            handles.push(handle);
                        }
                        Err(_) => break,
                    }
                }
                let mut all = Vec::with_capacity(handles.len() + 1);
                let remaining_start = 1 + handles.len();
                all.push(run_triplet_chunk(
                    first_chunk,
                    &mut walk.objects,
                    &shared,
                    hash,
                )?);
                for chunk in &chunks[remaining_start..] {
                    all.push(run_triplet_chunk(chunk, &mut walk.objects, &shared, hash)?);
                }
                for handle in handles {
                    let (res, counters) = handle.join().map_err(|_| {
                        crate::Error::UnsupportedCapability("combined history worker failed")
                    })?;
                    crate::store::add_scan_work(&counters);
                    all.push(res?);
                }
                Ok(all)
            });
            shared.into_cache(&mut self.tree_cache, &mut self.tree_cache_bytes);
            let partials = partials?;
            if spawned_workers {
                let processed = triplets.len();
                crate::store::count_work(|work| work.patch_worker_pairs += processed);
            }
            for batch in partials {
                for (merge_idx, rows) in batch {
                    out[merge_idx] = rows;
                }
            }
            return Ok(Some(out));
        }

        let mut budgets: Vec<usize> = vec![16_000_000; entries.len()];
        let mut pending: Vec<PendingTriplet> = triplets
            .into_iter()
            .map(|(idx, [l, r, res])| (idx, Vec::new(), [Some(l), Some(r), Some(res)]))
            .collect();
        let mut missing_trees = Vec::new();
        let mut seen_trees = crate::history_filter::IdSet::default();
        const LEVEL_BATCH: usize = 512;
        const MAX_BATCH_TREE_BYTES: usize = 16 * 1024 * 1024;
        const MAX_CACHEABLE_SERIAL: usize = 2 * 1024 * 1024;
        while !pending.is_empty() {
            let mut next_pending: Vec<PendingTriplet> = Vec::new();
            let mut cursor = 0usize;
            while cursor < pending.len() {
                let window_end = (cursor + LEVEL_BATCH).min(pending.len());
                let mut batch_end = cursor + 1;
                if window_end > batch_end {
                    let mut probe_seen = crate::history_filter::IdSet::default();
                    let mut probe_ids = Vec::new();
                    for (_, _, ids) in &pending[cursor..window_end] {
                        for id in ids.iter().flatten() {
                            if !id.is_empty_tree()
                                && !self.tree_cache.contains_key(id)
                                && probe_seen.insert(*id)
                            {
                                probe_ids.push(*id);
                            }
                        }
                    }
                    let mut uncached_sizes: crate::inspection::IdMap<usize> = Default::default();
                    if !probe_ids.is_empty() {
                        let headers = walk.objects.batch_headers_optional(&probe_ids)?;
                        for (id, hdr) in probe_ids.into_iter().zip(headers) {
                            let sz = hdr
                                .map(|(_, s)| usize::try_from(s).unwrap_or(usize::MAX))
                                .unwrap_or(0);
                            uncached_sizes.insert(id, sz);
                        }
                    }
                    let mut counted = crate::history_filter::IdSet::default();
                    let mut batch_bytes = 0usize;
                    for (offset, (_, _, ids)) in pending[cursor..window_end].iter().enumerate() {
                        let mut delta = 0usize;
                        for id in ids.iter().flatten() {
                            if !id.is_empty_tree() && counted.insert(*id) {
                                let sz = self
                                    .tree_cache
                                    .get(id)
                                    .map(|arc| arc.len())
                                    .or_else(|| uncached_sizes.get(id).copied())
                                    .unwrap_or(0);
                                delta = delta.saturating_add(sz);
                            }
                        }
                        if offset > 0 && batch_bytes.saturating_add(delta) > MAX_BATCH_TREE_BYTES {
                            break;
                        }
                        batch_bytes = batch_bytes.saturating_add(delta);
                        batch_end = cursor + offset + 1;
                    }
                }
                let chunk = &pending[cursor..batch_end];
                cursor = batch_end;
                missing_trees.clear();
                seen_trees.clear();
                let mut chunk_trees: crate::inspection::IdMap<std::sync::Arc<Vec<u8>>> =
                    Default::default();
                for (_, _, ids) in chunk {
                    for id in ids.iter().flatten() {
                        if !id.is_empty_tree() && seen_trees.insert(*id) {
                            if let Some(hit) = self.tree_cache.get(id) {
                                chunk_trees.insert(*id, std::sync::Arc::clone(hit));
                            } else {
                                missing_trees.push(*id);
                            }
                        }
                    }
                }
                if !missing_trees.is_empty() {
                    let cache = &mut self.tree_cache;
                    let cache_bytes = &mut self.tree_cache_bytes;
                    walk.objects.batch_read_exact::<crate::Error>(
                        &missing_trees,
                        |_, id, obj| {
                            let Some((kind, data)) = obj else {
                                return Err(crate::Error::MissingObject(id));
                            };
                            if kind != crate::ObjectKind::Tree {
                                return Err(crate::Error::UnexpectedKind {
                                    expected: crate::ObjectKind::Tree,
                                    actual: kind,
                                });
                            }
                            validate_tree_once(&data, hash)?;
                            let len = data.len();
                            let arc = std::sync::Arc::new(data);
                            chunk_trees.insert(id, std::sync::Arc::clone(&arc));
                            if len <= MAX_CACHEABLE_SERIAL {
                                if cache_bytes.saturating_add(len) > Self::MAX_TREE_CACHE_BYTES {
                                    cache.clear();
                                    *cache_bytes = 0;
                                }
                                if cache.insert(id, arc).is_none() {
                                    *cache_bytes = cache_bytes.saturating_add(len);
                                }
                            }
                            Ok(())
                        },
                    )?;
                }

                for (merge_idx, prefix, ids) in chunk {
                    let slices: [&[u8]; 3] = ids.map(|slot| match slot {
                        Some(id) if !id.is_empty_tree() => {
                            chunk_trees.get(&id).map_or(&[][..], |v| v.as_slice())
                        }
                        _ => &[][..],
                    });
                    step_three_way_triplet(
                        *merge_idx,
                        prefix,
                        slices,
                        hash,
                        &mut budgets[*merge_idx],
                        &mut out[*merge_idx],
                        &mut next_pending,
                    )?;
                }
            }
            pending = next_pending;
        }
        for rows in &mut out {
            if rows.len() > 1 {
                rows.sort_unstable_by(|a, b| a.path().cmp(b.path()));
            }
        }
        Ok(Some(out))
    }

    pub fn rows(
        &mut self,
        entry: &crate::log_show::HistoryEntry,
        selection: &crate::log_show::ShowDiff<'_>,
    ) -> Result<Vec<CombinedRow>, crate::Error> {
        use crate::{BStr, diff_plumbing::TreeDiffOptions};
        let mut similarity = selection.similarity;
        let parents = &entry.display_parents;
        if similarity.active() || selection.filter.is_some() {
            let names: Vec<_> = parents.iter().map(ToString::to_string).collect();
            let parents: Vec<_> = names.iter().map(|s| BStr::new(s.as_bytes())).collect();
            return self.repo.combined_rows_with_options(
                BStr::new(entry.id.to_string().as_bytes()),
                &parents,
                &TreeDiffOptions {
                    recursive: true,
                    paths: selection.paths,
                    filter: selection.filter,
                    renames: similarity.history_threshold(),
                    similarity,
                    ..Default::default()
                },
            );
        }
        if !(2..=32).contains(&parents.len()) {
            return Err(crate::Error::UnsupportedCapability(
                "combined diff needs two to 32 parents",
            ));
        }
        similarity.configure_limit(self.repo)?;
        let specs = crate::pathspec::Pathspecs::with_attributes(&self.repo.inner, selection.paths)?;
        let walk = match &mut self.walk {
            Some(walk) => walk,
            None => self
                .walk
                .insert(Box::new(crate::history_filter::TreeChanges::new(
                    self.repo,
                )?)),
        };
        if parents.len() == 2
            && selection.paths.is_empty()
            && similarity.history_threshold().is_none()
        {
            return history_pair(walk, entry, &self.known_trees);
        }
        similarity.combined_comparisons(|| {
            self.repo.intersect_trees(
                walk,
                entry.id,
                parents.iter().copied().map(Ok),
                &specs,
                similarity.history_threshold(),
                similarity
                    .rename_limit
                    .unwrap_or(crate::rename::DEFAULT_DIFF_LIMIT),
            )
        })
    }
}

impl crate::Repository {
    /// The parents of a commit, in order.
    pub fn commit_parents(
        &self,
        revision: &crate::BStr,
    ) -> Result<Vec<crate::ObjectId>, crate::Error> {
        let id = self.resolve(revision)?;
        let db = self.inner.object_database()?;
        let (_, object) = db.peel(id.oid(), crate::store::ObjectKind::Commit)?;
        Ok(crate::log_show::Commit::parse(&object.data, self.object_hash())?.parents)
    }

    /// Name output includes additions and deletions and needs no blob reads.
    pub fn combined_paths(
        &self,
        result: &crate::BStr,
        parents: &[&crate::BStr],
        paths: &[Vec<u8>],
    ) -> Result<Vec<CombinedPath>, crate::Error> {
        self.combined_listing(
            result,
            parents,
            &crate::diff_plumbing::TreeDiffOptions {
                recursive: true,
                paths,
                ..Default::default()
            },
        )
    }

    /// Intersect the changed paths before testing object IDs. A match on
    /// any parent selects the whole combined record.
    pub fn combined_listing(
        &self,
        result: &crate::BStr,
        parents: &[&crate::BStr],
        options: &crate::diff_plumbing::TreeDiffOptions<'_>,
    ) -> Result<Vec<CombinedPath>, crate::Error> {
        Ok(self
            .combined_rows_with_options(result, parents, options)?
            .into_iter()
            .map(|row| (row.path().to_vec(), row.statuses().collect()))
            .collect())
    }

    /// Depth-limited walks may emit trees. Preserve all endpoints until
    /// intersection so a match on any parent selects the complete record.
    pub fn combined_rows_with_options(
        &self,
        result: &crate::BStr,
        parents: &[&crate::BStr],
        options: &crate::diff_plumbing::TreeDiffOptions<'_>,
    ) -> Result<Vec<CombinedRow>, crate::Error> {
        options
            .similarity
            .combined_comparisons(|| self.compare_parents(result, parents, options))
    }

    fn compare_parents(
        &self,
        result: &crate::BStr,
        parents: &[&crate::BStr],
        options: &crate::diff_plumbing::TreeDiffOptions<'_>,
    ) -> Result<Vec<CombinedRow>, crate::Error> {
        use crate::diff_plumbing::{TreeDiffInput, TreeDiffOptions};
        if !options.show_trees
            && options.max_depth.is_none()
            && !options.similarity.active()
            // A star can match a path that is absent from the intersection.
            // In that case classify and filter complete parent pairs below.
            && !options.filter.is_some_and(|filter| filter.all_or_none())
            && options.recursive
        {
            let mut rows = self.combined_rows_limited(
                result,
                parents,
                options.paths,
                options.renames,
                options.similarity,
            )?;
            if let Some(filter) = options.filter {
                rows.retain(|row| row.statuses().all(|status| filter.matches(status)));
            }
            if let Some(id) = options.find_object {
                rows.retain(|row| {
                    row.parents
                        .iter()
                        .chain([&row.result])
                        .flatten()
                        .any(|e| e.id == id)
                });
            }
            return Ok(rows);
        }
        if !(2..=32).contains(&parents.len()) {
            return Err(crate::Error::UnsupportedCapability(
                "combined diff needs two to 32 parents",
            ));
        }
        if options.similarity.active() {
            return Err(crate::Error::UnsupportedCapability(
                "combined copy and rewrite detection",
            ));
        }
        let mut common = std::collections::BTreeMap::<Vec<u8>, CombinedRow>::new();
        for (index, parent) in parents.iter().enumerate() {
            let diff = self.diff_tree(
                TreeDiffInput::Trees(parent, result),
                &TreeDiffOptions {
                    find_object: None,
                    stats: false,
                    ..*options
                },
            )?;
            for row in diff.rows {
                let old = row
                    .old
                    .map(|e| e.entry(row.from.as_deref().unwrap_or(&row.path)));
                if index == 0 {
                    let result = row.new.map(|e| e.entry(&row.path));
                    common.insert(
                        row.path,
                        CombinedRow {
                            parents: vec![old],
                            result,
                        },
                    );
                } else if let Some(record) = common.get_mut(&row.path) {
                    record.parents.push(old);
                }
            }
            common.retain(|_, row| row.parents.len() == index + 1);
            if common.is_empty() {
                break;
            }
        }
        Ok(common
            .into_values()
            .filter(|row| {
                options.find_object.is_none_or(|id| {
                    row.parents
                        .iter()
                        .chain([&row.result])
                        .flatten()
                        .any(|e| e.id == id)
                })
            })
            .collect())
    }

    /// Intersect changed leaves across parents without expanding unchanged
    /// subtrees. Keep the original parent order for raw records and hunks.
    pub fn combined_rows(
        &self,
        result: &crate::BStr,
        parents: &[&crate::BStr],
        paths: &[Vec<u8>],
        renames: Option<u8>,
    ) -> Result<Vec<CombinedRow>, crate::Error> {
        self.combined_rows_limited(result, parents, paths, renames, Default::default())
    }

    fn combined_rows_limited(
        &self,
        result: &crate::BStr,
        parents: &[&crate::BStr],
        paths: &[Vec<u8>],
        renames: Option<u8>,
        mut similarity: crate::SimilarityOptions,
    ) -> Result<Vec<CombinedRow>, crate::Error> {
        similarity.configure_limit(self)?;
        let maximum = similarity
            .rename_limit
            .unwrap_or(crate::rename::DEFAULT_DIFF_LIMIT);
        if !(2..=32).contains(&parents.len()) {
            return Err(crate::Error::UnsupportedCapability(
                "combined diff needs two to 32 parents",
            ));
        }
        let specs = crate::pathspec::Pathspecs::with_attributes(&self.inner, paths)?;
        let mut walk = crate::history_filter::TreeChanges::new_bounded(self)?;
        let hash = self.object_hash();
        let resolve_id = |walk: &mut crate::history_filter::TreeChanges,
                          rev: &crate::BStr|
         -> Result<crate::ObjectId, crate::Error> {
            if let Ok(id) = crate::ObjectId::from_hex(rev.as_ref())
                && id.kind() == hash
            {
                return Ok(id);
            }
            walk.objects.resolve_revision(self, rev)
        };
        let result_id = resolve_id(&mut walk, result)?;
        let mut parent_ids = Vec::with_capacity(parents.len());
        for parent in parents {
            parent_ids.push(resolve_id(&mut walk, parent)?);
        }
        if parent_ids.len() == 2 && paths.is_empty() {
            let result_tree = walk.objects.tree_id(result_id, hash)?;
            let left_tree = walk.objects.tree_id(parent_ids[0], hash)?;
            let right_tree = walk.objects.tree_id(parent_ids[1], hash)?;
            let rows = intersect_pair(&mut walk, [left_tree, right_tree, result_tree])?;
            let needs_rename_fallback = renames.is_some()
                && rows
                    .iter()
                    .any(|row| row.result.is_none() || row.parents.iter().any(Option::is_none));
            if !needs_rename_fallback {
                return Ok(rows);
            }
        }
        self.intersect_trees(
            &mut walk,
            result_id,
            parent_ids.into_iter().map(Ok),
            &specs,
            renames,
            maximum,
        )
    }

    fn intersect_trees(
        &self,
        walk: &mut crate::history_filter::TreeChanges,
        result: crate::ObjectId,
        parents: impl Iterator<Item = Result<crate::ObjectId, crate::Error>>,
        specs: &crate::pathspec::Pathspecs<'_>,
        renames: Option<u8>,
        maximum: usize,
    ) -> Result<Vec<CombinedRow>, crate::Error> {
        let hash = self.object_hash();
        let tree = walk.objects.tree_id(result, hash)?;
        let mut common = std::collections::BTreeMap::<Vec<u8>, CombinedRow>::new();
        for (index, parent) in parents.enumerate() {
            let before = walk.objects.tree_id(parent?, hash)?;
            if before == tree {
                return Ok(Vec::new());
            }
            if index > 0 && intersect_parent(walk, before, &mut common, renames.is_some())? {
                if common.is_empty() {
                    break;
                }
                continue;
            }
            let mut changes = walk.between_with(Some(before), tree, specs)?;
            if let Some(threshold) = renames {
                // Rename pairing precedes intersection. A moved path can
                // otherwise look like an entire added file on one side.
                let removed = changes
                    .values()
                    .filter(|c| c.after.is_none())
                    .filter_map(|c| c.before.as_ref())
                    .collect::<Vec<_>>();
                let added = changes
                    .values()
                    .filter(|c| c.before.is_none())
                    .filter_map(|c| c.after.as_ref())
                    .collect::<Vec<_>>();
                let pairs = crate::rename::detect_limited(
                    &removed,
                    &added,
                    threshold,
                    crate::rename::Mode::Renames,
                    &mut crate::rename::Limit::new(maximum),
                    |entry| crate::diff::diff_blob(&mut walk.objects, entry).map(|blob| blob.data),
                )?;
                for (to, rename) in pairs {
                    let source = changes.remove(&rename.from).and_then(|c| c.before);
                    if let Some(row) = changes.get_mut(&to) {
                        row.before = source;
                    }
                }
            }
            for (path, change) in changes {
                if index == 0 {
                    common.insert(
                        path,
                        CombinedRow {
                            parents: vec![change.before],
                            result: change.after,
                        },
                    );
                } else if let Some(row) = common.get_mut(&path) {
                    row.parents.push(change.before);
                }
            }
            common.retain(|_, row| row.parents.len() == index + 1);
            if common.is_empty() {
                break;
            }
        }
        Ok(common.into_values().collect())
    }

    /// Combined output counts first-parent changes even when only a subset
    /// of the paths changed relative to every parent.
    pub fn combined_first_parent_stats(
        &self,
        first: &crate::BStr,
        result: &crate::BStr,
        options: &crate::diff_plumbing::TreeDiffOptions<'_>,
    ) -> Result<Vec<crate::log_show::FileStat>, crate::Error> {
        use crate::{
            diff_plumbing::{TreeDiffInput, TreeDiffOptions},
            log_show::HistoryDiff,
        };
        options.similarity.combined_comparisons(|| {
            if options.filter.is_none()
                && !options.show_trees
                && options.max_depth.is_none()
                && options.find_object.is_none()
                && options.similarity.rename_limit.is_none()
                && !options.similarity.active()
            {
                return Ok(self
                    .diff_with_options(
                        crate::DiffSource::Trees(first, result),
                        options.paths,
                        HistoryDiff::Stat,
                        options.renames,
                    )?
                    .1
                    .stats);
            }
            let diff = self.diff_tree(
                TreeDiffInput::Trees(first, result),
                &TreeDiffOptions {
                    stats: false,
                    ..*options
                },
            )?;
            Ok(self
                .pair_diff(&diff.rows, HistoryDiff::Stat, Default::default())?
                .stats)
        })
    }

    /// Git displays the first-parent stat before the dense combined patch.
    pub fn combined_history_diff(
        &self,
        entry: &crate::log_show::HistoryEntry,
        selection: &crate::log_show::ShowDiff<'_>,
        abbreviation: Option<usize>,
    ) -> Result<crate::log_show::CommitDiff, crate::Error> {
        use crate::{
            BStr,
            diff_plumbing::TreeDiffOptions,
            log_show::{CommitDiff, HistoryDiff},
        };
        let style = selection.style;
        let options = TreeDiffOptions {
            recursive: true,
            paths: selection.paths,
            renames: selection.similarity.history_threshold(),
            similarity: selection.similarity,
            filter: selection.filter,
            ..Default::default()
        };
        let mut diff = CommitDiff::default();
        if matches!(style, HistoryDiff::Stat | HistoryDiff::StatPatch) {
            let id = entry.id.to_string();
            let result = BStr::new(id.as_bytes());
            let first_id = entry
                .display_parents
                .first()
                .ok_or(crate::Error::UnsupportedCapability("missing merge parent"))?
                .to_string();
            let first = BStr::new(first_id.as_bytes());
            diff.stats = self.combined_first_parent_stats(first, result, &options)?;
        }
        let needs_rows = matches!(
            style,
            HistoryDiff::NameOnly
                | HistoryDiff::NameStatus
                | HistoryDiff::Patch
                | HistoryDiff::StatPatch
        );
        if needs_rows {
            let fast_eligible = !options.similarity.active()
                && !options.filter.is_some_and(|filter| filter.all_or_none())
                && (2..=32).contains(&entry.display_parents.len());
            let (rows, mut warm_walk) = if fast_eligible {
                let mut similarity = options.similarity;
                similarity.configure_limit(self)?;
                let maximum = similarity
                    .rename_limit
                    .unwrap_or(crate::rename::DEFAULT_DIFF_LIMIT);
                let specs =
                    crate::pathspec::Pathspecs::with_attributes(&self.inner, options.paths)?;
                let mut walk = crate::history_filter::TreeChanges::new_bounded(self)?;
                let hash = self.object_hash();
                let mut rows = if entry.display_parents.len() == 2 && options.paths.is_empty() {
                    let result_tree = crate::log_show::Commit::parse(&entry.data, hash)?.tree;
                    let left_tree = walk.objects.tree_id(entry.display_parents[0], hash)?;
                    let right_tree = walk.objects.tree_id(entry.display_parents[1], hash)?;
                    let fast = intersect_pair(&mut walk, [left_tree, right_tree, result_tree])?;
                    let needs_rename_fallback = options.renames.is_some()
                        && fast.iter().any(|row| {
                            row.result.is_none() || row.parents.iter().any(Option::is_none)
                        });
                    if needs_rename_fallback {
                        similarity.combined_comparisons(|| {
                            self.intersect_trees(
                                &mut walk,
                                entry.id,
                                entry.display_parents.iter().copied().map(Ok),
                                &specs,
                                options.renames,
                                maximum,
                            )
                        })?
                    } else {
                        fast
                    }
                } else {
                    similarity.combined_comparisons(|| {
                        self.intersect_trees(
                            &mut walk,
                            entry.id,
                            entry.display_parents.iter().copied().map(Ok),
                            &specs,
                            options.renames,
                            maximum,
                        )
                    })?
                };
                if let Some(filter) = options.filter {
                    rows.retain(|row| row.statuses().all(|status| filter.matches(status)));
                }
                (rows, Some(walk))
            } else {
                let id = entry.id.to_string();
                let result = BStr::new(id.as_bytes());
                let ids: Vec<_> = entry
                    .display_parents
                    .iter()
                    .map(ToString::to_string)
                    .collect();
                let parents: Vec<_> = ids.iter().map(|s| BStr::new(s.as_bytes())).collect();
                (
                    self.combined_rows_with_options(result, &parents, &options)?,
                    None,
                )
            };
            if matches!(style, HistoryDiff::NameOnly | HistoryDiff::NameStatus) {
                diff.combined = Some(
                    rows.iter()
                        .map(|row| (row.path().to_vec(), row.statuses().collect()))
                        .collect(),
                );
            }
            if matches!(style, HistoryDiff::Patch | HistoryDiff::StatPatch) {
                diff.combined = Some(Vec::new());
                let content = crate::diff_options::ContentDiff {
                    abbreviation: Some(abbreviation.unwrap_or(7)),
                    ..Default::default()
                };
                diff.patch = match warm_walk.as_mut() {
                    Some(walk) => {
                        self.combined_patch_with_objects(&mut walk.objects, &rows, true, &content)?
                    }
                    None => self.combined_patch(&rows, true, &content)?,
                };
            }
        }
        Ok(diff)
    }

    /// Combined diff of a result commit against two or more parents, as in
    /// `git diff <merge> <parent>...`. Only paths that differ from every
    /// parent are shown; `dense` selects `--cc`.
    pub fn combined_tree_diff(
        &self,
        result: &crate::BStr,
        parents: &[&crate::BStr],
        paths: &[Vec<u8>],
        dense: bool,
        content: &crate::diff_options::ContentDiff,
    ) -> Result<Vec<u8>, crate::Error> {
        let rows = self.combined_rows(result, parents, paths, None)?;
        self.combined_patch(&rows, dense, content)
    }

    /// Render already intersected paths, sharing the selection with name
    /// and raw output and keeping parent columns in commit order.
    pub fn combined_patch(
        &self,
        rows: &[CombinedRow],
        dense: bool,
        content: &crate::diff_options::ContentDiff,
    ) -> Result<Vec<u8>, crate::Error> {
        if rows.is_empty() {
            return Ok(Vec::new());
        }
        let mut objects = crate::inspection::InspectionObjects::new(self, &self.common_anchor()?)?;
        self.combined_patch_with_objects(&mut objects, rows, dense, content)
    }

    fn combined_patch_with_objects(
        &self,
        objects: &mut crate::inspection::InspectionObjects,
        rows: &[CombinedRow],
        dense: bool,
        content: &crate::diff_options::ContentDiff,
    ) -> Result<Vec<u8>, crate::Error> {
        use std::io::Write;
        if rows.is_empty() {
            return Ok(Vec::new());
        }
        let indent = content
            .indent_heuristic
            .or(self.config_bool("diff.indentheuristic")?)
            .unwrap_or(true);
        let algorithm = content
            .algorithm
            .or_else(|| {
                self.config_value("diff.algorithm")
                    .and_then(|name| DiffAlgorithm::parse(name).ok())
            })
            .unwrap_or_default();
        let expected_abbrevs = rows.len().saturating_mul(3).max(1);
        let mut abbreviations = self.abbreviations_for(
            if content.auto_abbrev {
                None
            } else {
                Some(content.abbreviation.unwrap_or(usize::MAX))
            },
            Some(expected_abbrevs),
        )?;
        let null = crate::ObjectId::null(self.object_hash());
        let mut attributes = crate::diff_options::heading::Headings::new(
            self,
            content.textconv_drivers,
            content.config_settings,
            Vec::new(),
            false,
        );
        let mut out = Vec::new();
        for row in rows {
            if row
                .parents
                .iter()
                .chain([&row.result])
                .flatten()
                .any(|entry| entry.mode == 0o040000)
            {
                return Err(crate::Error::UnsupportedCapability(
                    "combined patch for tree entries",
                ));
            }
            let path = row.path();
            let current = row.result.as_ref();
            let sides = &row.parents;
            let all_missing = sides.iter().all(Option::is_none);
            let deleted = current.is_none();
            let mut data = Vec::with_capacity(sides.len());
            for side in sides {
                data.push(match side {
                    Some(entry) => crate::diff::diff_blob(objects, entry)?.data,
                    None => Vec::new(),
                });
            }
            let result_data = match current {
                Some(entry) => crate::diff::diff_blob(objects, entry)?.data,
                None => Vec::new(),
            };
            let binary = attributes.for_path(path)?.binary.unwrap_or_else(|| {
                data.iter()
                    .any(|side| content.is_binary(side, &result_data))
            });
            let combined_sides: Vec<_> = data.iter().map(|data| CombinedSide { data }).collect();
            let hunks = if binary {
                Vec::new()
            } else {
                combined_hunks_with_indent(
                    &combined_sides,
                    &result_data,
                    dense,
                    content.context,
                    algorithm,
                    indent,
                )
            };
            let mode_changed = match current {
                Some(entry) => sides
                    .iter()
                    .any(|side| side.as_ref().map_or(0, |e| e.mode) != entry.mode),
                None => true,
            };
            if dense && !binary && hunks.is_empty() && !mode_changed {
                continue;
            }
            out.extend_from_slice(if dense {
                b"diff --cc ".as_slice()
            } else {
                b"diff --combined "
            });
            out.extend_from_slice(&crate::diff::patch_path(b"", path));
            out.push(b'\n');
            let ids = sides
                .iter()
                .map(|side| abbreviations.diff_id(side.as_ref().map_or(null, |entry| entry.id)))
                .collect::<Result<Vec<_>, _>>()?
                .join(",");
            writeln!(
                out,
                "index {ids}..{}",
                abbreviations.diff_id(current.map_or(null, |entry| entry.id))?
            )?;
            if all_missing && let Some(entry) = current {
                writeln!(out, "new file mode {:06o}", entry.mode)?;
            } else if deleted {
                let modes = sides
                    .iter()
                    .map(|side| format!("{:06o}", side.as_ref().map_or(0, |entry| entry.mode)))
                    .collect::<Vec<_>>()
                    .join(",");
                writeln!(out, "deleted file mode {modes}")?;
            } else if let Some(entry) = current
                && mode_changed
            {
                let modes = sides
                    .iter()
                    .map(|side| format!("{:06o}", side.as_ref().map_or(0, |e| e.mode)))
                    .collect::<Vec<_>>()
                    .join(",");
                writeln!(out, "mode {modes}..{:06o}", entry.mode)?;
            }
            if binary {
                out.extend_from_slice(b"Binary files differ\n");
                continue;
            }
            if all_missing {
                out.extend_from_slice(b"--- /dev/null\n");
            } else {
                out.extend_from_slice(b"--- ");
                out.extend_from_slice(&crate::diff::patch_path(content.prefixes[0], path));
                out.push(b'\n');
            }
            if deleted {
                out.extend_from_slice(b"+++ /dev/null\n");
            } else {
                out.extend_from_slice(b"+++ ");
                out.extend_from_slice(&crate::diff::patch_path(content.prefixes[1], path));
                out.push(b'\n');
            }
            out.extend_from_slice(&hunks);
        }
        Ok(out)
    }

    /// First-parent diffstat for combined merge revisions (`diff --cc --stat <merge> <p1> <p2>...`).
    pub fn combined_tree_stats(
        &self,
        result: &crate::BStr,
        parents: &[&crate::BStr],
        paths: &[Vec<u8>],
        content: &crate::diff_options::ContentDiff,
    ) -> Result<Vec<crate::log_show::FileStat>, crate::Error> {
        use std::collections::{BTreeMap, BTreeSet};

        if parents.len() < 2 || parents.len() > 32 {
            return Err(crate::Error::UnsupportedCapability(
                "combined diff needs two to 32 parents",
            ));
        }
        crate::diff::validate_literal_paths(paths)?;
        let common = self.common_anchor()?;
        let tree =
            |revision: &crate::BStr| -> Result<BTreeMap<Vec<u8>, crate::IndexEntry>, crate::Error> {
                let id = self.resolve(revision)?;
                Ok(self
                    .tree_entries_at(&common, id)?
                    .into_iter()
                    .map(|entry| (entry.path.clone(), entry))
                    .collect())
            };
        let result_tree = tree(result)?;
        let parent_trees = parents
            .iter()
            .map(|parent| tree(parent))
            .collect::<Result<Vec<_>, _>>()?;
        let selected = |path: &[u8]| {
            paths.is_empty()
                || paths
                    .iter()
                    .any(|spec| crate::log_show::matches_path(spec, path))
        };
        let all: BTreeSet<&Vec<u8>> = result_tree
            .keys()
            .chain(parent_trees.iter().flat_map(|parent| parent.keys()))
            .filter(|path| selected(path))
            .collect();
        let mut objects = crate::inspection::InspectionObjects::new(self, &common)?;
        let mut stats = Vec::new();
        for path in all {
            let current = result_tree.get(path);
            let sides: Vec<_> = parent_trees.iter().map(|parent| parent.get(path)).collect();
            if sides
                .iter()
                .any(|side| side.map(|e| (e.mode, e.id)) == current.map(|e| (e.mode, e.id)))
            {
                continue;
            }
            let old = match sides[0] {
                Some(entry) => crate::diff::diff_blob(&mut objects, entry)?.data,
                None => Vec::new(),
            };
            let new = match current {
                Some(entry) => crate::diff::diff_blob(&mut objects, entry)?.data,
                None => Vec::new(),
            };
            stats.push(compute_file_stat(path.clone(), None, &old, &new, content));
        }
        Ok(stats)
    }

    /// Compute diffstat rows for index/worktree diffs when unmerged entries are present.
    pub fn unmerged_diff_stats(
        &self,
        source: crate::DiffSource<'_>,
        paths: &[Vec<u8>],
        request: &crate::DiffRequest<'_>,
    ) -> Result<UnmergedDiffStats, crate::Error> {
        use std::collections::BTreeMap;

        let none_request = crate::DiffRequest {
            style: crate::log_show::HistoryDiff::None,
            raw: false,
            check: false,
            ..*request
        };
        let listing = self.diff_report(source, paths, &none_request)?;
        if listing.entries.is_empty() {
            return Ok(UnmergedDiffStats {
                rows: Vec::new(),
                different: listing.different,
            });
        }
        let common = self.common_anchor()?;
        let mut objects = crate::inspection::InspectionObjects::new(self, &common)?;
        let index = self.index_entries()?;
        let mut stage0 = BTreeMap::<Vec<u8>, &crate::IndexEntry>::new();
        let mut stages = BTreeMap::<Vec<u8>, [Option<&crate::IndexEntry>; 3]>::new();
        for entry in &index {
            if entry.stage == 0 {
                if !entry.intent_to_add {
                    stage0.insert(entry.path.clone(), entry);
                }
            } else if let Some(slot) = stages
                .entry(entry.path.clone())
                .or_default()
                .get_mut(entry.stage.saturating_sub(1) as usize)
            {
                *slot = Some(entry);
            }
        }

        let worktree_mode = matches!(source, crate::DiffSource::IndexToWorktree);
        let baseline: BTreeMap<Vec<u8>, crate::IndexEntry> = match source {
            crate::DiffSource::HeadToIndex => match self.resolve(crate::BStr::new(b"HEAD")) {
                Ok(id) => self
                    .tree_entries_at(&common, id)?
                    .into_iter()
                    .map(|entry| (entry.path.clone(), entry))
                    .collect(),
                Err(_) => BTreeMap::new(),
            },
            crate::DiffSource::TreeToIndex(rev) => {
                let id = self.resolve(rev)?;
                self.tree_entries_at(&common, id)?
                    .into_iter()
                    .map(|entry| (entry.path.clone(), entry))
                    .collect()
            }
            crate::DiffSource::IndexToWorktree => BTreeMap::new(),
            _ => {
                return Err(crate::Error::UnsupportedCapability(
                    "unmerged diffstat for non-index source",
                ));
            }
        };

        let worktree = if worktree_mode {
            Some(self.worktree_anchor()?)
        } else {
            None
        };
        let mut wt_reader = if let Some(root) = &worktree {
            Some(crate::diff::WorktreeRead::new(
                self,
                root,
                &common,
                &index,
                std::iter::empty(),
            )?)
        } else {
            None
        };
        let mut gitlink_probe = if worktree_mode {
            Some(crate::submodule::worktree::GitlinkProbe::new(self, 0)?)
        } else {
            None
        };

        let full_path = |shown: &[u8]| -> Vec<u8> {
            if request.relative.is_empty() {
                shown.to_vec()
            } else {
                [request.relative, b"/", shown].concat()
            }
        };

        let mut rows = Vec::new();
        for change in &listing.entries {
            let repo_path = full_path(&change.path);
            if change.code == b'U' {
                rows.push(UnmergedStatRow {
                    path: change.path.clone(),
                    from: None,
                    unmerged: true,
                    stat: None,
                });
                if worktree_mode
                    && let Some(ours) = stages.get(&repo_path).and_then(|s| s[1])
                    && let Some(root) = &worktree
                {
                    let old_blob = crate::diff::diff_blob(&mut objects, ours)?;
                    let wt_data = read_worktree_bytes(root, &repo_path)?;
                    if let Some((wt_mode, wt_bytes)) = wt_data {
                        if wt_mode != ours.mode || wt_bytes != old_blob.data {
                            let stat = compute_file_stat(
                                change.path.clone(),
                                None,
                                &old_blob.data,
                                &wt_bytes,
                                &request.content,
                            );
                            rows.push(UnmergedStatRow {
                                path: change.path.clone(),
                                from: None,
                                unmerged: false,
                                stat: Some(stat),
                            });
                        }
                    } else {
                        let stat = compute_file_stat(
                            change.path.clone(),
                            None,
                            &old_blob.data,
                            &[],
                            &request.content,
                        );
                        rows.push(UnmergedStatRow {
                            path: change.path.clone(),
                            from: None,
                            unmerged: false,
                            stat: Some(stat),
                        });
                    }
                }
                continue;
            }
            let from_repo = change
                .rename
                .as_ref()
                .map(|r| full_path(&r.from))
                .unwrap_or_else(|| repo_path.clone());
            let from_shown = change.rename.as_ref().map(|r| r.from.clone());
            if worktree_mode {
                let old_entry = stage0.get(&from_repo).copied();
                let old_blob = old_entry
                    .map(|entry| crate::diff::diff_blob(&mut objects, entry))
                    .transpose()?;
                let old_bytes = old_blob.as_ref().map_or(&[][..], |v| v.data.as_slice());
                let (new_bytes, same_gitlink) = if let Some(entry) = old_entry
                    && entry.mode == 0o160000
                {
                    let mut same = false;
                    let bytes = if let Some(probe) = gitlink_probe.as_mut() {
                        let ignore = probe.ignore_for(
                            &repo_path,
                            request.ignore_submodules,
                            crate::submodule::IgnoreSubmodules::Untracked,
                        )?;
                        match probe.observe(&repo_path, ignore)? {
                            crate::submodule::worktree::GitlinkObservation::Populated(state) => {
                                same = state.head == entry.id;
                                format!("Subproject commit {}\n", state.head).into_bytes()
                            }
                            crate::submodule::worktree::GitlinkObservation::Missing => Vec::new(),
                            _ => old_bytes.to_vec(),
                        }
                    } else {
                        old_bytes.to_vec()
                    };
                    (bytes, same)
                } else if let Some(reader) = wt_reader.as_mut()
                    && let Some(entry) = old_entry
                {
                    let bytes = match reader.change(entry)? {
                        Some((_, Some(version))) => version.data,
                        Some((_, None)) => Vec::new(),
                        None => old_bytes.to_vec(),
                    };
                    (bytes, false)
                } else if let Some(root) = &worktree {
                    (
                        read_worktree_bytes(root, &repo_path)?
                            .map(|(_, data)| data)
                            .unwrap_or_default(),
                        false,
                    )
                } else {
                    (Vec::new(), false)
                };
                let mut stat = compute_file_stat(
                    change.path.clone(),
                    from_shown.clone(),
                    old_bytes,
                    &new_bytes,
                    &request.content,
                );
                if same_gitlink {
                    stat.insertions = 0;
                    stat.deletions = 0;
                }
                rows.push(UnmergedStatRow {
                    path: change.path.clone(),
                    from: from_shown,
                    unmerged: false,
                    stat: Some(stat),
                });
            } else {
                let old_entry = baseline.get(&from_repo).filter(|_| change.code != b'A');
                let new_entry = stage0
                    .get(&repo_path)
                    .copied()
                    .filter(|_| change.code != b'D');
                let old_blob = old_entry
                    .map(|entry| crate::diff::diff_blob(&mut objects, entry))
                    .transpose()?;
                let new_blob = new_entry
                    .map(|entry| crate::diff::diff_blob(&mut objects, entry))
                    .transpose()?;
                let old_bytes = old_blob.as_ref().map_or(&[][..], |v| v.data.as_slice());
                let new_bytes = new_blob.as_ref().map_or(&[][..], |v| v.data.as_slice());
                let stat = compute_file_stat(
                    change.path.clone(),
                    from_shown.clone(),
                    old_bytes,
                    new_bytes,
                    &request.content,
                );
                rows.push(UnmergedStatRow {
                    path: change.path.clone(),
                    from: from_shown,
                    unmerged: false,
                    stat: Some(stat),
                });
            }
        }
        Ok(UnmergedDiffStats {
            rows,
            different: listing.different,
        })
    }
}

/// One row of a diffstat output that may include unmerged entries.
#[derive(Clone)]
pub struct UnmergedStatRow {
    pub path: Vec<u8>,
    pub from: Option<Vec<u8>>,
    pub unmerged: bool,
    pub stat: Option<crate::log_show::FileStat>,
}

/// Diffstat result for index/worktree diffs containing unmerged entries.
#[derive(Clone)]
pub struct UnmergedDiffStats {
    pub rows: Vec<UnmergedStatRow>,
    pub different: bool,
}

fn compute_file_stat(
    path: Vec<u8>,
    from: Option<Vec<u8>>,
    old: &[u8],
    new: &[u8],
    content: &crate::diff_options::ContentDiff,
) -> crate::log_show::FileStat {
    let binary = content.is_binary(old, new);
    let mut row = crate::log_show::FileStat {
        path,
        from,
        insertions: 0,
        deletions: 0,
        binary_sizes: binary.then_some((old.len(), new.len())),
        unchanged_binary: binary && old == new,
    };
    if !binary && old != new {
        let text = crate::diff_options::TextChanges::new(old, new, content);
        text.count(&mut row);
    }
    row
}

fn read_worktree_bytes(
    root: &crate::fsx::Anchor,
    path: &[u8],
) -> Result<Option<(u32, Vec<u8>)>, crate::Error> {
    use std::io::Read;

    let Some(meta) = root.lstat(path).map_err(crate::store::Error::from)? else {
        return Ok(None);
    };
    match meta.kind {
        crate::fsx::Kind::Symlink => {
            let target = root.read_link(path).map_err(crate::store::Error::from)?;
            Ok(Some((0o120000, target)))
        }
        crate::fsx::Kind::File { executable } => {
            let (mut file, _) = root.open_read(path).map_err(crate::store::Error::from)?;
            let mut data = Vec::with_capacity(usize::try_from(meta.len).unwrap_or(0));
            file.read_to_end(&mut data)?;
            let mode = if executable { 0o100755 } else { 0o100644 };
            Ok(Some((mode, data)))
        }
        _ => Ok(None),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn conflict_markers_render_like_git() {
        let ours = b"1\nX\nQ\nZ\n5\n";
        let theirs = b"1\nX\nQ\nY\n5\n";
        let result = b"1\nX\nQ\n<<<<<<< HEAD\nZ\n=======\nY\n>>>>>>> side\n5\n";
        let hunks = combined_hunks(
            &[CombinedSide { data: ours }, CombinedSide { data: theirs }],
            result,
            true,
            3,
            DiffAlgorithm::Myers,
        );
        assert_eq!(
            String::from_utf8_lossy(&hunks),
            "@@@ -1,5 -1,5 +1,9 @@@\n  1\n  X\n  Q\n++<<<<<<< HEAD\n +Z\n++=======\n+ Y\n++>>>>>>> side\n  5\n"
        );
    }

    #[test]
    fn dense_form_drops_hunks_taken_from_one_parent() {
        let ours = b"a\nb\nc\n";
        let theirs = b"a\nB\nc\n";
        let result = b"a\nB\nc\n";
        let sides = [CombinedSide { data: ours }, CombinedSide { data: theirs }];
        assert!(combined_hunks(&sides, result, true, 3, DiffAlgorithm::Myers).is_empty());
        assert!(!combined_hunks(&sides, result, false, 3, DiffAlgorithm::Myers).is_empty());
    }
}
