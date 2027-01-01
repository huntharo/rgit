//! Linear-space line merging for inputs beyond the kernel work budget and
//! for conflict refinement. Use the same histogram alignment (including
//! its bounded Myers fallback) as the repository diff engine.
use std::{collections::HashSet, ops::Range};

use crate::diff_options::{DiffAlgorithm, line_ops};
use rgit_kernel::merge::{
    self, BlobOptions, BlobPlan, ConflictStyle, Favor, FileMerge, FileOptions, LineSpace,
    MergeError, MergeLabels,
};
use similar::DiffTag;

pub(in crate::write) fn blob_with_algorithm(
    base: &[u8],
    ours: &[u8],
    theirs: &[u8],
    labels: MergeLabels<'_>,
    style: ConflictStyle,
    options: BlobOptions,
    algorithm: Option<DiffAlgorithm>,
) -> Result<BlobPlan, MergeError> {
    blob_with_algorithm_and_cr(
        [base, ours, theirs],
        labels,
        style,
        options,
        algorithm,
        false,
    )
}

pub(in crate::write) fn blob_with_algorithm_and_cr(
    inputs: [&[u8]; 3],
    labels: MergeLabels<'_>,
    style: ConflictStyle,
    options: BlobOptions,
    algorithm: Option<DiffAlgorithm>,
    ignore_cr_at_eol: bool,
) -> Result<BlobPlan, MergeError> {
    let [base, ours, theirs] = inputs;
    if !ignore_cr_at_eol {
        match algorithm {
            None | Some(DiffAlgorithm::Histogram) => {
                return blob(base, ours, theirs, labels, style, options);
            }
            Some(DiffAlgorithm::Patience) => {
                return super::patience::merge([base, ours, theirs], labels, style, options);
            }
            Some(_) => {}
        }
    } else if algorithm == Some(DiffAlgorithm::Patience) {
        return super::patience::merge_with_cr([base, ours, theirs], labels, style, options, true);
    }
    if [base, ours, theirs]
        .iter()
        .any(|data| data.iter().take(8000).copied().any(merge::binary_byte))
    {
        return merge::merge_blob_styled_with_options(base, ours, theirs, labels, style, options);
    }
    let alg = algorithm.unwrap_or(DiffAlgorithm::Histogram);
    let merged = combine_with_cr(
        [base, ours, theirs],
        &FileOptions {
            labels: [labels.ours, labels.base, labels.theirs],
            style,
            favor: options.favor,
            marker_width: options.marker_width,
        },
        options.space,
        alg,
        ignore_cr_at_eol,
    )?;
    Ok(if merged.conflicts == 0 {
        BlobPlan::Clean(merged.output)
    } else {
        BlobPlan::Conflict(merged.output)
    })
}

pub(in crate::write) fn blob(
    base: &[u8],
    ours: &[u8],
    theirs: &[u8],
    labels: MergeLabels<'_>,
    style: ConflictStyle,
    options: BlobOptions,
) -> Result<BlobPlan, MergeError> {
    // The union driver joins the sides of each *refined* conflict.
    // Defer that choice so shared context isn't emitted twice.
    let mut initial = options;
    if options.favor == Favor::Union {
        initial.favor = Favor::None;
    }
    match merge::merge_blob_styled_with_options(base, ours, theirs, labels, style, initial) {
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
    )?;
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
        combine(
            [base, ours, theirs],
            options,
            LineSpace::Exact,
            DiffAlgorithm::Myers,
        )
    })
}

