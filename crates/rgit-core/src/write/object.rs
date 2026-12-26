//! OWNER: WP1. Durable loose object storage.
//!
//! Objects are written like C Git's loose object store: zlib-compressed
//! `<kind> <size>\0<data>` under `objects/<xx>/<rest>`. Content goes to an
//! exclusively created temporary file in the destination fan-out directory,
//! is synced, made read-only, then published with a hard link that never
//! replaces an existing object (or, where links are unsupported, an atomic
//! no-replace rename; with neither, the write is refused). The fan-out
//! directory is synced before returning, so an object is durable before any
//! index or reference names it. An entry already present under the object's
//! name counts as the object only after its content is inflated and hashed.
//!
//! Loose and packed reads use the native anchored object store. Alternate
//! object directories are refused.

use super::sharing::Sharing;
use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::fs::File;
use std::io::{BufRead, BufReader, Read, Write};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};

use rgit_kernel::oid::{self, HashKind, ObjectHeader};
use zlib_rs::{Deflate, DeflateFlush, Inflate, InflateFlush, Status};

use crate::fsx::{Anchor, FsyncComponent, Kind, Root};
use crate::inspection::{hash_chunks, store_corrupt};
use crate::store::odb::{ObjectDatabase, ReadSession};
use crate::{Error, ObjectId, ObjectKind, Repository};

/// Upper bound on concurrent `fsync()` workers during batch loose-object publication.
const BATCH_SYNC_WORKERS: usize = 8;
/// Maximum open temporary files held per batch chunk (keeps fd count well below macOS default 256).
const BATCH_CHUNK_SIZE: usize = 24;

#[cfg(debug_assertions)]
fn observe_io(operation: &str, work: usize) {
    static ENABLED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    if *ENABLED.get_or_init(|| std::env::var_os("RGIT_TEST_COUNT_WRITE_IO").is_some()) {
        eprintln!("rgit-test-write-io {operation} {work}");
    }
}

#[cfg(not(debug_assertions))]
#[inline(always)]
fn observe_io(_operation: &str, _work: usize) {}

pub(super) fn failpoint_active() -> bool {
    #[cfg(all(feature = "failpoints", debug_assertions))]
    {
        std::env::var_os("RGIT_FAILPOINT").is_some()
    }
    #[cfg(not(all(feature = "failpoints", debug_assertions)))]
    {
        false
    }
}

/// Blobs above this size are streamed through staging and never buffered.
pub(super) const STREAM_BLOB: u64 = 256 * 1024;

/// Keep the caller's path and error type available through verification.
pub(super) trait BlobSource {
    fn open(&self) -> Result<File, Error>;
    fn changed(&self) -> Error;
}

/// The content of one object in an installation batch.
#[derive(Clone, Copy)]
pub(super) enum Payload<'a> {
    /// Bytes already verified against the object ID.
    Bytes(&'a [u8]),
    /// A blob of `size` bytes, read (and verified against the object ID)
    /// only if the repository does not have it yet.
    Stream {
        size: usize,
        source: &'a dyn BlobSource,
    },
}

pub(super) struct BatchObject<'a> {
    pub(super) id: ObjectId,
    pub(super) kind: ObjectKind,
    pub(super) data: Payload<'a>,
}

impl Repository {
    /// Store `data` as a blob, returning its ID in the repository's hash.
    /// The object file and its directory are synced before returning.
    pub fn write_blob(&self, data: &[u8]) -> Result<ObjectId, Error> {
        self.write_loose_object(ObjectKind::Blob, data)
    }

    /// Store an object of any kind durably and return its ID. An object that
    /// already exists is not rewritten; an existing loose copy is verified
    /// and synced so the caller may rely on it being durable.
    pub(crate) fn write_loose_object(
        &self,
        kind: ObjectKind,
        data: &[u8],
    ) -> Result<ObjectId, Error> {
        let common = self.common_anchor()?;
        check_object_store(&common)?;
        self.write_loose_object_at(&common, kind, data)
    }

    /// [`Self::write_loose_object`] relative to an already opened common
    /// Git directory anchor. Every path below `common` is resolved through
    /// descriptors without following symlinks.
    pub(crate) fn write_loose_object_at(
        &self,
        common: &Anchor,
        kind: ObjectKind,
        data: &[u8],
    ) -> Result<ObjectId, Error> {
        let _fsync = self.enter_fsync_policy()?;
        let id = install_shared(
            &mut WriteReader::default(),
            common,
            self.object_hash(),
            kind,
            data,
            Sharing::configured(&self.inner)?,
        )?;
        // The caller may report this ID without publishing anything.
        crate::fsx::settle()?;
        Ok(id)
    }
}

pub(super) fn install_object(
    common: &Anchor,
    hash: HashKind,
    kind: ObjectKind,
    data: &[u8],
) -> Result<ObjectId, Error> {
    let id = install_shared(&mut WriteReader::default(), common, hash, kind, data, None)?;
    crate::fsx::settle()?;
    Ok(id)
}

fn install_shared(
    reader: &mut WriteReader,
    common: &Anchor,
    hash: HashKind,
    kind: ObjectKind,
    data: &[u8],
    sharing: Option<Sharing>,
) -> Result<ObjectId, Error> {
    let id = hash_object(hash, kind, data)?;
    let objects = common.sub(b"objects")?;
    if existing_loose(&objects, &id)? {
        return Ok(id);
    }
    if !id.is_empty_tree() && reader.present(common, id)? {
        return Ok(id);
    }
    install_loose(common, &objects, id, kind, data, sharing)
}

