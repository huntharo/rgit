//! Unified diff parsing and byte-oriented application, independent of the filesystem.

use std::{ops::Range, sync::Arc};

use bstr::ByteSlice;

use body::{Body, Builder, Count, Line, newlines};

use crate::{
    BStr, Error, ObjectId, Repository,
    inspection::{store_corrupt, validate_path},
    log_show::{Commit, FileStat, HistoryDiff},
    plumbing::{ObjectReader, quoted_path, split_once},
};

pub(crate) mod binary;
mod body;
pub(crate) mod mail;
mod select;
mod stream;
pub use stream::ApplyInput;
mod whitespace;
pub use whitespace::WhitespaceIssue;

/// Options for patches read by apply. Other consumers keep their own hunk
/// selection and boundary rules (e.g. interactive staging splits context).
#[derive(Clone, Copy, Debug, Default)]
pub struct ParseOptions {
    pub allow_empty: bool,
    pub recount: bool,
    pub ignore_space: bool,
    pub inaccurate_eof: bool,
    pub anchor: bool,
}

#[derive(Debug)]
pub struct PatchMismatch(pub Vec<u8>);

impl std::fmt::Display for PatchMismatch {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "patch does not apply to {}", self.0.as_bstr())
    }
}

impl std::error::Error for PatchMismatch {}

#[derive(Debug)]
pub struct IndexMismatch(pub Vec<u8>);

impl std::fmt::Display for IndexMismatch {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}: does not match index", self.0.as_bstr())
    }
}

impl std::error::Error for IndexMismatch {}

pub(crate) fn mismatch(path: &[u8]) -> Error {
    Error::Other(Box::new(PatchMismatch(path.to_vec())))
}

pub use mail::{HeaderKind, MailInfo, encode_header, mail_header, mail_info, split_mailbox};
pub(crate) use select::select;

const PATCH_LIMIT: usize = 128 * 1024 * 1024;
/// Match the object store's maximum blob size. The cumulative patch
/// input and the preflight working set are accounted separately.
pub(crate) const IMAGE_LIMIT: usize = 256 * 1024 * 1024;
const NO_NEWLINE: &[u8] = b"\\ No newline at end of file\n";

#[derive(Clone, Debug)]
pub struct FilePatch {
    pub old: Option<Vec<u8>>,
    pub new: Option<Vec<u8>>,
    pub old_mode: Option<u32>,
    pub new_mode: Option<u32>,
    /// Abbreviated preimage and postimage blob IDs from the `index` line,
    /// used to reconstruct a base tree for a three-way fallback.
    pub(crate) ids: Option<(Vec<u8>, Vec<u8>)>,
    options: ParseOptions,
    fix_eol: Option<bool>,
    pub similarity: Option<u8>,
    /// A copy reads the original source without consuming it.
    pub copy: bool,
    hunks: Vec<Hunk>,
    binary: Option<binary::BinaryPatch>,
}

#[derive(Clone, Debug)]
struct Hunk {
    header: Vec<u8>,
    number: usize,
    old: usize,
    new: usize,
    body: Body,
}

pub struct PatchStat<'a> {
    pub old: Option<&'a [u8]>,
    pub new: Option<&'a [u8]>,
    pub added: usize,
    pub removed: usize,
    pub binary: bool,
}

impl FilePatch {
    pub fn prepend_directory(&mut self, directory: &[u8]) -> Result<(), Error> {
        if directory.starts_with(b"/") {
            return Err(Error::InvalidPath(directory.to_vec()));
        }
        let mut prefix = Vec::new();
        for part in directory.split(|&b| b == b'/') {
            if part.is_empty() || part == b"." {
                continue;
            }
            validate_path(part)?;
            prefix.extend_from_slice(part);
            prefix.push(b'/');
        }
        if !prefix.is_empty() {
            for path in self.old.iter_mut().chain(self.new.iter_mut()) {
                *path = [prefix.as_slice(), path].concat();
                validate_path(path)?;
            }
        }
        Ok(())
    }

    pub(crate) fn metadata_only(&self) -> bool {
        self.hunks.is_empty() && self.binary.is_none()
    }

    /// Whether this patch only adds a file whose text it holds in full.
    pub(crate) fn creates_text(&self) -> bool {
        self.old.is_none()
            && self.new.is_some()
            && self.binary.is_none()
            && self.new_mode != Some(0o160000)
    }

    /// An upper bound on the text this patch can add.
    pub(crate) fn text_len(&self) -> usize {
        self.hunks.iter().map(|hunk| hunk.body.raw().len()).sum()
    }

