//! Three-way merge decisions and line edits over native bytes. No I/O.

use alloc::{collections::BTreeSet, vec, vec::Vec};
use core::ops::Range;

use crate::oid::Oid;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Entry {
    pub mode: u32,
    pub oid: Oid,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Stages {
    pub base: Option<Entry>,
    pub ours: Option<Entry>,
    pub theirs: Option<Entry>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum EntryPlan {
    Resolved(Option<Entry>),
    /// Both sides have a regular file. Resolve content separately with this mode.
    MergeBlob {
        mode: u32,
        stages: Stages,
    },
    Unmerged(Stages),
}

/// The low three bits report ours=theirs, base=ours, and base=theirs.
/// Return codes select ours (0), theirs (1), or a two-sided change (2).
pub fn select_entry(relations: u8) -> u8 {
    if relations & 1 != 0 {
        0
    } else if relations & 2 != 0 {
        1
    } else if relations & 4 != 0 {
        0
    } else {
        2
    }
}

pub fn resolve_entry(stages: Stages) -> EntryPlan {
    let Stages { base, ours, theirs } = stages;
    let relations =
        u8::from(ours == theirs) | (u8::from(base == ours) << 1) | (u8::from(base == theirs) << 2);
    match select_entry(relations) {
        0 => return EntryPlan::Resolved(ours),
        1 => return EntryPlan::Resolved(theirs),
        _ => {}
    }
    if let (Some(ours), Some(theirs)) = (ours, theirs)
        && matches!(ours.mode, 0o100644 | 0o100755)
        && matches!(theirs.mode, 0o100644 | 0o100755)
        && base.is_none_or(|base| matches!(base.mode, 0o100644 | 0o100755))
    {
        let mode = if ours.mode == theirs.mode || base.is_some_and(|base| base.mode == theirs.mode)
        {
            ours.mode
        } else if base.is_some_and(|base| base.mode == ours.mode) {
            theirs.mode
        } else {
            return EntryPlan::Unmerged(stages);
        };
        if ours.oid == theirs.oid || base.is_some_and(|base| base.oid == theirs.oid) {
            return EntryPlan::Resolved(Some(Entry {
                mode,
                oid: ours.oid,
            }));
        }
        if base.is_some_and(|base| base.oid == ours.oid) {
            return EntryPlan::Resolved(Some(Entry {
                mode,
                oid: theirs.oid,
            }));
        }
        return EntryPlan::MergeBlob { mode, stages };
    }
    EntryPlan::Unmerged(stages)
}

/// Return each file path that also has descendants in the flat result.
pub fn file_directory_conflicts<'a>(paths: impl Iterator<Item = &'a [u8]>) -> BTreeSet<&'a [u8]> {
    let paths: BTreeSet<_> = paths.collect();
    paths
        .iter()
        .flat_map(|path| {
            path.iter()
                .enumerate()
                .filter_map(|(offset, byte)| (*byte == b'/').then_some(&path[..offset]))
        })
        .filter(|parent| paths.contains(parent))
        .collect()
}

#[derive(Debug, Eq, PartialEq)]
pub enum BlobPlan {
    Clean(Vec<u8>),
    Conflict(Vec<u8>),
    BinaryConflict,
}

#[derive(Debug, Clone, Copy, Eq, PartialEq)]
pub enum MergeError {
    LineMatrixLimit,
}

/// Git's binary heuristic examines the first 8,000 bytes.
pub fn binary_byte(byte: u8) -> bool {
    byte == 0
}

pub fn merge_blob(
    base: &[u8],
    ours: &[u8],
    theirs: &[u8],
    ours_label: &[u8],
    theirs_label: &[u8],
) -> Result<BlobPlan, MergeError> {
    merge_blob_with_marker_width(base, ours, theirs, ours_label, theirs_label, 7)
}

