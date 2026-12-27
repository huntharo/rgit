//! Encode an archive directly from validated Git tree and blob objects.

use std::{collections::BTreeMap, io::Write};

use rgit_kernel::tree::TreeMode;
use zlib_rs::{Deflate, DeflateFlush, Status};

mod subst;
mod zip;

use crate::{
    BStr, Error, ObjectId, ObjectKind, Repository,
    diff::validate_literal_paths,
    filter::{self, Direction},
    inspection::{InspectionObjects, decode_tree, store_corrupt, validate_path},
    log_show::Commit,
    store::attributes::{Attribute, AttributeCache, AttributeRules, from_compiled_entry},
};

#[cfg(test)]
thread_local! {
    static PATH_PROBES: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

const BLOCK: usize = 512;
const MAX_ARCHIVE: usize = 512 * 1024 * 1024;

#[derive(Clone, Copy)]
pub enum ArchiveFormat {
    Tar,
    TarGz,
    Zip,
}

/// Archive options beyond the format, prefix and path selection.
#[derive(Clone, Copy, Debug, Default)]
pub struct ArchiveOptions {
    /// Read `export-ignore`, `export-subst` and conversion attributes from
    /// worktree `.gitattributes` files and `info/attributes` instead of the
    /// archived tree.
    pub worktree_attributes: bool,
}

/// Where archive attributes come from.
enum AttributeSource {
    /// `.gitattributes` blobs met while walking the archived tree.
    Tree(BTreeMap<Vec<u8>, AttributeRules>),
    /// Worktree `.gitattributes` files, read through the anchored cache.
    Worktree(AttributeCache),
}

impl Repository {
    pub fn archive(
        &self,
        revision: &BStr,
        prefix: &[u8],
        paths: &[Vec<u8>],
        format: ArchiveFormat,
    ) -> Result<Vec<u8>, Error> {
        self.archive_with(revision, prefix, paths, format, ArchiveOptions::default())
    }

    /// Encode an archive, omitting `export-ignore` paths and expanding
    /// `$Format:...$` in `export-subst` files when a commit is archived.
    pub fn archive_with(
        &self,
        revision: &BStr,
        prefix: &[u8],
        paths: &[Vec<u8>],
        format: ArchiveFormat,
        options: ArchiveOptions,
    ) -> Result<Vec<u8>, Error> {
        validate_literal_paths(paths)?;
        // Preserve an explicit relative root in archive names, but validate
        // every component below it, including literal prefix joins.
        let relative = prefix.strip_prefix(b"./").unwrap_or(prefix);
        if !relative.is_empty() {
            validate_path(relative.strip_suffix(b"/").unwrap_or(relative))?;
        }
        let common = self.common_anchor()?;
        let id = self.resolve(revision)?;
        let db = self.inner.object_database()?;
        let (id, root) = db.peel_tags(id.oid())?;
        let mut substitution = None;
        let (tree, time, comment) = match ObjectKind::from(root.kind) {
            ObjectKind::Tree => (ObjectId::from(id), 0, None),
            ObjectKind::Commit => {
                let commit = Commit::parse(&root.data, self.object_hash())?;
                let result = (
                    commit.tree,
                    commit.committer.seconds,
                    Some(ObjectId::from(id).to_string()),
                );
                substitution = Some(subst::Substitution::new(
                    self,
                    ObjectId::from(id),
                    root.data.clone(),
                ));
                result
            }
            actual => {
                return Err(Error::UnexpectedKind {
                    expected: ObjectKind::Tree,
                    actual,
                });
            }
        };

        let mut archive = match format {
            ArchiveFormat::Tar | ArchiveFormat::TarGz => {
                let mut tar = Tar {
                    bytes: Vec::new(),
                    time,
                    mask: tar_mask(self.config_cow("tar.umask").as_deref())?,
                };
                if let Some(id) = &comment {
                    let mut pax = Vec::new();
                    pax_record(&mut pax, b"comment", id.as_bytes())?;
                    tar.member(b"pax_global_header", b'g', 0o666, b"", &pax)?;
                }
                Archive::Tar(tar)
            }
            ArchiveFormat::Zip => Archive::Zip(zip::Zip::new(time, comment)),
        };
        if prefix.ends_with(b"/") {
            archive.entry(prefix, b'5', 0o755, b"", b"")?;
        }
        let mut objects = InspectionObjects::new(self, &common)?;
        let mut attributes = if options.worktree_attributes {
            AttributeSource::Worktree(AttributeCache::default())
        } else {
            AttributeSource::Tree(BTreeMap::new())
        };
        let conversion = crate::conversion::Config::read(&self.inner)?;
        let fold = self.inner.settings().ignore_case;
        let info = match attributes {
            AttributeSource::Tree(_) => crate::store::read_optional(
                &common,
                b"info/attributes",
                crate::store::METADATA_LIMIT,
            )?
            .map(|bytes| AttributeRules::new(&bytes, fold, true)),
            AttributeSource::Worktree(_) => None,
        };
        let mut attribute_roots: Vec<(usize, Vec<u8>)> = Vec::new();
        let mut selection = PathSelection::new(paths);
        // The last field marks an export-ignored subtree that is still walked
        // (without output) only so explicit paths beneath it count as matched.
        let mut pending = vec![(Vec::new(), TreeMode::Tree, tree, 0, selection.all, false)];
        let mut zip_directories: Vec<(usize, Vec<u8>)> = Vec::new();
        let mut visited = 0usize;
        while let Some((path, mode, id, depth, subtree, ignored)) = pending.pop() {
            visited += 1;
            if depth > 256 || visited > 1_000_000 {
                return Err(store_corrupt("Archive tree traversal limit exceeded"));
            }
            if !path.is_empty() {
                validate_path(&path)?;
            }
            while zip_directories
                .last()
                .is_some_and(|(level, _)| *level >= depth)
            {
                zip_directories.pop();
            }
            while attribute_roots
                .last()
                .is_some_and(|(level, _)| *level >= depth)
            {
                if let (Some((_, name)), AttributeSource::Tree(rules)) =
                    (attribute_roots.pop(), &mut attributes)
                {
                    rules.remove(&name);
                }
            }
            let (selected, subtree) = selection.visit(
                &path,
                matches!(mode, TreeMode::Tree | TreeMode::Gitlink),
                subtree,
            );
            if !selected {
                continue;
            }
            let tree_entry = matches!(mode, TreeMode::Tree | TreeMode::Gitlink);
            let attrs = if ignored || path.is_empty() {
                BTreeMap::new()
            } else {
                match &mut attributes {
                    AttributeSource::Tree(rules) => {
                        from_compiled_entry(&path, tree_entry, fold, info.as_ref(), |name, _| {
                            rules.get(name)
                        })?
                    }
                    AttributeSource::Worktree(cache) => {
                        let query = if tree_entry {
                            [path.as_slice(), b"/"].concat()
                        } else {
                            path.clone()
                        };
                        cache.query(&self.inner, &query, false, |_| Ok(None))?.0
                    }
                }
            };
            // Only a set `export-ignore` omits; `export-ignore=<value>` does not.
            let ignored =
                ignored || attrs.get(b"export-ignore".as_slice()) == Some(&Attribute::Set);
            if ignored {
                if !path.is_empty() {
                    // Directory members still appear when every child is ignored.
                    for (_, directory) in zip_directories.drain(..) {
                        archive.entry(&directory, b'5', 0o755, b"", b"")?;
                    }
                }
                if mode == TreeMode::Tree && !selection.specs.is_empty() {
                    let data = read_kind(&mut objects, id, ObjectKind::Tree)?;
                    for entry in decode_tree(&data, self.object_hash())?.into_iter().rev() {
                        let child = [path.as_slice(), b"/", entry.name].concat();
                        pending.push((
                            child,
                            entry.mode,
                            entry.oid.into(),
                            depth + 1,
                            subtree,
                            true,
                        ));
                    }
                }
                continue;
            }
            let name = [prefix, &path].concat();
            if !path.is_empty() && !prefix.is_empty() && !prefix.ends_with(b"/") {
                validate_path(name.strip_prefix(b"./").unwrap_or(&name))?;
            }
            if mode != TreeMode::Tree {
                for (_, directory) in zip_directories.drain(..) {
                    archive.entry(&directory, b'5', 0o755, b"", b"")?;
                }
            }
            match mode {
                TreeMode::Tree => {
                    if !path.is_empty() {
                        let directory = [name.as_slice(), b"/"].concat();
                        if matches!(format, ArchiveFormat::Zip) {
                            // Emit the ancestor chain when a selected member is found.
                            zip_directories.push((depth, directory));
                        } else {
                            archive.entry(&directory, b'5', 0o755, b"", b"")?;
                        }
                    }
                    let data = read_kind(&mut objects, id, ObjectKind::Tree)?;
                    for entry in decode_tree(&data, self.object_hash())?.into_iter().rev() {
                        let child = if path.is_empty() {
                            entry.name.to_vec()
                        } else {
                            [path.as_slice(), b"/", entry.name].concat()
                        };
                        if let AttributeSource::Tree(rules) = &mut attributes
                            && entry.name == b".gitattributes"
                            && matches!(entry.mode, TreeMode::File | TreeMode::Executable)
                        {
                            let data = read_kind(&mut objects, entry.oid.into(), ObjectKind::Blob)?;
                            if data.len() > crate::store::METADATA_LIMIT {
                                return Err(store_corrupt("Archive attributes exceed byte limit"));
                            }
                            let compiled = AttributeRules::new(&data, fold, path.is_empty());
                            rules.insert(child.clone(), compiled);
                            attribute_roots.push((depth, child.clone()));
                        }
                        pending.push((
                            child,
                            entry.mode,
                            entry.oid.into(),
                            depth + 1,
                            subtree,
                            false,
                        ));
                    }
                }
                TreeMode::File | TreeMode::Executable => {
                    // Checkout order: line endings, ident and encoding, then
                    // the smudge filter, then export-subst on the result.
                    let rule = crate::conversion::Conversion::new(conversion, &attrs)?;
                    let data = rule.checkout(read_kind(&mut objects, id, ObjectKind::Blob)?)?;
                    let filtered = filter::convert(
                        &self.inner,
                        attrs.get(b"filter".as_slice()),
                        Direction::Smudge,
                        &path,
                        &data,
                    )?;
                    let mut data = filtered.unwrap_or(data);
                    if let Some(substitution) = &mut substitution
                        && attrs.get(b"export-subst".as_slice()) == Some(&Attribute::Set)
                    {
                        data = substitution.expand(&data)?;
                    }
                    let permissions = if mode == TreeMode::Executable {
                        0o755
                    } else {
                        0o644
                    };
                    archive.entry(&name, b'0', permissions, b"", &data)?;
                }
                TreeMode::Symlink => {
                    let target = read_kind(&mut objects, id, ObjectKind::Blob)?;
                    if target.is_empty() || target.contains(&0) {
                        return Err(store_corrupt("Invalid archived symlink target"));
                    }
                    archive.entry(&name, b'2', 0o777, &target, b"")?;
                }
                TreeMode::Gitlink => {
                    archive.entry(&[name.as_slice(), b"/"].concat(), b'5', 0o755, b"", b"")?;
                }
            }
        }
        if let Some(path) = paths
            .iter()
            .find(|path| selection.specs.get(path.as_slice()) == Some(&false))
        {
            return Err(Error::InvalidPath(path.clone()));
        }
        match archive {
            Archive::Tar(mut tar) => {
                tar.bytes.resize(tar.bytes.len() + BLOCK * 2, 0);
                if matches!(format, ArchiveFormat::TarGz) {
                    gzip(&tar.bytes)
                } else {
                    Ok(tar.bytes)
                }
            }
            Archive::Zip(zip) => Ok(zip.finish()),
        }
    }
}

struct PathSelection<'a> {
    specs: BTreeMap<&'a [u8], bool>,
    all: bool,
}

