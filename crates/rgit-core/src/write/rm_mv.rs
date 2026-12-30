//! Anchored tracked-file removal and renaming.

use std::collections::{BTreeMap, BTreeSet};

use crate::{
    Error,
    fsx::{Anchor, Kind},
    inspection::validate_path,
    log_show::{matches_path, validate_pathspecs},
    pathspec::{MatchKind, Pathspecs},
};

use super::{
    branch::{LocalRepository, WorkflowError, is_parent, join, missing, parents, sync_parent},
    failpoint,
    restore::{PathspecNoMatch, prepare_index_bytes},
    switch::{
        Checkout, IndexSnapshot, Tree, check_content, encode_index_with, indexed_projection,
        indexed_with_conflicts, require_identity, validate_names,
    },
};

#[derive(Clone, Copy, Default)]
pub struct RemoveOptions {
    pub cached: bool,
    pub recursive: bool,
    pub force: bool,
    pub dry_run: bool,
    pub sparse: bool,
    pub ignore_unmatch: bool,
}

pub type MovePreview = Vec<(Vec<u8>, Vec<u8>)>;

pub struct RemoveOutcome {
    pub paths: Vec<Vec<u8>>,
    pub outside: Vec<Vec<u8>>,
}

#[derive(Debug)]
pub struct RemovalRefusal {
    path: Vec<u8>,
    staged: bool,
    dirty: bool,
}

impl std::fmt::Display for RemovalRefusal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let reason = match (self.staged, self.dirty) {
            (true, true) => "staged content different from both the file and the HEAD",
            (true, false) => "changes staged in the index",
            _ => "local modifications",
        };
        write!(
            f,
            "the following file has {reason}:\n    {}",
            crate::BStr::new(&self.path)
        )
    }
}
impl std::error::Error for RemovalRefusal {}

impl LocalRepository {
    pub fn remove_paths(
        &self,
        specs: &[Vec<u8>],
        cached: bool,
        recursive: bool,
        force: bool,
    ) -> Result<Vec<Vec<u8>>, Error> {
        Ok(self
            .remove_with_options(
                specs,
                RemoveOptions {
                    cached,
                    recursive,
                    force,
                    ..Default::default()
                },
            )?
            .paths)
    }

