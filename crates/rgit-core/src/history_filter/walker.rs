//! The lazily bounded commit walk behind `log`.
//!
//! Topological order needs to know that every child of a commit was shown
//! first. Reading the whole history answers that, but so do the generation
//! numbers of a commit-graph: a child always ranks above its parents, so
//! only commits ranked above the next candidate can still point at it. The
//! walk explores that far and no further. Range exclusions use the same
//! frontier.

#[path = "bounded.rs"]
mod bounded;

use std::{
    cmp::Reverse,
    collections::{BTreeMap, BinaryHeap, HashMap, HashSet},
    hash::{BuildHasherDefault, Hash, Hasher},
    rc::Rc,
    sync::atomic::{AtomicBool, Ordering},
};

/// Fast deterministic hasher for `u32` commit-graph positions. Positions are
/// dense OID-sorted integers, so one golden-ratio multiply avoids SipHash
/// overhead in topo/date child-count maps.
#[derive(Default)]
struct PosHasher(u64);

impl Hasher for PosHasher {
    #[inline]
    fn finish(&self) -> u64 {
        self.0
    }

    #[inline]
    fn write(&mut self, bytes: &[u8]) {
        for &b in bytes {
            self.0 = self.0.wrapping_mul(0x9e37_79b9_7f4a_7c15) ^ u64::from(b);
        }
    }

    #[inline]
    fn write_u32(&mut self, i: u32) {
        self.0 = u64::from(i).wrapping_mul(0x9e37_79b9_7f4a_7c15);
    }
}

type PosMap<V> = HashMap<u32, V, BuildHasherDefault<PosHasher>>;

use super::{Change, Changes, TreeChanges};
use crate::{
    Error, GraphLimits, IndexEntry, ObjectId, ObjectKind,
    inspection::{IdMap, InspectionObjects, decode_tree, store_corrupt},
    log_show::{Commit, HistoryOptions},
    pathspec::Pathspecs,
    rename::Rename,
    rev_list::{ListedCommit, Order, RevListOptions, Side},
    store::{
        HashKind,
        commit_graph::{BitSet, MAX_LEVEL, Parents, WalkGraph},
    },
};

fn limit_exceeded() -> Error {
    store_corrupt("History query limit exceeded")
}

/// A commit that the commit-graph file does not list.
struct Loose {
    id: ObjectId,
    tree: ObjectId,
    parents: Vec<u32>,
    time: i64,
    rank: u64,
}

/// Commit-graph rows, followed by the reachable commits newer than the file.
/// The file is closed under parents, so no row leads back to a loose commit.
pub(crate) struct LogGraph<'g> {
    rows: &'g WalkGraph,
    base: u32,
    loose: Vec<Loose>,
    slots: IdMap<u32>,
}

impl<'g> LogGraph<'g> {
    pub(crate) fn new(rows: &'g WalkGraph) -> Self {
        Self {
            rows,
            base: rows.len() as u32,
            loose: Vec::new(),
            slots: IdMap::default(),
        }
    }

    /// Bring a tip newer than the graph into its position space. Check
    /// every crossing against the object before trusting indexed edges.
    /// A stale row leaves the caller on its ordinary object walk.
    pub(crate) fn checked_tip(
        rows: &'g WalkGraph,
        tip: ObjectId,
        objects: &mut InspectionObjects,
    ) -> Result<Option<(Self, u32)>, Error> {
        let mut graph = Self::new(rows);
        let roots = graph.load(&[tip], objects, tip.kind(), GraphLimits::default())?;
        for pos in graph.indexed_entries(&roots) {
            let (kind, data) = objects.read(graph.id(pos))?;
            if kind != ObjectKind::Commit
                || !crate::rev_list::row_matches(rows, tip.kind(), pos, &data)?
            {
                return Ok(None);
            }
        }
        Ok(Some((graph, roots[0])))
    }

    pub(super) fn is_indexed(&self, id: ObjectId) -> bool {
        self.rows.position(id.oid()).is_some()
    }

    /// Look up a filter endpoint without extending the walk to its history.
    pub(crate) fn position(&self, id: ObjectId) -> Option<u32> {
        self.rows
            .position(id.oid())
            .or_else(|| self.slots.get(&id).copied())
    }

    /// The position of `id`, after making room for a loose commit.
    fn admit(&mut self, id: ObjectId) -> u32 {
        if let Some(pos) = self.rows.position(id.oid()) {
            return pos;
        }
        let next = self.base + self.loose.len() as u32;
        let pos = *self.slots.entry(id).or_insert(next);
        if pos == next {
            self.loose.push(Loose {
                id,
                tree: id,
                parents: Vec::new(),
                time: 0,
                rank: 0,
            });
        }
        pos
    }

    /// Read the loose commits behind `roots`, keeping only their links.
    pub(super) fn load(
        &mut self,
        roots: &[ObjectId],
        objects: &mut InspectionObjects,
        hash: HashKind,
        limits: GraphLimits,
    ) -> Result<Vec<u32>, Error> {
        self.load_with_overrides(roots, objects, hash, limits, None)
    }

    /// Ref comparisons also share the unindexed suffix, including for
    /// shallow repositories where the stored graph must be empty.
    pub(crate) fn load_with_overrides(
        &mut self,
        roots: &[ObjectId],
        objects: &mut InspectionObjects,
        hash: HashKind,
        limits: GraphLimits,
        mut overrides: Option<&mut crate::graph::ParentOverrides>,
    ) -> Result<Vec<u32>, Error> {
        let positions = roots.iter().map(|&id| self.admit(id)).collect();
        let mut next = 0;
        let mut edges = 0usize;
        while let Some(&Loose { id, .. }) = self.loose.get(next) {
            if next >= limits.max_commits {
                return Err(limit_exceeded());
            }
            let (kind, data) = objects.read(id)?;
            if kind != ObjectKind::Commit {
                return Err(Error::UnexpectedKind {
                    expected: ObjectKind::Commit,
                    actual: kind,
                });
            }
            let commit = Commit::parse(&data, hash)?;
            edges = edges.saturating_add(commit.parents.len());
            if edges > limits.max_parent_links {
                return Err(limit_exceeded());
            }
            let parents = match overrides.as_mut() {
                Some(cuts) => cuts.take_parents(id, commit.parents),
                None => commit.parents,
            };
            let parents = parents.into_iter().map(|id| self.admit(id)).collect();
            self.loose[next] = Loose {
                id,
                tree: commit.tree,
                parents,
                time: commit.committer.seconds,
                rank: 0,
            };
            next += 1;
        }
        self.rank_loose()?;
        Ok(positions)
    }

    /// Entry points where the walk switches from objects to indexed edges.
    pub(crate) fn indexed_entries<'a>(
        &'a self,
        roots: &'a [u32],
    ) -> impl Iterator<Item = u32> + 'a {
        roots
            .iter()
            .chain(self.loose.iter().flat_map(|node| &node.parents))
            .copied()
            .filter(|&pos| pos < self.base)
    }

    /// Rank loose commits above every row and each one above its parents.
    fn rank_loose(&mut self) -> Result<(), Error> {
        let slot = |pos: u32, base: u32| pos.checked_sub(base).map(|slot| slot as usize);
        let mut children = vec![0u32; self.loose.len()];
        for parent in self.loose.iter().flat_map(|commit| &commit.parents) {
            if let Some(slot) = slot(*parent, self.base) {
                children[slot] += 1;
            }
        }
        let mut ready: Vec<_> = (0..self.loose.len())
            .filter(|&slot| children[slot] == 0)
            .collect();
        let mut ranked = 0;
        while let Some(next) = ready.pop() {
            self.loose[next].rank = u64::MAX - ranked;
            ranked += 1;
            for parent in &self.loose[next].parents {
                if let Some(slot) = slot(*parent, self.base) {
                    children[slot] -= 1;
                    if children[slot] == 0 {
                        ready.push(slot);
                    }
                }
            }
        }
        if ranked != self.loose.len() as u64 {
            return Err(Error::GraphCycle);
        }
        Ok(())
    }

    fn loose(&self, pos: u32) -> Option<&Loose> {
        self.loose.get(pos.checked_sub(self.base)? as usize)
    }

    pub(crate) fn len(&self) -> usize {
        self.base as usize + self.loose.len()
    }

    pub(crate) fn id(&self, pos: u32) -> ObjectId {
        self.loose(pos)
            .map_or_else(|| self.rows.id(pos).into(), |commit| commit.id)
    }

    pub(crate) fn time(&self, pos: u32) -> i64 {
        self.loose(pos)
            .map_or_else(|| self.rows.time(pos), |commit| commit.time)
    }

    pub(super) fn tree(&self, pos: u32) -> Result<ObjectId, Error> {
        match self.loose(pos) {
            Some(commit) => Ok(commit.tree),
            None => Ok(self.rows.tree(pos)?.into()),
        }
    }

    pub(crate) fn parents(&self, pos: u32) -> Parents<'_> {
        self.loose(pos).map_or_else(
            || self.rows.parents(pos),
            |commit| Parents::Many(&commit.parents),
        )
    }

    /// Strictly greater than the rank of every parent.
    pub(crate) fn rank(&self, pos: u32) -> Result<u64, Error> {
        match self.loose(pos) {
            Some(commit) => Ok(commit.rank),
            None => Ok(self.rows.rank(pos)?),
        }
    }

    /// Whether the changed-path filter rules out every requested path.
    pub(super) fn unchanged(&self, pos: u32) -> bool {
        pos < self.base && self.rows.unchanged(pos)
    }

    /// Saturated levels tie, so they cannot order a walk.
    pub(crate) fn saturated(&self, pos: u32) -> bool {
        pos < self.base && !self.rows.uses_v2() && self.rows.level(pos) == MAX_LEVEL
    }
}

