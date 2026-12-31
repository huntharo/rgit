//! Native reftable stack for an explicitly selected Git directory and hash.
//!
//! Callers select the repository's reftable backend and ensure that new
//! object IDs refer to durable objects before publishing them here. Each physical
//! stack publishes its refs and logs together through one list rename.

mod file;
mod linked;
mod publication;
pub(crate) mod scan;
#[doc(hidden)]
pub use scan::{ScanIo, take_record_visits, take_scan_io};

use std::collections::{BTreeMap, BTreeSet, hash_map::RandomState};
use std::hash::BuildHasher;
use std::io::{self, Read, Write};
use std::path::Path;

use self::publication::{StagedList, stage_list, stage_list_names};
use crate::fsx::{Anchor, Kind, Root, file_id};
use crate::write::{LockFile, failpoint};
pub use rgit_kernel::reftable::{Entry, Hash, LogUpdate, Record, RefValue, Table, split_log_key};
use rgit_kernel::reftable::{
    Error as FormatError, Header, geometric_suffix, log_key, merge, validate_stack,
};

const DIR: &[u8] = b"reftable";
const LIST: &[u8] = b"tables.list";
const LOCK: &[u8] = b"tables.list.lock";
const REL_LIST: &[u8] = b"reftable/tables.list";

#[derive(Debug)]
pub enum Error {
    Filesystem(crate::Error),
    Format(FormatError),
    Compression(Box<dyn std::error::Error + Send + Sync>),
    EntryTooLarge,
    InvalidList,
    MissingTable(Vec<u8>),
    ChangedStack,
    InvalidBatch,
    Conflict(Vec<u8>),
    /// The update would leave `name` and `existing` nested as file and
    /// directory.
    Unavailable {
        name: Vec<u8>,
        existing: Vec<u8>,
    },
}

impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Filesystem(error) => error.fmt(f),
            Self::Format(error) => error.fmt(f),
            Self::Compression(error) => write!(f, "reftable zlib stream: {error}"),
            Self::EntryTooLarge => f.write_str("unable to compact stack: entry too large"),
            Self::InvalidList => f.write_str("invalid reftable tables.list"),
            Self::MissingTable(name) => {
                write!(f, "missing reftable {}", String::from_utf8_lossy(name))
            }
            Self::ChangedStack => f.write_str("reftable stack changed during observation"),
            Self::InvalidBatch => f.write_str("invalid reftable update batch"),
            Self::Conflict(name) => write!(
                f,
                "reftable compare-and-swap failed for {}",
                String::from_utf8_lossy(name)
            ),
            Self::Unavailable { name, existing } => write!(
                f,
                "'{}' exists; cannot create '{}'",
                String::from_utf8_lossy(existing),
                String::from_utf8_lossy(name)
            ),
        }
    }
}

impl std::error::Error for Error {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Filesystem(error) => Some(error),
            Self::Format(error) => Some(error),
            Self::Compression(error) => Some(error.as_ref()),
            _ => None,
        }
    }
}

impl From<crate::Error> for Error {
    fn from(error: crate::Error) -> Self {
        Self::Filesystem(error)
    }
}

impl From<io::Error> for Error {
    fn from(error: io::Error) -> Self {
        Self::Filesystem(error.into())
    }
}

impl From<FormatError> for Error {
    fn from(error: FormatError) -> Self {
        Self::Format(error)
    }
}

/// Compare the stored record directly, without dereferencing symbolic refs.
/// An absent or deleted ref compares equal to `None`.
#[derive(Clone, Debug)]
pub struct Change {
    pub name: Vec<u8>,
    pub expected: Option<RefValue>,
    pub value: RefValue,
}

#[derive(Clone, Debug)]
pub struct LogChange {
    pub name: Vec<u8>,
    pub value: Option<LogUpdate>,
}

pub struct Stack {
    lock_timeout: std::time::Duration,
    local: Option<Box<Stack>>,
    git: Anchor,
    hash: Hash,
}

struct Layer {
    name: Vec<u8>,
    size: u64,
    table: Table,
}

struct Plan<'a> {
    prefix: Vec<Layer>,
    header: Header,
    bytes: Vec<u8>,
    _inputs: Vec<LockFile<'a>>,
}

impl Stack {
    pub(crate) fn set_lock_timeout(&mut self, timeout: std::time::Duration) {
        self.lock_timeout = timeout;
        if let Some(local) = &mut self.local {
            local.lock_timeout = timeout;
        }
    }

    pub fn open(git_dir: &Path, hash: Hash) -> Result<Self, Error> {
        let git = Anchor::open(git_dir, Root::GitDir)?;
        git.sub(DIR)?;
        Ok(Self {
            lock_timeout: std::time::Duration::from_secs(1),
            git,
            hash,
            local: None,
        })
    }