pub fn merge_blob_with_marker_width(
    base: &[u8],
    ours: &[u8],
    theirs: &[u8],
    ours_label: &[u8],
    theirs_label: &[u8],
    marker_width: usize,
) -> Result<BlobPlan, MergeError> {
    let marker_width = marker_width.clamp(1, 1024);
    if ours == theirs || theirs == base {
        return Ok(BlobPlan::Clean(ours.to_vec()));
    }
    if ours == base {
        return Ok(BlobPlan::Clean(theirs.to_vec()));
    }
    if [base, ours, theirs]
        .iter()
        .any(|data| data.iter().copied().take(8000).any(binary_byte))
    {
        return Ok(BlobPlan::BinaryConflict);
    }

    let base: Vec<_> = base.split_inclusive(|&byte| byte == b'\n').collect();
    let ours: Vec<_> = ours.split_inclusive(|&byte| byte == b'\n').collect();
    let theirs: Vec<_> = theirs.split_inclusive(|&byte| byte == b'\n').collect();
    let mut work = 0;
    let ours_edits = edits(&base, &ours, &mut work)?;
    let theirs_edits = edits(&base, &theirs, &mut work)?;
    let (mut oi, mut ti, mut position) = (0, 0, 0);
    let mut output = Vec::new();
    let mut conflict = false;
    while oi < ours_edits.len() || ti < theirs_edits.len() {
        let oe = ours_edits.get(oi);
        let te = theirs_edits.get(ti);
        match (oe, te) {
            (Some(o), Some(t)) if !before(o, t) && !before(t, o) => {
                let start = o.base.start.min(t.base.start);
                let mut end = o.base.end.max(t.base.end);
                let (os, ts) = (oi, ti);
                oi += 1;
                ti += 1;
                loop {
                    let previous = (oi, ti);
                    while let Some(edit) = ours_edits.get(oi).filter(|e| e.base.start < end) {
                        end = end.max(edit.base.end);
                        oi += 1;
                    }
                    while let Some(edit) = theirs_edits.get(ti).filter(|e| e.base.start < end) {
                        end = end.max(edit.base.end);
                        ti += 1;
                    }
                    if previous == (oi, ti) {
                        break;
                    }
                }
                append(&mut output, &base[position..start]);
                let left = render(&base, &ours, &ours_edits[os..oi], start..end);
                let right = render(&base, &theirs, &theirs_edits[ts..ti], start..end);
                if left == right {
                    append(&mut output, &left);
                } else {
                    conflict = true;
                    // Git's merge style places equal leading/trailing lines
                    // outside marker pairs, even when the base range overlapped.
                    let prefix = common_prefix(&left, &right);
                    let suffix = common_suffix(&left[prefix..], &right[prefix..]);
                    append(&mut output, &left[..prefix]);
                    marker(&mut output, b'<', marker_width, ours_label);
                    append(&mut output, &left[prefix..left.len() - suffix]);
                    marker(&mut output, b'=', marker_width, b"");
                    append(&mut output, &right[prefix..right.len() - suffix]);
                    marker(&mut output, b'>', marker_width, theirs_label);
                    append(&mut output, &left[left.len() - suffix..]);
                }
                position = end;
            }
            (Some(o), other) if other.is_none_or(|t| before(o, t)) => {
                append(&mut output, &base[position..o.base.start]);
                append(&mut output, &ours[o.side.clone()]);
                position = o.base.end;
                oi += 1;
            }
            (_, Some(t)) => {
                append(&mut output, &base[position..t.base.start]);
                append(&mut output, &theirs[t.side.clone()]);
                position = t.base.end;
                ti += 1;
            }
            _ => break,
        }
    }
    append(&mut output, &base[position..]);
    Ok(if conflict {
        BlobPlan::Conflict(output)
    } else {
        BlobPlan::Clean(output)
    })
}

struct Edit {
    base: Range<usize>,
    side: Range<usize>,
}

fn before(left: &Edit, right: &Edit) -> bool {
    left.base.end <= right.base.start
        && !(left.base.is_empty() && right.base.is_empty() && left.base.start == right.base.start)
}

fn common_prefix(left: &[&[u8]], right: &[&[u8]]) -> usize {
    left.iter().zip(right).take_while(|(a, b)| a == b).count()
}

fn common_suffix(left: &[&[u8]], right: &[&[u8]]) -> usize {
    left.iter()
        .rev()
        .zip(right.iter().rev())
        .take_while(|(a, b)| a == b)
        .count()
}

