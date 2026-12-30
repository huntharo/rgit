//! Native `rgit fetch-pack` low-level object negotiation plumbing.
//!
//! Fetches missing objects from a local path, `file://`, `git://`, `ssh://`,
//! or `http(s)://` endpoint into the local object database via the existing
//! native transport and quarantine pipelines, without updating local refs or
//! `FETCH_HEAD`.

use std::{
    cell::Cell,
    collections::{BTreeSet, HashMap, VecDeque},
    num::NonZeroU32,
    path::PathBuf,
};

use rgit_kernel::{oid::ObjectKind, transport as policy};

use crate::{
    BStr, ObjectId, Repository,
    store::{glob, odb::ReadSession},
    write::{self, LockFile, failpoint},
};

use super::{
    Error, Options, RemoteRef, TransportRepository, approve_fetch_pack,
    local::{FetchRequest, Peer},
    promisor::{self, Filter},
    quarantine::{Quarantine, Validation, destination_complete, preflight},
    shallow::{self, Depth},
    transfer::{depth_request, resolve_incoming_fsck},
};

/// How `fetch-pack` handles `.keep` lock files and stdout reporting.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum KeepMode {
    /// Do not leave a `.keep` file or emit a `keep`/`lock` prefix line.
    #[default]
    None,
    /// Write `pack-<hash>.keep` and emit `keep\t<hash>`.
    Keep,
    /// Write `pack-<hash>.keep` and emit `lock <path>`.
    LockPack,
}

/// Options for [`fetch_pack`].
#[derive(Clone, Debug, Default)]
pub struct FetchPackOptions<'a> {
    pub all: bool,
    pub refs: &'a [Vec<u8>],
    pub depth: Option<NonZeroU32>,
    pub deepen_relative: bool,
    pub cut: shallow::ShallowCut<'a>,
    pub thin: bool,
    pub keep: KeepMode,
    pub include_tag: bool,
    pub filter: Option<&'a [u8]>,
    pub negotiation_tips: &'a [Vec<u8>],
    pub stateless_rpc: bool,
    pub refetch: bool,
    pub check_self_contained_and_connected: bool,
}

/// Result of a [`fetch_pack`] invocation.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct FetchPackOutcome {
    /// Fetched `(oid, ref_name)` pairs in output order.
    pub refs: Vec<(ObjectId, Vec<u8>)>,
    /// Installed pack hash when a pack was received and stored.
    pub pack_hash: Option<ObjectId>,
    /// Path to the created `.keep` file when `KeepMode::Keep` or `KeepMode::LockPack` was used.
    pub keep_path: Option<PathBuf>,
    /// True when `--check-self-contained-and-connected` passed on the received pack.
    pub connectivity_ok: bool,
}

/// Deterministic algorithmic work counters for scaling audits (PWR-995).
#[doc(hidden)]
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct ServerTransferWorkCounters {
    /// Tags peeled from object data during local advertisement.
    pub tag_peels: usize,
    /// Objects read by the filtered pack walk, including explicit wants.
    pub filtered_reads: usize,
    /// Receiver membership checks on the incremental sender path.
    pub delta_probes: usize,
    pub fetch_pack_ref_scans: usize,
    pub upload_advertised_refs: usize,
    pub upload_ls_refs_steps: usize,
}

thread_local! {
    static TAG_PEELS: Cell<usize> = const { Cell::new(0) };
    static FILTERED_READS: Cell<usize> = const { Cell::new(0) };
    static DELTA_PROBES: Cell<usize> = const { Cell::new(0) };
    static FETCH_PACK_REF_SCANS: Cell<usize> = const { Cell::new(0) };
    static UPLOAD_ADVERTISED_REFS: Cell<usize> = const { Cell::new(0) };
    static UPLOAD_LS_REFS_STEPS: Cell<usize> = const { Cell::new(0) };
}

#[doc(hidden)]
pub fn reset_server_transfer_work_counters() {
    TAG_PEELS.set(0);
    FILTERED_READS.set(0);
    DELTA_PROBES.set(0);
    FETCH_PACK_REF_SCANS.set(0);
    UPLOAD_ADVERTISED_REFS.set(0);
    UPLOAD_LS_REFS_STEPS.set(0);
}

