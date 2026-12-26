//! Stale transport pins are candidates until the published pack set has been
//! independently reopened and the original marker compared under lock.
use std::{
    io::Read,
    time::{SystemTime, UNIX_EPOCH},
};

use rgit_kernel::pack_keep::{MAX_NOTE, expired};

use super::{
    Anchor, BTreeSet, Error, Inputs, LockFile, MIDX, Meta, PackInventory, ReadSession,
    RepackOptions, Storage, changed, check_file, failpoint, sibling, sync_dir, unlink_in,
};
use crate::{
    fsx::FsyncComponent,
    maintenance::{boxed, gc::prune_cutoff},
    pack_owner::confirmed_dead,
};

type PublishedFiles = Vec<(Vec<u8>, Option<Meta>)>;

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
    fn coverage(
        &self,
        storage: &Storage<'_>,
        pack: &Anchor,
        final_packs: &PackInventory,
    ) -> Result<PublishedFiles, Error> {
        let mut generation = Vec::new();
        for name in final_packs.keys() {
            let data = sibling(name, b".pack");
            let meta = pack
                .lstat(&data)?
                .ok_or_else(|| changed("replacement pack"))?;
            generation.push((data, Some(meta)));
            // A retained pack may have an index reconstructed from the MIDX.
            generation.push((name.clone(), pack.lstat(name)?));
        }
        generation.push((MIDX.to_vec(), pack.lstat(MIDX)?));
        let visible = ReadSession::new(&storage.db).pack_inventory(true)?;
        let mut needed: BTreeSet<_> = self
            .stale
            .keys()
            .flat_map(|name| self.packs[name].keys().copied())
            .collect();
        for (name, rows) in final_packs {
            if visible.get(name) != Some(rows) {
                return Err(changed("published pack inventory"));
            }
            for id in rows.keys() {
                needed.remove(id);
            }
        }
        if !needed.is_empty() {
            return Err(changed("incomplete stale pack coverage"));
        }
        Ok(generation)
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
        let generation = if self.stale.is_empty() {
            Vec::new()
        } else {
            self.coverage(storage, pack, final_packs)?
        };
        let confirm_generation = || -> Result<(), Error> {
            confirm()?;
            if storage.objects.sub(b"pack")?.id()? != pack.id()? {
                return Err(changed("pack directory"));
            }
            for (name, meta) in &generation {
                check_file(pack, name, *meta)?;
            }
            Ok(())
        };
        // A content-identical output is itself a verified survivor. Remove
        // just its note. Otherwise retain both locks through index retirement.
        for (index, note) in &self.stale {
            let keep = sibling(index, b".keep");
            let index_lock = LockFile::acquire_at(pack, index, FsyncComponent::Pack)?;
            let keep_lock = LockFile::acquire_at(pack, &keep, FsyncComponent::PackMetadata)?;
            failpoint("maintenance.before-stale-keep-unlink")?;
            confirm_generation()?;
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
                confirm_generation()?;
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
