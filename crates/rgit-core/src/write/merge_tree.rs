//! Three-way merge of commit trees with effects confined to the object store.

use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet};

use rgit_kernel::merge::{self, BlobPlan, EntryPlan, Stages};

use super::merge::directory::{self, Renames};
use crate::diff_plumbing::{tree_root, tree_snapshot};
use crate::inspection::InspectionObjects;
use crate::store::attributes::{self, Attribute};
use crate::{BStr, Error, ObjectId, ObjectKind, Repository};

use super::branch::WorkflowError;
use super::object::{check_object_store, hash_object};
use super::switch::{Leaf, Tree};

pub struct MergeTree {
    pub id: ObjectId,
    pub conflicts: BTreeMap<Vec<u8>, Stages>,
    pub messages: Vec<MergeTreeMessage>,
}

pub struct MergeTreeMessage {
    pub paths: Vec<Vec<u8>>,
    pub kind: &'static str,
    pub text: Vec<u8>,
}

type Pending = BTreeMap<ObjectId, Vec<u8>>;

struct MergeInputs<'a> {
    base: Tree,
    left: Tree,
    right: Tree,
    ours: &'a BStr,
    theirs: &'a BStr,
    base_label: &'a [u8],
    depth: usize,
}

struct MergePlan {
    tree: Tree,
    conflicts: BTreeMap<Vec<u8>, Stages>,
    messages: Vec<MergeTreeMessage>,
    blobs: Pending,
}

pub(super) enum MergeDriver {
    Text,
    Binary,
    Union,
}

impl MergeDriver {
    pub(super) fn apply(
        self,
        mut options: merge::BlobOptions,
        ours: &[u8],
        theirs: &[u8],
        text: impl FnOnce(merge::BlobOptions) -> Result<BlobPlan, merge::MergeError>,
    ) -> Result<BlobPlan, merge::MergeError> {
        match self {
            Self::Binary => {
                return Ok(match options.favor {
                    merge::Favor::Ours => BlobPlan::Clean(ours.to_vec()),
                    merge::Favor::Theirs => BlobPlan::Clean(theirs.to_vec()),
                    merge::Favor::None | merge::Favor::Union => BlobPlan::BinaryConflict,
                });
            }
            Self::Union => options.favor = merge::Favor::Union,
            Self::Text => {}
        }
        text(options)
    }
}

impl Repository {
    pub(super) fn merge_driver(
        &self,
        attrs: &BTreeMap<Vec<u8>, Attribute>,
    ) -> Result<MergeDriver, Error> {
        if matches!(
            attrs.get(b"conflict-marker-size".as_slice()),
            Some(Attribute::Value(_))
        ) {
            return Err(Error::UnsupportedCapability(
                "custom merge conflict markers",
            ));
        }
        let name = match attrs.get(b"merge".as_slice()) {
            Some(Attribute::Unset) => return Ok(MergeDriver::Binary),
            Some(Attribute::Set) => return Ok(MergeDriver::Text),
            Some(Attribute::Value(value)) => value.as_slice(),
            None | Some(Attribute::Unspecified) => {
                self.config_value("merge.default").unwrap_or(b"text")
            }
        };
        if self
            .inner
            .worktree_config()
            .into_iter()
            .chain(std::iter::once(self.inner.config()))
            .any(|config| config.get(b"merge", Some(name), b"driver").is_some())
        {
            return Err(Error::UnsupportedCapability("custom merge driver"));
        }
        match name {
            b"text" | b"lfs" => Ok(MergeDriver::Text),
            b"binary" => Ok(MergeDriver::Binary),
            b"union" => Ok(MergeDriver::Union),
            _ => Err(Error::UnsupportedCapability("custom merge driver")),
        }
    }

