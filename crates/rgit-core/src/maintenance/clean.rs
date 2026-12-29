use std::collections::{BTreeMap, BTreeSet};

use crate::{
    Error, Repository,
    fsx::{Anchor, FileId, Kind, Meta},
    inspection::validate_path,
    status::join,
    store::{
        discover::Settings,
        ignore::{IgnoreCache, IgnoreRules},
    },
    write::{LockFile, failpoint},
};

use super::{MAX_METADATA, MAX_OBJECTS, changed, check_file};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum CleanMode {
    DryRun,
    Remove,
}

#[derive(Clone, Copy, Debug)]
pub struct CleanOptions {
    pub mode: CleanMode,
    pub directories: bool,
    pub include_ignored: bool,
    pub only_ignored: bool,
}

impl Repository {
    /// List or remove untracked entries within a worktree-relative directory.
    pub fn clean(&self, prefix: &[u8], options: CleanOptions) -> Result<Vec<Vec<u8>>, Error> {
        self.clean_with_excludes(prefix, options, &[])
    }

    /// Command-line exclusions have precedence over standard rules, even under -x.
    pub fn clean_with_excludes(
        &self,
        prefix: &[u8],
        options: CleanOptions,
        excludes: &[&[u8]],
    ) -> Result<Vec<Vec<u8>>, Error> {
        self.clean_selected(prefix, options, excludes, |paths| {
            Ok(vec![true; paths.len()])
        })
    }

    /// Match interactive filter patterns against the displayed candidates.
    pub fn clean_exclusions(&self, paths: &[&[u8]], patterns: &[u8]) -> Result<Vec<bool>, Error> {
        let fold = self.inner.settings().ignore_case;
        let rules = IgnoreRules::new(patterns, fold);
        let mut budget = crate::store::glob::budget();
        paths
            .iter()
            .map(|path| Ok(rules.excluded(path, fold, &mut budget)?))
            .collect()
    }

    /// Let the caller narrow the reported candidates before taking the index
    /// lock. Keep the original identities and metadata throughout the prompt.
    pub fn clean_selected(
        &self,
        prefix: &[u8],
        options: CleanOptions,
        excludes: &[&[u8]],
        select: impl FnOnce(&[Vec<u8>]) -> Result<Vec<bool>, Error>,
    ) -> Result<Vec<Vec<u8>>, Error> {
        let _fsync = self.enter_fsync_policy()?;
        if options.include_ignored && options.only_ignored {
            return Err(Error::UnsupportedCapability(
                "clean cannot combine -x and -X",
            ));
        }
        if !prefix.is_empty() {
            validate_path(prefix)?;
        }
        if !options.include_ignored && self.config_value("core.excludesfile").is_some() {
            return Err(Error::UnsupportedCapability("core.excludesFile"));
        }
        let root = self.worktree_anchor()?;
        let git = self.git_dir_anchor()?;
        let previous = (options.mode == CleanMode::Remove)
            .then(|| crate::store::read_optional(&git, b"index", MAX_METADATA))
            .transpose()?;
        let index = self.read_index_anchored(&git)?;

        // Resolve tracked names through the host filesystem too. This protects
        // spellings that alias under filesystem case or Unicode folding.
        let mut tracked = BTreeSet::new();
        let mut tracked_dirs = BTreeSet::new();
        let settings = self.inner.settings();
        let mut tracked_paths = BTreeSet::new();
        let mut tracked_dir_paths = BTreeSet::new();
        // Keep the common prefix of adjacent sorted paths open during
        // dry runs. Removal still resolves every binding independently.
        let mut held: Vec<(&[u8], Anchor)> = Vec::new();
        for entry in &index.entries {
            tracked_paths.insert(path_key(&entry.path, settings));
            for (offset, _) in entry
                .path
                .iter()
                .enumerate()
                .filter(|&(_, &byte)| byte == b'/')
            {
                tracked_dir_paths.insert(path_key(&entry.path[..offset], settings));
            }
            while held
                .last()
                .is_some_and(|(prefix, _)| !entry.path.starts_with(prefix))
            {
                held.pop();
            }
            let start = held.last().map_or(0, |(prefix, _)| prefix.len());
            let mut end = start;
            let mut parts = entry.path[start..].split(|&byte| byte == b'/').peekable();
            while let Some(part) = parts.next() {
                let directory = held.last().map_or(&root, |(_, dir)| dir);
                let Some(meta) = directory.lstat(part)? else {
                    break;
                };
                if parts.peek().is_none() || meta.kind != Kind::Dir {
                    tracked.insert(id(meta.id));
                    break;
                }
                tracked_dirs.insert(id(meta.id));
                let child = directory.sub(part)?;
                if child.id()? != meta.id {
                    return Err(changed("tracked directory"));
                }
                end += part.len() + 1;
                held.push((&entry.path[..end], child));
            }
            if options.mode != CleanMode::DryRun || !cfg!(unix) {
                held.clear();
            }
        }
        drop(held);
        let start = if prefix.is_empty() {
            None
        } else {
            Some(root.sub(prefix)?)
        };
        let start_anchor = start.as_ref().unwrap_or(&root);
        if excludes.iter().any(|rule| rule.contains(&b'\n')) {
            return Err(Error::UnsupportedCapability("multiline clean exclusion"));
        }
        let mut plan = Plan {
            excludes: IgnoreRules::new(&excludes.join(&b'\n'), settings.ignore_case),
            repo: self,
            options,
            root: &root,
            tracked,
            tracked_dirs,
            tracked_paths,
            tracked_dir_paths,
            settings,
            ignore: IgnoreCache::default(),
            directories: BTreeMap::new(),
            entries: Vec::new(),
        };
        if start.is_some() {
            let mut parent = prefix;
            loop {
                let dir = root.sub(parent)?;
                if nested(&dir)?
                    || plan.tracked_paths.contains(&path_key(parent, settings))
                    || plan.tracked.contains(&id(dir.id()?))
                {
                    return Ok(Vec::new());
                }
                plan.directories.insert(parent.to_vec(), dir.id()?);
                let Some(end) = parent.iter().rposition(|&c| c == b'/') else {
                    break;
                };
                parent = &parent[..end];
            }
        }
        plan.directories.insert(Vec::new(), root.id()?);
        plan.walk(start_anchor, prefix)?;
        let mut paths = plan.report();
        let selected = select(&paths)?;
        if selected.len() != paths.len() {
            return Err(Error::UnsupportedCapability("invalid clean selection"));
        }
        if selected.iter().any(|&keep| !keep) {
            let mut selection = selected.into_iter();
            paths.retain(|_| selection.next() == Some(true));
            if paths.is_empty() {
                return Ok(paths);
            }
            let allowed: BTreeSet<&[u8]> = paths
                .iter()
                .map(|p| p.strip_suffix(b"/").unwrap_or(p))
                .collect();
            for entry in &mut plan.entries {
                entry.remove &= allowed.contains(entry.path.as_slice())
                    || entry
                        .path
                        .iter()
                        .enumerate()
                        .any(|(i, &b)| b == b'/' && allowed.contains(&entry.path[..i]));
            }
        }
        if let Some(previous) = previous {
            let lock = LockFile::acquire_at(&git, b"index", crate::fsx::FsyncComponent::Index)?;
            if previous != crate::store::read_optional(&git, b"index", MAX_METADATA)? {
                return Err(changed("index"));
            }
            failpoint("maintenance.clean-before-remove")?;
            plan.apply(&lock)?;
        }
        Ok(paths)
    }
}

