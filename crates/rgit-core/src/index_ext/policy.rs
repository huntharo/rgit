//! Split-index and untracked-cache policy applied when an index is written.
//!
//! Writers that understand these extensions pass the complete index image
//! they intend to publish through [`finish`]. The result either keeps that
//! image unchanged, or re-encodes it with a `link` extension (after making
//! the referenced `sharedindex.<oid>` durable) and an updated `UNTR` cache.
//! Writers that never call it publish a complete index, which drops both
//! optional extensions: always safe for Git and rgit readers.

use std::collections::BTreeSet;
use std::io::Read;

use rgit_kernel::oid::{HashKind, Oid};

use super::{Link, SHARED_LIMIT, SHARED_PREFIX, UntrackedCache, encode_rows, extensions, split};
use crate::fsx::{Anchor, Kind, git_path_spelling};
use crate::inspection::{StoredEntry, decode_raw_index, store_corrupt};
use crate::write::{LockFile, failpoint};
use crate::{Error, ObjectId, store};

/// An explicit `update-index` split-index request.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum SplitRequest {
    /// Follow `core.splitIndex`, keeping the current mode when it is unset.
    #[default]
    Config,
    /// `--split-index`: write a fresh shared index holding every entry.
    Enable,
    /// `--no-split-index`: publish a complete index.
    Disable,
}

/// An explicit `update-index` untracked-cache request.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum UntrackedRequest {
    /// Follow `core.untrackedCache`, keeping the current cache when unset.
    #[default]
    Config,
    /// `--untracked-cache` / `--force-untracked-cache`.
    Enable,
    /// `--no-untracked-cache`.
    Disable,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Untracked {
    Keep,
    Enable,
    Disable,
}

/// Configuration that shapes one index publication.
pub(crate) struct IndexPolicy {
    split: Option<bool>,
    fresh_base: bool,
    skip_hash: bool,
    max_percent: u32,
    untracked: Untracked,
    worktree: Option<Vec<u8>>,
}

/// Git's default `splitIndex.maxPercentChange`.
const DEFAULT_MAX_PERCENT: u32 = 20;

fn setting<'a>(
    store: &'a store::Repository,
    section: &[u8],
    name: &[u8],
) -> Option<(&'a store::config::Config, Vec<u8>)> {
    [store.worktree_config(), Some(store.config())]
        .into_iter()
        .flatten()
        .find_map(|config| {
            let entry = config.get(section, None, name)?;
            Some((config, entry.value.clone().unwrap_or_default()))
        })
}

/// The worktree's real path as Git spells it in the untracked-cache
/// environment string and the mtime probe report. Windows' verbatim
/// `\\?\` prefix is removed and separators become `/`, as in Git for Windows.
pub(crate) fn git_worktree_path(path: &std::path::Path) -> Vec<u8> {
    let real = std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    git_path_spelling(real.into_os_string().into_encoded_bytes(), cfg!(windows))
}

impl IndexPolicy {
    /// True when a full, checksummed index without link or UNTR extensions
    /// can be published unchanged under the configured policy.
    pub(crate) fn keeps_plain_image(&self) -> bool {
        self.split != Some(true) && self.untracked != Untracked::Enable && !self.skip_hash
    }

    pub(crate) fn read(store: &store::Repository) -> Result<Self, Error> {
        let split = match setting(store, b"core", b"splitIndex") {
            Some((config, _)) => config.boolean(b"core", b"splitIndex")?,
            None => None,
        };
        let max_percent = setting(store, b"splitIndex", b"maxPercentChange")
            .and_then(|(_, value)| std::str::from_utf8(value.trim_ascii()).ok()?.parse().ok())
            .filter(|percent| *percent <= 100)
            .unwrap_or(DEFAULT_MAX_PERCENT);
        let untracked = match setting(store, b"core", b"untrackedCache") {
            Some((_, value)) if value.trim_ascii().eq_ignore_ascii_case(b"keep") => Untracked::Keep,
            Some((config, _)) => match config.boolean(b"core", b"untrackedCache")? {
                Some(true) => Untracked::Enable,
                Some(false) => Untracked::Disable,
                None => Untracked::Keep,
            },
            None => Untracked::Keep,
        };
        let skip_hash = match setting(store, b"index", b"skipHash") {
            Some((config, _)) => config.boolean(b"index", b"skipHash")?,
            None => match setting(store, b"feature", b"manyFiles") {
                Some((config, _)) => config.boolean(b"feature", b"manyFiles")?,
                None => None,
            },
        }
        .unwrap_or(false);
        let worktree = store.work_dir().map(git_worktree_path);
        Ok(Self {
            split,
            fresh_base: false,
            skip_hash,
            max_percent,
            untracked,
            worktree,
        })
    }

