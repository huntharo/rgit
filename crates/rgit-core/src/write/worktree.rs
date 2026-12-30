//! Linked worktree layout and descriptor-relative publication and removal.

use std::{
    collections::{BTreeSet, HashMap},
    io::Write,
    path::{Component, Path, PathBuf},
};

use rgit_kernel::{oid::Oid, path::validate_component};

use crate::{
    Error,
    fsx::{Anchor, FileId, Kind, Root},
    reftable::{Change, Hash, LogChange, RefValue, Stack},
};

use super::{
    LockFile,
    branch::{
        HEAD, Head, LocalRepository, WorkflowError, boxed, branch_name, direct, is_parent,
        log_line, native_bytes, preflight_path, publish_logged, read,
    },
    failpoint,
    init::{REFTABLE_HEAD, REFTABLE_SENTINEL},
    object::unique_suffix,
    refs_migrate::parse_log,
    switch::{Checkout, IndexSnapshot, check_content, indexed, tree_index},
};

const WORKTREES: &[u8] = b"worktrees";
const PRIVATE: &[u8] = b".rgit-wt-";
const PATH_LIMIT: usize = 64 * 1024;
const GITDIR: &[u8] = b"gitdir";
const DOTGIT: &[u8] = b".git";
const LOCKED: &[u8] = b"locked";

pub(super) mod donors;
mod lifecycle;
pub use lifecycle::PrunedWorktree;
mod reshare;
pub use reshare::{ReshareItem, ReshareReport, ReshareSkip};

pub struct Worktree {
    pub path: PathBuf,
    pub branch: Option<Vec<u8>>,
    pub id: Option<Oid>,
    pub bare: bool,
    pub locked: Option<Vec<u8>>,
    pub prunable: bool,
}