#[doc(hidden)]
pub fn server_transfer_work_counters() -> ServerTransferWorkCounters {
    ServerTransferWorkCounters {
        tag_peels: TAG_PEELS.get(),
        filtered_reads: FILTERED_READS.get(),
        delta_probes: DELTA_PROBES.get(),
        fetch_pack_ref_scans: FETCH_PACK_REF_SCANS.get(),
        upload_advertised_refs: UPLOAD_ADVERTISED_REFS.get(),
        upload_ls_refs_steps: UPLOAD_LS_REFS_STEPS.get(),
    }
}

pub(super) fn bump_tag_peels() {
    TAG_PEELS.set(TAG_PEELS.get() + 1);
}

pub(super) fn bump_filtered_reads() {
    FILTERED_READS.set(FILTERED_READS.get() + 1);
}

pub(super) fn bump_delta_probes() {
    DELTA_PROBES.set(DELTA_PROBES.get() + 1);
}

pub(super) fn bump_upload_advertised_refs(n: usize) {
    UPLOAD_ADVERTISED_REFS.set(UPLOAD_ADVERTISED_REFS.get() + n);
}

pub(super) fn bump_upload_ls_refs_steps(n: usize) {
    UPLOAD_LS_REFS_STEPS.set(UPLOAD_LS_REFS_STEPS.get() + n);
}

/// Parse pkt-line framed ref specs (used by `fetch-pack --stateless-rpc --stdin`).
///
/// Returns `Ok(Some(refs))` only when the entire input parses cleanly as a
/// complete, flush-terminated (`0000`) pkt-line stream with no unconsumed
/// trailing bytes. Plain-text inputs (including 40/64-hex commit OIDs starting
/// with `0000`, `0001`, or arbitrary hex digits) return `Ok(None)` so the
/// caller falls back to newline-delimited parsing.
pub fn parse_pktline_refs(raw: &[u8]) -> Result<Option<Vec<Vec<u8>>>, Error> {
    let mut cursor = raw;
    let mut parsed = Vec::new();
    while !cursor.is_empty() {
        let Some(prefix) = cursor.first_chunk::<4>() else {
            return Ok(None);
        };
        let Ok(header) = rgit_kernel::pktline::header(*prefix) else {
            return Ok(None);
        };
        cursor = &cursor[4..];
        match header {
            rgit_kernel::pktline::Header::Flush => {
                // Only accept as pkt-line when flush terminates the entire input.
                if cursor.is_empty() {
                    return Ok(Some(parsed));
                }
                return Ok(None);
            }
            rgit_kernel::pktline::Header::Data(len) => {
                if cursor.len() < len {
                    return Ok(None);
                }
                let mut entry = &cursor[..len];
                cursor = &cursor[len..];
                while let Some(rest) = entry
                    .strip_suffix(b"\n")
                    .or_else(|| entry.strip_suffix(b"\r"))
                {
                    entry = rest;
                }
                if !entry.is_empty() {
                    parsed.push(entry.to_vec());
                }
            }
            rgit_kernel::pktline::Header::Delimiter | rgit_kernel::pktline::Header::ResponseEnd => {
                return Ok(None);
            }
        }
    }
    Ok(None)
}

