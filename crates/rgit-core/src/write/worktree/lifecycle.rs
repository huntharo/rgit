use super::*;

use crate::fsx::Meta;
use crate::write::branch::missing;
use std::io;

pub struct PrunedWorktree {
    pub name: Vec<u8>,
    pub reason: &'static str,
}

struct Registration {
    name: Vec<u8>,
    admin: Anchor,
    pointer: Option<Vec<u8>>,
    dotgit: Option<PathBuf>,
}

impl Registration {
    fn confirm(&self, registry: &Anchor) -> Result<(), Error> {
        if registry.lstat(&self.name)?.map(|meta| meta.id) != Some(self.admin.id()?)
            || read(&self.admin, GITDIR, PATH_LIMIT)? != self.pointer
        {
            return Err(WorkflowError::Conflict(self.name.clone()).into());
        }
        Ok(())
    }

    fn worktree(&self) -> Option<&Path> {
        self.dotgit.as_deref().and_then(Path::parent)
    }

    fn validate_common(&self) -> Result<(), Error> {
        let commondir = read(&self.admin, b"commondir", PATH_LIMIT)?;
        if commondir.as_deref().map(|s| s.trim_ascii_end()) != Some(b"../..") {
            return Err(WorkflowError::Malformed("linked commondir").into());
        }
        Ok(())
    }

    fn prune_reason(&self, cutoff: Option<i64>) -> Result<Option<&'static str>, Error> {
        if self.admin.lstat(LOCKED)?.is_some() {
            return Ok(None);
        }
        if self.pointer.is_none() {
            return Ok(Some("gitdir file does not exist"));
        }
        let Some(worktree) = self.worktree() else {
            return Ok(Some("invalid gitdir file"));
        };
        if let Some(worktree) = open_worktree(worktree)?
            && worktree.lstat(DOTGIT)?.is_some()
        {
            // Preserve any existing checkout, including ones that need repair.
            return Ok(None);
        }
        let index = self.admin.lstat(b"index")?;
        if cutoff.is_some_and(|cutoff| index.is_some_and(|index| index.mtime.0 > cutoff)) {
            return Ok(None);
        }
        Ok(Some("gitdir file points to non-existent location"))
    }
}

fn open_worktree(path: &Path) -> Result<Option<Anchor>, Error> {
    match Anchor::open(path, Root::Worktree) {
        Ok(anchor) => Ok(Some(anchor)),
        Err(error) if missing(&error) => Ok(None),
        Err(error) => Err(error),
    }
}

fn read_gitfile(worktree: &Anchor) -> Result<Option<Vec<u8>>, Error> {
    read(worktree, DOTGIT, PATH_LIMIT)
}

fn gitfile_target(worktree: &Anchor, bytes: &[u8]) -> Result<PathBuf, Error> {
    let raw = bytes
        .strip_prefix(b"gitdir: ")
        .ok_or(WorkflowError::Malformed("linked .git pointer"))?;
    pointer_path(worktree.display_path(), raw)
}

fn gitfile_value(admin: &Anchor) -> Result<Vec<u8>, Error> {
    Ok([
        b"gitdir: ".as_slice(),
        &pointer_bytes(admin.display_path())?,
        b"\n",
    ]
    .concat())
}

fn reverse_value(worktree: &Path) -> Result<Vec<u8>, Error> {
    Ok([pointer_bytes(&worktree.join(".git"))?.as_slice(), b"\n"].concat())
}

fn metadata_conflict(path: &[u8]) -> Error {
    WorkflowError::Conflict(path.to_vec()).into()
}

fn require_regular(meta: Option<Meta>, path: &[u8]) -> Result<Meta, Error> {
    meta.filter(|entry| matches!(entry.kind, Kind::File { .. }))
        .ok_or_else(|| metadata_conflict(path))
}

impl LocalRepository {
    fn registrations(&self) -> Result<Option<(Anchor, Vec<Registration>)>, Error> {
        if self.common.lstat(WORKTREES)?.is_none() {
            return Ok(None);
        }
        let registry = self.common.sub(WORKTREES)?;
        let mut entries = registry.read_dir(b"")?;
        entries.sort_unstable_by(|a, b| a.0.cmp(&b.0));
        let mut registrations = Vec::new();
        for (name, kind) in entries {
            if name.starts_with(PRIVATE) {
                continue;
            }
            if kind != Kind::Dir {
                return Err(Error::UnsupportedCapability(
                    "non-directory worktree administrative entry",
                ));
            }
            let admin = registry.sub(&name)?;
            let pointer = read(&admin, GITDIR, PATH_LIMIT)?;
            let dotgit = pointer
                .as_deref()
                .and_then(|pointer| pointer_path(admin.display_path(), pointer).ok())
                .filter(|path| path.file_name().is_some_and(|name| name == ".git"));
            registrations.push(Registration {
                name,
                admin,
                pointer,
                dotgit,
            });
        }
        Ok(Some((registry, registrations)))
    }