    pub fn stat(&self) -> PatchStat<'_> {
        let mut stat = PatchStat {
            old: self.old.as_deref(),
            new: self.new.as_deref(),
            added: 0,
            removed: 0,
            binary: self.binary.is_some(),
        };
        for hunk in &self.hunks {
            stat.added += hunk.body.count.added;
            stat.removed += hunk.body.count.removed;
        }
        stat
    }

    pub(crate) fn edit(&self, data: &[u8], path: &[u8]) -> Result<Vec<u8>, Error> {
        Ok(self.edit_with_work(data, path)?.0)
    }

    pub(crate) fn edit_blob(
        &self,
        data: &[u8],
        path: &[u8],
        old: ObjectId,
    ) -> Result<Vec<u8>, Error> {
        match &self.binary {
            Some(binary) if binary.old != old => Err(mismatch(path)),
            Some(binary) => binary.edit(old, data),
            None => Ok(self.edit_text(data, path, Some(old), None)?.0),
        }
    }

    fn edit_with_work(&self, data: &[u8], path: &[u8]) -> Result<(Vec<u8>, usize), Error> {
        self.edit_text(data, path, None, None)
    }

    pub(crate) fn edit_rejecting(
        &self,
        data: &[u8],
        path: &[u8],
        old: ObjectId,
        rejected: &mut Vec<u8>,
    ) -> Result<Vec<u8>, Error> {
        if self.binary.is_some() {
            return self.edit_blob(data, path, old);
        }
        Ok(self.edit_text(data, path, Some(old), Some(rejected))?.0)
    }

    // A diff attribute can force unified hunks for binary-looking data
    // (for example, UTF-16 resources). Only accept exact blob endpoints,
    // including the null name on creation or deletion.
    fn binary_text_target(&self, path: &[u8], old: Option<ObjectId>) -> Result<ObjectId, Error> {
        let (Some(old), Some((before, after))) = (old, &self.ids) else {
            return Err(Error::UnsupportedCapability("patching binary content"));
        };
        if old != ObjectId::from_hex(before)? {
            return Err(mismatch(path));
        }
        let new = ObjectId::from_hex(after)?;
        if new.kind() != old.kind() || new.is_null() != self.new.is_none() {
            return Err(invalid());
        }
        Ok(new)
    }

    fn edit_text(
        &self,
        data: &[u8],
        path: &[u8],
        old: Option<ObjectId>,
        mut rejected: Option<&mut Vec<u8>>,
    ) -> Result<(Vec<u8>, usize), Error> {
        // A metadata-only binary copy has no binary header. Keep the
        // existing refusal for unsupported text copy patches.
        let binary = crate::diff_options::is_binary(data, b"");
        if self.copy && (!binary || !self.hunks.is_empty()) {
            return Err(Error::UnsupportedCapability("text copy patches"));
        }
        if self.hunks.is_empty() {
            return Ok((data.to_vec(), 0));
        }
        let mut target = binary
            .then(|| self.binary_text_target(path, old))
            .transpose()?;
        let source: Vec<&[u8]> = data.lines_with_terminator().collect();
        let mut output = Vec::with_capacity(data.len() + self.text_len());
        // Copy unchanged lines together: they are adjacent in `data`.
        let at = |line: usize| {
            source.get(line).map_or(data.len(), |line| {
                line.as_ptr() as usize - data.as_ptr() as usize
            })
        };
        let span = |lines: Range<usize>| &data[at(lines.start)..at(lines.end)];
        let mut cursor = 0;
        let mut offset = 0;
        let limit = 64 * 1024 * 1024usize;
        let mut budget = limit;
        let normalize = |lines: &[&[u8]]| normalized(lines, self.fix_eol);
        let fuzzy =
            (self.options.ignore_space || self.fix_eol.is_some()).then(|| normalize(&source));
        let keys = fuzzy
            .as_ref()
            .map(|lines| lines.iter().map(Vec::as_slice).collect::<Vec<_>>());
        let hunk_count = self.hunks.len();
        let source_no_eof_nl = source.last().is_some_and(|line| !line.ends_with(b"\n"));
        for (hunk_index, hunk) in self.hunks.iter().enumerate() {
            // The body of a new file has no old lines to look for.
            let old: Vec<_> = hunk
                .body
                .lines()
                .filter(|line| line.kind != b'+')
                .map(|line| line.content)
                .take(hunk.body.count.old_lines())
                .collect();
            let expected = hunk.old.saturating_add_signed(offset);
            let normalized_old = keys.as_ref().map(|_| normalize(&old));
            let pattern = normalized_old
                .as_ref()
                .map(|lines| lines.iter().map(Vec::as_slice).collect::<Vec<_>>());
            let haystack = keys.as_deref().unwrap_or(&source);
            let needle = pattern.as_deref().unwrap_or(&old);
            // No trailing context means the preimage must end at EOF.
            let end = self.options.anchor && hunk.body.last().is_some_and(|l| l.kind != b' ');
            let start = self.options.anchor && hunk.old == 0 && cursor == 0 && !old.is_empty();
            let first = if end {
                cursor.max(source.len().saturating_sub(old.len()))
            } else {
                cursor
            };
            let mut stripped_eof = false;
            let mut position = find_context(haystack, needle, first, expected, &mut budget)?
                .filter(|&p| !start || p == 0);
            if position.is_none()
                && self.options.inaccurate_eof
                && hunk_index + 1 == hunk_count
                && source_no_eof_nl
                && old.last().is_some_and(|line| line.ends_with(b"\n"))
            {
                let mut eof_old = old.clone();
                if let Some(last) = eof_old.last_mut() {
                    *last = &last[..last.len() - 1];
                }
                let eof_norm = keys.as_ref().map(|_| normalize(&eof_old));
                let eof_pat = eof_norm
                    .as_ref()
                    .map(|lines| lines.iter().map(Vec::as_slice).collect::<Vec<_>>());
                let eof_needle = eof_pat.as_deref().unwrap_or(&eof_old);
                let eof_first = cursor.max(source.len().saturating_sub(eof_old.len()));
                position = find_context(haystack, eof_needle, eof_first, expected, &mut budget)?
                    .filter(|&p| !start || p == 0)
                    .filter(|&p| p + eof_old.len() == source.len());
                stripped_eof = position.is_some();
            }
            let Some(position) = position else {
                if let Some(output) = rejected.as_deref_mut() {
                    if output.is_empty() {
                        output.extend_from_slice(b"diff a/");
                        output.extend_from_slice(path);
                        output.extend_from_slice(b" b/");
                        output.extend_from_slice(path);
                        output.extend_from_slice(b"\t(rejected hunks)\n");
                    }
                    output.extend_from_slice(&hunk.header);
                    for line in hunk.body.lines() {
                        output.push(line.kind);
                        output.extend_from_slice(line.content);
                        if !line.content.ends_with(b"\n") {
                            output.extend_from_slice(b"\n\\ No newline at end of file\n");
                        }
                    }
                    continue;
                }
                return Err(mismatch(path));
            };
            output.extend_from_slice(span(cursor..position));
            // Git keeps an exact preimage unchanged. When matching required
            // whitespace repair, emit the corrected context from the match.
            let corrected = self.fix_eol.is_some() && source[position..position + old.len()] != old;
            let strip_last_plus = stripped_eof
                && hunk
                    .body
                    .last()
                    .is_some_and(|line| line.kind == b'+' && line.content.ends_with(b"\n"));
            let last_line_index = hunk.body.count.total().saturating_sub(1);
            let mut index = position;
            for (line_idx, line) in hunk.body.lines().enumerate() {
                match line.kind {
                    b'+' => {
                        if strip_last_plus && line_idx == last_line_index {
                            output.extend_from_slice(&line.content[..line.content.len() - 1]);
                        } else {
                            output.extend_from_slice(line.content);
                        }
                    }
                    b' ' if corrected => output.extend_from_slice(haystack[index]),
                    b' ' => output.extend_from_slice(source[index]),
                    _ => {}
                }
                index += usize::from(line.kind != b'+');
            }
            offset = position as isize - hunk.old as isize;
            cursor = position + old.len();
        }
        output.extend_from_slice(span(cursor..source.len()));
        if target.is_none() && crate::diff_options::is_binary(b"", &output) {
            target = Some(self.binary_text_target(path, old)?);
        }
        if let Some(id) = target {
            binary::check_output(id, &output)?;
        }
        Ok((output, limit - budget))
    }

    pub(crate) fn reverse(&mut self) {
        std::mem::swap(&mut self.old, &mut self.new);
        if let Some((old, new)) = &mut self.ids {
            std::mem::swap(old, new);
        }
        std::mem::swap(&mut self.old_mode, &mut self.new_mode);
        if let Some(binary) = &mut self.binary {
            std::mem::swap(&mut binary.old, &mut binary.new);
            std::mem::swap(&mut binary.forward, &mut binary.reverse);
        }
        for hunk in &mut self.hunks {
            std::mem::swap(&mut hunk.old, &mut hunk.new);
            // Keep canonical `-` before `+` order within each edit block so
            // rejected hunks and blank-at-eof whitespace checks see standard order.
            let mut body = Builder::with_capacity(hunk.body.raw().len());
            let mut added = Vec::new();
            for line in hunk.body.lines() {
                match line.kind {
                    b'+' => body.push(b'-', line.content),
                    b'-' => added.push(line.content),
                    _ => {
                        for content in added.drain(..) {
                            body.push(b'+', content);
                        }
                        body.push(b' ', line.content);
                    }
                }
            }
            for content in added {
                body.push(b'+', content);
            }
            hunk.body = body.finish();
            let old_count = hunk.body.count.old_lines();
            let new_count = hunk.body.count.new_lines();
            let old_start = if old_count == 0 {
                hunk.old
            } else {
                hunk.old + 1
            };
            let new_start = if new_count == 0 {
                hunk.new
            } else {
                hunk.new + 1
            };
            hunk.header =
                format!("@@ -{old_start},{old_count} +{new_start},{new_count} @@\n").into_bytes();
        }
    }
}

// Keep the prefix matcher linear even for long runs of repeated whitespace.
fn normalized(lines: &[&[u8]], fix_eol: Option<bool>) -> Vec<Vec<u8>> {
    lines
        .iter()
        .map(|line| {
            if let Some(cr_at_eol) = fix_eol {
                let body = line.strip_suffix(b"\n").unwrap_or(line);
                let body = if cr_at_eol {
                    body.strip_suffix(b"\r").unwrap_or(body)
                } else {
                    body
                };
                let mut key = body.trim_ascii_end().to_vec();
                key.extend_from_slice(&line[body.len()..]);
                return key;
            }
            let mut key = Vec::new();
            for &byte in line.strip_suffix(b"\n").unwrap_or(line) {
                if matches!(byte, b' ' | b'\t' | b'\r') {
                    if key.last() != Some(&b' ') {
                        key.push(b' ');
                    }
                } else {
                    key.push(byte);
                }
            }
            key
        })
        .collect()
}

fn equal_line(left: &[u8], right: &[u8], budget: &mut usize) -> Result<bool, Error> {
    *budget =
        budget
            .checked_sub(1 + left.len().min(right.len()))
            .ok_or(Error::UnsupportedCapability(
                "patch context matching work limit",
            ))?;
    Ok(left == right)
}

// Advance a prefix match, retaining overlapping matches after a mismatch.
fn advance_match(
    pattern: &[&[u8]],
    prefixes: &[usize],
    mut matched: usize,
    line: &[u8],
    budget: &mut usize,
) -> Result<usize, Error> {
    loop {
        if equal_line(line, pattern[matched], budget)? {
            return Ok(matched + 1);
        }
        if matched == 0 {
            return Ok(0);
        }
        matched = prefixes[matched - 1];
    }
}

fn find_context(
    source: &[&[u8]],
    pattern: &[&[u8]],
    cursor: usize,
    expected: usize,
    budget: &mut usize,
) -> Result<Option<usize>, Error> {
    let Some(last) = source
        .len()
        .checked_sub(pattern.len())
        .filter(|&last| cursor <= last)
    else {
        return Ok(None);
    };
    let preferred = expected.clamp(cursor, last);
    if pattern.is_empty() {
        return Ok((expected == preferred).then_some(preferred));
    }
    let mut matched = 0;
    for (&actual, &wanted) in source[preferred..preferred + pattern.len()]
        .iter()
        .zip(pattern)
    {
        if !equal_line(actual, wanted, budget)? {
            break;
        }
        matched += 1;
    }
    if matched == pattern.len() {
        return Ok(Some(preferred));
    }
    if cursor == last {
        return Ok(None);
    }

    let mut prefixes = vec![0; pattern.len()];
    matched = 0;
    for (i, &line) in pattern.iter().enumerate().skip(1) {
        matched = advance_match(pattern, &prefixes, matched, line, budget)?;
        prefixes[i] = matched;
    }

    // Search both directions in growing windows. The prefix matcher visits
    // each window in linear work, even with highly repetitive context.
    let limit = (preferred - cursor).max(last - preferred);
    let mut radius = 1;
    loop {
        let start = preferred.saturating_sub(radius).max(cursor);
        let end = preferred.saturating_add(radius).min(last);
        matched = 0;
        let mut best = None;
        for (i, &line) in source[start..end + pattern.len()].iter().enumerate() {
            matched = advance_match(pattern, &prefixes, matched, line, budget)?;
            if matched == pattern.len() {
                let position = start + i + 1 - pattern.len();
                let rank = (position.abs_diff(preferred), position < preferred);
                if best.is_none_or(|(previous, _)| rank < previous) {
                    best = Some((rank, position));
                }
                matched = prefixes[matched - 1];
            }
        }
        if best.is_some() || radius >= limit {
            return Ok(best.map(|(_, position)| position));
        }
        radius = radius.saturating_mul(2).min(limit);
    }
}

pub fn parse(input: &[u8], strip: usize, reverse: bool) -> Result<Vec<FilePatch>, Error> {
    parse_with(input, strip, reverse, ParseOptions::default())
}

