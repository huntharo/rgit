//! Replay checkout after a crash with exact index and worktree preconditions.

use super::*;
use crate::{
    ObjectId,
    inspection::store_corrupt,
    write::{
        apply::{JOURNAL_LIMIT, PatchPlan, field, image_at, put_field},
        branch::read,
    },
};

pub(super) const GUARD: &[u8] = b"checkout-operation.rgit";
const STATE: &[u8] = b"checkout-projection.rgit";
const HEADER: &[u8] = b"rgit checkout v1\n";
const FILTER_HEADER: &[u8] = b"rgit checkout v2\n";
const DATA_LIMIT: usize = 512 * 1024 * 1024;

type BranchChange<'a> = (&'a Head, Option<Oid>, &'a Destination, &'a [u8]);

pub(super) fn save(
    repo: &LocalRepository,
    branch: Option<BranchChange<'_>>,
    paths: &BTreeSet<Vec<u8>>,
    (target, checkout): (&Tree, &Checkout),
    snapshot: &IndexSnapshot,
    next_index: Option<&[u8]>,
) -> Result<(), Error> {
    let wt = repo.workdir()?;
    let mut before = Tree::new();
    let mut after = Tree::new();
    let mut blobs = BTreeMap::new();
    let mut bytes = 0usize;
    let private_images = checkout.filter_attributes();
    for path in paths {
        let prior = image_at(wt, path, repo.hash(), true)?;
        if let Some((leaf, data)) = prior {
            before.insert(path.clone(), leaf);
            if target.get(path) != Some(&leaf) {
                insert_image(&mut blobs, &mut bytes, leaf.oid, data)?;
            }
        }
        if let Some(&leaf) = target.get(path) {
            let leaf = if let Some(data) = checkout.smudged(path) {
                let oid =
                    crate::write::hash_object(repo.hash(), crate::ObjectKind::Blob, data)?.oid();
                insert_image(&mut blobs, &mut bytes, oid, data.to_vec())?;
                Leaf { oid, ..leaf }
            } else {
                leaf
            };
            after.insert(path.clone(), leaf);
        }
    }
    let original = snapshot.bytes();
    let index = next_index
        .or(original)
        .map(|next| (original.map(<[u8]>::to_vec), next.to_vec()));
    let plan = PatchPlan {
        before,
        after,
        index,
        staged: Tree::new(),
        blobs,
    };
    let mut data = if private_images {
        FILTER_HEADER
    } else {
        HEADER
    }
    .to_vec();
    if let Some((old, old_id, new, message)) = branch {
        data.push(1);
        put_field(&mut data, &old.encode()?)?;
        put_id(&mut data, old_id)?;
        put_field(&mut data, &new.head.encode()?)?;
        put_id(&mut data, Some(new.id))?;
        match new.write_branch {
            None => data.push(0),
            Some(expected) => {
                data.push(1);
                put_id(&mut data, expected)?;
            }
        }
        put_field(&mut data, &new.label)?;
        put_field(&mut data, message)?;
        if let Some(tracking) = &new.tracking {
            data.push(1);
            put_field(&mut data, &tracking.remote)?;
            put_field(&mut data, &tracking.source)?;
            put_field(&mut data, &tracking.display)?;
        } else {
            data.push(0);
        }
    } else {
        data.push(0);
    }
    let projection = plan.encode()?;
    if private_images {
        put_field(&mut data, &projection)?;
        for (oid, bytes) in &plan.blobs {
            put_field(&mut data, oid.as_bytes())?;
            put_field(&mut data, bytes)?;
        }
    } else {
        data.extend_from_slice(&projection);
    }
    if data.len() > JOURNAL_LIMIT {
        return Err(WorkflowError::Limit("checkout recovery journal").into());
    }
    for (id, bytes) in plan.blobs.into_iter().filter(|_| !private_images) {
        if super::super::object::install_object(
            &repo.common,
            repo.hash(),
            crate::ObjectKind::Blob,
            &bytes,
        )?
        .oid()
            != id
        {
            return Err(malformed());
        }
    }
    let mut lock = LockFile::acquire_at(&repo.git, STATE)?;
    if read(&repo.git, STATE, JOURNAL_LIMIT)?.is_some() {
        return Err(WorkflowError::Conflict(STATE.to_vec()).into());
    }
    lock.write_all(&data)?;
    lock.commit()?;
    failpoint("checkout.journal-published")
}

pub(super) fn clear(repo: &LocalRepository) -> Result<(), Error> {
    repo.git.unlink(STATE)?;
    repo.git.sync()
}