    fn registration(&self, path: &Path) -> Result<(Anchor, Registration), Error> {
        let main = self.main_worktree()?.path;
        let normalized = path.is_absolute().then(|| normalize(path)).transpose()?;
        let canonical = path
            .is_absolute()
            .then(|| path.canonicalize())
            .and_then(Result::ok);
        let matches = |candidate: &Path| {
            normalized
                .as_deref()
                .is_some_and(|path| same_path(candidate, path))
                || canonical
                    .as_deref()
                    .is_some_and(|path| same_path(candidate, path))
        };
        if matches(&main) {
            return Err(Error::UnsupportedCapability(
                "worktree operation on the main worktree",
            ));
        }
        let (registry, entries) = self
            .registrations()?
            .ok_or_else(|| WorkflowError::ChangedWorktree(path.to_path_buf()))?;
        let unique = |candidate: &Path| !path.is_absolute() && candidate.ends_with(path);
        let matching = |entry: &Registration| entry.worktree().is_some_and(matches);
        let suffix = !entries.iter().any(matching);
        let mut found = entries
            .into_iter()
            .filter(|entry| matching(entry) || suffix && entry.worktree().is_some_and(unique));
        let entry = found
            .next()
            .filter(|_| found.next().is_none())
            .ok_or_else(|| WorkflowError::ChangedWorktree(path.to_path_buf()))?;
        entry.validate_common()?;
        Ok((registry, entry))
    }

    pub fn lock_worktree(&self, path: &Path, reason: &[u8]) -> Result<(), Error> {
        let _fsync = self.store.enter_fsync_policy()?;
        self.preflight()?;
        if reason.len() >= PATH_LIMIT || reason.contains(&0) {
            return Err(WorkflowError::Malformed("worktree lock reason").into());
        }
        let (registry, entry) = self.registration(path)?;
        if entry.admin.lstat(LOCKED)?.is_some() {
            return Err(Error::AlreadyExists(
                entry.admin.display_path().join("locked"),
            ));
        }
        let guard = self.worktrees_lock()?;
        let mut lock =
            LockFile::acquire_at(&entry.admin, LOCKED, crate::fsx::FsyncComponent::Reference)?;
        if !reason.is_empty() {
            lock.write_all(reason)?;
            if !reason.ends_with(b"\n") {
                lock.write_all(b"\n")?;
            }
        }
        failpoint("worktree.before-lock")?;
        guard.confirm_ownership()?;
        confirm_registry(&self.common, &registry)?;
        entry.confirm(&registry)?;
        lock.commit_new()
    }

    pub fn unlock_worktree(&self, path: &Path) -> Result<(), Error> {
        let _fsync = self.store.enter_fsync_policy()?;
        self.preflight()?;
        let (registry, entry) = self.registration(path)?;
        let marker = entry
            .admin
            .lstat(LOCKED)?
            .ok_or(Error::UnsupportedCapability("worktree is not locked"))?;
        let before = require_regular(Some(marker), LOCKED)?;
        let guard = self.worktrees_lock()?;
        let lock =
            LockFile::acquire_at(&entry.admin, LOCKED, crate::fsx::FsyncComponent::Reference)?;
        failpoint("worktree.before-unlock")?;
        guard.confirm_ownership()?;
        lock.confirm_ownership()?;
        confirm_registry(&self.common, &registry)?;
        entry.confirm(&registry)?;
        if entry.admin.lstat(LOCKED)? != Some(before) {
            return Err(metadata_conflict(LOCKED));
        }
        entry.admin.unlink(LOCKED)?;
        failpoint("worktree.after-unlock")
            .and_then(|()| {
                entry
                    .admin
                    .sync_component(crate::fsx::FsyncComponent::Reference)
            })
            .map_err(|source| {
                WorkflowError::Interrupted {
                    stage: "worktree lock removed; synchronization failed",
                    source,
                }
                .into()
            })
    }