enum Ready {
    /// The latest arrival first, which keeps a line of history together.
    Stack(Vec<u32>),
    /// The newest first, then in order of arrival.
    Newest(BinaryHeap<(i64, Reverse<usize>, u32)>),
}

pub(super) struct WalkOptions<'a> {
    pub(super) order: Order,
    pub(super) first_parent: bool,
    pub(super) since: Option<i64>,
    pub(super) use_bloom: bool,
    pub(super) max_count: Option<usize>,
    /// Paths that simplify the history. `--follow` has none.
    pub(super) specs: Option<&'a Pathspecs<'a>>,
    pub(super) hash: HashKind,
    pub(super) limits: GraphLimits,
}

/// Stack-inline parent list for commit-graph positions so 0/1/2-parent
/// commits avoid per-row heap allocations and duplicate CDAT reads.
pub(super) enum WalkParents {
    Zero,
    One(u32),
    Two([u32; 2]),
    Many(Vec<u32>),
}

impl WalkParents {
    #[inline]
    pub(super) fn from_parents(parents: Parents<'_>) -> Self {
        match parents.as_ref() {
            [] => Self::Zero,
            [a] => Self::One(*a),
            [a, b] => Self::Two([*a, *b]),
            many => Self::Many(many.to_vec()),
        }
    }

    #[inline]
    pub(super) fn as_slice(&self) -> &[u32] {
        match self {
            Self::Zero => &[],
            Self::One(a) => std::slice::from_ref(a),
            Self::Two(pair) => pair.as_slice(),
            Self::Many(many) => many.as_slice(),
        }
    }

    #[inline]
    pub(super) fn len(&self) -> usize {
        self.as_slice().len()
    }

    #[inline]
    pub(super) fn first(&self) -> Option<&u32> {
        self.as_slice().first()
    }

    #[inline]
    pub(super) fn to_vec(&self) -> Vec<u32> {
        self.as_slice().to_vec()
    }
}

pub(super) struct Walker<'a> {
    repo: &'a crate::Repository,
    pub(super) graph: LogGraph<'a>,
    pub(super) changes: TreeChanges,
    options: WalkOptions<'a>,
    damaged: &'a AtomicBool,
    visited: BitSet,
    rows: usize,
    edges: usize,
    /// Commits whose links are still unread, highest rank first.
    frontier: BinaryHeap<(u64, u32)>,
    queued: Option<BitSet>,
    excluded: BitSet,
    ranged: bool,
    /// Children not shown yet, for orders that wait for them.
    children: PosMap<u32>,
    // Stack candidates can overtake earlier releases of the same parent.
    // Count releases when pushed, then settle only the winning candidate.
    released: PosMap<u32>,
    ready: Ready,
    admitted: BitSet,
    serial: usize,
    /// Which tip first reached a commit, when there are several.
    sources: Option<PosMap<usize>>,
    decisions: PosMap<(bool, Vec<u32>)>,
    simplified: PosMap<Option<u32>>,
    tree_cache: PosMap<ObjectId>,
    prefetched: usize,
    remaining: Option<usize>,
}

impl<'a> Walker<'a> {
    /// `None` when stored generations cannot order this history.
    pub(super) fn new(
        repo: &'a crate::Repository,
        graph: LogGraph<'a>,
        changes: TreeChanges,
        damaged: &'a AtomicBool,
        options: WalkOptions<'a>,
        tips: &[u32],
        excludes: &[u32],
    ) -> Result<Option<Self>, Error> {
        let bits = graph.len();
        let waits = options.order != Order::Default;
        if (waits || !excludes.is_empty())
            && tips.iter().chain(excludes).any(|&pos| graph.saturated(pos))
        {
            return Ok(None);
        }
        let ranged = !excludes.is_empty();
        let mut walker = Self {
            repo,
            visited: BitSet::with_bits(bits),
            queued: (waits || ranged).then(|| BitSet::with_bits(bits)),
            excluded: if ranged {
                BitSet::with_bits(bits)
            } else {
                BitSet::default()
            },
            admitted: BitSet::with_bits(bits),
            ready: if options.order == Order::Topo {
                Ready::Stack(Vec::new())
            } else {
                Ready::Newest(BinaryHeap::new())
            },
            graph,
            changes,
            options,
            damaged,
            rows: 0,
            edges: 0,
            frontier: BinaryHeap::new(),
            ranged,
            children: PosMap::default(),
            released: PosMap::default(),
            serial: 0,
            sources: (tips.len() > 1)
                .then(|| tips.iter().enumerate().map(|(i, &pos)| (pos, i)).collect()),
            decisions: PosMap::default(),
            simplified: PosMap::default(),
            tree_cache: PosMap::default(),
            prefetched: 0,
            remaining: None,
        };
        walker.remaining = walker.options.max_count;
        for &pos in excludes {
            walker.exclude(pos)?;
        }
        let mut heads = Vec::with_capacity(tips.len());
        if waits {
            let mut oldest = u64::MAX;
            for &pos in tips {
                walker.enqueue(pos)?;
                oldest = oldest.min(walker.graph.rank(pos)?);
            }
            walker.settle(oldest)?;
        }
        if let [pos] = tips {
            if !walker.leaves_range(*pos)? && !walker.children.contains_key(pos) {
                heads.push(*pos);
            }
        } else {
            let mut seen_heads = BitSet::with_bits(bits);
            for &pos in tips {
                if seen_heads.insert(pos)
                    && !walker.leaves_range(pos)?
                    && !walker.children.contains_key(&pos)
                {
                    heads.push(pos);
                }
            }
        }
        if walker.options.order == Order::Topo {
            heads.reverse();
            heads.sort_by_key(|&pos| walker.graph.time(pos));
        }
        for pos in heads {
            walker.admit(pos)?;
        }
        Ok(Some(walker))
    }

    #[inline]
    pub(super) fn set_remaining(&mut self, remaining: Option<usize>) {
        self.remaining = remaining;
    }

    fn waits(&self) -> bool {
        self.options.order != Order::Default
    }

    fn too_old(&self, pos: u32) -> bool {
        let since = self.options.since;
        since.is_some_and(|since| self.graph.time(pos) < since)
    }

    fn visit_with_edge_count(&mut self, pos: u32, parent_count: usize) -> Result<(), Error> {
        if self.damaged.load(Ordering::Relaxed) {
            return Err(store_corrupt("damaged commit-graph"));
        }
        if self.visited.insert(pos) {
            crate::store::bump_graph_visited_nodes();
            self.rows += 1;
            self.edges = self.edges.saturating_add(parent_count);
            if self.rows > self.options.limits.max_commits {
                return Err(Error::GraphLimit {
                    resource: "commits",
                    limit: self.options.limits.max_commits,
                });
            }
            if self.edges > self.options.limits.max_parent_links {
                return Err(Error::GraphLimit {
                    resource: "parent links",
                    limit: self.options.limits.max_parent_links,
                });
            }
        }
        Ok(())
    }

    fn visit(&mut self, pos: u32) -> Result<(), Error> {
        if self.damaged.load(Ordering::Relaxed) {
            return Err(store_corrupt("damaged commit-graph"));
        }
        if !self.visited.contains(pos) {
            let count = self.graph.parents(pos).len();
            self.visit_with_edge_count(pos, count)?;
        }
        Ok(())
    }

    fn enqueue(&mut self, pos: u32) -> Result<(), Error> {
        let bits = self.graph.len();
        if self
            .queued
            .get_or_insert_with(|| BitSet::with_bits(bits))
            .insert(pos)
        {
            self.frontier.push((self.graph.rank(pos)?, pos));
        }
        Ok(())
    }

    fn exclude(&mut self, pos: u32) -> Result<(), Error> {
        if self.excluded.insert(pos) {
            self.enqueue(pos)?;
        }
        Ok(())
    }

    /// Read the links of every known commit ranked above `rank`. Afterwards
    /// a commit of that rank has all its children counted, and it is known
    /// whether the range excludes it.
    fn settle(&mut self, rank: u64) -> Result<(), Error> {
        let bits = self.graph.len();
        while let Some(&(top, pos)) = self.frontier.peek()
            && top > rank
        {
            self.frontier.pop();
            if self.excluded.contains(pos) {
                let parents = self.graph.parents(pos).to_vec();
                self.visit_with_edge_count(pos, parents.len())?;
                for parent in parents {
                    self.exclude(parent)?;
                }
            } else if self.waits() && !self.too_old(pos) && self.options.specs.is_none() {
                // A plain topo/date frontier counts every selected edge.
                // Read parents once and update disjoint queue fields without
                // allocating a parent vector for each row passed on the way.
                let limit = if self.options.first_parent {
                    1
                } else {
                    usize::MAX
                };
                let (parents_buf, parent_len, take_len) = {
                    let raw = self.graph.parents(pos);
                    if raw.len() <= 2 {
                        let mut pair = [0u32; 2];
                        pair[..raw.len()].copy_from_slice(&raw);
                        (
                            Parents::Pair(pair, raw.len()),
                            raw.len(),
                            raw.len().min(limit),
                        )
                    } else {
                        let owned = raw.to_vec();
                        let len = owned.len();
                        (Parents::Octopus(owned), len, len.min(limit))
                    }
                };
                self.visit_with_edge_count(pos, parent_len)?;
                let queued = self.queued.get_or_insert_with(|| BitSet::with_bits(bits));
                for &parent in &parents_buf[..take_len] {
                    *self.children.entry(parent).or_default() += 1;
                    if queued.insert(parent) {
                        self.frontier.push((self.graph.rank(parent)?, parent));
                    }
                }
            } else if self.waits() && !self.too_old(pos) {
                self.visit(pos)?;
                for parent in self.decide(pos)?.1 {
                    *self.children.entry(parent).or_default() += 1;
                    self.enqueue(parent)?;
                }
            } else {
                self.visit(pos)?;
            }
        }
        Ok(())
    }

