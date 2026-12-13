//! Git index versions 2 and 3. The caller computes the repository hash.

use crate::oid::{HashKind, Oid};
use crate::{KernelError, buffer, path};
use alloc::collections::BTreeMap;
use alloc::vec::Vec;

const HEADER_LEN: usize = 12;
const STAT_WORDS: usize = 10;
const EXTENDED: u8 = 0x40;
const ASSUME_VALID: u8 = 0x80;
const NAME_MASK: u16 = 0x0fff;
const SKIP_WORKTREE: u16 = 0x4000;
const INTENT_TO_ADD: u16 = 0x2000;

/// Insert into a canonical index ordered by raw path and stage. A resolved
/// entry replaces the entire conflict, while conflict stages coexist with
/// each other. Callers validate the path, payload and command policy first.
pub fn insert_stage<T>(
    rows: &mut BTreeMap<(Vec<u8>, u8), T>,
    path: &[u8],
    stage: u8,
    value: T,
) -> Result<(), KernelError> {
    if stage > 3 {
        return Err(KernelError::InvalidIndexEntry);
    }
    let mut key = (path.to_vec(), 0);
    if stage == 0 {
        for conflict in 1..=3 {
            key.1 = conflict;
            rows.remove(&key);
        }
    } else {
        rows.remove(&key);
    }
    key.1 = stage;
    rows.insert(key, value);
    Ok(())
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Version {
    V2,
    V3,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Entry<'a> {
    /// Big-endian words in wire order: ctime, mtime, dev, ino, mode, uid, gid, size.
    /// Both time fields occupy two words. The mode is at index six.
    pub stat: [u32; STAT_WORDS],
    pub oid: Oid,
    pub stage: u8,
    pub assume_valid: bool,
    pub skip_worktree: bool,
    pub intent_to_add: bool,
    pub path: &'a [u8],
}

#[derive(Debug, Eq, PartialEq)]
pub struct Index<'a> {
    pub version: Version,
    pub entries: Vec<Entry<'a>>,
    /// Validated extension framing. The caller decides which optional data to retain.
    pub extensions: &'a [u8],
    /// Stored digest, including the all-zero omission marker.
    pub checksum: Oid,
}

/// Return the bytes covered by the checksum and the stored checksum.
pub fn split_checksum(bytes: &[u8], kind: HashKind) -> Result<(&[u8], Oid), KernelError> {
    let length = bytes
        .len()
        .checked_sub(kind.byte_len())
        .ok_or(KernelError::Truncated)?;
    let (body, digest) = bytes.split_at(length);
    Ok((body, Oid::from_bytes(kind, digest)?))
}

/// Compare an externally computed hash against the stored value.
pub fn verify_checksum(stored: Oid, computed: Oid) -> Result<(), KernelError> {
    if stored.kind() == computed.kind() && (stored == computed || is_zero(stored.as_bytes())) {
        return Ok(());
    }
    Err(KernelError::InvalidIndexChecksum)
}

fn is_zero(bytes: &[u8]) -> bool {
    let mut index = 0;
    while index < bytes.len() && bytes[index] == 0 {
        index += 1;
    }
    index == bytes.len()
}

fn validate_entry(entry: &Entry<'_>, version: Version, kind: HashKind) -> Result<(), KernelError> {
    path::validate_path(entry.path)?;
    if entry.oid.kind() != kind {
        return Err(KernelError::InvalidOid);
    }
    if entry.stage > 3
        || !matches!(entry.stat[6], 0o100644 | 0o100755 | 0o120000 | 0o160000)
        || (version == Version::V2 && (entry.skip_worktree || entry.intent_to_add))
    {
        return Err(KernelError::InvalidIndexEntry);
    }
    Ok(())
}

fn validate_pair(previous: &Entry<'_>, next: &Entry<'_>) -> Result<(), KernelError> {
    #[cfg(test)]
    crate::scaling::PAIRS.with(|work| work.set(work.get() + 1));
    if previous.path > next.path
        || (previous.path == next.path && (previous.stage == 0 || previous.stage >= next.stage))
    {
        return Err(KernelError::InvalidIndexOrder);
    }
    Ok(())
}

