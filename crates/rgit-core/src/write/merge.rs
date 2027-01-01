//! Checkout, ref publication, and restartable history integration.

use std::collections::{BTreeMap, BTreeSet, HashSet};

use rgit_kernel::{
    merge::{self, BlobPlan, EntryPlan, Stages},
    oid::{ObjectKind as KernelKind, Oid},
};

use crate::{Error, ObjectId, ObjectKind, Repository, fsx::Anchor, store::odb::ObjectDatabase};

use super::{
    CommitOutcome, CommitRequest, LockFile, RefAction, RefEdit, RefExpectation, RefLog, Signature,
    SwitchTarget,
    branch::{
        HEAD, Head, LocalRepository, WorkflowError, boxed, branch_name, direct, headers, join,
        parse_oid, preflight_path, publish_logged, read, read_commit,
    },
    commit::validate_signature,
    failpoint,
    object::{check_object_store, hash_object},
    rebase::interactive::{self, Control, Interactive, Pause, Runner, Step},
    rebase::{JOURNAL, LIMIT, Phase, ReplayAction, State, merge_plan, replay_graph, single_parent},
    refs::{create_ref_dirs, format_signature},
    sparse_checkout::{SparsePaths, SparseWorking},
    switch::{
        BlobSource, Checkout, Images, IndexSnapshot, Leaf, Tree, TreeSnapshot, changed_paths,
        encode_index, encode_index_with_trees, entry, exclusive_names, file_conflict,
        indexed_gitlinks, validate_added_names, validate_names,
    },
};

type Blobs = BTreeMap<Oid, Vec<u8>>;
pub(super) mod directory;
#[path = "rebase/history.rs"]
mod history;
pub(super) mod lines;
pub(super) mod ort;
pub(super) mod patience;
pub use history::HistoryEdit;

pub(super) fn patience_merge(
    inputs: [&[u8]; 3],
    labels: merge::MergeLabels<'_>,
    style: merge::ConflictStyle,
    options: merge::BlobOptions,
) -> Result<BlobPlan, merge::MergeError> {
    patience::merge(inputs, labels, style, options)
}
const ORIG: &[u8] = b"ORIG_HEAD";
const MESSAGE: &[u8] = b"MERGE_MSG";
pub(super) const SQUASH_MSG: &[u8] = b"SQUASH_MSG";
const MODE: &[u8] = b"MERGE_MODE";
const REBASE: &[u8] = b"rebase-merge";
pub(super) const MAX_MERGE_HEADS: usize = 32;
const REBASE_FILES: &[&[u8]] = &[
    b"head-name",
    b"orig-head",
    b"onto",
    b"msgnum",
    b"end",
    b"stopped-sha",
    b"message",
    b"git-rebase-todo",
    b"done",
    b"interactive",
    b"author-script",
];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HistoryKind {
    Merge,
    CherryPick,
    Revert,
    Rebase,
}

impl HistoryKind {
    pub(super) fn name(self) -> &'static [u8] {
        match self {
            Self::Merge => b"merge",
            Self::CherryPick => b"cherry-pick",
            Self::Revert => b"revert",
            Self::Rebase => b"rebase",
        }
    }

    pub(super) fn parse(value: &[u8]) -> Option<Self> {
        [Self::Merge, Self::CherryPick, Self::Revert, Self::Rebase]
            .into_iter()
            .find(|kind| kind.name() == value)
    }

    fn marker(self) -> &'static [u8] {
        match self {
            Self::Merge => b"MERGE_HEAD",
            Self::CherryPick => b"CHERRY_PICK_HEAD",
            Self::Revert => b"REVERT_HEAD",
            Self::Rebase => b"REBASE_HEAD",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MergePolicy {
    FastForward,
    NoFastForward,
    FastForwardOnly,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HistoryAction {
    Continue,
    Skip,
    Abort,
}

#[derive(Debug, PartialEq, Eq)]
pub enum HistoryOutcome {
    UpToDate,
    Complete,
    Conflicted(Vec<Vec<u8>>),
    Paused,
    /// A cherry-pick or rebase stopped (`--empty=stop`) on a commit whose
    /// change is already in HEAD; `--skip`, `--continue` or `--abort` resume.
    StoppedEmpty,
}

/// What cherry-pick and rebase do with a commit that becomes empty because
/// its change is already in HEAD (`--empty`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EmptyMode {
    /// Skip the commit. For an explicit cherry-pick request, a commit that
    /// was empty to begin with still stops, as in C Git.
    Drop,
    /// Record an empty commit with the original message and author.
    Keep,
    /// Stop with the commit's message and `CHERRY_PICK_HEAD` or rebase state.
    Stop,
}

impl EmptyMode {
    pub(super) fn token(self) -> &'static [u8] {
        match self {
            Self::Drop => b"empty-drop",
            Self::Keep => b"empty-keep",
            Self::Stop => b"empty-stop",
        }
    }

    pub(super) fn decode_token(token: &[u8]) -> Option<Self> {
        [Self::Drop, Self::Keep, Self::Stop]
            .into_iter()
            .find(|mode| mode.token() == token)
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum EmptyChoice {
    Drop,
    Keep,
    Stop,
}

/// Strategy options shared by merge, rebase, cherry-pick and revert (`-X`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct StrategyOptions {
    favor: merge::Favor,
    space: merge::LineSpace,
    renormalize: bool,
    patience: bool,
}

impl StrategyOptions {
    /// Apply `-X` values in order; a later value overrides an earlier one.
    pub fn parse<'a>(values: impl IntoIterator<Item = &'a [u8]>) -> Result<Self, Error> {
        let mut options = Self::default();
        for value in values {
            match value {
                b"patience" | b"diff-algorithm=patience" => options.patience = true,
                b"ours" => options.favor = merge::Favor::Ours,
                b"theirs" => options.favor = merge::Favor::Theirs,
                b"ignore-space-change" => options.space = merge::LineSpace::Change,
                b"ignore-all-space" => options.space = merge::LineSpace::All,
                b"ignore-space-at-eol" | b"ignore-cr-at-eol" => {
                    options.space = merge::LineSpace::AtEol
                }
                b"renormalize" => options.renormalize = true,
                b"no-renormalize" => options.renormalize = false,
                _ => {
                    return Err(Error::UnsupportedCapability(
                        "merge strategy option (supported: ours, theirs, patience, ignore-space-change, \
                         ignore-all-space, ignore-space-at-eol, renormalize, no-renormalize)",
                    ));
                }
            }
        }
        Ok(options)
    }

    pub fn is_default(&self) -> bool {
        *self == Self::default()
    }

    pub(super) fn tokens(&self) -> Vec<&'static [u8]> {
        let mut tokens = Vec::new();
        match self.favor {
            merge::Favor::None | merge::Favor::Union => {}
            merge::Favor::Ours => tokens.push(b"favor-ours".as_slice()),
            merge::Favor::Theirs => tokens.push(b"favor-theirs"),
        }
        match self.space {
            merge::LineSpace::Exact => {}
            merge::LineSpace::AtEol => tokens.push(b"space-eol"),
            merge::LineSpace::Change => tokens.push(b"space-change"),
            merge::LineSpace::All => tokens.push(b"space-all"),
        }
        if self.patience {
            tokens.push(b"diff-patience");
        }
        if self.renormalize {
            tokens.push(b"renormalize");
        }
        tokens
    }

    /// Restore one journal token; repeated or conflicting tokens are refused.
    pub(super) fn decode_token(&mut self, token: &[u8]) -> Option<()> {
        let (favor, space) = (
            self.favor == merge::Favor::None,
            self.space == merge::LineSpace::Exact,
        );
        match token {
            b"favor-ours" if favor => self.favor = merge::Favor::Ours,
            b"favor-theirs" if favor => self.favor = merge::Favor::Theirs,
            b"space-eol" if space => self.space = merge::LineSpace::AtEol,
            b"space-change" if space => self.space = merge::LineSpace::Change,
            b"space-all" if space => self.space = merge::LineSpace::All,
            b"diff-patience" if !self.patience => self.patience = true,
            b"renormalize" if !self.renormalize => self.renormalize = true,
            _ => return None,
        }
        Some(())
    }

    fn blob_options(&self) -> merge::BlobOptions {
        merge::BlobOptions {
            favor: self.favor,
            space: self.space,
            ..merge::BlobOptions::default()
        }
    }
}

/// `merge -s <strategy>`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum MergeStrategy {
    /// The built-in three-way (and octopus) merge.
    #[default]
    Default,
    Recursive,
    Octopus,
    Resolve,
    Subtree,
    /// Keep our tree and record the other heads as parents.
    Ours,
}

impl MergeStrategy {
    pub fn parse(name: &[u8]) -> Result<Self, Error> {
        match name {
            b"ort" => Ok(Self::Default),
            b"recursive" => Ok(Self::Recursive),
            b"octopus" => Ok(Self::Octopus),
            b"ours" => Ok(Self::Ours),
            b"resolve" => Ok(Self::Resolve),
            b"subtree" => Ok(Self::Subtree),
            _ => Err(Error::UnsupportedCapability(
                "merge strategy (supported: ort, recursive, octopus, ours, resolve, subtree)",
            )),
        }
    }

    fn reflog(
        self,
        heads: &[(Oid, &[u8])],
        fast_forward: bool,
        trivial: bool,
        prefix: Option<&[u8]>,
    ) -> Vec<u8> {
        let mut action = prefix.unwrap_or(b"merge").to_vec();
        if prefix.is_none() {
            for (_, name) in heads {
                action.push(b' ');
                action.extend_from_slice(name);
            }
        }
        if fast_forward {
            action.extend_from_slice(b": Fast-forward");
        } else {
            let strategy = match self {
                Self::Default if heads.len() == 1 => "ort",
                Self::Default => "octopus",
                Self::Recursive => "recursive",
                Self::Subtree => "subtree",
                Self::Ours => "ours",
                Self::Octopus if heads.len() > 1 || !trivial => "octopus",
                Self::Resolve if !trivial => "resolve",
                Self::Resolve | Self::Octopus => {
                    action.extend_from_slice(b": In-index merge");
                    return action;
                }
            };
            action.extend_from_slice(
                format!(": Merge made by the '{strategy}' strategy.").as_bytes(),
            );
        }
        action
    }
}

/// Options for `merge` beyond the fast-forward policy.
#[derive(Clone, Debug, Default)]
pub struct MergeSettings {
    /// Caller-supplied prefix for the merge reflog message.
    pub reflog_action: Option<Vec<u8>>,
    pub signoff: bool,
    /// An empty prefix requests automatic subtree alignment.
    pub subtree: Option<Vec<u8>>,
    pub strategy: MergeStrategy,
    pub options: StrategyOptions,
    /// Initial rename detection. None follows repository config, zero disables it.
    pub rename_threshold: Option<u8>,
    /// `--squash`: the `SQUASH_MSG` body. HEAD and `MERGE_HEAD` stay untouched.
    pub squash: Option<Vec<u8>>,
    pub no_commit: bool,
    pub allow_unrelated_histories: bool,
}

/// Author and committer signatures required only when an integration creates a
/// commit object.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CommitIdentity {
    pub author: Signature,
    pub committer: Signature,
}

/// Integration request whose commit identity is optional until a commit object
/// is actually needed.
///
/// Operations that do not create a commit (`--no-commit`, `--squash`,
/// conflicted stops, fast-forwards, up-to-date merges, and `--abort`) succeed
/// when `commit` is `None`. Any path that would create a commit fails cleanly
/// with [`MissingCommitIdentity`] before mutating the repository.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct MergeRequest {
    pub message: Vec<u8>,
    pub commit: Option<CommitIdentity>,
    /// Committer identity for reflog entries on non-commit ref moves (such as
    /// fast-forward merges). When `None`, falls back to `commit.committer` or
    /// `LocalRepository::log_identity()`.
    pub reflog_committer: Option<Signature>,
    pub allow_empty: bool,
}

impl From<&CommitRequest> for MergeRequest {
    fn from(request: &CommitRequest) -> Self {
        Self {
            message: request.message.clone(),
            commit: Some(CommitIdentity {
                author: request.author.clone(),
                committer: request.committer.clone(),
            }),
            reflog_committer: Some(request.committer.clone()),
            allow_empty: request.allow_empty,
        }
    }
}

/// A merge or recovery path needed to create a commit, but no commit identity
/// was provided.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MissingCommitIdentity;

impl std::fmt::Display for MissingCommitIdentity {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(
            "author identity unknown: set user.name and user.email in the repository config",
        )
    }
}

impl std::error::Error for MissingCommitIdentity {}

impl From<MissingCommitIdentity> for Error {
    fn from(error: MissingCommitIdentity) -> Self {
        boxed(error)
    }
}

impl Error {
    /// Whether this error indicates that a merge or recovery path needed a
    /// commit identity that was not supplied.
    pub fn is_missing_commit_identity(&self) -> bool {
        let Self::Other(cause) = self else {
            return false;
        };
        cause.downcast_ref::<MissingCommitIdentity>().is_some()
    }
}

/// Cherry-pick and revert options that persist across a stopped sequence.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ReplayOptions {
    pub fast_forward: bool,
    /// 1-based parent number of each replayed merge commit (`-m`).
    pub mainline: Option<u32>,
    /// Update the index and worktree without committing (`-n`).
    pub no_commit: bool,
    /// `-X` options for every content merge of the sequence.
    pub strategy: StrategyOptions,
    pub record_origin: bool,
    pub signoff: bool,
    pub allow_empty: bool,
    /// Explicit empty replay policy.
    pub empty: Option<EmptyMode>,
}

/// A replayed commit is incompatible with the requested mainline.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MainlineError {
    /// A merge commit was named without `-m`.
    MergeWithoutMainline(ObjectId),
    /// `-m` named a parent the commit does not have.
    MissingParent { commit: ObjectId, parent: u32 },
}

impl std::fmt::Display for MainlineError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::MergeWithoutMainline(commit) => {
                write!(f, "commit {commit} is a merge but no -m option was given.")
            }
            Self::MissingParent { commit, parent } => {
                write!(f, "commit {commit} does not have parent {parent}")
            }
        }
    }
}

impl std::error::Error for MainlineError {}

#[derive(Default)]
pub struct RebaseOptions<'a> {
    pub fork_point: bool,
    pub exec: Vec<Vec<u8>>,
    pub interactive: bool,
    pub fix_whitespace: bool,
    pub upstream: Option<&'a [u8]>,
    pub onto: Option<&'a [u8]>,
    pub branch: Option<&'a [u8]>,
    pub root: bool,
    pub autosquash: bool,
    pub autostash: bool,
    pub rebase_merges: bool,
    pub force: bool,
    pub trailers: Vec<Vec<u8>>,
    pub subtree: Option<Vec<u8>>,
    pub signing: crate::signing::Signing<'a>,
    pub keep_empty: bool,
    pub update_refs: bool,
    pub strategy: StrategyOptions,
    /// `--empty`; None drops a commit that becomes empty.
    pub empty: Option<EmptyMode>,
}

use super::hooks::{self, Hook, HookCall};
use super::{CommitHooks, commit::post_commit};

impl Repository {
    /// Reset deterministic work counters for incremental rebase/rename testing.
    pub fn reset_rebase_rename_stats() {
        ort::reset_stats();
    }

