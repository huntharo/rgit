//! Reset publishes worktree files first, then the index and ORIG_HEAD, then
//! the reference. An abort can leave complete files from different phases.
//! After clearing only the interrupted writer's stale locks, retry hard reset
//! to the intended commit to converge the affected paths, index and ref. For
//! soft or mixed reset, retry the same mode against the intended commit.
//! Hard reset refuses untracked obstructions except an already-materialized
//! leaf whose bytes and mode match the intended target.

use std::collections::BTreeSet;

use crate::{
    Error,
    reftable::{Change, LogChange, RefValue, Stack},
};

use super::{
    LockFile,
    branch::{
        HEAD, Head, LocalRepository, WorkflowError, boxed, direct, join, preflight_path,
        publish_logged, read,
    },
    failpoint,
    refs::create_ref_dirs,
    sparse_checkout::{SparsePaths, SparseWorking},
    switch::{Checkout, IndexSnapshot, Leaf, encode_index_with, entry},
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ResetMode {
    Soft,
    Mixed,
    Hard,
}

impl LocalRepository {
    /// Reset HEAD; a finished `merge --squash` leaves no message behind.
    pub fn reset(&self, mode: ResetMode, revision: &[u8]) -> Result<(), Error> {
        self.reset_published(mode, revision)?;
        super::merge::clear_squash_messages(&self.git)
    }

    fn reset_published(&self, mode: ResetMode, revision: &[u8]) -> Result<(), Error> {
        self.preflight()?;
        let head = self.head()?;
        let old = self.head_oid(&head)?;
        // Like Git, resetting an unborn HEAD targets the empty tree and
        // leaves the branch unborn; a soft reset has nothing to change.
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
        let sparse = if wt.is_some() {
            SparseWorking::for_local(self)?
        } else {
            None
        };
        let snapshot = wt.map(|_| IndexSnapshot::read(&self.git)).transpose()?;
        let checkout = if let (Some(snapshot), Some(wt)) = (&snapshot, wt) {
            let target = self.tree(id)?;
            let db = self.store.object_database().map_err(boxed)?;
            let input = snapshot.decode_for_projection(self, sparse.is_some())?;
            let entries = input.entries;
            let mut source = std::collections::BTreeMap::new();
            for entry in entries {
                if (entry.skip_worktree && sparse.is_none())
                    || entry.assume_valid
                    || entry.mode == 0o160000
                {
                    return Err(Error::UnsupportedCapability("special index entries"));
                }
                source.insert(
                    entry.path.to_vec(),
                    Leaf {
                        mode: entry.mode,
                        oid: entry.id.oid(),
                    },
                );
            }
            let paths: BTreeSet<_> = source.keys().chain(target.keys()).cloned().collect();
            let visibility = SparsePaths::classify(sparse.as_ref(), wt, &paths)?;
            let rows: Vec<_> = target
                .iter()
                .map(|(path, &leaf)| {
                    let mut row = entry(path, leaf);
                    row.skip_worktree = visibility.skipped.contains(path);
                    row
                })
                .collect();
            // Like Git, a mixed reset keeps resolve-undo records and records
            // the conflict stages it drops; a hard reset discards them
            // (PWR-504).
            let records = if mode == ResetMode::Hard {
                Vec::new()
            } else {
                input.resolve_undo.after_entries(&rows)
            };
            let bytes = crate::index_ext::policy::finish_with(
                &self.store,
                &self.git,
                snapshot.bytes(),
                encode_index_with(self.hash(), input.version, &rows, &records)?,
                crate::SplitRequest::Config,
                crate::UntrackedRequest::Config,
            )?;
            let plan = if mode == ResetMode::Hard {
                let paths = paths.difference(&visibility.outside).cloned().collect();
                let plan = Checkout::new(self, Some(wt), &source, &target, &paths, false, &db)?;
                Some((plan, super::cow::Donors::discover(self, wt, true, &target)?))
            } else {
                for leaf in target.values() {
                    let object = db.read(leaf.oid).map_err(boxed)?;
                    if object.kind != rgit_kernel::oid::ObjectKind::Blob {
                        return Err(WorkflowError::Malformed("reset blob type").into());
                    }
                    self.sync_object(leaf.oid)?;
                }
                None
            };
            Some((bytes, plan))
        } else {
            None
        };
        let publish_index = || -> Result<(), Error> {
            let Some((bytes, plan)) = &checkout else {
                return Ok(());
            };
            let mut lock = LockFile::acquire_at(&self.git, b"index")?;
            let snapshot = snapshot
                .as_ref()
                .ok_or(WorkflowError::Malformed("missing reset index snapshot"))?;
            snapshot.confirm(&self.git)?;
            lock.write_all(bytes)?;
            lock.sync_content()?;
            failpoint("reset.before-worktree")?;
            lock.confirm_ownership()?;
            if let (Some(wt), Some((plan, donors))) = (wt, plan) {
                plan.apply(wt, donors.as_ref())?;
            }
            failpoint("reset.after-worktree")?;
            lock.publish_synced()?;
            failpoint("reset.after-index")
        };
        let Some(id) = id else {
            // HEAD is held, but never written, so it stays unborn.
            let guard = self.worktrees_lock()?;
            let head_lock = LockFile::acquire_at(&self.git, HEAD)?;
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
        let mut head_lock = LockFile::acquire_at(&self.git, HEAD)?;
        let mut branch_lock = match &head {
            Head::Branch(name) => {
                create_ref_dirs(&self.common, name)?;
                Some(self.lock_branch(name, old)?)
            }
            Head::Detached(_) => None,
        };
        let packed_guard = LockFile::acquire_at(&self.common, b"packed-refs")?;
        let mut orig_lock = old
            .map(|_| LockFile::acquire_at(&self.git, b"ORIG_HEAD"))
            .transpose()?;
        let mut index_lock = checkout
            .as_ref()
            .map(|_| LockFile::acquire_at(&self.git, b"index"))
            .transpose()?;
        self.check_head(&head, old)?;
        if let Some(snapshot) = &snapshot {
            snapshot.confirm(&self.git)?;
        }
        if let (Some(lock), Some(old)) = (&mut orig_lock, old) {
            lock.write_all(&direct(old)?)?;
            lock.sync_content()?;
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

        if let (Some(wt), Some((_, Some((plan, donors))))) = (wt, &checkout) {
            plan.apply(wt, donors.as_ref())?;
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
        if self.git.id()? != self.common.id()? {
            return Err(Error::UnsupportedCapability(
                "reset in a linked reftable worktree",
            ));
        }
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
        let head_lock = LockFile::acquire_at(&self.git, HEAD)?;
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
