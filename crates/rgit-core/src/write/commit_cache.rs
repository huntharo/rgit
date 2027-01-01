//! Incremental tree planning for an ordinary (non-split) index.
use super::{RefAnchors, TreeBatch, TreePlan, check_index_entry};
use crate::fsx::{Anchor, FsyncComponent};
use crate::store::index::{Decoded, IndexView, cache_tree::Cache};
use crate::write::{LockFile, branch::WorkflowError, index, object, switch};
use crate::{Error, ObjectId, ObjectKind, Repository};
use rgit_kernel::tree::{TreeEntry, TreeMode};
use std::collections::HashSet;

pub(in crate::write) enum Input<'a> {
    Commit {
        parent: Option<ObjectId>,
        staged: Option<&'a HashSet<ObjectId>>,
    },
    WriteTree {
        prefix: Option<&'a [u8]>,
        missing_ok: bool,
    },
    CachedImage,
}

pub(super) struct Refresh {
    original: Vec<u8>,
    pub(super) image: Vec<u8>,
}

impl Refresh {
    // This is only an optimization. A concurrent staging operation wins,
    // even after the commit has already been published.
    pub(super) fn publish(self, git: &Anchor) -> Result<(), Error> {
        let mut lock = LockFile::acquire_at(git, b"index", FsyncComponent::Index)?;
        if !index::matches_index_snapshot(git, Some(&self.original))? {
            return Ok(());
        }
        lock.write_all(&self.image)?;
        lock.sync_content()?;
        lock.publish_synced()
    }
}

/// The cache and its validated row ranges always travel with the view
/// they describe. Binding is pure, so a large index can do it while the
/// checksum thread is still running. Storage checks wait for verification.
pub(in crate::write) struct TreeIndex {
    pub(in crate::write) view: IndexView,
    cache: Cache,
    invalid: Option<Error>,
}

fn bind(view: &IndexView, hash: crate::HashKind) -> (Cache, Option<Error>) {
    let mut invalid = None;
    let mut cache = Cache::read(view, hash).unwrap_or_default();
    cache.bind(view.iter().inspect(|&entry| {
        if entry.stage != 0 {
            invalid = Some(Error::UnmergedIndex);
        } else if invalid.is_none() {
            invalid = check_index_entry(entry, hash).err();
        }
    }));
    (cache, invalid)
}

impl TreeIndex {
    pub(super) fn new(view: IndexView, hash: crate::HashKind) -> Self {
        let (cache, invalid) = bind(&view, hash);
        Self {
            view,
            cache,
            invalid,
        }
    }
}

impl Repository {
    pub(in crate::write) fn read_tree_index(&self, git: &Anchor) -> Result<TreeIndex, Error> {
        crate::write::failpoint("inspect.before-index-read")?;
        let hash = self.object_hash();
        let Some((bytes, modified)) = index::read_index_bytes(git)? else {
            return Ok(TreeIndex::new(IndexView::empty(hash), hash));
        };
        match IndexView::read_for_update(bytes, hash, modified, |view| bind(view, hash))? {
            Decoded::View((view, (cache, invalid))) => Ok(TreeIndex {
                view,
                cache,
                invalid,
            }),
            Decoded::Sparse(bytes) => {
                let view = IndexView::from_state(self.decode_index(&bytes, modified)?)?;
                Ok(TreeIndex::new(view, hash))
            }
        }
    }

