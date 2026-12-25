//! OWNER: WP2 (commit/ref publication). Frozen public signatures.
//!
//! Order of a commit: refuse unsupported state, read the `HEAD` target and
//! preflight its reference, compute trees in memory and decide whether there
//! is anything to commit, and only then write and sync tree and commit
//! objects. Publication is a compare-and-swap reference update against the
//! value read first (docs/decisions/0003). Every refusal happens before the
//! first object write; only lock contention or a concurrent reference move
//! discovered at publication can leave new, unreferenced objects behind.

use std::collections::HashSet;

use rgit_kernel::object::identity_forbidden_byte;
use rgit_kernel::tree::{self, TreeEntry, TreeMode};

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
        let _fsync = self.enter_fsync_policy()?;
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
        let index = self.read_index_view(&anchors.git)?;
        if parent.is_some()
            && !super::object::failpoint_active()
            && let Some(cache) = index.extension(b"TREE").and_then(|data| {
                crate::status::cache_tree::CacheTree::parse(data, self.object_hash())
            })
            && index.iter().all(|entry| {
                entry.stage == 0 && check_index_entry(entry, self.object_hash()).is_ok()
            })
        {
            return self.plan_cached_index(anchors, &index, cache);
        }
        let reuse = parent.is_some() || index.extension(b"TREE").is_some();
        self.plan_tree_from_entries(anchors, index.iter(), &HashSet::new(), reuse)
    }

    /// Plan the trees of an index image that has usable `TREE` data, with
    /// every blob outside its cached trees checked. `None` proves nothing.
    pub(super) fn plan_cached_image(&self, image: &[u8]) -> Result<Option<TreePlan>, Error> {
        use crate::store::index::{Decoded, IndexView};
        let hash = self.object_hash();
        let view =
            IndexView::decode_unchecked(image.to_vec(), hash, std::time::SystemTime::UNIX_EPOCH)?;
        let Decoded::View(index) = view else {
            return Ok(None);
        };
        let Some(cache) = index
            .extension(b"TREE")
            .and_then(|data| crate::status::cache_tree::CacheTree::parse(data, hash))
        else {
            return Ok(None);
        };
        if super::object::failpoint_active()
            || !index
                .iter()
                .all(|entry| entry.stage == 0 && check_index_entry(entry, hash).is_ok())
        {
            return Ok(None);
        }
        self.plan_cached_index(&RefAnchors::open(self)?, &index, cache)
            .map(Some)
    }

    /// A TREE record can propose an identity, never a path range or
    /// availability. Derive both the ID and range from validated rows. An
    /// existing packed tree needs no write or durability barrier. Loose
    /// trees still go through the same authentication and sync batch.
    fn plan_cached_index(
        &self,
        anchors: &RefAnchors,
        index: &crate::store::index::IndexView,
        cache: crate::status::cache_tree::CacheTree<'_>,
    ) -> Result<TreePlan, Error> {
        use crate::status::cache_tree::CacheTree;
        let hash = self.object_hash();
        let known: HashSet<_> = cache.valid_ids().into_iter().collect();
        let mut plan = TreePlan {
            root: ObjectId::empty_tree(hash),
            objects: Vec::new(),
            seen: HashSet::new(),
        };
        let mut batch = TreeBatch {
            parallel: true,
            ..TreeBatch::default()
        };
        let mut ranges = Vec::new();
        CacheTree::visit_rows(index.iter(), hash, |range, id, data| {
            plan.root = id;
            if known.contains(&id) {
                ranges.push((range, id));
            }
            if plan.seen.insert(id) {
                batch.bytes += data.len();
                batch.rows.push((id, data));
                if batch.bytes >= 4 * 1024 * 1024 || batch.rows.len() >= 8192 {
                    batch.flush(hash, anchors, &mut plan)?;
                }
            }
            Ok(())
        })?;
        batch.flush(hash, anchors, &mut plan)?;
        // Only a tree resolved from durable storage can cover leaves.
        // Descendants close first. A loose or missing ancestor must not
        // override a reusable sibling or child.
        let pending: HashSet<_> = plan.objects.iter().map(|(id, _)| *id).collect();
        let mut covered = vec![false; index.len()];
        let mut end = index.len();
        for (range, id) in ranges.into_iter().rev() {
            if range.end <= end && !pending.contains(&id) {
                end = range.start;
                covered[range].fill(true);
            }
        }
        let mut blobs = Vec::new();
        for (position, cached) in covered.into_iter().enumerate() {
            if !cached && let Some(entry) = index.get(position) {
                blobs.push((position, entry.id));
            }
        }
        self.verify_staged(anchors, blobs, || Ok(plan))
    }

    fn plan_tree_from_entries<'a>(
        &self,
        anchors: &RefAnchors,
        entries: impl Iterator<Item = crate::store::index::EntryRef<'a>>,
        staged_objects: &HashSet<ObjectId>,
        reuse: bool,
    ) -> Result<TreePlan, Error> {
        let hash = self.object_hash();
        let count = entries.size_hint().0;
        let mut files = Vec::with_capacity(count);
        let mut blobs = Vec::with_capacity(count);
        let mut invalid = None;
        for entry in entries {
            // A later conflict still takes precedence over an unsupported row.
            if entry.stage != 0 {
                return Err(Error::UnmergedIndex);
            }
            if invalid.is_some() {
                continue;
            }
            if let Err(error) = check_index_entry(entry, hash) {
                invalid = Some(error);
                continue;
            }
            if !staged_objects.contains(&entry.id) {
                blobs.push((files.len(), entry.id));
            }
            files.push((entry.path, entry.mode, entry.id));
        }
        if let Some(error) = invalid {
            return Err(error);
        }
        self.verify_staged(anchors, blobs, || {
            Self::plan_with_existing(hash, &files, reuse.then_some(anchors))
        })
    }

    fn verify_staged(
        &self,
        anchors: &RefAnchors,
        mut blobs: Vec<(usize, ObjectId)>,
        plan: impl FnOnce() -> Result<TreePlan, Error>,
    ) -> Result<TreePlan, Error> {
        crate::store::count_work(|w| w.commit_blob_candidates += blobs.len());
        // Large batches already need pack order. Fold duplicates into that
        // sort, retaining the earliest index position for error precedence.
        if blobs.len() >= 1024 && !super::object::failpoint_active() {
            blobs.sort_unstable_by_key(|&(position, id)| (id, position));
            blobs.dedup_by_key(|row| row.1);
            if blobs.len() < 1024 {
                blobs.sort_unstable_by_key(|row| row.0);
            }
        } else {
            let mut checked = HashSet::with_capacity(blobs.len());
            blobs.retain(|row| checked.insert(row.1));
        }
        self.check_staged_blobs(anchors, &mut blobs, plan)
    }

    /// Group scattered pack lookups by index page. Each lane owns its
    /// catalog and delta cache. Keep small packed batches on the existing
    /// reader, and preserve index order for errors across lanes.
    fn check_staged_blobs(
        &self,
        anchors: &RefAnchors,
        blobs: &mut [(usize, ObjectId)],
        plan: impl FnOnce() -> Result<TreePlan, Error>,
    ) -> Result<TreePlan, Error> {
        let common = &anchors.common;
        let mut reader = anchors.reader.borrow_mut();
        // Partition sorted IDs so each worker touches only its own range
        // of index pages. Keep loose-file opens bounded separately.
        let max_lanes = if blobs.len() < 1024 || super::object::failpoint_active() {
            1
        } else {
            let session = reader.session(common, self.object_hash())?;
            if blobs
                .iter()
                .filter(|(_, id)| session.may_be_loose(id.oid()))
                .nth(1023)
                .is_some()
            {
                4
            } else {
                blobs.len().div_ceil(1024).clamp(2, 8)
            }
        };
        if max_lanes == 1 {
            check_blob_headers(blobs, |id| Ok(reader.read_header(common, id)?.0))
                .map_err(|(_, error)| error)?;
            drop(reader);
            return plan();
        }

        let db = reader
            .session(common, self.object_hash())?
            .shared_database();
        drop(reader);
        let lanes = std::thread::available_parallelism()
            .map_or(1, |n| n.get().saturating_sub(1).clamp(1, max_lanes));
        let io = crate::fsx::current_io_scope();
        std::thread::scope(|scope| {
            let mut workers = Vec::new();
            let width = blobs.len().div_ceil(lanes);
            for chunk in blobs.chunks(width) {
                let io = io.clone();
                let db = db.clone();
                workers.push(std::thread::Builder::new().spawn_scoped(scope, move || {
                    let _guard = crate::fsx::enter_io_scope(io);
                    let mut lane = crate::store::odb::ReadSession::for_writes(db);
                    let result =
                        check_blob_headers(chunk, |id| Ok(lane.read_header(id.oid())?.0.into()));
                    (result, crate::store::hotpath_counters())
                })?);
            }
            // Reconstruct and authenticate trees on the original session
            // while workers verify leaves. No writes occur here. A blob
            // error retains priority over any speculative tree failure.
            let trees = plan();
            let mut first = None;
            for worker in workers {
                let (result, counts) = worker.join().map_err(|_| {
                    Error::UnsupportedCapability("blob verification worker panicked")
                })?;
                merge_counts(counts);
                if let Err((index, error)) = result
                    && first.as_ref().is_none_or(|(i, _)| index < *i)
                {
                    first = Some((index, error));
                }
            }
            first.map_or(trees, |(_, error)| Err(error))
        })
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
        let _fsync = self.enter_fsync_policy()?;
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
        let _fsync = self.enter_fsync_policy()?;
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
            .then(|| crate::write::Advisory::acquire(&anchors.git, super::commit_all::GUARD))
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
            let name = format!(".tmp-hook-index-{}", super::object::unique_suffix());
            let mut file = super::LockFile::scratch(
                &anchors.git,
                name.as_bytes(),
                crate::fsx::FsyncComponent::Index,
            )?;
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
            Some((file, name, bytes))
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
                projected
                    .as_deref()
                    .unwrap_or(&staged.state.entries)
                    .iter()
                    .map(super::index::stat_row),
                &objects,
                parent_tree.is_some(),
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
            let mut index = super::LockFile::acquire_at(
                &anchors.git,
                b"index",
                crate::fsx::FsyncComponent::Index,
            )?;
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
        Self::plan_with_existing(hash, files, None)
    }

    pub(super) fn plan_with_existing(
        hash: HashKind,
        files: &[(&[u8], u32, ObjectId)],
        reuse: Option<&RefAnchors>,
    ) -> Result<TreePlan, Error> {
        let mut plan = TreePlan {
            root: ObjectId::empty_tree(hash),
            objects: Vec::new(),
            seen: HashSet::new(),
        };
        let mut batch = TreeBatch::default();
        let mut stack = vec![TreeLevel::default()];
        for &(path, mode, id) in files {
            let (directory, name) = split_name(path);
            while stack.len() > 1 {
                let open = stack[stack.len() - 1].path;
                if directory == open || is_parent(open, directory) {
                    break;
                }
                Self::close_level(hash, &mut stack, &mut plan, reuse, &mut batch)?;
            }
            let open_len = stack[stack.len() - 1].path.len();
            if directory.len() > open_len {
                let start = if open_len == 0 { 0 } else { open_len + 1 };
                let mut offset = start;
                for component in directory[start..].split(|&byte| byte == b'/') {
                    offset += component.len();
                    stack.push(TreeLevel {
                        path: &directory[..offset],
                        ..Default::default()
                    });
                    offset += 1;
                }
            }
            let level = stack.len() - 1;
            stack[level].entries.push(TreeEntry {
                name,
                mode: crate::inspection::tree_mode(mode)?,
                oid: id.oid(),
            });
        }
        while !stack.is_empty() {
            Self::close_level(hash, &mut stack, &mut plan, reuse, &mut batch)?;
        }
        if let Some(anchors) = reuse {
            batch.flush(hash, anchors, &mut plan)?;
        }
        Ok(plan)
    }

    fn close_level(
        hash: HashKind,
        stack: &mut Vec<TreeLevel<'_>>,
        plan: &mut TreePlan,
        reuse: Option<&RefAnchors>,
        batch: &mut TreeBatch,
    ) -> Result<(), Error> {
        let TreeLevel { path, mut entries } =
            stack.pop().ok_or(Error::Injected("tree stack underflow"))?;
        // Index order is already tree order for full paths. Some callers
        // supply collapsed directories, whose names sort with a trailing /.
        if !entries.is_sorted_by(|a, b| tree::compare(a, b).is_le()) {
            entries.sort_unstable_by(tree::compare);
        }
        let data = crate::inspection::encode_tree(&entries, hash)?;
        let id = super::object::hash_object(hash, ObjectKind::Tree, &data)?;
        if let Some(parent) = stack.last_mut() {
            parent.entries.push(TreeEntry {
                name: split_name(path).1,
                mode: TreeMode::Tree,
                oid: id.oid(),
            });
        } else {
            plan.root = id;
        }
        if !plan.seen.insert(id) {
            return Ok(());
        }

        if let Some(anchors) = reuse {
            batch.bytes += data.len();
            batch.rows.push((id, data));
            if batch.bytes >= 4 * 1024 * 1024
                || batch.rows.len() >= 8192
                || super::object::failpoint_active()
            {
                batch.flush(hash, anchors, plan)?;
            }
        } else {
            crate::store::count_work(|w| w.tree_builds += 1);
            plan.objects.push((id, data));
        }
        Ok(())
    }
}