impl<'a> PathSelection<'a> {
    fn new(paths: &'a [Vec<u8>]) -> Self {
        let mut specs: BTreeMap<_, _> = paths.iter().map(|path| (path.as_slice(), false)).collect();
        let mut all = paths.is_empty();
        for root in [b".".as_slice(), b"./"] {
            all |= specs.remove(root).is_some();
        }
        Self { specs, all }
    }

    fn mark(&mut self, path: &[u8]) -> bool {
        #[cfg(test)]
        PATH_PROBES.with(|probes| probes.set(probes.get() + 1));
        self.specs.get_mut(path).is_some_and(|matched| {
            *matched = true;
            true
        })
    }

    fn visit(&mut self, path: &[u8], tree: bool, subtree: bool) -> (bool, bool) {
        if path.is_empty() || self.specs.is_empty() {
            return (true, subtree);
        }
        let exact = self.mark(path);
        if !tree {
            return (subtree || exact, false);
        }
        let prefix = [path, b"/"].concat();
        let full = subtree | exact | self.mark(&prefix);
        if full {
            return (true, true);
        }
        #[cfg(test)]
        PATH_PROBES.with(|probes| probes.set(probes.get() + 1));
        let descends = self
            .specs
            .range(prefix.as_slice()..)
            .next()
            .is_some_and(|(spec, _)| spec.starts_with(&prefix));
        (descends, false)
    }
}

