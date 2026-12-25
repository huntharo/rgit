//! Local remote definitions and standard tracking configuration.

use std::collections::{BTreeMap, BTreeSet};

use rgit_kernel::{oid::Oid, refname::validate_refname, reftable::log_key};

use crate::{
    Error,
    reftable::{self, Entry as TableEntry, Record, RefValue, Stack, Table, split_log_key},
    store::config::Config,
};

use super::{
    branch::{
        LocalRepository, WorkflowError, boxed, direct, join, preflight_path, read, sync_parent,
    },
    config::{Edit, append, assignment, header},
    failpoint,
    refs::{Loose, create_ref_dirs, read_loose},
};

#[derive(Default)]
pub struct RemoteUrls {
    pub fetch: Vec<Vec<u8>>,
    pub push: Vec<Vec<u8>>,
}

impl LocalRepository {
    pub fn remotes(&self) -> Result<BTreeMap<Vec<u8>, RemoteUrls>, Error> {
        let config = self.local_config()?;
        let mut remotes = BTreeMap::<_, RemoteUrls>::new();
        for entry in config.entries() {
            if entry.section.as_ref() != b"remote" {
                continue;
            }
            let Some(name) = &entry.subsection else {
                continue;
            };
            let urls = remotes.entry(name.to_vec()).or_default();
            let value = entry.value.clone().unwrap_or_default();
            match entry.name.as_slice() {
                b"url" => urls.fetch.push(value),
                b"pushurl" => urls.push.push(value),
                _ => {}
            }
        }
        Ok(remotes)
    }

    pub fn add_remote(&self, name: &[u8], url: &[u8]) -> Result<(), Error> {
        validate_remote(name)?;
        self.edit_config(|config| {
            require_remote(config, name, false)?;
            let fetch = [b"+refs/heads/*:refs/remotes/", name, b"/*"].concat();
            let data = [
                header(b"remote", Some(name))?.as_slice(),
                b"\n\t",
                &assignment(b"url", url)?,
                b"\n\t",
                &assignment(b"fetch", &fetch)?,
                b"\n",
            ]
            .concat();
            Ok(vec![append(config, data)])
        })?;
        Ok(())
    }

    pub fn set_remote_url(&self, name: &[u8], url: &[u8]) -> Result<(), Error> {
        validate_remote(name)?;
        self.edit_config(|config| {
            require_remote(config, name, true)?;
            let value = assignment(b"url", url)?;
            for (entry, span) in config.entries().iter().zip(&config.variables) {
                if entry.section.as_ref() == b"remote"
                    && entry.subsection.as_deref() == Some(name)
                    && entry.name == b"url"
                {
                    return Ok(vec![(span.clone(), value)]);
                }
            }
            let data = [
                header(b"remote", Some(name))?.as_slice(),
                b"\n\t",
                &value,
                b"\n",
            ]
            .concat();
            Ok(vec![append(config, data)])
        })?;
        Ok(())
    }

