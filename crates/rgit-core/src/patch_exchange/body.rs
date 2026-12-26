//! Hunk lines, kept as the patch text they were read from.
//!
//! A body is a range of shared text, so a patch with millions of lines costs
//! no allocation per line and a clone copies nothing.
use std::{ops::Range, sync::Arc};

use bstr::ByteSlice;

use super::NO_NEWLINE;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Line<'a> {
    pub(super) kind: u8,
    /// Includes the line feed, unless the file ends without one.
    pub(super) content: &'a [u8],
}

/// The number of lines of each kind.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) struct Count {
    pub(super) context: usize,
    pub(super) added: usize,
    pub(super) removed: usize,
}

impl Count {
    pub(super) fn add(&mut self, kind: u8) {
        match kind {
            b'+' => self.added += 1,
            b'-' => self.removed += 1,
            _ => self.context += 1,
        }
    }

    pub(super) fn old_lines(self) -> usize {
        self.context + self.removed
    }

    pub(super) fn new_lines(self) -> usize {
        self.context + self.added
    }

    pub(super) fn total(self) -> usize {
        self.old_lines() + self.added
    }
}

#[derive(Clone)]
pub(super) struct Body {
    text: Arc<Vec<u8>>,
    range: Range<usize>,
    pub(super) count: Count,
}

impl std::fmt::Debug for Body {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_list().entries(self.lines()).finish()
    }
}

impl Body {
    /// `range` holds whole, already checked hunk lines.
    pub(super) fn new(text: Arc<Vec<u8>>, range: Range<usize>, count: Count) -> Self {
        Self { text, range, count }
    }

    pub(super) fn raw(&self) -> &[u8] {
        self.text.get(self.range.clone()).unwrap_or_default()
    }

    pub(super) fn lines(&self) -> Lines<'_> {
        Lines { rest: self.raw() }
    }

    /// Whether the last line leaves its side of the file without a line feed,
    /// and that line.
    pub(super) fn last(&self) -> Option<Line<'_>> {
        let raw = self.raw();
        let body = raw
            .strip_suffix(NO_NEWLINE)
            .filter(|before| before.ends_with(b"\n"))
            .unwrap_or(raw);
        let start = body
            .strip_suffix(b"\n")
            .and_then(|rest| rest.rfind_byte(b'\n'))
            .map_or(0, |at| at + 1);
        Lines {
            rest: &raw[start..],
        }
        .next()
    }

    /// How many lines at the end of the body only add blank lines.
    pub(super) fn trailing_blank_additions(&self) -> usize {
        let mut rest = self.raw();
        let mut count = 0;
        loop {
            rest = rest.strip_suffix(NO_NEWLINE).unwrap_or(rest);
            let Some(body) = rest.strip_suffix(b"\n") else {
                return count;
            };
            let start = body.rfind_byte(b'\n').map_or(0, |at| at + 1);
            if !body[start..]
                .strip_prefix(b"+")
                .is_some_and(|line| line.trim_ascii().is_empty())
            {
                return count;
            }
            count += 1;
            rest = &rest[..start];
        }
    }
}

#[derive(Clone)]
pub(super) struct Lines<'a> {
    rest: &'a [u8],
}

impl<'a> Iterator for Lines<'a> {
    type Item = Line<'a>;

    #[inline]
    fn next(&mut self) -> Option<Line<'a>> {
        let end = self.rest.find_byte(b'\n')? + 1;
        let (line, rest) = self.rest.split_at(end);
        self.rest = rest;
        // Some diff producers omit the prefix on blank context lines.
        let (kind, mut content) = match line {
            b"\n" => (b' ', line),
            _ => (line[0], &line[1..]),
        };
        if rest.first() == Some(&b'\\') {
            self.rest = rest.strip_prefix(NO_NEWLINE).unwrap_or(rest);
            content = &content[..content.len() - 1];
        }
        Some(Line { kind, content })
    }
}