/// Execute low-level object negotiation and pack retrieval against `remote`.
pub fn fetch_pack(
    repository: &TransportRepository,
    remote: &[u8],
    request: &FetchPackOptions<'_>,
    options: &Options,
) -> Result<FetchPackOutcome, Error> {
    let repo = &repository.0;
    let _fsync = repo.enter_fsync_policy()?;
    let fsck = resolve_incoming_fsck(Some(repo), options)?;
    let super::Approved {
        url, executable, ..
    } = approve_fetch_pack(Some(repo), remote, options)?;

    if request.stateless_rpc
        && !matches!(
            policy::scheme(&url),
            Ok(policy::Scheme::Http | policy::Scheme::Https)
        )
    {
        return Err(Error::Protocol(
            "fetch-pack --stateless-rpc requires an http:// or https:// endpoint",
        ));
    }

    let filter = request.filter.map(Filter::parse).transpose()?;
    let depth = if request.deepen_relative {
        let Some(n) = request.depth else {
            return Err(Error::Protocol("--deepen-relative requires --depth"));
        };
        depth_request(None, Some(n), request.cut, false)?
    } else {
        depth_request(request.depth, None, request.cut, false)?
    };

    if !request.all && request.refs.is_empty() {
        return Err(Error::Protocol(
            "fetch-pack requires --all or at least one ref",
        ));
    }

    let root = preflight(repo)?;
    let common = repo.inner.shared();
    let previous = shallow::read(repo, common)?;

    let mut peer = Peer::open(&url, executable, options, Some(repo))?;
    let announced = peer.list_for_fetch(filter.is_some())?;
    if announced.object_format != repo.object_hash() {
        return Err(Error::Protocol(
            "remote object format differs from local repository",
        ));
    }
    if peer.legacy() && (depth != Depth::Keep || !previous.is_empty()) {
        return Err(Error::Protocol("shallow fetch requires Git protocol v2"));
    }

    // Select wanted refs from the advertised list (or explicit full OIDs) in O(n + k).
    let mut selected: Vec<RemoteRef> = Vec::new();
    let mut seen_names = BTreeSet::new();
    if request.all {
        for reference in &announced.refs {
            FETCH_PACK_REF_SCANS.set(FETCH_PACK_REF_SCANS.get() + 1);
            if reference.id.is_some() && seen_names.insert(reference.name.clone()) {
                selected.push(RemoteRef {
                    name: reference.name.clone(),
                    id: reference.id,
                    symref_target: reference.symref_target.clone(),
                    peeled: reference.peeled,
                });
            }
        }
    }
    if !request.refs.is_empty() {
        let mut by_name: HashMap<&[u8], &RemoteRef> = HashMap::with_capacity(announced.refs.len());
        for reference in &announced.refs {
            FETCH_PACK_REF_SCANS.set(FETCH_PACK_REF_SCANS.get() + 1);
            if reference.id.is_some() {
                by_name
                    .entry(reference.name.as_slice())
                    .or_insert(reference);
            }
        }
        for spec in request.refs {
            FETCH_PACK_REF_SCANS.set(FETCH_PACK_REF_SCANS.get() + 1);
            if let Some(&found) = by_name.get(spec.as_slice()) {
                if seen_names.insert(found.name.clone()) {
                    selected.push(RemoteRef {
                        name: found.name.clone(),
                        id: found.id,
                        symref_target: found.symref_target.clone(),
                        peeled: found.peeled,
                    });
                }
            } else if let Ok(oid) = ObjectId::from_hex(spec)
                && oid.kind() == announced.object_format
            {
                let label = spec.clone();
                if seen_names.insert(label) {
                    selected.push(RemoteRef {
                        name: Vec::new(),
                        id: Some(oid),
                        symref_target: None,
                        peeled: None,
                    });
                }
            } else {
                return Err(Error::Protocol("no such remote ref"));
            }
        }
    }

    if selected.is_empty() {
        peer.close()?;
        return Ok(FetchPackOutcome {
            refs: Vec::new(),
            pack_hash: None,
            keep_path: None,
            connectivity_ok: false,
        });
    }

    let selected_refs: Vec<&RemoteRef> = selected.iter().collect();
    let wants: BTreeSet<_> = selected
        .iter()
        .filter_map(|reference| reference.id.map(ObjectId::oid))
        .collect();

    let optional_tags: Vec<&RemoteRef> = if request.include_tag {
        announced
            .refs
            .iter()
            .filter(|r| {
                r.name.starts_with(b"refs/tags/") && r.id.is_some() && !seen_names.contains(&r.name)
            })
            .collect()
    } else {
        Vec::new()
    };

    let cancel = peer.cancel();
    let mut available = shallow::Boundaries::new();
    let db = repo.inner.local_object_database()?;
    {
        let mut reader = ReadSession::new(&db);
        for &id in &previous {
            match reader.read(id) {
                Ok(object) if object.kind == ObjectKind::Commit => {
                    available.insert(id);
                }
                Ok(_) => return Err(Error::Protocol("shallow boundary must name a commit")),
                Err(crate::store::Error::MissingObject(_)) => {}
                Err(error) => return Err(error.into()),
            }
        }
    }

    let haves = collect_haves(repo, &peer, request, filter.is_some(), &previous)?;

    // Check if the local ODB already holds the complete closure when no
    // shallow change, filter, refetch, or self-contained check is requested.
    let complete = shallow::Boundaries::new();
    if depth == Depth::Keep
        && previous.is_empty()
        && filter.is_none()
        && optional_tags.is_empty()
        && !request.refetch
        && !request.check_self_contained_and_connected
        && !wants.is_empty()
    {
        let mut reader = ReadSession::new(&db);
        if let Some(first) = wants.first()
            && reader.contains_local(*first)?
        {
            let validation = Validation {
                required: &selected_refs,
                optional: &[],
                boundaries: &complete,
                previous: &complete,
                destination: Some(&db),
                filter: None,
                follow_seed_tags: false,
                common_tips: None,
                wants: &wants,
                ancestry: None,
            };
            if destination_complete(repo.object_hash(), &validation, cancel)? {
                peer.close()?;
                return Ok(FetchPackOutcome {
                    refs: format_selected_refs(&selected, &[]),
                    pack_hash: None,
                    keep_path: None,
                    connectivity_ok: false,
                });
            }
        }
    }

    let hash = repo.object_hash();
    let quarantine = Quarantine::new(&root)?;
    let mut file = quarantine.create_pack()?;
    let fetched = cancel.finish(peer.fetch(
        &FetchRequest {
            named: &selected_refs,
            hash,
            wants: &wants,
            previous: &available,
            depth,
            filter: filter.as_ref(),
            haves: &haves,
        },
        &optional_tags,
        &mut file,
    ))?;
    let next = fetched.boundaries;
    let negotiated_haves = fetched.negotiated.unwrap_or(haves);

    crate::fsx::sync_file(&file, crate::fsx::FsyncComponent::Pack)?;
    drop(file);

    let use_destination = !request.check_self_contained_and_connected
        && (!previous.is_empty() || !negotiated_haves.is_empty());
    let validation = Validation {
        required: &selected_refs,
        optional: &optional_tags,
        boundaries: &next,
        previous: &available,
        destination: use_destination.then_some(&db),
        filter: filter.as_ref(),
        follow_seed_tags: use_destination && (request.thin || !negotiated_haves.is_empty()),
        common_tips: None,
        wants: &wants,
        ancestry: None,
    };

    let validated = match fetched.index {
        Some(index) => quarantine
            .validate_indexed_with_fsck(hash, index, validation, cancel, false, fsck.as_ref())
            .and_then(|staged| {
                staged.ok_or(Error::Protocol("locally generated pack was not staged"))
            }),
        None => quarantine.validate_with_fsck(hash, validation, cancel, fsck.as_ref()),
    };
    let (pack_oid, followed) = cancel.finish(validated)?;

    let expanded: shallow::Boundaries = previous.union(&next).copied().collect();
    let introduction = expanded != previous;
    let first = if introduction { &expanded } else { &next };
    let mut staged_shallow = Some(shallow::Change::stage(repo, common, &previous, first)?);

    failpoint("transport.fetch-pack-before-install")?;

    let mut keep_path = None;
    let mut created_keep = None;
    let index_name = format!("pack/pack-{}.idx", ObjectId::from(pack_oid)).into_bytes();

    let mut write_keep = |pack_oid: rgit_kernel::oid::Oid| -> Result<Option<PathBuf>, Error> {
        if request.keep == KeepMode::None {
            return Ok(None);
        }
        let keep_rel = format!("pack/pack-{}.keep", ObjectId::from(pack_oid));
        let keep_bytes = keep_rel.as_bytes();
        if root.lstat(keep_bytes)?.is_none() {
            let mut lock =
                LockFile::acquire_at(&root, keep_bytes, crate::fsx::FsyncComponent::PackMetadata)?;
            let note = crate::pack_owner::fetch_note();
            lock.write_all(&note)?;
            let id = lock.held_id()?;
            lock.commit_new()?;
            if let Some(meta) = root.lstat(keep_bytes)?.filter(|meta| meta.id == id) {
                created_keep = Some((keep_bytes.to_vec(), meta, note));
            }
        }
        failpoint("transport.fetch-pack-after-keep")?;
        Ok(Some(
            repo.inner.common_dir().join("objects").join(&keep_rel),
        ))
    };

    let install_result = if introduction {
        quarantine.install_with(pack_oid, filter.is_some(), || {
            keep_path = write_keep(pack_oid)?;
            if let Some(change) = staged_shallow.take() {
                change.publish()?;
            }
            write::failpoint("transport.shallow-after-additions")?;
            Ok(())
        })
    } else {
        quarantine.install_with(pack_oid, filter.is_some(), || {
            keep_path = write_keep(pack_oid)?;
            Ok(())
        })
    };
    if let Err(err) = install_result {
        // An administrator may have replaced our temporary note with a
        // permanent pin while the rest of the installation was failing.
        if let Some((keep_bytes, original, note)) = created_keep
            && let Ok(lock) =
                LockFile::acquire_at(&root, &keep_bytes, crate::fsx::FsyncComponent::PackMetadata)
            && root.lstat(&index_name).is_ok_and(|meta| meta.is_none())
            && crate::store::read_optional(&root, &keep_bytes, note.len())
                .is_ok_and(|now| now.as_ref() == Some(&note))
            && lock.confirm_ownership().is_ok()
            && root
                .lstat(&keep_bytes)
                .is_ok_and(|meta| meta == Some(original))
        {
            let _ = root.unlink(&keep_bytes);
            let _ = root
                .sub(b"pack")
                .and_then(|dir| dir.sync_component(crate::fsx::FsyncComponent::Pack));
        }
        return Err(err);
    }
    write::failpoint("transport.shallow-after-index")?;
    if introduction {
        if expanded != next {
            shallow::Change::stage(repo, common, &expanded, &next)?.publish()?;
        }
    } else if let Some(change) = staged_shallow.take() {
        change.publish()?;
    }

    Ok(FetchPackOutcome {
        refs: format_selected_refs(&selected, &followed),
        pack_hash: Some(pack_oid.into()),
        keep_path,
        connectivity_ok: request.check_self_contained_and_connected,
    })
}

