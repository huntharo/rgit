//! OWNER: WP2 (commit/ref publication). Frozen public signatures.
//!
//! Order of a commit: refuse unsupported state, read the `HEAD` target and
//! preflight its reference, compute trees in memory and decide whether there
//! is anything to commit, and only then write and sync tree and commit
//! objects. Publication is a compare-and-swap reference update against the
//! value read first (docs/decisions/0003). Every refusal happens before the
//! first object write; only lock contention or a concurrent reference move
//! discovered at publication can leave new, unreferenced objects behind.

use std::collections::{HashMap, HashSet};

use rgit_kernel::object::identity_forbidden_byte;

use super::branch::{boxed, is_parent};
use crate::inspection::{StoredEntry, object_link};
use crate::reftable::{
    Change, LogChange, LogUpdate, Record, RefValue, Stack, Table, split_log_key,
};
use crate::store::HashKind;
use crate::{Error, ObjectId, ObjectKind, Repository};

use super::refs::{Loose, PublishOptions, RefAnchors, format_signature, read_loose};
use super::{RefExpectation, RefLog, RefUpdate};
use crate::fsx::Anchor;

/// A Git identity line: `name <email> seconds ±HHMM`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Signature {
    pub name: Vec<u8>,
    pub email: Vec<u8>,
    pub seconds: i64,
    pub offset_minutes: i32,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommitRequest {
    /// Final message bytes, written verbatim (the CLI owns cleanup/joining).
    pub message: Vec<u8>,
    pub author: Signature,
    pub committer: Signature,
    pub allow_empty: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AmendRequest {
    /// None reuses the original message byte for byte.
    pub message: Option<Vec<u8>>,
    /// None preserves the original author and author date.
    pub author: Option<Signature>,
    pub committer: Signature,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommitOutcome {
    pub id: ObjectId,
    pub tree: ObjectId,
    /// Updated reference: `refs/heads/<branch>`, or `HEAD` when detached.
    pub reference: Vec<u8>,
    pub parent: Option<ObjectId>,
}

/// With paths, refresh just their tracked entries. Unless --include was
/// requested, unrelated entries in the commit come from the parent.
#[derive(Clone, Copy, Default)]
pub struct CommitSelection<'a> {
    pub all: bool,
    pub paths: &'a [Vec<u8>],
    pub include: bool,
    /// Porcelain refuses to replace a non-merge commit by an empty change
    /// unless the caller explicitly permits it.
    pub reject_empty_amend: bool,
}

struct CommitMode<'a> {
    allow_empty: bool,
    amend: bool,
    selection: CommitSelection<'a>,
}

/// Per-worktree state files whose presence means another operation is in
/// progress. Bisection is deliberately absent: C Git commits during bisect.
const IN_PROGRESS: &[(&str, &str)] = &[
    ("MERGE_HEAD", "commit during an in-progress merge"),
    (
        "CHERRY_PICK_HEAD",
        "commit during an in-progress cherry-pick",
    ),
    ("REVERT_HEAD", "commit during an in-progress revert"),
    ("rebase-merge", "commit during an in-progress rebase"),
    ("rebase-apply", "commit during an in-progress rebase or am"),
    (
        "sequencer",
        "commit during an in-progress sequencer operation",
    ),
];

struct ReftableCommit {
    stack: Stack,
    name: Vec<u8>,
    head: RefValue,
    parent: Option<ObjectId>,
    log_target: bool,
    log_head: bool,
}

impl ReftableCommit {
    fn read(repo: &Repository, stack: Stack) -> Result<Self, Error> {
        let table = stack
            .snapshot()
            .map_err(boxed)?
            .ok_or_else(|| super::refs::corrupt("missing HEAD table"))?;
        let lookup = |name: &[u8]| {
            let offset = table
                .refs
                .binary_search_by(|row| row.key.as_slice().cmp(name))
                .ok()?;
            match &table.refs[offset].record {
                Record::Ref {
                    value: RefValue::Deletion,
                    ..
                } => None,
                Record::Ref { value, .. } => Some(value.clone()),
                Record::Log(_) | Record::Object(_) | Record::Index(_) => None,
            }
        };
        let head = lookup(b"HEAD").ok_or_else(|| super::refs::corrupt("HEAD is missing"))?;
        let (name, value) = match &head {
            RefValue::Direct(_) => (b"HEAD".to_vec(), Some(head.clone())),
            RefValue::Symbolic(branch) if branch.starts_with(b"refs/heads/") => {
                if rgit_kernel::refname::validate_refname(branch).is_err()
                    || rgit_kernel::path::validate_path(branch).is_err()
                {
                    return Err(Error::InvalidRefName(branch.clone()));
                }
                (branch.clone(), lookup(branch))
            }
            RefValue::Deletion | RefValue::Peeled(..) | RefValue::Symbolic(_) => {
                return Err(Error::UnsupportedCapability(
                    "unexpected reftable HEAD value",
                ));
            }
        };
        let parent = match value {
            None => None,
            Some(RefValue::Direct(id)) => {
                Some(rgit_kernel::oid::Oid::from_bytes(repo.object_hash(), &id)?.into())
            }
            Some(_) => {
                return Err(Error::UnsupportedCapability(
                    "HEAD names an unsupported reference",
                ));
            }
        };
        if parent.is_none() {
            Self::check_namespace(&table, &name)?;
        }
        let create_logs = if repo
            .config_value("core.logallrefupdates")
            .is_some_and(|value| value.eq_ignore_ascii_case(b"always"))
        {
            true
        } else {
            repo.config_bool("core.logallrefupdates")?
                .unwrap_or(!repo.is_bare())
        };
        let has_log = |name: &[u8]| -> Result<bool, Error> {
            let start = table
                .logs
                .partition_point(|entry| entry.key.as_slice() < name);
            for entry in &table.logs[start..] {
                let (candidate, _) = split_log_key(&entry.key).map_err(boxed)?;
                if candidate != name {
                    break;
                }
                if matches!(entry.record, Record::Log(Some(_))) {
                    return Ok(true);
                }
            }
            Ok(false)
        };
        let attached = name != b"HEAD";
        let log_target = create_logs || has_log(&name)?;
        let log_head = attached && (create_logs || has_log(b"HEAD")?);
        Ok(Self {
            stack,
            name,
            head,
            parent,
            log_target,
            log_head,
        })
    }

