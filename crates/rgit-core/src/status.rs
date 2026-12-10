use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet};

use crate::diff::{DiffChange, WorktreeRead, detect_renames, diff_blob};
use crate::fsx::{Anchor, Kind};
use crate::inspection::{entries, validate_path};
use crate::{Error, IndexEntry, ObjectId, Rename, Repository};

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

#[derive(Clone, Copy, Debug, Default)]
pub struct StatusOptions {
    pub untracked: UntrackedMode,
    pub ignored: bool,
    pub branch: bool,
    pub rename_threshold: Option<u8>,
    /// Override `submodule.<name>.ignore` and `diff.ignoreSubmodules`.
    pub ignore_submodules: Option<crate::submodule::IgnoreSubmodules>,
}

/// Changes inside a checked-out submodule, as in porcelain v2 `S<c><m><u>`.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct SubmoduleFlags {
    pub commit_changed: bool,
    pub modified: bool,
    pub untracked: bool,
}

#[derive(Debug)]
pub struct BranchStatus {
    pub id: Option<ObjectId>,
    pub name: Option<Vec<u8>>,
    pub upstream: Option<Vec<u8>>,
    pub ahead_behind: Option<(usize, usize)>,
}

#[derive(Debug)]
pub struct StatusReport {
    pub branch: Option<BranchStatus>,
    pub tracked: Vec<TrackedStatus>,
    pub untracked: Vec<Vec<u8>>,
    pub ignored: Vec<Vec<u8>>,
}

#[derive(Clone, Copy, Debug)]
pub struct StatusVersion {
    pub mode: u32,
    pub id: ObjectId,
}

impl From<&IndexEntry> for StatusVersion {
    fn from(entry: &IndexEntry) -> Self {
        Self {
            mode: entry.mode,
            id: entry.id,
        }
    }
}

#[derive(Debug)]
pub struct TrackedStatus {
    pub entry: StatusEntry,
    pub head: StatusVersion,
    pub index: StatusVersion,
    pub worktree_mode: u32,
    pub stages: Option<[StatusVersion; 3]>,
    pub rename: Option<Rename>,
    /// Present when any side of the entry is a gitlink.
    pub submodule: Option<SubmoduleFlags>,
}

impl Repository {
    /// Compare anchored worktree content without trusting stat-cache matches.
    pub fn status(&self, untracked: UntrackedMode) -> Result<Vec<StatusEntry>, Error> {
        let report = self.status_report(StatusOptions {
            untracked,
            ..StatusOptions::default()
        })?;
        Ok(report
            .tracked
            .into_iter()
            .map(|status| status.entry)
            .chain(report.untracked.into_iter().map(|path| StatusEntry {
                path,
                index: b'?',
                worktree: b'?',
            }))
            .collect())
    }

    pub fn status_rename_threshold(&self) -> Result<Option<u8>, Error> {
        let key = if self.config_value("status.renames").is_some() {
            "status.renames"
        } else {
            "diff.renames"
        };
        if self
            .config_value(key)
            .is_some_and(|value| value.eq_ignore_ascii_case(b"copies"))
        {
            return Ok(Some(50));
        }
        Ok(self.config_bool(key)?.unwrap_or(true).then_some(50))
    }

    pub fn status_report(&self, options: StatusOptions) -> Result<StatusReport, Error> {
        self.status_report_at(options, 0)
    }

    /// Status limited to canonical pathspecs (see [`crate::pathspec`]).
    /// Untracked directories collapse only where a pathspec selects the
    /// whole directory; otherwise their selected files are listed.
    pub fn status_report_paths(
        &self,
        options: StatusOptions,
        paths: &[Vec<u8>],
    ) -> Result<StatusReport, Error> {
        self.status_report_filtered(options, 0, paths)
    }

    pub(crate) fn status_report_at(
        &self,
        options: StatusOptions,
        depth: usize,
    ) -> Result<StatusReport, Error> {
        self.status_report_filtered(options, depth, &[])
    }

