//! Pack plumbing over the native object database and anchored publication.

use std::{
    collections::{BTreeMap, BTreeSet},
    fs::File,
    io::{self, Read},
    path::Path,
};

use rgit_kernel::oid::{HashKind, ObjectKind, Oid};

use crate::{
    BStr, Error, GraphLimits, ObjectId, Repository,
    fsx::{Anchor, Kind, Root},
    rev_list::RevListOptions,
    store::{
        self, loose, midx,
        odb::{Object, ObjectDatabase, ReadSession},
        pack::{
            transfer::{
                IndexedPack, encode_index, index_ids, index_pack, index_pack_from, verify_pack,
            },
            write::{HEADER, PackWriter},
        },
    },
    transport::quarantine::{Quarantine, links},
    write::{LockFile, failpoint, object::check_object_store},
};

use super::{MAX_METADATA, Storage, boxed, changed, check_file, lower_hex};

const MAX_PACK: u64 = 512 * 1024 * 1024;
const MAX_PACK_OBJECTS: usize = 262_144;
const MIDX: &[u8] = b"multi-pack-index";

#[derive(Default)]
pub struct ObjectCounts {
    pub loose: usize,
    pub loose_bytes: u64,
    pub packed: usize,
    pub packs: usize,
    pub pack_bytes: u64,
    pub prune_packable: usize,
    pub garbage: usize,
    pub garbage_bytes: u64,
    pub garbage_paths: Vec<Vec<u8>>,
}

pub struct VerifiedRecord {
    pub id: ObjectId,
    pub kind: crate::ObjectKind,
    pub offset: u64,
    pub packed_size: u64,
    pub size: usize,
    pub delta: Option<(ObjectId, u8)>,
}

#[derive(Default)]
pub struct PackOptions {
    pub revisions: bool,
    pub all: bool,
    pub delta_base_offset: bool,
}

/// A generated pack and v2 index, ready for streams or anchored publication.
pub struct EncodedPack {
    pub id: ObjectId,
    pub data: Vec<u8>,
    index: Vec<u8>,
}

impl EncodedPack {
    pub fn publish(&self, base: &Path) -> Result<(), Error> {
        let mut stem = base.as_os_str().to_os_string();
        stem.push(format!("-{}", self.id));
        let mut pack_path = stem.clone();
        pack_path.push(".pack");
        stem.push(".idx");
        publish_pair(
            Path::new(&pack_path),
            Path::new(&stem),
            self.data.as_slice(),
            &self.index,
        )
    }
}

impl Repository {
    pub fn count_objects(&self, verbose: bool) -> Result<ObjectCounts, Error> {
        let storage = Storage::open(self)?;
        let mut counts = ObjectCounts::default();
        let mut loose_ids = BTreeSet::new();
        for (prefix, kind) in storage.objects.read_dir(b"")? {
            if kind != Kind::Dir || prefix.len() != 2 || !prefix.iter().copied().all(lower_hex) {
                continue;
            }
            let dir = storage.objects.sub(&prefix)?;
            for (suffix, kind) in dir.read_dir(b"")? {
                let Some(meta) = dir.lstat(&suffix)? else {
                    continue;
                };
                if matches!(kind, Kind::File { .. })
                    && suffix.len() == storage.hash.byte_len() * 2 - 2
                    && suffix.iter().copied().all(lower_hex)
                {
                    counts.loose += 1;
                    counts.loose_bytes += meta.disk_bytes;
                    if verbose {
                        loose_ids
                            .insert(ObjectId::from_hex(&[&prefix[..], &suffix].concat())?.oid());
                    }
                } else if verbose {
                    garbage(&mut counts, &prefix, &suffix, meta.len);
                }
            }
        }
        if verbose && storage.objects.lstat(b"pack")?.is_some() {
            count_packs(&storage, &mut counts, &mut loose_ids)?;
        }
        Ok(counts)
    }

    pub fn all_object_ids(&self, unordered: bool) -> Result<Vec<ObjectId>, Error> {
        let storage = Storage::open(self)?;
        let mut loose = storage.loose()?;
        let packed = ReadSession::new(&storage.db).packed_ids()?;
        let mut ids = Vec::with_capacity(loose.len() + packed.len());
        for id in packed {
            loose.remove(&id);
            ids.push(id.into());
        }
        ids.extend(loose.into_keys().map(ObjectId::from));
        if !unordered {
            ids.sort_unstable();
        }
        Ok(ids)
    }