pub fn parse_with(
    input: &[u8],
    strip: usize,
    reverse: bool,
    options: ParseOptions,
) -> Result<Vec<FilePatch>, Error> {
    if input.len() > PATCH_LIMIT {
        let mut stream = ApplyInput::default();
        stream.read(input, strip, reverse, options)?;
        return Ok(stream.finish());
    }
    let text = Arc::new(input.to_vec());
    let mut remaining = usize::MAX;
    let mut patches = parse_range(
        &text,
        0..input.len(),
        strip,
        reverse,
        options,
        &mut remaining,
    )?
    .files;
    if reverse {
        patches.reverse();
    }
    Ok(patches)
}

fn oversized() -> Error {
    Error::UnsupportedCapability("binary or oversized patch")
}

struct ParsedRange {
    files: Vec<FilePatch>,
    // Bytes consumed by the binary decoder, excluding the header and
    // trailing text. Only a single-file section may use this allowance.
    payload: Range<usize>,
}

/// Parse one range of `text`, sharing it with the hunks. Patches keep their
/// input order, also when each of them is reversed.
fn parse_range(
    text: &Arc<Vec<u8>>,
    range: Range<usize>,
    strip: usize,
    reverse: bool,
    options: ParseOptions,
    remaining: &mut usize,
) -> Result<ParsedRange, Error> {
    let mut payload = 0..0;
    let base = range.start;
    let input = text.get(range).ok_or_else(invalid)?;
    if stream::section_too_large(input) {
        return Err(oversized());
    }
    // Hunk bodies and the optional function text after the closing @@
    // can quote arbitrary source bytes. The ranges themselves are parsed
    // strictly by hunk_header. Reject NUL everywhere else in the framing.
    let mut framing = 0;
    let offset_of = |line: &[u8]| line.as_ptr() as usize - input.as_ptr() as usize;
    let mut lines = input.lines_with_terminator().peekable();
    let mut patches = Vec::new();
    let mut line_number = 1;
    let mut counted = 0;
    while let Some(line) = lines.next() {
        let line = line.strip_suffix(b"\n").unwrap_or(line);
        let git = line.strip_prefix(b"diff --git ");
        if git.is_none() && !line.starts_with(b"--- ") {
            if line.starts_with(b"diff --") || line.starts_with(b"@@ ") {
                return Err(invalid());
            }
            continue;
        }
        // A separator in a cover letter is not a traditional diff header.
        if git.is_none() && !lines.peek().is_some_and(|next| next.starts_with(b"+++ ")) {
            continue;
        }
        *remaining = remaining.checked_sub(1).ok_or(stream::LIMIT)?;
        let mut old = None;
        let mut new = None;
        let mut old_mode = None;
        let mut new_mode = None;
        let mut lifecycle = (false, false);
        let mut rename = (None, None);
        let mut copy = None;
        let mut headers = false;
        let mut binary = None;
        let mut ids = None;
        let mut similarity = None;

        if git.is_none() {
            (old, new) = labels(line, lines.next(), strip)?;
            headers = true;
        } else {
            while let Some(&line) = lines.peek() {
                let line = line.strip_suffix(b"\n").unwrap_or(line);
                if let Some(raw) = line.strip_prefix(b"old mode ") {
                    old_mode = Some(mode(raw)?);
                } else if let Some(raw) = line.strip_prefix(b"new mode ") {
                    new_mode = Some(mode(raw)?);
                } else if let Some(raw) = line.strip_prefix(b"new file mode ") {
                    new_mode = Some(mode(raw)?);
                    lifecycle.0 = true;
                } else if let Some(raw) = line.strip_prefix(b"deleted file mode ") {
                    old_mode = Some(mode(raw)?);
                    lifecycle.1 = true;
                } else if let Some(raw) = line
                    .strip_prefix(b"rename ")
                    .or_else(|| line.strip_prefix(b"copy "))
                {
                    let is_copy = line.starts_with(b"copy ");
                    if copy.replace(is_copy).is_some_and(|was| was != is_copy) {
                        return Err(invalid());
                    }
                    if let Some(from) = raw.strip_prefix(b"from ")
                        && rename.0.is_none()
                    {
                        rename.0 = Some(rename_path(from, b"a/", strip)?);
                    } else if let Some(to) = raw.strip_prefix(b"to ")
                        && rename.1.is_none()
                    {
                        rename.1 = Some(rename_path(to, b"b/", strip)?);
                    } else {
                        return Err(invalid());
                    }
                } else if let Some(raw) = line.strip_prefix(b"index ") {
                    let (pair, modes) =
                        split_once(raw, b' ').map_or((raw, None), |(a, b)| (a, Some(b)));
                    ids = Some(pair);
                    if let Some(raw) = modes {
                        let mode = mode(raw)?;
                        old_mode = old_mode.or(Some(mode));
                        new_mode = new_mode.or(Some(mode));
                    }
                } else if line.starts_with(b"--- ") {
                    lines.next();
                    (old, new) = labels(line, lines.next(), strip)?;
                    headers = true;
                    break;
                } else if line == b"GIT binary patch" {
                    let (left, right) = ids
                        .and_then(|ids| {
                            let (left, right) = split_once(ids, b'.')?;
                            Some((left, right.strip_prefix(b".")?))
                        })
                        .ok_or_else(invalid)?;
                    let (left, right) = (ObjectId::from_hex(left)?, ObjectId::from_hex(right)?);
                    if left.kind() != right.kind() {
                        return Err(invalid());
                    }
                    lines.next();
                    let start = offset_of(lines.peek().ok_or_else(invalid)?);
                    let forward = binary::parse_hunk(&mut lines)?.ok_or_else(invalid)?;
                    let reverse = binary::parse_hunk(&mut lines)?;
                    payload = start..lines.peek().map_or(input.len(), |line| offset_of(line));
                    binary = Some(binary::BinaryPatch {
                        old: left,
                        new: right,
                        forward: Some(forward),
                        reverse,
                    });
                    break;
                } else if line.starts_with(b"Binary files ") {
                    return Err(Error::UnsupportedCapability(
                        "binary change notice without patch data",
                    ));
                } else if let Some(percent) = line.strip_prefix(b"similarity index ") {
                    similarity = percent
                        .strip_suffix(b"%")
                        .and_then(|s| std::str::from_utf8(s).ok()?.parse::<u8>().ok())
                        .filter(|v| *v <= 100);
                } else if !line.starts_with(b"dissimilarity index ") {
                    break;
                }
                lines.next();
            }
        }
        match rename {
            (Some(from), Some(to)) if !lifecycle.0 && !lifecycle.1 => {
                if headers && (old.as_ref() != Some(&from) || new.as_ref() != Some(&to)) {
                    return Err(invalid());
                }
                (old, new) = (Some(from), Some(to));
            }
            (None, None) => {
                if !headers {
                    let (a, b) = git_paths(git.ok_or_else(invalid)?, strip)?;
                    old = (!lifecycle.0).then_some(a);
                    new = (!lifecycle.1).then_some(b);
                } else if (lifecycle.0 && old.is_some()) || (lifecycle.1 && new.is_some()) {
                    return Err(invalid());
                }
            }
            _ => return Err(invalid()),
        }
        if (old.is_none() && new.is_none()) || (copy == Some(true) && old == new) {
            return Err(invalid());
        }
        if binary.as_ref().is_some_and(|binary| {
            binary.old.is_null() != old.is_none() || binary.new.is_null() != new.is_none()
        }) {
            return Err(invalid());
        }
        let mut hunks = Vec::new();
        let mut last = (0, 0);
        while lines.peek().is_some_and(|line| line.starts_with(b"@@ ")) {
            if !headers {
                return Err(invalid());
            }
            *remaining = remaining.checked_sub(1).ok_or(stream::LIMIT)?;
            let header = lines.next().ok_or_else(invalid)?;
            let (mut hunk, mut old_count, mut new_count) = hunk_header(header)?;
            let offset = offset_of(header);
            line_number += newlines(&input[counted..offset]);
            counted = offset;
            hunk.number = line_number;
            if options.recount {
                old_count = 0;
                new_count = 0;
                for raw in lines.clone() {
                    if raw.starts_with(b"--- ") {
                        break;
                    }
                    match raw.first() {
                        Some(b' ' | b'\n') => {
                            old_count += 1;
                            new_count += 1;
                        }
                        Some(b'-') => old_count += 1,
                        Some(b'+') => new_count += 1,
                        Some(b'\\') => {}
                        _ => break,
                    }
                }
            }
            if hunk.old < last.0 || hunk.new < last.1 {
                return Err(invalid());
            }
            last = (
                hunk.old.checked_add(old_count).ok_or_else(invalid)?,
                hunk.new.checked_add(new_count).ok_or_else(invalid)?,
            );
            let (mut before, mut after) = (old_count, new_count);
            let start = offset + header.len();
            if input[framing..offset].find_byte(0).is_some() {
                return Err(oversized());
            }
            let mut end = start;
            let mut count = Count::default();
            while before != 0 || after != 0 {
                // Some diff producers omit the prefix on blank context lines.
                let raw = lines.next().ok_or_else(invalid)?;
                let (kind, data) = if raw == b"\n" {
                    (b' ', raw)
                } else {
                    (raw[0], &raw[1..])
                };
                if !matches!(kind, b' ' | b'+' | b'-') || !data.ends_with(b"\n") {
                    return Err(invalid());
                }
                before = before
                    .checked_sub(usize::from(kind != b'+'))
                    .ok_or_else(invalid)?;
                after = after
                    .checked_sub(usize::from(kind != b'-'))
                    .ok_or_else(invalid)?;
                end += raw.len();
                count.add(kind);
                if lines.next_if(|line| *line == NO_NEWLINE).is_some() {
                    end += NO_NEWLINE.len();
                    if (kind != b'+' && before != 0) || (kind != b'-' && after != 0) {
                        return Err(invalid());
                    }
                }
            }
            framing = end;
            hunk.body = Body::new(text.clone(), base + start..base + end, count);
            hunks.push(hunk);
        }
        // A payload-free Git copy must explicitly describe identical
        // images. A truncated modified copy must never stage the source
        // bytes under the advertised destination name.
        if copy == Some(true)
            && binary.is_none()
            && hunks.is_empty()
            && (similarity != Some(100) || ids.is_some())
        {
            return Err(invalid());
        }
        if binary.is_none() && hunks.is_empty() && old == new && old_mode == new_mode {
            return Err(invalid());
        }
        let index_ids = ids
            .and_then(|ids| split_once(ids, b'.'))
            .and_then(|(left, right)| Some((left.to_vec(), right.strip_prefix(b".")?.to_vec())))
            .filter(|(left, right)| {
                [left, right]
                    .iter()
                    .all(|id| !id.is_empty() && id.iter().all(u8::is_ascii_hexdigit))
            });
        let mut patch = FilePatch {
            old,
            new,
            old_mode,
            new_mode,
            ids: index_ids,
            options,
            fix_eol: None,
            similarity,
            copy: copy.unwrap_or(false),
            hunks,
            binary,
        };
        if reverse {
            patch.reverse();
        }
        patches.push(patch);
    }
    if input[framing..].find_byte(0).is_some() {
        return Err(oversized());
    }
    if patches.is_empty() && !options.allow_empty {
        return Err(invalid());
    }
    Ok(ParsedRange {
        files: patches,
        payload,
    })
}