    fn check_namespace(table: &Table, name: &[u8]) -> Result<(), Error> {
        let collision = table.refs.iter().any(|entry| {
            matches!(&entry.record, Record::Ref { value, .. } if *value != RefValue::Deletion)
                && (is_parent(&entry.key, name) || is_parent(name, &entry.key))
        });
        if collision {
            return Err(Error::InvalidRefName(name.to_vec()));
        }
        Ok(())
    }

    fn publish(self, update: RefUpdate) -> Result<(), Error> {
        let to_raw = |id: ObjectId| id.oid().as_bytes().to_vec();
        let mut changes = vec![Change {
            name: self.name.clone(),
            expected: self.parent.map(|id| RefValue::Direct(to_raw(id))),
            value: RefValue::Direct(to_raw(update.new)),
        }];
        if self.name != b"HEAD" {
            changes.push(Change {
                name: b"HEAD".to_vec(),
                expected: Some(self.head.clone()),
                value: self.head,
            });
        }
        let mut logs = Vec::new();
        if let Some(log) = update.log {
            let signature = log.committer;
            let value = LogUpdate {
                old: to_raw(
                    self.parent
                        .unwrap_or_else(|| ObjectId::null(update.new.kind())),
                ),
                new: to_raw(update.new),
                name: signature.name,
                email: signature.email,
                seconds: u64::try_from(signature.seconds)
                    .map_err(|_| invalid_input("negative reflog timestamp"))?,
                offset_hhmm: ((signature.offset_minutes / 60) * 100 + signature.offset_minutes % 60)
                    as i16,
                message: log.message,
            };
            if self.log_target {
                logs.push(LogChange {
                    name: self.name.clone(),
                    value: Some(value.clone()),
                });
            }
            if self.log_head {
                logs.push(LogChange {
                    name: b"HEAD".to_vec(),
                    value: Some(value),
                });
            }
        }
        self.stack
            .update_with(&changes, &logs, || {
                if self.parent.is_none() {
                    let table = self
                        .stack
                        .snapshot()?
                        .ok_or(crate::reftable::Error::ChangedStack)?;
                    Self::check_namespace(&table, &self.name)?;
                }
                super::failpoint("commit.ref-locked")?;
                Ok(())
            })
            .map_err(boxed)?;
        Ok(())
    }
}

use super::hooks::{self, Hook, HookCall, HookRunner};

pub struct CommitHooks<'a> {
    pub runner: &'a dyn HookRunner,
    pub no_verify: bool,
}

use crate::signing::{Signer, Signing};

impl Repository {
    /// Write the current index as tree objects; refuses unmerged entries.
    ///
    /// Every entry is checked before any object is written: conflict stages
    /// ([`Error::UnmergedIndex`]), intent-to-add entries and gitlinks are
    /// refused, and each blob must be present ([`Error::MissingObject`]).
    pub fn write_tree_from_index(&self) -> Result<ObjectId, Error> {
        let anchors = RefAnchors::open(self)?;
        super::object::check_object_store(&anchors.common)?;
        let plan = self.plan_tree_from_index(&anchors, None)?;
        self.write_planned_trees(&anchors.common, &plan)?;
        Ok(plan.root)
    }

    /// Validate the index and compute every tree object in memory, without
    /// writing anything.
    fn plan_tree_from_index(
        &self,
        anchors: &RefAnchors,
        parent: Option<ObjectId>,
    ) -> Result<TreePlan, Error> {
        let index = self.read_index_anchored(&anchors.git)?;
        self.plan_tree_from_entries(
            anchors,
            &index.entries,
            &HashSet::new(),
            index.cache_tree.first().copied().or(parent),
        )
    }

    fn plan_tree_from_entries(
        &self,
        anchors: &RefAnchors,
        entries: &[StoredEntry],
        staged_objects: &HashSet<ObjectId>,
        existing: Option<ObjectId>,
    ) -> Result<TreePlan, Error> {
        let hash = self.object_hash();
        if entries.iter().any(|entry| entry.stage != 0) {
            return Err(Error::UnmergedIndex);
        }
        let mut files = Vec::with_capacity(entries.len());
        let mut checked = HashSet::with_capacity(entries.len());
        let mut blobs = Vec::new();
        for entry in entries {
            check_index_entry(entry, hash)?;
            if !staged_objects.contains(&entry.id) && checked.insert(entry.id) {
                blobs.push(entry.id);
            }
            files.push((entry.path.as_slice(), entry.mode, entry.id));
        }
        self.check_staged_blobs(anchors, &blobs)?;
        Self::plan_with_existing(hash, &files, Some(anchors), existing)
    }

