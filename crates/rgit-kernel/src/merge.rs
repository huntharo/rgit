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
    LineWorkLimit,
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
    merge_blob_styled(
        base,
        ours,
        theirs,
        MergeLabels {
            ours: ours_label,
            base: b"",
            theirs: theirs_label,
        },
        ConflictStyle::Merge,
        marker_width,
    )
}

impl ConflictStyle {
    /// Parse a `merge.conflictStyle` value case-insensitively.
    pub fn parse(value: &[u8]) -> Option<Self> {
        if value.eq_ignore_ascii_case(b"merge") {
            Some(Self::Merge)
        } else if value.eq_ignore_ascii_case(b"diff3") {
            Some(Self::Diff3)
        } else if value.eq_ignore_ascii_case(b"zdiff3") {
            Some(Self::Zdiff3)
        } else {
            None
        }
    }
}

#[derive(Clone, Copy, Debug, Default)]
pub struct MergeLabels<'a> {
    pub ours: &'a [u8],
    pub base: &'a [u8],
    pub theirs: &'a [u8],
}

pub fn merge_blob_styled(
    base: &[u8],
    ours: &[u8],
    theirs: &[u8],
    labels: MergeLabels<'_>,
    style: ConflictStyle,
    marker_width: usize,
) -> Result<BlobPlan, MergeError> {
    merge_blob_styled_with_options(
        base,
        ours,
        theirs,
        labels,
        style,
        BlobOptions {
            marker_width,
            ..BlobOptions::default()
        },
    )
}

/// How lines compare while aligning the three versions.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum LineSpace {
    #[default]
    Exact,
    /// `ignore-space-at-eol`: trailing whitespace, including CR, is ignored.
    AtEol,
    /// `ignore-space-change`: runs of whitespace compare equal.
    Change,
    /// `ignore-all-space`: whitespace is ignored entirely.
    All,
}

/// Git's `-X` content options for one blob merge.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct BlobOptions {
    pub favor: Favor,
    pub space: LineSpace,
    pub marker_width: usize,
}

impl Default for BlobOptions {
    fn default() -> Self {
        Self {
            favor: Favor::None,
            space: LineSpace::Exact,
            marker_width: 7,
        }
    }
}

/// C `isspace` in the C locale.
#[allow(
    clippy::manual_range_contains,
    reason = "Anneal uses scalar MIR comparisons"
)]
pub fn space_byte(byte: u8) -> bool {
    (byte == b' ') | ((byte >= b'\t') & (byte <= b'\r'))
}

/// The comparison key of one line under a whitespace mode.
pub fn line_key(line: &[u8], space: LineSpace) -> Vec<u8> {
    match space {
        LineSpace::Exact => line.to_vec(),
        LineSpace::AtEol => {
            let mut end = line.len();
            while end > 0 && space_byte(line[end - 1]) {
                end -= 1;
            }
            line[..end].to_vec()
        }
        LineSpace::Change => {
            let mut key = Vec::with_capacity(line.len());
            let mut pending = false;
            for &byte in line {
                if space_byte(byte) {
                    pending = true;
                } else {
                    if pending && !key.is_empty() {
                        key.push(b' ');
                    }
                    pending = false;
                    key.push(byte);
                }
            }
            key
        }
        LineSpace::All => line.iter().copied().filter(|&b| !space_byte(b)).collect(),
    }
}

/// Three-way merge with Git's `-X` strategy options and the default
/// conflict style. Unchanged regions and whitespace-equivalent hunks keep
/// the bytes of our side.
pub fn merge_blob_with_options(
    base: &[u8],
    ours: &[u8],
    theirs: &[u8],
    ours_label: &[u8],
    theirs_label: &[u8],
    options: BlobOptions,
) -> Result<BlobPlan, MergeError> {
    merge_blob_styled_with_options(
        base,
        ours,
        theirs,
        MergeLabels {
            ours: ours_label,
            base: b"",
            theirs: theirs_label,
        },
        ConflictStyle::Merge,
        options,
    )
}

