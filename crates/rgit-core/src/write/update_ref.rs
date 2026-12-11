//! Batch reference updates. All targets are checked before publication starts.

use std::collections::{BTreeMap, BTreeSet};

use super::{
    LockFile, RefExpectation, RefLog,
    branch::{Packed, boxed, join, preflight_path, read, sync_parent},
    failpoint,
    refs::{Loose, RefAnchors, append_reflog, create_ref_dirs, read_loose, reflog_line},
};
use crate::{
    BStr, Error, ObjectId, ObjectKind, Repository,
    fsx::Anchor,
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
        self.edit_refs_inner(edits, log, None, decide)
    }

    pub(super) fn edit_refs_on_head(
        &self,
        edit: RefEdit,
        log: &RefLog,
        branch: &[u8],
        decide: impl FnOnce() -> Result<bool, Error>,
    ) -> Result<bool, Error> {
        self.edit_refs_inner(&[edit], log, Some(branch), decide)
    }

    fn edit_refs_inner(
        &self,
        edits: &[RefEdit],
        log: &RefLog,
        expected_head: Option<&[u8]>,
        decide: impl FnOnce() -> Result<bool, Error>,
    ) -> Result<bool, Error> {
        let anchors = RefAnchors::open(self)?;
        super::object::check_object_store(&anchors.common)?;
        super::commit::validate_signature(&log.committer)?;
        // Both backends record C Git's one-line form of the message.
        let log = &RefLog {
            committer: log.committer.clone(),
            message: super::refs::normalize_reflog_message(&log.message),
        };
        for edit in edits {
            self.ref_location(&edit.name)?;
            if let RefExpectation::MustEqual(id) = edit.expected
                && id.kind() != self.object_hash()
            {
                return Err(Error::MissingObject(id));
            }
            if let RefAction::Set(id) = edit.action {
                if id.is_null() || id.kind() != self.object_hash() {
                    return Err(Error::MissingObject(id));
                }
                if edit.name == HEAD || edit.name.starts_with(b"refs/heads/") {
                    self.require_kind(&anchors, id, ObjectKind::Commit)?;
                } else {
                    self.require_present(&anchors, id)?;
                }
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
            self.edit_table(&stack, edits, log, logging, expected_head, decide)
        } else {
            self.edit_files(&anchors, edits, log, logging, expected_head, decide)
        }
    }

    fn edit_table(
        &self,
        stack: &Stack,
        edits: &[RefEdit],
        log: &RefLog,
        logging: Option<bool>,
        expected_head: Option<&[u8]>,
        decide: impl FnOnce() -> Result<bool, Error>,
    ) -> Result<bool, Error> {
        let mut existing = BTreeMap::new();
        let mut existing_logs = BTreeSet::new();
        if let Some(snapshot) = stack.snapshot().map_err(boxed)? {
            for entry in snapshot.refs {
                if let Record::Ref { value, .. } = entry.record
                    && value != RefValue::Deletion
                {
                    existing.insert(entry.key, value);
                }
            }
            for entry in snapshot.logs {
                if let Record::Log(Some(_)) = entry.record {
                    let (name, _) = crate::reftable::split_log_key(&entry.key).map_err(boxed)?;
                    existing_logs.insert(name.to_vec());
                }
            }
        }
        let (edits, head_target) = normalize(edits, |name| {
            Ok(match existing.get(name) {
                Some(RefValue::Symbolic(target)) => Some(target.clone()),
                _ => None,
            })
        })?;
        // A pinned HEAD (mailbox replay) must still name the same branch, or
        // still be detached. The table check below verifies HEAD under lock.
        let pinned = expected_head.is_some();
        if expected_head.is_some_and(|name| name != head_target.as_deref().unwrap_or(HEAD)) {
            return Err(Error::UnsupportedCapability(
                "HEAD changed during mailbox replay",
            ));
        }
        let mut changes = Vec::with_capacity(edits.len());
        let mut checks = Vec::new();
        let mut logs = Vec::new();
        let null = ObjectId::null(self.object_hash());
        for (name, edit) in &edits {
            let expected = existing.get(name).cloned();
            let actual = match &expected {
                Some(RefValue::Direct(id) | RefValue::Peeled(id, _)) => {
                    Some(rgit_kernel::oid::Oid::from_bytes(self.object_hash(), id)?.into())
                }
                Some(RefValue::Symbolic(_)) => {
                    return Err(Error::UnsupportedCapability(
                        "symbolic ref changed during preparation",
                    ));
                }
                Some(RefValue::Deletion) | None => None,
            };
            check(name, edit.expected, actual)?;
            let value = match edit.action {
                RefAction::Set(new) => {
                    let db = self.inner.object_database()?;
                    let peeled = db.peel_tags(new.oid())?.0;
                    for log_name in std::iter::once(name.as_slice())
                        .chain((head_target.as_ref() == Some(name)).then_some(HEAD))
                    {
                        if existing_logs.contains(log_name) || should_log(logging, log_name) {
                            let sig = &log.committer;
                            let offset = sig.offset_minutes;
                            logs.push(LogChange {
                                name: log_name.to_vec(),
                                value: Some(LogUpdate {
                                    old: actual.unwrap_or(null).as_bytes().to_vec(),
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
                    if peeled == new.oid() {
                        RefValue::Direct(new.as_bytes().to_vec())
                    } else {
                        RefValue::Peeled(new.as_bytes().to_vec(), peeled.as_bytes().to_vec())
                    }
                }
                RefAction::Delete if name == HEAD => {
                    return Err(Error::UnsupportedCapability("deleting detached HEAD"));
                }
                RefAction::Delete => RefValue::Deletion,
                RefAction::Verify => {
                    checks.push((name.clone(), expected));
                    continue;
                }
            };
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
        edits: &[RefEdit],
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
        let head_lock = LockFile::acquire_at(&anchors.git, HEAD)?;
        let (edits, head_target) = normalize(edits, |name| {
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
        for (name, edit) in &edits {
            preflight_path(root(name), name)?;
            preflight_path(root(name), &join(b"logs", name))?;
            if name == HEAD && matches!(edit.action, RefAction::Delete) {
                return Err(Error::UnsupportedCapability("deleting detached HEAD"));
            }
            if matches!(edit.action, RefAction::Set(_)) {
                self.preflight_ref(anchors, name, false)?;
            }
        }
        let mut packed_lock = LockFile::acquire_at(&anchors.common, PACKED)?;
        let packed = Packed::parse(
            read(&anchors.common, PACKED, 64 * 1024 * 1024)?.unwrap_or_default(),
            hash,
        )?;
        let mut staged = Vec::new();
        let mut head_lock = Some(head_lock);
        let mut deletes = BTreeSet::new();
        for (name, edit) in &edits {
            let anchor = root(name);
            if matches!(edit.action, RefAction::Set(_)) {
                create_ref_dirs(anchor, name)?;
            }
            let lock = if name == HEAD {
                head_lock.take()
            } else if parent_exists(anchor, name)? {
                Some(LockFile::acquire_at(anchor, name)?)
            } else {
                // A missing target still needs a lock for an absence check.
                create_ref_dirs(anchor, name)?;
                Some(LockFile::acquire_at(anchor, name)?)
            };
            let loose = read_loose(anchor, name, hash)?;
            let actual = match loose {
                Some(Loose::Direct(id)) => Some(id),
                None if std::ptr::eq(anchor, &anchors.common) => {
                    packed.value(name).map(ObjectId::from)
                }
                None => None,
                Some(Loose::Symbolic(_)) => {
                    return Err(Error::UnsupportedCapability(
                        "symbolic ref changed during preparation",
                    ));
                }
            };
            check(name, edit.expected, actual)?;
            let mut lock = lock.ok_or(Error::UnsupportedCapability("duplicate HEAD edit"))?;
            if let RefAction::Set(id) = edit.action {
                lock.write_all(format!("{id}\n").as_bytes())?;
                lock.sync_content()?;
            }
            if matches!(edit.action, RefAction::Delete) && std::ptr::eq(anchor, &anchors.common) {
                deletes.insert(name.as_slice());
            }
            let log_path = join(b"logs", name);
            let previous_log = anchor.lstat(&log_path)?;
            let log_lock = if matches!(edit.action, RefAction::Delete) && previous_log.is_some() {
                Some(LockFile::acquire_at(anchor, &log_path)?)
            } else {
                None
            };
            staged.push((
                name,
                edit.action,
                actual,
                lock,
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
        }
        for (name, _, _, lock, meta, log_lock, log_meta) in &staged {
            lock.confirm_ownership()?;
            if let Some(lock) = log_lock {
                lock.confirm_ownership()?;
            }
            if root(name).lstat(name)? != *meta
                || root(name).lstat(&join(b"logs", name))? != *log_meta
            {
                return Err(Error::RefConflict {
                    name: (*name).clone(),
                    expected: None,
                    actual: None,
                });
            }
        }
        for (name, action, old, _, _, _, previous_log) in &staged {
            if let RefAction::Set(id) = action {
                if previous_log.is_some() || should_log(logging, name) {
                    create_ref_dirs(root(name), &join(b"logs", name))?;
                    append_reflog(
                        root(name),
                        &join(b"logs", name),
                        &reflog_line(old.unwrap_or(ObjectId::null(hash)), *id, log),
                    )?;
                }
                if head_target.as_ref() == Some(*name)
                    && (should_log(logging, HEAD) || anchors.git.lstat(b"logs/HEAD")?.is_some())
                {
                    create_ref_dirs(&anchors.git, b"logs/HEAD")?;
                    append_reflog(
                        &anchors.git,
                        b"logs/HEAD",
                        &reflog_line(old.unwrap_or(ObjectId::null(hash)), *id, log),
                    )?;
                }
            }
        }
        if packed_bytes.is_some() {
            packed_lock.publish_synced()?;
        }
        for (name, action, _, lock, meta, log_lock, log_meta) in staged {
            let anchor = root(name);
            match action {
                RefAction::Set(_) => lock.publish_synced()?,
                RefAction::Delete => {
                    lock.confirm_ownership()?;
                    if meta.is_some() {
                        anchor.unlink(name)?;
                        sync_parent(anchor, name)?;
                    }
                    if let Some(log_lock) = log_lock
                        && log_meta.is_some()
                    {
                        log_lock.confirm_ownership()?;
                        let path = join(b"logs", name);
                        anchor.unlink(&path)?;
                        sync_parent(anchor, &path)?;
                    }
                }
                RefAction::Verify => {}
            }
        }
        Ok(true)
    }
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

type NormalizedEdits<'a> = (BTreeMap<Vec<u8>, &'a RefEdit>, Option<Vec<u8>>);

fn normalize(
    edits: &[RefEdit],
    symbolic: impl Fn(&[u8]) -> Result<Option<Vec<u8>>, Error>,
) -> Result<NormalizedEdits<'_>, Error> {
    let head = symbolic(HEAD)?;
    let mut map = BTreeMap::new();
    for edit in edits {
        let mut name = edit.name.clone();
        if name == HEAD
            && let Some(target) = &head
        {
            if !target.starts_with(b"refs/heads/") {
                return Err(Error::UnsupportedCapability(
                    "HEAD outside branch namespace",
                ));
            }
            name.clone_from(target);
        }
        if symbolic(&name)?.is_some() {
            return Err(Error::UnsupportedCapability("symbolic reference target"));
        }
        if map.insert(name.clone(), edit).is_some() {
            return Err(Error::RefConflict {
                name,
                expected: None,
                actual: None,
            });
        }
    }
    Ok((map, head))
}
