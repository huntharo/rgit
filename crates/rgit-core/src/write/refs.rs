//! OWNER: WP2. Compare-and-swap reference publication.
//!
//! Loose references are replaced through `<ref>.lock` and a rename; the value
//! the expectation is compared with is read while that lock is held, from the
//! loose file or, if absent, from `packed-refs`. `packed-refs` is never
//! rewritten here: a new loose file shadows a packed entry, as in C Git.
//! As in C Git, reflog lines are appended (one write + fsync each) while the
//! locks are held, after the compare-and-swap check and before the rename,
//! so concurrent writers log in publication order. An update logged for a
//! ref other than `HEAD` also holds `HEAD.lock` (taken first) so `HEAD`
//! cannot be retargeted while deciding whether its log gets the line. A
//! crash between the append and the rename leaves a reflog line whose new
//! value never became the ref (see docs/decisions/0003).

use std::collections::BTreeMap;
use std::io::{Read, Write};

use rgit_kernel::object::reflog_message_byte;
use rgit_kernel::write_plan::{self, Effect, ObjectAction, Publication};

use crate::store::{
    HashKind,
    refs::{PACKED_REFS_LIMIT, REF_COUNT_LIMIT},
};

use crate::fsx::{Anchor, Kind};
use crate::{BStr, Error, ObjectId, ObjectKind, Repository};

use super::{LockFile, Signature};

/// The Git directory roots a reference operation works in: the per-worktree
/// Git directory (`HEAD`, per-worktree refs and logs) and the common one
/// (shared refs, logs, `packed-refs`, objects). Opened before the first
/// mutation; every path below them is resolved through the handles.
pub(super) struct RefAnchors {
    pub(super) git: Anchor,
    pub(super) common: Anchor,
    objects: std::cell::OnceCell<Anchor>,
    store_checked: std::cell::Cell<bool>,
    pub(super) reader: std::cell::RefCell<super::object::WriteReader>,
}

impl RefAnchors {
    pub(super) fn open(repo: &Repository) -> Result<Self, Error> {
        Ok(Self {
            git: repo.git_dir_anchor()?,
            common: repo.common_anchor()?,
            reader: Default::default(),
            objects: Default::default(),
            store_checked: std::cell::Cell::new(false),
        })
    }

    pub(super) fn check_object_store(&self) -> Result<(), Error> {
        if !self.store_checked.get() {
            super::object::check_object_store(&self.common)?;
            self.store_checked.set(true);
        }
        Ok(())
    }

    pub(super) fn objects(&self) -> Result<&Anchor, Error> {
        if self.objects.get().is_none() {
            let _ = self.objects.set(self.common.sub(b"objects")?);
        }
        self.objects
            .get()
            .ok_or(Error::Injected("missing objects anchor"))
    }