    /// Compare a merge commit's recorded tree against a fresh in-memory
    /// re-merge of its parents (including 3+ parent octopus merges). Keep all
    /// virtual trees and blobs in memory, even for recursive merge bases.
    pub fn remerge_patch(&self, id: ObjectId, paths: &[Vec<u8>]) -> Result<Option<Vec<u8>>, Error> {
        use crate::diff::{DiffChange, Version, render_classified};
        use crate::log_show::{Commit, HistoryDiff, commit_subject};
        let common = self.common_anchor()?;
        let mut objects = InspectionObjects::new(self, &common)?;
        let (kind, bytes) = objects.read(id)?;
        if kind != ObjectKind::Commit {
            return Err(Error::UnexpectedKind {
                expected: ObjectKind::Commit,
                actual: kind,
            });
        }
        let commit = Commit::parse(&bytes, self.object_hash())?;
        if commit.parents.len() < 2 {
            return Ok(None);
        }
        if commit.parents.len() > super::merge::MAX_MERGE_HEADS + 1 {
            return Err(WorkflowError::Limit("remerge octopus parents").into());
        }
        let side = |objects: &mut InspectionObjects, parent: ObjectId| -> Result<_, Error> {
            let data = objects.read(parent)?.1;
            let commit = Commit::parse(&data, self.object_hash())?;
            let label = [
                self.abbreviate(parent)?.as_bytes(),
                b" (",
                &commit_subject(commit.message),
                b")",
            ]
            .concat();
            Ok((snapshot(self, objects, commit.tree)?, label))
        };
        let plan = if let [left_id, right_id] = commit.parents.as_slice() {
            let bases = self.integration_bases(*left_id, *right_id)?;
            let (left, ours) = side(&mut objects, *left_id)?;
            let (right, theirs) = side(&mut objects, *right_id)?;
            let mut virtuals = VirtualBases::default();
            let (base, label) = virtuals.fold(self, &mut objects, bases, 1)?;
            self.plan_merge(
                &mut objects,
                MergeInputs {
                    base,
                    left,
                    right,
                    ours: BStr::new(&ours),
                    theirs: BStr::new(&theirs),
                    base_label: &label,
                    depth: 0,
                },
                virtuals.blobs,
            )?
        } else {
            let first = commit.parents[0];
            let (mut current_tree, ours_label) = side(&mut objects, first)?;
            let mut tips = vec![first];
            let mut blobs = Pending::new();
            let mut all_messages = Vec::new();
            let mut all_conflicts = BTreeMap::new();
            for &right_id in &commit.parents[1..] {
                let mut candidates = Vec::new();
                for &parent in &tips {
                    for base in self.integration_bases(parent, right_id)? {
                        if !candidates.contains(&base) {
                            candidates.push(base);
                        }
                    }
                }
                let mut best = Vec::new();
                for &candidate in &candidates {
                    let mut dominated = false;
                    for &other in &candidates {
                        if other != candidate
                            && self.integration_bases(candidate, other)? == [candidate]
                        {
                            dominated = true;
                            break;
                        }
                    }
                    if !dominated {
                        best.push(candidate);
                    }
                }
                let mut virtuals = VirtualBases::default();
                let (base, base_label) = virtuals.fold(self, &mut objects, best, 1)?;
                blobs.extend(virtuals.blobs);
                let (right_tree, theirs_label) = side(&mut objects, right_id)?;
                let step = self.plan_merge(
                    &mut objects,
                    MergeInputs {
                        base,
                        left: current_tree,
                        right: right_tree,
                        ours: BStr::new(&ours_label),
                        theirs: BStr::new(&theirs_label),
                        base_label: &base_label,
                        depth: 0,
                    },
                    blobs,
                )?;
                current_tree = step.tree;
                blobs = step.blobs;
                all_conflicts.extend(step.conflicts);
                all_messages.extend(step.messages);
                tips.push(right_id);
            }
            MergePlan {
                tree: current_tree,
                conflicts: all_conflicts,
                messages: all_messages,
                blobs,
            }
        };
        let result = snapshot(self, &mut objects, commit.tree)?;
        let specs = crate::pathspec::Pathspecs::new(paths)?;
        let mut messages = BTreeMap::<_, Vec<u8>>::new();
        for message in &plan.messages {
            if message.kind.starts_with("CONFLICT")
                && let Some(path) = message.paths.first()
            {
                let info = messages.entry(path).or_default();
                info.extend_from_slice(b"remerge ");
                info.extend_from_slice(&message.text);
            }
        }
        let mut patch = Vec::new();
        for path in plan
            .tree
            .keys()
            .chain(result.keys())
            .collect::<BTreeSet<_>>()
        {
            let (before, after) = (plan.tree.get(path), result.get(path));
            if before == after || !specs.select(path) {
                continue;
            }
            let mut version = |leaf: &Leaf| -> Result<Version, Error> {
                let id = leaf.oid.into();
                Ok(Version {
                    mode: leaf.mode,
                    id,
                    data: pending_blob(&mut objects, &plan.blobs, id)?,
                })
            };
            let old = before.map(&mut version).transpose()?;
            let new = after.map(&mut version).transpose()?;
            let code = if old.is_none() {
                b'A'
            } else if new.is_none() {
                b'D'
            } else {
                b'M'
            };
            let mut report = crate::DiffReport::default();
            let change = DiffChange {
                path: path.clone(),
                code,
                rename: None,
                dissimilarity: None,
            };
            render_classified(
                &mut report,
                &change,
                old.as_ref(),
                new.as_ref(),
                HistoryDiff::Patch,
                crate::diff_options::ContentDiff {
                    abbreviation: Some(7),
                    ..Default::default()
                },
            )?;
            let bytes = report.diff.patch;
            if let Some(info) = messages.get(path)
                && let Some(n) = bytes.iter().position(|&b| b == b'\n')
            {
                patch.extend_from_slice(&bytes[..=n]);
                patch.extend_from_slice(info);
                patch.extend_from_slice(&bytes[n + 1..]);
            } else {
                patch.extend_from_slice(&bytes);
            }
        }
        Ok(Some(patch))
    }

