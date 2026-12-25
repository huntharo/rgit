//! Publish the notes conflict image before exposing its partial commit and
//! destination. Resume validates the destination under its ref lock.

use std::{collections::BTreeMap, io::Write};

use crate::{
    Error, ObjectId, Repository,
    fsx::{Anchor, Kind},
    inspection::store_corrupt,
    log_show::Commit,
    reftable::{Change, Record, RefValue},
    store::read_optional,
    transport::quarantine::PrivateDir,
    write::{CommitRequest, LockFile, failpoint, init::remove_tree},
};

const WORKTREE: &[u8] = b"NOTES_MERGE_WORKTREE";
pub(crate) const PARTIAL: &[u8] = b"NOTES_MERGE_PARTIAL";
pub(crate) const DESTINATION: &[u8] = b"NOTES_MERGE_REF";
const RESULT: &[u8] = b"rgit-notes-merge-result";
pub(super) const GUARD: &[u8] = b"rgit-notes-merge";
const MAX_FILE: usize = 8 * 1024 * 1024;

#[derive(Default)]
struct State {
    partial: Option<ObjectId>,
    destination: Option<Vec<u8>>,
}

impl Repository {
    /// The state files are private, but two resolutions must not target
    /// the same shared notes ref. Check registrations under the common guard.
    pub(super) fn require_available_notes_destination(
        &self,
        common: &Anchor,
        name: &[u8],
    ) -> Result<(), Error> {
        let check = |selector: &[u8]| -> Result<(), Error> {
            if self.inner.symbolic_reference(selector, false)?.as_deref() == Some(name) {
                return Err(Error::UnsupportedCapability(
                    "a notes merge into this ref is already in progress",
                ));
            }
            Ok(())
        };
        check(b"main-worktree/NOTES_MERGE_REF")?;
        if common.lstat(b"worktrees")?.is_some() {
            for (id, kind) in common.read_dir(b"worktrees")? {
                if kind == Kind::Dir && !id.starts_with(b".rgit-wt-") {
                    check(&[b"worktrees/".as_slice(), &id, b"/", DESTINATION].concat())?;
                }
            }
        }
        Ok(())
    }

    pub(super) fn require_no_notes_merge(&self, git: &Anchor) -> Result<(), Error> {
        let state = self.read_notes_merge(git)?;
        if state.partial.is_some()
            || state.destination.is_some()
            || git.lstat(WORKTREE)?.is_some()
            || git.lstat(RESULT)?.is_some()
        {
            return Err(Error::UnsupportedCapability(
                "a notes merge is already in progress",
            ));
        }
        Ok(())
    }

    pub(super) fn start_notes_conflicts(
        &self,
        git: &Anchor,
        name: &[u8],
        partial: ObjectId,
        conflicts: BTreeMap<ObjectId, Vec<u8>>,
    ) -> Result<(), Error> {
        let directory = PrivateDir::new(git, ".rgit-notes-conflicts-").map_err(boxed)?;
        let root = directory.anchor().map_err(boxed)?;
        for (target, content) in conflicts {
            if content.len() > MAX_FILE {
                return Err(Error::UnsupportedCapability(
                    "notes conflict exceeds size limit",
                ));
            }
            let mut file = root.create_new(target.to_string().as_bytes(), 0o600)?;
            file.write_all(&content)?;
            crate::fsx::sync_file(&file, crate::fsx::FsyncComponent::Reference)?;
        }
        root.sync_component(crate::fsx::FsyncComponent::Reference)?;
        if let Some(stack) = self.inner.transport_reftable()? {
            let changes = [
                Change {
                    name: PARTIAL.to_vec(),
                    expected: None,
                    value: RefValue::Direct(partial.as_bytes().to_vec()),
                },
                Change {
                    name: DESTINATION.to_vec(),
                    expected: None,
                    value: RefValue::Symbolic(name.to_vec()),
                },
            ];
            stack
                .update_with(&changes, &[], || {
                    directory
                        .publish(WORKTREE)
                        .map_err(|error| crate::reftable::Error::Filesystem(boxed(error)))?;
                    failpoint("notes.merge-worktree-published")?;
                    Ok(())
                })
                .map_err(boxed)?;
        } else {
            let mut partial_lock =
                LockFile::acquire_at(git, PARTIAL, crate::fsx::FsyncComponent::Reference)?;
            let mut ref_lock =
                LockFile::acquire_at(git, DESTINATION, crate::fsx::FsyncComponent::Reference)?;
            if self.read_notes_merge(git)?.partial.is_some() || git.lstat(DESTINATION)?.is_some() {
                return Err(Error::UnsupportedCapability("notes merge state changed"));
            }
            partial_lock.write_all(format!("{partial}\n").as_bytes())?;
            partial_lock.sync_content()?;
            ref_lock.write_all(&[b"ref: ", name, b"\n"].concat())?;
            ref_lock.sync_content()?;
            directory.publish(WORKTREE).map_err(boxed)?;
            failpoint("notes.merge-worktree-published")?;
            partial_lock.publish_synced()?;
            ref_lock.publish_synced()?;
        }
        Ok(())
    }

