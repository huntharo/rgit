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
