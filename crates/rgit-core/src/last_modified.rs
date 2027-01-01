//! Native `git last-modified` implementation (Git 2.52+).
//!
//! For each selected path in a target tree, walks commit history from newest to
//! oldest using subtree-pruned tree comparisons and exits as soon as every
//! active path has been resolved.

use std::cmp::Reverse;
use std::collections::{BinaryHeap, HashMap, HashSet};

use rgit_kernel::tree::TreeMode;

use crate::{
    BStr, Error, GraphLimits, ObjectId, ObjectKind, Repository,
    history_filter::TreeChanges,
    inspection::{InspectionObjects, decode_tree},
    log_show::Commit,
    pathspec::Pathspecs,
    rev_list::{Order, RevListOptions},
    store::{HashKind, commit_graph::WalkGraph},
};

/// Options for [`Repository::last_modified`].
#[derive(Clone, Debug, Default)]
pub struct LastModifiedOptions {
    /// Recurse into subtrees (`-r` / `--recursive`).
    pub recursive: bool,
    /// Show tree entries as well when recursing (`-t` / `--show-trees`).
    pub show_trees: bool,
    /// Maximum recursion depth (`--max-depth=<n>`). Overrides `recursive`.
    pub max_depth: Option<usize>,
    /// Revision or revision range (defaults to `HEAD` when empty).
    pub revisions: Vec<Vec<u8>>,
    /// Optional repo-relative pathspecs (preserving trailing `/` when supplied).
    pub paths: Vec<Vec<u8>>,
}

/// One resolved `<commit> <path>` result row.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LastModifiedEntry {
    pub commit: ObjectId,
    /// True when the path was unmodified throughout a bounded revision range
    /// and therefore resolved at a boundary commit (`^<oid>`).
    pub boundary: bool,
    pub path: Vec<u8>,
}

/// Git 2.56 emits paths resolved at the same commit in path-table order.
/// Black-box fixtures show FNV-1 buckets, initially 64, growing fourfold
/// above 80% occupancy. New paths precede older collisions and each resize
/// reverses the chains already inserted. Apply those permutations once,
/// before the walk, so the final tie breaker is just the path index.
fn order_paths(paths: &mut [Vec<u8>]) {
    let mut buckets = 64;
    paths.reverse();
    while paths.len() > buckets * 4 / 5 {
        let start = paths.len() - (buckets * 4 / 5 + 1);
        paths[start..].reverse();
        buckets *= 4;
    }
    paths.sort_by_cached_key(|path| {
        let hash = path.iter().fold(2_166_136_261u32, |hash, &byte| {
            hash.wrapping_mul(16_777_619) ^ u32::from(byte)
        });
        hash as usize % buckets
    });
}

struct CommitMeta {
    position: Option<u32>,
    time: i64,
    tree: ObjectId,
    parents: Vec<ObjectId>,
}

/// Normalized pathspec for `last-modified` tree selection.
struct PathFilter<'a> {
    /// Exact literal specs (with whether a trailing slash was given).
    literals: Vec<(Vec<u8>, bool)>,
    /// Fallback compiled `Pathspecs` when magic/globs are used.
    wild: Option<Pathspecs<'a>>,
}

impl<'a> PathFilter<'a> {
    fn compile(
        raw_paths: &[Vec<u8>],
        wild_storage: &'a mut Vec<Vec<u8>>,
    ) -> Result<Option<Self>, Error> {
        if raw_paths.is_empty() {
            return Ok(None);
        }
        let mut literals = Vec::new();
        let mut has_wild = false;
        wild_storage.clear();
        for raw in raw_paths {
            if raw.starts_with(b":")
                || raw.contains(&b'*')
                || raw.contains(&b'?')
                || raw.contains(&b'[')
            {
                has_wild = true;
            }
            let trailing_slash = raw.ends_with(b"/");
            let mut clean = raw.as_slice();
            while let Some(rest) = clean.strip_prefix(b"./") {
                clean = rest;
            }
            while let Some(rest) = clean.strip_suffix(b"/") {
                clean = rest;
            }
            if clean == b"." {
                clean = b"";
            }
            literals.push((clean.to_vec(), trailing_slash));
            wild_storage.push(if clean.is_empty() {
                b".".to_vec()
            } else {
                clean.to_vec()
            });
        }
        let wild = if has_wild {
            Some(Pathspecs::new(wild_storage)?)
        } else {
            None
        };
        Ok(Some(Self { literals, wild }))
    }