    /// Every staged ID needs an existence and kind check, including leaves
    /// that match the parent. Keep one catalog and delta header cache for
    /// the entire commit. Only independent loose files need worker lanes.
    fn check_staged_blobs(&self, anchors: &RefAnchors, blobs: &[ObjectId]) -> Result<(), Error> {
        if blobs.is_empty() {
            return Ok(());
        }
        let common = &anchors.common;
        let mut reader = anchors.reader.borrow_mut();
        let check = |actual| {
            if actual == ObjectKind::Blob {
                Ok(())
            } else {
                Err(Error::UnexpectedKind {
                    expected: ObjectKind::Blob,
                    actual,
                })
            }
        };
        if blobs.len() < 1024 || super::object::failpoint_active() {
            for &id in blobs {
                check(reader.read_header(common, id)?.0)?;
            }
            return Ok(());
        }
        let session = reader.session(common, self.object_hash())?;
        let (loose, mut packed): (Vec<_>, Vec<_>) = blobs
            .iter()
            .copied()
            .enumerate()
            .partition(|(_, id)| session.may_be_loose(id.oid()));
        let mut first_error = None;
        if !loose.is_empty() {
            let workers = std::thread::available_parallelism().map_or(1, |n| n.get().min(4));
            let io = crate::fsx::current_io_scope();
            std::thread::scope(|scope| {
                let mut handles = Vec::new();
                for chunk in loose.chunks(loose.len().div_ceil(workers)) {
                    let io = io.clone();
                    let db = session.shared_database();
                    handles.push(std::thread::Builder::new().spawn_scoped(scope, move || {
                        let _guard = crate::fsx::enter_io_scope(io);
                        chunk
                            .iter()
                            .map(|&(_, id)| db.loose_header(id.oid()))
                            .collect::<Vec<_>>()
                    })?);
                }
                for (worker, ids) in handles
                    .into_iter()
                    .zip(loose.chunks(loose.len().div_ceil(workers)))
                {
                    let results = worker.join().map_err(|_| {
                        Error::UnsupportedCapability("blob verification worker panicked")
                    })?;
                    crate::store::count_work(|w| w.loose_header_probes += results.len());
                    for (&(index, id), result) in ids.iter().zip(results) {
                        let status = match result {
                            Ok(Some((kind, _))) => check(kind.into()),
                            Ok(None) => {
                                packed.push((index, id));
                                continue;
                            }
                            Err(error) => Err(error.into()),
                        };
                        crate::store::count_work(|w| w.header_lookups += 1);
                        if let Err(error) = status {
                            first_error.get_or_insert((index, error));
                        }
                    }
                }
                Ok::<_, Error>(())
            })?;
        }

        // Keep adjacent point-index pages hot without changing which
        // failure wins when several entries are invalid.
        packed.sort_unstable_by_key(|&(_, id)| id);
        for (index, id) in packed {
            if first_error.as_ref().is_some_and(|(i, _)| index >= *i) {
                continue;
            }
            if let Err(error) = reader
                .read_header(common, id)
                .and_then(|(kind, _)| check(kind))
            {
                first_error = Some((index, error));
            }
        }
        first_error.map_or(Ok(()), |(_, error)| Err(error))
    }

    /// Publish the tree batch and sync all loose copies before updating refs.
    pub(super) fn write_planned_trees(
        &self,
        common: &Anchor,
        plan: &TreePlan,
    ) -> Result<(), Error> {
        let objects = plan
            .objects
            .iter()
            .map(|(id, data)| (*id, ObjectKind::Tree, data.as_slice()));
        self.install_prepared(common, objects)
    }

    /// Commit the index on top of HEAD (or as a root commit on an unborn
    /// branch), publishing via compare-and-swap against the HEAD target read
    /// before writing objects.
    pub fn commit(&self, request: &CommitRequest) -> Result<CommitOutcome, Error> {
        self.commit_with_options(request, false)
    }

    pub fn commit_with_options(
        &self,
        request: &CommitRequest,
        all: bool,
    ) -> Result<CommitOutcome, Error> {
        self.commit_with_options_and_signing(request, all, Signing::Config)
    }

    pub fn commit_with_signing(
        &self,
        request: &CommitRequest,
        signing: Signing<'_>,
    ) -> Result<CommitOutcome, Error> {
        self.commit_with_options_and_signing(request, false, signing)
    }

    pub fn commit_with_options_and_signing(
        &self,
        request: &CommitRequest,
        all: bool,
        signing: Signing<'_>,
    ) -> Result<CommitOutcome, Error> {
        self.commit_with_hooks(request, all, signing, None)
            .map(|(outcome, _)| outcome)
    }

    pub fn commit_with_hooks(
        &self,
        request: &CommitRequest,
        all: bool,
        signing: Signing<'_>,
        hooks: Option<CommitHooks<'_>>,
    ) -> Result<(CommitOutcome, Vec<u8>), Error> {
        self.commit_selected(
            request,
            CommitSelection {
                all,
                ..Default::default()
            },
            signing,
            hooks,
        )
    }

    pub fn commit_selected(
        &self,
        request: &CommitRequest,
        selection: CommitSelection<'_>,
        signing: Signing<'_>,
        hooks: Option<CommitHooks<'_>>,
    ) -> Result<(CommitOutcome, Vec<u8>), Error> {
        let signer = self.commit_signer(signing)?;
        if !selection.all
            && selection.paths.is_empty()
            && let Some(outcome) =
                self.commit_integration_merge(request, signer.as_ref(), hooks.as_ref())?
        {
            post_commit(hooks.as_ref());
            return Ok(outcome);
        }
        let outcome = self.commit_index(
            Some(&request.message),
            Some(&request.author),
            &request.committer,
            CommitMode {
                allow_empty: request.allow_empty,
                amend: false,
                selection,
            },
            signer.as_ref(),
            hooks,
        )?;
        super::merge::clear_squash_messages(&self.git_dir_anchor()?)?;
        Ok(outcome)
    }

    /// Resolve both fields from the same object for commit -C and -c.
    pub fn commit_source(&self, revision: &crate::BStr) -> Result<(Signature, Vec<u8>), Error> {
        let id = self.commit_id(revision)?;
        let (_, raw) = self
            .inner
            .object_database()?
            .peel(id.oid(), ObjectKind::Commit.kernel())?;
        Ok((
            super::merge::commit_author(&raw.data)?,
            crate::log_show::split_message(&raw.data)?.1.to_vec(),
        ))
    }

    /// Read the commit message for an amend editor.
    pub fn commit_message(&self, revision: &crate::BStr) -> Result<Vec<u8>, Error> {
        let id = self.commit_id(revision)?;
        let (_, raw) = self
            .inner
            .object_database()?
            .peel(id.oid(), ObjectKind::Commit.kernel())?;
        Ok(crate::log_show::split_message(&raw.data)?.1.to_vec())
    }

