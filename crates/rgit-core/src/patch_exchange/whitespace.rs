//! Apply whitespace policy only to additions. Context comes from the preimage.
use super::{FilePatch, PATCH_LIMIT};
use crate::{
    Error,
    diff_options::{WhitespaceError as Issue, WhitespaceRules},
};

pub struct WhitespaceIssue {
    pub number: usize,
    pub errors: Vec<Issue>,
    pub content: Vec<u8>,
}

impl FilePatch {
    pub fn whitespace(
        &mut self,
        rules: WhitespaceRules,
        fix: bool,
    ) -> Result<Vec<WhitespaceIssue>, Error> {
        if self.packed.is_some() {
            let mut expanded = self.clone();
            expanded.unpack_lines()?;
            let issues = expanded.whitespace(rules, fix)?;
            if fix {
                expanded.pack_lines()?;
                *self = expanded;
            }
            return Ok(issues);
        }
        self.fix_eol =
            (fix && rules.blank_at_eol && !self.options.ignore_space).then_some(rules.cr_at_eol);
        let mut issues = Vec::new();
        let mut remaining = PATCH_LIMIT;
        let count = self.hunks.len();
        for (i, hunk) in self.hunks.iter_mut().enumerate() {
            let blanks = if i + 1 == count && rules.blank_at_eof {
                hunk.lines
                    .iter()
                    .rev()
                    .take_while(|line| line.kind == b'+' && line.content.trim_ascii().is_empty())
                    .count()
            } else {
                0
            };
            let keep = hunk.lines.len() - blanks;
            let mut number = hunk.number;
            for (j, line) in hunk.lines.iter_mut().enumerate() {
                number += 1;
                let here = number;
                number += usize::from(!line.content.ends_with(b"\n"));
                if line.kind != b'+' {
                    continue;
                }
                let content = line.content.strip_suffix(b"\n").unwrap_or(&line.content);
                let body = if rules.cr_at_eol {
                    content.strip_suffix(b"\r").unwrap_or(content)
                } else {
                    content
                };
                let trimmed = if rules.blank_at_eol {
                    body.trim_ascii_end()
                } else {
                    body
                };
                let indent = trimmed
                    .iter()
                    .take_while(|&&b| matches!(b, b' ' | b'\t'))
                    .count();
                let prefix = &trimmed[..indent];
                let mut errors = Vec::new();
                if trimmed.len() != body.len() {
                    errors.push(Issue::Trailing);
                }
                if rules.space_before_tab && prefix.windows(2).any(|w| w == b" \t") {
                    errors.push(Issue::Indent);
                }
                if rules.indent_with_non_tab
                    && prefix
                        .split(|&b| b == b'\t')
                        .any(|run| run.len() >= rules.tab_width)
                {
                    errors.push(Issue::IndentWithSpaces);
                }
                if rules.tab_in_indent && prefix.contains(&b'\t') {
                    errors.push(Issue::TabInIndent);
                }
                if j == keep {
                    errors.push(Issue::BlankEof);
                }
                if errors.is_empty() {
                    continue;
                }
                issues.push(WhitespaceIssue {
                    number: here,
                    errors,
                    content: content.to_vec(),
                });
                if fix {
                    let width = rules.tab_width;
                    if !(1..=63).contains(&width) {
                        return Err(Error::UnsupportedCapability("invalid whitespace tab width"));
                    }
                    let mut result = Vec::new();
                    let mut spaces = 0;
                    for &byte in prefix {
                        if byte == b' ' {
                            spaces += 1;
                            continue;
                        }
                        if rules.tab_in_indent {
                            spaces += width - spaces % width;
                            if spaces > remaining {
                                return Err(Error::UnsupportedCapability(
                                    "expanded patch too large",
                                ));
                            }
                        } else {
                            if rules.space_before_tab || rules.indent_with_non_tab {
                                result.extend(std::iter::repeat_n(b'\t', spaces / width));
                            } else {
                                result.extend(std::iter::repeat_n(b' ', spaces));
                            }
                            result.push(b'\t');
                            spaces = 0;
                        }
                    }
                    if rules.indent_with_non_tab {
                        result.extend(std::iter::repeat_n(b'\t', spaces / width));
                        spaces %= width;
                    }
                    result.extend(std::iter::repeat_n(b' ', spaces));
                    result.extend_from_slice(&trimmed[indent..]);
                    result.extend_from_slice(&line.content[body.len()..]);
                    remaining = remaining
                        .checked_sub(result.len())
                        .ok_or(Error::UnsupportedCapability("expanded patch too large"))?;
                    line.content = result;
                }
            }
            if fix {
                hunk.lines.truncate(keep);
            }
        }
        Ok(issues)
    }
}
