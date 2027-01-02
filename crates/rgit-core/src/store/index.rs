//! Slab-backed, zero-copy reader for the Git index (versions 2, 3 and 4).
//!
//! The owned reader in `inspection` copies every row into a `StoredEntry`
//! with its own heap path, and read-only callers then clone each row again
//! into an `IndexEntry`. On an index with 800,000 rows that is 1.6 million
//! small allocations and several hundred MiB that inspection never needs.
//!
//! [`IndexView`] keeps the file bytes it was given as one contiguous buffer
//! and records, per row, only where that row starts and where its path lies
//! (a 12-byte [`Copy`] record). Fixed fields are decoded on access. Version 4
//! prefix-compresses paths, so its paths are expanded once into a second
//! contiguous slab. Optional extensions (`TREE`, `UNTR`, `FSMN`, `REUC`, …)
//! stay as borrowed slices of the same buffer.
//!
//! Decoding accepts exactly the indexes `inspection::decode_index` accepts:
//! the same framing, flag, order, path and file/directory rules and the same
//! resolve-undo validation. Sparse indexes (`sdir` with tree rows) are
//! reported as [`Decoded::Sparse`] so the caller expands them with the owned
//! reader. Every bound is checked; nothing here panics on malformed input.

pub(crate) mod cache_tree;

use std::fs::File;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, OnceLock};
use std::thread::JoinHandle;
use std::time::SystemTime;

use rgit_kernel::KernelError;
use rgit_kernel::oid::HashKind;
use rgit_kernel::resolve_undo;

use crate::inspection::{IndexEntry, Stat, StoredEntry, Time, native_component_ok, store_corrupt};
use crate::store::loose::Checksum;
use crate::store::pack::file_read_exact_at;
use crate::{Error, ObjectId, fsx::Anchor};

const HEADER: usize = 12;
const STAT_LEN: usize = 40;
const NAME_LEN: u16 = 0x0fff;
const EXTENDED: u16 = 0x4000;
const ASSUME_VALID: u16 = 0x8000;
const SKIP_WORKTREE: u16 = 0x4000;
const INTENT_TO_ADD: u16 = 0x2000;
const SPARSE_DIRECTORY: u32 = 0o040000;
/// Bytes hashed on a helper thread only above this size; smaller indexes
/// finish faster inline than a thread can start.
const PARALLEL_CHECKSUM: usize = 1024 * 1024;
/// Threads that check the paths of a large index.
const PATH_WORKERS: usize = 3;

/// Where one row lies. `record` is the offset of the row's fixed fields in
/// the file bytes; `path` indexes the file bytes (v2/v3) or the expanded
/// path slab (v4).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Row {
    record: u32,
    path: u32,
    path_len: u32,
}

/// One decoded row, borrowing its path from the view.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct EntryRef<'a> {
    pub(crate) path: &'a [u8],
    pub(crate) mode: u32,
    pub(crate) id: ObjectId,
    pub(crate) stage: u8,
    pub(crate) assume_valid: bool,
    pub(crate) skip_worktree: bool,
    pub(crate) intent_to_add: bool,
    pub(crate) stat: Stat,
}

impl EntryRef<'_> {
    /// The public owned row, for the few rows a caller reports or reads.
    pub(crate) fn to_index_entry(self) -> IndexEntry {
        IndexEntry {
            path: self.path.to_vec(),
            mode: self.mode,
            id: self.id,
            stage: self.stage.into(),
            assume_unchanged: self.assume_valid,
            skip_worktree: self.skip_worktree,
            intent_to_add: self.intent_to_add,
        }
    }

    pub(crate) fn to_stored(self) -> StoredEntry {
        StoredEntry {
            path: self.path.to_vec(),
            id: self.id,
            mode: self.mode,
            stage: self.stage,
            assume_valid: self.assume_valid,
            skip_worktree: self.skip_worktree,
            intent_to_add: self.intent_to_add,
            stat: self.stat,
        }
    }
}

impl<'a> From<&'a IndexEntry> for EntryRef<'a> {
    fn from(entry: &'a IndexEntry) -> Self {
        Self {
            path: &entry.path,
            mode: entry.mode,
            id: entry.id,
            stage: entry.stage as u8,
            assume_valid: entry.assume_unchanged,
            skip_worktree: entry.skip_worktree,
            intent_to_add: entry.intent_to_add,
            stat: Stat::default(),
        }
    }
}

/// The result of decoding file bytes.
pub(crate) enum Decoded<T = IndexView> {
    View(T),
    /// An index the owned reader must finish, returned with its bytes: a
    /// sparse index whose tree rows must be expanded, or a split index whose
    /// `link` must be combined with its verified shared base.
    Sparse(Vec<u8>),
}

/// A read-only index over one contiguous byte slab.
pub(crate) struct IndexView {
    hash: HashKind,
    /// The layout of `data`: version 4 rows keep their paths in `v4_paths`.
    version: u8,
    modified: SystemTime,
    /// The index file, including its trailing checksum. A thread that still
    /// verifies the checksum shares it.
    data: Arc<Vec<u8>>,
    prefixes: Vec<Checksum>,
    /// Expanded version 4 paths; empty otherwise.
    v4_paths: Vec<u8>,
    rows: Vec<Row>,
    fully_staged: bool,
    has_skip_worktree: bool,
    /// Range of `data` holding the framed optional extensions.
    extensions: (usize, usize),
    fsmonitor: Option<crate::fsmonitor::Token>,
}

fn word(data: &[u8], at: usize) -> u32 {
    data.get(at..at.saturating_add(4))
        .and_then(|bytes| bytes.try_into().ok())
        .map_or(0, u32::from_be_bytes)
}

fn halfword(data: &[u8], at: usize) -> u16 {
    data.get(at..at.saturating_add(2))
        .and_then(|bytes| bytes.try_into().ok())
        .map_or(0, u16::from_be_bytes)
}

fn object_id(hash: HashKind, bytes: &[u8]) -> ObjectId {
    match hash {
        HashKind::Sha1 => ObjectId::Sha1(bytes.try_into().unwrap_or([0; 20])),
        HashKind::Sha256 => ObjectId::Sha256(bytes.try_into().unwrap_or([0; 32])),
    }
}

fn read_varint(data: &[u8], cursor: &mut usize) -> Result<usize, KernelError> {
    let mut next = || -> Result<u8, KernelError> {
        let byte = *data.get(*cursor).ok_or(KernelError::Truncated)?;
        *cursor += 1;
        Ok(byte)
    };
    let mut byte = next()?;
    let mut value = usize::from(byte & 127);
    while byte & 128 != 0 {
        byte = next()?;
        value = value
            .checked_add(1)
            .and_then(|v| v.checked_mul(128))
            .and_then(|v| v.checked_add(usize::from(byte & 127)))
            .ok_or(KernelError::Overflow)?;
    }
    Ok(value)
}