/// Install a batch of objects whose IDs have already been verified against
/// `data`, strictly preserving ADR-0003 durability (every loose object file,
/// every touched fan-out directory, and `objects/` if any fan-out directory
/// was created are synced before returning) while:
/// - opening `objects/` and the ODB at most once for the whole batch,
/// - reusing zlib compression buffers across objects,
/// - syncing `objects/` at most once and each distinct `objects/xx` once, and
/// - issuing bounded parallel `file.sync_all()` and directory `sync()` barriers
///   so the kernel coalesces disk flushes across the batch.
pub(super) fn install_batch_shared(
    common: &Anchor,
    hash: HashKind,
    items: &[BatchObject<'_>],
    sharing: Option<Sharing>,
) -> Result<(), Error> {
    if items.is_empty() {
        return Ok(());
    }
    let objects = common.sub(b"objects")?;
    let mut seen = HashSet::with_capacity(items.len());
    let mut fanouts: BTreeMap<[u8; 2], Anchor> = BTreeMap::new();
    let mut touched_fanouts: BTreeSet<[u8; 2]> = BTreeSet::new();
    let mut odb = None;

    struct Pending<'a> {
        id: ObjectId,
        kind: ObjectKind,
        data: Payload<'a>,
        fanout: [u8; 2],
        name: Vec<u8>,
    }

    // Existing loose trees require the same durability barrier as new
    // objects. Hold only a chunk of verified handles and finish syncing
    // all of them before publishing any new object. Keep failpoints serial.
    let allow_parallel = !failpoint_active();
    let sync_loose = crate::fsx::current_fsync_policy().should_sync(FsyncComponent::LooseObject);
    let mut existing = Vec::new();
    let mut sync_existing = |file: File| -> Result<(), Error> {
        if !sync_loose {
            drop(file);
            return Ok(());
        }
        if !allow_parallel {
            return hand_over(&file);
        }
        existing.push(file);
        if existing.len() == BATCH_CHUNK_SIZE {
            sync_existing_batch(&existing)?;
            existing.clear();
        }
        Ok(())
    };

    let mut to_write: Vec<Pending<'_>> = Vec::new();
    for item in items {
        if !seen.insert(item.id) {
            continue;
        }
        let (fanout, name) = loose_names_bytes(&item.id)?;
        // Probe loose store through cached fan-out handles when possible.
        let fan_exists = if fanouts.contains_key(&fanout) {
            true
        } else {
            match objects.lstat(&fanout)? {
                Some(meta) if meta.kind == Kind::Dir => {
                    if fanouts.len() < BATCH_CHUNK_SIZE {
                        fanouts.insert(fanout, objects.sub(&fanout)?);
                        true
                    } else {
                        let fan = objects.sub(&fanout)?;
                        match fan.lstat(&name)? {
                            None => false,
                            Some(meta) if matches!(meta.kind, Kind::File { .. }) => {
                                sync_existing(verify_loose_object(&fan, &name, &item.id)?)?;
                                touched_fanouts.insert(fanout);
                                continue;
                            }
                            Some(_) => {
                                return Err(Error::UnsupportedCapability(
                                    "symlink or special loose object file",
                                ));
                            }
                        }
                    }
                }
                None => false,
                Some(_) => {
                    // Match `existing_loose`: a symlink or non-directory at the
                    // fan-out name is refused before consulting packed objects.
                    let _ = objects.lstat(&loose_rel(&item.id)?)?;
                    return Err(Error::UnsupportedCapability(
                        "symlink or special loose object file",
                    ));
                }
            }
        };
        if fan_exists && let Some(fan) = fanouts.get(&fanout) {
            match fan.lstat(&name)? {
                None => {}
                Some(meta) if matches!(meta.kind, Kind::File { .. }) => {
                    sync_existing(verify_loose_object(fan, &name, &item.id)?)?;
                    touched_fanouts.insert(fanout);
                    continue;
                }
                Some(_) => {
                    return Err(Error::UnsupportedCapability(
                        "symlink or special loose object file",
                    ));
                }
            }
        }
        if !item.id.is_empty_tree() {
            let db = match odb.as_mut() {
                Some(db) => db,
                None => {
                    observe_io("obj-odb-open", 1);
                    odb.insert(ReadSession::for_writes(ObjectDatabase::open(common, hash)?))
                }
            };
            // Authenticate a large packed copy without keeping its content.
            let packed = match item.data {
                Payload::Bytes(_) => db.read(item.id.oid()).map(drop),
                Payload::Stream { .. } => db.authenticate_large_blob(item.id.oid()),
            };
            match packed {
                Ok(()) => continue, // Packed/alternate object is already durable.
                Err(crate::store::Error::MissingObject(missing)) if missing == item.id.oid() => {}
                Err(error) => return Err(error.into()),
            }
        }
        if item.kind == ObjectKind::Tree {
            crate::store::count_work(|work| work.tree_writes += 1);
        }
        to_write.push(Pending {
            id: item.id,
            kind: item.kind,
            data: item.data,
            fanout,
            name,
        });
    }
    drop(odb);

    sync_existing_batch(&existing)?;
    drop(existing);
    // New objects flush the drive before they are linked. Without any, the
    // existing copies still have to be durable when this returns.
    if to_write.is_empty() {
        crate::fsx::settle()?;
    }

    // Group objects sharing a fan-out directory into adjacent slots so chunking
    // keeps fan-out descriptor reuse maximal.
    to_write.sort_by(|a, b| a.fanout.cmp(&b.fanout).then_with(|| a.name.cmp(&b.name)));

    let mut any_fanout_created = false;
    let mut published_items: Vec<([u8; 2], ObjectId)> = Vec::with_capacity(to_write.len());
    let mut deflate = Deflate::new(1, true, 15);
    let mut scratch = vec![0u8; 64 * 1024];

    let cleanup_temps = |written: &mut [WrittenTemp], fan_map: &BTreeMap<[u8; 2], Anchor>| {
        for temp in written.iter_mut() {
            temp.file.take();
            if let Some(fan) = fan_map.get(&temp.fanout) {
                let _ = fan.unlink(&temp.temporary);
            }
        }
    };

    for chunk in to_write.chunks(BATCH_CHUNK_SIZE) {
        // Keep open fan-out descriptors bounded across large batches.
        if fanouts.len() > BATCH_CHUNK_SIZE {
            fanouts.clear();
        }
        for item in chunk {
            if !fanouts.contains_key(&item.fanout) || failpoint_active() {
                super::failpoint("object.before-fanout")?;
                let created = objects.mkdir(&item.fanout)?;
                if let std::collections::btree_map::Entry::Vacant(entry) =
                    fanouts.entry(item.fanout)
                {
                    let fan = objects.sub(&item.fanout)?;
                    if created {
                        #[cfg(unix)]
                        if let Some(policy) = sharing {
                            fan.adjust_directory_mode(|mode| policy.mode(mode, true))?;
                        }
                        any_fanout_created = true;
                    }
                    entry.insert(fan);
                } else if created {
                    any_fanout_created = true;
                }
            }
        }

        // Phase 1: write + compress + set_read_only all temporary files in this
        // chunk into the page cache before issuing `file.sync_all()`.
        let mut written: Vec<WrittenTemp> = Vec::with_capacity(chunk.len());
        for item in chunk {
            let fan = fanouts
                .get(&item.fanout)
                .ok_or_else(|| Error::UnsupportedCapability("missing fan-out directory handle"))?;
            match write_temporary_unsynced(
                fan,
                &item.id,
                item.kind,
                item.data,
                sharing,
                &mut deflate,
                &mut scratch,
            ) {
                Ok((temporary, file)) => written.push(WrittenTemp {
                    id: item.id,
                    fanout: item.fanout,
                    name: item.name.clone(),
                    temporary,
                    file: Some(file),
                }),
                Err(error) => {
                    cleanup_temps(&mut written, &fanouts);
                    return Err(error);
                }
            }
        }

        // Phase 2: sync every temporary file in the chunk before publishing
        // (no-op when `loose-object` syncing is disabled in `core.fsync`).
        let sync_result = if sync_loose {
            let files: Vec<&File> = written.iter().filter_map(|t| t.file.as_ref()).collect();
            observe_io("obj-file-sync", files.len());
            sync_file_batch(&files, allow_parallel)
        } else {
            Ok(())
        };
        // Close all temporary file handles promptly once synced.
        for temp in &mut written {
            temp.file.take();
        }
        if let Err(error) = sync_result {
            cleanup_temps(&mut written, &fanouts);
            return Err(error);
        }

        // Phase 3: publish every temporary file via hard_link / rename_noreplace
        // and unlink our temporary file. On any error, clean up remaining temps.
        for index in 0..written.len() {
            let fan = fanouts
                .get(&written[index].fanout)
                .ok_or_else(|| Error::UnsupportedCapability("missing fan-out directory handle"))?;
            let published = publish(
                fan,
                &written[index].temporary,
                &written[index].name,
                &written[index].id,
            );
            let removed = match fan.unlink(&written[index].temporary) {
                Err(Error::Io(error)) if error.kind() != std::io::ErrorKind::NotFound => {
                    Err(Error::Io(error))
                }
                _ => Ok(()),
            };
            if let Err(error) = published.and(removed) {
                cleanup_temps(&mut written[index + 1..], &fanouts);
                return Err(error);
            }
            touched_fanouts.insert(written[index].fanout);
            published_items.push((written[index].fanout, written[index].id));
        }
    }

    // Phase 4: sync all distinct touched fan-out directories (each ONCE) and
    // `objects/` (AT MOST ONCE if any fan-out directory was newly created)
    // when `loose-object` syncing is enabled.
    if sync_loose {
        let mut dirs_to_sync: Vec<(bool, Anchor)> = Vec::new();
        if any_fanout_created {
            dirs_to_sync.push((true, objects.clone()));
        }
        let touched_list: Vec<[u8; 2]> = touched_fanouts.into_iter().collect();
        for fan_chunk in touched_list.chunks(BATCH_CHUNK_SIZE) {
            for &fanout in fan_chunk {
                let fan = match fanouts.get(&fanout) {
                    Some(fan) => fan.clone(),
                    None => objects.sub(&fanout)?,
                };
                dirs_to_sync.push((false, fan));
            }
            sync_dirs_batch(&dirs_to_sync, allow_parallel && dirs_to_sync.len() >= 2)?;
            dirs_to_sync.clear();
        }
        if !dirs_to_sync.is_empty() {
            sync_dirs_batch(&dirs_to_sync, allow_parallel && dirs_to_sync.len() >= 2)?;
        }
    }

    // Phase 5: confirm every newly published object is still reachable from
    // `common` at the held fan-out directory.
    for (fanout, id) in published_items {
        if let Some(fan) = fanouts.get(&fanout) {
            same_entry(common, fan, &id)?;
        } else {
            let fan = objects.sub(&fanout)?;
            same_entry(common, &fan, &id)?;
        }
    }
    Ok(())
}

