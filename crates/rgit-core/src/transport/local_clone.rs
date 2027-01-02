//! Transfer a complete, physical object store into an unpublished clone.

use std::{collections::BTreeMap, io, sync::Mutex};

use crate::{
    ObjectId, Repository,
    fsx::{Anchor, Kind},
    store::{loose, odb::ReadSession, pack::check_pack_trailer},
    write::failpoint,
};

use super::{
    Cancellation, Error,
    quarantine::{Validation, links, validate_with_links},
    shallow,
};

pub(super) fn transfer(
    source: &Repository,
    destination: &Repository,
    root: &Anchor,
    hardlinks: bool,
    validation: Validation<'_, '_>,
    cancel: &Cancellation,
) -> Result<bool, Error> {
    let hash = destination.object_hash();
    if source.object_hash() != hash
        || super::promisor::configured(&source.inner)
        || !shallow::read(source, source.inner.shared())?.is_empty()
        || source.inner.local_object_database()?.alternate_count() != 0
    {
        return Ok(false);
    }

    let objects = source.inner.shared().sub(b"objects")?;
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    let hardlinks = hardlinks && objects.owned_by(crate::fsx::current_owner()?)?;
    #[cfg(windows)]
    let hardlinks = hardlinks && objects.owned_by_current_user()?;
    let mut pairs = BTreeMap::new();
    let pack = objects
        .lstat(b"pack")?
        .map(|_| objects.sub(b"pack"))
        .transpose()?;
    if let Some(pack) = &pack {
        for (name, kind) in pack.read_dir(b"")? {
            let Some(stem) = name.strip_prefix(b"pack-") else {
                continue;
            };
            let (spelling, index) = if let Some(hex) = stem.strip_suffix(b".idx") {
                (hex, true)
            } else if let Some(hex) = stem.strip_suffix(b".pack") {
                (hex, false)
            } else {
                continue;
            };
            let id = ObjectId::from_hex(spelling)?;
            if id.kind() != hash || !hex(spelling) || !matches!(kind, Kind::File { .. }) {
                return Err(Error::Protocol("invalid local pack or index"));
            }
            let pair = pairs.entry(id).or_insert_with(|| [Vec::new(), Vec::new()]);
            pair[usize::from(index)] = name;
            if pairs.len() > crate::store::odb::PACK_LIMIT {
                return Err(Error::Protocol("local pack count exceeds limit"));
            }
        }
        // The ordinary transport can read MIDX-only packs. An index with a
        // missing pack is an error even if a different pack has the object.
        for [pack, index] in pairs.values() {
            if pack.is_empty() {
                return Err(Error::Protocol("local pack index lacks a pack"));
            }
            if index.is_empty() {
                return Ok(false);
            }
        }
    }

    let mut loose_ids = Vec::new();
    for (prefix, kind) in objects.read_dir(b"")? {
        if prefix.len() != 2 || !hex(&prefix) {
            continue;
        }
        if kind != Kind::Dir {
            return Err(Error::Protocol("invalid local loose-object directory"));
        }
        let fan = objects.sub(&prefix)?;
        for (leaf, kind) in fan.read_dir(b"")? {
            if leaf.len() != hash.byte_len() * 2 - 2 || !hex(&leaf) {
                continue;
            }
            if !matches!(kind, Kind::File { .. }) {
                return Err(Error::Protocol("invalid local loose object"));
            }
            let id = ObjectId::from_hex(&[prefix.as_slice(), &leaf].concat())?;
            loose_ids.push((id, prefix.clone(), leaf));
            if loose_ids.len() > 1_000_000 {
                return Err(Error::Protocol("local loose object count exceeds limit"));
            }
        }
    }
    loose_ids.sort_unstable_by_key(|a| a.0);

    if let Some(pack) = &pack {
        let target = root.sub(b"pack")?;
        for (id, [data, index]) in &pairs {
            cancel.check()?;
            install(
                pack,
                data,
                &target,
                hardlinks,
                super::wire::MAX_STREAM_PACK,
                crate::fsx::FsyncComponent::Pack,
            )?;
            check_pack_trailer(&target, data, id.oid())?;
            failpoint("transport.pack-before-index")?;
            install(
                pack,
                index,
                &target,
                hardlinks,
                crate::store::odb::PACK_INDEX_LIMIT as u64,
                crate::fsx::FsyncComponent::PackMetadata,
            )?;
        }
        target.sync_component(crate::fsx::FsyncComponent::Pack)?;
    }
    for group in loose_ids.chunk_by(|a, b| a.1 == b.1) {
        let prefix = &group[0].1;
        let fan = objects.sub(prefix)?;
        root.mkdir(prefix)?;
        let target = root.sub(prefix)?;
        for (_, _, leaf) in group {
            cancel.check()?;
            install(
                &fan,
                leaf,
                &target,
                hardlinks,
                65 * 1024 * 1024,
                crate::fsx::FsyncComponent::LooseObject,
            )?;
        }
        target.sync_component(crate::fsx::FsyncComponent::LooseObject)?;
    }
    if !pairs.is_empty() {
        root.sync_component(crate::fsx::FsyncComponent::Pack)?;
    }
    if !loose_ids.is_empty() {
        root.sync_component(crate::fsx::FsyncComponent::LooseObject)?;
    }

    // Validate the staged inodes, including every record and every loose
    // object. The destination has no alternates and stays private until all
    // reachable refs and the complete checkout (if requested) are ready.
    if pairs.len() == 1
        && loose_ids.is_empty()
        && validation.destination.is_none()
        && validation.common_tips.is_none()
        && validation.ancestry.is_none()
        && let Some((id, [pack_name, index_name])) = pairs.first_key_value()
        && root
            .sub(b"pack")?
            .lstat(pack_name)?
            .is_some_and(|meta| meta.len >= 64 * 1024)
    {
        let pack_dir = root.sub(b"pack")?;
        let raw_index = crate::store::pack::read_index(
            &pack_dir,
            index_name,
            hash,
            crate::store::odb::PACK_INDEX_LIMIT,
        )?
        .ok_or(Error::Protocol("missing cloned pack index"))?;
        let (pack_file, _) = pack_dir.open_read(pack_name)?;
        let local_pack = crate::store::pack::transfer::LocalPack::open(pack_file, raw_index, hash)?;
        if local_pack.pack_hash() != id.oid() {
            return Err(Error::Store(Box::new(crate::store::Error::Checksum(
                "cloned pack index name",
            ))));
        }
        let validator =
            super::quarantine::SelfContainedValidator::new(hash, validation.filter, false);
        let gitmodules = Mutex::new(std::collections::BTreeSet::new());
        let fsck_count = std::sync::atomic::AtomicUsize::new(0);
        let boundaries = validation.boundaries;
        local_pack.visit_all(|oid, kind, data| -> Result<(), Error> {
            cancel.check()?;
            validator.visit_object(
                hash,
                oid,
                kind,
                data,
                boundaries,
                None,
                &gitmodules,
                &fsck_count,
            )
        })?;
        validator.finish(&validation, &mut Vec::new(), cancel, false)?;
    } else {
        let db = destination.inner.local_object_database()?;
        let mut replay = ReadSession::new(&db);
        validate_with_links(
            hash,
            &validation,
            &mut Vec::new(),
            cancel,
            |visit| {
                if pairs.len() == 1
                    && loose_ids.is_empty()
                    && let Some((id, [pack_name, index_name])) = pairs.first_key_value()
                {
                    let pack_dir = root.sub(b"pack")?;
                    let sink = Mutex::new(&mut *visit);
                    ReadSession::<&crate::store::odb::ObjectDatabase>::inspect_local_pack(
                        &pack_dir,
                        hash,
                        pack_name,
                        index_name,
                        id.oid(),
                        |id, object| {
                            cancel.check()?;
                            let edges = links(hash, object)?;
                            let mut insert = sink
                                .lock()
                                .map_err(|_| Error::Protocol("cloned pack worker failed"))?;
                            insert(id, object.kind, edges)
                        },
                    )?;
                } else {
                    ReadSession::new(&db).visit_cloned_packs(|id, object| {
                        cancel.check()?;
                        visit(id, object.kind, links(hash, object)?)
                    })?;
                }
                for (id, _, _) in &loose_ids {
                    cancel.check()?;
                    let object = loose::read(root, id.oid())?
                        .ok_or(Error::Protocol("staged local loose object disappeared"))?;
                    visit(id.oid(), object.kind, links(hash, &object)?)?;
                }
                Ok(())
            },
            |_, id| Ok(replay.read(id)?),
        )?;
    }
    failpoint("transport.pack-validated")?;
    Ok(true)
}

