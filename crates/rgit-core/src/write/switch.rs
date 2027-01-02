//! Preflight and apply index and worktree transitions through held anchors.

use std::{
    collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque},
    fs::File,
    io::{Read, Write},
    path::{Path, PathBuf},
    sync::Arc,
};

use crate::inspection::{IndexState, StoredEntry, validate_path};

use rgit_kernel::{
    index::{self, Entry, Version},
    oid::{HashKind, ObjectKind, Oid},
    tree::{self, TreeMode},
};

use crate::{
    Error,
    conversion::{Config as ConversionConfig, Conversion},
    filter::{self, Smudge},
    fsx::{Anchor, FileId, Kind, Meta, Root},
    store::{
        attributes::{Attribute, AttributeRules, from_compiled_snapshot},
        index::{Decoded, IndexView},
        odb::{ObjectDatabase, ReadSession},
    },
};

use super::{
    branch::{
        LocalRepository, WorkflowError, boxed, headers, join, missing, parents, parse_oid, read,
    },
    cow::{DonorFile, Donors},
    failpoint,
    object::unique_suffix,
};

pub(super) const INDEX_LIMIT: usize = 512 * 1024 * 1024;
pub(super) const TREE_ENTRY_LIMIT: usize = 4_000_000;
#[path = "checkout_images.rs"]
mod images;
pub(super) use images::Images;

thread_local! {
    static CHECKOUT_DIRECTORY: std::cell::RefCell<Option<PathBuf>> = const { std::cell::RefCell::new(None) };
}

impl LocalRepository {
    /// Scope the effective working directory to one invocation. Open it
    /// only for a projection that might actually remove directories.
    pub fn with_checkout_directory<T>(directory: PathBuf, operation: impl FnOnce() -> T) -> T {
        struct Restore(Option<PathBuf>);
        impl Drop for Restore {
            fn drop(&mut self) {
                CHECKOUT_DIRECTORY.replace(self.0.take());
            }
        }
        let _restore = Restore(CHECKOUT_DIRECTORY.replace(Some(directory)));
        operation()
    }
}

/// An authenticated checkout tree can supply an unchanged directory to
/// other sides of the same integration, including its already synced trees.
#[derive(Default)]
pub(super) struct TreeSnapshot {
    pub(super) leaves: Tree,
    directories: BTreeMap<Vec<u8>, Oid>,
}

/// An index's directories by tree ID, and whether it has only valid names.
pub(super) struct StagedTrees {
    directories: BTreeMap<Vec<u8>, Oid>,
    names: Result<(), Error>,
}

impl TreeSnapshot {
    pub(super) fn from_parts(leaves: Tree, directories: BTreeMap<Vec<u8>, Oid>) -> Self {
        Self {
            leaves,
            directories,
        }
    }

    pub(super) fn into_parts(self) -> (Tree, BTreeMap<Vec<u8>, Oid>) {
        (self.leaves, self.directories)
    }

    // Reconstruct the Merkle IDs from actual stage-zero entries, never from
    // the optional TREE extension. Descending path order closes children
    // before parents. Discard each directory's encoding immediately.
    fn index_directories(hash: HashKind, leaves: &Tree) -> Result<BTreeMap<Vec<u8>, Oid>, Error> {
        fn split(path: &[u8]) -> (&[u8], &[u8]) {
            match path.iter().rposition(|&b| b == b'/') {
                Some(i) => (&path[..i], &path[i + 1..]),
                None => (&[], path),
            }
        }

        let mut pending = BTreeMap::<&[u8], Vec<tree::TreeEntry<'_>>>::new();
        for (path, leaf) in leaves {
            let (dir, name) = split(path);
            pending.entry(dir).or_default().push(tree::TreeEntry {
                name,
                mode: crate::inspection::tree_mode(leaf.mode)?,
                oid: leaf.oid,
            });
        }
        let mut ids = BTreeMap::new();
        while let Some((path, mut entries)) = pending.pop_last() {
            entries.sort_unstable_by(tree::compare);
            let bytes = crate::inspection::encode_tree(&entries, hash)?;
            let oid = super::hash_object(hash, crate::ObjectKind::Tree, &bytes)?.oid();
            ids.insert(path.to_vec(), oid);
            if !path.is_empty() {
                let (dir, name) = split(path);
                pending.entry(dir).or_default().push(tree::TreeEntry {
                    name,
                    mode: TreeMode::Tree,
                    oid,
                });
            }
        }
        Ok(ids)
    }

    /// Trees read (and synced if loose) while taking this snapshot.
    pub(super) fn tree_ids(&self) -> impl Iterator<Item = crate::ObjectId> + '_ {
        self.directories.values().map(|&oid| oid.into())
    }

    /// Drop planned trees this snapshot already has, and return their IDs.
    pub(super) fn discard_existing(&self, plan: &mut super::commit::TreePlan) {
        let known: BTreeSet<_> = self.directories.values().copied().collect();
        plan.objects.retain(|(id, _)| !known.contains(&id.oid()));
    }

    /// Collapse each untouched subtree to its authenticated tree entry.
    /// Invalidate every ancestor before sparse projection filters the delta.
    pub(super) fn plan_result(
        &self,
        hash: HashKind,
        result: &Tree,
        changed: &BTreeSet<Vec<u8>>,
    ) -> Result<super::commit::TreePlan, Error> {
        let dirty: BTreeSet<_> = changed.iter().flat_map(|path| parents(path)).collect();
        let mut files = Vec::new();
        let mut skipped: Option<&[u8]> = None;
        for (path, leaf) in result {
            if skipped.is_some_and(|prefix| super::branch::is_parent(prefix, path)) {
                continue;
            }
            if let Some((prefix, id)) = parents(path)
                .filter(|prefix| !dirty.contains(prefix))
                .find_map(|prefix| self.directories.get(prefix).map(|id| (prefix, *id)))
            {
                files.push((prefix, 0o040000, id.into()));
                skipped = Some(prefix);
            } else {
                files.push((path.as_slice(), leaf.mode, leaf.oid.into()));
            }
        }
        crate::Repository::plan_trees(hash, &files)
    }
}

impl LocalRepository {
    // Read-only durability barriers on independent loose objects. Finish
    // every file and parent sync before returning the projection to a writer.
    pub(super) fn sync_checkout_objects(&self, ids: BTreeSet<Oid>) -> Result<(), Error> {
        if ids.len() < 4 || super::object::failpoint_active() {
            return ids.into_iter().try_for_each(|id| self.sync_object(id));
        }
        let ids: Vec<_> = ids.into_iter().collect();
        let lanes = std::thread::available_parallelism().map_or(1, |n| n.get().min(4));
        let io = crate::fsx::current_io_scope();
        let policy = crate::fsx::current_fsync_policy();
        let fsync = crate::fsx::current_fsync_scope();
        std::thread::scope(|scope| {
            let mut workers = Vec::new();
            for chunk in ids.chunks(ids.len().div_ceil(lanes)) {
                let io = io.clone();
                let fsync = fsync.clone();
                workers.push(std::thread::Builder::new().spawn_scoped(scope, move || {
                    let _guard = crate::fsx::enter_io_scope(io);
                    let _policy = crate::fsx::enter_fsync_policy(policy);
                    let _scope = crate::fsx::enter_fsync_scope(fsync);
                    chunk.iter().try_for_each(|&id| self.sync_object(id))
                })?);
            }
            for worker in workers {
                worker
                    .join()
                    .map_err(|_| Error::UnsupportedCapability("checkout sync worker panicked"))??;
            }
            Ok(())
        })
    }

    pub(super) fn tree(&self, id: Option<Oid>) -> Result<Tree, Error> {
        let Some(id) = id else { return Ok(Tree::new()) };
        let db = self.store.object_database().map_err(boxed)?;
        Ok(self
            .snapshot_tree(&mut ReadSession::new(&db), id, None)?
            .leaves)
    }

    pub(super) fn snapshot_tree(
        &self,
        reader: &mut ReadSession<&ObjectDatabase>,
        id: Oid,
        previous: Option<&TreeSnapshot>,
    ) -> Result<TreeSnapshot, Error> {
        let root = self.checkout_root(reader, id)?;
        self.walk_checkout_tree(reader, root, false, previous)
    }

    /// Snapshot `id` and, at the same time, the merge base if it is known.
    /// Both reuse what they share with `previous`.
    #[allow(clippy::type_complexity)]
    pub(super) fn snapshot_pair(
        &self,
        reader: &mut ReadSession<&ObjectDatabase>,
        db: &ObjectDatabase,
        id: Oid,
        base: Option<Oid>,
        previous: &TreeSnapshot,
    ) -> Result<(TreeSnapshot, Option<Result<TreeSnapshot, Error>>), Error> {
        // A lazy fetch must stay in one session.
        let Some(base) = base.filter(|_| db.local_only() && !super::object::failpoint_active())
        else {
            return Ok((self.snapshot_tree(reader, id, Some(previous))?, None));
        };
        let io = crate::fsx::current_io_scope();
        let fsync_policy = crate::fsx::current_fsync_policy();
        let fsync_scope = crate::fsx::current_fsync_scope();
        std::thread::scope(|scope| {
            let worker = std::thread::Builder::new().spawn_scoped(scope, move || {
                let _guard = crate::fsx::enter_io_scope(io);
                let _policy = crate::fsx::enter_fsync_policy(fsync_policy);
                let _fscope = crate::fsx::enter_fsync_scope(fsync_scope);
                self.snapshot_tree(&mut ReadSession::new(db), base, Some(previous))
            })?;
            let target = self.snapshot_tree(reader, id, Some(previous))?;
            let base = worker
                .join()
                .map_err(|_| Error::UnsupportedCapability("tree reader panicked"))?;
            Ok((target, Some(base)))
        })
    }

    // Use the index as the old snapshot only after proving its root against
    // the commit. Staged changes, empty subtrees and noncanonical trees fall
    // back to the ordinary walk. Never bypass loose-object checks or sync.
    pub(super) fn indexed_snapshot(
        &self,
        reader: &mut ReadSession<&ObjectDatabase>,
        id: Oid,
        staged: &Tree,
    ) -> Result<TreeSnapshot, Error> {
        Ok(match self.index_directories(reader, id, staged, None)? {
            Ok(directories) => TreeSnapshot {
                leaves: staged.clone(),
                directories,
            },
            Err(walked) => walked,
        })
    }

    /// [`Self::indexed_snapshot`] that takes over `staged` and can start from
    /// its `trees`. Hands `staged` back unless it is exactly the snapshot.
    pub(super) fn integration_snapshot(
        &self,
        reader: &mut ReadSession<&ObjectDatabase>,
        id: Oid,
        staged: Tree,
        trees: Option<StagedTrees>,
    ) -> Result<(TreeSnapshot, Option<Tree>), Error> {
        Ok(match self.index_directories(reader, id, &staged, trees)? {
            Ok(directories) => (
                TreeSnapshot {
                    leaves: staged,
                    directories,
                },
                None,
            ),
            Err(walked) => (walked, Some(staged)),
        })
    }

    /// The trees that `staged` would be written as, unless it is too large or
    /// too deep to compare with a commit that way.
    pub(super) fn staged_trees(&self, staged: &Tree) -> Result<Option<StagedTrees>, Error> {
        if staged.is_empty()
            || staged.len() > TREE_ENTRY_LIMIT
            || staged.keys().any(|path| parents(path).count() >= 128)
        {
            return Ok(None);
        }
        let check = || validate_names(self, staged.keys().map(Vec::as_slice));
        let (directories, names) = std::thread::scope(|scope| {
            let worker = (staged.len() >= 4096 && !super::object::failpoint_active())
                .then(|| std::thread::Builder::new().spawn_scoped(scope, check).ok())
                .flatten();
            let directories = TreeSnapshot::index_directories(self.hash(), staged);
            let names = match worker {
                Some(worker) => worker
                    .join()
                    .unwrap_or(Err(Error::UnsupportedCapability("name check panicked"))),
                None => check(),
            };
            (directories, names)
        });
        let directories = directories?;
        if staged
            .len()
            .saturating_add(directories.len().saturating_sub(1))
            > TREE_ENTRY_LIMIT
        {
            return Ok(None);
        }
        Ok(Some(StagedTrees { directories, names }))
    }

    /// The directories of commit `id` if `staged` is its tree, or else the
    /// snapshot that a walk found. `trees` can hold the answer of
    /// [`Self::staged_trees`] for `staged`.
    fn index_directories(
        &self,
        reader: &mut ReadSession<&ObjectDatabase>,
        id: Oid,
        staged: &Tree,
        trees: Option<StagedTrees>,
    ) -> Result<Result<BTreeMap<Vec<u8>, Oid>, TreeSnapshot>, Error> {
        let root = self.checkout_root(reader, id)?;
        let trees = match trees {
            Some(trees) => Some(trees),
            None => self.staged_trees(staged)?,
        };
        if let Some(StagedTrees { directories, names }) = trees
            && directories.get(b"".as_slice()) == Some(&root)
        {
            names?;
            let objects = self.common.sub(b"objects")?;
            let mut sync = BTreeSet::new();
            let trees: BTreeSet<_> = directories.values().copied().collect();
            // Listing all 256 loose shards costs more than looking up
            // a moderate number of names.
            let list_shards = trees.len() > 4096 && !super::object::failpoint_active();
            let loose = if list_shards {
                None
            } else {
                Some(loose_objects(&objects, &trees)?)
            };
            let packed = packed_objects(reader, &trees)?;
            for oid in trees {
                if reader.replacement_oid(oid).map_err(boxed)? != oid {
                    return self.walk_checkout_tree(reader, root, false, None).map(Err);
                }
                let absent = match &loose {
                    Some(loose) => !loose.contains(&oid),
                    None => {
                        !reader.may_be_loose(oid)
                            || super::object::check_loose_path(&objects, &oid.into())?.is_none()
                    }
                };
                // Each ID was hashed above as a tree, so an object with
                // that name is one. Its delta chain needs no reading.
                if absent && packed.contains(&oid) {
                    continue;
                }
                let (object, loose) = reader.read_with_origin(oid).map_err(boxed)?;
                if object.kind != ObjectKind::Tree {
                    return Err(WorkflowError::Malformed("tree type").into());
                }
                if loose {
                    sync.insert(oid);
                }
            }
            self.sync_checkout_objects(sync)?;
            return Ok(Ok(directories));
        }
        self.walk_checkout_tree(reader, root, false, None).map(Err)
    }

    /// Diff the root trees of `old_id` and `new_id` directly by tree OID,
    /// skipping every identical subtree without touching untouched files.
    pub(super) fn diff_checkout_trees(
        &self,
        reader: &mut ReadSession<&ObjectDatabase>,
        old_id: Oid,
        new_id: Oid,
    ) -> Result<TreeDiff, Error> {
        let old_root = self.checkout_root(reader, old_id)?;
        let new_root = self.checkout_root(reader, new_id)?;
        let mut diff = TreeDiff {
            old_root,
            changed: BTreeMap::new(),
            new_dirs: BTreeMap::new(),
        };
        if old_root == new_root {
            return Ok(diff);
        }
        let policy = crate::bomb_guard::BombGuardPolicy::from_store(&self.store)?;
        let mut guard = crate::bomb_guard::DagTracker::new(policy, "checkout");
        let effective_limit = match policy.entry_cap() {
            Some(cap) => usize::try_from(cap).unwrap_or(usize::MAX),
            None => usize::MAX,
        };
        let old_root_id = crate::ObjectId::from(old_root);
        let new_root_id = crate::ObjectId::from(new_root);
        let hash = self.hash();
        let mut sync = BTreeSet::new();
        type DiffFrame = (Vec<u8>, Option<Oid>, Option<Oid>, usize);
        let mut queue: VecDeque<DiffFrame> =
            VecDeque::from([(Vec::new(), Some(old_root), Some(new_root), 0)]);
        let mut count = 0usize;
        let mut path_bytes = 0usize;
        let mut lanes = Vec::new();
        // Charge a bounded batch before fetching more siblings. A level may
        // name the same large subtree many times. Keep both sides together.
        while let Some(&(_, _, _, depth)) = queue.front() {
            if depth >= 128 {
                return Err(WorkflowError::Limit("checkout tree").into());
            }
            let (width, ids) = checkout_tree_batch(
                queue
                    .iter()
                    .take_while(|frame| frame.3 == depth)
                    .map(|frame| [frame.1, frame.2]),
                |id| reader.read_header(id).map(|(_, size)| size).map_err(boxed),
            )?;
            let payloads = read_level(reader, &mut lanes, &ids)?;
            let objects: BTreeMap<_, _> = ids.into_iter().zip(payloads).collect();
            for _ in 0..width {
                let (prefix, old_oid, new_oid, _) = queue
                    .pop_front()
                    .ok_or(WorkflowError::Malformed("checkout tree batch"))?;
                if let Some(id) = new_oid {
                    diff.new_dirs.insert(prefix.clone(), id);
                }
                let mut load_tree = |oid: Oid| -> Result<_, Error> {
                    let (object, loose) = objects
                        .get(&oid)
                        .ok_or(WorkflowError::Malformed("missing checkout tree"))?;
                    if *loose {
                        sync.insert(oid);
                    }
                    if object.kind != ObjectKind::Tree {
                        return Err(WorkflowError::Malformed("tree type").into());
                    }
                    Ok(object)
                };
                let old_obj = old_oid.map(&mut load_tree).transpose()?;
                let new_obj = new_oid.map(load_tree).transpose()?;
                let old_entries = match &old_obj {
                    Some(obj) => crate::inspection::decode_tree(&obj.data, self.hash())?,
                    None => Vec::new(),
                };
                let new_entries = match &new_obj {
                    Some(obj) => crate::inspection::decode_tree(&obj.data, self.hash())?,
                    None => Vec::new(),
                };
                let mode_bits = |mode: TreeMode| match mode {
                    TreeMode::File => 0o100644,
                    TreeMode::Executable => 0o100755,
                    TreeMode::Symlink => 0o120000,
                    TreeMode::Gitlink => 0o160000,
                    TreeMode::Tree => 0o040000,
                };
                let mut i = 0;
                let mut j = 0;
                while i < old_entries.len() || j < new_entries.len() {
                    let ord = match (old_entries.get(i), new_entries.get(j)) {
                        (Some(a), Some(b)) => {
                            if a.name == b.name {
                                std::cmp::Ordering::Equal
                            } else {
                                tree::compare(a, b)
                            }
                        }
                        (Some(_), None) => std::cmp::Ordering::Less,
                        (None, Some(_)) => std::cmp::Ordering::Greater,
                        (None, None) => break,
                    };
                    match ord {
                        std::cmp::Ordering::Equal => {
                            let old_e = &old_entries[i];
                            let new_e = &new_entries[j];
                            i += 1;
                            j += 1;
                            if old_e.mode == new_e.mode && old_e.oid == new_e.oid {
                                continue;
                            }
                            count += 1;
                            guard.charge_entries(1)?;
                            let path = join(&prefix, old_e.name);
                            path_bytes = path_bytes.saturating_add(path.len());
                            if count > effective_limit || path_bytes > INDEX_LIMIT {
                                return Err(WorkflowError::Limit("checkout tree").into());
                            }
                            if old_e.mode == TreeMode::Tree {
                                guard.on_tree_edge(
                                    old_root_id,
                                    old_e.oid.into(),
                                    hash,
                                    false,
                                    &mut |oid| {
                                        let obj = reader.read(oid.oid()).map_err(boxed)?;
                                        if obj.kind != ObjectKind::Tree {
                                            return Err(
                                                WorkflowError::Malformed("tree type").into()
                                            );
                                        }
                                        Ok(obj.data)
                                    },
                                )?;
                            }
                            if new_e.mode == TreeMode::Tree {
                                guard.on_tree_edge(
                                    new_root_id,
                                    new_e.oid.into(),
                                    hash,
                                    false,
                                    &mut |oid| {
                                        let obj = reader.read(oid.oid()).map_err(boxed)?;
                                        if obj.kind != ObjectKind::Tree {
                                            return Err(
                                                WorkflowError::Malformed("tree type").into()
                                            );
                                        }
                                        Ok(obj.data)
                                    },
                                )?;
                            }
                            match (old_e.mode, new_e.mode) {
                                (TreeMode::Tree, TreeMode::Tree) => {
                                    queue.push_back((
                                        path,
                                        Some(old_e.oid),
                                        Some(new_e.oid),
                                        depth + 1,
                                    ));
                                }
                                (TreeMode::Tree, _) => {
                                    queue.push_back((
                                        path.clone(),
                                        Some(old_e.oid),
                                        None,
                                        depth + 1,
                                    ));
                                    diff.changed.insert(
                                        path,
                                        (
                                            None,
                                            Some(Leaf {
                                                mode: mode_bits(new_e.mode),
                                                oid: new_e.oid,
                                            }),
                                        ),
                                    );
                                }
                                (_, TreeMode::Tree) => {
                                    queue.push_back((
                                        path.clone(),
                                        None,
                                        Some(new_e.oid),
                                        depth + 1,
                                    ));
                                    diff.changed.insert(
                                        path,
                                        (
                                            Some(Leaf {
                                                mode: mode_bits(old_e.mode),
                                                oid: old_e.oid,
                                            }),
                                            None,
                                        ),
                                    );
                                }
                                _ => {
                                    diff.changed.insert(
                                        path,
                                        (
                                            Some(Leaf {
                                                mode: mode_bits(old_e.mode),
                                                oid: old_e.oid,
                                            }),
                                            Some(Leaf {
                                                mode: mode_bits(new_e.mode),
                                                oid: new_e.oid,
                                            }),
                                        ),
                                    );
                                }
                            }
                        }
                        std::cmp::Ordering::Less => {
                            let old_e = &old_entries[i];
                            i += 1;
                            count += 1;
                            guard.charge_entries(1)?;
                            let path = join(&prefix, old_e.name);
                            path_bytes = path_bytes.saturating_add(path.len());
                            if count > effective_limit || path_bytes > INDEX_LIMIT {
                                return Err(WorkflowError::Limit("checkout tree").into());
                            }
                            if old_e.mode == TreeMode::Tree {
                                guard.on_tree_edge(
                                    old_root_id,
                                    old_e.oid.into(),
                                    hash,
                                    false,
                                    &mut |oid| {
                                        let obj = reader.read(oid.oid()).map_err(boxed)?;
                                        if obj.kind != ObjectKind::Tree {
                                            return Err(
                                                WorkflowError::Malformed("tree type").into()
                                            );
                                        }
                                        Ok(obj.data)
                                    },
                                )?;
                                queue.push_back((path, Some(old_e.oid), None, depth + 1));
                            } else {
                                diff.changed.insert(
                                    path,
                                    (
                                        Some(Leaf {
                                            mode: mode_bits(old_e.mode),
                                            oid: old_e.oid,
                                        }),
                                        None,
                                    ),
                                );
                            }
                        }
                        std::cmp::Ordering::Greater => {
                            let new_e = &new_entries[j];
                            j += 1;
                            count += 1;
                            guard.charge_entries(1)?;
                            let path = join(&prefix, new_e.name);
                            path_bytes = path_bytes.saturating_add(path.len());
                            if count > effective_limit || path_bytes > INDEX_LIMIT {
                                return Err(WorkflowError::Limit("checkout tree").into());
                            }
                            if new_e.mode == TreeMode::Tree {
                                guard.on_tree_edge(
                                    new_root_id,
                                    new_e.oid.into(),
                                    hash,
                                    false,
                                    &mut |oid| {
                                        let obj = reader.read(oid.oid()).map_err(boxed)?;
                                        if obj.kind != ObjectKind::Tree {
                                            return Err(
                                                WorkflowError::Malformed("tree type").into()
                                            );
                                        }
                                        Ok(obj.data)
                                    },
                                )?;
                                queue.push_back((path, None, Some(new_e.oid), depth + 1));
                            } else {
                                diff.changed.insert(
                                    path,
                                    (
                                        None,
                                        Some(Leaf {
                                            mode: mode_bits(new_e.mode),
                                            oid: new_e.oid,
                                        }),
                                    ),
                                );
                            }
                        }
                    }
                }
            }
        }
        self.sync_checkout_objects(sync)?;
        Ok(diff)
    }

    fn checkout_root(
        &self,
        reader: &mut ReadSession<&ObjectDatabase>,
        id: Oid,
    ) -> Result<Oid, Error> {
        let object = reader.read(id).map_err(boxed)?;
        if object.kind != ObjectKind::Commit {
            return Err(WorkflowError::Malformed("commit type").into());
        }
        let mut header = headers(&object.data, b"tree ");
        let root = parse_oid(
            self.hash(),
            header
                .next()
                .ok_or(WorkflowError::Malformed("commit tree"))?,
        )?;
        if header.next().is_some() {
            return Err(WorkflowError::Malformed("duplicate commit tree").into());
        }
        self.sync_object(id)?;
        Ok(root)
    }

    pub(super) fn flatten_tree(&self, db: &ObjectDatabase, root: Oid) -> Result<Tree, Error> {
        Ok(self
            .walk_checkout_tree(&mut ReadSession::new(db), root, false, None)?
            .leaves)
    }

    pub(super) fn walk_checkout_tree(
        &self,
        reader: &mut ReadSession<&ObjectDatabase>,
        root: Oid,
        fresh: bool,
        previous: Option<&TreeSnapshot>,
    ) -> Result<TreeSnapshot, Error> {
        self.walk_checkout_tree_with_limits(
            reader,
            root,
            fresh,
            previous,
            TREE_ENTRY_LIMIT,
            INDEX_LIMIT,
        )
    }

    fn walk_checkout_tree_with_limits(
        &self,
        reader: &mut ReadSession<&ObjectDatabase>,
        root: Oid,
        fresh: bool,
        previous: Option<&TreeSnapshot>,
        entry_limit: usize,
        path_byte_limit: usize,
    ) -> Result<TreeSnapshot, Error> {
        if fresh {
            return self.walk_clone_tree_with_limits(reader, root, entry_limit, path_byte_limit);
        }
        let policy = crate::bomb_guard::BombGuardPolicy::from_store(&self.store)?;
        let mut guard = crate::bomb_guard::DagTracker::new(policy, "checkout");
        let entry_limit = match policy.entry_cap() {
            Some(cap) if entry_limit == TREE_ENTRY_LIMIT => {
                usize::try_from(cap).unwrap_or(usize::MAX)
            }
            None if entry_limit == TREE_ENTRY_LIMIT => usize::MAX,
            _ => entry_limit,
        };
        let root_id = crate::ObjectId::from(root);
        let hash = self.hash();
        let mut directories = Vec::new();
        let mut leaves = Vec::new();
        // Names that did not come from `previous`.
        let mut added = Vec::new();
        let mut sync = BTreeSet::new();
        const TREE_BATCH: usize = 32;
        let mut level = vec![(Vec::new(), root)];
        let mut count = 0usize;
        let mut path_bytes = 0usize;
        let mut depth = 0usize;
        let mut lanes = Vec::new();
        while !level.is_empty() {
            if depth >= 128 {
                return Err(WorkflowError::Limit("checkout tree").into());
            }
            depth += 1;
            if let Some(old) = previous {
                let mut remaining = Vec::with_capacity(level.len());
                for (prefix, oid) in level {
                    if old.directories.get(&prefix) != Some(&oid) {
                        remaining.push((prefix, oid));
                        continue;
                    }
                    // Checkout primes the index cache with the reused tree and
                    // all its descendants. The empty prefix includes the root.
                    let mut start = prefix.clone();
                    if !start.is_empty() {
                        directories.push((prefix, oid));
                        start.push(b'/');
                    }
                    for (name, &id) in old
                        .directories
                        .range(start.clone()..)
                        .take_while(|(name, _)| name.starts_with(&start))
                    {
                        if !name.is_empty() {
                            count += 1;
                            guard.charge_entries(1)?;
                            path_bytes = path_bytes.saturating_add(name.len());
                            if count > entry_limit || path_bytes > path_byte_limit {
                                return Err(WorkflowError::Limit("checkout tree").into());
                            }
                        }
                        directories.push((name.clone(), id));
                    }
                    for (name, &leaf) in old
                        .leaves
                        .range(start.clone()..)
                        .take_while(|(name, _)| name.starts_with(&start))
                    {
                        count += 1;
                        guard.charge_entries(1)?;
                        path_bytes = path_bytes.saturating_add(name.len());
                        if count > entry_limit || path_bytes > path_byte_limit {
                            return Err(WorkflowError::Limit("checkout tree").into());
                        }
                        leaves.push((name.clone(), leaf));
                    }
                }
                level = remaining;
            }
            if count > entry_limit || path_bytes > path_byte_limit {
                return Err(WorkflowError::Limit("checkout tree").into());
            }
            let mut next = Vec::new();
            // A level can reference the same large subtree thousands of
            // times. Decode and charge each batch before reading more.
            let mut pending = level.into_iter();
            while !pending.as_slice().is_empty() {
                if count > entry_limit || path_bytes > path_byte_limit {
                    return Err(WorkflowError::Limit("checkout tree").into());
                }
                let ids: Vec<_> = pending
                    .as_slice()
                    .iter()
                    .take(TREE_BATCH)
                    .map(|&(_, oid)| oid)
                    .collect();
                let objects = read_level(reader, &mut lanes, &ids)?;
                for ((prefix, oid), (object, loose)) in
                    pending.by_ref().take(ids.len()).zip(objects)
                {
                    if loose {
                        sync.insert(oid);
                    }
                    if object.kind != ObjectKind::Tree {
                        return Err(WorkflowError::Malformed("tree type").into());
                    }
                    for entry in crate::inspection::decode_tree(&object.data, hash)? {
                        count += 1;
                        guard.charge_entries(1)?;
                        let path = join(&prefix, entry.name);
                        path_bytes = path_bytes.saturating_add(path.len());
                        if count > entry_limit || path_bytes > path_byte_limit {
                            return Err(WorkflowError::Limit("checkout tree").into());
                        }
                        let mode = match entry.mode {
                            TreeMode::Tree => {
                                guard.on_tree_edge(
                                    root_id,
                                    entry.oid.into(),
                                    hash,
                                    true,
                                    &mut |id| {
                                        let obj = reader.read(id.oid()).map_err(boxed)?;
                                        if obj.kind != ObjectKind::Tree {
                                            return Err(
                                                WorkflowError::Malformed("tree type").into()
                                            );
                                        }
                                        Ok(obj.data)
                                    },
                                )?;
                                crate::bomb_guard::try_reserve_entries(&mut next, 1, "checkout")?;
                                next.push((path, entry.oid));
                                continue;
                            }
                            TreeMode::File => 0o100644,
                            TreeMode::Executable => 0o100755,
                            TreeMode::Symlink => 0o120000,
                            TreeMode::Gitlink => 0o160000,
                        };
                        let leaf = Leaf {
                            mode,
                            oid: entry.oid,
                        };
                        if previous.is_none_or(|old| !old.leaves.contains_key(&path)) {
                            crate::bomb_guard::try_reserve_entries(&mut added, 1, "checkout")?;
                            added.push(path.clone());
                        }
                        crate::bomb_guard::try_reserve_entries(&mut leaves, 1, "checkout")?;
                        leaves.push((path, leaf));
                    }
                    directories.push((prefix, oid));
                }
            }
            level = next;
        }
        // Collecting sorts the runs once instead of searching for each name.
        let leaves: Tree = leaves.into_iter().collect();
        let directories = directories.into_iter().collect();
        if previous.is_some() {
            validate_added_names(self, &leaves, added.iter().map(Vec::as_slice))?;
        } else {
            validate_names(self, leaves.keys().map(Vec::as_slice))?;
        }
        self.sync_checkout_objects(sync)?;
        Ok(TreeSnapshot {
            leaves,
            directories,
        })
    }