    pub(super) fn of(&self, location: &RefLocation) -> &Anchor {
        if location.shared {
            &self.common
        } else {
            &self.git
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RefExpectation {
    Any,
    MustNotExist,
    MustEqual(ObjectId),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RefLog {
    pub committer: Signature,
    pub message: Vec<u8>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RefUpdate {
    /// Full name, e.g. `refs/heads/main`, or `HEAD` for a detached update.
    pub name: Vec<u8>,
    pub new: ObjectId,
    pub expected: RefExpectation,
    pub log: Option<RefLog>,
}

impl Repository {
    /// Verify `new` exists (and is a commit for `refs/heads/*`), then publish
    /// it only if the current value matches `expected`.
    ///
    /// `HEAD` may be updated only while detached; a symbolic `HEAD` is refused
    /// (update its branch instead). Symbolic or symlinked loose references are
    /// refused. When `log` is given, `HEAD.lock` is held as well (a held
    /// `HEAD.lock` refuses with [`Error::Locked`], as in C Git), and a reflog
    /// line is appended for the reference (and for this worktree's `HEAD`
    /// when, under `HEAD.lock`, it names the reference) as
    /// `core.logAllRefUpdates` dictates, before the rename publishes the
    /// value. See [`ReflogAppendError`], [`RefLoggedNotPublishedError`],
    /// [`RefPublishedUnsyncedError`] and [`RefPublishedUnreachableError`] for
    /// failures around publication.
    pub fn update_ref(&self, update: &RefUpdate) -> Result<(), Error> {
        let _fsync = self.enter_fsync_policy()?;
        let anchors = RefAnchors::open(self)?;
        super::object::check_object_store(&anchors.common)?;
        self.publish_ref(
            &anchors,
            update,
            PublishOptions {
                locked: "ref.locked",
                head_must_name_ref: false,
                objects: &[],
                parent: None,
            },
        )
    }

    /// Execute the kernel's files-ref plan using the held Git directory roots.
    pub(super) fn publish_ref(
        &self,
        anchors: &RefAnchors,
        update: &RefUpdate,
        options: PublishOptions<'_>,
    ) -> Result<(), Error> {
        let location = self.ref_location(&update.name)?;
        self.check_object_id(update.new)?;
        let anchor = anchors.of(&location);
        let hash = self.object_hash();
        let expected = match update.expected {
            RefExpectation::MustEqual(id) => Some(id),
            RefExpectation::Any | RefExpectation::MustNotExist => None,
        };
        let publication = if update.name == b"HEAD" {
            Publication::DetachedHead {
                expected: expected.map(ObjectId::oid),
                new: update.new.oid(),
                log: update.log.is_some(),
            }
        } else {
            Publication::Ref {
                name: &update.name,
                expected: expected.map(ObjectId::oid),
                new: update.new.oid(),
                log: update.log.is_some(),
                require_head_target: options.head_must_name_ref,
            }
        };
        let mut actions = Vec::new();
        let mut payloads = BTreeMap::new();
        for &(id, kind, bytes) in options.objects {
            let oid = id.oid();
            actions.push(ObjectAction::Install(oid));
            payloads.insert(oid, (kind, bytes));
        }
        if let Some(parent) = options.parent {
            actions.push(ObjectAction::Require(parent.oid()));
        }
        let effects = write_plan::plan(true, hash, &actions, publication)?;
        let mut head_lock = None;
        let mut head_names_ref = false;
        let mut lock = None;
        let mut current = None;
        let mut installed = false;
        let mut logged = false;
        let mut reflogs = Vec::new();
        let invalid_plan = || Error::from(rgit_kernel::KernelError::InvalidWritePlan);
        for effect in effects {
            match effect {
                Effect::Preflight => {
                    if let Some(log) = &update.log {
                        super::commit::validate_signature(&log.committer)?;
                    }
                    self.preflight_location(anchors, &location, update.log.is_some())?;
                }
                Effect::InstallObject(oid) => {
                    if !payloads.contains_key(&oid) {
                        return Err(invalid_plan());
                    }
                    if !installed {
                        self.install_prepared(&anchors.common, options.objects.iter().copied())?;
                        installed = true;
                    }
                }
                Effect::RequireDurableObject(oid) => {
                    let id = ObjectId::from(oid);
                    // Install writes/syncs a complete object, including any
                    // already-existing loose copy. Require also handles the
                    // new ref's type and existing objects without payloads.
                    if id == update.new {
                        if update.name == b"HEAD" || update.name.starts_with(b"refs/heads/") {
                            self.require_kind(anchors, id, ObjectKind::Commit)?;
                        } else {
                            self.require_present(anchors, id)?;
                        }
                    }
                    if !payloads.contains_key(&oid) {
                        self.sync_loose_object(anchors, id)?;
                    }
                }
                Effect::AcquireHeadLock => {
                    if !options.objects.is_empty() {
                        super::failpoint("commit.objects-written")?;
                    }
                    create_ref_dirs(anchor, &location.name)?;
                    head_lock = Some(self.inner.lock_ref(&anchors.git, b"HEAD")?);
                }
                Effect::ReadHeadTarget {
                    name,
                    require_match,
                } => {
                    let head = read_loose(&anchors.git, b"HEAD", hash)?;
                    head_names_ref =
                        matches!(&head, Some(Loose::Symbolic(target)) if target == name);
                    if require_match && !head_names_ref {
                        return Err(Error::RefConflict {
                            name: b"HEAD".to_vec(),
                            expected,
                            actual: match head {
                                Some(Loose::Direct(id)) => Some(id),
                                _ => None,
                            },
                        });
                    }
                }
                Effect::AcquireTargetLock(_) => {
                    if head_lock.is_none() {
                        if !options.objects.is_empty() {
                            super::failpoint("commit.objects-written")?;
                        }
                        create_ref_dirs(anchor, &location.name)?;
                    }
                    lock = Some(self.inner.lock_ref(anchor, &location.name)?);
                }
                Effect::CompareUnderLock { expected, .. } => {
                    current = self.ref_value_for_update(anchors, &location)?;
                    if update.expected != RefExpectation::Any
                        && current != expected.map(ObjectId::from)
                    {
                        return Err(Error::RefConflict {
                            name: update.name.clone(),
                            expected: expected.map(ObjectId::from),
                            actual: current,
                        });
                    }
                    if current == Some(update.new) {
                        return Ok(());
                    }
                    super::failpoint(options.locked)?;
                }
                Effect::WriteAndSyncLock { new, .. } => {
                    let lock = lock.as_mut().ok_or_else(invalid_plan)?;
                    let mut content = new.ok_or_else(invalid_plan)?.to_hex()?;
                    content.push(b'\n');
                    lock.write_all(&content)?;
                    lock.sync_content()?;
                }
                Effect::ConfirmLockOwnership(_) => {
                    lock.as_ref()
                        .ok_or_else(invalid_plan)?
                        .confirm_ownership()?;
                    if let Some(head_lock) = &head_lock {
                        head_lock.confirm_ownership()?;
                    }
                }
                Effect::AppendAndSyncReflog { new, .. } => {
                    reflogs = self.reflog_targets(anchors, &location, head_names_ref)?;
                    for (shared, path) in &reflogs {
                        if location.name == b"HEAD" || path != b"logs/HEAD" {
                            self.write_ref_log(
                                anchors,
                                update,
                                (*shared, path),
                                current,
                                ObjectId::from(new),
                                logged,
                            )?;
                            logged = true;
                        }
                    }
                }
                Effect::AppendAndSyncHeadReflogIfMatched { new, .. } => {
                    if let Some((shared, path)) =
                        reflogs.iter().find(|(_, path)| path == b"logs/HEAD")
                    {
                        self.write_ref_log(
                            anchors,
                            update,
                            (*shared, path),
                            current,
                            ObjectId::from(new),
                            logged,
                        )?;
                        logged = true;
                    }
                }
                Effect::RenameOwnedLock(_) => {
                    let guard = || match &head_lock {
                        Some(lock) => lock.confirm_ownership(),
                        None => Ok(()),
                    };
                    if let Err(source) = super::failpoint("ref.logged").and_then(|()| guard()) {
                        return Err(logged_error(update, logged, source));
                    }
                    let lock = lock.take().ok_or_else(invalid_plan)?;
                    // The lock performs rename and directory sync together
                    // and reports which side of publication failed.
                    if let Err(source) = lock.publish_synced() {
                        return Err(match &source {
                            Error::Other(error)
                                if error.is::<super::RenameOutcomeUncertainError>() =>
                            {
                                source
                            }
                            _ if super::lock::after_publication(&source) => {
                                published_after_error(update.name.clone(), logged, source)
                            }
                            _ => logged_error(update, logged, source),
                        });
                    }
                }
                Effect::SyncTargetDirectory(_) => {}
                Effect::ReleaseHeadLock => drop(head_lock.take()),
            }
        }
        Ok(())
    }

    fn ref_value_for_update(
        &self,
        anchors: &RefAnchors,
        location: &RefLocation,
    ) -> Result<Option<ObjectId>, Error> {
        let hash = self.object_hash();
        match read_loose(anchors.of(location), &location.name, hash)? {
            Some(Loose::Direct(id)) => Ok(Some(id)),
            Some(Loose::Symbolic(_)) if location.name == b"HEAD" => {
                Err(Error::UnsupportedCapability(
                    "updating a symbolic HEAD; update the branch it names",
                ))
            }
            Some(Loose::Symbolic(_)) => Err(Error::UnsupportedCapability(
                "updating a symbolic reference",
            )),
            None => {
                self.check_directory_conflicts(anchors, location)?;
                if location.shared {
                    Ok(packed_refs(&anchors.common, hash, &location.name)?
                        .lookup(&location.name)?)
                } else {
                    Ok(None)
                }
            }
        }
    }

    fn write_ref_log(
        &self,
        anchors: &RefAnchors,
        update: &RefUpdate,
        (shared, path): (bool, &[u8]),
        old: Option<ObjectId>,
        new: ObjectId,
        partially_logged: bool,
    ) -> Result<(), Error> {
        let log = update
            .log
            .as_ref()
            .ok_or(rgit_kernel::KernelError::InvalidWritePlan)?;
        let old = old.unwrap_or_else(|| ObjectId::null(self.object_hash()));
        let line = reflog_line(old, new, log);
        let root = if shared {
            &anchors.common
        } else {
            &anchors.git
        };
        append_reflog(root, path, &line).map_err(|source| {
            Error::Other(Box::new(ReflogAppendError {
                reference: update.name.clone(),
                source,
                partially_logged,
            }))
        })
    }

    /// Refusals for publishing `name` that need no object and no lock: name
    /// validity, D/F conflicts, symlinked/special/symbolic loose refs and
    /// unusable reflog paths. Commit runs this before writing any object.
    pub(super) fn preflight_ref(
        &self,
        anchors: &RefAnchors,
        name: &[u8],
        log: bool,
    ) -> Result<(), Error> {
        let location = self.ref_location(name)?;
        self.preflight_location(anchors, &location, log).map(|_| ())
    }

    fn preflight_location(
        &self,
        anchors: &RefAnchors,
        location: &RefLocation,
        log: bool,
    ) -> Result<Vec<(bool, Vec<u8>)>, Error> {
        self.check_directory_conflicts(anchors, location)?;
        match read_loose(anchors.of(location), &location.name, self.object_hash())? {
            Some(Loose::Symbolic(_)) if location.name == b"HEAD" => {
                return Err(Error::UnsupportedCapability(
                    "updating a symbolic HEAD; update the branch it names",
                ));
            }
            Some(Loose::Symbolic(_)) => {
                return Err(Error::UnsupportedCapability(
                    "updating a symbolic reference",
                ));
            }
            _ => {}
        }
        if log {
            // Path validation only; the HEAD decision is repeated under
            // HEAD.lock at publication.
            let head_names_ref = location.name != b"HEAD"
                && matches!(
                    read_loose(&anchors.git, b"HEAD", self.object_hash())?,
                    Some(Loose::Symbolic(target)) if target == location.name
                );
            self.reflog_targets(anchors, location, head_names_ref)
        } else {
            Ok(Vec::new())
        }
    }

    /// Verify and sync the loose copy of `id`, if any, and its directory.
    /// Packed objects are durable already; a symlink or special file is
    /// refused.
    pub(super) fn sync_loose_object(
        &self,
        anchors: &RefAnchors,
        id: ObjectId,
    ) -> Result<(), Error> {
        super::object::existing_loose(anchors.objects()?, &id).map(drop)
    }

    pub(super) fn ref_location(&self, name: &[u8]) -> Result<RefLocation, Error> {
        if !valid_ref_name(name) {
            return Err(Error::InvalidRefName(name.to_vec()));
        }
        Ok(RefLocation {
            name: name.to_vec(),
            shared: !is_per_worktree(name),
        })
    }

    /// Read a reference without locking (for decisions that are re-verified
    /// under a lock, or that only determine reflog destinations).
    pub(super) fn read_ref(
        &self,
        anchors: &RefAnchors,
        name: &[u8],
    ) -> Result<Option<Loose>, Error> {
        let location = self.ref_location(name)?;
        let hash = self.object_hash();
        match read_loose(anchors.of(&location), name, hash)? {
            Some(value) => Ok(Some(value)),
            None if location.shared => Ok(packed_refs(&anchors.common, hash, name)?
                .lookup(name)?
                .map(Loose::Direct)),
            None => Ok(None),
        }
    }

    /// Read a files ref through the appropriate held root, following symbolic refs.
    pub(crate) fn inspection_ref(
        &self,
        git: &Anchor,
        common: &Anchor,
        name: &[u8],
    ) -> Result<Option<ObjectId>, Error> {
        if self.inner.format().reftable {
            return Ok(self.inner.exact_ref_id(name)?.map(Into::into));
        }
        let hash = self.object_hash();
        let mut name = name.to_vec();
        for _ in 0..64 {
            let location = self.ref_location(&name)?;
            let root = if location.shared { common } else { git };
            let value = match read_loose(root, &name, hash) {
                Ok(value) => value,
                Err(Error::AlreadyExists(_)) => None,
                Err(Error::Io(error)) if error.kind() == std::io::ErrorKind::NotADirectory => None,
                Err(error) => return Err(error),
            };
            match value {
                Some(Loose::Direct(id)) => return Ok(Some(id)),
                Some(Loose::Symbolic(target)) => name = target,
                None if location.shared => return packed_refs(common, hash, &name)?.lookup(&name),
                None => return Ok(None),
            }
        }
        Err(Error::PeelLimit)
    }

    pub(crate) fn inspection_revision(
        &self,
        git: &Anchor,
        common: &Anchor,
        revision: &BStr,
    ) -> Result<ObjectId, Error> {
        let bytes: &[u8] = revision.as_ref();
        let hash = self.object_hash();
        if bytes.len() == hash.byte_len() * 2
            && let Ok(id) = rgit_kernel::oid::Oid::from_hex(&bytes.to_ascii_lowercase())
        {
            return Ok(ObjectId::from(id));
        }
        if bytes == b"HEAD" || bytes.starts_with(b"refs/") && valid_ref_name(bytes) {
            return self
                .inspection_ref(git, common, bytes)?
                .ok_or_else(|| corrupt("Missing reference"));
        }
        if !bytes.is_empty() {
            // Simple names can use the already held files-ref roots.
            for prefix in [
                b"refs/".as_slice(),
                b"refs/tags/",
                b"refs/heads/",
                b"refs/remotes/",
            ] {
                let name = [prefix, bytes].concat();
                if valid_ref_name(&name)
                    && let Some(id) = self.inspection_ref(git, common, &name)?
                {
                    return Ok(id);
                }
            }
        }
        self.resolve(revision)
    }

    fn check_object_id(&self, id: ObjectId) -> Result<(), Error> {
        if id.kind() != self.object_hash() {
            return Err(Error::UnsupportedCapability(
                "object ID of a different hash algorithm",
            ));
        }
        if id.is_null() {
            return Err(Error::MissingObject(id));
        }
        Ok(())
    }

    /// `id` exists: a loose copy is found through the objects anchor (no
    /// path lookup); otherwise the packed store is asked, after the anchored
    /// pack check.
    pub(super) fn require_present(&self, anchors: &RefAnchors, id: ObjectId) -> Result<(), Error> {
        let objects = anchors.objects()?;
        let hex = id.to_hex().to_string();
        let loose = format!("{}/{}", &hex[..2], &hex[2..]);
        if matches!(objects.lstat(loose.as_bytes())?, Some(meta) if matches!(meta.kind, Kind::File { .. }))
        {
            return Ok(());
        }
        anchors.check_object_store()?;
        if anchors.reader.borrow_mut().present(&anchors.common, id)? {
            Ok(())
        } else {
            Err(Error::MissingObject(id))
        }
    }

    /// Check the kind and return whether the object was found loose. A loose object's header is read only
    /// through the objects anchor (no-follow, non-blocking).
    pub(super) fn require_kind(
        &self,
        anchors: &RefAnchors,
        id: ObjectId,
        expected: ObjectKind,
    ) -> Result<bool, Error> {
        let loose = super::object::loose_header(anchors.objects()?, &id)?;
        let actual = match loose {
            Some((kind, _)) => kind,
            None => anchors
                .reader
                .borrow_mut()
                .read(&anchors.common, id)?
                .kind
                .into(),
        };
        if actual != expected {
            return Err(Error::UnexpectedKind { expected, actual });
        }
        Ok(loose.is_some())
    }

    /// Refuse a name that would be a directory of, or inside, another ref
    /// (`refs/heads/a` vs `refs/heads/a/b`), loose or packed.
    pub(super) fn check_directory_conflicts(
        &self,
        anchors: &RefAnchors,
        location: &RefLocation,
    ) -> Result<(), Error> {
        if location.name == b"HEAD" {
            return Ok(());
        }
        let anchor = anchors.of(location);
        let name = &location.name;
        let mut prefix_paths = Vec::new();
        for (offset, byte) in name.iter().enumerate().skip(b"refs/".len()) {
            if *byte == b'/' {
                prefix_paths.push(&name[..offset]);
            }
        }
        for prefix in &prefix_paths {
            match anchor.lstat(prefix)? {
                Some(meta) if meta.kind != Kind::Dir => {
                    return Err(Error::AlreadyExists(shown(anchor, prefix)));
                }
                Some(_) => {}
                None => break,
            }
        }
        if let Some(meta) = anchor.lstat(name)?
            && meta.kind == Kind::Dir
        {
            return Err(Error::AlreadyExists(shown(anchor, name)));
        }
        if location.shared {
            let packed = packed_refs(&anchors.common, self.object_hash(), name)?;
            for prefix in &prefix_paths {
                if packed.lookup(prefix)?.is_some() {
                    return Err(Error::AlreadyExists(shown(anchor, prefix)));
                }
            }
            let mut child = name.clone();
            child.push(b'/');
            if let Some(packed_name) = packed.first_under(&child)? {
                return Err(Error::AlreadyExists(shown(anchor, &packed_name)));
            }
        }
        Ok(())
    }

    /// Reflog files to append for an update of `location`, as
    /// `(in the common directory, path below it)`: the reference's own log
    /// and, when `head_names_ref`, this worktree's `HEAD` log.
    fn reflog_targets(
        &self,
        anchors: &RefAnchors,
        location: &RefLocation,
        head_names_ref: bool,
    ) -> Result<Vec<(bool, Vec<u8>)>, Error> {
        let mode = self.log_all_ref_updates()?;
        let mut names = vec![location.name.clone()];
        if location.name != b"HEAD" && head_names_ref {
            names.push(b"HEAD".to_vec());
        }
        let mut paths = Vec::new();
        for name in names {
            let target = self.ref_location(&name)?;
            let anchor = anchors.of(&target);
            let log = [&b"logs/"[..], &name].concat();
            let exists = match anchor.lstat(&log) {
                Ok(Some(meta)) if matches!(meta.kind, Kind::File { .. }) => true,
                Ok(Some(_)) => {
                    return Err(Error::UnsupportedCapability(
                        "reflog path is not a regular file",
                    ));
                }
                Ok(None) => false,
                // A leftover log file where a directory is needed.
                Err(Error::Io(error)) if error.kind() == std::io::ErrorKind::NotADirectory => {
                    return Err(Error::AlreadyExists(shown(anchor, &log)));
                }
                Err(error) => return Err(error),
            };
            let create = mode.creates(&name);
            if exists || create {
                paths.push((target.shared, log));
            }
        }
        Ok(paths)
    }

    /// Remote HEAD follows the same create-versus-append rules as a
    /// direct tracking ref, including existing logs in bare repositories.
    pub(crate) fn tracking_reflog_enabled(&self, name: &[u8]) -> Result<bool, Error> {
        if let Some(stack) = self.inner.transport_reftable()? {
            if self.log_all_ref_updates()?.creates(name) {
                return Ok(true);
            }
            return match stack.snapshot().map_err(super::branch::boxed)? {
                Some(table) => table_has_log(&table.logs, name),
                None => Ok(false),
            };
        }
        let anchors = RefAnchors::open(self)?;
        Ok(!self
            .reflog_targets(&anchors, &self.ref_location(name)?, false)?
            .is_empty())
    }

    fn log_all_ref_updates(&self) -> Result<LogMode, Error> {
        match self.config_bool("core.logAllRefUpdates") {
            Ok(Some(true)) => Ok(LogMode::Normal),
            Ok(Some(false)) => Ok(LogMode::Never),
            Ok(None) if self.is_bare() => Ok(LogMode::Never),
            Ok(None) => Ok(LogMode::Normal),
            Err(error) => match self.config_value("core.logAllRefUpdates") {
                Some(value) if value.eq_ignore_ascii_case(b"always") => Ok(LogMode::Always),
                _ => Err(error),
            },
        }
    }
}

/// How `publish_ref` is driven by its caller.
#[derive(Debug, Clone, Copy)]
pub(super) struct PublishOptions<'a> {
    /// Failpoint hit with the locks held and the expectation verified.
    pub(super) locked: &'static str,
    /// Commit on a branch: `HEAD` must still name the ref under `HEAD.lock`.
    pub(super) head_must_name_ref: bool,
    pub(super) objects: &'a [(ObjectId, ObjectKind, &'a [u8])],
    pub(super) parent: Option<ObjectId>,
}

#[derive(Debug, Clone, Copy)]
enum LogMode {
    Never,
    Normal,
    Always,
}

impl LogMode {
    /// Whether an update creates a missing reflog for `name`.
    fn creates(self, name: &[u8]) -> bool {
        match self {
            Self::Always => true,
            Self::Normal => {
                name == b"HEAD"
                    || name.starts_with(b"refs/heads/")
                    || name.starts_with(b"refs/remotes/")
                    || name.starts_with(b"refs/notes/")
            }
            Self::Never => false,
        }
    }
}

/// Reflog identity and per-reference messages for a transport transaction.
#[derive(Debug, Clone)]
pub(crate) struct TransportLog {
    pub(crate) committer: Signature,
    pub(crate) messages: BTreeMap<Vec<u8>, Vec<u8>>,
}

fn table_has_log(logs: &[crate::reftable::Entry], name: &[u8]) -> Result<bool, Error> {
    let start = logs.partition_point(|entry| entry.key.as_slice() < name);
    for entry in &logs[start..] {
        let (candidate, _) =
            crate::reftable::split_log_key(&entry.key).map_err(super::branch::boxed)?;
        if candidate != name {
            break;
        }
        if matches!(entry.record, crate::reftable::Record::Log(Some(_))) {
            return Ok(true);
        }
    }
    Ok(false)
}

pub(super) struct RefLocation {
    /// Full name, which is also its path below its Git directory.
    name: Vec<u8>,
    /// In the common Git directory (otherwise the per-worktree one).
    pub(super) shared: bool,
}

/// Diagnostic path for errors only; never used for I/O.
fn shown(anchor: &Anchor, rel: &[u8]) -> std::path::PathBuf {
    anchor
        .display_path()
        .join(String::from_utf8_lossy(rel).as_ref())
}

/// A loose reference's value as stored.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum Loose {
    Direct(ObjectId),
    Symbolic(Vec<u8>),
}

struct PackedRefs(super::update_ref::PackedStore);

impl PackedRefs {
    fn lookup(&self, name: &[u8]) -> Result<Option<ObjectId>, Error> {
        Ok(self.0.value(name)?.map(ObjectId::from))
    }

