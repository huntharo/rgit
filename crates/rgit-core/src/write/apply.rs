//! Preflight unified diffs, then publish their worktree and index transition.

use std::{
    collections::{BTreeMap, BTreeSet},
    io::Read,
};

use rgit_kernel::{
    merge::{self, BlobPlan, EntryPlan, MergeLabels, Stages},
    oid::{HashKind, Oid},
};

use super::{
    LockFile, RefAction, RefEdit, RefExpectation, RefLog,
    branch::{LocalRepository, WorkflowError, boxed, parents, read},
    object::{check_object_store, hash_object},
    switch::{
        Checkout, Images, IndexSnapshot, Leaf, Projection, Tree, encode_index, entry, indexed,
        tree_index, validate_names,
    },
};
use crate::{
    Error, ObjectId, ObjectKind, Repository,
    filter::{self, Direction},
    fsx::{Anchor, Kind},
    inspection::{store_corrupt, validate_path},
    patch_exchange::FilePatch,
};

const STATE: &[u8] = b"rgit-apply";
const PRIVATE_HEADER: &[u8] = b"rgit apply 2\n";
const GUARD: &[u8] = b"rgit-apply-operation";
const INDEX_LIMIT: usize = 512 * 1024 * 1024;
const DATA_LIMIT: usize = 128 * 1024 * 1024;
pub(super) const JOURNAL_LIMIT: usize = INDEX_LIMIT * 2 + DATA_LIMIT;

#[derive(Clone, Copy)]
pub enum ApplyTarget {
    Worktree,
    /// Apply to the worktree, recording new paths as intent-to-add.
    Intent,
    Index,
    Both,
}

/// The result of [`Repository::apply_three_way`].
#[derive(Debug, PartialEq, Eq)]
pub enum ThreeWayApply {
    /// An interrupted apply was completed instead; the patch was not read.
    Recovered,
    /// The merge was published (or, with `check`, only planned). Conflicted
    /// paths hold unmerged stages; `modes` follows the input file order.
    Merged {
        conflicts: Vec<Vec<u8>>,
        modes: Vec<PatchMode>,
    },
}

/// How `apply --3way` combined one file patch.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PatchMode {
    /// Merged with the preimage blob named on its `index` line.
    Merged,
    /// A new file applied directly.
    Direct,
    /// The preimage blob is missing (or the patch has no `index` line);
    /// applied directly to the index content.
    MissingBlob,
}

pub(super) struct PatchPlan {
    pub(super) before: Tree,
    pub(super) after: Tree,
    pub(super) index: Option<(Option<Vec<u8>>, Vec<u8>)>,
    pub(super) staged: Tree,
    pub(super) blobs: BTreeMap<Oid, Vec<u8>>,
    pub(super) private_images: bool,
}

pub(super) struct HeadUpdate<'a> {
    pub(super) repo: &'a Repository,
    pub(super) old: Option<ObjectId>,
    pub(super) action: RefAction,
    pub(super) log: &'a RefLog,
    pub(super) branch: &'a [u8],
}

impl Repository {
    pub fn interactive_patch(
        &self,
        source: crate::DiffSource<'_>,
        paths: &[Vec<u8>],
        target: ApplyTarget,
        reverse: bool,
        input: &mut impl std::io::BufRead,
        output: &mut impl std::io::Write,
    ) -> Result<(), Error> {
        let _fsync = self.enter_fsync_policy()?;
        if self.recover_apply()? {
            return Ok(());
        }
        let report = self.interactive_patch_report(source, paths)?;
        if report.raw.iter().any(|row| {
            row.old
                .iter()
                .chain(&row.new)
                .any(|entry| !matches!(entry.mode, 0o100644 | 0o100755))
        }) {
            return Err(Error::UnsupportedCapability(
                "interactive patches require regular files",
            ));
        }
        if report.raw.is_empty() {
            writeln!(output, "No changes.")?;
            return Ok(());
        }
        let patches = crate::patch_exchange::parse(&report.diff.patch, 1, reverse)?;
        let patches = crate::patch_exchange::select(patches, input, output)?;
        if patches.is_empty() {
            return Ok(());
        }
        let expected = report
            .raw
            .into_iter()
            .map(|row| {
                let endpoint = if reverse { row.new } else { row.old };
                (
                    row.path,
                    endpoint.map(|entry| Leaf {
                        oid: entry.id.oid(),
                        mode: entry.mode,
                    }),
                )
            })
            .collect::<BTreeMap<_, _>>();
        let local = self.patch_repository()?;
        local.preflight()?;
        let guard = crate::write::Advisory::acquire(&local.git, GUARD)?;
        if read(&local.git, STATE, JOURNAL_LIMIT)?.is_some() {
            return Err(changed(STATE));
        }
        let plan = PatchPlan::prepare_expected(&local, &patches, target, Some(&expected), None)?;
        guard.confirm_ownership()?;
        plan.publish(&local, None)
    }

    pub fn apply_patches(
        &self,
        patches: &[FilePatch],
        target: ApplyTarget,
        check: bool,
    ) -> Result<(), Error> {
        self.apply_with_rejects(patches, target, check, false)
            .map(drop)
    }

    /// Rejected text hunks and the edited worktree share one recovery journal.
    pub fn apply_with_rejects(
        &self,
        patches: &[FilePatch],
        target: ApplyTarget,
        check: bool,
        reject: bool,
    ) -> Result<Vec<Vec<u8>>, Error> {
        let _fsync = self.enter_fsync_policy()?;
        let local = self.patch_repository()?;
        local.preflight()?;
        let mut rejected = BTreeMap::new();
        if check {
            if read(&local.git, STATE, JOURNAL_LIMIT)?.is_some() {
                return Err(Error::UnsupportedCapability(
                    "interrupted apply; run apply to recover",
                ));
            }
            let _ = PatchPlan::prepare(&local, patches, target)?;
            return Ok(Vec::new());
        }
        let guard = crate::write::Advisory::acquire(&local.git, GUARD)?;
        if recover(&local)? {
            return Ok(Vec::new());
        }
        let plan = PatchPlan::prepare_expected(
            &local,
            patches,
            target,
            None,
            reject.then_some(&mut rejected),
        )?;
        guard.confirm_ownership()?;
        plan.publish(&local, None)?;
        Ok(rejected.into_keys().collect())
    }

