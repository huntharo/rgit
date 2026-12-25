//! Batch reference updates. All targets are checked before publication starts.

use std::collections::{BTreeMap, BTreeSet};

use super::{
    LockFile, RefExpectation, RefLog,
    branch::{Packed, WorkflowError, boxed, join, preflight_path, read, sync_parent},
    failpoint,
    refs::{Loose, RefAnchors, append_reflog, create_ref_dirs, read_loose, reflog_line},
};
use crate::{
    BStr, Error, ObjectId, ObjectKind, Repository,
    fsx::{Anchor, Kind},
    reftable::{Change, LogChange, LogUpdate, Record, RefValue, Stack},
};

#[derive(Clone, Copy)]
pub enum RefAction {
    Set(ObjectId),
    Delete,
    Verify,
}

#[derive(Clone)]
pub struct RefEdit {
    pub name: Vec<u8>,
    pub action: RefAction,
    pub expected: RefExpectation,
}

/// A scripting edit can address the literal reference or follow its target.
pub struct RefCommand {
    pub edit: RefEdit,
    pub no_deref: bool,
    pub create_reflog: bool,
    pub symbolic: Option<SymbolicEdit>,
}

/// A symbolic target to publish, compare, or both. A deletion or verification
/// with no expected target still requires a symbolic ref (or absence).
pub struct SymbolicEdit {
    pub target: Option<Vec<u8>>,
    pub expected_target: Option<Vec<u8>>,
}

impl From<RefEdit> for RefCommand {
    fn from(edit: RefEdit) -> Self {
        Self {
            edit,
            no_deref: false,
            create_reflog: false,
            symbolic: None,
        }
    }
}

impl RefCommand {
    fn new_target(&self) -> Option<&[u8]> {
        self.symbolic.as_ref()?.target.as_deref()
    }

    fn changes_value(&self) -> bool {
        self.new_target().is_some() || matches!(self.edit.action, RefAction::Set(_))
    }

    fn delete(&self) -> bool {
        matches!(self.edit.action, RefAction::Delete)
    }

    fn validate_current(
        &self,
        name: &[u8],
        actual: Option<ObjectId>,
        target: Option<&[u8]>,
    ) -> Result<(), Error> {
        if let Some(sym) = &self.symbolic {
            if let Some(expected) = &sym.expected_target {
                if target != Some(expected) {
                    return Err(symbolic_conflict(name));
                }
            } else if sym.target.is_none() && actual.is_some() {
                return Err(symbolic_conflict(name));
            }
        }
        if target.is_some() && matches!(self.edit.expected, RefExpectation::MustNotExist) {
            return Err(symbolic_conflict(name));
        }
        check(name, self.edit.expected, actual)
    }
}

fn symbolic_conflict(name: &[u8]) -> Error {
    Error::Other(
        format!(
            "symbolic reference '{}' does not match its expected value",
            BStr::new(name)
        )
        .into(),
    )
}

const HEAD: &[u8] = b"HEAD";
const PACKED: &[u8] = b"packed-refs";

impl Repository {
    /// Read an object ID for a reference edit, including a null ID of this
    /// repository's hash format, or resolve a revision.
    pub fn parse_ref_edit_oid(&self, revision: &BStr) -> Result<ObjectId, Error> {
        if let Ok(id) = ObjectId::from_hex(revision.as_ref()) {
            if id.kind() != self.object_hash() {
                return Err(Error::UnsupportedCapability(
                    "object ID of a different hash algorithm",
                ));
            }
            return Ok(id);
        }
        self.resolve(revision)
    }

    /// Stage and validate a reference transaction, then run the caller's
    /// commit decision while the publication locks are held.
    pub fn edit_refs(
        &self,
        edits: &[RefEdit],
        log: &RefLog,
        decide: impl FnOnce() -> Result<bool, Error>,
    ) -> Result<bool, Error> {
        let commands: Vec<_> = edits.iter().cloned().map(RefCommand::from).collect();
        self.transact_refs(&commands, log, decide)
    }

