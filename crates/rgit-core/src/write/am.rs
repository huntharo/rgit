//! Mailbox replay with a durable pending commit and an independent checkout journal.

use std::collections::BTreeSet;

use rgit_kernel::merge::MergeLabels;

use crate::{
    Error, ObjectId, ObjectKind, Repository,
    fsx::Anchor,
    inspection::store_corrupt,
    patch_exchange::mail::{Mail, MailOptions, read_mbox_with},
};

use super::{
    ApplyTarget, CommitRequest, LockFile, RefAction, RefEdit, RefExpectation, RefLog, Signature,
    apply::{HeadUpdate, PatchPlan, ThreeWay, field, put_field, read_image, recover, three_way},
    branch::{Head, LocalRepository, WorkflowError, read},
    hooks::{self, Hook, HookCall, HookRunner},
    object::unique_suffix,
    switch::{Checkout, IndexSnapshot, Leaf, Tree, indexed_gitlinks},
};

const DIR: &[u8] = b"rebase-apply";
const MAIL: &[u8] = b"rgit-mail";
const STATE: &[u8] = b"rgit-state";
const MESSAGE: &[u8] = b"final-commit";
/// Git's marker that `rebase-apply` holds a mailbox session, so C Git's
/// status reports an am session rather than a rebase.
const APPLYING: &[u8] = b"applying";
const LIMIT: usize = 128 * 1024 * 1024;
const GUARD: &[u8] = b"rgit-apply-operation";

pub enum AmAction<'a> {
    Start(&'a [u8]),
    Continue,
    Skip,
    Abort,
    Quit,
}

/// What `am` does with a mail that carries no diff (`--empty`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum AmEmpty {
    #[default]
    Stop,
    Drop,
    Keep,
}

/// Handling of whitespace errors on added lines.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum AmWhitespace {
    #[default]
    Preserve,
    Warn,
    Fix,
    Reject,
}

/// `git am` choices. Start records them in the session; a resumed session
/// uses the recorded choices, except `empty` and `allow_empty`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct AmOptions {
    pub whitespace: AmWhitespace,
    /// Fall back to a three-way merge from the blobs named on `index` lines.
    pub three_way: bool,
    pub keep_cr: bool,
    pub scissors: bool,
    /// Append the committer's `Signed-off-by` trailer.
    pub signoff: bool,
    /// Append the mail's `Message-ID` to the message.
    pub message_id: bool,
    pub empty: AmEmpty,
    /// Record a stopped empty patch as an empty commit on `--continue`.
    pub allow_empty: bool,
}

impl AmOptions {
    fn mail(self) -> MailOptions {
        MailOptions {
            keep_cr: self.keep_cr,
            scissors: self.scissors,
        }
    }

    fn encode(self) -> [u8; 2] {
        let flags = u8::from(self.three_way)
            | u8::from(self.keep_cr) << 1
            | u8::from(self.scissors) << 2
            | u8::from(self.signoff) << 3
            | u8::from(self.message_id) << 4
            | match self.whitespace {
                AmWhitespace::Preserve => 0,
                AmWhitespace::Fix => 0x20,
                AmWhitespace::Reject => 0x40,
                AmWhitespace::Warn => 0x60,
            };
        let empty = match self.empty {
            AmEmpty::Stop => 0,
            AmEmpty::Drop => 1,
            AmEmpty::Keep => 2,
        };
        [flags, empty]
    }

