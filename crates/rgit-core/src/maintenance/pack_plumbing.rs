//! Pack plumbing over the native object database and anchored publication.

use std::{
    collections::{BTreeMap, BTreeSet},
    fs::File,
    io::{self, Read, Write},
    path::Path,
};

use rgit_kernel::oid::{HashKind, ObjectKind, Oid};

use crate::{
    BStr, Error, GraphLimits, ObjectId, Repository,
    fsx::{Anchor, Kind, Root},
    rev_list::{MissingAction, ObjectFilter, RevListOptions},
    store::{
        self, loose, midx,
        odb::{Object, ObjectDatabase, ReadSession},
        pack::{
            MAX_PACK_OBJECTS, MAX_STREAM_PACK, StreamIndex, index_stream,
            transfer::{
                IndexedPack, encode_index_with_limit, index_ids, index_pack, index_pack_from,
                reformat_index, verify_pack,
            },
            write::{HEADER, PackWriter},
        },
    },
    transport::quarantine::{Quarantine, links},
    write::{LockFile, failpoint, object::check_object_store},
};

use super::{Storage, boxed, changed, check_file, lower_hex};

const MAX_BUFFERED_PACK: u64 = 512 * 1024 * 1024;
const MIDX: &[u8] = b"multi-pack-index";

/// Options for `multi-pack-index write`.
#[derive(Clone, Debug, Default)]
pub struct MidxWriteOptions {
    /// Also write `multi-pack-index-<checksum>.bitmap`.
    pub bitmap: bool,
    /// The `pack-*.pack` or `pack-*.idx` name to prefer for duplicates.
    pub preferred_pack: Option<Vec<u8>>,
}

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
    /// Zlib compression for newly encoded records. -1 selects the default.
    pub compression: Option<i32>,
    pub cruft: bool,
    pub depth: Option<u32>,
    pub window: Option<usize>,
    pub revisions: bool,
    pub stdin_packs: bool,
    pub incremental: bool,
    pub include_tag: bool,
    pub delta_islands: bool,
    pub filter: Option<ObjectFilter>,
    pub missing: MissingAction,
    pub offset_limit: Option<u32>,
    pub all: bool,
    pub delta_base_offset: bool,
    pub no_reuse_delta: bool,
    pub no_reuse_object: bool,
    /// Delta against objects of excluded (`^`) revisions without sending them.
    pub thin: bool,
    /// Force revision enumeration through the ordinary walk.
    pub no_bitmap: bool,
}

/// Bounds the objects a thin pack may use as unsent delta bases.
const MAX_THIN_BASES: usize = 4_096;
const MAX_THIN_BASE_BYTES: usize = 64 * 1024 * 1024;

/// A generated pack and v2 index, ready for streams or anchored publication.
pub struct EncodedPack {
    pub id: ObjectId,
    pub data: Vec<u8>,
    index: Vec<u8>,
}

