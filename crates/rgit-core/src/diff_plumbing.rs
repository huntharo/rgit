//! Raw diff records shared by the tree and index plumbing commands.

use std::collections::{BTreeMap, BTreeSet};

use crate::diff::{DiffChange, Version, WorktreeRead, detect_renames, diff_blob, rename_stat_path};
use crate::inspection::{InspectionObjects, decode_tree, tree_mode_bits, validate_path};
use crate::log_show::{Commit, FileStat, file_stat, matches_path};
use crate::{BStr, Error, IndexEntry, ObjectId, ObjectKind, Repository};
use rgit_kernel::tree::TreeMode;

#[derive(Clone, Copy, PartialEq, Eq)]
pub struct DiffEndpoint {
    pub mode: u32,
    pub id: ObjectId,
}

pub struct RawDiff {
    pub path: Vec<u8>,
    pub from: Option<Vec<u8>>,
    pub old: Option<DiffEndpoint>,
    pub new: Option<DiffEndpoint>,
    pub status: u8,
    pub similarity: Option<u8>,
    pub stat: Option<FileStat>,
}

pub enum TreeDiffInput<'a> {
    Trees(&'a BStr, &'a BStr),
    Commit(&'a BStr),
    Stdin(&'a [ObjectId]),
}

#[derive(Default)]
pub struct TreeDiffOptions<'a> {
    pub recursive: bool,
    pub stats: bool,
    pub root: bool,
    pub renames: Option<u8>,
    pub paths: &'a [Vec<u8>],
}

pub struct TreeDiff {
    pub header: Vec<ObjectId>,
    pub rows: Vec<RawDiff>,
}

impl Repository {
    pub fn diff_tree(
        &self,
        input: TreeDiffInput<'_>,
        options: &TreeDiffOptions<'_>,
    ) -> Result<TreeDiff, Error> {
        validate_paths(options.paths)?;
        let common = self.common_anchor()?;
        let mut objects = InspectionObjects::new(self, &common)?;
        let mut header = Vec::new();
        let (old, new) = match input {
            TreeDiffInput::Trees(old, new) => (Some(self.resolve(old)?), self.resolve(new)?),
            TreeDiffInput::Commit(revision) => {
                let id = self.commit_id(revision)?;
                let commit = objects.read(id)?.1;
                let commit = Commit::parse(&commit, self.object_hash())?;
                header.push(id);
                match commit.parents.as_slice() {
                    [] if options.root => (None, commit.tree),
                    [parent] => (Some(*parent), commit.tree),
                    _ => {
                        return Ok(TreeDiff {
                            header,
                            rows: Vec::new(),
                        });
                    }
                }
            }
            TreeDiffInput::Stdin(ids) => {
                let Some(&id) = ids.first() else {
                    return Err(Error::UnsupportedCapability("empty diff-tree input"));
                };
                let (kind, data) = objects.read(id)?;
                header.extend_from_slice(ids);
                match (kind, ids) {
                    (ObjectKind::Tree, [old, new]) => (Some(*old), *new),
                    (ObjectKind::Commit, [_]) => {
                        let commit = Commit::parse(&data, self.object_hash())?;
                        match commit.parents.as_slice() {
                            [] if options.root => (None, commit.tree),
                            [parent] => (Some(*parent), commit.tree),
                            _ => {
                                return Ok(TreeDiff {
                                    header,
                                    rows: Vec::new(),
                                });
                            }
                        }
                    }
                    (ObjectKind::Commit, [_, parent]) => {
                        header.truncate(1);
                        (
                            Some(*parent),
                            Commit::parse(&data, self.object_hash())?.tree,
                        )
                    }
                    (ObjectKind::Commit, [_, _, _, ..]) => {
                        return Ok(TreeDiff {
                            header,
                            rows: Vec::new(),
                        });
                    }
                    _ => return Err(Error::UnsupportedCapability("diff-tree stdin object list")),
                }
            }
        };
        let new = tree_root(self, &mut objects, new)?;
        let old = old
            .map(|id| tree_root(self, &mut objects, id))
            .transpose()?;
        if old == Some(new) {
            return Ok(TreeDiff {
                header,
                rows: Vec::new(),
            });
        }
        let recursive = options.recursive || options.stats;
        let old = old
            .map(|id| tree_snapshot(self, &mut objects, id, recursive, options.paths))
            .transpose()?
            .unwrap_or_default();
        let new = tree_snapshot(self, &mut objects, new, recursive, options.paths)?;
        let before = stage_zero(&old);
        let after = stage_zero(&new);
        let mut rows = compare(&before, &after, &BTreeSet::new());
        if let Some(threshold) = options.renames {
            let changes = rows
                .iter()
                .filter(|row| {
                    row.old
                        .or(row.new)
                        .is_none_or(|endpoint| endpoint.mode != 0o040000)
                })
                .map(|row| DiffChange {
                    path: row.path.clone(),
                    code: row.status,
                    rename: None,
                    dissimilarity: None,
                })
                .collect::<Vec<_>>();
            let mut pairs = detect_renames(&changes, &before, &after, threshold, |entry| {
                Ok(diff_blob(&mut objects, entry)?.data)
            })?;
            let used = pairs
                .values()
                .map(|pair| pair.from.clone())
                .collect::<BTreeSet<_>>();
            rows.retain(|row| row.status != b'D' || !used.contains(&row.path));
            for row in &mut rows {
                if let Some(pair) = pairs.remove(&row.path) {
                    row.old = before
                        .get(pair.from.as_slice())
                        .map(|entry| endpoint(entry));
                    row.similarity = Some(pair.score);
                    row.from = Some(pair.from);
                    row.status = b'R';
                }
            }
        }
        rows.sort_by(|a, b| {
            order_path(&a.path, a.old, a.new).cmp(order_path(&b.path, b.old, b.new))
        });
        if options.stats {
            collect_stats(&mut objects, &mut rows, &mut BTreeMap::new())?;
        }
        Ok(TreeDiff { header, rows })
    }