    /// Apply an explicit command-line request over the configuration.
    pub(crate) fn request(mut self, split: SplitRequest, untracked: UntrackedRequest) -> Self {
        match split {
            SplitRequest::Config => {}
            SplitRequest::Enable => {
                self.split = Some(true);
                self.fresh_base = true;
            }
            SplitRequest::Disable => self.split = Some(false),
        }
        match untracked {
            UntrackedRequest::Config => {}
            UntrackedRequest::Enable => self.untracked = Untracked::Enable,
            UntrackedRequest::Disable => self.untracked = Untracked::Disable,
        }
        self
    }

    /// The configured value, for `update-index` warnings.
    pub(crate) fn configured_split(&self) -> Option<bool> {
        self.split
    }
}

/// Read and verify `sharedindex.<base>` through the Git directory anchor:
/// a regular file within the size limit whose trailing checksum is `base`.
pub(crate) fn read_shared(git: &Anchor, base: Oid) -> Result<Vec<u8>, Error> {
    let name = shared_name(base);
    let missing = || {
        Error::Other(Box::new(std::io::Error::new(
            std::io::ErrorKind::NotFound,
            format!(
                "split index: shared index {} is missing or unreadable",
                String::from_utf8_lossy(&name)
            ),
        )))
    };
    match git.lstat(&name)? {
        Some(meta) if matches!(meta.kind, Kind::File { .. }) && meta.len <= SHARED_LIMIT => {}
        Some(_) => {
            return Err(store_corrupt(
                "split index: shared index is not a regular file",
            ));
        }
        None => return Err(missing()),
    }
    let (file, _) = git.open_read(&name).map_err(|_| missing())?;
    let mut bytes = Vec::new();
    file.take(SHARED_LIMIT + 1).read_to_end(&mut bytes)?;
    if bytes.len() as u64 > SHARED_LIMIT {
        return Err(store_corrupt("split index: shared index too large"));
    }
    verify_shared(&bytes, base)?;
    Ok(bytes)
}

fn verify_shared(bytes: &[u8], base: Oid) -> Result<(), Error> {
    let length = base.kind().byte_len();
    let trailer = bytes
        .len()
        .checked_sub(length)
        .map(|start| &bytes[start..])
        .ok_or_else(|| store_corrupt("split index: truncated shared index"))?;
    if trailer != base.as_bytes() {
        return Err(store_corrupt(
            "split index: shared index checksum does not match its link",
        ));
    }
    Ok(())
}

pub(crate) fn shared_name(base: Oid) -> Vec<u8> {
    let mut name = SHARED_PREFIX.to_vec();
    name.extend_from_slice(ObjectId::from(base).to_hex().to_string().as_bytes());
    name
}

/// Decode a verified shared index into its rows. A shared index must be a
/// complete index of its own: nesting another link is corruption.
pub(crate) fn shared_entries(bytes: &[u8], hash: HashKind) -> Result<Vec<StoredEntry>, Error> {
    let raw = decode_raw_index(bytes, hash)?;
    if extensions(raw.extensions)?
        .iter()
        .any(|(signature, _)| signature == b"link" || signature == b"sdir")
    {
        return Err(store_corrupt("split index: nested shared index"));
    }
    Ok(raw.entries)
}

/// Publish a complete shared index image under its checksum name. The file
/// is written, synced and renamed (without replacing) before any index can
/// name it; an identical existing file is reused.
fn publish_shared(git: &Anchor, hash: HashKind, image: &[u8]) -> Result<Oid, Error> {
    let start = image
        .len()
        .checked_sub(hash.byte_len())
        .ok_or_else(|| store_corrupt("shared index image"))?;
    let base = Oid::from_bytes(hash, &image[start..]).map_err(|_| store_corrupt("shared index"))?;
    let name = shared_name(base);
    if let Some(meta) = git.lstat(&name)? {
        if matches!(meta.kind, Kind::File { .. }) && read_shared(git, base)? == image {
            return Ok(base);
        }
        return Err(store_corrupt("split index: conflicting shared index file"));
    }
    let mut lock = LockFile::acquire_at(git, &name, crate::fsx::FsyncComponent::Index)?;
    lock.write_all(image)?;
    lock.sync_content()?;
    failpoint("split-index.before-shared")?;
    match lock.commit_new() {
        Ok(()) => {}
        Err(Error::AlreadyExists(_)) if read_shared(git, base)? == image => {}
        Err(error) => return Err(error),
    }
    failpoint("split-index.shared-published")?;
    Ok(base)
}

