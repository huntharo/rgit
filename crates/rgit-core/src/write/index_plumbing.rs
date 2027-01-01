//! Index plumbing plans changes against a snapshot and publishes under index.lock.

use std::collections::{BTreeMap, BTreeSet};
use std::time::SystemTime;

use crate::diff::{Version, WorktreeRead};
use crate::diff_plumbing::tree_snapshot;
use crate::fsx::Anchor;
use crate::inspection::{
    IndexState, InspectionObjects, StoredEntry, entries, validate_index_paths, validate_path,
};
use crate::{BStr, Error, IndexEntry, ObjectId, ObjectKind, Repository};
use rgit_kernel::merge::{EntryPlan, Stages, file_directory_conflicts, resolve_entry};

use super::{
    LocalRepository, LockFile,
    branch::{WorkflowError, join},
    failpoint,
    object::check_object_store,
    refs::RefAnchors,
    sparse_checkout::{SparseWorking, install_sparse_trees},
    switch::{Checkout, IndexSnapshot, Leaf, Tree, encode_index_with, entry, validate_names},
};

#[derive(Default)]
pub struct ReadTreeOptions<'a> {
    pub update_worktree: bool,
    pub dry_run: bool,
    pub recursive: bool,
    pub no_sparse_checkout: bool,
    /// A worktree-relative alternate index, or an index directly inside .git.
    pub index_file: Option<&'a [u8]>,
}

pub enum ReadTreeMode<'a> {
    Replace,
    Empty,
    Reset,
    Merge,
    Prefix(&'a [u8]),
}

