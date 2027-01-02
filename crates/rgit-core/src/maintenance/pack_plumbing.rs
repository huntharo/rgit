//! Pack plumbing over the native object database and anchored publication.

use std::{
    collections::{BTreeMap, BTreeSet, HashMap, HashSet},
    fs::File,
    io::{self, Read, Write},
    path::Path,
    time::{SystemTime, UNIX_EPOCH},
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
            MAX_PACK_OBJECTS, MAX_STREAM_PACK, PackStream, StreamIndex, index_stream,
            transfer::{
                IndexedPack, LocalPack, PackRecord, encode_index_with_limit, index_pack,
                index_pack_from, reformat_index, verify_pack,
            },
            write::PackWriter,
        },
    },
    transport::quarantine::{Quarantine, links},
    write::{LockFile, failpoint, object::check_object_store, reflog_expire::Expiry},
};

use super::{Storage, boxed, changed, check_file, lower_hex};

const MAX_BUFFERED_PACK: u64 = 512 * 1024 * 1024;
fn record_limit(limit: u64, hash: HashKind) -> Result<u64, Error> {
    let end = limit.saturating_sub(hash.byte_len() as u64);
    if end < 12 {
        return Err(store::Error::Limit("pack size").into());
    }
    Ok(end)
}

const MIDX: &[u8] = b"multi-pack-index";
const MIDX_DIR: &[u8] = b"multi-pack-index.d";
const MIDX_CHAIN: &[u8] = b"multi-pack-index-chain";

/// Options for `multi-pack-index write`.
#[derive(Clone, Debug, Default)]
pub struct MidxWriteOptions {
    /// Also write `multi-pack-index-<checksum>.bitmap`.
    pub bitmap: bool,
    /// The `pack-*.pack` or `pack-*.idx` name to prefer for duplicates.
    pub preferred_pack: Option<Vec<u8>>,
}

/// Options for `multi-pack-index compact`.
#[derive(Clone, Debug, Default)]
pub struct MidxCompactOptions {
    /// First layer checksum hex in the chain range to compact (inclusive).
    pub from: Vec<u8>,
    /// Last layer checksum hex in the chain range to compact (inclusive).
    pub to: Vec<u8>,
    /// Also write a reachability bitmap for the compacted layer.
    pub bitmap: bool,
    /// Optional `pack-*.pack` or `pack-*.idx` name to prefer for duplicates.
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
    /// Optional approxidate expiration threshold for `--cruft`.
    pub cruft_expiration: Option<String>,
    /// Override `pack.writeReverseIndex` when publishing a pack to disk.
    pub write_rev_index: Option<bool>,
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

struct PackRoots {
    positive: Vec<Oid>,
    negative: Vec<Oid>,
}

/// Delta grouping of listed trees and blobs: the path group, then the
/// listing position, which puts the newest version of a path first.
type PathGroups = BTreeMap<Oid, (u32, u32)>;

fn emit_chunks(
    output: impl Write,
    hash: HashKind,
    count: usize,
    chunks: Vec<Vec<u8>>,
    records_end: u64,
) -> Result<Option<EncodedPack>, Error> {
    let mut end = 12u64;
    for chunk in &chunks {
        end = end
            .checked_add(chunk.len() as u64)
            .filter(|&n| n <= records_end)
            .ok_or(store::Error::Limit("pack size"))?;
    }
    let mut buffered = io::BufWriter::with_capacity(256 * 1024, output);
    let mut stream = PackStream::start(&mut buffered, hash, count)?;
    for chunk in chunks {
        stream.write_all(&chunk)?;
    }
    let id = stream.finish()?.into();
    buffered.flush()?;
    Ok(Some(EncodedPack {
        id,
        data: Vec::new(),
        index: Vec::new(),
        mtimes: None,
        reverse: None,
    }))
}

enum Selection {
    Chunks(usize, Vec<Vec<u8>>),
    Ids(BTreeSet<Oid>, PathGroups),
    Indexed(Box<LocalPack>, Vec<u8>),
    /// Single-pack bitmap selection awaiting parallel verification + snapshot assembly.
    IndexedUnverified(Box<LocalPack>, Vec<u8>),
    SparseRange(PackRoots, Box<store::commit_graph::WalkGraph>),
}

/// Listed objects whose path is kept to group delta candidates. Later
/// objects are still packed, as full records.
const MAX_GROUPED_OBJECTS: usize = 4 * 1024 * 1024;

/// Bounds the objects a thin pack may use as unsent delta bases.
const MAX_THIN_BASES: usize = 4_096;
const MAX_THIN_BASE_BYTES: usize = 64 * 1024 * 1024;

/// Keep small deferred output in memory. A larger stream gets a private
/// owner-only file with separate, identity-checked write and read handles.
/// Both handles close before the staging directory is removed.
pub(crate) struct Spool<'a> {
    temp: &'a std::cell::OnceCell<Anchor>,
    file: Option<Box<StagedFile<'a>>>,
    bytes: Vec<u8>,
    len: u64,
    memory_limit: usize,
}

struct StagedFile<'a> {
    writer: io::BufWriter<File>,
    reader: File,
    _directory: Quarantine<'a>,
}

impl<'a> StagedFile<'a> {
    fn new(dir: &'a Anchor) -> Result<Self, Error> {
        let stage = Quarantine::new(dir).map_err(boxed)?;
        let writer = stage.create_pack().map_err(boxed)?;
        let reader = stage.open_pack().map_err(boxed)?;
        if crate::fsx::file_id(&reader)? != crate::fsx::file_id(&writer)? {
            return Err(changed("staged output"));
        }
        Ok(Self {
            writer: io::BufWriter::with_capacity(256 * 1024, writer),
            reader,
            _directory: stage,
        })
    }
}

impl<'a> Spool<'a> {
    pub(crate) fn new(temp: &'a std::cell::OnceCell<Anchor>) -> Self {
        Self::with_memory_limit(temp, 4 * 1024 * 1024)
    }

    pub(crate) fn with_memory_limit(
        temp: &'a std::cell::OnceCell<Anchor>,
        memory_limit: usize,
    ) -> Self {
        Self {
            temp,
            file: None,
            bytes: Vec::new(),
            len: 0,
            memory_limit,
        }
    }

    /// Borrow a freshly written spool for one sequential read.
    pub(crate) fn reader(&mut self) -> Result<Box<dyn Read + '_>, Error> {
        if let Some(file) = &mut self.file {
            file.writer.flush()?;
            Ok(Box::new(io::BufReader::new(
                (&mut file.reader).take(self.len),
            )))
        } else {
            Ok(Box::new(self.bytes.as_slice()))
        }
    }

    pub(crate) fn finish(mut self, sink: &mut dyn Write) -> Result<u64, Error> {
        if let Some(mut file) = self.file.take() {
            file.writer.flush()?;
            if io::copy(&mut file.reader.take(self.len), sink)? != self.len {
                return Err(changed("staged output length"));
            }
        } else {
            for chunk in self.bytes.chunks(64 * 1024) {
                sink.write_all(chunk)?;
            }
        }
        Ok(self.len)
    }
}

impl Write for Spool<'_> {
    fn write(&mut self, data: &[u8]) -> io::Result<usize> {
        if self.file.is_none() && data.len() > self.memory_limit.saturating_sub(self.bytes.len()) {
            let root = Anchor::open(&std::env::temp_dir(), Root::ExplicitDiff)
                .map_err(io::Error::other)?;
            let mut file =
                StagedFile::new(self.temp.get_or_init(|| root)).map_err(io::Error::other)?;
            file.writer.write_all(&self.bytes)?;
            self.bytes = Vec::new();
            self.file = Some(Box::new(file));
        }
        if let Some(file) = &mut self.file {
            file.writer.write_all(data)?;
        } else {
            self.bytes.extend_from_slice(data);
        }
        self.len += data.len() as u64;
        Ok(data.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        if let Some(file) = &mut self.file {
            file.writer.flush()?;
        }
        Ok(())
    }
}

/// A generated pack, v2 index, and optional `.mtimes` / `.rev` sidecars.
pub struct EncodedPack {
    pub id: ObjectId,
    pub data: Vec<u8>,
    index: Vec<u8>,
    mtimes: Option<Vec<u8>>,
    reverse: Option<Vec<u8>>,
}

impl EncodedPack {
    pub fn is_empty(&self) -> bool {
        self.data[8..12] == [0; 4]
    }

    pub fn mtimes(&self) -> Option<&[u8]> {
        self.mtimes.as_deref()
    }

    pub fn reverse(&self) -> Option<&[u8]> {
        self.reverse.as_deref()
    }

    pub fn publish(&self, base: &Path) -> Result<(), Error> {
        self.publish_from(base, self.data.as_slice())
    }

    fn publish_from(&self, base: &Path, data: impl Read) -> Result<(), Error> {
        let mut stem = base.as_os_str().to_os_string();
        stem.push(format!("-{}", self.id));
        let mut pack_path = stem.clone();
        pack_path.push(".pack");
        let mut idx_path = stem.clone();
        idx_path.push(".idx");
        let mtimes_path = self.mtimes.as_ref().map(|_| {
            let mut p = stem.clone();
            p.push(".mtimes");
            p
        });
        let rev_path = self.reverse.as_ref().map(|_| {
            let mut p = stem.clone();
            p.push(".rev");
            p
        });
        publish_pack_files(
            Path::new(&pack_path),
            Path::new(&idx_path),
            data,
            &self.index,
            mtimes_path
                .as_deref()
                .zip(self.mtimes.as_deref())
                .map(|(p, b)| (Path::new(p), b)),
            rev_path
                .as_deref()
                .zip(self.reverse.as_deref())
                .map(|(p, b)| (Path::new(p), b)),
        )
    }
}

