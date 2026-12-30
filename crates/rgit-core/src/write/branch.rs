//! G1 references, shared repository preflight, and branch operations.

use std::{
    collections::{BTreeMap, BTreeSet, VecDeque},
    io::{self, Read, Write},
    path::{Path, PathBuf},
    time::{SystemTime, UNIX_EPOCH},
};

use rgit_kernel::{
    dag::Dag,
    oid::{HashKind, ObjectKind, Oid},
    refname::validate_refname,
};

use crate::{
    Error,
    fsx::{Anchor, FsyncComponent, Kind, Root},
    reftable::{Change, LogChange, LogUpdate, Record, RefValue, Stack},
    store::{self, odb::ObjectDatabase},
};

use super::{
    LockFile, Signature, failpoint,
    refs::{create_ref_dirs, format_signature},
};

pub(super) const HEAD: &[u8] = b"HEAD";
pub(super) const HEADS: &[u8] = b"refs/heads/";
const PACKED: &[u8] = b"packed-refs";
pub(super) const PACKED_REFS: &[u8] = PACKED;
const REF_LIMIT: usize = 4096;
const PACKED_LIMIT: usize = 32 * 1024 * 1024;

#[derive(Debug)]
pub(super) enum WorkflowError {
    Conflict(Vec<u8>),
    MissingBranch(Vec<u8>),
    BranchExists(Vec<u8>),
    InUse(Vec<u8>),
    Unmerged(Vec<u8>),
    ChangedPath(Vec<u8>),
    ChangedWorktree(PathBuf),
    Malformed(&'static str),
    Limit(&'static str),
    Interrupted { stage: &'static str, source: Error },
}

impl std::fmt::Display for WorkflowError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let show = |bytes: &[u8]| String::from_utf8_lossy(bytes).into_owned();
        match self {
            Self::Conflict(name) => write!(f, "reference or lock changed: {}", show(name)),
            Self::MissingBranch(name) => write!(f, "branch does not exist: {}", show(name)),
            Self::BranchExists(name) => write!(
                f,
                "a branch named '{}' already exists",
                show(name.strip_prefix(HEADS).unwrap_or(name))
            ),
            Self::InUse(name) => write!(f, "branch is checked out: {}", show(name)),
            Self::Unmerged(name) => write!(f, "branch is not fully merged: {}", show(name)),
            Self::ChangedPath(path) => write!(
                f,
                "local changes or an obstruction at {}",
                path.escape_ascii()
            ),
            Self::ChangedWorktree(path) => {
                write!(f, "worktree changed or is locked: {}", path.display())
            }
            Self::Malformed(what) => write!(f, "malformed {what}"),
            Self::Limit(what) => write!(f, "{what} exceeds the local workflow limit"),
            Self::Interrupted { stage, source } => {
                write!(f, "{stage}; earlier effects may be visible: {source}")
            }
        }
    }
}

impl std::error::Error for WorkflowError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Interrupted { source, .. } => Some(source),
            _ => None,
        }
    }
}

impl From<WorkflowError> for Error {
    fn from(error: WorkflowError) -> Self {
        boxed(error)
    }
}

pub(super) fn boxed(error: impl std::error::Error + Send + Sync + 'static) -> Error {
    Error::Other(Box::new(error))
}

pub(super) fn missing(error: &Error) -> bool {
    matches!(error, Error::Io(error) if error.kind() == io::ErrorKind::NotFound)
}

