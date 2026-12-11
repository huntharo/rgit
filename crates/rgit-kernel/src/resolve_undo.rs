//! The index `REUC` (resolve-undo) extension payload.
//!
//! Each record is a NUL-terminated path, three NUL-terminated ASCII octal
//! modes for stages 1 to 3 (`0` marks an absent stage), then one object ID
//! for each present stage in stage order. Records are kept sorted by path
//! bytes with at most one record per path; decoding accepts any order and
//! lets a later duplicate replace an earlier one.

use crate::oid::{HashKind, Oid};
use crate::{KernelError, buffer};
use alloc::vec::Vec;

/// Extension signature in the index file.
pub const SIGNATURE: [u8; 4] = *b"REUC";

/// Largest mode representable in the six octal digits Git writes.
const MAX_MODE: u32 = 0o777_777;

/// One resolved conflict: the stage 1 (base), 2 (ours) and 3 (theirs)
/// entries that were removed from the index when the path was resolved.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Record {
    pub path: Vec<u8>,
    pub stages: [Option<(u32, Oid)>; 3],
}

impl Record {
    /// True when no stage is present; such a record is never stored.
    pub fn is_empty(&self) -> bool {
        self.stages[0].is_none() && self.stages[1].is_none() && self.stages[2].is_none()
    }
}

fn take<'a>(bytes: &mut &'a [u8], length: usize) -> Result<&'a [u8], KernelError> {
    let (head, tail) = bytes
        .split_at_checked(length)
        .ok_or(KernelError::Truncated)?;
    *bytes = tail;
    Ok(head)
}

/// A NUL ends each path or mode field in a resolve-undo record.
pub fn field_terminator(byte: u8) -> bool {
    byte == 0
}

/// A resolve-undo mode is written with ASCII octal digits.
pub fn mode_digit(byte: u8) -> bool {
    // The eight octal digits share the upper five ASCII bits.
    byte & 0xf8 == b'0'
}

fn field<'a>(bytes: &mut &'a [u8]) -> Result<&'a [u8], KernelError> {
    let mut end = 0;
    while end < bytes.len() && !field_terminator(bytes[end]) {
        end += 1;
    }
    if end == bytes.len() {
        return Err(KernelError::Truncated);
    }
    let value = take(bytes, end)?;
    take(bytes, 1)?;
    Ok(value)
}

fn octal(text: &[u8]) -> Result<u32, KernelError> {
    if text.is_empty() {
        return Err(KernelError::InvalidIndexEntry);
    }
    let mut value: u32 = 0;
    let mut index = 0;
    while index < text.len() {
        let digit = text[index];
        if !mode_digit(digit) {
            return Err(KernelError::InvalidIndexEntry);
        }
        value = value
            .checked_mul(8)
            .and_then(|value| value.checked_add(u32::from(digit - b'0')))
            .filter(|&value| value <= MAX_MODE)
            .ok_or(KernelError::InvalidIndexEntry)?;
        index += 1;
    }
    Ok(value)
}

/// Insert or replace one record, keeping the list sorted by path.
pub fn upsert(records: &mut Vec<Record>, record: Record) {
    match records.binary_search_by(|probe| probe.path.as_slice().cmp(&record.path)) {
        Ok(position) => records[position] = record,
        Err(position) => records.insert(position, record),
    }
}

/// Remove and return the record for `path`, if any.
pub fn take_record(records: &mut Vec<Record>, path: &[u8]) -> Option<Record> {
    records
        .binary_search_by(|probe| probe.path.as_slice().cmp(path))
        .ok()
        .map(|position| records.remove(position))
}