impl Repository {
    pub fn count_objects(&self, verbose: bool) -> Result<ObjectCounts, Error> {
        // Inventory is read-only and local. Reuse the discovery anchor
        // without opening a write session, per-worktree files or a catalog.
        let objects = self.inner.shared().sub(b"objects")?;
        let hash = self.object_hash();
        let mut counts = ObjectCounts::default();
        let mut loose_ids = HashSet::new();
        let mut prefix_dirs = Vec::new();
        let mut has_pack = false;
        let mut has_info = false;
        for (prefix, kind) in objects.read_dir_types(b"")? {
            if kind == Kind::Dir {
                if prefix == b"pack" {
                    has_pack = true;
                    continue;
                }
                if prefix == b"info" {
                    has_info = true;
                    continue;
                }
                if prefix.len() == 2 && prefix.iter().copied().all(lower_hex) {
                    prefix_dirs.push(prefix);
                }
            }
        }
        if has_info && objects.lstat(b"info/alternates")?.is_some() {
            store::alternates::load(&objects)?;
        }
        let suffix_len = hash.byte_len() * 2 - 2;
        let scan_chunk = |prefixes: &[Vec<u8>]| -> Result<(ObjectCounts, Vec<ObjectId>), Error> {
            let mut local = ObjectCounts::default();
            let mut ids = Vec::new();
            let mut hex = [0u8; 64];
            for prefix in prefixes {
                let dir = objects.sub(prefix)?;
                for (suffix, kind) in dir.read_dir_types(b"")? {
                    let Some(meta) = dir.lstat(&suffix)? else {
                        continue;
                    };
                    if matches!(kind, Kind::File { .. })
                        && suffix.len() == suffix_len
                        && suffix.iter().copied().all(lower_hex)
                    {
                        local.loose += 1;
                        local.loose_bytes += meta.disk_bytes;
                        if verbose {
                            hex[..2].copy_from_slice(prefix);
                            hex[2..2 + suffix_len].copy_from_slice(&suffix);
                            if let Some(id) =
                                crate::plumbing::parse_exact_oid(hash, &hex[..2 + suffix_len])
                            {
                                ids.push(id);
                            } else {
                                ids.push(ObjectId::from_hex(&hex[..2 + suffix_len])?);
                            }
                        }
                    } else if verbose {
                        garbage(&mut local, prefix, &suffix, meta.len);
                    }
                }
            }
            Ok((local, ids))
        };
        #[cfg(unix)]
        let workers = if prefix_dirs.len() >= 32 {
            std::thread::available_parallelism()
                .map_or(1, |n| n.get().min(8))
                .min(prefix_dirs.len() / 8)
        } else {
            1
        };
        #[cfg(not(unix))]
        let workers = 1;
        if workers >= 2 {
            let chunk_len = prefix_dirs.len().div_ceil(workers);
            let io_scope = crate::fsx::current_io_scope();
            let mut chunks = prefix_dirs.chunks(chunk_len);
            let first = chunks.next().unwrap_or(&[]);
            let parts: Vec<Result<(ObjectCounts, Vec<ObjectId>), Error>> =
                std::thread::scope(|scope| {
                    let mut handles = Vec::with_capacity(workers.saturating_sub(1));
                    for slice in chunks {
                        let io = io_scope.clone();
                        let scan = &scan_chunk;
                        handles.push(scope.spawn(move || {
                            let _guard = crate::fsx::enter_io_scope(io);
                            scan(slice)
                        }));
                    }
                    let mut out = Vec::with_capacity(workers);
                    out.push(scan_chunk(first));
                    for handle in handles {
                        match handle.join() {
                            Ok(res) => out.push(res),
                            Err(_) => {
                                out.push(Err(store::Error::Malformed("count worker failed").into()))
                            }
                        }
                    }
                    out
                });
            for part in parts {
                let (local, ids) = part?;
                counts.loose += local.loose;
                counts.loose_bytes += local.loose_bytes;
                counts.garbage += local.garbage;
                counts.garbage_bytes += local.garbage_bytes;
                counts.garbage_paths.extend(local.garbage_paths);
                loose_ids.extend(ids);
            }
        } else {
            let (local, ids) = scan_chunk(&prefix_dirs)?;
            counts = local;
            loose_ids.extend(ids);
        }
        if verbose && has_pack {
            count_packs(&objects, hash, &mut counts, &mut loose_ids)?;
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

    /// Visit the type, size and stored length of every distinct object in
    /// this repository's object directory without inflating a payload: the
    /// same set as [`Self::all_object_ids`]. With `ordered` the objects
    /// arrive in name order. Otherwise loose objects come first, then each
    /// pack from newest to oldest in offset order. Replacement objects are
    /// not substituted.
    ///
    /// Returns `false` before the first visit when the pack layout has no
    /// record boundaries to scan (a pack known only to a multi-pack index).
    /// Enumerate [`Self::all_object_ids`] and look each one up instead.
    pub fn scan_object_headers(
        &self,
        ordered: bool,
        visit: &mut dyn FnMut(ObjectId, crate::ObjectInfo, u64) -> io::Result<()>,
    ) -> Result<bool, Error> {
        let storage = Storage::open(self)?;
        let loose: BTreeMap<Oid, u64> = storage
            .loose()?
            .into_iter()
            .map(|(id, meta)| (id, meta.len))
            .collect();
        ReadSession::new(&storage.db).scan_headers::<Error>(&loose, ordered, &mut |header| {
            let info = crate::ObjectInfo {
                kind: header.kind.into(),
                size: header.size,
            };
            Ok(visit(header.id.into(), info, header.disk)?)
        })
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
        let write_rev = write_rev_index_configured(Some(self))?;
        self.index_pack_stream_with_options(
            input,
            pack,
            index,
            strict,
            fix_thin,
            offset_limit,
            write_rev,
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub fn index_pack_stream_with_options(
        &self,
        input: impl Read,
        pack: Option<&Path>,
        index: Option<&Path>,
        strict: bool,
        fix_thin: bool,
        offset_limit: Option<u32>,
        write_rev: bool,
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
                crate::fsx::sync_file(&file, crate::fsx::FsyncComponent::Pack)?;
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
        let rev = write_rev
            .then(|| store::pack::encode_reverse_from_index(storage.hash, &result.index))
            .transpose()?;
        if let Some(pack) = pack {
            let default_idx = pack.with_extension("idx");
            let idx_path = index.unwrap_or(&default_idx);
            let rev_path = rev
                .as_ref()
                .filter(|_| idx_path.extension().is_some_and(|ext| ext == "idx"))
                .map(|_| idx_path.with_extension("rev"));
            publish_pack_files(
                pack,
                idx_path,
                stage.open_pack().map_err(boxed)?,
                &result.index,
                None,
                rev_path.as_deref().zip(rev.as_deref()),
            )?;
        } else {
            storage.objects.mkdir(b"pack")?;
            storage
                .objects
                .sync_component(crate::fsx::FsyncComponent::Pack)?;
            if let Some(index) = index {
                let pack_dir = storage.objects.sub(b"pack")?;
                let name = format!("pack-{}.pack", ObjectId::from(result.hash));
                let (idx_dir, idx_name) = explicit(index)?;
                let rev_name = rev
                    .as_ref()
                    .and_then(|_| idx_name.strip_suffix(b".idx"))
                    .map(|stem| [stem, b".rev"].concat());
                publish_pack_files_at(
                    (&pack_dir, name.as_bytes()),
                    (&idx_dir, idx_name),
                    stage.open_pack().map_err(boxed)?,
                    &result.index,
                    None,
                    rev_name
                        .as_deref()
                        .zip(rev.as_deref())
                        .map(|(rev_name, bytes)| (&idx_dir, rev_name, bytes)),
                )?;
            } else {
                stage.stage_index(&result.index).map_err(boxed)?;
                let pack_dir = storage.objects.sub(b"pack")?;
                let rev_name = format!("pack-{}.rev", ObjectId::from(result.hash)).into_bytes();
                stage
                    .install_with(result.hash, false, || {
                        if let Some(rev_bytes) = &rev {
                            publish_sidecar_at(&pack_dir, &rev_name, rev_bytes).map_err(|err| {
                                crate::transport::Error::Io(io::Error::other(err))
                            })?;
                        }
                        Ok(())
                    })
                    .map_err(boxed)?;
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
        let mut data = Vec::new();
        let mut pack = self
            .encode_pack(
                input,
                options,
                false,
                &mut data,
                None,
                MAX_BUFFERED_PACK,
                true,
            )?
            .ok_or(store::Error::Malformed("missing output pack"))?;
        pack.data = data;
        Ok(pack)
    }

    /// A named pack's final path depends on the digest of its last record.
    /// Stage it beside the destination and reuse the normal lock/CAS publisher.
    pub fn pack_objects_to(
        &self,
        input: impl Read,
        options: PackOptions,
        non_empty: bool,
        base: Option<&Path>,
        output: &mut dyn Write,
    ) -> Result<Option<ObjectId>, Error> {
        if let Some(base) = base {
            let (dir, _) = explicit(base)?;
            let mut file = StagedFile::new(&dir)?;
            let Some(pack) = self.encode_pack(
                input,
                options,
                non_empty,
                &mut file.writer,
                None,
                MAX_STREAM_PACK,
                true,
            )?
            else {
                return Ok(None);
            };
            file.writer.flush()?;
            pack.publish_from(base, file.reader)?;
            Ok(Some(pack.id))
        } else {
            // REQ-PERF-965: no bytes of a failed source verification may
            // escape to a caller, including when a later pack is corrupt.
            // Pre-verified complete outputs (`Chunks` / `verify_and_build_snapshot`)
            // check `records_end` before touching `direct_out` and bypass `Spool`.
            let temp = std::cell::OnceCell::new();
            let mut stream = Spool::with_memory_limit(&temp, 24 * 1024 * 1024);
            let mut wrote_direct = false;
            self.encode_pack(
                input,
                options,
                non_empty,
                &mut stream,
                Some((output, &mut wrote_direct)),
                MAX_STREAM_PACK,
                false,
            )?;
            if !wrote_direct {
                stream.finish(output)?;
            }
            Ok(None)
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn encode_pack(
        &self,
        input: impl Read,
        options: PackOptions,
        non_empty: bool,
        output: &mut dyn Write,
        direct_out: Option<(&mut dyn Write, &mut bool)>,
        limit: u64,
        build_index: bool,
    ) -> Result<Option<EncodedPack>, Error> {
        // PackWriter counts header and records. PackStream adds the digest.
        let records_end = record_limit(limit, self.object_hash())?;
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
        let can_join_packs = !build_index
            && options.all
            && options.filter.is_none()
            && !options.incremental
            && !options.stdin_packs
            && !options.cruft
            && !options.no_reuse_delta
            && !options.no_reuse_object
            && !options.delta_islands
            && !options.thin
            && options.window.is_none()
            && options.depth.is_none();
        let mut groups = PathGroups::new();
        let (mut ids, cruft_mtimes): (BTreeSet<Oid>, Option<BTreeMap<Oid, u32>>) = if options
            .stdin_packs
            || options.cruft
        {
            self.stdin_pack_ids_and_mtimes(
                args.split(|&byte| byte == b'\n')
                    .filter(|line| !line.is_empty()),
                options.cruft,
                options.cruft_expiration.as_deref(),
            )?
        } else if options.revisions || options.all {
            let revisions = lines.map(BStr::new).collect::<Vec<_>>();
            match self.pack_revision_ids(&revisions, &options, can_join_packs)? {
                Selection::Chunks(count, chunks) => {
                    if count > MAX_PACK_OBJECTS {
                        return Err(store::Error::Limit("pack object count").into());
                    }
                    if count == 0 && non_empty {
                        return Ok(None);
                    }
                    if let Some((direct, wrote_direct)) = direct_out {
                        let res =
                            emit_chunks(direct, self.object_hash(), count, chunks, records_end)?;
                        *wrote_direct = true;
                        return Ok(res);
                    }
                    return emit_chunks(output, self.object_hash(), count, chunks, records_end);
                }
                Selection::Ids(ids, listed) => {
                    groups = listed;
                    (ids, None)
                }
                Selection::IndexedUnverified(pack, selected) => {
                    let count = LocalPack::selected_count(&selected);
                    if count == 0 && non_empty {
                        pack.verify_selected_mask(&selected)?;
                        return Ok(None);
                    }
                    if !build_index && options.depth.is_none() && options.window.is_none() {
                        if let Some((packet, id)) = pack.verify_and_build_snapshot(
                            &selected,
                            options.delta_base_offset,
                            records_end,
                        )? {
                            if let Some((direct, wrote_direct)) = direct_out {
                                direct.write_all(&packet)?;
                                direct.flush()?;
                                *wrote_direct = true;
                            } else {
                                output.write_all(&packet)?;
                            }
                            return Ok(Some(EncodedPack {
                                id: id.into(),
                                data: Vec::new(),
                                index: Vec::new(),
                                mtimes: None,
                                reverse: None,
                            }));
                        }
                    } else {
                        pack.verify_selected_mask(&selected)?;
                    }
                    let reverse = match options.write_rev_index {
                        Some(value) => value,
                        None => write_rev_index_configured(Some(self))?,
                    };
                    let mut stream = PackStream::start(output, self.object_hash(), count)?;
                    if !build_index
                        && options.depth.is_none()
                        && options.window.is_none()
                        && pack.stream_snapshot(
                            &selected,
                            options.delta_base_offset,
                            &mut stream,
                            records_end,
                        )?
                    {
                        return Ok(Some(EncodedPack {
                            id: stream.finish()?.into(),
                            data: Vec::new(),
                            index: Vec::new(),
                            mtimes: None,
                            reverse: None,
                        }));
                    }
                    let mut writer =
                        PackWriter::new(stream, records_end).with_compression(compression);
                    if !options.delta_base_offset {
                        writer = writer.without_deltas();
                    }
                    let result = pack.emit(
                        &selected,
                        writer.with_limits(options.depth, options.window),
                        options.offset_limit,
                        reverse,
                        build_index,
                    )?;
                    return Ok(Some(EncodedPack {
                        id: result.hash.into(),
                        data: Vec::new(),
                        index: result.index,
                        mtimes: None,
                        reverse: result.reverse,
                    }));
                }
                Selection::Indexed(pack, selected) => {
                    let count = LocalPack::selected_count(&selected);
                    if count == 0 && non_empty {
                        return Ok(None);
                    }
                    if !build_index
                        && options.depth.is_none()
                        && options.window.is_none()
                        && let Some((packet, id)) = pack.build_snapshot_packet(
                            &selected,
                            options.delta_base_offset,
                            records_end,
                        )?
                    {
                        if let Some((direct, wrote_direct)) = direct_out {
                            direct.write_all(&packet)?;
                            direct.flush()?;
                            *wrote_direct = true;
                        } else {
                            output.write_all(&packet)?;
                        }
                        return Ok(Some(EncodedPack {
                            id: id.into(),
                            data: Vec::new(),
                            index: Vec::new(),
                            mtimes: None,
                            reverse: None,
                        }));
                    }
                    let reverse = match options.write_rev_index {
                        Some(value) => value,
                        None => write_rev_index_configured(Some(self))?,
                    };
                    let mut stream = PackStream::start(output, self.object_hash(), count)?;
                    if !build_index
                        && options.depth.is_none()
                        && options.window.is_none()
                        && pack.stream_snapshot(
                            &selected,
                            options.delta_base_offset,
                            &mut stream,
                            records_end,
                        )?
                    {
                        return Ok(Some(EncodedPack {
                            id: stream.finish()?.into(),
                            data: Vec::new(),
                            index: Vec::new(),
                            mtimes: None,
                            reverse: None,
                        }));
                    }
                    let mut writer =
                        PackWriter::new(stream, records_end).with_compression(compression);
                    if !options.delta_base_offset {
                        writer = writer.without_deltas();
                    }
                    let result = pack.emit(
                        &selected,
                        writer.with_limits(options.depth, options.window),
                        options.offset_limit,
                        reverse,
                        build_index,
                    )?;
                    return Ok(Some(EncodedPack {
                        id: result.hash.into(),
                        data: Vec::new(),
                        index: result.index,
                        mtimes: None,
                        reverse: result.reverse,
                    }));
                }
                Selection::SparseRange(roots, graph) => {
                    if let Some(encoded) = self.pack_sparse_range(
                        &roots,
                        &graph,
                        &options,
                        non_empty,
                        output,
                        records_end,
                        compression,
                        build_index,
                    )? {
                        return Ok(encoded);
                    }
                    match self.list_pack_ids(&revisions, &options)? {
                        Selection::Ids(ids, listed) => {
                            groups = listed;
                            (ids, None)
                        }
                        Selection::Chunks(..)
                        | Selection::Indexed(..)
                        | Selection::IndexedUnverified(..)
                        | Selection::SparseRange(..) => {
                            return Err(store::Error::Malformed("unexpected pack selection").into());
                        }
                    }
                }
            }
        } else {
            (
                lines
                    .map(|line| {
                        let id = ObjectId::from_hex(line)?;
                        if id.kind() != self.object_hash() {
                            return Err(Error::UnsupportedCapability("pack input object format"));
                        }
                        Ok(id.oid())
                    })
                    .collect::<Result<_, Error>>()?,
                None,
            )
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
        if non_empty && ids.is_empty() {
            return Ok(None);
        }
        // Stdout needs neither a new index nor per-object output positions.
        // Join whole verified packs only when every object appears once
        // and no option requires changing the delta plan.
        if can_join_packs
            && let Some(chunks) = read.complete_pack_chunks(&ids, options.delta_base_offset)?
        {
            if let Some((direct, wrote_direct)) = direct_out {
                let res = emit_chunks(direct, self.object_hash(), ids.len(), chunks, records_end)?;
                *wrote_direct = true;
                return Ok(res);
            }
            return emit_chunks(output, self.object_hash(), ids.len(), chunks, records_end);
        }
        let stream = PackStream::start(output, self.object_hash(), ids.len())?;
        let mut writer = PackWriter::new(stream, records_end).with_compression(compression);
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
        } else if groups.is_empty() && !options.delta_base_offset {
            writer = writer.without_deltas();
        } else if !options.delta_base_offset {
            // Versions of one path still delta against each other, with the
            // base named by ID as C Git does without --delta-base-offset.
            writer = writer.without_offset_deltas();
        }
        let grouped = !groups.is_empty() && !options.delta_islands && !options.thin;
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
        if grouped {
            let mut rest: Vec<(Option<(u32, u32)>, Oid)> = ids
                .difference(&reused)
                .map(|id| (groups.get(id).copied(), *id))
                .collect();
            rest.sort_unstable();
            for (group, id) in rest {
                let object = read.read(id)?;
                match group {
                    Some((group, _)) => writer.add_grouped(id, object, group)?,
                    None => writer.add(id, object)?,
                }
            }
        } else {
            for &id in ids.difference(&reused) {
                writer.add(id, read.read(id)?)?;
            }
        }
        let (stream, _, entries) = writer.finish()?;
        let id = stream.finish()?;
        if !build_index {
            return Ok(Some(EncodedPack {
                id: id.into(),
                data: Vec::new(),
                index: Vec::new(),
                mtimes: None,
                reverse: None,
            }));
        }
        let index = encode_index_with_limit(id, &entries, options.offset_limit)?;
        let mtimes = cruft_mtimes
            .as_ref()
            .map(|times| store::pack::encode_mtimes(id, &entries, times))
            .transpose()?;
        let write_rev = match options.write_rev_index {
            Some(flag) => flag,
            None => write_rev_index_configured(Some(self))?,
        };
        let reverse = write_rev
            .then(|| store::pack::encode_reverse(id, &entries))
            .transpose()?;
        Ok(Some(EncodedPack {
            id: id.into(),
            data: Vec::new(),
            index,
            mtimes,
            reverse,
        }))
    }

    fn stdin_pack_ids_and_mtimes<'a>(
        &self,
        lines: impl Iterator<Item = &'a [u8]>,
        cruft: bool,
        cruft_expiration: Option<&str>,
    ) -> Result<CruftSelection, Error> {
        let storage = Storage::open(self)?;
        let packs = ReadSession::new(&storage.db).physical_pack_inventory(false)?;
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
        if !cruft {
            let mut ids = BTreeSet::new();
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
            return Ok((ids, None));
        }

        // Cruft input lists retiring packs with '-' and surviving packs
        // without a prefix. Unlisted packs survive. Loose objects are
        // candidates unless already present in a surviving pack.
        for name in packs.keys() {
            selected.entry(name.clone()).or_insert(true);
        }
        let mut surviving = BTreeSet::new();
        for (index, &skip) in &selected {
            if skip {
                surviving.extend(packs[index].keys().copied());
            }
        }
        let mut mtimes: BTreeMap<Oid, u32> = BTreeMap::new();
        for (oid, meta) in storage.loose()? {
            if !surviving.contains(&oid) {
                let ts = mtime_u32(meta.mtime.0);
                mtimes
                    .entry(oid)
                    .and_modify(|prev| *prev = (*prev).max(ts))
                    .or_insert(ts);
            }
        }
        let pack_dir = if storage.objects.lstat(b"pack")?.is_some() {
            Some(storage.objects.sub(b"pack")?)
        } else {
            None
        };
        for (index, skip) in selected {
            if skip {
                continue;
            }
            let pack_mtimes = pack_dir
                .as_ref()
                .map(|dir| store::pack::read_mtimes(dir, &index, storage.hash))
                .transpose()?
                .flatten();
            let fallback_mtime = pack_dir
                .as_ref()
                .and_then(|dir| {
                    let pack_name = [&index[..index.len() - 4], b".pack"].concat();
                    dir.lstat(&pack_name).ok().flatten()
                })
                .map_or(0, |meta| mtime_u32(meta.mtime.0));
            for &oid in packs[&index].keys() {
                if surviving.contains(&oid) {
                    continue;
                }
                let ts = pack_mtimes
                    .as_ref()
                    .and_then(|map| map.get(&oid).copied())
                    .unwrap_or(fallback_mtime);
                mtimes
                    .entry(oid)
                    .and_modify(|prev| *prev = (*prev).max(ts))
                    .or_insert(ts);
            }
        }
        if let Some(expr) = cruft_expiration
            && let Some(cutoff) = parse_cruft_expiration(expr)?
        {
            let mut reader = ReadSession::new(&storage.db);
            filter_cruft_by_expiration(
                storage.hash,
                &mut reader,
                &mut mtimes,
                cutoff,
                std::iter::empty(),
            )?;
        }
        let ids: BTreeSet<Oid> = mtimes.keys().copied().collect();
        Ok((ids, Some(mtimes)))
    }

    fn pack_revision_ids(
        &self,
        revisions: &[&BStr],
        options: &PackOptions,
        can_join_packs: bool,
    ) -> Result<Selection, Error> {
        let omit_blobs = matches!(options.filter, Some(ObjectFilter::BlobNone));
        if (options.filter.is_none() || omit_blobs)
            && options.missing == MissingAction::Error
            && let Some(roots) = self.pack_roots(revisions, options.all)?
        {
            let db = self.inner.object_database()?;
            let can_index = !options.incremental
                && !options.delta_islands
                && !options.include_tag
                && !options.thin
                && !options.no_reuse_delta
                && !options.no_reuse_object;
            let files = if !options.no_bitmap && (!omit_blobs || roots.negative.is_empty()) {
                store::bitmap::BitmapFiles::open(&self.common_anchor()?.sub(b"objects")?)?
            } else {
                None
            };
            let hash = self.object_hash();
            // A negative range may take the sparse graph walk instead.
            // Otherwise the physical index, record headers and pack digest
            // are independent of bitmap traversal. Join before selecting.
            let single = if can_index && roots.negative.is_empty() {
                db.single_pack(MAX_STREAM_PACK)?
            } else {
                None
            };
            if let Some((file, index)) = single {
                let pack = LocalPack::open_for_selection(file, index, hash)?;
                if let Some(files) = files {
                    if let Some(selected) = files.select_single_pack_unverified(
                        &db,
                        &pack,
                        &roots.positive,
                        omit_blobs,
                    )? {
                        return Ok(Selection::IndexedUnverified(pack, selected));
                    }
                    if let Some(answer) = files.query(
                        &db,
                        hash,
                        &roots.positive,
                        &roots.negative,
                        store::bitmap::Query::Pack {
                            omit_blobs,
                            reuse_offsets: (can_join_packs && !options.include_tag)
                                .then_some(options.delta_base_offset),
                        },
                    )? {
                        match answer {
                            store::bitmap::Answer::Chunks(count, chunks) => {
                                return Ok(Selection::Chunks(count, chunks));
                            }
                            store::bitmap::Answer::Objects(objects) => {
                                let selected = pack.bitmap_selection(objects)?;
                                return Ok(Selection::Indexed(pack, selected));
                            }
                            _ => {}
                        }
                    }
                }
                let selected =
                    pack.reachable(&roots.positive, &roots.negative, omit_blobs, |object| {
                        links(self.object_hash(), object).map_err(boxed)
                    })?;
                return Ok(Selection::Indexed(pack, selected));
            }
            let answer = match files {
                Some(files) => files.query(
                    &db,
                    hash,
                    &roots.positive,
                    &roots.negative,
                    store::bitmap::Query::Pack {
                        omit_blobs,
                        reuse_offsets: (can_join_packs && !options.include_tag)
                            .then_some(options.delta_base_offset),
                    },
                )?,
                None => None,
            };
            let prepared: Option<Box<LocalPack>> = None;
            let bitmap = match answer {
                Some(store::bitmap::Answer::Chunks(count, chunks)) => {
                    return Ok(Selection::Chunks(count, chunks));
                }
                Some(store::bitmap::Answer::Objects(objects)) => Some(objects),
                _ => None,
            };
            // Only commit-graph ranks support pruning the negative walk.
            // Without them, use the complete pack index when available.
            // Classifying roots before falling back would visit them twice.
            if !roots.negative.is_empty()
                && bitmap.is_none()
                && !options.incremental
                && !options.delta_islands
                && !options.include_tag
                && !options.thin
                && !options.no_reuse_object
                && self.config_bool("core.commitgraph")? != Some(false)
                && let Some(graph) = store::commit_graph::WalkGraph::open_query(
                    &self.common_anchor()?.sub(b"objects")?,
                    self.object_hash(),
                    &[],
                )?
            {
                return Ok(Selection::SparseRange(roots, Box::new(graph)));
            }
            let prepared = if can_index && !roots.negative.is_empty() {
                db.single_pack(MAX_STREAM_PACK)?
                    .map(|(file, index)| LocalPack::open_for_selection(file, index, hash))
                    .transpose()?
            } else {
                prepared
            };
            if let Some(pack) = prepared {
                let selected = if let Some(objects) = bitmap {
                    pack.bitmap_selection(objects)?
                } else {
                    pack.reachable(&roots.positive, &roots.negative, omit_blobs, |object| {
                        links(self.object_hash(), object).map_err(boxed)
                    })?
                };
                return Ok(Selection::Indexed(pack, selected));
            }
            if let Some(objects) = bitmap {
                return Ok(Selection::Ids(
                    objects.into_iter().map(|(_, id)| id).collect(),
                    PathGroups::new(),
                ));
            }
            if !roots.negative.is_empty() {
                return self.list_pack_ids(revisions, options);
            }
            // The listing API materializes paths and reads blob contents.
            // Pack encoding needs only IDs until the verified copy pass.
            let mut read = ReadSession::new(&db);
            read.expect_long_walk();
            read.prepare_bulk_transfer()?;
            let mut selected = BTreeSet::new();
            let mut pending = Vec::new();
            for id in roots.positive {
                if selected.insert(id) {
                    pending.push((id, None));
                }
            }
            while let Some((id, expected)) = pending.pop() {
                let object = read.read_arc(id)?;
                super::expect_kind(expected, object.kind)?;
                store::count_work(|w| match object.kind {
                    ObjectKind::Commit | ObjectKind::Tag => w.odb_frontier_visits += 1,
                    ObjectKind::Tree => w.rev_list_tree_reads += 1,
                    ObjectKind::Blob => {}
                });
                for (child, kind) in links(self.object_hash(), &object).map_err(boxed)? {
                    if omit_blobs && object.kind == ObjectKind::Tree && kind == ObjectKind::Blob {
                        continue;
                    }
                    if selected.insert(child) && kind != ObjectKind::Blob {
                        pending.push((child, Some(kind)));
                    }
                    if selected.len() > MAX_PACK_OBJECTS {
                        return Err(store::Error::Limit("pack object count").into());
                    }
                }
            }
            return Ok(Selection::Ids(selected, PathGroups::new()));
        }
        self.list_pack_ids(revisions, options)
    }

    /// The bundle header has already fixed both ends of the range. Do not
    /// re-resolve names or let unrelated negative revisions remove objects.
    pub(crate) fn bundle_range_pack(
        &self,
        tips: &[Oid],
        boundary: &[Oid],
        output: &mut Vec<u8>,
    ) -> Result<bool, Error> {
        if boundary.is_empty()
            || self.config_bool("core.commitgraph")? == Some(false)
            || !self.inner.object_database()?.local_only()
        {
            return Ok(false);
        }
        let Some(graph) = store::commit_graph::WalkGraph::open_query(
            &self.common_anchor()?.sub(b"objects")?,
            self.object_hash(),
            &[],
        )?
        else {
            return Ok(false);
        };
        if !tips
            .iter()
            .chain(boundary)
            .all(|&id| graph.position(id).is_some())
        {
            return Ok(false);
        }
        let roots = PackRoots {
            positive: tips.to_vec(),
            negative: boundary.to_vec(),
        };
        let options = PackOptions {
            // Only declared boundary snapshots may supply external bases.
            thin: true,
            ..Default::default()
        };
        let end = record_limit(crate::bundle::MAX_PACK, self.object_hash())?;
        let before = output.len();
        let encoded =
            self.pack_sparse_range(&roots, &graph, &options, false, output, end, 1, false)?;
        if encoded.is_none() {
            output.truncate(before);
            return Ok(false);
        }
        Ok(true)
    }

    /// Unified single-session sparse range packer for `pack-objects --revs`
    /// with negative roots (both unfiltered and `--filter=blob:none`).
    ///
    /// Returns `Ok(None)` when graph ranks are disabled, incomplete or
    /// disagree with a root commit. The ordinary listing then selects IDs.
    #[allow(clippy::too_many_arguments)]
    fn pack_sparse_range(
        &self,
        roots: &PackRoots,
        g: &store::commit_graph::WalkGraph,
        options: &PackOptions,
        non_empty: bool,
        output: &mut dyn Write,
        records_end: u64,
        compression: u8,
        build_index: bool,
    ) -> Result<Option<Option<EncodedPack>>, Error> {
        use std::collections::{BinaryHeap, HashSet};

        let hash = self.object_hash();
        let omit_blobs = matches!(options.filter, Some(ObjectFilter::BlobNone));
        let db = self.inner.object_database()?;
        let mut read = ReadSession::new(&db);
        read.pin_batch_catalog();
        let mut batch_ctx = store::odb::BatchPackContext::new();
        let mut pos_tags: HashSet<ObjectId> = HashSet::new();
        let mut neg_tags: HashSet<ObjectId> = HashSet::new();
        let mut pos_trees: Vec<Oid> = Vec::new();
        let mut neg_trees: Vec<Oid> = Vec::new();
        let mut pos_blobs: HashSet<ObjectId> = HashSet::new();
        let mut neg_blobs: HashSet<ObjectId> = HashSet::new();
        let mut pos_commit_roots: Vec<Oid> = Vec::new();
        let mut neg_commit_roots: Vec<Oid> = Vec::new();

        // Classify roots (peeling annotated tags while retaining tag OIDs).
        for (list, is_neg) in [(&roots.negative, true), (&roots.positive, false)] {
            for &root in list {
                let mut cur = root;
                let mut depth = 0usize;
                loop {
                    if g.position(cur).is_some() {
                        if is_neg {
                            neg_commit_roots.push(cur);
                        } else {
                            pos_commit_roots.push(cur);
                        }
                        break;
                    }
                    let obj = read.read_arc(cur)?;
                    store::count_work(|w| match obj.kind {
                        ObjectKind::Commit | ObjectKind::Tag => w.odb_frontier_visits += 1,
                        _ => {}
                    });
                    match obj.kind {
                        ObjectKind::Commit => {
                            if is_neg {
                                neg_commit_roots.push(cur);
                            } else {
                                pos_commit_roots.push(cur);
                            }
                            break;
                        }
                        ObjectKind::Tree => {
                            if is_neg {
                                neg_trees.push(cur);
                            } else {
                                pos_trees.push(cur);
                            }
                            break;
                        }
                        ObjectKind::Blob => {
                            if is_neg {
                                neg_blobs.insert(cur.into());
                            } else {
                                pos_blobs.insert(cur.into());
                            }
                            break;
                        }
                        ObjectKind::Tag => {
                            if is_neg {
                                neg_tags.insert(cur.into());
                            } else if !neg_tags.contains(&cur.into()) {
                                pos_tags.insert(cur.into());
                            }
                            depth += 1;
                            if depth > 64 {
                                return Err(store::Error::Limit("tag peel depth").into());
                            }
                            let target = links(hash, &obj)
                                .map_err(boxed)?
                                .first()
                                .ok_or(store::Error::Malformed("missing tag target"))?
                                .0;
                            cur = target;
                        }
                    }
                }
            }
        }
        g.check_query()?;
        let positions = |roots: &[Oid]| {
            roots
                .iter()
                .map(|&id| g.position(id))
                .collect::<Option<Vec<_>>>()
        };
        // A thin range bundle must fit the streaming receiver's edge budget,
        // including duplicate tree entries and edges to prerequisite objects.
        let mut remaining_links = crate::bundle::MAX_STREAMED_LINKS;
        let mut charge_links = |count: usize| -> Result<(), Error> {
            if options.thin {
                remaining_links = remaining_links
                    .checked_sub(count)
                    .ok_or(store::Error::Limit("bundle payload links"))?;
            }
            Ok(())
        };
        charge_links(pos_tags.len())?;
        let mut positive_commits: Vec<Oid> = Vec::new();
        if let (Some(neg_pos), Some(pos_pos)) =
            (positions(&neg_commit_roots), positions(&pos_commit_roots))
        {
            for &p in neg_pos.iter().chain(&pos_pos) {
                let object = read.read_arc(g.id(p))?;
                if object.kind != ObjectKind::Commit {
                    return Ok(None);
                }
                let commit = crate::log_show::Commit::parse(&object.data, hash)?;
                if commit.tree.oid() != g.tree(p)?
                    || !commit
                        .parents
                        .iter()
                        .map(|id| id.oid())
                        .eq(g.parents(p).iter().map(|&q| g.id(q)))
                {
                    return Ok(None);
                }
            }
            let mut state: HashMap<u32, u8> = HashMap::new();
            let mut heap: BinaryHeap<(u64, bool, u32)> = BinaryHeap::new();
            let mut pos_in_heap = 0usize;
            for &p in &neg_pos {
                let key = g.rank(p)?;
                if state.insert(p, 2).is_none() {
                    heap.push((key, true, p));
                }
            }
            for &p in &pos_pos {
                if state.contains_key(&p) {
                    continue;
                }
                let key = g.rank(p)?;
                state.insert(p, 1);
                pos_in_heap += 1;
                heap.push((key, false, p));
            }
            let mut expanded_pos: Vec<u32> = Vec::new();
            while pos_in_heap > 0
                && let Some((_, is_neg_entry, pos)) = heap.pop()
            {
                let cur = state.get(&pos).copied().unwrap_or(0);
                if !is_neg_entry {
                    if cur != 1 {
                        continue;
                    }
                    pos_in_heap -= 1;
                    expanded_pos.push(pos);
                } else if cur != 2 {
                    continue;
                }
                for &parent in &*g.parents(pos) {
                    if cur == 2 {
                        match state.get(&parent).copied() {
                            Some(2) => {}
                            Some(1) => {
                                let p_key = g.rank(parent)?;
                                state.insert(parent, 2);
                                pos_in_heap -= 1;
                                heap.push((p_key, true, parent));
                            }
                            _ => {
                                let p_key = g.rank(parent)?;
                                state.insert(parent, 2);
                                heap.push((p_key, true, parent));
                            }
                        }
                    } else if let std::collections::hash_map::Entry::Vacant(entry) =
                        state.entry(parent)
                    {
                        let p_key = g.rank(parent)?;
                        entry.insert(1);
                        pos_in_heap += 1;
                        heap.push((p_key, false, parent));
                    }
                }
            }
            positive_commits.reserve(expanded_pos.len());
            for pos in expanded_pos {
                if state.get(&pos) == Some(&1) {
                    charge_links(1 + g.parents(pos).len())?;
                    positive_commits.push(g.id(pos));
                    pos_trees.push(g.tree(pos)?);
                    for &parent in &*g.parents(pos) {
                        if state.get(&parent) == Some(&2) {
                            neg_trees.push(g.tree(parent)?);
                        }
                    }
                }
            }
            for p in neg_pos {
                neg_trees.push(g.tree(p)?);
            }
            g.check_query()?;
        } else {
            return Ok(None);
        }

        // Step B: Walk excluded (boundary + negative) trees level-by-level.
        let mut excluded_oids: HashSet<ObjectId> = neg_blobs;
        let mut excluded_offsets: HashSet<(usize, u64)> = HashSet::new();
        let collect_neg_blobs = !omit_blobs || !pos_blobs.is_empty();
        let mut frontier: Vec<Oid> = Vec::new();
        for tree in neg_trees {
            if excluded_oids.insert(tree.into()) {
                frontier.push(tree);
            }
        }
        while !frontier.is_empty() {
            frontier.sort_unstable();
            let hits = read.batch_lookup_packed(&mut batch_ctx, &frontier, true)?;
            let mut packed_batch = Vec::with_capacity(frontier.len());
            let mut next_frontier = Vec::new();
            for (oid, hit) in frontier.into_iter().zip(hits) {
                if let Some((slot, entry)) = hit {
                    excluded_offsets.insert((slot, entry.offset));
                    packed_batch.push((oid, slot, entry));
                } else {
                    let obj = read.read_arc(oid)?;
                    if obj.kind != ObjectKind::Tree {
                        return Err(store::Error::UnexpectedKind {
                            expected: ObjectKind::Tree,
                            actual: obj.kind,
                        }
                        .into());
                    }
                    store::count_work(|w| w.rev_list_tree_reads += 1);
                    for (child, kind) in links(hash, &obj).map_err(boxed)? {
                        if kind == ObjectKind::Tree {
                            if excluded_oids.insert(child.into()) {
                                next_frontier.push(child);
                            }
                        } else if collect_neg_blobs
                            && kind == ObjectKind::Blob
                            && (!omit_blobs || pos_blobs.contains(&child.into()))
                        {
                            excluded_oids.insert(child.into());
                        }
                    }
                }
            }
            if !packed_batch.is_empty() {
                packed_batch.sort_unstable_by_key(|&(_, slot, entry)| (slot, entry.offset));
                store::count_work(|w| w.rev_list_tree_reads += packed_batch.len());
                let res = read.batch_resolve_packed(
                    &mut batch_ctx,
                    &packed_batch,
                    true,
                    collect_neg_blobs,
                    None,
                )?;
                for child in res.child_trees {
                    if excluded_oids.insert(child.into()) {
                        next_frontier.push(child);
                    }
                }
                if collect_neg_blobs {
                    for blob in res.child_blobs {
                        if !omit_blobs || pos_blobs.contains(&blob.into()) {
                            excluded_oids.insert(blob.into());
                        }
                    }
                }
            }
            frontier = next_frontier;
        }

        // Bundles can retain a delta against an object guaranteed by a
        // prerequisite. Keep the original records until we know which
        // boundary offsets are actually needed, including file contents.
        if options.thin {
            excluded_offsets.clear();
        }
        let excluded_offsets = std::sync::Arc::new(excluded_offsets);
        // Step C: Walk included positive trees level-by-level, capturing
        // verified compressed (or parallel-recompressed) records in one pass.
        let reuse_deltas = !options.no_reuse_delta
            && !options.delta_islands
            && options.depth != Some(0)
            && options.window != Some(0);
        let capture_budget =
            std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(64 * 1024 * 1024));
        let mut included_trees: HashSet<ObjectId> = HashSet::new();
        let mut included_blobs: HashSet<ObjectId> = pos_blobs
            .into_iter()
            .filter(|id| !excluded_oids.contains(id))
            .collect();
        let mut captured: Vec<store::odb::CapturedPacked> = Vec::new();
        let mut loose_ids: Vec<Oid> = Vec::new();
        let mut total_selected = positive_commits.len() + pos_tags.len() + included_blobs.len();

        let mut pos_frontier = Vec::new();
        for tree in pos_trees {
            let tk: ObjectId = tree.into();
            if !excluded_oids.contains(&tk) && included_trees.insert(tk) {
                pos_frontier.push(tree);
                total_selected += 1;
            }
        }
        if total_selected > MAX_PACK_OBJECTS {
            return Err(store::Error::Limit("pack object count").into());
        }
        while !pos_frontier.is_empty() {
            pos_frontier.sort_unstable();
            let hits = read.batch_lookup_packed(&mut batch_ctx, &pos_frontier, true)?;
            let mut packed_batch = Vec::with_capacity(pos_frontier.len());
            let mut next_frontier = Vec::new();
            for (oid, hit) in pos_frontier.into_iter().zip(hits) {
                if let Some((slot, entry)) = hit {
                    packed_batch.push((oid, slot, entry));
                } else {
                    let obj = read.read_arc(oid)?;
                    if obj.kind != ObjectKind::Tree {
                        return Err(store::Error::UnexpectedKind {
                            expected: ObjectKind::Tree,
                            actual: obj.kind,
                        }
                        .into());
                    }
                    store::count_work(|w| w.rev_list_tree_reads += 1);
                    loose_ids.push(oid);
                    let children = links(hash, &obj).map_err(boxed)?;
                    charge_links(children.len())?;
                    for (child, kind) in children {
                        let ck: ObjectId = child.into();
                        if kind == ObjectKind::Tree {
                            if !excluded_oids.contains(&ck) && included_trees.insert(ck) {
                                next_frontier.push(child);
                                total_selected += 1;
                            }
                        } else if !omit_blobs
                            && kind == ObjectKind::Blob
                            && !excluded_oids.contains(&ck)
                            && included_blobs.insert(ck)
                        {
                            total_selected += 1;
                        }
                    }
                }
            }
            if !packed_batch.is_empty() {
                packed_batch.sort_unstable_by_key(|&(_, slot, entry)| (slot, entry.offset));
                store::count_work(|w| w.rev_list_tree_reads += packed_batch.len());
                let cfg = store::odb::CaptureConfig {
                    compression,
                    reuse_deltas,
                    excluded_offsets: std::sync::Arc::clone(&excluded_offsets),
                    budget_bytes: capture_budget.clone(),
                };
                let res = read.batch_resolve_packed(
                    &mut batch_ctx,
                    &packed_batch,
                    true,
                    !omit_blobs,
                    Some(cfg),
                )?;
                charge_links(res.child_trees.len() + res.child_blobs.len())?;
                captured.extend(res.captured);
                for child in res.child_trees {
                    let ck: ObjectId = child.into();
                    if !excluded_oids.contains(&ck) && included_trees.insert(ck) {
                        next_frontier.push(child);
                        total_selected += 1;
                    }
                }
                if !omit_blobs {
                    for blob in res.child_blobs {
                        let bk: ObjectId = blob.into();
                        if !excluded_oids.contains(&bk) && included_blobs.insert(bk) {
                            total_selected += 1;
                        }
                    }
                }
            }
            if total_selected > MAX_PACK_OBJECTS {
                return Err(store::Error::Limit("pack object count").into());
            }
            pos_frontier = next_frontier;
        }
        drop(included_trees);

        // Step D: Batch-lookup, verify, and capture positive commits, tags,
        // and any included blobs in one parallel pass.
        let mut other_oids: Vec<Oid> =
            Vec::with_capacity(positive_commits.len() + pos_tags.len() + included_blobs.len());
        other_oids.extend(positive_commits);
        other_oids.extend(pos_tags.into_iter().map(ObjectId::oid));
        other_oids.extend(included_blobs.into_iter().map(ObjectId::oid));
        other_oids.sort_unstable();
        other_oids.dedup();
        if !other_oids.is_empty() {
            let hits = read.batch_lookup_packed(&mut batch_ctx, &other_oids, true)?;
            let mut packed_batch = Vec::with_capacity(other_oids.len());
            for (oid, hit) in other_oids.into_iter().zip(hits) {
                if let Some((slot, entry)) = hit {
                    packed_batch.push((oid, slot, entry));
                } else {
                    loose_ids.push(oid);
                }
            }
            if !packed_batch.is_empty() {
                packed_batch.sort_unstable_by_key(|&(_, slot, entry)| (slot, entry.offset));
                let cfg = store::odb::CaptureConfig {
                    compression,
                    reuse_deltas,
                    excluded_offsets: std::sync::Arc::clone(&excluded_offsets),
                    budget_bytes: capture_budget.clone(),
                };
                let res = read.batch_resolve_packed(
                    &mut batch_ctx,
                    &packed_batch,
                    false,
                    false,
                    Some(cfg),
                )?;
                captured.extend(res.captured);
            }
        }

        let total_count = captured.len() + loose_ids.len();
        read.check_batch_density(total_count)?;
        if options.thin && total_count > crate::bundle::MAX_OBJECTS {
            return Err(store::Error::Limit("bundle object count").into());
        }
        if total_count > MAX_PACK_OBJECTS {
            return Err(store::Error::Limit("pack object count").into());
        }
        if non_empty && total_count == 0 {
            return Ok(Some(None));
        }

        // Step E: Re-compress any cut deltas (whose base lies outside the
        // selected set or at a later offset) in parallel using already-located
        // entries before emitting in physical (slot, offset) order.
        captured.sort_unstable_by_key(|rec| (rec.slot, rec.entry.offset));
        let selected_offsets: HashSet<(usize, u64)> = captured
            .iter()
            .map(|rec| (rec.slot, rec.entry.offset))
            .collect();
        let mut external = HashMap::new();
        if options.thin {
            let needed: HashSet<_> = captured
                .iter()
                .filter_map(|rec| match rec.payload {
                    store::odb::CapturedPayload::Raw {
                        kind: store::pack::Kind::Offset(base),
                        ..
                    } if !selected_offsets.contains(&(rec.slot, base)) => Some((rec.slot, base)),
                    _ => None,
                })
                .collect();
            if !needed.is_empty() {
                let mut ids: Vec<_> = excluded_oids.into_iter().map(ObjectId::oid).collect();
                ids.sort_unstable();
                let mut verify = Vec::new();
                for chunk in ids.chunks(131_072) {
                    let hits = read.batch_lookup_packed(&mut batch_ctx, chunk, true)?;
                    for (&id, hit) in chunk.iter().zip(hits) {
                        if let Some((slot, entry)) = hit
                            && needed.contains(&(slot, entry.offset))
                        {
                            verify.push((id, slot, entry));
                            external.insert((slot, entry.offset), (id, 0, 0));
                        }
                    }
                }
                // A matching index offset alone cannot authenticate a base.
                verify.sort_unstable_by_key(|&(_, slot, entry)| (slot, entry.offset));
                read.batch_resolve_packed(&mut batch_ctx, &verify, false, false, None)?;
            }
        }
        let mut cut_indices: Vec<usize> = Vec::new();
        let mut cut_items: Vec<(Oid, usize, store::pack::Entry)> = Vec::new();
        for (i, rec) in captured.iter().enumerate() {
            if let store::odb::CapturedPayload::Raw {
                kind: store::pack::Kind::Offset(base_off),
                ..
            } = rec.payload
                && (base_off >= rec.entry.offset
                    || !selected_offsets.contains(&(rec.slot, base_off)))
                && !external.contains_key(&(rec.slot, base_off))
            {
                cut_indices.push(i);
                cut_items.push((rec.oid, rec.slot, rec.entry));
            }
        }
        drop(selected_offsets);
        if !cut_items.is_empty() {
            let cfg = store::odb::CaptureConfig {
                compression,
                reuse_deltas: false,
                excluded_offsets: std::sync::Arc::clone(&excluded_offsets),
                budget_bytes: capture_budget.clone(),
            };
            let res =
                read.batch_resolve_packed(&mut batch_ctx, &cut_items, false, false, Some(cfg))?;
            if res.captured.len() == cut_indices.len() {
                let mut by_key: HashMap<(usize, u64), store::odb::CapturedPayload> = res
                    .captured
                    .into_iter()
                    .map(|c| ((c.slot, c.entry.offset), c.payload))
                    .collect();
                for idx in cut_indices {
                    let key = (captured[idx].slot, captured[idx].entry.offset);
                    if let Some(payload) = by_key.remove(&key) {
                        captured[idx].payload = payload;
                    }
                }
            }
        }
        let stream = PackStream::start(output, hash, total_count)?;
        let mut writer = PackWriter::new(stream, records_end).with_compression(compression);
        if !options.delta_base_offset {
            writer = writer.without_offset_deltas();
        }
        writer = writer.with_limits(options.depth, options.window);

        let mut copied: HashMap<(usize, u64), (Oid, u64, u8)> =
            HashMap::with_capacity(captured.len());
        for rec in captured {
            let emitted = match rec.payload {
                store::odb::CapturedPayload::Raw {
                    kind,
                    raw_size,
                    source_offset,
                    raw_bytes,
                    data_offset,
                } => {
                    let dep = match kind {
                        store::pack::Kind::Object(_) => None,
                        store::pack::Kind::Offset(base_off) => copied
                            .get(&(rec.slot, base_off))
                            .or_else(|| external.get(&(rec.slot, base_off)))
                            .copied(),
                        store::pack::Kind::Reference(_) => None,
                    };
                    if matches!(kind, store::pack::Kind::Object(_)) || dep.is_some() {
                        writer.emit_raw_verified(
                            rec.oid,
                            kind,
                            raw_size,
                            source_offset,
                            &raw_bytes,
                            data_offset,
                            dep,
                        )?
                    } else {
                        None
                    }
                }
                store::odb::CapturedPayload::Precompressed {
                    kind,
                    raw_size,
                    zlib_bytes,
                } => {
                    let start =
                        writer.emit_precompressed(rec.oid, kind, raw_size, None, &zlib_bytes)?;
                    Some((start, 0, 0))
                }
                store::odb::CapturedPayload::Fallback => None,
            };
            let (dst_offset, _, depth) = match emitted {
                Some(info) => info,
                None => {
                    let obj = read.read(rec.oid)?;
                    writer.emit_full_object(rec.oid, &obj)?
                }
            };
            copied.insert((rec.slot, rec.entry.offset), (rec.oid, dst_offset, depth));
        }
        for id in loose_ids {
            writer.add(id, read.read(id)?)?;
        }
        let (stream, _, entries) = writer.finish()?;
        let id = stream.finish()?;
        if !build_index {
            return Ok(Some(Some(EncodedPack {
                id: id.into(),
                data: Vec::new(),
                index: Vec::new(),
                mtimes: None,
                reverse: None,
            })));
        }
        let index = encode_index_with_limit(id, &entries, options.offset_limit)?;
        let write_rev = match options.write_rev_index {
            Some(flag) => flag,
            None => write_rev_index_configured(Some(self))?,
        };
        let reverse = write_rev
            .then(|| store::pack::encode_reverse(id, &entries))
            .transpose()?;
        Ok(Some(Some(EncodedPack {
            id: id.into(),
            data: Vec::new(),
            index,
            mtimes: None,
            reverse,
        })))
    }

    fn list_pack_ids(
        &self,
        revisions: &[&BStr],
        options: &PackOptions,
    ) -> Result<Selection, Error> {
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
        let mut ids: BTreeSet<Oid> = result.commits.into_iter().map(|row| row.id.oid()).collect();
        let mut names: HashMap<(bool, Vec<u8>), u32> = HashMap::new();
        let mut groups = PathGroups::new();
        for (position, row) in result.objects.into_iter().enumerate() {
            let id = row.id.oid();
            ids.insert(id);
            if !matches!(row.kind, crate::ObjectKind::Tree | crate::ObjectKind::Blob)
                || position >= MAX_GROUPED_OBJECTS
            {
                continue;
            }
            let next = names.len() as u32;
            let group = *names
                .entry((row.kind == crate::ObjectKind::Tree, row.name))
                .or_insert(next);
            groups.entry(id).or_insert((group, position as u32));
        }
        Ok(Selection::Ids(ids, groups))
    }

    fn pack_roots(&self, revisions: &[&BStr], all: bool) -> Result<Option<PackRoots>, Error> {
        let common = self.common_anchor()?;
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
        let db = self.inner.object_database()?;
        let mut read = ReadSession::new(&db);
        let mut resolve = |name: &[u8]| -> Result<Oid, Error> {
            if name.len() == 2 * self.object_hash().byte_len()
                && name.iter().all(u8::is_ascii_hexdigit)
            {
                return Ok(ObjectId::from_hex(name)?.oid());
            }
            let expanded = self.expand_revision(if name.is_empty() { b"HEAD" } else { name })?;
            Ok(self.inner.resolve_with(&expanded, &mut read)?)
        };
        for revision in revisions {
            let raw: &[u8] = revision.as_ref();
            if raw.contains(&b':')
                || raw.starts_with(b"-")
                || raw.ends_with(b"^!")
                || raw.ends_with(b"^@")
                || raw.windows(2).any(|w| w == b"^-")
            {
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
        Ok(Some(PackRoots { positive, negative }))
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
        Ok(self
            .write_multi_pack_index_report(options)?
            .unwrap_or(false))
    }

    /// A standalone write reports no input packs separately from a write
    /// that completed without a bitmap.
    pub fn write_multi_pack_index_report(
        &self,
        options: &MidxWriteOptions,
    ) -> Result<Option<bool>, Error> {
        let storage = Storage::open(self)?;
        let Some(pack_entries) = preflight_midx(&storage)? else {
            return Ok(None);
        };
        let pack = storage.objects.sub(b"pack")?;
        let has_midx = pack_entries.iter().any(|(name, _)| name == MIDX);
        let has_midx_dir = pack_entries.iter().any(|(name, _)| name == MIDX_DIR);
        let want_bitmap = options.bitmap
            && storage.db.alternate_count() == 0
            && storage.graph_policy()?.is_empty();
        // When an existing standalone MIDX already covers the exact on-disk
        // pack inventory (with matching preferred pack and fresh bitmap when
        // requested) and no incremental chain awaits retirement, skip
        // inflating records and rewriting identical metadata. Verify the
        // pack and index checksums even when reusing the bitmap.
        let failpoint_active = {
            #[cfg(feature = "failpoints")]
            {
                std::env::var_os("RGIT_FAILPOINT").is_some()
            }
            #[cfg(not(feature = "failpoints"))]
            {
                false
            }
        };
        if !failpoint_active
            && want_bitmap
            && has_midx
            && (!has_midx_dir || !has_midx_chain(&pack)?)
            && let Some(result) =
                try_reuse_existing_midx(&storage, &pack, &pack_entries, options, want_bitmap)?
        {
            return Ok(Some(result));
        }
        let old = if has_midx { pack.lstat(MIDX)? } else { None };
        let files = pack_files(&pack)?;
        let mut known = want_bitmap.then(store::bitmap::Inventory::default);
        let rows = ReadSession::new(&storage.db).physical_inventory(true, known.as_mut())?;
        if rows.is_empty() {
            return Ok(None);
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
        let (data, midx_bitmap_inputs) = match &preferred {
            Some(name) => {
                let (bytes, id, layout) =
                    midx::encode_bitmapped_with_layout(storage.hash, &rows, name)?;
                (bytes, Some((id, layout)))
            }
            None => (midx::encode_v2(storage.hash, &rows)?, None),
        };
        let mut bitmap = None;
        // A bitmap needs a closed object set, which packs that borrow from
        // alternates cannot provide.
        if let Some(known) = known
            && let Some((id, layout)) = midx_bitmap_inputs
        {
            let roots: Vec<_> = storage.refs()?.into_iter().map(|(id, _)| id).collect();
            if let Some(bytes) = store::bitmap::encode(
                &storage.db,
                id,
                &layout,
                &roots,
                true,
                Some(store::bitmap::Known::Packed(known)),
            )? {
                let name = format!("multi-pack-index-{}.bitmap", ObjectId::from(id));
                bitmap = Some((name.into_bytes(), bytes));
            }
        }
        // The bitmap is synced and published before the MIDX naming it.
        let bitmap_lock = match &bitmap {
            Some((name, bytes)) => {
                let mut lock =
                    LockFile::acquire_at(&pack, name, crate::fsx::FsyncComponent::PackMetadata)?;
                lock.write_all(bytes)?;
                lock.sync_content()?;
                Some(lock)
            }
            None => None,
        };
        let mut lock = LockFile::acquire_at(&pack, MIDX, crate::fsx::FsyncComponent::PackMetadata)?;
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
        // If an incremental MIDX chain existed, retire it only after the
        // standalone MIDX is durable.
        if pack.lstat(MIDX_DIR)?.is_some() {
            let midx_dir = pack.sub(MIDX_DIR)?;
            if let Some(chain_meta) = midx_dir.lstat(MIDX_CHAIN)? {
                let chain_lock = LockFile::acquire_at(
                    &midx_dir,
                    MIDX_CHAIN,
                    crate::fsx::FsyncComponent::PackMetadata,
                )?;
                let old_layers = read_chain_hexes(&midx_dir, storage.hash)?;
                check_file(&midx_dir, MIDX_CHAIN, Some(chain_meta))?;
                chain_lock.confirm_ownership()?;
                midx_dir.unlink(MIDX_CHAIN)?;
                for hex in old_layers {
                    unlink_layer_files(&midx_dir, &hex)?;
                }
                midx_dir.sync_component(crate::fsx::FsyncComponent::PackMetadata)?;
            }
        }
        Ok(Some(bitmap.is_some()))
    }

    /// Append a new incremental MIDX layer under `objects/pack/multi-pack-index.d/`
    /// and atomically update `multi-pack-index-chain` under its lock with CAS.
    /// Returns whether a reachability bitmap was written for the new layer.
    pub fn write_multi_pack_index_incremental(
        &self,
        options: &MidxWriteOptions,
    ) -> Result<bool, Error> {
        let storage = Storage::open(self)?;
        preflight_midx(&storage)?;
        if storage.objects.lstat(b"pack")?.is_none() {
            return Ok(false);
        }
        let pack = storage.objects.sub(b"pack")?;
        let files = pack_files(&pack)?;
        let rows = ReadSession::new(&storage.db).physical_pack_inventory(true)?;
        if rows.is_empty() {
            return Ok(false);
        }
        if pack.mkdir(MIDX_DIR)? {
            pack.sync_component(crate::fsx::FsyncComponent::PackMetadata)?;
        }
        let midx_dir = pack.sub(MIDX_DIR)?;
        let (old_chain_meta, chain_hexes, existing_layers) =
            read_existing_chain(&midx_dir, storage.hash)?;

        let mut indexed_packs = BTreeSet::new();
        let mut covered_oids = BTreeSet::new();
        let mut base_objects = 0usize;
        for layer in &existing_layers {
            for name in layer.pack_names() {
                indexed_packs.insert(name.clone());
            }
            for oid in layer.oids(storage.hash)? {
                covered_oids.insert(oid);
            }
            base_objects = base_objects
                .checked_add(layer.object_count())
                .ok_or(store::Error::Limit("multi-pack-index object count"))?;
        }
        let new_packs: Vec<(Vec<u8>, &BTreeMap<Oid, u64>)> = rows
            .iter()
            .filter(|(name, _)| !indexed_packs.contains(*name))
            .map(|(name, map)| (name.clone(), map))
            .collect();
        if new_packs.is_empty() {
            return Ok(false);
        }
        if indexed_packs.len() + new_packs.len() > store::odb::PACK_LIMIT {
            return Err(store::Error::Limit("pack count").into());
        }
        let preferred = match &options.preferred_pack {
            Some(name) => {
                let index = normalize_pack_name(name);
                if !new_packs.iter().any(|(pack_name, _)| *pack_name == index) {
                    return Err(Error::UnsupportedCapability(
                        "preferred pack is not an unindexed pack in this layer",
                    ));
                }
                Some(index)
            }
            None if options.bitmap => new_packs
                .iter()
                .map(|(name, _)| name)
                .min_by_key(|name| {
                    let data = [&name[..name.len() - 4], b".pack"].concat();
                    (files.get(&data).map(|meta| meta.mtime), (*name).clone())
                })
                .cloned(),
            None => None,
        };
        let encoded = midx::encode_incremental_layer(
            storage.hash,
            &new_packs,
            &covered_oids,
            preferred.as_deref(),
            options.bitmap || preferred.is_some(),
            base_objects,
        )?;
        let bitmap_bytes = if options.bitmap
            && storage.db.alternate_count() == 0
            && storage.graph_policy()?.is_empty()
        {
            let roots: Vec<_> = storage.refs()?.into_iter().map(|(id, _)| id).collect();
            let base_refs: Vec<&midx::Midx> = existing_layers.iter().collect();
            midx::encode_incremental_bitmap(&storage.db, &encoded, &base_refs, &roots)?
        } else {
            None
        };
        let new_hex = encoded.checksum.to_hex()?;
        let layer_name = midx_layer_filename(&new_hex);
        let bitmap_name = midx_bitmap_filename(&new_hex);

        let mut chain_lock = LockFile::acquire_at(
            &midx_dir,
            MIDX_CHAIN,
            crate::fsx::FsyncComponent::PackMetadata,
        )?;
        if pack_files(&pack)? != files {
            return Err(changed("pack inventory"));
        }
        check_file(&midx_dir, MIDX_CHAIN, old_chain_meta)?;

        // Publish layer file (and optional bitmap) synced before updating chain.
        publish_sidecar_at(&midx_dir, &layer_name, &encoded.bytes)?;
        if let Some(bm) = &bitmap_bytes {
            failpoint("pack-plumbing.before-midx-bitmap")?;
            publish_sidecar_at(&midx_dir, &bitmap_name, bm)?;
        }
        let mut new_chain = Vec::new();
        for hex in &chain_hexes {
            new_chain.extend_from_slice(hex);
            new_chain.push(b'\n');
        }
        new_chain.extend_from_slice(&new_hex);
        new_chain.push(b'\n');
        chain_lock.write_all(&new_chain)?;
        chain_lock.sync_content()?;
        failpoint("pack-plumbing.midx-before-chain")?;
        check_file(&midx_dir, MIDX_CHAIN, old_chain_meta)?;
        chain_lock.publish_synced()?;

        // Retire any superseded standalone MIDX after the chain is durable.
        if let Some(standalone_meta) = pack.lstat(MIDX)? {
            let standalone_lock =
                LockFile::acquire_at(&pack, MIDX, crate::fsx::FsyncComponent::PackMetadata)?;
            check_file(&pack, MIDX, Some(standalone_meta))?;
            standalone_lock.confirm_ownership()?;
            pack.unlink(MIDX)?;
            pack.sync_component(crate::fsx::FsyncComponent::PackMetadata)?;
        }
        Ok(bitmap_bytes.is_some())
    }

    /// Compact a contiguous range `[from..=to]` of layers in
    /// `objects/pack/multi-pack-index.d/multi-pack-index-chain` into a single layer.
    pub fn compact_multi_pack_index(&self, options: &MidxCompactOptions) -> Result<bool, Error> {
        let storage = Storage::open(self)?;
        preflight_midx(&storage)?;
        if storage.objects.lstat(b"pack")?.is_none() {
            return Err(Error::UnsupportedCapability("no pack directory"));
        }
        let pack = storage.objects.sub(b"pack")?;
        if pack.lstat(MIDX_DIR)?.is_none() {
            return Err(Error::UnsupportedCapability(
                "no incremental multi-pack-index chain found",
            ));
        }
        let midx_dir = pack.sub(MIDX_DIR)?;
        let from_oid = parse_layer_oid(storage.hash, &options.from)?;
        let to_oid = parse_layer_oid(storage.hash, &options.to)?;
        let from_hex = from_oid.to_hex()?;
        let to_hex = to_oid.to_hex()?;
        if from_hex == to_hex {
            return Err(Error::UnsupportedCapability(
                "MIDX compaction endpoints must be unique",
            ));
        }

        let files = pack_files(&pack)?;
        let rows = ReadSession::new(&storage.db).physical_pack_inventory(true)?;
        let (old_chain_meta, chain_hexes, existing_layers) =
            read_existing_chain(&midx_dir, storage.hash)?;
        if chain_hexes.is_empty() {
            return Err(Error::UnsupportedCapability(
                "no incremental multi-pack-index chain found",
            ));
        }
        let from_idx = chain_hexes.iter().position(|hex| *hex == from_hex).ok_or(
            Error::UnsupportedCapability("MIDX compaction start layer not found in chain"),
        )?;
        let to_idx = chain_hexes.iter().position(|hex| *hex == to_hex).ok_or(
            Error::UnsupportedCapability("MIDX compaction end layer not found in chain"),
        )?;
        if from_idx > to_idx {
            return Err(Error::UnsupportedCapability(
                "MIDX compaction range is reversed",
            ));
        }

        let mut excluded_oids = BTreeSet::new();
        let mut base_objects = 0usize;
        for layer in &existing_layers[..from_idx] {
            for oid in layer.oids(storage.hash)? {
                excluded_oids.insert(oid);
            }
            base_objects = base_objects
                .checked_add(layer.object_count())
                .ok_or(store::Error::Limit("multi-pack-index object count"))?;
        }
        let mut compacted_packs: Vec<(Vec<u8>, &BTreeMap<Oid, u64>)> = Vec::new();
        for layer in &existing_layers[from_idx..=to_idx] {
            for name in layer.pack_names() {
                let pack_rows = rows
                    .get(name)
                    .ok_or(store::Error::Malformed("MIDX pack has no index"))?;
                compacted_packs.push((name.clone(), pack_rows));
            }
        }
        let preferred = match &options.preferred_pack {
            Some(name) => {
                let index = normalize_pack_name(name);
                if !compacted_packs
                    .iter()
                    .any(|(pack_name, _)| *pack_name == index)
                {
                    return Err(Error::UnsupportedCapability(
                        "preferred pack is not part of the compacted MIDX range",
                    ));
                }
                Some(index)
            }
            None => None,
        };
        let encoded = midx::encode_incremental_layer(
            storage.hash,
            &compacted_packs,
            &excluded_oids,
            preferred.as_deref(),
            options.bitmap || preferred.is_some(),
            base_objects,
        )?;
        let bitmap_bytes = if options.bitmap
            && storage.db.alternate_count() == 0
            && storage.graph_policy()?.is_empty()
        {
            let roots: Vec<_> = storage.refs()?.into_iter().map(|(id, _)| id).collect();
            let base_refs: Vec<&midx::Midx> = existing_layers[..from_idx].iter().collect();
            midx::encode_incremental_bitmap(&storage.db, &encoded, &base_refs, &roots)?
        } else {
            None
        };
        let new_hex = encoded.checksum.to_hex()?;
        let layer_name = midx_layer_filename(&new_hex);
        let bitmap_name = midx_bitmap_filename(&new_hex);

        let mut chain_lock = LockFile::acquire_at(
            &midx_dir,
            MIDX_CHAIN,
            crate::fsx::FsyncComponent::PackMetadata,
        )?;
        if pack_files(&pack)? != files {
            return Err(changed("pack inventory"));
        }
        check_file(&midx_dir, MIDX_CHAIN, old_chain_meta)?;

        // Publish compacted layer (and optional bitmap) before updating chain.
        publish_sidecar_at(&midx_dir, &layer_name, &encoded.bytes)?;
        if let Some(bm) = &bitmap_bytes {
            failpoint("pack-plumbing.before-midx-bitmap")?;
            publish_sidecar_at(&midx_dir, &bitmap_name, bm)?;
        }

        let mut new_chain_hexes = Vec::with_capacity(chain_hexes.len() - (to_idx - from_idx));
        new_chain_hexes.extend(chain_hexes[..from_idx].iter().cloned());
        new_chain_hexes.push(new_hex.clone());
        new_chain_hexes.extend(chain_hexes[to_idx + 1..].iter().cloned());
        let mut new_chain = Vec::new();
        for hex in &new_chain_hexes {
            new_chain.extend_from_slice(hex);
            new_chain.push(b'\n');
        }
        chain_lock.write_all(&new_chain)?;
        chain_lock.sync_content()?;
        failpoint("pack-plumbing.midx-before-chain")?;
        check_file(&midx_dir, MIDX_CHAIN, old_chain_meta)?;
        chain_lock.publish_synced()?;

        failpoint("pack-plumbing.midx-before-expire")?;
        let keep: BTreeSet<&[u8]> = new_chain_hexes.iter().map(Vec::as_slice).collect();
        for hex in &chain_hexes[from_idx..=to_idx] {
            if !keep.contains(hex.as_slice()) {
                unlink_layer_files(&midx_dir, hex)?;
            }
        }
        midx_dir.sync_component(crate::fsx::FsyncComponent::PackMetadata)?;
        Ok(bitmap_bytes.is_some())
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

/// An authenticated local pack. Report rows are projected on demand from
/// compact physical ordinals, without a second collection of OIDs and bases.
pub struct VerifiedPack(LocalPack);

impl VerifiedPack {
    /// Count records by resolved delta depth without decoding their index
    /// entries again. Depth zero denotes non-delta records.
    pub fn chain_counts(&self) -> BTreeMap<u8, usize> {
        self.0.chain_counts()
    }

    pub fn records(&self) -> impl Iterator<Item = Result<VerifiedRecord, Error>> + '_ {
        self.0.records().map(|row| Ok(verified_record(row?)))
    }
}

fn verified_record(row: PackRecord) -> VerifiedRecord {
    VerifiedRecord {
        id: row.id.into(),
        kind: row.kind.into(),
        offset: row.offset,
        packed_size: row.packed_size,
        size: row.size,
        delta: row.delta.map(|(id, depth)| (id.into(), depth)),
    }
}

fn open_pair(path: &Path, hash: HashKind) -> Result<(File, Vec<u8>), Error> {
    let index = path.with_extension("idx");
    let (dir, name) = explicit(&index)?;
    let raw = store::pack::read_index(&dir, name, hash, store::odb::PACK_INDEX_LIMIT)?
        .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "pack index"))?;
    Ok((open(&path.with_extension("pack"))?, raw))
}

pub fn verify_local_pack(path: &Path, hash: HashKind) -> Result<VerifiedPack, Error> {
    let (file, raw) = open_pair(path, hash)?;
    let pack = LocalPack::open(file, raw, hash)?;
    pack.verify()?;
    Ok(VerifiedPack(pack))
}

pub fn verify_pack_file(path: &Path, hash: HashKind) -> Result<Vec<VerifiedRecord>, Error> {
    verify_local_pack(path, hash)?.records().collect()
}

/// Verify the existing index pair without rewriting either file.
pub fn verify_index_pack(
    path: &Path,
    hash: HashKind,
    reverse: bool,
) -> Result<Vec<VerifiedRecord>, Error> {
    // index-pack still accepts untrusted input and uses the bounded decoder.
    let (file, raw) = open_pair(path, hash)?;
    let records = verify_pack(file, raw, hash)?
        .into_iter()
        .map(verified_record)
        .collect();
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
    let write_rev = write_rev_index_configured(repo)?;
    index_pack_file_with_options(repo, pack, index, strict, offset_limit, write_rev)
}

pub fn index_pack_file_with_options(
    repo: Option<&Repository>,
    pack: &Path,
    index: &Path,
    strict: bool,
    offset_limit: Option<u32>,
    write_rev: bool,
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
    let rev = (write_rev && name.ends_with(b".idx"))
        .then(|| store::pack::encode_reverse_from_index(result.hash.kind(), &result.index))
        .transpose()?;
    let mut lock = LockFile::acquire_at(&dir, name, crate::fsx::FsyncComponent::PackMetadata)?;
    lock.write_all(&result.index)?;
    lock.sync_content()?;
    check_file(&pack_dir, pack_name, Some(old_pack))?;
    check_file(&dir, name, old_index)?;
    if let Some(rev_bytes) = &rev {
        let rev_name = [&name[..name.len() - 4], b".rev"].concat();
        failpoint("pack-plumbing.before-rev")?;
        publish_sidecar_at(&dir, &rev_name, rev_bytes)?;
    }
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
                let commit = crate::log_show::Commit::parse(&object.data, hash)?;
                for identity in [commit.author.raw, commit.committer.raw] {
                    if let Some(problem) = crate::log_show::date_problem(identity) {
                        let reason = match problem {
                            crate::log_show::DateProblem::Zone => "badTimezone",
                            crate::log_show::DateProblem::Date => "badDate",
                        };
                        return Err(store::Error::Malformed(reason).into());
                    }
                }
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

type PackDirEntries = Vec<(Vec<u8>, Kind)>;

fn preflight_midx(storage: &Storage<'_>) -> Result<Option<PackDirEntries>, Error> {
    let special = || Error::UnsupportedCapability("symlink or special pack or alternates file");
    let pack_entries = match storage.objects.lstat(b"pack")? {
        None => None,
        Some(meta) if meta.kind == Kind::Dir => {
            let entries = storage.objects.read_dir_types(b"pack")?;
            for (name, kind) in &entries {
                if name == MIDX_DIR {
                    if *kind != Kind::Dir {
                        return Err(special());
                    }
                    let midx_dir = storage.objects.sub(b"pack/multi-pack-index.d")?;
                    for (_, child_kind) in midx_dir.read_dir_types(b"")? {
                        if !matches!(child_kind, Kind::File { .. }) {
                            return Err(special());
                        }
                    }
                    continue;
                }
                let packed = [&b".idx"[..], b".pack", b".rev", b".mtimes", b".promisor"]
                    .iter()
                    .any(|suffix| name.ends_with(suffix))
                    || name.starts_with(b"multi-pack-index");
                if packed && !matches!(kind, Kind::File { .. }) {
                    return Err(special());
                }
            }
            Some(entries)
        }
        Some(_) => return Err(special()),
    };
    match storage.objects.lstat(b"info/alternates")? {
        None => Ok(pack_entries),
        Some(meta) if matches!(meta.kind, Kind::File { .. }) => {
            store::alternates::load(&storage.objects)
                .map(|_| pack_entries)
                .map_err(|error| match error {
                    store::Error::Unsupported(_) => special(),
                    error => error.into(),
                })
        }
        Some(_) => Err(special()),
    }
}

pub(super) fn write_rev_index_configured(repo: Option<&Repository>) -> Result<bool, Error> {
    Ok(repo
        .map(|repo| repo.config_bool("pack.writeReverseIndex"))
        .transpose()?
        .flatten()
        .unwrap_or(true))
}

pub(super) fn mtime_u32(seconds: i64) -> u32 {
    seconds.clamp(0, i64::from(u32::MAX)) as u32
}

pub(super) fn parse_cruft_expiration(value: &str) -> Result<Option<u32>, Error> {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_err(boxed)?;
    let now_seconds = i64::try_from(now.as_secs()).map_err(boxed)?;
    Ok(match Expiry::parse(value, now_seconds)? {
        Expiry::Never => None,
        Expiry::All => Some(u32::MAX),
        Expiry::Before(seconds) => Some(mtime_u32(seconds)),
    })
}

/// Expire cruft candidates whose mtime is `<= cutoff` unless transitively
/// reachable from a kept (`mtime > cutoff`) cruft candidate; rescued objects
/// have their mtime bumped to `cutoff` to match Git's cruft semantics.
pub(super) fn filter_cruft_by_expiration(
    hash: HashKind,
    reader: &mut ReadSession<&ObjectDatabase>,
    mtimes: &mut BTreeMap<Oid, u32>,
    cutoff: u32,
    protected: impl Iterator<Item = Oid>,
) -> Result<(), Error> {
    if mtimes.values().all(|&ts| ts > cutoff) {
        return Ok(());
    }
    let mut kept = BTreeSet::new();
    let mut worklist = Vec::new();
    // A retained pack is outside the expiry table but may point into it.
    // Every object in such a pack is a root, including intermediate trees.
    for oid in protected {
        if kept.insert(oid) && reader.packed_kind(oid)? != Some(ObjectKind::Blob) {
            worklist.push(oid);
        }
    }
    for (&oid, &ts) in mtimes.iter() {
        if ts > cutoff && kept.insert(oid) {
            worklist.push(oid);
        }
    }
    let mut edges = 0usize;
    while let Some(oid) = worklist.pop() {
        let object = reader.read(oid)?;
        for (target, _) in links(hash, &object).map_err(boxed)? {
            edges += 1;
            if edges > super::MAX_EDGES {
                return Err(store::Error::Limit("cruft reachability links").into());
            }
            if mtimes.contains_key(&target) && kept.insert(target) {
                if let Some(ts) = mtimes.get_mut(&target)
                    && *ts < cutoff
                {
                    *ts = cutoff;
                }
                worklist.push(target);
            }
        }
    }
    mtimes.retain(|oid, _| kept.contains(oid));
    Ok(())
}

fn normalize_pack_name(name: &[u8]) -> Vec<u8> {
    let stem = name
        .strip_suffix(b".pack")
        .or_else(|| name.strip_suffix(b".idx"))
        .unwrap_or(name);
    [stem, b".idx"].concat()
}

fn midx_layer_filename(hex: &[u8]) -> Vec<u8> {
    [b"multi-pack-index-".as_slice(), hex, b".midx"].concat()
}

fn midx_bitmap_filename(hex: &[u8]) -> Vec<u8> {
    [b"multi-pack-index-".as_slice(), hex, b".bitmap"].concat()
}

fn parse_layer_oid(hash: HashKind, hex: &[u8]) -> Result<Oid, Error> {
    let id =
        ObjectId::from_hex(hex).map_err(|_| store::Error::Malformed("multi-pack-index hash"))?;
    if id.kind() != hash {
        return Err(store::Error::Malformed("multi-pack-index hash").into());
    }
    Ok(id.oid())
}

fn read_chain_hexes(midx_dir: &Anchor, hash: HashKind) -> Result<Vec<Vec<u8>>, Error> {
    let Some(chain) = store::read_optional(
        midx_dir,
        MIDX_CHAIN,
        store::odb::PACK_LIMIT * (hash.byte_len() * 2 + 1),
    )?
    else {
        return Ok(Vec::new());
    };
    let mut hexes = Vec::new();
    for line in chain
        .strip_suffix(b"\n")
        .unwrap_or(&chain)
        .split(|&b| b == b'\n')
    {
        if line.is_empty() {
            return Err(store::Error::Malformed("multi-pack-index chain").into());
        }
        parse_layer_oid(hash, line)?;
        hexes.push(line.to_vec());
    }
    Ok(hexes)
}

type CruftSelection = (BTreeSet<Oid>, Option<BTreeMap<Oid, u32>>);
type ChainSnapshot = (Option<crate::fsx::Meta>, Vec<Vec<u8>>, Vec<midx::Midx>);

fn read_existing_chain(midx_dir: &Anchor, hash: HashKind) -> Result<ChainSnapshot, Error> {
    let meta = midx_dir.lstat(MIDX_CHAIN)?;
    if meta.is_none() {
        return Ok((None, Vec::new(), Vec::new()));
    }
    let hexes = read_chain_hexes(midx_dir, hash)?;
    let mut remaining = store::odb::PACK_INDEX_LIMIT;
    let mut packs_left = store::odb::PACK_LIMIT;
    let mut layers = Vec::with_capacity(hexes.len());
    for hex in &hexes {
        let expected = parse_layer_oid(hash, hex)?;
        let name = midx_layer_filename(hex);
        let data = store::midx::read(midx_dir, &name, hash, remaining)?
            .ok_or(store::Error::Malformed("missing multi-pack-index layer"))?;
        if !data.ends_with(expected.as_bytes()) {
            return Err(store::Error::Checksum("multi-pack-index chain").into());
        }
        remaining -= data.len();
        let layer = midx::Midx::parse(hash, data, packs_left)?;
        packs_left = packs_left.saturating_sub(layer.pack_names().len());
        layers.push(layer);
    }
    Ok((meta, hexes, layers))
}

fn unlink_layer_files(midx_dir: &Anchor, hex: &[u8]) -> Result<(), Error> {
    for name in [midx_layer_filename(hex), midx_bitmap_filename(hex)] {
        if midx_dir.lstat(&name)?.is_some() {
            let _ = midx_dir.unlink(&name);
        }
    }
    Ok(())
}

pub(super) fn publish_sidecar_at(dir: &Anchor, name: &[u8], bytes: &[u8]) -> Result<(), Error> {
    let mut lock = LockFile::acquire_at(dir, name, crate::fsx::FsyncComponent::PackMetadata)?;
    if let Some(existing) = store::read_optional(dir, name, bytes.len())?
        && existing == bytes
    {
        return Ok(());
    }
    lock.write_all(bytes)?;
    lock.sync_content()?;
    lock.publish_replacing_readonly()
}

fn ingest(stage: &Quarantine<'_>, input: impl Read) -> Result<(), Error> {
    let mut file = stage.create_pack().map_err(boxed)?;
    if io::copy(&mut input.take(MAX_STREAM_PACK + 1), &mut file)? > MAX_STREAM_PACK {
        return Err(store::Error::Limit("pack size").into());
    }
    crate::fsx::sync_file(&file, crate::fsx::FsyncComponent::Pack)?;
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

fn publish_pack_files(
    pack: &Path,
    index: &Path,
    data: impl Read,
    bytes: &[u8],
    mtimes: Option<(&Path, &[u8])>,
    reverse: Option<(&Path, &[u8])>,
) -> Result<(), Error> {
    let (pack_dir, pack_name) = explicit(pack)?;
    let (idx_dir, idx_name) = explicit(index)?;
    let mtimes_at = mtimes
        .map(|(path, content)| {
            let (dir, name) = explicit(path)?;
            Ok::<_, Error>((dir, name, content))
        })
        .transpose()?;
    let rev_at = reverse
        .map(|(path, content)| {
            let (dir, name) = explicit(path)?;
            Ok::<_, Error>((dir, name, content))
        })
        .transpose()?;
    publish_pack_files_at(
        (&pack_dir, pack_name),
        (&idx_dir, idx_name),
        data,
        bytes,
        mtimes_at.as_ref().map(|(d, n, c)| (d, *n, *c)),
        rev_at.as_ref().map(|(d, n, c)| (d, *n, *c)),
    )
}

fn publish_pack_files_at(
    (pack_dir, pack_name): (&Anchor, &[u8]),
    (idx_dir, idx_name): (&Anchor, &[u8]),
    mut data: impl Read,
    bytes: &[u8],
    mtimes: Option<(&Anchor, &[u8], &[u8])>,
    reverse: Option<(&Anchor, &[u8], &[u8])>,
) -> Result<(), Error> {
    if pack_dir.id()? == idx_dir.id()? && pack_name.eq_ignore_ascii_case(idx_name) {
        return Err(Error::UnsupportedCapability(
            "pack and index output are the same file",
        ));
    }
    let old_index = idx_dir.lstat(idx_name)?;
    let mut idx_lock =
        LockFile::acquire_at(idx_dir, idx_name, crate::fsx::FsyncComponent::PackMetadata)?;
    idx_lock.write_all(bytes)?;
    idx_lock.sync_content()?;
    match pack_dir.lstat(pack_name)? {
        None => {
            let mut pack_lock =
                LockFile::acquire_at(pack_dir, pack_name, crate::fsx::FsyncComponent::Pack)?;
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
    if let Some((dir, name, content)) = mtimes {
        failpoint("pack-plumbing.before-mtimes")?;
        publish_sidecar_at(dir, name, content)?;
    }
    if let Some((dir, name, content)) = reverse {
        failpoint("pack-plumbing.before-rev")?;
        publish_sidecar_at(dir, name, content)?;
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

fn has_midx_chain(pack: &Anchor) -> Result<bool, Error> {
    if pack.lstat(MIDX_DIR)?.is_none() {
        return Ok(false);
    }
    let midx_dir = pack.sub(MIDX_DIR)?;
    Ok(midx_dir.lstat(MIDX_CHAIN)?.is_some())
}

fn try_reuse_existing_midx(
    storage: &Storage<'_>,
    pack: &Anchor,
    entries: &[(Vec<u8>, Kind)],
    options: &MidxWriteOptions,
    want_bitmap: bool,
) -> Result<Option<bool>, Error> {
    let mut regular_packs = BTreeSet::new();
    let mut on_disk_idxs = Vec::new();
    let mut pack_oids = Vec::new();
    for (name, kind) in entries {
        if name.ends_with(b".pack") && matches!(kind, Kind::File { .. }) {
            regular_packs.insert(name.as_slice());
        }
    }
    for (name, kind) in entries {
        if !name.ends_with(b".idx") {
            continue;
        }
        if !matches!(kind, Kind::File { .. }) {
            return Ok(None);
        }
        let Some(hex) = name
            .strip_prefix(b"pack-")
            .and_then(|rest| rest.strip_suffix(b".idx"))
        else {
            continue;
        };
        let Ok(oid) = ObjectId::from_hex(hex) else {
            continue;
        };
        if oid.kind() != storage.hash {
            continue;
        }
        let pack_name = [b"pack-".as_slice(), hex, b".pack"].concat();
        if !regular_packs.contains(pack_name.as_slice()) {
            return Ok(None);
        }
        on_disk_idxs.push(name.clone());
        pack_oids.push((pack_name, oid.oid()));
    }
    if on_disk_idxs.is_empty() {
        return Ok(None);
    }
    on_disk_idxs.sort_unstable();
    let raw = match midx::read(pack, MIDX, storage.hash, store::odb::PACK_INDEX_LIMIT) {
        Ok(Some(raw)) => raw,
        Ok(None) | Err(_) => return Ok(None),
    };
    if raw.get(4) != Some(&1) {
        return Ok(None);
    }
    let Ok(existing) = midx::Midx::parse(storage.hash, raw, store::odb::PACK_LIMIT) else {
        return Ok(None);
    };
    let mut midx_packs = existing.pack_names().to_vec();
    midx_packs.sort_unstable();
    if midx_packs != on_disk_idxs {
        return Ok(None);
    }
    let existing_pref = existing.preferred_pack_name().ok().flatten();
    // When `--preferred-pack` is specified, require exact match. When omitted,
    // accept either rgit's exact `(mtime, name)` oldest pack OR (for C Git-written
    // bitmaps carrying a commit lookup table) any pack tied for the oldest
    // whole-second `mtime`, matching C Git's own whole-second tie-break.
    let require_lookup_table = match &options.preferred_pack {
        Some(name) => {
            let index = normalize_pack_name(name);
            if on_disk_idxs.binary_search(&index).is_err() {
                return Err(Error::UnsupportedCapability(
                    "preferred pack is not an indexed pack in this repository",
                ));
            }
            if existing_pref != Some(index.as_slice()) {
                return Ok(None);
            }
            false
        }
        None => {
            let Some(pref) = existing_pref else {
                return Ok(None);
            };
            let mut pack_mtimes = Vec::with_capacity(on_disk_idxs.len());
            for name in &on_disk_idxs {
                let data = [&name[..name.len() - 4], b".pack"].concat();
                let mtime = pack.lstat(&data)?.map(|meta| meta.mtime);
                pack_mtimes.push((name.as_slice(), mtime));
            }
            let exact_default = pack_mtimes
                .iter()
                .min_by_key(|&&(name, mtime)| (mtime, name))
                .map(|&(name, _)| name);
            if exact_default == Some(pref) {
                false
            } else {
                let min_sec = pack_mtimes
                    .iter()
                    .filter_map(|&(_, mtime)| mtime.map(|(sec, _)| sec))
                    .min();
                let pref_sec = pack_mtimes
                    .iter()
                    .find_map(|&(name, mtime)| (name == pref).then(|| mtime.map(|(sec, _)| sec)))
                    .flatten();
                if min_sec.is_some() && pref_sec == min_sec {
                    true
                } else {
                    return Ok(None);
                }
            }
        }
    };
    if want_bitmap {
        let Ok(id) = existing.checksum(storage.hash) else {
            return Ok(None);
        };
        let roots: Vec<_> = storage.refs()?.into_iter().map(|(id, _)| id).collect();
        // Overlap bitmap freshness check with parallel pack/idx checksum verification.
        let (verify_res, fresh_res) = std::thread::scope(|scope| {
            let db = &storage.db;
            let hash = storage.hash;
            let existing_ref = &existing;
            let roots_ref = &roots;
            let fresh_handle = scope.spawn(move || {
                store::bitmap::midx_bitmap_is_fresh(pack, db, hash, existing_ref, id, roots_ref)
            });
            let verify_res = verify_pack_pairs(pack, &pack_oids);
            let fresh_res = fresh_handle
                .join()
                .map_err(|_| store::Error::Malformed("bitmap freshness worker failed"))
                .and_then(|inner| inner);
            (verify_res, fresh_res)
        });
        verify_res?;
        match fresh_res {
            Ok(Some(cgit_style)) if !require_lookup_table || cgit_style => Ok(Some(true)),
            Ok(_) | Err(_) => Ok(None),
        }
    } else if require_lookup_table {
        Ok(None)
    } else {
        Ok(Some(false))
    }
}

fn verify_pack_pairs(pack: &Anchor, pack_oids: &[(Vec<u8>, Oid)]) -> Result<(), Error> {
    let workers = std::thread::available_parallelism()
        .map_or(1, usize::from)
        .clamp(1, 8)
        .min(pack_oids.len() / 2);
    if workers <= 1 {
        if pack_oids.len() == 1 {
            let (name, expected) = &pack_oids[0];
            store::pack::verify_pair(pack, name, *expected)?;
        } else {
            for (name, expected) in pack_oids {
                store::pack::transfer::verify_pair_checksums(pack, name, *expected)?;
            }
        }
        return Ok(());
    }
    let chunk_size = pack_oids.len().div_ceil(workers);
    let mut chunks = pack_oids.chunks(chunk_size);
    let first = chunks.next().unwrap_or(&[]);
    let results: Vec<Result<(usize, u64), store::Error>> = std::thread::scope(|scope| {
        let handles: Vec<_> = chunks
            .map(|chunk| {
                scope.spawn(move || {
                    store::reset_hotpath_counters();
                    for (name, expected) in chunk {
                        store::pack::transfer::verify_pair_checksums(pack, name, *expected)?;
                    }
                    let counters = store::hotpath_counters();
                    Ok::<_, store::Error>((counters.pack_verifies, counters.pack_verify_bytes))
                })
            })
            .collect();
        let first_res = (|| {
            for (name, expected) in first {
                store::pack::transfer::verify_pair_checksums(pack, name, *expected)?;
            }
            Ok::<_, store::Error>((0usize, 0u64))
        })();
        let mut out = Vec::with_capacity(handles.len() + 1);
        out.push(first_res);
        for handle in handles {
            out.push(
                handle
                    .join()
                    .map_err(|_| store::Error::Malformed("pack verification worker failed"))
                    .and_then(|res| res),
            );
        }
        out
    });
    let mut total_verifies = 0usize;
    let mut total_bytes = 0u64;
    for res in results {
        let (verifies, bytes) = res?;
        total_verifies += verifies;
        total_bytes += bytes;
    }
    store::count_work(|work| {
        work.pack_verifies += total_verifies;
        work.pack_verify_bytes += total_bytes;
    });
    Ok(())
}

fn garbage(counts: &mut ObjectCounts, dir: &[u8], name: &[u8], size: u64) {
    counts.garbage += 1;
    counts.garbage_bytes += size;
    counts.garbage_paths.push([dir, b"/", name].concat());
}

fn count_packs(
    objects: &Anchor,
    hash: HashKind,
    counts: &mut ObjectCounts,
    loose: &mut HashSet<ObjectId>,
) -> Result<(), Error> {
    let dir = objects.sub(b"pack")?;
    let mut files = dir.read_dir_types(b"")?;
    files.sort_unstable_by(|a, b| a.0.cmp(&b.0));
    let regular = |name: &[u8]| {
        files
            .binary_search_by(|(path, _)| path.as_slice().cmp(name))
            .is_ok_and(|i| matches!(files[i].1, Kind::File { .. }))
    };
    let mut probe = Vec::with_capacity(80);
    let mut valid_idx_stems: Vec<&[u8]> = Vec::new();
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
        let is_known_ext = matches!(
            ext,
            b".idx" | b".pack" | b".keep" | b".rev" | b".bitmap" | b".mtimes" | b".promisor"
        );
        let valid = if is_known_ext && matches!(kind, Kind::File { .. }) {
            let has_pack = if ext == b".pack" {
                true
            } else {
                probe.clear();
                probe.extend_from_slice(stem);
                probe.extend_from_slice(b".pack");
                regular(&probe)
            };
            has_pack
                && if ext == b".idx" {
                    true
                } else {
                    probe.clear();
                    probe.extend_from_slice(stem);
                    probe.extend_from_slice(b".idx");
                    regular(&probe)
                }
        } else {
            false
        };
        if valid && ext == b".idx" {
            valid_idx_stems.push(stem);
        } else if !valid && let Some(meta) = dir.lstat(name)? {
            garbage(counts, b"pack", name, meta.len);
        }
    }
    if loose.is_empty() && valid_idx_stems.len() >= 16 {
        #[cfg(unix)]
        let workers = std::thread::available_parallelism()
            .map_or(1, |n| n.get().min(4))
            .min(valid_idx_stems.len() / 8);
        #[cfg(not(unix))]
        let workers = 1;
        if workers >= 2 {
            let chunk_len = valid_idx_stems.len().div_ceil(workers);
            let io_scope = crate::fsx::current_io_scope();
            let scan_stems = |stems: &[&[u8]]| -> Result<(usize, usize, u64), Error> {
                let mut empty = HashSet::new();
                let mut name_buf = Vec::with_capacity(80);
                let mut packs = 0usize;
                let mut packed = 0usize;
                let mut pack_bytes = 0u64;
                for &stem in stems {
                    name_buf.clear();
                    name_buf.extend_from_slice(stem);
                    name_buf.extend_from_slice(b".idx");
                    let (n, _, index_len) =
                        store::pack::count_index(&dir, &name_buf, hash, &mut empty)?;
                    name_buf.truncate(stem.len());
                    name_buf.extend_from_slice(b".pack");
                    let pack_len = dir
                        .lstat(&name_buf)?
                        .ok_or_else(|| changed("pack inventory"))?
                        .len;
                    packs += 1;
                    packed += n;
                    pack_bytes += index_len + pack_len;
                }
                Ok((packs, packed, pack_bytes))
            };
            let mut chunks = valid_idx_stems.chunks(chunk_len);
            let first = chunks.next().unwrap_or(&[]);
            let parts: Vec<Result<(usize, usize, u64), Error>> = std::thread::scope(|scope| {
                let mut handles = Vec::with_capacity(workers.saturating_sub(1));
                for slice in chunks {
                    let io = io_scope.clone();
                    handles.push(scope.spawn(move || {
                        let _guard = crate::fsx::enter_io_scope(io);
                        scan_stems(slice)
                    }));
                }
                let mut out = Vec::with_capacity(workers);
                out.push(scan_stems(first));
                for handle in handles {
                    match handle.join() {
                        Ok(res) => out.push(res),
                        Err(_) => out
                            .push(Err(
                                store::Error::Malformed("pack count worker failed").into()
                            )),
                    }
                }
                out
            });
            for part in parts {
                let (packs, packed, pack_bytes) = part?;
                counts.packs += packs;
                counts.packed += packed;
                counts.pack_bytes += pack_bytes;
            }
            return Ok(());
        }
    }
    for stem in valid_idx_stems {
        probe.clear();
        probe.extend_from_slice(stem);
        probe.extend_from_slice(b".idx");
        let (packed, duplicates, index_len) = store::pack::count_index(&dir, &probe, hash, loose)?;
        probe.truncate(stem.len());
        probe.extend_from_slice(b".pack");
        counts.packs += 1;
        counts.packed += packed;
        counts.pack_bytes += index_len
            + dir
                .lstat(&probe)?
                .ok_or_else(|| changed("pack inventory"))?
                .len;
        counts.prune_packable += duplicates;
    }
    Ok(())
}

#[test]
fn complete_pack_limits_include_the_trailer() -> Result<(), Box<dyn std::error::Error>> {
    let temp = tempfile::tempdir()?;
    let repo = crate::write::init(temp.path(), &crate::write::InitOptions::default())?;
    let id = repo.write_blob(b"pack me")?;
    let input = format!("{id}\n");
    let encode = |limit| {
        let mut output = Vec::new();
        repo.encode_pack(
            input.as_bytes(),
            PackOptions::default(),
            false,
            &mut output,
            None,
            limit,
            true,
        )?;
        Ok::<_, Error>(output)
    };
    let pack = encode(MAX_BUFFERED_PACK)?;
    assert_eq!(pack, encode(pack.len() as u64)?);
    assert!(encode(pack.len() as u64 - 1).is_err());
    for hash in [HashKind::Sha1, HashKind::Sha256] {
        let width = hash.byte_len() as u64;
        assert_eq!(
            record_limit(MAX_BUFFERED_PACK, hash)? + width,
            512 * 1024 * 1024
        );
        assert_eq!(
            record_limit(MAX_STREAM_PACK, hash)? + width,
            64 * 1024 * 1024 * 1024
        );
        assert!(record_limit(11 + width, hash).is_err());
    }
    Ok(())
}