pub(super) fn read(anchor: &Anchor, name: &[u8], limit: usize) -> Result<Option<Vec<u8>>, Error> {
    let (file, meta) = match anchor.open_read(name) {
        Ok(opened) => opened,
        Err(error) if missing(&error) => return Ok(None),
        Err(error) => return Err(error),
    };
    if meta.len > limit as u64 {
        return Err(WorkflowError::Limit("repository metadata").into());
    }
    let mut bytes = Vec::new();
    file.take(limit as u64 + 1).read_to_end(&mut bytes)?;
    if bytes.len() > limit {
        return Err(WorkflowError::Limit("repository metadata").into());
    }
    Ok(Some(bytes))
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum Head {
    Branch(Vec<u8>),
    Detached(Oid),
}

impl Head {
    pub(super) fn read(git: &Anchor, hash: HashKind) -> Result<Self, Error> {
        let raw = read(git, HEAD, REF_LIMIT)?.ok_or(WorkflowError::Malformed("HEAD"))?;
        let value = raw.trim_ascii_end();
        if let Some(branch) = value.strip_prefix(b"ref: ") {
            validate_branch_ref(branch)?;
            Ok(Self::Branch(branch.to_vec()))
        } else {
            Ok(Self::Detached(parse_oid(hash, value)?))
        }
    }

    pub(super) fn encode(&self) -> Result<Vec<u8>, Error> {
        match self {
            Self::Branch(name) => Ok([b"ref: ", name.as_slice(), b"\n"].concat()),
            Self::Detached(id) => direct(*id),
        }
    }
}

#[derive(Debug)]
pub struct LocalBranch {
    pub name: Vec<u8>,
    pub current: bool,
}

pub struct LocalRepository {
    pub(super) store: store::Repository,
    pub(super) common: Anchor,
    pub(super) git: Anchor,
    pub(super) wt: Option<Anchor>,
}

impl LocalRepository {
    pub fn discover(path: &Path) -> Result<Self, Error> {
        let store = store::Repository::discover(path).map_err(boxed)?;
        Self::from_store(store)
    }

    pub(super) fn from_store(store: store::Repository) -> Result<Self, Error> {
        let common = Anchor::open(store.common_dir(), Root::CommonDir)?;
        let git = Anchor::open(store.git_dir(), Root::GitDir)?;
        let wt = store
            .work_dir()
            .map(|path| Anchor::open(path, Root::Worktree))
            .transpose()?;
        Ok(Self {
            store,
            common,
            git,
            wt,
        })
    }

    pub fn hash(&self) -> HashKind {
        self.store.format().hash
    }

    pub(super) fn workdir(&self) -> Result<&Anchor, Error> {
        self.wt
            .as_ref()
            .ok_or(Error::UnsupportedCapability("a working tree is required"))
    }

    pub(super) fn head(&self) -> Result<Head, Error> {
        if let Some(stack) = self.store.transport_reftable().map_err(boxed)? {
            return match stack.reference(HEAD).map_err(boxed)? {
                Some(RefValue::Symbolic(name)) => {
                    validate_branch_ref(&name)?;
                    Ok(Head::Branch(name))
                }
                Some(RefValue::Direct(id)) => {
                    Ok(Head::Detached(Oid::from_bytes(self.hash(), &id)?))
                }
                _ => Err(WorkflowError::Malformed("reftable HEAD").into()),
            };
        }
        Head::read(&self.git, self.hash())
    }

    pub(super) fn log_identity(&self) -> Result<Signature, Error> {
        let identity = |env, key, default: &[u8]| {
            let value = crate::environment::var_os(env)
                .map(|bytes| native_bytes(&bytes))
                .transpose()?
                .or_else(|| {
                    self.store
                        .config()
                        .get(b"user", None, key)
                        .and_then(|e| e.value.clone())
                })
                .unwrap_or_else(|| default.to_vec());
            if value.is_empty() || value.iter().any(|byte| b"\0\n\r<>".contains(byte)) {
                return Err(Error::UnsupportedCapability("invalid reflog identity"));
            }
            Ok(value)
        };
        let seconds = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_err(boxed)?
            .as_secs();
        Ok(Signature {
            name: identity("GIT_COMMITTER_NAME", b"name", b"rgit")?,
            email: identity("GIT_COMMITTER_EMAIL", b"email", b"rgit@localhost")?,
            seconds: i64::try_from(seconds).map_err(boxed)?,
            offset_minutes: 0,
        })
    }

    pub(super) fn preflight(&self) -> Result<(), Error> {
        self.preflight_history()?;
        if self.git.lstat(b"BISECT_START")?.is_some() {
            return Err(Error::UnsupportedCapability(
                "in-progress repository operation",
            ));
        }
        Ok(())
    }

    pub(super) fn preflight_history(&self) -> Result<(), Error> {
        let residue = super::merge::check_integration_journal(&self.store)?;
        for name in [
            b"MERGE_HEAD".as_slice(),
            b"CHERRY_PICK_HEAD",
            b"REVERT_HEAD",
            b"rebase-apply",
            b"rebase-merge",
            b"sequencer",
        ] {
            if residue != Some(name) && self.git.lstat(name)?.is_some() {
                return Err(Error::UnsupportedCapability(
                    "in-progress repository operation",
                ));
            }
        }
        if let Some(stack) = self.store.transport_reftable().map_err(boxed)? {
            for name in [
                b"MERGE_HEAD".as_slice(),
                b"CHERRY_PICK_HEAD",
                b"REVERT_HEAD",
            ] {
                if stack.reference(name).map_err(boxed)?.is_some() {
                    return Err(Error::UnsupportedCapability(
                        "in-progress repository operation",
                    ));
                }
            }
        }
        Ok(())
    }

    pub(super) fn worktrees_lock(&self) -> Result<crate::write::Advisory<'_>, Error> {
        lock_worktrees(&self.common)
    }

    pub(super) fn resolve_commit(&self, revision: &[u8]) -> Result<Oid, Error> {
        let db = self.store.object_database().map_err(boxed)?;
        self.resolve_commit_with(&mut store::odb::ReadSession::new(&db), revision)
    }

    pub(super) fn resolve_commit_with(
        &self,
        reader: &mut store::odb::ReadSession<&ObjectDatabase>,
        revision: &[u8],
    ) -> Result<Oid, Error> {
        let split = revision
            .iter()
            .position(|&byte| matches!(byte, b'~' | b'^'))
            .unwrap_or(revision.len());
        let base = &revision[..split];
        if revision.get(split..split + 2) == Some(b"^{") {
            let oid = self.store.resolve_with(revision, reader).map_err(boxed)?;
            return Ok(reader.peel(oid, Some(ObjectKind::Commit)).map_err(boxed)?.0);
        }
        let mut id = self.store.resolve_with(base, reader).map_err(boxed)?;
        id = reader.peel(id, Some(ObjectKind::Commit)).map_err(boxed)?.0;
        let mut rest = &revision[split..];
        let mut walked = 0u32;
        while let Some((&op, tail)) = rest.split_first() {
            let end = tail.iter().take_while(|byte| byte.is_ascii_digit()).count();
            let depth = if end == 0 {
                1
            } else {
                std::str::from_utf8(&tail[..end])
                    .map_err(boxed)?
                    .parse::<u32>()
                    .map_err(boxed)?
            };
            rest = &tail[end..];
            match op {
                b'~' if depth as usize <= crate::GraphLimits::default().max_commits => {
                    for _ in 0..depth {
                        walked += 1;
                        if walked as usize > crate::GraphLimits::default().max_commits {
                            return Err(WorkflowError::Limit("revision walk").into());
                        }
                        id = commit_parent(reader, id, 0)?;
                    }
                }
                b'^' if depth == 0 => {}
                b'^' => id = commit_parent(reader, id, (depth - 1) as usize)?,
                _ => return Err(Error::UnsupportedCapability("revision suffix")),
            }
        }
        Ok(id)
    }

    pub(super) fn direct_ref(&self, name: &[u8]) -> Result<Option<Oid>, Error> {
        if let Some(stack) = self.store.transport_reftable().map_err(boxed)? {
            return match stack.reference(name).map_err(boxed)? {
                Some(RefValue::Direct(id)) => Ok(Some(Oid::from_bytes(self.hash(), &id)?)),
                None => Ok(None),
                _ => Err(WorkflowError::Malformed("reftable branch").into()),
            };
        }
        // A packed branch may have an empty directory at its loose
        // path, including during a nested rename retry.
        if self
            .common
            .lstat(name)?
            .is_some_and(|meta| meta.kind == Kind::Dir)
        {
            return Ok(self.packed()?.value(name));
        }
        if let Some(bytes) = read(&self.common, name, REF_LIMIT)? {
            return Ok(Some(parse_oid(self.hash(), bytes.trim_ascii_end())?));
        }
        Ok(self.packed()?.value(name))
    }

    pub(super) fn head_oid(&self, head: &Head) -> Result<Option<Oid>, Error> {
        match head {
            Head::Branch(name) => self.direct_ref(name),
            Head::Detached(id) => Ok(Some(*id)),
        }
    }

    pub(super) fn check_head(&self, head: &Head, id: Option<Oid>) -> Result<(), Error> {
        if self.head()? != *head || self.head_oid(head)? != id {
            return Err(WorkflowError::Conflict(HEAD.to_vec()).into());
        }
        Ok(())
    }

    pub(super) fn packed(&self) -> Result<Packed, Error> {
        Packed::parse(
            read(&self.common, PACKED, PACKED_LIMIT)?.unwrap_or_default(),
            self.hash(),
        )
    }

    pub fn branches(&self) -> Result<Vec<LocalBranch>, Error> {
        let head = self.head()?;
        Ok(self
            .branch_refs()?
            .into_iter()
            .map(|name| LocalBranch {
                current: head == Head::Branch(name.clone()),
                name: name[HEADS.len()..].to_vec(),
            })
            .collect())
    }

    fn branch_refs(&self) -> Result<BTreeSet<Vec<u8>>, Error> {
        let mut refs: BTreeSet<_> = self
            .packed()?
            .refs
            .into_keys()
            .filter(|name| name.starts_with(HEADS))
            .collect();
        let mut directories = vec![b"refs/heads".to_vec()];
        let mut visited = 0;
        while let Some(dir) = directories.pop() {
            if self.common.lstat(&dir)?.is_none() {
                continue;
            }
            for (name, kind) in self.common.read_dir(&dir)? {
                visited += 1;
                if visited > 100_000 {
                    return Err(WorkflowError::Limit("branch namespace").into());
                }
                if name.ends_with(b".lock") {
                    continue;
                }
                let path = join(&dir, &name);
                validate_branch_ref(&path)?;
                match kind {
                    Kind::Dir => directories.push(path),
                    Kind::File { .. } => {
                        let bytes = read(&self.common, &path, REF_LIMIT)?
                            .ok_or_else(|| WorkflowError::Conflict(path.clone()))?;
                        if let Some(target) = bytes.strip_prefix(b"ref:") {
                            validate_refname(target.trim_ascii())?;
                        } else {
                            parse_oid(self.hash(), bytes.trim_ascii_end())?;
                        }
                        refs.insert(path);
                    }
                    _ => return Err(Error::UnsupportedCapability("non-regular branch reference")),
                }
            }
        }
        Ok(refs)
    }

    pub(super) fn preflight_new_branch(&self, name: &[u8]) -> Result<(), Error> {
        validate_branch_ref(name)?;
        for existing in &self.branch_refs()? {
            if existing == name {
                return Err(WorkflowError::BranchExists(name.to_vec()).into());
            }
            if existing.eq_ignore_ascii_case(name) && self.store.settings().ignore_case
                || is_parent(existing, name)
                || is_parent(name, existing)
            {
                return Err(WorkflowError::Conflict(name.to_vec()).into());
            }
        }
        preflight_path(&self.common, name)
    }

    pub(super) fn lock_branch(
        &self,
        name: &[u8],
        expected: Option<Oid>,
    ) -> Result<LockFile<'_>, Error> {
        let lock = self.store.lock_ref(&self.common, name)?;
        self.check_branch(name, expected)?;
        Ok(lock)
    }

    pub(super) fn check_branch(&self, name: &[u8], expected: Option<Oid>) -> Result<(), Error> {
        if self.direct_ref(name)? != expected {
            return Err(WorkflowError::Conflict(name.to_vec()).into());
        }
        Ok(())
    }

    pub(super) fn prepare_branch(&self, name: &[u8]) -> Result<(), Error> {
        self.preflight_new_branch(name)?;
        preflight_path(&self.common, &join(b"logs", name))?;
        create_ref_dirs(&self.common, name)?;
        create_ref_dirs(&self.common, &join(b"logs", name))?;
        Ok(())
    }

    pub fn create_branch(&self, name: &[u8], revision: &[u8]) -> Result<(), Error> {
        self.write_branch(name, revision, false)
    }
    pub fn force_branch(&self, name: &[u8], revision: &[u8]) -> Result<(), Error> {
        self.write_branch(name, revision, true)
    }
    fn write_branch(&self, name: &[u8], revision: &[u8], force: bool) -> Result<(), Error> {
        let _fsync = self.store.enter_fsync_policy()?;
        self.preflight()?;
        let name = branch_name(name)?;
        let id = self.resolve_commit(revision)?;
        self.sync_object(id)?;
        let guard = self.worktrees_lock()?;
        let prior = if force {
            self.require_unused(&name, false)?;
            self.direct_ref(&name)?
        } else {
            None
        };
        let message = if prior.is_some() {
            [b"branch: Reset to ".as_slice(), revision].concat()
        } else {
            b"branch: created".to_vec()
        };
        if let Some(stack) = self.store.transport_reftable()? {
            let db = self.store.object_database()?;
            read_commit(&db, id)?;
            let head = stack.reference(HEAD).map_err(boxed)?;
            if head == Some(RefValue::Symbolic(name.clone())) {
                return Err(WorkflowError::InUse(name).into());
            }
            guard.confirm_ownership()?;
            failpoint("branch.before-publish")?;
            stack
                .update(
                    &[
                        Change {
                            name: name.clone(),
                            expected: prior.map(|oid| RefValue::Direct(oid.as_bytes().to_vec())),
                            value: RefValue::Direct(id.as_bytes().to_vec()),
                        },
                        Change {
                            name: HEAD.to_vec(),
                            expected: head.clone(),
                            value: head.unwrap_or(RefValue::Deletion),
                        },
                    ],
                    &[table_log(name, prior, Some(id), self.table_log(&message)?)],
                )
                .map_err(boxed)?;
            return Ok(());
        }
        let signature = self.log_identity()?;
        if prior.is_none() {
            self.prepare_branch(&name)?;
        } else {
            create_ref_dirs(&self.common, &name)?;
            create_ref_dirs(&self.common, &join(b"logs", &name))?;
        }
        let mut lock = self.lock_branch(&name, prior)?;
        lock.write_all(&direct(id)?)?;
        lock.sync_content()?;
        let head_guard = self.store.lock_ref(&self.git, HEAD)?;
        let packed_guard = self.store.lock_ref(&self.common, PACKED)?;
        self.check_branch(&name, prior)?;
        if force {
            self.require_unused(&name, false)?;
        }
        failpoint("branch.before-publish")?;
        guard.confirm_ownership()?;
        head_guard.confirm_ownership()?;
        packed_guard.confirm_ownership()?;
        lock.confirm_ownership()?;
        self.append_log(&self.common, &name, prior, id, &signature, &message)?;
        publish_logged(lock)
    }

    pub(super) fn merged_upstream(&self, short: &[u8], id: Oid) -> Result<bool, Error> {
        let Some((_, full)) = crate::status::upstream(self.store.config(), short) else {
            return Ok(false);
        };
        if full == branch_name(short)? {
            return Ok(false);
        }
        let Some(tip) = self.store.exact_ref_id(&full)? else {
            return Ok(false);
        };
        self.check_full_history()?;
        is_ancestor(&self.store.object_database()?, id, tip)
    }
    pub fn delete_branch(&self, short: &[u8], force: bool) -> Result<Oid, Error> {
        let _fsync = self.store.enter_fsync_policy()?;
        self.preflight()?;
        let name = branch_name(short)?;
        let id = self
            .direct_ref(&name)?
            .ok_or_else(|| WorkflowError::MissingBranch(name.clone()))?;
        let head = self.head()?;
        let head_id = self.head_oid(&head)?;
        if !force {
            self.check_full_history()?;
            let db = self.store.object_database().map_err(boxed)?;
            let merged = match head_id {
                Some(tip) => is_ancestor(&db, id, tip)?,
                None => false,
            };
            if !merged && !self.merged_upstream(short, id)? {
                return Err(WorkflowError::Unmerged(name).into());
            }
        }
        let guard = self.worktrees_lock()?;
        self.require_unused(&name, false)?;
        let log_name = join(b"logs", &name);
        preflight_path(&self.common, &log_name)?;
        let head_guard = self.store.lock_ref(&self.git, HEAD)?;
        self.check_head(&head, head_id)?;
        let log_guard = optional_lock(&self.store, &self.common, &log_name)?;
        let lock = optional_lock(&self.store, &self.common, &name)?;
        let packed_lock = self.store.lock_ref(&self.common, PACKED)?;
        self.check_branch(&name, Some(id))?;
        let packed = self.packed()?;
        failpoint("branch.before-delete")?;
        guard.confirm_ownership()?;
        head_guard.confirm_ownership()?;
        confirm(&lock)?;
        confirm(&log_guard)?;
        packed_lock.confirm_ownership()?;
        self.remove_branch(&name, packed, packed_lock, log_guard.is_some())?;
        Ok(id)
    }

    pub fn rename_branch(&self, old: Option<&[u8]>, new: &[u8]) -> Result<(), Error> {
        let _fsync = self.store.enter_fsync_policy()?;
        self.rename_files_branch(old, new, false)
    }

    /// Plumbing moves the reference and its history only. Leave even a
    /// symbolic HEAD pointing at the original name and preserve branch config.
    pub fn rename_reference(&self, old: &[u8], new: &[u8], message: &[u8]) -> Result<(), Error> {
        let _fsync = self.store.enter_fsync_policy()?;
        self.preflight()?;
        let (Some(old), Some(new)) = (old.strip_prefix(HEADS), new.strip_prefix(HEADS)) else {
            return Err(Error::UnsupportedCapability(
                "refs rename outside refs/heads",
            ));
        };
        if old == new {
            return Err(WorkflowError::BranchExists(new.to_vec()).into());
        }
        let message = super::refs::normalize_reflog_message(message);
        if let Some(stack) = self.store.transport_reftable()? {
            let _guard = self.worktrees_lock()?;
            let db = self.store.object_database()?;
            ReftableBranches::new(&stack, &db).transfer(
                old,
                new,
                self.hash(),
                self.table_log(&message)?,
                Transfer::RenameRef,
                false,
            )
        } else {
            self.rename_files(Some(old), new, false, Some(&message))
        }
    }

    /// Rename a files-backend branch, replacing an existing `new` when
    /// `force` is set. Returns the full old and new names.
    pub(super) fn rename_files_branch(
        &self,
        old: Option<&[u8]>,
        new: &[u8],
        force: bool,
    ) -> Result<(), Error> {
        self.rename_files(old, new, force, None)
    }

    fn rename_files(
        &self,
        old: Option<&[u8]>,
        new: &[u8],
        force: bool,
        ref_message: Option<&[u8]>,
    ) -> Result<(), Error> {
        self.preflight()?;
        let head = self.head()?;
        let head_id = self.head_oid(&head)?;
        let old = match (old, &head) {
            (Some(old), _) => branch_name(old)?,
            (None, Head::Branch(name)) => name.clone(),
            (None, Head::Detached(_)) => {
                return Err(Error::UnsupportedCapability(
                    "branch rename from detached HEAD",
                ));
            }
        };
        let new = branch_name(new)?;
        let current = ref_message.is_none() && head == Head::Branch(old.clone());
        let id = self
            .direct_ref(&old)?
            .ok_or_else(|| WorkflowError::MissingBranch(old.clone()))?;
        if old == new {
            return Ok(());
        }
        if is_parent(&old, &new) || is_parent(&new, &old) {
            return self.rename_nested(&old, &new, id, current, ref_message);
        }
        // A file where `new` needs a directory is a name conflict, reported
        // by the new-branch preflight below rather than as an I/O failure.
        let replaced = match self.direct_ref(&new) {
            Err(Error::Io(error)) if error.kind() == io::ErrorKind::NotADirectory => None,
            result => result?,
        };
        if replaced.is_some() && !force {
            return Err(WorkflowError::BranchExists(new).into());
        }
        self.sync_object(id)?;
        let signature = self.log_identity()?;
        let message =
            ref_message.map_or_else(|| transfer_message(b"renamed", &old, &new), <[u8]>::to_vec);
        preflight_path(&self.common, &join(b"logs", &old))?;
        if current {
            preflight_path(&self.git, b"logs/HEAD")?;
        }
        let guard = self.worktrees_lock()?;
        if ref_message.is_none() {
            self.require_unused(&old, current)?;
        }
        if replaced.is_some() {
            self.require_unused(&new, false)?;
            preflight_path(&self.common, &join(b"logs", &new))?;
            create_ref_dirs(&self.common, &join(b"logs", &new))?;
        } else {
            self.prepare_branch(&new)?;
        }
        let mut head_lock = self.store.lock_ref(&self.git, HEAD)?;
        self.check_head(&head, head_id)?;
        let old_log = join(b"logs", &old);
        let old_log_guard = optional_lock(&self.store, &self.common, &old_log)?;
        let old_lock = optional_lock(&self.store, &self.common, &old)?;
        let mut new_lock = self.lock_branch(&new, replaced)?;
        let packed_lock = self.store.lock_ref(&self.common, PACKED)?;
        self.check_branch(&old, Some(id))?;
        self.check_branch(&new, replaced)?;
        let packed = self.packed()?;
        let mut new_log = LockFile::acquire_at(
            &self.common,
            &join(b"logs", &new),
            FsyncComponent::Reference,
        )?;
        if let Some(history) = read(&self.common, &old_log, PACKED_LIMIT)? {
            new_log.write_all(&history)?;
        }
        new_log.write_all(&log_line(self.hash(), Some(id), id, &signature, &message)?)?;
        new_log.sync_content()?;
        new_lock.write_all(&direct(id)?)?;
        new_lock.sync_content()?;
        if current {
            head_lock.write_all(&Head::Branch(new.clone()).encode()?)?;
            head_lock.sync_content()?;
            create_ref_dirs(&self.git, b"logs/HEAD")?;
        }
        failpoint("branch.before-publish")?;
        guard.confirm_ownership()?;
        head_lock.confirm_ownership()?;
        packed_lock.confirm_ownership()?;
        confirm(&old_lock)?;
        confirm(&old_log_guard)?;
        new_lock.confirm_ownership()?;
        new_log.publish_synced()?;
        publish_logged(new_lock)?;
        failpoint("branch.after-new-ref")?;
        if current {
            self.append_log(&self.git, HEAD, Some(id), id, &signature, &message)?;
            publish_logged(head_lock)?;
        }
        self.remove_branch(&old, packed, packed_lock, old_log_guard.is_some())
            .map_err(|source| {
                WorkflowError::Interrupted {
                    stage: "new branch name published",
                    source,
                }
                .into()
            })
    }

    // Keep the old value visible through packed-refs while the loose
    // namespace changes shape. The second packed image switches both names.
    fn rename_nested(
        &self,
        old: &[u8],
        new: &[u8],
        id: Oid,
        current: bool,
        custom: Option<&[u8]>,
    ) -> Result<(), Error> {
        let root = &self.common;
        let guard = self.worktrees_lock()?;
        if custom.is_none() {
            self.require_unused(old, current)?;
            self.require_unused(new, false)?;
        }
        let mut head = self.store.lock_ref(&self.git, HEAD)?;
        if current && self.head()? != Head::Branch(old.to_vec()) {
            return Err(WorkflowError::Conflict(HEAD.to_vec()).into());
        }
        let mut packed = self.store.lock_ref(root, PACKED)?;
        if self
            .branch_refs()?
            .iter()
            .any(|r| r != old && (r == new || is_parent(r, new) || is_parent(new, r)))
        {
            return Err(WorkflowError::BranchExists(new.to_vec()).into());
        }
        let old_log = join(b"logs", old);
        let new_log = join(b"logs", new);
        let old_guard = optional_lock(&self.store, root, old)?;
        let log_guard = optional_lock(&self.store, root, &old_log)?;
        self.check_branch(old, Some(id))?;
        let loose = root.lstat(old)?.filter(|meta| meta.kind != Kind::Dir);
        let mut ids = self.packed()?.into_ids();
        ids.insert(old.to_vec(), id);
        let before = super::refs::encode_atomic_packed(&ids).map_err(boxed)?;
        ids.remove(old);
        ids.insert(new.to_vec(), id);
        let after = super::refs::encode_atomic_packed(&ids).map_err(boxed)?;
        let signature = self.log_identity()?;
        let message = custom.map_or_else(|| transfer_message(b"renamed", old, new), <[u8]>::to_vec);
        let line = log_line(self.hash(), Some(id), id, &signature, &message)?;
        let history = if root
            .lstat(&old_log)?
            .is_some_and(|meta| meta.kind == Kind::Dir)
        {
            None
        } else {
            read_log_history(root, &old_log)?
        };
        if current {
            preflight_path(&self.git, b"logs/HEAD")?;
            head.write_all(&Head::Branch(new.to_vec()).encode()?)?;
            head.sync_content()?;
        }
        self.sync_object(id)?;
        failpoint("branch.before-publish")?;
        guard.confirm_ownership()?;
        head.confirm_ownership()?;
        confirm(&old_guard)?;
        confirm(&log_guard)?;
        if loose.is_some() {
            packed.write_all(&before)?;
            packed.sync_content()?;
            packed.publish_synced()?;
            packed = self.store.lock_ref(root, PACKED)?;
            if read(root, PACKED, PACKED_LIMIT)?.as_ref() != Some(&before)
                || root.lstat(old)? != loose
            {
                return Err(WorkflowError::Conflict(old.to_vec()).into());
            }
            confirm(&old_guard)?;
            self.check_branch(old, Some(id))?;
            remove_file(root, old)?;
            sync_parent(root, old, FsyncComponent::Reference)?;
        }
        failpoint("branch.nested-packed")?;
        // Unlink only empty directories on the old path. Never prune a
        // sibling or another writer's lock to make room for the new leaf.
        let source = if is_parent(old, new) {
            old_guard
        } else {
            drop(old_guard);
            None
        };
        prune_nested(root, old, new)?;
        create_ref_dirs(root, new)?;
        let dest = self.store.lock_ref(root, new)?;
        if root.lstat(new)?.is_some() {
            return Err(WorkflowError::Conflict(new.to_vec()).into());
        }
        packed.write_all(&after)?;
        packed.sync_content()?;
        // Keep a durable copy of the displaced history until the new log
        // exists. An interrupted retry can recover it for this exact move.
        const SAVE: &[u8] = b"rgit-nested-reflog";
        let mut save = LockFile::acquire_at(root, SAVE, FsyncComponent::Reference)?;
        let key = [old, b"\0", new, b"\0", &direct(id)?].concat();
        let saved = read(root, SAVE, PACKED_LIMIT)?;
        let expected = if let Some(bytes) = &saved {
            let data = bytes
                .strip_prefix(key.as_slice())
                .ok_or_else(|| WorkflowError::Conflict(SAVE.to_vec()))?;
            if history.as_deref().is_some_and(|h| !data.starts_with(h)) {
                return Err(WorkflowError::Conflict(old_log).into());
            }
            data.to_vec()
        } else {
            let data = [history.as_deref().unwrap_or_default(), line.as_slice()].concat();
            if key.len() + data.len() > PACKED_LIMIT {
                return Err(WorkflowError::Limit("saved reflog").into());
            }
            save.write_all(&key)?;
            save.write_all(&data)?;
            save.commit_new()?;
            save = LockFile::acquire_at(root, SAVE, FsyncComponent::Reference)?;
            data
        };
        if history.is_some() {
            confirm(&log_guard)?;
            if read_log_history(root, &old_log)? != history {
                return Err(WorkflowError::Conflict(old_log).into());
            }
            remove_file(root, &old_log)?;
            sync_parent(root, &old_log, FsyncComponent::Reference)?;
        }
        drop(log_guard);
        prune_nested(root, &old_log, &new_log)?;
        create_ref_dirs(root, &new_log)?;
        let mut log = LockFile::acquire_at(root, &new_log, FsyncComponent::Reference)?;

        if let Some(existing) = read_log_history(root, &new_log)?
            && (saved.is_none() || existing != expected)
        {
            return Err(WorkflowError::Conflict(new_log).into());
        }
        log.write_all(&expected)?;
        log.sync_content()?;
        guard.confirm_ownership()?;
        confirm(&source)?;
        dest.confirm_ownership()?;
        head.confirm_ownership()?;
        packed.confirm_ownership()?;
        log.publish_synced()?;
        failpoint("branch.nested-logged")?;
        publish_logged(packed)?;
        save.confirm_ownership()?;
        if read(root, SAVE, PACKED_LIMIT)?.as_deref()
            == Some([key.as_slice(), &expected].concat().as_slice())
        {
            remove_file(root, SAVE)?;
            root.sync_component(FsyncComponent::Reference)?;
        }
        failpoint("branch.after-new-ref")?;
        if current {
            self.append_log(&self.git, HEAD, Some(id), id, &signature, &message)?;
            publish_logged(head)?;
        }
        Ok(())
    }

    pub(super) fn remove_branch(
        &self,
        name: &[u8],
        packed: Packed,
        mut lock: LockFile<'_>,
        log_parent: bool,
    ) -> Result<(), Error> {
        if let Some(bytes) = packed.without(name) {
            lock.write_all(&bytes)?;
            lock.commit()?;
        }
        if self.common.lstat(name)?.is_some() {
            remove_file(&self.common, name)?;
            sync_parent(&self.common, name, FsyncComponent::Reference)?;
        }
        let log = join(b"logs", name);
        if log_parent && self.common.lstat(&log)?.is_some() {
            remove_file(&self.common, &log)?;
            sync_parent(&self.common, &log, FsyncComponent::Reference)?;
        }
        Ok(())
    }

    pub(super) fn append_log(
        &self,
        anchor: &Anchor,
        name: &[u8],
        old: Option<Oid>,
        new: Oid,
        signature: &Signature,
        message: &[u8],
    ) -> Result<(), Error> {
        let path = join(b"logs", name);
        let (mut file, created) = anchor.open_append(&path, 0o666)?;
        file.write_all(&log_line(self.hash(), old, new, signature, message)?)?;
        crate::fsx::write_through(&file, FsyncComponent::Reference)?;
        if created {
            sync_parent(anchor, &path, FsyncComponent::Reference)?;
        }
        Ok(())
    }

    pub(super) fn sync_object(&self, id: Oid) -> Result<(), Error> {
        if !crate::fsx::current_fsync_policy().should_sync(FsyncComponent::LooseObject) {
            return Ok(());
        }
        let objects = self.common.sub(b"objects")?;
        let mut path = id.to_hex()?;
        path.insert(2, b'/');
        match objects.open_read(&path) {
            Ok((file, _)) => {
                // Windows needs write access to flush; packed/external writers
                // retain their own durability guarantees there.
                if cfg!(unix) {
                    crate::fsx::write_through(&file, FsyncComponent::LooseObject)?;
                    sync_parent(&objects, &path, FsyncComponent::LooseObject)?;
                }
            }
            Err(error) if missing(&error) => {}
            Err(error) => return Err(error),
        }
        Ok(())
    }

    pub(super) fn check_full_history(&self) -> Result<(), Error> {
        self.check_history(false).map(drop)
    }

    pub(super) fn check_history(
        &self,
        allow_shallow: bool,
    ) -> Result<std::collections::HashSet<crate::ObjectId>, Error> {
        if self
            .common
            .lstat(b"info/grafts")?
            .is_some_and(|meta| meta.len > 0)
        {
            return Err(Error::UnsupportedHistory("commit grafts"));
        }
        // Validate the cut even when identical tips bypass ancestry checks.
        let shallow = crate::graph::read_shallow_boundaries(
            &self.common,
            self.hash(),
            crate::GraphLimits::default(),
        )?;
        if !allow_shallow && !shallow.is_empty() {
            return Err(Error::UnsupportedHistory("shallow history"));
        }
        if !crate::replace::for_reads(&self.store)?.is_empty() {
            return Err(Error::UnsupportedHistory("replacement refs"));
        }
        Ok(shallow)
    }
}