pub enum IndexEdit<'a> {
    Worktree {
        path: &'a [u8],
        executable: Option<bool>,
    },
    Remove(&'a [u8]),
    Cache {
        path: &'a [u8],
        mode: u32,
        id: ObjectId,
    },
    CacheStage {
        path: &'a [u8],
        mode: u32,
        id: ObjectId,
        stage: u8,
    },
    Flags {
        path: &'a [u8],
        skip_worktree: Option<bool>,
        assume_unchanged: Option<bool>,
    },
    /// Restore the conflict stages recorded when `path` was resolved.
    Unresolve(&'a [u8]),
}

#[derive(Default)]
pub struct UpdateIndexOptions {
    /// Re-read only stage-zero entries that differ from HEAD and match the pathspecs.
    pub again: Option<Vec<Vec<u8>>>,
    pub add: bool,
    pub remove: bool,
    pub version: Option<u8>,
    pub split: crate::SplitRequest,
    pub untracked: crate::UntrackedRequest,
}

#[derive(Default)]
pub struct RefreshOptions {
    pub really: bool,
    pub ignore_missing: bool,
    pub ignore_submodules: bool,
    pub unmerged: bool,
}

pub enum RefreshIssue {
    NeedsUpdate(Vec<u8>),
    NeedsMerge(Vec<u8>),
}

type IndexRows = BTreeMap<(Vec<u8>, u8), StoredEntry>;

impl Repository {
    /// Write the index, or a subtree selected relative to the repository root.
    pub fn write_tree(&self, missing_ok: bool, prefix: Option<&[u8]>) -> Result<ObjectId, Error> {
        let _fsync = self.enter_fsync_policy()?;
        let anchors = RefAnchors::open(self)?;
        check_object_store(&anchors.common)?;
        let prefix = prefix
            .filter(|path| !path.is_empty())
            .map(tree_prefix)
            .transpose()?;
        if self.config_bool("core.sparsecheckout")? != Some(true)
            && self.config_bool("index.sparse")? != Some(true)
        {
            let index = self.read_tree_index(&anchors.git)?;
            if index.view.fully_staged() {
                let mut plan = self.plan_index_view(
                    &anchors,
                    index,
                    super::commit::TreeInput::WriteTree { prefix, missing_ok },
                )?;
                self.write_planned_trees(&anchors.common, &plan)?;
                plan.refresh_index(&anchors.git);
                return Ok(plan.root);
            }
        }
        let (_, state) = snapshot(self, &anchors.git)?;
        if state.entries.iter().any(|row| row.stage != 0) {
            return Err(Error::UnmergedIndex);
        }
        let prefix = prefix.map(|path| [path, b"/"].concat());
        let mut files = Vec::new();
        let mut checked = BTreeSet::new();
        for row in &state.entries {
            if row.intent_to_add {
                continue;
            }
            let path = match &prefix {
                Some(prefix) => match row.path.strip_prefix(prefix.as_slice()) {
                    Some(path) if !path.is_empty() => path,
                    _ => continue,
                },
                None => &row.path,
            };
            if row.mode != 0o160000 && checked.insert(row.id) && !missing_ok {
                self.require_kind(&anchors, row.id, ObjectKind::Blob)?;
            }
            files.push((path, row.mode, row.id));
        }
        if prefix.is_some() && files.is_empty() {
            return Err(
                WorkflowError::Malformed("write-tree prefix does not name a directory").into(),
            );
        }
        let plan = Self::plan_trees(self.object_hash(), &files)?;
        self.write_planned_trees(&anchors.common, &plan)?;
        Ok(plan.root)
    }

    /// Replace, combine, or extend the index. Checkout uses the same anchored
    /// file plan and preimage checks as switch.
    pub fn read_tree(
        &self,
        mode: ReadTreeMode<'_>,
        revisions: &[Vec<u8>],
        update_worktree: bool,
    ) -> Result<(), Error> {
        self.read_tree_with_dry_run(mode, revisions, update_worktree, false)
    }

    /// In dry-run mode validate the merge and checkout before any publication,
    /// including the creation of a new split-index base.
    pub fn read_tree_with_dry_run(
        &self,
        mode: ReadTreeMode<'_>,
        revisions: &[Vec<u8>],
        update_worktree: bool,
        dry_run: bool,
    ) -> Result<(), Error> {
        self.read_tree_with_submodules(mode, revisions, update_worktree, dry_run, false)
    }

    pub fn read_tree_with_submodules(
        &self,
        mode: ReadTreeMode<'_>,
        revisions: &[Vec<u8>],
        update_worktree: bool,
        dry_run: bool,
        recursive: bool,
    ) -> Result<(), Error> {
        self.read_tree_with_options(
            mode,
            revisions,
            ReadTreeOptions {
                update_worktree,
                dry_run,
                recursive,
                ..Default::default()
            },
        )
    }

    pub fn read_tree_with_options(
        &self,
        mode: ReadTreeMode<'_>,
        revisions: &[Vec<u8>],
        options: ReadTreeOptions<'_>,
    ) -> Result<(), Error> {
        let _fsync = self.enter_fsync_policy()?;
        let ReadTreeOptions {
            update_worktree,
            dry_run,
            recursive,
            no_sparse_checkout,
            index_file,
        } = options;
        let valid_count = match mode {
            ReadTreeMode::Replace => !revisions.is_empty(),
            ReadTreeMode::Empty => revisions.is_empty(),
            ReadTreeMode::Merge => (1..=8).contains(&revisions.len()),
            ReadTreeMode::Reset | ReadTreeMode::Prefix(_) => revisions.len() == 1,
        };
        if !valid_count
            || (update_worktree && matches!(mode, ReadTreeMode::Replace | ReadTreeMode::Empty))
        {
            return Err(WorkflowError::Malformed("read-tree operands").into());
        }
        let anchors = RefAnchors::open(self)?;
        let local = local(self, &anchors)?;
        let (index_root, index_name) = match index_file {
            None | Some(b".git/index") => (&anchors.git, b"index".as_slice()),
            Some(path) => {
                if update_worktree || !matches!(mode, ReadTreeMode::Replace | ReadTreeMode::Empty) {
                    return Err(Error::UnsupportedCapability(
                        "alternate index merge or checkout",
                    ));
                }
                if let Some(name) = path.strip_prefix(b".git/") {
                    validate_path(name)?;
                    if name.contains(&b'/') || name.ends_with(b".lock") {
                        return Err(Error::InvalidPath(path.to_vec()));
                    }
                    (&anchors.git, name)
                } else {
                    validate_path(path)?;
                    (local.workdir()?, path)
                }
            }
        };
        let snapshot = IndexSnapshot::read_at(index_root, index_name)?;
        let sparse = super::sparse_checkout::SparseWorking::open(self, &anchors.git)?;
        let state = decode_snapshot(
            self,
            &snapshot,
            matches!(mode, ReadTreeMode::Replace | ReadTreeMode::Empty),
        )?;
        if matches!(mode, ReadTreeMode::Merge | ReadTreeMode::Prefix(_))
            && state.entries.iter().any(|row| row.stage != 0)
        {
            return Err(Error::UnmergedIndex);
        }
        let mut before = stage_zero(state.entries.iter());
        if update_worktree && matches!(mode, ReadTreeMode::Reset) {
            for row in state.entries.iter().filter(|row| row.stage != 0) {
                let leaf = Leaf {
                    oid: row.id.oid(),
                    mode: row.mode,
                };
                before.entry(row.path.clone()).or_insert(leaf);
            }
        }
        let mut objects = InspectionObjects::new(self, &anchors.common)?;
        let db = self.inner.object_database()?;
        let mut reader = crate::store::odb::ReadSession::new(&db);
        let mut directories = None;
        let trees = revisions
            .iter()
            .map(|rev| {
                let id = self.resolve(BStr::new(rev))?;
                let (root, _) = reader.peel(id.oid(), Some(ObjectKind::Tree.kernel()))?;
                local.sync_object(root)?;
                if revisions.len() == 1
                    && matches!(mode, ReadTreeMode::Replace | ReadTreeMode::Reset)
                {
                    let target = local.walk_checkout_tree(&mut reader, root, false, None)?;
                    let (leaves, dirs) = target.into_parts();
                    directories = Some(dirs);
                    Ok(leaves)
                } else {
                    tree_snapshot(self, &mut objects, root.into(), true, &[]).map(to_tree)
                }
            })
            .collect::<Result<Vec<_>, Error>>()?;
        let mut next = read_rows(&mode, &before, &trees, snapshot.bytes().is_none())?;
        for row in &state.entries {
            let key = (row.path.clone(), row.stage);
            if row.stage == 0
                && !matches!(
                    mode,
                    ReadTreeMode::Replace | ReadTreeMode::Reset | ReadTreeMode::Empty
                )
                && next
                    .get(&key)
                    .is_some_and(|new| new.id == row.id && new.mode == row.mode)
            {
                next.insert(key, StoredEntry::from(row.kernel_entry()));
            }
        }
        validate_names(
            &local,
            next.values()
                .filter(|row| row.stage == 0)
                .map(|row| row.path.as_slice()),
        )?;
        // An index-only merge still checks tracked content before discarding
        // the index version. A missing file may be carried through the merge.
        if matches!(mode, ReadTreeMode::Merge) && !update_worktree && self.work_dir().is_some() {
            let tracked = entries(&state);
            let mut reader =
                WorktreeRead::new(self, local.workdir()?, &anchors.common, &tracked, [])?;
            for row in &tracked {
                if next
                    .get(&(row.path.clone(), 0))
                    .is_none_or(|new| new.id != row.id || new.mode != row.mode)
                    && let Some((code, _)) = reader.change(row)?
                    && code != b'D'
                {
                    return Err(WorkflowError::ChangedPath(row.path.clone()).into());
                }
            }
        }
        if update_worktree && let Some(sparse) = &sparse {
            let mut rules = sparse.rules()?;
            if !no_sparse_checkout {
                for row in next.values_mut() {
                    row.skip_worktree = row.stage == 0 && !rules.includes(&row.path)?;
                }
            }
            for row in &state.entries {
                if row.skip_worktree {
                    before.remove(&row.path);
                }
            }
        }
        let mut verified = BTreeSet::new();
        objects.prefetch(
            next.values()
                .filter(|row| row.mode != 0o160000 && !row.intent_to_add)
                .map(|row| row.id),
        )?;
        for row in next.values() {
            if row.mode != 0o160000
                && !row.intent_to_add
                && verified.insert(row.id)
                && self.require_kind(&anchors, row.id, ObjectKind::Blob)?
            {
                local.sync_object(row.id.oid())?;
            }
        }
        // Like Git, rebuilding the index from trees discards resolve-undo data.
        let bytes = index_bytes(self, state.version, &next, &[])?;
        let bytes = if let Some(dirs) = directories {
            crate::store::index::cache_tree::Cache::prime(self.object_hash(), bytes, &dirs)?
        } else {
            bytes
        };
        let checkout = if update_worktree {
            self.inspection_execution_policy()?;
            let wt = local.workdir()?;
            let mut after = stage_zero(next.values().filter(|row| !row.skip_worktree));
            for row in next.values().filter(|row| row.stage != 0) {
                if let Some(ours) = before.get(&row.path) {
                    after.insert(row.path.clone(), *ours);
                }
            }
            let mut affected = before
                .keys()
                .chain(after.keys())
                .filter(|path| before.get(*path) != after.get(*path))
                .cloned()
                .collect::<BTreeSet<_>>();
            let reset = matches!(mode, ReadTreeMode::Reset);
            if reset {
                affected.extend(after.keys().cloned());
            }
            if state.entries.iter().any(|row| {
                affected.contains(&row.path)
                    && (row.assume_valid
                        || (row.skip_worktree && sparse.is_none())
                        || row.intent_to_add)
            }) {
                return Err(Error::UnsupportedCapability(
                    "checkout of special index entries",
                ));
            }
            let db = local.store.object_database()?;
            let plan = Checkout::new(&local, Some(wt), &before, &after, &affected, !reset, &db)?;
            if !reset {
                plan.refuse_untracked_overwrites(&before)?;
            }
            let donors = super::cow::Donors::discover(&local, wt, true)?;
            let children =
                super::submodule::checkout_children(recursive.then_some(self), &after, reset)?;
            Some((wt, plan, donors, children, reset))
        } else {
            None
        };

        if dry_run {
            return Ok(());
        }
        let bytes = crate::index_ext::policy::finish_with(
            &self.inner,
            &anchors.git,
            snapshot.bytes(),
            bytes,
            crate::SplitRequest::Config,
            crate::UntrackedRequest::Config,
        )?;
        failpoint("read-tree.before-lock")?;
        let lock = prepare(index_root, &snapshot, &bytes)?;
        failpoint("read-tree.before-worktree")?;
        confirm(index_root, &snapshot, &lock)?;
        if let Some((wt, checkout, donors, children, reset)) = checkout {
            super::submodule::project_children(&children, reset)?;
            checkout.apply(wt, donors.as_ref())?;
            let finish = || {
                failpoint("read-tree.after-worktree")?;
                confirm(index_root, &snapshot, &lock)?;
                lock.publish_synced()
            };
            finish().map_err(|source| WorkflowError::Interrupted {
                stage: "read-tree worktree publication began; repeat read-tree --reset -u with the desired tree to recover",
                source,
            }.into())
        } else {
            lock.publish_synced()
        }
    }

    /// Refresh cached stat data for clean worktree paths without staging content.
    pub fn refresh_index(&self) -> Result<Vec<RefreshIssue>, Error> {
        self.refresh_index_with_assumed(false)
    }

    /// With --really-refresh also check assume-unchanged paths and revoke
    /// that promise if the worktree no longer matches the index.
    pub fn refresh_index_with_assumed(&self, really: bool) -> Result<Vec<RefreshIssue>, Error> {
        self.refresh_index_with_options(RefreshOptions {
            really,
            ..Default::default()
        })
    }

    pub fn refresh_index_with_options(
        &self,
        options: RefreshOptions,
    ) -> Result<Vec<RefreshIssue>, Error> {
        let _fsync = self.enter_fsync_policy()?;
        let anchors = RefAnchors::open(self)?;
        let local = local(self, &anchors)?;
        let sparse = SparseWorking::open(self, &anchors.git)?;
        let snapshot = IndexSnapshot::read(&anchors.git)?;
        let mut state = snapshot.decode_for_projection(&local, sparse.is_some())?;
        if state.entries.is_empty() {
            return Ok(Vec::new());
        }
        self.inspection_execution_policy()?;
        let tracked = entries(&state);
        let mut reader = WorktreeRead::new(self, local.workdir()?, &anchors.common, &tracked, [])?;
        let mut issues = Vec::new();
        let mut changed = false;
        for (row, tracked) in state.entries.iter_mut().zip(&tracked) {
            if row.stage != 0 {
                if !options.unmerged
                    && !matches!(issues.last(), Some(RefreshIssue::NeedsMerge(path)) if *path == row.path)
                {
                    issues.push(RefreshIssue::NeedsMerge(row.path.clone()));
                }
                continue;
            }
            if row.skip_worktree
                || (row.assume_valid && !options.really)
                || (row.mode == 0o160000 && options.ignore_submodules)
            {
                continue;
            }
            if row.mode == 0o160000 {
                let wt = local.workdir()?;
                let clean = match wt.lstat(&row.path)?.map(|meta| meta.kind) {
                    None => options.ignore_missing,
                    Some(crate::fsx::Kind::Dir) => {
                        match crate::submodule::open_child(wt, &anchors.common, &row.path)? {
                            None => true,
                            Some(child) => {
                                child.inner.head_id()?.is_none_or(|id| id == row.id.oid())
                            }
                        }
                    }
                    Some(_) => false,
                };
                if !clean {
                    issues.push(RefreshIssue::NeedsUpdate(row.path.clone()));
                }
                continue;
            }
            match reader.version_with_stat(tracked, true)? {
                Some((version, stat))
                    if !row.intent_to_add && version.id == row.id && version.mode == row.mode =>
                {
                    changed |= row.stat != stat;
                    row.stat = stat;
                }
                None if options.ignore_missing => continue,
                _ => {
                    changed |= row.assume_valid;
                    row.assume_valid = false;
                    // Refreshing a clean sibling can advance the index timestamp.
                    // Never let that make a dirty, same-size rewrite look clean.
                    if state
                        .modified
                        .duration_since(SystemTime::UNIX_EPOCH)
                        .is_ok_and(|t| u64::from(row.stat.mtime.secs) >= t.as_secs())
                    {
                        row.stat.size = 0;
                    }
                    issues.push(RefreshIssue::NeedsUpdate(row.path.clone()));
                }
            }
        }
        if changed {
            let (bytes, trees) = plan_refreshed(sparse.as_ref(), state)?;
            let bytes = crate::index_ext::policy::finish_with(
                &self.inner,
                &anchors.git,
                snapshot.bytes(),
                bytes,
                crate::SplitRequest::Config,
                crate::UntrackedRequest::Config,
            )?;
            if !trees.is_empty() {
                check_object_store(&anchors.common)?;
                install_sparse_trees(&anchors.common, self.object_hash(), trees)?;
            }
            publish_update(&anchors.git, &snapshot, &bytes)?;
        }
        Ok(issues)
    }

    /// Apply ls-tree or ls-files stage records as one index transaction.
    pub fn update_index_info(&self, input: &[u8], nul: bool) -> Result<(), Error> {
        if input.is_empty() {
            return Ok(());
        }
        let delimiter = if nul { 0 } else { b'\n' };
        let records = input
            .strip_suffix(&[delimiter])
            .unwrap_or(input)
            .split(|&byte| byte == delimiter)
            .map(|record| parse_index_info(record, self.object_hash(), nul))
            .collect::<Result<Vec<_>, _>>()?;
        let edits = records
            .iter()
            .map(|(path, mode, id, stage)| {
                if *mode == 0 {
                    IndexEdit::Remove(path)
                } else {
                    IndexEdit::CacheStage {
                        path,
                        mode: *mode,
                        id: *id,
                        stage: *stage,
                    }
                }
            })
            .collect::<Vec<_>>();
        self.update_index(&edits, UpdateIndexOptions::default())
    }

    /// complete index becomes visible.
    pub fn update_index(
        &self,
        edits: &[IndexEdit<'_>],
        options: UpdateIndexOptions,
    ) -> Result<(), Error> {
        let _fsync = self.enter_fsync_policy()?;
        if edits.is_empty()
            && options.again.is_none()
            && options.version.is_none()
            && options.split == crate::SplitRequest::Config
            && options.untracked == crate::UntrackedRequest::Config
        {
            return Ok(());
        }
        if options
            .version
            .is_some_and(|version| !matches!(version, 2..=4))
        {
            return Err(Error::UnsupportedCapability("index version"));
        }
        let anchors = RefAnchors::open(self)?;
        let local = local(self, &anchors)?;
        let sparse = SparseWorking::open(self, &anchors.git)?;
        let snapshot = IndexSnapshot::read(&anchors.git)?;
        let mut state = snapshot.decode_for_projection(&local, sparse.is_some())?;
        if options.split == crate::SplitRequest::Enable
            && sparse.as_ref().is_some_and(|s| s.is_sparse_index())
        {
            return Err(Error::UnsupportedCapability(
                "split index with sparse index",
            ));
        }
        // Select from the same snapshot that publication will compare under index.lock.
        let selected;
        let reupdate;
        let edits = if let Some(paths) = &options.again {
            if !edits.is_empty() {
                return Err(Error::UnsupportedCapability("explicit edits with --again"));
            }
            let head = to_tree(self.head_entries(&anchors.git, &anchors.common)?);
            let specs = crate::pathspec::Pathspecs::with_attributes(&self.inner, paths)?;
            let mut changed = Vec::new();
            for row in &state.entries {
                if row.stage == 0
                    && head
                        .get(&row.path)
                        .is_none_or(|old| old.oid != row.id.oid() || old.mode != row.mode)
                    && specs.is_match(&row.path)?
                {
                    changed.push(row.path.clone());
                }
            }
            selected = changed;
            reupdate = selected
                .iter()
                .map(|path| IndexEdit::Worktree {
                    path,
                    executable: None,
                })
                .collect::<Vec<_>>();
            reupdate.as_slice()
        } else {
            edits
        };
        let mut inspected = entries(&state);
        let mut working = BTreeSet::new();
        for edit in edits {
            let path = match edit {
                IndexEdit::Worktree { path, .. } => {
                    working.insert(*path);
                    *path
                }
                IndexEdit::Cache { path, .. }
                | IndexEdit::CacheStage { path, .. }
                | IndexEdit::Flags { path, .. }
                | IndexEdit::Unresolve(path)
                | IndexEdit::Remove(path) => *path,
            };
            validate_path(path)?;
        }
        for path in working {
            inspected.push(worktree_entry(path, None, self.object_hash()));
        }
        let mut reader = if edits
            .iter()
            .any(|edit| matches!(edit, IndexEdit::Worktree { .. }))
        {
            self.inspection_execution_policy()?;
            Some(WorktreeRead::new(
                self,
                local.workdir()?,
                &anchors.common,
                &inspected,
                [],
            )?)
        } else {
            None
        };
        super::index::smudge_racy_entries(
            &mut state,
            snapshot.bytes().is_some(),
            local.workdir().ok().map(|wt| (wt, &local.store)),
        );
        let mut resolve_undo = std::mem::take(&mut state.resolve_undo);
        let mut rows: IndexRows = state
            .entries
            .into_iter()
            .map(|row| ((row.path.clone(), row.stage), row))
            .collect();
        let mut blobs = BTreeMap::new();
        let mut existing = BTreeSet::new();
        for edit in edits {
            match *edit {
                IndexEdit::Remove(path) => remove_path(&mut rows, path),
                IndexEdit::Unresolve(path) => {
                    let unmerged = (1..=3).any(|stage| rows.contains_key(&(path.to_vec(), stage)));
                    if !unmerged && let Some(record) = resolve_undo.take(path) {
                        remove_path(&mut rows, path);
                        for (stage, slot) in (1..=3).zip(record.stages) {
                            if let Some((mode, oid)) = slot {
                                add_stage(&mut rows, path, Leaf { mode, oid }, stage);
                            }
                        }
                    }
                }
                IndexEdit::Flags {
                    path,
                    skip_worktree,
                    assume_unchanged,
                } => {
                    let row = rows
                        .get_mut(&(path.to_vec(), 0))
                        .ok_or_else(|| WorkflowError::ChangedPath(path.to_vec()))?;
                    if let Some(skip) = skip_worktree {
                        row.skip_worktree = skip;
                    }
                    if let Some(assume) = assume_unchanged {
                        row.assume_valid = assume;
                    }
                }
                IndexEdit::Cache { path, mode, id }
                | IndexEdit::CacheStage { path, mode, id, .. } => {
                    let (stage, add) = match *edit {
                        IndexEdit::CacheStage { stage, .. } => (stage, true),
                        _ => (0, options.add),
                    };
                    if !matches!(mode, 0o100644 | 0o100755 | 0o120000 | 0o160000)
                        || id.kind() != self.object_hash()
                        || id.is_null()
                        || stage > 3
                    {
                        return Err(WorkflowError::Malformed("cacheinfo mode or object ID").into());
                    }
                    if mode != 0o160000
                        && !blobs.contains_key(&id)
                        && existing.insert(id)
                        && self.require_kind(&anchors, id, ObjectKind::Blob)?
                    {
                        local.sync_object(id.oid())?;
                    }
                    let leaf = Leaf {
                        mode,
                        oid: id.oid(),
                    };
                    if stage == 0 {
                        insert(&mut rows, path, leaf, add)?;
                    } else {
                        if rows.contains_key(&(path.to_vec(), 0)) {
                            return Err(WorkflowError::Malformed(
                                "index-info conflict stages require removing stage zero",
                            )
                            .into());
                        }
                        insert_stage(&mut rows, path, leaf, stage)?;
                    }
                }
                IndexEdit::Worktree { path, executable } => {
                    let previous = rows.get(&(path.to_vec(), 0));
                    if previous.is_some_and(|row| row.skip_worktree) {
                        if options.remove {
                            remove_path(&mut rows, path);
                        }
                        continue;
                    }
                    let wt = local.workdir()?;
                    if wt
                        .lstat(path)?
                        .is_some_and(|meta| meta.kind == crate::fsx::Kind::Dir)
                    {
                        let child = crate::submodule::open_child(wt, &anchors.common, path)?
                            .ok_or_else(|| WorkflowError::ChangedPath(path.to_vec()))?;
                        if executable.is_some() || child.object_hash() != self.object_hash() {
                            return Err(Error::UnsupportedCapability("incompatible gitlink"));
                        }
                        let oid = child
                            .inner
                            .head_id()?
                            .ok_or_else(|| WorkflowError::ChangedPath(path.to_vec()))?;
                        insert(
                            &mut rows,
                            path,
                            Leaf {
                                mode: 0o160000,
                                oid,
                            },
                            options.add,
                        )?;
                        continue;
                    }
                    let reader = reader
                        .as_mut()
                        .ok_or(Error::Injected("update-index worktree reader"))?;
                    let input = worktree_entry(path, previous, self.object_hash());
                    match reader.version_with_stat(&input, true)? {
                        Some((Version { mut mode, data, id }, stat)) => {
                            if let Some(executable) = executable {
                                if !matches!(mode, 0o100644 | 0o100755) {
                                    return Err(Error::UnsupportedCapability(
                                        "chmod on non-regular index path",
                                    ));
                                }
                                mode = if executable { 0o100755 } else { 0o100644 };
                            }
                            insert(
                                &mut rows,
                                path,
                                Leaf {
                                    mode,
                                    oid: id.oid(),
                                },
                                options.add,
                            )?;
                            if executable.is_none() {
                                rows.get_mut(&(path.to_vec(), 0))
                                    .ok_or_else(|| WorkflowError::ChangedPath(path.to_vec()))?
                                    .stat = stat;
                            }
                            blobs.insert(id, data);
                        }
                        None if options.remove => remove_path(&mut rows, path),
                        None => return Err(WorkflowError::ChangedPath(path.to_vec()).into()),
                    }
                }
            }
        }
        validate_names(
            &local,
            rows.values()
                .filter(|row| row.stage == 0)
                .map(|row| row.path.as_slice()),
        )?;
        let records =
            resolve_undo.after(rows.keys().map(|(path, stage)| (path.as_slice(), *stage)));
        // V2 and V3 share the same encoding unless extended flags are present.
        let version = match options.version {
            Some(3) => 2,
            other => other.unwrap_or(state.version),
        };
        let named: BTreeSet<_> = rows.values().map(|row| row.id).collect();
        let (bytes, trees) = if let Some(sparse) = sparse.as_ref() {
            validate_index_paths(rows.values())?;
            sparse.plan_stored_index(
                self.object_hash(),
                version,
                rows.into_values().collect(),
                &records,
            )?
        } else {
            (
                index_bytes(self, version, &rows, &records)?,
                BTreeMap::new(),
            )
        };
        let bytes = crate::index_ext::policy::finish_with(
            &self.inner,
            &anchors.git,
            snapshot.bytes(),
            bytes,
            options.split,
            options.untracked,
        )?;
        if !blobs.is_empty() || !trees.is_empty() {
            check_object_store(&anchors.common)?;
        }
        self.install_prepared(
            &anchors.common,
            blobs
                .iter()
                .filter(|(id, _)| named.contains(*id))
                .map(|(&id, data)| (id, ObjectKind::Blob, data.as_slice())),
        )?;
        install_sparse_trees(&anchors.common, self.object_hash(), trees)?;
        publish_update(&anchors.git, &snapshot, &bytes)
    }
}

fn plan_refreshed(
    sparse: Option<&SparseWorking<'_>>,
    state: IndexState,
) -> Result<super::sparse_checkout::SparseIndexPlan, Error> {
    let Some(sparse) = sparse.filter(|s| s.is_sparse_index()) else {
        return Ok((super::index::encode_index(&state)?, BTreeMap::new()));
    };
    let records = state.resolve_undo.after(
        state
            .entries
            .iter()
            .map(|row| (row.path.as_slice(), row.stage)),
    );
    sparse.plan_stored_index(state.hash, state.version, state.entries, &records)
}

fn publish_update(git: &Anchor, snapshot: &IndexSnapshot, bytes: &[u8]) -> Result<(), Error> {
    failpoint("update-index.before-lock")?;
    let lock = prepare(git, snapshot, bytes)?;
    failpoint("update-index.before-publish")?;
    confirm(git, snapshot, &lock)?;
    lock.publish_synced()
}

fn parse_index_info(
    record: &[u8],
    hash: rgit_kernel::oid::HashKind,
    nul: bool,
) -> Result<(Vec<u8>, u32, ObjectId, u8), Error> {
    let invalid = || WorkflowError::Malformed("index-info record");
    let tab = record
        .iter()
        .position(|&byte| byte == b'\t')
        .ok_or_else(invalid)?;
    let path = &record[tab + 1..];
    let fields = record[..tab]
        .splitn(4, |&byte| byte == b' ')
        .collect::<Vec<_>>();
    let (mode, oid, stage) = match fields.as_slice() {
        [mode, oid] | [mode, b"blob" | b"commit" | b"tree", oid] => (*mode, *oid, 0),
        [mode, oid, [stage @ b'0'..=b'3']] => (*mode, *oid, stage - b'0'),
        _ => return Err(invalid().into()),
    };
    let mode = std::str::from_utf8(mode)
        .ok()
        .and_then(|value| u32::from_str_radix(value, 8).ok())
        .ok_or_else(invalid)?;
    let id = ObjectId::from_hex(oid)?;
    if id.kind() != hash || mode == 0 && stage != 0 {
        return Err(invalid().into());
    }
    let path = if !nul && let Some(quoted) = path.strip_prefix(b"\"") {
        match crate::store::attributes::unquote(quoted) {
            Some((decoded, [])) => decoded,
            _ => return Err(invalid().into()),
        }
    } else {
        path.to_vec()
    };
    Ok((path, mode, id, stage))
}

fn local(repo: &Repository, anchors: &RefAnchors) -> Result<LocalRepository, Error> {
    let local = LocalRepository::from_store(crate::store::Repository::discover_transport(
        repo.work_dir().unwrap_or_else(|| repo.git_dir()),
    )?)?;
    if anchors.git.id()? != local.git.id()? || anchors.common.id()? != local.common.id()? {
        return Err(WorkflowError::Conflict(b"repository roots".to_vec()).into());
    }
    Ok(local)
}

pub(super) fn snapshot(
    repo: &Repository,
    git: &Anchor,
) -> Result<(IndexSnapshot, IndexState), Error> {
    for key in ["core.sparsecheckout", "index.sparse"] {
        if repo.config_bool(key)? == Some(true) {
            return Err(Error::UnsupportedCapability("sparse index"));
        }
    }
    let snapshot = IndexSnapshot::read(git)?;
    let state = decode_snapshot(repo, &snapshot, false)?;
    Ok((snapshot, state))
}

fn decode_snapshot(
    repo: &Repository,
    snapshot: &IndexSnapshot,
    allow_empty: bool,
) -> Result<IndexState, Error> {
    let bytes = snapshot
        .bytes()
        .filter(|data| !allow_empty || !data.is_empty());
    let mut state = match bytes {
        Some(bytes) => repo.decode_index(bytes, snapshot.modified())?,
        None => IndexState {
            fsmonitor: None,
            resolve_undo: Default::default(),
            cache_tree: Vec::new(),
            entries: Vec::new(),
            hash: repo.object_hash(),
            version: 2,
            modified: SystemTime::UNIX_EPOCH,
        },
    };
    state.version = repo.index_write_version(bytes)?;
    Ok(state)
}

fn tree_prefix(prefix: &[u8]) -> Result<&[u8], Error> {
    let prefix = prefix.strip_suffix(b"/").unwrap_or(prefix);
    validate_path(prefix)?;
    Ok(prefix)
}

fn stage_zero<'a>(rows: impl Iterator<Item = &'a StoredEntry>) -> Tree {
    rows.filter(|row| row.stage == 0)
        .map(|row| {
            (
                row.path.clone(),
                Leaf {
                    mode: row.mode,
                    oid: row.id.oid(),
                },
            )
        })
        .collect()
}

fn to_tree(rows: Vec<IndexEntry>) -> Tree {
    rows.into_iter()
        .map(|row| {
            (
                row.path,
                Leaf {
                    mode: row.mode,
                    oid: row.id.oid(),
                },
            )
        })
        .collect()
}

fn add_stage(rows: &mut IndexRows, path: &[u8], leaf: Leaf, stage: u8) {
    rows.insert(
        (path.to_vec(), stage),
        StoredEntry::from(rgit_kernel::index::Entry {
            stage,
            ..entry(path, leaf)
        }),
    );
}

fn read_rows(
    mode: &ReadTreeMode<'_>,
    before: &Tree,
    trees: &[Tree],
    absent: bool,
) -> Result<IndexRows, Error> {
    let mut rows = BTreeMap::new();
    match (mode, trees) {
        (ReadTreeMode::Empty, []) => {}
        (ReadTreeMode::Prefix(prefix), [tree]) => {
            let prefix = if prefix.is_empty() {
                *prefix
            } else {
                tree_prefix(prefix)?
            };
            for (path, &leaf) in before {
                add_stage(&mut rows, path, leaf, 0);
            }
            for (path, &leaf) in tree {
                let path = join(prefix, path);
                if before.contains_key(&path) {
                    return Err(WorkflowError::ChangedPath(path).into());
                }
                add_stage(&mut rows, &path, leaf, 0);
            }
        }
        (ReadTreeMode::Merge, [old, new]) => {
            let paths: BTreeSet<_> = before.keys().chain(old.keys()).chain(new.keys()).collect();
            for path in paths {
                let (index, old, new) = (before.get(path), old.get(path), new.get(path));
                let result = if index == new || old == new && !absent {
                    index
                } else if index == old || absent {
                    new
                } else {
                    return Err(WorkflowError::ChangedPath(path.clone()).into());
                };
                if let Some(&leaf) = result {
                    add_stage(&mut rows, path, leaf, 0);
                }
            }
        }
        (ReadTreeMode::Merge, [bases @ .., ours, theirs]) if !bases.is_empty() => {
            let tree_paths = || trees.iter().flat_map(|tree| tree.keys());
            let paths: BTreeSet<_> = before.keys().chain(tree_paths()).collect();
            // Detect directory replacements before reducing paths to leaves.
            let clashes = file_directory_conflicts(tree_paths().map(Vec::as_slice));
            for path in paths {
                let ours = ours.get(path).copied();
                let theirs = theirs.get(path).copied();
                let matches = |side| bases.iter().any(|base| base.get(path).copied() == side);
                let (our_match, their_match) = (matches(ours), matches(theirs));
                // Either side can match any common ancestor. If both match
                // distinct ancestors, there is no unique stage-one version.
                let base = match (our_match, their_match) {
                    (true, false) => ours,
                    (false, true) => theirs,
                    (true, true) => None,
                    (false, false) => bases.iter().find_map(|tree| tree.get(path).copied()),
                };
                let stages = Stages { base, ours, theirs };
                // A staged copy of the incoming side already incorporates
                // the only change when our side still matches the base.
                if our_match
                    && !their_match
                    && let Some(leaf) = theirs
                    && before.get(path) == Some(&leaf)
                {
                    add_stage(&mut rows, path, leaf, 0);
                    continue;
                }
                if before
                    .get(path)
                    .is_some_and(|leaf| Some(*leaf) != stages.ours)
                {
                    return Err(WorkflowError::ChangedPath(path.clone()).into());
                }
                let blocked = clashes.contains(path.as_slice())
                    || super::branch::parents(path).any(|parent| clashes.contains(parent));
                let trivial = (ours.is_some() && ours == theirs)
                    || (!blocked
                        && our_match != their_match
                        && if our_match {
                            theirs.is_some()
                        } else {
                            ours.is_some()
                        });
                if trivial && let EntryPlan::Resolved(leaf) = resolve_entry(stages) {
                    if let Some(leaf) = leaf {
                        add_stage(&mut rows, path, leaf, 0);
                    }
                } else {
                    for (stage, leaf) in [(1, stages.base), (2, stages.ours), (3, stages.theirs)] {
                        if let Some(leaf) = leaf {
                            add_stage(&mut rows, path, leaf, stage);
                        }
                    }
                }
            }
        }
        (ReadTreeMode::Replace, trees) => {
            for tree in trees {
                for (path, &leaf) in tree {
                    add_stage(&mut rows, path, leaf, 0);
                }
            }
        }
        (_, [tree]) => {
            for (path, &leaf) in tree {
                add_stage(&mut rows, path, leaf, 0);
            }
        }
        _ => return Err(WorkflowError::Malformed("read-tree operands").into()),
    }
    Ok(rows)
}

fn index_bytes(
    repo: &Repository,
    version: u8,
    rows: &IndexRows,
    records: &[rgit_kernel::resolve_undo::Record],
) -> Result<Vec<u8>, Error> {
    validate_index_paths(rows.values())?;
    let entries = rows
        .values()
        .map(StoredEntry::kernel_entry)
        .collect::<Vec<_>>();
    encode_index_with(repo.object_hash(), version, &entries, records)
}

fn prepare<'a>(
    git: &'a Anchor,
    snapshot: &IndexSnapshot,
    bytes: &[u8],
) -> Result<LockFile<'a>, Error> {
    let mut lock = LockFile::acquire_at(git, &snapshot.name, crate::fsx::FsyncComponent::Index)?;
    snapshot.confirm(git)?;
    lock.write_all(bytes)?;
    lock.sync_content()?;
    Ok(lock)
}

