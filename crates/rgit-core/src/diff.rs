//! Read-only index/tree/worktree comparisons and byte-preserving patches.
use std::collections::{BTreeMap, BTreeSet};
use std::io::{Read, Write};

use crate::diff_options::{CheckPath, ContentDiff, DiffFilter, TextChanges, is_binary};
use crate::diff_plumbing::{DiffEndpoint, RawDiff};
use crate::fsx::{Anchor, Kind, Meta};
use crate::inspection::{InspectionObjects, Stat, Time, entries};
use crate::log_show::{CommitDiff, HistoryDiff};
use crate::rename::{self, Rename};
use crate::store::attributes::Attribute;
use crate::write::{MetadataSnapshot, hash_object, read_info_metadata};
use crate::{Error, IndexEntry, ObjectId, ObjectKind, Repository};

/// A changed path and its Git name-status code (A, D, M, T, or U).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiffEntry {
    pub path: Vec<u8>,
    pub code: u8,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiffChange {
    pub path: Vec<u8>,
    pub code: u8,
    pub rename: Option<Rename>,
}

pub(crate) struct Version {
    pub(crate) mode: u32,
    pub(crate) id: ObjectId,
    pub(crate) data: Vec<u8>,
}

/// Endpoints of a diff, independent of presentation and path selection.
#[derive(Clone, Copy)]
pub enum DiffSource<'a> {
    IndexToWorktree,
    HeadToIndex,
    TreeToIndex(&'a crate::BStr),
    TreeToWorktree(&'a crate::BStr),
    Trees(&'a crate::BStr, &'a crate::BStr),
}

pub struct DiffRequest<'a> {
    pub style: HistoryDiff,
    pub renames: Option<u8>,
    pub content: ContentDiff,
    pub filter: &'a DiffFilter,
    pub raw: bool,
    pub check: bool,
}

#[derive(Default)]
pub struct DiffReport {
    pub entries: Vec<DiffChange>,
    pub raw: Vec<RawDiff>,
    pub issues: Vec<CheckPath>,
    pub diff: CommitDiff,
    pub different: bool,
}

impl Repository {
    /// Compare HEAD to the index (`cached`) or the index to tracked worktree files.
    /// Rename detection is disabled; conflicts are reported once with code U.
    pub fn diff_entries(&self, cached: bool) -> Result<Vec<DiffEntry>, Error> {
        Ok(self.diff_selected(index_source(cached), &[], false)?.0)
    }

    /// Render unified patches with three context lines.
    pub fn diff_patch(&self, cached: bool) -> Result<Vec<u8>, Error> {
        Ok(self.diff_selected(index_source(cached), &[], true)?.1)
    }

    /// Compare endpoints once, collecting name status and optionally the patch.
    pub fn diff_selected(
        &self,
        source: DiffSource<'_>,
        paths: &[Vec<u8>],
        patch: bool,
    ) -> Result<(Vec<DiffEntry>, Vec<u8>), Error> {
        let style = if patch {
            HistoryDiff::Patch
        } else {
            HistoryDiff::None
        };
        let (entries, diff) = self.diff_with_options(source, paths, style, None)?;
        let entries = entries
            .into_iter()
            .map(|change| DiffEntry {
                path: change.path,
                code: change.code,
            })
            .collect();
        Ok((entries, diff.patch))
    }

    pub fn diff_with_options(
        &self,
        source: DiffSource<'_>,
        paths: &[Vec<u8>],
        style: HistoryDiff,
        renames: Option<u8>,
    ) -> Result<(Vec<DiffChange>, CommitDiff), Error> {
        let report = self.diff_report(
            source,
            paths,
            &DiffRequest {
                style,
                renames,
                content: ContentDiff::default(),
                filter: &DiffFilter::default(),
                raw: false,
                check: false,
            },
        )?;
        Ok((report.entries, report.diff))
    }

    pub fn diff_report(
        &self,
        source: DiffSource<'_>,
        paths: &[Vec<u8>],
        request: &DiffRequest<'_>,
    ) -> Result<DiffReport, Error> {
        self.diff_report_with_worktree_ids(source, paths, request, false)
    }

