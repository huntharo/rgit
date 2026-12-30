//! Git stat data, precise filesystem monitor replies and the untracked cache.

use std::collections::{BTreeSet, HashSet};

use super::stat_cache::{DirCache, StatPolicy};
use super::untracked_cache::{self, TrackedDirs, fold_key};
use super::{UntrackedMode, WalkEntry, classify_untracked, join, untracked_key, walk_into};
use crate::diff::WorktreeRead;
use crate::fsmonitor::Dirty;
use crate::fsx::{Anchor, Kind};
use crate::store::bitmap::ewah::Bits;
use crate::store::index::{EntryRef, IndexView};
use crate::{Error, ObjectId, ObjectKind, Repository};

/// Monitor-valid index rows and the paths the monitor reports as changed.
struct MonitorTrust {
    dirty_entries: Bits,
}

pub(crate) struct Trust {
    pub(super) policy: StatPolicy,
    monitor: Option<MonitorTrust>,
    /// Folded paths from a precise monitor reply.
    reported: Option<HashSet<Vec<u8>>>,
    ignorecase: bool,
    trust_ctime: bool,
}

impl Trust {
    pub(crate) fn new(
        repo: &Repository,
        index: &IndexView,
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
            .and(index.fsmonitor())
            .and_then(|token| token.dirty_entries(index.len()))
            .map(|dirty_entries| MonitorTrust { dirty_entries });
        Ok(Self {
            policy: StatPolicy::read(repo, index.modified())?,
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
        if reported.is_empty() {
            return false;
        }
        let key = fold_key(path, self.ignorecase);
        reported.contains(key.as_ref())
            || key
                .iter()
                .enumerate()
                .any(|(offset, &byte)| byte == b'/' && reported.contains(&key[..offset]))
    }

    /// Whether the monitor proves row `position` unchanged: its index flag
    /// is valid and no reported path covers it. The caller has checked that
    /// the row is a plain stage-zero row without opt-out flags.
    pub(crate) fn monitor_clean(&self, position: usize, path: &[u8]) -> bool {
        self.monitor
            .as_ref()
            .is_some_and(|monitor| !monitor.dirty_entries.has(position))
            && !self.reported(path)
    }

    /// Whether row `position` is unchanged without reading its content:
    /// monitor-valid and unreported, or its stat data still matches.
    pub(crate) fn unchanged(
        &self,
        position: usize,
        entry: &EntryRef<'_>,
        dirs: &mut DirCache,
    ) -> bool {
        // These rows never read the worktree; the ordinary path reports them.
        if entry.assume_valid || entry.skip_worktree || entry.intent_to_add {
            return false;
        }
        if let Some(monitor) = &self.monitor
            && !monitor.dirty_entries.has(position)
            && !self.reported(entry.path)
        {
            return true;
        }
        self.policy.candidate(entry)
            && matches!(dirs.lstat(entry.path), Ok(Some(meta)) if self.policy.unchanged(entry, &meta))
    }

    /// Same as [`Self::unchanged`], reusing an already-fetched anchored `Meta`
    /// from an open directory handle (avoids re-opening parent directories).
    #[cfg(target_os = "linux")]
    pub(crate) fn unchanged_meta(
        &self,
        position: usize,
        entry: &EntryRef<'_>,
        meta: &crate::fsx::Meta,
    ) -> bool {
        if entry.assume_valid || entry.skip_worktree || entry.intent_to_add {
            return false;
        }
        if let Some(monitor) = &self.monitor
            && !monitor.dirty_entries.has(position)
            && !self.reported(entry.path)
        {
            return true;
        }
        self.policy.candidate(entry) && self.policy.unchanged(entry, meta)
    }

    /// Normal-mode untracked paths reconstructed from the untracked cache,
    /// or `None` when the cache cannot be proven current.
    pub(crate) fn untracked_from_cache(
        &self,
        repo: &Repository,
        wt: &Anchor,
        common: &Anchor,
        index: &IndexView,
        prepared: Option<(bool, Option<&untracked_cache::Prepared<'_>>)>,
        worktree: &mut WorktreeRead,
    ) -> Result<Option<BTreeSet<Vec<u8>>>, Error> {
        // C Git discards the cache when it is explicitly disabled. The
        // setting also accepts `keep`, so it is not parsed as a boolean.
        if repo.config_cow("core.untrackedcache").is_some_and(|value| {
            [&b"false"[..], b"no", b"off", b"0"]
                .iter()
                .any(|spelling| value.eq_ignore_ascii_case(spelling))
        }) {
            return Ok(None);
        }
        // Reuse the preparation made while the index was read when it
        // folded paths the same way.
        let fresh;
        let prepared = match prepared {
            Some((ignorecase, prepared)) if ignorecase == self.ignorecase => prepared,
            _ => {
                fresh = untracked_cache::prepare(index, repo.object_hash(), self.ignorecase);
                fresh.as_ref()
            }
        };
        let Some(prepared) = prepared else {
            return Ok(None);
        };
        let (cache, tracked, owner) = (&prepared.cache, &prepared.tracked, &prepared.owner);
        let Some(work_dir) = work_dir_bytes(repo) else {
            return Ok(None);
        };
        let info = crate::write::read_info_metadata(common)?.0;
        if !cache.applies(&work_dir) || !recorded(repo, cache.info_exclude, info.as_deref())? {
            return Ok(None);
        }
        let mut dirty = match &self.reported {
            Some(reported) => {
                match untracked_cache::monitor_dirty(reported.iter().map(Vec::as_slice), false) {
                    Some(dirty) => dirty,
                    None => return Ok(None),
                }
            }
            None => BTreeSet::new(),
        };
        // Directories whose recorded listing is stale, and their owners.
        let mut stale = Vec::new();
        if self.reported.is_some() {
            for (position, dir) in cache.dirs.iter().enumerate() {
                if !dir.valid {
                    stale.extend([owner.get(position).copied().unwrap_or(0), position]);
                }
            }
        } else {
            let mut dirs = DirCache::new(wt);
            cache.try_each_path(|position, dir, path| {
                let current = dir.valid && {
                    let meta = if path.is_empty() {
                        wt.meta().map(Some)
                    } else {
                        dirs.lstat(path)
                    };
                    matches!(
                        (meta, cache.stat(position)),
                        (Ok(Some(meta)), Some(stat))
                            if meta.kind == Kind::Dir && stat.matches(&meta, self.trust_ctime)
                    )
                };
                if !current {
                    stale.extend([owner.get(position).copied().unwrap_or(0), position]);
                }
                Ok::<(), Error>(())
            })?;
        }
        let mut path = Vec::new();
        for position in stale {
            cache.path_into(position, &mut path);
            dirty.insert(fold_key(&path, self.ignorecase).into_owned());
        }
        // Folded paths are needed only when something is dirty.
        let mut is_dirty = vec![
            false;
            if dirty.is_empty() {
                0
            } else {
                cache.dirs.len()
            }
        ];
        if !is_dirty.is_empty() {
            cache
                .try_each_path(|position, _, path| {
                    if let Some(flag) = is_dirty.get_mut(position) {
                        *flag = dirty.contains(fold_key(path, self.ignorecase).as_ref());
                    }
                    Ok::<(), ()>(())
                })
                .ok();
        }
        let dirty_at = |position: usize| is_dirty.get(position).copied().unwrap_or(false);
        // Ignore rules inherit downward, so a changed `.gitignore` anywhere
        // invalidates more than its own directory's list. `Err(None)` means
        // the cache cannot be trusted.
        let checked = cache.try_each_path(|position, dir, path| {
            let ignore_id = cache.ignore_id(position);
            let needs_check = ignore_id.is_some() && self.reported.is_none()
                || !dir.check_only && dirty_at(position);
            if needs_check
                && !self
                    .ignore_recorded(repo, worktree, path, ignore_id)
                    .map_err(Some)?
            {
                return Err(None);
            }
            Ok(())
        });
        let mut untracked = BTreeSet::new();
        let collected = checked.and_then(|()| {
            cache.try_each_path(|position, dir, path| {
                if dir.check_only {
                    return Ok(());
                }
                if dirty_at(position) {
                    match self
                        .rescan(wt, index, tracked, worktree, path)
                        .map_err(Some)?
                    {
                        Some(found) => untracked.extend(found),
                        None => return Err(None),
                    }
                } else {
                    untracked.extend(dir.untracked().map(|name| join(path, name)));
                }
                Ok(())
            })
        });
        match collected {
            Ok(()) => Ok(Some(untracked)),
            Err(None) => Ok(None),
            Err(Some(error)) => Err(error),
        }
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
        index: &IndexView,
        tracked: &TrackedDirs<'_>,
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
        for (offset, &byte) in directory
            .iter()
            .enumerate()
            .chain([(directory.len(), &b'/')])
        {
            if byte == b'/' && offset != 0 && worktree.is_ignored(&directory[..offset], true)? {
                return Ok(Some(BTreeSet::new()));
            }
        }
        let fold = |path: &[u8]| untracked_key(path, self.ignorecase).into_owned();
        let mut walk: Vec<WalkEntry> = Vec::new();
        walk_into(
            wt,
            handle,
            directory,
            &mut walk,
            super::Walk::Status(worktree, super::IgnoredMode::No),
            &|child, kind| kind == Kind::Dir && tracked.contains(&fold(child)),
        )?;
        // Entries directly in `directory`; nothing below an untracked
        // subdirectory is indexed (it would make that directory tracked).
        let prefix = fold(directory);
        let direct: HashSet<Vec<u8>> = (0..index.len())
            .map(|position| index.path(position))
            .filter(|path| {
                // Compare folded bytes without folding every index path.
                let rest = if prefix.is_empty() {
                    Some(*path)
                } else {
                    path.get(..prefix.len())
                        .filter(|head| {
                            head.iter()
                                .zip(&prefix)
                                .all(|(&a, &b)| fold_byte(a, self.ignorecase) == b)
                        })
                        .and_then(|_| path[prefix.len()..].strip_prefix(b"/"))
                };
                rest.is_some_and(|rest| !rest.contains(&b'/'))
            })
            .map(fold)
            .collect();
        let (found, _) = classify_untracked(
            UntrackedMode::Normal,
            false,
            &walk,
            self.ignorecase,
            false,
            |key| direct.contains(key),
            |below| tracked.contains(below.strip_suffix(b"/").unwrap_or(below)),
            |path, is_dir| worktree.ignored_child(path, is_dir),
        )?;
        Ok(Some(found))
    }
}

fn fold_byte(byte: u8, ignorecase: bool) -> u8 {
    if ignorecase {
        rgit_kernel::path::fold_ascii(byte)
    } else {
        byte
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