    pub(crate) fn open_at(root: &Anchor, hash: Hash) -> Result<Self, Error> {
        root.sub(DIR)?;
        Ok(Self {
            lock_timeout: std::time::Duration::from_secs(1),
            git: root.clone(),
            hash,
            local: None,
        })
    }

    /// Install a complete snapshot into a private, empty reftable directory.
    pub(crate) fn install_snapshot(dir: &Anchor, table: &Table) -> Result<(), Error> {
        let bytes = file::encode(table)?;
        let lock = LockFile::acquire_at(dir, LIST, crate::fsx::FsyncComponent::Reference)?;
        publish(dir, lock, &[], table.header, &bytes)
    }

    /// Return the merged snapshot, including the latest tombstones and
    /// the original update index of each retained record.
    pub fn snapshot(&self) -> Result<Option<Table>, Error> {
        let Some(local) = &self.local else {
            return self.physical_snapshot();
        };
        let common = self.physical_snapshot()?.ok_or(Error::InvalidList)?;
        let private = local.physical_snapshot()?.ok_or(Error::InvalidList)?;
        linked::view(common, private).map(Some)
    }

    fn physical_snapshot(&self) -> Result<Option<Table>, Error> {
        let dir = self.git.sub(DIR)?;
        let mut list = read(&dir, LIST)?;
        for _ in 0..16 {
            match self.load(&dir, &list) {
                Ok(layers) => {
                    return Ok(merge(
                        &layers.iter().map(|layer| &layer.table).collect::<Vec<_>>(),
                    )?);
                }
                Err(error) if reload_after(&error) => {
                    let next = read(&dir, LIST)?;
                    if next == list {
                        return Err(error);
                    }
                    list = next;
                }
                Err(error) => return Err(error),
            }
        }
        Err(Error::ChangedStack)
    }

    /// A physical stack for HEAD and the three private namespaces. In
    /// the main worktree the same stack also owns the shared refs.
    fn worktree_stack(&self) -> &Self {
        self.local.as_deref().unwrap_or(self)
    }

    pub(crate) fn reference(&self, name: &[u8]) -> Result<Option<RefValue>, Error> {
        let stack = if crate::store::refs::is_per_worktree(name) {
            self.worktree_stack()
        } else {
            self
        };
        let (_, tables) = stack.physical_ref_tables()?;
        for table in tables.iter().rev() {
            if let Some(found) = table.find_exact(name)? {
                return Ok((found != scan::Found::Deletion).then(|| found.into_ref_value()));
            }
        }
        Ok(None)
    }

    /// Append a transaction and compact the geometric suffix in the same
    /// publication when its input tables are available for compaction.
    /// Returns the acknowledged update index.
    pub fn update(&self, changes: &[Change], logs: &[LogChange]) -> Result<u64, Error> {
        self.update_with(changes, logs, || Ok(()))
    }

    pub(crate) fn update_with(
        &self,
        changes: &[Change],
        logs: &[LogChange],
        before_publish: impl FnOnce() -> Result<(), Error>,
    ) -> Result<u64, Error> {
        if changes.is_empty() && logs.is_empty() {
            return Err(Error::InvalidBatch);
        }
        self.update_with_checks(changes, logs, &[], None, before_publish)?
            .ok_or(Error::InvalidBatch)
    }

    /// Whether this stack has a separate per-worktree local stack.
    pub(crate) fn is_linked(&self) -> bool {
        self.local.is_some()
    }

    /// Check read-only refs in the same locked snapshot as mutations. Scripting
    /// batches also check the resulting name space and retire deleted reflogs.
    pub(crate) fn update_scripting(
        &self,
        changes: &[Change],
        logs: &[LogChange],
        checks: &[(Vec<u8>, Option<RefValue>)],
        fold: bool,
        before_publish: impl FnOnce() -> Result<(), Error>,
    ) -> Result<(), Error> {
        self.update_with_checks(changes, logs, checks, Some(fold), before_publish)
            .map(drop)
    }