    pub fn diff_index(
        &self,
        revision: &BStr,
        paths: &[Vec<u8>],
        cached: bool,
    ) -> Result<Vec<RawDiff>, Error> {
        self.diff_index_files(Some(revision), paths, cached, false)
    }

    pub fn diff_files(&self, paths: &[Vec<u8>]) -> Result<Vec<RawDiff>, Error> {
        self.diff_index_files(None, paths, false, false)
    }

    pub fn diff_index_files(
        &self,
        revision: Option<&BStr>,
        paths: &[Vec<u8>],
        cached: bool,
        stats: bool,
    ) -> Result<Vec<RawDiff>, Error> {
        validate_paths(paths)?;
        let index = self.index_entries()?;
        let common = self.common_anchor()?;
        let old = if let Some(revision) = revision {
            let mut objects = InspectionObjects::new(self, &common)?;
            let root = tree_root(self, &mut objects, self.resolve(revision)?)?;
            tree_snapshot(self, &mut objects, root, true, paths)?
        } else {
            index
                .iter()
                .filter(|row| !row.intent_to_add)
                .cloned()
                .collect()
        };
        let old = old
            .into_iter()
            .filter(|row| selected(paths, &row.path))
            .collect::<Vec<_>>();
        let before = stage_zero(&old);
        let mut target = Vec::new();
        let mut versions = BTreeMap::new();
        let mut conflicts = BTreeMap::new();
        let wt = if cached {
            None
        } else {
            self.inspection_execution_policy()?;
            Some(self.worktree_anchor()?)
        };
        let mut reader = wt
            .as_ref()
            .map(|wt| WorktreeRead::new(self, wt, &common, &index, []))
            .transpose()?;
        for row in index.iter().filter(|row| selected(paths, &row.path)) {
            if row.stage != 0 {
                let previous: &mut &IndexEntry =
                    conflicts.entry(row.path.as_slice()).or_insert(row);
                if row.stage == 2 {
                    *previous = row;
                }
            } else if let Some(reader) = &mut reader {
                if row.mode == 0o160000 && !row.skip_worktree && !row.assume_unchanged {
                    return Err(Error::UnsupportedCapability("submodule worktree status"));
                }
                match reader.change(row)? {
                    Some((_, Some(version))) => {
                        let mut current = row.clone();
                        current.mode = version.mode;
                        current.id = ObjectId::null(self.object_hash());
                        current.intent_to_add = false;
                        target.push(current);
                        if stats {
                            versions.insert(row.path.clone(), version);
                        }
                    }
                    Some((_, None)) => {}
                    None if !row.intent_to_add || revision.is_none() => target.push(row.clone()),
                    None => {}
                }
            } else {
                target.push(row.clone());
            }
        }
        let after = stage_zero(&target);
        let ignored = conflicts.keys().copied().collect();
        let mut rows = compare(&before, &after, &ignored);
        for (path, stage) in conflicts {
            let new = reader
                .as_mut()
                .map(|reader| reader.version(stage))
                .transpose()?
                .flatten()
                .map(|value| {
                    let mode = value.mode;
                    if stats {
                        versions.insert(path.to_vec(), value);
                    }
                    DiffEndpoint {
                        mode,
                        id: ObjectId::null(self.object_hash()),
                    }
                });
            let old = before.get(path).map(|entry| endpoint(entry));
            if revision.is_none() || cached {
                rows.push(raw(path, old, new, b'U'));
            }
            let worktree_old = if revision.is_none() {
                (stage.stage == 2).then(|| endpoint(stage))
            } else {
                old
            };
            if !cached && (revision.is_some() || worktree_old.is_some()) {
                let code = match (worktree_old, new) {
                    (None, Some(_)) => b'A',
                    (Some(_), None) => b'D',
                    (Some(old), Some(new)) if old.mode & 0o170000 != new.mode & 0o170000 => b'T',
                    (Some(_), Some(_)) => b'M',
                    (None, None) => continue,
                };
                rows.push(raw(path, worktree_old, new, code));
            }
        }
        rows.sort_by(|a, b| a.path.cmp(&b.path));
        if stats {
            let mut objects = InspectionObjects::new(self, &common)?;
            collect_stats(&mut objects, &mut rows, &mut versions)?;
        }
        Ok(rows)
    }
}