    /// Replace (or with `add`, extend) `remote.<name>.fetch` with one
    /// standard tracking refspec per branch name or glob, under `config.lock`.
    pub fn set_remote_branches(
        &self,
        name: &[u8],
        branches: &[&[u8]],
        add: bool,
    ) -> Result<(), Error> {
        validate_remote(name)?;
        let mut lines = Vec::new();
        for branch in branches {
            let source = [b"refs/heads/".as_slice(), branch].concat();
            let target = [b"refs/remotes/", name, b"/", branch].concat();
            let sample = |name: &[u8]| {
                name.iter()
                    .map(|&byte| if byte == b'*' { b'x' } else { byte })
                    .collect::<Vec<_>>()
            };
            if branch.is_empty()
                || branch.iter().filter(|&&byte| byte == b'*').count() > 1
                || validate_refname(&sample(&source)).is_err()
                || validate_refname(&sample(&target)).is_err()
            {
                return Err(Error::InvalidRefName(branch.to_vec()));
            }
            let spec = [b"+", source.as_slice(), b":", &target].concat();
            lines.extend_from_slice(b"\t");
            lines.extend_from_slice(&plain_assignment(b"fetch", &spec)?);
            lines.push(b'\n');
        }
        self.edit_config(|config| {
            require_remote(config, name, true)?;
            let raw = config.raw();
            let line_of = |range: &std::ops::Range<usize>| {
                let start = raw[..range.start]
                    .iter()
                    .rposition(|&byte| byte == b'\n')
                    .map_or(0, |index| index + 1);
                let start = if raw[start..range.start]
                    .iter()
                    .all(|&byte| byte == b' ' || byte == b'\t')
                {
                    start
                } else {
                    range.start
                };
                let end = raw[range.end..]
                    .iter()
                    .position(|&byte| byte == b'\n')
                    .map_or(raw.len(), |index| range.end + index + 1);
                start..end
            };
            let mut edits: Vec<Edit> = Vec::new();
            let mut insert = None;
            for ((section, subsection), span) in &config.headers {
                if section.as_ref() == b"remote" && subsection.as_deref() == Some(name) {
                    insert = Some(line_of(span).end);
                }
            }
            for (entry, span) in config.entries().iter().zip(&config.variables) {
                if entry.section.as_ref() != b"remote" || entry.subsection.as_deref() != Some(name)
                {
                    continue;
                }
                let line = line_of(span);
                insert = Some(line.end);
                if !add && entry.name == b"fetch" {
                    edits.push((line, Vec::new()));
                }
            }
            let insert = insert.ok_or_else(|| WorkflowError::Conflict(name.to_vec()))?;
            let mut bytes = lines;
            if insert != 0 && raw.get(insert - 1) != Some(&b'\n') {
                bytes.insert(0, b'\n');
            }
            edits.push((insert..insert, bytes));
            Ok(edits)
        })?;
        Ok(())
    }

    pub fn remove_remote(&self, name: &[u8]) -> Result<(), Error> {
        self.change_remote(name, None)
    }

    pub fn rename_remote(&self, name: &[u8], new: &[u8]) -> Result<(), Error> {
        validate_remote(new)?;
        if name == new {
            return Err(WorkflowError::Conflict(new.to_vec()).into());
        }
        self.change_remote(name, Some(new))
    }