/// Three-way merge with a conflict style and `-X` options together.
pub fn merge_blob_styled_with_options(
    base: &[u8],
    ours: &[u8],
    theirs: &[u8],
    labels: MergeLabels<'_>,
    style: ConflictStyle,
    options: BlobOptions,
) -> Result<BlobPlan, MergeError> {
    let MergeLabels {
        ours: ours_label,
        base: base_label,
        theirs: theirs_label,
    } = labels;
    let marker_width = options.marker_width.clamp(1, 1024);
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
        return Ok(match options.favor {
            Favor::None | Favor::Union => BlobPlan::BinaryConflict,
            Favor::Ours => BlobPlan::Clean(ours.to_vec()),
            Favor::Theirs => BlobPlan::Clean(theirs.to_vec()),
        });
    }

    let base = lines(base)?;
    let ours = lines(ours)?;
    let theirs = lines(theirs)?;
    let owned = |lines: &[&[u8]]| -> Vec<Vec<u8>> {
        if options.space == LineSpace::Exact {
            Vec::new()
        } else {
            lines
                .iter()
                .map(|line| line_key(line, options.space))
                .collect()
        }
    };
    let (base_owned, ours_owned, theirs_owned) = (owned(&base), owned(&ours), owned(&theirs));
    let base_keys: Vec<&[u8]> = if options.space == LineSpace::Exact {
        base.clone()
    } else {
        base_owned.iter().map(Vec::as_slice).collect()
    };
    let ours_keys: Vec<&[u8]> = if options.space == LineSpace::Exact {
        ours.clone()
    } else {
        ours_owned.iter().map(Vec::as_slice).collect()
    };
    let theirs_keys: Vec<&[u8]> = if options.space == LineSpace::Exact {
        theirs.clone()
    } else {
        theirs_owned.iter().map(Vec::as_slice).collect()
    };
    let mut work = 0;
    let ours_edits = edits(&base_keys, &ours_keys, Alignment::Histogram, &mut work)?;
    let theirs_edits = edits(&base_keys, &theirs_keys, Alignment::Histogram, &mut work)?;
    // A side without (whitespace-significant) edits yields the other file.
    if ours_edits.is_empty() {
        return Ok(BlobPlan::Clean(theirs.concat()));
    }
    if theirs_edits.is_empty() {
        return Ok(BlobPlan::Clean(ours.concat()));
    }
    let (mut oi, mut ti, mut position) = (0, 0, 0);
    let mut pieces = Vec::new();
    while oi < ours_edits.len() || ti < theirs_edits.len() {
        let oe = ours_edits.get(oi);
        let te = theirs_edits.get(ti);
        match (oe, te) {
            (Some(o), Some(t)) if !separated(o, t) && !separated(t, o) => {
                let start = o.base.start.min(t.base.start);
                let mut end = o.base.end.max(t.base.end);
                let (os, ts) = (oi, ti);
                oi += 1;
                ti += 1;
                loop {
                    let previous = (oi, ti);
                    while let Some(edit) = ours_edits.get(oi).filter(|e| e.base.start <= end) {
                        end = end.max(edit.base.end);
                        oi += 1;
                    }
                    while let Some(edit) = theirs_edits.get(ti).filter(|e| e.base.start <= end) {
                        end = end.max(edit.base.end);
                        ti += 1;
                    }
                    if previous == (oi, ti) {
                        break;
                    }
                }
                let gap = aligned(&ours_edits[..os], position);
                push_piece(
                    &mut pieces,
                    Piece::Shared(&ours[gap..gap + (start - position)]),
                );
                let left = aligned(&ours_edits[..os], start)..aligned(&ours_edits[..oi], end);
                let right = aligned(&theirs_edits[..ts], start)..aligned(&theirs_edits[..ti], end);
                let (left_keys, right_keys) =
                    (&ours_keys[left.clone()], &theirs_keys[right.clone()]);
                let (left, right) = (&ours[left], &theirs[right]);
                if left_keys == right_keys || options.favor == Favor::Ours {
                    push_piece(&mut pieces, Piece::Resolved(left));
                } else if options.favor == Favor::Theirs {
                    push_piece(&mut pieces, Piece::Resolved(right));
                } else if options.favor == Favor::Union {
                    push_piece(&mut pieces, Piece::Resolved(left));
                    push_piece(&mut pieces, Piece::Resolved(right));
                } else if style == ConflictStyle::Merge {
                    // Git's default style splits a conflict at every run of
                    // lines both sides share; near conflicts are joined again
                    // below.
                    let differences =
                        edits(left_keys, right_keys, Alignment::Histogram, &mut work)?;
                    let mut at = 0;
                    for edit in &differences {
                        push_piece(&mut pieces, Piece::Shared(&left[at..edit.base.start]));
                        pieces.push(Piece::Conflict {
                            left: left[edit.base.clone()].to_vec(),
                            right: right[edit.side.clone()].to_vec(),
                            base: Vec::new(),
                        });
                        at = edit.base.end;
                    }
                    push_piece(&mut pieces, Piece::Shared(&left[at..]));
                } else {
                    // zdiff3 places equal leading and trailing lines outside
                    // marker pairs, even when the base range overlapped.
                    // diff3 keeps both sides whole.
                    let (prefix, suffix) = if style == ConflictStyle::Diff3 {
                        (0, 0)
                    } else {
                        let prefix = common_prefix(left_keys, right_keys);
                        (
                            prefix,
                            common_suffix(&left_keys[prefix..], &right_keys[prefix..]),
                        )
                    };
                    push_piece(&mut pieces, Piece::Shared(&left[..prefix]));
                    pieces.push(Piece::Conflict {
                        left: left[prefix..left.len() - suffix].to_vec(),
                        right: right[prefix..right.len() - suffix].to_vec(),
                        base: base[start..end].to_vec(),
                    });
                    push_piece(&mut pieces, Piece::Shared(&left[left.len() - suffix..]));
                }
                position = end;
            }
            (Some(o), other) if other.is_none_or(|t| separated(o, t)) => {
                let gap = aligned(&ours_edits[..oi], position);
                push_piece(
                    &mut pieces,
                    Piece::Shared(&ours[gap..gap + (o.base.start - position)]),
                );
                push_piece(&mut pieces, Piece::Resolved(&ours[o.side.clone()]));
                position = o.base.end;
                oi += 1;
            }
            (_, Some(t)) => {
                let gap = aligned(&ours_edits[..oi], position);
                push_piece(
                    &mut pieces,
                    Piece::Shared(&ours[gap..gap + (t.base.start - position)]),
                );
                push_piece(&mut pieces, Piece::Resolved(&theirs[t.side.clone()]));
                position = t.base.end;
                ti += 1;
            }
            _ => break,
        }
    }
    let gap = aligned(&ours_edits, position);
    push_piece(&mut pieces, Piece::Shared(&ours[gap..]));
    if style == ConflictStyle::Merge {
        pieces = join_near_conflicts(pieces);
    }
    let mut output = Vec::new();
    let mut conflict = false;
    for piece in pieces {
        let (left, right, base_lines) = match piece {
            Piece::Shared(lines) | Piece::Resolved(lines) => {
                append(&mut output, lines);
                continue;
            }
            Piece::Conflict { left, right, base } => (left, right, base),
        };
        conflict = true;
        // Markers follow the line ending of the line before them, or of
        // every side's first line at the start of the file.
        let crlf = match last_line(&output) {
            Some(line) => line.ends_with(b"\r\n"),
            None => {
                base.first().is_some_and(|line| line.ends_with(b"\r\n"))
                    && [&ours, &theirs]
                        .iter()
                        .all(|lines| lines.first().is_none_or(|line| line.ends_with(b"\r\n")))
            }
        };
        marker(&mut output, b'<', marker_width, ours_label, crlf);
        append(&mut output, &left);
        if style != ConflictStyle::Merge {
            marker(&mut output, b'|', marker_width, base_label, crlf);
            append(&mut output, &base_lines);
        }
        marker(&mut output, b'=', marker_width, b"", crlf);
        append(&mut output, &right);
        marker(&mut output, b'>', marker_width, theirs_label, crlf);
    }
    Ok(if conflict {
        BlobPlan::Conflict(output)
    } else {
        BlobPlan::Clean(output)
    })
}

/// One region of a blob merge in output order.
enum Piece<'a> {
    /// Lines every side keeps unchanged, including lines both sides of a
    /// conflict share.
    Shared(&'a [&'a [u8]]),
    /// Lines that one side (or a strategy option) changed cleanly.
    Resolved(&'a [&'a [u8]]),
    Conflict {
        left: Vec<&'a [u8]>,
        right: Vec<&'a [u8]>,
        base: Vec<&'a [u8]>,
    },
}