    /// Publish a validated, locked scripting snapshot. Only the geometric
    /// suffix needs owned records. A deleted log is masked by its exact
    /// old keys, never by rewriting unrelated layers.
    pub(crate) fn update_scripting_observed(
        &self,
        script: scan::Script<'_>,
        changes: &[Change],
        logs: &[LogChange],
        checks: &[(Vec<u8>, Option<RefValue>)],
        fold: bool,
        before_publish: impl FnOnce() -> Result<(), Error>,
    ) -> Result<(), Error> {
        debug_assert!(self.local.is_none());
        let scan::Script {
            tables: observed_tables,
            mut observed,
            list: observed_list,
            lock,
            logs: prior_logs,
        } = script;
        let dir = self.git.sub(DIR)?;
        let mut actual_value = |name: &[u8]| match observed.remove(name) {
            Some(value) => Ok(value),
            None => observed_tables
                .find(name)
                .map(|value| value.map(scan::Found::into_ref_value)),
        };
        for (name, expected) in checks {
            validate_name(name)?;
            let actual = actual_value(name)?;
            if actual.as_ref() != expected.as_ref() {
                return Err(Error::Conflict(name.clone()));
            }
        }
        let next_update = observed_tables
            .max_update()
            .checked_add(1)
            .ok_or(FormatError::UpdateRange)?;
        let table = if changes.is_empty() && logs.is_empty() {
            None
        } else {
            let mut refs = BTreeMap::new();
            for change in changes {
                validate_name(&change.name)?;
                if let RefValue::Symbolic(target) = &change.value {
                    validate_name(target)?;
                }
                if change.expected == Some(RefValue::Deletion)
                    || refs.contains_key(change.name.as_slice())
                {
                    return Err(Error::InvalidBatch);
                }
                let actual = actual_value(&change.name)?;
                if actual.as_ref() != change.expected.as_ref() {
                    return Err(Error::Conflict(change.name.clone()));
                }
                refs.insert(
                    change.name.as_slice(),
                    Entry {
                        key: change.name.clone(),
                        record: Record::Ref {
                            update: next_update,
                            value: change.value.clone(),
                        },
                    },
                );
            }
            if fold
                && changes
                    .iter()
                    .any(|change| change.value != RefValue::Deletion)
            {
                // Point lookups cannot detect differently cased aliases or
                // directory conflicts. Use the same locked view as the CAS.
                // Pure deletion batches cannot introduce a conflict.
                let live = observed_tables.rows(&[b""])?;
                check_namespaces(live.iter().map(|(name, _)| name), changes, true)?;
            }
            let mut log_entries = prepare_logs(logs, next_update)?;
            let appended = log_entries.len();
            for (key, live) in prior_logs {
                if live
                    && refs.get(split_log_key(&key)?.0).is_some_and(|entry| {
                        matches!(
                            entry.record,
                            Record::Ref {
                                value: RefValue::Deletion,
                                ..
                            }
                        )
                    })
                {
                    log_entries.push(Entry {
                        key,
                        record: Record::Log(None),
                    });
                }
            }
            if log_entries.len() != appended {
                log_entries.sort_unstable_by(|a, b| a.key.cmp(&b.key));
            }
            Some(Table {
                header: Header::unaligned(self.hash, next_update, next_update),
                refs: refs.into_values().collect(),
                logs: log_entries,
            })
        };

        let mut delta_bytes = table.as_ref().map(file::encode).transpose()?;
        check_lock(&dir, &lock)?;
        let Some(table) = table else {
            before_publish()?;
            if read(&dir, LIST)? != observed_list {
                return Err(Error::Conflict(LIST.to_vec()));
            }
            return Ok(());
        };
        let mut bytes = delta_bytes.take().ok_or(Error::InvalidBatch)?;
        let mut sizes: Vec<u64> = observed_tables
            .common
            .iter()
            .map(|t| t.file_len())
            .collect();
        sizes.push(bytes.len() as u64);
        let mut _input_locks = Vec::new();
        let mut start = observed_tables.common.len();
        let mut header = table.header;
        if let Some(candidate) = geometric_suffix(&sizes) {
            let names: Vec<&[u8]> = observed_tables.common[candidate..]
                .iter()
                .map(|t| t.name.as_slice())
                .collect();
            match lock_layer_names(&dir, &names) {
                Ok(inputs) => {
                    _input_locks = inputs;
                    let mut decoded = Vec::with_capacity(observed_tables.common.len() - candidate);
                    for layer in &observed_tables.common[candidate..] {
                        let raw = layer.full_bytes()?;
                        let t = file::decode(&raw)?;
                        if t.header.hash != self.hash {
                            return Err(FormatError::Hash.into());
                        }
                        decoded.push(t);
                    }
                    let tables: Vec<&Table> =
                        decoded.iter().chain(std::iter::once(&table)).collect();
                    let compacted = merge(&tables)?.ok_or(Error::InvalidBatch)?;
                    header = compacted.header;
                    bytes = file::encode(&compacted)?;
                    start = candidate;
                }
                Err(crate::Error::Locked(_)) => {}
                Err(error) => return Err(error.into()),
            }
        }
        before_publish()?;
        if read(&dir, LIST)? != observed_list {
            return Err(Error::Conflict(LIST.to_vec()));
        }
        let prefix: Vec<&[u8]> = observed_tables.common[..start]
            .iter()
            .map(|t| t.name.as_slice())
            .collect();
        publish_names(&dir, lock, &prefix, header, &bytes)
    }

