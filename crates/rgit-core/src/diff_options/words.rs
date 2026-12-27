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
                    if rest[0].is_ascii_digit() {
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
    let mut len = run(text, digits);
    if text.starts_with(b"0x") || text.starts_with(b"0X") {
        len = 2 + run(&text[2..], |c| c.is_ascii_hexdigit() || rust && c == b'_');
    } else {
        if text.get(len) == Some(&b'.') && text.get(len + 1).is_some_and(u8::is_ascii_digit) {
            len += 1 + run(&text[len + 1..], digits);
        }
        if matches!(text.get(len), Some(b'e' | b'E')) {
            let start = len + 1 + usize::from(matches!(text.get(len + 1), Some(b'+' | b'-')));
            let n = run(&text[start..], digits);
            if n != 0 {
                len = start + n;
            }
        }
    }
    if rust {
        len
    } else {
        len + run(&text[len..], |c| b"fFlLuU".contains(&c))
    }
}