    fn walk_clone_tree_with_limits(
        &self,
        reader: &mut ReadSession<&ObjectDatabase>,
        root: Oid,
        entry_limit: usize,
        path_byte_limit: usize,
    ) -> Result<TreeSnapshot, Error> {
        let policy = crate::bomb_guard::BombGuardPolicy::from_store(&self.store)?;
        let mut guard = crate::bomb_guard::DagTracker::new(policy, "clone");
        let entry_limit = match policy.entry_cap() {
            Some(cap) if entry_limit == TREE_ENTRY_LIMIT => {
                usize::try_from(cap).unwrap_or(usize::MAX)
            }
            None if entry_limit == TREE_ENTRY_LIMIT => usize::MAX,
            _ => entry_limit,
        };
        let root_id = crate::ObjectId::from(root);
        let hash = self.hash();
        let mut leaves = BTreeMap::new();
        let mut sync = BTreeSet::new();
        let mut pending = vec![(Vec::new(), root, 0)];
        let mut count = 0usize;
        let mut path_bytes = 0usize;
        while let Some((prefix, oid, depth)) = pending.pop() {
            if depth >= 128 || count > entry_limit || path_bytes > path_byte_limit {
                return Err(WorkflowError::Limit("clone tree").into());
            }
            let (object, loose) = reader.read_with_origin(oid).map_err(boxed)?;
            if loose {
                sync.insert(oid);
            }
            if object.kind != ObjectKind::Tree {
                return Err(WorkflowError::Malformed("tree type").into());
            }
            for entry in crate::inspection::decode_tree(&object.data, hash)? {
                count += 1;
                guard.charge_entries(1)?;
                let path = join(&prefix, entry.name);
                path_bytes = path_bytes.saturating_add(path.len());
                if count > entry_limit || path_bytes > path_byte_limit {
                    return Err(WorkflowError::Limit("clone tree").into());
                }
                let mode = match entry.mode {
                    TreeMode::Tree => {
                        guard.on_tree_edge(root_id, entry.oid.into(), hash, true, &mut |id| {
                            let obj = reader.read(id.oid()).map_err(boxed)?;
                            if obj.kind != ObjectKind::Tree {
                                return Err(WorkflowError::Malformed("tree type").into());
                            }
                            Ok(obj.data)
                        })?;
                        crate::bomb_guard::try_reserve_entries(&mut pending, 1, "clone")?;
                        pending.push((path, entry.oid, depth + 1));
                        continue;
                    }
                    TreeMode::File => 0o100644,
                    TreeMode::Executable => 0o100755,
                    TreeMode::Symlink => 0o120000,
                    TreeMode::Gitlink => 0o160000,
                };
                leaves.insert(
                    path,
                    Leaf {
                        mode,
                        oid: entry.oid,
                    },
                );
            }
        }
        self.sync_checkout_objects(sync)?;
        Ok(TreeSnapshot {
            leaves,
            directories: BTreeMap::new(),
        })
    }

    /// Only for the private, unpublished destination of an unfiltered files
    /// clone. Use the tree walk that checks for gitlinks to plan large clones
    /// once. Existing worktrees still need a single preflight across all edits.
    pub(crate) fn checkout_fresh_clone(
        &self,
        repo: &crate::Repository,
        id: crate::ObjectId,
    ) -> Result<bool, Error> {
        const BATCH: usize = 2048;
        self.preflight()?;
        let db = self.store.object_database().map_err(boxed)?;
        let mut reader = ReadSession::new(&db);
        let commit = reader.read(id.oid()).map_err(boxed)?;
        if commit.kind != ObjectKind::Commit {
            return Err(WorkflowError::Malformed("clone commit type").into());
        }
        let mut header = headers(&commit.data, b"tree ");
        let root = parse_oid(
            self.hash(),
            header
                .next()
                .ok_or(WorkflowError::Malformed("commit tree"))?,
        )?;
        if header.next().is_some() {
            return Err(WorkflowError::Malformed("duplicate commit tree").into());
        }
        let target = self
            .walk_checkout_tree(&mut reader, root, true, None)?
            .leaves;
        if target.values().any(|leaf| leaf.mode == 0o160000) {
            return super::checkout_gitlink_clone(repo, id);
        }
        if target.len() <= BATCH
            || super::sparse_checkout::SparseWorking::for_local(self)?.is_some()
        {
            return Ok(false);
        }
        let breaks =
            validate_checkout_names(self, target.keys().map(Vec::as_slice), Some(&target))?;
        let wt = self.workdir()?;
        let guard_policy = crate::bomb_guard::BombGuardPolicy::from_store(&self.store)?;
        let available_space = if guard_policy.enforces_free_space() {
            wt.available_space()?
        } else {
            None
        };
        crate::bomb_guard::preflight_odb_write_bytes(
            guard_policy,
            "clone",
            target
                .values()
                .filter(|leaf| leaf.mode != 0o160000)
                .map(|leaf| leaf.oid),
            &HashMap::new(),
            &mut reader,
            available_space,
        )?;
        let shared_budget = Arc::new(crate::bomb_guard::LiveWriteBudget::new(
            guard_policy,
            "clone",
            available_space,
        ));
        let head = self.head()?;
        let snapshot = IndexSnapshot::read(&self.git)?;
        if snapshot.bytes().is_some() {
            return Err(WorkflowError::Conflict(b"index".to_vec()).into());
        }
        let donors = Donors::discover(self, wt, true)?;
        self.sync_object(id.oid())?;
        let bytes = crate::index_ext::policy::finish_with(
            &self.store,
            &self.git,
            None,
            tree_index(self, None, &target)?,
            crate::SplitRequest::Config,
            crate::UntrackedRequest::Config,
        )?;
        if bytes.len() > INDEX_LIMIT {
            return Err(WorkflowError::Limit("clone index").into());
        }
        let mut lock =
            super::LockFile::acquire_at(&self.git, b"index", crate::fsx::FsyncComponent::Index)?;
        snapshot.confirm(&self.git)?;
        self.check_head(&head, Some(id.oid()))?;
        lock.write_all(&bytes)?;
        lock.sync_content()?;
        drop(bytes);
        failpoint("reset.before-worktree")?;
        const BATCH_BYTES: usize = 4 * 1024 * 1024;
        const MAX_CACHED_BLOB: usize = 4 * 1024 * 1024;
        let empty = Tree::new();
        let mut remaining = target.iter().peekable();
        while remaining.peek().is_some() {
            let mut paths = BTreeSet::new();
            let mut images = Images::default();
            let mut loaded = 0usize;
            while let Some(&(path, &leaf)) = remaining.peek() {
                if paths.len() == BATCH || (!paths.is_empty() && breaks.contains(path.as_slice())) {
                    break;
                }
                remaining.next();
                paths.insert(path.clone());
                if leaf.mode != 0o120000 && !images.contains(leaf.oid) {
                    let (object, loose) = reader.read_with_origin(leaf.oid).map_err(boxed)?;
                    let change = checked_content(object, leaf)?;
                    if loose {
                        self.sync_object(leaf.oid)?;
                    }
                    let size = change.data.len();
                    if size <= MAX_CACHED_BLOB {
                        loaded += size;
                        images.cache_verified(leaf.oid, change.data);
                        if loaded >= BATCH_BYTES {
                            break;
                        }
                    } else {
                        // Drop oversized blobs (>4 MiB) so Checkout::plan and
                        // create_batch stream them directly instead of holding
                        // multi-megabyte buffers alongside the batch.
                        break;
                    }
                }
            }
            let plan = Checkout::plan_with_budget(
                self,
                Some(wt),
                &empty,
                &target,
                &paths,
                false,
                (&db, None),
                None,
                images,
                true,
                CheckoutMode::FreshClone,
                Some(Arc::clone(&shared_budget)),
            )?;
            lock.confirm_ownership()?;
            plan.create_batch(wt, donors.as_ref())?;
        }
        failpoint("reset.after-worktree")?;
        self.check_head(&head, Some(id.oid()))?;
        snapshot.confirm(&self.git)?;
        lock.publish_synced()?;
        failpoint("reset.after-index")?;
        Ok(true)
    }
}

pub(super) use rgit_kernel::merge::Entry as Leaf;

pub(super) type Tree = BTreeMap<Vec<u8>, Leaf>;

pub(super) struct TreeDiff {
    pub(super) old_root: Oid,
    pub(super) changed: BTreeMap<Vec<u8>, (Option<Leaf>, Option<Leaf>)>,
    pub(super) new_dirs: BTreeMap<Vec<u8>, Oid>,
}

/// Merge the two sorted streams once. Only changed names need storage
/// or subsequent lookups against a possibly different staging area.
pub(super) fn changed_paths(source: &Tree, target: &Tree) -> BTreeSet<Vec<u8>> {
    let mut changed = BTreeSet::new();
    let mut next = target.iter().peekable();
    for (path, leaf) in source {
        while let Some((added, _)) = next.next_if(|(name, _)| *name < path) {
            changed.insert(added.clone());
        }
        if next
            .next_if(|(name, _)| *name == path)
            .is_none_or(|(_, other)| other != leaf)
        {
            changed.insert(path.clone());
        }
    }
    changed.extend(next.map(|(path, _)| path.clone()));
    changed
}

/// The names only `source` has, and those only `target` has.
pub(super) fn exclusive_names<'a>(
    source: &'a Tree,
    target: &'a Tree,
) -> [Vec<(&'a Vec<u8>, &'a Leaf)>; 2] {
    let mut only = [Vec::new(), Vec::new()];
    let mut next = target.iter().peekable();
    for (path, leaf) in source {
        while let Some(added) = next.next_if(|(name, _)| *name < path) {
            only[1].push(added);
        }
        if next.next_if(|(name, _)| *name == path).is_none() {
            only[0].push((path, leaf));
        }
    }
    only[1].extend(next);
    only
}

pub(super) struct IndexSnapshot {
    pub(super) name: Vec<u8>,
    bytes: Option<Vec<u8>>,
    modified: std::time::SystemTime,
}

impl IndexSnapshot {
    pub(super) fn read(git: &Anchor) -> Result<Self, Error> {
        Self::read_at(git, b"index")
    }

    pub(super) fn read_at(git: &Anchor, name: &[u8]) -> Result<Self, Error> {
        let (file, meta) = match git.open_read(name) {
            Ok(opened) => opened,
            Err(error) if missing(&error) => {
                return Ok(Self {
                    name: name.to_vec(),
                    bytes: None,
                    modified: std::time::UNIX_EPOCH,
                });
            }
            Err(error) => return Err(error),
        };
        if meta.len > INDEX_LIMIT as u64 {
            return Err(WorkflowError::Limit("repository metadata").into());
        }
        let modified = file.metadata()?.modified()?;
        let mut bytes = Vec::with_capacity(meta.len as usize);
        file.take(INDEX_LIMIT as u64 + 1).read_to_end(&mut bytes)?;
        crate::store::count_work(|work| work.index_snapshot_bytes += bytes.len());
        if bytes.len() > INDEX_LIMIT {
            return Err(WorkflowError::Limit("repository metadata").into());
        }
        Ok(Self {
            name: name.to_vec(),
            bytes: Some(bytes),
            modified,
        })
    }

    pub(super) fn confirm(&self, git: &Anchor) -> Result<(), Error> {
        if Self::read_at(git, &self.name)?.bytes != self.bytes {
            return Err(WorkflowError::Conflict(self.name.clone()).into());
        }
        Ok(())
    }

    pub(super) fn bytes(&self) -> Option<&[u8]> {
        self.bytes.as_deref()
    }

    pub(super) fn into_bytes(self) -> Option<Vec<u8>> {
        self.bytes
    }

    pub(super) fn modified(&self) -> std::time::SystemTime {
        self.modified
    }

    /// Transfer the preimage to the checked view. Leave it available to
    /// the owned decoder when a split or sparse index needs expansion.
    pub(super) fn take_view(&mut self, repo: &LocalRepository) -> Result<Option<IndexView>, Error> {
        refuse_sparse_config(repo)?;
        repo.index_version(self.bytes())?;
        let Some(bytes) = self.bytes.take() else {
            return Ok(None);
        };
        match IndexView::read(bytes, repo.hash(), self.modified)? {
            Decoded::View(view) => Ok(Some(view)),
            Decoded::Sparse(bytes) => {
                self.bytes = Some(bytes);
                Ok(None)
            }
        }
    }

    /// The stage-zero leaves among `names`, without building the other rows.
    /// The whole index is still verified, and any row that
    /// [`check_integration_index`] refuses is refused here too.
    pub(super) fn into_leaves<'a>(
        mut self,
        repo: &LocalRepository,
        names: impl Iterator<Item = &'a [u8]>,
    ) -> Result<Tree, Error> {
        let Some(view) = self.take_view(repo)? else {
            return indexed_gitlinks(&self.decode(repo)?.entries, false);
        };
        if let Some(special) = (0..view.len()).find(|&row| !view.plain(row)) {
            return Err(if view.stage(special) != 0 {
                Error::UnmergedIndex
            } else {
                Error::UnsupportedCapability("special index entries")
            });
        }
        Ok(names
            .filter_map(|name| {
                let row = view.stage_zero(name)?;
                let leaf = Leaf {
                    mode: row.mode,
                    oid: row.id.oid(),
                };
                Some((name.to_vec(), leaf))
            })
            .collect())
    }

    pub(super) fn decode(&self, repo: &LocalRepository) -> Result<IndexState, Error> {
        self.decode_for_projection(repo, false)
    }

    pub(super) fn decode_for_projection(
        &self,
        repo: &LocalRepository,
        sparse: bool,
    ) -> Result<IndexState, Error> {
        if !sparse {
            refuse_sparse_config(repo)?;
        }
        let modified = self.modified;
        let hash = repo.hash();
        let mut index = match self.bytes() {
            Some(bytes) => crate::inspection::decode_index(bytes, hash, modified, Some(&repo.git))?,
            None => IndexState {
                fsmonitor: None,
                resolve_undo: Default::default(),
                cache_tree: Vec::new(),
                version: 2,
                hash,
                entries: Vec::new(),
                modified,
            },
        };
        if index.entries.iter().any(|entry| entry.mode == 0o040000) {
            if !sparse {
                return Err(Error::UnsupportedCapability("sparse index"));
            }
            index = crate::inspection::expand_sparse_index(
                index,
                &repo.store.local_object_database()?,
            )?;
        }
        index.version = repo.index_version(self.bytes())?;
        Ok(index)
    }
}

impl LocalRepository {
    pub(super) fn index_version(&self, current: Option<&[u8]>) -> Result<u8, Error> {
        let mut version = None;
        let mut many_files = None;
        for config in [self.store.worktree_config(), Some(self.store.config())]
            .into_iter()
            .flatten()
        {
            if version.is_none() {
                version = config
                    .get(b"index", None, b"version")
                    .map(|entry| entry.value.as_deref().unwrap_or_default());
            }
            if many_files.is_none() {
                many_files = config.boolean(b"feature", b"manyfiles").map_err(boxed)?;
            }
        }
        super::index::index_write_version(version, many_files == Some(true), current)
    }
}

fn refuse_sparse_config(repo: &LocalRepository) -> Result<(), Error> {
    for (section, key) in [
        (b"core".as_slice(), b"sparsecheckout".as_slice()),
        (b"index", b"sparse"),
    ] {
        for config in [Some(repo.store.config()), repo.store.worktree_config()]
            .into_iter()
            .flatten()
        {
            if config.boolean(section, key).map_err(boxed)? == Some(true) {
                return Err(Error::UnsupportedCapability("sparse index"));
            }
        }
    }
    Ok(())
}

pub(super) fn indexed(entries: &[StoredEntry]) -> Result<Tree, Error> {
    if entries.iter().any(|entry| entry.mode == 0o160000) {
        return Err(Error::UnsupportedCapability("special index entries"));
    }
    indexed_gitlinks(entries, false)
}

/// Stage-zero leaves for rm's content checks, plus paths with conflict stages.
/// The caller selects and encodes the retained rows from the original index.
pub(super) fn indexed_with_conflicts(
    entries: &[StoredEntry],
) -> Result<(Tree, BTreeSet<Vec<u8>>), Error> {
    let mut conflicted = BTreeSet::new();
    let mut map = BTreeMap::new();
    for entry in entries {
        if entry.stage != 0 {
            conflicted.insert(entry.path.clone());
            continue;
        }
        map.insert(
            entry.path.to_vec(),
            Leaf {
                mode: entry.mode,
                oid: entry.id.oid(),
            },
        );
    }
    Ok((map, conflicted))
}

// Path-limited operations can carry unrelated gitlinks through unchanged.
// Checkout validates selected gitlinks separately from regular file data.
pub(super) use indexed_gitlinks as indexed_projection;

pub(super) fn check_integration_index(entries: &[StoredEntry], sparse: bool) -> Result<(), Error> {
    for entry in entries {
        if entry.stage != 0 {
            return Err(Error::UnmergedIndex);
        }
        if entry.assume_valid || (entry.skip_worktree && !sparse) || entry.intent_to_add {
            return Err(Error::UnsupportedCapability("special index entries"));
        }
    }
    Ok(())
}

pub(super) fn indexed_gitlinks(entries: &[StoredEntry], sparse: bool) -> Result<Tree, Error> {
    check_integration_index(entries, sparse)?;
    let mut map = BTreeMap::new();
    for entry in entries {
        map.insert(
            entry.path.to_vec(),
            Leaf {
                mode: entry.mode,
                oid: entry.id.oid(),
            },
        );
    }
    Ok(map)
}

pub(super) fn encode_index(
    hash: HashKind,
    requested: u8,
    entries: &[Entry<'_>],
) -> Result<Vec<u8>, Error> {
    encode_index_with(hash, requested, entries, &[])
}

/// Encode an index that keeps resolve-undo `records` for the entries.
pub(super) fn encode_index_with(
    hash: HashKind,
    requested: u8,
    entries: &[Entry<'_>],
    records: &[rgit_kernel::resolve_undo::Record],
) -> Result<Vec<u8>, Error> {
    let mut body = encode_index_body(hash, requested, entries, records)?;
    body.extend_from_slice(crate::inspection::hash_bytes(hash, &body)?.as_slice());
    Ok(body)
}

/// Encode an index whose `TREE` extension names each directory that hashes to
/// one of the `known` trees, all of which must already be durable. Later
/// commands can then skip those directories, as after a C Git checkout.
pub(super) fn encode_index_with_trees(
    hash: HashKind,
    requested: u8,
    entries: &[Entry<'_>],
    known: &[crate::ObjectId],
) -> Result<Vec<u8>, Error> {
    let mut extra = Vec::new();
    if !known.is_empty() {
        let rows = entries.iter().map(|entry| crate::store::index::EntryRef {
            path: entry.path,
            mode: entry.stat[6],
            id: entry.oid.into(),
            stat: crate::inspection::Stat::default(),
            stage: entry.stage,
            assume_valid: entry.assume_valid,
            skip_worktree: entry.skip_worktree,
            intent_to_add: entry.intent_to_add,
        });
        let trees = crate::status::cache_tree::CacheTree::retained(rows, known, hash)?;
        extra.extend_from_slice(b"TREE");
        extra.extend_from_slice(
            &u32::try_from(trees.len())
                .map_err(|_| Error::UnsupportedCapability("cache-tree size"))?
                .to_be_bytes(),
        );
        extra.extend_from_slice(&trees);
    }
    // v4 must include TREE in the header digest before closing with EOIE.
    let mut body = encode_body_with_extensions(hash, requested, entries, &extra)?;
    body.extend_from_slice(crate::inspection::hash_bytes(hash, &body)?.as_slice());
    Ok(body)
}

pub(super) fn encode_index_body(
    hash: HashKind,
    requested: u8,
    entries: &[Entry<'_>],
    records: &[rgit_kernel::resolve_undo::Record],
) -> Result<Vec<u8>, Error> {
    let extra = crate::inspection::resolve_undo_extension(records, hash)?;
    encode_body_with_extensions(hash, requested, entries, &extra)
}

fn encode_body_with_extensions(
    hash: HashKind,
    requested: u8,
    entries: &[Entry<'_>],
    extra: &[u8],
) -> Result<Vec<u8>, Error> {
    let body = if requested == 4 {
        crate::inspection::encode_native_index_with_sparse(entries, requested, hash, false, extra)?
    } else {
        let extended = entries
            .iter()
            .any(|entry| entry.skip_worktree || entry.intent_to_add);
        let version = if requested == 3 || extended {
            Version::V3
        } else {
            Version::V2
        };
        let mut body = match index::encode_body(entries, version, hash) {
            Ok(body) => body,
            #[cfg(unix)]
            Err(rgit_kernel::KernelError::InvalidPath) => crate::inspection::encode_native_index(
                entries,
                if version == Version::V3 { 3 } else { 2 },
                hash,
            )?,
            Err(error) => return Err(error.into()),
        };
        body.extend_from_slice(extra);
        body
    };
    Ok(body)
}

pub(super) fn tree_index(
    repo: &LocalRepository,
    current: Option<&[u8]>,
    tree: &Tree,
) -> Result<Vec<u8>, Error> {
    tree_index_with(repo, current, tree, &[])
}

/// Encode a stage-zero tree projection that keeps resolve-undo `records`.
pub(super) fn tree_index_with(
    repo: &LocalRepository,
    current: Option<&[u8]>,
    tree: &Tree,
    records: &[rgit_kernel::resolve_undo::Record],
) -> Result<Vec<u8>, Error> {
    let entries = tree
        .iter()
        .map(|(path, leaf)| entry(path, *leaf))
        .collect::<Vec<_>>();
    encode_index_with(repo.hash(), repo.index_version(current)?, &entries, records)
}

pub(super) fn entry(path: &[u8], leaf: Leaf) -> Entry<'_> {
    let mut stat = [0; 10];
    stat[6] = leaf.mode;
    Entry {
        stat,
        oid: leaf.oid,
        stage: 0,
        assume_valid: false,
        skip_worktree: false,
        intent_to_add: false,
        path,
    }
}

/// The members of `ids` that have a loose file. Look up a large set from
/// several threads: each lookup is one independent system call.
pub(super) fn loose_objects(objects: &Anchor, ids: &BTreeSet<Oid>) -> Result<BTreeSet<Oid>, Error> {
    let find = |ids: &[Oid]| -> Result<Vec<Oid>, Error> {
        let mut found = Vec::new();
        for &id in ids {
            if super::object::check_loose_path(objects, &id.into())?.is_some() {
                found.push(id);
            }
        }
        Ok(found)
    };
    let ids: Vec<_> = ids.iter().copied().collect();
    let lanes = if super::object::failpoint_active() {
        1
    } else {
        std::thread::available_parallelism()
            .map_or(1, |n| n.get().min(4))
            .min(ids.len() / 128)
            .max(1)
    };
    let mut chunks = ids.chunks(ids.len().div_ceil(lanes).max(1));
    let first = chunks.next().unwrap_or_default();
    let io = crate::fsx::current_io_scope();
    std::thread::scope(|scope| {
        let mut workers = Vec::new();
        for chunk in chunks {
            let io = io.clone();
            workers.push(std::thread::Builder::new().spawn_scoped(scope, move || {
                let _guard = crate::fsx::enter_io_scope(io);
                find(chunk)
            })?);
        }
        let mut found = BTreeSet::from_iter(find(first)?);
        for worker in workers {
            found.extend(
                worker
                    .join()
                    .map_err(|_| Error::UnsupportedCapability("object lookup worker panicked"))??,
            );
        }
        Ok(found)
    })
}

/// One ordinary shared clone has the same anchored, read-only lookup
/// contract as the primary store. Avoid multiplying a whole alternate
/// graph by the lane count, and keep fetches and replacements serial.
fn parallel_checkout_reads(db: &ObjectDatabase) -> bool {
    !db.has_promisor() && !db.has_replacements() && db.alternate_count() <= 1
}

/// Share repeated subtrees within a batch. Never split an old/new pair,
/// even when that pair alone is larger than the read-ahead budget.
fn checkout_tree_batch(
    frames: impl Iterator<Item = [Option<Oid>; 2]>,
    mut size: impl FnMut(Oid) -> Result<u64, Error>,
) -> Result<(usize, Vec<Oid>), Error> {
    const BUDGET: u64 = 16 * 1024 * 1024;
    let mut ids = Vec::new();
    let mut width = 0;
    let mut bytes = 0u64;
    let mut measured = 0;
    for pair in frames.take(32) {
        let before = ids.len();
        for id in pair.into_iter().flatten() {
            if !ids.contains(&id) {
                ids.push(id);
            }
        }
        // The root pair and arbitrarily many aliases need no size reads.
        if ids.len() > 2 && ids.len() != before {
            for &id in &ids[measured..] {
                bytes = bytes.saturating_add(size(id)?);
                if bytes > BUDGET {
                    ids.truncate(before);
                    return Ok((width, ids));
                }
            }
            measured = ids.len();
        }
        width += 1;
    }
    Ok((width, ids))
}

#[test]
fn checkout_diff_charges_distinct_subtrees_before_read_ahead() -> Result<(), Error> {
    let pair = |n| [Some(Oid::Sha1([n; 20])), Some(Oid::Sha1([n + 1; 20]))];
    let (width, ids) =
        checkout_tree_batch(std::iter::repeat_n(pair(0), 32), |_| panic!("duplicate"))?;
    assert_eq!((width, ids.len()), (32, 2));
    for (mib, expected) in [(1, 8), (4, 2), (32, 1)] {
        let (width, ids) =
            checkout_tree_batch((0..32).map(|i| pair(2 * i)), |_| Ok(mib * 1024 * 1024))?;
        assert_eq!((width, ids.len()), (expected, 2 * expected));
    }
    Ok(())
}

/// Read the trees of one level, several at a time if there are enough. Their
/// objects are scattered over the pack, so a cold read spends its time waiting.
fn read_level<'a>(
    reader: &mut ReadSession<&'a ObjectDatabase>,
    lanes: &mut Vec<ReadSession<&'a ObjectDatabase>>,
    ids: &[Oid],
) -> Result<Vec<(crate::store::odb::Object, bool)>, Error> {
    fn read(
        reader: &mut ReadSession<&ObjectDatabase>,
        ids: &[Oid],
    ) -> Result<Vec<(crate::store::odb::Object, bool)>, Error> {
        ids.iter()
            .map(|&id| reader.read_with_origin(id).map_err(boxed))
            .collect()
    }
    let db = reader.source();
    // A lazy fetch must stay in one session.
    let count = if super::object::failpoint_active() || !parallel_checkout_reads(db) {
        1
    } else {
        reader.reader_lanes(8).min(ids.len() / 4).max(1)
    };
    if count == 1 {
        return read(reader, ids);
    }
    while lanes.len() + 1 < count {
        lanes.push(ReadSession::new(db));
    }
    let mut chunks = ids.chunks(ids.len().div_ceil(count));
    let first = chunks.next().unwrap_or_default();
    let io = crate::fsx::current_io_scope();
    std::thread::scope(|scope| {
        let mut workers = Vec::new();
        for (chunk, lane) in chunks.zip(lanes.iter_mut()) {
            let io = io.clone();
            workers.push(std::thread::Builder::new().spawn_scoped(scope, move || {
                let _guard = crate::fsx::enter_io_scope(io);
                read(lane, chunk)
            })?);
        }
        let mut objects = read(reader, first)?;
        for worker in workers {
            objects.extend(
                worker
                    .join()
                    .map_err(|_| Error::UnsupportedCapability("tree reader panicked"))??,
            );
        }
        Ok(objects)
    })
}

/// The members of `ids` that a local pack lists. Each is a lookup in an
/// unrelated part of the pack index, so waiting for one at a time costs far
/// more than the lookups themselves when the index is not in memory.
fn packed_objects(
    reader: &mut ReadSession<&ObjectDatabase>,
    ids: &BTreeSet<Oid>,
) -> Result<BTreeSet<Oid>, Error> {
    fn find(
        reader: &mut ReadSession<&ObjectDatabase>,
        ids: &[Oid],
        found: &mut Vec<Oid>,
    ) -> Result<(), Error> {
        for &id in ids {
            if reader.is_packed(id).map_err(boxed)? {
                found.push(id);
            }
        }
        Ok(())
    }
    // Neighbours in this order share pages, so keep each lane contiguous.
    let ids: Vec<_> = ids.iter().copied().collect();
    let (first, rest) = ids.split_at(ids.len().min(1));
    let mut found = Vec::with_capacity(ids.len());
    // The first lookup opens the catalog that bounds the number of readers.
    find(reader, first, &mut found)?;
    let lanes = if super::object::failpoint_active() {
        1
    } else {
        reader.reader_lanes(8).min(rest.len() / 128).max(1)
    };
    if lanes == 1 {
        find(reader, rest, &mut found)?;
        return Ok(found.into_iter().collect());
    }
    let db = reader.database();
    let io = crate::fsx::current_io_scope();
    std::thread::scope(|scope| {
        let mut workers = Vec::new();
        for chunk in rest.chunks(rest.len().div_ceil(lanes)) {
            let io = io.clone();
            workers.push(std::thread::Builder::new().spawn_scoped(scope, move || {
                let _guard = crate::fsx::enter_io_scope(io);
                let mut found = Vec::with_capacity(chunk.len());
                find(&mut ReadSession::new(db), chunk, &mut found)?;
                Ok::<_, Error>(found)
            })?);
        }
        for worker in workers {
            found.extend(
                worker
                    .join()
                    .map_err(|_| Error::UnsupportedCapability("object lookup worker panicked"))??,
            );
        }
        Ok(found.into_iter().collect())
    })
}

pub(super) fn validate_names<'a>(
    repo: &LocalRepository,
    names: impl Iterator<Item = &'a [u8]>,
) -> Result<(), Error> {
    validate_checkout_names(repo, names, None).map(drop)
}

/// [`validate_names`] for a tree in which only the `added` names are new.
/// All others already passed together.
pub(super) fn validate_added_names<'a>(
    repo: &LocalRepository,
    all: &Tree,
    added: impl Iterator<Item = &'a [u8]>,
) -> Result<(), Error> {
    if repo.store.settings().ignore_case || cfg!(windows) {
        // A new spelling can collide with any existing one.
        return validate_names(repo, all.keys().map(Vec::as_slice));
    }
    let added: Vec<_> = added.collect();
    for path in &added {
        validate_path(path)?;
    }
    match file_conflict(all, added.into_iter()) {
        Some(path) => Err(WorkflowError::ChangedPath(path.to_vec()).into()),
        None => Ok(()),
    }
}

/// The first name in `all` that is both a file and a directory, if every
/// such name involves one of the `added` ones.
pub(super) fn file_conflict<'a>(
    all: &Tree,
    added: impl Iterator<Item = &'a [u8]>,
) -> Option<&'a [u8]> {
    added
        .filter_map(|path| {
            parents(path)
                .find(|parent| all.contains_key(*parent))
                .or_else(|| map_has_child(path, all).then_some(path))
        })
        .min()
}