    fn first_under(&self, dir: &[u8]) -> Result<Option<Vec<u8>>, Error> {
        self.0.first_under(dir)
    }
}

/// Like C Git's `is_per_worktree_ref` for the names this module accepts.
fn is_per_worktree(name: &[u8]) -> bool {
    name == b"HEAD"
        || name.starts_with(b"refs/bisect/")
        || name.starts_with(b"refs/worktree/")
        || name.starts_with(b"refs/rewritten/")
}

/// Read the loose ref `rel` below `anchor`. Absence is `None`; a directory is
/// a D/F conflict; symlinks and special files are refused.
pub(super) fn read_loose(
    anchor: &Anchor,
    rel: &[u8],
    hash: HashKind,
) -> Result<Option<Loose>, Error> {
    read_loose_with_meta(anchor, rel, hash).map(|(loose, _)| loose)
}

/// Read the loose ref `rel` below `anchor` along with its `lstat` metadata.
/// Absence is `(None, None)`; a directory is a D/F conflict; symlinks and
/// special files are refused.
pub(super) fn read_loose_with_meta(
    anchor: &Anchor,
    rel: &[u8],
    hash: HashKind,
) -> Result<(Option<Loose>, Option<crate::fsx::Meta>), Error> {
    let meta = match anchor.lstat(rel)? {
        None => return Ok((None, None)),
        Some(meta) if meta.kind == Kind::Dir => {
            return Err(Error::AlreadyExists(shown(anchor, rel)));
        }
        Some(meta) if !matches!(meta.kind, Kind::File { .. }) => {
            return Err(Error::UnsupportedCapability(
                "symlink or special reference file",
            ));
        }
        Some(meta) => meta,
    };
    let (mut file, _) = anchor.open_read(rel)?;
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes)?;
    let loose = parse_loose(&bytes, hash).ok_or_else(|| corrupt("Malformed loose reference"))?;
    Ok((Some(loose), Some(meta)))
}

