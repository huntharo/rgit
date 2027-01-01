//! Encode an archive directly from validated Git tree and blob objects.

use std::{
    collections::BTreeMap,
    io::{self, Read, Write},
};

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
    maintenance::pack_plumbing::Spool,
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

pub type MemberVisitor = fn(&[u8]) -> std::io::Result<()>;

/// Archive options beyond the format, prefix and path selection.
#[derive(Clone, Copy, Debug, Default)]
pub struct ArchiveOptions {
    /// Called for each member during emission, after attribute and path selection.
    pub on_member: Option<MemberVisitor>,
    /// Read `export-ignore`, `export-subst` and conversion attributes from
    /// worktree `.gitattributes` files and `info/attributes` instead of the
    /// archived tree.
    pub worktree_attributes: bool,
    /// Caller-provided file creation mask for tar.umask=user. The library
    /// never samples or changes the process mask while preparing an archive.
    pub user_umask: Option<u32>,
}

/// Where archive attributes come from.
enum AttributeSource {
    /// `.gitattributes` blobs met while walking the archived tree.
    Tree(BTreeMap<Vec<u8>, AttributeRules>),
    /// Worktree `.gitattributes` files, read through the anchored cache.
    Worktree(AttributeCache),
}

struct Export<'a> {
    id: ObjectId,
    prefix: &'a [u8],
    paths: &'a [Vec<u8>],
    format: ArchiveFormat,
    options: ArchiveOptions,
    buffered: bool,
    available_space: Option<u64>,
}

enum Pass<'a> {
    // Run conversions and filters on substituted members exactly once.
    // Spool only these members, spilling to private storage above 4 MiB.
    Prepare(&'a mut dyn Write),
    Emit(&'a mut dyn Read, &'a mut dyn Write),
}

impl Repository {
    pub fn archive(
        &self,
        revision: &BStr,
        prefix: &[u8],
        paths: &[Vec<u8>],
        format: ArchiveFormat,
    ) -> Result<Vec<u8>, Error> {
        // The in-memory upload-archive protocol uses this convenience API.
        // Its packet response remains bounded independently of local exports.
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
        let mut bytes = LimitedArchive(Vec::new());
        let export = Export {
            id: self.resolve(revision)?,
            prefix,
            paths,
            format,
            options,
            buffered: true,
            available_space: None,
        };
        self.stream_export(&export, &mut bytes)?;
        Ok(bytes.0)
    }

    /// Stream a local archive. Errors may leave a partial stream in the sink.
    pub fn archive_into(
        &self,
        revision: &BStr,
        prefix: &[u8],
        paths: &[Vec<u8>],
        format: ArchiveFormat,
        options: ArchiveOptions,
        output: &mut dyn Write,
    ) -> Result<(), Error> {
        let export = Export {
            id: self.resolve(revision)?,
            prefix,
            paths,
            format,
            options,
            buffered: false,
            available_space: None,
        };
        self.stream_export(&export, output)
    }

    fn stream_export(&self, export: &Export<'_>, output: &mut dyn Write) -> Result<(), Error> {
        let temp = std::cell::OnceCell::new();
        let mut substitutions = Spool::new(&temp);
        self.walk_archive(export, Pass::Prepare(&mut substitutions))?;
        let mut reader = substitutions.reader()?;
        self.walk_archive(export, Pass::Emit(&mut reader, output))
    }