pub enum WorktreeTarget<'a> {
    Auto(Option<&'a [u8]>),
    New {
        branch: &'a [u8],
        start: Option<&'a [u8]>,
    },
    Detached(Option<&'a [u8]>),
    /// Attach the new worktree to an unborn branch with an empty index.
    Orphan(&'a [u8]),
}

struct LinkedPath {
    name: Vec<u8>,
    admin: Anchor,
    path: PathBuf,
}

struct Linked {
    info: Worktree,
    name: Vec<u8>,
    admin: Anchor,
}

impl LocalRepository {
    /// Map each branch full refname (`refs/heads/...`) checked out in a
    /// worktree to its worktree path.
    ///
    /// When `exclude_current` is `true`, the current worktree is omitted (and a
    /// single-worktree repository returns an empty map without scanning).
    /// Non-bare worktrees take precedence over a bare main repository whose
    /// `HEAD` names the same branch.
    pub(crate) fn checked_out_worktree_paths(
        store: &crate::store::Repository,
        exclude_current: bool,
    ) -> Result<HashMap<Vec<u8>, PathBuf>, Error> {
        let local = Self {
            store: store.clone(),
            common: store.shared().clone(),
            git: store.git_anchor().clone(),
            wt: store.worktree_anchor().cloned(),
        };
        let current_id = local.git.id()?;
        let main_is_current = local.common.id()? == current_id;
        if exclude_current && main_is_current && local.common.lstat(WORKTREES)?.is_none() {
            return Ok(HashMap::new());
        }
        let (main_path, bare) = local.main_path()?;
        let main_branch = match local.worktree_head(&local.common) {
            Ok(Head::Branch(branch)) => {
                Some(store.symbolic_reference(&branch, true)?.unwrap_or(branch))
            }
            Ok(Head::Detached(_)) | Err(Error::InvalidRefName(_)) => None,
            Err(error) => return Err(error),
        };
        let mut linked = local.linked_paths()?;
        linked.sort_unstable_by(|a, b| a.path.as_os_str().cmp(b.path.as_os_str()));
        let mut paths = HashMap::new();
        if !bare
            && !(exclude_current && main_is_current)
            && let Some(branch) = &main_branch
        {
            paths
                .entry(branch.clone())
                .or_insert_with(|| main_path.clone());
        }
        for entry in linked {
            if exclude_current && entry.admin.id()? == current_id {
                continue;
            }
            if let Head::Branch(branch) = local.worktree_head(&entry.admin)? {
                let resolved = store.symbolic_reference(&branch, true)?.unwrap_or(branch);
                paths.entry(resolved).or_insert(entry.path);
            }
        }
        if bare
            && !(exclude_current && main_is_current)
            && let Some(branch) = main_branch
        {
            paths.entry(branch).or_insert(main_path);
        }
        Ok(paths)
    }

    fn effective_core_abbrev(&self) -> Result<Option<Option<Vec<u8>>>, Error> {
        if let Some(overrides) = crate::config_overrides()
            && let Some(entry) = overrides.get(b"core", None, b"abbrev")
        {
            return Ok(Some(entry.value.clone()));
        }
        let settings = crate::store::config_stack::load(
            self.git.display_path(),
            Some(&self.store),
            None,
            true,
            &[],
        )?;
        Ok(settings
            .iter()
            .rev()
            .find(|setting| {
                setting.entry.section.eq_ignore_ascii_case(b"core")
                    && setting.entry.subsection.is_none()
                    && setting.entry.name.eq_ignore_ascii_case(b"abbrev")
            })
            .map(|setting| setting.entry.value.clone()))
    }

    /// Resolve `core.abbrev` (including dynamic repository auto-abbreviation)
    /// and abbreviate each non-bare worktree's HEAD object ID.
    ///
    /// Returns `(abbreviated_oids, column_width)` where `abbreviated_oids[i]`
    /// is `Some(hex)` for non-bare worktrees (including unborn/orphan zeros
    /// scaled to the repository abbreviation width) and `None` for bare
    /// worktrees.
    pub fn abbreviate_worktree_heads(
        &self,
        worktrees: &[Worktree],
    ) -> Result<(Vec<Option<String>>, usize), Error> {
        const MAX_HEX_WIDTH: usize = 64;
        let hex_len = self.hash().byte_len() * 2;
        let (requested_len, base_width) = match self.effective_core_abbrev()? {
            None => (None, None),
            Some(None) => {
                return Err(Error::Other(
                    "bad numeric config value 'true' for 'core.abbrev'".into(),
                ));
            }
            Some(Some(raw)) if raw.eq_ignore_ascii_case(b"auto") => (None, None),
            Some(Some(raw))
                if [b"no".as_slice(), b"false", b"off"]
                    .iter()
                    .any(|word| raw.eq_ignore_ascii_case(word)) =>
            {
                (Some(hex_len), Some(MAX_HEX_WIDTH))
            }
            Some(Some(raw)) => {
                let parsed = crate::store::config_query::parse_integer(&raw).map_err(|_| {
                    Error::Other(
                        format!(
                            "bad numeric config value '{}' for 'core.abbrev'",
                            String::from_utf8_lossy(&raw)
                        )
                        .into(),
                    )
                })?;
                let length = usize::try_from(parsed)
                    .ok()
                    .filter(|&n| n >= 4)
                    .ok_or_else(|| {
                        Error::Other(format!("abbrev length out of range: {parsed}").into())
                    })?;
                (Some(length.min(hex_len)), Some(length.min(256)))
            }
        };
        let resolved_len = match requested_len {
            Some(length) => length,
            None => {
                let db = self.store.object_database()?;
                crate::store::odb::ReadSession::new(db).auto_abbrev()?
            }
        };
        let repo = crate::Repository {
            inner: self.store.clone(),
        };
        let mut abbreviations = repo.abbreviations(Some(resolved_len))?;
        let abbrev_len = resolved_len.clamp(4, hex_len);
        let base_width = base_width.unwrap_or(abbrev_len);
        let null_short = "0".repeat(abbrev_len);
        let mut out = Vec::with_capacity(worktrees.len());
        let mut max_width = base_width;
        for entry in worktrees {
            if entry.bare {
                out.push(None);
                continue;
            }
            let short = match entry.id {
                Some(oid) => abbreviations.diff_id(crate::ObjectId::from(oid))?,
                None => null_short.clone(),
            };
            max_width = max_width.max(short.len());
            out.push(Some(short));
        }
        Ok((out, max_width))
    }

    pub fn worktrees(&self) -> Result<Vec<Worktree>, Error> {
        let mut worktrees = vec![self.main_worktree()?];
        worktrees.extend(
            self.linked_worktrees()?
                .into_iter()
                .map(|linked| linked.info),
        );
        // Registration names stay fixed across moves. Git lists the main
        // worktree first and sorts the rest by their current paths.
        worktrees[1..].sort_unstable_by(|a, b| a.path.as_os_str().cmp(b.path.as_os_str()));
        Ok(worktrees)
    }

    /// Every non-bare, present worktree with its per-worktree Git
    /// directory (the common directory for the main worktree).
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    pub(super) fn worktree_gitdirs(&self) -> Result<Vec<(PathBuf, Anchor)>, Error> {
        let mut out = Vec::new();
        let main = self.main_worktree()?;
        if !main.bare {
            out.push((main.path, self.common.clone()));
        }
        for linked in self.linked_worktrees()? {
            if !linked.info.prunable {
                out.push((linked.info.path, linked.admin));
            }
        }
        Ok(out)
    }

    fn worktree_head(&self, git: &Anchor) -> Result<Head, Error> {
        if !self.store.format().reftable {
            return Head::read(git, self.hash());
        }
        let stack = Stack::open_at(git, reftable_hash(self.hash())).map_err(boxed)?;
        match stack.reference(HEAD).map_err(boxed)? {
            Some(RefValue::Symbolic(target)) => {
                if !target.starts_with(b"refs/heads/")
                    || rgit_kernel::refname::validate_refname(&target).is_err()
                {
                    return Err(Error::InvalidRefName(target));
                }
                Ok(Head::Branch(target))
            }
            Some(RefValue::Direct(id)) => Ok(Head::Detached(Oid::from_bytes(self.hash(), &id)?)),
            _ => Err(WorkflowError::Malformed("worktree reftable HEAD").into()),
        }
    }

    fn main_path(&self) -> Result<(PathBuf, bool), Error> {
        let bare = self
            .store
            .config()
            .boolean(b"core", b"bare")
            .map_err(boxed)?
            .unwrap_or(false);
        let common = self.common.display_path();
        let path = if bare {
            common.to_path_buf()
        } else if common.file_name().is_some_and(|name| name == ".git") {
            common
                .parent()
                .ok_or(WorkflowError::Malformed("main worktree path"))?
                .to_path_buf()
        } else if self.git.id()? == self.common.id()? {
            self.workdir()?.display_path().to_path_buf()
        } else {
            return Err(Error::UnsupportedCapability("separate main Git directory"));
        };
        Ok((path, bare))
    }

    fn main_worktree(&self) -> Result<Worktree, Error> {
        let (path, bare) = self.main_path()?;
        let head = self.worktree_head(&self.common)?;
        self.describe(path, head, bare, None, false)
    }

    fn describe(
        &self,
        path: PathBuf,
        head: Head,
        bare: bool,
        locked: Option<Vec<u8>>,
        prunable: bool,
    ) -> Result<Worktree, Error> {
        let id = self.head_oid(&head)?;
        let branch = match head {
            Head::Branch(name) if !bare => Some(name),
            Head::Branch(_) | Head::Detached(_) => None,
        };
        Ok(Worktree {
            path,
            branch,
            id,
            bare,
            locked,
            prunable,
        })
    }

    fn linked_paths(&self) -> Result<Vec<LinkedPath>, Error> {
        if self.common.lstat(WORKTREES)?.is_none() {
            return Ok(Vec::new());
        }
        let dir = self.common.sub(WORKTREES)?;
        let mut entries = dir.read_dir(b"")?;
        entries.sort_unstable_by(|a, b| a.0.cmp(&b.0));
        let mut linked = Vec::new();
        for (name, kind) in entries {
            if name.starts_with(PRIVATE) {
                continue;
            }
            if kind != Kind::Dir {
                return Err(Error::UnsupportedCapability(
                    "non-directory worktree administrative entry",
                ));
            }
            let admin = dir.sub(&name)?;
            let raw = read(&admin, b"gitdir", PATH_LIMIT)?
                .ok_or(WorkflowError::Malformed("worktree gitdir"))?;
            let dotgit = pointer_path(admin.display_path(), &raw)?;
            if dotgit.file_name().is_none_or(|name| name != ".git") {
                return Err(WorkflowError::Malformed("worktree gitdir").into());
            }
            let path = dotgit
                .parent()
                .ok_or(WorkflowError::Malformed("worktree path"))?
                .to_path_buf();
            linked.push(LinkedPath { name, admin, path });
        }
        Ok(linked)
    }

    fn linked_worktrees(&self) -> Result<Vec<Linked>, Error> {
        let mut linked = Vec::new();
        for LinkedPath { name, admin, path } in self.linked_paths()? {
            let head = self.worktree_head(&admin)?;
            let locked =
                read(&admin, b"locked", PATH_LIMIT)?.map(|bytes| bytes.trim_ascii().to_vec());
            let prunable = if locked.is_some() {
                false
            } else {
                match Anchor::open(&path, Root::Worktree) {
                    Ok(wt) => wt.lstat(b".git")?.is_none(),
                    Err(error) if super::branch::missing(&error) => true,
                    Err(error) => return Err(error),
                }
            };
            linked.push(Linked {
                info: self.describe(path, head, false, locked, prunable)?,
                name,
                admin,
            });
        }
        Ok(linked)
    }

    pub(super) fn require_unused(&self, branch: &[u8], allow_current: bool) -> Result<(), Error> {
        let current = self.git.id()?;
        let main = self.main_worktree()?;
        let reserved = |info: &Worktree, admin: &Anchor| -> Result<bool, Error> {
            let here = admin.id()? == current;
            if info.branch.as_deref() == Some(branch) {
                return Ok(!(allow_current && here));
            }
            // A bisect or rebase can temporarily detach HEAD. The operation
            // still owns the branch it will return to. The current operation
            // must be able to reattach its own HEAD (e.g. bisect reset).
            if here || info.bare || info.branch.is_some() {
                return Ok(false);
            }
            if let Some(start) = read(admin, b"BISECT_START", PATH_LIMIT)? {
                let name = start.trim_ascii_end();
                if name == branch || Some(name) == branch.strip_prefix(b"refs/heads/") {
                    return Ok(true);
                }
            }
            for path in [
                b"rebase-merge/head-name".as_slice(),
                b"rebase-apply/head-name",
            ] {
                if read(admin, path, PATH_LIMIT)?
                    .is_some_and(|name| name.trim_ascii_end() == branch)
                {
                    return Ok(true);
                }
            }
            Ok(false)
        };
        if reserved(&main, &self.common)? {
            return Err(WorkflowError::InUse(branch.to_vec()).into());
        }
        for linked in self.linked_worktrees()? {
            if reserved(&linked.info, &linked.admin)? {
                return Err(WorkflowError::InUse(branch.to_vec()).into());
            }
        }
        Ok(())
    }

    /// Add a linked checkout, cloning each regular file from a verified donor
    /// worktree on the same copy-on-write volume (decision 0011). Missing
    /// reflink support or an unproven donor falls back to blob bytes.
    pub fn add_worktree(&self, path: &Path, target: WorktreeTarget<'_>) -> Result<(), Error> {
        self.add_worktree_with(path, target, None)
    }

    /// Add a linked checkout. `lock` publishes the registration already
    /// locked with that reason (empty for C Git's default reason).
    pub fn add_worktree_with(
        &self,
        path: &Path,
        target: WorktreeTarget<'_>,
        lock: Option<&[u8]>,
    ) -> Result<(), Error> {
        self.add_worktree_from(path, target, lock, None)
    }

    /// Pin an explicit reflink source for creation and later checkouts.
    pub fn add_worktree_from(
        &self,
        path: &Path,
        target: WorktreeTarget<'_>,
        lock: Option<&[u8]>,
        source: Option<&Path>,
    ) -> Result<(), Error> {
        self.add_worktree_reflink(path, target, lock, source, None)
    }
    pub fn add_worktree_reflink(
        &self,
        path: &Path,
        target: WorktreeTarget<'_>,
        lock: Option<&[u8]>,
        source: Option<&Path>,
        reflink: Option<bool>,
    ) -> Result<(), Error> {
        let _fsync = self.store.enter_fsync_policy()?;
        self.preflight()?;
        let marker = source.map(|path| donors::marker(self, path)).transpose()?;
        if lock.is_some_and(|reason| reason.contains(&0) || reason.len() >= 4096) {
            return Err(WorkflowError::Malformed("worktree lock reason").into());
        }
        let (parent, leaf, path) = destination(path)?;
        if path.starts_with(self.common.display_path()) || path.starts_with(self.git.display_path())
        {
            return Err(Error::UnsupportedCapability(
                "worktree inside a Git directory",
            ));
        }
        let existing = parent.lstat(&leaf)?;
        if let Some(meta) = existing
            && (meta.kind != Kind::Dir || !parent.read_dir(&leaf)?.is_empty())
        {
            return Err(Error::AlreadyExists(path));
        }
        let orphan = matches!(target, WorktreeTarget::Orphan(_));
        let (head, id, create) = match target {
            WorktreeTarget::Auto(Some(revision)) => {
                let name = branch_name(revision);
                match name.and_then(|name| self.direct_ref(&name).map(|id| (name, id))) {
                    Ok((name, Some(id))) => (Head::Branch(name), id, false),
                    Ok((_, None)) | Err(Error::InvalidRefName(_)) => {
                        let id = self.resolve_commit(revision)?;
                        (Head::Detached(id), id, false)
                    }
                    Err(error) => return Err(error),
                }
            }
            WorktreeTarget::Auto(None) => {
                let name = branch_name(&leaf)?;
                match self.direct_ref(&name)? {
                    Some(id) => (Head::Branch(name), id, false),
                    None => (Head::Branch(name), self.resolve_commit(HEAD)?, true),
                }
            }
            WorktreeTarget::New { branch, start } => (
                Head::Branch(branch_name(branch)?),
                self.resolve_commit(start.unwrap_or(HEAD))?,
                true,
            ),
            WorktreeTarget::Detached(revision) => {
                let id = self.resolve_commit(revision.unwrap_or(HEAD))?;
                (Head::Detached(id), id, false)
            }
            WorktreeTarget::Orphan(branch) => {
                let name = branch_name(branch)?;
                self.require_unused(&name, false)?;
                if self.direct_ref(&name)?.is_some() {
                    return Err(WorkflowError::BranchExists(name).into());
                }
                // The placeholder object ID is never published: an orphan
                // worktree names an unborn branch and logs nothing.
                (
                    Head::Branch(name),
                    Oid::from_bytes(self.hash(), &vec![0; self.hash().byte_len()])?,
                    false,
                )
            }
        };
        let checkout_id = (!orphan).then_some(id);
        let shared_stack = self.store.transport_reftable()?;
        let source_head = self.head()?;
        let source_id = self.head_oid(&source_head)?;
        if let Head::Branch(name) = &head {
            self.require_unused(name, false)?;
            if create || orphan {
                if shared_stack.is_some() {
                    for existing in self.store.references()? {
                        let existing = existing.name;
                        if existing == *name
                            || is_parent(&existing, name)
                            || is_parent(name, &existing)
                            || (self.store.settings().ignore_case
                                && existing.eq_ignore_ascii_case(name))
                        {
                            return Err(WorkflowError::Conflict(name.clone()).into());
                        }
                    }
                } else {
                    self.preflight_new_branch(name)?;
                    preflight_path(&self.common, &super::branch::join(b"logs", name))?;
                }
            }
        }
        let target = self.tree(checkout_id)?;
        let index = tree_index(self, None, &target)?;
        let db = self.store.object_database().map_err(boxed)?;
        let paths = target.keys().cloned().collect::<BTreeSet<_>>();
        let plan = Checkout::new(self, None, &Default::default(), &target, &paths, false, &db)?;
        let donors =
            super::cow::Donors::discover_from(self, &parent, false, marker.as_deref(), reflink)?;
        let signature = self.log_identity()?;
        let backlink = pointer_bytes(&path.join(".git"))?;
        let guard = self.worktrees_lock()?;
        if self.common.mkdir(WORKTREES)? {
            self.common
                .sync_component(crate::fsx::FsyncComponent::Reference)?;
        }
        let registry = self.common.sub(WORKTREES)?;
        let name = admin_name(&registry, &leaf)?;
        let admin_path = registry.display_path().join(native_name(&name)?);
        let pointer = [b"gitdir: ".as_slice(), &pointer_bytes(&admin_path)?, b"\n"].concat();

        failpoint("worktree.before-materialize")?;
        confirm_root(&parent)?;
        confirm_registry(&self.common, &registry)?;
        let temporary = format!(".rgit-wt-{}", unique_suffix()).into_bytes();
        // Git and fsck enumerate every directory in worktrees, including
        // dot directories. Keep incomplete registrations out of that scan.
        let mut admin_stage = Stage::new(&self.common, &temporary, true)?;
        let mut wt_stage = Stage::new(&parent, &temporary, false)?;
        let result = (|| {
            let wt = &wt_stage.dir;
            let admin = &admin_stage.dir;
            plan.apply(wt, donors.as_ref())?;
            put(wt, b".git", &pointer)?;
            put(admin, b"gitdir", &[backlink.as_slice(), b"\n"].concat())?;
            put(admin, b"commondir", b"../..\n")?;
            put(admin, b"index", &index)?;
            if let Some(marker) = &marker {
                put(admin, donors::MARKER, &[marker.as_slice(), b"\n"].concat())?;
            }
            if let Some(reason) = lock {
                let reason: &[u8] = if reason.is_empty() {
                    b"added with --lock"
                } else {
                    reason
                };
                let mut bytes = reason.to_vec();
                if !bytes.ends_with(b"\n") {
                    bytes.push(b'\n');
                }
                put(admin, b"locked", &bytes)?;
            }
            if shared_stack.is_some() {
                admin.mkdir(b"reftable")?;
                admin.mkdir(b"refs")?;
                put(admin, b"refs/heads", REFTABLE_SENTINEL)?;
                put(admin, HEAD, REFTABLE_HEAD)?;
                put(admin, b"reftable/tables.list", b"")?;
                let mut stack = Stack::open_at(admin, reftable_hash(self.hash())).map_err(boxed)?;
                stack.set_lock_timeout(self.store.reftable_timeout()?);
                let log = log_line(
                    self.hash(),
                    None,
                    id,
                    &signature,
                    b"checkout: linked worktree",
                )?;
                let logs = if orphan {
                    Vec::new()
                } else {
                    vec![LogChange {
                        name: HEAD.to_vec(),
                        value: Some(parse_log(self.hash(), &log)?),
                    }]
                };
                stack
                    .update(
                        &[Change {
                            name: HEAD.to_vec(),
                            expected: None,
                            value: table_head(&head),
                        }],
                        &logs,
                    )
                    .map_err(boxed)?;
                admin
                    .sub(b"refs")?
                    .sync_component(crate::fsx::FsyncComponent::Reference)?;
            } else {
                put(admin, HEAD, &head.encode()?)?;
                if !orphan {
                    super::refs::create_ref_dirs(admin, b"logs/HEAD")?;
                    self.append_log(
                        admin,
                        HEAD,
                        None,
                        id,
                        &signature,
                        b"checkout: linked worktree",
                    )?;
                }
            }
            wt.sync_component(crate::fsx::FsyncComponent::Worktree)?;
            admin.sync_component(crate::fsx::FsyncComponent::Reference)?;
            // Neither staged directory is visible by its final name. Only
            // serialize Git refs once checkout and directory sync are done.
            let head_guard = self.store.lock_ref(&self.git, HEAD)?;
            let mut branch_guard = match (&head, create) {
                _ if shared_stack.is_some() || orphan => None,
                (Head::Branch(name), true) => {
                    self.prepare_branch(name)?;
                    Some(self.lock_branch(name, None)?)
                }
                (Head::Branch(name), false) => Some(self.lock_branch(name, Some(id))?),
                _ => None,
            };
            let packed_guard = shared_stack
                .is_none()
                .then(|| self.store.lock_ref(&self.common, b"packed-refs"))
                .transpose()?;
            self.check_head(&source_head, source_id)?;
            failpoint("worktree.before-publish")?;
            guard.confirm_ownership()?;
            head_guard.confirm_ownership()?;
            super::branch::confirm(&packed_guard)?;
            wt_stage.confirm()?;
            admin_stage.confirm()?;
            confirm_root(&parent)?;
            if let Head::Branch(name) = &head {
                self.require_unused(name, false)?;
                self.check_branch(name, (!create).then_some(id).filter(|_| !orphan))?;
            }
            confirm_destination(&parent, &leaf, existing.map(|meta| meta.id))?;
            if let Some(lock) = &branch_guard {
                lock.confirm_ownership()?;
            }
            if let (Some(stack), Head::Branch(name), false) = (&shared_stack, &head, orphan) {
                self.sync_object(id)?;
                let target = RefValue::Direct(id.as_bytes().to_vec());
                let mut logs = Vec::new();
                if create {
                    let log = log_line(
                        self.hash(),
                        None,
                        id,
                        &signature,
                        b"branch: created by worktree",
                    )?;
                    logs.push(LogChange {
                        name: name.clone(),
                        value: Some(parse_log(self.hash(), &log)?),
                    });
                }
                // The source HEAD and any existing destination branch
                // are CAS guards. Adding a worktree must not rewrite them.
                let mut checks = vec![(HEAD.to_vec(), Some(table_head(&source_head)))];
                let mut changes = Vec::new();
                if create {
                    changes.push(Change {
                        name: name.clone(),
                        expected: None,
                        value: target,
                    });
                } else {
                    checks.push((name.clone(), Some(target)));
                }
                stack
                    .update_scripting(
                        &changes,
                        &logs,
                        &checks,
                        self.store.settings().ignore_case,
                        || {
                            guard.confirm_ownership()?;
                            head_guard.confirm_ownership()?;
                            Ok(())
                        },
                    )
                    .map_err(boxed)?;
            }
            if create && let (Head::Branch(name), Some(mut lock)) = (&head, branch_guard.take()) {
                lock.write_all(&direct(id)?)?;
                lock.sync_content()?;
                self.append_log(
                    &self.common,
                    name,
                    None,
                    id,
                    &signature,
                    b"branch: created by worktree",
                )?;
                publish_logged(lock)?;
            }
            confirm_registry(&self.common, &registry)?;
            admin_stage.publish(&registry, &name)?;
            failpoint("worktree.after-admin")?;
            if existing.is_some() {
                parent.rmdir(&leaf)?;
            }
            wt_stage.publish(&parent, &leaf)?;
            confirm_root(&parent)?;
            confirm_registry(&self.common, &registry)?;
            Ok(())
        })();
        result.map_err(|source| {
            WorkflowError::Interrupted {
                stage: "worktree add interrupted; check worktree list for a published registration",
                source,
            }
            .into()
        })
    }

    pub fn remove_worktree(&self, path: &Path, force: bool) -> Result<(), Error> {
        self.remove_worktree_with_force(path, u8::from(force))
    }

    pub fn remove_worktree_with_force(&self, path: &Path, force: u8) -> Result<(), Error> {
        let _fsync = self.store.enter_fsync_policy()?;
        self.preflight()?;
        let (parent, leaf, path) = destination(path)?;
        let guard = self.worktrees_lock()?;
        if same_path(&path, &self.main_worktree()?.path) {
            return Err(Error::UnsupportedCapability("removing the main worktree"));
        }
        let linked = self
            .linked_worktrees()?
            .into_iter()
            .find(|linked| same_path(&linked.info.path, &path))
            .ok_or_else(|| WorkflowError::ChangedWorktree(path.clone()))?;
        if linked.info.locked.is_some() && force < 2 {
            return Err(WorkflowError::ChangedWorktree(path).into());
        }
        let wt = match parent.lstat(&leaf)? {
            Some(meta) if meta.kind == Kind::Dir => Some(parent.sub(&leaf)?),
            None if force > 0 => None,
            _ => return Err(WorkflowError::ChangedWorktree(path).into()),
        };
        let admin = &linked.admin;
        let locked = admin.lstat(LOCKED)?;
        if locked.is_some() != linked.info.locked.is_some() {
            return Err(WorkflowError::ChangedWorktree(path).into());
        }
        let index = IndexSnapshot::read(admin)?;
        let head = self.worktree_head(admin)?;
        let root = self.common.sub(WORKTREES)?;
        let admin_id = admin.id()?;
        let wt_id = wt.as_ref().map(Anchor::id).transpose()?;
        if let Some(wt) = &wt {
            validate_link(wt, admin)?;
        }
        let mut admin_entries = list_for_removal(admin, true)?;
        let _claims = claim_guards(admin, &admin_entries)?;
        let data_entries = wt
            .as_ref()
            .map(|wt| list_for_removal(wt, false))
            .transpose()?;
        if force == 0
            && let (Some(wt), Some(data)) = (&wt, &data_entries)
        {
            self.require_clean_worktree(wt, &index, &head, data)?;
        }
        let head_lock = self.store.lock_ref(admin, HEAD)?;
        let index_lock = LockFile::acquire_at(admin, b"index", crate::fsx::FsyncComponent::Index)?;
        let locked_lock =
            LockFile::acquire_at(admin, LOCKED, crate::fsx::FsyncComponent::Reference)?;
        let table_lock = self
            .store
            .format()
            .reftable
            .then(|| {
                LockFile::acquire_at(
                    admin,
                    b"reftable/tables.list",
                    crate::fsx::FsyncComponent::Reference,
                )
            })
            .transpose()?;
        let mut held = vec![b"HEAD.lock".as_slice(), b"index.lock", b"locked.lock"];
        if table_lock.is_some() {
            held.push(b"reftable/tables.list.lock");
        }
        for (&name, lock) in held.iter().zip(
            [&head_lock, &index_lock, &locked_lock]
                .into_iter()
                .chain(&table_lock),
        ) {
            admin_entries.push(Removal {
                path: name.to_vec(),
                id: lock.held_id()?,
                directory: false,
            });
        }
        admin_entries.sort_unstable_by(|a, b| a.path.cmp(&b.path));
        if root.id()?.volume != self.common.id()?.volume {
            return Err(Error::UnsupportedCapability(
                "cross-filesystem worktree removal",
            ));
        }
        failpoint("worktree.before-remove")?;
        guard.confirm_ownership()?;
        head_lock.confirm_ownership()?;
        index_lock.confirm_ownership()?;
        locked_lock.confirm_ownership()?;
        super::branch::confirm(&table_lock)?;
        confirm_root(&parent)?;
        confirm_registry(&self.common, &root)?;
        index.confirm(admin)?;
        if self.worktree_head(admin)? != head
            || admin.lstat(LOCKED)? != locked
            || root
                .lstat(&linked.name)?
                .is_none_or(|meta| meta.id != admin_id)
            || list_for_removal_with_locks(admin, true, &held)? != admin_entries
        {
            return Err(WorkflowError::ChangedWorktree(path).into());
        }
        if let (Some(wt), Some(data)) = (&wt, &data_entries) {
            validate_link(wt, admin)?;
            if parent.lstat(&leaf)?.map(|meta| meta.id) != wt_id
                || list_for_removal(wt, false)? != *data
            {
                return Err(WorkflowError::ChangedWorktree(path).into());
            }
            if force == 0 {
                self.require_clean_worktree(wt, &index, &head, data)?;
            }
        }
        let temporary = format!(".rgit-wt-remove-{}", unique_suffix()).into_bytes();
        let result = (|| {
            if let (Some(wt), Some(data)) = (&wt, &data_entries) {
                parent.rename_noreplace(&leaf, &temporary)?;
                parent.sync_component(crate::fsx::FsyncComponent::Worktree)?;
                let moved = parent.sub(&temporary)?;
                if moved.id()? != wt.id()? {
                    return Err(WorkflowError::ChangedWorktree(path.clone()).into());
                }
                failpoint("worktree.after-unlink")?;
                erase(&moved, data)?;
                parent.rmdir(&temporary)?;
                parent.sync_component(crate::fsx::FsyncComponent::Worktree)?;
            }
            admin_entries.retain(|entry| !held.contains(&entry.path.as_slice()));
            // NTFS refuses moving directories with open handles below them.
            // Close only our own locks, then check that nothing else entered
            // the directory while the repository registration guard is held.
            #[cfg(windows)]
            {
                drop(head_lock);
                drop(locked_lock);
                drop(index_lock);
                drop(table_lock);
                drop(_claims);
                if list_for_removal(admin, true)? != admin_entries {
                    return Err(WorkflowError::ChangedWorktree(path.clone()).into());
                }
            }
            let admin_temp = format!(".rgit-wt-remove-{}", unique_suffix()).into_bytes();
            // Git and fsck enumerate every directory inside `.git/worktrees/`,
            // including dot directories. Move the admin directory into
            // `self.common` before erasing it so a crash never pollutes that scan.
            root.rename_to(&linked.name, &self.common, &admin_temp)?;
            root.sync_component(crate::fsx::FsyncComponent::Reference)?;
            self.common
                .sync_component(crate::fsx::FsyncComponent::Reference)?;
            let moved = self.common.sub(&admin_temp)?;
            if moved.id()? != admin_id {
                return Err(WorkflowError::ChangedWorktree(path.clone()).into());
            }
            #[cfg(not(windows))]
            {
                drop(head_lock);
                drop(locked_lock);
                drop(index_lock);
                drop(table_lock);
            }
            #[cfg(windows)]
            let _claims = claim_guards(&moved, &admin_entries)?;
            erase(&moved, &admin_entries)?;
            self.common.rmdir(&admin_temp)?;
            self.common
                .sync_component(crate::fsx::FsyncComponent::Reference)
        })();
        result.map_err(|source| WorkflowError::Interrupted {
            stage: "worktree removal interrupted; check the registration and private removal directory",
            source,
        }.into())
    }

    fn require_clean_worktree(
        &self,
        wt: &Anchor,
        snapshot: &IndexSnapshot,
        head: &Head,
        entries: &[Removal],
    ) -> Result<(), Error> {
        let index = indexed(&snapshot.decode(self)?.entries)?;
        let tree = self.tree(self.head_oid(head)?)?;
        if index != tree {
            return Err(WorkflowError::ChangedWorktree(wt.display_path().to_path_buf()).into());
        }
        let db = self.store.object_database().map_err(boxed)?;
        let mut checker = crate::store::odb::ReadSession::new(&db);
        let trust_mode = self
            .store
            .config()
            .boolean(b"core", b"filemode")
            .map_err(boxed)?
            .unwrap_or(!cfg!(windows));
        for entry in entries {
            if !entry.directory && entry.path != b".git" && !index.contains_key(&entry.path) {
                return Err(WorkflowError::ChangedPath(entry.path.clone()).into());
            }
        }
        for (path, leaf) in index {
            if !check_content(wt, &path, leaf, &mut checker, trust_mode)? {
                return Err(WorkflowError::ChangedPath(path).into());
            }
        }
        Ok(())
    }
}

fn admin_name(dir: &Anchor, leaf: &[u8]) -> Result<Vec<u8>, Error> {
    if leaf.starts_with(PRIVATE) || leaf.ends_with(b".lock") {
        return Err(Error::InvalidPath(leaf.to_vec()));
    }
    for n in 0..1000 {
        let next = if n == 0 {
            leaf.to_vec()
        } else {
            [leaf, n.to_string().as_bytes()].concat()
        };
        if dir.lstat(&next)?.is_none() {
            return Ok(next);
        }
    }
    Err(WorkflowError::Limit("worktree name collisions").into())
}

fn put(dir: &Anchor, name: &[u8], bytes: &[u8]) -> Result<(), Error> {
    // This directory is private until its complete contents are published.
    let mut file = dir.create_new(name, 0o666)?;
    file.write_all(bytes)?;
    crate::fsx::sync_file(&file, crate::fsx::FsyncComponent::Reference)
}

fn pointer_bytes(path: &Path) -> Result<Vec<u8>, Error> {
    let bytes = native_bytes(path.as_os_str())?;
    #[cfg(windows)]
    let bytes = {
        // Git for Windows writes drive or UNC paths with slash separators.
        let path = bytes.strip_prefix(b"\\\\?\\").unwrap_or(&bytes);
        let mut normalized = Vec::with_capacity(path.len());
        if let Some(unc) = path.strip_prefix(b"UNC\\") {
            normalized.extend_from_slice(b"//");
            normalized.extend_from_slice(unc);
        } else {
            normalized.extend_from_slice(path);
        }
        normalized
            .iter_mut()
            .filter(|byte| **byte == b'\\')
            .for_each(|byte| *byte = b'/');
        normalized
    };
    if bytes.len() > PATH_LIMIT
        || bytes.iter().any(|byte| b"\0\r\n".contains(byte))
        || bytes.last().is_some_and(u8::is_ascii_whitespace)
    {
        return Err(Error::UnsupportedCapability(
            "unrepresentable worktree pointer path",
        ));
    }
    Ok(bytes)
}

pub(super) fn native_name(bytes: &[u8]) -> Result<&Path, Error> {
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStrExt;
        Ok(Path::new(std::ffi::OsStr::from_bytes(bytes)))
    }
    #[cfg(not(unix))]
    {
        Ok(Path::new(std::str::from_utf8(bytes).map_err(boxed)?))
    }
}

fn normalize(path: &Path) -> Result<PathBuf, Error> {
    let mut output = PathBuf::new();
    for part in path.components() {
        match part {
            Component::CurDir => {}
            Component::ParentDir if !output.pop() => {
                return Err(WorkflowError::Malformed("worktree path").into());
            }
            Component::ParentDir => {}
            part => output.push(part),
        }
    }
    Ok(output)
}

fn pointer_path(base: &Path, bytes: &[u8]) -> Result<PathBuf, Error> {
    let path = native_name(bytes.trim_ascii_end())?;
    if path.as_os_str().is_empty()
        || (!path.is_absolute()
            && (path.has_root() || matches!(path.components().next(), Some(Component::Prefix(_)))))
    {
        return Err(WorkflowError::Malformed("worktree pointer").into());
    }
    normalize(&base.join(path))
}

fn destination(path: &Path) -> Result<(Anchor, Vec<u8>, PathBuf), Error> {
    if !path.is_absolute() {
        return Err(Error::UnsupportedCapability(
            "worktree destination must be absolute",
        ));
    }
    let path = normalize(path)?;
    let leaf = path
        .file_name()
        .ok_or(WorkflowError::Malformed("worktree name"))?;
    let parent = path
        .parent()
        .ok_or(WorkflowError::Malformed("worktree parent"))?;
    // Treat the existing user-selected parent as the policy root. All
    // subsequent traversal and modification is relative to its held handle.
    let parent = parent.canonicalize()?;
    let shown = parent.join(leaf);
    let anchor = Anchor::open(&parent, Root::Worktree)?;
    let leaf = native_bytes(leaf)?;
    validate_component(&leaf)?;
    Ok((anchor, leaf, shown))
}

fn confirm_root(anchor: &Anchor) -> Result<(), Error> {
    if Anchor::open(anchor.display_path(), Root::Worktree)?.id()? != anchor.id()? {
        return Err(WorkflowError::ChangedWorktree(anchor.display_path().to_path_buf()).into());
    }
    Ok(())
}

fn table_head(head: &Head) -> RefValue {
    match head {
        Head::Branch(name) => RefValue::Symbolic(name.clone()),
        Head::Detached(id) => RefValue::Direct(id.as_bytes().to_vec()),
    }
}

fn reftable_hash(hash: rgit_kernel::oid::HashKind) -> Hash {
    match hash {
        rgit_kernel::oid::HashKind::Sha1 => Hash::Sha1,
        rgit_kernel::oid::HashKind::Sha256 => Hash::Sha256,
    }
}

fn confirm_registry(common: &Anchor, registry: &Anchor) -> Result<(), Error> {
    if common.sub(WORKTREES)?.id()? != registry.id()? {
        return Err(WorkflowError::ChangedWorktree(registry.display_path().to_path_buf()).into());
    }
    Ok(())
}

fn confirm_destination(
    parent: &Anchor,
    leaf: &[u8],
    expected: Option<FileId>,
) -> Result<(), Error> {
    if parent.lstat(leaf)?.map(|meta| meta.id) != expected
        || (expected.is_some() && !parent.read_dir(leaf)?.is_empty())
    {
        return Err(WorkflowError::ChangedPath(leaf.to_vec()).into());
    }
    Ok(())
}

fn validate_link(wt: &Anchor, admin: &Anchor) -> Result<(), Error> {
    let contents =
        read(wt, b".git", PATH_LIMIT)?.ok_or(WorkflowError::Malformed("linked .git pointer"))?;
    let raw = contents
        .strip_prefix(b"gitdir: ")
        .ok_or(WorkflowError::Malformed("linked .git pointer"))?;
    let target = pointer_path(wt.display_path(), raw)?;
    let common = read(admin, b"commondir", PATH_LIMIT)?
        .ok_or(WorkflowError::Malformed("linked commondir"))?;
    if !same_path(&target, admin.display_path()) || common.trim_ascii_end() != b"../.." {
        return Err(WorkflowError::ChangedWorktree(wt.display_path().to_path_buf()).into());
    }
    Ok(())
}

fn same_path(a: &Path, b: &Path) -> bool {
    if a == b {
        return true;
    }
    #[cfg(windows)]
    {
        // Git writes forward slashes and omits the verbatim prefix.
        match (pointer_bytes(a), pointer_bytes(b)) {
            (Ok(a), Ok(b)) => a.eq_ignore_ascii_case(&b),
            _ => false,
        }
    }
    #[cfg(not(windows))]
    false
}

struct Stage<'a> {
    parent: &'a Anchor,
    dir: Anchor,
    name: &'a [u8],
    published: bool,
    admin: bool,
}

