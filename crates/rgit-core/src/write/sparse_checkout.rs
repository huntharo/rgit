//! Full-index sparse checkout. The journal records the desired projection
//! before changing files and survives until config, patterns and index agree.
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::time::SystemTime;

use crate::fsx::{Anchor, Kind};
use crate::inspection::{
    Stat, StoredEntry, encode_native_index_with_sparse, hash_bytes, validate_path,
};
use crate::store::{config::Config, glob, ignore::trim_line};
use crate::{Error, ObjectId, ObjectKind, Repository};

/// Deterministic work counters for sparse-checkout scaling regression tests.
#[cfg(test)]
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub(crate) struct SparsePerfCounters {
    pub(crate) sparse_dirs_kept: usize,
    pub(crate) sparse_dirs_expanded: usize,
    pub(crate) non_cone_wildcard_evals: usize,
    pub(crate) non_cone_parent_cache_hits: usize,
    pub(crate) fast_stat_removals: usize,
}

#[cfg(test)]
thread_local! {
    static SPARSE_PERF_COUNTERS: std::cell::Cell<Option<SparsePerfCounters>> =
        const { std::cell::Cell::new(None) };
}

/// Measure deterministic sparse-checkout work counts on the current thread.
#[cfg(test)]
pub(crate) fn measure_sparse_perf<T>(operation: impl FnOnce() -> T) -> (T, SparsePerfCounters) {
    struct Restore(Option<SparsePerfCounters>);
    impl Drop for Restore {
        fn drop(&mut self) {
            SPARSE_PERF_COUNTERS.set(self.0);
        }
    }
    let previous = SPARSE_PERF_COUNTERS.replace(Some(SparsePerfCounters::default()));
    let _restore = Restore(previous);
    let result = operation();
    let counts = SPARSE_PERF_COUNTERS.get().unwrap_or_default();
    (result, counts)
}

#[cfg(test)]
#[inline]
fn bump_sparse_perf(update: impl FnOnce(&mut SparsePerfCounters)) {
    if let Some(mut counts) = SPARSE_PERF_COUNTERS.get() {
        update(&mut counts);
        SPARSE_PERF_COUNTERS.set(Some(counts));
    }
}

#[cfg(not(test))]
#[inline]
fn bump_sparse_perf(_update: impl FnOnce(&mut SparsePerfCountersStub)) {}

#[cfg(not(test))]
struct SparsePerfCountersStub {
    sparse_dirs_kept: usize,
    sparse_dirs_expanded: usize,
    non_cone_wildcard_evals: usize,
    non_cone_parent_cache_hits: usize,
    fast_stat_removals: usize,
}

use super::branch::{WorkflowError, parents, preflight_path, read, sync_parent};
use super::switch::{Checkout, Leaf, check_attributes, check_content, validate_names};
use super::{LocalRepository, LockFile, failpoint};

const PATTERNS: &[u8] = b"info/sparse-checkout";
const JOURNAL: &[u8] = b"rgit-sparse-checkout";
const OPERATION: &[u8] = b"rgit-sparse-checkout-operation";
const INDEX: &[u8] = b"index";
const LIMIT: usize = 8 * 1024 * 1024;
const INDEX_LIMIT: usize = 512 * 1024 * 1024;
const ROOT_RULES: &[u8] = b"/*\n!/*/\n";

#[derive(Clone, Copy)]
pub enum SparseAction<'a> {
    Init(Option<bool>),
    Set(Option<bool>, &'a [Vec<u8>]),
    Add(&'a [Vec<u8>]),
    Reapply,
    Disable,
}

#[derive(Clone, Copy, Default)]
pub struct SparseOptions {
    pub sparse_index: Option<bool>,
    pub skip_checks: bool,
}

#[derive(Eq, PartialEq)]
struct Projection {
    enabled: bool,
    cone: bool,
    sparse: bool,
    bytes: Vec<u8>,
}

impl Projection {
    fn parse(bytes: &[u8]) -> Result<Self, Error> {
        let (flags, bytes) = bytes
            .split_at_checked(2)
            .ok_or(WorkflowError::Malformed("sparse checkout journal"))?;
        let (enabled, cone, sparse) = match flags {
            b"21" => (true, true, true),
            b"11" => (true, true, false),
            b"10" => (true, false, false),
            b"00" => (false, false, false),
            _ => return Err(WorkflowError::Malformed("sparse checkout journal flags").into()),
        };
        Ok(Self {
            enabled,
            cone,
            sparse,
            bytes: bytes.to_vec(),
        })
    }

    fn journal(&self) -> Vec<u8> {
        let flags = [
            b'0' + u8::from(self.enabled) + u8::from(self.sparse),
            b'0' + u8::from(self.cone),
        ];
        [&flags, self.bytes.as_slice()].concat()
    }

    fn matcher(&self, fold: bool) -> Result<Matcher<'_>, Error> {
        Ok(if !self.enabled {
            Matcher::All
        } else if self.cone {
            Matcher::Cone(Cone::parse(&self.bytes, fold)?)
        } else {
            let parsed: Vec<_> = lines(&self.bytes)
                .filter_map(|line| {
                    let line = trim_line(line);
                    if line.is_empty() || line.starts_with(b"#") {
                        return None;
                    }
                    let (pattern, include) = line
                        .strip_prefix(b"!")
                        .map_or((line, true), |pattern| (pattern, false));
                    Some((glob::Pattern::new(pattern), include))
                })
                .collect();
            Matcher::Rules(Box::new(CompiledRules::compile(parsed, fold)))
        })
    }
}

pub(super) struct SparseWorking<'a> {
    projection: Projection,
    fold: bool,
    _guard: crate::write::Advisory<'a>,
}

pub(super) type SparseIndexPlan = (Vec<u8>, BTreeMap<ObjectId, Vec<u8>>);
pub(super) fn install_sparse_trees(
    common: &Anchor,
    hash: rgit_kernel::oid::HashKind,
    trees: BTreeMap<ObjectId, Vec<u8>>,
) -> Result<(), Error> {
    if !trees.is_empty() {
        let mut installs = crate::write::object::WriteReader::default();
        for (id, data) in trees {
            let written = installs.install(common, hash, ObjectKind::Tree, &data)?;
            if written != id {
                return Err(WorkflowError::Malformed("sparse tree ID").into());
            }
        }
    }
    Ok(())
}
impl<'a> SparseWorking<'a> {
    pub(super) fn open(repo: &Repository, git: &'a Anchor) -> Result<Option<Self>, Error> {
        if git.lstat(JOURNAL)?.is_some() {
            return Err(Error::UnsupportedCapability(
                "pending sparse checkout; run sparse-checkout reapply",
            ));
        }
        if repo.config_bool("core.sparseCheckout")? != Some(true) {
            if repo.config_bool("index.sparse")? == Some(true) {
                return Err(Error::UnsupportedCapability(
                    "sparse index without an enabled sparse checkout",
                ));
            }
            return Ok(None);
        }
        let guard = crate::write::Advisory::acquire(git, OPERATION)?;
        if git.lstat(JOURNAL)?.is_some() {
            return Err(Error::UnsupportedCapability(
                "pending sparse checkout; run sparse-checkout reapply",
            ));
        }
        let bytes = read(git, PATTERNS, LIMIT)?.ok_or(Error::UnsupportedCapability(
            "missing sparse checkout patterns",
        ))?;
        let projection = Projection {
            enabled: true,
            cone: repo.sparse_checkout_cone()?,
            sparse: repo.config_bool("index.sparse")?.unwrap_or(false),
            bytes,
        };
        Ok(Some(Self {
            projection,
            fold: repo.inner.settings().ignore_case,
            _guard: guard,
        }))
    }

    pub(super) fn for_local(repo: &'a LocalRepository) -> Result<Option<Self>, Error> {
        Self::open(
            &Repository {
                inner: repo.store.clone(),
            },
            &repo.git,
        )
    }

    pub(super) fn is_sparse_index(&self) -> bool {
        self.projection.sparse
    }

