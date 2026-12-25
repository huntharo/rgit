use super::*;
use std::io::{Read, Write};

#[test]
fn created_directories_are_owned_by_the_current_user() -> io::Result<()> {
    let temp = tempfile::tempdir()?;
    let root = Directory::open_root(temp.path())?;
    assert!(root.owned_by_current_user()?);
    let child = OsStr::new("child");
    root.create_dir(child)?;
    assert!(root.open_dir(child)?.owned_by_current_user()?);
    Ok(())
}

#[test]
fn validates_one_native_leaf() {
    for bad in ["", ".", "..", "a/b", "a\\b", "a:stream", "a\0b", "C:foo"] {
        assert!(leaf(OsStr::new(bad)).is_err(), "{bad:?}");
    }
    assert_eq!(
        leaf(&OsString::from_wide(&[0xd800])).ok(),
        Some(vec![0xd800])
    );
}

#[test]
fn namespace_retries_stop_on_success_and_preserve_permanent_errors() -> io::Result<()> {
    for code in [
        ERROR_ACCESS_DENIED,
        ERROR_SHARING_VIOLATION,
        ERROR_DELETE_PENDING,
    ] {
        let mut attempts = 0;
        retry_namespace(
            || {
                attempts += 1;
                if attempts == 1 {
                    Err(io::Error::from_raw_os_error(code as i32))
                } else {
                    Ok(())
                }
            },
            namespace_busy,
        )?;
        assert_eq!(attempts, 2);
        assert_eq!(
            deletion_deferred(&io::Error::from_raw_os_error(code as i32)),
            code != ERROR_ACCESS_DENIED
        );
    }
    for (code, limit) in [(ERROR_ACCESS_DENIED, 9), (ERROR_FILE_EXISTS, 1)] {
        let mut attempts = 0;
        let result = retry_namespace(
            || {
                attempts += 1;
                Err::<(), _>(io::Error::from_raw_os_error(code as i32))
            },
            namespace_busy,
        );
        assert_eq!(
            result.err().and_then(|error| error.raw_os_error()),
            Some(code as i32)
        );
        assert_eq!(attempts, limit);
    }
    assert!(nt_result(STATUS_DELETE_PENDING).is_err_and(|error| deletion_pending(&error)));
    Ok(())
}

#[test]
fn relative_operations_preserve_identity_and_no_replace() -> io::Result<()> {
    let temp = tempfile::tempdir()?;
    let root = Directory::open_root(temp.path())?;
    root.create_dir(OsStr::new("sub"))?;
    let dest = root.open_dir(OsStr::new("sub"))?;
    assert!(dest.names()?.is_empty());
    let source_name = OsStr::new("source");
    let target_name = OsStr::new("target");
    let (mut source, created) = root.open_entry(source_name, Open::Create)?;
    assert!(created);
    source.write_all(b"original")?;
    let id = file_id(&source)?;
    drop(source);

    dest.link(&root, source_name, target_name)?;
    let (mut target, _) = dest.open_entry(target_name, Open::Read)?;
    assert_eq!(file_id(&target)?, id);
    let mut content = Vec::new();
    target.read_to_end(&mut content)?;
    assert_eq!(content, b"original");
    assert_eq!(
        dest.link(&root, source_name, target_name)
            .err()
            .map(|error| error.kind()),
        Some(io::ErrorKind::AlreadyExists),
    );

    let lock = root.create_lock(OsStr::new("target.lock"))?;
    let our_id = file_id(lock.file())?;
    assert_ne!(our_id, id);
    assert_eq!(
        dest.rename(&lock, target_name, RenameMode::New)
            .err()
            .map(|error| error.kind()),
        Some(io::ErrorKind::AlreadyExists),
    );
    dest.rename(&lock, target_name, RenameMode::Replace)?;
    let (published, _) = dest.open_entry(target_name, Open::Metadata)?;
    assert_eq!(file_id(&published)?, our_id);
    assert_eq!(file_id(&target)?, id);
    assert_eq!(dest.names()?, [OsStr::new("target")]);
    assert_eq!(dest.names()?, [OsStr::new("target")]);
    delete(lock.file())?;
    drop(lock);
    drop(published);
    assert!(dest.names()?.is_empty());

    let source = root.open_rename_source(source_name)?;
    dest.rename(&source, target_name, RenameMode::New)?;
    assert_eq!(dest.names()?, [OsStr::new("target")]);
    Ok(())
}

#[test]
fn deleting_readonly_temporary_preserves_the_published_link() -> io::Result<()> {
    let temp = tempfile::tempdir()?;
    let dir = Directory::open_root(temp.path())?;
    let source_name = OsStr::new("temporary");
    let published_name = OsStr::new("published");
    let (mut file, _) = dir.open_entry(source_name, Open::Create)?;
    file.write_all(b"object")?;
    file.sync_all()?;
    let mut permissions = file.metadata()?.permissions();
    permissions.set_readonly(true);
    file.set_permissions(permissions)?;
    drop(file);

    dir.link(&dir, source_name, published_name)?;
    let (file, _) = dir.open_entry(source_name, Open::Delete)?;
    delete(&file)?;
    drop(file);
    assert_eq!(dir.names()?, [published_name]);
    assert!(
        std::fs::metadata(temp.path().join(published_name))?
            .permissions()
            .readonly()
    );
    assert_eq!(std::fs::read(temp.path().join(published_name))?, b"object");
    Ok(())
}

