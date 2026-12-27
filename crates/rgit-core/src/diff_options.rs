//! Content options for porcelain diffs. Pair classification and byte-preserving
//! line alignment are shared by repository and standalone comparisons.

use std::{io::Write, ops::Range};

use similar::{DiffOp, DiffTag, group_diff_ops};

use crate::{Error, log_show::FileStat};

pub(crate) mod alignment;
#[doc(hidden)]
pub use alignment::alignment_work;
pub(crate) mod counts;
pub(crate) mod funcname;
pub(crate) mod heading;
pub mod moved;
mod words;
pub use words::WordDriver;

/// Line alignment shared with combined diffs.
pub(crate) fn line_ops(old: &[&[u8]], new: &[&[u8]], kind: DiffAlgorithm) -> Vec<DiffOp> {
    alignment::align(old, new, kind)
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum DiffAlgorithm {
    #[default]
    Myers,
    Minimal,
    Patience,
    Histogram,
}

impl DiffAlgorithm {
    pub fn parse(name: &[u8]) -> Result<Self, Error> {
        for (spelling, algorithm) in [
            (b"default".as_slice(), Self::Myers),
            (b"myers", Self::Myers),
            (b"minimal", Self::Minimal),
            (b"patience", Self::Patience),
            (b"histogram", Self::Histogram),
        ] {
            if name.eq_ignore_ascii_case(spelling) {
                return Ok(algorithm);
            }
        }
        Err(Error::UnsupportedCapability("unknown diff algorithm"))
    }
}

#[derive(Clone, Copy, Default, PartialEq, Eq)]
pub enum Whitespace {
    #[default]
    Exact,
    /// `--ignore-space-at-eol`: trailing whitespace, including CR, is ignored.
    AtEol,
    /// Ignore a single CR immediately before LF, preserving the line terminator.
    CrAtEol,
    Change,
    All,
}

#[derive(Clone, Copy)]
pub struct ContentDiff<'a> {
    pub anchors: &'a [Vec<u8>],
    /// Named drivers that would need an external text conversion.
    pub textconv_drivers: &'a [&'a [u8]],
    /// Caller's full configuration stack (`attr.tree`, `core.attributesFile`,
    /// `diff.<driver>.*`). `None` falls back to repository config and `-c`
    /// overrides.
    pub config_settings: Option<&'a [crate::store::config_stack::Setting]>,
    pub indent_heuristic: Option<bool>,
    /// Source and destination bytes before reversal and path quoting.
    pub prefixes: [&'a [u8]; 2],
    pub reverse_prefixes: bool,
    pub suppress_blank_empty: bool,
    pub context: usize,
    pub inter_hunk_context: usize,
    pub function_context: bool,
    pub whitespace: Whitespace,
    pub ignore_blank_lines: bool,
    pub binary: bool,
    /// Treat larger blobs as binary even without a NUL in the prefix.
    pub big_file_threshold: usize,
    /// An explicit algorithm overrides the repository's configured default.
    pub algorithm: Option<DiffAlgorithm>,
    /// Resolve abbreviated patch IDs using the repository default.
    pub auto_abbrev: bool,
    /// Printed ID length in patch headers. None retains full IDs.
    pub abbreviation: Option<usize>,
}

impl Default for ContentDiff<'_> {
    fn default() -> Self {
        Self {
            anchors: &[],
            textconv_drivers: &[],
            config_settings: None,
            indent_heuristic: None,
            prefixes: [b"a/", b"b/"],
            reverse_prefixes: false,
            suppress_blank_empty: false,
            context: 3,
            inter_hunk_context: 0,
            function_context: false,
            whitespace: Whitespace::Exact,
            ignore_blank_lines: false,
            binary: false,
            big_file_threshold: 512 * 1024 * 1024,
            algorithm: None,
            auto_abbrev: false,
            abbreviation: None,
        }
    }
}

impl ContentDiff<'_> {
    pub(crate) fn is_binary(&self, old: &[u8], new: &[u8]) -> bool {
        old.len().max(new.len()) > self.big_file_threshold || is_binary(old, new)
    }
}