struct WrittenTemp {
    id: ObjectId,
    fanout: [u8; 2],
    name: Vec<u8>,
    temporary: Vec<u8>,
    file: Option<File>,
}

fn sync_existing_batch(files: &[File]) -> Result<(), Error> {
    if files.is_empty() {
        return Ok(());
    }
    observe_io("obj-reuse-batch", 1);
    sync_batch(files, true, hand_over)
}

/// Cached trees have no new payload to install. Give their verified loose
/// copies the same bounded file and directory syncs as install_batch_shared.
pub(super) fn sync_cached_loose(objects: &Anchor, ids: &BTreeSet<oid::Oid>) -> Result<(), Error> {
    let mut files = Vec::new();
    let mut fanouts = BTreeSet::new();
    for &oid in ids {
        let id = ObjectId::from(oid);
        let (fanout, name) = loose_names_bytes(&id)?;
        let fan = objects.sub(&fanout)?;
        files.push(verify_loose_object(&fan, &name, &id)?);
        fanouts.insert(fanout);
        if files.len() == BATCH_CHUNK_SIZE {
            sync_existing_batch(&files)?;
            files.clear();
        }
    }
    sync_existing_batch(&files)?;
    drop(files);
    let mut dirs = Vec::new();
    for fanout in fanouts {
        dirs.push((false, objects.sub(&fanout)?));
        if dirs.len() == BATCH_CHUNK_SIZE {
            sync_dirs_batch(&dirs, true)?;
            dirs.clear();
        }
    }
    sync_dirs_batch(&dirs, true)
}