    /// Snapshot deterministic work counters from the incremental rebase/rename engine.
    pub fn rebase_rename_stats() -> BTreeMap<&'static str, u64> {
        let s = ort::stats();
        BTreeMap::from([
            ("tree_reads", s.tree_reads),
            ("exact_candidate_visits", s.exact_candidate_visits),
            ("rename_blob_reads", s.rename_blob_reads),
            ("rename_index_builds", s.rename_index_builds),
            ("exact_subtree_matches", s.exact_subtree_matches),
            ("rename_cache_hits", s.rename_cache_hits),
            ("rename_cache_misses", s.rename_cache_misses),
            ("in_memory_commits", s.in_memory_commits),
            ("worktree_checkouts", s.worktree_checkouts),
        ])
    }

    /// Open a files-ref or standalone reftable repository for integration.
    pub fn discover_integration(path: &std::path::Path) -> Result<Self, Error> {
        let inner = crate::store::Repository::discover_transport(path)?;
        if inner.format().reftable {
            inner.transport_reftable()?;
        }
        Ok(Self { inner })
    }

    pub(crate) fn preflight_integration(
        &self,
        request: &CommitRequest,
        allow_shallow: bool,
        tracked_ff: bool,
    ) -> Result<(), Error> {
        let history = History::open_integration(self, &MergeRequest::from(request), allow_shallow)?;
        if tracked_ff || allow_shallow && self.is_shallow()? {
            // The fetched target determines which paths can be overwritten.
            // Use merge's overlap checks for those paths, including the
            // under-lock recheck. Unrelated edits stay in the worktree.
            history.start_head()?;
            let index = history.decode(&IndexSnapshot::read(&history.local.git)?)?;
            return super::switch::check_integration_index(
                &index.entries,
                history.sparse.is_some(),
            );
        }
        history.start().map(|_| ())
    }

    pub(crate) fn with_merge_autostash(
        &self,
        request: &CommitRequest,
        merge: impl FnOnce() -> Result<HistoryOutcome, Error>,
    ) -> Result<HistoryOutcome, Error> {
        failpoint("pull.before-autostash")?;
        let local = History::open_local(self)?;
        let head = local.head()?;
        let before = local.head_oid(&head)?;
        let saved = local.save_stash(
            Some(b"autostash"),
            super::StashFiles::Tracked,
            false,
            &request.author,
            &request.committer,
            &[],
        )?;
        local.check_head(&head, before)?;
        if saved.is_some() {
            failpoint("pull.autostash-saved")?;
        }
        let result = merge();
        // A stopped integration owns the worktree. Keep the stash for manual
        // recovery. Otherwise restore only our entry, never a concurrent push.
        if let Some((id, _)) = saved
            && local.git.lstat(JOURNAL)?.is_none()
        {
            failpoint("pull.before-autostash-restore")?;
            // The saved index may differ from both HEAD and a worktree
            // edited back to HEAD. Never drop it on a failed restoration.
            local.apply_checked_stash(0, true, true, Some(id))?;
        }
        result
    }

    pub(crate) fn integration_branch(&self) -> Result<Option<Vec<u8>>, Error> {
        let dir = self.work_dir().ok_or(Error::UnsupportedCapability(
            "integration requires a worktree",
        ))?;
        match LocalRepository::from_store(crate::store::Repository::discover_transport(dir)?)?
            .head()?
        {
            Head::Branch(name) => Ok(Some(name[b"refs/heads/".len()..].to_vec())),
            Head::Detached(_) => Ok(None),
        }
    }

    pub fn merge(
        &self,
        target: &[u8],
        policy: MergePolicy,
        request: &CommitRequest,
    ) -> Result<HistoryOutcome, Error> {
        self.merge_with_hooks(target, policy, request, None)
    }

    pub fn merge_with_hooks(
        &self,
        target: &[u8],
        policy: MergePolicy,
        request: &CommitRequest,
        hooks: Option<CommitHooks<'_>>,
    ) -> Result<HistoryOutcome, Error> {
        self.merge_heads_with_hooks(&[target], policy, request, hooks)
    }

    pub fn merge_heads_with_hooks(
        &self,
        targets: &[&[u8]],
        policy: MergePolicy,
        request: &CommitRequest,
        hooks: Option<CommitHooks<'_>>,
    ) -> Result<HistoryOutcome, Error> {
        self.merge_heads_with_settings(
            targets,
            policy,
            request,
            hooks,
            None,
            &MergeSettings::default(),
        )
    }

    pub fn merge_heads_with_verified_targets(
        &self,
        targets: &[&[u8]],
        policy: MergePolicy,
        request: &CommitRequest,
        hooks: Option<CommitHooks<'_>>,
        verifier: &mut crate::signing::Verifier<'_>,
    ) -> Result<HistoryOutcome, Error> {
        self.merge_heads_with_settings(
            targets,
            policy,
            request,
            hooks,
            Some(verifier),
            &MergeSettings::default(),
        )
    }

    /// Merge with an explicit strategy, `-X` options, or `--squash`.
    pub fn merge_heads_with_settings(
        &self,
        targets: &[&[u8]],
        policy: MergePolicy,
        request: &CommitRequest,
        hooks: Option<CommitHooks<'_>>,
        verifier: Option<&mut crate::signing::Verifier<'_>>,
        settings: &MergeSettings,
    ) -> Result<HistoryOutcome, Error> {
        self.merge_heads_with_progress(
            targets,
            policy,
            request,
            hooks,
            verifier,
            settings,
            &mut |_, _| {},
        )
    }

    /// Notify the caller once a fast-forward has been selected, before
    /// checkout planning. A later preflight or publication can still fail.
    #[allow(clippy::too_many_arguments)]
    pub fn merge_heads_with_progress(
        &self,
        targets: &[&[u8]],
        policy: MergePolicy,
        request: &CommitRequest,
        hooks: Option<CommitHooks<'_>>,
        verifier: Option<&mut crate::signing::Verifier<'_>>,
        settings: &MergeSettings,
        on_fast_forward: &mut dyn FnMut(ObjectId, ObjectId),
    ) -> Result<HistoryOutcome, Error> {
        self.merge_heads_with_request(
            targets,
            policy,
            &MergeRequest::from(request),
            hooks,
            verifier,
            settings,
            on_fast_forward,
        )
    }

    /// Merge with an optional commit identity. Operations that do not create a
    /// commit (`--no-commit`, `--squash`, conflicted stops, fast-forwards, and
    /// up-to-date merges) succeed without `request.commit`; any path that would
    /// create a commit fails cleanly with [`MissingCommitIdentity`] before
    /// mutating the repository.
    #[allow(clippy::too_many_arguments)]
    pub fn merge_heads_with_request(
        &self,
        targets: &[&[u8]],
        policy: MergePolicy,
        request: &MergeRequest,
        hooks: Option<CommitHooks<'_>>,
        verifier: Option<&mut crate::signing::Verifier<'_>>,
        settings: &MergeSettings,
        on_fast_forward: &mut dyn FnMut(ObjectId, ObjectId),
    ) -> Result<HistoryOutcome, Error> {
        let (no_ff, ff_only) = match policy {
            MergePolicy::FastForward => (false, false),
            MergePolicy::NoFastForward => (true, false),
            MergePolicy::FastForwardOnly => (false, true),
        };
        if settings.squash.is_some() && no_ff {
            return Err(Error::UnsupportedCapability("merge --squash with --no-ff"));
        }
        if settings
            .squash
            .as_ref()
            .is_some_and(|message| message.len() > LIMIT || message.contains(&0))
        {
            return Err(WorkflowError::Malformed("squash message").into());
        }
        if targets.is_empty() || targets.len() > MAX_MERGE_HEADS {
            return Err(WorkflowError::Limit("merge heads").into());
        }
        if targets.iter().any(|target| target.contains(&b'\n')) {
            return Err(Error::UnsupportedCapability("newline in merge target"));
        }
        let mut history = History::open_integration(
            self,
            request,
            targets.len() == 1
                && settings.squash.is_none()
                && settings.strategy != MergeStrategy::Ours
                && !settings.allow_unrelated_histories,
        )?;
        history.hooks = hooks;
        history.merge_signoff = settings.signoff;
        history.stop_before_commit = settings.no_commit && settings.squash.is_none();
        history.allow_unrelated = settings.allow_unrelated_histories;
        history.rename_threshold = settings.rename_threshold;
        let (head, old) = history.start_head()?;
        let mut candidates = Vec::new();
        let mut seen = BTreeSet::new();
        for &name in targets {
            let id = history.local.resolve_commit(name)?;
            if seen.insert(id) {
                candidates.push((id, name));
            }
        }
        // A single pair of tips supplies both ancestry answers and the
        // bases for three-way planning. Do not traverse the DAG three times.
        if let [(id, _)] = candidates.as_slice() {
            history.merge_bases = Some(if old == *id {
                vec![old.into()]
            } else if !self.is_shallow()?
                && let Some(base) = history.nearby_base(old, *id)?
            {
                vec![base.into()]
            } else {
                // A longer walk. Look at the worktree meanwhile: only the
                // result decides whether anything needs merging, but unlike
                // the walk this look can be dropped halfway.
                let (early, bases) = std::thread::scope(|scope| {
                    let (local, sparse) = (&history.local, history.sparse.is_some());
                    let io = crate::fsx::current_io_scope();
                    let look = (!super::object::failpoint_active())
                        .then(|| {
                            std::thread::Builder::new().spawn_scoped(scope, move || {
                                let _guard = crate::fsx::enter_io_scope(io);
                                Early::look(local, sparse)
                            })
                        })
                        .and_then(Result::ok);
                    let bases = self.integration_bases(old.into(), (*id).into());
                    (look.and_then(|look| look.join().ok().flatten()), bases)
                });
                history.early = early;
                bases?
            });
        }
        let mut remaining = Vec::new();
        for &(id, name) in &candidates {
            if match &history.merge_bases {
                Some(bases) => bases == &[ObjectId::from(id)],
                None => history.is_ancestor(id, old)?,
            } {
                continue;
            }
            let mut redundant = false;
            for &(other, _) in &candidates {
                if other != id && history.is_ancestor(id, other)? {
                    redundant = true;
                    break;
                }
            }
            if !redundant {
                remaining.push((id, name));
            }
        }
        let Some(&(first, label)) = remaining.first() else {
            return Ok(HistoryOutcome::UpToDate);
        };
        // Already merged and redundant tips are not merge parents.
        if let Some(verifier) = verifier {
            for &(id, _) in &remaining {
                let commit = read_commit(&history.db, id)?;
                if verifier.verify(ObjectKind::Commit, &commit.data)?.is_none() {
                    return Err(Error::UnsupportedCapability(
                        "merge target has no signature",
                    ));
                }
            }
        }
        let ours_strategy = settings.strategy == MergeStrategy::Ours;
        let no_ff = no_ff || ours_strategy || settings.strategy == MergeStrategy::Subtree;
        if settings.strategy == MergeStrategy::Resolve {
            history.rename_threshold = Some(0);
            history.resolve_strategy = true;
        }
        history.subtree = settings
            .subtree
            .clone()
            .or_else(|| (settings.strategy == MergeStrategy::Subtree).then(Vec::new));
        if let Some(prefix) = &history.subtree
            && !prefix.is_empty()
        {
            validate_names(&history.local, std::iter::once(prefix.as_slice()))?;
        }
        if remaining.len() > 1
            && (history.subtree.is_some() || settings.strategy == MergeStrategy::Resolve)
        {
            return Err(Error::UnsupportedHistory(
                "strategy requires a single merge head",
            ));
        }
        let fast_forward = remaining.len() == 1
            && !no_ff
            && match &history.merge_bases {
                Some(bases) => bases == &[ObjectId::from(old)],
                None => history.is_ancestor(old, first)?,
            };
        if !fast_forward && ff_only {
            return Err(Error::UnsupportedHistory("merge is not a fast-forward"));
        }
        let mut state = State::new(
            HistoryKind::Merge,
            head,
            old,
            remaining.iter().map(|&(id, _)| id).collect(),
        );
        state.fast_forward = fast_forward;
        state.no_fast_forward = no_ff;
        state.label = label.to_vec();
        state.strategy = settings.options;
        state.ours_strategy = ours_strategy;
        state.squash = settings.squash.is_some();
        state.message = if let Some(message) = &settings.squash {
            message.clone()
        } else if request.message.is_empty() {
            let mut message = if remaining.len() == 1 {
                b"Merge branch ".to_vec()
            } else {
                b"Merge branches ".to_vec()
            };
            for (index, &(_, name)) in remaining.iter().enumerate() {
                if index > 0 {
                    message.extend_from_slice(if index + 1 == remaining.len() {
                        b" and "
                    } else {
                        b", "
                    });
                }
                message.push(b'\'');
                message.extend_from_slice(name);
                message.push(b'\'');
            }
            message.push(b'\n');
            message
        } else {
            request.message.clone()
        };
        if fast_forward && !state.squash {
            on_fast_forward(old.into(), first.into());
        }
        let early = history.early.take();
        let plan = history.prepare(&state, early)?;
        // The conflict markers have consumed the original label. The same
        // journal field can now carry the action through Publishing, even
        // when --continue has neither the target names nor the strategy.
        let trivial = plan.plan.blobs.is_empty()
            && history
                .merge_bases
                .as_ref()
                .is_some_and(|bases| bases.len() == 1);
        state.label = super::refs::normalize_reflog_message(&settings.strategy.reflog(
            &remaining,
            fast_forward,
            trivial,
            settings.reflog_action.as_deref(),
        ));
        history.begin_prepared(&mut state, plan)
    }

    pub fn replay(
        &self,
        kind: HistoryKind,
        revisions: &[&[u8]],
        request: &CommitRequest,
    ) -> Result<HistoryOutcome, Error> {
        self.replay_with_options(kind, revisions, request, ReplayOptions::default())
    }

    /// Cherry-pick or revert commits in order. Every commit is checked
    /// against `options.mainline` before the first write.
    pub fn replay_with_options(
        &self,
        kind: HistoryKind,
        revisions: &[&[u8]],
        request: &CommitRequest,
        options: ReplayOptions,
    ) -> Result<HistoryOutcome, Error> {
        self.replay_signed(
            kind,
            revisions,
            request,
            options,
            crate::signing::Signing::Config,
        )
    }

    pub fn replay_signed(
        &self,
        kind: HistoryKind,
        revisions: &[&[u8]],
        request: &CommitRequest,
        options: ReplayOptions,
        signing: crate::signing::Signing,
    ) -> Result<HistoryOutcome, Error> {
        if !matches!(kind, HistoryKind::CherryPick | HistoryKind::Revert) || revisions.is_empty() {
            return Err(Error::UnsupportedCapability(
                "replay requires cherry-pick or revert commits",
            ));
        }
        if kind == HistoryKind::Revert
            && (options.empty.is_some() || options.record_origin || options.allow_empty)
        {
            return Err(Error::UnsupportedCapability("revert --empty"));
        }
        if options.fast_forward
            && (kind != HistoryKind::CherryPick
                || options.record_origin
                || options.signoff
                || options.no_commit)
        {
            return Err(Error::UnsupportedCapability(
                "cherry-pick --ff with -x, -s or -n",
            ));
        }
        if options.mainline == Some(0) {
            return Err(Error::UnsupportedCapability(
                "mainline expects a number greater than zero",
            ));
        }
        let mut history = History::open_checked(self, MergeRequest::from(request), true)?;
        history.enable_sparse()?;
        if !options.no_commit {
            history.signer = crate::signing::Signer::new(
                &self.inner,
                signing,
                self.config_bool("commit.gpgSign")?.unwrap_or(false),
            )?;
        }
        let (head, old) = history.start_replay()?;
        let has_range = revisions.iter().any(|rev| {
            rev.starts_with(b"^")
                || rev.windows(2).any(|w| w == b"..")
                || rev.ends_with(b"^!")
                || rev.ends_with(b"^@")
                || rev.ends_with(b"^-")
        });
        let todo = if has_range {
            let bstrs: Vec<&crate::BStr> = revisions.iter().map(|r| crate::BStr::new(*r)).collect();
            let walk = crate::rev_list::RevListOptions {
                order: crate::rev_list::Order::Topo,
                reverse: kind == HistoryKind::CherryPick,
                ..Default::default()
            };
            let list = self.rev_list(&bstrs, &walk, crate::GraphLimits::default())?;
            if list.commits.is_empty() {
                return Err(Error::UnsupportedHistory("empty commit set passed"));
            }
            if list.commits.len() > 10_000 {
                return Err(WorkflowError::Limit("replay commits").into());
            }
            list.commits
                .into_iter()
                .map(|entry| entry.id.oid())
                .collect()
        } else {
            revisions
                .iter()
                .map(|name| history.local.resolve_commit(name))
                .collect::<Result<Vec<_>, _>>()?
        };
        for &commit in &todo {
            history.replay_change(kind, commit, options.mainline)?;
        }
        let mut state = State::new(kind, head, old, todo);
        state.mainline = options.mainline;
        state.no_commit = options.no_commit;
        state.strategy = options.strategy;
        state.empty = options.empty;
        state.replay = super::rebase::ReplayFlags {
            fast_forward: options.fast_forward,
            origin: options.record_origin,
            signoff: options.signoff,
            allow_empty: options.allow_empty,
            signed: history.signer.is_some(),
        };
        history.begin(&mut state, None)
    }

    pub fn rebase(
        &self,
        upstream: &[u8],
        onto: Option<&[u8]>,
        request: &CommitRequest,
    ) -> Result<HistoryOutcome, Error> {
        self.rebase_linear(upstream, onto, false, request)
    }

    pub fn rebase_linear(
        &self,
        upstream: &[u8],
        onto: Option<&[u8]>,
        autosquash: bool,
        request: &CommitRequest,
    ) -> Result<HistoryOutcome, Error> {
        self.rebase_with_options(
            RebaseOptions {
                upstream: Some(upstream),
                onto,
                autosquash,
                ..RebaseOptions::default()
            },
            request,
        )
    }

    pub fn rebase_with_options(
        &self,
        options: RebaseOptions<'_>,
        request: &CommitRequest,
    ) -> Result<HistoryOutcome, Error> {
        self.rebase_with_hooks(options, request, None)
    }

    pub fn rebase_with_hooks(
        &self,
        options: RebaseOptions<'_>,
        request: &CommitRequest,
        hooks: Option<CommitHooks<'_>>,
    ) -> Result<HistoryOutcome, Error> {
        self.rebase_with_runner(options, request, hooks, None)
    }

    pub fn rebase_with_runner(
        &self,
        options: RebaseOptions<'_>,
        request: &CommitRequest,
        hooks: Option<CommitHooks<'_>>,
        sequence: Option<&dyn Runner>,
    ) -> Result<HistoryOutcome, Error> {
        if options.root == options.upstream.is_some() {
            return Err(Error::UnsupportedCapability(
                "rebase requires --root or an upstream",
            ));
        }
        let mut history = History::open_checked(self, MergeRequest::from(request), true)?;
        history.enable_sparse()?;
        history.hooks = hooks;
        history.sequence = sequence;
        history.signer = crate::signing::Signer::new(
            &self.inner,
            options.signing,
            self.config_bool("commit.gpgSign")?.unwrap_or(false),
        )?;
        let (previous, previous_tip) = if options.autostash {
            history.start_head()?
        } else if sequence.is_none() {
            history.start_replay()?
        } else {
            history.start()?
        };
        let branch = options
            .branch
            .map(|name| name.strip_prefix(b"refs/heads/").unwrap_or(name));
        let (head, old) = if let Some(short) = branch {
            let name = branch_name(short)?;
            let target = history
                .local
                .direct_ref(&name)?
                .ok_or_else(|| WorkflowError::Conflict(name.clone()))?;
            (Head::Branch(name), target)
        } else {
            (previous.clone(), previous_tip)
        };
        let upstream = options
            .upstream
            .map(|name| history.local.resolve_commit(name))
            .transpose()?;
        let mut onto = options
            .onto
            .map(|name| history.onto(name))
            .transpose()?
            .or(upstream);
        let fork = if options.fork_point
            && let Some(reference) = options.upstream
        {
            self.fork_point(
                crate::BStr::new(reference),
                crate::BStr::new(&old.to_hex()?),
                crate::GraphLimits::default(),
            )?
            .map(|id| id.oid())
        } else {
            None
        };
        let (base, multiple_bases) = if fork.is_some() {
            (fork, false)
        } else if let Some(upstream) = upstream {
            match self
                .integration_bases(old.into(), upstream.into())?
                .as_slice()
            {
                [base] => (Some(base.oid()), false),
                [] if options.onto.is_some() => (None, false),
                [] => return Err(Error::UnsupportedHistory("unrelated integration histories")),
                _ => (None, true),
            }
        } else {
            (None, false)
        };
        let root_replay = options.root && onto.is_none();
        let mut todo = Vec::new();
        let mut actions = Vec::new();
        let force = options.force || !options.trailers.is_empty() || options.fix_whitespace;
        if !options.exec.is_empty() && sequence.is_none() {
            return Err(Error::UnsupportedCapability(
                "rebase --exec requires a runner",
            ));
        }
        let mut up_to_date = base.is_some() && onto == base && !force;
        if up_to_date
            && !options.rebase_merges
            && base != Some(old)
            && super::rebase::has_merge_in_range(&history.db, old, base, &history.shallow)?
        {
            // C Git only considers a rebase up-to-date when `base..HEAD` is
            // linear; any merge commit in that range must be flattened unless
            // `--rebase-merges` is requested.
            up_to_date = false;
        }
        let mut topology = None;
        let comparable_upstream = upstream.filter(|&id| Some(id) != base && Some(old) != base);
        if !up_to_date || options.autosquash || comparable_upstream.is_some() || sequence.is_some()
        {
            let graph = if multiple_bases {
                let upstream = upstream.ok_or(Error::UnsupportedHistory("missing rebase base"))?;
                replay_graph_excluding(self, &history.db, old, upstream, &history.shallow)?
            } else {
                replay_graph(self, &history.db, old, base, &history.shallow)?
            };
            if !history.shallow.is_empty()
                && graph
                    .iter()
                    .any(|(id, _)| history.shallow.contains(&ObjectId::from(*id)))
            {
                return Err(Error::UnsupportedHistory(
                    "rebase range crosses shallow boundary",
                ));
            }
            let mut commits: Vec<_> = graph
                .iter()
                .filter(|(_, parents)| parents.len() < 2)
                .map(|(id, _)| *id)
                .collect();
            let preserve = options.rebase_merges && commits.len() != graph.len();
            if preserve && (options.autosquash || options.update_refs) {
                return Err(Error::UnsupportedHistory(
                    "combined merge reconstruction and autosquash or update-refs",
                ));
            }
            if !preserve
                && let Some(upstream) = comparable_upstream
                && !commits.is_empty()
            {
                // We already have our side. For a unique merge base (not a
                // reflog fork point), a linear upstream reaching it gives
                // the other side without walking the entire shared history.
                let other = if let Some(base) = base.filter(|_| fork.is_none()) {
                    let mut walk =
                        crate::rev_list::QueryWalk::new(self, crate::GraphLimits::default())?;
                    super::rebase::linear_range(upstream.into(), base.into(), |id| {
                        let links = walk.links(id)?;
                        Ok(links.first.filter(|_| links.parents == 1))
                    })?
                } else {
                    None
                };
                let equivalent = self.equivalent_replay_picks(
                    upstream.into(),
                    old.into(),
                    other.as_deref(),
                    &commits,
                )?;
                let before = commits.len();
                commits.retain(|id| !equivalent.contains(&ObjectId::from(*id)));
                up_to_date &= commits.len() == before;
            }
            if root_replay {
                onto = commits.first().copied();
            }
            let start = onto.ok_or(Error::UnsupportedHistory("missing rebase base"))?;
            if !root_replay {
                todo.push(start);
            }
            if options.autosquash {
                let plan = autosquash_plan(&history.db, &commits)?;
                if plan.iter().any(|&(_, action)| action != ReplayAction::Pick) {
                    up_to_date = false;
                    if !root_replay {
                        actions.push(ReplayAction::Pick);
                    }
                    for (id, action) in plan {
                        todo.push(id);
                        actions.push(action);
                    }
                } else {
                    todo.extend(commits);
                }
            } else {
                todo.extend(commits);
            }
            for &commit in &todo[usize::from(!root_replay)..] {
                replay_change(&history.db, HistoryKind::Rebase, commit, None)?;
            }
            if preserve {
                let (steps, plan) = merge_plan(&graph, base, start, root_replay)?;
                todo = steps;
                topology = Some(plan);
            }
        }
        let mut state = State::new(HistoryKind::Rebase, head, old, todo);
        state.onto = onto;
        state.rewrites = Some(Vec::new());
        state.root_replay = root_replay;
        state.keep_empty = options.keep_empty;
        state.no_fast_forward = force;
        state.interactive = topology;
        state.rebase.signed = history.signer.is_some();
        state.rebase.fix_whitespace = options.fix_whitespace;
        if let Some(prefix) = options.subtree {
            validate_names(&history.local, std::iter::once(prefix.as_slice()))?;
            if prefix.contains(&b'\n') {
                return Err(WorkflowError::Malformed("subtree prefix").into());
            }
            state.rebase.subtree = prefix;
        }
        state.rebase.trailers = options.trailers;
        history.trailer_config = history.prepare_trailers(&state)?;
        state.actions = actions;
        state.strategy = options.strategy;
        state.empty = options.empty;
        if options.update_refs && (!up_to_date || sequence.is_some()) {
            history.plan_update_refs(&mut state)?;
        }
        if let Some(sequence) = sequence {
            let mut initial = history.render_todo_with_exec(
                &state,
                usize::from(!state.root_replay)..state.todo.len(),
                &options.exec,
            )?;
            initial.extend_from_slice(b"\n# Commands: pick, reword, edit, squash, fixup [-c|-C], drop, break, exec, label, reset, merge, update-ref\n");
            let edited = if options.interactive || options.exec.is_empty() {
                sequence.edit_todo(&initial)?
            } else {
                initial
            };
            history.replace_todo(&mut state, usize::from(!root_replay), &edited)?;
            up_to_date = false;
        }
        if options.autostash && (!up_to_date || state.original_head != previous) {
            if !up_to_date {
                history.preflight_state(&state)?;
            }
            state.rebase.autostash = history
                .local
                .save_stash(
                    Some(b"autostash"),
                    super::StashFiles::Tracked,
                    false,
                    &request.author,
                    &request.committer,
                    &[],
                )?
                .map(|(id, _)| id);
            history.local.check_head(&previous, Some(previous_tip))?;
        }
        let result = (|| {
            if !up_to_date
                && history.can_fast_rebase(&state)
                && let Some(outcome) =
                    history.run_fast_rebase(&mut state, &previous, previous_tip)?
            {
                return Ok(outcome);
            }
            if state.original_head != previous
                && let Some(short) = branch
            {
                if !up_to_date {
                    history.preflight_state(&state)?;
                }
                history
                    .local
                    .checkout(SwitchTarget::Existing(short), false)?;
                history.checked_replay = false;
            }
            if up_to_date {
                return Ok(HistoryOutcome::UpToDate);
            }
            history.begin(&mut state, None)
        })();
        if state.rebase.autostash.is_some() && history.local.git.lstat(JOURNAL)?.is_none() {
            history.restore_autostash(&state)?;
        }
        result
    }

    /// Forget a stopped rebase without restoring HEAD, the index or files.
    pub fn quit_rebase(&self, request: &CommitRequest) -> Result<(), Error> {
        let history = History::open_for_commit(self, request)?;
        let _guard = history.local.worktrees_lock()?;
        let state = State::load(&history.local.git, history.local.hash())?
            .filter(|s| {
                s.kind == HistoryKind::Rebase
                    && matches!(s.phase, Phase::Stopped(_) | Phase::Paused(_))
            })
            .ok_or(Error::UnsupportedCapability("no stopped rgit rebase"))?;
        history.forget_sequence(&state)
    }

    /// Forget a stopped merge without changing HEAD, the index or the checkout.
    pub fn quit_merge(&self) -> Result<(), Error> {
        let _fsync = self.enter_fsync_policy()?;
        self.inspection_execution_policy()?;
        let local = History::open_local(self)?;
        let _guard = local.worktrees_lock()?;
        finish_stopped(&local, Some(HistoryKind::Merge), || Ok(()))
    }

    /// Discard only our sequencer metadata, retaining files and index stages.
    pub fn quit_replay(&self, kind: HistoryKind) -> Result<(), Error> {
        let _fsync = self.enter_fsync_policy()?;
        if !matches!(kind, HistoryKind::CherryPick | HistoryKind::Revert) {
            return Err(Error::UnsupportedCapability("expected a replay"));
        }
        self.inspection_execution_policy()?;
        let local = History::open_local(self)?;
        let _guard = local.worktrees_lock()?;
        finish_stopped(&local, Some(kind), || Ok(()))
    }

    pub fn recover_history(
        &self,
        kind: HistoryKind,
        action: HistoryAction,
        request: &CommitRequest,
    ) -> Result<HistoryOutcome, Error> {
        self.recover_history_with_hooks(kind, action, request, None)
    }

    pub fn recover_history_with_hooks(
        &self,
        kind: HistoryKind,
        action: HistoryAction,
        request: &CommitRequest,
        hooks: Option<CommitHooks<'_>>,
    ) -> Result<HistoryOutcome, Error> {
        self.recover_history_with_runner(kind, action, request, hooks, None)
    }

    pub fn recover_history_with_runner(
        &self,
        kind: HistoryKind,
        action: HistoryAction,
        request: &CommitRequest,
        hooks: Option<CommitHooks<'_>>,
        sequence: Option<&dyn Runner>,
    ) -> Result<HistoryOutcome, Error> {
        self.recover_history_signed(
            kind,
            action,
            request,
            hooks,
            sequence,
            crate::signing::Signing::Config,
        )
    }

    pub fn recover_history_signed(
        &self,
        kind: HistoryKind,
        action: HistoryAction,
        request: &CommitRequest,
        hooks: Option<CommitHooks<'_>>,
        sequence: Option<&dyn Runner>,
        signing: crate::signing::Signing,
    ) -> Result<HistoryOutcome, Error> {
        self.recover_history_internal(
            kind,
            action,
            &MergeRequest::from(request),
            hooks,
            sequence,
            signing,
        )
    }

    /// Recover a merge (`--continue` or `--abort`) with an optional commit
    /// identity. `--abort` and non-committing recoveries (interrupted squash or
    /// fast-forward) succeed when `request.commit` is `None`; committing a
    /// stopped merge requires `request.commit`.
    pub fn recover_merge_with_request(
        &self,
        action: HistoryAction,
        request: &MergeRequest,
        hooks: Option<CommitHooks<'_>>,
    ) -> Result<HistoryOutcome, Error> {
        self.recover_history_internal(
            HistoryKind::Merge,
            action,
            request,
            hooks,
            None,
            crate::signing::Signing::Config,
        )
    }

    fn recover_history_internal(
        &self,
        kind: HistoryKind,
        action: HistoryAction,
        request: &MergeRequest,
        hooks: Option<CommitHooks<'_>>,
        sequence: Option<&dyn Runner>,
        signing: crate::signing::Signing,
    ) -> Result<HistoryOutcome, Error> {
        let mut history = if kind == HistoryKind::Merge {
            // Defer the shallow check until the journal is loaded under
            // the worktree guard. Grafts and replacements remain forbidden.
            History::open_integration(self, request, true)?
        } else {
            let mut h = History::open_checked(self, request.clone(), true)?;
            h.enable_sparse()?;
            h
        };
        history.hooks = hooks;
        history.sequence = sequence;
        let guard = history.local.worktrees_lock()?;
        let journal = State::load(&history.local.git, history.local.hash())?;
        // The last clean -n step has published Git's markers and retired
        // its journal. Only --continue can adopt that completed state.
        let mut state = match journal {
            None if kind == HistoryKind::Revert && action == HistoryAction::Continue => {
                State::staged_revert(&history.local)?
            }
            state => state,
        }
        .filter(|state| state.kind == kind)
        .ok_or(Error::UnsupportedCapability(
            "no matching rgit integration in progress",
        ))?;
        if externally_finished(&history.local.store, &state)? {
            return Err(Error::UnsupportedCapability(
                "integration already finished externally",
            ));
        }
        if kind == HistoryKind::Merge && history.local.common.lstat(b"shallow")?.is_some() {
            history.validate_shallow_merge(&state)?;
        }
        if kind == HistoryKind::Rebase {
            if action != HistoryAction::Abort {
                let boundary = crate::graph::read_shallow_boundaries(
                    &history.local.common,
                    self.object_hash(),
                    crate::GraphLimits::default(),
                )?;
                // The first todo entry is the new base, not a replayed commit.
                if state
                    .todo
                    .iter()
                    .skip(state.position.max(1))
                    .any(|id| boundary.contains(&ObjectId::from(*id)))
                {
                    return Err(Error::UnsupportedHistory(
                        "rebase range crosses shallow boundary",
                    ));
                }
            }
            if let Head::Branch(name) = &state.original_head {
                history.local.require_unused(name, true)?;
            }
            if matches!(state.phase, Phase::MovingPrefix(_))
                && !matches!(action, HistoryAction::Abort)
            {
                return Err(Error::UnsupportedCapability(
                    "interrupted rebase prefix; use --abort",
                ));
            }
            if let Some(previous) = state.rebase.detaching.take() {
                let actual = history.local.head()?;
                let detached = Head::Detached(state.current);
                if actual != previous && actual != detached {
                    return Err(WorkflowError::Conflict(HEAD.to_vec()).into());
                }
                history.local.check_head(&actual, Some(state.current))?;
                history.ensure_rebase_markers(&state)?;
                // An explicit branch can batch only when we already started on onto.
                // Otherwise resume the ordinary onto step on the original HEAD.
                if previous != state.original_head {
                    if actual != detached {
                        history.move_head(
                            &actual,
                            state.current,
                            &detached,
                            state.current,
                            None,
                        )?;
                    }
                    state.position = 1;
                    state.rewrites = Some(vec![None]);
                } else if actual != previous {
                    history.move_head(&actual, state.current, &previous, state.current, None)?;
                }
                history.write_state(&state)?;
            }
            if matches!(state.phase, Phase::Stopped(_) | Phase::Paused(_)) {
                let dir = history.local.git.sub(REBASE)?;
                if read(&dir, b"orig-head", LIMIT)? != Some(direct(state.original)?) {
                    return Err(WorkflowError::Conflict(b"rebase-merge/orig-head".to_vec()).into());
                }
            }
            if !matches!(action, HistoryAction::Abort) {
                history.trailer_config = history.prepare_trailers(&state)?;
                if state.rebase.signed {
                    history.signer = Some(
                        crate::signing::Signer::new(&self.inner, signing, true)?.ok_or(
                            Error::UnsupportedCapability(
                                "signed rebase requires --gpg-sign to resume",
                            ),
                        )?,
                    );
                }
            }
        }
        if state.replay.signed && action != HistoryAction::Abort {
            history.signer = Some(
                crate::signing::Signer::new(&self.inner, signing, true)?.ok_or(
                    Error::UnsupportedCapability("signed replay requires signing to resume"),
                )?,
            );
        }
        let outcome = match action {
            HistoryAction::Abort => {
                history.adopt_edit(&mut state)?;
                history.abort(&state)?;
                drop(guard);
                history.restore_autostash(&state)?;
                return Ok(HistoryOutcome::Complete);
            }
            HistoryAction::Skip if kind != HistoryKind::Merge => {
                if state.between_reverts() {
                    return history.run(&mut state);
                }
                if matches!(state.phase, Phase::Paused(Pause::Exec)) {
                    history.resume_pause(&mut state)?;
                } else {
                    if !matches!(state.phase, Phase::Stopped(_)) {
                        return Err(Error::UnsupportedCapability(
                            "skip requires a stopped replay",
                        ));
                    }
                    // As in C Git, skipping a -n step also drops the
                    // changes staged by earlier steps: the index and
                    // worktree return to HEAD.
                    history.restore(&state, state.current)?;
                    state.staged = None;
                    self.rerere_clear()?;
                    history.advance(&mut state, None)?;
                }
                history.run(&mut state)?
            }
            HistoryAction::Skip => return Err(Error::UnsupportedCapability("merge --skip")),
            HistoryAction::Continue if state.squash => {
                if !matches!(state.phase, Phase::Stopped(_)) {
                    return Err(Error::UnsupportedCapability(
                        "interrupted squash checkout; use --abort",
                    ));
                }
                history
                    .local
                    .check_head(&state.head(), Some(state.current))?;
                history.finish_squash(&state)?;
                drop(guard);
                return history.squash_outcome();
            }
            HistoryAction::Continue => {
                if kind == HistoryKind::Rebase && state.phase == Phase::Ready && state.position == 0
                {
                    history.ensure_rebase_markers(&state)?;
                }
                if matches!(state.phase, Phase::Paused(_)) {
                    history.resume_pause(&mut state)?;
                }
                if kind == HistoryKind::Rebase && matches!(state.phase, Phase::Stopped(_)) {
                    let unmerged = history.unmerged_paths()?;
                    if !unmerged.is_empty() {
                        return Ok(HistoryOutcome::Conflicted(unmerged));
                    }
                }
                if matches!(state.phase, Phase::Stopped(_)) && state.unmarked_pick() {
                    history.stage_resolution(&mut state)?;
                } else if matches!(state.phase, Phase::Stopped(_))
                    && history.empty_resolution(&state)?
                {
                    // C Git: an empty resolution is never committed by
                    // --continue. Cherry-pick stops again; rebase drops it.
                    if kind == HistoryKind::CherryPick {
                        return Ok(HistoryOutcome::StoppedEmpty);
                    }
                    history.drop_empty(&mut state)?;
                } else if matches!(state.phase, Phase::Stopped(_)) {
                    state.manual_merge_commit = kind == HistoryKind::Merge;
                    let message = if state.manual_merge_commit {
                        Some(history.manual_merge_message(&state, &request.message)?)
                    } else {
                        None
                    };
                    history.commit_resolution(&mut state, None, message.as_deref())?;
                }
                history.run(&mut state)?
            }
        };
        drop(guard);
        if matches!(outcome, HistoryOutcome::Complete) {
            history.restore_autostash(&state)?;
            history.notify_completion(&state)?;
        }
        Ok(outcome)
    }

    pub fn rebase_edit_todo(
        &self,
        request: &CommitRequest,
        sequence: &dyn Runner,
    ) -> Result<(), Error> {
        let mut history = History::open(self, request)?;
        history.sequence = Some(sequence);
        let _guard = history.local.worktrees_lock()?;
        let mut state = State::load(&history.local.git, history.local.hash())?
            .filter(|state| state.interactive.is_some())
            .ok_or(Error::UnsupportedHistory(
                "no interactive rebase in progress",
            ))?;
        let start = match state.phase {
            Phase::Paused(_) | Phase::Ready => state.position,
            Phase::Stopped(_) => state.position + 1,
            Phase::MovingPrefix(_) | Phase::Publishing { .. } | Phase::Applying(_) => {
                return Err(Error::UnsupportedHistory("rebase step was interrupted"));
            }
        }
        .max(usize::from(!state.root_replay));
        let initial = history.render_todo(&state, start..state.todo.len())?;
        let edited = sequence.edit_todo(&initial)?;
        history.replace_todo(&mut state, start, &edited)?;
        history.write_state(&state)?;
        let dir = history.local.git.sub(REBASE)?;
        history.rebase_todo(&state, &dir)
    }

    /// The editor template left by `merge --squash`: `SQUASH_MSG`, then any
    /// conflict list in `MERGE_MSG`.
    pub fn squash_message(&self) -> Result<Option<Vec<u8>>, Error> {
        let git = self.git_dir_anchor()?;
        let Some(mut message) = read(&git, SQUASH_MSG, LIMIT)? else {
            return Ok(None);
        };
        if git.lstat(b"MERGE_HEAD")?.is_none()
            && let Some(conflicts) = read(&git, MESSAGE, LIMIT)?
        {
            message.extend_from_slice(&conflicts);
        }
        Ok(Some(message))
    }

    /// The default message for committing a stopped merge without an editor.
    pub fn integration_merge_message(&self) -> Result<Option<Vec<u8>>, Error> {
        let git = self.git_dir_anchor()?;
        if let Some(state) = self.resolution_state(&git)?
            && state.manual_resolution()
            && matches!(state.phase, Phase::Stopped(_))
            && !externally_finished(&self.inner, &state)?
        {
            return Ok(
                read(&git, MESSAGE, LIMIT)?.map(|message| resolution_message(&state, message))
            );
        }
        Ok(None)
    }

    fn resolution_state(&self, git: &Anchor) -> Result<Option<State>, Error> {
        let journal = State::load(git, self.object_hash())?;
        if journal.is_some() || git.lstat(MESSAGE)?.is_none() {
            return Ok(journal);
        }
        State::staged_revert(&History::open_local(self)?)
    }

    pub(super) fn commit_integration_merge(
        &self,
        request: &CommitRequest,
        signer: Option<&crate::signing::Signer<'_>>,
        hooks: Option<&CommitHooks<'_>>,
    ) -> Result<Option<(CommitOutcome, Vec<u8>)>, Error> {
        let git = self.git_dir_anchor()?;
        let Some(mut state) = self.resolution_state(&git)? else {
            return Ok(None);
        };
        if externally_finished(&self.inner, &state)? {
            let mut history = History::open_checked(self, MergeRequest::from(request), true)?;
            history.enable_sparse()?;
            let _guard = history.local.worktrees_lock()?;
            history.clean_external_integration(&state, None)?;
            return Ok(None);
        }
        if !state.manual_resolution() || state.squash || !matches!(state.phase, Phase::Stopped(_)) {
            return Err(Error::UnsupportedCapability(
                "commit during integration; use --continue or --abort",
            ));
        }
        let mut history = History::open_checked(self, MergeRequest::from(request), true)?;
        history.enable_sparse()?;
        let _guard = history.local.worktrees_lock()?;
        if self
            .resolution_state(&git)?
            .as_ref()
            .map(State::encode)
            .transpose()?
            != Some(state.encode()?)
        {
            return Err(WorkflowError::Conflict(JOURNAL.to_vec()).into());
        }
        let message = history.merge_message(&state, &request.message)?;
        let message = self.commit_hook_message(hooks, &message, false, true, None)?;
        state.manual_merge_commit = state.kind == HistoryKind::Merge;
        let commit = history.commit_resolution(&mut state, signer, Some(&message))?;
        history.finish(&state)?;
        Ok(Some((commit, message)))
    }
}

pub(super) fn rebase_edit_paused(
    git: &Anchor,
    hash: rgit_kernel::oid::HashKind,
) -> Result<bool, Error> {
    Ok(
        State::load(git, hash)?.is_some_and(|state| state.phase == Phase::Paused(Pause::Edit))
            && git.lstat(REBASE)?.is_some(),
    )
}

impl State {
    // A successful revert -n has no remaining sequencer work. Git keeps
    // REVERT_HEAD and MERGE_MSG for a later manual commit, reset or quit.
    // Reconstruct only that single step, never an abort/skip cursor.
    fn staged_revert(local: &LocalRepository) -> Result<Option<Self>, Error> {
        let git = &local.git;
        let Some(message) = read(git, MESSAGE, LIMIT)? else {
            return Ok(None);
        };
        let marker = HistoryKind::Revert.marker();
        let target = if local.store.format().reftable {
            local.direct_ref(marker)?
        } else {
            read(git, marker, LIMIT)?
                .map(|raw| parse_oid(local.hash(), raw.trim_ascii_end()))
                .transpose()?
        };
        let Some(target) = target else {
            return Ok(None);
        };
        if local.store.format().reftable {
            check_revert_copy(git, target)?;
        }
        let line = [b"This reverts commit ".as_slice(), &target.to_hex()?].concat();
        if !message.split(|b| *b == b'\n').any(|s| s.starts_with(&line)) {
            return Ok(None);
        }
        for name in [
            b"MERGE_HEAD".as_slice(),
            b"CHERRY_PICK_HEAD",
            MODE,
            REBASE,
            b"rebase-apply",
            b"sequencer",
            b"BISECT_START",
        ] {
            if git.lstat(name)?.is_some() {
                return Ok(None);
            }
        }
        if local.store.format().reftable
            && (local.direct_ref(b"MERGE_HEAD")?.is_some()
                || local.direct_ref(b"CHERRY_PICK_HEAD")?.is_some())
        {
            return Ok(None);
        }
        // A conflict started by Git can have the same pseudoref and
        // revert subject. Its conflict list survives "git add", and the
        // message can be edited before the unmerged stages are resolved.
        // Neither is a completed -n operation we may adopt.
        if message
            .split(|b| *b == b'\n')
            .any(|line| line == b"# Conflicts:")
        {
            return Ok(None);
        }
        let snapshot = IndexSnapshot::read(git)?;
        if snapshot.bytes().is_none()
            || snapshot
                .decode_for_projection(local, true)?
                .entries
                .iter()
                .any(|entry| entry.stage != 0)
        {
            return Ok(None);
        }
        let head = local.head()?;
        let Some(current) = local.head_oid(&head)? else {
            return Ok(None);
        };
        let mut state = Self::new(HistoryKind::Revert, head, current, vec![target]);
        state.phase = Phase::Stopped(tree_id(&local.store.object_database()?, current)?);
        state.no_commit = true;
        Ok(Some(state))
    }

    fn new(kind: HistoryKind, original_head: Head, original: Oid, todo: Vec<Oid>) -> Self {
        Self {
            kind,
            original_head,
            original,
            current: original,
            onto: None,
            todo,
            actions: Vec::new(),
            root_replay: false,
            keep_empty: false,
            updates: BTreeMap::new(),
            rebase: Default::default(),
            rewrites: None,
            position: 0,
            phase: Phase::Ready,
            fast_forward: false,
            no_fast_forward: false,
            manual_merge_commit: false,
            interactive: None,
            label: Vec::new(),
            message: Vec::new(),
            strategy: StrategyOptions::default(),
            ours_strategy: false,
            squash: false,
            mainline: None,
            no_commit: false,
            staged: None,
            empty: None,
            replay: Default::default(),
        }
    }

