//! Branch and path checkout, using the anchored worktree projection engine.

use std::collections::{BTreeMap, BTreeSet};

use rgit_kernel::{
    index::Entry,
    oid::{ObjectKind, Oid},
};

use crate::{
    Error, ObjectId, Repository,
    reftable::{Change, LogChange, RefValue, Stack},
};

use super::{
    LockFile,
    branch::{
        HEAD, Head, LocalRepository, WorkflowError, boxed, branch_name, direct, join,
        preflight_path, publish_logged,
    },
    branch_tracking::{CheckoutTracking, Tracking, tracking_edits},
    failpoint,
    refs::create_ref_dirs,
    restore::select_paths,
    sparse_checkout::{SparsePaths, SparseWorking},
    switch::{Checkout, IndexSnapshot, Leaf, Tree, encode_index_with, entry, validate_names},
};

#[path = "checkout_journal.rs"]
mod journal;

// ChangedPath also reports races at the publication barriers. Only classify
// conflicts found while planning the branch transition as refused overwrites.
#[derive(Debug)]
struct CheckoutConflict(Error);

impl std::fmt::Display for CheckoutConflict {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.0.fmt(f)
    }
}

impl std::error::Error for CheckoutConflict {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(&self.0)
    }
}

impl Error {
    /// A branch transition would overwrite a local change or untracked path.
    pub fn is_checkout_conflict(&self) -> bool {
        matches!(self, Self::Other(cause) if cause.is::<CheckoutConflict>())
    }
}

/// Branch selection policies shared by checkout and switch.
#[derive(Clone, Copy, Default)]
pub struct CheckoutOptions {
    pub force: bool,
    pub overwrite_ignored: bool,
    pub guess: Option<bool>,
    pub track: CheckoutTracking,
    pub merge: bool,
    pub ignore_other_worktrees: bool,
    pub recurse_submodules: bool,
    pub quiet: bool,
}

pub enum SwitchTarget<'a> {
    Existing(&'a [u8]),
    New {
        name: &'a [u8],
        start: &'a [u8],
    },
    Reset {
        name: &'a [u8],
        start: &'a [u8],
    },
    Detached(&'a [u8]),
    /// `checkout --orphan <name> [<start>]`: project `start` like a detached
    /// checkout (or keep the index and worktree when it is absent), then point
    /// HEAD at the unborn branch `name` so the next commit is a root commit.
    Orphan {
        name: &'a [u8],
        start: Option<&'a [u8]>,
    },
    /// `switch --orphan <name>`: remove the tracked files and index entries
    /// that HEAD records, keep untracked files, then point HEAD at the unborn
    /// branch `name`.
    OrphanEmpty(&'a [u8]),
}

impl SwitchTarget<'_> {
    fn is_orphan(&self) -> bool {
        matches!(self, Self::Orphan { .. } | Self::OrphanEmpty(_))
    }
}

#[derive(Clone, Copy, Default, Eq, PartialEq)]
pub enum CheckoutStage {
    #[default]
    Index,
    Ours,
    Theirs,
    /// Re-create the conflicted merge, restoring resolve-undo stages first.
    Merge,
    /// Re-create the merge using an explicit marker style.
    MergeWithStyle(rgit_kernel::merge::ConflictStyle),
}

struct Destination {
    shared: bool,
    head: Head,
    /// HEAD's object after the checkout; None for an unborn orphan branch.
    id: Option<Oid>,
    /// The commit whose tree is projected; None projects the empty tree.
    tree: Option<Oid>,
    // Some means the branch will be written, with this expected prior tip.
    write_branch: Option<Option<Oid>>,
    tracking: Option<Tracking>,
    label: Vec<u8>,
}

/// What a requested `switch` or `checkout` did.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Switched {
    /// Recovery replayed the saved images of an interrupted checkout.
    /// Callers must not run conversion or report changes for the request
    /// that did not run.
    Recovered,
    /// The request ran.
    Done {
        /// Index and worktree are proven to equal the new HEAD, so there are
        /// no local changes to list. `false` proves nothing.
        clean: bool,
    },
}

struct ReceiveCheckout<'a> {
    branch: &'a [u8],
    expected: Option<Oid>,
}

impl Repository {
    pub(crate) fn checkout_received_branch(
        &self,
        reference: &[u8],
        old: ObjectId,
        new: ObjectId,
    ) -> Result<(), Error> {
        let branch = reference
            .strip_prefix(b"refs/heads/")
            .ok_or(Error::UnsupportedCapability(
                "receive checkout requires a branch",
            ))?;
        let local = LocalRepository::from_store(self.inner.clone())?;
        let _guard = crate::write::Advisory::acquire(&local.git, journal::GUARD)?;
        if journal::recover(&local)? {
            let head = local.head()?;
            if head == Head::Branch(reference.to_vec()) && local.head_oid(&head)? == Some(new.oid())
            {
                return Ok(());
            }
        }
        let target = new.to_string();
        local.switch_checkout(
            SwitchTarget::Reset {
                name: branch,
                start: target.as_bytes(),
            },
            CheckoutOptions::default(),
            true,
            Some(ReceiveCheckout {
                branch: reference,
                expected: (!old.is_null()).then(|| old.oid()),
            }),
        )?;
        Ok(())
    }
}

impl LocalRepository {
    pub fn switch(&self, request: SwitchTarget<'_>) -> Result<(), Error> {
        self.switch_with(request, false)
    }

    /// `switch` with `--discard-changes`. An orphan switch is journaled like
    /// `checkout`, so an interrupted projection is recovered first.
    pub fn switch_with(&self, request: SwitchTarget<'_>, force: bool) -> Result<(), Error> {
        self.switch_with_options(
            request,
            CheckoutOptions {
                force,
                ..Default::default()
            },
        )
    }

    pub fn switch_with_options(
        &self,
        request: SwitchTarget<'_>,
        options: CheckoutOptions,
    ) -> Result<(), Error> {
        self.switch_requested(request, options).map(drop)
    }

    /// False means a pending projection was recovered in place of this request.
    pub fn switch_requested(
        &self,
        request: SwitchTarget<'_>,
        options: CheckoutOptions,
    ) -> Result<Switched, Error> {
        let _fsync = self.store.enter_fsync_policy()?;
        if !request.is_orphan() && !options.merge {
            return self.switch_checkout(request, options, false, None);
        }
        self.journaled_checkout(request, options, false)
    }

    pub fn checkout(&self, request: SwitchTarget<'_>, force: bool) -> Result<(), Error> {
        self.checkout_with_overwrite_ignore(request, force, true)
    }

    pub fn checkout_with_overwrite_ignore(
        &self,
        request: SwitchTarget<'_>,
        force: bool,
        overwrite_ignored: bool,
    ) -> Result<(), Error> {
        self.checkout_with_options(
            request,
            CheckoutOptions {
                force,
                overwrite_ignored,
                ..Default::default()
            },
        )
    }

    pub fn checkout_recursive(
        &self,
        request: SwitchTarget<'_>,
        force: bool,
        overwrite_ignored: bool,
    ) -> Result<(), Error> {
        self.checkout_with_options(
            request,
            CheckoutOptions {
                force,
                overwrite_ignored,
                recurse_submodules: true,
                ..Default::default()
            },
        )
    }

    pub fn checkout_with_options(
        &self,
        request: SwitchTarget<'_>,
        options: CheckoutOptions,
    ) -> Result<(), Error> {
        self.checkout_requested(request, options).map(drop)
    }

    pub fn checkout_requested(
        &self,
        request: SwitchTarget<'_>,
        options: CheckoutOptions,
    ) -> Result<Switched, Error> {
        self.journaled_checkout(request, options, true)
    }

    fn journaled_checkout(
        &self,
        request: SwitchTarget<'_>,
        options: CheckoutOptions,
        allow_revision: bool,
    ) -> Result<Switched, Error> {
        let _fsync = self.store.enter_fsync_policy()?;
        let _operation = crate::write::Advisory::acquire(&self.git, journal::GUARD)?;
        if journal::recover(self)? {
            return Ok(Switched::Recovered);
        }
        self.switch_checkout(request, options, allow_revision, None)
    }

    /// Journaled `checkout -b <name> <start>` for `stash branch`. Returns
    /// false when it recovered an interrupted checkout instead, so the caller
    /// must not continue against the state it planned for.
    pub(super) fn checkout_new_branch(&self, name: &[u8], start: &[u8]) -> Result<bool, Error> {
        let outcome = self.checkout_requested(
            SwitchTarget::New { name, start },
            CheckoutOptions::default(),
        )?;
        Ok(outcome != Switched::Recovered)
    }

    fn can_guess(&self, guess: Option<bool>) -> Result<bool, Error> {
        match guess {
            Some(value) => Ok(value),
            None => Ok(self
                .store
                .config()
                .boolean(b"checkout", b"guess")
                .map_err(boxed)?
                .unwrap_or(true)),
        }
    }

    /// With no separator a revision takes precedence over an index path.
    /// Only an absent name permits fallback. Propagate corrupt refs and I/O errors.
    pub fn checkout_is_revision(
        &self,
        name: &[u8],
        prefix: &[u8],
        multiple: bool,
        guess: Option<bool>,
    ) -> Result<bool, Error> {
        match self.store.resolve(name) {
            Ok(_) if !multiple => return Ok(true),
            Ok(_) => {}
            Err(crate::store::Error::MissingRef(_) | crate::store::Error::InvalidRef(_)) => {
                if multiple
                    || branch_name(name).is_err()
                    || !self.can_guess(guess)?
                    || self.guessed_tracking(name)?.is_none()
                {
                    return Ok(false);
                }
            }
            Err(error) => return Err(boxed(error)),
        }
        // A remote guess or a revision followed by implicit pathspecs
        // must not silently win over a same-named file in the invocation directory.
        let path = join(prefix, name);
        let wt = self.workdir()?;
        if rgit_kernel::path::validate_path(&path).is_ok()
            && crate::status::tracked_parents(wt, &path, |_| Ok(()))?
            && wt.lstat(&path)?.is_some()
        {
            return Err(WorkflowError::Conflict(path).into());
        }
        Ok(true)
    }

