//! Backward projection of selected postimage line ranges through blob diffs.

use std::{
    collections::{HashMap, HashSet},
    io::Write,
    ops::Range,
};

use crate::diff_options::{
    funcname,
    heading::{Heading, Headings},
};
use rgit_kernel::tree::TreeMode;
use similar::{DiffOp, DiffTag};

use super::{IdSet, Node, TreeChanges};
use crate::{
    Error, ObjectId,
    diff::{Version, render_line_trace},
    diff_options::{DiffAlgorithm, alignment::align_text, is_binary, write_line},
    inspection::{IdMap, InspectionObjects, find_tree_entry, store_corrupt, validate_path},
    log_show::{CommitDiff, FileChange, HistoryDiff},
};

/// A line selection in the starting revision.
pub struct LineTrace {
    pub(super) path: Vec<u8>,
    selection: Selection,
}

enum Selection {
    Numeric(Range<usize>),
    Range { start: LineStart, end: LineEnd },
    Function(Vec<u8>),
}

enum LineStart {
    Line(usize),
    Regex(crate::grep::Pattern),
}

enum LineEnd {
    Line(usize),
    Plus(usize),
    Minus(usize),
    Regex(crate::grep::Pattern),
    ToEof,
}

impl LineTrace {
    /// Skip complete regex endpoints before interpreting a colon as the
    /// path separator. Function names can contain escaped colons.
    pub fn split_argument(input: &[u8]) -> Result<(&[u8], &[u8]), Error> {
        let mut tail = input;
        if let Some(function) = input.strip_prefix(b":") {
            tail = function;
        } else {
            if let Some(start) = tail.strip_prefix(b"/") {
                tail = parse_slash_regex(start)?.1;
            } else {
                tail = &tail[tail.iter().take_while(|b| b.is_ascii_digit()).count()..];
            }
            if let Some(end) = tail.strip_prefix(b",/") {
                tail = parse_slash_regex(end)?.1;
            }
        }
        let mut escaped = false;
        for (i, &byte) in tail.iter().enumerate() {
            if byte == b':' && !escaped {
                return Ok((&input[..input.len() - tail.len() + i], &tail[i + 1..]));
            }
            escaped = byte == b'\\' && !escaped;
        }
        Err(invalid())
    }

    pub fn new(path: Vec<u8>, specification: &[u8]) -> Result<Self, Error> {
        validate_path(&path)?;
        if let Some(name) = specification.strip_prefix(b":") {
            if name.is_empty() {
                return Err(invalid());
            }
            return Ok(Self {
                path,
                selection: Selection::Function(name.to_vec()),
            });
        }
        let number = |text: &[u8]| {
            std::str::from_utf8(text)
                .ok()?
                .parse::<usize>()
                .ok()
                .filter(|&n| n != 0)
        };
        let (start, rest) = if let Some(after_slash) = specification.strip_prefix(b"/") {
            let (pattern, rest) = parse_slash_regex(after_slash)?;
            let compiled = crate::grep::Pattern::compile(&pattern, false, false)?;
            (LineStart::Regex(compiled), rest)
        } else {
            let comma = specification
                .iter()
                .position(|&b| b == b',')
                .ok_or_else(invalid)?;
            let start = number(&specification[..comma]).ok_or_else(invalid)?;
            (LineStart::Line(start), &specification[comma..])
        };
        if rest.is_empty() {
            if matches!(start, LineStart::Regex(_)) {
                return Ok(Self {
                    path,
                    selection: Selection::Range {
                        start,
                        end: LineEnd::ToEof,
                    },
                });
            }
            return Err(invalid());
        }
        let end_spec = rest.strip_prefix(b",").ok_or_else(invalid)?;
        let end = if let Some(count) = end_spec.strip_prefix(b"+") {
            let count = parse_offset(count)?;
            LineEnd::Plus(count)
        } else if let Some(count) = end_spec.strip_prefix(b"-") {
            let count = parse_offset(count)?;
            LineEnd::Minus(count)
        } else if let Some(after_slash) = end_spec.strip_prefix(b"/") {
            let (pattern, tail) = parse_slash_regex(after_slash)?;
            if !tail.is_empty() {
                return Err(invalid());
            }
            let compiled = crate::grep::Pattern::compile(&pattern, false, false)?;
            LineEnd::Regex(compiled)
        } else {
            LineEnd::Line(number(end_spec).ok_or_else(invalid)?)
        };
        if let (LineStart::Line(start_line), LineEnd::Line(end_line)) = (&start, &end) {
            return Ok(Self {
                path,
                selection: Selection::Numeric(
                    (*start_line).min(*end_line) - 1..(*start_line).max(*end_line),
                ),
            });
        }
        if let (LineStart::Line(start_line), LineEnd::Plus(count)) = (&start, &end) {
            let end_line = start_line.checked_add(*count - 1).ok_or_else(invalid)?;
            return Ok(Self {
                path,
                selection: Selection::Numeric(*start_line - 1..end_line),
            });
        }
        Ok(Self {
            path,
            selection: Selection::Range { start, end },
        })
    }
}

