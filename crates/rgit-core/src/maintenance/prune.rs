//! Standalone loose object collection. Unlike gc, this can remove the last
//! copy of an object. Only a fully validated, stable inventory is eligible.
use std::{
    collections::{BTreeMap, BTreeSet},
    time::{SystemTime, UNIX_EPOCH},
};

use crate::{
    Error, ObjectId, Repository,
    fsx::{Anchor, Kind, Meta},
    reftable::{Hash, Stack},
    store::{loose, odb::ReadSession, refs::collect_private},
    write::{failpoint, reflog_expire::Expiry},
};
use rgit_kernel::oid::{HashKind, ObjectKind, Oid};

use super::{
    MAX_EDGES, Reachable, Roots, Storage, boxed, changed, check_file, join, loose_path, push_root,
    store_corrupt,
};

#[derive(Default)]
pub struct PruneOptions<'a> {
    pub dry_run: bool,
    pub expire: Option<&'a str>,
    pub exclude_promisor_objects: bool,
}

#[derive(Default)]
pub struct PruneReport {
    pub objects: Vec<(ObjectId, crate::ObjectKind)>,
    pub reachable: usize,
}

impl Repository {
    pub fn prune(&self, options: PruneOptions<'_>) -> Result<PruneReport, Error> {
        let storage = Storage::open(self)?;
        storage.deletion_policy(!options.dry_run)?;
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_err(boxed)?;
        let date = match options.expire {
            Some(date) => date,
            None => std::str::from_utf8(self.config_value("gc.pruneExpire").unwrap_or(b"all"))
                .map_err(boxed)?,
        };
        let cutoff = match Expiry::parse(date, i64::try_from(now.as_secs()).map_err(boxed)?)? {
            Expiry::Never => return Ok(PruneReport::default()),
            Expiry::All => i64::MAX,
            Expiry::Before(seconds) => seconds,
        };
        let shallow = storage.graph_policy()?;
        storage.pack_policy(options.exclude_promisor_objects)?;
        if self.config_value("gc.recentObjectsHook").is_some() {
            return Err(Error::UnsupportedCapability("gc.recentObjectsHook"));
        }
        let guard = (!options.dry_run)
            .then(|| crate::write::Advisory::acquire(&storage.objects, b"maintenance"))
            .transpose()?;
        let packs = storage.pack_snapshot()?;
        let loose = storage.loose()?;
        let roots = storage.prune_roots()?;
        let mut pending = roots.clone();
        for (&id, meta) in &loose {
            if !matches!(meta.kind, Kind::File { .. }) {
                return Err(store_corrupt("non-regular loose object"));
            }
            // A recent, as yet unnamed commit also protects its older tree.
            if meta.mtime.0 > cutoff {
                push_root(&mut pending, id, None)?;
            }
        }
        let known = storage.prune_pack_roots(
            &packs,
            &mut pending,
            cutoff,
            options.exclude_promisor_objects,
        )?;
        let reached = storage.closure(pending, &shallow, false, known)?;
        let mut report = PruneReport {
            reachable: reached.links.len(),
            objects: Vec::new(),
        };
        for &id in loose.keys().filter(|id| !reached.links.contains_key(id)) {
            let object =
                loose::read(&storage.objects, id)?.ok_or_else(|| changed("loose object"))?;
            report.objects.push((id.into(), object.kind.into()));
        }
        if let Some(guard) = guard {
            failpoint("prune.before-unlink")?;
            // A ref, index, reflog or new loose commit may have appeared
            // while marking. Abort before removing even the first object.
            if storage.prune_roots()? != roots
                || storage.graph_policy()? != shallow
                || storage.loose()? != loose
                || storage.pack_snapshot()? != packs
            {
                return Err(changed("prune inputs"));
            }
            storage.remove_unreachable(&guard, &loose, &report)?;
        }
        Ok(report)
    }