    /// Generate the title of a fixup or squash commit before the commit writes.
    pub fn commit_marker_message(
        &self,
        target: &crate::BStr,
        squash: bool,
        body: &[u8],
    ) -> Result<Vec<u8>, Error> {
        let raw: &[u8] = target.as_ref();
        let replacement = if squash {
            None
        } else {
            raw.strip_prefix(b"amend:")
                .or_else(|| raw.strip_prefix(b"reword:"))
        };
        let target = crate::BStr::new(replacement.unwrap_or(raw));
        let id = self.commit_id(target)?;
        let (_, raw) = self
            .inner
            .object_database()?
            .peel(id.oid(), ObjectKind::Commit.kernel())?;
        let title = crate::log_show::commit_subject(crate::log_show::split_message(&raw.data)?.1);
        if replacement.is_some() {
            if !body.is_empty() {
                return Err(Error::UnsupportedCapability(
                    "cannot combine -m and --fixup=amend: or reword:",
                ));
            }
            let original = crate::log_show::split_message(&raw.data)?.1;
            return Ok([b"amend! ".as_slice(), &title, b"\n\n", original].concat());
        }
        let prefix: &[u8] = if squash { b"squash! " } else { b"fixup! " };
        Ok(if body.is_empty() {
            [prefix, &title, b"\n"].concat()
        } else {
            [prefix, &title, b"\n\n", body].concat()
        })
    }

    pub fn amend(&self, request: &AmendRequest) -> Result<(CommitOutcome, Vec<u8>), Error> {
        self.amend_with_options(request, false)
    }

    pub fn amend_with_options(
        &self,
        request: &AmendRequest,
        all: bool,
    ) -> Result<(CommitOutcome, Vec<u8>), Error> {
        self.amend_with_options_and_signing(request, all, Signing::Config)
    }

    pub fn amend_with_signing(
        &self,
        request: &AmendRequest,
        signing: Signing<'_>,
    ) -> Result<(CommitOutcome, Vec<u8>), Error> {
        self.amend_with_options_and_signing(request, false, signing)
    }

    pub fn amend_with_options_and_signing(
        &self,
        request: &AmendRequest,
        all: bool,
        signing: Signing<'_>,
    ) -> Result<(CommitOutcome, Vec<u8>), Error> {
        self.amend_with_hooks(request, all, signing, None)
    }

    pub fn amend_with_hooks(
        &self,
        request: &AmendRequest,
        all: bool,
        signing: Signing<'_>,
        hooks: Option<CommitHooks<'_>>,
    ) -> Result<(CommitOutcome, Vec<u8>), Error> {
        self.amend_selected(
            request,
            CommitSelection {
                all,
                ..Default::default()
            },
            signing,
            hooks,
        )
    }

    pub fn amend_selected(
        &self,
        request: &AmendRequest,
        selection: CommitSelection<'_>,
        signing: Signing<'_>,
        hooks: Option<CommitHooks<'_>>,
    ) -> Result<(CommitOutcome, Vec<u8>), Error> {
        let signer = self.commit_signer(signing)?;
        self.commit_index(
            request.message.as_deref(),
            request.author.as_ref(),
            &request.committer,
            CommitMode {
                allow_empty: !selection.reject_empty_amend,
                amend: true,
                selection,
            },
            signer.as_ref(),
            hooks,
        )
    }