    pub(crate) fn diff_report_with_worktree_ids(
        &self,
        source: DiffSource<'_>,
        paths: &[Vec<u8>],
        request: &DiffRequest<'_>,
        worktree_ids: bool,
    ) -> Result<DiffReport, Error> {
        use DiffSource::{HeadToIndex, IndexToWorktree, TreeToIndex, TreeToWorktree, Trees};
        let DiffRequest { style, renames, .. } = *request;
        let payload = style != HistoryDiff::None || request.check;
        let inspect_lines = request.check
            || request.content.ignore_blank_lines
            || request.content.whitespace != crate::diff_options::Whitespace::Exact;

        validate_literal_paths(paths)?;
        let selected = |path: &[u8]| {
            paths.is_empty()
                || paths
                    .iter()
                    .any(|spec| crate::log_show::matches_path(spec, path))
        };
        let common = self.common_anchor()?;
        let git = self.git_dir_anchor()?;
        let tree = |rev| {
            let id = self.resolve(rev)?;
            self.tree_entries_at(&common, id)
        };
        let old;
        let index;
        let new;
        let mut versions = BTreeMap::new();
        let mut legacy = None;
        if let Trees(left, right) = source {
            old = tree(left)?;
            new = tree(right)?;
        } else {
            self.inspection_execution_policy()?;
            index = entries(&self.read_index_anchored(&git)?);
            old = match source {
                IndexToWorktree => index.clone(),
                HeadToIndex if self.inner.format().reftable => self
                    .inner
                    .head_id()?
                    .map(|oid| self.tree_entries_at(&common, oid.into()))
                    .transpose()?
                    .unwrap_or_default(),
                HeadToIndex => self.head_entries(&git, &common)?,
                TreeToIndex(rev) | TreeToWorktree(rev) => tree(rev)?,
                Trees(_, _) => unreachable!("handled before reading the index"),
            };
            if matches!(source, IndexToWorktree | TreeToWorktree(_)) {
                if index
                    .iter()
                    .any(|entry| entry.mode == 0o160000 && selected(&entry.path))
                {
                    return Err(Error::UnsupportedCapability("submodule worktree status"));
                }
                let anchor = self.worktree_anchor()?;
                let mut worktree =
                    WorktreeRead::new(self, &anchor, &common, &index, std::iter::empty())?;
                let mut working = Vec::new();
                let mut unstaged = Vec::new();
                for entry in index.iter().filter(|entry| selected(&entry.path)) {
                    if entry.stage != 0 {
                        working.push(entry.clone());
                    } else if let Some((code, version)) = worktree.change(entry)? {
                        if let Some(version) = version {
                            let mut current = entry.clone();
                            current.mode = version.mode;
                            current.id = version.id;
                            current.intent_to_add = false;
                            working.push(current);
                            if payload || inspect_lines || renames.is_some() {
                                versions.insert(entry.path.clone(), version);
                            }
                        }
                        unstaged.push((entry.path.clone(), code));
                    } else if !entry.intent_to_add {
                        working.push(entry.clone());
                    }
                }
                if matches!(source, IndexToWorktree) {
                    legacy = Some(unstaged);
                }
                new = working;
            } else {
                new = index;
            }
        }
        let conflicts: BTreeSet<_> = new
            .iter()
            .filter(|entry| entry.stage != 0 && selected(&entry.path))
            .map(|entry| entry.path.clone())
            .collect();
        if style != HistoryDiff::None && !conflicts.is_empty() {
            return Err(Error::UnsupportedCapability("combined conflict patches"));
        }
        let mut changes: Vec<_> = legacy
            .unwrap_or_else(|| crate::status::staged_changes(&old, &new))
            .into_iter()
            .filter(|(path, _)| selected(path))
            .chain(conflicts.into_iter().map(|path| (path, b'U')))
            .map(|(path, code)| DiffChange {
                path,
                code,
                rename: None,
            })
            .collect();
        changes.sort_unstable_by(|a, b| a.path.cmp(&b.path));
        let mut report = DiffReport::default();
        if changes.is_empty() {
            return Ok(report);
        }
        let mut objects = InspectionObjects::new(self, &common)?;
        let before: BTreeMap<_, _> = old
            .iter()
            .filter(|entry| entry.stage == 0)
            .map(|entry| (entry.path.as_slice(), entry))
            .collect();
        let after: BTreeMap<_, _> = new
            .iter()
            .filter(|entry| entry.stage == 0 && !entry.intent_to_add)
            .map(|entry| (entry.path.as_slice(), entry))
            .collect();
        if let Some(threshold) = renames {
            let mut pairs =
                detect_renames(&changes, &before, &after, threshold, |entry| match versions
                    .get(&entry.path)
                {
                    Some(version) => Ok(version.data.clone()),
                    None => Ok(diff_blob(&mut objects, entry)?.data),
                })?;
            let used: BTreeSet<_> = pairs.values().map(|pair| pair.from.clone()).collect();
            changes.retain(|change| change.code != b'D' || !used.contains(&change.path));
            for change in &mut changes {
                if let Some(rename) = pairs.remove(&change.path) {
                    change.code = b'R';
                    change.rename = Some(rename);
                }
            }
        }
        let all = request
            .filter
            .selects_all(changes.iter().map(|change| change.code));
        changes.retain(|change| all || request.filter.matches(change.code));
        let worktree = matches!(source, IndexToWorktree | TreeToWorktree(_));
        for change in changes {
            let path = change.path.as_slice();
            let from = change.rename.as_ref().map_or(path, |rename| &rename.from);
            let old_entry = before
                .get(from)
                .filter(|entry| !entry.intent_to_add || change.code == b'D');
            let new_entry = after.get(path);
            let mut stat = None;
            if change.code != b'U' && (payload || inspect_lines) {
                let old = old_entry
                    .map(|entry| diff_blob(&mut objects, entry))
                    .transpose()?;
                let new = if let Some(version) = versions.remove(path) {
                    Some(version)
                } else {
                    new_entry
                        .map(|entry| diff_blob(&mut objects, entry))
                        .transpose()?
                };
                let display = change.rename.as_ref().map_or_else(
                    || change.path.clone(),
                    |rename| rename_stat_path(&rename.from, path),
                );
                let pair = DiffPair {
                    from,
                    to: path,
                    old: old.as_ref(),
                    new: new.as_ref(),
                    rename: change.rename.as_ref(),
                };
                // Path and raw rows describe the original pair. Content options
                // affect patches, statistics, checks and the difference bit.
                stat = report_pair(&mut report, &pair, display, change.code, request)?;
            } else {
                report.different = true;
            }
            if request.raw || style == HistoryDiff::Stat {
                let endpoint = |entry: &&IndexEntry, unset| DiffEndpoint {
                    mode: entry.mode,
                    id: if unset {
                        ObjectId::null(entry.id.kind())
                    } else {
                        entry.id
                    },
                };
                report.raw.push(RawDiff {
                    path: change.path.clone(),
                    from: change.rename.as_ref().map(|rename| rename.from.clone()),
                    old: old_entry.map(|entry| endpoint(entry, false)),
                    new: new_entry.map(|entry| endpoint(entry, worktree && !worktree_ids)),
                    status: change.code,
                    similarity: change.rename.as_ref().map(|rename| rename.score),
                    stat,
                });
            }
            report.entries.push(change);
        }
        Ok(report)
    }
}