    fn is_excluded(&mut self, pos: u32) -> Result<bool, Error> {
        if !self.ranged {
            return Ok(false);
        }
        if !self.excluded.contains(pos) {
            self.settle(self.graph.rank(pos)?)?;
        }
        Ok(self.excluded.contains(pos))
    }

    /// Whether the walk ends before `pos`.
    pub(super) fn leaves_range(&mut self, pos: u32) -> Result<bool, Error> {
        Ok(self.too_old(pos) || self.is_excluded(pos)?)
    }

    fn admit(&mut self, pos: u32) -> Result<(), Error> {
        if !self.admitted.insert(pos) {
            return Ok(());
        }
        let time = if self.options.order == Order::AuthorDate {
            let (_, data) = self.changes.objects.read(self.graph.id(pos))?;
            Commit::parse(&data, self.options.hash)?.author.seconds
        } else {
            self.graph.time(pos)
        };
        self.push(pos, time);
        Ok(())
    }

    fn push(&mut self, pos: u32, time: i64) {
        match &mut self.ready {
            Ready::Stack(stack) => stack.push(pos),
            Ready::Newest(heap) => {
                self.serial += 1;
                heap.push((time, Reverse(self.serial), pos));
            }
        }
    }

    /// For a bounded date page, queue one potential release per child.
    /// An old merge parent need never win the heap, so it need not pull
    /// its entire generation interval into the child-count frontier.
    pub(super) fn queue_dates(&mut self, parents: &[u32]) {
        for &parent in parents {
            if !self.admitted.contains(parent) && !self.too_old(parent) {
                self.push(parent, self.graph.time(parent));
            }
        }
    }

    fn last_child(&mut self, parent: u32) -> Result<bool, Error> {
        let waiting = self
            .children
            .get_mut(&parent)
            .ok_or_else(|| store_corrupt("Missing commit parent edge"))?;
        *waiting -= 1;
        if *waiting != 0 {
            return Ok(false);
        }
        self.children.remove(&parent);
        Ok(true)
    }

    pub(super) fn tree_cached(&mut self, pos: u32) -> Result<ObjectId, Error> {
        if let Some(&tree) = self.tree_cache.get(&pos) {
            return Ok(tree);
        }
        let tree = self.graph.tree(pos)?;
        if self.tree_cache.len() >= 16_384 {
            self.tree_cache.clear();
        }
        self.tree_cache.insert(pos, tree);
        Ok(tree)
    }

    pub(super) fn next(&mut self) -> Result<Option<u32>, Error> {
        Ok(self.next_with_parents()?.map(|(pos, _)| pos))
    }

    /// Pop the next ready commit along with its parents read once from the
    /// commit-graph, avoiding a redundant CDAT read on every visited commit.
    pub(super) fn next_with_parents(&mut self) -> Result<Option<(u32, WalkParents)>, Error> {
        loop {
            let next = match &mut self.ready {
                Ready::Stack(stack) => stack.pop(),
                Ready::Newest(heap) => heap.pop().map(|(_, _, pos)| pos),
            };
            let Some(pos) = next else { return Ok(None) };
            if self.options.order == Order::Topo && !self.ranged && self.sources.is_none() {
                if let Some(&released) = self.released.get(&pos) {
                    self.settle(self.graph.rank(pos)?)?;
                    if self.children.get(&pos) != Some(&released) {
                        continue;
                    }
                    self.released.remove(&pos);
                    self.children.remove(&pos);
                    self.admitted.insert(pos);
                } else if self.visited.contains(pos) && self.admitted.contains(pos) {
                    // An older stack entry for an already emitted parent.
                    continue;
                }
            } else if !self.admitted.contains(pos) {
                // Deferred releases have identical times for the same
                // parent. Only the last one admits it, with exactly the
                // serial it would have received in eager child order.
                self.settle(self.graph.rank(pos)?)?;
                if !self.last_child(pos)? {
                    continue;
                }
                self.admitted.insert(pos);
            }
            let parents = WalkParents::from_parents(self.graph.parents(pos));
            self.visit_with_edge_count(pos, parents.len())?;
            return Ok(Some((pos, parents)));
        }
    }

    /// Which tip led to `pos`.
    pub(super) fn source(&self, pos: u32) -> usize {
        self.sources
            .as_ref()
            .and_then(|sources| sources.get(&pos).copied())
            .unwrap_or_default()
    }

    /// Continue from `pos`, which was just taken, to the parents it follows.
    pub(super) fn advance(&mut self, pos: u32, follow: &[u32]) -> Result<(), Error> {
        if self.options.order == Order::Topo && !self.ranged && self.sources.is_none() {
            for &parent in follow {
                if !self.too_old(parent) && !self.admitted.contains(parent) {
                    *self.released.entry(parent).or_default() += 1;
                    self.push(parent, 0);
                }
            }
            return Ok(());
        }
        let source = self.source(pos);
        for &parent in follow {
            if self.waits() {
                self.settle(self.graph.rank(parent)?)?;
            }
            if self.leaves_range(parent)? {
                continue;
            }
            if let Some(sources) = &mut self.sources {
                sources.entry(parent).or_insert(source);
            }
            if self.waits() && !self.last_child(parent)? {
                continue;
            }
            self.admit(parent)?;
        }
        Ok(())
    }

    /// Whether to show `pos`, and which parents the walk follows from it.
    pub(super) fn decide(&mut self, pos: u32) -> Result<(bool, Vec<u32>), Error> {
        self.decide_with_bloom(pos, false)
    }

    pub(super) fn decide_with_bloom(
        &mut self,
        pos: u32,
        bloom_already_hit: bool,
    ) -> Result<(bool, Vec<u32>), Error> {
        let parents = WalkParents::from_parents(self.graph.parents(pos));
        self.decide_with_bloom_and_parents(pos, parents.as_slice(), bloom_already_hit)
    }

    pub(super) fn decide_with_bloom_and_parents(
        &mut self,
        pos: u32,
        raw_parents: &[u32],
        bloom_already_hit: bool,
    ) -> Result<(bool, Vec<u32>), Error> {
        let Some(specs) = self.options.specs else {
            let take = if self.options.first_parent {
                raw_parents.len().min(1)
            } else {
                raw_parents.len()
            };
            return Ok((true, raw_parents[..take].to_vec()));
        };
        if let Some(cached) = self.decisions.get(&pos) {
            return Ok(cached.clone());
        }
        // The changed-path filter describes the first-parent comparison
        // even for merges. A miss proves TREESAME to that parent, which
        // is exactly the lane ordinary path simplification would follow.
        let first_if_unchanged = if !bloom_already_hit && self.options.use_bloom {
            if !raw_parents.is_empty() && self.graph.unchanged(pos) {
                Some(raw_parents[0])
            } else {
                None
            }
        } else {
            None
        };
        let result = if let Some(first) = first_if_unchanged {
            (false, vec![first])
        } else {
            let take = if self.options.first_parent {
                raw_parents.len().min(1)
            } else {
                raw_parents.len()
            };
            let parents = &raw_parents[..take];
            let tree = self.tree_cached(pos)?;
            if parents.is_empty() {
                let show = !self.changes.treesame_opt(None, tree, specs)?;
                (show, Vec::new())
            } else {
                // On a memo miss for a single plain literal pathspec, look
                // ahead along the first-parent chain and batch-resolve path
                // slots in sorted `.idx` order (only spawning workers for large
                // unbounded walks so bounded `-n 50` never promotes a full
                // pack `.idx` into RAM).
                let max_prefetches = if self.options.max_count.is_some_and(|n| n <= 256) {
                    1
                } else {
                    8
                };
                if self.prefetched < max_prefetches
                    && self.remaining.is_none_or(|r| r >= 4)
                    && !self.waits()
                    && !self.ranged
                    && self.options.use_bloom
                    && let [item] = specs.items()
                    && item.is_plain()
                    && !item.has_wildcards()
                    && !item.pattern.is_empty()
                    && !item.pattern.contains(&b'\\')
                {
                    let trimmed = item.pattern.strip_suffix(b"/").unwrap_or(&item.pattern);
                    if !trimmed.is_empty()
                        && !trimmed.starts_with(b"/")
                        && !trimmed.ends_with(b"/")
                        && !trimmed.windows(2).any(|w| w == b"//")
                        && !self.changes.has_cached_literal(tree, trimmed)
                    {
                        self.prefetched += 1;
                        self.prefetch_literal_trees(pos, tree, parents, trimmed);
                    }
                }
                let mut same = None;
                for &parent in parents {
                    let old = self.tree_cached(parent)?;
                    if self.changes.treesame(old, tree, specs)? {
                        same = Some(parent);
                        break;
                    }
                }
                match same {
                    Some(parent) => (false, vec![parent]),
                    None => (true, parents.to_vec()),
                }
            }
        };
        if self.waits() || self.ranged {
            self.decisions.insert(pos, result.clone());
        }
        Ok(result)
    }