    /// Encode an independent stage-zero index, without evaluating the hunks
    /// against the worktree. Only metadata-only patches may borrow an index ID.
    pub fn patch_ancestor_index(&self, patches: &[FilePatch]) -> Result<Vec<u8>, Error> {
        let local = self.patch_repository()?;
        let db = local.store.object_database()?;
        let mut session = crate::store::odb::ReadSession::new(&db);
        let mut loose = crate::store::odb::LoosePrefixes::default();
        let mut current = None;
        let mut verified = BTreeSet::new();
        let mut base = Tree::new();
        for patch in patches {
            let Some(path) = &patch.old else { continue };
            let mode = patch.old_mode.unwrap_or(0o100644);
            let oid = if let Some((old, _)) = &patch.ids {
                if !(4..=local.hash().byte_len() * 2).contains(&old.len()) {
                    return Err(Error::UnsupportedCapability(
                        "invalid patch preimage ID length",
                    ));
                }
                session.resolve_prefix_cached(old, &mut loose)?
            } else if patch.metadata_only() {
                if current.is_none() {
                    let snapshot = IndexSnapshot::read(&local.git)?;
                    current = Some(indexed(&snapshot.decode(&local)?.entries)?);
                }
                current
                    .as_ref()
                    .and_then(|tree| tree.get(path))
                    .map(|entry| entry.oid)
            } else {
                None
            }
            .ok_or(Error::UnsupportedCapability(
                "missing patch preimage blob for fake ancestor",
            ))?;
            if verified.insert(oid) && session.read(oid)?.kind != crate::store::ObjectKind::Blob {
                return Err(Error::UnsupportedCapability("non-blob patch preimage"));
            }
            if base.insert(path.clone(), Leaf { oid, mode }).is_some() {
                return Err(crate::patch_exchange::mismatch(path));
            }
        }
        validate_names(&local, base.keys().map(Vec::as_slice))?;
        tree_index(&local, None, &base)
    }

    /// `apply --3way`: rebuild each preimage from the blob its `index` line
    /// names, apply the patch to it, and merge that result into the index
    /// (`cached`) or into the index and worktree. Conflicts leave stages 1-3
    /// and `merge.conflictStyle` markers. Like C Git, a file whose preimage
    /// blob is missing falls back to direct application, and every modified
    /// path must already be in the index. Nothing is written before the whole
    /// patch has been planned.
    pub fn apply_three_way(
        &self,
        patches: &[FilePatch],
        cached: bool,
        check: bool,
    ) -> Result<ThreeWayApply, Error> {
        let _fsync = self.enter_fsync_policy()?;
        let local = self.patch_repository()?;
        local.preflight()?;
        let guard = if check {
            if read(&local.git, STATE, JOURNAL_LIMIT)?.is_some() {
                return Err(Error::UnsupportedCapability(
                    "interrupted apply; run apply to recover",
                ));
            }
            None
        } else {
            let guard = crate::write::Advisory::acquire(&local.git, GUARD)?;
            if recover(&local)? {
                return Ok(ThreeWayApply::Recovered);
            }
            Some(guard)
        };
        if !cached {
            local.workdir()?;
        }
        let snapshot = IndexSnapshot::read(&local.git)?;
        // An unmerged index is refused here, before any object is written.
        let ours = indexed(&snapshot.decode(&local)?.entries)?;
        let paths: BTreeSet<_> = patches
            .iter()
            .flat_map(|p| p.old.iter().chain(p.new.iter()))
            .cloned()
            .collect();
        validate_names(&local, paths.iter().map(Vec::as_slice))?;
        let merged = three_way(
            self,
            &local,
            patches,
            &ours,
            MergeLabels {
                ours: b"ours",
                base: b"base",
                theirs: b"theirs",
            },
            cached,
            true,
        )?;
        snapshot.confirm(&local.git)?;
        let outcome = ThreeWayApply::Merged {
            conflicts: merged.conflicts,
            modes: merged.modes,
        };
        let Some(guard) = guard else {
            return Ok(outcome);
        };
        super::failpoint("apply.three-way-planned")?;
        guard.confirm_ownership()?;
        merged.plan.publish(&local, None)?;
        Ok(outcome)
    }

    /// Resume a journal without reading another patch. Returns whether there
    /// was an interrupted operation.
    pub fn recover_apply(&self) -> Result<bool, Error> {
        let _fsync = self.enter_fsync_policy()?;
        let local = self.patch_repository()?;
        local.preflight()?;
        if read(&local.git, STATE, JOURNAL_LIMIT)?.is_none() {
            return Ok(false);
        }
        let guard = crate::write::Advisory::acquire(&local.git, GUARD)?;
        guard.confirm_ownership()?;
        recover(&local)
    }

    pub(super) fn patch_repository(&self) -> Result<LocalRepository, Error> {
        let local = LocalRepository::from_store(crate::store::Repository::discover_transport(
            self.work_dir().unwrap_or(self.git_dir()),
        )?)?;
        for (ours, reopened) in [
            (self.git_dir_anchor()?, &local.git),
            (self.common_anchor()?, &local.common),
        ] {
            if ours.id()? != reopened.id()? {
                return Err(Error::UnsupportedCapability("repository roots changed"));
            }
        }
        if self.work_dir().is_some() && self.worktree_anchor()?.id()? != local.workdir()?.id()? {
            return Err(Error::UnsupportedCapability("repository worktree changed"));
        }
        check_object_store(&local.common)?;
        Ok(local)
    }
}

impl PatchPlan {
    pub(super) fn prepare(
        local: &LocalRepository,
        patches: &[FilePatch],
        target: ApplyTarget,
    ) -> Result<Self, Error> {
        Self::prepare_expected(local, patches, target, None, None)
    }