    /// A literal deletion compares the resolved OID but removes only the
    /// symbolic name. Pin both its first link and the rest of the chain in
    /// the same transaction, including the terminal direct reference.
    pub fn edit_single_ref(&self, mut command: RefCommand, log: &RefLog) -> Result<(), Error> {
        if command.no_deref
            && command.delete()
            && command.symbolic.is_none()
            && let RefExpectation::MustEqual(id) = command.edit.expected
            && let Some(target) = self.inner.symbolic_reference(&command.edit.name, false)?
        {
            let verify = RefEdit {
                name: target.clone(),
                action: RefAction::Verify,
                expected: RefExpectation::MustEqual(id),
            };
            command.symbolic = Some(SymbolicEdit {
                target: None,
                expected_target: Some(target),
            });
            command.edit.expected = RefExpectation::Any;
            self.transact_refs(&[command, verify.into()], log, || Ok(true))?;
        } else {
            self.transact_refs(&[command], log, || Ok(true))?;
        }
        Ok(())
    }

    pub fn delete_remote_branch(&self, short: &[u8], log: &RefLog) -> Result<ObjectId, Error> {
        let name = join(b"refs/remotes", short);
        self.ref_location(&name)?;
        let id = self
            .inner
            .exact_ref_id(&name)?
            .ok_or_else(|| WorkflowError::MissingBranch(name.clone()))?
            .into();
        self.edit_single_ref(
            RefCommand {
                edit: RefEdit {
                    name,
                    action: RefAction::Delete,
                    expected: RefExpectation::MustEqual(id),
                },
                no_deref: true,
                create_reflog: false,
                symbolic: None,
            },
            log,
        )?;
        Ok(id)
    }

    pub fn transact_refs(
        &self,
        commands: &[RefCommand],
        log: &RefLog,
        decide: impl FnOnce() -> Result<bool, Error>,
    ) -> Result<bool, Error> {
        self.edit_refs_inner(commands, log, None, decide)
    }

    pub(super) fn edit_refs_on_head(
        &self,
        edit: RefEdit,
        log: &RefLog,
        branch: &[u8],
        decide: impl FnOnce() -> Result<bool, Error>,
    ) -> Result<bool, Error> {
        self.edit_refs_inner(&[edit.into()], log, Some(branch), decide)
    }

    fn edit_refs_inner(
        &self,
        edits: &[RefCommand],
        log: &RefLog,
        expected_head: Option<&[u8]>,
        decide: impl FnOnce() -> Result<bool, Error>,
    ) -> Result<bool, Error> {
        let _fsync = self.enter_fsync_policy()?;
        let anchors = RefAnchors::open(self)?;
        super::object::check_object_store(&anchors.common)?;
        super::commit::validate_signature(&log.committer)?;
        // Both backends record C Git's one-line form of the message.
        let log = &RefLog {
            committer: log.committer.clone(),
            message: super::refs::normalize_reflog_message(&log.message),
        };
        for command in edits {
            let edit = &command.edit;
            self.ref_location(&edit.name)?;
            if let Some(sym) = &command.symbolic {
                for target in sym.target.iter().chain(sym.expected_target.iter()) {
                    self.ref_location(target)?;
                    if !target.starts_with(b"refs/") {
                        return Err(Error::InvalidRefName(target.clone()));
                    }
                }
            }
            if let RefExpectation::MustEqual(id) = edit.expected
                && id.kind() != self.object_hash()
            {
                return Err(Error::MissingObject(id));
            }
            if let RefAction::Set(id) = edit.action {
                if id.is_null() || id.kind() != self.object_hash() {
                    return Err(Error::MissingObject(id));
                }
                self.require_present(&anchors, id)?;
                self.sync_loose_object(&anchors, id)?;
            }
        }
        if edits.is_empty() {
            return decide();
        }
        let logging = match self.config_value("core.logAllRefUpdates") {
            Some(value) if value.eq_ignore_ascii_case(b"always") => Some(true),
            _ if self
                .config_bool("core.logAllRefUpdates")?
                .unwrap_or(!self.is_bare()) =>
            {
                Some(false)
            }
            _ => None,
        };
        if let Some(stack) = self.inner.transport_reftable()? {
            self.edit_table(&anchors, &stack, edits, log, logging, expected_head, decide)
        } else {
            self.edit_files(&anchors, edits, log, logging, expected_head, decide)
        }
    }