fn invalid() -> Error {
    store_corrupt("Malformed unified diff")
}

fn mode(raw: &[u8]) -> Result<u32, Error> {
    match raw {
        b"100644" => Ok(0o100644),
        b"160000" => Ok(0o160000),
        b"100755" => Ok(0o100755),
        b"120000" => Ok(0o120000),
        _ => Err(Error::UnsupportedCapability("unsupported patch file mode")),
    }
}

fn raw_path(raw: &[u8], allow_timestamp: bool) -> Result<Vec<u8>, Error> {
    if raw.starts_with(b"\"") {
        let (path, tail) = quoted_path(raw)?;
        if !(tail.is_empty() || allow_timestamp && tail.starts_with(b"\t")) {
            return Err(invalid());
        }
        Ok(path)
    } else if allow_timestamp {
        Ok(split_once(raw, b'\t')
            .map_or(raw, |(path, _)| path)
            .to_vec())
    } else {
        Ok(raw.to_vec())
    }
}

type Labels = (Option<Vec<u8>>, Option<Vec<u8>>);

fn labels(old: &[u8], next: Option<&[u8]>, strip: usize) -> Result<Labels, Error> {
    let old = old.strip_prefix(b"--- ").ok_or_else(invalid)?;
    let next = next
        .and_then(|line| line.strip_prefix(b"+++ "))
        .ok_or_else(invalid)?;
    let after = next.strip_suffix(b"\n").unwrap_or(next);
    let path = |raw| -> Result<Option<Vec<u8>>, Error> {
        let raw = raw_path(raw, true)?;
        if raw == b"/dev/null" {
            Ok(None)
        } else {
            Ok(Some(strip_path(&raw, strip)?))
        }
    };
    Ok((path(old)?, path(after)?))
}

fn rename_path(raw: &[u8], prefix: &[u8], strip: usize) -> Result<Vec<u8>, Error> {
    let path = raw_path(raw, false)?;
    validate_path(&path)?;
    if strip == 0 {
        return Ok(path);
    }
    strip_path(&[prefix, &path].concat(), strip)
}

fn strip_path(mut path: &[u8], strip: usize) -> Result<Vec<u8>, Error> {
    validate_path(path)?;
    for _ in 0..strip {
        path = split_once(path, b'/').ok_or_else(invalid)?.1;
    }
    validate_path(path)?;
    Ok(path.to_vec())
}

fn git_paths(raw: &[u8], strip: usize) -> Result<(Vec<u8>, Vec<u8>), Error> {
    let (left, right) = if raw.starts_with(b"\"") {
        let (left, rest) = quoted_path(raw)?;
        let right = rest.strip_prefix(b" ").ok_or_else(invalid)?;
        (left, raw_path(right, false)?)
    } else {
        // Without ---/+++ labels Git writes the same path twice. Check
        // the midpoint first so spaces in an unquoted filename are literal.
        let mid = raw.len() / 2;
        if raw.get(mid) == Some(&b' ') && raw.get(2..mid) == raw.get(mid + 3..) {
            (raw[..mid].to_vec(), raw[mid + 1..].to_vec())
        } else {
            let (left, right) = split_once(raw, b' ').ok_or_else(invalid)?;
            (left.to_vec(), raw_path(right, false)?)
        }
    };
    Ok((strip_path(&left, strip)?, strip_path(&right, strip)?))
}

fn hunk_header(header: &[u8]) -> Result<(Hunk, usize, usize), Error> {
    let header = header.strip_prefix(b"@@ -").ok_or_else(invalid)?;
    let (old, next) = split_once(header, b' ').ok_or_else(invalid)?;
    let (new, end) =
        split_once(next.strip_prefix(b"+").ok_or_else(invalid)?, b' ').ok_or_else(invalid)?;
    if !end.starts_with(b"@@") || (!end.starts_with(b"@@ ") && end.contains(&0)) {
        return Err(invalid());
    }
    let parse = |input: &[u8]| -> Result<(usize, usize), Error> {
        let (start, count) = split_once(input, b',').unwrap_or((input, b"1"));
        let number = |raw: &[u8]| {
            if raw.is_empty() || !raw.iter().all(u8::is_ascii_digit) {
                return Err(invalid());
            }
            let n = std::str::from_utf8(raw)
                .map_err(|_| invalid())?
                .parse::<usize>()
                .map_err(|_| invalid())?;
            if n > PATCH_LIMIT {
                return Err(invalid());
            }
            Ok(n)
        };
        let count = number(count)?;
        let start = number(start)?
            .checked_sub(usize::from(count != 0))
            .ok_or_else(invalid)?;
        Ok((start, count))
    };
    let (old, old_count) = parse(old)?;
    let (new, new_count) = parse(new)?;
    if old_count == 0 && new_count == 0 {
        return Err(invalid());
    }
    Ok((
        Hunk {
            header: [b"@@ -".as_slice(), header].concat(),
            number: 0,
            old,
            new,
            body: Builder::default().finish(),
        },
        old_count,
        new_count,
    ))
}

pub struct MailPatch {
    pub id: ObjectId,
    pub commit: Vec<u8>,
    pub stats: Vec<FileStat>,
    pub patch: Vec<u8>,
}

impl Repository {
    pub fn format_patches(
        &self,
        revision: Option<&BStr>,
        count: Option<usize>,
    ) -> Result<Vec<MailPatch>, Error> {
        self.format_patches_with_settings(revision, count, None)
    }

    /// Use the same attribute sources and driver configuration as porcelain diff.
    pub fn format_patches_with_settings(
        &self,
        revision: Option<&BStr>,
        count: Option<usize>,
        settings: Option<&[crate::store::config_stack::Setting]>,
    ) -> Result<Vec<MailPatch>, Error> {
        self.format_patches_with_renames(revision, count, settings, None)
    }