pub(crate) struct DiffPair<'a> {
    pub(crate) from: &'a [u8],
    pub(crate) to: &'a [u8],
    pub(crate) old: Option<&'a Version>,
    pub(crate) new: Option<&'a Version>,
    pub(crate) rename: Option<&'a Rename>,
}

pub(crate) fn report_pair(
    report: &mut DiffReport,
    pair: &DiffPair<'_>,
    display: Vec<u8>,
    status: u8,
    request: &DiffRequest<'_>,
) -> Result<Option<crate::log_show::FileStat>, Error> {
    let old = pair.old.map_or(&[][..], |version| version.data.as_slice());
    let new = pair.new.map_or(&[][..], |version| version.data.as_slice());
    let binary = is_binary(old, new);
    let text = (old != new && !binary).then(|| TextChanges::new(old, new, &request.content));
    let visible = status != b'M'
        || pair
            .old
            .zip(pair.new)
            .is_some_and(|(a, b)| a.mode != b.mode)
        || binary && old != new
        || text.as_ref().is_some_and(|text| !text.is_empty());
    report.different |= visible;
    let mut stat = None;
    if visible {
        if request.style == HistoryDiff::Stat {
            let mut row = crate::log_show::FileStat {
                path: display,
                insertions: 0,
                deletions: 0,
                binary_sizes: (binary && old != new).then_some((old.len(), new.len())),
            };
            if let Some(text) = &text {
                text.count(&mut row);
            }
            report.diff.stats.push(row.clone());
            stat = Some(row);
        }
        if request.style == HistoryDiff::Patch {
            if status == b'T' {
                render_pair(
                    &mut report.diff.patch,
                    &DiffPair {
                        to: pair.from,
                        new: None,
                        ..*pair
                    },
                    &request.content,
                    None,
                )?;
                render_pair(
                    &mut report.diff.patch,
                    &DiffPair {
                        from: pair.to,
                        old: None,
                        ..*pair
                    },
                    &request.content,
                    None,
                )?;
            } else {
                render_pair(
                    &mut report.diff.patch,
                    pair,
                    &request.content,
                    text.as_ref(),
                )?;
            }
        }
    }
    if request.check
        && let Some(text) = text
    {
        let lines = text.check();
        if !lines.is_empty() {
            report.issues.push(CheckPath {
                path: pair.to.to_vec(),
                lines,
            });
        }
    }
    Ok(stat)
}