/// Validate apparent misses before a write can rely on them.
fn packed_refs(common: &Anchor, hash: HashKind, name: &[u8]) -> Result<PackedRefs, Error> {
    Ok(PackedRefs(super::update_ref::PackedStore::for_edits(
        common,
        hash,
        std::iter::once(name),
    )?))
}

fn valid_ref_name(name: &[u8]) -> bool {
    name == b"HEAD"
        || name.starts_with(b"refs/")
            && rgit_kernel::refname::validate_refname(name).is_ok()
            && rgit_kernel::path::validate_path(name).is_ok()
            && crate::inspection::validate_path(name).is_ok()
}

fn parse_loose(bytes: &[u8], hash: HashKind) -> Option<Loose> {
    if let Some(rest) = bytes.strip_prefix(b"ref:") {
        let target = rest.trim_ascii();
        return valid_ref_name(target).then(|| Loose::Symbolic(target.to_vec()));
    }
    let hex_len = hash.byte_len() * 2;
    let hex = bytes.get(..hex_len)?;
    if !bytes[hex_len..]
        .first()
        .is_none_or(|byte| byte.is_ascii_whitespace())
    {
        return None;
    }
    rgit_kernel::oid::Oid::from_hex(&hex.to_ascii_lowercase())
        .ok()
        .map(ObjectId::from)
        .map(Loose::Direct)
}

pub(super) fn corrupt(message: &'static str) -> Error {
    crate::inspection::store_corrupt(message)
}

/// Create the missing parent directories of `rel` below `anchor`, making
/// each new entry durable. A non-directory or symlink in the way is a D/F
/// conflict; nothing is created through a symlinked component.
pub(super) fn create_ref_dirs(anchor: &Anchor, rel: &[u8]) -> Result<(), Error> {
    super::failpoint("refs.before-dir")?;
    let Some(slash) = rel.iter().rposition(|byte| *byte == b'/') else {
        return Ok(());
    };
    let parent = &rel[..slash];
    for (offset, byte) in parent.iter().enumerate().chain([(parent.len(), &b'/')]) {
        if *byte != b'/' {
            continue;
        }
        let directory = &parent[..offset];
        match anchor.mkdir(directory) {
            Ok(true) => sync_parent_dir(anchor, directory)?,
            Ok(false) => {}
            Err(Error::AlreadyExists(_)) => {
                return Err(Error::AlreadyExists(shown(anchor, directory)));
            }
            Err(error) => return Err(error),
        }
    }
    Ok(())
}

/// Sync the directory containing `rel` (below `anchor`).
fn sync_parent_dir(anchor: &Anchor, rel: &[u8]) -> Result<(), Error> {
    let component = if anchor.root() == crate::fsx::Root::Worktree {
        crate::fsx::FsyncComponent::Worktree
    } else {
        crate::fsx::FsyncComponent::Reference
    };
    if !crate::fsx::current_fsync_policy().should_sync(component) {
        return Ok(());
    }
    match rel.iter().rposition(|byte| *byte == b'/') {
        Some(slash) => anchor.sub(&rel[..slash])?.sync_component(component),
        None => anchor.sync_component(component),
    }
}

/// `<name> <<email>> <seconds> <±hhmm>`, as in commit headers and reflogs.
pub(super) fn format_signature(signature: &Signature) -> Vec<u8> {
    let mut out = Vec::new();
    out.extend_from_slice(&signature.name);
    out.extend_from_slice(b" <");
    out.extend_from_slice(&signature.email);
    out.extend_from_slice(b"> ");
    let sign = if signature.offset_minutes < 0 {
        '-'
    } else {
        '+'
    };
    let offset = signature.offset_minutes.unsigned_abs();
    out.extend_from_slice(
        format!(
            "{} {sign}{:02}{:02}",
            signature.seconds,
            offset / 60,
            offset % 60
        )
        .as_bytes(),
    );
    out
}

/// C Git's one-line reflog message: the message is cut at NUL, runs of
/// space, tab, line feed and carriage return collapse to one space, and
/// leading and trailing runs are dropped. Every other byte is kept verbatim.
pub(super) fn normalize_reflog_message(raw: &[u8]) -> Vec<u8> {
    let mut message = Vec::new();
    let mut was_space = true;
    for &byte in raw.iter().take_while(|&&byte| byte != 0) {
        let space = !reflog_message_byte(byte);
        if was_space && space {
            continue;
        }
        was_space = space;
        message.push(if space { b' ' } else { byte });
    }
    while message.last() == Some(&b' ') {
        message.pop();
    }
    message
}

/// C Git's files-backend reflog line with a normalized message.
pub(super) fn reflog_line(old: ObjectId, new: ObjectId, log: &RefLog) -> Vec<u8> {
    let mut line = format!("{} {} ", old.to_hex(), new.to_hex()).into_bytes();
    line.extend_from_slice(&format_signature(&log.committer));
    let message = normalize_reflog_message(&log.message);
    if !message.is_empty() {
        line.push(b'\t');
        line.extend_from_slice(&message);
    }
    line.push(b'\n');
    line
}

/// Append `line` to the reflog `rel` below the Git directory `anchor`,
/// creating its directories and the file as needed (never through a
/// symlink, never blocking on a FIFO).
pub(super) fn append_reflog(anchor: &Anchor, rel: &[u8], line: &[u8]) -> std::io::Result<()> {
    let io = |error: Error| match error {
        Error::Io(error) => error,
        other => std::io::Error::other(other),
    };
    create_ref_dirs(anchor, rel).map_err(io)?;
    let (mut file, created) = anchor.open_append(rel, 0o666).map_err(io)?;
    // One write call so concurrent appenders do not interleave within a line.
    file.write_all(line)?;
    // The reference lock's publication flushes the drive before its rename.
    crate::fsx::write_through(&file, crate::fsx::FsyncComponent::Reference).map_err(io)?;
    if created {
        sync_parent_dir(anchor, rel).map_err(io)?;
    }
    Ok(())
}

fn logged_error(update: &RefUpdate, logged: bool, source: Error) -> Error {
    if logged {
        Error::Other(Box::new(RefLoggedNotPublishedError {
            reference: update.name.clone(),
            source,
        }))
    } else {
        source
    }
}

fn published_after_error(reference: Vec<u8>, logged: bool, source: Error) -> Error {
    let Error::Other(error) = &source else {
        return source;
    };
    if error.is::<super::LockPublishedUnsyncedError>() {
        Error::Other(Box::new(RefPublishedUnsyncedError { reference, source }))
    } else if error.is::<super::LockPublishedUnreachableError>() {
        Error::Other(Box::new(RefPublishedUnreachableError {
            reference,
            logged,
            source,
        }))
    } else {
        source
    }
}

/// The reference WAS updated (renamed into place), but a step after the
/// rename failed (syncing its directory), so its durability across a crash is
/// unknown. Its reflogs had already been appended. Returned inside
/// [`Error::Other`].
#[derive(Debug)]
pub struct RefPublishedUnsyncedError {
    reference: Vec<u8>,
    source: Error,
}

impl RefPublishedUnsyncedError {
    /// The reference that now holds the new value.
    pub fn reference(&self) -> &[u8] {
        &self.reference
    }
}

impl std::fmt::Display for RefPublishedUnsyncedError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "reference {:?} was updated, but a step after publishing it failed ({}); its \
             durability is unknown",
            BStr::new(&self.reference),
            self.source
        )
    }
}

impl std::error::Error for RefPublishedUnsyncedError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(&self.source)
    }
}

/// The reference's lock WAS renamed over it inside the directory held since
/// the lock was taken, but afterwards the reference's name no longer reaches
/// the published file (the directory was moved or replaced). A reference
/// replaced by a later writer is not this error. The state is uncertain, never "not updated", and
/// nothing is rolled back. If `logged()`, its reflogs record the update.
/// Returned inside [`Error::Other`].
#[derive(Debug)]
pub struct RefPublishedUnreachableError {
    reference: Vec<u8>,
    logged: bool,
    source: Error,
}

impl RefPublishedUnreachableError {
    /// The reference whose new value was published.
    pub fn reference(&self) -> &[u8] {
        &self.reference
    }

    /// Whether reflog lines recording the update were appended.
    pub fn logged(&self) -> bool {
        self.logged
    }
}

impl std::fmt::Display for RefPublishedUnreachableError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "the update of reference {:?} was published{}, but it may not be visible at \
             that name: the name no longer reaches the published file ({}); the state is \
             uncertain",
            BStr::new(&self.reference),
            if self.logged {
                " and its reflog records the update"
            } else {
                ""
            },
            self.source
        )
    }
}

impl std::error::Error for RefPublishedUnreachableError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(&self.source)
    }
}

/// Appending a reflog line failed before publication: the reference was NOT
/// updated. If `partially_logged()`, an earlier log of the same update (the
/// reference's own, before `HEAD`'s) already gained a line whose new value
/// never became the reference. Returned inside [`Error::Other`].
#[derive(Debug)]
pub struct ReflogAppendError {
    reference: Vec<u8>,
    source: std::io::Error,
    partially_logged: bool,
}