/// Ordering is applied to classified pairs before producing any output format.
#[derive(Default, Clone, Copy)]
pub struct DiffOrder<'a> {
    pub patterns: &'a [Vec<u8>],
    pub start: Option<&'a [u8]>,
    pub skip: bool,
}

impl DiffOrder<'_> {
    pub fn load(path: &std::path::Path) -> Result<Vec<Vec<u8>>, Error> {
        let file = crate::text_plumbing::read_merge_input(path)?;
        Ok(file
            .data
            .split(|b| *b == b'\n')
            .filter(|p| !p.is_empty() && !p.starts_with(b"#"))
            .map(<[u8]>::to_vec)
            .collect())
    }

    pub fn apply<T>(&self, items: &mut Vec<T>, path: impl Fn(&T) -> &[u8]) -> Result<(), Error> {
        if !self.patterns.is_empty() {
            items.sort_by_cached_key(|item| {
                self.patterns
                    .iter()
                    .position(|pattern| {
                        let mut name = path(item);
                        loop {
                            if crate::store::glob::wild(pattern, name, false, false) {
                                return true;
                            }
                            let Some(pos) = name.iter().rposition(|b| *b == b'/') else {
                                return false;
                            };
                            name = &name[..pos];
                        }
                    })
                    .unwrap_or(usize::MAX)
            });
        }
        if let Some(start) = self.start {
            let pos = items
                .iter()
                .position(|item| path(item) == start)
                .ok_or_else(|| Error::MissingDiffPath(start.to_vec()))?;
            if self.skip {
                items.drain(..pos);
            } else {
                items.rotate_left(pos);
            }
        }
        Ok(())
    }
}

#[derive(Default)]
pub struct DiffFilter {
    include: u16,
    exclude: u16,
    all_or_none: bool,
}

impl DiffFilter {
    pub fn parse(text: &str) -> Result<Self, Error> {
        let mut filter = Self::default();
        for byte in text.bytes() {
            if byte == b'*' {
                filter.all_or_none = true;
            } else {
                let bit = status_bit(byte.to_ascii_uppercase()).ok_or(
                    Error::UnsupportedCapability("unknown diff-filter change class"),
                )?;
                if byte.is_ascii_lowercase() {
                    filter.exclude |= bit;
                } else {
                    filter.include |= bit;
                }
            }
        }
        Ok(filter)
    }

    pub(crate) fn all_or_none(&self) -> bool {
        self.all_or_none
    }

    pub(crate) fn matches(&self, status: u8) -> bool {
        status_bit(status).is_some_and(|bit| {
            (self.include == 0 || self.include & bit != 0) && self.exclude & bit == 0
        })
    }

    pub(crate) fn selects_all(&self, statuses: impl Iterator<Item = u8>) -> bool {
        self.all_or_none && statuses.into_iter().any(|status| self.matches(status))
    }
}

fn status_bit(status: u8) -> Option<u16> {
    b"ACDMRTUXB"
        .iter()
        .position(|&byte| byte == status)
        .map(|index| 1 << index)
}

#[derive(Debug, Clone, Copy, Eq, PartialEq)]
pub enum WhitespaceError {
    Trailing,
    Indent,
    /// `indent-with-non-tab`: a run of `tabwidth` spaces in the indent.
    IndentWithSpaces,
    /// `tab-in-indent`: a tab in the indent.
    TabInIndent,
    Conflict,
    BlankEof,
}

/// The `core.whitespace` / `whitespace` attribute error classes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct WhitespaceRules {
    pub blank_at_eol: bool,
    pub space_before_tab: bool,
    pub indent_with_non_tab: bool,
    pub tab_in_indent: bool,
    pub blank_at_eof: bool,
    pub cr_at_eol: bool,
    pub tab_width: usize,
}