    pub fn remove_with_options(
        &self,
        specs: &[Vec<u8>],
        options: RemoveOptions,
    ) -> Result<RemoveOutcome, Error> {
        let _fsync = self.store.enter_fsync_policy()?;
        let RemoveOptions {
            cached,
            recursive,
            force,
            dry_run,
            sparse,
            ignore_unmatch,
        } = options;
        self.preflight()?;
        if specs.is_empty() {
            return Err(WorkflowError::Malformed("empty pathspec list").into());
        }
        let wt = self.workdir()?;
        let projection = super::sparse_checkout::SparseWorking::for_local(self)?;
        let snapshot = IndexSnapshot::read(&self.git)?;
        let mut state = snapshot.decode_for_projection(self, projection.is_some())?;
        let (indexed, conflicted) = if projection.is_some() {
            (indexed_projection(&state.entries, true)?, BTreeSet::new())
        } else {
            indexed_with_conflicts(&state.entries)?
        };
        let compiled = Pathspecs::with_attributes(&self.store, specs)?;
        let mut hits = vec![false; specs.len()];
        let mut skipped_hits = hits.clone();
        let mut paths = BTreeSet::new();
        let mut intent = BTreeSet::new();
        let mut skipped = BTreeSet::new();
        let mut rules = projection.as_ref().map(|p| p.rules()).transpose()?;
        let mut leading = None;
        for row in &state.entries {
            if row.skip_worktree {
                skipped.insert(row.path.clone());
            }
            let in_cone = match &mut rules {
                Some(rules) => rules.includes(&row.path)?,
                None => true,
            };
            if !sparse && (row.skip_worktree || !in_cone) {
                compiled.matches_marking(&row.path, &mut skipped_hits)?;
            } else if let Some(found) = compiled.matches_marking(&row.path, &mut hits)? {
                if row.mode == 0o160000 {
                    return Err(Error::UnsupportedCapability("rm submodule"));
                }
                if row.intent_to_add {
                    intent.insert(row.path.as_slice());
                }
                if found.kind == MatchKind::Leading {
                    leading.get_or_insert(found.item);
                }
                paths.insert(row.path.clone());
            }
        }
        let mut outside = Vec::new();
        if !ignore_unmatch {
            for (i, item) in compiled.items().iter().enumerate() {
                if !item.magic.exclude && !hits[i] {
                    if !skipped_hits[i] {
                        return Err(Error::Other(Box::new(PathspecNoMatch(specs[i].clone()))));
                    }
                    outside.push(specs[i].clone());
                }
            }
        }
        if !recursive && let Some(i) = leading {
            let spec = specs.get(i).map_or(b".".as_slice(), Vec::as_slice);
            return Err(Error::Other(
                format!(
                    "not removing '{}' recursively without -r",
                    crate::BStr::new(spec)
                )
                .into(),
            ));
        }
        if paths.is_empty() {
            return Ok(RemoveOutcome {
                paths: Vec::new(),
                outside,
            });
        }
        let db = self.store.object_database()?;
        let head = if force {
            Tree::new()
        } else {
            self.tree(self.head_oid(&self.head()?)?)?
        };
        let mut checker = crate::store::odb::ReadSession::new(&db);
        let trust_mode = self
            .store
            .config()
            .boolean(b"core", b"filemode")?
            .unwrap_or(!cfg!(windows));
        let mut materialized = BTreeSet::new();
        let mut unmerged = BTreeSet::new();
        for path in &paths {
            // An intent row has no staged content to lose. Only --cached
            // leaves its (possibly nonempty) worktree file untouched.
            if cached && intent.contains(path.as_slice()) {
                continue;
            }
            let exists = wt.lstat(path)?.is_some();
            // Like Git, removing a conflicted path resolves it without a content check.
            if conflicted.contains(path) {
                if exists {
                    unmerged.insert(path.clone());
                }
                continue;
            }
            if exists {
                materialized.insert(path.clone());
            }
            let staged = head.get(path) != indexed.get(path);
            let dirty = exists
                && !force
                && !check_content(wt, path, indexed[path], &mut checker, trust_mode)?;
            if !force
                && if cached {
                    exists && staged && dirty
                } else {
                    exists && (staged || dirty)
                }
            {
                return Err(Error::Other(Box::new(RemovalRefusal {
                    path: path.clone(),
                    staged,
                    dirty,
                })));
            }
        }
        if dry_run {
            return Ok(RemoveOutcome {
                paths: paths.into_iter().collect(),
                outside,
            });
        }
        super::index::smudge_racy_entries(&mut state, snapshot.bytes().is_some(), None);
        let next = state
            .entries
            .iter()
            .filter(|row| !paths.contains(&row.path))
            .map(|row| row.kernel_entry())
            .collect::<Vec<_>>();
        let records = state.resolve_undo.after_entries(&next);
        let encoded = if let Some(projection) = &projection
            && records.is_empty()
        {
            let mut remaining = indexed.clone();
            for path in &paths {
                remaining.remove(path);
            }
            projection.stash_index(self, snapshot.bytes(), &remaining, &skipped)?
        } else {
            encode_index_with(
                self.hash(),
                self.index_version(snapshot.bytes())?,
                &next,
                &records,
            )?
        };
        let bytes = crate::index_ext::policy::finish_with(
            &self.store,
            &self.git,
            snapshot.bytes(),
            encoded,
            crate::SplitRequest::Config,
            crate::UntrackedRequest::Config,
        )?;
        let plan = if cached {
            None
        } else {
            Some(Checkout::new(
                self,
                Some(wt),
                &indexed,
                &Tree::new(),
                &materialized,
                !force,
                &db,
            )?)
        };
        let lock = prepare_index_bytes(self, &snapshot, Some(&bytes))?;
        failpoint("rm.before-worktree")?;
        snapshot.confirm(&self.git)?;
        lock.confirm_ownership()?;
        if let Some(plan) = plan {
            plan.apply(wt, None)?;
            for path in &unmerged {
                if wt
                    .lstat(path)?
                    .is_some_and(|meta| matches!(meta.kind, Kind::File { .. } | Kind::Symlink))
                {
                    wt.unlink(path)?;
                }
            }
            prune_empty(wt, materialized.iter().chain(&unmerged))?;
        }
        finish_index(lock, "rm.after-worktree", "rm publication began")?;
        Ok(RemoveOutcome {
            paths: paths.into_iter().collect(),
            outside,
        })
    }

