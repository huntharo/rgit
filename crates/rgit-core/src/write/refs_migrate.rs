//! Convert a quiescent, standalone repository. The config rename is the
//! publication point. Both layouts contain a complete snapshot at that
//! point, and reftable readers treat the physical HEAD only as a marker.

use std::collections::BTreeMap;
use std::io::Write;

use rgit_kernel::oid::Oid;
use rgit_kernel::reftable::{Header, log_key};

use crate::{
    Error, Repository,
    fsx::{Anchor, Kind},
    log_show::Person,
    reftable::{Entry, Hash, LogUpdate, Record, RefValue, Stack, Table, split_log_key},
    store::{HashKind, config::Config},
};

use super::{
    LockFile, RefFormat,
    branch::{LocalRepository, WorkflowError, boxed, direct, join, parse_oid, read, sync_parent},
    failpoint,
    init::{REFTABLE_HEAD, REFTABLE_SENTINEL, remove_tree},
    refs::create_ref_dirs,
};

const CONFIG_LIMIT: usize = 8 * 1024 * 1024;
const METADATA_LIMIT: usize = 32 * 1024 * 1024;
const ENTRY_LIMIT: usize = 100_000;

type Refs = BTreeMap<Vec<u8>, RefValue>;
type Logs = BTreeMap<Vec<u8>, Vec<LogUpdate>>;

