//! Optional evidence for read-only inspection. Keep Git's index independent.

use std::collections::{BTreeMap, HashMap};
use std::fs::File;
use std::io::Read;
use std::num::NonZeroU32;
use std::os::fd::AsFd;
use std::os::unix::fs::MetadataExt;
use std::time::SystemTime;

use crate::fsx::{Anchor, Kind, Meta};
use crate::inspection::{Stat, validate_path};
use crate::store::index::EntryRef;
use crate::write::{Advisory, LockFile, failpoint, hash_object};
use crate::{Error, HashKind, ObjectId, ObjectKind, Repository};

const NAME: &[u8] = b"rgit-apfs-gen";
const LOCK: &[u8] = b"rgit-apfs-gen.lock";
const MAGIC: &[u8] = b"RAGC\x01";
const MAX_BYTES: usize = 32 * 1024 * 1024;
const MAX_ENTRIES: usize = 250_000;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct FileStat {
    dev: i32,
    ino: u64,
    size: u64,
    executable: bool,
    mtime: (i64, u32),
    ctime: (i64, u32),
}

impl FileStat {
    fn from_meta(meta: Meta) -> Option<Self> {
        let Kind::File { executable } = meta.kind else {
            return None;
        };
        Some(Self {
            dev: meta.id.volume as i32,
            ino: u64::try_from(meta.id.index).ok()?,
            size: meta.len,
            executable,
            mtime: meta.mtime,
            ctime: meta.ctime,
        })
    }

    fn from_file(file: &File) -> Option<Self> {
        let meta = file.metadata().ok()?;
        Some(Self {
            dev: meta.dev() as i32,
            ino: meta.ino(),
            size: meta.size(),
            executable: meta.mode() & 0o111 != 0,
            mtime: (meta.mtime(), u32::try_from(meta.mtime_nsec()).ok()?),
            ctime: (meta.ctime(), u32::try_from(meta.ctime_nsec()).ok()?),
        })
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Baseline {
    stat: FileStat,
    generation: NonZeroU32,
    id: ObjectId,
    mode: u32,
}

/// Evidence from the descriptor opened for the ordinary content read.
pub(crate) struct BeforeRead {
    stat: FileStat,
    generation: NonZeroU32,
}

impl BeforeRead {
    pub(crate) fn sample(file: &File, opened: Meta) -> Option<Self> {
        Some(Self {
            stat: FileStat::from_meta(opened)?,
            generation: rgit_fs_macos::write_generation(file.as_fd()).ok()??,
        })
    }
}

type Entries = HashMap<Vec<u8>, (FileStat, Option<NonZeroU32>)>;

pub(crate) struct Inspection<'a> {
    root: &'a Anchor,
    dirs: crate::fsx::DirCache<'a>,
    cache: Option<Cache>,
    // Retain observations for the inspection. Sorted paths can revisit a
    // parent after a child, so caching only the last directory rescans wide
    // parents on alternating files and directories.
    batches: HashMap<Vec<u8>, Option<Entries>>,
    remaining: usize,
    index_seconds: i64,
    permit_apfs_stat: bool,
}

impl<'a> Inspection<'a> {
    pub(crate) fn new(
        repo: &Repository,
        root: &'a Anchor,
        git: &Anchor,
        modified: SystemTime,
    ) -> Self {
        let enabled = repo
            .config_value("rgit.apfsGenCache")
            .is_none_or(|value| value.eq_ignore_ascii_case(b"auto"));
        let cache = if enabled && matches!(root.is_apfs(), Ok(true)) {
            Cache::load(git, repo.object_hash()).ok()
        } else {
            None
        };
        // With auto enabled, a cache that could not be read or decoded
        // also declines the optional stat shortcut on APFS.
        let permit_apfs_stat = !enabled || cache.as_ref().is_some_and(|cache| cache.valid);
        Self {
            root,
            dirs: crate::fsx::DirCache::new(root),
            cache,
            permit_apfs_stat,
            batches: HashMap::new(),
            remaining: MAX_ENTRIES,
            index_seconds: modified
                .duration_since(SystemTime::UNIX_EPOCH)
                .ok()
                .and_then(|age| i64::try_from(age.as_secs()).ok())
                .unwrap_or(i64::MIN),
        }
    }