    fn destination(
        &self,
        request: SwitchTarget<'_>,
        allow_revision: bool,
        options: CheckoutOptions,
    ) -> Result<Destination, Error> {
        let mut tracking = None;
        let (head, id, write_branch, label) = match request {
            SwitchTarget::Existing(raw) => {
                if allow_revision && matches!(raw, b"HEAD" | b"@") {
                    let head = self.head()?;
                    let id = self
                        .head_oid(&head)?
                        .ok_or_else(|| WorkflowError::MissingBranch(raw.to_vec()))?;
                    let label = match &head {
                        Head::Branch(name) => crate::branch_query::short_ref(name).to_vec(),
                        Head::Detached(_) => raw.to_vec(),
                    };
                    return Ok(Destination {
                        shared: false,
                        head,
                        id: Some(id),
                        tree: Some(id),
                        write_branch: None,
                        tracking: None,
                        label,
                    });
                }
                let previous = self.store.checkout_alias(raw)?;
                let short = previous.as_deref().unwrap_or(raw);
                if let Ok(full) = branch_name(short) {
                    if let Some(id) = self.direct_ref(&full)? {
                        return Ok(Destination {
                            shared: options.ignore_other_worktrees
                                && !allow_revision
                                && !options.merge,
                            head: Head::Branch(full),
                            id: Some(id),
                            tree: Some(id),
                            write_branch: None,
                            tracking: None,
                            label: short.to_vec(),
                        });
                    }
                    if previous.is_none()
                        && self.can_guess(options.guess)?
                        && let Some((upstream, dest)) = self.guessed_tracking(short)?
                    {
                        tracking = Some(upstream);
                        let id = self.resolve_commit(&dest)?;
                        return Ok(Destination {
                            shared: false,
                            head: Head::Branch(full),
                            id: Some(id),
                            tree: Some(id),
                            write_branch: Some(None),
                            tracking,
                            label: short.to_vec(),
                        });
                    }
                }
                if allow_revision
                    || previous.is_some()
                        && short.len() == self.hash().byte_len() * 2
                        && short.iter().all(u8::is_ascii_hexdigit)
                {
                    let id = self.resolve_commit(short)?;
                    (Head::Detached(id), id, None, short.to_vec())
                } else {
                    return Err(WorkflowError::MissingBranch(short.to_vec()).into());
                }
            }
            SwitchTarget::New { name, start } | SwitchTarget::Reset { name, start } => {
                let full = branch_name(name)?;
                let expected = self.direct_ref(&full)?;
                if expected.is_some() && matches!(request, SwitchTarget::New { .. }) {
                    return Err(WorkflowError::Conflict(full).into());
                }
                let id = self.resolve_commit(start)?;
                tracking = self.checkout_tracking(&full, start, options.track)?;
                (Head::Branch(full), id, Some(expected), name.to_vec())
            }
            SwitchTarget::Detached(revision) => {
                let id = self.resolve_commit(revision)?;
                (Head::Detached(id), id, None, revision.to_vec())
            }
            SwitchTarget::Orphan { name, .. } | SwitchTarget::OrphanEmpty(name) => {
                // Validate and refuse an existing branch before any write.
                let full = branch_name(name)?;
                if self.direct_ref(&full)?.is_some() {
                    return Err(WorkflowError::Conflict(full).into());
                }
                let tree = match request {
                    SwitchTarget::Orphan {
                        start: Some(start), ..
                    } => Some(self.resolve_commit(start)?),
                    // Without a start point the index and worktree stay as
                    // they are: project HEAD onto itself.
                    SwitchTarget::Orphan { start: None, .. } => self.head_oid(&self.head()?)?,
                    SwitchTarget::Existing(_)
                    | SwitchTarget::New { .. }
                    | SwitchTarget::Reset { .. }
                    | SwitchTarget::Detached(_)
                    | SwitchTarget::OrphanEmpty(_) => None,
                };
                return Ok(Destination {
                    shared: false,
                    head: Head::Branch(full),
                    id: None,
                    tree,
                    write_branch: None,
                    tracking: None,
                    label: name.to_vec(),
                });
            }
        };
        Ok(Destination {
            shared: false,
            head,
            id: Some(id),
            tree: Some(id),
            write_branch,
            tracking,
            label,
        })
    }