    fn update_with_checks(
        &self,
        changes: &[Change],
        logs: &[LogChange],
        checks: &[(Vec<u8>, Option<RefValue>)],
        scripting: Option<bool>,
        before_publish: impl FnOnce() -> Result<(), Error>,
    ) -> Result<Option<u64>, Error> {
        if let Some(local) = &self.local {
            return self.update_linked(local, changes, logs, checks, scripting, before_publish);
        }
        let dir = self.git.sub(DIR)?;
        // A competing writer can replace the manifest and prune our
        // inputs during planning. Rebuild from scratch before any effect.
        for _ in 0..64 {
            let list = read(&dir, LIST)?;
            let plan = match self.plan_from_list(&dir, &list, changes, logs, checks, scripting) {
                Err(e) if reload_after(&e) && read(&dir, LIST)? != list => continue,
                result => result?,
            };
            let lock = self.lock(&dir)?;
            if read(&dir, LIST)? != list {
                continue;
            }
            check_lock(&dir, &lock)?;
            before_publish()?;
            let Some(plan) = plan else { return Ok(None) };
            publish(&dir, lock, &plan.prefix, plan.header, &plan.bytes)?;
            return Ok(Some(plan.header.max));
        }
        Err(Error::ChangedStack)
    }

    fn plan_update<'a>(
        &self,
        dir: &'a Anchor,
        changes: &[Change],
        logs: &[LogChange],
        checks: &[(Vec<u8>, Option<RefValue>)],
        scripting: Option<bool>,
    ) -> Result<Option<Plan<'a>>, Error> {
        self.plan_from_list(dir, &read(dir, LIST)?, changes, logs, checks, scripting)
    }

    fn plan_from_list<'a>(
        &self,
        dir: &'a Anchor,
        list: &[u8],
        changes: &[Change],
        logs: &[LogChange],
        checks: &[(Vec<u8>, Option<RefValue>)],
        scripting: Option<bool>,
    ) -> Result<Option<Plan<'a>>, Error> {
        let mut layers = self.load(dir, list)?;
        let current = current_refs(&layers);
        for (name, expected) in checks {
            validate_name(name)?;
            if current.get(name.as_slice()).copied() != expected.as_ref() {
                return Err(Error::Conflict(name.clone()));
            }
        }
        if changes.is_empty() && logs.is_empty() {
            return Ok(None);
        }
        let update = layers
            .last()
            .map_or(Some(1), |layer| layer.table.header.max.checked_add(1))
            .ok_or(FormatError::UpdateRange)?;
        let mut table = self.prepare(&current, changes, logs, update)?;
        // Every update keeps the resulting name space free of file/directory
        // overlaps; scripting batches also fold case as the caller decides.
        check_namespaces(current.keys().copied(), changes, scripting.unwrap_or(false))?;
        drop(current);
        let delete_names = if scripting.is_some() {
            changes
                .iter()
                .filter(|change| change.value == RefValue::Deletion)
                .map(|change| change.name.as_slice())
                .collect::<BTreeSet<_>>()
        } else {
            BTreeSet::new()
        };
        if !delete_names.is_empty() {
            // A linked transaction already has owned rows.
            // Mask the same live keys as the point-read scripting path.
            let mut keys = BTreeSet::new();
            for layer in &layers {
                for entry in &layer.table.logs {
                    if delete_names.contains(split_log_key(&entry.key)?.0) {
                        match entry.record {
                            Record::Log(Some(_)) => {
                                keys.insert(entry.key.as_slice());
                            }
                            Record::Log(None) => {
                                keys.remove(entry.key.as_slice());
                            }
                            _ => return Err(FormatError::BlockType.into()),
                        }
                    }
                }
            }
            table.logs.extend(keys.into_iter().map(|key| Entry {
                key: key.to_vec(),
                record: Record::Log(None),
            }));
            table.logs.sort_unstable_by(|a, b| a.key.cmp(&b.key));
        }
        let mut bytes = file::encode(&table)?;
        let mut sizes: Vec<_> = layers.iter().map(|layer| layer.size).collect();
        sizes.push(bytes.len() as u64);
        let mut locks = Vec::new();
        let mut start = layers.len();
        let mut header = table.header;
        if let Some(candidate) = geometric_suffix(&sizes) {
            match lock_layers(dir, &layers[candidate..]) {
                Ok(inputs) => {
                    locks = inputs;
                    let tables: Vec<_> = layers[candidate..]
                        .iter()
                        .map(|layer| &layer.table)
                        .chain(std::iter::once(&table))
                        .collect();
                    let compacted = merge(&tables)?.ok_or(Error::InvalidBatch)?;
                    header = compacted.header;
                    bytes = file::encode(&compacted)?;
                    start = candidate;
                }
                Err(crate::Error::Locked(_)) => {}
                Err(error) => return Err(error.into()),
            }
        }
        layers.truncate(start);
        Ok(Some(Plan {
            prefix: layers,
            header,
            bytes,
            _inputs: locks,
        }))
    }

    /// Replace the logical snapshot under the list lock. Used for edits
    /// that preserve the original reflog record keys, such as stash drop.
    pub(crate) fn edit_snapshot(
        &self,
        edit: impl FnOnce(&mut Table, u64) -> Result<bool, Error>,
    ) -> Result<(), Error> {
        if let Some(local) = &self.local {
            return self.edit_linked(local, edit);
        }
        let dir = self.git.sub(DIR)?;
        let lock = self.lock(&dir)?;
        let layers = self.load(&dir, &read(&dir, LIST)?)?;
        let _inputs = lock_layers(&dir, &layers)?;
        let mut table = merge(&layers.iter().map(|layer| &layer.table).collect::<Vec<_>>())?
            .ok_or(Error::InvalidBatch)?;
        let next = table
            .header
            .max
            .checked_add(1)
            .ok_or(FormatError::UpdateRange)?;
        if edit(&mut table, next)? {
            table.header.max = next;
            table.refs.sort_unstable_by(|a, b| a.key.cmp(&b.key));
            table.logs.sort_unstable_by(|a, b| a.key.cmp(&b.key));
            let bytes = file::encode(&table)?;
            publish(&dir, lock, &[], table.header, &bytes)?;
        }
        Ok(())
    }

    /// Compact every layer into one table. The list lock serializes writers
    /// while the input locks exclude Git's independent compactors.
    pub fn compact(&self) -> Result<bool, Error> {
        self.compact_with(false, None)
    }

    pub(crate) fn compact_with(
        &self,
        auto: bool,
        block_size: Option<usize>,
    ) -> Result<bool, Error> {
        let dir = self.git.sub(DIR)?;
        // A competing writer can replace the manifest and prune our
        // inputs during planning. Rebuild from scratch before any effect.
        for _ in 0..64 {
            let list = read(&dir, LIST)?;
            let layers = match self.load(&dir, &list) {
                Err(e) if reload_after(&e) && read(&dir, LIST)? != list => continue,
                result => result?,
            };
            if layers.len() < 2 {
                return Ok(false);
            }
            let start = if auto {
                let sizes: Vec<_> = layers.iter().map(|layer| layer.size).collect();
                let Some(start) = geometric_suffix(&sizes) else {
                    return Ok(false);
                };
                start
            } else {
                0
            };
            let (prefix, inputs) = layers.split_at(start);
            let tables: Vec<_> = inputs.iter().map(|layer| &layer.table).collect();
            let compacted = merge(&tables)?.ok_or(Error::InvalidBatch)?;
            let bytes = file::encode_with_limit(&compacted, block_size)?;
            let lock = self.lock(&dir)?;
            if read(&dir, LIST)? != list {
                continue;
            }
            let _inputs = lock_layers(&dir, inputs)?;
            publish(&dir, lock, prefix, compacted.header, &bytes)?;
            return Ok(true);
        }
        Err(Error::ChangedStack)
    }

    /// Remove obsolete, unlisted tables under the list lock. Files ahead
    /// of the stack and files held by another compactor are preserved.
    pub fn prune(&self) -> Result<usize, Error> {
        let dir = self.git.sub(DIR)?;
        let lock = self.lock(&dir)?;
        // Pruning needs the stack ranges, not the contents of every
        // ref and reflog. Check each repeated header, footer and CRC under
        // the manifest lock before considering any unlisted file.
        let list = read(&dir, LIST)?;
        let names = table_names(&list)?;
        let mut headers = Vec::with_capacity(names.len());
        for name in &names {
            let (mut file, meta) = match retry_io(|| dir.open_read(name)) {
                Err(error) if missing(&error) => return Err(Error::MissingTable(name.to_vec())),
                result => result?,
            };
            let len = usize::try_from(meta.len).map_err(|_| FormatError::Truncated)?;
            headers.push(scan::RefTable::read_layout(&mut file, len, self.hash)?.0);
        }
        validate_stack(headers.iter().copied())?;
        let Some(top) = headers.last() else {
            return Ok(0);
        };
        let listed: BTreeSet<_> = names.into_iter().collect();
        let mut removed = 0;
        for (name, kind) in dir.read_dir(b"")? {
            if !matches!(kind, Kind::File { .. })
                || !table_name(&name)
                || listed.contains(name.as_slice())
            {
                continue;
            }
            let (mut file, meta) = match retry_io(|| dir.open_read(&name)) {
                Err(error) if missing(&error) => continue,
                #[cfg(windows)]
                Err(crate::Error::Io(error)) if rgit_fs_win::deletion_deferred(&error) => continue,
                result => result?,
            };
            let Ok(len) = usize::try_from(meta.len) else {
                continue;
            };
            let header = match scan::RefTable::read_layout(&mut file, len, self.hash) {
                Ok((header, _, _)) => header,
                Err(Error::Format(_)) => continue,
                Err(error) => return Err(error),
            };
            drop(file);
            if header.max <= top.max {
                let mut input_lock = name.clone();
                input_lock.extend_from_slice(b".lock");
                check_lock(&dir, &lock)?;
                let input = match retry_io(|| dir.lstat(&input_lock)) {
                    #[cfg(windows)]
                    Err(crate::Error::Io(error)) if rgit_fs_win::deletion_pending(&error) => {
                        continue;
                    }
                    result => result?,
                };
                if input.is_none()
                    && retry_io(|| dir.lstat(&name))?.is_some_and(|current| current.id == meta.id)
                {
                    match retry_io(|| dir.unlink(&name)) {
                        Ok(()) => removed += 1,
                        Err(error) if missing(&error) => {}
                        // A Git reader may disallow deletion until it closes
                        // the table. Another prune may remove it later.
                        #[cfg(windows)]
                        Err(crate::Error::Io(error)) if rgit_fs_win::deletion_deferred(&error) => {}
                        Err(error) => return Err(error.into()),
                    }
                }
            }
        }
        if removed != 0 {
            dir.sync_component(crate::fsx::FsyncComponent::Reference)?;
        }
        Ok(removed)
    }

    fn lock(&self, dir: &Anchor) -> Result<LockFile<'_>, Error> {
        let lock = retry_io(|| LockFile::acquire_ref(&self.git, REL_LIST, self.lock_timeout))?;
        check_lock(dir, &lock)?;
        Ok(lock)
    }

    fn load(&self, dir: &Anchor, list: &[u8]) -> Result<Vec<Layer>, Error> {
        load_layers(dir, list, self.hash)
    }

    fn prepare(
        &self,
        current: &CurrentRefs<'_>,
        changes: &[Change],
        logs: &[LogChange],
        update: u64,
    ) -> Result<Table, Error> {
        let mut refs = BTreeMap::new();
        for change in changes {
            validate_name(&change.name)?;
            if let RefValue::Symbolic(target) = &change.value {
                validate_name(target)?;
            }
            if change.expected == Some(RefValue::Deletion) || refs.contains_key(&change.name) {
                return Err(Error::InvalidBatch);
            }
            if current.get(change.name.as_slice()).copied() != change.expected.as_ref() {
                return Err(Error::Conflict(change.name.clone()));
            }
            refs.insert(
                change.name.clone(),
                Entry {
                    key: change.name.clone(),
                    record: Record::Ref {
                        update,
                        value: change.value.clone(),
                    },
                },
            );
        }
        let log_entries = prepare_logs(logs, update)?;
        Ok(Table {
            header: Header::unaligned(self.hash, update, update),
            refs: refs.into_values().collect(),
            logs: log_entries,
        })
    }
}

