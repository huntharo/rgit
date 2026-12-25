use std::{
    collections::{BTreeMap, BTreeSet},
    fs::File,
    io::{self, Read, Write},
};

use rgit_kernel::{
    oid::{HashKind, ObjectKind, Oid},
    tree::TreeMode,
};

use crate::{
    ObjectId, Repository,
    fsx::{Anchor, FileId},
    graph::commit_parents,
    inspection::decode_tree,
    store::{
        odb::{Object, ObjectDatabase, ReadSession},
        pack::transfer::{IndexedPack, index_pack},
    },
    write::{LockFile, failpoint, init::remove_tree, object::unique_suffix},
};

use super::{
    Cancellation, Error, RemoteRef, local::scoped_links, promisor::Filter, shallow::Boundaries,
    wire,
};

pub(crate) struct PrivateDir<'a> {
    parent: &'a Anchor,
    name: Vec<u8>,
    id: FileId,
}

impl<'a> PrivateDir<'a> {
    pub(crate) fn new(parent: &'a Anchor, prefix: &str) -> Result<Self, Error> {
        let name = format!("{prefix}{}", unique_suffix()).into_bytes();
        if !parent.mkdir(&name)? {
            return Err(Error::Protocol(
                "private transport directory already exists",
            ));
        }
        let id = parent.sub(&name)?.id()?;
        Ok(Self { parent, name, id })
    }

    fn confirm(&self) -> Result<(), crate::Error> {
        if self
            .parent
            .lstat(&self.name)?
            .is_some_and(|meta| meta.id == self.id)
        {
            Ok(())
        } else {
            Err(crate::Error::UnsupportedCapability(
                "transport staging directory was replaced",
            ))
        }
    }

    pub(crate) fn anchor(&self) -> Result<Anchor, Error> {
        self.confirm()?;
        Ok(self.parent.sub(&self.name)?)
    }

    pub(super) fn path(&self) -> Result<std::path::PathBuf, Error> {
        self.confirm()?;
        Ok(self.parent.sub(&self.name)?.display_path().to_owned())
    }

    pub(crate) fn publish(self, name: &[u8]) -> Result<(), Error> {
        self.confirm()?;
        self.parent.rename_noreplace(&self.name, name)?;
        self.parent
            .sync_component(crate::fsx::FsyncComponent::Pack)?;
        Ok(())
    }

    fn entry(&self, name: &[u8]) -> Vec<u8> {
        [&self.name[..], b"/", name].concat()
    }
}

impl Drop for PrivateDir<'_> {
    fn drop(&mut self) {
        if self.confirm().is_ok() {
            let _ = remove_tree(self.parent, &self.name);
        }
    }
}

pub(crate) struct Quarantine<'a> {
    directory: PrivateDir<'a>,
}

impl<'a> Quarantine<'a> {
    pub(crate) fn new(objects: &'a Anchor) -> Result<Self, Error> {
        Ok(Self {
            directory: PrivateDir::new(objects, ".rgit-quarantine-")?,
        })
    }

    pub(crate) fn anchor(&self) -> Result<Anchor, Error> {
        self.directory.anchor()
    }

    pub(crate) fn create_pack(&self) -> Result<File, Error> {
        self.directory.confirm()?;
        Ok(self
            .directory
            .parent
            .create_new(&self.directory.entry(b"pack"), 0o600)?)
    }

    pub(crate) fn open_pack(&self) -> Result<File, Error> {
        self.directory.confirm()?;
        Ok(self
            .directory
            .parent
            .open_read(&self.directory.entry(b"pack"))?
            .0)
    }

    pub(super) fn validate<'r>(
        &self,
        hash: HashKind,
        validation: Validation<'_, 'r>,
        cancel: &Cancellation,
    ) -> Result<(Oid, Vec<&'r RemoteRef>), Error> {
        let dir = self.anchor()?;
        let bases = validation
            .destination
            .filter(|_| validation.follow_seed_tags)
            .map(|db| (&dir, db));
        let pack = crate::store::pack::index_received(self.open_pack()?, hash, bases, || {
            if cancel.is_cancelled() {
                Err(io::Error::other("Git transport cancelled"))
            } else {
                Ok(())
            }
        })?;
        self.validate_indexed(hash, pack.index, validation, cancel, false)?
            .ok_or(Error::Protocol("received pack was not staged"))
    }

    pub(super) fn validate_indexed<'r>(
        &self,
        hash: HashKind,
        index: Vec<u8>,
        validation: Validation<'_, 'r>,
        cancel: &Cancellation,
        only_wants: bool,
    ) -> Result<Option<(Oid, Vec<&'r RemoteRef>)>, Error> {
        let anchor = self.directory.anchor()?;
        let mut followed = Vec::new();
        let boundaries = validation.boundaries;
        let (pack, graph) = validate_with_links(
            hash,
            &validation,
            &mut followed,
            cancel,
            |visit| {
                let graph = std::sync::Mutex::new(visit);
                ReadSession::<&ObjectDatabase>::inspect_indexed_pack(
                    &anchor,
                    hash,
                    index,
                    |oid, object| {
                        cancel.check()?;
                        // Parse links alongside inflation. Only graph insertion
                        // needs exclusive access. Serialize unusually large
                        // objects as before to bound concurrent edge buffers.
                        let lock = || {
                            graph
                                .lock()
                                .map_err(|_| Error::Protocol("pack visitor failed"))
                        };
                        if object.data.len() > 1024 * 1024 {
                            let mut visit = lock()?;
                            visit(
                                oid,
                                object.kind,
                                scoped_links(hash, oid, object, boundaries)?,
                            )
                        } else {
                            let links = scoped_links(hash, oid, object, boundaries)?;
                            lock()?(oid, object.kind, links)
                        }
                    },
                )
            },
            |pack, id| Ok(pack.read(id)?),
        )?;
        // In a finite acyclic graph every node descends from a source.
        // A copied pack is exactly the requested closure iff each source
        // is wanted and no omitted object is needed.
        if only_wants {
            for node in &graph.rows {
                cancel.check()?;
                if !node.referenced && !validation.wants.contains(&node.id) {
                    return Ok(None);
                }
                if !node.present {
                    return Err(crate::Error::MissingObject(node.id.into()).into());
                }
            }
        }
        let (hash, index) = pack.into_index()?;
        self.stage_index(&index)?;
        failpoint("transport.pack-validated")?;
        Ok(Some((hash, followed)))
    }

    pub(super) fn verify<'r>(
        &self,
        hash: HashKind,
        validation: Validation<'_, 'r>,
        cancel: &Cancellation,
    ) -> Result<(IndexedPack, Vec<&'r RemoteRef>), Error> {
        self.directory.confirm()?;
        let (file, _) = self
            .directory
            .parent
            .open_read(&self.directory.entry(b"pack"))?;
        let pack = index_pack(file, hash, || {
            if cancel.is_cancelled() {
                Err(io::Error::other("Git transport cancelled"))
            } else {
                Ok(())
            }
        })?;
        let mut followed = Vec::new();
        validate_objects(hash, &validation, &pack.objects, &mut followed, cancel)?;
        Ok((pack, followed))
    }

    pub(crate) fn stage_index(&self, index: &[u8]) -> Result<(), Error> {
        self.directory.confirm()?;
        let mut file = self
            .directory
            .parent
            .create_new(&self.directory.entry(b"index"), 0o600)?;
        file.write_all(index)?;
        crate::fsx::sync_file(&file, crate::fsx::FsyncComponent::Pack)?;
        Ok(())
    }

    pub(super) fn prepare_hook_objects(&self, hash: Oid) -> Result<std::path::PathBuf, Error> {
        let anchor = self.directory.anchor()?;
        anchor.mkdir(b"objects")?;
        anchor.sub(b"objects")?.mkdir(b"pack")?;
        for (source, extension) in [(b"pack".as_slice(), "pack"), (b"index", "idx")] {
            let target = format!("objects/pack/pack-{}.{extension}", ObjectId::from(hash));
            anchor.hard_link(source, target.as_bytes())?;
        }
        Ok(self.directory.path()?.join("objects"))
    }

    pub(crate) fn install(&self, hash: Oid) -> Result<(), Error> {
        self.install_with(hash, false, || Ok(()))
    }

    pub(crate) fn install_with(
        &self,
        hash: Oid,
        promisor: bool,
        before_index: impl FnOnce() -> Result<(), Error>,
    ) -> Result<(), Error> {
        self.directory.confirm()?;
        let root = self.directory.parent;
        let pack_name = format!("pack/pack-{}.pack", ObjectId::from(hash)).into_bytes();
        let index_name = format!("pack/pack-{}.idx", ObjectId::from(hash)).into_bytes();
        let pack = self.directory.entry(b"pack");
        let index = self.directory.entry(b"index");
        let mut lock =
            LockFile::acquire_at(root, &index_name, crate::fsx::FsyncComponent::PackMetadata)?;
        let mark = || -> Result<(), Error> {
            if !promisor {
                return Ok(());
            }
            let marker = format!("pack/pack-{}.promisor", ObjectId::from(hash)).into_bytes();
            if root.lstat(&marker)?.is_none() {
                LockFile::acquire_at(root, &marker, crate::fsx::FsyncComponent::PackMetadata)?
                    .commit_new()?;
            } else {
                root.open_read(&marker)?;
            }
            failpoint("transport.promisor-before-pack")?;
            Ok(())
        };
        let pack_exists = root.lstat(&pack_name)?.is_some();
        if pack_exists {
            compare(root, &pack, &pack_name)?;
        }
        if root.lstat(&index_name)?.is_some() {
            if !pack_exists {
                return Err(Error::Protocol("existing pack index has no pack"));
            }
            compare(root, &index, &index_name)?;
            mark()?;
            return before_index();
        }
        let (mut staged_index, meta) = root.open_read(&index)?;
        if meta.len > crate::store::odb::PACK_INDEX_LIMIT as u64 {
            return Err(Error::Protocol("staged pack index exceeds size limit"));
        }
        let mut buffer = [0; 32 * 1024];
        let mut left = meta.len;
        while left != 0 {
            let count = left.min(buffer.len() as u64) as usize;
            staged_index.read_exact(&mut buffer[..count])?;
            lock.write_all(&buffer[..count])?;
            left -= count as u64;
        }
        if staged_index.read(&mut [0])? != 0 {
            return Err(Error::Protocol(
                "staged pack index grew during installation",
            ));
        }
        lock.sync_content()?;
        lock.confirm_ownership()?;
        let (_, staged) = root.open_read(&pack)?;
        mark()?;
        if !pack_exists {
            root.hard_link(&pack, &pack_name)?;
        }

        let result = (|| {
            root.sub(b"pack")?
                .sync_component(crate::fsx::FsyncComponent::Pack)?;
            failpoint("transport.pack-before-index")?;
            before_index()?;
            lock.publish_synced()?;
            Ok(())
        })();
        if result.is_err()
            && !pack_exists
            && root.lstat(&index_name).is_ok_and(|meta| meta.is_none())
            && root
                .lstat(&pack_name)
                .is_ok_and(|meta| meta.is_some_and(|meta| meta.id == staged.id))
        {
            let _ = root.unlink(&pack_name);
            let _ = root
                .sub(b"pack")
                .and_then(|dir| dir.sync_component(crate::fsx::FsyncComponent::Pack));
        }
        result
    }
}