impl Default for WhitespaceRules {
    fn default() -> Self {
        Self {
            blank_at_eol: true,
            space_before_tab: true,
            indent_with_non_tab: false,
            tab_in_indent: false,
            blank_at_eof: true,
            cr_at_eol: false,
            tab_width: 8,
        }
    }
}

/// The leading digits of a `tabwidth` value, when they name a valid width.
fn tab_width(value: &[u8]) -> Option<usize> {
    let digits = value
        .iter()
        .take_while(|byte| byte.is_ascii_digit())
        .count();
    std::str::from_utf8(&value[..digits])
        .ok()?
        .parse()
        .ok()
        .filter(|width| (1..=63).contains(width))
}

impl WhitespaceRules {
    /// The `tabwidth` values in `spec` that [`Self::parse`] ignores.
    pub fn ignored_tab_widths(spec: &[u8]) -> impl Iterator<Item = &[u8]> {
        spec.split(|&b| b == b',')
            .filter_map(|word| word.trim_ascii().strip_prefix(b"tabwidth="))
            .filter(|value| tab_width(value).is_none())
    }

    /// Every class a set `whitespace` attribute enables.
    pub fn all(tab_width: usize) -> Self {
        Self {
            indent_with_non_tab: true,
            tab_width,
            ..Self::default()
        }
    }

    /// No whitespace classes (an unset `whitespace` attribute).
    pub fn none() -> Self {
        Self {
            blank_at_eol: false,
            space_before_tab: false,
            blank_at_eof: false,
            ..Self::default()
        }
    }

    /// Parse a comma-separated rule list starting from Git's defaults.
    /// Unknown names and tab widths outside 1 to 63 are ignored, like C Git.
    pub fn parse(spec: &[u8]) -> Result<Self, Error> {
        let mut rules = Self::default();
        for word in spec.split(|&b| b == b',') {
            let word = word.trim_ascii();
            if word.is_empty() {
                continue;
            }
            if let Some(width) = word.strip_prefix(b"tabwidth=") {
                if let Some(width) = tab_width(width) {
                    rules.tab_width = width;
                }
                continue;
            }
            let (enable, name) = match word.strip_prefix(b"-") {
                Some(name) => (false, name),
                None => (true, word),
            };
            match name {
                b"blank-at-eol" => rules.blank_at_eol = enable,
                b"space-before-tab" => rules.space_before_tab = enable,
                b"indent-with-non-tab" => rules.indent_with_non_tab = enable,
                b"tab-in-indent" => rules.tab_in_indent = enable,
                b"blank-at-eof" => rules.blank_at_eof = enable,
                b"cr-at-eol" => rules.cr_at_eol = enable,
                b"trailing-space" => {
                    rules.blank_at_eol = enable;
                    rules.blank_at_eof = enable;
                }
                _ => {}
            }
        }
        if rules.tab_in_indent && rules.indent_with_non_tab {
            return Err(Error::UnsupportedCapability(
                "cannot enforce both tab-in-indent and indent-with-non-tab",
            ));
        }
        Ok(rules)
    }
}

pub struct CheckLine {
    pub number: usize,
    pub errors: Vec<WhitespaceError>,
    pub content: Vec<u8>,
}

pub struct CheckPath {
    pub path: Vec<u8>,
    pub lines: Vec<CheckLine>,
}

pub(crate) fn is_binary(old: &[u8], new: &[u8]) -> bool {
    old.iter()
        .take(8000)
        .chain(new.iter().take(8000))
        .any(|byte| *byte == 0)
}

pub(crate) struct TextChanges<'a> {
    old: Vec<&'a [u8]>,
    new: Vec<&'a [u8]>,
    hunks: Vec<Vec<DiffOp>>,
}

