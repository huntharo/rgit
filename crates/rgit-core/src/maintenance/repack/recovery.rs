//! Stale transport pins are candidates until the published pack set has been
//! independently reopened and the original marker compared under lock.
use std::{
    collections::BTreeMap,
    io::Read,
    time::{SystemTime, UNIX_EPOCH},
};

use rgit_kernel::pack_keep::{MAX_NOTE, expired};

use super::{
    Anchor, BTreeSet, Error, Inputs, LockFile, Meta, PackInventory, ReadSession, RepackOptions,
    Storage, changed, check_file, failpoint, sibling, sync_dir, unlink_in,
};
use crate::{
    fsx::FsyncComponent,
    maintenance::{boxed, gc::prune_cutoff},
    pack_owner::confirmed_dead,
};

/// Bind retirement to the exact manifest and bitmap installed under the
/// publication locks, even when a swap precedes inventory verification.
#[derive(Default)]
pub(super) struct Publication(Vec<(Vec<u8>, Meta)>);

impl Publication {
    pub(super) fn publish(
        &mut self,
        pack: &Anchor,
        name: &[u8],
        lock: LockFile<'_>,
        track: bool,
        bitmap: bool,
    ) -> Result<(), Error> {
        let id = track.then(|| lock.held_id()).transpose()?;
        if bitmap {
            lock.publish_replacing_readonly()?;
        } else {
            lock.publish_synced()?;
        }
        if let Some(id) = id {
            let meta = pack
                .lstat(name)?
                .filter(|meta| meta.id == id)
                .ok_or_else(|| changed("published pack metadata"))?;
            self.0.push((name.to_vec(), meta));
        }
        Ok(())
    }

    pub(super) fn confirm(&self, pack: &Anchor) -> Result<(), Error> {
        for (name, meta) in &self.0 {
            check_file(pack, name, Some(*meta))?;
        }
        Ok(())
    }
}

struct Survivor<'a> {
    name: &'a [u8],
    index: Option<Meta>,
    data: Meta,
}

#[derive(Default)]
struct Coverage<'a> {
    packs: Vec<Survivor<'a>>,
    // Per source, one verified replacement for each OID, deduplicated by
    // pack. Unrelated pins do not multiply the cost of the two CAS checks.
    required: BTreeMap<Vec<u8>, BTreeSet<usize>>,
}

impl Coverage<'_> {
    fn confirm(&self, pack: &Anchor, index: &[u8]) -> Result<(), Error> {
        for &slot in &self.required[index] {
            let survivor = &self.packs[slot];
            check_file(pack, survivor.name, survivor.index)?;
            let path = sibling(survivor.name, b".pack");
            // APFS can release excess allocated blocks after publication.
            // Allocation is accounting only. Compare the verified pack's
            // identity, length, timestamps and every other generation field.
            let mut observed = pack.lstat(&path)?;
            if let Some(meta) = observed.as_mut() {
                meta.disk_bytes = survivor.data.disk_bytes;
            }
            if observed != Some(survivor.data) {
                return Err(changed(&String::from_utf8_lossy(&path)));
            }
        }
        Ok(())
    }
}

fn read_note(pack: &Anchor, name: &[u8], expected: Meta) -> Result<Vec<u8>, Error> {
    let (file, opened) = pack.open_read(name)?;
    if opened != expected {
        return Err(changed("pack pin identity"));
    }
    let mut note = Vec::new();
    file.take(MAX_NOTE as u64 + 1).read_to_end(&mut note)?;
    if note.len() as u64 != expected.len {
        return Err(changed("pack pin length"));
    }
    check_file(pack, name, Some(expected))?;
    Ok(note)
}

