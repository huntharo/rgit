//! Object alternates (`objects/info/alternates`).
//!
//! The file lists additional object directories, one per line, that the
//! repository may read objects from. The format follows the public
//! gitrepository-layout manual: blank lines and lines starting with `#` are
//! skipped, a line starting with `"` uses Git's C-style quoting, and a
//! relative path is resolved against the object directory that lists it.
//! Leading or trailing whitespace is part of the path.
//!
//! Alternate stores are read-only from this repository's point of view.
//! Each is opened as its own filesystem root and reads below it stay
//! anchored. A store that is listed again, directly or through a cycle, is
//! ignored, as is the repository's own object directory. Stores reached
//! through more than [`MAX_NESTING`] nested alternates files contribute
//! their objects but not their own alternates, as in C Git. Missing or
//! non-directory entries are ignored. A symlinked or special alternates
//! file is refused.

use std::{
    collections::{HashSet, VecDeque},
    path::{Path, PathBuf},
};

use crate::fsx::{Anchor, FileId, Kind, Root};

use super::Error;

/// Alternates files of stores nested deeper than this are not read.
pub(crate) const MAX_NESTING: usize = 5;
/// Bound on the total number of alternate stores one repository can reach.
pub(crate) const MAX_STORES: usize = 256;
/// Bound on the size of one alternates file.
pub(crate) const FILE_LIMIT: usize = 1024 * 1024;

const FILE: &[u8] = b"info/alternates";

/// Every alternate object directory reachable from `objects`, in
/// breadth-first order.
pub(crate) fn load(objects: &Anchor) -> Result<Vec<Anchor>, Error> {
    let Some(first) = read_file(objects)? else {
        return Ok(Vec::new());
    };
    let mut seen = HashSet::new();
    seen.insert(identity(objects)?);
    let mut stores = Vec::new();
    let mut pending = VecDeque::new();
    pending.push_back((objects.display_path().to_path_buf(), first, 0usize));
    while let Some((base, contents, depth)) = pending.pop_front() {
        for entry in entries(&contents) {
            let path = resolve(&base, &entry)?;
            let Some(anchor) = open_store(&path)? else {
                continue;
            };
            if !seen.insert(identity(&anchor)?) {
                continue;
            }
            if stores.len() == MAX_STORES {
                return Err(Error::Limit("object alternates"));
            }
            let nested = depth + 1;
            // C Git reads the alternates of a store only within its nesting
            // bound; deeper stores still contribute their own objects.
            if nested <= MAX_NESTING
                && let Some(next) = read_file(&anchor)?
            {
                pending.push_back((path, next, nested));
            }
            stores.push(anchor);
        }
    }
    Ok(stores)
}

/// Read an alternates file if present. A symlink or special file is refused
/// rather than followed.
pub(crate) fn read_file(objects: &Anchor) -> Result<Option<Vec<u8>>, Error> {
    match objects.lstat(FILE)? {
        None => Ok(None),
        Some(meta) if matches!(meta.kind, Kind::File { .. }) => {
            super::read_optional(objects, FILE, FILE_LIMIT)
        }
        Some(_) => Err(Error::Unsupported("symlinked or special alternates file")),
    }
}

/// The path entries of an alternates file, in order.
pub(crate) fn entries(contents: &[u8]) -> Vec<Vec<u8>> {
    contents
        .split(|&byte| byte == b'\n')
        .filter(|line| !line.is_empty() && !line.starts_with(b"#"))
        .map(|line| {
            line.strip_prefix(b"\"")
                .and_then(super::attributes::unquote)
                .map_or_else(|| line.to_vec(), |(path, _)| path)
        })
        .filter(|path| !path.is_empty())
        .collect()
}

/// Quote a path for an alternates file when a literal line would not read
/// back as the same bytes.
pub(crate) fn quote(path: &[u8]) -> Vec<u8> {
    let plain = !path.is_empty()
        && !path.starts_with(b"\"")
        && !path.starts_with(b"#")
        && path.iter().all(|&byte| byte >= 0x20 && byte != 0x7f);
    if plain {
        return path.to_vec();
    }
    let mut quoted = vec![b'"'];
    for &byte in path {
        match byte {
            b'"' | b'\\' => quoted.extend([b'\\', byte]),
            b'\t' => quoted.extend(b"\\t"),
            b'\n' => quoted.extend(b"\\n"),
            b'\r' => quoted.extend(b"\\r"),
            0..0x20 | 0x7f => quoted.extend(format!("\\{byte:03o}").bytes()),
            _ => quoted.push(byte),
        }
    }
    quoted.push(b'"');
    quoted
}

fn resolve(base: &Path, entry: &[u8]) -> Result<PathBuf, Error> {
    let path = super::config_stack::native_path(entry)
        .map_err(|_| Error::Malformed("alternate object directory path"))?;
    Ok(if path.is_absolute() {
        path
    } else {
        base.join(path)
    })
}

fn open_store(path: &Path) -> Result<Option<Anchor>, Error> {
    match Anchor::open(path, Root::Alternate) {
        Ok(anchor) => Ok(Some(anchor)),
        Err(crate::Error::Io(error))
            if matches!(
                error.kind(),
                std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory
            ) =>
        {
            Ok(None)
        }
        Err(error) => Err(error.into()),
    }
}

fn identity(anchor: &Anchor) -> Result<FileId, Error> {
    Ok(anchor.id()?)
}

#[cfg(test)]
mod tests {
    use super::{entries, quote};

    #[test]
    fn entries_skip_comments_and_blank_lines_and_unquote() {
        let parsed = entries(b"# c\n\n/a\n\"/b\\040c\\n\"\n  /d\n\"bad\\q\"\n/e\r\n#\n");
        assert_eq!(
            parsed,
            [
                b"/a".to_vec(),
                b"/b c\n".to_vec(),
                b"  /d".to_vec(),
                b"\"bad\\q\"".to_vec(),
                b"/e\r".to_vec(),
            ]
        );
    }

    #[test]
    fn quoting_round_trips_every_byte() {
        for byte in 0u8..=255 {
            let path = [b'/', b'p', byte, b'q'];
            let line = quote(&path);
            assert!(!line.contains(&b'\n'), "{byte}");
            assert_eq!(entries(&line), [path.to_vec()], "{byte}");
        }
        for path in [b"\"lead".as_slice(), b"#hash", b"/plain"] {
            assert_eq!(entries(&quote(path)), [path.to_vec()]);
        }
    }
}