    fn status_report_filtered(
        &self,
        options: StatusOptions,
        depth: usize,
        paths: &[Vec<u8>],
    ) -> Result<StatusReport, Error> {
        use crate::submodule::{
            GITLINK, IgnoreSubmodules,
            worktree::{GitlinkObservation, GitlinkProbe},
        };
        self.inspection_execution_policy()?;
        let wt = self.worktree_anchor()?;
        let git = self.git_dir_anchor()?;
        let common = self.common_anchor()?;
        let state = self.read_index_anchored(&git)?;
        let entries = entries(&state);
        let (head_name, head_id) = self.inner.head_reference()?;
        let id = head_id.map(ObjectId::from);
        let head = id
            .map(|id| self.tree_entries_at(&common, id))
            .transpose()?
            .unwrap_or_default();
        let branch = options
            .branch
            .then(|| self.status_branch(head_name, id))
            .transpose()?;
        let old = stage_zero(&head);
        let index = stage_zero(&entries);
        let mut probe = None;
        let mut ignore_modes = BTreeMap::new();
        for entry in head.iter().chain(&entries) {
            if entry.mode == GITLINK && entry.stage == 0 && !ignore_modes.contains_key(&entry.path)
            {
                let probe = match &mut probe {
                    Some(probe) => probe,
                    None => probe.insert(GitlinkProbe::new(self, depth)?),
                };
                let mode = probe.ignore_for(
                    &entry.path,
                    options.ignore_submodules,
                    IgnoreSubmodules::None,
                )?;
                ignore_modes.insert(entry.path.clone(), mode);
            }
        }
        let hidden = |path: &[u8]| ignore_modes.get(path) == Some(&IgnoreSubmodules::All);
        let mut staged = staged_changes(&head, &entries)
            .into_iter()
            .filter(|(path, _)| !hidden(path))
            .map(diff_entry)
            .collect::<Vec<_>>();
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
        worktree.set_monitor(crate::fsmonitor::refresh(
            self,
            &git,
            state.fsmonitor.as_ref(),
        ));
        let mut conflicts = BTreeMap::new();
        let mut working_modes = BTreeMap::new();
        let mut added_versions = BTreeMap::new();
        let mut unstaged = Vec::new();
        let mut submodules = BTreeMap::new();
        let absent = StatusVersion {
            mode: 0,
            id: ObjectId::null(self.object_hash()),
        };
        for entry in &entries {
            if entry.stage != 0 {
                let slots = conflicts.entry(entry.path.as_slice()).or_insert([None; 3]);
                slots[(entry.stage - 1) as usize] = Some(entry);
                continue;
            }
            if entry.mode == GITLINK && !entry.intent_to_add {
                let ignore = ignore_modes.get(&entry.path).copied().unwrap_or_default();
                if ignore == IgnoreSubmodules::All {
                    continue;
                }
                let probe = match &mut probe {
                    Some(probe) => probe,
                    None => probe.insert(GitlinkProbe::new(self, depth)?),
                };
                match probe.observe(&entry.path, ignore)? {
                    GitlinkObservation::Missing => {
                        working_modes.insert(entry.path.as_slice(), 0);
                        unstaged.push(diff_entry((entry.path.clone(), b'D')));
                        continue;
                    }
                    GitlinkObservation::Unpopulated => continue,
                    GitlinkObservation::Populated(state) => {
                        let flags = SubmoduleFlags {
                            commit_changed: state.head != entry.id,
                            modified: state.modified,
                            untracked: state.untracked,
                        };
                        if flags != SubmoduleFlags::default() {
                            working_modes.insert(entry.path.as_slice(), GITLINK);
                            submodules.insert(entry.path.as_slice(), flags);
                            unstaged.push(diff_entry((entry.path.clone(), b'M')));
                        }
                        continue;
                    }
                    GitlinkObservation::Replaced => {}
                }
            }
            if let Some((code, version)) = worktree.change(entry)? {
                working_modes.insert(
                    entry.path.as_slice(),
                    version.as_ref().map_or(0, |version| version.mode),
                );
                if options.rename_threshold.is_some()
                    && code == b'A'
                    && let Some(version) = version
                {
                    added_versions.insert(entry.path.as_slice(), version);
                }
                unstaged.push(diff_entry((entry.path.clone(), code)));
            }
        }
        let mut pairs = BTreeMap::new();
        if let Some(threshold) = options.rename_threshold {
            let mut objects = crate::inspection::InspectionObjects::new(self, &common)?;
            let renames = detect_renames(&staged, &old, &index, threshold, |entry| {
                Ok(diff_blob(&mut objects, entry)?.data)
            })?;
            attach_renames(&mut staged, renames);
            let added = unstaged
                .iter()
                .filter(|change| change.code == b'A')
                .filter_map(|change| {
                    let path = change.path.as_slice();
                    let version = added_versions.get(path)?;
                    let mut entry = (*index.get(path)?).clone();
                    entry.id = version.id;
                    entry.mode = version.mode;
                    entry.intent_to_add = false;
                    Some(entry)
                })
                .collect::<Vec<_>>();
            let after = stage_zero(&added);
            // An unstaged rename can consume a deletion only if reporting it
            // at the new pathname would not hide an independent staged change.
            let staged_paths: BTreeSet<_> =
                staged.iter().map(|change| change.path.as_slice()).collect();
            let candidates = unstaged
                .iter()
                .filter(|change| !staged_paths.contains(change.path.as_slice()))
                .cloned()
                .collect::<Vec<_>>();
            let renames = detect_renames(&candidates, &index, &after, threshold, |entry| {
                if let Some(version) = added_versions.remove(entry.path.as_slice()) {
                    Ok(version.data)
                } else {
                    Ok(diff_blob(&mut objects, entry)?.data)
                }
            })?;
            attach_renames(&mut unstaged, renames);
        }
        for change in staged {
            pairs.insert(change.path, (change.code, b' ', change.rename));
        }
        for change in unstaged {
            let row = pairs
                .entry(change.path)
                .or_insert((b' ', b' ', change.rename));
            row.1 = change.code;
        }
        let mut tracked: BTreeMap<Vec<u8>, TrackedStatus> = BTreeMap::new();
        for (path, (x, y, rename)) in pairs {
            let source = rename
                .as_ref()
                .map_or(path.as_slice(), |rename| &rename.from);
            let index_path = if y == b'R' { source } else { path.as_slice() };
            let index_mode = index.get(index_path).map_or(0, |entry| entry.mode);
            tracked.insert(
                path.clone(),
                TrackedStatus {
                    head: old.get(source).map_or(absent, |entry| (*entry).into()),
                    index: index
                        .get(index_path)
                        .filter(|entry| !entry.intent_to_add)
                        .map_or(absent, |entry| (*entry).into()),
                    worktree_mode: working_modes
                        .get(path.as_slice())
                        .copied()
                        .unwrap_or(index_mode),
                    submodule: None,
                    entry: StatusEntry {
                        path,
                        index: x,
                        worktree: y,
                    },
                    stages: None,
                    rename,
                },
            );
        }
        for (path, stages) in conflicts {
            let mask = stages.iter().enumerate().fold(0, |mask, (index, stage)| {
                mask | (u8::from(stage.is_some()) << index)
            });
            let xy = match mask {
                1 => *b"DD",
                2 => *b"AU",
                3 => *b"UD",
                4 => *b"UA",
                5 => *b"DU",
                6 => *b"AA",
                _ => *b"UU",
            };
            let mut mode = 0;
            if let Some(entry) = stages.iter().flatten().next() {
                mode = worktree.version(entry)?.map_or(0, |version| version.mode);
            }
            tracked.insert(
                path.to_vec(),
                TrackedStatus {
                    entry: StatusEntry {
                        path: path.to_vec(),
                        index: xy[0],
                        worktree: xy[1],
                    },
                    head: absent,
                    index: absent,
                    worktree_mode: mode,
                    stages: Some(stages.map(|entry| entry.map_or(absent, StatusVersion::from))),
                    rename: None,
                    submodule: None,
                },
            );
        }
        for row in tracked.values_mut() {
            let gitlink = row.head.mode == GITLINK
                || row.index.mode == GITLINK
                || row.worktree_mode == GITLINK
                || row
                    .stages
                    .iter()
                    .flatten()
                    .any(|stage| stage.mode == GITLINK);
            if gitlink {
                row.submodule = Some(
                    submodules
                        .get(row.entry.path.as_slice())
                        .copied()
                        .unwrap_or_default(),
                );
            }
        }
        let specs = crate::pathspec::Pathspecs::with_attributes(&self.inner, paths)?;
        let filter = (!specs.is_empty()).then_some(&specs);
        if let Some(filter) = filter {
            let mut kept = BTreeMap::new();
            for (path, row) in tracked {
                let source = row.rename.as_ref().map(|rename| rename.from.as_slice());
                if filter.is_match(&path)?
                    || source.map_or(Ok(false), |from| filter.is_match(from))?
                {
                    kept.insert(path, row);
                }
            }
            tracked = kept;
        }
        let (untracked, ignored) = untracked_paths_filtered(
            &entries,
            options.untracked,
            options.ignored,
            &walk,
            worktree.ignorecase,
            |path, directory| worktree.is_ignored(path, directory),
            filter,
        )?;
        Ok(StatusReport {
            branch,
            tracked: tracked.into_values().collect(),
            untracked: untracked.into_iter().collect(),
            ignored: ignored.into_iter().collect(),
        })
    }