    fn switch_checkout(
        &self,
        request: SwitchTarget<'_>,
        options: CheckoutOptions,
        allow_revision: bool,
        receive: Option<ReceiveCheckout<'_>>,
    ) -> Result<Switched, Error> {
        let CheckoutOptions {
            force,
            overwrite_ignored,
            ..
        } = options;
        self.preflight()?;
        let wt = self.workdir()?;
        let sparse = SparseWorking::for_local(self)?;
        let stack = self.store.transport_reftable()?;
        let old = self.head()?;
        let old_id = self.head_oid(&old)?;
        if let Some(receive) = &receive
            && (sparse.is_some()
                || old != Head::Branch(receive.branch.to_vec())
                || old_id != receive.expected)
        {
            return Err(Error::UnsupportedCapability(
                "receive checkout target changed or is sparse",
            ));
        }
        if old_id.is_none()
            && let SwitchTarget::New { name, start } | SwitchTarget::Reset { name, start } = request
            && matches!(start, b"HEAD" | b"@")
        {
            self.checkout_unborn(&old, name, stack.as_ref())?;
            return Ok(Switched::Done { clean: false });
        }
        let orphan = request.is_orphan();
        let journaled = allow_revision || orphan || options.merge;
        let destination = self.destination(request, allow_revision, options)?;
        let snapshot = IndexSnapshot::read(&self.git)?;
        let missing_index = snapshot.bytes().is_none();
        let detached_same = matches!(
            (&old, &destination.head),
            (Head::Detached(old), Head::Detached(new)) if old == new
        );
        if detached_same && !force && !missing_index {
            #[cfg(any(target_os = "macos", target_os = "linux"))]
            if receive.is_none()
                && let Ok(Some(donors)) = super::cow::Donors::discover(self, wt, true)
                && donors.has_donor()
                && let Ok(state) = IndexSnapshot::read(&self.git).and_then(|s| s.decode(self))
            {
                let _ = donors.sampled_repair(self, state.entries.len(), |i| {
                    state.entries[i].kernel_entry()
                });
            }
            return Ok(Switched::Done { clean: false });
        }
        if let Head::Branch(name) = &destination.head {
            if destination.write_branch == Some(None) && stack.is_none() {
                self.preflight_new_branch(name)?;
                preflight_path(&self.common, &join(b"logs", name))?;
            }
            if !destination.shared {
                self.require_unused(name, old == destination.head)?;
            }
        }
        let db = self.store.object_database()?;
        if !force
            && !missing_index
            && sparse.is_none()
            && !options.merge
            && receive.is_none()
            && !orphan
            && !options.recurse_submodules
            && !db.has_replacements()
            && let (Some(old_oid), Some(dest_oid)) = (old_id, destination.tree)
            && let Some(outcome) = self.try_fast_incremental_checkout(
                wt,
                &db,
                stack.as_ref(),
                &old,
                old_oid,
                &destination,
                dest_oid,
                &snapshot,
                options,
                journaled,
                detached_same,
                allow_revision,
            )?
        {
            return Ok(outcome);
        }
        let mut input = snapshot.decode_for_projection(self, sparse.is_some())?;
        // Fast initial checkout into a cone sparse-index repository (e.g.
        // `clone --no-checkout` -> `sparse-checkout init --cone --sparse-index`
        // -> `sparse-checkout set <dir>` -> `checkout HEAD`): walk only the
        // selected cone and its parents without expanding untouched subtrees.
        let mut initial_sparse_entries = None;
        let (source, old_tree, target, directories) = if missing_index
            && !options.merge
            && let Some(sparse_ref) = sparse.as_ref().filter(|s| s.is_sparse_index())
        {
            let mut reader = crate::store::odb::ReadSession::new(&db);
            let (visible_target, sparse_entries) = if let Some(commit_id) = destination.tree {
                let (tree_id, _) = db.peel(commit_id, ObjectKind::Tree)?;
                sparse_ref.walk_sparse_tree(self, &mut reader, wt, tree_id, self.hash())?
            } else {
                (Tree::new(), Vec::new())
            };
            initial_sparse_entries = Some(sparse_entries);
            (Tree::new(), Tree::new(), visible_target, BTreeMap::new())
        } else {
            let mut source = Tree::new();
            for entry in input
                .entries
                .iter()
                .map(crate::inspection::StoredEntry::kernel_entry)
            {
                // Ordinary branch changes carry unchanged index rows
                // verbatim. The other projections have stricter rules.
                if receive.is_some() || options.merge || orphan || force || sparse.is_some() {
                    check_checkout_entry(&entry, sparse.is_some(), true)?;
                }
                if entry.stage != 0 && !force {
                    return Err(Error::UnmergedIndex);
                }
                source
                    .entry(entry.path.to_vec())
                    .or_insert_with(|| index_leaf(&entry));
            }

            let mut reader = crate::store::odb::ReadSession::new(&db);
            // When no index file exists yet (e.g. after `clone --no-checkout`),
            // there is no prior index tree to diff against: treat `old_tree` as
            // empty so `checkout HEAD` / `checkout <current-branch>` populates
            // the index and materializes the worktree.
            let previous = if missing_index {
                None
            } else {
                let res = old_id
                    .map(|id| {
                        if force {
                            self.snapshot_tree(&mut reader, id, None)
                        } else {
                            self.indexed_snapshot(&mut reader, id, &source)
                        }
                    })
                    .transpose();
                // A missing detached HEAD has no base tree. Keep the actual old
                // object name for the HEAD compare-and-swap and reflog.
                match res {
                    Err(Error::Other(error))
                        if allow_revision
                            && matches!(old, Head::Detached(_))
                            && matches!(error.downcast_ref::<crate::store::Error>(), Some(crate::store::Error::MissingObject(id)) if Some(*id)==old_id) =>
                    {
                        None
                    }
                    result => result?,
                }
            };
            let destination_tree = destination
                .tree
                .map(|id| self.snapshot_tree(&mut reader, id, previous.as_ref()))
                .transpose()?
                .unwrap_or_default();
            let (target, directories) = destination_tree.into_parts();
            let old_tree = previous.map(|snapshot| snapshot.leaves).unwrap_or_default();
            (source, old_tree, target, directories)
        };
        let staged_overlay = source != old_tree;
        if receive.is_some() && staged_overlay {
            return Err(Error::UnsupportedCapability(
                "receive checkout requires a clean index",
            ));
        }
        let updates = if force {
            source
                .keys()
                .chain(target.keys())
                .cloned()
                .collect::<BTreeSet<_>>()
        } else {
            let mut updates = super::switch::changed_paths(&old_tree, &target);
            // An intent row is not a staged empty blob, even if its ID is
            // identical to the destination. Never overwrite that worktree
            // path or silently turn the placeholder into a tracked file.
            if !updates.is_empty()
                && let Some(row) = input
                    .entries
                    .iter()
                    .find(|row| row.intent_to_add && updates.contains(&row.path))
            {
                return Err(boxed(CheckoutConflict(
                    WorkflowError::ChangedPath(row.path.clone()).into(),
                )));
            }
            if staged_overlay {
                for path in &updates {
                    let staged = source.get(path);
                    if staged != target.get(path) && staged != old_tree.get(path) && !options.merge
                    {
                        return Err(boxed(CheckoutConflict(
                            WorkflowError::ChangedPath(path.clone()).into(),
                        )));
                    }
                }
                updates.retain(|path| source.get(path) != target.get(path));
            }
            updates
        };
        // Only carried-over index rows keep their stat data. In a forced
        // checkout every entry is replaced; in a normal checkout only rows
        // outside `updates` survive, so never stat or hash replaced files.
        if !force && !missing_index {
            let stale = super::index::stale_entries_except(&input, (wt, &self.store), |path| {
                updates.contains(path)
            });
            super::index::apply_stats(&mut input, stale);
        }
        let old_tree = if options.merge {
            old_tree
        } else {
            drop(old_tree);
            Tree::new()
        };
        let mut next = input
            .entries
            .iter()
            .map(crate::inspection::StoredEntry::kernel_entry)
            .filter(|entry| !updates.contains(entry.path))
            .collect::<Vec<_>>();
        let visibility = SparsePaths::classify(sparse.as_ref(), wt, &updates)?;
        next.extend(updates.iter().filter_map(|path| {
            let mut row = entry(path, *target.get(path)?);
            row.skip_worktree = visibility.skipped.contains(path);
            Some(row)
        }));
        next.sort_unstable_by_key(|entry| entry.path);
        // The target snapshot already passed name validation. Only a
        // staged overlay can introduce new case or file/directory aliases.
        if !force && staged_overlay {
            validate_names(self, next.iter().map(|entry| entry.path))?;
        }
        let paths = updates.difference(&visibility.outside).cloned().collect();
        let mut checkout = Checkout::branch(
            self,
            &source,
            &target,
            &paths,
            force || options.merge,
            overwrite_ignored,
            &db,
        )
        .map_err(|error| {
            if !force
                && matches!(&error, Error::Other(cause)
                if matches!(cause.downcast_ref(), Some(WorkflowError::ChangedPath(_))))
            {
                boxed(CheckoutConflict(error))
            } else {
                error
            }
        })?;
        let mut journal_target = None;
        if options.merge {
            let conflicts = checkout.merge_local(
                self,
                &old_tree,
                &source,
                &target,
                &paths,
                &db,
                &destination.label,
            )?;
            if !conflicts.is_empty() {
                next.retain(|entry| !conflicts.contains_key(entry.path));
                let mut jt = target.clone();
                let mut jt_modified = false;
                for path in &paths {
                    if let Some(stages) = conflicts.get(path) {
                        for (stage, leaf) in (1..=3).zip(stages) {
                            if let Some(leaf) = leaf {
                                next.push(Entry {
                                    stage,
                                    ..entry(path, *leaf)
                                });
                            }
                        }
                        if !target.contains_key(path)
                            && let Some(local_leaf) = stages[2]
                        {
                            jt.insert(path.clone(), local_leaf);
                            jt_modified = true;
                        }
                    }
                }
                if jt_modified {
                    journal_target = Some(jt);
                }
                next.sort_unstable_by_key(|entry| (entry.path, entry.stage));
            }
        }
        // Both sequences are path-sorted. Record the projected (smudged)
        // length, leaving inode and timestamps invalid until a real refresh.
        // A local merge can differ from its index blob.
        if !options.merge {
            let mut projected = checkout.projected_files().peekable();
            for row in &mut next {
                while projected
                    .peek()
                    .is_some_and(|(path, _, _)| *path < row.path)
                {
                    projected.next();
                }
                if let Some((path, leaf, len)) = projected.peek()
                    && *path == row.path
                    && row.oid == leaf.oid
                    && !row.skip_worktree
                {
                    row.stat[9] = *len as u32;
                }
            }
        }
        let bytes = crate::index_ext::policy::finish_with(
            &self.store,
            &self.git,
            snapshot.bytes(),
            if let Some(mut sparse_entries) = initial_sparse_entries {
                if !options.merge {
                    let mut projected = checkout.projected_files().peekable();
                    for row in &mut sparse_entries {
                        while projected
                            .peek()
                            .is_some_and(|(path, _, _)| *path < row.path.as_slice())
                        {
                            projected.next();
                        }
                        if let Some((path, leaf, len)) = projected.peek()
                            && *path == row.path.as_slice()
                            && row.id.oid() == leaf.oid
                            && !row.skip_worktree
                        {
                            row.stat.size = *len as u32;
                        }
                    }
                }
                let rows: Vec<_> = sparse_entries
                    .iter()
                    .map(crate::inspection::StoredEntry::kernel_entry)
                    .collect();
                let mut image = crate::inspection::encode_native_index_with_sparse(
                    &rows,
                    input.version.max(3),
                    self.hash(),
                    true,
                    &[],
                )?;
                image.extend_from_slice(
                    crate::inspection::hash_bytes(self.hash(), &image)?.as_slice(),
                );
                image
            } else if let Some(sparse_ref) = sparse.as_ref().filter(|s| s.is_sparse_index())
                && !next.iter().any(|row| row.stage != 0)
            {
                let stored: Vec<_> = next
                    .iter()
                    .copied()
                    .map(crate::inspection::StoredEntry::from)
                    .collect();
                sparse_ref.encode_stored_index(self, snapshot.bytes(), stored, &[])?
            } else {
                let image = encode_index_with(self.hash(), input.version, &next, &[])?;
                if next.len() == target.len()
                    && next.iter().zip(&target).all(|(row, (path, leaf))| {
                        row.path == path && row.stage == 0 && index_leaf(row) == *leaf
                    })
                {
                    crate::store::index::cache_tree::Cache::prime(self.hash(), image, &directories)?
                } else {
                    image
                }
            },
            crate::SplitRequest::Config,
            crate::UntrackedRequest::Config,
        )?;
        if receive.is_some() {
            checkout.require_clean_tree(self, wt, &source, &db)?;
        }
        drop(directories);
        let recursive = if options.recurse_submodules {
            Some(Repository {
                inner: crate::store::Repository::open_submodule(self.git.clone(), wt.clone())?,
            })
        } else {
            None
        };
        let children = super::submodule::checkout_children(recursive.as_ref(), &target, force)?;
        let donors = if options.merge {
            None
        } else {
            super::cow::Donors::discover(self, wt, true)?
        };
        // Release the 25k+ decoded index entries and `next` rows before peak
        // journal/worktree apply unless post-commit CoW donor repair needs them.
        let keep_next_for_donors = cfg!(any(target_os = "macos", target_os = "linux"))
            && receive.is_none()
            && (options.merge || donors.is_some());
        let next = if keep_next_for_donors {
            next
        } else {
            drop(next);
            input.entries.clear();
            input.entries.shrink_to_fit();
            Vec::new()
        };
        #[cfg(not(any(target_os = "macos", target_os = "linux")))]
        drop(next);
        drop(source);
        drop(old_tree);
        if let Some(id) = destination.tree {
            self.sync_object(id)?;
        }

        let old_label = match &old {
            Head::Branch(branch) => crate::branch_query::short_ref(branch).to_vec(),
            Head::Detached(id) => id.to_hex()?,
        };
        let message = if receive.is_some() {
            b"push: update checked-out branch".to_vec()
        } else {
            [
                b"checkout: moving from ".as_slice(),
                &old_label,
                b" to ",
                &destination.label,
            ]
            .concat()
        };
        let guard = self.worktrees_lock()?;
        let mut index_lock =
            LockFile::acquire_at(&self.git, b"index", crate::fsx::FsyncComponent::Index)?;
        snapshot.confirm(&self.git)?;
        // Forced checkout and switch --discard-changes never print carried
        // edits. Avoid a second index decode and a full anchored stat walk
        // solely for that optional display proof.
        let provable = !options.quiet
            && !force
            && !staged_overlay
            && sparse.is_none()
            && !options.merge
            && receive.is_none()
            && !db.has_replacements()
            && !crate::write::object::failpoint_active();
        let clean = std::thread::scope(|scope| -> Result<bool, Error> {
            let proof = std::cell::Cell::new(None);
            let apply = || {
                failpoint("switch.before-worktree")?;
                guard.confirm_ownership()?;
                snapshot.confirm(&self.git)?;
                index_lock.confirm_ownership()?;
                super::submodule::project_children(&children, force)?;
                checkout.confirm(wt)?;
                if journaled {
                    journal::save(
                        self,
                        (!detached_same).then_some((
                            &old,
                            old_id,
                            &destination,
                            message.as_slice(),
                        )),
                        &paths,
                        (journal_target.as_ref().unwrap_or(&target), &checkout),
                        &snapshot,
                        Some(&bytes),
                    )?;
                }
                checkout.apply_checkout_confirmed(wt, donors.as_ref())?;
                failpoint("switch.after-worktree")?;
                // The journal pins `bytes`. Recovery accepts this image as its
                // postimage because only stat fields differ.
                let refreshed = checkout.refreshed_index(self, &bytes)?;
                index_lock.write_all(refreshed.as_deref().unwrap_or(&bytes))?;
                index_lock.sync_content()?;
                // The worktree is final. Compare it while this thread waits for
                // the drive to flush the index and HEAD.
                if provable && let Ok(modified) = index_lock.modified() {
                    let image = refreshed.as_ref().unwrap_or(&bytes).clone();
                    let io = crate::fsx::current_io_scope();
                    proof.set(
                        std::thread::Builder::new()
                            .spawn_scoped(scope, move || {
                                let _guard = crate::fsx::enter_io_scope(io);
                                proven_clean_checkout(self, image, modified)
                            })
                            .ok(),
                    );
                }
                snapshot.confirm(&self.git)?;
                index_lock.publish_synced()?;
                failpoint("switch.after-index")
            };
            if detached_same {
                apply()?;
            } else {
                let publish = || {
                    if let Some(stack) = &stack {
                        self.publish_checkout_table(
                            stack,
                            &old,
                            old_id,
                            &destination,
                            &message,
                            apply,
                        )
                    } else {
                        self.publish_checkout_files(&old, old_id, &destination, &message, apply)
                    }
                };
                self.publish_tracking(&destination, publish)?;
            }
            // A failed or lost comparison proves nothing. Status reports why.
            Ok(proof
                .take()
                .is_some_and(|check| matches!(check.join(), Ok(Ok(true)))))
        })?;
        if journaled {
            journal::clear(self)?;
        }
        // Projection is committed. Optional maintenance cannot change its result.
        drop(guard);
        #[cfg(any(target_os = "macos", target_os = "linux"))]
        if receive.is_none() {
            let session = if options.merge {
                // Merge projection does not use donors. Only the completed,
                // stage-zero paths are eligible for optional maintenance.
                super::cow::Donors::discover(self, wt, true).ok().flatten()
            } else {
                donors
            };
            if let Some(session) = session {
                let _ = session.sampled_repair(self, next.len(), |i| next[i]);
            }
        }
        Ok(Switched::Done { clean })
    }