/// Compute deterministic base-coordinate edit runs from an LCS. Trim the
/// unchanged ends first and cap the matrix at 16 million cells (64 MiB).
fn edits(base: &[&[u8]], side: &[&[u8]], work: &mut usize) -> Result<Vec<Edit>, MergeError> {
    let prefix = common_prefix(base, side);
    let suffix = common_suffix(&base[prefix..], &side[prefix..]);
    let base = &base[prefix..base.len() - suffix];
    let side = &side[prefix..side.len() - suffix];
    if base.is_empty() || side.is_empty() {
        return Ok(if base.is_empty() && side.is_empty() {
            Vec::new()
        } else {
            vec![Edit {
                base: prefix..prefix + base.len(),
                side: prefix..prefix + side.len(),
            }]
        });
    }
    let width = side.len() + 1;
    let cells = (base.len() + 1).saturating_mul(width);
    if cells > 16_000_000 {
        return Err(MergeError::LineMatrixLimit);
    }
    let side_lines: BTreeSet<_> = side.iter().copied().collect();
    *work = work.saturating_add(side.len());
    let mut shared = false;
    for line in base {
        *work = work.saturating_add(1);
        if side_lines.contains(line) {
            shared = true;
            break;
        }
    }
    if !shared {
        return Ok(vec![Edit {
            base: prefix..prefix + base.len(),
            side: prefix..prefix + side.len(),
        }]);
    }
    let mut lengths = vec![0u32; cells];
    for i in (0..base.len()).rev() {
        for j in (0..side.len()).rev() {
            *work = work.saturating_add(1);
            lengths[i * width + j] = if base[i] == side[j] {
                lengths[(i + 1) * width + j + 1] + 1
            } else {
                lengths[(i + 1) * width + j].max(lengths[i * width + j + 1])
            };
        }
    }

    let mut edits = Vec::new();
    let (mut i, mut j) = (0, 0);
    while i < base.len() || j < side.len() {
        if i < base.len() && j < side.len() && base[i] == side[j] {
            i += 1;
            j += 1;
            continue;
        }
        let (start_i, start_j) = (i, j);
        while i < base.len() || j < side.len() {
            if i < base.len() && j < side.len() && base[i] == side[j] {
                break;
            }
            if j == side.len()
                || (i < base.len() && lengths[(i + 1) * width + j] >= lengths[i * width + j + 1])
            {
                i += 1;
            } else {
                j += 1;
            }
        }
        edits.push(Edit {
            base: prefix + start_i..prefix + i,
            side: prefix + start_j..prefix + j,
        });
    }
    Ok(edits)
}

fn render<'a>(
    base: &[&'a [u8]],
    side: &[&'a [u8]],
    edits: &[Edit],
    range: Range<usize>,
) -> Vec<&'a [u8]> {
    let mut position = range.start;
    let mut result = Vec::new();
    for edit in edits {
        result.extend_from_slice(&base[position..edit.base.start]);
        result.extend_from_slice(&side[edit.side.clone()]);
        position = edit.base.end;
    }
    result.extend_from_slice(&base[position..range.end]);
    result
}

fn append(output: &mut Vec<u8>, lines: &[&[u8]]) {
    for line in lines {
        output.extend_from_slice(line);
    }
}

fn marker(output: &mut Vec<u8>, marker: u8, width: usize, label: &[u8]) {
    if !output.is_empty() && !output.ends_with(b"\n") {
        output.push(b'\n');
    }
    output.resize(output.len() + width, marker);
    if !label.is_empty() {
        output.push(b' ');
        output.extend_from_slice(label);
    }
    output.push(b'\n');
}

#[cfg(test)]
mod audit_scaling_tests {
    use alloc::{format, vec::Vec};

    use super::edits;

    fn work(lines: usize) -> usize {
        let base = (0..lines)
            .map(|index| format!("base-{index}\n").into_bytes())
            .collect::<Vec<_>>();
        let side = (0..lines)
            .map(|index| format!("side-{index}\n").into_bytes())
            .collect::<Vec<_>>();
        let base = base.iter().map(Vec::as_slice).collect::<Vec<_>>();
        let side = side.iter().map(Vec::as_slice).collect::<Vec<_>>();
        let mut work = 0;
        let Ok(edits) = edits(&base, &side, &mut work) else {
            panic!("bounded line matrix exceeded its budget");
        };
        assert_eq!(edits.len(), 1);
        work
    }

    #[test]
    fn disjoint_line_sets_have_a_subquadratic_work_budget() {
        let small = work(10);
        let large = work(100);
        let huge = work(1_000);
        assert!(
            large <= small.saturating_mul(20),
            "10x disjoint lines performed {large} matrix visits after {small}"
        );
        assert!(
            huge <= large.saturating_mul(20),
            "10x disjoint lines performed {huge} matrix visits after {large}"
        );
    }
}