    fn change_remote(&self, name: &[u8], new: Option<&[u8]>) -> Result<(), Error> {
        validate_remote(name)?;
        self.edit_config_with(
            |config| {
                require_remote(config, name, true)?;
                if let Some(new) = new {
                    require_remote(config, new, false)?;
                }
                let old_prefix = [b"refs/remotes/", name, b"/"].concat();
                let new_prefix = new.map(|new| [b"refs/remotes/", new, b"/"].concat());
                let tracking = Tracking::plan(self, &old_prefix, new_prefix.as_deref())?;
                let mut edits: Vec<Edit> = Vec::new();
                for ((section, subsection), span) in &config.headers {
                    if section.as_ref() == b"remote" && subsection.as_deref() == Some(name) {
                        let replacement =
                            new.map(|new| header(b"remote", Some(new))).transpose()?;
                        edits.push((span.clone(), replacement.unwrap_or_default()));
                    }
                }
                for (entry, span) in config.entries().iter().zip(&config.variables) {
                    let section = entry.section.as_ref();
                    let subsection = entry.subsection.as_deref();
                    if section == b"remote"
                        && entry.name == b"fetch"
                        && let Some(spec) = &entry.value
                        && let Some(colon) = spec.iter().position(|&byte| byte == b':')
                        && !spec[colon + 1..].is_empty()
                    {
                        let in_namespace = spec[colon + 1..].starts_with(&old_prefix);
                        if (subsection == Some(name)) != in_namespace {
                            return Err(Error::UnsupportedCapability(
                                "custom or shared remote tracking namespace",
                            ));
                        }
                    }
                    if section == b"remote" && subsection == Some(name) {
                        match new {
                            None => edits.push((span.clone(), Vec::new())),
                            Some(new) if entry.name == b"fetch" => {
                                let Some(value) = &entry.value else {
                                    continue;
                                };
                                if let Some(colon) = value.iter().position(|&byte| byte == b':')
                                    && let Some(suffix) =
                                        value[colon + 1..].strip_prefix(old_prefix.as_slice())
                                {
                                    let replacement =
                                        [&value[..=colon], b"refs/remotes/", new, b"/", suffix]
                                            .concat();
                                    edits.push((span.clone(), assignment(b"fetch", &replacement)?));
                                }
                            }
                            Some(_) => {}
                        }
                    } else if section == b"branch"
                        && (entry.name == b"remote" || entry.name == b"pushremote")
                        && entry.value.as_deref() == Some(name)
                    {
                        let replacement =
                            new.map(|new| assignment(&entry.name, new)).transpose()?;
                        edits.push((span.clone(), replacement.unwrap_or_default()));
                    } else if new.is_none()
                        && section == b"branch"
                        && entry.name == b"merge"
                        && config
                            .get(b"branch", subsection, b"remote")
                            .and_then(|remote| remote.value.as_deref())
                            == Some(name)
                    {
                        edits.push((span.clone(), Vec::new()));
                    } else if section == b"remote"
                        && subsection.is_none()
                        && entry.name == b"pushdefault"
                        && entry.value.as_deref() == Some(name)
                    {
                        let replacement =
                            new.map(|new| assignment(&entry.name, new)).transpose()?;
                        edits.push((span.clone(), replacement.unwrap_or_default()));
                    }
                }
                Ok((edits, tracking))
            },
            |tracking| tracking.publish(self),
        )?;
        Ok(())
    }
}

/// `name = value` without quotes when Git would write the value bare.
fn plain_assignment(name: &[u8], value: &[u8]) -> Result<Vec<u8>, Error> {
    if value
        .iter()
        .all(|&byte| byte.is_ascii_graphic() && !b"\"\\#;".contains(&byte))
    {
        Ok([name, b" = ", value].concat())
    } else {
        assignment(name, value)
    }
}

fn validate_remote(name: &[u8]) -> Result<(), Error> {
    let tracking = [b"refs/remotes/", name, b"/HEAD"].concat();
    if name.is_empty() || name.starts_with(b"-") || validate_refname(&tracking).is_err() {
        return Err(Error::InvalidRefName(name.to_vec()));
    }
    Ok(())
}

fn require_remote(config: &Config, name: &[u8], present: bool) -> Result<(), Error> {
    let found = config.headers.iter().any(|((section, subsection), _)| {
        section.as_ref() == b"remote" && subsection.as_deref() == Some(name)
    });
    if found != present {
        return Err(WorkflowError::Conflict(name.to_vec()).into());
    }
    Ok(())
}

const LOG_LIMIT: usize = 32 * 1024 * 1024;

enum Tracking {
    Files(FilesTracking),
    Reftable(TableTracking),
}

impl Tracking {
    fn plan(repo: &LocalRepository, source: &[u8], dest: Option<&[u8]>) -> Result<Self, Error> {
        if let Some(stack) = repo.store.transport_reftable()? {
            Ok(Self::Reftable(TableTracking::plan(
                repo, stack, source, dest,
            )?))
        } else {
            Ok(Self::Files(FilesTracking::plan(repo, source, dest)?))
        }
    }

    fn publish(&self, repo: &LocalRepository) -> Result<(), Error> {
        match self {
            Self::Files(tracking) => tracking.publish(repo),
            Self::Reftable(tracking) => tracking.publish(),
        }
    }
}

#[derive(PartialEq, Eq)]
struct TrackingRows {
    refs: Vec<TableEntry>,
    logs: Vec<TableEntry>,
}