// Only a private, empty clone may share an on-disk directory between two
// spellings. Preserve both path byte strings in the index. Split before
// the second spelling so it observes the already-created parent normally.
// Never alias a leaf, a file and directory, or distinct attribute scopes.
fn validate_checkout_names<'a>(
    repo: &LocalRepository,
    names: impl Iterator<Item = &'a [u8]>,
    fresh: Option<&Tree>,
) -> Result<BTreeSet<&'a [u8]>, Error> {
    let mut breaks = BTreeSet::new();
    let mut files = HashSet::new();
    let mut directories = HashSet::new();
    let mut spellings = HashMap::new();
    for path in names {
        validate_path(path)?;
        let fold = |path: &[u8]| match std::str::from_utf8(path) {
            Ok(text) => text.to_lowercase().into_bytes(),
            Err(_) => path.to_ascii_lowercase(),
        };
        for part in parents(path).chain(std::iter::once(path)) {
            // Outside a private clone, seeing a second spelling always
            // fails. Repeated identical ancestors need no new case folding.
            if part != path && !directories.insert(part) && fresh.is_none() {
                continue;
            }
            if (repo.store.settings().ignore_case || cfg!(windows))
                && let Some(other) = spellings.insert(fold(part), part)
                && other != part
            {
                if part == path
                    || files.contains(other)
                    || fresh.is_none_or(|tree| {
                        [part, other]
                            .iter()
                            .any(|dir| tree.contains_key(&join(dir, b".gitattributes")))
                    })
                {
                    return Err(WorkflowError::ChangedPath(part.to_vec()).into());
                }
                breaks.insert(path);
            }
        }
        files.insert(path);
    }
    if let Some(path) = files.intersection(&directories).min() {
        return Err(WorkflowError::ChangedPath(path.to_vec()).into());
    }
    Ok(breaks)
}

struct Count(u64);

