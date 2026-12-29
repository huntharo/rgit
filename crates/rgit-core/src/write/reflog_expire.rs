//! Reflog expiry with the same policy applied to both native ref stores.
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

use rgit_kernel::oid::{ObjectKind, Oid};

use super::{
    LockFile, failpoint,
    refs::{Loose, read_loose},
    refs_migrate::parse_log,
};
use crate::{
    BStr, Error, GraphLimits, ObjectId, Repository,
    fsx::{Anchor, Kind},
    inspection::store_corrupt,
    reflog::{log_candidates, shared_log},
    reftable::{self, Entry, LogUpdate, Record, RefValue, Table, split_log_key},
    rev_list::QueryWalk,
    store::{
        self, HashKind, glob,
        odb::{ObjectDatabase, ReadSession},
    },
};

const LOG_LIMIT: usize = 128 * 1024 * 1024;

#[derive(Clone, Copy)]
pub enum Expiry {
    Never,
    All,
    Before(i64),
}

impl Expiry {
    pub fn parse(value: &str, now: i64) -> Result<Self, Error> {
        let normalized = value.trim().to_ascii_lowercase();
        let relative = match normalized.as_str() {
            "never" | "false" => return Ok(Self::Never),
            "all" => return Ok(Self::All),
            "now" => return Ok(Self::Before(now)),
            "yesterday" => return Ok(Self::Before(now.saturating_sub(86400))),
            other => other
                .split(|ch: char| ch == '.' || ch.is_ascii_whitespace())
                .filter(|word| !word.is_empty())
                .collect::<Vec<_>>(),
        };
        let delta = match relative.as_slice() {
            [count, unit, "ago"] => count
                .parse::<i64>()
                .ok()
                .zip(match unit.trim_end_matches('s') {
                    "second" => Some(1),
                    "minute" => Some(60),
                    "hour" => Some(3600),
                    "day" => Some(86400),
                    "week" => Some(604800),
                    "month" => Some(2592000),
                    "year" => Some(31536000),
                    _ => None,
                })
                .and_then(|(count, unit)| count.checked_mul(unit)),
            _ => None,
        };
        let seconds = if let Some(delta) = delta {
            now.saturating_sub(delta)
        } else {
            crate::dates::history_date(value)
                .ok_or(Error::UnsupportedCapability("invalid expiry date"))?
        };
        Ok(Self::Before(seconds))
    }

    fn includes(self, timestamp: u64) -> bool {
        match self {
            Self::Never => false,
            Self::All => true,
            Self::Before(cutoff) => u64::try_from(cutoff).is_ok_and(|cutoff| timestamp < cutoff),
        }
    }
}

#[derive(Default)]
pub struct Retention {
    pub expire: Option<Expiry>,
    pub unreachable: Option<Expiry>,
}

#[derive(Default)]
pub struct ExpireOptions {
    pub now: i64,
    pub expiry: Retention,
    pub configured: Retention,
    pub scoped: Vec<(Vec<u8>, Retention)>,
    pub all: bool,
    pub dry_run: bool,
    pub stale_fix: bool,
    pub rewrite: bool,
    pub update_ref: bool,
    pub verbose: bool,
}

pub struct ExpireDecision {
    pub message: Vec<u8>,
    pub keep: bool,
    pub all: bool,
}

impl ExpireOptions {
    fn cutoffs(&self, name: &[u8]) -> (Expiry, Expiry) {
        let scoped = self
            .scoped
            .iter()
            .find(|(pattern, _)| glob::wild(pattern, name, false, false))
            .map(|(_, value)| value);
        let stash = name == b"refs/stash";
        let default = |days: i64| {
            // A matching pattern supplies the entire policy. Its omitted
            // cutoff is disabled, even if the global policy would expire it.
            if stash || scoped.is_some() {
                Expiry::Never
            } else {
                Expiry::Before(self.now.saturating_sub(days * 86400))
            }
        };
        let use_global = scoped.is_none() && !stash;
        (
            self.expiry
                .expire
                .or_else(|| scoped.and_then(|value| value.expire))
                .or_else(|| use_global.then_some(self.configured.expire).flatten())
                .unwrap_or_else(|| default(90)),
            self.expiry
                .unreachable
                .or_else(|| scoped.and_then(|value| value.unreachable))
                .or_else(|| use_global.then_some(self.configured.unreachable).flatten())
                .unwrap_or_else(|| default(30)),
        )
    }
}