    pub fn finish_notes_merge(&self, identities: Option<&CommitRequest>) -> Result<(), Error> {
        crate::without_replace_objects(|| {
            let git = self.git_dir_anchor()?;
            let common = self.common_anchor()?;
            let _guard = crate::write::Advisory::acquire(&common, GUARD)?;
            let state = self.read_notes_merge(&git)?;
            if let Some(identities) = identities {
                self.resolve_notes_merge(&git, &state, identities)?;
            } else if state.partial.is_none()
                && state.destination.is_none()
                && git.lstat(WORKTREE)?.is_none()
                && git.lstat(RESULT)?.is_none()
            {
                return Err(super::NoteConflict::NoMerge.into());
            }
            // Clean up the result marker last. A retry after the notes CAS
            // can recognize the published commit before discarding state.
            let clear_worktree = || -> Result<(), Error> {
                if git.lstat(WORKTREE)?.is_some() {
                    remove_tree(&git, WORKTREE)?;
                }
                Ok(())
            };
            if let Some(stack) = self.inner.transport_reftable()? {
                let mut changes = Vec::new();
                if let Some(partial) = state.partial {
                    changes.push(Change {
                        name: PARTIAL.to_vec(),
                        expected: Some(RefValue::Direct(partial.as_bytes().to_vec())),
                        value: RefValue::Deletion,
                    });
                }
                if let Some(name) = state.destination {
                    changes.push(Change {
                        name: DESTINATION.to_vec(),
                        expected: Some(RefValue::Symbolic(name)),
                        value: RefValue::Deletion,
                    });
                }
                if changes.is_empty() {
                    clear_worktree()?;
                } else {
                    stack
                        .update_with(&changes, &[], || {
                            clear_worktree().map_err(crate::reftable::Error::Filesystem)
                        })
                        .map_err(boxed)?;
                }
            } else {
                let partial_lock =
                    LockFile::acquire_at(&git, PARTIAL, crate::fsx::FsyncComponent::Reference)?;
                let ref_lock =
                    LockFile::acquire_at(&git, DESTINATION, crate::fsx::FsyncComponent::Reference)?;
                let observed = self.read_notes_merge(&git)?;
                if observed.partial != state.partial || observed.destination != state.destination {
                    return Err(Error::UnsupportedCapability("notes merge state changed"));
                }
                partial_lock.confirm_ownership()?;
                ref_lock.confirm_ownership()?;
                clear_worktree()?;
                if state.destination.is_some() {
                    git.unlink(DESTINATION)?;
                }
                if state.partial.is_some() {
                    git.unlink(PARTIAL)?;
                }
            }
            if git.lstat(RESULT)?.is_some() {
                git.unlink(RESULT)?;
            }
            git.sync_component(crate::fsx::FsyncComponent::Reference)
        })
    }