    fn walk_archive(&self, export: &Export<'_>, pass: Pass<'_>) -> Result<(), Error> {
        let Export {
            id,
            prefix,
            paths,
            format,
            options,
            buffered,
            available_space,
        } = *export;
        validate_literal_paths(paths)?;
        // Preserve an explicit relative root in archive names, but validate
        // every component below it, including literal prefix joins.
        let relative = prefix.strip_prefix(b"./").unwrap_or(prefix);
        if !relative.is_empty() {
            validate_path(relative.strip_suffix(b"/").unwrap_or(relative))?;
        }
        let common = self.common_anchor()?;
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

        let mut objects = InspectionObjects::new(self, &common)?;
        let selection = PathSelection::new(paths);
        selection.validate(&mut objects, tree)?;

        let mut gzip = None;
        let temp = std::cell::OnceCell::new();
        let mask = if matches!(format, ArchiveFormat::Tar | ArchiveFormat::TarGz) {
            tar_mask(self.config_cow("tar.umask").as_deref(), options.user_umask)?
        } else {
            0
        };
        let (mut archive, mut prepared) = match pass {
            Pass::Prepare(writer) => (Archive::Check, Prepared::Save(writer, 0)),
            Pass::Emit(reader, output) => {
                let sink: &mut dyn Write = if matches!(format, ArchiveFormat::TarGz) {
                    gzip.insert(Gzip::new(output, buffered)?)
                } else {
                    output
                };
                let archive = match format {
                    ArchiveFormat::Tar | ArchiveFormat::TarGz => {
                        let mut tar = Tar {
                            bytes: sink,
                            position: 0,
                            time,
                            mask,
                        };
                        if let Some(id) = &comment {
                            let mut pax = Vec::new();
                            pax_record(&mut pax, b"comment", id.as_bytes())?;
                            tar.member(b"pax_global_header", b'g', 0o666, b"", &pax)?;
                        }
                        Archive::Tar(tar)
                    }
                    ArchiveFormat::Zip => Archive::Zip(zip::Zip::new(time, comment, sink, &temp)),
                };
                (archive, Prepared::Replay(reader))
            }
        };
        let checking = matches!(archive, Archive::Check);
        let mut member =
            |id, path: &[u8], kind, mode, link: &[u8], bytes: &[u8]| -> Result<(), Error> {
                if !checking && let Some(visit) = options.on_member {
                    visit(path)?;
                }
                archive.entry(id, path, kind, mode, link, bytes)
            };
        if prefix.ends_with(b"/") {
            member(tree, prefix, b'5', 0o755, b"", b"")?;
        }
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
        let policy = crate::bomb_guard::BombGuardPolicy::for_repo(self)?;
        let mut dag_guard = crate::bomb_guard::DagTracker::new(policy, "archive");
        let live_budget =
            crate::bomb_guard::LiveWriteBudget::new(policy, "archive", available_space);
        let mut blob_sizes = std::collections::HashMap::<ObjectId, u64>::new();
        let mut projected_bytes: u64 = 0;
        let mut projected_saturated = false;
        let mut attribute_roots: Vec<(usize, Vec<u8>)> = Vec::new();
        let mut pending = vec![(Vec::new(), TreeMode::Tree, tree, 0, selection.all)];
        let mut zip_directories: Vec<(usize, Vec<u8>)> = Vec::new();
        while let Some((path, mode, id, depth, subtree)) = pending.pop() {
            if depth > 256 {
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
            let attrs = if path.is_empty() {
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
            if attrs.get(b"export-ignore".as_slice()) == Some(&Attribute::Set) {
                if !path.is_empty() {
                    // Directory members still appear when every child is ignored.
                    for (_, directory) in zip_directories.drain(..) {
                        member(id, &directory, b'5', 0o755, b"", b"")?;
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
                    member(id, &directory, b'5', 0o755, b"", b"")?;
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
                            member(id, &directory, b'5', 0o755, b"", b"")?;
                        }
                    }
                    let hash = self.object_hash();
                    if !path.is_empty() {
                        dag_guard.on_tree_edge(tree, id, hash, selection.all, &mut |oid| {
                            read_kind(&mut objects, oid, ObjectKind::Tree)
                        })?;
                    }
                    let data = read_kind(&mut objects, id, ObjectKind::Tree)?;
                    let entries = decode_tree(&data, hash)?;
                    dag_guard.charge_entries(entries.len() as u64)?;
                    crate::bomb_guard::try_reserve_entries(&mut pending, entries.len(), "archive")?;
                    for entry in entries.into_iter().rev() {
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
                        pending.push((child, entry.mode, entry.oid.into(), depth + 1, subtree));
                    }
                }
                TreeMode::File | TreeMode::Executable => {
                    // Checkout order: line endings, ident and encoding, then
                    // the smudge filter, then export-subst on the result.
                    let rule = crate::conversion::Conversion::new(conversion, &attrs)?;
                    let subst = substitution
                        .as_mut()
                        .filter(|_| attrs.get(b"export-subst".as_slice()) == Some(&Attribute::Set));
                    let mut convert = || -> Result<Vec<u8>, Error> {
                        let data = rule.checkout(read_kind(&mut objects, id, ObjectKind::Blob)?)?;
                        Ok(filter::convert(
                            &self.inner,
                            attrs.get(b"filter".as_slice()),
                            Direction::Smudge,
                            &path,
                            &data,
                        )?
                        .unwrap_or(data))
                    };
                    let data = match (&mut prepared, subst) {
                        (Prepared::Save(..), None) => {
                            if policy.enabled
                                && (policy.write_byte_cap().is_some() || policy.check_free_space)
                            {
                                let size = match blob_sizes.get(&id) {
                                    Some(&size) => size,
                                    None => {
                                        let (actual, size) = objects.header(id)?;
                                        if actual != ObjectKind::Blob {
                                            return Err(Error::UnexpectedKind {
                                                expected: ObjectKind::Blob,
                                                actual,
                                            });
                                        }
                                        blob_sizes.insert(id, size);
                                        size
                                    }
                                };
                                let (next, ov) = projected_bytes.overflowing_add(size);
                                if ov {
                                    projected_bytes = u64::MAX;
                                    projected_saturated = true;
                                } else {
                                    projected_bytes = next;
                                }
                                policy.check_write_budget(
                                    "archive",
                                    projected_bytes,
                                    projected_saturated,
                                    available_space,
                                )?;
                            }
                            continue;
                        }
                        (Prepared::Save(writer, total), Some(subst)) => {
                            let data = subst.expand(&convert()?)?;
                            let (next, ov) = projected_bytes.overflowing_add(data.len() as u64);
                            if ov {
                                projected_bytes = u64::MAX;
                                projected_saturated = true;
                            } else {
                                projected_bytes = next;
                            }
                            policy.check_write_budget(
                                "archive",
                                projected_bytes,
                                projected_saturated,
                                available_space,
                            )?;
                            *total = total.saturating_add(data.len());
                            if buffered && *total > MAX_ARCHIVE {
                                return Err(store_corrupt("Archive exceeds output limit"));
                            }
                            writer.write_all(&(path.len() as u64).to_le_bytes())?;
                            writer.write_all(&path)?;
                            writer.write_all(&(data.len() as u64).to_le_bytes())?;
                            writer.write_all(&data)?;
                            continue;
                        }
                        (Prepared::Replay(reader), Some(_)) => read_substitution(*reader, &path)?,
                        (Prepared::Replay(_), None) => convert()?,
                    };
                    live_budget.charge(data.len() as u64)?;
                    let permissions = if mode == TreeMode::Executable {
                        0o755
                    } else {
                        0o644
                    };
                    member(id, &name, b'0', permissions, b"", &data)?;
                }
                TreeMode::Symlink => {
                    if checking {
                        if policy.enabled
                            && (policy.write_byte_cap().is_some() || policy.check_free_space)
                        {
                            let size = match blob_sizes.get(&id) {
                                Some(&size) => size,
                                None => {
                                    let (actual, size) = objects.header(id)?;
                                    if actual != ObjectKind::Blob {
                                        return Err(Error::UnexpectedKind {
                                            expected: ObjectKind::Blob,
                                            actual,
                                        });
                                    }
                                    blob_sizes.insert(id, size);
                                    size
                                }
                            };
                            let (next, ov) = projected_bytes.overflowing_add(size);
                            if ov {
                                projected_bytes = u64::MAX;
                                projected_saturated = true;
                            } else {
                                projected_bytes = next;
                            }
                            policy.check_write_budget(
                                "archive",
                                projected_bytes,
                                projected_saturated,
                                available_space,
                            )?;
                        }
                        continue;
                    }
                    let target = read_kind(&mut objects, id, ObjectKind::Blob)?;
                    if target.is_empty() || target.contains(&0) {
                        return Err(store_corrupt("Invalid archived symlink target"));
                    }
                    live_budget.charge(target.len() as u64)?;
                    member(id, &name, b'2', 0o777, &target, b"")?;
                }
                TreeMode::Gitlink => {
                    member(id, &[name.as_slice(), b"/"].concat(), b'5', 0o755, b"", b"")?;
                }
            }
        }
        if let Prepared::Replay(reader) = prepared
            && reader.read(&mut [0])? != 0
        {
            return Err(store_corrupt("Archive substitution selection changed"));
        }
        archive.finish()?;
        if let Some(gzip) = gzip {
            gzip.finish()?;
        }
        Ok(())
    }

    /// Keep an incomplete archive private until the output lock is synced.
    pub fn archive_to_file(
        &self,
        revision: &BStr,
        prefix: &[u8],
        paths: &[Vec<u8>],
        format: ArchiveFormat,
        options: ArchiveOptions,
        path: &std::path::Path,
    ) -> Result<(), Error> {
        use crate::fsx::{Anchor, FsyncComponent, Kind, Root};
        let leaf = path.file_name().ok_or(Error::UnsupportedCapability(
            "archive output must name a file",
        ))?;
        let name = crate::submodule::native_bytes(leaf)?;
        let parent = path
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or(std::path::Path::new("."));
        let dir = Anchor::open(parent, Root::Worktree)?;
        let previous = dir.lstat(name)?;
        if previous.is_some_and(|meta| !matches!(meta.kind, Kind::File { .. })) {
            return Err(Error::InvalidPath(name.to_vec()));
        }
        let changed = || Error::Other("archive output changed during publication".into());
        let snapshot = || -> Result<_, Error> {
            let digest = if let Some(expected) = previous {
                let (file, meta) = dir.open_read(name)?;
                if meta != expected {
                    return Err(changed());
                }
                Some(crate::store::loose::checksum(
                    crate::store::HashKind::Sha256,
                    file.take(expected.len.saturating_add(1)),
                )?)
            } else {
                None
            };
            if dir.lstat(name)? != previous {
                return Err(changed());
            }
            Ok(digest)
        };
        let baseline = snapshot()?;
        let policy = crate::bomb_guard::BombGuardPolicy::for_repo(self)?;
        let available_space = if policy.enforces_free_space() {
            dir.available_space()?
        } else {
            None
        };
        let export = Export {
            id: self.resolve(revision)?,
            prefix,
            paths,
            format,
            options,
            buffered: false,
            available_space,
        };
        let temp = std::cell::OnceCell::new();
        let mut substitutions = Spool::new(&temp);
        self.walk_archive(&export, Pass::Prepare(&mut substitutions))?;
        let mut reader = substitutions.reader()?;
        let mut lock = crate::write::LockFile::acquire_at(&dir, name, FsyncComponent::Worktree)?;
        {
            let mut output = io::BufWriter::with_capacity(64 * 1024, ArchiveFile(&mut lock));
            self.walk_archive(&export, Pass::Emit(&mut reader, &mut output))?;
            output.flush()?;
        }
        lock.sync_content()?;
        crate::write::failpoint("archive.before-check")?;
        // A live writable mapping can change bytes without changing any
        // lstat field, including the timestamps and generation on APFS.
        if snapshot()? != baseline {
            return Err(changed());
        }
        lock.publish_synced()
    }
}

enum Prepared<'a> {
    Save(&'a mut dyn Write, usize),
    Replay(&'a mut dyn Read),
}

fn read_substitution(reader: &mut dyn Read, path: &[u8]) -> Result<Vec<u8>, Error> {
    let mut size = [0; 8];
    reader.read_exact(&mut size)?;
    if u64::from_le_bytes(size) != path.len() as u64 {
        return Err(store_corrupt("Archive substitution selection changed"));
    }
    let mut name = vec![0; path.len()];
    reader.read_exact(&mut name)?;
    if name != path {
        return Err(store_corrupt("Archive substitution selection changed"));
    }
    reader.read_exact(&mut size)?;
    let mut data = Vec::new();
    let len = u64::from_le_bytes(size);
    if reader.take(len).read_to_end(&mut data)? as u64 != len {
        return Err(store_corrupt("Truncated archive substitution"));
    }
    Ok(data)
}

struct PathSelection<'a> {
    specs: std::collections::BTreeSet<&'a [u8]>,
    all: bool,
}

impl<'a> PathSelection<'a> {
    fn new(paths: &'a [Vec<u8>]) -> Self {
        let mut specs: std::collections::BTreeSet<_> = paths.iter().map(Vec::as_slice).collect();
        let mut all = paths.is_empty();
        for root in [b".".as_slice(), b"./"] {
            all |= specs.remove(root);
        }
        Self { specs, all }
    }