    pub fn move_path(&self, from: &[u8], to: &[u8], force: bool) -> Result<(), Error> {
        let _fsync = self.store.enter_fsync_policy()?;
        self.move_inner(from, to, force, false, None)
    }

    pub fn preview_move(&self, from: &[u8], to: &[u8], force: bool) -> Result<MovePreview, Error> {
        let mut preview = Vec::new();
        self.move_inner(from, to, force, false, Some(&mut preview))?;
        Ok(preview)
    }

    pub fn move_selected(
        &self,
        from: &[u8],
        to: &[u8],
        force: bool,
        sparse: bool,
        dry_run: bool,
    ) -> Result<MovePreview, Error> {
        let _fsync = self.store.enter_fsync_policy()?;
        let mut preview = Vec::new();
        self.move_inner(from, to, force, sparse, dry_run.then_some(&mut preview))?;
        Ok(preview)
    }

    fn move_inner(
        &self,
        from: &[u8],
        to: &[u8],
        force: bool,
        sparse: bool,
        mut preview: Option<&mut MovePreview>,
    ) -> Result<(), Error> {
        self.preflight()?;
        validate_pathspecs(&[from.to_vec(), to.to_vec()])?;
        let wt = self.workdir()?;
        let from = from.strip_suffix(b"/").unwrap_or(from);
        let destination_slash = to.ends_with(b"/");
        let to = to.strip_suffix(b"/").unwrap_or(to);
        validate_path(from)?;
        let snapshot = IndexSnapshot::read(&self.git)?;
        let projection = super::sparse_checkout::SparseWorking::for_local(self)?;
        let mut state = snapshot.decode_for_projection(self, projection.is_some())?;
        if state.entries.iter().any(|row| row.stage != 0) {
            return Err(Error::UnmergedIndex);
        }
        // A rename changes the key, not the staged row. In particular, a
        // tree projection would discard all three per-entry index flags.
        super::index::smudge_racy_entries(&mut state, snapshot.bytes().is_some(), None);
        let mut index = state
            .entries
            .into_iter()
            .map(|mut row| (std::mem::take(&mut row.path), row))
            .collect::<BTreeMap<_, _>>();
        let source = wt
            .lstat(from)?
            .ok_or_else(|| WorkflowError::ChangedPath(from.to_vec()))?;
        let to = if to == b"." || wt.lstat(to)?.is_some_and(|meta| meta.kind == Kind::Dir) {
            let name = from.rsplit(|&byte| byte == b'/').next().unwrap_or(from);
            if to == b"." {
                name.to_vec()
            } else {
                join(to, name)
            }
        } else if destination_slash {
            return Err(WorkflowError::ChangedPath(to.to_vec()).into());
        } else {
            to.to_vec()
        };
        validate_path(&to)?;
        reject_nested(wt, from)?;
        reject_nested(wt, &to)?;
        if from == to || is_parent(from, &to) || is_parent(&to, from) {
            return Err(WorkflowError::ChangedPath(to).into());
        }
        let target = wt.lstat(&to)?;
        if target.is_some_and(|meta| {
            !force
                || source.kind == Kind::Dir
                || !matches!(meta.kind, Kind::File { .. } | Kind::Symlink)
                || meta.id == source.id
        }) {
            return Err(WorkflowError::ChangedPath(to).into());
        }
        let moved = index
            .keys()
            .filter(|path| matches_path(from, path))
            .cloned()
            .collect::<Vec<_>>();
        if moved.is_empty() {
            return Err(WorkflowError::ChangedPath(from.to_vec()).into());
        }
        // An empty, unconfigured gitlink has no nested gitdir or paths to
        // rewrite. Never move a populated module or stale its .gitmodules.
        let gitlink = moved.iter().any(|path| index[path].mode == 0o160000);
        if gitlink
            && (moved != [from]
                || source.kind != Kind::Dir
                || index.contains_key(b".gitmodules".as_slice())
                || wt.lstat(b".gitmodules")?.is_some()
                || !wt.read_dir(from)?.is_empty())
        {
            return Err(Error::UnsupportedCapability(
                "mv configured or populated submodule",
            ));
        }
        if index.get(&to).is_some_and(|leaf| leaf.mode == 0o160000) {
            return Err(Error::UnsupportedCapability("mv over a submodule"));
        }
        match source.kind {
            Kind::Dir if gitlink => {}
            Kind::Dir if moved.iter().all(|path| is_parent(from, path)) => {
                verify_directory(wt, from)?
            }
            Kind::File { .. } | Kind::Symlink if moved == [from] => {}
            _ => return Err(WorkflowError::ChangedPath(from.to_vec()).into()),
        }
        if let Some(list) = preview.as_mut() {
            list.push((from.to_vec(), to.clone()));
        }
        let mut rules = projection.as_ref().map(|s| s.rules()).transpose()?;
        let mut removal = None;
        for path in moved {
            let mut leaf = index
                .remove(&path)
                .ok_or_else(|| WorkflowError::ChangedPath(path.clone()))?;
            let dest = [to.as_slice(), &path[from.len()..]].concat();
            if let Some(rules) = rules.as_mut() {
                let outside = !rules.includes(&dest)?;
                if !sparse && (!rules.includes(&path)? || outside) {
                    return Err(Error::UnsupportedCapability("mv outside sparse checkout"));
                }
                if outside {
                    if path != from || gitlink || target.is_some() || leaf.intent_to_add {
                        return Err(Error::UnsupportedCapability(
                            "mv --sparse requires a clean file and absent destination",
                        ));
                    }
                    let source_tree = Tree::from([(
                        path.clone(),
                        super::switch::Leaf {
                            oid: leaf.id.oid(),
                            mode: leaf.mode,
                        },
                    )]);
                    removal = Some(Checkout::new(
                        self,
                        Some(wt),
                        &source_tree,
                        &Tree::new(),
                        &BTreeSet::from([path.clone()]),
                        true,
                        &self.store.object_database()?,
                    )?);
                    leaf.stat = Default::default();
                }
                leaf.skip_worktree = outside;
            }
            if path != from
                && let Some(list) = preview.as_mut()
            {
                list.push((path, dest.clone()));
            }
            if index.insert(dest.clone(), leaf).is_some() && !force {
                return Err(WorkflowError::ChangedPath(dest).into());
            }
        }
        validate_names(self, index.keys().map(Vec::as_slice))?;
        let source_parent = parents(from)
            .next_back()
            .map(|name| wt.sub(name))
            .transpose()?;
        let dest_parent = parents(&to)
            .next_back()
            .filter(|_| removal.is_none())
            .map(|name| wt.sub(name))
            .transpose()?;
        state.entries = index
            .into_iter()
            .map(|(path, mut row)| {
                row.path = path;
                row
            })
            .collect();
        let (encoded, trees) = if let Some(projection) = &projection
            && projection.is_sparse_index()
        {
            projection.plan_stored_index(
                self.hash(),
                self.index_version(snapshot.bytes())?,
                state.entries,
                &state.resolve_undo.records,
            )?
        } else {
            (super::index::encode_index(&state)?, BTreeMap::new())
        };
        let bytes = crate::index_ext::policy::finish_with(
            &self.store,
            &self.git,
            snapshot.bytes(),
            encoded,
            crate::SplitRequest::Config,
            crate::UntrackedRequest::Config,
        )?;
        if !trees.is_empty() {
            super::object::check_object_store(&self.common)?;
        }
        if preview.is_some() {
            return Ok(());
        }
        let lock = prepare_index_bytes(self, &snapshot, Some(&bytes))?;
        super::sparse_checkout::install_sparse_trees(&self.common, self.hash(), trees)?;
        failpoint("mv.before-worktree")?;
        snapshot.confirm(&self.git)?;
        lock.confirm_ownership()?;
        require_identity(wt, from, Some(source))?;
        require_identity(wt, &to, target)?;
        if let Some(plan) = removal {
            plan.apply(wt, None)?;
            return finish_index(lock, "mv.after-worktree", "mv publication began");
        }
        if target.is_some() {
            wt.replace_worktree(from, &to)?;
        } else {
            wt.rename_noreplace(from, &to)?;
        }
        let finish = || {
            source_parent
                .as_ref()
                .unwrap_or(wt)
                .sync_component(crate::fsx::FsyncComponent::Worktree)?;
            dest_parent
                .as_ref()
                .unwrap_or(wt)
                .sync_component(crate::fsx::FsyncComponent::Worktree)?;
            require_identity(wt, &to, Some(source))?;
            sync_parent(wt, &to, crate::fsx::FsyncComponent::Worktree)?;
            failpoint("mv.after-worktree")?;
            lock.publish_synced()
        };
        finish().map_err(|source| {
            WorkflowError::Interrupted {
                stage: "mv renamed the worktree path",
                source,
            }
            .into()
        })
    }
}

