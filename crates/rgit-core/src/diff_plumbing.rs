//! Raw diff records shared by the tree and index plumbing commands.

use std::collections::{BTreeMap, BTreeSet};

use crate::diff::{DiffChange, Version, WorktreeRead, classify_similarity, diff_blob};
use crate::inspection::{InspectionObjects, decode_tree, tree_mode_bits, validate_path};
use crate::log_show::{Commit, FileStat, file_stat};
use crate::pathspec::Pathspecs;
use crate::{BStr, Error, IndexEntry, ObjectId, ObjectKind, Repository};
use rgit_kernel::tree::TreeMode;

/// Deterministic anchored filesystem operation counts captured inside
/// [`measure_worktree_io`] for performance/syscall regression tests.
#[doc(hidden)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct WorktreeIoCounts {
    pub dir_opens: usize,
    pub lstats: usize,
    pub file_opens: usize,
    pub file_reads: usize,
}

/// Measure anchored worktree filesystem operations on the current thread and
/// any scoped inspection worker threads it spawns.
#[doc(hidden)]
pub fn measure_worktree_io<T>(run: impl FnOnce() -> T) -> (T, WorktreeIoCounts) {
    let (result, counts) = crate::fsx::measure_io(run);
    (
        result,
        WorktreeIoCounts {
            dir_opens: counts.dir_opens,
            lstats: counts.lstats,
            file_opens: counts.file_opens,
            file_reads: counts.file_reads,
        },
    )
}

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
    pub filter: Option<&'a crate::diff_options::DiffFilter>,
    pub recursive: bool,
    pub show_trees: bool,
    pub find_object: Option<ObjectId>,
    pub max_depth: Option<usize>,
    pub stats: bool,
    pub root: bool,
    pub renames: Option<u8>,
    pub similarity: crate::SimilarityOptions,
    pub paths: &'a [Vec<u8>],
}

pub struct TreeDiff {
    pub header: Vec<ObjectId>,
    pub rows: Vec<RawDiff>,
}

impl Repository {
    /// Render already classified tree pairs. No worktree path is ever opened.
    pub fn pair_diff(
        &self,
        rows: &[RawDiff],
        style: crate::log_show::HistoryDiff,
        mut content: crate::diff_options::ContentDiff<'_>,
    ) -> Result<crate::log_show::CommitDiff, Error> {
        let common = self.common_anchor()?;
        let mut objects = InspectionObjects::new(self, &common)?;
        if content.algorithm.is_none() {
            content.algorithm = self
                .config_value("diff.algorithm")
                .map(crate::diff_options::DiffAlgorithm::parse)
                .transpose()?;
        }
        if content.indent_heuristic.is_none() {
            content.indent_heuristic = self.config_bool("diff.indentheuristic")?;
        }
        // Resolve the configured or automatic minimum once for the whole
        // patch. Individual IDs may need more digits to be unambiguous.
        let mut abbreviations = content
            .abbreviation
            .map(|n| self.abbreviations((!content.auto_abbrev).then_some(n)))
            .transpose()?;
        let mut report = crate::DiffReport::default();
        for row in rows {
            let old = row
                .old
                .map(|ep| stat_blob(&mut objects, row.from.as_deref().unwrap_or(&row.path), ep))
                .transpose()?;
            let new = row
                .new
                .map(|ep| stat_blob(&mut objects, &row.path, ep))
                .transpose()?;
            let change = DiffChange {
                path: row.path.clone(),
                code: row.status,
                rename: row.from.as_ref().map(|from| crate::Rename {
                    from: from.clone(),
                    score: row.similarity.unwrap_or(100),
                }),
                dissimilarity: row.similarity.filter(|_| row.status == b'M'),
            };
            crate::diff::render_classified_with_ids(
                &mut report,
                &change,
                old.as_ref(),
                new.as_ref(),
                style,
                content,
                abbreviations.as_mut(),
            )?;
        }
        Ok(report.diff)
    }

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
        let [old, new] = tree_snapshots(
            self,
            &mut objects,
            [old, Some(new)],
            recursive,
            options.paths,
            Some(options),
        )?;
        let before = stage_zero(&old);
        let after = stage_zero(&new);
        let duplicates = old.len() != before.len() || new.len() != after.len();
        let mut rows = if duplicates {
            compare_occurrences(&old, &new)
        } else {
            compare(&before, &after, &BTreeSet::new())
        };
        if !duplicates {
            let mut similarity = options.similarity;
            similarity.configure_limit(self)?;
            pair_rows(
                &mut rows,
                &before,
                &after,
                options.renames,
                similarity,
                |entry, _| Ok(diff_blob(&mut objects, entry)?.data),
            )?;
        }
        if let Some(id) = options.find_object {
            rows.retain(|row| {
                row.old.is_some_and(|e| e.id == id) || row.new.is_some_and(|e| e.id == id)
            });
        }
        if let Some(filter) = options.filter {
            filter.retain(&mut rows, |row| {
                crate::diff_options::DiffFilter::pair_status(row.status, row.similarity)
            });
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
        self.diff_index_with_similarity(revision, paths, cached, stats, None, Default::default())
    }

