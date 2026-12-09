use std::collections::BTreeMap;
use std::io::Read;
use std::path::PathBuf;

use gix::odb::pack;

use rgit_kernel::oid::{HashKind, Oid};
use rgit_kernel::{KernelError, index, tree};

use crate::fsx::{Anchor, Kind};
use crate::{BStr, Error, ObjectId, ObjectKind, Repository};

/// A persisted index entry, including conflict stages and intentional opt-outs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IndexEntry {
    pub path: Vec<u8>,
    pub mode: u32,
    pub id: ObjectId,
    pub stage: u32,
    pub assume_unchanged: bool,
    pub skip_worktree: bool,
    pub intent_to_add: bool,
}

impl Repository {
    pub fn index_entries(&self) -> Result<Vec<IndexEntry>, Error> {
        let index = self.read_index_anchored(&self.git_dir_anchor()?)?;
        Ok(entries(&index))
    }

    /// Flatten a tree, retaining gitlinks and symlinks without visiting worktrees.
    pub fn tree_entries(&self, revision: &BStr) -> Result<Vec<IndexEntry>, Error> {
        let git = self.git_dir_anchor()?;
        let common = self.common_anchor()?;
        crate::write::failpoint("inspect.before-tree-read")?;
        let id = self.inspection_revision(&git, &common, revision)?;
        self.tree_entries_at(&common, id)
    }

    pub(crate) fn head_entries(
        &self,
        git: &Anchor,
        common: &Anchor,
    ) -> Result<Vec<IndexEntry>, Error> {
        match self.inspection_ref(git, common, b"HEAD")? {
            Some(id) => self.tree_entries_at(common, id),
            None => Ok(Vec::new()),
        }
    }

    fn tree_entries_at(&self, common: &Anchor, mut id: ObjectId) -> Result<Vec<IndexEntry>, Error> {
        let mut objects = InspectionObjects::new(self, common)?;
        let hash = self.inner.object_hash();
        let kind = kernel_hash(hash)?;
        for _ in 0..64 {
            let (actual, data) = objects.read(id)?;
            match actual {
                ObjectKind::Tree => {
                    let mut pending = vec![(Vec::new(), data)];
                    let mut entries = Vec::new();
                    while let Some((directory, data)) = pending.pop() {
                        for entry in decode_tree(&data, kind)? {
                            let mut path = directory.clone();
                            path.extend_from_slice(entry.name);
                            validate_path(&path)?;
                            let id = object_id(entry.oid);
                            if entry.mode == tree::TreeMode::Tree {
                                let (actual, data) = objects.read(id)?;
                                if actual != ObjectKind::Tree {
                                    return Err(Error::UnexpectedKind {
                                        expected: ObjectKind::Tree,
                                        actual,
                                    });
                                }
                                path.push(b'/');
                                pending.push((path, data));
                                continue;
                            }
                            entries.push(IndexEntry {
                                path,
                                id,
                                mode: tree_mode_bits(entry.mode),
                                stage: 0,
                                assume_unchanged: false,
                                skip_worktree: false,
                                intent_to_add: false,
                            });
                        }
                    }
                    entries.sort_unstable_by(|a, b| a.path.cmp(&b.path));
                    return Ok(entries);
                }
                ObjectKind::Commit => id = gix::objs::CommitRef::from_bytes(&data, hash)?.tree(),
                ObjectKind::Tag => id = gix::objs::TagRef::from_bytes(&data, hash)?.target(),
                actual => {
                    return Err(Error::UnexpectedKind {
                        expected: ObjectKind::Tree,
                        actual,
                    });
                }
            }
        }
        Err(Error::PeelLimit)
    }