enum Archive {
    Tar(Tar),
    Zip(zip::Zip),
}

impl Archive {
    fn entry(
        &mut self,
        path: &[u8],
        kind: u8,
        permissions: u32,
        link: &[u8],
        data: &[u8],
    ) -> Result<(), Error> {
        match self {
            Self::Tar(tar) => tar.entry(path, kind, permissions, link, data),
            Self::Zip(zip) => {
                let (mode, data) = match kind {
                    b'0' => (0o100000 | permissions, data),
                    b'2' => (0o120000 | permissions, link),
                    b'5' => (0o040000 | permissions, data),
                    _ => return Err(store_corrupt("Invalid archive entry type")),
                };
                zip.entry(path, mode, data)
            }
        }
    }
}

fn read_kind(
    objects: &mut InspectionObjects,
    id: ObjectId,
    expected: ObjectKind,
) -> Result<Vec<u8>, Error> {
    let (actual, data) = objects.read(id)?;
    if actual != expected {
        return Err(Error::UnexpectedKind { expected, actual });
    }
    Ok(data)
}

fn tar_mask(value: Option<&[u8]>) -> Result<u32, Error> {
    use crate::store::config_query::{ValueError, parse_integer};
    match value {
        None => Ok(0o002),
        Some(b"user") => user_mask(),
        Some(value) => parse_integer(value)
            .map(|n| n as u32 & 0o777)
            .map_err(|reason| {
                Error::Other(Box::new(ValueError::Numeric {
                    key: b"tar.umask".to_vec(),
                    value: value.to_vec(),
                    reason,
                }))
            }),
    }
}

