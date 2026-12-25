//! Filesystem observations over held descriptors. Keep the Linux FIEMAP
//! counterpart here alongside Darwin's extent probe so core stays safe Rust.
#[cfg(any(target_os = "linux", test))]
mod fiemap;
#[cfg(target_os = "linux")]
pub use fiemap::shares_blocks;

#[cfg(target_os = "macos")]
mod bulk;
#[cfg(target_os = "macos")]
mod clone;
#[cfg(target_os = "macos")]
pub use bulk::{DirectoryEntry, read_directory};
#[cfg(target_os = "macos")]
pub use clone::{set_checkout_metadata, shares_blocks};

#[cfg(target_os = "macos")]
use std::{
    io,
    mem::MaybeUninit,
    num::NonZeroU32,
    os::fd::{AsRawFd, BorrowedFd},
    ptr,
};

/// Whether the held descriptor belongs to an APFS volume.
#[cfg(target_os = "macos")]
pub fn is_apfs(file: BorrowedFd<'_>) -> io::Result<bool> {
    let mut info = MaybeUninit::<libc::statfs>::uninit();
    // SAFETY: The fd stays borrowed and the output pointer is aligned and
    // writable for the macOS statfs ABI. A successful call initializes it.
    let info = unsafe {
        if libc::fstatfs(file.as_raw_fd(), info.as_mut_ptr()) != 0 {
            return Err(io::Error::last_os_error());
        }
        info.assume_init()
    };
    Ok(info.f_fstypename.starts_with(&[
        b'a' as libc::c_char,
        b'p' as libc::c_char,
        b'f' as libc::c_char,
        b's' as libc::c_char,
        0,
    ]))
}

/// Read a write generation from an open APFS file without reading its bytes.
///
/// An absent attribute, zero, or a different filesystem yields `None`. An I/O
/// error is reported separately. The token is only comparable with a prior
/// token for the same filesystem object, taken when its bytes were verified.
#[cfg(target_os = "macos")]
pub fn write_generation(file: BorrowedFd<'_>) -> io::Result<Option<NonZeroU32>> {
    if !is_apfs(file)? {
        return Ok(None);
    }
    Ok(decode_generation(attributes(
        file,
        libc::ATTR_CMN_GEN_COUNT,
        0,
    )?))
}

/// Darwin ATTR_CMNEXT_PRIVATESIZE returns an off_t counting unshared bytes.
#[cfg(target_os = "macos")]
pub fn private_size(file: BorrowedFd<'_>) -> Option<u64> {
    const PRIVATE: u32 = 0x00000008;
    decode_private_size(attributes(file, 0, PRIVATE).ok()?)
}

#[cfg(target_os = "macos")]
fn decode_private_size(words: [u32; 8]) -> Option<u64> {
    const PRIVATE: u32 = 0x00000008;
    let [
        32,
        libc::ATTR_CMN_RETURNED_ATTRS,
        0,
        0,
        0,
        PRIVATE,
        low,
        high,
    ] = words
    else {
        return None;
    };
    Some(u64::from(low) | (u64::from(high) << 32))
}

#[cfg(target_os = "macos")]
fn attributes<const N: usize>(
    file: BorrowedFd<'_>,
    common: u32,
    fork: u32,
) -> io::Result<[u32; N]> {
    let mut attrs = libc::attrlist {
        bitmapcount: libc::ATTR_BIT_MAP_COUNT,
        reserved: 0,
        commonattr: libc::ATTR_CMN_RETURNED_ATTRS | common,
        volattr: 0,
        dirattr: 0,
        fileattr: 0,
        forkattr: fork,
    };
    // Length, five words of returned attribute masks, optional attribute.
    let mut result = [0u32; N];
    // SAFETY: The borrowed fd is live and both pointers refer to initialized
    // writable storage. The result buffer is aligned to Darwin's 4-byte
    // attribute packing and the supplied byte length bounds all writes.
    let status = unsafe {
        libc::fgetattrlist(
            file.as_raw_fd(),
            ptr::from_mut(&mut attrs).cast(),
            result.as_mut_ptr().cast(),
            size_of_val(&result),
            libc::FSOPT_ATTR_CMN_EXTENDED,
        )
    };
    if status != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(result)
}

#[cfg(target_os = "macos")]
fn decode_generation(result: [u32; 7]) -> Option<NonZeroU32> {
    let [length, common, volume, directory, file, fork, generation] = result;
    if length as usize != size_of_val(&result)
        || common != libc::ATTR_CMN_RETURNED_ATTRS | libc::ATTR_CMN_GEN_COUNT
        || [volume, directory, file, fork] != [0; 4]
    {
        return None;
    }
    NonZeroU32::new(generation)
}