    pub(crate) fn decode_index(
        &self,
        data: &[u8],
        modified: std::time::SystemTime,
    ) -> Result<gix::index::File, Error> {
        use gix::index::entry::{Flags, Mode, Stat, stat::Time};

        let hash = self.inner.object_hash();
        let kind = kernel_hash(hash)?;
        let (body, stored) = index::split_checksum(data, kind)?;
        if stored.as_bytes().iter().any(|&byte| byte != 0) {
            index::verify_checksum(stored, kernel_oid(hash_bytes(hash, body)?)?)?;
        }
        let decoded = index::decode(data, kind);
        let mut state = if let Ok(decoded) = decoded {
            let mut state = gix::index::State::new(hash);
            for entry in decoded.entries {
                let [cs, cn, ms, mn, dev, ino, mode, uid, gid, size] = entry.stat;
                let mut flags = Flags::from_bits_retain(u32::from(entry.stage) << 12);
                flags.set(Flags::ASSUME_VALID, entry.assume_valid);
                flags.set(Flags::SKIP_WORKTREE, entry.skip_worktree);
                flags.set(Flags::INTENT_TO_ADD, entry.intent_to_add);
                state.dangerously_push_entry(
                    Stat {
                        ctime: Time {
                            secs: cs,
                            nsecs: cn,
                        },
                        mtime: Time {
                            secs: ms,
                            nsecs: mn,
                        },
                        dev,
                        ino,
                        uid,
                        gid,
                        size,
                    },
                    object_id(entry.oid),
                    flags,
                    Mode::from_bits_retain(mode),
                    BStr::new(entry.path),
                );
            }
            state
        } else {
            // The kernel covers portable v2/v3 paths. Keep read compatibility
            // for v4 and Unix-only path bytes, and identify split/sparse
            // indexes whose placeholder entries precede the required marker.
            let error = decoded.err().ok_or(KernelError::InvalidIndexHeader)?;
            let v4 = body.starts_with(b"DIRC\0\0\0\x04");
            if !v4
                && !matches!(
                    error,
                    KernelError::InvalidPath
                        | KernelError::InvalidIndexEntry
                        | KernelError::UnsupportedIndexExtension
                )
            {
                return Err(error.into());
            }
            let (state, _) = gix::index::State::from_bytes(
                data,
                modified.into(),
                hash,
                gix::index::decode::Options::default(),
            )
            .map_err(|source| {
                if error == KernelError::InvalidPath {
                    Error::InvalidPath(Vec::new())
                } else if v4 {
                    Error::from(source)
                } else {
                    Error::from(error)
                }
            })?;
            if state.link().is_some() {
                return Err(Error::UnsupportedCapability("split index"));
            }
            if state.is_sparse() {
                return Err(Error::UnsupportedCapability("sparse index"));
            }
            if !v4 {
                if error != KernelError::InvalidPath {
                    return Err(error.into());
                }
                if !cfg!(unix) {
                    // Keep the rejected path in the inspection diagnostic.
                    // Only Unix can admit a name outside the portable subset.
                    let path_error = state
                        .entries()
                        .iter()
                        .find_map(|entry| validate_path(entry.path(&state)).err());
                    return Err(path_error.unwrap_or_else(|| Error::InvalidPath(Vec::new())));
                }
            }
            index::validate_order(&kernel_index_entries(&state)?)?;
            state
        };
        state.set_timestamp(modified.into());
        validate_index_paths(&state)?;
        Ok(gix::index::File::from_state(state, self.inner.index_path()))
    }
}

/// Read primary object data through a held CommonDir/objects handle. Gitoxide
/// decodes already-read bytes; only the existing alternate-store boundary
/// still delegates lookup to the repository ODB.
pub(crate) struct InspectionObjects<'a> {
    repo: &'a Repository,
    objects: Anchor,
    packs: Option<PackSnapshot>,
}

impl<'a> InspectionObjects<'a> {
    pub(crate) fn new(repo: &'a Repository, common: &Anchor) -> Result<Self, Error> {
        Ok(Self {
            repo,
            objects: common.sub(b"objects")?,
            packs: None,
        })
    }

    pub(crate) fn read(&mut self, id: ObjectId) -> Result<(ObjectKind, Vec<u8>), Error> {
        if id.is_empty_tree() {
            return Ok((ObjectKind::Tree, Vec::new()));
        }
        if let Some(loose) = crate::write::read_inspection_loose(&self.objects, &id)? {
            return Ok(loose);
        }
        if self.packs.is_none() {
            self.packs = Some(PackSnapshot::read(&self.objects, id.kind())?);
        }
        if let Some(packs) = &mut self.packs
            && let Some(object) = packs.find(id)?
        {
            return Ok(object);
        }
        match self.objects.lstat(b"info/alternates")? {
            None => Err(Error::MissingObject(id)),
            Some(meta) if matches!(meta.kind, Kind::File { .. }) => {
                let mut alternate = self.repo.inner.find_object(id)?;
                Ok((alternate.kind, std::mem::take(&mut alternate.data)))
            }
            Some(_) => Err(Error::UnsupportedCapability(
                "symlink or special alternates file",
            )),
        }
    }
}

type PackIndex = pack::index::File<Vec<u8>>;
type MultiPackIndex = pack::multi_index::File<Vec<u8>>;
type PackData = pack::data::File<Vec<u8>>;

struct PackSnapshot {
    directory: Option<Anchor>,
    indexes: Vec<(Vec<u8>, PackIndex)>,
    multi: Option<MultiPackIndex>,
    loaded: Option<(Vec<u8>, PackData)>,
}