impl Repository {
    /// Plan or carry out a conversion while other Git processes are idle.
    /// A dry run validates the input and destination layout without writing.
    pub fn migrate_refs(&self, format: RefFormat, dry_run: bool) -> Result<(), Error> {
        let _fsync = self.enter_fsync_policy()?;
        let local = LocalRepository::discover_tags(self.git_dir())?;
        let git = &local.git;
        if git.id()? != self.git_dir_anchor()?.id()? || git.id()? != local.common.id()? {
            return Err(Error::UnsupportedCapability(
                "reference migration with linked worktrees",
            ));
        }
        if git.lstat(b"worktrees")?.is_some() && !git.read_dir(b"worktrees")?.is_empty() {
            return Err(Error::UnsupportedCapability(
                "reference migration with linked worktrees",
            ));
        }
        local.preflight()?;
        if git.lstat(b"BISECT_HEAD")?.is_some() || git.lstat(b"BISECT_LOG")?.is_some() {
            return Err(Error::UnsupportedCapability(
                "reference migration during bisect",
            ));
        }

        let current = if local.store.format().reftable {
            RefFormat::Reftable
        } else {
            RefFormat::Files
        };
        if current == format {
            return Err(Error::UnsupportedCapability(
                "repository already uses the requested ref format",
            ));
        }
        check_locks(git)?;
        validate_layout(git, format)?;
        let config_before = read(git, b"config", CONFIG_LIMIT)?;
        let config_after = migrated_config(config_before.as_deref().unwrap_or_default(), format)?;
        let (refs, logs) = snapshot(&local, current)?;
        if dry_run {
            validate_snapshot(&refs, &logs, format, local.store.settings().ignore_case)?;
            return Ok(());
        }

        let mut config_lock =
            LockFile::acquire_at(git, b"config", crate::fsx::FsyncComponent::Reference)?;
        let mut head_lock = self.inner.lock_ref(git, b"HEAD")?;
        let source_lock = self.inner.lock_ref(
            git,
            match current {
                RefFormat::Files => b"packed-refs",
                RefFormat::Reftable => b"reftable/tables.list",
            },
        )?;
        validate_snapshot(&refs, &logs, format, local.store.settings().ignore_case)?;
        let confirm_source = || -> Result<(), Error> {
            let (observed_refs, observed_logs) = snapshot(&local, current)?;
            if observed_refs == refs
                && observed_logs == logs
                && read(git, b"config", CONFIG_LIMIT)? == config_before
            {
                return Ok(());
            }
            Err(WorkflowError::Conflict(b"reference migration source".to_vec()).into())
        };
        confirm_source()?;
        config_lock.write_all(&config_after)?;
        config_lock.sync_content()?;
        let temporary =
            format!("rgit-ref-migration-{}", super::object::unique_suffix()).into_bytes();
        if !git.mkdir(&temporary)? {
            return Err(Error::AlreadyExists(
                git.display_path()
                    .join(String::from_utf8_lossy(&temporary).as_ref()),
            ));
        }
        let mut installed = Vec::new();
        let mut detached_sentinel = false;
        let mut published = false;
        let result = (|| {
            let private = git.sub(&temporary)?;
            match format {
                RefFormat::Reftable => stage_reftable(&private, local.hash(), &refs, &logs)?,
                RefFormat::Files => stage_files(&private, local.hash(), &refs, &logs)?,
            }
            private.sync_component(crate::fsx::FsyncComponent::Reference)?;
            failpoint("refs-migrate.prepared")?;
            source_lock.confirm_ownership()?;
            head_lock.confirm_ownership()?;
            config_lock.confirm_ownership()?;
            confirm_source()?;

            match format {
                RefFormat::Reftable => {
                    install(git, &temporary, b"reftable", &mut installed)?;
                }
                RefFormat::Files => {
                    if git.lstat(b"refs/heads")?.is_some() {
                        git.rename_noreplace(b"refs/heads", &join(&temporary, b"original-heads"))?;
                        detached_sentinel = true;
                    }
                    for (name, _) in private.read_dir(b"refs")? {
                        install(git, &temporary, &join(b"refs", &name), &mut installed)?;
                    }
                    if private.lstat(b"logs")?.is_some() {
                        install(git, &temporary, b"logs", &mut installed)?;
                    }
                    if private.lstat(b"ORIG_HEAD")?.is_some() {
                        install(git, &temporary, b"ORIG_HEAD", &mut installed)?;
                    }
                    head_lock.write_all(&ref_bytes(
                        local.hash(),
                        refs.get(b"HEAD".as_slice()).ok_or_else(invalid_snapshot)?,
                    )?)?;
                    head_lock.sync_content()?;
                }
            }
            failpoint("refs-migrate.before-config")?;
            source_lock.confirm_ownership()?;
            head_lock.confirm_ownership()?;
            config_lock.confirm_ownership()?;
            let publish = || -> Result<(), Error> {
                // A failed directory sync may follow a visible config rename.
                published = true;
                config_lock.publish_synced()?;
                failpoint("refs-migrate.after-config")?;
                Ok(())
            };
            match format {
                RefFormat::Reftable => {
                    publish()?;
                    for (name, _) in git.read_dir(b"refs")? {
                        let path = join(b"refs", &name);
                        git.rename_noreplace(&path, &join(&temporary, &path))?;
                    }
                    for name in [b"packed-refs".as_slice(), b"logs", b"ORIG_HEAD"] {
                        if git.lstat(name)?.is_some() {
                            git.rename_noreplace(name, &join(&temporary, name))?;
                        }
                    }
                    write_new(git, b"refs/heads", REFTABLE_SENTINEL)?;
                    git.sub(b"refs")?
                        .sync_component(crate::fsx::FsyncComponent::Reference)?;
                    head_lock.write_all(REFTABLE_HEAD)?;
                    head_lock.commit()?;
                }
                RefFormat::Files => {
                    head_lock.publish_synced()?;
                    publish()?;
                    // Release tables.list.lock before moving the directory
                    // it resides in. Config selects the files store now.
                    drop(source_lock);
                    git.rename_noreplace(b"reftable", &join(&temporary, b"reftable"))?;
                }
            }
            git.sync_component(crate::fsx::FsyncComponent::Reference)
        })();

        if result.is_err() && !published {
            let mut rollback_failed = false;
            for name in installed.iter().rev() {
                rollback_failed |= git.rename_noreplace(name, &join(&temporary, name)).is_err();
            }
            if detached_sentinel {
                rollback_failed |= git
                    .rename_noreplace(&join(&temporary, b"original-heads"), b"refs/heads")
                    .is_err();
            }
            if rollback_failed {
                return result.map_err(|source| {
                    WorkflowError::Interrupted {
                        stage: "inactive migration files remain after rollback",
                        source,
                    }
                    .into()
                });
            }
        }
        if result.is_ok() || !published {
            result.and(remove_tree(git, &temporary))
        } else {
            result.map_err(|source| WorkflowError::Interrupted {
                stage: "config publication began; inspect the active format before cleaning migration files",
                source,
            }.into())
        }
    }
}

