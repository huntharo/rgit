//! A flat, sorted view of `packed-refs`. Names stay in the file's bytes,
//! so listing many references allocates one row table instead of a map node
//! and a name per reference.
use std::{
    cell::{OnceCell, RefCell},
    collections::BTreeMap,
    fs::File,
    ops::Range,
};

use bstr::ByteSlice;

use super::{
    Error, HashKind, Oid, PACKED_REFS_LIMIT, PackedRef, REF_COUNT_LIMIT, REF_LIMIT,
    is_per_worktree, oid_from_hex, validate_name,
};
use crate::{fsx::Anchor, store::pack::file_read_exact_at};

/// The bytes of a line are found again by offset, so a row owns no name.
struct Row {
    name: Range<u32>,
    value: PackedRef,
}

pub(super) struct PackedRefs {
    kind: HashKind,
    store: Store,
}

enum Store {
    /// Every reference, validated and in name order.
    All { bytes: Vec<u8>, rows: Vec<Row> },
    /// The file declares name order. Lookups search it with positional
    /// reads and validate only the lines they return. The open file stays
    /// readable when a writer replaces it.
    Sorted {
        file: RefCell<File>,
        first: usize,
        len: usize,
        /// Cached leading bytes from offset 0 (`head.len() <= len`), reused by
        /// `first_rows`, `get`, and `has_prefix` without issuing a second `pread64`.
        head: Vec<u8>,
        /// Lazily cached final ref name from a 512-byte tail read, allowing
        /// `get` and `has_prefix` probes beyond the last sorted ref to return
        /// absent without binary-searching the whole file.
        tail_last: OnceCell<Option<Vec<u8>>>,
        /// Cached final line-aligned window `(start, bytes)` from the most
        /// recent binary search (`bytes.len() <= 16 KiB`), accelerating
        /// sequential/clustered `get` probes (such as `%(refname:short)`).
        last_window: RefCell<Option<(usize, Vec<u8>)>>,
    },
}

/// Bytes read around each probe of a sorted file. A line needs at most
/// `REF_LIMIT` bytes of name and one object name.
const PROBE: usize = 2 * REF_LIMIT;

/// Whether every byte is common in names and none can break a rule. Other
/// names take the full validator.
fn plain(name: &[u8]) -> bool {
    plain_after_shared(name, 0)
}

// The caller has already established that the shared prefix belonged to
// a plain name. Include the byte across the boundary in the slash check.
pub(super) fn plain_after_shared(name: &[u8], shared: usize) -> bool {
    const PLAIN: [bool; 256] = {
        let mut table = [false; 256];
        let mut byte = 0;
        while byte < 256 {
            table[byte] = (byte as u8).is_ascii_alphanumeric()
                || matches!(byte as u8, b'/' | b'-' | b'_' | b'+' | b'#' | b'=');
            byte += 1;
        }
        table
    };
    let mut ok = name.starts_with(b"refs/") && name.len() <= REF_LIMIT;
    let mut previous = if shared == 0 { b'/' } else { name[shared - 1] };
    for &byte in &name[shared..] {
        ok &= PLAIN[usize::from(byte)] & (byte != b'/' || previous != b'/');
        previous = byte;
    }
    ok && previous != b'/'
}

pub(super) fn check_name(name: &[u8]) -> Result<(), Error> {
    if plain(name) {
        return Ok(());
    }
    validate_name(name)
}

fn line_end(bytes: &[u8], at: usize) -> usize {
    bytes[at..].find_byte(b'\n').map_or(bytes.len(), |n| at + n)
}

/// Digits in the common spelling. Anything else takes the full decoder,
/// which reports it.
fn decode_oid(kind: HashKind, digits: &[u8]) -> Result<Oid, Error> {
    const BAD: u8 = 0xff;
    const VALUE: [u8; 256] = {
        let mut table = [BAD; 256];
        let mut digit = 0;
        while digit < 16 {
            table[b"0123456789abcdef"[digit] as usize] = digit as u8;
            digit += 1;
        }
        table
    };
    let mut bytes = [0; 32];
    let mut seen = 0;
    for (byte, pair) in bytes.iter_mut().zip(digits.as_chunks::<2>().0) {
        let (high, low) = (VALUE[usize::from(pair[0])], VALUE[usize::from(pair[1])]);
        seen |= high | low;
        *byte = high << 4 | (low & 0xf);
    }
    if digits.len() != kind.byte_len() * 2 || seen & 0xf0 != 0 {
        return oid_from_hex(kind, digits);
    }
    Ok(Oid::from_bytes(kind, &bytes[..kind.byte_len()])?)
}