    fn action(&self, position: usize) -> ReplayAction {
        self.actions
            .get(position)
            .copied()
            .unwrap_or(ReplayAction::Pick)
    }

    // A no-commit pick never creates CHERRY_PICK_HEAD. A no-commit
    // revert still publishes REVERT_HEAD for an explicit commit.
    fn unmarked_pick(&self) -> bool {
        self.no_commit && self.kind == HistoryKind::CherryPick
    }

    fn between_reverts(&self) -> bool {
        self.kind == HistoryKind::Revert && self.position > 0 && matches!(self.phase, Phase::Ready)
    }

    fn manual_resolution(&self) -> bool {
        self.kind == HistoryKind::Merge
            || (matches!(self.kind, HistoryKind::CherryPick | HistoryKind::Revert)
                && self.todo.len() == 1
                && !self.unmarked_pick())
    }

    fn marker_contents(&self) -> Result<Vec<u8>, Error> {
        if self.kind == HistoryKind::Merge {
            let mut contents = Vec::new();
            for &id in &self.todo {
                contents.extend_from_slice(&direct(id)?);
            }
            Ok(contents)
        } else {
            direct(self.todo[self.position])
        }
    }

    fn replaying_root(&self) -> bool {
        self.root_replay && self.position == 0
    }

    fn control(&self) -> Option<&Control> {
        self.interactive.as_ref()?.controls.get(&self.position)
    }

    fn label_id(&self, label: &[u8]) -> Result<Oid, Error> {
        self.interactive
            .as_ref()
            .and_then(|state| state.labels.get(label))
            .copied()
            .ok_or(Error::UnsupportedHistory("unknown rebase label"))
    }

    fn head(&self) -> Head {
        if (self.kind == HistoryKind::Rebase && self.position != 0)
            || matches!(self.original_head, Head::Detached(_))
        {
            Head::Detached(self.current)
        } else {
            self.original_head.clone()
        }
    }
}

struct History<'a> {
    shallow: HashSet<ObjectId>,
    repo: &'a Repository,
    local: LocalRepository,
    db: ObjectDatabase,
    request: MergeRequest,
    hooks: Option<CommitHooks<'a>>,
    sparse: Option<SparseWorking<'a>>,
    signer: Option<crate::signing::Signer<'a>>,
    trailer_config: Option<crate::trailers::Config>,
    sequence: Option<&'a dyn Runner>,
    merge_bases: Option<Vec<ObjectId>>,
    // These choices apply only to initial planning. A stopped merge already
    // records the merged tree and can resume through normal conflict recovery.
    merge_signoff: bool,
    stop_before_commit: bool,
    allow_unrelated: bool,
    resolve_strategy: bool,
    rename_threshold: Option<u8>,
    subtree: Option<Vec<u8>>,
    early: Option<Early>,
    /// A new, non-interactive replay checked the complete starting index
    /// and worktree. A reopened journal must always do its own preflight.
    checked_replay: bool,
    _fsync: crate::fsx::FsyncPolicyGuard,
}

/// An index that is already being compared with the worktree.
struct Early {
    snapshot: IndexSnapshot,
    input: crate::inspection::IndexState,
    refresh: super::index::Refresh,
    staged: Tree,
    trees: Option<super::switch::StagedTrees>,
}

impl Early {
    /// Load the index and start the refresh that planning needs. Problems are
    /// left for planning to report, in its own order.
    fn look(local: &LocalRepository, sparse: bool) -> Option<Self> {
        let snapshot = IndexSnapshot::read(&local.git).ok()?;
        let input = snapshot.decode_for_projection(local, sparse).ok()?;
        let files = (local.workdir().ok()?, &local.store);
        let refresh = super::index::Refresh::start(&input, files);
        let staged = indexed_gitlinks(&input.entries, sparse).ok()?;
        let trees = local.staged_trees(&staged).ok()?;
        Some(Self {
            snapshot,
            input,
            refresh,
            staged,
            trees,
        })
    }
}

impl<'a> History<'a> {
    fn restore_autostash(&self, state: &State) -> Result<(), Error> {
        if let Some(id) = state.rebase.autostash {
            self.local.apply_checked_stash(0, true, false, Some(id))?;
        }
        Ok(())
    }

    fn prepare_trailers(&self, state: &State) -> Result<Option<crate::trailers::Config>, Error> {
        if !state.rebase.trailers.is_empty() {
            let config = crate::trailers::Config::load(Some(self.repo), self.repo.git_dir(), &[])?;
            // Validate additions and reject external trailer commands before checkout.
            state.rebase.decorate(b"subject\n", &config)?;
            return Ok(Some(config));
        }
        Ok(None)
    }

    fn runner(&self) -> Result<&dyn Runner, Error> {
        self.sequence.ok_or(Error::UnsupportedCapability(
            "interactive rebase requires a runner",
        ))
    }

    fn render_todo(
        &self,
        state: &State,
        positions: std::ops::Range<usize>,
    ) -> Result<Vec<u8>, Error> {
        self.render_todo_with_exec(state, positions, &[])
    }

    fn render_todo_with_exec(
        &self,
        state: &State,
        positions: std::ops::Range<usize>,
        commands: &[Vec<u8>],
    ) -> Result<Vec<u8>, Error> {
        for command in commands {
            if command.trim_ascii().is_empty()
                || command.iter().any(|b| matches!(b, 0 | b'\r' | b'\n'))
            {
                return Err(WorkflowError::Malformed("rebase exec command").into());
            }
        }
        let mut output = Vec::new();
        let mut folded_start = positions.start;
        for position in positions {
            let id = state.todo[position];
            let control = state
                .interactive
                .as_ref()
                .and_then(|s| s.controls.get(&position));
            if let Some(control) = control {
                control.write(&mut output)?;
            } else {
                output.extend_from_slice(state.action(position).command());
                output.push(b' ');
                output.extend_from_slice(&id.to_hex()?);
                output.push(b' ');
                output.extend(
                    subject(&read_commit(&self.db, id)?.data)
                        .into_iter()
                        .map(|byte| if byte.is_ascii_control() { b' ' } else { byte }),
                );
            }
            output.push(b'\n');
            if !state.action(position + 1).folds() {
                if state.interactive.is_none() && !state.updates.is_empty() {
                    for id in &state.todo[folded_start..=position] {
                        if let Some(group) = state.updates.get(id) {
                            for name in group.names.iter().rev() {
                                Control::UpdateRef(name.clone()).write(&mut output)?;
                                output.extend_from_slice(b"\n\n");
                            }
                        }
                    }
                }
                if matches!(control, None | Some(Control::Merge { .. })) {
                    for command in commands {
                        if output.len().saturating_add(command.len() + 6) > LIMIT {
                            return Err(WorkflowError::Limit("rebase todo").into());
                        }
                        output.extend_from_slice(b"exec ");
                        output.extend_from_slice(command);
                        output.push(b'\n');
                    }
                }
                folded_start = position + 1;
            }
        }
        Ok(output)
    }

    fn replace_todo(&self, state: &mut State, start: usize, text: &[u8]) -> Result<(), Error> {
        let resolve = |hex: &[u8]| {
            if hex.len() < 4 || !hex.iter().all(u8::is_ascii_hexdigit) {
                return Err(Error::UnsupportedHistory(
                    "interactive rebase requires a commit id",
                ));
            }
            self.local.resolve_commit(hex)
        };
        let steps = interactive::parse(text, resolve)?;
        let mut todo = state.todo[..start].to_vec();
        let mut actions: Vec<_> = (0..start).map(|position| state.action(position)).collect();
        let interactive = state.interactive.get_or_insert_with(Interactive::default);
        interactive.controls.retain(|&position, _| position < start);
        let mut previous_refs = std::mem::take(&mut interactive.refs);
        for (old, group) in std::mem::take(&mut state.updates) {
            for name in group.names {
                previous_refs.insert(name, interactive::RefUpdate { old, new: None });
            }
        }
        let mut labels = BTreeSet::new();
        for control in interactive.controls.values() {
            match control {
                Control::Label(name) => {
                    labels.insert(name.clone());
                }
                Control::UpdateRef(name) => {
                    let update = previous_refs
                        .remove(name)
                        .ok_or(WorkflowError::Malformed("rebase ref update"))?;
                    interactive.refs.insert(name.clone(), update);
                }
                Control::Break | Control::Exec(_) | Control::Reset(_) | Control::Merge { .. } => {}
            }
        }
        let mut used: BTreeSet<_> = todo
            .iter()
            .enumerate()
            .skip(usize::from(!state.root_replay))
            .filter(|(index, _)| !interactive.controls.contains_key(index))
            .map(|(_, &id)| id)
            .collect();
        let mut can_fold = start > usize::from(!state.root_replay)
            && !interactive.controls.contains_key(&(start - 1))
            && actions.last() != Some(&ReplayAction::Drop);
        for step in steps {
            match step {
                Step::Commit(action, commit) => {
                    if action.folds() && !can_fold {
                        return Err(Error::UnsupportedHistory(
                            "rebase fixup or squash needs a preceding commit",
                        ));
                    }
                    let id = resolve(commit)?;
                    if !used.insert(id) {
                        return Err(Error::UnsupportedHistory(
                            "duplicate interactive rebase commit",
                        ));
                    }
                    replay_change(&self.db, HistoryKind::Rebase, id, None)?;
                    if todo.is_empty() && action == ReplayAction::Drop {
                        continue;
                    }
                    todo.push(id);
                    actions.push(action);
                    can_fold = action != ReplayAction::Drop;
                }
                Step::Control(control) => {
                    let placeholder = todo.first().copied().ok_or(Error::UnsupportedHistory(
                        "root rebase must start with a commit",
                    ))?;
                    match &control {
                        Control::Label(label) => {
                            if !labels.insert(label.clone()) {
                                return Err(Error::UnsupportedHistory("duplicate rebase label"));
                            }
                        }
                        Control::Reset(label) => {
                            if !labels.contains(label) {
                                return Err(Error::UnsupportedHistory("unknown rebase label"));
                            }
                        }
                        Control::Merge {
                            labels: merge_labels,
                            ..
                        } => {
                            for label in merge_labels {
                                if !labels.contains(label) {
                                    return Err(Error::UnsupportedHistory("unknown rebase label"));
                                }
                            }
                        }
                        Control::Exec(command) => self.runner()?.validate_exec(command)?,
                        Control::Break => {}
                        Control::UpdateRef(name) => {
                            if state.original_head == Head::Branch(name.clone())
                                || interactive.refs.contains_key(name)
                            {
                                return Err(Error::UnsupportedHistory(
                                    "duplicate or current branch in rebase ref update",
                                ));
                            }
                            let update = if let Some(update) = previous_refs.remove(name) {
                                update
                            } else {
                                let old = self
                                    .local
                                    .direct_ref(name)?
                                    .ok_or_else(|| WorkflowError::Conflict(name.clone()))?;
                                interactive::RefUpdate { old, new: None }
                            };
                            self.preflight_update_ref(name, update.old)?;
                            interactive.refs.insert(name.clone(), update);
                        }
                    }
                    interactive.controls.insert(todo.len(), control);
                    todo.push(placeholder);
                    actions.push(ReplayAction::Pick);
                    can_fold = false;
                }
            }
        }
        if state.root_replay {
            let first = todo.first().copied().ok_or(Error::UnsupportedHistory(
                "root rebase requires at least one commit",
            ))?;
            if single_parent(&self.db, first)?.is_some() {
                return Err(Error::UnsupportedHistory(
                    "interactive root rebase must begin with the root commit",
                ));
            }
            state.onto = Some(first);
        }
        state.todo = todo;
        state.actions = actions;
        state.encode()?;
        Ok(())
    }

    fn resume_pause(&self, state: &mut State) -> Result<(), Error> {
        self.adopt_edit(state)?;
        self.local.check_head(&state.head(), Some(state.current))?;
        let index = IndexSnapshot::read(&self.local.git)?;
        self.clean(&self.local.tree(Some(state.current))?, &index)?;
        state.phase = Phase::Ready;
        self.write_state(state)
    }

    fn adopt_edit(&self, state: &mut State) -> Result<(), Error> {
        if state.phase != Phase::Paused(Pause::Edit) {
            return Ok(());
        }
        let Head::Detached(id) = self.local.head()? else {
            return Err(WorkflowError::Conflict(HEAD.to_vec()).into());
        };
        if id != state.current {
            let parent = single_parent(&self.db, state.current)?;
            let mut next = Some(id);
            let mut remaining = 10_000;
            while next != parent {
                let commit = next.ok_or_else(|| WorkflowError::Conflict(HEAD.to_vec()))?;
                if remaining == 0 || Some(id) == parent {
                    return Err(WorkflowError::Conflict(HEAD.to_vec()).into());
                }
                remaining -= 1;
                next = single_parent(&self.db, commit)?;
            }
            let slot = state
                .rewrites
                .as_mut()
                .and_then(|steps| steps.last_mut())
                .ok_or(WorkflowError::Malformed("rebase edit rewrite record"))?;
            *slot = Some(id);
            state.current = id;
        }
        Ok(())
    }

    fn open(repo: &'a Repository, request: &CommitRequest) -> Result<Self, Error> {
        repo.refuse_unsupported_commit_config()?;
        Self::open_for_commit(repo, request)
    }

    fn open_projected(repo: &'a Repository, request: &CommitRequest) -> Result<Self, Error> {
        Self::open_integration(repo, &MergeRequest::from(request), false)
    }

    fn open_integration(
        repo: &'a Repository,
        request: &MergeRequest,
        allow_shallow: bool,
    ) -> Result<Self, Error> {
        repo.refuse_unsupported_commit_config()?;
        let mut history = Self::open_checked(repo, request.clone(), allow_shallow)?;
        history.enable_sparse()?;
        Ok(history)
    }

    fn enable_sparse(&mut self) -> Result<(), Error> {
        self.sparse = SparseWorking::open(self.repo, self.repo.inner.git_anchor())?;
        Ok(())
    }

    fn decode(&self, snapshot: &IndexSnapshot) -> Result<crate::inspection::IndexState, Error> {
        snapshot.decode_for_projection(&self.local, self.sparse.is_some())
    }

    fn indexed(&self, snapshot: &IndexSnapshot) -> Result<Tree, Error> {
        indexed_gitlinks(&self.decode(snapshot)?.entries, self.sparse.is_some())
    }

    fn worktree_projection(&self, tree: &Tree) -> Result<Option<Tree>, Error> {
        let Some(sparse) = &self.sparse else {
            return Ok(None);
        };
        let mut rules = sparse.rules()?;
        let mut visible = Tree::new();
        for (path, &leaf) in tree {
            if rules.includes(path)? {
                visible.insert(path.clone(), leaf);
            }
        }
        Ok(Some(visible))
    }

    fn open_local(repo: &Repository) -> Result<LocalRepository, Error> {
        Self::open_local_checked(repo, true).map(|(local, _)| local)
    }

    fn open_local_checked(
        repo: &Repository,
        allow_shallow: bool,
    ) -> Result<(LocalRepository, HashSet<ObjectId>), Error> {
        let worktree = repo.work_dir().ok_or(Error::UnsupportedCapability(
            "integration requires a worktree",
        ))?;
        // A submodule Git directory names its worktree with core.worktree,
        // which path discovery refuses. Reopen it from the roots it holds.
        let store = match repo.inner.worktree_anchor() {
            Some(wt)
                if repo
                    .inner
                    .config()
                    .get(b"core", None, b"worktree")
                    .is_some() =>
            {
                crate::store::Repository::open_submodule(
                    repo.inner.git_anchor().clone(),
                    wt.clone(),
                )?
            }
            _ => crate::store::Repository::discover_transport(worktree)?,
        };
        let local = LocalRepository::from_store(store)?;
        for (selected, held) in [
            // Compare against the discovery handles. Reopening both sides
            // by pathname would accept a replacement checkout after fetch.
            (repo.inner.git_anchor(), &local.git),
            (repo.inner.shared(), &local.common),
            (
                repo.inner
                    .worktree_anchor()
                    .ok_or(Error::UnsupportedCapability("worktree required"))?,
                local.workdir()?,
            ),
        ] {
            if selected.id()? != held.id()? {
                return Err(WorkflowError::Conflict(b"repository roots".to_vec()).into());
            }
        }
        let shallow = local.check_history(allow_shallow)?;
        check_object_store(&local.common)?;
        Ok((local, shallow))
    }

    fn open_for_commit(repo: &'a Repository, request: &CommitRequest) -> Result<Self, Error> {
        Self::open_checked(repo, MergeRequest::from(request), false)
    }

    fn open_checked(
        repo: &'a Repository,
        request: MergeRequest,
        allow_shallow: bool,
    ) -> Result<Self, Error> {
        let _fsync = repo.enter_fsync_policy()?;
        repo.inspection_execution_policy()?;
        repo.refuse_unsupported_commit_encoding()?;
        if let Some(identity) = &request.commit {
            validate_signature(&identity.author)?;
            validate_signature(&identity.committer)?;
        }
        if let Some(committer) = &request.reflog_committer {
            validate_signature(committer)?;
        }
        if request.message.contains(&0) {
            return Err(WorkflowError::Malformed("integration message").into());
        }
        let (local, shallow) = Self::open_local_checked(repo, allow_shallow)?;
        // Keep the configured promisor so checkout can batch missing blobs.
        // Integration always reads the actual history without replacements.
        if local.store.shared().id()? != local.common.id()? {
            return Err(WorkflowError::Conflict(b"repository roots".to_vec()).into());
        }
        let db = local.store.raw_object_database().map_err(boxed)?;
        Ok(Self {
            repo,
            local,
            shallow,
            db,
            request,
            hooks: None,
            sparse: None,
            signer: None,
            trailer_config: None,
            sequence: None,
            merge_signoff: false,
            merge_bases: None,
            stop_before_commit: false,
            allow_unrelated: false,
            resolve_strategy: false,
            rename_threshold: None,
            subtree: None,
            early: None,
            checked_replay: false,
            _fsync,
        })
    }

    fn require_commit_identity(&self) -> Result<&CommitIdentity, Error> {
        self.request
            .commit
            .as_ref()
            .ok_or_else(|| MissingCommitIdentity.into())
    }

    fn commit_request(&self) -> Result<CommitRequest, Error> {
        let identity = self.require_commit_identity()?;
        Ok(CommitRequest {
            message: self.request.message.clone(),
            author: identity.author.clone(),
            committer: identity.committer.clone(),
            allow_empty: self.request.allow_empty,
        })
    }

    fn prepared_commit(&self, message: Vec<u8>) -> PreparedCommit {
        PreparedCommit {
            message,
            identity: self.request.commit.clone(),
            allow_empty: self.request.allow_empty,
        }
    }

    fn reflog_signature(&self) -> Result<Signature, Error> {
        if let Some(committer) = &self.request.reflog_committer {
            return Ok(committer.clone());
        }
        if let Some(identity) = &self.request.commit {
            return Ok(identity.committer.clone());
        }
        self.local.log_identity()
    }

    fn create_reflogs(&self) -> Result<bool, Error> {
        if self
            .repo
            .config_cow("core.logallrefupdates")
            .is_some_and(|value| value.eq_ignore_ascii_case(b"always"))
        {
            return Ok(true);
        }
        Ok(self
            .repo
            .config_bool("core.logallrefupdates")?
            .unwrap_or(!self.repo.is_bare()))
    }

    fn will_log_ref(&self, expected: &Head, next: &Head) -> Result<bool, Error> {
        if self.create_reflogs()? {
            return Ok(true);
        }
        let branch = match (expected, next) {
            (Head::Branch(name), _) | (_, Head::Branch(name)) => Some(name.as_slice()),
            _ => None,
        };
        if let Some(stack) = self.local.store.transport_reftable().map_err(boxed)? {
            let Some(table) = stack.snapshot().map_err(boxed)? else {
                return Ok(false);
            };
            let has_log = |name: &[u8]| -> Result<bool, Error> {
                let start = table
                    .logs
                    .partition_point(|entry| entry.key.as_slice() < name);
                for entry in &table.logs[start..] {
                    let (candidate, _) =
                        crate::reftable::split_log_key(&entry.key).map_err(boxed)?;
                    if candidate != name {
                        break;
                    }
                    if matches!(entry.record, crate::reftable::Record::Log(Some(_))) {
                        return Ok(true);
                    }
                }
                Ok(false)
            };
            if has_log(HEAD)? {
                return Ok(true);
            }
            return match branch {
                Some(name) => has_log(name),
                None => Ok(false),
            };
        }
        if self.local.git.lstat(&join(b"logs", HEAD))?.is_some() {
            return Ok(true);
        }
        Ok(match branch {
            Some(name) => self.local.common.lstat(&join(b"logs", name))?.is_some(),
            None => false,
        })
    }

    fn will_create_commit(&self, state: &State, prepared: &Prepared) -> bool {
        let conflict = !prepared.plan.stages.is_empty();
        let squash = state.squash;
        let deferred = self.stop_before_commit && !prepared.merge_heads.is_empty();
        !deferred && !squash && !conflict && !state.no_commit && prepared.request.is_some()
    }

    // A linear prefix on the incoming side totally orders its commits.
    // If EVERY path from HEAD hits that prefix, the nearest such hit to
    // the incoming tip dominates every common ancestor. An open frontier
    // (including a side parent beyond the budget) needs the general DAG.
    fn nearby_base(&self, head: Oid, mut tip: Oid) -> Result<Option<Oid>, Error> {
        const LIMIT: usize = 32;
        let mut reader = crate::store::odb::ReadSession::new(&self.db);
        let mut parents = |id| {
            let object = reader.read(id).map_err(boxed)?;
            if object.kind != KernelKind::Commit {
                return Err(WorkflowError::Malformed("commit type").into());
            }
            crate::graph::commit_parents(&object.data, self.local.hash())
        };
        let mut chain = vec![tip];
        let head_parents = parents(head)?;
        for _ in 0..LIMIT {
            let edges = parents(tip)?;
            if edges.contains(&head.into()) {
                return Ok(Some(head));
            }
            if chain.last() == Some(&tip)
                && let [parent] = edges.as_slice()
            {
                chain.push(parent.oid());
                if head_parents.as_slice() == edges.as_slice() {
                    return Ok(Some(parent.oid()));
                }
            }
            let Some(first) = edges.first() else { break };
            tip = first.oid();
        }
        let mut pending = vec![head];
        let mut seen = BTreeSet::new();
        let mut nearest = chain.len();
        while let Some(id) = pending.pop() {
            if let Some(rank) = chain.iter().position(|&node| node == id) {
                nearest = nearest.min(rank);
            } else if seen.insert(id) {
                if seen.len() > LIMIT {
                    return Ok(None);
                }
                let edges = if id == head {
                    head_parents.clone()
                } else {
                    parents(id)?
                };
                if edges.is_empty() || pending.len() + edges.len() > LIMIT {
                    return Ok(None);
                }
                pending.extend(edges.into_iter().map(|id| id.oid()));
            }
        }
        Ok(chain.get(nearest).copied())
    }

    fn start_replay(&mut self) -> Result<(Head, Oid), Error> {
        if self.sparse.is_some() {
            return self.start();
        }
        let start = self.start_head()?;
        let snapshot = IndexSnapshot::read(&self.local.git)?;
        let input = self.decode(&snapshot)?;
        super::switch::check_integration_index(&input.entries, false)?;
        // Keep checkout's normalization and gitlink rules for the cases
        // where status and checkout can intentionally disagree.
        if input.entries.iter().any(|entry| entry.mode == 0o160000)
            || !self.repo.checkout_status()?.tracked.is_empty()
        {
            return self.start();
        }
        snapshot.confirm(&self.local.git)?;
        self.local.check_head(&start.0, Some(start.1))?;
        self.checked_replay = true;
        Ok(start)
    }

    fn start(&self) -> Result<(Head, Oid), Error> {
        let (head, id) = self.start_head()?;
        let index = IndexSnapshot::read(&self.local.git)?;
        let staged = self.indexed(&index)?;
        let tree = self.local.indexed_snapshot(
            &mut crate::store::odb::ReadSession::new(&self.db),
            id,
            &staged,
        )?;
        Self::check_staged(&tree.leaves, &staged)?;
        self.check_worktree(&tree.leaves)?;
        Ok((head, id))
    }

    fn start_head(&self) -> Result<(Head, Oid), Error> {
        self.no_operation()?;
        let head = self.local.head()?;
        let id = self
            .local
            .head_oid(&head)?
            .ok_or(Error::UnsupportedHistory("unborn HEAD"))?;
        Ok((head, id))
    }

    fn no_operation(&self) -> Result<(), Error> {
        self.local.preflight()?;
        if let Some(stack) = self.local.store.transport_reftable().map_err(boxed)? {
            for name in [
                b"CHERRY_PICK_HEAD".as_slice(),
                b"REVERT_HEAD",
                b"MERGE_AUTOSTASH",
            ] {
                if stack.reference(name).map_err(boxed)?.is_some() {
                    return Err(Error::UnsupportedCapability(
                        "in-progress repository operation",
                    ));
                }
            }
        }
        // `rebase --quit` intentionally leaves `REBASE_HEAD` and `MERGE_MSG` on
        // disk (matching C Git) after removing `rebase-merge/`, so those two
        // files alone do not indicate an active integration.
        for name in [MODE, b"BISECT_LOG"] {
            if self.local.git.lstat(name)?.is_some() {
                return Err(Error::UnsupportedCapability(
                    "in-progress repository operation",
                ));
            }
        }
        Ok(())
    }

    /// `checked` is an index snapshot already found free of conflicts.
    fn clean_external_integration(
        &self,
        state: &State,
        checked: Option<&IndexSnapshot>,
    ) -> Result<(), Error> {
        let git = &self.local.git;
        if !externally_finished(&self.local.store, state)?
            || State::load(git, self.local.hash())?
                .as_ref()
                .map(State::encode)
                .transpose()?
                != Some(state.encode()?)
        {
            return Err(WorkflowError::Conflict(JOURNAL.to_vec()).into());
        }
        let snapshot = IndexSnapshot::read(git)?;
        if checked.is_none_or(|checked| checked.bytes() != snapshot.bytes()) {
            self.indexed(&snapshot)?;
        }
        let marker = state.kind.marker();
        if self.local.store.format().reftable
            && matches!(state.phase, Phase::Stopped(_))
            && state.kind != HistoryKind::Merge
            && git.lstat(marker)?.is_some()
        {
            remove_expected(git, marker, state.marker_contents()?)?;
        }
        remove_expected(git, JOURNAL, state.encode()?)
    }

    fn clean(&self, tree: &Tree, index: &IndexSnapshot) -> Result<(), Error> {
        Self::check_staged(tree, &self.indexed(index)?)?;
        self.check_worktree(tree)
    }

    fn check_staged(tree: &Tree, staged: &Tree) -> Result<(), Error> {
        if staged != tree {
            return Err(WorkflowError::ChangedPath(b"index".to_vec()).into());
        }
        Ok(())
    }

    fn check_worktree(&self, tree: &Tree) -> Result<(), Error> {
        let mut checkout = Checkout::new(
            &self.local,
            None,
            tree,
            tree,
            &BTreeSet::new(),
            false,
            &self.db,
        )?;
        let visible = self.worktree_projection(tree)?;
        checkout.require_clean_tree(
            &self.local,
            self.local.workdir()?,
            visible.as_ref().unwrap_or(tree),
            &self.db,
        )
    }

    fn virtual_options(&self, strategy: StrategyOptions) -> super::merge_tree::VirtualOptions {
        super::merge_tree::VirtualOptions {
            space: strategy.space,
            ignore_cr_at_eol: false,
            patience: strategy.patience,
            renormalize: strategy.renormalize,
            rename_threshold: self.rename_threshold,
        }
    }

    fn base(
        &self,
        [left, right]: [Oid; 2],
        reader: &mut crate::store::odb::ReadSession<&ObjectDatabase>,
        ours: &TreeSnapshot,
        theirs: &Tree,
        ready: Option<Result<TreeSnapshot, Error>>,
        strategy: StrategyOptions,
    ) -> Result<(Tree, Vec<u8>, Blobs), Error> {
        const MAX_RESOLVE_BASES: usize = 64;
        let bases = match &self.merge_bases {
            Some(bases) => bases.clone(),
            None => self.repo.integration_bases(left.into(), right.into())?,
        };
        if bases.is_empty() && !self.allow_unrelated {
            return Err(Error::UnsupportedHistory("unrelated integration histories"));
        }
        if ours.leaves == *theirs && self.subtree.is_none() && !strategy.renormalize {
            return Ok((ours.leaves.clone(), b"same tree".to_vec(), Blobs::new()));
        }
        match bases.as_slice() {
            [base] => Ok((
                match ready {
                    Some(ready) => ready?,
                    None => self.local.snapshot_tree(reader, base.oid(), Some(ours))?,
                }
                .leaves,
                self.repo.abbreviate(*base)?.into_bytes(),
                Blobs::new(),
            )),
            [] => Ok((Tree::new(), b"empty tree".to_vec(), Blobs::new())),
            _ if self.resolve_strategy => {
                if bases.len() > MAX_RESOLVE_BASES {
                    return Err(WorkflowError::Limit("resolve merge bases").into());
                }
                let base_trees = bases
                    .iter()
                    .map(|id| {
                        Ok(self
                            .local
                            .snapshot_tree(reader, id.oid(), Some(ours))?
                            .leaves)
                    })
                    .collect::<Result<Vec<_>, Error>>()?;
                let mut paths = BTreeSet::new();
                for path in ours.leaves.keys().chain(theirs.keys()) {
                    paths.insert(path.as_slice());
                }
                for tree in &base_trees {
                    for path in tree.keys() {
                        paths.insert(path.as_slice());
                    }
                }
                let mut base = Tree::new();
                for path in paths {
                    let o = ours.leaves.get(path).copied();
                    let t = theirs.get(path).copied();
                    let chosen = if o == t {
                        o
                    } else {
                        let our_match = base_trees.iter().any(|tree| tree.get(path).copied() == o);
                        let their_match =
                            base_trees.iter().any(|tree| tree.get(path).copied() == t);
                        match (our_match, their_match) {
                            (true, false) => o,
                            (false, true) => t,
                            (true, true) => match (o, t) {
                                (None, Some(leaf)) | (Some(leaf), None) => Some(leaf),
                                (Some(_), Some(_)) | (None, None) => None,
                            },
                            (false, false) => {
                                base_trees.iter().find_map(|tree| tree.get(path).copied())
                            }
                        }
                    };
                    if let Some(leaf) = chosen {
                        base.insert(path.to_vec(), leaf);
                    }
                }
                Ok((
                    base,
                    self.repo.abbreviate(bases[0])?.into_bytes(),
                    Blobs::new(),
                ))
            }
            _ => {
                let (tree, label, blobs) = super::merge_tree::virtual_base_with_options(
                    self.repo,
                    bases,
                    self.virtual_options(strategy),
                )?;
                Ok((
                    tree,
                    label,
                    blobs
                        .into_iter()
                        .map(|(id, data)| (id.oid(), data))
                        .collect(),
                ))
            }
        }
    }

