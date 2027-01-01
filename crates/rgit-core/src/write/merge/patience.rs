//! Align each side against the same ancestor with the diff engine's
//! patience algorithm. A line matched by both alignments separates edits.
//! The kernel still handles overlapping edits, markers and side selection.
use crate::diff_options::{DiffAlgorithm, line_ops};
use rgit_kernel::merge::{self, BlobOptions, BlobPlan, ConflictStyle, MergeError, MergeLabels};
use similar::DiffOp;

fn matches(base: &[&[u8]], side: &[&[u8]]) -> Vec<Option<usize>> {
    let mut positions = vec![None; base.len()];
    for op in line_ops(base, side, DiffAlgorithm::Patience) {
        if let DiffOp::Equal {
            old_index,
            new_index,
            len,
        } = op
        {
            for (i, slot) in positions[old_index..old_index + len].iter_mut().enumerate() {
                *slot = Some(new_index + i);
            }
        }
    }
    positions
}

pub(super) fn merge(
    inputs: [&[u8]; 3],
    labels: MergeLabels<'_>,
    style: ConflictStyle,
    options: BlobOptions,
) -> Result<BlobPlan, MergeError> {
    merge_with_cr(inputs, labels, style, options, false)
}

pub(super) fn merge_with_cr(
    inputs: [&[u8]; 3],
    labels: MergeLabels<'_>,
    style: ConflictStyle,
    options: BlobOptions,
    ignore_cr_at_eol: bool,
) -> Result<BlobPlan, MergeError> {
    let [base, ours, theirs] = inputs;
    if inputs
        .iter()
        .any(|data| data.iter().take(8000).copied().any(merge::binary_byte))
    {
        return super::lines::blob(base, ours, theirs, labels, style, options);
    }
    let lines = inputs.map(|data| data.split_inclusive(|&c| c == b'\n').collect::<Vec<_>>());
    let (left, right) = if options.space == merge::LineSpace::Exact && !ignore_cr_at_eol {
        (matches(&lines[0], &lines[1]), matches(&lines[0], &lines[2]))
    } else {
        let normalized = lines.each_ref().map(|side| {
            side.iter()
                .map(|line| super::lines::line_key_with_cr(line, options.space, ignore_cr_at_eol))
                .collect::<Vec<_>>()
        });
        let keys = normalized
            .each_ref()
            .map(|side| side.iter().map(Vec::as_slice).collect::<Vec<_>>());
        (matches(&keys[0], &keys[1]), matches(&keys[0], &keys[2]))
    };
    let mut start = [0; 3];
    let mut out = Vec::new();
    let mut conflict = false;
    let anchors = left
        .into_iter()
        .zip(right)
        .enumerate()
        .filter_map(|(i, (a, b))| Some([i, a?, b?]));
    for end in anchors.chain([lines.each_ref().map(Vec::len)]) {
        if start != end {
            let [old, a, b] = [0, 1, 2].map(|i| lines[i][start[i]..end[i]].concat());
            let plan = if ignore_cr_at_eol {
                super::lines::blob_with_algorithm_and_cr(
                    [&old, &a, &b],
                    labels,
                    style,
                    options,
                    Some(DiffAlgorithm::Histogram),
                    true,
                )?
            } else {
                super::lines::blob(&old, &a, &b, labels, style, options)?
            };
            match plan {
                BlobPlan::Clean(data) => out.extend(data),
                BlobPlan::Conflict(data) => {
                    conflict = true;
                    out.extend(data);
                }
                BlobPlan::BinaryConflict => return Ok(BlobPlan::BinaryConflict),
            }
        }
        if let Some(line) = lines[1].get(end[1]) {
            out.extend_from_slice(line);
        }
        start = end.map(|i| i + 1);
    }
    Ok(if conflict {
        BlobPlan::Conflict(out)
    } else {
        BlobPlan::Clean(out)
    })
}