    /// Remove loose objects that are already present in a packfile (`rgit prune-packed`).
    pub fn prune_packed(&self, dry_run: bool) -> Result<crate::plumbing::PrunePackedReport, Error> {
        let storage = Storage::open(self)?;
        storage.deletion_policy(!dry_run)?;
        let guard = (!dry_run)
            .then(|| crate::write::Advisory::acquire(&storage.objects, b"maintenance"))
            .transpose()?;
        let packs = storage.pack_snapshot()?;
        let loose = storage.loose()?;

        // Collect all packed object IDs from the repository's pack inventory.
        let mut packed = BTreeSet::new();
        let mut read = ReadSession::new(&storage.db);
        for (_, rows) in read.pack_inventory(false)? {
            packed.extend(rows.keys().copied());
        }

        let mut candidates: Vec<(Oid, Meta, Vec<u8>)> = Vec::new();
        for (&id, &meta) in &loose {
            if !matches!(meta.kind, Kind::File { .. }) {
                continue;
            }
            if packed.contains(&id) {
                candidates.push((id, meta, loose_path(id)));
            }
        }
        // Order deterministically by loose path (`xx/rest`).
        candidates.sort_by(|a, b| a.2.cmp(&b.2));

        let mut report = crate::plumbing::PrunePackedReport {
            removed: Vec::with_capacity(candidates.len()),
            paths: Vec::with_capacity(candidates.len()),
        };
        for (id, _, path) in &candidates {
            report.removed.push((*id).into());
            report.paths.push(path.clone());
        }

        if let Some(guard) = guard {
            // Confirm no pack disappeared before unlinking redundant loose copies.
            if storage.pack_snapshot()? != packs {
                return Err(changed("pack inventory"));
            }
            let mut touched = BTreeSet::new();
            for (_, meta, path) in &candidates {
                let (dir, leaf) = path.split_at(2);
                let fan = storage.objects.sub(dir)?;
                guard.confirm_ownership()?;
                check_file(&fan, &leaf[1..], Some(*meta))?;
                fan.unlink(&leaf[1..])?;
                fan.sync()?;
                touched.insert(dir.to_vec());
            }
            for dir in touched {
                guard.confirm_ownership()?;
                if storage.objects.read_dir(&dir)?.is_empty() {
                    match storage.objects.rmdir(&dir) {
                        Ok(()) => storage.objects.sync()?,
                        Err(Error::Io(e))
                            if matches!(
                                e.kind(),
                                std::io::ErrorKind::DirectoryNotEmpty
                                    | std::io::ErrorKind::NotFound
                            ) => {}
                        Err(error) => return Err(error),
                    }
                }
            }
        }

        Ok(report)
    }
}