fn format_selected_refs(
    selected: &[RemoteRef],
    followed: &[&RemoteRef],
) -> Vec<(ObjectId, Vec<u8>)> {
    let mut out = Vec::with_capacity(selected.len() + followed.len());
    let mut seen = BTreeSet::new();
    for reference in selected {
        if let Some(id) = reference.id {
            let name = if reference.name.is_empty() {
                id.to_string().into_bytes()
            } else {
                reference.name.clone()
            };
            if seen.insert(name.clone()) {
                out.push((id, name));
            }
        }
    }
    for reference in followed {
        if let Some(id) = reference.id
            && seen.insert(reference.name.clone())
        {
            out.push((id, reference.name.clone()));
        }
    }
    out
}

fn collect_haves(
    repo: &Repository,
    peer: &Peer<'_>,
    request: &FetchPackOptions<'_>,
    filtered: bool,
    cuts: &shallow::Boundaries,
) -> Result<BTreeSet<rgit_kernel::oid::Oid>, Error> {
    let mut haves = BTreeSet::new();
    if request.refetch
        || request.check_self_contained_and_connected
        || (!filtered && promisor::configured(&repo.inner) && matches!(peer, Peer::Network(..)))
    {
        return Ok(haves);
    }

    let db = repo.inner.local_object_database()?;
    let mut reader = ReadSession::new(&db);
    let mut tips = BTreeSet::new();

    if !request.negotiation_tips.is_empty() {
        let local_refs = repo.inner.reference_names_and_ids()?;
        for tip in request.negotiation_tips {
            if tip.iter().any(|&b| matches!(b, b'*' | b'?' | b'[')) {
                for reference in &local_refs {
                    if glob::wild(tip, &reference.name, false, false)
                        && let Ok((oid, obj)) = reader.peel(reference.oid, None)
                        && obj.kind == ObjectKind::Commit
                    {
                        tips.insert(oid);
                    }
                }
            } else {
                let id = repo.resolve(BStr::new(tip))?;
                let (oid, obj) = reader.peel(id.oid(), None)?;
                if obj.kind == ObjectKind::Commit {
                    tips.insert(oid);
                }
            }
        }
    } else {
        if let Some(head) = repo.inner.head_id()?
            && let Ok((oid, obj)) = reader.peel(head, None)
            && obj.kind == ObjectKind::Commit
        {
            tips.insert(oid);
        }
        for reference in repo.inner.reference_names_and_ids()? {
            if let Ok((oid, obj)) = reader.peel(reference.oid, None)
                && obj.kind == ObjectKind::Commit
            {
                tips.insert(oid);
            }
        }
    }

    let mut pending: VecDeque<_> = tips.into_iter().take(512).map(|id| (id, 0usize)).collect();
    let mut seen = BTreeSet::new();
    while let Some((id, distance)) = pending.pop_front() {
        if seen.len() >= 512 {
            break;
        }
        if !seen.insert(id) {
            continue;
        }
        let object = match reader.read(id) {
            Ok(object) if object.kind == ObjectKind::Commit => object,
            Ok(_) | Err(crate::store::Error::MissingObject(_)) => {
                haves.clear();
                break;
            }
            Err(error) => return Err(error.into()),
        };
        haves.insert(id);
        if distance < 31
            && !cuts.contains(&id)
            && let Some(parent) = crate::graph::commit_parents(&object.data, id.kind())?.first()
        {
            pending.push_back((parent.oid(), distance + 1));
        }
    }
    Ok(haves)
}