impl PackSnapshot {
    fn read(objects: &Anchor, hash: gix::hash::Kind) -> Result<Self, Error> {
        let directory = objects
            .lstat(b"pack")?
            .map(|_| objects.sub(b"pack"))
            .transpose()?;
        let mut indexes = Vec::new();
        let mut multi = None;
        if let Some(directory) = &directory {
            crate::write::failpoint("inspect.before-pack-read")?;
            for (name, kind) in directory.read_dir(b"")? {
                if !name.ends_with(b".idx") && name != b"multi-pack-index" {
                    continue;
                }
                if !matches!(kind, Kind::File { .. }) {
                    return Err(Error::UnsupportedCapability(
                        "symlink or special pack index",
                    ));
                }
                let (bytes, label) = pack_bytes(directory, &name)?;
                if name == b"multi-pack-index" {
                    multi = Some(MultiPackIndex::from_data(bytes, label, None)?);
                } else {
                    let pack = pack_name(&name)?;
                    indexes.push((pack, PackIndex::from_data(bytes, label, hash)?));
                }
            }
        }
        Ok(Self {
            directory,
            indexes,
            multi,
            loaded: None,
        })
    }

    fn find(&mut self, id: ObjectId) -> Result<Option<(ObjectKind, Vec<u8>)>, Error> {
        let mut location = self
            .indexes
            .iter()
            .enumerate()
            .find_map(|(i, (name, index))| {
                let position = index.lookup(id)?;
                Some((name.clone(), index.pack_offset_at_index(position), Some(i)))
            });
        if location.is_none()
            && let Some(multi) = &self.multi
            && let Some(position) = multi.lookup(id)
        {
            let (pack, offset) = multi.pack_id_and_pack_offset_at_index(position)?;
            let name = multi
                .index_names()
                .get(pack as usize)
                .ok_or(KernelError::InvalidOid)?
                .as_os_str()
                .as_encoded_bytes();
            location = Some((pack_name(name)?, offset, None));
        }
        let Some((name, offset, index)) = location else {
            return Ok(None);
        };
        if self
            .loaded
            .as_ref()
            .is_none_or(|(loaded, _)| *loaded != name)
        {
            let directory = self.directory.as_ref().ok_or(Error::MissingObject(id))?;
            let (bytes, label) = pack_bytes(directory, &name)?;
            self.loaded = Some((name.clone(), PackData::from_data(bytes, label, id.kind())?));
        }
        let (_, pack) = self.loaded.as_ref().ok_or(Error::MissingObject(id))?;
        let index = index.map(|i| &self.indexes[i].1);
        let base = |base: &gix::hash::oid, _: &mut Vec<u8>| {
            use pack::data::decode::entry::ResolvedBase;
            if let Some(index) = index
                && let Some(position) = index.lookup(base)
            {
                return Ok(Some(ResolvedBase::InPack(
                    pack.entry(index.pack_offset_at_index(position))?,
                )));
            }
            if let Some(multi) = &self.multi
                && let Some(position) = multi.lookup(base)
            {
                let (base_pack, offset) = multi.pack_id_and_pack_offset_at_index(position)?;
                if let Some(index_name) = multi.index_names().get(base_pack as usize)
                    && pack_name(index_name.as_os_str().as_encoded_bytes())
                        .map_err(gix::Error::from_error)?
                        == name
                {
                    return Ok(Some(ResolvedBase::InPack(pack.entry(offset)?)));
                }
            }
            Ok(None)
        };
        let mut data = Vec::new();
        let decoded = pack.decode_entry(
            pack.entry(offset)?,
            &mut data,
            &mut Default::default(),
            &base,
            &mut pack::cache::Never,
        )?;
        if crate::write::hash_object(id.kind(), decoded.kind, &data)? != id {
            return Err(gix::error::corruption("packed object hash mismatch")
                .corrupted_error()
                .into());
        }
        Ok(Some((decoded.kind, data)))
    }
}

fn pack_name(index: &[u8]) -> Result<Vec<u8>, Error> {
    let stem = index
        .strip_suffix(b".idx")
        .ok_or_else(|| Error::InvalidPath(index.to_vec()))?;
    rgit_kernel::path::validate_component(stem).map_err(|_| Error::InvalidPath(index.to_vec()))?;
    Ok([stem, b".pack"].concat())
}

fn pack_bytes(directory: &Anchor, name: &[u8]) -> Result<(Vec<u8>, PathBuf), Error> {
    let (mut file, _) = directory.open_read(name)?;
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes)?;
    let label = directory
        .display_path()
        .join(gix::path::from_bstr(BStr::new(name))?);
    Ok((bytes, label))
}