    // Repair only added lines in the original change, before merging it
    // with the new parent. Publish the corrected blobs with the normal plan.
    fn fix_whitespace(
        &self,
        target: Oid,
        base: &Tree,
        theirs: &mut Tree,
        pending: &mut Blobs,
    ) -> Result<(), Error> {
        let parent = single_parent(&self.db, target)?;
        let diff = self.repo.compare_trees(
            &self.local.common,
            parent.map(Into::into),
            target.into(),
            &[],
            crate::log_show::HistoryDiff::Patch,
        )?;
        if diff.patch.is_empty() {
            return Ok(());
        }
        let rules = crate::diff_options::WhitespaceRules::parse(
            self.repo
                .config_value("core.whitespace")
                .unwrap_or_default(),
        )?;
        let mut reader = crate::store::odb::ReadSession::new(&self.db);
        for mut patch in crate::patch_exchange::parse(&diff.patch, 1, false)? {
            if patch.whitespace(rules, true)?.is_empty() {
                continue;
            }
            let Some(path) = patch.new.as_ref() else {
                continue;
            };
            let leaf = theirs
                .get_mut(path)
                .ok_or(WorkflowError::Malformed("rebase patch path"))?;
            if !matches!(leaf.mode, 0o100644 | 0o100755) {
                continue;
            }
            let original = base
                .get(path)
                .map(|old| blob(&mut reader, old.oid))
                .transpose()?
                .unwrap_or_default();
            let fixed = patch.edit(&original, path)?;
            leaf.oid = hash_object(self.local.hash(), ObjectKind::Blob, &fixed)?.oid();
            pending.insert(leaf.oid, fixed);
        }
        Ok(())
    }

    fn onto(&self, name: &[u8]) -> Result<Oid, Error> {
        let Some(split) = name.windows(3).position(|p| p == b"...") else {
            return self.local.resolve_commit(name);
        };
        let endpoint = |name: &[u8]| {
            self.local
                .resolve_commit(if name.is_empty() { b"HEAD" } else { name })
        };
        let bases = self.repo.integration_bases(
            endpoint(&name[..split])?.into(),
            endpoint(&name[split + 3..])?.into(),
        )?;
        match bases.as_slice() {
            [id] => Ok(id.oid()),
            _ => Err(Error::UnsupportedHistory(
                "rebase --onto requires exactly one merge base",
            )),
        }
    }

    fn is_ancestor(&self, ancestor: Oid, tip: Oid) -> Result<bool, Error> {
        Ok(ancestor == tip
            || self.repo.integration_bases(ancestor.into(), tip.into())? == [ancestor.into()])
    }

    // Revalidate the journal against the visible graph under the worktree
    // guard. A changed fast-forward flag must never authorize publication.
    fn validate_shallow_merge(&self, state: &State) -> Result<(), Error> {
        let invalid = || Error::UnsupportedHistory("shallow merge recovery");
        let [target] = state.todo.as_slice() else {
            return Err(invalid());
        };
        let bases = self
            .repo
            .integration_bases(state.original.into(), (*target).into())?;
        let forward = !state.no_fast_forward && bases == [state.original.into()];
        if bases.is_empty()
            || bases == [(*target).into()]
            || forward != state.fast_forward
            || state.squash
            || state.ours_strategy
            || (forward && state.manual_merge_commit)
            || (state.position == 0 && state.current != state.original)
        {
            return Err(invalid());
        }
        let result = match state.phase {
            Phase::Publishing { result, .. } => result,
            Phase::Ready if state.position == 1 => state.current,
            Phase::MovingPrefix(_) | Phase::Paused(_) => return Err(invalid()),
            Phase::Stopped(_) if forward => return Err(invalid()),
            Phase::Stopped(_) | Phase::Applying(_) | Phase::Ready => return Ok(()),
        };
        if forward {
            if result != *target {
                return Err(invalid());
            }
        } else {
            let commit = read_commit(&self.db, result)?;
            if crate::graph::commit_parents(&commit.data, result.kind())?
                != [state.original.into(), (*target).into()]
            {
                return Err(invalid());
            }
        }
        Ok(())
    }

    fn octopus_plan(
        &self,
        state: &State,
        ours: &Tree,
        merge_heads: &[Oid],
        theirs_label: &[u8],
    ) -> Result<IntegrationPlan, Error> {
        let mut merged = IntegrationPlan::clean(ours.clone());
        let mut tips = vec![state.current];
        for &tip in merge_heads {
            let bases = if tips.len() == 1 {
                self.repo.integration_bases(tips[0].into(), tip.into())?
            } else {
                let mut roots = Vec::with_capacity(1 + tips.len());
                roots.push(tip.into());
                roots.extend(tips.iter().map(|&id| ObjectId::from(id)));
                self.repo
                    .hypothetical_merge_bases(&roots, crate::GraphLimits::default())?
            };
            let (base_tree, label, mut virtual_blobs) = match bases.as_slice() {
                [base] => (
                    self.local.tree(Some(base.oid()))?,
                    self.repo.abbreviate(*base)?.into_bytes(),
                    Blobs::new(),
                ),
                [] if self.allow_unrelated => (Tree::new(), b"empty tree".to_vec(), Blobs::new()),
                [] => return Err(Error::UnsupportedHistory("unrelated integration histories")),
                _ => {
                    let (tree, label, blobs) = super::merge_tree::virtual_base_with_options(
                        self.repo,
                        bases,
                        self.virtual_options(state.strategy),
                    )?;
                    (
                        tree,
                        label,
                        blobs
                            .into_iter()
                            .map(|(id, data)| (id.oid(), data))
                            .collect(),
                    )
                }
            };
            let combined = CombinedBlobs {
                primary: &merged.blobs,
                fallback: &virtual_blobs,
            };
            let mut next = IntegrationPlan::build(
                self,
                &base_tree,
                &merged.worktree,
                &self.local.tree(Some(tip))?,
                (&label, theirs_label),
                Some(&combined),
                state.strategy,
            )?;
            if !next.stages.is_empty() {
                return Err(Error::OctopusConflict);
            }
            if !virtual_blobs.is_empty() {
                for leaf in next.worktree.values() {
                    if let Some(data) = virtual_blobs.remove(&leaf.oid) {
                        next.blobs.save(&self.local.git, leaf.oid, &data)?;
                    }
                }
            }
            for id in merged.blobs.ids() {
                next.blobs
                    .save(&self.local.git, id, &merged.blobs.read(id)?)?;
            }
            merged = next;
            tips.push(tip);
        }
        Ok(merged)
    }

    fn preflight_state(&self, state: &State) -> Result<(), Error> {
        state.encode()?;
        self.create_reflogs()?;
        if state.fast_forward
            && !state.squash
            && self.will_log_ref(&state.original_head, &state.original_head)?
        {
            self.reflog_signature()?;
        }
        if !self.local.store.format().reftable {
            preflight_path(&self.local.git, b"logs/HEAD")?;
            if let Head::Branch(name) = &state.original_head {
                preflight_path(&self.local.common, name)?;
                preflight_path(&self.local.common, &join(b"logs", name))?;
            }
        }
        for name in [ORIG, JOURNAL, state.kind.marker(), MODE, MESSAGE] {
            preflight_path(&self.local.git, name)?;
        }
        Ok(())
    }

    fn begin(&self, state: &mut State, early: Option<Early>) -> Result<HistoryOutcome, Error> {
        let plan = self.prepare(state, early)?;
        self.begin_prepared(state, plan)
    }

    fn can_fast_rebase(&self, state: &State) -> bool {
        state.kind == HistoryKind::Rebase
            && self.sparse.is_none()
            && !state.root_replay
            && state.interactive.is_none()
            && state.actions.is_empty()
            && !state.rebase.fix_whitespace
            && state.rebase.subtree.is_empty()
            && !state.strategy.renormalize
            && state.todo.len() >= 2
    }

    fn write_in_memory_commit(
        &self,
        parent: Oid,
        tree: Oid,
        request: &CommitRequest,
    ) -> Result<Oid, Error> {
        self.local.sync_object(parent)?;
        let mut data = [b"tree ".as_slice(), &direct(tree)?].concat();
        data.extend_from_slice(b"parent ");
        data.extend_from_slice(&direct(parent)?);
        data.extend_from_slice(b"author ");
        data.extend_from_slice(&format_signature(&request.author));
        data.extend_from_slice(b"\ncommitter ");
        data.extend_from_slice(&format_signature(&request.committer));
        data.extend_from_slice(b"\n\n");
        data.extend_from_slice(&request.message);
        if let Some(signer) = &self.signer {
            signer.sign_commit(self.local.hash(), &mut data)?;
        }
        Ok(self
            .repo
            .write_loose_object_at(&self.local.common, ObjectKind::Commit, &data)?
            .oid())
    }

    fn run_fast_rebase(
        &self,
        state: &mut State,
        start_head: &Head,
        start_tip: Oid,
    ) -> Result<Option<HistoryOutcome>, Error> {
        if start_head != &state.original_head && Some(start_tip) != state.onto {
            return Ok(None);
        }
        // Preflight identity, reflog signature, and state before any lock or write.
        self.require_commit_identity()?;
        if self.will_log_ref(start_head, &state.original_head)? {
            self.reflog_signature()?;
        }
        let guard = self.local.worktrees_lock()?;
        self.no_operation()?;
        self.local.check_head(start_head, Some(start_tip))?;
        if start_head != &state.original_head
            && let Head::Branch(name) = &state.original_head
        {
            self.local.require_unused(name, false)?;
            self.local.check_branch(name, Some(state.original))?;
        }
        self.preflight_state(state)?;
        let snapshot = IndexSnapshot::read(&self.local.git)?;
        if let Some(previous) = State::load(&self.local.git, self.local.hash())? {
            self.clean_external_integration(&previous, Some(&snapshot))?;
        }
        if !self.run_fast_rebase_inner(state, start_head, start_tip, snapshot, true)? {
            return Ok(None);
        }
        let outcome = self.run(state)?;
        drop(guard);
        if matches!(outcome, HistoryOutcome::Complete) {
            self.notify_completion(state)?;
        }
        Ok(Some(outcome))
    }

    fn run_fast_rebase_resume(&self, state: &mut State) -> Result<bool, Error> {
        let start_head = state.head();
        let start_tip = state.current;
        self.local.check_head(&start_head, Some(start_tip))?;
        let snapshot = IndexSnapshot::read(&self.local.git)?;
        self.run_fast_rebase_inner(state, &start_head, start_tip, snapshot, false)
    }

    fn run_fast_rebase_inner(
        &self,
        state: &mut State,
        start_head: &Head,
        start_tip: Oid,
        snapshot: IndexSnapshot,
        starting: bool,
    ) -> Result<bool, Error> {
        let hash = self.local.hash();
        let start_tree = tree_id(&self.db, start_tip)?;
        let mut input = self.decode(&snapshot)?;
        let source_leaves = indexed_gitlinks(&input.entries, false)?;
        let expected_start = self.local.tree(Some(start_tip))?;
        // The index can change after start_replay, so check the snapshot
        // used for checkout even when the initial worktree scan succeeded.
        // Checkout validates affected paths again at publication.
        Self::check_staged(&expected_start, &source_leaves)?;
        let fast_clean = self.checked_replay
            || (!input.entries.iter().any(|entry| entry.mode == 0o160000)
                && self.repo.checkout_status()?.tracked.is_empty());
        if !fast_clean {
            self.check_worktree(&expected_start)?;
        }
        drop(expected_start);

        let start_pos = if starting { 1 } else { state.position };
        let mut cache = ort::TreeCache::new(&self.db, hash);
        let mut left_cache: Option<ort::LeftRenameCache> = None;
        let mut cur_commit = if starting { state.todo[0] } else { start_tip };
        let mut cur_tree = tree_id(&self.db, cur_commit)?;
        let mut rewrites: Vec<Option<Oid>> = if starting {
            vec![None]
        } else {
            state
                .rewrites
                .clone()
                .unwrap_or_else(|| vec![None; start_pos])
        };
        let mut batch_updates: BTreeMap<Oid, Oid> = BTreeMap::new();
        let mut last_rewritten: Option<Oid> = None;
        let mut known_trees: Vec<ObjectId> = vec![cur_tree.into()];

        struct FastStop {
            pos: usize,
            worktree_tree: Oid,
            stages: BTreeMap<Vec<u8>, Stages>,
            message: Vec<u8>,
        }
        let mut fast_stop: Option<FastStop> = None;
        let mut fallback_at: Option<usize> = None;

        for pos in start_pos..state.todo.len() {
            let target = state.todo[pos];
            let reuse_pick = !state.no_fast_forward
                && single_parent(&self.db, target)? == Some(cur_commit)
                && (state.keep_empty || tree_id(&self.db, target)? != cur_tree);
            if reuse_pick {
                cur_commit = target;
                cur_tree = tree_id(&self.db, target)?;
                known_trees.push(cur_tree.into());
                rewrites.push(Some(target));
                last_rewritten = Some(target);
                if state.updates.contains_key(&target) {
                    batch_updates.insert(target, cur_commit);
                }
                left_cache = None;
                continue;
            }

            let change = replay_change(&self.db, HistoryKind::Rebase, target, None)?;
            let base_tree = match change.base {
                Some(id) => tree_id(&self.db, id)?,
                None => ObjectId::empty_tree(hash).oid(),
            };
            let theirs_tree = match change.theirs {
                Some(id) => tree_id(&self.db, id)?,
                None => ObjectId::empty_tree(hash).oid(),
            };
            let request = self.replay_request(state, change)?;
            let replay = replay_label(self.repo, &self.db, target)?;
            let base_label = [b"parent of ".as_slice(), &replay].concat();

            let needs_rebuild = match &left_cache {
                Some(lc) => lc.base_tree() != base_tree || lc.ours_tree() != cur_tree,
                None => true,
            };
            if needs_rebuild {
                left_cache = Some(ort::LeftRenameCache::build(
                    self.repo,
                    &mut cache,
                    base_tree,
                    cur_tree,
                    self.rename_threshold,
                )?);
            }
            let lc = left_cache
                .as_mut()
                .ok_or(WorkflowError::Malformed("missing left rename cache"))?;

            match ort::merge_pick_step(
                self.repo,
                hash,
                &mut cache,
                lc,
                base_tree,
                cur_tree,
                theirs_tree,
                (&base_label, &replay),
                state.strategy,
            )? {
                ort::StepOutcome::Fallback => {
                    fallback_at = Some(pos);
                    break;
                }
                ort::StepOutcome::Conflict {
                    edits,
                    blobs,
                    stages,
                } => {
                    if !blobs.is_empty() {
                        self.repo.install_prepared(
                            &self.local.common,
                            blobs.iter().map(|(&oid, data)| {
                                (oid.into(), ObjectKind::Blob, data.as_slice())
                            }),
                        )?;
                    }
                    for conflict_stages in stages.values() {
                        for leaf in [
                            conflict_stages.base,
                            conflict_stages.ours,
                            conflict_stages.theirs,
                        ]
                        .into_iter()
                        .flatten()
                        {
                            if leaf.mode != 0o160000 {
                                self.local.sync_object(leaf.oid)?;
                            }
                        }
                    }
                    let (worktree_tree, new_trees) = cache.apply_leaf_edits(cur_tree, &edits)?;
                    if !new_trees.is_empty() {
                        self.repo.install_prepared(
                            &self.local.common,
                            new_trees.iter().map(|(oid, data)| {
                                ((*oid).into(), ObjectKind::Tree, data.as_slice())
                            }),
                        )?;
                        cache.installed();
                        known_trees.extend(new_trees.iter().map(|(oid, _)| ObjectId::from(*oid)));
                    }
                    let loose = cache.loose_read_trees().clone();
                    if !loose.is_empty() {
                        self.local.sync_checkout_objects(loose)?;
                        cache.clear_loose_read_trees();
                    }
                    fast_stop = Some(FastStop {
                        pos,
                        worktree_tree,
                        stages,
                        message: request.message,
                    });
                    break;
                }
                ort::StepOutcome::Clean {
                    edits,
                    blobs,
                    right_delta,
                } => {
                    if !blobs.is_empty() {
                        self.repo.install_prepared(
                            &self.local.common,
                            blobs.iter().map(|(&oid, data)| {
                                (oid.into(), ObjectKind::Blob, data.as_slice())
                            }),
                        )?;
                    }
                    let (next_tree, new_trees) = cache.apply_leaf_edits(cur_tree, &edits)?;
                    if !new_trees.is_empty() {
                        self.repo.install_prepared(
                            &self.local.common,
                            new_trees.iter().map(|(oid, data)| {
                                ((*oid).into(), ObjectKind::Tree, data.as_slice())
                            }),
                        )?;
                        cache.installed();
                        known_trees.extend(new_trees.iter().map(|(oid, _)| ObjectId::from(*oid)));
                    }
                    let loose = cache.loose_read_trees().clone();
                    if !loose.is_empty() {
                        self.local.sync_checkout_objects(loose)?;
                        cache.clear_loose_read_trees();
                    }
                    let empty = next_tree == cur_tree;
                    let choice = if empty {
                        self.empty_choice(state, target)?
                    } else {
                        EmptyChoice::Keep
                    };
                    match choice {
                        EmptyChoice::Drop => {
                            rewrites.push(None);
                            last_rewritten = None;
                            if state.updates.contains_key(&target) {
                                batch_updates.insert(target, cur_commit);
                            }
                            lc.advance(
                                &mut cache,
                                theirs_tree,
                                cur_tree,
                                &right_delta,
                                &BTreeMap::new(),
                            )?;
                        }
                        EmptyChoice::Stop => {
                            fast_stop = Some(FastStop {
                                pos,
                                worktree_tree: cur_tree,
                                stages: BTreeMap::new(),
                                message: request.message,
                            });
                            break;
                        }
                        EmptyChoice::Keep => {
                            let new_commit =
                                self.write_in_memory_commit(cur_commit, next_tree, &request)?;
                            ort::record_stat(|s| s.in_memory_commits += 1);
                            cur_commit = new_commit;
                            cur_tree = next_tree;
                            rewrites.push(Some(new_commit));
                            last_rewritten = Some(new_commit);
                            if state.updates.contains_key(&target) {
                                batch_updates.insert(target, cur_commit);
                            }
                            lc.advance(&mut cache, theirs_tree, cur_tree, &right_delta, &edits)?;
                        }
                    }
                }
            }
        }

        if let Some(pos) = fallback_at {
            // If we haven't produced any clean commit before falling back, let
            // the standard per-pick engine handle this pick directly.
            if pos == start_pos || last_rewritten.is_none() || cur_commit == start_tip {
                return Ok(false);
            }
        } else if fast_stop.is_none() && (last_rewritten.is_none() || cur_commit == start_tip) {
            // Publishing records the final pick's mapping. Trailing drops need
            // the ordinary per-pick journal before any checkout.
            return Ok(false);
        }

        let target_tree = fast_stop
            .as_ref()
            .map_or(cur_tree, |stop| stop.worktree_tree);
        let checkout_delta = cache.diff_trees_flat_all(start_tree, target_tree)?;
        let mut target_leaves = source_leaves.clone();
        let mut paths = BTreeSet::new();
        for path in checkout_delta.removed.keys() {
            target_leaves.remove(path);
            paths.insert(path.clone());
        }
        for (path, &(_, new_leaf)) in &checkout_delta.modified {
            target_leaves.insert(path.clone(), new_leaf);
            paths.insert(path.clone());
        }
        for (path, &new_leaf) in &checkout_delta.added {
            target_leaves.insert(path.clone(), new_leaf);
            paths.insert(path.clone());
        }
        if !checkout_delta.added.is_empty() {
            validate_added_names(
                &self.local,
                &target_leaves,
                checkout_delta.added.keys().map(Vec::as_slice),
            )?;
        }

        let stages = fast_stop
            .as_mut()
            .map(|stop| std::mem::take(&mut stop.stages))
            .unwrap_or_default();
        let plan = IntegrationPlan {
            worktree: target_leaves,
            stages,
            blobs: Images::default(),
        };

        let wt = self.local.workdir()?;
        let files = (wt, &self.local.store);
        let refresh = (!fast_clean).then(|| super::index::Refresh::start(&input, files));
        let empty_skipped = BTreeSet::new();
        let encode = || {
            if let Some(refresh) = refresh {
                refresh.finish(&mut input, files);
            } else {
                super::index::smudge_racy_entries(&mut input, true, Some(files));
            }
            plan.index(hash, &input, &empty_skipped, &known_trees)
        };
        let plan_checkout = || {
            Checkout::with_blobs(
                &self.local,
                Some(wt),
                &source_leaves,
                &plan.worktree,
                &paths,
                true,
                (&self.db, Some(&plan.blobs)),
            )
        };
        let (bytes, checkout) = if super::object::failpoint_active() {
            (encode()?, plan_checkout()?)
        } else {
            let io = crate::fsx::current_io_scope();
            std::thread::scope(|scope| -> Result<_, Error> {
                let worker = std::thread::Builder::new().spawn_scoped(scope, move || {
                    let _guard = crate::fsx::enter_io_scope(io);
                    encode()
                })?;
                let checkout = plan_checkout();
                let bytes = worker
                    .join()
                    .map_err(|_| Error::UnsupportedCapability("index encoder panicked"))??;
                Ok((bytes, checkout?))
            })?
        };
        let mut checkout = checkout;
        if fast_clean {
            for path in &paths {
                if source_leaves.contains_key(path) && checkout.was_missing(path) {
                    return Err(WorkflowError::ChangedPath(path.clone()).into());
                }
            }
            let retained: BTreeSet<_> = plan
                .stages
                .keys()
                .filter(|path| !paths.contains(*path) && source_leaves.contains_key(*path))
                .cloned()
                .collect();
            if !retained.is_empty() {
                checkout.require_clean_paths(
                    &self.local,
                    wt,
                    &source_leaves,
                    &self.db,
                    retained,
                )?;
            }
        } else {
            checkout.require_clean_tree(&self.local, wt, &source_leaves, &self.db)?;
        }
        discard((source_leaves, input));

        let mut index_lock =
            LockFile::acquire_at(&self.local.git, b"index", crate::fsx::FsyncComponent::Index)?;
        snapshot.confirm(&self.local.git)?;
        checkout.confirm(wt)?;
        let mut active_head = Head::Detached(start_tip);
        let mut active_tip = start_tip;
        if starting {
            // Record both identities before detaching. Recovery can observe
            // either side of the atomic HEAD replacement.
            state.current = start_tip;
            state.rebase.detaching = Some(start_head.clone());
            self.write_state(state)?;
            self.write_original(state.original)?;
            self.start_rebase_markers(state)?;
            if start_head != &active_head {
                self.move_head(start_head, start_tip, &active_head, start_tip, None)?;
            }
            failpoint("integration.rebase-detached")?;
            state.rebase.detaching = None;
        }
        if let Some(stop) = &fast_stop
            && cur_commit != active_tip
        {
            // The prefix is computed, but its checkout has not started.
            // Either HEAD is valid for abort. Never advance the stopped pick.
            state.current = active_tip;
            state.position = stop.pos;
            state.rewrites = Some(rewrites[..stop.pos].to_vec());
            state.phase = Phase::MovingPrefix(cur_commit);
            self.write_state(state)?;
            let next_head = Head::Detached(cur_commit);
            failpoint("integration.before-prefix-move")?;
            self.move_head(&active_head, active_tip, &next_head, cur_commit, None)?;
            failpoint("integration.after-prefix-move")?;
            active_head = next_head;
            active_tip = cur_commit;
        }
        let head_lock = self.local.store.lock_ref(&self.local.git, HEAD)?;
        let packed_guard = (!self.local.store.format().reftable)
            .then(|| {
                self.local
                    .store
                    .lock_ref(&self.local.common, b"packed-refs")
            })
            .transpose()?;
        snapshot.confirm(&self.local.git)?;
        checkout.confirm(wt)?;
        self.local.check_head(&active_head, Some(active_tip))?;

        let apply_batch_updates = |state: &mut State| {
            for &id in &state.todo[..state.position] {
                if let Some(&new) = batch_updates.get(&id)
                    && let Some(group) = state.updates.get_mut(&id)
                {
                    group.new = Some(new);
                }
            }
        };

        let mut rewrites = Some(rewrites);
        if let Some(stop) = &fast_stop {
            state.current = active_tip;
            state.position = stop.pos;
            state.rewrites = rewrites.take();
            apply_batch_updates(state);
            state.phase = Phase::Applying(target_tree);
            self.write_state(state)?;
            self.stop_markers(state, &stop.message)?;
        } else {
            state.current = active_tip;
            if state.position == 0 {
                state.position = 1;
                state.rewrites = Some(vec![None]);
            }
            state.phase = Phase::Applying(target_tree);
            self.write_state(state)?;
        }

        head_lock.confirm_ownership()?;
        index_lock.confirm_ownership()?;
        if let Some(lock) = &packed_guard {
            lock.confirm_ownership()?;
        }
        snapshot.confirm(&self.local.git)?;
        self.local.check_head(&active_head, Some(active_tip))?;

        failpoint("integration.before-checkout")?;
        checkout.apply(wt, None)?;
        ort::record_stat(|s| s.worktree_checkouts += 1);
        let refreshed = checkout.refreshed_index(&self.local, &bytes)?;
        index_lock.write_all(refreshed.as_deref().unwrap_or(&bytes))?;
        index_lock.sync_content()?;

        if fast_stop.is_some() {
            state.phase = Phase::Stopped(target_tree);
        } else {
            let published_end = fallback_at.unwrap_or(state.todo.len());
            state.position = published_end - 1;
            let mut rewrites = rewrites.take().unwrap_or_default();
            rewrites.truncate(state.position);
            state.rewrites = Some(rewrites);
            apply_batch_updates(state);
            state.current = active_tip;
            state.phase = Phase::Publishing {
                worktree: cur_tree,
                result: cur_commit,
            };
        }
        let journal = stage_file(&self.local.git, JOURNAL, &state.encode()?)?;
        snapshot.confirm(&self.local.git)?;
        index_lock.publish_synced()?;
        journal.publish_synced()?;
        drop(packed_guard);
        drop(head_lock);
        // Only expose the recoverable after-ref cut once the conflict
        // index and journal describe the detached prefix as well.
        if fast_stop.is_some() && active_tip != start_tip {
            failpoint("integration.after-ref")?;
        }
        failpoint(if fast_stop.is_some() {
            "integration.stopped"
        } else {
            "integration.after-index"
        })?;
        Ok(true)
    }

    fn begin_prepared(&self, state: &mut State, plan: Prepared) -> Result<HistoryOutcome, Error> {
        // Refuse overlaps, planning limits, and missing commit or reflog
        // identity before taking the worktree lock or writing any
        // objects/markers. install rechecks the snapshot and observed paths.
        if self.will_create_commit(state, &plan) {
            self.require_commit_identity()?;
        }
        if state.fast_forward
            && !state.squash
            && self.will_log_ref(&state.original_head, &state.original_head)?
        {
            self.reflog_signature()?;
        }
        let guard = self.local.worktrees_lock()?;
        self.no_operation()?;
        self.local
            .check_head(&state.original_head, Some(state.original))?;
        self.preflight_state(state)?;
        if let Some(previous) = State::load(&self.local.git, self.local.hash())? {
            self.clean_external_integration(&previous, Some(&plan.snapshot))?;
        }
        let deferred =
            self.stop_before_commit && !plan.merge_heads.is_empty() && plan.plan.stages.is_empty();
        self.install(state, plan, true)?;
        if deferred {
            return Ok(HistoryOutcome::Paused);
        }
        let outcome = if state.squash {
            self.squash_outcome()?
        } else {
            self.run(state)?
        };
        drop(guard);
        if matches!(outcome, HistoryOutcome::Complete) {
            self.notify_completion(state)?;
        }
        Ok(outcome)
    }