struct TableTracking {
    stack: Stack,
    source: Vec<u8>,
    destination: Option<Vec<u8>>,
    old: TrackingRows,
    new: TrackingRows,
}

impl TrackingRows {
    fn read(table: &Table, prefix: &[u8]) -> Self {
        let lower = |rows: &[TableEntry]| rows.partition_point(|row| row.key.as_slice() < prefix);
        let collect = |rows: &[TableEntry]| {
            rows[lower(rows)..]
                .iter()
                .take_while(|row| row.key.starts_with(prefix))
                .filter(|row| {
                    !matches!(
                        row.record,
                        Record::Ref {
                            value: RefValue::Deletion,
                            ..
                        } | Record::Log(None)
                    )
                })
                .cloned()
                .collect()
        };
        Self {
            refs: collect(&table.refs),
            logs: collect(&table.logs),
        }
    }

    fn is_empty(&self) -> bool {
        self.refs.is_empty() && self.logs.is_empty()
    }
}

impl TableTracking {
    fn plan(
        repo: &LocalRepository,
        stack: Stack,
        source: &[u8],
        dest: Option<&[u8]>,
    ) -> Result<Self, Error> {
        let snapshot = stack
            .snapshot()
            .map_err(boxed)?
            .ok_or(WorkflowError::Malformed("missing reftable stack"))?;
        let old = TrackingRows::read(&snapshot, source);
        let mut new = TrackingRows {
            refs: Vec::new(),
            logs: Vec::new(),
        };
        if let Some(dest) = dest {
            if !TrackingRows::read(&snapshot, dest).is_empty() {
                return Err(WorkflowError::Conflict(dest.to_vec()).into());
            }
            let rename = |name: &[u8]| -> Result<Vec<u8>, Error> {
                let suffix = name
                    .strip_prefix(source)
                    .ok_or(Error::UnsupportedCapability(
                        "remote symref outside tracking namespace",
                    ))?;
                let target = [dest, suffix].concat();
                validate_refname(&target).map_err(|_| Error::InvalidRefName(target.clone()))?;
                Ok(target)
            };
            for row in &old.refs {
                let Record::Ref { value, update } = &row.record else {
                    return Err(WorkflowError::Malformed("remote tracking record").into());
                };
                let value = match value {
                    RefValue::Symbolic(target) => RefValue::Symbolic(rename(target)?),
                    RefValue::Direct(id) | RefValue::Peeled(id, _) => {
                        repo.sync_object(Oid::from_bytes(repo.hash(), id)?)?;
                        value.clone()
                    }
                    RefValue::Deletion => {
                        return Err(WorkflowError::Malformed("remote tracking record").into());
                    }
                };
                new.refs.push(TableEntry {
                    key: rename(&row.key)?,
                    record: Record::Ref {
                        value,
                        update: *update,
                    },
                });
            }
            for row in &old.logs {
                let (name, update) = split_log_key(&row.key).map_err(boxed)?;
                new.logs.push(TableEntry {
                    key: log_key(&rename(name)?, update).map_err(boxed)?,
                    record: row.record.clone(),
                });
            }
        }
        Ok(Self {
            stack,
            source: source.to_vec(),
            destination: dest.map(<[u8]>::to_vec),
            old,
            new,
        })
    }

    fn publish(&self) -> Result<(), Error> {
        if self.old.is_empty() {
            return Ok(());
        }
        self.stack
            .edit_snapshot(|table, update| {
                if TrackingRows::read(table, &self.source) != self.old
                    || self
                        .destination
                        .as_ref()
                        .is_some_and(|dest| !TrackingRows::read(table, dest).is_empty())
                {
                    return Err(reftable::Error::Conflict(self.source.clone()));
                }
                let keep = |row: &TableEntry| {
                    !row.key.starts_with(&self.source)
                        && !self
                            .destination
                            .as_ref()
                            .is_some_and(|dest| row.key.starts_with(dest))
                };
                table.refs.retain(keep);
                table.logs.retain(keep);
                for row in &self.new.refs {
                    let mut row = row.clone();
                    if let Record::Ref { update: index, .. } = &mut row.record {
                        *index = update;
                    }
                    table.refs.push(row);
                }
                table.logs.extend(self.new.logs.iter().cloned());
                failpoint("remote.refs-locked")?;
                Ok(true)
            })
            .map_err(boxed)
    }
}