impl Write for Count {
    fn write(&mut self, data: &[u8]) -> std::io::Result<usize> {
        self.0 += data.len() as u64;
        Ok(data.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

// Keep small, authenticated outputs within a per-worker allowance.
// Larger files are streamed again on publication, never accumulated.
#[derive(Default)]
struct VerifiedBlob {
    bytes: Option<Vec<u8>>,
    loose: bool,
    size: u64,
}

impl Write for VerifiedBlob {
    fn write(&mut self, data: &[u8]) -> std::io::Result<usize> {
        self.size += data.len() as u64;
        if self.size > 256 * 1024 {
            self.bytes = None;
        }
        if let Some(bytes) = &mut self.bytes {
            bytes.extend_from_slice(data);
        }
        Ok(data.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

struct Change {
    #[cfg(target_os = "linux")]
    reuse_identical: bool,
    // A deferred regular file is resolved from the pinned object database
    // or the private image spool. Never interpret an empty blob as missing.
    deferred: bool,
    data: Vec<u8>,
    leaf: Leaf,
    clean_worktree: Option<(Oid, u64)>,
    smudged: bool,
    // A preflight-authenticated blob sent directly to publication.
    // Active LF attributes still constrain merge and reuse decisions.
    verified_verbatim: bool,
    /// The bytes are a local merge or a kept local edit, not a projection of
    /// `leaf.oid`. Its index row must never look clean.
    diverged: bool,
    // Keep the logical mode for index and patch consumers while writing a
    // regular target-text file on worktrees with link emulation enabled.
    emulate_link: bool,
}

impl Change {
    fn is_symlink(&self) -> bool {
        self.leaf.mode == 0o120000 && !self.emulate_link
    }

    fn defer(&mut self, id: Oid) {
        self.pin(id);
        self.deferred = !self.is_symlink();
    }

    fn spool(&mut self, repo: &LocalRepository, images: &mut Images) -> Result<(), Error> {
        let id = super::hash_object(repo.hash(), crate::ObjectKind::Blob, &self.data)?.oid();
        images.save(&repo.git, id, &self.data)?;
        self.verified_verbatim = false;
        self.clean_worktree = None;
        self.defer(id);
        Ok(())
    }

    fn image_id(&self, images: &Images) -> Option<Oid> {
        self.clean_worktree
            .map(|(id, _)| id)
            .filter(|&id| images.contains(id))
    }

    fn resolve(
        &self,
        reader: &mut ReadSession<&ObjectDatabase>,
        images: &Images,
    ) -> Result<Vec<u8>, Error> {
        if !self.deferred {
            return Ok(self.data.clone());
        }
        if let Some(id) = self.image_id(images) {
            return images.read(id);
        }
        Ok(content(reader, self.leaf)?.data)
    }

    fn len(&self) -> u64 {
        self.clean_worktree
            .map_or(self.data.len() as u64, |(_, len)| len)
    }

    fn pin(&mut self, oid: Oid) {
        if !self.is_symlink() {
            self.clean_worktree
                .get_or_insert((oid, self.data.len() as u64));
            self.data = Vec::new();
        }
    }

    fn new(leaf: Leaf, data: Vec<u8>) -> Self {
        Self {
            #[cfg(target_os = "linux")]
            reuse_identical: false,
            deferred: false,
            data,
            leaf,
            clean_worktree: None,
            smudged: false,
            verified_verbatim: false,
            diverged: false,
            emulate_link: false,
        }
    }
}

#[cfg(test)]
thread_local! {
    static CHILD_PROBES: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

// All descendants form a contiguous range beginning at "dir/".
// Starting at "dir" would also see earlier siblings such as "dir-".
fn has_child<'a>(dir: &[u8], lower_bound: impl FnOnce(Vec<u8>) -> Option<&'a Vec<u8>>) -> bool {
    lower_bound(join(dir, b"")).is_some_and(|path| {
        #[cfg(test)]
        CHILD_PROBES.set(CHILD_PROBES.get() + 1);
        super::branch::is_parent(dir, path)
    })
}

fn map_has_child<T>(dir: &[u8], paths: &BTreeMap<Vec<u8>, T>) -> bool {
    has_child(dir, |prefix| {
        paths.range(prefix..).next().map(|(path, _)| path)
    })
}

/// How many directories a small plan may keep open.
#[cfg(unix)]
const HELD_LIMIT: usize = 48;
type Held = BTreeMap<Vec<u8>, Anchor>;

pub(super) struct Checkout {
    invocation: Option<FileId>,
    db: ObjectDatabase,
    images: Images,
    write: BTreeMap<Vec<u8>, Change>,
    remove: BTreeSet<Vec<u8>>,
    // Destinations that resolve to a tracked source until its removal.
    case_moves: BTreeSet<Vec<u8>>,
    directories: BTreeSet<Vec<u8>>,
    // Every destination gitlink is protected. Only missing ones need creation.
    gitlinks: BTreeMap<Vec<u8>, bool>,
    replaced_modules: BTreeMap<Vec<u8>, (Anchor, Oid)>,
    observed: BTreeMap<Vec<u8>, Option<Meta>>,
    /// The observed directories of a small plan, kept open. Before one is
    /// used, its name has to lead to it again.
    held: Held,
    clean: BTreeMap<Vec<u8>, Change>,
    /// Stat data of the leaves this checkout installed, taken from the
    /// published inode. Filled by `apply`, possibly from several lanes.
    installed: std::sync::Mutex<BTreeMap<Vec<u8>, Meta>>,
    #[cfg(unix)]
    stamps: bool,
    trust_mode: bool,
    filter_attributes: bool,
    guard_policy: crate::bomb_guard::BombGuardPolicy,
    projected_bytes: u64,
    available_space_checked: bool,
    live_budget: Arc<crate::bomb_guard::LiveWriteBudget>,
}

pub(super) trait BlobSource {
    fn contains_key(&self, oid: &Oid) -> bool;
    fn load(&self, oid: Oid) -> Result<Option<Vec<u8>>, Error>;
}

impl BlobSource for BTreeMap<Oid, Vec<u8>> {
    fn contains_key(&self, oid: &Oid) -> bool {
        BTreeMap::contains_key(self, oid)
    }
    fn load(&self, oid: Oid) -> Result<Option<Vec<u8>>, Error> {
        Ok(self.get(&oid).cloned())
    }
}

impl BlobSource for BTreeMap<Oid, Arc<Vec<u8>>> {
    fn contains_key(&self, oid: &Oid) -> bool {
        BTreeMap::contains_key(self, oid)
    }
    fn load(&self, oid: Oid) -> Result<Option<Vec<u8>>, Error> {
        Ok(self.get(&oid).map(|data| data.to_vec()))
    }
}

impl BlobSource for Images {
    fn contains_key(&self, oid: &Oid) -> bool {
        self.contains(*oid)
    }
    fn load(&self, oid: Oid) -> Result<Option<Vec<u8>>, Error> {
        self.contains(oid).then(|| self.read(oid)).transpose()
    }
}

type CheckoutObjects<'a> = (&'a ObjectDatabase, Option<&'a dyn BlobSource>);

#[derive(PartialEq, Eq)]
enum CheckoutMode {
    Worktree,
    /// The caller applies the plan at once, which compares every preimage
    /// before its first change. Planning does not need to do so too.
    Immediate,
    OverwriteIgnored,
    /// Branch checkout whose caller runs `confirm(wt)` once under the
    /// worktree/index locks before journaling or mutating anything.
    WorktreeImmediate,
    OverwriteIgnoredImmediate,
    Merge,
    FastForward,
    SparseProjection,
    FreshClone,
}

/// Sorted paths keep each directory's children together. Hold just the
/// suffix of the active prefix, dropping siblings as we leave them. At
/// batch boundaries reopen from the root even if the next prefix matches.
#[derive(Default)]
struct CloneParents<'a> {
    stack: VecDeque<(&'a [u8], Anchor)>,
}

impl<'a> CloneParents<'a> {
    fn leave_until(&mut self, root: &Anchor, path: &[u8]) -> Result<(), Error> {
        while let Some((dir, held)) = self
            .stack
            .pop_back_if(|(dir, _)| !super::branch::is_parent(dir, path))
        {
            // Verify each directory binding once on departure, including
            // the link back to the root when deeper prefixes were evicted.
            let (parent, name) = self.stack.back().map_or((root, dir), |(prefix, parent)| {
                (parent, &dir[prefix.len() + 1..])
            });
            // The handle ID is available even on Windows, where meta() is unsupported.
            let id = held.id()?;
            if parent
                .lstat(name)?
                .is_none_or(|entry| entry.kind != Kind::Dir || entry.id != id)
            {
                return Err(WorkflowError::ChangedPath(dir.to_vec()).into());
            }
        }
        Ok(())
    }

    fn open<'b>(
        &'b mut self,
        root: &'b Anchor,
        path: &'a [u8],
        mut created: impl FnMut(&'a [u8], crate::fsx::FileId),
    ) -> Result<(&'b Anchor, &'a [u8]), Error> {
        const LIMIT: usize = 32;
        self.leave_until(root, path)?;
        let mut start = self.stack.back().map_or(0, |(dir, _)| dir.len() + 1);
        while let Some(slash) = path[start..].iter().position(|&byte| byte == b'/') {
            let parent = self.stack.back().map_or(root, |(_, dir)| dir);
            let end = start + slash;
            let name = &path[start..end];
            let new = parent.mkdir(name)?;
            let dir = parent.sub(name)?;
            if new {
                created(&path[..end], dir.id()?);
            }
            if dir.lstat(b".git")?.is_some() {
                return Err(Error::UnsupportedCapability(
                    "checkout into a nested repository",
                ));
            }
            if self.stack.len() == LIMIT {
                self.stack.pop_front();
            }
            self.stack.push_back((&path[..end], dir));
            start = end + 1;
        }
        Ok((
            self.stack.back().map_or(root, |(_, dir)| dir),
            &path[start..],
        ))
    }
}

impl Checkout {
    pub(super) fn new(
        repo: &LocalRepository,
        wt: Option<&Anchor>,
        source: &Tree,
        target: &Tree,
        paths: &BTreeSet<Vec<u8>>,
        require_clean: bool,
        db: &ObjectDatabase,
    ) -> Result<Self, Error> {
        Self::with_blobs(repo, wt, source, target, paths, require_clean, (db, None))
    }

    // Verify both sides together, with identical content read just once.
    // Only pure local blob streams participate. The ordinary planning
    // loops still handle all conversions, symlinks and object syncs.
    fn preflight_blobs(
        &self,
        db: &ObjectDatabase,
        mut ids: Vec<Oid>,
        per_lane: usize,
        budget: usize,
    ) -> Result<BTreeMap<Oid, VerifiedBlob>, Error> {
        let outputs: HashSet<crate::ObjectId> = self
            .write
            .values()
            .map(|c| crate::ObjectId::from(c.leaf.oid))
            .collect();
        let mut hints = ReadSession::new(db);
        if ids.len() >= 64 {
            hints.expect_long_walk();
        }
        // Pack ordering consults the primary catalog only. Sorting all
        // alternate misses by object ID destroys useful path locality.
        if per_lane >= 512 && db.local_only() {
            ids.sort_unstable();
            ids.dedup();
            hints.order_by_pack(&mut ids, || Ok::<_, Error>(()))?;
        } else {
            // Looking up every position first would wait for the same index
            // pages one at a time. Path order already keeps both versions of
            // a file, and so usually their shared delta base, together.
            let mut seen = HashSet::with_capacity(ids.len());
            ids.retain(|&id| seen.insert(crate::ObjectId::from(id)));
            if let Some(&first) = ids.first() {
                // Opening the catalog bounds the number of readers.
                hints.is_packed(first).map_err(boxed)?;
            }
        }
        let lanes = hints.reader_lanes(if cfg!(target_os = "macos") { 4 } else { 8 });
        drop(hints);
        let io = crate::fsx::current_io_scope();
        // Long walks retain 32 MiB of delta bases per reader. At high
        // parallelism use the ordinary 16 MiB / 256-entry cache instead.
        let long_walk = ids.len() >= 64 && lanes <= 4;
        #[cfg(all(feature = "failpoints", debug_assertions))]
        crate::fsx::observe_io("checkout-preflight", ids.len());
        let cursor = std::sync::atomic::AtomicUsize::new(0);
        let lanes = lanes.min(ids.len().div_ceil(per_lane)).max(1);
        let allow_preimage_header =
            !db.has_promisor() && !db.has_replacements() && !super::object::failpoint_active();
        let run_worker = || -> Result<Vec<(Oid, VerifiedBlob)>, Error> {
            let mut remaining = budget / lanes;
            let mut reader = ReadSession::new(db);
            if long_walk {
                reader.expect_long_walk();
            }
            let mut verified = Vec::new();
            let runs = std::iter::from_fn(|| {
                let run = cursor.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                ids.chunks((per_lane / 8).max(1)).nth(run)
            });
            for &id in runs.flatten() {
                let is_output = outputs.contains(&crate::ObjectId::from(id));
                if !is_output
                    && allow_preimage_header
                    && !reader.may_be_loose(id)
                    && let Ok((ObjectKind::Blob, size)) = reader.read_header(id)
                {
                    verified.push((
                        id,
                        VerifiedBlob {
                            bytes: None,
                            loose: false,
                            size,
                        },
                    ));
                    continue;
                }
                let mut blob = VerifiedBlob {
                    bytes: (remaining >= 64 * 1024 && is_output).then(Vec::new),
                    ..Default::default()
                };
                blob.loose = reader.checkout_blob(id, &mut blob).map_err(boxed)?;
                if let Some(data) = &blob.bytes {
                    if data.len() > remaining {
                        blob.bytes = None;
                    } else {
                        remaining -= data.len();
                    }
                }
                verified.push((id, blob));
            }
            Ok(verified)
        };
        std::thread::scope(|scope| {
            let mut workers = Vec::with_capacity(lanes);
            // Keep nearby versions in one reader, but distribute long delta
            // chains dynamically so no reader owns the entire slow tail.
            // Spawn all `lanes` workers so preflight reads stay evenly balanced
            // and separate from main-thread journal/write-phase ODB counters.
            for _ in 0..lanes {
                let io = io.clone();
                let run_worker = &run_worker;
                workers.push(std::thread::Builder::new().spawn_scoped(scope, move || {
                    let _guard = crate::fsx::enter_io_scope(io);
                    run_worker()
                })?);
            }
            let mut sizes = BTreeMap::new();
            for worker in workers {
                sizes.extend(
                    worker.join().map_err(|_| {
                        Error::UnsupportedCapability("checkout verifier panicked")
                    })??,
                );
            }
            Ok(sizes)
        })
    }

    pub(super) fn fast_forward(
        repo: &LocalRepository,
        wt: &Anchor,
        source: &Tree,
        target: &Tree,
        paths: &BTreeSet<Vec<u8>>,
        db: &ObjectDatabase,
    ) -> Result<Self, Error> {
        Self::plan(
            repo,
            Some(wt),
            source,
            target,
            paths,
            true,
            (db, None),
            None,
            Images::default(),
            true,
            CheckoutMode::FastForward,
        )
    }

    /// Batch and deduplicate large projections without enabling the
    /// case moves or filter policy specific to a branch transition.
    pub(super) fn sparse_projection(
        repo: &LocalRepository,
        wt: &Anchor,
        source: &Tree,
        target: &Tree,
        paths: &BTreeSet<Vec<u8>>,
        db: &ObjectDatabase,
    ) -> Result<Self, Error> {
        Self::plan(
            repo,
            Some(wt),
            source,
            target,
            paths,
            true,
            (db, None),
            None,
            Images::default(),
            true,
            CheckoutMode::SparseProjection,
        )
    }

    pub(super) fn with_blobs(
        repo: &LocalRepository,
        wt: Option<&Anchor>,
        source: &Tree,
        target: &Tree,
        paths: &BTreeSet<Vec<u8>>,
        require_clean: bool,
        objects: CheckoutObjects<'_>,
    ) -> Result<Self, Error> {
        Self::plan(
            repo,
            wt,
            source,
            target,
            paths,
            require_clean,
            objects,
            None,
            Images::default(),
            true,
            if objects.1.is_some() {
                CheckoutMode::Merge
            } else {
                CheckoutMode::Worktree
            },
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn raw(
        repo: &LocalRepository,
        wt: &Anchor,
        source: &Tree,
        target: &Tree,
        before: Option<&Tree>,
        paths: &BTreeSet<Vec<u8>>,
        images: Images,
        objects: CheckoutObjects<'_>,
        immediate: bool,
    ) -> Result<Self, Error> {
        Self::plan(
            repo,
            Some(wt),
            source,
            target,
            paths,
            true,
            objects,
            before,
            images,
            false,
            if immediate {
                CheckoutMode::Immediate
            } else {
                CheckoutMode::Worktree
            },
        )
    }

    /// Only branch checkout may opt into replacing ignored, untracked files.
    /// The same identity checks cover them as for tracked replacements.
    /// Like [`Self::branch`], skipping the pre-lock `plan.confirm(wt)` pass
    /// when failpoints are inactive because the caller runs `confirm(wt)` once
    /// under `worktrees_lock` + `index_lock` before journaling or mutating.
    pub(super) fn branch_immediate(
        repo: &LocalRepository,
        source: &Tree,
        target: &Tree,
        paths: &BTreeSet<Vec<u8>>,
        overwrite_ignored: bool,
        db: &ObjectDatabase,
    ) -> Result<Self, Error> {
        if super::object::failpoint_active() {
            return Self::branch(repo, source, target, paths, false, overwrite_ignored, db);
        }
        let wt = repo.workdir()?;
        let plan = Self::plan(
            repo,
            Some(wt),
            source,
            target,
            paths,
            true,
            (db, None),
            None,
            Images::default(),
            true,
            if overwrite_ignored {
                CheckoutMode::OverwriteIgnoredImmediate
            } else {
                CheckoutMode::WorktreeImmediate
            },
        )?;
        if !overwrite_ignored {
            plan.refuse_untracked_overwrites(source)?;
        }
        Ok(plan)
    }

    pub(super) fn branch(
        repo: &LocalRepository,
        source: &Tree,
        target: &Tree,
        paths: &BTreeSet<Vec<u8>>,
        force: bool,
        overwrite_ignored: bool,
        db: &ObjectDatabase,
    ) -> Result<Self, Error> {
        let wt = repo.workdir()?;
        let plan = Self::plan(
            repo,
            Some(wt),
            source,
            target,
            paths,
            !force,
            (db, None),
            None,
            Images::default(),
            true,
            if overwrite_ignored {
                CheckoutMode::OverwriteIgnored
            } else {
                CheckoutMode::Worktree
            },
        )?;
        if !overwrite_ignored {
            plan.refuse_untracked_overwrites(source)?;
        }
        #[cfg(target_os = "linux")]
        if force {
            let mut plan = plan;
            plan.reuse_identical_files(source);
            return Ok(plan);
        }
        Ok(plan)
    }

    /// Only forced projections of unchanged tracked regular files can
    /// retain an existing inode. Require the exact authenticated output
    /// identity/length and leave conversions, replacements and durability alone.
    #[cfg(target_os = "linux")]
    pub(super) fn reuse_identical_files(&mut self, source: &Tree) {
        if self.db.has_replacements()
            || crate::fsx::current_fsync_policy().should_sync(crate::fsx::FsyncComponent::Worktree)
        {
            return;
        }
        for (path, change) in &mut self.write {
            change.reuse_identical = !change.smudged
                && !change.diverged
                && matches!(change.leaf.mode, 0o100644 | 0o100755)
                && source.get(path) == Some(&change.leaf)
                && change
                    .clean_worktree
                    .is_some_and(|(id, _)| id == change.leaf.oid);
        }
    }

    /// Reconcile local (staged and unstaged) edits with the incoming branch.
    /// Handles clean 3-way merges, text conflicts, delete/modify conflicts,
    /// add/add conflicts, and binary conflicts without corrupting binary data.
    /// Pin each local preimage for the same content checks as a clean checkout.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn merge_local(
        &mut self,
        repo: &LocalRepository,
        old_tree: &Tree,
        source: &Tree,
        target: &Tree,
        paths: &BTreeSet<Vec<u8>>,
        db: &ObjectDatabase,
        label: &[u8],
    ) -> Result<BTreeMap<Vec<u8>, [Option<Leaf>; 3]>, Error> {
        let wt = repo.workdir()?;
        let projection = Projection::read(repo, wt, source, target, paths, (db, None), false)?;
        let conflict_style = match repo
            .store
            .config()
            .get(b"merge", None, b"conflictstyle")
            .and_then(|entry| entry.value.as_deref())
        {
            None => rgit_kernel::merge::ConflictStyle::Merge,
            Some(value) => rgit_kernel::merge::ConflictStyle::parse(value)
                .ok_or(Error::UnsupportedCapability("merge.conflictStyle value"))?,
        };
        let mut conflicts = BTreeMap::<Vec<u8>, [Option<Leaf>; 3]>::new();

        let mut reader = ReadSession::new(db);
        for path in paths {
            let base_opt = old_tree.get(path).copied();
            let staged_opt = source.get(path).copied();
            let chosen_opt = target.get(path).copied();
            // Gitlinks are projected by the child checkout, never as local blobs.
            if base_opt.is_some_and(|leaf| leaf.mode == 0o160000)
                || staged_opt.is_some_and(|leaf| leaf.mode == 0o160000)
                || chosen_opt.is_some_and(|leaf| leaf.mode == 0o160000)
            {
                continue;
            }
            let expected = match base_opt {
                Some(base) => {
                    let mut exp = content(&mut reader, base)?;
                    exp.emulate_link = base.mode == 0o120000 && !repo.store.settings().symlinks;
                    let rule = projection.for_path(path)?;
                    prepare_clean(repo, wt, &rule, path, &mut exp)?;
                    Some(exp)
                }
                None => None,
            };

            let local_image = if self.was_missing(path) {
                None
            } else {
                super::apply::image_at(wt, path, repo.hash(), false)?
            };

            match (base_opt, staged_opt, chosen_opt, local_image) {
                // Unchanged relative to old HEAD (neither staged nor worktree modified).
                (Some(base), Some(staged), _, Some(_))
                    if staged == base
                        && expected.as_ref().is_some_and(|exp| {
                            matches_content(wt, path, exp, self.trust_mode).unwrap_or(false)
                        }) =>
                {
                    if let Some(mut exp) = expected {
                        exp.pin(reader.replacement_oid(base.oid).map_err(boxed)?);
                        self.clean.insert(path.clone(), exp);
                    }
                    continue;
                }
                // Worktree deleted without staging (staged still equals base):
                // matches C Git checkout -m behavior (restores target version cleanly).
                (Some(base), Some(staged), Some(_), None) if staged == base => {
                    continue;
                }
                // Both target and local deleted the path.
                (Some(_), _, None, None) => {
                    continue;
                }
                // Staged deletion (or modified+deleted in worktree) vs target modification:
                // delete/modify conflict -> stage 1 = base, stage 2 = target, stage 3 = None;
                // worktree receives target's modified file.
                (Some(base), _, Some(chosen), None) => {
                    conflicts.insert(path.clone(), [Some(base), Some(chosen), None]);
                    continue;
                }
                // Target deleted path while local (staged or unstaged) modified it:
                // delete/modify conflict -> stage 1 = base, stage 2 = None, stage 3 = local;
                // preserve the local file in the worktree (remove from self.remove).
                (Some(base), _, None, Some((mut local, data))) => {
                    if !self.trust_mode && local.mode != 0o120000 {
                        local.mode = base.mode;
                    }
                    self.remove.remove(path);
                    let mut keep = Change::new(local, data.clone());
                    keep.smudged = true;
                    keep.diverged = true;
                    keep.spool(repo, &mut self.images)?;
                    self.write.insert(path.clone(), keep);
                    let mut preimage = Change::new(local, data);
                    preimage.pin(local.oid);
                    self.clean.insert(path.clone(), preimage);
                    conflicts.insert(path.clone(), [Some(base), None, Some(local)]);
                    continue;
                }
                // Local modified (or staged add) vs target present: 3-way merge or binary conflict.
                (base_opt, _, Some(_), Some((mut local, data))) => {
                    let Some(change) = self.write.get_mut(path) else {
                        return Err(WorkflowError::ChangedPath(path.clone()).into());
                    };
                    let ref_mode = base_opt.map_or(change.leaf.mode, |b| b.mode);
                    if !self.trust_mode && local.mode != 0o120000 {
                        local.mode = ref_mode;
                    }
                    if !matches!(ref_mode, 0o100644 | 0o100755)
                        || local.mode != ref_mode
                        || change.leaf.mode != ref_mode
                        || change.smudged
                        || self.filter_attributes
                    {
                        return Err(Error::UnsupportedCapability(
                            "checkout --merge requires plain text files with unchanged modes",
                        ));
                    }
                    let base_data = expected.as_ref().map_or(&[][..], |exp| exp.data.as_slice());
                    let chosen_data = change.resolve(&mut reader, &self.images)?;
                    let is_binary = [base_data, &chosen_data, &data]
                        .iter()
                        .any(|bytes| bytes.iter().take(8000).any(|&b| b == 0));
                    if is_binary {
                        // Record stages 1/2/3 without corrupting binary content;
                        // worktree keeps target's binary bytes (matching C Git).
                        conflicts.insert(path.clone(), [base_opt, Some(change.leaf), Some(local)]);
                        let mut preimage = Change::new(local, data);
                        preimage.pin(local.oid);
                        self.clean.insert(path.clone(), preimage);
                        continue;
                    }
                    let merged = super::merge::lines::file(
                        base_data,
                        &chosen_data,
                        &data,
                        &rgit_kernel::merge::FileOptions {
                            style: conflict_style,
                            favor: rgit_kernel::merge::Favor::None,
                            labels: [label, b"base", b"local"],
                            marker_width: 7,
                        },
                    )
                    .map_err(|_| WorkflowError::Limit("three-way line merge work"))?;
                    if merged.conflicts > 0 {
                        conflicts.insert(path.clone(), [base_opt, Some(change.leaf), Some(local)]);
                    }
                    let mut preimage = Change::new(local, data);
                    preimage.pin(local.oid);
                    self.clean.insert(path.clone(), preimage);
                    change.data = merged.output;
                    change.spool(repo, &mut self.images)?;
                    // Journal the physical worktree result separately from the
                    // destination blob, which remains in the index for clean merges.
                    change.smudged = true;
                    change.diverged = true;
                }
                // No base and no staged conflict to reconcile.
                (None, _, _, _) => continue,
            }
        }
        self.confirm(wt)?;
        // Every conflict stage must refer to a durable blob before the
        // index can be published (ADR-0003).
        let mut installs = crate::write::object::WriteReader::default();
        for (path, stages) in &conflicts {
            for leaf in [stages[0], stages[1]].into_iter().flatten() {
                repo.sync_object(leaf.oid)?;
            }
            if stages[2].is_some()
                && let Some(local) = self.clean.get(path)
            {
                let (image, data) = super::apply::image_at(wt, path, repo.hash(), false)?
                    .ok_or_else(|| WorkflowError::ChangedPath(path.clone()))?;
                if image.oid != local.leaf.oid {
                    return Err(WorkflowError::ChangedPath(path.clone()).into());
                }
                installs.install(&repo.common, repo.hash(), crate::ObjectKind::Blob, &data)?;
            }
        }
        Ok(conflicts)
    }

    #[allow(clippy::too_many_arguments)]
    fn plan(
        repo: &LocalRepository,
        wt: Option<&Anchor>,
        source: &Tree,
        target: &Tree,
        paths: &BTreeSet<Vec<u8>>,
        require_clean: bool,
        objects: CheckoutObjects<'_>,
        before_recovery: Option<&Tree>,
        images: Images,
        convert: bool,
        mode: CheckoutMode,
    ) -> Result<Self, Error> {
        Self::plan_with_budget(
            repo,
            wt,
            source,
            target,
            paths,
            require_clean,
            objects,
            before_recovery,
            images,
            convert,
            mode,
            None,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn plan_with_budget(
        repo: &LocalRepository,
        wt: Option<&Anchor>,
        source: &Tree,
        target: &Tree,
        paths: &BTreeSet<Vec<u8>>,
        require_clean: bool,
        objects: CheckoutObjects<'_>,
        before_recovery: Option<&Tree>,
        images: Images,
        convert: bool,
        mode: CheckoutMode,
        shared_budget: Option<Arc<crate::bomb_guard::LiveWriteBudget>>,
    ) -> Result<Self, Error> {
        // A gitlink identifies a foreign commit. Its directory belongs to
        // the child checkout and must never enter the blob or removal plans.
        let mut gitlinks = BTreeMap::new();
        let mut replaced_modules = BTreeMap::new();
        let mut empty_modules = BTreeSet::new();
        let mut source_files = std::borrow::Cow::Borrowed(source);
        let mut files = std::borrow::Cow::Borrowed(paths);
        for path in paths {
            let old = source.get(path);
            let new = target.get(path);
            if old.is_some_and(|leaf| leaf.mode == 0o160000)
                || new.is_some_and(|leaf| leaf.mode == 0o160000)
            {
                if let (Some(old), Some(new), Some(wt)) = (old, new, wt)
                    && old.mode == 0o160000
                    && matches!(new.mode, 0o100644 | 0o100755)
                {
                    if super::submodule::replaceable_checkout(
                        wt,
                        &repo.common,
                        path,
                        old.oid.into(),
                    )?
                    .is_some()
                    {
                        replaced_modules.insert(path.clone(), (repo.common.clone(), old.oid));
                    } else if wt.lstat(path)?.is_some() {
                        empty_modules.insert(path.clone());
                    }
                    // The old object is a foreign commit, never a blob.
                    source_files.to_mut().remove(path);
                    continue;
                }
                if old.into_iter().chain(new).any(|leaf| leaf.mode != 0o160000) {
                    return Err(Error::UnsupportedCapability("gitlink type change"));
                }
                files.to_mut().remove(path);
                if new.is_some() {
                    if let Some(wt) = wt {
                        for parent in parents(path) {
                            if wt.lstat(parent)?.is_none() {
                                break;
                            }
                            if wt.lstat(&join(parent, b".git"))?.is_some() {
                                return Err(WorkflowError::ChangedPath(parent.to_vec()).into());
                            }
                        }
                        if let Some(meta) = wt.lstat(path)? {
                            if meta.kind != Kind::Dir {
                                return Err(WorkflowError::ChangedPath(path.clone()).into());
                            }
                            gitlinks.insert(path.clone(), false);
                            continue;
                        }
                    }
                    gitlinks.insert(path.clone(), true);
                }
            }
        }
        let source = source_files.as_ref();
        let paths = files.as_ref();
        let (db, blobs) = objects;
        let config = repo.store.config();
        if convert && !paths.is_empty() {
            check_attribute_config(repo)?;
        }
        let guard_policy = crate::bomb_guard::BombGuardPolicy::from_store(&repo.store)?;
        let available_space =
            if mode != CheckoutMode::FreshClone && guard_policy.enforces_free_space() {
                wt.map(Anchor::available_space).transpose()?.flatten()
            } else {
                None
            };
        let live_budget = shared_budget.unwrap_or_else(|| {
            Arc::new(crate::bomb_guard::LiveWriteBudget::new(
                guard_policy,
                "checkout",
                available_space,
            ))
        });
        let mut plan = Self {
            invocation: None,
            db: db.checkout_reader(),
            images,
            write: BTreeMap::new(),
            remove: BTreeSet::new(),
            case_moves: BTreeSet::new(),
            directories: empty_modules,
            replaced_modules,
            gitlinks,
            observed: BTreeMap::new(),
            held: Held::new(),
            clean: BTreeMap::new(),
            installed: std::sync::Mutex::default(),
            // Raw plans never describe what they installed in an index.
            #[cfg(unix)]
            stamps: convert,
            filter_attributes: false,
            trust_mode: config
                .boolean(b"core", b"filemode")
                .map_err(boxed)?
                .unwrap_or(!cfg!(windows)),
            guard_policy,
            projected_bytes: 0,
            available_space_checked: mode == CheckoutMode::FreshClone || available_space.is_some(),
            live_budget,
        };
        if cfg!(windows)
            && repo.store.settings().symlinks
            && paths
                .iter()
                .any(|path| target.get(path).is_some_and(|leaf| leaf.mode == 0o120000))
        {
            return Err(Error::UnsupportedCapability("checkout symbolic links"));
        }
        let allow_filter = convert && filter::enabled();
        let (input_attrs, output_attrs) = if convert {
            checkout_attributes(
                repo,
                // A private clone has no untracked attribute sources. Use
                // the target tree even across checkout batch boundaries.
                wt.filter(|_| mode != CheckoutMode::FreshClone),
                source,
                target,
                paths,
                objects,
                mode == CheckoutMode::Merge,
                // Fast-forward does not run merge drivers. Resolve filters
                // only for paths actually read or written below.
                allow_filter || mode == CheckoutMode::FastForward,
            )?
        } else {
            Default::default()
        };
        plan.filter_attributes = input_attrs.has_filters() || output_attrs.has_filters();
        let conversion = convert
            .then(|| ConversionConfig::read(&repo.store))
            .transpose()?;
        let mut input_rules = BTreeMap::new();
        let mut output_rules = BTreeMap::new();
        // Refuse unsupported configured conversions before any promised
        // payload object is materialized. Attribute objects were read above.
        // Skip allocating per-path rules when neither `.gitattributes` nor
        // default conversion settings are active.
        if let Some(config) = conversion {
            let default_plain = !Conversion::new(config, &BTreeMap::new())?.active();
            let input_plain = default_plain && !input_attrs.affects_checkout();
            let output_plain = default_plain && !output_attrs.affects_checkout();
            if !input_plain || !output_plain {
                for path in paths {
                    if !input_plain
                        && require_clean
                        && source.get(path).is_some_and(|leaf| leaf.mode != 0o120000)
                    {
                        input_rules.insert(path.as_slice(), input_attrs.rule(config, path)?);
                    }
                    if !output_plain && target.get(path).is_some_and(|leaf| leaf.mode != 0o120000) {
                        output_rules.insert(path.as_slice(), output_attrs.rule(config, path)?);
                    }
                }
            }
        }
        if !allow_filter {
            filter::require_unconfigured(
                &repo.store,
                input_rules
                    .values()
                    .chain(output_rules.values())
                    .filter_map(|rule| rule.filter.as_ref()),
            )?;
        }
        db.prefetch(paths.iter().flat_map(|path| {
            [
                target.get(path),
                require_clean.then(|| source.get(path)).flatten(),
            ]
            .into_iter()
            .flatten()
            .filter(|leaf| {
                !plan.images.contains(leaf.oid)
                    && blobs.is_none_or(|blobs| !blobs.contains_key(&leaf.oid))
            })
            .map(|leaf| leaf.oid)
        }))
        .map_err(super::branch::boxed)?;

        // Plan names and modes first. A regular preimage or destination
        // needs only a physical identity and length for obstruction checks.
        for path in paths {
            if let Some(&leaf) = target.get(path) {
                plan.write
                    .insert(path.clone(), Change::new(leaf, Vec::new()));
            } else if source.contains_key(path) {
                plan.remove.insert(path.clone());
            }
            if require_clean && let Some(&leaf) = source.get(path) {
                plan.clean
                    .insert(path.clone(), Change::new(leaf, Vec::new()));
            }
        }
        if let Some(before) = before_recovery {
            plan.remove.extend(
                paths
                    .iter()
                    .filter(|path| before.contains_key(*path) && !target.contains_key(*path))
                    .cloned(),
            );
        }
        let must_match = if let Some(wt) = wt
            && mode != CheckoutMode::FreshClone
        {
            plan.observe(
                wt,
                source,
                require_clean,
                matches!(
                    mode,
                    CheckoutMode::OverwriteIgnored | CheckoutMode::OverwriteIgnoredImmediate
                )
                .then_some(repo),
                matches!(mode, CheckoutMode::Merge | CheckoutMode::FastForward)
                    && require_clean
                    && repo.store.settings().ignore_case,
            )?
        } else {
            BTreeSet::new()
        };
        let mut reader = ReadSession::new(db);
        if mode != CheckoutMode::FreshClone && !plan.write.is_empty() {
            let mut known_sizes = HashMap::new();
            for change in plan.write.values() {
                if let Some(cached) = plan.images.cached(change.leaf.oid) {
                    known_sizes.insert(crate::ObjectId::from(change.leaf.oid), cached.len() as u64);
                }
            }
            plan.projected_bytes = crate::bomb_guard::preflight_odb_write_bytes(
                plan.guard_policy,
                "checkout",
                plan.write.values().map(|change| change.leaf.oid),
                &known_sizes,
                &mut reader,
                available_space,
            )?;
        }
        let mut sync = BTreeSet::new();
        // Keep the in-memory blob cache tightly bounded so large distant
        // checkouts stream directly from the packfile instead of retaining
        // tens of MiB of payload buffers in RAM. Order large batches by pack
        // offset (`per_lane >= 512`) to minimize random pack window refills.
        let total_changes = plan.clean.len() + plan.write.len();
        let (threshold, per_lane, budget) = match mode {
            CheckoutMode::FastForward => (2048, 512, 8 * 1024 * 1024),
            CheckoutMode::SparseProjection if paths.len() >= 2048 => (2048, 512, 8 * 1024 * 1024),
            CheckoutMode::SparseProjection => (64, 32, 4 * 1024 * 1024),
            CheckoutMode::Merge => (64, 32, 8 * 1024 * 1024),
            CheckoutMode::Worktree
            | CheckoutMode::OverwriteIgnored
            | CheckoutMode::WorktreeImmediate
            | CheckoutMode::OverwriteIgnoredImmediate
                if convert =>
            {
                if total_changes >= 2048 {
                    (128, 512, 32 * 1024 * 1024)
                } else if total_changes >= 512 {
                    (128, 64, 16 * 1024 * 1024)
                } else {
                    (128, 32, 8 * 1024 * 1024)
                }
            }
            _ => (usize::MAX, 1, 0),
        };
        let mut verified = if plan.clean.len() + plan.write.len() >= threshold
            && parallel_checkout_reads(db)
            && (!super::object::failpoint_active() || batch_cut())
        {
            let mut ids: Vec<_> = [(&plan.clean, &input_rules), (&plan.write, &output_rules)]
                .into_iter()
                .flat_map(|(changes, rules)| {
                    changes.iter().filter_map(move |(path, change)| {
                        (change.leaf.mode != 0o120000
                            && blobs.is_none_or(|blobs| !blobs.contains_key(&change.leaf.oid))
                            && !rules
                                .get(path.as_slice())
                                .is_some_and(ConversionRule::needs_conversion))
                        .then_some((path, change.leaf.oid))
                    })
                })
                .collect();
            ids.sort_by_key(|&(path, _)| path);
            let ids = ids.into_iter().map(|(_, id)| id).collect();
            plan.preflight_blobs(db, ids, per_lane, budget)?
        } else {
            BTreeMap::new()
        };
        // A rename can use the same authenticated bytes as a preimage
        // and as an output. Share the bounded output cache across barriers.
        for (&id, blob) in &mut verified {
            if let Some(bytes) = blob.bytes.take() {
                plan.images.cache_verified(id, bytes);
            }
        }
        for (path, expected) in &mut plan.clean {
            let leaf = expected.leaf;
            // With only EOL normalization, cleaning either preserves the
            // bytes or shortens them. For equal lengths a full comparison
            // against the blob is therefore sufficient. A longer input
            // (e.g. CRLF) still takes the canonical conversion path.
            if leaf.mode != 0o120000
                && let Some(blob) = verified.get(&leaf.oid)
                && input_rules.get(path.as_slice()).is_none_or(|rule| {
                    !rule.active()
                        || (!rule.needs_conversion()
                            && blob.size <= filter::OUTPUT_LIMIT as u64
                            && plan
                                .observed
                                .get(path)
                                .is_some_and(|meta| meta.is_some_and(|m| m.len == blob.size)))
                })
            {
                expected.clean_worktree = Some((leaf.oid, blob.size));
                continue;
            }
            if leaf.mode != 0o120000
                && !input_rules
                    .get(path.as_slice())
                    .is_some_and(ConversionRule::active)
                && let Some(data) = plan.images.cached(leaf.oid)
            {
                expected.clean_worktree = Some((leaf.oid, data.len() as u64));
                continue;
            }
            let oid = if plan.images.contains(leaf.oid) {
                expected.data = plan.images.read(leaf.oid)?;
                leaf.oid
            } else if let Some(data) = blobs.map(|map| map.load(leaf.oid)).transpose()?.flatten() {
                expected.data = data;
                leaf.oid
            } else if leaf.mode != 0o120000
                && !input_rules
                    .get(path.as_slice())
                    .is_some_and(ConversionRule::active)
            {
                let mut count = Count(0);
                reader.checkout_blob(leaf.oid, &mut count).map_err(boxed)?;
                expected.clean_worktree =
                    Some((reader.replacement_oid(leaf.oid).map_err(boxed)?, count.0));
                continue;
            } else {
                *expected = content(&mut reader, leaf)?;
                reader.replacement_oid(leaf.oid).map_err(boxed)?
            };
            expected.emulate_link = leaf.mode == 0o120000 && !repo.store.settings().symlinks;
            if let (Some(wt), Some(rule)) = (wt, input_rules.get(path.as_slice())) {
                prepare_clean(repo, wt, rule, path, expected)?;
            }
            expected.pin(oid);
        }
        if let Some(wt) = wt
            && !matches!(
                mode,
                CheckoutMode::FreshClone
                    | CheckoutMode::Immediate
                    | CheckoutMode::WorktreeImmediate
                    | CheckoutMode::OverwriteIgnoredImmediate
            )
        {
            plan.confirm(wt)?;
        }
        let mut sizes = BTreeMap::new();
        for (path, change) in &mut plan.write {
            let leaf = change.leaf;
            let rule = output_rules.get(path.as_slice());
            if leaf.mode != 0o120000
                && !rule.is_some_and(ConversionRule::needs_conversion)
                && let Some(verified) = verified.get(&leaf.oid)
            {
                if verified.loose {
                    sync.insert(leaf.oid);
                }
                change.clean_worktree = Some((leaf.oid, verified.size));
                change.smudged = rule.is_some_and(ConversionRule::active);
                change.verified_verbatim = true;
                change.deferred = true;
                continue;
            }
            if (!convert
                || (mode == CheckoutMode::FreshClone && !rule.is_some_and(ConversionRule::active)))
                && leaf.mode != 0o120000
                && let Some(data) = plan.images.cached(leaf.oid)
            {
                change.clean_worktree = Some((leaf.oid, data.len() as u64));
                change.deferred = true;
                continue;
            }
            let provided = blobs.map(|map| map.load(leaf.oid)).transpose()?.flatten();
            if !convert && plan.images.contains(leaf.oid) {
                change.data = plan.images.read(leaf.oid)?;
                change.emulate_link = leaf.mode == 0o120000 && !repo.store.settings().symlinks;
                change.defer(leaf.oid);
            } else if let Some(data) = provided {
                change.data = data;
                change.emulate_link = leaf.mode == 0o120000 && !repo.store.settings().symlinks;
            } else if mode == CheckoutMode::FreshClone
                && leaf.mode != 0o120000
                && let Some(data) = plan.images.cached(leaf.oid)
            {
                change.data = data.to_vec();
                change.emulate_link = false;
            } else if leaf.mode == 0o120000 || rule.is_some_and(ConversionRule::active) {
                let (object, loose) = reader.read_with_origin(leaf.oid).map_err(boxed)?;
                *change = checked_content(object, leaf)?;
                change.emulate_link = leaf.mode == 0o120000 && !repo.store.settings().symlinks;
                if loose {
                    sync.insert(leaf.oid);
                }
            } else {
                let size = match sizes.entry(leaf.oid) {
                    std::collections::btree_map::Entry::Occupied(entry) => *entry.get(),
                    std::collections::btree_map::Entry::Vacant(entry) => {
                        let mut count = Count(0);
                        if reader.checkout_blob(leaf.oid, &mut count).map_err(boxed)? {
                            sync.insert(leaf.oid);
                        }
                        *entry.insert(count.0)
                    }
                };
                change.deferred = true;
                change.clean_worktree =
                    Some((reader.replacement_oid(leaf.oid).map_err(boxed)?, size));
            }
            if !change.deferred
                && let Some(rule) = rule
                && rule.builtin.active()
            {
                change.data = rule.builtin.checkout(std::mem::take(&mut change.data))?;
                change.smudged = true;
            }
            if mode != CheckoutMode::FreshClone && !change.deferred && !change.is_symlink() {
                change.spool(repo, &mut plan.images)?;
            }
        }
        drop(verified);
        drop(input_rules);
        // Keep process-filter delay support across paths, with a bounded
        // input batch and immediate spooling of each completed response.
        let mut filtered = output_rules
            .iter()
            .filter_map(|(&path, rule)| {
                if let Some(Attribute::Value(driver)) = &rule.filter {
                    Some((path, driver, rule.builtin.checkout_bom()))
                } else {
                    None
                }
            })
            .peekable();
        while filtered.peek().is_some() {
            let mut inputs = Vec::new();
            let mut total = 0;
            for (path, driver, retry) in filtered.by_ref().take(256) {
                let data = plan.write[path].resolve(&mut reader, &plan.images)?;
                total += data.len();
                inputs.push((path, driver, retry, data));
                if total >= 4 * 1024 * 1024 {
                    break;
                }
            }
            let requests = inputs.iter().map(|(path, driver, retry, data)| Smudge {
                path,
                driver: (*driver).clone(),
                input: data,
                retry_input: retry,
            });
            filter::smudge_each(&repo.store, requests, |path, data| {
                let change = plan
                    .write
                    .get_mut(path)
                    .ok_or(WorkflowError::Malformed("unplanned smudge path"))?;
                change.smudged |= change.resolve(&mut reader, &plan.images)? != data;
                change.data = data;
                if mode != CheckoutMode::FreshClone {
                    change.spool(repo, &mut plan.images)?;
                }
                Ok(())
            })?;
        }
        if let Some(wt) = wt {
            for path in must_match {
                if !matches_content(wt, &path, &plan.write[&path], plan.trust_mode)? {
                    return Err(WorkflowError::ChangedPath(path).into());
                }
            }
        }
        // Re-validate final post-conversion/post-smudge output sizes before
        // returning the plan so no worktree removal or creation begins if CRLF,
        // encoding, ident, or filter expansion pushed the checkout over budget.
        if mode != CheckoutMode::FreshClone && !plan.write.is_empty() {
            let mut final_bytes: u64 = 0;
            let mut final_saturated = false;
            for change in plan.write.values() {
                let (next, ov) = final_bytes.overflowing_add(change.len());
                if ov {
                    final_bytes = u64::MAX;
                    final_saturated = true;
                } else {
                    final_bytes = next;
                }
            }
            plan.projected_bytes = final_bytes;
            plan.guard_policy.check_write_budget(
                "checkout",
                final_bytes,
                final_saturated,
                available_space,
            )?;
        }
        drop(reader);
        repo.sync_checkout_objects(sync)?;
        Ok(plan)
    }

    pub(super) fn require_clean_tree(
        &mut self,
        repo: &LocalRepository,
        wt: &Anchor,
        source: &Tree,
        db: &ObjectDatabase,
    ) -> Result<(), Error> {
        let paths = source
            .iter()
            .filter(|(path, leaf)| leaf.mode != 0o160000 && !self.clean.contains_key(*path))
            .map(|(path, _)| path.clone())
            .collect();
        self.require_clean_paths(repo, wt, source, db, paths)
    }

    pub(super) fn require_clean_paths(
        &mut self,
        repo: &LocalRepository,
        wt: &Anchor,
        source: &Tree,
        db: &ObjectDatabase,
        paths: BTreeSet<Vec<u8>>,
    ) -> Result<(), Error> {
        let (attributes, _) = checkout_attributes(
            repo,
            Some(wt),
            source,
            source,
            &paths,
            (db, None),
            false,
            // Resolve each clean rule before deciding if a driver is needed.
            true,
        )?;
        let config = ConversionConfig::read(&repo.store)?;
        let mut rules = BTreeMap::new();
        for path in &paths {
            if source[path].mode != 0o120000 {
                rules.insert(path, attributes.rule(config, path)?);
            }
        }
        if !filter::enabled() {
            filter::require_unconfigured(
                &repo.store,
                rules.values().filter_map(|rule| rule.filter.as_ref()),
            )?;
        }
        // A filter attribute with no driver is identity. Avoid reading,
        // cloning and hashing the worktree twice for this common case.
        if rules
            .values()
            .any(|rule| matches!(rule.filter, Some(Attribute::Value(_))))
        {
            let config = filter::checkout_config(&repo.store)?;
            let drivers: BTreeSet<_> = config
                .entries()
                .iter()
                .filter(|entry| entry.section.as_ref() == b"filter")
                .filter_map(|entry| entry.subsection.as_deref())
                .collect();
            for rule in rules.values_mut() {
                if let Some(Attribute::Value(name)) = &rule.filter
                    && !drivers.contains(name.as_slice())
                {
                    rule.filter = None;
                }
            }
        }

        let mut reader = ReadSession::new(db);
        let mut retained = 0;
        let mut verified = BTreeMap::new();
        let objects = repo.common.sub(b"objects")?;
        for path in &paths {
            let leaf = source[path];
            let plain = rules.get(path).is_some_and(|rule| {
                !rule.builtin.active() && !matches!(rule.filter, Some(Attribute::Value(_)))
            });
            // The header supplies the comparison length without a separate
            // walk to stat each worktree leaf. Hash its bytes at every
            // barrier. Keep the full loose and replacement checks below.
            if plain
                && !verified.contains_key(&leaf.oid)
                && reader.replacement_oid(leaf.oid).map_err(boxed)? == leaf.oid
                && ((!super::object::failpoint_active() && !reader.may_be_loose(leaf.oid))
                    || super::object::check_loose_path(&objects, &leaf.oid.into())?.is_none())
            {
                let (kind, size) = reader.read_header(leaf.oid).map_err(boxed)?;
                if kind != ObjectKind::Blob {
                    return Err(WorkflowError::Malformed("checkout blob type").into());
                }
                verified.insert(
                    leaf.oid,
                    usize::try_from(size).map_err(|_| WorkflowError::Limit("checkout payloads"))?,
                );
            }
            if plain && let Some(&size) = verified.get(&leaf.oid) {
                let mut expected = Change::new(leaf, Vec::new());
                expected.clean_worktree = Some((leaf.oid, size as u64));
                self.clean.insert(path.clone(), expected);
                continue;
            }
            let mut expected = content(&mut reader, leaf)?;
            if plain && reader.replacement_oid(leaf.oid).map_err(boxed)? == leaf.oid {
                verified.insert(leaf.oid, expected.data.len());
            }
            expected.emulate_link =
                expected.leaf.mode == 0o120000 && !repo.store.settings().symlinks;
            if let Some(rule) = rules.get(path) {
                prepare_clean(repo, wt, rule, path, &mut expected)?;
            }
            // These paths are checked again under lock, never installed.
            // Keep small preimages for direct comparison, then pin only
            // the authenticated identity and length for regular files.
            if !expected.is_symlink() {
                if expected.clean_worktree.is_some()
                    || retained + expected.data.len() > 4 * 1024 * 1024
                {
                    expected.clean_worktree.get_or_insert((
                        reader.replacement_oid(leaf.oid).map_err(boxed)?,
                        expected.data.len() as u64,
                    ));
                    expected.data = Vec::new();
                } else {
                    retained += expected.data.len();
                }
            }
            self.clean.insert(path.clone(), expected);
        }
        drop(reader);
        self.confirm(wt)
    }

    pub(super) fn filter_attributes(&self) -> bool {
        self.filter_attributes
    }

    /// Reuse a blob only when the journal's physical preimage matches it.
    /// A clean comparison can normalize line endings or ignore mode changes.
    pub(super) fn clean_verified_regular(&self, path: &[u8]) -> Option<Leaf> {
        let expected = self.clean.get(path)?;
        let (raw, _) = expected.clean_worktree?;
        if expected.smudged || expected.diverged || raw != expected.leaf.oid {
            return None;
        }
        let Kind::File { executable } = self.observed.get(path)?.as_ref()?.kind else {
            return None;
        };
        let mode = if executable { 0o100755 } else { 0o100644 };
        (mode == expected.leaf.mode).then_some(expected.leaf)
    }

    pub(super) fn smudged(&self, path: &[u8]) -> Result<Option<Vec<u8>>, Error> {
        self.write
            .get(path)
            // A filter rule elsewhere in the tree makes the journal
            // private. It does not make verbatim blobs private images.
            .filter(|c| c.smudged && !c.verified_verbatim)
            .map(|change| change.resolve(&mut ReadSession::new(&self.db), &self.images))
            .transpose()
    }

    /// `bytes` with the stat data of every leaf `apply` installed, so that a
    /// raw stat comparison (`git diff-files`) finds them clean without
    /// reading them. As in C Git this includes symlinks and converted files,
    /// whose recorded size is that of the worktree file. The stat comes from
    /// the inode whose content was authenticated while it was written, so a
    /// later edit or replacement no longer matches it. Rows that stand for
    /// other content (conflict stages, local merges) are left alone.
    /// Patch the stat fields of installed files directly at their known record
    /// byte offsets in `bytes`, avoiding a second full index decode and recomputing
    /// the checksum incrementally from `view`'s verified prefix checkpoints.
    pub(super) fn patch_installed_at_offsets(
        &self,
        bytes: &mut [u8],
        hash: HashKind,
        view: &IndexView,
        offsets: &[(Vec<u8>, usize)],
        base_first_dirty: usize,
    ) -> Result<bool, Error> {
        let installed = self
            .installed
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if installed.is_empty() || offsets.is_empty() {
            return Ok(false);
        }
        let mut min_dirty = base_first_dirty;
        let mut patched = false;
        for (path, start) in offsets {
            let Some(change) = self.write.get(path) else {
                continue;
            };
            if change.diverged {
                continue;
            }
            let Some(meta) = installed.get(path) else {
                continue;
            };
            let stat = super::index::stat_of_meta(meta);
            super::index::stat::write_stat_at(bytes, *start, stat)?;
            min_dirty = min_dirty.min(*start);
            patched = true;
        }
        if patched {
            let body = bytes.len() - hash.byte_len();
            if bytes[body..].iter().any(|&b| b != 0) {
                let digest = view.updated_checksum_from(&bytes[..body], min_dirty)?;
                bytes[body..].copy_from_slice(digest.as_slice());
            }
        }
        Ok(patched)
    }

    pub(super) fn refreshed_index(
        &self,
        repo: &LocalRepository,
        bytes: &[u8],
    ) -> Result<Option<Vec<u8>>, Error> {
        let installed = self
            .installed
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if installed.is_empty() {
            return Ok(None);
        }
        super::index::stat::patch(bytes, repo.hash(), |row| {
            if row.stage != 0 || row.skip_worktree {
                return None;
            }
            let change = self.write.get(row.path)?;
            if change.diverged || change.leaf.mode != row.mode || change.leaf.oid != row.id.oid() {
                return None;
            }
            installed.get(row.path).map(super::index::stat_of_meta)
        })
    }

    /// [`Self::refreshed_index`] for an index that is otherwise unchanged.
    /// Publishing it makes the file newer, so rows that were racy against the
    /// old one must be proven or cleared here.
    pub(super) fn restamped_index(
        &self,
        repo: &LocalRepository,
        wt: &Anchor,
        bytes: &[u8],
        modified: std::time::SystemTime,
    ) -> Result<Option<Vec<u8>>, Error> {
        let Some(image) = self.refreshed_index(repo, bytes)? else {
            return Ok(None);
        };
        let mut racy =
            super::index::stat::Racy::new(Some(modified), repo.hash(), Some((wt, &repo.store)));
        let cleared = super::index::stat::patch(&image, repo.hash(), |row| {
            let carried = row.stage == 0
                && row.mode != 0o160000
                && !row.assume_valid
                && !row.skip_worktree
                && !row.intent_to_add
                && !self.write.contains_key(row.path);
            (carried && racy.must_smudge(row.path, &row.id, &row.stat)).then_some(
                crate::inspection::Stat {
                    size: 0,
                    ..row.stat
                },
            )
        })?;
        Ok(Some(cleared.unwrap_or(image)))
    }

    pub(super) fn projected_files(&self) -> impl Iterator<Item = (&[u8], Leaf, u64)> {
        self.write
            .iter()
            .map(|(path, change)| (path.as_slice(), change.leaf, change.len()))
    }

    pub(super) fn visit_files(
        &self,
        mut visit: impl FnMut(&[u8], Leaf, Vec<u8>) -> Result<(), Error>,
    ) -> Result<(), Error> {
        let mut reader = ReadSession::new(&self.db);
        for (path, change) in &self.write {
            visit(
                path,
                change.leaf,
                change.resolve(&mut reader, &self.images)?,
            )?;
        }
        Ok(())
    }

    /// Probe a level only after proving its parents are real, non-nested
    /// directories. Keep results in path order for the conflict checks.
    #[cfg(unix)]
    fn probe_paths(
        wt: &Anchor,
        paths: &[&[u8]],
        directories: bool,
    ) -> Result<Vec<Option<Meta>>, Error> {
        let lanes = checkout_lanes().min((paths.len() / 128).max(1));
        let mut chunks = paths.chunks(paths.len().div_ceil(lanes).max(1));
        let io = crate::fsx::current_io_scope();
        let run = |chunk: &[&[u8]]| -> Result<Vec<_>, Error> {
            let mut cache = crate::fsx::DirCache::new(wt);
            chunk
                .iter()
                .map(|path| {
                    let meta = cache.lstat_held(path)?;
                    if directories
                        && meta.is_some_and(|m| m.kind == Kind::Dir)
                        && cache.get_held(path)?.lstat(b".git")?.is_some()
                    {
                        return Err(Error::UnsupportedCapability(
                            "checkout into a nested repository",
                        ));
                    }
                    Ok(meta)
                })
                .collect()
        };
        std::thread::scope(|scope| {
            let first = chunks.next().unwrap_or_default();
            let mut workers = Vec::new();
            for chunk in chunks {
                let io = io.clone();
                workers.push(std::thread::Builder::new().spawn_scoped(scope, move || {
                    let _guard = crate::fsx::enter_io_scope(io);
                    run(chunk)
                })?);
            }
            let mut result = run(first)?;
            for worker in workers {
                result.extend(
                    worker.join().map_err(|_| {
                        Error::UnsupportedCapability("checkout observer panicked")
                    })??,
                );
            }
            Ok(result)
        })
    }

    #[cfg(unix)]
    fn observe_levels(&mut self, wt: &Anchor, paths: &[Vec<u8>]) -> Result<(), Error> {
        let mut levels = Vec::<BTreeSet<&[u8]>>::new();
        for path in paths {
            for (depth, parent) in parents(path).enumerate() {
                if depth == levels.len() {
                    levels.push(BTreeSet::new());
                }
                levels[depth].insert(parent);
            }
        }
        let accessible = |path: &[u8], observed: &BTreeMap<Vec<u8>, Option<Meta>>| {
            parents(path)
                .next_back()
                .is_none_or(|p| matches!(observed.get(p), Some(Some(m)) if m.kind == Kind::Dir))
        };
        for level in levels {
            let dirs: Vec<_> = level
                .into_iter()
                .filter(|p| accessible(p, &self.observed))
                .collect();
            let metas = Self::probe_paths(wt, &dirs, true)?;
            self.observed
                .extend(dirs.into_iter().map(<[u8]>::to_vec).zip(metas));
        }
        let leaves: Vec<_> = paths
            .iter()
            .map(Vec::as_slice)
            .filter(|p| !self.observed.contains_key(*p) && accessible(p, &self.observed))
            .collect();
        let metas = Self::probe_paths(wt, &leaves, false)?;
        self.observed
            .extend(leaves.into_iter().map(<[u8]>::to_vec).zip(metas));
        Ok(())
    }

    fn observe(
        &mut self,
        wt: &Anchor,
        source: &Tree,
        require_clean: bool,
        overwrite_ignored: Option<&LocalRepository>,
        allow_case_moves: bool,
    ) -> Result<BTreeSet<Vec<u8>>, Error> {
        // A retry can encounter a path already at its destination. Record
        // these exceptions and verify their projected content during preflight.
        let mut must_match = BTreeSet::new();
        let mut removed = BTreeMap::new();
        let mut listings = BTreeMap::<Vec<u8>, BTreeSet<Vec<u8>>>::new();
        let mut metadata = None;
        let mut ignored = |path: &[u8]| -> Result<bool, Error> {
            let Some(repo) = overwrite_ignored else {
                return Ok(false);
            };
            let rules = match &mut metadata {
                Some(rules) => rules,
                None => {
                    let (exclude, _) = super::index::read_info_metadata(&repo.common)?;
                    metadata.insert(super::index::MetadataSnapshot::new(
                        repo.store.settings().ignore_case,
                        exclude,
                        None,
                    ))
                }
            };
            rules.read_directory(wt, b"")?;
            for parent in parents(path) {
                rules.read_directory(wt, parent)?;
            }
            rules.is_ignored(path, false)
        };
        let paths = self
            .write
            .keys()
            .chain(&self.remove)
            .cloned()
            .collect::<Vec<_>>();
        // A snapshot belongs to one planning pass, which can keep its
        // directories open. Recheck it from the root at every confirm
        // barrier, and again before each mutation.
        let mut checked = HashSet::new();
        #[cfg(unix)]
        let small = paths.len() <= HELD_LIMIT;
        #[cfg(unix)]
        let prefetched = paths.len() >= 256
            && !super::object::failpoint_active()
            // A single directory already fits one handle cache. Splitting
            // its children across workers would reopen the same ancestors.
            && paths.iter().any(|path| parents(path).next_back() != parents(&paths[0]).next_back());
        #[cfg(not(unix))]
        let prefetched = false;
        #[cfg(unix)]
        if prefetched {
            self.observe_levels(wt, &paths)?;
        }
        #[cfg(unix)]
        let mut cache = crate::fsx::DirCache::new(wt);
        for path in paths {
            let mut blocked = false;
            for parent in parents(&path) {
                if checked.contains(parent) {
                    continue;
                }
                if self.observed.get(parent).is_some_and(Option::is_none) {
                    blocked = true;
                    break;
                }
                #[cfg(unix)]
                let meta = if prefetched {
                    *self
                        .observed
                        .get(parent)
                        .ok_or_else(|| WorkflowError::ChangedPath(parent.to_vec()))?
                } else {
                    cache.lstat_held(parent)?
                };
                #[cfg(not(unix))]
                let meta = observe(wt, parent)?;
                if !prefetched {
                    self.observed.insert(parent.to_vec(), meta);
                }

                match meta.map(|meta| meta.kind) {
                    Some(Kind::Dir) => {
                        #[cfg(unix)]
                        let nested = if prefetched {
                            None
                        } else {
                            let dir = cache.get_held(parent)?;
                            if small
                                && self.held.len() < HELD_LIMIT
                                && meta.is_some_and(|meta| dir.id().is_ok_and(|id| id == meta.id))
                            {
                                self.held.insert(parent.to_vec(), (*dir).clone());
                            }
                            dir.lstat(b".git")?
                        };
                        #[cfg(not(unix))]
                        let nested = wt.lstat(&join(parent, b".git"))?;
                        if nested.is_some() {
                            return Err(Error::UnsupportedCapability(
                                "checkout into a nested repository",
                            ));
                        }
                        checked.insert(parent.to_vec());
                    }
                    Some(Kind::File { .. } | Kind::Symlink)
                        if self.remove.contains(parent)
                            || (self.remove.contains(&path) && self.write.contains_key(parent)) =>
                    {
                        if !self.remove.contains(parent) {
                            must_match.insert(parent.to_vec());
                        }
                        blocked = true;
                        break;
                    }
                    None => {
                        blocked = true;
                        break;
                    }
                    _ => return Err(WorkflowError::ChangedPath(parent.to_vec()).into()),
                }
            }
            if blocked {
                continue;
            }
            #[cfg(unix)]
            let meta = if prefetched {
                *self
                    .observed
                    .get(&path)
                    .ok_or_else(|| WorkflowError::ChangedPath(path.clone()))?
            } else {
                cache.lstat_held(&path)?
            };
            #[cfg(not(unix))]
            let meta = observe(wt, &path)?;
            if !prefetched {
                self.observed.insert(path.clone(), meta);
            }

            match meta.map(|meta| meta.kind) {
                Some(Kind::Dir)
                    if self.replaced_modules.contains_key(&path)
                        || self.directories.contains(&path) => {}
                Some(Kind::Dir)
                    if self.write.contains_key(&path)
                        && (!source.contains_key(&path) || !require_clean) =>
                {
                    self.collect_obsolete_dirs(wt, &path)?;
                }
                Some(Kind::Dir)
                    if self.remove.contains(&path)
                        && (map_has_child(&path, &self.write) || map_has_child(&path, source)) => {}
                Some(Kind::File { .. } | Kind::Symlink) if source.contains_key(&path) => {}
                Some(Kind::File { .. }) if ignored(&path)? => {}
                Some(Kind::File { .. }) if allow_case_moves && self.write.contains_key(&path) => {
                    // On a folding filesystem both spellings can name the
                    // same leaf. Never mistake a second hard link for it.
                    if removed.is_empty() {
                        for old in &self.remove {
                            removed.insert(old.to_ascii_lowercase(), old.clone());
                        }
                    }
                    let conflict = || WorkflowError::ChangedPath(path.clone());
                    let old = removed
                        .get(&path.to_ascii_lowercase())
                        .ok_or_else(conflict)?;
                    let dir = parents(&path).next_back().unwrap_or_default();
                    if parents(old).next_back().unwrap_or_default() != dir
                        || !same_identity(meta, observe(wt, old)?)
                    {
                        return Err(conflict().into());
                    }
                    let names = match listings.entry(dir.to_vec()) {
                        std::collections::btree_map::Entry::Occupied(e) => e.into_mut(),
                        std::collections::btree_map::Entry::Vacant(e) => e.insert(
                            wt.read_dir_types(dir)?
                                .into_iter()
                                .map(|(name, _)| name)
                                .collect(),
                        ),
                    };
                    let offset = dir.len() + usize::from(!dir.is_empty());
                    if !names.contains(&old[offset..]) || names.contains(&path[offset..]) {
                        return Err(conflict().into());
                    }
                    self.case_moves.insert(path);
                }
                Some(Kind::File { .. } | Kind::Symlink)
                    if overwrite_ignored.is_none()
                        && !require_clean
                        && self.write.contains_key(&path) =>
                {
                    must_match.insert(path);
                }
                None => {}
                _ => return Err(WorkflowError::ChangedPath(path).into()),
            }
        }
        if !self.remove.is_empty()
            || !self.directories.is_empty()
            || !self.replaced_modules.is_empty()
        {
            let id = CHECKOUT_DIRECTORY.with_borrow(|cwd| {
                Anchor::open(cwd.as_deref().unwrap_or(Path::new(".")), Root::Worktree)?.id()
            })?;
            // Mandatory directory-to-file replacements run before optional
            // pruning. Refuse them here, before unlinking even the first leaf.
            for path in self.directories.iter().chain(self.replaced_modules.keys()) {
                if self
                    .observed
                    .get(path)
                    .is_some_and(|m| m.is_some_and(|m| m.id == id))
                {
                    return Err(WorkflowError::ChangedPath(path.clone()).into());
                }
            }
            self.invocation = Some(id);
        }
        Ok(must_match)
    }

    fn collect_obsolete_dirs(&mut self, wt: &Anchor, start: &[u8]) -> Result<(), Error> {
        let mut pending = vec![start.to_vec()];
        while let Some(dir) = pending.pop() {
            if !has_child(&dir, |prefix| self.remove.range(prefix..).next()) {
                return Err(WorkflowError::ChangedPath(dir).into());
            }
            for (leaf, kind) in wt.read_dir(&dir)? {
                let path = join(&dir, &leaf);
                match kind {
                    Kind::Dir => pending.push(path),
                    Kind::File { .. } | Kind::Symlink if self.remove.contains(&path) => {}
                    _ => return Err(WorkflowError::ChangedPath(path).into()),
                }
            }
            self.observed.insert(dir.clone(), observe(wt, &dir)?);
            self.directories.insert(dir);
        }
        Ok(())
    }

    pub(super) fn confirm(&self, wt: &Anchor) -> Result<(), Error> {
        // Merge the two sorted walks. For present regular preimages,
        // confirm_files already checks the opened handle's identity and
        // mode against this observation. Keep all ancestor, absence and
        // symlink checks, including the separate failpoint path.
        let mut clean = self.clean.iter().peekable();
        let separate = !cfg!(unix) || super::object::failpoint_active();
        let bindings = self.observed.iter().filter(|&(path, meta)| {
            if separate
                || !matches!(
                    meta,
                    Some(Meta {
                        kind: Kind::File { .. },
                        ..
                    })
                )
            {
                return true;
            }
            while clean.peek().is_some_and(|&(name, _)| name < path) {
                clean.next();
            }
            clean
                .peek()
                .is_none_or(|&(name, change)| name != path || change.is_symlink())
        });
        if self.observed.len() < 1024 || super::object::failpoint_active() {
            self.confirm_bindings(wt, bindings)?;
        } else {
            let entries: Vec<_> = bindings.collect();
            checkout_workers(&entries, |chunk| {
                self.confirm_bindings(wt, chunk.iter().copied())
            })?;
        }
        if self.clean.len() < 256 || super::object::failpoint_active() {
            return self.confirm_files(wt, self.clean.iter());
        }
        // A large integration can recheck the preimages several times.
        // Parallelize read-only comparisons within each barrier. Join in
        // path order before proceeding to the next publication step.
        let entries: Vec<_> = self.clean.iter().collect();
        checkout_workers(&entries, |chunk| {
            self.confirm_files(wt, chunk.iter().copied())
        })
    }

    fn confirm_bindings<'a>(
        &self,
        wt: &Anchor,
        entries: impl Iterator<Item = (&'a Vec<u8>, &'a Option<Meta>)>,
    ) -> Result<(), Error> {
        #[cfg(unix)]
        let mut cache = crate::fsx::DirCache::new(wt);
        for (path, expected) in entries {
            // The directory itself comes earlier in this walk.
            #[cfg(unix)]
            let current = match split_leaf(path) {
                (dir, leaf) if self.held.contains_key(dir) => self.held[dir].lstat(leaf)?,
                _ => cache.lstat_held(path)?,
            };
            #[cfg(not(unix))]
            let current = observe(wt, path)?;
            if !same_identity(*expected, current) {
                return Err(WorkflowError::ChangedPath(path.clone()).into());
            }
        }
        Ok(())
    }

    fn confirm_files<'a>(
        &self,
        wt: &Anchor,
        files: impl Iterator<Item = (&'a Vec<u8>, &'a Change)>,
    ) -> Result<(), Error> {
        #[cfg(unix)]
        let mut parents = crate::fsx::DirCache::new(wt);
        let mut scratch = Vec::new();
        for (path, expected) in files {
            let prior = self.observed.get(path);
            if prior.map_or_else(|| self.was_missing(path), Option::is_none) {
                continue;
            }
            #[cfg(unix)]
            let held;
            #[cfg(unix)]
            let (wt, name) = if let Some(pos) = path.iter().rposition(|&b| b == b'/')
                && !super::object::failpoint_active()
            {
                // Ancestors were checked in confirm_bindings. Check the
                // leaf identity on the same descriptor we read. Mutation
                // revalidates the complete directory chain separately.
                let dir = match self.held.get(&path[..pos]) {
                    Some(dir) => dir,
                    None => {
                        held = parents.get_held(&path[..pos])?;
                        &*held
                    }
                };
                (dir, &path[pos + 1..])
            } else {
                (wt, path.as_slice())
            };
            #[cfg(not(unix))]
            let name = path.as_slice();
            let matches = self.matches_preimage_buf(wt, name, expected, prior, &mut scratch)?;
            if !matches {
                return Err(WorkflowError::ChangedPath(path.clone()).into());
            }
        }
        Ok(())
    }

    fn matches_preimage_buf(
        &self,
        parent: &Anchor,
        name: &[u8],
        expected: &Change,
        prior: Option<&Option<Meta>>,
        scratch: &mut Vec<u8>,
    ) -> Result<bool, Error> {
        if expected.is_symlink() || super::object::failpoint_active() {
            return matches_content(parent, name, expected, self.trust_mode);
        }
        let crate::fsx::OpenRegular::File(file, meta) = parent.open_regular(name)? else {
            return Ok(false);
        };
        if prior.is_some_and(|prior| !same_identity(*prior, Some(meta))) {
            return Ok(false);
        }
        // Re-read live content on every check, even for a stat match.
        matches_regular_buf(
            file,
            meta,
            expected,
            self.trust_mode,
            Some(&self.images),
            scratch,
        )
    }

    pub(super) fn was_missing(&self, path: &[u8]) -> bool {
        if let Some(meta) = self.observed.get(path) {
            return meta.is_none();
        }
        parents(path).any(|parent| {
            self.observed
                .get(parent)
                .is_some_and(|observed| observed.is_none())
        })
    }

    pub(super) fn refuse_untracked_overwrites(&self, source: &Tree) -> Result<(), Error> {
        for path in self.write.keys() {
            if !source.contains_key(path)
                && self
                    .observed
                    .get(path)
                    .is_some_and(|observed| observed.is_some_and(|meta| meta.kind != Kind::Dir))
            {
                return Err(WorkflowError::ChangedPath(path.clone()).into());
            }
        }
        Ok(())
    }

    /// Only the private staging directory of a fresh clone is disposable.
    /// Exclusive creation protects every leaf, including case aliases. The
    /// caller syncs the index and publishes the entire directory at once.
    fn create_batch(&self, wt: &Anchor, donors: Option<&Donors>) -> Result<(), Error> {
        let mut parents = CloneParents::default();
        let mut reader = ReadSession::new(&self.db);
        let mut scratch = Vec::new();
        for (path, change) in &self.write {
            failpoint("checkout.before-leaf")?;
            let (parent, leaf) = parents.open(wt, path, |_, _| {})?;
            if change.is_symlink() {
                parent.symlink(&change.data, leaf)?;
            } else {
                let mut cloned = false;
                if let Some(donors) = donors {
                    let bytes: std::borrow::Cow<'_, [u8]> = if !change.deferred {
                        std::borrow::Cow::Borrowed(&change.data)
                    } else if let Some(cached) = self.images.cached(change.leaf.oid) {
                        std::borrow::Cow::Borrowed(cached)
                    } else {
                        std::borrow::Cow::Owned(change.resolve(&mut reader, &self.images)?)
                    };
                    if let Some(donor) =
                        donors.materialize(parent, leaf, path, change.leaf, &bytes, false)?
                    {
                        donors.record(parent, leaf, &donor);
                        cloned = true;
                    }
                }
                if !cloned {
                    let mode = if change.leaf.mode == 0o100755 {
                        0o777
                    } else {
                        0o666
                    };
                    let mut file = parent.create_new(leaf, mode)?;
                    self.write_content(&mut file, change, &mut reader, &mut scratch)?;
                }
            }
            failpoint("checkout.after-leaf")?;
        }
        parents.leave_until(wt, b"")?;
        if let Some(donors) = donors {
            donors.flush();
        }
        failpoint("clone.after-checkout-batch")
    }

    /// Publish the planned worktree changes. `donors` lets regular files be
    /// materialized as verified copy-on-write clones (decision 0011).
    pub(super) fn apply(&self, wt: &Anchor, donors: Option<&Donors>) -> Result<(), Error> {
        if !self.available_space_checked
            && self.projected_bytes > 0
            && self.guard_policy.enforces_free_space()
        {
            self.guard_policy.check_write_budget(
                "checkout",
                self.projected_bytes,
                false,
                wt.available_space()?,
            )?;
        }
        self.confirm(wt)?;
        self.apply_confirmed(wt, donors)
    }

    /// Choose the writer for a confirmed checkout or switch. Reset and
    /// worktree creation have independent donor selection policies.
    pub(super) fn apply_checkout_confirmed(
        &self,
        wt: &Anchor,
        donors: Option<&Donors>,
    ) -> Result<(), Error> {
        #[cfg(unix)]
        let donors = donors.filter(|d| !self.write.is_empty() && d.usable_for_checkout(wt));
        self.apply_confirmed(wt, donors)
    }

    /// [`Self::apply`] directly after [`Self::confirm`]. Each path is still
    /// compared again just before it changes.
    pub(super) fn apply_confirmed(
        &self,
        wt: &Anchor,
        donors: Option<&Donors>,
    ) -> Result<(), Error> {
        let result = self.apply_inner(wt, donors);
        if let Some(donors) = donors {
            donors.flush();
        }
        result.map_err(|source| {
            WorkflowError::Interrupted {
                stage: "worktree publication began; reset --hard to the desired commit to recover",
                source,
            }
            .into()
        })
    }

    fn apply_inner(&self, wt: &Anchor, donors: Option<&Donors>) -> Result<(), Error> {
        let remove = |paths: &[&Vec<u8>]| -> Result<(), Error> {
            #[cfg(unix)]
            let mut cache = crate::fsx::DirCache::new(wt);
            let mut hash_scratch = Vec::new();
            for &path in paths {
                if let Some(Some(expected)) = self.observed.get(path)
                    && expected.kind != Kind::Dir
                {
                    #[cfg(unix)]
                    let (parent, leaf) = {
                        let (dir, leaf) = split_leaf(path);
                        let parent = if dir.is_empty() {
                            wt.clone()
                        } else if cfg!(target_os = "linux") && !super::object::failpoint_active() {
                            (*cache.get_held(dir)?).clone()
                        } else {
                            cache.get(dir)?
                        };
                        if let Some(Some(meta)) = self.observed.get(dir)
                            && parent.id()? != meta.id
                        {
                            return Err(WorkflowError::ChangedPath(dir.to_vec()).into());
                        }
                        (parent, leaf)
                    };
                    #[cfg(not(unix))]
                    let (parent, leaf) = self.open_parent(wt, path)?;
                    #[cfg(not(unix))]
                    let parent = parent.as_ref().unwrap_or(wt);
                    #[cfg(unix)]
                    let parent = &parent;
                    let mut preimage_verified = false;
                    #[cfg(target_os = "linux")]
                    if !super::object::failpoint_active()
                        && matches!(expected.kind, Kind::File { .. })
                        && self.clean.contains_key(path)
                    {
                        let current = observe(parent, leaf)?;
                        if !same_identity(Some(*expected), current) {
                            return Err(WorkflowError::ChangedPath(path.clone()).into());
                        }
                        if current.is_some_and(|m| same_exact_meta(*expected, m)) {
                            preimage_verified = true;
                        }
                    }
                    if !preimage_verified {
                        if !self.clean.contains_key(path)
                            || expected.kind == Kind::Symlink
                            || super::object::failpoint_active()
                        {
                            require_identity(parent, leaf, Some(*expected))?;
                        }
                        self.confirm_leaf_buf(path, parent, leaf, &mut hash_scratch)?;
                    }
                    parent.unlink(leaf)?;
                    parent.sync_component(crate::fsx::FsyncComponent::Worktree)?;
                    failpoint("checkout.after-leaf")?;
                }
            }
            Ok(())
        };
        let paths: Vec<_> = self.remove.iter().collect();
        if cfg!(unix)
            && paths.len() >= 128
            && self.case_moves.is_empty()
            && !super::object::failpoint_active()
        {
            checkout_workers(&paths, remove)?;
        } else {
            remove(&paths)?;
        }
        for (path, (common, pin)) in &self.replaced_modules {
            require_identity(wt, path, self.observed[path])?;
            let current = super::submodule::replaceable_checkout(wt, common, path, (*pin).into())?
                .ok_or_else(|| WorkflowError::ChangedPath(path.clone()))?;
            super::submodule::clear_checkout(wt, path, current)?;
        }
        for path in self.directories.iter().rev() {
            let (parent, leaf) = self.open_parent(wt, path)?;
            let parent = parent.as_ref().unwrap_or(wt);
            require_identity(parent, leaf, self.observed[path])?;
            parent.rmdir(leaf)?;
            parent.sync_component(crate::fsx::FsyncComponent::Worktree)?;
        }
        #[cfg(unix)]
        let built = self.build_directories(wt, donors)?;
        #[cfg(not(unix))]
        let built = BTreeSet::<&[u8]>::new();
        let pending: Vec<_> = self
            .write
            .iter()
            .filter(|(path, _)| {
                built.is_empty() || !parents(path).any(|parent| built.contains(parent))
            })
            .collect();
        // Directories spanning sorted chunks must be created once.
        // All other new directories belong to a single worker.
        let parallel = (cfg!(any(target_os = "macos", target_os = "linux"))
            || (cfg!(windows) && pending.len() >= 256))
            && pending.len() >= 4
            && !super::object::failpoint_active()
            && self.case_moves.is_empty()
            && donors.is_none_or(|d| !d.has_donor());
        // A small checkout gains nothing from extra lanes, and donors are not
        // shared between threads. Either way a separate drive flush per file
        // would dominate, so stage bounded batches in one lane.
        #[cfg(unix)]
        let one_lane = !pending.is_empty()
            && self.case_moves.is_empty()
            && (batch_cut()
                || (!super::object::failpoint_active()
                    && (pending.len() < 64 || donors.is_some_and(Donors::has_donor))));
        #[cfg(not(unix))]
        let one_lane = false;
        if one_lane {
            #[cfg(unix)]
            {
                self.write_batches(wt, &pending, donors, BTreeMap::new(), 1)?;
            }
        } else if parallel {
            let lanes = checkout_lanes().min((pending.len() / 32).max(1));
            // Keep paths contiguous so every shared parent is still
            // created at a chunk boundary. Count the fixed cost of a
            // publication plus bounded payload work (inflate and write).
            let chunk_count = if pending.len() >= 512 {
                (lanes * 4).min(pending.len() / 32).max(lanes)
            } else {
                lanes
            };
            let weight = |change: &Change| {
                if pending.len() < 1024 {
                    1
                } else {
                    32 * 1024 + change.len().min(1024 * 1024)
                }
            };
            let total = pending.iter().map(|(_, c)| weight(c)).sum::<u64>();
            let target = total.div_ceil(chunk_count as u64);
            let mut chunks = Vec::with_capacity(chunk_count);
            let mut start = 0;
            let mut cost = 0;
            for (i, (_, change)) in pending.iter().enumerate() {
                cost += weight(change);
                if cost >= target {
                    chunks.push(&pending[start..=i]);
                    start = i + 1;
                    cost = 0;
                }
            }
            if start < pending.len() {
                chunks.push(&pending[start..]);
            }
            let mut shared = BTreeMap::new();
            for chunk in chunks.iter().skip(1) {
                publication_parent(wt, chunk[0].0, (&self.observed, &self.held), &mut shared)?;
            }
            let io = crate::fsx::current_io_scope();
            let fsync_policy = crate::fsx::current_fsync_policy();
            let fsync_scope = crate::fsx::current_fsync_scope();
            let next_chunk = std::sync::atomic::AtomicUsize::new(0);
            let active_lanes = lanes.min(chunks.len()).max(1);
            let run_worker = || -> Result<(), Error> {
                let mut created = shared.clone();
                #[cfg(unix)]
                let mut handles = Vec::new();
                #[cfg(unix)]
                let mut reader: Option<ReadSession<&ObjectDatabase>> = None;
                #[cfg(unix)]
                let mut scratch = Vec::new();
                #[cfg(unix)]
                let mut temp_name = Vec::with_capacity(48);
                #[cfg(unix)]
                let mut local_installed: Vec<(Vec<u8>, Meta)> = Vec::new();
                while let Some(chunk) = chunks
                    .get(next_chunk.fetch_add(1, std::sync::atomic::Ordering::Relaxed))
                    .copied()
                {
                    #[cfg(unix)]
                    if chunk.len() >= 16 {
                        self.write_batches_into(
                            wt,
                            chunk,
                            None,
                            &mut created,
                            &mut handles,
                            &mut reader,
                            &mut scratch,
                            &mut temp_name,
                            &mut local_installed,
                            active_lanes,
                        )?;
                        continue;
                    }
                    self.write_files(wt, chunk.iter().copied(), None, created.clone())?;
                }
                #[cfg(unix)]
                if !local_installed.is_empty() {
                    self.record_installed_batch(local_installed);
                }
                Ok(())
            };
            std::thread::scope(|scope| -> Result<(), Error> {
                let mut workers = Vec::with_capacity(active_lanes.saturating_sub(1));
                for _ in 1..active_lanes {
                    let io = io.clone();
                    let fsync_scope = fsync_scope.clone();
                    let run_worker = &run_worker;
                    workers.push(std::thread::Builder::new().spawn_scoped(scope, move || {
                        let _guard = crate::fsx::enter_io_scope(io);
                        let _policy = crate::fsx::enter_fsync_policy(fsync_policy);
                        let _fscope = crate::fsx::enter_fsync_scope(fsync_scope);
                        run_worker()
                    })?);
                }
                let mut first_err = run_worker().err();
                for worker in workers {
                    let res = worker
                        .join()
                        .map_err(|_| Error::UnsupportedCapability("checkout worker panicked"))?;
                    if first_err.is_none()
                        && let Err(err) = res
                    {
                        first_err = Some(err);
                    }
                }
                match first_err {
                    Some(err) => Err(err),
                    None => Ok(()),
                }
            })?;
        } else {
            self.write_files(wt, pending.iter().copied(), donors, BTreeMap::new())?;
        }
        for (path, &create) in &self.gitlinks {
            if create {
                super::submodule::ensure_gitlink(wt, path)?;
            }
        }
        self.prune_removed_parents(wt)
    }

    // Only try directories seen during preflight. The removal set includes
    // leaves already unlinked by an interrupted checkout, so replay can also
    // finish a partially pruned chain. Parents never includes the root.
    fn prune_removed_parents(&self, wt: &Anchor) -> Result<(), Error> {
        let candidates: BTreeSet<_> = self.remove.iter().flat_map(|path| parents(path)).collect();
        for path in candidates.into_iter().rev() {
            let Some(Some(expected)) = self.observed.get(path) else {
                continue;
            };
            // Mandatory directory-to-file replacements ran before installation.
            if expected.kind != Kind::Dir
                || self.directories.contains(path)
                || self.gitlinks.contains_key(path)
                || Some(expected.id) == self.invocation
            {
                continue;
            }
            let (parent, leaf) = self.open_parent(wt, path)?;
            let parent = parent.as_ref().unwrap_or(wt);
            require_identity(parent, leaf, Some(*expected))?;
            // Let the filesystem test emptiness atomically, including ignored
            // files and anything that appeared since the preflight.
            match parent.rmdir(leaf) {
                Ok(()) => parent.sync_component(crate::fsx::FsyncComponent::Worktree)?,
                // Failure to remove an optional parent is harmless. Keep
                // binding checks and any sync after a successful removal fatal.
                Err(Error::Io(err))
                    if matches!(
                        err.kind(),
                        std::io::ErrorKind::DirectoryNotEmpty
                            | std::io::ErrorKind::PermissionDenied
                    ) => {}
                Err(err) => return Err(err),
            }
        }
        Ok(())
    }

    #[cfg(unix)]
    fn write_content_lazy<'db>(
        &'db self,
        file: &mut File,
        change: &Change,
        reader: &mut Option<ReadSession<&'db ObjectDatabase>>,
        lanes: usize,
        scratch: &mut Vec<u8>,
    ) -> Result<(), Error> {
        if !change.deferred {
            self.live_budget.charge(change.data.len() as u64)?;
            file.write_all(&change.data)?;
            return Ok(());
        }
        if let Some(id) = change.image_id(&self.images) {
            if let Some(data) = self.images.cached(id) {
                self.live_budget.charge(data.len() as u64)?;
                file.write_all(data)?;
            } else {
                let data = self.images.read(id)?;
                self.live_budget.charge(data.len() as u64)?;
                file.write_all(&data)?;
            }
            return Ok(());
        }
        let reader = reader.get_or_insert_with(|| {
            let mut r = ReadSession::new(&self.db);
            if lanes <= 4 {
                r.expect_long_walk();
            }
            r
        });
        self.write_content(file, change, reader, scratch)
    }

    fn write_content(
        &self,
        file: &mut File,
        change: &Change,
        reader: &mut ReadSession<&ObjectDatabase>,
        scratch: &mut Vec<u8>,
    ) -> Result<(), Error> {
        if !change.deferred {
            self.live_budget.charge(change.data.len() as u64)?;
            file.write_all(&change.data)?;
        } else if let Some(id) = change.image_id(&self.images) {
            if let Some(data) = self.images.cached(id) {
                self.live_budget.charge(data.len() as u64)?;
                file.write_all(data)?;
            } else {
                let data = self.images.read(id)?;
                self.live_budget.charge(data.len() as u64)?;
                file.write_all(&data)?;
            }
        } else if change.len() <= 256 * 1024 {
            scratch.clear();
            reader
                .checkout_blob(change.leaf.oid, scratch)
                .map_err(boxed)?;
            self.live_budget.charge(scratch.len() as u64)?;
            file.write_all(scratch)?;
        } else {
            struct BudgetedFile<'a> {
                file: &'a mut File,
                budget: &'a crate::bomb_guard::LiveWriteBudget,
                refused: Option<Error>,
            }
            impl Write for BudgetedFile<'_> {
                fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
                    let req = buf.len() as u64;
                    if let Err(err) = self.budget.charge(req) {
                        self.refused = Some(err);
                        return Err(std::io::Error::other("bomb guard write limit exceeded"));
                    }
                    match self.file.write(buf) {
                        Ok(written) => {
                            self.budget.refund(req.saturating_sub(written as u64));
                            Ok(written)
                        }
                        Err(err) => {
                            self.budget.refund(req);
                            Err(err)
                        }
                    }
                }
                fn flush(&mut self) -> std::io::Result<()> {
                    self.file.flush()
                }
            }
            let mut budgeted = BudgetedFile {
                file,
                budget: &self.live_budget,
                refused: None,
            };
            let result = {
                let mut writer = std::io::BufWriter::with_capacity(64 * 1024, &mut budgeted);
                let res = reader.checkout_blob(change.leaf.oid, &mut writer);
                if res.is_ok() {
                    writer.flush().map_err(crate::store::Error::from)
                } else {
                    res.map(|_| ())
                }
            };
            if let Some(err) = budgeted.refused {
                return Err(err);
            }
            result.map_err(boxed)?;
        }
        Ok(())
    }

    /// Build each large directory that does not exist yet under a private
    /// name, then rename it into place. Nobody can see a file before it is
    /// complete, so the files need no private names of their own. Returns the
    /// directories that were published.
    #[cfg(unix)]
    fn build_directories(
        &self,
        wt: &Anchor,
        donors: Option<&Donors>,
    ) -> Result<BTreeSet<&[u8]>, Error> {
        const FEWEST: usize = 16;
        if self.write.len() < FEWEST
            || super::object::failpoint_active()
            || !self.case_moves.is_empty()
            || donors.is_some_and(Donors::has_donor)
            || crate::fsx::current_fsync_policy().should_sync(crate::fsx::FsyncComponent::Worktree)
        {
            return Ok(BTreeSet::new());
        }
        type Group<'a> = (&'a [u8], Vec<(&'a Vec<u8>, &'a Change)>);
        let mut groups: Vec<Group<'_>> = Vec::new();
        for (path, change) in &self.write {
            match groups.last_mut() {
                Some((dir, files)) if super::branch::is_parent(dir, path) => {
                    files.push((path, change));
                }
                _ => {
                    if let Some(dir) =
                        parents(path).find(|dir| matches!(self.observed.get(*dir), Some(None)))
                    {
                        groups.push((dir, vec![(path, change)]));
                    }
                }
            }
        }
        groups.retain(|(_, files)| files.len() >= FEWEST);
        // Each active directory can pin both its root and its parent.
        let batch = checkout_batch(crate::fsx::descriptor_limit(), checkout_lanes());
        let mut groups = groups.into_iter();
        let mut published = BTreeSet::new();
        while !groups.as_slice().is_empty() {
            let staged = groups
                .by_ref()
                .take(batch)
                .map(|(dir, files)| StagedDirectory::create(self, wt, dir, files))
                .collect::<Result<Vec<_>, _>>()?;
            self.fill_directories(&staged)?;
            for stage in staged {
                published.insert(stage.publish(self, wt)?);
            }
        }
        Ok(published)
    }

    #[cfg(unix)]
    fn fill_directories(&self, staged: &[StagedDirectory<'_>]) -> Result<(), Error> {
        const LANE: usize = 256;
        let jobs: Vec<_> = staged
            .iter()
            .flat_map(|stage| stage.files.chunks(LANE).map(move |files| (stage, files)))
            .collect();
        // Files created side by side contend for one volume lock on APFS.
        let lanes = if cfg!(target_os = "macos") {
            1
        } else {
            checkout_lanes().min(jobs.len())
        };
        let next = std::sync::atomic::AtomicUsize::new(0);
        let run = || -> Result<(), Error> {
            let mut reader = ReadSession::new(&self.db);
            if lanes <= 4 {
                reader.expect_long_walk();
            }
            let mut scratch = Vec::new();
            let mut local_installed: Vec<(Vec<u8>, Meta)> = Vec::new();
            while let Some(&(stage, files)) =
                jobs.get(next.fetch_add(1, std::sync::atomic::Ordering::Relaxed))
            {
                let mut parents = CloneParents::default();
                for &(path, change) in files {
                    let name = &path[stage.dir.len() + 1..];
                    let (parent, leaf) =
                        parents.open(&stage.root, name, |dir, id| stage.record(dir, id))?;
                    if change.is_symlink() {
                        parent.symlink(&change.data, leaf)?;
                        let meta = parent
                            .lstat(leaf)?
                            .filter(|m| m.kind == Kind::Symlink)
                            .ok_or_else(|| WorkflowError::ChangedPath(path.clone()))?;
                        stage.record(name, meta.id);
                        if self.stamps {
                            local_installed.push((path.clone(), meta));
                        }
                    } else {
                        let mode = if change.leaf.mode == 0o100755 {
                            0o777
                        } else {
                            0o666
                        };
                        let mut file = parent.create_new(leaf, mode)?;
                        stage.record(name, crate::fsx::file_id(&file)?);
                        self.write_content(&mut file, change, &mut reader, &mut scratch)?;
                        if self.stamps
                            && let Some(meta) = parent.lstat(leaf)?
                        {
                            local_installed.push((path.clone(), meta));
                        }
                    }
                }
                parents.leave_until(&stage.root, b"")?;
            }
            if !local_installed.is_empty() {
                self.record_installed_batch(local_installed);
            }
            Ok(())
        };
        if lanes < 2 {
            run()?;
        } else {
            let io = crate::fsx::current_io_scope();
            std::thread::scope(|scope| -> Result<(), Error> {
                let mut workers = Vec::new();
                for _ in 0..lanes {
                    let (io, run) = (io.clone(), &run);
                    workers.push(std::thread::Builder::new().spawn_scoped(scope, move || {
                        let _guard = crate::fsx::enter_io_scope(io);
                        run()
                    })?);
                }
                for worker in workers {
                    worker
                        .join()
                        .map_err(|_| Error::UnsupportedCapability("checkout worker panicked"))??;
                }
                Ok(())
            })?;
        }
        Ok(())
    }

    #[cfg(unix)]
    fn write_batches(
        &self,
        wt: &Anchor,
        files: &[(&Vec<u8>, &Change)],
        donors: Option<&Donors>,
        mut created: BTreeMap<Vec<u8>, Meta>,
        lanes: usize,
    ) -> Result<(), Error> {
        let mut handles = Vec::new();
        let mut reader: Option<ReadSession<&ObjectDatabase>> = None;
        let mut scratch = Vec::new();
        let mut temp_name = Vec::with_capacity(48);
        let mut local_installed: Vec<(Vec<u8>, Meta)> = Vec::new();
        self.write_batches_into(
            wt,
            files,
            donors,
            &mut created,
            &mut handles,
            &mut reader,
            &mut scratch,
            &mut temp_name,
            &mut local_installed,
            lanes,
        )?;
        if !local_installed.is_empty() {
            self.record_installed_batch(local_installed);
        }
        Ok(())
    }

    #[cfg(unix)]
    #[allow(clippy::too_many_arguments)]
    fn write_batches_into<'db>(
        &'db self,
        wt: &Anchor,
        files: &[(&Vec<u8>, &Change)],
        donors: Option<&Donors>,
        created: &mut BTreeMap<Vec<u8>, Meta>,
        handles: &mut Vec<(crate::fsx::FileId, Anchor)>,
        reader: &mut Option<ReadSession<&'db ObjectDatabase>>,
        scratch: &mut Vec<u8>,
        temp_name: &mut Vec<u8>,
        local_installed: &mut Vec<(Vec<u8>, Meta)>,
        lanes: usize,
    ) -> Result<(), Error> {
        struct TempGuard<'a> {
            parent: &'a Anchor,
            name: &'a [u8],
            id: Option<crate::fsx::FileId>,
            published: bool,
        }
        impl Drop for TempGuard<'_> {
            fn drop(&mut self) {
                if !self.published
                    && let Some(id) = self.id
                    && matches!(self.parent.lstat(self.name), Ok(Some(m)) if m.id == id)
                {
                    let _ = self.parent.unlink(self.name);
                }
            }
        }
        let cloning = donors.filter(|donors| donors.has_donor());
        let need_worktree_sync =
            crate::fsx::current_fsync_policy().should_sync(crate::fsx::FsyncComponent::Worktree);
        // When worktree fsync is off (default Git policy) and no CoW donor or
        // batch failpoint is active, publish each temp file in a single pass
        // so ancestor handles are validated once instead of twice per leaf.
        if !need_worktree_sync && !batch_cut() && cloning.is_none() {
            for &(path, change) in files {
                let (parent, leaf) = cached_publication_parent(
                    wt,
                    path,
                    (&self.observed, &self.held),
                    created,
                    handles,
                )?;
                let parent = parent.as_ref().unwrap_or(wt);
                let expected = self
                    .observed
                    .get(path)
                    .copied()
                    .flatten()
                    .filter(|m| m.kind != Kind::Dir);
                let preimage_checks_regular = expected
                    .is_some_and(|m| matches!(m.kind, Kind::File { .. }))
                    && self.clean.get(path).is_some_and(|c| !c.is_symlink())
                    && !self.was_missing(path)
                    && !change.is_symlink();
                if !preimage_checks_regular || {
                    #[cfg(target_os = "linux")]
                    {
                        change.reuse_identical
                    }
                    #[cfg(not(target_os = "linux"))]
                    {
                        false
                    }
                } {
                    require_identity(parent, leaf, expected)?;
                }
                #[cfg(target_os = "linux")]
                if change.reuse_identical
                    && let Some(meta) = expected
                    && matches!(meta.kind, Kind::File { .. })
                    && meta.len == change.len()
                    && let Ok((file, opened)) = parent.open_read(leaf)
                    && opened == meta
                    && let Ok(info) = file.metadata()
                    && std::os::unix::fs::MetadataExt::nlink(&info) == 1
                    && std::os::unix::fs::MetadataExt::mode(&info) == change.leaf.mode
                    && matches_regular(file, opened, change, true, Some(&self.images))?
                    && parent.lstat(leaf)? == expected
                {
                    self.confirm_leaf(path, parent, leaf)?;
                    if self.stamps {
                        local_installed.push((path.clone(), meta));
                    }
                    continue;
                }
                if change.is_symlink() {
                    self.confirm_leaf(path, parent, leaf)?;
                    let (_, meta) = publish_file(
                        parent,
                        leaf,
                        change,
                        expected,
                        None,
                        None,
                        None,
                        Some(&self.live_budget),
                    )?;
                    if self.stamps
                        && let Some(meta) = meta
                    {
                        local_installed.push((path.clone(), meta));
                    }
                    continue;
                }
                #[cfg(target_os = "linux")]
                let defer_preimage_confirm =
                    preimage_checks_regular && !super::object::failpoint_active();
                #[cfg(not(target_os = "linux"))]
                let defer_preimage_confirm = false;
                if !defer_preimage_confirm {
                    self.confirm_leaf_buf(path, parent, leaf, scratch)?;
                }
                write_checkout_temp_name(temp_name);
                let mode = if change.leaf.mode == 0o100755 {
                    0o777
                } else {
                    0o666
                };
                let mut file = parent.create_new(temp_name, mode)?;
                let id = crate::fsx::file_id(&file)?;
                let mut guard = TempGuard {
                    parent,
                    name: temp_name.as_slice(),
                    id: Some(id),
                    published: false,
                };
                self.write_content_lazy(&mut file, change, reader, lanes, scratch)?;
                let before = if self.stamps {
                    parent.lstat(guard.name)?.filter(|m| m.id == id)
                } else {
                    None
                };
                drop(file);
                if defer_preimage_confirm {
                    let current = observe(parent, leaf)?;
                    if !same_identity(expected, current) {
                        return Err(WorkflowError::ChangedPath(path.clone()).into());
                    }
                    if let (Some(exp), Some(cur)) = (expected, current)
                        && !same_exact_meta(exp, cur)
                    {
                        self.confirm_leaf_buf(path, parent, leaf, scratch)?;
                    }
                } else {
                    require_identity(parent, leaf, expected)?;
                }
                if expected.is_some() {
                    parent.replace_worktree(guard.name, leaf)?;
                } else {
                    parent.rename_noreplace(guard.name, leaf)?;
                }
                guard.published = true;
                if self.stamps
                    && let Some(meta) = installed_meta(before, parent.lstat(leaf)?)
                {
                    local_installed.push((path.clone(), meta));
                }
            }
            return Ok(());
        }
        let reader = reader.get_or_insert_with(|| {
            let mut r = ReadSession::new(&self.db);
            if files.len() >= 32 && lanes <= 4 {
                r.expect_long_walk();
            }
            r
        });
        // A staged clone also keeps its donor open.
        let budget = lanes * if cloning.is_some() { 2 } else { 1 };
        for batch in files.chunks(checkout_batch(crate::fsx::descriptor_limit(), budget)) {
            let mut staged = Vec::with_capacity(batch.len());
            for &(path, change) in batch {
                let (parent, leaf) = cached_publication_parent(
                    wt,
                    path,
                    (&self.observed, &self.held),
                    created,
                    handles,
                )?;
                let parent = parent.unwrap_or_else(|| wt.clone());
                let expected = self
                    .observed
                    .get(path)
                    .copied()
                    .flatten()
                    .filter(|m| m.kind != Kind::Dir);
                require_identity(&parent, leaf, expected)?;
                // Compare through the held parent under the same locks as
                // publication. A stat match alone never proves content.
                #[cfg(target_os = "linux")]
                if change.reuse_identical
                    && cloning.is_none()
                    && let Some(meta) = expected
                    && matches!(meta.kind, Kind::File { .. })
                    && meta.len == change.len()
                    && let Ok((file, opened)) = parent.open_read(leaf)
                    && opened == meta
                    && let Ok(info) = file.metadata()
                    && std::os::unix::fs::MetadataExt::nlink(&info) == 1
                    && std::os::unix::fs::MetadataExt::mode(&info) == change.leaf.mode
                    && matches_regular(file, opened, change, true, Some(&self.images))?
                    && parent.lstat(leaf)? == expected
                {
                    self.confirm_leaf(path, &parent, leaf)?;
                    self.record_installed(path, expected);
                    continue;
                }
                if change.is_symlink() {
                    self.confirm_leaf(path, &parent, leaf)?;
                    let (_, meta) = publish_file(
                        &parent,
                        leaf,
                        change,
                        expected,
                        None,
                        None,
                        None,
                        Some(&self.live_budget),
                    )?;
                    self.record_installed(path, meta);
                    continue;
                }
                let name = checkout_temp_name();
                let mode = if change.leaf.mode == 0o100755 {
                    0o777
                } else {
                    0o666
                };
                // A clone needs the whole blob for its byte comparison.
                let buffered;
                let change = if change.deferred && cloning.is_some() {
                    buffered = Change {
                        emulate_link: change.emulate_link,
                        ..Change::new(change.leaf, change.resolve(reader, &self.images)?)
                    };
                    &buffered
                } else {
                    change
                };
                // The batch sync below covers the clone like any other leaf.
                if let Some(donors) = cloning
                    && let Some(donor) = donors.materialize(
                        &parent,
                        &name,
                        path,
                        change.leaf,
                        &change.data,
                        false,
                    )?
                {
                    let file = match parent.open_read(&name) {
                        Ok((file, _)) => file,
                        Err(error) => {
                            let _ = parent.unlink(&name);
                            return Err(error);
                        }
                    };
                    let temp = StagedLeaf {
                        parent,
                        file,
                        name,
                        published: false,
                    };
                    staged.push((path, expected, temp, Some(donor)));
                    continue;
                }
                let file = parent.create_new(&name, mode)?;
                let mut temp = StagedLeaf {
                    parent,
                    file,
                    name,
                    published: false,
                };
                // Only the staged handles survive until the batch sync.
                self.write_content(&mut temp.file, change, reader, scratch)?;
                staged.push((path, expected, temp, None));
            }
            crate::fsx::sync_files(
                staged.iter().map(|(_, _, temp, _)| &temp.file),
                crate::fsx::FsyncComponent::Worktree,
            )?;
            let mut dirty = HashMap::new();
            for (path, expected, mut temp, donor) in staged {
                // Revalidate both bindings after the batch barrier.
                let (parent, leaf) = cached_publication_parent(
                    wt,
                    path,
                    (&self.observed, &self.held),
                    created,
                    handles,
                )?;
                let parent = parent.as_ref().unwrap_or(wt);
                let parent_id = parent.id()?;
                let Some(before) = (parent_id == temp.parent.id()?)
                    .then(|| temp.owned_meta())
                    .transpose()?
                    .flatten()
                else {
                    return Err(WorkflowError::ChangedPath(path.clone()).into());
                };
                self.confirm_leaf(path, parent, leaf)?;
                require_identity(parent, leaf, expected)?;
                if expected.is_some() {
                    parent.replace_worktree(&temp.name, leaf)?;
                } else {
                    parent.rename_noreplace(&temp.name, leaf)?;
                }
                temp.published = true;
                failpoint("checkout.batch-published")?;
                if self.stamps {
                    self.record_installed(path, installed_meta(Some(before), parent.lstat(leaf)?));
                }
                if let (Some(donors), Some(donor)) = (donors, donor) {
                    donors.record(parent, leaf, &donor);
                }
                dirty.entry(parent_id).or_insert_with(|| parent.clone());
            }
            for parent in dirty.values() {
                parent.sync_component(crate::fsx::FsyncComponent::Worktree)?;
            }
        }
        Ok(())
    }

    fn write_files<'a>(
        &self,
        wt: &Anchor,
        files: impl Iterator<Item = (&'a Vec<u8>, &'a Change)>,
        donors: Option<&Donors>,
        mut created: BTreeMap<Vec<u8>, Meta>,
    ) -> Result<(), Error> {
        let mut reader = ReadSession::new(&self.db);
        // The non-batched writer (including Windows) can share the same
        // bounded ancestor handles as a batch. Revalidate every binding
        // from the worktree root before publishing each sibling.
        let mut handles = Vec::new();
        for (path, change) in files {
            failpoint("checkout.before-leaf")?;
            let (parent, leaf) = cached_publication_parent(
                wt,
                path,
                (&self.observed, &self.held),
                &mut created,
                &mut handles,
            )?;
            let parent = parent.as_ref().unwrap_or(wt);
            let expected = self
                .observed
                .get(path)
                .copied()
                .flatten()
                .filter(|meta| meta.kind != Kind::Dir && !self.case_moves.contains(path));
            require_identity(parent, leaf, expected)?;
            self.confirm_leaf(path, parent, leaf)?;
            let buffered;
            let mut stream = None;
            let change = if !change.deferred {
                change
            } else if donors.is_some_and(Donors::has_donor)
                || change.image_id(&self.images).is_some()
            {
                buffered = Change {
                    emulate_link: change.emulate_link,
                    ..Change::new(change.leaf, change.resolve(&mut reader, &self.images)?)
                };
                &buffered
            } else {
                stream = Some(&mut reader);
                change
            };
            let (donor, meta) = publish_file(
                parent,
                leaf,
                change,
                expected,
                stream,
                donors.map(|d| (d, path.as_slice())),
                None,
                Some(&self.live_budget),
            )?;
            self.record_installed(path, meta);
            if let Some(donor) = donor
                && let Some(donors) = donors
            {
                donors.record(parent, leaf, &donor);
            }
            failpoint("checkout.after-leaf")?;
        }
        Ok(())
    }

    fn record_installed(&self, path: &[u8], meta: Option<Meta>) {
        if let Some(meta) = meta {
            self.installed
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .insert(path.to_vec(), meta);
        }
    }

    #[cfg(unix)]
    fn record_installed_batch(&self, batch: Vec<(Vec<u8>, Meta)>) {
        let mut installed = self
            .installed
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        for (path, meta) in batch {
            installed.insert(path, meta);
        }
    }

    fn confirm_leaf(&self, path: &[u8], parent: &Anchor, leaf: &[u8]) -> Result<(), Error> {
        let mut scratch = Vec::new();
        self.confirm_leaf_buf(path, parent, leaf, &mut scratch)
    }

    fn confirm_leaf_buf(
        &self,
        path: &[u8],
        parent: &Anchor,
        leaf: &[u8],
        scratch: &mut Vec<u8>,
    ) -> Result<(), Error> {
        if let Some(expected) = self.clean.get(path)
            && !self.was_missing(path)
            && !self.matches_preimage_buf(
                parent,
                leaf,
                expected,
                self.observed.get(path),
                scratch,
            )?
        {
            return Err(WorkflowError::ChangedPath(path.to_vec()).into());
        }
        Ok(())
    }

    fn open_parent<'a>(
        &self,
        wt: &Anchor,
        path: &'a [u8],
    ) -> Result<(Option<Anchor>, &'a [u8]), Error> {
        let Some(prefix) = parents(path).next_back() else {
            return Ok((None, path));
        };
        let anchor = wt.sub(prefix)?;
        if let Some(Some(expected)) = self
            .observed
            .get(prefix)
            .filter(|meta| meta.is_some_and(|m| m.kind == Kind::Dir))
        {
            if anchor.id()? != expected.id {
                return Err(WorkflowError::ChangedPath(prefix.to_vec()).into());
            }
        } else {
            return Err(WorkflowError::ChangedPath(prefix.to_vec()).into());
        }
        Ok((Some(anchor), &path[prefix.len() + 1..]))
    }
}