    pub fn merge_tree(
        &self,
        ours: &BStr,
        theirs: &BStr,
        base: Option<&BStr>,
    ) -> Result<MergeTree, Error> {
        self.merge_tree_with_policy(ours, theirs, base, false)
    }

    pub fn merge_tree_with_policy(
        &self,
        ours: &BStr,
        theirs: &BStr,
        base: Option<&BStr>,
        allow_unrelated: bool,
    ) -> Result<MergeTree, Error> {
        let _fsync = self.enter_fsync_policy()?;
        let common = self.common_anchor()?;
        check_object_store(&common)?;
        let mut objects = InspectionObjects::new(self, &common)?;
        let ours_id = self.commit_id(ours)?;
        let theirs_id = self.commit_id(theirs)?;
        let bases = match base {
            Some(base) => vec![self.commit_id(base)?],
            None => self.integration_bases(ours_id, theirs_id)?,
        };
        if bases.is_empty() && !allow_unrelated {
            return Err(Error::UnsupportedHistory("unrelated merge-tree histories"));
        }
        let left = tree_root(self, &mut objects, ours_id)?;
        let right = tree_root(self, &mut objects, theirs_id)?;
        let single = match bases.as_slice() {
            [id] => Some(tree_root(self, &mut objects, *id)?),
            _ => None,
        };
        self.conflict_style()?;
        if single.is_some_and(|base| left == right || base == left || base == right) {
            return Ok(MergeTree {
                id: if single == Some(left) { right } else { left },
                conflicts: BTreeMap::new(),
                messages: Vec::new(),
            });
        }
        let mut virtuals = VirtualBases::default();
        let (base, label) = virtuals.fold(self, &mut objects, bases, 1)?;
        let inputs = MergeInputs {
            base,
            left: snapshot(self, &mut objects, left)?,
            right: snapshot(self, &mut objects, right)?,
            ours,
            theirs,
            base_label: &label,
            depth: 0,
        };
        let plan = self.plan_merge(&mut objects, inputs, virtuals.blobs)?;
        let mut checked = BTreeSet::new();
        let files = plan
            .tree
            .iter()
            .map(|(path, leaf)| (path.as_slice(), leaf.mode, leaf.oid.into()))
            .collect::<Vec<_>>();
        let trees = Self::plan_trees(self.object_hash(), &files)?;
        for &(_, mode, id) in &files {
            if mode != 0o160000 && checked.insert(id) && !plan.blobs.contains_key(&id) {
                blob(&mut objects, id)?;
            }
        }
        // Intermediate blobs stay virtual unless the output tree or a
        // reported conflict stage actually names them.
        checked.extend(
            plan.conflicts
                .values()
                .filter_map(|stages| stages.base.map(|leaf| ObjectId::from(leaf.oid))),
        );
        self.install_prepared(
            &common,
            plan.blobs
                .iter()
                .filter(|(id, _)| checked.contains(*id))
                .map(|(&id, data)| (id, ObjectKind::Blob, data.as_slice())),
        )?;
        self.write_planned_trees(&common, &trees)?;
        Ok(MergeTree {
            id: trees.root,
            conflicts: plan.conflicts,
            messages: plan.messages,
        })
    }