struct FilesTracking {
    source: Vec<u8>,
    refs: Vec<TrackingRef>,
}

struct TrackingRef {
    old: Vec<u8>,
    new: Option<Vec<u8>>,
    value: Loose,
    log: Option<Vec<u8>>,
}

impl FilesTracking {
    fn plan(repo: &LocalRepository, source: &[u8], dest: Option<&[u8]>) -> Result<Self, Error> {
        let mut refs = Vec::new();
        for reference in repo.store.references()? {
            let Some(suffix) = reference.name.strip_prefix(source) else {
                if dest.is_some_and(|dest| reference.name.starts_with(dest)) {
                    return Err(WorkflowError::Conflict(reference.name).into());
                }
                continue;
            };
            let new = dest.map(|dest| [dest, suffix].concat());
            let old = reference.name;
            let value = read_loose(&repo.common, &old, repo.hash())?
                .unwrap_or(Loose::Direct(reference.oid.into()));
            if let (Some(dest), Loose::Symbolic(target)) = (dest, &value) {
                let rest = target
                    .strip_prefix(source)
                    .ok_or(Error::UnsupportedCapability(
                        "remote symref outside tracking namespace",
                    ))?;
                validate_refname(&[dest, rest].concat())?;
            }
            if let Some(new) = &new {
                validate_refname(new)?;
                preflight_path(&repo.common, new)?;
                let log = join(b"logs", new);
                preflight_path(&repo.common, &log)?;
                if repo.common.lstat(&log)?.is_some() {
                    return Err(WorkflowError::Conflict(log).into());
                }
                repo.sync_object(reference.oid)?;
            }
            let log_name = join(b"logs", &old);
            preflight_path(&repo.common, &log_name)?;
            let log = read(&repo.common, &log_name, LOG_LIMIT)?;
            refs.push(TrackingRef {
                old,
                new,
                value,
                log,
            });
        }
        if dest.is_some() {
            let direct_names: BTreeSet<_> = refs
                .iter()
                .filter_map(|entry| {
                    matches!(entry.value, Loose::Direct(_)).then_some(entry.old.as_slice())
                })
                .collect();
            for entry in &refs {
                if let Loose::Symbolic(target) = &entry.value
                    && !direct_names.contains(target.as_slice())
                {
                    return Err(Error::UnsupportedCapability(
                        "indirect remote tracking symref",
                    ));
                }
            }
        }
        Ok(Self {
            source: source.to_vec(),
            refs,
        })
    }