    pub(super) fn rules(&self) -> Result<SparseMatcher<'_>, Error> {
        Ok(SparseMatcher {
            matcher: self.projection.matcher(self.fold)?,
            fold: self.fold,
            budget: glob::budget(),
            parent_cache: ParentCache::default(),
        })
    }

    /// Walk `commit_tree` directly into a sparse-index entry list and the
    /// subset of materialized (visible) target files, without reading out-of-cone
    /// subtrees from the ODB when those directories do not exist in `wt`.
    pub(super) fn walk_sparse_tree(
        &self,
        repo: &LocalRepository,
        reader: &mut crate::store::odb::ReadSession<&crate::store::odb::ObjectDatabase>,
        wt: &Anchor,
        tree_oid: rgit_kernel::oid::Oid,
        hash: rgit_kernel::oid::HashKind,
    ) -> Result<(super::switch::Tree, Vec<StoredEntry>), Error> {
        let Matcher::Cone(cone) = self.projection.matcher(self.fold)? else {
            return Err(Error::UnsupportedCapability(
                "sparse index requires cone mode",
            ));
        };
        let policy = crate::bomb_guard::BombGuardPolicy::from_store(&repo.store)?;
        let mut guard = crate::bomb_guard::DagTracker::new(policy, "sparse-checkout");
        let mut visible = super::switch::Tree::new();
        let mut entries = Vec::new();
        let mut budget = TreeBudget::default();
        let mut sync = BTreeSet::new();
        expand_sparse_dir_selectively(
            reader,
            wt,
            tree_oid,
            b"",
            Some(&cone),
            self.fold,
            hash,
            &mut entries,
            &mut budget,
            Some(&mut sync),
            Some(&mut guard),
        )?;
        super::switch::validate_names(
            repo,
            entries
                .iter()
                .map(|e| e.path.strip_suffix(b"/").unwrap_or(&e.path)),
        )?;
        repo.sync_checkout_objects(sync)?;
        for e in &mut entries {
            if e.mode != 0o040000 {
                let selected = cone.includes_path(&e.path, self.fold);
                e.skip_worktree = !selected && wt.lstat(&e.path)?.is_none();
                if selected {
                    visible.insert(
                        e.path.clone(),
                        Leaf {
                            mode: e.mode,
                            oid: e.id.oid(),
                        },
                    );
                }
            }
        }
        entries.sort_unstable_by(|a, b| (&a.path, a.stage).cmp(&(&b.path, b.stage)));
        Ok((visible, entries))
    }

    /// Encode `entries` (already including any preserved `0o040000` sparse
    /// directory entries) respecting `index.sparse`. Installs any newly-planned
    /// collapsed trees before returning the encoded index bytes (ADR-0003).
    pub(super) fn encode_stored_index(
        &self,
        repo: &LocalRepository,
        current: Option<&[u8]>,
        entries: Vec<StoredEntry>,
        records: &[rgit_kernel::resolve_undo::Record],
    ) -> Result<Vec<u8>, Error> {
        let version = repo.index_version(current)?;
        self.encode_stored_index_at(&repo.common, repo.hash(), version, entries, records)
    }

    pub(super) fn encode_stored_index_at(
        &self,
        common: &Anchor,
        hash: rgit_kernel::oid::HashKind,
        version: u8,
        entries: Vec<StoredEntry>,
        records: &[rgit_kernel::resolve_undo::Record],
    ) -> Result<Vec<u8>, Error> {
        let (bytes, trees) = self.plan_stored_index(hash, version, entries, records)?;
        install_sparse_trees(common, hash, trees)?;
        Ok(bytes)
    }
    pub(super) fn plan_stored_index(
        &self,
        hash: rgit_kernel::oid::HashKind,
        version: u8,
        entries: Vec<StoredEntry>,
        records: &[rgit_kernel::resolve_undo::Record],
    ) -> Result<SparseIndexPlan, Error> {
        if !self.projection.sparse
            || !records.is_empty()
            || entries.iter().any(|entry| entry.stage != 0)
        {
            let rows: Vec<_> = entries.iter().map(StoredEntry::kernel_entry).collect();
            return super::switch::encode_index_with(hash, version, &rows, records)
                .map(|bytes| (bytes, BTreeMap::new()));
        }
        let Matcher::Cone(cone) = self.projection.matcher(self.fold)? else {
            return Err(Error::UnsupportedCapability(
                "sparse index requires cone mode",
            ));
        };
        let mut trees = BTreeMap::new();
        let collapsed = collapse_entries_preserving(entries, &cone, self.fold, hash, &mut trees)?;
        // C Git reconstructs the cache tree when expanding a sparse index
        // without TREE. fsck expects that root and its subtrees to exist
        // even before a status refresh. Reuse collapsed directories by ID.
        let files: Vec<_> = collapsed
            .iter()
            .filter(|row| !row.intent_to_add)
            .map(|row| {
                (
                    row.path.strip_suffix(b"/").unwrap_or(&row.path),
                    row.mode,
                    row.id,
                )
            })
            .collect();
        trees.extend(Repository::plan_trees(hash, &files)?.objects);
        let rows: Vec<_> = collapsed.iter().map(StoredEntry::kernel_entry).collect();
        let mut bytes = encode_native_index_with_sparse(&rows, version.max(3), hash, true, &[])?;
        bytes.extend_from_slice(hash_bytes(hash, &bytes)?.as_slice());
        Ok((bytes, trees))
    }

    pub(super) fn stash_index(
        &self,
        repo: &LocalRepository,
        current: Option<&[u8]>,
        tree: &super::switch::Tree,
        skipped: &BTreeSet<Vec<u8>>,
    ) -> Result<Vec<u8>, Error> {
        let rows: Vec<StoredEntry> = tree
            .iter()
            .map(|(path, leaf)| {
                let mut row = super::switch::entry(path, *leaf);
                row.skip_worktree = skipped.contains(path);
                StoredEntry::from(row)
            })
            .collect();
        self.encode_stored_index(repo, current, rows, &[])
    }
}

pub(super) struct SparseMatcher<'a> {
    matcher: Matcher<'a>,
    fold: bool,
    budget: usize,
    parent_cache: ParentCache,
}

impl SparseMatcher<'_> {
    pub(super) fn includes(&mut self, path: &[u8]) -> Result<bool, Error> {
        self.matcher
            .includes_cached(path, self.fold, &mut self.budget, &mut self.parent_cache)
    }

    pub(super) fn visits_directory(&mut self, path: &[u8]) -> Result<bool, Error> {
        Ok(path.is_empty()
            || !matches!(&self.matcher, Matcher::Cone(_))
            || self.includes(&[path, b"/_"].concat())?)
    }
}

/// Non-cone sparse-checkout rules read from a repository blob for
/// `--filter=sparse:oid=<blob-ish>` object walks.
pub(crate) struct SparseFilterRules {
    projection: Projection,
}

impl SparseFilterRules {
    pub(crate) fn new(bytes: Vec<u8>) -> Self {
        Self {
            projection: Projection {
                enabled: true,
                cone: false,
                sparse: false,
                bytes,
            },
        }
    }

    pub(crate) fn matcher(&self) -> Result<SparseFilterMatcher<'_>, Error> {
        Ok(SparseFilterMatcher {
            matcher: self.projection.matcher(false)?,
        })
    }
}

pub(crate) struct SparseFilterMatcher<'a> {
    matcher: Matcher<'a>,
}

impl SparseFilterMatcher<'_> {
    /// Whether a blob at `path` (relative to the root tree) is selected.
    pub(crate) fn includes(&self, path: &[u8]) -> Result<bool, Error> {
        let mut budget = glob::budget();
        self.matcher.includes(path, false, &mut budget)
    }
}

#[derive(Default)]
pub(super) struct SparsePaths {
    pub(super) outside: BTreeSet<Vec<u8>>,
    pub(super) skipped: BTreeSet<Vec<u8>>,
}

impl SparsePaths {
    pub(super) fn classify<'a>(
        working: Option<&SparseWorking<'_>>,
        wt: &Anchor,
        paths: impl IntoIterator<Item = &'a Vec<u8>>,
    ) -> Result<Self, Error> {
        let mut result = Self::default();
        if let Some(working) = working {
            let mut rules = working.rules()?;
            let mut absent_dirs: HashSet<Vec<u8>> = HashSet::new();
            for path in paths {
                if rules.includes(path)? {
                    continue;
                }
                let present = if dir_known_absent(wt, path, &mut absent_dirs)? {
                    false
                } else {
                    crate::status::tracked_parents(wt, path, |_| Ok(()))?
                        && wt.lstat(path)?.is_some()
                };
                result.outside.insert(path.clone());
                if !present {
                    result.skipped.insert(path.clone());
                }
            }
        }
        Ok(result)
    }
}

impl Repository {
    pub fn sparse_checkout_cone(&self) -> Result<bool, Error> {
        Ok(!self.config_bool("core.sparseCheckout")?.unwrap_or(false)
            || self
                .config_bool("core.sparseCheckoutCone")?
                .unwrap_or(false))
    }

    pub fn sparse_checkout_list(&self) -> Result<Vec<Vec<u8>>, Error> {
        let git = self.git_dir_anchor()?;
        if git.lstat(JOURNAL)?.is_some() {
            return Err(Error::UnsupportedCapability(
                "pending sparse checkout; run sparse-checkout reapply",
            ));
        }
        if !self.config_bool("core.sparseCheckout")?.unwrap_or(false) {
            return Err(Error::UnsupportedCapability("this worktree is not sparse"));
        }
        let bytes = read(&git, PATTERNS, LIMIT)?
            .ok_or(WorkflowError::Malformed("sparse checkout patterns"))?;
        if self
            .config_bool("core.sparseCheckoutCone")?
            .unwrap_or(false)
        {
            let mut selected: Vec<_> = Cone::parse(&bytes, false)?.selected.into_iter().collect();
            selected.sort_unstable();
            return Ok(selected);
        }
        Ok(lines(&bytes)
            .filter(|line| !line.is_empty())
            .map(<[u8]>::to_vec)
            .collect())
    }

    pub fn sparse_check_rules(
        &self,
        mode: Option<bool>,
        rules: Option<&[Vec<u8>]>,
        paths: &[Vec<u8>],
    ) -> Result<Vec<usize>, Error> {
        let (cone, bytes) = if let Some(rules) = rules {
            let cone = mode.unwrap_or(true);
            (cone, new_patterns(cone, rules, b"")?)
        } else {
            let git = self.git_dir_anchor()?;
            if git.lstat(JOURNAL)?.is_some() {
                return Err(Error::UnsupportedCapability(
                    "pending sparse checkout; run sparse-checkout reapply",
                ));
            }
            let bytes = read(&git, PATTERNS, LIMIT)?
                .ok_or(WorkflowError::Malformed("sparse checkout patterns"))?;
            (mode.unwrap_or(self.sparse_checkout_cone()?), bytes)
        };
        let projection = Projection {
            enabled: true,
            cone,
            sparse: false,
            bytes,
        };
        let fold = self.inner.settings().ignore_case;
        let matcher = projection.matcher(fold)?;
        let mut budget = glob::budget();
        let mut parent_cache = ParentCache::default();
        let mut result = Vec::new();
        for (index, path) in paths.iter().enumerate() {
            let path = path.strip_suffix(b"/").unwrap_or(path);
            validate_path(path)?;
            if matcher.includes_cached(path, fold, &mut budget, &mut parent_cache)? {
                result.push(index);
            }
        }
        Ok(result)
    }

    pub fn sparse_checkout(&self, action: SparseAction<'_>) -> Result<(), Error> {
        self.sparse_checkout_with_options(action, SparseOptions::default())
    }