fn invalid_snapshot() -> Error {
    WorkflowError::Malformed("reference migration snapshot").into()
}

fn install(
    git: &Anchor,
    temporary: &[u8],
    name: &[u8],
    installed: &mut Vec<Vec<u8>>,
) -> Result<(), Error> {
    git.rename_noreplace(&join(temporary, name), name)?;
    installed.push(name.to_vec());
    sync_parent(git, name, crate::fsx::FsyncComponent::Reference)
}

fn check_locks(git: &Anchor) -> Result<(), Error> {
    for (name, _) in git.read_dir(b"")? {
        if name.ends_with(b".lock") {
            return Err(locked(git, &name));
        }
    }
    for prefix in [b"refs".as_slice(), b"logs", b"reftable"] {
        match git.lstat(prefix)? {
            Some(meta) if meta.kind == Kind::Dir => {
                for path in leaves(git, prefix)? {
                    if path.ends_with(b".lock") {
                        return Err(locked(git, &path));
                    }
                }
            }
            Some(_) => return Err(Error::InvalidPath(prefix.to_vec())),
            None => {}
        }
    }
    Ok(())
}

fn locked(git: &Anchor, path: &[u8]) -> Error {
    Error::Locked(
        git.display_path()
            .join(String::from_utf8_lossy(path).as_ref()),
    )
}

fn validate_layout(git: &Anchor, destination: RefFormat) -> Result<(), Error> {
    match destination {
        RefFormat::Reftable if git.lstat(b"reftable")?.is_some() => Err(
            Error::UnsupportedCapability("an inactive reftable directory is present"),
        ),
        RefFormat::Reftable => Ok(()),
        RefFormat::Files => {
            for (name, kind) in git.read_dir(b"refs")? {
                let matches = name == b"heads"
                    && matches!(kind, Kind::File { .. })
                    && read(git, b"refs/heads", 1024)?.as_deref() == Some(REFTABLE_SENTINEL);
                if !matches {
                    return Err(Error::UnsupportedCapability(
                        "inactive files references are present",
                    ));
                }
            }
            for name in [b"logs".as_slice(), b"packed-refs", b"ORIG_HEAD"] {
                if git.lstat(name)?.is_some() {
                    return Err(Error::UnsupportedCapability(
                        "inactive files reflogs or refs are present",
                    ));
                }
            }
            Ok(())
        }
    }
}

fn migrated_config(source: &[u8], format: RefFormat) -> Result<Vec<u8>, Error> {
    let config = Config::parse(source.to_vec()).map_err(boxed)?;
    let previous = config.format(true).map_err(boxed)?;
    let mut result = Vec::new();
    let mut end = 0;
    for (entry, range) in config.entries().iter().zip(&config.variables) {
        if entry.subsection.is_none()
            && ((entry.section.as_ref() == b"extensions" && entry.name == b"refstorage")
                || (entry.section.as_ref() == b"core" && entry.name == b"repositoryformatversion"))
        {
            result.extend_from_slice(&source[end..range.start]);
            end = range.end;
        }
    }
    result.extend_from_slice(&source[end..]);
    let version = if format == RefFormat::Reftable {
        1
    } else {
        previous.version
    };
    result
        .extend_from_slice(format!("\n[core]\n\trepositoryformatversion = {version}\n").as_bytes());
    if format == RefFormat::Reftable {
        result.extend_from_slice(b"[extensions]\n\trefStorage = reftable\n");
    }
    Config::parse(result.clone())
        .map_err(boxed)?
        .format(true)
        .map_err(boxed)?;
    Ok(result)
}

fn leaves(root: &Anchor, prefix: &[u8]) -> Result<Vec<Vec<u8>>, Error> {
    let mut paths = Vec::new();
    let mut pending = vec![prefix.to_vec()];
    let mut count = 0;
    while let Some(dir) = pending.pop() {
        for (name, kind) in root.read_dir(&dir)? {
            count += 1;
            if count > ENTRY_LIMIT {
                return Err(WorkflowError::Limit("reference migration entries").into());
            }
            let path = join(&dir, &name);
            match kind {
                Kind::Dir if !name.ends_with(b".lock") => pending.push(path),
                _ => paths.push(path),
            }
        }
    }
    Ok(paths)
}