    /// Append a historical transition without modifying the named ref.
    pub fn write_reflog(
        &self,
        name: &[u8],
        old: ObjectId,
        new: ObjectId,
        log: &RefLog,
    ) -> Result<(), Error> {
        let _fsync = self.enter_fsync_policy()?;
        let location = self.ref_location(name)?;
        super::commit::validate_signature(&log.committer)?;
        if old.kind() != self.object_hash() || new.kind() != self.object_hash() {
            return Err(Error::UnsupportedCapability(
                "reflog object ID hash mismatch",
            ));
        }
        let anchors = RefAnchors::open(self)?;
        if let Some(stack) = self.inner.transport_reftable()? {
            let sig = &log.committer;
            let offset = sig.offset_minutes;
            stack
                .update(
                    &[],
                    &[LogChange {
                        name: name.to_vec(),
                        value: Some(LogUpdate {
                            old: old.as_bytes().to_vec(),
                            new: new.as_bytes().to_vec(),
                            name: sig.name.clone(),
                            email: sig.email.clone(),
                            seconds: u64::try_from(sig.seconds).map_err(boxed)?,
                            offset_hhmm: (offset / 60 * 100 + offset % 60) as i16,
                            message: super::refs::normalize_reflog_message(&log.message),
                        }),
                    }],
                )
                .map_err(boxed)?;
        } else {
            let root = anchors.of(&location);
            let path = join(b"logs", name);
            preflight_path(root, &path)?;
            create_ref_dirs(root, name)?;
            let guard = self.inner.lock_ref(root, name)?;
            create_ref_dirs(root, &path)?;
            let log_guard =
                LockFile::acquire_at(root, &path, crate::fsx::FsyncComponent::Reference)?;
            guard.confirm_ownership()?;
            log_guard.confirm_ownership()?;
            failpoint("reflog-write.before-append")?;
            append_reflog(root, &path, &reflog_line(old, new, log))?;
        }
        Ok(())
    }

    fn edit_reflog_ids(
        &self,
        name: &[u8],
        edit: &RefCommand,
        actual: Option<ObjectId>,
        target: Option<&[u8]>,
    ) -> Result<Option<(ObjectId, ObjectId)>, Error> {
        let read_id = |name: &[u8]| match self.inner.resolve(name) {
            Ok(oid) => Ok(Some(oid.into())),
            Err(crate::store::Error::MissingRef(_) | crate::store::Error::RefCycle) => Ok(None),
            Err(error) => Err(Error::from(error)),
        };
        let new = if let Some(target) = edit.new_target() {
            if target == name {
                None
            } else {
                read_id(target)?
            }
        } else if let RefAction::Set(new) = edit.edit.action {
            Some(new)
        } else {
            None
        };
        let Some(new) = new else {
            return Ok(None);
        };
        let old = if let Some(target) = target {
            read_id(target)?
        } else {
            actual
        };
        Ok(Some((
            old.unwrap_or(ObjectId::null(self.object_hash())),
            new,
        )))
    }