    pub fn sparse_checkout_with_options(
        &self,
        action: SparseAction<'_>,
        options: SparseOptions,
    ) -> Result<(), Error> {
        let _fsync = self.enter_fsync_policy()?;
        let repo = LocalRepository::from_store(crate::store::Repository::discover_transport(
            self.work_dir().ok_or(Error::UnsupportedCapability(
                "sparse checkout without a worktree",
            ))?,
        )?)?;
        repo.preflight()?;
        let wt = repo.wt.as_ref().ok_or(Error::UnsupportedCapability(
            "sparse checkout without a worktree",
        ))?;
        if self.config_bool("core.splitIndex")? == Some(true) {
            return Err(Error::UnsupportedCapability("split index"));
        }
        let index_snapshot = super::index::read_index_bytes(&repo.git)?;
        let index_modified = index_snapshot.as_ref().map(|(_, modified)| *modified);
        let index_bytes = index_snapshot.map(|(bytes, _)| bytes);
        let patterns = read(&repo.git, PATTERNS, LIMIT)?;
        let pending = read(&repo.git, JOURNAL, LIMIT + 2)?;
        let enabled = self.config_bool("core.sparseCheckout")?.unwrap_or(false);
        let cone = self.sparse_checkout_cone()?;
        if options.sparse_index == Some(true)
            && !match action {
                SparseAction::Init(mode) | SparseAction::Set(mode, _) => mode.unwrap_or(cone),
                SparseAction::Add(_) | SparseAction::Reapply | SparseAction::Disable => cone,
            }
        {
            return Err(Error::UnsupportedCapability(
                "sparse index requires cone mode",
            ));
        }
        let sparse = self.config_bool("index.sparse")?.unwrap_or(false);
        let projection = if let Some(bytes) = &pending {
            if !matches!(action, SparseAction::Reapply) {
                return Err(Error::UnsupportedCapability(
                    "pending sparse checkout; run sparse-checkout reapply",
                ));
            }
            Projection::parse(bytes)?
        } else {
            plan_projection(
                action,
                enabled,
                cone,
                patterns.as_deref(),
                options.sparse_index.unwrap_or(sparse),
            )?
        };
        let worktree_config = repo.store.format().worktree_config;
        let upgrade = !worktree_config && projection.enabled;
        let common_config = if upgrade {
            let bytes = read(&repo.common, b"config", LIMIT)?;
            let config = Config::parse(bytes.clone().unwrap_or_default())?;
            if config.get(b"core", None, b"worktree").is_some()
                || config.boolean(b"core", b"bare")? == Some(true)
            {
                return Err(Error::UnsupportedCapability(
                    "sparse worktree config migration with core.worktree or core.bare",
                ));
            }
            let mut updated = config.raw().to_vec();
            if !updated.is_empty() && !updated.ends_with(b"\n") {
                updated.push(b'\n');
            }
            updated.extend_from_slice(b"[extensions]\n\tworktreeConfig = true\n");
            if updated.len() > LIMIT {
                return Err(WorkflowError::Limit("sparse checkout config bytes").into());
            }
            Some((bytes, updated))
        } else {
            None
        };
        let (config_root, config_name) = if worktree_config || upgrade {
            (&repo.git, b"config.worktree".as_slice())
        } else {
            (&repo.common, b"config".as_slice())
        };
        let config_bytes = read(config_root, config_name, LIMIT)?;
        let config = Config::parse(config_bytes.clone().unwrap_or_default())?;
        let fold = repo.store.settings().ignore_case;
        let matcher = projection.matcher(fold)?;
        let mut match_budget = glob::budget();
        let mut parent_cache = ParentCache::default();
        let db = repo.store.object_database()?;
        let mut reader = crate::store::odb::ReadSession::new(&db);
        let raw_entries = if let Some(bytes) = &index_bytes {
            let raw = crate::inspection::decode_index(
                bytes,
                self.object_hash(),
                index_modified.unwrap_or(SystemTime::UNIX_EPOCH),
                Some(&repo.git),
            )?;
            // In non-cone mode (or Disable), expand any sparse directory entries
            // up front so every file path can be tested against arbitrary globs.
            if !projection.cone && raw.entries.iter().any(|entry| entry.mode == 0o040000) {
                crate::inspection::expand_sparse_index(raw, &db)?.entries
            } else {
                raw.entries
            }
        } else {
            Vec::new()
        };
        if projection.cone
            && !options.skip_checks
            && let SparseAction::Set(_, names) | SparseAction::Add(names) = action
        {
            for name in names {
                let name = name.strip_suffix(b"/").unwrap_or(name);
                if name.is_empty() || name == b"." {
                    continue;
                }
                let position = raw_entries.partition_point(|entry| entry.path.as_slice() < name);
                if raw_entries
                    .get(position)
                    .is_some_and(|entry| entry.path.as_slice() == name && entry.mode != 0o040000)
                {
                    return Err(Error::UnsupportedCapability(
                        "cone selection names an indexed file",
                    ));
                }
                // If `name` lies inside a collapsed sparse directory, probe only
                // that single tree path instead of expanding the whole index.
                for ancestor in parents(name) {
                    let dir_key = [ancestor, b"/"].concat();
                    let pos = raw_entries
                        .partition_point(|entry| entry.path.as_slice() < dir_key.as_slice());
                    if let Some(entry) = raw_entries.get(pos)
                        && entry.mode == 0o040000
                        && entry.path == dir_key
                    {
                        let rel = &name[ancestor.len() + 1..];
                        if sparse_tree_names_file(
                            &mut reader,
                            entry.id.oid(),
                            self.object_hash(),
                            rel,
                        )? {
                            return Err(Error::UnsupportedCapability(
                                "cone selection names an indexed file",
                            ));
                        }
                        break;
                    }
                }
            }
        }
        let mut entries = Vec::with_capacity(raw_entries.len());
        let mut source = BTreeMap::new();
        let mut target = BTreeMap::new();
        let mut paths = BTreeSet::new();
        let mut prune = BTreeMap::new();
        let mut indexed_attributes = BTreeMap::new();
        let mut absent_dirs: HashSet<Vec<u8>> = HashSet::new();
        let trust_mode = self.config_bool("core.fileMode")?.unwrap_or(!cfg!(windows));
        let mut index_changed = false;
        let failpoints_on = super::object::failpoint_active();
        let mut dirs = (!failpoints_on).then(|| crate::status::DirCache::new(wt));
        // On non-macOS, clean worktree removals whose non-racy index stat
        // matches disk (and with no conversion/filter/attributes active) do not
        // need to open, read, and hash every file before unlinking it. macOS
        // retains full content/APFS verification per ADR-0010.
        let fast_stat_policy = if cfg!(not(target_os = "macos"))
            && !failpoints_on
            && pending.is_none()
            && let Some(modified) = index_modified
            && self
                .config_value("core.autocrlf")
                .is_none_or(|v| v.eq_ignore_ascii_case(b"false"))
            && self.config_value("core.attributesfile").is_none()
            && !self
                .inner
                .config()
                .entries()
                .iter()
                .any(|e| e.section.eq_ignore_ascii_case(b"filter"))
            && !self.inner.worktree_config().is_some_and(|c| {
                c.entries()
                    .iter()
                    .any(|e| e.section.eq_ignore_ascii_case(b"filter"))
            })
            && wt.lstat(b".gitattributes")?.is_none()
            && repo.common.lstat(b"info/attributes")?.is_none()
        {
            Some(crate::status::StatPolicy::read_with_modes(
                self,
                modified,
                trust_mode,
                repo.store.settings().symlinks,
            )?)
        } else {
            None
        };
        let mut fast_removals: Vec<(Vec<u8>, crate::fsx::Meta, Leaf)> = Vec::new();

        let mut process_leaf = |entry: &mut StoredEntry,
                                matcher: &Matcher<'_>,
                                match_budget: &mut usize,
                                parent_cache: &mut ParentCache,
                                reader: &mut crate::store::odb::ReadSession<
            &crate::store::odb::ObjectDatabase,
        >,
                                dirs: &mut Option<crate::status::DirCache<'_>>,
                                index_changed: &mut bool|
         -> Result<(), Error> {
            if entry.stage != 0 {
                return Err(WorkflowError::Unmerged(entry.path.clone()).into());
            }
            if entry.mode == 0o160000 || entry.intent_to_add {
                return Ok(());
            }
            let leaf = Leaf {
                oid: entry.id.oid(),
                mode: entry.mode,
            };
            if entry.path.rsplit(|&byte| byte == b'/').next() == Some(b".gitattributes") {
                indexed_attributes.insert(entry.path.clone(), leaf);
            }
            let skip = !matcher.includes_cached(&entry.path, fold, match_budget, parent_cache)?;
            let was_skipped = entry.skip_worktree;
            if skip || was_skipped {
                let meta = if skip && dir_known_absent(wt, &entry.path, &mut absent_dirs)? {
                    None
                } else {
                    lstat_cached(wt, dirs.as_mut(), &entry.path)?
                };
                let present = meta.is_some();
                // A skipped regular file recreated by the user has no
                // refreshed index stat. Admit it without replacing its bytes.
                // A later reapply can prune it after an index refresh.
                if pending.is_none()
                    && was_skipped
                    && matches!(action, SparseAction::Reapply | SparseAction::Disable)
                    && matches!(entry.mode, 0o100644 | 0o100755)
                    && meta.is_some_and(|m| matches!(m.kind, Kind::File { .. }))
                {
                    entry.stat = Default::default();
                    entry.skip_worktree = false;
                    *index_changed = true;
                    return Ok(());
                }
                if skip && present {
                    let fast_clean = if let (Some(policy), Some(m)) = (&fast_stat_policy, meta)
                        && matches!(entry.mode, 0o100644 | 0o100755)
                        && !entry.assume_valid
                        && indexed_attributes.is_empty()
                    {
                        let entry_ref = crate::store::index::EntryRef {
                            path: &entry.path,
                            mode: entry.mode,
                            id: entry.id,
                            stage: entry.stage,
                            assume_valid: entry.assume_valid,
                            skip_worktree: entry.skip_worktree,
                            intent_to_add: entry.intent_to_add,
                            stat: entry.stat,
                        };
                        policy.unchanged(&entry_ref, &m)
                    } else {
                        false
                    };
                    if fast_clean && let Some(m) = meta {
                        fast_removals.push((entry.path.clone(), m, leaf));
                    } else {
                        source.insert(entry.path.clone(), leaf);
                    }
                    paths.insert(entry.path.clone());
                    // Each listed directory already has every ancestor in
                    // the set. Siblings need just one lookup, even at depth.
                    for parent in parents(&entry.path).rev() {
                        if prune.contains_key(parent) {
                            break;
                        }
                        let meta = lstat_cached(wt, dirs.as_mut(), parent)?
                            .ok_or_else(|| WorkflowError::ChangedPath(parent.to_vec()))?;
                        prune.insert(parent.to_vec(), meta.id);
                    }
                } else if !skip && !present {
                    target.insert(entry.path.clone(), leaf);
                    paths.insert(entry.path.clone());
                } else if !skip && !check_content(wt, &entry.path, leaf, reader, trust_mode)? {
                    return Err(WorkflowError::ChangedPath(entry.path.clone()).into());
                }
                if skip != was_skipped {
                    entry.stat = Default::default();
                    entry.skip_worktree = skip;
                    *index_changed = true;
                }
            }
            Ok(())
        };

        let mut tree_budget = TreeBudget::default();
        for mut entry in raw_entries {
            if entry.stage != 0 {
                return Err(WorkflowError::Unmerged(entry.path.clone()).into());
            }
            if entry.mode == 0o040000 {
                let dir = entry
                    .path
                    .strip_suffix(b"/")
                    .ok_or(WorkflowError::Malformed("sparse directory path"))?;
                if let Matcher::Cone(cone) = &matcher
                    && projection.sparse
                    && pending.is_none()
                    && cone.dir_state(dir, fold) == ConeDir::Outside
                    && lstat_cached(wt, dirs.as_mut(), dir)?.is_none()
                {
                    // Untouched sparse directory remains completely outside the
                    // cone and absent on disk: preserve verbatim with zero ODB reads.
                    bump_sparse_perf(|c| c.sparse_dirs_kept += 1);
                    entries.push(entry);
                    continue;
                }
                bump_sparse_perf(|c| c.sparse_dirs_expanded += 1);
                let mut expanded = Vec::new();
                let keep_sparse_sub = if let Matcher::Cone(cone) = &matcher
                    && projection.sparse
                    && pending.is_none()
                {
                    Some(cone)
                } else {
                    None
                };
                let policy = crate::bomb_guard::BombGuardPolicy::for_repo(self)?;
                let mut dag_guard = crate::bomb_guard::DagTracker::new(policy, "sparse-checkout");
                expand_sparse_dir_selectively(
                    &mut reader,
                    wt,
                    entry.id.oid(),
                    dir,
                    keep_sparse_sub,
                    fold,
                    self.object_hash(),
                    &mut expanded,
                    &mut tree_budget,
                    None,
                    Some(&mut dag_guard),
                )?;
                expanded.sort_unstable_by(|a, b| (&a.path, a.stage).cmp(&(&b.path, b.stage)));
                for mut child in expanded {
                    if child.mode == 0o040000 {
                        entries.push(child);
                    } else {
                        process_leaf(
                            &mut child,
                            &matcher,
                            &mut match_budget,
                            &mut parent_cache,
                            &mut reader,
                            &mut dirs,
                            &mut index_changed,
                        )?;
                        entries.push(child);
                    }
                }
                index_changed = true;
                continue;
            }
            process_leaf(
                &mut entry,
                &matcher,
                &mut match_budget,
                &mut parent_cache,
                &mut reader,
                &mut dirs,
                &mut index_changed,
            )?;
            entries.push(entry);
        }
        let mut has_worktree_subdir_attributes = false;
        if !fast_removals.is_empty() && indexed_attributes.is_empty() {
            let mut attr_path = Vec::new();
            for dir in prune.keys() {
                attr_path.clear();
                attr_path.extend_from_slice(dir);
                attr_path.extend_from_slice(b"/.gitattributes");
                if lstat_cached(wt, dirs.as_mut(), &attr_path)?.is_some() {
                    has_worktree_subdir_attributes = true;
                    break;
                }
            }
        }
        drop(dirs);
        // If any indexed or untracked worktree `.gitattributes` was discovered,
        // fall back to full content and attribute verification for all removals.
        if (!indexed_attributes.is_empty() || has_worktree_subdir_attributes)
            && !fast_removals.is_empty()
        {
            for (path, _, leaf) in fast_removals.drain(..) {
                source.insert(path, leaf);
            }
        }
        if !fast_removals.is_empty() {
            let count = fast_removals.len();
            bump_sparse_perf(|c| c.fast_stat_removals += count);
        }
        validate_names(
            &repo,
            entries
                .iter()
                .map(|entry| entry.path.strip_suffix(b"/").unwrap_or(&entry.path)),
        )?;

        // An attribute file outside the projection may be absent from the
        // worktree while still governing indexed content.
        indexed_attributes.retain(|path, _| !target.contains_key(path));
        if !indexed_attributes.is_empty() {
            check_attributes(&repo, None, &indexed_attributes, &paths, (&db, None))?;
        }
        // Projection changes are a checkout of a known delta. Reuse the
        // batched, pack-ordered verifier for large pure-local projections.
        // It retains the live worktree preimage checks at every barrier.
        let checkout = Checkout::sparse_projection(&repo, wt, &source, &target, &paths, &db)?;
        let config_output = projection_config(&config, &projection, sparse)?;
        if config_output.len() > LIMIT {
            return Err(WorkflowError::Limit("sparse checkout config bytes").into());
        }
        let mut trees = BTreeMap::new();
        let version = self.index_write_version(index_bytes.as_deref())?;
        // When no index file exists yet (e.g. immediately after `clone --no-checkout`),
        // leave `.git/index` absent so the subsequent `checkout HEAD` / `checkout <branch>`
        // materializes the full initial projection, matching C Git.
        let index_output = if index_bytes.is_none() {
            None
        } else if projection.sparse {
            let Matcher::Cone(cone) = &matcher else {
                return Err(Error::UnsupportedCapability(
                    "sparse index requires cone mode",
                ));
            };
            let collapsed =
                collapse_entries_preserving(entries, cone, fold, self.object_hash(), &mut trees)?;
            let rows: Vec<_> = collapsed.iter().map(StoredEntry::kernel_entry).collect();
            let mut bytes = encode_native_index_with_sparse(
                &rows,
                version.max(3),
                self.object_hash(),
                true,
                &[],
            )?;
            bytes.extend_from_slice(hash_bytes(self.object_hash(), &bytes)?.as_slice());
            Some(bytes)
        } else if index_changed
            || sparse
            || pending.is_some()
            || matches!(action, SparseAction::Disable)
        {
            let rows: Vec<_> = entries.iter().map(StoredEntry::kernel_entry).collect();
            Some(super::switch::encode_index(
                self.object_hash(),
                version,
                &rows,
            )?)
        } else {
            None
        };
        let index_output = index_output.filter(|bytes| index_bytes.as_ref() != Some(bytes));

        preflight_path(&repo.git, PATTERNS)?;
        preflight_path(&repo.git, JOURNAL)?;
        preflight_path(&repo.git, INDEX)?;
        preflight_path(config_root, config_name)?;
        if upgrade {
            preflight_path(&repo.common, b"config")?;
        }
        let operation = crate::write::Advisory::acquire(&repo.git, OPERATION)?;
        let mut common_config_lock = if let Some((_, updated)) = &common_config {
            let mut lock = LockFile::acquire_at(
                &repo.common,
                b"config",
                crate::fsx::FsyncComponent::Reference,
            )?;
            lock.write_all(updated)?;
            lock.sync_content()?;
            Some(lock)
        } else {
            None
        };
        let mut config_lock = LockFile::acquire_at(
            config_root,
            config_name,
            crate::fsx::FsyncComponent::Reference,
        )?;
        let mut index_lock =
            LockFile::acquire_at(&repo.git, INDEX, crate::fsx::FsyncComponent::Index)?;
        if repo.git.mkdir(b"info")? {
            repo.git
                .sync_component(crate::fsx::FsyncComponent::Reference)?;
        }
        let mut pattern_lock =
            LockFile::acquire_at(&repo.git, PATTERNS, crate::fsx::FsyncComponent::Reference)?;
        let confirm = || {
            if let Some((previous, _)) = &common_config
                && read(&repo.common, b"config", LIMIT)? != *previous
            {
                return Err(WorkflowError::Conflict(b"config".to_vec()).into());
            }
            if read(config_root, config_name, LIMIT)? != config_bytes
                || read(&repo.git, PATTERNS, LIMIT)? != patterns
                || read(&repo.git, JOURNAL, LIMIT + 2)? != pending
                || read(&repo.git, INDEX, INDEX_LIMIT)? != index_bytes
            {
                return Err(WorkflowError::Conflict(PATTERNS.to_vec()).into());
            }
            Ok::<_, Error>(())
        };
        confirm()?;
        if config_output.as_slice() != config.raw() {
            config_lock.write_all(&config_output)?;
            config_lock.sync_content()?;
        }
        let pattern_changed = patterns.as_deref() != Some(projection.bytes.as_slice());
        if pattern_changed {
            pattern_lock.write_all(&projection.bytes)?;
            pattern_lock.sync_content()?;
        }
        if let Some(bytes) = &index_output {
            index_lock.write_all(bytes)?;
            index_lock.sync_content()?;
        }
        failpoint("sparse-checkout.prepared")?;
        confirm()?;
        checkout.confirm(wt)?;
        confirm_fast_removals(wt, &fast_removals)?;
        if !trees.is_empty() {
            let mut packed_trees = Vec::new();
            for &id in trees.keys() {
                if reader.is_packed(id.oid())? {
                    packed_trees.push(id);
                }
            }
            for id in packed_trees {
                trees.remove(&id);
            }
        }
        self.install_prepared(
            &repo.common,
            trees
                .iter()
                .map(|(&id, data)| (id, ObjectKind::Tree, data.as_slice())),
        )?;
        if pending.is_none() {
            let mut journal =
                LockFile::private(&repo.git, JOURNAL, crate::fsx::FsyncComponent::Index)?;
            journal.write_all(&projection.journal())?;
            journal.commit()?;
        }
        let journal_meta = repo
            .git
            .lstat(JOURNAL)?
            .ok_or(WorkflowError::Malformed("missing sparse checkout journal"))?;
        operation.confirm_ownership()?;
        if let Some(lock) = &common_config_lock {
            lock.confirm_ownership()?;
        }
        config_lock.confirm_ownership()?;
        index_lock.confirm_ownership()?;
        pattern_lock.confirm_ownership()?;
        let effects = || {
            failpoint("sparse-checkout.journaled")?;
            checkout.apply(wt, None)?;
            apply_fast_removals(wt, &fast_removals)?;
            let mut prune_dirs =
                (cfg!(unix) && !failpoints_on).then(|| crate::status::DirCache::new(wt));
            for (path, expected) in prune.iter().rev() {
                let meta = lstat_cached(wt, prune_dirs.as_mut(), path)?;
                if let Some(meta) = meta
                    && meta.kind == Kind::Dir
                    && meta.id == *expected
                {
                    match wt.rmdir(path) {
                        Ok(()) => sync_parent(wt, path, crate::fsx::FsyncComponent::Worktree)?,
                        Err(Error::Io(error))
                            if matches!(
                                error.kind(),
                                std::io::ErrorKind::NotFound
                                    | std::io::ErrorKind::DirectoryNotEmpty
                            ) => {}
                        Err(error) => return Err(error),
                    }
                }
            }
            failpoint("sparse-checkout.worktree")?;
            operation.confirm_ownership()?;
            config_lock.confirm_ownership()?;
            index_lock.confirm_ownership()?;
            pattern_lock.confirm_ownership()?;
            if pattern_changed {
                pattern_lock.publish_synced()?;
            }
            failpoint("sparse-checkout.patterns")?;
            if config_output.as_slice() != config.raw() {
                config_lock.publish_synced()?;
            }
            if let Some(lock) = common_config_lock.take() {
                lock.publish_synced()?;
            }
            failpoint("sparse-checkout.config")?;
            if index_output.is_some() {
                index_lock.publish_synced()?;
            }
            failpoint("sparse-checkout.index")?;
            operation.confirm_ownership()?;
            if repo.git.lstat(JOURNAL)? != Some(journal_meta) {
                return Err(WorkflowError::Conflict(JOURNAL.to_vec()).into());
            }
            repo.git.unlink(JOURNAL)?;
            repo.git.sync_component(crate::fsx::FsyncComponent::Index)
        };
        effects().map_err(|source| {
            WorkflowError::Interrupted {
                stage: "sparse checkout journal published; run sparse-checkout reapply to recover",
                source,
            }
            .into()
        })
    }
}

