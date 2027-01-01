//! The Windows syscall boundary for rgit's anchored filesystem backend.
//! Each relative operation accepts one validated UTF-16 leaf and a held
//! directory. Only opening the policy root accepts a path.

#[cfg_attr(not(windows), allow(dead_code))]
mod pure;

pub use pure::Kind;

#[cfg(windows)]
mod reparse;
#[cfg(windows)]
pub use reparse::read_symlink;

#[cfg(windows)]
use std::ffi::{OsStr, OsString};
#[cfg(windows)]
use std::fs::{File, OpenOptions};
#[cfg(windows)]
use std::io;
#[cfg(windows)]
use std::mem::{offset_of, size_of};
#[cfg(windows)]
use std::os::windows::ffi::{OsStrExt, OsStringExt};
#[cfg(windows)]
use std::os::windows::fs::OpenOptionsExt;
#[cfg(windows)]
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
#[cfg(windows)]
use std::path::Path;
#[cfg(windows)]
use std::ptr::{null, null_mut};
#[cfg(windows)]
use std::sync::Mutex;
#[cfg(windows)]
use std::time::Duration;

#[cfg(windows)]
use windows_sys::Wdk::Foundation::OBJECT_ATTRIBUTES;
#[cfg(windows)]
use windows_sys::Wdk::Storage::FileSystem::*;
#[cfg(windows)]
use windows_sys::Win32::Foundation::*;
#[cfg(windows)]
use windows_sys::Win32::Storage::FileSystem::*;
#[cfg(windows)]
use windows_sys::Win32::System::IO::IO_STATUS_BLOCK;
#[cfg(windows)]
use windows_sys::Win32::System::SystemServices::IO_REPARSE_TAG_SYMLINK;
#[cfg(windows)]
use windows_sys::Win32::System::WindowsProgramming::{
    FILE_CREATED, FILE_RENAME_FLAG_POSIX_SEMANTICS, FILE_RENAME_FLAG_REPLACE_IF_EXISTS,
};

#[cfg(windows)]
use pure::MAX_LEAF;

#[cfg(windows)]
const _: () = {
    assert!(pure::FILE_ATTRIBUTE_DIRECTORY == FILE_ATTRIBUTE_DIRECTORY);
    assert!(pure::FILE_ATTRIBUTE_REPARSE_POINT == FILE_ATTRIBUTE_REPARSE_POINT);
    assert!(pure::IO_REPARSE_TAG_SYMLINK == IO_REPARSE_TAG_SYMLINK);
    assert!(pure::ERROR_INVALID_FUNCTION == ERROR_INVALID_FUNCTION);
    assert!(pure::ERROR_ACCESS_DENIED == ERROR_ACCESS_DENIED);
    assert!(pure::ERROR_SHARING_VIOLATION == ERROR_SHARING_VIOLATION);
    assert!(pure::ERROR_NOT_SUPPORTED == ERROR_NOT_SUPPORTED);
    assert!(pure::ERROR_INVALID_PARAMETER == ERROR_INVALID_PARAMETER);
    assert!(pure::ERROR_BROKEN_PIPE == ERROR_BROKEN_PIPE);
    assert!(pure::ERROR_CALL_NOT_IMPLEMENTED == ERROR_CALL_NOT_IMPLEMENTED);
    assert!(pure::ERROR_INVALID_LEVEL == ERROR_INVALID_LEVEL);
    assert!(pure::ERROR_NO_DATA == ERROR_NO_DATA);
    assert!(pure::ERROR_DELETE_PENDING == ERROR_DELETE_PENDING);
};

#[cfg(windows)]
const SHARE_ALL: u32 = FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE;
#[cfg(windows)]
const DIRECTORY_ACCESS: u32 =
    FILE_LIST_DIRECTORY | FILE_TRAVERSE | FILE_READ_ATTRIBUTES | READ_CONTROL;
// FileRenameInformationEx uses the same flag values as FILE_RENAME_INFO.
#[cfg(windows)]
const IGNORE_READONLY_ATTRIBUTE: u32 = 0x0000_0040;

#[cfg(windows)]
pub struct Directory {
    file: File,
    enumeration: Mutex<()>,
}

/// Source opened synchronously with DELETE access.
#[cfg(windows)]
pub struct RenameSource(File);