#[cfg(test)]
mod tests {
    use std::fs;

    use super::*;
    use crate::write::{CommitRequest, InitOptions, ObjectFormat, RefFormat, Signature};

    fn sig(sec: i64) -> Signature {
        Signature {
            name: b"FetchPackTest".to_vec(),
            email: b"fp@example.invalid".to_vec(),
            seconds: sec,
            offset_minutes: 0,
        }
    }

    fn seed_remote(
        root: &std::path::Path,
        object_format: ObjectFormat,
        ref_format: RefFormat,
    ) -> Result<(ObjectId, ObjectId), Box<dyn std::error::Error>> {
        let work = write::init_with_ref_format(
            root,
            &InitOptions {
                object_format,
                bare: false,
                initial_branch: b"main".to_vec(),
            },
            ref_format,
        )?;
        fs::write(root.join("a.txt"), b"one\n")?;
        work.add(&[BStr::new(b"a.txt")])?;
        let c1 = work
            .commit(&CommitRequest {
                message: b"c1\n".to_vec(),
                author: sig(1_700_000_000),
                committer: sig(1_700_000_000),
                allow_empty: false,
            })?
            .id;
        fs::write(root.join("b.txt"), b"two\n")?;
        work.add(&[BStr::new(b"b.txt")])?;
        let c2 = work
            .commit(&CommitRequest {
                message: b"c2\n".to_vec(),
                author: sig(1_700_000_100),
                committer: sig(1_700_000_100),
                allow_empty: false,
            })?
            .id;
        Ok((c1, c2))
    }

