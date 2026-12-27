//! Full-index sparse checkout. The journal records the desired projection
//! before changing files and survives until config, patterns and index agree.
use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::time::SystemTime;

use crate::fsx::{Anchor, Kind};
use crate::inspection::{
    Stat, StoredEntry, encode_native_index_with_sparse, hash_bytes, validate_path,
};
use crate::store::{config::Config, glob, ignore::trim_line};
use crate::{Error, ObjectKind, Repository};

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
            Matcher::Rules(
                lines(&self.bytes)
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
                    .collect(),
            )
        })
    }
}

pub(super) struct SparseWorking<'a> {
    projection: Projection,
    fold: bool,
    _guard: crate::write::Advisory<'a>,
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

    pub(super) fn rules(&self) -> Result<SparseMatcher<'_>, Error> {
        Ok(SparseMatcher {
            matcher: self.projection.matcher(self.fold)?,
            fold: self.fold,
            budget: glob::budget(),
        })
    }

    pub(super) fn stash_index(
        &self,
        repo: &LocalRepository,
        current: Option<&[u8]>,
        tree: &super::switch::Tree,
        skipped: &BTreeSet<Vec<u8>>,
    ) -> Result<Vec<u8>, Error> {
        let hash = repo.hash();
        let version = repo.index_version(current)?;
        let mut rows = tree.iter().map(|(path, leaf)| {
            let mut row = super::switch::entry(path, *leaf);
            row.skip_worktree = skipped.contains(path);
            row
        });
        if !self.projection.sparse {
            return super::switch::encode_index(hash, version, &rows.collect::<Vec<_>>());
        }
        let Matcher::Cone(cone) = self.projection.matcher(self.fold)? else {
            return Err(Error::UnsupportedCapability(
                "sparse index requires cone mode",
            ));
        };
        let mut trees = BTreeMap::new();
        let rows = collapse_entries(
            rows.by_ref().map(StoredEntry::from).collect(),
            &cone,
            self.fold,
            hash,
            &mut trees,
        )?;
        let rows: Vec<_> = rows.iter().map(StoredEntry::kernel_entry).collect();
        let mut bytes = encode_native_index_with_sparse(&rows, version.max(3), hash, true, &[])?;
        bytes.extend_from_slice(hash_bytes(hash, &bytes)?.as_slice());
        let mut installs = crate::write::object::WriteReader::default();
        for (id, data) in trees {
            let written = installs.install(&repo.common, hash, ObjectKind::Tree, &data)?;
            if written != id {
                return Err(WorkflowError::Malformed("sparse tree ID").into());
            }
        }
        Ok(bytes)
    }
}

pub(super) struct SparseMatcher<'a> {
    matcher: Matcher<'a>,
    fold: bool,
    budget: usize,
}

