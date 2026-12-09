//! Reset publishes worktree files first, then the index and ORIG_HEAD, then
//! the reference. An abort can leave complete files from different phases.
//! After clearing only the interrupted writer's stale locks, retry hard reset
//! to the intended commit to converge the affected paths, index and ref. For
//! soft or mixed reset, retry the same mode against the intended commit.
//! Hard reset refuses untracked obstructions except an already-materialized
//! leaf whose bytes and mode match the intended target.

use std::collections::BTreeSet;

use crate::Error;

use super::{
    LockFile,
    branch::{
        HEAD, Head, LocalRepository, WorkflowError, boxed, direct, join, preflight_path,
        publish_logged, read,
    },
    failpoint,
    refs::create_ref_dirs,
    switch::{Checkout, IndexSnapshot, Leaf, tree_index},
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ResetMode {
    Soft,
    Mixed,
    Hard,
}

impl LocalRepository {
    pub fn reset(&self, mode: ResetMode, revision: &[u8]) -> Result<(), Error> {
        self.preflight()?;
        let head = self.head()?;
        let old = self.head_oid(&head)?;
        let id = self.resolve_commit(revision)?;
        self.sync_object(id)?;
        let wt = if mode == ResetMode::Soft {
            None
        } else {
            Some(self.workdir()?)
        };
        let snapshot = wt.map(|_| IndexSnapshot::read(&self.git)).transpose()?;
        let checkout = if let Some(snapshot) = &snapshot {
            let target = self.tree(Some(id))?;
            let bytes = tree_index(self, snapshot.bytes(), &target)?;
            let db = self.store.object_database().map_err(boxed)?;
            let entries = snapshot.decode(self)?.entries;
            let mut source = std::collections::BTreeMap::new();
            for entry in entries {
                if entry.skip_worktree || entry.assume_valid || entry.mode == 0o160000 {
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
            let plan = if mode == ResetMode::Hard {
                let paths = source
                    .keys()
                    .chain(target.keys())
                    .cloned()
                    .collect::<BTreeSet<_>>();
                Some(Checkout::new(
                    self, wt, &source, &target, &paths, false, &db,
                )?)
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

        if let (Some(wt), Some((_, Some(plan)))) = (wt, &checkout) {
            plan.apply(wt, None)?;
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
}
