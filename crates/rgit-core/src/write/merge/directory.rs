use std::{
    collections::{BTreeMap, BTreeSet},
    ops::Bound,
};

use crate::{Error, IndexEntry, Repository};

use super::super::{branch::parents, switch::exclusive_names};
use super::{Leaf, Stages, Tree};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum Policy {
    Disabled,
    Move,
    Conflict,
}

impl Repository {
    pub(super) fn renames_enabled(&self) -> Result<bool, Error> {
        Ok(match self.config_bool("merge.renames")? {
            Some(enabled) => enabled,
            None if self.config_value("diff.renames") == Some(b"copies") => true,
            None => self.config_bool("diff.renames")?.unwrap_or(true),
        })
    }

    pub(super) fn directory_renames(&self) -> Result<Policy, Error> {
        if self
            .config_value("merge.directoryRenames")
            .is_none_or(|value| value.eq_ignore_ascii_case(b"conflict"))
        {
            return Ok(Policy::Conflict);
        }
        Ok(
            if self.config_bool("merge.directoryRenames")?.unwrap_or(false) {
                Policy::Move
            } else {
                Policy::Disabled
            },
        )
    }

    /// Configured `merge.renameLimit`, falling back to `diff.renameLimit`.
    /// Zero means unlimited.
    pub(super) fn merge_rename_limit(&self) -> Result<usize, Error> {
        for (key, label) in [
            ("merge.renamelimit", "merge.renameLimit"),
            ("diff.renamelimit", "diff.renameLimit"),
        ] {
            if let Some(raw) = self.config_cow(key) {
                let parsed = crate::store::config_query::parse_integer(&raw)
                    .map_err(|_| Error::UnsupportedCapability(label))?;
                return Ok(if parsed <= 0 {
                    0
                } else {
                    usize::try_from(parsed).unwrap_or(0)
                });
            }
        }
        Ok(0)
    }
}

pub(in crate::write) struct Movement {
    pub(in crate::write) from: Vec<u8>,
    pub(in crate::write) to: Vec<u8>,
    pub(in crate::write) ours: bool,
    pub(in crate::write) conflict: bool,
}

impl Movement {
    /// Only coalesce independently added destinations with identical
    /// content and mode. Never replace an unresolved entry.
    pub(in crate::write) fn relocate(
        &self,
        tree: &mut Tree,
        conflicts: &mut BTreeMap<Vec<u8>, Stages>,
    ) -> bool {
        let Some(&leaf) = tree.get(&self.from) else {
            return false;
        };
        let existing = tree.get(&self.to).copied();
        if conflicts.contains_key(&self.from)
            || conflicts.contains_key(&self.to)
            || existing.is_some_and(|other| other != leaf)
        {
            return false;
        }
        tree.remove(&self.from);
        tree.insert(self.to.clone(), leaf);
        if self.conflict {
            conflicts.insert(
                self.to.clone(),
                Stages {
                    base: None,
                    ours: self.ours.then_some(leaf).or(existing),
                    theirs: (!self.ours).then_some(leaf).or(existing),
                },
            );
        }
        true
    }
}

pub(in crate::write) type Pairs = BTreeMap<Vec<u8>, Vec<u8>>;

#[derive(Default)]
pub(in crate::write) struct Renames {
    pub(in crate::write) left: Pairs,
    pub(in crate::write) right: Pairs,
    pub(in crate::write) moves: Vec<Movement>,
}

