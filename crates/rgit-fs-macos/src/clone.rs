//! Darwin observations and metadata changes on held checkout descriptors.
use std::{
    io,
    os::fd::{AsRawFd, BorrowedFd},
    ptr,
    time::Duration,
};

/// Compare corresponding physical extents, stopping at the first shared
/// block. Bound the work on fragmented files. Holes and delayed allocations
/// have no device offset and cannot establish that the file is private.
pub fn shares_blocks(a: BorrowedFd<'_>, b: BorrowedFd<'_>, len: u64) -> io::Result<Option<bool>> {
    fn extent(fd: BorrowedFd<'_>, offset: i64, count: i64) -> io::Result<libc::log2phys> {
        let mut mapping = libc::log2phys {
            l2p_flags: 0,
            l2p_contigbytes: count,
            l2p_devoffset: offset,
        };
        // SAFETY: F_LOG2PHYS_EXT reads and writes one initialized Darwin
        // log2phys (packed to 4 bytes). The descriptor stays borrowed.
        if unsafe { libc::fcntl(fd.as_raw_fd(), libc::F_LOG2PHYS_EXT, &mut mapping) } == -1 {
            return Err(io::Error::last_os_error());
        }
        Ok(mapping)
    }
    let Ok(end) = i64::try_from(len) else {
        return Ok(None);
    };
    let mut offset = 0;
    let mut mapped = true;
    for _ in 0..8 {
        let left = extent(a, offset, end - offset)?;
        let right = extent(b, offset, end - offset)?;
        if left.l2p_devoffset < 0 || right.l2p_devoffset < 0 {
            mapped = false;
        } else if left.l2p_devoffset == right.l2p_devoffset {
            return Ok(Some(true));
        }
        let step = left.l2p_contigbytes.min(right.l2p_contigbytes);
        if step <= 0 {
            return Ok(None);
        }
        if step >= end - offset {
            return Ok(mapped.then_some(false));
        }
        offset += step;
    }
    Ok(None)
}

