//! Built-in word boundaries inferred from black-box Git comparisons. Offsets
//! refer to the original bytes so changed spans retain their inner whitespace.
use std::ops::Range;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum WordDriver {
    #[default]
    Whitespace,
    Cpp,
    Rust,
    Dts,
}

impl WordDriver {
    pub(super) fn named(name: &[u8]) -> Self {
        match name {
            b"cpp" => Self::Cpp,
            b"rust" => Self::Rust,
            b"dts" => Self::Dts,
            _ => Self::Whitespace,
        }
    }

    pub(super) fn ranges(self, text: &[u8]) -> Vec<Range<usize>> {
        let mut words = Vec::new();
        let mut pos = 0;
        while pos < text.len() {
            let rest = &text[pos..];
            if space(rest[0]) {
                pos += 1;
                continue;
            }
            let len = match self {
                Self::Whitespace => run(rest, |c| !space(c)),
                Self::Dts => run(rest, |c| {
                    c.is_ascii_alphanumeric() || b"_.,#+?-".contains(&c)
                })
                .max(operator(rest, &[b"<<", b">>", b"&&", b"||"])),
                Self::Cpp | Self::Rust => {
                    if rest[0].is_ascii_digit()
                        || rest[0] == b'.' && rest.get(1).is_some_and(u8::is_ascii_digit)
                    {
                        number(rest, self == Self::Rust)
                    } else if rest[0].is_ascii_alphabetic() || rest[0] == b'_' {
                        run(rest, |c| c.is_ascii_alphanumeric() || c == b'_')
                    } else {
                        let special: &[&[u8]] = if self == Self::Cpp {
                            &[b"->*", b".*", b"--", b"++"]
                        } else {
                            &[b"...", b"..=", b"..", b"=>"]
                        };
                        operator(rest, special).max(operator(
                            rest,
                            &[
                                b">>=", b"<<=", b"->", b"::", b"<<", b">>", b"&&", b"||", b"==",
                                b"!=", b">=", b"<=", b"+=", b"-=", b"*=", b"/=", b"%=", b"^=",
                                b"&=", b"|=",
                            ],
                        ))
                    }
                }
            };
            // The final alternative is one non-space character. Invalid
            // sequences remain individual bytes.
            let len = if len == 0 {
                super::funcname::scalar_len(rest).unwrap_or(1)
            } else {
                len
            };
            words.push(pos..pos + len);
            pos += len;
        }
        words
    }
}

fn space(c: u8) -> bool {
    c.is_ascii_whitespace() || c == 0x0b
}

fn run(text: &[u8], class: impl Fn(u8) -> bool) -> usize {
    text.iter().take_while(|&&c| class(c)).count()
}

fn operator(text: &[u8], operators: &[&[u8]]) -> usize {
    operators
        .iter()
        .find(|op| text.starts_with(op))
        .map_or(0, |op| op.len())
}

fn number(text: &[u8], rust: bool) -> usize {
    let digits = |c: u8| c.is_ascii_digit() || rust && c == b'_';
    // A C format string such as "0x%lx" has no hex digit after the x.
    // Keeping those keys separate matters when aligning repeated arguments.
    let hex = (text.starts_with(b"0x") || text.starts_with(b"0X"))
        && text.get(2).is_some_and(u8::is_ascii_hexdigit);
    let mut len = if rust {
        run(text, |c| c.is_ascii_hexdigit() || b"_boxuisz".contains(&c))
    } else if hex {
        2 + run(&text[2..], |c| c.is_ascii_hexdigit())
    } else {
        run(text, |c| c.is_ascii_digit() || c == b'.')
    };
    if rust && text.get(len) == Some(&b'.') && text.get(len + 1) != Some(&b'.') {
        len += 1 + run(&text[len + 1..], digits);
    }
    if !hex && matches!(text.get(len), Some(b'e' | b'E')) {
        let start = len + 1 + usize::from(matches!(text.get(len + 1), Some(b'+' | b'-')));
        let n = run(&text[start..], digits);
        if n != 0 {
            len = start + n;
        }
    }
    if rust {
        if text.get(len) == Some(&b'f') {
            len += 1 + run(&text[len + 1..], digits);
        }
        len
    } else {
        len + run(&text[len..], |c| b"fFlLuU".contains(&c))
    }
}

impl crate::grep::WordRegex {
    /// Align only the matched words. Text between changed words comes from
    /// the corresponding side, while untouched gaps come from the new side.
    pub fn segments(
        &mut self,
        old: &[u8],
        new: &[u8],
        algorithm: Option<super::DiffAlgorithm>,
    ) -> Result<Vec<super::WordSegment>, crate::Error> {
        use super::WordSegment::{Added, Common, Removed};

        if new.is_empty() {
            return Ok(super::word_segments(old, new, algorithm));
        }
        let initial = self.work();
        let before = self.ranges(old)?;
        let after = self.ranges(new)?;
        crate::store::count_work(|work| work.word_regex_transitions += self.work() - initial);
        let a: Vec<_> = before.iter().map(|w| &old[w.clone()]).collect();
        let b: Vec<_> = after.iter().map(|w| &new[w.clone()]).collect();
        let ops = super::alignment::align(&a, &b, algorithm.unwrap_or_default());
        let mut out = Vec::new();
        let mut cursor = 0;
        for op in super::edits(ops.iter()) {
            let removed = op.old_range();
            let added = op.new_range();
            let start = if !added.is_empty() {
                after[added.start].start
            } else if added.start == 0 {
                0
            } else {
                after[added.start - 1].end
            };
            if cursor < start {
                out.push(Common(new[cursor..start].to_vec()));
                cursor = start;
            }
            if !removed.is_empty() {
                out.push(Removed(
                    old[before[removed.start].start..before[removed.end - 1].end].to_vec(),
                ));
            }
            if !added.is_empty() {
                cursor = after[added.end - 1].end;
                out.push(Added(new[start..cursor].to_vec()));
            }
        }
        if cursor < new.len() {
            out.push(Common(new[cursor..].to_vec()));
        }
        Ok(out)
    }
}
