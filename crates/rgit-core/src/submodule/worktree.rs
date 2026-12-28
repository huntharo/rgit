//! Observe a checked-out gitlink without changing it.
//!
//! Status and diff compare a gitlink with the submodule's checked-out commit
//! and, depending on the ignore setting, its tracked and untracked content.
//! The nested repository is opened through the superproject's held roots
//! with the same confinement as `submodule status`.
use crate::fsx::{Anchor, Kind};
use crate::store::config::Config;
use crate::{Error, ObjectId, Repository, StatusOptions, UntrackedMode};

use super::{GitModules, GitModulesSource, IgnoreSubmodules, open_child};

pub(crate) const MAX_NESTING: usize = 64;

/// The observable state of a populated submodule checkout.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct GitlinkWorktree {
    pub(crate) head: ObjectId,
    pub(crate) modified: bool,
    pub(crate) untracked: bool,
}

/// What the worktree holds at a gitlink path.
pub(crate) enum GitlinkObservation {
    /// The directory is absent: the gitlink was deleted from the worktree.
    Missing,
    /// An empty or unpopulated directory: Git treats it as unchanged.
    Unpopulated,
    Populated(GitlinkWorktree),
    /// A file or link replaced the directory.
    Replaced,
}

/// Per-call cache of module names and ignore settings.
pub(crate) struct GitlinkProbe<'a> {
    repo: &'a Repository,
    wt: Anchor,
    common: Anchor,
    modules: Option<GitModules>,
    depth: usize,
}

impl<'a> GitlinkProbe<'a> {
    pub(crate) fn new(repo: &'a Repository, depth: usize) -> Result<Self, Error> {
        if depth > MAX_NESTING {
            return Err(crate::store::Error::Limit("nested submodules").into());
        }
        Ok(Self {
            repo,
            wt: repo.worktree_anchor()?,
            common: repo.common_anchor()?,
            modules: None,
            depth,
        })
    }

    /// Checkout preflight shares the status scanner, but keeps the full
    /// configuration checks used by operations that change the repository.
    pub(crate) fn for_checkout(repo: &'a Repository, depth: usize) -> Result<Self, Error> {
        let mut probe = Self::new(repo, depth)?;
        probe.modules = Some(repo.gitmodules(GitModulesSource::Worktree)?);
        Ok(probe)
    }

    fn modules(&mut self) -> Result<&GitModules, Error> {
        if self.modules.is_none() {
            self.modules = Some(self.repo.gitlink_metadata(GitModulesSource::Worktree)?);
        }
        Ok(self.modules.get_or_insert_with(GitModules::default))
    }

    /// Resolve the effective ignore mode for one gitlink: an explicit option,
    /// then `submodule.<name>.ignore` in repository configuration, then the
    /// `.gitmodules` value, then `diff.ignoreSubmodules`, then `fallback`.
    pub(crate) fn ignore_for(
        &mut self,
        path: &[u8],
        explicit: Option<IgnoreSubmodules>,
        fallback: IgnoreSubmodules,
    ) -> Result<IgnoreSubmodules, Error> {
        if let Some(mode) = explicit {
            return Ok(mode);
        }
        let repo = self.repo;
        let name = self
            .modules()?
            .by_path(path)
            .map(|module| (module.name.clone(), module.ignore));
        if let Some((name, from_file)) = name {
            let configs = repo
                .inner
                .worktree_config()
                .into_iter()
                .chain(std::iter::once(repo.inner.config()));
            for config in configs {
                if let Some(value) = configured(config, Some(&name), b"ignore") {
                    return IgnoreSubmodules::parse(value);
                }
            }
            if let Some(mode) = from_file {
                return Ok(mode);
            }
        }
        if let Some(value) = repo.config_value("diff.ignoreSubmodules") {
            return IgnoreSubmodules::parse(value);
        }
        Ok(fallback)
    }

    /// Observe the checkout at `path`. With `Dirty` or `All` only the HEAD
    /// commit is read; the nested content is not scanned.
    pub(crate) fn observe(
        &mut self,
        path: &[u8],
        ignore: IgnoreSubmodules,
    ) -> Result<GitlinkObservation, Error> {
        match self.wt.lstat(path)?.map(|meta| meta.kind) {
            None => return Ok(GitlinkObservation::Missing),
            Some(Kind::Dir) => {}
            Some(_) => return Ok(GitlinkObservation::Replaced),
        }
        let Some(child) = open_child(&self.wt, &self.common, path)? else {
            return Ok(GitlinkObservation::Unpopulated);
        };
        let Some(head) = child.inner.head_id()? else {
            return Ok(GitlinkObservation::Unpopulated);
        };
        let mut state = GitlinkWorktree {
            head: head.into(),
            modified: false,
            untracked: false,
        };
        if ignore < IgnoreSubmodules::Dirty {
            let untracked = if ignore == IgnoreSubmodules::None {
                UntrackedMode::Normal
            } else {
                UntrackedMode::None
            };
            let report = child.status_report_at(
                StatusOptions {
                    untracked,
                    // Nested modules keep their own `ignore` settings: the
                    // parent's mode only decides how deeply this module is
                    // scanned (PWR-504, matching Git).
                    ignore_submodules: None,
                    ..StatusOptions::default()
                },
                self.depth + 1,
            )?;
            for row in &report.tracked {
                match row.submodule {
                    // Untracked and modified flags from nested submodules propagate
                    // independently so `S.MU` matches C Git when both are present.
                    Some(flags) => {
                        if flags.untracked {
                            state.untracked = true;
                        }
                        if flags.commit_changed
                            || flags.modified
                            || row.entry.index != b' '
                            || !flags.untracked
                        {
                            state.modified = true;
                        }
                    }
                    None => state.modified = true,
                }
            }
            state.untracked |= !report.untracked.is_empty();
        }
        Ok(GitlinkObservation::Populated(state))
    }
}

fn configured<'c>(config: &'c Config, name: Option<&[u8]>, key: &[u8]) -> Option<&'c [u8]> {
    config
        .get(b"submodule", name, key)
        .and_then(|entry| entry.value.as_deref())
}

/// The text Git diffs for a gitlink endpoint.
pub(crate) fn gitlink_text(id: ObjectId, dirty: bool) -> Vec<u8> {
    let mut text = format!("Subproject commit {id}").into_bytes();
    if dirty {
        text.extend_from_slice(b"-dirty");
    }
    text.push(b'\n');
    text
}