impl ReflogAppendError {
    /// The reference that was left unchanged.
    pub fn reference(&self) -> &[u8] {
        &self.reference
    }

    /// Whether another reflog of this update was already appended.
    pub fn partially_logged(&self) -> bool {
        self.partially_logged
    }
}

impl std::fmt::Display for ReflogAppendError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "appending the reflog for {:?} failed ({}); the reference was not updated",
            BStr::new(&self.reference),
            self.source
        )
    }
}

impl std::error::Error for ReflogAppendError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(&self.source)
    }
}

/// The reflog lines were appended, but publishing the reference (the rename
/// of its lock) then failed: the reference was NOT updated and its reflog
/// has a line whose new value never became the reference (as after a crash
/// at the same point in C Git). Returned inside [`Error::Other`].
#[derive(Debug)]
pub struct RefLoggedNotPublishedError {
    reference: Vec<u8>,
    source: Error,
}

impl RefLoggedNotPublishedError {
    /// The reference that was left unchanged.
    pub fn reference(&self) -> &[u8] {
        &self.reference
    }
}

impl std::fmt::Display for RefLoggedNotPublishedError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "reference {:?} was not updated ({}), but its reflog already records the update",
            BStr::new(&self.reference),
            self.source
        )
    }
}

impl std::error::Error for RefLoggedNotPublishedError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(&self.source)
    }
}

impl Repository {
    /// Protect expected ref values and publish transfer prerequisites before refs.
    pub(crate) fn publish_transport_refs(
        &self,
        edits: &[super::RefEdit],
        protect_head: bool,
        publish_objects: impl FnOnce() -> Result<(), crate::transport::Error>,
    ) -> Result<(), crate::transport::Error> {
        self.publish_transport_refs_logged(edits, protect_head, None, publish_objects)
    }

    /// [`Self::publish_transport_refs`] that also records one reflog line for
    /// each set edit named in `log`, subject to `core.logAllRefUpdates`. Files
    /// refs append each line under the held reference lock after the objects
    /// are visible and before that reference is renamed. Reftable writes the
    /// log records in the same table as the refs.
    pub(crate) fn publish_transport_refs_logged(
        &self,
        edits: &[super::RefEdit],
        protect_head: bool,
        transport_log: Option<&TransportLog>,
        publish_objects: impl FnOnce() -> Result<(), crate::transport::Error>,
    ) -> Result<(), crate::transport::Error> {
        use super::RefAction;
        use crate::transport::Error as TransportError;

        if edits.is_empty() {
            return publish_objects();
        }
        let message = |edit: &super::RefEdit| {
            transport_log.and_then(|log| {
                matches!(edit.action, RefAction::Set(_))
                    .then(|| log.messages.get(&edit.name))
                    .flatten()
            })
        };
        let protect = |head: Option<&[u8]>| -> Result<(), TransportError> {
            if let Some(branch) = head
                && edits.iter().any(|edit| {
                    protect_head
                        && edit.name == branch
                        && (!self.is_bare() || matches!(edit.action, RefAction::Delete))
                })
            {
                return Err(TransportError::Protocol(
                    "push would change the checked-out branch",
                ));
            }
            Ok(())
        };
        let reftable = self.inner.transport_reftable()?;
        let mut previous: Option<&[u8]> = None;
        let mut log_paths = BTreeMap::new();
        let mut common_anchors = None;
        for edit in edits {
            let name = edit.name.as_slice();
            if previous.is_some_and(|old| old >= name)
                || !name.starts_with(b"refs/")
                || is_per_worktree(name)
                || matches!(edit.expected, RefExpectation::Any)
            {
                return Err(TransportError::Protocol(
                    "invalid transport ref transaction",
                ));
            }
            previous = Some(name);
            let location = self.ref_location(name)?;
            if let RefAction::Set(id) = edit.action {
                self.check_object_id(id)?;
            }
            if message(edit).is_some() && reftable.is_none() {
                let anchors = match &common_anchors {
                    Some(anchors) => anchors,
                    None => common_anchors.insert(RefAnchors::open(self)?),
                };
                let targets = self.reflog_targets(anchors, &location, false)?;
                for (shared, path) in &targets {
                    let root = if *shared {
                        &anchors.common
                    } else {
                        &anchors.git
                    };
                    super::branch::preflight_path(root, path)?;
                }
                log_paths.insert(name.to_vec(), targets);
            }
        }
        let expected_id = |expected| match expected {
            RefExpectation::MustEqual(id) => Some(id),
            RefExpectation::MustNotExist | RefExpectation::Any => None,
        };
        let conflict = |edit: &super::RefEdit, actual| Error::RefConflict {
            name: edit.name.clone(),
            expected: expected_id(edit.expected),
            actual,
        };
        if let Some(stack) = reftable {
            use crate::reftable::{Change, Record, RefValue};
            let mut refs = BTreeMap::new();
            let mut table_logs = Vec::new();
            let log_mode = if transport_log.is_some() {
                self.log_all_ref_updates()?
            } else {
                LogMode::Never
            };
            let mut logs = Vec::new();
            if let Some(table) = stack.snapshot().map_err(super::branch::boxed)? {
                if transport_log.is_some() {
                    table_logs = table.logs;
                }
                for entry in table.refs {
                    if let Record::Ref { value, .. } = entry.record
                        && value != RefValue::Deletion
                    {
                        refs.insert(entry.key, value);
                    }
                }
            }
            let head = refs.get(b"HEAD".as_slice());
            protect(head.and_then(|value| match value {
                RefValue::Symbolic(target) => Some(target.as_slice()),
                RefValue::Deletion | RefValue::Direct(_) | RefValue::Peeled(..) => None,
            }))?;
            let checks: Vec<_> = protect_head
                .then(|| (b"HEAD".to_vec(), head.cloned()))
                .into_iter()
                .collect();
            let mut changes = Vec::new();
            for edit in edits {
                let expected = refs.remove(&edit.name);
                let actual = match &expected {
                    Some(RefValue::Direct(id) | RefValue::Peeled(id, _)) => Some(
                        rgit_kernel::oid::Oid::from_bytes(self.object_hash(), id)
                            .map_err(Error::from)?
                            .into(),
                    ),
                    Some(RefValue::Symbolic(_)) => {
                        return Err(TransportError::Protocol("symbolic transport destination"));
                    }
                    Some(RefValue::Deletion) | None => None,
                };
                if actual != expected_id(edit.expected) {
                    return Err(conflict(edit, actual).into());
                }
                let value = match edit.action {
                    RefAction::Set(id) => RefValue::Direct(id.as_bytes().to_vec()),
                    RefAction::Delete => RefValue::Deletion,
                    RefAction::Verify => {
                        return Err(TransportError::Protocol("unexpected transport verify"));
                    }
                };
                if let (Some(log), Some(text), RefAction::Set(new)) =
                    (transport_log, message(edit), edit.action)
                    && (log_mode.creates(&edit.name) || table_has_log(&table_logs, &edit.name)?)
                {
                    let committer = &log.committer;
                    let offset = committer.offset_minutes;
                    logs.push(crate::reftable::LogChange {
                        name: edit.name.clone(),
                        value: Some(crate::reftable::LogUpdate {
                            old: actual
                                .unwrap_or_else(|| ObjectId::null(self.object_hash()))
                                .as_bytes()
                                .to_vec(),
                            new: new.as_bytes().to_vec(),
                            name: committer.name.clone(),
                            email: committer.email.clone(),
                            seconds: u64::try_from(committer.seconds).map_err(|_| {
                                Error::UnsupportedCapability("negative reflog time")
                            })?,
                            offset_hhmm: (offset / 60 * 100 + offset % 60) as i16,
                            message: text.clone(),
                        }),
                    });
                }
                changes.push(Change {
                    name: edit.name.clone(),
                    expected,
                    value,
                });
            }
            let mut prerequisite_error = None;
            let publication = stack.update_scripting(
                &changes,
                &logs,
                &checks,
                self.inner.settings().ignore_case,
                || {
                    let result = super::failpoint("transport.refs-locked")
                        .map_err(TransportError::from)
                        .and_then(|()| publish_objects());
                    if let Err(error) = result {
                        prerequisite_error = Some(error);
                        return Err(crate::reftable::Error::Filesystem(
                            Error::UnsupportedCapability("failed to publish transfer prerequisite"),
                        ));
                    }
                    Ok(())
                },
            );
            if let Some(error) = prerequisite_error {
                return Err(error);
            }
            publication.map_err(super::branch::boxed)?;
            return Ok(());
        }
        // Use the same old-value preparation and single-rename commit as
        // atomic receive-pack. Keep small transactions and local branches
        // on their existing path.
        if edits.len() >= 32
            && edits.iter().all(|edit| {
                matches!(edit.action, RefAction::Set(_))
                    && (edit.name.starts_with(b"refs/remotes/")
                        || edit.name.starts_with(b"refs/tags/"))
            })
        {
            return self.publish_packed_transaction(edits, publish_objects, || {
                let Some(log) = transport_log else {
                    return Ok(());
                };
                let anchor = self.inner.shared();
                let mut directories = std::collections::BTreeSet::new();
                for chunk in edits.chunks(32) {
                    let mut files = Vec::new();
                    for edit in chunk {
                        let (Some(text), Some(targets), RefAction::Set(new)) =
                            (message(edit), log_paths.get(&edit.name), edit.action)
                        else {
                            continue;
                        };
                        let old = expected_id(edit.expected)
                            .unwrap_or_else(|| ObjectId::null(self.object_hash()));
                        let line = reflog_line(
                            old,
                            new,
                            &RefLog {
                                committer: log.committer.clone(),
                                message: text.clone(),
                            },
                        );
                        for (_, path) in targets {
                            create_ref_dirs(anchor, path)?;
                            let (mut file, created) = anchor.open_append(path, 0o666)?;
                            file.write_all(&line)?;
                            files.push(file);
                            if created && let Some(end) = path.iter().rposition(|&b| b == b'/') {
                                directories.insert(&path[..end]);
                            }
                        }
                    }
                    sync_log_batch(&files)?;
                }
                if crate::fsx::current_fsync_policy()
                    .should_sync(crate::fsx::FsyncComponent::Reference)
                {
                    for dir in directories {
                        anchor
                            .sub(dir)?
                            .sync_component(crate::fsx::FsyncComponent::Reference)?;
                    }
                }
                super::failpoint("transport.ref-logged")?;
                Ok(())
            });
        }
        let git = self.inner.git_anchor();
        let anchor = self.inner.shared();
        let mut created = Vec::new();
        let operation = (|| {
            let head_lock = protect_head
                .then(|| self.inner.lock_ref(git, b"HEAD"))
                .transpose()?;
            if head_lock.is_some() {
                let target = read_loose(git, b"HEAD", self.object_hash())?;
                protect(match &target {
                    Some(Loose::Symbolic(target)) => Some(target),
                    _ => None,
                })?;
            }
            let mut packed_lock = self.inner.lock_ref(anchor, b"packed-refs")?;
            let hash = self.object_hash();
            let packed = super::update_ref::PackedStore::for_edits(
                anchor,
                hash,
                edits.iter().map(|e| e.name.as_slice()),
            )?;
            let mut staged = Vec::with_capacity(edits.len());
            let mut deletes = std::collections::BTreeSet::new();
            for edit in edits {
                let name = edit.name.as_slice();
                for (index, &byte) in name.iter().enumerate() {
                    if byte == b'/' && anchor.mkdir(&name[..index])? {
                        let dir = name[..index].to_vec();
                        let identity = anchor.sub(&dir)?.id()?;
                        sync_parent_dir(anchor, &dir)?;
                        created.push((dir, identity));
                    }
                }
                let mut lock = self.inner.lock_ref(anchor, name)?;
                let actual = match read_loose(anchor, name, hash)? {
                    Some(Loose::Direct(id)) => Some(id),
                    Some(Loose::Symbolic(_)) => {
                        return Err(TransportError::Protocol("symbolic transport destination"));
                    }
                    None => packed.value(name)?.map(ObjectId::from),
                };
                if actual != expected_id(edit.expected) {
                    return Err(conflict(edit, actual).into());
                }
                let log = [b"logs/", name].concat();
                let log_meta = if matches!(edit.action, RefAction::Delete) {
                    anchor.lstat(&log)?
                } else {
                    None
                };
                let log_lock = match edit.action {
                    RefAction::Set(id) => {
                        lock.write_all(format!("{id}\n").as_bytes())?;
                        lock.sync_content()?;
                        None
                    }
                    RefAction::Delete => {
                        deletes.insert(name);
                        if log_meta.is_some() {
                            super::branch::preflight_path(anchor, &log)?;
                            Some(LockFile::acquire_ref(
                                anchor,
                                &log,
                                self.inner.files_ref_timeout()?,
                            )?)
                        } else {
                            None
                        }
                    }
                    RefAction::Verify => {
                        return Err(TransportError::Protocol("unexpected transport verify"));
                    }
                };
                staged.push((edit, lock, anchor.lstat(name)?, log, log_meta, log_lock));
            }
            let packed_rewrite = packed.write_without_refs(&deletes, &mut packed_lock)?;
            if packed_rewrite.is_some() {
                packed_lock.sync_content()?;
            }
            packed_lock.confirm_ownership()?;
            if let Some(lock) = &head_lock {
                lock.confirm_ownership()?;
            }
            for (_, lock, _, _, _, log_lock) in &staged {
                lock.confirm_ownership()?;
                if let Some(lock) = log_lock {
                    lock.confirm_ownership()?;
                }
            }
            super::failpoint("transport.refs-locked")?;
            publish_objects()?;
            packed_lock.confirm_ownership()?;
            if !packed.is_unchanged(anchor, packed_rewrite.as_ref())? {
                return Err(TransportError::Protocol(
                    "packed-refs changed during transport",
                ));
            }
            if packed_rewrite.is_some() {
                packed_lock.publish_synced()?;
            }
            for (edit, lock, original, log, log_meta, log_lock) in staged {
                if let RefAction::Set(new) = edit.action {
                    if let (Some(transport_log), Some(text), Some(targets)) =
                        (transport_log, message(edit), log_paths.get(&edit.name))
                    {
                        let old = match edit.expected {
                            RefExpectation::MustEqual(old) => old,
                            RefExpectation::Any | RefExpectation::MustNotExist => {
                                ObjectId::null(self.object_hash())
                            }
                        };
                        let line = reflog_line(
                            old,
                            new,
                            &RefLog {
                                committer: transport_log.committer.clone(),
                                message: text.clone(),
                            },
                        );
                        lock.confirm_ownership()?;
                        for (shared, path) in targets {
                            let root = if *shared { anchor } else { git };
                            append_reflog(root, path, &line).map_err(Error::from)?;
                        }
                        super::failpoint("transport.ref-logged")?;
                    }
                    lock.publish_synced()?;
                    continue;
                }
                lock.confirm_ownership()?;
                if anchor.lstat(&edit.name)? != original {
                    return Err(conflict(edit, None).into());
                }
                if original.is_some() {
                    anchor.unlink(&edit.name)?;
                    sync_parent_dir(anchor, &edit.name)?;
                }
                if let Some(log_lock) = log_lock {
                    log_lock.confirm_ownership()?;
                    if anchor.lstat(&log)? != log_meta {
                        return Err(conflict(edit, None).into());
                    }
                    anchor.unlink(&log)?;
                    sync_parent_dir(anchor, &log)?;
                }
            }
            Ok(())
        })();
        if operation.is_err() {
            for (dir, identity) in created.into_iter().rev() {
                if anchor
                    .lstat(&dir)
                    .is_ok_and(|meta| meta.is_some_and(|meta| meta.id == identity))
                {
                    let _ = anchor.rmdir(&dir);
                }
            }
        }
        operation
    }
}

