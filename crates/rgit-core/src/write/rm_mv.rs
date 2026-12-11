//! Anchored tracked-file removal and renaming.

use std::collections::BTreeSet;

use rgit_kernel::index::Entry;

use crate::{
    Error,
    fsx::{Anchor, Kind},
    inspection::validate_path,
    log_show::{matches_path, validate_pathspecs},
};

use super::{
    branch::{LocalRepository, WorkflowError, is_parent, join, missing, parents, sync_parent},
    failpoint,
    restore::{prepare_index_bytes, prepare_index_with, select_paths},
    switch::{
        Checkout, IndexSnapshot, Leaf, Tree, check_content, encode_index_with, entry, indexed,
        indexed_with_conflicts, require_identity, validate_names,
    },
};

impl LocalRepository {
    pub fn remove_paths(
        &self,
        specs: &[Vec<u8>],
        cached: bool,
        recursive: bool,
        force: bool,
    ) -> Result<Vec<Vec<u8>>, Error> {
        self.preflight()?;
        let wt = self.workdir()?;
        let snapshot = IndexSnapshot::read(&self.git)?;
        let state = snapshot.decode(self)?;
        let (indexed, conflicted) = indexed_with_conflicts(&state.entries)?;
        let mut selectable = indexed.clone();
        for entry in state.entries.iter().filter(|entry| entry.stage != 0) {
            selectable.entry(entry.path.clone()).or_insert(Leaf {
                mode: entry.mode,
                oid: entry.id.oid(),
            });
        }
        let paths = select_paths(specs, &selectable, &Tree::new())?;
        if !recursive && paths.iter().any(|path| !specs.contains(path)) {
            return Err(Error::UnsupportedCapability("recursive rm requires -r"));
        }
        let db = self.store.object_database()?;
        let head = if force {
            Tree::new()
        } else {
            self.tree(self.head_oid(&self.head()?)?)?
        };
        let trust_mode = self
            .store
            .config()
            .boolean(b"core", b"filemode")?
            .unwrap_or(!cfg!(windows));
        let mut materialized = BTreeSet::new();
        let mut unmerged = BTreeSet::new();
        for path in &paths {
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
            let dirty =
                exists && !force && !check_content(wt, path, indexed[path], &db, trust_mode)?;
            if !force
                && if cached {
                    exists && staged && dirty
                } else {
                    exists && (staged || dirty)
                }
            {
                return Err(WorkflowError::ChangedPath(path.clone()).into());
            }
        }
        let next = state
            .entries
            .iter()
            .filter(|row| !paths.contains(&row.path))
            .map(|row| Entry {
                stage: row.stage,
                ..entry(
                    &row.path,
                    Leaf {
                        mode: row.mode,
                        oid: row.id.oid(),
                    },
                )
            })
            .collect::<Vec<_>>();
        let records = state.resolve_undo.after_entries(&next);
        let bytes = crate::index_ext::policy::finish_with(
            &self.store,
            &self.git,
            snapshot.bytes(),
            encode_index_with(
                self.hash(),
                self.index_version(snapshot.bytes())?,
                &next,
                &records,
            )?,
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
        Ok(paths.into_iter().collect())
    }

    pub fn move_path(&self, from: &[u8], to: &[u8], force: bool) -> Result<(), Error> {
        self.preflight()?;
        validate_pathspecs(&[from.to_vec(), to.to_vec()])?;
        let wt = self.workdir()?;
        let from = from.strip_suffix(b"/").unwrap_or(from);
        let destination_slash = to.ends_with(b"/");
        let to = to.strip_suffix(b"/").unwrap_or(to);
        validate_path(from)?;
        let snapshot = IndexSnapshot::read(&self.git)?;
        let state = snapshot.decode(self)?;
        let mut index = indexed(&state.entries)?;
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
        match source.kind {
            Kind::Dir if moved.iter().all(|path| is_parent(from, path)) => {
                verify_directory(wt, from)?
            }
            Kind::File { .. } | Kind::Symlink if moved == [from] => {}
            _ => return Err(WorkflowError::ChangedPath(from.to_vec()).into()),
        }
        for path in moved {
            let leaf = index
                .remove(&path)
                .ok_or_else(|| WorkflowError::ChangedPath(path.clone()))?;
            let dest = [to.as_slice(), &path[from.len()..]].concat();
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
            .map(|name| wt.sub(name))
            .transpose()?;
        let lock = prepare_index_with(self, &snapshot, Some(&index), &state.resolve_undo.records)?;
        failpoint("mv.before-worktree")?;
        snapshot.confirm(&self.git)?;
        lock.confirm_ownership()?;
        require_identity(wt, from, Some(source))?;
        require_identity(wt, &to, target)?;
        if target.is_some() {
            wt.replace_worktree(from, &to)?;
        } else {
            wt.rename_noreplace(from, &to)?;
        }
        let finish = || {
            source_parent.as_ref().unwrap_or(wt).sync()?;
            dest_parent.as_ref().unwrap_or(wt).sync()?;
            require_identity(wt, &to, Some(source))?;
            sync_parent(wt, &to)?;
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
            Ok(()) => sync_parent(wt, directory)?,
            Err(error) if missing(&error) => {}
            Err(Error::Io(error)) if error.kind() == std::io::ErrorKind::DirectoryNotEmpty => {}
            Err(error) => return Err(error),
        }
    }
    Ok(())
}
