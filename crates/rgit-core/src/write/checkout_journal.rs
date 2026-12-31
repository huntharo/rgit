//! Replay checkout after a crash with exact index and worktree preconditions.

use super::*;
use crate::write::switch::Images;
use crate::{
    ObjectId,
    inspection::store_corrupt,
    write::{
        apply::{JOURNAL_LIMIT, PatchPlan, field, image_at, put_field},
        branch::read,
    },
};
use std::io::Read;

pub(super) const GUARD: &[u8] = b"checkout-operation.rgit";
const STATE: &[u8] = b"checkout-projection.rgit";
const HEADER: &[u8] = b"rgit checkout v1\n";
const FILTER_HEADER: &[u8] = b"rgit checkout v2\n";
const STREAM_HEADER: &[u8] = b"rgit checkout v3\n";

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
    let mut installs = crate::write::object::WriteReader::default();
    let mut seen = BTreeSet::new();
    let mut private = Images::default();
    let private_images = checkout.filter_attributes();
    let mut capture = |id: Oid, data: &[u8]| -> Result<(), Error> {
        if seen.insert(id) {
            if private_images {
                private.save(&repo.git, id, data)?;
            } else if installs
                .install(&repo.common, repo.hash(), crate::ObjectKind::Blob, data)?
                .oid()
                != id
            {
                return Err(malformed());
            }
        }
        Ok(())
    };
    for path in paths {
        if target.get(path).is_some_and(|leaf| leaf.mode == 0o160000) {
            continue;
        }
        if !private_images && let Some(leaf) = checkout.clean_verified_regular(path) {
            // `checkout.confirm(wt)` already verified under the worktree locks
            // that the file on disk matches this already-durable ODB blob.
            before.insert(path.clone(), leaf);
        } else if checkout.was_missing(path) {
            // `checkout.confirm(wt)` already confirmed the path is absent on disk.
        } else {
            // Consume each physical image immediately. Catalog membership alone
            // cannot prove that the packed bytes can be recovered.
            if let Some((leaf, data)) = image_at(wt, path, repo.hash(), true)? {
                before.insert(path.clone(), leaf);
                if target.get(path) != Some(&leaf) {
                    capture(leaf.oid, &data)?;
                }
            }
        }
        if let Some(&leaf) = target.get(path) {
            let leaf = if let Some(data) = checkout.smudged(path)? {
                let oid =
                    crate::write::hash_object(repo.hash(), crate::ObjectKind::Blob, &data)?.oid();
                capture(oid, &data)?;
                Leaf { oid, ..leaf }
            } else {
                leaf
            };
            after.insert(path.clone(), leaf);
        }
    }
    let original = snapshot.bytes();
    let index_pair = next_index
        .or(original)
        .map(|next| (original.unwrap_or_default(), next));
    let plan = PatchPlan {
        before,
        after,
        index: None,
        staged: Tree::new(),
        blobs: Default::default(),
        private_images,
        db: None,
    };
    let mut data = HEADER.to_vec();
    if let Some((old, old_id, new, message)) = branch {
        data.push(1);
        put_field(&mut data, &old.encode()?)?;
        put_id(&mut data, old_id)?;
        put_field(&mut data, &new.head.encode()?)?;
        put_id(&mut data, new.id)?;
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
    let plan_head = plan.encode()?;
    drop(plan);
    data.extend_from_slice(&plan_head);
    let total_len = if let Some((old_idx, new_idx)) = index_pair {
        if let Some(flag) = data.last_mut() {
            *flag = 1;
        }
        let _ = u32::try_from(old_idx.len()).map_err(boxed)?;
        let _ = u32::try_from(new_idx.len()).map_err(boxed)?;
        data.len()
            .saturating_add(4)
            .saturating_add(old_idx.len())
            .saturating_add(4)
            .saturating_add(new_idx.len())
    } else {
        data.len()
    };
    if total_len > JOURNAL_LIMIT {
        return Err(WorkflowError::Limit("checkout recovery journal").into());
    }
    let mut lock = LockFile::private(&repo.git, STATE, crate::fsx::FsyncComponent::Index)?;
    if repo.git.lstat(STATE)?.is_some() {
        return Err(WorkflowError::Conflict(STATE.to_vec()).into());
    }
    if private_images {
        // A length-delimited v1 metadata section followed by authenticated
        // physical images. Never expose private filter output as loose blobs.
        lock.write_all(STREAM_HEADER)?;
        lock.write_all(&(total_len as u32).to_be_bytes())?;
        lock.write_all(&(seen.len() as u64).to_be_bytes())?;
    }
    lock.write_all(&data)?;
    if let Some((old_idx, new_idx)) = index_pair {
        lock.write_all(&(old_idx.len() as u32).to_be_bytes())?;
        lock.write_all(old_idx)?;
        lock.write_all(&(new_idx.len() as u32).to_be_bytes())?;
        lock.write_all(new_idx)?;
    }
    if private_images {
        for id in seen {
            let bytes = private.read(id)?;
            lock.write_all(id.as_bytes())?;
            lock.write_all(&u32::try_from(bytes.len()).map_err(boxed)?.to_be_bytes())?;
            lock.write_all(&bytes)?;
        }
    }
    lock.commit()?;
    failpoint("checkout.journal-published")
}