impl<'a> Stage<'a> {
    fn new(parent: &'a Anchor, name: &'a [u8], admin: bool) -> Result<Self, Error> {
        if !parent.mkdir(name)? {
            return Err(WorkflowError::ChangedPath(name.to_vec()).into());
        }
        Ok(Self {
            parent,
            dir: parent.sub(name)?,
            name,
            published: false,
            admin,
        })
    }

    fn confirm(&self) -> Result<(), Error> {
        if self
            .parent
            .lstat(self.name)?
            .is_none_or(|meta| meta.kind != Kind::Dir)
            || self.parent.sub(self.name)?.id()? != self.dir.id()?
        {
            return Err(WorkflowError::ChangedPath(self.name.to_vec()).into());
        }
        Ok(())
    }

    fn publish(&mut self, destination: &Anchor, target: &[u8]) -> Result<(), Error> {
        self.confirm()?;
        self.parent.rename_to(self.name, destination, target)?;
        self.published = true;
        if destination.sub(target)?.id()? != self.dir.id()? {
            return Err(WorkflowError::ChangedPath(target.to_vec()).into());
        }
        if !std::ptr::eq(self.parent, destination) {
            destination.sync_component(crate::fsx::FsyncComponent::Worktree)?;
        }
        self.parent
            .sync_component(crate::fsx::FsyncComponent::Worktree)
    }
}