pub(super) fn lock_worktrees(common: &Anchor) -> Result<crate::write::Advisory<'_>, Error> {
    crate::write::Advisory::acquire(common, b"worktrees.rgit")
}

pub(crate) fn native_bytes(value: &std::ffi::OsStr) -> Result<Vec<u8>, Error> {
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStrExt;
        Ok(value.as_bytes().to_vec())
    }
    #[cfg(not(unix))]
    {
        Ok(value
            .to_str()
            .ok_or(Error::UnsupportedCapability("non-UTF-8 path"))?
            .as_bytes()
            .to_vec())
    }
}

pub(super) fn branch_name(short: &[u8]) -> Result<Vec<u8>, Error> {
    let name = [HEADS, short].concat();
    if short == b"HEAD" || short.starts_with(b"-") {
        return Err(Error::InvalidRefName(name));
    }
    validate_branch_ref(&name)?;
    Ok(name)
}

fn validate_branch_ref(name: &[u8]) -> Result<(), Error> {
    if name
        .strip_prefix(HEADS)
        .is_none_or(|short| short.is_empty())
        || validate_refname(name).is_err()
        || rgit_kernel::path::validate_path(name).is_err()
    {
        return Err(Error::InvalidRefName(name.to_vec()));
    }
    Ok(())
}