fn offset(value: usize) -> Result<u32, Error> {
    u32::try_from(value).map_err(|_| crate::store::Error::Limit("index larger than 4 GiB").into())
}

/// The result of `IndexView::read_with`: a view published to the slot
/// with its analysis, or a sparse index for the owned reader to expand,
/// returned with the analysis still to run.
pub(crate) enum Loaded<A, F> {
    View(A),
    Sparse(Vec<u8>, F),
}

/// Store `view` in `slot`, which must be empty, and borrow it from there.
pub(crate) fn publish(slot: &OnceLock<IndexView>, view: IndexView) -> Result<&IndexView, Error> {
    slot.set(view)
        .map_err(|_| store_corrupt("index view published twice"))?;
    slot.get()
        .ok_or_else(|| store_corrupt("index view was not published"))
}

/// Verify the trailing checksum unless it is the all-zero omission marker,
/// exactly as `inspection::decode_index` does.
pub(crate) fn verify_checksum(data: &[u8], hash: HashKind) -> Result<(), Error> {
    let (body, stored) = rgit_kernel::index::split_checksum(data, hash)?;
    if stored.as_bytes().iter().any(|&byte| byte != 0) {
        rgit_kernel::index::verify_checksum(
            stored,
            crate::inspection::hash_bytes(hash, body)?.oid(),
        )?;
    }
    Ok(())
}

fn checkpoint_step(len: usize) -> usize {
    // At most 64 states, even for multi-gigabyte images.
    len.div_ceil(64).max(128 * 1024)
}

fn fork_checksum(state: &Checksum) -> Checksum {
    match state {
        Checksum::Sha1(h) => Checksum::Sha1(h.clone()),
        Checksum::Sha256(h) => Checksum::Sha256(h.clone()),
    }
}

fn verified_prefixes(data: &[u8], hash: HashKind) -> Result<Vec<Checksum>, Error> {
    const CHECKPOINT_MIN: usize = 128 * 1024;
    if data.len() < CHECKPOINT_MIN {
        verify_checksum(data, hash)?;
        return Ok(Vec::new());
    }
    let (body, stored) = rgit_kernel::index::split_checksum(data, hash)?;
    let mut prefixes = Vec::new();
    if stored.as_bytes().iter().any(|&byte| byte != 0) {
        let mut state = Checksum::new(hash);
        let mut chunks = body.chunks_exact(checkpoint_step(data.len()));
        for chunk in &mut chunks {
            state.update(chunk);
            prefixes.push(fork_checksum(&state));
        }
        state.update(chunks.remainder());
        rgit_kernel::index::verify_checksum(stored, state.finish()?)?;
    }
    Ok(prefixes)
}

/// The checksum of an index that is already in use. Nothing derived from the
/// index may leave the operation before `finish` succeeds.
#[derive(Default)]
pub(crate) struct PendingChecksum(Option<JoinHandle<Result<(), Error>>>);

impl PendingChecksum {
    /// Wait for the verification. Later calls succeed at once.
    pub(crate) fn finish(&mut self) -> Result<(), Error> {
        self.0.take().map_or(Ok(()), |handle| {
            handle
                .join()
                .unwrap_or_else(|_| Err(store_corrupt("index checksum thread failed")))
        })
    }

    /// Hash the rest of `data`, whose first `done` bytes `hasher` has seen.
    fn start(
        data: &Arc<Vec<u8>>,
        hash: HashKind,
        mut hasher: Checksum,
        done: usize,
    ) -> Result<Self, Error> {
        let shared = Arc::clone(data);
        let verify = move || -> Result<(), Error> {
            let (body, stored) = rgit_kernel::index::split_checksum(&shared, hash)?;
            if stored.as_bytes().iter().any(|&byte| byte != 0) {
                hasher.update(&body[done..]);
                rgit_kernel::index::verify_checksum(stored, hasher.finish()?)?;
            }
            Ok(())
        };
        let thread = std::thread::Builder::new().name("rgit-index-checksum".into());
        match thread.spawn(verify) {
            Ok(handle) => Ok(Self(Some(handle))),
            // Without a thread, verify before the index is used.
            Err(_) => verify_checksum(data, hash).map(|()| Self(None)),
        }
    }
}

/// Fill `data` from the start of `file`, hashing what has arrived on another
/// thread. Returns the hasher and how many bytes it has seen: hashing is
/// slower than reading, so the caller hashes the rest beside its own work.
fn read_and_hash(
    file: &mut File,
    data: &mut [u8],
    hash: HashKind,
) -> std::io::Result<(Checksum, usize)> {
    const CHUNK: usize = 256 * 1024;
    let body = data.len() - hash.byte_len();
    let half = data.len().div_ceil(2 * CHUNK) * CHUNK;
    let mut second = file.try_clone()?;
    let (head, tail) = data.split_at_mut(half.min(data.len()));
    let read = move |file: &mut File, bytes: &mut [u8], start: usize| {
        file_read_exact_at(file, bytes, start as u64)
    };
    let arrived = AtomicBool::new(false);
    std::thread::scope(|scope| {
        let (sender, receiver) = std::sync::mpsc::channel::<&[u8]>();
        let arrived = &arrived;
        let hashing = std::thread::Builder::new()
            .name("rgit-index-checksum".into())
            .spawn_scoped(scope, move || {
                let mut hasher = Checksum::new(hash);
                let mut done = 0;
                for chunk in receiver {
                    let chunk = &chunk[..chunk.len().min(body - done)];
                    hasher.update(chunk);
                    done += chunk.len();
                    if arrived.load(Ordering::Relaxed) {
                        break;
                    }
                }
                (hasher, done)
            });
        // Filling fresh memory costs more than the copy, and it scales.
        let reading =
            std::thread::Builder::new().spawn_scoped(scope, move || read(&mut second, tail, half));
        let mut result = Ok(());
        for (n, chunk) in head.chunks_mut(CHUNK).enumerate() {
            result = read(file, chunk, n * CHUNK);
            if result.is_err() {
                break;
            }
            // The hasher may be gone when its thread failed.
            let _ = sender.send(chunk);
        }
        let rest = reading.and_then(|handle| {
            handle
                .join()
                .unwrap_or_else(|_| Err(std::io::ErrorKind::Other.into()))
        });
        arrived.store(true, Ordering::Relaxed);
        drop(sender);
        let hashed = hashing.ok().and_then(|handle| handle.join().ok());
        result.and(rest)?;
        Ok(hashed.unwrap_or_else(|| (Checksum::new(hash), 0)))
    })
}