    fn prepare_expected(
        local: &LocalRepository,
        patches: &[FilePatch],
        target: ApplyTarget,
        expected: Option<&BTreeMap<Vec<u8>, Option<Leaf>>>,
        mut rejected: Option<&mut BTreeMap<Vec<u8>, Vec<u8>>>,
    ) -> Result<Self, Error> {
        let hash = local.hash();
        let worktree = if matches!(target, ApplyTarget::Index) {
            None
        } else {
            Some(local.workdir()?)
        };
        let snapshot = IndexSnapshot::read(&local.git)?;
        let index_bytes = read(&local.git, b"index", INDEX_LIMIT)?;
        snapshot.confirm(&local.git)?;
        let mut decoded = snapshot.decode(local)?;
        let mut intents = BTreeSet::new();
        let interactive_index = expected.is_some() && matches!(target, ApplyTarget::Index);
        if matches!(target, ApplyTarget::Intent) || interactive_index {
            for entry in &mut decoded.entries {
                if entry.intent_to_add {
                    intents.insert(entry.path.clone());
                    entry.intent_to_add = false;
                }
            }
        }
        let mut staged = super::switch::indexed_gitlinks(&decoded.entries, false)?;
        let paths: BTreeSet<_> = patches
            .iter()
            .flat_map(|p| p.old.iter().chain(p.new.iter()))
            .cloned()
            .collect();
        // The interactive diff treats intent-to-add as absent. Only replace
        // placeholders for selected paths, preserving all other intent bits.
        if interactive_index {
            for path in &paths {
                if intents.remove(path) {
                    staged.remove(path);
                }
            }
        }
        validate_names(local, paths.iter().map(Vec::as_slice))?;
        let db = local.store.object_database()?;
        let rules = worktree
            .map(|wt| Projection::read(local, wt, &staged, &staged, &paths, (&db, None), false))
            .transpose()?;
        let mut session = crate::store::odb::ReadSession::new(&db);
        let mut private_images = rules.as_ref().is_some_and(Projection::has_filters);
        let mut blobs = BTreeMap::new();
        let mut source = Tree::new();
        let mut before_worktree = Tree::new();
        let mut bytes = 0usize;
        for path in &paths {
            let leaf = match (worktree, &rules) {
                _ if staged.get(path).is_some_and(|leaf| leaf.mode == 0o160000) => {
                    staged.get(path).copied()
                }
                (Some(wt), Some(rules)) => {
                    if let Some((leaf, raw)) = read_image(wt, path, hash)? {
                        before_worktree.insert(path.clone(), leaf);
                        let data = if leaf.mode == 0o120000 {
                            raw.clone()
                        } else {
                            let conversion = rules.for_path(path)?;
                            let data = filter::clean(
                                &local.store,
                                conversion.filter.as_ref(),
                                path,
                                &raw,
                            )?;
                            let index = staged.get(path).filter(|index| index.mode != 0o120000);
                            let matches_blob = data.is_none() && index == Some(&leaf);
                            conversion.builtin.clean_tracked(
                                data.unwrap_or_else(|| raw.clone()),
                                matches_blob,
                                || match index {
                                    Some(index) => Ok(crate::conversion::index_preserves_crlf(
                                        &session.read(index.oid)?.data,
                                    )),
                                    None => Ok(false),
                                },
                            )?
                        };
                        let oid = super::hash_object(hash, ObjectKind::Blob, &data)?.oid();
                        put_blob(&mut blobs, &mut bytes, leaf.oid, raw)?;
                        put_blob(&mut blobs, &mut bytes, oid, data)?;
                        Some(Leaf { oid, ..leaf })
                    } else {
                        None
                    }
                }
                _ => staged.get(path).copied(),
            };
            if matches!(target, ApplyTarget::Both) && leaf.as_ref() != staged.get(path) {
                return Err(changed(path));
            }
            if expected.is_some_and(|expected| expected.get(path) != Some(&leaf)) {
                return Err(changed(path));
            }
            if let Some(leaf) = leaf {
                source.insert(path.clone(), leaf);
            }
        }

        let mut after = source.clone();
        // Renames within one diff can form cycles. Displace an occupied
        // destination only when a later move will consume that preimage.
        // Ordinary edits still read the previous hunk's result.
        let rename = |p: &FilePatch| p.old.is_some() && p.new.is_some() && p.old != p.new;
        let mut pending: BTreeSet<_> = patches
            .iter()
            .filter(|p| rename(p))
            .filter_map(|p| p.old.as_ref())
            .collect();
        let mut displaced = Tree::new();
        for patch in patches {
            let old = patch
                .old
                .as_ref()
                .map(|path| {
                    if rename(patch) {
                        pending.remove(path);
                        if let Some(leaf) = displaced.remove(path) {
                            return Ok(leaf);
                        }
                    }
                    after.remove(path).ok_or_else(|| changed(path))
                })
                .transpose()?;
            if rename(patch)
                && let Some(to) = &patch.new
                && let Some(leaf) = after.remove(to)
                && (!pending.contains(to) || displaced.insert(to.clone(), leaf).is_some())
            {
                return Err(crate::patch_exchange::mismatch(to));
            }
            if let Some(old) = old
                && patch.old_mode.is_some_and(|mode| old.mode != mode)
            {
                return Err(changed(patch.old.as_deref().unwrap_or_default()));
            }
            let name = patch
                .new
                .as_deref()
                .or(patch.old.as_deref())
                .ok_or_else(|| store_corrupt("Patch has no path"))?;
            // A gitlink hunk edits the synthetic Subproject line. Neither
            // commit lives in this database and neither is a file image.
            if old.is_some_and(|leaf| leaf.mode == 0o160000) || patch.new_mode == Some(0o160000) {
                if old.is_some_and(|leaf| leaf.mode != 0o160000)
                    || patch.new_mode.is_some_and(|mode| mode != 0o160000)
                    || matches!(target, ApplyTarget::Intent)
                {
                    return Err(Error::UnsupportedCapability("gitlink patch type change"));
                }
                let id = old.map_or(ObjectId::null(hash), |leaf| leaf.oid.into());
                let input = if old.is_some() {
                    format!("Subproject commit {id}\n")
                } else {
                    String::new()
                };
                let data = patch.edit_blob(input.as_bytes(), name, id)?;
                if let Some(path) = &patch.new {
                    let hex = data
                        .strip_prefix(b"Subproject commit ")
                        .and_then(|s| s.strip_suffix(b"\n"))
                        .ok_or_else(|| changed(name))?;
                    let next = ObjectId::from_hex(hex)?;
                    if next.kind() != hash || next.is_null() || after.contains_key(path) {
                        return Err(changed(name));
                    }
                    after.insert(
                        path.clone(),
                        Leaf {
                            oid: next.oid(),
                            mode: 0o160000,
                        },
                    );
                } else if !data.is_empty() {
                    return Err(changed(name));
                }
                continue;
            }
            if let Some(leaf) = old
                && let std::collections::btree_map::Entry::Vacant(slot) = blobs.entry(leaf.oid)
            {
                let object = session.read(leaf.oid)?;
                if object.kind != crate::store::ObjectKind::Blob {
                    return Err(Error::UnexpectedKind {
                        expected: ObjectKind::Blob,
                        actual: object.kind.into(),
                    });
                }
                bytes = add_size(bytes, object.data.len())?;
                slot.insert(object.data);
            }
            let input = old
                .and_then(|leaf| blobs.get(&leaf.oid))
                .map_or(&[][..], Vec::as_slice);
            let old_id = old.map_or(ObjectId::null(hash), |leaf| leaf.oid.into());
            let data = if let Some(rejects) = rejected.as_deref_mut() {
                let mut body = Vec::new();
                let data = patch.edit_rejecting(input, name, old_id, &mut body)?;
                if !body.is_empty() {
                    if patch.old != patch.new {
                        return Err(Error::UnsupportedCapability(
                            "rejects for file creation, removal or rename",
                        ));
                    }
                    let sidecar = [name, b".rej"].concat();
                    validate_path(&sidecar)?;
                    if paths.contains(&sidecar)
                        || staged.contains_key(&sidecar)
                        || rejects.insert(sidecar, body).is_some()
                    {
                        return Err(changed(name));
                    }
                }
                data
            } else {
                patch.edit_blob(input, name, old_id)?
            };
            if let Some(path) = &patch.new {
                if after.contains_key(path) {
                    return Err(changed(path));
                }
                let mode = patch
                    .new_mode
                    .or(old.map(|leaf| leaf.mode))
                    .unwrap_or(0o100644);
                if mode == 0o120000 && (data.is_empty() || data.contains(&0) || data.len() > 1023) {
                    return Err(Error::UnsupportedCapability(
                        "invalid symbolic link patch payload",
                    ));
                }
                let id = super::hash_object(hash, ObjectKind::Blob, &data)?.oid();
                after.insert(path.clone(), Leaf { oid: id, mode });
                put_blob(&mut blobs, &mut bytes, id, data)?;
            } else if !data.is_empty() {
                return Err(changed(name));
            }
        }
        if let Some((path, _)) = displaced.first_key_value() {
            return Err(changed(path));
        }
        let mut index_tree = staged.clone();
        for path in &paths {
            index_tree.remove(path);
        }
        index_tree.extend(after.iter().map(|(path, leaf)| (path.clone(), *leaf)));
        let partial = rejected.as_ref().is_some_and(|files| !files.is_empty());
        let index = if matches!(target, ApplyTarget::Worktree) {
            None
        } else if partial {
            // Git discards the whole index transaction on any reject. Keep
            // the original image as a CAS guard across checkout and replay.
            index_bytes
                .as_ref()
                .map(|bytes| (Some(bytes.clone()), bytes.clone()))
        } else if matches!(target, ApplyTarget::Intent) || !intents.is_empty() {
            let intent_only = matches!(target, ApplyTarget::Intent);
            // Only creations get an empty-blob placeholder. Existing tracked
            // files retain their original index contents, even when edited.
            let empty = hash_object(hash, ObjectKind::Blob, b"")?.oid();
            for (path, leaf) in &after {
                if intent_only && !source.contains_key(path) && !staged.contains_key(path) {
                    staged.insert(
                        path.clone(),
                        Leaf {
                            oid: empty,
                            mode: leaf.mode,
                        },
                    );
                    intents.insert(path.clone());
                }
            }
            let result = if intent_only {
                put_blob(&mut blobs, &mut bytes, empty, Vec::new())?;
                &staged
            } else {
                &index_tree
            };
            validate_names(local, result.keys().map(Vec::as_slice))?;
            let entries = result
                .iter()
                .map(|(path, leaf)| {
                    let mut row = entry(path, *leaf);
                    row.intent_to_add = intents.contains(path);
                    row
                })
                .collect::<Vec<_>>();
            let version = local.index_version(index_bytes.as_deref())?;
            Some((index_bytes.clone(), encode_index(hash, version, &entries)?))
        } else {
            validate_names(local, index_tree.keys().map(Vec::as_slice))?;
            Some((
                index_bytes.clone(),
                tree_index(local, index_bytes.as_deref(), &index_tree)?,
            ))
        };
        let (before, mut after) = if let Some(wt) = worktree {
            let rules = Projection::read(
                local,
                wt,
                &staged,
                &index_tree,
                &paths,
                (&db, Some(&blobs)),
                true,
            )?;
            private_images |= rules.has_filters();
            let mut projected = Tree::new();
            for (path, leaf) in after {
                if leaf.mode == 0o160000 {
                    continue;
                }
                if source.get(&path) == Some(&leaf)
                    && let Some(&raw) = before_worktree.get(&path)
                {
                    projected.insert(path, raw);
                    continue;
                }
                let canonical = blobs.get(&leaf.oid).ok_or_else(|| changed(&path))?.clone();
                let data = if leaf.mode == 0o120000 {
                    canonical
                } else {
                    let rule = rules.for_path(&path)?;
                    let physical = rule.builtin.checkout(canonical)?;
                    let output = filter::convert(
                        &local.store,
                        rule.filter.as_ref(),
                        Direction::Smudge,
                        &path,
                        &physical,
                    )?;
                    output.unwrap_or(physical)
                };
                let oid = super::hash_object(hash, ObjectKind::Blob, &data)?.oid();
                projected.insert(path, Leaf { oid, ..leaf });
                put_blob(&mut blobs, &mut bytes, oid, data)?;
            }
            (before_worktree, projected)
        } else {
            (Tree::new(), Tree::new())
        };
        if let Some(rejects) = rejected
            && !rejects.is_empty()
        {
            let wt = local.workdir()?;
            // A sidecar is raw worktree data, never an index entry or a
            // filter input. Refuse occupied destinations before publication.
            for (path, body) in rejects {
                if read_image(wt, path, hash)?.is_some() {
                    return Err(changed(path));
                }
                let oid = hash_object(hash, ObjectKind::Blob, body)?.oid();
                put_blob(&mut blobs, &mut bytes, oid, std::mem::take(body))?;
                after.insert(
                    path.clone(),
                    Leaf {
                        oid,
                        mode: 0o100644,
                    },
                );
            }
            validate_names(local, after.keys().map(Vec::as_slice))?;
        }
        if !partial && !matches!(target, ApplyTarget::Intent) {
            staged = index_tree;
        }
        let plan = Self {
            before,
            after,
            index,
            staged,
            blobs,
            private_images,
        };
        plan.check(local)?;
        Ok(plan)
    }

