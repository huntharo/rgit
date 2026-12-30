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
    (source, target, checkout): (&Tree, &Tree, &Checkout),
    db: &crate::store::odb::ObjectDatabase,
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
    let mut unverified_paths = Vec::new();
    for path in paths {
        if target.get(path).is_some_and(|leaf| leaf.mode == 0o160000) {
            continue;
        }
        if !private_images && let Some(leaf) = checkout.clean_verified_regular(path) {
            // `checkout.confirm(wt)` already verified under the worktree locks
            // that the file on disk matches this already-durable ODB blob.
            before.insert(path.clone(), leaf);
        } else if !private_images && checkout.was_missing(path) {
            // `checkout.confirm(wt)` already confirmed the path is absent on disk.
        } else {
            unverified_paths.push(path);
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
    if !unverified_paths.is_empty() {
        let fast_packed =
            !private_images && !db.has_replacements() && !crate::write::object::failpoint_active();
        if fast_packed && unverified_paths.len() >= 256 {
            let lanes = std::thread::available_parallelism().map_or(1, |n| n.get().min(4));
            let io = crate::fsx::current_io_scope();
            let hash = repo.hash();
            let scanned = std::thread::scope(|scope| -> Result<Vec<_>, Error> {
                let mut workers = Vec::new();
                for chunk in unverified_paths.chunks(unverified_paths.len().div_ceil(lanes).max(1))
                {
                    let io = io.clone();
                    workers.push(std::thread::Builder::new().spawn_scoped(scope, move || {
                        let _guard = crate::fsx::enter_io_scope(io);
                        let mut reader = crate::store::odb::ReadSession::new(db);
                        #[cfg(unix)]
                        let mut cache = crate::fsx::DirCache::new(wt);
                        let mut out = Vec::with_capacity(chunk.len());
                        for &path in chunk {
                            let prior = {
                                #[cfg(unix)]
                                {
                                    image_at_cached(wt, &mut cache, path, hash)?
                                }
                                #[cfg(not(unix))]
                                {
                                    image_at(wt, path, hash, true)?
                                }
                            };
                            if let Some((leaf, data)) = prior {
                                let need_capture = target.get(path) != Some(&leaf)
                                    && !(source.get(path) == Some(&leaf)
                                        && !reader.may_be_loose(leaf.oid)
                                        && reader.is_packed(leaf.oid).unwrap_or(false));
                                out.push((path, leaf, need_capture.then_some(data)));
                            }
                        }
                        Ok::<_, Error>(out)
                    })?);
                }
                let mut all = Vec::with_capacity(unverified_paths.len());
                for worker in workers {
                    all.extend(worker.join().map_err(|_| {
                        Error::UnsupportedCapability("checkout journal worker panicked")
                    })??);
                }
                Ok(all)
            })?;
            for (path, leaf, data) in scanned {
                before.insert(path.clone(), leaf);
                if let Some(data) = data {
                    capture(leaf.oid, &data)?;
                }
            }
        } else {
            let mut reader = fast_packed.then(|| crate::store::odb::ReadSession::new(db));
            for path in unverified_paths {
                let prior = image_at(wt, path, repo.hash(), true)?;
                if let Some((leaf, data)) = prior {
                    before.insert(path.clone(), leaf);
                    if target.get(path) != Some(&leaf) {
                        let already_packed = reader.as_mut().is_some_and(|reader| {
                            source.get(path) == Some(&leaf)
                                && !reader.may_be_loose(leaf.oid)
                                && reader.is_packed(leaf.oid).unwrap_or(false)
                        });
                        if !already_packed {
                            capture(leaf.oid, &data)?;
                        }
                    }
                }
            }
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
    data.extend_from_slice(&plan.encode()?);
    drop(plan);
    if data.len() > JOURNAL_LIMIT {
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
        lock.write_all(&(data.len() as u32).to_be_bytes())?;
        lock.write_all(&(seen.len() as u64).to_be_bytes())?;
    }
    lock.write_all(&data)?;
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

#[cfg(unix)]
fn image_at_cached(
    wt: &crate::fsx::Anchor,
    cache: &mut crate::fsx::DirCache<'_>,
    path: &[u8],
    hash: rgit_kernel::oid::HashKind,
) -> Result<Option<(Leaf, Vec<u8>)>, Error> {
    use crate::fsx::Kind;
    for parent in crate::write::branch::parents(path) {
        match cache.lstat_held(parent)? {
            Some(meta) if meta.kind == Kind::Dir => {}
            None => return Ok(None),
            Some(meta) if matches!(meta.kind, Kind::File { .. } | Kind::Symlink) => {
                return Ok(None);
            }
            Some(_) => return Err(WorkflowError::ChangedPath(parent.to_vec()).into()),
        }
    }
    let (dir, leaf) = match path.iter().rposition(|&b| b == b'/') {
        Some(pos) => (cache.get_held(&path[..pos])?, &path[pos + 1..]),
        None => (cache.get_held(b"")?, path),
    };
    let Some(meta) = dir.lstat(leaf)? else {
        return Ok(None);
    };
    let (mode, data) = match meta.kind {
        Kind::File { executable } => {
            let (file, opened) = dir.open_read(leaf)?;
            if opened != meta {
                return Err(WorkflowError::ChangedPath(path.to_vec()).into());
            }
            let mode = if executable { 0o100755 } else { 0o100644 };
            let size = usize::try_from(opened.len).map_err(boxed)?;
            if size > 64 * 1024 * 1024 {
                return image_at(wt, path, hash, true);
            }
            let mut bytes = Vec::with_capacity(size);
            file.take(size as u64 + 1).read_to_end(&mut bytes)?;
            if bytes.len() != size {
                return Err(WorkflowError::ChangedPath(path.to_vec()).into());
            }
            (mode, bytes)
        }
        Kind::Symlink => (0o120000, dir.read_link(leaf)?),
        Kind::Dir => return Ok(None),
        Kind::Other => return Err(WorkflowError::ChangedPath(path.to_vec()).into()),
    };
    let oid = crate::write::hash_object(hash, crate::ObjectKind::Blob, &data)?.oid();
    Ok(Some((Leaf { mode, oid }, data)))
}