pub fn validate_order(entries: &[Entry<'_>]) -> Result<(), KernelError> {
    let mut offset = 0;
    while offset < entries.len() {
        if entries[offset].stage > 3 {
            return Err(KernelError::InvalidIndexEntry);
        }
        if offset != 0 {
            validate_pair(&entries[offset - 1], &entries[offset])?;
        }
        offset += 1;
    }
    Ok(())
}

fn take<'a>(bytes: &mut &'a [u8], length: usize) -> Result<&'a [u8], KernelError> {
    let (head, tail) = bytes
        .split_at_checked(length)
        .ok_or(KernelError::Truncated)?;
    *bytes = tail;
    Ok(head)
}

fn word(bytes: &mut &[u8]) -> Result<u32, KernelError> {
    let data = take(bytes, 4)?
        .try_into()
        .map_err(|_| KernelError::Truncated)?;
    Ok(u32::from_be_bytes(data))
}

fn halfword(bytes: &mut &[u8]) -> Result<u16, KernelError> {
    let data = take(bytes, 2)?
        .try_into()
        .map_err(|_| KernelError::Truncated)?;
    Ok(u16::from_be_bytes(data))
}

/// Return the next eight-byte boundary strictly after the path, or zero
/// on overflow. Even an aligned entry needs the terminating NUL.
fn checked_entry_span(fixed: u64, path_len: u64) -> u64 {
    // The last representable boundary is MAX - 7. Reserve its NUL.
    const MAX_UNPADDED: u64 = u64::MAX - 8;
    if fixed <= MAX_UNPADDED && path_len <= MAX_UNPADDED - fixed {
        ((fixed + path_len) >> 3u64) * 8 + 8
    } else {
        0
    }
}

fn entry_size(path_len: usize, extended: bool, kind: HashKind) -> Result<usize, KernelError> {
    let fixed = STAT_WORDS * 4 + kind.byte_len() + 2 + if extended { 2 } else { 0 };
    let span = checked_entry_span(fixed as u64, path_len as u64);
    if span == 0 {
        return Err(KernelError::Overflow);
    }
    usize::try_from(span).map_err(|_| KernelError::Overflow)
}

/// The high byte of the entry flags carries assume-valid in bit 7.
pub fn assume_valid_flag(byte: u8) -> bool {
    byte & ASSUME_VALID != 0
}

/// Bit 6 of the high flags byte announces a second flags word.
pub fn extended_flag(byte: u8) -> bool {
    byte & EXTENDED != 0
}

/// Bits 5 and 4 of the high flags byte encode the stage number.
pub fn stage_from_flags(byte: u8) -> u8 {
    (byte >> 4) & 3
}

fn decode_entry<'a>(
    bytes: &mut &'a [u8],
    version: Version,
    kind: HashKind,
) -> Result<Entry<'a>, KernelError> {
    let before = bytes.len();
    let mut stat = [0; STAT_WORDS];
    let mut offset = 0;
    while offset < stat.len() {
        stat[offset] = word(bytes)?;
        offset += 1;
    }
    let oid = Oid::from_bytes(kind, take(bytes, kind.byte_len())?)?;
    let flags = halfword(bytes)?;
    let [high_flags, _] = flags.to_be_bytes();
    let extended = extended_flag(high_flags);
    let extra = if extended {
        if version == Version::V2 {
            return Err(KernelError::InvalidIndexEntry);
        }
        let extra = halfword(bytes)?;
        if extra & !(SKIP_WORKTREE | INTENT_TO_ADD) != 0 {
            return Err(KernelError::InvalidIndexEntry);
        }
        extra
    } else {
        0
    };
    let short_len = usize::from(flags & NAME_MASK);
    let mut length = short_len;
    if short_len == usize::from(NAME_MASK) {
        while length < bytes.len() && bytes[length] != 0 {
            length += 1;
        }
    }
    let path = take(bytes, length)?;
    let remaining = entry_size(length, extended, kind)? - (before - bytes.len());
    if !is_zero(take(bytes, remaining)?) {
        return Err(KernelError::InvalidIndexEntry);
    }
    let entry = Entry {
        stat,
        oid,
        path,
        stage: stage_from_flags(high_flags),
        assume_valid: assume_valid_flag(high_flags),
        skip_worktree: extra & SKIP_WORKTREE != 0,
        intent_to_add: extra & INTENT_TO_ADD != 0,
    };
    validate_entry(&entry, version, kind)?;
    Ok(entry)
}