#[cfg(unix)]
#[allow(clippy::unnecessary_cast)] // RawMode is u16 on Darwin and u32 on Linux.
fn user_mask() -> Result<u32, Error> {
    use rustix::{fs::Mode, process::umask};
    // POSIX exposes the old mask only by replacing it. Serialize callers
    // and never relax permissions during the two adjacent system calls.
    static LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
    let _guard = LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let mask = umask(Mode::from_raw_mode(0o777));
    umask(mask);
    Ok(mask.as_raw_mode() as u32)
}

#[cfg(not(unix))]
fn user_mask() -> Result<u32, Error> {
    Err(Error::UnsupportedCapability(
        "tar.umask=user on this platform",
    ))
}

struct Tar {
    mask: u32,
    time: i64,
    bytes: Vec<u8>,
}

impl Tar {
    fn entry(
        &mut self,
        path: &[u8],
        kind: u8,
        mode: u32,
        link: &[u8],
        data: &[u8],
    ) -> Result<(), Error> {
        let mut pax = Vec::new();
        let binary_path = std::str::from_utf8(path).is_err();
        let binary_link = std::str::from_utf8(link).is_err();
        if binary_path || binary_link {
            pax_record(&mut pax, b"hdrcharset", b"BINARY")?;
        }
        let path = if ustar_path(path).is_none() || binary_path {
            pax_record(&mut pax, b"path", path)?;
            b"PaxEntry"
        } else {
            path
        };
        let link = if link.len() > 100 || binary_link {
            pax_record(&mut pax, b"linkpath", link)?;
            b"PaxLink"
        } else {
            link
        };
        if !(0..=0o77777777777).contains(&self.time) {
            pax_record(&mut pax, b"mtime", self.time.to_string().as_bytes())?;
        }
        if !pax.is_empty() {
            self.member(b"PaxHeaders/entry", b'x', 0o666, b"", &pax)?;
        }
        // Symlinks and synthetic PAX records are independent of tar.umask.
        let mode = match kind {
            b'2' => 0o777,
            b'0' if mode & 0o111 == 0 => 0o666 & !self.mask,
            _ => 0o777 & !self.mask,
        };
        self.member(path, kind, mode, link, data)
    }