    pub(crate) fn remember(&mut self, path: &[u8], batch: WalkBatch) {
        if batch.count <= self.remaining {
            self.remaining -= batch.count;
            self.batches.insert(path.to_vec(), Some(batch.entries));
            super::bump_status_perf(|work| work.apfs_walk_batches += 1);
        }
    }

    fn has_baseline(&self, path: &[u8]) -> bool {
        self.cache
            .as_ref()
            .is_some_and(|cache| cache.get(path).is_some())
    }

    pub(crate) fn candidate(&self, entry: EntryRef<'_>) -> bool {
        self.cache.is_some()
            && entry.stage == 0
            && !entry.intent_to_add
            && !entry.assume_valid
            && !entry.skip_worktree
            && matches!(entry.mode, 0o100644 | 0o100755)
            && entry.stat != Stat::default()
            && i64::from(entry.stat.mtime.secs) < self.index_seconds
    }

    pub(crate) fn unchanged(&mut self, entry: EntryRef<'_>, filemode: bool) -> bool {
        let Some(row) = self.cache.as_ref().and_then(|c| c.get(entry.path)).copied() else {
            return false;
        };
        if row.id != entry.id || row.mode != entry.mode {
            return false;
        }
        self.observed(entry.path).is_some_and(|(stat, generation)| {
            stat == row.stat
                && (!filemode || stat.executable == (entry.mode == 0o100755))
                && generation == Some(row.generation)
                && stat.mtime.0 < self.index_seconds
        })
    }

    /// Fetch the generation guard by directory while preserving the same
    /// per-inspection entry budget as the serial path. Only matching stat
    /// candidates and verified baselines will consult these observations.
    pub(crate) fn preload<'p>(&mut self, parents: impl Iterator<Item = &'p [u8]>, workers: usize) {
        if workers < 2 || self.remaining == 0 {
            return;
        }
        let mut parents: Vec<_> = parents.collect();
        // Consecutive siblings usually dominate a window. Hash only the
        // distinct parents and still coalesce revisits after a child.
        parents.dedup();
        parents.retain(|parent| !self.batches.contains_key(*parent));
        parents.sort_unstable();
        parents.dedup();
        if parents.len() < workers {
            return;
        }
        let root = self.root;
        let budget = self.remaining / workers;
        let io = crate::fsx::current_io_scope();
        std::thread::scope(|scope| {
            let mut handles = Vec::new();
            for chunk in parents.chunks(parents.len().div_ceil(workers)) {
                let io = io.clone();
                let work = move || {
                    let _guard = crate::fsx::enter_io_scope(io);
                    let mut dirs = crate::fsx::DirCache::new(root);
                    let mut remaining = budget;
                    let mut batches = Vec::with_capacity(chunk.len());
                    for &parent in chunk {
                        if remaining == 0 {
                            break;
                        }
                        let entries = dirs.get_held(parent).ok().and_then(|dir| {
                            if parent.is_empty() {
                                return batch(&dir, &mut remaining);
                            }
                            // Sorted, distinct parents in a worker-local
                            // cache. No other reader owns their offsets.
                            let entries = dir.apfs_fresh_entries(remaining)?;
                            remaining -= entries.len();
                            observations(&dir, entries)
                        });
                        batches.push((parent.to_vec(), entries));
                    }
                    (budget - remaining, batches)
                };
                if let Ok(handle) = std::thread::Builder::new().spawn_scoped(scope, work) {
                    handles.push(handle);
                }
            }
            for handle in handles {
                if let Ok((count, batches)) = handle.join() {
                    self.remaining -= count;
                    self.batches.extend(batches);
                }
            }
        });
    }

