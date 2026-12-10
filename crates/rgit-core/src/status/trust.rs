//! Opt-in shortcuts for `rgit.trustStatCache`: stat data, precise filesystem
//! monitor replies and the untracked cache. Each shortcut either proves its
//! answer from recorded data or declines, and status falls back to reading.

use std::collections::{BTreeSet, HashSet};

use super::stat_cache::{DirCache, StatPolicy};
use super::untracked_cache::{self, UntrackedCache};
use super::{UntrackedMode, WalkEntry, classify_untracked, join, untracked_key, walk_into};
use crate::diff::WorktreeRead;
use crate::fsmonitor::Dirty;
use crate::fsx::{Anchor, Kind};
use crate::inspection::{IndexState, Stat};
use crate::store::bitmap::ewah::Bits;
use crate::{Error, IndexEntry, ObjectId, ObjectKind, Repository};

/// Monitor-valid index rows and the paths the monitor reports as changed.
struct MonitorTrust {
    dirty_entries: Bits,
}

pub(crate) struct Trust {
    policy: StatPolicy,
    monitor: Option<MonitorTrust>,
    /// Folded paths from a precise monitor reply.
    reported: Option<HashSet<Vec<u8>>>,
    ignorecase: bool,
    trust_ctime: bool,
}

impl Trust {
    pub(crate) fn new(
        repo: &Repository,
        state: &IndexState,
        monitor: Option<&Dirty>,
        ignorecase: bool,
    ) -> Result<Self, Error> {
        let reported: Option<HashSet<Vec<u8>>> = monitor.map(|dirty| {
            dirty
                .paths()
                .map(|path| untracked_key(path, ignorecase).into_owned())
                .collect()
        });
        let monitor = monitor
            .and(state.fsmonitor.as_ref())
            .and_then(|token| token.dirty_entries(state.entries.len()))
            .map(|dirty_entries| MonitorTrust { dirty_entries });
        Ok(Self {
            policy: StatPolicy::read(repo, state.modified)?,
            monitor,
            reported,
            ignorecase,
            trust_ctime: repo.config_bool("core.trustctime")?.unwrap_or(true),
        })
    }

    /// Whether the monitor reported `path` or one of its directories.
    fn reported(&self, path: &[u8]) -> bool {
        let Some(reported) = &self.reported else {
            return true;
        };
        let key = untracked_key(path, self.ignorecase);
        reported.contains(key.as_ref())
            || key
                .iter()
                .enumerate()
                .any(|(offset, &byte)| byte == b'/' && reported.contains(&key[..offset]))
    }

    /// Whether row `position` is unchanged without reading its content:
    /// monitor-valid and unreported, or its stat data still matches.
    pub(crate) fn unchanged(
        &self,
        position: usize,
        entry: &IndexEntry,
        stat: &Stat,
        dirs: &mut DirCache,
    ) -> bool {
        // These rows never read the worktree; the ordinary path reports them.
        if entry.assume_unchanged || entry.skip_worktree || entry.intent_to_add {
            return false;
        }
        if let Some(monitor) = &self.monitor
            && !monitor.dirty_entries.has(position)
            && !self.reported(&entry.path)
        {
            return true;
        }
        matches!(dirs.lstat(&entry.path), Ok(Some(meta)) if self.policy.unchanged(entry, stat, &meta))
    }