fn snapshot(local: &LocalRepository, format: RefFormat) -> Result<(Refs, Logs), Error> {
    let mut logs = Logs::new();
    if format == RefFormat::Files {
        if local.common.lstat(b"logs")?.is_some() {
            for path in leaves(&local.common, b"logs")? {
                if path.ends_with(b".lock") {
                    return Err(locked(&local.common, &path));
                }
                let name = path.strip_prefix(b"logs/").ok_or_else(invalid_snapshot)?;
                let bytes =
                    read(&local.common, &path, METADATA_LIMIT)?.ok_or_else(invalid_snapshot)?;
                let parsed = bytes
                    .split_inclusive(|&byte| byte == b'\n')
                    .map(|line| parse_log(local.hash(), line))
                    .collect::<Result<Vec<_>, _>>()?;
                if !parsed.is_empty() {
                    logs.insert(name.to_vec(), parsed);
                }
            }
        }
        return Ok((local.store.files_ref_values()?, logs));
    }
    let table = local
        .store
        .transport_reftable()?
        .ok_or_else(invalid_snapshot)?
        .snapshot()
        .map_err(boxed)?
        .ok_or_else(invalid_snapshot)?;
    let mut refs = Refs::new();
    for entry in table.refs {
        match entry.record {
            Record::Ref {
                value: RefValue::Deletion,
                ..
            } => {}
            Record::Ref { value, .. } => {
                refs.insert(entry.key, value);
            }
            Record::Log(_) | Record::Object(_) | Record::Index(_) => return Err(invalid_snapshot()),
        }
    }
    for entry in table.logs.into_iter().rev() {
        let (name, _) = split_log_key(&entry.key).map_err(boxed)?;
        match entry.record {
            Record::Log(Some(log)) => logs.entry(name.to_vec()).or_default().push(log),
            Record::Log(None) => {}
            Record::Ref { .. } | Record::Object(_) | Record::Index(_) => {
                return Err(invalid_snapshot());
            }
        }
    }
    Ok((refs, logs))
}

pub(super) fn parse_log(hash: HashKind, line: &[u8]) -> Result<LogUpdate, Error> {
    let mut parts = line.splitn(3, |&byte| byte == b' ');
    let mut oid = || -> Result<Vec<u8>, Error> {
        Ok(parse_oid(hash, parts.next().ok_or_else(invalid_snapshot)?)?
            .as_bytes()
            .to_vec())
    };
    let old = oid()?;
    let new = oid()?;
    let rest = parts.next().ok_or_else(invalid_snapshot)?;
    let identity_end = rest
        .iter()
        .position(|&byte| byte == b'\t')
        .unwrap_or(rest.len());
    let person = Person::parse(&rest[..identity_end])?;
    let message = rest.get(identity_end + 1..).unwrap_or(b"\n").to_vec();
    Ok(LogUpdate {
        old,
        new,
        message,
        name: person.name.to_vec(),
        email: person.email.to_vec(),
        seconds: u64::try_from(person.seconds).map_err(|_| invalid_snapshot())?,
        offset_hhmm: person.zone.parse().map_err(|_| invalid_snapshot())?,
    })
}

pub(super) fn encode_log(hash: HashKind, log: &LogUpdate) -> Result<Vec<u8>, Error> {
    let mut bytes = Oid::from_bytes(hash, &log.old)?.to_hex()?;
    bytes.push(b' ');
    bytes.extend(Oid::from_bytes(hash, &log.new)?.to_hex()?);
    bytes.extend([b" ".as_slice(), &log.name, b" <", &log.email, b"> "].concat());
    write!(bytes, "{} {:+05}\t", log.seconds, log.offset_hhmm)?;
    bytes.extend_from_slice(&log.message);
    if !bytes.ends_with(b"\n") {
        bytes.push(b'\n');
    }
    Ok(bytes)
}