    /// O(changed) incremental checkout for ordinary branch/detached switches on
    /// a plain v2 index: diffs `old_oid` vs `dest_oid` directly by tree OID,
    /// checks conflicts and refreshes carried stats directly against `IndexView`
    /// without decoding owned `StoredEntry` rows or building full-repo `BTreeMap`s,
    /// splices only changed records into the raw index bytes, and updates `TREE`
    /// and checksum incrementally. Returns `Ok(None)` to fall back cleanly to
    /// the general path for sparse/split/v3/v4/case-folding-additions/etc.
    #[allow(clippy::too_many_arguments)]
    fn try_fast_incremental_checkout(
        &self,
        wt: &crate::fsx::Anchor,
        db: &crate::store::odb::ObjectDatabase,
        stack: Option<&Stack>,
        old: &Head,
        old_oid: Oid,
        destination: &Destination,
        dest_oid: Oid,
        snapshot: &IndexSnapshot,
        options: CheckoutOptions,
        journaled: bool,
        detached_same: bool,
        allow_revision: bool,
    ) -> Result<Option<Switched>, Error> {
        use crate::store::index::{Decoded, IndexView, cache_tree::Cache};
        let append_v2_record =
            |out: &mut Vec<u8>, row: &Entry<'_>, hash: rgit_kernel::oid::HashKind| {
                let start = out.len();
                for word in row.stat {
                    out.extend_from_slice(&word.to_be_bytes());
                }
                out.extend_from_slice(row.oid.as_bytes());
                let mut flags = row.path.len().min(0x0fff) as u16;
                flags |= (u16::from(row.stage) & 3) << 12;
                if row.assume_valid {
                    flags |= 0x8000;
                }
                out.extend_from_slice(&flags.to_be_bytes());
                out.extend_from_slice(row.path);
                let len = out.len() - start;
                let pad = 8 - (len % 8);
                out.resize(out.len() + pad, 0);
                let _ = hash;
            };

        let Some(raw_bytes) = snapshot.bytes() else {
            return Ok(None);
        };
        if !raw_bytes.starts_with(b"DIRC\0\0\0\x02") {
            return Ok(None);
        }
        if self.index_version(Some(raw_bytes))? != 2 {
            return Ok(None);
        }
        if !crate::index_ext::policy::IndexPolicy::read(&self.store)?.keeps_plain_image() {
            return Ok(None);
        }
        let (view, diff_res) = match IndexView::read_for_update(
            raw_bytes.to_vec(),
            self.hash(),
            snapshot.modified(),
            |_| {
                let mut reader = crate::store::odb::ReadSession::new(db);
                self.diff_checkout_trees(&mut reader, old_oid, dest_oid)
            },
        )? {
            Decoded::View((view, diff_res)) => (view, diff_res),
            Decoded::Sparse(_) => return Ok(None),
        };
        if !view.fully_staged() {
            if (0..view.len()).any(|i| view.stage(i) != 0) {
                return Err(Error::UnmergedIndex);
            }
            return Ok(None);
        }
        let extensions = crate::index_ext::extensions(view.extension_bytes())?;
        if extensions
            .iter()
            .any(|(tag, _)| matches!(tag, b"UNTR" | b"REUC"))
        {
            return Ok(None);
        }

        let mut diff = match diff_res {
            Err(Error::Other(error))
                if allow_revision
                    && matches!(old, Head::Detached(_))
                    && matches!(
                        error.downcast_ref::<crate::store::Error>(),
                        Some(crate::store::Error::MissingObject(id)) if *id == old_oid
                    ) =>
            {
                return Ok(None);
            }
            result => result?,
        };

        // Same-tree switches (including `checkout --detach HEAD`) still run
        // index fsync policy and COW donor sampling in the general path.
        if diff.changed.is_empty() {
            return Ok(None);
        }

        let root_tree_matches_old = view
            .extension(b"TREE")
            .and_then(|data| crate::status::cache_tree::CacheTree::parse(data, self.hash()))
            .and_then(|tree| tree.nodes.first().and_then(|n| n.valid))
            .is_some_and(|(count, id)| count == view.len() && id.oid() == diff.old_root);

        let mut updates = BTreeSet::new();
        let mut source_sub = Tree::new();
        let mut target_sub = Tree::new();
        let mut added_paths: Vec<Vec<u8>> = Vec::new();
        let mut removed_paths: BTreeSet<Vec<u8>> = BTreeSet::new();
        let mut saw_staged_diff = false;

        for (path, (old_leaf, new_leaf)) in std::mem::take(&mut diff.changed) {
            let staged = view.stage_zero(&path);
            if staged.is_some_and(|row| row.intent_to_add) {
                return Err(boxed(CheckoutConflict(
                    WorkflowError::ChangedPath(path).into(),
                )));
            }
            let staged_leaf = staged.map(|row| Leaf {
                mode: row.mode,
                oid: row.id.oid(),
            });
            if staged_leaf != old_leaf {
                saw_staged_diff = true;
            }
            if staged_leaf != new_leaf && staged_leaf != old_leaf {
                return Err(boxed(CheckoutConflict(
                    WorkflowError::ChangedPath(path).into(),
                )));
            }
            if staged_leaf == new_leaf {
                continue;
            }
            if let Some(leaf) = staged_leaf {
                source_sub.insert(path.clone(), leaf);
            }
            if let Some(leaf) = new_leaf {
                target_sub.insert(path.clone(), leaf);
                if staged_leaf.is_none() {
                    added_paths.push(path.clone());
                }
            } else if staged_leaf.is_some() {
                removed_paths.insert(path.clone());
            }
            updates.insert(path);
        }

        if !added_paths.is_empty() && (self.store.settings().ignore_case || cfg!(windows)) {
            return Ok(None);
        }
        for path in &added_paths {
            let path = path.as_slice();
            crate::inspection::validate_path(path)?;
            for parent in super::branch::parents(path) {
                if view.stage_zero(parent).is_some() && !removed_paths.contains(parent) {
                    return Err(WorkflowError::ChangedPath(parent.to_vec()).into());
                }
            }
            let (lo, hi) = view.directory_range(path);
            if (lo..hi).any(|pos| !removed_paths.contains(view.path(pos))) {
                return Err(WorkflowError::ChangedPath(path.to_vec()).into());
            }
        }
        drop(added_paths);
        drop(removed_paths);
        let mut attr_dirs = BTreeSet::from([b"".as_slice()]);
        attr_dirs.extend(updates.iter().flat_map(|p| super::branch::parents(p)));
        for dir in attr_dirs {
            let attr_path = join(dir, b".gitattributes");
            if !updates.contains(&attr_path)
                && let Some(row) = view.stage_zero(&attr_path)
            {
                let leaf = Leaf {
                    mode: row.mode,
                    oid: row.id.oid(),
                };
                source_sub.entry(attr_path.clone()).or_insert(leaf);
                target_sub.entry(attr_path).or_insert(leaf);
            }
        }

        let stale = super::index::stale_view_entries_except(
            &view,
            self.hash(),
            (wt, &self.store),
            |path| updates.contains(path),
        );
        let checkout = Checkout::branch_immediate(
            self,
            &source_sub,
            &target_sub,
            &updates,
            options.overwrite_ignored,
            db,
        )
        .map_err(|error| {
            if matches!(&error, Error::Other(cause)
                if matches!(cause.downcast_ref(), Some(WorkflowError::ChangedPath(_))))
            {
                boxed(CheckoutConflict(error))
            } else {
                error
            }
        })?;