pub(crate) fn detect_renames(
    changes: &[DiffChange],
    before: &BTreeMap<&[u8], &IndexEntry>,
    after: &BTreeMap<&[u8], &IndexEntry>,
    threshold: u8,
    read_blob: impl FnMut(&IndexEntry) -> Result<Vec<u8>, Error>,
) -> Result<BTreeMap<Vec<u8>, Rename>, Error> {
    fn candidates<'a>(
        changes: &[DiffChange],
        code: u8,
        entries: &BTreeMap<&[u8], &'a IndexEntry>,
    ) -> Vec<&'a IndexEntry> {
        changes
            .iter()
            .filter(|change| change.code == code)
            .filter_map(|change| entries.get(change.path.as_slice()).copied())
            .collect::<Vec<_>>()
    }
    rename::detect(
        &candidates(changes, b'D', before),
        &candidates(changes, b'A', after),
        threshold,
        read_blob,
    )
}

pub(crate) fn rename_stat_path(before: &[u8], after: &[u8]) -> Vec<u8> {
    let prefix = before
        .iter()
        .zip(after)
        .take_while(|(a, b)| a == b)
        .enumerate()
        .filter(|(_, (byte, _))| **byte == b'/')
        .last()
        .map_or(0, |(index, _)| index + 1);
    let suffix = before[prefix..]
        .iter()
        .rev()
        .zip(after[prefix..].iter().rev())
        .take_while(|(a, b)| a == b)
        .enumerate()
        .filter(|(_, (byte, _))| **byte == b'/')
        .last()
        .map_or(0, |(index, _)| index + 1);
    if prefix == 0 && suffix == 0 {
        return [before, b" => ", after].concat();
    }
    [
        &before[..prefix],
        b"{",
        &before[prefix..before.len() - suffix],
        b" => ",
        &after[prefix..after.len() - suffix],
        b"}",
        &after[after.len() - suffix..],
    ]
    .concat()
}

pub(crate) fn validate_literal_paths(paths: &[Vec<u8>]) -> Result<(), Error> {
    for path in paths {
        let path = path.strip_suffix(b"/").unwrap_or(path);
        if path.starts_with(b":") {
            return Err(Error::UnsupportedCapability("pathspec magic"));
        }
        if path != b"." {
            crate::inspection::validate_path(path)?;
        }
    }
    Ok(())
}

fn index_source(cached: bool) -> DiffSource<'static> {
    if cached {
        DiffSource::HeadToIndex
    } else {
        DiffSource::IndexToWorktree
    }
}

pub(crate) fn diff_blob(
    objects: &mut InspectionObjects,
    entry: &IndexEntry,
) -> Result<Version, Error> {
    if !matches!(entry.mode, 0o100644 | 0o100755 | 0o120000) {
        return Err(Error::UnsupportedCapability(
            "submodule or unknown-mode patches",
        ));
    }
    let (actual, data) = objects.read(entry.id)?;
    if actual != ObjectKind::Blob {
        return Err(Error::UnexpectedKind {
            expected: ObjectKind::Blob,
            actual,
        });
    }
    Ok(Version {
        mode: entry.mode,
        id: entry.id,
        data,
    })
}