    /// Use the same anchored observation for both stat and generation
    /// checks. Missing metadata still takes the no-follow lstat path.
    pub(crate) fn stat_match(
        &self,
        trust: &super::Trust,
        pos: usize,
        entry: &EntryRef<'_>,
    ) -> Option<bool> {
        self.guarded_match(&trust.policy, entry, trust.monitor_clean(pos, entry.path))
    }

    pub(crate) fn guarded_match(
        &self,
        policy: &super::StatPolicy,
        entry: &EntryRef<'_>,
        monitor_clean: bool,
    ) -> Option<bool> {
        let (parent, leaf) = parent_leaf(entry.path);
        let (stat, generation) = self.batches.get(parent)?.as_ref()?.get(leaf)?;
        Some(self.matches_observation(policy, entry, monitor_clean, stat, *generation))
    }

    /// Every recorded field except the owner equals the live one, and no
    /// writable mapping can be changing the file. A changed owner or a past
    /// mapped write advances ctime, which is compared unconditionally, so no
    /// baseline is needed. The caller rules out racy timestamps.
    pub(crate) fn exact_match(&mut self, entry: &EntryRef<'_>) -> bool {
        let permit = self.permit_apfs_stat;
        self.observed(entry.path).is_some_and(|(live, generation)| {
            let row = &entry.stat;
            permit
                && generation.is_some()
                && entry.mode == if live.executable { 0o100755 } else { 0o100644 }
                && row.size == live.size as u32
                && row.dev == live.dev as u32
                && row.ino == live.ino as u32
                && (row.mtime.secs, row.mtime.nsecs) == (live.mtime.0 as u32, live.mtime.1)
                && (row.ctime.secs, row.ctime.nsecs) == (live.ctime.0 as u32, live.ctime.1)
        })
    }

    /// Consume a single directory's observations before dropping the names.
    /// Use precisely the same eligibility checks as a retained walk batch.
    pub(crate) fn stage_match(
        &self,
        policy: &super::StatPolicy,
        entry: &EntryRef<'_>,
        batch: &WalkBatch,
        leaf: &[u8],
    ) -> bool {
        batch.entries.get(leaf).is_some_and(|(stat, generation)| {
            self.matches_observation(policy, entry, false, stat, *generation)
        })
    }

    fn matches_observation(
        &self,
        policy: &super::StatPolicy,
        entry: &EntryRef<'_>,
        monitor_clean: bool,
        stat: &FileStat,
        generation: Option<NonZeroU32>,
    ) -> bool {
        if generation.is_none() || !self.permit_apfs_stat || !self.stat_eligible(entry) {
            return false;
        }
        monitor_clean
            || policy.unchanged_fields(
                entry,
                Kind::File {
                    executable: stat.executable,
                },
                stat.size,
                crate::fsx::FileId {
                    volume: stat.dev as u64,
                    index: stat.ino.into(),
                },
                stat.mtime,
                stat.ctime,
            )
    }

    fn observed(&mut self, path: &[u8]) -> Option<(FileStat, Option<NonZeroU32>)> {
        let (parent, leaf) = parent_leaf(path);
        let entries = if let Some(entries) = self.batches.get(parent) {
            entries
        } else {
            // A separate metadata pass may hold a renamed directory. Recheck
            // cached edges here, including when staging uses this guard.
            let directory = if parent.is_empty() {
                Some(self.root.clone())
            } else {
                self.dirs.get(parent).ok()
            };
            let entries = directory.and_then(|dir| batch(&dir, &mut self.remaining));
            self.batches.entry(parent.to_vec()).or_insert(entries)
        };
        entries.as_ref()?.get(leaf).copied()
    }

    fn stat_eligible(&self, entry: &EntryRef<'_>) -> bool {
        entry.stage == 0
            && !entry.intent_to_add
            && !self.has_baseline(entry.path)
            && validate_path(entry.path).is_ok()
    }