fn compare(root: &Anchor, first: &[u8], second: &[u8]) -> Result<(), Error> {
    let (mut staged, new) = root.open_read(first)?;
    let (mut existing, old) = root.open_read(second)?;
    if new.len != old.len {
        return Err(Error::Protocol("conflicting existing pack or index"));
    }
    let mut a = [0; 32 * 1024];
    let mut b = [0; 32 * 1024];
    let mut left = new.len;
    while left != 0 {
        let count = left.min(a.len() as u64) as usize;
        staged.read_exact(&mut a[..count])?;
        existing.read_exact(&mut b[..count])?;
        if a[..count] != b[..count] {
            return Err(Error::Protocol("conflicting existing pack or index"));
        }
        left -= count as u64;
    }
    Ok(())
}

pub(crate) fn links(hash: HashKind, object: &Object) -> Result<Vec<(Oid, ObjectKind)>, Error> {
    let mut lines = object.data.split(|&byte| byte == b'\n');
    let edges = match object.kind {
        ObjectKind::Blob => Vec::new(),
        ObjectKind::Tree => decode_tree(&object.data, hash)?
            .into_iter()
            .filter_map(|entry| {
                let kind = match entry.mode {
                    TreeMode::Tree => ObjectKind::Tree,
                    TreeMode::Gitlink => return None,
                    TreeMode::File | TreeMode::Executable | TreeMode::Symlink => ObjectKind::Blob,
                };
                Some((entry.oid, kind))
            })
            .collect(),
        ObjectKind::Commit => {
            let tree = lines
                .next()
                .and_then(|line| line.strip_prefix(b"tree "))
                .ok_or(Error::Protocol("commit has no tree"))?;
            let mut edges = vec![(wire::id(hash, tree)?, ObjectKind::Tree)];
            let parents = commit_parents(&object.data, hash)?;
            edges.extend(parents.into_iter().map(|id| (id.oid(), ObjectKind::Commit)));
            edges
        }
        ObjectKind::Tag => {
            let id = lines
                .next()
                .and_then(|line| line.strip_prefix(b"object "))
                .ok_or(Error::Protocol("tag has no target"))?;
            let kind = match lines.next() {
                Some(b"type commit") => ObjectKind::Commit,
                Some(b"type tree") => ObjectKind::Tree,
                Some(b"type tag") => ObjectKind::Tag,
                Some(b"type blob") => ObjectKind::Blob,
                _ => return Err(Error::Protocol("tag has invalid target type")),
            };
            if lines
                .next()
                .and_then(|line| line.strip_prefix(b"tag "))
                .is_none_or(<[u8]>::is_empty)
            {
                return Err(Error::Protocol("tag has no name"));
            }
            vec![(wire::id(hash, id)?, kind)]
        }
    };
    Ok(edges)
}

pub(super) struct Validation<'a, 'r> {
    pub required: &'a [&'r RemoteRef],
    pub optional: &'a [&'r RemoteRef],
    pub boundaries: &'a Boundaries,
    pub previous: &'a Boundaries,
    pub destination: Option<&'a ObjectDatabase>,
    pub filter: Option<&'a Filter>,
    pub follow_seed_tags: bool,
    /// Commit tips the destination already published under refs this
    /// transfer keeps in place. Their closures were complete before the
    /// transfer. Read each tip, accept what its snapshot holds in place,
    /// and do not replay its prior history.
    pub common_tips: Option<&'a BTreeSet<Oid>>,
    pub wants: &'a BTreeSet<Oid>,
    /// Receives each validated commit's in-pack parent edges, which reflog
    /// classification uses before the pack becomes visible.
    pub ancestry: Option<&'a std::cell::RefCell<Ancestry>>,
}

/// Commit parent edges recorded from a validated pack.
pub(super) type Ancestry = BTreeMap<Oid, Vec<Oid>>;

pub(super) fn validate_objects<'r>(
    hash: HashKind,
    validation: &Validation<'_, 'r>,
    objects: &BTreeMap<Oid, Object>,
    followed: &mut Vec<&'r RemoteRef>,
    cancel: &Cancellation,
) -> Result<(), Error> {
    validate_with_links(
        hash,
        validation,
        followed,
        cancel,
        |visit| {
            for (&oid, object) in objects {
                cancel.check()?;
                visit(
                    oid,
                    object.kind,
                    scoped_links(hash, oid, object, validation.boundaries)?,
                )?;
            }
            Ok(())
        },
        |_, id| {
            objects
                .get(&id)
                .cloned()
                .ok_or_else(|| crate::Error::MissingObject(id.into()).into())
        },
    )
    .map(drop)
}

