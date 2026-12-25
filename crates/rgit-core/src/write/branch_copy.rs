//! `branch -c/-C` copies and `branch -m/-M` renames with their reflogs and
//! `branch.<name>.*` configuration, on files and reftable stores.
//!
//! The reference and its reflog are published first, under the usual
//! lock-then-rename protocol (files) or one stack transaction (reftable).
//! The configuration follows through one `config.lock` publication, so an
//! interruption between the two leaves a complete reference without its
//! copied settings, as C Git does.

use crate::{Error, branch_query::short_ref};

use super::{
    LockFile,
    branch::{
        Head, LocalRepository, PACKED_REFS, Transfer as ReftableTransfer, WorkflowError,
        branch_name, direct, join, log_line, optional_lock, preflight_path, publish_logged,
        read_log_history, transfer_message,
    },
    config::{Edit, append, assignment, header},
    failpoint,
    refs::create_ref_dirs,
};

impl LocalRepository {
    /// Copy `old` (default: the current branch) to `new`. With `force`, an
    /// existing `new` that no worktree has checked out is replaced.
    pub fn copy_branch(&self, old: Option<&[u8]>, new: &[u8], force: bool) -> Result<(), Error> {
        let _fsync = self.store.enter_fsync_policy()?;
        self.preflight()?;
        let old = self.transfer_source(old)?;
        let new_full = branch_name(new)?;
        if old == new_full {
            self.direct_ref(&old)?
                .ok_or_else(|| WorkflowError::MissingBranch(old.clone()))?;
            return Ok(());
        }
        if let Some(stack) = self.store.transport_reftable()? {
            let _guard = self.worktrees_lock()?;
            if force {
                self.require_unused(&new_full, false)?;
            }
            let db = self.store.object_database()?;
            super::ReftableBranches::new(&stack, &db).transfer(
                short_ref(&old),
                new,
                self.hash(),
                self.table_log(&transfer_message(b"copied", &old, &new_full))?,
                ReftableTransfer::Copy,
                force,
            )?;
        } else {
            self.copy_files_branch(&old, &new_full, force)?;
        }
        self.copy_branch_config(short_ref(&old), new)
            .map_err(|source| {
                WorkflowError::Interrupted {
                    stage: "branch copied before its configuration",
                    source,
                }
                .into()
            })
    }

    /// Rename `old` (default: the current branch) to `new`, moving the
    /// reflog and `branch.<old>.*` configuration.
    pub fn move_branch(&self, old: Option<&[u8]>, new: &[u8], force: bool) -> Result<(), Error> {
        let _fsync = self.store.enter_fsync_policy()?;
        self.preflight()?;
        let old = self.transfer_source(old)?;
        let new_full = branch_name(new)?;
        let rename = || -> Result<(), Error> {
            if let Some(stack) = self.store.transport_reftable()? {
                let _guard = self.worktrees_lock()?;
                let current = self.head()? == Head::Branch(old.clone());
                self.require_unused(&old, current)?;
                if force && old != new_full {
                    self.require_unused(&new_full, false)?;
                }
                let db = self.store.object_database()?;
                super::ReftableBranches::new(&stack, &db).transfer(
                    short_ref(&old),
                    new,
                    self.hash(),
                    self.table_log(&transfer_message(b"renamed", &old, &new_full))?,
                    ReftableTransfer::Rename,
                    force,
                )?;
            } else {
                self.rename_files_branch(Some(short_ref(&old)), new, force)?;
            }
            Ok(())
        };
        if old == new_full {
            return rename();
        }
        let plan = |config: &crate::store::config::Config| -> Result<Vec<Edit>, Error> {
            let mut edits = Vec::new();
            for ((section, subsection), span) in &config.headers {
                if section.eq_ignore_ascii_case(b"branch")
                    && subsection.as_deref() == Some(short_ref(&old))
                {
                    edits.push((span.clone(), header(b"branch", Some(new))?));
                }
            }
            Ok(edits)
        };
        // Ordinary renames expose a completed ref move if config cleanup
        // fails. Nested moves must stage config before displacing the source.
        if !super::branch::is_parent(&old, &new_full) && !super::branch::is_parent(&new_full, &old)
        {
            rename()?;
            return self.edit_config(plan).map(drop).map_err(|source| {
                WorkflowError::Interrupted {
                    stage: "branch renamed before its configuration",
                    source,
                }
                .into()
            });
        }
        let edited = self.edit_config_with(|config| Ok((plan(config)?, ())), |()| rename())?;
        if !edited {
            rename()?;
        }
        Ok(())
    }