    fn plan_merge(
        &self,
        objects: &mut InspectionObjects,
        inputs: MergeInputs<'_>,
        blobs: Pending,
    ) -> Result<MergePlan, Error> {
        let MergeInputs {
            mut base,
            mut left,
            mut right,
            ours,
            theirs,
            base_label,
            depth,
        } = inputs;
        let style = self.conflict_style()?;
        let common = self.common_anchor()?;
        let (_, info) = super::read_info_metadata(&common)?;
        let mut attribute_files = BTreeMap::new();
        for (path, leaf) in &left {
            if path.rsplit(|&byte| byte == b'/').next() == Some(b".gitattributes")
                && matches!(leaf.mode, 0o100644 | 0o100755)
            {
                let data = pending_blob(objects, &blobs, leaf.oid.into())?;
                if data.len() > 8 * 1024 * 1024 {
                    return Err(WorkflowError::Limit("merge attributes").into());
                }
                attribute_files.insert(path.clone(), data);
            }
        }
        let renames = directory::renames(self, &base, &left, &right, None, |entry| {
            pending_blob(objects, &blobs, entry.id)
        })?;
        let labels = [ours.as_ref(), theirs.as_ref()];
        let mut aligned = align([&mut base, &mut left, &mut right], &renames, labels)?;
        aligned.split_types([&base, &left, &right], labels, None)?;
        let mut plan = MergePlan {
            tree: aligned.tree,
            conflicts: aligned.conflicts,
            messages: aligned.messages,
            blobs,
        };
        let paths: BTreeSet<_> = base
            .keys()
            .chain(left.keys())
            .chain(right.keys())
            .map(Vec::as_slice)
            .collect();
        let mut virtual_bytes: usize = plan.blobs.values().map(Vec::len).sum();
        for path in &paths {
            let stages = Stages {
                base: base.get(*path).copied(),
                ours: left.get(*path).copied(),
                theirs: right.get(*path).copied(),
            };
            if plan.conflicts.contains_key(*path) {
                continue;
            }
            let result = match resolve_path(self, path, stages)? {
                EntryPlan::Resolved(leaf) => leaf,
                EntryPlan::Unmerged(_) => {
                    plan.conflict(path, stages, ours.as_ref(), theirs.as_ref());
                    if depth > 0 {
                        stages.base
                    } else {
                        stages.ours.or(stages.theirs)
                    }
                }
                EntryPlan::MergeBlob { mode, .. } => {
                    let [old, left, right] =
                        [stages.base, stages.ours, stages.theirs].map(|leaf| {
                            leaf.map(|leaf| pending_blob(objects, &plan.blobs, leaf.oid.into()))
                                .transpose()
                        });
                    let old = old?.unwrap_or_default();
                    let left = left?.unwrap_or_default();
                    let right = right?.unwrap_or_default();
                    let attrs = attributes::from_snapshot(path, false, info.as_deref(), |name| {
                        attribute_files.get(name).map(Vec::as_slice)
                    })?;
                    let driver = self.merge_driver(&attrs)?;
                    let options = merge::BlobOptions {
                        marker_width: 7 + 2 * depth,
                        ..Default::default()
                    };
                    let [ours_label, ancestor, theirs_label] =
                        aligned.marker_paths.labels(path, labels, base_label);
                    let outcome = driver
                        .apply(options, &left, &right, |options| {
                            merge::merge_blob_styled_with_options(
                                &old,
                                &left,
                                &right,
                                merge::MergeLabels {
                                    ours: &ours_label,
                                    base: &ancestor,
                                    theirs: &theirs_label,
                                },
                                style,
                                options,
                            )
                        })
                        .map_err(|_| WorkflowError::Limit("three-way line merge work"))?;
                    if outcome == BlobPlan::BinaryConflict {
                        plan.messages.push(message(
                            path,
                            "CONFLICT (binary)",
                            &[
                                b"warning: Cannot merge binary files: ",
                                path,
                                b" (",
                                ours.as_ref(),
                                b" vs. ",
                                theirs.as_ref(),
                                b")",
                            ],
                        ));
                    }
                    plan.messages
                        .push(message(path, "Auto-merging", &[b"Auto-merging ", path]));
                    let conflicted = matches!(outcome, BlobPlan::Conflict(_));
                    match outcome {
                        BlobPlan::Clean(data) | BlobPlan::Conflict(data) => {
                            // Conflict markers are supplied by the kernel.
                            if conflicted {
                                plan.conflict(path, stages, ours.as_ref(), theirs.as_ref());
                            }
                            let id = hash_object(self.object_hash(), ObjectKind::Blob, &data)?;
                            if depth > 0 {
                                virtual_bytes = virtual_bytes.saturating_add(data.len());
                                if virtual_bytes > MAX_VIRTUAL_BYTES {
                                    return Err(WorkflowError::Limit("virtual merge bytes").into());
                                }
                            }
                            plan.blobs.insert(id, data);
                            Some(Leaf {
                                oid: id.oid(),
                                mode,
                            })
                        }
                        BlobPlan::BinaryConflict => {
                            plan.conflict(path, stages, ours.as_ref(), theirs.as_ref());
                            if depth > 0 { stages.base } else { stages.ours }
                        }
                    }
                }
            };
            if let Some(leaf) = result {
                plan.tree.insert(path.to_vec(), leaf);
            }
        }

        // A path one side added under a directory the other side renamed
        // follows `merge.directoryRenames`, as in `merge`.
        for movement in renames.moves {
            if plan.tree.contains_key(&movement.to) || plan.conflicts.contains_key(&movement.from) {
                continue;
            }
            let Some(leaf) = plan.tree.remove(&movement.from) else {
                continue;
            };
            let (added, renamed) = if movement.ours {
                (ours.as_ref(), theirs.as_ref())
            } else {
                (theirs.as_ref(), ours.as_ref())
            };
            let (from, to) = (movement.from.as_slice(), movement.to.as_slice());
            let mut info = if movement.conflict {
                plan.conflicts.insert(
                    movement.to.clone(),
                    Stages {
                        base: None,
                        ours: movement.ours.then_some(leaf),
                        theirs: (!movement.ours).then_some(leaf),
                    },
                );
                message(
                    to,
                    "CONFLICT (directory rename suggested)",
                    &[
                        b"CONFLICT (file location): ",
                        from,
                        b" added in ",
                        added,
                        b" inside a directory that was renamed in ",
                        renamed,
                        b", suggesting it should perhaps be moved to ",
                        to,
                        b".",
                    ],
                )
            } else {
                message(
                    to,
                    "Path updated due to directory rename",
                    &[
                        b"Path updated: ",
                        from,
                        b" added in ",
                        added,
                        b" inside a directory that was renamed in ",
                        renamed,
                        b"; moving it to ",
                        to,
                        b".",
                    ],
                )
            };
            info.paths.push(movement.from.clone());
            plan.messages.push(info);
            plan.tree.insert(movement.to, leaf);
        }

        let collisions = merge::file_directory_conflicts(plan.tree.keys().map(Vec::as_slice))
            .into_iter()
            .map(<[u8]>::to_vec)
            .collect::<Vec<_>>();
        for path in collisions {
            let leaf = plan
                .tree
                .remove(&path)
                .ok_or(WorkflowError::Malformed("merge-tree file/directory plan"))?;
            let source = if left.contains_key(&path) {
                ours
            } else {
                theirs
            };
            let tag = source
                .iter()
                .map(|&byte| if byte == b'/' { b'_' } else { byte })
                .collect::<Vec<_>>();
            let stem = [path.as_slice(), b"~", &tag].concat();
            let sibling = (0..1000)
                .map(|suffix| {
                    if suffix == 0 {
                        stem.clone()
                    } else {
                        [stem.as_slice(), format!("_{suffix}").as_bytes()].concat()
                    }
                })
                .find(|candidate| {
                    let prefix = [candidate.as_slice(), b"/"].concat();
                    !paths.contains(candidate.as_slice())
                        && !plan.tree.contains_key(candidate)
                        && !paths
                            .range(prefix.as_slice()..)
                            .next()
                            .is_some_and(|path| path.starts_with(&prefix))
                })
                .ok_or(WorkflowError::Limit("merge-tree conflict names"))?;
            let stages = plan.conflicts.remove(&path).unwrap_or(Stages {
                base: base.get(&path).copied(),
                ours: left.get(&path).copied(),
                theirs: right.get(&path).copied(),
            });
            plan.tree.insert(sibling.clone(), leaf);
            let mut info = message(
                &sibling,
                "CONFLICT (file/directory)",
                &[
                    b"CONFLICT (file/directory): directory in the way of ",
                    &path,
                    b" from ",
                    source.as_ref(),
                    b"; moving it to ",
                    &sibling,
                    b" instead.",
                ],
            );
            info.paths.push(path.clone());
            plan.messages.push(info);
            if stages.base.is_some() {
                plan.conflict(&sibling, stages, ours.as_ref(), theirs.as_ref());
            }
            plan.conflicts.insert(sibling, stages);
        }
        Ok(plan)
    }
}