impl Drop for Stage<'_> {
    fn drop(&mut self) {
        if !self.published
            && self.confirm().is_ok()
            && let Ok(entries) = list_for_removal(&self.dir, self.admin)
            && erase(&self.dir, &entries).is_ok()
            && self.confirm().is_ok()
        {
            let _ = self.parent.rmdir(self.name);
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
struct Removal {
    path: Vec<u8>,
    id: FileId,
    directory: bool,
}

// Claim abandoned guards for the entire destructive phase. Merely
// probing a guard would let another writer reuse the inode before erase.
fn claim_guards<'a>(
    admin: &'a Anchor,
    entries: &[Removal],
) -> Result<Vec<super::Advisory<'a>>, Error> {
    entries
        .iter()
        .filter(|entry| {
            entry
                .path
                .rsplit(|&b| b == b'/')
                .next()
                .is_some_and(|leaf| leaf.starts_with(b".guard-"))
        })
        .map(|entry| super::Advisory::claim_existing(admin, &entry.path, entry.id))
        .collect()
}

fn list_for_removal(root: &Anchor, admin: bool) -> Result<Vec<Removal>, Error> {
    list_for_removal_with_locks(root, admin, &[])
}

fn list_for_removal_with_locks(
    root: &Anchor,
    admin: bool,
    held: &[&[u8]],
) -> Result<Vec<Removal>, Error> {
    let mut out = Vec::new();
    let mut pending = vec![Vec::new()];
    while let Some(dir) = pending.pop() {
        for (leaf, kind) in root.read_dir(&dir)? {
            let path = super::branch::join(&dir, &leaf);
            if out.len() >= 1_000_000 {
                return Err(WorkflowError::Limit("worktree removal entries").into());
            }
            let nested = leaf.eq_ignore_ascii_case(b".git") && !dir.is_empty();
            if nested
                || (admin && leaf.ends_with(b".lock") && !held.contains(&path.as_slice()))
                || kind == Kind::Other
            {
                return Err(WorkflowError::ChangedPath(path).into());
            }
            let meta = root
                .lstat(&path)?
                .filter(|meta| meta.kind == kind)
                .ok_or_else(|| WorkflowError::ChangedPath(path.clone()))?;
            let directory = kind == Kind::Dir;
            if directory {
                pending.push(path.clone());
            }
            out.push(Removal {
                path,
                id: meta.id,
                directory,
            });
        }
    }
    out.sort_unstable_by(|a, b| a.path.cmp(&b.path));
    Ok(out)
}

fn erase(root: &Anchor, entries: &[Removal]) -> Result<(), Error> {
    for entry in entries.iter().rev() {
        let parent = super::branch::parents(&entry.path)
            .next_back()
            .map(|path| root.sub(path))
            .transpose()?;
        let parent = parent.as_ref().unwrap_or(root);
        let leaf = entry
            .path
            .rsplit(|&byte| byte == b'/')
            .next()
            .unwrap_or_default();
        if parent
            .lstat(leaf)?
            .is_none_or(|meta| meta.id != entry.id || (meta.kind == Kind::Dir) != entry.directory)
        {
            return Err(WorkflowError::ChangedPath(entry.path.clone()).into());
        }
        if entry.directory {
            parent.rmdir(leaf)?;
        } else {
            parent.unlink(leaf)?;
        }
        parent.sync_component(crate::fsx::FsyncComponent::Worktree)?;
    }
    Ok(())
}