fn parse_offset(text: &[u8]) -> Result<usize, Error> {
    let value = std::str::from_utf8(text)
        .ok()
        .and_then(|s| s.parse::<usize>().ok())
        .ok_or_else(invalid)?;
    if value == 0 {
        return Err(Error::UnsupportedCapability("-L invalid empty range"));
    }
    Ok(value)
}

fn parse_slash_regex(input: &[u8]) -> Result<(Vec<u8>, &[u8]), Error> {
    let mut pattern = Vec::new();
    let mut in_class = false;
    let mut i = 0;
    while i < input.len() {
        let byte = input[i];
        if byte == b'\\' && !in_class {
            let next = *input.get(i + 1).ok_or_else(invalid)?;
            if next == b'/' {
                pattern.push(b'/');
            } else {
                pattern.push(b'\\');
                pattern.push(next);
            }
            i += 2;
            continue;
        }
        if byte == b'[' && !in_class {
            in_class = true;
            pattern.push(byte);
            i += 1;
            continue;
        }
        if byte == b']' && in_class {
            in_class = false;
            pattern.push(byte);
            i += 1;
            continue;
        }
        if byte == b'/' && !in_class {
            if pattern.is_empty() {
                return Err(invalid());
            }
            return Ok((pattern, &input[i + 1..]));
        }
        pattern.push(byte);
        i += 1;
    }
    Err(invalid())
}

fn resolve_range(data: &[u8], start: &LineStart, end: &LineEnd) -> Result<Range<usize>, Error> {
    let all_lines: Vec<&[u8]> = lines(data)
        .map(|line| line.strip_suffix(b"\n").unwrap_or(line))
        .collect();
    let count = all_lines.len();
    let mut states = Vec::new();
    let mut work = super::FILTER_WORK_LIMIT;
    let start_idx = match start {
        LineStart::Line(line) => line - 1,
        LineStart::Regex(pattern) => {
            let mut found = None;
            for (index, line) in all_lines.iter().enumerate() {
                if pattern.matches(line, &mut states, &mut work)? {
                    found = Some(index);
                    break;
                }
            }
            found.ok_or(Error::UnsupportedCapability(
                "-L regex did not match any line",
            ))?
        }
    };
    if start_idx >= count {
        return Err(Error::UnsupportedCapability(
            "-L start is past the end of the file",
        ));
    }
    let range = match end {
        LineEnd::Line(line) => {
            let end_idx = line - 1;
            start_idx.min(end_idx)..start_idx.max(end_idx) + 1
        }
        LineEnd::Plus(n) => start_idx..start_idx.saturating_add(*n),
        LineEnd::Minus(n) => start_idx.saturating_sub(*n - 1)..start_idx + 1,
        LineEnd::ToEof => start_idx..count,
        LineEnd::Regex(pattern) => {
            let mut found = None;
            for (index, line) in all_lines.iter().enumerate().skip(start_idx + 1) {
                if pattern.matches(line, &mut states, &mut work)? {
                    found = Some(index);
                    break;
                }
            }
            let end_idx = found.ok_or(Error::UnsupportedCapability(
                "-L end regex did not match any line",
            ))?;
            start_idx..end_idx + 1
        }
    };
    Ok(range)
}