impl crate::Repository {
    /// `read_index_view_with`, except that a large index is returned while
    /// its checksum is still being verified. The caller must finish
    /// `pending` before it returns anything derived from the view, and an
    /// invalid checksum outranks every error the view led to.
    pub(crate) fn read_index_view_deferred<R>(
        &self,
        git: &Anchor,
        pending: &mut PendingChecksum,
        overlap: impl FnOnce() -> R,
    ) -> Result<(IndexView, R), Error> {
        let hash = self.object_hash();
        let Some((data, modified, hasher, done)) = read_large(git, hash) else {
            return self.read_index_view_with(git, overlap);
        };
        crate::write::failpoint("inspect.before-index-read")?;
        let data = Arc::new(data);
        *pending = PendingChecksum::start(&data, hash, hasher, done)?;
        let decode = || IndexView::decode_parts(&data, hash, usize::MAX);
        let (parts, overlapped) = std::thread::scope(|scope| {
            let helper = std::thread::Builder::new()
                .name("rgit-index-decode".into())
                .spawn_scoped(scope, decode);
            let overlapped = overlap();
            let parts = match helper {
                Ok(handle) => handle
                    .join()
                    .unwrap_or_else(|_| Err(store_corrupt("index reader thread failed"))),
                Err(_) => decode(),
            };
            (parts, overlapped)
        });
        let view = match parts?.finish(data, hash, modified) {
            Decoded::View(view) => view,
            Decoded::Sparse(bytes) => IndexView::from_state(self.decode_index(&bytes, modified)?)?,
        };
        Ok((view, overlapped))
    }
}

/// An index worth verifying beside other work, with the hash of its start.
/// Anything unusual is left to the ordinary reader.
fn read_large(git: &Anchor, hash: HashKind) -> Option<(Vec<u8>, SystemTime, Checksum, usize)> {
    let Ok(crate::fsx::OpenRegular::File(mut file, meta)) = git.open_regular(b"index") else {
        return None;
    };
    let len = usize::try_from(meta.len).ok()?;
    if !(PARALLEL_CHECKSUM..=u32::MAX as usize).contains(&len) {
        return None;
    }
    let since_epoch = std::time::Duration::new(u64::try_from(meta.mtime.0).ok()?, meta.mtime.1);
    let mut data = vec![0; len];
    let (hasher, done) = read_and_hash(&mut file, &mut data, hash).ok()?;
    Some((data, SystemTime::UNIX_EPOCH + since_epoch, hasher, done))
}

impl IndexView {
    /// A view of the absent index.
    pub(crate) fn empty(hash: HashKind) -> Self {
        Self {
            hash,
            version: 2,
            modified: SystemTime::UNIX_EPOCH,
            data: Arc::default(),
            prefixes: Vec::new(),
            v4_paths: Vec::new(),
            rows: Vec::new(),
            fully_staged: true,
            has_skip_worktree: false,
            extensions: (0, 0),
            fsmonitor: None,
        }
    }