pub(crate) struct WorktreeRead<'a> {
    anchor: &'a Anchor,
    repo: &'a Repository,
    objects: InspectionObjects,
    snapshot: MetadataSnapshot,
    autocrlf: bool,
    pub(crate) ignorecase: bool,
    filemode: bool,
    symlinks: bool,
}

impl<'a> WorktreeRead<'a> {
    pub(crate) fn new(
        repo: &'a Repository,
        anchor: &'a Anchor,
        common: &'a Anchor,
        entries: &[IndexEntry],
        directories: impl IntoIterator<Item = &'a [u8]>,
    ) -> Result<Self, Error> {
        let mut objects = InspectionObjects::new(repo, common)?;
        crate::write::failpoint("inspect.before-info-read")?;
        let (exclude, attributes) = read_info_metadata(common)?;
        let ignorecase = repo.config_bool("core.ignorecase")?.unwrap_or(false);
        let mut snapshot = MetadataSnapshot::new(ignorecase, exclude, attributes);
        snapshot.read_directory(anchor, b"")?;
        for entry in entries {
            crate::status::tracked_parents(anchor, &entry.path, |directory| {
                snapshot.read_directory(anchor, directory).map(drop)
            })?;
        }
        for directory in directories {
            snapshot.read_directory(anchor, directory)?;
        }
        // A missing worktree .gitattributes can be supplied by the index.
        for entry in entries.iter().filter(|entry| {
            entry.stage == 0
                && !entry.intent_to_add
                && entry.mode & 0o170000 == 0o100000
                && entry.path.rsplit(|&byte| byte == b'/').next() == Some(b".gitattributes")
        }) {
            if snapshot.bytes(&entry.path).is_none()
                && crate::status::tracked_parents(anchor, &entry.path, |_| Ok(()))?
            {
                let blob = diff_blob(&mut objects, entry)?;
                snapshot.insert(entry.path.clone(), blob.data);
            }
        }
        let autocrlf = repo
            .config_value("core.autocrlf")
            .is_some_and(|value| value.eq_ignore_ascii_case(b"input"))
            || repo.config_bool("core.autocrlf")?.unwrap_or(false);
        Ok(Self {
            anchor,
            repo,
            objects,
            snapshot,
            autocrlf,
            ignorecase,
            filemode: repo.config_bool("core.filemode")?.unwrap_or(true),
            symlinks: repo.config_bool("core.symlinks")?.unwrap_or(true),
        })
    }

    pub(crate) fn is_ignored(&self, path: &[u8], is_dir: bool) -> Result<bool, Error> {
        self.snapshot.is_ignored(path, is_dir)
    }

    pub(crate) fn change(
        &mut self,
        entry: &IndexEntry,
    ) -> Result<Option<(u8, Option<Version>)>, Error> {
        if entry.assume_unchanged || entry.skip_worktree {
            return Ok(None);
        }
        let version = self.version(entry)?;
        let code = match &version {
            None => b'D',
            Some(_) if entry.intent_to_add => b'A',
            Some(new) if entry.mode & 0o170000 != new.mode & 0o170000 => b'T',
            Some(new) if entry.id != new.id || entry.mode != new.mode => b'M',
            _ => return Ok(None),
        };
        Ok(Some((code, version)))
    }

    pub(crate) fn blame_version(&mut self, entry: &IndexEntry) -> Result<Option<Version>, Error> {
        let attrs = self.snapshot.attributes(&entry.path)?;
        if [b"filter".as_slice(), b"working-tree-encoding"]
            .iter()
            .any(|key| matches!(attrs.get(*key), Some(Attribute::Set | Attribute::Value(_))))
        {
            return Err(Error::UnsupportedCapability("blame worktree conversion"));
        }
        let version = self.version(entry)?;
        if version
            .as_ref()
            .is_some_and(|version| !matches!(version.mode, 0o100644 | 0o100755))
        {
            return Err(Error::UnsupportedCapability(
                "blame requires a regular file",
            ));
        }
        Ok(version)
    }

    pub(crate) fn version(&mut self, entry: &IndexEntry) -> Result<Option<Version>, Error> {
        Ok(self
            .version_with_stat(entry, false)?
            .map(|(version, _)| version))
    }