/// Deterministic work counts for the calling thread's pack validations.
/// Tests use them to show that an incremental transfer inspects objects
/// in proportion to its changes, not to the size of the snapshot.
#[doc(hidden)]
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct ValidationCounters {
    /// Objects accepted because a published snapshot holds them in place.
    pub published: usize,
    /// Trees compared with the published tree at the same path.
    pub aligned_trees: usize,
    /// Objects read from the destination and hash-checked, counting each
    /// read of a published tree and each repeated read.
    pub existing_reads: usize,
    /// Destination blobs among them, read or streamed.
    pub existing_blob_checks: usize,
    /// Rows in the connectivity table, the validation's dominant allocation.
    pub rows: usize,
}

std::thread_local! {
    static VALIDATION_COUNTERS: std::cell::Cell<ValidationCounters> =
        const { std::cell::Cell::new(ValidationCounters {
            published: 0,
            aligned_trees: 0,
            existing_reads: 0,
            existing_blob_checks: 0,
            rows: 0,
        }) };
}

#[doc(hidden)]
pub fn reset_validation_counters() {
    VALIDATION_COUNTERS.set(ValidationCounters::default());
}

#[doc(hidden)]
pub fn validation_counters() -> ValidationCounters {
    VALIDATION_COUNTERS.get()
}

fn bump(update: impl FnOnce(&mut ValidationCounters)) {
    let mut counters = VALIDATION_COUNTERS.get();
    update(&mut counters);
    VALIDATION_COUNTERS.set(counters);
}

type Edges = Vec<(Oid, ObjectKind)>;
// Only same-kind links can participate in a cycle (tag -> commit ->
// tree -> blob). Check every kind, but replay wide rows from the already
// verified source instead of retaining an unbounded adjacency list.
// Share a bounded flat edge array across rows. Leaves use no slots,
// leaving room for common directory fanouts without a second inflation.
const CACHE_CHILDREN: usize = 256;
const MAX_CACHED_EDGES: usize = 16 * 1024 * 1024;

#[derive(Default)]
pub(super) struct Connectivity {
    positions: std::collections::HashMap<ObjectId, u32>,
    rows: Vec<Node>,
    children: Vec<u32>,
    // Root tree rows of the commits inserted with their edges.
    roots: Vec<u32>,
}

struct Node {
    id: Oid,
    kind: Option<ObjectKind>,
    present: bool,
    required: bool,
    referenced: bool,
    received: bool,
    // Shared with a published snapshot. Present, with no recorded edges.
    published: bool,
    incoming: u64,
    tag_target: Option<u32>,
    children: Option<std::ops::Range<u32>>,
}

impl Connectivity {
    fn intern(&mut self, id: Oid, kind: Option<ObjectKind>) -> Result<u32, Error> {
        let slot = self.positions.entry(ObjectId::from(id));
        if let std::collections::hash_map::Entry::Occupied(ref occupied) = slot {
            let row = *occupied.get();
            let node = &mut self.rows[row as usize];
            if node.kind.is_some() && kind.is_some() && node.kind != kind {
                return Err(Error::Protocol(
                    "pack object points to a missing or mistyped object",
                ));
            }
            node.kind = node.kind.or(kind);
            return Ok(row);
        }
        if self.rows.len() >= crate::store::pack::MAX_PACK_OBJECTS {
            return Err(Error::Protocol("pack connectivity exceeds object limit"));
        }
        let row = self.rows.len() as u32;
        slot.or_insert(row);
        self.rows.push(Node {
            id,
            kind,
            present: false,
            required: false,
            referenced: false,
            received: false,
            published: false,
            incoming: 0,
            tag_target: None,
            children: Some(0..0),
        });
        Ok(row)
    }

    fn insert(&mut self, id: Oid, kind: ObjectKind, edges: Edges) -> Result<(), Error> {
        let row = self.intern(id, Some(kind))? as usize;
        if self.rows[row].present {
            // Every physical copy was already independently hash-verified.
            return Ok(());
        }
        let start = self.children.len();
        let mut cache = true;
        for (target, expected) in edges {
            let child = self.intern(target, Some(expected))?;
            self.rows[child as usize].referenced = true;
            if kind == ObjectKind::Tag {
                self.rows[row].tag_target = Some(child);
            }
            if kind == ObjectKind::Commit && expected == ObjectKind::Tree {
                self.roots.push(child);
            }
            if kind == expected {
                // At most MAX_PACK_OBJECTS objects of OBJECT_LIMIT bytes.
                self.rows[child as usize].incoming += 1;
                if cache {
                    if self.children.len() - start == CACHE_CHILDREN
                        || self.children.len() == MAX_CACHED_EDGES
                    {
                        self.children.truncate(start);
                        cache = false;
                    } else {
                        self.children.push(child);
                    }
                }
            }
        }
        self.rows[row].present = true;
        self.rows[row].children = cache.then_some(start as u32..self.children.len() as u32);
        Ok(())
    }

    /// Accept an object that a protected, already published snapshot holds
    /// under the same path. Its edges stay inside that snapshot.
    fn publish(&mut self, id: Oid, kind: ObjectKind) -> Result<(), Error> {
        let row = self.intern(id, Some(kind))? as usize;
        let node = &mut self.rows[row];
        if !node.present {
            node.present = true;
            node.published = true;
            bump(|counters| counters.published += 1);
        }
        Ok(())
    }

    fn get(&self, id: &Oid) -> Option<&Node> {
        let node = &self.rows[*self.positions.get(&ObjectId::from(*id))? as usize];
        node.present.then_some(node)
    }

    fn check_cycles(
        &mut self,
        cancel: &Cancellation,
        mut replay: impl FnMut(&Node) -> Result<Edges, Error>,
    ) -> Result<(), Error> {
        let mut ready: Vec<_> = self
            .rows
            .iter()
            .enumerate()
            .filter_map(|(i, node)| (node.incoming == 0).then_some(i))
            .collect();
        let mut visited = 0;
        while let Some(row) = ready.pop() {
            cancel.check()?;
            visited += 1;
            let node = &mut self.rows[row];
            let replayed;
            let children = match node.children.take() {
                Some(range) => &self.children[range.start as usize..range.end as usize],
                None => {
                    let mut ids = Vec::new();
                    for (target, kind) in replay(node)? {
                        if Some(kind) == node.kind {
                            ids.push(
                                *self
                                    .positions
                                    .get(&target.into())
                                    .ok_or(Error::Protocol("changed pack links"))?,
                            );
                        }
                    }
                    replayed = ids;
                    &replayed[..]
                }
            };
            for &child in children {
                let index = child as usize;
                let count = &mut self.rows[index].incoming;
                *count = count
                    .checked_sub(1)
                    .ok_or(Error::Protocol("changed pack links"))?;
                if *count == 0 {
                    ready.push(index);
                }
            }
        }
        if visited != self.rows.len() {
            return Err(Error::Protocol("cyclic pack connectivity"));
        }
        Ok(())
    }
}

pub(super) fn validate_with_links<'r, T>(
    hash: HashKind,
    validation: &Validation<'_, 'r>,
    followed: &mut Vec<&'r RemoteRef>,
    cancel: &Cancellation,
    read_pack: impl FnOnce(
        &mut (dyn FnMut(Oid, ObjectKind, Edges) -> Result<(), Error> + Send),
    ) -> Result<T, Error>,
    mut reload: impl FnMut(&mut T, Oid) -> Result<Object, Error>,
) -> Result<(T, Connectivity), Error> {
    let mut graph = Connectivity::default();
    let mut parents = validation.ancestry.map(|_| Ancestry::new());
    let mut result = read_pack(&mut |oid, kind, edges| {
        cancel.check()?;
        if kind == ObjectKind::Commit
            && let Some(parents) = &mut parents
        {
            parents.entry(oid).or_insert_with(|| {
                edges
                    .iter()
                    .filter_map(|&(id, k)| (k == ObjectKind::Commit).then_some(id))
                    .collect()
            });
        }
        graph.insert(oid, kind, edges)
    })?;
    for node in &mut graph.rows {
        node.received = node.present;
    }
    let graph = validate_graph(hash, validation, followed, cancel, Some(graph), |id| {
        reload(&mut result, id)
    })?;
    if let (Some(ancestry), Some(parents)) = (validation.ancestry, parents) {
        ancestry.borrow_mut().extend(parents);
    }
    Ok((result, graph))
}

