//! Frame on unprefixed Git headers. Hunk lines always have a prefix and
//! base85 records contain no spaces. Keep traditional diffs together because
//! a deletion and an addition can look like a ---/+++ header pair.
use super::{Error, FilePatch, PATCH_LIMIT, ParseOptions, invalid, newlines, parse_range};
use bstr::ByteSlice;
use std::{
    io::{BufRead, Read},
    ops::Range,
    sync::Arc,
};

#[derive(Default)]
pub struct ApplyInput {
    patches: Vec<FilePatch>,
    bytes: usize,
    records: usize,
    expected: usize,
}

const LIMIT: Error = Error::UnsupportedCapability("patch input exceeds byte limit");
const HEADER: &[u8] = b"\ndiff --git ";
/// Below this many bytes a second thread costs more than it saves.
const PARALLEL: usize = 1024 * 1024;

impl ApplyInput {
    /// Expect about this many more bytes, as far as the size is known.
    pub fn reserve(&mut self, bytes: u64) {
        self.expected = usize::try_from(bytes).unwrap_or(0).min(2 * PATCH_LIMIT);
    }

    /// Read a whole patch file. Its sections share the text read here, so
    /// keeping every patch until publication costs one copy of the input.
    pub fn read(
        &mut self,
        reader: impl BufRead,
        strip: usize,
        reverse: bool,
        options: ParseOptions,
    ) -> Result<(), Error> {
        let mut text = Vec::with_capacity(std::mem::take(&mut self.expected));
        let allowed = (2 * PATCH_LIMIT).saturating_sub(self.bytes);
        reader.take(allowed as u64 + 1).read_to_end(&mut text)?;
        if text.len() > allowed {
            return Err(LIMIT);
        }
        self.bytes += text.len();
        let text = Arc::new(text);
        let mut sections = Vec::new();
        let mut start = 0;
        for at in text.find_iter(HEADER) {
            sections.push(start..at + 1);
            start = at + 1;
        }
        sections.push(start..text.len());

        let options_each = ParseOptions {
            allow_empty: true,
            ..options
        };
        let parse = |sections: &[Range<usize>]| {
            parse_sections(&text, sections, strip, reverse, options_each)
        };
        let lanes = if text.len() < PARALLEL {
            1
        } else {
            std::thread::available_parallelism().map_or(1, |n| n.get().min(8))
        };
        let groups = split_evenly(&sections, text.len().div_ceil(lanes));
        let parsed: Vec<_> = if groups.len() < 2 {
            groups.into_iter().map(parse).collect()
        } else {
            std::thread::scope(|scope| {
                let workers: Vec<_> = groups
                    .into_iter()
                    .map(|group| {
                        std::thread::Builder::new()
                            .name("rgit-patch-parse".into())
                            .spawn_scoped(scope, || parse(group))
                            .map_err(|_| group)
                    })
                    .collect();
                workers
                    .into_iter()
                    .map(|worker| match worker {
                        Ok(worker) => worker
                            .join()
                            .unwrap_or_else(|_| Err(Error::Injected("patch parser panicked"))),
                        // Without another thread, parse the group here.
                        Err(group) => parse(group),
                    })
                    .collect()
            })
        };
        // The first error in input order wins, as in one pass.
        let first = self.patches.len();
        let mut lines = 0;
        for group in parsed {
            let (patches, count) = group?;
            for mut patch in patches {
                for hunk in &mut patch.hunks {
                    hunk.number += lines;
                }
                self.records += 1 + patch.hunks.len();
                if self.records > 1_000_000 {
                    return Err(LIMIT);
                }
                self.patches.push(patch);
            }
            lines += count;
        }
        if first == self.patches.len() && !options.allow_empty {
            return Err(invalid());
        }
        if reverse {
            self.patches[first..].reverse();
        }
        Ok(())
    }

    pub fn finish(self) -> Vec<FilePatch> {
        self.patches
    }
}

/// The patches of adjacent sections, numbered from the first section, and how
/// many lines the sections span.
fn parse_sections(
    text: &Arc<Vec<u8>>,
    sections: &[Range<usize>],
    strip: usize,
    reverse: bool,
    options: ParseOptions,
) -> Result<(Vec<FilePatch>, usize), Error> {
    let mut patches = Vec::with_capacity(sections.len());
    let mut lines = 0;
    for section in sections {
        for mut patch in parse_range(text, section.clone(), strip, reverse, options)? {
            for hunk in &mut patch.hunks {
                hunk.number += lines;
            }
            patches.push(patch);
        }
        lines += newlines(text.get(section.clone()).unwrap_or_default());
    }
    Ok((patches, lines))
}