    fn decode(bytes: &[u8]) -> Result<Self, Error> {
        let [flags, empty] = bytes else {
            return Err(invalid());
        };
        let whitespace = match flags & !0x1f {
            0 => AmWhitespace::Preserve,
            0x20 => AmWhitespace::Fix,
            0x40 => AmWhitespace::Reject,
            0x60 => AmWhitespace::Warn,
            _ => return Err(invalid()),
        };
        Ok(Self {
            three_way: flags & 1 != 0,
            keep_cr: flags & 2 != 0,
            scissors: flags & 4 != 0,
            signoff: flags & 8 != 0,
            message_id: flags & 16 != 0,
            whitespace,
            empty: match empty {
                0 => AmEmpty::Stop,
                1 => AmEmpty::Drop,
                2 => AmEmpty::Keep,
                _ => return Err(invalid()),
            },
            allow_empty: false,
        })
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Phase {
    Ready,
    Stopped,
    Prepared(ObjectId),
    Aborting,
    Skipping,
}

struct State {
    branch: Vec<u8>,
    base: Option<ObjectId>,
    tip: Option<ObjectId>,
    position: usize,
    phase: Phase,
    options: AmOptions,
}

struct Session<'a> {
    repo: &'a Repository,
    local: &'a LocalRepository,
    directory: Anchor,
    state: State,
    committer: &'a Signature,
    hooks: Option<&'a dyn HookRunner>,
    whitespace_warn: &'a mut dyn FnMut(&crate::patch_exchange::WhitespaceIssue),
}

impl State {
    fn current(&self, local: &LocalRepository) -> Result<Option<ObjectId>, Error> {
        let head = local.head()?;
        let name = match &head {
            Head::Branch(name) => name.as_slice(),
            Head::Detached(_) => b"HEAD",
        };
        if name != self.branch {
            return Err(changed(b"HEAD"));
        }
        let tip = local.head_oid(&head)?.map(Into::into);
        let extra = match self.phase {
            Phase::Prepared(id) => Some(id),
            Phase::Aborting => self.base,
            Phase::Ready | Phase::Stopped | Phase::Skipping => self.tip,
        };
        if tip != self.tip && tip != extra {
            return Err(changed(b"HEAD"));
        }
        Ok(tip)
    }
}

impl Repository {
    pub fn am_current_patch(&self, diff: bool) -> Result<Vec<u8>, Error> {
        use crate::patch_exchange::mail::{mail_info, split_mailbox};
        let local = self.patch_repository()?;
        let directory = local.git.sub(DIR)?;
        let bytes = read(&directory, STATE, 4096)?
            .ok_or(Error::UnsupportedCapability("no rgit am in progress"))?;
        let state = State::decode(&bytes, local.hash())?;
        state.current(&local)?;
        let input = read(&directory, MAIL, LIMIT)?
            .ok_or_else(|| store_corrupt("Missing patch mailbox in am state"))?;
        let raw = split_mailbox(&input, state.options.keep_cr, true)?
            .into_iter()
            .nth(state.position)
            .ok_or_else(|| store_corrupt("Invalid am patch position"))?;
        if diff {
            Ok(mail_info(&raw, state.options.scissors)?.patch)
        } else {
            Ok(raw)
        }
    }

    pub fn am(&self, action: AmAction<'_>, committer: &Signature) -> Result<(), Error> {
        self.am_with_hooks(action, committer, None)
    }

    pub fn am_with_hooks(
        &self,
        action: AmAction<'_>,
        committer: &Signature,
        hooks: Option<&dyn HookRunner>,
    ) -> Result<(), Error> {
        self.am_with_options(action, committer, hooks, AmOptions::default())
    }

    /// Replay a mailbox. Both reference backends publish HEAD through the
    /// pinned compare-and-swap transaction of ADR-0003.
    pub fn am_with_options(
        &self,
        action: AmAction<'_>,
        committer: &Signature,
        hooks: Option<&dyn HookRunner>,
        options: AmOptions,
    ) -> Result<(), Error> {
        self.am_with_progress(action, committer, hooks, options, |_| {})
    }

    /// Report the subject of each message as it enters the existing replay path.
    pub fn am_with_progress(
        &self,
        action: AmAction<'_>,
        committer: &Signature,
        hooks: Option<&dyn HookRunner>,
        options: AmOptions,
        applying: impl FnMut(&[u8]),
    ) -> Result<(), Error> {
        self.am_with_notifications(action, committer, hooks, options, applying, || {})
    }

    /// Notify the frontend when a flowed message reaches replay.
    pub fn am_with_flowed_warning(
        &self,
        action: AmAction<'_>,
        committer: &Signature,
        hooks: Option<&dyn HookRunner>,
        options: AmOptions,
        warn: impl FnMut(),
    ) -> Result<(), Error> {
        self.am_with_notifications(action, committer, hooks, options, |_| {}, warn)
    }

    /// Report replay progress and flowed-mail warnings independently.
    pub fn am_with_notifications(
        &self,
        action: AmAction<'_>,
        committer: &Signature,
        hooks: Option<&dyn HookRunner>,
        options: AmOptions,
        applying: impl FnMut(&[u8]),
        warn: impl FnMut(),
    ) -> Result<(), Error> {
        self.am_with_callbacks(action, committer, hooks, options, applying, warn, |_| {})
    }