    pub(crate) fn version_with_stat(
        &mut self,
        entry: &IndexEntry,
        refresh: bool,
    ) -> Result<Option<(Version, Stat)>, Error> {
        let path = &entry.path;
        if !crate::status::tracked_parents(self.anchor, path, |_| Ok(()))? {
            return Ok(None);
        }
        let Some(meta) = self.anchor.lstat(path)? else {
            return Ok(None);
        };
        crate::write::failpoint("inspect.before-leaf-open")?;
        let changed = || Error::UnsupportedCapability("tracked path changed while opening");
        let mut stat = Stat::default();
        let (mode, data) = match meta.kind {
            Kind::Dir => return Ok(None),
            Kind::Symlink => {
                let target = self.anchor.read_link(path)?;
                if self.anchor.lstat(path)? != Some(meta) {
                    return Err(changed());
                }
                if refresh {
                    stat = refresh_stat(meta);
                }
                (0o120000, target)
            }
            Kind::File { .. } => {
                let (mut file, opened) = self.anchor.open_read(path)?;
                if opened.id != meta.id || refresh && opened != meta {
                    return Err(changed());
                }
                let (mode, data) = if entry.mode == 0o120000 && !self.symlinks {
                    let mut data = Vec::new();
                    file.read_to_end(&mut data)?;
                    (0o120000, data)
                } else {
                    let executable = if self.filemode {
                        opened.kind == (Kind::File { executable: true })
                    } else {
                        entry.mode == 0o100755
                    };
                    let mode = if executable { 0o100755 } else { 0o100644 };
                    (mode, self.convert(&mut file, entry)?)
                };
                if refresh {
                    if self.anchor.lstat(path)? != Some(meta) {
                        return Err(changed());
                    }
                    stat = refresh_stat(meta);
                    #[cfg(unix)]
                    {
                        use std::os::unix::fs::MetadataExt;
                        let metadata = file.metadata()?;
                        stat.uid = metadata.uid();
                        stat.gid = metadata.gid();
                    }
                }
                (mode, data)
            }
            Kind::Other => {
                return Err(Error::UnsupportedCapability(
                    "special tracked worktree file",
                ));
            }
        };
        let id = hash_object(self.repo.object_hash(), ObjectKind::Blob, &data)?;
        Ok(Some((Version { mode, data, id }, stat)))
    }

    fn convert(&mut self, mut file: impl Read, entry: &IndexEntry) -> Result<Vec<u8>, Error> {
        let attrs = self.snapshot.attributes(&entry.path)?;
        let attr = |name: &[u8]| attrs.get(name).unwrap_or(&Attribute::Unspecified);
        if matches!(attr(b"working-tree-encoding"), Attribute::Value(encoding) if !encoding.eq_ignore_ascii_case(b"utf-8") && !encoding.eq_ignore_ascii_case(b"utf8"))
        {
            return Err(Error::UnsupportedCapability(
                "working-tree-encoding conversion",
            ));
        }

        let mut data = Vec::new();
        file.read_to_end(&mut data)?;
        if let Some(filtered) = crate::filter::clean(
            &self.repo.inner,
            attrs.get(b"filter".as_slice()),
            &entry.path,
            &data,
        )? {
            data = filtered;
        }
        if attr(b"ident") == &Attribute::Set {
            data = collapse_ident(&data);
        }
        let text = match attr(b"text") {
            Attribute::Unspecified => attr(b"crlf"),
            text => text,
        };
        let explicit_eol = matches!(attr(b"eol"), Attribute::Value(eol) if matches!(eol.as_slice(), b"lf" | b"crlf"));
        let auto = match text {
            Attribute::Value(mode) => mode == b"auto",
            Attribute::Unspecified => self.autocrlf && !explicit_eol,
            _ => false,
        };
        if matches!(text, Attribute::Unset)
            || !(auto || explicit_eol || matches!(text, Attribute::Set))
            || !has_crlf(&data)
        {
            return Ok(data);
        }
        if auto
            && (!looks_like_text(&data)
                || (!entry.intent_to_add && has_index_crlf(&mut self.objects, entry)?))
        {
            return Ok(data);
        }

        let mut normalized = Vec::with_capacity(data.len());
        let mut input = data.as_slice();
        while let Some(offset) = input.iter().position(|&byte| byte == b'\r') {
            let length = offset + usize::from(input.get(offset + 1) != Some(&b'\n'));
            normalized.extend_from_slice(&input[..length]);
            input = &input[offset + 1..];
        }
        normalized.extend_from_slice(input);
        Ok(normalized)
    }
}

