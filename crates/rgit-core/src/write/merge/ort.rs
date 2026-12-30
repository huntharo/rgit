//! Incremental tree-OID 3-way merge and persistent rename cache for rebase.
//!
//! Clean-room design:
//! 1. Compares trees at the tree-OID level, skipping unchanged subtrees in O(1).
//! 2. Matches bulk directory renames via multi-level exact tree-OID pairing so
//!    unchanged renamed subtrees never flatten or diff their leaf blobs.
//! 3. Maintains a persistent left-side (`base -> ours`) rename & directory-rename
//!    cache across sequential rebase picks, updated incrementally in O(|delta|)
//!    after each pick instead of recomputing full-tree rename matrices per commit.

use std::cell::Cell;
use std::collections::{BTreeMap, BTreeSet, HashMap, VecDeque};
use std::sync::Arc;

use rgit_kernel::merge::{self, BlobPlan, EntryPlan, Stages};
use rgit_kernel::oid::{HashKind, ObjectKind as KernelKind, Oid};
use rgit_kernel::tree::{self, TreeEntry, TreeMode};

use crate::inspection::{decode_tree, encode_tree, tree_mode, tree_mode_bits, validate_path};
use crate::store::attributes::AttributeCache;
use crate::store::odb::{ObjectDatabase, ReadSession};
use crate::{Error, IndexEntry, ObjectKind, Repository};

use super::super::branch::{WorkflowError, boxed, join, parents};
use super::super::object::hash_object;
use super::super::switch::{Leaf, Tree, changed_paths};
use super::directory::{Movement, Policy, Renames, basename, parent};
use super::{Blobs, StrategyOptions, lines, patience};

const DIRECTORY_MODE: u32 = 0o040000;
const GITLINK_MODE: u32 = 0o160000;
const MAX_TREE_CACHE_ENTRIES: usize = 32_768;
const MAX_FLAT_RIGHT_DELTA: usize = 4_096;
const MAX_TREE_DEPTH: usize = 128;

/// Deterministic work counters recorded by the incremental rebase/rename engine.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct RebaseRenameStats {
    pub tree_reads: u64,
    pub exact_candidate_visits: u64,
    pub rename_blob_reads: u64,
    pub rename_index_builds: u64,
    pub exact_subtree_matches: u64,
    pub rename_cache_hits: u64,
    pub rename_cache_misses: u64,
    pub in_memory_commits: u64,
    pub worktree_checkouts: u64,
}

thread_local! {
    static STATS: Cell<RebaseRenameStats> = const { Cell::new(RebaseRenameStats {
        tree_reads: 0,
        exact_candidate_visits: 0,
        rename_blob_reads: 0,
        rename_index_builds: 0,
        exact_subtree_matches: 0,
        rename_cache_hits: 0,
        rename_cache_misses: 0,
        in_memory_commits: 0,
        worktree_checkouts: 0,
    }) };
}

pub(crate) fn reset_stats() {
    STATS.set(RebaseRenameStats::default());
}

pub(crate) fn stats() -> RebaseRenameStats {
    STATS.get()
}

pub(crate) fn record_stat(update: impl FnOnce(&mut RebaseRenameStats)) {
    let mut current = STATS.get();
    update(&mut current);
    STATS.set(current);
}

#[derive(Clone, Debug)]
pub(super) struct CachedEntry {
    pub(super) name: Vec<u8>,
    pub(super) mode: u32,
    pub(super) oid: Oid,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum EntryKind {
    Leaf(Leaf),
    Tree(Oid),
}

pub(super) type EncodedTree = (Oid, Vec<u8>);

pub(super) struct TreeCache<'a> {
    reader: ReadSession<&'a ObjectDatabase>,
    hash: HashKind,
    trees: BTreeMap<Oid, Arc<Vec<CachedEntry>>>,
    pending_trees: BTreeMap<Oid, Vec<u8>>,
    installed_trees: Vec<Oid>,
    loose_trees: BTreeSet<Oid>,
    subtree_leaf_counts: BTreeMap<Oid, usize>,
}

impl<'a> TreeCache<'a> {
    pub(super) fn new(db: &'a ObjectDatabase, hash: HashKind) -> Self {
        Self {
            reader: ReadSession::new(db),
            hash,
            trees: BTreeMap::new(),
            pending_trees: BTreeMap::new(),
            installed_trees: Vec::new(),
            loose_trees: BTreeSet::new(),
            subtree_leaf_counts: BTreeMap::new(),
        }
    }

    pub(super) fn loose_read_trees(&self) -> &BTreeSet<Oid> {
        &self.loose_trees
    }

    pub(super) fn installed(&mut self) {
        // Keep the current generated trees hot for the next pick. Older
        // versions are durable and no longer need a decoded copy per pick.
        for oid in self.installed_trees.drain(..) {
            if !self.pending_trees.contains_key(&oid) {
                self.trees.remove(&oid);
            }
        }
        self.installed_trees
            .extend(self.pending_trees.keys().copied());
        self.pending_trees.clear();
    }

    pub(super) fn clear_loose_read_trees(&mut self) {
        self.loose_trees.clear();
    }

    pub(super) fn read_tree(&mut self, oid: Oid) -> Result<Arc<Vec<CachedEntry>>, Error> {
        if let Some(cached) = self.trees.get(&oid) {
            return Ok(Arc::clone(cached));
        }
        let raw = if let Some(bytes) = self.pending_trees.get(&oid) {
            bytes.clone()
        } else {
            record_stat(|s| s.tree_reads += 1);
            let object = self.reader.read(oid).map_err(boxed)?;
            if object.kind != KernelKind::Tree {
                return Err(Error::UnexpectedKind {
                    expected: ObjectKind::Tree,
                    actual: object.kind.into(),
                });
            }
            if self.reader.may_be_loose(oid) {
                self.loose_trees.insert(oid);
            }
            object.data
        };
        let decoded = decode_tree(&raw, self.hash)?;
        let mut entries = Vec::with_capacity(decoded.len());
        for entry in decoded {
            validate_path(entry.name)?;
            entries.push(CachedEntry {
                name: entry.name.to_vec(),
                mode: tree_mode_bits(entry.mode),
                oid: entry.oid,
            });
        }
        let arc = Arc::new(entries);
        if self.trees.len() >= MAX_TREE_CACHE_ENTRIES {
            self.trees.clear();
        }
        self.trees.insert(oid, Arc::clone(&arc));
        Ok(arc)
    }

    pub(super) fn read_blob(&mut self, oid: Oid) -> Result<Vec<u8>, Error> {
        let object = self.reader.read(oid).map_err(boxed)?;
        if object.kind != KernelKind::Blob {
            return Err(Error::UnexpectedKind {
                expected: ObjectKind::Blob,
                actual: object.kind.into(),
            });
        }
        Ok(object.data)
    }

    pub(super) fn blob_size(&mut self, oid: Oid) -> Result<u64, Error> {
        let (kind, size) = self.reader.read_header(oid).map_err(boxed)?;
        if kind != KernelKind::Blob {
            return Err(Error::UnexpectedKind {
                expected: ObjectKind::Blob,
                actual: kind.into(),
            });
        }
        Ok(size)
    }

    pub(super) fn lookup(&mut self, root: Oid, path: &[u8]) -> Result<Option<EntryKind>, Error> {
        if path.is_empty() {
            return Ok(Some(EntryKind::Tree(root)));
        }
        let mut current = root;
        let mut parts = path.split(|&b| b == b'/').peekable();
        while let Some(component) = parts.next() {
            let entries = self.read_tree(current)?;
            let found = find_entry(&entries, component);
            let Some(entry) = found else {
                return Ok(None);
            };
            if parts.peek().is_none() {
                return Ok(Some(if entry.mode == DIRECTORY_MODE {
                    EntryKind::Tree(entry.oid)
                } else {
                    EntryKind::Leaf(Leaf {
                        oid: entry.oid,
                        mode: entry.mode,
                    })
                }));
            }
            if entry.mode != DIRECTORY_MODE {
                return Ok(None);
            }
            current = entry.oid;
        }
        Ok(None)
    }

    pub(super) fn lookup_leaf(&mut self, root: Oid, path: &[u8]) -> Result<Option<Leaf>, Error> {
        Ok(match self.lookup(root, path)? {
            Some(EntryKind::Leaf(leaf)) => Some(leaf),
            _ => None,
        })
    }

    pub(super) fn has_dir(&mut self, root: Oid, dir: &[u8]) -> Result<bool, Error> {
        Ok(matches!(self.lookup(root, dir)?, Some(EntryKind::Tree(_))))
    }

    /// Diff two trees while keeping added/removed subtrees collapsed.
    pub(super) fn diff_trees(&mut self, old: Oid, new: Oid) -> Result<TreeDelta, Error> {
        let mut delta = TreeDelta::default();
        if old == new {
            return Ok(delta);
        }
        self.diff_trees_rec(&[], old, new, 0, &mut delta)?;
        Ok(delta)
    }

    fn diff_trees_rec(
        &mut self,
        prefix: &[u8],
        old: Oid,
        new: Oid,
        depth: usize,
        delta: &mut TreeDelta,
    ) -> Result<(), Error> {
        if old == new {
            return Ok(());
        }
        if depth >= MAX_TREE_DEPTH {
            return Err(Error::UnsupportedCapability("tree plumbing depth limit"));
        }
        let old_entries = self.read_tree(old)?;
        let new_entries = self.read_tree(new)?;
        let mut i = 0;
        let mut j = 0;
        while i < old_entries.len() || j < new_entries.len() {
            let ordering = match (old_entries.get(i), new_entries.get(j)) {
                (Some(a), Some(b)) => compare_cached(a, b),
                (Some(_), None) => std::cmp::Ordering::Less,
                (None, Some(_)) => std::cmp::Ordering::Greater,
                (None, None) => break,
            };
            match ordering {
                std::cmp::Ordering::Equal => {
                    let a = &old_entries[i];
                    let b = &new_entries[j];
                    i += 1;
                    j += 1;
                    if a.mode == b.mode && a.oid == b.oid {
                        continue;
                    }
                    let path = join(prefix, &a.name);
                    match (a.mode == DIRECTORY_MODE, b.mode == DIRECTORY_MODE) {
                        (true, true) => {
                            self.diff_trees_rec(&path, a.oid, b.oid, depth + 1, delta)?;
                        }
                        (false, false) => {
                            delta.modified_leaves.insert(
                                path,
                                (
                                    Leaf {
                                        oid: a.oid,
                                        mode: a.mode,
                                    },
                                    Leaf {
                                        oid: b.oid,
                                        mode: b.mode,
                                    },
                                ),
                            );
                        }
                        (true, false) => {
                            delta.removed_subtrees.insert(path.clone(), a.oid);
                            delta.added_leaves.insert(
                                path,
                                Leaf {
                                    oid: b.oid,
                                    mode: b.mode,
                                },
                            );
                        }
                        (false, true) => {
                            delta.removed_leaves.insert(
                                path.clone(),
                                Leaf {
                                    oid: a.oid,
                                    mode: a.mode,
                                },
                            );
                            delta.added_subtrees.insert(path, b.oid);
                        }
                    }
                }
                std::cmp::Ordering::Less => {
                    let a = &old_entries[i];
                    i += 1;
                    let path = join(prefix, &a.name);
                    if a.mode == DIRECTORY_MODE {
                        delta.removed_subtrees.insert(path, a.oid);
                    } else {
                        delta.removed_leaves.insert(
                            path,
                            Leaf {
                                oid: a.oid,
                                mode: a.mode,
                            },
                        );
                    }
                }
                std::cmp::Ordering::Greater => {
                    let b = &new_entries[j];
                    j += 1;
                    let path = join(prefix, &b.name);
                    if b.mode == DIRECTORY_MODE {
                        delta.added_subtrees.insert(path, b.oid);
                    } else {
                        delta.added_leaves.insert(
                            path,
                            Leaf {
                                oid: b.oid,
                                mode: b.mode,
                            },
                        );
                    }
                }
            }
        }
        Ok(())
    }