    pub fn format_patches_with_renames(
        &self,
        revision: Option<&BStr>,
        count: Option<usize>,
        settings: Option<&[crate::store::config_stack::Setting]>,
        rename_override: Option<Option<u8>>,
    ) -> Result<Vec<MailPatch>, Error> {
        const MAX_COMMITS: usize = 10_000;
        if count == Some(0) {
            return Ok(Vec::new());
        }
        let renames = match rename_override {
            Some(value) => value,
            None => self.mail_renames(settings)?,
        };
        let revision: Option<&[u8]> = revision.map(AsRef::as_ref);
        let max_count = match count {
            Some(n) => n.min(MAX_COMMITS),
            None => MAX_COMMITS + 1,
        };
        let walk_opts = crate::rev_list::RevListOptions {
            no_merges: true,
            reverse: true,
            max_count: Some(max_count),
            ..crate::rev_list::RevListOptions::default()
        };
        let listed = match revision {
            Some(rev) if crate::rev_list::is_range(rev) => {
                self.rev_list(&[rev.as_bstr()], &walk_opts, crate::GraphLimits::default())?
            }
            _ if count.is_some() => {
                let tip = revision.unwrap_or(b"HEAD");
                self.rev_list(&[tip.as_bstr()], &walk_opts, crate::GraphLimits::default())?
            }
            _ => {
                let base = revision.unwrap_or(b"HEAD^");
                let mut excluded = Vec::with_capacity(base.len() + 1);
                excluded.push(b'^');
                excluded.extend_from_slice(base);
                self.rev_list(
                    &[BStr::new(b"HEAD"), excluded.as_slice().as_bstr()],
                    &walk_opts,
                    crate::GraphLimits::default(),
                )?
            }
        };
        if count.is_none() && listed.commits.len() > MAX_COMMITS {
            return Err(Error::UnsupportedCapability("format-patch commit limit"));
        }
        if listed.commits.is_empty() {
            return Ok(Vec::new());
        }

        let hash = self.object_hash();
        let empty_tree = ObjectId::empty_tree(hash);

        // Single-session tree walk: reuse ONE `TreeChanges` (pack/tree LRU
        // cache) for commit reads, parent tree reads, tree diffs, and blob
        // reads across the entire series, avoiding repeated ODB/pack opens.
        let mut walk = crate::history_filter::TreeChanges::new(self)?;
        walk.objects.expect_long_walk();

        let mut tree_cache = std::collections::HashMap::<ObjectId, ObjectId>::with_capacity(
            listed.commits.len() + 1,
        );
        let mut items = Vec::with_capacity(listed.commits.len());
        let mut commit_bytes = 0usize;
        for row in &listed.commits {
            let (kind, data) = walk.objects.read(row.id)?;
            if kind != crate::ObjectKind::Commit {
                return Err(Error::UnexpectedKind {
                    expected: crate::ObjectKind::Commit,
                    actual: kind,
                });
            }
            commit_bytes = commit_bytes.saturating_add(data.len());
            if commit_bytes > PATCH_LIMIT {
                return Err(Error::UnsupportedCapability(
                    "format-patch series byte limit",
                ));
            }
            let commit = Commit::parse(&data, hash)?;
            let parent_id = commit.parents.first().copied();
            let commit_tree = commit.tree;
            tree_cache.insert(row.id, commit_tree);
            items.push((row.id, data, parent_id, commit_tree));
        }

        let mut pairs = Vec::with_capacity(items.len());
        for (id, data, parent_id, commit_tree) in items {
            let parent_tree = match parent_id {
                None => empty_tree,
                Some(pid) => {
                    if let Some(&tree) = tree_cache.get(&pid) {
                        tree
                    } else {
                        let (_, parent_data) = walk.objects.read(pid)?;
                        let ptree = crate::inspection::object_link(&parent_data, b"tree ", hash)?;
                        tree_cache.insert(pid, ptree);
                        ptree
                    }
                }
            };
            pairs.push((id, data, parent_tree, commit_tree));
        }

        type MailDiff = (Vec<FileStat>, Vec<u8>);
        let empty_specs = crate::pathspec::Pathspecs::new(&[])?;
        let mut headings =
            crate::diff_options::heading::Headings::new(self, &[], settings, Vec::new(), true);
        let content = crate::diff_options::ContentDiff {
            config_settings: settings,
            binary: true,
            ..Default::default()
        };

        // Avoid repeated worktree directory probes when no global, repo, tree,
        // or root `.gitattributes` rules exist and a path's top-level directory
        // is absent from the worktree.
        let has_global_or_tree_attrs = {
            let has_config_attr = if let Some(list) = settings {
                list.iter().any(|s| {
                    let e = &s.entry;
                    e.subsection.is_none()
                        && ((e.section.as_ref() == b"core" && e.name == b"attributesfile")
                            || (e.section.as_ref() == b"attr" && e.name == b"tree"))
                })
            } else {
                self.config_value("core.attributesfile").is_some()
                    || self.config_value("attr.tree").is_some()
            };
            let has_env_attr = crate::store::discover::Selection::explicit_attr_source().is_some()
                || crate::environment::var_os("GIT_ATTR_SOURCE").is_some();
            let has_info_attr = self
                .common_anchor()
                .ok()
                .is_some_and(|a| a.lstat(b"info/attributes").ok().flatten().is_some());
            let has_root_attr = self
                .inner
                .worktree_anchor()
                .is_some_and(|w| w.lstat(b".gitattributes").ok().flatten().is_some());
            has_config_attr || has_env_attr || has_info_attr || has_root_attr
        };
        let worktree_anchor = (!has_global_or_tree_attrs)
            .then(|| self.inner.worktree_anchor())
            .flatten();
        let mut root_exists: std::collections::HashMap<Vec<u8>, bool> =
            std::collections::HashMap::new();
        let mut path_attr_cache: std::collections::HashMap<Vec<u8>, bool> =
            std::collections::HashMap::new();

        struct FastFile {
            path: Vec<u8>,
            code: u8,
            old: Option<crate::diff::Version>,
            new: Option<crate::diff::Version>,
        }

        let mut diffs: Vec<Option<MailDiff>> = vec![None; pairs.len()];
        let mut fast_jobs: Vec<(usize, Vec<FastFile>)> = Vec::new();
        let mut fast_blob_bytes = 0usize;
        let mut fallback_indices: Vec<usize> = Vec::new();

        let render_job = |files: &[FastFile]| -> Result<MailDiff, Error> {
            let mut report = crate::DiffReport::default();
            for file in files {
                let change = crate::DiffChange {
                    path: file.path.clone(),
                    code: file.code,
                    rename: None,
                    dissimilarity: None,
                };
                crate::diff::render_classified(
                    &mut report,
                    &change,
                    file.old.as_ref(),
                    file.new.as_ref(),
                    HistoryDiff::StatPatch,
                    content,
                )?;
            }
            Ok((report.diff.stats, report.diff.patch))
        };

        const FAST_BATCH_BYTES: usize = 32 * 1024 * 1024;
        let mut rendered_bytes = commit_bytes;
        let flush_fast_jobs = |fast_jobs: &mut Vec<(usize, Vec<FastFile>)>,
                               fast_blob_bytes: &mut usize,
                               diffs: &mut [Option<MailDiff>],
                               rendered_bytes: &mut usize|
         -> Result<(), Error> {
            if fast_jobs.is_empty() {
                return Ok(());
            }
            if fast_jobs.len() >= 8 && *fast_blob_bytes >= 32 * 1024 {
                let max_workers = std::env::var("RAYON_NUM_THREADS")
                    .ok()
                    .and_then(|v| v.parse::<usize>().ok())
                    .filter(|&n| n > 0)
                    .unwrap_or_else(|| {
                        std::thread::available_parallelism()
                            .map(usize::from)
                            .unwrap_or(1)
                    })
                    .clamp(1, 8);
                let workers = (fast_jobs.len() / 4).clamp(1, max_workers);
                let chunk_size = fast_jobs.len().div_ceil(workers);
                let jobs_ref = fast_jobs.as_slice();
                let mut results: Vec<Result<Vec<(usize, MailDiff)>, Error>> =
                    Vec::with_capacity(workers);
                std::thread::scope(|scope| {
                    let mut handles = Vec::with_capacity(workers);
                    for chunk in jobs_ref.chunks(chunk_size) {
                        handles.push(scope.spawn(move || {
                            let mut out = Vec::with_capacity(chunk.len());
                            for (idx, files) in chunk {
                                out.push((*idx, render_job(files)?));
                            }
                            Ok::<_, Error>(out)
                        }));
                    }
                    for handle in handles {
                        results.push(handle.join().unwrap_or_else(|_| {
                            Err(Error::Injected("format-patch worker panicked"))
                        }));
                    }
                });
                for chunk in results {
                    for (idx, diff) in chunk? {
                        *rendered_bytes = rendered_bytes.saturating_add(diff.1.len());
                        if *rendered_bytes > PATCH_LIMIT {
                            return Err(Error::UnsupportedCapability(
                                "format-patch series byte limit",
                            ));
                        }
                        diffs[idx] = Some(diff);
                    }
                }
            } else {
                for (idx, files) in fast_jobs.iter() {
                    let diff = render_job(files)?;
                    *rendered_bytes = rendered_bytes.saturating_add(diff.1.len());
                    if *rendered_bytes > PATCH_LIMIT {
                        return Err(Error::UnsupportedCapability(
                            "format-patch series byte limit",
                        ));
                    }
                    diffs[*idx] = Some(diff);
                }
            }
            fast_jobs.clear();
            *fast_blob_bytes = 0;
            Ok(())
        };

        for (idx, &(_, _, parent_tree, commit_tree)) in pairs.iter().enumerate() {
            if parent_tree == commit_tree {
                diffs[idx] = Some((Vec::new(), Vec::new()));
                continue;
            }
            let rows = walk.for_diff(parent_tree, commit_tree, &empty_specs, b"")?;
            if rows.is_empty() {
                diffs[idx] = Some((Vec::new(), Vec::new()));
                continue;
            }
            let mut has_add = false;
            let mut has_del = false;
            let mut needs_fallback = false;
            for (path, row) in &rows {
                has_add |= row.before.is_none() && row.after.is_some();
                has_del |= row.before.is_some() && row.after.is_none();
                if row.before.as_ref().is_some_and(|e| e.mode == 0o160000)
                    || row.after.as_ref().is_some_and(|e| e.mode == 0o160000)
                {
                    needs_fallback = true;
                    break;
                }
                if let Some(&cached) = path_attr_cache.get(path) {
                    if cached {
                        needs_fallback = true;
                        break;
                    }
                    continue;
                }
                if !has_global_or_tree_attrs {
                    let skip = match worktree_anchor {
                        None => true,
                        Some(anchor) => match path.find_byte(b'/') {
                            None => true,
                            Some(slash) => {
                                let top = &path[..slash];
                                let present = if let Some(&v) = root_exists.get(top) {
                                    v
                                } else {
                                    let v = anchor.lstat(top).ok().flatten().is_some();
                                    root_exists.insert(top.to_vec(), v);
                                    v
                                };
                                !present
                            }
                        },
                    };
                    if skip {
                        path_attr_cache.insert(path.clone(), false);
                        continue;
                    }
                }
                let pa = headings.for_path(path)?;
                let special = pa.heading.is_some() || pa.binary.is_some();
                path_attr_cache.insert(path.clone(), special);
                if special {
                    needs_fallback = true;
                    break;
                }
            }
            if needs_fallback || (renames.is_some() && has_add && has_del) {
                fallback_indices.push(idx);
                continue;
            }

            let mut files = Vec::with_capacity(rows.len());
            let mut job_blob_bytes = 0usize;
            let mut read_version =
                |entry: Option<&crate::IndexEntry>| -> Result<Option<crate::diff::Version>, Error> {
                    let Some(entry) = entry else {
                        return Ok(None);
                    };
                    let (kind, data) = walk.objects.read(entry.id)?;
                    if kind != crate::ObjectKind::Blob {
                        return Err(Error::UnexpectedKind {
                            expected: crate::ObjectKind::Blob,
                            actual: kind,
                        });
                    }
                    job_blob_bytes = job_blob_bytes.saturating_add(data.len());
                    Ok(Some(crate::diff::Version {
                        mode: entry.mode,
                        id: entry.id,
                        data,
                    }))
                };
            for (path, row) in rows {
                let old = read_version(row.before.as_ref())?;
                let new = read_version(row.after.as_ref())?;
                let code = match (&row.before, &row.after) {
                    (None, Some(_)) => b'A',
                    (Some(_), None) => b'D',
                    (Some(a), Some(b)) if (a.mode & 0o170000) != (b.mode & 0o170000) => b'T',
                    _ => b'M',
                };
                files.push(FastFile {
                    path,
                    code,
                    old,
                    new,
                });
            }
            if !fast_jobs.is_empty()
                && fast_blob_bytes.saturating_add(job_blob_bytes) > FAST_BATCH_BYTES
            {
                flush_fast_jobs(
                    &mut fast_jobs,
                    &mut fast_blob_bytes,
                    &mut diffs,
                    &mut rendered_bytes,
                )?;
            }
            fast_blob_bytes = fast_blob_bytes.saturating_add(job_blob_bytes);
            fast_jobs.push((idx, files));
            if fast_blob_bytes >= FAST_BATCH_BYTES {
                flush_fast_jobs(
                    &mut fast_jobs,
                    &mut fast_blob_bytes,
                    &mut diffs,
                    &mut rendered_bytes,
                )?;
            }
        }
        drop(walk);
        flush_fast_jobs(
            &mut fast_jobs,
            &mut fast_blob_bytes,
            &mut diffs,
            &mut rendered_bytes,
        )?;
        drop(fast_jobs);

        if !fallback_indices.is_empty() {
            if fallback_indices.len() >= 16 {
                let max_workers = std::env::var("RAYON_NUM_THREADS")
                    .ok()
                    .and_then(|v| v.parse::<usize>().ok())
                    .filter(|&n| n > 0)
                    .unwrap_or_else(|| {
                        std::thread::available_parallelism()
                            .map(usize::from)
                            .unwrap_or(1)
                    })
                    .clamp(1, 8);
                let batch_size = max_workers * 8;
                let pairs_ref = pairs.as_slice();
                for batch in fallback_indices.chunks(batch_size) {
                    let workers = (batch.len() / 4).clamp(1, max_workers);
                    let chunk_size = batch.len().div_ceil(workers);
                    let mut results: Vec<Result<Vec<(usize, MailDiff)>, Error>> =
                        Vec::with_capacity(workers);
                    std::thread::scope(|scope| {
                        let mut handles = Vec::with_capacity(workers);
                        for chunk in batch.chunks(chunk_size) {
                            handles.push(scope.spawn(move || {
                                let mut out = Vec::with_capacity(chunk.len());
                                for &idx in chunk {
                                    let (_, _, parent_tree, commit_tree) = pairs_ref[idx];
                                    out.push((
                                        idx,
                                        self.mail_diff(
                                            Some(parent_tree),
                                            commit_tree,
                                            settings,
                                            renames,
                                        )?,
                                    ));
                                }
                                Ok::<_, Error>(out)
                            }));
                        }
                        for handle in handles {
                            results.push(handle.join().unwrap_or_else(|_| {
                                Err(Error::Injected("format-patch worker panicked"))
                            }));
                        }
                    });
                    for chunk in results {
                        for (idx, diff) in chunk? {
                            rendered_bytes = rendered_bytes.saturating_add(diff.1.len());
                            if rendered_bytes > PATCH_LIMIT {
                                return Err(Error::UnsupportedCapability(
                                    "format-patch series byte limit",
                                ));
                            }
                            diffs[idx] = Some(diff);
                        }
                    }
                }
            } else {
                for idx in fallback_indices {
                    let (_, _, parent_tree, commit_tree) = pairs[idx];
                    let diff = self.mail_diff(Some(parent_tree), commit_tree, settings, renames)?;
                    rendered_bytes = rendered_bytes.saturating_add(diff.1.len());
                    if rendered_bytes > PATCH_LIMIT {
                        return Err(Error::UnsupportedCapability(
                            "format-patch series byte limit",
                        ));
                    }
                    diffs[idx] = Some(diff);
                }
            }
        }

        let mut patches = Vec::with_capacity(pairs.len());
        for ((id, commit, _, _), diff) in pairs.into_iter().zip(diffs) {
            let (stats, patch) = diff.ok_or(Error::Injected("missing format-patch diff"))?;
            patches.push(MailPatch {
                id,
                commit,
                stats,
                patch,
            });
        }
        Ok(patches)
    }
}