impl Repository {
    /// Publish an entire batch through one reftable or packed-refs replacement.
    /// In the files backend, first preserve the current logical values in
    /// packed-refs before removing any loose destinations that shadow them.
    pub(crate) fn publish_server_atomic_refs(
        &self,
        edits: &[super::RefEdit],
        publish_objects: impl FnOnce() -> Result<(), crate::transport::Error>,
    ) -> Result<(), crate::transport::Error> {
        if edits.len() <= 1 || self.inner.transport_reftable()?.is_some() {
            return self.publish_transport_refs(edits, true, publish_objects);
        }
        self.publish_packed_transaction(edits, publish_objects, || Ok(()))
    }

    fn publish_packed_transaction(
        &self,
        edits: &[super::RefEdit],
        publish_objects: impl FnOnce() -> Result<(), crate::transport::Error>,
        publish_logs: impl FnOnce() -> Result<(), crate::transport::Error>,
    ) -> Result<(), crate::transport::Error> {
        use super::{RefAction, branch::Packed};
        use crate::transport::Error as TransportError;
        let anchor = self.inner.shared();
        let hash = self.object_hash();
        let git = self.inner.git_anchor();
        let mut names = std::collections::BTreeSet::new();
        for edit in edits {
            if !edit.name.starts_with(b"refs/")
                || is_per_worktree(&edit.name)
                || !names.insert(edit.name.as_slice())
                || matches!(edit.expected, RefExpectation::Any)
                || matches!(edit.action, RefAction::Verify)
            {
                return Err(TransportError::Protocol(
                    "invalid atomic transport ref transaction",
                ));
            }
            self.ref_location(&edit.name)?;
        }
        let head_lock = self.inner.lock_ref(git, b"HEAD")?;
        if let Some(Loose::Symbolic(target)) = read_loose(git, b"HEAD", hash)?
            && edits.iter().any(|edit| {
                edit.name == target && (!self.is_bare() || matches!(edit.action, RefAction::Delete))
            })
        {
            return Err(TransportError::Protocol(
                "push would change the checked-out branch",
            ));
        }
        let mut packed_lock = self.inner.lock_ref(anchor, b"packed-refs")?;
        let packed_bytes = crate::store::read_optional(anchor, b"packed-refs", PACKED_REFS_LIMIT)?
            .unwrap_or_default();
        let mut packed = Packed::parse(packed_bytes, hash)?.into_ids();
        let mut final_names: std::collections::BTreeSet<_> = self
            .inner
            .reference_names_and_ids()?
            .into_iter()
            .map(|reference| reference.name)
            .collect();
        let mut locks = Vec::new();
        let mut loose = Vec::new();
        for edit in edits {
            let name = edit.name.as_slice();
            for (index, &byte) in name.iter().enumerate() {
                if byte == b'/' && anchor.mkdir(&name[..index])? {
                    sync_parent_dir(anchor, &name[..index])?;
                }
            }
            let lock = self.inner.lock_ref(anchor, name)?;
            let original = anchor.lstat(name)?;
            let actual = match read_loose(anchor, name, hash)? {
                Some(Loose::Direct(id)) => {
                    let meta =
                        original.ok_or(TransportError::Protocol("atomic loose ref changed"))?;
                    packed.insert(name.to_vec(), id.oid());
                    loose.push((locks.len(), name, meta));
                    Some(id.oid())
                }
                Some(Loose::Symbolic(_)) => {
                    return Err(TransportError::Protocol("symbolic transport destination"));
                }
                None => packed.get(name).copied(),
            };
            let expected = match edit.expected {
                RefExpectation::MustEqual(id) => Some(id.oid()),
                RefExpectation::MustNotExist | RefExpectation::Any => None,
            };
            if actual != expected {
                return Err(TransportError::Protocol("atomic destination changed"));
            }
            match edit.action {
                RefAction::Set(id) => {
                    self.check_object_id(id)?;
                    final_names.insert(name.to_vec());
                }
                RefAction::Delete => {
                    final_names.remove(name);
                }
                RefAction::Verify => {
                    return Err(TransportError::Protocol("invalid atomic ref action"));
                }
            }
            locks.push(lock);
        }
        for edit in edits
            .iter()
            .filter(|edit| matches!(edit.action, RefAction::Set(_)))
        {
            let name = edit.name.as_slice();
            let descendant = [name, b"/"].concat();
            if name
                .iter()
                .enumerate()
                .any(|(index, &byte)| byte == b'/' && final_names.contains(&name[..index]))
                || final_names
                    .range(descendant.clone()..)
                    .next()
                    .is_some_and(|next| next.starts_with(&descendant))
            {
                return Err(TransportError::Protocol("atomic ref namespace collision"));
            }
        }
        let before = if loose.is_empty() {
            None
        } else {
            Some(encode_atomic_packed(&packed)?)
        };
        for edit in edits {
            match edit.action {
                RefAction::Set(id) => {
                    packed.insert(edit.name.clone(), id.oid());
                }
                RefAction::Delete => {
                    packed.remove(&edit.name);
                }
                RefAction::Verify => {
                    return Err(TransportError::Protocol("invalid atomic ref action"));
                }
            }
        }
        let after = encode_atomic_packed(&packed)?;
        head_lock.confirm_ownership()?;
        for lock in &locks {
            lock.confirm_ownership()?;
        }
        packed_lock.confirm_ownership()?;
        super::failpoint("transport.refs-locked")?;
        publish_objects()?;
        if let Some(before) = before {
            packed_lock.write_all(&before)?;
            packed_lock.sync_content()?;
            packed_lock.publish_synced()?;
            packed_lock = self.inner.lock_ref(anchor, b"packed-refs")?;
            if crate::store::read_optional(anchor, b"packed-refs", PACKED_REFS_LIMIT)?.as_deref()
                != Some(&before)
            {
                return Err(TransportError::Protocol(
                    "packed refs changed during atomic preparation",
                ));
            }
            let mut removed_from = std::collections::BTreeSet::new();
            for (index, name, observed) in loose {
                locks[index].confirm_ownership()?;
                if anchor.lstat(name)? != Some(observed) {
                    return Err(TransportError::Protocol(
                        "loose ref changed during atomic preparation",
                    ));
                }
                anchor.unlink(name)?;
                if let Some(end) = name.iter().rposition(|&b| b == b'/') {
                    removed_from.insert(&name[..end]);
                }
            }
            if crate::fsx::current_fsync_policy().should_sync(crate::fsx::FsyncComponent::Reference)
            {
                for dir in removed_from {
                    anchor
                        .sub(dir)?
                        .sync_component(crate::fsx::FsyncComponent::Reference)?;
                }
            }
            super::failpoint("transport.atomic-packed-prepared")?;
        }
        for lock in &locks {
            lock.confirm_ownership()?;
        }
        packed_lock.confirm_ownership()?;
        publish_logs()?;
        packed_lock.write_all(&after)?;
        packed_lock.sync_content()?;
        for lock in &locks {
            lock.confirm_ownership()?;
        }
        packed_lock.publish_synced()?;
        Ok(())
    }
}