impl SparseMatcher<'_> {
    pub(super) fn includes(&mut self, path: &[u8]) -> Result<bool, Error> {
        self.matcher.includes(path, self.fold, &mut self.budget)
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
            for path in paths {
                if rules.includes(path)? {
                    continue;
                }
                let present = crate::status::tracked_parents(wt, path, |_| Ok(()))?
                    && wt.lstat(path)?.is_some();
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
        let mut result = Vec::new();
        for (index, path) in paths.iter().enumerate() {
            let path = path.strip_suffix(b"/").unwrap_or(path);
            validate_path(path)?;
            if matcher.includes(path, fold, &mut budget)? {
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
        let index_bytes = read(&repo.git, INDEX, INDEX_LIMIT)?;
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
        let mut entries = if let Some(bytes) = &index_bytes {
            let index = self.decode_index(bytes, SystemTime::UNIX_EPOCH)?;
            index.entries
        } else {
            Vec::new()
        };
        if projection.cone
            && !options.skip_checks
            && let SparseAction::Set(_, names) | SparseAction::Add(names) = action
        {
            for name in names {
                let position =
                    entries.partition_point(|entry| entry.path.as_slice() < name.as_slice());
                if entries
                    .get(position)
                    .is_some_and(|entry| &entry.path == name)
                {
                    return Err(Error::UnsupportedCapability(
                        "cone selection names an indexed file",
                    ));
                }
            }
        }
        validate_names(&repo, entries.iter().map(|entry| entry.path.as_slice()))?;
        let db = repo.store.object_database()?;
        let mut source = BTreeMap::new();
        let mut target = BTreeMap::new();
        let mut paths = BTreeSet::new();
        let mut prune = BTreeMap::new();
        let mut indexed_attributes = BTreeMap::new();
        let mut checker = crate::store::odb::ReadSession::new(&db);
        let trust_mode = self.config_bool("core.fileMode")?.unwrap_or(!cfg!(windows));
        let mut index_changed = false;

        for entry in &mut entries {
            if entry.stage != 0 {
                return Err(WorkflowError::Unmerged(entry.path.clone()).into());
            }
            if entry.mode == 0o160000 || entry.intent_to_add {
                continue;
            }
            let leaf = Leaf {
                oid: entry.id.oid(),
                mode: entry.mode,
            };
            if entry.path.rsplit(|&byte| byte == b'/').next() == Some(b".gitattributes") {
                indexed_attributes.insert(entry.path.clone(), leaf);
            }
            let skip = !matcher.includes(&entry.path, fold, &mut match_budget)?;
            let was_skipped = entry.skip_worktree;
            if skip || was_skipped {
                let meta = wt.lstat(&entry.path)?;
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
                    index_changed = true;
                    continue;
                }
                if skip && present {
                    source.insert(entry.path.clone(), leaf);
                    paths.insert(entry.path.clone());
                    // Each listed directory already has every ancestor in
                    // the set. Siblings need just one lookup, even at depth.
                    for parent in parents(&entry.path).rev() {
                        if prune.contains_key(parent) {
                            break;
                        }
                        let meta = wt
                            .lstat(parent)?
                            .ok_or_else(|| WorkflowError::ChangedPath(parent.to_vec()))?;
                        prune.insert(parent.to_vec(), meta.id);
                    }
                } else if !skip && !present {
                    target.insert(entry.path.clone(), leaf);
                    paths.insert(entry.path.clone());
                } else if !skip && !check_content(wt, &entry.path, leaf, &mut checker, trust_mode)?
                {
                    return Err(WorkflowError::ChangedPath(entry.path.clone()).into());
                }
                if skip != was_skipped {
                    entry.stat = Default::default();
                    entry.skip_worktree = skip;
                    index_changed = true;
                }
            }
        }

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
        let index_output = if projection.sparse {
            let Matcher::Cone(cone) = &matcher else {
                return Err(Error::UnsupportedCapability(
                    "sparse index requires cone mode",
                ));
            };
            let collapsed = collapse_entries(entries, cone, fold, self.object_hash(), &mut trees)?;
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
            for (path, expected) in prune.iter().rev() {
                if let Some(meta) = wt.lstat(path)?
                    && meta.kind == Kind::Dir
                    && meta.id == *expected
                    && wt.read_dir(path)?.is_empty()
                    && wt.lstat(path)? == Some(meta)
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

fn collapse_entries(
    entries: Vec<StoredEntry>,
    cone: &Cone,
    fold: bool,
    hash: rgit_kernel::oid::HashKind,
    trees: &mut BTreeMap<crate::ObjectId, Vec<u8>>,
) -> Result<Vec<StoredEntry>, Error> {
    let mut collapsed = Vec::new();
    let mut entries = entries.into_iter().peekable();
    while let Some(entry) = entries.next() {
        let lower;
        let path = if fold {
            lower = entry.path.to_ascii_lowercase();
            lower.as_slice()
        } else {
            &entry.path
        };
        let mut outside = None;
        for ancestor in parents(path) {
            if cone.selected.contains(ancestor) {
                break;
            }
            if !cone.parents.contains(ancestor) {
                let len = ancestor.len() + 1;
                // Case-folded parents can have a different spelling in the
                // raw index. Process the literal directory as one group.
                outside = Some(entry.path[..len].to_vec());
                break;
            }
        }
        let Some(directory) = outside else {
            collapsed.push(entry);
            continue;
        };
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
        let relative: Vec<_> = group
            .iter()
            .map(|entry| (&entry.path[directory.len()..], entry.mode, entry.id))
            .collect();
        let plan = Repository::plan_trees(hash, &relative)?;
        trees.extend(plan.objects);
        collapsed.push(StoredEntry {
            path: directory,
            id: plan.root,
            mode: 0o040000,
            stage: 0,
            assume_valid: false,
            skip_worktree: true,
            intent_to_add: false,
            stat: Stat::default(),
        });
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

impl Cone {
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

enum Matcher<'a> {
    All,
    Cone(Cone),
    Rules(Vec<(glob::Pattern<'a>, bool)>),
}

impl Matcher<'_> {
    fn includes(&self, path: &[u8], fold: bool, budget: &mut usize) -> Result<bool, Error> {
        match self {
            Self::All => Ok(true),
            Self::Cone(cone) => {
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
            Self::Rules(rules) => {
                for (pattern, include) in rules.iter().rev() {
                    if pattern.matches(path, false, fold, budget)? {
                        return Ok(*include);
                    }
                    for dir in parents(path).rev() {
                        if pattern.matches(dir, true, fold, budget)? {
                            return Ok(*include);
                        }
                    }
                }
                Ok(false)
            }
        }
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
}