#[derive(Default)]
struct CheckoutAttributes {
    fold: bool,
    info: Option<AttributeRules>,
    files: BTreeMap<Vec<u8>, AttributeRules>,
    has_filters: bool,
}

impl CheckoutAttributes {
    fn affects_checkout(&self) -> bool {
        self.info
            .iter()
            .chain(self.files.values())
            .any(AttributeRules::affects_checkout)
    }

    fn has_filters(&self) -> bool {
        self.has_filters
    }

    fn rule(&self, config: ConversionConfig, path: &[u8]) -> Result<ConversionRule, Error> {
        crate::status::record_attribute_lookup();
        let mut attrs = from_compiled_snapshot(path, self.fold, self.info.as_ref(), |name, _| {
            self.files.get(name)
        })?;
        Ok(ConversionRule {
            builtin: Conversion::new(config, &attrs)?,
            filter: attrs.remove(b"filter".as_slice()),
        })
    }

    fn insert(&mut self, name: Vec<u8>, bytes: &[u8]) {
        let rules = AttributeRules::new(bytes, self.fold, name == b".gitattributes");
        self.has_filters |= rules.mentions(b"filter");
        self.files.insert(name, rules);
    }
}

pub(super) struct ConversionRule {
    pub(super) builtin: Conversion,
    pub(super) filter: Option<Attribute>,
}

