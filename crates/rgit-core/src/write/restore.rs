//! Path-limited checkout from the index or an explicit tree.

use std::collections::BTreeSet;

use crate::{Error, pathspec::Pathspecs};

use super::{
    LockFile,
    branch::{LocalRepository, WorkflowError},
    failpoint,
    switch::{Checkout, IndexSnapshot, Tree, indexed, tree_index_with, validate_names},
};

impl LocalRepository {
    pub fn restore(
        &self,
        paths: &[Vec<u8>],
        staged: bool,
        worktree: bool,
        revision: Option<&[u8]>,
    ) -> Result<(), Error> {
        self.restore_selected(paths, staged, worktree, revision, false)
    }

    /// A path reset only replaces matching index rows. HEAD, ORIG_HEAD
    /// and the worktree stay untouched, including on an unmatched item.
    pub fn reset_paths(&self, paths: &[Vec<u8>], revision: &[u8]) -> Result<(), Error> {
        self.restore_selected(paths, true, false, Some(revision), true)
    }

    fn restore_selected(
        &self,
        paths: &[Vec<u8>],
        staged: bool,
        worktree: bool,
        revision: Option<&[u8]>,
        reset: bool,
    ) -> Result<(), Error> {
        self.preflight()?;
        let worktree = worktree || !staged;
        let wt = self.workdir()?;
        let snapshot = IndexSnapshot::read(&self.git)?;
        let state = snapshot.decode(self)?;
        let source = indexed(&state.entries)?;
        let db = self.store.object_database()?;
        let target = match revision {
            Some(revision) => {
                let id = self.store.resolve(revision)?;
                let (tree, _) = db.peel(id, rgit_kernel::oid::ObjectKind::Tree)?;
                self.flatten_tree(&db, tree)?
            }
            None if staged => self.tree(Some(self.resolve_commit(b"HEAD")?))?,
            None => source.clone(),
        };
        let paths = select_paths_inner(self, paths, &source, &target, reset)?;
        let mut new_index = source.clone();
        for path in &paths {
            match target.get(path) {
                Some(leaf) => {
                    new_index.insert(path.clone(), *leaf);
                }
                None => {
                    new_index.remove(path);
                }
            }
        }
        validate_names(self, new_index.keys().map(Vec::as_slice))?;
        let plan = Checkout::new(
            self,
            worktree.then_some(wt),
            &source,
            &target,
            &paths,
            false,
            &db,
        )?;
        plan.refuse_untracked_overwrites(&source)?;
        let lock = prepare_index_with(
            self,
            &snapshot,
            staged.then_some(&new_index),
            &state.resolve_undo.records,
        )?;
        failpoint("restore.before-worktree")?;
        snapshot.confirm(&self.git)?;
        lock.confirm_ownership()?;
        if worktree {
            plan.apply(wt, None)?;
        }
        let finish = || {
            failpoint("restore.after-worktree")?;
            if staged {
                lock.publish_synced()?;
            }
            Ok(())
        };
        finish().map_err(|source| {
            WorkflowError::Interrupted {
                stage: "restore publication began",
                source,
            }
            .into()
        })
    }
}

pub(super) fn select_paths(
    repo: &LocalRepository,
    specs: &[Vec<u8>],
    before: &Tree,
    after: &Tree,
) -> Result<BTreeSet<Vec<u8>>, Error> {
    select_paths_inner(repo, specs, before, after, false)
}

fn select_paths_inner(
    repo: &LocalRepository,
    specs: &[Vec<u8>],
    before: &Tree,
    after: &Tree,
    ignore_unmatch: bool,
) -> Result<BTreeSet<Vec<u8>>, Error> {
    if specs.is_empty() {
        return Err(WorkflowError::Malformed("empty pathspec list").into());
    }
    let compiled = Pathspecs::with_attributes(&repo.store, specs)?;
    let mut hits = vec![false; specs.len()];
    let mut paths = BTreeSet::new();
    let candidates: BTreeSet<&Vec<u8>> = before.keys().chain(after.keys()).collect();
    for path in candidates {
        if compiled.matches_marking(path, &mut hits)?.is_some() {
            paths.insert(path.clone());
        }
    }
    if !ignore_unmatch && let Some(item) = compiled.first_unmatched(&hits) {
        let spec = specs
            .iter()
            .zip(compiled.items())
            .find(|(_, candidate)| *candidate == item)
            .map_or_else(|| item.original.clone(), |(spec, _)| spec.clone());
        return Err(Error::Other(Box::new(PathspecNoMatch(spec))));
    }
    Ok(paths)
}

/// A pathspec selected no tracked path.
#[derive(Debug)]
pub struct PathspecNoMatch(pub Vec<u8>);

impl std::fmt::Display for PathspecNoMatch {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "pathspec '{}' did not match any file(s) known to git",
            String::from_utf8_lossy(&self.0)
        )
    }
}

impl std::error::Error for PathspecNoMatch {}

pub(super) fn prepare_index<'a>(
    repo: &'a LocalRepository,
    snapshot: &IndexSnapshot,
    tree: Option<&Tree>,
) -> Result<LockFile<'a>, Error> {
    prepare_index_with(repo, snapshot, tree, &[])
}

/// [`prepare_index`] for a projection that keeps resolve-undo `records`.
pub(super) fn prepare_index_with<'a>(
    repo: &'a LocalRepository,
    snapshot: &IndexSnapshot,
    tree: Option<&Tree>,
    records: &[rgit_kernel::resolve_undo::Record],
) -> Result<LockFile<'a>, Error> {
    let bytes = tree
        .map(|tree| {
            crate::index_ext::policy::finish_with(
                &repo.store,
                &repo.git,
                snapshot.bytes(),
                tree_index_with(repo, snapshot.bytes(), tree, records)?,
                crate::SplitRequest::Config,
                crate::UntrackedRequest::Config,
            )
        })
        .transpose()?;
    prepare_index_bytes(repo, snapshot, bytes.as_deref())
}

pub(super) fn prepare_index_bytes<'a>(
    repo: &'a LocalRepository,
    snapshot: &IndexSnapshot,
    bytes: Option<&[u8]>,
) -> Result<LockFile<'a>, Error> {
    let mut lock = LockFile::acquire_at(&repo.git, b"index")?;
    snapshot.confirm(&repo.git)?;
    if let Some(bytes) = bytes {
        lock.write_all(bytes)?;
        lock.sync_content()?;
    }
    Ok(lock)
}