impl EncodedPack {
    pub fn is_empty(&self) -> bool {
        self.data[8..12] == [0; 4]
    }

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
        self.index_pack_stream_with(input, pack, index, strict, false)
    }

    /// Index a pack from a stream. With `fix_thin`, REF_DELTA bases missing
    /// from the pack are read from the object database and appended as full
    /// objects, so the published pack is self-contained.
    pub fn index_pack_stream_with(
        &self,
        input: impl Read,
        pack: Option<&Path>,
        index: Option<&Path>,
        strict: bool,
        fix_thin: bool,
    ) -> Result<ObjectId, Error> {
        self.index_pack_stream_with_limit(input, pack, index, strict, fix_thin, None)
    }

    pub fn index_pack_stream_with_limit(
        &self,
        input: impl Read,
        pack: Option<&Path>,
        index: Option<&Path>,
        strict: bool,
        fix_thin: bool,
        offset_limit: Option<u32>,
    ) -> Result<ObjectId, Error> {
        let storage = Storage::open(self)?;
        preflight(&storage)?;
        if let Some(path) = pack {
            explicit(path)?;
        }
        if let Some(path) = index {
            explicit(path)?;
        }
        let received = Quarantine::new(&storage.objects).map_err(boxed)?;
        ingest(&received, input)?;
        let thickened;
        let (stage, mut result) = match fix_thin
            .then(|| self.thicken(&storage, &received))
            .transpose()?
            .flatten()
        {
            Some((bytes, result)) => {
                thickened = Quarantine::new(&storage.objects).map_err(boxed)?;
                let mut file = thickened.create_pack().map_err(boxed)?;
                file.write_all(&bytes)?;
                file.sync_all()?;
                validate_pack(&result, Some(self), strict)?;
                (
                    &thickened,
                    StreamIndex {
                        hash: result.hash,
                        index: result.index,
                    },
                )
            }
            None => {
                let result = decode_pack(received.open_pack().map_err(boxed)?, Some(self), strict)?;
                (&received, result)
            }
        };
        result.index = reformat_index(result.hash, result.index, offset_limit)?;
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

    /// Rewrite a thin received pack with its external bases appended, or
    /// return `None` when it is already self-contained.
    fn thicken(
        &self,
        storage: &Storage<'_>,
        stage: &Quarantine<'_>,
    ) -> Result<Option<(Vec<u8>, IndexedPack)>, Error> {
        let hash = self.object_hash();
        let mut reader = ReadSession::new(&storage.db);
        let file = stage.open_pack().map_err(boxed)?;
        let len = file.metadata()?.len();
        let indexed = index_pack_from(
            file,
            len,
            hash,
            || Ok(()),
            |id| external_base(&mut reader, id),
        )?;
        let missing: BTreeSet<Oid> = indexed
            .records
            .iter()
            .filter_map(|record| record.delta.map(|(base, _)| base))
            .filter(|base| !indexed.objects.contains_key(base))
            .collect();
        if missing.is_empty() {
            return Ok(None);
        }
        let mut bytes = Vec::new();
        if stage
            .open_pack()
            .map_err(boxed)?
            .take(MAX_BUFFERED_PACK + 1)
            .read_to_end(&mut bytes)? as u64
            > MAX_BUFFERED_PACK
        {
            return Err(store::Error::Limit("pack size").into());
        }
        bytes.truncate(bytes.len().saturating_sub(hash.byte_len()));
        let count = bytes
            .get(8..12)
            .and_then(|count| <[u8; 4]>::try_from(count).ok())
            .map(u32::from_be_bytes)
            .and_then(|count| u32::try_from(missing.len()).ok()?.checked_add(count))
            .filter(|&count| count as usize <= MAX_PACK_OBJECTS)
            .ok_or(store::Error::Limit("pack object count"))?;
        bytes[8..12].copy_from_slice(&count.to_be_bytes());
        for id in missing {
            let object = reader.read(id)?;
            store::pack::transfer::full_object_header(&mut bytes, object.kind, object.data.len());
            crate::write::object::compress_object(&mut bytes, b"", &object.data)?;
            if bytes.len() as u64 > MAX_BUFFERED_PACK {
                return Err(store::Error::Limit("pack size").into());
            }
        }
        let sum = loose::checksum(hash, bytes.as_slice())?;
        bytes.extend_from_slice(sum.as_bytes());
        let len = bytes.len() as u64;
        let result = index_pack_from(io::Cursor::new(&bytes), len, hash, || Ok(()), |_| Ok(None))?;
        Ok(Some((bytes, result)))
    }

    pub fn unpack_objects(
        &self,
        input: impl Read,
        dry_run: bool,
        strict: bool,
    ) -> Result<(), Error> {
        self.unpack_objects_with(input, dry_run, strict, false)
    }

    /// Unpack loose objects. With `recover`, write every object that could be
    /// decoded before the first unreadable record and skip unresolved deltas.
    pub fn unpack_objects_with(
        &self,
        input: impl Read,
        dry_run: bool,
        strict: bool,
        recover: bool,
    ) -> Result<(), Error> {
        if recover {
            return self.unpack_recovered(input, dry_run, strict);
        }
        let storage = Storage::open(self)?;
        let mut reader = ReadSession::new(&storage.db);
        if dry_run {
            let mut bytes = Vec::new();
            if input.take(MAX_BUFFERED_PACK + 1).read_to_end(&mut bytes)? as u64 > MAX_BUFFERED_PACK
            {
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

    fn unpack_recovered(&self, input: impl Read, dry_run: bool, strict: bool) -> Result<(), Error> {
        let storage = Storage::open(self)?;
        let mut reader = ReadSession::new(&storage.db);
        let mut bytes = Vec::new();
        if input.take(MAX_BUFFERED_PACK + 1).read_to_end(&mut bytes)? as u64 > MAX_BUFFERED_PACK {
            return Err(store::Error::Limit("pack size").into());
        }
        let len = bytes.len() as u64;
        let hash = self.object_hash();
        // An intact pack takes the strict path; a damaged one still reports
        // its decoding error after the recoverable objects are written.
        let damage = index_pack_from(
            io::Cursor::new(&bytes),
            len,
            hash,
            || Ok(()),
            |id| external_base(&mut reader, id),
        )
        .err();
        let result = store::pack::transfer::recover_pack_objects(
            io::Cursor::new(&bytes),
            len,
            hash,
            |id| external_base(&mut reader, id),
        )?;
        validate_pack(&result, Some(self), strict)?;
        if !dry_run {
            preflight(&storage)?;
            failpoint("pack-plumbing.before-loose")?;
            for object in result.objects.into_values() {
                self.write_loose_object_at(&storage.common, object.kind.into(), &object.data)?;
                failpoint("pack-plumbing.loose-published")?;
            }
        }
        damage.map_or(Ok(()), |error| Err(error.into()))
    }

    pub fn pack_objects(
        &self,
        input: impl Read,
        options: PackOptions,
    ) -> Result<EncodedPack, Error> {
        let compression = match options.compression.unwrap_or(-1) {
            -1 => 6,
            level @ 0..=9 => level as u8,
            level => {
                return Err(Error::Other(
                    format!("bad pack compression level {level}").into(),
                ));
            }
        };
        let mut args = Vec::new();
        const INPUT_LIMIT: u64 = 32 * 1024 * 1024;
        if input.take(INPUT_LIMIT + 1).read_to_end(&mut args)? as u64 > INPUT_LIMIT {
            return Err(store::Error::Limit("pack object arguments").into());
        }
        let lines = args
            .split(|&byte| byte == b'\n')
            .map(|line| line.split(|&byte| byte == b' ').next().unwrap_or_default())
            .filter(|line| !line.is_empty());
        if options.thin && !options.revisions {
            return Err(Error::UnsupportedCapability(
                "pack-objects --thin without --revs",
            ));
        }
        let mut excluded = lines
            .clone()
            .filter_map(|line| line.strip_prefix(b"^"))
            .peekable();
        let mut ids: BTreeSet<_> = if options.stdin_packs || options.cruft {
            self.stdin_pack_ids(
                args.split(|&byte| byte == b'\n')
                    .filter(|line| !line.is_empty()),
                options.cruft,
            )?
        } else if options.revisions || options.all {
            let revisions = lines.map(BStr::new).collect::<Vec<_>>();
            self.pack_revision_ids(&revisions, &options)?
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
        let db = self.inner.object_database()?;
        let mut read = ReadSession::new(&db);
        if options.incremental {
            for id in read.packed_ids()? {
                ids.remove(&id);
            }
        }
        if options.include_tag && !ids.is_empty() {
            for reference in self.inner.references()? {
                if !reference.name.starts_with(b"refs/tags/") || ids.contains(&reference.oid) {
                    continue;
                }
                let (target, _) = read.peel(reference.oid, None)?;
                if !ids.contains(&target) {
                    continue;
                }
                // Peeling checked the chain and bounded its depth. Include
                // intermediate tags even if they lack a ref of their own.
                let mut tag = reference.oid;
                while tag != target && ids.insert(tag) {
                    let object = read.read(tag)?;
                    tag = links(self.object_hash(), &object)
                        .map_err(boxed)?
                        .first()
                        .ok_or(store::Error::Malformed("missing tag target"))?
                        .0;
                }
            }
        }
        if ids.len() > MAX_PACK_OBJECTS {
            return Err(store::Error::Limit("pack object count").into());
        }
        let mut data = HEADER.to_vec();
        data.extend_from_slice(&(ids.len() as u32).to_be_bytes());
        let mut writer = PackWriter::new(data, MAX_BUFFERED_PACK).with_compression(compression);
        if options.delta_islands {
            // A full record is independent of every other island. Do not
            // introduce or reuse dependencies across ref groups.
            writer = writer.without_deltas();
        } else if options.thin && excluded.peek().is_some() {
            let mut bases = Vec::new();
            let mut bytes = 0usize;
            let mut seen = BTreeSet::new();
            'boundary: for revision in excluded {
                let edge = self.rev_list(
                    &[BStr::new(revision)],
                    &RevListOptions {
                        objects: true,
                        max_count: Some(1),
                        ..RevListOptions::default()
                    },
                    GraphLimits::default(),
                )?;
                for row in edge.objects {
                    let id = row.id.oid();
                    if ids.contains(&id) || !seen.insert(id) {
                        continue;
                    }
                    let object = read.read(id)?;
                    if !matches!(object.kind, ObjectKind::Blob | ObjectKind::Tree) {
                        continue;
                    }
                    bytes = bytes.saturating_add(object.data.len());
                    if bases.len() == MAX_THIN_BASES || bytes > MAX_THIN_BASE_BYTES {
                        break 'boundary;
                    }
                    bases.push((id, object));
                }
            }
            writer = writer.with_thin_bases(bases, options.delta_base_offset);
        } else if !options.delta_base_offset {
            writer = writer.without_deltas();
        }
        writer = writer.with_limits(options.depth, options.window);
        let reused = if options.no_reuse_object {
            BTreeSet::new()
        } else {
            read.reuse_selected(
                &ids,
                &mut writer,
                !options.no_reuse_delta && !options.delta_islands,
                |_, _| Ok::<_, Error>(()),
            )?
        };
        for &id in ids.difference(&reused) {
            writer.add(id, read.read(id)?)?;
        }
        let (mut data, _, entries) = writer.finish()?;
        let id = loose::checksum(self.object_hash(), data.as_slice())?;
        data.extend_from_slice(id.as_bytes());
        Ok(EncodedPack {
            id: id.into(),
            data,
            index: encode_index_with_limit(id, &entries, options.offset_limit)?,
        })
    }

    fn stdin_pack_ids<'a>(
        &self,
        lines: impl Iterator<Item = &'a [u8]>,
        cruft: bool,
    ) -> Result<BTreeSet<Oid>, Error> {
        let db = self.inner.object_database()?;
        let packs = ReadSession::new(&db).physical_pack_inventory(false)?;
        // Resolve names against the anchored local inventory. Never open a path
        // supplied on stdin. Deduplicate names before enumerating pack rows.
        let mut selected = BTreeMap::new();
        for line in lines {
            let (excluded, name) = if cruft {
                (
                    !line.starts_with(b"-"),
                    line.strip_prefix(b"-").unwrap_or(line),
                )
            } else {
                (
                    line.starts_with(b"^"),
                    line.strip_prefix(b"^").unwrap_or(line),
                )
            };
            let stem = name
                .strip_suffix(b".pack")
                .ok_or(Error::UnsupportedCapability("expected pack name"))?;
            let index = [stem, b".idx"].concat();
            if !packs.contains_key(&index) {
                return Err(Error::UnsupportedCapability("unknown input pack"));
            }
            selected
                .entry(index)
                .and_modify(|skip: &mut bool| *skip |= excluded)
                .or_insert(excluded);
        }
        // Cruft input lists retiring packs with '-' and surviving packs
        // without a prefix. Unlisted packs survive. Loose objects are
        // candidates unless already present in a surviving pack.
        let mut ids = BTreeSet::new();
        if cruft {
            ids.extend(Storage::open(self)?.loose()?.into_keys());
            for name in packs.keys() {
                selected.entry(name.clone()).or_insert(true);
            }
        }
        for (index, skip) in &selected {
            if !skip {
                ids.extend(packs[index].keys().copied());
            }
        }
        for (index, skip) in selected {
            if skip {
                for id in packs[&index].keys() {
                    ids.remove(id);
                }
            }
        }
        Ok(ids)
    }

    fn pack_revision_ids(
        &self,
        revisions: &[&BStr],
        options: &PackOptions,
    ) -> Result<BTreeSet<Oid>, Error> {
        if !options.no_bitmap
            && options.filter.is_none()
            && options.missing == MissingAction::Error
            && let Some(objects) = self.pack_bitmap_ids(revisions, options.all)?
        {
            return Ok(objects.into_iter().map(|(_, id)| id).collect());
        }
        let result = self.rev_list(
            revisions,
            &RevListOptions {
                all: options.all,
                filter: options.filter.clone(),
                missing: options.missing,
                objects: true,
                ..RevListOptions::default()
            },
            GraphLimits::default(),
        )?;
        Ok(result
            .commits
            .into_iter()
            .map(|row| row.id.oid())
            .chain(result.objects.into_iter().map(|row| row.id.oid()))
            .collect())
    }

    fn pack_bitmap_ids(
        &self,
        revisions: &[&BStr],
        all: bool,
    ) -> Result<Option<Vec<(ObjectKind, Oid)>>, Error> {
        let common = self.common_anchor()?;
        let Some(files) = store::bitmap::BitmapFiles::open(&common.sub(b"objects")?)? else {
            return Ok(None);
        };
        if !self
            .history_boundaries(&common, GraphLimits::default())?
            .is_empty()
            || !crate::replace::for_reads(&self.inner)?.is_empty()
            || crate::transport::promisor::configured(&self.inner)
        {
            return Ok(None);
        }
        let mut positive = Vec::new();
        let mut negative = Vec::new();
        let resolve = |name: &[u8]| {
            self.resolve(BStr::new(if name.is_empty() {
                b"HEAD".as_slice()
            } else {
                name
            }))
            .map(ObjectId::oid)
        };
        for revision in revisions {
            let raw: &[u8] = revision.as_ref();
            if raw.contains(&b':') {
                return Ok(None);
            }
            if let Some(split) = raw.windows(2).position(|part| part == b"..") {
                if raw.get(split + 2) == Some(&b'.') {
                    return Ok(None);
                }
                negative.push(resolve(&raw[..split])?);
                positive.push(resolve(&raw[split + 2..])?);
            } else if let Some(name) = raw.strip_prefix(b"^") {
                if name.is_empty() {
                    return Ok(None);
                }
                negative.push(resolve(name)?);
            } else {
                positive.push(resolve(raw)?);
            }
        }
        if all {
            positive.extend(
                self.inner
                    .query_refs(|_| true, true)?
                    .into_iter()
                    .map(|r| r.oid),
            );
            positive.extend(self.inner.head_id()?);
        }
        let answer = files.query(
            &self.inner.object_database()?,
            self.object_hash(),
            &positive,
            &negative,
            store::bitmap::Query::Pack,
        )?;
        Ok(match answer {
            Some(store::bitmap::Answer::Objects(objects)) => Some(objects),
            _ => None,
        })
    }

    pub fn write_multi_pack_index(&self) -> Result<(), Error> {
        self.write_multi_pack_index_with(&MidxWriteOptions::default())
            .map(|_| ())
    }

    /// Write a MIDX, optionally with a reachability bitmap over its
    /// pseudo-pack order. Returns whether a bitmap was published.
    ///
    /// The bitmap order puts the preferred pack first, so its objects are
    /// never assigned to another pack. Without an explicit choice the
    /// oldest pack (by modification time, then name) is preferred. A bitmap
    /// requires every object reachable from the refs to be in the packs;
    /// otherwise only the MIDX is written.
    pub fn write_multi_pack_index_with(&self, options: &MidxWriteOptions) -> Result<bool, Error> {
        let storage = Storage::open(self)?;
        preflight(&storage)?;
        if storage.objects.lstat(b"pack")?.is_none() {
            return Ok(false);
        }
        let pack = storage.objects.sub(b"pack")?;
        let old = pack.lstat(MIDX)?;
        let files = pack_files(&pack)?;
        let rows = ReadSession::new(&storage.db).physical_pack_inventory(true)?;
        if rows.is_empty() {
            return Ok(false);
        }
        let preferred = match &options.preferred_pack {
            Some(name) => {
                let stem = name
                    .strip_suffix(b".pack")
                    .or_else(|| name.strip_suffix(b".idx"))
                    .unwrap_or(name);
                let index = [stem, b".idx"].concat();
                if !rows.contains_key(&index) {
                    return Err(Error::UnsupportedCapability(
                        "preferred pack is not an indexed pack in this repository",
                    ));
                }
                Some(index)
            }
            None if options.bitmap => rows
                .keys()
                .min_by_key(|name| {
                    let data = [&name[..name.len() - 4], b".pack"].concat();
                    (files.get(&data).map(|meta| meta.mtime), (*name).clone())
                })
                .cloned(),
            None => None,
        };
        let data = match &preferred {
            Some(name) => midx::encode_bitmapped(storage.hash, &rows, name)?,
            None => midx::encode_v2(storage.hash, &rows)?,
        };
        let mut bitmap = None;
        // A bitmap needs a closed object set, which packs that borrow from
        // alternates cannot provide.
        if options.bitmap && storage.db.alternate_count() == 0 && storage.graph_policy()?.is_empty()
        {
            let width = storage.hash.byte_len();
            let id = Oid::from_bytes(storage.hash, &data[data.len() - width..])?;
            let parsed = midx::Midx::parse(storage.hash, data.clone(), 96)?;
            let roots: Vec<_> = storage.refs()?.into_iter().map(|(id, _)| id).collect();
            if let Some(layout) = parsed.bitmap_layout(storage.hash, &pack, id)?
                && let Some(bytes) =
                    store::bitmap::encode(&storage.db, id, &layout, &roots, true, None)?
            {
                let name = format!("multi-pack-index-{}.bitmap", ObjectId::from(id));
                bitmap = Some((name.into_bytes(), bytes));
            }
        }
        // The bitmap is synced and published before the MIDX naming it.
        let bitmap_lock = match &bitmap {
            Some((name, bytes)) => {
                let mut lock = LockFile::acquire_at(&pack, name)?;
                lock.write_all(bytes)?;
                lock.sync_content()?;
                Some(lock)
            }
            None => None,
        };
        let mut lock = LockFile::acquire_at(&pack, MIDX)?;
        lock.write_all(&data)?;
        lock.sync_content()?;
        if pack_files(&pack)? != files {
            return Err(changed("pack inventory"));
        }
        check_file(&pack, MIDX, old)?;
        if let Some(bitmap_lock) = bitmap_lock {
            failpoint("pack-plumbing.before-midx-bitmap")?;
            bitmap_lock.publish_replacing_readonly()?;
        }
        failpoint("pack-plumbing.before-midx")?;
        lock.publish_synced()?;
        Ok(bitmap.is_some())
    }

    pub fn verify_multi_pack_index(&self) -> Result<(), Error> {
        let storage = Storage::open(self)?;
        if storage.objects.lstat(b"pack/multi-pack-index")?.is_some()
            || storage
                .objects
                .lstat(b"pack/multi-pack-index.d/multi-pack-index-chain")?
                .is_some()
        {
            ReadSession::new(&storage.db).pack_inventory(true)?;
        }
        Ok(())
    }
}

pub fn verify_pack_file(path: &Path, hash: HashKind) -> Result<Vec<VerifiedRecord>, Error> {
    let pack = path.with_extension("pack");
    let index = path.with_extension("idx");
    let (dir, name) = explicit(&index)?;
    let raw = store::read_optional(&dir, name, store::odb::PACK_INDEX_LIMIT)?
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

/// Verify the existing index pair without rewriting either file.
pub fn verify_index_pack(
    path: &Path,
    hash: HashKind,
    reverse: bool,
) -> Result<Vec<VerifiedRecord>, Error> {
    let records = verify_pack_file(path, hash)?;
    if reverse {
        let index = path.with_extension("idx");
        let (dir, name) = explicit(&index)?;
        store::pack::verify_reverse(&dir, name, hash)?;
    }
    Ok(records)
}

pub fn index_pack_file(
    repo: Option<&Repository>,
    pack: &Path,
    index: &Path,
    strict: bool,
) -> Result<ObjectId, Error> {
    index_pack_file_with_limit(repo, pack, index, strict, None)
}

pub fn index_pack_file_with_limit(
    repo: Option<&Repository>,
    pack: &Path,
    index: &Path,
    strict: bool,
    offset_limit: Option<u32>,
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
    let mut result = decode_pack(file, repo, strict)?;
    result.index = reformat_index(result.hash, result.index, offset_limit)?;
    let mut lock = LockFile::acquire_at(&dir, name)?;
    lock.write_all(&result.index)?;
    lock.sync_content()?;
    check_file(&pack_dir, pack_name, Some(old_pack))?;
    check_file(&dir, name, old_index)?;
    failpoint("pack-plumbing.before-index")?;
    lock.publish_replacing_readonly()?;
    Ok(result.hash.into())
}

fn decode_pack(file: File, repo: Option<&Repository>, strict: bool) -> Result<StreamIndex, Error> {
    if file.metadata()?.len() > MAX_STREAM_PACK {
        return Err(store::Error::Limit("pack size").into());
    }
    let hash = repo.map_or(HashKind::Sha1, Repository::object_hash);
    if !strict {
        return Ok(index_stream(file, hash, || Ok(()))?);
    }
    let indexed = index_pack(file, hash, || Ok(()))?;
    validate_pack(&indexed, repo, strict)?;
    Ok(StreamIndex {
        hash: indexed.hash,
        index: indexed.index,
    })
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
    if io::copy(&mut input.take(MAX_STREAM_PACK + 1), &mut file)? > MAX_STREAM_PACK {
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
            let raw = store::read_optional(&dir, &index, store::odb::PACK_INDEX_LIMIT)?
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