    /// Report replay progress, flowed-mail warnings, and whitespace diagnostics.
    #[allow(clippy::too_many_arguments)]
    pub fn am_with_callbacks(
        &self,
        action: AmAction<'_>,
        committer: &Signature,
        hooks: Option<&dyn HookRunner>,
        options: AmOptions,
        mut applying: impl FnMut(&[u8]),
        mut warn: impl FnMut(),
        mut whitespace_warn: impl FnMut(&crate::patch_exchange::WhitespaceIssue),
    ) -> Result<(), Error> {
        let _fsync = self.enter_fsync_policy()?;
        let local = self.patch_repository()?;
        local.workdir()?;
        self.refuse_unsupported_commit_config()?;
        if options.three_way {
            self.conflict_style()?;
        }
        super::commit::validate_signature(committer)?;
        let guard = crate::write::Advisory::acquire(&local.git, GUARD)?;
        let (directory, state, mut mail) = if let AmAction::Start(input) = action {
            local.preflight()?;
            if recover(&local)? {
                return Err(Error::UnsupportedCapability(
                    "recovered an earlier apply; retry am",
                ));
            }
            let mail = read_mbox_with(input, options.mail())?;
            for patch in &mail {
                super::commit::validate_signature(&patch.author)?;
            }
            let head = local.head()?;
            let tip = local.head_oid(&head)?.map(Into::into);
            let branch = match head {
                Head::Branch(name) => name,
                Head::Detached(_) => b"HEAD".to_vec(),
            };
            let state = State {
                branch,
                base: tip,
                tip,
                position: 0,
                phase: Phase::Ready,
                options: AmOptions {
                    allow_empty: false,
                    ..options
                },
            };
            let expected = local.tree(tip.map(ObjectId::oid))?;
            if clean_stage(&local)? != expected {
                return Err(changed(b"index"));
            }
            let directory = initialize(&local, &state, input)?;
            (directory, state, mail)
        } else {
            let directory = local.git.sub(DIR)?;
            let bytes = read(&directory, STATE, 4096)?
                .ok_or(Error::UnsupportedCapability("no rgit am in progress"))?;
            let mut state = State::decode(&bytes, local.hash())?;
            // Like Git, `--empty` and `--allow-empty` belong to the invocation
            // that meets the empty patch, not to the session.
            state.options.allow_empty = options.allow_empty;
            state.options.empty = options.empty;
            let mail = read(&directory, MAIL, LIMIT)?;
            let mail = match mail {
                Some(mail) => read_mbox_with(&mail, state.options.mail())?,
                None => return Err(store_corrupt("Missing patch mailbox in am state")),
            };
            (directory, state, mail)
        };

        let mut session = Session {
            repo: self,
            local: &local,
            directory,
            state,
            committer,
            hooks,
            whitespace_warn: &mut whitespace_warn,
        };
        session.current()?;
        guard.confirm_ownership()?;
        recover(&local)?;
        if matches!(action, AmAction::Quit) {
            return session.finish();
        }
        if matches!(action, AmAction::Abort) || session.state.phase == Phase::Aborting {
            return session.rollback(true);
        }
        if matches!(action, AmAction::Skip) || session.state.phase == Phase::Skipping {
            session.rollback(false)?;
        }
        if session.state.position > mail.len() {
            return Err(store_corrupt("Invalid am patch position"));
        }
        let total = mail.len();
        while let Some(message) = mail.get_mut(session.state.position) {
            if message.flowed && session.state.phase == Phase::Ready {
                warn();
            }
            if let Some(subject) = message.message.split(|&b| b == b'\n').next() {
                applying(subject);
            }
            session.apply(total, message)?;
        }
        session.finish()
    }
}

impl Session<'_> {
    fn current(&self) -> Result<Option<ObjectId>, Error> {
        self.state.current(self.local)
    }

    fn log(&self, message: &[u8]) -> RefLog {
        RefLog {
            committer: self.committer.clone(),
            message: message.to_vec(),
        }
    }