    pub fn prune_worktrees(
        &self,
        cutoff: Option<i64>,
        dry_run: bool,
    ) -> Result<Vec<PrunedWorktree>, Error> {
        let _fsync = self.store.enter_fsync_policy()?;
        self.preflight()?;
        let Some((registry, entries)) = self.registrations()? else {
            return Ok(Vec::new());
        };
        if !dry_run && registry.id()?.volume != self.common.id()?.volume {
            return Err(Error::UnsupportedCapability(
                "cross-filesystem worktree prune",
            ));
        }
        let mut plan = Vec::new();
        for entry in entries {
            if entry.admin.id()? == self.git.id()? {
                continue;
            }
            if let Some(reason) = entry.prune_reason(cutoff)? {
                let contents = if dry_run {
                    Vec::new()
                } else {
                    list_for_removal(&entry.admin, true)?
                };
                plan.push((entry, reason, contents));
            }
        }
        if !dry_run && !plan.is_empty() {
            let guard = self.worktrees_lock()?;
            for (entry, reason, contents) in &plan {
                let temp = format!(".rgit-wt-prune-{}", unique_suffix()).into_bytes();
                let id = entry.admin.id()?;
                let _claims = claim_guards(&entry.admin, contents)?;
                failpoint("worktree.before-prune")?;
                guard.confirm_ownership()?;
                confirm_registry(&self.common, &registry)?;
                entry.confirm(&registry)?;
                if entry.prune_reason(cutoff)? != Some(*reason)
                    || list_for_removal(&entry.admin, true)? != *contents
                {
                    return Err(metadata_conflict(&entry.name));
                }
                #[cfg(windows)]
                drop(_claims);
                registry.rename_to(&entry.name, &self.common, &temp)?;
                let cleanup = || {
                    registry.sync_component(crate::fsx::FsyncComponent::Reference)?;
                    self.common
                        .sync_component(crate::fsx::FsyncComponent::Reference)?;
                    let moved = self.common.sub(&temp)?;
                    if moved.id()? != id || list_for_removal(&moved, true)? != *contents {
                        return Err(metadata_conflict(&entry.name));
                    }
                    failpoint("worktree.after-prune")?;
                    #[cfg(windows)]
                    let _claims = claim_guards(&moved, contents)?;
                    erase(&moved, contents)?;
                    self.common.rmdir(&temp)?;
                    self.common
                        .sync_component(crate::fsx::FsyncComponent::Reference)
                };
                cleanup().map_err(|source| WorkflowError::Interrupted {
                    stage: "worktree registration removed; check the private prune directory",
                    source,
                })?;
            }
        }
        Ok(plan
            .into_iter()
            .map(|(entry, reason, _)| PrunedWorktree {
                name: entry.name,
                reason,
            })
            .collect())
    }