    fn run(&self, state: &mut State) -> Result<HistoryOutcome, Error> {
        loop {
            match state.phase {
                Phase::MovingPrefix(_) | Phase::Applying(_) => {
                    return Err(Error::UnsupportedCapability(
                        "interrupted checkout; use --abort",
                    ));
                }
                Phase::Stopped(_) => {
                    let conflicts = self.conflicts()?;
                    if state.unmarked_pick() && state.todo.len() == 1 {
                        // No sequencer for a single -n pick. Resolution is
                        // ordinary staging, with no --continue to run.
                        self.clear_state(state)?;
                        return Ok(HistoryOutcome::Conflicted(conflicts));
                    }
                    if state.kind == HistoryKind::Revert
                        && state.no_commit
                        && state.position + 1 == state.todo.len()
                        && conflicts.is_empty()
                    {
                        // The index is published and the final step has no
                        // continuation. Leave only Git's commit markers.
                        // Reftable has its own marker, so retire its loose
                        // recovery copy too (Git resets only the stack).
                        if self.local.store.format().reftable {
                            remove_expected(
                                &self.local.git,
                                state.kind.marker(),
                                state.marker_contents()?,
                            )?;
                        }
                        remove_expected(&self.local.git, JOURNAL, state.encode()?)?;
                        return Ok(HistoryOutcome::Complete);
                    }
                    // A stop whose index equals HEAD is an empty stop; a stop
                    // that rerere resolved completely is still a conflict.
                    if conflicts.is_empty()
                        && matches!(state.kind, HistoryKind::CherryPick | HistoryKind::Rebase)
                        && self.indexed(&IndexSnapshot::read(&self.local.git)?)?
                            == self.local.tree(Some(state.current))?
                    {
                        return Ok(HistoryOutcome::StoppedEmpty);
                    }
                    return Ok(HistoryOutcome::Conflicted(conflicts));
                }
                Phase::Paused(_) => return Ok(HistoryOutcome::Paused),
                Phase::Publishing { result, .. } => {
                    let expected = state.head();
                    let next = self.result_head(state, result);
                    let head = self.local.head()?;
                    let id = self.local.head_oid(&head)?;
                    if head != next || id != Some(result) {
                        self.publish_result(state, &expected, &next, result)?;
                    }
                    if state.action(state.position).folds() {
                        failpoint("integration.autosquash-after-ref")?;
                    }
                    failpoint("integration.after-ref")?;
                    let empty_revert = state.kind == HistoryKind::Revert && result == state.current;
                    self.advance(state, Some(result))?;
                    if empty_revert {
                        // Git consumes an empty revert without a commit or
                        // REVERT_HEAD. A sequence can continue at the next item.
                        if state.todo.len() == 1 {
                            self.finish(state)?;
                        }
                        return Ok(HistoryOutcome::StoppedEmpty);
                    }
                }
                Phase::Ready if state.position == state.todo.len() => {
                    self.finish(state)?;
                    return Ok(HistoryOutcome::Complete);
                }
                Phase::Ready => {
                    if let Some(control) = state.control().cloned() {
                        match control {
                            Control::Break => {
                                self.advance_paused(state, None, Some(Pause::Break))?
                            }
                            Control::Exec(command) => {
                                let runner = self.runner()?;
                                runner.validate_exec(&command)?;
                                self.advance_paused(state, None, Some(Pause::Exec))?;
                                failpoint("integration.interactive-before-exec")?;
                                if let Err(error) = runner.exec(&command) {
                                    self.sync_interactive_todo(state)?;
                                    return Err(error.into());
                                }
                                self.resume_pause(state)?;
                            }
                            Control::Label(label) => {
                                state
                                    .interactive
                                    .as_mut()
                                    .ok_or(WorkflowError::Malformed("rebase state"))?
                                    .labels
                                    .insert(label, state.current);
                                self.advance(state, None)?;
                            }
                            Control::UpdateRef(name) => {
                                let update = state
                                    .interactive
                                    .as_mut()
                                    .and_then(|interactive| interactive.refs.get_mut(&name))
                                    .ok_or(WorkflowError::Malformed("rebase ref update"))?;
                                update.new = Some(state.current);
                                self.advance(state, None)?;
                            }
                            Control::Reset(_) | Control::Merge { .. } => {
                                let plan = self.prepare(state, None)?;
                                self.install(state, plan, false)?;
                            }
                        }
                    } else if state.action(state.position) == ReplayAction::Drop {
                        self.advance(state, None)?;
                    } else if self.can_fast_rebase(state)
                        && state.position >= 1
                        && state.staged.is_none()
                        && self.run_fast_rebase_resume(state)?
                    {
                        continue;
                    } else {
                        let plan = self.prepare(state, None)?;
                        self.install(state, plan, false)?;
                    }
                }
            }
        }
    }

    fn result_head(&self, state: &State, result: Oid) -> Head {
        match state.head() {
            Head::Branch(name) if state.kind != HistoryKind::Rebase => Head::Branch(name),
            Head::Branch(_) | Head::Detached(_) => Head::Detached(result),
        }
    }

    /// The tree the next step applies to: the staged result of earlier
    /// `--no-commit` steps, otherwise the current commit's tree.
    fn base_tree(&self, state: &State) -> Result<Tree, Error> {
        match state.staged {
            Some(tree) if state.no_commit => self.local.flatten_tree(&self.db, tree),
            _ => self.local.tree(Some(state.current)),
        }
    }

    fn prepare(&self, state: &State, early: Option<Early>) -> Result<Prepared, Error> {
        self.local.check_head(&state.head(), Some(state.current))?;
        let snapshot = IndexSnapshot::read(&self.local.git)?;
        let files = (self.local.workdir()?, &self.local.store);
        let (mut input, refresh, looked) = match early {
            Some(early)
                if early.snapshot.bytes() == snapshot.bytes()
                    && early.snapshot.modified() == snapshot.modified() =>
            {
                let looked = Some((early.staged, early.trees));
                (early.input, Some(early.refresh), looked)
            }
            _ => (self.decode(&snapshot)?, None, None),
        };
        let (staged, trees) = match looked {
            Some(looked) => looked,
            None => (
                indexed_gitlinks(&input.entries, self.sparse.is_some())?,
                None,
            ),
        };
        let refresh = refresh.unwrap_or_else(|| super::index::Refresh::start(&input, files));
        let mut reader = crate::store::odb::ReadSession::new(&self.db);
        let (current, staged) = if state.staged.is_none() {
            self.local
                .integration_snapshot(&mut reader, state.current, staged, trees)?
        } else {
            let mut current = TreeSnapshot::default();
            current.leaves = self.base_tree(state)?;
            (current, Some(staged))
        };
        let ours = &current.leaves;
        // Only an index that differs from the current commit matters.
        let staged = staged.filter(|staged| staged != ours);
        let carry = state.fast_forward && !state.squash;
        if !carry && staged.is_some() {
            return Err(WorkflowError::ChangedPath(b"index".to_vec()).into());
        }
        let target = match state.control() {
            Some(Control::Reset(label)) => state.label_id(label)?,
            Some(Control::Merge { labels, .. }) => state.label_id(&labels[0])?,
            Some(Control::Break | Control::Exec(_) | Control::Label(_) | Control::UpdateRef(_))
            | None => state.todo[state.position],
        };
        let reuse_pick = state.kind == HistoryKind::Rebase
            && !state.no_fast_forward
            && state.control().is_none()
            && (state.position != 0 || state.root_replay)
            && matches!(
                state.action(state.position),
                ReplayAction::Pick | ReplayAction::Edit
            )
            && (state.replaying_root() || single_parent(&self.db, target)? == Some(state.current))
            && (state.keep_empty
                || state.replaying_root()
                || tree_id(&self.db, target)? != tree_id(&self.db, state.current)?);
        let reuse_cherry = state.replay.fast_forward
            && self.replay_change(state.kind, target, state.mainline)?.base == Some(state.current);
        let moving = state.fast_forward
            || reuse_cherry
            || reuse_pick
            || (state.kind == HistoryKind::Rebase && state.position == 0)
            || matches!(state.control(), Some(Control::Reset(_)));
        let mut other = TreeSnapshot::default();
        let mut known_trees: Vec<_> = current.tree_ids().collect();
        let (plan, request, merge_heads) =
            if state.kind == HistoryKind::Merge && state.ours_strategy {
                (
                    IntegrationPlan::clean(ours.clone()),
                    Some(self.prepared_commit(state.message.clone())),
                    state.todo.clone(),
                )
            } else if state.kind == HistoryKind::Merge && state.todo.len() > 1 {
                (
                    self.octopus_plan(state, ours, &state.todo, &state.label)?,
                    Some(self.prepared_commit(state.message.clone())),
                    state.todo.clone(),
                )
            } else if let Some(Control::Merge {
                labels,
                original,
                edit,
            }) = state.control()
                && labels.len() > 1
            {
                let mut heads = Vec::with_capacity(labels.len());
                for label in labels {
                    heads.push(state.label_id(label)?);
                }
                let mut request = self.commit_request()?;
                request.message = if let Some(original) = original {
                    let original = read_commit(&self.db, *original)?;
                    request.author = commit_author(&original.data)?;
                    commit_message(&original.data).to_vec()
                } else {
                    [b"Merge ".as_slice(), &labels.join(&b' '), b"\n"].concat()
                };
                if *edit {
                    request.message = self.edited_message(&request.message)?;
                }
                let joined_label = labels.join(&b' ');
                (
                    self.octopus_plan(state, ours, &heads, &joined_label)?,
                    Some(PreparedCommit::from_commit(request)),
                    heads,
                )
            } else if moving {
                let moved = self
                    .local
                    .snapshot_tree(&mut reader, target, Some(&current))?;
                known_trees.extend(moved.tree_ids());
                (
                    IntegrationPlan::clean(moved.leaves),
                    if state.replaying_root() && !reuse_pick {
                        let change = self.replay_change(state.kind, target, state.mainline)?;
                        Some(PreparedCommit::from_commit(
                            self.replay_request(state, change)?,
                        ))
                    } else {
                        None
                    },
                    Vec::new(),
                )
            } else {
                let (base, theirs, request, merge_heads) = if state.kind == HistoryKind::Merge {
                    (
                        None,
                        Some(target),
                        self.prepared_commit(state.message.clone()),
                        vec![target],
                    )
                } else if let Some(Control::Merge {
                    labels,
                    original,
                    edit,
                }) = state.control()
                {
                    let mut request = self.commit_request()?;
                    request.message = if let Some(original) = original {
                        let original = read_commit(&self.db, *original)?;
                        request.author = commit_author(&original.data)?;
                        commit_message(&original.data).to_vec()
                    } else {
                        [b"Merge ".as_slice(), &labels[0], b"\n"].concat()
                    };
                    if *edit {
                        request.message = self.edited_message(&request.message)?;
                    }
                    (
                        None,
                        Some(target),
                        PreparedCommit::from_commit(request),
                        vec![target],
                    )
                } else {
                    let change = self.replay_change(state.kind, target, state.mainline)?;
                    let (base, theirs) = (change.base, change.theirs);
                    (
                        base,
                        theirs,
                        PreparedCommit::from_commit(self.replay_request(state, change)?),
                        Vec::new(),
                    )
                };
                let mut ready = None;
                let mut theirs = match theirs {
                    Some(id) => {
                        // Their tree and a single merge base are independent.
                        let base = match self.merge_bases.as_deref() {
                            Some([base]) if !merge_heads.is_empty() => Some(base.oid()),
                            _ => None,
                        };
                        (other, ready) =
                            self.local
                                .snapshot_pair(&mut reader, &self.db, id, base, &current)?;
                        std::mem::take(&mut other.leaves)
                    }
                    None => Tree::new(),
                };
                let replay = if merge_heads.is_empty() {
                    replay_label(self.repo, &self.db, target)?
                } else {
                    Vec::new()
                };
                let (base, base_label, mut pending) = if !merge_heads.is_empty() {
                    self.base(
                        [state.current, target],
                        &mut reader,
                        &current,
                        &theirs,
                        ready.take(),
                        state.strategy,
                    )?
                } else {
                    let label = if state.kind == HistoryKind::Revert {
                        replay.clone()
                    } else {
                        [b"parent of ".as_slice(), &replay].concat()
                    };
                    let tree = match base {
                        Some(id) => {
                            self.local
                                .snapshot_tree(&mut reader, id, Some(&current))?
                                .leaves
                        }
                        None => Tree::new(),
                    };
                    (tree, label, Blobs::new())
                };
                if state.rebase.fix_whitespace {
                    self.fix_whitespace(target, &base, &mut theirs, &mut pending)?;
                }
                let (base, theirs) = if let Some(prefix) = &self.subtree {
                    align_subtree(prefix, ours, base, theirs)
                } else if !state.rebase.subtree.is_empty() && merge_heads.is_empty() {
                    let prefix = &state.rebase.subtree;
                    let shift = |tree: Tree| -> Tree {
                        tree.into_iter()
                            .map(|(name, leaf)| (join(prefix, &name), leaf))
                            .collect()
                    };
                    (shift(base), shift(theirs))
                } else {
                    (base, theirs)
                };
                let theirs_label = if state.kind == HistoryKind::Merge {
                    state.label.clone()
                } else if let Some(Control::Merge { labels, .. }) = state.control() {
                    labels[0].clone()
                } else if state.kind == HistoryKind::Revert {
                    [b"parent of ".as_slice(), &replay].concat()
                } else {
                    replay
                };
                let mut plan = IntegrationPlan::build(
                    self,
                    &base,
                    ours,
                    &theirs,
                    (&base_label, &theirs_label),
                    (!pending.is_empty()).then_some(&pending),
                    state.strategy,
                )?;
                discard((base, theirs));
                if state.rebase.fix_whitespace {
                    for (id, bytes) in std::mem::take(&mut pending) {
                        plan.blobs.save(&self.local.git, id, &bytes)?;
                    }
                }
                // Persist any virtual blob referenced by the final worktree
                // or any conflict stage so objects always precede index/tree
                // names.
                if !pending.is_empty() {
                    for leaf in
                        plan.worktree
                            .values()
                            .copied()
                            .chain(plan.stages.values().flat_map(|stages| {
                                [stages.base, stages.ours, stages.theirs]
                                    .into_iter()
                                    .flatten()
                            }))
                    {
                        if let Some(data) = pending.remove(&leaf.oid) {
                            plan.blobs.save(&self.local.git, leaf.oid, &data)?;
                        }
                    }
                }
                (plan, Some(request), merge_heads)
            };
        known_trees.extend(other.tree_ids());
        let mut paths = changed_paths(ours, &plan.worktree);
        let planned_trees = if state.staged.is_none() && !state.fast_forward {
            let mut trees = current.plan_result(self.local.hash(), &plan.worktree, &paths)?;
            // Either parent can supply the result, including a whole root
            // for --no-ff. Both walks already synced their loose trees.
            current.discard_existing(&mut trees);
            other.discard_existing(&mut trees);
            Some(trees)
        } else {
            None
        };
        drop(reader);
        // Only the index carries unrelated staged changes. The checkout
        // delta, journal tree and published commit stay HEAD -> target.
        let overlay = if carry && let Some(staged) = staged {
            Some(IntegrationPlan::clean(fast_forward_index(
                ours,
                staged,
                &plan.worktree,
                &paths,
            )?))
        } else {
            None
        };
        let index_plan = overlay.as_ref().unwrap_or(&plan);
        // snapshot_tree already validated every target name. Merging
        // staged entries into that tree can introduce a fresh collision.
        if !carry || overlay.is_some() {
            let [_, added] = exclusive_names(ours, &index_plan.worktree);
            validate_added_names(
                &self.local,
                &index_plan.worktree,
                added.iter().map(|(path, _)| path.as_slice()),
            )?;
        }
        let wt = self.local.workdir()?;
        let projection = if self.sparse.is_some() {
            let all_paths: BTreeSet<_> = ours
                .keys()
                .chain(index_plan.worktree.keys())
                .cloned()
                .collect();
            SparsePaths::classify(self.sparse.as_ref(), wt, &all_paths)?
        } else {
            SparsePaths::default()
        };
        // start_replay checked the entire starting worktree. Conflict
        // markers are part of the checkout delta and get the same binding
        // and content checks as clean edits at each publication barrier.
        let delta_only = carry
            || self.checked_replay
            || (state.kind == HistoryKind::Merge
                && !state.squash
                && self.sparse.is_none()
                && state.todo.len() == 1
                && plan.stages.is_empty());
        if delta_only {
            // Sparse exclusions and gitlinks may not enter the ordinary
            // checkout observations. Check those from the root directly.
            for path in &paths {
                if let Some(leaf) = ours.get(path)
                    && (leaf.mode == 0o160000 || projection.outside.contains(path))
                    && !projection.skipped.contains(path)
                    && wt.lstat(path)?.is_none()
                {
                    return Err(WorkflowError::ChangedPath(path.clone()).into());
                }
            }
        }
        paths.retain(|path| !projection.outside.contains(path) || plan.stages.contains_key(path));
        let mut checkout_source = None;
        if self.sparse.is_some() && !plan.stages.is_empty() {
            let mut source = ours.clone();
            for path in plan.stages.keys() {
                if projection.skipped.contains(path) {
                    source.remove(path);
                }
            }
            checkout_source = Some(source);
        }
        let hash = self.local.hash();
        let sparse_ref = self.sparse.as_ref().filter(|s| s.is_sparse_index());
        let local = &self.local;
        let encode = || {
            refresh.finish(&mut input, files);
            if let Some(sparse_ref) = sparse_ref
                && index_plan.stages.is_empty()
            {
                let entries = index_plan.stored_entries(&input, &projection.skipped);
                sparse_ref.plan_stored_index(
                    hash,
                    local.index_version(snapshot.bytes())?,
                    entries,
                    &[],
                )
            } else {
                index_plan
                    .index(hash, &input, &projection.skipped, &known_trees)
                    .map(|bytes| (bytes, BTreeMap::new()))
            }
        };
        let plan_checkout = || {
            if carry && request.is_none() && plan.blobs.is_empty() && plan.stages.is_empty() {
                Checkout::fast_forward(&self.local, wt, ours, &plan.worktree, &paths, &self.db)
            } else {
                Checkout::with_blobs(
                    &self.local,
                    Some(wt),
                    checkout_source.as_ref().unwrap_or(ours),
                    &plan.worktree,
                    &paths,
                    true,
                    (&self.db, Some(&plan.blobs)),
                )
            }
        };
        let (bytes, checkout) = if super::object::failpoint_active() {
            (encode()?, plan_checkout())
        } else {
            let io = crate::fsx::current_io_scope();
            std::thread::scope(|scope| -> Result<_, Error> {
                let worker = std::thread::Builder::new().spawn_scoped(scope, move || {
                    let _guard = crate::fsx::enter_io_scope(io);
                    encode()
                })?;
                let checkout = plan_checkout();
                let bytes = worker
                    .join()
                    .map_err(|_| Error::UnsupportedCapability("index encoder panicked"))??;
                Ok((bytes, checkout))
            })?
        };
        let mut checkout = checkout.map_err(|error| {
            if state.kind == HistoryKind::Merge
                && !state.squash
                && let Error::Other(cause) = &error
                && let Some(WorkflowError::ChangedPath(path)) = cause.downcast_ref()
                && !ours.contains_key(path)
                && index_plan.worktree.contains_key(path)
            {
                return boxed(UntrackedMerge {
                    fast_forward: state.fast_forward,
                    path: path.clone(),
                    source: error,
                });
            }
            error
        })?;
        if delta_only {
            // Use the very snapshot that checkout confirms at each barrier.
            // A prior scan of a detached parent cannot authorize recreation.
            for path in &paths {
                if ours.contains_key(path)
                    && !projection.skipped.contains(path)
                    && checkout.was_missing(path)
                {
                    return Err(WorkflowError::ChangedPath(path.clone()).into());
                }
            }
            // A binary or modify/delete conflict can keep our worktree
            // bytes while replacing stage zero. Protect those preimages
            // too, without rewriting the files or reopening unrelated ones.
            let retained: BTreeSet<_> = plan
                .stages
                .keys()
                .filter(|path| !paths.contains(*path) && ours.contains_key(*path))
                .cloned()
                .collect();
            if !retained.is_empty() {
                checkout.require_clean_paths(&self.local, wt, ours, &self.db, retained)?;
            }
        } else {
            let visible = self.worktree_projection(ours)?;
            checkout.require_clean_tree(
                &self.local,
                wt,
                visible.as_ref().unwrap_or(ours),
                &self.db,
            )?;
        }
        let (bytes, trees) = bytes;
        super::sparse_checkout::install_sparse_trees(&self.local.common, hash, trees)?;
        discard((current.leaves, input));
        Ok(Prepared {
            planned_trees,
            checkout,
            snapshot,
            bytes,
            plan,
            target,
            request,
            merge_heads,
        })
    }

    fn replay_request(&self, state: &State, change: ReplayChange) -> Result<CommitRequest, Error> {
        let base = self.commit_request()?;
        let mut request = change.request(&base);
        if state.replay.origin {
            let origin = state.todo[state.position].to_hex()?;
            let trailers = crate::trailers::message_trailers(&request.message, &Default::default());
            let separator = if trailers.is_empty() {
                b"\n\n".as_slice()
            } else {
                b"\n"
            };
            request.message = [
                request.message.trim_ascii_end(),
                separator,
                b"(cherry picked from commit ",
                &origin,
                b")\n",
            ]
            .concat();
        }
        if state.replay.signoff {
            request.message = crate::trailers::signoff(&request.message, &request.committer);
        }
        let action = state.action(state.position);
        if action.folds() {
            let previous = read_commit(&self.db, state.current)?;
            let message = commit_message(&previous.data);
            let author = headers(&previous.data, b"author ")
                .next()
                .ok_or(WorkflowError::Malformed("autosquash target author"))?;
            request.author = parse_signature(author)?;
            let body = |message: &[u8]| {
                message
                    .split(|&byte| byte == b'\n')
                    .skip_while(|line| line.trim_ascii().is_empty())
                    .skip_while(|line| !line.trim_ascii().is_empty())
                    .skip_while(|line| line.trim_ascii().is_empty())
                    .collect::<Vec<_>>()
                    .join(&b'\n')
            };
            request.message = match action {
                ReplayAction::Fixup => message.to_vec(),
                ReplayAction::FixupEdit | ReplayAction::FixupReplace => {
                    if request.message.starts_with(b"amend! ") {
                        body(&request.message)
                    } else {
                        request.message
                    }
                }
                ReplayAction::Squash => {
                    let additional = if request.message.starts_with(b"squash! ") {
                        body(&request.message)
                    } else {
                        request.message
                    };
                    if additional.trim_ascii().is_empty() {
                        message.to_vec()
                    } else {
                        [
                            message.trim_ascii_end(),
                            b"\n\n",
                            additional.trim_ascii_end(),
                            b"\n",
                        ]
                        .concat()
                    }
                }
                ReplayAction::Pick
                | ReplayAction::Reword
                | ReplayAction::Edit
                | ReplayAction::Drop => {
                    return Err(WorkflowError::Malformed("rebase action").into());
                }
            };
            if request.message.len() > LIMIT {
                return Err(WorkflowError::Limit("autosquash message").into());
            }
        }
        if !action.folds()
            && let Some(config) = &self.trailer_config
        {
            request.message = state.rebase.decorate(&request.message, config)?;
        }
        if !matches!(state.phase, Phase::Stopped(_))
            && (action == ReplayAction::Reword
                || action == ReplayAction::FixupEdit
                || action == ReplayAction::Squash
                    && state.interactive.is_some()
                    && !state.action(state.position + 1).folds())
        {
            request.message = self.edited_message(&request.message)?;
        }
        Ok(request)
    }

    fn edited_message(&self, message: &[u8]) -> Result<Vec<u8>, Error> {
        let message = self.runner()?.edit_message(message)?;
        if message.len() > LIMIT || message.contains(&0) || message.trim_ascii().is_empty() {
            return Err(WorkflowError::Malformed("interactive rebase commit message").into());
        }
        Ok(message)
    }

    fn install(&self, state: &mut State, prepared: Prepared, starting: bool) -> Result<(), Error> {
        let wt = self.local.workdir()?;
        let Prepared {
            planned_trees,
            checkout,
            snapshot,
            bytes,
            plan,
            target,
            mut request,
            merge_heads,
        } = prepared;
        let conflict = !plan.stages.is_empty();
        let squash = state.squash;
        let deferred = self.stop_before_commit && !merge_heads.is_empty();
        let automatic = !conflict && !squash && !deferred && !merge_heads.is_empty();
        if !deferred && !squash && !conflict && !state.no_commit && request.is_some() {
            self.require_commit_identity()?;
        }
        if automatic
            && self.merge_signoff
            && let Some(commit) = &mut request
        {
            let committer = &commit
                .identity
                .as_ref()
                .ok_or(MissingCommitIdentity)?
                .committer;
            commit.message = crate::trailers::signoff(&commit.message, committer);
        }
        let merge_hooks = if automatic {
            self.hooks.as_ref().filter(|options| {
                options.runner.enabled(Hook::PrepareCommitMsg)
                    || (!options.no_verify
                        && (options.runner.enabled(Hook::PreMergeCommit)
                            || options.runner.enabled(Hook::CommitMsg)))
            })
        } else {
            None
        };
        // Keep object-before-name publication without rebuilding an
        // in-memory map of all merged and conflict-marker payloads.
        let mut ids = plan.blobs.ids().peekable();
        while ids.peek().is_some() {
            let mut batch = Vec::new();
            let mut size = 0;
            for id in ids.by_ref().take(256) {
                let bytes = plan.blobs.read(id)?;
                size += bytes.len();
                batch.push((id, bytes));
                if size >= 4 * 1024 * 1024 {
                    break;
                }
            }
            self.repo.install_prepared(
                &self.local.common,
                batch
                    .iter()
                    .map(|(oid, data)| ((*oid).into(), ObjectKind::Blob, data.as_slice())),
            )?;
        }
        for stages in plan.stages.values() {
            for leaf in [stages.base, stages.ours, stages.theirs]
                .into_iter()
                .flatten()
            {
                if leaf.mode != 0o160000 {
                    self.local.sync_object(leaf.oid)?;
                }
            }
        }
        // The carry overlay only affects the index. A fast-forward's
        // checkout and recovery tree are exactly the already walked target.
        let worktree = if state.fast_forward && request.is_none() && !conflict {
            tree_id(&self.db, target)?
        } else if let Some(trees) = planned_trees {
            self.repo.write_planned_trees(&self.local.common, &trees)?;
            trees.root.oid()
        } else {
            self.write_tree(&plan.worktree)?
        };
        let mut empty_stop = false;
        let result = if deferred || squash || conflict || merge_hooks.is_some() || state.no_commit {
            None
        } else if let Some(request) = &request {
            let empty = worktree == tree_id(&self.db, state.current)?
                && merge_heads.is_empty()
                && !matches!(
                    state.action(state.position),
                    ReplayAction::Squash
                        | ReplayAction::Reword
                        | ReplayAction::Edit
                        | ReplayAction::FixupEdit
                        | ReplayAction::FixupReplace
                )
                && !state.replaying_root();
            match if empty {
                self.empty_choice(state, target)?
            } else {
                EmptyChoice::Keep
            } {
                EmptyChoice::Drop => Some(state.current),
                EmptyChoice::Keep => {
                    let commit = request.to_commit_request()?;
                    Some(
                        self.write_commit(state, worktree, &merge_heads, &commit)?
                            .id
                            .oid(),
                    )
                }
                EmptyChoice::Stop => {
                    empty_stop = true;
                    None
                }
            }
        } else {
            Some(target)
        };
        let mut index_lock =
            LockFile::acquire_at(&self.local.git, b"index", crate::fsx::FsyncComponent::Index)?;
        let head_lock = self.local.store.lock_ref(&self.local.git, HEAD)?;
        let expected = state.head();
        let packed_guard = (!self.local.store.format().reftable)
            .then(|| {
                self.local
                    .store
                    .lock_ref(&self.local.common, b"packed-refs")
            })
            .transpose()?;
        let branch_lock = match &expected {
            Head::Branch(name) if !self.local.store.format().reftable => {
                create_ref_dirs(&self.local.common, name)?;
                Some(self.local.lock_branch(name, Some(state.current))?)
            }
            Head::Branch(_) | Head::Detached(_) => None,
        };
        snapshot.confirm(&self.local.git)?;
        checkout.confirm(wt)?;
        self.local.check_head(&expected, Some(state.current))?;
        // Only a rebase leaves markers that need the journal to exist first.
        // Otherwise the journal starts at `Applying`, which abort undoes
        // whether or not ORIG_HEAD was replaced yet.
        let rebasing = state.kind == HistoryKind::Rebase;
        if starting && rebasing {
            self.write_state(state)?;
            self.write_original(state.original)?;
            self.start_rebase_markers(state)?;
        }
        state.phase = Phase::Applying(worktree);
        if starting && !rebasing {
            // Staged before the journal publication, whose drive flush then
            // covers both files. The journal becomes visible before the loose
            // file. A reftable record may precede it, but moves no branch.
            let original = self.stage_original(state.original)?;
            self.write_state(state)?;
            original.publish_synced()?;
        } else {
            self.write_state(state)?;
        }
        let pending_revert = state.kind == HistoryKind::Revert
            && state.no_commit
            && state.position + 1 == state.todo.len();
        if !squash
            && (deferred || conflict || merge_hooks.is_some() || empty_stop || pending_revert)
        {
            let mut message = request
                .ok_or(WorkflowError::Malformed("conflict message"))?
                .message;
            if conflict && state.kind == HistoryKind::Merge {
                append_conflicts(&mut message, plan.stages.keys());
            }
            self.stop_markers(state, &message)?;
        }
        head_lock.confirm_ownership()?;
        index_lock.confirm_ownership()?;
        for lock in [&branch_lock, &packed_guard].into_iter().flatten() {
            lock.confirm_ownership()?;
        }
        snapshot.confirm(&self.local.git)?;
        self.local.check_head(&expected, Some(state.current))?;
        failpoint("integration.before-checkout")?;
        checkout.apply(wt, None)?;
        ort::record_stat(|s| s.worktree_checkouts += 1);
        let refreshed = checkout.refreshed_index(&self.local, &bytes)?;
        index_lock.write_all(refreshed.as_deref().unwrap_or(&bytes))?;
        index_lock.sync_content()?;
        if state.no_commit && !conflict && !pending_revert {
            snapshot.confirm(&self.local.git)?;
            index_lock.publish_synced()?;
            // The staged tree is the next step's base; HEAD never moves.
            state.staged = Some(worktree);
            self.advance(state, None)?;
        } else {
            state.phase = result.map_or(Phase::Stopped(worktree), |result| Phase::Publishing {
                worktree,
                result,
            });
            // One drive flush covers both files. The index is still renamed
            // before the journal claims it was.
            let journal = stage_file(&self.local.git, JOURNAL, &state.encode()?)?;
            snapshot.confirm(&self.local.git)?;
            index_lock.publish_synced()?;
            journal.publish_synced()?;
        }
        drop(branch_lock);
        drop(packed_guard);
        drop(head_lock);
        if !conflict && state.action(state.position).folds() {
            failpoint("integration.autosquash-after-index")?;
        }
        if squash {
            return self.finish_squash(state);
        }
        failpoint(if deferred || conflict || empty_stop {
            "integration.stopped"
        } else {
            "integration.after-index"
        })?;
        if let Some(options) = merge_hooks {
            let message = self.automatic_merge_message(options)?;
            self.commit_resolution(state, None, Some(&message))?;
        }
        Ok(())
    }

    /// Publish `SQUASH_MSG` (and the conflict list in `MERGE_MSG`) after the
    /// squashed index, then retire the journal. HEAD never moves.
    fn finish_squash(&self, state: &State) -> Result<(), Error> {
        let git = &self.local.git;
        failpoint("merge.squash-before-message")?;
        let conflicts = self.unmerged_paths()?;
        write_file(git, SQUASH_MSG, &state.message)?;
        if !conflicts.is_empty() {
            let mut message = Vec::new();
            append_conflicts(&mut message, &conflicts);
            write_file(git, MESSAGE, &message)?;
        }
        failpoint("merge.squash-before-journal")?;
        remove_file(git, JOURNAL)
    }

    fn squash_outcome(&self) -> Result<HistoryOutcome, Error> {
        let conflicts = self.conflicts()?;
        Ok(if conflicts.is_empty() {
            HistoryOutcome::Complete
        } else {
            HistoryOutcome::Conflicted(conflicts)
        })
    }

    fn unmerged_paths(&self) -> Result<Vec<Vec<u8>>, Error> {
        let snap = IndexSnapshot::read(&self.local.git)?;
        Ok(self
            .decode(&snap)?
            .entries
            .into_iter()
            .filter(|entry| entry.stage != 0)
            .map(|entry| entry.path.to_vec())
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect())
    }