    pub fn index_pack_stream(
        &self,
        input: impl Read,
        pack: Option<&Path>,
        index: Option<&Path>,
        strict: bool,
    ) -> Result<ObjectId, Error> {
        let storage = Storage::open(self)?;
        preflight(&storage)?;
        if let Some(path) = pack {
            explicit(path)?;
        }
        if let Some(path) = index {
            explicit(path)?;
        }
        let stage = Quarantine::new(&storage.objects).map_err(boxed)?;
        ingest(&stage, input)?;
        let result = decode_pack(stage.open_pack().map_err(boxed)?, Some(self), strict)?;
        if let Some(pack) = pack {
            let default_idx = pack.with_extension("idx");
            publish_pair(
                pack,
                index.unwrap_or(&default_idx),
                stage.open_pack().map_err(boxed)?,
                &result.index,
            )?;
        } else {
            storage.objects.mkdir(b"pack")?;
            storage.objects.sync()?;
            if let Some(index) = index {
                let pack_dir = storage.objects.sub(b"pack")?;
                let name = format!("pack-{}.pack", ObjectId::from(result.hash));
                let (idx_dir, idx_name) = explicit(index)?;
                publish_pair_at(
                    (&pack_dir, name.as_bytes()),
                    (&idx_dir, idx_name),
                    stage.open_pack().map_err(boxed)?,
                    &result.index,
                )?;
            } else {
                stage.stage_index(&result.index).map_err(boxed)?;
                stage.install(result.hash).map_err(boxed)?;
            }
        }
        Ok(result.hash.into())
    }

    pub fn unpack_objects(
        &self,
        input: impl Read,
        dry_run: bool,
        strict: bool,
    ) -> Result<(), Error> {
        let storage = Storage::open(self)?;
        let mut reader = ReadSession::new(&storage.db);
        if dry_run {
            let mut bytes = Vec::new();
            if input.take(MAX_PACK + 1).read_to_end(&mut bytes)? as u64 > MAX_PACK {
                return Err(store::Error::Limit("pack size").into());
            }
            let len = bytes.len() as u64;
            let indexed = index_pack_from(
                io::Cursor::new(bytes),
                len,
                self.object_hash(),
                || Ok(()),
                |id| external_base(&mut reader, id),
            )?;
            return validate_pack(&indexed, Some(self), strict);
        }
        preflight(&storage)?;
        let stage = Quarantine::new(&storage.objects).map_err(boxed)?;
        ingest(&stage, input)?;
        let file = stage.open_pack().map_err(boxed)?;
        let len = file.metadata()?.len();
        let result = index_pack_from(
            file,
            len,
            self.object_hash(),
            || Ok(()),
            |id| external_base(&mut reader, id),
        )?;
        validate_pack(&result, Some(self), strict)?;
        failpoint("pack-plumbing.before-loose")?;
        for object in result.objects.into_values() {
            self.write_loose_object_at(&storage.common, object.kind.into(), &object.data)?;
            failpoint("pack-plumbing.loose-published")?;
        }
        Ok(())
    }