        let mut projected_lens: BTreeMap<&[u8], u32> = BTreeMap::new();
        for (path, leaf, len) in checkout.projected_files() {
            if target_sub.get(path).is_some_and(|t| t.oid == leaf.oid) {
                projected_lens.insert(path, len as u32);
            }
        }

        let original = view.image();
        let records_end = view.record_offset(view.len());
        let mut out = Vec::with_capacity(original.len().saturating_add(4096));
        out.extend_from_slice(&original[..12]);
        let mut cursor = 12usize;
        let mut first_dirty = records_end;
        let mut new_count = 0u32;
        let mut installed_offsets: Vec<(Vec<u8>, usize)> = Vec::with_capacity(updates.len());
        let mut delta_spans: Vec<journal::IndexDeltaSpan> = Vec::with_capacity(updates.len() + 4);
        let push_span = |spans: &mut Vec<journal::IndexDeltaSpan>,
                         old_lo: usize,
                         old_hi: usize,
                         new_lo: usize,
                         new_hi: usize| {
            if let Some(last) = spans.last_mut()
                && last.old_hi == old_lo
                && last.new_hi == new_lo
            {
                last.old_hi = old_hi;
                last.new_hi = new_hi;
            } else {
                spans.push(journal::IndexDeltaSpan {
                    old_lo,
                    old_hi,
                    new_lo,
                    new_hi,
                });
            }
        };
        let mut stale_iter = stale.iter().copied().peekable();
        let mut upd_iter = updates.iter().peekable();
        let mut pos = 0usize;
        let mut cache_tree = Cache::read(&view, self.hash());
        if let Some(cache) = &mut cache_tree {
            for path in &updates {
                cache.invalidate(path);
            }
        }

        while pos < view.len() || upd_iter.peek().is_some() {
            let next_upd = upd_iter.peek().copied();
            let cur_path = (pos < view.len()).then(|| view.path(pos));
            match (cur_path, next_upd) {
                (Some(cp), Some(up)) if up.as_slice() < cp => {
                    let Some(up) = upd_iter.next() else {
                        break;
                    };
                    if let Some(&leaf) = target_sub.get(up) {
                        let start = view.record_offset(pos);
                        if start > cursor {
                            out.extend_from_slice(&original[cursor..start]);
                            cursor = start;
                        }
                        let mut row = entry(up, leaf);
                        if let Some(&len) = projected_lens.get(up.as_slice()) {
                            row.stat[9] = len;
                        }
                        let rec_offset = out.len();
                        first_dirty = first_dirty.min(rec_offset);
                        append_v2_record(&mut out, &row, self.hash());
                        push_span(&mut delta_spans, start, start, rec_offset, out.len());
                        installed_offsets.push((up.clone(), rec_offset));
                        new_count = new_count
                            .checked_add(1)
                            .ok_or(Error::UnsupportedCapability("index entry count"))?;
                    }
                }
                (Some(cp), Some(up)) if up.as_slice() == cp => {
                    let Some(up) = upd_iter.next() else {
                        break;
                    };
                    while stale_iter.peek().is_some_and(|&(si, _)| si <= pos) {
                        stale_iter.next();
                    }
                    let start = view.record_offset(pos);
                    let end = view.record_offset(pos + 1);
                    if start > cursor {
                        out.extend_from_slice(&original[cursor..start]);
                    }
                    let rec_offset = out.len();
                    first_dirty = first_dirty.min(rec_offset);
                    if let Some(&leaf) = target_sub.get(up) {
                        let mut row = entry(up, leaf);
                        if let Some(&len) = projected_lens.get(up.as_slice()) {
                            row.stat[9] = len;
                        }
                        append_v2_record(&mut out, &row, self.hash());
                        installed_offsets.push((up.clone(), rec_offset));
                        new_count = new_count
                            .checked_add(1)
                            .ok_or(Error::UnsupportedCapability("index entry count"))?;
                    }
                    push_span(&mut delta_spans, start, end, rec_offset, out.len());
                    cursor = end;
                    pos += 1;
                }
                (Some(_), _) => {
                    if let Some((_, new_stat)) = stale_iter.next_if(|&(si, _)| si == pos) {
                        let start = view.record_offset(pos);
                        let end = view.record_offset(pos + 1);
                        if start > cursor {
                            out.extend_from_slice(&original[cursor..start]);
                        }
                        let rec_offset = out.len();
                        first_dirty = first_dirty.min(rec_offset);
                        out.extend_from_slice(&original[start..end]);
                        super::index::stat::write_stat_at(&mut out, rec_offset, new_stat)?;
                        push_span(&mut delta_spans, start, end, rec_offset, out.len());
                        cursor = end;
                    }
                    new_count = new_count
                        .checked_add(1)
                        .ok_or(Error::UnsupportedCapability("index entry count"))?;
                    pos += 1;
                }
                (None, Some(_)) => {
                    let Some(up) = upd_iter.next() else {
                        break;
                    };
                    if let Some(&leaf) = target_sub.get(up) {
                        if records_end > cursor {
                            out.extend_from_slice(&original[cursor..records_end]);
                            cursor = records_end;
                        }
                        let mut row = entry(up, leaf);
                        if let Some(&len) = projected_lens.get(up.as_slice()) {
                            row.stat[9] = len;
                        }
                        let rec_offset = out.len();
                        first_dirty = first_dirty.min(rec_offset);
                        append_v2_record(&mut out, &row, self.hash());
                        push_span(
                            &mut delta_spans,
                            records_end,
                            records_end,
                            rec_offset,
                            out.len(),
                        );
                        installed_offsets.push((up.clone(), rec_offset));
                        new_count = new_count
                            .checked_add(1)
                            .ok_or(Error::UnsupportedCapability("index entry count"))?;
                    }
                }
                (None, None) => break,
            }
        }
        if records_end > cursor {
            out.extend_from_slice(&original[cursor..records_end]);
        }
        if new_count != view.len() as u32 {
            first_dirty = 8;
            delta_spans.insert(
                0,
                journal::IndexDeltaSpan {
                    old_lo: 8,
                    old_hi: 12,
                    new_lo: 8,
                    new_hi: 12,
                },
            );
        }
        out[8..12].copy_from_slice(&new_count.to_be_bytes());
        let new_records_end = out.len();
        if let Some(mut cache) = cache_tree {
            if root_tree_matches_old && !saw_staged_diff && updates.len() < view.len() / 8 {
                // O(updates * depth * log N) incremental cache-tree update:
                // compute exact per-directory entry count deltas and apply
                // authenticated new directory OIDs without scanning all rows.
                let mut dir_deltas: std::collections::HashMap<&[u8], isize> =
                    std::collections::HashMap::new();
                for path in &updates {
                    let was_present = source_sub.contains_key(path);
                    let now_present = target_sub.contains_key(path);
                    let delta = isize::from(now_present) - isize::from(was_present);
                    if delta != 0 {
                        *dir_deltas.entry(b"").or_insert(0) += delta;
                        for parent in super::branch::parents(path) {
                            *dir_deltas.entry(parent).or_insert(0) += delta;
                        }
                    }
                }
                // Drop directories whose entire contents were removed.
                let mut maybe_empty: Vec<&[u8]> = dir_deltas
                    .iter()
                    .filter(|&(&dir, &d)| !dir.is_empty() && d < 0)
                    .map(|(&dir, _)| dir)
                    .collect();
                maybe_empty.sort_unstable_by_key(|a| std::cmp::Reverse(a.len()));
                for dir in maybe_empty {
                    let (lo, hi) = view.directory_range(dir);
                    let next = (hi - lo) as isize + dir_deltas[dir];
                    if next <= 0 && !diff.new_dirs.contains_key(dir) {
                        let mut parts = dir.split(|&b| b == b'/');
                        if let Some(leaf) = parts.next_back() {
                            let mut idx = 0usize;
                            let mut ok = true;
                            for part in parts {
                                if let Some(&child) = cache.dirs[idx].children.get(part) {
                                    idx = child;
                                } else {
                                    ok = false;
                                    break;
                                }
                            }
                            if ok {
                                cache.dirs[idx].children.remove(leaf);
                            }
                        }
                    }
                }
                for (dir, &oid) in &diff.new_dirs {
                    let (lo, hi) = view.directory_range(dir);
                    let delta = dir_deltas.get(dir.as_slice()).copied().unwrap_or(0);
                    let next_count = (hi - lo) as isize + delta;
                    if next_count > 0 {
                        let mut idx = 0usize;
                        for name in dir.split(|&b| b == b'/').filter(|p| !p.is_empty()) {
                            idx = if let Some(&child) = cache.dirs[idx].children.get(name) {
                                child
                            } else {
                                let next = cache.dirs.len();
                                cache
                                    .dirs
                                    .push(crate::store::index::cache_tree::Directory::default());
                                cache.dirs[idx].children.insert(name.to_vec(), next);
                                next
                            };
                        }
                        cache.dirs[idx].cached = Some((next_count as usize, oid.into()));
                    }
                }
            } else {
                let mut p = 0usize;
                let mut u = updates.iter().peekable();
                let row_iter = std::iter::from_fn(|| {
                    loop {
                        let cp = (p < view.len()).then(|| view.path(p));
                        let up = u.peek().copied();
                        match (cp, up) {
                            (Some(cp), Some(up)) if up.as_slice() < cp => {
                                let up = u.next()?;
                                if let Some(&leaf) = target_sub.get(up) {
                                    return Some(crate::store::index::EntryRef {
                                        path: up.as_slice(),
                                        mode: leaf.mode,
                                        id: leaf.oid.into(),
                                        stage: 0,
                                        assume_valid: false,
                                        skip_worktree: false,
                                        intent_to_add: false,
                                        stat: Default::default(),
                                    });
                                }
                            }
                            (Some(cp), Some(up)) if up.as_slice() == cp => {
                                let up = u.next()?;
                                p += 1;
                                if let Some(&leaf) = target_sub.get(up) {
                                    return Some(crate::store::index::EntryRef {
                                        path: up.as_slice(),
                                        mode: leaf.mode,
                                        id: leaf.oid.into(),
                                        stage: 0,
                                        assume_valid: false,
                                        skip_worktree: false,
                                        intent_to_add: false,
                                        stat: Default::default(),
                                    });
                                }
                            }
                            (Some(_), _) => {
                                let cur = view.get(p);
                                p += 1;
                                return cur;
                            }
                            (None, Some(_)) => {
                                let up = u.next()?;
                                if let Some(&leaf) = target_sub.get(up) {
                                    return Some(crate::store::index::EntryRef {
                                        path: up.as_slice(),
                                        mode: leaf.mode,
                                        id: leaf.oid.into(),
                                        stage: 0,
                                        assume_valid: false,
                                        skip_worktree: false,
                                        intent_to_add: false,
                                        stat: Default::default(),
                                    });
                                }
                            }
                            (None, None) => return None,
                        }
                    }
                });
                cache.bind(row_iter);
                if root_tree_matches_old && !saw_staged_diff {
                    for (dir, &oid) in &diff.new_dirs {
                        let mut idx = 0usize;
                        let mut ok = true;
                        for name in dir.split(|&b| b == b'/').filter(|p| !p.is_empty()) {
                            if let Some(&child) = cache.dirs[idx].children.get(name) {
                                idx = child;
                            } else {
                                ok = false;
                                break;
                            }
                        }
                        if ok && !cache.dirs[idx].rows.is_empty() {
                            cache.dirs[idx].cached = Some((cache.dirs[idx].rows.len(), oid.into()));
                        }
                    }
                }
            }
            let tree_ext = cache.extension()?;
            out.extend_from_slice(&tree_ext);
        }
        let min_installed = installed_offsets
            .iter()
            .map(|(_, off)| *off)
            .min()
            .unwrap_or(out.len());
        // When `first_dirty` is earlier than `min_installed` (for example,
        // byte 8 when entry count changes, or an earlier deleted file), save
        // a checksum state right at `min_installed` during the first pass so
        // post-install stat patching never re-hashes `out[..min_installed]`.
        let (digest, post_install_checkpoint) = if first_dirty < 128 * 1024
            && min_installed >= 64 * 1024
            && min_installed < out.len()
        {
            let mut hasher = crate::store::loose::Checksum::new(self.hash());
            hasher.update(&out[..min_installed]);
            let saved = match &hasher {
                crate::store::loose::Checksum::Sha1(h) => {
                    crate::store::loose::Checksum::Sha1(h.clone())
                }
                crate::store::loose::Checksum::Sha256(h) => {
                    crate::store::loose::Checksum::Sha256(h.clone())
                }
            };
            hasher.update(&out[min_installed..]);
            (
                ObjectId::from(hasher.finish()?),
                Some((min_installed, saved)),
            )
        } else {
            (view.updated_checksum_from(&out, first_dirty)?, None)
        };
        out.extend_from_slice(digest.as_slice());
        // Diff the extension + checksum tail (`records_end..`) via common
        // prefix/suffix so unchanged TREE subtrees are copied rather than stored.
        {
            let old_tail = &original[records_end..];
            let new_tail = &out[new_records_end..];
            let min_t = old_tail.len().min(new_tail.len());
            let mut tp = 0usize;
            while tp + 64 <= min_t && old_tail[tp..tp + 64] == new_tail[tp..tp + 64] {
                tp += 64;
            }
            while tp < min_t && old_tail[tp] == new_tail[tp] {
                tp += 1;
            }
            // Keep the trailing checksum outside the shared suffix.
            let width = self.hash().byte_len();
            let old_body_tail = old_tail.len().saturating_sub(width);
            let new_body_tail = new_tail.len().saturating_sub(width);
            let tp_body = tp.min(old_body_tail).min(new_body_tail);
            let rem_min = (old_body_tail - tp_body).min(new_body_tail - tp_body);
            let mut ts = 0usize;
            while ts + 64 <= rem_min
                && old_tail[old_body_tail - ts - 64..old_body_tail - ts]
                    == new_tail[new_body_tail - ts - 64..new_body_tail - ts]
            {
                ts += 64;
            }
            while ts < rem_min
                && old_tail[old_body_tail - ts - 1] == new_tail[new_body_tail - ts - 1]
            {
                ts += 1;
            }
            if ts > 64 {
                push_span(
                    &mut delta_spans,
                    records_end + tp_body,
                    records_end + old_body_tail - ts,
                    new_records_end + tp_body,
                    new_records_end + new_body_tail - ts,
                );
                push_span(
                    &mut delta_spans,
                    original.len() - width,
                    original.len(),
                    out.len() - width,
                    out.len(),
                );
            } else {
                push_span(
                    &mut delta_spans,
                    records_end + tp_body,
                    original.len(),
                    new_records_end + tp_body,
                    out.len(),
                );
            }
        }
        let mut bytes = out;