fn confirm(git: &Anchor, snapshot: &IndexSnapshot, lock: &LockFile<'_>) -> Result<(), Error> {
    snapshot.confirm(git)?;
    lock.confirm_ownership()
}

fn remove_path(rows: &mut IndexRows, path: &[u8]) {
    for stage in 0..=3 {
        rows.remove(&(path.to_vec(), stage));
    }
}

fn insert(rows: &mut IndexRows, path: &[u8], leaf: Leaf, add: bool) -> Result<(), Error> {
    if !add && !(0..=3).any(|stage| rows.contains_key(&(path.to_vec(), stage))) {
        return Err(WorkflowError::ChangedPath(path.to_vec()).into());
    }
    insert_stage(rows, path, leaf, 0)
}

fn insert_stage(rows: &mut IndexRows, path: &[u8], leaf: Leaf, stage: u8) -> Result<(), Error> {
    let value = StoredEntry::from(rgit_kernel::index::Entry {
        stage,
        ..entry(path, leaf)
    });
    rgit_kernel::index::insert_stage(rows, path, stage, value)?;
    Ok(())
}

fn worktree_entry(
    path: &[u8],
    previous: Option<&StoredEntry>,
    hash: rgit_kernel::oid::HashKind,
) -> IndexEntry {
    IndexEntry {
        path: path.to_vec(),
        mode: previous.map_or(0o100644, |row| row.mode),
        id: previous.map_or(ObjectId::null(hash), |row| row.id),
        stage: 0,
        assume_unchanged: false,
        skip_worktree: false,
        intent_to_add: previous.is_none_or(|row| row.intent_to_add),
    }
}