/// Only uppercase extension signatures may be skipped by a reader.
#[allow(
    clippy::manual_range_contains,
    reason = "Anneal uses scalar MIR comparisons"
)]
fn optional_extension(first: u8) -> bool {
    (first >= b'A') & (first <= b'Z')
}

/// Decode the index and expose its checksum for external verification.
/// Optional extensions are framed and retained as bytes. Required extensions
/// (including split and sparse indexes) are refused.
pub fn decode(bytes: &[u8], kind: HashKind) -> Result<Index<'_>, KernelError> {
    let (mut body, checksum) = split_checksum(bytes, kind)?;
    if take(&mut body, 4)? != b"DIRC" {
        return Err(KernelError::InvalidIndexHeader);
    }
    let version = match word(&mut body)? {
        2 => Version::V2,
        3 => Version::V3,
        _ => return Err(KernelError::InvalidIndexHeader),
    };
    let count = word(&mut body)? as usize;
    if count > body.len() / entry_size(1, false, kind)? {
        return Err(KernelError::Truncated);
    }
    let mut entries = buffer(count)?;
    while entries.len() < count {
        let entry = decode_entry(&mut body, version, kind)?;
        if let Some(previous) = entries.last() {
            validate_pair(previous, &entry)?;
        }
        entries.push(entry);
    }
    let extensions = body;
    while !body.is_empty() {
        let signature = take(&mut body, 4)?;
        if !optional_extension(signature[0]) {
            return Err(KernelError::UnsupportedIndexExtension);
        }
        let size = word(&mut body)? as usize;
        take(&mut body, size)?;
    }
    Ok(Index {
        version,
        entries,
        extensions,
        checksum,
    })
}