    fn status_branch(
        &self,
        name: Option<Vec<u8>>,
        id: Option<ObjectId>,
    ) -> Result<BranchStatus, Error> {
        let name = name.and_then(|name| name.strip_prefix(b"refs/heads/").map(<[u8]>::to_vec));
        let mut branch = BranchStatus {
            id,
            name,
            upstream: None,
            ahead_behind: None,
        };
        if let Some(name) = &branch.name
            && let Some((display, upstream)) = upstream(self.inner.config(), name)
        {
            if let (Some(id), Some(target)) = (id, self.inner.exact_ref_id(&upstream)?) {
                branch.ahead_behind = Some(self.ahead_behind(id, target.into())?);
            }
            branch.upstream = Some(display);
        }
        Ok(branch)
    }

    pub(crate) fn inspection_execution_policy(&self) -> Result<(), Error> {
        if self.config_value("core.attributesfile").is_some()
            || self.config_value("core.excludesfile").is_some()
        {
            return Err(Error::UnsupportedCapability(
                "custom attribute/ignore paths require a file-access policy",
            ));
        }
        if crate::filter::enabled() {
            return Ok(());
        }
        for config in std::iter::once(self.inner.config()).chain(self.inner.worktree_config()) {
            if config.entries().iter().any(|entry| {
                entry.section.as_ref() == b"filter"
                    && matches!(entry.name.as_slice(), b"clean" | b"smudge" | b"process")
            }) {
                return Err(Error::UnsupportedCapability(
                    "external conversion filters require an execution grant",
                ));
            }
        }
        Ok(())
    }
}