    pub fn pack_objects(
        &self,
        input: impl Read,
        options: PackOptions,
    ) -> Result<EncodedPack, Error> {
        let mut args = Vec::new();
        const INPUT_LIMIT: u64 = 32 * 1024 * 1024;
        if input.take(INPUT_LIMIT + 1).read_to_end(&mut args)? as u64 > INPUT_LIMIT {
            return Err(store::Error::Limit("pack object arguments").into());
        }
        let lines = args
            .split(|&byte| byte == b'\n')
            .map(|line| line.split(|&byte| byte == b' ').next().unwrap_or_default())
            .filter(|line| !line.is_empty());
        let ids: BTreeSet<_> = if options.revisions || options.all {
            let revisions = lines.map(BStr::new).collect::<Vec<_>>();
            let result = self.rev_list(
                &revisions,
                &RevListOptions {
                    all: options.all,
                    objects: true,
                    ..RevListOptions::default()
                },
                GraphLimits::default(),
            )?;
            result
                .commits
                .into_iter()
                .map(|row| row.id.oid())
                .chain(result.objects.into_iter().map(|row| row.id.oid()))
                .collect()
        } else {
            lines
                .map(|line| {
                    let id = ObjectId::from_hex(line)?;
                    if id.kind() != self.object_hash() {
                        return Err(Error::UnsupportedCapability("pack input object format"));
                    }
                    Ok(id.oid())
                })
                .collect::<Result<_, Error>>()?
        };
        if ids.len() > MAX_PACK_OBJECTS {
            return Err(store::Error::Limit("pack object count").into());
        }
        let db = self.inner.object_database()?;
        let mut read = ReadSession::new(&db);
        let mut data = HEADER.to_vec();
        data.extend_from_slice(&(ids.len() as u32).to_be_bytes());
        let mut writer = PackWriter::new(data, MAX_PACK);
        if !options.delta_base_offset {
            writer = writer.without_deltas();
        }
        for id in ids {
            writer.add(id, read.read(id)?)?;
        }
        let (mut data, _, entries) = writer.finish()?;
        let id = loose::checksum(self.object_hash(), data.as_slice())?;
        data.extend_from_slice(id.as_bytes());
        Ok(EncodedPack {
            id: id.into(),
            data,
            index: encode_index(id, &entries)?,
        })
    }

    pub fn write_multi_pack_index(&self) -> Result<(), Error> {
        let storage = Storage::open(self)?;
        preflight(&storage)?;
        if storage.objects.lstat(b"pack")?.is_none() {
            return Ok(());
        }
        let pack = storage.objects.sub(b"pack")?;
        let old = pack.lstat(MIDX)?;
        let files = pack_files(&pack)?;
        let rows = ReadSession::new(&storage.db).physical_pack_inventory(true)?;
        if rows.is_empty() {
            return Ok(());
        }
        let data = midx::encode_v2(storage.hash, &rows)?;
        let mut lock = LockFile::acquire_at(&pack, MIDX)?;
        lock.write_all(&data)?;
        lock.sync_content()?;
        if pack_files(&pack)? != files {
            return Err(changed("pack inventory"));
        }
        check_file(&pack, MIDX, old)?;
        failpoint("pack-plumbing.before-midx")?;
        lock.publish_synced()
    }

    pub fn verify_multi_pack_index(&self) -> Result<(), Error> {
        let storage = Storage::open(self)?;
        if storage.objects.lstat(b"pack/multi-pack-index")?.is_some() {
            ReadSession::new(&storage.db).pack_inventory(true)?;
        }
        Ok(())
    }
}

pub fn verify_pack_file(path: &Path, hash: HashKind) -> Result<Vec<VerifiedRecord>, Error> {
    let pack = path.with_extension("pack");
    let index = path.with_extension("idx");
    let (dir, name) = explicit(&index)?;
    let raw = store::read_optional(&dir, name, MAX_METADATA)?
        .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "pack index"))?;
    Ok(verify_pack(open(&pack)?, raw, hash)?
        .into_iter()
        .map(|row| VerifiedRecord {
            id: row.id.into(),
            kind: row.kind.into(),
            offset: row.offset,
            packed_size: row.packed_size,
            size: row.size,
            delta: row.delta.map(|(id, depth)| (id.into(), depth)),
        })
        .collect())
}

pub fn index_pack_file(
    repo: Option<&Repository>,
    pack: &Path,
    index: &Path,
    strict: bool,
) -> Result<ObjectId, Error> {
    let (pack_dir, pack_name) = explicit(pack)?;
    let (dir, name) = explicit(index)?;
    if pack_dir.id()? == dir.id()? && pack_name.eq_ignore_ascii_case(name) {
        return Err(Error::UnsupportedCapability(
            "pack and index output are the same file",
        ));
    }
    let (file, old_pack) = pack_dir.open_read(pack_name)?;
    let old_index = dir.lstat(name)?;
    let result = decode_pack(file, repo, strict)?;
    let mut lock = LockFile::acquire_at(&dir, name)?;
    lock.write_all(&result.index)?;
    lock.sync_content()?;
    check_file(&pack_dir, pack_name, Some(old_pack))?;
    check_file(&dir, name, old_index)?;
    failpoint("pack-plumbing.before-index")?;
    lock.publish_replacing_readonly()?;
    Ok(result.hash.into())
}