/// Encode canonical entries without extensions or a trailer. Hash these bytes
/// and append that digest's raw bytes to produce a complete index file.
pub fn encode_body(
    entries: &[Entry<'_>],
    version: Version,
    kind: HashKind,
) -> Result<Vec<u8>, KernelError> {
    validate_order(entries)?;
    let count = u32::try_from(entries.len()).map_err(|_| KernelError::Overflow)?;
    let mut size = HEADER_LEN;
    let mut offset = 0;
    while offset < entries.len() {
        let entry = &entries[offset];
        validate_entry(entry, version, kind)?;
        let length = entry_size(
            entry.path.len(),
            entry.skip_worktree || entry.intent_to_add,
            kind,
        )?;
        size = size.checked_add(length).ok_or(KernelError::Overflow)?;
        offset += 1;
    }

    let mut output = buffer(size)?;
    output.extend_from_slice(b"DIRC");
    let version: u32 = match version {
        Version::V2 => 2,
        Version::V3 => 3,
    };
    output.extend_from_slice(&version.to_be_bytes());
    output.extend_from_slice(&count.to_be_bytes());
    offset = 0;
    while offset < entries.len() {
        let entry = &entries[offset];
        let start = output.len();
        let mut stat = 0;
        while stat < STAT_WORDS {
            output.extend_from_slice(&entry.stat[stat].to_be_bytes());
            stat += 1;
        }
        output.extend_from_slice(entry.oid.as_bytes());
        let extended = entry.skip_worktree || entry.intent_to_add;
        let mut flags = entry.path.len().min(usize::from(NAME_MASK)) as u16;
        flags |= u16::from(entry.stage) << 12;
        if entry.assume_valid {
            flags |= u16::from(ASSUME_VALID) << 8;
        }
        if extended {
            flags |= u16::from(EXTENDED) << 8;
        }
        output.extend_from_slice(&flags.to_be_bytes());
        if extended {
            let mut extra = 0u16;
            if entry.skip_worktree {
                extra |= SKIP_WORKTREE;
            }
            if entry.intent_to_add {
                extra |= INTENT_TO_ADD;
            }
            output.extend_from_slice(&extra.to_be_bytes());
        }
        output.extend_from_slice(entry.path);
        output.resize(start + entry_size(entry.path.len(), extended, kind)?, 0);
        offset += 1;
    }
    Ok(output)
}

#[test]
fn extension_signatures_require_an_uppercase_initial() {
    let mut index = [0u8; 40];
    index[..8].copy_from_slice(b"DIRC\0\0\0\x02");
    for first in 0..=255 {
        index[12] = first;
        let result = decode(&index, HashKind::Sha1);
        if first.is_ascii_uppercase() {
            assert!(result.is_ok());
        } else {
            assert!(matches!(
                result,
                Err(KernelError::UnsupportedIndexExtension)
            ));
        }
    }
}

#[cfg(test)]
mod span_tests {
    use super::*;

    #[test]
    fn entry_spans_match_wide_arithmetic() {
        for fixed in [0, 1, 62, 64, 74, 76, u64::MAX - 8, u64::MAX - 7, u64::MAX] {
            let room = u64::MAX - fixed;
            for path in (0..=16)
                .chain(room.saturating_sub(16)..=room)
                .chain([u64::MAX])
            {
                let bytes = u128::from(fixed) + u128::from(path) + 1;
                let expected = u64::try_from(bytes.next_multiple_of(8)).unwrap_or(0);
                assert_eq!(
                    checked_entry_span(fixed, path),
                    expected,
                    "{fixed} + {path}"
                );
            }
        }
        assert_eq!(
            entry_size(usize::MAX, true, HashKind::Sha256),
            Err(KernelError::Overflow)
        );
    }

    #[test]
    fn padded_entries_round_trip() -> Result<(), KernelError> {
        for oid in [Oid::Sha1([1; 20]), Oid::Sha256([2; 32])] {
            let kind = oid.kind();
            for (version, extended) in [
                (Version::V2, false),
                (Version::V3, false),
                (Version::V3, true),
            ] {
                let fixed = 42 + kind.byte_len() + 2 * usize::from(extended);
                for len in (1..=8).chain(4094..=4096) {
                    let path = alloc::vec![b'x'; len];
                    let mut stat = [0; STAT_WORDS];
                    stat[6] = 0o100644;
                    let entry = Entry {
                        stat,
                        oid,
                        stage: 0,
                        assume_valid: true,
                        skip_worktree: extended,
                        intent_to_add: false,
                        path: &path,
                    };
                    let mut bytes = encode_body(&[entry], version, kind)?;
                    let span = (fixed + len + 1).next_multiple_of(8);
                    assert_eq!(bytes.len(), HEADER_LEN + span);
                    assert!(bytes[HEADER_LEN + fixed + len..].iter().all(|&b| b == 0));
                    bytes.extend_from_slice(oid.as_bytes());
                    assert_eq!(decode(&bytes, kind)?.entries, [entry]);
                    // For long names changing the terminator can extend
                    // the path. Only corrupt bytes known to be padding.
                    let padding = fixed + len + usize::from(len >= 4095);
                    for i in padding..span {
                        bytes[HEADER_LEN + i] = 1;
                        assert_eq!(decode(&bytes, kind), Err(KernelError::InvalidIndexEntry));
                        bytes[HEADER_LEN + i] = 0;
                    }
                }
            }
        }
        Ok(())
    }
}
