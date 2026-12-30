use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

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
        let index = self.read_index_view(&git)?;

        // Resolve tracked names through the host filesystem when filesystem
        // case or Unicode folding can alias distinct spellings.
        let settings = self.inner.settings();
        let resolve_inodes = settings.ignore_case
            || settings.precompose_unicode
            || cfg!(any(target_os = "macos", target_os = "windows"));
        let mut tracked = HashSet::new();
        let mut tracked_dirs = HashSet::new();
        let mut tracked_paths = HashSet::with_capacity(index.len());
        let mut tracked_dir_paths = HashSet::new();
        let mut tracked_inodes: HashMap<(u32, u32), Vec<&[u8]>> = if !resolve_inodes {
            HashMap::with_capacity(index.len())
        } else {
            HashMap::new()
        };
        // Keep the common prefix of adjacent sorted paths open during
        // dry runs. Removal still resolves every binding independently.
        let mut held: Vec<(&[u8], Anchor)> = Vec::new();
        for pos in 0..index.len() {
            let entry_path = index.path(pos);
            tracked_paths.insert(path_key(entry_path, settings));
            for (offset, _) in entry_path
                .iter()
                .enumerate()
                .filter(|&(_, &byte)| byte == b'/')
            {
                let dir = &entry_path[..offset];
                if !tracked_dir_paths.contains(dir) {
                    tracked_dir_paths.insert(path_key(dir, settings));
                }
            }
            if !resolve_inodes {
                if let Some(entry) = index.get(pos) {
                    if entry.stat.ino != 0 {
                        tracked_inodes
                            .entry((entry.stat.dev, entry.stat.ino))
                            .or_default()
                            .push(entry_path);
                    } else if let Some(meta) = root.lstat(entry_path)? {
                        tracked.insert(id(meta.id));
                    }
                }
                continue;
            }
            while held
                .last()
                .is_some_and(|(prefix, _)| !entry_path.starts_with(prefix))
            {
                held.pop();
            }
            let start = held.last().map_or(0, |(prefix, _)| prefix.len());
            let mut end = start;
            let mut parts = entry_path[start..].split(|&byte| byte == b'/').peekable();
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
                held.push((&entry_path[..end], child));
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
            resolve_inodes,
            tracked,
            tracked_dirs,
            tracked_paths,
            tracked_dir_paths,
            tracked_inodes,
            settings,
            ignore: IgnoreCache::default(),
            directories: BTreeMap::new(),
            entries: Vec::new(),
            seen_entries: 0,
        };
        if start.is_some() {
            let mut parent = prefix;
            loop {
                let dir = root.sub(parent)?;
                if nested(&dir)?
                    || plan
                        .tracked_paths
                        .contains(path_key(parent, settings).as_ref())
                    || (resolve_inodes && plan.tracked.contains(&id(dir.id()?)))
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
        if options.mode == CleanMode::Remove {
            plan.directories.insert(Vec::new(), root.id()?);
        }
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
    kind: Kind,
    meta: Option<Meta>,
    remove: bool,
}

struct Plan<'a, 'idx> {
    repo: &'a Repository,
    options: CleanOptions,
    root: &'a Anchor,
    resolve_inodes: bool,
    tracked: HashSet<(u64, u128)>,
    tracked_dirs: HashSet<(u64, u128)>,
    tracked_paths: HashSet<Cow<'idx, [u8]>>,
    tracked_dir_paths: HashSet<Cow<'idx, [u8]>>,
    tracked_inodes: HashMap<(u32, u32), Vec<&'idx [u8]>>,
    settings: Settings,
    ignore: IgnoreCache,
    excludes: IgnoreRules,
    directories: BTreeMap<Vec<u8>, FileId>,
    entries: Vec<Entry>,
    seen_entries: usize,
}

struct WalkDir {
    path: Vec<u8>,
    identity: Option<FileId>,
    parent: Option<Anchor>,
    depth: usize,
    is_child: bool,
}

impl Plan<'_, '_> {
    fn is_tracked_inode(&self, file_id: FileId) -> Result<bool, Error> {
        if self.tracked.contains(&id(file_id)) {
            return Ok(true);
        }
        if let Some(candidates) = self
            .tracked_inodes
            .get(&(file_id.volume as u32, file_id.index as u32))
        {
            for &path in candidates {
                if self
                    .root
                    .lstat(path)?
                    .is_some_and(|meta| meta.id == file_id)
                {
                    return Ok(true);
                }
            }
        }
        Ok(false)
    }

    fn walk(&mut self, start: &Anchor, prefix: &[u8]) -> Result<(), Error> {
        const HELD_LEVELS: usize = 64;
        let dry_run = self.options.mode == CleanMode::DryRun;
        let mut todo = vec![WalkDir {
            path: prefix.to_vec(),
            identity: (!dry_run).then(|| start.id()).transpose()?,
            parent: None,
            depth: 0,
            is_child: false,
        }];
        while let Some(WalkDir {
            path,
            identity,
            parent: parent_anchor,
            depth,
            is_child,
        }) = todo.pop()
        {
            let held;
            let dir = if !is_child {
                start
            } else {
                held = match parent_anchor {
                    Some(parent) => {
                        let leaf = path.rsplit(|&b| b == b'/').next().unwrap_or_default();
                        parent.sub(leaf)?
                    }
                    None => self.root.sub(&path)?,
                };
                &held
            };
            if let Some(expected_id) = identity {
                if dir.id()? != expected_id {
                    return Err(changed("clean directory"));
                }
                self.directories.insert(path.clone(), expected_id);
            }
            let listing = dir.read_dir_types(b"")?;
            if is_child && nested_from_listing(dir, &listing, self.settings.ignore_case)? {
                if identity.is_some() {
                    self.directories.remove(&path);
                }
                continue;
            }
            if dry_run && identity.is_none() {
                self.directories.insert(
                    path.clone(),
                    FileId {
                        volume: 0,
                        index: 0,
                    },
                );
            }
            for (name, kind) in listing {
                self.seen_entries += 1;
                if self.seen_entries > MAX_OBJECTS {
                    return Err(crate::store::Error::Limit("clean worktree entries").into());
                }
                let is_dir = kind == Kind::Dir;
                if !self.resolve_inodes && !name.eq_ignore_ascii_case(b".git") {
                    if !is_dir && kind != Kind::Other {
                        if path.is_empty() {
                            if self.tracked_paths.contains(name.as_slice()) {
                                validate_path(&name)?;
                                continue;
                            }
                        } else {
                            let relative = join(&path, &name);
                            if self.tracked_paths.contains(relative.as_slice()) {
                                validate_path(&relative)?;
                                continue;
                            }
                            // Fall through with already-joined relative below.
                            let Some(meta) = dir.lstat(&name)? else {
                                continue;
                            };
                            if !same_entry_kind(meta.kind, kind) {
                                return Err(changed("clean entry"));
                            }
                            validate_path(&relative)?;
                            let remove = if self.is_tracked_inode(meta.id)? {
                                false
                            } else {
                                let ignored = self
                                    .ignore
                                    .matching_with(
                                        &self.repo.inner,
                                        &relative,
                                        false,
                                        (!self.options.include_ignored, None),
                                        Some(&self.excludes),
                                        &[],
                                    )?
                                    .is_some_and(|rule| rule.ignored);
                                ignored == self.options.only_ignored
                            };
                            self.entries.push(Entry {
                                path: relative,
                                kind: meta.kind,
                                meta: Some(meta),
                                remove,
                            });
                            continue;
                        }
                    }
                    if is_dir && dry_run {
                        let relative = if path.is_empty() {
                            name.clone()
                        } else {
                            join(&path, &name)
                        };
                        if self.tracked_dir_paths.contains(relative.as_slice()) {
                            validate_path(&relative)?;
                            todo.push(WalkDir {
                                path: relative,
                                identity: None,
                                parent: (depth < HELD_LEVELS).then(|| dir.clone()),
                                depth: depth + 1,
                                is_child: true,
                            });
                            continue;
                        }
                    }
                }
                let relative = if path.is_empty() {
                    name.clone()
                } else {
                    join(&path, &name)
                };
                // Retain a marker so a directory containing metadata can
                // never be included in a recursively removable group.
                let meta = if dry_run && !self.resolve_inodes && is_dir {
                    None
                } else {
                    let Some(meta) = dir.lstat(&name)? else {
                        continue;
                    };
                    if !same_entry_kind(meta.kind, kind) {
                        return Err(changed("clean entry"));
                    }
                    Some(meta)
                };
                let mut remove = false;
                if !name.eq_ignore_ascii_case(b".git") {
                    validate_path(&relative)?;
                    let spelling = path_key(&relative, self.settings);
                    let is_tracked = self.tracked_paths.contains(spelling.as_ref())
                        || (!is_dir
                            && meta
                                .map(|m| self.is_tracked_inode(m.id))
                                .transpose()?
                                .unwrap_or(false));
                    if !is_tracked && kind != Kind::Other {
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
                            let indexed = (self.resolve_inodes
                                && meta.is_some_and(|m| self.tracked_dirs.contains(&id(m.id))))
                                || self.tracked_dir_paths.contains(spelling.as_ref());
                            if indexed
                                || (self.options.directories
                                    && (selected || self.options.only_ignored))
                            {
                                todo.push(WalkDir {
                                    path: relative.clone(),
                                    identity: (!dry_run || !indexed)
                                        .then(|| meta.map(|m| m.id))
                                        .flatten(),
                                    parent: (depth < HELD_LEVELS).then(|| dir.clone()),
                                    depth: depth + 1,
                                    is_child: true,
                                });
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
                    kind: meta.map_or(kind, |m| m.kind),
                    meta,
                    remove,
                });
            }
        }
        let mut retained_parents = HashSet::new();
        for entry in self.entries.iter_mut().rev() {
            if entry.kind == Kind::Dir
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
            .filter(|entry| entry.remove && entry.kind == Kind::Dir)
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
                if entry.kind == Kind::Dir {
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
            let meta = entry.meta.ok_or_else(|| changed("clean entry"))?;
            if entry.kind == Kind::Dir {
                // Removing children changes directory timestamps.
                if directory.lstat(leaf)?.map(|m| m.id) != Some(meta.id) {
                    return Err(changed("clean directory"));
                }
                directory.rmdir(leaf)?;
            } else {
                check_file(directory, leaf, Some(meta))?;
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

fn same_entry_kind(a: Kind, b: Kind) -> bool {
    matches!(
        (a, b),
        (Kind::File { .. }, Kind::File { .. })
            | (Kind::Dir, Kind::Dir)
            | (Kind::Symlink, Kind::Symlink)
            | (Kind::Other, Kind::Other)
    )
}

fn id(id: FileId) -> (u64, u128) {
    (id.volume, id.index)
}

fn path_key(path: &[u8], settings: Settings) -> Cow<'_, [u8]> {
    use unicode_normalization::UnicodeNormalization;
    if !settings.ignore_case && !settings.precompose_unicode {
        return Cow::Borrowed(path);
    }
    if let Ok(text) = std::str::from_utf8(path) {
        let text = if settings.ignore_case {
            text.to_lowercase()
        } else {
            text.to_owned()
        };
        if settings.precompose_unicode {
            return Cow::Owned(text.nfc().collect::<String>().into_bytes());
        }
        return Cow::Owned(text.into_bytes());
    }
    if settings.ignore_case {
        Cow::Owned(path.to_ascii_lowercase())
    } else {
        Cow::Borrowed(path)
    }
}

fn nested(dir: &Anchor) -> Result<bool, Error> {
    Ok(dir.lstat(b".git")?.is_some()
        || (dir.lstat(b"HEAD")?.is_some()
            && dir.lstat(b"objects")?.is_some()
            && dir.lstat(b"refs")?.is_some()))
}

fn nested_from_listing(
    dir: &Anchor,
    listing: &[(Vec<u8>, Kind)],
    ignore_case: bool,
) -> Result<bool, Error> {
    let mut git_variant = false;
    let mut has_head = false;
    let mut has_objects = false;
    let mut has_refs = false;
    for (name, _) in listing {
        if name == b".git" {
            return Ok(true);
        }
        if name.eq_ignore_ascii_case(b".git") {
            git_variant = true;
        } else if name == b"HEAD" || (ignore_case && name.eq_ignore_ascii_case(b"HEAD")) {
            has_head = true;
        } else if name == b"objects" || (ignore_case && name.eq_ignore_ascii_case(b"objects")) {
            has_objects = true;
        } else if name == b"refs" || (ignore_case && name.eq_ignore_ascii_case(b"refs")) {
            has_refs = true;
        }
    }
    if has_head && has_objects && has_refs {
        return Ok(true);
    }
    if git_variant {
        return Ok(dir.lstat(b".git")?.is_some());
    }
    Ok(false)
}