    pub(super) fn checkout(
        local: &LocalRepository,
        before: Tree,
        after: Tree,
    ) -> Result<Self, Error> {
        let current = read(&local.git, b"index", INDEX_LIMIT)?;
        let next = tree_index(local, current.as_deref(), &after)?;
        let paths = changed_paths(&before, &after);
        let wt = local.workdir()?;
        let db = local.store.object_database()?;
        let checkout = Checkout::new(local, Some(wt), &before, &after, &paths, true, &db)?;
        let mut blobs = BTreeMap::new();
        let mut raw_before = Tree::new();
        let mut raw_after = Tree::new();
        let mut size = 0;
        for path in paths {
            if let Some((leaf, data)) = read_image(wt, &path, local.hash())? {
                raw_before.insert(path, leaf);
                put_blob(&mut blobs, &mut size, leaf.oid, data)?;
            }
        }
        checkout.visit_files(|path, leaf, data| {
            let oid = super::hash_object(local.hash(), ObjectKind::Blob, &data)?.oid();
            raw_after.insert(path.to_vec(), Leaf { oid, ..leaf });
            put_blob(&mut blobs, &mut size, oid, data)
        })?;
        checkout.confirm(wt)?;
        let plan = Self {
            before: raw_before,
            staged: after,
            after: raw_after,
            index: Some((current, next)),
            blobs,
            private_images: checkout.filter_attributes(),
        };
        plan.check(local)?;
        Ok(plan)
    }

