//! Verified generations prune ancestry and order merge-base painting (ADR 0002).
//! Shallow cuts and grafts always use the full walk with effective parents.

use std::cmp::Reverse;
use std::collections::{BTreeMap, BinaryHeap, HashMap, HashSet};
use std::io::Read;

use bstr::ByteSlice;
use rgit_kernel::{KernelError, dag::Dag};

use crate::inspection::{object_link_line, store_corrupt};
use crate::store::{HashKind, commit_graph::WalkGraph};
use crate::{BStr, Error, ObjectId, ObjectKind, Repository};

/// Per-query bounds on retained graph nodes and parent links.
/// The object store enforces its own decompression limits.
#[derive(Debug, Clone, Copy)]
pub struct GraphLimits {
    pub max_commits: usize,
    pub max_parent_links: usize,
}

impl Default for GraphLimits {
    fn default() -> Self {
        Self {
            max_commits: rgit_kernel::commit_graph::MAX_COMMITS,
            max_parent_links: usize::MAX,
        }
    }
}

#[cfg(test)]
std::thread_local! {
    /// Commits a generation-pruned ancestry walk expanded (scaling oracle).
    pub(crate) static GENERATION_VISITS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

struct Graph {
    nodes: Vec<ObjectId>,
    roots: Vec<usize>,
    offsets: Vec<usize>,
    parents: Vec<usize>,
}

/// One byte per touched position, with no allocation for untouched slabs.
/// Graph rows verified together, and the fewest that are worth a thread.
const PAINT_BATCH: usize = 32 * 1024;
const PAINT_LANE: usize = 1024;
const PAINT_LANES: usize = 6;

#[derive(Default)]
struct Paint {
    slabs: Vec<Option<Box<[u8; 1024]>>>,
    pending: BinaryHeap<(u64, i64, u32)>,
    live: usize,
    rows: usize,
    links: usize,
}

const BOTH: u8 = 3;
const COVERED: u8 = 4;
const POPPED: u8 = 8;

/// Count `more` retained items against a caller's budget.
fn charge(
    used: &mut usize,
    more: usize,
    resource: &'static str,
    limit: usize,
) -> Result<(), Error> {
    *used = used.saturating_add(more);
    if *used > limit {
        return Err(Error::GraphLimit { resource, limit });
    }
    Ok(())
}

impl Paint {
    fn charge_links(&mut self, more: usize, limits: GraphLimits) -> Result<(), Error> {
        charge(
            &mut self.links,
            more,
            "parent links",
            limits.max_parent_links,
        )
    }

    /// Color a row. Returns false for one that was already popped: then the
    /// generations do not descend, as they do in every verified graph.
    fn mark(
        &mut self,
        graph: &WalkGraph,
        pos: u32,
        bits: u8,
        limits: GraphLimits,
    ) -> Result<bool, Error> {
        let slab = pos as usize / 1024;
        if self.slabs.len() <= slab {
            self.slabs.resize_with(slab + 1, || None);
        }
        let flags =
            &mut self.slabs[slab].get_or_insert_with(|| Box::new([0; 1024]))[pos as usize % 1024];
        if *flags & POPPED != 0 {
            return Ok(false);
        }
        if *flags == 0 {
            charge(&mut self.rows, 1, "commits", limits.max_commits)?;
            self.pending
                .push((graph.unproven_generation(pos)?, graph.time(pos), pos));
            self.live += 1;
        }
        if bits & COVERED != 0 && *flags & COVERED == 0 {
            self.live -= 1;
        }
        *flags |= bits;
        Ok(true)
    }

    // Strictly descending generations ensure all child colors arrive before
    // a row is popped. The graph is still being verified, so give up on one
    // that breaks this instead of counting a row twice. Covered rows must
    // still propagate while any live row remains, or a redundant older common
    // ancestor might escape.
    fn bases(
        &mut self,
        graph: &WalkGraph,
        seeds: &[(u32, u8)],
        limits: GraphLimits,
        mut validate: impl FnMut(u32, &[u32]) -> Result<bool, Error>,
    ) -> Result<Option<Vec<u32>>, Error> {
        for &(pos, bits) in seeds {
            if !self.mark(graph, pos, bits, limits)? {
                return Ok(None);
            }
        }
        let mut bases = Vec::new();
        while self.live != 0 {
            let Some((_, _, pos)) = self.pending.pop() else {
                return Ok(None);
            };
            let Some(slab) = &mut self.slabs[pos as usize / 1024] else {
                return Ok(None);
            };
            let mut flags = std::mem::replace(&mut slab[pos as usize % 1024], POPPED);
            if flags & COVERED == 0 {
                self.live -= 1;
                if flags == BOTH {
                    bases.push(pos);
                    flags = COVERED;
                }
            }
            if self.live == 0 && flags == COVERED {
                break;
            }
            let parents = graph.parents(pos);
            self.charge_links(parents.len(), limits)?;
            if !validate(pos, &parents)? {
                return Ok(None);
            }
            for &p in parents.iter() {
                if !self.mark(graph, p, flags, limits)? {
                    return Ok(None);
                }
            }
        }
        Ok(Some(bases))
    }
}

impl Repository {
    /// Whether each graph row names exactly the parents its commit object has.
    fn rows_match(
        &self,
        graph: &WalkGraph,
        rows: &[(u32, Vec<u32>)],
        common: &crate::fsx::Anchor,
        objects: &mut crate::inspection::InspectionObjects,
    ) -> Result<bool, Error> {
        let check = |objects: &mut crate::inspection::InspectionObjects,
                     rows: &[(u32, Vec<u32>)]|
         -> Result<bool, Error> {
            let ids: Vec<_> = rows.iter().map(|&(pos, _)| graph.id(pos)).collect();
            let parents: BTreeMap<_, _> = ids.iter().copied().zip(rows).collect();
            objects.visit_commits(&ids, |id, data| {
                let Some((_, parents)) = parents.get(&id) else {
                    return Ok(false);
                };
                Ok(commit_parents(data, self.object_hash())?
                    .iter()
                    .map(|p| p.oid())
                    .eq(parents.iter().map(|&p| graph.id(p))))
            })
        };
        let lanes = std::thread::available_parallelism()
            .map_or(1, |n| n.get().min(PAINT_LANES))
            .min(rows.len() / PAINT_LANE);
        // A lazy fetch must stay in one session.
        if lanes < 2 || !objects.local_only() {
            return check(objects, rows);
        }
        // Rows come in walk order, so each lane gets its own span of history.
        let mut chunks = rows.chunks(rows.len().div_ceil(lanes));
        let first = chunks.next().unwrap_or_default();
        let io = crate::fsx::current_io_scope();
        std::thread::scope(|scope| {
            let mut workers = Vec::new();
            for chunk in chunks {
                let (io, check) = (io.clone(), &check);
                workers.push(std::thread::Builder::new().spawn_scoped(scope, move || {
                    let _guard = crate::fsx::enter_io_scope(io);
                    let mut objects = crate::inspection::InspectionObjects::new(self, common)?;
                    check(&mut objects, chunk)
                })?);
            }
            // Report the first problem in walk order.
            let mut valid = check(objects, first);
            for worker in workers {
                let next = worker
                    .join()
                    .map_err(|_| Error::UnsupportedCapability("graph verifier panicked"))?;
                if matches!(valid, Ok(true)) {
                    valid = next;
                }
            }
            valid
        })
    }

    fn painted_bases(
        &self,
        roots: &[ObjectId],
        limits: GraphLimits,
    ) -> Result<Option<Vec<ObjectId>>, Error> {
        let common = self.common_anchor()?;
        if roots.len() < 2
            || self.has_history_overrides(&common, limits)?
            || self.config_bool("core.commitgraph")? == Some(false)
            || !crate::replace::for_reads(&self.inner)?.is_empty()
        {
            return Ok(None);
        }
        let distrusted = |error: &crate::store::Error| {
            matches!(
                error,
                crate::store::Error::Malformed(_)
                    | crate::store::Error::GenerationMismatch(_)
                    | crate::store::Error::Checksum(_)
            )
        };
        let graph = match WalkGraph::load_deferred(&common.sub(b"objects")?, self.object_hash()) {
            Ok(Some(graph)) => graph,
            Ok(None) => return Ok(None),
            Err(error) if distrusted(&error) => return Ok(None),
            Err(error) => return Err(error.into()),
        };
        // The walk needs a fraction of the rows, and the checks cover all of
        // them. Run both at once and use the answer only when both succeed.
        let (proven, walked) = std::thread::scope(|scope| {
            let verify = std::thread::Builder::new()
                .name("rgit-graph-verify".into())
                .spawn_scoped(scope, || graph.verify_deferred());
            let walked = self.paint_graph(&graph, roots, limits, &common);
            let proven = match verify {
                Ok(worker) => worker
                    .join()
                    .unwrap_or(Err(crate::store::Error::Malformed("graph check failed"))),
                Err(_) => graph.verify_deferred(),
            };
            (proven, walked)
        });
        match proven {
            Ok(()) => walked,
            Err(error) if distrusted(&error) => Ok(None),
            Err(error) => Err(error.into()),
        }
    }

    /// The merge bases according to `graph`, whose rows are compared with the
    /// object store. The caller must still prove the generation numbers.
    fn paint_graph(
        &self,
        graph: &WalkGraph,
        roots: &[ObjectId],
        limits: GraphLimits,
        common: &crate::fsx::Anchor,
    ) -> Result<Option<Vec<ObjectId>>, Error> {
        // An internally consistent cache can still disagree with the ODB.
        // Verify only edges contributing to the answer, including for merge.
        let mut objects = crate::inspection::InspectionObjects::new(self, common)?;
        // Both phases draw on the same budgets.
        let mut paint = Paint::default();
        let Some((mut found, seeds)) =
            self.paint_unindexed(graph, roots, limits, &mut paint, &mut objects)?
        else {
            return Ok(None);
        };
        if !graph.uses_v2()
            && seeds.iter().any(|&(p, _)| {
                graph.unproven_generation(p).ok() == Some(crate::store::commit_graph::MAX_LEVEL)
            })
        {
            return Ok(None);
        }
        // Collect the rows the walk relies on and verify them in batches: their
        // commits are usually adjacent in a pack. No answer leaves this
        // function before every row behind it has been verified.
        let mut rows = Vec::new();
        let walked = paint.bases(graph, &seeds, limits, |pos, parents| {
            rows.push((pos, parents.to_vec()));
            if rows.len() < PAINT_BATCH {
                return Ok(true);
            }
            let valid = self.rows_match(graph, &rows, common, &mut objects)?;
            rows.clear();
            Ok(valid)
        });
        // A walk over wrong rows can also run into a limit. Such a graph is
        // not trusted either, so judge the rows before reporting the error.
        if !self.rows_match(graph, &rows, common, &mut objects)? {
            return Ok(None);
        }
        let Some(bases) = walked? else {
            return Ok(None);
        };
        found.extend(bases.into_iter().map(|pos| ObjectId::from(graph.id(pos))));
        let mut dated = Vec::new();
        for id in found {
            let (_, data) = objects.read(id)?;
            dated.push((
                Reverse(
                    crate::log_show::Commit::parse(&data, self.object_hash())?
                        .committer
                        .seconds,
                ),
                id,
            ));
        }
        dated.sort_unstable();
        // Preserve stable discovery order for equal-date criss-cross bases.
        if dated.windows(2).any(|w| w[0].0 == w[1].0) {
            return Ok(None);
        }
        Ok(Some(dated.into_iter().map(|(_, id)| id).collect()))
    }

    /// Paint the commits newer than the graph file: the bases among them,
    /// and the colors their parents pass on to indexed commits.
    ///
    /// The file is closed under parents, so an indexed commit never leads
    /// back to an unindexed one. Visiting the unindexed commits first,
    /// children before parents, therefore keeps the order that
    /// [`Paint::bases`] relies on. `None` leaves an unusual number of them to
    /// the full walk.
    #[allow(clippy::type_complexity)]
    fn paint_unindexed(
        &self,
        graph: &WalkGraph,
        roots: &[ObjectId],
        limits: GraphLimits,
        paint: &mut Paint,
        objects: &mut crate::inspection::InspectionObjects,
    ) -> Result<Option<(Vec<ObjectId>, Vec<(u32, u8)>)>, Error> {
        const LIMIT: usize = 1 << 16;
        struct Node {
            parents: Vec<ObjectId>,
            children: usize,
            flags: u8,
        }
        let mut nodes = HashMap::<ObjectId, Node>::new();
        let mut seeds = Vec::new();
        let mut pending = Vec::new();
        for (i, &root) in roots.iter().enumerate() {
            let color = if i == 0 { 1 } else { 2 };
            match graph.position(root.oid()) {
                Some(pos) => seeds.push((pos, color)),
                None => pending.push((root, color)),
            }
        }
        while let Some((id, color)) = pending.pop() {
            if let Some(node) = nodes.get_mut(&id) {
                node.flags |= color;
                continue;
            }
            if nodes.len() == LIMIT {
                return Ok(None);
            }
            charge(&mut paint.rows, 1, "commits", limits.max_commits)?;
            let (kind, data) = objects.read(id)?;
            if kind != ObjectKind::Commit {
                return Ok(None);
            }
            let parents = commit_parents(&data, self.object_hash())?;
            paint.charge_links(parents.len(), limits)?;
            pending.extend(
                parents
                    .iter()
                    .filter(|parent| graph.position(parent.oid()).is_none())
                    .map(|&parent| (parent, 0)),
            );
            nodes.insert(
                id,
                Node {
                    parents,
                    children: 0,
                    flags: color,
                },
            );
        }
        let links: Vec<_> = nodes
            .values()
            .flat_map(|node| node.parents.iter().copied())
            .collect();
        for parent in links {
            if let Some(node) = nodes.get_mut(&parent) {
                node.children += 1;
            }
        }
        let mut ready: Vec<_> = nodes
            .iter()
            .filter(|(_, node)| node.children == 0)
            .map(|(&id, _)| id)
            .collect();
        let mut bases = Vec::new();
        while let Some(id) = ready.pop() {
            let Some(node) = nodes.remove(&id) else {
                return Ok(None);
            };
            let mut flags = node.flags;
            if flags == BOTH {
                bases.push(id);
                flags |= COVERED;
            }
            for parent in node.parents {
                if let Some(pos) = graph.position(parent.oid()) {
                    seeds.push((pos, flags));
                } else if let Some(next) = nodes.get_mut(&parent) {
                    next.flags |= flags;
                    next.children -= 1;
                    if next.children == 0 {
                        ready.push(parent);
                    }
                }
            }
        }
        Ok(nodes.is_empty().then_some((bases, seeds)))
    }
}

impl Repository {
    /// All best common ancestors, newest committer date first. An empty set is valid.
    pub fn merge_bases(
        &self,
        left: &BStr,
        right: &BStr,
        limits: GraphLimits,
    ) -> Result<Vec<ObjectId>, Error> {
        let roots = self.commit_ids(&[left, right])?;
        if let Some(bases) = self.painted_bases(&roots, limits)? {
            return Ok(bases);
        }
        let graph = self.commit_graph(&roots, limits)?;
        self.order_bases(&graph, graph.merge_bases()?)
    }

    pub fn is_ancestor(
        &self,
        ancestor: &BStr,
        descendant: &BStr,
        limits: GraphLimits,
    ) -> Result<bool, Error> {
        self.is_ancestor_with_generation_fallback(ancestor, descendant, limits, |err| {
            Err(err.into())
        })
    }

    /// Let a read-only caller report inconsistent generations and continue
    /// along object parents. Checksum, layout and I/O errors remain fatal.
    pub fn is_ancestor_with_generation_fallback(
        &self,
        ancestor: &BStr,
        descendant: &BStr,
        limits: GraphLimits,
        on_mismatch: impl FnOnce(crate::store::Error) -> Result<(), Error>,
    ) -> Result<bool, Error> {
        let roots = [self.commit_id(ancestor)?, self.commit_id(descendant)?];
        if let Some(answer) =
            self.generation_is_ancestor(roots[0], roots[1], limits, on_mismatch)?
        {
            return Ok(answer);
        }
        let graph = self.commit_graph(&roots, limits)?;
        Ok(graph.dag()?.is_ancestor(graph.roots[0], graph.roots[1])?)
    }

    /// Answer `is_ancestor` with a walk pruned by commit-graph generations.
    ///
    /// Generations never decrease from parent to child, so a commit whose
    /// generation is below the ancestor's cannot reach it. The walk reads
    /// parents from commit objects and stops using the graph (returns `None`)
    /// when a visited row disagrees with its object. An absent or disabled
    /// graph, shallow history, grafts or replacement refs also return `None`.
    fn generation_is_ancestor(
        &self,
        ancestor: ObjectId,
        descendant: ObjectId,
        limits: GraphLimits,
        on_mismatch: impl FnOnce(crate::store::Error) -> Result<(), Error>,
    ) -> Result<Option<bool>, Error> {
        let common = self.common_anchor()?;
        if self.has_history_overrides(&common, limits)?
            || !crate::replace::for_reads(&self.inner)?.is_empty()
        {
            return Ok(None);
        }
        if self.config_bool("core.commitgraph")? == Some(false) {
            return Ok(None);
        }
        let objects_dir = common.sub(b"objects")?;
        let generations =
            match crate::store::commit_graph::WalkGraph::load(&objects_dir, self.object_hash()) {
                Ok(Some(graph)) => graph,
                Ok(None) => return Ok(None),
                Err(err @ crate::store::Error::GenerationMismatch(_)) => {
                    on_mismatch(err)?;
                    return Ok(None);
                }
                Err(err) => return Err(err.into()),
            };
        let Some(target) = generations.position(ancestor.oid()) else {
            return Ok(None);
        };
        let cutoff = generations.generation(target);
        let mut objects = crate::inspection::InspectionObjects::new(self, &common)?;
        let mut seen = VisitedPositions::new(generations.len());
        let mut unindexed = HashSet::new();
        let mut visits = 0;
        let mut pending = vec![descendant];
        while let Some(id) = pending.pop() {
            if id == ancestor {
                return Ok(Some(true));
            }
            let row = generations.position(id.oid());
            if !row.map_or_else(|| unindexed.insert(id), |p| seen.insert(p)) {
                continue;
            }
            visits += 1;
            if visits > limits.max_commits {
                return Err(Error::GraphLimit {
                    resource: "commits",
                    limit: limits.max_commits,
                });
            }
            if row.is_some_and(|row| generations.generation(row) < cutoff) {
                continue;
            }
            #[cfg(test)]
            GENERATION_VISITS.set(GENERATION_VISITS.get() + 1);
            let (actual, data) = objects.read(id)?;
            if actual != ObjectKind::Commit {
                return Err(Error::UnexpectedKind {
                    expected: ObjectKind::Commit,
                    actual,
                });
            }
            let parents = commit_parents(&data, self.object_hash())?;
            if let Some(row) = row
                && !generations
                    .parents(row)
                    .iter()
                    .map(|&p| generations.id(p))
                    .eq(parents.iter().map(|parent| parent.oid()))
            {
                return Ok(None);
            }
            pending.extend(parents);
        }
        Ok(Some(false))
    }

    /// Count unique reachable commits, treating shallow commits as roots.
    pub fn ancestor_count(&self, revision: &BStr, limits: GraphLimits) -> Result<usize, Error> {
        // Resolve a single commit first. Range and exclusion syntax belongs
        // to rev-list, and annotated tags must be peeled before graph lookup.
        let root = self.commit_id(revision)?;
        if let Some(count) = self.rev_list_count(
            &[BStr::new(&root.to_string())],
            &crate::rev_list::RevListOptions {
                read_grafts: true,
                ..Default::default()
            },
            limits,
        )? {
            return Ok(count);
        }
        let graph = self.commit_graph(&[root], limits)?;
        Ok(graph.dag()?.reachable_count(graph.roots[0])?)
    }

    pub(crate) fn ahead_behind(
        &self,
        left: ObjectId,
        right: ObjectId,
    ) -> Result<(usize, usize), Error> {
        if left == right {
            return Ok((0, 0));
        }
        let graph = self.commit_graph(&[left, right], GraphLimits::default())?;
        let mut flags = vec![0; graph.nodes.len()];
        for (root, flag) in graph.roots.iter().zip([1, 2]) {
            let mut pending = vec![*root];
            while let Some(node) = pending.pop() {
                if flags[node] & flag == 0 {
                    flags[node] |= flag;
                    pending.extend_from_slice(
                        &graph.parents[graph.offsets[node]..graph.offsets[node + 1]],
                    );
                }
            }
        }
        Ok((
            flags.iter().filter(|&&flag| flag == 1).count(),
            flags.iter().filter(|&&flag| flag == 2).count(),
        ))
    }

    pub(crate) fn integration_bases(
        &self,
        left: ObjectId,
        right: ObjectId,
    ) -> Result<Vec<ObjectId>, Error> {
        if let Some(bases) = self.painted_bases(&[left, right], GraphLimits::default())? {
            return Ok(bases);
        }
        let graph = self.commit_graph(&[left, right], GraphLimits::default())?;
        self.order_bases(&graph, graph.merge_bases()?)
    }

    /// Best common ancestors of `first` and a hypothetical merge of
    /// `others`, newest committer date first. With one other commit this equals
    /// [`Repository::merge_bases`].
    pub fn merge_bases_many(
        &self,
        first: &BStr,
        others: &[&BStr],
        limits: GraphLimits,
    ) -> Result<Vec<ObjectId>, Error> {
        let mut revisions = Vec::with_capacity(1 + others.len());
        revisions.push(first);
        revisions.extend_from_slice(others);
        let roots = self.commit_ids(&revisions)?;
        self.hypothetical_merge_bases(&roots, limits)
    }

    pub(crate) fn hypothetical_merge_bases(
        &self,
        roots: &[ObjectId],
        limits: GraphLimits,
    ) -> Result<Vec<ObjectId>, Error> {
        if let Some(bases) = self.painted_bases(roots, limits)? {
            return Ok(bases);
        }
        let graph = self.commit_graph(roots, limits)?;
        self.order_bases(
            &graph,
            graph.hypothetical_bases(graph.roots[0], &graph.roots[1..]),
        )
    }

    // Dates affect presentation and the virtual-base fold, never ancestry.
    // For equal dates follow first discovery in a stable, newest-first walk
    // from the arguments, enqueuing parents in commit order.
    fn order_bases(&self, graph: &Graph, bases: Vec<ObjectId>) -> Result<Vec<ObjectId>, Error> {
        if bases.len() < 2 {
            return Ok(bases);
        }
        let common = self.common_anchor()?;
        let mut objects = crate::inspection::InspectionObjects::new(self, &common)?;
        let mut date = |id| -> Result<_, Error> {
            let (_, data) = objects.read(id)?;
            Ok(crate::log_show::Commit::parse(&data, self.object_hash())?
                .committer
                .seconds)
        };
        let mut dated = bases
            .into_iter()
            .map(|id| Ok((Reverse(date(id)?), id)))
            .collect::<Result<Vec<_>, Error>>()?;
        dated.sort_unstable();
        if dated.windows(2).any(|pair| pair[0].0 == pair[1].0) {
            let mut seen = vec![false; graph.nodes.len()];
            let mut pending = BinaryHeap::new();
            let mut next = 0;
            let mut enqueue = |node: usize, pending: &mut BinaryHeap<_>| -> Result<(), Error> {
                if !seen[node] {
                    seen[node] = true;
                    pending.push((date(graph.nodes[node])?, Reverse(next), node));
                    next += 1;
                }
                Ok(())
            };
            for &root in &graph.roots {
                enqueue(root, &mut pending)?;
            }
            let mut found = HashMap::new();
            let wanted: HashSet<_> = dated.iter().map(|&(_, id)| id).collect();
            while let Some((_, Reverse(order), node)) = pending.pop() {
                let id = graph.nodes[node];
                if wanted.contains(&id) {
                    found.insert(id, order);
                    if found.len() == wanted.len() {
                        break;
                    }
                    continue;
                }
                for &parent in &graph.parents[graph.offsets[node]..graph.offsets[node + 1]] {
                    enqueue(parent, &mut pending)?;
                }
            }
            dated.sort_unstable_by_key(|&(date, id)| (date, found[&id]));
        }
        Ok(dated.into_iter().map(|(_, id)| id).collect())
    }

    /// Bases for a single n-way merge. Each commit is folded into the
    /// current base set, as `git merge-base --octopus` documents.
    pub fn octopus_merge_bases(
        &self,
        revisions: &[&BStr],
        limits: GraphLimits,
    ) -> Result<Vec<ObjectId>, Error> {
        if revisions.is_empty() {
            return Ok(Vec::new());
        }
        let roots = self.commit_ids(revisions)?;
        let graph = self.commit_graph(&roots, limits)?;
        let mut bases = vec![graph.roots[0]];
        for &next in &graph.roots[1..] {
            let mut combined = Vec::new();
            let mut seen = HashSet::new();
            for &base in &bases {
                for candidate in graph.hypothetical_bases_index(base, &[next]) {
                    if seen.insert(candidate) {
                        combined.push(candidate);
                    }
                }
            }
            bases = graph.independent(&combined);
            if bases.is_empty() {
                break;
            }
        }
        self.order_bases(
            &graph,
            bases.into_iter().map(|index| graph.nodes[index]).collect(),
        )
    }

    /// The given commits that are not reachable from another given commit,
    /// in first-seen input order with duplicates removed.
    pub fn independent_commits(
        &self,
        revisions: &[&BStr],
        limits: GraphLimits,
    ) -> Result<Vec<ObjectId>, Error> {
        if revisions.is_empty() {
            return Ok(Vec::new());
        }
        let common = self.common_anchor()?;
        let walk_graph = if !self.has_history_overrides(&common, limits)?
            && self.config_bool("core.commitgraph")? != Some(false)
            && crate::replace::for_reads(&self.inner)?.is_empty()
        {
            crate::store::commit_graph::WalkGraph::load(
                &common.sub(b"objects")?,
                self.object_hash(),
            )?
        } else {
            None
        };
        if let Some(graph) = walk_graph
            && let Some(result) = self.independent_with_walk_graph(&graph, revisions, limits)?
        {
            return Ok(result);
        }
        let roots = self.commit_ids(revisions)?;
        let graph = self.commit_graph(&roots, limits)?;
        Ok(graph
            .independent(&graph.roots)
            .into_iter()
            .map(|index| graph.nodes[index])
            .collect())
    }

    fn independent_with_walk_graph(
        &self,
        graph: &crate::store::commit_graph::WalkGraph,
        revisions: &[&BStr],
        limits: GraphLimits,
    ) -> Result<Option<Vec<ObjectId>>, Error> {
        let refs = self.inner.lookup_view()?;
        let mut reader_slot: Option<
            crate::store::odb::ReadSession<crate::store::odb::ObjectDatabase>,
        > = None;
        let mut resolved = Vec::with_capacity(revisions.len());
        let mut graph_positions = Vec::with_capacity(revisions.len());
        let mut all_graphed = true;
        for &revision in revisions {
            let raw: &[u8] = revision.as_ref();
            if let Some(oid) = self.inner.resolve_name_only(raw, &refs)?
                && let Some(pos) = graph.position(oid)
            {
                resolved.push(ResolvedTip::Graph(pos));
                if all_graphed {
                    graph_positions.push(pos);
                }
                continue;
            }
            let reader = match &mut reader_slot {
                Some(reader) => reader,
                None => reader_slot.insert(crate::store::odb::ReadSession::new(
                    self.inner.object_database()?,
                )),
            };
            let commit_oid = self.resolve_commit_with_refs(revision, &refs, reader)?;
            if let Some(pos) = graph.position(commit_oid) {
                resolved.push(ResolvedTip::Graph(pos));
                if all_graphed {
                    graph_positions.push(pos);
                }
            } else {
                all_graphed = false;
                resolved.push(ResolvedTip::Object(commit_oid.into()));
            }
        }
        if all_graphed {
            let (independent, checked) =
                independent_in_walk_graph(graph, &graph_positions, limits)?;
            let covered = match &reader_slot {
                Some(reader) => reader.database().covers_graph_positions(graph, &checked)?,
                None => self
                    .inner
                    .object_database()?
                    .covers_graph_positions(graph, &checked)?,
            };
            if !covered {
                return Ok(None);
            }
            return Ok(Some(independent));
        }
        let reader = match &mut reader_slot {
            Some(reader) => reader,
            None => reader_slot.insert(crate::store::odb::ReadSession::new(
                self.inner.object_database()?,
            )),
        };
        let (independent, checked) =
            independent_mixed_walk_graph(graph, &resolved, reader, self.object_hash(), limits)?;
        if !checked.is_empty() && !reader.database().covers_graph_positions(graph, &checked)? {
            return Ok(None);
        }
        Ok(Some(independent))
    }

    /// Find where `commit` forked from any recorded value of `reference`.
    /// The candidate set is the reference's current value and every value
    /// recorded in its reflog, on either reference backend. A best common
    /// ancestor is reported only when it is one of those values.
    pub fn fork_point(
        &self,
        reference: &BStr,
        commit: &BStr,
        limits: GraphLimits,
    ) -> Result<Option<ObjectId>, Error> {
        let raw: &[u8] = reference.as_ref();
        let mut found = None;
        for candidate in crate::reflog::log_candidates(raw) {
            if let Ok(Some(id)) = self.inner.exact_ref_id(&candidate) {
                found = Some((candidate, ObjectId::from(id)));
                break;
            }
        }
        let (name, tip) = found.ok_or_else(|| Error::Other(Box::new(NoSuchRef(raw.to_vec()))))?;
        let commit = self.commit_id(commit)?;
        let db = self.inner.object_database()?;
        let mut values = Vec::new();
        let mut seen = HashSet::new();
        let entries = self
            .inner
            .read_reflog(&name, limits.max_commits)?
            .unwrap_or_default();
        for id in std::iter::once(tip).chain(entries.into_iter().map(|entry| entry.new)) {
            if id.is_null() || !seen.insert(id) {
                continue;
            }
            // Pruned or non-commit reflog values cannot be fork points.
            if let Ok((oid, _)) = db.peel(id.oid(), ObjectKind::Commit.kernel())
                && ObjectId::from(oid) == id
            {
                values.push(id);
            }
        }
        let mut roots = vec![commit];
        roots.extend(&values);
        let graph = self.commit_graph(&roots, limits)?;
        let mut bases = graph.hypothetical_bases(graph.roots[0], &graph.roots[1..]);
        bases.sort_unstable();
        Ok(bases.into_iter().find(|base| values.contains(base)))
    }

    pub(crate) fn commit_id(&self, revision: &BStr) -> Result<ObjectId, Error> {
        let refs = if revision == b"HEAD".as_slice() {
            self.inner.head_view()?
        } else {
            self.inner.lookup_view()?
        };
        let db = self.inner.object_database()?;
        let mut reader = crate::store::odb::ReadSession::new(&db);
        Ok(self
            .resolve_commit_with_refs(revision, &refs, &mut reader)?
            .into())
    }

    pub(crate) fn commit_ids(&self, revisions: &[&BStr]) -> Result<Vec<ObjectId>, Error> {
        let refs = self.inner.lookup_view()?;
        let db = self.inner.object_database()?;
        let mut reader = crate::store::odb::ReadSession::new(&db);
        revisions
            .iter()
            .map(|revision| {
                Ok(self
                    .resolve_commit_with_refs(revision, &refs, &mut reader)?
                    .into())
            })
            .collect()
    }

    pub(crate) fn resolve_commit_with_refs<
        D: std::borrow::Borrow<crate::store::odb::ObjectDatabase>,
    >(
        &self,
        revision: &BStr,
        refs: &crate::store::refs::RefView<'_>,
        reader: &mut crate::store::odb::ReadSession<D>,
    ) -> Result<rgit_kernel::oid::Oid, Error> {
        let bytes: &[u8] = revision.as_ref();
        let oid = if let Some(oid) = self.inner.resolve_name_only(bytes, refs)? {
            oid
        } else if bytes.contains(&b':') {
            self.resolve(revision)?.oid()
        } else {
            self.inner.resolve_with_refs(bytes, refs, reader)?
        };
        let (peeled, _) = reader.peel(oid, Some(ObjectKind::Commit.kernel()))?;
        Ok(peeled)
    }

    fn commit_graph(&self, roots: &[ObjectId], limits: GraphLimits) -> Result<Graph, Error> {
        let common = self.common_anchor()?;
        let mut overrides = self.parent_overrides(&common, limits)?;
        let mut objects = crate::inspection::InspectionObjects::new(self, &common)?;
        Graph::load(roots, limits, |id| {
            let (actual, data) = objects.read(id)?;
            if actual != ObjectKind::Commit {
                return Err(Error::UnexpectedKind {
                    expected: ObjectKind::Commit,
                    actual,
                });
            }
            let parents = commit_parents(&data, self.object_hash())?;
            Ok(overrides.take_parents(id, parents))
        })
    }

    /// Report whether there are shallow commit boundaries in the repository.
    pub fn is_shallow(&self) -> Result<bool, Error> {
        Ok(!read_shallow_boundaries(
            self.inner.shared(),
            self.object_hash(),
            GraphLimits::default(),
        )?
        .is_empty())
    }

    // A commit-graph or bitmap describes the stored edges only. A nonempty
    // file forces the full walk, which validates every record before use.
    pub(crate) fn has_history_overrides(
        &self,
        common: &crate::fsx::Anchor,
        limits: GraphLimits,
    ) -> Result<bool, Error> {
        Ok(common
            .lstat(b"info/grafts")?
            .is_some_and(|meta| meta.len > 0)
            || !read_shallow_boundaries(common, self.object_hash(), limits)?.is_empty())
    }

    pub(crate) fn parent_overrides(
        &self,
        common: &crate::fsx::Anchor,
        limits: GraphLimits,
    ) -> Result<ParentOverrides, Error> {
        let hash = self.object_hash();
        let shallow = read_shallow_boundaries(common, hash, limits)?;
        let mut grafts = HashMap::new();
        let mut edges = 0;
        let limit = limits
            .max_commits
            .saturating_add(limits.max_parent_links)
            .saturating_mul(66)
            .min(isize::MAX as usize);
        if let Some(bytes) = crate::store::read_optional(common, b"info/grafts", limit)? {
            let invalid = || Error::UnsupportedHistory("malformed commit grafts");
            for line in bytes.split(|&c| c == b'\n').map(<[u8]>::trim_ascii) {
                if line.is_empty() || line.starts_with(b"#") {
                    continue;
                }
                let mut ids = line
                    .split(u8::is_ascii_whitespace)
                    .filter(|s| !s.is_empty())
                    .map(|part| {
                        let id = ObjectId::from_hex(part).map_err(|_| invalid())?;
                        if id.kind() != hash || id.is_null() {
                            return Err(invalid());
                        }
                        Ok(id)
                    });
                let id = ids.next().ok_or_else(invalid)??;
                let mut parents = Vec::new();
                for parent in ids {
                    edges += 1;
                    if edges > limits.max_parent_links {
                        return Err(Error::GraphLimit {
                            resource: "graft parents",
                            limit: limits.max_parent_links,
                        });
                    }
                    let parent = parent?;
                    if parent == id {
                        return Err(invalid());
                    }
                    parents.push(parent);
                }
                if grafts.len() >= limits.max_commits {
                    return Err(Error::GraphLimit {
                        resource: "grafts",
                        limit: limits.max_commits,
                    });
                }
                grafts.entry(id).or_insert(parents);
            }
        }
        Ok(ParentOverrides { shallow, grafts })
    }

    // Callers that only understand shallow cuts must still refuse grafts.
    pub(crate) fn history_boundaries(
        &self,
        common: &crate::fsx::Anchor,
        limits: GraphLimits,
    ) -> Result<HashSet<ObjectId>, Error> {
        if common
            .lstat(b"info/grafts")?
            .is_some_and(|meta| meta.len > 0)
        {
            return Err(Error::UnsupportedHistory("commit grafts"));
        }
        read_shallow_boundaries(common, self.object_hash(), limits)
    }
}

pub(crate) struct ParentOverrides {
    shallow: HashSet<ObjectId>,
    grafts: HashMap<ObjectId, Vec<ObjectId>>,
}

impl ParentOverrides {
    pub(crate) fn shallow_only(shallow: HashSet<ObjectId>) -> Self {
        Self {
            shallow,
            grafts: HashMap::new(),
        }
    }

    pub(crate) fn is_shallow(&self, id: ObjectId) -> bool {
        self.shallow.contains(&id)
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.shallow.is_empty() && self.grafts.is_empty()
    }

    /// Each walk interns a commit once. Move the graft into the node so
    /// the walk never retains a second copy of its parent list.
    pub(crate) fn take_parents(&mut self, id: ObjectId, stored: Vec<ObjectId>) -> Vec<ObjectId> {
        if self.is_shallow(id) {
            Vec::new()
        } else {
            self.grafts.remove(&id).unwrap_or(stored)
        }
    }
}

pub(crate) fn read_shallow_boundaries(
    common: &crate::fsx::Anchor,
    hash: HashKind,
    limits: GraphLimits,
) -> Result<HashSet<ObjectId>, Error> {
    let file = match common.open_read(b"shallow") {
        Ok((file, _)) => file,
        Err(Error::Io(error)) if error.kind() == std::io::ErrorKind::NotFound => {
            return Ok(HashSet::new());
        }
        Err(error) => return Err(error),
    };
    // Enough for one SHA-256 ID plus CRLF per permitted record. Reading
    // through a capped handle also bounds a concurrently growing file.
    let max_bytes = limits.max_commits.saturating_mul(66);
    let mut bytes = Vec::new();
    file.take(
        u64::try_from(max_bytes)
            .unwrap_or(u64::MAX)
            .saturating_add(1),
    )
    .read_to_end(&mut bytes)?;
    if bytes.len() > max_bytes {
        return Err(Error::GraphLimit {
            resource: "shallow bytes",
            limit: max_bytes,
        });
    }
    let mut result = HashSet::new();
    for (index, line) in bytes.lines().enumerate() {
        if index >= limits.max_commits {
            return Err(Error::GraphLimit {
                resource: "shallow records",
                limit: limits.max_commits,
            });
        }
        let id = ObjectId::from_hex(line).map_err(|_| Error::InvalidShallow)?;
        if id.kind() != hash || id.is_null() {
            return Err(Error::InvalidShallow);
        }
        result.insert(id);
    }
    Ok(result)
}

pub(crate) fn commit_parents(data: &[u8], hash: HashKind) -> Result<Vec<ObjectId>, Error> {
    let mut headers = data.lines();
    object_link_line(headers.next().unwrap_or_default(), b"tree ", hash)?;
    let mut parents = Vec::new();
    for header in &mut headers {
        if !header.starts_with(b"parent ") {
            if header.starts_with(b"author ")
                && headers
                    .next()
                    .is_some_and(|line| line.starts_with(b"committer "))
            {
                return Ok(parents);
            }
            break;
        }
        parents.push(object_link_line(header, b"parent ", hash)?);
    }
    Err(store_corrupt("Malformed commit identity headers"))
}

/// `merge-base --fork-point` named a reference that does not exist.
#[derive(Debug)]
pub struct NoSuchRef(pub Vec<u8>);

#[derive(Clone, Copy, Eq, Hash, PartialEq)]
enum ResolvedTip {
    Graph(u32),
    Object(ObjectId),
}

/// Allocate one 512-byte block for each touched group of 4096 rows.
struct VisitedPositions(Vec<Option<crate::store::commit_graph::BitSet>>);

impl VisitedPositions {
    fn new(graph_len: usize) -> Self {
        Self(vec![None; graph_len.div_ceil(4096)])
    }

    fn insert(&mut self, pos: u32) -> bool {
        self.0[pos as usize / 4096]
            .get_or_insert_with(|| crate::store::commit_graph::BitSet::with_bits(4096))
            .insert(pos % 4096)
    }

    fn contains(&self, pos: u32) -> bool {
        self.0[pos as usize / 4096]
            .as_ref()
            .is_some_and(|bits| bits.contains(pos % 4096))
    }
}

fn independent_in_walk_graph(
    graph: &crate::store::commit_graph::WalkGraph,
    roots: &[u32],
    limits: GraphLimits,
) -> Result<(Vec<ObjectId>, Vec<u32>), Error> {
    let mut unique = Vec::with_capacity(roots.len());
    let mut seen_root = HashSet::with_capacity(roots.len());
    let mut min_gen = u64::MAX;
    for &pos in roots {
        if seen_root.insert(pos) {
            if unique.len() >= limits.max_commits {
                return Err(Error::GraphLimit {
                    resource: "commits",
                    limit: limits.max_commits,
                });
            }
            unique.push(pos);
            min_gen = min_gen.min(graph.generation(pos));
        }
    }
    if unique.len() <= 1 {
        let checked = unique.clone();
        let out = unique.into_iter().map(|p| graph.id(p).into()).collect();
        return Ok((out, checked));
    }
    let mut remaining_tips: HashSet<u32> = unique.iter().copied().collect();
    let mut below = VisitedPositions::new(graph.len());
    let mut checked = unique.clone();
    let mut pending = BinaryHeap::new();
    let mut visited_count = unique.len();
    let mut edge_count = 0usize;
    for &u in &unique {
        let parents = graph.parents(u);
        edge_count = edge_count.saturating_add(parents.len());
        if edge_count > limits.max_parent_links {
            return Err(Error::GraphLimit {
                resource: "parent links",
                limit: limits.max_parent_links,
            });
        }
        for &parent in parents.iter() {
            let g = graph.generation(parent);
            if g < min_gen {
                crate::store::bump_graph_pruned_edges(1);
                continue;
            }
            if below.insert(parent) {
                if !seen_root.contains(&parent) {
                    visited_count += 1;
                    if visited_count > limits.max_commits {
                        return Err(Error::GraphLimit {
                            resource: "commits",
                            limit: limits.max_commits,
                        });
                    }
                    checked.push(parent);
                }
                pending.push((g, parent));
            }
        }
    }
    expand_walk_graph_below(
        graph,
        &mut pending,
        &mut below,
        &seen_root,
        &mut remaining_tips,
        &mut min_gen,
        &mut visited_count,
        &mut edge_count,
        &mut checked,
        limits,
    )?;
    let out = unique
        .into_iter()
        .filter(|&pos| !below.contains(pos))
        .map(|pos| graph.id(pos).into())
        .collect();
    Ok((out, checked))
}

fn independent_mixed_walk_graph<D: std::borrow::Borrow<crate::store::odb::ObjectDatabase>>(
    graph: &crate::store::commit_graph::WalkGraph,
    roots: &[ResolvedTip],
    reader: &mut crate::store::odb::ReadSession<D>,
    hash: HashKind,
    limits: GraphLimits,
) -> Result<(Vec<ObjectId>, Vec<u32>), Error> {
    let mut unique = Vec::with_capacity(roots.len());
    let mut seen_tips = HashSet::with_capacity(roots.len());
    let mut seen_graph_roots = HashSet::new();
    let mut seen_obj_roots = HashSet::new();
    let mut remaining_graph_tips = HashSet::new();
    let mut min_gen = u64::MAX;
    let mut checked = Vec::new();
    for &tip in roots {
        if seen_tips.insert(tip) {
            if unique.len() >= limits.max_commits {
                return Err(Error::GraphLimit {
                    resource: "commits",
                    limit: limits.max_commits,
                });
            }
            unique.push(tip);
            match tip {
                ResolvedTip::Graph(pos) => {
                    seen_graph_roots.insert(pos);
                    remaining_graph_tips.insert(pos);
                    checked.push(pos);
                    min_gen = min_gen.min(graph.generation(pos));
                }
                ResolvedTip::Object(id) => {
                    seen_obj_roots.insert(id);
                }
            }
        }
    }
    if unique.len() <= 1 {
        let out = unique
            .into_iter()
            .map(|tip| match tip {
                ResolvedTip::Graph(pos) => graph.id(pos).into(),
                ResolvedTip::Object(id) => id,
            })
            .collect();
        return Ok((out, checked));
    }
    let mut below_obj = HashSet::new();
    let mut below_pos = VisitedPositions::new(graph.len());
    let mut pending_obj = Vec::new();
    let mut pending_pos = BinaryHeap::new();
    let mut visited_count = unique.len();
    let mut edge_count = 0usize;

    let read_odb_parents = |id: ObjectId,
                            reader: &mut crate::store::odb::ReadSession<D>|
     -> Result<Vec<ObjectId>, Error> {
        let object = reader.read(id.oid())?;
        let actual = ObjectKind::from(object.kind);
        if actual != ObjectKind::Commit {
            return Err(Error::UnexpectedKind {
                expected: ObjectKind::Commit,
                actual,
            });
        }
        commit_parents(&object.data, hash)
    };

    // Seed strict ancestors from immediate parents of every unique tip.
    for &tip in &unique {
        match tip {
            ResolvedTip::Graph(pos) => {
                if remaining_graph_tips.is_empty() {
                    continue;
                }
                let parents = graph.parents(pos);
                edge_count = edge_count.saturating_add(parents.len());
                if edge_count > limits.max_parent_links {
                    return Err(Error::GraphLimit {
                        resource: "parent links",
                        limit: limits.max_parent_links,
                    });
                }
                for &parent in parents.iter() {
                    let g = graph.generation(parent);
                    if g < min_gen {
                        crate::store::bump_graph_pruned_edges(1);
                        continue;
                    }
                    if below_pos.insert(parent) {
                        if !seen_graph_roots.contains(&parent) {
                            visited_count += 1;
                            if visited_count > limits.max_commits {
                                return Err(Error::GraphLimit {
                                    resource: "commits",
                                    limit: limits.max_commits,
                                });
                            }
                            checked.push(parent);
                        }
                        pending_pos.push((g, parent));
                    }
                }
            }
            ResolvedTip::Object(id) => {
                let parents = read_odb_parents(id, reader)?;
                edge_count = edge_count.saturating_add(parents.len());
                if edge_count > limits.max_parent_links {
                    return Err(Error::GraphLimit {
                        resource: "parent links",
                        limit: limits.max_parent_links,
                    });
                }
                for parent in parents {
                    if let Some(pos) = graph.position(parent.oid()) {
                        let g = graph.generation(pos);
                        if remaining_graph_tips.is_empty() || g < min_gen {
                            crate::store::bump_graph_pruned_edges(1);
                            continue;
                        }
                        if below_pos.insert(pos) {
                            if !seen_graph_roots.contains(&pos) {
                                visited_count += 1;
                                if visited_count > limits.max_commits {
                                    return Err(Error::GraphLimit {
                                        resource: "commits",
                                        limit: limits.max_commits,
                                    });
                                }
                                checked.push(pos);
                            }
                            pending_pos.push((g, pos));
                        }
                    } else if below_obj.insert(parent) {
                        if !seen_obj_roots.contains(&parent) {
                            visited_count += 1;
                            if visited_count > limits.max_commits {
                                return Err(Error::GraphLimit {
                                    resource: "commits",
                                    limit: limits.max_commits,
                                });
                            }
                        }
                        pending_obj.push(parent);
                    }
                }
            }
        }
    }

    // Expand all ungraphed commits first; whenever an edge enters the
    // commit-graph, hand off to the generation-pruned WalkGraph queue.
    while let Some(id) = pending_obj.pop() {
        let parents = read_odb_parents(id, reader)?;
        edge_count = edge_count.saturating_add(parents.len());
        if edge_count > limits.max_parent_links {
            return Err(Error::GraphLimit {
                resource: "parent links",
                limit: limits.max_parent_links,
            });
        }
        for parent in parents {
            if let Some(pos) = graph.position(parent.oid()) {
                let g = graph.generation(pos);
                if remaining_graph_tips.is_empty() || g < min_gen {
                    crate::store::bump_graph_pruned_edges(1);
                    continue;
                }
                if below_pos.insert(pos) {
                    if !seen_graph_roots.contains(&pos) {
                        visited_count += 1;
                        if visited_count > limits.max_commits {
                            return Err(Error::GraphLimit {
                                resource: "commits",
                                limit: limits.max_commits,
                            });
                        }
                        checked.push(pos);
                    }
                    pending_pos.push((g, pos));
                }
            } else if below_obj.insert(parent) {
                if !seen_obj_roots.contains(&parent) {
                    visited_count += 1;
                    if visited_count > limits.max_commits {
                        return Err(Error::GraphLimit {
                            resource: "commits",
                            limit: limits.max_commits,
                        });
                    }
                }
                pending_obj.push(parent);
            }
        }
    }

    if !remaining_graph_tips.is_empty() {
        expand_walk_graph_below(
            graph,
            &mut pending_pos,
            &mut below_pos,
            &seen_graph_roots,
            &mut remaining_graph_tips,
            &mut min_gen,
            &mut visited_count,
            &mut edge_count,
            &mut checked,
            limits,
        )?;
    }

    let out = unique
        .into_iter()
        .filter(|tip| match *tip {
            ResolvedTip::Graph(pos) => !below_pos.contains(pos),
            ResolvedTip::Object(id) => !below_obj.contains(&id),
        })
        .map(|tip| match tip {
            ResolvedTip::Graph(pos) => graph.id(pos).into(),
            ResolvedTip::Object(id) => id,
        })
        .collect();
    Ok((out, checked))
}

#[allow(clippy::too_many_arguments)]
fn expand_walk_graph_below(
    graph: &crate::store::commit_graph::WalkGraph,
    pending: &mut BinaryHeap<(u64, u32)>,
    below: &mut VisitedPositions,
    seen_root: &HashSet<u32>,
    remaining_tips: &mut HashSet<u32>,
    min_gen: &mut u64,
    visited_count: &mut usize,
    edge_count: &mut usize,
    checked: &mut Vec<u32>,
    limits: GraphLimits,
) -> Result<(), Error> {
    let strict_gen = graph.uses_v2();
    let max_level = crate::store::commit_graph::MAX_LEVEL;
    while let Some((g, node)) = pending.pop() {
        if g < *min_gen {
            crate::store::bump_graph_pruned_edges(pending.len() + 1);
            break;
        }
        crate::store::bump_graph_visited_nodes();
        if remaining_tips.remove(&node) {
            if remaining_tips.is_empty() {
                break;
            }
            if g == *min_gen {
                *min_gen = remaining_tips
                    .iter()
                    .map(|&p| graph.generation(p))
                    .min()
                    .unwrap_or(u64::MAX);
                if g < *min_gen {
                    crate::store::bump_graph_pruned_edges(pending.len() + 1);
                    break;
                }
            }
        }
        let parents = graph.parents(node);
        if g <= *min_gen && (strict_gen || g < max_level) {
            if !parents.is_empty() {
                crate::store::bump_graph_pruned_edges(parents.len());
            }
            continue;
        }
        *edge_count = edge_count.saturating_add(parents.len());
        if *edge_count > limits.max_parent_links {
            return Err(Error::GraphLimit {
                resource: "parent links",
                limit: limits.max_parent_links,
            });
        }
        for &parent in parents.iter() {
            let pg = graph.generation(parent);
            if pg < *min_gen {
                crate::store::bump_graph_pruned_edges(1);
                continue;
            }
            if below.insert(parent) {
                if !seen_root.contains(&parent) {
                    *visited_count += 1;
                    if *visited_count > limits.max_commits {
                        return Err(Error::GraphLimit {
                            resource: "commits",
                            limit: limits.max_commits,
                        });
                    }
                    checked.push(parent);
                }
                pending.push((pg, parent));
            }
        }
    }
    Ok(())
}

impl std::fmt::Display for NoSuchRef {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "No such ref: '{}'", self.0.as_bstr())
    }
}

