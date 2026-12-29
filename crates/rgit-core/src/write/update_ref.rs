//! Batch reference updates. All targets are checked before publication starts.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::ops::Range;
use std::time::{Duration, Instant};

use rgit_kernel::oid::{HashKind, Oid};
use rgit_kernel::refname::validate_refname;

use super::{
    LockFile, RefExpectation, RefLog,
    branch::{Packed, WorkflowError, boxed, join, parse_oid, preflight_path, read},
    failpoint,
    refs::{
        Loose, RefAnchors, append_reflog, create_ref_dirs, read_loose, read_loose_with_meta,
        reflog_line,
    },
};
use crate::{
    BStr, Error, ObjectId, ObjectKind, Repository,
    fsx::{Anchor, FileId, FsyncComponent, Kind, Meta},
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
        anchors.check_object_store()?;
        super::commit::validate_signature(&log.committer)?;
        // Both backends record C Git's one-line form of the message.
        let log = &RefLog {
            committer: log.committer.clone(),
            message: super::refs::normalize_reflog_message(&log.message),
        };
        let mut checked_oids = HashSet::new();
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
                if checked_oids.insert(id) {
                    self.require_present(&anchors, id)?;
                    self.sync_loose_object(&anchors, id)?;
                }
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
            self.edit_table(
                &anchors,
                &stack,
                edits,
                log,
                logging,
                expected_head,
                &mut checked_oids,
                decide,
            )
        } else {
            self.edit_files(
                &anchors,
                edits,
                log,
                logging,
                expected_head,
                &mut checked_oids,
                decide,
            )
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
        checked_commits: &mut HashSet<ObjectId>,
    ) -> Result<(), Error> {
        if let RefAction::Set(id) = action
            && (name == HEAD || name.starts_with(b"refs/heads/"))
            && checked_commits.insert(id)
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
        synced_oids: &mut HashSet<ObjectId>,
        decide: impl FnOnce() -> Result<bool, Error>,
    ) -> Result<bool, Error> {
        let mut checked_commits = HashSet::new();
        let mut peeled_cache: HashMap<ObjectId, Oid> = HashMap::new();

        // Fast path for unlinked, case-sensitive stacks with no existing logs:
        // look up only referenced keys and D/F prefixes via RefTables instead
        // of fully decoding and merging every layer three times.
        if !self.inner.settings().ignore_case && !stack.is_linked() {
            let (observed_list, tables) = stack.ref_tables_with_list().map_err(boxed)?;
            if !tables.has_logs() {
                let mut ref_cache: HashMap<Vec<u8>, Option<RefValue>> = HashMap::new();
                let mut lookup_ref = |name: &[u8]| -> Result<Option<RefValue>, Error> {
                    if let Some(cached) = ref_cache.get(name) {
                        return Ok(cached.clone());
                    }
                    let found = tables
                        .find(name)
                        .map_err(boxed)?
                        .map(crate::reftable::scan::Found::into_ref_value);
                    ref_cache.insert(name.to_vec(), found.clone());
                    Ok(found)
                };
                let Normalized {
                    edits,
                    head: head_target,
                    links,
                    names,
                } = normalize(edits, |name| {
                    Ok(match lookup_ref(name)? {
                        Some(RefValue::Symbolic(target)) => Some(target),
                        _ => None,
                    })
                })?;
                check_name_availability(
                    &names.iter().map(Vec::as_slice).collect::<Vec<_>>(),
                    &mut lookup_ref,
                    |lookup, name| Ok(lookup(name)?.is_some().then_some(false)),
                    |_, dir| {
                        Ok(tables
                            .first_live_under(dir)
                            .map_err(boxed)?
                            .map(|found| (found, false)))
                    },
                )?;
                let pinned = expected_head.is_some();
                if expected_head.is_some_and(|name| name != head_target.as_deref().unwrap_or(HEAD))
                {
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
                    let expected = lookup_ref(name)?;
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
                    self.check_branch_target(
                        anchors,
                        name,
                        edit.edit.action,
                        &mut checked_commits,
                    )?;
                    let value = if let Some(target) = edit.new_target() {
                        RefValue::Symbolic(target.to_vec())
                    } else {
                        match edit.edit.action {
                            RefAction::Set(new) => {
                                let peeled = if let Some(&cached) = peeled_cache.get(&new) {
                                    cached
                                } else {
                                    let reader = match &mut peel {
                                        Some(reader) => reader,
                                        slot => slot.insert(crate::store::odb::ReadSession::new(
                                            self.inner.object_database()?,
                                        )),
                                    };
                                    let p = reader.peel(new.oid(), None)?.0;
                                    peeled_cache.insert(new, p);
                                    p
                                };
                                if peeled == new.oid() {
                                    RefValue::Direct(new.as_bytes().to_vec())
                                } else {
                                    RefValue::Peeled(
                                        new.as_bytes().to_vec(),
                                        peeled.as_bytes().to_vec(),
                                    )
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
                        if synced_oids.insert(new) {
                            self.sync_loose_object(anchors, new)?;
                        }
                        for log_name in std::iter::once(name.as_slice())
                            .chain((head_target.as_ref() == Some(name)).then_some(HEAD))
                        {
                            if edit.create_reflog || should_log(logging, log_name) {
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
                if let Some(target) = head_target
                    && (edits.contains_key(&target) || pinned)
                {
                    checks.push((HEAD.to_vec(), lookup_ref(HEAD)?));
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
                    Ok(())
                };
                let result = stack.update_scripting_observed(
                    &observed_list,
                    &tables,
                    &changes,
                    &logs,
                    &checks,
                    publish,
                );
                return match decision {
                    Some(Ok(false)) => Ok(false),
                    Some(Err(error)) => Err(error),
                    Some(Ok(true)) | None => result.map(|_| true).map_err(boxed),
                };
            }
        }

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
            &mut (),
            |_, name| Ok(existing.contains_key(name).then_some(false)),
            |_, dir| {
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
            self.check_branch_target(anchors, name, edit.edit.action, &mut checked_commits)?;
            let value = if let Some(target) = edit.new_target() {
                RefValue::Symbolic(target.to_vec())
            } else {
                match edit.edit.action {
                    RefAction::Set(new) => {
                        let peeled = if let Some(&cached) = peeled_cache.get(&new) {
                            cached
                        } else {
                            let reader = match &mut peel {
                                Some(reader) => reader,
                                slot => slot.insert(crate::store::odb::ReadSession::new(
                                    self.inner.object_database()?,
                                )),
                            };
                            let p = reader.peel(new.oid(), None)?.0;
                            peeled_cache.insert(new, p);
                            p
                        };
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
                if synced_oids.insert(new) {
                    self.sync_loose_object(anchors, new)?;
                }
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

    #[allow(clippy::too_many_arguments)]
    fn edit_files(
        &self,
        anchors: &RefAnchors,
        edits: &[RefCommand],
        log: &RefLog,
        logging: Option<bool>,
        expected_head: Option<&[u8]>,
        synced_oids: &mut HashSet<ObjectId>,
        decide: impl FnOnce() -> Result<bool, Error>,
    ) -> Result<bool, Error> {
        let hash = self.object_hash();
        let is_shared = |name: &[u8]| !is_per_worktree_ref(name);
        let root = |name: &[u8]| -> &Anchor {
            if is_shared(name) {
                &anchors.common
            } else {
                &anchors.git
            }
        };
        let mut dirs = RefDirPools::new(&anchors.common, &anchors.git);
        let mut checked_commits = HashSet::new();
        let mut loose_meta_cache: HashMap<Vec<u8>, Option<Meta>> = HashMap::new();

        let head_before = read_loose(&anchors.git, HEAD, hash)?;
        let Normalized {
            edits,
            head: head_target,
            links,
            names,
        } = normalize(edits, |name| {
            if name == HEAD {
                return Ok(match &head_before {
                    Some(Loose::Symbolic(target)) => Some(target.clone()),
                    _ => None,
                });
            }
            let meta = dirs.lstat_cached(name, &mut loose_meta_cache)?;
            // A directory or a file parent is a name conflict, reported by
            // the availability check below rather than as an I/O failure.
            if matches!(meta.map(|m| m.kind), None | Some(Kind::Dir)) {
                return Ok(None);
            }
            Ok(match dirs.read_loose_fast(name, hash)? {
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
        let unlocked_packed_bytes = read(&anchors.common, PACKED, 64 * 1024 * 1024)?;
        let unlocked_packed_present = unlocked_packed_bytes.is_some();
        let unlocked_packed = PackedStore::parse(unlocked_packed_bytes.unwrap_or_default(), hash)?;
        let mut avail_ctx = (&mut dirs, &mut loose_meta_cache);
        check_name_availability(
            &names.iter().map(Vec::as_slice).collect::<Vec<_>>(),
            &mut avail_ctx,
            |(dirs, _), name| {
                Ok(match dirs.loose_kind(name)? {
                    Some(kind) if kind != Kind::Dir => Some(true),
                    _ if is_shared(name) && unlocked_packed.value(name).is_some() => Some(false),
                    _ => None,
                })
            },
            |(dirs, cache), dir| {
                let name = &dir[..dir.len() - 1];
                if dirs.lstat_cached(name, cache)?.map(|m| m.kind) == Some(Kind::Dir)
                    && let Some(child) = first_loose_ref(root(name), name)?
                {
                    return Ok(Some((child, true)));
                }
                Ok(is_shared(name)
                    .then(|| unlocked_packed.first_under(dir))
                    .flatten()
                    .map(|child| (child.to_vec(), false)))
            },
        )?;
        for (name, edit) in &edits {
            dirs.preflight_path(name, Some(&mut loose_meta_cache))?;
            dirs.preflight_log_path(name)?;
            self.check_branch_target(anchors, name, edit.edit.action, &mut checked_commits)?;
            if edit.changes_value() && !edit.no_deref && edit.symbolic.is_none() {
                // `check_name_availability` already checked D/F conflicts against
                // packed-refs and non-empty loose directories; reject an empty
                // directory or non-regular file at `name` without re-reading
                // `packed-refs`.
                if let Some(meta) = dirs.lstat_cached(name, &mut loose_meta_cache)? {
                    if meta.kind == Kind::Dir {
                        return Err(Error::AlreadyExists(
                            root(name)
                                .display_path()
                                .join(String::from_utf8_lossy(name).as_ref()),
                        ));
                    }
                    if !matches!(meta.kind, Kind::File { .. }) {
                        return Err(Error::UnsupportedCapability(
                            "symlink or special reference file",
                        ));
                    }
                }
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
        let packed = if packed_before.is_some() == unlocked_packed_present
            && packed_before.as_deref().unwrap_or_default() == unlocked_packed.raw_bytes()
        {
            unlocked_packed
        } else {
            PackedStore::parse(packed_before.clone().unwrap_or_default(), hash)?
        };
        // Materialize every ref parent directory once per unique directory and
        // cache existing log parent directories before freezing `dirs` so every
        // `LockFile` can borrow its held parent `Anchor` without re-walking.
        for (name, edit) in &edits {
            if edit.changes_value() {
                failpoint("refs.before-dir")?;
            }
            if name != HEAD {
                dirs.ensure_parent_dir(name)?;
            }
            dirs.resolve_log_parent(name)?;
        }
        let dirs = dirs;
        let ref_lock_timeout = self.files_ref_lock_timeout()?;

        let mut staged = Vec::with_capacity(edits.len());
        let mut head_lock = Some(head_lock);
        let mut deletes = BTreeSet::new();
        let mut oid_buf = [0u8; 65];
        for (name, edit) in &edits {
            let shared = is_shared(name);
            let (parent_anchor, leaf): (&Anchor, &[u8]) = if name == HEAD {
                (&anchors.git, HEAD)
            } else {
                dirs.parent_anchor_and_leaf(name)?
            };
            let lock = if name == HEAD {
                head_lock.take()
            } else {
                Some(lock_leaf_with_timeout(
                    parent_anchor,
                    leaf,
                    ref_lock_timeout,
                )?)
            };
            let (loose, meta) = read_loose_with_meta(parent_anchor, leaf, hash)?;
            let actual = match &loose {
                Some(Loose::Direct(id)) => Some(*id),
                None if shared => packed.value(name).map(ObjectId::from),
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
            if let Some((_, new)) = ids
                && synced_oids.insert(new)
            {
                self.sync_loose_object(anchors, new)?;
            }
            let mut lock = lock.ok_or(Error::UnsupportedCapability("duplicate HEAD edit"))?;
            if let Some(target) = edit.new_target() {
                lock.write_all(&[b"ref: ".as_slice(), target, b"\n"].concat())?;
                lock.sync_content()?;
            } else if let RefAction::Set(id) = edit.edit.action {
                let hex = id.oid().to_hex()?;
                let len = hex.len();
                oid_buf[..len].copy_from_slice(&hex);
                oid_buf[len] = b'\n';
                lock.write_all(&oid_buf[..=len])?;
                lock.sync_content()?;
            }
            if edit.delete() && shared {
                deletes.insert(name.as_slice());
            }
            let (log_parent, log_leaf) = dirs.log_parent_and_leaf(name);
            let previous_log = match log_parent {
                Some(log_anchor) => log_anchor.lstat(log_leaf)?,
                None => None,
            };
            let log_lock = if edit.delete() && previous_log.is_some() {
                let log_anchor = log_parent.ok_or(Error::Injected("missing log parent anchor"))?;
                Some(LockFile::acquire_at(
                    log_anchor,
                    log_leaf,
                    FsyncComponent::Reference,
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
                meta,
                log_lock,
                previous_log,
                parent_anchor,
                leaf,
                log_parent,
                log_leaf,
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
        // Descriptor-root identity check once per unique held parent directory
        // and once per shallowest absent log ancestor.
        dirs.verify_before_publish()?;
        for (
            name,
            _,
            _,
            lock,
            before,
            meta,
            log_lock,
            log_meta,
            parent_anchor,
            leaf,
            log_parent,
            log_leaf,
        ) in &staged
        {
            lock.confirm_ownership()?;
            if let Some(lock) = log_lock {
                lock.confirm_ownership()?;
            }
            let ref_changed = if meta.is_none() {
                parent_anchor.lstat(leaf)?.is_some()
            } else {
                parent_anchor.lstat(leaf)? != *meta
                    || read_loose(parent_anchor, leaf, hash)? != *before
            };
            let log_changed = match log_parent {
                Some(log_anchor) => log_anchor.lstat(log_leaf)? != *log_meta,
                None => false,
            };
            if ref_changed || log_changed {
                return Err(Error::RefConflict {
                    name: (*name).clone(),
                    expected: None,
                    actual: None,
                });
            }
        }
        for (name, edit, ids, _, _, _, _, previous_log, _, _, _, _) in &staged {
            if let Some((old, new)) = ids {
                if edit.create_reflog || previous_log.is_some() || should_log(logging, name) {
                    let log_path = join(b"logs", name);
                    create_ref_dirs(root(name), &log_path)?;
                    append_reflog(root(name), &log_path, &reflog_line(*old, *new, log))?;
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
        let fsync_refs = crate::fsx::current_fsync_policy().should_sync(FsyncComponent::Reference);
        for (
            name,
            edit,
            _,
            lock,
            _,
            meta,
            log_lock,
            log_meta,
            parent_anchor,
            leaf,
            log_parent,
            log_leaf,
        ) in staged
        {
            if edit.changes_value() {
                lock.publish_synced()?;
            } else if edit.delete() {
                lock.confirm_ownership()?;
                if meta.is_some() {
                    parent_anchor.unlink(leaf)?;
                    if fsync_refs {
                        parent_anchor.sync_component(FsyncComponent::Reference)?;
                    }
                }
                if let Some(log_lock) = log_lock
                    && log_meta.is_some()
                {
                    log_lock.confirm_ownership()?;
                    let log_anchor =
                        log_parent.ok_or(Error::Injected("missing log parent anchor"))?;
                    log_anchor.unlink(log_leaf)?;
                    if fsync_refs {
                        log_anchor.sync_component(FsyncComponent::Reference)?;
                    }
                }
            } else {
                let _ = name;
            }
        }
        dirs.verify_published_dirs()?;
        Ok(true)
    }

    fn files_ref_lock_timeout(&self) -> Result<Duration, Error> {
        let timeout = match self
            .inner
            .worktree_config()
            .and_then(|config| config.get(b"core", None, b"filesreflocktimeout"))
            .or_else(|| {
                self.inner
                    .config()
                    .get(b"core", None, b"filesreflocktimeout")
            }) {
            Some(entry) => entry
                .value
                .as_deref()
                .and_then(crate::store::config::integer)
                .and_then(|v| i32::try_from(v).ok())
                .filter(|&v| v >= -1)
                .ok_or(crate::store::Error::Malformed("ref lock timeout"))?,
            None => 100,
        };
        Ok(if timeout == -1 {
            Duration::MAX
        } else {
            Duration::from_millis(timeout as u64)
        })
    }
}

fn is_per_worktree_ref(name: &[u8]) -> bool {
    name == HEAD
        || name.starts_with(b"refs/bisect/")
        || name.starts_with(b"refs/worktree/")
        || name.starts_with(b"refs/rewritten/")
}

fn lock_leaf_with_timeout<'a>(
    parent: &'a Anchor,
    leaf: &[u8],
    limit: Duration,
) -> Result<LockFile<'a>, Error> {
    let start = Instant::now();
    let mut delay = Duration::from_millis(1);
    loop {
        match LockFile::acquire_at(parent, leaf, FsyncComponent::Reference) {
            Err(error @ Error::Locked(_)) => {
                let remaining = limit.saturating_sub(start.elapsed());
                if remaining.is_zero() {
                    return Err(error);
                }
                std::thread::sleep(delay.min(remaining));
                delay = (delay * 2).min(Duration::from_millis(32));
            }
            result => return result,
        }
    }
}

/// Uses [`Packed`] for tiny `packed-refs` files and zero-copy [`PackedIndex`]
/// for larger files so bulk `update-ref --stdin` batches avoid per-entry heap
/// allocations and eager hex decoding.
enum PackedStore {
    Small(Packed, Vec<u8>),
    Large(PackedIndex),
}

impl PackedStore {
    const LARGE_THRESHOLD: usize = 4096;

    fn parse(bytes: Vec<u8>, hash: HashKind) -> Result<Self, Error> {
        if bytes.len() <= Self::LARGE_THRESHOLD {
            let raw = bytes.clone();
            Ok(Self::Small(Packed::parse(bytes, hash)?, raw))
        } else {
            Ok(Self::Large(PackedIndex::parse(bytes, hash)?))
        }
    }

    fn raw_bytes(&self) -> &[u8] {
        match self {
            Self::Small(_, raw) => raw,
            Self::Large(index) => &index.bytes,
        }
    }

    fn value(&self, name: &[u8]) -> Option<Oid> {
        match self {
            Self::Small(packed, _) => packed.value(name),
            Self::Large(index) => index.value(name),
        }
    }

    fn first_under(&self, dir: &[u8]) -> Option<&[u8]> {
        match self {
            Self::Small(packed, _) => packed.first_under(dir),
            Self::Large(index) => index.first_under(dir),
        }
    }

    fn without_refs(&self, names: &BTreeSet<&[u8]>) -> Option<Vec<u8>> {
        match self {
            Self::Small(packed, _) => packed.without_refs(names),
            Self::Large(index) => index.without_refs(names),
        }
    }
}

/// Zero-copy sorted index over `packed-refs` bytes with the same validation
/// rules as [`super::branch::Packed::parse`]. Stores only name byte ranges
/// and decodes OIDs lazily on lookup after validating lowercase hex syntax.
struct PackedIndex {
    bytes: Vec<u8>,
    hex_len: usize,
    entries: Vec<Range<usize>>,
}

fn valid_hex_oid(bytes: &[u8], hex_len: usize) -> bool {
    bytes.len() == hex_len && bytes.iter().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

impl PackedIndex {
    fn parse(bytes: Vec<u8>, hash: HashKind) -> Result<Self, Error> {
        let hex_len = hash.byte_len() * 2;
        let mut entries: Vec<Range<usize>> = Vec::with_capacity(bytes.len() / 64);
        let mut peel_allowed = false;
        let mut sorted = true;
        let mut offset = 0usize;
        for raw_line in bytes.split_inclusive(|&b| b == b'\n') {
            let line_start = offset;
            offset += raw_line.len();
            let line = raw_line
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
                if !valid_hex_oid(peeled, hex_len) {
                    parse_oid(hash, peeled)?;
                }
                peel_allowed = false;
                continue;
            }
            let split = if line.get(hex_len) == Some(&b' ') {
                hex_len
            } else {
                line.iter()
                    .position(|&b| b == b' ')
                    .ok_or(WorkflowError::Malformed("packed-refs line"))?
            };
            if !valid_hex_oid(&line[..split], hex_len) {
                parse_oid(hash, &line[..split])?;
            }
            let name = &line[split + 1..];
            validate_refname(name)?;
            let name_range = (line_start + split + 1)..(line_start + line.len());
            if let Some(prev_range) = entries.last() {
                match bytes[prev_range.clone()].cmp(name) {
                    std::cmp::Ordering::Less => {}
                    std::cmp::Ordering::Equal => {
                        return Err(WorkflowError::Malformed("duplicate packed ref").into());
                    }
                    std::cmp::Ordering::Greater => {
                        sorted = false;
                    }
                }
            }
            entries.push(name_range);
            peel_allowed = true;
        }
        if !sorted {
            entries.sort_by(|a, b| bytes[a.clone()].cmp(&bytes[b.clone()]));
            if entries
                .windows(2)
                .any(|w| bytes[w[0].clone()] == bytes[w[1].clone()])
            {
                return Err(WorkflowError::Malformed("duplicate packed ref").into());
            }
        }
        Ok(Self {
            bytes,
            hex_len,
            entries,
        })
    }

    fn value(&self, name: &[u8]) -> Option<Oid> {
        let idx = self
            .entries
            .binary_search_by(|range| self.bytes[range.clone()].cmp(name))
            .ok()?;
        let start = self.entries[idx].start;
        let oid_bytes = &self.bytes[start - self.hex_len - 1..start - 1];
        Oid::from_hex(oid_bytes).ok()
    }

    fn first_under(&self, dir: &[u8]) -> Option<&[u8]> {
        let idx = self
            .entries
            .partition_point(|range| &self.bytes[range.clone()] < dir);
        self.entries
            .get(idx)
            .map(|range| &self.bytes[range.clone()])
            .filter(|name| name.starts_with(dir))
    }

    fn without_refs(&self, names: &BTreeSet<&[u8]>) -> Option<Vec<u8>> {
        if !names.iter().any(|name| self.value(name).is_some()) {
            return None;
        }
        let mut out = Vec::with_capacity(self.bytes.len());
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

enum DirSlot {
    Dir(Anchor, FileId),
    /// Shallowest ancestor path that was absent.
    Absent(Vec<u8>),
    /// Shallowest ancestor path that was a non-directory, and its kind.
    NotDir(Vec<u8>, Kind),
}

struct DirPool<'a> {
    root: &'a Anchor,
    slots: HashMap<Vec<u8>, DirSlot>,
    published_dirs: BTreeSet<Vec<u8>>,
}

impl<'a> DirPool<'a> {
    fn new(root: &'a Anchor) -> Self {
        Self {
            root,
            slots: HashMap::new(),
            published_dirs: BTreeSet::new(),
        }
    }

    fn resolve_dir(&mut self, dir: &[u8]) -> Result<(), Error> {
        if dir.is_empty() || self.slots.contains_key(dir) {
            return Ok(());
        }
        let (parent, leaf) = split_parent(dir);
        if !parent.is_empty() {
            self.resolve_dir(parent)?;
            match self.slots.get(parent) {
                Some(DirSlot::Absent(shallowest)) => {
                    let s = shallowest.clone();
                    self.slots.insert(dir.to_vec(), DirSlot::Absent(s));
                    return Ok(());
                }
                Some(DirSlot::NotDir(obstructor, kind)) => {
                    let o = obstructor.clone();
                    let k = *kind;
                    self.slots.insert(dir.to_vec(), DirSlot::NotDir(o, k));
                    return Ok(());
                }
                Some(DirSlot::Dir(..)) => {}
                None => unreachable!("parent just resolved"),
            }
        }
        let parent_anchor: &Anchor = if parent.is_empty() {
            self.root
        } else {
            match self.slots.get(parent) {
                Some(DirSlot::Dir(anchor, _)) => anchor,
                _ => unreachable!("parent verified as Dir"),
            }
        };
        let slot = match parent_anchor.lstat(leaf)? {
            None => DirSlot::Absent(dir.to_vec()),
            Some(meta) if meta.kind == Kind::Dir => {
                let child = parent_anchor.sub(leaf)?;
                let id = child.id()?;
                DirSlot::Dir(child, id)
            }
            Some(meta) => DirSlot::NotDir(dir.to_vec(), meta.kind),
        };
        self.slots.insert(dir.to_vec(), slot);
        Ok(())
    }

    fn ensure_dir(&mut self, dir: &[u8]) -> Result<(), Error> {
        if dir.is_empty() {
            return Ok(());
        }
        self.resolve_dir(dir)?;
        if !matches!(self.slots.get(dir), Some(DirSlot::Dir(..))) {
            create_ref_dirs(self.root, &join(dir, b"x"))?;
            // Invalidate any cached Absent entries along `dir` and its prefixes.
            for (idx, &b) in dir.iter().enumerate() {
                if b == b'/' {
                    self.slots.remove(&dir[..idx]);
                }
            }
            self.slots.remove(dir);
            self.resolve_dir(dir)?;
        }
        self.published_dirs.insert(dir.to_vec());
        Ok(())
    }

    fn lstat_path(&mut self, path: &[u8]) -> Result<Option<Meta>, Error> {
        let (parent, leaf) = split_parent(path);
        if parent.is_empty() {
            return self.root.lstat(leaf);
        }
        self.resolve_dir(parent)?;
        match self.slots.get(parent) {
            Some(DirSlot::Dir(anchor, _)) => anchor.lstat(leaf),
            Some(DirSlot::Absent(_)) | Some(DirSlot::NotDir(..)) => Ok(None),
            None => unreachable!(),
        }
    }

    fn loose_kind(&mut self, path: &[u8]) -> Result<Option<Kind>, Error> {
        if let Some(slot) = self.slots.get(path) {
            return Ok(match slot {
                DirSlot::Dir(..) => Some(Kind::Dir),
                DirSlot::Absent(_) => None,
                DirSlot::NotDir(obstructor, kind) if obstructor.as_slice() == path => Some(*kind),
                DirSlot::NotDir(..) => None,
            });
        }
        Ok(self.lstat_path(path)?.map(|m| m.kind))
    }

    fn preflight_path(
        &mut self,
        path: &[u8],
        leaf_cache: Option<&mut HashMap<Vec<u8>, Option<Meta>>>,
    ) -> Result<(), Error> {
        let (parent, _) = split_parent(path);
        if !parent.is_empty() {
            self.resolve_dir(parent)?;
            match self.slots.get(parent) {
                Some(DirSlot::Absent(_)) => return Ok(()),
                Some(DirSlot::NotDir(obstructor, _)) => {
                    return Err(WorkflowError::ChangedPath(obstructor.clone()).into());
                }
                Some(DirSlot::Dir(..)) => {}
                None => unreachable!(),
            }
        }
        let meta = if let Some(cache) = leaf_cache {
            if let Some(&cached) = cache.get(path) {
                cached
            } else {
                let m = self.lstat_path(path)?;
                cache.insert(path.to_vec(), m);
                m
            }
        } else {
            self.lstat_path(path)?
        };
        if meta.is_some_and(|m| !matches!(m.kind, Kind::File { .. })) {
            return Err(WorkflowError::ChangedPath(path.to_vec()).into());
        }
        Ok(())
    }

    fn parent_anchor(&self, dir: &[u8]) -> Option<&Anchor> {
        if dir.is_empty() {
            return Some(self.root);
        }
        match self.slots.get(dir) {
            Some(DirSlot::Dir(anchor, _)) => Some(anchor),
            _ => None,
        }
    }

    fn verify_before_publish(&self) -> Result<(), Error> {
        for (path, slot) in &self.slots {
            match slot {
                DirSlot::Dir(_, expected_id) => {
                    let ok = self
                        .root
                        .lstat(path)?
                        .is_some_and(|m| m.kind == Kind::Dir && m.id == *expected_id);
                    if !ok {
                        return Err(Error::Locked(
                            self.root
                                .display_path()
                                .join(String::from_utf8_lossy(path).as_ref()),
                        ));
                    }
                }
                DirSlot::Absent(shallowest) if shallowest == path => {
                    if self.root.lstat(path)?.is_some() {
                        return Err(Error::RefConflict {
                            name: path.clone(),
                            expected: None,
                            actual: None,
                        });
                    }
                }
                DirSlot::Absent(_) | DirSlot::NotDir(..) => {}
            }
        }
        Ok(())
    }

    fn verify_published_dirs(&self) -> Result<(), Error> {
        for path in &self.published_dirs {
            if let Some(DirSlot::Dir(_, expected_id)) = self.slots.get(path) {
                let ok = self
                    .root
                    .lstat(path)?
                    .is_some_and(|m| m.kind == Kind::Dir && m.id == *expected_id);
                if !ok {
                    return Err(Error::Locked(
                        self.root
                            .display_path()
                            .join(String::from_utf8_lossy(path).as_ref()),
                    ));
                }
            }
        }
        Ok(())
    }
}

struct RefDirPools<'a> {
    common: DirPool<'a>,
    git: DirPool<'a>,
}

impl<'a> RefDirPools<'a> {
    fn new(common: &'a Anchor, git: &'a Anchor) -> Self {
        Self {
            common: DirPool::new(common),
            git: DirPool::new(git),
        }
    }

    fn pool(&self, name: &[u8]) -> &DirPool<'a> {
        if is_per_worktree_ref(name) {
            &self.git
        } else {
            &self.common
        }
    }

    fn pool_mut(&mut self, name: &[u8]) -> &mut DirPool<'a> {
        if is_per_worktree_ref(name) {
            &mut self.git
        } else {
            &mut self.common
        }
    }

    fn lstat_cached(
        &mut self,
        name: &[u8],
        cache: &mut HashMap<Vec<u8>, Option<Meta>>,
    ) -> Result<Option<Meta>, Error> {
        if let Some(&meta) = cache.get(name) {
            return Ok(meta);
        }
        let meta = self.pool_mut(name).lstat_path(name)?;
        cache.insert(name.to_vec(), meta);
        Ok(meta)
    }

    fn loose_kind(&mut self, name: &[u8]) -> Result<Option<Kind>, Error> {
        self.pool_mut(name).loose_kind(name)
    }

    fn read_loose_fast(&mut self, name: &[u8], hash: HashKind) -> Result<Option<Loose>, Error> {
        let (parent, leaf) = split_parent(name);
        let pool = self.pool_mut(name);
        if !parent.is_empty() {
            pool.resolve_dir(parent)?;
        }
        match pool.parent_anchor(parent) {
            Some(anchor) => read_loose(anchor, leaf, hash),
            None => Ok(None),
        }
    }

    fn preflight_path(
        &mut self,
        name: &[u8],
        leaf_cache: Option<&mut HashMap<Vec<u8>, Option<Meta>>>,
    ) -> Result<(), Error> {
        self.pool_mut(name).preflight_path(name, leaf_cache)
    }

    fn preflight_log_path(&mut self, name: &[u8]) -> Result<(), Error> {
        let log_path = join(b"logs", name);
        self.pool_mut(name).preflight_path(&log_path, None)
    }

    fn ensure_parent_dir(&mut self, name: &[u8]) -> Result<(), Error> {
        let (parent, _) = split_parent(name);
        self.pool_mut(name).ensure_dir(parent)
    }

    fn resolve_log_parent(&mut self, name: &[u8]) -> Result<(), Error> {
        let log_path = join(b"logs", name);
        let (parent, _) = split_parent(&log_path);
        self.pool_mut(name).resolve_dir(parent)
    }

    fn parent_anchor_and_leaf<'b>(
        &'b self,
        name: &'b [u8],
    ) -> Result<(&'b Anchor, &'b [u8]), Error> {
        let (parent, leaf) = split_parent(name);
        let anchor = self
            .pool(name)
            .parent_anchor(parent)
            .ok_or(Error::Injected("missing ref parent anchor"))?;
        Ok((anchor, leaf))
    }

    fn log_parent_and_leaf<'b>(&'b self, name: &'b [u8]) -> (Option<&'b Anchor>, &'b [u8]) {
        let log_path = join(b"logs", name);
        let (parent, _) = split_parent(&log_path);
        let (_, leaf) = split_parent(name);
        (self.pool(name).parent_anchor(parent), leaf)
    }

    fn verify_before_publish(&self) -> Result<(), Error> {
        self.common.verify_before_publish()?;
        self.git.verify_before_publish()
    }

    fn verify_published_dirs(&self) -> Result<(), Error> {
        self.common.verify_published_dirs()?;
        self.git.verify_published_dirs()
    }
}

fn split_parent(path: &[u8]) -> (&[u8], &[u8]) {
    match path.iter().rposition(|&b| b == b'/') {
        Some(slash) => (&path[..slash], &path[slash + 1..]),
        None => (&[], path),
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
fn check_name_availability<C>(
    names: &[&[u8]],
    ctx: &mut C,
    mut existing: impl FnMut(&mut C, &[u8]) -> Result<Option<bool>, Error>,
    mut child: impl FnMut(&mut C, &[u8]) -> Result<Option<(Vec<u8>, bool)>, Error>,
) -> Result<(), Error> {
    let refused = |conflict| Err(Error::Other(Box::new(RefNameUnavailable { conflict })));
    let names: Vec<&[u8]> = names
        .iter()
        .copied()
        .filter(|name| name.starts_with(b"refs/"))
        .collect();
    for name in &names {
        for parent in name_parents(name) {
            if let Some(loose) = existing(ctx, parent)? {
                return refused(NameConflict::Existing {
                    name: name.to_vec(),
                    existing: parent.to_vec(),
                    loose,
                });
            }
        }
        let dir = [*name, b"/"].concat();
        if let Some((found, loose)) = child(ctx, &dir)? {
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
    mut symbolic: impl FnMut(&[u8]) -> Result<Option<Vec<u8>>, Error>,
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