type Lines<'a> = &'a [&'a [u8]];

struct Edit {
    base: Range<usize>,
    side: Range<usize>,
}

fn edits(old: Lines<'_>, new: Lines<'_>, algorithm: DiffAlgorithm) -> Vec<Edit> {
    edits_with_work(old, new, algorithm, |_| {})
}

fn edits_with_work(
    old: Lines<'_>,
    new: Lines<'_>,
    algorithm: DiffAlgorithm,
    mut visit: impl FnMut(usize),
) -> Vec<Edit> {
    let mut edits = Vec::new();
    let mut pending = vec![(0..old.len(), 0..new.len())];
    // A long chain of one-sided splits can exhaust histogram's depth or
    // scan limit. Its Myers fallback can then discard even an uncommon
    // shared line. Retry on either side of the longest established match,
    // charging both slices to a linear budget across the entire script.
    let mut remaining = (old.len() + new.len()) * 8;
    while let Some((a, b)) = pending.pop() {
        let (x, y) = (&old[a.clone()], &new[b.clone()]);
        let size = x.len() + y.len();
        visit(size);
        let ops = line_ops(x, y, algorithm);
        if algorithm == DiffAlgorithm::Histogram
            && size <= remaining
            && let Some(anchor) = ops
                .iter()
                .filter(|op| op.tag() == DiffTag::Equal)
                .max_by_key(|op| op.old_range().len())
            && ops.iter().any(|op| {
                op.tag() == DiffTag::Replace && shared_line(&x[op.old_range()], &y[op.new_range()])
            })
        {
            let (i, j) = (anchor.old_range(), anchor.new_range());
            remaining -= size;
            pending.push((a.start + i.end..a.end, b.start + j.end..b.end));
            pending.push((a.start..a.start + i.start, b.start..b.start + j.start));
            continue;
        }
        for op in ops.into_iter().filter(|op| op.tag() != DiffTag::Equal) {
            let (i, j) = (op.old_range(), op.new_range());
            edits.push(Edit {
                base: a.start + i.start..a.start + i.end,
                side: b.start + j.start..b.start + j.end,
            });
        }
    }
    edits
}

fn shared_line(a: Lines<'_>, b: Lines<'_>) -> bool {
    let (short, long) = if a.len() <= b.len() { (a, b) } else { (b, a) };
    if short.len() <= 4 {
        return short.iter().any(|line| long.contains(line));
    }
    let keys: HashSet<_> = short.iter().copied().collect();
    long.iter().any(|line| keys.contains(line))
}

// Half-open coordinates of an overlapping region in all three inputs.
struct Conflict {
    base: Range<usize>,
    left: Range<usize>,
    right: Range<usize>,
}

pub(super) fn line_key_with_cr(line: &[u8], space: LineSpace, ignore_cr_at_eol: bool) -> Vec<u8> {
    if ignore_cr_at_eol && space == LineSpace::Exact {
        if let Some(stem) = line.strip_suffix(b"\r\n") {
            let mut out = Vec::with_capacity(stem.len() + 1);
            out.extend_from_slice(stem);
            out.push(b'\n');
            return out;
        }
        if let Some(stem) = line.strip_suffix(b"\r") {
            return stem.to_vec();
        }
        return line.to_vec();
    }
    merge::line_key(line, space)
}

fn combine(
    input: [&[u8]; 3],
    options: &FileOptions<'_>,
    space: LineSpace,
    algorithm: DiffAlgorithm,
) -> Result<FileMerge, MergeError> {
    combine_with_cr(input, options, space, algorithm, false)
}

fn combine_with_cr(
    input: [&[u8]; 3],
    options: &FileOptions<'_>,
    space: LineSpace,
    algorithm: DiffAlgorithm,
    ignore_cr_at_eol: bool,
) -> Result<FileMerge, MergeError> {
    // The kernel uses LineWorkLimit both for input admission and for
    // alignment work. Only the latter may retry with a different algorithm.
    const MAX_LINES: usize = 1_000_000;
    if input.iter().any(|bytes| {
        bytes
            .split_inclusive(|&b| b == b'\n')
            .nth(MAX_LINES)
            .is_some()
    }) {
        return Err(MergeError::LineWorkLimit);
    }
    let lines = input.map(|bytes| bytes.split_inclusive(|&b| b == b'\n').collect::<Vec<_>>());
    let normalized;
    let keys;
    let raw = lines.each_ref().map(Vec::as_slice);
    let [base, left, right] = if space == LineSpace::Exact && !ignore_cr_at_eol {
        raw
    } else {
        normalized = raw.map(|side| {
            side.iter()
                .map(|line| line_key_with_cr(line, space, ignore_cr_at_eol))
                .collect::<Vec<_>>()
        });
        keys = normalized
            .each_ref()
            .map(|side| side.iter().map(Vec::as_slice).collect::<Vec<_>>());
        keys.each_ref().map(Vec::as_slice)
    };
    if base == left || base == right {
        return Ok(FileMerge {
            output: input[if base == left { 2 } else { 1 }].to_vec(),
            conflicts: 0,
        });
    }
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
        } else if !changed[0] || !changed[1] || matches!(options.favor, Favor::Ours | Favor::Theirs)
        {
            writer.flush(pos[1]);
            if !changed[0] || (changed[1] && options.favor == Favor::Theirs) {
                writer.append(2, r);
            } else {
                writer.append(1, l);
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
    Ok(writer.result)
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
            self.cursor = c.left.end;
            if self.options.favor == Favor::Union {
                let separate = !c.left.is_empty() && !c.right.is_empty();
                self.append(1, c.left);
                if separate && !self.result.output.ends_with(b"\n") {
                    self.result.output.push(b'\n');
                }
                self.append(2, c.right);
            } else {
                self.mark_conflict(c);
            }
        }
        self.append(1, self.cursor..until);
        self.cursor = until;
    }

    fn mark_conflict(&mut self, c: Conflict) {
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
        self.append(1, c.left);
        if self.options.style != ConflictStyle::Merge {
            self.marker(b'|', base, crlf);
            self.append(0, c.base);
        }
        self.marker(b'=', b"", crlf);
        self.append(2, c.right);
        self.marker(b'>', theirs, crlf);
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

#[cfg(test)]
mod tests {
    use super::*;
    const LABELS: MergeLabels<'static> = MergeLabels {
        ours: b"L",
        base: b"B",
        theirs: b"R",
    };

    #[test]
    fn repeated_line_retries_have_a_shared_linear_budget() {
        for n in [24, 48, 96] {
            let a = "AXXX".repeat(n) + "XXAXX";
            let b = "AYYY".repeat(n) + "YYAYY";
            let left = a.as_bytes().windows(1).collect::<Vec<_>>();
            let right = b.as_bytes().windows(1).collect::<Vec<_>>();
            let input = left.len() + right.len();
            let mut visits = 0;
            let changes = edits_with_work(&left, &right, DiffAlgorithm::Histogram, |size| {
                visits += size;
            });
            // The original alignment plus at most eight passes over both
            // inputs, including every sibling and all terminal slices.
            assert!((input..=9 * input).contains(&visits), "{input} -> {visits}");
            // This shape used to exhaust histogram's scan limit and need a
            // retry. Histogram now finishes the scan (PWR-1128), so the
            // first alignment may already pair every shared line. The
            // budget holds with or without a retry.
            eprintln!("histogram lines={input} visits={visits}");
            let mut replay = left;
            for change in changes.into_iter().rev() {
                replay.splice(change.base, right[change.side].iter().copied());
            }
            assert_eq!(replay, right);
        }
    }

    #[test]
    fn neither_fallback_relaxes_line_admission() {
        let input = vec![b'\n'; 1_000_001];
        let options = FileOptions {
            style: ConflictStyle::Merge,
            favor: Favor::None,
            labels: [b"L", b"B", b"R"],
            marker_width: 7,
        };
        assert_eq!(
            file(&input, b"ours", b"theirs", &options),
            Err(MergeError::LineWorkLimit)
        );
        assert_eq!(
            blob(
                b"base",
                &input,
                b"theirs",
                LABELS,
                options.style,
                BlobOptions::default()
            ),
            Err(MergeError::LineWorkLimit)
        );
    }

    #[test]
    fn dense_normalized_and_union_merges_preserve_whole_lines() {
        let text = |prefix: &str| {
            let mut data = String::new();
            for i in 0..3200 {
                data.push_str(&format!("{prefix}-{i}\nshared-{i}\n"));
            }
            data.push_str("a\nb\nc\nd\n");
            data.push_str(prefix);
            data
        };
        let base = text("base");
        let theirs = text("right");
        let normalized = base.replace('\n', "  \n");
        let ours = text("left");
        for (side, space, favor) in [
            (&normalized, LineSpace::AtEol, Favor::None),
            (&ours, LineSpace::Exact, Favor::Union),
        ] {
            let opts = BlobOptions {
                space,
                favor,
                ..Default::default()
            };
            let style = ConflictStyle::Merge;
            let inputs = [base.as_bytes(), side.as_bytes(), theirs.as_bytes()];
            assert_eq!(
                merge::merge_blob_styled_with_options(
                    inputs[0], inputs[1], inputs[2], LABELS, style, opts
                ),
                Err(MergeError::LineWorkLimit)
            );
            let merged = blob(inputs[0], inputs[1], inputs[2], LABELS, style, opts);
            if favor == Favor::None {
                assert_eq!(merged, Ok(BlobPlan::Clean(theirs.as_bytes().to_vec())));
            } else {
                assert!(
                    matches!(merged, Ok(BlobPlan::Clean(data)) if data.ends_with(b"a\nb\nc\nd\nleft\nright"))
                );
            }
        }
    }
}
