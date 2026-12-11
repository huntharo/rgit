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
        self.parent.sync()?;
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
        let (pack, followed) = self.verify(hash, validation, cancel)?;
        self.stage_index(&pack.index)?;
        failpoint("transport.pack-validated")?;
        Ok((pack.hash, followed))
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
        let ((hash, index), graph) =
            validate_with_objects(hash, &validation, &mut followed, cancel, |visit| {
                ReadSession::<&ObjectDatabase>::inspect_indexed_pack(&anchor, hash, index, visit)
            })?;
        if only_wants {
            let mut pending = validation.wants.iter().copied().collect::<Vec<_>>();
            let mut seen = BTreeSet::new();
            while let Some(oid) = pending.pop() {
                cancel.check()?;
                if seen.insert(oid) {
                    pending.extend(graph[&oid].1.iter().map(|&(target, _)| target));
                }
            }
            if seen.len() != graph.len() {
                return Ok(None);
            }
        }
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
        file.sync_all()?;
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
        let mut lock = LockFile::acquire_at(root, &index_name)?;
        let mark = || -> Result<(), Error> {
            if !promisor {
                return Ok(());
            }
            let marker = format!("pack/pack-{}.promisor", ObjectId::from(hash)).into_bytes();
            if root.lstat(&marker)?.is_none() {
                LockFile::acquire_at(root, &marker)?.commit_new()?;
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
        let (mut staged_index, _) = root.open_read(&index)?;
        let mut bytes = Vec::new();
        staged_index.read_to_end(&mut bytes)?;
        lock.write_all(&bytes)?;
        lock.sync_content()?;
        lock.confirm_ownership()?;
        let (_, staged) = root.open_read(&pack)?;
        mark()?;
        if !pack_exists {
            root.hard_link(&pack, &pack_name)?;
        }

        let result = (|| {
            root.sub(b"pack")?.sync()?;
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
            let _ = root.sub(b"pack").and_then(|dir| dir.sync());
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
                    _ => ObjectKind::Blob,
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
    validate_with_objects(hash, validation, followed, cancel, |visit| {
        for (&oid, object) in objects {
            visit(oid, object)?;
        }
        Ok(())
    })
    .map(drop)
}

type Edges = Vec<(Oid, ObjectKind)>;
type Connectivity = BTreeMap<Oid, (ObjectKind, Edges)>;

fn validate_with_objects<'r, T>(
    hash: HashKind,
    validation: &Validation<'_, 'r>,
    followed: &mut Vec<&'r RemoteRef>,
    cancel: &Cancellation,
    read_pack: impl FnOnce(&mut dyn FnMut(Oid, &Object) -> Result<(), Error>) -> Result<T, Error>,
) -> Result<(T, Connectivity), Error> {
    validate_with_links(hash, validation, followed, cancel, |visit| {
        read_pack(&mut |oid, object| {
            cancel.check()?;
            visit(
                oid,
                object.kind,
                scoped_links(hash, oid, object, validation.boundaries)?,
            )
        })
    })
}

pub(super) fn validate_with_links<'r, T>(
    hash: HashKind,
    validation: &Validation<'_, 'r>,
    followed: &mut Vec<&'r RemoteRef>,
    cancel: &Cancellation,
    read_pack: impl FnOnce(
        &mut dyn FnMut(Oid, ObjectKind, Edges) -> Result<(), Error>,
    ) -> Result<T, Error>,
) -> Result<(T, Connectivity), Error> {
    let mut graph = Connectivity::new();
    let mut existing = validation.destination.map(ReadSession::new);
    let mut pending = Vec::new();
    let mut edge_count = 0usize;
    let mut check_edges = |edges: &Edges, pending: &mut Vec<_>| {
        edge_count += edges.len();
        if edge_count > 4_000_000 {
            return Err(Error::Protocol("pack connectivity exceeds link limit"));
        }
        pending.extend(edges.iter().map(|&(target, kind)| (target, Some(kind))));
        Ok(())
    };
    let result = read_pack(&mut |oid, kind, edges| {
        cancel.check()?;
        if graph.len() >= 1_000_000 && !graph.contains_key(&oid) {
            return Err(Error::Protocol("pack connectivity exceeds object limit"));
        }
        check_edges(&edges, &mut pending)?;
        graph.insert(oid, (kind, edges));
        Ok(())
    })?;
    if let Some(ancestry) = validation.ancestry {
        let mut ancestry = ancestry.borrow_mut();
        for (&oid, (kind, edges)) in &graph {
            if *kind == ObjectKind::Commit {
                ancestry.insert(
                    oid,
                    edges
                        .iter()
                        .filter(|(_, kind)| *kind == ObjectKind::Commit)
                        .map(|&(target, _)| target)
                        .collect(),
                );
            }
        }
    }
    followed.extend(
        validation
            .optional
            .iter()
            .copied()
            .filter(|reference| reference.id.is_some_and(|id| graph.contains_key(&id.oid()))),
    );
    let received_tags = if validation.follow_seed_tags {
        followed
            .iter()
            .filter_map(|reference| reference.id.map(ObjectId::oid))
            .collect::<BTreeSet<_>>()
    } else {
        BTreeSet::new()
    };
    pending.extend(
        validation
            .boundaries
            .symmetric_difference(validation.previous)
            .map(|&oid| (oid, Some(ObjectKind::Commit))),
    );
    pending.extend(
        validation
            .required
            .iter()
            .filter_map(|reference| reference.id)
            .map(|id| (id.oid(), None)),
    );
    pending.extend(validation.wants.iter().map(|&oid| (oid, None)));
    let mut omitted = BTreeMap::new();
    let mut remember_omitted = |oid, expected| -> Result<(), Error> {
        if omitted
            .insert(oid, expected)
            .is_some_and(|first| first != expected)
        {
            return Err(Error::Protocol(
                "conflicting link types for a promised object",
            ));
        }
        Ok(())
    };
    while let Some((oid, expected)) = pending.pop() {
        cancel.check()?;
        let kind = if let Some(&(kind, _)) = graph.get(&oid) {
            kind
        } else if let Some(reader) = &mut existing {
            if graph.len() >= 1_000_000 {
                return Err(Error::Protocol("pack connectivity exceeds object limit"));
            }
            let object = match reader.read(oid) {
                Err(crate::store::Error::MissingObject(missing))
                    if missing == oid
                        && expected.is_some_and(|kind| {
                            validation
                                .filter
                                .is_some_and(|filter| filter.may_omit(kind))
                        }) =>
                {
                    remember_omitted(oid, expected)?;
                    continue;
                }
                result => result?,
            };
            let edges = scoped_links(hash, oid, &object, validation.boundaries)?;
            check_edges(&edges, &mut pending)?;
            graph.insert(oid, (object.kind, edges));
            object.kind
        } else if expected.is_some_and(|kind| {
            validation
                .filter
                .is_some_and(|filter| filter.may_omit(kind))
        }) {
            remember_omitted(oid, expected)?;
            continue;
        } else {
            return Err(Error::Protocol(
                "pack object points to a missing or mistyped object",
            ));
        };
        if expected.is_some_and(|expected| expected != kind) {
            return Err(Error::Protocol(
                "pack object points to a missing or mistyped object",
            ));
        }
    }
    for reference in validation.required.iter().chain(followed.iter()).copied() {
        let Some(id) = reference.id else {
            continue;
        };
        let mut oid = id.oid();
        let mut seen = BTreeSet::new();
        loop {
            let (kind, edges) = graph
                .get(&oid)
                .ok_or(crate::Error::MissingObject(oid.into()))?;
            if (reference.name == b"HEAD" || reference.name.starts_with(b"refs/heads/"))
                && *kind != ObjectKind::Commit
            {
                return Err(Error::Protocol("branch reference does not name a commit"));
            }
            if *kind != ObjectKind::Tag {
                if reference.peeled.is_some_and(|target| target.oid() != oid) {
                    return Err(Error::Protocol("advertised tag peel does not match pack"));
                }
                break;
            }
            if !seen.insert(oid) || seen.len() > 64 {
                return Err(Error::Protocol("tag peeling cycle or depth limit"));
            }
            oid = edges.first().ok_or(Error::Protocol("tag has no target"))?.0;
            if omitted.contains_key(&oid) {
                if reference.peeled.is_some_and(|target| target.oid() != oid) {
                    return Err(Error::Protocol("advertised tag peel does not match pack"));
                }
                break;
            }
        }
    }
    if validation.follow_seed_tags
        && let Some(reader) = &mut existing
    {
        for reference in validation.optional {
            cancel.check()?;
            let (Some(id), Some(peeled)) = (reference.id, reference.peeled) else {
                continue;
            };
            if received_tags.contains(&id.oid())
                || !graph.contains_key(&peeled.oid())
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
    let mut done = BTreeSet::new();
    let mut visiting = BTreeSet::new();
    let mut stack = Vec::new();
    for &root in graph.keys() {
        stack.push((root, false));
        while let Some((oid, exit)) = stack.pop() {
            if exit {
                visiting.remove(&oid);
                done.insert(oid);
            } else if !done.contains(&oid) {
                if !visiting.insert(oid) {
                    return Err(Error::Protocol("cyclic pack connectivity"));
                }
                stack.push((oid, true));
                stack.extend(graph[&oid].1.iter().filter_map(|&(target, _)| {
                    (!omitted.contains_key(&target)).then_some((target, false))
                }));
            }
        }
    }
    Ok((result, graph))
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