fn stage_zero(entries: &[IndexEntry]) -> BTreeMap<&[u8], &IndexEntry> {
    entries
        .iter()
        .filter(|entry| entry.stage == 0)
        .map(|entry| (entry.path.as_slice(), entry))
        .collect()
}

fn diff_entry((path, code): (Vec<u8>, u8)) -> DiffChange {
    DiffChange {
        path,
        code,
        rename: None,
        dissimilarity: None,
    }
}

fn attach_renames(changes: &mut Vec<DiffChange>, mut renames: BTreeMap<Vec<u8>, Rename>) {
    let sources: BTreeSet<_> = renames.values().map(|rename| &rename.from).collect();
    changes.retain(|change| change.code != b'D' || !sources.contains(&change.path));
    for change in changes {
        if let Some(rename) = renames.remove(&change.path) {
            change.code = b'R';
            change.rename = Some(rename);
        }
    }
}

pub(crate) fn upstream(
    config: &crate::store::config::Config,
    name: &[u8],
) -> Option<(Vec<u8>, Vec<u8>)> {
    let remote = config
        .get(b"branch", Some(name), b"remote")?
        .value
        .as_deref()?;
    let merge = config
        .get(b"branch", Some(name), b"merge")?
        .value
        .as_deref()?;
    let full = if remote == b"." {
        merge.to_vec()
    } else {
        crate::branch_query::fetch_destination(config, remote, merge)?
    };
    let display = [b"refs/heads/".as_slice(), b"refs/remotes/", b"refs/tags/"]
        .into_iter()
        .find_map(|prefix| full.strip_prefix(prefix))
        .unwrap_or(&full)
        .to_vec();
    Some((display, full))
}

pub(crate) struct WalkEntry {
    pub(crate) path: Vec<u8>,
    parent: Option<usize>,
    pub(crate) kind: Kind,
    pub(crate) nested: bool,
}

