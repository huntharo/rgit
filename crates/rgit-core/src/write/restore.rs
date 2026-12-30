//! Path-limited checkout from the index or an explicit tree.

use std::collections::BTreeSet;

use crate::{Error, pathspec::Pathspecs};

use super::{
    LockFile,
    branch::{LocalRepository, WorkflowError},
    failpoint,
    sparse_checkout::{SparsePaths, SparseWorking},
    switch::{Checkout, IndexSnapshot, Tree, indexed_projection, tree_index_with, validate_names},
};

impl crate::Repository {
    /// Disambiguate a path from an unknown revision before path reset.
    pub fn matches_index_path(&self, specs: &[Vec<u8>]) -> Result<bool, Error> {
        let filter = Pathspecs::with_attributes(&self.inner, specs)?;
        for entry in self.index_entries()? {
            if filter.is_match(&entry.path)? {
                return Ok(true);
            }
        }
        Ok(false)
    }
}

impl LocalRepository {
    pub fn restore(
        &self,
        paths: &[Vec<u8>],
        staged: bool,
        worktree: bool,
        revision: Option<&[u8]>,
    ) -> Result<(), Error> {
        self.restore_with_recursion(paths, staged, worktree, revision, false)
    }

    pub fn restore_with_recursion(
        &self,
        paths: &[Vec<u8>],
        staged: bool,
        worktree: bool,
        revision: Option<&[u8]>,
        recurse: bool,
    ) -> Result<(), Error> {
        let _fsync = self.store.enter_fsync_policy()?;
        self.restore_selected(paths, staged, worktree, revision, None, recurse)
    }

    /// A path reset only replaces matching index rows. HEAD, ORIG_HEAD
    /// and the worktree stay untouched, including on an unmatched item.
    pub fn reset_paths(&self, paths: &[Vec<u8>], revision: &[u8]) -> Result<(), Error> {
        self.reset_paths_with_intent(paths, revision, false)
    }

    pub fn reset_paths_with_intent(
        &self,
        paths: &[Vec<u8>],
        revision: &[u8],
        intent: bool,
    ) -> Result<(), Error> {
        let _fsync = self.store.enter_fsync_policy()?;
        self.restore_selected(paths, true, false, Some(revision), Some(intent), false)
    }