#[cfg(test)]
thread_local! {
    /// Bytes that [`visit`] was given on this thread.
    pub(super) static VISITED: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// Decode every line, passing each reference with the offset of its name.
pub(super) fn visit<'b>(
    bytes: &'b [u8],
    kind: HashKind,
    mut found: impl FnMut(usize, &'b [u8], PackedRef),
) -> Result<(), Error> {
    #[cfg(test)]
    VISITED.set(VISITED.get() + bytes.len());
    let digits = kind.byte_len() * 2;
    let line_at = |at: usize| {
        // No reference line ends inside its object name.
        let probe = (at + digits).min(bytes.len());
        let end = match bytes[at..probe].find_byte(b'\n') {
            Some(short) => at + short,
            None => line_end(bytes, probe),
        };
        let line = &bytes[at..end];
        (line.strip_suffix(b"\r").unwrap_or(line), end + 1)
    };
    let mut count = 0;
    let mut at = 0;
    while at < bytes.len() {
        let (line, next) = line_at(at);
        if line.is_empty() || line.starts_with(b"#") {
            at = next;
            continue;
        }
        if line.starts_with(b"^") {
            return Err(Error::Malformed("packed-refs peeled line"));
        }
        let name = line
            .get(digits..)
            .and_then(|tail| tail.strip_prefix(b" "))
            .ok_or(Error::Malformed("packed reference"))?;
        check_name(name)?;
        if name == b"HEAD" || is_per_worktree(name) {
            return Err(Error::Malformed("packed per-worktree reference"));
        }
        if count == REF_COUNT_LIMIT {
            return Err(Error::Limit("packed reference count"));
        }
        count += 1;
        let mut value = PackedRef {
            oid: decode_oid(kind, &line[..digits])?,
            peeled: None,
        };
        let start = at + digits + 1;
        at = next;
        // A peeled value belongs to the reference directly above it.
        if bytes.get(at) == Some(&b'^') {
            let (line, next) = line_at(at);
            value.peeled = Some(decode_oid(kind, &line[1..])?);
            at = next;
        }
        found(start, name, value);
    }
    Ok(())
}

/// The smallest string above every string that starts with `prefix`.
fn after_prefix(prefix: &[u8]) -> Option<Vec<u8>> {
    let end = prefix.iter().rposition(|&byte| byte != 0xff)?;
    let mut after = prefix[..=end].to_vec();
    after[end] += 1;
    Some(after)
}

impl PackedRefs {
    pub(super) fn empty(kind: HashKind) -> Self {
        Self {
            kind,
            store: Store::All {
                bytes: Vec::new(),
                rows: Vec::new(),
            },
        }
    }

    /// Validate every line.
    pub(super) fn parse(bytes: Vec<u8>, kind: HashKind) -> Result<Self, Error> {
        if bytes.len() > PACKED_REFS_LIMIT {
            return Err(Error::Limit("repository file size"));
        }
        // Cap the initial row hint so a large comment-padded file never
        // reserves hundreds of megabytes before validating a single line.
        let hint = (bytes.len() / (kind.byte_len() * 2 + 32)).min(65_536);
        let mut rows: Vec<Row> = Vec::with_capacity(hint);
        visit(&bytes, kind, |start, name, value| {
            rows.push(Row {
                name: start as u32..(start + name.len()) as u32,
                value,
            });
        })?;
        let name = |row: &Row| &bytes[row.name.start as usize..row.name.end as usize];
        if !rows.is_sorted_by(|a, b| name(a) < name(b)) {
            rows.sort_by(|a, b| name(a).cmp(name(b)));
            if rows.windows(2).any(|pair| name(&pair[0]) == name(&pair[1])) {
                return Err(Error::Malformed("duplicate packed reference"));
            }
        }
        Ok(Self {
            kind,
            store: Store::All { bytes, rows },
        })
    }

    /// Search a file that declares name order without reading all of it.
    #[cfg(test)]
    pub(super) fn open(file: File, len: u64, kind: HashKind) -> Result<Self, Error> {
        Self::open_with_hint(file, len, kind, 256)
    }

    pub(super) fn open_with_hint(
        mut file: File,
        len: u64,
        kind: HashKind,
        head_hint: usize,
    ) -> Result<Self, Error> {
        let len = checked_len(len)?;
        Ok(match sorted_lines(&mut file, len, head_hint)? {
            Some((first, head)) => Self {
                kind,
                store: Store::Sorted {
                    file: RefCell::new(file),
                    first,
                    len,
                    head,
                    tail_last: OnceCell::new(),
                    last_window: RefCell::new(None),
                },
            },
            None => Self::parse(read_range(&mut file, 0..len)?, kind)?,
        })
    }

    /// Open `packed-refs` for searching. A missing file holds no names.
    pub(super) fn open_in(shared: &Anchor, kind: HashKind) -> Result<Self, Error> {
        Ok(Self::open_in_with_meta(shared, kind, 4096)?.0)
    }

    /// Open `packed-refs` and return its `Meta` from the same `open_read` call,
    /// avoiding a redundant preceding `lstat` syscall.
    pub(super) fn open_in_with_meta(
        shared: &Anchor,
        kind: HashKind,
        head_hint: usize,
    ) -> Result<(Self, Option<crate::fsx::Meta>), Error> {
        match shared.open_read(b"packed-refs") {
            Ok((file, meta)) => Ok((
                Self::open_with_hint(file, meta.len, kind, head_hint)?,
                Some(meta),
            )),
            Err(crate::Error::Io(error)) if error.kind() == std::io::ErrorKind::NotFound => {
                Ok((Self::empty(kind), None))
            }
            Err(error) => Err(error.into()),
        }
    }

    /// Read through the last requested record, including a peeled line.
    /// Inspect one byte of the next record before deciding it is complete.
    pub(super) fn first_rows(&self, count: usize) -> Result<Option<Self>, Error> {
        let Store::Sorted {
            file,
            first,
            len,
            head,
            ..
        } = &self.store
        else {
            return Ok(None);
        };
        if head.len() > *first {
            let slice = &head[*first..];
            let mut seen = 0;
            let mut at = 0;
            while at < slice.len() {
                if seen >= count && slice[at] != b'^' {
                    return Self::parse(slice[..at].to_vec(), self.kind).map(Some);
                }
                let end = line_end(slice, at);
                if end == slice.len() && head.len() < *len {
                    break;
                }
                if end != at && !matches!(slice[at], b'^' | b'#' | b'\r') {
                    seen += 1;
                }
                at = end + 1;
            }
            if head.len() == *len {
                return Self::parse(slice.to_vec(), self.kind).map(Some);
            }
        }
        let line_est = self.kind.byte_len() * 2 + 28;
        let mut size = count.saturating_mul(line_est).clamp(4096, 65536);
        let mut bytes = if head.len() > *first {
            head[*first..].to_vec()
        } else {
            Vec::new()
        };
        loop {
            let want = (*len - *first).min(size);
            if bytes.len() < want {
                let more = read_range(
                    &mut file.borrow_mut(),
                    (*first + bytes.len())..(*first + want),
                )?;
                bytes.extend_from_slice(&more);
            }
            let mut seen = 0;
            let mut at = 0;
            while at < bytes.len() {
                if seen >= count && bytes[at] != b'^' {
                    bytes.truncate(at);
                    return Self::parse(bytes, self.kind).map(Some);
                }
                let end = line_end(&bytes, at);
                if end != at && !matches!(bytes[at], b'^' | b'#' | b'\r') {
                    seen += 1;
                }
                at = end + 1;
            }
            if *first + bytes.len() == *len {
                return Self::parse(bytes, self.kind).map(Some);
            }
            size *= 2;
        }
    }

    /// Read at most `count` records starting with `prefix` from a sorted file,
    /// stopping immediately at the `count`-th record or the first record past
    /// `prefix`. Returns `Ok(None)` when the file is already parsed or a probed
    /// line is malformed/unexpected.
    pub(super) fn first_rows_under(
        &self,
        prefix: &[u8],
        count: usize,
    ) -> Result<Option<Self>, Error> {
        if prefix.is_empty() {
            return self.first_rows(count);
        }
        let Store::Sorted {
            file, first, len, ..
        } = &self.store
        else {
            return Ok(None);
        };
        let digits = self.kind.byte_len() * 2;
        let mut file = file.borrow_mut();
        let Some((start, buf, at)) = seek_with_tail(&mut file, digits, *first..*len, prefix)?
        else {
            return Ok(None);
        };
        if start == *len {
            return Ok(Some(Self::empty(self.kind)));
        }
        let line_est = digits + prefix.len() + 24;
        let mut size = count.saturating_mul(line_est).clamp(4096, 65536);
        let mut bytes = buf[at..].to_vec();
        loop {
            let mut seen = 0usize;
            let mut pos = 0usize;
            let mut done = false;
            while pos < bytes.len() {
                let end = line_end(&bytes, pos);
                if end == bytes.len() && start + bytes.len() < *len {
                    break;
                }
                if bytes[pos] == b'^' {
                    pos = end + 1;
                    continue;
                }
                if seen >= count {
                    bytes.truncate(pos);
                    done = true;
                    break;
                }
                let Some((found, _)) = line_name(&bytes, pos, digits) else {
                    return Ok(None);
                };
                if !found.starts_with(prefix) {
                    bytes.truncate(pos);
                    done = true;
                    break;
                }
                seen += 1;
                pos = end + 1;
            }
            if done || start + bytes.len() == *len {
                return Self::parse(bytes, self.kind).map(Some);
            }
            let target_end = (*len).min(start.saturating_add(size.max(bytes.len() * 2)));
            let more = read_range(&mut file, (start + bytes.len())..target_end)?;
            bytes.extend_from_slice(&more);
            size = bytes.len() * 2;
        }
    }

    /// Check whether this already-opened `packed-refs` holds any name starting
    /// with `prefix`, without re-opening the file or re-reading the header.
    /// Returns `Ok(None)` if the sorted header cannot be trusted for this probe.
    pub(super) fn has_prefix(&self, prefix: &[u8]) -> Result<Option<bool>, Error> {
        match &self.store {
            Store::All { .. } => Ok(Some(self.range(prefix).next().is_some())),
            Store::Sorted {
                file,
                first,
                len,
                head,
                tail_last,
                last_window,
            } => {
                if *first >= *len {
                    return Ok(Some(false));
                }
                let digits = self.kind.byte_len() * 2;
                if let Some(found) =
                    head_has_prefix(head, *first, head.len() == *len, digits, prefix)
                {
                    return Ok(Some(found));
                }
                if let Some((win_start, win_bytes)) = last_window.borrow().as_ref()
                    && let Some((first_name, _)) = line_name(win_bytes, 0, digits)
                    && prefix >= first_name
                    && let Some(last_win_name) = last_ref_name_in_slice(win_bytes, true, digits)
                    && prefix <= last_win_name
                    && let Some(found) = head_has_prefix(
                        win_bytes,
                        0,
                        *win_start + win_bytes.len() == *len,
                        digits,
                        prefix,
                    )
                {
                    return Ok(Some(found));
                }
                let mut file = file.borrow_mut();
                // Fast tail bound: if the final ref line in the sorted file is
                // already `< prefix` (e.g., all `refs/heads/*` < `refs/replace/`),
                // a single cached 512-byte tail read proves absence without binary search.
                let last_name = cached_tail_last(tail_last, &mut file, *first, *len, digits)?;
                if let Some(last_name) = last_name
                    && last_name < prefix
                {
                    return Ok(Some(false));
                }
                let Some((start, buf, at)) =
                    seek_with_tail(&mut file, digits, *first..*len, prefix)?
                else {
                    return Ok(None);
                };
                let win_start = start - at;
                if start == *len {
                    if buf.len() <= 16 * 1024 {
                        *last_window.borrow_mut() = Some((win_start, buf));
                    }
                    return Ok(Some(false));
                }
                let slice_tail = &buf[at..];
                let extra;
                let need_more =
                    start + slice_tail.len() < *len && slice_tail.find_byte(b'\n').is_none();
                let line = if need_more {
                    extra = read_range(&mut file, start..(*len).min(start + PROBE))?;
                    extra.as_slice()
                } else {
                    slice_tail
                };
                let found =
                    line_name(line, 0, digits).is_some_and(|(name, _)| name.starts_with(prefix));
                if buf.len() <= 16 * 1024 {
                    *last_window.borrow_mut() = Some((win_start, buf));
                }
                Ok(Some(found))
            }
        }
    }

    /// The complete parse of a sorted file whose search met something
    /// unexpected. It reports the line, or restores the order.
    fn complete(&self) -> Result<Self, Error> {
        match &self.store {
            Store::Sorted { file, len, .. } => {
                Self::parse(read_range(&mut file.borrow_mut(), 0..*len)?, self.kind)
            }
            Store::All { .. } => Err(Error::Malformed("packed reference")),
        }
    }

    /// A view holding at least the names that start with one of `prefixes`,
    /// which are sorted and disjoint. `None` when `self` holds every name.
    pub(super) fn subset(&self, prefixes: &[Vec<u8>]) -> Result<Option<Self>, Error> {
        if matches!(self.store, Store::All { .. }) {
            return Ok(None);
        }
        let mut lines = Vec::new();
        for prefix in prefixes {
            match self.between(prefix, after_prefix(prefix).as_deref())? {
                Some(found) if lines.is_empty() => lines = found,
                Some(found) => {
                    // The last line of the file may lack its newline.
                    if lines.last() != Some(&b'\n') {
                        lines.push(b'\n');
                    }
                    lines.extend_from_slice(&found);
                }
                None => return self.complete().map(Some),
            }
        }
        Self::parse(lines, self.kind).map(Some)
    }

    pub(super) fn get(&self, name: &[u8]) -> Result<Option<PackedRef>, Error> {
        match &self.store {
            Store::All { bytes, rows } => Ok(rows
                .binary_search_by(|row| {
                    bytes[row.name.start as usize..row.name.end as usize].cmp(name)
                })
                .ok()
                .map(|at| rows[at].value)),
            Store::Sorted {
                file,
                first,
                len,
                head,
                tail_last,
                last_window,
            } => {
                if *first >= *len {
                    return Ok(None);
                }
                let digits = self.kind.byte_len() * 2;
                // Zero-syscall fast path over cached leading bytes (`head`):
                // proves absence for any name strictly before a ref already in
                // `head` (e.g. `refs/heads/*` or `refs/remotes/*` before
                // `refs/tags/*`), and resolves early matches directly.
                if let Some(early) = head_get(head, *first, head.len() == *len, self.kind, name)? {
                    return Ok(early);
                }
                // Zero-syscall fast path over the most recent search window:
                // sequential/clustered probes (e.g. `%(refname:short)` across
                // sorted branch names) hit the same 4-8 KiB window.
                if let Some((win_start, win_bytes)) = last_window.borrow().as_ref()
                    && let Some((first_name, _)) = line_name(win_bytes, 0, digits)
                    && name >= first_name
                    && let Some(last_win_name) = last_ref_name_in_slice(win_bytes, true, digits)
                    && name <= last_win_name
                    && let Some(hit) = head_get(
                        win_bytes,
                        0,
                        *win_start + win_bytes.len() == *len,
                        self.kind,
                        name,
                    )?
                {
                    return Ok(hit);
                }
                let mut file = file.borrow_mut();
                // Cached 512-byte tail check: any probe strictly after the last
                // sorted ref (e.g. DWIM `refs/<tag>` > `refs/tags/...`) skips
                // binary search completely.
                if let Some(last_name) =
                    cached_tail_last(tail_last, &mut file, *first, *len, digits)?
                    && last_name < name
                {
                    return Ok(None);
                }
                let Some((start, buf, at)) = seek_with_tail(&mut file, digits, *first..*len, name)?
                else {
                    drop(file);
                    return self.complete()?.get(name);
                };
                let win_start = start - at;
                if start == *len {
                    if buf.len() <= 16 * 1024 {
                        *last_window.borrow_mut() = Some((win_start, buf));
                    }
                    return Ok(None);
                }
                let tail = &buf[at..];
                let extra;
                let slice = if start + tail.len() < *len && tail.len() < PROBE {
                    extra = read_range(&mut file, start..(*len).min(start + PROBE))?;
                    extra.as_slice()
                } else {
                    tail
                };
                drop(file);
                let end = line_end(slice, 0);
                if end == slice.len() && start + end < *len {
                    return self.complete()?.get(name);
                }
                let Some((found, _)) = line_name(slice, 0, digits) else {
                    return self.complete()?.get(name);
                };
                if found != name {
                    if buf.len() <= 16 * 1024 {
                        *last_window.borrow_mut() = Some((win_start, buf));
                    }
                    return Ok(None);
                }
                let mut record_end = (end + 1).min(slice.len());
                if slice.get(record_end) == Some(&b'^') {
                    let peel_end = line_end(slice, record_end);
                    if peel_end == slice.len() && start + peel_end < *len {
                        return self.complete()?.get(name);
                    }
                    record_end = (peel_end + 1).min(slice.len());
                }
                // An extra `^` line (or a record hitting our probe boundary before
                // EOF where a trailing `^` could still appear) must fail like a
                // full parse instead of being silently ignored.
                if (record_end == slice.len() && start + record_end < *len)
                    || slice.get(record_end) == Some(&b'^')
                {
                    return self.complete()?.get(name);
                }
                let mut result = None;
                visit(&slice[..record_end], self.kind, |_, _, value| {
                    result = Some(value);
                })?;
                if buf.len() <= 16 * 1024 {
                    *last_window.borrow_mut() = Some((win_start, buf));
                }
                Ok(result)
            }
        }
    }

    /// References whose names start with `prefix`, in name order, from a
    /// file that was read completely.
    pub(super) fn range(&self, prefix: &[u8]) -> impl Iterator<Item = (&[u8], PackedRef)> {
        let (bytes, rows) = match &self.store {
            Store::All { bytes, rows } => (bytes.as_slice(), rows.as_slice()),
            Store::Sorted { .. } => (&[][..], &[][..]),
        };
        let name = |row: &Row| &bytes[row.name.start as usize..row.name.end as usize];
        let first = rows.partition_point(|row| name(row) < prefix);
        let count = rows[first..].partition_point(|row| name(row).starts_with(prefix));
        rows[first..first + count]
            .iter()
            .map(move |row| (name(row), row.value))
    }

    /// Raw sorted `packed-refs` bytes covering `prefix` when the file is
    /// sorted. Returns `Ok(None)` when the file is unsorted.
    pub(super) fn raw_prefix_bytes(&self, prefix: &[u8]) -> Result<Option<Vec<u8>>, Error> {
        self.between(prefix, after_prefix(prefix).as_deref())
    }

    /// Lines of names from `from` up to, but not including, `to`.
    fn between(&self, from: &[u8], to: Option<&[u8]>) -> Result<Option<Vec<u8>>, Error> {
        let Store::Sorted {
            file,
            first,
            len,
            head,
            tail_last,
            ..
        } = &self.store
        else {
            return Ok(None);
        };
        if *first >= *len {
            return Ok(Some(Vec::new()));
        }
        let digits = self.kind.byte_len() * 2;
        // Fast path over cached leading bytes (`head`): avoids binary-searching
        // early namespaces (`refs/heads/`, `refs/remotes/`, start of `refs/tags/`)
        // and avoids re-reading bytes already in memory.
        if head.len() > *first {
            let slice = &head[*first..];
            if slice.starts_with(b"^") {
                return Ok(None);
            }
            let is_eof = head.len() == *len;
            let mut pos = 0usize;
            let mut start_in_slice: Option<usize> = None;
            let mut unexpected = false;
            while pos < slice.len() {
                let line_stop = line_end(slice, pos);
                if line_stop == slice.len() && !is_eof {
                    break;
                }
                if slice[pos] != b'^' {
                    let Some((found, _)) = line_name(slice, pos, digits) else {
                        unexpected = true;
                        break;
                    };
                    if start_in_slice.is_none() {
                        if found >= from {
                            start_in_slice = Some(pos);
                            if let Some(to) = to
                                && found >= to
                            {
                                return Ok(Some(Vec::new()));
                            }
                        }
                    } else if let Some(to) = to
                        && found >= to
                    {
                        let s = start_in_slice.unwrap_or(0);
                        return Ok(Some(slice[s..pos].to_vec()));
                    }
                }
                pos = (line_stop + 1).min(slice.len());
            }
            if unexpected {
                return Ok(None);
            }
            if let Some(start_rel) = start_in_slice {
                let start = *first + start_rel;
                if is_eof {
                    return Ok(Some(head[start..].to_vec()));
                }
                let file = &mut file.borrow_mut();
                let end = match to {
                    Some(to) => {
                        if cached_tail_last(tail_last, file, *first, *len, digits)?
                            .is_some_and(|last| last < to)
                        {
                            *len
                        } else {
                            let Some(end) = seek(file, digits, start..*len, to)? else {
                                return Ok(None);
                            };
                            end
                        }
                    }
                    None => *len,
                };
                if end <= start {
                    return Ok(Some(Vec::new()));
                }
                if end <= head.len() {
                    return Ok(Some(head[start..end].to_vec()));
                }
                let mut out = Vec::with_capacity(end - start);
                out.extend_from_slice(&head[start..]);
                read_range_append(file, head.len()..end, &mut out)?;
                return Ok(Some(out));
            }
            if is_eof {
                return Ok(Some(Vec::new()));
            }
        }
        let file = &mut file.borrow_mut();
        if cached_tail_last(tail_last, file, *first, *len, digits)?.is_some_and(|last| last < from)
        {
            return Ok(Some(Vec::new()));
        }
        let Some((start, buf, at)) = seek_with_tail(file, digits, *first..*len, from)? else {
            return Ok(None);
        };
        if start == *len {
            return Ok(Some(Vec::new()));
        }
        // If the upper bound `to` already lies inside the final seek window `buf`
        // (or the window reaches EOF), return the slice directly without re-reading disk.
        let window_end = start + (buf.len() - at);
        if let Some(to) = to {
            let mut pos = at;
            while pos < buf.len() {
                let line_stop = line_end(&buf, pos);
                if line_stop == buf.len() && window_end < *len {
                    break;
                }
                if buf[pos] != b'^' {
                    let Some((found, _)) = line_name(&buf, pos, digits) else {
                        return Ok(None);
                    };
                    if found >= to {
                        return Ok(Some(buf[at..pos].to_vec()));
                    }
                }
                pos = (line_stop + 1).min(buf.len());
            }
            if window_end == *len {
                return Ok(Some(buf[at..].to_vec()));
            }
        } else if window_end == *len {
            return Ok(Some(buf[at..].to_vec()));
        }
        let end = match to {
            Some(to) => {
                if cached_tail_last(tail_last, file, *first, *len, digits)?
                    .is_some_and(|last| last < to)
                {
                    Some(*len)
                } else {
                    seek(file, digits, start..*len, to)?
                }
            }
            None => Some(*len),
        };
        match end {
            Some(end) if end <= start => Ok(Some(Vec::new())),
            Some(end) if end <= window_end => Ok(Some(buf[at..at + (end - start)].to_vec())),
            Some(end) => {
                let mut out = Vec::with_capacity(end - start);
                out.extend_from_slice(&buf[at..]);
                read_range_append(file, window_end..end, &mut out)?;
                Ok(Some(out))
            }
            None => Ok(None),
        }
    }

    /// How many names are held in memory.
    pub(super) fn len(&self) -> usize {
        match &self.store {
            Store::All { rows, .. } => rows.len(),
            Store::Sorted { .. } => 0,
        }
    }

    pub(super) fn into_map(self) -> BTreeMap<Vec<u8>, PackedRef> {
        self.range(b"")
            .map(|(name, value)| (name.to_vec(), value))
            .collect()
    }
}

/// Offset within `lines` of the first reference line whose name is not
/// below `name`, or its end. `None` when a probed line is unexpected.
fn seek(
    file: &mut File,
    digits: usize,
    lines: Range<usize>,
    name: &[u8],
) -> Result<Option<usize>, Error> {
    Ok(seek_with_tail(file, digits, lines, name)?.map(|(offset, _, _)| offset))
}

/// Like [`seek`], also returning the final window buffer and slice start so a
/// single-record probe does not re-read the same bytes from disk.
fn seek_with_tail(
    file: &mut File,
    digits: usize,
    lines: Range<usize>,
    name: &[u8],
) -> Result<Option<(usize, Vec<u8>, usize)>, Error> {
    const STEP: usize = 2048;
    let (mut low, mut high) = (lines.start, lines.end);
    // Halve the range on disk using compact 2 KiB probes (falling back to
    // 2 * PROBE only if a line or peeled-tag + ref pair exceeds 2 * STEP),
    // then finish within one small read.
    let complete_ref_line = |buf: &[u8], buf_end: usize, high: usize| -> Option<usize> {
        let mut at = buf.find_byte(b'\n')? + 1;
        if buf.get(at) == Some(&b'^') {
            let peel_end = line_end(buf, at);
            if peel_end == buf.len() {
                return None;
            }
            at = peel_end + 1;
        }
        if at >= buf.len() {
            return None;
        }
        let ref_end = line_end(buf, at);
        if ref_end == buf.len() && buf_end < high {
            return None;
        }
        Some(at)
    };
    while high - low > 4 * STEP {
        let middle = low + (high - low) / 2;
        let small_end = (middle + 2 * STEP).min(high);
        let small = read_range(file, middle..small_end)?;
        let wide_buf;
        let (bytes, at) = if let Some(at) = complete_ref_line(&small, small_end, high) {
            (small.as_slice(), at)
        } else if high - low > 4 * PROBE {
            let wide_end = (middle + 2 * PROBE).min(high);
            wide_buf = read_range(file, middle..wide_end)?;
            let Some(at) = complete_ref_line(&wide_buf, wide_end, high) else {
                return Ok(None);
            };
            (wide_buf.as_slice(), at)
        } else {
            break;
        };
        let Some((found, _)) = line_name(bytes, at, digits) else {
            return Ok(None);
        };
        if found < name {
            low = middle + at;
        } else {
            high = middle + at;
        }
    }
    let bytes = read_range(file, low..high)?;
    if bytes.starts_with(b"^") {
        // A peeled value without a reference.
        return Ok(None);
    }
    let mut at = 0;
    while at < bytes.len() {
        if bytes[at] != b'^' {
            let Some((found, _)) = line_name(&bytes, at, digits) else {
                return Ok(None);
            };
            if found >= name {
                break;
            }
        }
        at = line_end(&bytes, at) + 1;
    }
    let pos = at.min(bytes.len());
    Ok(Some((low + pos, bytes, pos)))
}

/// Lazily read the last 512 bytes of a sorted `packed-refs` file at most once
/// per `PackedRefs` instance and return the final ref name (if a complete ref
/// line fits in that tail window).
fn cached_tail_last<'a>(
    cell: &'a OnceCell<Option<Vec<u8>>>,
    file: &mut File,
    first: usize,
    len: usize,
    digits: usize,
) -> Result<Option<&'a [u8]>, Error> {
    if cell.get().is_none() {
        let tail_start = len.saturating_sub(512).max(first);
        let tail = read_range(file, tail_start..len)?;
        let last = last_ref_name_in_slice(&tail, tail_start == first, digits).map(<[u8]>::to_vec);
        let _ = cell.set(last);
    }
    Ok(cell.get().and_then(Option::as_deref))
}