fn prepare_logs(logs: &[LogChange], update: u64) -> Result<Vec<Entry>, Error> {
    let mut log_entries = Vec::with_capacity(logs.len());
    for log in logs {
        validate_name(&log.name)?;
        let key = log_key(&log.name, update)?;
        let mut value = log.value.clone();
        if let Some(log) = &mut value {
            let subject = log.message.strip_suffix(b"\n").unwrap_or(&log.message);
            if subject.contains(&b'\n')
                || log.message.contains(&0)
                || log.name.contains(&0)
                || log.email.contains(&0)
            {
                return Err(Error::InvalidBatch);
            }
            if !log.message.is_empty() && !log.message.ends_with(b"\n") {
                log.message.push(b'\n');
            }
        }
        log_entries.push(Entry {
            key,
            record: Record::Log(value),
        });
    }
    log_entries.sort_unstable_by(|a, b| a.key.cmp(&b.key));
    if log_entries
        .windows(2)
        .any(|pair| pair[0].key == pair[1].key)
    {
        return Err(Error::InvalidBatch);
    }
    Ok(log_entries)
}

fn check_namespaces<'a>(
    current: impl Iterator<Item = &'a [u8]>,
    changes: &'a [Change],
    fold: bool,
) -> Result<(), Error> {
    let key = |name: &[u8]| {
        if fold {
            name.to_ascii_lowercase()
        } else {
            name.to_vec()
        }
    };
    let mut names = BTreeMap::new();
    for name in current {
        names.insert(key(name), name);
    }
    for change in changes {
        if change.value == RefValue::Deletion {
            names.remove(&key(&change.name));
        }
    }
    for change in changes {
        if change.value == RefValue::Deletion {
            continue;
        }
        let name = key(&change.name);
        if names.get(&name).is_some_and(|other| *other != change.name) {
            return Err(Error::Conflict(change.name.clone()));
        }
        names.insert(name, &change.name);
    }
    for change in changes {
        if change.value == RefValue::Deletion {
            continue;
        }
        let name = key(&change.name);
        let prefix = [&name[..], b"/"].concat();
        let existing = name
            .iter()
            .enumerate()
            .find_map(|(i, &b)| (b == b'/').then(|| names.get(&name[..i])).flatten())
            .or_else(|| {
                names
                    .range(prefix.clone()..)
                    .next()
                    .filter(|(name, _)| name.starts_with(&prefix))
                    .map(|(_, original)| original)
            });
        if let Some(existing) = existing {
            return Err(Error::Unavailable {
                name: change.name.clone(),
                existing: existing.to_vec(),
            });
        }
    }
    Ok(())
}