pub(super) fn recover(repo: &LocalRepository) -> Result<bool, Error> {
    let Some(data) = read(&repo.git, STATE, JOURNAL_LIMIT)? else {
        return Ok(false);
    };
    let (mut data, private_images) = match data.strip_prefix(FILTER_HEADER) {
        Some(data) => (data, true),
        None => (data.strip_prefix(HEADER).ok_or_else(malformed)?, false),
    };
    if !flag(&mut data)? {
        decode(data, repo, private_images)?.replay_checkout(repo)?;
        clear(repo)?;
        return Ok(true);
    }
    repo.preflight()?;
    let old = head(&mut data, repo)?;
    let old_id = id(&mut data, repo)?;
    let new = head(&mut data, repo)?;
    let new_id = id(&mut data, repo)?.ok_or_else(malformed)?;
    let mut write_branch = flag(&mut data)?.then(|| id(&mut data, repo)).transpose()?;
    let label = field(&mut data)?.to_vec();
    let message = field(&mut data)?;
    let tracking = flag(&mut data)?
        .then(|| -> Result<_, Error> {
            Ok(Tracking {
                remote: field(&mut data)?.to_vec(),
                source: field(&mut data)?.to_vec(),
                display: field(&mut data)?.to_vec(),
            })
        })
        .transpose()?;
    let plan = decode(data, repo, private_images)?;
    let _guard = repo.worktrees_lock()?;
    let actual = repo.head()?;
    let actual_id = repo.head_oid(&actual)?;
    let published = actual == new && actual_id == Some(new_id);
    if !published && (actual != old || actual_id != old_id) {
        return Err(WorkflowError::Conflict(HEAD.to_vec()).into());
    }
    if !published
        && let Head::Branch(name) = &new
        && let Some(expected) = write_branch
    {
        let current = repo.direct_ref(name)?;
        if current == Some(new_id) {
            // The files backend can publish the destination branch before HEAD.
            write_branch = None;
        } else if current != expected {
            return Err(WorkflowError::Conflict(name.clone()).into());
        }
    }
    let new = Destination {
        head: new,
        id: new_id,
        write_branch,
        tracking,
        label,
    };
    repo.publish_tracking(&new, || {
        let project = || {
            if published {
                repo.check_head(&new.head, Some(new.id))?;
            }
            plan.replay_checkout(repo)
        };
        if published {
            project()
        } else if let Some(stack) = repo.store.transport_reftable()? {
            repo.publish_checkout_table(&stack, &old, old_id, &new, message, project)
        } else {
            repo.publish_checkout_files(&old, old_id, &new, message, project)
        }
    })?;
    clear(repo)?;
    Ok(true)
}

fn insert_image(
    blobs: &mut BTreeMap<Oid, Vec<u8>>,
    total: &mut usize,
    oid: Oid,
    data: Vec<u8>,
) -> Result<(), Error> {
    if let std::collections::btree_map::Entry::Vacant(slot) = blobs.entry(oid) {
        *total = total.saturating_add(data.len());
        if *total > DATA_LIMIT {
            return Err(WorkflowError::Limit("checkout recovery bytes").into());
        }
        slot.insert(data);
    }
    Ok(())
}

fn decode(
    mut data: &[u8],
    repo: &LocalRepository,
    private_images: bool,
) -> Result<PatchPlan, Error> {
    if !private_images {
        return PatchPlan::decode(data, repo.hash());
    }
    let mut plan = PatchPlan::decode(field(&mut data)?, repo.hash())?;
    while !data.is_empty() {
        let oid = Oid::from_bytes(repo.hash(), field(&mut data)?)?;
        let bytes = field(&mut data)?;
        if crate::write::hash_object(repo.hash(), crate::ObjectKind::Blob, bytes)?.oid() != oid
            || plan.blobs.insert(oid, bytes.to_vec()).is_some()
        {
            return Err(malformed());
        }
    }
    Ok(plan)
}

fn put_id(data: &mut Vec<u8>, id: Option<Oid>) -> Result<(), Error> {
    put_field(data, id.as_ref().map_or(&[][..], Oid::as_bytes))
}

fn id(data: &mut &[u8], repo: &LocalRepository) -> Result<Option<Oid>, Error> {
    let raw = field(data)?;
    if raw.is_empty() {
        Ok(None)
    } else {
        Ok(Some(Oid::from_bytes(repo.hash(), raw)?))
    }
}

fn head(data: &mut &[u8], repo: &LocalRepository) -> Result<Head, Error> {
    let raw = field(data)?.strip_suffix(b"\n").ok_or_else(malformed)?;
    if let Some(short) = raw.strip_prefix(b"ref: refs/heads/") {
        Ok(Head::Branch(branch_name(short)?))
    } else {
        let id = ObjectId::from_hex(raw)?;
        if id.kind() != repo.hash() {
            return Err(malformed());
        }
        Ok(Head::Detached(id.oid()))
    }
}

fn flag(data: &mut &[u8]) -> Result<bool, Error> {
    let Some((&flag, rest)) = data.split_first() else {
        return Err(malformed());
    };
    *data = rest;
    match flag {
        0 => Ok(false),
        1 => Ok(true),
        _ => Err(malformed()),
    }
}

fn malformed() -> Error {
    store_corrupt("Malformed checkout journal")
}