    /// Verify the checksum and decode while `overlap` runs on this thread.
    /// `overlap` must not depend on the index; its result is returned even
    /// when the index is invalid. A decoded view is published to `slot`
    /// and passed to `analyze`, which for a large index runs on the helper
    /// thread after decoding and checksum verification have both succeeded.
    pub(crate) fn read_with<'v, R, A: Send, F: FnOnce(&'v IndexView) -> A + Send>(
        slot: &'v OnceLock<IndexView>,
        data: Vec<u8>,
        hash: HashKind,
        modified: SystemTime,
        overlap: impl FnOnce() -> R,
        analyze: F,
    ) -> (Result<Loaded<A, F>, Error>, R) {
        if data.len() < PARALLEL_CHECKSUM {
            let loaded = Self::load(slot, data, hash, modified, false, analyze);
            return (loaded, overlap());
        }
        let mut input = Some((data, analyze));
        let (spawned, overlapped) = std::thread::scope(|scope| {
            let input = &mut input;
            let decode = std::thread::Builder::new()
                .name("rgit-index-decode".into())
                .spawn_scoped(scope, move || {
                    let (data, analyze) = input.take()?;
                    Some(Self::load(slot, data, hash, modified, true, analyze))
                });
            let overlapped = overlap();
            let loaded = decode.ok().map(|handle| {
                handle
                    .join()
                    .unwrap_or_else(|_| Some(Err(store_corrupt("index reader thread failed"))))
            });
            (loaded.flatten(), overlapped)
        });
        // Without a helper thread the input is still here: decode inline.
        let loaded = match (spawned, input) {
            (Some(loaded), _) => loaded,
            (None, Some((data, analyze))) => Self::load(slot, data, hash, modified, false, analyze),
            (None, None) => Err(store_corrupt("index reader thread failed")),
        };
        (loaded, overlapped)
    }

    /// Start hashing before decoding the first row. The helper borrows the
    /// same immutable slab. Join it before moving the bytes into the view,
    /// preserving checksum error precedence even on malformed indexes.
    fn load<'v, A, F: FnOnce(&'v IndexView) -> A>(
        slot: &'v OnceLock<IndexView>,
        data: Vec<u8>,
        hash: HashKind,
        modified: SystemTime,
        parallel: bool,
        analyze: F,
    ) -> Result<Loaded<A, F>, Error> {
        let parts = std::thread::scope(|scope| {
            let checksum = if parallel {
                std::thread::Builder::new()
                    .name("rgit-index-checksum".into())
                    .spawn_scoped(scope, || verify_checksum(&data, hash))
                    .ok()
            } else {
                None
            };
            let parts = Self::decode_parts(&data, hash, usize::MAX);
            match checksum {
                Some(handle) => handle
                    .join()
                    .unwrap_or_else(|_| Err(store_corrupt("index checksum thread failed")))?,
                None => verify_checksum(&data, hash)?,
            }
            parts
        })?;
        match parts.finish(Arc::new(data), hash, modified) {
            Decoded::View(view) => Ok(Loaded::View(analyze(publish(slot, view)?))),
            Decoded::Sparse(bytes) => Ok(Loaded::Sparse(bytes, analyze)),
        }
    }

    /// Writers keep a bounded number of hash states from verification so a
    /// subsequent edit need only hash from the first changed chunk onward.
    pub(crate) fn read(
        data: Vec<u8>,
        hash: HashKind,
        modified: SystemTime,
    ) -> Result<Decoded, Error> {
        Ok(match Self::read_for_update(data, hash, modified, |_| ())? {
            Decoded::View((view, ())) => Decoded::View(view),
            Decoded::Sparse(bytes) => Decoded::Sparse(bytes),
        })
    }

    /// Overlap pure row analysis with the checksum. No derived data or
    /// structural errors escape until the entire original image is verified.
    pub(crate) fn read_for_update<A>(
        data: Vec<u8>,
        hash: HashKind,
        modified: SystemTime,
        analyze: impl FnOnce(&IndexView) -> A,
    ) -> Result<Decoded<(IndexView, A)>, Error> {
        crate::store::count_work(|work| work.checked_index_decodes += 1);
        let data = Arc::new(data);
        let analyzed = std::thread::scope(|scope| -> Result<_, Error> {
            let verify = || verified_prefixes(&data, hash);
            let worker = if data.len() >= PARALLEL_CHECKSUM {
                std::thread::Builder::new()
                    .name("rgit-index-checksum".into())
                    .spawn_scoped(scope, verify)
                    .ok()
            } else {
                None
            };
            let result = Self::decode_parts(&data, hash, usize::MAX).map(|parts| {
                if parts.sparse {
                    return None;
                }
                let view = parts.into_view(Arc::clone(&data), hash, modified);
                let analysis = analyze(&view);
                Some((view, analysis))
            });
            let prefixes = match worker {
                Some(handle) => handle
                    .join()
                    .map_err(|_| store_corrupt("index checksum thread failed"))??,
                None => verify()?,
            };
            Ok(result?.map(|(mut view, analysis)| {
                view.prefixes = prefixes;
                (view, analysis)
            }))
        })?;
        Ok(match analyzed {
            Some(result) => Decoded::View(result),
            None => Decoded::Sparse(Arc::unwrap_or_clone(data)),
        })
    }

    /// Compare actual bytes, including stat smudges, before continuing a
    /// collision-detecting checksum. A stored trailer alone cannot seed one.
    pub(crate) fn updated_checksum_from(
        &self,
        body: &[u8],
        first_dirty: usize,
    ) -> Result<ObjectId, Error> {
        if self.prefixes.is_empty() {
            return crate::inspection::hash_bytes(self.hash, body);
        }
        let step = checkpoint_step(self.data.len());
        let limit = first_dirty.min(self.data.len()).min(body.len());
        let common = (limit / step).min(self.prefixes.len());
        let mut state = match common {
            0 => Checksum::new(self.hash),
            n => fork_checksum(&self.prefixes[n - 1]),
        };
        state.update(&body[common * step..]);
        Ok(state.finish()?.into())
    }

    /// Decode without checking the trailing checksum.
    pub(crate) fn decode_unchecked(
        data: Vec<u8>,
        hash: HashKind,
        modified: SystemTime,
    ) -> Result<Decoded, Error> {
        let parts = Self::decode_parts(&data, hash, usize::MAX)?;
        Ok(parts.finish(Arc::new(data), hash, modified))
    }

    /// Donor lookups need only plain rows. Bound the allocations before
    /// decoding and avoid copying monitor state or expanding split indexes.
    pub(crate) fn donor(
        data: Vec<u8>,
        hash: HashKind,
        budget: usize,
    ) -> Result<Option<Self>, Error> {
        verify_checksum(&data, hash)?;
        let remaining = budget
            .checked_sub(data.capacity())
            .ok_or_else(|| store_corrupt("donor index budget"))?;
        let parts = Self::decode_parts(&data, hash, remaining)?;
        if parts.sparse {
            return Ok(None);
        }
        Ok(Some(parts.view(
            Arc::new(data),
            hash,
            SystemTime::UNIX_EPOCH,
            None,
        )))
    }

    /// Open `.git/index` through `git` and decode a sparse index directly into
    /// a visible-only [`IndexView`] when every `0o040000` sparse directory row
    /// is stage-0, skip-worktree, and absent on disk — avoiding the owned
    /// `StoredEntry` decode and v3 re-encode round-trip. Returns `Ok(None)` if
    /// missing, non-regular, not sparse, split, or if any sparse directory
    /// exists on disk.
    pub(crate) fn read_sparse_visible_at(
        git: &Anchor,
        hash: HashKind,
        wt: &Anchor,
    ) -> Result<Option<Self>, Error> {
        use std::io::Read;
        let crate::fsx::OpenRegular::File(mut file, meta) = git.open_regular(b"index")? else {
            return Ok(None);
        };
        let Ok(len) = usize::try_from(meta.len) else {
            return Ok(None);
        };
        if len > 512 * 1024 * 1024 {
            return Ok(None);
        }
        let modified = if meta.mtime.0 >= 0 {
            SystemTime::UNIX_EPOCH + std::time::Duration::new(meta.mtime.0 as u64, meta.mtime.1)
        } else {
            file.metadata()?.modified()?
        };
        let mut data = Vec::with_capacity(len);
        file.read_to_end(&mut data)?;
        Self::read_sparse_visible(data, hash, modified, wt)
    }

    pub(crate) fn read_sparse_visible(
        data: Vec<u8>,
        hash: HashKind,
        modified: SystemTime,
        wt: &Anchor,
    ) -> Result<Option<Self>, Error> {
        verify_checksum(&data, hash)?;
        let mut parts = Self::decode_parts_raw(&data, hash, usize::MAX)?;
        if !parts.sparse || parts.split {
            return Ok(None);
        }
        let width = hash.byte_len();
        let mut collapsed = false;
        let mut dirs = crate::status::DirCache::new(wt);
        for &row in &parts.rows {
            if word(&data, row.record as usize + 24) != SPARSE_DIRECTORY {
                continue;
            }
            let path = parts.path(&data, row);
            let Some(dir) = path.strip_suffix(b"/") else {
                return Ok(None);
            };
            let flags = halfword(&data, row.record as usize + STAT_LEN + width);
            let stage = (flags >> 12) & 0x3;
            let skip_worktree = flags & EXTENDED != 0
                && halfword(&data, row.record as usize + STAT_LEN + width + 2) & SKIP_WORKTREE != 0;
            if !skip_worktree || stage != 0 || !matches!(dirs.lstat(dir), Ok(None)) {
                return Ok(None);
            }
            collapsed = true;
        }
        if !collapsed {
            return Ok(None);
        }
        parts
            .rows
            .retain(|row| word(&data, row.record as usize + 24) != SPARSE_DIRECTORY);
        parts.validate(&data, hash)?;
        let mut view = parts.view(Arc::new(data), hash, modified, None);
        view.extensions = (0, 0);
        if let Some(token) = &mut view.fsmonitor {
            token.forget_entry_flags();
        }
        Ok(Some(view))
    }

    fn decode_parts(data: &[u8], hash: HashKind, budget: usize) -> Result<Parts, Error> {
        let parts = Self::decode_parts_raw(data, hash, budget)?;
        if !parts.split {
            parts.validate(data, hash)?;
        }
        Ok(parts)
    }

    fn decode_parts_raw(data: &[u8], hash: HashKind, budget: usize) -> Result<Parts, Error> {
        let width = hash.byte_len();
        let end = data
            .len()
            .checked_sub(width)
            .ok_or(KernelError::Truncated)?;
        offset(data.len())?;
        let body = &data[..end];
        if body.get(..4) != Some(b"DIRC".as_slice()) {
            return Err(KernelError::InvalidIndexHeader.into());
        }
        if body.len() < HEADER {
            return Err(KernelError::Truncated.into());
        }
        let version = match word(body, 4) {
            2 => 2u8,
            3 => 3,
            4 => 4,
            _ => return Err(KernelError::InvalidIndexHeader.into()),
        };
        let count = word(body, 8) as usize;
        if count > (body.len() - HEADER) / (STAT_LEN + width + 3) {
            return Err(KernelError::Truncated.into());
        }
        let paths_limit = budget
            .checked_sub(count.saturating_mul(size_of::<Row>()))
            .ok_or_else(|| store_corrupt("donor index row budget"))?;
        let mut rows = Vec::with_capacity(count);
        let mut v4_paths = Vec::new();
        let mut cursor = HEADER;
        let mut sparse_rows = false;
        let mut fully_staged = true;
        let mut has_skip_worktree = false;
        for _ in 0..count {
            let record = cursor;
            let fixed = record
                .checked_add(STAT_LEN + width + 2)
                .filter(|&fixed| fixed <= body.len())
                .ok_or(KernelError::Truncated)?;
            let flags = halfword(body, fixed - 2);
            fully_staged &= flags & 0x3000 == 0;
            cursor = fixed;
            if flags & EXTENDED != 0 {
                if body.len() < cursor + 2 {
                    return Err(KernelError::Truncated.into());
                }
                let extra = halfword(body, cursor);
                fully_staged &= extra & INTENT_TO_ADD == 0;
                has_skip_worktree |= extra & SKIP_WORKTREE != 0;
                cursor += 2;
                if version == 2 || extra & !(SKIP_WORKTREE | INTENT_TO_ADD) != 0 {
                    return Err(KernelError::InvalidIndexEntry.into());
                }
            }
            let keep = if version == 4 {
                let remove = read_varint(body, &mut cursor)?;
                let previous = rows.last().map_or(0, |row: &Row| row.path_len as usize);
                previous
                    .checked_sub(remove)
                    .ok_or(KernelError::InvalidIndexEntry)?
            } else {
                0
            };
            let short = flags & NAME_LEN;
            let rest = body.get(cursor..).ok_or(KernelError::Truncated)?;
            let suffix_len = if version != 4 && short != NAME_LEN {
                usize::from(short)
            } else {
                rest.iter()
                    .position(|&byte| byte == 0)
                    .ok_or(KernelError::Truncated)?
            };
            let suffix = rest.get(..suffix_len).ok_or(KernelError::Truncated)?;
            let path_len = keep + suffix_len;
            if usize::from(short) != path_len.min(usize::from(NAME_LEN)) {
                return Err(KernelError::InvalidIndexEntry.into());
            }
            let path = if version == 4 {
                let start = v4_paths.len();
                if budget != usize::MAX && start.saturating_add(path_len) > v4_paths.capacity() {
                    // Grow geometrically without letting Vec double past the cap.
                    let needed = start
                        .checked_add(path_len)
                        .filter(|&n| n <= paths_limit)
                        .ok_or_else(|| store_corrupt("donor index path budget"))?;
                    let capacity = needed
                        .max(v4_paths.capacity().saturating_mul(2))
                        .min(paths_limit);
                    v4_paths.reserve_exact(capacity - start);
                }
                if let Some(previous) = rows.last() {
                    let from = previous.path as usize;
                    v4_paths.extend_from_within(from..from + keep);
                }
                v4_paths.extend_from_slice(suffix);
                start
            } else {
                cursor
            };
            cursor += suffix_len;
            let padding = if version == 4 {
                1
            } else {
                8 - (cursor - record) % 8
            };
            let pad = body
                .get(cursor..cursor + padding)
                .ok_or(KernelError::Truncated)?;
            if pad.iter().any(|&byte| byte != 0) {
                return Err(KernelError::InvalidIndexEntry.into());
            }
            cursor += padding;
            sparse_rows |= word(body, record + 24) == SPARSE_DIRECTORY;
            rows.push(Row {
                record: offset(record)?,
                path: offset(path)?,
                path_len: offset(path_len)?,
            });
        }
        let extensions = (cursor, end);
        let mut rest = &body[cursor..];
        let mut sparse = false;
        let mut split = false;
        while !rest.is_empty() {
            let (head, tail) = rest.split_at_checked(8).ok_or(KernelError::Truncated)?;
            let size = word(head, 4) as usize;
            rest = tail.get(size..).ok_or(KernelError::Truncated)?;
            match &head[..4] {
                // Replacement rows carry empty names; the owned reader
                // resolves them against `sharedindex.<oid>`.
                b"link" if !split => split = true,
                b"link" => return Err(KernelError::InvalidIndexEntry.into()),
                b"sdir" if size == 0 && !sparse => sparse = true,
                b"sdir" => return Err(KernelError::InvalidIndexEntry.into()),
                signature if signature[0].is_ascii_uppercase() => {}
                _ => return Err(KernelError::UnsupportedIndexExtension.into()),
            }
        }
        if sparse_rows && !sparse {
            return Err(KernelError::InvalidIndexEntry.into());
        }
        let parts = Parts {
            version,
            fully_staged,
            has_skip_worktree,
            rows,
            v4_paths,
            extensions,
            sparse: sparse_rows || split,
            split,
        };
        Ok(parts)
    }

    /// Re-encode rows read by the owned reader (an expanded sparse index).
    /// Their extensions describe the stored rows, so none are kept, and the
    /// monitor token forgets its per-row flags.
    pub(crate) fn from_state(state: crate::inspection::IndexState) -> Result<Self, Error> {
        let kernel: Vec<_> = state
            .entries
            .iter()
            .map(StoredEntry::kernel_entry)
            .collect();
        let mut data = crate::inspection::encode_native_index(&kernel, 3, state.hash)?;
        data.resize(data.len() + state.hash.byte_len(), 0);
        let mut view = match Self::decode_unchecked(data, state.hash, state.modified)? {
            Decoded::View(view) => view,
            Decoded::Sparse(_) => return Err(KernelError::InvalidIndexEntry.into()),
        };
        view.extensions = (0, 0);
        view.fsmonitor = state.fsmonitor.map(|mut token| {
            token.forget_entry_flags();
            token
        });
        Ok(view)
    }

    pub(crate) fn can_refresh(&self) -> bool {
        self.extensions.0 >= HEADER && self.data[self.extensions.1..].iter().any(|&b| b != 0)
    }

    pub(crate) fn image(&self) -> &[u8] {
        &self.data
    }

    /// End of the last row doubles as the insertion point at EOF.
    pub(crate) fn record_offset(&self, position: usize) -> usize {
        self.rows
            .get(position)
            .map_or(self.extensions.0, |row| row.record as usize)
    }

    /// Return the original, checksummed image for byte-for-byte write CAS.
    pub(crate) fn into_image(self) -> Vec<u8> {
        Arc::unwrap_or_clone(self.data)
    }

    pub(crate) fn modified(&self) -> SystemTime {
        self.modified
    }

    pub(crate) fn fsmonitor(&self) -> Option<&crate::fsmonitor::Token> {
        self.fsmonitor.as_ref()
    }

    pub(crate) fn len(&self) -> usize {
        self.rows.len()
    }

    pub(crate) fn has_skip_worktree(&self) -> bool {
        self.has_skip_worktree
    }

    /// Decode and verify without spawning an idle overlap thread.
    pub(crate) fn read_inline(
        data: Vec<u8>,
        hash: HashKind,
        modified: SystemTime,
    ) -> Result<Decoded, Error> {
        let parallel = data.len() >= 2 * 1024 * 1024;
        let parts = std::thread::scope(|scope| {
            let checksum = if parallel {
                std::thread::Builder::new()
                    .name("rgit-index-checksum".into())
                    .spawn_scoped(scope, || verify_checksum(&data, hash))
                    .ok()
            } else {
                None
            };
            let parts = Self::decode_parts(&data, hash, usize::MAX);
            match checksum {
                Some(handle) => handle
                    .join()
                    .unwrap_or_else(|_| Err(store_corrupt("index checksum thread failed")))?,
                None => verify_checksum(&data, hash)?,
            }
            parts
        })?;
        Ok(parts.finish(Arc::new(data), hash, modified))
    }

    pub(crate) fn visit_rows(
        &self,
        mut visit: impl FnMut(&[u8], u32, ObjectId, u8, bool, bool) -> Result<(), Error>,
    ) -> Result<(), Error> {
        let width = self.hash.byte_len();
        for &row in &self.rows {
            let record = row.record as usize;
            let (flags, extra) = self.flags(row);
            let at = record + STAT_LEN;
            let id = object_id(self.hash, &self.data[at..at + width]);
            visit(
                self.path_of(row),
                word(&self.data, record + 24),
                id,
                ((flags >> 12) & 3) as u8,
                flags & ASSUME_VALID != 0,
                extra & SKIP_WORKTREE != 0,
            )?;
        }
        Ok(())
    }

    /// Heap bytes held by the view (file bytes, path slab and rows).
    pub(crate) fn heap_bytes(&self) -> usize {
        self.data.capacity()
            + self.v4_paths.capacity()
            + self.rows.capacity() * std::mem::size_of::<Row>()
    }

    fn path_of(&self, row: Row) -> &[u8] {
        let slab = if self.version == 4 {
            &self.v4_paths
        } else {
            &self.data
        };
        let start = row.path as usize;
        slab.get(start..start + row.path_len as usize)
            .unwrap_or_default()
    }

    /// The path of row `position` (empty when out of range).
    pub(crate) fn path(&self, position: usize) -> &[u8] {
        self.rows
            .get(position)
            .map_or(&[][..], |&row| self.path_of(row))
    }

    fn flags(&self, row: Row) -> (u16, u16) {
        let at = row.record as usize + STAT_LEN + self.hash.byte_len();
        let flags = halfword(&self.data, at);
        let extra = if flags & EXTENDED != 0 {
            halfword(&self.data, at + 2)
        } else {
            0
        };
        (flags, extra)
    }

    /// Every published view has already expanded sparse directories.
    /// The decoder checked stage and intent bits while reading the flags.
    pub(crate) fn fully_staged(&self) -> bool {
        self.fully_staged
    }

    /// The conflict stage of row `position`.
    pub(crate) fn stage(&self, position: usize) -> u8 {
        self.rows
            .get(position)
            .map_or(0, |&row| ((self.flags(row).0 >> 12) & 3) as u8)
    }

    /// Whether row `position` is a stage-zero row without the assume-valid,
    /// skip-worktree or intent-to-add bits.
    pub(crate) fn plain(&self, position: usize) -> bool {
        self.rows.get(position).is_some_and(|&row| {
            let (flags, extra) = self.flags(row);
            flags & (ASSUME_VALID | 0x3000) == 0 && extra & (SKIP_WORKTREE | INTENT_TO_ADD) == 0
        })
    }

    /// Whether row `position` has the skip-worktree bit.
    pub(crate) fn skip_worktree(&self, position: usize) -> bool {
        self.rows
            .get(position)
            .is_some_and(|&row| self.flags(row).1 & SKIP_WORKTREE != 0)
    }

    /// Whether row `position` is an intent-to-add row.
    pub(crate) fn intent_to_add(&self, position: usize) -> bool {
        self.rows
            .get(position)
            .is_some_and(|&row| self.flags(row).1 & INTENT_TO_ADD != 0)
    }

    /// The mode of row `position`.
    pub(crate) fn mode(&self, position: usize) -> u32 {
        self.rows
            .get(position)
            .map_or(0, |&row| word(&self.data, row.record as usize + 24))
    }

    pub(crate) fn get(&self, position: usize) -> Option<EntryRef<'_>> {
        let row = *self.rows.get(position)?;
        let record = row.record as usize;
        let data = &self.data;
        let time = |at: usize| Time {
            secs: word(data, record + at),
            nsecs: word(data, record + at + 4),
        };
        let width = self.hash.byte_len();
        let id = object_id(
            self.hash,
            data.get(record + STAT_LEN..record + STAT_LEN + width)
                .unwrap_or_default(),
        );
        let (flags, extra) = self.flags(row);
        Some(EntryRef {
            path: self.path_of(row),
            mode: word(data, record + 24),
            id,
            stage: ((flags >> 12) & 3) as u8,
            assume_valid: flags & ASSUME_VALID != 0,
            skip_worktree: extra & SKIP_WORKTREE != 0,
            intent_to_add: extra & INTENT_TO_ADD != 0,
            stat: Stat {
                ctime: time(0),
                mtime: time(8),
                dev: word(data, record + 16),
                ino: word(data, record + 20),
                uid: word(data, record + 28),
                gid: word(data, record + 32),
                size: word(data, record + 36),
            },
        })
    }

    // Path listings need no stat fields. Project directly from the slab
    // and allocate the exact output length, including nonzero stages.
    pub(crate) fn listing(&self) -> Vec<IndexEntry> {
        self.rows
            .iter()
            .map(|&row| {
                let record = row.record as usize;
                let (flags, extra) = self.flags(row);
                let at = record + STAT_LEN;
                IndexEntry {
                    path: self.path_of(row).to_vec(),
                    mode: word(&self.data, record + 24),
                    id: object_id(self.hash, &self.data[at..at + self.hash.byte_len()]),
                    stage: ((flags >> 12) & 3).into(),
                    assume_unchanged: flags & ASSUME_VALID != 0,
                    skip_worktree: extra & SKIP_WORKTREE != 0,
                    intent_to_add: extra & INTENT_TO_ADD != 0,
                }
            })
            .collect()
    }

    pub(crate) fn iter(&self) -> impl Iterator<Item = EntryRef<'_>> + Clone + '_ {
        (0..self.rows.len()).filter_map(|position| self.get(position))
    }

    /// The first row whose path is not less than `path`.
    pub(crate) fn lower_bound(&self, path: &[u8]) -> usize {
        self.rows.partition_point(|&row| {
            crate::store::bump_index_lookup_probe();
            self.path_of(row) < path
        })
    }

    pub(crate) fn lower_bound_in(&self, lo: usize, hi: usize, path: &[u8]) -> usize {
        let slice = self.rows.get(lo..hi).unwrap_or_default();
        crate::status::record_index_path_range(slice.len());
        lo + slice.partition_point(|&row| self.path_of(row) < path)
    }

    /// Rows whose paths lie below `directory` ("" is every row).
    pub(crate) fn directory_range(&self, directory: &[u8]) -> (usize, usize) {
        if directory.is_empty() {
            return (0, self.rows.len());
        }
        let prefix = [directory, b"/"].concat();
        let start = self.lower_bound(&prefix);
        let len = self
            .rows
            .get(start..)
            .unwrap_or_default()
            .partition_point(|&row| self.path_of(row).starts_with(&prefix));
        (start, start + len)
    }

    /// The stage-zero row for `path`.
    pub(crate) fn stage_zero(&self, path: &[u8]) -> Option<EntryRef<'_>> {
        let position = self.lower_bound(path);
        self.get(position)
            .filter(|entry| entry.path == path && entry.stage == 0)
    }

    /// Raw framed extensions.
    pub(crate) fn extension_bytes(&self) -> &[u8] {
        self.data
            .get(self.extensions.0..self.extensions.1)
            .unwrap_or_default()
    }

    /// The payload of the extension `signature` when it occurs exactly once.
    /// A repeated signature is ambiguous and yields `None`.
    pub(crate) fn extension(&self, signature: &[u8; 4]) -> Option<&[u8]> {
        let mut found = None;
        let mut rest = self.extension_bytes();
        while let Some((head, tail)) = rest.split_at_checked(8) {
            let (data, tail) = tail.split_at_checked(word(head, 4) as usize)?;
            rest = tail;
            if &head[..4] == signature {
                if found.is_some() {
                    return None;
                }
                found = Some(data);
            }
        }
        found
    }
}