#[cfg(windows)]
impl RenameSource {
    pub fn file(&self) -> &File {
        &self.0
    }
}

#[cfg(windows)]
#[derive(Clone, Copy)]
pub enum Open {
    Metadata,
    Read,
    Create,
    Append,
    Delete,
}

#[cfg(windows)]
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum RenameMode {
    New,
    Replace,
    /// Permit atomic replacement of a read-only generated file.
    ReplaceReadOnly,
}

#[cfg(windows)]
impl Directory {
    pub fn open_root(path: &Path) -> io::Result<Self> {
        let file = OpenOptions::new()
            .access_mode(DIRECTORY_ACCESS | SYNCHRONIZE)
            .custom_flags(FILE_FLAG_BACKUP_SEMANTICS)
            .share_mode(SHARE_ALL)
            .open(path)?;
        directory(file)
    }

    pub fn open_dir(&self, name: &OsStr) -> io::Result<Self> {
        directory(
            self.open_relative(
                name,
                DIRECTORY_ACCESS,
                SHARE_ALL,
                FILE_OPEN,
                FILE_DIRECTORY_FILE,
            )?
            .0,
        )
    }

    pub fn create_dir(&self, name: &OsStr) -> io::Result<()> {
        self.open_relative(
            name,
            DIRECTORY_ACCESS,
            SHARE_ALL,
            FILE_CREATE,
            FILE_DIRECTORY_FILE,
        )?;
        Ok(())
    }

    pub fn open_entry(&self, name: &OsStr, action: Open) -> io::Result<(File, bool)> {
        let (access, share, disposition, options) = match action {
            Open::Metadata => (0, SHARE_ALL, FILE_OPEN, 0),
            Open::Read => (FILE_GENERIC_READ, SHARE_ALL, FILE_OPEN, 0),
            Open::Create => (
                FILE_GENERIC_WRITE,
                SHARE_ALL,
                FILE_CREATE,
                FILE_NON_DIRECTORY_FILE,
            ),
            Open::Append => (
                FILE_GENERIC_WRITE & !FILE_WRITE_DATA,
                SHARE_ALL,
                FILE_OPEN_IF,
                FILE_NON_DIRECTORY_FILE,
            ),
            Open::Delete => (DELETE | FILE_READ_ATTRIBUTES, SHARE_ALL, FILE_OPEN, 0),
        };
        self.open_relative(
            name,
            access | FILE_READ_ATTRIBUTES,
            share,
            disposition,
            options,
        )
    }

    pub fn open_rename_source(&self, name: &OsStr) -> io::Result<RenameSource> {
        self.open_entry(name, Open::Delete)
            .map(|(file, _)| RenameSource(file))
    }

    pub fn create_lock(&self, name: &OsStr) -> io::Result<RenameSource> {
        self.open_relative(
            name,
            FILE_GENERIC_WRITE | DELETE,
            FILE_SHARE_READ | FILE_SHARE_WRITE,
            FILE_CREATE,
            FILE_NON_DIRECTORY_FILE,
        )
        .map(|(file, _)| RenameSource(file))
    }

    fn open_relative(
        &self,
        name: &OsStr,
        access: u32,
        share: u32,
        disposition: u32,
        options: u32,
    ) -> io::Result<(File, bool)> {
        let name = leaf(name)?;
        let bytes = (name.len() * size_of::<u16>()) as u16;
        let mut name = UNICODE_STRING {
            Length: bytes,
            MaximumLength: bytes,
            Buffer: name.as_ptr().cast_mut(),
        };
        let attributes = OBJECT_ATTRIBUTES {
            Length: size_of::<OBJECT_ATTRIBUTES>() as u32,
            RootDirectory: self.file.as_raw_handle(),
            ObjectName: &mut name,
            Attributes: OBJ_CASE_INSENSITIVE,
            SecurityDescriptor: null_mut(),
            SecurityQualityOfService: null_mut(),
        };
        let mut handle = null_mut();
        let mut result = IO_STATUS_BLOCK::default();
        // SAFETY: The single-component name, attributes, held directory and
        // output parameters are valid for this synchronous call. The name is
        // counted and NtCreateFile only reads it. No optional buffers are passed.
        let status = unsafe {
            NtCreateFile(
                &mut handle,
                access | SYNCHRONIZE,
                &attributes,
                &mut result,
                null(),
                FILE_ATTRIBUTE_NORMAL,
                share,
                disposition,
                options | FILE_OPEN_REPARSE_POINT | FILE_SYNCHRONOUS_IO_NONALERT,
                null(),
                0,
            )
        };
        nt_result(status)?;
        // SAFETY: A successful NtCreateFile returned a new owned handle.
        let file = unsafe { OwnedHandle::from_raw_handle(handle) };
        Ok((
            File::from(file),
            result.Information == FILE_CREATED as usize,
        ))
    }