    /// Decide what happens to a replayed commit whose result equals HEAD.
    /// A rebase keeps a commit that started empty under `--keep-empty` and
    /// applies `--empty` to one that became empty. An explicit cherry-pick
    /// `--empty=drop|stop` stops on a commit that started empty, as C Git
    /// does. Cherry-pick defaults to Stop and rebase to Drop.
    fn empty_choice(&self, state: &State, target: Oid) -> Result<EmptyChoice, Error> {
        if state.action(state.position).folds() {
            return Ok(EmptyChoice::Drop);
        }
        let started_empty = || -> Result<bool, Error> {
            let change = self.replay_change(state.kind, target, state.mainline)?;
            let tree = |commit: Option<Oid>| match commit {
                Some(commit) => tree_id(&self.db, commit),
                None => Ok(ObjectId::empty_tree(self.local.hash()).oid()),
            };
            Ok(tree(change.base)? == tree(change.theirs)?)
        };
        let mode = |mode: Option<EmptyMode>| match mode {
            Some(EmptyMode::Keep) => EmptyChoice::Keep,
            Some(EmptyMode::Stop) => EmptyChoice::Stop,
            Some(EmptyMode::Drop) | None => EmptyChoice::Drop,
        };
        Ok(match state.kind {
            HistoryKind::Rebase if started_empty()? => {
                if state.keep_empty {
                    EmptyChoice::Keep
                } else {
                    EmptyChoice::Drop
                }
            }
            HistoryKind::Rebase => mode(state.empty),
            HistoryKind::CherryPick if state.replay.allow_empty && started_empty()? => {
                EmptyChoice::Keep
            }
            HistoryKind::CherryPick if state.empty == Some(EmptyMode::Drop) && started_empty()? => {
                EmptyChoice::Stop
            }
            HistoryKind::CherryPick => mode(state.empty.or(Some(EmptyMode::Stop))),
            HistoryKind::Merge | HistoryKind::Revert => EmptyChoice::Drop,
        })
    }

    /// Whether a stopped cherry-pick or rebase under `--empty=drop|stop` has
    /// a fully merged index equal to HEAD's tree.
    fn empty_resolution(&self, state: &State) -> Result<bool, Error> {
        let check = match state.kind {
            HistoryKind::CherryPick => state.empty != Some(EmptyMode::Keep),
            HistoryKind::Rebase => matches!(state.empty, Some(EmptyMode::Drop | EmptyMode::Stop)),
            HistoryKind::Merge | HistoryKind::Revert => false,
        };
        if !check
            || state.no_commit
            || state.action(state.position).folds()
            || state.control().is_some()
        {
            return Ok(false);
        }
        self.local.check_head(&state.head(), Some(state.current))?;
        let snapshot = IndexSnapshot::read(&self.local.git)?;
        if self
            .decode(&snapshot)?
            .entries
            .iter()
            .any(|entry| entry.stage != 0)
        {
            return Ok(false);
        }
        Ok(self.indexed(&snapshot)? == self.local.tree(Some(state.current))?)
    }

    /// `rebase --continue` on an empty resolution: record no commit and
    /// move to the next step.
    fn drop_empty(&self, state: &mut State) -> Result<(), Error> {
        if read(&self.local.git, state.kind.marker(), LIMIT)?.is_some()
            && read(&self.local.git, state.kind.marker(), LIMIT)? != Some(state.marker_contents()?)
        {
            return Err(WorkflowError::Conflict(state.kind.marker().to_vec()).into());
        }
        self.repo.rerere_clear()?;
        failpoint("integration.empty-before-drop")?;
        self.advance(state, None)
    }

    fn conflicts(&self) -> Result<Vec<Vec<u8>>, Error> {
        self.repo.rerere_automatic()?;
        let snap = IndexSnapshot::read(&self.local.git)?;
        Ok(self
            .decode(&snap)?
            .entries
            .into_iter()
            .filter(|entry| entry.stage != 0)
            .map(|entry| entry.path.to_vec())
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect())
    }

    fn merge_message(&self, state: &State, supplied: &[u8]) -> Result<Vec<u8>, Error> {
        // Validate stages before calling commit hooks for a manual resolution.
        self.local.check_head(&state.head(), Some(state.current))?;
        let snapshot = IndexSnapshot::read(&self.local.git)?;
        self.indexed(&snapshot)?;
        if supplied.is_empty() {
            Ok(resolution_message(
                state,
                hooks::read_message(&self.local.git, MESSAGE)?,
            ))
        } else {
            Ok(supplied.to_vec())
        }
    }

    fn manual_merge_message(&self, state: &State, supplied: &[u8]) -> Result<Vec<u8>, Error> {
        let message = self.merge_message(state, supplied)?;
        // Refuse missing commit identity before invoking commit hooks or
        // writing trees/commits, but after confirming HEAD and resolved index.
        self.require_commit_identity()?;
        self.repo
            .commit_hook_message(self.hooks.as_ref(), &message, false, true, None)
    }

    fn automatic_merge_message(&self, options: &CommitHooks<'_>) -> Result<Vec<u8>, Error> {
        let run = |hook, args: &[&[u8]]| {
            let mut call = HookCall::new(args);
            call.no_editor = true;
            hooks::gate(options.runner, hook, call)
        };
        if !options.no_verify {
            run(Hook::PreMergeCommit, &[])?;
        }
        let path = hooks::message_path(self.repo, "MERGE_MSG");
        let path = path.as_os_str().as_encoded_bytes();
        run(Hook::PrepareCommitMsg, &[path, b"merge"])?;
        if !options.no_verify {
            run(Hook::CommitMsg, &[path])?;
        }
        let edited = hooks::read_message(&self.local.git, MESSAGE)?;
        if edited.trim_ascii().is_empty() {
            return Err(WorkflowError::Malformed("empty merge message after hook").into());
        }
        Ok(edited)
    }

    /// Accept a resolved `--no-commit` step: the index becomes the base of
    /// the next step without creating a commit.
    fn stage_resolution(&self, state: &mut State) -> Result<(), Error> {
        if !matches!(state.phase, Phase::Stopped(_)) || !state.no_commit {
            return Err(WorkflowError::Malformed("integration phase").into());
        }
        self.local.check_head(&state.head(), Some(state.current))?;
        let lock =
            LockFile::acquire_at(&self.local.git, b"index", crate::fsx::FsyncComponent::Index)?;
        let snapshot = IndexSnapshot::read(&self.local.git)?;
        if self
            .decode(&snapshot)?
            .entries
            .iter()
            .any(|entry| entry.stage != 0)
        {
            return Err(Error::UnmergedIndex);
        }
        let tree = self.indexed(&snapshot)?;
        self.repo.rerere_automatic()?;
        self.check_resolution(&tree)?;
        let staged = self.write_tree(&tree)?;
        lock.confirm_ownership()?;
        snapshot.confirm(&self.local.git)?;
        state.staged = Some(staged);
        failpoint("integration.no-commit-before-advance")?;
        if staged != tree_id(&self.db, state.current)? {
            return Err(WorkflowError::ChangedPath(b"index".to_vec()).into());
        }
        self.advance(state, None)?;
        drop(lock);
        Ok(())
    }

    /// Check the resolved index and plan its trees. Reads only.
    fn plan_resolution(
        &self,
        snapshot: &IndexSnapshot,
        tree: &Tree,
        parent: Oid,
    ) -> Result<super::commit::TreePlan, Error> {
        // As for an ordinary commit, trees named by the index and present in
        // the store vouch for their blobs. The full check reports errors and
        // fetches promised blobs.
        if self.sparse.is_none()
            && let Some(image) = snapshot.bytes()
            && let Ok(Some(plan)) = self.repo.plan_cached_image(image)
        {
            self.sync_resolution(tree)?;
            return Ok(plan);
        }
        self.check_resolution(tree)?;
        self.plan_tree(tree, parent)
    }

    fn check_resolution(&self, tree: &Tree) -> Result<(), Error> {
        let mut seen = std::collections::HashSet::with_capacity(tree.len());
        let mut blobs: Vec<_> = tree
            .values()
            .filter(|leaf| leaf.mode != 0o160000)
            .map(|leaf| ObjectId::from(leaf.oid))
            .filter(|id| seen.insert(*id))
            .enumerate()
            .collect();
        drop(seen);
        if blobs.len() >= 1024 && !super::object::failpoint_active() {
            blobs.sort_unstable_by_key(|&(_, id)| id);
        }
        // Use the integration database so alternates and promised blobs
        // retain the same lookup policy as checkout.
        let mut reader = crate::store::odb::ReadSession::new(&self.db);
        super::commit::check_blob_headers(&blobs, |id| Ok(reader.read_header(id.oid())?.0.into()))
            .map_err(|(_, error)| error)?;
        drop(reader);
        self.sync_resolution(tree)
    }

    /// Make loose blobs durable before a commit names them.
    fn sync_resolution(&self, tree: &Tree) -> Result<(), Error> {
        // Take the loose inventory after any promisor fetch. A Bloom hit
        // is only a candidate. Never skip a loose copy shadowing a pack.
        let blobs: BTreeSet<_> = tree
            .values()
            .filter(|leaf| leaf.mode != 0o160000)
            .map(|leaf| leaf.oid)
            .collect();
        let objects = self.local.common.sub(b"objects")?;
        let mut inventory = crate::store::odb::ReadSession::new(&self.db);
        let mut loose = BTreeSet::new();
        for id in blobs {
            if inventory.may_be_loose(id)
                && super::object::check_loose_path(&objects, &id.into())?.is_some()
            {
                loose.insert(id);
            }
        }
        self.local.sync_checkout_objects(loose)?;
        validate_names(&self.local, tree.keys().map(Vec::as_slice))
    }

    fn commit_resolution(
        &self,
        state: &mut State,
        signer: Option<&crate::signing::Signer<'_>>,
        message: Option<&[u8]>,
    ) -> Result<CommitOutcome, Error> {
        let Phase::Stopped(worktree) = state.phase else {
            return Err(WorkflowError::Malformed("integration phase").into());
        };
        self.local.check_head(&state.head(), Some(state.current))?;
        let staged_revert = state.kind == HistoryKind::Revert && state.no_commit;
        let table_revert = staged_revert && self.local.store.format().reftable;
        let matches_marker = if table_revert {
            check_revert_copy(&self.local.git, state.todo[state.position])?;
            self.local.direct_ref(state.kind.marker())? == Some(state.todo[state.position])
        } else {
            read(&self.local.git, state.kind.marker(), LIMIT)? == Some(state.marker_contents()?)
        };
        if !matches_marker {
            return Err(WorkflowError::Conflict(state.kind.marker().to_vec()).into());
        }
        // Everything up to the lock only reads, signs and adds objects.
        // The index must still be the one planned from once it is locked.
        let snapshot = IndexSnapshot::read(&self.local.git)?;
        let tree = self.indexed(&snapshot)?;
        let merging = matches!(state.control(), Some(Control::Merge { .. }));
        let mut request = if state.kind == HistoryKind::Merge || merging || staged_revert {
            self.commit_request()?
        } else {
            self.replay_request(
                state,
                self.replay_change(state.kind, state.todo[state.position], state.mainline)?,
            )?
        };
        if let Some(message) = message {
            request.message = message.to_vec();
        } else if state.kind != HistoryKind::Merge || request.message.is_empty() {
            request.message = read(&self.local.git, MESSAGE, LIMIT)?
                .ok_or(WorkflowError::Malformed("MERGE_MSG"))?;
        }
        let merge_heads = if let Some(Control::Merge {
            labels, original, ..
        }) = state.control()
        {
            if let Some(original) = original {
                request.author = commit_author(&read_commit(&self.db, *original)?.data)?;
            }
            labels
                .iter()
                .map(|label| state.label_id(label))
                .collect::<Result<Vec<_>, _>>()?
        } else if state.kind == HistoryKind::Merge {
            state.todo.clone()
        } else {
            Vec::new()
        };
        let plan = self.plan_resolution(&snapshot, &tree, state.current)?;
        if matches!(state.kind, HistoryKind::CherryPick | HistoryKind::Revert)
            && !self.request.allow_empty
            && plan.root.oid() == tree_id(&self.db, state.current)?
        {
            return Err(Error::NothingToCommit);
        }
        let (data, parent) = self.prepare_commit(state, plan.root.oid(), &merge_heads, &request)?;
        let mut data = data;
        if let Some(signer) = signer {
            signer.sign_commit(self.local.hash(), &mut data)?;
        }
        self.repo.write_planned_trees(&self.local.common, &plan)?;
        let outcome = self.install_commit(state, plan.root.oid(), parent, &data)?;
        let result = outcome.id.oid();
        let lock =
            LockFile::acquire_at(&self.local.git, b"index", crate::fsx::FsyncComponent::Index)?;
        snapshot.confirm(&self.local.git)?;
        self.repo.rerere_automatic()?;
        lock.confirm_ownership()?;
        snapshot.confirm(&self.local.git)?;
        // Neither hooks nor a concurrent writer may substitute a loose
        // recovery copy between the initial check and HEAD publication.
        let marker_lock = if table_revert {
            let marker = state.kind.marker();
            let lock = lock_state(&self.local.git, marker)?;
            let target = state.todo[state.position];
            check_revert_copy(&self.local.git, target)?;
            if self.local.direct_ref(marker)? != Some(target) {
                return Err(WorkflowError::Conflict(marker.to_vec()).into());
            }
            Some(lock)
        } else {
            None
        };
        if state.manual_merge_commit {
            let title = request
                .message
                .split(|&byte| byte == b'\n')
                .next()
                .unwrap_or_default();
            state.label = [b"commit (merge): ".as_slice(), title].concat();
        }
        state.phase = Phase::Publishing { worktree, result };
        self.write_state(state)?;
        if state.manual_merge_commit {
            failpoint("integration.manual-merge-before-ref")?;
        }
        if state.action(state.position).folds() {
            failpoint("integration.autosquash-before-resolved-ref")?;
        }
        self.publish_result(
            state,
            &state.head(),
            &self.result_head(state, result),
            result,
        )?;
        if state.action(state.position).folds() {
            failpoint("integration.autosquash-after-ref")?;
        }
        drop(marker_lock);
        self.advance(state, Some(result))?;
        Ok(outcome)
    }

    fn plan_tree(&self, tree: &Tree, parent: Oid) -> Result<super::commit::TreePlan, Error> {
        let entries: Vec<_> = tree
            .iter()
            .map(|(path, leaf)| (path.as_slice(), leaf.mode, ObjectId::from(leaf.oid)))
            .collect();
        let anchors = super::refs::RefAnchors::open(self.repo)?;
        tree_id(&self.db, parent)?;
        Repository::plan_with_existing(self.local.hash(), &entries, Some(&anchors))
    }

    fn write_tree(&self, tree: &Tree) -> Result<Oid, Error> {
        let parent = self
            .local
            .head_oid(&self.local.head()?)?
            .ok_or(Error::UnsupportedHistory("unborn HEAD"))?;
        let plan = self.plan_tree(tree, parent)?;
        self.repo.write_planned_trees(&self.local.common, &plan)?;
        Ok(plan.root.oid())
    }

    fn write_commit(
        &self,
        state: &State,
        tree: Oid,
        merge_heads: &[Oid],
        request: &CommitRequest,
    ) -> Result<CommitOutcome, Error> {
        let (data, parent) = self.prepare_commit(state, tree, merge_heads, request)?;
        self.install_commit(state, tree, parent, &data)
    }

    fn prepare_commit(
        &self,
        state: &State,
        tree: Oid,
        merge_heads: &[Oid],
        request: &CommitRequest,
    ) -> Result<(Vec<u8>, Option<Oid>), Error> {
        let parent = if state.replaying_root() {
            None
        } else if !state.action(state.position).folds() {
            Some(state.current)
        } else {
            single_parent(&self.db, state.current)?
        };
        let mut data = [b"tree ".as_slice(), &direct(tree)?].concat();
        let merge_heads = if state.kind == HistoryKind::Merge && !merge_heads.is_empty() {
            state.todo.as_slice()
        } else {
            merge_heads
        };
        let mut first = parent;
        if state.kind == HistoryKind::Merge && merge_heads.len() > 1 && !state.no_fast_forward {
            for &head in merge_heads {
                if self.is_ancestor(state.current, head)? {
                    first = None;
                    break;
                }
            }
        }
        for id in first.into_iter().chain(merge_heads.iter().copied()) {
            self.local.sync_object(id)?;
            data.extend_from_slice(b"parent ");
            data.extend_from_slice(&direct(id)?);
        }
        data.extend_from_slice(b"author ");
        data.extend_from_slice(&format_signature(&request.author));
        data.extend_from_slice(b"\ncommitter ");
        data.extend_from_slice(&format_signature(&request.committer));
        data.extend_from_slice(b"\n\n");
        data.extend_from_slice(&request.message);
        if let Some(signer) = &self.signer {
            signer.sign_commit(self.local.hash(), &mut data)?;
        }
        Ok((data, parent))
    }

    fn install_commit(
        &self,
        state: &State,
        tree: Oid,
        parent: Option<Oid>,
        data: &[u8],
    ) -> Result<CommitOutcome, Error> {
        let id = self
            .repo
            .write_loose_object_at(&self.local.common, ObjectKind::Commit, data)?;
        let reference = match state.head() {
            Head::Branch(name) => name,
            Head::Detached(_) => HEAD.to_vec(),
        };
        Ok(CommitOutcome {
            id,
            tree: tree.into(),
            reference,
            parent: parent.map(Into::into),
        })
    }

    fn publish_result(
        &self,
        state: &State,
        expected: &Head,
        next: &Head,
        result: Oid,
    ) -> Result<(), Error> {
        if state.kind != HistoryKind::Merge {
            return self.move_head(expected, state.current, next, result, None);
        }
        let message = super::refs::normalize_reflog_message(&state.label);
        self.move_head_logged(expected, state.current, next, result, None, &message)
    }

    fn move_head(
        &self,
        expected: &Head,
        old: Oid,
        next: &Head,
        new: Oid,
        branch_base: Option<Oid>,
    ) -> Result<(), Error> {
        self.move_head_logged(
            expected,
            old,
            next,
            new,
            branch_base,
            b"rgit history integration",
        )
    }

    fn move_head_logged(
        &self,
        expected: &Head,
        old: Oid,
        next: &Head,
        new: Oid,
        branch_base: Option<Oid>,
        message: &[u8],
    ) -> Result<(), Error> {
        use crate::reftable::{Change, LogChange, LogUpdate, RefValue};

        self.local.sync_object(new)?;
        let git = &self.local.git;
        let common = &self.local.common;
        let mut head_lock = self.local.store.lock_ref(git, HEAD)?;
        self.local.check_head(expected, Some(old))?;
        let branch = match (expected, next) {
            (Head::Branch(name), _) | (_, Head::Branch(name)) => Some(name),
            _ => None,
        };
        let branch_old = branch_base.unwrap_or(old);
        let create_logs = self.create_reflogs()?;

        if let Some(stack) = self.local.store.transport_reftable().map_err(boxed)? {
            let value = |head: &Head| match head {
                Head::Branch(name) => RefValue::Symbolic(name.clone()),
                Head::Detached(id) => RefValue::Direct(id.as_bytes().to_vec()),
            };
            let mut changes = vec![Change {
                name: HEAD.to_vec(),
                expected: Some(value(expected)),
                value: value(next),
            }];
            let snapshot = (!create_logs)
                .then(|| stack.snapshot().map_err(boxed))
                .transpose()?
                .flatten();
            let should_log = |name: &[u8]| -> Result<bool, Error> {
                if create_logs {
                    return Ok(true);
                }
                let Some(table) = &snapshot else {
                    return Ok(false);
                };
                let start = table
                    .logs
                    .partition_point(|entry| entry.key.as_slice() < name);
                for entry in &table.logs[start..] {
                    let (candidate, _) =
                        crate::reftable::split_log_key(&entry.key).map_err(boxed)?;
                    if candidate != name {
                        break;
                    }
                    if matches!(entry.record, crate::reftable::Record::Log(Some(_))) {
                        return Ok(true);
                    }
                }
                Ok(false)
            };
            let log_head = should_log(HEAD)?;
            let mut logs = Vec::new();
            let mut signature = None;
            let mut push_log = |name: Vec<u8>, previous: Oid| -> Result<(), Error> {
                let sig = match &signature {
                    Some(sig) => sig,
                    None => signature.insert(self.reflog_signature()?),
                };
                logs.push(LogChange {
                    name,
                    value: Some(LogUpdate {
                        old: previous.as_bytes().to_vec(),
                        new: new.as_bytes().to_vec(),
                        name: sig.name.clone(),
                        email: sig.email.clone(),
                        seconds: u64::try_from(sig.seconds).unwrap_or_default(),
                        offset_hhmm: ((sig.offset_minutes / 60) * 100 + sig.offset_minutes % 60)
                            as i16,
                        message: message.to_vec(),
                    }),
                });
                Ok(())
            };
            if log_head {
                push_log(HEAD.to_vec(), old)?;
            }
            let mut checks = Vec::new();
            if let Some(name) = branch {
                let attached = matches!(next, Head::Branch(_));
                let already_published =
                    attached && branch_base.is_some() && self.local.direct_ref(name)? == Some(new);
                if already_published {
                    // A linked-worktree reftable finish() can crash after
                    // publishing the common branch and before reattaching local
                    // HEAD. Verify the branch under the shared lock without
                    // writing a duplicate reflog entry.
                    checks.push((
                        name.clone(),
                        Some(RefValue::Direct(new.as_bytes().to_vec())),
                    ));
                } else {
                    changes.push(Change {
                        name: name.clone(),
                        expected: Some(RefValue::Direct(branch_old.as_bytes().to_vec())),
                        value: RefValue::Direct(
                            if attached { new } else { branch_old }.as_bytes().to_vec(),
                        ),
                    });
                    if attached && should_log(name)? {
                        push_log(name.clone(), branch_old)?;
                    }
                }
            }
            head_lock.confirm_ownership()?;
            if checks.is_empty() {
                stack.update(&changes, &logs).map_err(boxed)?;
            } else {
                stack
                    .update_scripting(&changes, &logs, &checks, false, || Ok(()))
                    .map_err(boxed)?;
            }
            return Ok(());
        }

        let packed = self.local.store.lock_ref(common, b"packed-refs")?;
        let log_head = create_logs || git.lstat(&join(b"logs", HEAD))?.is_some();
        let log_branch = match branch {
            Some(name) => create_logs || common.lstat(&join(b"logs", name))?.is_some(),
            None => false,
        };
        let signature = (log_head || log_branch)
            .then(|| self.reflog_signature())
            .transpose()?;
        if log_head {
            create_ref_dirs(git, b"logs/HEAD")?;
        }
        let mut branch_lock = if let Some(name) = branch {
            create_ref_dirs(common, name)?;
            if log_branch {
                create_ref_dirs(common, &join(b"logs", name))?;
            }
            let actual = self.local.direct_ref(name)?;
            let expectation = if branch_base.is_some() && actual == Some(new) {
                new
            } else {
                branch_old
            };
            Some(self.local.lock_branch(name, Some(expectation))?)
        } else {
            None
        };
        self.local.check_head(expected, Some(old))?;
        if let Some(name) = branch
            && matches!(next, Head::Branch(_))
            && self.local.direct_ref(name)? != Some(new)
            && let Some(mut lock) = branch_lock.take()
        {
            lock.write_all(&direct(new)?)?;
            lock.sync_content()?;
            head_lock.confirm_ownership()?;
            packed.confirm_ownership()?;
            lock.confirm_ownership()?;
            let mut logged = false;
            if log_branch && let Some(signature) = &signature {
                self.local
                    .append_log(common, name, Some(branch_old), new, signature, message)?;
                logged = true;
            }
            if expected == next
                && log_head
                && let Some(signature) = &signature
            {
                self.local
                    .append_log(git, HEAD, Some(old), new, signature, message)?;
                logged = true;
            }
            if logged {
                publish_logged(lock)?;
            } else {
                lock.publish_synced()?;
            }
        }
        if expected != next {
            head_lock.write_all(&next.encode()?)?;
            head_lock.sync_content()?;
            head_lock.confirm_ownership()?;
            if log_head && let Some(signature) = &signature {
                self.local
                    .append_log(git, HEAD, Some(old), new, signature, message)?;
                publish_logged(head_lock)?;
            } else {
                head_lock.publish_synced()?;
            }
        }
        Ok(())
    }

    fn stop_markers(&self, state: &State, message: &[u8]) -> Result<(), Error> {
        let git = &self.local.git;
        let commit = state.todo[state.position];
        // Stage every file before renaming the first, so that one drive flush
        // covers them all. They still appear in this order.
        let mut staged = vec![stage_file(git, MESSAGE, message)?];
        if state.kind == HistoryKind::Merge {
            // Like C Git, only an explicit --no-ff is recorded.
            let no_ff = state.no_fast_forward && !state.ours_strategy;
            staged.push(stage_file(git, MODE, if no_ff { b"no-ff" } else { b"" })?);
        }
        if state.kind == HistoryKind::Rebase {
            for file in staged.drain(..) {
                file.publish_synced()?;
            }
            let dir = git.sub(REBASE)?;
            write_file(&dir, b"msgnum", format!("{}\n", state.position).as_bytes())?;
            write_file(&dir, b"stopped-sha", &direct(commit)?)?;
            write_file(&dir, b"message", message)?;
            self.rebase_todo(state, &dir)?;
        }
        if !state.unmarked_pick() {
            // The loose copy belongs to the recovery journal. Reftable readers
            // resolve replay pseudorefs through the per-worktree stack.
            staged.push(stage_file(
                git,
                state.kind.marker(),
                &state.marker_contents()?,
            )?);
        }
        for file in staged {
            file.publish_synced()?;
        }
        if state.unmarked_pick() {
            return Ok(());
        }
        failpoint("integration.marker-written")?;
        replay_marker(&self.local, state, true)
    }

    fn rebase_todo(&self, state: &State, dir: &Anchor) -> Result<(), Error> {
        if state.interactive.is_some() {
            let first = usize::from(!state.root_replay);
            let current = state.position
                + usize::from(matches!(
                    state.phase,
                    Phase::Applying(_) | Phase::Stopped(_)
                ));
            let split = current.max(first);
            let done = self.render_todo(state, first..split)?;
            let todo = self.render_todo(state, split..state.todo.len())?;
            write_file(dir, b"git-rebase-todo", &todo)?;
            write_file(dir, b"done", &done)?;
            return Ok(());
        }
        let mut todo = Vec::new();
        let mut done = Vec::new();
        for (position, &commit) in state
            .todo
            .iter()
            .enumerate()
            .skip(usize::from(!state.root_replay))
        {
            let output = if position <= state.position {
                &mut done
            } else {
                &mut todo
            };
            output.extend_from_slice(state.action(position).command());
            output.push(b' ');
            output.extend_from_slice(&commit.to_hex()?);
            output.push(b' ');
            output.extend_from_slice(&subject(&read_commit(&self.db, commit)?.data));
            output.push(b'\n');
        }
        write_file(dir, b"git-rebase-todo", &todo)?;
        write_file(dir, b"done", &done)
    }

    fn start_rebase_markers(&self, state: &State) -> Result<(), Error> {
        let Some(onto) = state.onto else {
            return Ok(());
        };
        let git = &self.local.git;
        if !git.mkdir(REBASE)? {
            return Err(WorkflowError::Conflict(REBASE.to_vec()).into());
        }
        git.sync_component(crate::fsx::FsyncComponent::Reference)?;
        let dir = git.sub(REBASE)?;
        self.write_rebase_start_files(state, &dir, onto)
    }

    fn ensure_rebase_markers(&self, state: &State) -> Result<(), Error> {
        let Some(onto) = state.onto else {
            return Ok(());
        };
        let git = &self.local.git;
        if git.lstat(REBASE)?.is_none() {
            self.write_original(state.original)?;
            return self.start_rebase_markers(state);
        }
        let dir = git.sub(REBASE)?;
        if dir.lstat(b"done")?.is_some() {
            return Ok(());
        }
        if let Some(existing) = read(&dir, b"orig-head", LIMIT)?
            && existing != direct(state.original)?
        {
            return Err(WorkflowError::Conflict(b"rebase-merge/orig-head".to_vec()).into());
        }
        self.write_original(state.original)?;
        self.write_rebase_start_files(state, &dir, onto)
    }

    fn write_rebase_start_files(
        &self,
        state: &State,
        dir: &Anchor,
        onto: Oid,
    ) -> Result<(), Error> {
        let name = match &state.original_head {
            Head::Branch(name) => name.as_slice(),
            Head::Detached(_) => b"detached HEAD",
        };
        write_file(dir, b"head-name", &[name, b"\n"].concat())?;
        write_file(dir, b"orig-head", &direct(state.original)?)?;
        failpoint("integration.rebase-orig-head")?;
        write_file(dir, b"onto", &direct(onto)?)?;
        write_file(dir, b"msgnum", b"0\n")?;
        write_file(
            dir,
            b"end",
            format!("{}\n", state.todo.len() - usize::from(!state.root_replay)).as_bytes(),
        )?;
        write_file(dir, b"interactive", b"")?;
        self.rebase_todo(state, dir)
    }

    fn write_original(&self, original: Oid) -> Result<(), Error> {
        self.stage_original(original)?.publish_synced()
    }

