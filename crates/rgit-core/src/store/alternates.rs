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

impl crate::Repository {
    /// Add caller-supplied stores to an object query only. Transport,
    /// quarantine and publication continue to use local_object_database.
    pub fn with_read_alternates(
        mut self,
        base: &Path,
        paths: &std::ffi::OsStr,
    ) -> Result<Self, Error> {
        let separator = if cfg!(windows) { b';' } else { b':' };
        let mut input = paths.as_encoded_bytes();
        while !input.is_empty() {
            let (entry, tail) = if let Some(rest) = input.strip_prefix(b"\"") {
                super::attributes::unquote(rest)
                    .ok_or(Error::Malformed("quoted alternate directory"))?
            } else {
                let end = input
                    .iter()
                    .position(|b| *b == separator)
                    .unwrap_or(input.len());
                (input[..end].to_vec(), &input[end..])
            };
            if !entry.is_empty() {
                self.inner.read_alternates.push(resolve(base, &entry)?);
            }
            if tail.is_empty() {
                break;
            }
            input = tail
                .strip_prefix(&[separator])
                .ok_or(Error::Malformed("alternate separator"))?;
        }
        Ok(self)
    }

    pub fn alternate_ref_tips(
        &self,
        directory: &Path,
        overrides: &[std::ffi::OsString],
    ) -> Result<Vec<crate::ObjectId>, Error> {
        let settings = self.config_stack(directory, None, true, overrides)?;
        let mut prefixes: &[u8] = b"";
        for entry in settings.iter().map(|setting| &setting.entry) {
            if super::config_stack::matches_key(entry, b"core.alternateRefsCommand")? {
                return Err(Error::Unsupported("core.alternateRefsCommand"));
            }
            if super::config_stack::matches_key(entry, b"core.alternateRefsPrefixes")? {
                prefixes = entry.value.as_deref().unwrap_or_default();
            }
        }
        let mut tips = Vec::new();
        let mut seen = HashSet::new();
        for store in load_with(
            &self.inner.shared().sub(b"objects")?,
            &self.inner.read_alternates,
        )? {
            let path = store.display_path();
            if path.file_name() != Some(std::ffi::OsStr::new("objects")) {
                continue;
            }
            let Some(parent) = path.parent() else {
                continue;
            };
            let alternate = match super::Repository::open_transport(parent) {
                Ok(repo) => repo,
                Err(Error::NotRepository(_)) => continue,
                Err(err) => return Err(err),
            };
            for reference in alternate.reference_names_and_ids()? {
                if (prefixes.is_empty()
                    || prefixes
                        .split(u8::is_ascii_whitespace)
                        .any(|p| !p.is_empty() && reference.name.starts_with(p)))
                    && seen.insert(crate::ObjectId::from(reference.oid))
                {
                    tips.push(reference.oid.into());
                }
            }
        }
        Ok(tips)
    }
}

/// Every alternate object directory reachable from `objects`, in
/// breadth-first order.
pub(crate) fn load(objects: &Anchor) -> Result<Vec<Anchor>, Error> {
    load_with(objects, &[])
}

