//! Three-way merge of commit trees with effects confined to the object store.

use std::collections::{BTreeMap, BTreeSet};

use rgit_kernel::merge::{self, BlobPlan, EntryPlan, Stages};

use crate::diff::{DiffChange, detect_renames, diff_blob};
use crate::diff_plumbing::{tree_root, tree_snapshot};
use crate::inspection::InspectionObjects;
use crate::store::attributes::{self, Attribute};
use crate::{BStr, Error, IndexEntry, ObjectId, ObjectKind, Repository};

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

struct MergePlan {
    tree: Tree,
    conflicts: BTreeMap<Vec<u8>, Stages>,
    messages: Vec<MergeTreeMessage>,
    blobs: BTreeMap<ObjectId, Vec<u8>>,
}

impl Repository {
    pub fn merge_tree(
        &self,
        ours: &BStr,
        theirs: &BStr,
        base: Option<&BStr>,
    ) -> Result<MergeTree, Error> {
        let common = self.common_anchor()?;
        check_object_store(&common)?;
        let mut objects = InspectionObjects::new(self, &common)?;
        let ours_id = self.commit_id(ours)?;
        let theirs_id = self.commit_id(theirs)?;
        let base_id = if let Some(base) = base {
            self.commit_id(base)?
        } else {
            match self.integration_bases(ours_id, theirs_id)?.as_slice() {
                [base] => *base,
                [] => return Err(Error::UnsupportedHistory("unrelated merge-tree histories")),
                _ => {
                    return Err(Error::UnsupportedHistory(
                        "multiple merge-tree bases; use --merge-base",
                    ));
                }
            }
        };
        let [base, left, right] =
            [base_id, ours_id, theirs_id].map(|id| tree_root(self, &mut objects, id));
        let (base, left, right) = (base?, left?, right?);
        let style = self.conflict_style()?;
        let base_label = base_id.to_string().as_bytes()[..7].to_vec();
        if left == right || base == left || base == right {
            return Ok(MergeTree {
                id: if base == left { right } else { left },
                conflicts: BTreeMap::new(),
                messages: Vec::new(),
            });
        }

        let mut tree = |id| {
            Ok::<Tree, Error>(
                tree_snapshot(self, &mut objects, id, true, &[])?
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
                    .collect(),
            )
        };
        let (mut base, mut left, mut right) = (tree(base)?, tree(left)?, tree(right)?);
        let (_, info) = super::read_info_metadata(&common)?;
        let mut attribute_files = BTreeMap::new();
        for (path, leaf) in &left {
            if path.rsplit(|&byte| byte == b'/').next() == Some(b".gitattributes")
                && matches!(leaf.mode, 0o100644 | 0o100755)
            {
                let data = blob(&mut objects, leaf.oid.into())?;
                if data.len() > 8 * 1024 * 1024 {
                    return Err(WorkflowError::Limit("merge attributes").into());
                }
                attribute_files.insert(path.clone(), data);
            }
        }
        let mut plan = MergePlan {
            tree: Tree::new(),
            conflicts: BTreeMap::new(),
            messages: Vec::new(),
            blobs: BTreeMap::new(),
        };
        let rename_enabled = match self.config_bool("merge.renames")? {
            Some(enabled) => enabled,
            None if self.config_value("diff.renames") == Some(b"copies") => true,
            None => self.config_bool("diff.renames")?.unwrap_or(true),
        };
        // Directory renames are detected on the trees before rename alignment.
        let original = [&base, &left, &right].map(|tree| (*tree).clone());
        let renamed = if rename_enabled {
            plan.align_renames(
                &mut objects,
                &mut base,
                &mut left,
                &mut right,
                ours.as_ref(),
                theirs.as_ref(),
            )?
        } else {
            BTreeMap::new()
        };
        let paths: BTreeSet<_> = base
            .keys()
            .chain(left.keys())
            .chain(right.keys())
            .map(Vec::as_slice)
            .collect();
        for path in &paths {
            let stages = Stages {
                base: base.get(*path).copied(),
                ours: left.get(*path).copied(),
                theirs: right.get(*path).copied(),
            };
            if let Some(info) = renamed.get(*path)
                && (stages.ours.is_none() || stages.theirs.is_none())
            {
                let message = rename_delete(path, info, ours.as_ref(), theirs.as_ref());
                plan.messages.push(message);
                plan.conflicts.insert(path.to_vec(), stages);
                if let Some(leaf) = stages.ours.or(stages.theirs) {
                    plan.tree.insert(path.to_vec(), leaf);
                }
                continue;
            }
            let result = match merge::resolve_entry(stages) {
                EntryPlan::Resolved(leaf) => leaf,
                EntryPlan::Unmerged(_) => {
                    plan.conflict(path, stages, ours.as_ref(), theirs.as_ref());
                    stages.ours.or(stages.theirs)
                }
                EntryPlan::MergeBlob { mode, .. } => {
                    let [old, left, right] =
                        [stages.base, stages.ours, stages.theirs].map(|leaf| {
                            leaf.map(|leaf| blob(&mut objects, leaf.oid.into()))
                                .transpose()
                        });
                    let old = old?.unwrap_or_default();
                    let left = left?.unwrap_or_default();
                    let right = right?.unwrap_or_default();
                    let attrs = attributes::from_snapshot(path, false, info.as_deref(), |name| {
                        attribute_files.get(name).map(Vec::as_slice)
                    })?;
                    if matches!(
                        attrs.get(b"conflict-marker-size".as_slice()),
                        Some(Attribute::Value(_))
                    ) {
                        return Err(Error::UnsupportedCapability(
                            "custom merge conflict markers",
                        ));
                    }
                    let driver = attrs.get(b"merge".as_slice());
                    let outcome = match driver {
                        Some(Attribute::Unset) => BlobPlan::BinaryConflict,
                        Some(Attribute::Value(value)) if value == b"binary" => {
                            BlobPlan::BinaryConflict
                        }
                        Some(Attribute::Value(value)) if value != b"text" => {
                            return Err(Error::UnsupportedCapability("custom merge driver"));
                        }
                        None | Some(Attribute::Unspecified)
                            if self.config_value("merge.default").is_some() =>
                        {
                            return Err(Error::UnsupportedCapability(
                                "custom default merge driver",
                            ));
                        }
                        _ => merge::merge_blob_styled(
                            &old,
                            &left,
                            &right,
                            merge::MergeLabels {
                                ours: ours.as_ref(),
                                base: &base_label,
                                theirs: theirs.as_ref(),
                            },
                            style,
                            7,
                        )
                        .map_err(|_| WorkflowError::Limit("three-way line matrix"))?,
                    };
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
                            plan.blobs.insert(id, data);
                            Some(Leaf {
                                oid: id.oid(),
                                mode,
                            })
                        }
                        BlobPlan::BinaryConflict => {
                            plan.conflict(path, stages, ours.as_ref(), theirs.as_ref());
                            stages.ours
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
        let [original_base, original_left, original_right] = &original;
        let moves = super::merge::directory::moves(
            self,
            original_base,
            original_left,
            original_right,
            |entry| blob(&mut objects, entry.id),
        )?;
        for movement in moves {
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
        for (id, data) in plan.blobs {
            if self.write_loose_object_at(&common, ObjectKind::Blob, &data)? != id {
                return Err(Error::Injected("merge-tree blob hash mismatch"));
            }
        }
        self.write_planned_trees(&common, &trees)?;
        Ok(MergeTree {
            id: trees.root,
            conflicts: plan.conflicts,
            messages: plan.messages,
        })
    }
}

impl MergePlan {
    fn align_renames(
        &mut self,
        objects: &mut InspectionObjects,
        base: &mut Tree,
        left: &mut Tree,
        right: &mut Tree,
        ours: &[u8],
        theirs: &[u8],
    ) -> Result<BTreeMap<Vec<u8>, RenameSource>, Error> {
        let left_renames = renames(objects, base, left)?;
        let right_renames = renames(objects, base, right)?;
        let sources = left_renames
            .keys()
            .chain(right_renames.keys())
            .collect::<BTreeSet<_>>();
        let mut renamed = BTreeMap::new();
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
                    self.conflicts.insert(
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
                        self.conflicts.insert(path.clone(), stages);
                        if let Some(leaf) = leaf {
                            self.tree.insert(path.clone(), leaf);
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
                    self.messages.push(message);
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
                    if other.contains_key(to) {
                        return Err(Error::UnsupportedCapability(
                            "merge-tree rename/add conflict",
                        ));
                    }
                    base.remove(from);
                    base.insert(to.clone(), old);
                    if let Some(other) = other.remove(from) {
                        if renamed_left {
                            right.insert(to.clone(), other);
                        } else {
                            left.insert(to.clone(), other);
                        }
                    }
                    renamed.insert(
                        to.clone(),
                        RenameSource {
                            from: from.clone(),
                            left: renamed_left,
                        },
                    );
                }
                (None, None) => {}
            }
        }
        Ok(renamed)
    }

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

fn renames(
    objects: &mut InspectionObjects,
    old: &Tree,
    new: &Tree,
) -> Result<BTreeMap<Vec<u8>, Vec<u8>>, Error> {
    let convert = |path: &Vec<u8>, leaf: &Leaf| IndexEntry {
        path: path.clone(),
        mode: leaf.mode,
        id: leaf.oid.into(),
        stage: 0,
        assume_unchanged: false,
        skip_worktree: false,
        intent_to_add: false,
    };
    let removed = old
        .iter()
        .filter(|(path, _)| !new.contains_key(*path))
        .map(|(path, leaf)| convert(path, leaf))
        .collect::<Vec<_>>();
    let added = new
        .iter()
        .filter(|(path, _)| !old.contains_key(*path))
        .map(|(path, leaf)| convert(path, leaf))
        .collect::<Vec<_>>();
    if removed.is_empty() || added.is_empty() {
        return Ok(BTreeMap::new());
    }
    let changes = removed
        .iter()
        .map(|entry| (b'D', entry))
        .chain(added.iter().map(|entry| (b'A', entry)))
        .map(|(code, entry)| DiffChange {
            path: entry.path.clone(),
            code,
            rename: None,
            dissimilarity: None,
        })
        .collect::<Vec<_>>();
    let before = removed
        .iter()
        .map(|entry| (entry.path.as_slice(), entry))
        .collect();
    let after = added
        .iter()
        .map(|entry| (entry.path.as_slice(), entry))
        .collect();
    Ok(detect_renames(&changes, &before, &after, 50, |entry| {
        Ok(diff_blob(objects, entry)?.data)
    })?
    .into_iter()
    .map(|(destination, pair)| (pair.from, destination))
    .collect())
}