#[derive(Clone, Copy, Default)]
pub enum CheckoutIndexStage {
    #[default]
    Merged,
    Conflict(u8),
    All,
}

#[derive(Default)]
pub struct CheckoutIndexOptions<'a> {
    pub all: bool,
    pub force: bool,
    pub refresh: bool,
    pub no_create: bool,
    pub ignore_skip_worktree_bits: bool,
    pub temporary: bool,
    pub stage: CheckoutIndexStage,
    pub prefix: &'a [u8],
    pub cwd: &'a [u8],
}

#[derive(Default)]
pub struct CheckoutIndexOutcome {
    pub issues: Vec<String>,
    pub temporary: Vec<(Vec<u8>, Vec<Vec<u8>>)>,
}

struct CheckoutIndexFile<'a> {
    row: &'a StoredEntry,
    dest: Vec<u8>,
    before: Option<crate::fsx::Meta>,
    data: Vec<u8>,
    rule: Option<super::switch::ConversionRule>,
}

impl Repository {
    pub fn checkout_index(
        &self,
        paths: &[Vec<u8>],
        options: CheckoutIndexOptions<'_>,
    ) -> Result<CheckoutIndexOutcome, Error> {
        use crate::fsx::Kind;

        let _fsync = self.enter_fsync_policy()?;
        self.inspection_execution_policy()?;
        let anchors = RefAnchors::open(self)?;
        check_object_store(&anchors.common)?;
        let local = local(self, &anchors)?;
        let wt = local.workdir()?;
        let snapshot = IndexSnapshot::read(&anchors.git)?;
        let mut state = snapshot.decode_for_projection(&local, true)?;
        let temporary = options.temporary || matches!(options.stage, CheckoutIndexStage::All);
        let refresh = options.refresh && options.prefix.is_empty() && !temporary;
        let sparse = if refresh {
            let sparse = SparseWorking::open(self, &anchors.git)?;
            // Validate the projection before the first checkout write.
            if let Some(projection) = sparse.as_ref().filter(|s| s.is_sparse_index()) {
                if !self.sparse_checkout_cone()? {
                    return Err(Error::UnsupportedCapability(
                        "sparse index requires cone mode",
                    ));
                }
                projection.rules()?;
            }
            sparse
        } else {
            None
        };
        let index_policy = refresh
            .then(|| crate::index_ext::policy::IndexPolicy::read(&self.inner))
            .transpose()?;

        let cwd = if options.cwd.is_empty() {
            wt.clone()
        } else {
            wt.sub(options.cwd)?
        };
        let (root, prefix) =
            checkout_index_prefix(cwd, if temporary { b"" } else { options.prefix })?;
        let mut outcome = CheckoutIndexOutcome::default();
        let groups = checkout_index_rows(&state.entries, paths, &options, &mut outcome);
        let tree = stage_zero(state.entries.iter());
        let projected_paths = groups
            .iter()
            .flatten()
            .map(|row| row.path.clone())
            .collect();
        let db = self.inner.object_database()?;
        let projection = super::switch::Projection::read(
            &local,
            wt,
            &tree,
            &tree,
            &projected_paths,
            (&db, None),
            false,
        )?;
        let symlinks = local.store.settings().symlinks && !cfg!(windows);
        let trust_mode = self.config_bool("core.filemode")?.unwrap_or(!cfg!(windows));
        let policy = crate::bomb_guard::BombGuardPolicy::for_repo(self)?;
        let mut files = Vec::new();
        let mut objects = InspectionObjects::new(self, &anchors.common)?;
        let target_anchor = if options.prefix.is_empty() { wt } else { &root };
        let available_space = if policy.enforces_free_space() {
            target_anchor.available_space()?
        } else {
            None
        };
        let mut eligible = Vec::new();
        for row in groups.into_iter().flatten() {
            if row.mode == 0o160000 && temporary {
                continue;
            }
            let shown = checkout_relative(&row.path, options.cwd);
            let (dest, before) = if temporary {
                (Vec::new(), None)
            } else {
                let path = if options.prefix.is_empty() {
                    // Explicit names may address a sibling of the current directory.
                    row.path.clone()
                } else {
                    let mut path = Vec::new();
                    for component in [prefix, shown].concat().split(|byte| *byte == b'/') {
                        if !matches!(component, b"" | b".") {
                            if !path.is_empty() {
                                path.push(b'/');
                            }
                            path.extend_from_slice(component);
                        }
                    }
                    path
                };
                validate_path(&path)?;
                let target_root = if options.prefix.is_empty() { wt } else { &root };
                let meta = checkout_index_preflight(target_root, &path)?;
                if meta.is_none() && options.no_create {
                    continue;
                }
                (path, meta)
            };
            eligible.push((row, dest, before));
        }
        crate::bomb_guard::preflight_inspection_write_bytes(
            policy,
            "checkout-index",
            eligible
                .iter()
                .filter(|(row, _, before)| {
                    row.mode != 0o160000
                        && (temporary
                            || before.is_none()
                            || (options.force
                                && !matches!(before.map(|m| m.kind), Some(Kind::Other))))
                })
                .map(|(row, _, _)| row.id),
            &mut objects,
            available_space,
        )?;
        let live_budget =
            crate::bomb_guard::LiveWriteBudget::new(policy, "checkout-index", available_space);
        let mut bytes = 0usize;
        for (row, dest, before) in eligible {
            let (data, rule) = if row.mode == 0o160000 {
                (Vec::new(), None)
            } else {
                let (kind, mut data) = objects.read(row.id)?;
                if kind != ObjectKind::Blob {
                    return Err(WorkflowError::Malformed("checkout-index expected a blob").into());
                }
                if row.mode == 0o120000 {
                    if !temporary && symlinks && (data.is_empty() || data.contains(&0)) {
                        return Err(WorkflowError::Malformed(
                            "checkout-index symbolic link target",
                        )
                        .into());
                    }
                    (data, None)
                } else {
                    let rule = projection.for_path(&row.path)?;
                    if rule.builtin.active() {
                        data = rule.builtin.checkout(data)?;
                    }
                    (data, Some(rule))
                }
            };
            let will_write = temporary
                || before.is_none()
                || (options.force && !matches!(before.map(|m| m.kind), Some(Kind::Other)));
            if will_write {
                live_budget.charge(data.len() as u64)?;
            }
            bytes = bytes.saturating_add(data.len());
            if bytes > CHECKOUT_INDEX_LIMIT {
                return Err(WorkflowError::Limit("checkout-index bytes").into());
            }
            files.push(CheckoutIndexFile {
                row,
                dest,
                before,
                data,
                rule,
            });
        }
        // Filter batches key results by path, so each conflict stage has its
        // own batch when several entries share one name.
        for stage in 0..=3 {
            let requests = files
                .iter()
                .filter(|file| file.row.stage == stage)
                .filter_map(|file| {
                    let rule = file.rule.as_ref()?;
                    let crate::store::attributes::Attribute::Value(driver) =
                        rule.filter.as_ref()?
                    else {
                        return None;
                    };
                    Some(crate::filter::Smudge {
                        path: &file.row.path,
                        driver: driver.clone(),
                        input: &file.data,
                        retry_input: rule.builtin.checkout_bom(),
                    })
                });
            let mut projected =
                crate::filter::smudge_batch(&local.store, requests, CHECKOUT_INDEX_LIMIT - bytes)?
                    .into_iter()
                    .map(|(path, data)| (path.to_vec(), data))
                    .collect::<BTreeMap<_, _>>();
            for file in files.iter_mut().filter(|file| file.row.stage == stage) {
                if let Some(data) = projected.remove(&file.row.path) {
                    bytes = bytes - file.data.len() + data.len();
                    file.data = data;
                }
            }
        }
        if files.is_empty() {
            return Ok(outcome);
        }
        // Re-check final post-smudge aggregate write bytes before taking locks
        // or creating any worktree/temporary file.
        let mut final_bytes: u64 = 0;
        let mut final_saturated = false;
        for file in &files {
            let will_write = temporary
                || file.before.is_none()
                || (options.force && !matches!(file.before.map(|m| m.kind), Some(Kind::Other)));
            if will_write && file.row.mode != 0o160000 {
                let (next, ov) = final_bytes.overflowing_add(file.data.len() as u64);
                if ov {
                    final_bytes = u64::MAX;
                    final_saturated = true;
                } else {
                    final_bytes = next;
                }
            }
        }
        policy.check_write_budget(
            "checkout-index",
            final_bytes,
            final_saturated,
            available_space,
        )?;
        let mut lock = if refresh {
            Some(LockFile::acquire_at(
                &anchors.git,
                b"index",
                crate::fsx::FsyncComponent::Index,
            )?)
        } else {
            None
        };
        snapshot.confirm(&anchors.git)?;
        failpoint("checkout-index.prepared")?;
        let mut stats = BTreeMap::new();
        for file in files {
            let row = file.row;
            let shown = checkout_relative(&row.path, options.cwd);
            if temporary {
                let name = checkout_index_temporary(&root, &file)?;
                let is_all = matches!(options.stage, CheckoutIndexStage::All);
                if is_all {
                    if outcome
                        .temporary
                        .last()
                        .is_none_or(|(path, _)| path != shown)
                    {
                        outcome
                            .temporary
                            .push((shown.to_vec(), vec![b".".to_vec(); 3]));
                    }
                    if let Some((_, names)) = outcome.temporary.last_mut() {
                        names[usize::from(row.stage - 1)] = name;
                    }
                } else {
                    outcome.temporary.push((shown.to_vec(), vec![name]));
                }
                continue;
            }
            let target_root = if options.prefix.is_empty() { wt } else { &root };
            if checkout_index_preflight(target_root, &file.dest)? != file.before {
                return Err(WorkflowError::ChangedPath(file.dest).into());
            }
            let link = row.mode == 0o120000 && symlinks;
            let same = checkout_index_matches(target_root, &file, file.before, link, trust_mode)?;
            if !same {
                if file.before.is_some()
                    && (!options.force
                        || matches!(file.before.map(|meta| meta.kind), Some(Kind::Other)))
                {
                    outcome
                        .issues
                        .push(format!("{} already exists, no checkout", BStr::new(shown)));
                    continue;
                }
                checkout_index_publish(target_root, &file, link)?;
                failpoint("checkout-index.worktree-published")?;
            }
            if refresh {
                let (meta, stat) = checkout_index_stat(target_root, &file.dest, link)?;
                if !checkout_index_matches(target_root, &file, Some(meta), link, trust_mode)?
                    || target_root.lstat(&file.dest)? != Some(meta)
                {
                    return Err(WorkflowError::ChangedPath(file.dest).into());
                }
                stats.insert((row.path.clone(), row.stage), stat);
            }
        }
        if let Some(mut lock) = lock.take()
            && let Some(policy) = index_policy
            && !stats.is_empty()
        {
            super::index::smudge_racy_entries(
                &mut state,
                snapshot.bytes().is_some(),
                local.workdir().ok().map(|wt| (wt, &local.store)),
            );
            for row in &mut state.entries {
                if let Some(stat) = stats.remove(&(row.path.clone(), row.stage)) {
                    row.stat = stat;
                }
            }
            let (bytes, trees) = plan_refreshed(sparse.as_ref(), state)?;
            let bytes = crate::index_ext::policy::finish(
                &anchors.git,
                self.object_hash(),
                &policy,
                snapshot.bytes(),
                bytes,
            )?;
            install_sparse_trees(&anchors.common, self.object_hash(), trees)?;
            lock.write_all(&bytes)?;
            lock.sync_content()?;
            snapshot.confirm(&anchors.git)?;
            failpoint("checkout-index.before-index")?;
            lock.publish_synced()?;
        }
        Ok(outcome)
    }
}