pub(super) fn preflight_path(root: &Anchor, path: &[u8]) -> Result<(), Error> {
    for parent in parents(path) {
        match root.lstat(parent)? {
            None => return Ok(()),
            Some(meta) if meta.kind == Kind::Dir => {}
            Some(_) => return Err(WorkflowError::ChangedPath(parent.to_vec()).into()),
        }
    }
    if root
        .lstat(path)?
        .is_some_and(|meta| !matches!(meta.kind, Kind::File { .. }))
    {
        return Err(WorkflowError::ChangedPath(path.to_vec()).into());
    }
    Ok(())
}

pub(super) fn parents(path: &[u8]) -> impl DoubleEndedIterator<Item = &[u8]> {
    path.iter()
        .enumerate()
        .filter(|(_, byte)| **byte == b'/')
        .map(|(i, _)| &path[..i])
}

pub(super) fn is_parent(parent: &[u8], child: &[u8]) -> bool {
    child
        .strip_prefix(parent)
        .is_some_and(|tail| tail.starts_with(b"/"))
}

pub(super) fn join(dir: &[u8], leaf: &[u8]) -> Vec<u8> {
    if dir.is_empty() {
        leaf.to_vec()
    } else {
        [dir, b"/", leaf].concat()
    }
}

pub(super) fn sync_parent(
    root: &Anchor,
    path: &[u8],
    component: FsyncComponent,
) -> Result<(), Error> {
    if !crate::fsx::current_fsync_policy().should_sync(component) {
        return Ok(());
    }
    match parents(path).next_back() {
        Some(parent) => root.sub(parent)?.sync_component(component),
        None => root.sync_component(component),
    }
}