/// Make every file durable before any of them is linked. One drive flush
/// covers a whole batch on Darwin. Elsewhere each file needs its own sync,
/// issued in parallel so the kernel can coalesce the flushes.
fn sync_file_batch(files: &[&File], parallel: bool) -> Result<(), Error> {
    let policy = crate::fsx::current_fsync_policy();
    if !policy.should_sync(FsyncComponent::LooseObject) {
        return Ok(());
    }
    if policy.method == crate::fsx::FsyncMethod::Batch {
        return crate::fsx::sync_files(files.iter().copied(), FsyncComponent::LooseObject);
    }
    sync_batch(files, parallel, |file| {
        crate::fsx::write_through(file, FsyncComponent::LooseObject)
    })
}

fn sync_dirs_batch(dirs: &[(bool, Anchor)], parallel: bool) -> Result<(), Error> {
    if !crate::fsx::current_fsync_policy().should_sync(FsyncComponent::LooseObject) {
        return Ok(());
    }
    let sync_one = |(is_objects, dir): &(bool, Anchor)| -> Result<(), Error> {
        observe_io(
            if *is_objects {
                "obj-objects-sync"
            } else {
                "obj-fan-sync"
            },
            1,
        );
        dir.sync_component(FsyncComponent::LooseObject)
    };
    sync_batch(dirs, parallel, sync_one)
}

fn sync_batch<T: Sync>(
    items: &[T],
    parallel: bool,
    sync_one: impl Fn(&T) -> Result<(), Error> + Sync,
) -> Result<(), Error> {
    if !parallel || items.len() < 2 {
        for entry in items {
            sync_one(entry)?;
        }
        return Ok(());
    }
    let workers = items.len().min(BATCH_SYNC_WORKERS);
    let next = AtomicUsize::new(0);
    let fsync_policy = crate::fsx::current_fsync_policy();
    let fsync_scope = crate::fsx::current_fsync_scope();
    let run_worker = || -> Result<(), Error> {
        let _policy = crate::fsx::enter_fsync_policy(fsync_policy);
        let _scope = crate::fsx::enter_fsync_scope(fsync_scope.clone());
        loop {
            let index = next.fetch_add(1, Ordering::Relaxed);
            if index >= items.len() {
                return Ok(());
            }
            sync_one(&items[index])?;
        }
    };
    std::thread::scope(|scope| {
        let mut handles = Vec::with_capacity(workers - 1);
        for _ in 1..workers {
            if let Ok(handle) = std::thread::Builder::new().spawn_scoped(scope, run_worker) {
                handles.push(handle);
            }
        }
        let mut first_err = run_worker().err();
        for handle in handles {
            match handle.join() {
                Ok(Ok(())) => {}
                Ok(Err(error)) => {
                    if first_err.is_none() {
                        first_err = Some(error);
                    }
                }
                Err(_) => {
                    if first_err.is_none() {
                        first_err =
                            Some(Error::UnsupportedCapability("object sync worker panicked"));
                    }
                }
            }
        }
        match first_err {
            Some(error) => Err(error),
            None => Ok(()),
        }
    })
}

/// Materialize an object whose ID and bytes were verified in quarantine.
pub(crate) fn materialize_verified(
    common: &Anchor,
    objects: &Anchor,
    id: ObjectId,
    kind: ObjectKind,
    data: &[u8],
) -> Result<(), Error> {
    if existing_loose(objects, &id)? {
        return crate::fsx::settle();
    }
    install_loose(common, objects, id, kind, data, None).map(drop)
}

fn install_loose(
    common: &Anchor,
    objects: &Anchor,
    id: ObjectId,
    kind: ObjectKind,
    data: &[u8],
    sharing: Option<Sharing>,
) -> Result<ObjectId, Error> {
    let (fanout, name) = loose_names(&id)?;
    super::failpoint("object.before-fanout")?;
    let created = objects.mkdir(&fanout)?;
    let fan = objects.sub(&fanout)?;
    let sync_loose = crate::fsx::current_fsync_policy().should_sync(FsyncComponent::LooseObject);
    if created {
        #[cfg(unix)]
        if let Some(policy) = sharing {
            fan.adjust_directory_mode(|mode| policy.mode(mode, true))?;
        }
        if sync_loose {
            observe_io("obj-objects-sync", 1);
            objects.sync_component(FsyncComponent::LooseObject)?;
        }
    }
    let temporary = write_temporary(&fan, &id, kind, data, sharing)?;
    let published = publish(&fan, &temporary, &name, &id);
    // Remove only our own temporary file (absent after a rename). A
    // competitor's entry at the object name is never touched.
    let removed = match fan.unlink(&temporary) {
        Err(Error::Io(error)) if error.kind() != std::io::ErrorKind::NotFound => {
            Err(Error::Io(error))
        }
        _ => Ok(()),
    };
    published?;
    removed?;
    if sync_loose {
        observe_io("obj-fan-sync", 1);
        fan.sync_component(FsyncComponent::LooseObject)?;
    }
    same_entry(common, &fan, &id)?;
    Ok(id)
}

/// One lazy, anchored session per preflight or add worker. Loose-file
/// workers can borrow the database without opening more pack catalogs.
#[derive(Default)]
pub(super) struct WriteReader(Option<Box<ReadSession<Arc<ObjectDatabase>>>>);

impl WriteReader {
    /// Every caller publishes the ID through a `LockFile`, which flushes the
    /// drive once for all copies that already existed.
    pub(super) fn install(
        &mut self,
        common: &Anchor,
        hash: HashKind,
        kind: ObjectKind,
        data: &[u8],
    ) -> Result<ObjectId, Error> {
        install_shared(self, common, hash, kind, data, None)
    }

