//! A bounded hint for running verified maintenance, never a cleanliness proof.
use super::*;
use rgit_kernel::index::Entry;

const SLOTS: usize = 50;
const MIN_PRIVATE: usize = 5;

fn positions(len: usize) -> impl Iterator<Item = usize> {
    let count = len.min(SLOTS);
    (0..count).map(move |slot| {
        // Include both endpoints. Widen before multiplying even on 32-bit hosts.
        ((slot as u128 * (len - 1) as u128) / count.saturating_sub(1).max(1) as u128) as usize
    })
}

impl Donors {
    pub(in crate::write) fn has_donor(&self) -> bool {
        self.search.borrow_mut().donor(0, self.hash).is_some()
    }

    pub(in crate::write) fn sampled_repair<'a>(
        &self,
        repo: &LocalRepository,
        len: usize,
        entry_at: impl Fn(usize) -> Entry<'a>,
    ) -> Result<(), Error> {
        if len < MIN_PRIVATE || self.clone_supported.get() == Some(&false) || !self.has_donor() {
            return Ok(());
        }
        let wt = repo.workdir()?;
        let mut private = 0;
        for position in positions(len) {
            #[cfg(all(feature = "failpoints", debug_assertions))]
            crate::fsx::observe_io("cow-sample", position);
            let entry = entry_at(position);
            let mode = entry.stat[6];
            if entry.stage != 0
                || entry.assume_valid
                || entry.skip_worktree
                || entry.intent_to_add
                || !matches!(mode, 0o100644 | 0o100755)
            {
                continue;
            }
            let Ok((file, meta)) = wt.open_read(entry.path) else {
                continue;
            };
            if meta.len == 0
                || meta.id.volume != self.search.borrow().volume
                || meta.kind
                    != (Kind::File {
                        executable: mode == 0o100755,
                    })
            {
                continue;
            }
            let mut distinct = false;
            let leaf = Leaf {
                mode,
                oid: entry.oid,
            };
            let shared = self.find(entry.path, leaf, meta.len, |_, donor| {
                if meta.id == donor.meta.id {
                    return Ok(Some(()));
                }
                // Unavailable extent information cannot count as private.
                // A fresh pair of ledger records may still prove sharing.
                match crate::fsx::shares_blocks(&file, &donor.file, meta.len) {
                    Ok(Some(true)) => return Ok(Some(())),
                    Ok(Some(false)) => distinct = true,
                    Ok(None) | Err(_) => {}
                }
                let records = self
                    .ledger
                    .get_or_init(|| ledger::load(&self.common).unwrap_or_default());
                let lineage = |m: &Meta| {
                    records
                        .get(&ledger::key(m.id))
                        .filter(|r| r.fresh(m))
                        .map(|r| r.lineage)
                };
                Ok(lineage(&meta)
                    .is_some_and(|id| Some(id) == lineage(&donor.meta))
                    .then_some(()))
            })?;
            if shared.is_some() {
                return Ok(());
            }
            // A cold or stale stat row cannot vote for repair. Still check
            // sharing above: a recent exchange changes inode and ctime.
            let [cs, cn, ms, mn, dev, ino, _, _, _, size] = entry.stat;
            if distinct
                && u64::from(size) == meta.len
                && (cs, cn) == (meta.ctime.0 as u32, meta.ctime.1)
                && (ms, mn) == (meta.mtime.0 as u32, meta.mtime.1)
                && dev == meta.id.volume as u32
                && ino == meta.id.index as u32
            {
                private += 1;
            }
        }
        if private >= MIN_PRIVATE {
            super::super::failpoint("cow.before-repair")?;
            repo.reshare_checkout(self)?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn even_sample_includes_both_ends_without_duplicates() {
        for len in (0..=500).chain([usize::MAX]) {
            let sample: Vec<_> = positions(len).collect();
            assert_eq!(sample.len(), len.min(50));
            if len == 0 {
                continue;
            }
            assert_eq!(sample[0], 0);
            assert_eq!(sample.last(), Some(&(len - 1)));
            let gaps = (len - 1).clamp(1, 49);
            for (slot, pair) in sample.windows(2).enumerate() {
                assert!(pair[0] < pair[1]);
                let error = (slot + 1) as u128 * (len - 1) as u128 - pair[1] as u128 * gaps as u128;
                assert!(error < gaps as u128);
            }
        }
    }
}