const CHECKOUT_INDEX_LIMIT: usize = 512 * 1024 * 1024;

#[cfg(windows)]
fn checkout_index_prefix(cwd: Anchor, prefix: &[u8]) -> Result<(Anchor, &[u8]), Error> {
    if prefix.get(1..3) == Some(b":/") && prefix[0].is_ascii_alphabetic() {
        let volume =
            std::str::from_utf8(&prefix[..3]).map_err(|_| Error::InvalidPath(prefix.to_vec()))?;
        Ok((
            Anchor::open(std::path::Path::new(volume), crate::fsx::Root::Worktree)?,
            &prefix[3..],
        ))
    } else if prefix.starts_with(b"/") {
        Err(Error::InvalidPath(prefix.to_vec()))
    } else {
        Ok((cwd, prefix))
    }
}

#[cfg(not(windows))]
fn checkout_index_prefix(cwd: Anchor, prefix: &[u8]) -> Result<(Anchor, &[u8]), Error> {
    if let Some(relative) = prefix.strip_prefix(b"/") {
        let root = Anchor::open(std::path::Path::new("/"), crate::fsx::Root::Worktree)?;
        Ok((root, relative))
    } else {
        Ok((cwd, prefix))
    }
}

fn checkout_relative<'a>(path: &'a [u8], cwd: &[u8]) -> &'a [u8] {
    path.strip_prefix(cwd)
        .and_then(|tail| tail.strip_prefix(b"/"))
        .unwrap_or(path)
}