fn decode_pack(file: File, repo: Option<&Repository>, strict: bool) -> Result<IndexedPack, Error> {
    if file.metadata()?.len() > MAX_PACK {
        return Err(store::Error::Limit("pack size").into());
    }
    let hash = repo.map_or(HashKind::Sha1, Repository::object_hash);
    let indexed = index_pack(file, hash, || Ok(()))?;
    validate_pack(&indexed, repo, strict)?;
    Ok(indexed)
}

fn validate_pack(
    indexed: &IndexedPack,
    repo: Option<&Repository>,
    strict: bool,
) -> Result<(), Error> {
    if !strict {
        return Ok(());
    }
    let hash = indexed.hash.kind();
    let db = repo.map(|repo| repo.inner.object_database()).transpose()?;
    let mut read = db.as_ref().map(ReadSession::new);
    let mut checked = BTreeMap::new();
    let mut edges = 0;
    for object in indexed.objects.values() {
        match object.kind {
            ObjectKind::Commit => {
                crate::log_show::Commit::parse(&object.data, hash)?;
            }
            ObjectKind::Tag => {
                crate::log_show::split_message(&object.data)?;
            }
            ObjectKind::Tree | ObjectKind::Blob => {}
        }
        for (target, expected) in links(hash, object).map_err(boxed)? {
            edges += 1;
            if edges > super::MAX_EDGES {
                return Err(store::Error::Limit("pack object links").into());
            }
            let kind = if let Some(object) = indexed.objects.get(&target) {
                object.kind
            } else if let Some(&kind) = checked.get(&target) {
                kind
            } else {
                let kind = read
                    .as_mut()
                    .ok_or_else(|| Error::MissingObject(target.into()))?
                    .read(target)?
                    .kind;
                checked.insert(target, kind);
                kind
            };
            super::expect_kind(Some(expected), kind)?;
        }
    }
    Ok(())
}

fn external_base(
    reader: &mut ReadSession<&ObjectDatabase>,
    id: Oid,
) -> Result<Option<Object>, store::Error> {
    match reader.read(id) {
        Ok(object) => Ok(Some(object)),
        Err(store::Error::MissingObject(_)) => Ok(None),
        Err(error) => Err(error),
    }
}

fn preflight(storage: &Storage<'_>) -> Result<(), Error> {
    storage.mutation_policy()?;
    check_object_store(&storage.common)
}

fn ingest(stage: &Quarantine<'_>, input: impl Read) -> Result<(), Error> {
    let mut file = stage.create_pack().map_err(boxed)?;
    if io::copy(&mut input.take(MAX_PACK + 1), &mut file)? > MAX_PACK {
        return Err(store::Error::Limit("pack size").into());
    }
    file.sync_all()?;
    Ok(())
}

fn explicit(path: &Path) -> Result<(Anchor, &[u8]), Error> {
    let leaf = path
        .file_name()
        .ok_or_else(|| Error::InvalidPath(path.as_os_str().as_encoded_bytes().to_vec()))?;
    let parent = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    Ok((
        Anchor::open(parent, Root::ExplicitDiff)?,
        leaf.as_encoded_bytes(),
    ))
}

fn open(path: &Path) -> Result<File, Error> {
    let (dir, name) = explicit(path)?;
    Ok(dir.open_read(name)?.0)
}

fn publish_pair(pack: &Path, index: &Path, data: impl Read, bytes: &[u8]) -> Result<(), Error> {
    let (pack_dir, pack_name) = explicit(pack)?;
    let (idx_dir, idx_name) = explicit(index)?;
    publish_pair_at((&pack_dir, pack_name), (&idx_dir, idx_name), data, bytes)
}