/// Decoded rows awaiting their buffer.
struct Parts {
    version: u8,
    rows: Vec<Row>,
    fully_staged: bool,
    has_skip_worktree: bool,
    v4_paths: Vec<u8>,
    extensions: (usize, usize),
    sparse: bool,
    split: bool,
}

impl Parts {
    fn finish(self, data: Arc<Vec<u8>>, hash: HashKind, modified: SystemTime) -> Decoded {
        if self.sparse {
            return Decoded::Sparse(Arc::unwrap_or_clone(data));
        }
        Decoded::View(self.into_view(data, hash, modified))
    }

    fn into_view(self, data: Arc<Vec<u8>>, hash: HashKind, modified: SystemTime) -> IndexView {
        let fsmonitor = crate::fsmonitor::index_token(
            data.get(self.extensions.0..self.extensions.1)
                .unwrap_or_default(),
        );
        self.view(data, hash, modified, fsmonitor)
    }

    fn view(
        self,
        data: Arc<Vec<u8>>,
        hash: HashKind,
        modified: SystemTime,
        fsmonitor: Option<crate::fsmonitor::Token>,
    ) -> IndexView {
        IndexView {
            hash,
            version: self.version,
            modified,
            data,
            prefixes: Vec::new(),
            v4_paths: self.v4_paths,
            rows: self.rows,
            fully_staged: self.fully_staged,
            has_skip_worktree: self.has_skip_worktree,
            extensions: self.extensions,
            fsmonitor,
        }
    }

