//! Linear-space line merging for inputs beyond the kernel work budget and
//! for conflict refinement. Use the same histogram alignment (including
//! its bounded Myers fallback) as the repository diff engine.
use std::ops::Range;

use crate::diff_options::{DiffAlgorithm, line_ops};
use rgit_kernel::merge::{
    self, BlobOptions, BlobPlan, ConflictStyle, Favor, FileMerge, FileOptions, LineSpace,
    MergeError, MergeLabels,
};
use similar::DiffTag;

pub(in crate::write) fn blob(
    base: &[u8],
    ours: &[u8],
    theirs: &[u8],
    labels: MergeLabels<'_>,
    style: ConflictStyle,
    options: BlobOptions,
) -> Result<BlobPlan, MergeError> {
    match merge::merge_blob_styled_with_options(base, ours, theirs, labels, style, options) {
        Ok(BlobPlan::Conflict(_)) | Err(MergeError::LineWorkLimit) => {}
        other => return other,
    }
    let merged = combine(
        [base, ours, theirs],
        &FileOptions {
            labels: [labels.ours, labels.base, labels.theirs],
            style,
            favor: options.favor,
            marker_width: options.marker_width,
        },
        options.space,
        DiffAlgorithm::Histogram,
    );
    Ok(if merged.conflicts == 0 {
        BlobPlan::Clean(merged.output)
    } else {
        BlobPlan::Conflict(merged.output)
    })
}

pub(in crate::write) fn file(
    base: &[u8],
    ours: &[u8],
    theirs: &[u8],
    options: &FileOptions<'_>,
) -> Result<FileMerge, MergeError> {
    merge::merge_file(base, ours, theirs, options).or_else(|MergeError::LineWorkLimit| {
        Ok(combine(
            [base, ours, theirs],
            options,
            LineSpace::Exact,
            DiffAlgorithm::Myers,
        ))
    })
}