fn checkout_index_rows<'a>(
    rows: &'a [StoredEntry],
    paths: &[Vec<u8>],
    options: &CheckoutIndexOptions<'_>,
    outcome: &mut CheckoutIndexOutcome,
) -> Vec<Vec<&'a StoredEntry>> {
    let stage = |row: &&StoredEntry| match options.stage {
        CheckoutIndexStage::Merged => row.stage == 0,
        CheckoutIndexStage::Conflict(stage) => row.stage == stage,
        CheckoutIndexStage::All => row.stage != 0,
    };
    if options.all {
        return rows
            .chunk_by(|a, b| a.path == b.path)
            .filter(|group| {
                options.cwd.is_empty()
                    || checkout_relative(&group[0].path, options.cwd) != group[0].path
            })
            .map(|group| {
                group
                    .iter()
                    .filter(stage)
                    .filter(|row| options.ignore_skip_worktree_bits || !row.skip_worktree)
                    .collect()
            })
            .collect();
    }
    let mut seen = BTreeSet::new();
    paths.iter().filter(|path| seen.insert(*path)).map(|path| {
        let first = rows.partition_point(|row| row.path < *path);
        let group = &rows[first..];
        let group = &group[..group.partition_point(|row| row.path == *path)];
        let selected: Vec<_> = group.iter().filter(stage).filter(|row| options.ignore_skip_worktree_bits || !row.skip_worktree).collect();
        let shown = BStr::new(checkout_relative(path, options.cwd));
        if group.is_empty() {
            outcome.issues.push(format!("git checkout-index: {shown} is not in the cache"));
        } else if group.iter().any(|row| row.skip_worktree) {
            outcome.issues.push(format!("git checkout-index: {shown} has skip-worktree enabled; use '--ignore-skip-worktree-bits' to checkout"));
        } else if selected.is_empty() {
            match options.stage {
                CheckoutIndexStage::Merged => outcome.issues.push(format!("git checkout-index: {shown} is unmerged")),
                CheckoutIndexStage::Conflict(stage) => outcome.issues.push(format!("git checkout-index: {shown} does not exist at stage {stage}")),
                CheckoutIndexStage::All => {}
            }
        }
        selected
    }).collect()
}

