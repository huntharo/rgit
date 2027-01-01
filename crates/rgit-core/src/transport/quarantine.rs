use std::{
    collections::{BTreeMap, BTreeSet},
    fs::File,
    hash::{BuildHasher, RandomState},
    io::{self, Read, Write},
    sync::{
        Mutex,
        atomic::{AtomicU64, AtomicUsize, Ordering},
    },
};

use rgit_kernel::{
    KernelError,
    oid::{HashKind, ObjectKind, Oid},
    refname::validate_refname,
    tree::{ModeAudit, TreeMode},
};

use crate::{
    ObjectId, Repository,
    fsx::{Anchor, FileId},
    graph::commit_parents,
    inspection::{decode_tree, decode_tree_entries, native_component_ok},
    store::{
        config::Config,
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
        self.validate_with_fsck(hash, validation, cancel, None)
    }

    pub(super) fn validate_with_fsck<'r>(
        &self,
        hash: HashKind,
        validation: Validation<'_, 'r>,
        cancel: &Cancellation,
        fsck: Option<&IncomingFsck>,
    ) -> Result<(Oid, Vec<&'r RemoteRef>), Error> {
        self.validate_received_inner(hash, None, validation, cancel, fsck)
    }

    pub(super) fn validate_scanned_with_fsck<'r>(
        &self,
        hash: HashKind,
        scanned: Result<crate::store::pack::ScannedPack, crate::store::Error>,
        validation: Validation<'_, 'r>,
        cancel: &Cancellation,
        fsck: Option<&IncomingFsck>,
    ) -> Result<(Oid, Vec<&'r RemoteRef>), Error> {
        let scanned = scanned?;
        self.validate_received_inner(hash, Some(scanned), validation, cancel, fsck)
    }

    fn validate_received_inner<'r>(
        &self,
        hash: HashKind,
        scanned: Option<crate::store::pack::ScannedPack>,
        validation: Validation<'_, 'r>,
        cancel: &Cancellation,
        fsck: Option<&IncomingFsck>,
    ) -> Result<(Oid, Vec<&'r RemoteRef>), Error> {
        struct LazyReload<'a> {
            quarantine: &'a Quarantine<'a>,
            hash: HashKind,
            received: crate::store::pack::ReceivedPack,
            opened: Option<(
                crate::store::pack::transfer::LocalPack,
                crate::store::pack::transfer::LocalPackCache,
            )>,
        }
        impl LazyReload<'_> {
            fn read(&mut self, id: Oid) -> Result<Object, Error> {
                if self.opened.is_none() {
                    let file = self.quarantine.open_pack()?;
                    let pack = crate::store::pack::transfer::LocalPack::open(
                        file,
                        self.received.index.clone(),
                        self.hash,
                    )?;
                    let cache = pack.new_read_cache()?;
                    self.opened = Some((pack, cache));
                }
                let (pack, cache) = self
                    .opened
                    .as_mut()
                    .ok_or(Error::Protocol("missing lazy reload pack"))?;
                Ok(pack.read_oid_cached(id, cache)?)
            }
        }

        let dir = self.anchor()?;
        let bases = validation
            .destination
            .filter(|_| validation.follow_seed_tags)
            .map(|db| (&dir, db));
        let check = || -> io::Result<()> {
            if cancel.is_cancelled() {
                Err(io::Error::other("Git transport cancelled"))
            } else {
                Ok(())
            }
        };
        let mut followed = Vec::new();
        let boundaries = validation.boundaries;
        let lenient_trees = fsck.is_some_and(IncomingFsck::allows_lenient_tree_modes);
        let gitmodules = Mutex::new(BTreeSet::new());
        let fsck_count = AtomicUsize::new(0);

        if validation.destination.is_none()
            && validation.common_tips.is_none()
            && validation.ancestry.is_none()
        {
            let validator = SelfContainedValidator::new(hash, validation.filter, false);
            let visit_cb = |oid: Oid, kind: ObjectKind, data: &[u8]| -> Result<(), Error> {
                cancel.check()?;
                validator.visit_object(
                    hash,
                    oid,
                    kind,
                    data,
                    boundaries,
                    fsck,
                    &gitmodules,
                    &fsck_count,
                )
            };
            let received = match scanned {
                Some(scanned) => crate::store::pack::index_scanned_with_visitor(
                    self.open_pack()?,
                    scanned,
                    bases,
                    &check,
                    true,
                    visit_cb,
                )?,
                None => crate::store::pack::index_received_with_visitor(
                    self.open_pack()?,
                    hash,
                    bases,
                    &check,
                    true,
                    visit_cb,
                )?,
            };
            if received.thickened {
                drop(validator);
                return self
                    .validate_indexed_with_fsck(
                        hash,
                        received.index,
                        validation,
                        cancel,
                        false,
                        fsck,
                    )?
                    .ok_or(Error::Protocol("received pack was not staged"));
            }
            validator.finish(&validation, &mut followed, cancel, false)?;
            if fsck.is_none() {
                drop(validator);
                self.stage_index(&received.index)?;
                failpoint("transport.pack-validated")?;
                return Ok((received.hash, followed));
            }
            let mut lazy = LazyReload {
                quarantine: self,
                hash,
                received,
                opened: None,
            };
            if let Some(fsck) = fsck {
                let checked = fsck_count.load(Ordering::Relaxed);
                let gm_ids = gitmodules
                    .into_inner()
                    .map_err(|_| Error::Protocol("gitmodules collector poisoned"))?;
                let gm_count = gm_ids.len();
                bump(|counters| {
                    counters.fsck_objects += checked;
                    counters.fsck_gitmodules += gm_count;
                });
                validate_gitmodules_blobs(
                    fsck,
                    &gm_ids,
                    |oid| validator.is_present(oid),
                    &validation,
                    cancel,
                    |id| lazy.read(id),
                )?;
                drop(validator);
                failpoint("transport.fsck-before-stage")?;
            }
            self.stage_index(&lazy.received.index)?;
            failpoint("transport.pack-validated")?;
            return Ok((lazy.received.hash, followed));
        }

        let mut graph = Connectivity::default();
        let mut parents = validation.ancestry.map(|_| Ancestry::new());
        let mut budget = 262_144usize;
        let defer = validation.common_tips.is_some()
            && validation.destination.is_some()
            && validation.filter.is_none()
            && !lenient_trees;
        let insert_lock = Mutex::new((&mut graph, &mut parents, &mut budget));

        let visit_cb = |oid: Oid, kind: ObjectKind, data: &[u8]| -> Result<(), Error> {
            cancel.check()?;
            let insert_one = |edges: Edges| -> Result<(), Error> {
                let mut guard = insert_lock
                    .lock()
                    .map_err(|_| Error::Protocol("pack visitor failed"))?;
                let (graph, parents, budget) = &mut *guard;
                if defer && kind == ObjectKind::Tree && (64..=**budget).contains(&edges.len()) {
                    **budget -= edges.len();
                    graph.deferred.insert(oid, edges);
                    return graph.insert(oid, kind, Vec::new());
                }
                if kind == ObjectKind::Commit
                    && let Some(parents) = parents.as_mut()
                {
                    parents.entry(oid).or_insert_with(|| {
                        edges
                            .iter()
                            .filter_map(|&(id, k)| (k == ObjectKind::Commit).then_some(id))
                            .collect()
                    });
                }
                graph.insert(oid, kind, edges)
            };
            if data.len() > 1024 * 1024 {
                let mut guard = insert_lock
                    .lock()
                    .map_err(|_| Error::Protocol("pack visitor failed"))?;
                let edges = extract_links_with_fsck_bytes(
                    hash,
                    oid,
                    kind,
                    data,
                    boundaries,
                    fsck,
                    &gitmodules,
                    &fsck_count,
                )?;
                let (graph, parents, budget) = &mut *guard;
                if defer && kind == ObjectKind::Tree && (64..=**budget).contains(&edges.len()) {
                    **budget -= edges.len();
                    graph.deferred.insert(oid, edges);
                    return graph.insert(oid, kind, Vec::new());
                }
                if kind == ObjectKind::Commit
                    && let Some(parents) = parents.as_mut()
                {
                    parents.entry(oid).or_insert_with(|| {
                        edges
                            .iter()
                            .filter_map(|&(id, k)| (k == ObjectKind::Commit).then_some(id))
                            .collect()
                    });
                }
                graph.insert(oid, kind, edges)
            } else {
                let edges = extract_links_with_fsck_bytes(
                    hash,
                    oid,
                    kind,
                    data,
                    boundaries,
                    fsck,
                    &gitmodules,
                    &fsck_count,
                )?;
                insert_one(edges)
            }
        };

        let received = match scanned {
            Some(scanned) => crate::store::pack::index_scanned_with_visitor(
                self.open_pack()?,
                scanned,
                bases,
                &check,
                true,
                visit_cb,
            )?,
            None => crate::store::pack::index_received_with_visitor(
                self.open_pack()?,
                hash,
                bases,
                &check,
                true,
                visit_cb,
            )?,
        };

        if received.thickened {
            return self
                .validate_indexed_with_fsck(hash, received.index, validation, cancel, false, fsck)?
                .ok_or(Error::Protocol("received pack was not staged"));
        }
        for node in &mut graph.rows {
            node.received = node.present;
        }
        let mut lazy = LazyReload {
            quarantine: self,
            hash,
            received,
            opened: None,
        };
        let graph = validate_graph(
            hash,
            &validation,
            &mut followed,
            cancel,
            Some(graph),
            lenient_trees,
            false,
            |id| lazy.read(id),
        )?;
        if let (Some(ancestry), Some(parents)) = (validation.ancestry, parents) {
            ancestry.borrow_mut().extend(parents);
        }
        if let Some(fsck) = fsck {
            let checked = fsck_count.load(Ordering::Relaxed);
            let gm_ids = gitmodules
                .into_inner()
                .map_err(|_| Error::Protocol("gitmodules collector poisoned"))?;
            let gm_count = gm_ids.len();
            bump(|counters| {
                counters.fsck_objects += checked;
                counters.fsck_gitmodules += gm_count;
            });
            validate_gitmodules_blobs(
                fsck,
                &gm_ids,
                |oid| graph.get(&oid).is_some_and(|node| node.received),
                &validation,
                cancel,
                |id| lazy.read(id),
            )?;
            failpoint("transport.fsck-before-stage")?;
        }
        self.stage_index(&lazy.received.index)?;
        failpoint("transport.pack-validated")?;
        Ok((lazy.received.hash, followed))
    }

    pub(super) fn validate_indexed<'r>(
        &self,
        hash: HashKind,
        index: Vec<u8>,
        validation: Validation<'_, 'r>,
        cancel: &Cancellation,
        only_wants: bool,
    ) -> Result<Option<(Oid, Vec<&'r RemoteRef>)>, Error> {
        self.validate_indexed_with_fsck(hash, index, validation, cancel, only_wants, None)
    }

    pub(super) fn validate_indexed_with_fsck<'r>(
        &self,
        hash: HashKind,
        index: Vec<u8>,
        validation: Validation<'_, 'r>,
        cancel: &Cancellation,
        only_wants: bool,
        fsck: Option<&IncomingFsck>,
    ) -> Result<Option<(Oid, Vec<&'r RemoteRef>)>, Error> {
        enum InspectedPack {
            Local(Box<crate::store::pack::transfer::LocalPack>),
            Verified(Box<crate::store::odb::VerifiedPack>),
        }
        impl InspectedPack {
            fn read(&mut self, id: Oid) -> Result<Object, Error> {
                match self {
                    Self::Local(pack) => Ok(pack.read_oid(id)?),
                    Self::Verified(pack) => Ok(pack.read(id)?),
                }
            }
            fn into_index(self) -> Result<(Oid, Vec<u8>), Error> {
                match self {
                    Self::Local(pack) => Ok(pack.into_index()),
                    Self::Verified(pack) => Ok(pack.into_index()?),
                }
            }
        }
        let anchor = self.directory.anchor()?;
        let mut followed = Vec::new();
        let boundaries = validation.boundaries;
        let lenient_trees = fsck.is_some_and(IncomingFsck::allows_lenient_tree_modes);
        let gitmodules = Mutex::new(BTreeSet::new());
        let fsck_count = AtomicUsize::new(0);
        if validation.destination.is_none()
            && validation.common_tips.is_none()
            && validation.ancestry.is_none()
            && index.len() >= 64 * 1024
        {
            let validator = SelfContainedValidator::new(hash, validation.filter, only_wants);
            let local_pack =
                crate::store::pack::transfer::LocalPack::open(self.open_pack()?, index, hash)?;
            local_pack.visit_all(|oid, kind, data| -> Result<(), Error> {
                cancel.check()?;
                validator.visit_object(
                    hash,
                    oid,
                    kind,
                    data,
                    boundaries,
                    fsck,
                    &gitmodules,
                    &fsck_count,
                )
            })?;
            let ok = validator.finish(&validation, &mut followed, cancel, only_wants)?;
            if let Some(fsck) = fsck {
                let checked = fsck_count.load(Ordering::Relaxed);
                let gm_ids = gitmodules
                    .into_inner()
                    .map_err(|_| Error::Protocol("gitmodules collector poisoned"))?;
                let gm_count = gm_ids.len();
                bump(|counters| {
                    counters.fsck_objects += checked;
                    counters.fsck_gitmodules += gm_count;
                });
                let mut cache = if gm_ids.is_empty() {
                    None
                } else {
                    Some(local_pack.new_read_cache()?)
                };
                validate_gitmodules_blobs(
                    fsck,
                    &gm_ids,
                    |oid| validator.is_present(oid),
                    &validation,
                    cancel,
                    |id| {
                        let cache = cache
                            .as_mut()
                            .ok_or(Error::Protocol("missing pack read cache"))?;
                        Ok(local_pack.read_oid_cached(id, cache)?)
                    },
                )?;
                drop(validator);
                failpoint("transport.fsck-before-stage")?;
            } else {
                drop(validator);
            }
            if !ok {
                return Ok(None);
            }
            let (hash, index) = local_pack.into_index();
            self.stage_index(&index)?;
            failpoint("transport.pack-validated")?;
            return Ok(Some((hash, followed)));
        }
        let (mut pack, graph) = validate_with_links_inner(
            hash,
            &validation,
            &mut followed,
            cancel,
            lenient_trees,
            |visit| {
                let graph = Mutex::new(visit);
                if index.len() >= 64 * 1024 {
                    let local_pack = crate::store::pack::transfer::LocalPack::open(
                        self.open_pack()?,
                        index,
                        hash,
                    )?;
                    local_pack.visit_all(|oid, kind, data| -> Result<(), Error> {
                        cancel.check()?;
                        let lock = || {
                            graph
                                .lock()
                                .map_err(|_| Error::Protocol("pack visitor failed"))
                        };
                        if data.len() > 1024 * 1024 {
                            let mut visit = lock()?;
                            let edges = extract_links_with_fsck_bytes(
                                hash,
                                oid,
                                kind,
                                data,
                                boundaries,
                                fsck,
                                &gitmodules,
                                &fsck_count,
                            )?;
                            visit(oid, kind, edges)
                        } else {
                            let edges = extract_links_with_fsck_bytes(
                                hash,
                                oid,
                                kind,
                                data,
                                boundaries,
                                fsck,
                                &gitmodules,
                                &fsck_count,
                            )?;
                            lock()?(oid, kind, edges)
                        }
                    })?;
                    Ok(InspectedPack::Local(Box::new(local_pack)))
                } else {
                    let verified = ReadSession::<&ObjectDatabase>::inspect_indexed_pack(
                        &anchor,
                        hash,
                        index,
                        |oid, object| {
                            cancel.check()?;
                            let lock = || {
                                graph
                                    .lock()
                                    .map_err(|_| Error::Protocol("pack visitor failed"))
                            };
                            if object.data.len() > 1024 * 1024 {
                                let mut visit = lock()?;
                                let edges = extract_links_with_fsck_bytes(
                                    hash,
                                    oid,
                                    object.kind,
                                    &object.data,
                                    boundaries,
                                    fsck,
                                    &gitmodules,
                                    &fsck_count,
                                )?;
                                visit(oid, object.kind, edges)
                            } else {
                                let edges = extract_links_with_fsck_bytes(
                                    hash,
                                    oid,
                                    object.kind,
                                    &object.data,
                                    boundaries,
                                    fsck,
                                    &gitmodules,
                                    &fsck_count,
                                )?;
                                lock()?(oid, object.kind, edges)
                            }
                        },
                    )?;
                    Ok(InspectedPack::Verified(Box::new(verified)))
                }
            },
            |pack, id| pack.read(id),
        )?;
        if let Some(fsck) = fsck {
            let checked = fsck_count.load(Ordering::Relaxed);
            let gm_ids = gitmodules
                .into_inner()
                .map_err(|_| Error::Protocol("gitmodules collector poisoned"))?;
            let gm_count = gm_ids.len();
            bump(|counters| {
                counters.fsck_objects += checked;
                counters.fsck_gitmodules += gm_count;
            });
            validate_gitmodules_blobs(
                fsck,
                &gm_ids,
                |oid| graph.get(&oid).is_some_and(|node| node.received),
                &validation,
                cancel,
                |id| pack.read(id),
            )?;
            failpoint("transport.fsck-before-stage")?;
        }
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
    links_bytes(hash, object.kind, &object.data)
}