        let donors = super::cow::Donors::discover(self, wt, true)?;
        drop(source_sub);
        self.sync_object(dest_oid)?;

        let old_label = match old {
            Head::Branch(branch) => crate::branch_query::short_ref(branch).to_vec(),
            Head::Detached(id) => id.to_hex()?,
        };
        let message = [
            b"checkout: moving from ".as_slice(),
            &old_label,
            b" to ",
            &destination.label,
        ]
        .concat();
        let guard = self.worktrees_lock()?;
        let mut index_lock =
            LockFile::acquire_at(&self.git, b"index", crate::fsx::FsyncComponent::Index)?;
        snapshot.confirm(&self.git)?;
        let provable = !options.quiet
            && root_tree_matches_old
            && !saw_staged_diff
            && !crate::write::object::failpoint_active();
        let clean = std::thread::scope(|scope| -> Result<bool, Error> {
            let proof = std::cell::Cell::new(None);
            let apply = || {
                failpoint("switch.before-worktree")?;
                guard.confirm_ownership()?;
                snapshot.confirm(&self.git)?;
                index_lock.confirm_ownership()?;
                checkout.confirm(wt).map_err(|error| {
                    // When failpoints are active, `branch_immediate` already ran
                    // pre-lock conflict checks via `Checkout::branch`; any
                    // `ChangedPath` after `switch.before-worktree` is a race.
                    if !crate::write::object::failpoint_active()
                        && matches!(&error, Error::Other(cause)
                            if matches!(cause.downcast_ref(), Some(WorkflowError::ChangedPath(_))))
                    {
                        boxed(CheckoutConflict(error))
                    } else {
                        error
                    }
                })?;
                if journaled {
                    journal::save_with_delta(
                        self,
                        (!detached_same).then_some((
                            old,
                            Some(old_oid),
                            destination,
                            message.as_slice(),
                        )),
                        &updates,
                        (&target_sub, &checkout),
                        snapshot,
                        Some(&bytes),
                        Some(&delta_spans),
                    )?;
                }
                checkout.apply_checkout_confirmed(wt, donors.as_ref())?;
                failpoint("switch.after-worktree")?;
                checkout.patch_installed_at_offsets(
                    &mut bytes,
                    self.hash(),
                    &view,
                    &installed_offsets,
                    first_dirty,
                    post_install_checkpoint,
                )?;
                index_lock.write_all(&bytes)?;
                index_lock.sync_content()?;
                if provable && let Ok(modified) = index_lock.modified() {
                    let image = bytes.clone();
                    let io = crate::fsx::current_io_scope();
                    proof.set(
                        std::thread::Builder::new()
                            .spawn_scoped(scope, move || {
                                let _guard = crate::fsx::enter_io_scope(io);
                                proven_clean_checkout(self, image, modified)
                            })
                            .ok(),
                    );
                }
                snapshot.confirm(&self.git)?;
                index_lock.publish_synced()?;
                failpoint("switch.after-index")
            };
            if detached_same {
                apply()?;
            } else {
                let publish = || {
                    if let Some(stack) = stack {
                        self.publish_checkout_table(
                            stack,
                            old,
                            Some(old_oid),
                            destination,
                            &message,
                            apply,
                        )
                    } else {
                        self.publish_checkout_files(
                            old,
                            Some(old_oid),
                            destination,
                            &message,
                            apply,
                        )
                    }
                };
                self.publish_tracking(destination, publish)?;
            }
            Ok(proof
                .take()
                .is_some_and(|check| matches!(check.join(), Ok(Ok(true)))))
        })?;
        if journaled {
            journal::clear(self)?;
        }
        drop(guard);
        Ok(Some(Switched::Done { clean }))
    }

    fn checkout_unborn(&self, old: &Head, name: &[u8], stack: Option<&Stack>) -> Result<(), Error> {
        let target = branch_name(name)?;
        let Head::Branch(old_name) = old else {
            return Err(WorkflowError::Malformed("unborn checkout requires symbolic HEAD").into());
        };
        let guard = self.worktrees_lock()?;
        self.require_unused(&target, old_name == &target)?;
        self.check_head(old, None)?;
        if let Some(stack) = stack {
            for reference in self
                .store
                .query_refs(|name| name.starts_with(b"refs/heads/"), false)?
            {
                if reference.name == target
                    || super::branch::is_parent(&reference.name, &target)
                    || super::branch::is_parent(&target, &reference.name)
                {
                    return Err(WorkflowError::Conflict(target).into());
                }
            }
            let changes = [Change {
                name: HEAD.to_vec(),
                expected: Some(RefValue::Symbolic(old_name.clone())),
                value: RefValue::Symbolic(target.clone()),
            }];
            stack
                .update_scripting(
                    &changes,
                    &[],
                    &[(old_name.clone(), None), (target, None)],
                    self.store.settings().ignore_case,
                    || guard.confirm_ownership().map_err(Into::into),
                )
                .map_err(boxed)
        } else {
            self.preflight_new_branch(&target)?;
            let mut lock = self.store.lock_ref(&self.git, HEAD)?;
            self.check_head(old, None)?;
            self.preflight_new_branch(&target)?;
            lock.write_all(&Head::Branch(target).encode()?)?;
            guard.confirm_ownership()?;
            lock.commit()
        }
    }

    fn publish_tracking(
        &self,
        destination: &Destination,
        publish: impl FnOnce() -> Result<(), Error>,
    ) -> Result<(), Error> {
        if let Some(tracking) = &destination.tracking {
            self.edit_config_with(
                |config| {
                    Ok((
                        tracking_edits(config, &destination.label, Some(tracking))?,
                        (),
                    ))
                },
                |()| publish(),
            )?;
            Ok(())
        } else {
            publish()
        }
    }

    fn publish_checkout_files(
        &self,
        old: &Head,
        old_id: Option<Oid>,
        new: &Destination,
        message: &[u8],
        apply: impl FnOnce() -> Result<(), Error>,
    ) -> Result<(), Error> {
        preflight_path(&self.git, b"logs/HEAD")?;
        let signature = self.log_identity()?;
        if let Head::Branch(name) = &new.head {
            if !new.shared {
                self.require_unused(name, *old == new.head)?;
            }
            if new.id.is_some() && new.write_branch == Some(None) {
                self.prepare_branch(name)?;
            }
        }
        let mut head_lock = self.store.lock_ref(&self.git, HEAD)?;
        self.check_head(old, old_id)?;
        let mut branch_lock = match &new.head {
            Head::Branch(name) if new.id.is_none() => {
                // An orphan branch stays unborn: no lock (its directories
                // may not exist), only the absence check under HEAD's lock.
                self.check_branch(name, None)?;
                None
            }
            Head::Branch(name) => Some(self.lock_branch(name, new.write_branch.unwrap_or(new.id))?),
            Head::Detached(_) => None,
        };
        let source_lock = match old {
            Head::Branch(name) if *old != new.head && old_id.is_some() => {
                Some(self.lock_branch(name, old_id)?)
            }
            Head::Branch(_) | Head::Detached(_) => None,
        };
        head_lock.write_all(&new.head.encode()?)?;
        head_lock.sync_content()?;
        create_ref_dirs(&self.git, b"logs/HEAD")?;
        if let (Some(_), Some(lock), Some(id)) = (new.write_branch, &mut branch_lock, new.id) {
            lock.write_all(&direct(id)?)?;
            lock.sync_content()?;
        }
        let packed_lock = self.store.lock_ref(&self.common, b"packed-refs")?;
        self.check_head(old, old_id)?;
        head_lock.confirm_ownership()?;
        packed_lock.confirm_ownership()?;
        if let Head::Branch(name) = &new.head {
            self.check_branch(name, new.write_branch.unwrap_or(new.id))?;
        }
        super::branch::confirm(&branch_lock)?;
        super::branch::confirm(&source_lock)?;
        apply()?;
        head_lock.confirm_ownership()?;
        if let (Some(expected), Head::Branch(name), Some(lock), Some(id)) =
            (new.write_branch, &new.head, branch_lock, new.id)
        {
            lock.confirm_ownership()?;
            create_ref_dirs(&self.common, &join(b"logs", name))?;
            self.append_log(
                &self.common,
                name,
                expected,
                id,
                &signature,
                b"branch: checkout",
            )?;
            publish_logged(lock)?;
        }
        let Some(id) = new.id else {
            // Like C Git, pointing HEAD at an unborn branch logs nothing.
            if let Head::Branch(name) = &new.head {
                self.check_branch(name, None)?;
            }
            return head_lock.commit();
        };
        self.append_log(&self.git, HEAD, old_id, id, &signature, message)?;
        publish_logged(head_lock)
    }

    fn publish_checkout_table(
        &self,
        stack: &Stack,
        old: &Head,
        old_id: Option<Oid>,
        new: &Destination,
        message: &[u8],
        apply: impl FnOnce() -> Result<(), Error>,
    ) -> Result<(), Error> {
        let bytes = |id: Oid| id.as_bytes().to_vec();
        let direct = |id| RefValue::Direct(bytes(id));
        let value = |head: &Head| match head {
            Head::Branch(name) => RefValue::Symbolic(name.clone()),
            Head::Detached(id) => direct(*id),
        };
        let mut changes = vec![Change {
            name: HEAD.to_vec(),
            expected: Some(value(old)),
            value: value(&new.head),
        }];
        let mut checks = Vec::new();
        let mut log = self.table_log(message)?;
        if let Some(id) = old_id {
            log.old = bytes(id);
        }
        let mut logs = Vec::new();
        if let Some(id) = new.id {
            log.new = bytes(id);
            logs.push(LogChange {
                name: HEAD.to_vec(),
                value: Some(log.clone()),
            });
        }
        if let Head::Branch(name) = old {
            checks.push((name.clone(), old_id.map(direct)));
        }
        if let Head::Branch(name) = &new.head {
            if !new.shared {
                self.require_unused(name, *old == new.head)?;
            }
            if let (Some(expected), Some(id)) = (new.write_branch, new.id) {
                changes.push(Change {
                    name: name.clone(),
                    expected: expected.map(direct),
                    value: direct(id),
                });
                log.old = expected.map_or_else(|| vec![0; self.hash().byte_len()], bytes);
                log.message = b"branch: checkout".to_vec();
                logs.push(LogChange {
                    name: name.clone(),
                    value: Some(log),
                });
            } else {
                checks.push((name.clone(), new.id.map(direct)));
            }
        }
        stack
            .update_scripting(
                &changes,
                &logs,
                &checks,
                self.store.settings().ignore_case,
                || apply().map_err(Into::into),
            )
            .map_err(|error| match error {
                crate::reftable::Error::Filesystem(inner) => inner,
                other => boxed(other),
            })
    }

    pub fn checkout_paths(
        &self,
        paths: &[Vec<u8>],
        revision: Option<&[u8]>,
        stage: CheckoutStage,
        force: bool,
    ) -> Result<(), Error> {
        self.checkout_paths_counted(paths, revision, stage, force)
            .map(|_| ())
    }

    /// Check out paths and return how many merge conflicts were re-created.
    pub fn checkout_paths_counted(
        &self,
        paths: &[Vec<u8>],
        revision: Option<&[u8]>,
        stage: CheckoutStage,
        force: bool,
    ) -> Result<usize, Error> {
        self.checkout_paths_with_overlay(paths, revision, stage, force, true)
    }

    pub fn checkout_paths_with_overlay(
        &self,
        paths: &[Vec<u8>],
        revision: Option<&[u8]>,
        stage: CheckoutStage,
        force: bool,
        overlay: bool,
    ) -> Result<usize, Error> {
        let _fsync = self.store.enter_fsync_policy()?;
        let _operation = crate::write::Advisory::acquire(&self.git, journal::GUARD)?;
        if journal::recover(self)? {
            return Ok(0);
        }
        let merge = matches!(
            stage,
            CheckoutStage::Merge | CheckoutStage::MergeWithStyle(_)
        );
        if merge && revision.is_some() {
            return Err(Error::UnsupportedCapability(
                "checkout --merge with a tree-ish",
            ));
        }
        let wt = self.workdir()?;
        let snapshot = IndexSnapshot::read(&self.git)?;
        let sparse = SparseWorking::for_local(self)?;
        let input = snapshot.decode_for_projection(self, sparse.is_some())?;
        let mut resolve_undo = input.resolve_undo.clone();
        let mut recreated = BTreeMap::<Vec<u8>, ([Option<Leaf>; 3], bool)>::new();
        let mut source = Tree::new();
        let mut stages = BTreeMap::<_, BTreeMap<_, _>>::new();
        for value in input
            .entries
            .iter()
            .map(crate::inspection::StoredEntry::kernel_entry)
        {
            check_checkout_entry(&value, sparse.is_some(), false)?;
            let leaf = index_leaf(&value);
            source.entry(value.path.to_vec()).or_insert(leaf);
            stages
                .entry(value.path)
                .or_default()
                .insert(value.stage, leaf);
        }
        let db = self.store.object_database()?;
        let mut reader = crate::store::odb::ReadSession::new(&db);
        let mut target = match revision {
            Some(revision) => {
                let oid = self.store.resolve(revision)?;
                let (tree, _) = db.peel(oid, ObjectKind::Tree)?;
                self.flatten_tree(&db, tree)?
            }
            None => source.clone(),
        };
        let specs = if revision.is_some() && overlay {
            select_paths(self, paths, &target, &target)?
        } else {
            select_paths(self, paths, &source, &target)?
        };
        let visibility = SparsePaths::classify(sparse.as_ref(), wt, &specs)?;
        let mut selected: BTreeSet<_> = specs.difference(&visibility.outside).cloned().collect();
        if selected.is_empty() && !specs.is_empty() {
            return Err(Error::UnsupportedCapability(
                "checkout path outside sparse projection",
            ));
        }
        if revision.is_none() {
            for path in selected.clone() {
                let versions = &stages[path.as_slice()];
                if merge {
                    let recorded = if versions.contains_key(&0) {
                        resolve_undo.take(&path).map(|record| {
                            record
                                .stages
                                .map(|slot| slot.map(|(mode, oid)| Leaf { mode, oid }))
                        })
                    } else {
                        None
                    };
                    let restored = recorded.is_some();
                    let conflict = recorded.or_else(|| {
                        (!versions.contains_key(&0))
                            .then(|| [1, 2, 3].map(|stage| versions.get(&stage).copied()))
                    });
                    if let Some(conflict) = conflict {
                        recreated.insert(path, (conflict, restored));
                        continue;
                    }
                }
                if let Some(leaf) = versions.get(&0) {
                    target.insert(path, *leaf);
                    continue;
                }
                let version = match stage {
                    CheckoutStage::Index
                    | CheckoutStage::Merge
                    | CheckoutStage::MergeWithStyle(_) => None,
                    CheckoutStage::Ours => versions.get(&2),
                    CheckoutStage::Theirs => versions.get(&3),
                };
                if let Some(leaf) = version {
                    target.insert(path, *leaf);
                } else if !overlay && matches!(stage, CheckoutStage::Ours | CheckoutStage::Theirs) {
                    target.remove(&path);
                } else if force {
                    selected.remove(&path);
                } else {
                    return Err(WorkflowError::ChangedPath(path).into());
                }
            }
        }
        let bytes = if revision.is_some() {
            let mut next = input
                .entries
                .iter()
                .map(crate::inspection::StoredEntry::kernel_entry)
                .filter(|entry| !selected.contains(entry.path))
                .collect::<Vec<_>>();
            next.extend(
                selected
                    .iter()
                    .filter_map(|path| Some(entry(path, *target.get(path)?))),
            );
            next.sort_unstable_by(|left, right| {
                (left.path, left.stage).cmp(&(right.path, right.stage))
            });
            validate_names(self, next.iter().map(|entry| entry.path))?;
            let records = input.resolve_undo.after_entries(&next);
            Some(crate::index_ext::policy::finish_with(
                &self.store,
                &self.git,
                snapshot.bytes(),
                encode_index_with(self.hash(), input.version, &next, &records)?,
                crate::SplitRequest::Config,
                crate::UntrackedRequest::Config,
            )?)
        } else if recreated.values().any(|(_, restored)| *restored) {
            let mut next = input
                .entries
                .iter()
                .map(crate::inspection::StoredEntry::kernel_entry)
                .filter(|entry| {
                    !recreated
                        .get(entry.path)
                        .is_some_and(|(_, restored)| *restored)
                })
                .collect::<Vec<_>>();
            for (path, (conflict, restored)) in &recreated {
                if *restored {
                    for (stage, leaf) in (1..=3).zip(conflict) {
                        if let Some(leaf) = leaf {
                            next.push(Entry {
                                stage,
                                ..entry(path, *leaf)
                            });
                        }
                    }
                }
            }
            next.sort_unstable_by(|left, right| {
                (left.path, left.stage).cmp(&(right.path, right.stage))
            });
            let records = resolve_undo.after_entries(&next);
            Some(crate::index_ext::policy::finish_with(
                &self.store,
                &self.git,
                snapshot.bytes(),
                encode_index_with(self.hash(), input.version, &next, &records)?,
                crate::SplitRequest::Config,
                crate::UntrackedRequest::Config,
            )?)
        } else {
            None
        };
        if !recreated.is_empty() {
            let style = if let CheckoutStage::MergeWithStyle(style) = stage {
                style
            } else {
                match self
                    .store
                    .config()
                    .get(b"merge", None, b"conflictstyle")
                    .and_then(|entry| entry.value.as_deref())
                {
                    None => rgit_kernel::merge::ConflictStyle::Merge,
                    Some(value) => rgit_kernel::merge::ConflictStyle::parse(value)
                        .ok_or(Error::UnsupportedCapability("merge.conflictStyle value"))?,
                }
            };
            super::object::check_object_store(&self.common)?;
            let mut installs = crate::write::object::WriteReader::default();
            for (path, ([base, ours, theirs], _)) in &recreated {
                let (Some(ours), Some(theirs)) = (ours, theirs) else {
                    return Err(WorkflowError::ChangedPath(path.clone()).into());
                };
                let mut read = |leaf: &Leaf| -> Result<Vec<u8>, Error> {
                    let object = reader.read(leaf.oid).map_err(boxed)?;
                    if object.kind != ObjectKind::Blob || leaf.mode == 0o160000 {
                        return Err(Error::UnsupportedCapability(
                            "checkout --merge of a non-file",
                        ));
                    }
                    Ok(object.data)
                };
                let base = base
                    .as_ref()
                    .map(&mut read)
                    .transpose()?
                    .unwrap_or_default();
                let (left, right) = (read(ours)?, read(theirs)?);
                if [&base, &left, &right]
                    .iter()
                    .any(|data| data.iter().take(8000).any(|&byte| byte == 0))
                {
                    return Err(Error::UnsupportedCapability(
                        "checkout --merge of binary files",
                    ));
                }
                let merged = super::merge::lines::file(
                    &base,
                    &left,
                    &right,
                    &rgit_kernel::merge::FileOptions {
                        style,
                        favor: rgit_kernel::merge::Favor::None,
                        labels: [b"ours", b"base", b"theirs"],
                        marker_width: 7,
                    },
                )
                .map_err(|_| WorkflowError::Limit("three-way line merge work"))?;
                let id = installs.install(
                    &self.common,
                    self.hash(),
                    crate::ObjectKind::Blob,
                    &merged.output,
                )?;
                target.insert(
                    path.clone(),
                    Leaf {
                        mode: ours.mode,
                        oid: id.oid(),
                    },
                );
            }
        }
        if revision.is_none() && matches!(stage, CheckoutStage::Index) && !force {
            super::index::skip_stat_clean(self, &input, &mut selected)?;
        }
        // Re-open so the projection sees blobs written for re-created conflicts.
        let db = self.store.object_database()?;
        let count = recreated.len();
        let checkout = Checkout::new(self, Some(wt), &source, &target, &selected, false, &db)?;
        checkout.refuse_untracked_overwrites(&source)?;
        let mut lock =
            LockFile::acquire_at(&self.git, b"index", crate::fsx::FsyncComponent::Index)?;
        snapshot.confirm(&self.git)?;
        failpoint("checkout.paths-before-worktree")?;
        snapshot.confirm(&self.git)?;
        lock.confirm_ownership()?;
        checkout.confirm(wt)?;
        journal::save(
            self,
            None,
            &selected,
            (&target, &checkout),
            &snapshot,
            bytes.as_deref(),
        )?;
        checkout.apply(wt, None)?;
        failpoint("checkout.paths-after-worktree")?;
        let refreshed = match (&bytes, snapshot.bytes()) {
            (Some(bytes), _) => checkout.refreshed_index(self, bytes)?,
            // Files restored from the index still need their new stat data.
            (None, Some(bytes)) => checkout.restamped_index(self, wt, bytes, input.modified)?,
            (None, None) => None,
        };
        if let Some(bytes) = refreshed.as_ref().or(bytes.as_ref()) {
            lock.write_all(bytes)?;
            lock.sync_content()?;
            lock.publish_synced()?;
        }
        journal::clear(self)?;
        Ok(count)
    }
}