pub(super) fn optional_lock<'a>(
    store: &store::Repository,
    root: &'a Anchor,
    path: &[u8],
) -> Result<Option<LockFile<'a>>, Error> {
    match store.lock_ref(root, path) {
        Ok(lock) => Ok(Some(lock)),
        Err(error) if missing(&error) => Ok(None),
        Err(error) => Err(error),
    }
}

pub(super) fn confirm(lock: &Option<LockFile<'_>>) -> Result<(), Error> {
    if let Some(lock) = lock {
        lock.confirm_ownership()?;
    }
    Ok(())
}

fn prune_nested(root: &Anchor, old: &[u8], new: &[u8]) -> Result<(), Error> {
    for dir in parents(old).rev().take_while(|dir| dir.len() >= new.len()) {
        if root.lstat(dir)?.is_some_and(|m| m.kind == Kind::Dir) {
            root.rmdir(dir)?;
            sync_parent(root, dir, FsyncComponent::Reference)?;
        }
    }
    Ok(())
}

fn remove_file(root: &Anchor, name: &[u8]) -> Result<(), Error> {
    preflight_path(root, name)?;
    root.unlink(name)
}

pub(super) fn parse_oid(hash: HashKind, hex: &[u8]) -> Result<Oid, Error> {
    let id = Oid::from_hex(hex)?;
    if hash != id.kind() {
        return Err(WorkflowError::Malformed("object ID width").into());
    }
    Ok(id)
}