impl Storage<'_> {
    fn prune_roots(&self) -> Result<Roots, Error> {
        let mut roots = self.refs()?;
        // Enumerate physical stores, including the main worktree even when
        // the caller's merged ref view hides its private refs and logs.
        self.prune_worktree(&self.common, &mut roots)?;
        if self.common.lstat(b"worktrees")?.is_some() {
            for (name, kind) in self.common.read_dir(b"worktrees")? {
                if kind != Kind::Dir {
                    return Err(store_corrupt("invalid worktree administration directory"));
                }
                self.prune_worktree(&self.common.sub(&join(b"worktrees", &name))?, &mut roots)?;
            }
        }
        // Filesystem enumeration order is not part of the snapshot.
        roots.sort_unstable_by_key(|(id, kind)| (*id, kind.map(crate::ObjectKind::from)));
        Ok(roots)
    }

    fn prune_worktree(&self, git: &Anchor, roots: &mut Roots) -> Result<(), Error> {
        if self.repo.inner.format().reftable {
            let hash = match self.hash {
                HashKind::Sha1 => Hash::Sha1,
                HashKind::Sha256 => Hash::Sha256,
            };
            let stack = Stack::open_at(git, hash).map_err(boxed)?;
            self.table_roots(&stack, roots, true, true)?;
        } else {
            if let Some(head) = self.repo.inspection_ref(git, &self.common, b"HEAD")? {
                push_root(roots, head.oid(), Some(ObjectKind::Commit))?;
            }
            let mut names = BTreeSet::new();
            collect_private(git, &mut names)?;
            for name in names {
                let id = self
                    .repo
                    .inspection_ref(git, &self.common, &name)?
                    .ok_or_else(|| changed("private reference"))?;
                push_root(roots, id.oid(), None)?;
            }
            self.file_logs(git, roots)?;
        }
        let index = self.repo.read_index_raw_anchored(git)?;
        Self::index_entry_roots(index.entries, roots)?;
        for tree in index.cache_tree {
            push_root(roots, tree.oid(), Some(ObjectKind::Tree))?;
        }
        for record in index.resolve_undo.records {
            for (mode, id) in record.stages.into_iter().flatten() {
                if mode != 0o160000 {
                    push_root(roots, id, Some(ObjectKind::Blob))?;
                }
            }
        }
        Ok(())
    }

    fn pack_snapshot(&self) -> Result<BTreeMap<Vec<u8>, Meta>, Error> {
        let mut files = BTreeMap::new();
        if self.objects.lstat(b"pack")?.is_some() {
            let pack = self.objects.sub(b"pack")?;
            for (name, _) in pack.read_dir(b"")? {
                if name.ends_with(b".idx")
                    || name.ends_with(b".pack")
                    || name.ends_with(b".promisor")
                {
                    let meta = pack
                        .lstat(&name)?
                        .ok_or_else(|| changed("pack inventory"))?;
                    files.insert(name, meta);
                }
            }
        }
        Ok(files)
    }

    fn prune_pack_roots(
        &self,
        snapshot: &BTreeMap<Vec<u8>, Meta>,
        roots: &mut Roots,
        cutoff: i64,
        exclude_promisor: bool,
    ) -> Result<Reachable, Error> {
        let mut known = Reachable::default();
        if cutoff == i64::MAX && !exclude_promisor {
            return Ok(known);
        }
        let mut read = ReadSession::new(&self.db);
        let mut edges = 0usize;
        for (index, rows) in read.pack_inventory(false)? {
            let stem = index
                .strip_suffix(b".idx")
                .ok_or_else(|| store_corrupt("invalid pack index name"))?;
            // Use the same snapshot rechecked before unlink. An empty
            // catalog needs no pack, but each indexed pack must exist.
            let sidecar = |ext: &[u8]| [stem, ext].concat();
            let pack = snapshot
                .get(&sidecar(b".pack"))
                .ok_or_else(|| changed("prune pack inventory"))?;
            let promisor = exclude_promisor && snapshot.contains_key(&sidecar(b".promisor"));
            if !promisor && pack.mtime.0 <= cutoff {
                continue;
            }
            for &id in rows.keys() {
                push_root(roots, id, None)?;
                if promisor {
                    // Only a direct link from a marked pack can justify
                    // an absent object. Never fetch during maintenance.
                    let object = read.read_packed_local(id)?;
                    for (target, kind) in
                        crate::transport::object_links(self.hash, &object).map_err(boxed)?
                    {
                        edges += 1;
                        if edges > MAX_EDGES {
                            return Err(crate::store::Error::Limit("promisor links").into());
                        }
                        if !read.contains_local(target)? {
                            known.links.insert(target, (kind, Vec::new()));
                        }
                    }
                }
            }
        }
        Ok(known)
    }

    fn remove_unreachable(
        &self,
        guard: &crate::write::Advisory,
        loose: &BTreeMap<Oid, Meta>,
        report: &PruneReport,
    ) -> Result<(), Error> {
        let mut touched = BTreeSet::new();
        for (id, _) in &report.objects {
            let path = loose_path(id.oid());
            let (dir, leaf) = path.split_at(2);
            let fan = self.objects.sub(dir)?;
            guard.confirm_ownership()?;
            check_file(&fan, &leaf[1..], Some(loose[&id.oid()]))?;
            fan.unlink(&leaf[1..])?;
            fan.sync()?;
            touched.insert(dir.to_vec());
            failpoint("prune.after-unlink")?;
        }
        for dir in touched {
            guard.confirm_ownership()?;
            // rmdir is atomic and fails harmlessly if a writer has added
            // another object or a temporary file to this fanout.
            if self.objects.read_dir(&dir)?.is_empty() {
                match self.objects.rmdir(&dir) {
                    Ok(()) => self.objects.sync()?,
                    Err(Error::Io(e))
                        if matches!(
                            e.kind(),
                            std::io::ErrorKind::DirectoryNotEmpty | std::io::ErrorKind::NotFound
                        ) => {}
                    Err(error) => return Err(error),
                }
            }
        }
        Ok(())
    }
}