/// Resolve an exact `get(name)` directly from cached leading bytes (`head`)
/// when `head` either contains the full record for `name`, crosses strictly
/// past `name`, or reaches EOF. Returns `Ok(None)` when binary search is still
/// needed (including if the record or its peel line straddles the `head` end).
fn head_get(
    head: &[u8],
    first: usize,
    is_eof: bool,
    kind: HashKind,
    target: &[u8],
) -> Result<Option<Option<PackedRef>>, Error> {
    if first >= head.len() {
        return Ok(is_eof.then_some(None));
    }
    let slice = &head[first..];
    if slice.starts_with(b"^") {
        return Ok(None);
    }
    let digits = kind.byte_len() * 2;
    let mut at = 0usize;
    while at < slice.len() {
        let end = line_end(slice, at);
        if end == slice.len() && !is_eof {
            return Ok(None);
        }
        if slice[at] != b'^' && slice[at] != b'#' && end > at {
            let Some((found, _)) = line_name(slice, at, digits) else {
                return Ok(None);
            };
            match found.cmp(target) {
                std::cmp::Ordering::Greater => return Ok(Some(None)),
                std::cmp::Ordering::Equal => {
                    let mut record_end = (end + 1).min(slice.len());
                    if record_end == slice.len() && !is_eof {
                        return Ok(None);
                    }
                    if slice.get(record_end) == Some(&b'^') {
                        let peel_end = line_end(slice, record_end);
                        if peel_end == slice.len() && !is_eof {
                            return Ok(None);
                        }
                        record_end = (peel_end + 1).min(slice.len());
                    }
                    if (record_end == slice.len() && !is_eof)
                        || slice.get(record_end) == Some(&b'^')
                    {
                        return Ok(None);
                    }
                    let mut result = None;
                    visit(&slice[at..record_end], kind, |_, _, value| {
                        result = Some(value);
                    })?;
                    return Ok(Some(result));
                }
                std::cmp::Ordering::Less => {}
            }
        }
        at = (end + 1).min(slice.len());
    }
    Ok(is_eof.then_some(None))
}