fn lstat_cached(
    wt: &Anchor,
    dirs: Option<&mut crate::status::DirCache<'_>>,
    path: &[u8],
) -> Result<Option<crate::fsx::Meta>, Error> {
    if let Some(cache) = dirs {
        match cache.lstat(path) {
            Ok(meta) => return Ok(meta),
            Err(_) => return wt.lstat(path),
        }
    }
    wt.lstat(path)
}

fn confirm_fast_removals(
    wt: &Anchor,
    removals: &[(Vec<u8>, crate::fsx::Meta, Leaf)],
) -> Result<(), Error> {
    if removals.is_empty() {
        return Ok(());
    }
    let check_slice = |slice: &[(Vec<u8>, crate::fsx::Meta, Leaf)]| -> Result<(), Error> {
        let mut dirs = crate::status::DirCache::new(wt);
        for (path, expected, _) in slice {
            if lstat_cached(wt, Some(&mut dirs), path)? != Some(*expected) {
                return Err(WorkflowError::ChangedPath(path.clone()).into());
            }
        }
        Ok(())
    };
    let workers = if removals.len() >= 512 {
        std::thread::available_parallelism().map_or(1, |n| n.get().clamp(1, 8))
    } else {
        1
    };
    if workers <= 1 {
        return check_slice(removals);
    }
    let io = crate::fsx::current_io_scope();
    let chunk_size = removals.len().div_ceil(workers);
    std::thread::scope(|scope| {
        let mut handles = Vec::with_capacity(workers);
        for chunk in removals.chunks(chunk_size) {
            let io = io.clone();
            handles.push(std::thread::Builder::new().spawn_scoped(scope, move || {
                let _guard = crate::fsx::enter_io_scope(io);
                check_slice(chunk)
            })?);
        }
        for handle in handles {
            handle.join().map_err(|_| {
                Error::UnsupportedCapability("sparse removal confirm worker panicked")
            })??;
        }
        Ok(())
    })
}