/// The local repository named by `remote.origin.url`, whose worktrees are
/// copy-on-write donor candidates for this clone's checkouts (decision
/// 0011). Only an absolute native path or a `file://` URL without escapes
/// names a local origin; anything else has no donors. Donor bytes are always
/// re-verified, so a stale or unrelated origin only costs a failed match.
pub(crate) fn origin_repository(
    repo: &crate::store::Repository,
) -> Option<crate::write::LocalRepository> {
    let url = repo
        .config()
        .get(b"remote", Some(b"origin"), b"url")
        .and_then(|entry| entry.value.as_deref())?;
    let raw = url.strip_prefix(b"file://").unwrap_or(url);
    if raw.contains(&b'%') || raw.contains(&0) {
        return None;
    }
    #[cfg(unix)]
    let path = {
        use std::os::unix::ffi::OsStrExt;
        std::path::Path::new(std::ffi::OsStr::from_bytes(raw))
    };
    #[cfg(not(unix))]
    let path = std::path::Path::new(std::str::from_utf8(raw).ok()?);
    if !path.is_absolute() {
        return None;
    }
    crate::write::LocalRepository::discover_tags(path).ok()
}

fn hex(name: &[u8]) -> bool {
    name.iter()
        .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(byte))
}

fn install(
    source: &Anchor,
    name: &[u8],
    target: &Anchor,
    hardlinks: bool,
    limit: u64,
    component: crate::fsx::FsyncComponent,
) -> Result<(), Error> {
    use io::Read;

    let (input, observed) = source.open_read(name)?;
    if observed.len > limit {
        return Err(Error::Protocol(
            "local clone object file exceeds size limit",
        ));
    }
    #[cfg(any(unix, windows))]
    if hardlinks && observed.id.volume == target.id()?.volume {
        match source.hard_link_to(name, target, name) {
            Ok(()) => {
                let (linked, meta) = target.open_read(name)?;
                if meta.id != observed.id || meta.len != observed.len {
                    return Err(Error::Protocol("local clone object changed while linking"));
                }
                #[cfg(unix)]
                crate::fsx::sync_file(&linked, component)?;
                #[cfg(not(unix))]
                let _ = linked;
                return Ok(());
            }
            Err(crate::Error::Io(error)) if error.kind() == io::ErrorKind::CrossesDevices => {}
            Err(error) => return Err(error.into()),
        }
    }
    #[cfg(not(any(unix, windows)))]
    let _ = hardlinks;
    let mut output = target.create_new(name, 0o444)?;
    if io::copy(&mut input.take(limit + 1), &mut output)? != observed.len {
        return Err(Error::Protocol("local clone object changed while copying"));
    }
    crate::fsx::sync_file(&output, component)?;
    Ok(())
}