    fn publish_reset_rows(
        &self,
        snapshot: &IndexSnapshot,
        state: &crate::inspection::IndexState,
        rows: &[rgit_kernel::index::Entry<'_>],
        projection: Option<&SparseWorking<'_>>,
    ) -> Result<(), Error> {
        let records = state.resolve_undo.after_entries(rows);
        let encoded = if let Some(projection) = projection
            && projection.is_sparse_index()
            && records.is_empty()
            && !rows.iter().any(|row| row.stage != 0)
        {
            let stored = rows
                .iter()
                .copied()
                .map(crate::inspection::StoredEntry::from)
                .collect();
            projection.encode_stored_index(self, snapshot.bytes(), stored, &records)?
        } else {
            super::switch::encode_index_with(self.hash(), state.version, rows, &records)?
        };
        let bytes = crate::index_ext::policy::finish_with(
            &self.store,
            &self.git,
            snapshot.bytes(),
            encoded,
            crate::SplitRequest::Config,
            crate::UntrackedRequest::Config,
        )?;
        let lock = prepare_index_bytes(self, snapshot, Some(&bytes))?;
        failpoint("restore.before-worktree")?;
        snapshot.confirm(&self.git)?;
        lock.confirm_ownership()?;
        failpoint("restore.after-worktree")?;
        lock.publish_synced()
    }

    fn restore_selected(
        &self,
        paths: &[Vec<u8>],
        staged: bool,
        worktree: bool,
        revision: Option<&[u8]>,
        reset: Option<bool>,
        recurse: bool,
    ) -> Result<(), Error> {
        self.preflight()?;
        let worktree = worktree || !staged;
        let wt = self.workdir()?;
        let projection = SparseWorking::for_local(self)?;
        let snapshot = IndexSnapshot::read(&self.git)?;
        let state = snapshot.decode_for_projection(self, projection.is_some())?;
        let skipped_before: BTreeSet<Vec<u8>> = state
            .entries
            .iter()
            .filter(|row| row.skip_worktree)
            .map(|row| row.path.clone())
            .collect();
        let source = if reset.is_some() {
            state
                .entries
                .iter()
                .map(|row| {
                    (
                        row.path.clone(),
                        super::switch::Leaf {
                            oid: row.id.oid(),
                            mode: row.mode,
                        },
                    )
                })
                .collect()
        } else {
            indexed_projection(&state.entries, projection.is_some())?
        };
        let db = self.store.object_database()?;
        let target = match revision {
            Some(b"HEAD") if reset.is_some() && self.head_oid(&self.head()?)?.is_none() => {
                Tree::new()
            }
            Some(revision) => {
                let id = self.store.resolve(revision)?;
                let (tree, _) = db.peel(id, rgit_kernel::oid::ObjectKind::Tree)?;
                self.flatten_tree(&db, tree)?
            }
            None if staged => self.tree(Some(self.resolve_commit(b"HEAD")?))?,
            None => source.clone(),
        };
        let sparse = projection
            .as_ref()
            .filter(|_| worktree && reset.is_none())
            .map(|s| s.rules())
            .transpose()?;
        let paths = select_paths_inner(self, paths, &source, &target, reset.is_some(), sparse)?;
        if recurse
            && worktree
            && paths.iter().any(|p| {
                [source.get(p), target.get(p)]
                    .into_iter()
                    .flatten()
                    .any(|leaf| leaf.mode == 0o160000)
            })
        {
            return Err(Error::UnsupportedCapability(
                "recursive restore of a selected submodule",
            ));
        }
        if let Some(intent) = reset {
            let visibility = SparsePaths::classify(projection.as_ref(), wt, &paths)?;
            // Keep unrelated stages, extended flags and stat data intact.
            let mut rows: Vec<_> = state
                .entries
                .iter()
                .filter(|row| !paths.contains(&row.path))
                .map(|row| row.kernel_entry())
                .collect();
            for path in &paths {
                if let Some(&leaf) = target.get(path) {
                    self.sync_object(leaf.oid)?;
                    let mut row = super::switch::entry(path, leaf);
                    row.skip_worktree = visibility.skipped.contains(path);
                    rows.push(row);
                }
            }
            if intent {
                let selected = source
                    .into_iter()
                    .filter(|(path, _)| paths.contains(path))
                    .collect();
                self.add_reset_intents(&mut rows, &selected, &target)?;
                self.ensure_intent_blob(&rows)?;
                return self.publish_reset_rows(&snapshot, &state, &rows, projection.as_ref());
            }
            rows.sort_by_key(|row| row.path);
            return self.publish_reset_rows(&snapshot, &state, &rows, projection.as_ref());
        }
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
        let visibility = SparsePaths::classify(projection.as_ref(), wt, &paths)?;
        let worktree_paths: BTreeSet<Vec<u8>> = if projection.is_some() {
            paths
                .iter()
                .filter(|path| !visibility.skipped.contains(*path))
                .cloned()
                .collect()
        } else {
            paths.clone()
        };
        let plan = Checkout::new(
            self,
            worktree.then_some(wt),
            &source,
            &target,
            &worktree_paths,
            false,
            &db,
        )?;
        plan.refuse_untracked_overwrites(&source)?;
        let lock = if let Some(projection) = &projection
            && staged
        {
            let mut next_skipped = skipped_before;
            for path in &paths {
                if !new_index.contains_key(path) {
                    next_skipped.remove(path);
                } else if visibility.skipped.contains(path) {
                    next_skipped.insert(path.clone());
                } else {
                    next_skipped.remove(path);
                }
            }
            let stored: Vec<_> = new_index
                .iter()
                .map(|(path, &leaf)| {
                    let mut row = super::switch::entry(path, leaf);
                    row.skip_worktree = next_skipped.contains(path);
                    crate::inspection::StoredEntry::from(row)
                })
                .collect();
            let encoded = projection.encode_stored_index(
                self,
                snapshot.bytes(),
                stored,
                &state.resolve_undo.records,
            )?;
            let bytes = crate::index_ext::policy::finish_with(
                &self.store,
                &self.git,
                snapshot.bytes(),
                encoded,
                crate::SplitRequest::Config,
                crate::UntrackedRequest::Config,
            )?;
            prepare_index_bytes(self, &snapshot, Some(&bytes))?
        } else {
            prepare_index_with(
                self,
                &snapshot,
                staged.then_some(&new_index),
                &state.resolve_undo.records,
            )?
        };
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
    select_paths_inner(repo, specs, before, after, false, None)
}

fn select_paths_inner(
    repo: &LocalRepository,
    specs: &[Vec<u8>],
    before: &Tree,
    after: &Tree,
    ignore_unmatch: bool,
    mut sparse: Option<super::sparse_checkout::SparseMatcher<'_>>,
) -> Result<BTreeSet<Vec<u8>>, Error> {
    if specs.is_empty() {
        return Err(WorkflowError::Malformed("empty pathspec list").into());
    }
    let compiled = Pathspecs::with_attributes(&repo.store, specs)?;
    let mut hits = vec![false; specs.len()];
    let mut paths = BTreeSet::new();
    let candidates: BTreeSet<&Vec<u8>> = before.keys().chain(after.keys()).collect();
    for path in candidates {
        if let Some(rules) = sparse.as_mut()
            && !rules.includes(path)?
        {
            continue;
        }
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
    let mut lock = LockFile::acquire_at(&repo.git, b"index", crate::fsx::FsyncComponent::Index)?;
    snapshot.confirm(&repo.git)?;
    if let Some(bytes) = bytes {
        lock.write_all(bytes)?;
        lock.sync_content()?;
    }
    Ok(lock)
}
