use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet};

use crate::diff::WorktreeRead;
use crate::fsx::{Anchor, Kind};
use crate::inspection::{entries, validate_path};
use crate::{Error, IndexEntry, Repository};

#[derive(Debug, Clone, Copy, Default)]
pub enum UntrackedMode {
    None,
    #[default]
    Normal,
    All,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StatusEntry {
    pub path: Vec<u8>,
    pub index: u8,
    pub worktree: u8,
}

impl Repository {
    /// Compare anchored worktree content without trusting stat-cache matches.
    pub fn status(&self, untracked: UntrackedMode) -> Result<Vec<StatusEntry>, Error> {
        self.inspection_execution_policy()?;
        let wt = self.worktree_anchor()?;
        let git = self.git_dir_anchor()?;
        let common = self.common_anchor()?;
        let entries = entries(&*self.read_index_anchored(&git)?);
        if entries.iter().any(|entry| entry.mode == 0o160000) {
            return Err(Error::UnsupportedCapability("submodule worktree status"));
        }
        let head = self.head_entries(&git, &common)?;
        let staged = staged_changes(&head, &entries);
        let walk = walk_worktree(&wt)?;
        let mut worktree = WorktreeRead::new(
            self,
            &wt,
            &common,
            &entries,
            walk.iter()
                .filter(|item| item.kind == Kind::Dir && !item.nested)
                .map(|item| item.path.as_slice()),
        )?;
        let mut result: BTreeMap<Vec<u8>, StatusEntry> = staged
            .into_iter()
            .map(|(path, code)| {
                (
                    path.clone(),
                    StatusEntry {
                        path,
                        index: code,
                        worktree: b' ',
                    },
                )
            })
            .collect();
        let mut conflicts: BTreeMap<Vec<u8>, u8> = BTreeMap::new();
        for entry in &entries {
            if entry.stage > 0 {
                *conflicts.entry(entry.path.clone()).or_default() |= 1 << (entry.stage - 1);
            }
        }
        for (path, stages) in conflicts {
            let xy = match stages {
                1 => *b"DD",
                2 => *b"AU",
                3 => *b"UD",
                4 => *b"UA",
                5 => *b"DU",
                6 => *b"AA",
                _ => *b"UU",
            };
            result.insert(
                path.clone(),
                StatusEntry {
                    path,
                    index: xy[0],
                    worktree: xy[1],
                },
            );
        }
        for indexed in entries.iter().filter(|entry| entry.stage == 0) {
            let Some((code, _)) = worktree.change(indexed)? else {
                continue;
            };
            let path = &indexed.path;
            let entry = result.entry(path.clone()).or_insert_with(|| StatusEntry {
                path: path.clone(),
                index: b' ',
                worktree: b' ',
            });
            entry.worktree = code;
        }
        let untracked_paths = untracked_paths(&mut worktree, &entries, untracked, &walk)?;
        Ok(result
            .into_values()
            .chain(untracked_paths.into_iter().map(|path| StatusEntry {
                path,
                index: b'?',
                worktree: b'?',
            }))
            .collect())
    }