/// Plans directory-rename relocations of paths one side added under a
/// directory the other side renamed, following `merge.directoryRenames`.
pub(in crate::write) fn renames(
    repo: &Repository,
    base: &Tree,
    left: &Tree,
    right: &Tree,
    rename_threshold: Option<u8>,
    mut read: impl FnMut(&IndexEntry) -> Result<Vec<u8>, Error>,
) -> Result<Renames, Error> {
    let threshold = match rename_threshold {
        Some(0) => return Ok(Renames::default()),
        Some(n) => n,
        None if !repo.renames_enabled()? => return Ok(Renames::default()),
        None => 50,
    };
    if threshold > 100 {
        return Err(Error::UnsupportedCapability("rename threshold above 100%"));
    }
    let [left_removed, left_added] = exclusive_names(base, left);
    let [right_removed, right_added] = exclusive_names(base, right);
    let policy = repo.directory_renames()?;
    // A move matters only if the other side changed the file, or added files
    // to a directory that the move may have carried away.
    let changed = |other: &Tree, path: &[u8]| other.get(path) != base.get(path);
    let (left_emptied, right_emptied) = match policy {
        Policy::Disabled => Default::default(),
        Policy::Move | Policy::Conflict => (
            emptied(base, left, &right_added),
            emptied(base, right, &left_added),
        ),
    };
    let rename_limit = repo.merge_rename_limit()?;
    let mut result = Renames {
        left: detect(
            &left_removed,
            &left_added,
            threshold,
            rename_limit,
            |path| changed(right, path) || under(&left_emptied, path),
            &mut read,
        )?,
        right: detect(
            &right_removed,
            &right_added,
            threshold,
            rename_limit,
            |path| changed(left, path) || under(&right_emptied, path),
            &mut read,
        )?,
        moves: Vec::new(),
    };
    let conflict = match policy {
        Policy::Disabled => {
            result.keep_changed(base, left, right);
            return Ok(result);
        }
        Policy::Move => false,
        Policy::Conflict => true,
    };
    let mut moves = Vec::new();
    let mut destinations = BTreeSet::new();
    let mut ambiguous = BTreeSet::new();
    for (ours, added, new, renamed, pairs) in [
        (true, left, &left_added, right, &result.right),
        (false, right, &right_added, left, &result.left),
    ] {
        if pairs.is_empty() {
            continue;
        }
        let emptied = if ours { &right_emptied } else { &left_emptied };
        let directories = directories(renamed, pairs);
        for path in new
            .iter()
            .map(|(path, _)| *path)
            .filter(|path| !renamed.contains_key(*path))
        {
            // A direct addition triggers relocation below the emptied
            // ancestor. Use the most specific mapping established there.
            if !under(emptied, path) {
                continue;
            }
            let Some((old, new)) = parents(path)
                .rev()
                .find_map(|part| directories.get_key_value(part))
            else {
                continue;
            };
            let suffix = &path[old.len() + 1..];
            let to = if new.is_empty() {
                suffix.to_vec()
            } else {
                [new.as_slice(), b"/", suffix].concat()
            };
            // A collapsed tree is a directory, not an occupied file.
            // merge-tree will expose its children for the D/F check.
            // Both sides can independently add the very same file under
            // the old and new directory names. Retain both stages at the
            // new location when the directory move needs confirmation.
            if added.get(&to).is_some_and(|leaf| leaf.mode != 0o040000)
                || renamed.get(&to).is_some_and(|leaf| {
                    leaf.mode != 0o040000
                        && (base.contains_key(&to) || Some(leaf) != added.get(path))
                })
            {
                continue;
            }
            if !destinations.insert(to.clone()) {
                ambiguous.insert(to.clone());
            }
            moves.push(Movement {
                from: path.clone(),
                to,
                ours,
                conflict,
            });
        }
    }
    moves.retain(|movement| !ambiguous.contains(&movement.to));
    result.moves = moves;
    result.keep_changed(base, left, right);
    Ok(result)
}

impl Renames {
    /// Drop each pair whose source the other side left alone: the merge takes
    /// the removal and the addition as they are.
    fn keep_changed(&mut self, base: &Tree, left: &Tree, right: &Tree) {
        self.left
            .retain(|from, _| right.get(from) != base.get(from));
        self.right
            .retain(|from, _| left.get(from) != base.get(from));
    }
}

/// The directories of `base` that no longer exist on `side`, but in which the
/// other side `added` files.
fn emptied<'a>(base: &Tree, side: &Tree, added: &[(&'a Vec<u8>, &Leaf)]) -> BTreeSet<&'a [u8]> {
    let holds = |tree: &Tree, dir: &[u8]| {
        let prefix = [dir, b"/"].concat();
        tree.range::<[u8], _>((Bound::Included(prefix.as_slice()), Bound::Unbounded))
            .next()
            .is_some_and(|(path, _)| path.starts_with(&prefix))
    };
    let mut seen = BTreeSet::new();
    let mut found = BTreeSet::new();
    for (path, _) in added {
        // A file in an entirely new child directory does not by itself
        // trigger a relocation of the parent. Once a direct addition
        // triggers it, the other additions below that parent follow too.
        let dir = parent(path);
        if !dir.is_empty() && seen.insert(dir) && !holds(side, dir) && holds(base, dir) {
            found.insert(dir);
        }
    }
    found
}

fn under(directories: &BTreeSet<&[u8]>, path: &[u8]) -> bool {
    !directories.is_empty() && parents(path).any(|dir| directories.contains(dir))
}