    /// The nearest shown commit behind each followed parent. One outside
    /// the range ends the search and is kept.
    pub(super) fn rewritten_parents(&mut self, follow: &[u32]) -> Result<Vec<u32>, Error> {
        let mut result = Vec::new();
        let mut seen = HashSet::new();
        for &parent in follow {
            let mut current = parent;
            let mut chain = Vec::new();
            let destination = loop {
                if self.is_excluded(current)? {
                    break Some(current);
                }
                if self.too_old(current) {
                    break None;
                }
                if let Some(&destination) = self.simplified.get(&current) {
                    break destination;
                }
                self.visit(current)?;
                match self.decide(current)? {
                    (true, _) => break Some(current),
                    (false, next) => {
                        let [next] = next[..] else { break None };
                        if chain.len() >= self.graph.len() {
                            return Err(store_corrupt("Cyclic simplified commit history"));
                        }
                        chain.push(current);
                        current = next;
                    }
                }
            };
            self.simplified
                .extend(chain.into_iter().map(|pos| (pos, destination)));
            if let Some(pos) = destination
                && seen.insert(pos)
            {
                result.push(pos);
            }
        }
        Ok(result)
    }

    /// Read a commit. `None` when it disagrees with its commit-graph row.
    pub(super) fn commit(&mut self, pos: u32) -> Result<Option<Vec<u8>>, Error> {
        let (kind, data) = self.changes.objects.read(self.graph.id(pos))?;
        if kind != ObjectKind::Commit {
            return Err(Error::UnexpectedKind {
                expected: ObjectKind::Commit,
                actual: kind,
            });
        }
        let tree = self.tree_cached(pos)?;
        let commit = Commit::parse(&data, self.options.hash)?;
        let parents = self.graph.parents(pos);
        let agrees = commit.committer.seconds == self.graph.time(pos)
            && commit.tree == tree
            && commit
                .parents
                .iter()
                .copied()
                .eq(parents.iter().map(|&parent| self.graph.id(parent)));
        Ok(agrees.then_some(data))
    }

    /// Read a batch of selected commits in sorted `.idx` order and verify each
    /// commit against its commit-graph row. Returns `(id, parents, tree, data)`
    /// for each commit so callers never re-read OIDL or CDAT. Enforces
    /// `max_bytes` during collection so unbounded logs cannot exhaust memory.
    /// Returns `Ok(None)` if any commit disagrees with its indexed row.
    #[allow(clippy::type_complexity)]
    pub(super) fn batch_commits(
        &mut self,
        positions: &[(u32, WalkParents)],
        commit_bytes: &mut usize,
        max_bytes: usize,
    ) -> Result<Option<Vec<(ObjectId, Vec<ObjectId>, ObjectId, Vec<u8>)>>, Error> {
        if positions.is_empty() {
            return Ok(Some(Vec::new()));
        }
        let hash = self.options.hash;
        let mut out = Vec::with_capacity(positions.len().min(4096));
        let mut mismatch = false;
        const CHUNK: usize = 2048;
        for chunk in positions.chunks(CHUNK) {
            let ids: Vec<ObjectId> = chunk.iter().map(|(pos, _)| self.graph.id(*pos)).collect();
            let expected_trees: Vec<ObjectId> = chunk
                .iter()
                .map(|(pos, _)| self.tree_cached(*pos))
                .collect::<Result<Vec<_>, _>>()?;
            let graph = &self.graph;
            self.changes
                .objects
                .batch_read_exact::<Error>(&ids, |idx, id, obj| {
                    if mismatch {
                        return Ok(());
                    }
                    let Some((kind, data)) = obj else {
                        return Err(Error::MissingObject(id));
                    };
                    if kind != ObjectKind::Commit {
                        return Err(Error::UnexpectedKind {
                            expected: ObjectKind::Commit,
                            actual: kind,
                        });
                    }
                    *commit_bytes = commit_bytes.saturating_add(data.len());
                    if *commit_bytes > max_bytes {
                        return Err(store_corrupt("History query limit exceeded"));
                    }
                    let (pos, parents) = &chunk[idx];
                    let commit = Commit::parse(&data, hash)?;
                    let agrees = commit.committer.seconds == graph.time(*pos)
                        && commit.tree == expected_trees[idx]
                        && commit
                            .parents
                            .iter()
                            .copied()
                            .eq(parents.as_slice().iter().map(|&p| graph.id(p)));
                    if !agrees {
                        mismatch = true;
                        return Ok(());
                    }
                    out.push((id, commit.parents, commit.tree, data));
                    Ok(())
                })?;
            if mismatch {
                return Ok(None);
            }
        }
        Ok(Some(out))
    }

    /// Look ahead along the linear first-parent chain for Bloom-positive
    /// commits and resolve the single literal path's tree slots in parallel
    /// across cloned readers that share promoted pack indexes.
    fn prefetch_literal_trees(
        &mut self,
        start_pos: u32,
        start_tree: ObjectId,
        start_parents: &[u32],
        path: &[u8],
    ) {
        const MAX_SCAN_STEPS: usize = 4096;
        const MAX_TREES: usize = 128;
        const MIN_TREES: usize = 8;
        #[cfg(unix)]
        const WORKERS: usize = 8;

        let target_commits = self.remaining.or(self.options.max_count);
        let bounded = self.options.max_count.is_some_and(|n| n <= 256);
        let max_steps = target_commits.map_or(MAX_SCAN_STEPS, |n| {
            n.saturating_mul(24).clamp(128, MAX_SCAN_STEPS)
        });
        let max_trees =
            target_commits.map_or(MAX_TREES, |n| n.saturating_mul(2).clamp(16, MAX_TREES));
        #[cfg(unix)]
        let path_idx = if let Some(&idx) = self.changes.memo.paths.get(path) {
            idx
        } else {
            let idx = self.changes.memo.paths.len();
            self.changes.memo.paths.insert(path.to_vec(), idx);
            idx
        };
        let mut seen_trees = super::IdSet::default();
        let mut trees = Vec::with_capacity(max_trees);
        if seen_trees.insert(start_tree) && !self.changes.has_cached_literal(start_tree, path) {
            trees.push(start_tree);
        }
        for &p in start_parents {
            if trees.len() >= max_trees {
                break;
            }
            if let Ok(t) = self.tree_cached(p)
                && seen_trees.insert(t)
                && !self.changes.has_cached_literal(t, path)
            {
                trees.push(t);
            }
        }
        let mut cur = match start_parents.first() {
            Some(&first) => first,
            None => return,
        };
        let _ = start_pos;
        let mut merges_seen = 0usize;
        for _ in 0..max_steps {
            if trees.len() >= max_trees {
                break;
            }
            let ps = WalkParents::from_parents(self.graph.parents(cur));
            let slice = ps.as_slice();
            let Some(&first) = slice.first() else {
                break;
            };
            if self.graph.unchanged(cur) {
                cur = first;
                continue;
            }
            // For a Bloom-positive merge, always prefetch `cur` and its first
            // parent (which `decide` always compares first), without
            // speculating down side-branch parents (`slice[1..]`).
            if slice.len() > 1 && !self.options.first_parent {
                merges_seen += 1;
                if merges_seen > 24 && bounded {
                    break;
                }
            }
            if let Ok(t) = self.tree_cached(cur)
                && seen_trees.insert(t)
                && !self.changes.has_cached_literal(t, path)
            {
                trees.push(t);
            }
            if trees.len() < max_trees
                && let Ok(t) = self.tree_cached(first)
                && seen_trees.insert(t)
                && !self.changes.has_cached_literal(t, path)
            {
                trees.push(t);
            }
            cur = first;
        }
        if trees.len() < MIN_TREES {
            return;
        }
        #[cfg(not(unix))]
        {
            self.changes.prefetch_literal_trees_batch(&trees, path);
        }
        #[cfg(unix)]
        {
            // Partition in history order (preserving pack delta-chain locality
            // per worker!) while each worker runs `batch_read_exact` (sorted
            // `.idx` order within its chunk). For bounded pages (`-n 50`), keep
            // 16 KiB scattered pack windows and zero `.idx` promotion by opening
            // lightweight per-worker `InspectionObjects::new` readers when
            // `history_reader()` is unavailable.
            let max_workers = if bounded { 4 } else { WORKERS };
            let min_per_worker = if bounded { 8 } else { 16 };
            let workers = if trees.len() < 16 {
                1
            } else {
                std::thread::available_parallelism().map_or(1, |n| {
                    n.get().min(max_workers).min(trees.len() / min_per_worker)
                })
            };
            if workers < 2 {
                self.changes.prefetch_literal_trees_batch(&trees, path);
                return;
            }
            if !bounded && trees.len() >= 128 {
                self.changes
                    .objects
                    .prepare_parallel_reads(trees.len().saturating_mul(4));
            }
            let common = self.repo.common_anchor().ok();
            let repo = self.repo;
            let hash = self.options.hash;
            let io = crate::fsx::current_io_scope();
            let results: Vec<Vec<(ObjectId, usize, TreeSlot)>> = std::thread::scope(|scope| {
                let mut jobs = Vec::new();
                let chunk_len = trees.len().div_ceil(workers);
                let mut chunks = trees.chunks(chunk_len);
                let first_chunk = chunks.next().unwrap_or_default();
                for chunk in chunks {
                    let reader = self.changes.objects.history_reader().or_else(|| {
                        common
                            .as_ref()
                            .and_then(|c| InspectionObjects::new(repo, c).ok())
                    });
                    let Some(mut reader) = reader else {
                        break;
                    };
                    reader.set_delta_cache_limit(16 * 1024 * 1024);
                    let io = io.clone();
                    if let Ok(job) = std::thread::Builder::new().spawn_scoped(scope, move || {
                        let _guard = crate::fsx::enter_io_scope(io);
                        let out = scan_literal_trees_batch(&mut reader, chunk, path, hash);
                        (out, crate::store::hotpath_counters())
                    }) {
                        jobs.push(job);
                    }
                }
                let mut all = Vec::with_capacity(jobs.len() + 1);
                if !jobs.is_empty() {
                    all.push(scan_literal_trees_batch(
                        &mut self.changes.objects,
                        first_chunk,
                        path,
                        hash,
                    ));
                } else {
                    all.push(scan_literal_trees_batch(
                        &mut self.changes.objects,
                        &trees,
                        path,
                        hash,
                    ));
                }
                for job in jobs {
                    if let Ok((out, counters)) = job.join() {
                        crate::store::add_scan_work(&counters);
                        all.push(out);
                    }
                }
                all
            });
            const GENERATION: usize = 1 << 14;
            for batch in results {
                for (tree, start, slot) in batch {
                    if self.changes.memo.recent.len() >= GENERATION {
                        self.changes.memo.older = std::mem::take(&mut self.changes.memo.recent);
                    }
                    self.changes
                        .memo
                        .recent
                        .insert((tree, path_idx, start), slot);
                }
            }
        }
    }