fn collect_stats(
    objects: &mut InspectionObjects,
    rows: &mut [RawDiff],
    versions: &mut BTreeMap<Vec<u8>, Version>,
) -> Result<(), Error> {
    objects.prefetch(rows.iter().flat_map(|row| {
        [row.old, row.new]
            .into_iter()
            .flatten()
            .filter(|endpoint| {
                !endpoint.id.is_null() && matches!(endpoint.mode, 0o100644 | 0o100755 | 0o120000)
            })
            .map(|endpoint| endpoint.id)
    }))?;
    for row in rows {
        if row.status == b'U' {
            return Err(Error::UnsupportedCapability(
                "diff statistics for an unmerged index",
            ));
        }
        let from = row.from.as_deref().unwrap_or(&row.path);
        let old = row
            .old
            .map(|endpoint| stat_blob(objects, from, endpoint))
            .transpose()?;
        let new = match row.new {
            Some(endpoint) if endpoint.id.is_null() => Some(
                versions
                    .remove(&row.path)
                    .ok_or(Error::Injected("diff statistics worktree version"))?,
            ),
            Some(endpoint) => Some(stat_blob(objects, &row.path, endpoint)?),
            None => None,
        };
        let path = row.from.as_ref().map_or_else(
            || row.path.clone(),
            |from| rename_stat_path(from, &row.path),
        );
        row.stat = Some(file_stat(path, old.as_ref(), new.as_ref()));
    }
    Ok(())
}

fn stat_blob(
    objects: &mut InspectionObjects,
    path: &[u8],
    endpoint: DiffEndpoint,
) -> Result<Version, Error> {
    diff_blob(
        objects,
        &IndexEntry {
            path: path.to_vec(),
            id: endpoint.id,
            mode: endpoint.mode,
            stage: 0,
            assume_unchanged: false,
            skip_worktree: false,
            intent_to_add: false,
        },
    )
}

pub(crate) fn tree_root(
    repo: &Repository,
    objects: &mut InspectionObjects,
    mut id: ObjectId,
) -> Result<ObjectId, Error> {
    for _ in 0..64 {
        let (kind, data) = objects.read(id)?;
        match kind {
            ObjectKind::Tree => return Ok(id),
            ObjectKind::Commit => {
                id = crate::inspection::object_link(&data, b"tree ", repo.object_hash())?
            }
            ObjectKind::Tag => {
                id = crate::inspection::object_link(&data, b"object ", repo.object_hash())?
            }
            actual => {
                return Err(Error::UnexpectedKind {
                    expected: ObjectKind::Tree,
                    actual,
                });
            }
        }
    }
    Err(Error::PeelLimit)
}

