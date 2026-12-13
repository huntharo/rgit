use std::collections::{BTreeMap, BTreeSet};

use crate::{Error, IndexEntry, Repository};

use super::{Leaf, Tree};

#[derive(Clone, Copy, Eq, PartialEq)]
pub(super) enum Policy {
    Disabled,
    Move,
    Conflict,
}

impl Repository {
    fn renames_enabled(&self) -> Result<bool, Error> {
        Ok(match self.config_bool("merge.renames")? {
            Some(enabled) => enabled,
            None if self.config_value("diff.renames") == Some(b"copies") => true,
            None => self.config_bool("diff.renames")?.unwrap_or(true),
        })
    }

    fn directory_renames(&self) -> Result<Policy, Error> {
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
}

pub(in crate::write) struct Movement {
    pub(in crate::write) from: Vec<u8>,
    pub(in crate::write) to: Vec<u8>,
    pub(in crate::write) ours: bool,
    pub(in crate::write) conflict: bool,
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
    let mut result = Renames {
        left: detect(base, left, threshold, &mut read)?,
        right: detect(base, right, threshold, &mut read)?,
        moves: Vec::new(),
    };
    let conflict = match repo.directory_renames()? {
        Policy::Disabled => return Ok(result),
        Policy::Move => false,
        Policy::Conflict => true,
    };
    let mut moves = Vec::new();
    let mut destinations = BTreeSet::new();
    let mut ambiguous = BTreeSet::new();
    for (ours, added, renamed, pairs) in [
        (true, left, right, &result.right),
        (false, right, left, &result.left),
    ] {
        let directories = directories(renamed, pairs);
        for path in added
            .keys()
            .filter(|path| !base.contains_key(*path) && !renamed.contains_key(*path))
        {
            let Some((old, new)) = super::super::branch::parents(path)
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
            if renamed.contains_key(&to) || added.contains_key(&to) {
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
    Ok(result)
}

fn detect(
    base: &Tree,
    side: &Tree,
    threshold: u8,
    read: impl FnMut(&IndexEntry) -> Result<Vec<u8>, Error>,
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
    let removed: Vec<_> = base
        .iter()
        .filter(|(path, leaf)| leaf.mode != crate::submodule::GITLINK && !side.contains_key(*path))
        .map(|(path, leaf)| convert(path, leaf))
        .collect();
    let added: Vec<_> = side
        .iter()
        .filter(|(path, leaf)| leaf.mode != crate::submodule::GITLINK && !base.contains_key(*path))
        .map(|(path, leaf)| convert(path, leaf))
        .collect();
    if removed.is_empty() || added.is_empty() {
        return Ok(BTreeMap::new());
    }
    let pairs = crate::rename::detect(
        &removed.iter().collect::<Vec<_>>(),
        &added.iter().collect::<Vec<_>>(),
        threshold,
        read,
    )?;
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

fn parent(path: &[u8]) -> &[u8] {
    path.iter()
        .rposition(|&byte| byte == b'/')
        .map_or(&[], |slash| &path[..slash])
}

fn basename(path: &[u8]) -> &[u8] {
    path.rsplit(|&byte| byte == b'/').next().unwrap_or(path)
}