#[cfg(all(test, target_os = "macos"))]
mod tests {
    use super::*;
    use std::fs::{File, OpenOptions};
    use std::io::Write;
    use std::os::fd::AsFd;

    #[test]
    fn missing_invalid_and_malformed_generations_are_unavailable() {
        let present = libc::ATTR_CMN_RETURNED_ATTRS | libc::ATTR_CMN_GEN_COUNT;
        assert_eq!(
            decode_generation([28, present, 0, 0, 0, 0, 8]),
            NonZeroU32::new(8)
        );
        for result in [
            [28, present, 0, 0, 0, 0, 0],
            [24, libc::ATTR_CMN_RETURNED_ATTRS, 0, 0, 0, 0, 8],
            [24, present, 0, 0, 0, 0, 8],
            [32, present, 0, 0, 0, 0, 8],
            [28, present, 1, 0, 0, 0, 8],
            [28, libc::ATTR_CMN_GEN_COUNT, 0, 0, 0, 0, 8],
        ] {
            assert_eq!(decode_generation(result), None, "{result:?}");
        }
    }

    #[test]
    fn private_size_decoder_reassembles_64_bit_off_t_and_rejects_malformed_headers() {
        const PRIVATE: u32 = 0x00000008;
        let ret = libc::ATTR_CMN_RETURNED_ATTRS;
        assert_eq!(
            decode_private_size([32, ret, 0, 0, 0, PRIVATE, 0x1234_5678, 0x0000_0009]),
            Some(0x0000_0009_1234_5678)
        );
        assert_eq!(
            decode_private_size([32, ret, 0, 0, 0, PRIVATE, 0, 0]),
            Some(0)
        );
        for bad in [
            [28, ret, 0, 0, 0, PRIVATE, 1, 0],
            [36, ret, 0, 0, 0, PRIVATE, 1, 0],
            [32, 0, 0, 0, 0, PRIVATE, 1, 0],
            [32, ret, 1, 0, 0, PRIVATE, 1, 0],
            [32, ret, 0, 1, 0, PRIVATE, 1, 0],
            [32, ret, 0, 0, 1, PRIVATE, 1, 0],
            [32, ret, 0, 0, 0, 0, 1, 0],
        ] {
            assert_eq!(decode_private_size(bad), None, "{bad:?}");
        }
    }

    #[test]
    fn apfs_write_generation_advances_on_write_and_descriptor_limit_is_positive() -> io::Result<()>
    {
        assert!(descriptor_limit() >= 16);
        let path = std::env::temp_dir().join(format!(
            "rgit-fs-macos-gen-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |d| d.as_nanos())
        ));
        let mut file = OpenOptions::new()
            .read(true)
            .write(true)
            .create_new(true)
            .open(&path)?;
        let res = (|| -> io::Result<()> {
            file.write_all(&[b'a'; 4096])?;
            file.sync_all()?;
            if !is_apfs(file.as_fd())? {
                return Ok(());
            }
            let gen1 = write_generation(file.as_fd())?;
            assert!(gen1.is_some());
            assert!(private_size(file.as_fd()).is_some_and(|n| n >= 4096));
            file.write_all(&[b'b'; 4096])?;
            file.sync_all()?;
            let gen2 = write_generation(file.as_fd())?;
            assert!(gen2.is_some());
            assert_ne!(gen1, gen2, "APFS write generation must advance after write");

            // A read-only handle on the same file observes the updated generation.
            let reader = File::open(&path)?;
            assert_eq!(write_generation(reader.as_fd())?, gen2);
            Ok(())
        })();
        let _ = std::fs::remove_file(&path);
        res
    }
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
mod snapshot;
#[cfg(any(target_os = "linux", target_os = "macos"))]
pub use snapshot::Snapshot;

/// Soft process limit used to budget concurrent readers and staged files.
#[cfg(any(target_os = "macos", target_os = "linux"))]
pub fn descriptor_limit() -> usize {
    let mut limit = std::mem::MaybeUninit::<libc::rlimit>::uninit();
    // SAFETY: getrlimit initializes the writable rlimit on success.
    unsafe {
        if libc::getrlimit(libc::RLIMIT_NOFILE, limit.as_mut_ptr()) != 0 {
            return 256;
        }
        usize::try_from(limit.assume_init().rlim_cur).unwrap_or(usize::MAX)
    }
}
