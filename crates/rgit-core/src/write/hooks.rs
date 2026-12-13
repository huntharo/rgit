//! Hook effect descriptions. Core defines ordering and repository state, and
//! the CLI supplies the execution boundary.
use std::path::Path;

use super::{LockFile, branch::read};
use crate::{Error, ObjectId, Repository, fsx::Anchor};

#[derive(Clone, Copy)]
pub enum Hook {
    PreCommit,
    PreMergeCommit,
    PrepareCommitMsg,
    CommitMsg,
    PostCommit,
    PostCheckout,
    PostMerge,
    PostIndexChange,
    PreRebase,
    PostRewrite,
    ApplypatchMsg,
    PreApplypatch,
    PrePush,
    PreReceive,
    Update,
    PostReceive,
    ProcReceive,
    PostUpdate,
    PushToCheckout,
    ReferenceTransaction,
}

impl Hook {
    pub fn name(self) -> &'static str {
        match self {
            Self::PreCommit => "pre-commit",
            Self::PreMergeCommit => "pre-merge-commit",
            Self::PrepareCommitMsg => "prepare-commit-msg",
            Self::CommitMsg => "commit-msg",
            Self::PostCommit => "post-commit",
            Self::PostCheckout => "post-checkout",
            Self::PostMerge => "post-merge",
            Self::PostIndexChange => "post-index-change",
            Self::PreRebase => "pre-rebase",
            Self::PostRewrite => "post-rewrite",
            Self::ApplypatchMsg => "applypatch-msg",
            Self::PreApplypatch => "pre-applypatch",
            Self::PrePush => "pre-push",
            Self::PreReceive => "pre-receive",
            Self::Update => "update",
            Self::PostReceive => "post-receive",
            Self::ProcReceive => "proc-receive",
            Self::PostUpdate => "post-update",
            Self::PushToCheckout => "push-to-checkout",
            Self::ReferenceTransaction => "reference-transaction",
        }
    }
}

pub struct HookCall<'a> {
    pub args: &'a [&'a [u8]],
    pub input: &'a [u8],
    pub index: Option<&'a Path>,
    pub no_editor: bool,
}

impl<'a> HookCall<'a> {
    pub fn new(args: &'a [&'a [u8]]) -> Self {
        Self {
            args,
            input: &[],
            index: None,
            no_editor: false,
        }
    }
}

pub trait HookRunner {
    fn enabled(&self, hook: Hook) -> bool;
    fn run(&self, hook: Hook, call: HookCall<'_>) -> Result<u8, Error>;
}

pub(super) fn gate(runner: &dyn HookRunner, hook: Hook, call: HookCall<'_>) -> Result<(), Error> {
    if runner.enabled(hook) && runner.run(hook, call)? != 0 {
        return Err(Error::Other(
            format!("{} hook declined the operation", hook.name()).into(),
        ));
    }
    Ok(())
}

pub(super) fn write_message(root: &Anchor, name: &[u8], message: &[u8]) -> Result<(), Error> {
    let previous = root.lstat(name)?;
    let mut lock = LockFile::acquire_at(root, name)?;
    lock.write_all(message)?;
    lock.sync_content()?;
    if root.lstat(name)? != previous {
        return Err(Error::InvalidPath(name.to_vec()));
    }
    lock.publish_synced()
}

pub(super) fn read_message(root: &Anchor, name: &[u8]) -> Result<Vec<u8>, Error> {
    let raw = read(root, name, 8 * 1024 * 1024)?.ok_or(Error::UnsupportedCapability(
        "hook removed the commit message",
    ))?;
    if raw.contains(&0) {
        return Err(Error::UnsupportedCapability("hook message contains NUL"));
    }
    Ok(raw)
}

impl Repository {
    pub fn hook_head(&self) -> Result<ObjectId, Error> {
        Ok(self
            .inner
            .head_reference()?
            .1
            .map_or_else(|| ObjectId::null(self.object_hash()), Into::into))
    }
}

pub(super) fn message_path(repo: &Repository, name: &str) -> std::path::PathBuf {
    if repo
        .work_dir()
        .is_some_and(|root| repo.git_dir() == root.join(".git"))
    {
        std::path::Path::new(".git").join(name)
    } else {
        repo.git_dir().join(name)
    }
}