/// Return the ref name of the last non-peel, non-comment ref line completely
/// contained inside `slice`, or `None` if no complete ref line is present.
fn last_ref_name_in_slice(slice: &[u8], starts_at_line: bool, digits: usize) -> Option<&[u8]> {
    let mut end = slice.len();
    while end > 0 && matches!(slice[end - 1], b'\n' | b'\r') {
        end -= 1;
    }
    while end > 0 {
        let start = match slice[..end].rfind_byte(b'\n') {
            Some(nl) => nl + 1,
            None if starts_at_line => 0,
            None => return None,
        };
        let line = slice[start..end]
            .strip_suffix(b"\r")
            .unwrap_or(&slice[start..end]);
        if !line.is_empty() && !line.starts_with(b"^") && !line.starts_with(b"#") {
            let name = line.get(digits..)?.strip_prefix(b" ")?;
            return Some(name);
        }
        if start == 0 {
            return None;
        }
        end = start - 1;
    }
    None
}

/// The name on the line at `at`, and the end of that line.
fn line_name(bytes: &[u8], at: usize, digits: usize) -> Option<(&[u8], usize)> {
    let end = line_end(bytes, at.min(bytes.len()));
    let line = bytes.get(at..end)?;
    let name = line
        .strip_suffix(b"\r")
        .unwrap_or(line)
        .get(digits..)?
        .strip_prefix(b" ")?;
    Some((name, end))
}

