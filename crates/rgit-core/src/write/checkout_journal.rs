//! Replay checkout after a crash with exact index and worktree preconditions.

use super::*;
use crate::write::switch::{INDEX_LIMIT, Images};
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
const DELTA_HEADER: &[u8] = b"rgit checkout v4\n";

/// A non-overlapping replacement span between `old_idx[old_lo..old_hi]` and
/// `new_idx[new_lo..new_hi]`. Bytes outside all spans must be identical across
/// `old_idx`, `new_idx`, and any stat-patched publication of `new_idx`.
#[derive(Clone, Copy, Debug)]
pub(super) struct IndexDeltaSpan {
    pub(super) old_lo: usize,
    pub(super) old_hi: usize,
    pub(super) new_lo: usize,
    pub(super) new_hi: usize,
}

type BranchChange<'a> = (&'a Head, Option<Oid>, &'a Destination, &'a [u8]);

pub(super) fn save(
    repo: &LocalRepository,
    branch: Option<BranchChange<'_>>,
    paths: &BTreeSet<Vec<u8>>,
    (target, checkout): (&Tree, &Checkout),
    snapshot: &IndexSnapshot,
    next_index: Option<&[u8]>,
) -> Result<(), Error> {
    save_with_delta(
        repo,
        branch,
        paths,
        (target, checkout),
        snapshot,
        next_index,
        None,
    )
}