    fn check_branch_target(
        &self,
        anchors: &RefAnchors,
        name: &[u8],
        action: RefAction,
    ) -> Result<(), Error> {
        if let RefAction::Set(id) = action
            && (name == HEAD || name.starts_with(b"refs/heads/"))
        {
            self.require_kind(anchors, id, ObjectKind::Commit)?;
        }
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    fn edit_table(
        &self,
        anchors: &RefAnchors,
        stack: &Stack,
        edits: &[RefCommand],
        log: &RefLog,
        logging: Option<bool>,
        expected_head: Option<&[u8]>,
        decide: impl FnOnce() -> Result<bool, Error>,
    ) -> Result<bool, Error> {
        let mut existing = BTreeMap::new();
        let mut existing_logs = BTreeSet::new();
        let snapshot = stack.snapshot().map_err(boxed)?;
        if let Some(snapshot) = &snapshot {
            for entry in &snapshot.refs {
                if let Record::Ref { value, .. } = &entry.record
                    && *value != RefValue::Deletion
                {
                    existing.insert(entry.key.clone(), value.clone());
                }
            }
            for entry in &snapshot.logs {
                if let Record::Log(Some(_)) = &entry.record {
                    let (name, _) = crate::reftable::split_log_key(&entry.key).map_err(boxed)?;
                    existing_logs.insert(name.to_vec());
                }
            }
        }
        let Normalized {
            edits,
            head: head_target,
            links,
            names,
        } = normalize(edits, |name| {
            Ok(match existing.get(name) {
                Some(RefValue::Symbolic(target)) => Some(target.clone()),
                _ => None,
            })
        })?;
        check_name_availability(
            &names.iter().map(Vec::as_slice).collect::<Vec<_>>(),
            |name| Ok(existing.contains_key(name).then_some(false)),
            |dir| {
                Ok(existing
                    .range::<[u8], _>((std::ops::Bound::Included(dir), std::ops::Bound::Unbounded))
                    .next()
                    .map(|(name, _)| name.clone())
                    .filter(|name| name.starts_with(dir))
                    .map(|name| (name, false)))
            },
        )?;
        // A pinned HEAD (mailbox replay) must still name the same branch, or
        // still be detached. The table check below verifies HEAD under lock.
        let pinned = expected_head.is_some();
        if expected_head.is_some_and(|name| name != head_target.as_deref().unwrap_or(HEAD)) {
            return Err(Error::UnsupportedCapability(
                "HEAD changed during mailbox replay",
            ));
        }
        let mut changes = Vec::with_capacity(edits.len());
        let mut checks: Vec<_> = links
            .into_iter()
            .map(|(name, target)| (name, Some(RefValue::Symbolic(target))))
            .collect();
        let mut logs = Vec::new();
        let mut peel = None;
        for (name, edit) in &edits {
            let expected = existing.get(name).cloned();
            let actual = match &expected {
                Some(RefValue::Direct(id) | RefValue::Peeled(id, _)) => {
                    Some(rgit_kernel::oid::Oid::from_bytes(self.object_hash(), id)?.into())
                }
                Some(RefValue::Symbolic(_)) | Some(RefValue::Deletion) | None => None,
            };
            let target = match &expected {
                Some(RefValue::Symbolic(target)) => Some(target.as_slice()),
                _ => None,
            };
            if target.is_some() && !edit.no_deref && edit.symbolic.is_none() {
                return Err(symbolic_conflict(name));
            }
            edit.validate_current(name, actual, target)?;
            self.check_branch_target(anchors, name, edit.edit.action)?;
            let value = if let Some(target) = edit.new_target() {
                RefValue::Symbolic(target.to_vec())
            } else {
                match edit.edit.action {
                    RefAction::Set(new) => {
                        let reader = match &mut peel {
                            Some(reader) => reader,
                            slot => slot.insert(crate::store::odb::ReadSession::new(
                                self.inner.object_database()?,
                            )),
                        };
                        let peeled = reader.peel(new.oid(), None)?.0;
                        if peeled == new.oid() {
                            RefValue::Direct(new.as_bytes().to_vec())
                        } else {
                            RefValue::Peeled(new.as_bytes().to_vec(), peeled.as_bytes().to_vec())
                        }
                    }
                    RefAction::Delete => RefValue::Deletion,
                    RefAction::Verify => {
                        checks.push((name.clone(), expected));
                        continue;
                    }
                }
            };
            if let Some((old, new)) = self.edit_reflog_ids(name, edit, actual, target)? {
                self.sync_loose_object(anchors, new)?;
                for log_name in std::iter::once(name.as_slice())
                    .chain((head_target.as_ref() == Some(name)).then_some(HEAD))
                {
                    if edit.create_reflog
                        || existing_logs.contains(log_name)
                        || should_log(logging, log_name)
                    {
                        let sig = &log.committer;
                        let offset = sig.offset_minutes;
                        logs.push(LogChange {
                            name: log_name.to_vec(),
                            value: Some(LogUpdate {
                                old: old.as_bytes().to_vec(),
                                new: new.as_bytes().to_vec(),
                                name: sig.name.clone(),
                                email: sig.email.clone(),
                                seconds: u64::try_from(sig.seconds).map_err(boxed)?,
                                offset_hhmm: (offset / 60 * 100 + offset % 60) as i16,
                                message: log.message.clone(),
                            }),
                        });
                    }
                }
            }
            changes.push(Change {
                name: name.clone(),
                expected,
                value,
            });
        }
        // Protect the symbolic HEAD used to choose both the ref and log.
        if let Some(target) = head_target
            && (edits.contains_key(&target) || pinned)
        {
            checks.push((HEAD.to_vec(), existing.get(HEAD).cloned()));
        }
        let mut decision = None;
        let publish = || {
            failpoint("update-ref.prepared")?;
            decision = Some(decide());
            if !matches!(&decision, Some(Ok(true))) {
                return Err(crate::reftable::Error::Filesystem(
                    Error::UnsupportedCapability("reference batch cancelled"),
                ));
            }
            if stack.snapshot()? != snapshot {
                return Err(crate::reftable::Error::Conflict(b"tables.list".to_vec()));
            }
            Ok(())
        };
        let result = stack.update_scripting(
            &changes,
            &logs,
            &checks,
            self.inner.settings().ignore_case,
            publish,
        );
        match decision {
            Some(Ok(false)) => Ok(false),
            Some(Err(error)) => Err(error),
            Some(Ok(true)) | None => result.map(|_| true).map_err(boxed),
        }
    }

    fn edit_files(
        &self,
        anchors: &RefAnchors,
        edits: &[RefCommand],
        log: &RefLog,
        logging: Option<bool>,
        expected_head: Option<&[u8]>,
        decide: impl FnOnce() -> Result<bool, Error>,
    ) -> Result<bool, Error> {
        let hash = self.object_hash();
        let root = |name: &[u8]| -> &Anchor {
            if name == HEAD
                || [
                    b"refs/bisect/".as_slice(),
                    b"refs/worktree/",
                    b"refs/rewritten/",
                ]
                .iter()
                .any(|p| name.starts_with(p))
            {
                &anchors.git
            } else {
                &anchors.common
            }
        };
        let head_before = read_loose(&anchors.git, HEAD, hash)?;
        let Normalized {
            edits,
            head: head_target,
            links,
            names,
        } = normalize(edits, |name| {
            // A directory or a file parent is a name conflict, reported by
            // the availability check below rather than as an I/O failure.
            if matches!(loose_kind(root(name), name)?, None | Some(Kind::Dir)) {
                return Ok(None);
            }
            Ok(match read_loose(root(name), name, hash)? {
                Some(Loose::Symbolic(target)) => Some(target),
                _ => None,
            })
        })?;
        if expected_head.is_some_and(|name| name != head_target.as_deref().unwrap_or(HEAD)) {
            return Err(Error::UnsupportedCapability(
                "HEAD changed during mailbox replay",
            ));
        }
        // Names are checked against the refs that exist before the batch,
        // before any path below a conflicting name is touched. The
        // compare-and-swap under the locks below still guards publication.
        let unlocked_packed = Packed::parse(
            read(&anchors.common, PACKED, 64 * 1024 * 1024)?.unwrap_or_default(),
            hash,
        )?;
        let shared = |name: &[u8]| std::ptr::eq(root(name), &anchors.common);
        check_name_availability(
            &names.iter().map(Vec::as_slice).collect::<Vec<_>>(),
            |name| {
                Ok(match loose_kind(root(name), name)? {
                    Some(kind) if kind != Kind::Dir => Some(true),
                    _ if shared(name) && unlocked_packed.value(name).is_some() => Some(false),
                    _ => None,
                })
            },
            |dir| {
                let name = &dir[..dir.len() - 1];
                if loose_kind(root(name), name)? == Some(Kind::Dir)
                    && let Some(child) = first_loose_ref(root(name), name)?
                {
                    return Ok(Some((child, true)));
                }
                Ok(shared(name)
                    .then(|| unlocked_packed.first_under(dir))
                    .flatten()
                    .map(|child| (child.to_vec(), false)))
            },
        )?;
        for (name, edit) in &edits {
            preflight_path(root(name), name)?;
            preflight_path(root(name), &join(b"logs", name))?;
            self.check_branch_target(anchors, name, edit.edit.action)?;
            if edit.changes_value() && !edit.no_deref && edit.symbolic.is_none() {
                self.preflight_ref(anchors, name, false)?;
            }
        }
        let head_lock = self.inner.lock_ref(&anchors.git, HEAD)?;
        if read_loose(&anchors.git, HEAD, hash)? != head_before {
            return Err(symbolic_conflict(HEAD));
        }
        let mut alias_locks = Vec::new();
        for (name, expected) in &links {
            if name != HEAD {
                alias_locks.push(self.inner.lock_ref(root(name), name)?);
            }
            if !matches!(read_loose(root(name), name, hash)?, Some(Loose::Symbolic(target)) if target == *expected)
            {
                return Err(symbolic_conflict(name));
            }
        }
        let mut packed_lock = self.inner.lock_ref(&anchors.common, PACKED)?;
        let packed_before = read(&anchors.common, PACKED, 64 * 1024 * 1024)?;
        let packed = Packed::parse(packed_before.clone().unwrap_or_default(), hash)?;
        let mut staged = Vec::new();
        let mut head_lock = Some(head_lock);
        let mut deletes = BTreeSet::new();
        for (name, edit) in &edits {
            let anchor = root(name);
            if edit.changes_value() {
                create_ref_dirs(anchor, name)?;
            }
            let lock = if name == HEAD {
                head_lock.take()
            } else if parent_exists(anchor, name)? {
                Some(self.inner.lock_ref(anchor, name)?)
            } else {
                // A missing target still needs a lock for an absence check.
                create_ref_dirs(anchor, name)?;
                Some(self.inner.lock_ref(anchor, name)?)
            };
            let loose = read_loose(anchor, name, hash)?;
            let actual = match &loose {
                Some(Loose::Direct(id)) => Some(*id),
                None if std::ptr::eq(anchor, &anchors.common) => {
                    packed.value(name).map(ObjectId::from)
                }
                None | Some(Loose::Symbolic(_)) => None,
            };
            let target = match &loose {
                Some(Loose::Symbolic(target)) if edit.no_deref || edit.symbolic.is_some() => {
                    Some(target.as_slice())
                }
                Some(Loose::Symbolic(_)) => return Err(symbolic_conflict(name)),
                _ => None,
            };
            edit.validate_current(name, actual, target)?;
            let ids = self.edit_reflog_ids(name, edit, actual, target)?;
            if let Some((_, new)) = ids {
                self.sync_loose_object(anchors, new)?;
            }
            let mut lock = lock.ok_or(Error::UnsupportedCapability("duplicate HEAD edit"))?;
            if let Some(target) = edit.new_target() {
                lock.write_all(&[b"ref: ".as_slice(), target, b"\n"].concat())?;
                lock.sync_content()?;
            } else if let RefAction::Set(id) = edit.edit.action {
                lock.write_all(format!("{id}\n").as_bytes())?;
                lock.sync_content()?;
            }
            if edit.delete() && std::ptr::eq(anchor, &anchors.common) {
                deletes.insert(name.as_slice());
            }
            let log_path = join(b"logs", name);
            let previous_log = anchor.lstat(&log_path)?;
            let log_lock = if edit.delete() && previous_log.is_some() {
                Some(LockFile::acquire_at(
                    anchor,
                    &log_path,
                    crate::fsx::FsyncComponent::Reference,
                )?)
            } else {
                None
            };
            staged.push((
                name,
                edit,
                ids,
                lock,
                loose,
                anchor.lstat(name)?,
                log_lock,
                previous_log,
            ));
        }
        let packed_bytes = packed.without_refs(&deletes);
        if let Some(bytes) = &packed_bytes {
            packed_lock.write_all(bytes)?;
            packed_lock.sync_content()?;
        }
        if head_target
            .as_ref()
            .is_some_and(|target| edits.contains_key(target))
        {
            preflight_path(&anchors.git, b"logs/HEAD")?;
        }
        failpoint("update-ref.prepared")?;
        if !decide()? {
            return Ok(false);
        }
        packed_lock.confirm_ownership()?;
        if let Some(lock) = &head_lock {
            lock.confirm_ownership()?;
            if read_loose(&anchors.git, HEAD, hash)? != head_before {
                return Err(symbolic_conflict(HEAD));
            }
        }
        for alias in &alias_locks {
            alias.confirm_ownership()?;
        }
        for (name, expected) in &links {
            if !matches!(read_loose(root(name), name, hash)?, Some(Loose::Symbolic(target)) if target == *expected)
            {
                return Err(symbolic_conflict(name));
            }
        }
        if read(&anchors.common, PACKED, 64 * 1024 * 1024)? != packed_before {
            return Err(WorkflowError::Conflict(PACKED.to_vec()).into());
        }
        for (name, _, _, lock, before, meta, log_lock, log_meta) in &staged {
            lock.confirm_ownership()?;
            if let Some(lock) = log_lock {
                lock.confirm_ownership()?;
            }
            if read_loose(root(name), name, hash)? != *before
                || root(name).lstat(name)? != *meta
                || root(name).lstat(&join(b"logs", name))? != *log_meta
            {
                return Err(Error::RefConflict {
                    name: (*name).clone(),
                    expected: None,
                    actual: None,
                });
            }
        }
        for (name, edit, ids, _, _, _, _, previous_log) in &staged {
            if let Some((old, new)) = ids {
                if edit.create_reflog || previous_log.is_some() || should_log(logging, name) {
                    create_ref_dirs(root(name), &join(b"logs", name))?;
                    append_reflog(
                        root(name),
                        &join(b"logs", name),
                        &reflog_line(*old, *new, log),
                    )?;
                }
                if head_target.as_ref() == Some(*name)
                    && (should_log(logging, HEAD) || anchors.git.lstat(b"logs/HEAD")?.is_some())
                {
                    create_ref_dirs(&anchors.git, b"logs/HEAD")?;
                    append_reflog(&anchors.git, b"logs/HEAD", &reflog_line(*old, *new, log))?;
                }
            }
        }
        if packed_bytes.is_some() {
            packed_lock.publish_synced()?;
        }
        for (name, edit, _, lock, _, meta, log_lock, log_meta) in staged {
            let anchor = root(name);
            if edit.changes_value() {
                lock.publish_synced()?;
            } else if edit.delete() {
                lock.confirm_ownership()?;
                if meta.is_some() {
                    anchor.unlink(name)?;
                    sync_parent(anchor, name, crate::fsx::FsyncComponent::Reference)?;
                }
                if let Some(log_lock) = log_lock
                    && log_meta.is_some()
                {
                    log_lock.confirm_ownership()?;
                    let path = join(b"logs", name);
                    anchor.unlink(&path)?;
                    sync_parent(anchor, &path, crate::fsx::FsyncComponent::Reference)?;
                }
            }
        }
        Ok(true)
    }
}

/// A transaction name that overlaps another reference as file and directory.
#[derive(Debug)]
pub struct RefNameUnavailable {
    conflict: NameConflict,
}

#[derive(Debug)]
enum NameConflict {
    /// `existing` was a reference before the batch began, even if the batch
    /// deletes it; `loose` selects the files backend's lock wording.
    Existing {
        name: Vec<u8>,
        existing: Vec<u8>,
        loose: bool,
    },
    /// Two names in the same batch.
    Batch { parent: Vec<u8>, child: Vec<u8> },
}

impl std::fmt::Display for RefNameUnavailable {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match &self.conflict {
            NameConflict::Existing {
                name,
                existing,
                loose,
            } => {
                let name = BStr::new(name);
                if *loose {
                    write!(f, "cannot lock ref '{name}': ")?;
                }
                write!(
                    f,
                    "'{}' exists; cannot create '{name}'",
                    BStr::new(existing)
                )
            }
            NameConflict::Batch { parent, child } => write!(
                f,
                "cannot process '{}' and '{}' at the same time",
                BStr::new(parent),
                BStr::new(child)
            ),
        }
    }
}