fn read_range(file: &mut File, range: Range<usize>) -> Result<Vec<u8>, Error> {
    crate::store::bump_packed_refs_read(range.len());
    let mut bytes = vec![0; range.len()];
    file_read_exact_at(file, &mut bytes, range.start as u64)?;
    Ok(bytes)
}

fn read_range_append(file: &mut File, range: Range<usize>, out: &mut Vec<u8>) -> Result<(), Error> {
    let add = range.len();
    crate::store::bump_packed_refs_read(add);
    let base = out.len();
    out.resize(base + add, 0);
    file_read_exact_at(file, &mut out[base..], range.start as u64)?;
    Ok(())
}

fn checked_len(len: u64) -> Result<usize, Error> {
    if len > PACKED_REFS_LIMIT as u64 {
        return Err(Error::Limit("repository file size"));
    }
    Ok(len as usize)
}

/// Decide `has_prefix` directly from the cached leading bytes of a sorted
/// `packed-refs` file whenever those bytes already contain a match, cross
/// strictly past `prefix` (e.g., `refs/heads/master` followed immediately by
/// `refs/tags/v2.6.11` proves `refs/replace/` is absent in 0 extra syscalls),
/// or reach EOF. Returns `None` if further probing is needed or a line is
/// unexpected.
fn head_has_prefix(
    head: &[u8],
    first: usize,
    is_eof: bool,
    digits: usize,
    prefix: &[u8],
) -> Option<bool> {
    if first >= head.len() {
        return is_eof.then_some(false);
    }
    let slice = &head[first..];
    if slice.starts_with(b"^") {
        return None;
    }
    let mut at = 0usize;
    while at < slice.len() {
        let end = line_end(slice, at);
        if end == slice.len() && !is_eof {
            return None;
        }
        if slice[at] != b'^' && slice[at] != b'#' && end > at {
            let (name, _) = line_name(slice, at, digits)?;
            if name.starts_with(prefix) {
                return Some(true);
            }
            if name > prefix {
                return Some(false);
            }
        }
        at = end + 1;
    }
    is_eof.then_some(false)
}