fn detect(
    removed: &[(&Vec<u8>, &Leaf)],
    added: &[(&Vec<u8>, &Leaf)],
    threshold: u8,
    rename_limit: usize,
    relevant: impl Fn(&[u8]) -> bool,
    mut read: impl FnMut(&IndexEntry) -> Result<Vec<u8>, Error>,
) -> Result<BTreeMap<Vec<u8>, Vec<u8>>, Error> {
    let convert = |rows: &[(&Vec<u8>, &Leaf)]| -> Vec<_> {
        rows.iter()
            .filter(|(_, leaf)| leaf.mode != crate::submodule::GITLINK)
            .map(|&(path, leaf)| IndexEntry {
                path: path.clone(),
                mode: leaf.mode,
                id: leaf.oid.into(),
                stage: 0,
                assume_unchanged: false,
                skip_worktree: false,
                intent_to_add: false,
            })
            .collect()
    };
    let removed = convert(removed);
    let added = convert(added);
    if removed.is_empty() || added.is_empty() {
        return Ok(BTreeMap::new());
    }
    // Exact matches can consume an otherwise irrelevant source. Only
    // after that pass can we restrict inexact comparisons to paths the
    // other side changed. Use the diff engine's full score and four
    // candidate slots to arbitrate competing inexact destinations.
    let mut pairs = crate::rename::detect_merge(
        &removed.iter().collect::<Vec<_>>(),
        &added.iter().collect::<Vec<_>>(),
        100,
        |_| true,
        &mut read,
    )?;
    if threshold < 100 {
        let used = pairs
            .values()
            .map(|pair| &pair.from)
            .collect::<BTreeSet<_>>();
        let sources = removed
            .iter()
            .filter(|e| !used.contains(&e.path) && relevant(&e.path))
            .collect::<Vec<_>>();
        let targets = added
            .iter()
            .filter(|e| !pairs.contains_key(&e.path))
            .collect::<Vec<_>>();
        if !sources.is_empty() && !targets.is_empty() {
            let matrix_ok = rename_limit == 0
                || (sources.len() as u128).saturating_mul(targets.len() as u128)
                    <= (rename_limit as u128).saturating_mul(rename_limit as u128);
            if matrix_ok {
                let more = if sources.len().saturating_mul(targets.len()) > 1_000_000 {
                    crate::rename::detect_merge(&sources, &targets, threshold, |_| true, read)?
                } else {
                    let mut limit = crate::rename::Limit::new(rename_limit);
                    crate::rename::detect_limited(
                        &sources,
                        &targets,
                        threshold,
                        crate::rename::Mode::Renames,
                        &mut limit,
                        read,
                    )?
                };
                pairs.extend(more);
            }
        }
    }
    Ok(pairs
        .into_iter()
        .map(|(to, pair)| (pair.from, to))
        .collect())
}

fn directories(side: &Tree, pairs: &Pairs) -> Pairs {
    let mut votes: BTreeMap<Vec<u8>, BTreeMap<Vec<u8>, usize>> = BTreeMap::new();
    for (from, to) in pairs {
        let (mut old, mut new) = (from.as_slice(), to.as_slice());
        loop {
            let shared = basename(old) == basename(new);
            (old, new) = (parent(old), parent(new));
            if old.is_empty() || old == new {
                break;
            }
            *votes
                .entry(old.to_vec())
                .or_default()
                .entry(new.to_vec())
                .or_default() += 1;
            if !shared || new.is_empty() {
                break;
            }
        }
    }
    votes
        .into_iter()
        .filter_map(|(old, votes)| {
            let prefix = [old.as_slice(), b"/"].concat();
            if side
                .range(prefix.clone()..)
                .next()
                .is_some_and(|(path, _)| path.starts_with(&prefix))
            {
                return None;
            }
            let mut ranked: Vec<_> = votes.into_iter().collect();
            ranked.sort_unstable_by_key(|(_, count)| std::cmp::Reverse(*count));
            if ranked.len() > 1 && ranked[0].1 == ranked[1].1 {
                return None;
            }
            ranked.into_iter().next().map(|(new, _)| (old, new))
        })
        .collect()
}

pub(super) fn parent(path: &[u8]) -> &[u8] {
    path.iter()
        .rposition(|&byte| byte == b'/')
        .map_or(&[], |slash| &path[..slash])
}

pub(super) fn basename(path: &[u8]) -> &[u8] {
    path.rsplit(|&byte| byte == b'/').next().unwrap_or(path)
}