    fn publish(&self, repo: &LocalRepository) -> Result<(), Error> {
        if self.refs.is_empty() {
            return Ok(());
        }
        let mut guards = BTreeMap::new();
        let mut destinations = BTreeMap::new();
        let mut paths = BTreeSet::new();
        for entry in &self.refs {
            paths.insert(entry.old.clone());
            if entry.log.is_some() {
                paths.insert(join(b"logs", &entry.old));
            }
            if let Some(new) = &entry.new {
                let bytes = match &entry.value {
                    Loose::Direct(id) => direct(id.oid())?,
                    Loose::Symbolic(target) => {
                        let end = new.len() - (entry.old.len() - self.source.len());
                        let suffix = target.strip_prefix(self.source.as_slice()).ok_or(
                            Error::UnsupportedCapability(
                                "remote symref outside tracking namespace",
                            ),
                        )?;
                        [b"ref: ", &new[..end], suffix, b"\n"].concat()
                    }
                };
                destinations.insert(new.clone(), bytes);
                if let Some(log) = &entry.log {
                    destinations.insert(join(b"logs", new), log.clone());
                }
            }
        }
        paths.extend(destinations.keys().cloned());
        for path in paths {
            create_ref_dirs(&repo.common, &path)?;
            guards.insert(path.clone(), repo.store.lock_ref(&repo.common, &path)?);
        }
        let mut packed = repo.store.lock_ref(&repo.common, b"packed-refs")?;
        let table = repo.packed()?;
        for entry in &self.refs {
            let value = read_loose(&repo.common, &entry.old, repo.hash())?
                .or_else(|| table.value(&entry.old).map(|id| Loose::Direct(id.into())));
            let log = read(&repo.common, &join(b"logs", &entry.old), LOG_LIMIT)?;
            if value.as_ref() != Some(&entry.value) || log != entry.log {
                return Err(WorkflowError::Conflict(entry.old.clone()).into());
            }
        }
        let current: BTreeSet<_> = repo
            .store
            .references()?
            .into_iter()
            .filter(|entry| entry.name.starts_with(&self.source))
            .map(|entry| entry.name)
            .collect();
        if !current.iter().eq(self.refs.iter().map(|entry| &entry.old)) {
            return Err(WorkflowError::Conflict(self.source.clone()).into());
        }
        for (name, bytes) in &destinations {
            let lock = guards
                .get_mut(name)
                .ok_or_else(|| WorkflowError::Conflict(name.clone()))?;
            if repo.common.lstat(name)?.is_some() || table.value(name).is_some() {
                return Err(WorkflowError::Conflict(name.clone()).into());
            }
            lock.write_all(bytes)?;
            lock.sync_content()?;
        }
        let old_names = self.refs.iter().map(|entry| entry.old.as_slice()).collect();
        let packed_changed = if let Some(bytes) = table.without_refs(&old_names) {
            packed.write_all(&bytes)?;
            packed.sync_content()?;
            true
        } else {
            false
        };
        failpoint("remote.refs-locked")?;
        packed.confirm_ownership()?;
        for lock in guards.values() {
            lock.confirm_ownership()?;
        }
        let publish = || {
            // Give every source a new name before removing any old name.
            for symbolic in [false, true] {
                for entry in &self.refs {
                    if matches!(entry.value, Loose::Symbolic(_)) != symbolic {
                        continue;
                    }
                    if let Some(name) = &entry.new {
                        guards
                            .remove(name)
                            .ok_or_else(|| WorkflowError::Conflict(name.clone()))?
                            .publish_synced()?;
                    }
                }
            }
            for name in destinations.keys() {
                if !name.starts_with(b"logs/") {
                    continue;
                }
                guards
                    .remove(name)
                    .ok_or_else(|| WorkflowError::Conflict(name.clone()))?
                    .publish_synced()?;
            }
            if packed_changed {
                packed.publish_synced()?;
            }
            // Symbolic remote HEADs go first so no remaining old symref
            // points at an old branch once its name is removed.
            for symbolic in [true, false] {
                for entry in &self.refs {
                    if matches!(entry.value, Loose::Symbolic(_)) != symbolic {
                        continue;
                    }
                    if repo.common.lstat(&entry.old)?.is_some() {
                        repo.common.unlink(&entry.old)?;
                        sync_parent(
                            &repo.common,
                            &entry.old,
                            crate::fsx::FsyncComponent::Reference,
                        )?;
                    }
                    if entry.log.is_some() {
                        let log = join(b"logs", &entry.old);
                        repo.common.unlink(&log)?;
                        sync_parent(&repo.common, &log, crate::fsx::FsyncComponent::Reference)?;
                    }
                }
            }
            Ok(())
        };
        publish().map_err(|source| {
            WorkflowError::Interrupted {
                stage: "remote-tracking reference publication began",
                source,
            }
            .into()
        })
    }
}