/// Split into runs of about `size` bytes, without splitting a section.
fn split_evenly(mut sections: &[Range<usize>], size: usize) -> Vec<&[Range<usize>]> {
    let mut groups = Vec::new();
    while let Some(first) = sections.first() {
        let end = first.start + size.max(1);
        let count = sections
            .partition_point(|section| section.start < end)
            .max(1);
        let (group, rest) = sections.split_at(count);
        groups.push(group);
        sections = rest;
    }
    groups
}

#[cfg(test)]
mod tests {
    use super::super::parse_with;
    use super::*;
    use std::io::BufReader;

    #[test]
    fn fragmented_sections_preserve_reverse_order_stats_and_eof() -> Result<(), Error> {
        let mut data = Vec::new();
        let body = "z".repeat(5000);
        for path in ["x", "y"] {
            data.extend_from_slice(format!("diff --git a/{path} b/{path}\n--- a/{path}\n+++ b/{path}\n@@ -1 +1 @@\n-old\n+{body}\n\\ No newline at end of file\n").as_bytes());
        }
        for reverse in [false, true] {
            let mut input = ApplyInput::default();
            input.read(
                BufReader::with_capacity(3, data.as_slice()),
                1,
                reverse,
                ParseOptions::default(),
            )?;
            let patches = input.finish();
            assert_eq!(patches.len(), 2);
            assert_eq!(
                patches[0].old.as_deref(),
                Some(if reverse { &b"y"[..] } else { &b"x"[..] })
            );
            for patch in patches {
                assert_eq!((patch.stat().added, patch.stat().removed), (1, 1));
                let (old, new) = (b"old\n".as_slice(), body.as_bytes());
                let (old, new) = if reverse { (new, old) } else { (old, new) };
                assert_eq!(patch.edit(old, b"path")?, new);
            }
        }
        Ok(())
    }

    #[test]
    fn parallel_sections_agree_with_one_pass() -> Result<(), Error> {
        // Large enough for several lanes. Issue numbers prove that each lane
        // restarted at the right input line.
        let mut data = b"cover letter\n\n".to_vec();
        let filler = "+a line of text without any whitespace problem\n".repeat(200);
        for file in 0..200 {
            let body = format!("{filler}+trailing \n");
            data.extend_from_slice(
                format!(
                    "diff --git a/f{file} b/f{file}\nnew file mode 100644\n--- /dev/null\n+++ b/f{file}\n@@ -0,0 +1,201 @@\n{body}"
                )
                .as_bytes(),
            );
        }
        assert!(data.len() > PARALLEL);
        let rules = crate::diff_options::WhitespaceRules::parse(b"")?;
        for reverse in [false, true] {
            let mut input = ApplyInput::default();
            input.read(data.as_slice(), 1, reverse, ParseOptions::default())?;
            let mut split = input.finish();
            let options = ParseOptions {
                allow_empty: true,
                ..ParseOptions::default()
            };
            let mut whole = parse_with(&data, 1, reverse, options)?;
            assert_eq!(split.len(), 200);
            assert_eq!(format!("{split:?}"), format!("{whole:?}"));
            for (left, right) in split.iter_mut().zip(&mut whole) {
                let numbers = |patch: &mut FilePatch| -> Result<Vec<usize>, Error> {
                    Ok(patch
                        .whitespace(rules, false)?
                        .iter()
                        .map(|issue| issue.number)
                        .collect())
                };
                assert_eq!(numbers(left)?, numbers(right)?);
            }
        }
        // A malformed section fails however the input was divided.
        let bad = data.len() / 2;
        let at = bad + data[bad..].find(b"@@ -0,0").ok_or(LIMIT)?;
        data[at + 4] = b'x';
        assert!(
            ApplyInput::default()
                .read(data.as_slice(), 1, false, ParseOptions::default())
                .is_err()
        );
        Ok(())
    }

    #[test]
    fn cumulative_limit_includes_skipped_headers() {
        let mut input = ApplyInput {
            bytes: 2 * PATCH_LIMIT - 1,
            ..Default::default()
        };
        assert!(
            input
                .read(
                    b"x\n".as_slice(),
                    1,
                    false,
                    ParseOptions {
                        allow_empty: true,
                        ..Default::default()
                    }
                )
                .is_err()
        );
    }
}