    pub fn move_worktree(&self, path: &Path, target: &Path, force: u8) -> Result<(), Error> {
        let _fsync = self.store.enter_fsync_policy()?;
        self.preflight()?;
        if self.store.format().relative_worktrees {
            return Err(Error::UnsupportedCapability(
                "moving a relative linked worktree layout",
            ));
        }
        if crate::fsx::HARDENING != crate::fsx::Hardening::Anchored {
            return Err(Error::UnsupportedCapability(
                "worktree move requires anchored filesystem access",
            ));
        }
        let (registry, entry) = self.registration(path)?;
        let source = entry
            .worktree()
            .ok_or(WorkflowError::Malformed("worktree gitdir"))?;
        let locked = entry.admin.lstat(LOCKED)?;
        if locked.is_some() && force < 2 {
            return Err(WorkflowError::ChangedWorktree(source.to_path_buf()).into());
        }
        let (from, from_name, source) = destination(source)?;
        let wt = from.sub(&from_name)?;
        validate_link(&wt, &entry.admin)?;
        let gitfile = read_gitfile(&wt)?.ok_or(WorkflowError::Malformed("linked .git pointer"))?;
        let target = match target.symlink_metadata() {
            Ok(meta) if meta.is_dir() => target.join(native_name(&from_name)?),
            Ok(_) => return Err(Error::AlreadyExists(target.to_path_buf())),
            Err(error) if error.kind() == io::ErrorKind::NotFound => target.to_path_buf(),
            Err(error) => return Err(error.into()),
        };
        let (to, to_name, target) = destination(&target)?;
        let volume = wt.id()?.volume;
        if target.starts_with(&source) || from.id()?.volume != volume || to.id()?.volume != volume {
            return Err(Error::UnsupportedCapability(
                "nested or cross-filesystem worktree move",
            ));
        }
        if to.lstat(&to_name)?.is_some() {
            return Err(Error::AlreadyExists(target));
        }
        let index = IndexSnapshot::read(&entry.admin)?;
        if entry.admin.lstat(b"modules")?.is_some()
            || index
                .decode(self)?
                .entries
                .iter()
                .any(|entry| entry.mode == 0o160000)
        {
            return Err(Error::UnsupportedCapability(
                "moving a worktree with submodules",
            ));
        }
        let dotgit = gitfile_value(&entry.admin)?;
        let gitdir = reverse_value(&target)?;
        let wt_id = wt.id()?;
        let guard = self.worktrees_lock()?;
        let locked_guard =
            LockFile::acquire_at(&entry.admin, LOCKED, crate::fsx::FsyncComponent::Reference)?;
        let head_guard = self.store.lock_ref(&entry.admin, HEAD)?;
        let index_guard =
            LockFile::acquire_at(&entry.admin, b"index", crate::fsx::FsyncComponent::Index)?;
        let table_guard = self
            .store
            .format()
            .reftable
            .then(|| {
                LockFile::acquire_at(
                    &entry.admin,
                    b"reftable/tables.list",
                    crate::fsx::FsyncComponent::Reference,
                )
            })
            .transpose()?;
        let mut back =
            LockFile::acquire_at(&entry.admin, GITDIR, crate::fsx::FsyncComponent::Reference)?;
        let front = LockFile::acquire_at(&wt, DOTGIT, crate::fsx::FsyncComponent::Worktree)?;
        back.write_all(&gitdir)?;
        back.sync_content()?;
        failpoint("worktree.before-move")?;
        guard.confirm_ownership()?;
        for lock in [&locked_guard, &head_guard, &index_guard, &back, &front] {
            lock.confirm_ownership()?;
        }
        super::super::branch::confirm(&table_guard)?;
        confirm_registry(&self.common, &registry)?;
        entry.confirm(&registry)?;
        confirm_root(&from)?;
        confirm_root(&to)?;
        index.confirm(&entry.admin)?;
        if from.lstat(&from_name)?.map(|meta| meta.id) != Some(wt_id)
            || entry.admin.lstat(LOCKED)? != locked
            || read_gitfile(&wt)?.as_deref() != Some(gitfile.as_slice())
        {
            return Err(WorkflowError::ChangedWorktree(source).into());
        }
        if gitfile != dotgit {
            // An absolute pointer remains valid on both sides of the rename.
            let mut front = front;
            front.write_all(&dotgit)?;
            front.commit()?;
        } else {
            drop(front);
        }
        from.rename_to(&from_name, &to, &to_name)?;
        let complete = || {
            from.sync_component(crate::fsx::FsyncComponent::Worktree)?;
            to.sync_component(crate::fsx::FsyncComponent::Worktree)?;
            failpoint("worktree.after-move")?;
            confirm_root(&to)?;
            confirm_registry(&self.common, &registry)?;
            entry.confirm(&registry)?;
            if to.lstat(&to_name)?.map(|meta| meta.id) != Some(wt_id)
                || read_gitfile(&wt)?.as_deref() != Some(dotgit.as_slice())
            {
                return Err(WorkflowError::ChangedWorktree(target).into());
            }
            back.publish_synced()
        };
        complete().map_err(|source| {
            WorkflowError::Interrupted {
                stage: "worktree directory moved; use worktree repair to finish registration",
                source,
            }
            .into()
        })
    }

