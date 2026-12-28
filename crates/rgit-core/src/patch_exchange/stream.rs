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

pub(super) const LIMIT: Error = Error::UnsupportedCapability("patch input exceeds byte limit");
// Keep text bodies shared within a batch. Once the complete binary
// sections have been decoded, their base85 input can be discarded.
const BATCH: usize = 8 * 1024 * 1024;
const INPUT_LIMIT: usize = 1024 * 1024 * 1024;
// A single binary section can contain both a forward and a reverse
// literal, plus base85 expansion. No line table is built for its payload.
const BINARY_SECTION_LIMIT: usize = 3 * super::IMAGE_LIMIT;

// While buffering a partial section, admit only a marker in the Git
// header. Final admission also requires successfully decoded binary data.
fn binary_header(bytes: &[u8]) -> bool {
    let mut lines = bytes[..bytes.len().min(64 * 1024)].split_inclusive(|&b| b == b'\n');
    if !lines
        .next()
        .is_some_and(|line| line.starts_with(b"diff --git "))
    {
        return false;
    }
    for line in lines {
        if line == b"GIT binary patch\n" {
            return true;
        }
        if ![
            b"index ".as_slice(),
            b"old mode ",
            b"new mode ",
            b"new file mode ",
            b"deleted file mode ",
            b"similarity index ",
            b"dissimilarity index ",
            b"rename from ",
            b"rename to ",
            b"copy from ",
            b"copy to ",
        ]
        .iter()
        .any(|prefix| line.starts_with(prefix))
        {
            return false;
        }
    }
    false
}

pub(super) fn section_too_large(bytes: &[u8]) -> bool {
    bytes.len() > PATCH_LIMIT && (bytes.len() > BINARY_SECTION_LIMIT || !binary_header(bytes))
}

const MAX_LINES: usize = 1_000_000;
const MAX_RECORDS: usize = 1_000_000;
const HEADER: &[u8] = b"\ndiff --git ";
/// Below this many bytes a second thread costs more than it saves.
const PARALLEL: usize = 1024 * 1024;

impl ApplyInput {
    /// Expect about this many more bytes, as far as the size is known.
    pub fn reserve(&mut self, bytes: u64) {
        self.expected = usize::try_from(bytes).unwrap_or(0).min(BATCH);
    }

    /// Frame batches at complete Git file boundaries. Keep the final
    /// partial section for the next read, even across a split header.
    pub fn read(
        &mut self,
        mut reader: impl BufRead,
        strip: usize,
        reverse: bool,
        options: ParseOptions,
    ) -> Result<(), Error> {
        let mut text = Vec::with_capacity(std::mem::take(&mut self.expected));
        let first = self.patches.len();
        let records = self.records;
        let mut lines = 0;
        let mut scan = 0;
        let result = (|| {
            loop {
                let allowed = INPUT_LIMIT.saturating_sub(self.bytes);
                let take = BATCH.min(allowed + 1);
                let read = reader.by_ref().take(take as u64).read_to_end(&mut text)?;
                if read > allowed {
                    return Err(LIMIT);
                }
                self.bytes += read;
                if read < take {
                    self.batch(text, strip, reverse, options, lines)?;
                    break;
                }
                if let Some(at) = text[scan..].rfind(HEADER) {
                    let tail = text.split_off(scan + at + 1);
                    lines += self.batch(text, strip, reverse, options, lines)?;
                    text = tail;
                }
                // A header straddling the next read may begin here.
                scan = text.len().saturating_sub(HEADER.len() - 1);
                if section_too_large(&text[..scan]) {
                    return Err(LIMIT);
                }
            }
            if first == self.patches.len() && !options.allow_empty {
                return Err(invalid());
            }
            if reverse {
                self.patches[first..].reverse();
            }
            Ok(())
        })();
        if result.is_err() {
            self.patches.truncate(first);
            self.records = records;
        }
        result
    }

