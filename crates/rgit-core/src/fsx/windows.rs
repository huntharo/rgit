//! Handle-relative Windows backend. Every NT open below the policy root
//! uses a single leaf with FILE_OPEN_REPARSE_POINT. A directory handle is
//! used for traversal only after its attributes rule out all reparse tags.

use std::ffi::OsString;
use std::fs::File;
use std::io;
use std::os::windows::ffi::OsStringExt;
use std::path::{Path, PathBuf};

use rgit_fs_win::{Directory, Open, RenameMode, RenameSource};

use super::{FileId, Kind, Meta, OpenRegular};
use crate::Error;

pub(crate) const HARDENING: super::Hardening = super::Hardening::Anchored;

pub(crate) struct Dir {
    held: Directory,
    path: PathBuf,
}

/// Decode the Windows native byte representation produced by
/// OsStr::as_encoded_bytes, including unpaired UTF-16 surrogates. Arbitrary
/// Git path bytes outside this encoding are rejected without a lossy lookup.
fn native(bytes: &[u8]) -> Result<OsString, Error> {
    let mut wide = Vec::with_capacity(bytes.len());
    let mut remaining = bytes;
    loop {
        match std::str::from_utf8(remaining) {
            Ok(text) => {
                wide.extend(text.encode_utf16());
                break;
            }
            Err(error) => {
                let (valid, invalid) = remaining.split_at(error.valid_up_to());
                let text =
                    std::str::from_utf8(valid).map_err(|_| Error::InvalidPath(bytes.to_vec()))?;
                wide.extend(text.encode_utf16());
                match invalid {
                    [0xed, second @ 0xa0..=0xbf, third @ 0x80..=0xbf, rest @ ..] => {
                        wide.push(
                            0xd000 | (u16::from(second & 0x3f) << 6) | u16::from(third & 0x3f),
                        );
                        remaining = rest;
                    }
                    _ => return Err(Error::InvalidPath(bytes.to_vec())),
                }
            }
        }
    }
    let name = OsString::from_wide(&wide);
    if name.as_encoded_bytes() != bytes {
        return Err(Error::InvalidPath(bytes.to_vec()));
    }
    Ok(name)
}

fn components(rel: &[u8]) -> Result<Vec<OsString>, Error> {
    rel.split(|&byte| byte == b'/')
        .map(|name| {
            if name.is_empty()
                || name == b"."
                || name == b".."
                || name.iter().any(|byte| matches!(byte, 0 | b'\\' | b':'))
            {
                return Err(Error::InvalidPath(rel.to_vec()));
            }
            native(name)
        })
        .collect()
}

struct Parent<'a> {
    root: &'a Directory,
    held: Option<Directory>,
    leaf: OsString,
    shown: PathBuf,
}

impl Parent<'_> {
    fn dir(&self) -> &Directory {
        self.held.as_ref().unwrap_or(self.root)
    }

    fn open(&self, mode: Open) -> io::Result<(File, bool)> {
        self.dir().open_entry(&self.leaf, mode)
    }

    fn mutation_error(&self, error: io::Error, operation: &'static str) -> Error {
        if error.kind() == io::ErrorKind::AlreadyExists {
            Error::AlreadyExists(self.shown.clone())
        } else if rgit_fs_win::unsupported(&error) {
            Error::UnsupportedCapability(operation)
        } else {
            Error::Io(error)
        }
    }
}

fn kind(file: &File) -> io::Result<Kind> {
    Ok(match rgit_fs_win::kind(file)? {
        rgit_fs_win::Kind::File => Kind::File { executable: false },
        rgit_fs_win::Kind::Directory => Kind::Dir,
        rgit_fs_win::Kind::Symlink => Kind::Symlink,
        rgit_fs_win::Kind::Other => Kind::Other,
    })
}