    /// The commit-graph rows whose content this walk relied on.
    pub(super) fn visited_rows(&self) -> Vec<u32> {
        let mut rows = self.visited.set_positions();
        rows.truncate(rows.partition_point(|&pos| pos < self.graph.base));
        rows
    }
}

impl crate::Repository {
    /// Share log's child-count frontier with the bounded revision listing.
    /// The caller already checked the tips against the commit objects.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn ordered_prefix(
        &self,
        rows: &WalkGraph,
        starts: &[u32],
        side: Side,
        excludes: &[ObjectId],
        options: &RevListOptions,
        limits: GraphLimits,
        objects: InspectionObjects,
        db: &crate::store::odb::ObjectDatabase,
    ) -> Result<(Option<Vec<ListedCommit>>, InspectionObjects), Error> {
        let Some(excludes) = excludes
            .iter()
            .map(|id| rows.position(id.oid()))
            .collect::<Option<Vec<_>>>()
        else {
            return Ok((None, objects));
        };
        // A path-limited prefix arrives only for a single covered tip and
        // literal keys. Use the same simplified edges for counting children
        // and releasing parents, including merges that match a later parent.
        let specs = (!options.paths.is_empty())
            .then(|| Pathspecs::with_attributes(&self.inner, &options.paths))
            .transpose()?;
        let damaged = AtomicBool::new(false);
        let Some(mut walker) = Walker::new(
            self,
            LogGraph::new(rows),
            TreeChanges::with_reader(objects),
            &damaged,
            WalkOptions {
                order: options.order,
                first_parent: options.first_parent,
                since: None,
                use_bloom: specs.is_some(),
                max_count: options.max_count,
                specs: specs.as_ref(),
                hash: self.object_hash(),
                limits,
            },
            starts,
            &excludes,
        )?
        else {
            return Ok((None, InspectionObjects::new(self, &self.common_anchor()?)?));
        };
        let mut skip = options.skip;
        let mut result = Vec::new();
        // Rows this listing names. The frontier settles many more than it
        // lists, and the object store is asked only about the named ones.
        let mut named = starts.to_vec();
        let limit = options.max_count.unwrap_or(usize::MAX);
        while result.len() < limit
            && let Some(pos) = walker.next()?
        {
            // A negative probe never needs a cached decision in date
            // traversal. The frontier for topo orders will call decide too.
            let bloom_checked = specs.is_some() && options.order == Order::Default;
            if bloom_checked
                && let Some(&parent) = walker.graph.parents(pos).first()
                && walker.graph.unchanged(pos)
            {
                walker.advance(pos, &[parent])?;
                continue;
            }
            let (show, parents) = walker.decide_with_bloom(pos, bloom_checked)?;
            if show
                && options.selects_parent_count(walker.graph.parents(pos).len())
                && super::past_skip(&mut skip)
            {
                named.push(pos);
                result.push(ListedCommit {
                    id: walker.graph.id(pos),
                    time: walker.graph.time(pos),
                    side,
                    equivalent: false,
                });
            }
            if result.len() < limit {
                if options.order == Order::Date
                    && options.max_count.is_some()
                    && starts.len() == 1
                    && excludes.is_empty()
                {
                    walker.queue_dates(&parents);
                } else {
                    walker.advance(pos, &parents)?;
                }
            }
        }
        let objects = walker.changes.objects;
        if !rows.covered(db, &named)? {
            return Ok((None, objects));
        }
        if options.reverse {
            result.reverse();
        }
        Ok((Some(result), objects))
    }
}

/// Where a path came from: its rename or copy source, that source's entry,
/// and whether the source was copied.
pub(super) type Origin = (Rename, IndexEntry, bool);

/// A merge is never printed by ordinary follow. It can only change the
/// tracked name on a lane if the child has the file and that parent does
/// not. Resolve presence through negative first-parent probes, remembering
/// each answer and whether its Bloom probe missed. The cache is for the original key only.
#[derive(Default)]
pub(super) struct Presence {
    known: BitSet,
    unchanged: BitSet,
    present: BitSet,
    pending: Vec<u32>,
}

impl Presence {
    pub(super) fn unchanged(&self, pos: u32) -> bool {
        self.unchanged.contains(pos)
    }

    fn has_file(
        &mut self,
        walker: &mut Walker<'_>,
        mut pos: u32,
        path: &[u8],
        max_steps: usize,
    ) -> Result<bool, Error> {
        self.pending.clear();
        self.unchanged.resize_bits(walker.graph.len());
        let present = loop {
            if self.known.contains(pos) {
                break self.present.contains(pos);
            }
            walker.visit(pos)?;
            self.pending.push(pos);
            if self.pending.len() > walker.graph.len() {
                return Err(Error::GraphCycle);
            }
            if self.pending.len() <= max_steps
                && walker.graph.unchanged(pos)
                && let Some(&parent) = walker.graph.parents(pos).first()
            {
                self.unchanged.insert(pos);
                pos = parent;
                continue;
            }
            let tree = walker.graph.tree(pos)?;
            break walker.changes.has_file(tree, path)?;
        };
        self.known.resize_bits(walker.graph.len());
        self.present.resize_bits(walker.graph.len());
        for &row in &self.pending {
            self.known.insert(row);
            if present {
                self.present.insert(row);
            }
        }
        Ok(present)
    }

    pub(super) fn may_rename(
        &mut self,
        walker: &mut Walker<'_>,
        pos: u32,
        parents: &[u32],
        path: &[u8],
        max_steps: usize,
    ) -> Result<bool, Error> {
        if self.has_file(walker, pos, path, max_steps)? {
            for &parent in parents {
                if !self.has_file(walker, parent, path, max_steps)? {
                    return Ok(true);
                }
            }
        }
        Ok(false)
    }
}

/// The path that `--follow` shows at each commit still to come. A rename
/// changes it for one parent only, and it never prunes the walk. A commit
/// whose children were all filtered out takes `current`, the path that the
/// last commit left behind.
pub(super) struct Follow<K> {
    current: Rc<[u8]>,
    /// Without commit filters, every visited parent gets a path. Keep
    /// the original as the default and store only renamed exceptions.
    sparse: bool,
    pending: HashMap<K, Rc<[u8]>>,
}

pub(super) struct FollowStep {
    pub(super) path: Rc<[u8]>,
    /// Set when the first parent holds the path under another name.
    pub(super) origin: Option<Origin>,
    /// Whether the path is the same in the first parent.
    pub(super) unchanged: bool,
}

impl FollowStep {
    /// Show the path as renamed or copied from its origin.
    pub(super) fn apply(self, pair: &mut Changes, detected: &mut BTreeMap<Vec<u8>, Rename>) {
        if let Some((rename, source, copied)) = self.origin
            && let Some(row) = pair.get_mut(&*self.path)
        {
            row.before = Some(source);
            row.copied = copied;
            detected.insert(self.path.to_vec(), rename);
        }
    }
}

impl<K: Copy + Eq + Hash> Follow<K> {
    pub(super) fn new(path: &[u8], sparse: bool) -> Self {
        let first: Rc<[u8]> = path.into();
        Self {
            current: first,
            sparse,
            pending: HashMap::new(),
        }
    }

    pub(super) fn path(&self, id: K) -> &Rc<[u8]> {
        self.pending.get(&id).unwrap_or(&self.current)
    }

    fn remember(&mut self, parent: K, path: Rc<[u8]>) {
        if self.sparse && self.current == path {
            self.pending.remove(&parent);
        } else {
            self.pending.insert(parent, path);
        }
    }

    /// Carry a proven unchanged name across a single edge without opening
    /// either tree. Other lanes can still have pending names of their own.
    pub(super) fn carry(&mut self, id: K, parents: &[K]) {
        if self.pending.is_empty() && self.sparse {
            return;
        }
        let path = self
            .pending
            .remove(&id)
            .unwrap_or_else(|| self.current.clone());
        if !self.sparse {
            self.current = path.clone();
        }
        for &parent in parents {
            self.remember(parent, path.clone());
        }
    }