    fn check(&self, local: &LocalRepository) -> Result<(), Error> {
        if !self.before.is_empty() || !self.after.is_empty() {
            let paths = changed_paths(&self.before, &self.after);
            let db = local.store.object_database()?;
            let wt = local.workdir()?;
            let checkout = Checkout::raw(
                local,
                wt,
                &self.before,
                &self.after,
                None,
                &paths,
                Images::default(),
                (&db, Some(&self.blobs)),
            )?;
            checkout.refuse_untracked_overwrites(&self.before)?;
        }
        Ok(())
    }

    pub(super) fn publish(
        self,
        local: &LocalRepository,
        guard_ref: Option<HeadUpdate<'_>>,
    ) -> Result<(), Error> {
        let saved = if self.private_images {
            let mut journal = PRIVATE_HEADER.to_vec();
            self.encode_images(&mut journal)?;
            journal
        } else {
            self.encode()?
        };
        let mut state_lock =
            LockFile::private(&local.git, STATE, crate::fsx::FsyncComponent::Index)?;
        if read(&local.git, STATE, JOURNAL_LIMIT)?.is_some() {
            return Err(changed(STATE));
        }
        let mut needed = BTreeSet::new();
        if !self.private_images {
            needed.extend(
                self.before
                    .values()
                    .chain(self.after.values())
                    .map(|leaf| leaf.oid),
            );
        }
        if self.index.is_some() {
            needed.extend(
                self.staged
                    .values()
                    .filter(|leaf| self.blobs.contains_key(&leaf.oid))
                    .map(|leaf| leaf.oid),
            );
        }
        let mut installs = crate::write::object::WriteReader::default();
        for id in needed {
            if let Some(data) = self.blobs.get(&id)
                && installs
                    .install(&local.common, local.hash(), ObjectKind::Blob, data)?
                    .oid()
                    != id
            {
                return Err(store_corrupt("Patch blob hash mismatch"));
            }
        }
        self.check(local)?;
        let publish = || -> Result<(), Error> {
            let effects = self.effects(local, false, false, Images::default())?;
            state_lock.write_all(&saved)?;
            state_lock.commit()?;
            super::failpoint("apply.journal-published")?;
            effects.worktree()?;
            effects.index()?;
            Ok(())
        };
        if let Some(update) = guard_ref {
            update.repo.edit_refs_on_head(
                RefEdit {
                    name: b"HEAD".to_vec(),
                    action: update.action,
                    expected: update
                        .old
                        .map_or(RefExpectation::MustNotExist, RefExpectation::MustEqual),
                },
                update.log,
                update.branch,
                || {
                    publish()?;
                    Ok(true)
                },
            )?;
        } else {
            publish()?;
        }
        clear(local, &saved)
    }

    pub(super) fn replay_checkout(
        &self,
        local: &LocalRepository,
        images: Images,
    ) -> Result<(), Error> {
        let effects = self.effects(local, true, true, images)?;
        effects.worktree()?;
        effects.index()
    }