impl ConversionRule {
    /// Whether a checkout can change the bytes of a blob. A CRLF default
    /// alone does not enable text conversion on a byte-preserving path.
    pub(super) fn needs_conversion(&self) -> bool {
        (self.builtin.active() && !self.builtin.plain_lf())
            || matches!(self.filter, Some(Attribute::Value(_)))
    }

    /// Whether staging can change the bytes of a worktree file.
    pub(super) fn active(&self) -> bool {
        self.builtin.active() || matches!(self.filter, Some(Attribute::Value(_)))
    }
}

pub(super) struct Projection {
    config: ConversionConfig,
    attrs: CheckoutAttributes,
}

impl Projection {
    pub(super) fn read(
        repo: &LocalRepository,
        wt: &Anchor,
        source: &Tree,
        target: &Tree,
        paths: &BTreeSet<Vec<u8>>,
        objects: CheckoutObjects<'_>,
        target_first: bool,
    ) -> Result<Self, Error> {
        check_attribute_config(repo)?;
        let (input, output) = checkout_attributes(
            repo,
            Some(wt),
            source,
            target,
            paths,
            objects,
            false,
            filter::enabled(),
        )?;
        Ok(Self {
            config: ConversionConfig::read(&repo.store)?,
            attrs: if target_first { output } else { input },
        })
    }