/// Repair a private checkout clone in one descriptor operation. Darwin
/// packs the requested fields in bitmap order at four-byte alignment.
pub fn set_checkout_metadata(fd: BorrowedFd<'_>, mode: u32, now: Duration) -> io::Result<()> {
    #[repr(C, packed(4))]
    struct Values {
        created: libc::timespec,
        modified: libc::timespec,
        accessed: libc::timespec,
        access_mask: u32,
    }
    let stamp = libc::timespec {
        tv_sec: now
            .as_secs()
            .try_into()
            .map_err(|_| io::ErrorKind::InvalidInput)?,
        tv_nsec: now.subsec_nanos().into(),
    };
    let mut values = Values {
        created: stamp,
        modified: stamp,
        accessed: stamp,
        access_mask: mode & 0o777,
    };
    let mut attrs = libc::attrlist {
        bitmapcount: libc::ATTR_BIT_MAP_COUNT,
        reserved: 0,
        commonattr: libc::ATTR_CMN_CRTIME
            | libc::ATTR_CMN_MODTIME
            | libc::ATTR_CMN_ACCTIME
            | libc::ATTR_CMN_ACCESSMASK,
        volattr: 0,
        dirattr: 0,
        fileattr: 0,
        forkattr: 0,
    };
    // SAFETY: The live fd and initialized buffers cover the exact fields
    // selected above. The kernel consumes the values during this call.
    let result = unsafe {
        libc::fsetattrlist(
            fd.as_raw_fd(),
            ptr::from_mut(&mut attrs).cast(),
            ptr::from_mut(&mut values).cast(),
            size_of_val(&values),
            0,
        )
    };
    if result != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs::{self, File, OpenOptions};
    use std::io::Write;
    use std::os::fd::AsFd;
    use std::os::unix::fs::MetadataExt;
    use std::process::Command;

    #[test]
    fn set_checkout_metadata_updates_mode_and_timestamps_and_rejects_overflow() -> io::Result<()> {
        let path = std::env::temp_dir().join(format!(
            "rgit-fs-macos-meta-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |d| d.as_nanos())
        ));
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create_new(true)
            .open(&path)?;
        let res = (|| -> io::Result<()> {
            let stamp = Duration::new(1_700_000_000, 123_456_789);
            set_checkout_metadata(file.as_fd(), 0o100755, stamp)?;
            let meta = file.metadata()?;
            assert_eq!(meta.mode() & 0o777, 0o755);
            assert_eq!(meta.mtime(), 1_700_000_000);
            assert_eq!(meta.mtime_nsec(), 123_456_789);
            assert_eq!(meta.atime(), 1_700_000_000);

            set_checkout_metadata(file.as_fd(), 0o644, Duration::new(1_700_000_100, 0))?;
            let meta2 = file.metadata()?;
            assert_eq!(meta2.mode() & 0o777, 0o644);
            assert_eq!(meta2.mtime(), 1_700_000_100);

            // Overflowing seconds beyond i64::MAX returns InvalidInput without calling fsetattrlist.
            assert_eq!(
                set_checkout_metadata(file.as_fd(), 0o644, Duration::from_secs(u64::MAX))
                    .err()
                    .map(|e| e.kind()),
                Some(io::ErrorKind::InvalidInput)
            );
            Ok(())
        })();
        let _ = fs::remove_file(&path);
        res
    }

    #[test]
    fn shares_blocks_detects_apfs_clones_distinct_files_and_length_overflow() -> io::Result<()> {
        let dir = std::env::temp_dir().join(format!(
            "rgit-fs-macos-clone-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |d| d.as_nanos())
        ));
        fs::create_dir(&dir)?;
        let res = (|| -> io::Result<()> {
            let a_path = dir.join("a.bin");
            let b_path = dir.join("b.bin");
            let c_path = dir.join("c.bin");
            let payload = vec![0x5a; 32 * 1024];
            let mut a = File::create(&a_path)?;
            a.write_all(&payload)?;
            a.sync_all()?;
            drop(a);

            let mut b = File::create(&b_path)?;
            b.write_all(&payload)?;
            b.sync_all()?;
            drop(b);

            let a_fd = File::open(&a_path)?;
            let b_fd = File::open(&b_path)?;
            // Length exceeding i64::MAX returns Ok(None).
            assert_eq!(shares_blocks(a_fd.as_fd(), b_fd.as_fd(), u64::MAX)?, None);

            if !super::super::is_apfs(a_fd.as_fd())? {
                return Ok(());
            }

            // A file always shares blocks with itself; two separately written files do not.
            assert_eq!(
                shares_blocks(a_fd.as_fd(), a_fd.as_fd(), payload.len() as u64)?,
                Some(true)
            );
            assert_eq!(
                shares_blocks(a_fd.as_fd(), b_fd.as_fd(), payload.len() as u64)?,
                Some(false)
            );

            // APFS clone (`cp -c`) shares physical extents until CoW rewrite breaks sharing.
            let status = Command::new("cp")
                .arg("-c")
                .arg(&a_path)
                .arg(&c_path)
                .status()?;
            if status.success() {
                let c_fd = File::open(&c_path)?;
                assert_eq!(
                    shares_blocks(a_fd.as_fd(), c_fd.as_fd(), payload.len() as u64)?,
                    Some(true)
                );
                assert_eq!(super::super::private_size(c_fd.as_fd()), Some(0));
                drop(c_fd);

                let mut c_write = OpenOptions::new().write(true).open(&c_path)?;
                c_write.write_all(&vec![0xa5; payload.len()])?;
                c_write.sync_all()?;
                let c_after = File::open(&c_path)?;
                assert_eq!(
                    shares_blocks(a_fd.as_fd(), c_after.as_fd(), payload.len() as u64)?,
                    Some(false)
                );
                assert!(
                    super::super::private_size(c_after.as_fd())
                        .is_some_and(|n| n >= payload.len() as u64)
                );
            }
            Ok(())
        })();
        let _ = fs::remove_dir_all(&dir);
        res
    }
}