    fn effects<'a>(
        &self,
        local: &'a LocalRepository,
        recovery: bool,
        checkout_recovery: bool,
        images: Images,
    ) -> Result<Effects<'a>, Error> {
        let mut index = None;
        let mut write_index = false;
        if let Some((before, after)) = &self.index {
            let mut lock =
                LockFile::acquire_at(&local.git, b"index", crate::fsx::FsyncComponent::Index)?;
            let current = read(&local.git, b"index", INDEX_LIMIT)?;
            // Checkout publishes its planned index with the stat data of the
            // files it installed, so its own postimage may differ there.
            let published = current.as_deref().is_some_and(|current| {
                current == after.as_slice()
                    || checkout_recovery
                        && super::index::stat::same_except_stats(current, after, local.hash())
            });
            if !published {
                if &current != before {
                    return Err(changed(b"index"));
                }
                lock.write_all(after)?;
                lock.sync_content()?;
                write_index = true;
            }
            index = Some(lock);
        }
        let mut checkout = None;
        let paths = changed_paths(&self.before, &self.after);
        if !paths.is_empty() {
            let wt = local.workdir()?;
            let mut source = self.before.clone();
            let mut remaining = paths;
            if recovery {
                for path in remaining.clone() {
                    let image = inspect_image(wt, &path, local.hash(), checkout_recovery, false)?
                        .map(|(leaf, _)| leaf);
                    if image.as_ref() == self.after.get(&path) {
                        if image.is_some()
                            || !checkout_recovery
                            || parents(&path).any(|parent| {
                                self.after
                                    .get(parent)
                                    .is_some_and(|target| source.get(parent) == Some(target))
                            })
                        {
                            remaining.remove(&path);
                        }
                        if let Some(leaf) = image {
                            source.insert(path, leaf);
                        } else {
                            source.remove(&path);
                        }
                    } else if image.as_ref() != self.before.get(&path) {
                        return Err(changed(&path));
                    }
                }
            }
            let db = local.store.object_database()?;
            let plan = Checkout::raw(
                local,
                wt,
                &source,
                &self.after,
                checkout_recovery.then_some(&self.before),
                &remaining,
                images,
                (&db, Some(&self.blobs)),
            )?;
            plan.refuse_untracked_overwrites(&source)?;
            checkout = Some((wt, plan));
        }
        Ok(Effects {
            checkout,
            index,
            write_index,
        })
    }

    pub(super) fn encode(&self) -> Result<Vec<u8>, Error> {
        let mut out = b"rgit apply 1\n".to_vec();
        for tree in [&self.before, &self.after] {
            put_field(&mut out, &tree.len().to_be_bytes())?;
            for (path, leaf) in tree {
                put_field(&mut out, path)?;
                put_field(&mut out, &leaf.mode.to_be_bytes())?;
                put_field(&mut out, leaf.oid.as_bytes())?;
            }
        }
        match &self.index {
            Some((old, new)) => {
                out.push(1);
                put_field(&mut out, old.as_deref().unwrap_or_default())?;
                put_field(&mut out, new)?;
            }
            None => out.push(0),
        }
        Ok(out)
    }

    pub(super) fn encode_images(&self, out: &mut Vec<u8>) -> Result<(), Error> {
        put_field(out, &self.encode()?)?;
        let ids: BTreeSet<_> = self
            .before
            .values()
            .chain(self.after.values())
            .map(|leaf| leaf.oid)
            .collect();
        for id in ids {
            if let Some(bytes) = self.blobs.get(&id) {
                put_field(out, id.as_bytes())?;
                put_field(out, bytes)?;
            }
        }
        Ok(())
    }

    pub(super) fn decode_images(mut data: &[u8], hash: HashKind) -> Result<Self, Error> {
        let mut plan = Self::decode(field(&mut data)?, hash)?;
        plan.private_images = true;
        while !data.is_empty() {
            let id = Oid::from_bytes(hash, field(&mut data)?)?;
            let bytes = field(&mut data)?;
            if super::hash_object(hash, ObjectKind::Blob, bytes)?.oid() != id
                || plan.blobs.insert(id, bytes.to_vec()).is_some()
            {
                return Err(bad_journal());
            }
        }
        Ok(plan)
    }

    pub(super) fn decode(data: &[u8], hash: HashKind) -> Result<Self, Error> {
        let mut data = data
            .strip_prefix(b"rgit apply 1\n")
            .ok_or_else(bad_journal)?;
        let mut tree = || {
            let count =
                usize::from_be_bytes(field(&mut data)?.try_into().map_err(|_| bad_journal())?);
            let mut entries = Tree::new();
            for _ in 0..count {
                let path = field(&mut data)?;
                validate_path(path)?;
                let mode =
                    u32::from_be_bytes(field(&mut data)?.try_into().map_err(|_| bad_journal())?);
                let oid = Oid::from_bytes(hash, field(&mut data)?)?;
                if !matches!(mode, 0o100644 | 0o100755 | 0o120000)
                    || entries.insert(path.to_vec(), Leaf { mode, oid }).is_some()
                {
                    return Err(bad_journal());
                }
            }
            Ok(entries)
        };
        let before = tree()?;
        let after = tree()?;
        let index = match data.split_first() {
            Some((&0, b"")) => None,
            Some((&1, tail)) => {
                data = tail;
                let old = field(&mut data)?;
                let new = field(&mut data)?;
                if !data.is_empty() || !new.starts_with(b"DIRC") {
                    return Err(bad_journal());
                }
                Some(((!old.is_empty()).then(|| old.to_vec()), new.to_vec()))
            }
            _ => return Err(bad_journal()),
        };
        Ok(Self {
            before,
            after,
            index,
            staged: Tree::new(),
            blobs: BTreeMap::new(),
            private_images: false,
        })
    }
}

struct Effects<'a> {
    checkout: Option<(&'a Anchor, Checkout)>,
    index: Option<LockFile<'a>>,
    write_index: bool,
}

impl Effects<'_> {
    fn worktree(&self) -> Result<(), Error> {
        if let Some(index) = &self.index {
            index.confirm_ownership()?;
        }
        if let Some((wt, plan)) = &self.checkout {
            plan.apply(wt, None)?;
        }
        super::failpoint("apply.worktree-published")
    }

    fn index(self) -> Result<(), Error> {
        if self.write_index
            && let Some(lock) = self.index
        {
            lock.publish_synced()?;
        }
        super::failpoint("apply.index-published")
    }
}

pub(super) fn recover(local: &LocalRepository) -> Result<bool, Error> {
    let Some(saved) = read(&local.git, STATE, JOURNAL_LIMIT)? else {
        return Ok(false);
    };
    let plan = if let Some(data) = saved.strip_prefix(PRIVATE_HEADER) {
        PatchPlan::decode_images(data, local.hash())?
    } else {
        PatchPlan::decode(&saved, local.hash())?
    };
    let effects = plan.effects(local, true, false, Images::default())?;
    effects.worktree()?;
    effects.index()?;
    clear(local, &saved)?;
    Ok(true)
}

fn clear(local: &LocalRepository, saved: &[u8]) -> Result<(), Error> {
    let lock = LockFile::private(&local.git, STATE, crate::fsx::FsyncComponent::Index)?;
    if read(&local.git, STATE, JOURNAL_LIMIT)?.as_deref() != Some(saved) {
        return Err(changed(STATE));
    }
    lock.confirm_ownership()?;
    local.git.unlink(STATE)?;
    local.git.sync_component(crate::fsx::FsyncComponent::Index)
}

pub(super) fn put_field(out: &mut Vec<u8>, bytes: &[u8]) -> Result<(), Error> {
    let length = u32::try_from(bytes.len()).map_err(boxed)?;
    if out.len().saturating_add(4).saturating_add(bytes.len()) > JOURNAL_LIMIT {
        return Err(Error::UnsupportedCapability("patch journal byte limit"));
    }
    out.extend_from_slice(&length.to_be_bytes());
    out.extend_from_slice(bytes);
    Ok(())
}

pub(super) fn field<'a>(data: &mut &'a [u8]) -> Result<&'a [u8], Error> {
    let (length, rest) = data.split_at_checked(4).ok_or_else(bad_journal)?;
    let length = u32::from_be_bytes(length.try_into().map_err(|_| bad_journal())?) as usize;
    let (bytes, rest) = rest.split_at_checked(length).ok_or_else(bad_journal)?;
    *data = rest;
    Ok(bytes)
}

fn changed_paths(before: &Tree, after: &Tree) -> BTreeSet<Vec<u8>> {
    before
        .keys()
        .chain(after.keys())
        .filter(|path| before.get(*path) != after.get(*path))
        .cloned()
        .collect()
}

pub(super) fn read_image(
    wt: &Anchor,
    path: &[u8],
    hash: HashKind,
) -> Result<Option<(Leaf, Vec<u8>)>, Error> {
    image_at(wt, path, hash, false)
}