#[derive(Default)]
pub(super) struct Alignment {
    pub(super) tree: Tree,
    pub(super) conflicts: BTreeMap<Vec<u8>, Stages>,
    pub(super) messages: Vec<MergeTreeMessage>,
    pub(super) marker_paths: MarkerPaths,
}

/// Alignment moves all entries to the destination. Markers still name the
/// original paths when the two tips disagree about the file's name.
#[derive(Default)]
pub(super) struct MarkerPaths(BTreeMap<Vec<u8>, RenameSource>);

impl MarkerPaths {
    pub(super) fn labels<'a>(
        &self,
        path: &[u8],
        [ours, theirs]: [&'a [u8]; 2],
        base: &'a [u8],
    ) -> [Cow<'a, [u8]>; 3] {
        let labels = [ours, base, theirs];
        let Some(source) = self.0.get(path) else {
            return labels.map(Cow::Borrowed);
        };
        let old = source.from.as_slice();
        let paths = if source.left {
            [path, old, old]
        } else {
            [old, old, path]
        };
        [0, 1, 2].map(|i| Cow::Owned([labels[i], b":", paths[i]].concat()))
    }
}

// Normalize file identities before entry selection in both planners. Only
// split destinations and deletion conflicts need stages outside the usual
// three-way comparison.
pub(super) fn align(
    [base, left, right]: [&mut Tree; 3],
    renames: &Renames,
    [ours, theirs]: [&[u8]; 2],
) -> Result<Alignment, Error> {
    let mut plan = Alignment::default();
    let (left_renames, right_renames) = (&renames.left, &renames.right);
    let sources = left_renames
        .keys()
        .chain(right_renames.keys())
        .collect::<BTreeSet<_>>();

    for from in sources {
        let old = base[from];
        match (left_renames.get(from), right_renames.get(from)) {
            (Some(a), Some(b)) if a != b => {
                if right.contains_key(a) || left.contains_key(b) {
                    return Err(Error::UnsupportedCapability(
                        "overlapping merge-tree rename destinations",
                    ));
                }
                let (left, right) = (left.remove(a), right.remove(b));
                base.remove(from);
                plan.conflicts.insert(
                    from.clone(),
                    Stages {
                        base: Some(old),
                        ours: None,
                        theirs: None,
                    },
                );
                for (path, stages, leaf) in [
                    (
                        a,
                        Stages {
                            base: None,
                            ours: left,
                            theirs: None,
                        },
                        left,
                    ),
                    (
                        b,
                        Stages {
                            base: None,
                            ours: None,
                            theirs: right,
                        },
                        right,
                    ),
                ] {
                    plan.conflicts.insert(path.clone(), stages);
                    if let Some(leaf) = leaf {
                        plan.tree.insert(path.clone(), leaf);
                    }
                }
                let mut message = message(
                    from,
                    "CONFLICT (rename/rename)",
                    &[
                        b"CONFLICT (rename/rename): ",
                        from,
                        b" renamed to ",
                        a,
                        b" in ",
                        ours,
                        b" and to ",
                        b,
                        b" in ",
                        theirs,
                        b".",
                    ],
                );
                message.paths.extend([a.clone(), b.clone()]);
                plan.messages.push(message);
            }
            (Some(to), Some(_)) => {
                base.remove(from);
                base.insert(to.clone(), old);
            }
            (Some(to), None) | (None, Some(to)) => {
                let renamed_left = left_renames.contains_key(from);
                let other = if renamed_left {
                    &mut *right
                } else {
                    &mut *left
                };
                base.remove(from);
                let source = other.remove(from);
                if other.contains_key(to) {
                    // Rename/add and two sources converging on one name
                    // are add/add at the destination. Carry edits from
                    // the old name when the rename itself was exact.
                    if let Some(modified) = source.filter(|entry| *entry != old) {
                        let moved = if renamed_left {
                            &mut *left
                        } else {
                            &mut *right
                        };
                        if moved.get(to) != Some(&old) {
                            return Err(Error::UnsupportedCapability(
                                "overlapping edits in rename/add",
                            ));
                        }
                        moved.insert(to.clone(), modified);
                    }
                } else if let Some(entry) = source {
                    if entry != old {
                        plan.marker_paths.0.insert(
                            to.clone(),
                            RenameSource {
                                from: from.clone(),
                                left: renamed_left,
                            },
                        );
                    }
                    base.insert(to.clone(), old);
                    other.insert(to.clone(), entry);
                } else {
                    let stages = Stages {
                        base: Some(old),
                        ours: left.get(to).copied(),
                        theirs: right.get(to).copied(),
                    };
                    plan.conflicts.insert(to.clone(), stages);
                    plan.tree.insert(
                        to.clone(),
                        stages
                            .ours
                            .or(stages.theirs)
                            .ok_or(WorkflowError::Malformed("missing rename destination"))?,
                    );
                    plan.messages.push(rename_delete(
                        to,
                        &RenameSource {
                            from: from.clone(),
                            left: renamed_left,
                        },
                        ours,
                        theirs,
                    ));
                }
            }
            (None, None) => {}
        }
    }
    Ok(plan)
}