impl Repository {
    pub fn expire_reflogs(
        &self,
        refs: &[&BStr],
        options: &ExpireOptions,
    ) -> Result<Vec<ExpireDecision>, Error> {
        self.expire_reflogs_in(refs, options, false, None)
    }

    /// Select one entry counted from the newest record in the same snapshot
    /// used for CAS. Deletion never applies the age or reachability policy.
    pub fn delete_reflog_entry(
        &self,
        name: &BStr,
        ordinal: usize,
        options: &ExpireOptions,
    ) -> Result<Vec<ExpireDecision>, Error> {
        if options.all || options.stale_fix {
            return Err(Error::UnsupportedCapability(
                "reflog delete with expiration policy",
            ));
        }
        self.expire_reflogs_in(&[name], options, false, Some(ordinal))
    }

    pub(crate) fn expire_maintenance_reflogs(&self, options: &ExpireOptions) -> Result<(), Error> {
        // Git GC skips the expiry task itself in this case, even if a
        // pattern would expire entries during an explicit reflog expire.
        if matches!(
            (options.configured.expire, options.configured.unreachable),
            (Some(Expiry::Never), Some(Expiry::Never))
        ) {
            return Ok(());
        }
        self.expire_reflogs_in(&[], options, true, None).map(|_| ())
    }

    fn expire_reflogs_in(
        &self,
        refs: &[&BStr],
        options: &ExpireOptions,
        allow_shared_reftable_only: bool,
        delete: Option<usize>,
    ) -> Result<Vec<ExpireDecision>, Error> {
        let _fsync = self.enter_fsync_policy()?;
        if refs.is_empty() && !options.all {
            return Ok(Vec::new());
        }
        let common = self.common_anchor()?;
        let db = self.inner.object_database()?;
        let mut planner = Planner {
            delete,
            options,
            hash: self.object_hash(),
            walk: QueryWalk::new(self, GraphLimits::default())?,
            reader: ReadSession::new(&db),
            shallow: self.history_boundaries(&common, GraphLimits::default())?,
            complete: HashMap::new(),
            creation_tips: HashSet::new(),
            reach: None,
            head_roots: None,
            decisions: Vec::new(),
            work: 0,
            objects: (options.update_ref && !options.dry_run)
                .then(|| common.sub(b"objects"))
                .transpose()?,
        };
        if let Some(stack) = self.inner.transport_reftable()? {
            if self.git_dir() != self.common_dir()
                || !allow_shared_reftable_only
                    && options.all
                    && common
                        .lstat(b"worktrees")?
                        .is_some_and(|meta| meta.kind == Kind::Dir)
                    && !common.read_dir(b"worktrees")?.is_empty()
            {
                return Err(Error::UnsupportedCapability(
                    "linked-worktree reftable expiration",
                ));
            }
            if options.dry_run {
                if let Some(mut table) = stack.snapshot().map_err(table_error)? {
                    planner.table(&mut table, 0, refs)?;
                }
            } else {
                stack
                    .edit_snapshot(|table, update| {
                        let changed = planner.table(table, update, refs)?;
                        if changed {
                            failpoint("reflog-expire.before-publish")?;
                        }
                        Ok(changed)
                    })
                    .map_err(table_error)?;
            }
        } else {
            self.expire_files(&common, refs, &mut planner)?;
        }
        Ok(planner.decisions)
    }