    /// Whether no path can have a conversion, so none needs to be looked up.
    pub(super) fn plain(&self) -> Result<bool, Error> {
        Ok(self.attrs.info.is_none()
            && self.attrs.files.is_empty()
            && !Conversion::new(self.config, &BTreeMap::new())?.active())
    }

    pub(super) fn for_path(&self, path: &[u8]) -> Result<ConversionRule, Error> {
        self.attrs.rule(self.config, path)
    }

    pub(super) fn has_filters(&self) -> bool {
        self.attrs.has_filters()
    }
}

fn check_attribute_config(repo: &LocalRepository) -> Result<(), Error> {
    if [Some(repo.store.config()), repo.store.worktree_config()]
        .into_iter()
        .flatten()
        .any(|config| config.get(b"core", None, b"attributesfile").is_some())
    {
        return Err(Error::UnsupportedCapability("checkout content conversion"));
    }
    Ok(())
}

pub(super) fn check_attributes(
    repo: &LocalRepository,
    wt: Option<&Anchor>,
    target: &Tree,
    paths: &BTreeSet<Vec<u8>>,
    objects: CheckoutObjects<'_>,
) -> Result<(), Error> {
    let (_, output) = checkout_attributes(
        repo,
        wt,
        target,
        target,
        paths,
        objects,
        objects.1.is_some(),
        false,
    )?;
    let config = ConversionConfig::read(&repo.store)?;
    for path in paths {
        if output.rule(config, path)?.builtin.active() {
            return Err(Error::UnsupportedCapability(
                "sparse checkout content conversion",
            ));
        }
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn checkout_attributes(
    repo: &LocalRepository,
    wt: Option<&Anchor>,
    source: &Tree,
    target: &Tree,
    paths: &BTreeSet<Vec<u8>>,
    (db, blobs): CheckoutObjects<'_>,
    merging: bool,
    allow_filter: bool,
) -> Result<(CheckoutAttributes, CheckoutAttributes), Error> {
    let fold = repo.store.settings().ignore_case;
    let mut input = CheckoutAttributes {
        fold,
        ..Default::default()
    };
    let mut output = CheckoutAttributes {
        fold,
        ..Default::default()
    };
    if paths.is_empty() {
        return Ok((input, output));
    }
    let limit = 8 * 1024 * 1024;
    let check = |bytes: &[u8]| check_attribute_bytes(repo, bytes, merging, allow_filter);
    if let Some(bytes) = read(&repo.common, b"info/attributes", limit)? {
        check(&bytes)?;
        let rules = AttributeRules::new(&bytes, fold, true);
        input.has_filters = rules.mentions(b"filter");
        output.has_filters = input.has_filters;
        input.info = Some(rules);
        output.info = Some(AttributeRules::new(&bytes, fold, true));
    }
    let mut reader = ReadSession::new(db);
    let mut tree_attrs = |tree: &Tree, name: &[u8]| -> Result<Option<Vec<u8>>, Error> {
        let Some(leaf) = tree.get(name) else {
            return Ok(None);
        };
        if leaf.mode == 0o120000 {
            return Err(Error::UnsupportedCapability("symbolic link attributes"));
        }
        let data = match blobs.map(|map| map.load(leaf.oid)).transpose()?.flatten() {
            Some(data) => data,
            None => content(&mut reader, *leaf)?.data,
        };
        if data.len() > limit {
            return Err(WorkflowError::Limit("attributes").into());
        }
        Ok(Some(data))
    };
    let mut dirs = BTreeSet::from([b"".as_slice()]);
    dirs.extend(paths.iter().flat_map(|path| parents(path)));
    #[cfg(unix)]
    let mut held = wt.map(crate::fsx::DirCache::new);
    for dir in dirs {
        let name = join(dir, b".gitattributes");
        let after = tree_attrs(target, &name)?;
        let mut before = None;
        if let Some(wt) = wt {
            // Each prefix is itself in dirs. Open it once relative to
            // its held parent, retaining the old obstruction checks for
            // missing directories and file/directory transitions.
            #[cfg(unix)]
            let parent = held.as_mut().and_then(|cache| cache.get_held(dir).ok());
            #[cfg(not(unix))]
            let parent: Option<Anchor> = None;
            if let Some(parent) = parent {
                before = read(&parent, b".gitattributes", limit)?;
            } else {
                let mut complete = true;
                for part in parents(&name) {
                    if wt.lstat(part)?.is_none_or(|meta| meta.kind != Kind::Dir) {
                        complete = false;
                        break;
                    }
                }
                if complete {
                    before = read(wt, &name, limit)?;
                }
            }
        }
        let before = if before.is_none() {
            if source.get(&name) == target.get(&name) {
                after.clone()
            } else {
                tree_attrs(source, &name)?
            }
        } else {
            before
        };
        if let Some(bytes) = &before {
            check(bytes)?;
            input.insert(name.clone(), bytes);
        }
        // A path-limited restore leaves the local attribute file in
        // place. Use that file (or its index fallback) for the projection.
        let after = if !paths.contains(&name) && source.get(&name) == target.get(&name) {
            before.as_ref()
        } else {
            after.as_ref().or_else(|| {
                (!source.contains_key(&name))
                    .then_some(before.as_ref())
                    .flatten()
            })
        };
        if let Some(bytes) = after {
            check(bytes)?;
            output.insert(name, bytes);
        }
    }
    Ok((input, output))
}

fn check_attribute_bytes(
    repo: &LocalRepository,
    bytes: &[u8],
    merging: bool,
    allow_filter: bool,
) -> Result<(), Error> {
    for line in bytes.split(|&byte| byte == b'\n') {
        if line.trim_ascii_start().starts_with(b"#") {
            continue;
        }
        for part in line.split(|byte: &u8| byte.is_ascii_whitespace() || *byte == b'"') {
            let name = part.split(|&b| b == b'=').next().unwrap_or_default();
            let default_lfs_merge = allow_filter
                && part == b"merge=lfs"
                && [Some(repo.store.config()), repo.store.worktree_config()]
                    .into_iter()
                    .flatten()
                    .all(|config| config.get(b"merge", Some(b"lfs"), b"driver").is_none());
            if (name == b"filter" && !allow_filter)
                || (merging
                    && matches!(name, b"merge" | b"conflict-marker-size")
                    && !matches!(
                        part,
                        b"merge" | b"merge=text" | b"merge=binary" | b"merge=union"
                    )
                    && !default_lfs_merge)
            {
                return Err(Error::UnsupportedCapability("checkout content conversion"));
            }
        }
    }
    Ok(())
}

fn prepare_clean(
    repo: &LocalRepository,
    wt: &Anchor,
    rule: &ConversionRule,
    path: &[u8],
    expected: &mut Change,
) -> Result<(), Error> {
    if expected.leaf.mode == 0o120000 {
        return Ok(());
    }
    if (!rule.builtin.active() && !matches!(rule.filter, Some(Attribute::Value(_))))
        || !crate::status::tracked_parents(wt, path, |_| Ok(()))?
    {
        return Ok(());
    }
    let Some(meta) = wt.lstat(path)? else {
        return Ok(());
    };
    if !matches!(meta.kind, Kind::File { .. }) {
        return Ok(());
    }
    let (mut file, opened) = wt.open_read(path)?;
    if opened != meta {
        return Err(WorkflowError::ChangedPath(path.to_vec()).into());
    }
    let mut input = Vec::new();
    Read::by_ref(&mut file)
        .take(filter::OUTPUT_LIMIT as u64 + 1)
        .read_to_end(&mut input)?;
    if input.len() > filter::OUTPUT_LIMIT {
        return Err(WorkflowError::Limit("clean comparison bytes").into());
    }
    if wt.lstat(path)? != Some(opened) {
        return Err(WorkflowError::ChangedPath(path.to_vec()).into());
    }
    let raw = super::hash_object(repo.hash(), crate::ObjectKind::Blob, &input)?.oid();
    let len = input.len() as u64;
    let filtered = filter::clean(&repo.store, rule.filter.as_ref(), path, &input)?;
    let matches_blob = filtered.is_none() && input == expected.data;
    let canonical = rule
        .builtin
        .clean_tracked(filtered.unwrap_or(input), matches_blob, || {
            Ok(crate::conversion::index_preserves_crlf(&expected.data))
        })?;
    if canonical != expected.data {
        return Err(WorkflowError::ChangedPath(path.to_vec()).into());
    }
    expected.clean_worktree = Some((raw, len));
    Ok(())
}

fn content(db: &mut ReadSession<&ObjectDatabase>, leaf: Leaf) -> Result<Change, Error> {
    let object = db.read(leaf.oid).map_err(boxed)?;
    checked_content(object, leaf)
}

fn checked_content(object: crate::store::odb::Object, leaf: Leaf) -> Result<Change, Error> {
    if object.kind != ObjectKind::Blob {
        return Err(WorkflowError::Malformed("checkout blob type").into());
    }
    if leaf.mode == 0o120000
        && (object.data.is_empty() || object.data.contains(&0) || object.data.len() > 1023)
    {
        return Err(Error::UnsupportedCapability("symbolic link payload"));
    }

    Ok(Change::new(leaf, object.data))
}

fn observe(wt: &Anchor, path: &[u8]) -> Result<Option<Meta>, Error> {
    wt.lstat(path)
}

pub(super) fn same_identity(a: Option<Meta>, b: Option<Meta>) -> bool {
    a.map(|m| (m.id, m.kind)) == b.map(|m| (m.id, m.kind))
}

#[cfg(target_os = "linux")]
fn same_exact_meta(a: Meta, b: Meta) -> bool {
    a.id == b.id && a.kind == b.kind && a.len == b.len && a.mtime == b.mtime && a.ctime == b.ctime
}

pub(super) fn require_identity(
    wt: &Anchor,
    path: &[u8],
    expected: Option<Meta>,
) -> Result<(), Error> {
    if !same_identity(expected, observe(wt, path)?) {
        return Err(WorkflowError::ChangedPath(path.to_vec()).into());
    }
    Ok(())
}

pub(super) fn check_captured_content(
    wt: &Anchor,
    path: &[u8],
    leaf: Leaf,
    data: &[u8],
    trust_mode: bool,
) -> Result<bool, Error> {
    matches_content(wt, path, &Change::new(leaf, data.to_vec()), trust_mode)
}

pub(super) fn check_content(
    wt: &Anchor,
    path: &[u8],
    leaf: Leaf,
    reader: &mut ReadSession<&ObjectDatabase>,
    trust_mode: bool,
) -> Result<bool, Error> {
    matches_content(wt, path, &content(reader, leaf)?, trust_mode)
}

fn matches_content(
    wt: &Anchor,
    path: &[u8],
    expected: &Change,
    trust_mode: bool,
) -> Result<bool, Error> {
    let Some(meta) = observe(wt, path)? else {
        return Ok(false);
    };
    match meta.kind {
        Kind::Symlink if expected.is_symlink() => Ok(wt.read_link(path)? == expected.data),
        Kind::File { executable }
            if !expected.is_symlink()
                && (!trust_mode || executable == (expected.leaf.mode == 0o100755))
                && meta.len
                    == expected
                        .clean_worktree
                        .map_or(expected.data.len() as u64, |(_, len)| len) =>
        {
            let (file, opened) = wt.open_read(path)?;
            if opened.id != meta.id {
                return Ok(false);
            }
            matches_regular(file, opened, expected, trust_mode, None)
        }
        _ => Ok(false),
    }
}

fn matches_regular(
    file: File,
    meta: Meta,
    expected: &Change,
    trust_mode: bool,
    images: Option<&Images>,
) -> Result<bool, Error> {
    let mut scratch = Vec::new();
    matches_regular_buf(file, meta, expected, trust_mode, images, &mut scratch)
}

fn matches_regular_buf(
    file: File,
    meta: Meta,
    expected: &Change,
    trust_mode: bool,
    images: Option<&Images>,
    scratch: &mut Vec<u8>,
) -> Result<bool, Error> {
    let Kind::File { executable } = meta.kind else {
        return Ok(false);
    };
    if (trust_mode && executable != (expected.leaf.mode == 0o100755))
        || meta.len
            != expected
                .clean_worktree
                .map_or(expected.data.len() as u64, |(_, len)| len)
    {
        return Ok(false);
    }
    if let Some((id, len)) = expected.clean_worktree {
        if let Some(data) = images.and_then(|images| images.cached(id)) {
            return file_matches_buf(file, data, scratch);
        }
        let size =
            usize::try_from(len).map_err(|_| WorkflowError::Limit("clean comparison bytes"))?;
        Ok(hash_file_buf(file, id.kind(), size, scratch)? == Some(id))
    } else {
        file_matches_buf(file, &expected.data, scratch)
    }
}

pub(super) fn hash_file(file: File, hash: HashKind, size: usize) -> Result<Option<Oid>, Error> {
    let mut scratch = Vec::new();
    hash_file_buf(file, hash, size, &mut scratch)
}

fn hash_file_buf(
    file: File,
    hash: HashKind,
    size: usize,
    scratch: &mut Vec<u8>,
) -> Result<Option<Oid>, Error> {
    let len = size as u64;
    let mut digest = crate::store::loose::Checksum::new(hash);
    digest.update(
        &rgit_kernel::oid::ObjectHeader {
            kind: ObjectKind::Blob,
            size,
        }
        .encode()?,
    );
    if size < 64 * 1024 {
        let mut file = file;
        scratch.clear();
        if !crate::fsx::read_regular_into_bounded(&mut file, len, len, scratch)?
            || scratch.len() != size
        {
            return Ok(None);
        }
        digest.update(scratch);
        return Ok(Some(digest.finish()?));
    }
    let mut input = file.take(len + 1);
    scratch.resize(64 * 1024, 0);
    loop {
        let count = input.read(scratch)?;
        if count == 0 {
            break;
        }
        digest.update(&scratch[..count]);
    }
    Ok((input.limit() == 1).then(|| digest.finish()).transpose()?)
}

fn file_matches_buf(mut file: File, expected: &[u8], scratch: &mut Vec<u8>) -> Result<bool, Error> {
    let len = expected.len() as u64;
    scratch.clear();
    if len > 128 * 1024 {
        file.take(len + 1).read_to_end(scratch)?;
        return Ok(scratch.as_slice() == expected);
    }
    Ok(
        crate::fsx::read_regular_into_bounded(&mut file, len, len, scratch)?
            && scratch.as_slice() == expected,
    )
}

fn file_matches(mut file: File, expected: &[u8]) -> Result<bool, Error> {
    let len = expected.len() as u64;
    let mut bytes = Vec::new();
    if len > 128 * 1024 {
        file.take(len + 1).read_to_end(&mut bytes)?;
        return Ok(bytes == expected);
    }
    Ok(
        crate::fsx::read_regular_into_bounded(&mut file, len, len, &mut bytes)?
            && bytes == expected,
    )
}

pub(super) fn replace_regular(
    wt: &Anchor,
    path: &[u8],
    observed: Meta,
    previous: &[u8],
    replacement: (Vec<u8>, Oid),
) -> Result<(), Error> {
    let Kind::File { executable } = observed.kind else {
        return Err(WorkflowError::ChangedPath(path.to_vec()).into());
    };
    let (parent, leaf) = match path.iter().rposition(|&byte| byte == b'/') {
        Some(slash) => (wt.sub(&path[..slash])?, &path[slash + 1..]),
        None => (wt.clone(), path),
    };
    let (data, oid) = replacement;
    let mode = if executable { 0o100755 } else { 0o100644 };
    publish_file(
        &parent,
        leaf,
        &Change::new(Leaf { mode, oid }, data),
        Some(observed),
        None,
        None,
        Some(previous),
        None,
    )
    .map(drop)
}

#[cfg(unix)]
struct StagedLeaf {
    parent: Anchor,
    file: File,
    name: Vec<u8>,
    published: bool,
}

#[cfg(unix)]
impl StagedLeaf {
    fn owned(&self) -> Result<bool, Error> {
        Ok(self.owned_meta()?.is_some())
    }

    fn owned_meta(&self) -> Result<Option<Meta>, Error> {
        let id = crate::fsx::file_id(&self.file)?;
        Ok(self.parent.lstat(&self.name)?.filter(|m| m.id == id))
    }
}

#[cfg(unix)]
impl Drop for StagedLeaf {
    fn drop(&mut self) {
        if !self.published && matches!(self.owned(), Ok(true)) {
            let _ = self.parent.unlink(&self.name);
        }
    }
}

/// A directory under construction beside its final name. Dropping it before
/// publication removes only entries recorded after successful creation.
#[cfg(unix)]
struct StagedDirectory<'a> {
    dir: &'a [u8],
    files: Vec<(&'a Vec<u8>, &'a Change)>,
    parent: Anchor,
    name: Vec<u8>,
    root: Anchor,
    created: std::sync::Mutex<BTreeMap<&'a [u8], crate::fsx::FileId>>,
    published: bool,
}

#[cfg(unix)]
impl<'a> StagedDirectory<'a> {
    fn create(
        plan: &Checkout,
        wt: &Anchor,
        dir: &'a [u8],
        files: Vec<(&'a Vec<u8>, &'a Change)>,
    ) -> Result<Self, Error> {
        let (parent, _) = plan.open_parent(wt, dir)?;
        let parent = parent.unwrap_or_else(|| wt.clone());
        let name = format!(".rgit-checkout-{}", unique_suffix()).into_bytes();
        if !parent.mkdir(&name)? {
            return Err(WorkflowError::ChangedPath(dir.to_vec()).into());
        }
        let root = parent.sub(&name)?;
        Ok(Self {
            dir,
            files,
            parent,
            name,
            root,
            created: Default::default(),
            published: false,
        })
    }

    fn record(&self, name: &'a [u8], id: crate::fsx::FileId) {
        self.created
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(name, id);
    }

    fn owned(&self) -> Result<bool, Error> {
        let id = self.root.id()?;
        Ok(self
            .parent
            .lstat(&self.name)?
            .is_some_and(|m| m.kind == Kind::Dir && m.id == id))
    }

    fn publish(mut self, plan: &Checkout, wt: &Anchor) -> Result<&'a [u8], Error> {
        // Both the parent and the private name must still be ours.
        let (parent, leaf) = plan.open_parent(wt, self.dir)?;
        let parent = parent.as_ref().unwrap_or(wt);
        let changed = || WorkflowError::ChangedPath(self.dir.to_vec());
        if parent.id()? != self.parent.id()?
            || parent
                .lstat(&self.name)?
                .is_none_or(|meta| meta.kind != Kind::Dir)
            || parent.sub(&self.name)?.id()? != self.root.id()?
        {
            return Err(changed().into());
        }
        parent.rename_noreplace(&self.name, leaf)?;
        self.published = true;
        Ok(self.dir)
    }
}

#[cfg(unix)]
impl Drop for StagedDirectory<'_> {
    fn drop(&mut self) {
        if self.published || !matches!(self.owned(), Ok(true)) {
            return;
        }
        // Reverse path order visits descendants before their parents.
        let created = self
            .created
            .get_mut()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        for (&name, &id) in created.iter().rev() {
            if let Ok(Some(meta)) = self.root.lstat(name)
                && meta.id == id
            {
                if meta.kind == Kind::Dir {
                    let _ = self.root.rmdir(name);
                } else {
                    let _ = self.root.unlink(name);
                }
            }
        }
        if matches!(self.owned(), Ok(true)) {
            let _ = self.parent.rmdir(&self.name);
        }
    }
}

#[cfg(unix)]
#[test]
fn staged_cleanup_preserves_replacements() -> Result<(), Error> {
    let tmp = tempfile::tempdir()?;
    let parent = Anchor::open(tmp.path(), crate::fsx::Root::Worktree)?;
    let stage = || -> Result<StagedDirectory<'static>, Error> {
        assert!(parent.mkdir(b"private")?);
        Ok(StagedDirectory {
            dir: b"final",
            files: Vec::new(),
            parent: parent.clone(),
            name: b"private".to_vec(),
            root: parent.sub(b"private")?,
            created: Default::default(),
            published: false,
        })
    };
    let first = stage()?;
    std::fs::rename(tmp.path().join("private"), tmp.path().join("moved"))?;
    assert!(parent.mkdir(b"private")?);
    drop(first);
    assert!(parent.lstat(b"private")?.is_some());
    parent.rmdir(b"private")?;

    let second = stage()?;
    for name in [b"ours".as_slice(), b"replaced"] {
        let file = second.root.create_new(name, 0o600)?;
        second.record(name, crate::fsx::file_id(&file)?);
    }
    let dir = tmp.path().join("private");
    std::fs::rename(dir.join("replaced"), dir.join("saved"))?;
    std::fs::write(dir.join("replaced"), b"foreign")?;
    drop(second);
    assert!(!dir.join("ours").exists());
    assert_eq!(std::fs::read(dir.join("replaced"))?, b"foreign");
    Ok(())
}

#[test]
fn checkout_validates_a_tree_batch_before_reading_more_siblings() -> Result<(), Error> {
    let tmp = tempfile::tempdir()?;
    let repo = crate::write::init(tmp.path(), &Default::default())?;
    let blob = repo.write_blob(b"not a tree")?;
    let mut data = Vec::new();
    for i in 0..64 {
        write!(data, "40000 d{i:02}\0")?;
        data.extend_from_slice(blob.as_bytes());
    }
    // A missing later tree must never be read past an invalid first batch.
    data.extend_from_slice(b"40000 z\0");
    data.extend_from_slice(&[1; 20]);
    let root = repo.write_loose_object(crate::ObjectKind::Tree, &data)?;
    let local = LocalRepository::discover(tmp.path())?;
    let db = local.store.object_database().map_err(boxed)?;
    let result = local.flatten_tree(&db, root.oid());
    assert!(
        matches!(&result, Err(error) if error.to_string().contains("malformed tree type")),
        "{result:?}"
    );
    Ok(())
}

/// Publish one leaf through a private temporary entry; return the verified
/// donor only after successful publication.
#[allow(clippy::too_many_arguments)]
fn publish_file(
    parent: &Anchor,
    leaf: &[u8],
    change: &Change,
    expected: Option<Meta>,
    stream: Option<&mut ReadSession<&ObjectDatabase>>,
    clone: Option<(&Donors, &[u8])>,
    previous: Option<&[u8]>,
    live_budget: Option<&crate::bomb_guard::LiveWriteBudget>,
) -> Result<(Option<DonorFile>, Option<Meta>), Error> {
    let temp = format!(".rgit-checkout-{}", unique_suffix());
    let temp = temp.as_bytes();
    let cloned = if change.is_symlink() {
        if let Some(budget) = live_budget {
            budget.charge(change.data.len() as u64)?;
        }
        parent.symlink(&change.data, temp)?;
        None
    } else {
        write_file(
            parent,
            temp,
            change,
            clone,
            Publication::Temporary(stream),
            live_budget,
        )?
    };
    let result = (|| {
        require_identity(parent, leaf, expected)?;
        if let Some(previous) = previous {
            if !file_matches(parent.open_read(leaf)?.0, previous)? {
                return Err(WorkflowError::ChangedPath(leaf.to_vec()).into());
            }
            require_identity(parent, leaf, expected)?;
        }
        let staged = parent.lstat(temp)?;
        if expected.is_some() {
            parent.replace_worktree(temp, leaf)?;
        } else {
            parent.rename_noreplace(temp, leaf)?;
        }
        parent.sync_component(crate::fsx::FsyncComponent::Worktree)?;
        Ok(installed_meta(staged, parent.lstat(leaf)?))
    })();
    if result.is_err() {
        let _ = parent.unlink(temp);
    }
    result.map(|meta| (cloned, meta))
}

/// Stat data that may describe a leaf we just installed: the private file
/// before its rename and the published one must be the same inode with the
/// same size and content time. A rename changes only the status time.
fn installed_meta(staged: Option<Meta>, published: Option<Meta>) -> Option<Meta> {
    let key = |meta: Meta| (meta.id, meta.kind, meta.len, meta.mtime);
    published.filter(|&now| staged.map(key) == Some(key(now)))
}

enum Publication<'a, 'db> {
    Temporary(Option<&'a mut ReadSession<&'db ObjectDatabase>>),
}