impl<'a> TextChanges<'a> {
    pub(crate) fn new(old: &'a [u8], new: &'a [u8], options: &ContentDiff) -> Self {
        // Without context Git aligns only the part before a common tail.
        let tail = if options.context == 0 && !options.function_context {
            alignment::common_tail_lines(old, new)
        } else {
            0
        };
        let old: Vec<_> = old.split_inclusive(|&byte| byte == b'\n').collect();
        let new: Vec<_> = new.split_inclusive(|&byte| byte == b'\n').collect();
        let (old_head, new_head) = (&old[..old.len() - tail], &new[..new.len() - tail]);
        let algorithm = options.algorithm.unwrap_or_default();
        let anchored: Vec<_> = if options.anchors.is_empty() {
            Vec::new()
        } else {
            old_head
                .iter()
                .map(|line| {
                    options
                        .anchors
                        .iter()
                        .any(|prefix| line.starts_with(prefix))
                })
                .collect()
        };
        // Git places a sliding change by indentation unless told not to.
        let text = options
            .indent_heuristic
            .unwrap_or(true)
            .then_some([old_head, new_head]);
        let mut ops = match options.whitespace {
            Whitespace::Exact => {
                alignment::align_text(old_head, new_head, algorithm, &anchored, text)
            }
            mode => {
                let keys = |lines: &[&[u8]]| {
                    lines
                        .iter()
                        .map(|line| normalized(line, mode))
                        .collect::<Vec<_>>()
                };
                alignment::align_text(&keys(old_head), &keys(new_head), algorithm, &anchored, text)
            }
        };
        if tail > 0 {
            if let Some(DiffOp::Equal { len, .. }) = ops.last_mut() {
                *len += tail;
            } else {
                ops.push(DiffOp::Equal {
                    old_index: old_head.len(),
                    new_index: new_head.len(),
                    len: tail,
                });
            }
        }
        let context = options.context.min(old.len().max(new.len()));
        let hunks = if options.ignore_blank_lines {
            let blank = |op: &DiffOp| {
                old[op.old_range()]
                    .iter()
                    .chain(&new[op.new_range()])
                    .all(|line| blank_line(line, options.whitespace))
            };
            without_blank_changes(ops, options.context, blank)
                .into_iter()
                .flat_map(|ops| group_diff_ops(ops, context))
                .collect()
        } else {
            group_diff_ops(ops, context)
        };
        Self { old, new, hunks }
    }

    pub(crate) fn rewrite(old: &'a [u8], new: &'a [u8]) -> Self {
        let old: Vec<_> = old.split_inclusive(|&byte| byte == b'\n').collect();
        let new: Vec<_> = new.split_inclusive(|&byte| byte == b'\n').collect();
        let hunks = vec![vec![DiffOp::Replace {
            old_index: 0,
            new_index: 0,
            old_len: old.len(),
            new_len: new.len(),
        }]];
        Self { old, new, hunks }
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.hunks.is_empty()
    }

    pub(crate) fn changed_lines(&self) -> impl Iterator<Item = &[u8]> {
        edits(self.hunks.iter().flatten()).flat_map(|op| {
            self.old[op.old_range()]
                .iter()
                .chain(&self.new[op.new_range()])
                .copied()
        })
    }

    pub(crate) fn count(&self, row: &mut FileStat) {
        for op in edits(self.hunks.iter().flatten()) {
            row.insertions += op.new_range().len();
            row.deletions += op.old_range().len();
        }
    }