    fn commit_signer<'a>(&self, signing: Signing<'a>) -> Result<Option<Signer<'a>>, Error> {
        let enabled = matches!(signing, Signing::Config)
            && self.config_bool("commit.gpgSign")?.unwrap_or(false);
        Signer::new(&self.inner, signing, enabled)
    }

    fn commit_index(
        &self,
        message: Option<&[u8]>,
        author: Option<&Signature>,
        committer: &Signature,
        mode: CommitMode<'_>,
        signer: Option<&Signer<'_>>,
        hook_options: Option<CommitHooks<'_>>,
    ) -> Result<(CommitOutcome, Vec<u8>), Error> {
        let CommitMode {
            allow_empty,
            amend,
            selection,
        } = mode;
        let partial = !selection.paths.is_empty();
        let stage_worktree = selection.all || partial;
        if partial && selection.all {
            return Err(Error::UnsupportedCapability("commit -a with paths"));
        }
        if self.is_bare() {
            return Err(Error::UnsupportedCapability("commit in a bare repository"));
        }
        if let Some(author) = author {
            validate_signature(author)?;
        }
        validate_signature(committer)?;
        if message.is_some_and(|message| message.contains(&0)) {
            return Err(invalid_input("commit message contains a NUL byte"));
        }
        // Both Git directory roots are opened before any read that decides
        // the commit and before the first object write.
        let anchors = RefAnchors::open(self)?;
        super::object::check_object_store(&anchors.common)?;
        let edit_guard = if amend
            && !stage_worktree
            && super::merge::rebase_edit_paused(&anchors.git, self.object_hash())?
        {
            Some(super::branch::lock_worktrees(&anchors.common)?)
        } else {
            None
        };
        let allow_rebase_edit = edit_guard.is_some()
            && super::merge::rebase_edit_paused(&anchors.git, self.object_hash())?;
        self.refuse_in_progress(&anchors.git, allow_rebase_edit)?;
        self.refuse_unsupported_commit_encoding()?;

        let hash = self.object_hash();
        let reftable = self
            .inner
            .transport_reftable()?
            .map(|stack| ReftableCommit::read(self, stack))
            .transpose()?;
        let (reference, parent) = if let Some(table) = &reftable {
            (table.name.clone(), table.parent)
        } else {
            match read_loose(&anchors.git, b"HEAD", hash)? {
                None => return Err(super::refs::corrupt("HEAD is missing")),
                Some(Loose::Direct(id)) => {
                    self.preflight_ref(&anchors, b"HEAD", true)?;
                    (b"HEAD".to_vec(), Some(id))
                }
                Some(Loose::Symbolic(branch)) => {
                    if !branch.starts_with(b"refs/heads/") {
                        return Err(Error::UnsupportedCapability(
                            "HEAD names a reference outside refs/heads/",
                        ));
                    }
                    // D/F conflicts, symlinked or symbolic refs and unusable
                    // reflog paths are refused before any object is written.
                    self.preflight_ref(&anchors, &branch, true)?;
                    match self.read_ref(&anchors, &branch)? {
                        None => (branch, None),
                        Some(Loose::Direct(id)) => (branch, Some(id)),
                        Some(Loose::Symbolic(_)) => {
                            return Err(Error::UnsupportedCapability(
                                "HEAD names a symbolic reference",
                            ));
                        }
                    }
                }
            }
        };
        let previous = parent
            .map(|id| self.parent_commit(&anchors, id))
            .transpose()?;
        if allow_rebase_edit && reference != b"HEAD" {
            return Err(Error::UnsupportedHistory(
                "rebase edit requires detached HEAD",
            ));
        }
        let parent_tree = previous
            .as_ref()
            .map(|data| object_link(data, b"tree ", hash))
            .transpose()?;
        let old = if amend {
            Some(crate::log_show::Commit::parse(
                previous
                    .as_deref()
                    .ok_or(Error::UnsupportedCapability("amend on an unborn branch"))?,
                hash,
            )?)
        } else {
            None
        };
        let parents = old.as_ref().map_or_else(
            || parent.into_iter().collect(),
            |commit| commit.parents.clone(),
        );
        let author = match author {
            Some(author) => format_signature(author),
            None => old
                .as_ref()
                .ok_or_else(|| invalid_input("missing author"))?
                .author
                .raw
                .to_vec(),
        };
        let reused_message = amend && message.is_none();
        let message = message
            .or_else(|| old.as_ref().map(|commit| commit.message))
            .ok_or_else(|| invalid_input("missing commit message"))?;

        // Decide on an in-memory tree so a refusal writes nothing.
        let worktree = stage_worktree.then(|| self.worktree_anchor()).transpose()?;
        let _operation = stage_worktree
            .then(|| super::LockFile::acquire_at(&anchors.git, super::commit_all::GUARD))
            .transpose()?;
        if stage_worktree
            && super::branch::read(
                &anchors.git,
                super::commit_all::JOURNAL,
                super::commit_all::LIMIT,
            )?
            .is_some()
        {
            return Err(Error::UnsupportedCapability("pending commit -a recovery"));
        }
        let filter = partial
            .then(|| crate::pathspec::Pathspecs::with_attributes(&self.inner, selection.paths))
            .transpose()?;
        let parent_entries = match parent_tree {
            Some(tree) if partial && !selection.include => {
                self.tree_entries_at(&anchors.common, tree)?
            }
            _ => Vec::new(),
        };
        let staged = worktree
            .as_ref()
            .map(|worktree| {
                self.prepare_commit_all(&anchors, worktree, filter.as_ref(), &parent_entries)
            })
            .transpose()?;
        // The journal and index.lock always contain the complete real index.
        // Only the tree planner and the temporary hook index see this projection.
        let projected = if let (Some(filter), Some(staged)) = (&filter, &staged)
            && !selection.include
        {
            let mut rows = Vec::new();
            for row in parent_entries {
                if !filter.is_match(&row.path)? {
                    rows.push(StoredEntry::from(super::switch::entry(
                        &row.path,
                        super::switch::Leaf {
                            mode: row.mode,
                            oid: row.id.oid(),
                        },
                    )));
                }
            }
            for row in &staged.state.entries {
                if filter.is_match(&row.path)? {
                    rows.push(row.clone());
                }
            }
            rows.sort_by(|left, right| left.path.cmp(&right.path));
            Some(rows)
        } else {
            None
        };
        let hook_index = if let Some(options) = &hook_options
            && let Some((staged, worktree)) = staged.as_ref().zip(worktree.as_ref())
            && ((!options.no_verify && options.runner.enabled(Hook::PreCommit))
                || options.runner.enabled(Hook::PrepareCommitMsg)
                || (!options.no_verify && options.runner.enabled(Hook::CommitMsg)))
        {
            self.install_commit_all_blobs(&anchors, worktree, staged)?;
            let name = format!("rgit-hook-index-{}", super::object::unique_suffix());
            let mut file = super::LockFile::acquire_at(&anchors.git, name.as_bytes())?;
            let bytes = if let Some(rows) = &projected {
                let entries = rows
                    .iter()
                    .map(StoredEntry::kernel_entry)
                    .collect::<Vec<_>>();
                super::switch::encode_index(hash, staged.state.version, &entries)?
            } else {
                super::index::encode_index(&staged.state)?
            };
            file.write_all(&bytes)?;
            file.sync_content()?;
            Some((file, format!("{name}.lock"), bytes))
        } else {
            None
        };
        let index_path = hook_index
            .as_ref()
            .map(|(_, name, _)| self.git_dir().join(name));
        let message = self.commit_hook_message(
            hook_options.as_ref(),
            message,
            reused_message,
            false,
            index_path.as_deref(),
        )?;
        if let Some((file, name, bytes)) = &hook_index {
            file.confirm_ownership()?;
            if super::branch::read(&anchors.git, name.as_bytes(), bytes.len().saturating_add(1))?
                .as_ref()
                != Some(bytes)
            {
                return Err(Error::UnsupportedCapability(
                    "hooks that rewrite the commit -a temporary index",
                ));
            }
        }
        let plan = if let Some(staged) = &staged {
            let objects = staged.blobs.iter().map(|blob| blob.id).collect();
            self.plan_tree_from_entries(
                &anchors,
                projected.as_deref().unwrap_or(&staged.state.entries),
                &objects,
                parent_tree,
            )?
        } else {
            self.plan_tree_from_index(&anchors, parent_tree)?
        };
        let tree = plan.root;
        if !allow_empty && parents.len() <= 1 {
            let base = if amend {
                parents
                    .first()
                    .map(|id| {
                        let raw = self.parent_commit(&anchors, *id)?;
                        object_link(&raw, b"tree ", hash)
                    })
                    .transpose()?
            } else {
                parent_tree
            };
            if base.unwrap_or_else(|| ObjectId::empty_tree(hash)) == tree {
                return Err(Error::NothingToCommit);
            }
        }
        let mut data = format!("tree {}\n", tree.to_hex()).into_bytes();
        for parent in &parents {
            if amend {
                self.require_kind(&anchors, *parent, ObjectKind::Commit)?;
                self.sync_loose_object(&anchors, *parent)?;
            }
            data.extend_from_slice(format!("parent {}\n", parent.to_hex()).as_bytes());
        }
        data.extend_from_slice(b"author ");
        data.extend_from_slice(&author);
        data.extend_from_slice(b"\ncommitter ");
        data.extend_from_slice(&format_signature(committer));
        data.extend_from_slice(b"\n\n");
        data.extend_from_slice(&message);
        if let Some(signer) = signer {
            signer.sign_commit(hash, &mut data)?;
        }
        let id = super::object::hash_object(hash, ObjectKind::Commit, &data)?;
        let mut objects: Vec<_> = plan
            .objects
            .iter()
            .map(|(id, bytes)| (*id, ObjectKind::Tree, bytes.as_slice()))
            .collect();
        objects.push((id, ObjectKind::Commit, &data));

        let subject = message
            .split(|&byte| byte == b'\n')
            .next()
            .unwrap_or_default();
        let mut log_message = if amend {
            b"commit (amend): ".to_vec()
        } else if parent.is_some() {
            b"commit: ".to_vec()
        } else {
            b"commit (initial): ".to_vec()
        };
        log_message.extend_from_slice(subject);
        let update = RefUpdate {
            name: reference.clone(),
            new: id,
            expected: parent.map_or(RefExpectation::MustNotExist, RefExpectation::MustEqual),
            log: Some(RefLog {
                committer: committer.clone(),
                message: log_message,
            }),
        };
        let stage_index = if let Some((staged, worktree)) = staged.as_ref().zip(worktree.as_ref()) {
            let bytes = crate::index_ext::policy::finish_with(
                &self.inner,
                &anchors.git,
                staged.snapshot.as_deref(),
                super::index::encode_index(&staged.state)?,
                crate::SplitRequest::Config,
                crate::UntrackedRequest::Config,
            )?;
            self.install_commit_all_blobs(&anchors, worktree, staged)?;
            let mut index = super::LockFile::acquire_at(&anchors.git, b"index")?;
            if super::index::read_index_bytes(&anchors.git)?.map(|(data, _)| data)
                != staged.snapshot
            {
                return Err(Error::UnsupportedCapability(
                    "index changed while staging for commit",
                ));
            }
            if staged.changed {
                index.write_all(&bytes)?;
                index.sync_content()?;
                super::commit_all::save(
                    &anchors.git,
                    &reference,
                    parent,
                    id,
                    staged.snapshot.as_deref(),
                    &bytes,
                )?;
                super::failpoint("commit-all.before-ref")?;
            }
            Some((index, staged.changed))
        } else {
            None
        };
        // On a branch, publish_ref holds HEAD.lock across the publication and
        // requires HEAD to still name the branch, so HEAD cannot be re-pointed
        // (for example by a branch switch) in between; HEAD is not touched.
        if let Some(table) = reftable {
            self.install_prepared(&anchors.common, objects.iter().copied())?;
            if let Some(parent) = parent {
                self.sync_loose_object(&anchors, parent)?;
            }
            super::failpoint("commit.objects-written")?;
            table.publish(update)?;
        } else {
            self.publish_ref(
                &anchors,
                &update,
                PublishOptions {
                    locked: "commit.ref-locked",
                    head_must_name_ref: reference != b"HEAD",
                    objects: &objects,
                    parent,
                },
            )?;
        }
        if let Some((index, true)) = stage_index {
            super::failpoint("commit-all.after-ref")?;
            index.publish_synced()?;
            super::commit_all::clear(&anchors.git)?;
        }
        post_commit(hook_options.as_ref());
        if let Some(options) = hook_options
            && amend
            && let Some(parent) = parent
        {
            let input = format!("{parent} {id}\n");
            let mut call = HookCall::new(&[b"amend"]);
            call.input = input.as_bytes();
            let _ = hooks::gate(options.runner, Hook::PostRewrite, call);
        }
        Ok((
            CommitOutcome {
                id,
                tree,
                reference,
                parent: parents.first().copied(),
            },
            message,
        ))
    }

    pub(super) fn commit_hook_message(
        &self,
        options: Option<&CommitHooks<'_>>,
        message: &[u8],
        reused_message: bool,
        merge: bool,
        index: Option<&std::path::Path>,
    ) -> Result<Vec<u8>, Error> {
        let Some(options) = options else {
            return Ok(message.to_vec());
        };
        let run = |hook, args: &[&[u8]]| {
            let mut call = HookCall::new(args);
            call.index = index;
            call.no_editor = true;
            hooks::gate(options.runner, hook, call)
        };
        if !options.no_verify {
            run(Hook::PreCommit, &[])?;
        }
        let prepare = options.runner.enabled(Hook::PrepareCommitMsg);
        let verify = !options.no_verify && options.runner.enabled(Hook::CommitMsg);
        if !prepare && !verify {
            return Ok(message.to_vec());
        }
        let name = b"COMMIT_EDITMSG";
        let git = self.inner.git_anchor();
        hooks::write_message(git, name, message)?;
        let path = hooks::message_path(self, "COMMIT_EDITMSG");
        let path = path.as_os_str().as_encoded_bytes();
        if prepare {
            if reused_message {
                run(Hook::PrepareCommitMsg, &[path, b"commit", b"HEAD"])?;
            } else {
                run(
                    Hook::PrepareCommitMsg,
                    &[path, if merge { b"merge" } else { b"message" }],
                )?;
            }
        }
        if verify {
            run(Hook::CommitMsg, &[path])?;
        }
        let edited = hooks::read_message(git, name)?;
        if edited.trim_ascii().is_empty() {
            return Err(invalid_input("empty commit message after hook"));
        }
        Ok(edited)
    }

    /// Read a parent commit through the anchored object store.
    fn parent_commit(&self, anchors: &RefAnchors, id: ObjectId) -> Result<Vec<u8>, Error> {
        let object = anchors.reader.borrow_mut().read(&anchors.common, id)?;
        let actual = object.kind.into();
        if actual != ObjectKind::Commit {
            return Err(Error::UnexpectedKind {
                expected: ObjectKind::Commit,
                actual,
            });
        }
        Ok(object.data)
    }

    fn refuse_in_progress(&self, git: &Anchor, allow_rebase_edit: bool) -> Result<(), Error> {
        if !allow_rebase_edit && super::merge::integration_in_progress(git, self.object_hash())? {
            return Err(Error::UnsupportedCapability(
                "in-progress history integration",
            ));
        }
        for (name, what) in IN_PROGRESS {
            if *name == "rebase-merge" && allow_rebase_edit {
                continue;
            }
            if git.lstat(name.as_bytes())?.is_some() {
                return Err(Error::UnsupportedCapability(what));
            }
        }
        Ok(())
    }

    /// Settings that would make C Git produce a different commit object.
    pub(super) fn refuse_unsupported_commit_config(&self) -> Result<(), Error> {
        if self.config_bool("commit.gpgSign")?.unwrap_or(false) {
            return Err(Error::UnsupportedCapability(
                "commit signing (commit.gpgSign)",
            ));
        }
        self.refuse_unsupported_commit_encoding()
    }

    pub(super) fn refuse_unsupported_commit_encoding(&self) -> Result<(), Error> {
        if let Some(encoding) = self.config_value("i18n.commitEncoding")
            && !(encoding.eq_ignore_ascii_case(b"utf-8") || encoding.eq_ignore_ascii_case(b"utf8"))
        {
            return Err(Error::UnsupportedCapability(
                "non-UTF-8 i18n.commitEncoding",
            ));
        }
        Ok(())
    }

    /// Build nested trees from index-ordered `(path, mode, id)` entries in
    /// memory, without recursion (paths may be arbitrarily deep). Trees are
    /// listed bottom-up, each distinct tree once.
    pub(super) fn plan_trees(
        hash: HashKind,
        files: &[(&[u8], u32, ObjectId)],
    ) -> Result<TreePlan, Error> {
        Self::plan_with_existing(hash, files, None, None)
    }

    pub(super) fn plan_with_existing(
        hash: HashKind,
        files: &[(&[u8], u32, ObjectId)],
        anchors: Option<&RefAnchors>,
        root: Option<ObjectId>,
    ) -> Result<TreePlan, Error> {
        let mut plan = TreePlan {
            root: ObjectId::empty_tree(hash),
            objects: Vec::new(),
            seen: HashSet::new(),
        };
        let mut stack = vec![TreeLevel::open(Vec::new(), anchors, root)?];
        for (path, mode, id) in files {
            let path: &[u8] = path;
            let (directory, name) = match path.iter().rposition(|&byte| byte == b'/') {
                Some(slash) => (&path[..slash], &path[slash + 1..]),
                None => (&path[..0], path),
            };
            // Close levels that are not ancestors of (or equal to) `directory`.
            while stack.len() > 1 {
                let open = &stack[stack.len() - 1].path;
                let inside = directory == open.as_slice()
                    || (directory.starts_with(open) && directory.get(open.len()) == Some(&b'/'));
                if inside {
                    break;
                }
                Self::close_level(hash, &mut stack, &mut plan)?;
            }
            // Open the remaining directory components.
            let open_len = stack[stack.len() - 1].path.len();
            if directory.len() > open_len {
                let start = if open_len == 0 { 0 } else { open_len + 1 };
                let mut offset = start;
                for component in directory[start..].split(|&byte| byte == b'/') {
                    offset += component.len();
                    let child = stack
                        .last()
                        .and_then(|level| level.children.get(component))
                        .copied();
                    stack.push(TreeLevel::open(
                        directory[..offset].to_vec(),
                        anchors,
                        child,
                    )?);
                    offset += 1;
                }
            }
            let level = stack.len() - 1;
            stack[level].items.push(TreeItem {
                name: name.to_vec(),
                mode: *mode,
                id: *id,
            });
        }
        while stack.len() > 1 {
            Self::close_level(hash, &mut stack, &mut plan)?;
        }
        let level = stack.pop().ok_or(Error::Injected("tree stack underflow"))?;
        plan.root = Self::plan_tree_object(hash, level.items, level.existing, &mut plan)?;
        Ok(plan)
    }

    fn close_level(
        hash: HashKind,
        stack: &mut Vec<TreeLevel>,
        plan: &mut TreePlan,
    ) -> Result<(), Error> {
        let TreeLevel {
            path,
            items,
            existing,
            ..
        } = stack.pop().ok_or(Error::Injected("tree stack underflow"))?;
        let id = Self::plan_tree_object(hash, items, existing, plan)?;
        let name = match path.iter().rposition(|&byte| byte == b'/') {
            Some(slash) => path[slash + 1..].to_vec(),
            None => path,
        };
        let parent = stack
            .last_mut()
            .ok_or(Error::Injected("tree stack underflow"))?;
        parent.items.push(TreeItem {
            name,
            mode: 0o040000,
            id,
        });
        Ok(())
    }

    fn plan_tree_object(
        hash: HashKind,
        items: Vec<TreeItem>,
        existing: Option<ExistingTree>,
        plan: &mut TreePlan,
    ) -> Result<ObjectId, Error> {
        use rgit_kernel::tree::{self, TreeEntry};

        let mut entries: Vec<_> = items
            .iter()
            .map(|item| {
                Ok::<_, Error>(TreeEntry {
                    mode: crate::inspection::tree_mode(item.mode)?,
                    name: &item.name,
                    oid: item.id.oid(),
                })
            })
            .collect::<Result<_, _>>()?;
        entries.sort_unstable_by(tree::compare);
        // A TREE extension is a hint, never authority for staged content.
        // Every leaf and child ID must match the authenticated tree.
        if let Some(old) = existing
            && tree::decode(&old.data, hash)? == entries
        {
            if plan.seen.insert(old.id) && old.loose {
                // Batch publication also verifies and syncs pre-existing
                // loose trees. Packed copies are already durable.
                plan.objects.push((old.id, old.data));
            }
            return Ok(old.id);
        }
        crate::store::count_work(|work| work.tree_builds += 1);
        let data = crate::inspection::encode_tree(&entries, hash)?;
        let id = super::object::hash_object(hash, ObjectKind::Tree, &data)?;
        if plan.seen.insert(id) {
            plan.objects.push((id, data));
        }
        Ok(id)
    }
}

