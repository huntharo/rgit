use std::collections::{BTreeMap, BTreeSet};

use rgit_kernel::{
    oid::{ObjectKind, Oid},
    refname::validate_refname,
};

use crate::{
    BStr, GraphLimits, ObjectId, Repository,
    store::{loose::checksum, odb::ReadSession},
    write::{RefUpdate, object::compress_object},
};

use super::{
    Cancellation, Error, Options, TagDifference, approve,
    client::Connection,
    quarantine::{links, preflight},
    transfer::{expectation, local_refs, tag_differences, tracking_prefix},
    wire::{self, ReceiveAdvertisement, ReceiveUpdate},
};

#[derive(Clone, Copy, Debug)]
pub struct PushRef<'a> {
    pub source: &'a [u8],
    pub destination: &'a [u8],
}

#[derive(Debug, PartialEq, Eq)]
pub enum PushStatus {
    UpToDate,
    Accepted,
    Rejected(Vec<u8>),
    Unacknowledged,
}

#[derive(Debug)]
pub struct PushOutcome {
    pub refs: BTreeMap<Vec<u8>, PushStatus>,
    pub tags: Vec<TagDifference>,
    pub tracking_error: Option<Error>,
}

pub fn push(
    repo: &super::TransportRepository,
    remote: &[u8],
    refspecs: &[PushRef<'_>],
    options: &Options,
) -> Result<PushOutcome, Error> {
    let repo = &repo.0;
    let (url, named) = approve(Some(repo), remote, true)?;
    preflight(repo)?;
    let local = local_refs(repo)?;
    let tracking = named.as_deref().map(tracking_prefix).transpose()?;
    if refspecs.is_empty() || refspecs.len() > 65_536 {
        return Err(Error::Protocol(
            "push requires explicit refspecs within the ref limit",
        ));
    }
    let mut specs = BTreeMap::new();
    for spec in refspecs {
        let dest = spec.destination;
        if !(dest.starts_with(b"refs/heads/") || dest.starts_with(b"refs/tags/"))
            || validate_refname(dest).is_err()
        {
            return Err(Error::Protocol(
                "push destination must be a full branch or tag reference",
            ));
        }
        if spec.source.is_empty() || specs.contains_key(dest) {
            return Err(Error::Protocol(
                "empty source or duplicate push destination",
            ));
        }
        let id = repo.resolve(BStr::new(spec.source))?;
        let object = repo.inner.object_database()?.read(id.oid())?;
        if dest.starts_with(b"refs/heads/") && object.kind != ObjectKind::Commit {
            return Err(Error::Protocol("push branch source must be a commit"));
        }
        specs.insert(dest.to_vec(), id);
    }
    let mut connection = Connection::new(&url, options)?;
    let transfer = wire::push(&mut connection, |remote| {
        prepare(repo, remote, &local, &specs, &options.cancellation)
    });
    let (mut acks, (mut statuses, tags)) = match transfer {
        Ok(report) => report,
        Err(error) => return options.cancellation.finish(Err(error)),
    };
    let mut updates = BTreeMap::new();
    for (dest, new) in &specs {
        if statuses.contains_key(dest) {
            continue;
        }
        let status = match acks.refs.remove(dest) {
            Some(Some(reason)) => PushStatus::Rejected(reason),
            Some(None) if acks.unpacked => PushStatus::Accepted,
            _ => PushStatus::Unacknowledged,
        };
        if status == PushStatus::Accepted
            && let (Some(prefix), Some(branch)) = (&tracking, dest.strip_prefix(b"refs/heads/"))
        {
            let name = [&prefix[..], branch].concat();
            let old = local.get(&name).copied();
            if old != Some(*new) {
                updates.insert(
                    name.clone(),
                    RefUpdate {
                        name,
                        new: *new,
                        expected: expectation(old),
                        log: None,
                    },
                );
            }
        }
        statuses.insert(dest.clone(), status);
    }
    let tracking_error = if updates.is_empty() {
        None
    } else {
        let batch: Vec<_> = updates.into_values().collect();
        repo.publish_transport_refs(&batch, || Ok(())).err()
    };
    Ok(PushOutcome {
        refs: statuses,
        tags,
        tracking_error,
    })
}

type StatusAndTags = (BTreeMap<Vec<u8>, PushStatus>, Vec<TagDifference>);

fn prepare(
    repo: &Repository,
    advertisement: &ReceiveAdvertisement,
    local: &BTreeMap<Vec<u8>, ObjectId>,
    specs: &BTreeMap<Vec<u8>, ObjectId>,
    cancel: &Cancellation,
) -> Result<(Vec<ReceiveUpdate>, Vec<u8>, StatusAndTags), Error> {
    let hash = repo.object_hash();
    if advertisement.hash != hash {
        return Err(Error::Protocol(
            "remote object format differs from local repository",
        ));
    }
    let remote: BTreeMap<_, _> = advertisement
        .refs
        .iter()
        .filter_map(|r| r.id.map(|id| (r.name.as_slice(), id)))
        .collect();
    let mut statuses = BTreeMap::new();
    let mut updates = Vec::new();
    for (name, new) in specs {
        cancel.check()?;
        let old = remote
            .get(name.as_slice())
            .copied()
            .unwrap_or(ObjectId::null(hash));
        if old == *new {
            statuses.insert(name.clone(), PushStatus::UpToDate);
            continue;
        }
        if !old.is_null() {
            let refusal = if name.starts_with(b"refs/tags/") {
                Some(b"tag already exists".to_vec())
            } else {
                match repo.is_ancestor(
                    BStr::new(old.to_string().as_bytes()),
                    BStr::new(new.to_string().as_bytes()),
                    GraphLimits::default(),
                ) {
                    Ok(true) => None,
                    Ok(false) => Some(b"non-fast-forward".to_vec()),
                    Err(crate::Error::Store(error))
                        if matches!(*error, crate::store::Error::MissingObject(_)) =>
                    {
                        Some(b"fetch first (remote tip is unavailable)".to_vec())
                    }
                    Err(crate::Error::MissingObject(_)) => {
                        Some(b"fetch first (remote tip is unavailable)".to_vec())
                    }
                    Err(error) => return Err(error.into()),
                }
            };
            if let Some(reason) = refusal {
                statuses.insert(name.clone(), PushStatus::Rejected(reason));
                continue;
            }
        }
        updates.push(ReceiveUpdate {
            name: name.clone(),
            old: old.oid(),
            new: new.oid(),
        });
    }
    let pack = if updates.is_empty() {
        Vec::new()
    } else {
        encode_pack(repo, updates.iter().map(|update| update.new), cancel)?
    };
    let tags = tag_differences(local, &advertisement.refs);
    Ok((updates, pack, (statuses, tags)))
}

fn encode_pack(
    repo: &Repository,
    roots: impl Iterator<Item = Oid>,
    cancel: &Cancellation,
) -> Result<Vec<u8>, Error> {
    let hash = repo.object_hash();
    let db = repo.inner.object_database()?;
    let mut reader = ReadSession::new(&db);
    let mut visited = BTreeSet::new();
    let mut todo: Vec<_> = roots.collect();
    let mut edges = 0;
    let mut raw = 0;
    let mut pack = b"PACK\0\0\0\x02\0\0\0\0".to_vec();
    while let Some(oid) = todo.pop() {
        cancel.check()?;
        if !visited.insert(oid) {
            continue;
        }
        if visited.len() > 262_144 {
            return Err(Error::Protocol("push pack exceeds object count limit"));
        }
        let object = reader.read(oid)?;
        raw += object.data.len();
        if raw > wire::MAX_PACK {
            return Err(Error::Protocol("push pack exceeds inflated size limit"));
        }
        let links = links(hash, &object)?;
        edges += links.len();
        if edges > 4_000_000 {
            return Err(Error::Protocol("push pack exceeds object link limit"));
        }
        todo.extend(links.into_iter().map(|(oid, _)| oid));
        let object_type = match object.kind {
            ObjectKind::Commit => 1,
            ObjectKind::Tree => 2,
            ObjectKind::Blob => 3,
            ObjectKind::Tag => 4,
        };
        let mut size = object.data.len();
        let mut byte = (object_type << 4) | (size & 15) as u8;
        size >>= 4;
        while size > 0 {
            pack.push(byte | 128);
            byte = (size & 127) as u8;
            size >>= 7;
        }
        pack.push(byte);
        compress_object(&mut pack, b"", &object.data)?;
        if pack.len() > wire::MAX_PACK - hash.byte_len() {
            return Err(Error::Protocol("push pack exceeds wire size limit"));
        }
    }
    pack[8..12].copy_from_slice(&(visited.len() as u32).to_be_bytes());
    let digest = checksum(hash, pack.as_slice())?;
    pack.extend_from_slice(digest.as_bytes());
    Ok(pack)
}
