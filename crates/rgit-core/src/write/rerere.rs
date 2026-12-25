//! Reuse recorded textual conflict resolutions using Git's rr-cache layout.

use std::{
    cell::RefCell,
    collections::{BTreeMap, BTreeSet},
    io::Read,
    time::{SystemTime, UNIX_EPOCH},
};

use rgit_kernel::merge::{self, BlobPlan};

use crate::{
    Error, ObjectId, ObjectKind, Repository,
    diff::{Version, render_patch, validate_literal_paths},
    fsx::{Anchor, Kind, Meta},
    inspection::{StoredEntry, hash_bytes, validate_path},
    store::HashKind,
};

use super::{
    LockFile,
    branch::{LocalRepository, WorkflowError, read},
    failpoint, hash_object,
};

const TRACKING: &[u8] = b"MERGE_RR";
const CACHE: &[u8] = b"rr-cache";
const LIMIT: usize = 64 * 1024 * 1024;
const MAX_VARIANTS: usize = 1024;

struct Session {
    autoupdate: Option<bool>,
    notices: Vec<u8>,
}

thread_local! {
    static SESSION: RefCell<Option<Session>> = const { RefCell::new(None) };
}

/// Run `run` with an explicit `--[no-]rerere-autoupdate` choice and collect
/// the progress notices that C Git prints on standard error.
///
/// Without a session, `rerere.autoUpdate` decides staging and notices are
/// discarded. Sessions nest; the inner session's notices are returned by the
/// inner call only.
pub fn with_rerere_session<T>(autoupdate: Option<bool>, run: impl FnOnce() -> T) -> (T, Vec<u8>) {
    struct Restore(Option<Option<Session>>);
    impl Drop for Restore {
        fn drop(&mut self) {
            if let Some(previous) = self.0.take() {
                SESSION.replace(previous);
            }
        }
    }
    let mut restore = Restore(Some(SESSION.replace(Some(Session {
        autoupdate,
        notices: Vec::new(),
    }))));
    let result = run();
    let previous = restore.0.take().flatten();
    let notices = SESSION
        .replace(previous)
        .map(|session| session.notices)
        .unwrap_or_default();
    (result, notices)
}

fn notice(parts: &[&[u8]]) {
    SESSION.with_borrow_mut(|session| {
        if let Some(session) = session {
            for part in parts {
                session.notices.extend_from_slice(part);
            }
            session.notices.push(b'\n');
        }
    });
}

fn session_autoupdate() -> Option<bool> {
    SESSION.with_borrow(|session| session.as_ref().and_then(|session| session.autoupdate))
}

