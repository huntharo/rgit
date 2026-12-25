//! Recover index publication if a tracked-worktree commit published its ref first.

use super::{LockFile, branch::read, index::read_index_bytes};
use crate::{Error, ObjectId, Repository, fsx::Anchor};

pub(super) const GUARD: &[u8] = b"commit-all-operation.rgit";
pub(super) const JOURNAL: &[u8] = b"commit-all-index.rgit";
pub(super) const LIMIT: usize = 256 * 1024 * 1024;

pub(super) fn save(
    git: &Anchor,
    reference: &[u8],
    old: Option<ObjectId>,
    new: ObjectId,
    before: Option<&[u8]>,
    after: &[u8],
) -> Result<(), Error> {
    let old_len = before.map_or_else(|| "-".to_string(), |index| index.len().to_string());
    let old = old.unwrap_or_else(|| ObjectId::null(new.kind()));
    let header = [
        b"rgit commit -a v1\n".as_slice(),
        reference,
        format!("\n{old}\n{new}\n{old_len}\n").as_bytes(),
    ]
    .concat();
    if header.len() + before.map_or(0, <[u8]>::len) + after.len() > LIMIT {
        return Err(malformed());
    }
    let mut lock = LockFile::private(git, JOURNAL, crate::fsx::FsyncComponent::Index)?;
    if read(git, JOURNAL, LIMIT)?.is_some() {
        return Err(malformed());
    }
    lock.write_all(&header)?;
    lock.write_all(before.unwrap_or_default())?;
    lock.write_all(after)?;
    lock.commit()
}

pub(super) fn clear(git: &Anchor) -> Result<(), Error> {
    git.unlink(JOURNAL)?;
    git.sync_component(crate::fsx::FsyncComponent::Index)
}

impl Repository {
    /// Recover an interrupted commit and report whether the commit had published.
    pub fn recover_commit_all(&self) -> Result<bool, Error> {
        let _fsync = self.enter_fsync_policy()?;
        let git = self.git_dir_anchor()?;
        if read(&git, JOURNAL, LIMIT)?.is_none() {
            return Ok(false);
        }
        let guard = crate::write::Advisory::acquire(&git, GUARD)?;
        let Some(data) = read(&git, JOURNAL, LIMIT)? else {
            return Ok(false);
        };
        let mut parts = data.splitn(6, |&byte| byte == b'\n');
        if parts.next() != Some(b"rgit commit -a v1".as_slice()) {
            return Err(malformed());
        }
        let reference = parts.next().ok_or_else(malformed)?;
        let old = ObjectId::from_hex(parts.next().ok_or_else(malformed)?)?;
        let new = ObjectId::from_hex(parts.next().ok_or_else(malformed)?)?;
        if old.kind() != self.object_hash() || new.kind() != self.object_hash() || new.is_null() {
            return Err(malformed());
        }
        let length = parts.next().ok_or_else(malformed)?;
        let indices = parts.next().ok_or_else(malformed)?;
        let (before, after) = if length == b"-" {
            (None, indices)
        } else {
            let count = std::str::from_utf8(length)
                .map_err(|_| malformed())?
                .parse::<usize>()
                .map_err(|_| malformed())?;
            let (before, after) = indices.split_at_checked(count).ok_or_else(malformed)?;
            (Some(before), after)
        };
        self.decode_index(after, std::time::UNIX_EPOCH)?;
        let mut index = LockFile::acquire_at(&git, b"index", crate::fsx::FsyncComponent::Index)?;
        let current = read_index_bytes(&git)?.map(|(data, _)| data);
        let actual = self
            .inner
            .exact_ref_id(reference)?
            .map_or_else(|| ObjectId::null(self.object_hash()), Into::into);
        if current.as_deref() != before && current.as_deref() != Some(after) {
            return Err(Error::UnsupportedCapability(
                "index changed during commit -a recovery",
            ));
        }
        if actual != old && actual != new {
            return Err(Error::UnsupportedCapability(
                "branch changed during commit -a recovery",
            ));
        }
        guard.confirm_ownership()?;
        if actual == new && current.as_deref() != Some(after) {
            index.write_all(after)?;
            index.commit()?;
        }
        clear(&git)?;
        Ok(actual == new)
    }
}

fn malformed() -> Error {
    Error::UnsupportedCapability("invalid commit -a index journal")
}