pub(super) fn clear(repo: &LocalRepository) -> Result<(), Error> {
    repo.git.unlink(STATE)?;
    repo.git.sync_component(crate::fsx::FsyncComponent::Index)
}

pub(super) fn recover(repo: &LocalRepository) -> Result<bool, Error> {
    let Some((data, images)) = load(repo)? else {
        return Ok(false);
    };
    let (mut data, private_images) = match data.strip_prefix(FILTER_HEADER) {
        Some(data) => (data, true),
        None => (data.strip_prefix(HEADER).ok_or_else(malformed)?, false),
    };
    if !flag(&mut data)? {
        decode(data, repo, private_images)?.replay_checkout(repo, images)?;
        clear(repo)?;
        return Ok(true);
    }
    repo.preflight()?;
    let old = head(&mut data, repo)?;
    let old_id = id(&mut data, repo)?;
    let new = head(&mut data, repo)?;
    // No object marks an orphan checkout, which leaves HEAD unborn.
    let new_id = id(&mut data, repo)?;
    let mut write_branch = flag(&mut data)?.then(|| id(&mut data, repo)).transpose()?;
    if new_id.is_none() && (write_branch.is_some() || !matches!(new, Head::Branch(_))) {
        return Err(malformed());
    }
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
    let published = actual == new && actual_id == new_id;
    if !published && (actual != old || actual_id != old_id) {
        return Err(WorkflowError::Conflict(HEAD.to_vec()).into());
    }
    if !published
        && let Head::Branch(name) = &new
        && let Some(expected) = write_branch
    {
        let current = repo.direct_ref(name)?;
        if current.is_some() && current == new_id {
            // The files backend can publish the destination branch before HEAD.
            write_branch = None;
        } else if current != expected {
            return Err(WorkflowError::Conflict(name.clone()).into());
        }
    }
    let new = Destination {
        shared: false,
        head: new,
        id: new_id,
        tree: new_id,
        write_branch,
        tracking,
        label,
    };
    repo.publish_tracking(&new, || {
        let project = || {
            if published {
                repo.check_head(&new.head, new.id)?;
            }
            plan.replay_checkout(repo, images)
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

fn load(repo: &LocalRepository) -> Result<Option<(Vec<u8>, Images)>, Error> {
    if repo.git.lstat(STATE)?.is_none() {
        return Ok(None);
    }
    let (mut file, meta) = repo.git.open_read(STATE)?;
    let mut header = [0; STREAM_HEADER.len()];
    file.read_exact(&mut header)?;
    if header != STREAM_HEADER {
        return Ok(read(&repo.git, STATE, JOURNAL_LIMIT)?.map(|data| (data, Images::default())));
    }
    let mut length = [0; 4];
    let mut count = [0; 8];
    file.read_exact(&mut length)?;
    file.read_exact(&mut count)?;
    let length = u32::from_be_bytes(length) as usize;
    if length > JOURNAL_LIMIT || length as u64 > meta.len {
        return Err(malformed());
    }
    let mut data = vec![0; length];
    file.read_exact(&mut data)?;
    let images = Images::journal(file, repo.hash(), meta.len, u64::from_be_bytes(count))?;
    Ok(Some((data, images)))
}

fn decode(data: &[u8], repo: &LocalRepository, private_images: bool) -> Result<PatchPlan, Error> {
    if private_images {
        PatchPlan::decode_images(data, repo.hash())
    } else {
        PatchPlan::decode(data, repo.hash())
    }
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