fn validate_name(name: &[u8]) -> Result<(), Error> {
    if matches!(
        name,
        b"HEAD"
            | b"ORIG_HEAD"
            | b"CHERRY_PICK_HEAD"
            | b"REVERT_HEAD"
            | b"NOTES_MERGE_PARTIAL"
            | b"NOTES_MERGE_REF"
    ) || rgit_kernel::refname::validate_refname(name).is_ok()
    {
        Ok(())
    } else {
        Err(Error::InvalidBatch)
    }
}

type CurrentRefs<'a> = BTreeMap<&'a [u8], &'a RefValue>;

/// Reuse the namespace pass for all comparisons under the same stack lock.
/// A newer tombstone removes the older value, even for read-only checks.
fn current_refs(layers: &[Layer]) -> CurrentRefs<'_> {
    let mut current = BTreeMap::new();
    for layer in layers {
        for entry in &layer.table.refs {
            #[cfg(test)]
            REF_PROBES.set(REF_PROBES.get() + 1);
            match &entry.record {
                Record::Ref {
                    value: RefValue::Deletion,
                    ..
                } => {
                    current.remove(entry.key.as_slice());
                }
                Record::Ref { value, .. } => {
                    current.insert(entry.key.as_slice(), value);
                }
                Record::Log(_) | Record::Object(_) | Record::Index(_) => {}
            }
        }
    }
    current
}