fn check_checkout_entry(
    entry: &Entry<'_>,
    sparse: bool,
    allow_gitlinks: bool,
) -> Result<(), Error> {
    if entry.assume_valid
        || (entry.skip_worktree && !sparse)
        || entry.intent_to_add
        || (!allow_gitlinks && entry.stat[6] == 0o160000)
    {
        return Err(Error::UnsupportedCapability("special index entries"));
    }
    Ok(())
}

fn index_leaf(entry: &Entry<'_>) -> Leaf {
    Leaf {
        mode: entry.stat[6],
        oid: entry.oid,
    }
}

/// Preserve the full carried-change proof, including the APFS write-generation
/// gate. On large Unix indexes retain anchored parents across adjacent rows.
fn proven_clean_checkout(
    repo: &LocalRepository,
    image: Vec<u8>,
    modified: std::time::SystemTime,
) -> Result<bool, Error> {
    #[cfg(all(unix, not(target_os = "macos")))]
    if image.len() >= 32 * 1024 {
        use crate::fsx::Kind;
        use crate::store::index::{Decoded, IndexView};
        Repository {
            inner: repo.store.clone(),
        }
        .inspection_execution_policy()?;
        let Decoded::View(index) = IndexView::decode_unchecked(image, repo.hash(), modified)?
        else {
            return Ok(false);
        };
        let Ok(time) = modified.duration_since(std::time::UNIX_EPOCH) else {
            return Ok(false);
        };
        if !index.fully_staged() || index.extension(b"link").is_some() || time.subsec_nanos() == 0 {
            return Ok(false);
        }
        let wt = repo.workdir()?;
        let lanes = std::thread::available_parallelism()
            .map_or(1, |n| n.get().min(8))
            .min(index.len() / 512)
            .max(1);
        let width = index.len().div_ceil(lanes).max(1);
        let io = crate::fsx::current_io_scope();
        let lane = |start| -> Result<bool, Error> {
            let _guard = crate::fsx::enter_io_scope(io.clone());
            let mut dirs = crate::status::DirCache::new(wt);
            for pos in start..index.len().min(start + width) {
                let Some(row) = index.get(pos) else {
                    return Ok(false);
                };
                if row.assume_valid
                    || row.skip_worktree
                    || row.intent_to_add
                    || row.stat.mtime.nsecs == 0
                    || (u64::from(row.stat.mtime.secs), row.stat.mtime.nsecs)
                        >= (time.as_secs(), time.subsec_nanos())
                {
                    return Ok(false);
                }
                let Some(meta) = dirs.lstat(row.path)? else {
                    return Ok(false);
                };
                let mode = match meta.kind {
                    Kind::File { executable: true } => 0o100755,
                    Kind::File { executable: false } => 0o100644,
                    Kind::Symlink => 0o120000,
                    Kind::Dir | Kind::Other => return Ok(false),
                };
                if row.mode != mode || super::index::stat_of_meta(&meta) != row.stat {
                    return Ok(false);
                }
            }
            Ok(true)
        };
        return std::thread::scope(|scope| {
            let mut workers = Vec::new();
            for start in (width..index.len()).step_by(width) {
                workers.push(std::thread::Builder::new().spawn_scoped(scope, move || lane(start))?);
            }
            let mut clean = lane(0)?;
            for worker in workers {
                clean &= worker
                    .join()
                    .map_err(|_| Error::UnsupportedCapability("stat worker panicked"))??;
            }
            Ok(clean)
        });
    }
    super::carried::proven_clean(repo, image, modified)
}