    /// Diff two trees expanding changed subtrees into leaves, up to `max_leaves`.
    /// Returns `Ok(None)` if the change exceeds `max_leaves`.
    pub(super) fn diff_trees_flat(
        &mut self,
        old: Oid,
        new: Oid,
        max_leaves: usize,
    ) -> Result<Option<FlatDelta>, Error> {
        let collapsed = self.diff_trees(old, new)?;
        let mut flat = FlatDelta {
            removed: collapsed.removed_leaves,
            added: collapsed.added_leaves,
            modified: collapsed.modified_leaves,
        };
        if flat.total_len() > max_leaves {
            return Ok(None);
        }
        for (dir, oid) in collapsed.removed_subtrees {
            if !self.expand_subtree_bounded(&dir, oid, 0, max_leaves, &mut flat.removed)? {
                return Ok(None);
            }
            if flat.total_len() > max_leaves {
                return Ok(None);
            }
        }
        for (dir, oid) in collapsed.added_subtrees {
            if !self.expand_subtree_bounded(&dir, oid, 0, max_leaves, &mut flat.added)? {
                return Ok(None);
            }
            if flat.total_len() > max_leaves {
                return Ok(None);
            }
        }
        Ok(Some(flat))
    }

    /// Diff two trees expanding all changed subtrees unconditionally (used for
    /// the single final checkout delta from starting worktree to final result).
    pub(super) fn diff_trees_flat_all(&mut self, old: Oid, new: Oid) -> Result<FlatDelta, Error> {
        let collapsed = self.diff_trees(old, new)?;
        let mut flat = FlatDelta {
            removed: collapsed.removed_leaves,
            added: collapsed.added_leaves,
            modified: collapsed.modified_leaves,
        };
        for (dir, oid) in collapsed.removed_subtrees {
            self.expand_subtree_all(&dir, oid, 0, &mut flat.removed)?;
        }
        for (dir, oid) in collapsed.added_subtrees {
            self.expand_subtree_all(&dir, oid, 0, &mut flat.added)?;
        }
        Ok(flat)
    }

    fn expand_subtree_bounded(
        &mut self,
        prefix: &[u8],
        oid: Oid,
        depth: usize,
        limit: usize,
        out: &mut BTreeMap<Vec<u8>, Leaf>,
    ) -> Result<bool, Error> {
        if depth >= MAX_TREE_DEPTH {
            return Err(Error::UnsupportedCapability("tree plumbing depth limit"));
        }
        let entries = self.read_tree(oid)?;
        for entry in entries.iter() {
            let path = join(prefix, &entry.name);
            if entry.mode == DIRECTORY_MODE {
                if !self.expand_subtree_bounded(&path, entry.oid, depth + 1, limit, out)? {
                    return Ok(false);
                }
            } else {
                out.insert(
                    path,
                    Leaf {
                        oid: entry.oid,
                        mode: entry.mode,
                    },
                );
                if out.len() > limit {
                    return Ok(false);
                }
            }
        }
        Ok(true)
    }

    pub(super) fn expand_subtree_all(
        &mut self,
        prefix: &[u8],
        oid: Oid,
        depth: usize,
        out: &mut BTreeMap<Vec<u8>, Leaf>,
    ) -> Result<(), Error> {
        if depth >= MAX_TREE_DEPTH {
            return Err(Error::UnsupportedCapability("tree plumbing depth limit"));
        }
        let entries = self.read_tree(oid)?;
        for entry in entries.iter() {
            let path = join(prefix, &entry.name);
            if entry.mode == DIRECTORY_MODE {
                self.expand_subtree_all(&path, entry.oid, depth + 1, out)?;
            } else {
                out.insert(
                    path,
                    Leaf {
                        oid: entry.oid,
                        mode: entry.mode,
                    },
                );
            }
        }
        Ok(())
    }

    pub(super) fn count_subtree_leaves(&mut self, oid: Oid, depth: usize) -> Result<usize, Error> {
        if let Some(&count) = self.subtree_leaf_counts.get(&oid) {
            return Ok(count);
        }
        if depth >= MAX_TREE_DEPTH {
            return Err(Error::UnsupportedCapability("tree plumbing depth limit"));
        }
        let entries = self.read_tree(oid)?;
        let mut total = 0usize;
        for entry in entries.iter() {
            if entry.mode == DIRECTORY_MODE {
                total = total.saturating_add(self.count_subtree_leaves(entry.oid, depth + 1)?);
            } else if entry.mode != GITLINK_MODE {
                total = total.saturating_add(1);
            }
        }
        self.subtree_leaf_counts.insert(oid, total);
        Ok(total)
    }

    /// Apply a small set of leaf insertions/replacements/deletions onto `root`,
    /// reading and re-encoding ONLY the ancestor directories along edited paths.
    pub(super) fn apply_leaf_edits(
        &mut self,
        root: Oid,
        edits: &BTreeMap<Vec<u8>, Option<Leaf>>,
    ) -> Result<(Oid, Vec<EncodedTree>), Error> {
        if edits.is_empty() {
            return Ok((root, Vec::new()));
        }
        let mut trie = EditNode::default();
        for (path, leaf) in edits {
            validate_path(path)?;
            trie.insert(path, *leaf);
        }
        let mut created = Vec::new();
        let next = self.apply_edit_node(Some(root), &trie, 0, &mut created)?;
        let new_root = match next {
            Some(oid) => oid,
            None => {
                let empty = Vec::new();
                let oid = hash_object(self.hash, ObjectKind::Tree, &empty)?.oid();
                self.pending_trees.insert(oid, empty.clone());
                if self.trees.len() >= MAX_TREE_CACHE_ENTRIES {
                    self.trees.clear();
                }
                self.trees.insert(oid, Arc::new(Vec::new()));
                created.push((oid, empty));
                oid
            }
        };
        Ok((new_root, created))
    }

    fn apply_edit_node(
        &mut self,
        existing: Option<Oid>,
        node: &EditNode,
        depth: usize,
        created: &mut Vec<EncodedTree>,
    ) -> Result<Option<Oid>, Error> {
        if depth >= MAX_TREE_DEPTH {
            return Err(Error::UnsupportedCapability("tree plumbing depth limit"));
        }
        let mut by_name: BTreeMap<Vec<u8>, (u32, Oid)> = BTreeMap::new();
        if let Some(oid) = existing {
            let entries = self.read_tree(oid)?;
            for entry in entries.iter() {
                by_name.insert(entry.name.clone(), (entry.mode, entry.oid));
            }
        }
        for (name, edit) in &node.leaves {
            match edit {
                Some(leaf) => {
                    by_name.insert(name.clone(), (leaf.mode, leaf.oid));
                }
                None => {
                    if by_name
                        .get(name)
                        .is_some_and(|&(mode, _)| mode != DIRECTORY_MODE)
                    {
                        by_name.remove(name);
                    }
                }
            }
        }
        for (name, child) in &node.dirs {
            let child_existing = by_name
                .get(name)
                .and_then(|&(mode, oid)| (mode == DIRECTORY_MODE).then_some(oid));
            match self.apply_edit_node(child_existing, child, depth + 1, created)? {
                Some(sub_oid) => {
                    by_name.insert(name.clone(), (DIRECTORY_MODE, sub_oid));
                }
                None => {
                    if child_existing.is_some() {
                        by_name.remove(name);
                    }
                }
            }
        }
        if by_name.is_empty() {
            return Ok(None);
        }
        let mut entries = Vec::with_capacity(by_name.len());
        for (name, (mode, oid)) in &by_name {
            let mode = if *mode == DIRECTORY_MODE {
                TreeMode::Tree
            } else {
                tree_mode(*mode)?
            };
            entries.push(TreeEntry {
                name: name.as_slice(),
                mode,
                oid: *oid,
            });
        }
        entries.sort_unstable_by(tree::compare);
        let bytes = encode_tree(&entries, self.hash)?;
        let oid = hash_object(self.hash, ObjectKind::Tree, &bytes)?.oid();
        if existing == Some(oid) {
            return Ok(Some(oid));
        }
        let cached: Vec<CachedEntry> = entries
            .into_iter()
            .map(|e| CachedEntry {
                name: e.name.to_vec(),
                mode: tree_mode_bits(e.mode),
                oid: e.oid,
            })
            .collect();
        self.pending_trees.insert(oid, bytes.clone());
        if self.trees.len() >= MAX_TREE_CACHE_ENTRIES {
            self.trees.clear();
        }
        self.trees.insert(oid, Arc::new(cached));
        created.push((oid, bytes));
        Ok(Some(oid))
    }
}

#[derive(Default)]
struct EditNode {
    leaves: BTreeMap<Vec<u8>, Option<Leaf>>,
    dirs: BTreeMap<Vec<u8>, EditNode>,
}

impl EditNode {
    fn insert(&mut self, path: &[u8], leaf: Option<Leaf>) {
        if let Some(slash) = path.iter().position(|&b| b == b'/') {
            let dir = &path[..slash];
            let rest = &path[slash + 1..];
            self.dirs
                .entry(dir.to_vec())
                .or_default()
                .insert(rest, leaf);
        } else {
            self.leaves.insert(path.to_vec(), leaf);
        }
    }
}

fn compare_cached(a: &CachedEntry, b: &CachedEntry) -> std::cmp::Ordering {
    let a_dir = a.mode == DIRECTORY_MODE;
    let b_dir = b.mode == DIRECTORY_MODE;
    compare_tree_names(&a.name, a_dir, &b.name, b_dir)
}

fn compare_tree_names(a: &[u8], a_dir: bool, b: &[u8], b_dir: bool) -> std::cmp::Ordering {
    let common = a.len().min(b.len());
    match a[..common].cmp(&b[..common]) {
        std::cmp::Ordering::Equal => {}
        ord => return ord,
    }
    let a_next = a.get(common).copied().or_else(|| a_dir.then_some(b'/'));
    let b_next = b.get(common).copied().or_else(|| b_dir.then_some(b'/'));
    a_next.cmp(&b_next)
}

fn find_entry<'a>(entries: &'a [CachedEntry], name: &[u8]) -> Option<&'a CachedEntry> {
    // A name can appear as either a non-directory or a directory, which sort
    // slightly differently in Git trees. Try non-directory first, then directory.
    for is_dir in [false, true] {
        if let Ok(idx) = entries.binary_search_by(|entry| {
            compare_tree_names(&entry.name, entry.mode == DIRECTORY_MODE, name, is_dir)
        }) && entries[idx].name == name
        {
            return Some(&entries[idx]);
        }
    }
    None
}