/// Assembles the text of rewritten lines.
#[derive(Default)]
pub(super) struct Builder {
    text: Vec<u8>,
    count: Count,
}

impl Builder {
    pub(super) fn with_capacity(bytes: usize) -> Self {
        Self {
            text: Vec::with_capacity(bytes),
            count: Count::default(),
        }
    }

    pub(super) fn push(&mut self, kind: u8, content: &[u8]) {
        self.count.add(kind);
        self.text.push(kind);
        self.text.extend_from_slice(content);
        if !content.ends_with(b"\n") {
            self.text.push(b'\n');
            self.text.extend_from_slice(NO_NEWLINE);
        }
    }

    pub(super) fn finish(self) -> Body {
        let end = self.text.len();
        Body::new(Arc::new(self.text), 0..end, self.count)
    }
}

impl<'a> FromIterator<Line<'a>> for Body {
    fn from_iter<T: IntoIterator<Item = Line<'a>>>(lines: T) -> Self {
        let mut out = Builder::default();
        for line in lines {
            out.push(line.kind, line.content);
        }
        out.finish()
    }
}

/// Count line feeds. Bounded blocks keep the inner sum in one byte lane.
pub(super) fn newlines(text: &[u8]) -> usize {
    text.chunks(255)
        .map(|block| {
            usize::from(
                block
                    .iter()
                    .map(|&byte| u8::from(byte == b'\n'))
                    .sum::<u8>(),
            )
        })
        .sum()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bodies_agree_with_a_line_list_model() {
        // Every body of up to four lines over each kind, with blank and
        // nonblank content and an unterminated last line.
        let choices: Vec<(u8, &[u8])> = b" +-"
            .iter()
            .copied()
            .flat_map(|kind| {
                [b"a\n".as_slice(), b"\n", b" \t\n", b"b", b""].map(|content| (kind, content))
            })
            .collect();
        let mut stack = vec![Vec::<(u8, &[u8])>::new()];
        let mut checked = 0;
        while let Some(model) = stack.pop() {
            let body: Body = model
                .iter()
                .map(|&(kind, content)| Line { kind, content })
                .collect();
            let lines: Vec<_> = body.lines().map(|l| (l.kind, l.content)).collect();
            assert_eq!(lines, model);
            assert_eq!(
                body.last().map(|l| (l.kind, l.content)),
                model.last().copied()
            );
            let of = |kind| model.iter().filter(|line| line.0 == kind).count();
            assert_eq!(
                (body.count.context, body.count.added, body.count.removed),
                (of(b' '), of(b'+'), of(b'-'))
            );
            assert_eq!(body.count.total(), model.len());
            assert_eq!(
                body.trailing_blank_additions(),
                model
                    .iter()
                    .rev()
                    .take_while(|(kind, line)| *kind == b'+' && line.trim_ascii().is_empty())
                    .count(),
                "{model:?}"
            );
            assert_eq!(
                newlines(body.raw()),
                body.raw().iter().filter(|&&byte| byte == b'\n').count()
            );
            checked += 1;
            // An unterminated line can only be followed by the other side.
            if model.len() < 4 {
                for &choice in &choices {
                    let mut next = model.clone();
                    next.push(choice);
                    stack.push(next);
                }
            }
        }
        assert!(checked > 50_000);
    }

    #[test]
    fn an_unprefixed_blank_line_is_context() {
        let text = Arc::new(b"\n+x\n".to_vec());
        let count = Count {
            context: 1,
            added: 1,
            removed: 0,
        };
        let body = Body::new(text, 0..4, count);
        let lines: Vec<_> = body.lines().map(|l| (l.kind, l.content)).collect();
        assert_eq!(lines, [(b' ', b"\n".as_slice()), (b'+', b"x\n")]);
    }

    #[test]
    fn long_runs_of_line_feeds_do_not_overflow_a_block() {
        assert_eq!(newlines(&[b'\n'; 1000]), 1000);
    }
}