    /// Returns `(directly_matched, forced_descend, child_subtree_matched)` for a
    /// tree at `path`.
    fn classify_tree(&self, path: &[u8]) -> Result<(bool, bool, bool), Error> {
        if let Some(wild) = &self.wild {
            let direct = wild.matches_directory(path)?;
            let descend = wild.may_match_below(path);
            return Ok((direct, descend, direct));
        }
        let mut direct = false;
        let mut forced_descend = false;
        let mut child_subtree = false;
        for (spec, trailing_slash) in &self.literals {
            if spec.is_empty() {
                direct = true;
                child_subtree = true;
            } else if spec.as_slice() == path {
                if *trailing_slash {
                    forced_descend = true;
                    child_subtree = true;
                } else {
                    direct = true;
                    child_subtree = true;
                }
            } else if spec.len() > path.len() && spec.starts_with(path) && spec[path.len()] == b'/'
            {
                forced_descend = true;
            } else if path.len() > spec.len() && path.starts_with(spec) && path[spec.len()] == b'/'
            {
                direct = true;
                child_subtree = true;
            }
        }
        Ok((direct, forced_descend, child_subtree))
    }

    fn matches_leaf(&self, path: &[u8]) -> Result<bool, Error> {
        if let Some(wild) = &self.wild {
            return wild.matches_in_tree(path);
        }
        for (spec, trailing_slash) in &self.literals {
            if spec.is_empty() {
                return Ok(true);
            }
            if spec.as_slice() == path && !trailing_slash {
                return Ok(true);
            }
            if path.len() > spec.len() && path.starts_with(spec) && path[spec.len()] == b'/' {
                return Ok(true);
            }
        }
        Ok(false)
    }
}