    pub fn identity(&self) -> io::Result<(u64, u128)> {
        file_id(&self.file)
    }

    pub fn owned_by_current_user(&self) -> io::Result<bool> {
        use windows_sys::Win32::Security::{
            EqualSid, GetKernelObjectSecurity, GetSecurityDescriptorOwner, GetTokenInformation,
            OWNER_SECURITY_INFORMATION, TOKEN_OWNER, TOKEN_USER, TokenOwner, TokenUser,
        };

        // Aligned storage for an owner-only self-relative descriptor and a
        // TOKEN_USER and TOKEN_OWNER, each with one SID (at most 68 bytes).
        let mut descriptor = [0_usize; 32];
        let mut token_user = [0_usize; 32];
        let mut token_owner = [0_usize; 32];
        let process_token = (-4_isize) as HANDLE;
        let mut length = 0;
        let mut owner = null_mut();
        let mut defaulted = 0;
        // SAFETY: The held directory was opened with READ_CONTROL. The queries
        // receive aligned, writable buffers with their full sizes. -4 is the
        // read-only current process token pseudohandle. On success the returned
        // SID pointers live in those buffers through EqualSid.
        unsafe {
            if GetKernelObjectSecurity(
                self.file.as_raw_handle(),
                OWNER_SECURITY_INFORMATION,
                descriptor.as_mut_ptr().cast(),
                size_of_val(&descriptor) as u32,
                &mut length,
            ) == 0
                || GetSecurityDescriptorOwner(
                    descriptor.as_mut_ptr().cast(),
                    &mut owner,
                    &mut defaulted,
                ) == 0
                || GetTokenInformation(
                    process_token,
                    TokenUser,
                    token_user.as_mut_ptr().cast(),
                    size_of_val(&token_user) as u32,
                    &mut length,
                ) == 0
                || GetTokenInformation(
                    process_token,
                    TokenOwner,
                    token_owner.as_mut_ptr().cast(),
                    size_of_val(&token_owner) as u32,
                    &mut length,
                ) == 0
            {
                return Err(io::Error::last_os_error());
            }
            let user = &*token_user.as_ptr().cast::<TOKEN_USER>();
            let default_owner = &*token_owner.as_ptr().cast::<TOKEN_OWNER>();
            Ok(!owner.is_null()
                && (EqualSid(owner, user.User.Sid) != 0
                    || EqualSid(owner, default_owner.Owner) != 0))
        }
    }

    /// Rename the open source itself, holding the destination directory.
    pub fn rename(&self, source: &RenameSource, name: &OsStr, mode: RenameMode) -> io::Result<()> {
        let replacing = mode != RenameMode::New;
        let mut flags = if replacing {
            FILE_RENAME_FLAG_REPLACE_IF_EXISTS | FILE_RENAME_FLAG_POSIX_SEMANTICS
        } else {
            0
        };
        if mode == RenameMode::ReplaceReadOnly {
            // A Git-generated pack index may carry the read-only attribute.
            // Replace the name without modifying the old file's attributes.
            match self.open_entry(name, Open::Metadata) {
                Ok((target, _)) if target.metadata()?.permissions().readonly() => {
                    flags |= IGNORE_READONLY_ATTRIBUTE;
                }
                Ok(_) => {}
                Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                Err(error) => return Err(error),
            }
        }
        let (info, bytes) = NameInformation::new(self, name, flags)?;
        if replacing {
            // The preceding publisher may still have its deny-delete lock
            // handle open on the destination after renaming it into place.
            return retry_namespace(|| rename_entry(source, &info, bytes), namespace_busy);
        }
        rename_entry(source, &info, bytes)
    }