    pub(super) fn read(
        &mut self,
        common: &Anchor,
        id: ObjectId,
    ) -> Result<crate::store::odb::Object, Error> {
        self.read_with_origin(common, id).map(|(object, _)| object)
    }

    pub(super) fn read_with_origin(
        &mut self,
        common: &Anchor,
        id: ObjectId,
    ) -> Result<(crate::store::odb::Object, bool), Error> {
        Ok(self
            .session(common, id.kind())?
            .read_with_origin(id.oid())?)
    }

    pub(super) fn session(
        &mut self,
        common: &Anchor,
        hash: HashKind,
    ) -> Result<&mut ReadSession<Arc<ObjectDatabase>>, Error> {
        Ok(match &mut self.0 {
            Some(reader) => reader,
            slot => slot.insert(Box::new(ReadSession::for_writes(Arc::new(
                ObjectDatabase::open(common, hash)?,
            )))),
        })
    }

    pub(super) fn read_header(
        &mut self,
        common: &Anchor,
        id: ObjectId,
    ) -> Result<(ObjectKind, u64), Error> {
        let (kind, size) = self.session(common, id.kind())?.read_header(id.oid())?;
        Ok((kind.into(), size))
    }

    pub(super) fn present(&mut self, common: &Anchor, id: ObjectId) -> Result<bool, Error> {
        match self.read(common, id) {
            Ok(_) => Ok(true),
            Err(Error::MissingObject(missing)) if missing == id => Ok(false),
            Err(error) => Err(error),
        }
    }
}

impl Repository {
    /// Authenticate the entire plan before publishing any member of a batch.
    pub(super) fn install_prepared<'a>(
        &self,
        common: &Anchor,
        objects: impl IntoIterator<Item = (ObjectId, ObjectKind, &'a [u8])>,
    ) -> Result<(), Error> {
        let objects = objects.into_iter();
        let mut batch = Vec::with_capacity(objects.size_hint().0);
        for (id, kind, data) in objects {
            if hash_object(self.object_hash(), kind, data)? != id {
                return Err(super::refs::corrupt("prepared object hash mismatch"));
            }
            batch.push(BatchObject {
                id,
                kind,
                data: Payload::Bytes(data),
            });
        }
        if batch.is_empty() {
            return Ok(());
        }
        install_batch_shared(
            common,
            self.object_hash(),
            &batch,
            Sharing::configured(&self.inner)?,
        )
    }

    /// Anchor on the common Git directory (objects, shared refs, info/).
    pub(crate) fn common_anchor(&self) -> Result<Anchor, Error> {
        Anchor::open(self.inner.common_dir(), Root::CommonDir)
    }

    /// Anchor on the per-worktree Git directory (HEAD, index, worktree refs).
    pub(crate) fn git_dir_anchor(&self) -> Result<Anchor, Error> {
        Anchor::open(self.inner.git_dir(), Root::GitDir)
    }

    /// Anchor on the worktree root; bare repositories have none.
    pub(crate) fn worktree_anchor(&self) -> Result<Anchor, Error> {
        let root = self
            .inner
            .work_dir()
            .ok_or(Error::UnsupportedCapability("worktree required"))?;
        Anchor::open(root, Root::Worktree)
    }
}

fn object_header(kind: ObjectKind, size: usize) -> ObjectHeader {
    ObjectHeader {
        kind: kind.kernel(),
        size,
    }
}

pub(crate) fn hash_object(
    hash: HashKind,
    kind: ObjectKind,
    data: &[u8],
) -> Result<ObjectId, Error> {
    hash_chunks(hash, &[&object_header(kind, data.len()).encode()?, data])
}
/// `(xx, rest)` of a loose object's name.
fn loose_names(id: &ObjectId) -> Result<(Vec<u8>, Vec<u8>), Error> {
    let (fanout, name) = loose_names_bytes(id)?;
    Ok((fanout.to_vec(), name))
}

fn loose_names_bytes(id: &ObjectId) -> Result<([u8; 2], Vec<u8>), Error> {
    let hex = id.oid().to_hex()?;
    Ok(([hex[0], hex[1]], hex[2..].to_vec()))
}

pub(crate) fn loose_rel(id: &ObjectId) -> Result<Vec<u8>, Error> {
    let (fanout, name) = loose_names(id)?;
    Ok([fanout, b"/".to_vec(), name].concat())
}

/// If a loose copy of `id` exists below `objects`, verify and sync it and
/// return `true`. A symlinked or special entry (or fan-out) is refused.
pub(super) fn existing_loose(objects: &Anchor, id: &ObjectId) -> Result<bool, Error> {
    let rel = loose_rel(id)?;
    match objects.lstat(&rel)? {
        None => Ok(false),
        Some(meta) if matches!(meta.kind, Kind::File { .. }) => {
            // Another writer may have published it without syncing yet. The
            // publication that names this object flushes the drive when
            // `loose-object` syncing is enabled.
            let file = verify_loose_object(objects, &rel, id)?;
            if crate::fsx::current_fsync_policy().should_sync(FsyncComponent::LooseObject) {
                hand_over(&file)?;
                observe_io("obj-fan-sync", 1);
                objects
                    .sub(&loose_names(id)?.0)?
                    .sync_component(FsyncComponent::LooseObject)?;
            }
            Ok(true)
        }
        Some(_) => Err(Error::UnsupportedCapability(
            "symlink or special loose object file",
        )),
    }
}

/// After publication, the object name reached by a fresh no-follow walk from
/// the common directory must be the entry under the held fan-out descriptor.
/// Otherwise `objects/` or `objects/xx` was replaced during the write and
/// the object may not be where readers look; refuse rather than report it.
fn same_entry(common: &Anchor, fan: &Anchor, id: &ObjectId) -> Result<(), Error> {
    let (_, name) = loose_names(id)?;
    let held = fan.lstat(&name)?.map(|meta| meta.id);
    let walked = [b"objects/".to_vec(), loose_rel(id)?].concat();
    let fresh = common.lstat(&walked).ok().flatten().map(|meta| meta.id);
    if held.is_some() && held == fresh {
        Ok(())
    } else {
        Err(Error::UnsupportedCapability(
            "object directory was replaced while the object was written",
        ))
    }
}