pub(super) fn direct(id: Oid) -> Result<Vec<u8>, Error> {
    let mut bytes = id.to_hex()?;
    bytes.push(b'\n');
    Ok(bytes)
}

pub(super) fn publish_logged(lock: LockFile<'_>) -> Result<(), Error> {
    lock.publish_synced().map_err(|source| {
        WorkflowError::Interrupted {
            stage: "reflog written before reference publication",
            source,
        }
        .into()
    })
}

/// The complete files-backend reflog at `path`, if present.
pub(super) fn read_log_history(root: &Anchor, path: &[u8]) -> Result<Option<Vec<u8>>, Error> {
    read(root, path, PACKED_LIMIT)
}

/// C Git's reflog message for a branch copy or rename.
pub(super) fn transfer_message(verb: &[u8], old: &[u8], new: &[u8]) -> Vec<u8> {
    [b"Branch: ".as_slice(), verb, b" ", old, b" to ", new].concat()
}

pub(super) fn log_line(
    hash: HashKind,
    old: Option<Oid>,
    new: Oid,
    sig: &Signature,
    message: &[u8],
) -> Result<Vec<u8>, Error> {
    let old = old.map_or_else(|| Ok(vec![b'0'; hash.byte_len() * 2]), |id| id.to_hex())?;
    Ok([
        old.as_slice(),
        b" ",
        &new.to_hex()?,
        b" ",
        &format_signature(sig),
        b"\t",
        message,
        b"\n",
    ]
    .concat())
}

pub(super) struct Packed {
    bytes: Vec<u8>,
    refs: BTreeMap<Vec<u8>, Oid>,
}

impl Packed {
    pub(super) fn parse(bytes: Vec<u8>, hash: HashKind) -> Result<Self, Error> {
        let mut refs = BTreeMap::new();
        let mut peel_allowed = false;
        for line in bytes.split_inclusive(|&b| b == b'\n') {
            let line = line
                .strip_suffix(b"\n")
                .ok_or(WorkflowError::Malformed("packed-refs line"))?;
            if line.starts_with(b"#") {
                peel_allowed = false;
                continue;
            }
            if let Some(peeled) = line.strip_prefix(b"^") {
                if !peel_allowed {
                    return Err(WorkflowError::Malformed("packed-refs peeled line").into());
                }
                parse_oid(hash, peeled)?;
                peel_allowed = false;
                continue;
            }
            let split = line
                .iter()
                .position(|&b| b == b' ')
                .ok_or(WorkflowError::Malformed("packed-refs line"))?;
            let name = &line[split + 1..];
            validate_refname(name)?;
            if refs
                .insert(name.to_vec(), parse_oid(hash, &line[..split])?)
                .is_some()
            {
                return Err(WorkflowError::Malformed("duplicate packed ref").into());
            }
            peel_allowed = true;
        }
        Ok(Self { bytes, refs })
    }

    pub(super) fn value(&self, name: &[u8]) -> Option<Oid> {
        self.refs.get(name).copied()
    }