type Lines<'a> = &'a [&'a [u8]];

struct Edit {
    base: Range<usize>,
    side: Range<usize>,
}

fn edits(old: Lines<'_>, new: Lines<'_>, algorithm: DiffAlgorithm) -> Vec<Edit> {
    line_ops(old, new, algorithm)
        .into_iter()
        .filter(|op| op.tag() != DiffTag::Equal)
        .map(|op| Edit {
            base: op.old_range(),
            side: op.new_range(),
        })
        .collect()
}

// Half-open coordinates of an overlapping region in all three inputs.
struct Conflict {
    base: Range<usize>,
    left: Range<usize>,
    right: Range<usize>,
}

fn combine(
    input: [&[u8]; 3],
    options: &FileOptions<'_>,
    space: LineSpace,
    algorithm: DiffAlgorithm,
) -> FileMerge {
    let lines = input.map(|bytes| bytes.split_inclusive(|&b| b == b'\n').collect::<Vec<_>>());
    let normalized;
    let keys;
    let raw = lines.each_ref().map(Vec::as_slice);
    let [base, left, right] = if space == LineSpace::Exact {
        raw
    } else {
        normalized = raw.map(|side| {
            side.iter()
                .map(|line| merge::line_key(line, space))
                .collect::<Vec<_>>()
        });
        keys = normalized
            .each_ref()
            .map(|side| side.iter().map(Vec::as_slice).collect::<Vec<_>>());
        keys.each_ref().map(Vec::as_slice)
    };
    let mut a = edits(base, left, algorithm).into_iter().peekable();
    let mut b = edits(base, right, algorithm).into_iter().peekable();
    let mut writer = Writer {
        lines: raw,
        options,
        result: FileMerge {
            output: Vec::new(),
            conflicts: 0,
        },
        pending: None,
        cursor: 0,
    };
    let mut pos = [0; 3];
    while a.peek().is_some() || b.peek().is_some() {
        let start = a
            .peek()
            .into_iter()
            .chain(b.peek())
            .map(|e| e.base.start)
            .min()
            .unwrap_or(pos[0]);
        let gap = start - pos[0];
        pos = pos.map(|at| at + gap);
        let mut end = start;
        let mut next = pos;
        let mut changed = [false; 2];
        // Adjacent edits on opposite sides overlap. Extend until neither
        // script can touch the range, projecting its end onto both sides.
        loop {
            let mut more = false;
            for (i, script) in [&mut a, &mut b].into_iter().enumerate() {
                while let Some(e) = script.next_if(|e| e.base.start <= end) {
                    more = true;
                    changed[i] = true;
                    end = end.max(e.base.end);
                    next[i + 1] = e.side.end + (end - e.base.end);
                    next[2 - i] += end - next[0];
                    next[0] = end;
                }
            }
            if !more {
                break;
            }
        }
        let mut l = pos[1]..next[1];
        let mut r = pos[2]..next[2];
        if left[l.clone()] == right[r.clone()] {
            // Identical edits count as shared lines between conflicts.
        } else if !changed[0] || !changed[1] || options.favor != Favor::None {
            writer.flush(pos[1]);
            if !changed[0] || (changed[1] && options.favor == Favor::Theirs) {
                writer.append(2, r);
            } else {
                let union = changed[1] && options.favor == Favor::Union;
                writer.append(1, l);
                if union {
                    writer.append(2, r);
                }
            }
            writer.cursor = next[1];
        } else if options.style == ConflictStyle::Merge {
            for e in edits(&left[l.clone()], &right[r.clone()], algorithm) {
                writer.conflict(Conflict {
                    base: 0..0,
                    left: l.start + e.base.start..l.start + e.base.end,
                    right: r.start + e.side.start..r.start + e.side.end,
                });
            }
        } else {
            if options.style == ConflictStyle::Zdiff3 {
                while !l.is_empty() && !r.is_empty() && left[l.start] == right[r.start] {
                    l.start += 1;
                    r.start += 1;
                }
                while !l.is_empty() && !r.is_empty() && left[l.end - 1] == right[r.end - 1] {
                    l.end -= 1;
                    r.end -= 1;
                }
            }
            writer.conflict(Conflict {
                base: start..end,
                left: l,
                right: r,
            });
        }
        pos = next;
    }
    writer.flush(left.len());
    writer.result
}

struct Writer<'a> {
    lines: [Lines<'a>; 3],
    options: &'a FileOptions<'a>,
    result: FileMerge,
    pending: Option<Conflict>,
    cursor: usize,
}

impl Writer<'_> {
    fn append(&mut self, side: usize, range: Range<usize>) {
        for line in &self.lines[side][range] {
            self.result.output.extend_from_slice(line);
        }
    }

    fn conflict(&mut self, change: Conflict) {
        if self.options.style == ConflictStyle::Merge
            && let Some(last) = &mut self.pending
            && change.left.start - last.left.end <= 3
        {
            last.left.end = change.left.end;
            last.right.end = change.right.end;
            return;
        }
        self.flush(change.left.start);
        self.pending = Some(change);
    }

    fn flush(&mut self, until: usize) {
        if let Some(c) = self.pending.take() {
            self.result.conflicts += 1;
            let crlf = if self.lines[0].is_empty() {
                false
            } else if self.result.output.is_empty() {
                self.lines
                    .iter()
                    .all(|side| side.first().is_none_or(|s| s.ends_with(b"\r\n")))
            } else {
                self.result.output.ends_with(b"\r\n")
            };
            let [ours, base, theirs] = self.options.labels;
            self.marker(b'<', ours, crlf);
            self.cursor = c.left.end;
            self.append(1, c.left);
            if self.options.style != ConflictStyle::Merge {
                self.marker(b'|', base, crlf);
                self.append(0, c.base);
            }
            self.marker(b'=', b"", crlf);
            self.append(2, c.right);
            self.marker(b'>', theirs, crlf);
        }
        self.append(1, self.cursor..until);
        self.cursor = until;
    }

    fn marker(&mut self, byte: u8, label: &[u8], crlf: bool) {
        let out = &mut self.result.output;
        let ending = if crlf {
            b"\r\n".as_slice()
        } else {
            b"\n".as_slice()
        };
        if !out.is_empty() && !out.ends_with(b"\n") {
            out.extend_from_slice(ending);
        }
        out.resize(out.len() + self.options.marker_width.clamp(1, 1024), byte);
        if !label.is_empty() {
            out.push(b' ');
            out.extend_from_slice(label);
        }
        out.extend_from_slice(ending);
    }
}