    /// A negative probe covers only the first parent. Other parents can
    /// still contribute different rename sources to their own lanes.
    pub(super) fn step(
        &mut self,
        changes: &mut TreeChanges,
        (id, tree): (K, ObjectId),
        parents: &[(K, ObjectId)],
        untouched: bool,
        options: &HistoryOptions<'_>,
    ) -> Result<FollowStep, Error> {
        let track = self
            .pending
            .remove(&id)
            .unwrap_or_else(|| self.current.clone());
        if !self.sparse {
            self.current = track.clone();
        }
        let mut step = FollowStep {
            path: track.clone(),
            origin: None,
            unchanged: false,
        };
        for (index, &(parent, old)) in parents.iter().enumerate() {
            let mut path = track.clone();
            if index == 0 && untouched || changes.same_entry(old, tree, &track)? {
                step.unchanged |= index == 0;
            } else if let Some(Change {
                before: None,
                after: Some(added),
                ..
            }) = changes
                .between(Some(old), tree, &[track.to_vec()])?
                .get(&*track)
                && let Some(origin) = changes.follow_origin(
                    old,
                    tree,
                    added,
                    options.similarity.copies.unwrap_or(50),
                )?
            {
                path = origin.0.from.as_slice().into();
                if index == 0 {
                    step.origin = Some(origin);
                }
            }
            if !self.sparse && parents.len() == 1 {
                self.current = path.clone();
            }
            self.remember(parent, path);
        }
        Ok(step)
    }
}

/// Entries that lead to the followed paths in recently read trees.
/// Neighboring commits share most of their trees.
#[derive(Default)]
pub(super) struct PathMemo {
    paths: HashMap<Vec<u8>, usize>,
    recent: EntryMemo,
    older: EntryMemo,
    layouts: HashMap<(usize, usize), TreeLayout>,
}

type TreeSlot = Option<(rgit_kernel::tree::TreeMode, ObjectId)>;
type EntryMemo = HashMap<(ObjectId, usize, usize), TreeSlot>;

/// Consecutive versions of a directory often differ only in their object
/// names. Compare every mode, separator and filename against a previously
/// validated tree. Only the fixed-width OID fields can then vary freely.
struct TreeLayout {
    data: Rc<Vec<u8>>,
    offsets: Vec<usize>,
    selected: Option<(rgit_kernel::tree::TreeMode, usize)>,
}

impl TreeLayout {
    fn lookup(&self, data: &[u8], hash: HashKind) -> Option<TreeSlot> {
        if self.data.len() != data.len() {
            return None;
        }
        let mut start = 0;
        for &offset in &self.offsets {
            if self.data[start..offset] != data[start..offset] {
                return None;
            }
            start = offset + hash.byte_len();
        }
        Some(match self.selected {
            Some((mode, offset)) => {
                let id = rgit_kernel::oid::Oid::from_bytes(
                    hash,
                    &data[offset..offset + hash.byte_len()],
                )
                .ok()?;
                Some((mode, id.into()))
            }
            None => None,
        })
    }
}

impl PathMemo {
    fn lookup(
        &mut self,
        key: (usize, usize),
        data: Rc<Vec<u8>>,
        hash: HashKind,
        name: &[u8],
    ) -> Result<TreeSlot, Error> {
        if let Some(layout) = self.layouts.get(&key)
            && let Some(slot) = layout.lookup(&data, hash)
        {
            return Ok(slot);
        }
        let entries = decode_tree(&data, hash)?;
        let hit = entries.iter().position(|entry| entry.name == name);
        let slot = hit.map(|i| (entries[i].mode, entries[i].oid.into()));
        // Retain at most 1 MiB of tree bytes, even across many renames.
        if data.len() <= 128 * 1024 {
            if self.layouts.len() == 8 && !self.layouts.contains_key(&key) {
                self.layouts.clear();
            }
            let offsets: Vec<_> = entries
                .iter()
                .map(|entry| {
                    entry.name.as_ptr().addr() - data.as_ptr().addr() + entry.name.len() + 1
                })
                .collect();
            let selected = hit.map(|i| (entries[i].mode, offsets[i]));
            self.layouts.insert(
                key,
                TreeLayout {
                    data,
                    offsets,
                    selected,
                },
            );
        }
        Ok(slot)
    }
}

impl TreeChanges {
    /// Simplification only needs equality. A directory ID captures the
    /// whole subtree, so even a positive probe does not need a recursive
    /// listing. Check every literal before declaring the pair unchanged.
    pub(crate) fn treesame(
        &mut self,
        old: ObjectId,
        new: ObjectId,
        specs: &Pathspecs<'_>,
    ) -> Result<bool, Error> {
        self.treesame_opt(Some(old), new, specs)
    }

    /// Simplification equality against an optional parent tree (`None` for a
    /// root commit). Plain literal pathspecs compare shallow directory-entry
    /// OIDs without descending into a terminal directory's subtree.
    pub(crate) fn treesame_opt(
        &mut self,
        old: Option<ObjectId>,
        new: ObjectId,
        specs: &Pathspecs<'_>,
    ) -> Result<bool, Error> {
        if old == Some(new) {
            return Ok(true);
        }
        if old.is_none() && new.is_empty_tree() {
            return Ok(true);
        }
        if specs.items().is_empty() {
            return Ok(false);
        }
        if specs.items().iter().all(|s| {
            s.is_plain()
                && !s.has_wildcards()
                && !s.pattern.is_empty()
                && !s.pattern.contains(&b'\\')
        }) {
            for item in specs.items() {
                let must_be_dir = item.pattern.ends_with(b"/");
                let trimmed = item.pattern.strip_suffix(b"/").unwrap_or(&item.pattern);
                if trimmed.is_empty()
                    || trimmed.starts_with(b"/")
                    || trimmed.ends_with(b"/")
                    || trimmed.windows(2).any(|w| w == b"//")
                {
                    return Ok(self.between_with(old, new, specs)?.is_empty());
                }
                if !self.literal_treesame_opt(old, new, trimmed, must_be_dir)? {
                    return Ok(false);
                }
            }
            return Ok(true);
        }
        Ok(self.between_with(old, new, specs)?.is_empty())
    }

    /// Whether the root-level slot for `(tree, path)` is already memoized.
    pub(crate) fn has_cached_literal(&self, tree: ObjectId, path: &[u8]) -> bool {
        let Some(&index) = self.memo.paths.get(path) else {
            return false;
        };
        let key = (tree, index, 0);
        self.memo.recent.contains_key(&key) || self.memo.older.contains_key(&key)
    }

    /// Resolve a batch of tree slots along every component of a single literal
    /// path using sorted `.idx` batch lookup (`batch_read_exact`) on the warm
    /// single-thread reader — zero worker thread spawns and zero duplicated
    /// pack/delta buffers.
    pub(crate) fn prefetch_literal_trees_batch(&mut self, trees: &[ObjectId], path: &[u8]) {
        const MIN_TREES: usize = 8;
        const GENERATION: usize = 1 << 14;
        if trees.len() < MIN_TREES || path.is_empty() {
            return;
        }
        let path_idx = if let Some(&idx) = self.memo.paths.get(path) {
            idx
        } else {
            let idx = self.memo.paths.len();
            self.memo.paths.insert(path.to_vec(), idx);
            idx
        };
        let hash = trees[0].kind();
        let width = hash.byte_len();
        let mut current: Vec<ObjectId> = trees.to_vec();
        let mut start = 0usize;
        while start < path.len() && !current.is_empty() {
            let end = path[start..]
                .iter()
                .position(|&b| b == b'/')
                .map_or(path.len(), |n| start + n);
            let target = &path[start..end];
            let mut results: Vec<(ObjectId, TreeSlot)> = Vec::with_capacity(current.len());
            let _ = self
                .objects
                .batch_read_exact::<Error>(&current, |_, tree, obj| {
                    let Some((ObjectKind::Tree, data)) = obj else {
                        return Ok(());
                    };
                    let mut rest = data.as_slice();
                    let mut found = None;
                    let mut malformed = false;
                    while !rest.is_empty() {
                        let (mode, after_space) = if rest.len() > 5 && rest[5] == b' ' {
                            let mode = if &rest[..5] == b"40000" {
                                Ok(rgit_kernel::tree::TreeMode::Tree)
                            } else {
                                crate::inspection::read_tree_mode(&rest[..5])
                            };
                            match mode {
                                Ok(m) => (m, &rest[6..]),
                                Err(_) => {
                                    malformed = true;
                                    break;
                                }
                            }
                        } else if rest.len() > 6 && rest[6] == b' ' {
                            let mode = match &rest[..6] {
                                b"100644" => Ok(rgit_kernel::tree::TreeMode::File),
                                b"100755" => Ok(rgit_kernel::tree::TreeMode::Executable),
                                b"120000" => Ok(rgit_kernel::tree::TreeMode::Symlink),
                                b"160000" => Ok(rgit_kernel::tree::TreeMode::Gitlink),
                                other => crate::inspection::read_tree_mode(other),
                            };
                            match mode {
                                Ok(m) => (m, &rest[7..]),
                                Err(_) => {
                                    malformed = true;
                                    break;
                                }
                            }
                        } else {
                            let Some(space) = rest.iter().position(|&b| b == b' ') else {
                                malformed = true;
                                break;
                            };
                            let Ok(mode) = crate::inspection::read_tree_mode(&rest[..space]) else {
                                malformed = true;
                                break;
                            };
                            (mode, &rest[space + 1..])
                        };
                        let Some(nul) = bstr::ByteSlice::find_byte(after_space, 0) else {
                            malformed = true;
                            break;
                        };
                        let entry_name = &after_space[..nul];
                        let oid_start = nul + 1;
                        let oid_end = oid_start + width;
                        let Some(oid_bytes) = after_space.get(oid_start..oid_end) else {
                            malformed = true;
                            break;
                        };
                        if entry_name == target {
                            match rgit_kernel::oid::Oid::from_bytes(hash, oid_bytes) {
                                Ok(oid) => found = Some((mode, oid.into())),
                                Err(_) => malformed = true,
                            }
                            break;
                        }
                        let is_dir = mode == rgit_kernel::tree::TreeMode::Tree;
                        let shared = entry_name.len().min(target.len());
                        let ord = match entry_name[..shared].cmp(&target[..shared]) {
                            std::cmp::Ordering::Equal => {
                                let na = entry_name.get(shared).copied().or(is_dir.then_some(b'/'));
                                let nb = target.get(shared).copied().or(Some(b'/'));
                                na.cmp(&nb)
                            }
                            other => other,
                        };
                        if ord == std::cmp::Ordering::Greater {
                            break;
                        }
                        rest = &after_space[oid_end..];
                    }
                    if !malformed {
                        results.push((tree, found));
                    }
                    Ok(())
                });
            let next_start = end + 1;
            let mut next_level = Vec::new();
            let mut next_seen = super::IdSet::default();
            for (tree, slot) in results {
                if self.memo.recent.len() >= GENERATION {
                    self.memo.older = std::mem::take(&mut self.memo.recent);
                }
                self.memo.recent.insert((tree, path_idx, start), slot);
                if next_start < path.len()
                    && let Some((rgit_kernel::tree::TreeMode::Tree, child)) = slot
                    && next_seen.insert(child)
                    && !self
                        .memo
                        .recent
                        .contains_key(&(child, path_idx, next_start))
                    && !self.memo.older.contains_key(&(child, path_idx, next_start))
                {
                    next_level.push(child);
                }
            }
            if next_start >= path.len() {
                break;
            }
            current = next_level;
            start = next_start;
        }
    }

