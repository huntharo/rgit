use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet};

use crate::diff::{ContentChecks, DiffChange, WorktreeRead, detect_renames, diff_blob};
use crate::fsx::{Anchor, Kind};
use crate::inspection::validate_path;
use crate::store::index::IndexView;
use crate::{Error, IndexEntry, ObjectId, Rename, Repository};

#[cfg(target_os = "macos")]
pub(crate) mod apfs;
pub(crate) mod cache_tree;
mod stat_cache;
mod trust;
mod untracked_cache;

pub(crate) use stat_cache::{DirCache, StatPolicy};
pub(crate) use trust::Trust;

/// Deterministic status/diff performance counters for regression tests.
#[doc(hidden)]
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct StatusPerfCounters {
    pub bloom_path_queries: usize,
    pub bloom_path_negatives: usize,
    pub index_path_probes: usize,
    pub max_index_path_range: usize,
    pub bloom_dir_queries: usize,
    pub bloom_dir_negatives: usize,
    pub index_dir_probes: usize,
    pub attribute_lookups: usize,
    pub clean_diff_exits: usize,
    pub single_pass_directories: usize,
    pub single_pass_jobs: usize,
    pub tree_reads: usize,
    #[cfg(target_os = "macos")]
    pub apfs_walk_batches: usize,
    pub parallel_stat_batches: usize,
    pub parallel_content_batches: usize,
    pub parallel_content_workers: usize,
    pub dir_aligned_partitions: usize,
}

thread_local! {
    static STATUS_PERF_COUNTERS: std::cell::Cell<Option<StatusPerfCounters>> =
        const { std::cell::Cell::new(None) };
}

/// Measure deterministic Bloom filter and parallel Content verification
/// counters on the current thread without emitting stderr telemetry.
#[doc(hidden)]
pub fn measure_status_perf<T>(operation: impl FnOnce() -> T) -> (T, StatusPerfCounters) {
    struct Restore(Option<StatusPerfCounters>);
    impl Drop for Restore {
        fn drop(&mut self) {
            STATUS_PERF_COUNTERS.set(self.0);
        }
    }
    let previous = STATUS_PERF_COUNTERS.replace(Some(StatusPerfCounters::default()));
    let _restore = Restore(previous);
    let result = operation();
    let counts = STATUS_PERF_COUNTERS.get().unwrap_or_default();
    (result, counts)
}

#[inline]
fn bump_status_perf(update: impl FnOnce(&mut StatusPerfCounters)) {
    if let Some(mut counts) = STATUS_PERF_COUNTERS.get() {
        update(&mut counts);
        STATUS_PERF_COUNTERS.set(Some(counts));
    }
}

pub(crate) fn record_index_path_range(width: usize) {
    bump_status_perf(|c| c.max_index_path_range = c.max_index_path_range.max(width));
}

#[cfg(not(target_os = "macos"))]
pub(crate) fn record_clean_diff() {
    bump_status_perf(|c| c.clean_diff_exits += 1);
}

pub(crate) fn record_attribute_lookup() {
    bump_status_perf(|c| c.attribute_lookups += 1);
}

pub(crate) fn record_tree_read() {
    bump_status_perf(|c| c.tree_reads += 1);
}

pub(crate) fn record_parallel_stat_batch() {
    bump_status_perf(|c| c.parallel_stat_batches += 1);
}

pub(crate) fn record_parallel_content_batch(workers_spawned: usize, aligned_splits: usize) {
    bump_status_perf(|c| {
        c.parallel_content_batches = c.parallel_content_batches.saturating_add(1);
        c.parallel_content_workers = c.parallel_content_workers.saturating_add(workers_spawned);
        c.dir_aligned_partitions = c.dir_aligned_partitions.saturating_add(aligned_splits);
    });
}