    /// Guard stat and monitor matches, including a
    /// fresh C Git index with no generation baseline.
    pub(crate) fn permits_stat_match(&mut self, entry: EntryRef<'_>) -> bool {
        if !self.stat_eligible(&entry) {
            return false;
        }
        let permit = self.permit_apfs_stat;
        if let Some((_, generation)) = self.observed(entry.path) {
            return permit && generation.is_some();
        }
        match self.root.lstat(entry.path) {
            Ok(Some(meta)) if meta.kind == Kind::Symlink => true,
            Ok(Some(meta)) if matches!(meta.kind, Kind::File { .. }) => {
                self.root.open_read(entry.path).is_ok_and(|(file, opened)| {
                    opened == meta
                        && match rgit_fs_macos::is_apfs(file.as_fd()) {
                            Ok(false) => true,
                            Ok(true) => {
                                permit
                                    && rgit_fs_macos::write_generation(file.as_fd())
                                        .is_ok_and(|generation| generation.is_some())
                            }
                            Err(_) => false,
                        }
                })
            }
            _ => false,
        }
    }

    pub(crate) fn record(
        &mut self,
        entry: EntryRef<'_>,
        mode: u32,
        id: ObjectId,
        len: usize,
        file: &File,
        before: BeforeRead,
    ) {
        if entry.mode != mode
            || entry.id != id
            || before.stat.size != len as u64
            || before.stat.mtime.0 >= self.index_seconds
            || rgit_fs_macos::write_generation(file.as_fd()).ok().flatten()
                != Some(before.generation)
            || FileStat::from_file(file) != Some(before.stat)
        {
            return;
        }
        if let Some(cache) = &mut self.cache
            && (cache.len < MAX_ENTRIES || cache.get(entry.path).is_some())
        {
            let row = Baseline {
                stat: before.stat,
                generation: before.generation,
                id,
                mode,
            };
            let previous = cache.get(entry.path);
            if previous != Some(&row) {
                cache.len += usize::from(previous.is_none());
                cache.updates.insert(entry.path.to_vec(), row);
            }
        }
    }

    pub(crate) fn finish(&mut self) {
        if let Some(cache) = self.cache.take()
            && crate::environment::var_os("GIT_OPTIONAL_LOCKS").as_deref()
                != Some(std::ffi::OsStr::new("0"))
        {
            // Optional state. A held lock, concurrent publication, or an
            // unwritable Git directory cannot invalidate inspection output.
            let _ = cache.publish();
        }
    }
}

fn parent_leaf(path: &[u8]) -> (&[u8], &[u8]) {
    path.iter()
        .rposition(|&byte| byte == b'/')
        .map_or((&[], path), |end| (&path[..end], &path[end + 1..]))
}

fn batch(dir: &Anchor, remaining: &mut usize) -> Option<Entries> {
    if *remaining == 0 {
        return None;
    }
    let entries = dir.apfs_entries(*remaining).ok()??;
    *remaining -= entries.len();
    observations(dir, entries)
}

pub(crate) struct WalkBatch {
    count: usize,
    entries: Entries,
}

/// Only a complete enumeration can replace read_dir_types. Darwin vnode
/// types other than regular files, directories and links are uncommon and
/// use the ordinary listing, as do unavailable or ambiguous observations.
pub(crate) fn listing(dir: &Anchor) -> Option<(super::Listing, WalkBatch)> {
    let entries = dir.apfs_fresh_entries(8192)?;
    listed(dir, entries)
}

/// A directory held by a reusable cache may have a shared offset. Enumerate
/// through an independent open description relative to the held anchor.
pub(crate) fn cached_listing(dir: &Anchor) -> Option<(super::Listing, WalkBatch)> {
    listed(dir, dir.apfs_entries(8192).ok()??)
}

fn listed(
    dir: &Anchor,
    entries: Vec<rgit_fs_macos::DirectoryEntry>,
) -> Option<(super::Listing, WalkBatch)> {
    let count = entries.len();
    let mut listing = Vec::with_capacity(count);
    for entry in &entries {
        let kind = match entry.object_type {
            1 => Kind::File { executable: false },
            2 => Kind::Dir,
            5 => Kind::Symlink,
            _ => return None,
        };
        listing.push((entry.name.clone(), kind));
    }
    Some((
        listing,
        WalkBatch {
            count,
            entries: observations(dir, entries)?,
        },
    ))
}