/// A file and its child can coexist in different conflict stages only.
fn validate_index_paths(index: &gix::index::State) -> Result<(), Error> {
    let mut paths = BTreeMap::<&[u8], u8>::new();
    for entry in index.entries() {
        let path = entry.path(index);
        validate_path(path)?;
        if !matches!(entry.mode.bits(), 0o100644 | 0o100755 | 0o120000 | 0o160000) {
            return Err(KernelError::InvalidIndexEntry.into());
        }
        *paths.entry(path).or_default() |= 1 << entry.stage_raw();
    }
    for (path, stages) in &paths {
        for (offset, byte) in path.iter().enumerate() {
            if *byte == b'/'
                && let Some(parent) = paths.get(&path[..offset])
                && (stages & parent != 0 || (stages | parent) & 1 != 0)
            {
                return Err(gix::error::corruption(
                    "Index contains a file/directory conflict in one stage",
                )
                .corrupted_error()
                .into());
            }
        }
    }
    Ok(())
}

pub(crate) fn entries(index: &gix::index::State) -> Vec<IndexEntry> {
    use gix::index::entry::Flags;
    index
        .entries()
        .iter()
        .map(|entry| IndexEntry {
            path: entry.path(index).to_vec(),
            mode: entry.mode.bits(),
            id: entry.id,
            stage: entry.stage_raw(),
            assume_unchanged: entry.flags.contains(Flags::ASSUME_VALID),
            skip_worktree: entry.flags.contains(Flags::SKIP_WORKTREE),
            intent_to_add: entry.flags.contains(Flags::INTENT_TO_ADD),
        })
        .collect()
}

pub(crate) fn kernel_index_entries(
    state: &gix::index::State,
) -> Result<Vec<index::Entry<'_>>, Error> {
    use gix::index::entry::Flags;
    state
        .entries()
        .iter()
        .map(|entry| {
            let stat = entry.stat;
            Ok(index::Entry {
                stat: [
                    stat.ctime.secs,
                    stat.ctime.nsecs,
                    stat.mtime.secs,
                    stat.mtime.nsecs,
                    stat.dev,
                    stat.ino,
                    entry.mode.bits(),
                    stat.uid,
                    stat.gid,
                    stat.size,
                ],
                oid: kernel_oid(entry.id)?,
                path: entry.path(state),
                stage: entry.stage_raw() as u8,
                assume_valid: entry.flags.contains(Flags::ASSUME_VALID),
                skip_worktree: entry.flags.contains(Flags::SKIP_WORKTREE),
                intent_to_add: entry.flags.contains(Flags::INTENT_TO_ADD),
            })
        })
        .collect()
}

pub(crate) fn validate_path(path: &[u8]) -> Result<(), Error> {
    if rgit_kernel::path::validate_path(path).is_err() {
        #[cfg(unix)]
        if path.split(|&byte| byte == b'/').all(valid_unix_component) {
            return Ok(());
        }
        return Err(Error::InvalidPath(path.to_vec()));
    }
    // Windows device names and pathname characters are a platform
    // capability check beyond the kernel's portable .git-alias policy.
    #[cfg(windows)]
    for component in path.split(|&byte| byte == b'/') {
        gix::validate::path::component(
            BStr::new(component),
            None,
            gix::validate::path::component::Options {
                protect_windows: true,
                protect_hfs: false,
                protect_ntfs: false,
            },
        )
        .map_err(|_| Error::InvalidPath(path.to_vec()))?;
    }
    Ok(())
}

/// Backslash, colon and trailing dots/spaces are literal bytes for descriptor
/// operations on Unix. Recheck a portable spelling so this exception does not
/// admit Git-directory aliases, traversal, NUL, or empty components.
#[cfg(unix)]
fn valid_unix_component(component: &[u8]) -> bool {
    if rgit_kernel::path::validate_component(component).is_ok() {
        return true;
    }
    let end = component
        .iter()
        .rposition(|&byte| !matches!(byte, b'.' | b' '));
    let stem = &component[..end.map_or(0, |position| position + 1)];
    if stem.is_empty() {
        // A name consisting solely of dots/spaces is literal on Unix, except
        // for the two special directory entries.
        return !matches!(component, b"" | b"." | b"..");
    }
    let portable: Vec<_> = stem
        .iter()
        .map(|&byte| {
            if matches!(byte, b'\\' | b':') {
                b'_'
            } else {
                byte
            }
        })
        .collect();
    rgit_kernel::path::validate_component(&portable).is_ok()
}