impl std::error::Error for RefNameUnavailable {}

/// The leading directories of `name` below `refs/`, shortest first.
fn name_parents(name: &[u8]) -> impl Iterator<Item = &[u8]> {
    name.iter()
        .enumerate()
        .skip(b"refs/".len())
        .filter(|(_, byte)| **byte == b'/')
        .map(move |(index, _)| &name[..index])
}

/// Refuse a batch in which any name (whatever its action) has an existing
/// reference as a leading directory or below it, checked in input order,
/// then a batch whose own names nest. `existing` reports a stored ref (and
/// whether it is loose); `child` reports a stored ref below a `dir/`.
fn check_name_availability(
    names: &[&[u8]],
    mut existing: impl FnMut(&[u8]) -> Result<Option<bool>, Error>,
    mut child: impl FnMut(&[u8]) -> Result<Option<(Vec<u8>, bool)>, Error>,
) -> Result<(), Error> {
    let refused = |conflict| Err(Error::Other(Box::new(RefNameUnavailable { conflict })));
    let names: Vec<&[u8]> = names
        .iter()
        .copied()
        .filter(|name| name.starts_with(b"refs/"))
        .collect();
    for name in &names {
        for parent in name_parents(name) {
            if let Some(loose) = existing(parent)? {
                return refused(NameConflict::Existing {
                    name: name.to_vec(),
                    existing: parent.to_vec(),
                    loose,
                });
            }
        }
        let dir = [*name, b"/"].concat();
        if let Some((found, loose)) = child(&dir)? {
            return refused(NameConflict::Existing {
                name: name.to_vec(),
                existing: found,
                loose,
            });
        }
    }
    let batch: BTreeSet<&[u8]> = names.iter().copied().collect();
    for name in &batch {
        if let Some(parent) = name_parents(name).find(|parent| batch.contains(parent)) {
            return refused(NameConflict::Batch {
                parent: parent.to_vec(),
                child: name.to_vec(),
            });
        }
    }
    Ok(())
}

