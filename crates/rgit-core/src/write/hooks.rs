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
    if let Some(meta) = &previous
        && !matches!(meta.kind, crate::fsx::Kind::File { .. })
    {
        return Err(Error::InvalidPath(name.to_vec()));
    }
    let mut lock = LockFile::acquire_at(root, name, crate::fsx::FsyncComponent::Index)?;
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

#[cfg(test)]
mod boundary_policy_matrix_audit {
    use super::*;
    use std::cell::Cell;

    #[test]
    fn hook_gate_calls_only_enabled_runners_and_propagates_failure() {
        struct Runner {
            enabled: bool,
            status: Option<u8>,
            calls: Cell<usize>,
        }
        impl HookRunner for Runner {
            fn enabled(&self, _: Hook) -> bool {
                self.enabled
            }
            fn run(&self, _: Hook, _: HookCall<'_>) -> Result<u8, Error> {
                self.calls.set(self.calls.get() + 1);
                self.status.ok_or(Error::Injected("runner"))
            }
        }
        for enabled in [false, true] {
            for status in [None, Some(0), Some(1), Some(255)] {
                let runner = Runner {
                    enabled,
                    status,
                    calls: Cell::new(0),
                };
                let result = gate(&runner, Hook::PreCommit, HookCall::new(&[]));
                assert_eq!(runner.calls.get(), usize::from(enabled));
                match (enabled, status) {
                    (false, _) | (true, Some(0)) => assert!(result.is_ok()),
                    (true, None) => assert!(matches!(result, Err(Error::Injected("runner")))),
                    (true, Some(1..)) => assert!(matches!(result, Err(Error::Other(_)))),
                }
            }
        }
    }

    #[test]
    fn hook_messages_require_regular_nul_free_content() -> Result<(), Error> {
        const NAME: &[u8] = b"COMMIT_EDITMSG";
        let dir = tempfile::tempdir()?;
        let root = Anchor::open(dir.path(), crate::fsx::Root::GitDir)?;
        assert!(matches!(
            read_message(&root, NAME),
            Err(Error::UnsupportedCapability(
                "hook removed the commit message"
            ))
        ));
        write_message(&root, NAME, b"message")?;
        assert_eq!(read_message(&root, NAME)?, b"message");
        let path = dir.path().join("COMMIT_EDITMSG");
        for bytes in [b"\0msg".as_slice(), b"m\0sg", b"msg\0"] {
            std::fs::write(&path, bytes)?;
            assert!(matches!(
                read_message(&root, NAME),
                Err(Error::UnsupportedCapability("hook message contains NUL"))
            ));
        }
        Ok(())
    }

    #[test]
    fn special_message_leaves_are_refused_before_locking() -> Result<(), Error> {
        let dir = tempfile::tempdir()?;
        let root = Anchor::open(dir.path(), crate::fsx::Root::GitDir)?;
        let leaf = dir.path().join("message");
        let lock = dir.path().join("message.lock");
        // A contested lock would report Locked if preflight ran too late.
        std::fs::write(&lock, b"other")?;
        let check = || -> Result<(), Error> {
            assert!(
                matches!(write_message(&root, b"message", b"new"), Err(Error::InvalidPath(path)) if path == b"message")
            );
            assert_eq!(std::fs::read(&lock)?, b"other");
            Ok(())
        };
        std::fs::create_dir(&leaf)?;
        check()?;
        #[cfg(unix)]
        {
            std::fs::remove_dir(&leaf)?;
            std::os::unix::fs::symlink("message.lock", &leaf)?;
            check()?;
            std::fs::remove_file(&leaf)?;
            assert!(
                std::process::Command::new("mkfifo")
                    .arg(&leaf)
                    .status()?
                    .success()
            );
            check()?;
        }
        Ok(())
    }
}
