//! Filesystem observations over held descriptors. Keep the Linux FIEMAP
//! counterpart here alongside Darwin's extent probe so core stays safe Rust.
#[cfg(target_os = "linux")]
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
    let words: [u32; 8] = attributes(file, 0, PRIVATE).ok()?;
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
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
mod snapshot;
#[cfg(any(target_os = "linux", target_os = "macos"))]
pub use snapshot::Snapshot;

/// Keep a conservative descriptor allowance for up to eight checkout lanes,
/// including staged files, parent anchors and database readers.
#[cfg(target_os = "macos")]
pub fn checkout_batch() -> usize {
    let mut limit = MaybeUninit::<libc::rlimit>::uninit();
    // SAFETY: getrlimit initializes the writable rlimit on success.
    unsafe {
        if libc::getrlimit(libc::RLIMIT_NOFILE, limit.as_mut_ptr()) != 0 {
            return 16;
        }
        (limit.assume_init().rlim_cur as usize / 16).clamp(16, 512)
    }
}