#[derive(Default)]
pub(super) struct TreeDelta {
    pub(super) removed_leaves: BTreeMap<Vec<u8>, Leaf>,
    pub(super) added_leaves: BTreeMap<Vec<u8>, Leaf>,
    pub(super) modified_leaves: BTreeMap<Vec<u8>, (Leaf, Leaf)>,
    pub(super) removed_subtrees: BTreeMap<Vec<u8>, Oid>,
    pub(super) added_subtrees: BTreeMap<Vec<u8>, Oid>,
}

#[derive(Default)]
pub(super) struct FlatDelta {
    pub(super) removed: BTreeMap<Vec<u8>, Leaf>,
    pub(super) added: BTreeMap<Vec<u8>, Leaf>,
    pub(super) modified: BTreeMap<Vec<u8>, (Leaf, Leaf)>,
}

impl FlatDelta {
    fn total_len(&self) -> usize {
        self.removed.len() + self.added.len() + self.modified.len()
    }
}

#[derive(Default, Clone)]
struct DirVote {
    leaves: usize,
    subtrees: Vec<Oid>,
}

impl DirVote {
    fn is_empty(&self) -> bool {
        self.leaves == 0 && self.subtrees.is_empty()
    }
}

/// Persistent left-side (`base -> ours`) rename & directory-rename index
/// maintained incrementally across sequential rebase commits.
pub(super) struct LeftRenameCache {
    base_tree: Oid,
    ours_tree: Oid,
    threshold: u8,
    rename_limit: usize,
    dir_policy: Policy,
    /// Exact subtree matches: `old_dir -> (new_dir, tree_oid)`.
    exact_subtrees_by_old: BTreeMap<Vec<u8>, (Vec<u8>, Oid)>,
    /// Reverse index for exact subtree matches: `new_dir -> old_dir`.
    exact_subtrees_by_new: BTreeMap<Vec<u8>, Vec<u8>>,
    /// Removed leaves outside `exact_subtrees_by_old`.
    removed_leaves: BTreeMap<Vec<u8>, Leaf>,
    /// Added leaves outside `exact_subtrees_by_new`.
    added_leaves: BTreeMap<Vec<u8>, Leaf>,
    /// Exact blob-OID rename pairs: `old_path -> new_path`.
    exact_pairs: BTreeMap<Vec<u8>, Vec<u8>>,
    /// Reverse index of `exact_pairs`: `new_path -> old_path`.
    exact_pairs_rev: BTreeMap<Vec<u8>, Vec<u8>>,
    /// Unmatched removed leaves (candidates for lazy inexact rename).
    sources: BTreeMap<(Oid, u32), BTreeSet<Vec<u8>>>,
    destinations: BTreeMap<(Oid, u32), BTreeSet<Vec<u8>>>,
    dirty_content: BTreeSet<(Oid, u32)>,
    unmatched_removed: BTreeMap<Vec<u8>, Leaf>,
    /// Unmatched added leaves (candidates for lazy inexact rename).
    unmatched_added: BTreeMap<Vec<u8>, Leaf>,
    /// Basename counts for O(1) unique-basename checks on unmatched sets.
    unmatched_rem_by_base: HashMap<Vec<u8>, BTreeSet<Vec<u8>>>,
    unmatched_add_by_base: HashMap<Vec<u8>, BTreeSet<Vec<u8>>>,
    /// Memoized lazy inexact resolutions (`from -> Some(to)` or `None`).
    inexact_resolved: BTreeMap<Vec<u8>, Option<Vec<u8>>>,
    /// Reverse index of matched inexact pairs (`to -> from`).
    inexact_rev: BTreeMap<Vec<u8>, Vec<u8>>,
    /// Directory rename votes: `old_dir -> { new_dir -> DirVote }`.
    dir_votes: BTreeMap<Vec<u8>, BTreeMap<Vec<u8>, DirVote>>,
    /// Whether `dir_votes` is fully populated with exact pairs + exact subtrees.
    /// (Additional unmatched removed files in a contested directory are checked on demand.)
    resolved_dir_cache: BTreeMap<Vec<u8>, Option<Vec<u8>>>,
}

impl LeftRenameCache {
    pub(super) fn base_tree(&self) -> Oid {
        self.base_tree
    }

    pub(super) fn ours_tree(&self) -> Oid {
        self.ours_tree
    }

    pub(super) fn build(
        repo: &Repository,
        cache: &mut TreeCache<'_>,
        base_tree: Oid,
        ours_tree: Oid,
        rename_threshold: Option<u8>,
    ) -> Result<Self, Error> {
        record_stat(|s| s.rename_index_builds += 1);
        let threshold = match rename_threshold {
            Some(0) => 0,
            Some(n) if n > 100 => {
                return Err(Error::UnsupportedCapability("rename threshold above 100%"));
            }
            Some(n) => n,
            None if !repo.renames_enabled()? => 0,
            None => 50,
        };
        let rename_limit = repo.merge_rename_limit()?;
        let dir_policy = repo.directory_renames()?;
        let mut this = Self {
            base_tree,
            ours_tree,
            threshold,
            rename_limit,
            dir_policy,
            exact_subtrees_by_old: BTreeMap::new(),
            exact_subtrees_by_new: BTreeMap::new(),
            removed_leaves: BTreeMap::new(),
            added_leaves: BTreeMap::new(),
            exact_pairs: BTreeMap::new(),
            exact_pairs_rev: BTreeMap::new(),
            sources: BTreeMap::new(),
            destinations: BTreeMap::new(),
            dirty_content: BTreeSet::new(),
            unmatched_removed: BTreeMap::new(),
            unmatched_added: BTreeMap::new(),
            unmatched_rem_by_base: HashMap::new(),
            unmatched_add_by_base: HashMap::new(),
            inexact_resolved: BTreeMap::new(),
            inexact_rev: BTreeMap::new(),
            dir_votes: BTreeMap::new(),
            resolved_dir_cache: BTreeMap::new(),
        };
        if threshold == 0 || base_tree == ours_tree {
            return Ok(this);
        }

        let delta = cache.diff_trees(base_tree, ours_tree)?;
        let mut rem_sub = delta.removed_subtrees;
        let mut add_sub = delta.added_subtrees;
        let mut rem_leaves = delta.removed_leaves;
        let mut add_leaves = delta.added_leaves;

        // Multi-level exact-tree-OID subtree pairing:
        // At each level, match removed and added subtrees with identical tree OIDs
        // without descending into their children, then expand only unmatched subtrees
        // by one level.
        while !rem_sub.is_empty() && !add_sub.is_empty() {
            let mut add_by_oid: BTreeMap<Oid, VecDeque<Vec<u8>>> = BTreeMap::new();
            let mut add_by_oid_name: BTreeMap<(Oid, Vec<u8>), VecDeque<Vec<u8>>> = BTreeMap::new();
            for (new_dir, &oid) in &add_sub {
                add_by_oid
                    .entry(oid)
                    .or_default()
                    .push_back(new_dir.clone());
                add_by_oid_name
                    .entry((oid, basename(new_dir).to_vec()))
                    .or_default()
                    .push_back(new_dir.clone());
            }
            let mut matched_old = Vec::new();
            let mut matched_new = BTreeSet::new();
            for (old_dir, &oid) in &rem_sub {
                let name = basename(old_dir).to_vec();
                let mut picked = None;
                if let Some(queue) = add_by_oid_name.get_mut(&(oid, name)) {
                    while let Some(cand) = queue.pop_front() {
                        if !matched_new.contains(&cand) {
                            picked = Some(cand);
                            break;
                        }
                    }
                }
                if picked.is_none()
                    && let Some(queue) = add_by_oid.get_mut(&oid)
                {
                    while let Some(cand) = queue.pop_front() {
                        if !matched_new.contains(&cand) {
                            picked = Some(cand);
                            break;
                        }
                    }
                }
                if let Some(new_dir) = picked {
                    matched_new.insert(new_dir.clone());
                    matched_old.push((old_dir.clone(), new_dir, oid));
                }
            }
            for (old_dir, new_dir, oid) in matched_old {
                rem_sub.remove(&old_dir);
                add_sub.remove(&new_dir);
                this.insert_exact_subtree(old_dir, new_dir, oid);
                record_stat(|s| s.exact_subtree_matches += 1);
            }
            if rem_sub.is_empty() || add_sub.is_empty() {
                break;
            }
            // Expand remaining unmatched subtrees by ONE level.
            let mut next_rem_sub = BTreeMap::new();
            for (dir, oid) in std::mem::take(&mut rem_sub) {
                let entries = cache.read_tree(oid)?;
                for entry in entries.iter() {
                    let path = join(&dir, &entry.name);
                    if entry.mode == DIRECTORY_MODE {
                        next_rem_sub.insert(path, entry.oid);
                    } else {
                        rem_leaves.insert(
                            path,
                            Leaf {
                                oid: entry.oid,
                                mode: entry.mode,
                            },
                        );
                    }
                }
            }
            let mut next_add_sub = BTreeMap::new();
            for (dir, oid) in std::mem::take(&mut add_sub) {
                let entries = cache.read_tree(oid)?;
                for entry in entries.iter() {
                    let path = join(&dir, &entry.name);
                    if entry.mode == DIRECTORY_MODE {
                        next_add_sub.insert(path, entry.oid);
                    } else {
                        add_leaves.insert(
                            path,
                            Leaf {
                                oid: entry.oid,
                                mode: entry.mode,
                            },
                        );
                    }
                }
            }
            rem_sub = next_rem_sub;
            add_sub = next_add_sub;
        }

        // Expand any leftover unmatched subtrees ONLY when the opposite side has
        // leaves that could potentially match them.
        if !rem_sub.is_empty() && !add_leaves.is_empty() {
            for (dir, oid) in rem_sub {
                cache.expand_subtree_all(&dir, oid, 0, &mut rem_leaves)?;
            }
        }
        if !add_sub.is_empty() && !rem_leaves.is_empty() {
            for (dir, oid) in add_sub {
                cache.expand_subtree_all(&dir, oid, 0, &mut add_leaves)?;
            }
        }

        for (path, leaf) in rem_leaves {
            this.removed_leaves.insert(path.clone(), leaf);
            this.insert_unmatched_removed(path, leaf);
        }
        for (path, leaf) in add_leaves {
            this.added_leaves.insert(path.clone(), leaf);
            this.insert_unmatched_added(path, leaf);
        }

        // Exact blob-OID pairing on the remaining leaves (non-gitlink).
        this.pair_exact_remaining();
        Ok(this)
    }

    fn insert_exact_subtree(&mut self, old_dir: Vec<u8>, new_dir: Vec<u8>, oid: Oid) {
        self.add_subtree_votes(&old_dir, &new_dir, oid);
        self.exact_subtrees_by_new
            .insert(new_dir.clone(), old_dir.clone());
        self.exact_subtrees_by_old.insert(old_dir, (new_dir, oid));
        self.resolved_dir_cache.clear();
    }