/// The kind of `rel` below `anchor`, or `None` when it or a parent is absent
/// or a parent is not a directory.
fn loose_kind(anchor: &Anchor, rel: &[u8]) -> Result<Option<Kind>, Error> {
    match anchor.lstat(rel) {
        Ok(meta) => Ok(meta.map(|meta| meta.kind)),
        Err(Error::Io(error)) if error.kind() == std::io::ErrorKind::NotADirectory => Ok(None),
        Err(error) => Err(error),
    }
}

/// The first loose reference file below the directory `dir`, ignoring lock
/// files and empty directories.
fn first_loose_ref(anchor: &Anchor, dir: &[u8]) -> Result<Option<Vec<u8>>, Error> {
    let mut entries = anchor.read_dir_types(dir)?;
    entries.sort_by(|left, right| left.0.cmp(&right.0));
    for (entry, kind) in entries {
        let path = [dir, b"/", &entry].concat();
        if kind == Kind::Dir {
            if let Some(found) = first_loose_ref(anchor, &path)? {
                return Ok(Some(found));
            }
        } else if !entry.ends_with(b".lock") {
            return Ok(Some(path));
        }
    }
    Ok(None)
}

fn parent_exists(anchor: &Anchor, path: &[u8]) -> Result<bool, Error> {
    Ok(match path.iter().rposition(|&byte| byte == b'/') {
        Some(index) => anchor.lstat(&path[..index])?.is_some(),
        None => true,
    })
}

