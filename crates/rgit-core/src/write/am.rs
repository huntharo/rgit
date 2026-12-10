//! Mailbox replay with a durable pending commit and an independent checkout journal.

use crate::{
    Error, ObjectId, ObjectKind, Repository,
    fsx::Anchor,
    inspection::store_corrupt,
    patch_exchange::mail::{Mail, read_mbox},
};

use super::{
    ApplyTarget, CommitRequest, LockFile, RefAction, RefEdit, RefExpectation, RefLog, Signature,
    apply::{HeadUpdate, PatchPlan, field, put_field, recover},
    branch::{Head, LocalRepository, WorkflowError, read},
    hooks::{self, Hook, HookCall, HookRunner},
    object::{install_object, unique_suffix},
    switch::{Checkout, IndexSnapshot, Tree, indexed},
};

const DIR: &[u8] = b"rebase-apply";
const MAIL: &[u8] = b"rgit-mail";
const STATE: &[u8] = b"rgit-state";
const MESSAGE: &[u8] = b"final-commit";
const LIMIT: usize = 128 * 1024 * 1024;
const GUARD: &[u8] = b"rgit-apply-operation";

pub enum AmAction<'a> {
    Start(&'a [u8]),
    Continue,
    Skip,
    Abort,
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
}

struct Session<'a> {
    repo: &'a Repository,
    local: &'a LocalRepository,
    directory: Anchor,
    state: State,
    committer: &'a Signature,
    hooks: Option<&'a dyn HookRunner>,
}

impl Repository {
    pub fn am(&self, action: AmAction<'_>, committer: &Signature) -> Result<(), Error> {
        self.am_with_hooks(action, committer, None)
    }

    pub fn am_with_hooks(
        &self,
        action: AmAction<'_>,
        committer: &Signature,
        hooks: Option<&dyn HookRunner>,
    ) -> Result<(), Error> {
        let local = self.patch_repository()?;
        if self.inner.transport_reftable()?.is_some() {
            return Err(Error::UnsupportedCapability("am on reftable repositories"));
        }
        local.workdir()?;
        self.refuse_unsupported_commit_config()?;
        super::commit::validate_signature(committer)?;
        let guard = LockFile::acquire_at(&local.git, GUARD)?;
        let (directory, state, mail) = if let AmAction::Start(input) = action {
            local.preflight()?;
            if recover(&local)? {
                return Err(Error::UnsupportedCapability(
                    "recovered an earlier apply; retry am",
                ));
            }
            let mail = read_mbox(input)?;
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
            let state = State::decode(&bytes, local.hash())?;
            let mail = read(&directory, MAIL, LIMIT)?;
            let mail = match mail {
                Some(mail) => read_mbox(&mail)?,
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
        };
        session.current()?;
        guard.confirm_ownership()?;
        recover(&local)?;
        if matches!(action, AmAction::Abort) || session.state.phase == Phase::Aborting {
            return session.rollback(true);
        }
        if matches!(action, AmAction::Skip) || session.state.phase == Phase::Skipping {
            session.rollback(false)?;
        }
        if session.state.position > mail.len() {
            return Err(store_corrupt("Invalid am patch position"));
        }
        while let Some(message) = mail.get(session.state.position) {
            session.apply(mail.len(), message)?;
        }
        session.finish()
    }
}

impl Session<'_> {
    fn current(&self) -> Result<Option<ObjectId>, Error> {
        let head = self.local.head()?;
        let name = match &head {
            Head::Branch(name) => name.as_slice(),
            Head::Detached(_) => b"HEAD",
        };
        if name != self.state.branch {
            return Err(changed(b"HEAD"));
        }
        let tip = self.local.head_oid(&head)?.map(Into::into);
        let extra = match self.state.phase {
            Phase::Prepared(id) => Some(id),
            Phase::Aborting => self.state.base,
            Phase::Ready | Phase::Stopped | Phase::Skipping => self.state.tip,
        };
        if tip != self.state.tip && tip != extra {
            return Err(changed(b"HEAD"));
        }
        Ok(tip)
    }

    fn log(&self, message: &[u8]) -> RefLog {
        RefLog {
            committer: self.committer.clone(),
            message: message.to_vec(),
        }
    }

    fn apply(&mut self, total: usize, mail: &Mail) -> Result<(), Error> {
        let tip = self.current()?;
        let mut request = CommitRequest {
            author: mail.author.clone(),
            committer: self.committer.clone(),
            message: mail.message.clone(),
            allow_empty: false,
        };
        let before = self.local.tree(self.state.tip.map(ObjectId::oid))?;
        let mut stage = clean_stage(self.local)?;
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
                    Err(error) => {
                        self.state.phase = Phase::Stopped;
                        self.save()?;
                        return Err(error);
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
        if next == &before {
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
                for leaf in next.values() {
                    if let Some(data) = plan.blobs.get(&leaf.oid) {
                        if install_object(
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
        let stage = clean_stage(self.local)?;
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
        let retired = format!("rgit-am-finished-{}", unique_suffix());
        self.local.git.rename_noreplace(DIR, retired.as_bytes())?;
        self.local.git.sync()?;
        self.directory.unlink(MAIL)?;
        self.directory.unlink(STATE)?;
        if self.directory.lstat(MESSAGE)?.is_some() {
            self.directory.unlink(MESSAGE)?;
        }
        self.local.git.rmdir(retired.as_bytes())?;
        self.local.git.sync()
    }
}

fn clean_stage(local: &LocalRepository) -> Result<Tree, Error> {
    let snapshot = IndexSnapshot::read(&local.git)?;
    let stage = indexed(&snapshot.decode(local)?.entries)?;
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
        local.git.rename_noreplace(name, DIR)?;
        local.git.sync()?;
        local.git.sub(DIR)
    })();
    if result.is_err() && local.git.sub(name).and_then(|anchor| anchor.id()).ok() == dir.id().ok() {
        let _ = dir.unlink(MAIL);
        let _ = dir.unlink(STATE);
        let _ = local.git.rmdir(name);
    }
    result
}

fn write(root: &Anchor, name: &[u8], bytes: &[u8]) -> Result<(), Error> {
    let mut lock = LockFile::acquire_at(root, name)?;
    lock.write_all(bytes)?;
    lock.commit()
}

impl State {
    fn encode(&self) -> Result<Vec<u8>, Error> {
        let mut out = b"rgit am 1\n".to_vec();
        put_field(&mut out, &self.branch)?;
        put_field(&mut out, self.base.as_ref().map_or(&[], ObjectId::as_bytes))?;
        put_field(&mut out, self.tip.as_ref().map_or(&[], ObjectId::as_bytes))?;
        put_field(&mut out, &(self.position as u64).to_be_bytes())?;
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
        let mut rest = input.strip_prefix(b"rgit am 1\n").ok_or_else(invalid)?;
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
