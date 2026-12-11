//! Content options for porcelain diffs. Pair classification and byte-preserving
//! line alignment are shared by repository and standalone comparisons.

use std::{io::Write, ops::Range};

use similar::{DiffOp, DiffTag, group_diff_ops};

use crate::{Error, log_show::FileStat};

pub(crate) mod alignment;
pub mod moved;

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
    Change,
    All,
}

#[derive(Clone, Copy)]
pub struct ContentDiff {
    pub context: usize,
    pub whitespace: Whitespace,
    pub ignore_blank_lines: bool,
    pub binary: bool,
    /// An explicit algorithm overrides the repository's configured default.
    pub algorithm: Option<DiffAlgorithm>,
    /// Printed ID length in patch headers. None retains full IDs.
    pub abbreviation: Option<usize>,
}

impl Default for ContentDiff {
    fn default() -> Self {
        Self {
            context: 3,
            whitespace: Whitespace::Exact,
            ignore_blank_lines: false,
            binary: false,
            algorithm: None,
            abbreviation: None,
        }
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

impl WhitespaceRules {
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
    /// Unknown names are ignored, like C Git.
    pub fn parse(spec: &[u8]) -> Result<Self, Error> {
        let mut rules = Self::default();
        for word in spec.split(|&b| b == b',') {
            let word = word.trim_ascii();
            if word.is_empty() {
                continue;
            }
            if let Some(width) = word.strip_prefix(b"tabwidth=") {
                let width = std::str::from_utf8(width)
                    .ok()
                    .and_then(|text| text.parse::<usize>().ok())
                    .filter(|width| (1..=63).contains(width))
                    .ok_or(Error::UnsupportedCapability(
                        "invalid core.whitespace tabwidth",
                    ))?;
                rules.tab_width = width;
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
        let old: Vec<_> = old.split_inclusive(|&byte| byte == b'\n').collect();
        let new: Vec<_> = new.split_inclusive(|&byte| byte == b'\n').collect();
        let algorithm = options.algorithm.unwrap_or_default();
        let ops = match options.whitespace {
            Whitespace::Exact => alignment::align(&old, &new, algorithm),
            mode => {
                let keys = |lines: &[&[u8]]| {
                    lines
                        .iter()
                        .map(|line| normalized(line, mode))
                        .collect::<Vec<_>>()
                };
                alignment::align(&keys(&old), &keys(&new), algorithm)
            }
        };
        let mut hunks = group_diff_ops(ops, options.context.min(old.len().max(new.len())));
        if options.ignore_blank_lines {
            hunks.retain(|hunk| {
                edits(hunk.iter()).any(|op| {
                    old[op.old_range()]
                        .iter()
                        .chain(&new[op.new_range()])
                        .any(|line| !line.trim_ascii().is_empty())
                })
            });
        }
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

    pub(crate) fn write_patch(&self, out: &mut Vec<u8>) -> Result<(), Error> {
        let mut scanned = 0;
        let mut heading = None;
        for hunk in &self.hunks {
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
                if line
                    .first()
                    .is_some_and(|byte| byte.is_ascii_alphabetic() || b"_$".contains(byte))
                {
                    heading = Some(line.trim_ascii_end());
                }
            }
            scanned = old.start;
            if let Some(heading) = heading {
                out.push(b' ');
                out.extend_from_slice(&heading[..heading.len().min(80)]);
            }
            out.push(b'\n');
            for op in hunk {
                let (tag, old, new) = op.as_tag_tuple();
                if tag == DiffTag::Equal {
                    for line in &self.new[new] {
                        write_line(out, b' ', line);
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
                if rules.blank_at_eol && body.last().is_some_and(|byte| byte.is_ascii_whitespace())
                {
                    errors.push(WhitespaceError::Trailing);
                }
                let indent = &content[..content
                    .iter()
                    .take_while(|&&byte| matches!(byte, b' ' | b'\t'))
                    .count()];
                let text = !content.trim_ascii().is_empty();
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

fn normalized(line: &[u8], mode: Whitespace) -> Vec<u8> {
    let mut normalized = Vec::with_capacity(line.len());
    let mut space = false;
    for &byte in line {
        if byte.is_ascii_whitespace() {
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
            .take_while(|line| line.trim_ascii().is_empty())
            .count()
}

fn conflict_marker(line: &[u8]) -> bool {
    [b'<', b'=', b'>'].into_iter().any(|marker| {
        line.get(..7).is_some_and(|prefix| prefix == [marker; 7])
            && line.get(7).is_none_or(|byte| byte.is_ascii_whitespace())
    })
}
