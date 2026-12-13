//! Replacement ref snapshots for logical reads. Pack and storage validation use raw readers.

use std::{cell::Cell, collections::BTreeMap};

use rgit_kernel::{oid::Oid, refname::validate_refname};

use crate::store::{self, Error};

const DEFAULT_BASE: &[u8] = b"refs/replace/";
pub(crate) const MAX_REPLACEMENTS: usize = 5;

thread_local! {
    static DISABLED: Cell<bool> = const { Cell::new(false) };
}

/// Run an operation against the original objects on this thread.
pub fn without_objects<T>(run: impl FnOnce() -> T) -> T {
    struct Restore(bool);

    impl Drop for Restore {
        fn drop(&mut self) {
            DISABLED.set(self.0);
        }
    }

    let _restore = Restore(DISABLED.replace(true));
    run()
}

pub(crate) fn base() -> Result<Vec<u8>, Error> {
    let base = crate::environment::var_os("GIT_REPLACE_REF_BASE").map_or_else(
        || DEFAULT_BASE.to_vec(),
        |base| base.as_encoded_bytes().to_vec(),
    );
    if !base.starts_with(b"refs/") || base == b"refs/" {
        return Err(Error::InvalidRef(base));
    }
    validate_refname(&[base.as_slice(), b"object"].concat())?;
    Ok(base)
}

pub(crate) fn snapshot(repo: &store::Repository, base: &[u8]) -> Result<BTreeMap<Oid, Oid>, Error> {
    // In files repos with no packed refs and no replacement directory, avoid
    // opening a ref view or scanning unrelated refs on each ODB construction.
    if !repo.format().reftable
        && let Some(directory) = base.strip_suffix(b"/")
        && repo.shared().lstat(directory)?.is_none()
        && repo.shared().lstat(b"packed-refs")?.is_none()
    {
        return Ok(BTreeMap::new());
    }
    let mut replacements = BTreeMap::new();
    for reference in repo.query_refs(|name| name.starts_with(base), false)? {
        let hex = &reference.name[base.len()..];
        let Ok(original) = Oid::from_hex(hex) else {
            continue;
        };
        if original.kind() == repo.format().hash
            && replacements.insert(original, reference.oid).is_some()
        {
            return Err(Error::Malformed("duplicate replacement ref"));
        }
    }
    Ok(replacements)
}

pub(crate) fn for_reads(repo: &store::Repository) -> Result<BTreeMap<Oid, Oid>, Error> {
    if DISABLED.get()
        || crate::environment::var_os("GIT_NO_REPLACE_OBJECTS").is_some()
        || repo.config().boolean(b"core", b"usereplacerefs")? == Some(false)
    {
        return Ok(BTreeMap::new());
    }
    snapshot(repo, &base()?)
}

pub(crate) fn resolve(replacements: &BTreeMap<Oid, Oid>, mut id: Oid) -> Result<Oid, Error> {
    let mut visited = [None; MAX_REPLACEMENTS];
    for slot in 0..=MAX_REPLACEMENTS {
        let Some(&next) = replacements.get(&id) else {
            return Ok(id);
        };
        if visited[..slot].contains(&Some(id)) {
            return Err(Error::ReplacementCycle);
        }
        if slot == MAX_REPLACEMENTS {
            return Err(Error::Limit("object replacement depth"));
        }
        visited[slot] = Some(id);
        id = next;
    }
    Err(Error::Limit("object replacement depth"))
}