    fn remove_exact_subtree(&mut self, old_dir: &[u8]) -> Option<(Vec<u8>, Oid)> {
        let (new_dir, oid) = self.exact_subtrees_by_old.remove(old_dir)?;
        self.exact_subtrees_by_new.remove(&new_dir);
        self.remove_subtree_votes(old_dir, &new_dir, oid);
        self.resolved_dir_cache.clear();
        Some((new_dir, oid))
    }

    fn add_subtree_votes(&mut self, old_dir: &[u8], new_dir: &[u8], oid: Oid) {
        // Every leaf inside `old_dir` shares its basename with `new_dir`, so
        // `old_dir -> new_dir` gets a vote, and ancestors with matching basenames
        // inherit the vote up the chain (matching `directory::directories`).
        let mut old = old_dir;
        let mut new = new_dir;
        loop {
            if old.is_empty() || old == new {
                break;
            }
            self.dir_votes
                .entry(old.to_vec())
                .or_default()
                .entry(new.to_vec())
                .or_default()
                .subtrees
                .push(oid);
            if basename(old) != basename(new) || new.is_empty() {
                break;
            }
            old = parent(old);
            new = parent(new);
        }
    }

    fn remove_subtree_votes(&mut self, old_dir: &[u8], new_dir: &[u8], oid: Oid) {
        let mut old = old_dir;
        let mut new = new_dir;
        loop {
            if old.is_empty() || old == new {
                break;
            }
            if let Some(targets) = self.dir_votes.get_mut(old) {
                if let Some(vote) = targets.get_mut(new) {
                    if let Some(pos) = vote.subtrees.iter().position(|&id| id == oid) {
                        vote.subtrees.swap_remove(pos);
                    }
                    if vote.is_empty() {
                        targets.remove(new);
                    }
                }
                if targets.is_empty() {
                    self.dir_votes.remove(old);
                }
            }
            if basename(old) != basename(new) || new.is_empty() {
                break;
            }
            old = parent(old);
            new = parent(new);
        }
    }

    fn add_leaf_votes(&mut self, from: &[u8], to: &[u8]) {
        let (mut old, mut new) = (from, to);
        loop {
            let shared = basename(old) == basename(new);
            (old, new) = (parent(old), parent(new));
            if old.is_empty() || old == new {
                break;
            }
            self.dir_votes
                .entry(old.to_vec())
                .or_default()
                .entry(new.to_vec())
                .or_default()
                .leaves += 1;
            if !shared || new.is_empty() {
                break;
            }
        }
        self.resolved_dir_cache.clear();
    }

    fn remove_leaf_votes(&mut self, from: &[u8], to: &[u8]) {
        let (mut old, mut new) = (from, to);
        loop {
            let shared = basename(old) == basename(new);
            (old, new) = (parent(old), parent(new));
            if old.is_empty() || old == new {
                break;
            }
            if let Some(targets) = self.dir_votes.get_mut(old) {
                if let Some(vote) = targets.get_mut(new) {
                    vote.leaves = vote.leaves.saturating_sub(1);
                    if vote.is_empty() {
                        targets.remove(new);
                    }
                }
                if targets.is_empty() {
                    self.dir_votes.remove(old);
                }
            }
            if !shared || new.is_empty() {
                break;
            }
        }
        self.resolved_dir_cache.clear();
    }

    fn insert_unmatched_removed(&mut self, path: Vec<u8>, leaf: Leaf) {
        if leaf.mode == GITLINK_MODE {
            return;
        }
        self.unmatched_rem_by_base
            .entry(basename(&path).to_vec())
            .or_default()
            .insert(path.clone());
        let key = (leaf.oid, leaf.mode & 0o170000);
        self.dirty_content.insert(key);
        self.sources.entry(key).or_default().insert(path.clone());
        self.unmatched_removed.insert(path, leaf);
    }

    fn remove_unmatched_removed(&mut self, path: &[u8]) {
        if let Some(leaf) = self.unmatched_removed.remove(path) {
            let key = (leaf.oid, leaf.mode & 0o170000);
            if let Some(paths) = self.sources.get_mut(&key) {
                paths.remove(path);
                if paths.is_empty() {
                    self.sources.remove(&key);
                }
            }
            let base = basename(path);
            if let Some(set) = self.unmatched_rem_by_base.get_mut(base) {
                set.remove(path);
                if set.is_empty() {
                    self.unmatched_rem_by_base.remove(base);
                }
            }
        }
    }

    fn insert_unmatched_added(&mut self, path: Vec<u8>, leaf: Leaf) {
        if leaf.mode == GITLINK_MODE {
            return;
        }
        self.unmatched_add_by_base
            .entry(basename(&path).to_vec())
            .or_default()
            .insert(path.clone());
        let key = (leaf.oid, leaf.mode & 0o170000);
        self.dirty_content.insert(key);
        self.destinations
            .entry(key)
            .or_default()
            .insert(path.clone());
        self.unmatched_added.insert(path, leaf);
    }

    fn remove_unmatched_added(&mut self, path: &[u8]) {
        if let Some(leaf) = self.unmatched_added.remove(path) {
            let key = (leaf.oid, leaf.mode & 0o170000);
            if let Some(paths) = self.destinations.get_mut(&key) {
                paths.remove(path);
                if paths.is_empty() {
                    self.destinations.remove(&key);
                }
            }
            let base = basename(path);
            if let Some(set) = self.unmatched_add_by_base.get_mut(base) {
                set.remove(path);
                if set.is_empty() {
                    self.unmatched_add_by_base.remove(base);
                }
            }
        }
    }

    /// Pair exact `(blob_oid, file_type)` matches across `removed_leaves` and `added_leaves`
    /// that are not yet paired, preferring same-basename then path order.
    fn pair_exact_remaining(&mut self) {
        // Existing pairs cannot participate until an endpoint is evicted.
        // Revisit only content buckets that gained a candidate.
        for key in std::mem::take(&mut self.dirty_content) {
            let (Some(sources), Some(destinations)) =
                (self.sources.get(&key), self.destinations.get(&key))
            else {
                continue;
            };
            let mut by_name: BTreeMap<&[u8], VecDeque<&Vec<u8>>> = BTreeMap::new();
            for from in sources {
                by_name.entry(basename(from)).or_default().push_back(from);
            }
            let mut available = sources.iter().collect::<BTreeSet<_>>();
            let mut pairs = Vec::new();
            for to in destinations {
                let preferred = by_name.get_mut(basename(to)).and_then(|queue| {
                    while let Some(candidate) = queue.pop_front() {
                        if available.remove(candidate) {
                            return Some(candidate);
                        }
                    }
                    None
                });
                let Some(from) = preferred.or_else(|| available.pop_first()) else {
                    break;
                };
                pairs.push((from.clone(), to.clone()));
            }
            record_stat(|s| s.exact_candidate_visits += (sources.len() + pairs.len()) as u64);
            for (from, to) in pairs {
                self.remove_unmatched_removed(&from);
                self.remove_unmatched_added(&to);
                self.add_leaf_votes(&from, &to);
                self.exact_pairs_rev.insert(to.clone(), from.clone());
                self.exact_pairs.insert(from, to);
            }
        }
    }

    fn exact_subtree_for_old(&self, path: &[u8]) -> Option<(&[u8], &[u8], Oid)> {
        for anc in parents(path).rev() {
            if let Some((old_dir, (new_dir, oid))) = self.exact_subtrees_by_old.get_key_value(anc) {
                return Some((old_dir.as_slice(), new_dir.as_slice(), *oid));
            }
        }
        None
    }

    fn exact_subtree_for_new(&self, path: &[u8]) -> Option<(&[u8], &[u8])> {
        for anc in parents(path).rev() {
            if let Some((new_dir, old_dir)) = self.exact_subtrees_by_new.get_key_value(anc) {
                return Some((new_dir.as_slice(), old_dir.as_slice()));
            }
        }
        None
    }

    /// Resolve multiple unresolved inexact left-side sources together so
    /// competing destinations are arbitrated by candidate slots instead of
    /// falling back to a full-tree merge.
    pub(super) fn resolve_left_renames_batch(
        &mut self,
        cache: &mut TreeCache<'_>,
        from_paths: &[Vec<u8>],
    ) -> Result<(), Error> {
        if self.threshold == 0 || self.threshold >= 100 || self.unmatched_added.is_empty() {
            return Ok(());
        }
        let mut unresolved: Vec<(&[u8], Leaf)> = Vec::new();
        for path in from_paths {
            if self.exact_subtree_for_old(path).is_some()
                || self.exact_pairs.contains_key(path)
                || self.inexact_resolved.contains_key(path)
            {
                continue;
            }
            if let Some(&leaf) = self.unmatched_removed.get(path)
                && (leaf.mode & 0o170000) == 0o100000
            {
                unresolved.push((path.as_slice(), leaf));
            }
        }
        if unresolved.len() < 2 {
            return Ok(());
        }
        // Try O(1) fast paths (unique basename and directory-rename-guided
        // destination) first so bulk directory renames with thousands of
        // unmatched files never scan the full unmatched_added matrix.
        let mut remaining: Vec<(&[u8], Leaf)> = Vec::new();
        for (from, src_leaf) in unresolved {
            if let Some(found) = self.resolve_inexact_fast(cache, from, src_leaf)? {
                record_stat(|s| s.rename_cache_misses += 1);
                self.inexact_rev.insert(found.clone(), from.to_vec());
                self.add_leaf_votes(from, &found);
                self.inexact_resolved.insert(from.to_vec(), Some(found));
            } else {
                remaining.push((from, src_leaf));
            }
        }
        if remaining.len() < 2 {
            return Ok(());
        }
        let unresolved = remaining;
        let targets: Vec<(&Vec<u8>, &Leaf)> = self
            .unmatched_added
            .iter()
            .filter(|(p, leaf)| {
                (leaf.mode & 0o170000) == 0o100000 && !self.inexact_rev.contains_key(*p)
            })
            .collect();
        if targets.is_empty() {
            for (from, _) in unresolved {
                self.inexact_resolved.insert(from.to_vec(), None);
            }
            return Ok(());
        }
        let sources_count = self
            .unmatched_removed
            .len()
            .saturating_sub(self.inexact_rev.len())
            .max(unresolved.len());
        if self.rename_limit > 0
            && (sources_count as u128).saturating_mul(targets.len() as u128)
                > (self.rename_limit as u128).saturating_mul(self.rename_limit as u128)
        {
            for (from, _) in unresolved {
                self.inexact_resolved.insert(from.to_vec(), None);
            }
            return Ok(());
        }
        let src_entries: Vec<IndexEntry> = unresolved
            .iter()
            .map(|&(p, leaf)| IndexEntry {
                path: p.to_vec(),
                mode: leaf.mode,
                id: leaf.oid.into(),
                stage: 0,
                assume_unchanged: false,
                skip_worktree: false,
                intent_to_add: false,
            })
            .collect();
        let tgt_entries: Vec<IndexEntry> = targets
            .into_iter()
            .map(|(p, &leaf)| IndexEntry {
                path: p.clone(),
                mode: leaf.mode,
                id: leaf.oid.into(),
                stage: 0,
                assume_unchanged: false,
                skip_worktree: false,
                intent_to_add: false,
            })
            .collect();
        let src_refs: Vec<&IndexEntry> = src_entries.iter().collect();
        let tgt_refs: Vec<&IndexEntry> = tgt_entries.iter().collect();
        let mut limit = crate::rename::Limit::new(self.rename_limit);
        let pairs = crate::rename::detect_limited(
            &src_refs,
            &tgt_refs,
            self.threshold,
            crate::rename::Mode::Renames,
            &mut limit,
            |entry| {
                record_stat(|s| s.rename_blob_reads += 1);
                cache.read_blob(entry.id.oid())
            },
        )?;
        let mut by_from: BTreeMap<Vec<u8>, Vec<u8>> = BTreeMap::new();
        for (to, pair) in pairs {
            by_from.insert(pair.from, to);
        }
        for (from, _) in unresolved {
            record_stat(|s| s.rename_cache_misses += 1);
            let found = by_from.remove(from);
            if let Some(ref to) = found {
                self.inexact_rev.insert(to.clone(), from.to_vec());
                self.add_leaf_votes(from, to);
            }
            self.inexact_resolved.insert(from.to_vec(), found);
        }
        Ok(())
    }