    /// Extend hunk edges only for display. Keep the original edits for
    /// statistics, whitespace checks and changed-line searches.
    fn expanded_hunks(
        &self,
        options: &ContentDiff,
        pattern: Option<&heading::Heading>,
    ) -> Result<Vec<Vec<DiffOp>>, Error> {
        let mut sections = Vec::new();
        if options.function_context {
            let mut states = Vec::new();
            let mut budget = 512 * 1024 * 1024;
            // Associate a contiguous comment block with the following
            // heading. Trailing blank lines separate adjacent functions.
            let mut start = 0;
            let mut end = 0;
            for (index, &line) in self.old.iter().enumerate() {
                if title(line, pattern, &mut states, &mut budget)?.is_some() {
                    sections.push((index, start, end));
                    start = index + 1;
                } else if line.trim_ascii().is_empty() {
                    start = index + 1;
                    continue;
                }
                end = index + 1;
            }
            sections.push((self.old.len(), self.old.len(), end));
        }
        let mut groups: Vec<(Range<usize>, Range<usize>)> = Vec::new();
        for (i, hunk) in self.hunks.iter().enumerate() {
            let Some((first, last)) = hunk.first().zip(hunk.last()) else {
                continue;
            };
            let mut range = first.old_range().start..last.old_range().end;
            if options.function_context {
                let mut changes = edits(hunk.iter());
                if let Some(first) = changes.next() {
                    let last = changes.last().unwrap_or(first);
                    let begin = first.old_range().start;
                    let end = last.old_range().end;
                    let left =
                        sections[..sections.len() - 1].partition_point(|&(at, _, _)| at <= begin);
                    let right = sections.partition_point(|&(at, _, _)| at < end);
                    range.start = range
                        .start
                        .min(if left == 0 { 0 } else { sections[left - 1].1 });
                    range.end = range.end.max(sections[right].2);
                }
            }
            if let Some((prev, idx)) = groups.last_mut()
                && range.start <= prev.end.saturating_add(options.inter_hunk_context)
            {
                prev.end = prev.end.max(range.end);
                idx.end = i + 1;
            } else {
                groups.push((range, i..i + 1));
            }
        }
        let mut result = Vec::new();
        for (range, indices) in groups {
            let mut ops = Vec::new();
            let mut old = range.start;
            let mut new = 0;
            for op in edits(self.hunks[indices].iter().flatten()) {
                let len =
                    (op.old_range().start - old).min(op.new_range().start.saturating_sub(new));
                if len > 0 {
                    ops.push(DiffOp::Equal {
                        old_index: op.old_range().start - len,
                        new_index: op.new_range().start - len,
                        len,
                    });
                }
                ops.push(*op);
                old = op.old_range().end;
                new = op.new_range().end;
            }
            let len = (range.end - old).min(self.new.len() - new);
            if len > 0 {
                ops.push(DiffOp::Equal {
                    old_index: old,
                    new_index: new,
                    len,
                });
            }
            result.push(ops);
        }
        Ok(result)
    }

    pub(crate) fn write_patch(
        &self,
        out: &mut Vec<u8>,
        pattern: Option<&heading::Heading>,
        options: &ContentDiff,
    ) -> Result<(), Error> {
        let expanded;
        let hunks = if options.function_context || options.inter_hunk_context > 0 {
            expanded = self.expanded_hunks(options, pattern)?;
            &expanded
        } else {
            &self.hunks
        };
        let mut states = Vec::new();
        let mut budget = 512 * 1024 * 1024;
        let mut scanned = 0;
        let mut heading = None;
        for hunk in hunks {
            let Some((first, last)) = hunk.first().zip(hunk.last()) else {
                continue;
            };
            let old = first.old_range().start..last.old_range().end;
            let new = first.new_range().start..last.new_range().end;
            write!(
                out,
                "@@ -{} +{} @@",
                hunk_range(old.clone()),
                hunk_range(new)
            )?;
            // Reuse the last identifier-like line across hunks so a
            // long file with no section headings is scanned only once.
            for &line in &self.old[scanned..old.start] {
                let matches = title(line, pattern, &mut states, &mut budget)?;
                // A selected line that shows nothing still ends the search.
                if let Some(title) = matches {
                    heading = funcname::clip(title);
                }
            }
            scanned = old.start;
            if let Some(heading) = heading {
                out.push(b' ');
                out.extend_from_slice(heading);
            }
            out.push(b'\n');
            for op in hunk {
                let (tag, old, new) = op.as_tag_tuple();
                if tag == DiffTag::Equal {
                    for line in &self.new[new] {
                        if options.suppress_blank_empty && *line == b"\n" {
                            out.push(b'\n');
                        } else {
                            write_line(out, b' ', line);
                        }
                    }
                } else {
                    for line in &self.old[old] {
                        write_line(out, b'-', line);
                    }
                    for line in &self.new[new] {
                        write_line(out, b'+', line);
                    }
                }
            }
        }
        Ok(())
    }