    #[test]
    fn fetch_pack_local_all_keep_lock_depth_and_upload_pack_policy()
    -> Result<(), Box<dyn std::error::Error>> {
        let dir = tempfile::tempdir()?;
        let remote_dir = dir.path().join("remote");
        let (_c1, c2) = seed_remote(&remote_dir, ObjectFormat::Sha1, RefFormat::Files)?;

        let dst_dir = dir.path().join("dst");
        write::init(&dst_dir, &InitOptions::default())?;
        let dst = TransportRepository::discover(&dst_dir)?;
        let remote_bytes = remote_dir.as_os_str().as_encoded_bytes();

        // Arbitrary external --upload-pack command on local path is refused per ADR-0007.
        let bad_opts = Options {
            upload_pack: Some(b"sh -c evil".to_vec()),
            ..Options::default()
        };
        assert!(
            fetch_pack(
                &dst,
                remote_bytes,
                &FetchPackOptions {
                    all: true,
                    ..FetchPackOptions::default()
                },
                &bad_opts,
            )
            .is_err()
        );

        // Safe default upload-pack identity is accepted cleanly.
        let safe_opts = Options {
            upload_pack: Some(b"git-upload-pack".to_vec()),
            ..Options::default()
        };
        let outcome = fetch_pack(
            &dst,
            remote_bytes,
            &FetchPackOptions {
                refs: &[b"refs/heads/main".to_vec()],
                keep: KeepMode::LockPack,
                check_self_contained_and_connected: true,
                ..FetchPackOptions::default()
            },
            &safe_opts,
        )?;
        assert!(outcome.connectivity_ok);
        assert!(outcome.pack_hash.is_some());
        let keep_path = outcome.keep_path.as_ref().ok_or("missing keep file path")?;
        assert_eq!(std::fs::read(keep_path)?, crate::pack_owner::fetch_note());
        #[cfg(unix)]
        assert_eq!(
            rgit_kernel::pack_keep::local_owner(
                &std::fs::read(keep_path)?,
                rustix::system::uname().nodename().to_bytes()
            ),
            Some(std::process::id() as i32)
        );
        assert_eq!(outcome.refs, vec![(c2, b"refs/heads/main".to_vec())]);
        // fetch-pack does NOT mutate local refs.
        assert!(dst.0.inner.exact_ref_id(b"refs/heads/main")?.is_none());

        // --stateless-rpc on a local path is cleanly refused.
        assert!(
            fetch_pack(
                &dst,
                remote_bytes,
                &FetchPackOptions {
                    all: true,
                    stateless_rpc: true,
                    ..FetchPackOptions::default()
                },
                &Options::default(),
            )
            .is_err()
        );

        // Shallow depth=1 fetch-pack into a fresh reftable SHA-256 repository.
        let remote256 = dir.path().join("remote256");
        let (_s1, s2) = seed_remote(&remote256, ObjectFormat::Sha256, RefFormat::Reftable)?;
        let dst256 = dir.path().join("dst256");
        write::init_with_ref_format(
            &dst256,
            &InitOptions {
                object_format: ObjectFormat::Sha256,
                bare: false,
                initial_branch: b"main".to_vec(),
            },
            RefFormat::Reftable,
        )?;
        let repo256 = TransportRepository::discover(&dst256)?;
        let shallow_out = fetch_pack(
            &repo256,
            remote256.as_os_str().as_encoded_bytes(),
            &FetchPackOptions {
                refs: &[b"refs/heads/main".to_vec()],
                depth: NonZeroU32::new(1),
                keep: KeepMode::Keep,
                ..FetchPackOptions::default()
            },
            &Options::default(),
        )?;
        assert_eq!(shallow_out.refs, vec![(s2, b"refs/heads/main".to_vec())]);
        assert!(repo256.0.is_shallow()?);
        Ok(())
    }

