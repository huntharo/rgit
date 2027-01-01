//! Reset publishes worktree files first, then the index and ORIG_HEAD, then
//! the reference. An abort can leave complete files from different phases.
//! After clearing only the interrupted writer's stale locks, retry hard reset
//! to the intended commit to converge the affected paths, index and ref. For
//! soft or mixed reset, retry the same mode against the intended commit.
//! After interrupted --keep, save unrelated local edits before hard recovery.
//! Never recurse into gitlinks: their objects belong to another repository.
//! Hard reset refuses untracked obstructions except an already-materialized
//! leaf whose bytes and mode match the intended target.

use std::collections::BTreeSet;

use rgit_kernel::{
    oid::{ObjectKind, Oid},
    tree::TreeMode,
};

use crate::{
    Error,
    fsx::{Anchor, FileId, Kind},
    reftable::{Change, LogChange, RefValue, Stack},
    store::odb::ObjectDatabase,
};

use super::{
    LockFile,
    branch::{
        HEAD, Head, LocalRepository, WorkflowError, boxed, direct, headers, join, parents,
        parse_oid, preflight_path, publish_logged, read, read_commit, sync_parent,
    },
    failpoint,
    refs::create_ref_dirs,
    sparse_checkout::{SparsePaths, SparseWorking},
    switch::{Checkout, IndexSnapshot, Leaf, Tree, encode_index_with, entry, validate_names},
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ResetMode {
    Soft,
    Mixed,
    MixedIntent,
    Merge,
    Hard,
    Keep,
}

const GITLINK: u32 = 0o160000;

struct ResetCheckout {
    files: Checkout,
    donors: Option<super::cow::Donors>,
    create: Vec<Vec<u8>>,
    remove: Vec<(Vec<u8>, FileId)>,
}

impl ResetCheckout {
    fn apply(&self, wt: &Anchor) -> Result<(), Error> {
        self.files.apply(wt, self.donors.as_ref())?;
        for (path, id) in &self.remove {
            if wt.lstat(path)?.is_none_or(|meta| meta.id != *id) {
                return Err(WorkflowError::ChangedPath(path.clone()).into());
            }
            // Only empty placeholders qualify. rmdir cannot remove a
            // repository populated after the preflight.
            wt.rmdir(path)?;
            sync_parent(wt, path, crate::fsx::FsyncComponent::Worktree)?;
        }
        for path in &self.create {
            let mut parent = wt.clone();
            for component in path.split(|&b| b == b'/') {
                if parent.mkdir(component)? {
                    parent.sync_component(crate::fsx::FsyncComponent::Worktree)?;
                }
                parent = parent.sub(component)?;
                if parent.lstat(b".git")?.is_some() {
                    return Err(WorkflowError::ChangedPath(path.clone()).into());
                }
            }
        }
        Ok(())
    }
}

impl LocalRepository {
    /// Reset HEAD; a finished `merge --squash` leaves no message behind.
    pub fn reset(&self, mode: ResetMode, revision: &[u8]) -> Result<(), Error> {
        self.reset_with_recursion(mode, revision, false)
    }

    pub fn reset_with_recursion(
        &self,
        mode: ResetMode,
        revision: &[u8],
        recurse: bool,
    ) -> Result<(), Error> {
        let _fsync = self.store.enter_fsync_policy()?;
        if matches!(mode, ResetMode::Soft | ResetMode::Keep) {
            self.preflight()?;
            if mode == ResetMode::Soft
                && IndexSnapshot::read(&self.git)?
                    .decode(self)?
                    .entries
                    .iter()
                    .any(|e| e.stage != 0)
            {
                return Err(Error::UnmergedIndex);
            }
            self.reset_published(mode, revision, recurse)?;
        } else {
            super::merge::reset_stopped(self, || self.reset_published(mode, revision, recurse))?;
        }
        super::merge::clear_squash_messages(&self.git)
    }

    pub(super) fn add_reset_intents<'a>(
        &self,
        rows: &mut Vec<rgit_kernel::index::Entry<'a>>,
        source: &'a Tree,
        target: &Tree,
    ) -> Result<(), Error> {
        let empty = super::hash_object(self.hash(), crate::ObjectKind::Blob, &[])?.oid();
        for (path, leaf) in source {
            if !target.contains_key(path) {
                let mut row = entry(
                    path,
                    Leaf {
                        mode: leaf.mode,
                        oid: empty,
                    },
                );
                row.intent_to_add = true;
                rows.push(row);
            }
        }
        rows.sort_by_key(|row| row.path);
        validate_names(self, rows.iter().map(|row| row.path))
    }

    pub(super) fn ensure_intent_blob(
        &self,
        rows: &[rgit_kernel::index::Entry<'_>],
    ) -> Result<(), Error> {
        if rows.iter().any(|row| row.intent_to_add) {
            super::object::check_object_store(&self.common)?;
            super::object::install_object(&self.common, self.hash(), crate::ObjectKind::Blob, &[])?;
        }
        Ok(())
    }

    // Retain gitlink OIDs while syncing the superproject trees before publication.
    fn reset_tree(
        &self,
        db: &ObjectDatabase,
        id: Oid,
    ) -> Result<super::switch::TreeSnapshot, Error> {
        self.reset_tree_with_limits(
            db,
            id,
            super::switch::TREE_ENTRY_LIMIT,
            super::switch::INDEX_LIMIT,
        )
    }

    pub(super) fn reset_tree_with_limits(
        &self,
        db: &ObjectDatabase,
        id: Oid,
        entry_limit: usize,
        path_byte_limit: usize,
    ) -> Result<super::switch::TreeSnapshot, Error> {
        let commit = read_commit(db, id)?;
        let mut trees = headers(&commit.data, b"tree ");
        let root = parse_oid(
            self.hash(),
            trees
                .next()
                .ok_or(WorkflowError::Malformed("commit tree"))?,
        )?;
        if trees.next().is_some() {
            return Err(WorkflowError::Malformed("duplicate commit tree").into());
        }
        let policy = crate::bomb_guard::BombGuardPolicy::from_store(&self.store)?;
        let mut guard = crate::bomb_guard::DagTracker::new(policy, "reset");
        let effective_entry_limit = match policy.entry_cap() {
            Some(cap) if entry_limit == super::switch::TREE_ENTRY_LIMIT => {
                usize::try_from(cap).unwrap_or(usize::MAX)
            }
            None if entry_limit == super::switch::TREE_ENTRY_LIMIT => usize::MAX,
            _ => entry_limit,
        };
        let root_id = crate::ObjectId::from(root);
        let hash = self.hash();
        let mut pending = vec![(Vec::new(), root, 0)];
        let mut leaves = Tree::new();
        let mut directories = std::collections::BTreeMap::new();
        let mut count = 0usize;
        let mut path_bytes = 0usize;
        while let Some((prefix, oid, depth)) = pending.pop() {
            directories.insert(prefix.clone(), oid);
            self.sync_object(oid)?;
            let object = db.read_one(oid).map_err(boxed)?;
            if object.kind != ObjectKind::Tree {
                return Err(WorkflowError::Malformed("reset tree type").into());
            }
            for row in crate::inspection::decode_tree(&object.data, hash)? {
                count += 1;
                guard.charge_entries(1)?;
                let path = join(&prefix, row.name);
                path_bytes = path_bytes.saturating_add(path.len());
                if depth >= 128 || count > effective_entry_limit || path_bytes > path_byte_limit {
                    return Err(WorkflowError::Limit("reset tree").into());
                }
                if row.mode == TreeMode::Tree {
                    guard.on_tree_edge(root_id, row.oid.into(), hash, true, &mut |id| {
                        let obj = db.read_one(id.oid()).map_err(boxed)?;
                        if obj.kind != ObjectKind::Tree {
                            return Err(WorkflowError::Malformed("reset tree type").into());
                        }
                        Ok(obj.data)
                    })?;
                    crate::bomb_guard::try_reserve_entries(&mut pending, 1, "reset")?;
                    pending.push((path, row.oid, depth + 1));
                } else {
                    leaves.insert(
                        path,
                        Leaf {
                            mode: crate::inspection::tree_mode_bits(row.mode),
                            oid: row.oid,
                        },
                    );
                }
            }
        }
        validate_names(self, leaves.keys().map(Vec::as_slice))?;
        Ok(super::switch::TreeSnapshot::from_parts(leaves, directories))
    }

    fn reset_checkout(
        &self,
        wt: &Anchor,
        db: &ObjectDatabase,
        source: &Tree,
        target: &Tree,
        paths: BTreeSet<Vec<u8>>,
        keep: bool,
    ) -> Result<ResetCheckout, Error> {
        let mut create = Vec::new();
        let mut remove = Vec::new();
        let mut files = BTreeSet::new();
        for path in paths {
            let before = source.get(&path);
            let after = target.get(&path);
            let was_link = before.is_some_and(|leaf| leaf.mode == GITLINK);
            let is_link = after.is_some_and(|leaf| leaf.mode == GITLINK);
            if !was_link && !is_link {
                files.insert(path);
                continue;
            }
            if (!was_link && before.is_some()) || (!is_link && after.is_some()) {
                return Err(Error::UnsupportedCapability(
                    "reset between gitlink and file",
                ));
            }
            for parent in parents(&path) {
                if wt.lstat(parent)?.is_none() {
                    break;
                }
                if wt.lstat(&join(parent, b".git"))?.is_some() {
                    return Err(WorkflowError::ChangedPath(parent.to_vec()).into());
                }
            }
            match wt.lstat(&path)? {
                Some(meta) if meta.kind != Kind::Dir => {
                    return Err(WorkflowError::ChangedPath(path).into());
                }
                Some(meta) if !is_link => {
                    // A directory can become an ordinary tracked subtree.
                    // Keep its root when the file plan will populate it.
                    let prefix = join(&path, b"");
                    if !target
                        .range(prefix.clone()..)
                        .next()
                        .is_some_and(|(name, _)| name.starts_with(&prefix))
                        && wt.read_dir(&path)?.is_empty()
                    {
                        remove.push((path, meta.id));
                    }
                }
                None if is_link => create.push(path),
                _ => {}
            }
        }
        let checkout = Checkout::new(self, Some(wt), source, target, &files, keep, db)?;
        if keep {
            // Switch permits missing tracked leaves. For keep, check after
            // conversions and observation so a deletion cannot be mistaken
            // for a clean path. Checkout rechecks identity under the locks.
            for path in &files {
                if source.contains_key(path) && wt.lstat(path)?.is_none() {
                    return Err(WorkflowError::ChangedPath(path.clone()).into());
                }
            }
        }
        let donors = super::cow::Donors::discover(self, wt, true)?;
        Ok(ResetCheckout {
            files: checkout,
            donors,
            create,
            remove,
        })
    }

    fn reset_published(
        &self,
        mode: ResetMode,
        revision: &[u8],
        recurse: bool,
    ) -> Result<(), Error> {
        let head = self.head()?;
        let old = self.head_oid(&head)?;
        // Like Git, resetting an unborn HEAD targets the empty tree and
        // leaves the branch unborn; a soft reset has nothing to change.
        if old.is_none() && mode == ResetMode::Keep {
            return Err(Error::UnsupportedCapability(
                "reset --keep requires a valid HEAD",
            ));
        }
        let unborn = old.is_none() && revision == HEAD;
        if unborn && mode == ResetMode::Soft {
            return Ok(());
        }
        let id = if unborn {
            None
        } else {
            let id = self.resolve_commit(revision)?;
            self.sync_object(id)?;
            Some(id)
        };
        let wt = if mode == ResetMode::Soft {
            None
        } else {
            Some(self.workdir()?)
        };
        let keep = mode == ResetMode::Keep;
        let merge = mode == ResetMode::Merge;
        let mixed = matches!(mode, ResetMode::Mixed | ResetMode::MixedIntent);
        if keep {
            for config in [Some(self.store.config()), self.store.worktree_config()]
                .into_iter()
                .flatten()
            {
                if config.boolean(b"core", b"sparsecheckout").map_err(boxed)? == Some(true) {
                    return Err(Error::UnsupportedCapability(
                        "reset --keep with sparse checkout",
                    ));
                }
            }
        }
        let sparse = if wt.is_some() {
            SparseWorking::for_local(self)?
        } else {
            None
        };
        let snapshot = wt.map(|_| IndexSnapshot::read(&self.git)).transpose()?;
        let checkout = if let (Some(snapshot), Some(wt)) = (&snapshot, wt) {
            let db = self.store.object_database().map_err(boxed)?;
            let target_snapshot = match (mode, id) {
                (ResetMode::Hard | ResetMode::Keep | ResetMode::Merge, Some(commit)) => {
                    self.reset_tree(&db, commit)?
                }
                (_, Some(commit)) => {
                    self.snapshot_tree(&mut crate::store::odb::ReadSession::new(&db), commit, None)?
                }
                _ => Default::default(),
            };
            let (target, directories) = target_snapshot.into_parts();
            let input = snapshot.decode_for_projection(self, sparse.is_some())?;
            if recurse
                && !mixed
                && (target.values().any(|leaf| leaf.mode == GITLINK)
                    || input.entries.iter().any(|row| row.mode == GITLINK))
            {
                return Err(Error::UnsupportedCapability(
                    "recursive reset of submodule worktrees",
                ));
            }
            let entries = input.entries;
            let mut source = std::collections::BTreeMap::new();
            let mut assumed = BTreeSet::new();
            let mut unmerged = BTreeSet::new();
            for entry in entries {
                if (entry.skip_worktree && sparse.is_none())
                    || (entry.assume_valid && (mode != ResetMode::Hard || entry.mode == GITLINK))
                    || (entry.mode == GITLINK && mixed)
                    || (keep && (entry.stage != 0 || entry.intent_to_add))
                {
                    return Err(Error::UnsupportedCapability("special index entries"));
                }
                if entry.stage != 0 {
                    unmerged.insert(entry.path.clone());
                }
                if entry.assume_valid {
                    assumed.insert(entry.path.clone());
                }
                source.insert(
                    entry.path.to_vec(),
                    Leaf {
                        mode: entry.mode,
                        oid: entry.id.oid(),
                    },
                );
            }
            let mut paths: BTreeSet<_> = source.keys().chain(target.keys()).cloned().collect();
            if keep {
                let head_tree = old
                    .map(|oid| self.reset_tree(&db, oid).map(|s| s.leaves))
                    .transpose()?
                    .unwrap_or_default();
                paths.extend(head_tree.keys().cloned());
                // A staged change already matching the destination needs
                // no checkout and can carry an additional unstaged edit.
                paths.retain(|path| {
                    head_tree.get(path) != target.get(path) && source.get(path) != target.get(path)
                });
                for path in &paths {
                    if source.get(path) != head_tree.get(path) {
                        return Err(WorkflowError::ChangedPath(path.clone()).into());
                    }
                }
            }
            if merge {
                // Unlike --keep, compare the destination with the index.
                // A conflict has no stage zero and must always be replaced.
                paths
                    .retain(|path| unmerged.contains(path) || source.get(path) != target.get(path));
            }
            let visibility = SparsePaths::classify(sparse.as_ref(), wt, &paths)?;
            let mut rows: Vec<_> = target
                .iter()
                .map(|(path, &leaf)| {
                    let mut row = entry(path, leaf);
                    row.skip_worktree = visibility.skipped.contains(path);
                    row.assume_valid = assumed.contains(path) && source.get(path) == Some(&leaf);
                    row
                })
                .collect();
            if mode == ResetMode::MixedIntent {
                self.add_reset_intents(&mut rows, &source, &target)?;
            }
            // Like Git, a mixed reset keeps resolve-undo records and records
            // the conflict stages it drops; a hard reset discards them
            // (PWR-504).
            let records = if !mixed {
                Vec::new()
            } else {
                input.resolve_undo.after_entries(&rows)
            };
            // Finish can publish a split-index base. Validate every
            // overlapping local edit and obstruction before that first write.
            let plan = if !mixed {
                paths.retain(|path| !visibility.outside.contains(path));
                let mut require_clean = assumed;
                require_clean
                    .retain(|path| paths.contains(path) && source.get(path) != target.get(path));
                if merge {
                    require_clean.extend(
                        paths
                            .iter()
                            .filter(|path| {
                                !unmerged.contains(*path)
                                    && source.get(*path).is_some_and(|leaf| leaf.mode != GITLINK)
                            })
                            .cloned(),
                    );
                }
                let mut plan = self.reset_checkout(wt, &db, &source, &target, paths, keep)?;
                #[cfg(target_os = "linux")]
                if mode == ResetMode::Hard {
                    plan.files.reuse_identical_files(&source);
                }
                if !require_clean.is_empty() {
                    // An assume-unchanged promise must not authorize overwriting
                    // local edits when the target changes the staged object.
                    plan.files
                        .require_clean_paths(self, wt, &source, &db, require_clean)?;
                }
                Some(plan)
            } else {
                let mut reader = crate::store::odb::ReadSession::new(&db);
                for leaf in target.values() {
                    let (object, loose) = reader.read_with_origin(leaf.oid).map_err(boxed)?;
                    if object.kind != ObjectKind::Blob {
                        return Err(WorkflowError::Malformed("reset blob type").into());
                    }
                    if loose {
                        self.sync_object(leaf.oid)?;
                    }
                }
                None
            };
            self.ensure_intent_blob(&rows)?;
            let bytes = crate::index_ext::policy::finish_with(
                &self.store,
                &self.git,
                snapshot.bytes(),
                crate::store::index::cache_tree::Cache::prime(
                    self.hash(),
                    encode_index_with(self.hash(), input.version, &rows, &records)?,
                    &directories,
                )?,
                crate::SplitRequest::Config,
                crate::UntrackedRequest::Config,
            )?;
            Some((bytes, plan))
        } else {
            None
        };
        let publish_index = || -> Result<(), Error> {
            let Some((bytes, plan)) = &checkout else {
                return Ok(());
            };
            let mut lock =
                LockFile::acquire_at(&self.git, b"index", crate::fsx::FsyncComponent::Index)?;
            let snapshot = snapshot
                .as_ref()
                .ok_or(WorkflowError::Malformed("missing reset index snapshot"))?;
            snapshot.confirm(&self.git)?;
            lock.write_all(bytes)?;
            lock.sync_content()?;
            failpoint("reset.before-worktree")?;
            lock.confirm_ownership()?;
            if let (Some(wt), Some(plan)) = (wt, plan) {
                plan.apply(wt)?;
            }
            failpoint("reset.after-worktree")?;
            lock.publish_synced()?;
            failpoint("reset.after-index")
        };
        let Some(id) = id else {
            // HEAD is held, but never written, so it stays unborn.
            let guard = self.worktrees_lock()?;
            let head_lock = self.store.lock_ref(&self.git, HEAD)?;
            self.check_head(&head, None)?;
            guard.confirm_ownership()?;
            head_lock.confirm_ownership()?;
            return publish_index();
        };
        if let Some(stack) = self.store.transport_reftable()? {
            return self.reset_reftable(&stack, &head, old, id, publish_index);
        }
        let signature = self.log_identity()?;
        let orig = read(&self.git, b"ORIG_HEAD", 4096)?;
        preflight_path(&self.git, b"logs/HEAD")?;
        if let Head::Branch(name) = &head {
            preflight_path(&self.common, name)?;
            preflight_path(&self.common, &join(b"logs", name))?;
        }

        let guard = self.worktrees_lock()?;
        let mut head_lock = self.store.lock_ref(&self.git, HEAD)?;
        let mut branch_lock = match &head {
            Head::Branch(name) => {
                create_ref_dirs(&self.common, name)?;
                Some(self.lock_branch(name, old)?)
            }
            Head::Detached(_) => None,
        };
        let mut index_lock = checkout
            .as_ref()
            .map(|_| LockFile::acquire_at(&self.git, b"index", crate::fsx::FsyncComponent::Index))
            .transpose()?;
        self.check_head(&head, old)?;
        if let Some(snapshot) = &snapshot {
            snapshot.confirm(&self.git)?;
        }
        if let (Some(lock), Some((bytes, _))) = (&mut index_lock, &checkout) {
            lock.write_all(bytes)?;
            lock.sync_content()?;
        }

        let target_lock = branch_lock.as_mut().unwrap_or(&mut head_lock);
        target_lock.write_all(&direct(id)?)?;
        target_lock.sync_content()?;
        create_ref_dirs(&self.git, b"logs/HEAD")?;
        if let Head::Branch(name) = &head {
            create_ref_dirs(&self.common, &join(b"logs", name))?;
        }
        let packed_guard = self.store.lock_ref(&self.common, b"packed-refs")?;
        let mut orig_lock = old
            .map(|_| {
                LockFile::acquire_at(
                    &self.git,
                    b"ORIG_HEAD",
                    crate::fsx::FsyncComponent::Reference,
                )
            })
            .transpose()?;
        if let (Some(lock), Some(old)) = (&mut orig_lock, old) {
            lock.write_all(&direct(old)?)?;
            lock.sync_content()?;
        }
        failpoint("reset.before-worktree")?;

        guard.confirm_ownership()?;
        head_lock.confirm_ownership()?;
        packed_guard.confirm_ownership()?;
        self.check_head(&head, old)?;
        if read(&self.git, b"ORIG_HEAD", 4096)? != orig {
            return Err(WorkflowError::Conflict(b"ORIG_HEAD".to_vec()).into());
        }
        if let Some(snapshot) = &snapshot {
            snapshot.confirm(&self.git)?;
        }
        for lock in [&orig_lock, &index_lock, &branch_lock]
            .into_iter()
            .flatten()
        {
            lock.confirm_ownership()?;
        }

        if let (Some(wt), Some((_, Some(plan)))) = (wt, &checkout) {
            plan.apply(wt)?;
        }
        let finish = || {
            failpoint("reset.after-worktree")?;
            if let Some(lock) = index_lock {
                lock.publish_synced()?;
            }
            failpoint("reset.after-index")?;
            if let Some(lock) = orig_lock {
                lock.publish_synced()?;
            }
            guard.confirm_ownership()?;
            head_lock.confirm_ownership()?;
            if let (Head::Branch(name), Some(lock)) = (&head, branch_lock) {
                lock.confirm_ownership()?;
                self.append_log(
                    &self.common,
                    name,
                    old,
                    id,
                    &signature,
                    b"reset: moving HEAD",
                )?;
                self.append_log(&self.git, HEAD, old, id, &signature, b"reset: moving HEAD")?;
                publish_logged(lock)
            } else {
                self.append_log(&self.git, HEAD, old, id, &signature, b"reset: moving HEAD")?;
                publish_logged(head_lock)
            }
        };
        finish().map_err(|source| {
            WorkflowError::Interrupted {
                stage: "reset publication began; retry reset to the desired commit to recover",
                source,
            }
            .into()
        })
    }
    fn reset_reftable(
        &self,
        stack: &Stack,
        head: &Head,
        old: Option<rgit_kernel::oid::Oid>,
        new: rgit_kernel::oid::Oid,
        before_publish: impl FnOnce() -> Result<(), Error>,
    ) -> Result<(), Error> {
        let direct = |id: rgit_kernel::oid::Oid| RefValue::Direct(id.as_bytes().to_vec());
        let (name, checks) = match head {
            Head::Branch(name) => (
                name.clone(),
                vec![(HEAD.to_vec(), Some(RefValue::Symbolic(name.clone())))],
            ),
            Head::Detached(_) => (HEAD.to_vec(), Vec::new()),
        };
        let mut log = self.table_log(b"reset: moving HEAD")?;
        if let Some(old) = old {
            log.old = old.as_bytes().to_vec();
        }
        log.new = new.as_bytes().to_vec();
        let mut logs = vec![LogChange {
            name: HEAD.to_vec(),
            value: Some(log.clone()),
        }];
        if name != HEAD {
            logs.push(LogChange {
                name: name.clone(),
                value: Some(log),
            });
        }
        let mut changes = vec![Change {
            name,
            expected: old.map(direct),
            value: direct(new),
        }];
        let guard = self.worktrees_lock()?;
        let head_lock = self.store.lock_ref(&self.git, HEAD)?;
        self.check_head(head, old)?;
        if let Some(old) = old {
            changes.push(Change {
                name: b"ORIG_HEAD".to_vec(),
                expected: stack.reference(b"ORIG_HEAD").map_err(boxed)?,
                value: direct(old),
            });
        }
        let fold = self.store.settings().ignore_case;
        stack
            .update_scripting(&changes, &logs, &checks, fold, || {
                guard.confirm_ownership()?;
                head_lock.confirm_ownership()?;
                before_publish().map_err(Into::into)
            })
            .map_err(boxed)
    }
}

impl crate::Repository {
    /// Build a read-only checkout projection for cat-file. A batch shares
    /// a cache of worktree and info attributes. Git does not fall back to
    /// the index for a missing .gitattributes in this plumbing mode.
    pub fn checkout_filter(&self) -> impl FnMut(&[u8], Vec<u8>) -> Result<Vec<u8>, Error> + '_ {
        let mut attributes = crate::store::attributes::AttributeCache::default();
        move |path, bytes| {
            crate::inspection::validate_path(path)?;
            let (attrs, _) = attributes.query(&self.inner, path, false, |_| Ok(None))?;
            let config = crate::conversion::Config::read(&self.inner)?;
            let data = crate::conversion::Conversion::new(config, &attrs)?.checkout(bytes)?;
            let filtered = crate::filter::convert(
                &self.inner,
                attrs.get(b"filter".as_slice()),
                crate::filter::Direction::Smudge,
                path,
                &data,
            )?;
            Ok(filtered.unwrap_or(data))
        }
    }

    /// A symlink stores the link target verbatim even if attributes match.
    pub fn checkout_regular_blob(&self, treeish: &crate::BStr, path: &[u8]) -> Result<bool, Error> {
        crate::inspection::validate_path(path)?;
        let id = self.resolve(treeish)?;
        let mut objects = crate::inspection::InspectionObjects::new(self, &self.common_anchor()?)?;
        let tree = objects.tree_id(id, self.object_hash())?;
        let (mode, _) = crate::inspection::find_tree_entry(&mut objects, tree, path)?
            .ok_or_else(|| Error::InvalidPath(path.to_vec()))?;
        Ok(matches!(mode, TreeMode::File | TreeMode::Executable))
    }
}