    fn member(
        &mut self,
        path: &[u8],
        kind: u8,
        mode: u32,
        link: &[u8],
        data: &[u8],
    ) -> Result<(), Error> {
        let (prefix, name) = ustar_path(path).ok_or_else(|| store_corrupt("Invalid ustar name"))?;
        let mut header = [0u8; BLOCK];
        header[..name.len()].copy_from_slice(name);
        header[345..345 + prefix.len()].copy_from_slice(prefix);
        header[157..157 + link.len()].copy_from_slice(link);
        octal(&mut header[100..108], u64::from(mode))?;
        octal(&mut header[108..116], 0)?;
        octal(&mut header[116..124], 0)?;
        octal(&mut header[124..136], data.len() as u64)?;
        let time = if (0..=0o77777777777).contains(&self.time) {
            self.time as u64
        } else {
            0
        };
        octal(&mut header[136..148], time)?;
        header[148..156].fill(b' ');
        header[156] = kind;
        header[257..265].copy_from_slice(b"ustar\0\x30\x30");
        let checksum = header.iter().map(|&byte| u64::from(byte)).sum();
        octal(&mut header[148..155], checksum)?;
        let end = self
            .bytes
            .len()
            .saturating_add(BLOCK)
            .saturating_add(data.len().next_multiple_of(BLOCK));
        if end > MAX_ARCHIVE - BLOCK * 2 {
            return Err(store_corrupt("Archive exceeds output limit"));
        }
        self.bytes.extend_from_slice(&header);
        self.bytes.extend_from_slice(data);
        self.bytes.resize(end, 0);
        Ok(())
    }
}

fn ustar_path(path: &[u8]) -> Option<(&[u8], &[u8])> {
    if path.len() <= 100 {
        return Some((b"", path));
    }
    path.iter()
        .enumerate()
        .rev()
        .find(|&(i, &b)| {
            b == b'/' && (1..=155).contains(&i) && (1..=100).contains(&(path.len() - i - 1))
        })
        .map(|(i, _)| (&path[..i], &path[i + 1..]))
}

fn octal(field: &mut [u8], value: u64) -> Result<(), Error> {
    let digits = format!("{value:o}");
    let end = field.len() - 1;
    let start = end
        .checked_sub(digits.len())
        .ok_or_else(|| store_corrupt("Tar numeric field overflow"))?;
    field[..start].fill(b'0');
    field[start..end].copy_from_slice(digits.as_bytes());
    field[end] = 0;
    Ok(())
}

fn pax_record(bytes: &mut Vec<u8>, key: &[u8], value: &[u8]) -> Result<(), Error> {
    let fixed = key.len() + value.len() + 3;
    let mut length = fixed + 1;
    while fixed + length.to_string().len() != length {
        length = fixed + length.to_string().len();
    }
    write!(bytes, "{length} ")?;
    bytes.extend_from_slice(key);
    bytes.push(b'=');
    bytes.extend_from_slice(value);
    bytes.push(b'\n');
    Ok(())
}

fn gzip(input: &[u8]) -> Result<Vec<u8>, Error> {
    let mut output = b"\x1f\x8b\x08\0\0\0\0\0\0\xff".to_vec();
    let crc = crc32fast::hash(input);
    let size = input.len() as u32;
    deflate(input, &mut output)?;
    output.extend_from_slice(&crc.to_le_bytes());
    output.extend_from_slice(&size.to_le_bytes());
    Ok(output)
}

fn deflate(mut input: &[u8], output: &mut Vec<u8>) -> Result<(), Error> {
    let mut block = [0; 32 * 1024];
    let mut stream = Deflate::new(6, false, 15);
    loop {
        let before = (stream.total_in(), stream.total_out());
        let status = stream
            .compress(input, &mut block, DeflateFlush::Finish)
            .map_err(|error| store_corrupt(error.as_str()))?;
        let read = (stream.total_in() - before.0) as usize;
        let written = (stream.total_out() - before.1) as usize;
        input = &input[read..];
        output.extend_from_slice(&block[..written]);
        if status == Status::StreamEnd {
            break;
        }
        if read == 0 && written == 0 {
            return Err(store_corrupt("Incomplete DEFLATE stream"));
        }
    }
    Ok(())
}

