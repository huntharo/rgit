//! Apply whitespace policy only to additions. Context comes from the preimage.
use super::{Builder, FilePatch, PATCH_LIMIT};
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
        self.fix_eol =
            (fix && rules.blank_at_eol && !self.options.ignore_space).then_some(rules.cr_at_eol);
        let mut issues = Vec::new();
        let mut remaining = PATCH_LIMIT;
        let count = self.hunks.len();
        for (i, hunk) in self.hunks.iter_mut().enumerate() {
            let blanks = if i + 1 == count && rules.blank_at_eof {
                hunk.body.trailing_blank_additions()
            } else {
                0
            };
            if blanks == 0
                && !rules.indent_with_non_tab
                && !rules.tab_in_indent
                && !suspicious(hunk.body.raw())
            {
                continue;
            }
            let keep = hunk.body.count.total() - blanks;
            let mut fixed = fix.then(|| Builder::with_capacity(hunk.body.raw().len()));
            let mut number = hunk.number;
            for (j, line) in hunk.body.lines().enumerate() {
                number += 1;
                let here = number;
                number += usize::from(!line.content.ends_with(b"\n"));
                // Dropping the blank lines at the end is the last fix.
                let mut unchanged = || {
                    if let Some(fixed) = fixed.as_mut().filter(|_| j < keep) {
                        fixed.push(line.kind, line.content);
                    }
                };
                if line.kind != b'+' {
                    unchanged();
                    continue;
                }
                let content = line.content.strip_suffix(b"\n").unwrap_or(line.content);
                // Most lines have no space at either end, and only spaces there
                // can break a rule.
                if j != keep
                    && content.first().is_none_or(|byte| byte.is_ascii_graphic())
                    && content.last().is_none_or(|byte| byte.is_ascii_graphic())
                {
                    unchanged();
                    continue;
                }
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
                    unchanged();
                    continue;
                }
                issues.push(WhitespaceIssue {
                    number: here,
                    errors,
                    content: content.to_vec(),
                });
                if let Some(fixed) = &mut fixed {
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
                    if j < keep {
                        fixed.push(line.kind, &result);
                    }
                }
            }
            if let Some(fixed) = fixed {
                hunk.body = fixed.finish();
            }
        }
        Ok(issues)
    }
}

/// Whether any line may end in white space or have a space before a tab. One
/// pass over whole blocks answers for most hunks without finding their lines.
fn suspicious(raw: &[u8]) -> bool {
    let next = raw.get(1..).unwrap_or_default();
    raw.chunks(256).zip(next.chunks(256)).any(|(here, next)| {
        here.iter().zip(next).fold(false, |found, (&a, &b)| {
            let space = (a == b' ') | (a.wrapping_sub(b'\t') < 5);
            found | ((b == b'\n') & space) | ((a == b' ') & (b == b'\t'))
        })
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The block scan may only skip hunks in which no line can break a rule.
    #[test]
    fn block_scan_finds_every_reported_line() {
        let marks: [&[u8]; 9] = [
            b"x", b" ", b"\t", b"\r", b"\n", b"\n+", b" \t", b"\x0b", b"\x0c",
        ];
        for offset in [0, 1, 250, 251, 252, 253, 254, 255, 256, 257, 511] {
            for a in marks {
                for b in marks {
                    let mut raw = b"+".to_vec();
                    raw.resize(1 + offset, b'x');
                    raw.extend_from_slice(a);
                    raw.extend_from_slice(b);
                    raw.extend_from_slice(b"\n");
                    let model = raw
                        .windows(2)
                        .any(|w| w == b" \t" || (w[1] == b'\n' && matches!(w[0], b' ' | 9..=13)));
                    assert_eq!(suspicious(&raw), model, "{raw:?}");
                }
            }
        }
        assert!(!suspicious(b""));
        assert!(!suspicious(b"+"));
    }
}