    fn apply(&mut self, total: usize, mail: &mut Mail) -> Result<(), Error> {
        let tip = self.current()?;
        let mut request = CommitRequest {
            author: mail.author.clone(),
            committer: self.committer.clone(),
            message: self.compose(mail)?,
            allow_empty: false,
        };
        let before = self.local.tree(self.state.tip.map(ObjectId::oid))?;
        let mut stage = clean_stage(self.local)?;
        let policy = self.state.options.whitespace;
        if policy != AmWhitespace::Preserve
            && (self.state.phase != Phase::Stopped || stage == before)
        {
            let rules = crate::diff_options::WhitespaceRules::parse(
                self.repo
                    .config_value("core.whitespace")
                    .unwrap_or_default(),
            )?;
            for patch in &mut mail.files {
                // A real diff may become identical to its preimage after
                // correction. Git still records the mail as a commit.
                let issues = patch.whitespace(rules, policy == AmWhitespace::Fix)?;
                if !issues.is_empty() {
                    if policy == AmWhitespace::Warn {
                        for issue in &issues {
                            (self.whitespace_warn)(issue);
                        }
                    } else if policy == AmWhitespace::Reject {
                        self.state.phase = Phase::Stopped;
                        self.save()?;
                        return Err(Error::Other(Box::new(std::io::Error::other(
                            "patch adds whitespace errors",
                        ))));
                    } else {
                        request.allow_empty = true;
                    }
                }
            }
        }
        let empty_patch = mail.files.is_empty();
        if empty_patch {
            match (self.state.phase, self.state.options.empty) {
                (Phase::Ready, AmEmpty::Drop) => return self.advance(tip),
                (Phase::Ready, AmEmpty::Stop) => {
                    self.state.phase = Phase::Stopped;
                    self.save()?;
                    return Err(empty());
                }
                (Phase::Ready, AmEmpty::Keep) => request.allow_empty = true,
                (Phase::Stopped, _) if self.state.options.allow_empty => {
                    request.allow_empty = true;
                }
                (Phase::Stopped, _) if stage == before => return Err(empty()),
                _ => {}
            }
        }
        if let Some(runner) = self.hooks
            && runner.enabled(Hook::ApplypatchMsg)
            && matches!(self.state.phase, Phase::Ready | Phase::Stopped)
        {
            let message = MESSAGE;
            if self.state.phase == Phase::Ready || self.directory.lstat(message)?.is_none() {
                hooks::write_message(&self.directory, message, &request.message)?;
                let relative = b".git/rebase-apply/final-commit";
                let absolute = self.repo.git_dir().join("rebase-apply/final-commit");
                let path = if self
                    .repo
                    .work_dir()
                    .is_some_and(|root| self.repo.git_dir() == root.join(".git"))
                {
                    relative.as_slice()
                } else {
                    absolute.as_os_str().as_encoded_bytes()
                };
                hooks::gate(runner, Hook::ApplypatchMsg, HookCall::new(&[path]))?;
            }
        }
        if self.state.phase == Phase::Stopped && self.directory.lstat(MESSAGE)?.is_some()
            || self
                .hooks
                .is_some_and(|runner| runner.enabled(Hook::ApplypatchMsg))
                && self.state.phase == Phase::Ready
        {
            request.message = hooks::read_message(&self.directory, MESSAGE)?;
        }
        let log = self.log(
            &[
                b"am: ".as_slice(),
                request
                    .message
                    .split(|&b| b == b'\n')
                    .next()
                    .unwrap_or_default(),
            ]
            .concat(),
        );
        let mut plan = match self.state.phase {
            Phase::Prepared(id) if tip == Some(id) => {
                if stage != self.local.tree(Some(id.oid()))? {
                    return Err(changed(b"index"));
                }
                return self.advance(Some(id));
            }
            Phase::Prepared(id) => {
                let new_tree = self.local.tree(Some(id.oid()))?;
                if stage == new_tree {
                    self.move_head(tip, RefAction::Set(id), &log)?;
                    return self.advance(Some(id));
                }
                if stage != before {
                    return Err(changed(b"index"));
                }
                Some(PatchPlan::prepare(
                    self.local,
                    &mail.files,
                    ApplyTarget::Both,
                )?)
            }
            Phase::Ready | Phase::Stopped if stage == before => {
                match PatchPlan::prepare(self.local, &mail.files, ApplyTarget::Both) {
                    Ok(plan) => Some(plan),
                    Err(error) if !self.state.options.three_way || empty_patch => {
                        self.state.phase = Phase::Stopped;
                        self.save()?;
                        return Err(error);
                    }
                    Err(error) => {
                        let merged = match self.three_way(mail, &stage) {
                            Ok(merged) => merged,
                            Err(_) => {
                                // Without usable index lines, report the
                                // original application failure.
                                self.state.phase = Phase::Stopped;
                                self.save()?;
                                return Err(error);
                            }
                        };
                        if merged.conflicts.is_empty() {
                            Some(merged.plan)
                        } else {
                            // Record the stop first: a crash before or during
                            // publication resumes as a stopped mailbox, and the
                            // apply journal completes a started publication.
                            self.state.phase = Phase::Stopped;
                            self.save()?;
                            super::failpoint("am.three-way-stopped")?;
                            merged.plan.publish(self.local, None)?;
                            super::failpoint("am.three-way-published")?;
                            return Err(conflicted(&merged.conflicts));
                        }
                    }
                }
            }
            Phase::Stopped => None,
            Phase::Ready | Phase::Aborting | Phase::Skipping => return Err(changed(b"index")),
        };
        if let Some(runner) = self.hooks
            && runner.enabled(Hook::PreApplypatch)
            && !matches!(self.state.phase, Phase::Prepared(_))
        {
            if let Some(patch) = plan.take() {
                // Rejection leaves the patch staged, with the original HEAD
                // and a resumable mailbox operation.
                self.state.phase = Phase::Stopped;
                self.save()?;
                patch.publish(self.local, None)?;
            }
            hooks::gate(runner, Hook::PreApplypatch, HookCall::new(&[]))?;
            self.current()?;
            stage = clean_stage(self.local)?;
        }
        let next = plan.as_ref().map_or(&stage, |plan| &plan.staged);
        if next == &before && !request.allow_empty {
            return Err(Error::NothingToCommit);
        }
        let id = if let Phase::Prepared(id) = self.state.phase {
            if *next != self.local.tree(Some(id.oid()))? {
                return Err(changed(b"pending am tree"));
            }
            id
        } else {
            let entries = next
                .iter()
                .map(|(path, leaf)| (path.as_slice(), leaf.mode, ObjectId::from(leaf.oid)))
                .collect::<Vec<_>>();
            let trees = Repository::plan_trees(self.local.hash(), &entries)?;
            if let Some(plan) = &plan {
                let mut installs = crate::write::object::WriteReader::default();
                for leaf in next.values().filter(|leaf| leaf.mode != 0o160000) {
                    if let Some(data) = plan.blobs.get(&leaf.oid) {
                        if installs
                            .install(
                                &self.local.common,
                                self.local.hash(),
                                ObjectKind::Blob,
                                data,
                            )?
                            .oid()
                            != leaf.oid
                        {
                            return Err(store_corrupt("am blob hash mismatch"));
                        }
                    } else {
                        self.local.sync_object(leaf.oid)?;
                    }
                }
            }
            self.repo.write_planned_trees(&self.local.common, &trees)?;
            let id = self.repo.commit_tree(
                trees.root,
                &tip.into_iter().collect::<Vec<_>>(),
                &request,
            )?;
            self.state.phase = Phase::Prepared(id);
            self.save()?;
            super::failpoint("am.commit-prepared")?;
            id
        };
        if let Some(plan) = plan {
            plan.publish(
                self.local,
                Some(HeadUpdate {
                    repo: self.repo,
                    old: tip,
                    action: RefAction::Set(id),
                    log: &log,
                    branch: &self.state.branch,
                }),
            )?;
        } else {
            self.move_head(tip, RefAction::Set(id), &log)?;
        }
        super::failpoint("am.commit-published")?;
        self.advance(Some(id))?;
        if self.state.position > total {
            return Err(store_corrupt("Invalid am patch position"));
        }
        Ok(())
    }