    pub(crate) fn check(&self, rules: &WhitespaceRules) -> Vec<CheckLine> {
        let mut result = Vec::new();
        let first_old_blank = trailing_blank_start(&self.old);
        let first_new_blank = trailing_blank_start(&self.new);
        // Existing blank lines at EOF are allowed. Report the first extra
        // blank line attributed to an insertion.
        let mut blank = rules.blank_at_eof
            && (self.new.len() - first_new_blank) > (self.old.len() - first_old_blank);
        for op in edits(self.hunks.iter().flatten()) {
            for index in op.new_range() {
                let content = self.new[index]
                    .strip_suffix(b"\n")
                    .unwrap_or(self.new[index]);
                let mut errors = Vec::new();
                if conflict_marker(content) {
                    errors.push(WhitespaceError::Conflict);
                }
                let body = if rules.cr_at_eol {
                    content.strip_suffix(b"\r").unwrap_or(content)
                } else {
                    content
                };
                if rules.blank_at_eol && body.last().is_some_and(|&byte| is_space(byte)) {
                    errors.push(WhitespaceError::Trailing);
                }
                let indent = &content[..content
                    .iter()
                    .take_while(|&&byte| matches!(byte, b' ' | b'\t'))
                    .count()];
                let text = !content.iter().all(|&byte| is_space(byte));
                let space_tab = text && indent.windows(2).any(|pair| pair == b" \t");
                if rules.space_before_tab && space_tab {
                    errors.push(WhitespaceError::Indent);
                }
                if rules.indent_with_non_tab
                    && text
                    && indent
                        .split(|&byte| byte == b'\t')
                        .any(|run| run.len() >= rules.tab_width)
                {
                    errors.push(WhitespaceError::IndentWithSpaces);
                }
                if rules.tab_in_indent
                    && text
                    && indent.contains(&b'\t')
                    && !(rules.space_before_tab && space_tab)
                {
                    errors.push(WhitespaceError::TabInIndent);
                }
                if blank && index >= first_new_blank {
                    blank = false;
                    errors.push(WhitespaceError::BlankEof);
                }
                if !errors.is_empty() {
                    result.push(CheckLine {
                        number: index + 1,
                        errors,
                        content: content.to_vec(),
                    });
                }
            }
        }
        result
    }
}

/// Git's whitespace, which has neither form feeds nor vertical tabs.
pub(crate) const fn is_space(byte: u8) -> bool {
    matches!(byte, b' ' | b'\t' | b'\n' | b'\r')
}

/// Whether `--ignore-blank-lines` takes `line` as blank. Without a
/// whitespace option Git asks only that the line has at most one byte,
/// which also holds for a one-byte last line without a newline.
fn blank_line(line: &[u8], mode: Whitespace) -> bool {
    match mode {
        Whitespace::Exact => line.len() <= 1,
        _ => line.iter().all(|&byte| is_space(byte)),
    }
}

/// Drop the changes `--ignore-blank-lines` hides. A blank change stays only
/// when fewer than `context` lines separate it from a change that stays. A
/// dropped change always ends a hunk, so the result is one list per side.
fn without_blank_changes(
    ops: Vec<DiffOp>,
    context: usize,
    blank: impl Fn(&DiffOp) -> bool,
) -> Vec<Vec<DiffOp>> {
    let equal = |op: &DiffOp| op.tag() == DiffTag::Equal;
    // Runs of equal lines and runs of edits alternate.
    let runs: Vec<&[DiffOp]> = ops
        .chunk_by(|left, right| equal(left) == equal(right))
        .collect();
    let mut keep: Vec<bool> = runs
        .iter()
        .map(|run| equal(&run[0]) || !run.iter().all(&blank))
        .collect();
    let near = |gap: usize| {
        let lines: usize = runs[gap].iter().map(|op| op.old_range().len()).sum();
        lines < context
    };
    for index in 2..runs.len() {
        if !equal(&runs[index][0]) {
            keep[index] |= keep[index - 2] && near(index - 1);
        }
    }
    for index in (2..runs.len()).rev() {
        if !equal(&runs[index][0]) {
            keep[index - 2] |= keep[index] && near(index - 1);
        }
    }
    let mut sides = Vec::new();
    let mut side = Vec::new();
    for (run, keep) in runs.iter().zip(keep) {
        if keep {
            side.extend_from_slice(run);
        } else {
            sides.push(std::mem::take(&mut side));
        }
    }
    sides.push(side);
    sides
}

