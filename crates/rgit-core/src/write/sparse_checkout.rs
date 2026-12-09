//! Full-index sparse checkout. The journal records the desired projection
//! before changing files and survives until config, patterns and index agree.
use std::collections::{BTreeMap, BTreeSet};
use std::time::SystemTime;

use rgit_kernel::index::{self, Version};

use crate::fsx::Kind;
use crate::inspection::{hash_bytes, validate_path};
use crate::store::{config::Config, glob, ignore::trim_line};
use crate::{Error, Repository};

use super::branch::{WorkflowError, parents, preflight_path, read, sync_parent};
use super::switch::{Checkout, Leaf, check_attributes, check_content, validate_names};
use super::{LocalRepository, LockFile, failpoint};

const PATTERNS: &[u8] = b"info/sparse-checkout";
const JOURNAL: &[u8] = b"rgit-sparse-checkout";
const OPERATION: &[u8] = b"rgit-sparse-checkout-operation";
const INDEX: &[u8] = b"index";
const LIMIT: usize = 8 * 1024 * 1024;
const INDEX_LIMIT: usize = 128 * 1024 * 1024;
const ROOT_RULES: &[u8] = b"/*\n!/*/\n";

#[derive(Clone, Copy)]
pub enum SparseAction<'a> {
    Init(Option<bool>),
    Set(Option<bool>, &'a [Vec<u8>]),
    Add(&'a [Vec<u8>]),
    Reapply,
    Disable,
}

#[derive(Eq, PartialEq)]
struct Projection {
    enabled: bool,
    cone: bool,
    bytes: Vec<u8>,
}

impl Projection {
    fn parse(bytes: &[u8]) -> Result<Self, Error> {
        let (flags, bytes) = bytes
            .split_at_checked(2)
            .ok_or(WorkflowError::Malformed("sparse checkout journal"))?;
        let (enabled, cone) = match flags {
            b"11" => (true, true),
            b"10" => (true, false),
            b"00" => (false, false),
            _ => return Err(WorkflowError::Malformed("sparse checkout journal flags").into()),
        };
        Ok(Self {
            enabled,
            cone,
            bytes: bytes.to_vec(),
        })
    }

    fn journal(&self) -> Vec<u8> {
        let flags = [b'0' + u8::from(self.enabled), b'0' + u8::from(self.cone)];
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
            return Ok(Cone::parse(&bytes, false)?.selected.into_iter().collect());
        }
        Ok(lines(&bytes)
            .filter(|line| !line.is_empty())
            .map(<[u8]>::to_vec)
            .collect())
    }

    pub fn sparse_checkout(&self, action: SparseAction<'_>) -> Result<(), Error> {
        let repo = LocalRepository::from_store(crate::store::Repository::discover_transport(
            self.work_dir().ok_or(Error::UnsupportedCapability(
                "sparse checkout without a worktree",
            ))?,
        )?)?;
        repo.preflight()?;
        let wt = repo.wt.as_ref().ok_or(Error::UnsupportedCapability(
            "sparse checkout without a worktree",
        ))?;
        let worktree_config = repo.store.format().worktree_config;
        if !worktree_config && repo.store.git_dir() != repo.store.common_dir() {
            return Err(Error::UnsupportedCapability(
                "linked sparse checkout requires extensions.worktreeConfig",
            ));
        }
        let (config_root, config_name) = if worktree_config {
            (&repo.git, b"config.worktree".as_slice())
        } else {
            (&repo.common, b"config".as_slice())
        };

        let config_bytes = read(config_root, config_name, LIMIT)?;
        let config = Config::parse(config_bytes.clone().unwrap_or_default())?;
        for key in ["core.splitIndex", "index.sparse", "feature.manyFiles"] {
            if self.config_bool(key)? == Some(true) {
                return Err(Error::UnsupportedCapability(
                    "split or sparse-directory index",
                ));
            }
        }
        let index_bytes = read(&repo.git, INDEX, INDEX_LIMIT)?;
        let patterns = read(&repo.git, PATTERNS, LIMIT)?;
        let pending = read(&repo.git, JOURNAL, LIMIT + 2)?;
        let enabled = self.config_bool("core.sparseCheckout")?.unwrap_or(false);
        let cone = self.sparse_checkout_cone()?;
        let projection = if let Some(bytes) = &pending {
            if !matches!(action, SparseAction::Reapply) {
                return Err(Error::UnsupportedCapability(
                    "pending sparse checkout; run sparse-checkout reapply",
                ));
            }
            Projection::parse(bytes)?
        } else {
            plan_projection(action, enabled, cone, patterns.as_deref())?
        };
        let fold = repo.store.settings().ignore_case;
        let matcher = projection.matcher(fold)?;
        let mut match_budget = glob::budget();
        let mut entries = if let Some(bytes) = &index_bytes {
            let index = self.decode_index(bytes, SystemTime::UNIX_EPOCH)?;
            if index.version > 3 {
                return Err(Error::UnsupportedCapability(
                    "sparse checkout index version",
                ));
            }
            index.entries
        } else {
            Vec::new()
        };
        if projection.cone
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
                let present = wt.lstat(&entry.path)?.is_some();
                if skip && present {
                    source.insert(entry.path.clone(), leaf);
                    paths.insert(entry.path.clone());
                    for parent in parents(&entry.path) {
                        if !prune.contains_key(parent) {
                            let meta = wt
                                .lstat(parent)?
                                .ok_or_else(|| WorkflowError::ChangedPath(parent.to_vec()))?;
                            prune.insert(parent.to_vec(), meta.id);
                        }
                    }
                } else if !skip && !present {
                    target.insert(entry.path.clone(), leaf);
                    paths.insert(entry.path.clone());
                } else if !skip && !check_content(wt, &entry.path, leaf, &db, trust_mode)? {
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
        let checkout = Checkout::new(&repo, Some(wt), &source, &target, &paths, true, &db)?;
        let mut config_output = config.raw().to_vec();
        if config.boolean(b"core", b"sparsecheckout")? != Some(projection.enabled)
            || config.boolean(b"core", b"sparsecheckoutcone")? != Some(projection.cone)
        {
            if !config_output.is_empty() && !config_output.ends_with(b"\n") {
                config_output.push(b'\n');
            }
            config_output.extend_from_slice(b"[core]\n\tsparseCheckout = ");
            config_output.extend_from_slice(boolean(projection.enabled));
            config_output.extend_from_slice(b"\n\tsparseCheckoutCone = ");
            config_output.extend_from_slice(boolean(projection.cone));
            config_output.push(b'\n');
            if config_output.len() > LIMIT {
                return Err(WorkflowError::Limit("sparse checkout config bytes").into());
            }
        }
        let index_output = index_changed
            .then(|| {
                let version = if entries
                    .iter()
                    .any(|entry| entry.skip_worktree || entry.intent_to_add)
                {
                    Version::V3
                } else {
                    Version::V2
                };
                let entries: Vec<_> = entries.iter().map(|entry| entry.kernel_entry()).collect();
                let mut bytes = encode_index(&entries, version, self.object_hash())?;
                bytes.extend_from_slice(hash_bytes(self.object_hash(), &bytes)?.as_bytes());
                Ok::<_, Error>(bytes)
            })
            .transpose()?;

        preflight_path(&repo.git, PATTERNS)?;
        preflight_path(&repo.git, JOURNAL)?;
        preflight_path(&repo.git, INDEX)?;
        preflight_path(config_root, config_name)?;
        let operation = LockFile::acquire_at(&repo.git, OPERATION)?;
        let mut config_lock = LockFile::acquire_at(config_root, config_name)?;
        let mut index_lock = LockFile::acquire_at(&repo.git, INDEX)?;
        if repo.git.mkdir(b"info")? {
            repo.git.sync()?;
        }
        let mut pattern_lock = LockFile::acquire_at(&repo.git, PATTERNS)?;
        let confirm = || {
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
        if pending.is_none() {
            let mut journal = LockFile::acquire_at(&repo.git, JOURNAL)?;
            journal.write_all(&projection.journal())?;
            journal.commit()?;
        }
        let journal_meta = repo
            .git
            .lstat(JOURNAL)?
            .ok_or(WorkflowError::Malformed("missing sparse checkout journal"))?;
        operation.confirm_ownership()?;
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
                        Ok(()) => sync_parent(wt, path)?,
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
            repo.git.sync()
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

fn encode_index(
    entries: &[index::Entry<'_>],
    version: Version,
    hash: crate::store::HashKind,
) -> Result<Vec<u8>, Error> {
    match index::encode_body(entries, version, hash) {
        Ok(bytes) => Ok(bytes),
        #[cfg(unix)]
        Err(rgit_kernel::KernelError::InvalidPath) => {
            crate::inspection::encode_native_index(entries, version)
        }
        Err(error) => Err(error.into()),
    }
}

fn boolean(value: bool) -> &'static [u8] {
    if value { b"true" } else { b"false" }
}

fn plan_projection(
    action: SparseAction<'_>,
    enabled: bool,
    cone: bool,
    previous: Option<&[u8]>,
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
    selected: BTreeSet<Vec<u8>>,
    parents: BTreeSet<Vec<u8>>,
}

impl Cone {
    fn parse(bytes: &[u8], fold: bool) -> Result<Self, Error> {
        let bytes = bytes
            .strip_prefix(ROOT_RULES)
            .ok_or(WorkflowError::Malformed("cone sparse checkout root rules"))?;
        let mut selected = BTreeSet::new();
        let mut parent_only = BTreeSet::new();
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
                let mut contains = |set: &BTreeSet<Vec<u8>>, name: &[u8]| {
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