    pub(in crate::write) fn plan_index_view(
        &self,
        anchors: &RefAnchors,
        index: TreeIndex,
        input: Input<'_>,
    ) -> Result<TreePlan, Error> {
        let hash = self.object_hash();
        let TreeIndex {
            view,
            mut cache,
            invalid,
        } = index;
        if let Some(error) = invalid {
            return Err(error);
        }
        let (parent, staged) = match input {
            Input::Commit { parent, staged } => (parent, staged),
            _ => (None, None),
        };
        let plumbing = matches!(input, Input::WriteTree { .. });
        let missing_ok = matches!(
            input,
            Input::WriteTree {
                missing_ok: true,
                ..
            }
        );
        let mut root = 0;
        if let Input::WriteTree {
            prefix: Some(path), ..
        } = input
        {
            for name in path.split(|&b| b == b'/') {
                root = *cache.dirs[root]
                    .children
                    .get(name)
                    .ok_or(WorkflowError::Malformed(
                        "write-tree prefix does not name a directory",
                    ))?;
            }
        }
        let mut included = vec![root == 0; cache.dirs.len()];
        if root != 0 {
            included[root] = true;
            for i in root..cache.dirs.len() {
                if included[i] {
                    for &child in cache.dirs[i].children.values() {
                        included[child] = true;
                    }
                }
            }
        }
        let covered = check_cache(anchors, &mut cache, hash, parent, &included)?;
        let any_cached = cache
            .dirs
            .iter()
            .enumerate()
            .any(|(i, node)| included[i] && node.cached.is_some());
        let mut blobs = Vec::new();
        if !missing_ok {
            if root == 0 && !any_cached && view.fully_staged() {
                blobs.reserve(view.len());
                for p in 0..view.len() {
                    let Some(row) = view.get(p) else {
                        return Err(Error::Injected("missing tree row"));
                    };
                    if row.mode != 0o160000 && !staged.is_some_and(|ids| ids.contains(&row.id)) {
                        blobs.push((p, row.id));
                    }
                }
            } else {
                for i in (root..cache.dirs.len()).rev() {
                    if !included[i] {
                        continue;
                    }
                    let node = &cache.dirs[i];
                    if (i != 0 && node.rows.is_empty())
                        || (node.cached.is_some() && (covered[i] || plumbing))
                    {
                        continue;
                    }
                    let mut p = node.rows.start;
                    while p < node.rows.end {
                        let row = view.get(p).ok_or(Error::Injected("missing tree row"))?;
                        let name = row
                            .path
                            .get(node.prefix_len..)
                            .ok_or(Error::Injected("invalid cache-tree prefix"))?;
                        if let Some(slash) = name.iter().position(|&b| b == b'/') {
                            let child = node
                                .children
                                .get(&name[..slash])
                                .and_then(|&i| cache.dirs.get(i))
                                .filter(|child| child.rows.start == p && child.rows.end > p)
                                .ok_or(Error::Injected("invalid cache-tree child range"))?;
                            p = child.rows.end;
                        } else if row.intent_to_add {
                            p += 1;
                        } else {
                            if row.mode != 0o160000
                                && !staged.is_some_and(|ids| ids.contains(&row.id))
                            {
                                blobs.push((p, row.id));
                            }
                            p += 1;
                        }
                    }
                }
                // Large batches are sorted by (id, position) in verify_staged,
                // including the earliest position for each duplicate. Only its
                // serial path relies on arriving in index order.
                if blobs.len() < 1024 || object::failpoint_active() {
                    blobs.sort_unstable_by_key(|row| row.0);
                }
            }
        }
        self.verify_staged(anchors, blobs, move || {
            let mut plan = TreePlan {
                root: ObjectId::empty_tree(hash),
                objects: Vec::new(),
                seen: HashSet::new(),
                refresh: None,
            };
            let mut batch = TreeBatch {
                parallel: true,
                ..TreeBatch::default()
            };
            let mut entries = Vec::new();
            let mut dirty = false;
            for i in (root..cache.dirs.len()).rev() {
                if !included[i] {
                    continue;
                }
                let node = &cache.dirs[i];
                if i != 0 && node.rows.is_empty() {
                    if i == root && node.cached.is_none() {
                        return Err(WorkflowError::Malformed(
                            "write-tree prefix does not name a directory",
                        )
                        .into());
                    }
                    continue;
                }
                if node.cached.is_some() && (covered[i] || plumbing) {
                    continue;
                }
                if node.cached.is_some() {
                    continue;
                }
                entries.clear();
                let mut p = node.rows.start;
                while p < node.rows.end {
                    let row = view.get(p).ok_or(Error::Injected("missing tree row"))?;
                    let name = row
                        .path
                        .get(node.prefix_len..)
                        .ok_or(Error::Injected("invalid cache-tree prefix"))?;
                    if let Some(slash) = name.iter().position(|&b| b == b'/') {
                        let child = node
                            .children
                            .get(&name[..slash])
                            .and_then(|&i| cache.dirs.get(i))
                            .filter(|child| child.rows.start == p && child.rows.end > p)
                            .ok_or(Error::Injected("invalid cache-tree child range"))?;
                        let (count, id) = child
                            .cached
                            .ok_or(Error::Injected("unplanned child tree"))?;
                        p = child.rows.end;
                        if count == 0 {
                            // Every row below this directory was intent-to-add.
                            continue;
                        }
                        entries.push(TreeEntry {
                            name: &name[..slash],
                            mode: TreeMode::Tree,
                            oid: id.oid(),
                        });
                    } else if row.intent_to_add {
                        p += 1;
                    } else {
                        entries.push(TreeEntry {
                            name,
                            mode: crate::inspection::tree_mode(row.mode)?,
                            oid: row.id.oid(),
                        });
                        p += 1;
                    }
                }
                dirty = true;
                if i != root && entries.is_empty() {
                    // No empty subtree should be materialized or linked. This
                    // temporary result is invalidated before serializing TREE.
                    cache.dirs[i].cached = Some((0, ObjectId::empty_tree(hash)));
                    continue;
                }
                let bytes = crate::inspection::encode_tree(&entries, hash)?;
                crate::store::count_work(|w| w.tree_hashes += 1);
                let id = object::hash_object(hash, ObjectKind::Tree, &bytes)?;
                let count = node.rows.len();
                // Rebuilding a parent drops directories with no index rows,
                // including a last deletion and explicit empty subtrees.
                if cache.dirs[i]
                    .children
                    .values()
                    .any(|&child| cache.dirs[child].rows.is_empty())
                {
                    let mut children = std::mem::take(&mut cache.dirs[i].children);
                    children.retain(|_, child| !cache.dirs[*child].rows.is_empty());
                    cache.dirs[i].children = children;
                }
                cache.dirs[i].cached = Some((count, id));
                if plan.seen.insert(id) {
                    batch.bytes += bytes.len();
                    batch.rows.push((id, bytes));
                    if batch.bytes >= 4 * 1024 * 1024 || batch.rows.len() >= 8192 {
                        batch.flush(hash, anchors, &mut plan)?;
                    }
                }
            }
            batch.flush(hash, anchors, &mut plan)?;
            plan.root = cache.dirs[root]
                .cached
                .ok_or(Error::Injected("missing root tree"))?
                .1;
            if dirty
                && root == 0
                && !missing_ok
                && !matches!(input, Input::CachedImage)
                && view.can_refresh()
            {
                // The computed IDs describe the commit, while the index still
                // holds every intent row. Keep those ancestors invalid and
                // retain valid sibling subtrees for the next staging operation.
                if !view.fully_staged() {
                    cache.bind(view.iter());
                }
                // Smudge before the one output checksum. For commit -a and
                // --include prepare_add already guarded unchanged rows.
                let image = cache.replace_with(&view, |image| {
                    let first_dirty = if staged.is_none() {
                        index::stat::smudge_view(&view, hash, image)
                    } else {
                        None
                    };
                    Ok(first_dirty)
                })?;
                plan.refresh = Some(Refresh {
                    original: view.into_image(),
                    image,
                });
            }
            Ok(plan)
        })
    }
}