fn push_piece<'a>(pieces: &mut Vec<Piece<'a>>, piece: Piece<'a>) {
    // A clean deletion emits nothing but still separates conflicts.
    if !matches!(piece, Piece::Shared([])) {
        pieces.push(piece);
    }
}

/// Git's default (non-diff3) merge joins two conflicts when at most three
/// shared lines, and no clean change, separate them. The shared lines count
/// those both sides of a conflict keep at its edges. Joined conflicts carry
/// the separating lines on both sides.
fn join_near_conflicts<'a>(pieces: Vec<Piece<'a>>) -> Vec<Piece<'a>> {
    let mut result: Vec<Piece<'a>> = Vec::with_capacity(pieces.len());
    // Shared runs directly after the last conflict in `result`.
    let mut held: Vec<&'a [&'a [u8]]> = Vec::new();
    for piece in pieces {
        let after_conflict = matches!(result.last(), Some(Piece::Conflict { .. }));
        match piece {
            Piece::Shared(lines) if after_conflict => held.push(lines),
            Piece::Conflict {
                left: next_left,
                right: next_right,
                base: next_base,
            } if after_conflict && held.iter().map(|lines| lines.len()).sum::<usize>() <= 3 => {
                if let Some(Piece::Conflict { left, right, base }) = result.last_mut() {
                    for lines in held.drain(..) {
                        left.extend_from_slice(lines);
                        right.extend_from_slice(lines);
                        base.extend_from_slice(lines);
                    }
                    left.extend(next_left);
                    right.extend(next_right);
                    base.extend(next_base);
                }
            }
            piece @ (Piece::Shared(_) | Piece::Resolved(_) | Piece::Conflict { .. }) => {
                result.extend(held.drain(..).map(Piece::Shared));
                result.push(piece);
            }
        }
    }
    result.extend(held.drain(..).map(Piece::Shared));
    result
}

/// The side index of base line `position`, given every edit that ends at
/// or before it. Unedited lines align one-to-one after the last such edit.
fn aligned(done: &[Edit], position: usize) -> usize {
    match done.last() {
        Some(edit) => edit.side.end + position.saturating_sub(edit.base.end),
        None => position,
    }
}

/// Edits on the two sides are independent only when unchanged base lines
/// separate them; touching edits form one conflict region, as in Git.
fn separated(left: &Edit, right: &Edit) -> bool {
    left.base.end < right.base.start
}

/// How `merge_file` presents a conflicting region.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum ConflictStyle {
    /// Split conflicts at lines both sides share, then join conflicts that
    /// are separated by at most three lines or by lines without ASCII
    /// letters or digits.
    #[default]
    Merge,
    /// Show the base text between the two sides, without refinement.
    Diff3,
    /// Show the base text, moving lines shared at both ends outside markers.
    Zdiff3,
}

/// Resolve every conflicting region in favor of one side, or both.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum Favor {
    #[default]
    None,
    Ours,
    Theirs,
    Union,
}

/// Inputs that shape `merge_file` output; labels are ours, base, theirs.
#[derive(Clone, Copy, Debug)]
pub struct FileOptions<'a> {
    pub style: ConflictStyle,
    pub favor: Favor,
    pub labels: [&'a [u8]; 3],
    pub marker_width: usize,
}

/// Merged text and the number of conflict marker groups it contains.
#[derive(Debug, Eq, PartialEq)]
pub struct FileMerge {
    pub output: Vec<u8>,
    pub conflicts: usize,
}

enum Chunk<'a> {
    /// Resolved text plus each side's rendition of the same base region.
    Stable {
        output: Vec<&'a [u8]>,
        ours: Vec<&'a [u8]>,
        theirs: Vec<&'a [u8]>,
    },
    Conflict {
        base: Vec<&'a [u8]>,
        left: Vec<&'a [u8]>,
        right: Vec<&'a [u8]>,
    },
}

/// Three-way merge text for `merge-file` and conflict re-creation. The
/// caller rejects binary input. The work bound matches [`merge_blob`].
pub fn merge_file(
    base: &[u8],
    ours: &[u8],
    theirs: &[u8],
    options: &FileOptions<'_>,
) -> Result<FileMerge, MergeError> {
    let clean = |output: &[u8]| FileMerge {
        output: output.to_vec(),
        conflicts: 0,
    };
    if ours == theirs || theirs == base {
        return Ok(clean(ours));
    }
    if ours == base {
        return Ok(clean(theirs));
    }
    let eol: &[u8] = if first_line_ending(ours)
        .or_else(|| first_line_ending(theirs))
        .is_some_and(|line| line.ends_with(b"\r\n"))
    {
        b"\r\n"
    } else {
        b"\n"
    };
    let base = lines(base)?;
    let ours = lines(ours)?;
    let theirs = lines(theirs)?;
    let mut work = 0;
    let chunks = three_way_chunks(&base, &ours, &theirs, &mut work)?;
    let chunks = match options.style {
        ConflictStyle::Merge => coalesce(zealous(chunks, &mut work)?),
        ConflictStyle::Diff3 => chunks,
        ConflictStyle::Zdiff3 => trim_ends(chunks),
    };
    let width = options.marker_width.clamp(1, 1024);
    let mut output = Vec::new();
    let mut conflicts = 0;
    for chunk in chunks {
        match chunk {
            Chunk::Stable { output: lines, .. } => append(&mut output, &lines),
            Chunk::Conflict { base, left, right } => match options.favor {
                Favor::Ours => append(&mut output, &left),
                Favor::Theirs => append(&mut output, &right),
                Favor::Union => {
                    append(&mut output, &left);
                    if !output.is_empty() && !output.ends_with(b"\n") {
                        output.extend_from_slice(eol);
                    }
                    append(&mut output, &right);
                }
                Favor::None => {
                    conflicts += 1;
                    file_marker(&mut output, b'<', width, options.labels[0], eol);
                    append(&mut output, &left);
                    if options.style != ConflictStyle::Merge {
                        file_marker(&mut output, b'|', width, options.labels[1], eol);
                        append(&mut output, &base);
                    }
                    file_marker(&mut output, b'=', width, b"", eol);
                    append(&mut output, &right);
                    file_marker(&mut output, b'>', width, options.labels[2], eol);
                }
            },
        }
    }
    Ok(FileMerge { output, conflicts })
}