    fn path<'a>(&'a self, data: &'a [u8], row: Row) -> &'a [u8] {
        let slab = if self.version == 4 {
            &self.v4_paths
        } else {
            data
        };
        let start = row.path as usize;
        slab.get(start..start + row.path_len as usize)
            .unwrap_or_default()
    }

    /// A stage-zero index needs strictly increasing paths. While checking
    /// order, remember only prefixes that could still have a descendant.
    /// For example, `a`, `a-b`, `a.b`, `a/c` conflicts despite the gap.
    /// Each prefix enters and leaves the stack at most once. A possible
    /// conflict defers to the normal check after mode and path validation.
    fn staged_order(&self, data: &[u8]) -> Result<bool, Error> {
        let mut prefixes: Vec<&[u8]> = Vec::new();
        let mut conflict = false;
        let mut paths = self.rows.iter().map(|&row| self.path(data, row));
        let Some(mut previous) = paths.next() else {
            return Ok(false);
        };
        for path in paths {
            if previous >= path {
                return Err(KernelError::InvalidIndexOrder.into());
            }
            if path.get(previous.len()).is_some_and(|&c| c <= b'/') && path.starts_with(previous) {
                prefixes.push(previous);
            }
            while let Some(&prefix) = prefixes.last() {
                match path.strip_prefix(prefix).and_then(|rest| rest.first()) {
                    Some(b'/') => conflict = true,
                    Some(&c) if c < b'/' => break,
                    _ => {}
                }
                prefixes.pop();
            }
            previous = path;
        }
        Ok(conflict)
    }

