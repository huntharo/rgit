//! Path-limited checkout from the index or an explicit tree.

use std::collections::BTreeSet;

use crate::{
    Error,
    log_show::{matches_path, validate_pathspecs},
};

use super::{
    LockFile,
    branch::{LocalRepository, WorkflowError},
    failpoint,
    switch::{Checkout, IndexSnapshot, Tree, indexed, tree_index, validate_names},
};

impl LocalRepository {
    pub fn restore(
        &self,
        paths: &[Vec<u8>],
        staged: bool,
        worktree: bool,
        revision: Option<&[u8]>,
    ) -> Result<(), Error> {
        self.preflight()?;
        let worktree = worktree || !staged;
        let wt = self.workdir()?;
        let snapshot = IndexSnapshot::read(&self.git)?;
        let source = indexed(&snapshot.decode(self)?.entries)?;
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
        let paths = select_paths(paths, &source, &target)?;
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
        let lock = prepare_index(self, &snapshot, staged.then_some(&new_index))?;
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
    specs: &[Vec<u8>],
    before: &Tree,
    after: &Tree,
) -> Result<BTreeSet<Vec<u8>>, Error> {
    validate_pathspecs(specs)?;
    if specs.is_empty() {
        return Err(WorkflowError::Malformed("empty pathspec list").into());
    }
    let mut paths = BTreeSet::new();
    for spec in specs {
        let mut matched = false;
        for path in before
            .keys()
            .chain(after.keys())
            .filter(|path| matches_path(spec, path))
        {
            matched = true;
            paths.insert(path.clone());
        }
        if !matched {
            return Err(WorkflowError::ChangedPath(spec.clone()).into());
        }
    }
    Ok(paths)
}

pub(super) fn prepare_index<'a>(
    repo: &'a LocalRepository,
    snapshot: &IndexSnapshot,
    tree: Option<&Tree>,
) -> Result<LockFile<'a>, Error> {
    let bytes = tree
        .map(|tree| tree_index(repo, snapshot.bytes(), tree))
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