fn checkout_index_preflight(root: &Anchor, path: &[u8]) -> Result<Option<crate::fsx::Meta>, Error> {
    for parent in super::branch::parents(path) {
        match root.lstat(parent)? {
            Some(meta) if meta.kind == crate::fsx::Kind::Dir => {}
            Some(_) => return Err(WorkflowError::ChangedPath(parent.to_vec()).into()),
            None => return Ok(None),
        }
    }
    root.lstat(path)
}

fn checkout_index_temporary(root: &Anchor, file: &CheckoutIndexFile<'_>) -> Result<Vec<u8>, Error> {
    let prefix = if file.row.mode == 0o120000 {
        ".merge_link_"
    } else {
        ".merge_file_"
    };
    let name = format!("{prefix}{}", super::object::unique_suffix()).into_bytes();
    checkout_index_write(root, &name, &file.data, 0o600)?;
    root.sync_component(crate::fsx::FsyncComponent::Worktree)?;
    Ok(name)
}

fn checkout_index_write(root: &Anchor, name: &[u8], data: &[u8], mode: u32) -> Result<(), Error> {
    use std::io::Write;
    let mut handle = root.create_new(name, mode)?;
    let result = handle
        .write_all(data)
        .map_err(Error::from)
        .and_then(|()| crate::fsx::sync_file(&handle, crate::fsx::FsyncComponent::Worktree));
    drop(handle);
    if result.is_err() {
        let _ = root.unlink(name);
    }
    result
}