fn decode_tree(data: &[u8], kind: HashKind) -> Result<Vec<tree::TreeEntry<'_>>, Error> {
    match tree::decode(data, kind) {
        Ok(entries) => Ok(entries),
        #[cfg(unix)]
        Err(KernelError::InvalidPath) => {
            let mut entries = Vec::new();
            let mut names = std::collections::BTreeSet::new();
            for entry in gix::objs::TreeRef::from_bytes(
                data,
                match kind {
                    HashKind::Sha1 => gix::hash::Kind::Sha1,
                    HashKind::Sha256 => gix::hash::Kind::Sha256,
                },
            )?
            .entries
            {
                if entry.filename.contains(&b'/') || !valid_unix_component(entry.filename) {
                    return Err(Error::InvalidPath(entry.filename.to_vec()));
                }
                let mode = tree_mode(u32::from(entry.mode.value()))?;
                let entry = tree::TreeEntry {
                    mode,
                    name: entry.filename,
                    oid: kernel_oid(entry.oid.to_owned())?,
                };
                if !names.insert(entry.name)
                    || entries
                        .last()
                        .is_some_and(|previous| tree::compare(previous, &entry).is_ge())
                {
                    return Err(KernelError::InvalidTreeOrder.into());
                }
                entries.push(entry);
            }
            Ok(entries)
        }
        Err(error) => Err(error.into()),
    }
}

pub(crate) fn encode_tree(
    entries: &[tree::TreeEntry<'_>],
    hash: gix::hash::Kind,
) -> Result<Vec<u8>, Error> {
    match tree::encode(entries, kernel_hash(hash)?) {
        Ok(bytes) => Ok(bytes),
        #[cfg(unix)]
        Err(KernelError::InvalidPath) => {
            use gix::objs::{
                WriteTo,
                tree::{Entry, EntryKind},
            };

            let mut tree = gix::objs::Tree::empty();
            for entry in entries {
                if entry.name.contains(&b'/') || !valid_unix_component(entry.name) {
                    return Err(Error::InvalidPath(entry.name.to_vec()));
                }
                let mode = match entry.mode {
                    tree::TreeMode::Tree => EntryKind::Tree,
                    tree::TreeMode::File => EntryKind::Blob,
                    tree::TreeMode::Executable => EntryKind::BlobExecutable,
                    tree::TreeMode::Symlink => EntryKind::Link,
                    tree::TreeMode::Gitlink => EntryKind::Commit,
                };
                tree.entries.push(Entry {
                    mode: mode.into(),
                    filename: entry.name.into(),
                    oid: object_id(entry.oid),
                });
            }
            let mut bytes = Vec::new();
            tree.write_to(&mut bytes)?;
            Ok(bytes)
        }
        Err(error) => Err(error.into()),
    }
}

pub(crate) fn tree_mode(mode: u32) -> Result<tree::TreeMode, Error> {
    match mode {
        0o040000 => Ok(tree::TreeMode::Tree),
        0o100644 => Ok(tree::TreeMode::File),
        0o100755 => Ok(tree::TreeMode::Executable),
        0o120000 => Ok(tree::TreeMode::Symlink),
        0o160000 => Ok(tree::TreeMode::Gitlink),
        _ => Err(KernelError::InvalidTreeMode.into()),
    }
}

pub(crate) fn kernel_hash(hash: gix::hash::Kind) -> Result<HashKind, Error> {
    match hash {
        gix::hash::Kind::Sha1 => Ok(HashKind::Sha1),
        gix::hash::Kind::Sha256 => Ok(HashKind::Sha256),
        _ => Err(Error::UnsupportedCapability("object hash algorithm")),
    }
}

pub(crate) fn kernel_oid(id: ObjectId) -> Result<Oid, Error> {
    Ok(Oid::from_bytes(kernel_hash(id.kind())?, id.as_slice())?)
}

pub(crate) fn object_id(oid: Oid) -> ObjectId {
    match oid {
        Oid::Sha1(bytes) => ObjectId::Sha1(bytes),
        Oid::Sha256(bytes) => ObjectId::Sha256(bytes),
    }
}

pub(crate) fn hash_bytes(hash: gix::hash::Kind, data: &[u8]) -> Result<ObjectId, Error> {
    let mut hasher = gix::hash::hasher(hash);
    hasher.update(data);
    Ok(hasher.try_finalize().map_err(gix::Error::from_error)?)
}

fn tree_mode_bits(mode: tree::TreeMode) -> u32 {
    match mode {
        tree::TreeMode::Tree => 0o040000,
        tree::TreeMode::File => 0o100644,
        tree::TreeMode::Executable => 0o100755,
        tree::TreeMode::Symlink => 0o120000,
        tree::TreeMode::Gitlink => 0o160000,
    }
}