pub(crate) fn links_bytes(
    hash: HashKind,
    kind: ObjectKind,
    data: &[u8],
) -> Result<Vec<(Oid, ObjectKind)>, Error> {
    let mut lines = data.split(|&byte| byte == b'\n');
    let edges = match kind {
        ObjectKind::Blob => Vec::new(),
        ObjectKind::Tree => decode_tree(data, hash)?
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
            let parents = commit_parents(data, hash)?;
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
    /// Incoming pack objects inspected by `fetch.fsckObjects` / `transfer.fsckObjects`.
    pub fsck_objects: usize,
    /// Incoming `.gitmodules` blobs validated by `fetch.fsckObjects` / `transfer.fsckObjects`.
    pub fsck_gitmodules: usize,
}

std::thread_local! {
    static VALIDATION_COUNTERS: std::cell::Cell<ValidationCounters> =
        const { std::cell::Cell::new(ValidationCounters {
            published: 0,
            aligned_trees: 0,
            existing_reads: 0,
            existing_blob_checks: 0,
            rows: 0,
            fsck_objects: 0,
            fsck_gitmodules: 0,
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
    // Store each 20/32-byte name once. Slots are stable row numbers, with
    // no deletions or tombstones. Use a keyed hash for untrusted names.
    positions: Vec<u32>,
    hasher: RandomState,
    // Adjacent tree revisions repeat most children. Cache row numbers,
    // never identity: collisions still use the full keyed map.
    recent: Vec<u32>,
    // Hold wide rows until their published counterparts are known. Keep
    // the original edges for any tree we cannot align. Bounded per pack.
    deferred: BTreeMap<Oid, Edges>,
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
    incoming: u32,
    tag_target: u32,
    children_start: u32,
    children_end: u32,
}

impl Node {
    const NO_REF: u32 = u32::MAX;

    #[inline]
    fn tag_target(&self) -> Option<u32> {
        (self.tag_target != Self::NO_REF).then_some(self.tag_target)
    }

    #[inline]
    fn set_children(&mut self, range: Option<std::ops::Range<u32>>) {
        match range {
            Some(r) => {
                self.children_start = r.start;
                self.children_end = r.end;
            }
            None => {
                self.children_start = Self::NO_REF;
                self.children_end = Self::NO_REF;
            }
        }
    }

    #[inline]
    fn take_children(&mut self) -> Option<std::ops::Range<u32>> {
        if self.children_start == Self::NO_REF {
            None
        } else {
            let range = self.children_start..self.children_end;
            self.children_start = Self::NO_REF;
            self.children_end = Self::NO_REF;
            Some(range)
        }
    }
}

impl Connectivity {
    const EMPTY: u32 = u32::MAX;

    // At most 3/4 full, so every probe encounters an empty slot.
    fn probe(&self, id: Oid) -> usize {
        let mask = self.positions.len() - 1;
        let mut at = self.hasher.hash_one(id.as_bytes()) as usize & mask;
        loop {
            let row = self.positions[at];
            if row == Self::EMPTY || self.rows[row as usize].id == id {
                return at;
            }
            at = (at + 1) & mask;
        }
    }

    fn position(&self, id: Oid) -> Option<u32> {
        if self.positions.is_empty() {
            return None;
        }
        let row = self.positions[self.probe(id)];
        (row != Self::EMPTY).then_some(row)
    }

    fn grow_positions(&mut self) {
        let size = (self.positions.len() * 2).max(16);
        self.positions = vec![Self::EMPTY; size];
        for (i, node) in self.rows.iter().enumerate() {
            let slot = self.probe(node.id);
            self.positions[slot] = i as u32;
        }
    }

    fn intern(&mut self, id: Oid, kind: Option<ObjectKind>) -> Result<u32, Error> {
        const SLOTS: usize = 65536;
        if self.rows.len() == 4096 && self.recent.is_empty() {
            self.recent.resize(SLOTS, u32::MAX);
        }
        let key = u16::from_le_bytes([id.as_bytes()[0], id.as_bytes()[1]]) as usize;
        if let Some(&row) = self.recent.get(key)
            && let Some(node) = self.rows.get(row as usize)
            && node.id == id
            && node.kind == kind
        {
            return Ok(row);
        }
        if self.rows.len() * 4 >= self.positions.len() * 3 {
            self.grow_positions();
        }
        let slot = self.probe(id);
        let row = self.positions[slot];
        if row != Self::EMPTY {
            let node = &mut self.rows[row as usize];
            if node.kind.is_some() && kind.is_some() && node.kind != kind {
                return Err(Error::Protocol(
                    "pack object points to a missing or mistyped object",
                ));
            }
            node.kind = node.kind.or(kind);
            if let Some(hit) = self.recent.get_mut(key) {
                *hit = row;
            }
            return Ok(row);
        }
        if self.rows.len() >= crate::store::pack::MAX_PACK_OBJECTS {
            return Err(Error::Protocol("pack connectivity exceeds object limit"));
        }
        let row = self.rows.len() as u32;
        self.positions[slot] = row;
        self.rows.push(Node {
            id,
            kind,
            present: false,
            required: false,
            referenced: false,
            received: false,
            published: false,
            incoming: 0,
            tag_target: Node::NO_REF,
            children_start: 0,
            children_end: 0,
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
                self.rows[row].tag_target = child;
            }
            if kind == ObjectKind::Commit && expected == ObjectKind::Tree {
                self.roots.push(child);
            }
            if kind == expected {
                self.rows[child as usize].incoming = self.rows[child as usize]
                    .incoming
                    .checked_add(1)
                    .ok_or(Error::Protocol("pack connectivity exceeds edge limit"))?;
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
        self.rows[row].set_children(cache.then_some(start as u32..self.children.len() as u32));
        Ok(())
    }

    fn expand_tree(&mut self, tree: Oid, edges: Edges) -> Result<(), Error> {
        let row = self.intern(tree, Some(ObjectKind::Tree))?;
        self.rows[row as usize].present = false;
        self.insert(tree, ObjectKind::Tree, edges)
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
        let node = &self.rows[self.position(*id)? as usize];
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
            let children = match node.take_children() {
                Some(range) => &self.children[range.start as usize..range.end as usize],
                None => {
                    let mut ids = Vec::new();
                    let expected = node.kind;
                    for (target, kind) in replay(node)? {
                        if Some(kind) == expected {
                            ids.push(
                                self.position(target)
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

static VALIDATOR_GENERATION: AtomicU64 = AtomicU64::new(1);
const EDGE_CACHE_SLOTS: usize = 2048;

enum EdgeCacheSlots {
    Empty,
    Sha1(Vec<([u8; 20], u8)>),
    Sha256(Vec<([u8; 32], u8)>),
}

struct ThreadEdgeCache {
    generation: u64,
    slots: EdgeCacheSlots,
}

thread_local! {
    static THREAD_EDGE_CACHE: std::cell::RefCell<ThreadEdgeCache> =
        const { std::cell::RefCell::new(ThreadEdgeCache { generation: 0, slots: EdgeCacheSlots::Empty }) };
}

const SHARD_KIND_MASK: u8 = 0x07;
const SHARD_PRESENT: u8 = 0x08;
const SHARD_REFERENCED: u8 = 0x10;
const SHARD_REQUIRED: u8 = 0x20;

#[inline]
const fn kind_to_code(kind: ObjectKind) -> u8 {
    match kind {
        ObjectKind::Blob => 1,
        ObjectKind::Tree => 2,
        ObjectKind::Commit => 3,
        ObjectKind::Tag => 4,
    }
}

#[inline]
const fn code_to_kind(code: u8) -> Option<ObjectKind> {
    match code & SHARD_KIND_MASK {
        1 => Some(ObjectKind::Blob),
        2 => Some(ObjectKind::Tree),
        3 => Some(ObjectKind::Commit),
        4 => Some(ObjectKind::Tag),
        _ => None,
    }
}

/// Compact shard entry: byte 0 of the OID is implicit in the 256-way shard
/// index, leaving 19 bytes + 1 flag byte = 20 bytes exact for SHA-1 and
/// 31 bytes + 1 flag byte = 32 bytes exact for SHA-256 (alignment 1, zero pad).
#[derive(Clone, Copy)]
struct CompactEntry<const TAIL: usize> {
    tail: [u8; TAIL],
    flags: u8,
}

const _: () = {
    assert!(std::mem::size_of::<CompactEntry<19>>() == 20);
    assert!(std::mem::size_of::<CompactEntry<31>>() == 32);
};

/// Chunked slab table: the first chunk grows incrementally up to `CHUNK_SIZE`
/// (256 entries) so small packs stay tiny, and subsequent chunks allocate exact
/// 256-entry slabs with zero `Vec` doubling waste or 2x reallocation spikes.
struct CompactShard<const TAIL: usize> {
    positions: Vec<u32>,
    chunks: Vec<Vec<CompactEntry<TAIL>>>,
    len: usize,
}

impl<const TAIL: usize> Default for CompactShard<TAIL> {
    fn default() -> Self {
        Self {
            positions: Vec::new(),
            chunks: Vec::new(),
            len: 0,
        }
    }
}

impl<const TAIL: usize> CompactShard<TAIL> {
    const EMPTY: u32 = u32::MAX;
    const CHUNK_SHIFT: usize = 8;
    const CHUNK_SIZE: usize = 1 << Self::CHUNK_SHIFT;
    const CHUNK_MASK: usize = Self::CHUNK_SIZE - 1;

    #[inline(always)]
    fn hash(seed: u64, tail: &[u8; TAIL]) -> usize {
        let v = u64::from_le_bytes([
            tail[0], tail[1], tail[2], tail[3], tail[4], tail[5], tail[6], tail[7],
        ]);
        let h = (v ^ seed).wrapping_mul(0x9e37_79b9_7f4a_7c15);
        (h ^ (h >> 32)) as usize
    }

    #[inline(always)]
    fn entry(&self, row: u32) -> &CompactEntry<TAIL> {
        let idx = row as usize;
        &self.chunks[idx >> Self::CHUNK_SHIFT][idx & Self::CHUNK_MASK]
    }

    #[inline(always)]
    fn entry_mut(&mut self, row: u32) -> &mut CompactEntry<TAIL> {
        let idx = row as usize;
        &mut self.chunks[idx >> Self::CHUNK_SHIFT][idx & Self::CHUNK_MASK]
    }

    #[inline]
    fn probe(&self, seed: u64, tail: &[u8; TAIL]) -> usize {
        let mask = self.positions.len() - 1;
        let mut at = Self::hash(seed, tail) & mask;
        loop {
            let row = self.positions[at];
            if row == Self::EMPTY || self.entry(row).tail == *tail {
                return at;
            }
            at = (at + 1) & mask;
        }
    }

    fn grow(&mut self, seed: u64) {
        let size = (self.positions.len() * 2).max(16);
        // Free the old index table before allocating the new one to avoid a
        // transient 2x peak during growth.
        self.positions = Vec::new();
        self.positions = vec![Self::EMPTY; size];
        let mask = size - 1;
        let mut row = 0u32;
        for chunk in &self.chunks {
            for entry in chunk {
                let mut at = Self::hash(seed, &entry.tail) & mask;
                while self.positions[at] != Self::EMPTY {
                    at = (at + 1) & mask;
                }
                self.positions[at] = row;
                row += 1;
            }
        }
    }

    fn push_entry(&mut self, entry: CompactEntry<TAIL>) -> u32 {
        let row = self.len as u32;
        let chunk_idx = self.len >> Self::CHUNK_SHIFT;
        if chunk_idx == self.chunks.len() {
            let cap = if chunk_idx == 0 { 16 } else { Self::CHUNK_SIZE };
            self.chunks.push(Vec::with_capacity(cap));
        } else if chunk_idx == 0 && self.chunks[0].len() == self.chunks[0].capacity() {
            let cur_len = self.chunks[0].len();
            let next_cap = (self.chunks[0].capacity() * 4).min(Self::CHUNK_SIZE);
            self.chunks[0].reserve_exact(next_cap - cur_len);
        }
        self.chunks[chunk_idx].push(entry);
        self.len += 1;
        row
    }

    fn get(&self, seed: u64, tail: &[u8; TAIL]) -> Option<&CompactEntry<TAIL>> {
        if self.positions.is_empty() {
            return None;
        }
        let row = self.positions[self.probe(seed, tail)];
        (row != Self::EMPTY).then(|| self.entry(row))
    }

    fn intern(
        &mut self,
        seed: u64,
        tail: [u8; TAIL],
        expected_code: u8,
        add_flags: u8,
        total_nodes: &AtomicUsize,
    ) -> Result<bool, Error> {
        if self.len * 5 >= self.positions.len() * 4 {
            self.grow(seed);
        }
        let slot = self.probe(seed, &tail);
        let row = self.positions[slot];
        if row != Self::EMPTY {
            let entry = self.entry_mut(row);
            let prev_code = entry.flags & SHARD_KIND_MASK;
            if prev_code != 0 && expected_code != 0 && prev_code != expected_code {
                return Err(Error::Protocol(
                    "pack object points to a missing or mistyped object",
                ));
            }
            let was_present = (entry.flags & SHARD_PRESENT) != 0;
            if prev_code == 0 {
                entry.flags |= expected_code;
            }
            entry.flags |= add_flags;
            return Ok(!was_present);
        }
        let prev_total = total_nodes.fetch_add(1, Ordering::Relaxed);
        if prev_total >= crate::store::pack::MAX_PACK_OBJECTS {
            return Err(Error::Protocol("pack connectivity exceeds object limit"));
        }
        let row = self.push_entry(CompactEntry {
            tail,
            flags: expected_code | add_flags,
        });
        self.positions[slot] = row;
        Ok(true)
    }

    fn for_each(
        &self,
        mut f: impl FnMut(&CompactEntry<TAIL>) -> Result<(), Error>,
    ) -> Result<(), Error> {
        for chunk in &self.chunks {
            for entry in chunk {
                f(entry)?;
            }
        }
        Ok(())
    }
}

enum ShardTables {
    Sha1(Box<[Mutex<CompactShard<19>>; 256]>),
    Sha256(Box<[Mutex<CompactShard<31>>; 256]>),
}

impl ShardTables {
    fn new(hash: HashKind) -> Self {
        match hash {
            HashKind::Sha1 => {
                let shards: Vec<Mutex<CompactShard<19>>> = (0..256)
                    .map(|_| Mutex::new(CompactShard::default()))
                    .collect();
                Self::Sha1(match shards.try_into() {
                    Ok(arr) => arr,
                    Err(_) => unreachable!(),
                })
            }
            HashKind::Sha256 => {
                let shards: Vec<Mutex<CompactShard<31>>> = (0..256)
                    .map(|_| Mutex::new(CompactShard::default()))
                    .collect();
                Self::Sha256(match shards.try_into() {
                    Ok(arr) => arr,
                    Err(_) => unreachable!(),
                })
            }
        }
    }

    #[inline]
    fn intern(
        &self,
        seed: u64,
        id: Oid,
        expected_code: u8,
        add_flags: u8,
        total_nodes: &AtomicUsize,
    ) -> Result<bool, Error> {
        match (self, id) {
            (Self::Sha1(shards), Oid::Sha1(bytes)) => {
                let mut tail = [0u8; 19];
                tail.copy_from_slice(&bytes[1..]);
                let mut shard = shards[bytes[0] as usize]
                    .lock()
                    .map_err(|_| Error::Protocol("pack validator poisoned"))?;
                shard.intern(seed, tail, expected_code, add_flags, total_nodes)
            }
            (Self::Sha256(shards), Oid::Sha256(bytes)) => {
                let mut tail = [0u8; 31];
                tail.copy_from_slice(&bytes[1..]);
                let mut shard = shards[bytes[0] as usize]
                    .lock()
                    .map_err(|_| Error::Protocol("pack validator poisoned"))?;
                shard.intern(seed, tail, expected_code, add_flags, total_nodes)
            }
            _ => Err(Error::Protocol("pack object hash mismatch")),
        }
    }

    fn get_flags(&self, seed: u64, id: Oid) -> Result<Option<u8>, Error> {
        match (self, id) {
            (Self::Sha1(shards), Oid::Sha1(bytes)) => {
                let mut tail = [0u8; 19];
                tail.copy_from_slice(&bytes[1..]);
                let shard = shards[bytes[0] as usize]
                    .lock()
                    .map_err(|_| Error::Protocol("pack validator poisoned"))?;
                Ok(shard.get(seed, &tail).map(|e| e.flags))
            }
            (Self::Sha256(shards), Oid::Sha256(bytes)) => {
                let mut tail = [0u8; 31];
                tail.copy_from_slice(&bytes[1..]);
                let shard = shards[bytes[0] as usize]
                    .lock()
                    .map_err(|_| Error::Protocol("pack validator poisoned"))?;
                Ok(shard.get(seed, &tail).map(|e| e.flags))
            }
            _ => Err(Error::Protocol("pack object hash mismatch")),
        }
    }
}

/// Parallel, 256-sharded connectivity validator for cryptographically
/// SHA-1/SHA-256-verified self-contained packs (`destination.is_none()`).
///
/// Stores compact hash-specialized entries (20B SHA-1 / 32B SHA-256) in
/// fixed-size 256-entry slabs and uses a per-thread 2048-slot direct-mapped
/// edge cache (keyed by monotonic `generation`) so repeated tree entries
/// across delta chains hit L1/L2 cache with zero lock acquisitions.
pub(super) struct SelfContainedValidator {
    generation: u64,
    seed: u64,
    hash: HashKind,
    skip_omitted_trees: bool,
    skip_omitted_blobs: bool,
    shards: ShardTables,
    node_count: AtomicUsize,
    tag_targets: Mutex<Vec<(Oid, Oid)>>,
}

impl Drop for SelfContainedValidator {
    fn drop(&mut self) {
        let _ = THREAD_EDGE_CACHE.try_with(|cell| {
            if let Ok(mut cache) = cell.try_borrow_mut()
                && cache.generation == self.generation
            {
                cache.slots = EdgeCacheSlots::Empty;
                cache.generation = 0;
            }
        });
    }
}

impl SelfContainedValidator {
    pub(super) fn new(hash: HashKind, filter: Option<&Filter>, only_wants: bool) -> Self {
        let generation = VALIDATOR_GENERATION.fetch_add(1, Ordering::Relaxed);
        let seed = RandomState::new().hash_one(generation);
        let skip_omitted_trees =
            !only_wants && filter.is_some_and(|f| f.may_omit(ObjectKind::Tree));
        let skip_omitted_blobs =
            !only_wants && filter.is_some_and(|f| f.may_omit(ObjectKind::Blob));
        Self {
            generation,
            seed,
            hash,
            skip_omitted_trees,
            skip_omitted_blobs,
            shards: ShardTables::new(hash),
            node_count: AtomicUsize::new(0),
            tag_targets: Mutex::new(Vec::new()),
        }
    }

    #[inline]
    fn mark_present(&self, id: Oid, kind: ObjectKind) -> Result<bool, Error> {
        self.shards.intern(
            self.seed,
            id,
            kind_to_code(kind),
            SHARD_PRESENT,
            &self.node_count,
        )
    }

    #[inline]
    fn mark_edge_uncached(&self, id: Oid, code: u8) -> Result<(), Error> {
        self.shards
            .intern(self.seed, id, code, SHARD_REFERENCED, &self.node_count)?;
        Ok(())
    }

    #[inline]
    fn record_edges_cached(
        &self,
        edges: impl IntoIterator<Item = (Oid, ObjectKind)>,
    ) -> Result<(), Error> {
        THREAD_EDGE_CACHE.with(|cell| {
            let mut cache = cell.borrow_mut();
            match self.hash {
                HashKind::Sha1 => {
                    let needs_reset = cache.generation != self.generation
                        || !matches!(&cache.slots, EdgeCacheSlots::Sha1(v) if v.len() == EDGE_CACHE_SLOTS);
                    if needs_reset {
                        cache.slots = EdgeCacheSlots::Sha1(vec![([0u8; 20], 0); EDGE_CACHE_SLOTS]);
                        cache.generation = self.generation;
                    }
                    let EdgeCacheSlots::Sha1(slots) = &mut cache.slots else {
                        unreachable!()
                    };
                    for (target, kind) in edges {
                        let code = kind_to_code(kind);
                        let Oid::Sha1(b) = target else {
                            return Err(Error::Protocol("pack object hash mismatch"));
                        };
                        let idx = (u16::from_le_bytes([b[0], b[1]]) as usize) & (EDGE_CACHE_SLOTS - 1);
                        if slots[idx] == (b, code) {
                            continue;
                        }
                        self.mark_edge_uncached(target, code)?;
                        slots[idx] = (b, code);
                    }
                }
                HashKind::Sha256 => {
                    let needs_reset = cache.generation != self.generation
                        || !matches!(&cache.slots, EdgeCacheSlots::Sha256(v) if v.len() == EDGE_CACHE_SLOTS);
                    if needs_reset {
                        cache.slots =
                            EdgeCacheSlots::Sha256(vec![([0u8; 32], 0); EDGE_CACHE_SLOTS]);
                        cache.generation = self.generation;
                    }
                    let EdgeCacheSlots::Sha256(slots) = &mut cache.slots else {
                        unreachable!()
                    };
                    for (target, kind) in edges {
                        let code = kind_to_code(kind);
                        let Oid::Sha256(b) = target else {
                            return Err(Error::Protocol("pack object hash mismatch"));
                        };
                        let idx = (u16::from_le_bytes([b[0], b[1]]) as usize) & (EDGE_CACHE_SLOTS - 1);
                        if slots[idx] == (b, code) {
                            continue;
                        }
                        self.mark_edge_uncached(target, code)?;
                        slots[idx] = (b, code);
                    }
                }
            }
            Ok(())
        })
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn visit_object(
        &self,
        hash: HashKind,
        oid: Oid,
        kind: ObjectKind,
        data: &[u8],
        boundaries: &Boundaries,
        fsck: Option<&IncomingFsck>,
        gitmodules: &Mutex<BTreeSet<Oid>>,
        fsck_count: &AtomicUsize,
    ) -> Result<(), Error> {
        if let Some(fsck) = fsck {
            let edges = extract_links_with_fsck_bytes(
                hash,
                oid,
                kind,
                data,
                boundaries,
                Some(fsck),
                gitmodules,
                fsck_count,
            )?;
            let newly_present = self.mark_present(oid, kind)?;
            if !newly_present {
                return Ok(());
            }
            if kind == ObjectKind::Tag
                && let Some(&(target, _)) = edges.first()
            {
                self.tag_targets
                    .lock()
                    .map_err(|_| Error::Protocol("tag collector poisoned"))?
                    .push((oid, target));
            }
            if !edges.is_empty() {
                self.record_edges_cached(edges)?;
            }
            return Ok(());
        }

        let newly_present = self.mark_present(oid, kind)?;
        if !newly_present {
            return Ok(());
        }
        match kind {
            ObjectKind::Blob => {
                if boundaries.contains(&oid) {
                    return Err(Error::Protocol("shallow boundary must name a commit"));
                }
                Ok(())
            }
            ObjectKind::Tree => {
                if boundaries.contains(&oid) {
                    return Err(Error::Protocol("shallow boundary must name a commit"));
                }
                let entries = decode_tree(data, hash)?;
                let skip_trees = self.skip_omitted_trees;
                let skip_blobs = self.skip_omitted_blobs;
                self.record_edges_cached(entries.into_iter().filter_map(|entry| {
                    let kind = match entry.mode {
                        TreeMode::Tree => {
                            if skip_trees {
                                return None;
                            }
                            ObjectKind::Tree
                        }
                        TreeMode::Gitlink => return None,
                        TreeMode::File | TreeMode::Executable | TreeMode::Symlink => {
                            if skip_blobs {
                                return None;
                            }
                            ObjectKind::Blob
                        }
                    };
                    Some((entry.oid, kind))
                }))
            }
            ObjectKind::Commit => {
                let mut lines = data.split(|&byte| byte == b'\n');
                let tree = lines
                    .next()
                    .and_then(|line| line.strip_prefix(b"tree "))
                    .ok_or(Error::Protocol("commit has no tree"))?;
                let tree_oid = wire::id(hash, tree)?;
                let mut inline_parents = [Oid::Sha1([0; 20]); 2];
                let mut inline_len = 0usize;
                let mut overflow_parents = Vec::new();
                let mut valid_identity = false;
                while let Some(header) = lines.next() {
                    if let Some(hex) = header.strip_prefix(b"parent ") {
                        let parent = wire::id(hash, hex)?;
                        if inline_len < inline_parents.len() {
                            inline_parents[inline_len] = parent;
                            inline_len += 1;
                        } else {
                            overflow_parents.push(parent);
                        }
                    } else {
                        if header.starts_with(b"author ")
                            && lines
                                .next()
                                .is_some_and(|line| line.starts_with(b"committer "))
                        {
                            valid_identity = true;
                        }
                        break;
                    }
                }
                if !valid_identity {
                    return Err(crate::Error::Store(Box::new(crate::store::Error::Malformed(
                        "Malformed commit identity headers",
                    )))
                    .into());
                }
                let shallow = boundaries.contains(&oid);
                let tree_edge = (!self.skip_omitted_trees).then_some((tree_oid, ObjectKind::Tree));
                if shallow {
                    if let Some(edge) = tree_edge {
                        self.record_edges_cached(std::iter::once(edge))?;
                    }
                    return Ok(());
                }
                if overflow_parents.is_empty() {
                    self.record_edges_cached(
                        tree_edge.into_iter().chain(
                            inline_parents[..inline_len]
                                .iter()
                                .map(|&p| (p, ObjectKind::Commit)),
                        ),
                    )
                } else {
                    self.record_edges_cached(
                        tree_edge
                            .into_iter()
                            .chain(inline_parents.iter().map(|&p| (p, ObjectKind::Commit)))
                            .chain(
                                overflow_parents
                                    .into_iter()
                                    .map(|p| (p, ObjectKind::Commit)),
                            ),
                    )
                }
            }
            ObjectKind::Tag => {
                if boundaries.contains(&oid) {
                    return Err(Error::Protocol("shallow boundary must name a commit"));
                }
                let mut lines = data.split(|&byte| byte == b'\n');
                let id = lines
                    .next()
                    .and_then(|line| line.strip_prefix(b"object "))
                    .ok_or(Error::Protocol("tag has no target"))?;
                let target_kind = match lines.next() {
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
                let target_oid = wire::id(hash, id)?;
                self.tag_targets
                    .lock()
                    .map_err(|_| Error::Protocol("tag collector poisoned"))?
                    .push((oid, target_oid));
                self.record_edges_cached(std::iter::once((target_oid, target_kind)))
            }
        }
    }

    fn is_present(&self, id: Oid) -> bool {
        self.shards
            .get_flags(self.seed, id)
            .ok()
            .flatten()
            .is_some_and(|flags| (flags & SHARD_PRESENT) != 0)
    }

    fn get_flags(&self, id: Oid) -> Result<Option<u8>, Error> {
        self.shards.get_flags(self.seed, id)
    }

    fn mark_required(&self, id: Oid, expected: Option<ObjectKind>) -> Result<(), Error> {
        self.shards.intern(
            self.seed,
            id,
            expected.map_or(0, kind_to_code),
            SHARD_REQUIRED,
            &self.node_count,
        )?;
        Ok(())
    }

    pub(super) fn finish<'r>(
        &self,
        validation: &Validation<'_, 'r>,
        followed: &mut Vec<&'r RemoteRef>,
        cancel: &Cancellation,
        only_wants: bool,
    ) -> Result<bool, Error> {
        followed.extend(
            validation
                .optional
                .iter()
                .copied()
                .filter(|reference| reference.id.is_some_and(|id| self.is_present(id.oid()))),
        );
        for &oid in validation
            .boundaries
            .symmetric_difference(validation.previous)
        {
            self.mark_required(oid, Some(ObjectKind::Commit))?;
        }
        for oid in validation
            .required
            .iter()
            .filter_map(|r| r.id.map(ObjectId::oid))
            .chain(validation.wants.iter().copied())
        {
            self.mark_required(oid, None)?;
        }

        let tag_pairs = self
            .tag_targets
            .lock()
            .map_err(|_| Error::Protocol("tag collector poisoned"))?;
        let tag_map: std::collections::HashMap<ObjectId, Oid> = if tag_pairs.is_empty() {
            std::collections::HashMap::new()
        } else {
            tag_pairs
                .iter()
                .map(|&(tag, target)| (ObjectId::from(tag), target))
                .collect()
        };
        drop(tag_pairs);

        let mut total_rows = 0usize;
        let mut keep_pack = true;
        let mut check_entry = |flags: u8, make_id: &dyn Fn() -> Oid| -> Result<(), Error> {
            let present = (flags & SHARD_PRESENT) != 0;
            if !present {
                let required = (flags & SHARD_REQUIRED) != 0;
                let optional = !required
                    && code_to_kind(flags).is_some_and(|kind| {
                        validation
                            .filter
                            .is_some_and(|filter| filter.may_omit(kind))
                    });
                if !optional {
                    return Err(Error::Protocol(
                        "pack object points to a missing or mistyped object",
                    ));
                }
            }
            if only_wants {
                let id = make_id();
                if (flags & SHARD_REFERENCED) == 0 && !validation.wants.contains(&id) {
                    keep_pack = false;
                }
                if !present {
                    return Err(crate::Error::MissingObject(id.into()).into());
                }
            }
            Ok(())
        };
        match &self.shards {
            ShardTables::Sha1(shards) => {
                for (prefix, shard_lock) in shards.iter().enumerate() {
                    cancel.check()?;
                    let shard = shard_lock
                        .lock()
                        .map_err(|_| Error::Protocol("pack validator poisoned"))?;
                    total_rows += shard.len;
                    shard.for_each(|entry| {
                        check_entry(entry.flags, &|| {
                            let mut bytes = [0u8; 20];
                            bytes[0] = prefix as u8;
                            bytes[1..].copy_from_slice(&entry.tail);
                            Oid::Sha1(bytes)
                        })
                    })?;
                }
            }
            ShardTables::Sha256(shards) => {
                for (prefix, shard_lock) in shards.iter().enumerate() {
                    cancel.check()?;
                    let shard = shard_lock
                        .lock()
                        .map_err(|_| Error::Protocol("pack validator poisoned"))?;
                    total_rows += shard.len;
                    shard.for_each(|entry| {
                        check_entry(entry.flags, &|| {
                            let mut bytes = [0u8; 32];
                            bytes[0] = prefix as u8;
                            bytes[1..].copy_from_slice(&entry.tail);
                            Oid::Sha256(bytes)
                        })
                    })?;
                }
            }
        }

        for reference in validation.required.iter().chain(followed.iter()).copied() {
            cancel.check()?;
            let Some(id) = reference.id else {
                continue;
            };
            let mut oid = id.oid();
            let mut seen = BTreeSet::new();
            loop {
                let flags = self
                    .get_flags(oid)?
                    .filter(|&f| (f & SHARD_PRESENT) != 0)
                    .ok_or(crate::Error::MissingObject(oid.into()))?;
                let kind = code_to_kind(flags);
                if (reference.name == b"HEAD" || reference.name.starts_with(b"refs/heads/"))
                    && kind != Some(ObjectKind::Commit)
                {
                    return Err(Error::Protocol("branch reference does not name a commit"));
                }
                if kind != Some(ObjectKind::Tag) {
                    if reference.peeled.is_some_and(|target| target.oid() != oid) {
                        return Err(Error::Protocol("advertised tag peel does not match pack"));
                    }
                    break;
                }
                if !seen.insert(oid) || seen.len() > 64 {
                    return Err(Error::Protocol("tag peeling cycle or depth limit"));
                }
                let target = tag_map
                    .get(&ObjectId::from(oid))
                    .copied()
                    .ok_or(Error::Protocol("tag has no target"))?;
                oid = target;
                if !self.is_present(oid) {
                    if reference.peeled.is_some_and(|target| target.oid() != oid) {
                        return Err(Error::Protocol("advertised tag peel does not match pack"));
                    }
                    break;
                }
            }
        }

        bump(|counters| counters.rows += total_rows);
        Ok(keep_pack)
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
    reload: impl FnMut(&mut T, Oid) -> Result<Object, Error>,
) -> Result<(T, Connectivity), Error> {
    validate_with_links_inner(hash, validation, followed, cancel, false, read_pack, reload)
}

fn validate_with_links_inner<'r, T>(
    hash: HashKind,
    validation: &Validation<'_, 'r>,
    followed: &mut Vec<&'r RemoteRef>,
    cancel: &Cancellation,
    lenient_trees: bool,
    read_pack: impl FnOnce(
        &mut (dyn FnMut(Oid, ObjectKind, Edges) -> Result<(), Error> + Send),
    ) -> Result<T, Error>,
    mut reload: impl FnMut(&mut T, Oid) -> Result<Object, Error>,
) -> Result<(T, Connectivity), Error> {
    let mut graph = Connectivity::default();
    let mut parents = validation.ancestry.map(|_| Ancestry::new());
    let mut budget = 262_144usize;
    let defer = validation.common_tips.is_some()
        && validation.destination.is_some()
        && validation.filter.is_none()
        && !lenient_trees;
    let mut result = read_pack(&mut |oid, kind, edges| {
        cancel.check()?;
        if defer && kind == ObjectKind::Tree && (64..=budget).contains(&edges.len()) {
            budget -= edges.len();
            graph.deferred.insert(oid, edges);
            return graph.insert(oid, kind, Vec::new());
        }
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
    let graph = validate_graph(
        hash,
        validation,
        followed,
        cancel,
        Some(graph),
        lenient_trees,
        false,
        |id| reload(&mut result, id),
    )?;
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
    match validate_graph(
        hash,
        validation,
        &mut Vec::new(),
        cancel,
        None,
        false,
        false,
        |_| Err(Error::Protocol("unexpected received object")),
    ) {
        Ok(_) => Ok(true),
        Err(Error::Store(e)) if matches!(*e, crate::store::Error::MissingObject(_)) => Ok(false),
        Err(e) => Err(e),
    }
}

/// Fast completeness check for a private `--reference` clone backed by local
/// alternates:
/// 1. When a verified alternate `.pack`/`.idx`/`.bitmap` covers every wanted
///    tip, verify all required ref types and tag peels directly in O(refs).
/// 2. When every alternate pack is a verified non-promisor pack (valid `.idx`
///    v2 header/bounds and matching `.pack` trailer, no `.promisor` markers),
///    verify all required ref types and tag peels in O(refs) using bounded
///    positional index reads. Any tip or peeled target stored outside those
///    verified packs (loose objects) is walked completely down to packed
///    boundaries, so incomplete or damaged loose alternates still trigger
///    transfer or fail closed.
/// 3. Otherwise (e.g., promisor alternates), fall back to the full graph walk.
pub(super) fn reference_destination_complete(
    hash: HashKind,
    objects: &Anchor,
    validation: &Validation<'_, '_>,
    cancel: &Cancellation,
) -> Result<bool, Error> {
    if let Some(db) = validation.destination
        && validation.boundaries.is_empty()
        && validation.previous.is_empty()
        && validation.filter.is_none()
    {
        let mut wants: Vec<Oid> = validation.wants.iter().copied().collect();
        for reference in validation.required {
            if let Some(id) = reference.id {
                wants.push(id.oid());
            }
        }
        wants.sort_unstable();
        wants.dedup();
        let bitmap_covered =
            crate::store::alternates::bitmap_covers_all(objects, db, hash, &wants)?;
        let mut alt_packs = if bitmap_covered {
            None
        } else {
            crate::store::alternates::AlternatePackSet::open_non_promisor(objects, hash)?
        };
        if bitmap_covered || alt_packs.is_some() {
            let mut reader = ReadSession::new(db);
            let mut lookups = 0usize;
            let mut loose_roots: Vec<(Oid, Option<ObjectKind>)> = Vec::new();
            let mut checked_tips: std::collections::HashMap<ObjectId, (ObjectKind, bool)> =
                std::collections::HashMap::with_capacity(wants.len());

            let check_oid =
                |reader: &mut ReadSession<&ObjectDatabase>,
                 alt_packs: &mut Option<crate::store::alternates::AlternatePackSet>,
                 lookups: &mut usize,
                 checked_tips: &mut std::collections::HashMap<ObjectId, (ObjectKind, bool)>,
                 oid: Oid|
                 -> Result<Option<(ObjectKind, bool)>, Error> {
                    if let Some(&cached) = checked_tips.get(&ObjectId::from(oid)) {
                        return Ok(Some(cached));
                    }
                    *lookups += 1;
                    if *lookups == 4096 {
                        reader.expect_long_walk();
                    }
                    let packed_kind = match reader.packed_kind(oid)? {
                        Some(kind) => Some(kind),
                        None => match alt_packs.as_mut() {
                            Some(packs) => packs.packed_kind(oid)?,
                            None => None,
                        },
                    };
                    let result = match packed_kind {
                        Some(kind) => (kind, true),
                        None => match reader.read(oid) {
                            Ok(obj) => (obj.kind, false),
                            Err(crate::store::Error::MissingObject(_)) => return Ok(None),
                            Err(err) => return Err(err.into()),
                        },
                    };
                    checked_tips.insert(ObjectId::from(oid), result);
                    Ok(Some(result))
                };

            for reference in validation.required {
                cancel.check()?;
                let Some(id) = reference.id else {
                    continue;
                };
                let mut oid = id.oid();
                let branch =
                    reference.name == b"HEAD" || reference.name.starts_with(b"refs/heads/");
                let mut seen = BTreeSet::new();
                loop {
                    let Some((kind, packed)) = check_oid(
                        &mut reader,
                        &mut alt_packs,
                        &mut lookups,
                        &mut checked_tips,
                        oid,
                    )?
                    else {
                        return Ok(false);
                    };
                    if branch && kind != ObjectKind::Commit {
                        return Err(Error::Protocol("branch reference does not name a commit"));
                    }
                    if !packed && !bitmap_covered {
                        loose_roots.push((oid, Some(kind)));
                    }
                    if kind != ObjectKind::Tag {
                        if reference.peeled.is_some_and(|target| target.oid() != oid) {
                            return Err(Error::Protocol("advertised tag peel does not match pack"));
                        }
                        break;
                    }
                    if !seen.insert(oid) || seen.len() > 64 {
                        return Err(Error::Protocol("tag peeling cycle or depth limit"));
                    }
                    let obj = match reader.read(oid) {
                        Ok(obj) => obj,
                        Err(crate::store::Error::MissingObject(_)) => return Ok(false),
                        Err(err) => return Err(err.into()),
                    };
                    let edges = links(hash, &obj)?;
                    let Some(&(target, _)) = edges.first() else {
                        return Err(Error::Protocol("tag has no target"));
                    };
                    oid = target;
                }
            }
            for &want in &wants {
                cancel.check()?;
                let Some((kind, packed)) = check_oid(
                    &mut reader,
                    &mut alt_packs,
                    &mut lookups,
                    &mut checked_tips,
                    want,
                )?
                else {
                    return Ok(false);
                };
                if !packed && !bitmap_covered {
                    loose_roots.push((want, Some(kind)));
                }
            }

            if !loose_roots.is_empty() {
                let mut seen_loose: std::collections::HashSet<ObjectId> =
                    std::collections::HashSet::new();
                while let Some((oid, expected)) = loose_roots.pop() {
                    cancel.check()?;
                    if !seen_loose.insert(ObjectId::from(oid)) {
                        continue;
                    }
                    let packed_kind = match reader.packed_kind(oid)? {
                        Some(kind) => Some(kind),
                        None => match alt_packs.as_mut() {
                            Some(packs) => packs.packed_kind(oid)?,
                            None => None,
                        },
                    };
                    if let Some(actual) = packed_kind {
                        if expected.is_some_and(|exp| exp != actual) {
                            return Err(Error::Protocol(
                                "pack object points to a missing or mistyped object",
                            ));
                        }
                        continue;
                    }
                    let obj = match reader.read(oid) {
                        Ok(obj) => obj,
                        Err(crate::store::Error::MissingObject(_)) => return Ok(false),
                        Err(err) => return Err(err.into()),
                    };
                    if expected.is_some_and(|exp| exp != obj.kind) {
                        return Err(Error::Protocol(
                            "pack object points to a missing or mistyped object",
                        ));
                    }
                    for (target, kind) in links(hash, &obj)? {
                        if !seen_loose.contains(&ObjectId::from(target)) {
                            loose_roots.push((target, Some(kind)));
                        }
                    }
                }
            }
            return Ok(true);
        }
        crate::store::alternates::verify_pack_trailers(objects, hash)?;
    }
    match validate_graph(
        hash,
        validation,
        &mut Vec::new(),
        cancel,
        None,
        false,
        true,
        |_| Err(Error::Protocol("unexpected received object")),
    ) {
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
            // Promote in place so a reference clone retains the verified
            // bases and index pages already loaded from its alternates.
            if self.db.alternate_count() == 0 {
                self.reader = ReadSession::new(self.db);
            }
            self.reader.expect_long_walk();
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

/// Both trees have checked Git ordering. The implicit slash in the
/// comparator also keeps directory/file replacements out of the match.
pub(super) fn compare_trees(
    hash: HashKind,
    current: &Object,
    base: &Object,
    mut visit: impl FnMut(Oid, ObjectKind, Option<Oid>) -> Result<(), Error>,
) -> Result<(), Error> {
    use rgit_kernel::tree::compare;
    let previous = decode_tree(&base.data, hash)?;
    let mut prior = previous.iter().peekable();
    for entry in decode_tree(&current.data, hash)? {
        let kind = match entry.mode {
            TreeMode::Tree => ObjectKind::Tree,
            TreeMode::Gitlink => continue,
            TreeMode::File | TreeMode::Executable | TreeMode::Symlink => ObjectKind::Blob,
        };
        while prior.next_if(|old| compare(old, &entry).is_lt()).is_some() {}
        let matched = prior
            .next_if(|old| compare(old, &entry).is_eq())
            .filter(|old| old.mode != TreeMode::Gitlink)
            .map(|old| old.oid);
        visit(entry.oid, kind, matched)?;
    }
    Ok(())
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
        let Some(row) = graph.position(new) else {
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
        let deferred = graph.deferred.remove(&new);
        let mut changed = Vec::new();
        compare_trees(hash, &object, &published, |id, kind, old| {
            if old == Some(id) {
                if graph.position(id).is_some() {
                    graph.publish(id, kind)?;
                } else if deferred.is_some() {
                    bump(|work| work.published += 1);
                }
            } else {
                if deferred.is_some() {
                    changed.push((id, kind));
                }
                if kind == ObjectKind::Tree
                    && let Some(base) = old
                {
                    todo.push((id, base));
                }
            }
            Ok(())
        })?;
        if let Some(all) = deferred {
            // Replay for the cycle check decodes the whole tree, so trim
            // only when all changed directory edges fit in its cache.
            let dirs = changed
                .iter()
                .filter(|(_, k)| *k == ObjectKind::Tree)
                .count();
            if dirs <= CACHE_CHILDREN && graph.children.len() + dirs <= MAX_CACHED_EDGES {
                graph.expand_tree(new, changed)?;
            } else {
                graph.expand_tree(new, all)?;
                compare_trees(hash, &object, &published, |id, kind, old| {
                    if old == Some(id) {
                        graph.publish(id, kind)?;
                    }
                    Ok(())
                })?;
            }
        }
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn validate_graph<'r>(
    hash: HashKind,
    validation: &Validation<'_, 'r>,
    followed: &mut Vec<&'r RemoteRef>,
    cancel: &Cancellation,
    pack: Option<Connectivity>,
    lenient_trees: bool,
    reference_alternates: bool,
    mut reload: impl FnMut(Oid) -> Result<Object, Error>,
) -> Result<Connectivity, Error> {
    // Even an empty received pack must satisfy the negotiated closure.
    let received_pack = pack.is_some();
    let mut graph = pack.unwrap_or_default();
    let mut existing = validation.destination.map(|db| {
        let mut reader = ReadSession::new(db);
        if reference_alternates {
            reader.expect_long_walk();
        }
        Existing {
            db,
            reader,
            reads: 0,
            promote: !reference_alternates
                && ((received_pack && validation.common_tips.is_some())
                    || db.alternate_count() != 0),
        }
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
        && !lenient_trees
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
    for (tree, edges) in std::mem::take(&mut graph.deferred) {
        cancel.check()?;
        graph.expand_tree(tree, edges)?;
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
                if reference_alternates && node.kind == Some(ObjectKind::Blob) {
                    match reader.packed_kind(oid)? {
                        Some(ObjectKind::Blob) => {
                            bump(|counters| counters.existing_blob_checks += 1);
                            graph.insert(oid, ObjectKind::Blob, Vec::new())?;
                            continue;
                        }
                        Some(_) => {
                            return Err(Error::Protocol(
                                "pack object points to a missing or mistyped object",
                            ));
                        }
                        None => {}
                    }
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
                    && ((received_pack && validation.common_tips.is_some()) || reference_alternates)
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
                let mut edges = if lenient_trees && object.kind == ObjectKind::Tree {
                    lenient_tree_edges(hash, &object.data)?
                } else {
                    scoped_links(hash, oid, &object, validation.boundaries)?
                };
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
                .tag_target()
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
        if lenient_trees && object.kind == ObjectKind::Tree {
            lenient_tree_edges(hash, &object.data)
        } else {
            scoped_links(hash, node.id, &object, validation.boundaries)
        }
    })?;
    Ok(graph)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum FsckSeverity {
    Ignore,
    Warn,
    Error,
}

impl FsckSeverity {
    pub(crate) fn parse(value: &[u8]) -> Option<Self> {
        match value {
            b"ignore" => Some(Self::Ignore),
            b"warn" => Some(Self::Warn),
            b"error" => Some(Self::Error),
            _ => None,
        }
    }
}

/// Incoming object validation policy resolved from `fetch.fsckObjects`,
/// `transfer.fsckObjects`, and `fetch.fsck.<msg-id>`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(super) struct IncomingFsck {
    overrides: BTreeMap<Vec<u8>, FsckSeverity>,
}

impl IncomingFsck {
    /// Resolve incoming object checks using Git's precedence:
    /// `fetch.fsckObjects` overrides `transfer.fsckObjects`, and
    /// `fetch.fsck.<msg-id>` overrides per-message severity (without falling
    /// back to `fsck.<msg-id>`).
    pub(super) fn resolve<'a>(
        entries: impl Iterator<Item = &'a crate::store::config::Entry>,
    ) -> Result<Option<Self>, Error> {
        let mut fetch_enabled = None;
        let mut transfer_enabled = None;
        let mut skip_list = None;
        let mut raw_overrides = Vec::new();
        for entry in entries {
            if entry.section.as_ref() == b"fetch" && entry.subsection.is_none() {
                if entry.name == b"fsckobjects" {
                    fetch_enabled = Some(crate::store::config::boolean(entry)?);
                }
            } else if entry.section.as_ref() == b"transfer" && entry.subsection.is_none() {
                if entry.name == b"fsckobjects" {
                    transfer_enabled = Some(crate::store::config::boolean(entry)?);
                }
            } else if entry.section.as_ref() == b"fetch"
                && entry.subsection.as_deref() == Some(b"fsck")
            {
                if entry.name == b"skiplist" {
                    skip_list = entry.value.as_deref().map(<[u8]>::to_vec);
                } else {
                    raw_overrides.push((entry.name.to_ascii_lowercase(), entry.value.clone()));
                }
            }
        }
        if fetch_enabled.or(transfer_enabled) != Some(true) {
            return Ok(None);
        }
        if skip_list.as_deref().is_some_and(|v| !v.is_empty()) {
            return Err(Error::Protocol("fetch.fsck.skipList is unsupported"));
        }
        let mut overrides = BTreeMap::new();
        for (name, value) in raw_overrides {
            let severity = value
                .and_then(|v| FsckSeverity::parse(&v.to_ascii_lowercase()))
                .ok_or(Error::Protocol("invalid fetch.fsck severity"))?;
            overrides.insert(name, severity);
        }
        Ok(Some(Self { overrides }))
    }

    fn severity(&self, msg_id: &str, default: FsckSeverity) -> FsckSeverity {
        let key = msg_id.to_ascii_lowercase();
        self.overrides
            .get(key.as_bytes())
            .copied()
            .unwrap_or(default)
    }

    fn allows_zero_padded_filemode(&self) -> bool {
        self.severity("zeroPaddedFilemode", FsckSeverity::Error) != FsckSeverity::Error
    }

    fn allows_lenient_tree_modes(&self) -> bool {
        self.allows_zero_padded_filemode()
            || self.severity("badFilemode", FsckSeverity::Warn) != FsckSeverity::Error
    }

    fn report(
        &self,
        oid: Oid,
        msg_id: &'static str,
        default: FsckSeverity,
        detail: impl Into<String>,
    ) -> Result<(), Error> {
        if self.severity(msg_id, default) == FsckSeverity::Error {
            Err(crate::Error::Other(Box::new(FsckObjectError {
                id: oid.into(),
                msg_id,
                detail: detail.into(),
            }))
            .into())
        } else {
            Ok(())
        }
    }
}

#[derive(Debug)]
struct FsckObjectError {
    id: ObjectId,
    msg_id: &'static str,
    detail: String,
}

impl std::fmt::Display for FsckObjectError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "object {}: {}: {}", self.id, self.msg_id, self.detail)
    }
}

impl std::error::Error for FsckObjectError {}

#[allow(clippy::too_many_arguments)]
fn extract_links_with_fsck_bytes(
    hash: HashKind,
    oid: Oid,
    kind: ObjectKind,
    data: &[u8],
    boundaries: &Boundaries,
    fsck: Option<&IncomingFsck>,
    gitmodules: &Mutex<BTreeSet<Oid>>,
    fsck_count: &AtomicUsize,
) -> Result<Edges, Error> {
    let Some(fsck) = fsck else {
        let mut edges = links_bytes(hash, kind, data)?;
        if boundaries.contains(&oid) {
            if kind != ObjectKind::Commit {
                return Err(Error::Protocol("shallow boundary must name a commit"));
            }
            edges.retain(|(_, k)| *k != ObjectKind::Commit);
        }
        return Ok(edges);
    };
    fsck_count.fetch_add(1, Ordering::Relaxed);
    match kind {
        ObjectKind::Blob => {
            if boundaries.contains(&oid) {
                return Err(Error::Protocol("shallow boundary must name a commit"));
            }
            Ok(Vec::new())
        }
        ObjectKind::Tree => {
            if boundaries.contains(&oid) {
                return Err(Error::Protocol("shallow boundary must name a commit"));
            }
            inspect_tree_fsck(hash, oid, data, fsck, gitmodules)
        }
        ObjectKind::Commit => inspect_commit_fsck(hash, oid, data, boundaries, fsck),
        ObjectKind::Tag => {
            if boundaries.contains(&oid) {
                return Err(Error::Protocol("shallow boundary must name a commit"));
            }
            inspect_tag_fsck(hash, oid, data, fsck)
        }
    }
}

fn inspect_tree_fsck(
    hash: HashKind,
    oid: Oid,
    data: &[u8],
    fsck: &IncomingFsck,
    gitmodules: &Mutex<BTreeSet<Oid>>,
) -> Result<Edges, Error> {
    let mut audit = ModeAudit::default();
    let entries = match decode_tree_entries(data, hash, Some(&mut audit)) {
        Ok(entries) => entries,
        Err(crate::Error::Kernel(KernelError::InvalidTreeOrder)) => {
            let (msg_id, detail) = classify_tree_order_defect(data, hash);
            return Err(crate::Error::Other(Box::new(FsckObjectError {
                id: oid.into(),
                msg_id,
                detail: detail.to_owned(),
            }))
            .into());
        }
        Err(crate::Error::Kernel(KernelError::InvalidPath)) | Err(crate::Error::InvalidPath(_)) => {
            let (msg_id, detail) = classify_tree_path_defect(data, hash);
            return Err(crate::Error::Other(Box::new(FsckObjectError {
                id: oid.into(),
                msg_id,
                detail: detail.to_owned(),
            }))
            .into());
        }
        Err(crate::Error::Kernel(KernelError::InvalidTreeMode)) => {
            return Err(crate::Error::Other(Box::new(FsckObjectError {
                id: oid.into(),
                msg_id: "badFilemode",
                detail: "contains bad file modes".to_owned(),
            }))
            .into());
        }
        Err(error) => return Err(error.into()),
    };
    if audit.zero_padded {
        fsck.report(
            oid,
            "zeroPaddedFilemode",
            FsckSeverity::Error,
            "contains zero-padded file modes",
        )?;
    }
    if audit.bad_mode || audit.legacy_664 {
        fsck.report(
            oid,
            "badFilemode",
            FsckSeverity::Warn,
            "contains bad file modes",
        )?;
    }
    let mut edges = Vec::with_capacity(entries.len());
    for entry in entries {
        if entry.oid.as_bytes().iter().all(|&byte| byte == 0) {
            fsck.report(
                oid,
                "nullSha1",
                FsckSeverity::Warn,
                "contains entries pointing to null sha1",
            )?;
        }
        if entry.name.eq_ignore_ascii_case(b".gitmodules") {
            match entry.mode {
                TreeMode::Symlink => {
                    fsck.report(
                        oid,
                        "gitmodulesSymlink",
                        FsckSeverity::Error,
                        ".gitmodules is a symbolic link",
                    )?;
                }
                TreeMode::Tree => {
                    fsck.report(
                        oid,
                        "gitmodulesBlob",
                        FsckSeverity::Error,
                        "non-blob found at .gitmodules",
                    )?;
                }
                TreeMode::Gitlink => {}
                TreeMode::File | TreeMode::Executable => {
                    gitmodules
                        .lock()
                        .map_err(|_| Error::Protocol("gitmodules collector failed"))?
                        .insert(entry.oid);
                }
            }
        }
        let kind = match entry.mode {
            TreeMode::Tree => ObjectKind::Tree,
            TreeMode::Gitlink => continue,
            TreeMode::File | TreeMode::Executable | TreeMode::Symlink => ObjectKind::Blob,
        };
        edges.push((entry.oid, kind));
    }
    Ok(edges)
}

fn classify_tree_order_defect(mut rest: &[u8], hash: HashKind) -> (&'static str, &'static str) {
    let mut names = BTreeSet::new();
    let id_len = hash.byte_len();
    while !rest.is_empty() {
        let Some(space) = rest.iter().position(|&b| b == b' ') else {
            break;
        };
        let after_mode = &rest[space + 1..];
        let Some(nul) = after_mode.iter().position(|&b| b == 0) else {
            break;
        };
        let name = &after_mode[..nul];
        if !names.insert(name) {
            return ("duplicateEntries", "contains duplicate file entries");
        }
        let Some(tail) = after_mode.get(nul + 1 + id_len..) else {
            break;
        };
        rest = tail;
    }
    ("treeNotSorted", "not properly sorted")
}

fn lenient_tree_edges(hash: HashKind, data: &[u8]) -> Result<Edges, Error> {
    let mut audit = ModeAudit::default();
    Ok(decode_tree_entries(data, hash, Some(&mut audit))?
        .into_iter()
        .filter_map(|entry| {
            let kind = match entry.mode {
                TreeMode::Tree => ObjectKind::Tree,
                TreeMode::Gitlink => return None,
                TreeMode::File | TreeMode::Executable | TreeMode::Symlink => ObjectKind::Blob,
            };
            Some((entry.oid, kind))
        })
        .collect())
}

fn is_dotgit_alias(name: &[u8]) -> bool {
    let end = name.iter().rposition(|&byte| !matches!(byte, b'.' | b' '));
    let stem = &name[..end.map_or(0, |pos| pos + 1)];
    let mut folded = [0u8; 5];
    let mut length = 0usize;
    let mut offset = 0usize;
    while offset < stem.len() {
        let hfs_ignorable = matches!(
            stem[offset..].get(..3),
            Some(
                [0xe2, 0x80, 0x8c..=0x8f | 0xaa..=0xae]
                | [0xe2, 0x81, 0xaa..=0xaf]
                | [0xef, 0xbb, 0xbf],
            )
        );
        if hfs_ignorable {
            offset += 3;
            continue;
        }
        if length < folded.len() {
            folded[length] = stem[offset].to_ascii_lowercase();
            length += 1;
        } else {
            return false;
        }
        offset += 1;
    }
    (length == 4 && folded[..4] == *b".git") || (length == 5 && folded == *b"git~1")
}

fn classify_tree_path_defect(mut rest: &[u8], hash: HashKind) -> (&'static str, &'static str) {
    let id_len = hash.byte_len();
    while !rest.is_empty() {
        let Some(space) = rest.iter().position(|&b| b == b' ') else {
            break;
        };
        let after_mode = &rest[space + 1..];
        let Some(nul) = after_mode.iter().position(|&b| b == 0) else {
            break;
        };
        let name = &after_mode[..nul];
        if !native_component_ok(name) {
            if name.is_empty() {
                return ("emptyName", "empty filename in tree entry");
            }
            if name == b"." {
                return ("hasDot", "contains '.'");
            }
            if name == b".." {
                return ("hasDotdot", "contains '..'");
            }
            if name.contains(&b'/') {
                return ("fullPathname", "contains full pathnames");
            }
            if is_dotgit_alias(name) {
                return ("hasDotgit", "contains '.git'");
            }
            return ("badName", "contains invalid filename in tree entry");
        }
        let Some(tail) = after_mode.get(nul + 1 + id_len..) else {
            break;
        };
        rest = tail;
    }
    ("hasDotgit", "contains disallowed tree path")
}

fn split_fsck_headers<'a>(
    oid: Oid,
    data: &'a [u8],
    check_body_nul: bool,
    fsck: &IncomingFsck,
) -> Result<&'a [u8], Error> {
    let mut reported_header_nul = false;
    for (offset, &byte) in data.iter().enumerate() {
        if byte == 0 && !reported_header_nul {
            reported_header_nul = true;
            fsck.report(
                oid,
                "nulInHeader",
                FsckSeverity::Error,
                format!("unterminated header: NUL at offset {offset}"),
            )?;
        }
        if byte == b'\n' && data.get(offset + 1) == Some(&b'\n') {
            if check_body_nul && data[offset + 2..].contains(&0) {
                fsck.report(
                    oid,
                    "nulInCommit",
                    FsckSeverity::Error,
                    "NUL byte in the commit object body",
                )?;
            }
            return Ok(&data[..offset]);
        }
    }
    if let Some(headers) = data.strip_suffix(b"\n") {
        Ok(headers)
    } else {
        fsck.report(
            oid,
            "unterminatedHeader",
            FsckSeverity::Error,
            "unterminated header",
        )?;
        Ok(data)
    }
}

fn check_ident_fsck(oid: Oid, ident: &[u8], fsck: &IncomingFsck) -> Result<(), Error> {
    let Some(open) = ident.iter().position(|&b| b == b'<') else {
        return fsck.report(
            oid,
            "missingEmail",
            FsckSeverity::Error,
            "invalid author/committer line - missing email",
        );
    };
    if ident[..open].contains(&b'>') {
        fsck.report(
            oid,
            "badName",
            FsckSeverity::Error,
            "invalid author/committer line - bad name",
        )?;
    }
    if open == 0 || ident[open - 1] != b' ' {
        fsck.report(
            oid,
            "missingSpaceBeforeEmail",
            FsckSeverity::Error,
            "invalid author/committer line - missing space before email",
        )?;
    }
    let after_open = &ident[open + 1..];
    let Some(rel_close) = after_open.iter().position(|&b| b == b'>') else {
        return fsck.report(
            oid,
            "badEmail",
            FsckSeverity::Error,
            "invalid author/committer line - bad email",
        );
    };
    if after_open[..rel_close].contains(&b'<') {
        fsck.report(
            oid,
            "badEmail",
            FsckSeverity::Error,
            "invalid author/committer line - bad email",
        )?;
    }
    let rest = &after_open[rel_close + 1..];
    let Some(after_space) = rest.strip_prefix(b" ") else {
        return fsck.report(
            oid,
            "missingSpaceBeforeDate",
            FsckSeverity::Error,
            "invalid author/committer line - missing space before date",
        );
    };
    let Some(space) = after_space.iter().position(|&b| b == b' ') else {
        return fsck.report(
            oid,
            "badDate",
            FsckSeverity::Error,
            "invalid author/committer line - bad date",
        );
    };
    let date = &after_space[..space];
    let tz = &after_space[space + 1..];
    if date.is_empty() || !date.iter().all(u8::is_ascii_digit) {
        return fsck.report(
            oid,
            "badDate",
            FsckSeverity::Error,
            "invalid author/committer line - bad date",
        );
    }
    if date.len() > 1 && date[0] == b'0' {
        fsck.report(
            oid,
            "zeroPaddedDate",
            FsckSeverity::Error,
            "invalid author/committer line - zero-padded date",
        )?;
    }
    if std::str::from_utf8(date)
        .ok()
        .and_then(|s| s.parse::<u64>().ok())
        .is_none()
    {
        fsck.report(
            oid,
            "badDateOverflow",
            FsckSeverity::Error,
            "invalid author/committer line - date causes integer overflow",
        )?;
    }
    if !crate::log_show::valid_timezone(tz) {
        fsck.report(
            oid,
            "badTimezone",
            FsckSeverity::Error,
            "invalid author/committer line - bad time zone",
        )?;
    }
    Ok(())
}

fn inspect_commit_fsck(
    hash: HashKind,
    oid: Oid,
    data: &[u8],
    boundaries: &Boundaries,
    fsck: &IncomingFsck,
) -> Result<Edges, Error> {
    let headers = split_fsck_headers(oid, data, true, fsck)?;
    let mut lines = headers.split(|&b| b == b'\n').peekable();
    let Some(tree_hex) = lines.next().and_then(|line| line.strip_prefix(b"tree ")) else {
        return Err(crate::Error::Other(Box::new(FsckObjectError {
            id: oid.into(),
            msg_id: "missingTree",
            detail: "invalid format - expected 'tree' line".to_owned(),
        }))
        .into());
    };
    let tree_oid = wire::id(hash, tree_hex).map_err(|_| {
        Error::from(crate::Error::Other(Box::new(FsckObjectError {
            id: oid.into(),
            msg_id: "badTreeSha1",
            detail: "invalid 'tree' line format - bad sha1".to_owned(),
        })))
    })?;
    let mut edges = vec![(tree_oid, ObjectKind::Tree)];
    let shallow = boundaries.contains(&oid);
    while let Some(line) = lines.peek() {
        let Some(parent_hex) = line.strip_prefix(b"parent ") else {
            break;
        };
        lines.next();
        let parent_oid = wire::id(hash, parent_hex).map_err(|_| {
            Error::from(crate::Error::Other(Box::new(FsckObjectError {
                id: oid.into(),
                msg_id: "badParentSha1",
                detail: "invalid 'parent' line format - bad sha1".to_owned(),
            })))
        })?;
        if !shallow {
            edges.push((parent_oid, ObjectKind::Commit));
        }
    }
    match lines.peek().and_then(|line| line.strip_prefix(b"author ")) {
        Some(author) => {
            lines.next();
            check_ident_fsck(oid, author, fsck)?;
        }
        None => {
            fsck.report(
                oid,
                "missingAuthor",
                FsckSeverity::Error,
                "invalid format - expected 'author' line",
            )?;
        }
    }
    while let Some(author) = lines.peek().and_then(|line| line.strip_prefix(b"author ")) {
        lines.next();
        fsck.report(
            oid,
            "multipleAuthors",
            FsckSeverity::Error,
            "invalid format - multiple 'author' lines",
        )?;
        check_ident_fsck(oid, author, fsck)?;
    }
    match lines
        .peek()
        .and_then(|line| line.strip_prefix(b"committer "))
    {
        Some(committer) => {
            lines.next();
            check_ident_fsck(oid, committer, fsck)?;
        }
        None => {
            fsck.report(
                oid,
                "missingCommitter",
                FsckSeverity::Error,
                "invalid format - expected 'committer' line",
            )?;
        }
    }
    for line in lines {
        if line.starts_with(b" ") {
            continue;
        }
        if let Some(author) = line.strip_prefix(b"author ") {
            fsck.report(
                oid,
                "multipleAuthors",
                FsckSeverity::Error,
                "invalid format - multiple 'author' lines",
            )?;
            check_ident_fsck(oid, author, fsck)?;
        }
    }
    Ok(edges)
}

fn inspect_tag_fsck(
    hash: HashKind,
    oid: Oid,
    data: &[u8],
    fsck: &IncomingFsck,
) -> Result<Edges, Error> {
    let headers = split_fsck_headers(oid, data, false, fsck)?;
    let mut lines = headers.split(|&b| b == b'\n');
    let Some(target_hex) = lines.next().and_then(|line| line.strip_prefix(b"object ")) else {
        return Err(crate::Error::Other(Box::new(FsckObjectError {
            id: oid.into(),
            msg_id: "missingObject",
            detail: "invalid format - expected 'object' line".to_owned(),
        }))
        .into());
    };
    let target_oid = wire::id(hash, target_hex).map_err(|_| {
        Error::from(crate::Error::Other(Box::new(FsckObjectError {
            id: oid.into(),
            msg_id: "badObjectSha1",
            detail: "invalid 'object' line format - bad sha1".to_owned(),
        })))
    })?;
    let target_kind = match lines.next() {
        Some(b"type commit") => ObjectKind::Commit,
        Some(b"type tree") => ObjectKind::Tree,
        Some(b"type tag") => ObjectKind::Tag,
        Some(b"type blob") => ObjectKind::Blob,
        Some(line) if line.starts_with(b"type ") => {
            return Err(crate::Error::Other(Box::new(FsckObjectError {
                id: oid.into(),
                msg_id: "badType",
                detail: "invalid 'type' value".to_owned(),
            }))
            .into());
        }
        _ => {
            return Err(crate::Error::Other(Box::new(FsckObjectError {
                id: oid.into(),
                msg_id: "missingTypeEntry",
                detail: "invalid format - expected 'type' line".to_owned(),
            }))
            .into());
        }
    };
    let Some(tag_name) = lines
        .next()
        .and_then(|line| line.strip_prefix(b"tag "))
        .filter(|name| !name.is_empty())
    else {
        return Err(crate::Error::Other(Box::new(FsckObjectError {
            id: oid.into(),
            msg_id: "missingTagEntry",
            detail: "invalid format - expected 'tag' line".to_owned(),
        }))
        .into());
    };
    if validate_refname(&[b"refs/tags/", tag_name].concat()).is_err() {
        fsck.report(
            oid,
            "badTagName",
            FsckSeverity::Warn,
            format!("invalid 'tag' name: {}", crate::BStr::new(tag_name)),
        )?;
    }
    match lines.next().and_then(|line| line.strip_prefix(b"tagger ")) {
        Some(tagger) => check_ident_fsck(oid, tagger, fsck)?,
        None => {
            fsck.report(
                oid,
                "missingTaggerEntry",
                FsckSeverity::Warn,
                "invalid format - expected 'tagger' line",
            )?;
        }
    }
    Ok(vec![(target_oid, target_kind)])
}

fn validate_gitmodules_blobs(
    fsck: &IncomingFsck,
    ids: &BTreeSet<Oid>,
    is_received: impl Fn(Oid) -> bool,
    validation: &Validation<'_, '_>,
    cancel: &Cancellation,
    mut reload: impl FnMut(Oid) -> Result<Object, Error>,
) -> Result<(), Error> {
    if ids.is_empty() {
        return Ok(());
    }
    let may_omit_blob = validation
        .filter
        .is_some_and(|filter| filter.may_omit(ObjectKind::Blob));
    let mut reader = validation.destination.map(ReadSession::new);
    for &oid in ids {
        cancel.check()?;
        let object = if is_received(oid) {
            reload(oid)?
        } else if let Some(reader) = &mut reader {
            match reader.read(oid) {
                Ok(object) => object,
                Err(crate::store::Error::MissingObject(missing))
                    if missing == oid && may_omit_blob =>
                {
                    continue;
                }
                Err(error) => return Err(error.into()),
            }
        } else if may_omit_blob {
            continue;
        } else {
            return Err(crate::Error::MissingObject(oid.into()).into());
        };
        if object.kind != ObjectKind::Blob {
            fsck.report(
                oid,
                "gitmodulesBlob",
                FsckSeverity::Error,
                "non-blob found at .gitmodules",
            )?;
            continue;
        }
        check_gitmodules_blob_fsck(fsck, oid, &object.data)?;
    }
    Ok(())
}

fn check_gitmodules_blob_fsck(fsck: &IncomingFsck, oid: Oid, data: &[u8]) -> Result<(), Error> {
    let Ok(config) = Config::parse(data.to_vec()) else {
        return fsck.report(
            oid,
            "gitmodulesParse",
            FsckSeverity::Warn,
            "could not parse gitmodules blob",
        );
    };
    for entry in config.entries() {
        if entry.section.as_ref() != b"submodule" {
            continue;
        }
        let Some(name) = entry.subsection.as_deref() else {
            continue;
        };
        if !valid_gitmodules_name(name) {
            fsck.report(
                oid,
                "gitmodulesName",
                FsckSeverity::Error,
                format!("disallowed submodule name: {}", crate::BStr::new(name)),
            )?;
        }
        let Some(value) = entry.value.as_deref() else {
            continue;
        };
        match entry.name.as_slice() {
            b"url" if !valid_gitmodules_url(value) => {
                fsck.report(
                    oid,
                    "gitmodulesUrl",
                    FsckSeverity::Error,
                    format!("disallowed submodule url: {}", crate::BStr::new(value)),
                )?;
            }
            b"path" if value.starts_with(b"-") => {
                fsck.report(
                    oid,
                    "gitmodulesPath",
                    FsckSeverity::Error,
                    format!("disallowed submodule path: {}", crate::BStr::new(value)),
                )?;
            }
            b"update" if value.starts_with(b"!") => {
                fsck.report(
                    oid,
                    "gitmodulesUpdate",
                    FsckSeverity::Error,
                    format!(
                        "disallowed submodule update setting: {}",
                        crate::BStr::new(value)
                    ),
                )?;
            }
            _ => {}
        }
    }
    Ok(())
}

fn valid_gitmodules_name(name: &[u8]) -> bool {
    !name.is_empty()
        && !name
            .split(|&byte| byte == b'/' || byte == b'\\')
            .any(|part| part == b"..")
}

fn valid_gitmodules_url(url: &[u8]) -> bool {
    if url.starts_with(b"-") {
        return false;
    }
    let decoded_by_transport = url.starts_with(b"./")
        || url.starts_with(b"../")
        || [b"http://".as_slice(), b"https://", b"ftp://", b"ftps://"]
            .iter()
            .any(|scheme| {
                url.get(..scheme.len())
                    .is_some_and(|prefix| prefix.eq_ignore_ascii_case(scheme))
            });
    !decoded_by_transport || !percent_decode_url(url).contains(&b'\n')
}

fn percent_decode_url(text: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(text.len());
    let mut index = 0;
    while index < text.len() {
        let digit = |offset: usize| {
            text.get(index + offset)
                .and_then(|&byte| char::from(byte).to_digit(16))
        };
        if text[index] == b'%'
            && let (Some(high), Some(low)) = (digit(1), digit(2))
        {
            out.push(u8::try_from(high * 16 + low).unwrap_or_default());
            index += 3;
        } else {
            out.push(text[index]);
            index += 1;
        }
    }
    out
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
    fn connectivity_rehash_and_hot_bucket_collisions_preserve_identity() -> Result<(), Error> {
        for hash in [HashKind::Sha1, HashKind::Sha256] {
            let mut graph = Connectivity::default();
            let mut ids = Vec::new();
            for i in 0..8192u32 {
                let mut bytes = [0; 32];
                bytes[4..8].copy_from_slice(&i.to_be_bytes());
                let id =
                    Oid::from_bytes(hash, &bytes[..hash.byte_len()]).map_err(crate::Error::from)?;
                assert_eq!(graph.intern(id, Some(ObjectKind::Tree))?, i);
                ids.push(id);
            }
            for (row, id) in ids.into_iter().enumerate().rev() {
                assert_eq!(graph.position(id), Some(row as u32));
                assert_eq!(graph.intern(id, Some(ObjectKind::Tree))?, row as u32);
                assert!(graph.intern(id, Some(ObjectKind::Blob)).is_err());
            }
        }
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

#[cfg(test)]
mod incoming_fsck_audit {
    use super::*;
    use crate::{
        store::loose::checksum,
        write::{InitOptions, ObjectFormat, object::compress_at},
    };

    fn oid_for(hash: HashKind, kind: &str, bytes: &[u8]) -> Result<Oid, Error> {
        let header = format!("{kind} {}\0", bytes.len());
        Ok(checksum(hash, header.as_bytes().chain(bytes))?)
    }

    fn build_pack(hash: HashKind, objects: &[(ObjectKind, &[u8])]) -> Result<Vec<u8>, Error> {
        let mut out = b"PACK\0\0\0\x02".to_vec();
        out.extend_from_slice(&(objects.len() as u32).to_be_bytes());
        for &(kind, bytes) in objects {
            let tag: u8 = match kind {
                ObjectKind::Commit => 1,
                ObjectKind::Tree => 2,
                ObjectKind::Blob => 3,
                ObjectKind::Tag => 4,
            };
            let mut size = bytes.len();
            let mut head = (tag << 4) | ((size & 0x0f) as u8);
            size >>= 4;
            while size > 0 {
                out.push(head | 0x80);
                head = (size & 0x7f) as u8;
                size >>= 7;
            }
            out.push(head);
            compress_at(&mut out, &[], bytes, 1)?;
        }
        let digest = checksum(hash, out.as_slice())?;
        out.extend_from_slice(digest.as_bytes());
        Ok(out)
    }

    fn validate_pack_fsck(
        hash: HashKind,
        objects: &[(ObjectKind, &[u8])],
        want: Oid,
        fsck: &IncomingFsck,
    ) -> Result<(), Error> {
        let temp = tempfile::tempdir()?;
        let format = match hash {
            HashKind::Sha1 => ObjectFormat::Sha1,
            HashKind::Sha256 => ObjectFormat::Sha256,
        };
        let repo = crate::write::init(
            temp.path(),
            &InitOptions {
                object_format: format,
                ..Default::default()
            },
        )?;
        let root = preflight(&repo)?;
        let raw = build_pack(hash, objects)?;
        let result = {
            let q = Quarantine::new(&root)?;
            q.create_pack()?.write_all(&raw)?;
            let wants = BTreeSet::from([want]);
            let empty = BTreeSet::new();
            q.validate_with_fsck(
                hash,
                Validation {
                    required: &[],
                    optional: &[],
                    boundaries: &empty,
                    previous: &empty,
                    destination: None,
                    filter: None,
                    follow_seed_tags: false,
                    common_tips: None,
                    wants: &wants,
                    ancestry: None,
                },
                &Cancellation::default(),
                Some(fsck),
            )
            .map(drop)
        };
        // Quarantine drop must leave zero published packs and zero staging dirs.
        assert!(root.read_dir(b"pack")?.is_empty());
        assert!(
            !root
                .read_dir(b"")?
                .into_iter()
                .any(|(name, _)| name.starts_with(b".rgit-quarantine-"))
        );
        result
    }

    fn parse_cfg(text: &str) -> Result<Option<IncomingFsck>, Error> {
        let cfg = Config::parse(text.as_bytes().to_vec())?;
        IncomingFsck::resolve(cfg.entries().iter())
    }

    #[test]
    fn incoming_fsck_config_precedence_and_severity_matrix() -> Result<(), Error> {
        assert!(parse_cfg("")?.is_none());
        assert!(parse_cfg("[transfer]\n\tfsckObjects = false\n")?.is_none());
        assert!(parse_cfg("[transfer]\n\tfsckObjects = true\n")?.is_some());
        assert!(parse_cfg("[fetch]\n\tfsckObjects = true\n")?.is_some());
        // fetch.fsckObjects overrides transfer.fsckObjects in both directions.
        assert!(
            parse_cfg("[transfer]\n\tfsckObjects = true\n[fetch]\n\tfsckObjects = false\n")?
                .is_none()
        );
        assert!(
            parse_cfg("[transfer]\n\tfsckObjects = false\n[fetch]\n\tfsckObjects = true\n")?
                .is_some()
        );
        // fsck.<msg-id> does not bleed into fetch.fsck.<msg-id>.
        let policy = parse_cfg(
            "[fetch]\n\tfsckObjects = true\n[fsck]\n\tmissingEmail = ignore\n[fetch \"fsck\"]\n\tgitmodulesName = warn\n\tzeroPaddedFilemode = IGNORE\n\tbadFilemode = error\n",
        )?
        .ok_or(Error::Protocol("expected enabled policy"))?;
        assert_eq!(
            policy.severity("missingEmail", FsckSeverity::Error),
            FsckSeverity::Error
        );
        assert_eq!(
            policy.severity("gitmodulesName", FsckSeverity::Error),
            FsckSeverity::Warn
        );
        assert_eq!(
            policy.severity("zeroPaddedFilemode", FsckSeverity::Error),
            FsckSeverity::Ignore
        );
        assert_eq!(
            policy.severity("badFilemode", FsckSeverity::Warn),
            FsckSeverity::Error
        );
        // fetch.fsck.skipList refuses fail-closed when non-empty.
        assert!(
            parse_cfg("[fetch]\n\tfsckObjects = true\n[fetch \"fsck\"]\n\tskipList = /tmp/skip\n")
                .is_err()
        );
        // Empty skipList is accepted as unset.
        assert!(
            parse_cfg("[fetch]\n\tfsckObjects = true\n[fetch \"fsck\"]\n\tskipList =\n")?.is_some()
        );
        // Invalid severity refuses fail-closed.
        assert!(
            parse_cfg("[fetch]\n\tfsckObjects = true\n[fetch \"fsck\"]\n\tmissingEmail = bogus\n")
                .is_err()
        );
        Ok(())
    }

    #[test]
    fn incoming_fsck_dst_adversarial_corpus_leaves_zero_published_state() -> Result<(), Error> {
        let strict = IncomingFsck::default();
        for hash in [HashKind::Sha1, HashKind::Sha256] {
            let blob = b"hello\n";
            let blob_oid = oid_for(hash, "blob", blob)?;
            let mut valid_tree = b"100644 a\0".to_vec();
            valid_tree.extend_from_slice(blob_oid.as_bytes());
            let valid_tree_oid = oid_for(hash, "tree", &valid_tree)?;
            let valid_tree_hex = ObjectId::from(valid_tree_oid).to_string();
            let valid_commit = format!(
                "tree {valid_tree_hex}\nauthor A <a@b.c> 1700000000 +0000\ncommitter A <a@b.c> 1700000000 +0000\n\nok\n"
            );
            let valid_commit_oid = oid_for(hash, "commit", valid_commit.as_bytes())?;
            let valid_commit_hex = ObjectId::from(valid_commit_oid).to_string();

            // Healthy pack passes cleanly.
            validate_pack_fsck(
                hash,
                &[
                    (ObjectKind::Commit, valid_commit.as_bytes()),
                    (ObjectKind::Tree, &valid_tree),
                    (ObjectKind::Blob, blob),
                ],
                valid_commit_oid,
                &strict,
            )?;

            // Commit adversarial corpus.
            for (expected_id, body) in [
                (
                    "missingEmail",
                    format!(
                        "tree {valid_tree_hex}\nauthor A a@b.c 1700000000 +0000\ncommitter A <a@b.c> 1700000000 +0000\n\nm\n"
                    ),
                ),
                (
                    "missingSpaceBeforeEmail",
                    format!(
                        "tree {valid_tree_hex}\nauthor A<a@b.c> 1700000000 +0000\ncommitter A <a@b.c> 1700000000 +0000\n\nm\n"
                    ),
                ),
                (
                    "badEmail",
                    format!(
                        "tree {valid_tree_hex}\nauthor A <a<b@c> 1700000000 +0000\ncommitter A <a@b.c> 1700000000 +0000\n\nm\n"
                    ),
                ),
                (
                    "missingSpaceBeforeDate",
                    format!(
                        "tree {valid_tree_hex}\nauthor A <a@b.c>1700000000 +0000\ncommitter A <a@b.c> 1700000000 +0000\n\nm\n"
                    ),
                ),
                (
                    "badDate",
                    format!(
                        "tree {valid_tree_hex}\nauthor A <a@b.c> -5 +0000\ncommitter A <a@b.c> 1700000000 +0000\n\nm\n"
                    ),
                ),
                (
                    "zeroPaddedDate",
                    format!(
                        "tree {valid_tree_hex}\nauthor A <a@b.c> 01700000000 +0000\ncommitter A <a@b.c> 1700000000 +0000\n\nm\n"
                    ),
                ),
                (
                    "badDateOverflow",
                    format!(
                        "tree {valid_tree_hex}\nauthor A <a@b.c> 99999999999999999999999 +0000\ncommitter A <a@b.c> 1700000000 +0000\n\nm\n"
                    ),
                ),
                (
                    "badTimezone",
                    format!(
                        "tree {valid_tree_hex}\nauthor A <a@b.c> 1700000000 +000\ncommitter A <a@b.c> 1700000000 +0000\n\nm\n"
                    ),
                ),
                (
                    "multipleAuthors",
                    format!(
                        "tree {valid_tree_hex}\nauthor A <a@b.c> 1700000000 +0000\nauthor B <b@b.c> 1700000000 +0000\ncommitter A <a@b.c> 1700000000 +0000\n\nm\n"
                    ),
                ),
                (
                    "missingCommitter",
                    format!("tree {valid_tree_hex}\nauthor A <a@b.c> 1700000000 +0000\n\nm\n"),
                ),
                (
                    "nulInHeader",
                    format!(
                        "tree {valid_tree_hex}\nauthor A <a@b.c> 1700000000 +0000\ncommitter A <a@b.c> 1700000000 +0000\nx\0y\n\nm\n"
                    ),
                ),
                (
                    "unterminatedHeader",
                    format!(
                        "tree {valid_tree_hex}\nauthor A <a@b.c> 1700000000 +0000\ncommitter A <a@b.c> 1700000000 +0000"
                    ),
                ),
                (
                    "nulInCommit",
                    format!(
                        "tree {valid_tree_hex}\nauthor A <a@b.c> 1700000000 +0000\ncommitter A <a@b.c> 1700000000 +0000\n\nhi\0bye\n"
                    ),
                ),
            ] {
                let cid = oid_for(hash, "commit", body.as_bytes())?;
                let err = validate_pack_fsck(
                    hash,
                    &[
                        (ObjectKind::Commit, body.as_bytes()),
                        (ObjectKind::Tree, &valid_tree),
                        (ObjectKind::Blob, blob),
                    ],
                    cid,
                    &strict,
                )
                .err()
                .ok_or(Error::Protocol("expected commit fsck failure"))?;
                assert!(
                    err.to_string().contains(expected_id),
                    "hash={hash:?} expected={expected_id} got={err}"
                );
                // Ignoring that exact msg-id admits the object.
                let ignore = parse_cfg(&format!(
                    "[fetch]\n\tfsckObjects = true\n[fetch \"fsck\"]\n\t{expected_id} = ignore\n"
                ))?
                .ok_or(Error::Protocol("expected policy"))?;
                validate_pack_fsck(
                    hash,
                    &[
                        (ObjectKind::Commit, body.as_bytes()),
                        (ObjectKind::Tree, &valid_tree),
                        (ObjectKind::Blob, blob),
                    ],
                    cid,
                    &ignore,
                )?;
            }

            // Tree adversarial corpus.
            let mk_entry = |mode: &[u8], name: &[u8], id: Oid| -> Vec<u8> {
                [mode, b" ", name, b"\0", id.as_bytes()].concat()
            };
            let zero_padded = mk_entry(b"0100644", b"a", blob_oid);
            let legacy_664 = mk_entry(b"100664", b"a", blob_oid);
            let unsorted = [
                mk_entry(b"100644", b"b", blob_oid),
                mk_entry(b"100644", b"a", blob_oid),
            ]
            .concat();
            let dup = [
                mk_entry(b"100644", b"a", blob_oid),
                mk_entry(b"100644", b"a", blob_oid),
            ]
            .concat();
            let dotgit = mk_entry(b"100644", b".git", blob_oid);
            let gm_symlink = mk_entry(b"120000", b".gitmodules", blob_oid);
            let gm_tree = mk_entry(b"40000", b".gitmodules", valid_tree_oid);
            for (expected_id, tree_bytes, include_sub) in [
                ("zeroPaddedFilemode", zero_padded.as_slice(), false),
                ("treeNotSorted", unsorted.as_slice(), false),
                ("duplicateEntries", dup.as_slice(), false),
                ("hasDotgit", dotgit.as_slice(), false),
                ("gitmodulesSymlink", gm_symlink.as_slice(), false),
                ("gitmodulesBlob", gm_tree.as_slice(), true),
            ] {
                let tid = oid_for(hash, "tree", tree_bytes)?;
                let commit = format!(
                    "tree {}\nauthor A <a@b.c> 1700000000 +0000\ncommitter A <a@b.c> 1700000000 +0000\n\nt\n",
                    ObjectId::from(tid)
                );
                let cid = oid_for(hash, "commit", commit.as_bytes())?;
                let mut objs = vec![
                    (ObjectKind::Commit, commit.as_bytes()),
                    (ObjectKind::Tree, tree_bytes),
                    (ObjectKind::Blob, blob),
                ];
                if include_sub {
                    objs.push((ObjectKind::Tree, valid_tree.as_slice()));
                }
                let err = validate_pack_fsck(hash, &objs, cid, &strict)
                    .err()
                    .ok_or(Error::Protocol("expected tree fsck failure"))?;
                assert!(
                    err.to_string().contains(expected_id),
                    "hash={hash:?} expected={expected_id} got={err}"
                );
            }
            // Legacy 100664 warns by default, errors with fetch.fsck.badFilemode=error.
            let legacy_tid = oid_for(hash, "tree", &legacy_664)?;
            let legacy_commit = format!(
                "tree {}\nauthor A <a@b.c> 1700000000 +0000\ncommitter A <a@b.c> 1700000000 +0000\n\nl\n",
                ObjectId::from(legacy_tid)
            );
            let legacy_cid = oid_for(hash, "commit", legacy_commit.as_bytes())?;
            validate_pack_fsck(
                hash,
                &[
                    (ObjectKind::Commit, legacy_commit.as_bytes()),
                    (ObjectKind::Tree, &legacy_664),
                    (ObjectKind::Blob, blob),
                ],
                legacy_cid,
                &strict,
            )?;
            let err_bad_mode = parse_cfg(
                "[fetch]\n\tfsckObjects = true\n[fetch \"fsck\"]\n\tbadFilemode = error\n",
            )?
            .ok_or(Error::Protocol("expected policy"))?;
            let err = validate_pack_fsck(
                hash,
                &[
                    (ObjectKind::Commit, legacy_commit.as_bytes()),
                    (ObjectKind::Tree, &legacy_664),
                    (ObjectKind::Blob, blob),
                ],
                legacy_cid,
                &err_bad_mode,
            )
            .err()
            .ok_or(Error::Protocol("expected badFilemode error"))?;
            assert!(err.to_string().contains("badFilemode"), "{err}");

            // Tag adversarial corpus (warn vs error).
            let missing_tagger =
                format!("object {valid_commit_hex}\ntype commit\ntag v1\n\nno tagger\n");
            let mt_oid = oid_for(hash, "tag", missing_tagger.as_bytes())?;
            validate_pack_fsck(
                hash,
                &[
                    (ObjectKind::Tag, missing_tagger.as_bytes()),
                    (ObjectKind::Commit, valid_commit.as_bytes()),
                    (ObjectKind::Tree, &valid_tree),
                    (ObjectKind::Blob, blob),
                ],
                mt_oid,
                &strict,
            )?;
            let bad_tagger = format!(
                "object {valid_commit_hex}\ntype commit\ntag v1\ntagger A <a@b.c> -1 +0000\n\nbad\n"
            );
            let bt_oid = oid_for(hash, "tag", bad_tagger.as_bytes())?;
            let err = validate_pack_fsck(
                hash,
                &[
                    (ObjectKind::Tag, bad_tagger.as_bytes()),
                    (ObjectKind::Commit, valid_commit.as_bytes()),
                    (ObjectKind::Tree, &valid_tree),
                    (ObjectKind::Blob, blob),
                ],
                bt_oid,
                &strict,
            )
            .err()
            .ok_or(Error::Protocol("expected badDate on tagger"))?;
            assert!(err.to_string().contains("badDate"), "{err}");

            // .gitmodules blob-before-tree AND tree-before-blob ordering!
            for (expected_id, gm_body) in [
                (
                    "gitmodulesName",
                    b"[submodule \"../evil\"]\n\tpath = a\n".as_slice(),
                ),
                ("gitmodulesPath", b"[submodule \"s\"]\n\tpath = -evil\n"),
                (
                    "gitmodulesUrl",
                    b"[submodule \"s\"]\n\turl = https://h/%0a\n",
                ),
                ("gitmodulesUpdate", b"[submodule \"s\"]\n\tupdate = !sh\n"),
            ] {
                let gm_oid = oid_for(hash, "blob", gm_body)?;
                let tree = mk_entry(b"100644", b".GITMODULES", gm_oid);
                let tid = oid_for(hash, "tree", &tree)?;
                let commit = format!(
                    "tree {}\nauthor A <a@b.c> 1700000000 +0000\ncommitter A <a@b.c> 1700000000 +0000\n\ngm\n",
                    ObjectId::from(tid)
                );
                let cid = oid_for(hash, "commit", commit.as_bytes())?;
                for blob_first in [false, true] {
                    let objs = if blob_first {
                        vec![
                            (ObjectKind::Blob, gm_body),
                            (ObjectKind::Commit, commit.as_bytes()),
                            (ObjectKind::Tree, tree.as_slice()),
                        ]
                    } else {
                        vec![
                            (ObjectKind::Commit, commit.as_bytes()),
                            (ObjectKind::Tree, tree.as_slice()),
                            (ObjectKind::Blob, gm_body),
                        ]
                    };
                    let err = validate_pack_fsck(hash, &objs, cid, &strict)
                        .err()
                        .ok_or(Error::Protocol("expected gitmodules failure"))?;
                    assert!(
                        err.to_string().contains(expected_id),
                        "blob_first={blob_first} expected={expected_id} got={err}"
                    );
                }
            }
        }
        Ok(())
    }

    #[test]
    fn incoming_fsck_seeded_mbt_oracle() -> Result<(), Error> {
        let runs: u64 = std::env::var("RGIT_MBT_RUNS")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(48);
        let mut accepted = 0usize;
        let mut rejected = 0usize;
        for seed in 1..=runs {
            let mut state = seed.wrapping_mul(0x9e37_79b9_7f4a_7c15);
            let mut next = || -> u64 {
                state = state.wrapping_add(0x9e37_79b9_7f4a_7c15);
                let mut z = state;
                z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
                z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
                z ^ (z >> 31)
            };
            let hash = if next() & 1 == 0 {
                HashKind::Sha1
            } else {
                HashKind::Sha256
            };
            // Pick one defect class (0 = clean, 1..=6 = defect with msg-id)
            let defect_kind = (next() % 7) as usize;
            let override_mode = (next() % 4) as usize; // 0=none, 1=ignore, 2=warn, 3=error
            let (msg_id, default_err) = match defect_kind {
                0 => ("", false),
                1 => ("missingEmail", true),
                2 => ("badTimezone", true),
                3 => ("zeroPaddedDate", true),
                4 => ("gitmodulesName", true),
                5 => ("gitmodulesUrl", true),
                _ => ("gitmodulesParse", false),
            };
            let mut cfg = String::from("[fetch]\n\tfsckObjects = true\n");
            if !msg_id.is_empty() && override_mode != 0 {
                let sev = match override_mode {
                    1 => "ignore",
                    2 => "warn",
                    _ => "error",
                };
                cfg.push_str(&format!("[fetch \"fsck\"]\n\t{msg_id} = {sev}\n"));
            }
            let expected_accept = match (defect_kind, override_mode) {
                (0, _) => true,
                (_, 1 | 2) => true,
                (_, 3) => false,
                (_, 0) => !default_err,
                _ => unreachable!(),
            };
            let fsck = parse_cfg(&cfg)?.ok_or(Error::Protocol("expected fsck"))?;
            let (gm_bytes, author_line): (&[u8], &str) = match defect_kind {
                1 => (
                    b"[submodule \"ok\"]\n\tpath = a\n",
                    "A a@b.c 1700000000 +0000",
                ),
                2 => (
                    b"[submodule \"ok\"]\n\tpath = a\n",
                    "A <a@b.c> 1700000000 +badz",
                ),
                3 => (
                    b"[submodule \"ok\"]\n\tpath = a\n",
                    "A <a@b.c> 01700000000 +0000",
                ),
                4 => (
                    b"[submodule \"../bad\"]\n\tpath = a\n",
                    "A <a@b.c> 1700000000 +0000",
                ),
                5 => (
                    b"[submodule \"s\"]\n\turl = -evil\n",
                    "A <a@b.c> 1700000000 +0000",
                ),
                6 => (b"[submodule \"broken\"\n", "A <a@b.c> 1700000000 +0000"),
                _ => (
                    b"[submodule \"ok\"]\n\tpath = a\n\turl = https://e.invalid/a\n",
                    "A <a@b.c> 1700000000 +0000",
                ),
            };
            let gm_oid = oid_for(hash, "blob", gm_bytes)?;
            let mut tree = b"100644 .gitmodules\0".to_vec();
            tree.extend_from_slice(gm_oid.as_bytes());
            let tid = oid_for(hash, "tree", &tree)?;
            let commit = format!(
                "tree {}\nauthor {author_line}\ncommitter A <a@b.c> 1700000000 +0000\n\nseed {seed}\n",
                ObjectId::from(tid)
            );
            let cid = oid_for(hash, "commit", commit.as_bytes())?;
            let res = validate_pack_fsck(
                hash,
                &[
                    (ObjectKind::Commit, commit.as_bytes()),
                    (ObjectKind::Tree, &tree),
                    (ObjectKind::Blob, gm_bytes),
                ],
                cid,
                &fsck,
            );
            assert_eq!(
                res.is_ok(),
                expected_accept,
                "seed={seed} hash={hash:?} defect={defect_kind} override={override_mode} res={res:?}"
            );
            if res.is_ok() {
                accepted += 1;
            } else {
                rejected += 1;
            }
        }
        assert!(accepted >= 10 && rejected >= 10, "{accepted} {rejected}");
        Ok(())
    }

    #[test]
    fn incoming_fsck_scaling_linear_work_and_zero_rehash() -> Result<(), Error> {
        let strict = IncomingFsck::default();
        let measure = |n: usize| -> Result<ValidationCounters, Error> {
            let mut blobs = Vec::with_capacity(n);
            let mut tree = Vec::new();
            for i in 0..n {
                let data = format!("payload-{i:06}\n").into_bytes();
                let oid = oid_for(HashKind::Sha1, "blob", &data)?;
                tree.extend_from_slice(format!("100644 f{i:06}\0").as_bytes());
                tree.extend_from_slice(oid.as_bytes());
                blobs.push(data);
            }
            let tid = oid_for(HashKind::Sha1, "tree", &tree)?;
            let commit = format!(
                "tree {}\nauthor A <a@b.c> 1700000000 +0000\ncommitter A <a@b.c> 1700000000 +0000\n\nscale {n}\n",
                ObjectId::from(tid)
            );
            let cid = oid_for(HashKind::Sha1, "commit", commit.as_bytes())?;
            let mut objs: Vec<(ObjectKind, &[u8])> = Vec::with_capacity(n + 2);
            objs.push((ObjectKind::Commit, commit.as_bytes()));
            objs.push((ObjectKind::Tree, &tree));
            for b in &blobs {
                objs.push((ObjectKind::Blob, b.as_slice()));
            }
            reset_validation_counters();
            validate_pack_fsck(HashKind::Sha1, &objs, cid, &strict)?;
            Ok(validation_counters())
        };
        let c10 = measure(10)?;
        let c20 = measure(20)?;
        let c40 = measure(40)?;
        let c100 = measure(100)?;
        // Every incoming object is inspected strictly once (n blobs + 1 tree + 1 commit).
        assert_eq!(c10.fsck_objects, 12);
        assert_eq!(c20.fsck_objects, 22);
        assert_eq!(c40.fsck_objects, 42);
        assert_eq!(c100.fsck_objects, 102);
        assert_eq!(c10.fsck_gitmodules, 0);
        assert_eq!(c100.fsck_gitmodules, 0);
        crate::tenfold_budget(
            "incoming fsck objects",
            c10.fsck_objects,
            c100.fsck_objects,
            12,
        );
        Ok(())
    }

    #[test]
    fn incoming_fsck_review_regressions() -> Result<(), Error> {
        let hash = HashKind::Sha1;
        let blob_oid = oid_for(hash, "blob", b"x\n")?;
        let mut empty_tree = Vec::new();
        let empty_tree_oid = oid_for(hash, "tree", &empty_tree)?;
        empty_tree.clear();

        // 1. classify_tree_path_defect detects .git aliases with trailing dots/spaces,
        // HFS-ignorable sequences, and Unix native names preceding .git.
        for alias in [
            b".git.".as_slice(),
            b".git ".as_slice(),
            b".GIT.. ".as_slice(),
            b".\xe2\x80\x8cgit".as_slice(),
            b"git~1.".as_slice(),
        ] {
            let mut tree = Vec::new();
            tree.extend_from_slice(b"100644 ");
            tree.extend_from_slice(alias);
            tree.push(0);
            tree.extend_from_slice(blob_oid.as_bytes());
            assert_eq!(
                classify_tree_path_defect(&tree, hash).0,
                "hasDotgit",
                "alias={alias:?}"
            );
        }
        #[cfg(unix)]
        {
            let mut tree = Vec::new();
            tree.extend_from_slice(b"100644 .git\0");
            tree.extend_from_slice(blob_oid.as_bytes());
            // Put valid Unix name `a:b` BEFORE `.git` to ensure it does not short-circuit.
            let mut tree_prefix = Vec::new();
            tree_prefix.extend_from_slice(b"100644 a:b\0");
            tree_prefix.extend_from_slice(blob_oid.as_bytes());
            tree_prefix.extend_from_slice(&tree);
            assert_eq!(classify_tree_path_defect(&tree_prefix, hash).0, "hasDotgit");
        }

        // 2. Ignoring nulInHeader does not truncate commit headers, does not drop parent
        // links, and still enforces nulInCommit on the body.
        let parent_commit = format!(
            "tree {}\nauthor A <a@b.c> 1700000000 +0000\ncommitter A <a@b.c> 1700000000 +0000\n\nparent\n",
            ObjectId::from(empty_tree_oid)
        );
        let parent_oid = oid_for(hash, "commit", parent_commit.as_bytes())?;
        let mut child_with_body_nul = format!(
            "tree {}\nparent {}\nauthor A\0B <a@b.c> 1700000000 +0000\ncommitter A <a@b.c> 1700000000 +0000\n\nmsg",
            ObjectId::from(empty_tree_oid),
            ObjectId::from(parent_oid)
        )
        .into_bytes();
        child_with_body_nul.push(0);
        child_with_body_nul.extend_from_slice(b"tail\n");
        let child_body_nul_oid = oid_for(hash, "commit", &child_with_body_nul)?;

        let ignore_nul_header =
            parse_cfg("[fetch]\n\tfsckObjects = true\n[fetch \"fsck\"]\n\tnulInHeader = ignore\n")?
                .ok_or(Error::Protocol("expected fsck enabled"))?;
        let Err(body_err) = validate_pack_fsck(
            hash,
            &[
                (ObjectKind::Commit, &child_with_body_nul),
                (ObjectKind::Commit, parent_commit.as_bytes()),
                (ObjectKind::Tree, b""),
            ],
            child_body_nul_oid,
            &ignore_nul_header,
        ) else {
            return Err(Error::Protocol("expected nulInCommit rejection"));
        };
        assert!(
            body_err.to_string().contains("nulInCommit"),
            "expected nulInCommit after ignored nulInHeader, got {body_err}"
        );

        let mut child_clean_body = format!(
            "tree {}\nparent {}\nauthor A\0B <a@b.c> 1700000000 +0000\ncommitter A <a@b.c> 1700000000 +0000\n\nok\n",
            ObjectId::from(empty_tree_oid),
            ObjectId::from(parent_oid)
        )
        .into_bytes();
        let child_clean_oid = oid_for(hash, "commit", &child_clean_body)?;
        // Missing parent MUST still be rejected even with nulInHeader=ignore!
        assert!(
            validate_pack_fsck(
                hash,
                &[
                    (ObjectKind::Commit, &child_clean_body),
                    (ObjectKind::Tree, b""),
                ],
                child_clean_oid,
                &ignore_nul_header,
            )
            .is_err(),
            "missing parent link must not be dropped when nulInHeader is ignored"
        );
        // With parent present, commit validates cleanly (no false missingAuthor/missingCommitter).
        validate_pack_fsck(
            hash,
            &[
                (ObjectKind::Commit, &child_clean_body),
                (ObjectKind::Commit, parent_commit.as_bytes()),
                (ObjectKind::Tree, b""),
            ],
            child_clean_oid,
            &ignore_nul_header,
        )?;
        child_clean_body.clear();

        // 3. Warn-only badFilemode (e.g., 40755) on a wide tree (>256 subtree entries,
        // triggering graph.check_cycles reload) succeeds under default fetch.fsckObjects=true.
        let strict = IncomingFsck::default();
        let mut wide_tree = Vec::new();
        for i in 0..270u32 {
            let mode = if i == 0 { "40755" } else { "40000" };
            wide_tree.extend_from_slice(format!("{mode} d{i:04}\0").as_bytes());
            wide_tree.extend_from_slice(empty_tree_oid.as_bytes());
        }
        let wide_tree_oid = oid_for(hash, "tree", &wide_tree)?;
        let wide_commit = format!(
            "tree {}\nauthor A <a@b.c> 1700000000 +0000\ncommitter A <a@b.c> 1700000000 +0000\n\nwide badFilemode\n",
            ObjectId::from(wide_tree_oid)
        );
        let wide_cid = oid_for(hash, "commit", wide_commit.as_bytes())?;
        validate_pack_fsck(
            hash,
            &[
                (ObjectKind::Commit, wide_commit.as_bytes()),
                (ObjectKind::Tree, &wide_tree),
                (ObjectKind::Tree, b""),
            ],
            wide_cid,
            &strict,
        )?;

        Ok(())
    }
}
