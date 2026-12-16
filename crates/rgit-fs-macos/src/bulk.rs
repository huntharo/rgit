//! Decode Darwin's packed directory attributes without casting records.

use std::io;
use std::num::NonZeroU32;
use std::os::fd::{AsRawFd, BorrowedFd};
use std::ptr;

const GEN: u32 = libc::ATTR_CMN_GEN_COUNT;
const COMMON: u32 = libc::ATTR_CMN_RETURNED_ATTRS
    | libc::ATTR_CMN_NAME
    | libc::ATTR_CMN_DEVID
    | libc::ATTR_CMN_OBJTYPE
    | libc::ATTR_CMN_MODTIME
    | libc::ATTR_CMN_CHGTIME
    | libc::ATTR_CMN_ACCESSMASK
    | GEN
    | libc::ATTR_CMN_FILEID;
const SIZE: u32 = libc::ATTR_FILE_DATALENGTH;

#[derive(Debug)]
pub struct DirectoryEntry {
    pub name: Vec<u8>,
    pub object_type: u32,
    pub device: i32,
    pub file_id: u64,
    pub size: Option<u64>,
    pub mode: u32,
    pub mtime: (i64, u32),
    pub ctime: (i64, u32),
    pub generation: Option<NonZeroU32>,
}

impl DirectoryEntry {
    pub fn is_regular(&self) -> bool {
        // Darwin SDK sys/vnode.h: VNON, VREG, VDIR, ...
        self.object_type == 1
    }
}

#[repr(align(8))]
struct Buffer([u8; 32 * 1024]);

/// Enumerate an APFS directory using its open read descriptor. Consumes the
/// directory stream starting at the current offset. Callers should supply
/// an independent open description positioned at the beginning.
///
/// Incomplete entries supply no evidence. A malformed record, read error,
/// or a directory exceeding the caller's entry budget invalidates the scan.
pub fn read_directory(
    dir: BorrowedFd<'_>,
    limit: usize,
) -> io::Result<Option<Vec<DirectoryEntry>>> {
    if !super::is_apfs(dir)? {
        return Ok(None);
    }
    let mut attrs = libc::attrlist {
        bitmapcount: libc::ATTR_BIT_MAP_COUNT,
        reserved: 0,
        commonattr: COMMON,
        volattr: 0,
        dirattr: 0,
        fileattr: SIZE,
        forkattr: 0,
    };
    let mut buffer = Buffer([0; 32 * 1024]);
    let mut entries = Vec::new();
    let mut remaining = limit;
    loop {
        // SAFETY: The descriptor stays borrowed. Both pointers reference
        // initialized, writable storage of the alignment and length required
        // by the Darwin ABI. No record is read outside this buffer.
        let count = unsafe {
            libc::getattrlistbulk(
                dir.as_raw_fd(),
                ptr::from_mut(&mut attrs).cast(),
                buffer.0.as_mut_ptr().cast(),
                buffer.0.len(),
                u64::from(libc::FSOPT_ATTR_CMN_EXTENDED),
            )
        };
        if count == 0 {
            return Ok(Some(entries));
        }
        let count = usize::try_from(count).map_err(|_| io::Error::last_os_error())?;
        let Some(budget) = remaining.checked_sub(count) else {
            return Ok(None);
        };
        remaining = budget;
        let mut rest = buffer.0.as_slice();
        for _ in 0..count {
            let length = u32::from_ne_bytes(*rest.first_chunk().ok_or_else(malformed)?) as usize;
            if length < 24 || !length.is_multiple_of(8) {
                return Err(malformed());
            }
            let (record, next) = rest.split_at_checked(length).ok_or_else(malformed)?;
            rest = next;
            // A caller may use this as a complete directory listing. Never
            // turn an unavailable name or attribute into an absent file.
            entries.push(decode(record).ok_or_else(malformed)?);
        }
    }
}

fn malformed() -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidData,
        "malformed Darwin directory attributes",
    )
}