    /// Compare one plain literal file or directory pathspec between two trees
    /// without descending into a terminal directory's subtree. Because Git
    /// trees are canonically content-addressed, differing non-empty subtree
    /// OIDs guarantee a change within that directory.
    fn literal_treesame_opt(
        &mut self,
        old: Option<ObjectId>,
        new: ObjectId,
        path: &[u8],
        must_be_dir: bool,
    ) -> Result<bool, Error> {
        use rgit_kernel::tree::TreeMode;
        let mut a = old.filter(|id| !id.is_empty_tree());
        let mut b = (!new.is_empty_tree()).then_some(new);
        let mut start = 0;
        let initial = self.tree_rows;
        loop {
            if a == b {
                return Ok(true);
            }
            let end = path[start..]
                .iter()
                .position(|&byte| byte == b'/')
                .map_or(path.len(), |n| n + start);
            let mut slot = |tree: Option<ObjectId>| match tree {
                Some(tree) => self.tree_slot(tree, path, start..end, true),
                None => Ok(None),
            };
            let pair = [slot(a)?, slot(b)?];
            if self.tree_rows - initial > 16_000_000 {
                return Err(Error::GraphLimit {
                    resource: "history tree entries",
                    limit: 16_000_000,
                });
            }
            if pair[0] == pair[1] {
                return Ok(true);
            }
            if end == path.len() {
                let normalize = |entry: Option<(TreeMode, ObjectId)>| {
                    entry.filter(|(mode, id)| {
                        if *mode == TreeMode::Tree {
                            !id.is_empty_tree()
                        } else {
                            !must_be_dir
                        }
                    })
                };
                return Ok(normalize(pair[0]) == normalize(pair[1]));
            }
            [a, b] =
                pair.map(|slot| slot.and_then(|(mode, id)| (mode == TreeMode::Tree).then_some(id)));
            start = end + 1;
        }
    }

    // Presence probes often reach many versions of the same directory.
    // Reuse its validated layout, just as for same_entry.
    fn has_file(&mut self, mut tree: ObjectId, path: &[u8]) -> Result<bool, Error> {
        use rgit_kernel::tree::TreeMode;
        let mut start = 0;
        for component in path.split(|&b| b == b'/') {
            let end = start + component.len();
            let Some((mode, id)) = self.tree_slot(tree, path, start..end, false)? else {
                return Ok(false);
            };
            if end == path.len() {
                return Ok(mode != TreeMode::Tree);
            }
            if mode != TreeMode::Tree {
                return Ok(false);
            }
            tree = id;
            start = end + 1;
        }
        Ok(false)
    }

    /// Whether both trees hold the same thing at `path`. False is only a
    /// hint: compare the trees to learn what changed.
    pub(super) fn same_entry(
        &mut self,
        old: ObjectId,
        new: ObjectId,
        path: &[u8],
    ) -> Result<bool, Error> {
        use rgit_kernel::tree::TreeMode;
        // Leave everything a pathspec could read differently to its matcher.
        if path.is_empty() || path[0] == b':' || path.iter().any(|b| b"*?[\\".contains(b)) {
            return Ok(false);
        }
        let (mut old, mut new) = (old, new);
        let mut start = 0;
        while old != new {
            let end = path[start..]
                .iter()
                .position(|&byte| byte == b'/')
                .map_or(path.len(), |len| start + len);
            let before = self.tree_slot(old, path, start..end, false)?;
            let after = self.tree_slot(new, path, start..end, false)?;
            if before == after {
                return Ok(true);
            }
            let (Some((TreeMode::Tree, a)), Some((TreeMode::Tree, b))) = (before, after) else {
                return Ok(false);
            };
            if end == path.len() {
                return Ok(false);
            }
            (old, new, start) = (a, b, end + 1);
        }
        Ok(true)
    }

    /// Resolve exactly one ordinary file. Comparing each pair of
    /// directory entries first avoids opening a shared subtree. A terminal
    /// directory may match many files and still needs the general walker.
    pub(super) fn literal_change(
        &mut self,
        mut old: Option<ObjectId>,
        after: ObjectId,
        path: &[u8],
    ) -> Result<Option<Changes>, Error> {
        use rgit_kernel::tree::TreeMode;
        let mut new = Some(after);
        let mut start = 0;
        let initial = self.tree_rows;
        loop {
            if old == new {
                return Ok(Some(Changes::new()));
            }
            let end = path[start..]
                .iter()
                .position(|&b| b == b'/')
                .map_or(path.len(), |n| n + start);
            let mut slot = |tree: Option<ObjectId>| match tree {
                Some(tree) => self.tree_slot(tree, path, start..end, true),
                None => Ok(None),
            };
            let pair = [slot(old)?, slot(new)?];
            if self.tree_rows - initial > 16_000_000 {
                return Err(Error::GraphLimit {
                    resource: "history tree entries",
                    limit: 16_000_000,
                });
            }
            if pair[0] == pair[1] {
                return Ok(Some(Changes::new()));
            }
            if end == path.len() {
                if pair
                    .iter()
                    .flatten()
                    .any(|(mode, _)| *mode == TreeMode::Tree)
                {
                    return Ok(None);
                }
                crate::inspection::validate_path(path)?;
                let [before, after] = pair.map(|slot| {
                    slot.map(|(mode, id)| IndexEntry {
                        path: path.to_vec(),
                        id,
                        mode: crate::inspection::tree_mode_bits(mode),
                        stage: 0,
                        assume_unchanged: false,
                        skip_worktree: false,
                        intent_to_add: false,
                    })
                });
                return Ok(Some(Changes::from([(
                    path.to_vec(),
                    Change {
                        copied: false,
                        before,
                        after,
                    },
                )])));
            }
            [old, new] =
                pair.map(|slot| slot.and_then(|(mode, id)| (mode == TreeMode::Tree).then_some(id)));
            start = end + 1;
        }
    }