    fn expire_files(
        &self,
        common: &Anchor,
        refs: &[&BStr],
        planner: &mut Planner<'_>,
    ) -> Result<(), Error> {
        let mut roots = vec![common.clone(), self.git_dir_anchor()?];
        let same_root = roots[0].id()? == roots[1].id()?;
        if planner.options.all
            && common
                .lstat(b"worktrees")?
                .is_some_and(|meta| meta.kind == Kind::Dir)
        {
            for (name, kind) in common.read_dir(b"worktrees")? {
                if kind == Kind::Dir {
                    let worktree = common.sub(&[b"worktrees/".as_slice(), &name].concat())?;
                    if worktree.id()? != roots[1].id()? {
                        roots.push(worktree);
                    }
                }
            }
        }
        let mut targets = BTreeMap::new();
        if planner.options.all {
            for (index, root) in roots
                .iter()
                .enumerate()
                .filter(|(i, _)| !same_root || *i != 1)
            {
                for name in logs_at(root)? {
                    if index == 0 || !shared_log(&name) {
                        targets.insert((index, name), true);
                    }
                }
            }
        }
        for reference in refs {
            let mut found = None;
            for name in log_candidates(reference.as_ref()) {
                let index = usize::from(!same_root && !shared_log(&name));
                let path = log_path(&name);
                if roots[index].lstat(&path)?.is_some() {
                    found = Some((index, name));
                    break;
                }
            }
            let target = found.ok_or_else(|| Error::InvalidRefName(reference.to_vec()))?;
            targets.entry(target).or_insert(false);
        }

        let references = self.inner.query_refs(|_| true, true)?;
        let head_roots: Vec<ObjectId> = references
            .iter()
            .map(|reference| reference.oid.into())
            .collect();
        let mut plans = Vec::new();
        let mut total = 0usize;
        for ((index, name), all) in targets {
            let root = &roots[index];
            let path = log_path(&name);
            let before = store::read_optional(root, &path, LOG_LIMIT)?.ok_or_else(changed)?;
            let tip = self.files_tip(root, &name)?;
            let reach_roots = if name == b"HEAD" {
                head_roots.clone()
            } else {
                tip.id.into_iter().collect()
            };
            let original: Vec<_> = before.split_inclusive(|&byte| byte == b'\n').collect();
            let logs: Vec<_> = original
                .iter()
                .map(|line| parse_log(self.object_hash(), line))
                .collect::<Result<_, _>>()?;
            let outcome = planner.plan(&name, &logs, reach_roots, all)?;
            let mut after = Vec::new();
            let width = self.object_hash().byte_len() * 2;
            for (index, rewritten) in outcome.keep {
                let line = original[index];
                if let Some(old) = rewritten {
                    after.extend(old.to_string().bytes());
                    after.extend_from_slice(&line[width..]);
                } else {
                    after.extend_from_slice(line);
                }
            }
            let another_worktree_head =
                name == b"HEAD" && (index > 1 || (index == 0 && !same_root));
            let new_tip = if planner.options.dry_run || another_worktree_head {
                None
            } else {
                planner.update_target(&name, &tip, outcome.last)?
            };
            if !planner.options.dry_run && (before != after || new_tip.is_some()) {
                total = total
                    .saturating_add(before.len())
                    .saturating_add(after.len());
                if total > LOG_LIMIT * 4 {
                    return Err(store::Error::Limit("reflog expiration plan").into());
                }
                plans.push((index, name, path, before, after, tip, new_tip));
            }
        }
        for (index, name, path, before, after, tip, new_tip) in plans {
            let root = &roots[index];
            let mut reference = self.inner.lock_ref(root, &name)?;
            let mut log = LockFile::acquire_at(root, &path, crate::fsx::FsyncComponent::Reference)?;
            let confirm = || {
                if self.files_tip(root, &name)? != tip
                    || store::read_optional(root, &path, LOG_LIMIT)?.as_deref() != Some(&before)
                {
                    return Err(changed());
                }
                Ok(())
            };
            confirm()?;
            if before != after {
                log.write_all(&after)?;
                log.sync_content()?;
            }
            if let Some(new) = new_tip {
                reference.write_all(format!("{new}\n").as_bytes())?;
                reference.sync_content()?;
            }
            reference.confirm_ownership()?;
            log.confirm_ownership()?;
            failpoint("reflog-expire.before-publish")?;
            confirm()?;
            if before != after {
                log.publish_synced()?;
                failpoint("reflog-expire.files-log-published")?;
            }
            // Like a normal files update, the log is published first. A
            // retry with --updateref can finish from the retained log tip.
            if new_tip.is_some() {
                reference.publish_synced()?;
            }
        }
        Ok(())
    }

    fn files_tip(&self, root: &Anchor, name: &[u8]) -> Result<Tip, Error> {
        match read_loose(root, name, self.object_hash())? {
            Some(Loose::Direct(id)) => Ok(Tip {
                id: Some(id),
                symbolic: None,
            }),
            Some(Loose::Symbolic(target)) => Ok(Tip {
                id: resolve_optional(self, &target)?,
                symbolic: Some(target),
            }),
            None if shared_log(name) => Ok(Tip {
                id: resolve_optional(self, name)?,
                symbolic: None,
            }),
            None => Ok(Tip {
                id: None,
                symbolic: None,
            }),
        }
    }
}

fn table_error(error: reftable::Error) -> Error {
    match error {
        reftable::Error::Filesystem(error) => error,
        error => Error::Other(Box::new(error)),
    }
}