/// Before transfer, a missing object means we still need to fetch. Keep
/// checking types, tag peels and common snapshots just as for a received pack.
pub(super) fn destination_complete(
    hash: HashKind,
    validation: &Validation<'_, '_>,
    cancel: &Cancellation,
) -> Result<bool, Error> {
    match validate_graph(hash, validation, &mut Vec::new(), cancel, None, |_| {
        Err(Error::Protocol("unexpected received object"))
    }) {
        Ok(_) => Ok(true),
        Err(Error::Store(e)) if matches!(*e, crate::store::Error::MissingObject(_)) => Ok(false),
        Err(e) => Err(e),
    }
}

/// Validation found a dependency in neither the pack nor the destination.
/// A sender that pruned its pack by receiver membership can then retry
/// with a selection based on the receiver's refs alone.
pub(super) fn missing_dependency(error: &Error) -> bool {
    match error {
        Error::Protocol(reason) => *reason == "pack object points to a missing or mistyped object",
        Error::Store(error) => matches!(**error, crate::store::Error::MissingObject(_)),
        Error::Repository(error) => matches!(**error, crate::Error::MissingObject(_)),
        _ => false,
    }
}

const VERIFY_FRONTIER: usize = 16 * 1024;

// Blob nodes have no children. Once a wide frontier is known, verify
// it while walking the remaining trees. Workers own IDs only: a later
// edge can still reject a conflicting type. Publish no presence bits
// until discovery and both verification passes have succeeded.
fn verify_existing_blobs(
    db: &ObjectDatabase,
    graph: &mut Connectivity,
    rows: &mut Vec<u32>,
    cancel: &Cancellation,
    finish: impl FnOnce(&mut Connectivity, &mut Vec<u32>) -> Result<(), Error>,
) -> Result<(), Error> {
    fn ids(graph: &Connectivity, rows: &[u32]) -> Vec<Oid> {
        rows.iter()
            .map(|&row| graph.rows[row as usize].id)
            .collect()
    }
    cancel.check()?;
    let mut verified = 0;
    if rows.len() >= VERIFY_FRONTIER {
        let batch = ids(graph, &rows[..VERIFY_FRONTIER]);
        std::thread::scope(|scope| -> Result<(), Error> {
            let worker = std::thread::Builder::new().spawn_scoped(scope, move || {
                verify_blob_ids(&mut ReadSession::new(db), batch, cancel)
            })?;
            finish(graph, rows)?;
            worker
                .join()
                .map_err(|_| Error::Protocol("blob verification worker panicked"))?
        })?;
        verified = VERIFY_FRONTIER;
    } else {
        finish(graph, rows)?;
    }
    // Bound both ID materialization and the non-interruptible sort.
    for batch in rows[verified..].chunks(64 * 1024) {
        cancel.check()?;
        verify_blob_ids(&mut ReadSession::new(db), ids(graph, batch), cancel)?;
    }
    cancel.check()?;
    for &row in rows.iter() {
        graph.rows[row as usize].present = true;
    }
    Ok(())
}

// Keep nearby records together but interleave four regions of the
// pack. Large related deltas often cluster, and starting all of those
// batches at once multiplies the number of live intermediate buffers.
fn blob_batches(ids: &[Oid]) -> Vec<&[Oid]> {
    const BATCH: usize = 48;
    let width = ids.len().div_ceil(4).max(1);
    let mut batches = Vec::new();
    for start in (0..width).step_by(BATCH) {
        for region in ids.chunks(width) {
            if start < region.len() {
                batches.push(&region[start..(start + BATCH).min(region.len())]);
            }
        }
    }
    batches
}

fn verify_blob_ids(
    hints: &mut ReadSession<&ObjectDatabase>,
    mut ids: Vec<Oid>,
    cancel: &Cancellation,
) -> Result<(), Error> {
    bump(|counters| counters.existing_blob_checks += ids.len());
    hints.long_walk = true;
    hints.order_by_pack(&mut ids, || cancel.check())?;
    let lanes = hints.reader_lanes(12);

    cancel.check()?;
    let ordered = blob_batches(&ids);
    let next = std::sync::atomic::AtomicUsize::new(0);
    std::thread::scope(|scope| -> Result<(), Error> {
        let mut workers = Vec::new();
        let next = &next;
        let ordered = &ordered;
        for _ in 0..lanes.min(ids.len().div_ceil(512)) {
            let mut reader = hints.connectivity_reader();
            workers.push(std::thread::Builder::new().spawn_scoped(
                scope,
                move || -> Result<(), Error> {
                    while let Some(&chunk) =
                        ordered.get(next.fetch_add(1, std::sync::atomic::Ordering::Relaxed))
                    {
                        for &oid in chunk {
                            cancel.check()?;
                            if reader.verify_packed_blob(oid)? {
                                continue;
                            }
                            match reader.read(oid) {
                                Ok(object) if object.kind == ObjectKind::Blob => {}
                                Err(crate::store::Error::MissingObject(missing))
                                    if missing == oid =>
                                {
                                    return Err(Error::Protocol(
                                        "pack object points to a missing or mistyped object",
                                    ));
                                }
                                Err(error) => return Err(error.into()),
                                Ok(_) => {
                                    return Err(Error::Protocol(
                                        "pack object points to a missing or mistyped object",
                                    ));
                                }
                            }
                        }
                    }
                    Ok(())
                },
            )?);
        }
        for worker in workers {
            worker
                .join()
                .map_err(|_| Error::Protocol("blob verification worker panicked"))??;
        }
        Ok(())
    })
}

// Read independent sibling trees together once the local walk has
// opened positional indexes. Consume the results in discovery order:
// errors, large trees and races still use the original reader.
#[cfg(unix)]
fn read_tree_batch(
    reader: &ReadSession<&ObjectDatabase>,
    nodes: &[Node],
    cancel: &Cancellation,
) -> Result<Vec<(Oid, Option<Object>)>, Error> {
    let mut jobs: Vec<_> = nodes
        .iter()
        .take(1024)
        .filter(|node| !node.present && node.kind == Some(ObjectKind::Tree))
        .take(128)
        .map(|node| (node.id, None))
        .collect();
    if jobs.len() < 32 {
        return Ok(Vec::new());
    }
    let lanes = reader.reader_lanes(4);
    if lanes < 2 {
        return Ok(Vec::new());
    }
    let batch = jobs.len().div_ceil(lanes);
    std::thread::scope(|scope| -> Result<(), Error> {
        let mut workers = Vec::new();
        for chunk in jobs.chunks_mut(batch) {
            let Some(mut fork) = reader.tree_reader() else {
                break;
            };
            workers.push(std::thread::Builder::new().spawn_scoped(
                scope,
                move || -> Result<(), Error> {
                    for (id, object) in chunk {
                        cancel.check()?;
                        *object = fork.read(*id).ok();
                    }
                    Ok(())
                },
            )?);
        }
        for worker in workers {
            worker
                .join()
                .map_err(|_| Error::Protocol("tree reader panicked"))??;
        }
        Ok(())
    })?;
    jobs.reverse();
    Ok(jobs)
}

// A destination walk shorter than this keeps the bounded index page
// caches. A longer one may load whole index tables and share them.
const LONG_WALK: usize = 1024;

struct Existing<'a> {
    db: &'a ObjectDatabase,
    reader: ReadSession<&'a ObjectDatabase>,
    reads: usize,
    promote: bool,
}

impl Existing<'_> {
    fn count(&mut self) {
        self.reads += 1;
        if self.promote && self.reads == LONG_WALK {
            self.reader = ReadSession::new(self.db);
            self.reader.long_walk = true;
        }
    }
}

// A snapshot can be compared with at most this many published tips.
const PUBLISHED_BASES: usize = 8;
// Decoded bytes of published trees kept while comparing snapshots.
const PUBLISHED_TREE_CACHE: usize = 4 * 1024 * 1024;