/// [`sync_read_only`] without the drive flush, for callers that publish
/// through a `LockFile` or call [`crate::fsx::settle`] themselves.
fn hand_over(file: &File) -> Result<(), Error> {
    if !crate::fsx::current_fsync_policy().should_sync(FsyncComponent::LooseObject) {
        return Ok(());
    }
    observe_io("obj-file-sync", 1);
    #[cfg(unix)]
    crate::fsx::write_through(file, FsyncComponent::LooseObject)?;
    #[cfg(not(unix))]
    let _ = file;
    Ok(())
}

/// Flush a file another writer created, through our read-only handle. On
/// Windows `FlushFileBuffers` needs a writable handle (loose objects are
/// read-only), so, as before this change, durability there relies on the
/// writer that created it.
pub(crate) fn sync_read_only(file: &File) -> Result<(), Error> {
    if !crate::fsx::current_fsync_policy().should_sync(FsyncComponent::LooseObject) {
        return Ok(());
    }
    observe_io("obj-file-sync", 1);
    #[cfg(unix)]
    crate::fsx::sync_file(file, FsyncComponent::LooseObject)?;
    #[cfg(not(unix))]
    let _ = file;
    Ok(())
}

/// Open the loose copy of `id` below `objects`, or `None` if there is none
/// (it may be packed). The entry must be a regular file, both on the no-follow
/// `lstat` and on the opened (non-blocking) handle.
pub(crate) fn check_loose_path(objects: &Anchor, id: &ObjectId) -> Result<Option<Vec<u8>>, Error> {
    let rel = loose_rel(id)?;
    match objects.lstat(&rel)? {
        None => Ok(None),
        Some(meta) if matches!(meta.kind, Kind::File { .. }) => Ok(Some(rel)),
        Some(_) => Err(Error::UnsupportedCapability(
            "symlink or special loose object file",
        )),
    }
}

fn open_loose(objects: &Anchor, rel: &[u8]) -> Result<Option<File>, Error> {
    let special = || Error::UnsupportedCapability("symlink or special loose object file");
    super::failpoint("object.before-read")?;
    match objects.open_read(rel) {
        Ok((file, _)) => Ok(Some(file)),
        Err(Error::UnsupportedCapability(_)) => Err(special()),
        // Swapped meanwhile: removed (for example packed by gc) is looked up
        // as packed; a symlink (ELOOP) or other non-file is refused.
        Err(error) => match objects.lstat(rel)? {
            None => Ok(None),
            Some(meta) if !matches!(meta.kind, Kind::File { .. }) => Err(special()),
            Some(_) => Err(error),
        },
    }
}

fn corrupt_loose() -> Error {
    store_corrupt("a loose object file is not a valid object")
}

struct LooseReader {
    reader: BufReader<File>,
    inflate: Inflate,
    finished: bool,
}

impl LooseReader {
    fn new(file: File) -> Self {
        Self {
            reader: BufReader::new(file),
            inflate: Inflate::new(true, 15),
            finished: false,
        }
    }

    fn read(&mut self, output: &mut [u8]) -> Result<usize, Error> {
        while !self.finished {
            let input = self.reader.fill_buf()?;
            let before_in = self.inflate.total_in();
            let before_out = self.inflate.total_out();
            let status = self
                .inflate
                .decompress(input, output, InflateFlush::NoFlush)
                .map_err(crate::store::Error::Inflate)?;
            let consumed = (self.inflate.total_in() - before_in) as usize;
            let written = (self.inflate.total_out() - before_out) as usize;
            self.reader.consume(consumed);
            if status == Status::StreamEnd {
                self.finished = true;
                if !self.reader.fill_buf()?.is_empty() {
                    return Err(corrupt_loose());
                }
            } else if consumed == 0 && written == 0 {
                return Err(corrupt_loose());
            }
            if written != 0 {
                return Ok(written);
            }
        }
        Ok(0)
    }
}

/// Kind and size of the loose copy of `id`, from its header only.
pub(crate) fn loose_header(
    objects: &Anchor,
    id: &ObjectId,
) -> Result<Option<(ObjectKind, u64)>, Error> {
    let Some(rel) = check_loose_path(objects, id)? else {
        return Ok(None);
    };
    loose_header_at(objects, &rel)
}

/// Open a candidate returned by check_loose_path. Recheck the file type
/// on the anchored handle even if the path changed between stat and open.
pub(crate) fn loose_header_at(
    objects: &Anchor,
    rel: &[u8],
) -> Result<Option<(ObjectKind, u64)>, Error> {
    let Some(file) = open_loose(objects, rel)? else {
        return Ok(None);
    };
    let mut reader = LooseReader::new(file);
    let mut head = [0; 64];
    let mut len = 0;
    while len < head.len() {
        let read = reader.read(&mut head[len..])?;
        len += read;
        if read == 0 || head[..len].contains(&0) {
            break;
        }
    }
    let (header, _) = ObjectHeader::parse(&head[..len])?;
    Ok(Some((header.kind.into(), header.size as u64)))
}

pub(crate) fn read_inspection_loose(
    objects: &Anchor,
    id: &ObjectId,
) -> Result<Option<(ObjectKind, Vec<u8>)>, Error> {
    let Some(rel) = check_loose_path(objects, id)? else {
        return Ok(None);
    };
    let Some(file) = open_loose(objects, &rel)? else {
        return Ok(None);
    };
    let mut reader = LooseReader::new(file);
    let mut chunk = vec![0; 64 * 1024];
    let mut inflated = Vec::new();
    let mut expected = None;
    loop {
        let written = reader.read(&mut chunk)?;
        if written == 0 {
            break;
        }
        inflated.extend_from_slice(&chunk[..written]);
        if expected.is_none() && (inflated.contains(&0) || inflated.len() >= 64) {
            let (header, offset) = ObjectHeader::parse(&inflated)?;
            expected = header.size.checked_add(offset);
            if expected.is_none() {
                return Err(corrupt_loose());
            }
        }
        if expected.is_some_and(|size| inflated.len() > size) {
            return Err(corrupt_loose());
        }
    }
    let (header, payload) = oid::parse_loose(&inflated)?;
    let header_len = inflated.len() - payload.len();
    if hash_chunks(id.kind(), &[&inflated])? != *id {
        return Err(corrupt_loose());
    }
    inflated.drain(..header_len);
    Ok(Some((header.kind.into(), inflated)))
}