fn merge_counts(counts: crate::store::HotpathCounters) {
    crate::store::count_work(|w| {
        w.tree_builds += counts.tree_builds;
        w.odb_tree_reads += counts.odb_tree_reads;
        w.header_lookups += counts.header_lookups;
        w.loose_header_probes += counts.loose_header_probes;
        w.pack_headers += counts.pack_headers;
        w.delta_header_bytes += counts.delta_header_bytes;
        w.pack_catalog_opens += counts.pack_catalog_opens;
        w.pack_record_reads += counts.pack_record_reads;
        w.odb_blob_reads += counts.odb_blob_reads;
        w.object_reads += counts.object_reads;
        w.pack_verifies += counts.pack_verifies;
        w.pack_verify_bytes += counts.pack_verify_bytes;
    });
}

/// Coalesce positional pack index reads without reordering publication.
/// Every ID was reconstructed from canonical staged names, modes and IDs.
#[derive(Default)]
struct TreeBatch {
    parallel: bool,
    rows: Vec<(ObjectId, Vec<u8>)>,
    bytes: usize,
}

type TreeReader = crate::store::odb::ReadSession<std::sync::Arc<crate::store::odb::ObjectDatabase>>;

/// Check in ID order for pack locality. Only loose and missing trees need
/// to survive into publication, which still follows the original postorder.
fn tree_checks(
    session: &mut TreeReader,
    objects: &Anchor,
    rows: &[(ObjectId, Vec<u8>)],
    order: &[usize],
) -> Result<Vec<usize>, Error> {
    let mut keep = Vec::new();
    for &i in order {
        let id = rows[i].0;
        if !id.is_empty_tree() {
            let loose = (super::object::failpoint_active() || session.may_be_loose(id.oid()))
                && super::object::check_loose_path(objects, &id)?.is_some();
            // The ID was computed by hashing a tree, so a packed object with
            // that name is one.
            if !loose && session.is_packed(id.oid())? {
                continue;
            }
            match session.read_with_origin(id.oid()).map_err(Error::from) {
                Ok((object, local)) if object.kind == crate::store::ObjectKind::Tree => {
                    if local {
                        keep.push(i);
                    }
                    continue;
                }
                Ok((object, _)) => {
                    return Err(Error::UnexpectedKind {
                        expected: ObjectKind::Tree,
                        actual: object.kind.into(),
                    });
                }
                Err(Error::MissingObject(missing)) if missing == id => {}
                Err(error) => return Err(error),
            }
        }
        crate::store::count_work(|w| w.tree_builds += 1);
        keep.push(i);
    }
    Ok(keep)
}