fn dir_of(path: &[u8]) -> &[u8] {
    match path.iter().rposition(|&b| b == b'/') {
        Some(slash) => &path[..slash],
        None => b"",
    }
}

fn apply_fast_removals(
    wt: &Anchor,
    removals: &[(Vec<u8>, crate::fsx::Meta, Leaf)],
) -> Result<(), Error> {
    if removals.is_empty() {
        return Ok(());
    }
    let unlink_slice = |slice: &[(Vec<u8>, crate::fsx::Meta, Leaf)]| -> Result<(), Error> {
        let mut dirs = crate::status::DirCache::new(wt);
        for (path, _, _) in slice {
            #[cfg(unix)]
            let result = match path.iter().rposition(|&b| b == b'/') {
                Some(slash) => match dirs.get(&path[..slash]) {
                    Ok(parent) => parent.unlink(&path[slash + 1..]),
                    Err(Error::UnsupportedCapability("directory cache depth")) => wt.unlink(path),
                    Err(error) => Err(error),
                },
                None => wt.unlink(path),
            };
            #[cfg(not(unix))]
            let result = {
                let _ = &mut dirs;
                wt.unlink(path)
            };
            match result {
                Ok(()) => {}
                Err(Error::Io(error)) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => return Err(error),
            }
        }
        Ok(())
    };
    let workers = if removals.len() >= 512 {
        std::thread::available_parallelism().map_or(1, |n| n.get().clamp(1, 4))
    } else {
        1
    };
    if workers <= 1 {
        unlink_slice(removals)?;
    } else {
        // Partition on parent directory boundaries so concurrent workers never
        // contend on the same kernel directory inode mutex.
        let target = removals.len().div_ceil(workers);
        let mut slices = Vec::with_capacity(workers);
        let mut start = 0;
        while start < removals.len() {
            let mut end = (start + target).min(removals.len());
            if end < removals.len() {
                let boundary_dir = dir_of(&removals[end - 1].0);
                while end < removals.len() && dir_of(&removals[end].0) == boundary_dir {
                    end += 1;
                }
            }
            slices.push(&removals[start..end]);
            start = end;
        }
        let io = crate::fsx::current_io_scope();
        std::thread::scope(|scope| {
            let mut handles = Vec::with_capacity(slices.len());
            for slice in slices {
                let io = io.clone();
                handles.push(std::thread::Builder::new().spawn_scoped(scope, move || {
                    let _guard = crate::fsx::enter_io_scope(io);
                    unlink_slice(slice)
                })?);
            }
            for handle in handles {
                handle.join().map_err(|_| {
                    Error::UnsupportedCapability("sparse removal unlink worker panicked")
                })??;
            }
            Ok::<_, Error>(())
        })?;
    }
    if crate::fsx::current_fsync_policy().should_sync(crate::fsx::FsyncComponent::Worktree) {
        let mut last_dir: Option<&[u8]> = None;
        for (path, _, _) in removals {
            let dir = dir_of(path);
            if last_dir != Some(dir) {
                sync_parent(wt, path, crate::fsx::FsyncComponent::Worktree)?;
                last_dir = Some(dir);
            }
        }
    }
    Ok(())
}

fn dir_known_absent(
    wt: &Anchor,
    path: &[u8],
    absent_dirs: &mut HashSet<Vec<u8>>,
) -> Result<bool, Error> {
    let mut top = None;
    for dir in parents(path) {
        if absent_dirs.contains(dir) {
            return Ok(true);
        }
        top.get_or_insert(dir);
    }
    if let Some(dir) = top
        && wt.lstat(dir)?.is_none()
    {
        absent_dirs.insert(dir.to_vec());
        return Ok(true);
    }
    Ok(false)
}

fn sparse_tree_names_file(
    reader: &mut crate::store::odb::ReadSession<&crate::store::odb::ObjectDatabase>,
    mut tree_oid: rgit_kernel::oid::Oid,
    hash: rgit_kernel::oid::HashKind,
    rel: &[u8],
) -> Result<bool, Error> {
    let mut parts = rel.split(|&b| b == b'/').peekable();
    while let Some(part) = parts.next() {
        let obj = reader.read(tree_oid)?;
        if obj.kind != rgit_kernel::oid::ObjectKind::Tree {
            return Ok(false);
        }
        let entries = crate::inspection::decode_tree(&obj.data, hash)?;
        let Some(found) = entries.into_iter().find(|entry| entry.name == part) else {
            return Ok(false);
        };
        if parts.peek().is_none() {
            return Ok(found.mode != rgit_kernel::tree::TreeMode::Tree);
        }
        if found.mode != rgit_kernel::tree::TreeMode::Tree {
            return Ok(false);
        }
        tree_oid = found.oid;
    }
    Ok(false)
}

#[derive(Default)]
struct TreeBudget {
    entries: usize,
    bytes: usize,
}
impl TreeBudget {
    fn charge(&mut self, len: usize) -> Result<(), Error> {
        self.entries += 1;
        self.bytes = self.bytes.saturating_add(len);
        if len > 4096 || self.entries > 1_000_000 || self.bytes > 128 * 1024 * 1024 {
            return Err(WorkflowError::Limit("sparse index expansion").into());
        }
        Ok(())
    }
}
#[allow(clippy::too_many_arguments)]
fn expand_sparse_dir_selectively(
    reader: &mut crate::store::odb::ReadSession<&crate::store::odb::ObjectDatabase>,
    wt: &Anchor,
    tree_oid: rgit_kernel::oid::Oid,
    prefix: &[u8],
    keep_sparse: Option<&Cone>,
    fold: bool,
    hash: rgit_kernel::oid::HashKind,
    out: &mut Vec<StoredEntry>,
    budget: &mut TreeBudget,
    mut sync: Option<&mut BTreeSet<rgit_kernel::oid::Oid>>,
    mut guard: Option<&mut crate::bomb_guard::DagTracker>,
) -> Result<(), Error> {
    let root_id = ObjectId::from(tree_oid);
    let mut pending = vec![(tree_oid, prefix.to_vec())];
    while let Some((tree_oid, prefix)) = pending.pop() {
        if let Some(ids) = sync.as_deref_mut()
            && reader.may_be_loose(tree_oid)
        {
            ids.insert(tree_oid);
        }
        let obj = reader.read(tree_oid)?;
        if obj.kind != rgit_kernel::oid::ObjectKind::Tree {
            return Err(Error::UnexpectedKind {
                expected: ObjectKind::Tree,
                actual: obj.kind.into(),
            });
        }
        for row in crate::inspection::decode_tree(&obj.data, hash)? {
            let path = if prefix.is_empty() {
                row.name.to_vec()
            } else {
                [prefix.as_slice(), b"/", row.name].concat()
            };
            if let Some(dag) = guard.as_deref_mut() {
                dag.charge_entries(1)?;
            }
            budget
                .charge(path.len() + usize::from(row.mode == rgit_kernel::tree::TreeMode::Tree))?;
            validate_path(&path)?;
            if row.mode == rgit_kernel::tree::TreeMode::Tree {
                if let Some(cone) = keep_sparse
                    && cone.dir_state(&path, fold) == ConeDir::Outside
                    && wt.lstat(&path)?.is_none()
                {
                    if let Some(ids) = sync.as_deref_mut()
                        && reader.may_be_loose(row.oid)
                    {
                        ids.insert(row.oid);
                    }
                    let mut dir_path = path;
                    dir_path.push(b'/');
                    out.push(StoredEntry {
                        path: dir_path,
                        id: row.oid.into(),
                        mode: 0o040000,
                        stage: 0,
                        assume_valid: false,
                        skip_worktree: true,
                        intent_to_add: false,
                        stat: Stat::default(),
                    });
                } else {
                    if let Some(dag) = guard.as_deref_mut() {
                        dag.on_tree_edge(root_id, row.oid.into(), hash, &mut |id| {
                            let child_obj = reader.read(id.oid())?;
                            if child_obj.kind != rgit_kernel::oid::ObjectKind::Tree {
                                return Err(Error::UnexpectedKind {
                                    expected: ObjectKind::Tree,
                                    actual: child_obj.kind.into(),
                                });
                            }
                            Ok(child_obj.data)
                        })?;
                    }
                    pending.push((row.oid, path));
                }
            } else {
                let mode = match row.mode {
                    rgit_kernel::tree::TreeMode::File => 0o100644,
                    rgit_kernel::tree::TreeMode::Executable => 0o100755,
                    rgit_kernel::tree::TreeMode::Symlink => 0o120000,
                    rgit_kernel::tree::TreeMode::Gitlink => 0o160000,
                    rgit_kernel::tree::TreeMode::Tree => 0o040000,
                };
                out.push(StoredEntry {
                    path,
                    id: row.oid.into(),
                    mode,
                    stage: 0,
                    assume_valid: false,
                    skip_worktree: true,
                    intent_to_add: false,
                    stat: Stat::default(),
                });
            }
        }
    }
    Ok(())
}