/// Match the expression only on function headers. The next header, even
/// one which does not match the expression, ends this function's range.
fn function_range(
    driver: Option<&Heading>,
    data: &[u8],
    expression: &[u8],
) -> Result<Range<usize>, Error> {
    let pattern = crate::grep::Pattern::compile(expression, false, false)?;
    let mut states = Vec::new();
    let mut work = super::FILTER_WORK_LIMIT;
    let mut start = None;
    let mut end = 0;
    for (index, line) in lines(data).enumerate() {
        end = index + 1;
        let line = line.strip_suffix(b"\n").unwrap_or(line);
        let header = match driver {
            Some(driver) => driver.is_header(line, &mut states, &mut work)?,
            None => line
                .first()
                .is_some_and(|b| b.is_ascii_alphabetic() || b"_$".contains(b)),
        };
        if header {
            if let Some(first) = start {
                return Ok(first..index);
            }
            if pattern.matches(line, &mut states, &mut work)? {
                start = Some(index);
            }
        }
    }
    start
        .map(|first| first..end)
        .ok_or(Error::UnsupportedCapability(
            "-L function name did not match any header",
        ))
}

fn invalid() -> Error {
    Error::UnsupportedCapability("-L requires start,end:path or start,+count:path")
}

type Lines = Vec<Range<usize>>;
type Entry = Option<(TreeMode, ObjectId)>;
const MAX_LINES: usize = 1_000_000;
const MAX_CLAIMS: usize = 4_000_000;

pub(super) struct Trace {
    pub(super) parents: Vec<ObjectId>,
    pub(super) output: Option<(CommitDiff, Vec<FileChange>)>,
}

pub(super) struct TraceOptions {
    pub(super) first_parent: bool,
    pub(super) style: HistoryDiff,
    pub(super) algorithm: DiffAlgorithm,
    pub(super) abbreviation: usize,
}

pub(super) fn walk(
    repo: &crate::Repository,
    changes: &mut TreeChanges,
    nodes: &IdMap<Node>,
    tip: ObjectId,
    excluded: &IdSet,
    spec: &LineTrace,
    options: TraceOptions,
) -> Result<HashMap<ObjectId, Trace>, Error> {
    if excluded.contains(&tip) {
        return Ok(HashMap::new());
    }
    let first_parent = options.first_parent;
    let mut state = TraceState::new(repo, changes, tip, nodes[&tip].tree, spec, options)?;
    let parents = |id: ObjectId| {
        let parents = &nodes[&id].parents;
        &parents[..if first_parent {
            parents.len().min(1)
        } else {
            parents.len()
        }]
    };
    let mut children = HashMap::<_, usize>::new();
    let mut seen = HashSet::new();
    let mut pending = vec![tip];
    while let Some(id) = pending.pop() {
        if excluded.contains(&id) || !seen.insert(id) {
            continue;
        }
        for &parent in parents(id)
            .iter()
            .filter(|parent| !excluded.contains(*parent))
        {
            *children.entry(parent).or_default() += 1;
            pending.push(parent);
        }
    }
    let mut entries = HashMap::new();
    let mut ready = vec![tip];
    let mut visited = 0;
    while let Some(id) = ready.pop() {
        visited += 1;
        if state.claims.contains_key(&id) {
            let entry = state.step(
                changes,
                id,
                nodes[&id].tree,
                &nodes[&id].parents,
                |parent| Ok(nodes[&parent].tree),
                |parent| excluded.contains(&parent),
            )?;
            entries.insert(id, entry);
        }
        for &parent in parents(id)
            .iter()
            .filter(|parent| !excluded.contains(*parent))
        {
            let count = children
                .get_mut(&parent)
                .ok_or_else(|| store_corrupt("Missing line history edge"))?;
            *count -= 1;
            if *count == 0 {
                ready.push(parent);
            }
        }
    }
    if visited != seen.len() {
        return Err(store_corrupt("Cyclic line history"));
    }
    Ok(entries)
}