    /// Create a hard link without replacing an existing destination.
    pub fn link(&self, from: &Directory, source: &OsStr, name: &OsStr) -> io::Result<()> {
        let (source, _) = from.open_entry(source, Open::Metadata)?;
        if kind(&source)? != Kind::File {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "hard link source is not a regular file",
            ));
        }
        // The native information class is needed for hard links: Win32's
        // FILE_INFO_BY_HANDLE_CLASS has no link class. Zero flags means no replace.
        let (info, bytes) = NameInformation::new(self, name, 0)?;
        set_name(&source, &info, bytes, FileLinkInformationEx)
    }

    pub fn names(&self) -> io::Result<Vec<OsString>> {
        // The directory owns the enumeration cursor. Restart each scan and
        // serialize scans on this handle so callers get independent results.
        let _cursor = self
            .enumeration
            .lock()
            .map_err(|_| io::Error::other("directory enumeration lock poisoned"))?;
        #[repr(align(8))]
        struct Buffer([u8; 16 * 1024]);
        let mut buffer = Buffer([0; 16 * 1024]);
        let mut names = Vec::new();
        let mut class = FileFullDirectoryRestartInfo;
        loop {
            buffer.0.fill(0);
            // SAFETY: The handle is live and the output is writable, aligned,
            // and covers the declared size. Parsing below checks all offsets.
            let ok = unsafe {
                GetFileInformationByHandleEx(
                    self.file.as_raw_handle(),
                    class,
                    buffer.0.as_mut_ptr().cast(),
                    buffer.0.len() as u32,
                )
            };
            class = FileFullDirectoryInfo;
            match win_result(ok) {
                Ok(()) => directory_names(&buffer.0, &mut names)?,
                Err(error) if error.raw_os_error() == Some(ERROR_NO_MORE_FILES as i32) => {
                    return Ok(names);
                }
                Err(error) => return Err(error),
            }
        }
    }
}

#[cfg(windows)]
fn rename_entry(source: &RenameSource, info: &NameInformation, bytes: u32) -> io::Result<()> {
    // SAFETY: The source and destination handles stay alive. The aligned
    // input has the SDK layout with the counted UTF-16 tail inline.
    let ok = unsafe {
        SetFileInformationByHandle(
            source.0.as_raw_handle(),
            FileRenameInfoEx,
            std::ptr::from_ref(info).cast(),
            bytes,
        )
    };
    match win_result(ok) {
        // Some Win32 implementations reject RootDirectory on this class.
        // Issue that same operation to NT, with both handles still held.
        Err(error) if error.raw_os_error() == Some(ERROR_INVALID_PARAMETER as i32) => {
            set_name(&source.0, info, bytes, FileRenameInformationEx)
        }
        result => result,
    }
}

/// Windows reports these codes for transient namespace contention. Access
/// denied can also be a genuine denial and must survive exhausted retries.
#[cfg(windows)]
pub fn namespace_busy(error: &io::Error) -> bool {
    error
        .raw_os_error()
        .is_some_and(|code| pure::is_namespace_busy_code(code as u32))
}

/// Unlike access denied, these codes specifically indicate contention.
#[cfg(windows)]
pub fn deletion_deferred(error: &io::Error) -> bool {
    error
        .raw_os_error()
        .is_some_and(|code| pure::is_deletion_deferred_code(code as u32))
}

#[cfg(windows)]
pub fn deletion_pending(error: &io::Error) -> bool {
    error
        .raw_os_error()
        .is_some_and(|code| pure::is_deletion_pending_code(code as u32))
}

#[cfg(windows)]
pub fn retry_namespace<T, E>(
    operation: impl FnMut() -> Result<T, E>,
    busy: impl Fn(&E) -> bool,
) -> Result<T, E> {
    pure::retry_namespace_with_sleep(operation, busy, std::thread::sleep)
}

#[cfg(windows)]
fn set_name(
    source: &File,
    info: &NameInformation,
    bytes: u32,
    class: FILE_INFORMATION_CLASS,
) -> io::Result<()> {
    let mut result = IO_STATUS_BLOCK::default();
    // SAFETY: Both handles stay alive. Callers only pass source handles from
    // our synchronous NtCreateFile, with an aligned, SDK-layout input of the
    // declared size. The output is writable for the call.
    let status = unsafe {
        NtSetInformationFile(
            source.as_raw_handle(),
            &mut result,
            (info as *const NameInformation).cast(),
            bytes,
            class,
        )
    };
    nt_result(status)
}