/// Collapse outside-cone entries into `0o040000` sparse directory entries,
/// preserving already-collapsed sparse directory entries verbatim without
/// re-reading or re-hashing their subtrees.
fn collapse_entries_preserving(
    entries: Vec<StoredEntry>,
    cone: &Cone,
    fold: bool,
    hash: rgit_kernel::oid::HashKind,
    trees: &mut BTreeMap<ObjectId, Vec<u8>>,
) -> Result<Vec<StoredEntry>, Error> {
    let mut collapsed = Vec::with_capacity(entries.len());
    let mut to_plan: Vec<(usize, Vec<u8>, Vec<StoredEntry>)> = Vec::new();
    let mut entries = entries.into_iter().peekable();
    while let Some(entry) = entries.next() {
        let raw_path = entry.path.strip_suffix(b"/").unwrap_or(&entry.path);
        let lower;
        let path = if fold {
            lower = raw_path.to_ascii_lowercase();
            lower.as_slice()
        } else {
            raw_path
        };
        let mut outside = None;
        for ancestor in parents(path) {
            if cone.selected.contains(ancestor) {
                break;
            }
            if !cone.parents.contains(ancestor) {
                let len = ancestor.len() + 1;
                outside = Some(entry.path[..len].to_vec());
                break;
            }
        }
        // An existing sparse directory entry at the cone boundary (or an
        // in-cone entry): keep verbatim!
        let Some(directory) = outside else {
            collapsed.push(entry);
            continue;
        };
        // If this single entry is ALREADY the exact collapsed directory, keep verbatim!
        if entry.mode == 0o040000
            && entry.path == directory
            && !entries
                .peek()
                .is_some_and(|next| next.path.starts_with(&directory))
        {
            collapsed.push(entry);
            continue;
        }
        let mut group = vec![entry];
        while entries
            .peek()
            .is_some_and(|entry| entry.path.starts_with(&directory))
        {
            if let Some(entry) = entries.next() {
                group.push(entry);
            }
        }
        if group.iter().any(|entry| {
            !entry.skip_worktree || entry.stage != 0 || entry.assume_valid || entry.intent_to_add
        }) {
            collapsed.extend(group);
            continue;
        }
        // Already a single collapsed directory entry matching `directory`.
        if group.len() == 1 && group[0].mode == 0o040000 && group[0].path == directory {
            collapsed.push(group.remove(0));
            continue;
        }
        let slot = collapsed.len();
        collapsed.push(StoredEntry {
            path: directory.clone(),
            id: ObjectId::null(hash),
            mode: 0o040000,
            stage: 0,
            assume_valid: false,
            skip_worktree: true,
            intent_to_add: false,
            stat: Stat::default(),
        });
        to_plan.push((slot, directory, group));
    }
    let plan_group = |directory: &[u8], group: &[StoredEntry]| {
        let relative: Vec<_> = group
            .iter()
            .map(|entry| {
                let rel = &entry.path[directory.len()..];
                let rel = if entry.mode == 0o040000 {
                    rel.strip_suffix(b"/").unwrap_or(rel)
                } else {
                    rel
                };
                (rel, entry.mode, entry.id)
            })
            .collect();
        Repository::plan_trees(hash, &relative)
    };
    let workers = if to_plan.len() >= 16 && !super::object::failpoint_active() {
        std::thread::available_parallelism().map_or(1, |n| n.get().clamp(1, 8))
    } else {
        1
    };
    if workers <= 1 {
        for (slot, directory, group) in to_plan {
            let plan = plan_group(&directory, &group)?;
            collapsed[slot].id = plan.root;
            trees.extend(plan.objects);
        }
    } else {
        let planned = std::thread::scope(|scope| {
            let mut handles = Vec::with_capacity(workers);
            let chunk_size = to_plan.len().div_ceil(workers);
            for chunk in to_plan.chunks(chunk_size) {
                handles.push(std::thread::Builder::new().spawn_scoped(scope, move || {
                    let mut out = Vec::with_capacity(chunk.len());
                    for (slot, directory, group) in chunk {
                        let plan = plan_group(directory, group)?;
                        out.push((*slot, plan.root, plan.objects));
                    }
                    Ok::<_, Error>(out)
                })?);
            }
            let mut all = Vec::with_capacity(to_plan.len());
            for handle in handles {
                all.extend(handle.join().map_err(|_| {
                    Error::UnsupportedCapability("sparse tree planning worker panicked")
                })??);
            }
            Ok::<_, Error>(all)
        })?;
        for (slot, root, objects) in planned {
            collapsed[slot].id = root;
            trees.extend(objects);
        }
    }
    Ok(collapsed)
}

// Git updates these as single-valued keys. Appending a second value to
// config.worktree makes a later Git sparse-checkout disable fail. Use the
// parsed variable spans so comments and unrelated settings stay in place.
fn projection_config(
    config: &Config,
    projection: &Projection,
    sparse: bool,
) -> Result<Vec<u8>, Error> {
    let keys = [
        (
            b"core".as_slice(),
            b"sparseCheckout".as_slice(),
            projection.enabled,
        ),
        (b"core", b"sparseCheckoutCone", projection.cone),
        (b"index", b"sparse", projection.sparse),
    ];
    let mut edits = Vec::new();
    let mut added = Vec::new();
    for (section, key, value) in keys {
        let lower = key.to_ascii_lowercase();
        let current = config.boolean(section, &lower)?;
        let mut spans = config
            .entries()
            .iter()
            .zip(&config.variables)
            .filter_map(|(entry, span)| {
                (entry.section.eq_ignore_ascii_case(section)
                    && entry.subsection.is_none()
                    && entry.name == lower)
                    .then_some(span)
            })
            .rev();
        let last = spans.next();
        edits.extend(spans.map(|span| (span, Vec::new())));
        if current == Some(value) || (last.is_none() && section == b"index" && sparse == value) {
            continue;
        }
        let assignment = super::config::assignment(key, if value { b"true" } else { b"false" })?;
        match last {
            Some(span) => edits.push((span, assignment)),
            None => {
                added.extend(super::config::header(section, None)?);
                added.extend_from_slice(b"\n\t");
                added.extend(assignment);
                added.push(b'\n');
            }
        }
    }
    let mut output = Vec::new();
    let mut at = 0;
    edits.sort_unstable_by_key(|(span, _)| span.start);
    for (span, replacement) in edits {
        output.extend_from_slice(&config.raw()[at..span.start]);
        output.extend(replacement);
        at = span.end;
    }
    output.extend_from_slice(&config.raw()[at..]);
    if !added.is_empty() && !output.is_empty() && !output.ends_with(b"\n") {
        output.push(b'\n');
    }
    output.extend(added);
    Ok(output)
}

fn plan_projection(
    action: SparseAction<'_>,
    enabled: bool,
    cone: bool,
    previous: Option<&[u8]>,
    sparse: bool,
) -> Result<Projection, Error> {
    let old = previous.unwrap_or(ROOT_RULES);
    let (enabled, cone, bytes) = match action {
        SparseAction::Disable => (false, false, old.to_vec()),
        SparseAction::Reapply if enabled => (enabled, cone, old.to_vec()),
        SparseAction::Reapply => {
            return Err(Error::UnsupportedCapability("this worktree is not sparse"));
        }
        SparseAction::Init(mode) => {
            let mode = mode.unwrap_or(cone);
            let bytes = if enabled { old } else { ROOT_RULES };
            (true, mode, bytes.to_vec())
        }
        SparseAction::Set(mode, items) => {
            let cone = mode.unwrap_or(cone);
            (true, cone, new_patterns(cone, items, b"")?)
        }
        SparseAction::Add(items) if enabled => (true, cone, new_patterns(cone, items, old)?),
        SparseAction::Add(_) => {
            return Err(Error::UnsupportedCapability("no sparse checkout to add to"));
        }
    };
    if bytes.len() > LIMIT {
        return Err(WorkflowError::Limit("sparse checkout patterns").into());
    }
    Ok(Projection {
        enabled,
        cone,
        sparse: sparse && enabled && cone,
        bytes,
    })
}

fn new_patterns(cone: bool, items: &[Vec<u8>], previous: &[u8]) -> Result<Vec<u8>, Error> {
    if cone {
        let mut selected = Cone::parse(
            if previous.is_empty() {
                ROOT_RULES
            } else {
                previous
            },
            false,
        )?
        .selected;
        for path in items {
            if path == b"." || path == b"./" {
                continue;
            }
            let path = path.strip_suffix(b"/").unwrap_or(path);
            validate_path(path)?;
            if path.iter().any(|byte| matches!(byte, b'\n' | b'\r')) {
                return Err(Error::InvalidPath(path.to_vec()));
            }
            selected.insert(path.to_vec());
        }
        let selected: BTreeSet<_> = selected
            .iter()
            .filter(|path| !parents(path).any(|p| selected.contains(p)))
            .cloned()
            .collect();
        let ancestors: BTreeSet<_> = selected.iter().flat_map(|path| parents(path)).collect();
        let mut bytes = ROOT_RULES.to_vec();
        for path in ancestors {
            cone_line(&mut bytes, path, false);
            cone_line(&mut bytes, path, true);
        }
        for path in selected {
            cone_line(&mut bytes, &path, false);
        }
        Ok(bytes)
    } else {
        let mut bytes = previous.to_vec();
        if !bytes.is_empty() && !bytes.ends_with(b"\n") {
            bytes.push(b'\n');
        }
        for pattern in items {
            if pattern.iter().any(|byte| matches!(byte, 0 | b'\n' | b'\r')) {
                return Err(Error::InvalidPath(pattern.clone()));
            }
            bytes.extend_from_slice(pattern);
            bytes.push(b'\n');
        }
        Ok(bytes)
    }
}