fn resolve_optional(repo: &Repository, name: &[u8]) -> Result<Option<ObjectId>, Error> {
    match repo.resolve(BStr::new(name)) {
        Ok(id) => Ok(Some(id)),
        Err(Error::Store(error)) if matches!(*error, store::Error::MissingRef(_)) => Ok(None),
        Err(error) => Err(error),
    }
}

fn changed() -> Error {
    store_corrupt("Reflog or reference changed during expiration")
}

fn log_path(name: &[u8]) -> Vec<u8> {
    [b"logs/".as_slice(), name].concat()
}

fn logs_at(root: &Anchor) -> Result<Vec<Vec<u8>>, Error> {
    let Some(meta) = root.lstat(b"logs")? else {
        return Ok(Vec::new());
    };
    if meta.kind != Kind::Dir {
        return Err(Error::InvalidPath(b"logs".to_vec()));
    }
    let mut paths = vec![b"logs".to_vec()];
    let mut names = Vec::new();
    let mut work = 0;
    while let Some(dir) = paths.pop() {
        for (leaf, kind) in root.read_dir(&dir)? {
            work += 1;
            if work > GraphLimits::default().max_commits {
                return Err(store::Error::Limit("reflog names").into());
            }
            let path = [&dir[..], b"/", &leaf].concat();
            if kind == Kind::Dir {
                paths.push(path);
                continue;
            }
            let name = &path[b"logs/".len()..];
            if crate::reflog::valid_log_name(name) {
                if !matches!(kind, Kind::File { .. }) {
                    return Err(Error::InvalidPath(path));
                }
                names.push(name.to_vec());
            }
        }
    }
    Ok(names)
}

#[derive(PartialEq, Eq)]
struct Tip {
    id: Option<ObjectId>,
    symbolic: Option<Vec<u8>>,
}

struct Plan {
    keep: Vec<(usize, Option<ObjectId>)>,
    last: Option<ObjectId>,
}

struct Planner<'a> {
    delete: Option<usize>,
    options: &'a ExpireOptions,
    hash: HashKind,
    walk: QueryWalk,
    reader: ReadSession<&'a ObjectDatabase>,
    shallow: HashSet<ObjectId>,
    complete: HashMap<(ObjectId, crate::ObjectKind), bool>,
    // Validated direct commits only. Membership proves nothing about parents.
    creation_tips: HashSet<ObjectId>,
    reach: Option<(ObjectId, HashSet<ObjectId>)>,
    head_roots: Option<HashSet<ObjectId>>,
    decisions: Vec<ExpireDecision>,
    work: usize,
    objects: Option<Anchor>,
}