fn observations(dir: &Anchor, entries: Vec<rgit_fs_macos::DirectoryEntry>) -> Option<Entries> {
    let dev = dir.meta().ok()?.id.volume as i32;
    let mut out = Entries::with_capacity(entries.len());
    for entry in entries {
        if !entry.is_regular() || entry.device != dev {
            continue;
        }
        let Some(size) = entry.size else {
            continue;
        };
        let stat = FileStat {
            dev: entry.device,
            ino: entry.file_id,
            size,
            executable: entry.mode & 0o111 != 0,
            mtime: entry.mtime,
            ctime: entry.ctime,
        };
        if out.insert(entry.name, (stat, entry.generation)).is_some() {
            return None;
        }
    }
    Some(out)
}

// The canonical image is sorted by native path. Borrow paths from
// the CAS image instead of allocating a map key per clean index row.
type Rows = Vec<(std::ops::Range<usize>, Baseline)>;

struct Cache {
    git: Anchor,
    hash: HashKind,
    original: Option<Vec<u8>>,
    rows: Rows,
    updates: BTreeMap<Vec<u8>, Baseline>,
    len: usize,
    valid: bool,
}

impl Cache {
    fn load(git: &Anchor, hash: HashKind) -> Result<Self, Error> {
        let original = if git.lstat(LOCK)?.is_none() && !Advisory::busy(git, NAME)? {
            read_image(git)?
        } else {
            return Err(Error::UnsupportedCapability("APFS generation cache locked"));
        };
        if git.lstat(LOCK)?.is_some() || Advisory::busy(git, NAME)? {
            return Err(Error::UnsupportedCapability("APFS generation cache locked"));
        }
        let rows = original
            .as_deref()
            .map_or_else(|| Some(Vec::new()), |bytes| decode(hash, bytes));
        let valid = rows.is_some();
        Ok(Self {
            git: git.clone(),
            hash,
            original,
            len: rows.as_ref().map_or(0, Vec::len),
            rows: rows.unwrap_or_default(),
            updates: BTreeMap::new(),
            valid,
        })
    }

    fn get(&self, path: &[u8]) -> Option<&Baseline> {
        self.updates.get(path).or_else(|| {
            let image = self.original.as_deref()?;
            let pos = self
                .rows
                .binary_search_by(|(range, _)| image[range.clone()].cmp(path))
                .ok()?;
            Some(&self.rows[pos].1)
        })
    }

    fn publish(self) -> Result<(), Error> {
        if self.updates.is_empty() {
            return Ok(());
        }
        let image = self.original.as_deref().unwrap_or_default();
        let mut rows: BTreeMap<_, _> = self
            .rows
            .iter()
            .map(|(range, row)| (&image[range.clone()], row))
            .collect();
        rows.extend(
            self.updates
                .iter()
                .map(|(path, row)| (path.as_slice(), row)),
        );
        let Some(bytes) = encode(self.hash, rows) else {
            return Ok(());
        };
        failpoint("apfs-gen-cache.before-lock")?;
        let mut lock = LockFile::private(&self.git, NAME, crate::fsx::FsyncComponent::Index)?;
        failpoint("apfs-gen-cache.locked")?;
        if read_image(&self.git)? != self.original {
            return Ok(());
        }
        lock.write_all(&bytes)?;
        failpoint("apfs-gen-cache.written")?;
        lock.sync_content()?;
        failpoint("apfs-gen-cache.before-rename")?;
        lock.publish_synced()?;
        failpoint("apfs-gen-cache.after-rename")
    }
}

fn read_image(git: &Anchor) -> Result<Option<Vec<u8>>, Error> {
    let Some(meta) = git.lstat(NAME)? else {
        return Ok(None);
    };
    let invalid = || Error::UnsupportedCapability("invalid APFS generation cache file");
    if !matches!(meta.kind, Kind::File { .. }) || meta.len > MAX_BYTES as u64 {
        return Err(invalid());
    }
    let (file, opened) = git.open_read(NAME)?;
    let mut bytes = Vec::new();
    file.take(MAX_BYTES as u64 + 1).read_to_end(&mut bytes)?;
    if opened != meta || bytes.len() as u64 != meta.len {
        return Err(invalid());
    }
    Ok(Some(bytes))
}