#[cfg(windows)]
fn directory(file: File) -> io::Result<Directory> {
    if kind(&file)? == Kind::Directory {
        Ok(Directory {
            file,
            enumeration: Mutex::new(()),
        })
    } else {
        Err(io::Error::new(
            io::ErrorKind::NotADirectory,
            "expected a directory without a reparse point",
        ))
    }
}

#[cfg(windows)]
pub fn kind(file: &File) -> io::Result<Kind> {
    let mut info = FILE_ATTRIBUTE_TAG_INFO::default();
    // SAFETY: FileAttributeTagInfo writes one FILE_ATTRIBUTE_TAG_INFO to this
    // aligned output of the stated size. The borrowed handle stays valid.
    let ok = unsafe {
        GetFileInformationByHandleEx(
            file.as_raw_handle(),
            FileAttributeTagInfo,
            (&raw mut info).cast(),
            size_of::<FILE_ATTRIBUTE_TAG_INFO>() as u32,
        )
    };
    win_result(ok)?;
    Ok(pure::classify_kind(info.FileAttributes, info.ReparseTag))
}

#[cfg(windows)]
pub fn file_id(file: &File) -> io::Result<(u64, u128)> {
    let mut info = FILE_ID_INFO::default();
    // SAFETY: FileIdInfo writes one FILE_ID_INFO into the aligned output.
    // The handle remains borrowed throughout the call.
    let ok = unsafe {
        GetFileInformationByHandleEx(
            file.as_raw_handle(),
            FileIdInfo,
            (&raw mut info).cast(),
            size_of::<FILE_ID_INFO>() as u32,
        )
    };
    match win_result(ok) {
        Ok(()) if info.FileId.Identifier != [0; 16] => {
            return Ok((
                info.VolumeSerialNumber,
                u128::from_le_bytes(info.FileId.Identifier),
            ));
        }
        Ok(()) => {}
        Err(error) if unsupported(&error) => {}
        Err(error) => return Err(error),
    }
    let mut info = BY_HANDLE_FILE_INFORMATION::default();
    // SAFETY: The output is an aligned, writable BY_HANDLE_FILE_INFORMATION
    // and the borrowed handle is live.
    win_result(unsafe { GetFileInformationByHandle(file.as_raw_handle(), &mut info) })?;
    let index = (u64::from(info.nFileIndexHigh) << 32) | u64::from(info.nFileIndexLow);
    if index == 0 {
        return Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "filesystem returned no stable file ID",
        ));
    }
    Ok((u64::from(info.dwVolumeSerialNumber), u128::from(index)))
}

/// Delete the entry represented by this DELETE-access handle. No name is
/// re-opened and no other writer's replacement can be removed.
#[cfg(windows)]
pub fn delete(file: &File) -> io::Result<()> {
    // Loose-object temporaries are read-only and may already share their
    // attributes with the published hard link. Delete the selected name
    // without clearing the attribute on the shared file.
    let info = FILE_DISPOSITION_INFO_EX {
        Flags: FILE_DISPOSITION_FLAG_DELETE
            | FILE_DISPOSITION_FLAG_POSIX_SEMANTICS
            | FILE_DISPOSITION_FLAG_IGNORE_READONLY_ATTRIBUTE,
    };
    // SAFETY: The handle is live and the input is the aligned structure
    // required by FileDispositionInfoEx.
    let ok = unsafe {
        SetFileInformationByHandle(
            file.as_raw_handle(),
            FileDispositionInfoEx,
            (&raw const info).cast(),
            size_of::<FILE_DISPOSITION_INFO_EX>() as u32,
        )
    };
    win_result(ok)
}

#[cfg(windows)]
pub fn unsupported(error: &io::Error) -> bool {
    pure::is_unsupported_error(error.kind(), error.raw_os_error())
}

#[cfg(windows)]
pub(crate) fn win_result(ok: i32) -> io::Result<()> {
    if ok == 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(())
    }
}

#[cfg(windows)]
fn nt_result(status: NTSTATUS) -> io::Result<()> {
    if status == STATUS_DELETE_PENDING {
        // Preserve the specific failure across the NTSTATUS-to-Win32 boundary.
        Err(io::Error::from_raw_os_error(ERROR_DELETE_PENDING as i32))
    } else if status < 0 {
        // SAFETY: This conversion takes a scalar NTSTATUS and dereferences no pointers.
        Err(io::Error::from_raw_os_error(
            unsafe { RtlNtStatusToDosError(status) } as i32,
        ))
    } else {
        Ok(())
    }
}