/// Bound both outstanding descriptors and synchronous flushes. Each log
/// still reaches stable storage before the packed-refs publication when
/// `reference` syncing is enabled.
fn sync_log_batch(files: &[std::fs::File]) -> std::io::Result<()> {
    let policy = crate::fsx::current_fsync_policy();
    if files.is_empty() || !policy.should_sync(crate::fsx::FsyncComponent::Reference) {
        return Ok(());
    }
    let scope = crate::fsx::current_fsync_scope();
    std::thread::scope(|scope_runner| {
        let mut workers = Vec::new();
        for chunk in files.chunks(files.len().div_ceil(4)) {
            let fsync_scope = scope.clone();
            workers.push(
                std::thread::Builder::new().spawn_scoped(scope_runner, move || {
                    let _policy = crate::fsx::enter_fsync_policy(policy);
                    let _scope = crate::fsx::enter_fsync_scope(fsync_scope);
                    for file in chunk {
                        crate::fsx::write_through(file, crate::fsx::FsyncComponent::Reference)
                            .map_err(|error| match error {
                                Error::Io(io) => io,
                                other => std::io::Error::other(other),
                            })?;
                    }
                    Ok::<(), std::io::Error>(())
                })?,
            );
        }
        for worker in workers {
            worker
                .join()
                .map_err(|_| std::io::Error::other("reflog sync worker failed"))??;
        }
        Ok(())
    })
}

pub(super) fn encode_atomic_packed(
    refs: &BTreeMap<Vec<u8>, rgit_kernel::oid::Oid>,
) -> Result<Vec<u8>, crate::transport::Error> {
    if refs.len() > REF_COUNT_LIMIT {
        return Err(crate::transport::Error::Protocol(
            "atomic packed refs exceed count limit",
        ));
    }
    // Peels can be derived from the objects when the refs are advertised.
    let mut bytes = b"# pack-refs with: sorted\n".to_vec();
    for (name, id) in refs {
        if bytes.len() + name.len() + id.as_bytes().len() * 2 + 2 > PACKED_REFS_LIMIT {
            return Err(crate::transport::Error::Protocol(
                "atomic packed refs exceed size limit",
            ));
        }
        bytes.extend_from_slice(ObjectId::from(*id).to_string().as_bytes());
        bytes.push(b' ');
        bytes.extend_from_slice(name);
        bytes.push(b'\n');
    }
    Ok(bytes)
}

impl Repository {
    /// Check the reference database independently of object reachability.
    pub fn verify_refs(&self, verbose: bool) -> Result<(bool, Vec<String>), Error> {
        use super::branch::read;

        let anchors = RefAnchors::open(self)?;
        let mut messages = Vec::new();
        let mut valid = true;
        if verbose {
            messages.push("Checking references consistency".into());
        }
        if let Some(stack) = self.inner.transport_reftable()? {
            if let Some(snapshot) = stack.snapshot().map_err(super::branch::boxed)? {
                for entry in snapshot.refs {
                    if verbose {
                        messages.push(format!("Checking {}", BStr::new(&entry.key)));
                    }
                    if !valid_ref_name(&entry.key)
                        && !is_verifiable_root_ref(&entry.key)
                        && !matches!(entry.key.as_slice(), b"MERGE_HEAD" | b"FETCH_HEAD")
                    {
                        valid = false;
                        messages.push(format!(
                            "error: {}: badRefName: invalid refname format",
                            BStr::new(&entry.key)
                        ));
                    }
                    if let crate::reftable::Record::Ref {
                        value: crate::reftable::RefValue::Symbolic(target),
                        ..
                    } = &entry.record
                        && (!target.starts_with(b"refs/") || !valid_ref_name(target))
                    {
                        valid = false;
                        messages.push(format!(
                            "error: {}: badReferentName: points to invalid refname '{}'",
                            BStr::new(&entry.key),
                            BStr::new(target)
                        ));
                    }
                }
            }
            return Ok((valid, messages));
        }

        let hash = self.object_hash();
        let mut pending = vec![(&anchors.common, b"refs".to_vec())];
        if anchors.git.id()? != anchors.common.id()? {
            for name in [
                b"refs/bisect".as_slice(),
                b"refs/rewritten",
                b"refs/worktree",
            ] {
                pending.push((&anchors.git, name.to_vec()));
            }
        }
        while let Some((root, name)) = pending.pop() {
            match root.lstat(&name)?.map(|meta| meta.kind) {
                Some(Kind::Dir) => {
                    let mut children = root.read_dir_types(&name)?;
                    children.sort_unstable_by(|left, right| right.0.cmp(&left.0));
                    for (child, _) in children {
                        if !child.ends_with(b".lock") {
                            pending.push((root, [&name, b"/".as_slice(), &child].concat()));
                        }
                    }
                }
                Some(_) => valid &= verify_loose_file(root, &name, hash, verbose, &mut messages),
                None => {}
            }
        }
        let mut root_refs = anchors.git.read_dir_types(b"")?;
        root_refs.sort_unstable_by(|left, right| left.0.cmp(&right.0));
        for (name, kind) in root_refs {
            if kind != Kind::Dir && is_verifiable_root_ref(&name) {
                valid &= verify_loose_file(&anchors.git, &name, hash, verbose, &mut messages);
            }
        }
        if verbose {
            messages.push("Checking packed-refs file .git/packed-refs".into());
        }
        match read(&anchors.common, b"packed-refs", 32 * 1024 * 1024) {
            Ok(Some(bytes)) => valid &= verify_packed_refs(&bytes, hash, &mut messages),
            Ok(None) => {}
            Err(error) => {
                valid = false;
                messages.push(format!("error: packed-refs: badPackedRefEntry: {error}"));
            }
        }
        Ok((valid, messages))
    }
}