fn validate_snapshot(
    refs: &Refs,
    logs: &Logs,
    format: RefFormat,
    ignore_case: bool,
) -> Result<(), Error> {
    let valid_name = |name: &[u8]| {
        matches!(name, b"HEAD" | b"ORIG_HEAD")
            || (name.starts_with(b"refs/")
                && rgit_kernel::refname::validate_refname(name).is_ok()
                && rgit_kernel::path::validate_path(name).is_ok())
    };
    match refs.get(b"HEAD".as_slice()) {
        Some(RefValue::Direct(_)) => {}
        Some(RefValue::Symbolic(target)) if target.starts_with(b"refs/heads/") => {}
        _ => return Err(invalid_snapshot()),
    }
    for name in refs
        .keys()
        .chain(logs.keys())
        .chain(refs.values().filter_map(|value| match value {
            RefValue::Symbolic(target) => Some(target),
            RefValue::Deletion | RefValue::Direct(_) | RefValue::Peeled(..) => None,
        }))
    {
        if !valid_name(name) {
            return Err(Error::InvalidRefName(name.clone()));
        }
    }
    if format == RefFormat::Files {
        for names in [
            refs.keys().collect::<Vec<_>>(),
            logs.keys().collect::<Vec<_>>(),
        ] {
            let mut keys = BTreeMap::new();
            for name in names {
                for (path, directory) in super::branch::parents(name)
                    .map(|path| (path, true))
                    .chain(std::iter::once((name.as_slice(), false)))
                {
                    let key = if ignore_case {
                        path.to_ascii_lowercase()
                    } else {
                        path.to_vec()
                    };
                    if let Some(previous) = keys.insert(key, (path, directory))
                        && previous != (path, directory)
                    {
                        return Err(Error::UnsupportedCapability(
                            "colliding migration reference names",
                        ));
                    }
                }
            }
        }
    }
    Ok(())
}

fn stage_reftable(dir: &Anchor, hash: HashKind, refs: &Refs, logs: &Logs) -> Result<(), Error> {
    dir.mkdir(b"refs")?;
    dir.mkdir(b"reftable")?;
    let hash = match hash {
        HashKind::Sha1 => Hash::Sha1,
        HashKind::Sha256 => Hash::Sha256,
    };
    let max = logs.values().map(Vec::len).max().unwrap_or(0).max(1) as u64;
    let refs = refs
        .iter()
        .map(|(key, value)| Entry {
            key: key.clone(),
            record: Record::Ref {
                update: max,
                value: value.clone(),
            },
        })
        .collect();
    let mut entries = Vec::new();
    for (name, updates) in logs {
        for (position, update) in updates.iter().enumerate() {
            let key = log_key(name, position as u64 + 1).map_err(boxed)?;
            entries.push(Entry {
                key,
                record: Record::Log(Some(update.clone())),
            });
        }
    }
    entries.sort_unstable_by(|a, b| a.key.cmp(&b.key));
    let table = Table {
        header: Header::unaligned(hash, 1, max),
        refs,
        logs: entries,
    };
    Stack::install_snapshot(&dir.sub(b"reftable")?, &table).map_err(boxed)
}

fn stage_files(dir: &Anchor, hash: HashKind, refs: &Refs, logs: &Logs) -> Result<(), Error> {
    dir.mkdir(b"refs")?;
    for (name, value) in refs {
        if name == b"HEAD" {
            continue;
        }
        create_ref_dirs(dir, name)?;
        write_new(dir, name, &ref_bytes(hash, value)?)?;
        sync_parent(dir, name, crate::fsx::FsyncComponent::Reference)?;
    }
    for (name, updates) in logs {
        let path = join(b"logs", name);
        create_ref_dirs(dir, &path)?;
        let mut bytes = Vec::new();
        for log in updates {
            bytes.extend(encode_log(hash, log)?);
        }
        write_new(dir, &path, &bytes)?;
        sync_parent(dir, &path, crate::fsx::FsyncComponent::Reference)?;
    }
    Ok(())
}

fn ref_bytes(hash: HashKind, value: &RefValue) -> Result<Vec<u8>, Error> {
    match value {
        RefValue::Symbolic(target) => Ok([b"ref: ".as_slice(), target, b"\n"].concat()),
        RefValue::Direct(oid) | RefValue::Peeled(oid, _) => direct(Oid::from_bytes(hash, oid)?),
        RefValue::Deletion => Err(invalid_snapshot()),
    }
}

fn write_new(root: &Anchor, path: &[u8], bytes: &[u8]) -> Result<(), Error> {
    let mut file = root.create_new(path, 0o666)?;
    file.write_all(bytes)?;
    crate::fsx::sync_file(&file, crate::fsx::FsyncComponent::Reference)?;
    Ok(())
}