impl std::error::Error for NoSuchRef {}

impl Graph {
    fn load(
        roots: &[ObjectId],
        limits: GraphLimits,
        mut parents: impl FnMut(ObjectId) -> Result<Vec<ObjectId>, Error>,
    ) -> Result<Self, Error> {
        let mut nodes = Vec::new();
        let mut indices = HashMap::new();
        let mut root_indices = Vec::new();
        for &id in roots {
            root_indices.push(Self::intern(id, limits, &mut nodes, &mut indices)?);
        }
        let mut edges = Vec::new();
        let mut offsets = vec![0];
        let mut next = 0;
        while next < nodes.len() {
            let parent_ids = parents(nodes[next])?;
            if parent_ids.len() > limits.max_parent_links.saturating_sub(edges.len()) {
                return Err(Error::GraphLimit {
                    resource: "parent links",
                    limit: limits.max_parent_links,
                });
            }
            for id in parent_ids {
                edges.push(Self::intern(id, limits, &mut nodes, &mut indices)?);
            }
            offsets.push(edges.len());
            next += 1;
        }
        Ok(Self {
            nodes,
            roots: root_indices,
            offsets,
            parents: edges,
        })
    }

    fn dag(&self) -> Result<Dag<'_>, Error> {
        Dag::new(&self.offsets, &self.parents).map_err(|error| match error {
            KernelError::Cycle => Error::GraphCycle,
            other => other.into(),
        })
    }

    fn intern(
        id: ObjectId,
        limits: GraphLimits,
        nodes: &mut Vec<ObjectId>,
        indices: &mut HashMap<ObjectId, usize>,
    ) -> Result<usize, Error> {
        if let Some(&index) = indices.get(&id) {
            return Ok(index);
        }
        if nodes.len() >= limits.max_commits {
            return Err(Error::GraphLimit {
                resource: "commits",
                limit: limits.max_commits,
            });
        }
        let index = nodes.len();
        nodes.push(id);
        indices.insert(id, index);
        Ok(index)
    }

    fn reach(&self, mut pending: Vec<usize>) -> Vec<bool> {
        let mut reached = vec![false; self.nodes.len()];
        while let Some(node) = pending.pop() {
            #[cfg(test)]
            REACH_POPS.set(REACH_POPS.get() + 1);
            if !reached[node] {
                reached[node] = true;
                pending
                    .extend_from_slice(&self.parents[self.offsets[node]..self.offsets[node + 1]]);
            }
        }
        reached
    }

    /// Maximal elements of `ancestors(first) ∩ ancestors(others)`. The
    /// intersection is closed under ancestry, so its maximal elements are
    /// exactly its members with no child inside it.
    fn hypothetical_bases_index(&self, first: usize, others: &[usize]) -> Vec<usize> {
        let left = self.reach(vec![first]);
        let right = self.reach(others.to_vec());
        let common: Vec<bool> = left.iter().zip(&right).map(|(l, r)| *l && *r).collect();
        let mut covered = vec![false; self.nodes.len()];
        for (node, _) in common.iter().enumerate().filter(|(_, inside)| **inside) {
            for &parent in &self.parents[self.offsets[node]..self.offsets[node + 1]] {
                covered[parent] = true;
            }
        }
        (0..self.nodes.len())
            .filter(|&node| common[node] && !covered[node])
            .collect()
    }

    fn hypothetical_bases(&self, first: usize, others: &[usize]) -> Vec<ObjectId> {
        self.hypothetical_bases_index(first, others)
            .into_iter()
            .map(|index| self.nodes[index])
            .collect()
    }

    /// Remove duplicates and every member reachable from another member,
    /// keeping first-seen order.
    fn independent(&self, members: &[usize]) -> Vec<usize> {
        // The union of the strict ancestor sets is the closure of all
        // immediate parents. Share a single visited bitmap across the tips.
        let mut seen = vec![false; self.nodes.len()];
        let mut unique = Vec::new();
        let mut parents = Vec::new();
        for &member in members {
            if !seen[member] {
                seen[member] = true;
                unique.push(member);
                parents.extend_from_slice(
                    &self.parents[self.offsets[member]..self.offsets[member + 1]],
                );
            }
        }
        let below = self.reach(parents);
        unique
            .into_iter()
            .filter(|&member| !below[member])
            .collect()
    }

    fn merge_bases(&self) -> Result<Vec<ObjectId>, Error> {
        let result: Vec<_> = self
            .dag()?
            .merge_base_all(self.roots[0], self.roots[1])?
            .into_iter()
            .map(|index| self.nodes[index])
            .collect();
        Ok(result)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn id(value: u8) -> Result<ObjectId, Error> {
        ObjectId::from_hex(format!("{value:040x}").as_bytes()).map_err(|_| Error::InvalidShallow)
    }

    #[test]
    fn million_row_graph_queries() -> Result<(), Box<dyn std::error::Error>> {
        use crate::write::{CommitRequest, InitOptions, Signature};
        use rgit_kernel::commit_graph::{append_chunks, fanout};
        let root = tempfile::tempdir()?;
        let repo = crate::write::init(root.path(), &InitOptions::default())?;
        let tree = repo.mktree(b"", false, false)?;
        let commit = |parents: &[ObjectId], seconds| {
            let identity = Signature {
                name: b"Oracle".to_vec(),
                email: b"test@example.org".to_vec(),
                seconds,
                offset_minutes: 0,
            };
            repo.commit_tree(
                tree,
                parents,
                &CommitRequest {
                    message: b"fixture\n".to_vec(),
                    author: identity.clone(),
                    committer: identity,
                    allow_empty: true,
                },
            )
        };
        let base = commit(&[], 1)?;
        let tip = commit(&[base], 2)?;
        // Independent wire fixture. A synthetic chain precedes two real
        // objects, so the public queries must resolve positions above 1M.
        const N: u32 = 1_000_001;
        const NONE: u32 = 0x7000_0000;
        let mut ids = Vec::with_capacity((N as usize + 2) * 20);
        let mut rows = Vec::with_capacity((N as usize + 2) * 36);
        let mut row = |parent: u32, level: u32| {
            rows.extend_from_slice(tree.as_slice());
            for value in [parent, NONE, level << 2, level] {
                rows.extend_from_slice(&value.to_be_bytes());
            }
        };
        for i in 0..N {
            ids.extend_from_slice(&[0; 16]);
            ids.extend_from_slice(&(i + 1).to_be_bytes());
            row(i.checked_sub(1).unwrap_or(NONE), i + 1);
        }
        let mut real = [base, tip];
        real.sort_unstable();
        for id in real {
            ids.extend_from_slice(id.as_slice());
            if id == base {
                row(NONE, 1);
            } else {
                row(N + u32::from(base > tip), 2);
            }
        }
        let mut bytes = b"CGPH\x01\x01\x03\x00".to_vec();
        append_chunks(
            &mut bytes,
            &[
                (*b"OIDF", &fanout(&ids, 20).map_err(Error::from)?),
                (*b"OIDL", &ids),
                (*b"CDAT", &rows),
            ],
        );
        drop((ids, rows));
        let mut checksum = crate::store::loose::Checksum::new(repo.object_hash());
        checksum.update(&bytes);
        bytes.extend_from_slice(checksum.finish()?.as_bytes());
        let info = root.path().join(".git/objects/info");
        std::fs::create_dir_all(&info)?;
        std::fs::write(info.join("commit-graph"), bytes)?;
        let objects = repo.common_anchor()?.sub(b"objects")?;
        let graph = WalkGraph::load(&objects, repo.object_hash())?.ok_or("graph missing")?;
        assert_eq!(graph.len(), N as usize + 2);
        let limits = GraphLimits::default();
        for end in [N / 4, N / 2, N - 1] {
            let mut paint = Paint::default();
            assert_eq!(
                paint.bases(&graph, &[(end, 1), (end - 2, 2)], limits, |_, _| Ok(true))?,
                Some(vec![end - 2])
            );
            assert_eq!(paint.rows, 3);
            assert!(paint.slabs.iter().flatten().count() <= 2);
        }
        let mut paint = Paint::default();
        assert_eq!(
            paint.bases(&graph, &[(N - 1, 1), (0, 2)], limits, |_, _| Ok(true))?,
            Some(vec![0])
        );
        assert_eq!(paint.rows, N as usize);
        drop(graph);
        let (tip, base) = (tip.to_string(), base.to_string());
        let tips = [BStr::new(&tip), BStr::new(&base)];
        assert_eq!(
            repo.rev_list_count(&tips[..1], &Default::default(), limits)?,
            Some(2)
        );
        assert_eq!(
            repo.painted_bases(&repo.commit_ids(&tips)?, limits)?,
            Some(vec![repo.commit_id(tips[1])?])
        );
        Ok(())
    }

    #[test]
    fn graph_limits_and_cycles_are_errors() -> Result<(), Error> {
        let a = id(1)?;
        let b = id(2)?;
        let graph = |limits| {
            Graph::load(&[a], limits, |node| {
                Ok(if node == a { vec![b] } else { vec![] })
            })
        };
        assert!(matches!(
            graph(GraphLimits {
                max_commits: 1,
                max_parent_links: 4
            }),
            Err(Error::GraphLimit {
                resource: "commits",
                ..
            })
        ));
        assert!(matches!(
            graph(GraphLimits {
                max_commits: 4,
                max_parent_links: 0
            }),
            Err(Error::GraphLimit {
                resource: "parent links",
                ..
            })
        ));
        assert!(matches!(
            Graph::load(&[a], GraphLimits::default(), |_| Ok(vec![a]))?.dag(),
            Err(Error::GraphCycle)
        ));
        Ok(())
    }

    #[test]
    fn deep_history_uses_no_recursion() -> Result<(), Error> {
        let depth = 20_000u32;
        let last = ObjectId::from_hex(format!("{depth:040x}").as_bytes())
            .map_err(|_| Error::InvalidShallow)?;
        let graph = Graph::load(&[last], GraphLimits::default(), |node| {
            let n = u32::from_str_radix(&node.to_string()[32..], 16)
                .map_err(|_| Error::InvalidShallow)?;
            if n == 0 {
                Ok(vec![])
            } else {
                Ok(vec![
                    ObjectId::from_hex(format!("{:040x}", n - 1).as_bytes())
                        .map_err(|_| Error::InvalidShallow)?,
                ])
            }
        })?;
        assert_eq!(graph.nodes.len(), depth as usize + 1);
        Ok(())
    }

    #[test]
    fn generation_pruned_ancestry_work_is_constant_and_matches_full_walk()
    -> Result<(), Box<dyn std::error::Error>> {
        use crate::maintenance::{CommitGraphOptions, SplitStrategy};
        use crate::write::{CommitRequest, InitOptions, RefExpectation, RefUpdate, Signature};
        for split in [None, Some(SplitStrategy::NoMerge)] {
            let mut work = Vec::new();
            for n in [16usize, 64, 256] {
                let root = tempfile::tempdir()?;
                let repo = crate::write::init(root.path(), &InitOptions::default())?;
                let blob = repo.write_blob(b"fixture\n")?;
                let tree = repo.mktree(
                    format!("100644 blob {blob}\tfile\n").as_bytes(),
                    false,
                    false,
                )?;
                let request = |seconds| {
                    let identity = Signature {
                        name: b"Oracle".to_vec(),
                        email: b"oracle@example.invalid".to_vec(),
                        seconds,
                        offset_minutes: 0,
                    };
                    CommitRequest {
                        message: b"step\n".to_vec(),
                        author: identity.clone(),
                        committer: identity,
                        allow_empty: true,
                    }
                };
                let mut chain = Vec::new();
                for i in 0..n {
                    let parents: Vec<_> = chain.last().copied().into_iter().collect();
                    chain.push(repo.commit_tree(
                        tree,
                        &parents,
                        &request(1_700_000_000 + i as i64),
                    )?);
                }
                let side = repo.commit_tree(tree, &[chain[n - 3]], &request(1_600_000_000))?;
                for (name, id) in [("refs/heads/main", chain[n - 1]), ("refs/heads/side", side)] {
                    repo.update_ref(&RefUpdate {
                        name: name.as_bytes().to_vec(),
                        new: id,
                        expected: RefExpectation::MustNotExist,
                        log: None,
                    })?;
                }
                let full = (
                    repo.is_ancestor(
                        BStr::new(b"side"),
                        BStr::new(b"main"),
                        GraphLimits::default(),
                    )?,
                    repo.is_ancestor(
                        BStr::new(&chain[0].to_string()),
                        BStr::new(b"main"),
                        GraphLimits::default(),
                    )?,
                );
                let outcome = repo.write_commit_graph_with(&CommitGraphOptions {
                    split,
                    ..Default::default()
                })?;
                assert!(outcome.generation_v2);
                GENERATION_VISITS.set(0);
                let pruned = repo.is_ancestor(
                    BStr::new(b"side"),
                    BStr::new(b"main"),
                    GraphLimits::default(),
                )?;
                work.push(GENERATION_VISITS.get());
                let reachable = repo.is_ancestor(
                    BStr::new(&chain[0].to_string()),
                    BStr::new(b"main"),
                    GraphLimits::default(),
                )?;
                assert_eq!((pruned, reachable), full);
                assert_eq!(full, (false, true));

                // A graph whose rows disagree with the objects is not trusted:
                // claim every commit is a root and expect the parent walk.
                if split.is_none() && n == 16 {
                    let mut fake: Vec<_> = chain
                        .iter()
                        .chain([&side])
                        .enumerate()
                        .map(|(i, id)| rgit_kernel::commit_graph::Commit {
                            id: id.oid(),
                            tree: tree.oid(),
                            parents: Vec::new(),
                            time: 1_700_000_000 + i as u64,
                        })
                        .collect();
                    fake.sort_by_key(|commit| commit.id);
                    let bytes = crate::store::commit_graph::Graph::default().encode_layer(
                        repo.object_hash(),
                        &fake,
                        true,
                        None,
                    )?;
                    let path = root.path().join(".git/objects/info/commit-graph");
                    std::fs::remove_file(&path)?;
                    std::fs::write(&path, bytes)?;
                    assert!(repo.is_ancestor(
                        BStr::new(&chain[0].to_string()),
                        BStr::new(b"main"),
                        GraphLimits::default()
                    )?);
                }
            }
            eprintln!("generation-pruned ancestry visits at n, 4n, 16n: {work:?}");
            assert!(
                work.iter().all(|&visits| visits == work[0] && visits <= 3),
                "{work:?}"
            );
        }
        Ok(())
    }
}

#[cfg(test)]
std::thread_local! {static REACH_POPS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };}

#[test]
fn scaling_independent_shared_history() -> Result<(), Error> {
    // Every tip shares the same long chain. Include a redundant ancestor and
    // duplicated tips to check that the surviving input order is stable.
    let work = |n: usize| -> Result<usize, Error> {
        let nodes = (0..2 * n)
            .map(|i| {
                ObjectId::from_hex(format!("{i:040x}").as_bytes())
                    .map_err(|_| Error::InvalidShallow)
            })
            .collect::<Result<Vec<_>, _>>()?;
        let graph = Graph {
            nodes,
            roots: Vec::new(),
            offsets: (0..=2 * n).map(|i| i.saturating_sub(1)).collect(),
            parents: (1..2 * n).map(|i| i.min(n) - 1).collect(),
        };
        let tips: Vec<_> = (n..2 * n).rev().collect();
        let members = [tips.as_slice(), &[n - 1], tips.as_slice()].concat();
        REACH_POPS.set(0);
        assert_eq!(graph.independent(&members), tips);
        Ok(REACH_POPS.get())
    };
    crate::tenfold_budget("shared ancestry pops", work(100)?, work(1000)?, 12);
    Ok(())
}