    /// Validate explicit names before the first header, including names under
    /// export-ignored directories. Visit each requested prefix only once and
    /// never read a blob just to check a path.
    fn validate(&self, objects: &mut InspectionObjects, root: ObjectId) -> Result<(), Error> {
        if self.specs.is_empty() {
            return Ok(());
        }
        let mut missing = self.specs.clone();
        let mut pending = vec![(Vec::new(), root, 0usize)];
        let mut visited = 1usize;
        while let Some((prefix, tree, depth)) = pending.pop() {
            let data = read_kind(objects, tree, ObjectKind::Tree)?;
            for entry in decode_tree(&data, tree.kind())? {
                visited += 1;
                if depth >= 256 || visited > 1_000_000 {
                    return Err(store_corrupt("Archive tree traversal limit exceeded"));
                }
                let mut path = [prefix.as_slice(), entry.name].concat();
                missing.remove(path.as_slice());
                if matches!(entry.mode, TreeMode::Tree | TreeMode::Gitlink) {
                    path.push(b'/');
                    missing.remove(path.as_slice());
                    if entry.mode == TreeMode::Tree && self.descends(&path) {
                        pending.push((path, entry.oid.into(), depth + 1));
                    }
                }
                if missing.is_empty() {
                    return Ok(());
                }
            }
        }
        if let Some(path) = missing.first() {
            return Err(Error::InvalidPath(path.to_vec()));
        }
        Ok(())
    }

