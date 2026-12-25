use std::ffi::{OsStr, OsString};
use std::io;
use std::os::windows::ffi::OsStringExt;
use std::os::windows::io::AsRawHandle;
use std::ptr::{null, null_mut};

use windows_sys::Win32::System::IO::DeviceIoControl;
use windows_sys::Win32::System::Ioctl::FSCTL_GET_REPARSE_POINT;

use super::{Directory, Open, pure, win_result};

const MAX_REPARSE_BYTES: usize = 16 * 1024;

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
    let data = buffer.get(..bytes as usize).ok_or_else(|| {
        io::Error::new(io::ErrorKind::InvalidData, "invalid symlink reparse data")
    })?;
    let wide = pure::parse_symlink_reparse_data(data)?;
    Ok(OsString::from_wide(&wide))
}