struct Current {
    link: Option<Link>,
    untracked: Option<UntrackedCache>,
    paths: Option<BTreeSet<Vec<u8>>>,
}

fn current_state(git: &Anchor, hash: HashKind, bytes: Option<&[u8]>) -> Result<Current, Error> {
    let Some(bytes) = bytes else {
        return Ok(Current {
            link: None,
            untracked: None,
            paths: None,
        });
    };
    let raw = decode_raw_index(bytes, hash)?;
    let mut link = None;
    let mut untracked = None;
    for (signature, data) in extensions(raw.extensions)? {
        match &signature {
            b"link" => link = Some(Link::decode(data, hash)?),
            // A cache rgit cannot decode is dropped; Git rebuilds it.
            b"UNTR" => untracked = UntrackedCache::decode(data, hash).ok(),
            _ => {}
        }
    }
    let paths = if untracked.is_some() {
        let entries = match &link {
            Some(link) if link.has_base() => super::merge(
                raw.entries,
                link,
                shared_entries(&read_shared(git, link.base)?, hash)?,
            )?,
            _ => raw.entries,
        };
        Some(entries.into_iter().map(|entry| entry.path).collect())
    } else {
        None
    };
    Ok(Current {
        link,
        untracked,
        paths,
    })
}

/// Re-encode a complete index image for publication according to `policy`.
/// `current` is the image the writer read and will compare under its lock.
pub(crate) fn finish(
    git: &Anchor,
    hash: HashKind,
    policy: &IndexPolicy,
    current: Option<&[u8]>,
    full: Vec<u8>,
) -> Result<Vec<u8>, Error> {
    let mut image = finish_image(git, hash, policy, current, full)?;
    // Only the main index may omit its checksum. A shared base always
    // needs a real digest for its name and for later link validation.
    if policy.skip_hash {
        let start = image.len() - hash.byte_len();
        image[start..].fill(0);
    }
    Ok(image)
}