/// Tree objects computed from the index, bottom-up, not yet written.
pub(super) struct TreePlan {
    pub(super) root: ObjectId,
    pub(super) objects: Vec<(ObjectId, Vec<u8>)>,
    seen: HashSet<ObjectId>,
}

/// Entries `write_tree_from_index` cannot represent are refused explicitly.
fn check_index_entry(entry: &StoredEntry, hash: HashKind) -> Result<(), Error> {
    if entry.intent_to_add {
        return Err(Error::UnsupportedCapability("intent-to-add index entries"));
    }
    match entry.mode {
        0o100644 | 0o100755 | 0o120000 => {}
        0o160000 => {
            return Err(Error::UnsupportedCapability(
                "gitlink (submodule) index entries",
            ));
        }
        _ => {
            return Err(Error::UnsupportedCapability(
                "sparse directory index entries",
            ));
        }
    }
    if entry.id.kind() != hash {
        return Err(Error::UnsupportedCapability(
            "object ID of a different hash algorithm",
        ));
    }
    Ok(())
}

struct ExistingTree {
    id: ObjectId,
    data: Vec<u8>,
    loose: bool,
}

struct TreeLevel {
    path: Vec<u8>,
    items: Vec<TreeItem>,
    children: HashMap<Vec<u8>, ObjectId>,
    existing: Option<ExistingTree>,
}