    pub fn repair_worktrees(&self, paths: &[PathBuf]) -> Result<(), Error> {
        let _fsync = self.store.enter_fsync_policy()?;
        self.preflight()?;
        let Some((registry, entries)) = self.registrations()? else {
            if paths.is_empty() {
                return Ok(());
            }
            return Err(WorkflowError::Malformed("missing worktree registry").into());
        };
        let mut plan = Vec::new();
        let mut named = BTreeSet::new();
        for path in paths {
            let wt = Anchor::open(&path.canonicalize()?, Root::Worktree)?;
            let gitfile = read_gitfile(&wt)?;
            let target = gitfile
                .as_deref()
                .map(|raw| gitfile_target(&wt, raw))
                .transpose()?;
            let entry = entries
                .iter()
                .find(|entry| {
                    target
                        .as_deref()
                        .is_some_and(|target| same_path(target, entry.admin.display_path()))
                })
                .or_else(|| {
                    entries.iter().find(|entry| {
                        target.as_deref().is_some_and(|target| {
                            target.file_name() == entry.admin.display_path().file_name()
                                && target.parent().and_then(Path::file_name)
                                    == Some(std::ffi::OsStr::new("worktrees"))
                        })
                    })
                })
                .or_else(|| {
                    entries.iter().find(|entry| {
                        entry
                            .worktree()
                            .is_some_and(|path| same_path(path, wt.display_path()))
                    })
                })
                .ok_or_else(|| WorkflowError::ChangedWorktree(path.clone()))?;
            if !named.insert(entry.name.clone()) {
                return Err(metadata_conflict(&entry.name));
            }
            if let Some(old) = entry.worktree()
                && !same_path(old, wt.display_path())
                && let Some(old) = open_worktree(old)?
                && old.lstat(DOTGIT)?.is_some()
            {
                return Err(WorkflowError::ChangedWorktree(path.clone()).into());
            }
            plan.push(Repair::prepare(entry, wt, gitfile)?);
        }
        for entry in &entries {
            if named.contains(&entry.name) {
                continue;
            }
            let current = if entry.admin.id()? == self.git.id()? {
                self.store.work_dir()
            } else {
                entry.worktree()
            };
            if let Some(path) = current
                && let Some(wt) = open_worktree(path)?
                && let Some(gitfile) = read_gitfile(&wt)?
            {
                plan.push(Repair::prepare(entry, wt, Some(gitfile))?);
            }
        }
        plan.retain(|repair| repair.update_gitdir || repair.update_gitfile);
        if plan.is_empty() {
            return Ok(());
        }
        let guard = self.worktrees_lock()?;
        for repair in plan {
            repair.apply(&guard, &self.common, &registry)?;
        }
        Ok(())
    }
}

struct Repair<'a> {
    entry: &'a Registration,
    wt: Anchor,
    gitfile: Option<Vec<u8>>,
    gitdir: Vec<u8>,
    dotgit: Vec<u8>,
    update_gitfile: bool,
    update_gitdir: bool,
}

impl<'a> Repair<'a> {
    fn prepare(
        entry: &'a Registration,
        wt: Anchor,
        gitfile: Option<Vec<u8>>,
    ) -> Result<Self, Error> {
        entry.validate_common()?;
        let target = gitfile
            .as_deref()
            .map(|raw| gitfile_target(&wt, raw))
            .transpose()?;
        if let Some(target) = &target
            && !same_path(target, entry.admin.display_path())
            && (target.file_name() != entry.admin.display_path().file_name()
                || target.parent().and_then(Path::file_name)
                    != Some(std::ffi::OsStr::new("worktrees"))
                || open_worktree(target)?.is_some())
        {
            return Err(WorkflowError::ChangedWorktree(wt.display_path().to_path_buf()).into());
        }
        let update_gitfile = target
            .as_deref()
            .is_none_or(|path| !same_path(path, entry.admin.display_path()));
        let update_gitdir = entry
            .worktree()
            .is_none_or(|path| !same_path(path, wt.display_path()));
        let gitdir = reverse_value(wt.display_path())?;
        let dotgit = gitfile_value(&entry.admin)?;
        Ok(Self {
            entry,
            wt,
            gitfile,
            gitdir,
            dotgit,
            update_gitfile,
            update_gitdir,
        })
    }

    fn apply(
        self,
        guard: &crate::write::Advisory<'_>,
        common: &Anchor,
        registry: &Anchor,
    ) -> Result<(), Error> {
        let front = self
            .update_gitfile
            .then(|| LockFile::acquire_at(&self.wt, DOTGIT, crate::fsx::FsyncComponent::Worktree))
            .transpose()?;
        let back = self
            .update_gitdir
            .then(|| {
                LockFile::acquire_at(
                    &self.entry.admin,
                    GITDIR,
                    crate::fsx::FsyncComponent::Reference,
                )
            })
            .transpose()?;
        failpoint("worktree.before-repair")?;
        guard.confirm_ownership()?;
        confirm_root(&self.wt)?;
        confirm_registry(common, registry)?;
        self.entry.confirm(registry)?;
        self.entry.validate_common()?;
        if read_gitfile(&self.wt)? != self.gitfile {
            return Err(metadata_conflict(DOTGIT));
        }
        if self.update_gitdir
            && let Some(old) = self.entry.worktree()
            && let Some(old) = open_worktree(old)?
            && old.lstat(DOTGIT)?.is_some()
        {
            return Err(metadata_conflict(GITDIR));
        }
        if let Some(mut front) = front {
            front.write_all(&self.dotgit)?;
            front.commit()?;
            failpoint("worktree.after-repair-gitfile")?;
        }
        if let Some(mut back) = back {
            back.write_all(&self.gitdir)?;
            back.commit()?;
        }
        Ok(())
    }
}