/// A claim is a path and the ranges inherited from its children. Both
/// walkers share projection, rename selection, and cumulative budgets.
pub(super) struct TraceState<'a> {
    headings: Option<Headings<'a>>,
    options: TraceOptions,
    claims: HashMap<ObjectId, Lines>,
    paths: HashMap<ObjectId, Vec<u8>>,
    files: HashMap<(ObjectId, Vec<u8>), Entry>,
    remaining: usize,
    rendered: usize,
    claims_left: usize,
}

impl<'a> TraceState<'a> {
    pub(super) fn new(
        repo: &'a crate::Repository,
        changes: &mut TreeChanges,
        tip: ObjectId,
        tree: ObjectId,
        spec: &LineTrace,
        options: TraceOptions,
    ) -> Result<Self, Error> {
        let root = find_tree_entry(&mut changes.objects, tree, &spec.path)?;
        let mut remaining = 512 * 1024 * 1024;
        let root = load(&mut changes.objects, root, &mut remaining)?.ok_or(
            Error::UnsupportedCapability("-L path is missing from the starting revision"),
        )?;
        let count = lines(&root.data).count();
        if count > MAX_LINES || is_binary(&[], &root.data) {
            return Err(Error::UnsupportedCapability(
                "-L requires bounded text input",
            ));
        }
        let (range, headings) = match &spec.selection {
            Selection::Numeric(range) => (range.clone(), None),
            Selection::Range { start, end } => (resolve_range(&root.data, start, end)?, None),
            Selection::Function(expression) => {
                let mut headings = Headings::new(repo, &[], None, Vec::new(), true);
                let range = function_range(
                    headings.for_path(&spec.path)?.heading,
                    &root.data,
                    expression,
                )?;
                (range, Some(headings))
            }
        };
        if count <= range.start {
            return Err(Error::UnsupportedCapability(
                "-L start is past the end of the file",
            ));
        }
        let initial = range.start..range.end.min(count);

        Ok(Self {
            headings,
            options,
            claims: HashMap::from([(tip, std::iter::once(initial).collect())]),
            paths: HashMap::from([(tip, spec.path.clone())]),
            files: HashMap::new(),
            remaining,
            rendered: 0,
            claims_left: MAX_CLAIMS,
        })
    }

    pub(super) fn pending(&self) -> bool {
        !self.claims.is_empty()
    }

    pub(super) fn path(&self, id: ObjectId) -> Option<&[u8]> {
        self.paths.get(&id).map(Vec::as_slice)
    }

