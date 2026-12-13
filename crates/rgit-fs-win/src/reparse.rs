use std::ffi::{OsStr, OsString};
use std::io;
use std::os::windows::ffi::OsStringExt;
use std::os::windows::io::AsRawHandle;
use std::ptr::{null, null_mut};

use windows_sys::Win32::System::IO::DeviceIoControl;
use windows_sys::Win32::System::Ioctl::FSCTL_GET_REPARSE_POINT;

use super::{Directory, IO_REPARSE_TAG_SYMLINK, Open, win_result};

const MAX_REPARSE_BYTES: usize = 16 * 1024;
const SYMLINK_HEADER: usize = 20;

pub fn read_symlink(directory: &Directory, name: &OsStr) -> io::Result<OsString> {
    let (file, _) = directory.open_entry(name, Open::Metadata)?;
    let mut buffer = [0_u8; MAX_REPARSE_BYTES];
    let mut bytes = 0;
    // SAFETY: The handle was opened synchronously by Directory. The output
    // and byte count remain writable for the call, and there is no input.
    win_result(unsafe {
        DeviceIoControl(
            file.as_raw_handle(),
            FSCTL_GET_REPARSE_POINT,
            null(),
            0,
            buffer.as_mut_ptr().cast(),
            buffer.len() as u32,
            &mut bytes,
            null_mut(),
        )
    })?;
    let malformed = || io::Error::new(io::ErrorKind::InvalidData, "invalid symlink reparse data");
    let data = buffer
        .get(..bytes as usize)
        .filter(|data| data.len() >= SYMLINK_HEADER)
        .ok_or_else(malformed)?;
    if data[..4] != IO_REPARSE_TAG_SYMLINK.to_le_bytes() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "not a Windows symbolic link",
        ));
    }
    let word = |at| u16::from_le_bytes([data[at], data[at + 1]]) as usize;
    let (offset, len) = if word(14) == 0 {
        (word(8), word(10))
    } else {
        (word(12), word(14))
    };
    let path = data
        .get(SYMLINK_HEADER..8 + word(4))
        .and_then(|path| path.get(offset..offset + len))
        .filter(|_| offset.is_multiple_of(2) && len.is_multiple_of(2) && len > 0)
        .ok_or_else(malformed)?;
    let wide: Vec<_> = path
        .as_chunks::<2>()
        .0
        .iter()
        .map(|&pair| u16::from_le_bytes(pair))
        .collect();
    // If there is no print name, convert the absolute NT substitute prefix
    // to its equivalent Win32 verbatim prefix (including verbatim UNC).
    let nt_prefix = [92, 63, 63, 92];
    if word(14) == 0 && wide.starts_with(&nt_prefix) {
        let mut verbatim = vec![92, 92, 63, 92];
        verbatim.extend_from_slice(&wide[nt_prefix.len()..]);
        return Ok(OsString::from_wide(&verbatim));
    }
    Ok(OsString::from_wide(&wide))
}