    fn batch(
        &mut self,
        text: Vec<u8>,
        strip: usize,
        reverse: bool,
        options: ParseOptions,
        offset: usize,
    ) -> Result<usize, Error> {
        let text = Arc::new(text);
        let mut sections = Vec::new();
        let remaining = MAX_RECORDS - self.records;
        let mut start = 0;
        for end in text.find_iter(HEADER).map(|at| at + 1).chain([text.len()]) {
            // Each header after the optional cover letter needs a file record.
            if sections.len() > remaining {
                return Err(LIMIT);
            }
            sections.push(start..end);
            start = end;
        }

        let options_each = ParseOptions {
            allow_empty: true,
            ..options
        };
        let parse = |sections: &[Range<usize>]| {
            parse_sections(&text, sections, strip, reverse, options_each, remaining)
        };
        // Each file and hunk consumes a distinct header line. If the line
        // count cannot prove all groups fit together, use one shared budget
        // in input order so the first error is deterministic.
        let lanes = if text.len() < PARALLEL || newlines(&text) >= remaining {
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
        let mut lines = 0;
        for group in parsed {
            let (patches, count) = group?;
            for mut patch in patches {
                for hunk in &mut patch.hunks {
                    hunk.number += offset + lines;
                }
                self.records += 1 + patch.hunks.len();
                self.patches.push(patch);
            }
            lines += count;
        }
        Ok(lines)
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
    mut remaining: usize,
) -> Result<(Vec<FilePatch>, usize), Error> {
    let mut patches = Vec::new();
    let mut lines = 0;
    for section in sections {
        let bytes = &text[section.clone()];
        let count = newlines(bytes);
        let records = count + usize::from(!bytes.is_empty() && !bytes.ends_with(b"\n"));
        let needs_binary = bytes.len() > PATCH_LIMIT || records > MAX_LINES;
        if needs_binary && !binary_header(bytes) {
            return Err(LIMIT);
        }
        let parsed = parse_range(
            text,
            section.clone(),
            strip,
            reverse,
            options,
            &mut remaining,
        )?;
        if needs_binary
            && (parsed.files.len() != 1
                || bytes.len() - parsed.payload.len() > PATCH_LIMIT
                || records - newlines(&bytes[parsed.payload]) > MAX_LINES)
        {
            return Err(LIMIT);
        }
        for mut patch in parsed.files {
            for hunk in &mut patch.hunks {
                hunk.number += lines;
            }
            patches.push(patch);
        }
        lines += count;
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
    fn section_line_limit_counts_an_unterminated_final_line() -> Result<(), Error> {
        let options = ParseOptions {
            allow_empty: true,
            ..Default::default()
        };
        let mut data = vec![b'\n'; MAX_LINES];
        ApplyInput::default().read(data.as_slice(), 1, false, options)?;
        data.push(b'x');
        assert!(
            ApplyInput::default()
                .read(data.as_slice(), 1, false, options)
                .is_err()
        );
        let mut additions =
            format!("--- /dev/null\n+++ b/new\n@@ -0,0 +1,{MAX_LINES} @@\n").into_bytes();
        additions.extend_from_slice(&b"+x\n".repeat(MAX_LINES));
        assert!(
            ApplyInput::default()
                .read(additions.as_slice(), 1, false, options)
                .is_err()
        );
        Ok(())
    }

    #[test]
    fn binary_marker_does_not_exempt_text_or_trailing_lines() {
        for mut body in [
            b"diff --git a/f b/f\n--- a/f\n+++ b/f\n@@ -1 +1 @@\n-old\n+new\nGIT binary patch\n".to_vec(),
            format!("diff --git a/f b/f\nindex {}..{} 100644\nGIT binary patch\nliteral 0\nHcmV?d00001\n\n", "1".repeat(40), "2".repeat(40)).into_bytes()
        ] {
            let read = |bytes: &[u8]| ApplyInput::default().read(bytes,1,false,ParseOptions::default());
            assert!(read(&body).is_ok());
            body.extend(std::iter::repeat_n(b'\n', MAX_LINES + 1));
            assert!(read(&body).is_err());
        }
    }

    #[test]
    fn record_budget_is_charged_while_parsing() -> Result<(), Error> {
        let options = ParseOptions::default();
        let mode = b"diff --git a/a b/a\nold mode 100644\nnew mode 100755\n";
        let mut input = ApplyInput {
            records: MAX_RECORDS - 2,
            ..Default::default()
        };
        input.read(mode.as_slice(), 1, false, options)?;
        let patch = b"--- a/f\n+++ b/f\n@@ -1 +1 @@\n-old\n+new\n";
        // One remaining record fits the file but not its hunk. It must
        // stop before processing a malformed later section.
        let mut data = vec![b' '; PARALLEL];
        data.extend_from_slice(b"\n");
        data.extend_from_slice(patch);
        data.extend_from_slice(b"\ndiff --git bad\n");
        assert!(matches!(
            input.read(data.as_slice(), 1, false, options),
            Err(Error::UnsupportedCapability(
                "patch input exceeds byte limit"
            ))
        ));
        let mut input = ApplyInput {
            records: MAX_RECORDS - 1,
            ..Default::default()
        };
        assert!(
            input
                .read(mode.repeat(4).as_slice(), 1, false, options)
                .is_err()
        );
        assert!(input.finish().is_empty());
        Ok(())
    }

    #[test]
    fn literal_eof_marker_in_an_addition_keeps_the_eof_anchor() -> Result<(), Error> {
        let patch = b"--- a/f\n+++ b/f\n@@ -1 +1,2 @@\n context\n+\\ No newline at end of file\n";
        let parsed = parse_with(
            patch,
            1,
            false,
            ParseOptions {
                anchor: true,
                ..Default::default()
            },
        )?;
        assert_eq!(
            parsed[0].edit(b"context\n", b"f")?,
            b"context\n\\ No newline at end of file\n"
        );
        assert!(parsed[0].edit(b"context\nmore\n", b"f").is_err());
        Ok(())
    }

    #[test]
    fn cumulative_limit_includes_skipped_headers() {
        let mut input = ApplyInput {
            bytes: INPUT_LIMIT - 1,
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