fn finish_image(
    git: &Anchor,
    hash: HashKind,
    policy: &IndexPolicy,
    current: Option<&[u8]>,
    full: Vec<u8>,
) -> Result<Vec<u8>, Error> {
    let full = match current {
        Some(old) => crate::store::index::cache_tree::Cache::carry(hash, old, full)?,
        None => full,
    };
    let mentions = |bytes: &[u8], tag: &[u8]| bytes.windows(4).any(|window| window == tag);
    let present = current.and_then(|bytes| {
        // Most indexes carry neither extension; skip decoding them.
        if !mentions(bytes, b"link") && !mentions(bytes, b"UNTR") {
            return Some((false, false));
        }
        let raw = decode_raw_index(bytes, hash).ok()?;
        let found = extensions(raw.extensions).ok()?;
        Some((
            found.iter().any(|(signature, _)| signature == b"link"),
            found.iter().any(|(signature, _)| signature == b"UNTR"),
        ))
    });
    let (was_split, had_cache) = present.unwrap_or((false, false));
    let want_split = policy.split.unwrap_or(was_split);
    let want_cache = match policy.untracked {
        Untracked::Keep => had_cache,
        Untracked::Enable => true,
        Untracked::Disable => false,
    };
    if !want_split && !want_cache {
        return Ok(full);
    }
    let next = decode_raw_index(&full, hash)?;
    let carried = extensions(next.extensions)?;
    if carried
        .iter()
        .any(|(signature, _)| signature == b"sdir" || signature == b"link")
    {
        // Sparse directory entries are published as a complete index.
        return Ok(full);
    }
    // Keep the writer's other extensions (resolve-undo, cache tree, ...);
    // the end-of-index table and offsets describe the old layout.
    let carried: Vec<([u8; 4], &[u8])> = carried
        .into_iter()
        .filter(|(signature, _)| !matches!(signature, b"UNTR" | b"EOIE" | b"IEOT"))
        .collect();
    let current = current_state(git, hash, current)?;
    let cache = if want_cache {
        match (current.untracked, &current.paths) {
            (Some(mut cache), Some(paths)) => {
                let next_paths: BTreeSet<&[u8]> = next
                    .entries
                    .iter()
                    .map(|entry| entry.path.as_slice())
                    .collect();
                for path in paths {
                    if !next_paths.contains(path.as_slice()) {
                        cache.invalidate(path);
                    }
                }
                for path in &next_paths {
                    if !paths.contains(*path) {
                        cache.invalidate(path);
                    }
                }
                Some(cache)
            }
            _ => policy
                .worktree
                .as_deref()
                .map(|worktree| UntrackedCache::fresh(worktree, hash)),
        }
    } else {
        None
    };
    let cache = cache.map(|cache| cache.encode()).transpose()?;
    let mut extra: Vec<(&[u8; 4], &[u8])> = Vec::new();
    if !want_split {
        extra.extend(carried.iter().map(|(signature, data)| (signature, *data)));
        if let Some(cache) = &cache {
            extra.push((b"UNTR", cache));
        }
        return encode_rows(&next.entries, next.version, &extra, hash);
    }
    let reuse = match &current.link {
        Some(link) if link.has_base() && !policy.fresh_base => {
            let shared = shared_entries(&read_shared(git, link.base)?, hash)?;
            let (rows, link) = split(&next.entries, link.base, &shared);
            let changed = rows.len() + link.delete.len();
            let total = shared.len() + rows.len();
            let too_many = match policy.max_percent {
                0 => true,
                100 => false,
                max => changed * 100 > max as usize * total.max(1),
            };
            (!too_many).then_some((rows, link))
        }
        _ => None,
    };
    let (rows, link) = match reuse {
        Some(found) => found,
        None => {
            let image = encode_rows(&next.entries, next.version, &[], hash)?;
            let base = publish_shared(git, hash, &image)?;
            (
                Vec::new(),
                Link {
                    base,
                    delete: Vec::new(),
                    replace: Vec::new(),
                },
            )
        }
    };
    let mut encoded_link = Vec::new();
    link.encode(&mut encoded_link)?;
    extra.push((b"link", &encoded_link));
    extra.extend(carried.iter().map(|(signature, data)| (signature, *data)));
    if let Some(cache) = &cache {
        extra.push((b"UNTR", cache));
    }
    encode_rows(&rows, next.version, &extra, hash)
}

/// Apply the repository's split-index and untracked-cache policy, with any
/// explicit request, to a complete index image about to be published.
pub(crate) fn finish_with(
    store: &store::Repository,
    git: &Anchor,
    current: Option<&[u8]>,
    full: Vec<u8>,
    split: SplitRequest,
    untracked: UntrackedRequest,
) -> Result<Vec<u8>, Error> {
    let policy = IndexPolicy::read(store)?.request(split, untracked);
    finish(git, store.format().hash, &policy, current, full)
}

/// The outcome of `update-index --test-untracked-cache`.
pub struct UntrackedCacheProbe {
    /// The real path of the worktree that was probed.
    pub worktree: Vec<u8>,
    /// Checks that passed before the first failure (all six on success).
    pub passed: usize,
    pub ok: bool,
}

const PROBE_STEPS: usize = 6;