/// Decode an extension payload (without its signature and size header).
pub fn decode(mut bytes: &[u8], kind: HashKind) -> Result<Vec<Record>, KernelError> {
    let mut records: Vec<Record> = Vec::new();
    while !bytes.is_empty() {
        let path = field(&mut bytes)?;
        if path.is_empty() {
            return Err(KernelError::InvalidPath);
        }
        let mut modes = [0u32; 3];
        for mode in &mut modes {
            *mode = octal(field(&mut bytes)?)?;
        }
        let mut stages = [None; 3];
        for (slot, mode) in stages.iter_mut().zip(modes) {
            if mode != 0 {
                *slot = Some((
                    mode,
                    Oid::from_bytes(kind, take(&mut bytes, kind.byte_len())?)?,
                ));
            }
        }
        let mut owned = buffer(path.len())?;
        owned.extend_from_slice(path);
        let record = Record {
            path: owned,
            stages,
        };
        if record.is_empty() {
            return Err(KernelError::InvalidIndexEntry);
        }
        upsert(&mut records, record);
    }
    Ok(records)
}

fn push_octal(output: &mut Vec<u8>, mut value: u32) {
    let mut digits = [0u8; 11];
    let mut position = digits.len();
    loop {
        position -= 1;
        digits[position] = b'0' + (value % 8) as u8;
        value /= 8;
        if value == 0 {
            break;
        }
    }
    output.extend_from_slice(&digits[position..]);
}