    /// The first packed name below the directory `dir` (which ends in `/`).
    pub(super) fn first_under(&self, dir: &[u8]) -> Option<&[u8]> {
        self.refs
            .range::<[u8], _>((std::ops::Bound::Included(dir), std::ops::Bound::Unbounded))
            .next()
            .map(|(name, _)| name.as_slice())
            .filter(|name| name.starts_with(dir))
    }

    pub(super) fn into_ids(self) -> BTreeMap<Vec<u8>, Oid> {
        self.refs
    }

    fn without(&self, name: &[u8]) -> Option<Vec<u8>> {
        self.without_refs(&std::collections::BTreeSet::from([name]))
    }

    pub(super) fn without_refs(
        &self,
        names: &std::collections::BTreeSet<&[u8]>,
    ) -> Option<Vec<u8>> {
        if !names.iter().any(|name| self.value(name).is_some()) {
            return None;
        }
        let mut out = Vec::new();
        let mut omit = false;
        for line in self.bytes.split_inclusive(|&b| b == b'\n') {
            if !line.starts_with(b"^") {
                omit = !line.starts_with(b"#")
                    && line
                        .splitn(2, |&b| b == b' ')
                        .nth(1)
                        .and_then(|name| name.strip_suffix(b"\n"))
                        .is_some_and(|name| names.contains(name));
            }
            if !omit {
                out.extend_from_slice(line);
            }
        }
        Some(out)
    }
}

fn commit_parent(
    db: &mut store::odb::ReadSession<&ObjectDatabase>,
    id: Oid,
    parent: usize,
) -> Result<Oid, Error> {
    let object = read_commit_with(db, id)?;
    let hex = headers(&object.data, b"parent ")
        .nth(parent)
        .ok_or(WorkflowError::Malformed("revision parent"))?;
    let parent = parse_oid(id.kind(), hex)?;
    read_commit_with(db, parent)?;
    Ok(parent)
}

pub(super) fn read_commit(db: &ObjectDatabase, id: Oid) -> Result<store::odb::Object, Error> {
    read_commit_with(&mut store::odb::ReadSession::new(db), id)
}
fn read_commit_with(
    reader: &mut store::odb::ReadSession<&ObjectDatabase>,
    id: Oid,
) -> Result<store::odb::Object, Error> {
    let object = reader.read(id).map_err(boxed)?;
    if object.kind != ObjectKind::Commit {
        return Err(WorkflowError::Malformed("commit type").into());
    }
    Ok(object)
}

pub(super) fn headers<'a>(data: &'a [u8], field: &'a [u8]) -> impl Iterator<Item = &'a [u8]> {
    data.split(|&byte| byte == b'\n')
        .take_while(|line| !line.is_empty())
        .filter_map(move |line| line.strip_prefix(field))
}

fn is_ancestor(db: &ObjectDatabase, ancestor: Oid, tip: Oid) -> Result<bool, Error> {
    let mut ids = BTreeMap::from([(ancestor, 0)]);
    let mut to_read = VecDeque::from([ancestor]);
    if let std::collections::btree_map::Entry::Vacant(entry) = ids.entry(tip) {
        entry.insert(1);
        to_read.push_back(tip);
    }
    let tip = ids[&tip];
    let mut offsets = vec![0];
    let mut edges = Vec::new();
    let mut reader = store::odb::ReadSession::new(db);
    while let Some(id) = to_read.pop_front() {
        let object = read_commit_with(&mut reader, id)?;
        for hex in headers(&object.data, b"parent ") {
            if ids.len() > crate::GraphLimits::default().max_commits
                || edges.len() >= crate::GraphLimits::default().max_parent_links
            {
                return Err(WorkflowError::Limit("branch ancestry").into());
            }
            let parent = parse_oid(id.kind(), hex)?;
            let next = ids.len();
            let index = *ids.entry(parent).or_insert_with(|| {
                to_read.push_back(parent);
                next
            });
            edges.push(index);
        }
        offsets.push(edges.len());
    }
    Ok(Dag::new(&offsets, &edges)?.is_ancestor(0, tip)?)
}

/// Branch operations for a standalone reftable stack containing HEAD and
/// shared branch refs. The caller supplies the associated object database.
/// This API does not discover per-worktree reftable stacks.
pub struct ReftableBranches<'a> {
    stack: &'a Stack,
    objects: &'a ObjectDatabase,
}

impl<'a> ReftableBranches<'a> {
    pub fn new(stack: &'a Stack, objects: &'a ObjectDatabase) -> Self {
        Self { stack, objects }
    }

    fn snapshot(&self) -> Result<BTreeMap<Vec<u8>, RefValue>, Error> {
        Ok(self
            .stack
            .snapshot()
            .map_err(boxed)?
            .into_iter()
            .flat_map(|table| table.refs)
            .filter_map(|entry| match entry.record {
                Record::Ref {
                    value: RefValue::Deletion,
                    ..
                } => None,
                Record::Ref { value, .. } => Some((entry.key, value)),
                Record::Log(_) | Record::Object(_) | Record::Index(_) => None,
            })
            .collect())
    }

    pub fn list(&self) -> Result<Vec<LocalBranch>, Error> {
        let refs = self.snapshot()?;
        Ok(refs
            .keys()
            .filter_map(|name| {
                Some(LocalBranch {
                    name: name.strip_prefix(HEADS)?.to_vec(),
                    current: refs.get(HEAD) == Some(&RefValue::Symbolic(name.clone())),
                })
            })
            .collect())
    }

    pub fn create(&self, short: &[u8], target: Oid, log: LogUpdate) -> Result<(), Error> {
        let name = branch_name(short)?;
        read_commit(self.objects, target)?;
        self.stack
            .update(
                &[Change {
                    name: name.clone(),
                    expected: None,
                    value: RefValue::Direct(target.as_bytes().to_vec()),
                }],
                &[table_log(name, None, Some(target), log)],
            )
            .map_err(boxed)?;
        Ok(())
    }

    pub fn delete(
        &self,
        short: &[u8],
        force: bool,
        hash: HashKind,
        log: LogUpdate,
    ) -> Result<Oid, Error> {
        self.delete_checked(short, force, hash, log, |_| Ok(false))
    }
    pub(super) fn delete_checked(
        &self,
        short: &[u8],
        force: bool,
        hash: HashKind,
        log: LogUpdate,
        upstream: impl FnOnce(Oid) -> Result<bool, Error>,
    ) -> Result<Oid, Error> {
        let name = branch_name(short)?;
        let refs = self.snapshot()?;
        if refs.get(HEAD) == Some(&RefValue::Symbolic(name.clone())) {
            return Err(WorkflowError::InUse(name).into());
        }
        let (value, id) = table_branch(&refs, &name, hash)?;
        if !force {
            let tip_ref = match refs.get(HEAD) {
                Some(RefValue::Symbolic(target)) => target,
                _ => HEAD,
            };
            let (_, tip) = table_branch(&refs, tip_ref, hash)?;
            if !is_ancestor(self.objects, id, tip)? && !upstream(id)? {
                return Err(WorkflowError::Unmerged(name).into());
            }
        }
        let mut changes = vec![Change {
            name: name.clone(),
            expected: Some(value),
            value: RefValue::Deletion,
        }];
        // Compare HEAD in the same stack transaction, so a concurrent
        // symbolic switch cannot make this the checked-out branch.
        for (key, value) in
            [(HEAD, refs.get(HEAD))]
                .into_iter()
                .chain(match (force, refs.get(HEAD)) {
                    (false, Some(RefValue::Symbolic(target))) => {
                        Some((target.as_slice(), refs.get(target)))
                    }
                    _ => None,
                })
        {
            changes.push(Change {
                name: key.to_vec(),
                expected: value.cloned(),
                value: value.cloned().unwrap_or(RefValue::Deletion),
            });
        }
        self.stack
            .update(&changes, &[table_log(name, Some(id), None, log)])
            .map_err(boxed)?;
        Ok(id)
    }