// Published trees kept between comparisons, bounded by decoded bytes.
struct PublishedTrees {
    trees: BTreeMap<Oid, std::rc::Rc<Object>>,
    bytes: usize,
    budget: usize,
}

impl PublishedTrees {
    fn new(budget: usize) -> Self {
        Self {
            trees: BTreeMap::new(),
            bytes: 0,
            budget,
        }
    }

    fn get(&self, id: &Oid) -> Option<std::rc::Rc<Object>> {
        self.trees.get(id).cloned()
    }

    // A tree larger than the whole budget serves the comparison that read
    // it and is not kept. Any other tree that does not fit starts over.
    fn keep(&mut self, id: Oid, tree: &std::rc::Rc<Object>) {
        let size = tree.data.len();
        if size > self.budget {
            return;
        }
        if self.bytes + size > self.budget {
            self.trees.clear();
            self.bytes = 0;
        }
        if self.trees.insert(id, tree.clone()).is_none() {
            self.bytes += size;
        }
    }
}

/// Accept what a new snapshot shares with a published one.
///
/// A protected common tip was complete when its ref was published, and the
/// transfer keeps that ref in place. An entry with the same name, kind and
/// ID as the tip's tree at the same path therefore names an object, and a
/// closure, the destination already published. Mark it present without
/// reading it. Every other object keeps its full check: new commits and
/// trees are read and hashed, and each blob has its ID recomputed.
///
/// Work is bounded by the changed paths. A missing or unreadable object
/// only ends the comparison, so the ordinary walk still reports it.
fn accept_published(
    hash: HashKind,
    validation: &Validation<'_, '_>,
    tips: &BTreeSet<Oid>,
    existing: &mut Existing<'_>,
    graph: &mut Connectivity,
    cancel: &Cancellation,
    reload: &mut impl FnMut(Oid) -> Result<Object, Error>,
) -> Result<(), Error> {
    // Resolve the commit ancestry down to the published tips first, so
    // every snapshot is compared before the tree walk reaches it.
    let mut bases = Vec::new();
    let mut cursor = 0;
    while cursor < graph.rows.len() {
        cancel.check()?;
        let node = &graph.rows[cursor];
        cursor += 1;
        if node.present || matches!(node.kind, Some(ObjectKind::Tree | ObjectKind::Blob)) {
            continue;
        }
        let oid = node.id;
        existing.count();
        let Ok(object) = existing.reader.read(oid) else {
            continue;
        };
        bump(|counters| counters.existing_reads += 1);
        let mut edges = scoped_links(hash, oid, &object, validation.boundaries)?;
        if object.kind == ObjectKind::Commit && tips.contains(&oid) {
            let tree = edges
                .iter()
                .find_map(|&(id, kind)| (kind == ObjectKind::Tree).then_some(id));
            edges.clear();
            graph.insert(oid, ObjectKind::Commit, edges)?;
            if let Some(tree) = tree {
                graph.publish(tree, ObjectKind::Tree)?;
                if bases.len() < PUBLISHED_BASES && !bases.contains(&tree) {
                    bases.push(tree);
                }
            }
        } else {
            graph.insert(oid, object.kind, edges)?;
        }
    }
    let roots = std::mem::take(&mut graph.roots);
    if bases.is_empty() {
        return Ok(());
    }
    let mut todo = Vec::new();
    for &root in &roots {
        let id = graph.rows[root as usize].id;
        todo.extend(bases.iter().map(|&base| (id, base)));
    }
    drop(roots);
    let mut compared = BTreeSet::new();
    let mut cache = PublishedTrees::new(PUBLISHED_TREE_CACHE);
    while let Some((new, base)) = todo.pop() {
        cancel.check()?;
        if new == base {
            graph.publish(new, ObjectKind::Tree)?;
            continue;
        }
        let Some(&row) = graph.positions.get(&ObjectId::from(new)) else {
            continue;
        };
        let node = &graph.rows[row as usize];
        let (received, present) = (node.received, node.present);
        if node.published || node.kind != Some(ObjectKind::Tree) || !compared.insert((new, base)) {
            continue;
        }
        let published = match cache.get(&base) {
            Some(tree) => tree,
            None => {
                existing.count();
                let Ok(tree) = existing.reader.read(base) else {
                    continue;
                };
                bump(|counters| counters.existing_reads += 1);
                if tree.kind != ObjectKind::Tree {
                    continue;
                }
                let tree = std::rc::Rc::new(tree);
                cache.keep(base, &tree);
                tree
            }
        };
        let object = if received {
            reload(new)?
        } else {
            existing.count();
            let Ok(object) = existing.reader.read(new) else {
                continue;
            };
            bump(|counters| counters.existing_reads += 1);
            object
        };
        if object.kind != ObjectKind::Tree {
            continue;
        }
        if !present {
            graph.insert(
                new,
                ObjectKind::Tree,
                scoped_links(hash, new, &object, validation.boundaries)?,
            )?;
        }
        bump(|counters| counters.aligned_trees += 1);
        let kind_of = |mode| match mode {
            TreeMode::Tree => Some(ObjectKind::Tree),
            TreeMode::Gitlink => None,
            TreeMode::File | TreeMode::Executable | TreeMode::Symlink => Some(ObjectKind::Blob),
        };
        let earlier: std::collections::HashMap<_, _> = decode_tree(&published.data, hash)?
            .into_iter()
            .filter_map(|entry| Some((entry.name, (entry.oid, kind_of(entry.mode)?))))
            .collect();
        for entry in decode_tree(&object.data, hash)? {
            let Some(kind) = kind_of(entry.mode) else {
                continue;
            };
            match earlier.get(entry.name) {
                Some(&(id, same)) if same == kind && id == entry.oid => {
                    graph.publish(id, kind)?;
                }
                Some(&(id, ObjectKind::Tree)) if kind == ObjectKind::Tree => {
                    todo.push((entry.oid, id));
                }
                _ => {}
            }
        }
    }
    Ok(())
}