#[test]
fn monitor_pipe_exchanges_bytes_and_bounds_a_silent_peer() -> io::Result<()> {
    use windows_sys::Win32::System::Pipes::{
        ConnectNamedPipe, CreateNamedPipeW, PIPE_NOWAIT, PIPE_REJECT_REMOTE_CLIENTS,
    };

    let fixture = tempfile::tempdir()?;
    let mut name = monitor_pipe_name(fixture.path())?;
    name.push(0);
    // SAFETY: name is NUL-terminated and the default security attributes
    // apply to this fixture-owned local pipe.
    let raw = unsafe {
        CreateNamedPipeW(
            name.as_ptr(),
            PIPE_ACCESS_DUPLEX | FILE_FLAG_FIRST_PIPE_INSTANCE,
            PIPE_NOWAIT | PIPE_REJECT_REMOTE_CLIENTS,
            1,
            4096,
            4096,
            0,
            null(),
        )
    };
    if raw == INVALID_HANDLE_VALUE {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: the successful call transferred ownership of the pipe handle.
    let mut server = unsafe { File::from_raw_handle(raw) };
    let mut stream = MonitorPipe::open(fixture.path(), Duration::from_secs(1))?;
    // SAFETY: server owns an open non-overlapped pipe and both ends are live.
    if unsafe { ConnectNamedPipe(server.as_raw_handle(), null_mut()) } == 0 {
        let error = io::Error::last_os_error();
        if error.raw_os_error() != Some(ERROR_PIPE_CONNECTED as i32) {
            return Err(error);
        }
    }
    stream.write_all(b"000500000")?;
    let mut request = [0; 9];
    server.read_exact(&mut request)?;
    assert_eq!(&request, b"000500000");
    server.write_all(b"000ctoken\0/\x000000")?;
    let mut reply = [0; 16];
    stream.read_exact(&mut reply)?;
    assert_eq!(&reply, b"000ctoken\0/\x000000");
    stream.end = std::time::Instant::now() + Duration::from_millis(25);
    assert_eq!(
        stream.read(&mut [0]).err().map(|error| error.kind()),
        Some(io::ErrorKind::TimedOut)
    );
    drop(server);
    stream.end = std::time::Instant::now() + Duration::from_secs(1);
    assert_eq!(stream.read(&mut [0])?, 0, "closed peer must report EOF");
    assert_eq!(stream.read(&mut [])?, 0, "zero-length read is a fast no-op");
    assert_eq!(stream.write(&[])?, 0, "zero-length write is a fast no-op");
    stream.flush()?;
    Ok(())
}

#[test]
fn open_entry_modes_replace_readonly_and_directory_enumeration_boundaries() -> io::Result<()> {
    let temp = tempfile::tempdir()?;
    let root = Directory::open_root(temp.path())?;
    let name = OsStr::new("log.txt");

    // Append creates when missing and appends on subsequent opens.
    let (mut f1, created) = root.open_entry(name, Open::Append)?;
    assert!(created);
    f1.write_all(b"first\n")?;
    drop(f1);
    let (mut f2, created) = root.open_entry(name, Open::Append)?;
    assert!(!created);
    f2.write_all(b"second\n")?;
    drop(f2);
    let (mut reader, _) = root.open_entry(name, Open::Read)?;
    let mut text = Vec::new();
    reader.read_to_end(&mut text)?;
    assert_eq!(text, b"first\nsecond\n");
    assert_eq!(kind(&reader)?, Kind::File);
    drop(reader);

    // Create fails with AlreadyExists; open_dir fails on regular file.
    assert_eq!(
        root.open_entry(name, Open::Create).err().map(|e| e.kind()),
        Some(io::ErrorKind::AlreadyExists)
    );
    assert!(root.open_dir(name).is_err());

    // ReplaceReadOnly atomically replaces a read-only target.
    let mut perms = std::fs::metadata(temp.path().join(name))?.permissions();
    perms.set_readonly(true);
    std::fs::set_permissions(temp.path().join(name), perms)?;
    let lock = root.create_lock(OsStr::new("log.txt.lock"))?;
    lock.file().write_all(b"replaced\n")?;
    root.rename(&lock, name, RenameMode::ReplaceReadOnly)?;
    drop(lock);
    assert_eq!(std::fs::read(temp.path().join(name))?, b"replaced\n");

    // Hard-linking a directory is refused with InvalidInput.
    root.create_dir(OsStr::new("subdir"))?;
    let sub = root.open_dir(OsStr::new("subdir"))?;
    assert_eq!(
        root.link(&root, OsStr::new("subdir"), OsStr::new("subdir-link"))
            .err()
            .map(|e| e.kind()),
        Some(io::ErrorKind::InvalidInput)
    );
    assert_ne!(root.identity()?, sub.identity()?);

    // Multi-buffer enumeration (> 16 KiB FILE_FULL_DIR_INFO) returns every entry cleanly.
    for i in 0..320u32 {
        let entry = format!("entry-{i:04}-padding-name");
        let (file, created) = sub.open_entry(OsStr::new(&entry), Open::Create)?;
        assert!(created);
        drop(file);
    }
    let listed = sub.names()?;
    assert_eq!(listed.len(), 320);

    // Reading a non-symlink entry with read_symlink returns an error.
    assert!(read_symlink(&root, name).is_err());
    Ok(())
}