/// The tables of one list, oldest first.
fn table_names(list: &[u8]) -> Result<Vec<&[u8]>, Error> {
    let mut names = Vec::new();
    if list.is_empty() {
        return Ok(names);
    }
    let mut seen = BTreeSet::new();
    let list = list.strip_suffix(b"\n").ok_or(Error::InvalidList)?;
    for name in list.split(|&b| b == b'\n') {
        let name = name.strip_suffix(b"\r").unwrap_or(name);
        if !table_name(name) || !seen.insert(name.to_ascii_lowercase()) {
            return Err(Error::InvalidList);
        }
        names.push(name);
    }
    Ok(names)
}

fn load_layers(dir: &Anchor, list: &[u8], hash: Hash) -> Result<Vec<Layer>, Error> {
    let mut layers = Vec::new();
    for name in table_names(list)? {
        let bytes = read_table(dir, name)?;
        let table = file::decode(&bytes)?;
        if table.header.hash != hash {
            return Err(FormatError::Hash.into());
        }
        layers.push(Layer {
            name: name.to_vec(),
            size: bytes.len() as u64,
            table,
        });
    }
    validate_stack(layers.iter().map(|layer| layer.table.header))?;
    Ok(layers)
}

fn read_table(dir: &Anchor, name: &[u8]) -> Result<Vec<u8>, Error> {
    match read(dir, name) {
        Err(Error::Filesystem(error)) if missing(&error) => Err(Error::MissingTable(name.to_vec())),
        result => result,
    }
}

fn table_name(name: &[u8]) -> bool {
    name.first().is_some_and(u8::is_ascii_alphanumeric)
        && name
            .iter()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
        && (name.ends_with(b".ref") || name.ends_with(b".log"))
}

fn missing(error: &crate::Error) -> bool {
    matches!(error, crate::Error::Io(error) if error.kind() == io::ErrorKind::NotFound)
}

#[cfg(windows)]
fn namespace_busy(error: &crate::Error) -> bool {
    matches!(error, crate::Error::Io(error) if rgit_fs_win::namespace_busy(error))
}

#[cfg(windows)]
fn retry_io<T>(operation: impl FnMut() -> Result<T, crate::Error>) -> Result<T, crate::Error> {
    rgit_fs_win::retry_namespace(operation, namespace_busy)
}

#[cfg(not(windows))]
fn retry_io<T>(operation: impl FnOnce() -> Result<T, crate::Error>) -> Result<T, crate::Error> {
    operation()
}

fn reload_after(error: &Error) -> bool {
    match error {
        Error::MissingTable(_) => true,
        #[cfg(windows)]
        Error::Filesystem(error) => namespace_busy(error),
        _ => false,
    }
}

fn read(dir: &Anchor, name: &[u8]) -> Result<Vec<u8>, Error> {
    let (mut file, _) = retry_io(|| dir.open_read(name))?;
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes)?;
    Ok(bytes)
}

fn check_lock(dir: &Anchor, lock: &LockFile<'_>) -> Result<(), Error> {
    let id = lock.held_id()?;
    if !dir.lstat(LOCK)?.is_some_and(|meta| meta.id == id) {
        return Err(crate::Error::Locked(dir.display_path().join("tables.list.lock")).into());
    }
    Ok(())
}

fn lock_layers<'a>(dir: &'a Anchor, layers: &[Layer]) -> Result<Vec<LockFile<'a>>, crate::Error> {
    let names: Vec<&[u8]> = layers.iter().map(|layer| layer.name.as_slice()).collect();
    lock_layer_names(dir, &names)
}