impl Alignment {
    pub(super) fn split_types(
        &mut self,
        [base, left, right]: [&Tree; 3],
        [ours, theirs]: [&[u8]; 2],
        wt: Option<&crate::fsx::Anchor>,
    ) -> Result<(), Error> {
        for (path, &a) in left.iter() {
            let Some(&b) = right.get(path) else { continue };
            let old = base.get(path).copied();
            if !matches!(
                (a.mode, b.mode),
                (0o120000, 0o100644 | 0o100755) | (0o100644 | 0o100755, 0o120000)
            ) || old == Some(a)
                || old == Some(b)
            {
                continue;
            }
            // A symlink keeps the original name. The regular file, including
            // its matching base stage, moves to a free sibling.
            let regular_left = a.mode != 0o120000;
            let label = if regular_left { ours } else { theirs };
            let tag: Vec<u8> = label
                .iter()
                .map(|&c| if c == b'/' { b'_' } else { c })
                .collect();
            let stem = [path.as_slice(), b"~", &tag].concat();
            let mut sibling = stem.clone();
            for n in 1..=1001 {
                let prefix = [sibling.as_slice(), b"/"].concat();
                if ![base, left, right, &self.tree].iter().any(|tree| {
                    tree.contains_key(&sibling)
                        || tree
                            .range(prefix.clone()..)
                            .next()
                            .is_some_and(|(p, _)| p.starts_with(&prefix))
                }) && wt
                    .map(|root| root.lstat(&sibling))
                    .transpose()?
                    .flatten()
                    .is_none()
                {
                    break;
                }
                if n > 1000 {
                    return Err(WorkflowError::Limit("distinct type conflict names").into());
                }
                sibling = [stem.as_slice(), format!("_{n}").as_bytes()].concat();
            }
            for (name, left_side) in [(path, !regular_left), (&sibling, regular_left)] {
                let leaf = if left_side { a } else { b };
                self.tree.insert(name.clone(), leaf);
                self.conflicts.insert(
                    name.clone(),
                    Stages {
                        base: old
                            .filter(|entry| (entry.mode == 0o120000) == (leaf.mode == 0o120000)),
                        ours: left_side.then_some(leaf),
                        theirs: (!left_side).then_some(leaf),
                    },
                );
            }
            let mut info = message(
            path,
            "CONFLICT (distinct modes)",
            &[
                b"CONFLICT (distinct types): ",
                path,
                b" had different types on each side; renamed one of them so each can be recorded somewhere.",
            ],
        );
            info.paths.push(sibling);
            self.messages.push(info);
        }
        Ok(())
    }
}