fn is_verifiable_root_ref(name: &[u8]) -> bool {
    match name {
        b"MERGE_HEAD" | b"FETCH_HEAD" => false,
        b"HEAD"
        | b"AUTO_MERGE"
        | b"BISECT_EXPECTED_REV"
        | b"MERGE_AUTOSTASH"
        | b"NOTES_MERGE_PARTIAL"
        | b"NOTES_MERGE_REF" => true,
        _ => {
            name.ends_with(b"_HEAD")
                && name
                    .iter()
                    .all(|byte| byte.is_ascii_uppercase() || matches!(byte, b'-' | b'_'))
        }
    }
}

fn verify_packed_refs(bytes: &[u8], hash: HashKind, messages: &mut Vec<String>) -> bool {
    let mut valid = true;
    let mut sorted = false;
    let mut previous: Option<&[u8]> = None;
    let mut may_peel = false;
    let width = hash.byte_len() * 2;
    let is_hex_oid = |bytes: &[u8]| bytes.len() == width && bytes.iter().all(u8::is_ascii_hexdigit);
    for (index, record) in bytes.split_inclusive(|byte| *byte == b'\n').enumerate() {
        let location = index + 1;
        let Some(line) = record.strip_suffix(b"\n") else {
            valid = false;
            messages.push(format!("error: packed-refs line {location}: packedRefEntryNotTerminated: '{}' is not terminated with a newline", BStr::new(record)));
            break;
        };
        if index == 0 && line.starts_with(b"#") {
            if let Some(features) = line.strip_prefix(b"# pack-refs with: ") {
                sorted = features
                    .split(|byte| *byte == b' ')
                    .any(|flag| flag == b"sorted");
            } else {
                valid = false;
                messages.push(format!("error: packed-refs.header: badPackedRefHeader: '{}' does not start with '# pack-refs with: '", BStr::new(line)));
            }
            continue;
        }
        let problem = if may_peel && line.starts_with(b"^") {
            may_peel = false;
            (!is_hex_oid(&line[1..])).then(|| {
                format!(
                    "badPackedRefEntry: '{}' has invalid peeled oid",
                    BStr::new(&line[1..])
                )
            })
        } else if !line.get(..width).is_some_and(is_hex_oid) {
            may_peel = false;
            Some(format!(
                "badPackedRefEntry: '{}' has invalid oid",
                BStr::new(line)
            ))
        } else if !line.get(width).is_some_and(u8::is_ascii_whitespace) {
            may_peel = false;
            Some(format!(
                "badPackedRefEntry: has no space after oid '{}' but with '{}'",
                BStr::new(&line[..width]),
                BStr::new(&line[width..])
            ))
        } else {
            may_peel = true;
            let name = &line[width + 1..];
            let invalid_name = !name.starts_with(b"refs/") || !valid_ref_name(name);
            let out_of_order = previous.filter(|before| sorted && name < *before);
            previous = Some(name);
            if invalid_name {
                Some(format!("badRefName: has bad refname '{}'", BStr::new(name)))
            } else {
                out_of_order.map(|before| {
                    format!(
                        "packedRefUnsorted: refname '{}' is less than previous refname '{}'",
                        BStr::new(name),
                        BStr::new(before)
                    )
                })
            }
        };
        if let Some(problem) = problem {
            valid = false;
            messages.push(format!("error: packed-refs line {location}: {problem}"));
        }
    }
    valid
}

fn verify_loose_file(
    root: &Anchor,
    name: &[u8],
    hash: HashKind,
    verbose: bool,
    messages: &mut Vec<String>,
) -> bool {
    let shown = BStr::new(name);
    if verbose {
        messages.push(format!("Checking {shown}"));
    }
    if !valid_ref_name(name) && !is_verifiable_root_ref(name) {
        messages.push(format!(
            "error: {shown}: badRefName: invalid refname format"
        ));
        return false;
    }
    let bytes = match super::branch::read(root, name, 64 * 1024) {
        Ok(Some(bytes)) => bytes,
        Ok(None) => return true,
        Err(error) => {
            messages.push(format!("error: {shown}: badRefContent: {error}"));
            return false;
        }
    };
    let content = bytes.trim_ascii_end();
    if let Some(target) = content.strip_prefix(b"ref:") {
        let target = target.trim_ascii_start();
        if !target.starts_with(b"refs/") || !valid_ref_name(target) {
            messages.push(format!(
                "error: {shown}: badReferentName: points to invalid refname '{}'",
                BStr::new(target)
            ));
            return false;
        }
        if bytes.ends_with(b"\n") && bytes.len() != content.len() + 1 {
            messages.push(format!(
                "warning: {shown}: trailingRefContent: has trailing whitespaces or newlines"
            ));
        }
    } else {
        let width = hash.byte_len() * 2;
        let Some(id) = bytes
            .get(..width)
            .and_then(|hex| ObjectId::from_hex(&hex.to_ascii_lowercase()).ok())
        else {
            messages.push(format!(
                "error: {shown}: badRefContent: {}",
                BStr::new(content)
            ));
            return false;
        };
        if id.is_null() {
            messages.push(format!(
                "error: {shown}: badRefOid: points to invalid object ID '{id}'"
            ));
            return false;
        }
        let tail = &bytes[width..];
        if !tail.is_empty() && tail != b"\n" {
            messages.push(format!(
                "warning: {shown}: trailingRefContent: has trailing garbage: '{}'",
                BStr::new(tail)
            ));
        }
    }
    if !bytes.ends_with(b"\n") {
        messages.push(format!(
            "warning: {shown}: refMissingNewline: misses LF at the end"
        ));
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wave14_transport_checks_packed_refs_after_object_publication()
    -> Result<(), Box<dyn std::error::Error>> {
        let tmp = tempfile::tempdir()?;
        let repo = crate::write::init(tmp.path(), &Default::default())?;
        let path = tmp.path().join(".git/packed-refs");
        let oid = ObjectId::from_hex(&[b'a'; 40])?;
        let mut rows = String::from("# pack-refs with: sorted\n");
        for i in 0..100 {
            rows.push_str(&format!("{oid} refs/heads/r{i:03}\n"));
        }
        std::fs::write(&path, &rows)?;
        let changed = rows.replacen("aaaa", "bbbb", 1);
        let result = repo.publish_transport_refs(
            &[crate::write::RefEdit {
                name: b"refs/heads/r050".to_vec(),
                action: crate::write::RefAction::Delete,
                expected: RefExpectation::MustEqual(oid),
            }],
            false,
            || {
                std::fs::write(&path, &changed)?;
                Ok(())
            },
        );
        assert!(
            matches!(
                result,
                Err(crate::transport::Error::Protocol(
                    "packed-refs changed during transport"
                ))
            ),
            "{result:?}"
        );
        assert_eq!(std::fs::read_to_string(&path)?, changed);
        Ok(())
    }

    #[test]
    fn atomic_images_must_fit_packed_ref_reader() -> Result<(), Box<dyn std::error::Error>> {
        let id = rgit_kernel::oid::Oid::Sha1([42; 20]);
        let mut refs: BTreeMap<_, _> = (0..REF_COUNT_LIMIT)
            .map(|n| (format!("refs/remotes/o/{n}").into_bytes(), id))
            .collect();
        let bytes = encode_atomic_packed(&refs)?;
        assert!(crate::store::refs::parse_packed(&bytes, HashKind::Sha1).is_ok());
        refs.insert(b"refs/remotes/o/overflow".to_vec(), id);
        assert!(matches!(
            encode_atomic_packed(&refs),
            Err(crate::transport::Error::Protocol(
                "atomic packed refs exceed count limit"
            ))
        ));
        refs.clear();
        refs.insert(vec![b'x'; PACKED_REFS_LIMIT], id);
        assert!(matches!(
            encode_atomic_packed(&refs),
            Err(crate::transport::Error::Protocol(
                "atomic packed refs exceed size limit"
            ))
        ));
        Ok(())
    }

    /// A post-publication error of a kind this mapping does not know (for
    /// example one added to `after_publication` later) passes through
    /// unchanged; it is never relabelled as "was updated".
    #[test]
    fn unknown_post_publication_errors_pass_through_unchanged() {
        #[derive(Debug)]
        struct Uncertain;
        impl std::fmt::Display for Uncertain {
            fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str("rename outcome uncertain")
            }
        }
        impl std::error::Error for Uncertain {}

        let mapped = published_after_error(
            b"refs/heads/main".to_vec(),
            true,
            Error::Other(Box::new(Uncertain)),
        );
        assert!(
            matches!(&mapped, Error::Other(error) if error.is::<Uncertain>()),
            "{mapped:?}"
        );
        assert_eq!(mapped.to_string(), "rename outcome uncertain");
        let injected = published_after_error(
            b"refs/heads/main".to_vec(),
            true,
            Error::Injected("lock.after-rename"),
        );
        assert!(
            matches!(injected, Error::Injected("lock.after-rename")),
            "{injected:?}"
        );
    }

    #[test]
    fn unreachable_publication_is_never_reported_as_not_updated() {
        for logged in [true, false] {
            let text = RefPublishedUnreachableError {
                reference: b"refs/heads/main".to_vec(),
                logged,
                source: Error::Injected("lock.after-rename"),
            }
            .to_string();
            assert!(text.contains("was published"), "{text}");
            assert!(text.contains("may not be visible at that name"), "{text}");
            assert_eq!(text.contains("reflog records the update"), logged, "{text}");
            assert!(!text.contains("was not updated"), "{text}");
        }
    }
}