impl Repository {
    /// Compute the commit that last modified each selected entry in the target
    /// tree.
    pub fn last_modified(
        &self,
        options: &LastModifiedOptions,
    ) -> Result<Vec<LastModifiedEntry>, Error> {
        let revisions: Vec<Vec<u8>> = if options.revisions.is_empty() {
            vec![b"HEAD".to_vec()]
        } else {
            options.revisions.clone()
        };

        // HEAD and the history walk share one pack catalog, including when
        // the repository has no worktree.
        let mut reader = InspectionObjects::new(self, &self.common_anchor()?)?;
        reader.expect_long_walk();
        // Parse positive tip and any excluded boundary commits.
        let mut positive_tips = Vec::new();
        let mut has_exclusions = false;
        for rev in &revisions {
            if rev.starts_with(b"^") {
                has_exclusions = true;
                // Validate excluded revision resolves.
                self.commit_id(BStr::new(&rev[1..]))?;
            } else if let Some(pos) = rev.windows(2).position(|w| w == b"..")
                && !rev[pos..].starts_with(b"...")
            {
                has_exclusions = true;
                let left = if pos == 0 {
                    b"HEAD".as_slice()
                } else {
                    &rev[..pos]
                };
                let right_raw = &rev[pos + 2..];
                let right = if right_raw.is_empty() {
                    b"HEAD".as_slice()
                } else {
                    right_raw
                };
                self.commit_id(BStr::new(left))?;
                positive_tips.push(self.commit_id(BStr::new(right))?);
            } else if rev == b"HEAD" {
                positive_tips.push(reader.head_commit(self)?);
            } else {
                positive_tips.push(self.commit_id(BStr::new(rev))?);
            }
        }

        if positive_tips.is_empty() {
            return Err(Error::UnsupportedCapability(
                "last-modified requires a positive revision",
            ));
        }
        if positive_tips.len() > 1 {
            return Err(Error::UnsupportedCapability(
                "last-modified supports a single starting revision",
            ));
        }
        let tip = positive_tips[0];

        // For bounded ranges (e.g. `base..HEAD`), resolve the exact included and
        // boundary commit sets using rev_list (which accelerates via commit-graph).
        let boundary_set: HashSet<ObjectId> = if has_exclusions {
            let rev_bstrs: Vec<&BStr> = revisions.iter().map(BStr::new).collect();
            let walk = self.rev_list(
                &rev_bstrs,
                &RevListOptions {
                    order: Order::Default,
                    boundary: true,
                    ..RevListOptions::default()
                },
                GraphLimits::default(),
            )?;
            if walk.commits.is_empty() {
                return Ok(Vec::new());
            }
            walk.boundary.into_iter().collect()
        } else {
            HashSet::new()
        };

        let hash = self.object_hash();
        let mut changes = TreeChanges::with_reader(reader);
        let reader = &mut changes.objects;
        let mut commit_cache: HashMap<ObjectId, CommitMeta> = HashMap::new();

        let tip_meta = load_commit(reader, &mut commit_cache, tip, hash, None)?;
        let tip_tree = tip_meta.tree;
        let tip_time = tip_meta.time;

        let mut wild_storage = Vec::new();
        let filter = PathFilter::compile(&options.paths, &mut wild_storage)?;
        let effective_max_depth = match (options.max_depth, options.recursive) {
            (Some(d), _) => d,
            (None, true) => usize::MAX,
            (None, false) => 0,
        };

        let mut target_paths: Vec<Vec<u8>> = Vec::new();
        collect_target_paths(
            &mut changes,
            hash,
            tip_tree,
            b"",
            0,
            effective_max_depth,
            options.show_trees,
            filter.as_ref(),
            filter.is_none(),
            &mut target_paths,
        )?;

        if target_paths.is_empty() {
            return Ok(Vec::new());
        }

        order_paths(&mut target_paths);
        // Pre-split each path into components for fast hierarchical comparisons.
        let path_components: Vec<Vec<&[u8]>> = target_paths
            .iter()
            .map(|p| p.split(|&b| b == b'/').collect())
            .collect();

        // Keep path keys in output-index order. The active subset varies
        // both as rows resolve and as the walk splits across merge parents.
        let common = self.common_anchor()?;
        let keys: Vec<_> = target_paths.iter().map(Vec::as_slice).collect();
        let mut graph = None;
        if self.config_bool("core.commitgraph")? != Some(false)
            && self.config_bool("commitgraph.readchangedpaths")? != Some(false)
            && !self.has_history_overrides(&common, GraphLimits::default())?
            && crate::replace::for_reads(&self.inner)?.is_empty()
            && let Some(rows) = WalkGraph::open_query(&common.sub(b"objects")?, hash, &keys)?
        {
            if let Some(pos) = rows.position(tip.oid())
                && rows.time(pos) == tip_time
                && rows.tree(pos)? == tip_tree.oid()
                && rows
                    .parents(pos)
                    .iter()
                    .map(|&p| rows.id(p))
                    .eq(tip_meta.parents.iter().map(|id| id.oid()))
            {
                tip_meta.position = Some(pos);
                graph = Some(rows);
            } else {
                rows.check_query()?;
            }
        }

        let mut results = Vec::with_capacity(target_paths.len());
        // Equal timestamps retain discovery order, including the order of
        // merge parents. Object IDs would give different ties for each hash.
        let mut next = 0usize;
        let mut heap = BinaryHeap::from([(tip_time, Reverse(next), tip)]);
        let mut pending = HashMap::<ObjectId, Vec<usize>>::new();
        // Compare contiguous groups of siblings, without rebuilding a map of
        // every outstanding file at each ancestor. Keep the output index
        // separate so grouping never changes Git's hash-bucket order.
        let mut ordered: Vec<_> = (0..target_paths.len()).collect();
        ordered.sort_unstable_by_key(|&i| &path_components[i]);
        pending.insert(tip, ordered);

        // Each path belongs to exactly one pending commit. Transfer it to
        // the first TREESAME parent, or emit it here if no parent matches.
        while let Some((_, _, mut cid)) = heap.pop() {
            let Some(mut active) = pending.remove(&cid) else {
                continue;
            };
            // With only one pending claim there is no timestamp tie to
            // settle. Follow a run of Bloom misses directly by position,
            // avoiding a heap round trip and an OID search at every edge.
            if pending.is_empty()
                && !has_exclusions
                && let Some(rows) = &graph
                && let Some(start) = commit_cache.get(&cid).and_then(|meta| meta.position)
            {
                let mut pos = start;
                let mut skipped = 0;
                while rows.unchanged_active(pos, &active) {
                    let Some(&parent) = rows.parents(pos).first() else {
                        break;
                    };
                    skipped += 1;
                    if skipped >= rows.len() {
                        return Err(Error::GraphCycle);
                    }
                    pos = parent;
                }
                if skipped > 0 {
                    cid = rows.id(pos).into();
                    crate::store::count_work(|work| work.graph_visited_nodes += skipped - 1);
                }
                rows.check_query()?;
            }
            let boundary = boundary_set.contains(&cid);
            if !boundary {
                let meta = load_commit(
                    &mut changes.objects,
                    &mut commit_cache,
                    cid,
                    hash,
                    graph.as_ref(),
                )?;
                let tree = meta.tree;
                let unchanged = graph
                    .as_ref()
                    .zip(meta.position)
                    .is_some_and(|(rows, pos)| rows.unchanged_active(pos, &active));
                for parent in meta.parents.clone() {
                    if active.is_empty() {
                        break;
                    }
                    let previous = load_commit(
                        &mut changes.objects,
                        &mut commit_cache,
                        parent,
                        hash,
                        graph.as_ref(),
                    )?;
                    let mut same = Vec::new();
                    let mut diff = Vec::new();
                    if unchanged || tree == previous.tree {
                        same = std::mem::take(&mut active);
                    } else {
                        // A claim reaches this commit only via TREESAME
                        // edges, so each active entry still equals the tip.
                        // For a small tail of paths, reuse the hot tip tree
                        // instead of inflating both sides of every Bloom hit.
                        let reference = if active.len() <= 64 { tip_tree } else { tree };
                        partition_treesame(
                            &mut changes,
                            hash,
                            reference,
                            previous.tree,
                            &path_components,
                            &active,
                            0,
                            &mut same,
                            &mut diff,
                        )?;
                    }
                    if !same.is_empty() {
                        let entry = pending.entry(parent).or_insert_with(|| {
                            next += 1;
                            heap.push((previous.time, Reverse(next), parent));
                            Vec::new()
                        });
                        if entry.is_empty() {
                            *entry = same;
                        } else {
                            // Two paths of history rejoin here.
                            entry.extend(same);
                            entry.sort_unstable_by_key(|&i| &path_components[i]);
                        }
                    }
                    active = diff;
                }
            }
            if graph.is_some() && !active.is_empty() && cid != tip {
                let (kind, _) = changes.objects.read(cid)?;
                if kind != ObjectKind::Commit {
                    return Err(Error::UnexpectedKind {
                        expected: ObjectKind::Commit,
                        actual: kind,
                    });
                }
            }
            active.sort_unstable();
            results.extend(active.into_iter().map(|idx| LastModifiedEntry {
                commit: cid,
                boundary,
                path: target_paths[idx].clone(),
            }));
        }
        if let Some(graph) = graph {
            graph.check_query()?;
        }
        Ok(results)
    }
}