fn should_log(logging: Option<bool>, name: &[u8]) -> bool {
    logging.is_some_and(|always| {
        always
            || name == HEAD
            || name.starts_with(b"refs/heads/")
            || name.starts_with(b"refs/notes/")
            || name.starts_with(b"refs/remotes/")
    })
}

fn check(name: &[u8], expected: RefExpectation, actual: Option<ObjectId>) -> Result<(), Error> {
    let expected = match expected {
        RefExpectation::Any => return Ok(()),
        RefExpectation::MustNotExist => None,
        RefExpectation::MustEqual(id) => Some(id),
    };
    if expected != actual {
        return Err(Error::RefConflict {
            name: name.to_vec(),
            expected,
            actual,
        });
    }
    Ok(())
}

struct Normalized<'a> {
    edits: BTreeMap<Vec<u8>, &'a RefCommand>,
    head: Option<Vec<u8>>,
    links: BTreeMap<Vec<u8>, Vec<u8>>,
    names: Vec<Vec<u8>>,
}

fn normalize(
    commands: &[RefCommand],
    symbolic: impl Fn(&[u8]) -> Result<Option<Vec<u8>>, Error>,
) -> Result<Normalized<'_>, Error> {
    let head = symbolic(HEAD)?;
    let mut result = Normalized {
        edits: BTreeMap::new(),
        head,
        links: BTreeMap::new(),
        names: Vec::new(),
    };
    let mut dependencies = Vec::new();
    for command in commands {
        let mut name = command.edit.name.clone();
        if !command.no_deref {
            let mut resolved = name.clone();
            let mut seen = BTreeSet::new();
            while let Some(target) = symbolic(&resolved)? {
                if seen.len() == 64 || !seen.insert(resolved.clone()) {
                    return Err(symbolic_conflict(&resolved));
                }
                result.links.insert(resolved, target.clone());
                resolved = target;
            }
            if command.symbolic.is_none() {
                name = resolved;
            } else {
                // A symbolic edit publishes at the original name and locks
                // the links it walked. Its terminal target cannot be edited
                // independently within the same dereferencing batch.
                result.links.remove(&name);
                if resolved != name {
                    dependencies.push(resolved);
                }
            }
        }
        result.names.push(name.clone());
        if result.edits.insert(name.clone(), command).is_some() {
            return Err(symbolic_conflict(&name));
        }
    }
    // An edit of an alias that another edit followed would invalidate the
    // transaction's own preimage.
    if let Some(name) = result
        .links
        .keys()
        .chain(&dependencies)
        .find(|name| result.edits.contains_key(*name))
    {
        return Err(symbolic_conflict(name));
    }
    Ok(result)
}