fn decode(record: &[u8]) -> Option<DirectoryEntry> {
    let mut fields = record.get(4..)?;
    let common = u32::from_ne_bytes(take(&mut fields)?);
    let vol = u32::from_ne_bytes(take(&mut fields)?);
    let dir = u32::from_ne_bytes(take(&mut fields)?);
    let file = u32::from_ne_bytes(take(&mut fields)?);
    let fork = u32::from_ne_bytes(take(&mut fields)?);
    if common | GEN != COMMON || [vol, dir, fork] != [0; 3] || !matches!(file, 0 | SIZE) {
        return None;
    }
    // attrreference offsets are relative to the reference itself, at byte 24.
    let offset = i32::from_ne_bytes(take(&mut fields)?);
    let length = u32::from_ne_bytes(take(&mut fields)?) as usize;
    let device = i32::from_ne_bytes(take(&mut fields)?);
    let object_type = u32::from_ne_bytes(take(&mut fields)?);
    let mtime = time(&mut fields)?;
    let ctime = time(&mut fields)?;
    let mode = u32::from_ne_bytes(take(&mut fields)?);
    let generation = if common & GEN != 0 {
        NonZeroU32::new(u32::from_ne_bytes(take(&mut fields)?))
    } else {
        None
    };
    let file_id = u64::from_ne_bytes(take(&mut fields)?);
    let size = if file == SIZE {
        Some(u64::try_from(i64::from_ne_bytes(take(&mut fields)?)).ok()?)
    } else {
        None
    };
    let start = 24usize.checked_add(usize::try_from(offset).ok()?)?;
    if start < record.len() - fields.len() {
        return None;
    }
    let name = record
        .get(start..start.checked_add(length)?)?
        .strip_suffix(&[0])?;
    if name.is_empty() || name == b"." || name == b".." || name.contains(&0) || name.contains(&b'/')
    {
        return None;
    }
    Some(DirectoryEntry {
        name: name.to_vec(),
        object_type,
        device,
        file_id,
        size,
        mode,
        mtime,
        ctime,
        generation,
    })
}

fn take<const N: usize>(fields: &mut &[u8]) -> Option<[u8; N]> {
    let (field, rest) = fields.split_first_chunk()?;
    *fields = rest;
    Some(*field)
}

fn time(fields: &mut &[u8]) -> Option<(i64, u32)> {
    let seconds = i64::from_ne_bytes(take(fields)?);
    let nanos = u32::try_from(i64::from_ne_bytes(take(fields)?)).ok()?;
    (nanos < 1_000_000_000).then_some((seconds, nanos))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn incomplete_or_malformed_fields_supply_no_evidence() {
        let mut record = Vec::new();
        for word in [104u32, COMMON, 0, 0, SIZE, 0, 72, 3, 17, 1] {
            record.extend_from_slice(&word.to_ne_bytes());
        }
        for word in [123i64, 456, 789, 321] {
            record.extend_from_slice(&word.to_ne_bytes());
        }
        record.extend_from_slice(&0o755u32.to_ne_bytes());
        record.extend_from_slice(&3u32.to_ne_bytes());
        record.extend_from_slice(&42u64.to_ne_bytes());
        record.extend_from_slice(&99i64.to_ne_bytes());
        record.extend_from_slice(b"f\xff\0\0\0\0\0\0");
        assert_eq!(record.len(), 104);
        let entry = decode(&record);
        assert!(entry.is_some_and(|entry| {
            entry.name == b"f\xff"
                && entry.file_id == 42
                && entry.size == Some(99)
                && entry.generation == NonZeroU32::new(3)
        }));
        for end in 0..99 {
            assert!(decode(&record[..end]).is_none(), "truncated at {end}");
        }
        for (offset, invalid) in [
            (4, COMMON & !libc::ATTR_CMN_FILEID),
            (8, 1),
            (24, u32::MAX),
            (24, 0),
            (28, u32::MAX),
        ] {
            let mut invalid_record = record.clone();
            invalid_record[offset..offset + 4].copy_from_slice(&invalid.to_ne_bytes());
            assert!(
                decode(&invalid_record).is_none(),
                "invalid field at {offset}"
            );
        }
    }
}