    fn transfer_source(&self, old: Option<&[u8]>) -> Result<Vec<u8>, Error> {
        match (old, self.head()?) {
            (Some(old), _) => branch_name(old),
            (None, Head::Branch(name)) => Ok(name),
            (None, Head::Detached(_)) => Err(Error::UnsupportedCapability(
                "branch copy or rename from detached HEAD",
            )),
        }
    }

    fn copy_files_branch(&self, old: &[u8], new: &[u8], force: bool) -> Result<(), Error> {
        let id = self
            .direct_ref(old)?
            .ok_or_else(|| WorkflowError::MissingBranch(old.to_vec()))?;
        let replaced = self.direct_ref(new)?;
        if replaced.is_some() && !force {
            return Err(WorkflowError::BranchExists(new.to_vec()).into());
        }
        self.sync_object(id)?;
        let signature = self.log_identity()?;
        let message = transfer_message(b"copied", old, new);
        let old_log = join(b"logs", old);
        let new_log_name = join(b"logs", new);
        preflight_path(&self.common, &old_log)?;
        let guard = self.worktrees_lock()?;
        let head_guard = self.store.lock_ref(&self.git, super::branch::HEAD)?;
        if replaced.is_some() {
            self.require_unused(new, false)?;
            preflight_path(&self.common, &new_log_name)?;
            create_ref_dirs(&self.common, &new_log_name)?;
        } else {
            self.prepare_branch(new)?;
        }
        let old_log_guard = optional_lock(&self.store, &self.common, &old_log)?;
        let old_lock = optional_lock(&self.store, &self.common, old)?;
        let mut new_lock = self.lock_branch(new, replaced)?;
        let packed_lock = self.store.lock_ref(&self.common, PACKED_REFS)?;
        self.check_branch(old, Some(id))?;
        self.check_branch(new, replaced)?;
        let mut new_log = LockFile::acquire_at(
            &self.common,
            &new_log_name,
            crate::fsx::FsyncComponent::Reference,
        )?;
        if let Some(history) = read_log_history(&self.common, &old_log)? {
            new_log.write_all(&history)?;
        }
        new_log.write_all(&log_line(self.hash(), Some(id), id, &signature, &message)?)?;
        new_log.sync_content()?;
        new_lock.write_all(&direct(id)?)?;
        new_lock.sync_content()?;
        failpoint("branch.copy-before-publish")?;
        guard.confirm_ownership()?;
        head_guard.confirm_ownership()?;
        packed_lock.confirm_ownership()?;
        super::branch::confirm(&old_lock)?;
        super::branch::confirm(&old_log_guard)?;
        new_lock.confirm_ownership()?;
        new_log.publish_synced()?;
        publish_logged(new_lock)
    }

    /// Append a copy of every `branch.<old>.*` entry as `branch.<new>.*`.
    fn copy_branch_config(&self, old: &[u8], new: &[u8]) -> Result<(), Error> {
        self.edit_config(|config| {
            let mut edits: Vec<Edit> = Vec::new();
            // Like C Git, the copied section follows the source's last entry.
            let mut body = Vec::new();
            let mut last = None;
            for (entry, span) in config.entries().iter().zip(&config.variables) {
                if entry.section.eq_ignore_ascii_case(b"branch")
                    && entry.subsection.as_deref() == Some(old)
                {
                    body.extend_from_slice(b"\t");
                    match &entry.value {
                        Some(value) => body.extend_from_slice(&assignment(&entry.name, value)?),
                        None => body.extend_from_slice(&entry.name),
                    }
                    body.push(b'\n');
                    last = Some(span.end);
                }
            }
            if let Some(end) = last {
                let raw = config.raw();
                let mut bytes = header(b"branch", Some(new))?;
                bytes.push(b'\n');
                bytes.extend_from_slice(&body);
                match raw[end..].iter().position(|&b| b == b'\n') {
                    Some(newline) => {
                        let at = end + newline + 1;
                        edits.push((at..at, bytes));
                    }
                    None => edits.push(append(config, bytes)),
                }
            }
            Ok(edits)
        })
        .map(drop)
    }

    /// The description stored in `branch.<name>.description`, if any.
    pub fn branch_description(&self, name: &[u8]) -> Result<Option<Vec<u8>>, Error> {
        let key = [b"branch.", name, b".description"].concat();
        Ok(self.config_get(&key)?.pop())
    }

    /// Store a branch description, or remove it when `description` is empty.
    pub fn set_branch_description(&self, name: &[u8], description: &[u8]) -> Result<(), Error> {
        let full = branch_name(name)?;
        self.direct_ref(&full)?
            .ok_or(WorkflowError::MissingBranch(full))?;
        let key = [b"branch.", name, b".description"].concat();
        if description.is_empty() {
            self.config_unset(&key, false)?;
        } else {
            self.config_set(&key, description)?;
        }
        Ok(())
    }
}