    pub fn diff_index_with_similarity(
        &self,
        revision: Option<&BStr>,
        paths: &[Vec<u8>],
        cached: bool,
        stats: bool,
        renames: Option<u8>,
        similarity: crate::SimilarityOptions,
    ) -> Result<Vec<RawDiff>, Error> {
        #[cfg(not(target_os = "macos"))]
        if !cached
            && revision.is_none()
            && !similarity.copies_harder
            && paths.is_empty()
            && !crate::diff::failpoint_active()
            && self.config_bool("index.sparse")? != Some(true)
            && matches!(self.config_bool("core.fsmonitor"), Ok(None | Some(false)))
        {
            let git = self.git_dir_anchor()?;
            let common = self.common_anchor()?;
            let hash = self.object_hash();
            if let Some(rows) = crate::status::cache_tree::with_verified_v2_index_mtime(
                &git,
                hash,
                |v2, modified| -> Result<Option<Vec<RawDiff>>, Error> {
                    if v2.has_fsmonitor() || v2.len() < 512 {
                        return Ok(None);
                    }
                    let wt = self.worktree_anchor()?;
                    let policy = crate::status::StatPolicy::read(self, modified)?;
                    let Some((dirty_list, saw_gitlink, parallel_batch)) =
                        v2.parallel_stat_dirty(&wt, &policy)
                    else {
                        return Ok(None);
                    };
                    if parallel_batch {
                        crate::status::record_parallel_stat_batch();
                    }
                    if dirty_list.is_empty() && !saw_gitlink {
                        self.inspection_execution_policy()?;
                        crate::conversion::Config::read(&self.inner)?;
                        crate::replace::for_reads(&self.inner)?;
                        self.config_bool("core.sparseCheckout")?;
                        return Ok(Some(Vec::new()));
                    }
                    if saw_gitlink || dirty_list.len() > 256 {
                        return Ok(None);
                    }
                    // Reuse the verified v2 index and parallel stat pass for
                    // small dirty sets instead of re-reading and re-statting
                    // the whole index on fallback.
                    self.inspection_execution_policy()?;
                    let mut indexed_attributes = Vec::new();
                    let mut checked_dirs = std::collections::HashSet::<&[u8]>::new();
                    let mut attr_buf = Vec::new();
                    let mut push_attr = |attr_path: &[u8]| {
                        let mut pos = v2.lower_bound(attr_path);
                        while pos < v2.len() && v2.path(pos) == attr_path {
                            if let Some(entry) = v2.entry(pos) {
                                indexed_attributes.push(entry);
                            }
                            pos += 1;
                        }
                    };
                    push_attr(b".gitattributes");
                    for &pos in &dirty_list {
                        let path = v2.path(pos);
                        for (idx, &byte) in path.iter().enumerate() {
                            if byte == b'/' && checked_dirs.insert(&path[..idx]) {
                                attr_buf.clear();
                                attr_buf.extend_from_slice(&path[..idx]);
                                attr_buf.extend_from_slice(b"/.gitattributes");
                                push_attr(&attr_buf);
                            }
                        }
                    }
                    indexed_attributes
                        .sort_unstable_by(|a, b| (&a.path, a.stage).cmp(&(&b.path, b.stage)));
                    let mut worktree =
                        WorktreeRead::new_lazy(self, &wt, &common, indexed_attributes)?;
                    let pairing = renames.is_some() || similarity.active();
                    let mut old = Vec::new();
                    let mut target = Vec::new();
                    let mut versions = BTreeMap::new();
                    for pos in dirty_list {
                        let Some(row) = v2.entry_ref(pos) else {
                            return Ok(None);
                        };
                        let change = worktree.change_row(row, None)?;
                        if change.is_none() && !row.intent_to_add {
                            continue;
                        }
                        if !row.intent_to_add {
                            old.push(row.to_index_entry());
                        }
                        match change {
                            Some((_, Some(version))) => {
                                let mut current = row.to_index_entry();
                                current.mode = version.mode;
                                current.id = ObjectId::null(hash);
                                current.intent_to_add = false;
                                target.push(current);
                                if stats || pairing {
                                    versions.insert(row.path.to_vec(), version);
                                }
                            }
                            Some((_, None)) => {}
                            None => target.push(row.to_index_entry()),
                        }
                    }
                    let before = stage_zero(&old);
                    let after = stage_zero(&target);
                    let ignored = BTreeSet::new();
                    let mut rows = compare(&before, &after, &ignored);
                    if pairing {
                        let mut objects = InspectionObjects::new(self, &common)?;
                        pair_rows(
                            &mut rows,
                            &before,
                            &after,
                            renames,
                            similarity,
                            |entry, is_old| {
                                if !is_old && let Some(version) = versions.get(&entry.path) {
                                    return Ok(version.data.clone());
                                }
                                Ok(diff_blob(&mut objects, entry)?.data)
                            },
                        )?;
                    }
                    rows.sort_by(|a, b| a.path.cmp(&b.path));
                    if stats {
                        let mut objects = InspectionObjects::new(self, &common)?;
                        collect_stats(&mut objects, &mut rows, &mut versions)?;
                    }
                    Ok(Some(rows))
                },
            )? {
                return Ok(rows);
            }
        }
        if cached
            && !similarity.copies_harder
            && paths.is_empty()
            && let Some(rev) = revision
        {
            let git = self.git_dir_anchor()?;
            let common = self.common_anchor()?;
            let hash = self.object_hash();
            if let Some(rows) = crate::status::cache_tree::with_verified_v2_index(
                &git,
                hash,
                |v2| -> Result<Option<Vec<RawDiff>>, Error> {
                    use crate::status::cache_tree::{head_view_v2, staged_against_v2};
                    let mut objects = InspectionObjects::new(self, &common)?;
                    if objects.has_replacements() {
                        return Ok(None);
                    }
                    let root = objects.tree_id(self.resolve(rev)?, hash)?;
                    let cache = v2.cache_tree();
                    let head = head_view_v2(
                        &mut objects,
                        root,
                        hash,
                        v2,
                        cache.as_ref(),
                        crate::bomb_guard::BombGuardPolicy::for_repo(self)?,
                    )?;
                    let staged =
                        staged_against_v2(&head.entries, v2, head.outside_shared(v2.len()));
                    let old = head.entries;
                    let target: Vec<IndexEntry> = staged
                        .iter()
                        .filter_map(|(path, _)| v2.stage_zero(path))
                        .collect();
                    let before = stage_zero(&old);
                    let after = stage_zero(&target);
                    let ignored = BTreeSet::new();
                    let mut rows = compare(&before, &after, &ignored);
                    if renames.is_some() || similarity.active() {
                        pair_rows(
                            &mut rows,
                            &before,
                            &after,
                            renames,
                            similarity,
                            |entry, _| Ok(diff_blob(&mut objects, entry)?.data),
                        )?;
                    }
                    rows.sort_by(|a, b| a.path.cmp(&b.path));
                    if stats {
                        collect_stats(&mut objects, &mut rows, &mut BTreeMap::new())?;
                    }
                    Ok(Some(rows))
                },
            )?
            .flatten()
            {
                return Ok(rows);
            }
        }
        let mut pending = crate::store::index::PendingChecksum::default();
        let rows = self.diff_index_with_similarity_unverified(
            revision,
            paths,
            cached,
            stats,
            renames,
            similarity,
            &mut pending,
        );
        // A damaged index outranks whatever it led to.
        pending.finish()?;
        rows
    }

