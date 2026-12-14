//! Git-style patch identification from byte-oriented unified and combined diffs.

use std::io::BufRead;

use crate::{Error, ObjectId, inspection::hash_bytes, store::HashKind};

const LIMIT: usize = 512 * 1024 * 1024;
const MAX_COMBINED_PARENTS: usize = 1024;

#[derive(Clone, Copy, Eq, PartialEq)]
pub enum Mode {
    Stable,
    Unstable,
    Verbatim,
}

pub struct PatchId {
    pub patch: ObjectId,
    pub commit: ObjectId,
}

/// Read git diff, diff-tree, combined merge diff (`--cc`/`--combined`) or
/// format-patch records from an input stream.
pub fn read(
    mut input: impl BufRead,
    hash: HashKind,
    mode: Mode,
    mut visit: impl FnMut(PatchId) -> std::io::Result<()>,
) -> Result<(), Error> {
    let mut commit = ObjectId::null(hash);
    let mut state = Patch::new(hash, mode);
    let mut line = Vec::new();
    while bounded_line(&mut input, &mut line)? != 0 {
        if !state.in_hunk()
            && let Some(next) = object_marker(&line, hash)
        {
            if let Some(patch) = state.finish()? {
                visit(PatchId { patch, commit })?;
            }
            commit = next;
            state = Patch::new(hash, mode);
        } else {
            state.line(&line)?;
        }
        line.clear();
    }
    if let Some(patch) = state.finish()? {
        visit(PatchId { patch, commit })?;
    }
    Ok(())
}

fn bounded_line(input: &mut impl BufRead, line: &mut Vec<u8>) -> Result<usize, Error> {
    loop {
        let next = input.fill_buf()?;
        if next.is_empty() {
            return Ok(line.len());
        }
        let end = next.iter().position(|&b| b == b'\n');
        let count = end.map_or(next.len(), |i| i + 1);
        if line.len().saturating_add(count) > LIMIT {
            return Err(limit());
        }
        line.extend_from_slice(&next[..count]);
        input.consume(count);
        if end.is_some() {
            return Ok(line.len());
        }
    }
}

fn limit() -> Error {
    Error::GraphLimit {
        resource: "patch ID bytes",
        limit: LIMIT,
    }
}

fn object_marker(line: &[u8], hash: HashKind) -> Option<ObjectId> {
    let line = [b"commit ".as_slice(), b"From ", b"diff-tree "]
        .iter()
        .find_map(|prefix| line.strip_prefix(*prefix))
        .unwrap_or(line);
    let width = ObjectId::null(hash).as_slice().len() * 2;
    if line.get(width).is_some_and(|b| !patch_space(b)) {
        return None;
    }
    ObjectId::from_hex(line.get(..width)?).ok()
}

enum HunkState {
    None,
    Unified(usize, usize),
    Combined { old: Vec<usize>, new: usize },
}

impl HunkState {
    fn active(&self) -> bool {
        match self {
            Self::None => false,
            Self::Unified(0, 0) => false,
            Self::Unified(_, _) => true,
            Self::Combined { old, new } => *new != 0 || old.iter().any(|&count| count != 0),
        }
    }
}

struct Patch {
    hash: HashKind,
    mode: Mode,
    seen: bool,
    combined: bool,
    file: Vec<u8>,
    total: [u8; 32],
    hunk: HunkState,
    index: Vec<u8>,
    header: bool,
    binary: bool,
    stopped: bool,
    bytes: usize,
}

impl Patch {
    fn new(hash: HashKind, mode: Mode) -> Self {
        Self {
            hash,
            mode,
            seen: false,
            combined: false,
            file: Vec::new(),
            total: [0; 32],
            hunk: HunkState::None,
            index: Vec::new(),
            header: false,
            binary: false,
            stopped: false,
            bytes: 0,
        }
    }

    fn in_hunk(&self) -> bool {
        self.hunk.active()
    }

    fn charge_bytes(&mut self, len: usize) -> Result<(), Error> {
        self.bytes = self.bytes.saturating_add(len);
        if self.bytes > LIMIT {
            return Err(limit());
        }
        Ok(())
    }