fn load_commit<'a>(
    reader: &mut InspectionObjects,
    cache: &'a mut HashMap<ObjectId, CommitMeta>,
    id: ObjectId,
    hash: HashKind,
    graph: Option<&WalkGraph>,
) -> Result<&'a mut CommitMeta, Error> {
    use std::collections::hash_map::Entry;
    match cache.entry(id) {
        Entry::Occupied(entry) => Ok(entry.into_mut()),
        Entry::Vacant(slot) => {
            if let Some(rows) = graph {
                let pos = rows
                    .position(id.oid())
                    .ok_or(crate::store::Error::Malformed("missing graph parent"))?;
                crate::store::bump_graph_visited_nodes();
                let parents = rows
                    .parents(pos)
                    .iter()
                    .map(|&p| rows.id(p).into())
                    .collect();
                let meta = CommitMeta {
                    position: Some(pos),
                    time: rows.time(pos),
                    tree: rows.tree(pos)?.into(),
                    parents,
                };
                rows.check_query()?;
                return Ok(slot.insert(meta));
            }
            let (kind, data) = reader.read(id)?;
            if kind != ObjectKind::Commit {
                return Err(Error::UnexpectedKind {
                    expected: ObjectKind::Commit,
                    actual: kind,
                });
            }
            let parsed = Commit::parse(&data, hash)?;
            Ok(slot.insert(CommitMeta {
                position: None,
                time: parsed.committer.seconds,
                tree: parsed.tree,
                parents: parsed.parents,
            }))
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn collect_target_paths(
    changes: &mut TreeChanges,
    hash: HashKind,
    tree_id: ObjectId,
    prefix: &[u8],
    depth: usize,
    max_depth: usize,
    show_trees: bool,
    filter: Option<&PathFilter>,
    subtree_matched: bool,
    out: &mut Vec<Vec<u8>>,
) -> Result<(), Error> {
    let data = changes.read_tree(tree_id)?;
    for entry in decode_tree(&data, hash)? {
        let (name, mode, oid) = (entry.name, entry.mode, entry.oid.into());
        let path = if prefix.is_empty() {
            name.to_vec()
        } else {
            let mut p = Vec::with_capacity(prefix.len() + 1 + name.len());
            p.extend_from_slice(prefix);
            p.push(b'/');
            p.extend_from_slice(name);
            p
        };

        if mode == TreeMode::Tree {
            let (directly_matched, forced_descend, child_matched) = if subtree_matched {
                (true, false, true)
            } else if let Some(filter) = filter {
                filter.classify_tree(&path)?
            } else {
                (true, false, true)
            };

            let depth_allows_descend = depth < max_depth || forced_descend;
            if directly_matched || forced_descend {
                if depth_allows_descend {
                    if show_trees {
                        out.push(path.clone());
                    }
                    collect_target_paths(
                        changes,
                        hash,
                        oid,
                        &path,
                        depth + 1,
                        max_depth,
                        show_trees,
                        filter,
                        child_matched,
                        out,
                    )?;
                } else {
                    out.push(path);
                }
            }
        } else {
            let matched = if subtree_matched {
                true
            } else if let Some(filter) = filter {
                filter.matches_leaf(&path)?
            } else {
                true
            };
            if matched {
                out.push(path);
            }
        }
    }
    Ok(())
}

/// Partition `indices` into those whose entry in `c_tree` is identical to
/// `p_tree` (`same`) and those that differ (`diff`), skipping identical
/// subtrees in O(1) without reading their child tree objects.
#[allow(clippy::too_many_arguments)]
fn partition_treesame(
    changes: &mut TreeChanges,
    hash: HashKind,
    c_tree: ObjectId,
    p_tree: ObjectId,
    components: &[Vec<&[u8]>],
    indices: &[usize],
    level: usize,
    same: &mut Vec<usize>,
    diff: &mut Vec<usize>,
) -> Result<(), Error> {
    if c_tree == p_tree {
        same.extend_from_slice(indices);
        return Ok(());
    }

    // Keep only bounded raw tree bytes in the shared history cache.
    // Borrow names and sort by component (Git orders directories with a
    // trailing slash, which can put "a.c" before the directory "a").
    let current_data = changes.read_tree(c_tree)?;
    let previous_data = changes.read_tree(p_tree)?;
    let mut current_entries = decode_tree(&current_data, hash)?;
    let mut previous_entries = decode_tree(&previous_data, hash)?;
    for entries in [&mut current_entries, &mut previous_entries] {
        entries.sort_unstable_by(|a, b| a.name.cmp(b.name));
    }
    let lookup = |entries: &[rgit_kernel::tree::TreeEntry<'_>], name: &[u8]| {
        entries
            .binary_search_by(|entry| entry.name.cmp(name))
            .ok()
            .map(|i| (entries[i].mode, ObjectId::from(entries[i].oid)))
    };
    let mut rest = indices;
    while let Some(&first) = rest.first() {
        let name = components[first][level];
        let len = if rest.len() == 1 || components[rest[1]][level] != name {
            1
        } else {
            rest.partition_point(|&i| components[i][level] == name)
        };
        let (mut group, tail) = rest.split_at(len);
        rest = tail;
        let current = lookup(&current_entries, name);
        let previous = lookup(&previous_entries, name);
        if current == previous {
            same.extend_from_slice(group);
            continue;
        }
        // A directory's own row precedes all descendants in component order.
        if components[first].len() == level + 1 {
            diff.push(first);
            group = &group[1..];
        }
        if !group.is_empty() {
            if let (Some((TreeMode::Tree, child)), Some((TreeMode::Tree, parent))) =
                (current, previous)
            {
                partition_treesame(
                    changes,
                    hash,
                    child,
                    parent,
                    components,
                    group,
                    level + 1,
                    same,
                    diff,
                )?;
            } else {
                diff.extend_from_slice(group);
            }
        }
    }
    Ok(())
}