    /// Resolve where `from` (a path present in `base_tree` and absent in `ours_tree`)
    /// moved in `ours_tree`.
    pub(super) fn resolve_left_rename(
        &mut self,
        cache: &mut TreeCache<'_>,
        from: &[u8],
    ) -> Result<Option<Vec<u8>>, Error> {
        if self.threshold == 0 {
            return Ok(None);
        }
        // 1. Exact subtree rename hit (O(depth), zero blob reads).
        if let Some((old_dir, new_dir, _)) = self.exact_subtree_for_old(from) {
            record_stat(|s| s.rename_cache_hits += 1);
            let suffix = &from[old_dir.len() + 1..];
            return Ok(Some(join(new_dir, suffix)));
        }
        // 2. Exact blob rename hit (O(log n), zero blob reads).
        if let Some(to) = self.exact_pairs.get(from) {
            record_stat(|s| s.rename_cache_hits += 1);
            return Ok(Some(to.clone()));
        }
        // 3. Previously resolved inexact rename cache hit.
        if let Some(cached) = self.inexact_resolved.get(from) {
            record_stat(|s| s.rename_cache_hits += 1);
            return Ok(cached.clone());
        }
        // 4. Only unmatched regular files can match inexactly when threshold < 100.
        if self.threshold >= 100 {
            return Ok(None);
        }
        let Some(&src_leaf) = self.unmatched_removed.get(from) else {
            return Ok(None);
        };
        if (src_leaf.mode & 0o170000) != 0o100000 {
            return Ok(None);
        }
        record_stat(|s| s.rename_cache_misses += 1);
        let found = self.resolve_inexact_single(cache, from, src_leaf)?;
        if let Some(ref to) = found {
            self.inexact_rev.insert(to.clone(), from.to_vec());
            self.add_leaf_votes(from, to);
        }
        self.inexact_resolved.insert(from.to_vec(), found.clone());
        Ok(found)
    }

    fn resolve_inexact_fast(
        &mut self,
        cache: &mut TreeCache<'_>,
        from: &[u8],
        src_leaf: Leaf,
    ) -> Result<Option<Vec<u8>>, Error> {
        let base = basename(from);
        let min_score = u32::from(self.threshold) * 600;

        // Fast path A: Unique basename across unmatched removed & added (matches
        // `crate::rename` unique-basename rule: threshold = (t + 100) / 2).
        if let (Some(rem_set), Some(add_set)) = (
            self.unmatched_rem_by_base.get(base),
            self.unmatched_add_by_base.get(base),
        ) && rem_set.len() == 1
        {
            let mut free_adds = add_set
                .iter()
                .filter(|p| !self.inexact_rev.contains_key(*p));
            if let (Some(cand), None) = (free_adds.next(), free_adds.next())
                && let Some(&dst_leaf) = self.unmatched_added.get(cand)
                && (dst_leaf.mode & 0o170000) == 0o100000
            {
                let unique_threshold = ((u16::from(self.threshold) + 100) / 2) as u8;
                let src_size = cache.blob_size(src_leaf.oid)?;
                let dst_size = cache.blob_size(dst_leaf.oid)?;
                if crate::rename::sizes_allow(src_size, dst_size, unique_threshold) {
                    record_stat(|s| s.rename_blob_reads += 2);
                    let src_bytes = cache.read_blob(src_leaf.oid)?;
                    let dst_bytes = cache.read_blob(dst_leaf.oid)?;
                    let unique_min = (u32::from(self.threshold) + 100) * 300;
                    let mut dest = crate::rename::Destination::new(&dst_bytes);
                    if dest.score(&src_bytes, unique_threshold) >= unique_min {
                        return Ok(Some(cand.clone()));
                    }
                }
            }
        }

        // Fast path B: Directory-rename-guided basename lookup!
        // When `from`'s parent directory has a known directory rename `old_dir -> new_dir`
        // (from exact subtrees / exact blob pairs), check `new_dir/<suffix>` first in
        // just 2 blob reads instead of scanning thousands of unrelated files.
        for old_dir in parents(from).rev() {
            if let Some(new_dir) = self.resolve_dir_rename_inner(cache, old_dir, false)? {
                let suffix = &from[old_dir.len() + 1..];
                let cand = if new_dir.is_empty() {
                    suffix.to_vec()
                } else {
                    join(&new_dir, suffix)
                };
                if !self.inexact_rev.contains_key(&cand)
                    && let Some(&dst_leaf) = self.unmatched_added.get(&cand)
                    && (dst_leaf.mode & 0o170000) == 0o100000
                {
                    let src_size = cache.blob_size(src_leaf.oid)?;
                    let dst_size = cache.blob_size(dst_leaf.oid)?;
                    if crate::rename::sizes_allow(src_size, dst_size, self.threshold) {
                        record_stat(|s| s.rename_blob_reads += 2);
                        let src_bytes = cache.read_blob(src_leaf.oid)?;
                        let dst_bytes = cache.read_blob(dst_leaf.oid)?;
                        let mut dest = crate::rename::Destination::new(&dst_bytes);
                        if dest.score(&src_bytes, self.threshold) >= min_score {
                            return Ok(Some(cand));
                        }
                    }
                }
                break;
            }
        }

        Ok(None)
    }

    fn resolve_inexact_single(
        &mut self,
        cache: &mut TreeCache<'_>,
        from: &[u8],
        src_leaf: Leaf,
    ) -> Result<Option<Vec<u8>>, Error> {
        if let Some(found) = self.resolve_inexact_fast(cache, from, src_leaf)? {
            return Ok(Some(found));
        }

        // General fallback: respect `merge.renameLimit` on the remaining unmatched matrix.
        let targets: Vec<_> = self
            .unmatched_added
            .iter()
            .filter(|(p, leaf)| {
                (leaf.mode & 0o170000) == 0o100000 && !self.inexact_rev.contains_key(*p)
            })
            .collect();
        if targets.is_empty() {
            return Ok(None);
        }
        let sources_count = self
            .unmatched_removed
            .len()
            .saturating_sub(self.inexact_rev.len())
            .max(1);
        if self.rename_limit > 0
            && (sources_count as u128).saturating_mul(targets.len() as u128)
                > (self.rename_limit as u128).saturating_mul(self.rename_limit as u128)
        {
            return Ok(None);
        }

        let src_entry = IndexEntry {
            path: from.to_vec(),
            mode: src_leaf.mode,
            id: src_leaf.oid.into(),
            stage: 0,
            assume_unchanged: false,
            skip_worktree: false,
            intent_to_add: false,
        };
        let target_entries: Vec<IndexEntry> = targets
            .into_iter()
            .map(|(p, &leaf)| IndexEntry {
                path: p.clone(),
                mode: leaf.mode,
                id: leaf.oid.into(),
                stage: 0,
                assume_unchanged: false,
                skip_worktree: false,
                intent_to_add: false,
            })
            .collect();
        let src_refs = [&src_entry];
        let tgt_refs: Vec<&IndexEntry> = target_entries.iter().collect();
        let mut limit = crate::rename::Limit::new(self.rename_limit);
        let pairs = crate::rename::detect_limited(
            &src_refs,
            &tgt_refs,
            self.threshold,
            crate::rename::Mode::Renames,
            &mut limit,
            |entry| {
                record_stat(|s| s.rename_blob_reads += 1);
                cache.read_blob(entry.id.oid())
            },
        )?;
        Ok(pairs.into_keys().next())
    }

    /// Reverse lookup: did `ours` rename some `from` TO `to`?
    pub(super) fn resolve_left_rename_to(&self, to: &[u8]) -> Option<Vec<u8>> {
        if self.threshold == 0 {
            return None;
        }
        if let Some((new_dir, old_dir)) = self.exact_subtree_for_new(to) {
            let suffix = &to[new_dir.len() + 1..];
            return Some(join(old_dir, suffix));
        }
        if let Some(from) = self.exact_pairs_rev.get(to) {
            return Some(from.clone());
        }
        if let Some(from) = self.inexact_rev.get(to) {
            return Some(from.clone());
        }
        None
    }

    /// Resolve the directory rename target for `old_dir` (which must be emptied in `ours_tree`).
    pub(super) fn resolve_dir_rename(
        &mut self,
        cache: &mut TreeCache<'_>,
        old_dir: &[u8],
    ) -> Result<Option<Vec<u8>>, Error> {
        self.resolve_dir_rename_inner(cache, old_dir, true)
    }

    fn resolve_dir_rename_inner(
        &mut self,
        cache: &mut TreeCache<'_>,
        old_dir: &[u8],
        allow_inexact: bool,
    ) -> Result<Option<Vec<u8>>, Error> {
        if old_dir.is_empty() || self.threshold == 0 {
            return Ok(None);
        }
        if let Some(cached) = self.resolved_dir_cache.get(old_dir) {
            return Ok(cached.clone());
        }
        // A directory that still exists in `ours_tree` is NOT emptied.
        if cache.has_dir(self.ours_tree, old_dir)? {
            self.resolved_dir_cache.insert(old_dir.to_vec(), None);
            return Ok(None);
        }
        // 1. Direct exact subtree match or descendant of an exact subtree match.
        if let Some((new_dir, _)) = self.exact_subtrees_by_old.get(old_dir) {
            let res = Some(new_dir.clone());
            self.resolved_dir_cache
                .insert(old_dir.to_vec(), res.clone());
            return Ok(res);
        }
        if let Some((anc_old, anc_new, _)) = self.exact_subtree_for_old(old_dir) {
            let suffix = &old_dir[anc_old.len() + 1..];
            let res = Some(join(anc_new, suffix));
            self.resolved_dir_cache
                .insert(old_dir.to_vec(), res.clone());
            return Ok(res);
        }
        // 2. Consult `dir_votes[old_dir]`.
        let Some(candidates) = self.dir_votes.get(old_dir).cloned() else {
            if !allow_inexact {
                return Ok(None);
            }
            // No exact votes yet — check if unmatched removed files under `old_dir`
            // resolve inexactly!
            let prefix = [old_dir, b"/"].concat();
            let pending: Vec<Vec<u8>> = self
                .unmatched_removed
                .range(prefix.clone()..)
                .take_while(|(p, _)| p.starts_with(&prefix))
                .map(|(p, _)| p.clone())
                .collect();
            for from in pending {
                let _ = self.resolve_left_rename(cache, &from)?;
            }
            let Some(candidates) = self.dir_votes.get(old_dir).cloned() else {
                self.resolved_dir_cache.insert(old_dir.to_vec(), None);
                return Ok(None);
            };
            return self.pick_dir_winner(cache, old_dir, candidates, true);
        };
        self.pick_dir_winner(cache, old_dir, candidates, allow_inexact)
    }