// With different executable bits on two added files, preserve the index
// modes but still merge their contents using our mode in the worktree.
// A divergent parent history can still record a linear child history.
// Only the child object store can establish ancestry of a gitlink.
pub(super) fn resolve_path(
    repo: &Repository,
    path: &[u8],
    stages: Stages,
) -> Result<EntryPlan, Error> {
    let plan = resolve_entry(stages);
    let (EntryPlan::Unmerged(_), Some(base), Some(left), Some(right)) =
        (plan, stages.base, stages.ours, stages.theirs)
    else {
        return Ok(plan);
    };
    if [base, left, right]
        .iter()
        .any(|entry| entry.mode != crate::submodule::GITLINK)
    {
        return Ok(plan);
    }
    let Some(child) = repo.gitlink_repository(path)? else {
        return Ok(plan);
    };
    let [base_id, ours, theirs] = [base, left, right].map(|entry| ObjectId::from(entry.oid));
    for id in [base_id, ours, theirs] {
        if !child.has_module_commit(id)? {
            return Ok(plan);
        }
    }
    let common = child.integration_bases(ours, theirs)?;
    let (ancestor, descendant) = if common == [ours] {
        (ours, right)
    } else if common == [theirs] {
        (theirs, left)
    } else {
        return Ok(plan);
    };
    if child.integration_bases(base_id, ancestor)? == [base_id] {
        return Ok(EntryPlan::Resolved(Some(descendant)));
    }
    Ok(plan)
}

fn resolve_entry(stages: Stages) -> EntryPlan {
    if let (None, Some(a), Some(b)) = (stages.base, stages.ours, stages.theirs)
        && matches!(
            (a.mode, b.mode),
            (0o100644, 0o100755) | (0o100755, 0o100644)
        )
        && a.oid != b.oid
    {
        return EntryPlan::MergeBlob {
            mode: a.mode,
            stages,
        };
    }
    merge::resolve_entry(stages)
}

impl MergePlan {
    fn conflict(&mut self, path: &[u8], stages: Stages, ours: &[u8], theirs: &[u8]) {
        self.conflicts.insert(path.to_vec(), stages);
        let info = match (stages.base, stages.ours, stages.theirs) {
            (Some(_), None, Some(_)) => modify_delete(path, ours, theirs),
            (Some(_), Some(_), None) => modify_delete(path, theirs, ours),
            (None, Some(_), Some(_)) => message(
                path,
                "CONFLICT (contents)",
                &[b"CONFLICT (add/add): Merge conflict in ", path],
            ),
            _ => message(
                path,
                "CONFLICT (contents)",
                &[b"CONFLICT (content): Merge conflict in ", path],
            ),
        };
        self.messages.push(info);
    }
}

fn pending_blob(
    objects: &mut InspectionObjects,
    pending: &Pending,
    id: ObjectId,
) -> Result<Vec<u8>, Error> {
    match pending.get(&id) {
        Some(bytes) => Ok(bytes.clone()),
        None => blob(objects, id),
    }
}

fn snapshot(
    repo: &Repository,
    objects: &mut InspectionObjects,
    root: ObjectId,
) -> Result<Tree, Error> {
    Ok(tree_snapshot(repo, objects, root, true, &[])?
        .into_iter()
        .map(|row| {
            (
                row.path,
                Leaf {
                    oid: row.id.oid(),
                    mode: row.mode,
                },
            )
        })
        .collect())
}