#[derive(Debug, Clone, Copy, Default)]
pub enum UntrackedMode {
    None,
    #[default]
    Normal,
    All,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum IgnoredMode {
    #[default]
    No,
    Traditional,
    Matching,
}

impl From<bool> for IgnoredMode {
    fn from(include: bool) -> Self {
        if include { Self::Traditional } else { Self::No }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StatusEntry {
    pub path: Vec<u8>,
    pub index: u8,
    pub worktree: u8,
}

#[derive(Clone, Copy, Debug, Default)]
pub struct StatusOptions {
    /// Effective core.ignoreCase from the caller's config stack.
    pub ignore_case: Option<bool>,
    pub untracked: UntrackedMode,
    pub ignored: IgnoredMode,
    pub branch: bool,
    /// Skip ahead/behind graph walks while still reporting whether the branch
    /// matches its upstream (`--no-ahead-behind`).
    pub no_ahead_behind: bool,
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
    /// Compare the index and worktree using Git stat data and monitor replies.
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
        let key = if self.config_cow("status.renames").is_some() {
            "status.renames"
        } else {
            "diff.renames"
        };
        if self
            .config_cow(key)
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
        self.status_report_filtered(options, 0, paths, false, None)
    }

    pub(crate) fn status_report_at(
        &self,
        options: StatusOptions,
        depth: usize,
    ) -> Result<StatusReport, Error> {
        self.status_report_filtered(options, depth, &[], false, None)
    }

    /// A checkout preflight may use the same anchored stat and APFS
    /// checks as status, but must not publish optional cache updates or
    /// rely on a filesystem monitor to skip paths.
    pub(crate) fn checkout_status(&self) -> Result<StatusReport, Error> {
        self.status_report_filtered(
            StatusOptions {
                untracked: UntrackedMode::None,
                ..Default::default()
            },
            0,
            &[],
            true,
            None,
        )
    }

    /// An absent sparse directory cannot contribute worktree changes.
    /// For status also prove the staged tree equals HEAD, hashing the
    /// stored directory IDs as tree entries without visiting their leaves.
    /// A materialized directory or staged difference needs the full reader.
    pub(crate) fn visible_sparse_index(
        &self,
        git: &Anchor,
        wt: &Anchor,
        head: Option<ObjectId>,
    ) -> Result<Option<IndexView>, Error> {
        if head.is_none()
            && !crate::diff::failpoint_active()
            && let Some(view) = IndexView::read_sparse_visible_at(git, self.object_hash(), wt)?
        {
            return Ok(Some(view));
        }
        let mut state = self.read_index_raw_anchored(git)?;
        let mut collapsed = false;
        let mut dirs = DirCache::new(wt);
        for row in &state.entries {
            if row.mode != 0o040000 {
                continue;
            }
            let Some(path) = row.path.strip_suffix(b"/") else {
                return Ok(None);
            };
            if !row.skip_worktree || row.stage != 0 || !matches!(dirs.lstat(path), Ok(None)) {
                return Ok(None);
            }
            collapsed = true;
        }
        if !collapsed {
            return Ok(None);
        }
        if let Some(root) = head {
            let entries = state
                .entries
                .iter()
                .map(|row| crate::store::index::EntryRef {
                    path: &row.path,
                    id: row.id,
                    mode: row.mode,
                    stage: row.stage,
                    assume_valid: row.assume_valid,
                    skip_worktree: row.skip_worktree,
                    intent_to_add: row.intent_to_add,
                    stat: row.stat,
                });
            let cache = cache_tree::CacheTree::from_rows(entries, state.hash)?;
            if cache.nodes.first().and_then(|node| node.valid) != Some((state.entries.len(), root))
            {
                return Ok(None);
            }
        }
        state.entries.retain(|row| row.mode != 0o040000);
        Ok(Some(IndexView::from_state(state)?))
    }

    pub fn commit_preview(
        &self,
        options: StatusOptions,
        selection: crate::write::CommitSelection<'_>,
    ) -> Result<StatusReport, Error> {
        let index = (selection.all || !selection.paths.is_empty())
            .then(|| self.preview_index(selection))
            .transpose()?;
        self.status_report_filtered(options, 0, &[], false, index)
    }

    fn status_report_filtered(
        &self,
        options: StatusOptions,
        depth: usize,
        paths: &[Vec<u8>],
        checkout: bool,
        preview: Option<crate::store::index::IndexView>,
    ) -> Result<StatusReport, Error> {
        #[cfg(not(target_os = "macos"))]
        if !checkout
            && paths.is_empty()
            && preview.is_none()
            && matches!(options.untracked, UntrackedMode::None)
            && !crate::diff::failpoint_active()
            && self.config_bool("index.sparse")? != Some(true)
            && matches!(self.config_bool("core.fsmonitor"), Ok(None | Some(false)))
        {
            let git = self.git_dir_anchor()?;
            let hash = self.object_hash();
            if let Some(report) = cache_tree::with_verified_v2_index_mtime(
                &git,
                hash,
                |v2, modified| -> Result<Option<StatusReport>, Error> {
                    if v2.has_fsmonitor() || v2.len() < 512 {
                        return Ok(None);
                    }
                    self.inspection_execution_policy()?;
                    let wt = self.worktree_anchor()?;
                    let common = self.common_anchor()?;
                    let policy = StatPolicy::read(self, modified)?;
                    let Some((dirty_list, saw_gitlink, parallel_batch)) =
                        v2.parallel_stat_dirty(&wt, &policy)
                    else {
                        return Ok(None);
                    };
                    if parallel_batch {
                        record_parallel_stat_batch();
                    }
                    if saw_gitlink || dirty_list.len() > 256 {
                        return Ok(None);
                    }
                    let (head_name, head_oid) = self.inner.head_reference()?;
                    let id = head_oid.map(ObjectId::from);
                    let Some(head_id) = id else {
                        return Ok(None);
                    };
                    let mut objects = crate::inspection::InspectionObjects::new(self, &common)?;
                    if objects.has_replacements() {
                        return Ok(None);
                    }
                    let root = objects.tree_id(head_id, hash)?;
                    let (head_entries, staged) = if v2.root_cache_tree_matches(root) {
                        (Vec::new(), Vec::new())
                    } else {
                        let cache = v2.cache_tree();
                        let head = cache_tree::head_view_v2(
                            &mut objects,
                            root,
                            hash,
                            v2,
                            cache.as_ref(),
                            crate::bomb_guard::BombGuardPolicy::for_repo(self)?,
                        )?;
                        let staged = cache_tree::staged_against_v2(
                            &head.entries,
                            v2,
                            head.outside_shared(v2.len()),
                        );
                        (head.entries, staged)
                    };
                    if !staged.is_empty() && options.rename_threshold.is_some() {
                        return Ok(None);
                    }
                    let mut tracked = Vec::new();
                    if dirty_list.is_empty() && staged.is_empty() {
                        crate::diff::verify_clean_status_metadata(self, &wt, &common)?;
                    } else {
                        // Reuse the verified v2 index and parallel stat pass for
                        // small dirty/staged sets instead of re-reading/re-hashing
                        // the index and re-statting clean entries.
                        let absent = StatusVersion {
                            mode: 0,
                            id: ObjectId::null(hash),
                        };
                        let head_by_path: BTreeMap<&[u8], StatusVersion> = head_entries
                            .iter()
                            .filter(|e| e.stage == 0)
                            .map(|e| (e.path.as_slice(), StatusVersion::from(e)))
                            .collect();
                        let mut unstaged_by_path: BTreeMap<Vec<u8>, (u8, u32)> = BTreeMap::new();
                        if dirty_list.is_empty() {
                            crate::diff::verify_clean_status_metadata(self, &wt, &common)?;
                        } else {
                            let ignorecase = self.config_bool("core.ignorecase")?.unwrap_or(false);
                            let mut indexed_attrs = Vec::new();
                            let mut checked_dirs = std::collections::HashSet::<&[u8]>::new();
                            let mut attr_buf = Vec::new();
                            let mut push_attr = |attr_path: &[u8]| {
                                let mut pos = v2.lower_bound(attr_path);
                                while pos < v2.len() && v2.path(pos) == attr_path {
                                    if let Some(entry) = v2.entry(pos) {
                                        indexed_attrs.push(entry);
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
                            indexed_attrs.sort_unstable_by(|a, b| {
                                (&a.path, a.stage).cmp(&(&b.path, b.stage))
                            });
                            let mut worktree = WorktreeRead::new_lazy_with_case(
                                self,
                                &wt,
                                &common,
                                ignorecase,
                                indexed_attrs,
                            )?;
                            for pos in dirty_list {
                                let Some(entry) = v2.entry_ref(pos) else {
                                    return Ok(None);
                                };
                                if entry.stage != 0 {
                                    return Ok(None);
                                }
                                if let Some((code, version)) = worktree.change_row(entry, None)? {
                                    if options.rename_threshold.is_some() && code == b'A' {
                                        return Ok(None);
                                    }
                                    unstaged_by_path.insert(
                                        entry.path.to_vec(),
                                        (code, version.as_ref().map_or(0, |v| v.mode)),
                                    );
                                }
                            }
                        }
                        let mut pairs: BTreeMap<Vec<u8>, (u8, u8)> = BTreeMap::new();
                        for (path, x) in staged {
                            pairs.insert(path, (x, b' '));
                        }
                        for (path, &(y, _)) in &unstaged_by_path {
                            let slot = pairs.entry(path.clone()).or_insert((b' ', b' '));
                            slot.1 = y;
                        }
                        for (path, (x, y)) in pairs {
                            let index_entry = v2.stage_zero(&path);
                            let index_ver = index_entry
                                .as_ref()
                                .filter(|e| !e.intent_to_add)
                                .map_or(absent, StatusVersion::from);
                            let index_mode = index_entry.as_ref().map_or(0, |e| e.mode);
                            let head_ver = if x == b' ' {
                                index_entry.as_ref().map_or(absent, StatusVersion::from)
                            } else {
                                head_by_path.get(path.as_slice()).copied().unwrap_or(absent)
                            };
                            let worktree_mode =
                                unstaged_by_path.get(&path).map_or(index_mode, |&(_, m)| m);
                            tracked.push(TrackedStatus {
                                head: head_ver,
                                index: index_ver,
                                worktree_mode,
                                submodule: None,
                                entry: StatusEntry {
                                    path,
                                    index: x,
                                    worktree: y,
                                },
                                stages: None,
                                rename: None,
                            });
                        }
                    }
                    let branch = options
                        .branch
                        .then(|| self.status_branch(head_name, id, !options.no_ahead_behind))
                        .transpose()?;
                    Ok(Some(StatusReport {
                        branch,
                        tracked,
                        untracked: Vec::new(),
                        ignored: Vec::new(),
                    }))
                },
            )? {
                return Ok(report);
            }
        }
        let mut pending = crate::store::index::PendingChecksum::default();
        let report =
            self.status_report_unverified(options, depth, paths, checkout, preview, &mut pending);
        // A damaged index outranks whatever it led to.
        pending.finish()?;
        report
    }

    fn status_report_unverified(
        &self,
        options: StatusOptions,
        depth: usize,
        paths: &[Vec<u8>],
        checkout: bool,
        preview: Option<crate::store::index::IndexView>,
        pending: &mut crate::store::index::PendingChecksum,
    ) -> Result<StatusReport, Error> {
        let specs = crate::pathspec::Pathspecs::with_attributes(&self.inner, paths)?;
        let filter = (!specs.is_empty()).then_some(&specs);
        use crate::submodule::{
            GITLINK, IgnoreSubmodules,
            worktree::{GitlinkObservation, GitlinkProbe},
        };
        self.inspection_execution_policy()?;
        let wt = self.worktree_anchor()?;
        let git = self.git_dir_anchor()?;
        let common = self.common_anchor()?;
        let hash = self.object_hash();
        // Resolve HEAD's tree on this thread while a large index is hashed
        // and decoded on another; neither depends on the other.
        // Index-only work runs beside the checksum; the untracked cache is
        // prepared only when it can answer this query.
        let ignorecase = match options.ignore_case {
            Some(value) => value,
            None => self.config_bool("core.ignorecase")?.unwrap_or(false),
        };
        let untracked_cache = filter.is_none()
            && matches!(options.untracked, UntrackedMode::Normal)
            && options.ignored == IgnoredMode::No;
        let slot = std::sync::OnceLock::new();
        // Resolve HEAD once up front when reporting branch tracking so
        // `ahead_behind` can overlap with index verification and worktree
        // statting instead of running serially after them.
        let pre_head = if options.branch && preview.is_none() {
            Some(self.inner.head_reference()?)
        } else {
            None
        };
        let needs_parallel_branch = pre_head
            .as_ref()
            .filter(|_| !checkout && !options.no_ahead_behind && !crate::diff::failpoint_active())
            .and_then(|(name, id)| {
                let id = (*id).map(ObjectId::from)?;
                let short = name.as_deref()?.strip_prefix(b"refs/heads/")?;
                let (display, upstream_ref) = upstream(self.inner.config(), short)?;
                let target = self.inner.exact_ref_id(&upstream_ref).ok()??;
                let target = ObjectId::from(target);
                (id != target).then(|| (short.to_vec(), id, display, target))
            });
        let io_scope = crate::fsx::current_io_scope();
        std::thread::scope(|scope| {
            let branch_job = needs_parallel_branch.map(|(short, id, display, target)| {
                let io_scope = io_scope.clone();
                std::thread::Builder::new().spawn_scoped(scope, move || {
                    let _guard = crate::fsx::enter_io_scope(io_scope);
                    let counts = self.ahead_behind(id, target)?;
                    Ok::<BranchStatus, Error>(BranchStatus {
                        id: Some(id),
                        name: Some(short),
                        upstream: Some(display),
                        ahead_behind: Some(counts),
                    })
                })
            });
            let mut pre_head = pre_head;
            let mut resolve_head = || -> Result<_, Error> {
                let (head_name, head_id) = match pre_head.take() {
                    Some(pair) => pair,
                    None => self.inner.head_reference()?,
                };
                let id = head_id.map(ObjectId::from);
                let mut objects = crate::inspection::InspectionObjects::new(self, &common)?;
                let root = id.map(|id| objects.tree_id(id, hash)).transpose()?;
                Ok((head_name, id, objects, root))
            };
            let sparse = if preview.is_none()
                && !checkout
                && self.config_bool("index.sparse")? == Some(true)
            {
                let (name, id, objects, root) = resolve_head()?;
                if let Some(root) = root
                    && !objects.has_replacements()
                {
                    self.visible_sparse_index(&git, &wt, Some(root))?
                        .map(|view| (view, name, id, objects))
                } else {
                    None
                }
            } else {
                None
            };
            let collect_attrs_eager = !matches!(options.untracked, UntrackedMode::None);
            let scan_index_meta = |index: &IndexView| -> (Vec<usize>, Vec<usize>) {
                let mut gitlinks = Vec::new();
                let mut attrs = Vec::new();
                if collect_attrs_eager {
                    for position in 0..index.len() {
                        if index.mode(position) == GITLINK && index.stage(position) == 0 {
                            gitlinks.push(position);
                        }
                        let path = index.path(position);
                        if path.len() >= 14
                            && path.last() == Some(&b's')
                            && path
                                .strip_suffix(b".gitattributes")
                                .is_some_and(|dir| dir.is_empty() || dir.ends_with(b"/"))
                        {
                            attrs.push(position);
                        }
                    }
                } else if index.fully_staged() {
                    for position in 0..index.len() {
                        if index.mode(position) == GITLINK {
                            gitlinks.push(position);
                        }
                    }
                } else {
                    for position in 0..index.len() {
                        if index.mode(position) == GITLINK && index.stage(position) == 0 {
                            gitlinks.push(position);
                        }
                    }
                }
                (gitlinks, attrs)
            };
            let (
                index,
                head_name,
                id,
                head,
                prepared,
                mut index_gitlink_pos,
                deferred_gitlinks,
                index_attr_pos,
                mut objects,
            ) = if let Some(view) = preview {
                let (name, id, mut objects, root) = resolve_head()?;
                let index = slot.get_or_init(|| view);
                let head = match root {
                    Some(root) => cache_tree::head_view(
                        &mut objects,
                        root,
                        hash,
                        index,
                        None,
                        crate::bomb_guard::BombGuardPolicy::for_repo(self)?,
                    )?,
                    None => cache_tree::HeadView::empty(),
                };
                let (gitlinks, attrs) = scan_index_meta(index);
                (index, name, id, head, None, gitlinks, false, attrs, objects)
            } else if let Some((view, name, id, objects)) = sparse {
                let head = cache_tree::HeadView::shared_index(view.len());
                let index = slot.get_or_init(|| view);
                let (gitlinks, attrs) = scan_index_meta(index);
                (index, name, id, head, None, gitlinks, false, attrs, objects)
            } else if matches!(options.untracked, UntrackedMode::None) && !checkout {
                // Defer full index checksum verification so `-uno` starts
                // parallel anchored statting immediately while the checksum
                // finishes in the background (matching `diff --stat`).
                let (view, head_tree) =
                    self.read_index_view_deferred(&git, pending, resolve_head)?;
                let index = slot.get_or_init(|| view);
                let (head_name, id, mut objects, root) = head_tree?;
                let head = match root {
                    Some(root) => {
                        let cache_tree = cache_tree::CacheTree::for_index(index, hash)?;
                        cache_tree::head_view(
                            &mut objects,
                            root,
                            hash,
                            index,
                            Some(&cache_tree),
                            crate::bomb_guard::BombGuardPolicy::for_repo(self)?,
                        )?
                    }
                    None => cache_tree::HeadView::empty(),
                };
                (
                    index,
                    head_name,
                    id,
                    head,
                    None,
                    Vec::new(),
                    true,
                    Vec::new(),
                    objects,
                )
            } else {
                let (index, head_tree, analysis) =
                    self.read_index_view_into(&git, &slot, resolve_head, |index| {
                        let cache_tree = cache_tree::CacheTree::for_index(index, hash);
                        let prepared = untracked_cache.then(|| {
                            crate::status::untracked_cache::prepare(index, hash, ignorecase)
                        });
                        let (gitlinks, attrs) = scan_index_meta(index);
                        (cache_tree, prepared, gitlinks, attrs)
                    })?;
                let (head_name, id, mut objects, root) = head_tree?;
                let (cache_tree, prepared, gitlinks, attrs) = analysis;
                let head = match root {
                    Some(root) => cache_tree::head_view(
                        &mut objects,
                        root,
                        hash,
                        index,
                        Some(&cache_tree?),
                        crate::bomb_guard::BombGuardPolicy::for_repo(self)?,
                    )?,
                    None => cache_tree::HeadView::empty(),
                };
                (
                    index, head_name, id, head, prepared, gitlinks, false, attrs, objects,
                )
            };
            let monitor = if checkout {
                None
            } else {
                crate::fsmonitor::precise(self, &git, index.fsmonitor())
            };
            let build_worktree = |dirty_hint: Option<&[usize]>| -> Result<WorktreeRead<'_>, Error> {
                let indexed_attrs: Vec<IndexEntry> = if collect_attrs_eager {
                    index_attr_pos
                        .iter()
                        .filter_map(|&pos| index.get(pos))
                        .map(|entry| entry.to_index_entry())
                        .collect()
                } else if let Some(dirty_positions) = dirty_hint
                    && dirty_positions.len() < index.len() / 4
                {
                    let mut checked_dirs = std::collections::HashSet::<&[u8]>::new();
                    let mut attr_buf = Vec::new();
                    let mut out = Vec::new();
                    let mut push_attr = |attr_path: &[u8]| {
                        let mut pos = index.lower_bound(attr_path);
                        while let Some(entry) = index.get(pos) {
                            if entry.path != attr_path {
                                break;
                            }
                            out.push(entry.to_index_entry());
                            pos += 1;
                        }
                    };
                    push_attr(b".gitattributes");
                    for &pos in dirty_positions {
                        let path = index.path(pos);
                        for (idx, &byte) in path.iter().enumerate() {
                            if byte == b'/' && checked_dirs.insert(&path[..idx]) {
                                attr_buf.clear();
                                attr_buf.extend_from_slice(&path[..idx]);
                                attr_buf.extend_from_slice(b"/.gitattributes");
                                push_attr(&attr_buf);
                            }
                        }
                    }
                    out.sort_unstable_by(|a, b| (&a.path, a.stage).cmp(&(&b.path, b.stage)));
                    out
                } else {
                    (0..index.len())
                        .filter(|&pos| {
                            let path = index.path(pos);
                            path.len() >= 14
                                && path.last() == Some(&b's')
                                && path
                                    .strip_suffix(b".gitattributes")
                                    .is_some_and(|dir| dir.is_empty() || dir.ends_with(b"/"))
                        })
                        .filter_map(|pos| index.get(pos))
                        .map(|entry| entry.to_index_entry())
                        .collect()
                };
                let mut wt_reader = WorktreeRead::new_lazy_with_case(
                    self,
                    &wt,
                    &common,
                    ignorecase,
                    indexed_attrs,
                )?;
                #[cfg(target_os = "macos")]
                wt_reader.enable_apfs_cache(&git, index.modified());
                // Reported paths always recheck metadata while reading content.
                wt_reader.set_monitor(monitor.clone().unwrap_or_default());
                Ok(wt_reader)
            };
            let trust = Trust::new(self, index, monitor.as_ref(), ignorecase)?;
            let mut checks = ContentChecks::new(index, &trust, filter.is_none());
            // Classify untracked paths before opening any tracked file, so the
            // listing reflects the worktree as it stood when status began.
            let mut worktree: Option<WorktreeRead<'_>> = None;
            let (untracked, ignored) = if matches!(options.untracked, UntrackedMode::None) {
                // Nothing below the root is listed when untracked files are hidden.
                // Still run the parallel anchored stat batch eagerly on non-macOS
                // when the index is large enough so `-uno` saturates all cores.
                #[cfg(not(target_os = "macos"))]
                if checks.parallel_stat() && !checkout && checks.prefetch_stats_detached(&wt, 0) {
                    record_parallel_stat_batch();
                }
                (BTreeSet::new(), BTreeSet::new())
            } else {
                let worktree = worktree.insert(build_worktree(None)?);
                // The untracked cache records unfiltered collapsed directories,
                // so a pathspec always walks.
                let cached = if untracked_cache {
                    trust.untracked_from_cache(
                        self,
                        &wt,
                        &common,
                        index,
                        prepared
                            .as_ref()
                            .map(|prepared| (ignorecase, prepared.as_ref())),
                        worktree,
                    )?
                } else {
                    None
                };
                match cached {
                    Some(untracked) => (untracked, BTreeSet::new()),
                    None => {
                        // On Linux, tracked stat checks only read immutable index/trust
                        // state and never open file contents; overlap them with the
                        // untracked directory walk so both phases finish together.
                        #[cfg(target_os = "linux")]
                        let (walk, single_pass) = if checks.parallel_stat()
                            && !checkout
                            && options.ignored == IgnoredMode::No
                            && filter.is_none()
                            && index.len() >= 1024
                            && !crate::diff::failpoint_active()
                        {
                            let (walk, sp) = walk_status_single_pass(
                                &wt,
                                index,
                                &trust,
                                &mut checks,
                                worktree,
                                ignorecase,
                            )?;
                            (walk, Some(sp))
                        } else if checks.parallel_stat() && !checkout {
                            let io = crate::fsx::current_io_scope();
                            let wt_ref = &wt;
                            let checks_ref = &mut checks;
                            let walk = std::thread::scope(|scope| {
                                let stat_job = std::thread::Builder::new()
                                    .spawn_scoped(scope, move || {
                                        let _guard = crate::fsx::enter_io_scope(io);
                                        checks_ref.prefetch_stats_detached(wt_ref, 0)
                                    })
                                    .ok();
                                let walk = walk_status(&wt, index.len(), worktree, options.ignored);
                                if let Some(handle) = stat_job
                                    && matches!(handle.join(), Ok(true))
                                {
                                    record_parallel_stat_batch();
                                }
                                walk
                            })?;
                            (walk, None)
                        } else {
                            (
                                walk_status(&wt, index.len(), worktree, options.ignored)?,
                                None,
                            )
                        };
                        #[cfg(all(not(target_os = "macos"), not(target_os = "linux")))]
                        let walk = if checks.parallel_stat() && !checkout {
                            let io = crate::fsx::current_io_scope();
                            let wt_ref = &wt;
                            let checks_ref = &mut checks;
                            std::thread::scope(|scope| {
                                let stat_job = std::thread::Builder::new()
                                    .spawn_scoped(scope, move || {
                                        let _guard = crate::fsx::enter_io_scope(io);
                                        checks_ref.prefetch_stats_detached(wt_ref, 0)
                                    })
                                    .ok();
                                let walk = walk_status(&wt, index.len(), worktree, options.ignored);
                                if let Some(handle) = stat_job
                                    && matches!(handle.join(), Ok(true))
                                {
                                    record_parallel_stat_batch();
                                }
                                walk
                            })?
                        } else {
                            walk_status(&wt, index.len(), worktree, options.ignored)?
                        };
                        #[cfg(target_os = "macos")]
                        let walk = walk_status(&wt, index.len(), worktree, options.ignored)?;
                        // A normal walk already tested every directory before dispatch.
                        let ignored = |path: &[u8], directory| {
                            if directory && options.ignored == IgnoredMode::No {
                                Ok(false)
                            } else {
                                worktree.ignored_child(path, directory)
                            }
                        };
                        #[cfg(target_os = "linux")]
                        let classified = if let Some(sp) = single_pass {
                            untracked_paths_single_pass(
                                &sp,
                                options.untracked,
                                options.ignored,
                                &walk,
                                worktree.ignorecase,
                                filter,
                            )?
                        } else if worktree.ignorecase {
                            untracked_paths_of(
                                (0..index.len()).map(|position| index.path(position)),
                                options.untracked,
                                options.ignored,
                                &walk,
                                true,
                                ignored,
                                filter,
                            )?
                        } else {
                            untracked_paths_index(
                                index,
                                options.untracked,
                                options.ignored,
                                &walk,
                                ignored,
                                filter,
                            )?
                        };
                        #[cfg(not(target_os = "linux"))]
                        let classified = if worktree.ignorecase {
                            untracked_paths_of(
                                (0..index.len()).map(|position| index.path(position)),
                                options.untracked,
                                options.ignored,
                                &walk,
                                true,
                                ignored,
                                filter,
                            )?
                        } else {
                            untracked_paths_index(
                                index,
                                options.untracked,
                                options.ignored,
                                &walk,
                                ignored,
                                filter,
                            )?
                        };
                        classified
                    }
                }
            };
            if deferred_gitlinks {
                #[cfg(not(target_os = "macos"))]
                let need_scan = !checks.covers_all_entries() || checks.saw_gitlink();
                #[cfg(target_os = "macos")]
                let need_scan = true;
                if need_scan {
                    index_gitlink_pos = scan_index_meta(index).0;
                }
            }
            let mut probe = None;
            let mut ignore_modes = BTreeMap::new();
            // Gitlinks inside directories the cache-tree shares with HEAD are
            // also index rows, so HEAD's remaining rows and the index cover all.
            let gitlinks = head
                .entries
                .iter()
                .filter(|entry| entry.mode == GITLINK && entry.stage == 0)
                .map(|entry| entry.path.as_slice())
                .chain(index_gitlink_pos.iter().map(|&pos| index.path(pos)));
            for path in gitlinks {
                if !ignore_modes.contains_key(path) {
                    let probe = match &mut probe {
                        Some(probe) => probe,
                        None if checkout => probe.insert(GitlinkProbe::for_checkout(self, depth)?),
                        None => probe.insert(GitlinkProbe::new(self, depth)?),
                    };
                    let mode = probe.ignore_for(
                        path,
                        options.ignore_submodules,
                        IgnoreSubmodules::None,
                    )?;
                    ignore_modes.insert(path.to_vec(), mode);
                }
            }
            // Configured ignore modes control worktree dirt. Only an explicit
            // --ignore-submodules=all suppresses staged changes in status.
            let hidden = |path: &[u8]| {
                (checkout || options.ignore_submodules == Some(IgnoreSubmodules::All))
                    && ignore_modes.get(path) == Some(&IgnoreSubmodules::All)
            };
            let mut staged = staged_against(&head, index)
                .into_iter()
                .filter(|(path, _)| !hidden(path))
                .map(diff_entry)
                .collect::<Vec<_>>();
            let mut dirs = DirCache::new(&wt);
            let mut conflicts = BTreeMap::new();
            let mut working_modes = BTreeMap::new();
            let mut added_versions = BTreeMap::new();
            let mut unstaged = Vec::new();
            let mut submodules = BTreeMap::new();
            let absent = StatusVersion {
                mode: 0,
                id: ObjectId::null(hash),
            };
            let parallel_stat = checks.parallel_stat();
            #[cfg(not(target_os = "macos"))]
            let skip_tracked_loop =
                parallel_stat && monitor.is_none() && checks.all_entries_proven();
            #[cfg(target_os = "macos")]
            let skip_tracked_loop = false;
            if skip_tracked_loop {
                if worktree.is_none() {
                    crate::diff::verify_clean_status_metadata(self, &wt, &common)?;
                }
            } else {
                #[cfg(not(target_os = "macos"))]
                let dirty_positions =
                    (parallel_stat && monitor.is_none() && checks.covers_all_entries())
                        .then(|| checks.dirty_positions());
                #[cfg(target_os = "macos")]
                let dirty_positions: Option<Vec<usize>> = None;
                let worktree = match &mut worktree {
                    Some(wt_reader) => wt_reader,
                    None => worktree.insert(build_worktree(dirty_positions.as_deref())?),
                };
                let only_dirty = dirty_positions.is_some();
                let iter_len = dirty_positions.as_ref().map_or(index.len(), Vec::len);
                for idx in 0..iter_len {
                    let position = dirty_positions.as_ref().map_or(idx, |d| d[idx]);
                    // Most rows of a monitored worktree need no more than this.
                    if !only_dirty
                        && cfg!(not(target_os = "macos"))
                        && index.mode(position) != GITLINK
                        && index.plain(position)
                        && trust.monitor_clean(position, index.path(position))
                    {
                        continue;
                    }
                    // Reuse the same ordered, guarded stat window as worktree diff.
                    // A proven plain row needs neither a second decode nor a
                    // content plan. Monitor changes and racy rows still fall through.
                    if !only_dirty && parallel_stat && checks.proven(worktree, position) {
                        continue;
                    }
                    let Some(row) = index.get(position) else {
                        continue;
                    };
                    if row.stage != 0 {
                        let slots = conflicts.entry(row.path).or_insert([None, None, None]);
                        if let Some(slot) = slots.get_mut(usize::from(row.stage - 1)) {
                            *slot = Some(row.to_index_entry());
                        }
                        continue;
                    }
                    if row.mode == GITLINK && !row.intent_to_add {
                        let ignore = ignore_modes.get(row.path).copied().unwrap_or_default();
                        if ignore == IgnoreSubmodules::All {
                            continue;
                        }
                        let probe = match &mut probe {
                            Some(probe) => probe,
                            None => probe.insert(GitlinkProbe::new(self, depth)?),
                        };
                        // Without untracked files (`-uno`), untracked content inside a
                        // submodule is not reported either, as in Git (PWR-504).
                        let scan = if matches!(options.untracked, UntrackedMode::None) {
                            ignore.max(IgnoreSubmodules::Untracked)
                        } else {
                            ignore
                        };
                        match probe.observe(row.path, scan)? {
                            GitlinkObservation::Missing => {
                                working_modes.insert(row.path, 0);
                                unstaged.push(diff_entry((row.path.to_vec(), b'D')));
                                continue;
                            }
                            GitlinkObservation::Unpopulated => continue,
                            GitlinkObservation::Populated(observed) => {
                                let flags = SubmoduleFlags {
                                    commit_changed: observed.head != row.id,
                                    modified: observed.modified,
                                    untracked: observed.untracked,
                                };
                                if flags != SubmoduleFlags::default() {
                                    working_modes.insert(row.path, GITLINK);
                                    submodules.insert(row.path, flags);
                                    unstaged.push(diff_entry((row.path.to_vec(), b'M')));
                                }
                                continue;
                            }
                            GitlinkObservation::Replaced => {}
                        }
                    }
                    // Gitlinks are never trusted from stat data.
                    if row.mode != GITLINK
                        && (!parallel_stat
                            || !index.plain(position)
                            || !matches!(row.mode, 0o100644 | 0o100755))
                        && trust.unchanged(position, &row, &mut dirs)
                        && worktree.stat_match_safe(row)
                    {
                        continue;
                    }
                    if let Some((code, version)) = checks.change(worktree, position, row)? {
                        working_modes
                            .insert(row.path, version.as_ref().map_or(0, |version| version.mode));
                        if options.rename_threshold.is_some()
                            && code == b'A'
                            && let Some(version) = version
                        {
                            added_versions.insert(row.path, version);
                        }
                        unstaged.push(diff_entry((row.path.to_vec(), code)));
                    }
                }
            }
            drop(dirs);
            let mut pairs = BTreeMap::new();
            if let Some(threshold) = options.rename_threshold {
                let old_rows: Vec<IndexEntry> = staged
                    .iter()
                    .filter_map(|change| head.get(&change.path, index))
                    .collect();
                let old: BTreeMap<&[u8], &IndexEntry> = old_rows
                    .iter()
                    .map(|entry| (entry.path.as_slice(), entry))
                    .collect();
                let index_rows: Vec<IndexEntry> = staged
                    .iter()
                    .chain(&unstaged)
                    .filter_map(|change| index.stage_zero(&change.path))
                    .map(|entry| entry.to_index_entry())
                    .collect();
                let index: BTreeMap<&[u8], &IndexEntry> = index_rows
                    .iter()
                    .map(|entry| (entry.path.as_slice(), entry))
                    .collect();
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
            let mut tracked = BTreeMap::new();
            for (path, (x, y, rename)) in pairs {
                let source = rename
                    .as_ref()
                    .map_or(path.as_slice(), |rename| &rename.from);
                let index_path = if y == b'R' { source } else { path.as_slice() };
                let index_entry = index.stage_zero(index_path);
                let index_mode = index_entry.map_or(0, |entry| entry.mode);
                tracked.insert(
                    path.clone(),
                    TrackedStatus {
                        head: head
                            .get(source, index)
                            .map_or(absent, |entry| (&entry).into()),
                        index: index_entry.filter(|entry| !entry.intent_to_add).map_or(
                            absent,
                            |entry| StatusVersion {
                                mode: entry.mode,
                                id: entry.id,
                            },
                        ),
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
                    let wt_reader = match &mut worktree {
                        Some(wt_reader) => wt_reader,
                        None => worktree.insert(build_worktree(None)?),
                    };
                    mode = wt_reader.version(entry)?.map_or(0, |version| version.mode);
                }
                let stages = stages.map(|entry| entry.as_ref().map_or(absent, StatusVersion::from));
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
                        stages: Some(stages),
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
            #[cfg(target_os = "macos")]
            if !checkout && let Some(wt_reader) = &mut worktree {
                wt_reader.finish_apfs_cache();
            }
            // A directory may replace an indexed leaf. Git still walks it (and
            // can cache its name in UNTR), but suppresses the collapsed row
            // when the exact name without '/' is in the index. Keep individual
            // children selected by -uall, ignore rules or a pathspec.
            let report_other = |path: &Vec<u8>| {
                let Some(name) = path.strip_suffix(b"/") else {
                    return true;
                };
                let pos = index.lower_bound(name);
                pos == index.len() || index.path(pos) != name
            };
            let branch = match branch_job {
                Some(Ok(handle)) => Some(handle.join().map_err(|_| {
                    Error::UnsupportedCapability("status branch worker panicked")
                })??),
                Some(Err(_)) | None => options
                    .branch
                    .then(|| self.status_branch(head_name, id, !options.no_ahead_behind))
                    .transpose()?,
            };
            Ok(StatusReport {
                branch,
                tracked: tracked.into_values().collect(),
                untracked: untracked.into_iter().filter(report_other).collect(),
                ignored: ignored.into_iter().filter(report_other).collect(),
            })
        })
    }

    fn status_branch(
        &self,
        name: Option<Vec<u8>>,
        id: Option<ObjectId>,
        compute_ahead_behind: bool,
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
                let target = ObjectId::from(target);
                branch.ahead_behind = Some(if !compute_ahead_behind {
                    if id == target { (0, 0) } else { (1, 1) }
                } else {
                    self.ahead_behind(id, target)?
                });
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

fn staged_against(head: &cache_tree::HeadView, index: &IndexView) -> Vec<(Vec<u8>, u8)> {
    staged_against_rows(&head.entries, index, head.outside_shared(index.len()))
}

pub(crate) fn staged_against_rows(
    head: &[IndexEntry],
    index: &IndexView,
    rows: impl Iterator<Item = usize>,
) -> Vec<(Vec<u8>, u8)> {
    let mut rows = rows.peekable();
    let mut old = head.iter().peekable();
    let mut changes = Vec::new();
    loop {
        let path = match (rows.peek(), old.peek()) {
            (Some(&row), Some(head)) => index.path(row).min(head.path.as_slice()),
            (Some(&row), None) => index.path(row),
            (None, Some(head)) => head.path.as_slice(),
            (None, None) => break,
        };
        let mut staged = None;
        let mut conflicted = false;
        while let Some(&row) = rows.peek()
            && index.path(row) == path
        {
            if index.stage(row) != 0 {
                conflicted = true;
            } else if !index.intent_to_add(row) {
                staged = index.get(row);
            }
            rows.next();
        }
        let before = old.next_if(|head| head.path == path);
        if conflicted {
            continue;
        }
        let code = match (before, staged) {
            (None, Some(_)) => b'A',
            (Some(_), None) => b'D',
            (Some(old), Some(new)) if old.mode & 0o170000 != new.mode & 0o170000 => b'T',
            (Some(old), Some(new)) if old.id != new.id || old.mode != new.mode => b'M',
            _ => continue,
        };
        changes.push((path.to_vec(), code));
    }
    changes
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

/// Refuse pathological trees explicitly rather than exhaust memory. Large
/// checkouts (over a million files plus their directories) stay well below.
const MAX_WALK_ENTRIES: usize = 32 * 1024 * 1024;

/// Record anchored directory observations once. Ignored directories are
/// included so their metadata is checked, but nested repositories are opaque.
pub(crate) fn walk_worktree(anchor: &Anchor) -> Result<Vec<WalkEntry>, Error> {
    let mut entries = Vec::new();
    walk_into(
        anchor,
        anchor.clone(),
        b"",
        &mut entries,
        Walk::All,
        &|_, _| false,
    )?;
    Ok(entries)
}

enum Walk<'a, 'repo> {
    All,
    Status(&'a mut WorktreeRead<'repo>, IgnoredMode),
}

/// List `directory` through `handle` and, depth first, each directory below
/// it, appending rows (the first level has no parent). Each child directory
/// is opened without following links from its held parent, or from
/// the root beyond the descriptor budget, and is opaque when its listing holds `.git`. `skip` drops a
/// first-level child and everything below it.
fn walk_into(
    root: &Anchor,
    handle: Anchor,
    directory: &[u8],
    entries: &mut Vec<WalkEntry>,
    mut walk: Walk<'_, '_>,
    skip: &impl Fn(&[u8], Kind) -> bool,
) -> Result<(), Error> {
    // Clones share a descriptor, but a pending sibling at every level can
    // still pin an unbounded chain. Beyond the budget reopen from the
    // anchored root, preserving no-follow resolution for every component.
    const HELD_LEVELS: usize = 64;
    let mut pending = vec![(None::<usize>, Some(handle), 0usize)];
    while let Some((index, base, depth)) = pending.pop() {
        let path = index
            .map_or(directory, |i| entries[i].path.as_slice())
            .to_vec();
        let held = match (index, base) {
            (None, Some(handle)) => handle,
            (Some(_), Some(parent)) => {
                let leaf = path.rsplit(|&byte| byte == b'/').next().unwrap_or_default();
                parent.sub(leaf)?
            }
            (_, None) => root.sub(&path)?,
        };
        let listing = held.read_dir_types(b"")?;
        if let Some(index) = index
            && nested(&held, &listing)?
        {
            entries[index].nested = true;
            continue;
        }
        record_listing(
            &path,
            index,
            &held,
            listing,
            entries,
            &mut walk,
            skip,
            |child| {
                pending.push((
                    Some(child),
                    (depth < HELD_LEVELS).then(|| held.clone()),
                    depth + 1,
                ));
            },
        )?;
    }
    Ok(())
}

type Listing = Vec<(Vec<u8>, Kind)>;

#[cfg(target_os = "macos")]
type WalkBatch = apfs::WalkBatch;
#[cfg(not(target_os = "macos"))]
type WalkBatch = ();

#[allow(clippy::too_many_arguments)]
fn record_listing(
    path: &[u8],
    index: Option<usize>,
    held: &Anchor,
    listing: Listing,
    entries: &mut Vec<WalkEntry>,
    walk: &mut Walk<'_, '_>,
    skip: &impl Fn(&[u8], Kind) -> bool,
    mut descend: impl FnMut(usize),
) -> Result<(), Error> {
    if let Walk::Status(worktree, _) = walk {
        worktree.read_listed(held, path, &listing)?;
    }
    for (name, kind) in listing {
        if entries.len() >= MAX_WALK_ENTRIES {
            return Err(Error::UnsupportedCapability(
                "worktree inspection entry limit",
            ));
        }
        if name.eq_ignore_ascii_case(b".git") {
            continue;
        }
        if !crate::inspection::native_component_ok(&name) {
            return Err(Error::InvalidPath(if path.is_empty() {
                name
            } else {
                join(path, &name)
            }));
        }
        // The parent path is owned by the walk and already validated.
        let child = if path.is_empty() {
            name
        } else {
            join(path, &name)
        };
        if index.is_none() && skip(&child, kind) {
            continue;
        }
        if kind == Kind::Dir {
            // Resolve the last matching rule (including negations) with
            // the parent's metadata in hand. Git cannot re-include a file
            // below an excluded parent. Tracked rows are checked separately
            // and load their own attributes lazily, as with -uno.
            if let Walk::Status(worktree, IgnoredMode::No) = walk
                && worktree.ignored_child(&child, true)?
            {
                continue;
            }
            crate::write::failpoint("inspect.before-untracked-descend")?;
            descend(entries.len());
        }
        entries.push(WalkEntry {
            path: child,
            parent: index,
            kind,
            nested: false,
        });
    }
    Ok(())
}

#[inline]
fn cmp_ignore_ascii_case(a: &[u8], b: &[u8]) -> std::cmp::Ordering {
    let len = a.len().min(b.len());
    for i in 0..len {
        let ca = rgit_kernel::path::fold_ascii(a[i]);
        let cb = rgit_kernel::path::fold_ascii(b[i]);
        if ca != cb {
            return ca.cmp(&cb);
        }
    }
    a.len().cmp(&b.len())
}

#[inline]
fn eq_ignore_ascii_case_bytes(a: &[u8], b: &[u8]) -> bool {
    a.len() == b.len()
        && a.iter()
            .zip(b)
            .all(|(&x, &y)| rgit_kernel::path::fold_ascii(x) == rgit_kernel::path::fold_ascii(y))
}

#[inline]
fn starts_with_ignore_ascii_case(haystack: &[u8], prefix: &[u8]) -> bool {
    haystack.len() >= prefix.len() && eq_ignore_ascii_case_bytes(&haystack[..prefix.len()], prefix)
}

fn fold_into_buf<'a>(input: &'a [u8], ignorecase: bool, buf: &'a mut Vec<u8>) -> (&'a [u8], bool) {
    if !ignorecase || !input.iter().any(u8::is_ascii_uppercase) {
        return (input, false);
    }
    buf.clear();
    buf.extend(input.iter().copied().map(rgit_kernel::path::fold_ascii));
    (buf.as_slice(), true)
}

/// Read-only index lookup structure for single-pass walks.
/// Avoids copying or sorting index path strings even under `core.ignorecase=true`.
enum SinglePassIndex<'a> {
    /// Index paths are already sorted in lookup order (`!ignorecase`, or
    /// `ignorecase && !index_has_upper` where every index path is already lowercase).
    Exact {
        index: &'a IndexView,
        ignorecase: bool,
    },
    /// Mixed-case index under `core.ignorecase=true`: 4 bytes/entry sorted order.
    Folded {
        index: &'a IndexView,
        order: Vec<u32>,
    },
}

impl<'a> SinglePassIndex<'a> {
    fn new(index: &'a IndexView, ignorecase: bool) -> Self {
        if !ignorecase {
            return Self::Exact {
                index,
                ignorecase: false,
            };
        }
        let has_upper =
            (0..index.len()).any(|pos| index.path(pos).iter().any(u8::is_ascii_uppercase));
        if !has_upper {
            return Self::Exact {
                index,
                ignorecase: true,
            };
        }
        let mut order: Vec<u32> = (0..index.len() as u32).collect();
        order.sort_unstable_by(|&a, &b| {
            cmp_ignore_ascii_case(index.path(a as usize), index.path(b as usize))
        });
        Self::Folded { index, order }
    }

    fn directory_range(&self, dir_path: &[u8]) -> (usize, usize) {
        match self {
            Self::Exact { index, ignorecase } => {
                if dir_path.is_empty() {
                    return (0, index.len());
                }
                let mut buf = Vec::new();
                let (folded, _) = fold_into_buf(dir_path, *ignorecase, &mut buf);
                index.directory_range(folded)
            }
            Self::Folded { index, order } => {
                if dir_path.is_empty() {
                    return (0, order.len());
                }
                let mut prefix = Vec::with_capacity(dir_path.len() + 1);
                prefix.extend(dir_path.iter().copied().map(rgit_kernel::path::fold_ascii));
                prefix.push(b'/');
                let lo = order.partition_point(|&i| {
                    cmp_ignore_ascii_case(index.path(i as usize), &prefix).is_lt()
                });
                let hi = lo
                    + order[lo..].partition_point(|&i| {
                        starts_with_ignore_ascii_case(index.path(i as usize), &prefix)
                    });
                (lo, hi)
            }
        }
    }

    /// Find `dir_path/name` in `[lo..hi)`. Returns `(index_pos, exact_byte_match)`.
    /// `exact_byte_match` is true iff the on-disk spelling matches the indexed path
    /// byte-for-byte, so the caller may safely compare `held.lstat(&name)` against
    /// the index entry even on a case-sensitive filesystem with `core.ignorecase=true`.
    fn find_child(
        &self,
        lo: usize,
        hi: usize,
        dir_path: &[u8],
        dir_has_upper: bool,
        name: &[u8],
        scratch: &mut Vec<u8>,
    ) -> Option<(usize, bool)> {
        let prefix_len = if dir_path.is_empty() {
            0
        } else {
            dir_path.len() + 1
        };
        match self {
            Self::Exact { index, ignorecase } => {
                let (folded_name, name_has_upper) = fold_into_buf(name, *ignorecase, scratch);
                let mut left = lo;
                let mut right = hi;
                while left < right {
                    let mid = left + (right - left) / 2;
                    let tail = &index.path(mid)[prefix_len..];
                    match tail.cmp(folded_name) {
                        std::cmp::Ordering::Less => left = mid + 1,
                        std::cmp::Ordering::Greater => right = mid,
                        std::cmp::Ordering::Equal => {
                            return Some((mid, !dir_has_upper && !name_has_upper));
                        }
                    }
                }
                None
            }
            Self::Folded { index, order } => {
                let mut left = lo;
                let mut right = hi;
                while left < right {
                    let mid = left + (right - left) / 2;
                    let pos = order[mid] as usize;
                    let tail = &index.path(pos)[prefix_len..];
                    match cmp_ignore_ascii_case(tail, name) {
                        std::cmp::Ordering::Less => left = mid + 1,
                        std::cmp::Ordering::Greater => right = mid,
                        std::cmp::Ordering::Equal => {
                            // Prefer an exact byte-for-byte spelling if case-colliding
                            // entries exist in the index.
                            let mut first = mid;
                            while first > lo {
                                let prev = order[first - 1] as usize;
                                if eq_ignore_ascii_case_bytes(&index.path(prev)[prefix_len..], name)
                                {
                                    first -= 1;
                                } else {
                                    break;
                                }
                            }
                            let mut idx = first;
                            while idx < hi {
                                let p = order[idx] as usize;
                                let full = index.path(p);
                                if !eq_ignore_ascii_case_bytes(&full[prefix_len..], name) {
                                    break;
                                }
                                let exact_dir =
                                    dir_path.is_empty() || &full[..dir_path.len()] == dir_path;
                                if exact_dir && &full[prefix_len..] == name {
                                    return Some((p, true));
                                }
                                idx += 1;
                            }
                            return Some((pos, false));
                        }
                    }
                }
                None
            }
        }
    }

    /// Check if `folded_key` is a tracked path (`key` is already folded when `ignorecase`).
    fn contains_key(&self, key: &[u8]) -> bool {
        match self {
            Self::Exact { index, .. } => {
                let start = index.lower_bound(key);
                start < index.len() && index.path(start) == key
            }
            Self::Folded { index, order } => order
                .binary_search_by(|&i| cmp_ignore_ascii_case(index.path(i as usize), key))
                .is_ok(),
        }
    }

    /// Check if any tracked entry starts with `prefix` (`prefix` ends with `/` and is
    /// already folded when `ignorecase`).
    #[cfg(target_os = "linux")]
    fn has_tracked_below(&self, prefix: &[u8]) -> bool {
        match self {
            Self::Exact { index, .. } => {
                let start = index.lower_bound(prefix);
                start < index.len() && index.path(start).starts_with(prefix)
            }
            Self::Folded { index, order } => {
                let start = order.partition_point(|&i| {
                    cmp_ignore_ascii_case(index.path(i as usize), prefix).is_lt()
                });
                order
                    .get(start)
                    .is_some_and(|&i| starts_with_ignore_ascii_case(index.path(i as usize), prefix))
            }
        }
    }
}

/// Classify the already-pruned `WalkEntry` list produced by [`walk_status_single_pass`].
/// Avoids building a full-index `PathBloom` or allocating folded path copies.
#[cfg(target_os = "linux")]
fn untracked_paths_single_pass(
    sp: &SinglePassIndex<'_>,
    mode: UntrackedMode,
    include_ignored: IgnoredMode,
    walk: &[WalkEntry],
    ignorecase: bool,
    filter: Option<&crate::pathspec::Pathspecs<'_>>,
) -> Result<OtherPaths, Error> {
    if matches!(mode, UntrackedMode::None) {
        return Ok((BTreeSet::new(), BTreeSet::new()));
    }
    classify_untracked_filtered(
        mode,
        include_ignored,
        walk,
        ignorecase,
        false,
        |key| sp.contains_key(key),
        |prefix| sp.has_tracked_below(prefix),
        |_, _| Ok(false),
        filter,
    )
}

/// Linux single-pass parallel directory walk that reuses each
/// open directory handle to `lstat` plain tracked files directly and
/// prunes tracked leaves before `WalkEntry` construction and `PathBloom`.
/// Supports both case-sensitive and `core.ignorecase=true` worktrees, and
/// parallelizes large flat directories (e.g. 10k+ files in one directory).
#[cfg(target_os = "linux")]
fn walk_status_single_pass<'a>(
    root: &Anchor,
    index: &'a IndexView,
    trust: &Trust,
    checks: &mut ContentChecks<'_>,
    worktree: &mut WorktreeRead<'_>,
    ignorecase: bool,
) -> Result<(Vec<WalkEntry>, SinglePassIndex<'a>), Error> {
    use std::sync::atomic::{AtomicU8, Ordering};
    let matched: Vec<_> = (0..index.len()).map(|_| AtomicU8::new(0)).collect();
    let result = walk_visible(
        root,
        index,
        ignorecase,
        worktree.walk_rules()?,
        Some(worktree),
        |held, name, pos| {
            if index.plain(pos)
                && matches!(index.mode(pos), 0o100644 | 0o100755 | 0o120000)
                && let Some(entry) = index.get(pos)
            {
                let same = matches!(held.lstat(name), Ok(Some(meta)) if trust.unchanged_meta(pos, &entry, &meta));
                matched[pos].store(if same { 1 } else { 2 }, Ordering::Relaxed);
            }
        },
    )?;
    checks.seed_prefetched_states(&matched, root);
    Ok(result)
}

impl Repository {
    /// Return all untracked files under standard excludes in native byte
    /// order. Tracked leaves need neither a stat nor a content inspection.
    pub fn list_others_standard(&self) -> Result<Vec<Vec<u8>>, Error> {
        let root = self.worktree_anchor()?;
        let index = self.read_index_view(&self.git_dir_anchor()?)?;
        let fold = self.config_bool("core.ignorecase")?.unwrap_or(false);
        let exclude = crate::store::read_optional(
            &self.common_anchor()?,
            b"info/exclude",
            crate::store::METADATA_LIMIT,
        )?;
        let ignore =
            crate::store::read_optional(&root, b".gitignore", crate::store::METADATA_LIMIT)?;
        let rules = crate::store::ignore::IgnoreStack::root(
            fold,
            exclude.as_deref(),
            ignore.as_deref(),
            Some(&self.inner),
        )?;
        let (walk, sp) = walk_visible(&root, &index, fold, rules, None, |_, _, _| {})?;
        // The scan already discarded tracked leaves. Only nested repositories
        // can still be tracked (as gitlinks). No directory collapsing or
        // parent-state table is needed for this listing.
        let mut files = Vec::new();
        for mut item in walk {
            if item.nested {
                if sp.contains_key(untracked_cache::fold_key(&item.path, fold).as_ref()) {
                    continue;
                }
                item.path.push(b'/');
            } else if !matches!(item.kind, Kind::File { .. } | Kind::Symlink) {
                continue;
            }
            files.push(item.path);
        }
        files.sort_unstable();
        Ok(files)
    }
}

fn walk_visible<'a>(
    root: &Anchor,
    index: &'a IndexView,
    ignorecase: bool,
    rules: std::sync::Arc<crate::store::ignore::IgnoreStack>,
    mut worktree: Option<&mut WorktreeRead<'_>>,
    inspect: impl Fn(&Anchor, &[u8], usize) + Sync,
) -> Result<(Vec<WalkEntry>, SinglePassIndex<'a>), Error> {
    use crate::store::ignore::IgnoreStack;
    use std::sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    };
    let status = worktree.is_some();

    struct DirScan {
        held: Anchor,
        meta_files: Listing,
        remaining: Listing,
        skipped_tracked: usize,
    }

    let sp = SinglePassIndex::new(index, ignorecase);
    let sp_ref = &sp;

    let scan_slice = |held: &Anchor,
                      dir_path: &[u8],
                      lo: usize,
                      hi: usize,
                      dir_has_upper: bool,
                      items: Vec<(Vec<u8>, Kind)>|
     -> Result<(Listing, Listing, usize), Error> {
        let mut meta_files = Vec::new();
        let mut remaining = Vec::new();
        let mut skipped_tracked = 0usize;
        let mut scratch = Vec::new();
        for (name, kind) in items {
            if name.eq_ignore_ascii_case(b".git") {
                continue;
            }
            if !crate::inspection::native_component_ok(&name) {
                return Err(Error::InvalidPath(if dir_path.is_empty() {
                    name
                } else {
                    join(dir_path, &name)
                }));
            }
            if name.eq_ignore_ascii_case(b".gitignore")
                || (status && name.eq_ignore_ascii_case(b".gitattributes"))
            {
                meta_files.push((name.clone(), kind));
            }
            if kind != Kind::Dir
                && lo < hi
                && let Some((pos, exact_case)) =
                    sp_ref.find_child(lo, hi, dir_path, dir_has_upper, &name, &mut scratch)
            {
                if exact_case && matches!(kind, Kind::File { .. } | Kind::Symlink) {
                    inspect(held, &name, pos);
                }
                skipped_tracked += 1;
                continue;
            }
            remaining.push((name, kind));
        }
        Ok((meta_files, remaining, skipped_tracked))
    };

    let scan_listing =
        |held: &Anchor, dir_path: &[u8], listing: Listing| -> Result<DirScan, Error> {
            let (lo, hi) = sp_ref.directory_range(dir_path);
            let dir_has_upper = ignorecase && dir_path.iter().any(u8::is_ascii_uppercase);
            let (meta_files, remaining, skipped_tracked) =
                scan_slice(held, dir_path, lo, hi, dir_has_upper, listing)?;
            Ok(DirScan {
                held: held.clone(),
                meta_files,
                remaining,
                skipped_tracked,
            })
        };

    let mut recorded_parallel = false;

    let root_listing = root.read_dir_types(b"")?;
    let root_scan = if root_listing.len() >= 1024 {
        let (lo, hi) = sp_ref.directory_range(b"");
        let lanes = std::thread::available_parallelism()
            .map_or(1, |n| n.get())
            .min(root_listing.len().div_ceil(512))
            .min(8);
        if lanes > 1 {
            recorded_parallel = true;
            record_parallel_stat_batch();
            let chunk_size = root_listing.len().div_ceil(lanes);
            let mut chunks: Vec<Listing> = Vec::with_capacity(lanes);
            let mut iter = root_listing.into_iter();
            loop {
                let chunk: Listing = iter.by_ref().take(chunk_size).collect();
                if chunk.is_empty() {
                    break;
                }
                chunks.push(chunk);
            }
            let io = crate::fsx::current_io_scope();
            let parts =
                std::thread::scope(|scope| -> Result<Vec<(Listing, Listing, usize)>, Error> {
                    let mut handles = Vec::with_capacity(chunks.len());
                    let mut chunks_iter = chunks.into_iter();
                    let first = chunks_iter.next().unwrap_or_default();
                    for chunk in chunks_iter {
                        let io = io.clone();
                        let scan_slice = &scan_slice;
                        handles.push(std::thread::Builder::new().spawn_scoped(
                            scope,
                            move || {
                                let _guard = crate::fsx::enter_io_scope(io);
                                scan_slice(root, b"", lo, hi, false, chunk)
                            },
                        )?);
                    }
                    let mut out = Vec::with_capacity(handles.len() + 1);
                    out.push(scan_slice(root, b"", lo, hi, false, first)?);
                    for h in handles {
                        let part = h.join().map_err(|_| {
                            Error::UnsupportedCapability("directory listing worker failed")
                        })??;
                        out.push(part);
                    }
                    Ok(out)
                })?;
            let mut meta_files = Vec::new();
            let mut remaining = Vec::new();
            let mut skipped_tracked = 0usize;
            for (m, r, s) in parts {
                meta_files.extend(m);
                remaining.extend(r);
                skipped_tracked += s;
            }
            DirScan {
                held: root.clone(),
                meta_files,
                remaining,
                skipped_tracked,
            }
        } else {
            scan_listing(root, b"", root_listing)?
        }
    } else {
        scan_listing(root, b"", root_listing)?
    };
    #[derive(Clone)]
    struct Job {
        parent: Option<Anchor>,
        path: Vec<u8>,
        idx: usize,
        rules: Arc<IgnoreStack>,
        weight: usize,
    }

    struct Metadata {
        idx: usize,
        ignore: Option<Vec<u8>>,
        attributes: Option<Vec<u8>>,
    }

    #[derive(Default)]
    struct Batch {
        entries: Vec<WalkEntry>,
        nested: Vec<usize>,
        metadata: Vec<Metadata>,
        directories: usize,
    }

    let seen = AtomicUsize::new(0);
    let mut prefix = Batch::default();
    let mut jobs = Vec::new();

    let admit = |scan: DirScan,
                 path: &[u8],
                 parent: Option<usize>,
                 rules: &Arc<IgnoreStack>,
                 base: usize,
                 batch: &mut Batch,
                 jobs: &mut Vec<Job>|
     -> Result<(), Error> {
        let count = scan.skipped_tracked + scan.remaining.len();
        if seen.fetch_add(count, Ordering::Relaxed) + count > MAX_WALK_ENTRIES {
            return Err(Error::UnsupportedCapability(
                "worktree inspection entry limit",
            ));
        }
        batch.directories += 1;
        let mut rules = rules.clone();
        if let Some(idx) = parent {
            let mut ignore = None;
            let mut attributes = None;
            if !scan.meta_files.is_empty() {
                let mut local = crate::write::MetadataSnapshot::new(ignorecase, None, None);
                local.read_listed_directory(&scan.held, b"", &scan.meta_files)?;
                if let Some(bytes) = local.bytes(b".gitignore") {
                    rules = rules.push(path.len() + 1, bytes)?;
                    if status {
                        ignore = Some(bytes.to_vec());
                    }
                }
                attributes = local.bytes(b".gitattributes").map(<[u8]>::to_vec);
            }
            if status && (ignore.is_some() || attributes.is_some()) {
                batch.metadata.push(Metadata {
                    idx,
                    ignore,
                    attributes,
                });
            }
        }
        for (name, kind) in scan.remaining {
            let child = if path.is_empty() {
                name
            } else {
                join(path, &name)
            };
            if rules.ignored(&child, kind == Kind::Dir)? {
                continue;
            }
            if kind == Kind::Dir {
                let weight = if base == 0 {
                    let (lo, hi) = sp_ref.directory_range(&child);
                    hi - lo
                } else {
                    0
                };
                jobs.push(Job {
                    parent: if child.iter().filter(|&&b| b == b'/').count() >= 16 {
                        None
                    } else {
                        Some(scan.held.clone())
                    },
                    path: child.clone(),
                    idx: base + batch.entries.len(),
                    rules: rules.clone(),
                    weight,
                });
            }
            batch.entries.push(WalkEntry {
                path: child,
                parent,
                kind,
                nested: false,
            });
        }
        Ok(())
    };
    admit(root_scan, b"", None, &rules, 0, &mut prefix, &mut jobs)?;
    let visit =
        |job: Job, base: usize, batch: &mut Batch, jobs: &mut Vec<Job>| -> Result<(), Error> {
            let Job {
                parent,
                path,
                idx,
                rules,
                ..
            } = job;
            let leaf = path.rsplit(|&b| b == b'/').next().unwrap_or_default();
            let held = match parent {
                Some(dir) => dir.sub(leaf)?,
                None => root.sub(&path)?,
            };
            let listing = held.read_dir_types(b"")?;
            if nested(&held, &listing)? {
                batch.nested.push(idx);
                return Ok(());
            }
            let scan = scan_listing(&held, &path, listing)?;
            admit(scan, &path, Some(idx), &rules, base, batch, jobs)
        };
    let cpus = std::thread::available_parallelism().map_or(1, |n| n.get());
    let base_lanes = cpus.min(index.len().div_ceil(512).clamp(2, 8));
    // Split unusually heavy roots (e.g. drivers/ or manifests/) before
    // freezing the frontier, and time those initial directory visits on Linux
    // large indexes so cold/evicted disk I/O scales up to 20 I/O workers while
    // warm RAM-cached trees stay at `base_lanes` without oversubscription.
    let probe_start = std::time::Instant::now();
    let mut probed_dirs = 0usize;
    if base_lanes > 1 {
        let expand_limit = base_lanes.max(8);
        let weight_cap = index.len().div_ceil(base_lanes * 2).max(256);
        for _ in 0..expand_limit {
            let Some((i, largest)) = jobs.iter().enumerate().max_by_key(|(_, j)| j.weight) else {
                break;
            };
            if largest.weight <= weight_cap && (jobs.len() >= base_lanes || largest.weight <= 256) {
                break;
            }
            visit(jobs.swap_remove(i), 0, &mut prefix, &mut jobs)?;
            probed_dirs += 1;
        }
    }
    #[cfg(target_os = "linux")]
    let lanes = if index.len() >= 8192 {
        // Probe until we have actually touched tracked files (not just empty
        // intermediate fanout dirs like `aa/` in crates.io-index) or visited
        // 6 directories, so cold-dentry `lstat` latency is accurately detected.
        let probe_seen_start = seen.load(Ordering::Relaxed);
        while probed_dirs < 2
            || (probed_dirs < 6
                && seen
                    .load(Ordering::Relaxed)
                    .saturating_sub(probe_seen_start)
                    < 64)
        {
            let Some(job) = (if probed_dirs == 0 {
                let i = jobs
                    .iter()
                    .enumerate()
                    .max_by_key(|(_, j)| j.weight)
                    .map_or(0, |(i, _)| i);
                (!jobs.is_empty()).then(|| jobs.swap_remove(i))
            } else {
                // Pop the most recently pushed child to descend straight to a leaf.
                jobs.pop()
            }) else {
                break;
            };
            visit(job, 0, &mut prefix, &mut jobs)?;
            probed_dirs += 1;
        }
        let elapsed = probe_start.elapsed();
        let cold_threshold = std::time::Duration::from_micros(probed_dirs as u64 * 250)
            .max(std::time::Duration::from_micros(800));
        if probed_dirs > 0 && elapsed >= cold_threshold {
            let io_lanes = (index.len() / 4096).clamp(base_lanes, 20);
            let weight_cap = index.len().div_ceil(io_lanes * 2).max(256);
            for _ in 0..io_lanes {
                let Some((i, largest)) = jobs.iter().enumerate().max_by_key(|(_, j)| j.weight)
                else {
                    break;
                };
                if largest.weight <= weight_cap && (jobs.len() >= io_lanes || largest.weight <= 256)
                {
                    break;
                }
                visit(jobs.swap_remove(i), 0, &mut prefix, &mut jobs)?;
            }
            io_lanes
        } else {
            base_lanes
        }
    } else {
        base_lanes
    };
    #[cfg(not(target_os = "linux"))]
    let lanes = {
        let _ = (probe_start, probed_dirs);
        base_lanes
    };
    if lanes > 1 {
        jobs.sort_unstable_by_key(|j| std::cmp::Reverse(j.weight));
    }
    let base = prefix.entries.len();
    let next = AtomicUsize::new(0);
    let run = || -> Result<Batch, Error> {
        let mut batch = Batch::default();
        let mut stack = Vec::new();
        while let Some(job) = jobs.get(next.fetch_add(1, Ordering::Relaxed)) {
            stack.push(job.clone());
            while let Some(job) = stack.pop() {
                visit(job, base, &mut batch, &mut stack)?;
            }
        }
        // Prune empty tracked directories that have no observable children
        // (untracked files, symlinks, nested repos, or metadata files) so
        // huge clean trees do not retain hundreds of thousands of dead
        // `WalkEntry` rows in RAM.
        if !batch.entries.is_empty() {
            let len = batch.entries.len();
            let mut keep = vec![false; len];
            for (i, entry) in batch.entries.iter().enumerate() {
                if entry.kind != Kind::Dir {
                    keep[i] = true;
                }
            }
            for &idx in &batch.nested {
                if idx >= base {
                    keep[idx - base] = true;
                }
            }
            for meta in &batch.metadata {
                if meta.idx >= base {
                    keep[meta.idx - base] = true;
                }
            }
            for i in (0..len).rev() {
                if keep[i]
                    && let Some(parent) = batch.entries[i].parent
                    && parent >= base
                {
                    keep[parent - base] = true;
                }
            }
            if keep.iter().any(|&k| !k) {
                let mut map = vec![usize::MAX; len];
                let mut compacted = Vec::new();
                for (i, mut entry) in batch.entries.into_iter().enumerate() {
                    if !keep[i] {
                        continue;
                    }
                    let new_idx = compacted.len();
                    map[i] = new_idx;
                    entry.parent = entry
                        .parent
                        .map(|p| if p < base { p } else { base + map[p - base] });
                    compacted.push(entry);
                }
                batch.entries = compacted;
                for idx in &mut batch.nested {
                    if *idx >= base {
                        *idx = base + map[*idx - base];
                    }
                }
                for meta in &mut batch.metadata {
                    if meta.idx >= base {
                        meta.idx = base + map[meta.idx - base];
                    }
                }
            }
        }
        Ok(batch)
    };
    let workers = lanes.min(jobs.len());
    if workers > 1 && !recorded_parallel && status {
        record_parallel_stat_batch();
    }
    let io = crate::fsx::current_io_scope();
    let parts =
        std::thread::scope(|scope| -> Result<Vec<Batch>, Error> {
            let mut handles = Vec::new();
            for _ in 1..workers {
                let io = io.clone();
                let run = &run;
                handles.push(std::thread::Builder::new().spawn_scoped(scope, move || {
                    let _guard = crate::fsx::enter_io_scope(io);
                    run()
                })?);
            }
            let mut out = vec![run()?];
            for h in handles {
                out.push(h.join().map_err(|_| {
                    Error::UnsupportedCapability("directory listing worker failed")
                })??);
            }
            Ok(out)
        })?;
    // Each worker numbers descendants after the immutable prefix. Relocate
    // only local links, preserving the parent-before-child walk contract.
    let mut entries =
        Vec::with_capacity(base + parts.iter().map(|p| p.entries.len()).sum::<usize>());
    for mut part in std::iter::once(prefix).chain(parts) {
        bump_status_perf(|c| c.single_pass_directories += part.directories);
        let offset = entries.len().saturating_sub(base);
        let relocate = |idx: usize| if idx < base { idx } else { idx + offset };
        for entry in &mut part.entries {
            entry.parent = entry.parent.map(relocate);
        }
        entries.append(&mut part.entries);
        for idx in part.nested {
            entries[relocate(idx)].nested = true;
        }
        if let Some(reader) = &mut worktree {
            for meta in part.metadata {
                reader.record_walked(
                    &entries[relocate(meta.idx)].path,
                    meta.ignore,
                    meta.attributes,
                )?;
            }
        }
    }
    bump_status_perf(|c| c.single_pass_jobs += jobs.len());
    Ok((entries, sp))
}

fn walk_status(
    root: &Anchor,
    tracked: usize,
    worktree: &mut WorktreeRead<'_>,
    ignored: IgnoredMode,
) -> Result<Vec<WalkEntry>, Error> {
    // On Linux, handing small, cached listings between threads can cost
    // more than the directory reads. Keep APFS batch prefetch independent.
    let lane_limit = if cfg!(target_os = "linux") {
        (tracked / 2048).min(2)
    } else {
        8
    };
    let lanes = if tracked < 512 || lane_limit < 2 || crate::diff::failpoint_active() {
        1
    } else {
        std::thread::available_parallelism().map_or(1, |n| n.get().min(lane_limit))
    };
    if lanes == 1 {
        let mut entries = Vec::new();
        walk_into(
            root,
            root.clone(),
            b"",
            &mut entries,
            Walk::Status(worktree, ignored),
            &|_, _| false,
        )?;
        return Ok(entries);
    }
    let mut entries = Vec::new();
    let mut children = Vec::new();
    record_listing(
        b"",
        None,
        root,
        root.read_dir_types(b"")?,
        &mut entries,
        &mut Walk::Status(worktree, ignored),
        &|_, _| false,
        |child| children.push(child),
    )?;
    // Flat directories have no subdirectories to fan out; skip thread setup.
    if children.is_empty() {
        return Ok(entries);
    }
    let lanes = lanes.min(children.len());
    if lanes <= 1 {
        let mut pending = vec![(Some(root.clone()), children)];
        while let Some((parent, mut kids)) = pending.pop() {
            while let Some(child) = kids.pop() {
                let path = entries[child].path.clone();
                let held = match &parent {
                    Some(parent) => {
                        let leaf = path.rsplit(|&b| b == b'/').next().unwrap_or_default();
                        parent.sub(leaf)?
                    }
                    None => root.sub(&path)?,
                };
                let listing = held.read_dir_types(b"")?;
                if nested(&held, &listing)? {
                    entries[child].nested = true;
                    continue;
                }
                let mut sub = Vec::new();
                record_listing(
                    &path,
                    Some(child),
                    &held,
                    listing,
                    &mut entries,
                    &mut Walk::Status(worktree, ignored),
                    &|_, _| false,
                    |grandchild| sub.push(grandchild),
                )?;
                if !sub.is_empty() {
                    pending.push(((pending.len() < 64).then_some(held), sub));
                }
            }
        }
        return Ok(entries);
    }
    std::thread::scope(|scope| {
        use std::sync::mpsc::channel;
        let failed = || Error::UnsupportedCapability("directory listing worker failed");
        let mut readers = Vec::new();
        for _ in 0..lanes {
            let (send, jobs) = channel::<(Anchor, Vec<u8>)>();
            let (done, receive) = channel();
            let io = crate::fsx::current_io_scope();
            std::thread::Builder::new().spawn_scoped(scope, move || {
                let _guard = crate::fsx::enter_io_scope(io);
                for (parent, name) in jobs {
                    let listing = parent.sub(&name).and_then(|held| {
                        #[cfg(target_os = "macos")]
                        if let Some((listing, batch)) = apfs::listing(&held) {
                            return Ok((held, listing, Some(batch)));
                        }
                        let entries = held.read_dir_types(b"")?;
                        Ok((held, entries, None::<WalkBatch>))
                    });
                    if done.send(listing).is_err() {
                        break;
                    }
                }
            })?;
            readers.push((send, receive));
        }
        let mut pending = vec![(Some(root.clone()), children)];
        let window = if cfg!(target_os = "linux") { 16 } else { lanes };
        let mut active = Vec::with_capacity(window);
        while !pending.is_empty() {
            active.clear();
            while active.len() < window
                && let Some((parent, children)) = pending.last_mut()
            {
                let Some(child) = children.pop() else {
                    pending.pop();
                    continue;
                };
                let path = &entries[child].path;
                let (held, name) = match parent {
                    Some(parent) => (
                        parent.clone(),
                        path.rsplit(|&b| b == b'/')
                            .next()
                            .unwrap_or_default()
                            .to_vec(),
                    ),
                    None => (root.clone(), path.clone()),
                };
                readers[active.len() % lanes]
                    .0
                    .send((held, name))
                    .map_err(|_| failed())?;
                active.push(child);
            }
            for (&child, (_, receive)) in active.iter().zip(readers.iter().cycle()) {
                let (held, listing, batch) = receive.recv().map_err(|_| failed())??;
                #[cfg(target_os = "macos")]
                if let (Some(apfs), Some(batch)) = (&mut worktree.apfs, batch) {
                    apfs.remember(&entries[child].path, batch);
                }
                #[cfg(not(target_os = "macos"))]
                let _ = batch;
                if nested(&held, &listing)? {
                    entries[child].nested = true;
                    continue;
                }
                let mut children = Vec::new();
                record_listing(
                    &entries[child].path.clone(),
                    Some(child),
                    &held,
                    listing,
                    &mut entries,
                    &mut Walk::Status(worktree, ignored),
                    &|_, _| false,
                    |child| children.push(child),
                )?;
                if !children.is_empty() {
                    pending.push(((pending.len() < 64).then_some(held), children));
                }
            }
        }
        Ok(entries)
    })
}

/// A directory is a nested repository when it holds `.git` (of any type).
/// A case variant is resolved by lookup, as a case-insensitive volume would.
fn nested(handle: &Anchor, listing: &[(Vec<u8>, Kind)]) -> Result<bool, Error> {
    let mut variant = false;
    for (name, _) in listing {
        if name == b".git" {
            return Ok(true);
        }
        variant |= name.eq_ignore_ascii_case(b".git");
    }
    Ok(variant && handle.lstat(b".git")?.is_some())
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
    untracked_paths_of(
        entries.iter().map(|entry| entry.path.as_slice()),
        mode,
        include_ignored.into(),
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
    is_ignored: impl FnMut(&[u8], bool) -> Result<bool, Error>,
    filter: Option<&crate::pathspec::Pathspecs<'_>>,
) -> Result<OtherPaths, Error> {
    untracked_paths_of(
        entries.iter().map(|entry| entry.path.as_slice()),
        mode,
        include_ignored.into(),
        walk,
        ignorecase,
        is_ignored,
        filter,
    )
}

/// Case-sensitive untracked classification backed directly by a sorted
/// [`IndexView`] and a compact L1 2-probe negative-lookup Bloom filter (0%
/// false negatives; exact `IndexView::lower_bound` verification on hit).
fn untracked_paths_index(
    index: &IndexView,
    mode: UntrackedMode,
    include_ignored: IgnoredMode,
    walk: &[WalkEntry],
    is_ignored: impl FnMut(&[u8], bool) -> Result<bool, Error>,
    filter: Option<&crate::pathspec::Pathspecs<'_>>,
) -> Result<OtherPaths, Error> {
    if matches!(mode, UntrackedMode::None) {
        return Ok((BTreeSet::new(), BTreeSet::new()));
    }
    let (path_bloom, dir_bloom) = untracked_cache::PathBloom::build_pair(
        index.len(),
        (0..index.len()).map(|position| index.path(position)),
    );
    // Walk entries from the same directory arrive consecutively. Narrow each
    // tracked-file lookup to that directory's index slice `[lo..hi)` once per
    // directory instead of running a full-index binary search per file.
    let dir_cache: std::cell::RefCell<(Vec<u8>, usize, usize, bool)> =
        std::cell::RefCell::new((Vec::new(), 0, index.len(), false));
    classify_untracked_filtered(
        mode,
        include_ignored,
        walk,
        false,
        false,
        |key| {
            bump_status_perf(|c| c.bloom_path_queries += 1);
            if !path_bloom.might_contain(key) {
                bump_status_perf(|c| c.bloom_path_negatives += 1);
                return false;
            }
            bump_status_perf(|c| c.index_path_probes += 1);
            let dir = match key.iter().rposition(|&b| b == b'/') {
                Some(slash) => &key[..slash],
                None => b"",
            };
            let (lo, hi) = {
                let mut cache = dir_cache.borrow_mut();
                if cache.3 && cache.0.as_slice() == dir {
                    (cache.1, cache.2)
                } else {
                    let (lo, hi) = if dir.is_empty() {
                        (0, index.len())
                    } else if !dir_bloom.might_contain(dir) {
                        (0, 0)
                    } else {
                        index.directory_range(dir)
                    };
                    cache.0.clear();
                    cache.0.extend_from_slice(dir);
                    cache.1 = lo;
                    cache.2 = hi;
                    cache.3 = true;
                    (lo, hi)
                }
            };
            if lo >= hi {
                return false;
            }
            let start = index.lower_bound_in(lo, hi, key);
            start < hi && index.path(start) == key
        },
        |prefix| {
            bump_status_perf(|c| c.bloom_dir_queries += 1);
            let dir = prefix.strip_suffix(b"/").unwrap_or(prefix);
            if !dir_bloom.might_contain(dir) {
                bump_status_perf(|c| c.bloom_dir_negatives += 1);
                return false;
            }
            bump_status_perf(|c| c.index_dir_probes += 1);
            let start = index.lower_bound(prefix);
            start < index.len() && index.path(start).starts_with(prefix)
        },
        is_ignored,
        filter,
    )
}

/// `untracked_paths` for any tracked paths. Keys borrow the paths unless
/// case folding changes them. With a pathspec filter, a wholly untracked
/// directory collapses only where the filter selects the whole directory;
/// below it, selected files are listed individually.
pub(crate) fn untracked_paths_of<'a>(
    paths: impl IntoIterator<Item = &'a [u8]>,
    mode: UntrackedMode,
    include_ignored: IgnoredMode,
    walk: &[WalkEntry],
    ignorecase: bool,
    is_ignored: impl FnMut(&[u8], bool) -> Result<bool, Error>,
    filter: Option<&crate::pathspec::Pathspecs<'_>>,
) -> Result<OtherPaths, Error> {
    if matches!(mode, UntrackedMode::None) {
        return Ok((BTreeSet::new(), BTreeSet::new()));
    }
    let mut indexed: Vec<Cow<'a, [u8]>> = paths
        .into_iter()
        .map(|path| untracked_cache::fold_key(path, ignorecase))
        .collect();
    indexed.sort_unstable();
    indexed.dedup();
    let (path_bloom, dir_bloom) =
        untracked_cache::PathBloom::build_pair(indexed.len(), indexed.iter().map(Cow::as_ref));
    classify_untracked_filtered(
        mode,
        include_ignored,
        walk,
        ignorecase,
        false,
        |key| {
            bump_status_perf(|c| c.bloom_path_queries += 1);
            if !path_bloom.might_contain(key) {
                bump_status_perf(|c| c.bloom_path_negatives += 1);
                return false;
            }
            bump_status_perf(|c| c.index_path_probes += 1);
            indexed
                .binary_search_by(|probe| probe.as_ref().cmp(key))
                .is_ok()
        },
        |prefix| {
            bump_status_perf(|c| c.bloom_dir_queries += 1);
            let dir = prefix.strip_suffix(b"/").unwrap_or(prefix);
            if !dir_bloom.might_contain(dir) {
                bump_status_perf(|c| c.bloom_dir_negatives += 1);
                return false;
            }
            bump_status_perf(|c| c.index_dir_probes += 1);
            let start = indexed.partition_point(|probe| probe.as_ref() < prefix);
            indexed
                .get(start)
                .is_some_and(|candidate| candidate.starts_with(prefix))
        },
        is_ignored,
        filter,
    )
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn classify_untracked(
    mode: UntrackedMode,
    include_ignored: bool,
    walk: &[WalkEntry],
    ignorecase: bool,
    root_ignored: bool,
    is_tracked: impl Fn(&[u8]) -> bool,
    has_tracked_below: impl Fn(&[u8]) -> bool,
    is_ignored: impl FnMut(&[u8], bool) -> Result<bool, Error>,
) -> Result<OtherPaths, Error> {
    classify_untracked_filtered(
        mode,
        include_ignored.into(),
        walk,
        ignorecase,
        root_ignored,
        is_tracked,
        has_tracked_below,
        is_ignored,
        None,
    )
}

/// [`classify_untracked`] limited by a pathspec filter (see
/// [`untracked_paths_filtered`]).
#[allow(clippy::too_many_arguments)]
fn classify_untracked_filtered(
    mode: UntrackedMode,
    include_ignored: IgnoredMode,
    walk: &[WalkEntry],
    ignorecase: bool,
    root_ignored: bool,
    is_tracked: impl Fn(&[u8]) -> bool,
    has_tracked_below: impl Fn(&[u8]) -> bool,
    mut is_ignored: impl FnMut(&[u8], bool) -> Result<bool, Error>,
    filter: Option<&crate::pathspec::Pathspecs<'_>>,
) -> Result<OtherPaths, Error> {
    let mut ignored_paths = BTreeSet::new();
    let mut untracked = BTreeSet::new();
    if matches!(mode, UntrackedMode::None) {
        return Ok((untracked, ignored_paths));
    }
    // An untracked directory can only be collapsed into an ignored row
    // after we know there are no visible siblings anywhere below it.
    #[derive(Clone, Copy, Default)]
    struct Contents {
        visible: bool,
        ignored: bool,
    }
    let mut contents = (include_ignored == IgnoredMode::Traditional
        && matches!(mode, UntrackedMode::Normal))
    .then(|| vec![Contents::default(); walk.len()]);
    let mut states = Vec::with_capacity(walk.len());
    for (index, item) in walk.iter().enumerate() {
        let (parent_ignored, mut collapsed, mut ignored_dir, mut pruned) = item
            .parent
            .map_or((root_ignored, None, None, false), |i| states[i]);
        let is_dir = item.kind == Kind::Dir;
        let key = untracked_cache::fold_key(&item.path, ignorecase);
        // A tracked leaf cannot contribute an untracked result or pass
        // ignore state to a descendant. Keep indices aligned with walk.
        if !is_dir && is_tracked(key.as_ref()) {
            states.push((parent_ignored, collapsed, ignored_dir, pruned));
            continue;
        }
        let ignored = parent_ignored || is_ignored(&item.path, is_dir)?;
        if is_dir
            && !pruned
            && let Some(filter) = filter
            && filter.has_attributes()
        {
            let mut prefix = key.to_vec();
            prefix.push(b'/');
            pruned =
                !has_tracked_below(&prefix) && !filter.admits_untracked_directory(&item.path)?;
        }
        if is_dir
            && ((!ignored && matches!(mode, UntrackedMode::Normal) && collapsed.is_none())
                || (ignored
                    && ignored_dir.is_none()
                    && match include_ignored {
                        IgnoredMode::No => false,
                        IgnoredMode::Traditional => matches!(mode, UntrackedMode::Normal),
                        IgnoredMode::Matching => true,
                    }))
        {
            let mut prefix = key.to_vec();
            prefix.push(b'/');
            if !has_tracked_below(&prefix)
                && filter.map_or(Ok(true), |filter| filter.matches_directory(&item.path))?
            {
                if ignored {
                    ignored_dir = Some(index);
                    // Matching mode lists the matched directory itself,
                    // even when it contains no observable files.
                    if include_ignored == IgnoredMode::Matching && !pruned {
                        ignored_paths.insert(prefix_for_directory(&item.path));
                    }
                } else {
                    collapsed = Some(index);
                }
            }
        }
        states.push((ignored, collapsed, ignored_dir, pruned));
        let observable = item.nested || matches!(item.kind, Kind::File { .. } | Kind::Symlink);
        if observable && !pruned && (!is_dir || !is_tracked(key.as_ref())) {
            let group = if ignored { ignored_dir } else { collapsed };
            let mut path = group.map_or(&item.path, |i| &walk[i].path).clone();
            if group.is_some() || item.nested {
                path.push(b'/');
            }
            if let Some(filter) = filter {
                let selected = if item.nested {
                    filter.matches_directory(&item.path)?
                } else {
                    filter.is_match(&item.path)?
                };
                if !selected {
                    continue;
                }
            }
            if let Some(content) = &mut contents
                && collapsed.is_some()
            {
                content[index] = Contents {
                    visible: !ignored,
                    ignored,
                };
                if ignored {
                    continue;
                }
            }
            if !ignored {
                untracked.insert(path);
            } else if include_ignored != IgnoredMode::No {
                ignored_paths.insert(path);
            }
        }
    }
    if let Some(mut contents) = contents {
        // Children follow their parents in the walk. Aggregate once in
        // reverse, then emit only the highest wholly ignored subtree in
        // each mixed directory, independent of sibling enumeration order.
        for (i, item) in walk.iter().enumerate().rev() {
            let Some(root) = states[i].1 else { continue };
            let row = contents[i];
            if let Some(parent) = item.parent
                && i != root
            {
                contents[parent].visible |= row.visible;
                contents[parent].ignored |= row.ignored;
            }
        }
        for (i, row) in contents.iter().enumerate() {
            if !row.ignored || row.visible {
                continue;
            }
            let item = &walk[i];
            if states[i].1 == Some(i) || item.parent.is_some_and(|p| contents[p].visible) {
                ignored_paths.insert(if item.kind == Kind::Dir {
                    prefix_for_directory(&item.path)
                } else {
                    item.path.clone()
                });
            }
        }
    }
    Ok((untracked, ignored_paths))
}

fn prefix_for_directory(path: &[u8]) -> Vec<u8> {
    [path, b"/"].concat()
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