/// Include potentially private metadata only for an explicit full report.
pub fn diagnostic_archive(
    all: bool,
    repo: Option<&Repository>,
    seconds: i64,
    system: &str,
) -> Result<Vec<u8>, Error> {
    let mut log = system.to_owned();
    let counts = if let Some(repo) = repo {
        log.push_str(&format!(
            "Object format: {}\nReference format: {}\n",
            repo.object_format_name(),
            repo.ref_format_name()
        ));
        repo.count_objects(true)?
    } else {
        log.push_str("Not in a repository\n");
        Default::default()
    };
    let mut zip = zip::Zip::new(seconds, None);
    zip.entry(b"diagnostics.log", 0o100600, log.as_bytes())?;
    zip.entry(
        b"packs-local.txt",
        0o100600,
        format!(
            "Packs: {}\nPacked objects: {}\nBytes: {}\n",
            counts.packs, counts.packed, counts.pack_bytes
        )
        .as_bytes(),
    )?;
    zip.entry(
        b"objects-local.txt",
        0o100600,
        format!(
            "Loose objects: {}\nBytes: {}\n",
            counts.loose, counts.loose_bytes
        )
        .as_bytes(),
    )?;
    if all {
        let repo = repo.ok_or(Error::UnsupportedCapability(
            "full diagnostics outside a repository",
        ))?;
        let root = repo.inner.git_anchor();
        let mut remaining = MAX_ARCHIVE;
        diagnostic_files(&mut zip, root, b".git", 0, &mut remaining)?;
    }
    Ok(zip.finish())
}

// Enumerate only the requested metadata directories, never following a
// link or walking into objects, refs, worktrees or submodule repositories.
// Bound both the input bytes (even if highly compressible) and nesting.
fn diagnostic_files(
    zip: &mut zip::Zip,
    dir: &crate::fsx::Anchor,
    prefix: &[u8],
    depth: usize,
    remaining: &mut usize,
) -> Result<(), Error> {
    use crate::fsx::Kind;
    if depth > 32 {
        return Err(store_corrupt(
            "diagnostic metadata exceeds directory depth limit",
        ));
    }
    for (name, kind) in dir.read_dir(b"")? {
        if name.contains(&b'\\') || name.contains(&b':') || name.ends_with(b".lock") {
            continue;
        }
        let path = [prefix, b"/", &name].concat();
        match kind {
            Kind::File { .. } if prefix != b".git/objects" => {
                if let Some(data) = crate::store::read_optional(dir, &name, *remaining)? {
                    *remaining -= data.len();
                    zip.entry(&path, 0o100600, &data)?;
                }
            }
            Kind::Dir
                if matches!(
                    path.as_slice(),
                    b".git/hooks"
                        | b".git/info"
                        | b".git/objects"
                        | b".git/objects/info"
                        | b".git/logs"
                ) || prefix.starts_with(b".git/logs") =>
            {
                diagnostic_files(zip, &dir.sub(&name)?, &path, depth + 1, remaining)?;
            }
            _ => {}
        }
    }
    Ok(())
}