fn blob(objects: &mut InspectionObjects, id: ObjectId) -> Result<Vec<u8>, Error> {
    let (actual, data) = objects.read(id)?;
    if actual != ObjectKind::Blob {
        return Err(Error::UnexpectedKind {
            expected: ObjectKind::Blob,
            actual,
        });
    }
    Ok(data)
}

fn message(path: &[u8], kind: &'static str, text: &[&[u8]]) -> MergeTreeMessage {
    let mut text = text.concat();
    text.push(b'\n');
    MergeTreeMessage {
        paths: vec![path.to_vec()],
        kind,
        text,
    }
}

fn modify_delete(path: &[u8], deleted: &[u8], changed: &[u8]) -> MergeTreeMessage {
    message(
        path,
        "CONFLICT (modify/delete)",
        &[
            b"CONFLICT (modify/delete): ",
            path,
            b" deleted in ",
            deleted,
            b" and modified in ",
            changed,
            b".  Version ",
            changed,
            b" of ",
            path,
            b" left in tree.",
        ],
    )
}

struct RenameSource {
    from: Vec<u8>,
    left: bool,
}

fn rename_delete(path: &[u8], info: &RenameSource, ours: &[u8], theirs: &[u8]) -> MergeTreeMessage {
    let (renamed, deleted) = if info.left {
        (ours, theirs)
    } else {
        (theirs, ours)
    };
    let mut record = message(
        path,
        "CONFLICT (rename/delete)",
        &[
            b"CONFLICT (rename/delete): ",
            &info.from,
            b" renamed to ",
            path,
            b" in ",
            renamed,
            b", but deleted in ",
            deleted,
            b".",
        ],
    );
    record.paths.push(info.from.clone());
    record
}

// A virtual commit has the union of the ancestry of all tips folded so
// far. Keep those tips instead of inventing an object ID or writing refs.
const MAX_DEPTH: usize = 8;
const MAX_NODES: usize = 64;
const MAX_VIRTUAL_BYTES: usize = 64 * 1024 * 1024;

#[derive(Default)]
struct VirtualBases {
    nodes: usize,
    blobs: Pending,
}

impl VirtualBases {
    fn fold(
        &mut self,
        repo: &Repository,
        objects: &mut InspectionObjects,
        mut bases: Vec<ObjectId>,
        depth: usize,
    ) -> Result<(Tree, Vec<u8>), Error> {
        let Some(first) = bases.pop() else {
            // The two tips can have unrelated roots even when their
            // descendants have multiple common ancestors.
            return Ok((Tree::new(), b"empty tree".to_vec()));
        };
        if !bases.is_empty() && depth > MAX_DEPTH {
            return Err(WorkflowError::Limit("virtual merge depth").into());
        }
        if bases.len() > MAX_NODES - self.nodes {
            return Err(WorkflowError::Limit("virtual merge nodes").into());
        }
        self.nodes += bases.len();
        let root = tree_root(repo, objects, first)?;
        let mut left = snapshot(repo, objects, root)?;
        if bases.is_empty() {
            return Ok((left, first.to_string().as_bytes()[..7].to_vec()));
        }

        // Git lists bases newest first but combines them oldest first.
        let mut tips = vec![first];
        while let Some(next) = bases.pop() {
            let ancestors = if tips.len() == 1 {
                repo.integration_bases(first, next)?
            } else {
                let mut roots = vec![next];
                roots.extend_from_slice(&tips);
                repo.hypothetical_merge_bases(&roots, crate::GraphLimits::default())?
            };
            let (base, label) = self.fold(repo, objects, ancestors, depth + 1)?;
            let root = tree_root(repo, objects, next)?;
            let inputs = MergeInputs {
                base,
                left,
                right: snapshot(repo, objects, root)?,
                ours: BStr::new(b"Temporary merge branch 1"),
                theirs: BStr::new(b"Temporary merge branch 2"),
                base_label: &label,
                depth,
            };
            let plan = repo.plan_merge(objects, inputs, std::mem::take(&mut self.blobs))?;
            left = plan.tree;
            self.blobs = plan.blobs;
            tips.push(next);
        }
        Ok((left, b"merged common ancestors".to_vec()))
    }
}

pub(super) fn virtual_base(
    repo: &Repository,
    bases: Vec<ObjectId>,
) -> Result<(Tree, Vec<u8>, Pending), Error> {
    let common = repo.common_anchor()?;
    let mut objects = InspectionObjects::new(repo, &common)?;
    let mut virtuals = VirtualBases::default();
    let (tree, label) = virtuals.fold(repo, &mut objects, bases, 1)?;
    Ok((tree, label, virtuals.blobs))
}