    /// The commit message after `--message-id` and `--signoff`.
    fn compose(&self, mail: &Mail) -> Result<Vec<u8>, Error> {
        let mut message = mail.message.clone();
        if self.state.options.message_id
            && let Some(id) = &mail.message_id
        {
            if !message.is_empty() && !message.ends_with(b"\n") {
                message.push(b'\n');
            }
            // Subject-only commits have no body separator yet; insert a blank
            // line so `Message-ID:` starts the body (matching `git am -m`).
            if !message.is_empty() && !message.windows(2).any(|w| w == b"\n\n") {
                message.push(b'\n');
            }
            message.extend_from_slice(b"Message-ID: ");
            message.extend_from_slice(id);
            message.push(b'\n');
        }
        if self.state.options.signoff {
            let mut trailer = b"Signed-off-by: ".to_vec();
            trailer.extend_from_slice(&self.committer.name);
            trailer.extend_from_slice(b" <");
            trailer.extend_from_slice(&self.committer.email);
            trailer.push(b'>');
            message = crate::trailers::interpret(
                &message,
                &crate::trailers::Options {
                    additions: vec![crate::trailers::Addition {
                        input: trailer,
                        rule: crate::trailers::Rule {
                            position: Some(crate::trailers::Where::End),
                            exists: Some(crate::trailers::Exists::DifferentNeighbor),
                            add_missing: Some(true),
                        },
                    }],
                    ..Default::default()
                },
                &crate::trailers::Config::default(),
            )?;
        }
        Ok(message)
    }

