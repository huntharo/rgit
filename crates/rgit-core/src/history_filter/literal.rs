//! Literal, selection-only pickaxe over an unbounded range. Keep the walk
//! and output in their original order. Workers own independent pack cursors
//! and return only positions, never a batch of inflated objects.

use super::*;

#[derive(Clone, Copy)]
struct Pair {
    pos: u32,
    before: Option<ObjectId>,
    after: ObjectId,
}

struct Search<'a> {
    needle: &'a [u8],
    renames: bool,
}

impl Search<'_> {
    fn matching(
        &self,
        changes: &mut TreeChanges,
        pickaxe: &mut Pickaxe,
        pairs: &[Pair],
    ) -> Result<Vec<u32>, Error> {
        debug_assert!(!self.needle.is_empty());
        let mut matches = Vec::new();
        for &Pair { pos, before, after } in pairs {
            if before == Some(after) {
                continue;
            }
            let mut diff = changes.between(before, after, &[])?;
            // Rename pairing can cancel an addition/deletion match, but
            // cannot produce a match if every unpaired count was zero.
            // Modifications are never paired with another path.
            let mut candidate = false;
            let mut definite = false;
            let mut removed = false;
            let mut added = false;
            for row in diff.values() {
                removed |= row.after.is_none();
                added |= row.before.is_none();
                if pickaxe.matches(
                    &mut changes.objects,
                    row.before.as_ref(),
                    row.after.as_ref(),
                )? {
                    candidate = true;
                    definite |= row.before.is_some() && row.after.is_some();
                }
            }
            if !candidate {
                continue;
            }
            if self.renames && !definite && removed && added {
                for (path, rename) in changes.renames(&diff)? {
                    let old = diff.remove(&rename.from).and_then(|r| r.before);
                    if let Some(row) = diff.get_mut(&path) {
                        row.before = old;
                    }
                }
                candidate = false;
                for row in diff.values() {
                    if pickaxe.matches(
                        &mut changes.objects,
                        row.before.as_ref(),
                        row.after.as_ref(),
                    )? {
                        candidate = true;
                        break;
                    }
                }
            }
            if candidate {
                matches.push(pos);
            }
        }
        Ok(matches)
    }

    fn batch(
        &self,
        changes: &mut TreeChanges,
        pickaxe: &mut Pickaxe,
        pairs: &[Pair],
        out: &mut Vec<u32>,
    ) -> Result<(), Error> {
        #[cfg(unix)]
        if pairs.len() >= 512 && self.needle.len() <= 1024 * 1024 {
            let lanes = std::thread::available_parallelism().map_or(1, |n| n.get().min(4));
            let width = pairs.len().div_ceil(lanes);
            // Fork only an already-open local catalog, without promisors,
            // replacements or alternates. Unassigned work stays on this thread.
            return std::thread::scope(|scope| {
                let mut remaining = pairs;
                let mut tasks = Vec::new();
                while remaining.len() > width {
                    let Some(reader) = changes.objects.history_reader() else {
                        break;
                    };
                    let (head, tail) = remaining.split_at(remaining.len() - width);
                    let io = crate::fsx::current_io_scope();
                    let Ok(job) = std::thread::Builder::new().spawn_scoped(scope, move || {
                        let _scope = crate::fsx::enter_io_scope(io);
                        self.matching(
                            &mut TreeChanges::with_reader(reader),
                            &mut Pickaxe::new(self.needle, false)?,
                            tail,
                        )
                    }) else {
                        break;
                    };
                    tasks.push(job);
                    remaining = head;
                }
                out.extend(self.matching(changes, pickaxe, remaining)?);
                for task in tasks.into_iter().rev() {
                    out.extend(task.join().map_err(|_| store_corrupt("pickaxe worker"))??);
                }
                Ok(())
            });
        }
        out.extend(self.matching(changes, pickaxe, pairs)?);
        Ok(())
    }
}

/// The caller replays the matching positions through normal commit checks
/// and formatting. A bounded or path-sensitive walk retains lazy selection.
pub(super) fn select(
    walker: &mut Walker<'_>,
    options: &HistoryOptions<'_>,
    pickaxe: &mut Pickaxe,
    needle: &[u8],
) -> Result<Vec<u32>, Error> {
    let search = Search {
        needle,
        renames: options.similarity.history_renames.unwrap_or(true),
    };
    let mut out = Vec::new();
    let mut batch = Vec::new();
    let mut size = 64;
    while let Some(pos) = walker.next()? {
        let parents = walker.graph.parents(pos);
        if parents.len() <= 1 {
            let before = parents.first().map(|&p| walker.graph.tree(p)).transpose()?;
            let after = walker.graph.tree(pos)?;
            if before != Some(after) {
                batch.push(Pair { pos, before, after });
            }
        }
        let parents = parents.to_vec();
        walker.advance(pos, &parents)?;
        if batch.len() == size {
            search.batch(&mut walker.changes, pickaxe, &batch, &mut out)?;
            batch.clear();
            size = 4096;
        }
    }
    search.batch(&mut walker.changes, pickaxe, &batch, &mut out)?;
    out.reverse();
    Ok(out)
}

#[test]
fn repeated_literal_pairs_scan_distinct_blobs_once_and_cancel_renames() -> Result<(), Error> {
    let dir = tempfile::tempdir()?;
    let repo = crate::write::init(dir.path(), &crate::write::InitOptions::default())?;
    let a = repo.write_blob(b"needle\n")?;
    let b = repo.write_blob(b"none\n")?;
    let tree = |name: &str, id| {
        repo.mktree(
            format!("100644 blob {id}\t{name}\n").as_bytes(),
            false,
            false,
        )
    };
    let old = tree("old", a)?;
    let new = tree("new", a)?;
    let changed = tree("new", b)?;
    for n in [10, 100, 1000] {
        let mut changes = TreeChanges::new(&repo)?;
        let mut pickaxe = Pickaxe::new(b"needle", false)?;
        let pairs = (0..n)
            .map(|pos| Pair {
                pos,
                before: Some(old),
                after: [old, new, changed][pos as usize % 3],
            })
            .collect::<Vec<_>>();
        let search = Search {
            needle: b"needle",
            renames: true,
        };
        let mut matches = Vec::new();
        search.batch(&mut changes, &mut pickaxe, &pairs, &mut matches)?;
        assert!(matches.into_iter().eq((2..n).step_by(3)));
        assert_eq!(pickaxe.scanned, 12);
        assert_eq!(
            changes.tree_rows,
            2 * (n as usize - (n as usize).div_ceil(3))
        );
    }
    Ok(())
}