fn refresh_stat(meta: Meta) -> Stat {
    let time = |(secs, nsecs)| Time {
        secs: secs as u32,
        nsecs,
    };
    let mut stat = Stat {
        ctime: time(meta.ctime),
        mtime: time(meta.mtime),
        size: meta.len as u32,
        ..Stat::default()
    };
    if cfg!(unix) {
        stat.dev = meta.id.volume as u32;
        stat.ino = meta.id.index as u32;
    }
    stat
}

fn has_crlf(data: &[u8]) -> bool {
    data.windows(2).any(|pair| pair == b"\r\n")
}

fn has_index_crlf(objects: &mut InspectionObjects, entry: &IndexEntry) -> Result<bool, Error> {
    Ok(entry.mode != 0o120000 && has_crlf(&diff_blob(objects, entry)?.data))
}

fn looks_like_text(data: &[u8]) -> bool {
    let mut printable = 0usize;
    let mut nonprintable = 0usize;
    for (index, &byte) in data.iter().enumerate() {
        match byte {
            0 => return false,
            b'\r' if data.get(index + 1) != Some(&b'\n') => return false,
            b'\r' | b'\n' => {}
            8 | 9 | 12 | 27 | 32..=126 | 128..=255 => printable += 1,
            26 if index + 1 == data.len() => {}
            _ => nonprintable += 1,
        }
    }
    (printable >> 7) >= nonprintable
}

fn collapse_ident(data: &[u8]) -> Vec<u8> {
    use bstr::ByteSlice;
    let mut output = Vec::with_capacity(data.len());
    let mut rest = data;
    while let Some(start) = rest.find(b"$Id:") {
        output.extend_from_slice(&rest[..start]);
        let value = &rest[start + 4..];
        match value.iter().position(|&byte| matches!(byte, b'$' | b'\n')) {
            Some(end) if value[end] == b'$' => {
                output.extend_from_slice(b"$Id$");
                rest = &value[end + 1..];
            }
            Some(end) => {
                output.extend_from_slice(&rest[start..start + 5 + end]);
                rest = &value[end + 1..];
            }
            None => {
                rest = &rest[start..];
                break;
            }
        }
    }
    output.extend_from_slice(rest);
    output
}

pub(crate) fn patch_path(prefix: &[u8], path: &[u8]) -> Vec<u8> {
    let bytes: Vec<_> = prefix.iter().chain(path).copied().collect();
    if bytes
        .iter()
        .all(|byte| (32..127).contains(byte) && ![b'"', b'\\'].contains(byte))
    {
        return bytes;
    }
    let mut quoted = vec![b'"'];
    for byte in bytes {
        match byte {
            b'"' | b'\\' => {
                quoted.push(b'\\');
                quoted.push(byte);
            }
            b'\n' => quoted.extend_from_slice(b"\\n"),
            b'\r' => quoted.extend_from_slice(b"\\r"),
            b'\t' => quoted.extend_from_slice(b"\\t"),
            32..=126 => quoted.push(byte),
            _ => quoted.extend_from_slice(format!("\\{byte:03o}").as_bytes()),
        }
    }
    quoted.push(b'"');
    quoted
}

pub(crate) fn render_patch(
    output: &mut Vec<u8>,
    path: &[u8],
    old: Option<&Version>,
    new: Option<&Version>,
) -> Result<(), Error> {
    render_change(output, path, old, new, None)
}

pub(crate) fn render_change(
    output: &mut Vec<u8>,
    path: &[u8],
    old: Option<&Version>,
    new: Option<&Version>,
    rename: Option<&Rename>,
) -> Result<(), Error> {
    let pair = DiffPair {
        from: rename.map_or(path, |r| &r.from),
        to: path,
        old,
        new,
        rename,
    };
    render_pair(output, &pair, &ContentDiff::default(), None)
}