/// Record anchored directory observations once. Ignored directories are
/// included so their metadata is checked, but nested repositories are opaque.
pub(crate) fn walk_worktree(anchor: &Anchor) -> Result<Vec<WalkEntry>, Error> {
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

type OtherPaths = (BTreeSet<Vec<u8>>, BTreeSet<Vec<u8>>);

pub(crate) fn untracked_paths(
    entries: &[IndexEntry],
    mode: UntrackedMode,
    include_ignored: bool,
    walk: &[WalkEntry],
    ignorecase: bool,
    is_ignored: impl FnMut(&[u8], bool) -> Result<bool, Error>,
) -> Result<OtherPaths, Error> {
    untracked_paths_filtered(
        entries,
        mode,
        include_ignored,
        walk,
        ignorecase,
        is_ignored,
        None,
    )
}

/// Untracked (and optionally ignored) paths. With a pathspec filter, a
/// wholly untracked directory collapses only where the filter selects the
/// whole directory; below it, selected files are listed individually.
pub(crate) fn untracked_paths_filtered(
    entries: &[IndexEntry],
    mode: UntrackedMode,
    include_ignored: bool,
    walk: &[WalkEntry],
    ignorecase: bool,
    mut is_ignored: impl FnMut(&[u8], bool) -> Result<bool, Error>,
    filter: Option<&crate::pathspec::Pathspecs<'_>>,
) -> Result<OtherPaths, Error> {
    let mut ignored_paths = BTreeSet::new();
    let mut untracked = BTreeSet::new();
    if matches!(mode, UntrackedMode::None) {
        return Ok((untracked, ignored_paths));
    }
    let indexed: BTreeSet<_> = entries
        .iter()
        .map(|entry| untracked_key(&entry.path, ignorecase))
        .collect();
    let mut states = Vec::with_capacity(walk.len());
    for (index, item) in walk.iter().enumerate() {
        let (parent_ignored, mut collapsed, mut ignored_dir, mut pruned) = item
            .parent
            .map_or((false, None, None, false), |i| states[i]);
        let is_dir = item.kind == Kind::Dir;
        let ignored = parent_ignored || is_ignored(&item.path, is_dir)?;
        let key = untracked_key(&item.path, ignorecase);
        let tracked = indexed.contains(key.as_ref());
        if is_dir
            && !pruned
            && let Some(filter) = filter
            && filter.has_attributes()
        {
            let mut prefix = key.to_vec();
            prefix.push(b'/');
            let wholly_untracked = !indexed
                .range::<[u8], _>((
                    std::ops::Bound::Included(prefix.as_slice()),
                    std::ops::Bound::Unbounded,
                ))
                .next()
                .is_some_and(|candidate| candidate.starts_with(&prefix));
            pruned = wholly_untracked && !filter.admits_untracked_directory(&item.path)?;
        }
        if is_dir
            && matches!(mode, UntrackedMode::Normal)
            && ((!ignored && collapsed.is_none())
                || (ignored && include_ignored && ignored_dir.is_none()))
        {
            let mut prefix = key.into_owned();
            prefix.push(b'/');
            if !indexed
                .range::<[u8], _>((
                    std::ops::Bound::Included(prefix.as_slice()),
                    std::ops::Bound::Unbounded,
                ))
                .next()
                .is_some_and(|candidate| candidate.starts_with(&prefix))
                && filter.map_or(Ok(true), |filter| filter.matches_directory(&item.path))?
            {
                if ignored {
                    ignored_dir = Some(index);
                } else {
                    collapsed = Some(index);
                }
            }
        }
        states.push((ignored, collapsed, ignored_dir, pruned));
        let observable = item.nested || matches!(item.kind, Kind::File { .. } | Kind::Symlink);
        if observable && !tracked && !pruned {
            let group = if ignored { ignored_dir } else { collapsed };
            let mut path = group.map_or(&item.path, |i| &walk[i].path).clone();
            if group.is_some() || item.nested {
                path.push(b'/');
            }
            if group.is_none()
                && let Some(filter) = filter
            {
                let selected = if item.nested {
                    filter.matches_directory(&item.path)?
                } else {
                    filter.is_match(&item.path)?
                };
                if !selected {
                    continue;
                }
            }
            if !ignored {
                untracked.insert(path);
            } else if include_ignored {
                ignored_paths.insert(path);
            }
        }
    }
    Ok((untracked, ignored_paths))
}

pub(crate) fn untracked_key(path: &[u8], ignorecase: bool) -> Cow<'_, [u8]> {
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