    fn resolve_notes_merge(
        &self,
        git: &Anchor,
        state: &State,
        identities: &CommitRequest,
    ) -> Result<(), Error> {
        let partial = state.partial.ok_or(Error::UnsupportedCapability(
            "no partial notes merge commit",
        ))?;
        let name = state
            .destination
            .as_deref()
            .ok_or(Error::UnsupportedCapability("no notes merge destination"))?;
        let name = self.notes_ref(Some(name))?;
        let mut db = crate::store::odb::ReadSession::new(self.inner.local_object_database()?);
        let object = db.read(partial.oid())?;
        if object.kind != crate::store::ObjectKind::Commit {
            return Err(store_corrupt("Invalid notes merge commit kind"));
        }
        let parsed = Commit::parse(&object.data, self.object_hash())?;
        let [expected, remote] = parsed.parents.as_slice() else {
            return Err(store_corrupt("Invalid notes merge parents"));
        };
        let tip = self.notes_tip(&name)?;
        let result = if let Some(result) = read_optional(git, RESULT, 66)? {
            let result = parse_oid(self, &result)?;
            let raw = db.read(result.oid())?;
            if raw.kind != crate::store::ObjectKind::Commit
                || Commit::parse(&raw.data, self.object_hash())?.parents != parsed.parents
            {
                return Err(store_corrupt("Invalid notes merge result"));
            }
            if tip == Some(result) {
                return Ok(());
            }
            result
        } else {
            if tip != Some(*expected) {
                return Err(Error::UnsupportedCapability(
                    "notes merge destination changed",
                ));
            }
            let mut tree = self.notes_tree_at(Some(partial))?;
            tree.head = Some(*expected);
            let conflicts = git.sub(WORKTREE)?;
            let mut remaining: usize = 64 * 1024 * 1024;
            for (filename, kind) in conflicts.read_dir(b"")? {
                if !matches!(kind, Kind::File { .. }) {
                    return Err(Error::InvalidPath(filename));
                }
                let target = parse_oid(self, &filename)?;
                let content = read_optional(&conflicts, &filename, MAX_FILE)?
                    .ok_or_else(|| store_corrupt("Notes merge resolution disappeared"))?;
                remaining =
                    remaining
                        .checked_sub(content.len())
                        .ok_or(Error::UnsupportedCapability(
                            "notes merge resolution exceeds size limit",
                        ))?;
                tree.set_content(self.object_hash(), target, content)?;
            }
            let result =
                self.write_notes_commit(&name, tree, Some(*remote), identities, parsed.message)?;
            let mut lock = LockFile::private(git, RESULT, crate::fsx::FsyncComponent::Reference)?;
            if git.lstat(RESULT)?.is_some() {
                return Err(Error::UnsupportedCapability("notes merge result changed"));
            }
            lock.write_all(format!("{result}\n").as_bytes())?;
            lock.sync_content()?;
            lock.publish_synced()?;
            result
        };
        self.publish_notes_ref(&name, Some(*expected), result, identities, b"notes merge")?;
        failpoint("notes.merge-ref-published")?;
        Ok(())
    }

    fn read_notes_merge(&self, git: &Anchor) -> Result<State, Error> {
        let mut state = State::default();
        if let Some(stack) = self.inner.transport_reftable()? {
            if let Some(table) = stack.snapshot().map_err(boxed)? {
                for entry in table.refs {
                    match (entry.key.as_slice(), entry.record) {
                        (
                            PARTIAL,
                            Record::Ref {
                                value: RefValue::Direct(bytes),
                                ..
                            },
                        ) => {
                            state.partial = Some(
                                crate::store::Oid::from_bytes(self.object_hash(), &bytes)?.into(),
                            );
                        }
                        (
                            DESTINATION,
                            Record::Ref {
                                value: RefValue::Symbolic(name),
                                ..
                            },
                        ) => {
                            state.destination = Some(name);
                        }
                        (
                            PARTIAL | DESTINATION,
                            Record::Ref {
                                value: RefValue::Deletion,
                                ..
                            },
                        ) => {}
                        (PARTIAL | DESTINATION, _) => {
                            return Err(store_corrupt("Invalid notes merge reftable entry"));
                        }
                        _ => {}
                    }
                }
            }
        } else {
            if let Some(bytes) = read_optional(git, PARTIAL, 66)? {
                state.partial = Some(parse_oid(self, &bytes)?);
            }
            if let Some(bytes) = read_optional(git, DESTINATION, 4096)? {
                state.destination = Some(
                    bytes
                        .strip_prefix(b"ref: ")
                        .ok_or_else(|| store_corrupt("Invalid notes merge symbolic destination"))?
                        .trim_ascii_end()
                        .to_vec(),
                );
            }
        }
        if state
            .destination
            .as_ref()
            .is_some_and(|name| !name.starts_with(b"refs/notes/"))
        {
            return Err(store_corrupt("Invalid notes merge destination"));
        }
        Ok(state)
    }
}

fn parse_oid(repo: &Repository, bytes: &[u8]) -> Result<ObjectId, Error> {
    let id = ObjectId::from_hex(bytes.strip_suffix(b"\n").unwrap_or(bytes))?;
    if id.kind() != repo.object_hash() || id.is_null() {
        return Err(store_corrupt("Invalid notes merge object ID"));
    }
    Ok(id)
}

fn boxed(error: impl std::error::Error + Send + Sync + 'static) -> Error {
    Error::Other(Box::new(error))
}