impl TreeBatch {
    fn flush(
        &mut self,
        hash: HashKind,
        anchors: &RefAnchors,
        plan: &mut TreePlan,
    ) -> Result<(), Error> {
        let mut order: Vec<_> = (0..self.rows.len()).collect();
        order.sort_unstable_by_key(|&i| self.rows[i].0);
        let mut keep = vec![false; self.rows.len()];
        if order.is_empty() {
            return Ok(());
        }
        let objects = anchors.objects()?;
        let mut reader = anchors.reader.borrow_mut();
        let session = reader.session(&anchors.common, hash)?;
        let rows = &self.rows;
        let lanes = if !self.parallel || order.len() < 512 || super::object::failpoint_active() {
            1
        } else {
            std::thread::available_parallelism()
                .map_or(1, |n| n.get().min(order.len().div_ceil(256).min(6)))
        };
        if lanes == 1 {
            for pos in tree_checks(session, objects, rows, &order)? {
                keep[pos] = true;
            }
        } else {
            let io = crate::fsx::current_io_scope();
            std::thread::scope(|scope| {
                let mut workers = Vec::new();
                for chunk in order.chunks(order.len().div_ceil(lanes)) {
                    let io = io.clone();
                    let db = session.shared_database();
                    workers.push(std::thread::Builder::new().spawn_scoped(scope, move || {
                        let _guard = crate::fsx::enter_io_scope(io);
                        let mut lane = TreeReader::for_writes(db);
                        let result = tree_checks(&mut lane, objects, rows, chunk);
                        (result, crate::store::hotpath_counters())
                    })?);
                }
                for worker in workers {
                    let (result, counts) = worker.join().map_err(|_| {
                        Error::UnsupportedCapability("tree verification worker panicked")
                    })?;
                    merge_counts(counts);
                    for pos in result? {
                        keep[pos] = true;
                    }
                }
                Ok::<_, Error>(())
            })?;
        }
        plan.objects.extend(
            self.rows
                .drain(..)
                .zip(keep)
                .filter_map(|(row, keep)| keep.then_some(row)),
        );
        self.bytes = 0;
        Ok(())
    }
}