/// Encode sorted, unique, non-empty records as an extension payload. The
/// caller frames it with [`SIGNATURE`] and a big-endian size.
pub fn encode(records: &[Record], kind: HashKind) -> Result<Vec<u8>, KernelError> {
    let mut output = Vec::new();
    let mut index = 0;
    while index < records.len() {
        let record = &records[index];
        if record.path.is_empty() || record.path.contains(&0) {
            return Err(KernelError::InvalidPath);
        }
        if record.is_empty() || (index > 0 && records[index - 1].path >= record.path) {
            return Err(KernelError::InvalidIndexOrder);
        }
        output.extend_from_slice(&record.path);
        output.push(0);
        for stage in &record.stages {
            match stage {
                Some((mode, _)) if *mode == 0 || *mode > MAX_MODE => {
                    return Err(KernelError::InvalidIndexEntry);
                }
                Some((mode, _)) => push_octal(&mut output, *mode),
                None => output.push(b'0'),
            }
            output.push(0);
        }
        for (_, oid) in record.stages.iter().flatten() {
            if oid.kind() != kind {
                return Err(KernelError::InvalidOid);
            }
            output.extend_from_slice(oid.as_bytes());
        }
        index += 1;
    }
    Ok(output)
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::vec;

    fn oid(kind: HashKind, fill: u8) -> Oid {
        let bytes = vec![fill; kind.byte_len()];
        match Oid::from_bytes(kind, &bytes) {
            Ok(oid) => oid,
            Err(error) => panic!("fixture oid: {error:?}"),
        }
    }

    /// A deterministic generator keeps the property sweep dependency-free.
    struct Lcg(u64);

    impl Lcg {
        fn next(&mut self) -> u64 {
            self.0 = self
                .0
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1_442_695_040_888_963_407);
            self.0 >> 33
        }
    }

    #[test]
    fn git_layout_round_trips_including_absent_stages() -> Result<(), KernelError> {
        let kind = HashKind::Sha1;
        let records = vec![
            Record {
                path: b"f".to_vec(),
                stages: [
                    Some((0o100644, oid(kind, 1))),
                    Some((0o100644, oid(kind, 2))),
                    Some((0o100755, oid(kind, 3))),
                ],
            },
            Record {
                path: b"n".to_vec(),
                stages: [
                    None,
                    Some((0o100644, oid(kind, 4))),
                    Some((0o120000, oid(kind, 5))),
                ],
            },
        ];
        let bytes = encode(&records, kind)?;
        let mut expected = b"f\x00100644\x00100644\x00100755\0".to_vec();
        for fill in 1..=3 {
            expected.extend_from_slice(oid(kind, fill).as_bytes());
        }
        expected.extend_from_slice(b"n\x000\x00100644\x00120000\0");
        for fill in 4..=5 {
            expected.extend_from_slice(oid(kind, fill).as_bytes());
        }
        assert_eq!(bytes, expected);
        assert_eq!(decode(&bytes, kind)?, records);
        Ok(())
    }

    #[test]
    fn seeded_records_round_trip_on_both_hashes() -> Result<(), KernelError> {
        let modes = [0o100644, 0o100755, 0o120000, 0o160000];
        for kind in [HashKind::Sha1, HashKind::Sha256] {
            let mut rng = Lcg(0x5eed_0460);
            for _ in 0..64 {
                let mut records = Vec::new();
                for _ in 0..(rng.next() % 6) {
                    let mut path = Vec::new();
                    for _ in 0..=(rng.next() % 5) {
                        path.push(b"ab/\xffz"[(rng.next() % 5) as usize]);
                    }
                    let mut stages = [None; 3];
                    for stage in &mut stages {
                        if !rng.next().is_multiple_of(3) {
                            *stage = Some((
                                modes[(rng.next() % 4) as usize],
                                oid(kind, rng.next() as u8),
                            ));
                        }
                    }
                    if stages.iter().all(Option::is_none) {
                        stages[1] = Some((0o100644, oid(kind, 7)));
                    }
                    upsert(&mut records, Record { path, stages });
                }
                let bytes = encode(&records, kind)?;
                assert_eq!(decode(&bytes, kind)?, records);
            }
        }
        Ok(())
    }

    #[test]
    fn malformed_payloads_are_typed_errors() {
        let kind = HashKind::Sha1;
        let id = oid(kind, 9);
        let mut valid = b"p\x000\x000\x00100644\0".to_vec();
        valid.extend_from_slice(id.as_bytes());
        assert!(decode(&valid, kind).is_ok());
        for cut in 0..valid.len() {
            assert!(
                decode(&valid[..cut], kind).is_err() || cut == 0,
                "prefix {cut}"
            );
        }
        assert_eq!(
            decode(b"\x000\x000\x000\0", kind),
            Err(KernelError::InvalidPath)
        );
        assert_eq!(
            decode(b"p\x000\x000\x000\0", kind),
            Err(KernelError::InvalidIndexEntry)
        );
        assert_eq!(
            decode(b"p\x000\x000\x0089\0", kind),
            Err(KernelError::InvalidIndexEntry)
        );
        assert_eq!(
            decode(b"p\x000\x000\x0010000000\0", kind),
            Err(KernelError::InvalidIndexEntry)
        );
        let unsorted = [
            Record {
                path: b"b".to_vec(),
                stages: [None, Some((0o100644, id)), None],
            },
            Record {
                path: b"a".to_vec(),
                stages: [None, Some((0o100644, id)), None],
            },
        ];
        assert_eq!(encode(&unsorted, kind), Err(KernelError::InvalidIndexOrder));
        assert_eq!(
            encode(&unsorted[..1], HashKind::Sha256),
            Err(KernelError::InvalidOid)
        );
    }

    #[test]
    fn later_duplicates_replace_earlier_records() -> Result<(), KernelError> {
        let kind = HashKind::Sha1;
        let mut bytes = b"p\x000\x000\x00100644\0".to_vec();
        bytes.extend_from_slice(oid(kind, 1).as_bytes());
        bytes.extend_from_slice(b"p\x000\x00100755\x000\0");
        bytes.extend_from_slice(oid(kind, 2).as_bytes());
        let records = decode(&bytes, kind)?;
        assert_eq!(records.len(), 1);
        assert_eq!(
            records[0].stages,
            [None, Some((0o100755, oid(kind, 2))), None]
        );
        Ok(())
    }

    #[test]
    fn upsert_and_take_keep_paths_sorted() {
        let kind = HashKind::Sha1;
        let mut records = Vec::new();
        for path in [b"m".as_slice(), b"a", b"z", b"m"] {
            upsert(
                &mut records,
                Record {
                    path: path.to_vec(),
                    stages: [None, Some((0o100644, oid(kind, path[0]))), None],
                },
            );
        }
        let paths: Vec<_> = records.iter().map(|record| record.path.clone()).collect();
        assert_eq!(paths, [b"a".to_vec(), b"m".to_vec(), b"z".to_vec()]);
        assert!(take_record(&mut records, b"m").is_some());
        assert!(take_record(&mut records, b"m").is_none());
        assert_eq!(records.len(), 2);
    }
}
