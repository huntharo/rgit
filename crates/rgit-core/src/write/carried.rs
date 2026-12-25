//! A cheap proof that a finished checkout carried no local changes.
//!
//! `checkout` and `switch` list what they carried over, which takes a full
//! status. Usually there is nothing to list, and the index about to be
//! published already says so: it equals the new HEAD, and each row's stat
//! data describes the file on disk. Anything less certain is left to status,
//! so a wrong "no" costs time and never changes the output.

use std::collections::BTreeSet;
use std::time::SystemTime;

use crate::store::index::{Decoded, EntryRef, IndexView};
use crate::{Error, Repository};

/// Whether every row of `image`, an index written at `modified`, is proven
/// to describe its unmodified file. `false` means "not proven", not
/// "modified". The caller knows that `image` equals the new HEAD.
pub(super) fn proven_clean(
    repo: &super::LocalRepository,
    image: Vec<u8>,
    modified: SystemTime,
) -> Result<bool, Error> {
    let repo_view = Repository {
        inner: repo.store.clone(),
    };
    repo_view.inspection_execution_policy()?;
    let Decoded::View(index) = IndexView::decode_unchecked(image, repo.hash(), modified)? else {
        return Ok(false);
    };
    if !index.fully_staged() || index.extension(b"link").is_some() {
        return Ok(false);
    }
    repo_view.rows_match_files(repo.workdir()?, &repo.git, &index)
}

impl Repository {
    fn rows_match_files(
        &self,
        wt: &crate::fsx::Anchor,
        git: &crate::fsx::Anchor,
        index: &IndexView,
    ) -> Result<bool, Error> {
        let Ok(modified) = index.modified().duration_since(std::time::UNIX_EPOCH) else {
            return Ok(false);
        };
        let modified = (modified.as_secs(), modified.subsec_nanos());
        // Both clocks need subsecond precision. A file written in the same
        // tick as the index may have changed after its row was recorded.
        let plausible = |row: &EntryRef<'_>| {
            matches!(row.mode, 0o100644 | 0o100755 | 0o120000)
                && !row.assume_valid
                && !row.skip_worktree
                && row.stat.mtime.nsecs != 0
                && modified.1 != 0
                && (u64::from(row.stat.mtime.secs), row.stat.mtime.nsecs) < modified
        };
        if !index.iter().all(|row| plausible(&row)) {
            return Ok(false);
        }
        #[cfg(target_os = "macos")]
        let mut apfs = matches!(wt.is_apfs(), Ok(true)).then(|| {
            // ADR-0010: a live shared mapping can change bytes without
            // touching any stat field, so a match needs a write generation.
            let mut apfs = crate::status::apfs::Inspection::new(self, wt, git, index.modified());
            let parents: BTreeSet<_> = index.iter().map(|row| parent(row.path)).collect();
            apfs.preload(parents.into_iter(), workers(index.len()));
            apfs
        });
        #[cfg(not(target_os = "macos"))]
        let _ = (git, BTreeSet::<()>::new());
        #[cfg(target_os = "macos")]
        if let Some(apfs) = &mut apfs {
            for row in index.iter() {
                let matches = if row.mode == 0o120000 {
                    describes(wt, &row)?
                } else {
                    apfs.exact_match(&row)
                };
                if !matches {
                    return Ok(false);
                }
            }
            return Ok(true);
        }
        let lanes = workers(index.len());
        let width = index.len().div_ceil(lanes).max(1);
        std::thread::scope(|scope| {
            let lane = |start: usize| -> Result<bool, Error> {
                (start..index.len().min(start + width)).try_fold(true, |clean, position| {
                    Ok(clean
                        && match index.get(position) {
                            Some(row) => describes(wt, &row)?,
                            None => false,
                        })
                })
            };
            let mut spawned = Vec::new();
            for start in (width..index.len()).step_by(width) {
                spawned.push(std::thread::Builder::new().spawn_scoped(scope, move || lane(start))?);
            }
            let mut clean = lane(0)?;
            for worker in spawned {
                clean &= worker
                    .join()
                    .map_err(|_| Error::UnsupportedCapability("stat worker panicked"))??;
            }
            Ok(clean)
        })
    }
}

fn workers(rows: usize) -> usize {
    std::thread::available_parallelism()
        .map_or(1, |n| n.get().min(8))
        .min(rows / 512)
        .max(1)
}

#[cfg(target_os = "macos")]
fn parent(path: &[u8]) -> &[u8] {
    path.iter()
        .rposition(|&byte| byte == b'/')
        .map_or(&[], |end| &path[..end])
}

fn describes(wt: &crate::fsx::Anchor, row: &EntryRef<'_>) -> Result<bool, Error> {
    use crate::fsx::Kind;
    Ok(wt.lstat(row.path)?.is_some_and(|meta| {
        let kind = match meta.kind {
            Kind::File { executable } => row.mode == if executable { 0o100755 } else { 0o100644 },
            Kind::Symlink => row.mode == 0o120000,
            Kind::Dir | Kind::Other => false,
        };
        // Without file modes the executable bit is synthesized. That and
        // every other difference is for status to judge.
        kind && super::index::stat_of_meta(&meta) == row.stat
    }))
}