    /// Publish `ORIG_HEAD` for reftable readers and stage its loose copy.
    fn stage_original(&self, original: Oid) -> Result<LockFile<'_>, Error> {
        if let Some(stack) = self.local.store.transport_reftable().map_err(boxed)? {
            use crate::reftable::{Change, RefValue};
            let expected = stack.reference(ORIG).map_err(boxed)?;
            stack
                .update(
                    &[Change {
                        name: ORIG.to_vec(),
                        expected,
                        value: RefValue::Direct(original.as_bytes().to_vec()),
                    }],
                    &[],
                )
                .map_err(boxed)?;
        }
        stage_file(&self.local.git, ORIG, &direct(original)?)
    }

    fn write_state(&self, state: &State) -> Result<(), Error> {
        write_file(&self.local.git, JOURNAL, &state.encode()?)
    }

    fn advance(&self, state: &mut State, result: Option<Oid>) -> Result<(), Error> {
        let pause = (state.action(state.position) == ReplayAction::Edit && result.is_some())
            .then_some(Pause::Edit);
        self.advance_paused(state, result, pause)
    }

    fn advance_paused(
        &self,
        state: &mut State,
        result: Option<Oid>,
        pause: Option<Pause>,
    ) -> Result<(), Error> {
        self.clear_stop(state)?;
        let rewritten = result.filter(|&id| {
            (state.position != 0 || state.root_replay)
                && (id != state.current || state.replaying_root())
                && state.control().is_none()
        });
        if let Some(rewrites) = &mut state.rewrites {
            rewrites.push(rewritten);
        }
        if let Some(result) = result {
            state.current = result;
        }
        let next = if state.kind == HistoryKind::Merge {
            state.todo.len()
        } else {
            state.position + 1
        };
        if !state.updates.is_empty()
            && (state.position != 0 || state.root_replay)
            && !state.action(next).folds()
        {
            let mut first = state.position;
            while first != 0 && state.action(first).folds() {
                first -= 1;
            }
            for id in &state.todo[first..next] {
                if let Some(group) = state.updates.get_mut(id) {
                    group.new = Some(state.current);
                }
            }
        }
        state.position = next;
        state.phase = pause.map_or(Phase::Ready, Phase::Paused);
        // A finished merge removes the journal next. Until then its last
        // `Publishing` record already describes the published HEAD, and
        // `--continue` completes from it.
        if state.kind == HistoryKind::Merge && result.is_some() && state.phase == Phase::Ready {
            return Ok(());
        }
        self.write_state(state)?;
        if state.interactive.is_some() {
            if matches!(pause, Some(Pause::Break | Pause::Edit)) {
                self.sync_interactive_todo(state)?;
            }
            failpoint("integration.interactive-advanced")?;
        }
        if state.rewrites.is_some() && rewritten.is_some() {
            failpoint("integration.rewrite-recorded")?;
        }
        Ok(())
    }

    fn sync_interactive_todo(&self, state: &State) -> Result<(), Error> {
        // The journal holds the authoritative cursor. Render the commit
        // subjects only when returning control to the operator.
        let dir = self.local.git.sub(REBASE)?;
        self.rebase_todo(state, &dir)
    }

    fn clear_stop(&self, state: &State) -> Result<(), Error> {
        let marker = state.kind.marker();
        if state.kind == HistoryKind::Revert
            && state.no_commit
            && self.local.store.format().reftable
        {
            if let Some(&target) = state.todo.get(state.position)
                && check_revert_copy(&self.local.git, target)?
            {
                remove_expected(&self.local.git, marker, direct(target)?)?;
            }
            replay_marker(&self.local, state, false)?;
        } else {
            replay_marker(&self.local, state, false)?;
            remove_file(&self.local.git, marker)?;
        }
        for name in [MESSAGE, MODE] {
            remove_file(&self.local.git, name)?;
        }
        Ok(())
    }

    fn plan_update_refs(&self, state: &mut State) -> Result<(), Error> {
        let checked_out = self.checked_out_refs()?;
        let replayed: BTreeSet<_> = state
            .todo
            .iter()
            .skip(usize::from(!state.root_replay))
            .copied()
            .collect();
        for reference in self
            .repo
            .inner
            .query_refs(|name| name.starts_with(b"refs/heads/"), true)?
        {
            if !checked_out.contains(&reference.name)
                && state.original_head != Head::Branch(reference.name.clone())
                && replayed.contains(&reference.oid)
            {
                self.preflight_update_ref(&reference.name, reference.oid)?;
                state
                    .updates
                    .entry(reference.oid)
                    .or_default()
                    .names
                    .push(reference.name);
            }
        }
        state.encode()?;
        Ok(())
    }

    fn preflight_update_ref(&self, name: &[u8], old: Oid) -> Result<(), Error> {
        self.local.check_branch(name, Some(old))?;
        if !self.local.store.format().reftable {
            preflight_path(&self.local.common, name)?;
            preflight_path(&self.local.common, &join(b"logs", name))?;
        }
        Ok(())
    }

    fn checked_out_refs(&self) -> Result<BTreeSet<Vec<u8>>, Error> {
        Ok(self
            .local
            .worktrees()?
            .into_iter()
            .filter_map(|entry| entry.branch)
            .collect())
    }

    fn update_rebased_refs(&self, state: &State) -> Result<(), Error> {
        let checked_out = self.checked_out_refs()?;
        let mut edits = Vec::new();
        for (name, old, new) in state.ref_updates() {
            let new = new.ok_or(WorkflowError::Malformed("unresolved rebase ref update"))?;
            if new == old || checked_out.contains(name) {
                continue;
            }
            let observed = self.local.direct_ref(name)?;
            let (action, expected) = if observed == Some(new) {
                (RefAction::Verify, new)
            } else {
                (RefAction::Set(new.into()), old)
            };
            edits.push(RefEdit {
                name: name.clone(),
                action,
                expected: RefExpectation::MustEqual(expected.into()),
            });
        }
        let log = RefLog {
            committer: self.reflog_signature()?,
            message: b"rewritten during rebase".to_vec(),
        };
        self.repo.edit_refs(&edits, &log, || {
            failpoint("integration.rebase-before-update-refs")?;
            Ok(true)
        })?;
        failpoint("integration.rebase-after-update-refs")?;
        Ok(())
    }

    fn finish(&self, state: &State) -> Result<(), Error> {
        if state.kind == HistoryKind::Rebase
            && let Head::Branch(name) = &state.original_head
        {
            self.local.require_unused(name, true)?;
        }
        if state.ref_updates().next().is_some() {
            let head = self.local.head()?;
            let current = self.local.head_oid(&head)?;
            if head != state.original_head || current != Some(state.current) {
                self.local.check_head(&state.head(), Some(state.current))?;
                if let Head::Branch(name) = &state.original_head {
                    let branch = self.local.direct_ref(name)?;
                    // Files refs may already have published the tip while
                    // the detached HEAD was still being reattached.
                    if branch != Some(state.original) && branch != Some(state.current) {
                        return Err(WorkflowError::Conflict(name.clone()).into());
                    }
                }
            }
            self.update_rebased_refs(state)?;
        }
        if state.kind == HistoryKind::Rebase && matches!(state.original_head, Head::Branch(_)) {
            let head = self.local.head()?;
            if head != state.original_head || self.local.head_oid(&head)? != Some(state.current) {
                self.move_head(
                    &state.head(),
                    state.current,
                    &state.original_head,
                    state.current,
                    Some(state.original),
                )?;
            }
        }
        self.clear_state(state)
    }

    fn notify_completion(&self, state: &State) -> Result<(), Error> {
        let Some(options) = &self.hooks else {
            return Ok(());
        };
        match state.kind {
            HistoryKind::Merge if state.manual_merge_commit => post_commit(Some(options)),
            HistoryKind::Merge => {
                let squash: &[u8] = if state.squash { b"1" } else { b"0" };
                let _ = hooks::gate(options.runner, Hook::PostMerge, HookCall::new(&[squash]));
            }
            HistoryKind::Rebase if options.runner.enabled(Hook::PostRewrite) => {
                let input = state.rewrite_input()?;
                if !input.is_empty() {
                    let mut call = HookCall::new(&[b"rebase"]);
                    call.input = &input;
                    let _ = hooks::gate(options.runner, Hook::PostRewrite, call);
                }
            }
            HistoryKind::Rebase | HistoryKind::CherryPick | HistoryKind::Revert => {}
        }
        Ok(())
    }

    fn clear_state(&self, state: &State) -> Result<(), Error> {
        self.clear_stop(state)?;
        self.forget_sequence(state)
    }

    // Unlike abort, quit leaves the current patch and conflict message.
    fn forget_sequence(&self, state: &State) -> Result<(), Error> {
        let git = &self.local.git;
        if state.squash {
            remove_file(git, SQUASH_MSG)?;
        }
        if state.kind == HistoryKind::Rebase && git.lstat(REBASE)?.is_some() {
            let dir = git.sub(REBASE)?;
            for &name in REBASE_FILES {
                remove_file(&dir, name)?;
            }
            git.rmdir(REBASE)?;
            git.sync_component(crate::fsx::FsyncComponent::Reference)?;
        }
        remove_file(git, JOURNAL)
    }

    fn restore(&self, state: &State, destination: Oid) -> Result<(), Error> {
        let target = self.local.tree(Some(destination))?;
        self.restore_tree(state, target)
    }

    fn restore_tree(&self, state: &State, mut target: Tree) -> Result<(), Error> {
        let wt = self.local.workdir()?;
        let git = &self.local.git;
        let snapshot = IndexSnapshot::read(git)?;
        let mut source = self.base_tree(state)?;
        let planned = match state.phase {
            Phase::MovingPrefix(_) | Phase::Ready | Phase::Paused(_) => None,
            Phase::Applying(tree)
            | Phase::Stopped(tree)
            | Phase::Publishing { worktree: tree, .. } => Some(tree),
        };
        // Files the interrupted projection may already have replaced. Until
        // its index is published, the index alone cannot tell them from
        // unstaged edits.
        let mut projected = BTreeSet::new();
        if let Some(tree) = planned {
            let planned = self.local.flatten_tree(&self.db, tree)?;
            if matches!(state.phase, Phase::Applying(_)) {
                projected = changed_paths(&source, &planned);
            }
            source.extend(planned);
        }
        // Before and after index publication, entries outside the
        // fast-forward delta still hold the original staged state. Never
        // check out those paths on abort (they may also have unstaged edits).
        let restore = if state.fast_forward && !state.squash {
            let incoming = self.local.tree(Some(state.todo[0]))?;
            let delta = changed_paths(&target, &incoming);
            let mut staged = self.indexed(&snapshot)?;
            apply_delta(&mut staged, &target, &delta);
            target = staged;
            Some(delta)
        } else {
            None
        };
        let mut conflicts = BTreeSet::new();
        // Like `git reset --merge`, aborting a merge, pick or revert keeps
        // unstaged edits to paths whose index entry already matches the
        // restored tree. A rebase abort restores every path.
        // During an interrupted fast-forward checkout the index can still
        // match HEAD even though some incoming files were already written.
        let keep_unstaged = state.kind != HistoryKind::Rebase
            && !(restore.is_some() && matches!(state.phase, Phase::Applying(_)));
        let mut unchanged = BTreeSet::new();
        let mut touched = Tree::new();
        for entry in self.decode(&snapshot)?.entries {
            let leaf = Leaf {
                mode: entry.mode,
                oid: entry.id.oid(),
            };
            if entry.stage != 0 {
                conflicts.insert(entry.path.clone());
            } else if keep_unstaged && !projected.contains(entry.path.as_slice()) {
                if target.get(entry.path.as_slice()) == Some(&leaf) {
                    unchanged.insert(entry.path.to_vec());
                } else {
                    touched.insert(entry.path.to_vec(), leaf);
                }
            }
            // Such a file holds either version. Expect the projected one.
            // The restored one is accepted anyway, and all else refused.
            if projected.contains(entry.path.as_slice())
                && source.contains_key(entry.path.as_slice())
            {
                continue;
            }
            source.insert(
                entry.path.to_vec(),
                Leaf {
                    mode: entry.mode,
                    oid: entry.id.oid(),
                },
            );
        }
        let paths: BTreeSet<_> = source.keys().chain(target.keys()).cloned().collect();
        let visibility = SparsePaths::classify(self.sparse.as_ref(), wt, &paths)?;
        let paths = restore
            .as_ref()
            .unwrap_or(&paths)
            .difference(&visibility.outside)
            .chain(conflicts.intersection(&visibility.outside))
            .filter(|path| conflicts.contains(*path) || !unchanged.contains(*path))
            .cloned()
            .collect();
        // As with `git reset --merge`, an unstaged edit to a path the
        // operation changed refuses the abort before anything is written.
        touched.retain(|path, _| !conflicts.contains(path) && !visibility.outside.contains(path));
        if !touched.is_empty() {
            Checkout::new(
                &self.local,
                None,
                &touched,
                &touched,
                &BTreeSet::new(),
                false,
                &self.db,
            )?
            .require_clean_tree(&self.local, wt, &touched, &self.db)?;
        }
        let checkout = Checkout::new(
            &self.local,
            Some(wt),
            &source,
            &target,
            &paths,
            false,
            &self.db,
        )?;
        let bytes = if let Some(sparse_ref) = self.sparse.as_ref().filter(|s| s.is_sparse_index()) {
            let stored: Vec<_> = target
                .iter()
                .map(|(path, &leaf)| {
                    let mut row = entry(path, leaf);
                    row.skip_worktree = visibility.skipped.contains(path);
                    crate::inspection::StoredEntry::from(row)
                })
                .collect();
            sparse_ref.encode_stored_index(&self.local, snapshot.bytes(), stored, &[])?
        } else {
            let rows: Vec<_> = target
                .iter()
                .map(|(path, &leaf)| {
                    let mut row = entry(path, leaf);
                    row.skip_worktree = visibility.skipped.contains(path);
                    row
                })
                .collect();
            encode_index(
                self.local.hash(),
                self.local.index_version(snapshot.bytes())?,
                &rows,
            )?
        };
        let head = self.local.head()?;
        let old = self.local.head_oid(&head)?;
        let head_lock = self.local.store.lock_ref(git, HEAD)?;
        let mut lock = LockFile::acquire_at(git, b"index", crate::fsx::FsyncComponent::Index)?;
        snapshot.confirm(git)?;
        self.local.check_head(&head, old)?;
        lock.write_all(&bytes)?;
        lock.sync_content()?;
        head_lock.confirm_ownership()?;
        lock.confirm_ownership()?;
        checkout.apply(wt, None)?;
        lock.publish_synced()
    }

    fn abort(&self, state: &State) -> Result<(), Error> {
        if state.position == state.todo.len() {
            for (name, old, new) in state.ref_updates() {
                if let Some(new) = new.filter(|&new| new != old)
                    && self.local.direct_ref(name)? == Some(new)
                {
                    return Err(Error::UnsupportedCapability(
                        "rebase ref publication has started; use --continue",
                    ));
                }
            }
        }
        let head = self.local.head()?;
        let id = self
            .local
            .head_oid(&head)?
            .ok_or(Error::UnsupportedHistory("unborn HEAD during abort"))?;
        let expected = state.head();
        let publishing = match state.phase {
            Phase::MovingPrefix(result) => head == Head::Detached(result) && id == result,
            Phase::Publishing { result, .. } => {
                head == self.result_head(state, result) && id == result
            }
            Phase::Ready | Phase::Applying(_) | Phase::Stopped(_) | Phase::Paused(_) => false,
        };
        let restored = head == state.original_head && id == state.original;
        if !(restored || publishing || (head == expected && id == state.current)) {
            return Err(WorkflowError::Conflict(HEAD.to_vec()).into());
        }
        if !restored && self.will_log_ref(&head, &state.original_head)? {
            self.reflog_signature()?;
        }
        self.restore(state, state.original)?;
        self.repo.rerere_clear()?;
        if !restored {
            let base = if state.kind == HistoryKind::Rebase
                && matches!(state.original_head, Head::Branch(_))
            {
                Some(state.original)
            } else {
                None
            };
            self.move_head(&head, id, &state.original_head, state.original, base)?;
        }
        self.clear_state(state)
    }
}

// Strip only the generated list when consuming a stopped merge's message.
// Keep any user edits following the list and explicit -m messages intact.
fn resolution_message(state: &State, mut message: Vec<u8>) -> Vec<u8> {
    if let Some(list) = message
        .strip_prefix(state.message.as_slice())
        .and_then(|suffix| suffix.strip_prefix(b"\n# Conflicts:\n"))
        && list
            .split_inclusive(|b| *b == b'\n')
            .all(|line| line.starts_with(b"#\t"))
    {
        message.truncate(state.message.len());
    }
    message
}

fn append_conflicts<'a>(message: &mut Vec<u8>, paths: impl IntoIterator<Item = &'a Vec<u8>>) {
    message.extend_from_slice(b"\n# Conflicts:\n");
    for path in paths {
        message.extend_from_slice(b"#\t");
        message.extend_from_slice(path);
        message.push(b'\n');
    }
}

#[derive(Debug)]
struct UntrackedMerge {
    fast_forward: bool,
    path: Vec<u8>,
    source: Error,
}

impl std::fmt::Display for UntrackedMerge {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.source.fmt(f)
    }
}

impl std::error::Error for UntrackedMerge {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(&self.source)
    }
}

impl Error {
    /// The untracked checkout obstruction and whether this was a fast-forward.
    pub fn untracked_merge_path(&self) -> Option<(&[u8], bool)> {
        let Self::Other(cause) = self else {
            return None;
        };
        let obstruction = cause.downcast_ref::<UntrackedMerge>()?;
        Some((&obstruction.path, obstruction.fast_forward))
    }
}

/// Free large collections of paths without making the caller wait.
fn discard<T: Send + 'static>(value: T) {
    if !super::object::failpoint_active() {
        // Without another thread, the value is dropped here.
        let _ = std::thread::Builder::new().spawn(move || drop(value));
    }
}

struct PreparedCommit {
    message: Vec<u8>,
    identity: Option<CommitIdentity>,
    allow_empty: bool,
}

impl PreparedCommit {
    fn from_commit(request: CommitRequest) -> Self {
        Self {
            message: request.message,
            identity: Some(CommitIdentity {
                author: request.author,
                committer: request.committer,
            }),
            allow_empty: request.allow_empty,
        }
    }

    fn to_commit_request(&self) -> Result<CommitRequest, Error> {
        let identity = self.identity.as_ref().ok_or(MissingCommitIdentity)?;
        Ok(CommitRequest {
            message: self.message.clone(),
            author: identity.author.clone(),
            committer: identity.committer.clone(),
            allow_empty: self.allow_empty,
        })
    }
}

struct Prepared {
    planned_trees: Option<super::commit::TreePlan>,
    checkout: Checkout,
    snapshot: IndexSnapshot,
    bytes: Vec<u8>,
    plan: IntegrationPlan,
    target: Oid,
    request: Option<PreparedCommit>,
    merge_heads: Vec<Oid>,
}

struct IntegrationPlan {
    worktree: Tree,
    stages: BTreeMap<Vec<u8>, Stages>,
    blobs: Images,
}

impl IntegrationPlan {
    fn clean(worktree: Tree) -> Self {
        Self {
            worktree,
            stages: BTreeMap::new(),
            blobs: Images::default(),
        }
    }

    fn build(
        history: &History<'_>,
        base: &Tree,
        ours: &Tree,
        theirs: &Tree,
        (base_label, label): (&[u8], &[u8]),
        pending: Option<&dyn BlobSource>,
        strategy: StrategyOptions,
    ) -> Result<Self, Error> {
        let mut reader = crate::store::odb::ReadSession::new(&history.db);
        let style = history.repo.conflict_style()?;
        let renames = directory::renames(
            history.repo,
            base,
            ours,
            theirs,
            history.rename_threshold,
            |entry| match pending
                .map(|blobs| blobs.load(entry.id.oid()))
                .transpose()?
                .flatten()
            {
                Some(bytes) => Ok(bytes),
                None => blob(&mut reader, entry.id.oid()),
            },
        )?;
        // Borrow all three trees on the common path without file renames.
        let labels = [b"HEAD".as_slice(), label];
        let mut attributes = crate::store::attributes::AttributeCache::default();
        let normalizer = if strategy.renormalize {
            let wanted = base
                .keys()
                .chain(ours.keys())
                .chain(theirs.keys())
                .cloned()
                .collect();
            Some(super::switch::Projection::read(
                &history.local,
                history.local.workdir()?,
                ours,
                ours,
                &wanted,
                (&history.db, pending),
                true,
            )?)
        } else {
            None
        };
        let mut aligned_blobs = Blobs::new();
        let mut trees = (!renames.left.is_empty() || !renames.right.is_empty())
            .then(|| [base.clone(), ours.clone(), theirs.clone()]);
        let mut aligned = match &mut trees {
            Some(trees) => super::merge_tree::align(
                trees.each_mut(),
                &renames,
                labels,
                0,
                |attr_path, label_paths, fallback, stages| match super::merge_tree::resolve_path(
                    history.repo,
                    attr_path,
                    stages,
                )? {
                    EntryPlan::Resolved(Some(leaf)) => Ok(((leaf, leaf), false)),
                    EntryPlan::Resolved(None) => Ok((fallback, false)),
                    EntryPlan::Unmerged(_) => Ok((fallback, true)),
                    EntryPlan::MergeBlob { mode, .. } => {
                        let (attrs, _) =
                            attributes.query(&history.repo.inner, attr_path, false, |name| {
                                Ok(ours
                                    .get(name)
                                    .filter(|leaf| matches!(leaf.mode, 0o100644 | 0o100755))
                                    .map(|leaf| {
                                        if let Some(bytes) = aligned_blobs.get(&leaf.oid) {
                                            Ok(bytes.clone())
                                        } else if let Some(bytes) = pending
                                            .map(|blobs| blobs.load(leaf.oid))
                                            .transpose()?
                                            .flatten()
                                        {
                                            Ok(bytes)
                                        } else {
                                            blob(&mut reader, leaf.oid)
                                        }
                                    })
                                    .transpose()?)
                            })?;
                        let driver = history.repo.merge_driver(&attrs)?;
                        let [old, ours_bytes, theirs_bytes] =
                            [stages.base, stages.ours, stages.theirs].map(|leaf| {
                                leaf.map(|leaf| {
                                    if let Some(bytes) = aligned_blobs.get(&leaf.oid) {
                                        Ok(bytes.clone())
                                    } else if let Some(bytes) = pending
                                        .map(|blobs| blobs.load(leaf.oid))
                                        .transpose()?
                                        .flatten()
                                    {
                                        Ok(bytes)
                                    } else {
                                        blob(&mut reader, leaf.oid)
                                    }
                                })
                                .transpose()
                            });
                        let (mut old, mut ours_bytes, mut theirs_bytes) = (
                            old?.unwrap_or_default(),
                            ours_bytes?.unwrap_or_default(),
                            theirs_bytes?.unwrap_or_default(),
                        );
                        if let Some(projection) = &normalizer {
                            let rule = projection.for_path(attr_path)?;
                            if rule.filter.as_ref().is_some_and(|filter| {
                                *filter != crate::store::attributes::Attribute::Unspecified
                            }) {
                                return Err(Error::UnsupportedCapability(
                                    "renormalize through a filter driver",
                                ));
                            }
                            for bytes in [&mut old, &mut ours_bytes, &mut theirs_bytes] {
                                let checked_out = rule.builtin.checkout(std::mem::take(bytes))?;
                                let decoded = rule.builtin.encoding.decode(checked_out)?;
                                *bytes = rule.builtin.clean(decoded, false, false)?.0;
                            }
                        }
                        let [ours_label, ancestor, theirs_label] =
                            super::merge_tree::collision_labels(label_paths, labels, base_label);
                        let merge_labels = merge::MergeLabels {
                            ours: &ours_label,
                            base: &ancestor,
                            theirs: &theirs_label,
                        };
                        let mut options = strategy.blob_options();
                        options.marker_width = 8;
                        let result = driver.apply(options, &ours_bytes, &theirs_bytes, |options| {
                            if strategy.patience {
                                patience::merge(
                                    [&old, &ours_bytes, &theirs_bytes],
                                    merge_labels,
                                    style,
                                    options,
                                )
                            } else {
                                lines::blob(
                                    &old,
                                    &ours_bytes,
                                    &theirs_bytes,
                                    merge_labels,
                                    style,
                                    options,
                                )
                            }
                        });
                        match result
                            .map_err(|_| WorkflowError::Limit("three-way line merge work"))?
                        {
                            BlobPlan::Clean(data) => {
                                let oid =
                                    hash_object(history.local.hash(), ObjectKind::Blob, &data)?
                                        .oid();
                                aligned_blobs.insert(oid, data);
                                let leaf = Leaf { oid, mode };
                                Ok(((leaf, leaf), false))
                            }
                            BlobPlan::Conflict(data) => {
                                let oid =
                                    hash_object(history.local.hash(), ObjectKind::Blob, &data)?
                                        .oid();
                                aligned_blobs.insert(oid, data);
                                let leaf = Leaf { oid, mode };
                                Ok(((leaf, leaf), true))
                            }
                            BlobPlan::BinaryConflict => Ok((fallback, true)),
                        }
                    }
                },
            )?,
            None => super::merge_tree::Alignment::default(),
        };
        // Alignment can add names to a side. Only this tree is known to be free
        // of file and directory conflicts.
        let head = ours;
        let [base, ours, theirs] = trees
            .as_ref()
            .map(<[_; 3]>::each_ref)
            .unwrap_or([base, ours, theirs]);
        // Where their side equals the base, our side is the result. Only the
        // other paths, and those the alignment singled out, need resolving.
        let mut paths = changed_paths(base, theirs);
        aligned.split_types(
            [base, ours, theirs],
            &paths,
            labels,
            Some(history.local.workdir()?),
        )?;
        paths.extend(
            aligned
                .tree
                .keys()
                .chain(&aligned.nested_conflicts)
                .chain(&aligned.force_conflict)
                .filter(|path| {
                    [base, ours, theirs]
                        .iter()
                        .any(|tree| tree.contains_key(*path))
                })
                .cloned(),
        );
        let mut worktree = ours.clone();
        for path in paths.iter().chain(aligned.conflicts.keys()) {
            worktree.remove(path);
        }
        worktree.extend(aligned.tree);
        let mut plan = Self {
            worktree,
            stages: aligned.conflicts,
            blobs: Images::default(),
        };
        for path in &paths {
            let stages = Stages {
                base: base.get(path).copied(),
                ours: ours.get(path).copied(),
                theirs: theirs.get(path).copied(),
            };
            if plan.stages.contains_key(path) {
                continue;
            }
            let result = match super::merge_tree::resolve_path(history.repo, path, stages)? {
                EntryPlan::Resolved(leaf) => {
                    if aligned.nested_conflicts.contains(path) {
                        plan.stages.insert(path.clone(), stages);
                    }
                    leaf
                }
                EntryPlan::Unmerged(_) => {
                    if let (Some(a), Some(b)) = (stages.ours, stages.theirs)
                        && a.mode == 0o120000
                        && b.mode == 0o120000
                    {
                        match strategy.favor {
                            merge::Favor::Ours => Some(a),
                            merge::Favor::Theirs => Some(b),
                            merge::Favor::None | merge::Favor::Union => {
                                plan.stages.insert(path.clone(), stages);
                                Some(a)
                            }
                        }
                    } else {
                        plan.stages.insert(path.clone(), stages);
                        stages.ours.or(stages.theirs)
                    }
                }
                EntryPlan::MergeBlob { mode, .. } => {
                    let (attrs, _) =
                        attributes.query(&history.repo.inner, path, false, |name| {
                            Ok(ours
                                .get(name)
                                .filter(|leaf| matches!(leaf.mode, 0o100644 | 0o100755))
                                .map(|leaf| {
                                    if let Some(bytes) = aligned_blobs.get(&leaf.oid) {
                                        Ok(bytes.clone())
                                    } else if let Some(bytes) = pending
                                        .map(|blobs| blobs.load(leaf.oid))
                                        .transpose()?
                                        .flatten()
                                    {
                                        Ok(bytes)
                                    } else {
                                        blob(&mut reader, leaf.oid)
                                    }
                                })
                                .transpose()?)
                        })?;
                    let driver = history.repo.merge_driver(&attrs)?;
                    let base_leaf = super::merge_tree::regular_base(stages);
                    let [base, ours, theirs] =
                        [base_leaf, stages.ours, stages.theirs].map(|leaf| {
                            leaf.map(|leaf| {
                                if let Some(bytes) = aligned_blobs.get(&leaf.oid) {
                                    Ok(bytes.clone())
                                } else if let Some(bytes) = pending
                                    .map(|blobs| blobs.load(leaf.oid))
                                    .transpose()?
                                    .flatten()
                                {
                                    Ok(bytes)
                                } else {
                                    blob(&mut reader, leaf.oid)
                                }
                            })
                            .transpose()
                        });
                    let (mut base, mut ours, mut theirs) = (
                        base?.unwrap_or_default(),
                        ours?.unwrap_or_default(),
                        theirs?.unwrap_or_default(),
                    );
                    if let Some(projection) = &normalizer {
                        let rule = projection.for_path(path)?;
                        if rule.filter.as_ref().is_some_and(|filter| {
                            *filter != crate::store::attributes::Attribute::Unspecified
                        }) {
                            return Err(Error::UnsupportedCapability(
                                "renormalize through a filter driver",
                            ));
                        }
                        for bytes in [&mut base, &mut ours, &mut theirs] {
                            let checked_out = rule.builtin.checkout(std::mem::take(bytes))?;
                            let decoded = rule.builtin.encoding.decode(checked_out)?;
                            *bytes = rule.builtin.clean(decoded, false, false)?.0;
                        }
                    }
                    let [ours_label, ancestor, theirs_label] =
                        aligned.marker_paths.labels(path, labels, base_label);
                    let labels = merge::MergeLabels {
                        ours: &ours_label,
                        base: &ancestor,
                        theirs: &theirs_label,
                    };
                    let driver = if base_leaf.is_none()
                        && [&ours, &theirs]
                            .iter()
                            .any(|data| data.iter().take(8000).copied().any(merge::binary_byte))
                    {
                        super::merge_tree::MergeDriver::Binary
                    } else {
                        driver
                    };
                    let result = driver.apply(strategy.blob_options(), &ours, &theirs, |options| {
                        if strategy.patience {
                            patience::merge([&base, &ours, &theirs], labels, style, options)
                        } else {
                            lines::blob(&base, &ours, &theirs, labels, style, options)
                        }
                    });
                    let mode_conflict = base_leaf.is_none()
                        && matches!((stages.ours, stages.theirs), (Some(a), Some(b)) if a.mode != b.mode);
                    let bytes = match result
                        .map_err(|_| WorkflowError::Limit("three-way line merge work"))?
                    {
                        BlobPlan::Clean(data) => {
                            if mode_conflict
                                || aligned.force_conflict.contains(path)
                                || aligned.nested_conflicts.contains(path)
                            {
                                plan.stages.insert(path.clone(), stages);
                            }
                            Some(data)
                        }
                        BlobPlan::Conflict(data) => {
                            plan.stages.insert(path.clone(), stages);
                            Some(data)
                        }
                        BlobPlan::BinaryConflict => {
                            plan.stages.insert(path.clone(), stages);
                            None
                        }
                    };
                    if let Some(data) = bytes {
                        let oid = hash_object(history.local.hash(), ObjectKind::Blob, &data)?.oid();
                        plan.blobs.save(&history.local.git, oid, &data)?;
                        Some(Leaf { oid, mode })
                    } else {
                        // A binary conflict keeps our bytes, but the mode merges independently.
                        stages.ours.map(|leaf| Leaf { mode, ..leaf })
                    }
                }
            };
            if let Some(leaf) = result {
                plan.worktree.insert(path.clone(), leaf);
            }
        }
        if !aligned_blobs.is_empty() {
            for leaf in plan
                .worktree
                .values()
                .copied()
                .chain(plan.stages.values().flat_map(|stages| {
                    [stages.base, stages.ours, stages.theirs]
                        .into_iter()
                        .flatten()
                }))
            {
                if let Some(data) = aligned_blobs.remove(&leaf.oid) {
                    plan.blobs.save(&history.local.git, leaf.oid, &data)?;
                }
            }
        }
        for movement in renames.moves {
            movement.relocate(&mut plan.worktree, &mut plan.stages);
        }
        // A directory and a file cannot occupy the same path. Keep the
        // descendants and put the obstructing file at a conflict sibling.
        let [_, added] = exclusive_names(head, &plan.worktree);
        let added = added.iter().map(|(path, _)| path.as_slice());
        if file_conflict(&plan.worktree, added).is_none() {
            return Ok(plan);
        }
        let collisions: Vec<_> =
            merge::file_directory_conflicts(plan.worktree.keys().map(Vec::as_slice))
                .into_iter()
                .map(<[u8]>::to_vec)
                .collect();
        let path_index: BTreeSet<&[u8]> = [base, ours, theirs]
            .into_iter()
            .flat_map(|tree| tree.keys().map(Vec::as_slice))
            .collect();
        let mut conflict_name_work = 0;
        for path in collisions {
            let leaf = plan
                .worktree
                .remove(&path)
                .ok_or(WorkflowError::Malformed("file/directory plan"))?;
            let stages = plan.stages.remove(&path).unwrap_or(Stages {
                base: base.get(&path).copied(),
                ours: ours.get(&path).copied(),
                theirs: theirs.get(&path).copied(),
            });
            let tag = if stages.ours.is_some() {
                b"HEAD".to_vec()
            } else {
                label
                    .iter()
                    .map(|&byte| if byte == b'/' { b'_' } else { byte })
                    .collect()
            };
            let stem = [path.as_slice(), b"~", &tag].concat();
            let mut sibling = stem.clone();
            let mut count = 0;
            let wt = history.local.workdir()?;
            while path_or_descendant_exists(&path_index, &sibling, &mut conflict_name_work)
                || plan.worktree.contains_key(&sibling)
                || wt.lstat(&sibling)?.is_some()
            {
                count += 1;
                if count > 1000 {
                    return Err(WorkflowError::Limit("file/directory conflict names").into());
                }
                sibling = [stem.as_slice(), format!("_{count}").as_bytes()].concat();
            }
            plan.worktree.insert(sibling.clone(), leaf);
            plan.stages.insert(sibling, stages);
        }
        Ok(plan)
    }