impl TreeLevel {
    fn open(
        path: Vec<u8>,
        anchors: Option<&RefAnchors>,
        id: Option<ObjectId>,
    ) -> Result<Self, Error> {
        let mut level = Self {
            path,
            items: Vec::new(),
            children: HashMap::new(),
            existing: None,
        };
        if let (Some(anchors), Some(id)) = (anchors, id)
            && !id.is_empty_tree()
        {
            // Apply the same no-follow refusal as object installation even
            // when an existing tree lets us skip publication altogether.
            let mut reader = anchors.reader.borrow_mut();
            if super::object::failpoint_active()
                || reader
                    .session(&anchors.common, id.kind())?
                    .may_be_loose(id.oid())
            {
                super::object::check_loose_path(anchors.objects()?, &id)?;
            }
            let (object, loose) = match reader.read_with_origin(&anchors.common, id) {
                Ok(value) => value,
                Err(Error::MissingObject(missing)) if missing == id => return Ok(level),
                Err(error) => return Err(error),
            };
            if object.kind == crate::store::ObjectKind::Tree {
                for entry in rgit_kernel::tree::decode(&object.data, id.kind())? {
                    if entry.mode == rgit_kernel::tree::TreeMode::Tree {
                        level.children.insert(entry.name.to_vec(), entry.oid.into());
                    }
                }
                level.existing = Some(ExistingTree {
                    id,
                    data: object.data,
                    loose,
                });
            }
        }
        Ok(level)
    }
}