fn settle(mtime: (i64, u32)) {
    // Coarse kernel clocks can leave two quick updates with one timestamp;
    // wait until the wall clock has clearly moved past the last observation.
    let observed = std::time::UNIX_EPOCH
        + std::time::Duration::new(mtime.0.max(0) as u64, mtime.1)
        + std::time::Duration::from_millis(25);
    for _ in 0..40 {
        if std::time::SystemTime::now() > observed {
            return;
        }
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
}

/// Check that directory modification times change when entries are created,
/// deleted or renamed, without touching the index. The scratch directory is
/// created inside the worktree and removed afterwards.
pub(crate) fn probe_mtime(store: &store::Repository) -> Result<UntrackedCacheProbe, Error> {
    let worktree = store.worktree_anchor().ok_or(Error::UnsupportedCapability(
        "untracked cache in a bare repository",
    ))?;
    let path = store.work_dir().map(git_worktree_path).unwrap_or_default();
    let stamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|elapsed| elapsed.as_nanos())
        .unwrap_or_default();
    let name = format!(".rgit-mtime-test-{}-{stamp}", std::process::id()).into_bytes();
    worktree.mkdir(&name)?;
    let result = (|| -> Result<usize, Error> {
        let dir = worktree.sub(&name)?;
        let mtime = |anchor: &Anchor, rel: &[u8]| -> Result<(i64, u32), Error> {
            anchor
                .lstat(rel)?
                .map(|meta| meta.mtime)
                .ok_or_else(|| store_corrupt("untracked cache probe vanished"))
        };
        let mut passed = 0;
        let mut step = |before: (i64, u32), after: (i64, u32)| {
            let moved = before != after;
            passed += usize::from(moved);
            moved
        };
        let top = mtime(worktree, &name)?;
        settle(top);
        drop(dir.create_new(b"file", 0o644)?);
        let after_create = mtime(worktree, &name)?;
        if !step(top, after_create) {
            return Ok(passed);
        }
        settle(after_create);
        dir.mkdir(b"sub")?;
        let after_mkdir = mtime(worktree, &name)?;
        if !step(after_create, after_mkdir) {
            return Ok(passed);
        }
        let sub = dir.sub(b"sub")?;
        let sub_before = mtime(&dir, b"sub")?;
        settle(sub_before.max(after_mkdir));
        drop(sub.create_new(b"inner", 0o644)?);
        let sub_after = mtime(&dir, b"sub")?;
        if !step(sub_before, sub_after) || mtime(worktree, &name)? != after_mkdir {
            return Ok(passed);
        }
        settle(sub_after);
        sub.unlink(b"inner")?;
        let sub_removed = mtime(&dir, b"sub")?;
        if !step(sub_after, sub_removed) {
            return Ok(passed);
        }
        settle(sub_removed);
        dir.unlink(b"file")?;
        let after_unlink = mtime(worktree, &name)?;
        if !step(after_mkdir, after_unlink) {
            return Ok(passed);
        }
        settle(after_unlink);
        dir.rmdir(b"sub")?;
        let after_rmdir = mtime(worktree, &name)?;
        step(after_unlink, after_rmdir);
        Ok(passed)
    })();
    // Best-effort cleanup of the probe's own scratch entries.
    if let Ok(dir) = worktree.sub(&name) {
        if let Ok(sub) = dir.sub(b"sub") {
            let _ = sub.unlink(b"inner");
        }
        let _ = dir.rmdir(b"sub");
        let _ = dir.unlink(b"file");
    }
    let _ = worktree.rmdir(&name);
    let passed = result?;
    Ok(UntrackedCacheProbe {
        worktree: path,
        passed,
        ok: passed == PROBE_STEPS,
    })
}

impl crate::Repository {
    /// Probe whether directory modification times are reliable enough for
    /// Git's untracked cache. Neither the index nor tracked files change.
    pub fn test_untracked_cache(&self) -> Result<UntrackedCacheProbe, Error> {
        probe_mtime(&self.inner)
    }

    /// The configured `core.splitIndex` and boolean `core.untrackedCache`
    /// values (`None` when unset, or `keep` for the cache).
    pub fn index_extension_config(&self) -> Result<(Option<bool>, Option<bool>), Error> {
        let policy = IndexPolicy::read(&self.inner)?;
        let untracked = match policy.untracked {
            Untracked::Keep => None,
            Untracked::Enable => Some(true),
            Untracked::Disable => Some(false),
        };
        Ok((policy.configured_split(), untracked))
    }
}

#[cfg(test)]
mod tests {
    use super::git_path_spelling;

    #[test]
    fn worktree_paths_use_git_for_windows_spelling() {
        let unix = br"/private/tmp/a\b".to_vec();
        assert_eq!(git_path_spelling(unix.clone(), false), unix);
        for (native, git) in [
            (
                &br"\\?\C:\Users\runner\Temp\.tmp1"[..],
                &b"C:/Users/runner/Temp/.tmp1"[..],
            ),
            (br"\\?\UNC\server\share\repo", b"//server/share/repo"),
            (br"C:\work\repo", b"C:/work/repo"),
        ] {
            assert_eq!(git_path_spelling(native.to_vec(), true), git);
        }
    }
}