    #[allow(clippy::too_many_arguments)]
    fn diff_index_with_similarity_unverified(
        &self,
        revision: Option<&BStr>,
        paths: &[Vec<u8>],
        cached: bool,
        stats: bool,
        renames: Option<u8>,
        similarity: crate::SimilarityOptions,
        pending: &mut crate::store::index::PendingChecksum,
    ) -> Result<Vec<RawDiff>, Error> {
        let pairing = renames.is_some() || similarity.active();
        let specs = validate_paths(paths)?;
        let git = self.git_dir_anchor()?;
        let common = self.common_anchor()?;
        let hash = self.object_hash();
        let (index, baseline) =
            self.read_index_view_deferred(&git, pending, || -> Result<_, Error> {
                let Some(rev) = revision else { return Ok(None) };
                let mut objects = InspectionObjects::new(self, &common)?;
                let root = objects.tree_id(self.resolve(rev)?, hash)?;
                Ok(Some((objects, root)))
            })?;
        let mut old = Vec::new();
        let mut target = Vec::new();
        let mut versions = BTreeMap::new();
        let mut conflicts = BTreeMap::new();
        let mut reader = None;
        let wt;
        // Unchanged copy sources are needed only for --find-copies-harder.
        let prune = !similarity.copies_harder;
        let mut positions = None;
        if let Some((mut objects, root)) = baseline? {
            if cached && prune && paths.is_empty() && !objects.has_replacements() {
                use crate::status::cache_tree::{CacheTree, head_view};
                let cache = CacheTree::for_index(&index, hash)?;
                let head = head_view(
                    &mut objects,
                    root,
                    hash,
                    &index,
                    Some(&cache),
                    crate::bomb_guard::BombGuardPolicy::for_repo(self)?,
                )?;
                positions = Some(head.outside_shared(index.len()));
                old = head.entries;
            } else {
                old = tree_snapshot(self, &mut objects, root, true, paths)?;
                old.retain(|row| specs.select(&row.path));
            }
        }
        let mut record_conflict = |row: crate::store::index::EntryRef<'_>| {
            let previous = conflicts
                .entry(row.path.to_vec())
                .or_insert_with(|| row.to_index_entry());
            if row.stage == 2 {
                *previous = row.to_index_entry();
            }
        };
        if cached {
            let mut add = |pos| {
                if let Some(row) = index.get(pos)
                    && specs.select(row.path)
                {
                    if row.stage != 0 {
                        record_conflict(row);
                    } else {
                        if revision.is_none() && !row.intent_to_add {
                            old.push(row.to_index_entry());
                        }
                        target.push(row.to_index_entry());
                    }
                }
            };
            if let Some(positions) = positions {
                positions.for_each(add);
            } else {
                (0..index.len()).for_each(&mut add);
            }
        } else {
            self.inspection_execution_policy()?;
            wt = self.worktree_anchor()?;
            let worktree = reader.insert(WorktreeRead::new_lazy(
                self,
                &wt,
                &common,
                index
                    .iter()
                    .filter(|entry| entry.path.ends_with(b".gitattributes"))
                    .map(|row| row.to_index_entry()),
            )?);
            #[cfg(target_os = "macos")]
            worktree.enable_apfs_cache(&git, index.modified());
            let monitor = crate::fsmonitor::precise(self, &git, index.fsmonitor());
            let trust =
                crate::status::Trust::new(self, &index, monitor.as_ref(), worktree.ignorecase)?;
            worktree.set_monitor(monitor.unwrap_or_default());
            let mut dirs = crate::status::DirCache::new(&wt);
            let mut checks = crate::diff::ContentChecks::new(&index, &trust, paths.is_empty());
            let skip_clean = revision.is_none() && prune;
            for pos in 0..index.len() {
                if skip_clean && checks.parallel_stat() && checks.proven(worktree, pos) {
                    continue;
                }
                let Some(row) = index.get(pos) else { continue };
                if !specs.select(row.path) {
                    continue;
                }
                if row.stage != 0 {
                    record_conflict(row);
                    continue;
                }
                if row.mode == 0o160000 && !row.skip_worktree && !row.assume_valid {
                    return Err(Error::UnsupportedCapability("submodule worktree status"));
                }
                let change = checks.tracked_change(worktree, &mut dirs, pos, row)?;
                if skip_clean && change.is_none() && !row.intent_to_add {
                    continue;
                }
                if revision.is_none() && !row.intent_to_add {
                    old.push(row.to_index_entry());
                }
                match change {
                    Some((_, Some(version))) => {
                        let mut current = row.to_index_entry();
                        current.mode = version.mode;
                        current.id = ObjectId::null(hash);
                        current.intent_to_add = false;
                        target.push(current);
                        if stats || pairing {
                            versions.insert(row.path.to_vec(), version);
                        }
                    }
                    Some((_, None)) => {}
                    None if !row.intent_to_add || revision.is_none() => {
                        target.push(row.to_index_entry())
                    }
                    None => {}
                }
            }
            #[cfg(target_os = "macos")]
            {
                pending.finish()?;
                worktree.finish_apfs_cache();
            }
        }
        let before = stage_zero(&old);
        let after = stage_zero(&target);
        let ignored = conflicts.keys().map(Vec::as_slice).collect();
        let mut rows = compare(&before, &after, &ignored);
        if pairing {
            let mut objects = InspectionObjects::new(self, &common)?;
            pair_rows(
                &mut rows,
                &before,
                &after,
                renames,
                similarity,
                |entry, old| {
                    if !old && let Some(version) = versions.get(&entry.path) {
                        return Ok(version.data.clone());
                    }
                    Ok(diff_blob(&mut objects, entry)?.data)
                },
            )?;
        }
        for (path, stage) in &conflicts {
            let path = path.as_slice();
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

fn pair_rows(
    rows: &mut Vec<RawDiff>,
    before: &BTreeMap<&[u8], &IndexEntry>,
    after: &BTreeMap<&[u8], &IndexEntry>,
    renames: Option<u8>,
    similarity: crate::SimilarityOptions,
    read: impl FnMut(&IndexEntry, bool) -> Result<Vec<u8>, Error>,
) -> Result<(), Error> {
    if renames.is_none() && !similarity.active() {
        return Ok(());
    }
    let mut changes = rows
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
    let unhashed = |_: &[u8]| false;
    classify_similarity(
        &mut changes,
        before,
        after,
        renames,
        similarity,
        unhashed,
        read,
    )?;
    let mut pairs = BTreeMap::new();
    let mut used = BTreeSet::new();
    let mut scores = BTreeMap::new();
    for change in changes {
        if let Some(score) = change.dissimilarity {
            scores.insert(change.path.clone(), score);
        }
        if let Some(rename) = change.rename {
            if change.code == b'R' {
                used.insert(rename.from.clone());
            }
            pairs.insert(change.path, (change.code, rename));
        }
    }
    rows.retain(|row| row.status != b'D' || !used.contains(&row.path));
    for row in rows {
        row.similarity = if row.status == b'T' && similarity.rewrites.is_some() {
            Some(100)
        } else {
            scores.remove(&row.path)
        };
        if let Some((status, pair)) = pairs.remove(&row.path) {
            row.old = before
                .get(pair.from.as_slice())
                .map(|entry| endpoint(entry));
            row.similarity = Some(pair.score);
            row.from = Some(pair.from);
            row.status = status;
        }
    }

    Ok(())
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
        let mut stat = file_stat(row.path.clone(), old.as_ref(), new.as_ref());
        stat.from = row.from.clone();
        row.stat = Some(stat);
    }
    Ok(())
}

fn stat_blob(
    objects: &mut InspectionObjects,
    path: &[u8],
    endpoint: DiffEndpoint,
) -> Result<Version, Error> {
    diff_blob(objects, &endpoint.entry(path))
}

impl DiffEndpoint {
    pub(crate) fn entry(self, path: &[u8]) -> IndexEntry {
        IndexEntry {
            path: path.to_vec(),
            id: self.id,
            mode: self.mode,
            stage: 0,
            assume_unchanged: false,
            skip_worktree: false,
            intent_to_add: false,
        }
    }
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
    let [rows, _] = tree_snapshots(repo, objects, [Some(root), None], recursive, paths, None)?;
    Ok(rows)
}

/// Walk both sides together so an identical subtree costs no object reads.
/// Keep both occurrences for --find-copies-harder, which needs unchanged
/// sources. Single-tree callers and duplicate file records use the same decoder.
fn tree_snapshots(
    repo: &Repository,
    objects: &mut InspectionObjects,
    roots: [Option<ObjectId>; 2],
    recursive: bool,
    paths: &[Vec<u8>],
    listing: Option<&TreeDiffOptions<'_>>,
) -> Result<[Vec<IndexEntry>; 2], Error> {
    let max_depth = listing.and_then(|options| options.max_depth);
    let show_trees = listing.is_some_and(|options| options.show_trees);
    let specs = validate_paths(paths)?;
    let prune = listing.is_some_and(|options| !options.similarity.copies_harder);
    let mut guard = crate::bomb_guard::DagTracker::new(
        crate::bomb_guard::BombGuardPolicy::for_repo(repo)?,
        "diff-tree",
    );
    let guard_root = roots[0].or(roots[1]);
    let hash = repo.object_hash();
    let mut pending = vec![(Vec::<u8>::new(), roots, 0)];
    let mut rows = [Vec::new(), Vec::new()];
    let mut visited = 0;
    while let Some((directory, ids, depth)) = pending.pop() {
        if depth >= 128 {
            return Err(Error::UnsupportedCapability("tree plumbing depth limit"));
        }
        let mut children = BTreeMap::<Vec<u8>, [Option<ObjectId>; 2]>::new();
        for (side, id) in ids.into_iter().enumerate() {
            let Some(id) = id else { continue };
            let (kind, data) = objects.read(id)?;
            if kind != ObjectKind::Tree {
                return Err(Error::UnexpectedKind {
                    expected: ObjectKind::Tree,
                    actual: kind,
                });
            }
            let entries = match decode_tree(&data, repo.object_hash()) {
                // Only a read-only diff-tree listing can compare duplicate file
                // rows. All consumers that build an index or a merge tree stay strict.
                Err(Error::Kernel(rgit_kernel::KernelError::InvalidTreeOrder))
                    if listing.is_some() =>
                {
                    let mut rest = &data[..];
                    let mut records = Vec::new();
                    while !rest.is_empty() {
                        let (entry, tail) =
                            rgit_kernel::tree::parse_entry(rest, repo.object_hash())?;
                        if let Some(prev) = records.last() {
                            let order = rgit_kernel::tree::compare(prev, &entry);
                            if order.is_gt() || order.is_eq() && entry.mode == TreeMode::Tree {
                                return Err(rgit_kernel::KernelError::InvalidTreeOrder.into());
                            }
                        }
                        records.push(entry);
                        rest = tail;
                    }
                    records
                }
                other => other?,
            };
            for entry in entries {
                visited += 1;
                guard.charge_entries(1)?;
                if visited > u32::MAX as usize {
                    return Err(Error::UnsupportedCapability("tree plumbing entry limit"));
                }
                let mut path = [directory.as_slice(), entry.name].concat();
                validate_path(&path)?;
                let matches = specs.select(&path);
                if entry.mode == TreeMode::Tree {
                    let next = path.len();
                    let child_selected = !specs.is_empty() && specs.may_match_below(&path);
                    path.push(b'/');
                    // At the limit a changed subtree is a single 040000 row.
                    // A literal pathspec shifts the starting depth to that subtree.
                    let descend = match max_depth {
                        None => recursive || child_selected,
                        Some(limit) => {
                            let start = specs
                                .items()
                                .iter()
                                .filter_map(|spec| {
                                    let root =
                                        spec.pattern.strip_suffix(b"/").unwrap_or(&spec.pattern);
                                    if root.starts_with(&path) {
                                        Some(if root.len() > path.len() {
                                            depth + 1
                                        } else {
                                            depth
                                        })
                                    } else if path.starts_with(root)
                                        && path.get(root.len()) == Some(&b'/')
                                    {
                                        Some(root.split(|b| *b == b'/').count().saturating_sub(1))
                                    } else {
                                        None
                                    }
                                })
                                .max()
                                .unwrap_or(0);
                            depth < start.saturating_add(limit)
                        }
                    };
                    if descend {
                        if !matches && !child_selected {
                            continue;
                        }
                        if !show_trees || !matches {
                            children.entry(path).or_default()[side] = Some(entry.oid.into());
                            continue;
                        }
                        children.entry(path.clone()).or_default()[side] = Some(entry.oid.into());
                    }
                    path.truncate(next);
                }
                if matches {
                    crate::bomb_guard::try_reserve_entries(&mut rows[side], 1, "diff-tree")?;
                    rows[side].push(IndexEntry {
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
        let allow_root_preflight = specs.is_empty() && !prune;
        let allow_duplicate_files = listing.is_some();
        for (path, pair) in children {
            if !prune || pair[0] != pair[1] {
                for (side, child_opt) in pair.into_iter().enumerate() {
                    if let Some(child_id) = child_opt {
                        let root_for_side = roots[side].or(guard_root).unwrap_or(child_id);
                        guard.on_tree_edge_with_options(
                            root_for_side,
                            child_id,
                            hash,
                            allow_root_preflight,
                            allow_duplicate_files,
                            &mut |oid| {
                                let (kind, bytes) = objects.read(oid)?;
                                if kind != ObjectKind::Tree {
                                    return Err(Error::UnexpectedKind {
                                        expected: ObjectKind::Tree,
                                        actual: kind,
                                    });
                                }
                                Ok(bytes)
                            },
                        )?;
                    }
                }
                crate::bomb_guard::try_reserve_entries(&mut pending, 1, "diff-tree")?;
                pending.push((path, pair, depth + 1));
            }
        }
    }
    for side in &mut rows {
        side.sort_by(|a, b| a.path.cmp(&b.path));
    }
    Ok(rows)
}

fn validate_paths(paths: &[Vec<u8>]) -> Result<Pathspecs<'static>, Error> {
    Pathspecs::new(paths)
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

// In a malformed tree, compare the nth instance of a path with the
// nth instance on the other side. A path-keyed map would lose records.
fn compare_occurrences(mut old: &[IndexEntry], mut new: &[IndexEntry]) -> Vec<RawDiff> {
    let mut rows = Vec::new();
    while let Some(path) = old
        .first()
        .into_iter()
        .chain(new.first())
        .map(|r| r.path.as_slice())
        .min()
    {
        let take = |entries: &mut &[IndexEntry]| {
            if let Some((entry, tail)) = entries.split_first()
                && entry.path == path
            {
                *entries = tail;
                return Some(endpoint(entry));
            }
            None
        };
        compare_path(&mut rows, path, take(&mut old), take(&mut new));
    }
    rows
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
        compare_path(&mut rows, path, old, new);
    }
    rows
}

fn compare_path(
    rows: &mut Vec<RawDiff>,
    path: &[u8],
    old: Option<DiffEndpoint>,
    new: Option<DiffEndpoint>,
) {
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