pub(super) fn image_at(
    wt: &Anchor,
    path: &[u8],
    hash: HashKind,
    checkout_recovery: bool,
) -> Result<Option<(Leaf, Vec<u8>)>, Error> {
    inspect_image(wt, path, hash, checkout_recovery, true)
}

fn inspect_image(
    wt: &Anchor,
    path: &[u8],
    hash: HashKind,
    checkout_recovery: bool,
    capture: bool,
) -> Result<Option<(Leaf, Vec<u8>)>, Error> {
    for parent in parents(path) {
        match wt.lstat(parent)? {
            Some(meta) if meta.kind == Kind::Dir => {}
            None => return Ok(None),
            Some(meta)
                if checkout_recovery && matches!(meta.kind, Kind::File { .. } | Kind::Symlink) =>
            {
                return Ok(None);
            }
            Some(_) => return Err(changed(parent)),
        }
    }
    let Some(meta) = wt.lstat(path)? else {
        return Ok(None);
    };
    let (mode, data) = match meta.kind {
        Kind::File { executable } => {
            let (file, opened) = wt.open_read(path)?;
            if opened != meta {
                return Err(changed(path));
            }
            let mode = if executable { 0o100755 } else { 0o100644 };
            let size = usize::try_from(opened.len).map_err(boxed)?;
            add_size(0, size)?;
            if !capture {
                let oid =
                    super::switch::hash_file(file, hash, size)?.ok_or_else(|| changed(path))?;
                return Ok(Some((Leaf { mode, oid }, Vec::new())));
            }
            let mut bytes = Vec::with_capacity(size);
            file.take(size as u64 + 1).read_to_end(&mut bytes)?;
            if bytes.len() != size {
                return Err(changed(path));
            }
            (mode, bytes)
        }
        Kind::Symlink => (0o120000, wt.read_link(path)?),
        Kind::Dir if checkout_recovery => return Ok(None),
        Kind::Dir | Kind::Other => return Err(changed(path)),
    };
    let oid = super::hash_object(hash, ObjectKind::Blob, &data)?.oid();
    Ok(Some((Leaf { mode, oid }, data)))
}

fn add_size(previous: usize, length: usize) -> Result<usize, Error> {
    let size = previous.saturating_add(length);
    if length > DATA_LIMIT || size > 2 * DATA_LIMIT {
        return Err(Error::UnsupportedCapability("patch data limit"));
    }
    Ok(size)
}

fn put_blob(
    blobs: &mut BTreeMap<Oid, Vec<u8>>,
    bytes: &mut usize,
    id: Oid,
    data: Vec<u8>,
) -> Result<(), Error> {
    if let std::collections::btree_map::Entry::Vacant(slot) = blobs.entry(id) {
        *bytes = add_size(*bytes, data.len())?;
        slot.insert(data);
    }
    Ok(())
}

pub(super) struct ThreeWay {
    pub(super) plan: PatchPlan,
    pub(super) conflicts: Vec<Vec<u8>>,
    /// How each file patch was combined, in input order.
    pub(super) modes: Vec<PatchMode>,
}