impl Planner<'_> {
    fn plan(
        &mut self,
        name: &[u8],
        logs: &[LogUpdate],
        roots: Vec<ObjectId>,
        all: bool,
    ) -> Result<Plan, Error> {
        let (expire, unreachable) = self.options.cutoffs(name);
        let mut keep = Vec::new();
        let mut last = None;
        for (index, log) in logs.iter().enumerate() {
            let old: ObjectId = Oid::from_bytes(self.hash, &log.old)?.into();
            let new: ObjectId = Oid::from_bytes(self.hash, &log.new)?.into();
            let effective_old = if self.options.rewrite {
                last.unwrap_or(ObjectId::null(self.hash))
            } else {
                old
            };
            let prune = if let Some(ordinal) = self.delete {
                logs.len() - 1 - index == ordinal
            } else {
                expire.includes(log.seconds)
                    || self.options.stale_fix
                        && (!self.complete_commit(effective_old)? || !self.complete_commit(new)?)
                    || unreachable.includes(log.seconds)
                        && self.unreachable(name == b"HEAD", &roots, [effective_old, new])?
            };
            if self.options.verbose {
                self.decisions.push(ExpireDecision {
                    message: log
                        .message
                        .strip_suffix(b"\n")
                        .unwrap_or(&log.message)
                        .to_vec(),
                    keep: !prune,
                    all,
                });
            }
            if !prune {
                keep.push((index, (effective_old != old).then_some(effective_old)));
                last = Some(new);
            }
        }
        Ok(Plan { keep, last })
    }

    fn unreachable(
        &mut self,
        head: bool,
        roots: &[ObjectId],
        ends: [ObjectId; 2],
    ) -> Result<bool, Error> {
        let reached = if head {
            if self.head_roots.is_none() {
                self.head_roots = Some(self.reached(roots)?);
            }
            self.head_roots.as_ref()
        } else if let Some(root) = roots.first().copied() {
            if self.reach.as_ref().is_none_or(|(tip, _)| *tip != root) {
                // Creation of a still-current branch names only its own tip.
                // Validate the direct commit, without walking the same shared
                // ancestry once per remote ref. Tags and missing tips still
                // need the ordinary peeling and reachability rules.
                if ends[0].is_null() && ends[1] == root {
                    if self.creation_tips.contains(&root) {
                        return Ok(false);
                    }
                    match self.reader.read(root.oid()) {
                        Ok(object) if object.kind == ObjectKind::Commit => {
                            self.walk.node(root)?;
                            self.creation_tips.insert(root);
                            return Ok(false);
                        }
                        Ok(_) | Err(store::Error::MissingObject(_)) => {}
                        Err(error) => return Err(error.into()),
                    }
                }
                self.reach = Some((root, self.reached(roots)?));
            }
            self.reach.as_ref().map(|(_, reached)| reached)
        } else {
            None
        };
        Ok(reached.is_none_or(|set| {
            set.is_empty() || ends.iter().any(|end| !end.is_null() && !set.contains(end))
        }))
    }

    fn reached(&mut self, roots: &[ObjectId]) -> Result<HashSet<ObjectId>, Error> {
        let mut commits = Vec::new();
        for root in roots {
            match self.reader.peel(root.oid(), None) {
                Ok((id, object)) if object.kind == ObjectKind::Commit => commits.push(id.into()),
                Ok(_) | Err(store::Error::MissingObject(_)) => {}
                Err(error) => return Err(error.into()),
            }
        }
        self.walk.reachable(commits)
    }

    fn complete_commit(&mut self, id: ObjectId) -> Result<bool, Error> {
        if id.is_null() {
            return Ok(true);
        }
        let start = (id, crate::ObjectKind::Commit);
        let mut stack = vec![(start, None::<Vec<(ObjectId, crate::ObjectKind)>>)];
        let mut active = HashSet::new();
        while let Some(((id, kind), links)) = stack.pop() {
            if self.complete.contains_key(&(id, kind)) {
                continue;
            }
            if let Some(links) = links {
                let valid = links
                    .iter()
                    .all(|link| self.complete.get(link) == Some(&true));
                self.complete.insert((id, kind), valid);
                active.remove(&(id, kind));
                continue;
            }
            if !active.insert((id, kind)) {
                return Err(Error::GraphCycle);
            }
            let object = match self.reader.read(id.oid()) {
                Ok(object) if object.kind == kind.kernel() => object,
                Ok(_) | Err(store::Error::MissingObject(_)) => {
                    self.complete.insert((id, kind), false);
                    active.remove(&(id, kind));
                    continue;
                }
                Err(error) => return Err(error.into()),
            };
            let mut links = crate::transport::object_links(self.hash, &object)
                .map_err(|error| Error::Other(Box::new(error)))?;
            if self.shallow.contains(&id) {
                links.retain(|(_, kind)| *kind != ObjectKind::Commit);
            }
            self.work = self.work.saturating_add(links.len() + 1);
            if self.work > GraphLimits::default().max_parent_links {
                return Err(store::Error::Limit("reflog stale-fix object links").into());
            }
            let links: Vec<_> = links
                .into_iter()
                .map(|(id, kind)| (id.into(), kind.into()))
                .collect();
            stack.push(((id, kind), Some(links.clone())));
            stack.extend(links.into_iter().map(|link| (link, None)));
        }
        Ok(self.complete.get(&start) == Some(&true))
    }

    fn update_target(
        &mut self,
        name: &[u8],
        tip: &Tip,
        last: Option<ObjectId>,
    ) -> Result<Option<ObjectId>, Error> {
        let Some(last) = last.filter(|id| !id.is_null() && Some(*id) != tip.id) else {
            return Ok(None);
        };
        if !self.options.update_ref || tip.symbolic.is_some() || tip.id.is_none() {
            return Ok(None);
        }
        let object = self.reader.read(last.oid())?;
        if (name == b"HEAD" || name.starts_with(b"refs/heads/"))
            && object.kind != ObjectKind::Commit
        {
            return Err(Error::UnexpectedKind {
                expected: ObjectKind::Commit.into(),
                actual: object.kind.into(),
            });
        }
        if let Some(objects) = &self.objects {
            super::object::existing_loose(objects, &last)?;
        }
        Ok(Some(last))
    }

    fn table(&mut self, table: &mut Table, update: u64, names: &[&BStr]) -> Result<bool, Error> {
        let mut groups = BTreeMap::<Vec<u8>, Vec<usize>>::new();
        for (index, row) in table.logs.iter().enumerate() {
            let (name, _) = split_log_key(&row.key).map_err(|error| table_error(error.into()))?;
            if matches!(row.record, Record::Log(Some(_))) {
                groups.entry(name.to_vec()).or_default().push(index);
            }
        }
        let mut selected = BTreeMap::new();
        if self.options.all {
            selected.extend(groups.keys().map(|name| (name.clone(), true)));
        }
        for name in names {
            let candidate = log_candidates(name.as_ref())
                .find(|name| groups.contains_key(name))
                .ok_or_else(|| Error::InvalidRefName(name.to_vec()))?;
            selected.entry(candidate).or_insert(false);
        }
        let refs: BTreeMap<_, _> = table
            .refs
            .iter()
            .filter_map(|entry| match &entry.record {
                Record::Ref { value, .. } => Some((entry.key.as_slice(), value)),
                Record::Log(_) | Record::Object(_) | Record::Index(_) => None,
            })
            .collect();
        let head_roots = refs
            .keys()
            .filter(|name| name.starts_with(b"refs/"))
            .map(|name| self.table_tip(&refs, name).map(|tip| tip.id))
            .collect::<Result<Vec<_>, _>>()?
            .into_iter()
            .flatten()
            .collect::<Vec<_>>();
        let mut updates = Vec::new();
        let mut removed = BTreeSet::new();
        let mut changed = false;
        for (name, all) in selected {
            let indices: Vec<_> = groups[&name].iter().rev().copied().collect();
            let logs = indices
                .iter()
                .map(|&index| match &table.logs[index].record {
                    Record::Log(Some(log)) => Ok(log.clone()),
                    Record::Ref { .. } | Record::Log(_) | Record::Object(_) | Record::Index(_) => {
                        Err(store_corrupt("Invalid reftable log record"))
                    }
                })
                .collect::<Result<Vec<_>, _>>()?;
            let tip = self.table_tip(&refs, &name)?;
            let roots = if name == b"HEAD" {
                head_roots.clone()
            } else {
                tip.id.into_iter().collect()
            };
            let outcome = self.plan(&name, &logs, roots, all)?;
            if self.options.dry_run {
                continue;
            }
            if let Some(id) = self.update_target(&name, &tip, outcome.last)? {
                updates.push(Entry {
                    key: name,
                    record: Record::Ref {
                        update,
                        value: RefValue::Direct(id.as_bytes().to_vec()),
                    },
                });
            }
            let mut keep = outcome.keep.into_iter().peekable();
            for (slot, index) in indices.into_iter().enumerate() {
                if keep.peek().is_some_and(|(position, _)| *position == slot) {
                    if let Some((_, Some(old))) = keep.next()
                        && let Record::Log(Some(log)) = &mut table.logs[index].record
                    {
                        log.old = old.as_bytes().to_vec();
                        changed = true;
                    }
                } else {
                    removed.insert(index);
                }
            }
        }
        if !updates.is_empty() {
            let names: BTreeSet<_> = updates.iter().map(|entry| entry.key.as_slice()).collect();
            table.refs.retain(|row| !names.contains(row.key.as_slice()));
            table.refs.extend(updates);
            changed = true;
        }
        if !removed.is_empty() {
            let mut index = 0;
            table.logs.retain(|_| {
                let keep = !removed.contains(&index);
                index += 1;
                keep
            });
            changed = true;
        }
        Ok(changed)
    }

    fn table_tip<'a>(
        &self,
        refs: &BTreeMap<&[u8], &'a RefValue>,
        mut name: &'a [u8],
    ) -> Result<Tip, Error> {
        let mut symbolic = None;
        for _ in 0..64 {
            match refs.get(name) {
                Some(RefValue::Symbolic(target)) => {
                    symbolic.get_or_insert_with(|| target.to_vec());
                    name = target;
                }
                Some(RefValue::Direct(id) | RefValue::Peeled(id, _)) => {
                    return Ok(Tip {
                        id: Some(Oid::from_bytes(self.hash, id)?.into()),
                        symbolic,
                    });
                }
                Some(RefValue::Deletion) | None => return Ok(Tip { id: None, symbolic }),
            }
        }
        Err(store::Error::RefCycle.into())
    }
}