    /// Rebuild the patch's preimage from the blobs named on its `index`
    /// lines, apply the patch to it, and merge that result into `ours`.
    fn three_way(&self, mail: &Mail, ours: &Tree) -> Result<ThreeWay, Error> {
        let subject = mail
            .message
            .split(|&byte| byte == b'\n')
            .next()
            .unwrap_or_default()
            .to_vec();
        three_way(
            self.repo,
            self.local,
            &mail.files,
            ours,
            MergeLabels {
                ours: b"HEAD",
                base: b"constructed fake ancestor",
                theirs: &subject,
            },
            false,
            false,
        )
    }

    fn move_head(
        &self,
        old: Option<ObjectId>,
        action: RefAction,
        log: &RefLog,
    ) -> Result<(), Error> {
        self.repo.edit_refs_on_head(
            RefEdit {
                name: b"HEAD".to_vec(),
                action,
                expected: old.map_or(RefExpectation::MustNotExist, RefExpectation::MustEqual),
            },
            log,
            &self.state.branch,
            || Ok(true),
        )?;
        Ok(())
    }

    fn rollback(&mut self, abort: bool) -> Result<(), Error> {
        let current = self.current()?;
        // Capture an already published pending commit before changing phase.
        self.state.tip = current;
        self.state.phase = if abort {
            Phase::Aborting
        } else {
            Phase::Skipping
        };
        self.save()?;
        let destination = if abort { self.state.base } else { current };
        let stage = rollback_stage(self.local)?;
        let target = self.local.tree(destination.map(ObjectId::oid))?;
        let plan = PatchPlan::checkout(self.local, stage, target)?;
        let log = self.log(if abort { b"am --abort" } else { b"am --skip" });
        let action = if current == destination {
            RefAction::Verify
        } else {
            destination.map_or(RefAction::Delete, RefAction::Set)
        };
        plan.publish(
            self.local,
            Some(HeadUpdate {
                repo: self.repo,
                old: current,
                action,
                log: &log,
                branch: &self.state.branch,
            }),
        )?;
        if abort {
            self.finish()
        } else {
            self.advance(current)
        }
    }

    fn advance(&mut self, tip: Option<ObjectId>) -> Result<(), Error> {
        self.state.tip = tip;
        self.state.phase = Phase::Ready;
        self.state.position = self.state.position.checked_add(1).ok_or_else(invalid)?;
        self.save()?;
        super::failpoint("am.position-saved")?;
        if self.directory.lstat(MESSAGE)?.is_some() {
            self.directory.unlink(MESSAGE)?;
        }
        Ok(())
    }

    fn save(&self) -> Result<(), Error> {
        write(&self.directory, STATE, &self.state.encode()?)
    }

    fn finish(&self) -> Result<(), Error> {
        if self.local.git.sub(DIR)?.id()? != self.directory.id()? {
            return Err(changed(DIR));
        }
        // The outer apply guard excludes new saves. Claim any abandoned
        // private inodes before retiring the session so contention leaves
        // the original state available for a retry.
        let mut abandoned = Vec::new();
        for (name, _) in self.directory.read_dir(b"")? {
            match name.as_slice() {
                MAIL | STATE | MESSAGE | APPLYING => continue,
                b".guard-rgit-state" | b".guard-rgit-mail" => {}
                other if private_stage(other) => {}
                _ => return Err(changed(&name)),
            }
            let meta = self.directory.lstat(&name)?.ok_or_else(|| changed(&name))?;
            let claim = super::Advisory::claim_existing(&self.directory, &name, meta.id)?;
            abandoned.push((name, claim));
        }
        for (name, claim) in abandoned {
            claim.confirm_ownership()?;
            self.directory.unlink(&name)?;
        }
        let retired = format!("rgit-am-finished-{}", unique_suffix());
        self.local.git.rename_noreplace(DIR, retired.as_bytes())?;
        self.local
            .git
            .sync_component(crate::fsx::FsyncComponent::Reference)?;
        self.directory.unlink(MAIL)?;
        self.directory.unlink(STATE)?;
        for optional in [MESSAGE, APPLYING] {
            if self.directory.lstat(optional)?.is_some() {
                self.directory.unlink(optional)?;
            }
        }
        self.local.git.rmdir(retired.as_bytes())?;
        self.local
            .git
            .sync_component(crate::fsx::FsyncComponent::Reference)
    }
}