    pub(crate) fn inspection_execution_policy(&self) -> Result<(), Error> {
        let snapshot = self.inner.config_snapshot();
        let config = snapshot.plumbing();
        if config.string("core.attributesfile").is_some()
            || config.string("core.excludesfile").is_some()
        {
            return Err(Error::UnsupportedCapability(
                "custom attribute/ignore paths require a file-access policy",
            ));
        }
        if let Some(sections) = config.sections_by_name("filter") {
            for section in sections {
                for name in section.value_names() {
                    if ["clean", "smudge", "process"]
                        .iter()
                        .any(|key| name.eq_ignore_ascii_case(key))
                    {
                        return Err(Error::UnsupportedCapability(
                            "external conversion filters require an execution grant",
                        ));
                    }
                }
            }
        }
        Ok(())
    }
}

struct WalkEntry {
    path: Vec<u8>,
    parent: Option<usize>,
    kind: Kind,
    nested: bool,
}

/// Record anchored directory observations once. Ignored directories are
/// included so their metadata is checked, but nested repositories are opaque.
fn walk_worktree(anchor: &Anchor) -> Result<Vec<WalkEntry>, Error> {
    let mut entries = Vec::new();
    let mut pending = vec![None];
    while let Some(parent) = pending.pop() {
        let directory = parent.map_or(&[][..], |index: usize| {
            let item: &WalkEntry = &entries[index];
            item.path.as_slice()
        });
        for (name, kind) in anchor.read_dir(directory)? {
            if entries.len() >= 1_000_000 {
                return Err(Error::UnsupportedCapability(
                    "worktree inspection entry limit",
                ));
            }
            if name.eq_ignore_ascii_case(b".git") {
                continue;
            }
            // The parent path is owned by the walk and stays byte-exact.
            let directory = parent.map_or(&[][..], |index| entries[index].path.as_slice());
            let path = join(directory, &name);
            validate_path(&path)?;
            let nested = kind == Kind::Dir && anchor.lstat(&join(&path, b".git"))?.is_some();
            if kind == Kind::Dir && !nested {
                crate::write::failpoint("inspect.before-untracked-descend")?;
                pending.push(Some(entries.len()));
            }
            entries.push(WalkEntry {
                path,
                parent,
                kind,
                nested,
            });
        }
    }
    Ok(entries)
}

fn untracked_paths(
    worktree: &mut WorktreeRead<'_>,
    entries: &[IndexEntry],
    mode: UntrackedMode,
    walk: &[WalkEntry],
) -> Result<BTreeSet<Vec<u8>>, Error> {
    let mut untracked = BTreeSet::new();
    if matches!(mode, UntrackedMode::None) {
        return Ok(untracked);
    }
    let ignorecase = worktree.ignorecase;
    let indexed: BTreeSet<_> = entries
        .iter()
        .map(|entry| untracked_key(&entry.path, ignorecase))
        .collect();
    let mut states = Vec::with_capacity(walk.len());
    for (index, item) in walk.iter().enumerate() {
        let (parent_ignored, mut collapsed) = item.parent.map_or((false, None), |i| states[i]);
        let is_dir = item.kind == Kind::Dir;
        let ignored = parent_ignored || worktree.is_ignored(&item.path, is_dir)?;
        if is_dir && collapsed.is_none() && matches!(mode, UntrackedMode::Normal) {
            let mut prefix = untracked_key(&item.path, ignorecase).into_owned();
            prefix.push(b'/');
            if !indexed
                .range::<[u8], _>((
                    std::ops::Bound::Included(prefix.as_slice()),
                    std::ops::Bound::Unbounded,
                ))
                .next()
                .is_some_and(|candidate| candidate.starts_with(&prefix))
            {
                collapsed = Some(index);
            }
        }
        states.push((ignored, collapsed));
        let observable = item.nested || matches!(item.kind, Kind::File { .. } | Kind::Symlink);
        if !ignored
            && observable
            && !indexed.contains(untracked_key(&item.path, ignorecase).as_ref())
        {
            let mut path = collapsed.map_or(&item.path, |i| &walk[i].path).clone();
            if collapsed.is_some() || item.nested {
                path.push(b'/');
            }
            untracked.insert(path);
        }
    }
    Ok(untracked)
}

fn untracked_key(path: &[u8], ignorecase: bool) -> Cow<'_, [u8]> {
    if ignorecase {
        Cow::Owned(
            path.iter()
                .copied()
                .map(rgit_kernel::path::fold_ascii)
                .collect(),
        )
    } else {
        Cow::Borrowed(path)
    }
}

pub(crate) fn join(parent: &[u8], name: &[u8]) -> Vec<u8> {
    if parent.is_empty() {
        name.to_vec()
    } else {
        [parent, b"/", name].concat()
    }
}

/// Inspect each parent from the held root. A tracked path behind a link is
/// refused, while a missing parent or one replaced by a file is a deletion.
pub(crate) fn tracked_parents(
    anchor: &Anchor,
    path: &[u8],
    mut visit: impl FnMut(&[u8]) -> Result<(), Error>,
) -> Result<bool, Error> {
    validate_path(path)?;
    for (offset, &byte) in path.iter().enumerate() {
        if byte != b'/' {
            continue;
        }
        let parent = &path[..offset];
        match anchor.lstat(parent)?.map(|meta| meta.kind) {
            Some(Kind::Dir) => visit(parent)?,
            Some(Kind::Symlink) => {
                return Err(Error::UnsupportedCapability("symlinked tracked parent"));
            }
            Some(Kind::Other) => {
                return Err(Error::UnsupportedCapability(
                    "special tracked worktree file",
                ));
            }
            _ => return Ok(false),
        }
    }
    Ok(true)
}

pub(crate) fn staged_changes(head: &[IndexEntry], index: &[IndexEntry]) -> Vec<(Vec<u8>, u8)> {
    let head: BTreeMap<_, _> = head
        .iter()
        .map(|entry| (entry.path.clone(), entry))
        .collect();
    let staged: BTreeMap<_, _> = index
        .iter()
        .filter(|entry| entry.stage == 0 && !entry.intent_to_add)
        .map(|entry| (entry.path.clone(), entry))
        .collect();
    let conflicted: BTreeSet<_> = index
        .iter()
        .filter(|entry| entry.stage != 0)
        .map(|entry| &entry.path)
        .collect();
    head.keys()
        .chain(staged.keys())
        .collect::<BTreeSet<_>>()
        .into_iter()
        .filter_map(|path| {
            if conflicted.contains(path) {
                return None;
            }
            let code = match (head.get(path), staged.get(path)) {
                (None, Some(_)) => b'A',
                (Some(_), None) => b'D',
                (Some(old), Some(new)) if old.mode & 0o170000 != new.mode & 0o170000 => b'T',
                (Some(old), Some(new)) if old.id != new.id || old.mode != new.mode => b'M',
                _ => return None,
            };
            Some((path.clone(), code))
        })
        .collect()
}