    fn pick_dir_winner(
        &mut self,
        cache: &mut TreeCache<'_>,
        old_dir: &[u8],
        candidates: BTreeMap<Vec<u8>, DirVote>,
        allow_inexact: bool,
    ) -> Result<Option<Vec<u8>>, Error> {
        if candidates.is_empty() {
            if allow_inexact {
                self.resolved_dir_cache.insert(old_dir.to_vec(), None);
            }
            return Ok(None);
        }
        // If there is a single candidate and no unresolved removed files in `old_dir`
        // that could outvote it, pick it in O(1) without expanding subtrees!
        let prefix = [old_dir, b"/"].concat();
        let unresolved_under: Vec<Vec<u8>> = if self.threshold < 100 {
            self.unmatched_removed
                .range(prefix.clone()..)
                .take_while(|(p, _)| p.starts_with(&prefix))
                .filter(|(p, _)| !self.inexact_resolved.contains_key(*p))
                .map(|(p, _)| p.clone())
                .collect()
        } else {
            Vec::new()
        };

        if candidates.len() == 1 {
            let (only_dest, vote) = candidates.iter().next().ok_or(WorkflowError::Malformed(
                "non-empty directory rename candidates",
            ))?;
            // Fast path: if all existing votes go to `only_dest` and either there are
            // no unresolved files or `only_dest` already has strictly more direct leaf
            // votes than the number of unresolved files, `only_dest` is guaranteed winner!
            if unresolved_under.is_empty() || vote.leaves > unresolved_under.len() {
                let res = Some(only_dest.clone());
                self.resolved_dir_cache
                    .insert(old_dir.to_vec(), res.clone());
                return Ok(res);
            }
            // Also check subtree counts before giving up on the fast path.
            let mut total = vote.leaves;
            for &sub_oid in &vote.subtrees {
                total = total.saturating_add(cache.count_subtree_leaves(sub_oid, 0)?);
                if total > unresolved_under.len() {
                    let res = Some(only_dest.clone());
                    self.resolved_dir_cache
                        .insert(old_dir.to_vec(), res.clone());
                    return Ok(res);
                }
            }
        }

        if !allow_inexact {
            // Hint-only mode: pick current strict leader from known votes without
            // triggering recursive inexact resolution.
            let mut ranked = Vec::with_capacity(candidates.len());
            for (dest, vote) in candidates {
                let mut count = vote.leaves;
                for sub_oid in vote.subtrees {
                    count = count.saturating_add(cache.count_subtree_leaves(sub_oid, 0)?);
                }
                if count > 0 {
                    ranked.push((dest, count));
                }
            }
            ranked.sort_unstable_by_key(|(_, count)| std::cmp::Reverse(*count));
            if ranked.len() > 1 && ranked[0].1 == ranked[1].1 {
                return Ok(None);
            }
            return Ok(ranked.into_iter().next().map(|(dest, _)| dest));
        }

        // Contested directory: resolve remaining unmatched files under `old_dir`
        // and compute exact leaf counts for strict majority voting + tie detection.
        for from in unresolved_under {
            let _ = self.resolve_left_rename(cache, &from)?;
        }
        let Some(final_candidates) = self.dir_votes.get(old_dir).cloned() else {
            self.resolved_dir_cache.insert(old_dir.to_vec(), None);
            return Ok(None);
        };
        let mut ranked = Vec::with_capacity(final_candidates.len());
        for (dest, vote) in final_candidates {
            let mut count = vote.leaves;
            for sub_oid in vote.subtrees {
                count = count.saturating_add(cache.count_subtree_leaves(sub_oid, 0)?);
            }
            if count > 0 {
                ranked.push((dest, count));
            }
        }
        ranked.sort_unstable_by_key(|(_, count)| std::cmp::Reverse(*count));
        let winner = if ranked.len() > 1 && ranked[0].1 == ranked[1].1 {
            None
        } else {
            ranked.into_iter().next().map(|(dest, _)| dest)
        };
        self.resolved_dir_cache
            .insert(old_dir.to_vec(), winner.clone());
        Ok(winner)
    }

    /// Split an exact subtree match along `target_path` (either on old or new side),
    /// keeping untouched sibling subtrees collapsed in `exact_subtrees_*`.
    fn split_exact_subtree_for_path(
        &mut self,
        cache: &mut TreeCache<'_>,
        target_path: &[u8],
        is_old_side: bool,
    ) -> Result<(), Error> {
        let hit = if is_old_side {
            self.exact_subtree_for_old(target_path)
                .map(|(old_dir, _, _)| old_dir.to_vec())
                .or_else(|| {
                    self.exact_subtrees_by_old
                        .contains_key(target_path)
                        .then(|| target_path.to_vec())
                })
        } else {
            self.exact_subtree_for_new(target_path)
                .map(|(_, old_dir)| old_dir.to_vec())
                .or_else(|| self.exact_subtrees_by_new.get(target_path).cloned())
        };
        let Some(old_dir) = hit else {
            return Ok(());
        };
        let Some((new_dir, oid)) = self.remove_exact_subtree(&old_dir) else {
            return Ok(());
        };
        let rel = if is_old_side {
            target_path
                .strip_prefix(old_dir.as_slice())
                .and_then(|rest| rest.strip_prefix(b"/"))
                .unwrap_or(&[])
        } else {
            target_path
                .strip_prefix(new_dir.as_slice())
                .and_then(|rest| rest.strip_prefix(b"/"))
                .unwrap_or(&[])
        };
        self.split_subtree_rec(cache, &old_dir, &new_dir, oid, rel, 0)
    }

    fn split_subtree_rec(
        &mut self,
        cache: &mut TreeCache<'_>,
        old_dir: &[u8],
        new_dir: &[u8],
        oid: Oid,
        rel: &[u8],
        depth: usize,
    ) -> Result<(), Error> {
        if depth >= MAX_TREE_DEPTH {
            return Err(Error::UnsupportedCapability("tree plumbing depth limit"));
        }
        let target_comp = rel.split(|&b| b == b'/').next().unwrap_or(&[]);
        let rest_rel = rel
            .iter()
            .position(|&b| b == b'/')
            .map_or(&[][..], |slash| &rel[slash + 1..]);
        let entries = cache.read_tree(oid)?;
        for entry in entries.iter() {
            let child_old = join(old_dir, &entry.name);
            let child_new = join(new_dir, &entry.name);
            if entry.mode == DIRECTORY_MODE {
                if !target_comp.is_empty() && entry.name.as_slice() == target_comp {
                    self.split_subtree_rec(
                        cache,
                        &child_old,
                        &child_new,
                        entry.oid,
                        rest_rel,
                        depth + 1,
                    )?;
                } else {
                    self.insert_exact_subtree(child_old, child_new, entry.oid);
                }
            } else {
                let leaf = Leaf {
                    oid: entry.oid,
                    mode: entry.mode,
                };
                self.removed_leaves.insert(child_old.clone(), leaf);
                self.added_leaves.insert(child_new.clone(), leaf);
                if leaf.mode != GITLINK_MODE {
                    self.add_leaf_votes(&child_old, &child_new);
                    self.exact_pairs_rev
                        .insert(child_new.clone(), child_old.clone());
                    self.exact_pairs.insert(child_old, child_new);
                }
            }
        }
        Ok(())
    }

    /// Incrementally update the cache from `(old_base, old_ours)` to `(new_base, new_ours)`
    /// touching ONLY the paths modified by the step (`right_delta` and `ours_edits`).
    pub(super) fn advance(
        &mut self,
        cache: &mut TreeCache<'_>,
        new_base: Oid,
        new_ours: Oid,
        right_delta: &FlatDelta,
        ours_edits: &BTreeMap<Vec<u8>, Option<Leaf>>,
    ) -> Result<(), Error> {
        self.base_tree = new_base;
        self.ours_tree = new_ours;
        self.resolved_dir_cache.clear();
        if self.threshold == 0 {
            return Ok(());
        }

        let mut affected = BTreeSet::new();
        for p in right_delta
            .removed
            .keys()
            .chain(right_delta.added.keys())
            .chain(right_delta.modified.keys())
            .chain(ours_edits.keys())
        {
            affected.insert(p.clone());
        }
        if affected.is_empty() {
            return Ok(());
        }

        // 1. Split any exact subtree matches that contain an affected path.
        for p in &affected {
            self.split_exact_subtree_for_path(cache, p, true)?;
            self.split_exact_subtree_for_path(cache, p, false)?;
        }

        // 2. Evict old entries for affected paths and unpair any partners so they
        //    can participate cleanly in re-matching.
        for p in &affected {
            self.evict_path_state(p);
        }

        // 3. Re-insert current `(new_base, new_ours)` exclusive status for affected paths.
        for p in &affected {
            let b = cache.lookup_leaf(new_base, p)?;
            let o = cache.lookup_leaf(new_ours, p)?;
            match (b, o) {
                (Some(leaf), None) => {
                    self.removed_leaves.insert(p.clone(), leaf);
                    self.insert_unmatched_removed(p.clone(), leaf);
                }
                (None, Some(leaf)) => {
                    self.added_leaves.insert(p.clone(), leaf);
                    self.insert_unmatched_added(p.clone(), leaf);
                }
                _ => {}
            }
        }

        // 4. Re-pair exact blob matches among currently unpaired entries (e.g.
        //    when `drivers/hwmon/k10temp.c` and `pilots/hwmon/k10temp.c` both
        //    advanced to the exact same new blob OID!).
        self.pair_exact_remaining();
        Ok(())
    }

    fn evict_path_state(&mut self, path: &[u8]) {
        self.removed_leaves.remove(path);
        self.added_leaves.remove(path);
        self.remove_unmatched_removed(path);
        self.remove_unmatched_added(path);

        if let Some(partner_to) = self.exact_pairs.remove(path) {
            self.exact_pairs_rev.remove(&partner_to);
            self.remove_leaf_votes(path, &partner_to);
            if let Some(&leaf) = self.added_leaves.get(&partner_to) {
                self.insert_unmatched_added(partner_to, leaf);
            }
        }
        if let Some(partner_from) = self.exact_pairs_rev.remove(path) {
            self.exact_pairs.remove(&partner_from);
            self.remove_leaf_votes(&partner_from, path);
            if let Some(&leaf) = self.removed_leaves.get(&partner_from) {
                self.insert_unmatched_removed(partner_from, leaf);
            }
        }
        if let Some(resolved) = self.inexact_resolved.remove(path)
            && let Some(partner_to) = resolved
        {
            self.inexact_rev.remove(&partner_to);
            self.remove_leaf_votes(path, &partner_to);
        }
        if let Some(partner_from) = self.inexact_rev.remove(path) {
            self.inexact_resolved.remove(&partner_from);
            self.remove_leaf_votes(&partner_from, path);
        }
    }
}