fn validate_graph<'r>(
    hash: HashKind,
    validation: &Validation<'_, 'r>,
    followed: &mut Vec<&'r RemoteRef>,
    cancel: &Cancellation,
    pack: Option<Connectivity>,
    mut reload: impl FnMut(Oid) -> Result<Object, Error>,
) -> Result<Connectivity, Error> {
    // Even an empty received pack must satisfy the negotiated closure.
    let received_pack = pack.is_some();
    let mut graph = pack.unwrap_or_default();
    let mut existing = validation.destination.map(|db| Existing {
        db,
        reader: ReadSession::new(db),
        reads: 0,
        promote: received_pack && validation.common_tips.is_some(),
    });
    followed.extend(validation.optional.iter().copied().filter(|reference| {
        reference
            .id
            .is_some_and(|id| graph.get(&id.oid()).is_some())
    }));
    let received_tags = if validation.follow_seed_tags {
        followed
            .iter()
            .filter_map(|reference| reference.id.map(ObjectId::oid))
            .collect::<BTreeSet<_>>()
    } else {
        BTreeSet::new()
    };
    for &oid in validation
        .boundaries
        .symmetric_difference(validation.previous)
    {
        let row = graph.intern(oid, Some(ObjectKind::Commit))?;
        graph.rows[row as usize].required = true;
    }
    for oid in validation
        .required
        .iter()
        .filter_map(|r| r.id.map(ObjectId::oid))
        .chain(validation.wants.iter().copied())
    {
        let row = graph.intern(oid, None)?;
        graph.rows[row as usize].required = true;
    }
    if let (Some(tips), Some(existing)) = (validation.common_tips, &mut existing)
        && validation.filter.is_none()
    {
        accept_published(
            hash,
            validation,
            tips,
            existing,
            &mut graph,
            cancel,
            &mut reload,
        )?;
    }
    let mut leaves = Vec::new();
    // Reading a seed can append further rows, each visited exactly once.
    let mut cursor = 0;
    let mut discover = |graph: &mut Connectivity,
                        leaves: &mut Vec<u32>,
                        limit: usize|
     -> Result<(), Error> {
        let mut trees: Vec<(Oid, Option<Object>)> = Vec::new();
        #[cfg(unix)]
        let mut probe = 0;
        while cursor < graph.rows.len() && leaves.len() < limit {
            cancel.check()?;
            let node = &graph.rows[cursor];
            cursor += 1;
            if node.present {
                continue;
            }
            let oid = node.id;
            let optional = !node.required
                && node.kind.is_some_and(|kind| {
                    validation
                        .filter
                        .is_some_and(|filter| filter.may_omit(kind))
                });
            if let Some(existing) = &mut existing {
                existing.count();
                let reader = &mut existing.reader;
                if received_pack
                    && validation.common_tips.is_some()
                    && validation.filter.is_none()
                    && node.kind == Some(ObjectKind::Blob)
                    && graph.rows.len() >= 128
                {
                    leaves.push((cursor - 1) as u32);
                    continue;
                }
                if node.kind == Some(ObjectKind::Blob)
                    && validation.common_tips.is_some()
                    && reader.verify_packed_blob(oid)?
                {
                    bump(|counters| counters.existing_blob_checks += 1);
                    graph.insert(oid, ObjectKind::Blob, Vec::new())?;
                    continue;
                }
                #[cfg(unix)]
                if trees.is_empty()
                    && limit == VERIFY_FRONTIER
                    && cursor >= probe
                    && node.kind == Some(ObjectKind::Tree)
                    && received_pack
                    && validation.common_tips.is_some()
                    && validation.filter.is_none()
                    && graph.rows.len() >= cursor + 64
                {
                    trees = read_tree_batch(reader, &graph.rows[cursor - 1..], cancel)?;
                    probe = cursor + 64;
                }
                let prefetched = if trees.last().is_some_and(|(id, _)| *id == oid) {
                    trees.pop().and_then(|(_, object)| object)
                } else {
                    None
                };
                let object = match prefetched.map_or_else(|| reader.read(oid), Ok) {
                    Err(crate::store::Error::MissingObject(missing))
                        if missing == oid && optional =>
                    {
                        continue;
                    }
                    Err(crate::store::Error::MissingObject(missing))
                        if missing == oid && received_pack && validation.common_tips.is_some() =>
                    {
                        return Err(Error::Protocol(
                            "pack object points to a missing or mistyped object",
                        ));
                    }
                    result => result?,
                };
                bump(|counters| {
                    counters.existing_reads += 1;
                    counters.existing_blob_checks += usize::from(object.kind == ObjectKind::Blob);
                });
                let mut edges = scoped_links(hash, oid, &object, validation.boundaries)?;
                if object.kind == ObjectKind::Commit
                    && validation
                        .common_tips
                        .is_some_and(|tips| tips.contains(&oid))
                {
                    edges.retain(|(_, kind)| *kind != ObjectKind::Commit);
                }
                graph.insert(oid, object.kind, edges)?;
            } else if !optional {
                return Err(Error::Protocol(
                    "pack object points to a missing or mistyped object",
                ));
            }
        }
        Ok(())
    };
    discover(&mut graph, &mut leaves, VERIFY_FRONTIER)?;
    if leaves.len() >= VERIFY_FRONTIER {
        if let Some(db) = validation.destination {
            verify_existing_blobs(db, &mut graph, &mut leaves, cancel, |graph, leaves| {
                discover(graph, leaves, usize::MAX)
            })?;
        }
    } else if !leaves.is_empty()
        && let Some(reader) = existing.as_mut().map(|existing| &mut existing.reader)
    {
        // Discovery finished in one frontier. Reuse its promoted indexes
        // instead of building a second copy to schedule blob checks.
        let ids = leaves.iter().map(|&i| graph.rows[i as usize].id).collect();
        verify_blob_ids(reader, ids, cancel)?;
        cancel.check()?;
        for i in leaves {
            graph.rows[i as usize].present = true;
        }
    }
    for reference in validation.required.iter().chain(followed.iter()).copied() {
        let Some(id) = reference.id else {
            continue;
        };
        let mut oid = id.oid();
        let mut seen = BTreeSet::new();
        loop {
            let node = graph
                .get(&oid)
                .ok_or(crate::Error::MissingObject(oid.into()))?;
            if (reference.name == b"HEAD" || reference.name.starts_with(b"refs/heads/"))
                && node.kind != Some(ObjectKind::Commit)
            {
                return Err(Error::Protocol("branch reference does not name a commit"));
            }
            if node.kind != Some(ObjectKind::Tag) {
                if reference.peeled.is_some_and(|target| target.oid() != oid) {
                    return Err(Error::Protocol("advertised tag peel does not match pack"));
                }
                break;
            }
            if !seen.insert(oid) || seen.len() > 64 {
                return Err(Error::Protocol("tag peeling cycle or depth limit"));
            }
            let target = node
                .tag_target
                .map(|index| &graph.rows[index as usize])
                .ok_or(Error::Protocol("tag has no target"))?;
            oid = target.id;
            if !target.present {
                if reference.peeled.is_some_and(|target| target.oid() != oid) {
                    return Err(Error::Protocol("advertised tag peel does not match pack"));
                }
                break;
            }
        }
    }
    if validation.follow_seed_tags
        && let Some(reader) = existing.as_mut().map(|existing| &mut existing.reader)
    {
        for reference in validation.optional {
            cancel.check()?;
            let (Some(id), Some(peeled)) = (reference.id, reference.peeled) else {
                continue;
            };
            if received_tags.contains(&id.oid())
                || graph.get(&peeled.oid()).is_none()
                || !reader.contains_local(id.oid())?
            {
                continue;
            }
            if reader.read(id.oid())?.kind != ObjectKind::Tag
                || reader.peel(id.oid(), None)?.0 != peeled.oid()
            {
                return Err(Error::Protocol("advertised tag peel does not match seed"));
            }
            followed.push(reference);
        }
    }
    bump(|counters| counters.rows += graph.rows.len());
    graph.check_cycles(cancel, |node| {
        let object = if node.received {
            reload(node.id)?
        } else {
            existing
                .as_mut()
                .ok_or(Error::Protocol("missing seed reader"))?
                .reader
                .read(node.id)?
        };
        scoped_links(hash, node.id, &object, validation.boundaries)
    })?;
    Ok(graph)
}

pub(super) fn check_store(repo: &Repository) -> Result<(), Error> {
    Ok(crate::write::object::check_object_store(
        repo.inner.shared(),
    )?)
}

pub(super) fn preflight(repo: &Repository) -> Result<Anchor, Error> {
    let common = repo.inner.shared();
    check_store(repo)?;
    let objects = common.sub(b"objects")?;
    objects.sub(b"pack")?;
    Ok(objects)
}

#[cfg(test)]
mod boundary_policy_matrix_audit {
    use super::*;

    #[test]
    fn blob_batches_cover_every_row_once() {
        let ids: Vec<_> = (0..65536u32)
            .map(|i| {
                let mut bytes = [0; 20];
                bytes[..4].copy_from_slice(&i.to_be_bytes());
                Oid::Sha1(bytes)
            })
            .collect();
        for n in [
            0, 1, 3, 4, 47, 48, 49, 191, 192, 193, 511, 512, 513, 4095, 65536,
        ] {
            let batches = blob_batches(&ids[..n]);
            assert!(batches.iter().all(|batch| (1..=48).contains(&batch.len())));
            let mut actual: Vec<_> = batches.into_iter().flatten().copied().collect();
            actual.sort_unstable();
            assert_eq!(actual, &ids[..n]);
        }
    }