    fn stored_entries(
        &self,
        input: &crate::inspection::IndexState,
        skipped: &BTreeSet<Vec<u8>>,
    ) -> Vec<crate::inspection::StoredEntry> {
        let mut entries = Vec::with_capacity(self.worktree.len());
        let mut prior = input.entries.iter().peekable();
        for (path, leaf) in &self.worktree {
            if !self.stages.contains_key(path) {
                let mut row = entry(path, *leaf);
                row.skip_worktree = skipped.contains(path);
                while prior.next_if(|old| old.path < *path).is_some() {}
                if let Some(old) = prior.next_if(|old| old.path == *path)
                    && old.mode == leaf.mode
                    && old.id.oid() == row.oid
                    && old.skip_worktree == row.skip_worktree
                {
                    row.stat = old.kernel_entry().stat;
                }
                entries.push(crate::inspection::StoredEntry::from(row));
            }
        }
        entries
    }

    fn index(
        &self,
        hash: rgit_kernel::oid::HashKind,
        input: &crate::inspection::IndexState,
        skipped: &BTreeSet<Vec<u8>>,
        known_trees: &[crate::ObjectId],
    ) -> Result<Vec<u8>, Error> {
        let mut entries = Vec::with_capacity(self.worktree.len());
        // A split rename retains a stage-1 entry at the source even
        // though no working file remains there.
        for (path, stages) in &self.stages {
            for (stage, leaf) in [(1, stages.base), (2, stages.ours), (3, stages.theirs)] {
                if let Some(leaf) = leaf {
                    entries.push(rgit_kernel::index::Entry {
                        stage,
                        ..entry(path, leaf)
                    });
                }
            }
        }
        // Keep the already smudged stat fields only for identical rows.
        // Clearing every row forces the next checkout to read every file.
        let mut prior = input.entries.iter().peekable();
        for (path, leaf) in &self.worktree {
            if !self.stages.contains_key(path) {
                let mut row = entry(path, *leaf);
                row.skip_worktree = skipped.contains(path);
                while prior.next_if(|old| old.path < *path).is_some() {}
                if let Some(old) = prior.next_if(|old| old.path == *path)
                    && old.mode == leaf.mode
                    && old.id.oid() == row.oid
                    && old.skip_worktree == row.skip_worktree
                {
                    row.stat = old.kernel_entry().stat;
                }
                entries.push(row);
            }
        }
        if !self.stages.is_empty() {
            entries.sort_by(|a, b| a.path.cmp(b.path).then(a.stage.cmp(&b.stage)));
        }
        encode_index_with_trees(hash, input.version, &entries, known_trees)
    }
}

struct CombinedBlobs<'a> {
    primary: &'a Images,
    fallback: &'a Blobs,
}

impl BlobSource for CombinedBlobs<'_> {
    fn contains_key(&self, oid: &Oid) -> bool {
        self.primary.contains(*oid) || self.fallback.contains_key(oid)
    }

    fn load(&self, oid: Oid) -> Result<Option<Vec<u8>>, Error> {
        if let Some(bytes) = self.primary.load(oid)? {
            return Ok(Some(bytes));
        }
        Ok(self.fallback.get(&oid).cloned())
    }
}

/// Parent-first traversal of `upstream..tip` when multiple best common
/// ancestors exist between `tip` and `upstream`.
fn replay_graph_excluding(
    repo: &Repository,
    db: &ObjectDatabase,
    tip: Oid,
    upstream: Oid,
    shallow: &std::collections::HashSet<ObjectId>,
) -> Result<Vec<(Oid, Vec<Oid>)>, Error> {
    const MAX_COMMITS: usize = 10_000;
    let excluded = crate::rev_list::QueryWalk::new(repo, crate::GraphLimits::default())?
        .reachable([upstream.into()])?;
    let mut seen = BTreeSet::new();
    let mut pending = vec![(tip, None)];
    let mut result = Vec::new();
    while let Some((id, parents)) = pending.pop() {
        if let Some(parents) = parents {
            result.push((id, parents));
            continue;
        }
        if excluded.contains(&ObjectId::from(id)) || !seen.insert(id) {
            continue;
        }
        if seen.len() > MAX_COMMITS {
            return Err(WorkflowError::Limit("replay commits").into());
        }
        let object = read_commit(db, id)?;
        let parents = if shallow.contains(&ObjectId::from(id)) {
            Vec::new()
        } else {
            headers(&object.data, b"parent ")
                .map(|p| parse_oid(id.kind(), p))
                .collect::<Result<Vec<_>, _>>()?
        };
        pending.push((id, Some(parents.clone())));
        pending.extend(parents.into_iter().rev().map(|parent| (parent, None)));
    }
    Ok(result)
}

fn path_or_descendant_exists(paths: &BTreeSet<&[u8]>, candidate: &[u8], work: &mut usize) -> bool {
    *work = work.saturating_add(1);
    if paths.contains(candidate) {
        return true;
    }
    let mut prefix = candidate.to_vec();
    prefix.push(b'/');
    *work = work.saturating_add(1);
    paths
        .range::<[u8], _>((
            std::ops::Bound::Included(prefix.as_slice()),
            std::ops::Bound::Unbounded,
        ))
        .next()
        .is_some_and(|path| path.starts_with(&prefix))
}

fn autosquash_plan(
    db: &ObjectDatabase,
    commits: &[Oid],
) -> Result<Vec<(Oid, ReplayAction)>, Error> {
    let mut by_subject = BTreeMap::<Vec<u8>, usize>::new();
    let mut by_hash = BTreeMap::<Vec<u8>, usize>::new();
    let mut groups = Vec::<Vec<(Oid, ReplayAction)>>::new();
    for &id in commits {
        let title = crate::log_show::commit_subject(commit_message(&read_commit(db, id)?.data));
        let mut dest = title.as_slice();
        let mut action = ReplayAction::Pick;
        while let Some((prefix, name)) = dest
            .strip_prefix(b"fixup! ")
            .map(|name| (ReplayAction::Fixup, name))
            .or_else(|| {
                dest.strip_prefix(b"squash! ")
                    .map(|name| (ReplayAction::Squash, name))
            })
            .or_else(|| {
                dest.strip_prefix(b"amend! ")
                    .map(|name| (ReplayAction::FixupReplace, name))
            })
        {
            if action == ReplayAction::Pick {
                action = prefix;
            }
            dest = name.trim_ascii_start();
        }
        let mut target = None;
        if action != ReplayAction::Pick && !dest.is_empty() {
            target = by_subject
                .get(dest)
                .copied()
                .or_else(|| {
                    if dest.len() < 4 || !dest.iter().all(u8::is_ascii_hexdigit) {
                        return None;
                    }
                    let dest = dest.to_ascii_lowercase();
                    let mut ids = by_hash
                        .range(dest.clone()..)
                        .take_while(|(oid, _)| oid.starts_with(&dest));
                    let (_, index) = ids.next()?;
                    ids.next().is_none().then_some(*index)
                })
                .or_else(|| {
                    by_subject
                        .range(dest.to_vec()..)
                        .take_while(|(title, _)| title.starts_with(dest))
                        .map(|(_, &index)| index)
                        .min()
                });
        }
        let group = if let Some(index) = target {
            groups[index].push((id, action));
            index
        } else {
            let index = groups.len();
            by_subject.entry(title).or_insert(index);
            groups.push(vec![(id, ReplayAction::Pick)]);
            index
        };
        by_hash.insert(id.to_hex()?, group);
    }
    Ok(groups.into_iter().flatten().collect())
}

struct ReplayChange {
    base: Option<Oid>,
    theirs: Option<Oid>,
    raw_author: Option<Signature>,
    message: Vec<u8>,
}

impl ReplayChange {
    fn request(self, request: &CommitRequest) -> CommitRequest {
        CommitRequest {
            message: self.message,
            author: self.raw_author.unwrap_or_else(|| request.author.clone()),
            committer: request.committer.clone(),
            allow_empty: true,
        }
    }
}

/// Choose the parent a replay diffs against. A merge needs `mainline`;
/// any other commit accepts only `-m 1`, which selects its sole parent.
fn mainline_parent(
    data: &[u8],
    target: Oid,
    mainline: Option<u32>,
    boundary: bool,
) -> Result<(Option<Oid>, bool), Error> {
    let parents = if boundary {
        Vec::new()
    } else {
        headers(data, b"parent ")
            .map(|id| parse_oid(target.kind(), id))
            .collect::<Result<Vec<_>, _>>()?
    };
    let merge = parents.len() > 1;
    match mainline {
        None if merge => Err(Error::Other(Box::new(MainlineError::MergeWithoutMainline(
            target.into(),
        )))),
        None => Ok((parents.first().copied(), false)),
        Some(number) => {
            let index = usize::try_from(number).unwrap_or(usize::MAX);
            match index.checked_sub(1).and_then(|i| parents.get(i)) {
                Some(&parent) => Ok((Some(parent), merge)),
                None if number == 1 && parents.is_empty() => Ok((None, false)),
                None => Err(Error::Other(Box::new(MainlineError::MissingParent {
                    commit: target.into(),
                    parent: number,
                }))),
            }
        }
    }
}

impl History<'_> {
    // Use the same visible parents for preflight, --ff, replay and recovery.
    // A shallow tip is a root even if its raw parents are available locally.
    fn replay_change(
        &self,
        kind: HistoryKind,
        target: Oid,
        mainline: Option<u32>,
    ) -> Result<ReplayChange, Error> {
        replay_change_at(
            &self.db,
            kind,
            target,
            mainline,
            self.shallow.contains(&target.into()),
        )
    }
}

fn replay_change(
    db: &ObjectDatabase,
    kind: HistoryKind,
    target: Oid,
    mainline: Option<u32>,
) -> Result<ReplayChange, Error> {
    replay_change_at(db, kind, target, mainline, false)
}

fn replay_change_at(
    db: &ObjectDatabase,
    kind: HistoryKind,
    target: Oid,
    mainline: Option<u32>,
    boundary: bool,
) -> Result<ReplayChange, Error> {
    let data = read_commit(db, target)?.data;
    let (parent, merge) = if kind == HistoryKind::Rebase {
        (single_parent(db, target)?, false)
    } else {
        mainline_parent(&data, target, mainline, boundary)?
    };
    if kind == HistoryKind::Revert {
        let title = subject(&data);
        let mut message = [
            b"Revert \"".as_slice(),
            title.as_slice(),
            b"\"\n\nThis reverts commit ",
            &target.to_hex()?,
        ]
        .concat();
        match parent {
            Some(parent) if merge => {
                message.extend_from_slice(b", reversing\nchanges made to ");
                message.extend_from_slice(&parent.to_hex()?);
                message.extend_from_slice(b".\n");
            }
            _ => message.extend_from_slice(b".\n"),
        }
        return Ok(ReplayChange {
            base: Some(target),
            theirs: parent,
            raw_author: None,
            message,
        });
    }
    Ok(ReplayChange {
        base: parent,
        theirs: Some(target),
        raw_author: Some(commit_author(&data)?),
        message: commit_message(&data).to_vec(),
    })
}

pub(super) fn commit_author(data: &[u8]) -> Result<Signature, Error> {
    let author = headers(data, b"author ")
        .next()
        .ok_or(WorkflowError::Malformed("commit author"))?;
    parse_signature(author)
}

fn parse_signature(raw: &[u8]) -> Result<Signature, Error> {
    let invalid = || WorkflowError::Malformed("replayed author");
    let end = raw.iter().rposition(|&b| b == b'>').ok_or_else(invalid)?;
    let start = raw[..end]
        .iter()
        .rposition(|&b| b == b'<')
        .ok_or_else(invalid)?;
    let name = raw[..start].trim_ascii_end().to_vec();
    let email = raw[start + 1..end].to_vec();
    let mut fields = raw[end + 1..].trim_ascii().split(|&b| b == b' ');
    let seconds = std::str::from_utf8(fields.next().ok_or_else(invalid)?)
        .map_err(boxed)?
        .parse()
        .map_err(boxed)?;
    let zone = fields.next().ok_or_else(invalid)?;
    if zone.len() != 5
        || !matches!(zone[0], b'+' | b'-')
        || !zone[1..].iter().all(u8::is_ascii_digit)
        || fields.next().is_some()
    {
        return Err(invalid().into());
    }
    let component = |a: u8, b: u8| i32::from(a - b'0') * 10 + i32::from(b - b'0');
    let offset = component(zone[1], zone[2]) * 60 + component(zone[3], zone[4]);
    let signature = Signature {
        name,
        email,
        seconds,
        offset_minutes: if zone[0] == b'-' { -offset } else { offset },
    };
    validate_signature(&signature)?;
    Ok(signature)
}

fn replay_label(repo: &Repository, db: &ObjectDatabase, id: Oid) -> Result<Vec<u8>, Error> {
    let object = read_commit(db, id)?;
    let hex = repo.abbreviate(id.into())?;
    let subject = subject(&object.data);
    Ok([hex.as_bytes(), b" (", &subject, b")"].concat())
}

fn subject(data: &[u8]) -> Vec<u8> {
    commit_message(data)
        .split(|&byte| byte == b'\n')
        .skip_while(|line| line.trim_ascii().is_empty())
        .take_while(|line| !line.trim_ascii().is_empty())
        .map(|line| line.trim_ascii())
        .collect::<Vec<_>>()
        .join(&b' ')
}

fn commit_message(data: &[u8]) -> &[u8] {
    data.windows(2)
        .position(|pair| pair == b"\n\n")
        .map_or(b"", |i| &data[i + 2..])
}

fn tree_id(db: &ObjectDatabase, commit: Oid) -> Result<Oid, Error> {
    let object = read_commit(db, commit)?;
    let tree = headers(&object.data, b"tree ")
        .next()
        .ok_or(WorkflowError::Malformed("commit tree"))?;
    parse_oid(commit.kind(), tree)
}

fn blob(
    db: &mut crate::store::odb::ReadSession<&ObjectDatabase>,
    id: Oid,
) -> Result<Vec<u8>, Error> {
    let object = db.read(id).map_err(boxed)?;
    if object.kind != KernelKind::Blob {
        return Err(WorkflowError::Malformed("merge blob type").into());
    }
    Ok(object.data)
}

/// Score directory shifts by path overlap. Visit each path once in each
/// direction instead of trying every directory against every incoming file.
fn align_subtree(prefix: &[u8], ours: &Tree, base: Tree, theirs: Tree) -> (Tree, Tree) {
    fn best<'a>(outer: &'a Tree, inner: &Tree) -> (usize, &'a [u8]) {
        let mut votes = BTreeMap::new();
        for path in outer.keys() {
            if let Some(i) = path.iter().position(|&b| b == b'/')
                && inner.contains_key(&path[i + 1..])
            {
                *votes.entry(&path[..i]).or_insert(0usize) += 1;
            }
        }
        votes
            .into_iter()
            .map(|(dir, count)| (count, dir))
            .max()
            .unwrap_or_default()
    }
    let (dir, remove) = if prefix.is_empty() {
        let flat = ours
            .keys()
            .filter(|path| theirs.contains_key(*path))
            .count();
        let insert = best(ours, &theirs);
        let strip = best(&theirs, ours);
        if flat >= insert.0.max(strip.0) {
            return (base, theirs);
        }
        if strip.0 > insert.0 {
            (strip.1.to_vec(), true)
        } else {
            (insert.1.to_vec(), false)
        }
    } else {
        let nested = |tree: &Tree| {
            tree.keys().any(|p| {
                p.strip_prefix(prefix)
                    .is_some_and(|tail| tail.starts_with(b"/"))
            })
        };
        (prefix.to_vec(), !nested(ours) && nested(&theirs))
    };
    let shift = |tree: Tree| -> Tree {
        if remove {
            tree.into_iter()
                .filter_map(|(path, leaf)| {
                    Some((
                        path.strip_prefix(dir.as_slice())?
                            .strip_prefix(b"/")?
                            .to_vec(),
                        leaf,
                    ))
                })
                .collect()
        } else {
            tree.into_iter()
                .map(|(path, leaf)| (join(&dir, &path), leaf))
                .collect()
        }
    };
    (shift(base), shift(theirs))
}

fn fast_forward_index(
    head: &Tree,
    mut staged: Tree,
    target: &Tree,
    delta: &BTreeSet<Vec<u8>>,
) -> Result<Tree, Error> {
    for path in changed_paths(head, &staged) {
        let prefix = join(&path, b"");
        if delta.contains(&path)
            || super::branch::parents(&path).any(|parent| delta.contains(parent))
            || delta
                .range(prefix.clone()..)
                .next()
                .is_some_and(|item| item.starts_with(&prefix))
        {
            return Err(WorkflowError::ChangedPath(path).into());
        }
    }
    apply_delta(&mut staged, target, delta);
    Ok(staged)
}

fn apply_delta(index: &mut Tree, target: &Tree, delta: &BTreeSet<Vec<u8>>) {
    for path in delta {
        if let Some(&leaf) = target.get(path) {
            index.insert(path.clone(), leaf);
        } else {
            index.remove(path);
        }
    }
}

fn lock_state<'a>(root: &'a Anchor, name: &[u8]) -> Result<LockFile<'a>, Error> {
    if name == JOURNAL {
        LockFile::private(root, name, crate::fsx::FsyncComponent::Reference)
    } else {
        LockFile::acquire_at(root, name, crate::fsx::FsyncComponent::Reference)
    }
}

fn write_file(root: &Anchor, name: &[u8], bytes: &[u8]) -> Result<(), Error> {
    stage_file(root, name, bytes)?.publish_synced()
}

/// Everything of [`write_file`] except the publication.
fn stage_file<'a>(root: &'a Anchor, name: &[u8], bytes: &[u8]) -> Result<LockFile<'a>, Error> {
    let previous = read(root, name, LIMIT)?;
    let mut lock = lock_state(root, name)?;
    if read(root, name, LIMIT)? != previous {
        return Err(WorkflowError::Conflict(name.to_vec()).into());
    }
    lock.write_all(bytes)?;
    lock.sync_content()?;
    Ok(lock)
}

fn remove_file(root: &Anchor, name: &[u8]) -> Result<(), Error> {
    if let Some(previous) = read(root, name, LIMIT)? {
        remove_expected(root, name, previous)?;
    }
    Ok(())
}

fn remove_expected(root: &Anchor, name: &[u8], expected: Vec<u8>) -> Result<(), Error> {
    let lock = lock_state(root, name)?;
    if read(root, name, LIMIT)? != Some(expected) {
        return Err(WorkflowError::Conflict(name.to_vec()).into());
    }
    lock.confirm_ownership()?;
    root.unlink(name)?;
    root.sync_component(crate::fsx::FsyncComponent::Reference)?;
    Ok(())
}

/// Retire the messages of a finished `merge --squash` after a commit or
/// reset publishes. `MERGE_MSG` belongs to the squash only when no merge or
/// rgit integration owns it.
pub(super) fn clear_squash_messages(git: &Anchor) -> Result<(), Error> {
    if git.lstat(SQUASH_MSG)?.is_none() {
        return Ok(());
    }
    remove_file(git, SQUASH_MSG)?;
    if git.lstat(b"MERGE_HEAD")?.is_none() && git.lstat(JOURNAL)?.is_none() {
        remove_file(git, MESSAGE)?;
    }
    Ok(())
}

// Reftable is authoritative. A loose recovery copy is optional after
// a clean revert -n but must never name a different target.
fn check_revert_copy(git: &Anchor, target: Oid) -> Result<bool, Error> {
    let marker = HistoryKind::Revert.marker();
    match read(git, marker, LIMIT)? {
        None => Ok(false),
        Some(bytes) if bytes == direct(target)? => Ok(true),
        Some(_) => Err(WorkflowError::Conflict(marker.to_vec()).into()),
    }
}

fn replay_marker(local: &LocalRepository, state: &State, create: bool) -> Result<(), Error> {
    use crate::reftable::{Change, RefValue};
    if state.unmarked_pick() || !matches!(state.kind, HistoryKind::CherryPick | HistoryKind::Revert)
    {
        return Ok(());
    }
    let Some(target) = state.todo.get(state.position) else {
        return Ok(());
    };
    let Some(stack) = local.store.transport_reftable()? else {
        return Ok(());
    };
    let name = state.kind.marker();
    let id = RefValue::Direct(target.as_bytes().to_vec());
    let current = stack.reference(name).map_err(boxed)?;
    if !create && current.is_none() {
        return Ok(());
    }
    let (expected, value) = if create {
        (None, id)
    } else {
        (Some(id), RefValue::Deletion)
    };
    stack
        .update(
            &[Change {
                name: name.to_vec(),
                expected,
                value,
            }],
            &[],
        )
        .map_err(boxed)?;
    Ok(())
}

/// Claim the marker set before reset starts. A refused reset leaves a
/// stopped operation resumable. Only retire markers after publication.
pub(super) fn reset_stopped(
    local: &LocalRepository,
    reset: impl FnOnce() -> Result<(), Error>,
) -> Result<(), Error> {
    finish_stopped(local, None, reset)
}

fn finish_stopped(
    local: &LocalRepository,
    expected: Option<HistoryKind>,
    publish: impl FnOnce() -> Result<(), Error>,
) -> Result<(), Error> {
    let git = &local.git;
    let (state, journal) = match State::load(git, local.hash())? {
        Some(state) => {
            let bytes = state.encode()?;
            (state, Some(bytes))
        }
        None => match State::staged_revert(local)? {
            Some(state) => (state, None),
            None => {
                local.preflight()?;
                return publish();
            }
        },
    };
    if expected.is_none() && externally_finished(&local.store, &state)? {
        local.preflight()?;
        return publish();
    }
    if expected.is_some_and(|kind| kind != state.kind)
        || state.kind == HistoryKind::Rebase
        || !(matches!(state.phase, Phase::Stopped(_)) || state.between_reverts())
        || state.squash
    {
        return Err(Error::UnsupportedCapability(
            "requires a matching stopped rgit operation",
        ));
    }
    let marker = if state.unmarked_pick() || state.between_reverts() {
        None
    } else {
        match read(git, state.kind.marker(), LIMIT)? {
            None => None,
            Some(bytes) if bytes == state.marker_contents()? => Some(bytes),
            Some(_) => {
                return Err(WorkflowError::Conflict(state.kind.marker().to_vec()).into());
            }
        }
    };
    let files = [
        (MESSAGE, read(git, MESSAGE, LIMIT)?),
        (
            MODE,
            if state.kind == HistoryKind::Merge {
                read(git, MODE, LIMIT)?
            } else {
                None
            },
        ),
        (state.kind.marker(), marker),
        (JOURNAL, journal),
    ];
    let locks = files
        .iter()
        .map(|(name, _)| lock_state(git, name))
        .collect::<Result<Vec<_>, _>>()?;
    if expected.is_some() {
        local.check_head(&state.head(), Some(state.current))?;
    }
    for (name, contents) in &files {
        if read(git, name, LIMIT)? != *contents {
            return Err(WorkflowError::Conflict(name.to_vec()).into());
        }
    }
    publish()?;
    replay_marker(local, &state, false)?;
    for ((name, contents), lock) in files.into_iter().zip(&locks) {
        lock.confirm_ownership()?;
        if contents.is_some() {
            if read(git, name, LIMIT)? != contents {
                return Err(WorkflowError::Conflict(name.to_vec()).into());
            }
            git.unlink(name)?;
        }
    }
    git.sync_component(crate::fsx::FsyncComponent::Reference)?;
    Ok(())
}

/// Refuse active journals. Return the name of a redundant loose recovery
/// copy only after its matching reftable pseudoref was removed externally.
pub(super) fn check_integration_journal(
    store: &crate::store::Repository,
) -> Result<Option<&'static [u8]>, Error> {
    let Some(state) = State::load(store.git_anchor(), store.format().hash)? else {
        return Ok(None);
    };
    if !externally_finished(store, &state)? {
        return Err(Error::UnsupportedCapability(
            "in-progress history integration",
        ));
    }
    Ok((store.format().reftable
        && matches!(state.phase, Phase::Stopped(_))
        && state.kind != HistoryKind::Merge)
        .then_some(state.kind.marker()))
}

fn externally_finished(store: &crate::store::Repository, state: &State) -> Result<bool, Error> {
    let git = store.git_anchor();
    // A stopped record follows publication of the marker set and index.
    // Interactive pauses also require an already published rebase directory.
    // Earlier phases and unmarked -n picks can legitimately have no markers.
    let paused = state.kind == HistoryKind::Rebase && matches!(state.phase, Phase::Paused(_));
    if !(paused || matches!(state.phase, Phase::Stopped(_)))
        || state.squash
        || state.unmarked_pick()
    {
        return Ok(false);
    }
    for name in [MODE, MESSAGE, REBASE, b"rebase-apply", b"sequencer"] {
        if git.lstat(name)?.is_some() {
            return Ok(false);
        }
    }
    let marker = state.kind.marker();
    if state.kind == HistoryKind::Merge {
        return Ok(git.lstat(marker)?.is_none());
    }
    let Some(stack) = store.transport_reftable()? else {
        return Ok(git.lstat(marker)?.is_none());
    };
    // C Git resets the stack but does not know about the loose copy
    // used for recovery. Never ignore a foreign value or a live record.
    if stack.reference(marker).map_err(boxed)?.is_some() {
        return Ok(false);
    }
    if let Some(loose) = read(git, marker, LIMIT)? {
        // A pause can point one past the last todo entry. It has no loose
        // recovery copy, so any such file must be left alone.
        return Ok(!paused && loose == state.marker_contents()?);
    }
    Ok(true)
}

pub(super) fn can_stage_resolution(repo: &Repository, git: &Anchor) -> Result<bool, Error> {
    for path in [b"rebase-apply".as_slice(), b"BISECT_LOG"] {
        if git.lstat(path)?.is_some() {
            return Err(Error::UnsupportedCapability(
                "add during rebase-apply or bisect",
            ));
        }
    }
    if let Some(state) = State::load(git, repo.object_hash())? {
        if externally_finished(&repo.inner, &state)? {
            return Ok(false);
        }
        if matches!(state.phase, Phase::Stopped(_)) {
            let expected = (!state.unmarked_pick())
                .then(|| state.marker_contents())
                .transpose()?;
            if read(git, state.kind.marker(), LIMIT)? == expected {
                return Ok(true);
            }
        }
        return Err(Error::UnsupportedCapability(
            "add during an interrupted integration",
        ));
    }
    if git.lstat(MESSAGE)?.is_some() && State::staged_revert(&History::open_local(repo)?)?.is_some()
    {
        return Ok(true);
    }
    for path in [
        b"rebase-merge".as_slice(),
        b"CHERRY_PICK_HEAD",
        b"MERGE_HEAD",
        b"REVERT_HEAD",
        b"sequencer",
    ] {
        if git.lstat(path)?.is_some() {
            return Err(Error::UnsupportedCapability(
                "add during an external integration",
            ));
        }
    }
    if let Some(stack) = repo.inner.transport_reftable()? {
        for name in [
            b"MERGE_HEAD".as_slice(),
            b"CHERRY_PICK_HEAD",
            b"REVERT_HEAD",
        ] {
            if stack.reference(name).map_err(boxed)?.is_some() {
                return Err(Error::UnsupportedCapability(
                    "add during an external integration",
                ));
            }
        }
    }
    Ok(false)
}

#[cfg(test)]
mod audit_scaling_tests {
    use std::collections::BTreeSet;

    use super::path_or_descendant_exists;

    fn work(paths: usize) -> usize {
        let names = (0..paths)
            .map(|index| format!("path-{index:06}/child").into_bytes())
            .collect::<Vec<_>>();
        let index = names.iter().map(Vec::as_slice).collect::<BTreeSet<_>>();
        let mut work = 0;
        assert!(!path_or_descendant_exists(&index, b"unoccupied", &mut work));
        assert!(path_or_descendant_exists(&index, b"path-000000", &mut work));
        work
    }

    #[test]
    fn conflict_sibling_lookup_has_a_subquadratic_work_budget() {
        let small = work(10);
        let large = work(1_000);
        assert!(
            large <= small.saturating_mul(20),
            "100x paths performed {large} probes after {small}"
        );
    }
}