/// Check object directory capabilities before a write workflow begins.
pub(crate) fn check_object_store(common: &Anchor) -> Result<(), Error> {
    let special = || Error::UnsupportedCapability("symlink or special pack or alternates file");
    match common.lstat(b"objects/pack")? {
        None => {}
        Some(meta) if meta.kind == Kind::Dir => {
            for (name, kind) in common.read_dir_types(b"objects/pack")? {
                let packed = [&b".idx"[..], b".pack", b".rev", b".mtimes"]
                    .iter()
                    .any(|suffix| name.ends_with(suffix))
                    || name.starts_with(b"multi-pack-index");
                if packed && !matches!(kind, Kind::File { .. }) {
                    return Err(special());
                }
            }
        }
        Some(_) => return Err(special()),
    }
    match common.lstat(b"objects/info/alternates")? {
        None => Ok(()),
        // Alternates are read-only object sources. Validate the whole
        // reachable chain before the first write so a malformed or special
        // nested file refuses the workflow instead of failing mid-way.
        Some(meta) if matches!(meta.kind, Kind::File { .. }) => {
            crate::store::alternates::load(&common.sub(b"objects")?)
                .map(drop)
                .map_err(|error| match error {
                    crate::store::Error::Unsupported(_) => special(),
                    error => error.into(),
                })
        }
        Some(_) => Err(special()),
    }
}

/// Unique-per-process temporary names; `create_new` guarantees exclusivity.
pub(crate) fn unique_suffix() -> String {
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.subsec_nanos())
        .unwrap_or(0);
    format!(
        "{}-{}-{:x}",
        std::process::id(),
        COUNTER.fetch_add(1, Ordering::Relaxed),
        nanos
    )
}

/// Write the compressed object to a fresh temporary file in `fan`, synced
/// and read-only; returns its name. The file is removed on any failure.
fn write_temporary(
    fan: &Anchor,
    id: &ObjectId,
    kind: ObjectKind,
    data: &[u8],
    sharing: Option<Sharing>,
) -> Result<Vec<u8>, Error> {
    let mut deflate = Deflate::new(1, true, 15);
    let mut output = vec![0; 64 * 1024];
    let (name, file) = write_temporary_unsynced(
        fan,
        id,
        kind,
        Payload::Bytes(data),
        sharing,
        &mut deflate,
        &mut output,
    )?;
    if crate::fsx::current_fsync_policy().should_sync(FsyncComponent::LooseObject) {
        observe_io("obj-file-sync", 1);
        if let Err(error) = crate::fsx::sync_file(&file, FsyncComponent::LooseObject) {
            let _ = fan.unlink(&name);
            return Err(error);
        }
    }
    Ok(name)
}

/// Create and write a read-only temporary object file using caller-owned
/// compression state; the caller must sync the returned `File` before publish.
fn write_temporary_unsynced(
    fan: &Anchor,
    id: &ObjectId,
    kind: ObjectKind,
    data: Payload<'_>,
    sharing: Option<Sharing>,
    deflate: &mut Deflate,
    output: &mut [u8],
) -> Result<(Vec<u8>, File), Error> {
    observe_io("obj-write-temp", 1);
    let mut attempts = 0;
    let (name, mut file) = loop {
        let name = format!("tmp_obj_{}", unique_suffix()).into_bytes();
        #[cfg(unix)]
        let initial = sharing.map_or(0o644, |policy| policy.mode(0o644, false) & 0o644);
        #[cfg(not(unix))]
        let initial = 0o644;
        match fan.create_new(&name, initial) {
            Ok(file) => break (name, file),
            Err(Error::AlreadyExists(_)) if attempts < 8 => attempts += 1,
            Err(error) => return Err(error),
        }
    };
    let result = (|| -> Result<(), Error> {
        deflate.reset();
        match data {
            Payload::Bytes(data) => {
                let header = object_header(kind, data.len()).encode()?;
                compress_with(&mut file, &header, data, deflate, output)?;
            }
            Payload::Stream { size, source } => {
                let header = object_header(kind, size).encode()?;
                compress_stream(&mut file, &header, source, size, id, deflate, output)?;
            }
        }
        set_read_only(&file, sharing)?;
        Ok(())
    })();
    if let Err(error) = result {
        drop(file);
        let _ = fan.unlink(&name);
        return Err(error);
    }
    Ok((name, file))
}

pub(crate) fn compress_object(
    file: &mut impl Write,
    header: &[u8],
    data: &[u8],
) -> Result<(), Error> {
    compress_at(file, header, data, 1)
}

pub(crate) fn compress_at(
    file: &mut impl Write,
    header: &[u8],
    data: &[u8],
    level: u8,
) -> Result<(), Error> {
    let mut deflate = Deflate::new(level.into(), true, 15);
    let mut output = vec![0; 64 * 1024];
    compress_with(file, header, data, &mut deflate, &mut output)
}

pub(crate) fn compress_with(
    file: &mut impl Write,
    header: &[u8],
    data: &[u8],
    deflate: &mut Deflate,
    output: &mut [u8],
) -> Result<(), Error> {
    compress_part(file, header, DeflateFlush::NoFlush, deflate, output)?;
    compress_part(file, data, DeflateFlush::Finish, deflate, output)
}