    /// The checks `inspection::decode_index` applies after framing, in its
    /// order: entry order, then each row's mode and path, then conflicts
    /// between a file and a directory, then resolve-undo records.
    fn validate(&self, data: &[u8], hash: HashKind) -> Result<(), Error> {
        let width = hash.byte_len();
        let stage =
            |row: Row| ((halfword(data, row.record as usize + STAT_LEN + width) >> 12) & 3) as u8;
        let order = || -> Result<bool, Error> {
            if self.fully_staged && !self.sparse {
                return self.staged_order(data);
            }
            let mut previous: Option<(&[u8], u8)> = None;
            for &row in &self.rows {
                let next = (self.path(data, row), stage(row));
                if let Some((path, stage)) = previous
                    && (path > next.0 || (path == next.0 && (stage == 0 || stage >= next.1)))
                {
                    return Err(KernelError::InvalidIndexOrder.into());
                }
                previous = Some(next);
            }
            Ok(true)
        };
        if self.sparse {
            return order().map(|_| ());
        }
        let paths = |rows: &[Row]| -> Result<(), Error> {
            let mut components = ComponentCache::default();
            for &row in rows {
                if !matches!(
                    word(data, row.record as usize + 24),
                    0o100644 | 0o100755 | 0o120000 | 0o160000
                ) {
                    return Err(KernelError::InvalidIndexEntry.into());
                }
                let path = self.path(data, row);
                if !components.valid(path) {
                    return Err(Error::InvalidPath(path.to_vec()));
                }
            }
            Ok(())
        };
        let conflicts = || -> Result<(), Error> {
            crate::inspection::validate_sorted_rows(
                self.rows
                    .iter()
                    .map(|&row| (self.path(data, row), stage(row))),
            )?;
            Ok(())
        };
        // Check paths alongside ordering and conflict detection, retaining
        // serial error precedence. Conflict detection requires sorted rows.
        if self.rows.len() >= 16_384 {
            std::thread::scope(|scope| {
                let paths = &paths;
                let workers: Vec<_> = self
                    .rows
                    .chunks(self.rows.len().div_ceil(PATH_WORKERS))
                    .map(|rows| {
                        let worker = std::thread::Builder::new();
                        (rows, worker.spawn_scoped(scope, move || paths(rows)))
                    })
                    .collect();
                let checked = if order()? { conflicts() } else { Ok(()) };
                // The first failure in row order is the one to report.
                let valid = workers
                    .into_iter()
                    .try_for_each(|(rows, worker)| match worker {
                        Ok(handle) => handle.join().unwrap_or_else(|_| {
                            Err(store_corrupt("index validation thread failed"))
                        }),
                        Err(_) => paths(rows),
                    });
                valid?;
                checked
            })?;
        } else {
            let check_conflicts = order()?;
            paths(&self.rows)?;
            if check_conflicts {
                conflicts()?;
            }
        }
        let mut rest = data
            .get(self.extensions.0..self.extensions.1)
            .unwrap_or_default();
        while let Some((head, tail)) = rest.split_at_checked(8) {
            let Some((payload, tail)) = tail.split_at_checked(word(head, 4) as usize) else {
                break;
            };
            rest = tail;
            if head[..4] == resolve_undo::SIGNATURE {
                for record in resolve_undo::decode(payload, hash)? {
                    crate::inspection::validate_path(&record.path)?;
                }
            }
        }
        Ok(())
    }
}