    fn descends(&self, prefix: &[u8]) -> bool {
        #[cfg(test)]
        PATH_PROBES.with(|probes| probes.set(probes.get() + 1));
        self.specs
            .range::<[u8], _>((
                std::ops::Bound::Excluded(prefix),
                std::ops::Bound::Unbounded,
            ))
            .next()
            .is_some_and(|spec| spec.starts_with(prefix))
    }

    fn visit(&self, path: &[u8], tree: bool, subtree: bool) -> (bool, bool) {
        if path.is_empty() || self.specs.is_empty() || subtree {
            return (true, subtree);
        }
        #[cfg(test)]
        PATH_PROBES.with(|probes| probes.set(probes.get() + 1));
        let exact = self.specs.contains(path);
        if !tree {
            return (exact, false);
        }
        let prefix = [path, b"/"].concat();
        if exact || self.specs.contains(prefix.as_slice()) {
            return (true, true);
        }
        (self.descends(&prefix), false)
    }
}

struct ArchiveFile<'a, 'b>(&'a mut crate::write::LockFile<'b>);

impl Write for ArchiveFile<'_, '_> {
    fn write(&mut self, data: &[u8]) -> io::Result<usize> {
        self.0.write_all(data).map_err(io::Error::other)?;
        Ok(data.len())
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

struct LimitedArchive(Vec<u8>);

impl Write for LimitedArchive {
    fn write(&mut self, data: &[u8]) -> io::Result<usize> {
        if data.len() > MAX_ARCHIVE - self.0.len() {
            return Err(io::Error::other("Archive exceeds output limit"));
        }
        self.0.extend_from_slice(data);
        Ok(data.len())
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

enum Archive<'a> {
    Check,
    Tar(Tar<&'a mut dyn Write>),
    Zip(zip::Zip<'a>),
}

impl Archive<'_> {
    fn finish(self) -> Result<(), Error> {
        match self {
            Archive::Check => {}
            Archive::Tar(tar) => {
                // Two zero headers, then pad to Git's 20-block record size.
                let padding =
                    (tar.position + BLOCK * 2).next_multiple_of(BLOCK * 20) - tar.position;
                tar.bytes.write_all(&[0; BLOCK * 21][..padding])?;
            }
            Archive::Zip(zip) => zip.finish()?,
        }
        Ok(())
    }

    fn entry(
        &mut self,
        id: ObjectId,
        path: &[u8],
        kind: u8,
        permissions: u32,
        link: &[u8],
        data: &[u8],
    ) -> Result<(), Error> {
        match self {
            Self::Check => Ok(()),
            Self::Tar(tar) => tar.entry(id, path, kind, permissions, link, data),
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

fn tar_mask(value: Option<&[u8]>, user: Option<u32>) -> Result<u32, Error> {
    use crate::store::config_query::{ValueError, parse_integer};
    match value {
        None => Ok(0o002),
        Some(b"user") => user
            .map(|mask| mask & 0o777)
            .ok_or(Error::UnsupportedCapability(
                "tar.umask=user requires a caller-supplied file creation mask",
            )),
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

struct Tar<W> {
    mask: u32,
    time: i64,
    bytes: W,
    position: usize,
}

impl<W: Write> Tar<W> {
    fn entry(
        &mut self,
        id: ObjectId,
        path: &[u8],
        kind: u8,
        mode: u32,
        link: &[u8],
        data: &[u8],
    ) -> Result<(), Error> {
        let mut pax = Vec::new();
        let needs_path = ustar_path(path).is_none();
        if (needs_path && std::str::from_utf8(path).is_err())
            || (link.len() > 100 && std::str::from_utf8(link).is_err())
        {
            pax_record(&mut pax, b"hdrcharset", b"BINARY")?;
        }
        let long_name;
        let path = if needs_path {
            pax_record(&mut pax, b"path", path)?;
            long_name = format!("{id}.data");
            long_name.as_bytes()
        } else {
            path
        };
        let long_link;
        let link = if link.len() > 100 {
            pax_record(&mut pax, b"linkpath", link)?;
            long_link = format!("see {id}.paxheader");
            long_link.as_bytes()
        } else {
            link
        };
        if !(0..=0o77777777777).contains(&self.time) {
            pax_record(&mut pax, b"mtime", self.time.to_string().as_bytes())?;
        }
        if !pax.is_empty() {
            self.member(format!("{id}.paxheader").as_bytes(), b'x', 0o666, b"", &pax)?;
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
        header[265..269].copy_from_slice(b"root");
        header[297..301].copy_from_slice(b"root");
        octal(&mut header[329..337], 0)?;
        octal(&mut header[337..345], 0)?;
        let checksum = header.iter().map(|&byte| u64::from(byte)).sum();
        octal(&mut header[148..156], checksum)?;
        self.bytes.write_all(&header)?;
        for chunk in data.chunks(64 * 1024) {
            self.bytes.write_all(chunk)?;
        }
        let padded = data.len().next_multiple_of(BLOCK);
        self.bytes.write_all(&[0; BLOCK][..padded - data.len()])?;
        self.position = (self.position + BLOCK + padded) % (20 * BLOCK);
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

struct Gzip<'a> {
    output: &'a mut dyn Write,
    stream: Deflate,
    input_limit: u64,
    crc: crc32fast::Hasher,
    buffer: Vec<u8>,
}

impl<'a> Gzip<'a> {
    fn new(output: &'a mut dyn Write, buffered: bool) -> io::Result<Self> {
        output.write_all(b"\x1f\x8b\x08\0\0\0\0\0\0\xff")?;
        Ok(Self {
            output,
            input_limit: if buffered {
                MAX_ARCHIVE as u64
            } else {
                u64::MAX
            },
            stream: Deflate::new(6, false, 15),
            crc: crc32fast::Hasher::new(),
            buffer: vec![0; 32 * 1024],
        })
    }

    fn finish(mut self) -> io::Result<()> {
        loop {
            let before = self.stream.total_out();
            let status = self
                .stream
                .compress(&[], &mut self.buffer, DeflateFlush::Finish)
                .map_err(|e| io::Error::other(e.as_str()))?;
            let written = (self.stream.total_out() - before) as usize;
            self.output.write_all(&self.buffer[..written])?;
            if status == Status::StreamEnd {
                break;
            }
            if written == 0 {
                return Err(io::Error::other("incomplete gzip stream"));
            }
        }
        self.output.write_all(&self.crc.finalize().to_le_bytes())?;
        self.output
            .write_all(&(self.stream.total_in() as u32).to_le_bytes())
    }
}

impl Write for Gzip<'_> {
    fn write(&mut self, data: &[u8]) -> io::Result<usize> {
        if data.len() as u64 > self.input_limit - self.stream.total_in() {
            return Err(io::Error::other("Archive exceeds output limit"));
        }
        if data.is_empty() {
            return Ok(0);
        }
        loop {
            let before = (self.stream.total_in(), self.stream.total_out());
            self.stream
                .compress(data, &mut self.buffer, DeflateFlush::NoFlush)
                .map_err(|e| io::Error::other(e.as_str()))?;
            let read = (self.stream.total_in() - before.0) as usize;
            let written = (self.stream.total_out() - before.1) as usize;
            self.output.write_all(&self.buffer[..written])?;
            if read > 0 || written == 0 {
                self.crc.update(&data[..read]);
                return Ok(read);
            }
        }
    }

    fn flush(&mut self) -> io::Result<()> {
        self.output.flush()
    }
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
    let mut bytes = LimitedArchive(Vec::new());
    let temp = std::cell::OnceCell::new();
    let mut zip = zip::Zip::new(seconds, None, &mut bytes, &temp);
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
    zip.finish()?;
    Ok(bytes.0)
}

// Enumerate only the requested metadata directories, never following a
// link or walking into objects, refs, worktrees or submodule repositories.
// Bound both the input bytes (even if highly compressible) and nesting.
fn diagnostic_files(
    zip: &mut zip::Zip<'_>,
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
    fn buffered_gzip_limits_tar_before_compression() -> io::Result<()> {
        let mut data = LimitedArchive(Vec::new());
        let mut encoder = Gzip::new(&mut data, true)?;
        assert_eq!(encoder.input_limit, 512 * 1024 * 1024);
        encoder.input_limit = 8192;
        encoder.write_all(&[0; 8192])?;
        assert!(encoder.write_all(&[0]).is_err());
        encoder.finish()?;
        assert!(data.0.len() < 8192);
        Ok(())
    }

    #[test]
    fn pax_declares_native_bytes_before_path_and_linkpath() -> Result<(), Error> {
        let id = ObjectId::from_hex(&[b'1'; 40])?;
        let native = [0xff; 101];
        for (name, link, field) in [
            (&native[..], b"target".as_slice(), b"path=".as_slice()),
            (b"name", &native, b"linkpath="),
        ] {
            let mut tar = Tar {
                time: 1,
                mask: 2,
                position: 0,
                bytes: Vec::new(),
            };
            tar.entry(id, name, b'2', 0o777, link, b"")?;
            let pax = &tar.bytes[BLOCK..2 * BLOCK];
            let records = pax.split(|&b| b == b'\n').take(2).collect::<Vec<_>>();
            assert!(records[0].ends_with(b" hdrcharset=BINARY"));
            assert!(records[1].ends_with(&[field, &native].concat()));
        }
        Ok(())
    }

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
    fn tar_emits_beyond_the_buffered_interchange_limit_in_fixed_chunks() -> Result<(), Error> {
        #[derive(Default)]
        struct Sink {
            total: usize,
            chunk: usize,
        }
        impl Write for Sink {
            fn write(&mut self, data: &[u8]) -> io::Result<usize> {
                self.total += data.len();
                self.chunk = self.chunk.max(data.len());
                Ok(data.len())
            }
            fn flush(&mut self) -> io::Result<()> {
                Ok(())
            }
        }
        let mut tar = Tar {
            bytes: Sink::default(),
            position: 0,
            time: 1,
            mask: 2,
        };
        let blob = vec![0; 1024 * 1024];
        let id = ObjectId::from_hex(&[b'1'; 40])?;
        for count in 1..=513 {
            tar.entry(id, b"data", b'0', 0o644, b"", &blob)?;
            assert_eq!(tar.bytes.total, count * (BLOCK + blob.len()));
            assert!(tar.bytes.chunk <= 64 * 1024);
        }
        assert!(tar.bytes.total > MAX_ARCHIVE);
        Ok(())
    }

    #[test]
    fn ustar_pax_member_sizes_and_checksums_follow_the_field_boundaries() -> Result<(), Error> {
        for count in [10, 100, 1_000] {
            let mut tar = Tar {
                time: 1,
                mask: 0o022,
                bytes: Vec::new(),
                position: 0,
            };
            let id = ObjectId::from_hex(&[b'1'; 40])?;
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
                tar.entry(id, &path, kind, 0o755, &link, b"")?;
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
                let octal = std::str::from_utf8(&header[148..155])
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