fn render_pair(
    output: &mut Vec<u8>,
    pair: &DiffPair<'_>,
    options: &ContentDiff,
    text: Option<&TextChanges<'_>>,
) -> Result<(), Error> {
    let DiffPair {
        from,
        to: path,
        old,
        new,
        rename,
    } = *pair;
    if old.is_none() && new.is_none() {
        return Ok(());
    }
    if rename.is_none()
        && old
            .zip(new)
            .is_some_and(|(a, b)| a.mode == b.mode && a.data == b.data)
    {
        return Ok(());
    }
    let a = patch_path(b"a/", from.strip_prefix(b"/").unwrap_or(from));
    let b = patch_path(b"b/", path.strip_prefix(b"/").unwrap_or(path));
    output.extend_from_slice(b"diff --git ");
    output.extend_from_slice(&a);
    output.push(b' ');
    output.extend_from_slice(&b);
    output.push(b'\n');
    match (old, new) {
        (None, Some(new)) => writeln!(output, "new file mode {:06o}", new.mode)?,
        (Some(old), None) => writeln!(output, "deleted file mode {:06o}", old.mode)?,
        (Some(old), Some(new)) if old.mode != new.mode => {
            writeln!(
                output,
                "old mode {:06o}\nnew mode {:06o}",
                old.mode, new.mode
            )?;
        }
        _ => {}
    }
    if let Some(rename) = rename {
        writeln!(output, "similarity index {}%", rename.score)?;
        output.extend_from_slice(b"rename from ");
        output.extend_from_slice(&patch_path(b"", from));
        output.extend_from_slice(b"\nrename to ");
        output.extend_from_slice(&patch_path(b"", path));
        output.push(b'\n');
        if old.zip(new).is_some_and(|(a, b)| a.data == b.data) {
            return Ok(());
        }
    }
    let hash = old
        .or(new)
        .ok_or(Error::UnsupportedCapability("empty diff version"))?
        .id
        .kind();
    let old_id = old.map_or(ObjectId::null(hash), |version| version.id);
    let new_id = new.map_or(ObjectId::null(hash), |version| version.id);
    if old_id == new_id {
        return Ok(());
    }
    let (old_id, new_id) = (old_id.to_string(), new_id.to_string());
    let len = options
        .abbreviation
        .unwrap_or(old_id.len())
        .clamp(4, old_id.len());
    writeln_index(output, &old_id[..len], &new_id[..len], old, new)?;
    let old_data = old.map_or(&[][..], |version| version.data.as_slice());
    let new_data = new.map_or(&[][..], |version| version.data.as_slice());
    if old_data == new_data || text.is_some_and(TextChanges::is_empty) {
        return Ok(());
    }
    let old_label = if old.is_some() {
        a.as_slice()
    } else {
        b"/dev/null"
    };
    let new_label = if new.is_some() {
        b.as_slice()
    } else {
        b"/dev/null"
    };
    if is_binary(old_data, new_data) {
        output.extend_from_slice(b"Binary files ");
        output.extend_from_slice(old_label);
        output.extend_from_slice(b" and ");
        output.extend_from_slice(new_label);
        output.extend_from_slice(b" differ\n");
        return Ok(());
    }
    output.extend_from_slice(b"--- ");
    output.extend_from_slice(old_label);
    output.extend_from_slice(b"\n+++ ");
    output.extend_from_slice(new_label);
    output.push(b'\n');
    if let Some(text) = text {
        text.write_patch(output)?;
    } else if options.abbreviation.is_none()
        && options.context == 3
        && options.whitespace == crate::diff_options::Whitespace::Exact
        && !options.ignore_blank_lines
    {
        let diff = similar::TextDiff::from_lines(old_data, new_data);
        for hunk in diff.unified_diff().context_radius(3).iter_hunks() {
            hunk.to_writer(&mut *output)?;
        }
    } else {
        TextChanges::new(old_data, new_data, options).write_patch(output)?;
    }
    Ok(())
}

fn writeln_index(
    output: &mut Vec<u8>,
    old_id: &str,
    new_id: &str,
    old: Option<&Version>,
    new: Option<&Version>,
) -> Result<(), Error> {
    write!(output, "index {old_id}..{new_id}")?;
    if let Some((old, _)) = old.zip(new).filter(|(old, new)| old.mode == new.mode) {
        write!(output, " {:06o}", old.mode)?;
    }
    output.push(b'\n');
    Ok(())
}