fn checkout_index_publish(
    root: &Anchor,
    file: &CheckoutIndexFile<'_>,
    link: bool,
) -> Result<(), Error> {
    let (parent, leaf) = match file.dest.iter().rposition(|&byte| byte == b'/') {
        Some(slash) => {
            super::refs::create_ref_dirs(root, &file.dest)?;
            (root.sub(&file.dest[..slash])?, &file.dest[slash + 1..])
        }
        None => (root.clone(), file.dest.as_slice()),
    };
    if file.row.mode == 0o160000 {
        super::switch::require_identity(&parent, leaf, file.before)?;
        if file.before.is_some() {
            return Err(WorkflowError::ChangedPath(file.dest.clone()).into());
        }
        parent.mkdir(leaf)?;
        return parent.sync_component(crate::fsx::FsyncComponent::Worktree);
    }
    let name = format!(".rgit-checkout-{}", super::object::unique_suffix());
    let name = name.as_bytes();
    if link {
        parent.symlink(&file.data, name)?;
    } else {
        let mode = if file.row.mode == 0o100755 {
            0o777
        } else {
            0o666
        };
        checkout_index_write(&parent, name, &file.data, mode)?;
    }
    let result = (|| {
        failpoint("checkout-index.before-worktree")?;
        super::switch::require_identity(&parent, leaf, file.before)?;
        if file
            .before
            .is_some_and(|meta| meta.kind == crate::fsx::Kind::Dir)
        {
            // Force may replace an empty directory. Never descend into an
            // obstruction or overwrite a new occupant after rmdir.
            parent.rmdir(leaf)?;
            parent.rename_noreplace(name, leaf)?;
        } else if file.before.is_some() {
            parent.replace_worktree(name, leaf)?;
        } else {
            parent.rename_noreplace(name, leaf)?;
        }
        parent.sync_component(crate::fsx::FsyncComponent::Worktree)
    })();
    if result.is_err() {
        let _ = parent.unlink(name);
    }
    result
}

fn checkout_index_matches(
    root: &Anchor,
    file: &CheckoutIndexFile<'_>,
    meta: Option<crate::fsx::Meta>,
    link: bool,
    trust_mode: bool,
) -> Result<bool, Error> {
    use crate::fsx::Kind;
    use std::io::Read;
    match meta.map(|meta| meta.kind) {
        Some(Kind::File { executable }) if !link && file.row.mode != 0o160000 => {
            if trust_mode && executable != (file.row.mode == 0o100755) {
                return Ok(false);
            }
            let mut actual = Vec::new();
            root.open_read(&file.dest)?
                .0
                .take(file.data.len() as u64 + 1)
                .read_to_end(&mut actual)?;
            Ok(actual == file.data)
        }
        Some(Kind::Symlink) if link => Ok(root.read_link(&file.dest)? == file.data),
        Some(Kind::Dir) => Ok(file.row.mode == 0o160000),
        _ => Ok(false),
    }
}

fn checkout_index_stat(
    root: &Anchor,
    name: &[u8],
    link: bool,
) -> Result<(crate::fsx::Meta, crate::inspection::Stat), Error> {
    use crate::inspection::{Stat, Time};
    let meta = root
        .lstat(name)?
        .ok_or_else(|| WorkflowError::ChangedPath(name.to_vec()))?;
    let time = |(secs, nsecs)| Time {
        secs: secs as u32,
        nsecs,
    };
    let stat = Stat {
        mtime: time(meta.mtime),
        ctime: time(meta.ctime),
        size: meta.len as u32,
        ..Stat::default()
    };
    #[cfg(unix)]
    let stat = {
        use std::os::unix::fs::MetadataExt;
        let (uid, gid) = if !link && matches!(meta.kind, crate::fsx::Kind::File { .. }) {
            let metadata = root.open_read(name)?.0.metadata()?;
            (metadata.uid(), metadata.gid())
        } else {
            (0, 0)
        };
        Stat {
            dev: meta.id.volume as u32,
            ino: meta.id.index as u32,
            uid,
            gid,
            ..stat
        }
    };
    #[cfg(not(unix))]
    let _ = link;
    Ok((meta, stat))
}