    /// Normal-mode untracked paths reconstructed from the untracked cache,
    /// or `None` when the cache cannot be proven current.
    pub(crate) fn untracked_from_cache(
        &self,
        repo: &Repository,
        wt: &Anchor,
        common: &Anchor,
        state: &IndexState,
        entries: &[IndexEntry],
        worktree: &mut WorktreeRead,
    ) -> Result<Option<BTreeSet<Vec<u8>>>, Error> {
        // C Git discards the cache when it is explicitly disabled. The
        // setting also accepts `keep`, so it is not parsed as a boolean.
        if repo
            .config_value("core.untrackedcache")
            .is_some_and(|value| {
                [&b"false"[..], b"no", b"off", b"0"]
                    .iter()
                    .any(|spelling| value.eq_ignore_ascii_case(spelling))
            })
        {
            return Ok(None);
        }
        let hash = repo.object_hash();
        let Some(cache) = state
            .extensions
            .untracked
            .as_deref()
            .and_then(|data| UntrackedCache::parse(data, hash))
        else {
            return Ok(None);
        };
        // Sparse rows may name absent directories; the walk handles them.
        if entries.iter().any(|entry| entry.skip_worktree) {
            return Ok(None);
        }
        let Some(work_dir) = work_dir_bytes(repo) else {
            return Ok(None);
        };
        let info = crate::write::read_info_metadata(common)?.0;
        if !cache.applies(&work_dir) || !recorded(repo, cache.info_exclude, info.as_deref())? {
            return Ok(None);
        }
        let fold = |path: &[u8]| untracked_key(path, self.ignorecase).into_owned();
        let tracked = untracked_cache::tracked_directories(entries, self.ignorecase);
        let mut listed = HashSet::new();
        for dir in cache.dirs.iter().filter(|dir| !dir.check_only) {
            if !listed.insert(fold(&dir.path)) {
                return Ok(None);
            }
        }
        if listed != tracked {
            return Ok(None);
        }
        let owner = untracked_cache::listed_owner(&cache.dirs);
        let mut dirty = match &self.reported {
            Some(reported) => {
                match untracked_cache::monitor_dirty(reported.iter().map(Vec::as_slice), false) {
                    Some(dirty) => dirty,
                    None => return Ok(None),
                }
            }
            None => BTreeSet::new(),
        };
        let mut dirs = DirCache::new(wt);
        for (index, dir) in cache.dirs.iter().enumerate() {
            let current = if !dir.valid {
                false
            } else if self.reported.is_some() {
                true
            } else {
                let meta = if dir.path.is_empty() {
                    wt.meta().map(Some)
                } else {
                    dirs.lstat(&dir.path)
                };
                matches!(
                    (meta, dir.stat),
                    (Ok(Some(meta)), Some(stat))
                        if meta.kind == Kind::Dir && stat.matches(&meta, self.trust_ctime)
                )
            };
            if !current {
                dirty.insert(fold(&cache.dirs[owner[index]].path));
                dirty.insert(fold(&dir.path));
            }
        }
        drop(dirs);
        // Ignore rules inherit downward, so a changed `.gitignore` anywhere
        // invalidates more than its own directory's list.
        for dir in &cache.dirs {
            let needs_check = dir.ignore_id.is_some() && self.reported.is_none()
                || !dir.check_only && dirty.contains(&fold(&dir.path));
            if needs_check && !self.ignore_recorded(repo, worktree, &dir.path, dir.ignore_id)? {
                return Ok(None);
            }
        }
        let mut untracked = BTreeSet::new();
        for dir in cache.dirs.iter().filter(|dir| !dir.check_only) {
            if dirty.contains(&fold(&dir.path)) {
                match self.rescan(wt, entries, &tracked, worktree, &dir.path)? {
                    Some(found) => untracked.extend(found),
                    None => return Ok(None),
                }
            } else {
                untracked.extend(dir.untracked.iter().map(|name| join(&dir.path, name)));
            }
        }
        Ok(Some(untracked))
    }

    /// Whether `directory/.gitignore` still holds the rules recorded as
    /// `recorded`.
    fn ignore_recorded(
        &self,
        repo: &Repository,
        worktree: &mut WorktreeRead,
        directory: &[u8],
        recorded: Option<ObjectId>,
    ) -> Result<bool, Error> {
        let path = join(directory, b".gitignore");
        worktree.ensure_metadata(&path)?;
        self::recorded(repo, recorded, worktree.metadata_bytes(&path))
    }