// Match only the private staging convention from unique_suffix().
fn private_stage(name: &[u8]) -> bool {
    let Some(suffix) = name.strip_prefix(b".tmp-") else {
        return false;
    };
    let mut fields = suffix.split(|&b| b == b'-');
    let (Some(pid), Some(counter), Some(nanos), None) =
        (fields.next(), fields.next(), fields.next(), fields.next())
    else {
        return false;
    };
    [pid, counter]
        .iter()
        .all(|field| !field.is_empty() && field.iter().all(u8::is_ascii_digit))
        && !nanos.is_empty()
        && nanos.iter().all(u8::is_ascii_hexdigit)
}

fn empty() -> Error {
    Error::Other(Box::new(std::io::Error::other("Patch is empty.")))
}

fn conflicted(paths: &[Vec<u8>]) -> Error {
    let mut text = String::new();
    for path in paths {
        text.push_str("CONFLICT (content): Merge conflict in ");
        text.push_str(&String::from_utf8_lossy(path));
        text.push('\n');
    }
    text.push_str("Failed to merge in the changes.");
    Error::Other(Box::new(std::io::Error::other(text)))
}

/// The tree to leave when skipping or aborting. Unmerged paths take their
/// current worktree bytes, so a three-way stop can be abandoned without
/// resolving it first.
fn rollback_stage(local: &LocalRepository) -> Result<Tree, Error> {
    let snapshot = IndexSnapshot::read(&local.git)?;
    let entries = snapshot.decode(local)?.entries;
    if entries.iter().all(|entry| entry.stage == 0) {
        return clean_stage(local);
    }
    let wt = local.workdir()?;
    let mut tree = Tree::new();
    for entry in entries.iter().filter(|entry| entry.stage == 0) {
        if entry.assume_valid
            || entry.skip_worktree
            || entry.intent_to_add
            || entry.mode == 0o160000
        {
            return Err(Error::UnsupportedCapability("special index entries"));
        }
        tree.insert(
            entry.path.to_vec(),
            Leaf {
                mode: entry.mode,
                oid: entry.id.oid(),
            },
        );
    }
    let unmerged: BTreeSet<Vec<u8>> = entries
        .iter()
        .filter(|entry| entry.stage != 0)
        .map(|entry| entry.path.to_vec())
        .collect();
    let mut installs = crate::write::object::WriteReader::default();
    for path in unmerged {
        if let Some((leaf, data)) = read_image(wt, &path, local.hash())? {
            if installs
                .install(&local.common, local.hash(), ObjectKind::Blob, &data)?
                .oid()
                != leaf.oid
            {
                return Err(store_corrupt("am blob hash mismatch"));
            }
            tree.insert(path, leaf);
        }
    }
    snapshot.confirm(&local.git)?;
    Ok(tree)
}

fn clean_stage(local: &LocalRepository) -> Result<Tree, Error> {
    let snapshot = IndexSnapshot::read(&local.git)?;
    let stage = indexed_gitlinks(&snapshot.decode(local)?.entries, false)?;
    let wt = local.workdir()?;
    let db = local.store.object_database()?;
    let mut checkout = Checkout::new(
        local,
        Some(wt),
        &stage,
        &stage,
        &Default::default(),
        false,
        &db,
    )?;
    checkout.require_clean_tree(local, wt, &stage, &db)?;
    snapshot.confirm(&local.git)?;
    Ok(stage)
}