/// Check storage before planning a single write. Mark ranges whose leaves
/// are covered by a packed tree or shared with the parent commit.
fn check_cache(
    anchors: &RefAnchors,
    cache: &mut Cache,
    hash: crate::HashKind,
    parent: Option<ObjectId>,
    included: &[bool],
) -> Result<Vec<bool>, Error> {
    let mut covered = vec![false; cache.dirs.len()];
    if !cache
        .dirs
        .iter()
        .enumerate()
        .any(|(i, node)| included[i] && node.cached.is_some())
    {
        return Ok(covered);
    }
    let mut exists = vec![false; cache.dirs.len()];
    let mut has_cached_descendants = vec![false; cache.dirs.len()];
    let mut previous = vec![None; cache.dirs.len()];
    previous[0] = parent;
    // Check every named tree, including descendants of a cache hit.
    // A missing child invalidates all ancestors before any are used.
    {
        let mut reader = anchors.reader.borrow_mut();
        let session = reader.session(&anchors.common, hash)?;
        let sync = crate::fsx::current_fsync_policy().should_sync(FsyncComponent::LooseObject);
        let objects = anchors.objects()?;
        let serial = object::failpoint_active();
        // Visit the name table in pack-index order in parallel. Checking both
        // local packs and alternates/loose membership inside worker lanes avoids
        // falling back to serial alternate scans on `--shared` clones.
        // Never infer a child's availability from its parent's presence.
        let loose = if !serial {
            let ids: std::collections::BTreeSet<_> = cache
                .dirs
                .iter()
                .enumerate()
                .filter(|(i, _)| included[*i])
                .filter_map(|(_, node)| node.cached.map(|(_, id)| id.oid()))
                .filter(|&oid| session.may_be_loose(oid))
                .collect();
            if ids.is_empty() {
                Default::default()
            } else {
                let loose = switch::loose_objects(objects, &ids)?;
                if sync {
                    object::sync_cached_loose(objects, &loose)?;
                }
                loose
            }
        } else {
            Default::default()
        };
        if !serial {
            let mut pending: Vec<_> = cache
                .dirs
                .iter()
                .enumerate()
                .filter(|(i, _)| included[*i])
                .filter_map(|(i, node)| node.cached.map(|(_, id)| (id.oid(), i)))
                .filter(|(id, _)| !loose.contains(id))
                .collect();
            pending.sort_unstable_by_key(|&(id, _)| id);
            let mut unique: Vec<(rgit_kernel::oid::Oid, usize, usize)> = Vec::new();
            let mut start = 0;
            while start < pending.len() {
                let oid = pending[start].0;
                let mut end = start + 1;
                while end < pending.len() && pending[end].0 == oid {
                    end += 1;
                }
                unique.push((oid, start, end));
                start = end;
            }
            let lanes = if unique.len() >= 256 {
                session.reader_lanes(8).min(unique.len() / 128).max(1)
            } else {
                1
            };
            if lanes <= 1 {
                for &(oid, lo, hi) in &unique {
                    let packed = session.is_packed(oid)?;
                    let found = packed || session.contains_local(oid)?;
                    if found {
                        for &(_, i) in &pending[lo..hi] {
                            exists[i] = true;
                            if packed {
                                covered[i] = true;
                            }
                        }
                    }
                }
            } else {
                // Touch the first lookup on the main session so the pack catalog
                // and alternates are initialized before spawning workers.
                let (first, rest) = unique.split_at(1);
                let first_packed = session.is_packed(first[0].0)?;
                let first_found = first_packed || session.contains_local(first[0].0)?;
                if first_found {
                    for &(_, i) in &pending[first[0].1..first[0].2] {
                        exists[i] = true;
                        if first_packed {
                            covered[i] = true;
                        }
                    }
                }
                let db = session.shared_database();
                let io = crate::fsx::current_io_scope();
                let groups: Vec<Vec<(usize, usize, bool)>> = std::thread::scope(|scope| {
                    let mut workers = Vec::with_capacity(lanes);
                    for chunk in rest.chunks(rest.len().div_ceil(lanes)) {
                        let db = db.clone();
                        let io = io.clone();
                        workers.push(std::thread::Builder::new().spawn_scoped(
                            scope,
                            move || {
                                let _guard = crate::fsx::enter_io_scope(io);
                                let mut lane = crate::store::odb::ReadSession::for_writes(db);
                                let mut hit = Vec::with_capacity(chunk.len());
                                for &(oid, lo, hi) in chunk {
                                    if lane.is_packed(oid)? {
                                        hit.push((lo, hi, true));
                                    } else if lane.contains_local(oid)? {
                                        hit.push((lo, hi, false));
                                    }
                                }
                                Ok::<_, Error>(hit)
                            },
                        )?);
                    }
                    let mut all = Vec::with_capacity(workers.len());
                    for worker in workers {
                        all.push(worker.join().map_err(|_| {
                            Error::UnsupportedCapability("cache-tree lookup worker panicked")
                        })??);
                    }
                    Ok::<_, Error>(all)
                })?;
                for group in groups {
                    for (lo, hi, packed) in group {
                        for &(_, i) in &pending[lo..hi] {
                            exists[i] = true;
                            if packed {
                                covered[i] = true;
                            }
                        }
                    }
                }
            }
        }
        for i in (0..cache.dirs.len()).rev() {
            if !included[i] {
                continue;
            }
            let node = &cache.dirs[i];
            has_cached_descendants[i] = node
                .children
                .values()
                .any(|&c| cache.dirs[c].cached.is_some() || has_cached_descendants[c]);
            let Some((_, id)) = node.cached else { continue };
            if node
                .children
                .values()
                .any(|&c| cache.dirs[c].cached.is_none())
            {
                cache.dirs[i].cached = None;
                continue;
            }
            if serial {
                if session.may_be_loose(id.oid()) && object::existing_loose(objects, &id)? {
                    continue;
                }
                covered[i] = session.is_packed(id.oid())?;
                if !covered[i] && !session.contains_local(id.oid())? {
                    cache.dirs[i].cached = None;
                }
            } else if !exists[i] && !loose.contains(&id.oid()) {
                cache.dirs[i].cached = None;
            }
        }
    }
    // A subtree shared with the parent already covers its blobs. Walk
    // only the changed frontier when Git has populated TREE just before
    // commit (for example via write-tree).
    if parent.is_some() {
        let mut reader = anchors.reader.borrow_mut();
        for (i, node) in cache.dirs.iter().enumerate() {
            if let Some((_, id)) = node.cached
                && (covered[i] || Some(id) == previous[i])
            {
                covered[i] = true;
                for &child in node.children.values() {
                    covered[child] = true;
                }
            } else if has_cached_descendants[i]
                && let Some(id) = previous[i]
            {
                let object = match reader.read(&anchors.common, id) {
                    Ok(tree) => tree,
                    Err(Error::MissingObject(missing)) if missing == id => continue,
                    Err(error) => return Err(error),
                };
                for entry in crate::inspection::decode_tree(&object.data, hash)? {
                    if entry.mode == TreeMode::Tree
                        && let Some(&child) = node.children.get(entry.name)
                    {
                        previous[child] = Some(entry.oid.into());
                    }
                }
            }
        }
    }
    Ok(covered)
}
