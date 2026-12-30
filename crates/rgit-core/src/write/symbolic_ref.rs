//! Read and publish symbolic references on the files and reftable backends.
use std::collections::BTreeSet;
use std::path::Path;

use crate::reftable::{Change, LogChange, LogUpdate, RefValue};
use crate::{Error, ObjectId, Repository};

use super::branch::{HEAD, HEADS, WorkflowError, boxed, join, preflight_path, read, sync_parent};
use super::commit::validate_signature;
use super::refs::{Loose, RefAnchors, append_reflog, create_ref_dirs, read_loose, reflog_line};
use super::{LockFile, RefLog, failpoint};

impl Repository {
    /// Open the repository for scripting queries on either ref format.
    pub fn discover_queries(directory: &Path) -> Result<Self, Error> {
        Ok(Self {
            inner: crate::store::Repository::discover_transport(directory)?,
        })
    }

    pub fn common_dir(&self) -> &Path {
        self.inner.common_dir()
    }

    pub fn object_format_name(&self) -> &'static str {
        match self.object_hash() {
            crate::store::HashKind::Sha1 => "sha1",
            crate::store::HashKind::Sha256 => "sha256",
        }
    }

    pub fn ref_format_name(&self) -> &'static str {
        if self.inner.format().reftable {
            "reftable"
        } else {
            "files"
        }
    }

    pub fn symbolic_reference(&self, name: &[u8], short: bool) -> Result<Option<Vec<u8>>, Error> {
        self.symbolic_reference_with_mode(name, short, true)
    }

    /// Read the first symbolic edge or follow the chain to its last target.
    pub fn symbolic_reference_with_mode(
        &self,
        name: &[u8],
        short: bool,
        recursive: bool,
    ) -> Result<Option<Vec<u8>>, Error> {
        let target = self.inner.symbolic_reference(name, recursive)?;
        if short && let Some(target) = target {
            return Ok(Some(self.inner.shorten_reference(&target)?));
        }
        Ok(target)
    }

    /// Whether a revision's shorthand matches more than one ref.
    pub fn ambiguous_revision_shorthand(&self, revision: &[u8]) -> Result<bool, Error> {
        Ok(self.inner.ambiguous_shorthand(revision)?)
    }

    /// Resolve a revision and return its full ref name when it names a ref.
    pub fn revision_full_ref(&self, name: &[u8]) -> Result<Option<Vec<u8>>, Error> {
        let name = if name == b"@" { HEAD } else { name };
        self.resolve(crate::BStr::new(name))?;
        Ok(self.inner.reference_full_name(name)?)
    }

    /// Return the administrative directory that owns a Git-relative path.
    ///
    /// Mirrors Git's shared-directory table: a trailing `.lock` is ignored,
    /// shared directories match on a `/` boundary and shared files match
    /// exactly. Everything else, including `modules`, `reftable` and
    /// `gc.log`, belongs to the current worktree.
    pub fn git_path_root(&self, path: &[u8]) -> &Path {
        let path = path.strip_suffix(b".lock").unwrap_or(path);
        let within = |directory: &[u8]| {
            path == directory
                || path
                    .strip_prefix(directory)
                    .is_some_and(|tail| tail.starts_with(b"/"))
        };
        let private = [
            b"refs/bisect".as_slice(),
            b"refs/worktree",
            b"refs/rewritten",
            b"logs/HEAD",
            b"logs/refs/bisect",
            b"logs/refs/worktree",
            b"logs/refs/rewritten",
            b"info/sparse-checkout",
        ];
        let shared = [
            b"branches".as_slice(),
            b"common",
            b"hooks",
            b"info",
            b"logs",
            b"lost-found",
            b"objects",
            b"refs",
            b"remotes",
            b"rr-cache",
            b"svn",
            b"worktrees",
        ];
        if !private.into_iter().any(within)
            && (shared.into_iter().any(within)
                || matches!(path, b"config" | b"packed-refs" | b"shallow" | b"gc.pid"))
        {
            self.common_dir()
        } else {
            self.git_dir()
        }
    }

    pub fn revision_short_ref(&self, name: &[u8]) -> Result<Option<Vec<u8>>, Error> {
        self.revision_short_ref_with_mode(name, true)
    }

    /// Abbreviate a ref, optionally requiring every shorthand candidate to be unique.
    pub fn revision_short_ref_with_mode(
        &self,
        name: &[u8],
        strict: bool,
    ) -> Result<Option<Vec<u8>>, Error> {
        let name = if name == b"@" { HEAD } else { name };
        self.resolve(crate::BStr::new(name))?;
        Ok(self.inner.reference_short_name(name, strict)?)
    }

    pub fn edit_symbolic_ref(
        &self,
        name: &[u8],
        target: Option<&[u8]>,
        log: Option<&RefLog>,
    ) -> Result<(), Error> {
        self.edit_symbolic_ref_checked(name, target, log, None)
    }

    /// A tracking fetch pins the advertised direct target and may only
    /// create a missing symref. Never replace these with a fresh snapshot.
    pub(crate) fn edit_symbolic_ref_checked(
        &self,
        name: &[u8],
        target: Option<&[u8]>,
        log: Option<&RefLog>,
        tracking: Option<(ObjectId, bool)>,
    ) -> Result<(), Error> {
        let _fsync = self.enter_fsync_policy()?;
        let location = self.ref_location(name)?;
        if name == HEAD && target.is_none_or(|target| !target.starts_with(HEADS)) {
            return Err(Error::UnsupportedCapability("HEAD must name a branch"));
        }
        if let Some(target) = target {
            if !target.starts_with(b"refs/") {
                return Err(Error::InvalidRefName(target.to_vec()));
            }
            self.ref_location(target)?;
            self.check_symbolic_target(name, target)?;
        }
        let anchors = RefAnchors::open(self)?;
        let target_id = target
            .map(|target| self.symbolic_ref_id(target))
            .transpose()?
            .flatten();
        let create_only = tracking.is_some_and(|(_, create)| create);
        if let Some((advertised, _)) = tracking
            && target_id != Some(advertised)
        {
            return Err(WorkflowError::Conflict(name.to_vec()).into());
        }
        if let Some(id) = target_id {
            self.sync_loose_object(&anchors, id)?;
        }
        if let Some(log) = log {
            validate_signature(&log.committer)?;
            // Git logs a HEAD switch without `-m` using an empty message.
            if log.message.iter().any(|b| matches!(b, 0 | b'\r' | b'\n')) {
                return Err(Error::UnsupportedCapability(
                    "invalid symbolic-ref reflog message",
                ));
            }
        }
        let log_ids = || {
            if log.is_some()
                && let Some(new) = target_id
            {
                return Ok::<_, Error>(Some((
                    self.symbolic_ref_id(name)?
                        .unwrap_or(ObjectId::null(self.object_hash())),
                    new,
                )));
            }
            Ok(None)
        };
        let ids = log_ids()?;
        let confirm_target = || -> Result<(), Error> {
            if let Some(target) = target {
                self.check_symbolic_target(name, target)?;
                if self.symbolic_ref_id(target)? != target_id || log_ids()? != ids {
                    return Err(WorkflowError::Conflict(target.to_vec()).into());
                }
            }
            Ok(())
        };

        if let Some(stack) = self.inner.transport_reftable()? {
            let expected = stack.reference(name).map_err(boxed)?;
            if create_only && expected.is_some() {
                return Ok(());
            }
            let mut checks = Vec::new();
            if let (Some(target), Some((advertised, _))) = (target, tracking) {
                let value = stack.reference(target).map_err(boxed)?;
                if !matches!(&value, Some(RefValue::Direct(id) | RefValue::Peeled(id, _))
                    if id.as_slice() == advertised.as_bytes())
                {
                    return Err(WorkflowError::Conflict(target.to_vec()).into());
                }
                checks.push((target.to_vec(), value));
            }
            if target.is_none() && !matches!(expected, Some(RefValue::Symbolic(_))) {
                return Err(WorkflowError::Conflict(name.to_vec()).into());
            }
            let value = target.map_or(RefValue::Deletion, |target| {
                RefValue::Symbolic(target.to_vec())
            });
            let logs = if let (Some(log), Some((old, new))) = (log, ids) {
                let sig = &log.committer;
                let offset = sig.offset_minutes;
                vec![LogChange {
                    name: name.to_vec(),
                    value: Some(LogUpdate {
                        old: old.as_bytes().to_vec(),
                        new: new.as_bytes().to_vec(),
                        name: sig.name.clone(),
                        email: sig.email.clone(),
                        seconds: u64::try_from(sig.seconds).map_err(boxed)?,
                        offset_hhmm: (offset / 60 * 100 + offset % 60) as i16,
                        message: log.message.clone(),
                    }),
                }]
            } else {
                Vec::new()
            };
            return stack
                .update_scripting(
                    &[Change {
                        name: name.to_vec(),
                        expected,
                        value,
                    }],
                    &logs,
                    &checks,
                    self.inner.settings().ignore_case,
                    || {
                        failpoint("symbolic-ref.prepared")?;
                        confirm_target()?;
                        Ok(())
                    },
                )
                .map_err(boxed);
        }

        let root = anchors.of(&location);
        self.check_directory_conflicts(&anchors, &location)?;
        preflight_path(root, name)?;
        let expected = self.read_ref(&anchors, name)?;
        if create_only && expected.is_some() {
            return Ok(());
        }
        if target.is_none() && !matches!(expected, Some(Loose::Symbolic(_))) {
            return Err(WorkflowError::Conflict(name.to_vec()).into());
        }
        let log_path = join(b"logs", name);
        if ids.is_some() || target.is_none() {
            preflight_path(root, &log_path)?;
        }
        if target.is_some() {
            create_ref_dirs(root, name)?;
        }
        let mut lock = self.inner.lock_ref(root, name)?;
        let target_lock = if let (Some(target), Some(_)) = (target, tracking) {
            create_ref_dirs(&anchors.common, target)?;
            Some(self.inner.lock_ref(&anchors.common, target)?)
        } else {
            None
        };
        let mut packed = if location.shared || name == HEAD {
            Some(self.inner.lock_ref(&anchors.common, b"packed-refs")?)
        } else {
            None
        };
        self.check_directory_conflicts(&anchors, &location)?;
        let mut packed_delete = None;
        if target.is_none() && location.shared {
            let bytes =
                read(&anchors.common, b"packed-refs", 32 * 1024 * 1024)?.unwrap_or_default();
            let table = super::branch::Packed::parse(bytes, self.object_hash())?;
            if let Some(bytes) = table.without_refs(&BTreeSet::from([name]))
                && let Some(mut guard) = packed.take()
            {
                guard.write_all(&bytes)?;
                guard.sync_content()?;
                packed_delete = Some(guard);
            }
        }
        let log_lock = if target.is_none() && root.lstat(&log_path)?.is_some() {
            Some(LockFile::acquire_at(
                root,
                &log_path,
                crate::fsx::FsyncComponent::Reference,
            )?)
        } else {
            None
        };
        if let Some(target) = target {
            lock.write_all(&[b"ref: ".as_slice(), target, b"\n"].concat())?;
            lock.sync_content()?;
        }
        failpoint("symbolic-ref.prepared")?;
        if self.read_ref(&anchors, name)? != expected {
            return Err(WorkflowError::Conflict(name.to_vec()).into());
        }
        lock.confirm_ownership()?;
        super::branch::confirm(&packed)?;
        super::branch::confirm(&target_lock)?;
        if let (Some(target), Some((advertised, _))) = (target, tracking)
            && self.read_ref(&anchors, target)? != Some(Loose::Direct(advertised))
        {
            return Err(WorkflowError::Conflict(target.to_vec()).into());
        }
        super::branch::confirm(&log_lock)?;
        if target.is_some() {
            confirm_target()?;
            if let (Some(log), Some((old, new))) = (log, ids) {
                create_ref_dirs(root, &log_path)?;
                append_reflog(root, &log_path, &reflog_line(old, new, log))?;
                return lock.publish_synced().map_err(|source| {
                    WorkflowError::Interrupted {
                        stage: "symbolic reference reflog was appended",
                        source,
                    }
                    .into()
                });
            }
            lock.publish_synced()
        } else {
            if let Some(guard) = packed_delete {
                guard.publish_synced()?;
            }
            if !matches!(
                read_loose(root, name, self.object_hash())?,
                Some(Loose::Symbolic(_))
            ) {
                return Err(WorkflowError::Conflict(name.to_vec()).into());
            }
            root.unlink(name)?;
            sync_parent(root, name, crate::fsx::FsyncComponent::Reference)?;
            if let Some(log_lock) = log_lock {
                log_lock.confirm_ownership()?;
                root.unlink(&log_path)?;
                sync_parent(root, &log_path, crate::fsx::FsyncComponent::Reference)?;
            }
            Ok(())
        }
    }

    fn check_symbolic_target(&self, name: &[u8], target: &[u8]) -> Result<(), Error> {
        let chain = self.inner.symbolic_chain(target, true)?;
        if name == target || chain.iter().any(|refname| refname == name) {
            return Err(crate::store::Error::RefCycle.into());
        }
        Ok(())
    }

    fn symbolic_ref_id(&self, name: &[u8]) -> Result<Option<ObjectId>, Error> {
        match self.inner.resolve(name) {
            Ok(oid) => Ok(Some(oid.into())),
            Err(crate::store::Error::MissingRef(_)) => Ok(None),
            Err(error) => Err(error.into()),
        }
    }
}