#[derive(Clone)]
struct Entry {
    path: Vec<u8>,
    meta: Meta,
    remove: bool,
}

struct Plan<'a> {
    repo: &'a Repository,
    options: CleanOptions,
    root: &'a Anchor,
    tracked: BTreeSet<(u64, u128)>,
    tracked_dirs: BTreeSet<(u64, u128)>,
    tracked_paths: BTreeSet<Vec<u8>>,
    tracked_dir_paths: BTreeSet<Vec<u8>>,
    settings: Settings,
    ignore: IgnoreCache,
    excludes: IgnoreRules,
    directories: BTreeMap<Vec<u8>, FileId>,
    entries: Vec<Entry>,
}

impl Plan<'_> {
    fn walk(&mut self, start: &Anchor, prefix: &[u8]) -> Result<(), Error> {
        let mut todo = vec![(prefix.to_vec(), start.id()?, None)];
        while let Some((path, identity, entry)) = todo.pop() {
            let held;
            let dir = if entry.is_none() {
                start
            } else {
                held = self.root.sub(&path)?;
                &held
            };
            if dir.id()? != identity {
                return Err(changed("clean directory"));
            }
            if entry.is_some() && nested(dir)? {
                continue;
            }
            self.directories.insert(path.clone(), identity);
            for (name, kind) in dir.read_dir(b"")? {
                if self.entries.len() >= MAX_OBJECTS {
                    return Err(crate::store::Error::Limit("clean worktree entries").into());
                }
                let relative = join(&path, &name);
                // Retain a marker so a directory containing metadata can
                // never be included in a recursively removable group.
                let Some(meta) = dir.lstat(&name)? else {
                    continue;
                };
                if meta.kind != kind {
                    return Err(changed("clean entry"));
                }
                let mut remove = false;
                let is_dir = kind == Kind::Dir;
                if !name.eq_ignore_ascii_case(b".git") {
                    validate_path(&relative)?;
                    let spelling = path_key(&relative, self.settings);
                    if !self.tracked.contains(&id(meta.id))
                        && !self.tracked_paths.contains(&spelling)
                        && kind != Kind::Other
                    {
                        let ignored = self
                            .ignore
                            .matching_with(
                                &self.repo.inner,
                                &relative,
                                is_dir,
                                (!self.options.include_ignored, None),
                                Some(&self.excludes),
                                &[],
                            )?
                            .is_some_and(|rule| rule.ignored);
                        let selected = ignored == self.options.only_ignored;
                        if is_dir {
                            let indexed = self.tracked_dirs.contains(&id(meta.id))
                                || self.tracked_dir_paths.contains(&spelling);
                            if indexed
                                || (self.options.directories
                                    && (selected || self.options.only_ignored))
                            {
                                todo.push((relative.clone(), meta.id, Some(self.entries.len())));
                            }
                            // A directory remains if it contains any retained
                            // child, even when the child was created after planning.
                            remove = self.options.directories && selected && !indexed;
                        } else {
                            remove = selected;
                        }
                    }
                }
                self.entries.push(Entry {
                    path: relative,
                    meta,
                    remove,
                });
            }
        }
        let mut retained_parents = BTreeSet::new();
        for entry in self.entries.iter_mut().rev() {
            if entry.meta.kind == Kind::Dir
                && (!self.directories.contains_key(&entry.path)
                    || retained_parents.contains(&entry.path))
            {
                entry.remove = false;
            }
            if !entry.remove {
                retained_parents.insert(parent(&entry.path).to_vec());
            }
        }
        Ok(())
    }

    fn report(&self) -> Vec<Vec<u8>> {
        let directories: BTreeSet<&[u8]> = self
            .entries
            .iter()
            .filter(|entry| entry.remove && entry.meta.kind == Kind::Dir)
            .map(|entry| entry.path.as_slice())
            .collect();
        let mut paths = Vec::new();
        for entry in self.entries.iter().filter(|entry| entry.remove) {
            let mut relative = entry.path.clone();
            let hidden = relative
                .iter()
                .enumerate()
                .any(|(i, &byte)| byte == b'/' && directories.contains(&relative[..i]));
            if !hidden {
                if entry.meta.kind == Kind::Dir {
                    relative.push(b'/');
                }
                paths.push(relative);
            }
        }
        paths.sort_unstable();
        paths
    }

    fn apply(&self, lock: &LockFile<'_>) -> Result<(), Error> {
        for entry in self.entries.iter().rev().filter(|entry| entry.remove) {
            let path = parent(&entry.path);
            let mut directory = self.root;
            let mut anchors = Vec::new();
            let mut end = 0;
            for part in path.split(|&b| b == b'/').filter(|part| !part.is_empty()) {
                let held = directory.sub(part)?;
                end += part.len();
                if self.directories.get(&path[..end]) != Some(&held.id()?) || nested(&held)? {
                    return Err(changed("clean directory"));
                }
                anchors.push(held);
                directory = anchors.last().ok_or_else(|| changed("clean directory"))?;
                end += 1;
            }
            let leaf = entry.path.rsplit(|&b| b == b'/').next().unwrap_or_default();
            lock.confirm_ownership()?;
            if entry.meta.kind == Kind::Dir {
                // Removing children changes directory timestamps.
                if directory.lstat(leaf)?.map(|meta| meta.id) != Some(entry.meta.id) {
                    return Err(changed("clean directory"));
                }
                directory.rmdir(leaf)?;
            } else {
                check_file(directory, leaf, Some(entry.meta))?;
                directory.unlink(leaf)?;
            }
            directory.sync_component(crate::fsx::FsyncComponent::Worktree)?;
        }
        Ok(())
    }
}

fn parent(path: &[u8]) -> &[u8] {
    path.iter()
        .rposition(|&b| b == b'/')
        .map_or(&[], |i| &path[..i])
}

fn id(id: FileId) -> (u64, u128) {
    (id.volume, id.index)
}

fn path_key(path: &[u8], settings: Settings) -> Vec<u8> {
    use unicode_normalization::UnicodeNormalization;
    if let Ok(text) = std::str::from_utf8(path)
        && (settings.ignore_case || settings.precompose_unicode)
    {
        let text = if settings.ignore_case {
            text.to_lowercase()
        } else {
            text.to_owned()
        };
        if settings.precompose_unicode {
            return text.nfc().collect::<String>().into_bytes();
        }
        return text.into_bytes();
    }
    if settings.ignore_case {
        path.to_ascii_lowercase()
    } else {
        path.to_vec()
    }
}

fn nested(dir: &Anchor) -> Result<bool, Error> {
    Ok(dir.lstat(b".git")?.is_some()
        || (dir.lstat(b"HEAD")?.is_some()
            && dir.lstat(b"objects")?.is_some()
            && dir.lstat(b"refs")?.is_some()))
}