    #[test]
    fn deferred_blob_checks_are_all_or_nothing() -> Result<(), Error> {
        let temp = tempfile::tempdir()?;
        let repo = crate::write::init(temp.path(), &Default::default())?;
        let good = repo.write_blob(b"data")?.oid();
        let tree = repo.write_loose_object(crate::ObjectKind::Tree, b"")?.oid();
        let db = repo.inner.local_object_database()?;
        let cancel = Cancellation::default();
        for invalid in [tree, Oid::Sha1([1; 20])] {
            let mut graph = Connectivity::default();
            let first = graph.intern(good, Some(ObjectKind::Blob))?;
            let second = graph.intern(invalid, Some(ObjectKind::Blob))?;
            assert!(matches!(
                verify_existing_blobs(&db, &mut graph, &mut vec![first], &cancel, |_, rows| {
                    rows.push(second);
                    Ok(())
                }),
                Err(Error::Protocol(
                    "pack object points to a missing or mistyped object"
                ))
            ));
            let mut frontier = vec![first; VERIFY_FRONTIER];
            assert!(
                verify_existing_blobs(&db, &mut graph, &mut frontier, &cancel, |_, rows| {
                    rows.push(second);
                    Ok(())
                })
                .is_err()
            );
            assert!(graph.get(&good).is_none());
            verify_existing_blobs(&db, &mut graph, &mut vec![first], &cancel, |_, _| Ok(()))?;
            assert!(graph.get(&good).is_some());
        }
        Ok(())
    }

    #[test]
    fn missing_want_needs_transfer_but_rejects_an_empty_pack() -> Result<(), Error> {
        let temp = tempfile::tempdir()?;
        let repo = crate::write::init(temp.path(), &Default::default())?;
        let db = repo.inner.local_object_database()?;
        let cancel = Cancellation::default();
        let validation = Validation {
            required: &[],
            optional: &[],
            boundaries: &BTreeSet::new(),
            previous: &BTreeSet::new(),
            destination: Some(&db),
            filter: None,
            follow_seed_tags: false,
            common_tips: Some(&BTreeSet::from([Oid::Sha1([1; 20])])),
            wants: &BTreeSet::from([Oid::Sha1([2; 20])]),
            ancestry: None,
        };
        assert!(!destination_complete(
            repo.object_hash(),
            &validation,
            &cancel
        )?);
        assert!(matches!(
            validate_objects(
                repo.object_hash(),
                &validation,
                &BTreeMap::new(),
                &mut Vec::new(),
                &cancel,
            ),
            Err(Error::Protocol(
                "pack object points to a missing or mistyped object"
            ))
        ));
        Ok(())
    }

    #[test]
    fn wide_rows_replay_once_and_still_reject_cycles() -> Result<(), Error> {
        let id = |i| Oid::Sha1([i; 20]);
        let edges = vec![(id(2), ObjectKind::Tree); CACHE_CHILDREN + 1];
        for cycle in [false, true] {
            let mut graph = Connectivity::default();
            graph.insert(id(1), ObjectKind::Tree, edges.clone())?;
            graph.insert(
                id(2),
                ObjectKind::Tree,
                if cycle {
                    vec![(id(3), ObjectKind::Tree)]
                } else {
                    vec![]
                },
            )?;
            graph.insert(id(3), ObjectKind::Tree, vec![(id(2), ObjectKind::Tree)])?;
            let mut reads = 0;
            let result = graph.check_cycles(&Cancellation::default(), |node| {
                assert_eq!(node.id, id(1));
                reads += 1;
                Ok(edges.clone())
            });
            assert_eq!(reads, 1);
            if cycle {
                assert!(matches!(
                    result,
                    Err(Error::Protocol("cyclic pack connectivity"))
                ));
            } else {
                result?;
            }
        }
        Ok(())
    }

    #[test]
    fn connectivity_requires_typed_complete_acyclic_edges() -> Result<(), Error> {
        use ObjectKind::*;
        let kinds = [Blob, Tree, Commit, Tag];
        for hash in [HashKind::Sha1, HashKind::Sha256] {
            let id = |byte| match hash {
                HashKind::Sha1 => Oid::Sha1([byte; 20]),
                HashKind::Sha256 => Oid::Sha256([byte; 32]),
            };
            let (a, b) = (id(1), id(2));
            for expected in kinds {
                for actual in kinds {
                    for forward in [false, true] {
                        let mut graph = Connectivity::default();
                        let parent = (a, Tree, vec![(b, expected)]);
                        let child = (b, actual, vec![]);
                        let [first, last] = if forward {
                            [parent, child]
                        } else {
                            [child, parent]
                        };
                        graph.insert(first.0, first.1, first.2)?;
                        let result = graph.insert(last.0, last.1, last.2);
                        if actual == expected {
                            result?;
                        } else {
                            assert!(matches!(
                                result,
                                Err(Error::Protocol(
                                    "pack object points to a missing or mistyped object"
                                ))
                            ));
                        }
                    }
                }
            }
            for required in [false, true] {
                for filtered in [false, true] {
                    for cycle in [false, true] {
                        let wants = if required {
                            BTreeSet::from([b])
                        } else {
                            BTreeSet::new()
                        };
                        let validation = Validation {
                            required: &[],
                            optional: &[],
                            boundaries: &BTreeSet::new(),
                            previous: &BTreeSet::new(),
                            destination: None,
                            filter: filtered.then_some(&Filter::BlobNone),
                            follow_seed_tags: false,
                            common_tips: None,
                            wants: &wants,
                            ancestry: None,
                        };
                        let result = validate_with_links(
                            hash,
                            &validation,
                            &mut vec![],
                            &Cancellation::default(),
                            |visit| {
                                let kind = if cycle { Tree } else { Blob };
                                visit(a, Tree, vec![(b, kind), (b, kind)])?;
                                if cycle {
                                    visit(b, Tree, vec![(a, Tree)])?;
                                }
                                Ok(())
                            },
                            |_, _| unreachable!(),
                        );
                        if cycle {
                            assert!(matches!(
                                result,
                                Err(Error::Protocol("cyclic pack connectivity"))
                            ));
                        } else if required || !filtered {
                            assert!(matches!(
                                result,
                                Err(Error::Protocol(
                                    "pack object points to a missing or mistyped object"
                                ))
                            ));
                        } else {
                            assert!(result.is_ok());
                        }
                    }
                }
            }
        }
        Ok(())
    }

    // SplitMix64, as in the other seeded audits.
    struct Rng(u64);