    /// Recompute the untracked names directly below listed `directory`,
    /// walking its untracked subdirectories. Tracked subdirectories are
    /// listed separately. `None` defers to the full walk.
    fn rescan(
        &self,
        wt: &Anchor,
        entries: &[IndexEntry],
        tracked: &HashSet<Vec<u8>>,
        worktree: &mut WorktreeRead,
        directory: &[u8],
    ) -> Result<Option<BTreeSet<Vec<u8>>>, Error> {
        if !directory.is_empty() {
            worktree.ensure_metadata(&join(directory, b".gitignore"))?;
        }
        let handle = if directory.is_empty() {
            wt.clone()
        } else {
            match DirCache::new(wt).get(directory) {
                Ok(handle) => handle.clone(),
                // Missing or replaced: the full walk classifies it.
                Err(_) => return Ok(None),
            }
        };
        let mut ignored = false;
        for (offset, &byte) in directory
            .iter()
            .enumerate()
            .chain([(directory.len(), &b'/')])
        {
            if byte == b'/' && offset != 0 && worktree.is_ignored(&directory[..offset], true)? {
                ignored = true;
                break;
            }
        }
        let fold = |path: &[u8]| untracked_key(path, self.ignorecase).into_owned();
        let mut walk: Vec<WalkEntry> = Vec::new();
        walk_into(
            wt,
            handle,
            directory,
            &mut walk,
            &mut |path, held, listing| worktree.read_listed(held, path, listing),
            &|child, kind| kind == Kind::Dir && tracked.contains(&fold(child)),
        )?;
        // Entries directly in `directory`; nothing below an untracked
        // subdirectory is indexed (it would make that directory tracked).
        let prefix = fold(directory);
        let direct: HashSet<Vec<u8>> = entries
            .iter()
            .map(|entry| fold(&entry.path))
            .filter(|key| {
                let rest = if prefix.is_empty() {
                    Some(key.as_slice())
                } else {
                    key.strip_prefix(prefix.as_slice())
                        .and_then(|rest| rest.strip_prefix(b"/"))
                };
                rest.is_some_and(|rest| !rest.contains(&b'/'))
            })
            .collect();
        let (found, _) = classify_untracked(
            UntrackedMode::Normal,
            false,
            &walk,
            self.ignorecase,
            ignored,
            |key| direct.contains(key),
            |below| tracked.contains(below.strip_suffix(b"/").unwrap_or(below)),
            |path, is_dir| worktree.is_ignored(path, is_dir),
        )?;
        Ok(Some(found))
    }
}

/// Whether an ignore file's current bytes match the ID recorded for it. C
/// Git records the blob ID of an up-to-date tracked file, but hashes an
/// untracked file's contents with one newline appended (observed black-box;
/// an empty file keeps the empty blob ID). Either spelling of the current
/// bytes is accepted: a trailing newline never changes the parsed rules.
fn recorded(
    repo: &Repository,
    recorded: Option<ObjectId>,
    bytes: Option<&[u8]>,
) -> Result<bool, Error> {
    let (Some(recorded), Some(bytes)) = (recorded, bytes) else {
        return Ok(recorded.is_none() && bytes.is_none());
    };
    let hash = repo.object_hash();
    if crate::write::hash_object(hash, ObjectKind::Blob, bytes)? == recorded {
        return Ok(true);
    }
    let mut terminated = Vec::with_capacity(bytes.len() + 1);
    terminated.extend_from_slice(bytes);
    terminated.push(b'\n');
    Ok(crate::write::hash_object(hash, ObjectKind::Blob, &terminated)? == recorded)
}

/// The worktree path as C Git spells it in the cache's identity: with
/// symbolic links resolved. It is only compared, never opened.
#[cfg(unix)]
fn work_dir_bytes(repo: &Repository) -> Option<Vec<u8>> {
    use std::os::unix::ffi::OsStrExt;
    let path = std::fs::canonicalize(repo.work_dir()?).ok()?;
    Some(path.as_os_str().as_bytes().to_vec())
}

#[cfg(not(unix))]
fn work_dir_bytes(_: &Repository) -> Option<Vec<u8>> {
    None
}