fn meta(file: &File) -> Result<Meta, Error> {
    let kind = kind(file)?;
    let metadata = file.metadata()?;
    let stamp = |time: io::Result<std::time::SystemTime>| {
        time.ok()
            .and_then(|time| time.duration_since(std::time::UNIX_EPOCH).ok())
            .map_or((0, 0), |since| {
                (
                    i64::try_from(since.as_secs()).unwrap_or(i64::MAX),
                    since.subsec_nanos(),
                )
            })
    };
    Ok(Meta {
        kind,
        len: metadata.len(),
        disk_bytes: metadata.len(),
        id: file_id(file)?,
        mtime: stamp(metadata.modified()),
        ctime: stamp(metadata.created()),
    })
}

impl Dir {
    pub(crate) fn open(path: &Path) -> Result<Self, Error> {
        Ok(Self {
            held: Directory::open_root(path)?,
            path: path.to_owned(),
        })
    }

    pub(crate) fn display_path(&self) -> &Path {
        &self.path
    }

    fn descend(&self, parts: &[OsString]) -> Result<Option<Directory>, Error> {
        let mut held = None;
        for name in parts {
            held = Some(held.as_ref().unwrap_or(&self.held).open_dir(name)?);
        }
        Ok(held)
    }

    fn parent(&self, rel: &[u8]) -> Result<Parent<'_>, Error> {
        let mut parts = components(rel)?;
        let shown = self.path.join(parts.iter().collect::<PathBuf>());
        let leaf = parts
            .pop()
            .ok_or_else(|| Error::InvalidPath(rel.to_vec()))?;
        Ok(Parent {
            root: &self.held,
            held: self.descend(&parts)?,
            leaf,
            shown,
        })
    }

    pub(crate) fn sub(&self, rel: &[u8]) -> Result<Self, Error> {
        let parent = self.parent(rel)?;
        Ok(Self {
            held: parent.dir().open_dir(&parent.leaf)?,
            path: parent.shown,
        })
    }

    pub(crate) fn lstat(&self, rel: &[u8]) -> Result<Option<Meta>, Error> {
        let opened = self
            .parent(rel)
            .and_then(|parent| Ok(parent.open(Open::Metadata)?.0));
        match opened {
            Ok(file) => meta(&file).map(Some),
            Err(Error::Io(error)) if error.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(error) => Err(error),
        }
    }

    pub(crate) fn open_observation(&self, rel: &[u8]) -> Result<(File, Meta), Error> {
        let (file, _) = self.parent(rel)?.open(Open::Read)?;
        let metadata = meta(&file)?;
        Ok((file, metadata))
    }

    pub(crate) fn open_read(&self, rel: &[u8]) -> Result<(File, Meta), Error> {
        let (file, metadata) = self.open_observation(rel)?;
        require_regular(metadata.kind)?;
        Ok((file, metadata))
    }

    pub(crate) fn open_regular(&self, rel: &[u8]) -> Result<OpenRegular, Error> {
        let parent = match self.parent(rel) {
            Ok(parent) => parent,
            Err(Error::Io(error)) if error.kind() == io::ErrorKind::NotFound => {
                return Ok(OpenRegular::Missing);
            }
            Err(error) => return Err(error),
        };
        match parent.open(Open::Read) {
            Ok((file, _)) => {
                let metadata = meta(&file)?;
                if matches!(metadata.kind, Kind::File { .. }) {
                    Ok(OpenRegular::File(file, metadata))
                } else {
                    Ok(OpenRegular::Other(metadata))
                }
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(OpenRegular::Missing),
            Err(error) => {
                super::record_lstat();
                match parent.open(Open::Metadata) {
                    Ok((file, _)) => {
                        let metadata = meta(&file)?;
                        if matches!(metadata.kind, Kind::File { .. }) {
                            Err(error.into())
                        } else {
                            Ok(OpenRegular::Other(metadata))
                        }
                    }
                    Err(stat_error) if stat_error.kind() == io::ErrorKind::NotFound => {
                        Ok(OpenRegular::Missing)
                    }
                    Err(_) => Err(error.into()),
                }
            }
        }
    }

    pub(crate) fn read_link(&self, rel: &[u8]) -> Result<Vec<u8>, Error> {
        let parent = self.parent(rel)?;
        let target = rgit_fs_win::read_symlink(parent.dir(), &parent.leaf)?;
        Ok(target.as_encoded_bytes().to_vec())
    }

    /// Directory self-metadata is used only by Unix-only callers.
    pub(crate) fn meta(&self) -> Result<Meta, Error> {
        Err(Error::UnsupportedCapability("held directory metadata"))
    }

    pub(crate) fn read_dir_types(&self, rel: &[u8]) -> Result<Vec<(Vec<u8>, Kind)>, Error> {
        self.read_dir(rel)
    }

    pub(crate) fn read_dir(&self, rel: &[u8]) -> Result<Vec<(Vec<u8>, Kind)>, Error> {
        let sub;
        let dir = if rel.is_empty() {
            &self.held
        } else {
            sub = self.sub(rel)?;
            &sub.held
        };
        let mut entries = Vec::new();
        for name in dir.names()? {
            match rgit_fs_win::retry_namespace(
                || dir.open_entry(&name, Open::Metadata),
                rgit_fs_win::namespace_busy,
            ) {
                Ok((file, _)) => entries.push((name.as_encoded_bytes().to_vec(), kind(&file)?)),
                Err(error)
                    if error.kind() == io::ErrorKind::NotFound
                        || rgit_fs_win::deletion_pending(&error) => {}
                Err(error) => return Err(error.into()),
            }
        }
        Ok(entries)
    }

    fn create(&self, rel: &[u8], mode: Open) -> Result<File, Error> {
        let parent = self.parent(rel)?;
        parent
            .open(mode)
            .map(|(file, _)| file)
            .map_err(|error| parent.mutation_error(error, "exclusive file creation"))
    }

    pub(crate) fn create_new(&self, rel: &[u8], _mode: u32) -> Result<File, Error> {
        self.create(rel, Open::Create)
    }

    pub(crate) fn create_lock(&self, rel: &[u8]) -> Result<RenameSource, Error> {
        let parent = self.parent(rel)?;
        rgit_fs_win::retry_namespace(
            || parent.dir().create_lock(&parent.leaf),
            rgit_fs_win::deletion_pending,
        )
        .map_err(|error| parent.mutation_error(error, "exclusive lock creation"))
    }

    pub(crate) fn mkdir(&self, rel: &[u8]) -> Result<bool, Error> {
        let parent = self.parent(rel)?;
        match parent.dir().create_dir(&parent.leaf) {
            Ok(()) => Ok(true),
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
                if kind(&parent.open(Open::Metadata)?.0)? == Kind::Dir {
                    Ok(false)
                } else {
                    Err(Error::AlreadyExists(parent.shown))
                }
            }
            Err(error) => Err(error.into()),
        }
    }

    pub(crate) fn rename_noreplace(&self, from: &[u8], to: &[u8]) -> Result<(), Error> {
        self.rename_to(from, self, to)
    }

    pub(crate) fn rename_to(&self, from: &[u8], target: &Self, to: &[u8]) -> Result<(), Error> {
        let from = self.parent(from)?;
        let source = from.dir().open_rename_source(&from.leaf)?;
        if !matches!(kind(source.file())?, Kind::Dir | Kind::File { .. }) {
            return Err(Error::UnsupportedCapability(
                "rename of a Windows reparse point",
            ));
        }
        target.rename(&source, to, RenameMode::New)
    }

    pub(crate) fn rename_replace(&self, from: &[u8], to: &[u8]) -> Result<(), Error> {
        let from = self.parent(from)?;
        let source = from.dir().open_rename_source(&from.leaf)?;
        require_regular(kind(source.file())?)?;
        self.rename(&source, to, RenameMode::Replace)
    }

    pub(crate) fn rename_lock(
        &self,
        file: &RenameSource,
        to: &[u8],
        mode: RenameMode,
    ) -> Result<(), Error> {
        self.rename(file, to, mode)
    }

    fn rename(&self, file: &RenameSource, to: &[u8], mode: RenameMode) -> Result<(), Error> {
        let destination = self.parent(to)?;
        destination
            .dir()
            .rename(file, &destination.leaf, mode)
            .map_err(|error| {
                destination.mutation_error(error, "handle-relative rename with POSIX semantics")
            })
    }

    pub(crate) fn hard_link(&self, from: &[u8], to: &[u8]) -> Result<(), Error> {
        self.hard_link_to(from, self, to)
    }

    pub(crate) fn hard_link_to(&self, from: &[u8], target: &Self, to: &[u8]) -> Result<(), Error> {
        let source = self.parent(from)?;
        let dest = target.parent(to)?;
        dest.dir()
            .link(source.dir(), &source.leaf, &dest.leaf)
            .map_err(|error| dest.mutation_error(error, "handle-relative hard link"))
    }

    pub(crate) fn open_append(&self, rel: &[u8], _mode: u32) -> Result<(File, bool), Error> {
        let (file, created) = self.parent(rel)?.open(Open::Append)?;
        require_regular(kind(&file)?)?;
        Ok((file, created))
    }

    pub(crate) fn unlink(&self, rel: &[u8]) -> Result<(), Error> {
        self.remove(rel, false)
    }

    pub(crate) fn rmdir(&self, rel: &[u8]) -> Result<(), Error> {
        self.remove(rel, true)
    }

    fn remove(&self, rel: &[u8], directory: bool) -> Result<(), Error> {
        let (file, _) = self.parent(rel)?.open(Open::Delete)?;
        if (kind(&file)? == Kind::Dir) != directory {
            return Err(Error::UnsupportedCapability(
                "unexpected entry type for removal",
            ));
        }
        delete_lock(&file)
    }

    pub(crate) fn symlink(&self, _target: &[u8], _rel: &[u8]) -> Result<(), Error> {
        // The only caller probes symlink creation on Unix. Preserve Windows
        // init's core.symlinks=false policy without an ambient path operation.
        Err(Error::UnsupportedCapability(
            "handle-relative symbolic link creation",
        ))
    }

    pub(crate) fn sync(&self, _method: super::FsyncMethod) -> Result<bool, Error> {
        // Directory entry flush is unavailable. File sync and atomic visibility
        // are provided separately.
        Ok(false)
    }

    pub(super) fn owned_by_current_user(&self) -> Result<bool, Error> {
        Ok(self.held.owned_by_current_user()?)
    }

    pub(crate) fn id(&self) -> Result<FileId, Error> {
        let (volume, index) = self.held.identity()?;
        Ok(FileId { volume, index })
    }

    pub(crate) fn available_space(&self) -> Result<Option<u64>, Error> {
        Ok(Some(rgit_fs_win::available_space(&self.path)?))
    }
}

pub(crate) fn delete_lock(file: &File) -> Result<(), Error> {
    Ok(rgit_fs_win::delete(file)?)
}

pub(crate) fn file_id(file: &File) -> Result<FileId, Error> {
    let (volume, index) = rgit_fs_win::file_id(file)?;
    Ok(FileId { volume, index })
}

fn require_regular(kind: Kind) -> Result<(), Error> {
    if matches!(kind, Kind::File { .. }) {
        Ok(())
    } else {
        Err(Error::UnsupportedCapability("not a regular file"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trips_native_path_bytes() -> Result<(), Error> {
        let name = OsString::from_wide(&[b'a'.into(), 0xd800, b'z'.into(), 0xdc00, 0xd83d, 0xde0a]);
        assert_eq!(native(name.as_encoded_bytes())?, name);
        assert!(native(b"\xff").is_err());
        for bad in [b"..".as_slice(), b"a\\..\\b", b"a:stream", b"a//b", b"a\0b"] {
            assert!(components(bad).is_err(), "{bad:?}");
        }
        Ok(())
    }
}