impl Repository {
    /// The combined diffstat and patch from `base` to `tip`, for a cover letter.
    pub fn series_diff(
        &self,
        base: Option<ObjectId>,
        tip: ObjectId,
    ) -> Result<(Vec<FileStat>, Vec<u8>), Error> {
        self.series_diff_with_settings(base, tip, None)
    }

    pub fn series_diff_with_settings(
        &self,
        base: Option<ObjectId>,
        tip: ObjectId,
        settings: Option<&[crate::store::config_stack::Setting]>,
    ) -> Result<(Vec<FileStat>, Vec<u8>), Error> {
        self.series_diff_with_renames(base, tip, settings, None)
    }

    pub fn series_diff_with_renames(
        &self,
        base: Option<ObjectId>,
        tip: ObjectId,
        settings: Option<&[crate::store::config_stack::Setting]>,
        rename_override: Option<Option<u8>>,
    ) -> Result<(Vec<FileStat>, Vec<u8>), Error> {
        let renames = match rename_override {
            Some(value) => value,
            None => self.mail_renames(settings)?,
        };
        self.mail_diff(base, tip, settings, renames)
    }

    fn mail_renames(
        &self,
        settings: Option<&[crate::store::config_stack::Setting]>,
    ) -> Result<Option<u8>, Error> {
        let enabled = if let Some(entry) = settings
            .unwrap_or_default()
            .iter()
            .rev()
            .map(|s| &s.entry)
            .find(|e| {
                e.section.as_ref() == b"diff" && e.subsection.is_none() && e.name == b"renames"
            }) {
            entry
                .value
                .as_deref()
                .is_some_and(|v| v.eq_ignore_ascii_case(b"copies"))
                || entry.boolean()?
        } else {
            self.config_value("diff.renames")
                .is_some_and(|v| v.eq_ignore_ascii_case(b"copies"))
                || self.config_bool("diff.renames")?.unwrap_or(true)
        };
        Ok(enabled.then_some(50))
    }

    fn mail_diff(
        &self,
        base: Option<ObjectId>,
        tip: ObjectId,
        settings: Option<&[crate::store::config_stack::Setting]>,
        renames: Option<u8>,
    ) -> Result<(Vec<FileStat>, Vec<u8>), Error> {
        // A single tree-pair walk prunes equal subtrees and shares blob reads
        // and line alignment between the diffstat and the mail body.
        let before = base.unwrap_or_else(|| ObjectId::empty_tree(self.object_hash()));
        let (_, diff) = self.diff_with_content(
            crate::DiffSource::TreesById(before, tip),
            &[],
            HistoryDiff::StatPatch,
            renames,
            crate::diff_options::ContentDiff {
                config_settings: settings,
                binary: true,
                ..Default::default()
            },
        )?;
        Ok((diff.stats, diff.patch))
    }