fn lock_layer_names<'a>(
    dir: &'a Anchor,
    names: &[&[u8]],
) -> Result<Vec<LockFile<'a>>, crate::Error> {
    names
        .iter()
        .map(|name| {
            retry_io(|| LockFile::acquire_at(dir, name, crate::fsx::FsyncComponent::Reference))
        })
        .collect()
}

fn publish(
    dir: &Anchor,
    lock: LockFile<'_>,
    prefix: &[Layer],
    header: Header,
    bytes: &[u8],
) -> Result<(), Error> {
    let names: Vec<&[u8]> = prefix.iter().map(|layer| layer.name.as_slice()).collect();
    publish_names(dir, lock, &names, header, bytes)
}

fn publish_names(
    dir: &Anchor,
    mut lock: LockFile<'_>,
    prefix: &[&[u8]],
    header: Header,
    bytes: &[u8],
) -> Result<(), Error> {
    let staged = stage_list_names(dir, &mut lock, prefix, header, bytes)?;
    // A complete but unlisted table can remain before the list rename.
    failpoint("reftable.table-written")?;
    lock.sync_content()?;
    staged.publish_synced(lock)
}

fn write_table(dir: &Anchor, header: Header, bytes: &[u8]) -> Result<Vec<u8>, Error> {
    for _ in 0..16 {
        let random = RandomState::new().hash_one((header.min, header.max)) as u32;
        let name = format!("{:012x}-{:012x}-{random:08x}.ref", header.min, header.max).into_bytes();
        let temp = format!("tmp_rgit_{random:08x}");
        let temp = temp.as_bytes();
        let mut file = match dir.create_new(temp, 0o666) {
            Ok(file) => file,
            Err(crate::Error::AlreadyExists(_)) => continue,
            Err(error) => return Err(error.into()),
        };
        let id = file_id(&file)?;
        let written = file
            .write_all(bytes)
            .map_err(crate::Error::from)
            .and_then(|()| crate::fsx::sync_file(&file, crate::fsx::FsyncComponent::Reference));
        if !dir.lstat(temp)?.is_some_and(|meta| meta.id == id) {
            return Err(Error::ChangedStack);
        }
        let result = written.and_then(|()| dir.rename_noreplace(temp, &name));
        match result {
            Ok(()) => {
                if !dir.lstat(&name)?.is_some_and(|meta| meta.id == id) {
                    return Err(Error::ChangedStack);
                }
                dir.sync_component(crate::fsx::FsyncComponent::Reference)?;
                return Ok(name);
            }
            Err(error) => {
                if dir.lstat(temp)?.is_some_and(|meta| meta.id == id) {
                    dir.unlink(temp)?;
                }
                if !matches!(error, crate::Error::AlreadyExists(_)) {
                    return Err(error.into());
                }
            }
        }
    }
    Err(Error::ChangedStack)
}

#[cfg(test)]
std::thread_local! {
    static REF_PROBES: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    static BLOCK_READS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

#[test]
fn scaling_batch_checks_across_layers() -> Result<(), Error> {
    let work = |n: u64| -> Result<usize, Error> {
        let tmp = tempfile::tempdir().map_err(Error::from)?;
        std::fs::create_dir(tmp.path().join("reftable"))?;
        let stack = Stack::open(tmp.path(), Hash::Sha1)?;
        let dir = stack.git.sub(DIR)?;
        let mut list = String::new();
        let mut checks = Vec::new();
        for update in 1..=n {
            let key = format!("refs/heads/r{update:04}").into_bytes();
            let value = RefValue::Direct(vec![update as u8; 20]);
            let table = Table {
                header: Header::unaligned(Hash::Sha1, update, update),
                refs: vec![Entry {
                    key: key.clone(),
                    record: Record::Ref {
                        update,
                        value: value.clone(),
                    },
                }],
                logs: vec![],
            };
            let name = format!("{update:04}.ref");
            std::fs::write(
                tmp.path().join("reftable").join(&name),
                file::encode(&table)?,
            )?;
            list.push_str(&format!("{name}\n"));
            checks.push((key, Some(value)));
        }
        std::fs::write(tmp.path().join("reftable/tables.list"), list)?;
        BLOCK_READS.set(0);
        REF_PROBES.set(0);
        assert!(
            stack
                .plan_update(&dir, &[], &[], &checks, Some(false))?
                .is_none()
        );
        let probes = REF_PROBES.get();
        assert_eq!(BLOCK_READS.get(), n as usize);
        BLOCK_READS.set(0);
        let merged = stack.snapshot()?.ok_or(Error::InvalidList)?;
        assert_eq!(merged.refs.len(), checks.len());
        assert_eq!(BLOCK_READS.get(), n as usize);
        checks[0].1 = None;
        assert!(matches!(
            stack.plan_update(&dir, &[], &[], &checks, Some(false)),
            Err(Error::Conflict(_))
        ));
        Ok(probes)
    };
    crate::tenfold_budget("reftable batch probes", work(10)?, work(100)?, 12);
    Ok(())
}