struct TreeItem {
    name: Vec<u8>,
    mode: u32,
    id: ObjectId,
}

/// Refuse identities C Git could not parse back: `<`, `>`, newline or NUL in
/// the name or email, an empty name, a negative timestamp or an offset that
/// does not fit `±HHMM`. Values are written verbatim, without C Git's
/// trimming of surrounding punctuation and whitespace.
pub(super) fn validate_signature(signature: &Signature) -> Result<(), Error> {
    let bad = |bytes: &[u8]| bytes.iter().copied().any(identity_forbidden_byte);
    if bad(&signature.name) || bad(&signature.email) {
        return Err(invalid_input(
            "identity name or email contains '<', '>', newline or NUL",
        ));
    }
    if signature.name.is_empty() {
        return Err(invalid_input("empty identity name"));
    }
    if signature.seconds < 0 {
        return Err(invalid_input("negative identity timestamp"));
    }
    if signature.offset_minutes.unsigned_abs() > 99 * 60 + 59 {
        return Err(invalid_input("identity timezone offset out of range"));
    }
    Ok(())
}

fn invalid_input(message: &'static str) -> Error {
    Error::Other(Box::new(std::io::Error::new(
        std::io::ErrorKind::InvalidInput,
        message,
    )))
}

pub(super) fn post_commit(options: Option<&CommitHooks<'_>>) {
    if let Some(options) = options {
        let mut call = HookCall::new(&[]);
        call.no_editor = true;
        let _ = hooks::gate(options.runner, Hook::PostCommit, call);
    }
}