pub(crate) fn tree_snapshot(
    repo: &Repository,
    objects: &mut InspectionObjects,
    root: ObjectId,
    recursive: bool,
    paths: &[Vec<u8>],
) -> Result<Vec<IndexEntry>, Error> {
    let mut pending = vec![(Vec::<u8>::new(), root, 0)];
    let mut rows = Vec::new();
    let mut visited = 0;
    while let Some((directory, id, depth)) = pending.pop() {
        if depth >= 128 {
            return Err(Error::UnsupportedCapability("tree plumbing depth limit"));
        }
        let (kind, data) = objects.read(id)?;
        if kind != ObjectKind::Tree {
            return Err(Error::UnexpectedKind {
                expected: ObjectKind::Tree,
                actual: kind,
            });
        }
        for entry in decode_tree(&data, repo.object_hash())? {
            visited += 1;
            if visited > 1_000_000 {
                return Err(Error::UnsupportedCapability("tree plumbing entry limit"));
            }
            let mut path = [directory.as_slice(), entry.name].concat();
            validate_path(&path)?;
            let matches = selected(paths, &path);
            if entry.mode == TreeMode::Tree {
                let next = path.len();
                path.push(b'/');
                let child_selected = paths.iter().any(|spec| spec.starts_with(&path));
                if recursive || child_selected {
                    if matches || child_selected {
                        pending.push((path, entry.oid.into(), depth + 1));
                    }
                    continue;
                }
                path.truncate(next);
            }
            if matches {
                rows.push(IndexEntry {
                    path,
                    id: entry.oid.into(),
                    mode: tree_mode_bits(entry.mode),
                    stage: 0,
                    assume_unchanged: false,
                    skip_worktree: false,
                    intent_to_add: false,
                });
            }
        }
    }
    rows.sort_unstable_by(|a, b| a.path.cmp(&b.path));
    Ok(rows)
}

fn validate_paths(paths: &[Vec<u8>]) -> Result<(), Error> {
    crate::log_show::validate_pathspecs(paths)
}

fn selected(paths: &[Vec<u8>], path: &[u8]) -> bool {
    paths.is_empty() || paths.iter().any(|spec| matches_path(spec, path))
}

fn stage_zero(rows: &[IndexEntry]) -> BTreeMap<&[u8], &IndexEntry> {
    rows.iter()
        .filter(|row| row.stage == 0)
        .map(|row| (row.path.as_slice(), row))
        .collect()
}

fn endpoint(row: &IndexEntry) -> DiffEndpoint {
    DiffEndpoint {
        mode: row.mode,
        id: row.id,
    }
}

fn compare(
    before: &BTreeMap<&[u8], &IndexEntry>,
    after: &BTreeMap<&[u8], &IndexEntry>,
    conflicts: &BTreeSet<&[u8]>,
) -> Vec<RawDiff> {
    let paths = before
        .keys()
        .chain(after.keys())
        .copied()
        .collect::<BTreeSet<_>>();
    let mut rows = Vec::new();
    for path in paths.difference(conflicts) {
        let old = before.get(path).map(|row| endpoint(row));
        let new = after.get(path).map(|row| endpoint(row));
        match (old, new) {
            _ if old == new => {}
            (Some(old), Some(new)) if (old.mode == 0o040000) != (new.mode == 0o040000) => {
                rows.push(raw(path, Some(old), None, b'D'));
                rows.push(raw(path, None, Some(new), b'A'));
            }
            (Some(old), Some(new)) if old.mode & 0o170000 != new.mode & 0o170000 => {
                rows.push(raw(path, Some(old), Some(new), b'T'))
            }
            (Some(_), Some(_)) => rows.push(raw(path, old, new, b'M')),
            (None, Some(_)) => rows.push(raw(path, None, new, b'A')),
            (Some(_), None) => rows.push(raw(path, old, None, b'D')),
            (None, None) => {}
        }
    }
    rows
}

fn raw(path: &[u8], old: Option<DiffEndpoint>, new: Option<DiffEndpoint>, status: u8) -> RawDiff {
    RawDiff {
        path: path.to_vec(),
        from: None,
        old,
        new,
        status,
        similarity: None,
        stat: None,
    }
}

fn order_path(
    path: &[u8],
    old: Option<DiffEndpoint>,
    new: Option<DiffEndpoint>,
) -> impl Iterator<Item = u8> + '_ {
    let tree = old
        .or(new)
        .is_some_and(|endpoint| endpoint.mode == 0o040000);
    path.iter().copied().chain(tree.then_some(b'/'))
}