    impl Rng {
        fn below(&mut self, bound: usize) -> usize {
            self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
            let mut value = self.0;
            value = (value ^ (value >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
            value = (value ^ (value >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
            ((value ^ (value >> 31)) % bound as u64) as usize
        }
    }

    // Root files and one level of directories. A value names a content.
    type Files = BTreeMap<String, usize>;
    #[derive(Clone, Default)]
    struct Snapshot {
        files: Files,
        dirs: BTreeMap<String, Files>,
    }

    /// Every object of the model, and the closure of each stored root.
    struct Model {
        all: crate::Repository,
        objects: BTreeMap<Oid, Object>,
    }

    impl Model {
        fn put(&mut self, kind: ObjectKind, data: Vec<u8>) -> Result<Oid, Error> {
            let id = self.all.write_loose_object(kind.into(), &data)?.oid();
            self.objects.insert(id, Object { kind, data });
            Ok(id)
        }

        fn tree(
            &mut self,
            files: &Files,
            dirs: &[(String, Oid)],
            closure: &mut BTreeSet<Oid>,
        ) -> Result<Oid, Error> {
            let mut entries = Vec::new();
            for (name, content) in files {
                let blob = self.put(ObjectKind::Blob, format!("content {content}\n").into())?;
                closure.insert(blob);
                entries.push((name.clone(), "100644", blob));
            }
            entries.extend(dirs.iter().map(|(name, id)| (name.clone(), "40000", *id)));
            // Equal-length names: byte order is Git's tree order.
            entries.sort();
            let mut data = Vec::new();
            for (name, mode, id) in entries {
                data.extend_from_slice(format!("{mode} {name}\0").as_bytes());
                data.extend_from_slice(id.as_bytes());
            }
            let tree = self.put(ObjectKind::Tree, data)?;
            closure.insert(tree);
            Ok(tree)
        }

        fn commit(
            &mut self,
            snapshot: &Snapshot,
            parent: Option<Oid>,
        ) -> Result<(Oid, BTreeSet<Oid>), Error> {
            let mut closure = BTreeSet::new();
            let mut dirs = Vec::new();
            for (name, files) in &snapshot.dirs {
                dirs.push((name.clone(), self.tree(files, &[], &mut closure)?));
            }
            let root = self.tree(&snapshot.files, &dirs, &mut closure)?;
            let mut data = format!("tree {}\n", ObjectId::from(root));
            if let Some(parent) = parent {
                data += &format!("parent {}\n", ObjectId::from(parent));
            }
            data += "author A <a@example.invalid> 0 +0000\n\
                     committer A <a@example.invalid> 0 +0000\n\nmodel\n";
            let commit = self.put(ObjectKind::Commit, data.into())?;
            closure.insert(commit);
            Ok((commit, closure))
        }
    }

    // An adversarial sender chooses, for every object the published tip
    // does not already hold, whether to send it, to rely on a copy the
    // destination happens to store, or to leave it out. The independent
    // oracle is the plain closure rule: accept exactly when every object
    // of the new commit is in the pack or the destination. Edits keep,
    // change, move, copy, add and delete entries, so new and published
    // objects meet at the same and at different paths.
    #[test]
    fn published_tree_cache_never_holds_more_than_its_budget() {
        let id = |byte| Oid::Sha1([byte; 20]);
        let tree = |size| {
            std::rc::Rc::new(Object {
                kind: ObjectKind::Tree,
                data: vec![0; size],
            })
        };
        let mut cache = PublishedTrees::new(100);
        cache.keep(id(1), &tree(60));
        cache.keep(id(2), &tree(40));
        assert_eq!((cache.trees.len(), cache.bytes), (2, 100));

        // A tree over the whole budget is not kept and evicts nothing.
        cache.keep(id(3), &tree(101));
        assert!(cache.get(&id(3)).is_none());
        assert_eq!((cache.trees.len(), cache.bytes), (2, 100));

        // One that does not fit beside the others starts over.
        cache.keep(id(4), &tree(1));
        assert!(cache.get(&id(1)).is_none() && cache.get(&id(2)).is_none());
        assert_eq!((cache.trees.len(), cache.bytes), (1, 1));
        cache.keep(id(4), &tree(1));
        assert_eq!((cache.trees.len(), cache.bytes), (1, 1));

        let mut state = 0x919_u64;
        for step in 0..4096_u32 {
            state = state
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1_442_695_040_888_963_407);
            // An ID always names the same bytes, so its size is fixed.
            let byte = ((state >> 33) % 251) as u8;
            cache.keep(id(byte), &tree(usize::from(byte) * 7 % 160));
            let held: usize = cache.trees.values().map(|tree| tree.data.len()).sum();
            assert_eq!(held, cache.bytes);
            assert!(held <= cache.budget, "step {step}: {held}");
        }
    }

    #[test]
    fn published_snapshot_acceptance_matches_a_full_closure_check() -> Result<(), Error> {
        let runs = std::env::var("RGIT_MBT_RUNS")
            .ok()
            .and_then(|runs| runs.parse().ok())
            .unwrap_or(32u64);
        let (mut accepted, mut refused) = (0, 0);
        for seed in 0..runs {
            let mut rng = Rng(0x919_1000 + seed);
            let temp = tempfile::tempdir()?;
            let options = crate::write::InitOptions::default();
            let mut model = Model {
                all: crate::write::init(&temp.path().join("all"), &options)?,
                objects: BTreeMap::new(),
            };
            let mut snapshot = Snapshot::default();
            for d in 0..3 {
                let files = (0..3).map(|f| (format!("f{f}"), rng.below(5))).collect();
                snapshot.dirs.insert(format!("d{d}"), files);
            }
            snapshot.files = (0..2).map(|f| (format!("f{f}"), rng.below(5))).collect();
            let (tip, published) = model.commit(&snapshot, None)?;

            for edit in 0..1 + rng.below(4) {
                let dir = format!("d{}", rng.below(4));
                let file = format!("f{}", rng.below(4));
                match rng.below(7) {
                    // A content the tip may hold elsewhere, or a new one.
                    0 => drop(snapshot.files.insert(file, rng.below(5))),
                    1 => drop(snapshot.files.insert(file, 100 + edit)),
                    2 | 3 => {
                        let content = if rng.below(2) == 0 {
                            rng.below(5)
                        } else {
                            200 + edit
                        };
                        snapshot.dirs.entry(dir).or_default().insert(file, content);
                    }
                    // A published tree under a second name.
                    4 => {
                        if let Some(files) = snapshot.dirs.get(&dir).cloned() {
                            snapshot
                                .dirs
                                .insert(format!("d{}", 4 + rng.below(2)), files);
                        }
                    }
                    // A published blob under another name or directory.
                    5 => {
                        if let Some(content) = snapshot.files.remove(&file) {
                            snapshot.dirs.entry(dir).or_default().insert(file, content);
                        }
                    }
                    _ => drop(snapshot.dirs.remove(&dir)),
                }
            }
            snapshot.dirs.retain(|_, files| !files.is_empty());
            let (next, wanted) = model.commit(&snapshot, Some(tip))?;

            let destination = crate::write::init(&temp.path().join("destination"), &options)?;
            for id in &published {
                let object = &model.objects[id];
                destination.write_loose_object(object.kind.into(), &object.data)?;
            }
            let lossy = rng.below(3) != 0;
            // Half the time the wanted commit is already stored, as when a
            // fetch names a commit an earlier transfer left behind.
            let stored_tip = rng.below(2) == 0;
            let mut pack = BTreeMap::new();
            let mut complete = true;
            for id in &wanted {
                let object = &model.objects[id];
                if published.contains(id) {
                    // Sending a published object again is harmless.
                    if rng.below(8) == 0 {
                        pack.insert(*id, object.clone());
                    }
                    continue;
                }
                let choice = if *id == next {
                    if stored_tip { 4 } else { 0 }
                } else {
                    rng.below(if lossy { 9 } else { 6 })
                };
                match choice {
                    0..=3 => drop(pack.insert(*id, object.clone())),
                    4 | 5 => {
                        destination.write_loose_object(object.kind.into(), &object.data)?;
                    }
                    _ => complete = false,
                }
            }
            let db = destination.inner.local_object_database()?;
            let tips = BTreeSet::from([tip]);
            let validation = Validation {
                required: &[],
                optional: &[],
                boundaries: &BTreeSet::new(),
                previous: &BTreeSet::new(),
                destination: Some(&db),
                filter: None,
                follow_seed_tags: false,
                common_tips: Some(&tips),
                wants: &BTreeSet::from([next]),
                ancestry: None,
            };
            let result = validate_objects(
                HashKind::Sha1,
                &validation,
                &pack,
                &mut Vec::new(),
                &Cancellation::default(),
            );
            match result {
                Ok(()) => {
                    assert!(complete, "seed {seed} accepted an incomplete closure");
                    accepted += 1;
                }
                Err(error) => {
                    assert!(!complete, "seed {seed} refused a complete closure: {error}");
                    assert!(missing_dependency(&error), "seed {seed}: {error}");
                    refused += 1;
                }
            }
        }
        // Both verdicts must occur, or the comparison shows nothing.
        assert!(
            runs < 32 || (accepted >= 6 && refused >= 6),
            "{accepted} {refused}"
        );
        Ok(())
    }

    #[test]
    fn replaced_staging_directory_is_never_published_or_cleaned() -> Result<(), Error> {
        let temp = tempfile::tempdir()?;
        let root = Anchor::open(temp.path(), crate::fsx::Root::GitDir)?;
        let stage = PrivateDir::new(&root, "incoming-")?;
        let path = stage.path()?;
        std::fs::rename(&path, temp.path().join("held"))?;
        std::fs::create_dir(&path)?;
        std::fs::write(path.join("other"), b"foreign")?;
        assert!(
            matches!(stage.publish(b"pack"), Err(Error::Repository(error)) if matches!(*error, crate::Error::UnsupportedCapability("transport staging directory was replaced")))
        );
        assert!(!temp.path().join("pack").exists());
        assert_eq!(std::fs::read(path.join("other"))?, b"foreign");
        Ok(())
    }
}