/// Where the reference lines start in a file whose header declares name
/// order, along with the leading bytes already read from offset 0.
fn sorted_lines(
    file: &mut File,
    len: usize,
    head_hint: usize,
) -> Result<Option<(usize, Vec<u8>)>, Error> {
    let initial = head_hint.max(256).min(len);
    let small = read_range(file, 0..initial)?;
    let head = if small.find_byte(b'\n').is_some() || small.len() == len {
        small
    } else {
        read_range(file, 0..len.min(PROBE))?
    };
    let end = line_end(&head, 0);
    let sorted = head[..end]
        .strip_prefix(b"# pack-refs with:")
        .is_some_and(|traits| {
            traits
                .split(|byte| byte.is_ascii_whitespace())
                .any(|word| word == b"sorted")
        });
    Ok((sorted && end < head.len()).then_some((end + 1, head)))
}

/// Whether a sorted file holds a name that starts with `prefix`. `None`
/// when the file has no usable order.
pub(super) fn sorted_has_prefix(
    file: &mut File,
    len: u64,
    kind: HashKind,
    prefix: &[u8],
) -> Result<Option<bool>, Error> {
    let len = checked_len(len)?;
    let Some((first, head)) = sorted_lines(file, len, 4096)? else {
        return Ok(None);
    };
    if first >= len {
        return Ok(Some(false));
    }
    let digits = kind.byte_len() * 2;
    if let Some(found) = head_has_prefix(&head, first, head.len() == len, digits, prefix) {
        return Ok(Some(found));
    }
    // Fast tail bound: if the final ref line is already `< prefix`, one
    // 512-byte tail read proves absence without binary search.
    let tail_start = len.saturating_sub(512).max(first);
    let tail = read_range(file, tail_start..len)?;
    if let Some(last_name) = last_ref_name_in_slice(&tail, tail_start == first, digits)
        && last_name < prefix
    {
        return Ok(Some(false));
    }
    let Some((start, buf, at)) = seek_with_tail(file, digits, first..len, prefix)? else {
        return Ok(None);
    };
    if start == len {
        return Ok(Some(false));
    }
    let tail = &buf[at..];
    let extra;
    let line = if start + tail.len() < len && tail.len() < PROBE {
        extra = read_range(file, start..len.min(start + PROBE))?;
        extra.as_slice()
    } else {
        tail
    };
    Ok(Some(
        line_name(line, 0, digits).is_some_and(|(name, _)| name.starts_with(prefix)),
    ))
}

#[cfg(test)]
mod tests {
    use std::io::Write;

    use super::*;

    fn stored(raw: &[u8], kind: HashKind) -> Result<PackedRefs, Error> {
        let mut file = tempfile::tempfile()?;
        file.write_all(raw)?;
        PackedRefs::open(file, raw.len() as u64, kind)
    }

    /// Files larger than one probe take the halving search.
    #[test]
    fn large_files_are_searched_with_few_bytes() -> Result<(), Error> {
        for kind in [HashKind::Sha1, HashKind::Sha256] {
            let oid = "a".repeat(kind.byte_len() * 2);
            let mut raw = b"# pack-refs with: peeled fully-peeled sorted \n".to_vec();
            for n in 0..20_000 {
                writeln!(raw, "{oid} refs/tags/v{n:05}\n^{oid}")?;
            }
            let refs = stored(&raw, kind)?;
            for n in [0, 1, 9_999, 10_000, 19_998, 19_999] {
                let name = format!("refs/tags/v{n:05}");
                assert!(refs.get(name.as_bytes())?.is_some(), "{name}");
                assert!(refs.get(format!("{name}x").as_bytes())?.is_none());
            }
            for (prefix, count) in [
                ("refs/tags/v000", 100),
                ("refs/tags/v199", 100),
                ("refs/heads/", 0),
                ("refs/z", 0),
            ] {
                let prefixes = [prefix.as_bytes().to_vec()];
                let found = refs.subset(&prefixes)?.ok_or(Error::Malformed("subset"))?;
                let Store::All { bytes, rows } = &found.store else {
                    return Err(Error::Malformed("subset"));
                };
                assert_eq!(rows.len(), count, "{prefix}");
                assert!(bytes.len() <= count * 200, "{prefix} read {}", bytes.len());
            }
        }
        Ok(())
    }

    fn next(state: &mut u64) -> usize {
        *state = state
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        (*state >> 33) as usize
    }

    #[test]
    fn plain_names_are_valid_names() {
        let alphabet = b"ab/.-@{*~ \\\x7f:lock";
        let mut state = 7;
        let mut accepted = 0;
        for _ in 0..50_000 {
            let mut name = b"refs/".to_vec();
            for _ in 0..next(&mut state) % 9 {
                name.push(alphabet[next(&mut state) % alphabet.len()]);
            }
            if plain(&name) {
                accepted += 1;
                assert!(validate_name(&name).is_ok(), "{name:?}");
            }
        }
        assert!(accepted > 250);
    }