#[allow(clippy::too_many_arguments)]
pub(super) fn save_with_delta(
    repo: &LocalRepository,
    branch: Option<BranchChange<'_>>,
    paths: &BTreeSet<Vec<u8>>,
    (target, checkout): (&Tree, &Checkout),
    snapshot: &IndexSnapshot,
    next_index: Option<&[u8]>,
    delta_spans: Option<&[IndexDeltaSpan]>,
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
    if let Some((old_idx, new_idx)) = index_pair
        && (old_idx.len() > INDEX_LIMIT || new_idx.len() > INDEX_LIMIT)
    {
        return Err(WorkflowError::Limit("checkout recovery journal").into());
    }
    let compact_delta = if !private_images
        && let Some((old_idx, new_idx)) = index_pair
        && let Some(spans) = delta_spans
    {
        encode_compact_delta(old_idx, new_idx, spans, repo.hash())
    } else {
        None
    };
    if let Some(delta_payload) = compact_delta {
        data.splice(..HEADER.len(), DELTA_HEADER.iter().copied());
        put_field(&mut data, &plan_head)?;
        data.extend_from_slice(&delta_payload);
        if data.len() > JOURNAL_LIMIT {
            return Err(WorkflowError::Limit("checkout recovery journal").into());
        }
        let mut lock = LockFile::private(&repo.git, STATE, crate::fsx::FsyncComponent::Index)?;
        if repo.git.lstat(STATE)?.is_some() {
            return Err(WorkflowError::Conflict(STATE.to_vec()).into());
        }
        lock.write_all(&data)?;
        lock.commit()?;
        return failpoint("checkout.journal-published");
    }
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
    let (mut data, private_images, delta_index) =
        if let Some(rest) = data.strip_prefix(DELTA_HEADER) {
            (rest, false, true)
        } else if let Some(rest) = data.strip_prefix(FILTER_HEADER) {
            (rest, true, false)
        } else {
            (
                data.strip_prefix(HEADER).ok_or_else(malformed)?,
                false,
                false,
            )
        };
    if !flag(&mut data)? {
        decode_plan(data, repo, private_images, delta_index)?.replay_checkout(repo, images)?;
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
    let plan = decode_plan(data, repo, private_images, delta_index)?;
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

fn decode_plan(
    mut data: &[u8],
    repo: &LocalRepository,
    private_images: bool,
    delta_index: bool,
) -> Result<PatchPlan, Error> {
    if delta_index {
        let plan_bytes = field(&mut data)?;
        let mut plan = PatchPlan::decode(plan_bytes, repo.hash())?;
        plan.index = Some(reconstruct_delta_index(data, repo)?);
        return Ok(plan);
    }
    if private_images {
        PatchPlan::decode_images(data, repo.hash())
    } else {
        PatchPlan::decode(data, repo.hash())
    }
}

/// Encode a bidirectional delta between `old_idx` and `new_idx` using verified
/// replacement spans. Returns `None` if the delta is not substantially smaller
/// than storing both images or if either image omits its trailing checksum.
fn encode_compact_delta(
    old_idx: &[u8],
    new_idx: &[u8],
    spans: &[IndexDeltaSpan],
    hash: crate::store::HashKind,
) -> Option<Vec<u8>> {
    let width = hash.byte_len();
    if old_idx.len() < 12 + width
        || new_idx.len() < 12 + width
        || old_idx.len() > INDEX_LIMIT
        || new_idx.len() > INDEX_LIMIT
    {
        return None;
    }
    let old_digest = &old_idx[old_idx.len() - width..];
    let new_digest = &new_idx[new_idx.len() - width..];
    if old_digest.iter().all(|&b| b == 0) || new_digest.iter().all(|&b| b == 0) {
        return None;
    }
    let full_pair = old_idx.len().saturating_add(new_idx.len());
    if full_pair < 16 * 1024 {
        return None;
    }
    // Validate span coverage and measure delta payload size before allocating.
    let mut old_cur = 0usize;
    let mut new_cur = 0usize;
    let mut delta_bytes = 8 + 2 * width + 4 + 4;
    for s in spans {
        if s.old_lo < old_cur
            || s.old_hi < s.old_lo
            || s.old_hi > old_idx.len()
            || s.new_lo < new_cur
            || s.new_hi < s.new_lo
            || s.new_hi > new_idx.len()
        {
            return None;
        }
        let copy_old = s.old_lo - old_cur;
        let copy_new = s.new_lo - new_cur;
        if copy_old != copy_new {
            return None;
        }
        delta_bytes = delta_bytes
            .checked_add(12)?
            .checked_add(s.old_hi - s.old_lo)?
            .checked_add(s.new_hi - s.new_lo)?;
        old_cur = s.old_hi;
        new_cur = s.new_hi;
    }
    let tail_old = old_idx.len() - old_cur;
    let tail_new = new_idx.len() - new_cur;
    if tail_old != tail_new {
        return None;
    }
    if delta_bytes >= full_pair / 2 {
        return None;
    }
    let old_len_u32 = u32::try_from(old_idx.len()).ok()?;
    let new_len_u32 = u32::try_from(new_idx.len()).ok()?;
    let span_count_u32 = u32::try_from(spans.len()).ok()?;
    let tail_copy_u32 = u32::try_from(tail_old).ok()?;
    let mut out = Vec::with_capacity(delta_bytes);
    out.extend_from_slice(&old_len_u32.to_be_bytes());
    out.extend_from_slice(&new_len_u32.to_be_bytes());
    out.extend_from_slice(old_digest);
    out.extend_from_slice(new_digest);
    out.extend_from_slice(&span_count_u32.to_be_bytes());
    let mut oc = 0usize;
    for s in spans {
        let copy_len = u32::try_from(s.old_lo - oc).ok()?;
        let old_slice = &old_idx[s.old_lo..s.old_hi];
        let new_slice = &new_idx[s.new_lo..s.new_hi];
        out.extend_from_slice(&copy_len.to_be_bytes());
        out.extend_from_slice(&u32::try_from(old_slice.len()).ok()?.to_be_bytes());
        out.extend_from_slice(old_slice);
        out.extend_from_slice(&u32::try_from(new_slice.len()).ok()?.to_be_bytes());
        out.extend_from_slice(new_slice);
        oc = s.old_hi;
    }
    out.extend_from_slice(&tail_copy_u32.to_be_bytes());
    Some(out)
}

fn read_u32(data: &mut &[u8]) -> Result<usize, Error> {
    let (head, rest) = data.split_at_checked(4).ok_or_else(malformed)?;
    *data = rest;
    Ok(u32::from_be_bytes([head[0], head[1], head[2], head[3]]) as usize)
}

fn reconstruct_delta_index(
    mut data: &[u8],
    repo: &LocalRepository,
) -> Result<(Option<Vec<u8>>, Vec<u8>), Error> {
    let hash = repo.hash();
    let width = hash.byte_len();
    let old_len = read_u32(&mut data)?;
    let new_len = read_u32(&mut data)?;
    if old_len < 12 + width
        || new_len < 12 + width
        || old_len > INDEX_LIMIT
        || new_len > INDEX_LIMIT
    {
        return Err(malformed());
    }
    let (old_digest, rest) = data.split_at_checked(width).ok_or_else(malformed)?;
    let (new_digest, rest) = rest.split_at_checked(width).ok_or_else(malformed)?;
    data = rest;
    if old_digest.iter().all(|&b| b == 0) || new_digest.iter().all(|&b| b == 0) {
        return Err(malformed());
    }
    let span_count = read_u32(&mut data)?;
    let mut ops: Vec<(usize, &[u8], &[u8])> = Vec::with_capacity(span_count.min(4096));
    let mut sum_old = 0usize;
    let mut sum_new = 0usize;
    for _ in 0..span_count {
        let copy_len = read_u32(&mut data)?;
        let old_slice = field(&mut data)?;
        let new_slice = field(&mut data)?;
        sum_old = sum_old
            .checked_add(copy_len)
            .and_then(|v| v.checked_add(old_slice.len()))
            .ok_or_else(malformed)?;
        sum_new = sum_new
            .checked_add(copy_len)
            .and_then(|v| v.checked_add(new_slice.len()))
            .ok_or_else(malformed)?;
        ops.push((copy_len, old_slice, new_slice));
    }
    let tail_copy = read_u32(&mut data)?;
    if !data.is_empty()
        || sum_old.checked_add(tail_copy) != Some(old_len)
        || sum_new.checked_add(tail_copy) != Some(new_len)
    {
        return Err(malformed());
    }
    let Some(current) = read(&repo.git, b"index", INDEX_LIMIT)? else {
        return Err(WorkflowError::Conflict(b"index".to_vec()).into());
    };
    // Case A: crash occurred before index publication (`current == old_idx`).
    if current.len() == old_len
        && &current[old_len - width..] == old_digest
        && crate::store::index::verify_checksum(&current, hash).is_ok()
    {
        let mut rebuilt_new = Vec::with_capacity(new_len);
        let mut cursor = 0usize;
        let mut matched = true;
        for &(copy_len, old_slice, new_slice) in &ops {
            rebuilt_new.extend_from_slice(&current[cursor..cursor + copy_len]);
            cursor += copy_len;
            if &current[cursor..cursor + old_slice.len()] != old_slice {
                matched = false;
                break;
            }
            cursor += old_slice.len();
            rebuilt_new.extend_from_slice(new_slice);
        }
        if matched {
            rebuilt_new.extend_from_slice(&current[cursor..cursor + tail_copy]);
            if rebuilt_new.len() == new_len
                && &rebuilt_new[new_len - width..] == new_digest
                && crate::store::index::verify_checksum(&rebuilt_new, hash).is_ok()
            {
                return Ok((Some(current), rebuilt_new));
            }
        }
    }
    // Case B: crash occurred after index publication (`current` is `new_idx` or
    // its stat-patched publication). Untouched `Copy` spans remain identical.
    if current.len() == new_len {
        let mut rebuilt_old = Vec::with_capacity(old_len);
        let mut rebuilt_new = Vec::with_capacity(new_len);
        let mut cursor = 0usize;
        for &(copy_len, old_slice, new_slice) in &ops {
            let shared = &current[cursor..cursor + copy_len];
            rebuilt_old.extend_from_slice(shared);
            rebuilt_new.extend_from_slice(shared);
            cursor += copy_len;
            rebuilt_old.extend_from_slice(old_slice);
            rebuilt_new.extend_from_slice(new_slice);
            cursor += new_slice.len();
        }
        let tail = &current[cursor..cursor + tail_copy];
        rebuilt_old.extend_from_slice(tail);
        rebuilt_new.extend_from_slice(tail);
        if rebuilt_old.len() == old_len
            && rebuilt_new.len() == new_len
            && &rebuilt_old[old_len - width..] == old_digest
            && &rebuilt_new[new_len - width..] == new_digest
            && crate::store::index::verify_checksum(&rebuilt_old, hash).is_ok()
            && crate::store::index::verify_checksum(&rebuilt_new, hash).is_ok()
            && (current == rebuilt_new
                || crate::write::index::stat::same_except_stats(&current, &rebuilt_new, hash))
        {
            return Ok((Some(rebuilt_old), rebuilt_new));
        }
    }
    Err(WorkflowError::Conflict(b"index".to_vec()).into())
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