fn finish_index(
    lock: super::LockFile<'_>,
    point: &'static str,
    stage: &'static str,
) -> Result<(), Error> {
    failpoint(point)
        .and_then(|()| lock.publish_synced())
        .map_err(|source| WorkflowError::Interrupted { stage, source }.into())
}

fn verify_directory(wt: &Anchor, start: &[u8]) -> Result<(), Error> {
    let mut pending = vec![start.to_vec()];
    let mut count = 0usize;
    while let Some(directory) = pending.pop() {
        for (name, kind) in wt.read_dir(&directory)? {
            let path = join(&directory, &name);
            validate_path(&path)?;
            count += 1;
            if count > 1_000_000 {
                return Err(WorkflowError::Limit("mv directory").into());
            }
            match kind {
                Kind::Dir => pending.push(path),
                Kind::File { .. } | Kind::Symlink => {}
                _ => return Err(WorkflowError::ChangedPath(path).into()),
            }
        }
    }
    Ok(())
}

fn reject_nested(wt: &Anchor, path: &[u8]) -> Result<(), Error> {
    for dir in parents(path) {
        if wt.lstat(&join(dir, b".git"))?.is_some() {
            return Err(Error::UnsupportedCapability(
                "mv within a nested repository",
            ));
        }
    }
    Ok(())
}

pub(super) fn prune_empty<'a>(
    wt: &Anchor,
    paths: impl Iterator<Item = &'a Vec<u8>>,
) -> Result<(), Error> {
    let parents: BTreeSet<_> = paths.flat_map(|path| parents(path)).collect();
    for directory in parents.into_iter().rev() {
        let dir = match wt.sub(directory) {
            Ok(dir) => dir,
            Err(error) if missing(&error) => continue,
            Err(Error::Io(error)) if error.kind() == std::io::ErrorKind::NotADirectory => continue,
            Err(error) => return Err(error),
        };
        let id = dir.id()?;
        if !dir.read_dir(b"")?.is_empty()
            || !wt
                .lstat(directory)?
                .is_some_and(|meta| meta.id == id && meta.kind == Kind::Dir)
        {
            continue;
        }
        match wt.rmdir(directory) {
            Ok(()) => sync_parent(wt, directory, crate::fsx::FsyncComponent::Worktree)?,
            Err(error) if missing(&error) => {}
            Err(Error::Io(error)) if error.kind() == std::io::ErrorKind::DirectoryNotEmpty => {}
            Err(error) => return Err(error),
        }
    }
    Ok(())
}