    /// Seeking must return what a full parse returns, for every name and
    /// prefix, with and without peeled lines, CRLF and a final newline.
    #[test]
    fn seeking_agrees_with_a_full_parse() -> Result<(), Error> {
        for kind in [HashKind::Sha1, HashKind::Sha256] {
            let digits = kind.byte_len() * 2;
            for seed in 0..60u64 {
                let mut state = seed;
                let mut names = std::collections::BTreeSet::new();
                for _ in 0..next(&mut state) % 30 {
                    let depth = 1 + next(&mut state) % 3;
                    let mut name = b"refs".to_vec();
                    for _ in 0..depth {
                        let count = 1 + next(&mut state) % 3;
                        name.push(b'/');
                        name.extend((0..count).map(|_| b"ab-.z"[next(&mut state) % 5]));
                    }
                    if validate_name(&name).is_ok() {
                        names.insert(name);
                    }
                }
                let ending: &[u8] = if seed % 5 == 0 { b"\r\n" } else { b"\n" };
                let mut raw = b"# pack-refs with: peeled fully-peeled sorted \n".to_vec();
                for name in &names {
                    let digit = b"0123456789abcdef"[next(&mut state) % 16];
                    raw.extend(std::iter::repeat_n(digit, digits));
                    raw.push(b' ');
                    raw.extend_from_slice(name);
                    raw.extend_from_slice(ending);
                    if next(&mut state).is_multiple_of(3) {
                        raw.push(b'^');
                        raw.extend(std::iter::repeat_n(b'f', digits));
                        raw.extend_from_slice(ending);
                    }
                }
                if seed % 7 == 0 && !names.is_empty() {
                    raw.truncate(raw.len() - ending.len());
                }
                let full = PackedRefs::parse(raw.clone(), kind)?;
                let lazy = stored(&raw, kind)?;
                assert!(matches!(lazy.store, Store::Sorted { .. }));
                let text = |refs: &PackedRefs, key: &[u8]| {
                    refs.range(key)
                        .map(|(name, value)| (name.to_vec(), value.oid, value.peeled))
                        .collect::<Vec<_>>()
                };
                let mut keys: Vec<Vec<u8>> = vec![b"".to_vec(), b"a".to_vec(), b"zz".to_vec()];
                for name in &names {
                    keys.extend((0..=name.len()).map(|n| name[..n].to_vec()));
                    keys.push([name.as_slice(), b"!"].concat());
                }
                for key in keys {
                    let listed = text(&full, &key);
                    let subset = lazy.subset(std::slice::from_ref(&key))?;
                    assert_eq!(
                        Some(&listed),
                        subset.map(|refs| text(&refs, &key)).as_ref(),
                        "seed {seed} prefix {key:?}"
                    );
                    let mut file = tempfile::tempfile()?;
                    file.write_all(&raw)?;
                    assert_eq!(
                        sorted_has_prefix(&mut file, raw.len() as u64, kind, &key)?,
                        Some(!listed.is_empty()),
                        "seed {seed} prefix {key:?}"
                    );
                    let value = |refs: &PackedRefs| -> Result<_, Error> {
                        Ok(refs.get(&key)?.map(|found| (found.oid, found.peeled)))
                    };
                    assert_eq!(value(&full)?, value(&lazy)?, "seed {seed} name {key:?}");
                    assert_eq!(value(&full)?.is_some(), names.contains(&key));
                }
            }
        }
        Ok(())
    }

    /// A file that claims an order it does not have still lists every name
    /// once the search notices, and never returns a row out of order.
    #[test]
    fn malformed_lines_are_reported_when_reached() {
        let oid = "a".repeat(40);
        let header = "# pack-refs with: peeled fully-peeled sorted \n";
        for (body, prefix) in [
            (format!("{oid} refs/heads/a\nzz broken\n"), "refs/heads/b"),
            (format!("^{oid}\n{oid} refs/heads/a\n"), "refs/heads/a"),
            (format!("{oid} refs/heads/a\n{oid}refs/b\n"), "refs/"),
        ] {
            let raw = format!("{header}{body}").into_bytes();
            let result = stored(&raw, HashKind::Sha1)
                .and_then(|refs| refs.subset(&[prefix.as_bytes().to_vec()]))
                .map(|refs| refs.is_some());
            assert!(
                matches!(result, Err(Error::Malformed(_))),
                "{body:?} {result:?}"
            );
        }
    }

    #[test]
    fn point_lookup_handles_peels_boundaries_eof_and_malformed_lines() -> Result<(), Error> {
        for kind in [HashKind::Sha1, HashKind::Sha256] {
            let oid_a = "a".repeat(kind.byte_len() * 2);
            let oid_b = "b".repeat(kind.byte_len() * 2);

            // Both peeled EOF-without-LF (final even index 2_000 has a `^` line)
            // and unpeeled EOF-without-LF (final odd index 1_999 has no `^` line).
            for last in [2_000usize, 1_999usize] {
                let mut raw = b"# pack-refs with: peeled fully-peeled sorted \n".to_vec();
                for n in 0..=last {
                    writeln!(raw, "{oid_a} refs/tags/t{n:04}")?;
                    if n % 2 == 0 {
                        writeln!(raw, "^{oid_b}")?;
                    }
                }
                raw.pop(); // strip final LF
                let refs = stored(&raw, kind)?;
                assert!(matches!(refs.store, Store::Sorted { .. }));
                for n in [0, 1, 511, 512, 1_000, last - 1, last] {
                    let name = format!("refs/tags/t{n:04}");
                    VISITED.set(0);
                    let found = refs.get(name.as_bytes())?.ok_or(Error::Malformed("miss"))?;
                    assert_eq!(found.oid, decode_oid(kind, oid_a.as_bytes())?);
                    assert_eq!(
                        found.peeled,
                        (n % 2 == 0)
                            .then(|| decode_oid(kind, oid_b.as_bytes()))
                            .transpose()?
                    );
                    assert!(
                        VISITED.get() <= 200,
                        "visited {} bytes for {name}",
                        VISITED.get()
                    );
                }
                // Misses before first, in middle, and past EOF visit 0 bytes.
                for miss in [b"refs/a".as_slice(), b"refs/tags/t0500x", b"refs/zzz"] {
                    VISITED.set(0);
                    assert!(refs.get(miss)?.is_none());
                    assert_eq!(VISITED.get(), 0, "miss {miss:?} visited bytes");
                }
            }

            // Malformed lines encountered by point lookup must fail closed like
            // `PackedRefs::parse` (never silently ignore extra `^` or corrupt rows).
            let header = "# pack-refs with: peeled fully-peeled sorted \n";
            for (body, query) in [
                // Extra `^` peeled line directly after a peeled tag.
                (
                    format!("{oid_a} refs/tags/a\n^{oid_b}\n^{oid_b}\n{oid_a} refs/tags/b\n"),
                    "refs/tags/a",
                ),
                // Orphan `^` peeled line at the start of the search range.
                (format!("^{oid_b}\n{oid_a} refs/tags/a\n"), "refs/tags/a"),
                // Missing space separator between OID and refname.
                (
                    format!("{oid_a}refs/tags/a\n{oid_a} refs/tags/b\n"),
                    "refs/tags/a",
                ),
            ] {
                let raw = format!("{header}{body}").into_bytes();
                let result = stored(&raw, kind)
                    .and_then(|refs| refs.get(query.as_bytes()))
                    .map(|found| found.is_some());
                assert!(
                    matches!(result, Err(Error::Malformed(_))),
                    "{kind:?} query={query} expected Malformed, got {result:?}"
                );
            }
            // Oversized line exceeding `PROBE` followed by another record falls
            // back to `complete()` and fails with `InvalidRef` (> `REF_LIMIT`).
            let long_name = format!("refs/tags/{}", "x".repeat(PROBE + 64));
            let oversized =
                format!("{header}{oid_a} {long_name}\n{oid_a} refs/tags/z\n").into_bytes();
            let oversized_result = stored(&oversized, kind)
                .and_then(|refs| refs.get(long_name.as_bytes()))
                .map(|found| found.is_some());
            assert!(
                matches!(oversized_result, Err(Error::InvalidRef(_))),
                "{kind:?} oversized line expected InvalidRef, got {oversized_result:?}"
            );
        }
        Ok(())
    }