fn compress_part(
    file: &mut impl Write,
    mut input: &[u8],
    flush: DeflateFlush,
    deflate: &mut Deflate,
    output: &mut [u8],
) -> Result<(), Error> {
    loop {
        let before_in = deflate.total_in();
        let before_out = deflate.total_out();
        let status = deflate
            .compress(input, output, flush)
            .map_err(|error| store_corrupt(error.as_str()))?;
        let read = (deflate.total_in() - before_in) as usize;
        let written = (deflate.total_out() - before_out) as usize;
        file.write_all(&output[..written])?;
        input = &input[read..];
        if status == Status::StreamEnd || (input.is_empty() && flush == DeflateFlush::NoFlush) {
            return Ok(());
        }
        if read == 0 && written == 0 {
            return Err(store_corrupt("incomplete zlib object write"));
        }
    }
}

/// Compress exactly `size` bytes of `source` and require that they hash to
/// `id`, so content that changed since it was identified is never installed.
fn compress_stream(
    file: &mut impl Write,
    header: &[u8],
    source: &dyn BlobSource,
    size: usize,
    id: &ObjectId,
    deflate: &mut Deflate,
    output: &mut [u8],
) -> Result<(), Error> {
    let mut reader = source.open()?;
    let mut digest = crate::store::loose::Checksum::new(id.kind());
    digest.update(header);
    compress_part(file, header, DeflateFlush::NoFlush, deflate, output)?;
    let mut input = vec![0; 64 * 1024];
    let mut left = size;
    while left != 0 {
        let count = match reader.read(&mut input[..left.min(64 * 1024)]) {
            Ok(0) => return Err(source.changed()),
            Ok(count) => count,
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(error) => return Err(error.into()),
        };
        left -= count;
        digest.update(&input[..count]);
        compress_part(
            file,
            &input[..count],
            DeflateFlush::NoFlush,
            deflate,
            output,
        )?;
    }
    if reader.read(&mut input[..1])? != 0 || digest.finish()? != id.oid() {
        return Err(source.changed());
    }
    compress_part(file, &[], DeflateFlush::Finish, deflate, output)
}

#[cfg(unix)]
fn set_read_only(file: &File, sharing: Option<Sharing>) -> Result<(), Error> {
    use std::os::unix::fs::PermissionsExt;
    if let Some(policy) = sharing {
        return policy.adjust_file(file, true);
    }
    let read = file.metadata()?.permissions().mode() & 0o444;
    file.set_permissions(std::fs::Permissions::from_mode(read))?;
    Ok(())
}

#[cfg(not(unix))]
fn set_read_only(file: &File, _sharing: Option<Sharing>) -> Result<(), Error> {
    let mut permissions = file.metadata()?.permissions();
    permissions.set_readonly(true);
    file.set_permissions(permissions)?;
    Ok(())
}

/// Publish without ever replacing an existing object. Like C Git, prefer a
/// hard link (fails if the name exists). Where links fail, use an atomic
/// no-replace rename; where that is unsupported too, refuse. An entry that
/// already holds the name is accepted only if it inflates to this object.
fn publish(fan: &Anchor, temporary: &[u8], name: &[u8], id: &ObjectId) -> Result<(), Error> {
    super::failpoint("object.before-publish")?;
    let existing = || -> Result<(), Error> { sync_read_only(&verify_loose_object(fan, name, id)?) };
    match fan.hard_link(temporary, name) {
        Ok(()) => Ok(()),
        Err(Error::AlreadyExists(_)) => existing(),
        Err(_) => match fan.rename_noreplace(temporary, name) {
            Ok(()) => Ok(()),
            Err(Error::AlreadyExists(_)) => existing(),
            Err(Error::UnsupportedCapability(_)) => Err(Error::UnsupportedCapability(
                "publishing loose objects needs hard links or an atomic no-replace rename",
            )),
            Err(error) => Err(error),
        },
    }
}

/// Verify that the loose object file `rel` below `anchor` is a regular file
/// whose zlib stream inflates to a well-formed object hashing to `id`,
/// without following a symlink, blocking on a FIFO or buffering the inflated
/// content. Returns the verified handle (for syncing).
pub(super) fn verify_loose_object(
    anchor: &Anchor,
    rel: &[u8],
    id: &ObjectId,
) -> Result<File, Error> {
    use sha2::{Digest, Sha256};

    let (file, _) = anchor.open_read(rel)?;
    let mut reader = LooseReader::new(file);
    let mut sha1 = (id.kind() == HashKind::Sha1).then(sha1dc::Hasher::new);
    let mut sha256 = (id.kind() == HashKind::Sha256).then(Sha256::new);
    let mut chunk = vec![0; 64 * 1024];
    let mut prefix = Vec::new();
    let mut total = 0usize;
    let mut expected = None;
    loop {
        let written = reader.read(&mut chunk)?;
        if written == 0 {
            break;
        }
        total = total.checked_add(written).ok_or_else(corrupt_loose)?;
        let bytes = &chunk[..written];
        if expected.is_none() {
            prefix.extend_from_slice(&bytes[..bytes.len().min(64 - prefix.len())]);
            if prefix.contains(&0) || prefix.len() == 64 {
                let (header, offset) = ObjectHeader::parse(&prefix)?;
                expected = Some(header.size.checked_add(offset).ok_or_else(corrupt_loose)?);
            }
        }
        if expected.is_some_and(|size| total > size) {
            return Err(corrupt_loose());
        }
        if let Some(sha1) = &mut sha1 {
            sha1.update(bytes);
        }
        if let Some(sha256) = &mut sha256 {
            sha256.update(bytes);
        }
    }
    let actual = match (sha1, sha256) {
        (Some(hash), _) => ObjectId::Sha1(
            *hash
                .finalize()
                .map_err(|_| crate::store::Error::Collision)?
                .as_bytes(),
        ),
        (_, Some(hash)) => ObjectId::Sha256(hash.finalize().into()),
        _ => return Err(corrupt_loose()),
    };
    if expected != Some(total) || actual != *id {
        return Err(corrupt_loose());
    }
    Ok(reader.reader.into_inner())
}