impl Repository {
    pub fn diagnostic_hooks(&self) -> Result<Vec<String>, Error> {
        use crate::fsx::Kind;
        let root = self.inner.shared();
        if !matches!(root.lstat(b"hooks")?.map(|m| m.kind), Some(Kind::Dir)) {
            return Ok(Vec::new());
        }
        let mut names = Vec::new();
        for (name, kind) in root.read_dir(b"hooks")? {
            if matches!(kind, Kind::File { executable: true })
                && name.iter().all(|b| b.is_ascii_alphanumeric() || *b == b'-')
            {
                names.push(String::from_utf8_lossy(&name).into_owned());
            }
        }
        names.sort();
        Ok(names)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn archive_path_selection_has_bounded_fanout() -> Result<(), Box<dyn std::error::Error>> {
        use std::fmt::Write as _;

        let temp = tempfile::tempdir()?;
        let repo = crate::write::init(temp.path(), &crate::write::InitOptions::default())?;
        let mut probes_by_size = Vec::new();
        for count in [10, 100, 1_000] {
            let blob = repo.write_blob(b"")?;
            let paths: Vec<_> = (0..count)
                .map(|i| format!("file-{i:04}").into_bytes())
                .collect();
            let mut rows = String::new();
            for path in &paths {
                writeln!(rows, "100644 blob {blob}\t{}", std::str::from_utf8(path)?)?;
            }
            let tree = repo.mktree(rows.as_bytes(), false, false)?;
            PATH_PROBES.with(|probes| probes.set(0));
            let selected = repo.archive(
                BStr::new(tree.to_string().as_bytes()),
                b"",
                &paths,
                ArchiveFormat::Zip,
            )?;
            let probes = PATH_PROBES.with(std::cell::Cell::get);
            probes_by_size.push(probes);
            let full = repo.archive(
                BStr::new(tree.to_string().as_bytes()),
                b"",
                &[],
                ArchiveFormat::Zip,
            )?;
            assert_eq!(selected, full, "{count} selected paths");
        }
        eprintln!("path lookups at 10/100/1000: {probes_by_size:?}");
        assert!(probes_by_size[0] > 0);
        assert!(
            probes_by_size.windows(2).all(|row| row[1] <= 12 * row[0]),
            "path lookups at 10/100/1000: {probes_by_size:?}"
        );
        Ok(())
    }

    #[test]
    fn ustar_pax_member_sizes_and_checksums_follow_the_field_boundaries() -> Result<(), Error> {
        for count in [10, 100, 1_000] {
            let mut tar = Tar {
                time: 1,
                mask: 0o022,
                bytes: Vec::new(),
            };
            let mut expected_blocks = 0;
            for n in 0..count {
                let (path, link, kind) = match n % 5 {
                    0 => (vec![b'a'; 100], vec![], b'0'),
                    1 => (vec![b'a'; 101], vec![], b'0'),
                    2 => (
                        [vec![b'a'; 155], vec![b'/'], vec![b'b'; 100]].concat(),
                        vec![],
                        b'0',
                    ),
                    3 => (b"link".to_vec(), vec![b'a'; 100], b'2'),
                    _ => (b"link".to_vec(), vec![b'a'; 101], b'2'),
                };
                let start = tar.bytes.len();
                tar.entry(&path, kind, 0o755, &link, b"")?;
                let extended = matches!(n % 5, 1 | 4);
                expected_blocks += if extended { 3 } else { 1 };
                let header = &tar.bytes[start..start + BLOCK];
                assert_eq!(header[156], if extended { b'x' } else { kind });
                assert_eq!(&header[257..265], b"ustar\x0000");
                let want: u64 = header
                    .iter()
                    .enumerate()
                    .map(|(i, &byte)| u64::from(if (148..156).contains(&i) { b' ' } else { byte }))
                    .sum();
                let octal = std::str::from_utf8(&header[148..154])
                    .map_err(|_| store_corrupt("checksum digits"))?;
                assert_eq!(u64::from_str_radix(octal, 8).ok(), Some(want));
                if extended {
                    assert_eq!(tar.bytes[start + 2 * BLOCK + 156], kind);
                }
            }
            eprintln!("{count} members: {} bytes emitted", tar.bytes.len());
            assert_eq!(expected_blocks, count * 9 / 5);
            assert_eq!(tar.bytes.len(), count * 9 / 5 * BLOCK);
        }
        Ok(())
    }

    #[test]
    fn pax_records_are_self_delimiting_at_decimal_boundaries() -> Result<(), Error> {
        for size in [0, 1, 8, 9, 10, 87, 88, 89, 90, 989, 990, 999, 1000] {
            let mut bytes = Vec::new();
            pax_record(&mut bytes, b"path", &vec![b'x'; size])?;
            let end = bytes
                .iter()
                .position(|&b| b == b' ')
                .ok_or_else(|| store_corrupt("missing separator"))?;
            assert_eq!(
                std::str::from_utf8(&bytes[..end])
                    .ok()
                    .and_then(|s| s.parse().ok()),
                Some(bytes.len())
            );
        }
        Ok(())
    }
}