#[cfg(windows)]
fn leaf(name: &OsStr) -> io::Result<Vec<u16>> {
    let name: Vec<u16> = name.encode_wide().collect();
    pure::validate_leaf_units(&name)?;
    Ok(name)
}

#[cfg(windows)]
#[repr(C)]
struct NameInformation {
    flags: u32,
    root: HANDLE,
    bytes: u32,
    name: [u16; MAX_LEAF + 1],
}

#[cfg(windows)]
const _: () = {
    assert!(offset_of!(NameInformation, root) == offset_of!(FILE_RENAME_INFO, RootDirectory));
    assert!(offset_of!(NameInformation, root) == offset_of!(FILE_LINK_INFORMATION, RootDirectory));
    assert!(
        offset_of!(NameInformation, root) == offset_of!(FILE_RENAME_INFORMATION, RootDirectory)
    );
    assert!(offset_of!(NameInformation, bytes) == offset_of!(FILE_RENAME_INFO, FileNameLength));
    assert!(
        offset_of!(NameInformation, bytes) == offset_of!(FILE_LINK_INFORMATION, FileNameLength)
    );
    assert!(offset_of!(NameInformation, name) == offset_of!(FILE_RENAME_INFO, FileName));
    assert!(offset_of!(NameInformation, name) == offset_of!(FILE_LINK_INFORMATION, FileName));
    assert!(offset_of!(NameInformation, name) == offset_of!(FILE_RENAME_INFORMATION, FileName));
};

#[cfg(windows)]
impl NameInformation {
    fn new(directory: &Directory, name: &OsStr, flags: u32) -> io::Result<(Self, u32)> {
        let leaf = leaf(name)?;
        let mut info = Self {
            flags,
            root: directory.file.as_raw_handle(),
            bytes: (leaf.len() * size_of::<u16>()) as u32,
            name: [0; MAX_LEAF + 1],
        };
        info.name[..leaf.len()].copy_from_slice(&leaf);
        let bytes = offset_of!(Self, name) + info.bytes as usize + size_of::<u16>();
        let bytes = bytes
            .max(size_of::<FILE_RENAME_INFO>())
            .max(size_of::<FILE_LINK_INFORMATION>());
        Ok((info, bytes as u32))
    }
}

#[cfg(windows)]
fn directory_names(buffer: &[u8], output: &mut Vec<OsString>) -> io::Result<()> {
    const NAME: usize = offset_of!(FILE_FULL_DIR_INFO, FileName);
    const LENGTH: usize = offset_of!(FILE_FULL_DIR_INFO, FileNameLength);
    for wide in pure::parse_directory_records(buffer, NAME, LENGTH)? {
        output.push(OsString::from_wide(&wide));
    }
    Ok(())
}

/// A bounded client of Git for Windows' byte-stream FSMonitor named pipe.
#[cfg(windows)]
pub struct MonitorPipe {
    file: File,
    end: std::time::Instant,
}

#[cfg(windows)]
impl MonitorPipe {
    pub fn open(git_dir: &Path, timeout: Duration) -> io::Result<Self> {
        use windows_sys::Win32::System::Pipes::{PIPE_NOWAIT, SetNamedPipeHandleState};

        let name = monitor_pipe_name(git_dir)?;
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .security_qos_flags(SECURITY_IDENTIFICATION)
            .open(OsString::from_wide(&name))?;
        // SAFETY: the owned pipe handle stays live, the mode pointer refers
        // to an initialized DWORD, and the optional pointers are null.
        if unsafe { SetNamedPipeHandleState(file.as_raw_handle(), &PIPE_NOWAIT, null(), null()) }
            == 0
        {
            return Err(io::Error::last_os_error());
        }
        Ok(Self {
            file,
            end: std::time::Instant::now() + timeout,
        })
    }

    fn ready(
        &mut self,
        mut operation: impl FnMut(&mut File) -> io::Result<Option<usize>>,
    ) -> io::Result<usize> {
        let file = &mut self.file;
        pure::poll_until_deadline(
            self.end,
            std::time::Instant::now,
            || operation(file),
            std::thread::sleep,
        )
    }
}