    #[test]
    fn packed_refs_scale_limits_fail_closed_at_limit_plus_one() -> Result<(), Error> {
        assert_eq!(REF_COUNT_LIMIT, 1_000_000);
        assert_eq!(PACKED_REFS_LIMIT, 128 * 1024 * 1024);

        for kind in [HashKind::Sha1, HashKind::Sha256] {
            // 1. PACKED_REFS_LIMIT + 1 bytes fails closed immediately without allocating rows.
            let oversized = vec![b'#'; PACKED_REFS_LIMIT + 1];
            assert!(
                matches!(
                    PackedRefs::parse(oversized, kind),
                    Err(Error::Limit("repository file size"))
                ),
                "{kind:?}: PACKED_REFS_LIMIT + 1 must fail closed"
            );

            // 2. Comment-padded 128 MiB file with 2 real refs parses cleanly and does NOT
            //    upfront-allocate millions of empty row slots.
            let oid = "a".repeat(kind.byte_len() * 2);
            let mut padded = Vec::with_capacity(PACKED_REFS_LIMIT);
            padded.extend_from_slice(b"# pack-refs with: peeled fully-peeled sorted \n");
            let comment = [b"# ", &[b'c'; 4093][..], b"\n"].concat();
            while padded.len() + comment.len() + 256 <= PACKED_REFS_LIMIT {
                padded.extend_from_slice(&comment);
            }
            writeln!(padded, "{oid} refs/heads/a")?;
            writeln!(padded, "{oid} refs/heads/b")?;
            assert!(padded.len() <= PACKED_REFS_LIMIT);
            let parsed = PackedRefs::parse(padded, kind)?;
            let Store::All { rows, .. } = &parsed.store else {
                return Err(Error::Malformed("expected full store"));
            };
            assert_eq!(rows.len(), 2);
            assert!(
                rows.capacity() <= 65_536,
                "{kind:?}: comment-padded packed-refs over-allocated rows capacity {}",
                rows.capacity()
            );

            // 3. REF_COUNT_LIMIT + 1 (1,000,001) valid lines fails closed cleanly.
            //    Use compact 40/64-hex + " refs/a/0\n" so 1,000,001 lines fit inside 128 MiB.
            let line_est = kind.byte_len() * 2 + 17;
            let mut too_many = Vec::with_capacity((REF_COUNT_LIMIT + 1) * line_est);
            too_many.extend_from_slice(b"# pack-refs with: peeled fully-peeled \n");
            for i in 0..=REF_COUNT_LIMIT {
                writeln!(too_many, "{oid} refs/a/{i}")?;
            }
            assert!(
                too_many.len() <= PACKED_REFS_LIMIT,
                "{kind:?}: test input exceeded PACKED_REFS_LIMIT ({})",
                too_many.len()
            );
            assert!(
                matches!(
                    PackedRefs::parse(too_many, kind),
                    Err(Error::Limit("packed reference count"))
                ),
                "{kind:?}: REF_COUNT_LIMIT + 1 must fail closed"
            );
        }
        Ok(())
    }

    #[test]
    fn scaling_packed_refs_parse_and_lookup_linear_across_n_2n_4n() -> Result<(), Error> {
        for kind in [HashKind::Sha1, HashKind::Sha256] {
            let oid = "a".repeat(kind.byte_len() * 2);
            let mut visited_bytes = Vec::new();
            let mut raw_lens = Vec::new();
            let mut subset_bytes = Vec::new();

            for n in [8_000usize, 16_000, 32_000] {
                let mut raw = b"# pack-refs with: peeled fully-peeled sorted \n".to_vec();
                for i in 0..n {
                    writeln!(raw, "{oid} refs/tags/v{i:06}")?;
                }
                let raw_len = raw.len();
                raw_lens.push(raw_len);

                // 1. Full parse scales strictly O(n) in visited bytes and O(n) in row capacity.
                VISITED.set(0);
                let parsed = PackedRefs::parse(raw.clone(), kind)?;
                visited_bytes.push(VISITED.get());
                let Store::All { rows, .. } = &parsed.store else {
                    return Err(Error::Malformed("expected full store"));
                };
                assert_eq!(rows.len(), n);
                assert!(
                    rows.capacity() <= n * 2,
                    "{kind:?} n={n}: excessive row capacity {}",
                    rows.capacity()
                );

                // 2. Disk-backed binary-search `open` + `subset` reads O(1) bounded bytes
                //    for a fixed 10-ref prefix as total packed-refs grows 1x -> 2x -> 4x.
                let opened = stored(&raw, kind)?;
                let mid = format!("refs/tags/v{:06}", n / 2);
                assert!(opened.get(mid.as_bytes())?.is_some());
                let prefixes = [b"refs/tags/v00010".to_vec()];
                let sub = opened
                    .subset(&prefixes)?
                    .ok_or(Error::Malformed("expected subset"))?;
                let Store::All { bytes, rows } = &sub.store else {
                    return Err(Error::Malformed("expected subset store"));
                };
                assert_eq!(rows.len(), 10);
                subset_bytes.push(bytes.len());
            }

            // Full parse visits exact file bytes once (no O(n^2) rescanning).
            assert_eq!(
                visited_bytes, raw_lens,
                "{kind:?}: visit must scan bytes exactly once"
            );
            assert!(
                visited_bytes[2] * 10 <= visited_bytes[0] * 42,
                "{kind:?}: superlinear packed-refs parse work: {visited_bytes:?}"
            );
            // Subset read bytes stay O(1) as file grows 4x.
            assert!(
                subset_bytes[2] <= subset_bytes[0] * 2 + 1024,
                "{kind:?}: subset read grew with total file size: {subset_bytes:?}"
            );
        }
        Ok(())
    }

    #[test]
    fn peeled_long_ref_across_probe_boundary_never_skips_targets() -> Result<(), Error> {
        use std::io::Write;
        for kind in [HashKind::Sha1, HashKind::Sha256] {
            let oid = "a".repeat(kind.byte_len() * 2);
            let peeled = "b".repeat(kind.byte_len() * 2);
            // Build a sorted packed-refs > 32 KiB with long ref names (~3.9 KiB)
            // interleaved with peeled `^<oid>` lines so the 4 KiB STEP window
            // frequently lands on a peeled line whose following ref line is truncated.
            let pad = "x".repeat(3900);
            let mut raw = b"# pack-refs with: peeled fully-peeled sorted 
"
            .to_vec();
            let mut names = Vec::new();
            for i in 0..40usize {
                let name = format!("refs/tags/t{i:03}-{pad}-end");
                writeln!(raw, "{oid} {name}")?;
                writeln!(raw, "^{peeled}")?;
                names.push(name);
            }
            let opened = stored(&raw, kind)?;
            for name in &names {
                let found = opened.get(name.as_bytes())?;
                assert!(
                    found.is_some_and(|r| r.peeled.is_some()),
                    "{kind:?}: missed peeled ref {name}"
                );
            }
            // Also probe keys strictly between two adjacent long peeled refs.
            let between = format!("refs/tags/t015-{pad}-a");
            assert!(opened.get(between.as_bytes())?.is_none());
        }
        Ok(())
    }
}
