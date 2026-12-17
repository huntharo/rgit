//! Unified diff parsing and byte-oriented application, independent of the filesystem.

use bstr::ByteSlice;

use crate::{
    BStr, Error, ObjectId, Repository,
    inspection::{store_corrupt, validate_path},
    log_show::{Commit, FileStat, HistoryDiff},
    plumbing::{ObjectReader, quoted_path, split_once},
};

pub(crate) mod binary;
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

pub(crate) fn mismatch(path: &[u8]) -> Error {
    Error::Other(Box::new(PatchMismatch(path.to_vec())))
}

pub use mail::{HeaderKind, MailInfo, encode_header, mail_header, mail_info, split_mailbox};
pub(crate) use select::select;

const PATCH_LIMIT: usize = 128 * 1024 * 1024;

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
    packed: Option<stream::PackedLines>,
    hunks: Vec<Hunk>,
    binary: Option<binary::BinaryPatch>,
}

#[derive(Clone, Debug)]
struct Hunk {
    header: Vec<u8>,
    number: usize,
    old: usize,
    new: usize,
    lines: Vec<Line>,
}

#[derive(Clone, Debug)]
struct Line {
    kind: u8,
    content: Vec<u8>,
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

    pub fn stat(&self) -> PatchStat<'_> {
        let mut stat = PatchStat {
            old: self.old.as_deref(),
            new: self.new.as_deref(),
            added: 0,
            removed: 0,
            binary: self.binary.is_some(),
        };
        if let Some((added, removed)) = self.packed_counts() {
            stat.added = added;
            stat.removed = removed;
            return stat;
        }
        for line in self.hunks.iter().flat_map(|hunk| &hunk.lines) {
            stat.added += usize::from(line.kind == b'+');
            stat.removed += usize::from(line.kind == b'-');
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
            None => self.edit(data, path),
        }
    }

    fn edit_with_work(&self, data: &[u8], path: &[u8]) -> Result<(Vec<u8>, usize), Error> {
        self.edit_text(data, path, None)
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
        Ok(self.edit_text(data, path, Some(rejected))?.0)
    }

    fn edit_text(
        &self,
        data: &[u8],
        path: &[u8],
        mut rejected: Option<&mut Vec<u8>>,
    ) -> Result<(Vec<u8>, usize), Error> {
        if self.packed.is_some() {
            let mut expanded = self.clone();
            expanded.unpack_lines()?;
            return expanded.edit_text(data, path, rejected);
        }
        if self.hunks.is_empty() {
            return Ok((data.to_vec(), 0));
        }
        if data.contains(&0) {
            return Err(Error::UnsupportedCapability("patching binary content"));
        }
        let source: Vec<&[u8]> = data.split_inclusive(|&byte| byte == b'\n').collect();
        let mut output = Vec::new();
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
        for hunk in &self.hunks {
            let old: Vec<_> = hunk
                .lines
                .iter()
                .filter(|line| line.kind != b'+')
                .map(|line| line.content.as_slice())
                .collect();
            let expected = hunk.old.saturating_add_signed(offset);
            let normalized_old = keys.as_ref().map(|_| normalize(&old));
            let pattern = normalized_old
                .as_ref()
                .map(|lines| lines.iter().map(Vec::as_slice).collect::<Vec<_>>());
            let haystack = keys.as_deref().unwrap_or(&source);
            let needle = pattern.as_deref().unwrap_or(&old);
            // No trailing context means the preimage must end at EOF.
            let end = self.options.anchor && hunk.lines.last().is_some_and(|l| l.kind != b' ');
            let start = self.options.anchor && hunk.old == 0 && cursor == 0 && !old.is_empty();
            let first = if end {
                cursor.max(source.len().saturating_sub(old.len()))
            } else {
                cursor
            };
            let position = find_context(haystack, needle, first, expected, &mut budget)?
                .filter(|&p| !start || p == 0);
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
                    for line in &hunk.lines {
                        output.push(line.kind);
                        output.extend_from_slice(&line.content);
                        if !line.content.ends_with(b"\n") {
                            output.extend_from_slice(b"\n\\ No newline at end of file\n");
                        }
                    }
                    continue;
                }
                return Err(mismatch(path));
            };
            for line in &source[cursor..position] {
                output.extend_from_slice(line);
            }
            // Git keeps an exact preimage unchanged. When matching required
            // whitespace repair, emit the corrected context from the match.
            let corrected = self.fix_eol.is_some() && source[position..position + old.len()] != old;
            let mut index = position;
            for line in &hunk.lines {
                match line.kind {
                    b'+' => output.extend_from_slice(&line.content),
                    b' ' if corrected => output.extend_from_slice(haystack[index]),
                    b' ' => output.extend_from_slice(source[index]),
                    _ => {}
                }
                index += usize::from(line.kind != b'+');
            }
            offset = position as isize - hunk.old as isize;
            cursor = position + old.len();
        }
        for line in &source[cursor..] {
            output.extend_from_slice(line);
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
            for line in &mut hunk.lines {
                line.kind = match line.kind {
                    b'+' => b'-',
                    b'-' => b'+',
                    _ => b' ',
                };
            }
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
    if input.len() > PATCH_LIMIT || input.contains(&0) {
        return Err(Error::UnsupportedCapability("binary or oversized patch"));
    }
    let mut lines = input.split_inclusive(|&byte| byte == b'\n').peekable();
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
        let mut old = None;
        let mut new = None;
        let mut old_mode = None;
        let mut new_mode = None;
        let mut lifecycle = (false, false);
        let mut rename = (None, None);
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
                } else if let Some(raw) = line.strip_prefix(b"rename from ") {
                    rename.0 = Some(rename_path(raw, b"a/", strip)?);
                } else if let Some(raw) = line.strip_prefix(b"rename to ") {
                    rename.1 = Some(rename_path(raw, b"b/", strip)?);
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
                    let forward = binary::parse_hunk(&mut lines)?.ok_or_else(invalid)?;
                    let reverse = binary::parse_hunk(&mut lines)?;
                    binary = Some(binary::BinaryPatch {
                        old: left,
                        new: right,
                        forward: Some(forward),
                        reverse,
                    });
                    break;
                } else if line.starts_with(b"Binary files ") || line.starts_with(b"copy ") {
                    return Err(Error::UnsupportedCapability(
                        "binary notices and copy patches",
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
        if old.is_none() && new.is_none() {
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
            let header = lines.next().ok_or_else(invalid)?;
            let (mut hunk, mut old_count, mut new_count) = hunk_header(header)?;
            let offset = header.as_ptr() as usize - input.as_ptr() as usize;
            line_number += input[counted..offset]
                .iter()
                .filter(|&&b| b == b'\n')
                .count();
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
                let no_newline = lines
                    .next_if(|line| *line == b"\\ No newline at end of file\n")
                    .is_some();
                if no_newline && ((kind != b'+' && before != 0) || (kind != b'-' && after != 0)) {
                    return Err(invalid());
                }
                hunk.lines.push(Line {
                    kind,
                    content: data[..data.len() - usize::from(no_newline)].to_vec(),
                });
            }
            if options.inaccurate_eof {
                let mut strip = [false; 2];
                for line in hunk.lines.iter_mut().rev() {
                    let side = usize::from(line.kind == b'+');
                    if !strip[side] && line.content.ends_with(b"\n") {
                        line.content.pop();
                    }
                    strip[side] = true;
                    if line.kind == b' ' {
                        break;
                    }
                    if strip == [true, true] {
                        break;
                    }
                }
            }
            hunks.push(hunk);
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
            packed: None,
            fix_eol: None,
            similarity,
            hunks,
            binary,
        };
        if reverse {
            patch.reverse();
        }
        patches.push(patch);
    }
    if patches.is_empty() && !options.allow_empty {
        return Err(invalid());
    }
    if reverse {
        patches.reverse();
    }
    Ok(patches)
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
    if !end.starts_with(b"@@") {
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
            lines: Vec::new(),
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
        let common = self.common_anchor()?;
        let mut reader = ObjectReader::new(self)?;
        let revision: Option<&[u8]> = revision.map(AsRef::as_ref);
        let range = revision.and_then(|rev| {
            rev.find(b"..")
                .map(|index| (&rev[..index], &rev[index + 2..]))
        });
        let resolve = |rev: &[u8]| -> Result<ObjectId, Error> {
            let rev = if rev.is_empty() { b"HEAD" } else { rev };
            let id = self.resolve(rev.as_bstr())?;
            Ok(self
                .inner
                .object_database()?
                .peel(id.oid(), crate::store::ObjectKind::Commit)?
                .0
                .into())
        };
        let (mut tip, base) = match range {
            Some((base, tip)) => (resolve(tip)?, Some(resolve(base)?)),
            None if count.is_some() => (resolve(revision.unwrap_or(b"HEAD"))?, None),
            None => (
                resolve(b"HEAD")?,
                Some(resolve(revision.unwrap_or(b"HEAD^"))?),
            ),
        };
        let limit = count.unwrap_or(10_000).min(10_000);
        let mut patches = Vec::new();
        let mut bytes = 0usize;
        while Some(tip) != base && patches.len() < limit {
            let object = reader.by_id(tip)?;
            if object.kind != crate::ObjectKind::Commit {
                return Err(Error::UnexpectedKind {
                    expected: crate::ObjectKind::Commit,
                    actual: object.kind,
                });
            }
            let commit = Commit::parse(&object.data, self.object_hash())?;
            if commit.parents.len() > 1 {
                return Err(Error::UnsupportedCapability(
                    "format-patch requires linear history",
                ));
            }
            let parent = commit.parents.first().copied();
            let stats = self
                .compare_trees(&common, parent, tip, &[], HistoryDiff::Stat)?
                .stats;
            if stats.iter().any(|stat| stat.binary_sizes.is_some()) {
                return Err(Error::UnsupportedCapability("format-patch binary changes"));
            }
            let patch = self
                .compare_trees(&common, parent, tip, &[], HistoryDiff::Patch)?
                .patch;
            if patch.is_empty() {
                return Err(Error::UnsupportedCapability("format-patch empty commit"));
            }
            bytes = bytes
                .saturating_add(object.data.len())
                .saturating_add(patch.len());
            if bytes > PATCH_LIMIT {
                return Err(Error::UnsupportedCapability(
                    "format-patch series byte limit",
                ));
            }
            patches.push(MailPatch {
                id: tip,
                commit: object.data,
                stats,
                patch,
            });
            if let Some(parent) = parent {
                tip = parent;
            } else if base.is_some() {
                return Err(Error::UnsupportedCapability(
                    "format-patch base is not an ancestor",
                ));
            } else {
                break;
            }
        }
        if count.is_none() && patches.len() == limit && Some(tip) != base {
            return Err(Error::UnsupportedCapability("format-patch commit limit"));
        }
        patches.reverse();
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
        let common = self.common_anchor()?;
        let stats = self
            .compare_trees(&common, base, tip, &[], HistoryDiff::Stat)?
            .stats;
        let patch = self
            .compare_trees(&common, base, tip, &[], HistoryDiff::Patch)?
            .patch;
        Ok((stats, patch))
    }

    /// Resolve `--base` for a series whose first patch has parent `parent`.
    /// Returns the base and the stable patch IDs of the commits between the
    /// base and that parent, newest first.
    pub fn series_base(
        &self,
        base: &BStr,
        parent: Option<ObjectId>,
    ) -> Result<(ObjectId, Vec<ObjectId>), Error> {
        let base = self.resolve(base)?;
        let base: ObjectId = self
            .inner
            .object_database()?
            .peel(base.oid(), crate::store::ObjectKind::Commit)?
            .0
            .into();
        let common = self.common_anchor()?;
        let mut reader = ObjectReader::new(self)?;
        let mut ids = Vec::new();
        let mut current = parent;
        while current != Some(base) {
            let Some(id) = current else {
                return Err(Error::UnsupportedCapability(
                    "base commit should be the ancestor of revision list",
                ));
            };
            if ids.len() >= 10_000 {
                return Err(Error::UnsupportedCapability("format-patch base distance"));
            }
            let object = reader.by_id(id)?;
            let commit = Commit::parse(&object.data, self.object_hash())?;
            if commit.parents.len() > 1 {
                return Err(Error::UnsupportedCapability(
                    "format-patch base requires linear history",
                ));
            }
            let next = commit.parents.first().copied();
            let patch = self
                .compare_trees(&common, next, id, &[], HistoryDiff::Patch)?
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
            current = next;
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
}