/// Lines compare equal exactly when these keys do. Every mode but `Exact`
/// also ignores a missing final newline.
fn normalized(line: &[u8], mode: Whitespace) -> Vec<u8> {
    if mode == Whitespace::CrAtEol {
        let body = match line.strip_suffix(b"\n") {
            Some(body) => body.strip_suffix(b"\r").unwrap_or(body),
            // A CR without its LF is content.
            None => line,
        };
        return body.to_vec();
    }
    if mode == Whitespace::AtEol {
        return crate::log_show::trim_line(line).to_vec();
    }
    let mut normalized = Vec::with_capacity(line.len());
    let mut space = false;
    for &byte in line {
        if is_space(byte) {
            space = true;
        } else {
            if space && mode == Whitespace::Change {
                normalized.push(b' ');
            }
            normalized.push(byte);
            space = false;
        }
    }
    normalized
}

/// One run of `--word-diff` output for a block of removed and added lines.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum WordSegment {
    /// Unchanged words and the whitespace around them, from the new side.
    Common(Vec<u8>),
    Removed(Vec<u8>),
    Added(Vec<u8>),
}

/// Align whitespace-delimited words when a path has no specific driver.
pub fn word_segments(old: &[u8], new: &[u8], algorithm: Option<DiffAlgorithm>) -> Vec<WordSegment> {
    word_segments_for(old, new, algorithm, WordDriver::Whitespace)
}

/// Align each replacement block. With no new lines Git emits the deleted
/// block verbatim, including indentation, whitespace-only lines and line ends.
pub fn word_segments_for(
    old: &[u8],
    new: &[u8],
    algorithm: Option<DiffAlgorithm>,
    driver: WordDriver,
) -> Vec<WordSegment> {
    if new.is_empty() {
        return if old.is_empty() {
            Vec::new()
        } else {
            vec![WordSegment::Removed(old.to_vec())]
        };
    }
    let (old_words, new_words) = (driver.ranges(old), driver.ranges(new));
    fn keys<'a>(text: &'a [u8], words: &[Range<usize>]) -> Vec<&'a [u8]> {
        words.iter().map(|word| &text[word.clone()]).collect()
    }
    let ops = alignment::align(
        &keys(old, &old_words),
        &keys(new, &new_words),
        algorithm.unwrap_or_default(),
    );
    let mut segments = Vec::new();
    let mut position = 0;
    let push = |segments: &mut Vec<WordSegment>, segment: WordSegment| {
        let empty = match &segment {
            WordSegment::Common(text) | WordSegment::Removed(text) | WordSegment::Added(text) => {
                text.is_empty()
            }
        };
        if !empty {
            segments.push(segment);
        }
    };
    for op in ops.iter().filter(|op| op.tag() != DiffTag::Equal) {
        let (removed, added) = (op.old_range(), op.new_range());
        let start = if let Some(word) = new_words.get(added.start).filter(|_| !added.is_empty()) {
            word.start
        } else if added.start > 0 {
            new_words[added.start - 1].end
        } else {
            0
        };
        let start = start.max(position);
        push(
            &mut segments,
            WordSegment::Common(new[position..start].to_vec()),
        );
        if !removed.is_empty() {
            let span = old_words[removed.start].start..old_words[removed.end - 1].end;
            push(&mut segments, WordSegment::Removed(old[span].to_vec()));
        }
        position = start;
        if !added.is_empty() {
            let span = new_words[added.start].start..new_words[added.end - 1].end;
            position = span.end;
            push(&mut segments, WordSegment::Added(new[span].to_vec()));
        }
    }
    push(&mut segments, WordSegment::Common(new[position..].to_vec()));
    segments
}