#[cfg(windows)]
fn monitor_pipe_name(git_dir: &Path) -> io::Result<Vec<u16>> {
    let canonical = std::fs::canonicalize(git_dir)?;
    let units: Vec<u16> = canonical.as_os_str().encode_wide().collect();
    pure::format_monitor_pipe_name(&units)
}

#[cfg(windows)]
impl io::Read for MonitorPipe {
    fn read(&mut self, bytes: &mut [u8]) -> io::Result<usize> {
        if bytes.is_empty() {
            return Ok(0);
        }
        self.ready(|file| {
            let len = bytes.len().min(u32::MAX as usize) as u32;
            let mut count = 0;
            // SAFETY: the owned handle is synchronous and remains live for the
            // call. The slice and count provide writable storage of the specified sizes.
            let success = unsafe {
                ReadFile(
                    file.as_raw_handle(),
                    bytes.as_mut_ptr(),
                    len,
                    &mut count,
                    null_mut(),
                )
            };
            // File::read folds both ERROR_NO_DATA and ERROR_BROKEN_PIPE into EOF.
            // Preserve the raw error for the retry loop and translate peer closure here.
            let last_error = (success == 0).then(io::Error::last_os_error);
            pure::classify_pipe_read(success != 0, count, last_error)
        })
    }
}

#[cfg(windows)]
impl io::Write for MonitorPipe {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        if bytes.is_empty() {
            return Ok(0);
        }
        // A nonblocking write can report success without writing bytes.
        self.ready(|file| io::Write::write(file, bytes).map(|count| (count != 0).then_some(count)))
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

#[cfg(all(test, windows))]
mod tests;

/// Local DNS hostname, independent of the caller's environment.
#[cfg(windows)]
pub fn hostname() -> Option<Vec<u8>> {
    use windows_sys::Win32::System::SystemInformation::{
        ComputerNameDnsHostname, GetComputerNameExW,
    };
    let mut buf = [0u16; 256];
    let mut len = buf.len() as u32;
    // SAFETY: len is the capacity in UTF-16 code units and both buffers are writable.
    if unsafe { GetComputerNameExW(ComputerNameDnsHostname, buf.as_mut_ptr(), &mut len) } == 0 {
        return None;
    }
    String::from_utf16(buf.get(..len as usize)?)
        .ok()
        .map(String::into_bytes)
}

/// Only a missing positive PID qualifies. Access denied and a handle to an
/// exited process are both inconclusive for pack-pin recovery.
#[cfg(windows)]
pub fn process_missing(pid: u32) -> bool {
    use windows_sys::Win32::System::Threading::{OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION};
    if pid == 0 {
        return false;
    }
    // SAFETY: scalar arguments request a non-inheritable query-only handle.
    let handle = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid) };
    if handle.is_null() {
        return io::Error::last_os_error().raw_os_error() == Some(ERROR_INVALID_PARAMETER as i32);
    }
    // SAFETY: OpenProcess returned a new non-null handle owned by this call.
    drop(unsafe { OwnedHandle::from_raw_handle(handle) });
    false
}

/// Free bytes available to the caller on the volume backing this held directory.
#[cfg(windows)]
impl Directory {
    pub fn available_space(&self) -> io::Result<u64> {
        let mut buf = vec![0u16; 512];
        loop {
            // SAFETY: `self.file` is an open directory handle and `buf` is writable for `buf.len()` UTF-16 units.
            let needed = unsafe {
                GetFinalPathNameByHandleW(
                    self.file.as_raw_handle(),
                    buf.as_mut_ptr(),
                    buf.len() as u32,
                    FILE_NAME_NORMALIZED | VOLUME_NAME_DOS,
                )
            };
            if needed == 0 {
                return Err(io::Error::last_os_error());
            }
            if (needed as usize) < buf.len() {
                buf.truncate(needed as usize + 1);
                buf[needed as usize] = 0;
                break;
            }
            buf.resize(needed as usize + 1, 0);
        }
        let mut free_bytes_available = 0u64;
        // SAFETY: `buf` is a NUL-terminated UTF-16 path resolved from the held directory handle and `free_bytes_available` is a writable u64.
        let ok = unsafe {
            GetDiskFreeSpaceExW(
                buf.as_ptr(),
                &mut free_bytes_available,
                null_mut(),
                null_mut(),
            )
        };
        if ok == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(free_bytes_available)
    }
}