    /// Resolve `--base` for a full patch selection (linear or non-linear).
    /// Validates that `base` is not in the series and is an ancestor of every
    /// selected commit, then returns `base` and the stable patch IDs of all
    /// non-merge prerequisite commits reachable from the series parents above
    /// `base` (excluding the series itself), newest first.
    pub fn series_base_for_patches(
        &self,
        base: &BStr,
        patches: &[MailPatch],
    ) -> Result<(ObjectId, Vec<ObjectId>), Error> {
        const MAX_BASE_DISTANCE: usize = 10_000;
        let base = self.resolve(base)?;
        let base: ObjectId = self
            .inner
            .object_database()?
            .peel(base.oid(), crate::store::ObjectKind::Commit)?
            .0
            .into();
        let patch_set: std::collections::HashSet<ObjectId> = patches.iter().map(|p| p.id).collect();
        if patch_set.contains(&base) {
            return Err(Error::UnsupportedCapability(
                "base commit shouldn't be in revision list",
            ));
        }
        let hash = self.object_hash();
        let parsed_parents: Vec<Vec<ObjectId>> = patches
            .iter()
            .map(|patch| Ok::<_, Error>(Commit::parse(&patch.commit, hash)?.parents))
            .collect::<Result<_, _>>()?;
        let base_hex = base.to_string();
        for (patch, parents) in patches.iter().zip(&parsed_parents) {
            if !parents.iter().any(|p| patch_set.contains(p)) {
                let commit_hex = patch.id.to_string();
                if !self.is_ancestor(
                    base_hex.as_bytes().as_bstr(),
                    commit_hex.as_bytes().as_bstr(),
                    crate::GraphLimits::default(),
                )? {
                    return Err(Error::UnsupportedCapability(
                        "base commit should be the ancestor of revision list",
                    ));
                }
            }
        }
        let mut ext_parents = Vec::new();
        let mut seen_ext = std::collections::HashSet::new();
        for parents in parsed_parents.iter().rev() {
            for &p in parents {
                if !patch_set.contains(&p) && p != base && seen_ext.insert(p) {
                    ext_parents.push(p);
                }
            }
        }
        if ext_parents.is_empty() {
            return Ok((base, Vec::new()));
        }
        let excluded = format!("^{base_hex}");
        let mut rev_strings: Vec<String> = ext_parents.iter().map(ToString::to_string).collect();
        rev_strings.push(excluded);
        let rev_refs: Vec<&BStr> = rev_strings.iter().map(|s| s.as_bytes().as_bstr()).collect();
        let listed = self.rev_list(
            &rev_refs,
            &crate::rev_list::RevListOptions {
                no_merges: true,
                reverse: true,
                order: crate::rev_list::Order::Topo,
                max_count: Some(MAX_BASE_DISTANCE + 1),
                ..crate::rev_list::RevListOptions::default()
            },
            crate::GraphLimits::default(),
        )?;
        if listed.commits.len() > MAX_BASE_DISTANCE {
            return Err(Error::UnsupportedCapability("format-patch base distance"));
        }
        let common = self.common_anchor()?;
        let mut reader = ObjectReader::new(self)?;
        let mut ids = Vec::with_capacity(listed.commits.len());
        for row in &listed.commits {
            if patch_set.contains(&row.id) {
                continue;
            }
            let object = reader.by_id(row.id)?;
            let commit = Commit::parse(&object.data, self.object_hash())?;
            let next = commit.parents.first().copied();
            let patch = self
                .compare_trees(&common, next, row.id, &[], HistoryDiff::Patch)?
                .patch;
            let mut found = None;
            crate::patch_id::read(
                patch.as_slice(),
                self.object_hash(),
                crate::patch_id::Mode::Stable,
                |patch_id| {
                    found = Some(patch_id.patch);
                    Ok(())
                },
            )?;
            if let Some(found) = found {
                ids.push(found);
            }
        }
        Ok((base, ids))
    }

