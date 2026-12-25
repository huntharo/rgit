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
    use std::fs::{self, File};
    use std::io::Write;
    use std::os::fd::AsFd;
    use std::os::unix::fs::{MetadataExt, symlink};

    struct RecordSpec<'a> {
        common: u32,
        file_attr: u32,
        obj_type: u32,
        mtime: (i64, i64),
        ctime: (i64, i64),
        generation: Option<u32>,
        size: Option<i64>,
        raw_name: &'a [u8],
    }

    fn make_record(spec: RecordSpec<'_>) -> Vec<u8> {
        let mut body = Vec::new();
        body.extend_from_slice(&spec.common.to_ne_bytes());
        body.extend_from_slice(&0u32.to_ne_bytes()); // vol
        body.extend_from_slice(&0u32.to_ne_bytes()); // dir
        body.extend_from_slice(&spec.file_attr.to_ne_bytes());
        body.extend_from_slice(&0u32.to_ne_bytes()); // fork
        // Placeholder for attrreference (offset, len) at byte 24..32 of record.
        let ref_pos = body.len();
        body.extend_from_slice(&0i32.to_ne_bytes());
        body.extend_from_slice(&(spec.raw_name.len() as u32).to_ne_bytes());
        body.extend_from_slice(&17i32.to_ne_bytes()); // device
        body.extend_from_slice(&spec.obj_type.to_ne_bytes());
        body.extend_from_slice(&spec.mtime.0.to_ne_bytes());
        body.extend_from_slice(&spec.mtime.1.to_ne_bytes());
        body.extend_from_slice(&spec.ctime.0.to_ne_bytes());
        body.extend_from_slice(&spec.ctime.1.to_ne_bytes());
        body.extend_from_slice(&0o755u32.to_ne_bytes()); // mode
        if let Some(g) = spec.generation {
            body.extend_from_slice(&g.to_ne_bytes());
        }
        body.extend_from_slice(&42u64.to_ne_bytes()); // file_id
        if let Some(s) = spec.size {
            body.extend_from_slice(&s.to_ne_bytes());
        }
        let name_rel = (body.len() - ref_pos) as i32;
        body[ref_pos..ref_pos + 4].copy_from_slice(&name_rel.to_ne_bytes());
        body.extend_from_slice(spec.raw_name);
        while !(4 + body.len()).is_multiple_of(8) {
            body.push(0);
        }
        let total = (4 + body.len()) as u32;
        let mut record = Vec::with_capacity(total as usize);
        record.extend_from_slice(&total.to_ne_bytes());
        record.extend_from_slice(&body);
        record
    }

    #[test]
    fn incomplete_or_malformed_fields_supply_no_evidence() {
        let record = make_record(RecordSpec {
            common: COMMON,
            file_attr: SIZE,
            obj_type: 1,
            mtime: (123, 456),
            ctime: (789, 321),
            generation: Some(3),
            size: Some(99),
            raw_name: b"f\xff\0",
        });
        assert_eq!(record.len(), 104);
        let entry = decode(&record);
        assert!(entry.is_some_and(|entry| {
            entry.name == b"f\xff"
                && entry.is_regular()
                && entry.file_id == 42
                && entry.size == Some(99)
                && entry.mtime == (123, 456)
                && entry.ctime == (789, 321)
                && entry.generation == NonZeroU32::new(3)
        }));
        for end in 0..99 {
            assert!(decode(&record[..end]).is_none(), "truncated at {end}");
        }
        for (offset, invalid) in [
            (4, COMMON & !libc::ATTR_CMN_FILEID),
            (8, 1),
            (12, 1),
            (16, 1),
            (20, 1),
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

    #[test]
    fn decode_handles_optional_generation_directories_and_rejects_bad_names_and_timestamps() {
        // Directory without ATTR_FILE_DATALENGTH and without ATTR_CMN_GEN_COUNT.
        let dir_rec = make_record(RecordSpec {
            common: COMMON & !GEN,
            file_attr: 0,
            obj_type: 2,
            mtime: (10, 0),
            ctime: (20, 999_999_999),
            generation: None,
            size: None,
            raw_name: b"sub\0",
        });
        let dir = decode(&dir_rec);
        assert!(dir.is_some_and(|e| {
            e.name == b"sub"
                && !e.is_regular()
                && e.size.is_none()
                && e.generation.is_none()
                && e.ctime == (20, 999_999_999)
        }));

        // Zero generation decodes to None.
        let zero_gen = make_record(RecordSpec {
            common: COMMON,
            file_attr: SIZE,
            obj_type: 1,
            mtime: (1, 0),
            ctime: (1, 0),
            generation: Some(0),
            size: Some(0),
            raw_name: b"a\0",
        });
        assert!(decode(&zero_gen).is_some_and(|e| e.generation.is_none() && e.size == Some(0)));

        // Negative file size is rejected.
        let neg_size = make_record(RecordSpec {
            common: COMMON,
            file_attr: SIZE,
            obj_type: 1,
            mtime: (1, 0),
            ctime: (1, 0),
            generation: Some(1),
            size: Some(-1),
            raw_name: b"a\0",
        });
        assert!(decode(&neg_size).is_none());

        // Invalid nanoseconds (< 0 or >= 1e9) are rejected.
        for bad_nsec in [-1i64, 1_000_000_000i64] {
            let bad_mtime = make_record(RecordSpec {
                common: COMMON,
                file_attr: SIZE,
                obj_type: 1,
                mtime: (1, bad_nsec),
                ctime: (1, 0),
                generation: Some(1),
                size: Some(1),
                raw_name: b"a\0",
            });
            assert!(decode(&bad_mtime).is_none(), "mtime nsec {bad_nsec}");
            let bad_ctime = make_record(RecordSpec {
                common: COMMON,
                file_attr: SIZE,
                obj_type: 1,
                mtime: (1, 0),
                ctime: (1, bad_nsec),
                generation: Some(1),
                size: Some(1),
                raw_name: b"a\0",
            });
            assert!(decode(&bad_ctime).is_none(), "ctime nsec {bad_nsec}");
        }

        // Forbidden names: empty, `.`, `..`, interior NUL, slash, or missing NUL terminator.
        for bad_name in [
            b"\0".as_slice(),
            b".\0",
            b"..\0",
            b"a\0b\0",
            b"a/b\0",
            b"no-nul",
        ] {
            let rec = make_record(RecordSpec {
                common: COMMON,
                file_attr: SIZE,
                obj_type: 1,
                mtime: (1, 0),
                ctime: (1, 0),
                generation: Some(1),
                size: Some(1),
                raw_name: bad_name,
            });
            assert!(decode(&rec).is_none(), "bad name {bad_name:?}");
        }
    }

    #[test]
    fn read_directory_enumerates_apfs_entries_and_enforces_entry_budget() -> io::Result<()> {
        let dir_path = std::env::temp_dir().join(format!(
            "rgit-fs-macos-bulk-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |d| d.as_nanos())
        ));
        fs::create_dir(&dir_path)?;
        let res = (|| -> io::Result<()> {
            let root_fd = File::open(&dir_path)?;
            if !super::super::is_apfs(root_fd.as_fd())? {
                return Ok(());
            }
            // Empty directory yields Some([]).
            let empty = read_directory(root_fd.as_fd(), 16)?;
            assert!(empty.is_some_and(|v| v.is_empty()));

            // Populate with regular file, subdirectory, and symlink.
            let file_path = dir_path.join("alpha.txt");
            let mut f = File::create(&file_path)?;
            f.write_all(b"hello apfs")?;
            f.sync_all()?;
            drop(f);
            fs::create_dir(dir_path.join("nested"))?;
            symlink("alpha.txt", dir_path.join("link"))?;

            let fd_full = File::open(&dir_path)?;
            let Some(entries) = read_directory(fd_full.as_fd(), 16)? else {
                panic!("expected APFS bulk directory listing");
            };
            assert_eq!(entries.len(), 3);
            let alpha = entries.iter().find(|e| e.name == b"alpha.txt");
            let meta = fs::symlink_metadata(&file_path)?;
            assert!(alpha.is_some_and(|e| {
                e.is_regular()
                    && e.size == Some(10)
                    && e.file_id == meta.ino()
                    && e.generation.is_some()
            }));
            assert!(
                entries
                    .iter()
                    .any(|e| e.name == b"nested" && !e.is_regular())
            );
            assert!(entries.iter().any(|e| e.name == b"link" && !e.is_regular()));

            // Exceeding the entry budget returns Ok(None).
            let fd_capped = File::open(&dir_path)?;
            assert!(read_directory(fd_capped.as_fd(), 2)?.is_none());
            let fd_zero = File::open(&dir_path)?;
            assert!(read_directory(fd_zero.as_fd(), 0)?.is_none());
            Ok(())
        })();
        let _ = fs::remove_dir_all(&dir_path);
        res
    }
}