/// A matching parent or cache-tree never excuses an absent or non-blob leaf.
pub(super) fn check_blob_headers(
    entries: &[(usize, ObjectId)],
    mut kind: impl FnMut(ObjectId) -> Result<ObjectKind, Error>,
) -> Result<(), (usize, Error)> {
    let mut first = None;
    for &(index, id) in entries {
        if first.as_ref().is_some_and(|(i, _)| index >= *i) {
            continue;
        }
        match kind(id) {
            Ok(ObjectKind::Blob) => {}
            Ok(actual) => {
                first = Some((
                    index,
                    Error::UnexpectedKind {
                        expected: ObjectKind::Blob,
                        actual,
                    },
                ))
            }
            Err(error) => first = Some((index, error)),
        }
    }
    first.map_or(Ok(()), Err)
}

/// Tree objects computed from the index, bottom-up, not yet written.
pub(super) struct TreePlan {
    pub(super) root: ObjectId,
    pub(super) objects: Vec<(ObjectId, Vec<u8>)>,
    seen: HashSet<ObjectId>,
}

/// Entries `write_tree_from_index` cannot represent are refused explicitly.
fn check_index_entry(
    entry: crate::store::index::EntryRef<'_>,
    hash: HashKind,
) -> Result<(), Error> {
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

#[derive(Default)]
struct TreeLevel<'a> {
    path: &'a [u8],
    entries: Vec<TreeEntry<'a>>,
}

fn split_name(path: &[u8]) -> (&[u8], &[u8]) {
    match path.iter().rposition(|&b| b == b'/') {
        Some(i) => (&path[..i], &path[i + 1..]),
        None => (&[], path),
    }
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