    #[test]
    fn parse_pktline_refs_distinguishes_pktline_from_plain_hex_oids()
    -> Result<(), Box<dyn std::error::Error>> {
        // Valid flush-terminated pkt-line stream.
        let pkt_stream = b"0014refs/heads/main\n0015refs/heads/topic\n0000";
        assert_eq!(
            parse_pktline_refs(pkt_stream)?,
            Some(vec![
                b"refs/heads/main".to_vec(),
                b"refs/heads/topic".to_vec()
            ])
        );
        // Empty flush packet alone.
        assert_eq!(parse_pktline_refs(b"0000")?, Some(vec![]));

        // Plain-text 40-hex commit OIDs (including 0000..., 0001..., 0004..., dead...)
        // and hex-prefixed refs MUST return Ok(None) so callers fall back to line parsing.
        for plain in [
            b"deadbeefdeadbeefdeadbeefdeadbeefdeadbeef\n".as_slice(),
            b"0000abcdef1234567890abcdef1234567890abcd\n",
            b"0001abcdef1234567890abcdef1234567890abcd\n",
            b"0004abcdef1234567890abcdef1234567890abcd\n",
            b"cafe/branch\n",
            b"refs/heads/main\n",
        ] {
            assert_eq!(
                parse_pktline_refs(plain)?,
                None,
                "plain input {:?} misclassified as pkt-line",
                plain.escape_ascii()
            );
        }
        Ok(())
    }
}