fn cone_line(bytes: &mut Vec<u8>, path: &[u8], parent: bool) {
    bytes.extend_from_slice(if parent { b"!/" } else { b"/" });
    for &byte in path {
        if b"\\*?[]".contains(&byte) {
            bytes.push(b'\\');
        }
        bytes.push(byte);
    }
    bytes.extend_from_slice(if parent { b"/*/\n" } else { b"/\n" });
}

fn lines(data: &[u8]) -> impl Iterator<Item = &[u8]> {
    data.split(|&byte| byte == b'\n')
        .map(|line| line.strip_suffix(b"\r").unwrap_or(line))
}

struct Cone {
    selected: HashSet<Vec<u8>>,
    parents: HashSet<Vec<u8>>,
}

#[derive(Clone, Copy, Eq, PartialEq)]
enum ConeDir {
    Inside,
    Parent,
    Outside,
}

impl Cone {
    fn dir_state(&self, dir: &[u8], fold: bool) -> ConeDir {
        let lower;
        let dir = if fold {
            lower = dir.to_ascii_lowercase();
            lower.as_slice()
        } else {
            dir
        };
        if self.selected.contains(dir) || parents(dir).any(|p| self.selected.contains(p)) {
            ConeDir::Inside
        } else if self.parents.contains(dir) {
            ConeDir::Parent
        } else {
            ConeDir::Outside
        }
    }

    fn includes_path(&self, path: &[u8], fold: bool) -> bool {
        let lower;
        let path = if fold {
            lower = path.to_ascii_lowercase();
            lower.as_slice()
        } else {
            path
        };
        let mut dirs = parents(path).rev();
        let Some(dir) = dirs.next() else {
            return true;
        };
        if self.parents.contains(dir) || self.selected.contains(dir) {
            return true;
        }
        dirs.any(|ancestor| self.selected.contains(ancestor))
    }

    fn parse(bytes: &[u8], fold: bool) -> Result<Self, Error> {
        let bytes = bytes
            .strip_prefix(ROOT_RULES)
            .ok_or(WorkflowError::Malformed("cone sparse checkout root rules"))?;
        let mut selected = HashSet::new();
        let mut parent_only = HashSet::new();
        for line in lines(bytes).filter(|line| !line.is_empty()) {
            let (rule, set) = if let Some(rule) = line
                .strip_prefix(b"!/")
                .and_then(|line| line.strip_suffix(b"/*/"))
            {
                (rule, &mut parent_only)
            } else if let Some(rule) = line
                .strip_prefix(b"/")
                .and_then(|line| line.strip_suffix(b"/"))
            {
                (rule, &mut selected)
            } else {
                return Err(WorkflowError::Malformed("cone sparse checkout pattern").into());
            };
            let mut path = Vec::new();
            let mut chars = rule.iter().copied();
            while let Some(byte) = chars.next() {
                path.push(match byte {
                    b'\\' => chars
                        .next()
                        .ok_or(WorkflowError::Malformed("cone escape"))?,
                    b'*' | b'?' | b'[' | b']' => {
                        return Err(WorkflowError::Malformed("cone wildcard").into());
                    }
                    byte => byte,
                });
            }
            validate_path(&path)?;
            if fold {
                path.make_ascii_lowercase();
            }
            set.insert(path);
        }
        if !parent_only.is_subset(&selected) {
            return Err(WorkflowError::Malformed("cone parent rule without an inclusion").into());
        }
        selected.retain(|path| !parent_only.contains(path));
        if selected
            .iter()
            .flat_map(|path| parents(path))
            .any(|path| !parent_only.contains(path) && !selected.contains(path))
        {
            return Err(WorkflowError::Malformed("missing cone parent rule").into());
        }
        Ok(Self {
            selected,
            parents: parent_only,
        })
    }
}

#[derive(Default)]
struct ParentCache {
    last_parent: Vec<u8>,
    last_parent_best: Option<usize>,
    has_cached: bool,
}

struct CompiledRules<'a> {
    rules: Vec<(glob::Pattern<'a>, bool)>,
    exact_any: HashMap<Vec<u8>, usize>,
    exact_dir: HashMap<Vec<u8>, usize>,
    basename_any: HashMap<Vec<u8>, usize>,
    basename_dir: HashMap<Vec<u8>, usize>,
    dir_star_any: HashMap<Vec<u8>, usize>,
    dir_star_dir: HashMap<Vec<u8>, usize>,
    dir_rec_any: HashMap<Vec<u8>, usize>,
    dir_rec_dir: HashMap<Vec<u8>, usize>,
    ext_any: HashMap<Vec<u8>, usize>,
    ext_dir: HashMap<Vec<u8>, usize>,
    anchored_prefix_wildcards: HashMap<Vec<u8>, Vec<usize>>,
    anchored_root_wildcards: Vec<usize>,
    unanchored_ext_wildcards: HashMap<Vec<u8>, Vec<usize>>,
    unanchored_wildcards: Vec<usize>,
}

fn has_glob_meta(bytes: &[u8]) -> bool {
    bytes
        .iter()
        .any(|&b| matches!(b, b'*' | b'?' | b'[' | b'\\'))
}

fn path_ext(basename: &[u8]) -> Option<&[u8]> {
    let dot = basename.iter().rposition(|&b| b == b'.')?;
    Some(&basename[dot + 1..])
}

fn fold_key(bytes: &[u8], fold: bool) -> std::borrow::Cow<'_, [u8]> {
    if fold {
        std::borrow::Cow::Owned(bytes.to_ascii_lowercase())
    } else {
        std::borrow::Cow::Borrowed(bytes)
    }
}

fn bump_max(best: &mut Option<usize>, candidate: Option<usize>) {
    if let Some(idx) = candidate
        && best.is_none_or(|prev| idx > prev)
    {
        *best = Some(idx);
    }
}