fn first_line_ending(data: &[u8]) -> Option<&[u8]> {
    data.split_inclusive(|&byte| byte == b'\n')
        .next()
        .filter(|line| line.ends_with(b"\n"))
}

fn file_marker(output: &mut Vec<u8>, marker: u8, width: usize, label: &[u8], eol: &[u8]) {
    if !output.is_empty() && !output.ends_with(b"\n") {
        output.extend_from_slice(eol);
    }
    output.resize(output.len() + width, marker);
    if !label.is_empty() {
        output.push(b' ');
        output.extend_from_slice(label);
    }
    output.extend_from_slice(eol);
}

fn push_stable<'a>(
    chunks: &mut Vec<Chunk<'a>>,
    output: &[&'a [u8]],
    ours: &[&'a [u8]],
    theirs: &[&'a [u8]],
) {
    if output.is_empty() && ours.is_empty() && theirs.is_empty() {
        return;
    }
    if let Some(Chunk::Stable {
        output: previous,
        ours: previous_ours,
        theirs: previous_theirs,
    }) = chunks.last_mut()
    {
        previous.extend_from_slice(output);
        previous_ours.extend_from_slice(ours);
        previous_theirs.extend_from_slice(theirs);
        return;
    }
    chunks.push(Chunk::Stable {
        output: output.to_vec(),
        ours: ours.to_vec(),
        theirs: theirs.to_vec(),
    });
}

/// Git's file merge treats changes that touch, not only overlap, as one
/// conflicting region.
fn apart(left: &Edit, right: &Edit) -> bool {
    left.base.end < right.base.start
}

/// Split the merge into resolved and conflicting regions in base order.
fn three_way_chunks<'a>(
    base: &[&'a [u8]],
    ours: &[&'a [u8]],
    theirs: &[&'a [u8]],
    work: &mut usize,
) -> Result<Vec<Chunk<'a>>, MergeError> {
    let ours_edits = edits(base, ours, Alignment::Myers, work)?;
    let theirs_edits = edits(base, theirs, Alignment::Myers, work)?;
    let (mut oi, mut ti, mut position) = (0, 0, 0);
    let mut chunks = Vec::new();
    while oi < ours_edits.len() || ti < theirs_edits.len() {
        match (ours_edits.get(oi), theirs_edits.get(ti)) {
            (Some(o), Some(t)) if !apart(o, t) && !apart(t, o) => {
                let start = o.base.start.min(t.base.start);
                let mut end = o.base.end.max(t.base.end);
                let (os, ts) = (oi, ti);
                oi += 1;
                ti += 1;
                loop {
                    let previous = (oi, ti);
                    while let Some(edit) = ours_edits.get(oi).filter(|e| e.base.start <= end) {
                        end = end.max(edit.base.end);
                        oi += 1;
                    }
                    while let Some(edit) = theirs_edits.get(ti).filter(|e| e.base.start <= end) {
                        end = end.max(edit.base.end);
                        ti += 1;
                    }
                    if previous == (oi, ti) {
                        break;
                    }
                }
                let unchanged = &base[position..start];
                push_stable(&mut chunks, unchanged, unchanged, unchanged);
                let left = render(base, ours, &ours_edits[os..oi], start..end);
                let right = render(base, theirs, &theirs_edits[ts..ti], start..end);
                if left == right {
                    push_stable(&mut chunks, &left, &left, &right);
                } else {
                    chunks.push(Chunk::Conflict {
                        base: base[start..end].to_vec(),
                        left,
                        right,
                    });
                }
                position = end;
            }
            (Some(o), other) if other.is_none_or(|t| apart(o, t)) => {
                let unchanged = &base[position..o.base.start];
                push_stable(&mut chunks, unchanged, unchanged, unchanged);
                let side = &ours[o.side.clone()];
                push_stable(&mut chunks, side, side, &base[o.base.clone()]);
                position = o.base.end;
                oi += 1;
            }
            (_, Some(t)) => {
                let unchanged = &base[position..t.base.start];
                push_stable(&mut chunks, unchanged, unchanged, unchanged);
                let side = &theirs[t.side.clone()];
                push_stable(&mut chunks, side, &base[t.base.clone()], side);
                position = t.base.end;
                ti += 1;
            }
            _ => break,
        }
    }
    let rest = &base[position..];
    push_stable(&mut chunks, rest, rest, rest);
    Ok(chunks)
}

/// Move lines that both sides share out of each conflict.
fn zealous<'a>(chunks: Vec<Chunk<'a>>, work: &mut usize) -> Result<Vec<Chunk<'a>>, MergeError> {
    let mut refined = Vec::new();
    for chunk in chunks {
        let (left, right) = match chunk {
            Chunk::Conflict { left, right, .. } => (left, right),
            Chunk::Stable {
                output,
                ours,
                theirs,
            } => {
                push_stable(&mut refined, &output, &ours, &theirs);
                continue;
            }
        };
        let differences = edits(&left, &right, Alignment::Myers, work)?;
        let mut position = (0, 0);
        for edit in &differences {
            let shared = &left[position.0..edit.base.start];
            push_stable(&mut refined, shared, shared, shared);
            refined.push(Chunk::Conflict {
                base: Vec::new(),
                left: left[edit.base.clone()].to_vec(),
                right: right[edit.side.clone()].to_vec(),
            });
            position = (edit.base.end, edit.side.end);
        }
        let shared = &left[position.0..];
        push_stable(&mut refined, shared, shared, shared);
    }
    Ok(refined)
}

fn has_alnum(lines: &[&[u8]]) -> bool {
    lines
        .iter()
        .any(|line| line.iter().any(u8::is_ascii_alphanumeric))
}

/// Join conflicts separated by a short or punctuation-only resolved run.
fn coalesce(chunks: Vec<Chunk<'_>>) -> Vec<Chunk<'_>> {
    let mut result: Vec<Chunk<'_>> = Vec::new();
    let mut pending = chunks.into_iter().peekable();
    while let Some(chunk) = pending.next() {
        let joinable = matches!(
            (&chunk, result.last(), pending.peek()),
            (
                Chunk::Stable { output, ours, theirs },
                Some(Chunk::Conflict { .. }),
                Some(Chunk::Conflict { .. })
            ) if ours == theirs && (output.len() <= 3 || !has_alnum(output))
        );
        match chunk {
            Chunk::Stable { ours, theirs, .. } if joinable => {
                if let (
                    Some(Chunk::Conflict { left, right, .. }),
                    Some(Chunk::Conflict {
                        left: next_left,
                        right: next_right,
                        ..
                    }),
                ) = (result.last_mut(), pending.next())
                {
                    left.extend_from_slice(&ours);
                    left.extend_from_slice(&next_left);
                    right.extend_from_slice(&theirs);
                    right.extend_from_slice(&next_right);
                }
            }
            Chunk::Conflict { base, left, right } => {
                if let Some(Chunk::Conflict {
                    left: previous_left,
                    right: previous_right,
                    ..
                }) = result.last_mut()
                {
                    previous_left.extend_from_slice(&left);
                    previous_right.extend_from_slice(&right);
                } else {
                    result.push(Chunk::Conflict { base, left, right });
                }
            }
            stable => result.push(stable),
        }
    }
    result
}

/// Keep the whole base but show only the differing middle of each side.
fn trim_ends(chunks: Vec<Chunk<'_>>) -> Vec<Chunk<'_>> {
    let mut result = Vec::new();
    for chunk in chunks {
        match chunk {
            Chunk::Conflict { base, left, right } => {
                let prefix = common_prefix(&left, &right);
                let suffix = common_suffix(&left[prefix..], &right[prefix..]);
                let head = &left[..prefix];
                push_stable(&mut result, head, head, head);
                result.push(Chunk::Conflict {
                    base,
                    left: left[prefix..left.len() - suffix].to_vec(),
                    right: right[prefix..right.len() - suffix].to_vec(),
                });
                let tail = &left[left.len() - suffix..];
                push_stable(&mut result, tail, tail, tail);
            }
            Chunk::Stable {
                output,
                ours,
                theirs,
            } => push_stable(&mut result, &output, &ours, &theirs),
        }
    }
    result
}

struct Edit {
    base: Range<usize>,
    side: Range<usize>,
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

// Budget search work across both sides and every refinement.
// Bound input separately, before building line tables or normalizing keys.
const MAX_LINES: usize = 1_000_000;
const MAX_WORK: usize = 16_000_000;

fn lines(data: &[u8]) -> Result<Vec<&[u8]>, MergeError> {
    let mut result = Vec::new();
    for line in data.split_inclusive(|&byte| byte == b'\n') {
        if result.len() == MAX_LINES {
            return Err(MergeError::LineWorkLimit);
        }
        result.push(line);
    }
    Ok(result)
}

fn charge(work: &mut usize, amount: usize) -> Result<(), MergeError> {
    *work = work.saturating_add(amount);
    if *work > MAX_WORK {
        return Err(MergeError::LineWorkLimit);
    }
    Ok(())
}

/// Bidirectional Myers search. On diagonal k = x - y record the furthest
/// x reachable with d edits, then follow equal lines at zero edit cost.
/// The reverse frontier measures distances from the opposite corner.
/// For odd distance the forward wave meets depth d-1, for even it meets d.
/// Common ends have been removed, so the meeting point is interior.
fn bisect(a: &[usize], b: &[usize], work: &mut usize) -> Result<(usize, usize), MergeError> {
    // MAX_LINES bounds every signed coordinate, including the offset.
    let (n, m) = (a.len() as isize, b.len() as isize);
    let delta = n - m;
    let limit = (n + m + 1) / 2;
    let offset = limit + 1;
    let mut waves = [
        vec![-1isize; (2 * limit + 3) as usize],
        vec![-1isize; (2 * limit + 3) as usize],
    ];
    for wave in &mut waves {
        wave[(offset + 1) as usize] = 0;
    }
    for depth in 0..=limit {
        for reverse in 0..=1 {
            let opposite = depth - 1 + reverse as isize;
            let check = (depth + opposite - delta) % 2 == 0;
            for k in (-depth..=depth).rev().step_by(2) {
                charge(work, 1)?;
                let index = (offset + k) as usize;
                let wave = &mut waves[reverse];
                let mut x = if k == -depth || (k != depth && wave[index - 1] < wave[index + 1]) {
                    wave[index + 1]
                } else {
                    wave[index - 1] + 1
                };
                let mut y = x - k;
                while x < n && y < m {
                    let (i, j) = if reverse == 0 {
                        (x, y)
                    } else {
                        (n - 1 - x, m - 1 - y)
                    };
                    if a[i as usize] != b[j as usize] {
                        break;
                    }
                    charge(work, 1)?;
                    x += 1;
                    y += 1;
                }
                wave[index] = x;
                let other = delta - k;
                if check
                    && other.abs() <= opposite
                    && x + waves[1 - reverse][(offset + other) as usize] >= n
                {
                    let (i, j) = if reverse == 0 { (x, y) } else { (n - x, m - y) };
                    return Ok((i as usize, j as usize));
                }
            }
        }
    }
    Err(MergeError::LineWorkLimit)
}

/// Choose a contiguous match using the frequency of its rarest line in
/// the old region. Skip over each match in the new region. A high-frequency
/// region without an anchor falls back to Myers.
fn anchor(
    a: &[usize],
    b: &[usize],
    slots: &mut [(usize, usize)],
    work: &mut usize,
) -> Result<Option<(usize, usize, usize)>, MergeError> {
    charge(work, a.len() + b.len())?;
    let mut next = vec![a.len(); a.len()];
    for &id in a {
        slots[id] = (0, a.len());
    }
    for (i, &id) in a.iter().enumerate().rev() {
        let (count, head) = &mut slots[id];
        *count += 1;
        next[i] = *head;
        *head = i;
    }
    let mut best = (0, 0, 0);
    let mut common = false;
    let mut rarity = 64;
    let mut j = 0;
    while j < b.len() {
        let (count, mut i) = slots[b[j]];
        let mut advance = j + 1;
        common |= count != 0;
        if count <= rarity {
            while i < a.len() {
                charge(work, 1)?;
                let (mut before, mut after, mut rare) = (0, 1, count);
                while before < i.min(j) && a[i - before - 1] == b[j - before - 1] {
                    charge(work, 1)?;
                    before += 1;
                    rare = rare.min(slots[a[i - before]].0);
                }
                while i + after < a.len() && j + after < b.len() && a[i + after] == b[j + after] {
                    charge(work, 1)?;
                    rare = rare.min(slots[a[i + after]].0);
                    after += 1;
                }
                if rare < rarity || before + after > best.2 {
                    best = (i - before, j - before, before + after);
                    rarity = rare;
                }
                advance = advance.max(j + after);
                let end = i + after;
                while i < end {
                    i = next[i];
                }
            }
        }
        j = advance;
    }
    for &id in a {
        slots[id] = (0, usize::MAX);
    }
    Ok((!common || best.2 != 0).then_some(best))
}

/// Mark unmatched lines without retaining previous frontiers.
/// An explicit stack keeps unbalanced splits off the process stack.
fn mark(
    a: &[usize],
    b: &[usize],
    slots: &mut [(usize, usize)],
    work: &mut usize,
) -> Result<(Vec<bool>, Vec<bool>), MergeError> {
    let mut left = vec![false; a.len()];
    let mut right = vec![false; b.len()];
    let mut pending = vec![(0..a.len(), 0..b.len())];
    while let Some((mut x, mut y)) = pending.pop() {
        if !slots.is_empty()
            && !x.is_empty()
            && !y.is_empty()
            && let Some((i, j, len)) = anchor(&a[x.clone()], &b[y.clone()], slots, work)?
        {
            if len == 0 {
                left[x].fill(true);
                right[y].fill(true);
                continue;
            }
            let (i, j) = (x.start + i, y.start + j);
            pending.push((i + len..x.end, j + len..y.end));
            pending.push((x.start..i, y.start..j));
            continue;
        }
        while !x.is_empty() && !y.is_empty() && a[x.start] == b[y.start] {
            x.start += 1;
            y.start += 1;
        }
        while !x.is_empty() && !y.is_empty() && a[x.end - 1] == b[y.end - 1] {
            x.end -= 1;
            y.end -= 1;
        }
        if x.is_empty() || y.is_empty() {
            left[x].fill(true);
            right[y].fill(true);
        } else {
            let (i, j) = bisect(&a[x.clone()], &b[y.clone()], work)?;
            let (i, j) = (x.start + i, y.start + j);
            pending.push((i..x.end, j..y.end));
            pending.push((x.start..i, y.start..j));
        }
    }
    Ok((left, right))
}

/// Slide changed groups through equal context. Prefer a replacement
/// over two separated changes, then the latest equivalent boundary.
fn compact(
    ids: &[usize],
    changes: &mut [bool],
    other: &[bool],
    work: &mut usize,
) -> Result<(), MergeError> {
    // First slide toward the beginning. This joins groups separated
    // only by repeated context, even if the initial match was at EOF.
    let mut start = ids.len();
    while start > 0 {
        if !changes[start - 1] {
            start -= 1;
            continue;
        }
        let mut end = start;
        loop {
            while start > 0 && changes[start - 1] {
                start -= 1;
            }
            if start == 0 || ids[start - 1] != ids[end - 1] {
                break;
            }
            charge(work, 1)?;
            start -= 1;
            end -= 1;
            changes[start] = true;
            changes[end] = false;
        }
    }
    let (mut i, mut j) = (0, 0);
    while i < ids.len() {
        if !changes[i] {
            while j < other.len() && other[j] {
                j += 1;
            }
            i += 1;
            j += 1;
            continue;
        }
        let mut start = i;
        let mut paired = None;
        loop {
            while i < ids.len() && changes[i] {
                i += 1;
            }
            if other.get(j) == Some(&true) {
                paired = Some((i, j));
            }
            if i == ids.len() || ids[i] != ids[start] {
                break;
            }
            charge(work, 1)?;
            changes[start] = false;
            changes[i] = true;
            start += 1;
            i += 1;
            while j < other.len() && other[j] {
                j += 1;
            }
            j += 1;
            if changes.get(i) == Some(&true) {
                paired = None;
            }
        }
        if let Some((end, pos)) = paired {
            let size = i - start;
            changes[start..i].fill(false);
            changes[end - size..end].fill(true);
            i = end;
            j = pos;
        }
    }
    Ok(())
}

#[derive(Clone, Copy)]
enum Alignment {
    Histogram,
    Myers,
}

/// Intern by byte equality once. Search and boundary shifts then compare
/// integer IDs even when the same long line occurs thousands of times.
fn intern(base: &[&[u8]], side: &[&[u8]]) -> (Vec<usize>, usize) {
    let line = |i: usize| {
        if i < base.len() {
            base[i]
        } else {
            side[i - base.len()]
        }
    };
    let mut order: Vec<_> = (0..base.len() + side.len()).collect();
    order.sort_unstable_by(|&i, &j| line(i).cmp(line(j)));
    let mut ids = vec![0; order.len()];
    let mut count = 0;
    for (idx, &i) in order.iter().enumerate() {
        if idx == 0 || line(order[idx - 1]) != line(i) {
            count += 1;
        }
        ids[i] = count - 1;
    }
    (ids, count)
}

/// Lines absent from the opposite input cannot match. Excluding them from
/// Myers keeps a complete rewrite cheap. Restore their coordinates before
/// sliding boundaries through repeated lines.
fn myers(
    a: &[usize],
    b: &[usize],
    count: usize,
    work: &mut usize,
) -> Result<(Vec<bool>, Vec<bool>), MergeError> {
    let mut present = vec![0u8; count];
    for &id in a {
        present[id] |= 1;
    }
    for &id in b {
        present[id] |= 2;
    }
    let filter = |lines: &[usize]| {
        lines
            .iter()
            .copied()
            .filter(|&id| present[id] == 3)
            .collect::<Vec<_>>()
    };
    let (x, y) = mark(&filter(a), &filter(b), &mut [], work)?;
    let expand = |lines: &[usize], changes: Vec<bool>| {
        let mut stream = changes.into_iter();
        lines
            .iter()
            .map(|&id| present[id] != 3 || stream.next() == Some(true))
            .collect()
    };
    Ok((expand(a, x), expand(b, y)))
}

fn edits(
    base: &[&[u8]],
    side: &[&[u8]],
    alignment: Alignment,
    work: &mut usize,
) -> Result<Vec<Edit>, MergeError> {
    charge(work, base.len() + side.len())?;
    if base == side {
        return Ok(Vec::new());
    }
    if base.is_empty() || side.is_empty() {
        return Ok(vec![Edit {
            base: 0..base.len(),
            side: 0..side.len(),
        }]);
    }
    let (ids, count) = intern(base, side);
    let (a, b) = ids.split_at(base.len());
    let (mut x, mut y) = match alignment {
        Alignment::Histogram => mark(a, b, &mut vec![(0, usize::MAX); count], work)?,
        Alignment::Myers => myers(a, b, count, work)?,
    };
    compact(a, &mut x, &y, work)?;
    compact(b, &mut y, &x, work)?;
    let mut result = Vec::new();
    let (mut i, mut j) = (0, 0);
    while i < x.len() || j < y.len() {
        let (old, new) = (i, j);
        while i < x.len() && x[i] {
            i += 1;
        }
        while j < y.len() && y[j] {
            j += 1;
        }
        if i > old || j > new {
            result.push(Edit {
                base: old..i,
                side: new..j,
            });
        }
        // Both cursors now point to the next matched line or to EOF.
        i += 1;
        j += 1;
    }
    Ok(result)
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

fn last_line(output: &[u8]) -> Option<&[u8]> {
    if output.is_empty() {
        return None;
    }
    let body = &output[..output.len() - 1];
    let start = body
        .iter()
        .rposition(|&byte| byte == b'\n')
        .map_or(0, |index| index + 1);
    Some(&output[start..])
}

fn marker(output: &mut Vec<u8>, marker: u8, width: usize, label: &[u8], crlf: bool) {
    if !output.is_empty() && !output.ends_with(b"\n") {
        output.push(b'\n');
    }
    output.resize(output.len() + width, marker);
    if !label.is_empty() {
        output.push(b' ');
        output.extend_from_slice(label);
    }
    if crlf {
        output.push(b'\r');
    }
    output.push(b'\n');
}

#[cfg(test)]
mod audit_scaling_tests {
    use alloc::{format, vec::Vec};

    use super::{Alignment, edits};

    /// All binary strings through length five. Check reconstruction for both
    /// algorithms and Myers minimality against an independent LCS recurrence.
    #[test]
    fn small_scripts_round_trip_and_myers_is_minimal() -> Result<(), super::MergeError> {
        fn lcs(a: &[&[u8]], b: &[&[u8]]) -> usize {
            if a.is_empty() || b.is_empty() {
                return 0;
            }
            if a[0] == b[0] {
                return 1 + lcs(&a[1..], &b[1..]);
            }
            lcs(&a[1..], b).max(lcs(a, &b[1..]))
        }
        let inputs: Vec<Vec<&[u8]>> = (1u32..64)
            .map(|bits| {
                (0..bits.ilog2())
                    .map(|i| {
                        if bits & (1 << i) == 0 {
                            &b"a\n"[..]
                        } else {
                            &b"b\n"[..]
                        }
                    })
                    .collect()
            })
            .collect();
        for a in &inputs {
            for b in &inputs {
                for method in [Alignment::Myers, Alignment::Histogram] {
                    let script = edits(a, b, method, &mut 0)?;
                    assert_eq!(super::render(a, b, &script, 0..a.len()), *b);
                    if matches!(method, Alignment::Myers) {
                        let distance: usize =
                            script.iter().map(|e| e.base.len() + e.side.len()).sum();
                        assert_eq!(distance, a.len() + b.len() - 2 * lcs(a, b));
                    }
                }
            }
        }
        Ok(())
    }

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
        let Ok(edits) = edits(&base, &side, Alignment::Histogram, &mut work) else {
            panic!("bounded line search exceeded its budget");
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
            "10x disjoint lines performed {large} search steps after {small}"
        );
        assert!(
            huge <= large.saturating_mul(20),
            "10x disjoint lines performed {huge} search steps after {large}"
        );
    }
}

#[cfg(test)]
mod merge_file_tests {
    use alloc::vec::Vec;

    use super::{ConflictStyle, Favor, FileOptions, MergeError, merge_file};

    fn run(
        base: &str,
        ours: &str,
        theirs: &str,
        style: ConflictStyle,
        favor: Favor,
    ) -> Result<(Vec<u8>, usize), MergeError> {
        let lines = |text: &str| -> Vec<u8> {
            text.split(' ')
                .flat_map(|line| line.bytes().chain(Some(b'\n')))
                .collect()
        };
        let options = FileOptions {
            style,
            favor,
            labels: [b"o", b"b", b"t"],
            marker_width: 7,
        };
        let merged = merge_file(&lines(base), &lines(ours), &lines(theirs), &options)?;
        Ok((merged.output, merged.conflicts))
    }

    fn shown(output: &[u8]) -> Vec<u8> {
        output
            .iter()
            .map(|&byte| if byte == b'\n' { b' ' } else { byte })
            .collect()
    }

    /// Expected text is C Git 2.56 `merge-file -p` output with newlines shown
    /// as spaces, captured from independent fixtures.
    #[test]
    fn styles_and_favors_match_recorded_git_output() -> Result<(), MergeError> {
        use ConflictStyle::{Diff3, Merge, Zdiff3};
        use Favor::{None as Plain, Ours, Theirs, Union};
        let cases: &[(&str, &str, &str, ConflictStyle, Favor, &str, usize)] = &[
            (
                "1 2 3 4 5",
                "1 A 3 4 X",
                "1 B 3 4 Y",
                Merge,
                Plain,
                "1 <<<<<<< o A 3 4 X ======= B 3 4 Y >>>>>>> t ",
                1,
            ),
            (
                "1 2 3 4 5",
                "1 A 3 4 X",
                "1 B 3 4 Y",
                Diff3,
                Plain,
                "1 <<<<<<< o A ||||||| b 2 ======= B >>>>>>> t 3 4 <<<<<<< o X ||||||| b 5 ======= Y >>>>>>> t ",
                2,
            ),
            (
                "1 2 3 4 5",
                "1 A 3 4 X",
                "1 B 3 4 Y",
                Zdiff3,
                Plain,
                "1 <<<<<<< o A ||||||| b 2 ======= B >>>>>>> t 3 4 <<<<<<< o X ||||||| b 5 ======= Y >>>>>>> t ",
                2,
            ),
            (
                "1 2 3 4 5",
                "1 A 3 4 X",
                "1 B 3 4 Y",
                Merge,
                Ours,
                "1 A 3 4 X ",
                0,
            ),
            (
                "1 2 3 4 5",
                "1 A 3 4 X",
                "1 B 3 4 Y",
                Merge,
                Theirs,
                "1 B 3 4 Y ",
                0,
            ),
            (
                "1 2 3 4 5",
                "1 A 3 4 X",
                "1 B 3 4 Y",
                Merge,
                Union,
                "1 A 3 4 X B 3 4 Y ",
                0,
            ),
            (
                "1 2 g0 g1 g2 g3 5 6",
                "1 A g0 g1 g2 g3 X 6",
                "1 B g0 g1 g2 g3 Y 6",
                Merge,
                Plain,
                "1 <<<<<<< o A ======= B >>>>>>> t g0 g1 g2 g3 <<<<<<< o X ======= Y >>>>>>> t 6 ",
                2,
            ),
            (
                "1 2 } } } } } 5 6",
                "1 A } } } } } X 6",
                "1 B } } } } } Y 6",
                Merge,
                Plain,
                "1 <<<<<<< o A } } } } } X ======= B } } } } } Y >>>>>>> t 6 ",
                1,
            ),
            (
                "1 2 } } k } } 5 6",
                "1 A } } k } } X 6",
                "1 B } } k } } Y 6",
                Merge,
                Plain,
                "1 <<<<<<< o A ======= B >>>>>>> t } } k } } <<<<<<< o X ======= Y >>>>>>> t 6 ",
                2,
            ),
            (
                "1 2 3 4 5",
                "1 x c1 c2 c3 c4 y 5",
                "1 p c1 c2 c3 c4 q 5",
                Merge,
                Plain,
                "1 <<<<<<< o x ======= p >>>>>>> t c1 c2 c3 c4 <<<<<<< o y ======= q >>>>>>> t 5 ",
                2,
            ),
            (
                "1 2 3 4 5",
                "1 x c1 c2 c3 c4 y 5",
                "1 p c1 c2 c3 c4 q 5",
                Zdiff3,
                Plain,
                "1 <<<<<<< o x c1 c2 c3 c4 y ||||||| b 2 3 4 ======= p c1 c2 c3 c4 q >>>>>>> t 5 ",
                1,
            ),
            (
                "1 2 3 4 5",
                "1 x c1 c2 c3 c4 y 5",
                "1 p c1 c2 c3 c4 q 5",
                Merge,
                Union,
                "1 x p c1 c2 c3 c4 y q 5 ",
                0,
            ),
            (
                "1 2 3 4 5",
                "1 same x 5",
                "1 same y 5",
                Merge,
                Plain,
                "1 same <<<<<<< o x ======= y >>>>>>> t 5 ",
                1,
            ),
            (
                "1 2 3 4 5",
                "1 same x 5",
                "1 same y 5",
                Diff3,
                Plain,
                "1 <<<<<<< o same x ||||||| b 2 3 4 ======= same y >>>>>>> t 5 ",
                1,
            ),
            (
                "1 2 3 4 5",
                "1 same x 5",
                "1 same y 5",
                Zdiff3,
                Plain,
                "1 same <<<<<<< o x ||||||| b 2 3 4 ======= y >>>>>>> t 5 ",
                1,
            ),
            (
                "1 2 g 5 6",
                "1 A G X 6",
                "1 B g Y 6",
                Merge,
                Plain,
                "1 <<<<<<< o A G X ======= B g Y >>>>>>> t 6 ",
                1,
            ),
            (
                "1 2 g1 g2 g3 g4 5 6",
                "1 A G1 g2 g3 g4 X 6",
                "1 B g1 g2 g3 g4 Y 6",
                Merge,
                Plain,
                "1 <<<<<<< o A G1 g2 g3 g4 X ======= B g1 g2 g3 g4 Y >>>>>>> t 6 ",
                1,
            ),
            (
                "1 2 3",
                "1 3",
                "1 B 3",
                Diff3,
                Plain,
                "1 <<<<<<< o ||||||| b 2 ======= B >>>>>>> t 3 ",
                1,
            ),
            (
                "1 3",
                "1 A 3",
                "1 B 3",
                Diff3,
                Plain,
                "1 <<<<<<< o A ||||||| b ======= B >>>>>>> t 3 ",
                1,
            ),
            (
                "1 2 3",
                "1 x c y 3",
                "1 c 3",
                Merge,
                Plain,
                "1 <<<<<<< o x c y ======= c >>>>>>> t 3 ",
                1,
            ),
            (
                "1 2 3 4",
                "1 2a 3 4",
                "1 2a 3 4b",
                Diff3,
                Plain,
                "1 2a 3 4b ",
                0,
            ),
        ];
        for &(base, ours, theirs, style, favor, expected, conflicts) in cases {
            let (output, count) = run(base, ours, theirs, style, favor)?;
            assert_eq!(
                (shown(&output), count),
                (expected.as_bytes().to_vec(), conflicts),
                "{base} / {ours} / {theirs} {style:?} {favor:?}"
            );
        }
        Ok(())
    }

    #[test]
    fn crlf_inputs_use_crlf_markers() -> Result<(), MergeError> {
        let options = FileOptions {
            style: ConflictStyle::Diff3,
            favor: Favor::None,
            labels: [b"o", b"b", b"t"],
            marker_width: 3,
        };
        let merged = merge_file(
            b"1\r\n2\r\n3\r\n",
            b"1\r\nA\r\n3\r\n",
            b"1\r\nB\r\n3\r\n",
            &options,
        )?;
        assert_eq!(
            merged.output,
            b"1\r\n<<< o\r\nA\r\n||| b\r\n2\r\n===\r\nB\r\n>>> t\r\n3\r\n"
        );
        assert_eq!(merged.conflicts, 1);
        Ok(())
    }

    #[test]
    fn unterminated_lines_gain_a_newline_before_markers() -> Result<(), MergeError> {
        let options = FileOptions {
            style: ConflictStyle::Merge,
            favor: Favor::None,
            labels: [b"o", b"b", b"t"],
            marker_width: 7,
        };
        let merged = merge_file(b"1\n2\n", b"1\n2\nnonl", b"1\n2\nother", &options)?;
        assert_eq!(
            merged.output,
            b"1\n2\n<<<<<<< o\nnonl\n=======\nother\n>>>>>>> t\n"
        );
        Ok(())
    }
}

#[test]
fn line_keys_drop_exactly_c_locale_whitespace() {
    for byte in 0..=255 {
        let key = line_key(&[b'a', byte, b'b'], LineSpace::All);
        if b" \t\n\x0b\x0c\r".contains(&byte) {
            assert_eq!(key, b"ab");
        } else {
            assert_eq!(key, [b'a', byte, b'b']);
        }
    }
}