/// Rebuild the patch's preimage from the blobs named on its `index`
/// lines, apply the patch to it, and merge that result into `ours`.
pub(super) fn three_way(
    repo: &Repository,
    local: &LocalRepository,
    files: &[FilePatch],
    ours: &Tree,
    labels: MergeLabels<'_>,
    index_only: bool,
    fallback: bool,
) -> Result<ThreeWay, Error> {
    let hash = local.hash();
    let db = local.store.object_database()?;
    let mut session = crate::store::odb::ReadSession::new(&db);
    // Resolve all preimages before installing blobs. Scan and sort each
    // local loose fanout only once, even for a batch of colliding prefixes.
    let mut loose = crate::store::odb::LoosePrefixes::default();
    let mut blobs = BTreeMap::<Oid, Vec<u8>>::new();
    let load =
        |session: &mut crate::store::odb::ReadSession<&crate::store::odb::ObjectDatabase>,
         oid: Oid,
         blobs: &mut BTreeMap<Oid, Vec<u8>>|
         -> Result<Vec<u8>, Error> {
            if let Some(data) = blobs.get(&oid) {
                return Ok(data.clone());
            }
            let object = session.read(oid)?;
            if object.kind != crate::store::ObjectKind::Blob {
                return Err(Error::UnexpectedKind {
                    expected: ObjectKind::Blob,
                    actual: object.kind.into(),
                });
            }
            blobs.insert(oid, object.data.clone());
            Ok(object.data)
        };
    let mut base = Tree::new();
    let mut modes = Vec::with_capacity(files.len());
    for patch in files {
        let Some(path) = &patch.old else {
            let new = patch.new.as_ref().ok_or_else(bad_journal)?;
            modes.push(if fallback && !ours.contains_key(new) {
                PatchMode::Direct
            } else {
                PatchMode::Merged
            });
            continue;
        };
        // With `fallback`, a path must already be in the index, and a
        // missing preimage blob applies that file directly: its base is the
        // index content, so the merge takes the patched result as is.
        let current = ours.get(path).copied();
        if fallback && current.is_none() {
            return Err(changed(path));
        }
        let preimage = match patch.ids.as_ref() {
            // C Git applies a deletion directly.
            _ if fallback && patch.new.is_none() => None,
            Some((old, _))
                if (4..=hash.byte_len() * 2).contains(&old.len())
                    && !old.iter().all(|&byte| byte == b'0') =>
            {
                session.resolve_prefix_cached(old, &mut loose)?
            }
            _ => None,
        };
        let leaf = match (preimage, current) {
            (Some(oid), _) => {
                modes.push(PatchMode::Merged);
                Leaf {
                    oid,
                    mode: patch.old_mode.unwrap_or(0o100644),
                }
            }
            (None, Some(leaf)) if fallback => {
                modes.push(if patch.new.is_none() {
                    PatchMode::Direct
                } else {
                    PatchMode::MissingBlob
                });
                leaf
            }
            _ => {
                return Err(Error::UnsupportedCapability(
                    "three-way merge preimage blob is missing",
                ));
            }
        };
        base.entry(path.clone()).or_insert(leaf);
    }
    let mut theirs = base.clone();
    // Mirror `PatchPlan::prepare_expected`: renames within one diff can form
    // cycles (`a -> b`, `b -> a`). Displace an occupied destination when a
    // later rename will consume its original preimage rather than overwriting it.
    let rename = |p: &FilePatch| p.old.is_some() && p.new.is_some() && p.old != p.new;
    let mut pending: BTreeSet<_> = files
        .iter()
        .filter(|p| rename(p))
        .filter_map(|p| p.old.as_ref())
        .collect();
    let mut displaced = Tree::new();
    for patch in files {
        let old = match &patch.old {
            Some(path) => {
                let leaf = if rename(patch) {
                    pending.remove(path);
                    displaced
                        .remove(path)
                        .or_else(|| theirs.remove(path))
                        .ok_or_else(|| changed(path))?
                } else {
                    theirs.remove(path).ok_or_else(|| changed(path))?
                };
                Some(leaf)
            }
            None => None,
        };
        if rename(patch)
            && let Some(to) = &patch.new
            && let Some(leaf) = theirs.remove(to)
            && (!pending.contains(to) || displaced.insert(to.clone(), leaf).is_some())
        {
            return Err(crate::patch_exchange::mismatch(to));
        }
        let name = patch
            .new
            .as_deref()
            .or(patch.old.as_deref())
            .ok_or_else(bad_journal)?;
        let input = match old {
            Some(leaf) => load(&mut session, leaf.oid, &mut blobs)?,
            None => Vec::new(),
        };
        let old_id = old.map_or(ObjectId::null(hash), |leaf| leaf.oid.into());
        let data = patch.edit_blob(&input, name, old_id)?;
        if let Some(path) = &patch.new {
            let mode = patch
                .new_mode
                .or(old.map(|leaf| leaf.mode))
                .unwrap_or(0o100644);
            let oid = hash_object(hash, ObjectKind::Blob, &data)?.oid();
            blobs.insert(oid, data);
            theirs.insert(path.clone(), Leaf { oid, mode });
        } else if !data.is_empty() {
            // A deletion must consume the whole preimage.
            return Err(changed(name));
        }
    }
    let style = repo.conflict_style()?;
    let paths: BTreeSet<&Vec<u8>> = base
        .keys()
        .chain(ours.keys())
        .chain(theirs.keys())
        .collect();
    let mut worktree = Tree::new();
    let mut staged = Vec::<(Vec<u8>, Leaf, u8)>::new();
    let mut conflicts = Vec::new();
    for path in paths {
        let stages = Stages {
            base: base.get(path).copied(),
            ours: ours.get(path).copied(),
            theirs: theirs.get(path).copied(),
        };
        let mut conflict = |stages: Stages, staged: &mut Vec<(Vec<u8>, Leaf, u8)>| {
            for (stage, leaf) in [(1, stages.base), (2, stages.ours), (3, stages.theirs)] {
                if let Some(leaf) = leaf {
                    staged.push((path.clone(), leaf, stage));
                }
            }
            conflicts.push(path.clone());
        };
        match merge::resolve_entry(stages) {
            EntryPlan::Resolved(leaf) => {
                if let Some(leaf) = leaf {
                    worktree.insert(path.clone(), leaf);
                    staged.push((path.clone(), leaf, 0));
                }
            }
            EntryPlan::Unmerged(stages) => {
                conflict(stages, &mut staged);
                if let Some(leaf) = stages.ours.or(stages.theirs) {
                    worktree.insert(path.clone(), leaf);
                }
            }
            EntryPlan::MergeBlob { mode, stages } => {
                let mut side = |leaf: Option<Leaf>, blobs: &mut BTreeMap<Oid, Vec<u8>>| {
                    leaf.map_or(Ok(Vec::new()), |leaf| load(&mut session, leaf.oid, blobs))
                };
                let old = side(stages.base, &mut blobs)?;
                let left = side(stages.ours, &mut blobs)?;
                let right = side(stages.theirs, &mut blobs)?;
                let outcome = merge::merge_blob_styled(&old, &left, &right, labels, style, 7)
                    .map_err(|_| WorkflowError::Limit("three-way line merge work"))?;
                match outcome {
                    BlobPlan::Clean(data) => {
                        let oid = hash_object(hash, ObjectKind::Blob, &data)?.oid();
                        blobs.insert(oid, data);
                        let leaf = Leaf { oid, mode };
                        worktree.insert(path.clone(), leaf);
                        staged.push((path.clone(), leaf, 0));
                    }
                    BlobPlan::Conflict(data) => {
                        let oid = hash_object(hash, ObjectKind::Blob, &data)?.oid();
                        blobs.insert(oid, data);
                        worktree.insert(path.clone(), Leaf { oid, mode });
                        conflict(stages, &mut staged);
                    }
                    BlobPlan::BinaryConflict => {
                        if let Some(leaf) = stages.ours {
                            worktree.insert(path.clone(), leaf);
                        }
                        conflict(stages, &mut staged);
                    }
                }
            }
        }
    }
    validate_names(local, worktree.keys().map(Vec::as_slice))?;
    // Objects before names: every blob the checkout or index names.
    let needed: BTreeSet<Oid> = worktree
        .values()
        .chain(staged.iter().map(|(_, leaf, _)| leaf))
        .map(|leaf| leaf.oid)
        .collect();
    let mut installs = crate::write::object::WriteReader::default();
    for oid in needed {
        if let Some(data) = blobs.get(&oid)
            && installs
                .install(&local.common, hash, ObjectKind::Blob, data)?
                .oid()
                != oid
        {
            return Err(store_corrupt("patch blob hash mismatch"));
        }
    }
    let mut plan = if index_only {
        let current = read(&local.git, b"index", INDEX_LIMIT)?;
        let next = tree_index(local, current.as_deref(), &worktree)?;
        PatchPlan {
            before: Tree::new(),
            after: Tree::new(),
            index: Some((current, next)),
            staged: worktree,
            blobs: BTreeMap::new(),
            private_images: false,
        }
    } else {
        PatchPlan::checkout(local, ours.clone(), worktree)?
    };
    if !conflicts.is_empty() {
        staged.sort_by(|left, right| (&left.0, left.2).cmp(&(&right.0, right.2)));
        let entries = staged
            .iter()
            .map(|(path, leaf, stage)| {
                let mut entry = entry(path, *leaf);
                entry.stage = *stage;
                entry
            })
            .collect::<Vec<_>>();
        let (current, _) = plan.index.take().ok_or_else(bad_journal)?;
        let version = local.index_version(current.as_deref())?;
        let bytes = encode_index(hash, version, &entries)?;
        plan.index = Some((current, bytes));
    }
    Ok(ThreeWay {
        plan,
        conflicts,
        modes,
    })
}

fn bad_journal() -> Error {
    store_corrupt("Malformed apply journal")
}

fn changed(path: &[u8]) -> Error {
    super::branch::WorkflowError::ChangedPath(path.to_vec()).into()
}
