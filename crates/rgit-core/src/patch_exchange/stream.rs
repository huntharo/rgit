//! Frame on unprefixed Git headers. Hunk lines always have a prefix and
//! base85 records contain no spaces. Keep traditional diffs together because
//! a deletion and an addition can look like a ---/+++ header pair.
use super::{Error, FilePatch, Line, PATCH_LIMIT, ParseOptions, invalid, parse_with};
use std::io::{BufRead, Read};

#[derive(Default)]
pub struct ApplyInput {
    patches: Vec<FilePatch>,
    bytes: usize,
    records: usize,
}

const LIMIT: Error = Error::UnsupportedCapability("patch input exceeds byte limit");

impl ApplyInput {
    pub fn read(
        &mut self,
        mut reader: impl BufRead,
        strip: usize,
        reverse: bool,
        options: ParseOptions,
    ) -> Result<(), Error> {
        let first = self.patches.len();
        let mut section = Vec::new();
        let mut offset = 0;
        let mut lines = 0;
        loop {
            let start = section.len();
            let n = reader
                .by_ref()
                .take((PATCH_LIMIT + 1 - start) as u64)
                .read_until(b'\n', &mut section)?;
            self.bytes += n;
            if self.bytes > 2 * PATCH_LIMIT {
                return Err(LIMIT);
            }
            if n == 0 || section[start..].starts_with(b"diff --git ") {
                let mut parsed = parse_with(
                    &section[..start],
                    strip,
                    reverse,
                    ParseOptions {
                        allow_empty: true,
                        ..options
                    },
                )?;
                if reverse {
                    parsed.reverse();
                }
                for mut patch in parsed {
                    for hunk in &mut patch.hunks {
                        hunk.number += offset;
                    }
                    patch.pack_lines()?;
                    self.records += 1
                        + patch.hunks.len()
                        + patch.hunks.iter().map(|h| h.lines.len()).sum::<usize>();
                    if self.records > 1_000_000 {
                        return Err(LIMIT);
                    }
                    self.patches.push(patch);
                }
                if n == 0 {
                    break;
                }
                section.copy_within(start.., 0);
                section.truncate(n);
                offset += lines;
                lines = 0;
            }
            lines += 1;
            if section.len() > PATCH_LIMIT || lines > 1_000_000 {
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
    }

    pub fn finish(self) -> Vec<FilePatch> {
        self.patches
    }
}

// The transaction needs every path before publication. Keep the headers
// resident, but release per-line allocations between files, including when
// checking whitespace. Lengths preserve missing final newlines on either side.
#[derive(Clone, Debug)]
pub(super) struct PackedLines {
    data: Vec<u8>,
    size: usize,
    added: usize,
    removed: usize,
}

impl FilePatch {
    pub(super) fn pack_lines(&mut self) -> Result<(), Error> {
        let stat = self.stat();
        let (added, removed) = (stat.added, stat.removed);
        let mut raw = Vec::new();
        for hunk in &self.hunks {
            raw.extend_from_slice(&(hunk.lines.len() as u32).to_le_bytes());
            for line in &hunk.lines {
                raw.push(line.kind);
                raw.extend_from_slice(&(line.content.len() as u32).to_le_bytes());
                raw.extend_from_slice(&line.content);
            }
        }
        if raw.len() < 4096 {
            return Ok(());
        }
        let mut data = Vec::new();
        crate::write::object::compress_object(&mut data, b"", &raw)?;
        for hunk in &mut self.hunks {
            hunk.lines = Vec::new();
        }
        self.packed = Some(PackedLines {
            data,
            size: raw.len(),
            added,
            removed,
        });
        Ok(())
    }

    pub(super) fn unpack_lines(&mut self) -> Result<(), Error> {
        let Some(packed) = self.packed.take() else {
            return Ok(());
        };
        let raw = crate::store::loose::inflate(&packed.data, packed.size)?;
        let mut input = raw.as_slice();
        let number = |input: &mut &[u8]| -> Result<usize, Error> {
            let mut bytes = [0; 4];
            input.read_exact(&mut bytes)?;
            Ok(u32::from_le_bytes(bytes) as usize)
        };
        for hunk in &mut self.hunks {
            for _ in 0..number(&mut input)? {
                let kind = *input.split_off_first().ok_or_else(invalid)?;
                let len = number(&mut input)?;
                let content = input.split_off(..len).ok_or_else(invalid)?.to_vec();
                hunk.lines.push(Line { kind, content });
            }
        }
        Ok(())
    }
    pub(super) fn packed_counts(&self) -> Option<(usize, usize)> {
        self.packed.as_ref().map(|p| (p.added, p.removed))
    }
}

#[cfg(test)]
mod tests {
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
                assert!(patch.packed.is_some());
                assert!(patch.hunks[0].lines.is_empty());
                assert_eq!((patch.stat().added, patch.stat().removed), (1, 1));
                let (old, new) = (b"old\n".as_slice(), body.as_bytes());
                let (old, new) = if reverse { (new, old) } else { (old, new) };
                assert_eq!(patch.edit(old, b"path")?, new);
            }
        }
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