fn publish_pair_at(
    (pack_dir, pack_name): (&Anchor, &[u8]),
    (idx_dir, idx_name): (&Anchor, &[u8]),
    mut data: impl Read,
    bytes: &[u8],
) -> Result<(), Error> {
    if pack_dir.id()? == idx_dir.id()? && pack_name.eq_ignore_ascii_case(idx_name) {
        return Err(Error::UnsupportedCapability(
            "pack and index output are the same file",
        ));
    }
    let old_index = idx_dir.lstat(idx_name)?;
    let mut idx_lock = LockFile::acquire_at(idx_dir, idx_name)?;
    idx_lock.write_all(bytes)?;
    idx_lock.sync_content()?;
    match pack_dir.lstat(pack_name)? {
        None => {
            let mut pack_lock = LockFile::acquire_at(pack_dir, pack_name)?;
            let mut buffer = [0; 32 * 1024];
            loop {
                let n = data.read(&mut buffer)?;
                if n == 0 {
                    break;
                }
                pack_lock.write_all(&buffer[..n])?;
            }
            pack_lock.commit_new()?;
        }
        Some(_) => {
            let (mut existing, _) = pack_dir.open_read(pack_name)?;
            let mut a = [0; 16 * 1024];
            let mut b = [0; 16 * 1024];
            loop {
                let n = data.read(&mut a)?;
                if n == 0 {
                    break;
                }
                existing.read_exact(&mut b[..n])?;
                if a[..n] != b[..n] {
                    return Err(changed("existing pack"));
                }
            }
            if existing.read(&mut [0])? != 0 {
                return Err(changed("existing pack"));
            }
        }
    }
    check_file(idx_dir, idx_name, old_index)?;
    failpoint("pack-plumbing.before-index")?;
    idx_lock.publish_replacing_readonly()
}

fn pack_files(pack: &Anchor) -> Result<BTreeMap<Vec<u8>, crate::fsx::Meta>, Error> {
    let mut files = BTreeMap::new();
    for (name, _) in pack.read_dir(b"")? {
        if (name.ends_with(b".pack") || name.ends_with(b".idx"))
            && let Some(meta) = pack.lstat(&name)?
        {
            files.insert(name, meta);
        }
    }
    Ok(files)
}

fn garbage(counts: &mut ObjectCounts, dir: &[u8], name: &[u8], size: u64) {
    counts.garbage += 1;
    counts.garbage_bytes += size;
    counts.garbage_paths.push([dir, b"/", name].concat());
}

fn count_packs(
    storage: &Storage<'_>,
    counts: &mut ObjectCounts,
    loose: &mut BTreeSet<Oid>,
) -> Result<(), Error> {
    let dir = storage.objects.sub(b"pack")?;
    let files = dir.read_dir(b"")?.into_iter().collect::<BTreeMap<_, _>>();
    for (name, kind) in &files {
        if matches!(name.as_slice(), MIDX | b"multi-pack-index.d")
            || (name.starts_with(b"multi-pack-index-")
                && (name.ends_with(b".bitmap") || name.ends_with(b".rev")))
        {
            continue;
        }
        let Some((stem, ext)) = name
            .iter()
            .rposition(|&byte| byte == b'.')
            .map(|at| name.split_at(at))
        else {
            if let Some(meta) = dir.lstat(name)? {
                garbage(counts, b"pack", name, meta.len);
            }
            continue;
        };
        let pack = [stem, b".pack"].concat();
        let index = [stem, b".idx"].concat();
        let valid = matches!(kind, Kind::File { .. })
            && matches!(files.get(&pack), Some(Kind::File { .. }))
            && matches!(files.get(&index), Some(Kind::File { .. }));
        if valid && ext == b".idx" {
            let raw = store::read_optional(&dir, &index, MAX_METADATA)?
                .ok_or_else(|| changed("pack index"))?;
            let ids = index_ids(storage.hash, raw)?;
            counts.packs += 1;
            counts.packed += ids.len();
            for path in [&index, &pack] {
                counts.pack_bytes += dir
                    .lstat(path)?
                    .ok_or_else(|| changed("pack inventory"))?
                    .len;
            }
            counts.prune_packable += ids.into_iter().filter(|id| loose.remove(id)).count();
        } else if !(valid
            && matches!(
                ext,
                b".pack" | b".keep" | b".rev" | b".bitmap" | b".mtimes" | b".promisor"
            ))
            && let Some(meta) = dir.lstat(name)?
        {
            garbage(counts, b"pack", name, meta.len);
        }
    }
    Ok(())
}