fn title<'a>(
    line: &'a [u8],
    pattern: Option<&heading::Heading>,
    states: &mut Vec<bool>,
    budget: &mut usize,
) -> Result<Option<&'a [u8]>, Error> {
    match pattern {
        Some(pattern) => pattern.select(line, states, budget),
        None => Ok(line
            .first()
            .is_some_and(|byte| byte.is_ascii_alphabetic() || b"_$".contains(byte))
            .then_some(line)),
    }
}

fn edits<'a>(ops: impl Iterator<Item = &'a DiffOp>) -> impl Iterator<Item = &'a DiffOp> {
    ops.filter(|op| op.tag() != DiffTag::Equal)
}

fn hunk_range(range: Range<usize>) -> String {
    match range.len() {
        0 => format!("{},0", range.start),
        1 => (range.start + 1).to_string(),
        len => format!("{},{len}", range.start + 1),
    }
}

pub(crate) fn write_line(out: &mut Vec<u8>, prefix: u8, line: &[u8]) {
    out.push(prefix);
    out.extend_from_slice(line);
    if !line.ends_with(b"\n") {
        out.extend_from_slice(b"\n\\ No newline at end of file\n");
    }
}

fn trailing_blank_start(lines: &[&[u8]]) -> usize {
    lines.len()
        - lines
            .iter()
            .rev()
            .take_while(|line| line.iter().all(|&byte| is_space(byte)))
            .count()
}

fn conflict_marker(line: &[u8]) -> bool {
    (*b"<=>").into_iter().any(|marker| {
        line.get(..7).is_some_and(|prefix| prefix == [marker; 7])
            && line.get(7).is_none_or(|byte| byte.is_ascii_whitespace())
    })
}

#[cfg(test)]
mod word_diff_tests {
    use super::{WordDriver, WordSegment, word_segments};

    fn text_words(text: &[u8]) -> Vec<Vec<u8>> {
        WordDriver::Whitespace
            .ranges(text)
            .into_iter()
            .map(|range| text[range].to_vec())
            .collect()
    }

    /// Model: unchanged and added runs rebuild the new text byte for byte,
    /// while unchanged and removed runs carry exactly the old words in order.
    #[test]
    fn segments_rebuild_both_sides() {
        let mut seed = 0x0483_u64;
        let mut next = |bound: u64| {
            seed = seed
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1_442_695_040_888_963_407);
            (seed >> 33) % bound
        };
        let pieces: [&[u8]; 8] = [b"a", b"b", b"cc", b" ", b"  ", b"\n", b"\t", b"dd"];
        for _ in 0..5_000 {
            let mut make = || {
                (0..next(12))
                    .flat_map(|_| pieces[next(8) as usize].iter().copied())
                    .collect::<Vec<u8>>()
            };
            let (old, new) = (make(), make());
            let segments = word_segments(&old, &new, None);
            let mut rebuilt = Vec::new();
            let mut old_side = Vec::new();
            for segment in &segments {
                match segment {
                    WordSegment::Common(text) => {
                        rebuilt.extend_from_slice(text);
                        old_side.extend(text_words(text));
                    }
                    WordSegment::Added(text) => rebuilt.extend_from_slice(text),
                    WordSegment::Removed(text) => old_side.extend(text_words(text)),
                }
                if let WordSegment::Removed(text) | WordSegment::Added(text) = segment {
                    assert!(!text.is_empty());
                    assert!(
                        new.is_empty()
                            || !text[0].is_ascii_whitespace()
                                && !text[text.len() - 1].is_ascii_whitespace()
                    );
                }
            }
            assert_eq!(rebuilt, new, "{old:?} -> {new:?}");
            assert_eq!(old_side, text_words(&old), "{old:?} -> {new:?}");
        }
    }
}