impl<'a> CompiledRules<'a> {
    fn compile(rules: Vec<(glob::Pattern<'a>, bool)>, fold: bool) -> Self {
        let mut compiled = Self {
            rules,
            exact_any: HashMap::new(),
            exact_dir: HashMap::new(),
            basename_any: HashMap::new(),
            basename_dir: HashMap::new(),
            dir_star_any: HashMap::new(),
            dir_star_dir: HashMap::new(),
            dir_rec_any: HashMap::new(),
            dir_rec_dir: HashMap::new(),
            ext_any: HashMap::new(),
            ext_dir: HashMap::new(),
            anchored_prefix_wildcards: HashMap::new(),
            anchored_root_wildcards: Vec::new(),
            unanchored_ext_wildcards: HashMap::new(),
            unanchored_wildcards: Vec::new(),
        };
        for (idx, (pattern, _)) in compiled.rules.iter().enumerate() {
            let bytes = pattern.bytes();
            if bytes.is_empty() {
                continue;
            }
            let anchored = pattern.anchored();
            let directory = pattern.directory();
            if !has_glob_meta(bytes) {
                let key = fold_key(bytes, fold).into_owned();
                match (anchored, directory) {
                    (true, false) => {
                        compiled.exact_any.insert(key, idx);
                    }
                    (true, true) => {
                        compiled.exact_dir.insert(key, idx);
                    }
                    (false, false) => {
                        compiled.basename_any.insert(key, idx);
                    }
                    (false, true) => {
                        compiled.basename_dir.insert(key, idx);
                    }
                }
                continue;
            }
            if !anchored && matches!(bytes, b"*" | b"**") {
                if directory {
                    compiled.dir_rec_dir.insert(Vec::new(), idx);
                } else {
                    compiled.dir_rec_any.insert(Vec::new(), idx);
                }
                continue;
            }
            if anchored
                && (bytes == b"**"
                    || bytes
                        .strip_suffix(b"/**")
                        .is_some_and(|prefix| !has_glob_meta(prefix)))
            {
                let prefix = bytes.strip_suffix(b"/**").unwrap_or(b"");
                let key = fold_key(prefix, fold).into_owned();
                if directory {
                    compiled.dir_rec_dir.insert(key, idx);
                } else {
                    compiled.dir_rec_any.insert(key, idx);
                }
                continue;
            }
            if anchored
                && (bytes == b"*"
                    || bytes
                        .strip_suffix(b"/*")
                        .is_some_and(|prefix| !has_glob_meta(prefix)))
            {
                let prefix = bytes.strip_suffix(b"/*").unwrap_or(b"");
                let key = fold_key(prefix, fold).into_owned();
                if directory {
                    compiled.dir_star_dir.insert(key, idx);
                } else {
                    compiled.dir_star_any.insert(key, idx);
                }
                continue;
            }
            if !anchored
                && let Some(ext) = bytes.strip_prefix(b"*.")
                && !ext.is_empty()
                && !has_glob_meta(ext)
                && !ext.contains(&b'.')
                && !ext.contains(&b'/')
            {
                let key = fold_key(ext, fold).into_owned();
                if directory {
                    compiled.ext_dir.insert(key, idx);
                } else {
                    compiled.ext_any.insert(key, idx);
                }
                continue;
            }
            if anchored {
                // Find longest literal directory prefix before the first wildcard component.
                let mut literal_end = 0usize;
                let mut pos = 0usize;
                for part in bytes.split(|&b| b == b'/') {
                    if has_glob_meta(part) {
                        break;
                    }
                    let next_pos = pos + part.len();
                    if next_pos < bytes.len() {
                        literal_end = next_pos;
                    }
                    pos = next_pos + 1;
                }
                if literal_end == 0 {
                    compiled.anchored_root_wildcards.push(idx);
                } else {
                    let key = fold_key(&bytes[..literal_end], fold).into_owned();
                    compiled
                        .anchored_prefix_wildcards
                        .entry(key)
                        .or_default()
                        .push(idx);
                }
            } else if !bytes.iter().any(|b| matches!(b, b'[' | b'\\'))
                && let Some(ext) = path_ext(bytes)
                && !ext.is_empty()
                && !ext.iter().any(|b| matches!(b, b'*' | b'?'))
            {
                let key = fold_key(ext, fold).into_owned();
                compiled
                    .unanchored_ext_wildcards
                    .entry(key)
                    .or_default()
                    .push(idx);
            } else {
                compiled.unanchored_wildcards.push(idx);
            }
        }
        compiled
    }

    fn match_candidate(
        &self,
        candidate: &[u8],
        is_dir: bool,
        fold: bool,
        best: &mut Option<usize>,
        budget: &mut usize,
    ) -> Result<(), Error> {
        let key = fold_key(candidate, fold);
        let key_slice = key.as_ref();
        bump_max(best, self.exact_any.get(key_slice).copied());
        if is_dir {
            bump_max(best, self.exact_dir.get(key_slice).copied());
        }
        let (imm_parent, basename) = match key_slice.iter().rposition(|&b| b == b'/') {
            Some(slash) => (&key_slice[..slash], &key_slice[slash + 1..]),
            None => (b"".as_slice(), key_slice),
        };
        bump_max(best, self.basename_any.get(basename).copied());
        if is_dir {
            bump_max(best, self.basename_dir.get(basename).copied());
        }
        let ext = path_ext(basename);
        if let Some(ext) = ext {
            bump_max(best, self.ext_any.get(ext).copied());
            if is_dir {
                bump_max(best, self.ext_dir.get(ext).copied());
            }
        }
        bump_max(best, self.dir_star_any.get(imm_parent).copied());
        if is_dir {
            bump_max(best, self.dir_star_dir.get(imm_parent).copied());
        }
        bump_max(best, self.dir_rec_any.get(b"".as_slice()).copied());
        if is_dir {
            bump_max(best, self.dir_rec_dir.get(b"".as_slice()).copied());
        }
        for parent in parents(key_slice) {
            bump_max(best, self.dir_rec_any.get(parent).copied());
            if is_dir {
                bump_max(best, self.dir_rec_dir.get(parent).copied());
            }
            if let Some(bucket) = self.anchored_prefix_wildcards.get(parent) {
                self.eval_bucket(bucket, candidate, is_dir, fold, best, budget)?;
            }
        }
        if !self.anchored_root_wildcards.is_empty() {
            self.eval_bucket(
                &self.anchored_root_wildcards,
                candidate,
                is_dir,
                fold,
                best,
                budget,
            )?;
        }
        if let Some(ext) = ext
            && let Some(bucket) = self.unanchored_ext_wildcards.get(ext)
        {
            self.eval_bucket(bucket, candidate, is_dir, fold, best, budget)?;
        }
        if !self.unanchored_wildcards.is_empty() {
            self.eval_bucket(
                &self.unanchored_wildcards,
                candidate,
                is_dir,
                fold,
                best,
                budget,
            )?;
        }
        Ok(())
    }

    fn eval_bucket(
        &self,
        bucket: &[usize],
        candidate: &[u8],
        is_dir: bool,
        fold: bool,
        best: &mut Option<usize>,
        budget: &mut usize,
    ) -> Result<(), Error> {
        for &idx in bucket.iter().rev() {
            if best.is_some_and(|prev| idx <= prev) {
                break;
            }
            bump_sparse_perf(|c| c.non_cone_wildcard_evals += 1);
            if self.rules[idx].0.matches(candidate, is_dir, fold, budget)? {
                *best = Some(idx);
                break;
            }
        }
        Ok(())
    }

    fn includes(
        &self,
        path: &[u8],
        fold: bool,
        cache: Option<&mut ParentCache>,
        budget: &mut usize,
    ) -> Result<bool, Error> {
        let mut best = None;
        let parent_dir = match path.iter().rposition(|&b| b == b'/') {
            Some(slash) => &path[..slash],
            None => b"",
        };
        if !parent_dir.is_empty() {
            if let Some(cache) = cache {
                if cache.has_cached && cache.last_parent.as_slice() == parent_dir {
                    bump_sparse_perf(|c| c.non_cone_parent_cache_hits += 1);
                    best = cache.last_parent_best;
                } else {
                    for dir in parents(path) {
                        self.match_candidate(dir, true, fold, &mut best, budget)?;
                    }
                    cache.last_parent.clear();
                    cache.last_parent.extend_from_slice(parent_dir);
                    cache.last_parent_best = best;
                    cache.has_cached = true;
                }
            } else {
                for dir in parents(path) {
                    self.match_candidate(dir, true, fold, &mut best, budget)?;
                }
            }
        }
        self.match_candidate(path, false, fold, &mut best, budget)?;
        Ok(best.is_some_and(|idx| self.rules[idx].1))
    }
}

enum Matcher<'a> {
    All,
    Cone(Cone),
    Rules(Box<CompiledRules<'a>>),
}

impl Matcher<'_> {
    fn includes(&self, path: &[u8], fold: bool, budget: &mut usize) -> Result<bool, Error> {
        match self {
            Self::All => Ok(true),
            Self::Cone(cone) => Self::includes_cone(cone, path, fold, budget),
            Self::Rules(rules) => rules.includes(path, fold, None, budget),
        }
    }

    fn includes_cached(
        &self,
        path: &[u8],
        fold: bool,
        budget: &mut usize,
        cache: &mut ParentCache,
    ) -> Result<bool, Error> {
        match self {
            Self::All => Ok(true),
            Self::Cone(cone) => Self::includes_cone(cone, path, fold, budget),
            Self::Rules(rules) => rules.includes(path, fold, Some(cache), budget),
        }
    }

    fn includes_cone(
        cone: &Cone,
        path: &[u8],
        fold: bool,
        budget: &mut usize,
    ) -> Result<bool, Error> {
        let lower;
        let path = if fold {
            lower = path.to_ascii_lowercase();
            &lower
        } else {
            path
        };
        let mut dirs = parents(path).rev();
        let Some(dir) = dirs.next() else {
            return Ok(true);
        };
        let mut contains = |set: &HashSet<Vec<u8>>, name: &[u8]| {
            *budget = budget
                .checked_sub(1)
                .ok_or(crate::store::Error::Limit("cone directory probes"))?;
            Ok::<_, Error>(set.contains(name))
        };
        if contains(&cone.parents, dir)? || contains(&cone.selected, dir)? {
            return Ok(true);
        }
        for ancestor in dirs {
            if contains(&cone.selected, ancestor)? {
                return Ok(true);
            }
        }
        Ok(false)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cone_projection_work_is_bounded_by_path_depth() -> Result<(), Error> {
        for count in [10, 100, 1000] {
            let selections: Vec<_> = (0..count)
                .map(|i| format!("project{i}/src").into_bytes())
                .collect();
            let bytes = new_patterns(true, &selections, b"")?;
            let projection = Projection {
                enabled: true,
                cone: true,
                sparse: false,
                bytes,
            };
            let matcher = projection.matcher(false)?;
            // Each fixture path has at most three directory components.
            let mut budget = count * 12;
            for i in 0..count {
                for (path, included) in [
                    (format!("project{i}/src/x/y.rs"), true),
                    (format!("project{i}/README"), true),
                    (format!("project{i}/out/deep/x"), false),
                    (format!("other{i}/src/x"), false),
                ] {
                    assert_eq!(
                        matcher.includes(path.as_bytes(), false, &mut budget)?,
                        included
                    );
                }
            }
            assert_eq!(count * 12 - budget, count * 11);
            eprintln!(
                "{count} cone selections used {} membership probes",
                count * 11
            );
        }
        Ok(())
    }

    #[test]
    fn overlapping_wildcards_share_work_budget() -> Result<(), Error> {
        for n in [75, 150, 300] {
            let projection = Projection {
                enabled: true,
                cone: false,
                sparse: false,
                bytes: (0..n)
                    .flat_map(|i| format!("*a*b*c*missing{i:03}\n").into_bytes())
                    .collect(),
            };
            let matcher = projection.matcher(false)?;
            let mut budget = 512;
            assert!(
                matcher
                    .includes(b"abcabcabc.txt", false, &mut budget)
                    .is_err()
            );
        }
        Ok(())
    }

    #[test]
    fn non_cone_compiled_rules_scale_without_wildcard_blowup() -> Result<(), Error> {
        let mut counts = Vec::new();
        for n in [100usize, 200, 400] {
            let mut rules_bytes = Vec::new();
            for i in 0..300 {
                rules_bytes.extend_from_slice(format!("/d{i:04}/\n").as_bytes());
            }
            rules_bytes.extend_from_slice(b"!/d0000/secret.txt\n");
            rules_bytes.extend_from_slice(b"/d0001/sub/*.rs\n");
            rules_bytes.extend_from_slice(b"*.md\n");
            let projection = Projection {
                enabled: true,
                cone: false,
                sparse: false,
                bytes: rules_bytes,
            };
            let matcher = projection.matcher(false)?;
            let (included, perf) = measure_sparse_perf(|| -> Result<usize, Error> {
                let mut budget = glob::budget();
                let mut cache = ParentCache::default();
                let mut yes = 0usize;
                for dir in 0..n {
                    for file in 0..10 {
                        let path = format!("d{dir:04}/f{file:02}.txt");
                        if matcher.includes_cached(
                            path.as_bytes(),
                            false,
                            &mut budget,
                            &mut cache,
                        )? {
                            yes += 1;
                        }
                    }
                }
                // Verify negation, prefix wildcard, and extension parity.
                assert!(!matcher.includes_cached(
                    b"d0000/secret.txt",
                    false,
                    &mut budget,
                    &mut cache,
                )?);
                assert!(matcher.includes_cached(
                    b"d0001/sub/lib.rs",
                    false,
                    &mut budget,
                    &mut cache,
                )?);
                assert!(matcher.includes_cached(
                    b"d9999/README.md",
                    false,
                    &mut budget,
                    &mut cache,
                )?);
                Ok(yes)
            });
            let included = included?;
            assert_eq!(included, n.min(300) * 10);
            assert_eq!(perf.non_cone_wildcard_evals, 1);
            assert!(perf.non_cone_parent_cache_hits >= n * 9);
            counts.push(perf.non_cone_parent_cache_hits);
        }
        assert!(counts[2] >= counts[0] * 4);
        Ok(())
    }
}