impl Inputs<'_> {
    pub(super) fn pinned(&self, index: &[u8]) -> bool {
        self.pack_files.contains_key(&sibling(index, b".keep")) && !self.stale.contains_key(index)
    }

    pub(in crate::maintenance) fn scan_keeps(
        &mut self,
        storage: &Storage<'_>,
        options: RepackOptions,
        excluded: impl Fn(&[u8]) -> bool,
    ) -> Result<(), Error> {
        if !options.delete || options.pack_kept_objects == Some(false) {
            return Ok(());
        }
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_err(boxed)?;
        let seconds = i64::try_from(now.as_secs()).map_err(boxed)?;
        let value = storage.repo.config_cow("gc.staleFetchKeepExpire");
        let cutoff = prune_cutoff(
            Some(value.as_deref().unwrap_or(b"1.day.ago")),
            seconds,
            now.subsec_nanos(),
        )?;
        if cutoff.is_none() || self.packs.is_empty() {
            return Ok(());
        }
        if cutoff > Some((seconds, now.subsec_nanos())) {
            return Err(Error::UnsupportedCapability(
                "gc.staleFetchKeepExpire must not be in the future",
            ));
        }
        let pack = storage.objects.sub(b"pack")?;
        for index in self.packs.keys() {
            let keep = sibling(index, b".keep");
            let Some(&meta) = self.pack_files.get(&keep) else {
                continue;
            };
            if excluded(index)
                || self.pack_files.contains_key(&sibling(index, b".mtimes"))
                || meta.len > MAX_NOTE as u64
                || !expired(meta.mtime, cutoff)
            {
                continue;
            }
            let note = read_note(&pack, &keep, meta)?;
            if confirmed_dead(&note) {
                self.stale.insert(index.clone(), note);
            }
        }
        Ok(())
    }

    /// Check the actual local packs, never loose objects, alternates or the
    /// union of old and new packs. Snapshot their generation around the scan
    /// so a later replacement invalidates this proof before the first unlink.
    fn coverage<'a>(
        &self,
        storage: &Storage<'_>,
        pack: &Anchor,
        final_packs: &'a PackInventory,
    ) -> Result<Coverage<'a>, Error> {
        let mut coverage = Coverage::default();
        for name in final_packs.keys() {
            let data = pack
                .lstat(&sibling(name, b".pack"))?
                .ok_or_else(|| changed("replacement pack"))?;
            let index = pack.lstat(name)?;
            // Only an originally MIDX-only survivor may lack a physical index.
            if index.is_none()
                && (!self.packs.contains_key(name)
                    || self.pack_files.contains_key(name)
                    || self.stale.contains_key(name))
            {
                return Err(changed("replacement pack index"));
            }
            coverage.packs.push(Survivor { name, index, data });
        }
        let visible = ReadSession::new(&storage.db).pack_inventory(true)?;
        let mut needed: BTreeMap<_, _> = self
            .stale
            .keys()
            .flat_map(|name| self.packs[name].keys().map(|&id| (id, None)))
            .collect();
        for (slot, (name, rows)) in final_packs.iter().enumerate() {
            if visible.get(name) != Some(rows) {
                return Err(changed("published pack inventory"));
            }
            for id in rows.keys() {
                if let Some(witness) = needed.get_mut(id) {
                    *witness = Some(slot);
                }
            }
        }
        for name in self.stale.keys() {
            let mut required = BTreeSet::new();
            for id in self.packs[name].keys() {
                let slot = needed[id].ok_or_else(|| changed("incomplete stale pack coverage"))?;
                required.insert(slot);
            }
            coverage.required.insert(name.clone(), required);
        }
        Ok(coverage)
    }

    pub(super) fn retire_packs(
        &self,
        storage: &Storage<'_>,
        pack: &Anchor,
        final_packs: &PackInventory,
        retire: Vec<&Vec<u8>>,
        include_cruft: bool,
        confirm: impl Fn() -> Result<(), Error>,
    ) -> Result<(), Error> {
        if retire.is_empty() && self.stale.is_empty() {
            return Ok(());
        }
        failpoint("maintenance.before-retire")?;
        confirm()?;
        storage.confirm_pack_dir(pack)?;
        let coverage = if self.stale.is_empty() {
            Coverage::default()
        } else {
            self.coverage(storage, pack, final_packs)?
        };
        let confirm_generation = |index: &[u8]| -> Result<(), Error> {
            confirm()?;
            storage.confirm_pack_dir(pack)?;
            coverage.confirm(pack, index)
        };
        // A content-identical output is itself a verified survivor. Remove
        // just its note. Otherwise retain both locks through index retirement.
        for (index, note) in &self.stale {
            let keep = sibling(index, b".keep");
            let index_lock = LockFile::acquire_at(pack, index, FsyncComponent::Pack)?;
            let keep_lock = LockFile::acquire_at(pack, &keep, FsyncComponent::PackMetadata)?;
            failpoint("maintenance.before-stale-keep-unlink")?;
            confirm_generation(index)?;
            let data = sibling(index, b".pack");
            check_file(pack, &data, self.pack_files.get(&data).copied())?;
            if !final_packs.contains_key(index) {
                check_file(pack, index, self.pack_files.get(index).copied())?;
            }
            if !confirmed_dead(note) {
                continue;
            }
            index_lock.confirm_ownership()?;
            keep_lock.confirm_ownership()?;
            if read_note(pack, &keep, self.pack_files[&keep])? != *note {
                return Err(changed("pack pin bytes"));
            }
            unlink_in(pack, b"pack", &keep)?;
            failpoint("maintenance.after-stale-keep-unlink")?;
            sync_dir(pack, b"pack", FsyncComponent::PackMetadata)?;
            if !final_packs.contains_key(index) {
                confirm_generation(index)?;
                keep_lock.confirm_ownership()?;
                self.retire_pack(pack, index, include_cruft, &index_lock)?;
            }
        }
        for name in retire {
            if !self.stale.contains_key(name) {
                confirm()?;
                let lock = LockFile::acquire_at(pack, name, FsyncComponent::Pack)?;
                self.retire_pack(pack, name, include_cruft, &lock)?;
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Repository, maintenance::test_git as git};

    #[test]
    fn verified_survivor_distinguishes_allocation_drift_from_replacement()
    -> Result<(), Box<dyn std::error::Error>> {
        let tmp = tempfile::tempdir()?;
        let root = tmp.path();
        git(root, &["init", "--bare", "-q"], "")?;
        let oid = git(root, &["hash-object", "-w", "--stdin"], "kept")?;
        let hash = git(root, &["pack-objects", "-q", "objects/pack/pack"], &oid)?;
        let name = format!("pack-{}.idx", hash.trim()).into_bytes();
        let repo = Repository::discover(root)?;
        let storage = Storage::open(&repo)?;
        let pack = storage.objects.sub(b"pack")?;
        let mut input = Inputs::read(&storage)?;
        input.stale.insert(name.clone(), vec![]);
        let mut coverage = input.coverage(&storage, &pack, &input.packs)?;
        coverage.confirm(&pack, &name)?;
        // Replay a deferred block release between verification and retirement.
        // Only the earlier physical allocation count is different.
        let snapshot = coverage.packs[0].data;
        coverage.packs[0].data.disk_bytes += 4096;
        coverage.confirm(&pack, &name)?;
        coverage.packs[0].data.mtime.0 -= 1;
        assert!(coverage.confirm(&pack, &name).is_err());
        coverage.packs[0].data = snapshot;
        let data = root.join(format!("objects/pack/pack-{}.pack", hash.trim()));
        let moved = root.join("old.pack");
        std::fs::rename(&data, &moved)?;
        assert!(coverage.confirm(&pack, &name).is_err());
        std::fs::copy(&moved, &data)?;
        assert!(coverage.confirm(&pack, &name).is_err());
        Ok(())
    }

    #[test]
    fn published_coverage_excludes_loose_and_retiring_copies()
    -> Result<(), Box<dyn std::error::Error>> {
        let tmp = tempfile::tempdir()?;
        let root = tmp.path();
        git(root, &["init", "--bare", "-q"], "")?;
        let first = git(root, &["hash-object", "-w", "--stdin"], "one")?;
        let second = git(root, &["hash-object", "-w", "--stdin"], "two")?;
        let pack_args = ["pack-objects", "-q", "objects/pack/pack"];
        let both = git(root, &pack_args, &format!("{first}{second}"))?;
        git(root, &pack_args, &first)?;
        let repo = Repository::discover(root)?;
        let storage = Storage::open(&repo)?;
        let pack = storage.objects.sub(b"pack")?;
        let mut input = Inputs::read(&storage)?;
        assert_eq!(input.loose.len(), 2);
        let candidate = format!("pack-{}.idx", both.trim()).into_bytes();
        input.stale.insert(candidate.clone(), vec![]);
        let mut survivors = input.packs.clone();
        input.coverage(&storage, &pack, &survivors)?;
        assert_eq!(survivors.remove(&candidate).ok_or("pack")?.len(), 2);
        assert_eq!(survivors.len(), 1);
        let err = input
            .coverage(&storage, &pack, &survivors)
            .err()
            .ok_or("accepted partial coverage")?;
        assert!(
            err.to_string().contains("incomplete stale pack coverage"),
            "{err}"
        );
        Ok(())
    }
}