    /// Resolve `--base` for a series whose first patch has parent `parent`.
    /// Returns the base and the stable patch IDs of the commits between the
    /// base and that parent, newest first.
    pub fn series_base(
        &self,
        base: &BStr,
        parent: Option<ObjectId>,
    ) -> Result<(ObjectId, Vec<ObjectId>), Error> {
        const MAX_BASE_DISTANCE: usize = 10_000;
        let base = self.resolve(base)?;
        let base: ObjectId = self
            .inner
            .object_database()?
            .peel(base.oid(), crate::store::ObjectKind::Commit)?
            .0
            .into();
        if parent == Some(base) {
            return Ok((base, Vec::new()));
        }
        let Some(parent_id) = parent else {
            return Err(Error::UnsupportedCapability(
                "base commit should be the ancestor of revision list",
            ));
        };
        let base_hex = base.to_string();
        let parent_hex = parent_id.to_string();
        if !self.is_ancestor(
            base_hex.as_bytes().as_bstr(),
            parent_hex.as_bytes().as_bstr(),
            crate::GraphLimits::default(),
        )? {
            return Err(Error::UnsupportedCapability(
                "base commit should be the ancestor of revision list",
            ));
        }
        let excluded = format!("^{base_hex}");
        let listed = self.rev_list(
            &[
                parent_hex.as_bytes().as_bstr(),
                excluded.as_bytes().as_bstr(),
            ],
            &crate::rev_list::RevListOptions {
                no_merges: true,
                max_count: Some(MAX_BASE_DISTANCE + 1),
                ..crate::rev_list::RevListOptions::default()
            },
            crate::GraphLimits::default(),
        )?;
        if listed.commits.len() > MAX_BASE_DISTANCE {
            return Err(Error::UnsupportedCapability("format-patch base distance"));
        }
        let common = self.common_anchor()?;
        let mut reader = ObjectReader::new(self)?;
        let mut ids = Vec::with_capacity(listed.commits.len());
        for row in &listed.commits {
            let object = reader.by_id(row.id)?;
            let commit = Commit::parse(&object.data, self.object_hash())?;
            let next = commit.parents.first().copied();
            let patch = self
                .compare_trees(&common, next, row.id, &[], HistoryDiff::Patch)?
                .patch;
            let mut found = None;
            crate::patch_id::read(
                patch.as_slice(),
                self.object_hash(),
                crate::patch_id::Mode::Stable,
                |patch_id| {
                    found = Some(patch_id.patch);
                    Ok(())
                },
            )?;
            if let Some(found) = found {
                ids.push(found);
            }
        }
        Ok((base, ids))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    #[test]
    fn unified_hunk_start_count_and_line_kinds_form_a_consistent_matrix() {
        for old_start in [0, 1] {
            for new_start in [0, 1] {
                for old_count in [0, 1, 2] {
                    for new_count in [0, 1, 2] {
                        // Each complete prefix can end a hunk. Later text is
                        // outside the hunk once both declared ranges are full.
                        for (body, complete_prefixes) in [
                            ("-old\n+new\n", &[(1, 0), (1, 1)][..]),
                            ("+new\n", &[(0, 1)]),
                            ("-old\n", &[(1, 0)]),
                            (" context\n-old\n+new\n", &[(1, 1), (2, 1), (2, 2)]),
                            ("-old\n+new", &[(1, 0)]),
                        ] {
                            let patch = format!(
                                "--- a/file\n+++ b/file\n@@ -{old_start},{old_count} +{new_start},{new_count} @@\n{body}"
                            );
                            let accepted = (old_start != 0 || old_count == 0)
                                && (new_start != 0 || new_count == 0)
                                && complete_prefixes.contains(&(old_count, new_count));
                            assert_eq!(
                                parse(patch.as_bytes(), 1, false).is_ok(),
                                accepted,
                                "{patch:?}"
                            );
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn context_match_agrees_with_nearest_slice_search() -> Result<(), Error> {
        let line = |letter| {
            if letter == 0 {
                b"a\n".as_slice()
            } else {
                b"b\n".as_slice()
            }
        };
        for source_bits in 0..64 {
            let source: Vec<_> = (0..6).map(|i| line((source_bits >> i) & 1)).collect();
            for width in 1..=4 {
                for pattern_bits in 0..(1 << width) {
                    let pattern: Vec<_> =
                        (0..width).map(|i| line((pattern_bits >> i) & 1)).collect();
                    for cursor in 0..source.len() {
                        for expected in 0..=source.len() {
                            let winner = (cursor..=source.len() - width)
                                .filter(|&start| source[start..].starts_with(&pattern))
                                .min_by_key(|&start| (start.abs_diff(expected), start < expected));
                            let mut budget = 1024;
                            assert_eq!(
                                find_context(&source, &pattern, cursor, expected, &mut budget)?,
                                winner,
                                "{source:?}/{pattern:?}/{cursor}/{expected}"
                            );
                        }
                    }
                }
            }
        }
        Ok(())
    }

    #[test]
    fn relocated_repeated_context_has_subquadratic_search_work() -> Result<(), Error> {
        let mut previous = None;
        for count in [10, 100, 1_000] {
            let context = b"identical repeated context for a relocated hunk\n";
            let mut patch = b"--- a/file\n+++ b/file\n".to_vec();
            let span = count + 1;
            writeln!(patch, "@@ -1,{span} +1,{span} @@")?;
            for _ in 0..count {
                patch.push(b' ');
                patch.extend_from_slice(context);
            }
            patch.extend_from_slice(b"-target\n+replacement\n");

            let mut before = context.repeat(2 * count);
            before.extend_from_slice(b"target\n");
            let mut expected = context.repeat(2 * count);
            expected.extend_from_slice(b"replacement\n");
            let (edited, work) = parse(&patch, 1, false)?[0].edit_with_work(&before, b"file")?;
            assert_eq!(edited, expected);
            eprintln!("{count} repeated context lines: {work} charged bytes");
            if let Some(previous) = previous {
                assert!(
                    work <= previous * 25,
                    "{count}: {previous} -> {work} charged bytes"
                );
            }
            previous = Some(work);
        }
        Ok(())
    }

    #[test]
    fn generated_hunks_round_trip_against_a_sequence_edit_model() -> Result<(), Error> {
        // A sequence model replaces independent line slices. The production
        // parser only receives serialized diff records and source bytes.
        for seed in 0..256u32 {
            let mut random = seed;
            let mut draw = || {
                random = random.wrapping_mul(1664525).wrapping_add(1013904223);
                (random >> 16) as usize
            };
            let base: Vec<_> = (0..24).map(|n| format!("line {n}\n")).collect();
            let mut expected = Vec::new();
            let mut patch = b"--- a/file\n+++ b/file\n".to_vec();
            let mut shift = 0isize;
            for (group, chunk) in base.chunks(6).enumerate() {
                let start = group * 6;
                let remove = 1 + draw() % 2;
                let insert = draw() % 4;
                let change = 1 + draw() % 2;
                let next = start.saturating_add_signed(shift);
                writeln!(
                    patch,
                    "@@ -{},6 +{},{} @@",
                    start + 1,
                    next + 1,
                    6 - remove + insert
                )?;
                for line in &chunk[..change] {
                    write!(patch, " {line}")?;
                    expected.extend_from_slice(line.as_bytes());
                }
                for line in &chunk[change..change + remove] {
                    write!(patch, "-{line}")?;
                }
                for n in 0..insert {
                    let line = format!("insert {seed}/{group}/{n}\n");
                    write!(patch, "+{line}")?;
                    expected.extend_from_slice(line.as_bytes());
                }
                for line in &chunk[change + remove..] {
                    write!(patch, " {line}")?;
                    expected.extend_from_slice(line.as_bytes());
                }
                shift += insert as isize - remove as isize;
            }
            let old = base.concat();
            let forward = parse(&patch, 1, false)?;
            assert_eq!(
                forward[0].edit(old.as_bytes(), b"file")?,
                expected,
                "seed {seed}"
            );
            let reverse = parse(&patch, 1, true)?;
            assert_eq!(
                reverse[0].edit(&expected, b"file")?,
                old.as_bytes(),
                "seed {seed}"
            );

            let wrong = old.replacen("line 0\n", "different context\n", 1);
            assert!(
                forward[0].edit(wrong.as_bytes(), b"file").is_err(),
                "seed {seed}"
            );
        }
        Ok(())
    }

    #[test]
    fn rename_path_p0_preserves_paths_without_synthetic_prefix() -> Result<(), Error> {
        let patch = b"diff --git dir/old.txt dir/new.txt\n\
similarity index 100%\n\
rename from dir/old.txt\n\
rename to dir/new.txt\n";
        let parsed = parse(patch, 0, false)?;
        assert_eq!(parsed.len(), 1);
        assert_eq!(parsed[0].old.as_deref(), Some(b"dir/old.txt".as_slice()));
        assert_eq!(parsed[0].new.as_deref(), Some(b"dir/new.txt".as_slice()));

        let reversed = parse(patch, 0, true)?;
        assert_eq!(reversed[0].old.as_deref(), Some(b"dir/new.txt".as_slice()));
        assert_eq!(reversed[0].new.as_deref(), Some(b"dir/old.txt".as_slice()));
        Ok(())
    }

    #[test]
    fn reverse_patch_reorders_deletions_before_insertions_and_updates_headers() -> Result<(), Error>
    {
        let patch = concat!(
            "diff --git a/f.txt b/f.txt\n",
            "--- a/f.txt\n",
            "+++ b/f.txt\n",
            "@@ -1,4 +1,5 @@\n",
            " keep1\n",
            "-old1\n",
            "-old2\n",
            "+new1\n",
            "+new2\n",
            "+new3\n",
            " keep2\n",
        )
        .as_bytes();
        let reversed = parse(patch, 1, true)?;
        assert_eq!(reversed.len(), 1);
        let hunk = &reversed[0].hunks[0];
        assert_eq!(hunk.header, b"@@ -1,5 +1,4 @@\n");
        let kinds: Vec<u8> = hunk.body.lines().map(|line| line.kind).collect();
        assert_eq!(kinds, vec![b' ', b'-', b'-', b'-', b'+', b'+', b' ']);
        let edited = reversed[0].edit(b"keep1\nnew1\nnew2\nnew3\nkeep2\n", b"f.txt")?;
        assert_eq!(edited, b"keep1\nold1\nold2\nkeep2\n");
        Ok(())
    }

    #[test]
    fn inaccurate_eof_handles_multi_hunk_lf_and_missing_final_newline() -> Result<(), Error> {
        let patch = concat!(
            "diff --git a/f.txt b/f.txt\n",
            "--- a/f.txt\n",
            "+++ b/f.txt\n",
            "@@ -1,3 +1,3 @@\n",
            " a\n",
            "-b\n",
            "+B\n",
            " c\n",
            "@@ -7,3 +7,3 @@\n",
            " g\n",
            "-h\n",
            "+H\n",
            " i\n",
        )
        .as_bytes();
        let options = ParseOptions {
            inaccurate_eof: true,
            ..ParseOptions::default()
        };
        let parsed = parse_with(patch, 1, false, options)?;
        let lf_source = b"a\nb\nc\nd\ne\nf\ng\nh\ni\n";
        let lf_out = parsed[0].edit(lf_source, b"f.txt")?;
        assert_eq!(lf_out, b"a\nB\nc\nd\ne\nf\ng\nH\ni\n");

        let no_eof_source = b"a\nb\nc\nd\ne\nf\ng\nh\ni";
        let no_eof_out = parsed[0].edit(no_eof_source, b"f.txt")?;
        assert_eq!(no_eof_out, b"a\nB\nc\nd\ne\nf\ng\nH\ni");
        Ok(())
    }

    #[test]
    fn mail_info_unescapes_quoted_author_and_in_body_from() -> Result<(), Error> {
        let top = b"From: \"Jane \\\"J\\\" \\\\ Doe\" <jane@example.com>\n\
Date: Mon, 1 Jan 2024 00:00:00 +0000\n\
Subject: [PATCH] test\n\
\n\
body\n\
---\n\
diff --git a/a b/a\n\
--- a/a\n\
+++ b/a\n\
@@ -1 +1 @@\n\
-old\n\
+new\n";
        let info = mail_info(top, false)?;
        assert_eq!(info.author.name, b"Jane \"J\" \\ Doe");
        assert_eq!(info.author.email, b"jane@example.com");

        let in_body = b"From: Sender <sender@example.com>\n\
Date: Mon, 1 Jan 2024 00:00:00 +0000\n\
Subject: [PATCH] override\n\
\n\
From: \"Ali \\\"A\\\" \\\\ B\" <ali@example.com>\n\
\n\
real body\n\
---\n\
diff --git a/a b/a\n\
--- a/a\n\
+++ b/a\n\
@@ -1 +1 @@\n\
-old\n\
+new\n";
        let info = mail_info(in_body, false)?;
        assert_eq!(info.author.name, b"Ali \"A\" \\ B");
        assert_eq!(info.author.email, b"ali@example.com");
        Ok(())
    }

    #[test]
    fn scaling_multi_hunk_forward_and_reverse_edit_stays_linear() -> Result<(), Error> {
        let mut previous = None;
        for hunks in [32usize, 64, 128] {
            let mut source = Vec::new();
            let mut expected = Vec::new();
            let mut patch = b"diff --git a/f.txt b/f.txt\n--- a/f.txt\n+++ b/f.txt\n".to_vec();
            for h in 0..hunks {
                let start = h * 4 + 1;
                writeln!(patch, "@@ -{start},4 +{start},4 @@")?;
                let c0 = format!("ctx-{h}-0\n");
                let old = format!("old-{h}\n");
                let new = format!("new-{h}\n");
                let c1 = format!("ctx-{h}-1\n");
                let c2 = format!("ctx-{h}-2\n");
                source.extend_from_slice(c0.as_bytes());
                source.extend_from_slice(old.as_bytes());
                source.extend_from_slice(c1.as_bytes());
                source.extend_from_slice(c2.as_bytes());
                expected.extend_from_slice(c0.as_bytes());
                expected.extend_from_slice(new.as_bytes());
                expected.extend_from_slice(c1.as_bytes());
                expected.extend_from_slice(c2.as_bytes());
                write!(patch, " {c0}-{old}+{new} {c1} {c2}")?;
            }
            let forward = parse(&patch, 1, false)?;
            let (out, work_fwd) = forward[0].edit_with_work(&source, b"f.txt")?;
            assert_eq!(out, expected);
            let reverse = parse(&patch, 1, true)?;
            let (back, work_rev) = reverse[0].edit_with_work(&expected, b"f.txt")?;
            assert_eq!(back, source);
            let total = work_fwd + work_rev;
            if let Some(prev) = previous {
                // Doubling hunk count must scale roughly linearly (<= 3x).
                assert!(
                    total <= prev * 3,
                    "hunks={hunks}: prev={prev}, total={total}"
                );
            }
            previous = Some(total);
        }
        Ok(())
    }
}