pub enum RerereAction<'a> {
    Run,
    Status,
    Diff,
    Remaining,
    Clear,
    Forget(&'a [Vec<u8>]),
    Gc,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct Record {
    id: ObjectId,
    variant: usize,
}

struct Forget {
    record: Record,
    post: Option<Meta>,
    preimage: Option<Vec<u8>>,
}

type Records = BTreeMap<Vec<u8>, Record>;
type Conflicts<'a> = BTreeMap<&'a [u8], [Option<&'a StoredEntry>; 3]>;

fn conflict_paths(entries: &[StoredEntry]) -> Conflicts<'_> {
    let mut conflicts = Conflicts::new();
    for entry in entries.iter().filter(|entry| entry.stage != 0) {
        conflicts.entry(entry.path.as_slice()).or_insert([None; 3])[usize::from(entry.stage) - 1] =
            Some(entry);
    }
    conflicts
}

fn parse_records(bytes: &[u8], hash: HashKind) -> Result<Records, Error> {
    let mut records = Records::new();
    if bytes.is_empty() {
        return Ok(records);
    }
    let body = bytes
        .strip_suffix(b"\0")
        .ok_or(WorkflowError::Malformed("MERGE_RR delimiter"))?;
    for row in body.split(|&b| b == 0) {
        let width = 2 * hash.byte_len();
        let (hex, parsed) = row
            .split_at_checked(width)
            .ok_or(WorkflowError::Malformed("MERGE_RR id"))?;
        let tab = parsed
            .iter()
            .position(|&b| b == b'\t')
            .ok_or(WorkflowError::Malformed("MERGE_RR path"))?;
        let path = &parsed[tab + 1..];
        validate_path(path)?;
        let variant = if tab == 0 {
            0
        } else {
            parse_variant(&parsed[..tab]).ok_or(WorkflowError::Malformed("MERGE_RR variant"))?
        };
        if !hex
            .iter()
            .all(|b| b.is_ascii_digit() || matches!(b, b'a'..=b'f'))
        {
            return Err(WorkflowError::Malformed("MERGE_RR id").into());
        }
        let record = Record {
            id: ObjectId::from_hex(hex)?,
            variant,
        };
        if records.insert(path.to_vec(), record).is_some() {
            return Err(WorkflowError::Malformed("duplicate MERGE_RR path").into());
        }
    }
    Ok(records)
}

fn parse_variant(suffix: &[u8]) -> Option<usize> {
    let suffix = suffix.strip_prefix(b".")?;
    if suffix.starts_with(b"0") {
        return None;
    }
    let number = std::str::from_utf8(suffix).ok()?.parse::<usize>().ok()?;
    (suffix.iter().all(u8::is_ascii_digit) && (1..MAX_VARIANTS).contains(&number)).then_some(number)
}

fn name(prefix: &[u8], variant: usize) -> Vec<u8> {
    if variant == 0 {
        prefix.to_vec()
    } else {
        [prefix, format!(".{variant}").as_bytes()].concat()
    }
}

fn directory(cache: &Anchor, id: ObjectId, create: bool) -> Result<Option<Anchor>, Error> {
    let name = id.to_string();
    let name = name.as_bytes();
    if cache.lstat(name)?.is_none() {
        if !create {
            return Ok(None);
        }
        cache.mkdir(name)?;
        cache.sync_component(crate::fsx::FsyncComponent::Reference)?;
    }
    Ok(Some(cache.sub(name)?))
}

#[derive(Default)]
struct Images {
    pre: Option<Vec<u8>>,
    post: Option<Vec<u8>>,
}

fn variants(dir: &Anchor) -> Result<BTreeSet<usize>, Error> {
    let mut numbers = BTreeSet::new();
    for (name, _) in dir.read_dir(b"")? {
        for prefix in [b"preimage".as_slice(), b"postimage"] {
            if let Some(suffix) = name.strip_prefix(prefix) {
                if suffix.is_empty() {
                    numbers.insert(0);
                } else if let Some(variant) = parse_variant(suffix) {
                    numbers.insert(variant);
                }
            }
        }
    }
    Ok(numbers)
}

fn images(dir: &Anchor, variant: usize) -> Result<Images, Error> {
    Ok(Images {
        pre: read(dir, &name(b"preimage", variant), LIMIT)?,
        post: read(dir, &name(b"postimage", variant), LIMIT)?,
    })
}

fn publish(dir: &Anchor, path: &[u8], previous: Option<&[u8]>, data: &[u8]) -> Result<(), Error> {
    if previous == Some(data) {
        return Ok(());
    }
    let mut lock = LockFile::acquire_at(dir, path, crate::fsx::FsyncComponent::Reference)?;
    if read(dir, path, LIMIT)?.as_deref() != previous {
        return Err(WorkflowError::Conflict(path.to_vec()).into());
    }
    lock.write_all(data)?;
    lock.sync_content()?;
    failpoint("rerere.before-image")?;
    lock.publish_synced()
}

fn remove(dir: &Anchor, path: &[u8], observed: Meta) -> Result<(), Error> {
    let lock = LockFile::acquire_at(dir, path, crate::fsx::FsyncComponent::Reference)?;
    lock.confirm_ownership()?;
    if dir.lstat(path)? != Some(observed) {
        return Err(WorkflowError::Conflict(path.to_vec()).into());
    }
    dir.unlink(path)?;
    dir.sync_component(crate::fsx::FsyncComponent::Reference)
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Marker {
    Start,
    Base,
    Split,
    End,
}

pub(super) fn has_marker(data: &[u8], width: usize) -> bool {
    data.split_inclusive(|b| *b == b'\n')
        .any(|line| marker(line, width).is_some())
}

fn marker(line: &[u8], width: usize) -> Option<Marker> {
    let byte = *line.first()?;
    let mark = match byte {
        b'<' => Marker::Start,
        b'|' => Marker::Base,
        b'=' => Marker::Split,
        b'>' => Marker::End,
        _ => return None,
    };
    let (prefix, tail) = line.split_at_checked(width)?;
    if prefix.iter().any(|&b| b != byte)
        || !tail.first().is_some_and(|b| b.is_ascii_whitespace())
        || (mark == Marker::Split && !tail.iter().all(u8::is_ascii_whitespace))
    {
        return None;
    }
    Some(mark)
}

fn write_marker(out: &mut Vec<u8>, byte: u8, width: usize) {
    out.resize(out.len() + width, byte);
    out.push(b'\n');
}

type Lines<'a> = std::slice::SplitInclusive<'a, u8, fn(&u8) -> bool>;

fn hunk(lines: &mut Lines<'_>, width: usize, depth: usize, key: &mut Vec<u8>) -> Option<Vec<u8>> {
    if depth >= 64 {
        return None;
    }
    let mut sides = [Vec::new(), Vec::new()];
    let mut state = Marker::Start;
    loop {
        let line = lines.next()?;
        let nested;
        let content = match marker(line, width) {
            Some(Marker::End) if state == Marker::Split => break,
            Some(Marker::Base) if state == Marker::Start => {
                state = Marker::Base;
                continue;
            }
            Some(Marker::Split) if state != Marker::Split => {
                state = Marker::Split;
                continue;
            }
            Some(Marker::Start) => {
                nested = hunk(lines, width, depth + 1, key)?;
                nested.as_slice()
            }
            Some(_) => return None,
            None => line,
        };
        match state {
            Marker::Start => sides[0].extend_from_slice(content),
            Marker::Split => sides[1].extend_from_slice(content),
            Marker::Base => {}
            Marker::End => return None,
        }
    }
    if sides[0] > sides[1] {
        sides.swap(0, 1);
    }
    if depth == 0 {
        for side in &sides {
            key.extend_from_slice(side);
            key.push(0);
        }
    }
    let mut normalized = Vec::new();
    write_marker(&mut normalized, b'<', width);
    normalized.extend_from_slice(&sides[0]);
    write_marker(&mut normalized, b'=', width);
    normalized.extend_from_slice(&sides[1]);
    write_marker(&mut normalized, b'>', width);
    Some(normalized)
}

enum Conflict {
    Text(ObjectId, Vec<u8>),
    Resolved,
    Unusable,
}

fn normalize(hash: HashKind, data: &[u8], width: usize) -> Result<Conflict, Error> {
    if data.contains(&0) {
        return Ok(Conflict::Unusable);
    }
    let mut lines: Lines<'_> = data.split_inclusive(|b| *b == b'\n');
    let mut key = Vec::new();
    let mut normalized = Vec::new();
    while let Some(line) = lines.next() {
        match marker(line, width) {
            Some(Marker::Start) => {
                let Some(hunk) = hunk(&mut lines, width, 0, &mut key) else {
                    return Ok(Conflict::Unusable);
                };
                normalized.extend(hunk);
            }
            Some(_) => return Ok(Conflict::Unusable),
            None => normalized.extend_from_slice(line),
        }
    }
    if key.is_empty() {
        return Ok(Conflict::Resolved);
    }
    Ok(Conflict::Text(hash_bytes(hash, &key)?, normalized))
}

fn worktree_file(wt: &Anchor, path: &[u8]) -> Result<Option<(Meta, Vec<u8>)>, Error> {
    let Some(meta) = wt.lstat(path)? else {
        return Ok(None);
    };
    if !matches!(meta.kind, Kind::File { .. }) {
        return Ok(None);
    }
    if meta.len > LIMIT as u64 {
        return Err(WorkflowError::Limit("rerere worktree file").into());
    }
    let (file, opened) = wt.open_read(path)?;
    let mut bytes = Vec::new();
    file.take(LIMIT as u64 + 1).read_to_end(&mut bytes)?;
    if bytes.len() > LIMIT || meta != opened || wt.lstat(path)? != Some(opened) {
        return Err(WorkflowError::ChangedPath(path.to_vec()).into());
    }
    Ok(Some((meta, bytes)))
}

fn marker_width(
    query: &mut crate::check_meta::MetadataQuery<'_>,
    path: &[u8],
) -> Result<usize, Error> {
    let attributes = query.check_attributes(path, &[b"conflict-marker-size"], false)?;
    Ok(attributes
        .iter()
        .find_map(|(_, attribute)| {
            let crate::store::attributes::Attribute::Value(value) = attribute else {
                return None;
            };
            let width = std::str::from_utf8(value).ok()?.parse::<usize>().ok()?;
            (1..=1024).contains(&width).then_some(width)
        })
        .unwrap_or(7))
}

impl Repository {
    pub(super) fn rerere_automatic(&self) -> Result<(), Error> {
        self.rerere(RerereAction::Run).map(|_| ())
    }

    pub(super) fn rerere_clear(&self) -> Result<(), Error> {
        self.rerere(RerereAction::Clear).map(|_| ())
    }

    pub fn rerere(&self, action: RerereAction<'_>) -> Result<Vec<u8>, Error> {
        let _fsync = self.enter_fsync_policy()?;
        if matches!(action, RerereAction::Run)
            && self.work_dir().is_some()
            && self.rerere_autoupdate()?
        {
            // Refuse staging that `add` would reject before replaying anything.
            super::merge::can_stage_resolution(self, &self.git_dir_anchor()?)?;
        }
        let (output, replayed) = self.rerere_locked(action)?;
        // Staging takes the index lock, so it runs after the rerere locks
        // are released and the tracking record is published.
        self.rerere_stage(replayed)?;
        Ok(output)
    }

    fn rerere_locked(&self, action: RerereAction<'_>) -> Result<(Vec<u8>, Vec<Vec<u8>>), Error> {
        let common = self.common_anchor()?;
        let cache = common.lstat(CACHE)?;
        if !self
            .config_bool("rerere.enabled")?
            .unwrap_or(cache.is_some())
        {
            return Ok((Vec::new(), Vec::new()));
        }
        let local = LocalRepository::from_store(crate::store::Repository::discover_transport(
            self.work_dir().unwrap_or_else(|| self.git_dir()),
        )?)?;
        if local.common.id()? != common.id()? || local.git.id()? != self.git_dir_anchor()?.id()? {
            return Err(WorkflowError::Conflict(b"repository roots".to_vec()).into());
        }
        if !matches!(action, RerereAction::Gc) {
            local.workdir()?;
        }
        if let RerereAction::Forget(paths) = &action {
            validate_literal_paths(paths)?;
        }
        let previous = read(&local.git, TRACKING, LIMIT)?;
        let mut records = parse_records(previous.as_deref().unwrap_or_default(), local.hash())?;
        match action {
            RerereAction::Status => {
                return Ok((paths_output(records.keys().map(Vec::as_slice)), Vec::new()));
            }
            RerereAction::Remaining => {
                let index = self.read_index_anchored(&local.git)?;
                let conflicts = conflict_paths(&index.entries);
                let mut remaining = Vec::new();
                let mut attributes = self.metadata_query(true)?;
                for (path, stages) in conflicts {
                    let usable = stages[1..].iter().all(|stage| {
                        stage.is_some_and(|row| matches!(row.mode, 0o100644 | 0o100755))
                    });
                    let resolved = if let Some((_, data)) = worktree_file(local.workdir()?, path)? {
                        matches!(
                            normalize(local.hash(), &data, marker_width(&mut attributes, path)?)?,
                            Conflict::Resolved
                        )
                    } else {
                        false
                    };
                    if records.contains_key(path) || !usable || !resolved {
                        remaining.push(path);
                    }
                }
                return Ok((paths_output(remaining), Vec::new()));
            }
            RerereAction::Diff => {
                let mut output = Vec::new();
                if cache.is_some() {
                    let cache = local.common.sub(CACHE)?;
                    for (path, record) in &records {
                        if let Some(dir) = directory(&cache, record.id, false)?
                            && let Some(before) =
                                read(&dir, &name(b"preimage", record.variant), LIMIT)?
                            && let Some((_, after)) = worktree_file(local.workdir()?, path)?
                        {
                            let version = |data: Vec<u8>| {
                                let id = hash_object(local.hash(), ObjectKind::Blob, &data)?;
                                Ok::<_, Error>(Version {
                                    mode: 0o100644,
                                    id,
                                    data,
                                })
                            };
                            let mut patch = Vec::new();
                            render_patch(
                                &mut patch,
                                path,
                                Some(&version(before)?),
                                Some(&version(after)?),
                            )?;
                            if let Some(start) = patch
                                .split_inclusive(|&b| b == b'\n')
                                .scan(0, |offset, line| {
                                    let start = *offset;
                                    *offset += line.len();
                                    Some((start, line))
                                })
                                .find_map(|(offset, line)| {
                                    line.starts_with(b"--- ").then_some(offset)
                                })
                            {
                                output.extend_from_slice(&patch[start..]);
                            }
                        }
                    }
                }
                return Ok((output, Vec::new()));
            }
            RerereAction::Run
            | RerereAction::Clear
            | RerereAction::Forget(_)
            | RerereAction::Gc => {}
        }

        if cache.is_none() && matches!(action, RerereAction::Clear | RerereAction::Gc) {
            return Ok((Vec::new(), Vec::new()));
        }
        let mut track_lock =
            LockFile::acquire_at(&local.git, TRACKING, crate::fsx::FsyncComponent::Reference)?;
        if read(&local.git, TRACKING, LIMIT)? != previous {
            return Err(WorkflowError::Conflict(TRACKING.to_vec()).into());
        }
        if cache.is_none() {
            local.common.mkdir(CACHE)?;
            local
                .common
                .sync_component(crate::fsx::FsyncComponent::Reference)?;
        }
        let cache = local.common.sub(CACHE)?;
        let _cache_guard = LockFile::acquire_at(
            &local.common,
            b"rr-cache",
            crate::fsx::FsyncComponent::Reference,
        )?;
        let mut forget = Vec::new();
        let mut forgotten = Vec::new();
        let mut replayed = Vec::new();
        match action {
            RerereAction::Run => {
                replayed = self.rerere_update(&local, &cache, &mut records)?;
            }
            RerereAction::Forget(paths) => {
                (forget, forgotten) = self.rerere_forget(&local, &cache, &mut records, paths)?;
            }
            RerereAction::Clear => {
                for record in records.values() {
                    let Some(dir) = directory(&cache, record.id, false)? else {
                        continue;
                    };
                    let pre = name(b"preimage", record.variant);
                    if dir.lstat(&name(b"postimage", record.variant))?.is_none()
                        && let Some(meta) = dir.lstat(&pre)?
                    {
                        remove(&dir, &pre, meta)?;
                        if dir.read_dir(b"")?.is_empty() {
                            drop(dir);
                            cache.rmdir(record.id.to_string().as_bytes())?;
                            cache.sync_component(crate::fsx::FsyncComponent::Reference)?;
                        }
                    }
                }
                records.clear();
            }
            RerereAction::Gc => {
                self.rerere_gc(&cache, &records)?;
                return Ok((Vec::new(), Vec::new()));
            }
            RerereAction::Status | RerereAction::Diff | RerereAction::Remaining => {
                return Err(Error::Injected("rerere read action reached publication"));
            }
        }
        let mut output = Vec::new();
        for (path, record) in records {
            output.extend_from_slice(&name(record.id.to_string().as_bytes(), record.variant));
            output.push(b'\t');
            output.extend_from_slice(&path);
            output.push(0);
        }
        if previous.as_deref() != Some(output.as_slice()) {
            track_lock.write_all(&output)?;
            track_lock.sync_content()?;
            failpoint("rerere.before-tracking")?;
            track_lock.publish_synced()?;
        }
        // The tracking row makes a retry find the variant even after its
        // postimage is gone. Before the row exists, keep the old pair usable.
        for edit in forget {
            let dir = directory(&cache, edit.record.id, false)?
                .ok_or(WorkflowError::Malformed("missing rerere directory"))?;
            if let Some(meta) = edit.post {
                remove(&dir, &name(b"postimage", edit.record.variant), meta)?;
            }
            if let Some(image) = edit.preimage {
                let path = name(b"preimage", edit.record.variant);
                let old = read(&dir, &path, LIMIT)?;
                publish(&dir, &path, old.as_deref(), &image)?;
            }
        }
        for path in &forgotten {
            notice(&[b"Updated preimage for '", path, b"'"]);
            notice(&[b"Forgot resolution for '", path, b"'"]);
        }
        Ok((Vec::new(), replayed))
    }

    fn rerere_autoupdate(&self) -> Result<bool, Error> {
        Ok(match session_autoupdate() {
            Some(value) => value,
            None => self.config_bool("rerere.autoupdate")?.unwrap_or(false),
        })
    }

    fn rerere_stage(&self, replayed: Vec<Vec<u8>>) -> Result<(), Error> {
        if !replayed.is_empty() {
            let autoupdate = self.rerere_autoupdate()?;
            if autoupdate {
                let paths = replayed
                    .iter()
                    .map(|path| crate::BStr::new(path.as_slice()))
                    .collect::<Vec<_>>();
                self.add(&paths)?;
            }
            let verb: &[u8] = if autoupdate {
                b"Staged '"
            } else {
                b"Resolved '"
            };
            for path in &replayed {
                notice(&[verb, path, b"' using previous resolution."]);
            }
        }
        Ok(())
    }

    fn rerere_update(
        &self,
        local: &LocalRepository,
        cache: &Anchor,
        records: &mut Records,
    ) -> Result<Vec<Vec<u8>>, Error> {
        let mut replayed = Vec::new();
        let wt = local.workdir()?;
        let index = self.read_index_anchored(&local.git)?;
        let conflicts = conflict_paths(&index.entries);
        let paths = conflicts
            .keys()
            .copied()
            .chain(records.keys().map(Vec::as_slice))
            .map(<[u8]>::to_vec)
            .collect::<BTreeSet<_>>();
        let mut attributes = self.metadata_query(true)?;
        for path in paths {
            let Some((meta, data)) = worktree_file(wt, &path)? else {
                continue;
            };
            let width = marker_width(&mut attributes, &path)?;
            match normalize(local.hash(), &data, width)? {
                Conflict::Resolved => {
                    if let Some(record) = records.get(&path).copied()
                        && let Some(dir) = directory(cache, record.id, false)?
                    {
                        let stored = images(&dir, record.variant)?;
                        if stored.pre.is_some() && stored.post.is_none() {
                            publish(&dir, &name(b"postimage", record.variant), None, &data)?;
                            notice(&[b"Recorded resolution for '", &path, b"'."]);
                        }
                        records.remove(&path);
                    }
                }
                Conflict::Unusable => {}
                Conflict::Text(id, normalized) => {
                    if !conflicts.contains_key(path.as_slice()) {
                        continue;
                    }
                    let dir = directory(cache, id, true)?
                        .ok_or(Error::Injected("rerere cache directory"))?;
                    if let Some((_, resolution)) = replay(&dir, &normalized)? {
                        failpoint("rerere.before-worktree")?;
                        let oid = hash_object(local.hash(), ObjectKind::Blob, &resolution)?.oid();
                        super::switch::replace_regular(wt, &path, meta, &data, (resolution, oid))?;
                        records.remove(&path);
                        replayed.push(path);
                    } else {
                        let known = records
                            .get(&path)
                            .filter(|entry| entry.id == id)
                            .map(|entry| entry.variant);
                        let occupied = variants(&dir)?;
                        let mut reusable = None;
                        for &variant in &occupied {
                            if records
                                .values()
                                .any(|record| record.id == id && record.variant == variant)
                            {
                                continue;
                            }
                            let stored = images(&dir, variant)?;
                            if stored.post.is_none() && stored.pre.as_deref() == Some(&normalized) {
                                reusable = Some(variant);
                                break;
                            }
                        }
                        let variant = match known.or(reusable) {
                            Some(variant) => variant,
                            None => (0..MAX_VARIANTS)
                                .find(|i| !occupied.contains(i))
                                .ok_or(WorkflowError::Limit("rerere variants"))?,
                        };
                        let pre = name(b"preimage", variant);
                        let old = read(&dir, &pre, LIMIT)?;
                        publish(&dir, &pre, old.as_deref(), &normalized)?;
                        if known.is_none() {
                            notice(&[b"Recorded preimage for '", &path, b"'"]);
                        }
                        records.insert(path, Record { id, variant });
                    }
                }
            }
        }
        Ok(replayed)
    }

    fn rerere_forget(
        &self,
        local: &LocalRepository,
        cache: &Anchor,
        records: &mut Records,
        paths: &[Vec<u8>],
    ) -> Result<(Vec<Forget>, Vec<Vec<u8>>), Error> {
        let mut forgotten = Vec::new();
        let index = self.read_index_anchored(&local.git)?;
        let db = local.store.object_database()?;
        let mut reader = crate::store::odb::ReadSession::new(&db);
        let mut attributes = self.metadata_query(true)?;
        let mut forget = Vec::new();
        let mut seen = BTreeSet::new();
        let mut staged_bytes = 0usize;
        for (path, stages) in conflict_paths(&index.entries) {
            if !paths.iter().any(|spec| {
                spec == b"."
                    || spec == path
                    || path
                        .strip_prefix(spec.as_slice())
                        .is_some_and(|tail| tail.starts_with(b"/"))
            }) {
                continue;
            }
            let width = marker_width(&mut attributes, path)?;
            let input = if let Some((_, data)) = worktree_file(local.workdir()?, path)?
                && matches!(normalize(local.hash(), &data, width)?, Conflict::Text(..))
            {
                data
            } else {
                let contents = stages.map(|row| {
                    row.map(|row| reader.read(row.id.oid()).map(|obj| obj.data))
                        .transpose()
                });
                let [base, ours, theirs] = contents;
                let (Some(ours), Some(theirs)) = (ours?, theirs?) else {
                    continue;
                };
                match merge::merge_blob_with_marker_width(
                    &base?.unwrap_or_default(),
                    &ours,
                    &theirs,
                    b"HEAD",
                    b"other",
                    width,
                )
                .map_err(|_| WorkflowError::Limit("rerere conflict reconstruction"))?
                {
                    BlobPlan::Conflict(data) => data,
                    BlobPlan::Clean(_) | BlobPlan::BinaryConflict => continue,
                }
            };
            let Conflict::Text(id, normalized) = normalize(local.hash(), &input, width)? else {
                continue;
            };
            let Some(dir) = directory(cache, id, false)? else {
                continue;
            };
            let variant = match replay(&dir, &normalized)? {
                Some((variant, _)) => variant,
                None => match records.get(path).filter(|record| record.id == id) {
                    Some(record) if dir.lstat(&name(b"postimage", record.variant))?.is_none() => {
                        record.variant
                    }
                    Some(_) => continue,
                    None => continue,
                },
            };
            let pre = read(&dir, &name(b"preimage", variant), LIMIT)?;
            let post = dir.lstat(&name(b"postimage", variant))?;
            let record = Record { id, variant };
            records.insert(path.to_vec(), record);
            forgotten.push(path.to_vec());
            if !seen.insert((id, variant)) {
                continue;
            }
            let preimage = (pre.as_deref() != Some(normalized.as_slice())).then_some(normalized);
            staged_bytes = staged_bytes.saturating_add(preimage.as_ref().map_or(0, Vec::len));
            if staged_bytes > LIMIT {
                return Err(WorkflowError::Limit("rerere forget preimages").into());
            }
            forget.push(Forget {
                record,
                post,
                preimage,
            });
        }
        Ok((forget, forgotten))
    }

    fn rerere_gc(&self, cache: &Anchor, records: &Records) -> Result<(), Error> {
        let days = |key: &str, default| -> Result<u64, Error> {
            self.config_value(key).map_or(Ok(default), |value| {
                std::str::from_utf8(value)
                    .ok()
                    .and_then(|value| value.trim().parse().ok())
                    .ok_or_else(|| WorkflowError::Malformed("rerere expiry days").into())
            })
        };
        let resolved = days("gc.rerereresolved", 60)?;
        let unresolved = days("gc.rerereunresolved", 15)?;
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_err(super::branch::boxed)?
            .as_secs();
        for (name_bytes, kind) in cache.read_dir(b"")? {
            if kind != Kind::Dir || name_bytes.len() != self.object_hash().byte_len() * 2 {
                continue;
            }
            let Ok(id) = ObjectId::from_hex(&name_bytes) else {
                continue;
            };
            let dir = cache.sub(&name_bytes)?;
            for variant in variants(&dir)? {
                if records
                    .values()
                    .any(|record| *record == (Record { id, variant }))
                {
                    continue;
                }
                let paths = [
                    name(b"preimage", variant),
                    name(b"postimage", variant),
                    name(b"thisimage", variant),
                ];
                let [pre, post, this] = paths.each_ref().map(|path| dir.lstat(path));
                let (pre, post, this) = (pre?, post?, this?);
                let expiry = if post.is_some() { resolved } else { unresolved };
                if let Some(meta) = post.or(pre)
                    && now.saturating_sub(meta.mtime.0.max(0) as u64)
                        > expiry.saturating_mul(86_400)
                {
                    for (path, meta) in paths.iter().zip([pre, post, this]) {
                        if let Some(meta) =
                            meta.filter(|meta| matches!(meta.kind, Kind::File { .. }))
                        {
                            remove(&dir, path, meta)?;
                        }
                    }
                }
            }
            if dir.read_dir(b"")?.is_empty() {
                drop(dir);
                cache.rmdir(&name_bytes)?;
                cache.sync_component(crate::fsx::FsyncComponent::Reference)?;
            }
        }
        Ok(())
    }
}

fn paths_output<'a>(paths: impl IntoIterator<Item = &'a [u8]>) -> Vec<u8> {
    paths
        .into_iter()
        .flat_map(|path| path.iter().copied().chain(*b"\n"))
        .collect()
}

fn replay(dir: &Anchor, current: &[u8]) -> Result<Option<(usize, Vec<u8>)>, Error> {
    for variant in variants(dir)? {
        let Images {
            pre: Some(pre),
            post: Some(post),
        } = images(dir, variant)?
        else {
            continue;
        };
        if let BlobPlan::Clean(data) = merge::merge_blob(&pre, current, &post, b"", b"")
            .map_err(|_| WorkflowError::Limit("rerere resolution merge"))?
        {
            return Ok(Some((variant, data)));
        }
    }
    Ok(None)
}