pub(super) fn load_with(objects: &Anchor, extra: &[PathBuf]) -> Result<Vec<Anchor>, Error> {
    let first = read_file(objects)?;
    if first.is_none() && extra.is_empty() {
        return Ok(Vec::new());
    }
    let mut seen = HashSet::new();
    seen.insert(identity(objects)?);
    let mut stores = Vec::new();
    let mut pending = VecDeque::new();
    let mut roots = extra.to_vec();
    if let Some(contents) = first {
        for entry in entries(&contents) {
            roots.push(resolve(objects.display_path(), &entry)?);
        }
    }
    pending.push_back((roots, 0usize));
    while let Some((paths, depth)) = pending.pop_front() {
        for path in paths {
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
                let children = entries(&next)
                    .iter()
                    .map(|entry| resolve(&path, entry))
                    .collect::<Result<_, _>>()?;
                pending.push_back((children, nested));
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

/// Bulk check borrowed graph rows using the same bounded positional index
/// reader and pack trailer checks as local walks. If the rows span stores,
/// are loose or require a MIDX-only pack, let the ordinary ODB walk decide.
pub(super) fn covers(
    store: &Anchor,
    hash: super::HashKind,
    graph: &super::commit_graph::WalkGraph,
    positions: &[u32],
) -> Result<bool, Error> {
    if store.lstat(b"pack")?.is_none() {
        return Ok(false);
    }
    let dir = store.sub(b"pack")?;
    let mut pending = positions.to_vec();
    graph.sort_by_id(&mut pending);
    pending.dedup();
    let mut budget = 2 * 1024 * 1024 * 1024usize;
    for (name, _) in dir.read_dir_types(b"")? {
        if !super::midx::valid_idx(&name, hash) {
            continue;
        }
        let mut point = super::pack::point::PointIndex::open(&dir, &name, hash, &mut budget)?;
        point.mark_present(&mut pending, |pos| graph.id(pos))?;
        let pack = [&name[..name.len() - 4], b".pack"].concat();
        super::pack::check_pack_trailer(&dir, &pack, point.pack_hash)?;
        pending.retain(|&pos| pos != u32::MAX);
        if pending.is_empty() {
            return Ok(true);
        }
    }
    Ok(false)
}

/// Check whether a verified reachability bitmap in any alternate store covers
/// the complete closure of `wants`. Any corrupt `.idx`, `.pack` trailer, or
/// `.bitmap` returns an error; uncovered roots return `Ok(false)`.
pub(crate) fn bitmap_covers_all(
    objects: &Anchor,
    db: &super::odb::ObjectDatabase,
    hash: super::HashKind,
    wants: &[super::Oid],
) -> Result<bool, Error> {
    if wants.is_empty() {
        return Ok(true);
    }
    for store in load(objects)? {
        let Some(files) = super::bitmap::BitmapFiles::open(&store)? else {
            continue;
        };
        if files
            .query(
                db,
                hash,
                wants,
                &[],
                super::bitmap::Query::Count {
                    commits_only: false,
                },
            )?
            .is_some()
        {
            return Ok(true);
        }
    }
    Ok(false)
}

/// Fast parallel single-pack alternate closure check (when no `.bitmap` is
/// present). Returns `Ok(true)` iff one alternate's verified `.pack`/`.idx`
/// physically contains the complete closure of `wants` with matching kinds.
pub(crate) fn single_pack_covers_all(
    objects: &Anchor,
    hash: super::HashKind,
    wants: &[super::Oid],
    links: impl Fn(&super::odb::Object) -> Result<Vec<(super::Oid, super::ObjectKind)>, crate::Error>,
) -> Result<bool, crate::Error> {
    if wants.is_empty() {
        return Ok(true);
    }
    for store in load(objects)? {
        if store.lstat(b"pack")?.is_none() {
            continue;
        }
        let dir = store.sub(b"pack")?;
        let mut idx_names: Vec<Vec<u8>> = dir
            .read_dir_types(b"")?
            .into_iter()
            .filter_map(|(name, _)| super::midx::valid_idx(&name, hash).then_some(name))
            .collect();
        if idx_names.len() != 1 {
            continue;
        }
        let idx_name = idx_names.pop().ok_or(Error::Malformed("pack index"))?;
        let stem = &idx_name[..idx_name.len() - 4];
        let pack_name = [stem, b".pack"].concat();
        let Some(raw) =
            super::pack::read_index(&dir, &idx_name, hash, super::odb::PACK_INDEX_LIMIT)?
        else {
            continue;
        };
        let (file, _) = match dir.open_read(&pack_name) {
            Ok(pair) => pair,
            Err(_) => continue,
        };
        let local_pack = super::pack::transfer::LocalPack::open(file, raw, hash)?;
        if local_pack.covers_closure(wants, &links)? {
            return Ok(true);
        }
    }
    Ok(false)
}

/// Verify that every `.idx` file across all alternate stores has its
/// companion `.pack` with a matching trailer hash.
pub(crate) fn verify_pack_trailers(objects: &Anchor, hash: super::HashKind) -> Result<(), Error> {
    for store in load(objects)? {
        if store.lstat(b"pack")?.is_none() {
            continue;
        }
        let dir = store.sub(b"pack")?;
        for (name, _) in dir.read_dir_types(b"")? {
            if !super::midx::valid_idx(&name, hash) {
                continue;
            }
            let stem = &name[..name.len() - 4];
            let hex = stem
                .strip_prefix(b"pack-")
                .ok_or(Error::Malformed("alternate pack index name"))?;
            let expected = super::oid_from_hex(hash, hex)?;
            let pack = [stem, b".pack"].concat();
            super::pack::check_pack_trailer(&dir, &pack, expected)?;
        }
    }
    Ok(())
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
