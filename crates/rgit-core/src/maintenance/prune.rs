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
            &shallow,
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
            let touched = storage.unlink_loose(
                candidates.iter().map(|&(id, meta, _)| (id, meta)),
                "prune-packed.after-unlink",
                |_, _, _| guard.confirm_ownership().map(|()| true),
            )?;
            for dir in touched {
                guard.confirm_ownership()?;
                if storage.objects.read_dir(&dir)?.is_empty() {
                    match storage.objects.rmdir(&dir) {
                        Ok(()) => storage
                            .objects
                            .sync_component(crate::fsx::FsyncComponent::LooseObject)?,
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

/// Remove `leaf` from `anchor`, which is `dir` in the objects directory.
pub(super) fn unlink_in(anchor: &Anchor, dir: &[u8], leaf: &[u8]) -> Result<(), Error> {
    anchor.unlink(leaf)?;
    #[cfg(test)]
    super::simulation::observe(super::simulation::DirOp::Unlink(join(dir, leaf)))?;
    #[cfg(not(test))]
    let _ = dir;
    Ok(())
}

/// Make every earlier unlink in `dir` durable when `component` is enabled.
pub(super) fn sync_dir(
    anchor: &Anchor,
    dir: &[u8],
    component: crate::fsx::FsyncComponent,
) -> Result<(), Error> {
    #[cfg(test)]
    super::simulation::observe(super::simulation::DirOp::Sync(dir.to_vec()))?;
    #[cfg(not(test))]
    let _ = dir;
    anchor.sync_component(component)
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
        shallow: &BTreeSet<Oid>,
        roots: &mut Roots,
        cutoff: i64,
        exclude_promisor: bool,
    ) -> Result<Reachable, Error> {
        let mut known = Reachable::default();
        if cutoff == i64::MAX && !exclude_promisor {
            return Ok(known);
        }
        let mut read = ReadSession::new(&self.db);
        let mut promisor_seen = BTreeSet::new();
        let mut promisor_work = Vec::new();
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
                if promisor && promisor_seen.insert(id) {
                    promisor_work.push(id);
                }
            }
        }
        let mut edges = 0usize;
        while let Some(id) = promisor_work.pop() {
            // Only links transitively reachable from a marked `.promisor` pack
            // can justify an absent object. Never fetch during maintenance.
            let (kind, _) = read.read_header(id)?;
            if kind == ObjectKind::Blob {
                continue;
            }
            let object = read.read(id)?;
            for (target, target_kind) in
                crate::transport::object_links(self.hash, &object).map_err(boxed)?
            {
                if object.kind == ObjectKind::Commit
                    && target_kind == ObjectKind::Commit
                    && shallow.contains(&id)
                {
                    continue;
                }
                edges += 1;
                if edges > MAX_EDGES {
                    return Err(crate::store::Error::Limit("promisor links").into());
                }
                if read.contains_local(target)? {
                    if promisor_seen.insert(target) {
                        promisor_work.push(target);
                    }
                } else {
                    known.links.insert(target, (target_kind, Some(Vec::new())));
                }
            }
        }
        Ok(known)
    }

    /// Unlink loose files in ID order and sync each fanout directory once,
    /// after its last unlink. Until then a crash can bring back a name, and
    /// the object is either packed or unreachable, so nothing depends on the
    /// removal being durable. All of them are durable on return, including
    /// after an error, so callers can order pack retirement behind this.
    ///
    /// `admit` runs before each unlink. It confirms locks and any replacement
    /// copy, and returns false to leave that file alone.
    pub(super) fn unlink_loose(
        &self,
        files: impl IntoIterator<Item = (Oid, Meta)>,
        unlinked: &'static str,
        mut admit: impl FnMut(Oid, &[u8], Meta) -> Result<bool, Error>,
    ) -> Result<BTreeSet<Vec<u8>>, Error> {
        let mut touched = BTreeSet::new();
        let mut open: Option<(Vec<u8>, Anchor)> = None;
        let result = files.into_iter().try_for_each(|(id, meta)| {
            let path = loose_path(id);
            if !admit(id, &path, meta)? {
                return Ok(());
            }
            let (dir, leaf) = path.split_at(2);
            let fan = match &mut open {
                Some((name, fan)) if name == dir => fan,
                _ => {
                    if let Some((name, fan)) = open.take() {
                        sync_dir(&fan, &name, crate::fsx::FsyncComponent::LooseObject)?;
                    }
                    let fan = self.objects.sub(dir)?;
                    &mut open.insert((dir.to_vec(), fan)).1
                }
            };
            check_file(fan, &leaf[1..], Some(meta))?;
            touched.insert(dir.to_vec());
            unlink_in(fan, dir, &leaf[1..])?;
            failpoint(unlinked)
        });
        let synced = open.map_or(Ok(()), |(name, fan)| {
            sync_dir(&fan, &name, crate::fsx::FsyncComponent::LooseObject)
        });
        result.and(synced).map(|()| touched)
    }

    fn remove_unreachable(
        &self,
        guard: &crate::write::Advisory,
        loose: &BTreeMap<Oid, Meta>,
        report: &PruneReport,
    ) -> Result<(), Error> {
        let touched = self.unlink_loose(
            report
                .objects
                .iter()
                .map(|(id, _)| (id.oid(), loose[&id.oid()])),
            "prune.after-unlink",
            |_, _, _| guard.confirm_ownership().map(|()| true),
        )?;
        for dir in touched {
            guard.confirm_ownership()?;
            // rmdir is atomic and fails harmlessly if a writer has added
            // another object or a temporary file to this fanout.
            if self.objects.read_dir(&dir)?.is_empty() {
                match self.objects.rmdir(&dir) {
                    Ok(()) => self
                        .objects
                        .sync_component(crate::fsx::FsyncComponent::LooseObject)?,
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::maintenance::{RepackOptions, simulation::journal, test_git as git};

    type Result<T = ()> = std::result::Result<T, Box<dyn std::error::Error>>;

    /// Unreferenced loose blobs, so every command below can retire them all.
    fn loose_blobs(count: usize) -> Result<(tempfile::TempDir, Repository, usize)> {
        let temp = tempfile::tempdir()?;
        git(temp.path(), &["init", "-q"], "")?;
        let blobs: String = (0..count)
            .map(|i| format!("blob\ndata 4\n{i:04}\n"))
            .collect();
        let args = [
            "-c",
            "core.fsync=none",
            "-c",
            "fastimport.unpackLimit=100000",
            "fast-import",
            "--quiet",
        ];
        git(temp.path(), &args, &blobs)?;
        let shards = std::fs::read_dir(temp.path().join(".git/objects"))?
            .filter(|entry| entry.as_ref().is_ok_and(|e| e.file_name().len() == 2))
            .count();
        let repo = Repository::discover(temp.path())?;
        Ok((temp, repo, shards))
    }

    fn remaining(root: &std::path::Path) -> Result<usize> {
        let out = git(root, &["count-objects"], "")?;
        Ok(out.split(' ').next().ok_or("count")?.parse()?)
    }

    #[test]
    fn loose_retirement_syncs_each_fanout_once() -> Result {
        // 600 objects cover most of the 256 shards more than twice over.
        for count in [16, 600] {
            for command in ["repack", "cruft", "prune-packed", "prune"] {
                let (temp, repo, shards) = loose_blobs(count)?;
                assert_eq!(remaining(temp.path())?, count);
                let mut options = RepackOptions {
                    all: true,
                    delete: command != "prune-packed",
                    ..Default::default()
                };
                journal::take();
                match command {
                    "repack" => repo.repack(options)?,
                    "cruft" => repo.repack_cruft(options, None)?,
                    "prune" => {
                        let report = repo.prune(PruneOptions::default())?;
                        assert_eq!(report.objects.len(), count);
                    }
                    _ => {
                        options.write_midx = true;
                        repo.repack(options)?;
                        assert_eq!(
                            (remaining(temp.path())?, journal::fanout_syncs()),
                            (count, 0)
                        );
                        assert_eq!(repo.prune_packed(false)?.removed.len(), count);
                    }
                }
                assert_eq!(remaining(temp.path())?, 0, "{command}");
                assert_eq!(journal::fanout_syncs(), shards, "{command} of {count}");
            }
        }
        Ok(())
    }

    #[test]
    fn an_interrupted_shard_is_synced_before_the_error_returns() -> Result {
        let (temp, repo, _) = loose_blobs(64)?;
        let storage = Storage::open(&repo)?;
        let loose = storage.loose()?;
        let mut seen = 0;
        journal::take();
        let result = storage.unlink_loose(
            loose.iter().map(|(&id, &meta)| (id, meta)),
            "prune.after-unlink",
            |_, _, _| {
                seen += 1;
                if seen == 40 {
                    return Err(changed("test input"));
                }
                // Skipped files cost no sync and stay in place.
                Ok(seen % 2 == 1)
            },
        );
        assert!(result.is_err());
        assert_eq!(remaining(temp.path())?, 64 - 20);
        let shards: BTreeSet<_> = loose
            .keys()
            .take(39)
            .step_by(2)
            .map(|id| id.as_bytes()[0])
            .collect();
        assert_eq!(journal::fanout_syncs(), shards.len());
        Ok(())
    }
}