fn write_file(
    parent: &Anchor,
    name: &[u8],
    change: &Change,
    clone: Option<(&Donors, &[u8])>,
    publication: Publication<'_, '_>,
    live_budget: Option<&crate::bomb_guard::LiveWriteBudget>,
) -> Result<Option<DonorFile>, Error> {
    if let Some((donors, path)) = clone
        && let Some(donor) =
            donors.materialize(parent, name, path, change.leaf, &change.data, true)?
    {
        if let Some(budget) = live_budget {
            budget.charge(change.data.len() as u64)?;
        }
        return Ok(Some(donor));
    }
    let mode = if change.leaf.mode == 0o100755 {
        0o777
    } else {
        0o666
    };
    let mut file = parent.create_new(name, mode)?;
    let result = (|| {
        if let Publication::Temporary(Some(reader)) = publication {
            if let Some(budget) = live_budget {
                struct BudgetedStream<'a> {
                    file: &'a mut File,
                    budget: &'a crate::bomb_guard::LiveWriteBudget,
                    refused: Option<Error>,
                }
                impl Write for BudgetedStream<'_> {
                    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
                        let req = buf.len() as u64;
                        if let Err(err) = self.budget.charge(req) {
                            self.refused = Some(err);
                            return Err(std::io::Error::other("bomb guard write limit exceeded"));
                        }
                        match self.file.write(buf) {
                            Ok(written) => {
                                self.budget.refund(req.saturating_sub(written as u64));
                                Ok(written)
                            }
                            Err(err) => {
                                self.budget.refund(req);
                                Err(err)
                            }
                        }
                    }
                    fn flush(&mut self) -> std::io::Result<()> {
                        self.file.flush()
                    }
                }
                let mut budgeted = BudgetedStream {
                    file: &mut file,
                    budget,
                    refused: None,
                };
                let res = reader.checkout_blob(change.leaf.oid, &mut budgeted);
                if let Some(err) = budgeted.refused {
                    return Err(err);
                }
                res.map_err(boxed)?;
            } else {
                reader
                    .checkout_blob(change.leaf.oid, &mut file)
                    .map_err(boxed)?;
            }
        } else {
            if let Some(budget) = live_budget {
                budget.charge(change.data.len() as u64)?;
            }
            file.write_all(&change.data)?;
        }
        crate::fsx::sync_file(&file, crate::fsx::FsyncComponent::Worktree)
    })();
    if result.is_err() {
        drop(file);
        let _ = parent.unlink(name);
    }
    result.map(|()| None)
}

fn checkout_workers<T: Sync>(
    items: &[T],
    run: impl Fn(&[T]) -> Result<(), Error> + Sync,
) -> Result<(), Error> {
    let lanes = checkout_lanes();
    let io = crate::fsx::current_io_scope();
    let fsync_policy = crate::fsx::current_fsync_policy();
    let fsync_scope = crate::fsx::current_fsync_scope();
    let mut chunks = items.chunks(items.len().div_ceil(lanes).max(1));
    let Some(first) = chunks.next() else {
        return Ok(());
    };
    std::thread::scope(|scope| {
        let mut workers = Vec::new();
        for chunk in chunks {
            let io = io.clone();
            let fsync_scope = fsync_scope.clone();
            let run = &run;
            workers.push(std::thread::Builder::new().spawn_scoped(scope, move || {
                let _guard = crate::fsx::enter_io_scope(io);
                let _policy = crate::fsx::enter_fsync_policy(fsync_policy);
                let _fscope = crate::fsx::enter_fsync_scope(fsync_scope);
                run(chunk)
            })?);
        }
        let mut first_err = run(first).err();
        for worker in workers {
            let res = worker
                .join()
                .map_err(|_| Error::UnsupportedCapability("checkout worker panicked"))?;
            if first_err.is_none()
                && let Err(err) = res
            {
                first_err = Some(err);
            }
        }
        match first_err {
            Some(err) => Err(err),
            None => Ok(()),
        }
    })
}

// Other fault injection uses serial leaf publication. This cut specifically
// exercises verified image retention and a partially installed batch.
fn batch_cut() -> bool {
    #[cfg(all(unix, feature = "failpoints", debug_assertions))]
    {
        std::env::var("RGIT_FAILPOINT")
            .is_ok_and(|spec| spec.split(':').next() == Some("checkout.batch-published"))
    }
    #[cfg(not(all(unix, feature = "failpoints", debug_assertions)))]
    {
        false
    }
}

// A staged file can pin a distinct parent too. Keep at least half
// the limit for directory walks, readers, repository anchors and locks.
#[cfg(any(unix, test))]
fn checkout_batch(limit: usize, lanes: usize) -> usize {
    (limit / lanes / 4).clamp(1, 512)
}

#[test]
fn replacing_cache_tree_recomputes_eoie_after_the_offset_table()
-> Result<(), Box<dyn std::error::Error>> {
    use crate::inspection::hash_bytes;
    use crate::store::index::{Decoded, IndexView, cache_tree::Cache};
    for hash in [HashKind::Sha1, HashKind::Sha256] {
        let id = hash_bytes(hash, b"row")?;
        let mut stat = [0; 10];
        stat[6] = 0o100644;
        let rows = [index::Entry {
            stat,
            oid: id.oid(),
            path: b"file",
            stage: 0,
            assume_valid: false,
            skip_worktree: false,
            intent_to_add: false,
        }];
        // A nonmatching known ID gives an invalid root. Repairing it changes
        // both the TREE length and its position relative to IEOT.
        let bytes = encode_index_with_trees(hash, 4, &rows, &[id])?;
        let old_marker = bytes.len() - 12 - 2 * hash.byte_len();
        assert_eq!(&bytes[old_marker..old_marker + 4], b"EOIE");
        let Decoded::View(view) = IndexView::read(bytes, hash, std::time::UNIX_EPOCH)? else {
            return Err("expected nonsparse view".into());
        };
        let mut cache = Cache::read(&view, hash).ok_or("missing cache")?;
        assert_eq!(cache.dirs[0].cached, None);
        cache.dirs[0].cached = Some((1, id));
        let image = cache.replace(&view)?;
        let end = view.record_offset(rows.len());
        assert_eq!(&image[..end], &view.image()[..end]);
        assert_eq!(
            &image[end..end + 20],
            &view.image()[old_marker - 20..old_marker]
        );
        let tree = end + 20;
        assert_eq!(&image[tree..tree + 4], b"TREE");
        let marker = image.len() - 12 - 2 * hash.byte_len();
        assert_eq!(&image[marker..marker + 4], b"EOIE");
        assert_eq!(&image[marker + 8..marker + 12], &(end as u32).to_be_bytes());
        let headers = [&image[end..end + 8], &image[tree..tree + 8]].concat();
        let trailer = image.len() - hash.byte_len();
        assert_eq!(
            &image[marker + 12..trailer],
            hash_bytes(hash, &headers)?.as_bytes()
        );
        assert_eq!(
            &image[trailer..],
            hash_bytes(hash, &image[..trailer])?.as_bytes()
        );
    }
    Ok(())
}

#[test]
fn staged_leaf_pairs_leave_room_for_readers() {
    for (limit, lanes) in [(256, 4), (4096, 8), (8192, 8), (65536, 8)] {
        let batch = checkout_batch(limit, lanes);
        assert!((1..=512).contains(&batch));
        assert!(2 * batch * lanes <= limit / 2);
    }
}

fn checkout_lanes() -> usize {
    // More simultaneous APFS mutations mostly add kernel contention;
    // Linux page-cache filesystems scale cleanly to 8 lanes.
    let cap = if cfg!(target_os = "macos") { 4 } else { 8 };
    std::thread::available_parallelism().map_or(1, |n| n.get().min(cap))
}

#[cfg(unix)]
fn write_checkout_temp_name(out: &mut Vec<u8>) {
    use std::sync::{
        OnceLock,
        atomic::{AtomicU64, Ordering},
    };
    static PID: OnceLock<u32> = OnceLock::new();
    static SEQ: AtomicU64 = AtomicU64::new(0);
    let pid = *PID.get_or_init(std::process::id);
    let seq = SEQ.fetch_add(1, Ordering::Relaxed);
    out.clear();
    let _ = write!(out, ".rgit-checkout-{pid}-{seq}");
}

#[cfg(unix)]
fn checkout_temp_name() -> Vec<u8> {
    let mut out = Vec::with_capacity(48);
    write_checkout_temp_name(&mut out);
    out
}

#[cfg(unix)]
fn split_leaf(path: &[u8]) -> (&[u8], &[u8]) {
    path.iter()
        .rposition(|&b| b == b'/')
        .map_or((&[][..], path), |i| (&path[..i], &path[i + 1..]))
}

fn publication_parent<'a>(
    wt: &Anchor,
    path: &'a [u8],
    (observed, open): (&BTreeMap<Vec<u8>, Option<Meta>>, &Held),
    created: &mut BTreeMap<Vec<u8>, Meta>,
) -> Result<(Option<Anchor>, &'a [u8]), Error> {
    cached_publication_parent(wt, path, (observed, open), created, &mut Vec::new())
}

fn cached_publication_parent<'a>(
    wt: &Anchor,
    path: &'a [u8],
    (observed, open): (&BTreeMap<Vec<u8>, Option<Meta>>, &Held),
    created: &mut BTreeMap<Vec<u8>, Meta>,
    handles: &mut Vec<(crate::fsx::FileId, Anchor)>,
) -> Result<(Option<Anchor>, &'a [u8]), Error> {
    // Revalidate every edge from the root. A cached descriptor is usable
    // only while its verified parent still names that same directory.
    let mut held: Option<Anchor> = None;
    let mut start = 0;
    for (depth, parent) in parents(path).enumerate() {
        let dir = held.as_ref().unwrap_or(wt);
        let name = &parent[start..];
        let expected = observed
            .get(parent)
            .copied()
            .flatten()
            .filter(|meta| meta.kind == Kind::Dir)
            .or_else(|| created.get(parent).copied());
        let expected = if let Some(meta) = expected {
            meta
        } else {
            if !dir.mkdir(name)? {
                return Err(WorkflowError::ChangedPath(parent.to_vec()).into());
            }
            let meta =
                observe(dir, name)?.ok_or_else(|| WorkflowError::ChangedPath(parent.to_vec()))?;
            created.insert(parent.to_vec(), meta);
            dir.sync_component(crate::fsx::FsyncComponent::Worktree)?;
            meta
        };
        let known = handles
            .get(depth)
            .filter(|(id, _)| *id == expected.id)
            .map(|(_, child)| child);
        if let Some(child) = known.or_else(|| open.get(parent)) {
            require_identity(dir, name, Some(expected))?;
            held = Some(child.clone());
        } else {
            let child = dir.sub(name)?;
            if child.id()? != expected.id {
                return Err(WorkflowError::ChangedPath(parent.to_vec()).into());
            }
            handles.truncate(depth);
            if depth < 12 {
                handles.push((expected.id, child.clone()));
            }
            held = Some(child);
        }
        start = parent.len() + 1;
    }
    Ok((held, &path[start..]))
}

#[test]
fn publication_checks_each_directory_handle_once() -> Result<(), Error> {
    for depth in [2, 20, 80] {
        let tmp = tempfile::tempdir()?;
        let root = Anchor::open(tmp.path(), crate::fsx::Root::Worktree)?;
        let path = format!("{}file", "d/".repeat(depth));
        let mut created = BTreeMap::new();
        let mut observed = BTreeMap::new();
        publication_parent(
            &root,
            path.as_bytes(),
            (&observed, &Held::new()),
            &mut created,
        )?;
        assert_eq!(created.len(), depth);
        observed.extend(created.into_iter().map(|(k, v)| (k, Some(v))));
        let mut handles = Vec::new();
        let (result, io) = crate::fsx::measure_io(|| {
            cached_publication_parent(
                &root,
                path.as_bytes(),
                (&observed, &Held::new()),
                &mut BTreeMap::new(),
                &mut handles,
            )
        });
        let (held, leaf) = result?;
        assert_eq!(leaf, b"file");
        assert_eq!(io.dir_opens, depth);
        assert_eq!(io.lstats, 0);
        drop(held);
        let (result, io) = crate::fsx::measure_io(|| {
            cached_publication_parent(
                &root,
                path.as_bytes(),
                (&observed, &Held::new()),
                &mut BTreeMap::new(),
                &mut handles,
            )
        });
        drop(result?);
        assert_eq!(io.dir_opens, depth.saturating_sub(12));
        assert_eq!(io.lstats, depth.min(12));
        // Windows cannot move the ancestor while its descendants are open.
        #[cfg(windows)]
        handles.clear();
        // Reattach the original leaf directory under a substituted ancestor.
        // Checking just the final handle would miss this change.
        let old = tmp.path().join("old");
        let new = tmp.path().join("d");
        std::fs::rename(&new, &old)?;
        std::fs::create_dir(&new)?;
        std::fs::rename(old.join("d"), new.join("d"))?;
        assert!(
            cached_publication_parent(
                &root,
                path.as_bytes(),
                (&observed, &Held::new()),
                &mut BTreeMap::new(),
                &mut handles
            )
            .is_err()
        );
    }
    Ok(())
}

#[cfg(unix)]
#[test]
fn checkout_observations_share_ancestors_within_each_barrier() -> Result<(), Error> {
    let tmp = tempfile::tempdir()?;
    std::fs::create_dir_all(tmp.path().join("a/b/c"))?;
    std::fs::create_dir(tmp.path().join("objects"))?;
    let root = Anchor::open(tmp.path(), crate::fsx::Root::Worktree)?;
    let mut previous = None;
    for count in [10, 100, 1000] {
        let mut plan = Checkout {
            invocation: None,
            db: ObjectDatabase::open(&root, HashKind::Sha1)?,
            images: Images::default(),
            write: BTreeMap::new(),
            remove: (0..count)
                .map(|n| format!("a/b/c/{n}").into_bytes())
                .collect(),
            case_moves: BTreeSet::new(),
            directories: BTreeSet::new(),
            gitlinks: BTreeMap::new(),
            replaced_modules: BTreeMap::new(),
            observed: BTreeMap::new(),
            held: Held::new(),
            clean: BTreeMap::new(),
            trust_mode: true,
            filter_attributes: false,
            installed: std::sync::Mutex::default(),
            #[cfg(unix)]
            stamps: true,
            guard_policy: crate::bomb_guard::BombGuardPolicy::default(),
            projected_bytes: 0,
            available_space_checked: true,
            live_budget: Arc::new(crate::bomb_guard::LiveWriteBudget::new(
                crate::bomb_guard::BombGuardPolicy::default(),
                "checkout",
                None,
            )),
        };
        let (result, io) = crate::fsx::measure_io(|| {
            plan.observe(&root, &Tree::new(), true, None, false)?;
            plan.confirm(&root)
        });
        result?;
        assert_eq!(plan.observed.len(), count + 3);
        assert!(io.dir_opens <= 6 && io.dir_opens > 0, "{io:?}");
        assert!(io.lstats <= 2 * count + 12, "{io:?}");
        if let Some(last) = previous {
            assert!(io.lstats <= last * 10);
        }
        previous = Some(io.lstats);
        std::fs::write(tmp.path().join("a/b/c/0"), b"late")?;
        assert!(plan.confirm(&root).is_err());
        std::fs::remove_file(tmp.path().join("a/b/c/0"))?;
    }
    Ok(())
}

#[cfg(test)]
mod directory_replacement_tests {
    use super::*;

    const LEAF: Leaf = Leaf {
        mode: 0o100644,
        oid: Oid::Sha1([1; 20]),
    };

    fn replacement_plan(
        root: &Anchor,
        source: &Tree,
        targets: &[Vec<u8>],
    ) -> Result<Checkout, Error> {
        Ok(Checkout {
            invocation: None,
            db: ObjectDatabase::open(root, HashKind::Sha1)?,
            images: Images::default(),
            write: targets
                .iter()
                .map(|name| (name.clone(), Change::new(LEAF, Vec::new())))
                .collect(),
            remove: source.keys().cloned().collect(),
            case_moves: BTreeSet::new(),
            directories: BTreeSet::new(),
            gitlinks: BTreeMap::new(),
            replaced_modules: BTreeMap::new(),
            observed: BTreeMap::new(),
            held: Held::new(),
            clean: BTreeMap::new(),
            trust_mode: true,
            filter_attributes: false,
            installed: std::sync::Mutex::default(),
            #[cfg(unix)]
            stamps: true,
            guard_policy: crate::bomb_guard::BombGuardPolicy::default(),
            projected_bytes: 0,
            available_space_checked: true,
            live_budget: Arc::new(crate::bomb_guard::LiveWriteBudget::new(
                crate::bomb_guard::BombGuardPolicy::default(),
                "checkout",
                None,
            )),
        })
    }

    #[cfg(unix)]
    #[test]
    fn clean_barrier_checks_each_regular_binding_once() -> Result<(), Error> {
        for n in [16, 32, 64] {
            let tmp = tempfile::tempdir()?;
            std::fs::create_dir(tmp.path().join("objects"))?;
            std::fs::create_dir(tmp.path().join("dir"))?;
            let root = Anchor::open(tmp.path(), crate::fsx::Root::Worktree)?;
            let mut source = Tree::new();
            for i in 0..n {
                let path = format!("dir/{i}");
                std::fs::write(tmp.path().join(&path), b"keep")?;
                source.insert(path.into_bytes(), LEAF);
            }
            let mut plan = replacement_plan(&root, &source, &[b"new".to_vec()])?;
            plan.observe(&root, &source, true, None, false)?;
            let id =
                super::super::hash_object(HashKind::Sha1, crate::ObjectKind::Blob, b"keep")?.oid();
            plan.images.cache_verified(id, b"keep".to_vec());
            for path in source.keys() {
                let mut change = Change::new(Leaf { oid: id, ..LEAF }, Vec::new());
                change.clean_worktree = Some((id, 4));
                plan.clean.insert(path.clone(), change);
            }
            let (result, io) = crate::fsx::measure_io(|| plan.confirm(&root));
            result?;
            assert_eq!(io.file_opens, n);
            assert_eq!(io.file_reads, n);
            // Only the directory and the absent target need separate stats.
            assert_eq!(io.lstats, 2, "{io:?}");

            // A fresh barrier must see same-length edits, even on the same
            // inode. Restore the bytes between adversarial observations.
            let mut seed = 916u32;
            let rounds = std::env::var("RGIT_MBT_RUNS")
                .ok()
                .and_then(|value| value.parse::<usize>().ok())
                .unwrap_or(8);
            for step in 0..rounds {
                seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                let path = tmp.path().join(format!("dir/{}", seed as usize % n));
                let contents =
                    [b"edit".as_slice(), b"", b"keep!", b"keep"][(seed >> 8) as usize % 4];
                std::fs::write(&path, contents)?;
                assert_eq!(
                    plan.confirm(&root).is_ok(),
                    contents == b"keep",
                    "step={step}, seed={seed}"
                );
                std::fs::write(&path, b"keep")?;
                plan.confirm(&root)?;
            }
            // Eviction changes only the comparison method.
            plan.images = Images::default();
            let (result, io) = crate::fsx::measure_io(|| plan.confirm(&root));
            result?;
            assert_eq!((io.file_reads, io.lstats), (n, 2));
            let path = tmp.path().join("dir/0");
            std::fs::rename(&path, tmp.path().join("held"))?;
            std::fs::write(&path, b"keep")?;
            assert!(plan.confirm(&root).is_err());
        }
        Ok(())
    }

    #[test]
    fn replacement_checks_bound_descendant_probes() -> Result<(), Error> {
        let mut work = Vec::new();
        for n in [16, 32, 64] {
            let tmp = tempfile::tempdir()?;
            std::fs::create_dir(tmp.path().join("objects"))?;
            let root = Anchor::open(tmp.path(), crate::fsx::Root::Worktree)?;
            let mut source = Tree::new();
            let mut targets = Vec::new();
            for i in 0..n {
                let dir = format!("d{i:04}");
                std::fs::create_dir(tmp.path().join(&dir))?;
                let path = format!("{dir}/leaf");
                std::fs::write(tmp.path().join(&path), b"tracked")?;
                source.insert(path.into_bytes(), LEAF);
                targets.push(dir.into_bytes());
            }
            let mut plan = replacement_plan(&root, &source, &targets)?;
            CHILD_PROBES.set(0);
            plan.observe(&root, &source, true, None, false)?;
            assert_eq!(plan.directories.len(), n);
            work.push(CHILD_PROBES.get());
        }
        assert_eq!(work, [16, 32, 64]);
        Ok(())
    }

    #[test]
    fn directory_replacement_preserves_untracked_siblings() -> Result<(), Error> {
        let tmp = tempfile::tempdir()?;
        std::fs::create_dir(tmp.path().join("objects"))?;
        let root = Anchor::open(tmp.path(), crate::fsx::Root::Worktree)?;
        let paths = ["a/n/one", "a/n/two", "a/n-extra", "a/n0", "a-/x", "a0/x"];
        for path in paths {
            let file = tmp.path().join(path);
            std::fs::create_dir_all(file.parent().ok_or(Error::Injected("test path"))?)?;
            std::fs::write(file, b"intact")?;
        }
        // Six tracked bits and three independent replacement bits.
        for state in 0usize..512 {
            let mut source = Tree::new();
            for (i, path) in paths.iter().enumerate() {
                if state & (1 << i) != 0 {
                    source.insert(path.as_bytes().to_vec(), LEAF);
                }
            }
            let mut targets = Vec::new();
            let mut safe = true;
            for (i, (dir, members)) in [("a", 15), ("a-", 16), ("a0", 32)].iter().enumerate() {
                if state & (64 << i) != 0 {
                    targets.push(dir.as_bytes().to_vec());
                    safe &= state & members == *members;
                }
            }
            let mut plan = replacement_plan(&root, &source, &targets)?;
            let outcome = plan.observe(&root, &source, true, None, false);
            assert_eq!(outcome.is_ok(), safe, "state {state}, {outcome:?}");
        }
        // For a file-to-directory retry only a real child in the
        // destination or source permits the existing directory.
        let removed = Tree::from([(b"a".to_vec(), LEAF)]);
        for child in [None, Some("a/x")] {
            for old_child in [None, Some("a/y")] {
                let mut names = vec![b"a-/unborn".to_vec(), b"a0/unborn".to_vec()];
                names.extend(child.map(|name| name.as_bytes().to_vec()));
                let mut plan = replacement_plan(&root, &removed, &names)?;
                let mut source = Tree::new();
                if let Some(old) = old_child {
                    source.insert(old.as_bytes().to_vec(), LEAF);
                }
                let observed = plan.observe(&root, &source, false, None, false);
                assert_eq!(observed.is_ok(), child.is_some() || old_child.is_some());
            }
        }
        for path in paths {
            assert_eq!(std::fs::read(tmp.path().join(path))?, b"intact", "{path}");
        }
        Ok(())
    }

    #[test]
    fn tree_entry_and_index_limits_aligned_and_fail_closed_across_clone_switch_and_reset()
    -> Result<(), Box<dyn std::error::Error>> {
        assert_eq!(TREE_ENTRY_LIMIT, 4_000_000);
        assert_eq!(INDEX_LIMIT, 512 * 1024 * 1024);

        let dir = tempfile::tempdir()?;
        let git = |args: &[&str]| -> Result<String, Box<dyn std::error::Error>> {
            let out = std::process::Command::new("git")
                .current_dir(dir.path())
                .args(args)
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .env("GIT_CONFIG_GLOBAL", dir.path().join("no-global"))
                .env("GIT_AUTHOR_NAME", "T")
                .env("GIT_AUTHOR_EMAIL", "t@example.org")
                .env("GIT_COMMITTER_NAME", "T")
                .env("GIT_COMMITTER_EMAIL", "t@example.org")
                .output()?;
            assert!(out.status.success(), "git {args:?}: {out:?}");
            Ok(String::from_utf8(out.stdout)?.trim().to_owned())
        };

        git(&["init", "-q", "-b", "main"])?;
        // Commit A: flat single-directory tree with 5 entries ("f0".."f4", path bytes = 10).
        for i in 0..5 {
            std::fs::write(dir.path().join(format!("f{i}")), format!("flat-{i}\n"))?;
        }
        git(&["add", "."])?;
        git(&["commit", "-q", "-m", "flat"])?;
        let commit_a = git(&["rev-parse", "HEAD"])?;

        // Commit B: nested tree with 1 dir + 5 leaves = 6 entries:
        // "sub" (3), "sub/a" (5), "sub/b" (5), "sub/c" (5), "top1" (4), "top2" (4) => 26 path bytes.
        git(&["rm", "-q", "f0", "f1", "f2", "f3", "f4"])?;
        std::fs::create_dir_all(dir.path().join("sub"))?;
        for f in ["sub/a", "sub/b", "sub/c", "top1", "top2"] {
            std::fs::write(dir.path().join(f), format!("{f}\n"))?;
        }
        git(&["add", "."])?;
        git(&["commit", "-q", "-m", "nested"])?;
        let commit_b = git(&["rev-parse", "HEAD"])?;

        // Commit C: edits only top2 so `sub/` is reused verbatim from Commit B snapshot.
        std::fs::write(dir.path().join("top2"), "top2-v2\n")?;
        git(&["add", "top2"])?;
        git(&["commit", "-q", "-m", "nested-reuse"])?;
        let commit_c = git(&["rev-parse", "HEAD"])?;

        let local = LocalRepository::discover(dir.path())?;
        let db = local.store.object_database()?;
        let mut reader = ReadSession::new(&db);

        let oid_a = Oid::from_hex(commit_a.as_bytes()).map_err(crate::store::Error::from)?;
        let oid_b = Oid::from_hex(commit_b.as_bytes()).map_err(crate::store::Error::from)?;
        let oid_c = Oid::from_hex(commit_c.as_bytes()).map_err(crate::store::Error::from)?;
        let root_a = local.checkout_root(&mut reader, oid_a)?;
        let root_b = local.checkout_root(&mut reader, oid_b)?;
        let root_c = local.checkout_root(&mut reader, oid_c)?;

        let is_limit = |res: Result<TreeSnapshot, Error>, expected: Option<&str>| -> bool {
            let Err(Error::Other(err)) = res else {
                return false;
            };
            match err.downcast_ref::<WorkflowError>() {
                Some(WorkflowError::Limit(label)) => expected.is_none_or(|e| *label == e),
                _ => false,
            }
        };

        // Flat single-directory tree (5 entries, 10 path bytes): clone, switch, and reset must all
        // accept exact boundary and fail closed at limit - 1.
        for fresh in [true, false] {
            let ok =
                local.walk_checkout_tree_with_limits(&mut reader, root_a, fresh, None, 5, 10)?;
            assert_eq!(ok.leaves.len(), 5);
            assert!(is_limit(
                local.walk_checkout_tree_with_limits(&mut reader, root_a, fresh, None, 4, 10),
                None,
            ));
            assert!(is_limit(
                local.walk_checkout_tree_with_limits(&mut reader, root_a, fresh, None, 5, 9),
                None,
            ));
        }
        let reset_a = local.reset_tree_with_limits(&db, oid_a, 5, 10)?;
        assert_eq!(reset_a.leaves.len(), 5);
        assert!(is_limit(
            local.reset_tree_with_limits(&db, oid_a, 4, 10),
            Some("reset tree"),
        ));
        assert!(is_limit(
            local.reset_tree_with_limits(&db, oid_a, 5, 9),
            Some("reset tree"),
        ));

        // Nested tree (6 entries, 26 path bytes): clone, switch, subtree-reuse switch,
        // whole-root-reuse switch, and reset must ALL agree on exact entry & path-byte counts!
        let snap_b =
            local.walk_checkout_tree_with_limits(&mut reader, root_b, false, None, 6, 26)?;
        assert_eq!(snap_b.leaves.len(), 5);
        assert!(is_limit(
            local.walk_checkout_tree_with_limits(&mut reader, root_b, true, None, 5, 26),
            Some("clone tree"),
        ));
        assert!(is_limit(
            local.walk_checkout_tree_with_limits(&mut reader, root_b, false, None, 5, 26),
            Some("checkout tree"),
        ));
        assert!(is_limit(
            local.walk_checkout_tree_with_limits(&mut reader, root_b, false, None, 6, 25),
            Some("checkout tree"),
        ));

        // Subtree reuse (Commit C reusing `sub/` from `snap_b`) and whole-root reuse (Commit B):
        for target_root in [root_c, root_b] {
            let reused = local.walk_checkout_tree_with_limits(
                &mut reader,
                target_root,
                false,
                Some(&snap_b),
                6,
                26,
            )?;
            assert_eq!(reused.leaves.len(), 5);
            assert!(is_limit(
                local.walk_checkout_tree_with_limits(
                    &mut reader,
                    target_root,
                    false,
                    Some(&snap_b),
                    5,
                    26
                ),
                Some("checkout tree"),
            ));
            assert!(is_limit(
                local.walk_checkout_tree_with_limits(
                    &mut reader,
                    target_root,
                    false,
                    Some(&snap_b),
                    6,
                    25
                ),
                Some("checkout tree"),
            ));
        }

        let reset_b = local.reset_tree_with_limits(&db, oid_b, 6, 26)?;
        assert_eq!(reset_b.leaves.len(), 5);
        assert!(is_limit(
            local.reset_tree_with_limits(&db, oid_b, 5, 26),
            Some("reset tree"),
        ));
        assert!(is_limit(
            local.reset_tree_with_limits(&db, oid_b, 6, 25),
            Some("reset tree"),
        ));
        Ok(())
    }
}