    fn line(&mut self, line: &[u8]) -> Result<(), Error> {
        if self.stopped {
            return Ok(());
        }
        if !self.in_hunk() && line.starts_with(b"diff ") {
            let is_combined =
                line.starts_with(b"diff --cc ") || line.starts_with(b"diff --combined ");
            let follows_binary = self.binary;
            if self.seen && !self.header && !self.binary && self.mode != Mode::Unstable {
                self.flush()?;
            }
            self.seen = true;
            self.combined = is_combined;
            self.header = true;
            self.binary = false;
            self.hunk = HunkState::None;
            self.index.clear();
            // Git's input format treats the first diff header after binary
            // payload as the delimiter that ends that payload.
            if follows_binary {
                return Ok(());
            }
        } else if !self.seen || self.binary {
            return Ok(());
        } else if line.starts_with(b"\\ No newline at end of file") {
            if self.mode != Mode::Verbatim {
                return Ok(());
            }
        } else if let Some(index) = line.strip_prefix(b"index ").filter(|_| self.header) {
            self.index = index
                .split(patch_space)
                .next()
                .unwrap_or_default()
                .iter()
                .copied()
                .filter(|&b| b != b'.' && b != b',')
                .collect();
            return Ok(());
        } else if line.starts_with(b"GIT binary patch")
            || self.header && line.starts_with(b"Binary files ")
        {
            if self.index.is_empty() {
                return Err(Error::UnsupportedCapability(
                    "binary patch without an index header",
                ));
            }
            self.file.append(&mut self.index);
            if self.mode != Mode::Unstable {
                self.flush()?;
            }
            self.binary = true;
            self.header = false;
            return Ok(());
        } else if self.combined && !self.in_hunk() && line.starts_with(b"@@@") {
            let (old, new) = combined_hunk_counts(line)
                .ok_or(Error::UnsupportedCapability("invalid patch ID hunk header"))?;
            self.hunk = HunkState::Combined { old, new };
            self.header = false;
            return Ok(());
        } else if !self.combined && !self.in_hunk() && line.starts_with(b"@@ -") {
            let (old, new) = hunk_counts(line)
                .ok_or(Error::UnsupportedCapability("invalid patch ID hunk header"))?;
            self.hunk = HunkState::Unified(old, new);
            self.header = false;
            return Ok(());
        } else if self.in_hunk() {
            match &mut self.hunk {
                HunkState::Unified(old, new) => {
                    let delta = match line.first() {
                        Some(b' ') => (1, 1),
                        Some(b'-') => (1, 0),
                        Some(b'+') => (0, 1),
                        _ => {
                            return Err(Error::UnsupportedCapability("invalid patch ID hunk line"));
                        }
                    };
                    *old = old
                        .checked_sub(delta.0)
                        .ok_or(Error::UnsupportedCapability(
                            "invalid old patch ID hunk size",
                        ))?;
                    *new = new
                        .checked_sub(delta.1)
                        .ok_or(Error::UnsupportedCapability(
                            "invalid new patch ID hunk size",
                        ))?;
                }
                HunkState::Combined { old, new } => {
                    let parents = old.len();
                    let prefix = line
                        .get(..parents)
                        .ok_or(Error::UnsupportedCapability("invalid patch ID hunk line"))?;
                    if !prefix.iter().all(|&b| matches!(b, b' ' | b'-' | b'+')) {
                        return Err(Error::UnsupportedCapability("invalid patch ID hunk line"));
                    }
                    let has_minus = prefix.contains(&b'-');
                    let has_plus = prefix.contains(&b'+');
                    if has_minus && has_plus {
                        return Err(Error::UnsupportedCapability("invalid patch ID hunk line"));
                    }
                    if has_minus {
                        for (slot, &col) in old.iter_mut().zip(prefix) {
                            if col == b'-' {
                                *slot = slot.checked_sub(1).ok_or(Error::UnsupportedCapability(
                                    "invalid old patch ID hunk size",
                                ))?;
                            }
                        }
                    } else {
                        *new = new.checked_sub(1).ok_or(Error::UnsupportedCapability(
                            "invalid new patch ID hunk size",
                        ))?;
                        for (slot, &col) in old.iter_mut().zip(prefix) {
                            if col == b' ' {
                                *slot = slot.checked_sub(1).ok_or(Error::UnsupportedCapability(
                                    "invalid old patch ID hunk size",
                                ))?;
                            }
                        }
                    }
                    self.charge_bytes(line.len())?;
                    if self.mode == Mode::Verbatim {
                        self.file.extend_from_slice(line);
                    } else {
                        // Preserve multi-column prefix bytes verbatim so column
                        // positions (e.g. "- " vs " -" or "+ " vs " +") never collide
                        // when whitespace is normalized in the line body.
                        self.file.extend_from_slice(prefix);
                        self.file
                            .extend(line[parents..].iter().copied().filter(|b| !patch_space(b)));
                    }
                    return Ok(());
                }
                HunkState::None => unreachable!(),
            }
        } else if !self.header
            || !line.first().is_some_and(u8::is_ascii_alphabetic)
                && !line.starts_with(b"--- ")
                && !line.starts_with(b"+++ ")
        {
            self.stopped = true;
            return Ok(());
        }
        self.charge_bytes(line.len())?;
        if self.mode == Mode::Verbatim {
            self.file.extend_from_slice(line);
        } else {
            self.file
                .extend(line.iter().copied().filter(|b| !patch_space(b)));
        }
        Ok(())
    }