pub(super) enum StepOutcome {
    Clean {
        edits: BTreeMap<Vec<u8>, Option<Leaf>>,
        blobs: Blobs,
        right_delta: FlatDelta,
    },
    Conflict {
        edits: BTreeMap<Vec<u8>, Option<Leaf>>,
        blobs: Blobs,
        stages: BTreeMap<Vec<u8>, Stages>,
    },
    Fallback,
}

/// Merge a single rebase pick `(base_tree, ours_tree, theirs_tree)` incrementally
/// using `TreeCache` and `LeftRenameCache`, touching only paths affected by the pick.
#[allow(clippy::too_many_arguments)]
pub(super) fn merge_pick_step(
    repo: &Repository,
    hash: HashKind,
    cache: &mut TreeCache<'_>,
    left_cache: &mut LeftRenameCache,
    base_tree: Oid,
    ours_tree: Oid,
    theirs_tree: Oid,
    (base_label, theirs_label): (&[u8], &[u8]),
    strategy: StrategyOptions,
) -> Result<StepOutcome, Error> {
    if base_tree == theirs_tree {
        return Ok(StepOutcome::Clean {
            edits: BTreeMap::new(),
            blobs: Blobs::new(),
            right_delta: FlatDelta::default(),
        });
    }
    let Some(right_delta) = cache.diff_trees_flat(base_tree, theirs_tree, MAX_FLAT_RIGHT_DELTA)?
    else {
        return Ok(StepOutcome::Fallback);
    };

    // Arbitrate multiple unmatched inexact sources in a single batch so
    // competing destinations are resolved without falling back to full merge.
    if left_cache.threshold > 0
        && left_cache.threshold < 100
        && !left_cache.unmatched_added.is_empty()
    {
        let batch: Vec<Vec<u8>> = right_delta
            .modified
            .keys()
            .chain(right_delta.removed.keys())
            .filter(|p| left_cache.unmatched_removed.contains_key(*p))
            .cloned()
            .collect();
        if batch.len() >= 2 {
            left_cache.resolve_left_renames_batch(cache, &batch)?;
        }
    }

    // 1. Resolve relevant left-side (`base -> ours`) renames for touched paths.
    let mut step_renames = Renames::default();
    for from in right_delta
        .modified
        .keys()
        .chain(right_delta.removed.keys())
    {
        if cache.lookup_leaf(ours_tree, from)?.is_none()
            && let Some(to) = left_cache.resolve_left_rename(cache, from)?
        {
            step_renames.left.insert(from.clone(), to);
        }
    }
    // Check rename/add collisions where `ours` renamed something to a path `theirs` added.
    for to in right_delta.added.keys() {
        if let Some(from) = left_cache.resolve_left_rename_to(to)
            && cache.lookup_leaf(base_tree, &from)?.is_some()
            && cache.lookup_leaf(ours_tree, &from)?.is_none()
        {
            step_renames.left.insert(from, to.clone());
        }
    }

    // 2. Resolve right-side (`base -> theirs`) renames if this pick both deleted and added files.
    if left_cache.threshold > 0 && !right_delta.removed.is_empty() && !right_delta.added.is_empty()
    {
        let right_removed: Vec<IndexEntry> = right_delta
            .removed
            .iter()
            .filter(|(_, leaf)| leaf.mode != GITLINK_MODE)
            .map(|(path, &leaf)| IndexEntry {
                path: path.clone(),
                mode: leaf.mode,
                id: leaf.oid.into(),
                stage: 0,
                assume_unchanged: false,
                skip_worktree: false,
                intent_to_add: false,
            })
            .collect();
        let right_added: Vec<IndexEntry> = right_delta
            .added
            .iter()
            .filter(|(_, leaf)| leaf.mode != GITLINK_MODE)
            .map(|(path, &leaf)| IndexEntry {
                path: path.clone(),
                mode: leaf.mode,
                id: leaf.oid.into(),
                stage: 0,
                assume_unchanged: false,
                skip_worktree: false,
                intent_to_add: false,
            })
            .collect();
        if !right_removed.is_empty() && !right_added.is_empty() {
            // Check if any right-deleted directory was emptied AND left added files there
            // (rare, fall back to full if so).
            let mut right_emptied = false;
            if left_cache.dir_policy != Policy::Disabled {
                let mut checked_dirs = BTreeSet::new();
                for dir in right_delta.removed.keys().flat_map(|path| parents(path)) {
                    if !dir.is_empty()
                        && checked_dirs.insert(dir)
                        && !cache.has_dir(theirs_tree, dir)?
                        && cache.has_dir(ours_tree, dir)?
                    {
                        // Check if ours added any path under `dir` that wasn't in base.
                        let old_sub = match cache.lookup(base_tree, dir)? {
                            Some(EntryKind::Tree(id)) => Some(id),
                            _ => None,
                        };
                        let ours_sub = match cache.lookup(ours_tree, dir)? {
                            Some(EntryKind::Tree(id)) => Some(id),
                            _ => None,
                        };
                        if old_sub != ours_sub {
                            right_emptied = true;
                            break;
                        }
                    }
                }
            }
            if right_emptied {
                return Ok(StepOutcome::Fallback);
            }
            let rem_refs: Vec<&IndexEntry> = right_removed.iter().collect();
            let add_refs: Vec<&IndexEntry> = right_added.iter().collect();
            let mut pairs = crate::rename::detect_merge(
                &rem_refs,
                &add_refs,
                100,
                |_| true,
                |e| {
                    record_stat(|s| s.rename_blob_reads += 1);
                    cache.read_blob(e.id.oid())
                },
            )?;
            if left_cache.threshold < 100 {
                let used: BTreeSet<&Vec<u8>> = pairs.values().map(|p| &p.from).collect();
                let mut relevant_sources = Vec::new();
                for entry in &right_removed {
                    if !used.contains(&entry.path)
                        && cache.lookup_leaf(ours_tree, &entry.path)?
                            != right_delta.removed.get(&entry.path).copied()
                    {
                        relevant_sources.push(entry);
                    }
                }
                let targets: Vec<&IndexEntry> = right_added
                    .iter()
                    .filter(|e| !pairs.contains_key(&e.path))
                    .collect();
                if !relevant_sources.is_empty() && !targets.is_empty() {
                    let mut limit = crate::rename::Limit::new(left_cache.rename_limit);
                    let more = crate::rename::detect_limited(
                        &relevant_sources,
                        &targets,
                        left_cache.threshold,
                        crate::rename::Mode::Renames,
                        &mut limit,
                        |e| {
                            record_stat(|s| s.rename_blob_reads += 1);
                            cache.read_blob(e.id.oid())
                        },
                    )?;
                    pairs.extend(more);
                }
            }
            for (to, pair) in pairs {
                let from = pair.from;
                if cache.lookup_leaf(ours_tree, &from)? != right_delta.removed.get(&from).copied() {
                    step_renames.right.insert(from, to);
                }
            }
        }
    }

    // 3. Plan directory-rename relocations for files `theirs` added under directories
    //    that `ours` emptied and renamed.
    if left_cache.threshold > 0
        && left_cache.dir_policy != Policy::Disabled
        && !right_delta.added.is_empty()
    {
        let conflict = left_cache.dir_policy == Policy::Conflict;
        let mut emptied_dirs = BTreeSet::new();
        let mut seen_dirs = BTreeSet::new();
        for path in right_delta.added.keys() {
            let dir = parent(path);
            if !dir.is_empty()
                && seen_dirs.insert(dir.to_vec())
                && !cache.has_dir(ours_tree, dir)?
                && cache.has_dir(base_tree, dir)?
            {
                emptied_dirs.insert(dir.to_vec());
            }
        }
        if !emptied_dirs.is_empty() {
            let mut moves = Vec::new();
            let mut destinations = BTreeSet::new();
            let mut ambiguous = BTreeSet::new();
            for (path, &added_leaf) in &right_delta.added {
                if cache.lookup(ours_tree, path)?.is_some() {
                    continue;
                }
                if !parents(path).any(|dir| emptied_dirs.contains(dir)) {
                    continue;
                }
                let mut target_dir = None;
                for anc in parents(path).rev() {
                    if let Some(dest) = left_cache.resolve_dir_rename(cache, anc)? {
                        target_dir = Some((anc, dest));
                        break;
                    }
                }
                let Some((old, new)) = target_dir else {
                    continue;
                };
                let suffix = &path[old.len() + 1..];
                let to = if new.is_empty() {
                    suffix.to_vec()
                } else {
                    join(&new, suffix)
                };
                // Match `directory::renames` destination occupancy rules.
                let in_theirs = cache.lookup(theirs_tree, &to)?;
                let in_ours = cache.lookup(ours_tree, &to)?;
                let in_base = cache.lookup(base_tree, &to)?;
                let theirs_blocks = matches!(in_theirs, Some(EntryKind::Leaf(_)));
                let ours_blocks = match in_ours {
                    Some(EntryKind::Leaf(leaf)) => in_base.is_some() || leaf != added_leaf,
                    _ => false,
                };
                if theirs_blocks || ours_blocks {
                    continue;
                }
                if !destinations.insert(to.clone()) {
                    ambiguous.insert(to.clone());
                }
                moves.push(Movement {
                    from: path.clone(),
                    to,
                    ours: false,
                    conflict,
                });
            }
            moves.retain(|m| !ambiguous.contains(&m.to));
            step_renames.moves = moves;
        }
    }

    // 4. Collect the tiny set of touched paths and check for D/F collisions against
    //    the full `ours_tree` and `theirs_tree`!
    let mut touched = BTreeSet::new();
    for p in right_delta
        .removed
        .keys()
        .chain(right_delta.added.keys())
        .chain(right_delta.modified.keys())
    {
        touched.insert(p.clone());
    }
    for (from, to) in step_renames.left.iter().chain(step_renames.right.iter()) {
        touched.insert(from.clone());
        touched.insert(to.clone());
    }
    for m in &step_renames.moves {
        touched.insert(m.from.clone());
        touched.insert(m.to.clone());
    }

    // Check D/F collisions: if any path we may place in the merged result collides
    // with an existing directory or file ancestor in `ours_tree` or `theirs_tree`,
    // fall back to full flat merge for exact D/F conflict sibling naming.
    for p in &touched {
        if cache.has_dir(ours_tree, p)? || cache.has_dir(theirs_tree, p)? {
            return Ok(StepOutcome::Fallback);
        }
        for anc in parents(p) {
            if cache.lookup_leaf(ours_tree, anc)?.is_some()
                || cache.lookup_leaf(theirs_tree, anc)?.is_some()
            {
                return Ok(StepOutcome::Fallback);
            }
        }
    }

    // 5. Build mini 3-way trees containing ONLY the touched paths!
    let mut mini_base = Tree::new();
    let mut mini_ours = Tree::new();
    let mut mini_theirs = Tree::new();
    for p in &touched {
        if let Some(leaf) = cache.lookup_leaf(base_tree, p)? {
            mini_base.insert(p.clone(), leaf);
        }
        if let Some(leaf) = cache.lookup_leaf(ours_tree, p)? {
            mini_ours.insert(p.clone(), leaf);
        }
        if let Some(leaf) = cache.lookup_leaf(theirs_tree, p)? {
            mini_theirs.insert(p.clone(), leaf);
        }
    }
    let original_mini_ours = mini_ours.clone();

    // 6. Run the exact same alignment + 3-way resolution logic as `IntegrationPlan::build`.
    let style = repo.conflict_style()?;
    let labels = [b"HEAD".as_slice(), theirs_label];
    let mut attributes = AttributeCache::default();
    let mut aligned_blobs = Blobs::new();

    let aligned = if !step_renames.left.is_empty() || !step_renames.right.is_empty() {
        super::super::merge_tree::align(
            [&mut mini_base, &mut mini_ours, &mut mini_theirs],
            &step_renames,
            labels,
            0,
            |attr_path, label_paths, fallback, stages| match super::super::merge_tree::resolve_path(
                repo, attr_path, stages,
            )? {
                EntryPlan::Resolved(Some(leaf)) => Ok(((leaf, leaf), false)),
                EntryPlan::Resolved(None) => Ok((fallback, false)),
                EntryPlan::Unmerged(_) => Ok((fallback, true)),
                EntryPlan::MergeBlob { mode, .. } => {
                    let (attrs, _) = attributes.query(&repo.inner, attr_path, false, |name| {
                        let Some(leaf) = cache.lookup_leaf(ours_tree, name)? else {
                            return Ok(None);
                        };
                        if !matches!(leaf.mode, 0o100644 | 0o100755) {
                            return Ok(None);
                        }
                        if let Some(bytes) = aligned_blobs.get(&leaf.oid) {
                            return Ok(Some(bytes.clone()));
                        }
                        Ok(Some(cache.read_blob(leaf.oid)?))
                    })?;
                    let driver = repo.merge_driver(&attrs)?;
                    let [old, ours_bytes, theirs_bytes] = [stages.base, stages.ours, stages.theirs]
                        .map(|leaf| {
                            leaf.map(|leaf| {
                                if let Some(bytes) = aligned_blobs.get(&leaf.oid) {
                                    Ok(bytes.clone())
                                } else {
                                    cache.read_blob(leaf.oid)
                                }
                            })
                            .transpose()
                        });
                    let (old, ours_bytes, theirs_bytes) = (
                        old?.unwrap_or_default(),
                        ours_bytes?.unwrap_or_default(),
                        theirs_bytes?.unwrap_or_default(),
                    );
                    let [ours_label, ancestor, theirs_label] =
                        super::super::merge_tree::collision_labels(label_paths, labels, base_label);
                    let merge_labels = merge::MergeLabels {
                        ours: &ours_label,
                        base: &ancestor,
                        theirs: &theirs_label,
                    };
                    let mut options = strategy.blob_options();
                    options.marker_width = 8;
                    let result = driver.apply(options, &ours_bytes, &theirs_bytes, |options| {
                        if strategy.patience {
                            patience::merge(
                                [&old, &ours_bytes, &theirs_bytes],
                                merge_labels,
                                style,
                                options,
                            )
                        } else {
                            lines::blob(
                                &old,
                                &ours_bytes,
                                &theirs_bytes,
                                merge_labels,
                                style,
                                options,
                            )
                        }
                    });
                    match result.map_err(|_| WorkflowError::Limit("three-way line merge work"))? {
                        BlobPlan::Clean(data) => {
                            let oid = hash_object(hash, ObjectKind::Blob, &data)?.oid();
                            aligned_blobs.insert(oid, data);
                            let leaf = Leaf { oid, mode };
                            Ok(((leaf, leaf), false))
                        }
                        BlobPlan::Conflict(data) => {
                            let oid = hash_object(hash, ObjectKind::Blob, &data)?.oid();
                            aligned_blobs.insert(oid, data);
                            let leaf = Leaf { oid, mode };
                            Ok(((leaf, leaf), true))
                        }
                        BlobPlan::BinaryConflict => Ok((fallback, true)),
                    }
                }
            },
        )?
    } else {
        super::super::merge_tree::Alignment::default()
    };

    let mut paths = changed_paths(&mini_base, &mini_theirs);
    // Distinct symlink vs regular-file type conflict needs worktree `lstat` for sibling naming.
    for path in &paths {
        if let (Some(&a), Some(&b)) = (mini_ours.get(path), mini_theirs.get(path)) {
            let old = mini_base.get(path).copied();
            if matches!(
                (a.mode, b.mode),
                (0o120000, 0o100644 | 0o100755) | (0o100644 | 0o100755, 0o120000)
            ) && old != Some(a)
                && old != Some(b)
            {
                return Ok(StepOutcome::Fallback);
            }
        }
    }

    paths.extend(
        aligned
            .tree
            .keys()
            .chain(&aligned.nested_conflicts)
            .chain(&aligned.force_conflict)
            .filter(|path| {
                [&mini_base, &mini_ours, &mini_theirs]
                    .iter()
                    .any(|tree| tree.contains_key(*path))
            })
            .cloned(),
    );

    let mut result_tree = mini_ours.clone();
    for path in paths.iter().chain(aligned.conflicts.keys()) {
        result_tree.remove(path);
    }
    result_tree.extend(aligned.tree);
    let mut stages_map = aligned.conflicts;
    let mut new_blobs = Blobs::new();

    for path in &paths {
        let stages = Stages {
            base: mini_base.get(path).copied(),
            ours: mini_ours.get(path).copied(),
            theirs: mini_theirs.get(path).copied(),
        };
        if stages_map.contains_key(path) {
            continue;
        }
        let resolved = match super::super::merge_tree::resolve_path(repo, path, stages)? {
            EntryPlan::Resolved(leaf) => {
                if aligned.nested_conflicts.contains(path) {
                    stages_map.insert(path.clone(), stages);
                }
                leaf
            }
            EntryPlan::Unmerged(_) => {
                if let (Some(a), Some(b)) = (stages.ours, stages.theirs)
                    && a.mode == 0o120000
                    && b.mode == 0o120000
                {
                    match strategy.favor {
                        merge::Favor::Ours => Some(a),
                        merge::Favor::Theirs => Some(b),
                        merge::Favor::None | merge::Favor::Union => {
                            stages_map.insert(path.clone(), stages);
                            Some(a)
                        }
                    }
                } else {
                    stages_map.insert(path.clone(), stages);
                    stages.ours.or(stages.theirs)
                }
            }
            EntryPlan::MergeBlob { mode, .. } => {
                let (attrs, _) = attributes.query(&repo.inner, path, false, |name| {
                    let Some(leaf) = cache.lookup_leaf(ours_tree, name)? else {
                        return Ok(None);
                    };
                    if !matches!(leaf.mode, 0o100644 | 0o100755) {
                        return Ok(None);
                    }
                    if let Some(bytes) = aligned_blobs.get(&leaf.oid) {
                        return Ok(Some(bytes.clone()));
                    }
                    Ok(Some(cache.read_blob(leaf.oid)?))
                })?;
                let driver = repo.merge_driver(&attrs)?;
                let base_leaf = super::super::merge_tree::regular_base(stages);
                let [base_b, ours_b, theirs_b] =
                    [base_leaf, stages.ours, stages.theirs].map(|leaf| {
                        leaf.map(|leaf| {
                            if let Some(bytes) = aligned_blobs.get(&leaf.oid) {
                                Ok(bytes.clone())
                            } else {
                                cache.read_blob(leaf.oid)
                            }
                        })
                        .transpose()
                    });
                let (base_b, ours_b, theirs_b) = (
                    base_b?.unwrap_or_default(),
                    ours_b?.unwrap_or_default(),
                    theirs_b?.unwrap_or_default(),
                );
                let [ours_label, ancestor, theirs_label] =
                    aligned.marker_paths.labels(path, labels, base_label);
                let merge_labels = merge::MergeLabels {
                    ours: &ours_label,
                    base: &ancestor,
                    theirs: &theirs_label,
                };
                let driver = if base_leaf.is_none()
                    && [&ours_b, &theirs_b]
                        .iter()
                        .any(|data| data.iter().take(8000).copied().any(merge::binary_byte))
                {
                    super::super::merge_tree::MergeDriver::Binary
                } else {
                    driver
                };
                let result = driver.apply(strategy.blob_options(), &ours_b, &theirs_b, |options| {
                    if strategy.patience {
                        patience::merge([&base_b, &ours_b, &theirs_b], merge_labels, style, options)
                    } else {
                        lines::blob(&base_b, &ours_b, &theirs_b, merge_labels, style, options)
                    }
                });
                let mode_conflict = base_leaf.is_none()
                    && matches!((stages.ours, stages.theirs), (Some(a), Some(b)) if a.mode != b.mode);
                let bytes =
                    match result.map_err(|_| WorkflowError::Limit("three-way line merge work"))? {
                        BlobPlan::Clean(data) => {
                            if mode_conflict
                                || aligned.force_conflict.contains(path)
                                || aligned.nested_conflicts.contains(path)
                            {
                                stages_map.insert(path.clone(), stages);
                            }
                            Some(data)
                        }
                        BlobPlan::Conflict(data) => {
                            stages_map.insert(path.clone(), stages);
                            Some(data)
                        }
                        BlobPlan::BinaryConflict => {
                            stages_map.insert(path.clone(), stages);
                            None
                        }
                    };
                if let Some(data) = bytes {
                    let oid = hash_object(hash, ObjectKind::Blob, &data)?.oid();
                    new_blobs.insert(oid, data);
                    Some(Leaf { oid, mode })
                } else {
                    stages.ours.map(|leaf| Leaf { mode, ..leaf })
                }
            }
        };
        if let Some(leaf) = resolved {
            result_tree.insert(path.clone(), leaf);
        }
    }

    if !aligned_blobs.is_empty() {
        for leaf in result_tree.values().copied().chain(
            stages_map
                .values()
                .flat_map(|s| [s.base, s.ours, s.theirs].into_iter().flatten()),
        ) {
            if let Some(data) = aligned_blobs.remove(&leaf.oid) {
                new_blobs.insert(leaf.oid, data);
            }
        }
    }

    for movement in step_renames.moves {
        movement.relocate(&mut result_tree, &mut stages_map);
    }

    // Verify no internal file/directory conflict among the merged mini-tree entries.
    if !merge::file_directory_conflicts(result_tree.keys().map(Vec::as_slice)).is_empty() {
        return Ok(StepOutcome::Fallback);
    }

    // Compute exact delta from `original_mini_ours` to `result_tree`.
    let mut edits = BTreeMap::new();
    for path in original_mini_ours
        .keys()
        .chain(result_tree.keys())
        .collect::<BTreeSet<_>>()
    {
        let before = original_mini_ours.get(path).copied();
        let after = result_tree.get(path).copied();
        if before != after {
            edits.insert(path.clone(), after);
        }
    }

    if stages_map.is_empty() {
        Ok(StepOutcome::Clean {
            edits,
            blobs: new_blobs,
            right_delta,
        })
    } else {
        Ok(StepOutcome::Conflict {
            edits,
            blobs: new_blobs,
            stages: stages_map,
        })
    }
}