fn encode(hash: HashKind, rows: BTreeMap<&[u8], &Baseline>) -> Option<Vec<u8>> {
    let mut out = MAGIC.to_vec();
    out.push(hash.byte_len() as u8);
    for (path, row) in rows {
        out.extend_from_slice(&u32::try_from(path.len()).ok()?.to_be_bytes());
        out.extend_from_slice(path);
        out.extend_from_slice(row.id.as_bytes());
        out.extend_from_slice(&row.mode.to_be_bytes());
        out.extend_from_slice(&row.generation.get().to_be_bytes());
        out.extend_from_slice(&row.stat.dev.to_be_bytes());
        out.extend_from_slice(&row.stat.ino.to_be_bytes());
        out.extend_from_slice(&row.stat.size.to_be_bytes());
        out.push(u8::from(row.stat.executable));
        for (seconds, nanos) in [row.stat.mtime, row.stat.ctime] {
            out.extend_from_slice(&seconds.to_be_bytes());
            out.extend_from_slice(&nanos.to_be_bytes());
        }
        if out.len() > MAX_BYTES - 32 {
            return None;
        }
    }
    let checksum = hash_object(HashKind::Sha256, ObjectKind::Blob, &out).ok()?;
    out.extend_from_slice(checksum.as_bytes());
    Some(out)
}

fn decode(hash: HashKind, data: &[u8]) -> Option<Rows> {
    let (payload, checksum) = data.split_at_checked(data.len().checked_sub(32)?)?;
    let width = hash.byte_len();
    let mut fields = payload.strip_prefix(MAGIC)?.strip_prefix(&[width as u8])?;
    if hash_object(HashKind::Sha256, ObjectKind::Blob, payload)
        .ok()?
        .as_bytes()
        != checksum
    {
        return None;
    }
    let mut rows = Rows::new();
    while !fields.is_empty() {
        if rows.len() >= MAX_ENTRIES {
            return None;
        }
        let len = u32::from_be_bytes(take(&mut fields)?) as usize;
        let start = payload.len() - fields.len();
        let (path, rest) = fields.split_at_checked(len)?;
        validate_path(path).ok()?;
        let (id, rest) = rest.split_at_checked(width)?;
        let id = rgit_kernel::oid::Oid::from_bytes(hash, id).ok()?.into();
        fields = rest;
        let mode = u32::from_be_bytes(take(&mut fields)?);
        if !matches!(mode, 0o100644 | 0o100755) {
            return None;
        }
        let generation = NonZeroU32::new(u32::from_be_bytes(take(&mut fields)?))?;
        let stat = FileStat {
            dev: i32::from_be_bytes(take(&mut fields)?),
            ino: u64::from_be_bytes(take(&mut fields)?),
            size: u64::from_be_bytes(take(&mut fields)?),
            executable: match take(&mut fields)? {
                [0] => false,
                [1] => true,
                _ => return None,
            },
            mtime: time(&mut fields)?,
            ctime: time(&mut fields)?,
        };
        if rows
            .last()
            .is_some_and(|(range, _)| &payload[range.clone()] >= path)
        {
            return None;
        }
        rows.push((
            start..start + len,
            Baseline {
                stat,
                generation,
                id,
                mode,
            },
        ));
    }
    Some(rows)
}

fn take<const N: usize>(fields: &mut &[u8]) -> Option<[u8; N]> {
    let (field, rest) = fields.split_first_chunk()?;
    *fields = rest;
    Some(*field)
}

fn time(fields: &mut &[u8]) -> Option<(i64, u32)> {
    let seconds = i64::from_be_bytes(take(fields)?);
    let nanos = u32::from_be_bytes(take(fields)?);
    (nanos < 1_000_000_000).then_some((seconds, nanos))
}