fn initialize(local: &LocalRepository, state: &State, input: &[u8]) -> Result<Anchor, Error> {
    let temporary = format!("rgit-am-start-{}", unique_suffix());
    let name = temporary.as_bytes();
    if !local.git.mkdir(name)? {
        return Err(changed(name));
    }
    let dir = local.git.sub(name)?;
    let result = (|| {
        write(&dir, MAIL, input)?;
        write(&dir, STATE, &state.encode()?)?;
        write(&dir, APPLYING, b"")?;
        local.git.rename_noreplace(name, DIR)?;
        local
            .git
            .sync_component(crate::fsx::FsyncComponent::Reference)?;
        local.git.sub(DIR)
    })();
    if result.is_err() && local.git.sub(name).and_then(|anchor| anchor.id()).ok() == dir.id().ok() {
        let _ = dir.unlink(MAIL);
        let _ = dir.unlink(STATE);
        let _ = dir.unlink(APPLYING);
        let _ = local.git.rmdir(name);
    }
    result
}

fn write(root: &Anchor, name: &[u8], bytes: &[u8]) -> Result<(), Error> {
    let mut lock = if matches!(name, STATE | MAIL) {
        LockFile::private(root, name, crate::fsx::FsyncComponent::Reference)?
    } else {
        LockFile::acquire_at(root, name, crate::fsx::FsyncComponent::Reference)?
    };
    lock.write_all(bytes)?;
    lock.commit()
}

impl State {
    fn encode(&self) -> Result<Vec<u8>, Error> {
        let mut out = b"rgit am 2\n".to_vec();
        put_field(&mut out, &self.branch)?;
        put_field(&mut out, self.base.as_ref().map_or(&[], ObjectId::as_bytes))?;
        put_field(&mut out, self.tip.as_ref().map_or(&[], ObjectId::as_bytes))?;
        put_field(&mut out, &(self.position as u64).to_be_bytes())?;
        put_field(&mut out, &self.options.encode())?;
        match self.phase {
            Phase::Ready => out.push(b'r'),
            Phase::Stopped => out.push(b's'),
            Phase::Prepared(id) => {
                out.push(b'p');
                put_field(&mut out, id.as_bytes())?;
            }
            Phase::Aborting => out.push(b'a'),
            Phase::Skipping => out.push(b'k'),
        }
        Ok(out)
    }

    fn decode(input: &[u8], hash: crate::store::HashKind) -> Result<Self, Error> {
        let (mut rest, version) = match input.strip_prefix(b"rgit am 2\n") {
            Some(rest) => (rest, 2),
            None => (input.strip_prefix(b"rgit am 1\n").ok_or_else(invalid)?, 1),
        };
        let branch = field(&mut rest)?.to_vec();
        let id = |bytes: &[u8]| -> Result<Option<ObjectId>, Error> {
            if bytes.is_empty() {
                return Ok(None);
            }
            Ok(Some(rgit_kernel::oid::Oid::from_bytes(hash, bytes)?.into()))
        };
        let base = id(field(&mut rest)?)?;
        let tip = id(field(&mut rest)?)?;
        let position = usize::try_from(u64::from_be_bytes(
            field(&mut rest)?.try_into().map_err(|_| invalid())?,
        ))
        .map_err(|_| invalid())?;
        let options = if version == 2 {
            AmOptions::decode(field(&mut rest)?)?
        } else {
            AmOptions::default()
        };
        let phase = match rest {
            b"r" => Phase::Ready,
            b"s" => Phase::Stopped,
            b"a" => Phase::Aborting,
            b"k" => Phase::Skipping,
            [b'p', tail @ ..] => {
                let mut tail = tail;
                let oid = id(field(&mut tail)?)?.ok_or_else(invalid)?;
                if !tail.is_empty() {
                    return Err(invalid());
                }
                Phase::Prepared(oid)
            }
            _ => return Err(invalid()),
        };
        Ok(Self {
            branch,
            base,
            tip,
            position,
            phase,
            options,
        })
    }
}

fn invalid() -> Error {
    store_corrupt("Malformed rgit am state")
}

fn changed(path: &[u8]) -> Error {
    WorkflowError::ChangedPath(path.to_vec()).into()
}

/// Permit staging a manual resolution only during a stopped rgit mailbox.
pub(super) fn resolving(repo: &Repository, git: &Anchor) -> Result<bool, Error> {
    let Some(bytes) = read(git, b"rebase-apply/rgit-state", 4096)? else {
        return Ok(false);
    };
    Ok(State::decode(&bytes, repo.object_hash())?.phase == Phase::Stopped)
}