    fn flush(&mut self) -> Result<(), Error> {
        let digest = hash_bytes(self.hash, &self.file)?;
        self.file.clear();
        let mut carry = 0_u16;
        for (total, &byte) in self.total.iter_mut().zip(digest.as_slice()) {
            carry += u16::from(*total) + u16::from(byte);
            *total = carry as u8;
            carry >>= 8;
        }
        Ok(())
    }

    fn finish(mut self) -> Result<Option<ObjectId>, Error> {
        if !self.seen {
            return Ok(None);
        }
        if self.in_hunk() {
            return Err(Error::UnsupportedCapability("truncated patch ID hunk"));
        }
        self.flush()?;
        Ok(Some(match self.hash {
            HashKind::Sha1 => {
                let mut bytes = [0; 20];
                bytes.copy_from_slice(&self.total[..20]);
                ObjectId::Sha1(bytes)
            }
            HashKind::Sha256 => ObjectId::Sha256(self.total),
        }))
    }
}

fn patch_space(byte: &u8) -> bool {
    byte.is_ascii_whitespace() || *byte == b'\x0b'
}

fn parse_range_count(field: &[u8], sign: u8) -> Option<usize> {
    let interval = field.strip_prefix(&[sign])?;
    let mut parts = interval.split(|&b| b == b',');
    std::str::from_utf8(parts.next()?)
        .ok()?
        .parse::<usize>()
        .ok()?;
    let count = parts
        .next()
        .map_or(Some(1), |n| std::str::from_utf8(n).ok()?.parse().ok())?;
    if parts.next().is_some() {
        return None;
    }
    Some(count)
}

fn hunk_counts(line: &[u8]) -> Option<(usize, usize)> {
    let mut fields = line.split(|&b| b == b' ');
    fields.next()?;
    Some((
        parse_range_count(fields.next()?, b'-')?,
        parse_range_count(fields.next()?, b'+')?,
    ))
}

fn combined_hunk_counts(line: &[u8]) -> Option<(Vec<usize>, usize)> {
    let line = line.strip_suffix(b"\n").unwrap_or(line);
    let line = line.strip_suffix(b"\r").unwrap_or(line);
    let mut fields = line.split(|&b| b == b' ');
    let open = fields.next()?;
    let at_count = open.len();
    if !(3..=MAX_COMBINED_PARENTS + 1).contains(&at_count) || !open.iter().all(|&b| b == b'@') {
        return None;
    }
    let parents = at_count - 1;
    let mut old = Vec::with_capacity(parents);
    for _ in 0..parents {
        old.push(parse_range_count(fields.next()?, b'-')?);
    }
    let new = parse_range_count(fields.next()?, b'+')?;
    let close = fields.next()?;
    if close.len() != at_count || !close.iter().all(|&b| b == b'@') {
        return None;
    }
    Some((old, new))
}
