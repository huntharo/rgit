//! Static advertisements for clients that read a repository over dumb HTTP.
use super::{Error, TransportRepository, quarantine};
use crate::{
    Repository,
    store::{self, odb::ReadSession},
    write::{self, LockFile},
};
use std::io::Write;

/// Format the static `info/refs` listing used by `update-server-info` and
/// dumb-HTTP `GET /<repo>/info/refs`.
pub(super) fn format_info_refs(repo: &Repository) -> Result<Vec<u8>, Error> {
    let db = repo.inner.local_object_database()?;
    let mut reader = ReadSession::new(&db);
    let mut refs = Vec::new();
    for reference in repo.inner.reference_names_and_ids()? {
        let (peeled, _) = reader.peel(reference.oid, None)?;
        for (oid, suffix) in [(reference.oid, b"".as_slice()), (peeled, b"^{}")] {
            if !suffix.is_empty() && peeled == reference.oid {
                continue;
            }
            write!(refs, "{}\t", crate::ObjectId::from(oid))?;
            refs.extend_from_slice(&reference.name);
            refs.extend_from_slice(suffix);
            refs.push(b'\n');
        }
    }
    Ok(refs)
}

pub fn update_server_info(repository: &TransportRepository, force: bool) -> Result<(), Error> {
    let repo = &repository.0;
    let _fsync = repo.enter_fsync_policy()?;
    let common = repo.inner.shared();
    let objects = quarantine::preflight(repo)?;
    // Take the preimages before computing the advertisements. Compare
    // again while locked so an older snapshot cannot undo another refresh.
    let refs_path = b"info/refs".as_slice();
    let packs_path = b"objects/info/packs".as_slice();
    let read = |name: &[u8]| store::read_optional(common, name, 64 * 1024 * 1024);
    let before = [read(refs_path)?, read(packs_path)?];
    let refs = format_info_refs(repo)?;
    let db = repo.inner.local_object_database()?;
    let mut reader = ReadSession::new(&db);
    let mut packs = Vec::new();
    for name in reader.pack_inventory(false)?.keys() {
        let stem = name
            .strip_suffix(b".idx")
            .ok_or(Error::Protocol("invalid pack index name"))?;
        packs.extend_from_slice(b"P ");
        packs.extend_from_slice(stem);
        packs.extend_from_slice(b".pack\n");
    }
    packs.push(b'\n');
    common.mkdir(b"info")?;
    objects.mkdir(b"info")?;
    let files = [(refs_path, refs), (packs_path, packs)];
    let mut staged = Vec::new();
    for ((name, bytes), expected) in files.iter().zip(before) {
        let mut lock =
            LockFile::acquire_at(common, name, crate::fsx::FsyncComponent::DerivedMetadata)?;
        if read(name)? != expected {
            return Err(Error::Protocol("server information changed before locking"));
        }
        if !force && expected.as_deref() == Some(bytes.as_slice()) {
            continue;
        }
        lock.write_all(bytes)?;
        lock.sync_content()?;
        staged.push(lock);
    }
    write::failpoint("transport.server-info-before-rename")?;
    for lock in staged {
        lock.publish_synced()?;
        write::failpoint("transport.server-info-published")?;
    }
    Ok(())
}