    pub fn rename(
        &self,
        old: &[u8],
        new: &[u8],
        hash: HashKind,
        log: LogUpdate,
    ) -> Result<(), Error> {
        self.transfer(old, new, hash, log, Transfer::Rename, false)
    }

    /// Copy or rename a branch in one stack publication. The new name
    /// receives the old reflog history followed by one transfer entry; a
    /// rename also drops the old ref and its reflog and moves `HEAD`.
    pub fn transfer(
        &self,
        old: &[u8],
        new: &[u8],
        hash: HashKind,
        log: LogUpdate,
        kind: Transfer,
        force: bool,
    ) -> Result<(), Error> {
        use rgit_kernel::reftable::{log_key, split_log_key};
        let (old, new) = (branch_name(old)?, branch_name(new)?);
        let refs = self.snapshot()?;
        let (value, id) = table_branch(&refs, &old, hash)?;
        read_commit(self.objects, id)?;
        if old == new {
            return Ok(());
        }
        if refs.contains_key(&new) && !force {
            return Err(WorkflowError::BranchExists(new).into());
        }
        if refs.get(HEAD) == Some(&RefValue::Symbolic(new.clone())) {
            return Err(WorkflowError::InUse(new).into());
        }
        // The caller supplies the message (C Git's `Branch: copied/renamed`).
        let entry = table_log(new.clone(), Some(id), Some(id), log);
        let mut entry = entry
            .value
            .ok_or(WorkflowError::Malformed("reftable log"))?;
        // Normalize like an ordinary stack update: one subject line, ending
        // with the newline C Git strips when it reads reftable logs.
        let subject = entry.message.strip_suffix(b"\n").unwrap_or(&entry.message);
        if subject.contains(&b'\n') || entry.message.contains(&0) {
            return Err(WorkflowError::Malformed("reftable log message").into());
        }
        if !entry.message.is_empty() && !entry.message.ends_with(b"\n") {
            entry.message.push(b'\n');
        }
        self.stack
            .edit_snapshot(|table, update| {
                let live = |table: &crate::reftable::Table, name: &[u8]| {
                    table.refs.iter().find_map(|row| match &row.record {
                        Record::Ref { value, .. }
                            if row.key == name && *value != RefValue::Deletion =>
                        {
                            Some(value.clone())
                        }
                        Record::Ref { .. }
                        | Record::Log(_)
                        | Record::Object(_)
                        | Record::Index(_) => None,
                    })
                };
                if live(table, &old).as_ref() != Some(&value) {
                    return Err(crate::reftable::Error::Conflict(old.clone()));
                }
                let replaced = live(table, &new);
                if replaced.is_some() && !force {
                    return Err(crate::reftable::Error::Conflict(new.clone()));
                }
                let head = live(table, HEAD);
                if head == Some(RefValue::Symbolic(new.clone())) {
                    return Err(crate::reftable::Error::Conflict(new.clone()));
                }
                // The new name must not nest with a live ref other than a
                // renamed source, as for every other reftable update.
                for row in &table.refs {
                    let live_ref = matches!(
                        &row.record,
                        Record::Ref { value, .. } if *value != RefValue::Deletion
                    );
                    if live_ref
                        && !(kind != Transfer::Copy && row.key == old)
                        && (is_parent(&row.key, &new) || is_parent(&new, &row.key))
                    {
                        return Err(crate::reftable::Error::Unavailable {
                            name: new.clone(),
                            existing: row.key.clone(),
                        });
                    }
                }
                let moves_head =
                    kind == Transfer::Rename && head == Some(RefValue::Symbolic(old.clone()));
                let mut history = Vec::new();
                for row in &table.logs {
                    let (name, index) = split_log_key(&row.key)?;
                    if name == old.as_slice() {
                        history.push(crate::reftable::Entry {
                            key: log_key(&new, index)?,
                            record: row.record.clone(),
                        });
                    }
                }
                // Like C Git's reftable backend, a forced transfer keeps the
                // replaced branch's entries and merges the source history by
                // update index; a rename retires the source reflog.
                let mut keep_logs = Vec::with_capacity(table.logs.len() + history.len() + 2);
                for row in table.logs.drain(..) {
                    if !(kind != Transfer::Copy && split_log_key(&row.key)?.0 == old.as_slice()) {
                        keep_logs.push(row);
                    }
                }
                let existing = keep_logs
                    .iter()
                    .map(|row| row.key.clone())
                    .collect::<std::collections::BTreeSet<_>>();
                keep_logs.extend(
                    history
                        .into_iter()
                        .filter(|row| !existing.contains(&row.key)),
                );
                keep_logs.push(crate::reftable::Entry {
                    key: log_key(&new, update)?,
                    record: Record::Log(Some(entry.clone())),
                });
                if moves_head {
                    keep_logs.push(crate::reftable::Entry {
                        key: log_key(HEAD, update)?,
                        record: Record::Log(Some(entry.clone())),
                    });
                }
                table.logs = keep_logs;
                table.refs.retain(|row| {
                    row.key != new
                        && (kind == Transfer::Copy || row.key != old)
                        && !(moves_head && row.key == HEAD)
                });
                table.refs.push(crate::reftable::Entry {
                    key: new.clone(),
                    record: Record::Ref {
                        update,
                        value: value.clone(),
                    },
                });
                if moves_head {
                    table.refs.push(crate::reftable::Entry {
                        key: HEAD.to_vec(),
                        record: Record::Ref {
                            update,
                            value: RefValue::Symbolic(new.clone()),
                        },
                    });
                }
                failpoint("branch.reftable-before-publish")?;
                Ok(true)
            })
            .map_err(boxed)
    }
}

/// Whether a reftable branch transfer keeps the source branch.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Transfer {
    Copy,
    Rename,
    RenameRef,
}

fn table_branch(
    refs: &BTreeMap<Vec<u8>, RefValue>,
    name: &[u8],
    hash: HashKind,
) -> Result<(RefValue, Oid), Error> {
    let value = refs
        .get(name)
        .ok_or_else(|| WorkflowError::MissingBranch(name.to_vec()))?;
    let RefValue::Direct(bytes) = value else {
        return Err(WorkflowError::Malformed("reftable branch value").into());
    };
    Ok((value.clone(), Oid::from_bytes(hash, bytes)?))
}

fn table_log(name: Vec<u8>, old: Option<Oid>, new: Option<Oid>, mut log: LogUpdate) -> LogChange {
    let width = old.or(new).map_or(0, |id| id.kind().byte_len());
    log.old = old.map_or_else(|| vec![0; width], |id| id.as_bytes().to_vec());
    log.new = new.map_or_else(|| vec![0; width], |id| id.as_bytes().to_vec());
    LogChange {
        name,
        value: Some(log),
    }
}