/// Whether a component holds only letters, digits, `_`, `-` and inner dots.
/// Every such name passes the rules on Unix.
#[cfg(unix)]
fn plain_component(component: &[u8]) -> bool {
    const PLAIN: [bool; 256] = {
        let mut table = [false; 256];
        let mut byte = 0;
        while byte < 256 {
            table[byte] =
                (byte as u8).is_ascii_alphanumeric() || matches!(byte as u8, b'_' | b'-' | b'.');
            byte += 1;
        }
        table
    };
    component.first().is_some_and(|&byte| byte != b'.')
        && component.last() != Some(&b'.')
        && component
            .iter()
            .fold(true, |plain, &byte| plain & PLAIN[usize::from(byte)])
}

fn component_ok(component: &[u8]) -> bool {
    #[cfg(unix)]
    if plain_component(component) {
        return true;
    }
    native_component_ok(component)
}

/// Validates sorted paths component by component, skipping the leading
/// directory components already accepted for the previous path. Path rules
/// are per component, so a component accepted once stays accepted.
#[derive(Default)]
struct ComponentCache<'a> {
    directory: Option<&'a [u8]>,
}

impl<'a> ComponentCache<'a> {
    fn valid(&mut self, path: &'a [u8]) -> bool {
        let (directory, name) = match path.iter().rposition(|&byte| byte == b'/') {
            Some(slash) => (Some(&path[..slash]), &path[slash + 1..]),
            None => (None, path),
        };
        if !component_ok(name) {
            return false;
        }
        let Some(directory) = directory else {
            return true;
        };
        let unchecked = match self.directory {
            Some(previous) if previous == directory => return true,
            Some(previous) => {
                let common = previous
                    .iter()
                    .zip(directory)
                    .take_while(|(a, b)| a == b)
                    .count();
                if common == previous.len() && directory.get(common) == Some(&b'/') {
                    Some(&directory[common + 1..])
                } else {
                    match directory[..common].iter().rposition(|&byte| byte == b'/') {
                        // Both paths hold a separator here, so the components
                        // before it were accepted with `previous`.
                        Some(slash) => Some(&directory[slash + 1..]),
                        None => Some(directory),
                    }
                }
            }
            None => Some(directory),
        };
        if let Some(unchecked) = unchecked
            && !unchecked.split(|&byte| byte == b'/').all(component_ok)
        {
            return false;
        }
        self.directory = Some(directory);
        true
    }
}

/// A view of owned rows, for tests of view consumers.
#[cfg(test)]
pub(crate) fn view_of(entries: &[IndexEntry], hash: HashKind) -> Result<IndexView, Error> {
    let stored: Vec<StoredEntry> = entries
        .iter()
        .map(|entry| {
            let mut stat = [0; 10];
            stat[6] = entry.mode;
            let mut stored = StoredEntry::from(rgit_kernel::index::Entry {
                stat,
                oid: entry.id.oid(),
                path: &[],
                stage: entry.stage as u8,
                assume_valid: entry.assume_unchanged,
                skip_worktree: entry.skip_worktree,
                intent_to_add: entry.intent_to_add,
            });
            stored.path = entry.path.clone();
            stored
        })
        .collect();
    IndexView::from_state(crate::inspection::IndexState {
        entries: stored,
        hash,
        version: 3,
        modified: SystemTime::UNIX_EPOCH,
        fsmonitor: None,
        resolve_undo: Default::default(),
        cache_tree: Vec::new(),
    })
}

#[cfg(test)]
mod tests;
