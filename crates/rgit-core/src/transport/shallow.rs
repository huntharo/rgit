use std::{collections::BTreeSet, num::NonZeroU32};

use rgit_kernel::oid::Oid;

use crate::{
    GraphLimits, ObjectId, Repository,
    fsx::Anchor,
    write::{LockFile, failpoint},
};

use super::Error;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) enum Depth<'a> {
    #[default]
    Keep,
    Limit(NonZeroU32),
    Relative(NonZeroU32),
    Cut(ShallowCut<'a>),
    Complete,
}

/// Shallow selection by committer time and/or excluded named remote revisions.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ShallowCut<'a> {
    pub since: Option<i64>,
    pub exclude: &'a [&'a [u8]],
}

impl<'a> ShallowCut<'a> {
    pub(super) fn depth(self) -> Depth<'a> {
        if self.since.is_some() || !self.exclude.is_empty() {
            Depth::Cut(self)
        } else {
            Depth::Keep
        }
    }
}

pub(super) type Boundaries = BTreeSet<Oid>;

pub(super) fn read(repo: &Repository, common: &Anchor) -> Result<Boundaries, Error> {
    Ok(repo
        .history_boundaries(common, GraphLimits::default())?
        .into_iter()
        .map(ObjectId::oid)
        .collect())
}

pub(super) struct Change<'a> {
    common: &'a Anchor,
    lock: LockFile<'a>,
    action: Action,
}

enum Action {
    Keep,
    Replace,
    Remove,
}

impl<'a> Change<'a> {
    pub(super) fn stage(
        repo: &Repository,
        common: &'a Anchor,
        previous: &Boundaries,
        next: &Boundaries,
    ) -> Result<Self, Error> {
        let mut lock =
            LockFile::acquire_at(common, b"shallow", crate::fsx::FsyncComponent::Reference)?;
        if read(repo, common)? != *previous {
            return Err(Error::Protocol(
                "shallow boundaries changed during transfer",
            ));
        }
        let action = if previous == next {
            Action::Keep
        } else if next.is_empty() {
            Action::Remove
        } else {
            for id in next {
                lock.write_all(format!("{}\n", ObjectId::from(*id)).as_bytes())?;
            }
            lock.sync_content()?;
            Action::Replace
        };
        Ok(Self {
            common,
            lock,
            action,
        })
    }

    pub(super) fn publish(self) -> Result<(), Error> {
        self.lock.confirm_ownership()?;
        match self.action {
            Action::Keep => Ok(()),
            Action::Remove => {
                failpoint("transport.shallow-before-publish")?;
                self.common.unlink(b"shallow")?;
                self.common
                    .sync_component(crate::fsx::FsyncComponent::Reference)?;
                Ok(())
            }
            Action::Replace => {
                failpoint("transport.shallow-before-publish")?;
                Ok(self.lock.publish_synced()?)
            }
        }
    }
}