    /// A negative Bloom result proves the first parent explains every
    /// selected line, including at a merge. Preserve other incoming claims.
    pub(super) fn carry(&mut self, id: ObjectId, parent: ObjectId) -> Result<(), Error> {
        let mut selected = self
            .claims
            .remove(&id)
            .ok_or_else(|| store_corrupt("Missing line history claim"))?;
        let path = self
            .paths
            .remove(&id)
            .ok_or_else(|| store_corrupt("Missing line history path"))?;
        normalize(&mut selected);
        self.paths.entry(parent).or_insert(path);
        self.claims_left = self
            .claims_left
            .checked_sub(selected.len())
            .ok_or_else(|| store_corrupt("Line history range limit exceeded"))?;
        match self.claims.entry(parent) {
            std::collections::hash_map::Entry::Vacant(slot) => {
                slot.insert(selected);
            }
            std::collections::hash_map::Entry::Occupied(mut slot) => {
                slot.get_mut().extend(selected)
            }
        }
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn step(
        &mut self,
        changes: &mut TreeChanges,
        id: ObjectId,
        tree: ObjectId,
        all: &[ObjectId],
        parent_tree: impl Fn(ObjectId) -> Result<ObjectId, Error>,
        excluded: impl Fn(ObjectId) -> bool,
    ) -> Result<Trace, Error> {
        let Self {
            headings,
            options,
            claims,
            paths,
            files,
            remaining,
            rendered,
            claims_left,
        } = self;
        let mut selected = claims
            .remove(&id)
            .ok_or_else(|| store_corrupt("Missing line history claim"))?;
        normalize(&mut selected);
        let path = paths
            .remove(&id)
            .ok_or_else(|| store_corrupt("Missing line history path"))?;
        let mut next = Vec::new();
        let mut output = None;
        let parent_ids = if options.first_parent {
            &all[..all.len().min(1)]
        } else {
            all
        };
        // A merge never renders a line-range patch, even with
        // --first-parent; it is listed when it changes the range against
        // every followed parent (PWR-504, matching Git).
        let merge = all.len() > 1;
        let mut every_parent_changed = true;
        let parent_choices = if parent_ids.is_empty() {
            std::iter::once(None).collect::<Vec<_>>()
        } else {
            parent_ids.iter().copied().map(Some).collect()
        };
        for parent in parent_choices {
            if let Some(parent) = parent
                && changes.same_entry(parent_tree(parent)?, tree, &path)?
            {
                every_parent_changed = false;
                next.clear();
                next.push((parent, selected, path));
                break;
            }
            let mut from = path.clone();
            let mut before = parent
                .map(|id| file_at(changes, files, parent_tree(id)?, &path))
                .transpose()?
                .flatten();
            let after = file_at(changes, files, tree, &path)?;
            if let Some(parent) = parent
                && before.is_none()
                && after.is_some()
            {
                let old = parent_tree(parent)?;
                let all = changes.between(Some(old), tree, &[])?;
                if let Some(rename) = changes.renames(&all)?.remove(&path) {
                    from = rename.from;
                    before = file_at(changes, files, old, &from)?;
                }
            }
            let single = parent_ids.len() <= 1;
            let (inherited, projected) = project(
                &mut changes.objects,
                before,
                after,
                &selected,
                (from.as_slice(), path.as_slice()),
                options,
                single && !merge,
                headings.as_mut(),
                remaining,
            )?;
            if projected.is_none() {
                every_parent_changed = false;
            }
            if projected.is_none() && !single {
                // Prefer a merge parent that already explains the entire selection.
                next.clear();
                if let Some(parent) = parent {
                    next.push((parent, inherited, from));
                }
                break;
            }
            if let Some(parent) = parent
                && !inherited.is_empty()
            {
                next.push((parent, inherited, from));
            }
            if single {
                output = projected;
            }
        }
        if merge {
            output = every_parent_changed.then(|| (CommitDiff::default(), Vec::new()));
        }
        if let Some((diff, _)) = &output {
            *rendered = rendered.saturating_add(diff.patch.len());
            if *rendered > 512 * 1024 * 1024 {
                return Err(store_corrupt("Line history patch limit exceeded"));
            }
        }
        let mut display = Vec::new();
        for (parent, inherited, from) in next {
            if !excluded(parent) {
                // A parent reached through several children keeps the
                // first path, as one file name per commit is traced.
                paths.entry(parent).or_insert(from);
                *claims_left = claims_left
                    .checked_sub(inherited.len())
                    .ok_or_else(|| store_corrupt("Line history range limit exceeded"))?;
                claims.entry(parent).or_default().extend(inherited);
                display.push(parent);
            }
        }
        Ok(Trace {
            parents: display,
            output,
        })
    }
}

fn file_at(
    changes: &mut TreeChanges,
    files: &mut HashMap<(ObjectId, Vec<u8>), Entry>,
    tree: ObjectId,
    path: &[u8],
) -> Result<Entry, Error> {
    if let Some(&entry) = files.get(&(tree, path.to_vec())) {
        return Ok(entry);
    }
    let entry = find_tree_entry(&mut changes.objects, tree, path)?;
    files.insert((tree, path.to_vec()), entry);
    Ok(entry)
}

fn load(
    objects: &mut InspectionObjects,
    entry: Entry,
    remaining: &mut usize,
) -> Result<Option<Version>, Error> {
    let Some((mode, id)) = entry else {
        return Ok(None);
    };
    if !matches!(mode, TreeMode::File | TreeMode::Executable) {
        return Err(Error::UnsupportedCapability("-L requires a regular file"));
    }
    let (kind, data) = objects.read(id)?;
    if kind != crate::ObjectKind::Blob {
        return Err(Error::UnexpectedKind {
            expected: crate::ObjectKind::Blob,
            actual: kind,
        });
    }
    *remaining = remaining
        .checked_sub(data.len())
        .ok_or_else(|| store_corrupt("Line history blob limit exceeded"))?;
    Ok(Some(Version {
        id,
        mode: crate::inspection::tree_mode_bits(mode),
        data,
    }))
}

fn lines(data: &[u8]) -> impl Iterator<Item = &[u8]> {
    data.split_inclusive(|&b| b == b'\n')
}

type Projection = (Lines, Option<(CommitDiff, Vec<FileChange>)>);

#[allow(clippy::too_many_arguments)]
fn project(
    objects: &mut InspectionObjects,
    before: Entry,
    after: Entry,
    selected: &[Range<usize>],
    (from, path): (&[u8], &[u8]),
    options: &TraceOptions,
    single: bool,
    mut headings: Option<&mut Headings<'_>>,
    remaining: &mut usize,
) -> Result<Projection, Error> {
    if before.map(|(_, id)| id) == after.map(|(_, id)| id) {
        return Ok((selected.to_vec(), None));
    }
    let before = load(objects, before, remaining)?;
    let after = load(objects, after, remaining)?
        .ok_or_else(|| store_corrupt("Missing file in line history"))?;
    let old_data = before.as_ref().map_or(&[][..], |v| v.data.as_slice());
    if is_binary(old_data, &after.data) {
        return Err(Error::UnsupportedCapability("-L on binary files"));
    }
    let old = lines(old_data).take(MAX_LINES + 1).collect::<Vec<_>>();
    let new = lines(&after.data).take(MAX_LINES + 1).collect::<Vec<_>>();
    if old.len() > MAX_LINES || new.len() > MAX_LINES {
        return Err(store_corrupt("Line history file line limit exceeded"));
    }
    let ops = align_text(&old, &new, options.algorithm, &[], Some([&old, &new]));
    let mut inherited = Vec::new();
    let mut hunks = Vec::new();
    let mut changed = false;
    let mut first_op = 0;
    for selection in selected {
        first_op += ops[first_op..].partition_point(|op| op.new_range().end < selection.start);
        let relevant = &ops[first_op..];
        let end = relevant.partition_point(|op| op.new_range().start <= selection.end);
        let relevant = &relevant[..end];
        let mut touched = false;
        for op in relevant {
            let (old, new) = (op.old_range(), op.new_range());
            let clip = intersection(selection, &new);
            if op.tag() == DiffTag::Equal {
                if !clip.is_empty() {
                    inherited
                        .push(old.start + clip.start - new.start..old.start + clip.end - new.start);
                }
            } else if !clip.is_empty()
                || new.is_empty() && selection.start < new.start && new.start < selection.end
            {
                touched = true;
                if !old.is_empty() {
                    inherited.push(old);
                }
            }
        }
        if touched {
            changed = true;
            if single && options.style == HistoryDiff::Patch {
                let heading = headings
                    .as_deref_mut()
                    .map(|h| h.for_path(from))
                    .transpose()?;
                render_hunk(
                    &mut hunks,
                    &old,
                    &new,
                    relevant,
                    selection,
                    heading.map(|h| (h.heading, &ops[..first_op])),
                )?;
            }
        }
    }
    let output = if changed {
        let mut diff = CommitDiff::default();
        let mut files = Vec::new();
        if !hunks.is_empty() {
            render_line_trace(
                &mut diff.patch,
                from,
                path,
                before.as_ref(),
                &after,
                &hunks,
                options.abbreviation,
            )?;
        }
        if matches!(
            options.style,
            HistoryDiff::NameOnly | HistoryDiff::NameStatus
        ) {
            files.push(FileChange {
                path: path.to_vec(),
                before: None,
                status: if before.is_none() { b'A' } else { b'M' },
                score: 0,
            });
        }
        Some((diff, files))
    } else {
        None
    };
    Ok((inherited, output))
}

fn intersection(range: &Range<usize>, other: &Range<usize>) -> Range<usize> {
    range.start.max(other.start)..range.end.min(other.end)
}

fn normalize(ranges: &mut Lines) {
    ranges.sort_unstable_by_key(|range| range.start);
    let mut kept = 0;
    for i in 0..ranges.len() {
        if kept != 0 && ranges[i].start <= ranges[kept - 1].end {
            ranges[kept - 1].end = ranges[kept - 1].end.max(ranges[i].end);
        } else {
            ranges[kept] = ranges[i].clone();
            kept += 1;
        }
    }
    ranges.truncate(kept);
}

fn render_hunk(
    out: &mut Vec<u8>,
    old: &[&[u8]],
    new: &[&[u8]],
    ops: &[DiffOp],
    selection: &Range<usize>,
    heading: Option<(Option<&Heading>, &[DiffOp])>,
) -> Result<(), Error> {
    let mut first = None;
    let mut deleted = 0;
    let mut body = Vec::new();
    for op in ops {
        let (old_range, new_range) = (op.old_range(), op.new_range());
        let clip = intersection(selection, &new_range);
        if clip.is_empty()
            && !new_range.is_empty()
            && !(heading.is_some() && new_range.start == selection.end)
        {
            continue;
        }
        if op.tag() == DiffTag::Equal {
            first.get_or_insert(old_range.start + clip.start - new_range.start + 1);
            deleted += clip.len();
            for line in &new[clip] {
                write_line(&mut body, b' ', line);
            }
        } else {
            let leading = selection.start <= new_range.start;
            let index = if leading {
                old_range.start
            } else {
                old_range.end
            };
            first.get_or_insert(if old.is_empty() { 0 } else { index + 1 });
            if leading {
                deleted += old_range.len();
                for line in &old[old_range] {
                    write_line(&mut body, b'-', line);
                }
            }
            if !clip.is_empty() {
                for line in &new[clip] {
                    write_line(&mut body, b'+', line);
                }
            }
        }
    }
    if let Some(first) = first {
        write!(
            out,
            "@@ -{first},{deleted} +{},{} @@",
            selection.start + 1,
            selection.len()
        )?;
        if let Some((driver, preceding)) = heading {
            let mut states = Vec::new();
            let mut budget = super::FILTER_WORK_LIMIT;
            // Git gets the heading from the untrimmed hunk. Its context
            // spans at least the requested range, so even edits before
            // that range can join the hunk and move the heading back.
            let context = selection.len().max(3);
            let first_edit = ops
                .iter()
                .position(|op| op.tag() != DiffTag::Equal)
                .unwrap_or(0);
            let mut start = ops[first_edit].old_range().start;
            for op in ops[..first_edit].iter().rev().chain(preceding.iter().rev()) {
                if op.tag() == DiffTag::Equal && op.old_range().len() > 2 * context {
                    break;
                }
                if op.tag() != DiffTag::Equal {
                    start = op.old_range().start;
                }
            }
            for &line in old[..start.saturating_sub(context)].iter().rev() {
                let title = match driver {
                    Some(rule) => rule.select(line, &mut states, &mut budget)?,
                    None => line
                        .first()
                        .is_some_and(|b| b.is_ascii_alphabetic() || b"_$".contains(b))
                        .then_some(line),
                };
                if let Some(title) = title {
                    if let Some(title) = funcname::clip(title) {
                        out.push(b' ');
                        out.extend_from_slice(title);
                    }
                    break;
                }
            }
        }
        out.push(b'\n');
        out.extend_from_slice(&body);
    }
    Ok(())
}