    fn tree_slot(
        &mut self,
        tree: ObjectId,
        path: &[u8],
        name: std::ops::Range<usize>,
        direct: bool,
    ) -> Result<TreeSlot, Error> {
        // Two generations bound the memory for any length of history.
        const GENERATION: usize = 1 << 14;
        // A long rename chain can encounter a new spelling at every step.
        let index = if let Some(&index) = self.memo.paths.get(path) {
            index
        } else {
            let index = self.memo.paths.len();
            self.memo.paths.insert(path.to_vec(), index);
            index
        };
        let key = (tree, index, name.start);
        if let Some(&slot) = self.memo.recent.get(&key) {
            return Ok(slot);
        }
        let slot = if let Some(&slot) = self.memo.older.get(&key) {
            slot
        } else if direct {
            let owned;
            let cached;
            let raw: &[u8] = if let Some(hit) = self.recent.get(tree) {
                cached = hit;
                &cached
            } else {
                let (kind, bytes) = self.objects.read(tree)?;
                if kind != ObjectKind::Tree {
                    return Err(Error::UnexpectedKind {
                        expected: ObjectKind::Tree,
                        actual: kind,
                    });
                }
                if self.memo.paths.len() > 1 && bytes.len() <= super::RecentTrees::BYTES / 4 {
                    let rc = Rc::new(bytes);
                    self.recent.insert(tree, rc.clone());
                    cached = rc;
                    &cached
                } else {
                    owned = bytes;
                    &owned
                }
            };
            let target = &path[name.clone()];
            let hash = tree.kind();
            let width = hash.byte_len();
            let mut rest = raw;
            let mut found = None;
            while !rest.is_empty() {
                // Check the 5-byte directory mode separator before offset 6 so
                // a valid directory whose name starts with a space (`40000  dir`)
                // is never misread as a 6-byte mode.
                let (mode, after_space) = if rest.len() > 5 && rest[5] == b' ' {
                    let mode = if &rest[..5] == b"40000" {
                        rgit_kernel::tree::TreeMode::Tree
                    } else {
                        crate::inspection::read_tree_mode(&rest[..5])?
                    };
                    (mode, &rest[6..])
                } else if rest.len() > 6 && rest[6] == b' ' {
                    let mode = match &rest[..6] {
                        b"100644" => rgit_kernel::tree::TreeMode::File,
                        b"100755" => rgit_kernel::tree::TreeMode::Executable,
                        b"120000" => rgit_kernel::tree::TreeMode::Symlink,
                        b"160000" => rgit_kernel::tree::TreeMode::Gitlink,
                        other => crate::inspection::read_tree_mode(other)?,
                    };
                    (mode, &rest[7..])
                } else {
                    let space = rest
                        .iter()
                        .position(|&b| b == b' ')
                        .ok_or(rgit_kernel::KernelError::InvalidTreeMode)?;
                    let mode = crate::inspection::read_tree_mode(&rest[..space])?;
                    (mode, &rest[space + 1..])
                };
                let nul = bstr::ByteSlice::find_byte(after_space, 0)
                    .ok_or(rgit_kernel::KernelError::InvalidPath)?;
                let entry_name = &after_space[..nul];
                let oid_start = nul + 1;
                let oid_end = oid_start + width;
                let Some(oid_bytes) = after_space.get(oid_start..oid_end) else {
                    return Err(rgit_kernel::KernelError::Truncated.into());
                };
                self.tree_rows = self.tree_rows.saturating_add(1);
                if entry_name == target {
                    let oid = rgit_kernel::oid::Oid::from_bytes(hash, oid_bytes)?;
                    found = Some((mode, oid.into()));
                    break;
                }
                let is_dir = mode == rgit_kernel::tree::TreeMode::Tree;
                let shared = entry_name.len().min(target.len());
                let ord = match entry_name[..shared].cmp(&target[..shared]) {
                    std::cmp::Ordering::Equal => {
                        let na = entry_name.get(shared).copied().or(is_dir.then_some(b'/'));
                        let nb = target.get(shared).copied().or(Some(b'/'));
                        na.cmp(&nb)
                    }
                    other => other,
                };
                if ord == std::cmp::Ordering::Greater {
                    break;
                }
                rest = &after_space[oid_end..];
            }
            found
        } else {
            let data = self.read_tree(tree)?;
            self.memo
                .lookup((index, name.start), data, tree.kind(), &path[name])?
        };
        if self.memo.recent.len() >= GENERATION {
            self.memo.older = std::mem::take(&mut self.memo.recent);
        }
        self.memo.recent.insert(key, slot);
        Ok(slot)
    }
}

/// Scan a root tree down one literal path in chronological pack-offset order
/// Resolve a batch of root trees along every component of `path` using
/// level-by-level sorted `.idx` batch reads (`batch_read_exact`) and fast
/// raw-byte canonical tree scanning.
#[cfg(unix)]
fn scan_literal_trees_batch(
    objects: &mut InspectionObjects,
    trees: &[ObjectId],
    path: &[u8],
    hash: HashKind,
) -> Vec<(ObjectId, usize, TreeSlot)> {
    let width = hash.byte_len();
    let mut out = Vec::with_capacity(trees.len());
    let mut current: Vec<ObjectId> = trees
        .iter()
        .copied()
        .filter(|id| !id.is_empty_tree())
        .collect();
    let mut start = 0usize;
    while start < path.len() && !current.is_empty() {
        let end = path[start..]
            .iter()
            .position(|&b| b == b'/')
            .map_or(path.len(), |n| start + n);
        let target = &path[start..end];
        let mut level_results: Vec<(ObjectId, TreeSlot)> = Vec::with_capacity(current.len());
        let _ = objects.batch_read_exact::<Error>(&current, |_, tree, obj| {
            let Some((ObjectKind::Tree, data)) = obj else {
                return Ok(());
            };
            let mut rest = data.as_slice();
            let mut found = None;
            let mut malformed = false;
            while !rest.is_empty() {
                let (mode, after_space) = if rest.len() > 5 && rest[5] == b' ' {
                    let mode = if &rest[..5] == b"40000" {
                        Ok(rgit_kernel::tree::TreeMode::Tree)
                    } else {
                        crate::inspection::read_tree_mode(&rest[..5])
                    };
                    match mode {
                        Ok(m) => (m, &rest[6..]),
                        Err(_) => {
                            malformed = true;
                            break;
                        }
                    }
                } else if rest.len() > 6 && rest[6] == b' ' {
                    let mode = match &rest[..6] {
                        b"100644" => Ok(rgit_kernel::tree::TreeMode::File),
                        b"100755" => Ok(rgit_kernel::tree::TreeMode::Executable),
                        b"120000" => Ok(rgit_kernel::tree::TreeMode::Symlink),
                        b"160000" => Ok(rgit_kernel::tree::TreeMode::Gitlink),
                        other => crate::inspection::read_tree_mode(other),
                    };
                    match mode {
                        Ok(m) => (m, &rest[7..]),
                        Err(_) => {
                            malformed = true;
                            break;
                        }
                    }
                } else {
                    let Some(space) = rest.iter().position(|&b| b == b' ') else {
                        malformed = true;
                        break;
                    };
                    let Ok(mode) = crate::inspection::read_tree_mode(&rest[..space]) else {
                        malformed = true;
                        break;
                    };
                    (mode, &rest[space + 1..])
                };
                let Some(nul) = bstr::ByteSlice::find_byte(after_space, 0) else {
                    malformed = true;
                    break;
                };
                let entry_name = &after_space[..nul];
                let oid_start = nul + 1;
                let oid_end = oid_start + width;
                let Some(oid_bytes) = after_space.get(oid_start..oid_end) else {
                    malformed = true;
                    break;
                };
                if entry_name == target {
                    match rgit_kernel::oid::Oid::from_bytes(hash, oid_bytes) {
                        Ok(oid) => found = Some((mode, oid.into())),
                        Err(_) => malformed = true,
                    }
                    break;
                }
                let is_dir = mode == rgit_kernel::tree::TreeMode::Tree;
                let shared = entry_name.len().min(target.len());
                let ord = match entry_name[..shared].cmp(&target[..shared]) {
                    std::cmp::Ordering::Equal => {
                        let na = entry_name.get(shared).copied().or(is_dir.then_some(b'/'));
                        let nb = target.get(shared).copied().or(Some(b'/'));
                        na.cmp(&nb)
                    }
                    other => other,
                };
                if ord == std::cmp::Ordering::Greater {
                    break;
                }
                rest = &after_space[oid_end..];
            }
            if !malformed {
                level_results.push((tree, found));
            }
            Ok(())
        });
        let next_start = end + 1;
        let mut next_level = Vec::new();
        let mut next_seen = super::IdSet::default();
        for (tree, slot) in level_results {
            out.push((tree, start, slot));
            if next_start < path.len()
                && let Some((rgit_kernel::tree::TreeMode::Tree, child)) = slot
                && !child.is_empty_tree()
                && next_seen.insert(child)
            {
                next_level.push(child);
            }
        }
        if next_start >= path.len() {
            break;
        }
        current = next_level;
        start = next_start;
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::inspection::DECODED_TREE_ROWS;
    use rgit_kernel::tree::TreeMode;

    #[test]
    fn follow_reuses_only_identical_directory_layouts() -> Result<(), Error> {
        for hash in [HashKind::Sha1, HashKind::Sha256] {
            for width in [32, 64, 128] {
                let mut memo = PathMemo::default();
                DECODED_TREE_ROWS.set(0);
                let mut data = Vec::new();
                for i in 0..width {
                    data.extend_from_slice(format!("100644 file{i:03}\0").as_bytes());
                    data.extend_from_slice(ObjectId::null(hash).as_bytes());
                }
                for step in 0..32 {
                    // A fresh object name must be read even on a layout hit.
                    let offset = b"100644 file000\0".len();
                    data[offset] = step;
                    let (mode, id) = memo
                        .lookup((0, 0), Rc::new(data.clone()), hash, b"file000")?
                        .ok_or_else(|| store_corrupt("missing test entry"))?;
                    assert_eq!(mode, TreeMode::File);
                    assert_eq!(id.as_bytes()[0], step);
                }
                assert_eq!(DECODED_TREE_ROWS.get(), width);
                data[5] = b'5';
                data[3] = b'7';
                assert_eq!(
                    memo.lookup((0, 0), Rc::new(data.clone()), hash, b"file000")?
                        .map(|slot| slot.0),
                    Some(TreeMode::Executable)
                );
                data[7] = b'z';
                assert!(
                    memo.lookup((0, 0), Rc::new(data), hash, b"file000")
                        .is_err()
                );
            }
        }
        Ok(())
    }
}
