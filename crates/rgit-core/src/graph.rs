//! Verified generations prune ancestry and order merge-base painting (ADR 0002).
//! Shallow cuts and grafts always use the full walk with effective parents.

use std::cmp::Reverse;
use std::collections::{BinaryHeap, HashMap, HashSet};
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
    /// Commits the commit-graph-free ODB frontier walk decoded (scaling oracle).
    pub(crate) static ODB_FRONTIER_VISITS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

struct Graph {
    nodes: Vec<ObjectId>,
    roots: Vec<usize>,
    offsets: Vec<usize>,
    parents: Vec<usize>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum BaseOrder {
    ByDate,
    FirstPainted,
}

/// One byte per touched position, with no allocation for untouched slabs.
#[derive(Default)]
struct Paint {
    slabs: Vec<Option<Box<[u8; 1024]>>>,
    touched: Vec<u32>,
    pending: BinaryHeap<(u64, i64, Reverse<usize>, u32)>,
    live: [usize; 2],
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
    fn reset(&mut self) {
        for pos in self.touched.drain(..) {
            if let Some(slab) = &mut self.slabs[pos as usize / 1024] {
                slab[pos as usize % 1024] = 0;
            }
        }
        self.pending.clear();
        self.live = [0, 0];
    }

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
            self.touched.push(pos);
            charge(&mut self.rows, 1, "commits", limits.max_commits)?;
            let (rank, time) = graph.rank_and_time(pos);
            self.pending.push((rank, time, Reverse(self.rows), pos));
        }
        let next = *flags | bits;
        for (count, side) in self.live.iter_mut().zip([1, 2]) {
            // A covered row cannot contribute a new base on either side.
            let live = |flags: u8| usize::from(flags & (COVERED | side) == side);
            *count = *count - live(*flags) + live(next);
        }
        *flags = next;
        Ok(true)
    }

    // Strictly descending generations ensure all child colors arrive before
    // a row is popped. If a visited edge violates this order, give up
    // instead of counting a row twice. Covered rows must
    // still propagate while both sides have live rows, or a redundant
    // older common ancestor might escape. Once either side runs out, all
    // further intersections are ancestors of an already collected base.
    fn bases(
        &mut self,
        graph: &WalkGraph,
        seeds: &[(u32, u8)],
        limits: GraphLimits,
    ) -> Result<Option<Vec<u32>>, Error> {
        for &(pos, bits) in seeds {
            if !self.mark(graph, pos, bits, limits)? {
                return Ok(None);
            }
        }
        let mut bases = Vec::new();
        while !self.live.contains(&0) {
            let Some((_, _, _, pos)) = self.pending.pop() else {
                return Ok(None);
            };
            let Some(slab) = &mut self.slabs[pos as usize / 1024] else {
                return Ok(None);
            };
            let mut flags = std::mem::replace(&mut slab[pos as usize % 1024], POPPED);
            let base = flags == BOTH;
            if flags & COVERED == 0 {
                for (count, side) in self.live.iter_mut().zip([1, 2]) {
                    *count -= usize::from(flags & side != 0);
                }
                if base {
                    bases.push(pos);
                    flags = COVERED;
                }
            }
            crate::store::bump_graph_visited_nodes();
            // Decoding the row checks its generation against its parents,
            // also for the last base, whose edges are not followed.
            let parents = graph.parents(pos);
            self.charge_links(parents.len(), limits)?;
            if base && self.live.contains(&0) {
                break;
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

/// The commits of a symmetric range, newest first.
#[derive(Default)]
pub(crate) struct SymmetricListing {
    /// Empty when the caller asked only for counts.
    pub(crate) commits: Vec<crate::rev_list::ListedCommit>,
    /// Graph rows of `commits`, in the same order.
    pub(crate) listed: Vec<u32>,
    /// Selected commits on the left and the right side.
    pub(crate) counts: [usize; 2],
}

/// Bounded generation-ordered painted walk for `(ahead, behind)` counts over a
/// verified commit-graph. Stops as soon as zero single-color commits remain in
/// the priority queue, touching only `O(ahead + behind)` rows.
fn paint_ahead_behind_graph(
    graph: &WalkGraph,
    left: u32,
    right: u32,
    limits: GraphLimits,
) -> Result<Option<(usize, usize, Vec<u32>)>, Error> {
    const COMMON: u8 = BOTH | COVERED;
    let mut slabs: Vec<Option<Box<[u8; 1024]>>> = Vec::new();
    let mut pending: BinaryHeap<(u64, i64, Reverse<usize>, u32)> = BinaryHeap::new();
    let mut live_uncommon = 0usize;
    let mut rows = 0usize;
    let mut links = 0usize;
    let mut visited = Vec::new();

    let mark = |slabs: &mut Vec<Option<Box<[u8; 1024]>>>,
                pending: &mut BinaryHeap<(u64, i64, Reverse<usize>, u32)>,
                live_uncommon: &mut usize,
                rows: &mut usize,
                pos: u32,
                bits: u8|
     -> Result<bool, Error> {
        let slab = pos as usize / 1024;
        if slabs.len() <= slab {
            slabs.resize_with(slab + 1, || None);
        }
        let slot = &mut slabs[slab].get_or_insert_with(|| Box::new([0; 1024]))[pos as usize % 1024];
        if *slot & POPPED != 0 {
            return Ok(false);
        }
        if !graph.uses_v2() && graph.level(pos) == crate::store::commit_graph::MAX_LEVEL {
            return Ok(false);
        }
        let prev = *slot;
        if prev == 0 {
            charge(rows, 1, "commits", limits.max_commits)?;
            let (rank, time) = graph.rank_and_time(pos);
            pending.push((rank, time, Reverse(*rows), pos));
        }
        let mut next = prev | bits;
        if next & BOTH == BOTH {
            next |= COMMON;
        }
        let was_live = prev != 0 && (prev & COVERED) == 0;
        let is_live = next != 0 && (next & COVERED) == 0;
        *live_uncommon = *live_uncommon - usize::from(was_live) + usize::from(is_live);
        *slot = next;
        Ok(true)
    };

    if !mark(
        &mut slabs,
        &mut pending,
        &mut live_uncommon,
        &mut rows,
        left,
        1,
    )? || !mark(
        &mut slabs,
        &mut pending,
        &mut live_uncommon,
        &mut rows,
        right,
        2,
    )? {
        return Ok(None);
    }

    let mut ahead = 0usize;
    let mut behind = 0usize;
    while live_uncommon > 0 {
        let Some((_, _, _, pos)) = pending.pop() else {
            return Ok(None);
        };
        let Some(slab) = &mut slabs[pos as usize / 1024] else {
            return Ok(None);
        };
        let flags = slab[pos as usize % 1024];
        slab[pos as usize % 1024] = flags | POPPED;
        visited.push(pos);
        crate::store::bump_graph_visited_nodes();
        if flags & COVERED == 0 {
            live_uncommon -= 1;
        }
        let out_bits = if flags & COVERED != 0 {
            COMMON
        } else if flags == 1 {
            ahead += 1;
            1
        } else if flags == 2 {
            behind += 1;
            2
        } else {
            COMMON
        };
        let parents = graph.parents(pos);
        charge(
            &mut links,
            parents.len(),
            "parent links",
            limits.max_parent_links,
        )?;
        if out_bits == COMMON && live_uncommon == 0 {
            break;
        }
        for &parent in parents.iter() {
            if !mark(
                &mut slabs,
                &mut pending,
                &mut live_uncommon,
                &mut rows,
                parent,
                out_bits,
            )? {
                return Ok(None);
            }
        }
    }
    Ok(Some((ahead, behind, visited)))
}

/// Bounded committer-time painted priority-queue walk for `(ahead, behind)`
/// when no usable commit-graph covers both tips. Uses a bounded slop drain
/// after all single-color frontier nodes complete, resetting slop on clock-skew
/// inversions or newly canceled single-color nodes, and falls back to the full
/// graph only if `node_limit` is exceeded.
fn odb_ahead_behind_walk(
    left: ObjectId,
    right: ObjectId,
    limits: GraphLimits,
    node_limit: usize,
    slop_limit: usize,
    mut read_commit: impl FnMut(ObjectId) -> Result<(Vec<ObjectId>, i64), Error>,
) -> Result<Option<(usize, usize)>, Error> {
    const COMMON: u8 = BOTH | COVERED;
    struct Node {
        parents: Vec<ObjectId>,
        time: i64,
        flags: u8,
        pushed: u8,
        in_queue: bool,
        links_charged: bool,
    }
    let mut nodes: Vec<Node> = Vec::new();
    let mut by_id: HashMap<ObjectId, usize> = HashMap::new();
    let mut pending: BinaryHeap<(i64, Reverse<u64>, usize)> = BinaryHeap::new();
    let mut live_in_queue = 0usize;
    let mut single_color_total = 0usize;
    let mut seq = 0u64;
    let mut rows = 0usize;
    let mut links = 0usize;

    let discover_or_mark =
        |nodes: &mut Vec<Node>,
         by_id: &mut HashMap<ObjectId, usize>,
         pending: &mut BinaryHeap<(i64, Reverse<u64>, usize)>,
         live_in_queue: &mut usize,
         single_color_total: &mut usize,
         seq: &mut u64,
         rows: &mut usize,
         read_commit: &mut dyn FnMut(ObjectId) -> Result<(Vec<ObjectId>, i64), Error>,
         id: ObjectId,
         incoming: u8|
         -> Result<Option<(bool, i64)>, Error> {
            let bits = if incoming & COVERED != 0 || incoming & BOTH == BOTH {
                COMMON
            } else {
                incoming
            };
            if let Some(&idx) = by_id.get(&id) {
                let node = &mut nodes[idx];
                let mut next = node.flags | bits;
                if next & BOTH == BOTH {
                    next |= COMMON;
                }
                let turned_common = (node.flags & COVERED) == 0 && (next & COVERED) != 0;
                if next != node.flags {
                    let was_live = node.in_queue && (node.flags & COVERED) == 0;
                    if turned_common {
                        *single_color_total -= 1;
                    }
                    node.flags = next;
                    let desired_out = if (node.flags & COVERED) != 0 {
                        COMMON
                    } else {
                        node.flags
                    };
                    if (desired_out & !node.pushed) != 0 && !node.in_queue {
                        node.in_queue = true;
                        *seq += 1;
                        pending.push((node.time, Reverse(*seq), idx));
                    }
                    let is_live = node.in_queue && (node.flags & COVERED) == 0;
                    *live_in_queue = *live_in_queue - usize::from(was_live) + usize::from(is_live);
                }
                return Ok(Some((turned_common, node.time)));
            }
            if nodes.len() >= node_limit {
                return Ok(None);
            }
            charge(rows, 1, "commits", limits.max_commits)?;
            let (parents, time) = read_commit(id)?;
            let idx = nodes.len();
            nodes.push(Node {
                parents,
                time,
                flags: bits,
                pushed: 0,
                in_queue: true,
                links_charged: false,
            });
            by_id.insert(id, idx);
            if (bits & COVERED) == 0 {
                *live_in_queue += 1;
                *single_color_total += 1;
            }
            *seq += 1;
            pending.push((time, Reverse(*seq), idx));
            Ok(Some((false, time)))
        };

    for (id, color) in [(left, 1u8), (right, 2u8)] {
        if discover_or_mark(
            &mut nodes,
            &mut by_id,
            &mut pending,
            &mut live_in_queue,
            &mut single_color_total,
            &mut seq,
            &mut rows,
            &mut read_commit,
            id,
            color,
        )?
        .is_none()
        {
            return Ok(None);
        }
    }

    let mut slop = 0usize;
    while let Some((_, _, idx)) = pending.pop() {
        if !nodes[idx].in_queue {
            continue;
        }
        nodes[idx].in_queue = false;
        let flags = nodes[idx].flags;
        let is_common = (flags & COVERED) != 0;
        if !is_common {
            live_in_queue -= 1;
            slop = 0;
        } else if live_in_queue == 0 {
            if single_color_total == 0 {
                break;
            }
            if slop >= slop_limit {
                break;
            }
            slop += 1;
        }
        let out_bits = if is_common { COMMON } else { flags };
        if (out_bits & !nodes[idx].pushed) == 0 {
            continue;
        }
        nodes[idx].pushed |= out_bits;
        let node_time = nodes[idx].time;
        let parents = nodes[idx].parents.clone();
        if !nodes[idx].links_charged {
            nodes[idx].links_charged = true;
            charge(
                &mut links,
                parents.len(),
                "parent links",
                limits.max_parent_links,
            )?;
        }
        for parent in parents {
            let Some((turned_common, parent_time)) = discover_or_mark(
                &mut nodes,
                &mut by_id,
                &mut pending,
                &mut live_in_queue,
                &mut single_color_total,
                &mut seq,
                &mut rows,
                &mut read_commit,
                parent,
                out_bits,
            )?
            else {
                return Ok(None);
            };
            if is_common && (turned_common || parent_time > node_time) {
                slop = 0;
            }
        }
    }

    let ahead = nodes.iter().filter(|n| n.flags == 1).count();
    let behind = nodes.iter().filter(|n| n.flags == 2).count();
    Ok(Some((ahead, behind)))
}

/// Settle colors only down to the next candidate's rank. One heap enforces
/// the children-before-parents invariant, the other preserves presentation
/// order even when committer dates run backwards. No merge-base or negative
/// closure walk is needed. Both heaps share the same position flags.
///
/// A count names no commit, so it reads no object ID. Reading one costs a
/// page of the graph's name table for each counted row.
pub(crate) fn symmetric_listing(
    graph: &WalkGraph,
    tips: [u32; 2],
    limits: GraphLimits,
    options: &crate::rev_list::RevListOptions,
) -> Result<Option<SymmetricListing>, Error> {
    use crate::rev_list::{ListedCommit, Side};
    if !graph.uses_v2()
        && tips
            .iter()
            .any(|&pos| graph.level(pos) == crate::store::commit_graph::MAX_LEVEL)
    {
        return Ok(None);
    }
    const QUEUED: u8 = 16;
    let mut paint = Paint::default();
    let mut ready = BinaryHeap::new();
    let mut serial = 0;
    let mut listing = SymmetricListing::default();
    let mut selected = 0usize;
    let mut skip = options.skip;
    let limit = options.max_count.unwrap_or(usize::MAX);
    let flags = |paint: &Paint, pos: u32| {
        paint.slabs[pos as usize / 1024]
            .as_ref()
            .map_or(0, |s| s[pos as usize % 1024])
    };
    let mut enqueue = |paint: &mut Paint, ready: &mut BinaryHeap<_>, pos: u32| {
        if let Some(slab) = &mut paint.slabs[pos as usize / 1024] {
            let bits = &mut slab[pos as usize % 1024];
            if *bits & (QUEUED | COVERED) == 0 && *bits & BOTH != BOTH {
                *bits |= QUEUED;
                ready.push((graph.time(pos), Reverse(serial), pos));
                serial += 1usize;
            }
        }
    };
    for (pos, color) in tips.into_iter().zip([1, 2]) {
        paint.mark(graph, pos, color, limits)?;
        enqueue(&mut paint, &mut ready, pos);
    }
    while selected < limit
        && let Some((time, _, candidate)) = ready.pop()
    {
        let live = |paint: &Paint| {
            let bits = flags(paint, candidate);
            bits & COVERED == 0 && bits & BOTH != BOTH
        };
        if !live(&paint) {
            continue;
        }
        let floor = graph.rank(candidate)?;
        while paint.live != [0, 0]
            && live(&paint)
            && let Some(&(rank, _, _, pos)) = paint.pending.peek()
            && rank >= floor
        {
            paint.pending.pop();
            let bits = flags(&paint, pos);
            let stale = bits & COVERED != 0 || bits & BOTH == BOTH;
            let Some(slab) = &mut paint.slabs[pos as usize / 1024] else {
                return Ok(None);
            };
            slab[pos as usize % 1024] |= POPPED;
            if bits & COVERED == 0 {
                for (live, side) in paint.live.iter_mut().zip([1, 2]) {
                    *live -= usize::from(bits & side != 0);
                }
            }
            crate::store::bump_graph_visited_nodes();
            let parents = graph.parents(pos);
            paint.charge_links(parents.len(), limits)?;
            if stale && paint.live == [0, 0] {
                break;
            }
            for &parent in parents.iter() {
                if !paint.mark(
                    graph,
                    parent,
                    if stale { COVERED } else { bits & BOTH },
                    limits,
                )? {
                    return Ok(None);
                }
            }
        }
        let bits = flags(&paint, candidate);
        if bits & COVERED != 0 || bits & BOTH == BOTH {
            continue;
        }
        if bits & POPPED == 0 {
            return Ok(None);
        }
        let parents = graph.parents(candidate);
        if options.selects_parent_count(parents.len()) {
            if skip > 0 {
                skip -= 1;
            } else {
                selected += 1;
                let side = if bits & BOTH == 1 {
                    Side::Left
                } else {
                    Side::Right
                };
                listing.counts[usize::from(side == Side::Right)] += 1;
                if !options.count_only {
                    listing.listed.push(candidate);
                    listing.commits.push(ListedCommit {
                        id: graph.id(candidate).into(),
                        time,
                        side,
                        equivalent: false,
                    });
                }
            }
        }
        for &parent in parents.iter() {
            enqueue(&mut paint, &mut ready, parent);
        }
    }
    if options.reverse {
        listing.commits.reverse();
        listing.listed.reverse();
    }
    Ok(Some(listing))
}

impl Repository {
    /// Whether the rows a walk enters the graph through still describe their
    /// commit objects: the ordered parents, the tree and the committer time.
    /// Every other row is reached from these through stored edges, whose
    /// generations the reader checks as it decodes them.
    fn entries_match(
        &self,
        graph: &WalkGraph,
        seeds: &[(u32, u8)],
        known_ids: &[(u32, crate::store::Oid)],
        objects: &mut crate::inspection::InspectionObjects,
    ) -> Result<bool, Error> {
        self.entries_match_with_meta(graph, seeds, known_ids, objects, None, None)
    }

    fn entries_match_with_meta(
        &self,
        graph: &WalkGraph,
        seeds: &[(u32, u8)],
        known_ids: &[(u32, crate::store::Oid)],
        objects: &mut crate::inspection::InspectionObjects,
        mut trees_out: Option<&mut crate::inspection::IdMap<ObjectId>>,
        mut parents_out: Option<&mut Vec<(u32, Vec<crate::store::Oid>)>>,
    ) -> Result<bool, Error> {
        let mut pairs: Vec<(crate::store::Oid, u32)> = Vec::with_capacity(seeds.len());
        if known_ids.len() <= 8 {
            for &(pos, _) in seeds {
                let oid = known_ids
                    .iter()
                    .find_map(|&(known_pos, oid)| (known_pos == pos).then_some(oid))
                    .unwrap_or_else(|| graph.id(pos));
                pairs.push((oid, pos));
            }
        } else {
            let mut known_map: HashMap<u32, crate::store::Oid> =
                HashMap::with_capacity(known_ids.len());
            for &(known_pos, oid) in known_ids {
                known_map.entry(known_pos).or_insert(oid);
            }
            for &(pos, _) in seeds {
                let oid = known_map
                    .get(&pos)
                    .copied()
                    .unwrap_or_else(|| graph.id(pos));
                pairs.push((oid, pos));
            }
        }
        // Split graph layers are each sorted independently. Sort across
        // layers too so a wide unindexed frontier needs no linear ID scans.
        pairs.sort_unstable_by(|a, b| a.0.as_bytes().cmp(b.0.as_bytes()));
        pairs.dedup_by_key(|pair| pair.1);
        let ids: Vec<_> = pairs.iter().map(|&(oid, _)| oid).collect();
        let hash = self.object_hash();
        objects.visit_commits(&ids, |id, data| {
            let Ok(at) = ids.binary_search_by(|entry| entry.as_bytes().cmp(id.as_bytes())) else {
                return Ok(false);
            };
            let pos = pairs[at].1;
            if !crate::rev_list::row_matches(graph, hash, pos, data)? {
                return Ok(false);
            }
            if let Some(trees) = trees_out.as_deref_mut()
                && let Ok(tree) = crate::inspection::object_link(data, b"tree ", hash)
            {
                trees.insert(ObjectId::from(id), tree);
            }
            if let Some(parents) = parents_out.as_deref_mut() {
                let ps = commit_parents(data, hash)?
                    .into_iter()
                    .map(|p| p.oid())
                    .collect();
                parents.push((pos, ps));
            }
            Ok(true)
        })
    }

    // Parse a full object ID with an optional single `^<n>` parent selector
    // (where bare `^` means `^1`, and `^0` means the commit itself).
    fn parse_hex_parent(&self, rev: &BStr) -> Option<(ObjectId, Option<usize>)> {
        let raw: &[u8] = rev.as_ref();
        let (hex, parent) = match raw.iter().position(|&b| b == b'^') {
            None => (raw, None),
            Some(at) => {
                let tail = &raw[at + 1..];
                let idx = if tail.is_empty() {
                    Some(1usize)
                } else if tail.iter().all(u8::is_ascii_digit) {
                    let n: usize = std::str::from_utf8(tail).ok()?.parse().ok()?;
                    if n == 0 { None } else { Some(n) }
                } else {
                    return None;
                };
                (&raw[..at], idx)
            }
        };
        let id = ObjectId::from_hex(hex).ok()?;
        (id.kind() == self.object_hash()).then_some((id, parent))
    }

    // Full IDs (and `<hex>^<n>` selectors) already present in the graph are
    // checked against their objects by entries_match. Avoid opening packed-refs
    // or peeling them in another pack catalog.
    fn indexed_bases(
        &self,
        left: &BStr,
        right: &BStr,
        limits: GraphLimits,
        order: BaseOrder,
    ) -> Result<Option<Vec<ObjectId>>, Error> {
        let (Some((a, a_parent)), Some((b, b_parent))) =
            (self.parse_hex_parent(left), self.parse_hex_parent(right))
        else {
            return Ok(None);
        };
        if a_parent.is_none() && b_parent.is_none() {
            return self.try_paint_with(&[a, b], limits, order, true, None, None);
        }
        let common = self.common_anchor()?;
        if self.has_history_overrides(&common, limits)?
            || self.config_bool("core.commitgraph")? == Some(false)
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
        match WalkGraph::with_query(
            &common.sub(b"objects")?,
            self.object_hash(),
            &[],
            |graph, _| {
                let Some(pos_a) = graph.position(a.oid()) else {
                    return Ok(None);
                };
                let pos_b = if b == a {
                    pos_a
                } else {
                    let Some(pos_b) = graph.position(b.oid()) else {
                        return Ok(None);
                    };
                    pos_b
                };
                let mut objects = crate::inspection::InspectionObjects::new(self, &common)?;
                if objects.has_replacements() {
                    return Ok(None);
                }
                // Verify the base commit rows whose parent edges we dereference.
                let mut check = Vec::with_capacity(2);
                let mut known_ids = Vec::with_capacity(2);
                if a_parent.is_some() {
                    check.push((pos_a, 1));
                    known_ids.push((pos_a, a.oid()));
                }
                if b_parent.is_some() && (pos_b != pos_a || a_parent.is_none()) {
                    check.push((pos_b, 2));
                    known_ids.push((pos_b, b.oid()));
                }
                let mut verified_parents = Vec::with_capacity(2);
                if !check.is_empty()
                    && !self.entries_match_with_meta(
                        graph,
                        &check,
                        &known_ids,
                        &mut objects,
                        None,
                        Some(&mut verified_parents),
                    )?
                {
                    return Ok(None);
                }
                let step = |pos: u32, parent: Option<usize>| -> Option<u32> {
                    match parent {
                        None => Some(pos),
                        Some(n) => graph.parents(pos).get(n - 1).copied(),
                    }
                };
                let (Some(seed_a), Some(seed_b)) = (step(pos_a, a_parent), step(pos_b, b_parent))
                else {
                    return Ok(None);
                };
                let mut seed_known = Vec::with_capacity(2);
                let parent_oid = |base_pos: u32, idx: usize| -> Option<crate::store::Oid> {
                    verified_parents
                        .iter()
                        .find_map(|(p, ps)| (*p == base_pos).then(|| ps.get(idx - 1).copied()))
                        .flatten()
                };
                match a_parent {
                    None => seed_known.push((seed_a, a.oid())),
                    Some(n) => {
                        if let Some(oid) = parent_oid(pos_a, n) {
                            seed_known.push((seed_a, oid));
                        }
                    }
                }
                match b_parent {
                    None => seed_known.push((seed_b, b.oid())),
                    Some(n) => {
                        if let Some(oid) = parent_oid(pos_b, n) {
                            seed_known.push((seed_b, oid));
                        }
                    }
                }
                self.paint_graph_seeds(
                    graph,
                    Vec::new(),
                    &[(seed_a, 1), (seed_b, 2)],
                    &seed_known,
                    Paint::default(),
                    limits,
                    &mut objects,
                    order,
                    None,
                )
            },
        ) {
            Ok(Some(walked)) => walked,
            Ok(None) => Ok(None),
            Err(error) if distrusted(&error) => Ok(None),
            Err(error) => Err(error.into()),
        }
    }

    fn painted_bases(
        &self,
        roots: &[ObjectId],
        limits: GraphLimits,
        order: BaseOrder,
    ) -> Result<Option<Vec<ObjectId>>, Error> {
        self.try_paint_with(roots, limits, order, false, None, None)
    }

    fn try_paint_with(
        &self,
        roots: &[ObjectId],
        limits: GraphLimits,
        order: BaseOrder,
        indexed_only: bool,
        mut shared_objects: Option<&mut crate::inspection::InspectionObjects>,
        known_trees: Option<&mut crate::inspection::IdMap<ObjectId>>,
    ) -> Result<Option<Vec<ObjectId>>, Error> {
        let common = self.common_anchor()?;
        if roots.len() < 2 || self.has_history_overrides(&common, limits)? {
            return Ok(None);
        }
        if let Some(objects) = shared_objects.as_deref()
            && objects.has_replacements()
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
        let fallback = |objects: Option<&mut crate::inspection::InspectionObjects>| {
            if indexed_only {
                Ok(None)
            } else {
                if objects.is_none() && !crate::replace::for_reads(&self.inner)?.is_empty() {
                    return Ok(None);
                }
                self.painted_bases_odb(&common, roots, limits, objects)
            }
        };
        if self.config_bool("core.commitgraph")? == Some(false) {
            return fallback(shared_objects);
        }
        match WalkGraph::with_query(
            &common.sub(b"objects")?,
            self.object_hash(),
            &[],
            |graph, _| {
                let positions: Vec<Option<u32>> =
                    roots.iter().map(|id| graph.position(id.oid())).collect();
                if indexed_only && positions.iter().any(Option::is_none) {
                    return Ok(None);
                }
                match shared_objects.as_deref_mut() {
                    Some(objects) => self.paint_graph(
                        graph,
                        roots,
                        &positions,
                        limits,
                        objects,
                        order,
                        known_trees,
                    ),
                    None => {
                        let mut objects = crate::inspection::InspectionObjects::new(self, &common)?;
                        if objects.has_replacements() {
                            return Ok(None);
                        }
                        self.paint_graph(
                            graph,
                            roots,
                            &positions,
                            limits,
                            &mut objects,
                            order,
                            known_trees,
                        )
                    }
                }
            },
        ) {
            Ok(Some(Err(Error::Other(cause))))
                if cause
                    .downcast_ref::<crate::store::Error>()
                    .is_some_and(distrusted) =>
            {
                fallback(shared_objects)
            }
            Ok(Some(walked)) => walked,
            Ok(None) => fallback(shared_objects),
            Err(error) if distrusted(&error) => fallback(shared_objects),
            Err(error) => Err(error.into()),
        }
    }

    /// Paint down from the tips over stored edges, as C Git does. The graph
    /// is a cache: each row the walk enters through is compared with its
    /// commit object, every visited row has its generation checked against
    /// its parents, and each base is read before it is reported. Rows the
    /// walk only passes over are not inflated. The caller discards the
    /// result on any row or generation error.
    #[allow(clippy::too_many_arguments)]
    fn paint_graph(
        &self,
        graph: &WalkGraph,
        roots: &[ObjectId],
        positions: &[Option<u32>],
        limits: GraphLimits,
        objects: &mut crate::inspection::InspectionObjects,
        order: BaseOrder,
        known_trees: Option<&mut crate::inspection::IdMap<ObjectId>>,
    ) -> Result<Option<Vec<ObjectId>>, Error> {
        // Both phases draw on the same budgets.
        let mut paint = Paint::default();
        let Some((found, seeds, known_ids)) =
            self.paint_unindexed(graph, roots, positions, limits, &mut paint, objects)?
        else {
            return Ok(None);
        };
        self.paint_graph_seeds(
            graph,
            found,
            &seeds,
            &known_ids,
            paint,
            limits,
            objects,
            order,
            known_trees,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn paint_graph_seeds(
        &self,
        graph: &WalkGraph,
        found: Vec<ObjectId>,
        seeds: &[(u32, u8)],
        known_ids: &[(u32, crate::store::Oid)],
        mut paint: Paint,
        limits: GraphLimits,
        objects: &mut crate::inspection::InspectionObjects,
        order: BaseOrder,
        mut known_trees: Option<&mut crate::inspection::IdMap<ObjectId>>,
    ) -> Result<Option<Vec<ObjectId>>, Error> {
        if !graph.uses_v2()
            && seeds.iter().any(|&(p, _)| {
                graph.unproven_generation(p).ok() == Some(crate::store::commit_graph::MAX_LEVEL)
            })
        {
            return Ok(None);
        }
        // An internally consistent cache can still describe other commits
        // than the object store holds. A stale entry row discards the graph.
        if !self.entries_match_with_meta(
            graph,
            seeds,
            known_ids,
            objects,
            known_trees.as_deref_mut(),
            None,
        )? {
            return Ok(None);
        }
        let fully_indexed = paint.rows == 0;
        let fast_base = if fully_indexed
            && found.is_empty()
            && let &[(a, 1), (b, 2)] = seeds
        {
            if a == b {
                Some(vec![a])
            } else {
                // Short speculative first-parent probe catches nearby linear
                // ancestors (e.g. `HEAD~10` vs `HEAD`) in O(d), while capping
                // at 16 steps avoids wasting hundreds of CDAT/GDA2 reads on
                // real diverged merges (`M^1` vs `M^2`) before `paint.bases`.
                let (la, lb) = (graph.level(a), graph.level(b));
                let (lo, lo_level, hi) = if la <= lb { (a, la, b) } else { (b, lb, a) };
                let mut cur = hi;
                let mut fp_rows = 0usize;
                let mut fp_links = 0usize;
                let mut reached = false;
                for _ in 0..16 {
                    if cur == lo {
                        reached = true;
                        break;
                    }
                    if graph.level(cur) < lo_level {
                        break;
                    }
                    charge(&mut fp_rows, 1, "commits", limits.max_commits)?;
                    crate::store::bump_graph_visited_nodes();
                    let parents = graph.parents(cur);
                    charge(
                        &mut fp_links,
                        parents.len(),
                        "parent links",
                        limits.max_parent_links,
                    )?;
                    let Some(&first) = parents.first() else {
                        break;
                    };
                    cur = first;
                }
                reached.then(|| vec![lo])
            }
        } else {
            None
        };
        let bases = match fast_base {
            Some(b) => b,
            None => {
                let Some(bases) = paint.bases(graph, seeds, limits)? else {
                    return Ok(None);
                };
                bases
            }
        };
        let mut found_with_pos: Vec<(Option<u32>, ObjectId)> =
            Vec::with_capacity(found.len() + bases.len());
        found_with_pos.extend(found.into_iter().map(|id| (None, id)));
        found_with_pos.extend(
            bases
                .into_iter()
                .map(|pos| (Some(pos), ObjectId::from(graph.id(pos)))),
        );
        // Never report a commit that the object store lacks, nor one whose
        // row describes other parents than the commit has. A retired pack,
        // a pruned object or a stale row leaves the answer to the object walk.
        let has_promisor = crate::transport::promisor::configured(&self.inner);
        let hash = self.object_hash();
        let mut dated = Vec::with_capacity(found_with_pos.len());
        for (known_pos, id) in found_with_pos {
            if has_promisor && !objects.contains_local(id)? {
                return Ok(None);
            }
            let (kind, data) = match objects.read(id) {
                Ok(pair) => pair,
                Err(Error::MissingObject(_)) => return Ok(None),
                Err(err) => return Err(err),
            };
            if kind != ObjectKind::Commit {
                return Ok(None);
            }
            let seconds = if let Some(pos) = known_pos {
                let Some(sec) =
                    crate::rev_list::row_matches_committer_time(graph, hash, pos, &data)?
                else {
                    return Ok(None);
                };
                sec
            } else {
                crate::rev_list::parse_commit_header(&data, hash)?.2
            };
            if let Some(trees) = known_trees.as_deref_mut()
                && let Ok(tree) = crate::inspection::object_link(&data, b"tree ", hash)
            {
                trees.insert(id, tree);
            }
            dated.push((Reverse(seconds), id));
        }
        // For a single answer Git 2.56 prefers the first intersection
        // in generation order. Reordering by committer date is specific
        // to listing all bases. Only use this order for covered tips.
        if order == BaseOrder::FirstPainted && fully_indexed {
            return Ok(Some(dated.first().map(|&(_, id)| id).into_iter().collect()));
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
        positions: &[Option<u32>],
        limits: GraphLimits,
        paint: &mut Paint,
        objects: &mut crate::inspection::InspectionObjects,
    ) -> Result<Option<(Vec<ObjectId>, Vec<(u32, u8)>, Vec<(u32, crate::store::Oid)>)>, Error> {
        const LIMIT: usize = 1 << 16;
        struct Node {
            parents: Vec<ObjectId>,
            children: usize,
            flags: u8,
        }
        let mut nodes = HashMap::<ObjectId, Node>::new();
        let mut seeds = Vec::with_capacity(roots.len());
        let mut known_ids = Vec::with_capacity(roots.len());
        let mut pending = Vec::new();
        for (i, (&root, &pos)) in roots.iter().zip(positions).enumerate() {
            let color = if i == 0 { 1 } else { 2 };
            match pos {
                Some(pos) => {
                    seeds.push((pos, color));
                    known_ids.push((pos, root.oid()));
                }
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
                    known_ids.push((pos, parent.oid()));
                } else if let Some(next) = nodes.get_mut(&parent) {
                    next.flags |= flags;
                    next.children -= 1;
                    if next.children == 0 {
                        ready.push(parent);
                    }
                }
            }
        }
        Ok(nodes.is_empty().then_some((bases, seeds, known_ids)))
    }

    /// Bounded, clock-skew-proof ODB frontier-collapse merge-base walk for
    /// repositories without a usable commit-graph file.
    ///
    /// Propagates `LEFT` (bit 0), `RIGHT` (bit 1), and `COVERED` (bit 2) flags
    /// down parent edges in committer-date priority order until every remaining
    /// unexpanded frontier node is `COVERED`. Under arbitrary clock skew, every
    /// true LCA is guaranteed to survive in `candidates` without `COVERED`:
    /// - When `candidates` is empty (disjoint histories within the node bound),
    ///   no common ancestor exists (`Ok(Some(Vec::new()))`).
    /// - When `uncovered_candidates > 1` at frontier collapse (clock skew left a
    ///   redundant ancestor un-covered, or a genuine criss-cross), a bounded
    ///   `COVERED` drain collapses skewed redundant candidates without falling
    ///   back to a full history walk.
    /// - When exactly one non-`COVERED` candidate survives, that unique commit
    ///   is mathematically guaranteed to be the exact merge base.
    /// - Genuine criss-crosses (`>= 2` surviving) or capped walks return
    ///   `Ok(None)` so `commit_graph()` + `order_bases()` resolves exact
    ///   canonical ordering and cycle detection.
    fn painted_bases_odb(
        &self,
        common: &crate::fsx::Anchor,
        roots: &[ObjectId],
        limits: GraphLimits,
        objects: Option<&mut crate::inspection::InspectionObjects>,
    ) -> Result<Option<Vec<ObjectId>>, Error> {
        match self.odb_frontier_walk(common, roots, limits, false, objects)? {
            OdbFrontierOutcome::Exact(bases) => Ok(Some(bases)),
            OdbFrontierOutcome::Ancestor(_) | OdbFrontierOutcome::Fallback => Ok(None),
        }
    }

    /// Bounded, clock-skew-proof ODB frontier ancestry query for repositories
    /// without a usable commit-graph file. Returns `Some(true)` as soon as
    /// `roots[0]` receives `RIGHT`, `Some(false)` when the frontier collapses
    /// without reaching `roots[0]` (including criss-cross and disjoint DAGs),
    /// and `None` only when the bounded frontier node cap is reached.
    fn is_ancestor_odb(
        &self,
        common: &crate::fsx::Anchor,
        roots: [ObjectId; 2],
        limits: GraphLimits,
    ) -> Result<Option<bool>, Error> {
        match self.odb_frontier_walk(common, &roots, limits, true, None)? {
            OdbFrontierOutcome::Ancestor(answer) => Ok(Some(answer)),
            OdbFrontierOutcome::Exact(_) | OdbFrontierOutcome::Fallback => Ok(None),
        }
    }

    fn odb_frontier_walk(
        &self,
        common: &crate::fsx::Anchor,
        roots: &[ObjectId],
        limits: GraphLimits,
        stop_on_left_reached: bool,
        shared: Option<&mut crate::inspection::InspectionObjects>,
    ) -> Result<OdbFrontierOutcome, Error> {
        const LIMIT: usize = 1 << 16;
        const COVERED_DRAIN_LIMIT: usize = 256;
        let hash = self.object_hash();
        let mut owned;
        let objects = match shared {
            Some(objects) => objects,
            None => {
                owned = crate::inspection::InspectionObjects::new(self, common)?;
                &mut owned
            }
        };
        objects.expect_long_walk();
        odb_frontier_walk_with(
            roots,
            limits,
            stop_on_left_reached,
            LIMIT,
            COVERED_DRAIN_LIMIT,
            |id| {
                #[cfg(test)]
                ODB_FRONTIER_VISITS.set(ODB_FRONTIER_VISITS.get() + 1);
                crate::store::bump_odb_frontier_visits();
                let (actual, data) = objects.read(id)?;
                if actual != ObjectKind::Commit {
                    return Err(Error::UnexpectedKind {
                        expected: ObjectKind::Commit,
                        actual,
                    });
                }
                commit_parents_and_time(&data, hash)
            },
        )
    }
}

#[derive(Debug, PartialEq, Eq)]
enum OdbFrontierOutcome {
    Exact(Vec<ObjectId>),
    Ancestor(bool),
    Fallback,
}

fn odb_frontier_walk_with(
    roots: &[ObjectId],
    limits: GraphLimits,
    stop_on_left_reached: bool,
    node_limit: usize,
    covered_drain_limit: usize,
    mut read_commit: impl FnMut(ObjectId) -> Result<(Vec<ObjectId>, i64), Error>,
) -> Result<OdbFrontierOutcome, Error> {
    if roots.len() < 2 {
        return Ok(OdbFrontierOutcome::Fallback);
    }
    struct OdbNode {
        id: ObjectId,
        parents: Vec<ObjectId>,
        time: i64,
        flags: u8,
        pushed: u8,
        in_queue: bool,
        candidate: bool,
        links_charged: bool,
    }
    struct OdbFrontier<F> {
        read_commit: F,
        node_limit: usize,
        nodes: Vec<OdbNode>,
        by_id: HashMap<ObjectId, usize>,
        pending: BinaryHeap<(i64, Reverse<u64>, usize)>,
        live_in_queue: usize,
        candidates: Vec<usize>,
        uncovered_candidates: usize,
        seq: u64,
        rows: usize,
    }
    impl<F: FnMut(ObjectId) -> Result<(Vec<ObjectId>, i64), Error>> OdbFrontier<F> {
        fn discover_or_mark(
            &mut self,
            id: ObjectId,
            incoming: u8,
            limits: GraphLimits,
        ) -> Result<bool, Error> {
            let bits = if incoming & COVERED != 0 {
                incoming | BOTH
            } else {
                incoming
            };
            if let Some(&idx) = self.by_id.get(&id) {
                let node = &mut self.nodes[idx];
                let new_flags = node.flags | bits;
                if new_flags != node.flags {
                    let was_live = node.in_queue && (node.flags & COVERED) == 0;
                    let was_uncovered_cand = node.candidate && (node.flags & COVERED) == 0;
                    node.flags = new_flags;
                    let is_uncovered_cand = node.candidate && (node.flags & COVERED) == 0;
                    self.uncovered_candidates = self.uncovered_candidates
                        - usize::from(was_uncovered_cand)
                        + usize::from(is_uncovered_cand);
                    let desired_out = if node.flags == BOTH || (node.flags & COVERED) != 0 {
                        BOTH | COVERED
                    } else {
                        node.flags
                    };
                    if (desired_out & !node.pushed) != 0 && !node.in_queue {
                        node.in_queue = true;
                        self.seq += 1;
                        self.pending.push((node.time, Reverse(self.seq), idx));
                    }
                    let is_live = node.in_queue && (node.flags & COVERED) == 0;
                    self.live_in_queue =
                        self.live_in_queue - usize::from(was_live) + usize::from(is_live);
                }
                return Ok(true);
            }
            if self.nodes.len() >= self.node_limit {
                return Ok(false);
            }
            charge(&mut self.rows, 1, "commits", limits.max_commits)?;
            let (parents, time) = (self.read_commit)(id)?;
            let idx = self.nodes.len();
            self.nodes.push(OdbNode {
                id,
                parents,
                time,
                flags: bits,
                pushed: 0,
                in_queue: true,
                candidate: false,
                links_charged: false,
            });
            self.by_id.insert(id, idx);
            if (bits & COVERED) == 0 {
                self.live_in_queue += 1;
            }
            self.seq += 1;
            self.pending.push((time, Reverse(self.seq), idx));
            Ok(true)
        }
    }

    let mut frontier = OdbFrontier {
        read_commit: &mut read_commit,
        node_limit,
        nodes: Vec::new(),
        by_id: HashMap::new(),
        pending: BinaryHeap::new(),
        live_in_queue: 0,
        candidates: Vec::new(),
        uncovered_candidates: 0,
        seq: 0,
        rows: 0,
    };
    let mut links: usize = 0;

    for (i, &root) in roots.iter().enumerate() {
        let color = if i == 0 { 1 } else { 2 };
        if !frontier.discover_or_mark(root, color, limits)? {
            return Ok(OdbFrontierOutcome::Fallback);
        }
        if stop_on_left_reached && (frontier.nodes[0].flags & 2) != 0 {
            return Ok(OdbFrontierOutcome::Ancestor(true));
        }
    }

    while frontier.live_in_queue > 0 {
        let Some((_, _, idx)) = frontier.pending.pop() else {
            break;
        };
        if !frontier.nodes[idx].in_queue {
            continue;
        }
        frontier.nodes[idx].in_queue = false;
        let flags = frontier.nodes[idx].flags;
        if (flags & COVERED) == 0 {
            frontier.live_in_queue -= 1;
        }
        if flags == BOTH && !frontier.nodes[idx].candidate {
            frontier.nodes[idx].candidate = true;
            frontier.candidates.push(idx);
            frontier.uncovered_candidates += 1;
        }
        let out = if flags == BOTH || (flags & COVERED) != 0 {
            BOTH | COVERED
        } else {
            flags
        };
        if frontier.live_in_queue == 0
            && (out & COVERED) != 0
            && (stop_on_left_reached || frontier.uncovered_candidates <= 1)
        {
            break;
        }
        let diff = out & !frontier.nodes[idx].pushed;
        if diff == 0 {
            continue;
        }
        frontier.nodes[idx].pushed |= diff;
        if !frontier.nodes[idx].links_charged {
            frontier.nodes[idx].links_charged = true;
            charge(
                &mut links,
                frontier.nodes[idx].parents.len(),
                "parent links",
                limits.max_parent_links,
            )?;
        }
        let parents = frontier.nodes[idx].parents.clone();
        for parent in parents {
            if !frontier.discover_or_mark(parent, out, limits)? {
                return Ok(OdbFrontierOutcome::Fallback);
            }
            if stop_on_left_reached && (frontier.nodes[0].flags & 2) != 0 {
                return Ok(OdbFrontierOutcome::Ancestor(true));
            }
        }
    }

    debug_assert_eq!(
        frontier.live_in_queue,
        frontier
            .nodes
            .iter()
            .filter(|node| node.in_queue && (node.flags & COVERED) == 0)
            .count()
    );
    debug_assert_eq!(
        frontier.uncovered_candidates,
        frontier
            .candidates
            .iter()
            .filter(|&&idx| (frontier.nodes[idx].flags & COVERED) == 0)
            .count()
    );

    if stop_on_left_reached {
        return Ok(OdbFrontierOutcome::Ancestor(
            (frontier.nodes[0].flags & 2) != 0,
        ));
    }

    if frontier.candidates.is_empty() {
        return Ok(OdbFrontierOutcome::Exact(Vec::new()));
    }

    // Under severe clock skew, an older redundant common ancestor may enter
    // `candidates` before its descendant pops and marks it `COVERED`. Drain a
    // bounded number of `COVERED` steps so skewed single-LCA DAGs collapse
    // without falling back to a full history walk.
    let mut drain_steps = 0usize;
    while frontier.uncovered_candidates > 1 && drain_steps < covered_drain_limit {
        let Some((_, _, idx)) = frontier.pending.pop() else {
            break;
        };
        if !frontier.nodes[idx].in_queue {
            continue;
        }
        frontier.nodes[idx].in_queue = false;
        drain_steps += 1;
        debug_assert!((frontier.nodes[idx].flags & COVERED) != 0);
        let out = BOTH | COVERED;
        let diff = out & !frontier.nodes[idx].pushed;
        if diff == 0 {
            continue;
        }
        frontier.nodes[idx].pushed |= diff;
        if !frontier.nodes[idx].links_charged {
            frontier.nodes[idx].links_charged = true;
            charge(
                &mut links,
                frontier.nodes[idx].parents.len(),
                "parent links",
                limits.max_parent_links,
            )?;
        }
        let parents = frontier.nodes[idx].parents.clone();
        for parent in parents {
            if !frontier.discover_or_mark(parent, out, limits)? {
                return Ok(OdbFrontierOutcome::Fallback);
            }
        }
    }

    let surviving: Vec<ObjectId> = frontier
        .candidates
        .into_iter()
        .filter(|&idx| (frontier.nodes[idx].flags & COVERED) == 0)
        .map(|idx| frontier.nodes[idx].id)
        .collect();
    if surviving.len() == 1 {
        Ok(OdbFrontierOutcome::Exact(surviving))
    } else {
        Ok(OdbFrontierOutcome::Fallback)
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
        if let Some(bases) = self.indexed_bases(left, right, limits, BaseOrder::ByDate)? {
            return Ok(bases);
        }
        let roots = self.commit_ids(&[left, right])?;
        if let Some(bases) = self.painted_bases(&roots, limits, BaseOrder::ByDate)? {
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
        let resolved = self.commit_ids(&[ancestor, descendant])?;
        let roots = [resolved[0], resolved[1]];
        if let Some(answer) =
            self.generation_is_ancestor(roots[0], roots[1], limits, on_mismatch)?
        {
            return Ok(answer);
        }
        let common = self.common_anchor()?;
        if !self.has_history_overrides(&common, limits)?
            && crate::replace::for_reads(&self.inner)?.is_empty()
            && let Some(answer) = self.is_ancestor_odb(&common, roots, limits)?
        {
            return Ok(answer);
        }
        let graph = self.commit_graph(&roots, limits)?;
        Ok(graph.dag()?.is_ancestor(graph.roots[0], graph.roots[1])?)
    }

    /// Prove a positive answer with verified object edges, without opening
    /// a large graph. A count requires the bottom on the first-parent chain:
    /// precisely the commits before it survive the range subtraction. For
    /// reachability alone any direct parent suffices. A miss proves nothing.
    pub(crate) fn first_parent_distance(
        &self,
        common: &crate::fsx::Anchor,
        bottom: ObjectId,
        mut tip: ObjectId,
        limits: GraphLimits,
        count: Option<&crate::rev_list::RevListOptions>,
    ) -> Result<Option<usize>, Error> {
        let mut objects = crate::inspection::InspectionObjects::new(self, common)?;
        let mut selected = 0;
        let mut links = 0usize;
        // Bound the cost of a speculative miss. Reachability still
        // covers a nearby HEAD~50 without opening a large graph.
        let budget = if count.is_some() { 4096 } else { 64 };
        for _ in 0..limits.max_commits.min(budget) {
            if tip == bottom {
                return Ok(Some(selected));
            }
            crate::store::bump_odb_frontier_visits();
            let (actual, data) = objects.read(tip)?;
            if actual != ObjectKind::Commit {
                return Err(Error::UnexpectedKind {
                    expected: ObjectKind::Commit,
                    actual,
                });
            }
            let parents = commit_parents(&data, self.object_hash())?;
            links = links.saturating_add(parents.len());
            if links > limits.max_parent_links {
                return Ok(None);
            }
            if count.is_none_or(|options| options.selects_parent_count(parents.len())) {
                selected += 1;
            }
            if count.is_none() && parents.contains(&bottom) {
                return Ok(Some(selected));
            }
            let Some(&first) = parents.first() else { break };
            tip = first;
        }
        Ok(None)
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
        if WalkGraph::large_base(&objects_dir, self.object_hash())?
            && self
                .first_parent_distance(&common, ancestor, descendant, limits, None)?
                .is_some()
        {
            return Ok(Some(true));
        }
        match WalkGraph::with_query(&objects_dir, self.object_hash(), &[], |generations, _| {
            let Some(target) = generations.position(ancestor.oid()) else {
                return Ok(None);
            };
            let cutoff = generations.generation(target);
            let mut objects = crate::inspection::InspectionObjects::new(self, &common)?;
            objects.expect_long_walk();
            let mut seen = crate::store::commit_graph::BitSet::with_bits(generations.len());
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
        }) {
            Ok(Some(result)) => result,
            Ok(None) => Ok(None),
            Err(err @ crate::store::Error::GenerationMismatch(_)) => {
                on_mismatch(err)?;
                Ok(None)
            }
            Err(err) => Err(err.into()),
        }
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
        self.ahead_behind_with_objects(left, right, None)
    }

    pub(crate) fn ahead_behind_with_objects(
        &self,
        left: ObjectId,
        right: ObjectId,
        mut shared_objects: Option<&mut crate::inspection::InspectionObjects>,
    ) -> Result<(usize, usize), Error> {
        if left == right {
            return Ok((0, 0));
        }
        let limits = GraphLimits::default();
        let common = self.common_anchor()?;
        let has_overrides = self.has_history_overrides(&common, limits)?;
        let no_replacements = match shared_objects.as_deref() {
            Some(objects) => !objects.has_replacements(),
            None => crate::replace::for_reads(&self.inner)?.is_empty(),
        };
        let distrusted = |error: &crate::store::Error| {
            matches!(
                error,
                crate::store::Error::Malformed(_)
                    | crate::store::Error::GenerationMismatch(_)
                    | crate::store::Error::Checksum(_)
            )
        };
        // Fast path A: bounded generation-ordered painted walk over commit-graph.
        if !has_overrides && no_replacements && self.config_bool("core.commitgraph")? != Some(false)
        {
            let mut owned_objects = None;
            let walked = WalkGraph::with_query(
                &common.sub(b"objects")?,
                self.object_hash(),
                &[],
                |graph, _| -> Result<Option<(usize, usize)>, Error> {
                    let (Some(pos_l), Some(pos_r)) =
                        (graph.position(left.oid()), graph.position(right.oid()))
                    else {
                        return Ok(None);
                    };
                    if !graph.uses_v2()
                        && (graph.level(pos_l) == crate::store::commit_graph::MAX_LEVEL
                            || graph.level(pos_r) == crate::store::commit_graph::MAX_LEVEL)
                    {
                        return Ok(None);
                    }
                    let objects = match shared_objects.as_deref_mut() {
                        Some(objects) => objects,
                        None => owned_objects
                            .insert(crate::inspection::InspectionObjects::new(self, &common)?),
                    };
                    if !self.entries_match(graph, &[(pos_l, 1), (pos_r, 2)], &[], objects)? {
                        return Ok(None);
                    }
                    let Some((ahead, behind, visited)) =
                        paint_ahead_behind_graph(graph, pos_l, pos_r, limits)?
                    else {
                        return Ok(None);
                    };
                    let covered = if !graph.has_alternate() && visited.len() <= 64 {
                        let mut ok = true;
                        for &pos in &visited {
                            if pos != pos_l
                                && pos != pos_r
                                && !objects.contains_local(graph.id(pos).into())?
                            {
                                ok = false;
                                break;
                            }
                        }
                        ok
                    } else {
                        graph.covered(&self.inner.object_database()?, &visited)?
                    };
                    Ok(covered.then_some((ahead, behind)))
                },
            );
            match walked {
                Ok(Some(Ok(Some(counts)))) => return Ok(counts),
                Ok(Some(Ok(None))) | Ok(None) => {}
                Ok(Some(Err(Error::Other(cause))))
                    if cause
                        .downcast_ref::<crate::store::Error>()
                        .is_some_and(distrusted) => {}
                Ok(Some(Err(error))) => return Err(error),
                Err(error) if distrusted(&error) => {}
                Err(error) => return Err(error.into()),
            }
        }
        // Fast path B: bounded committer-time painted priority-queue walk over ODB.
        if let Some(counts) = self.ahead_behind_odb(&common, left, right, limits, shared_objects)? {
            return Ok(counts);
        }
        let graph = self.commit_graph(&[left, right], limits)?;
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

    fn ahead_behind_odb(
        &self,
        common: &crate::fsx::Anchor,
        left: ObjectId,
        right: ObjectId,
        limits: GraphLimits,
        shared_objects: Option<&mut crate::inspection::InspectionObjects>,
    ) -> Result<Option<(usize, usize)>, Error> {
        const NODE_LIMIT: usize = 1 << 16;
        const SLOP_LIMIT: usize = 8;
        let hash = self.object_hash();
        let mut overrides = self.parent_overrides(common, limits)?;
        let mut owned = None;
        let objects = match shared_objects {
            Some(objects) => objects,
            None => owned.insert(crate::inspection::InspectionObjects::new(self, common)?),
        };
        odb_ahead_behind_walk(left, right, limits, NODE_LIMIT, SLOP_LIMIT, |id| {
            #[cfg(test)]
            ODB_FRONTIER_VISITS.set(ODB_FRONTIER_VISITS.get() + 1);
            crate::store::bump_odb_frontier_visits();
            let (actual, data) = objects.read(id)?;
            if actual != ObjectKind::Commit {
                return Err(Error::UnexpectedKind {
                    expected: ObjectKind::Commit,
                    actual,
                });
            }
            let (parents, time) = commit_parents_and_time(&data, hash)?;
            Ok((overrides.take_parents(id, parents), time))
        })
    }

    pub(crate) fn integration_bases(
        &self,
        left: ObjectId,
        right: ObjectId,
    ) -> Result<Vec<ObjectId>, Error> {
        if let Some(bases) =
            self.painted_bases(&[left, right], GraphLimits::default(), BaseOrder::ByDate)?
        {
            return Ok(bases);
        }
        let graph = self.commit_graph(&[left, right], GraphLimits::default())?;
        self.order_bases(&graph, graph.merge_bases()?)
    }

    pub(crate) fn integration_bases_and_trees_with(
        &self,
        left: ObjectId,
        right: ObjectId,
        objects: &mut crate::inspection::InspectionObjects,
    ) -> Result<(Vec<ObjectId>, crate::inspection::IdMap<ObjectId>), Error> {
        let mut known_trees = crate::inspection::IdMap::default();
        if let Some(bases) = self.try_paint_with(
            &[left, right],
            GraphLimits::default(),
            BaseOrder::ByDate,
            false,
            Some(objects),
            Some(&mut known_trees),
        )? {
            return Ok((bases, known_trees));
        }
        let graph = self.commit_graph(&[left, right], GraphLimits::default())?;
        Ok((self.order_bases(&graph, graph.merge_bases()?)?, known_trees))
    }

    /// Resolve full hex OIDs with optional `^<n>` parent selectors using an
    /// already-open `InspectionObjects` reader, reading shared base commits once
    /// and avoiding `packed-refs` scans.
    pub(crate) fn resolve_hex_commits_with(
        &self,
        revs: &[&BStr],
        objects: &mut crate::inspection::InspectionObjects,
    ) -> Result<Option<Vec<ObjectId>>, Error> {
        let mut parsed = Vec::with_capacity(revs.len());
        for &rev in revs {
            let Some(item) = self.parse_hex_parent(rev) else {
                return Ok(None);
            };
            parsed.push(item);
        }
        let mut cached: Option<(ObjectId, Vec<ObjectId>)> = None;
        let mut out = Vec::with_capacity(parsed.len());
        for (id, parent) in parsed {
            let parents = if let Some((cid, ref ps)) = cached
                && cid == id
            {
                ps
            } else {
                let (kind, data) = match objects.read(id) {
                    Ok(pair) => pair,
                    Err(_) => return Ok(None),
                };
                if kind != ObjectKind::Commit {
                    return Ok(None);
                }
                let ps = commit_parents(&data, self.object_hash())?;
                &cached.insert((id, ps)).1
            };
            match parent {
                None => out.push(id),
                Some(n) => {
                    let Some(&pid) = parents.get(n - 1) else {
                        return Ok(None);
                    };
                    out.push(pid);
                }
            }
        }
        Ok(Some(out))
    }

    /// Select one best common ancestor for plain two-tip merge-base.
    /// This can differ from the first date-sorted result of `--all`.
    pub fn merge_base(
        &self,
        left: &BStr,
        right: &BStr,
        limits: GraphLimits,
    ) -> Result<Option<ObjectId>, Error> {
        if let Some(bases) = self.indexed_bases(left, right, limits, BaseOrder::FirstPainted)? {
            return Ok(bases.into_iter().next());
        }
        let roots = self.commit_ids(&[left, right])?;
        let bases =
            if let Some(bases) = self.painted_bases(&roots, limits, BaseOrder::FirstPainted)? {
                bases
            } else {
                let graph = self.commit_graph(&roots, limits)?;
                self.order_bases(&graph, graph.merge_bases()?)?
            };
        Ok(bases.into_iter().next())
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
        if let [right] = others {
            return self.merge_bases(first, right, limits);
        }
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
        if let Some(bases) = self.painted_bases(roots, limits, BaseOrder::ByDate)? {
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
        objects.expect_long_walk();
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
        if revisions.len() == 1 {
            return Ok(vec![self.commit_id(revisions[0])?]);
        }
        if let Some(bases) = self.indexed_octopus_bases(revisions, limits)? {
            return Ok(bases);
        }
        let roots = self.commit_ids(revisions)?;
        if let Some(bases) = self.painted_octopus_bases(&roots, limits)? {
            return Ok(bases);
        }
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

    /// Direct commit-graph path for `merge-base --octopus` when all arguments
    /// are `<hex>` or `<hex>^<n>` (full or abbreviated hex >= 4 chars) commit
    /// selectors covered by the commit-graph. Deduplicates repeated base
    /// revisions (e.g. `09fd63fe^1..^5` resolves `09fd63fe` once) and runs
    /// simultaneous `k`-bitmask painting over a single `WalkGraph` while
    /// verifying entry and answer rows (ADR 0002).
    fn indexed_octopus_bases(
        &self,
        revisions: &[&BStr],
        limits: GraphLimits,
    ) -> Result<Option<Vec<ObjectId>>, Error> {
        let max_hex = self.object_hash().byte_len() * 2;
        let mut parsed: Vec<(&[u8], Option<usize>)> = Vec::with_capacity(revisions.len());
        let mut all_full = true;
        for &rev in revisions {
            let raw: &[u8] = rev.as_ref();
            let (base, parent) = match raw.iter().position(|&b| b == b'^') {
                Some(caret) => {
                    let suffix = &raw[caret + 1..];
                    let index = if suffix.is_empty() {
                        1usize
                    } else if suffix.iter().all(u8::is_ascii_digit) {
                        let Ok(text) = std::str::from_utf8(suffix) else {
                            return Ok(None);
                        };
                        let Ok(n) = text.parse::<usize>() else {
                            return Ok(None);
                        };
                        if n == 0 {
                            return Ok(None);
                        }
                        n
                    } else {
                        return Ok(None);
                    };
                    (&raw[..caret], Some(index))
                }
                None => (raw, None),
            };
            if !(4..=max_hex).contains(&base.len()) || !base.iter().all(u8::is_ascii_hexdigit) {
                return Ok(None);
            }
            if base.len() != max_hex {
                all_full = false;
            }
            parsed.push((base, parent));
        }
        let common = self.common_anchor()?;
        if self.has_history_overrides(&common, limits)?
            || self.config_bool("core.commitgraph")? == Some(false)
        {
            return Ok(None);
        }
        // Resolve each unique base selector ONCE (avoiding 5x ref/pack lookups
        // for `09fd63fe^1..^5`). Full-hex bases skip ref resolution completely.
        let mut unique_bases: Vec<(&[u8], ObjectId)> = Vec::new();
        let mut seen_bases: HashSet<&[u8]> = HashSet::with_capacity(parsed.len());
        if all_full {
            for &(base, _) in &parsed {
                if !seen_bases.insert(base) {
                    continue;
                }
                let Ok(id) = ObjectId::from_hex(base) else {
                    return Ok(None);
                };
                if id.kind() != self.object_hash() {
                    return Ok(None);
                }
                unique_bases.push((base, id));
            }
        } else {
            let db = self.inner.object_database()?;
            let mut reader = crate::store::odb::ReadSession::for_graph_tip(&db);
            let refs = self.inner.lookup_view()?;
            for &(base, _) in &parsed {
                if !seen_bases.insert(base) {
                    continue;
                }
                let Ok(oid) = self.resolve_commit_with_refs(BStr::new(base), &refs, &mut reader)
                else {
                    return Ok(None);
                };
                unique_bases.push((base, oid.into()));
            }
        }
        let distrusted = |error: &crate::store::Error| {
            matches!(
                error,
                crate::store::Error::Malformed(_)
                    | crate::store::Error::GenerationMismatch(_)
                    | crate::store::Error::Checksum(_)
            )
        };
        match WalkGraph::with_query(
            &common.sub(b"objects")?,
            self.object_hash(),
            &[],
            |graph, _| {
                let mut objects = crate::inspection::InspectionObjects::new(self, &common)?;
                if objects.has_replacements() {
                    return Ok(None);
                }
                let mut base_pos_map: HashMap<&[u8], u32> =
                    HashMap::with_capacity(unique_bases.len());
                for &(base, id) in &unique_bases {
                    let Some(pos) = graph.position(id.oid()) else {
                        return Ok(None);
                    };
                    base_pos_map.insert(base, pos);
                }
                let mut base_positions = Vec::with_capacity(parsed.len());
                let mut to_check = Vec::new();
                let mut seen_check: HashSet<u32> = HashSet::new();
                for &(base, parent) in &parsed {
                    let Some(&pos) = base_pos_map.get(base) else {
                        return Ok(None);
                    };
                    if parent.is_some() && seen_check.insert(pos) {
                        to_check.push((pos, 1));
                    }
                    base_positions.push((pos, parent));
                }
                if !to_check.is_empty()
                    && !self.entries_match(graph, &to_check, &[], &mut objects)?
                {
                    return Ok(None);
                }
                let mut starts = Vec::with_capacity(base_positions.len());
                for (pos, parent) in base_positions {
                    let target = match parent {
                        None => pos,
                        Some(n) => {
                            let Some(&p) = graph.parents(pos).get(n - 1) else {
                                return Ok(None);
                            };
                            p
                        }
                    };
                    starts.push(target);
                }
                self.fold_octopus_graph(graph, &starts, limits, &mut objects)
            },
        ) {
            Ok(Some(Ok(bases))) => Ok(bases),
            Ok(Some(Err(Error::Other(cause))))
                if cause
                    .downcast_ref::<crate::store::Error>()
                    .is_some_and(distrusted) =>
            {
                Ok(None)
            }
            Ok(Some(Err(error))) => Err(error),
            Ok(None) => Ok(None),
            Err(error) if distrusted(&error) => Ok(None),
            Err(error) => Err(error.into()),
        }
    }

    /// Generation-pruned multi-tip octopus fold over `WalkGraph` (when all
    /// roots are indexed) or iterative `try_paint_with` folds (handling
    /// unindexed suffixes and commit-graph-free ODB frontier walks).
    fn painted_octopus_bases(
        &self,
        roots: &[ObjectId],
        limits: GraphLimits,
    ) -> Result<Option<Vec<ObjectId>>, Error> {
        let common = self.common_anchor()?;
        if roots.len() < 2 || self.has_history_overrides(&common, limits)? {
            return Ok(None);
        }
        let mut objects = crate::inspection::InspectionObjects::new(self, &common)?;
        if objects.has_replacements() {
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
        if self.config_bool("core.commitgraph")? != Some(false) {
            match WalkGraph::with_query(
                &common.sub(b"objects")?,
                self.object_hash(),
                &[],
                |graph, _| {
                    let Some(starts) = roots
                        .iter()
                        .map(|id| graph.position(id.oid()))
                        .collect::<Option<Vec<_>>>()
                    else {
                        return Ok(None);
                    };
                    self.fold_octopus_graph(graph, &starts, limits, &mut objects)
                },
            ) {
                Ok(Some(Ok(Some(bases)))) => return Ok(Some(bases)),
                Ok(Some(Ok(None))) | Ok(None) => {}
                Ok(Some(Err(Error::Other(cause))))
                    if cause
                        .downcast_ref::<crate::store::Error>()
                        .is_some_and(distrusted) => {}
                Ok(Some(Err(error))) => return Err(error),
                Err(error) if distrusted(&error) => {}
                Err(error) => return Err(error.into()),
            }
        }
        // Fallback for unindexed suffixes or repositories without a commit-graph:
        // fold via bounded `try_paint_with` (graph + unindexed or ODB frontier).
        let mut bases = vec![roots[0]];
        for &next in &roots[1..] {
            if bases.len() == 1 && bases[0] == next {
                continue;
            }
            let mut step = Vec::with_capacity(1 + bases.len());
            step.push(next);
            step.extend_from_slice(&bases);
            let Some(next_bases) = self.try_paint_with(
                &step,
                limits,
                BaseOrder::ByDate,
                false,
                Some(&mut objects),
                None,
            )?
            else {
                return Ok(None);
            };
            bases = next_bases;
            if bases.is_empty() {
                break;
            }
        }
        Ok(Some(bases))
    }

    fn fold_octopus_graph(
        &self,
        graph: &WalkGraph,
        starts: &[u32],
        limits: GraphLimits,
        objects: &mut crate::inspection::InspectionObjects,
    ) -> Result<Option<Vec<ObjectId>>, Error> {
        if !graph.uses_v2()
            && starts.iter().any(|&p| {
                graph.unproven_generation(p).ok() == Some(crate::store::commit_graph::MAX_LEVEL)
            })
        {
            return Ok(None);
        }
        let mut unique = Vec::with_capacity(starts.len());
        let mut seen_starts = HashSet::with_capacity(starts.len());
        for &p in starts {
            if seen_starts.insert(p) {
                unique.push(p);
            }
        }
        let entry_seeds: Vec<(u32, u8)> = unique.iter().map(|&p| (p, 1)).collect();
        if !self.entries_match(graph, &entry_seeds, &[], objects)? {
            return Ok(None);
        }
        let bases = if unique.len() <= 1 {
            unique
        } else {
            // `merge-base --octopus` is commutative and associative: sorting
            // tips by ascending topological `level` (distance from root, NOT
            // committer timestamp) collapses the shortest branches first so
            // longer branches can prove reachability along their first-parent
            // chain in O(distance) without priority-queue painting every
            // intermediate side-branch commit.
            let mut ranked: Vec<(u64, u32)> =
                unique.into_iter().map(|p| (graph.level(p), p)).collect();
            ranked.sort_unstable_by_key(|&(lvl, _)| lvl);

            let mut paint = Paint::default();
            let mut bases = vec![ranked[0].1];
            let mut base_level = ranked[0].0;
            let mut above_base: Option<crate::store::commit_graph::BitSet> = None;
            let mut chain = Vec::new();
            let mut seeds = Vec::new();
            let mut fp_rows = 0usize;
            let mut fp_links = 0usize;

            for &(next_level, next) in &ranked[1..] {
                if bases.len() == 1 && bases[0] == next {
                    continue;
                }
                if bases.len() == 1 && next_level >= base_level {
                    let target = bases[0];
                    chain.clear();
                    let mut cur = next;
                    let mut reached = false;
                    loop {
                        if cur == target
                            || above_base.as_ref().is_some_and(|bits| bits.contains(cur))
                        {
                            reached = true;
                            break;
                        }
                        if graph.level(cur) < base_level {
                            break;
                        }
                        charge(&mut fp_rows, 1, "commits", limits.max_commits)?;
                        crate::store::bump_graph_visited_nodes();
                        chain.push(cur);
                        let parents = graph.parents(cur);
                        charge(
                            &mut fp_links,
                            parents.len(),
                            "parent links",
                            limits.max_parent_links,
                        )?;
                        let Some(&first) = parents.first() else {
                            break;
                        };
                        cur = first;
                    }
                    if reached {
                        if !chain.is_empty() {
                            let bits = above_base.get_or_insert_with(|| {
                                crate::store::commit_graph::BitSet::with_bits(graph.len())
                            });
                            for &node in &chain {
                                bits.insert(node);
                            }
                        }
                        continue;
                    }
                }
                paint.reset();
                seeds.clear();
                seeds.push((next, 1));
                for &base in &bases {
                    seeds.push((base, 2));
                }
                let Some(next_bases) = paint.bases(graph, &seeds, limits)? else {
                    return Ok(None);
                };
                bases = next_bases;
                if bases.is_empty() {
                    break;
                }
                if bases.len() == 1 {
                    base_level = graph.level(bases[0]);
                    above_base = None;
                }
            }
            bases
        };
        let mut dated = Vec::with_capacity(bases.len());
        for pos in bases {
            let id = ObjectId::from(graph.id(pos));
            if !objects.contains_local(id)? {
                return Ok(None);
            }
            let (kind, data) = objects.read(id)?;
            if kind != ObjectKind::Commit
                || !crate::rev_list::row_matches(graph, self.object_hash(), pos, &data)?
            {
                return Ok(None);
            }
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
        if dated.windows(2).any(|w| w[0].0 == w[1].0) {
            return Ok(None);
        }
        Ok(Some(dated.into_iter().map(|(_, id)| id).collect()))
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
        if !self.has_history_overrides(&common, limits)?
            && self.config_bool("core.commitgraph")? != Some(false)
            && crate::replace::for_reads(&self.inner)?.is_empty()
            && let Some(result) = WalkGraph::with_query(
                &common.sub(b"objects")?,
                self.object_hash(),
                &[],
                |graph, _| self.independent_with_walk_graph(graph, revisions, limits),
            )?
            && let Some(result) = result?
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
        // A lookup view probes sorted packed refs separately per name.
        // A large release set benefits from parsing the snapshot once.
        let refs = if revisions.len() >= 32 && revisions.iter().any(|r| r.starts_with(b"refs/")) {
            self.inner.open_ref_view()?
        } else {
            self.inner.lookup_view()?
        };
        let mut reader_slot: Option<
            crate::store::odb::ReadSession<crate::store::odb::ObjectDatabase>,
        > = None;
        if revisions.len() >= 256 {
            graph.prepare_wide_walk();
        }
        let mut resolved = Vec::with_capacity(revisions.len());
        let mut graph_positions = Vec::with_capacity(revisions.len());
        // Peeling reads and checks the commit itself. Only direct
        // positions still need physical coverage checks (ADR 0002).
        let mut unchecked = Vec::new();
        let mut all_graphed = true;
        let mut seen = HashSet::new();
        for &revision in revisions {
            let raw: &[u8] = revision.as_ref();
            let direct_pair = self.inner.resolve_peeled_name_only(raw, &refs)?;
            let direct = direct_pair.map(|(oid, _)| oid);
            if direct.is_some_and(|id| !seen.insert(ObjectId::from(id))) {
                continue;
            }
            if let Some((oid, peeled)) = direct_pair
                && let Some(pos) = graph
                    .position(oid)
                    .or_else(|| peeled.and_then(|target| graph.position(target)))
            {
                resolved.push(ResolvedTip::Graph(pos));
                if all_graphed {
                    graph_positions.push(pos);
                    unchecked.push(pos);
                }
                continue;
            }
            let reader = match &mut reader_slot {
                Some(reader) => reader,
                None => reader_slot.insert(crate::store::odb::ReadSession::new(
                    self.inner.object_database()?,
                )),
            };
            // Read each annotated release once. For a direct commit tag
            // the graph supplies the type and the same bulk presence check
            // as for bare commit arguments. Nested tags retain full peeling.
            if let Some(oid) = direct {
                let object = reader.read(oid)?;
                let mut lines = object.data.split(|&b| b == b'\n');
                if object.kind == ObjectKind::Tag.kernel()
                    && let Some(first) = lines.next()
                    && lines.next() == Some(b"type commit")
                    && lines
                        .next()
                        .and_then(|l| l.strip_prefix(b"tag "))
                        .is_some_and(|n| !n.is_empty())
                    && let Ok(target) = object_link_line(first, b"object ", self.object_hash())
                    && let Some(pos) = graph.position(target.oid())
                {
                    resolved.push(ResolvedTip::Graph(pos));
                    if all_graphed {
                        graph_positions.push(pos);
                        unchecked.push(pos);
                    }
                    continue;
                }
            }
            let commit_oid = match direct {
                Some(oid) => reader.peel(oid, Some(ObjectKind::Commit.kernel()))?.0,
                None => self.resolve_commit_with_refs(revision, &refs, reader)?,
            };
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
            let independent = independent_in_walk_graph(graph, &graph_positions, limits)?;
            let covered = match &reader_slot {
                Some(reader) => reader
                    .database()
                    .covers_graph_positions(graph, &unchecked)?,
                None => self
                    .inner
                    .object_database()?
                    .covers_graph_positions(graph, &unchecked)?,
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

    /// Resolve a history endpoint without opening a second pack catalog.
    pub(crate) fn inspection_commit(
        &self,
        revision: &BStr,
        objects: &mut crate::inspection::InspectionObjects,
    ) -> Result<ObjectId, Error> {
        let id = objects.resolve_revision(self, revision)?;
        let (oid, object) = objects.peel_tags(id)?;
        if object.kind != ObjectKind::Commit.kernel() {
            return Err(crate::store::Error::UnexpectedKind {
                expected: ObjectKind::Commit.kernel(),
                actual: object.kind,
            }
            .into());
        }
        Ok(oid.into())
    }

    pub(crate) fn commit_ids(&self, revisions: &[&BStr]) -> Result<Vec<ObjectId>, Error> {
        let db = self.inner.object_database()?;
        self.commit_ids_with(revisions, &mut crate::store::odb::ReadSession::new(&db))
    }

    pub(crate) fn commit_ids_with<D: std::borrow::Borrow<crate::store::odb::ObjectDatabase>>(
        &self,
        revisions: &[&BStr],
        reader: &mut crate::store::odb::ReadSession<D>,
    ) -> Result<Vec<ObjectId>, Error> {
        let refs = if revisions
            .iter()
            .all(|rev| rev.split(|&b| matches!(b, b'^' | b'~')).next() == Some(b"HEAD"))
        {
            self.inner.head_view()?
        } else {
            self.inner.lookup_view()?
        };
        revisions
            .iter()
            .map(|revision| {
                Ok(self
                    .resolve_commit_with_refs(revision, &refs, reader)?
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
        objects.expect_long_walk();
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

/// Single-pass parent + best-effort committer-timestamp decoder with exact
/// header validation parity against [`commit_parents`]. The returned timestamp
/// is strictly a priority hint (falling back to `0` if non-standard) so
/// historic/synthetic commits accepted by `commit_graph()` remain accepted.
fn commit_parents_and_time(data: &[u8], hash: HashKind) -> Result<(Vec<ObjectId>, i64), Error> {
    let mut headers = data.lines();
    object_link_line(headers.next().unwrap_or_default(), b"tree ", hash)?;
    let mut parents = Vec::new();
    for header in &mut headers {
        if !header.starts_with(b"parent ") {
            if header.starts_with(b"author ")
                && let Some(committer) = headers
                    .next()
                    .and_then(|line| line.strip_prefix(b"committer "))
            {
                let time = crate::log_show::Person::parse(committer)
                    .map(|person| person.seconds)
                    .unwrap_or(0);
                return Ok((parents, time));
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

fn independent_in_walk_graph(
    graph: &crate::store::commit_graph::WalkGraph,
    roots: &[u32],
    limits: GraphLimits,
) -> Result<Vec<ObjectId>, Error> {
    let mut unique = Vec::with_capacity(roots.len());
    let mut seen_root = HashSet::with_capacity(roots.len());
    for &pos in roots {
        if seen_root.insert(pos) {
            if unique.len() >= limits.max_commits {
                return Err(Error::GraphLimit {
                    resource: "commits",
                    limit: limits.max_commits,
                });
            }
            unique.push(pos);
        }
    }
    let mut ranked: Vec<_> = unique.iter().map(|&p| (graph.generation(p), p)).collect();
    if unique.len() <= 1 {
        return Ok(unique.into_iter().map(|p| graph.id(p).into()).collect());
    }
    // Seed every tip once. Follow first-parent chains before the side
    // branches: release tags often form one chain, so those branches may
    // all become irrelevant before we ever need to expand them.
    ranked.sort_unstable();
    let mut below = crate::store::commit_graph::BitSet::with_bits(graph.len());
    let mut remaining = unique.len();
    let mut commits = unique.len();
    let mut links = 0;
    // Settle the oldest outstanding tags first. Discovering an old tip
    // raises the generation floor and can discard whole side histories.
    let mut deferred = BinaryHeap::new();
    // Most release sets lie on one first-parent chain. Hold side
    // positions without ranking their parents until that chain runs out.
    let mut side = Vec::new();
    let mut seeds = ranked.iter().copied();
    let mut oldest = 0;
    let mut next = None;
    'paint: while let Some((rank, pos)) = next.take().or_else(|| seeds.next()).or_else(|| {
        deferred.extend(side.drain(..).map(|p| Reverse((graph.generation(p), p))));
        deferred.pop().map(|Reverse(item)| item)
    }) {
        while below.contains(ranked[oldest].1) {
            oldest += 1;
        }
        let min_gen = ranked[oldest].0;
        if rank < min_gen
            || (rank == min_gen
                && (graph.uses_v2() || rank < crate::store::commit_graph::MAX_LEVEL))
        {
            crate::store::bump_graph_pruned_edges(1);
            continue;
        }
        crate::store::bump_graph_visited_nodes();
        let parents = graph.parents(pos);
        charge(
            &mut links,
            parents.len(),
            "parent links",
            limits.max_parent_links,
        )?;
        for (index, &parent) in parents.iter().enumerate() {
            if !below.insert(parent) {
                continue;
            }
            if seen_root.contains(&parent) {
                // Its own seed covers its parents. Once a single tip
                // remains it cannot be below any other tip in a DAG.
                remaining -= 1;
                if remaining == 1 {
                    crate::store::bump_graph_pruned_edges(
                        deferred.len() + side.len() + seeds.len(),
                    );
                    break 'paint;
                }
                continue;
            }
            if index != 0 && seeds.len() != 0 && graph.len() <= limits.max_commits {
                charge(&mut commits, 1, "commits", limits.max_commits)?;
                side.push(parent);
                continue;
            }
            let generation = graph.generation(parent);
            if generation < min_gen {
                crate::store::bump_graph_pruned_edges(1);
                continue;
            }
            charge(&mut commits, 1, "commits", limits.max_commits)?;
            if index == 0 {
                next = Some((generation, parent));
            } else {
                deferred.push(Reverse((generation, parent)));
            }
        }
    }
    Ok(unique
        .into_iter()
        .filter(|&pos| !below.contains(pos))
        .map(|pos| graph.id(pos).into())
        .collect())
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
    let mut below_pos = crate::store::commit_graph::BitSet::with_bits(graph.len());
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
    below: &mut crate::store::commit_graph::BitSet,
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

/// Reachable object statistics. The arrays use commit, tree, blob, tag order.
pub struct RepositoryStructure {
    /// Local branches, tags, remote-tracking refs, and other refs.
    pub references: [u64; 4],
    pub counts: [u64; 4],
    pub inflated: [u64; 4],
    pub disk: [u64; 4],
    pub largest: [(u64, ObjectId); 4],
    pub parents: (u64, ObjectId),
    pub entries: (u64, ObjectId),
}

fn record_maximum(slot: &mut (u64, ObjectId), value: u64, id: ObjectId) {
    if slot.1.is_null() || value > slot.0 {
        *slot = (value, id);
    }
}

impl Repository {
    /// Walk the closure of refs (not reflogs or a detached HEAD). Share
    /// one pack catalog and never reconstruct blob bodies for statistics.
    pub fn repository_structure(&self) -> Result<RepositoryStructure, Error> {
        self.repository_structure_with_progress(|_| Ok(()))
    }

    /// Report the number of distinct reachable objects as the walk advances.
    pub fn repository_structure_with_progress(
        &self,
        mut progress: impl FnMut(usize) -> std::io::Result<()>,
    ) -> Result<RepositoryStructure, Error> {
        use crate::inspection::{decode_tree, object_link};
        use crate::store::odb::ReadSession;
        use rgit_kernel::tree::TreeMode;

        let hash = self.object_hash();
        let empty = (0, ObjectId::null(hash));
        let mut stats = RepositoryStructure {
            references: [0; 4],
            counts: [0; 4],
            inflated: [0; 4],
            disk: [0; 4],
            largest: [empty; 4],
            parents: empty,
            entries: empty,
        };
        let mut overrides =
            self.parent_overrides(&self.common_anchor()?, GraphLimits::default())?;
        let mut reader = ReadSession::new(self.inner.object_database()?);
        let mut pending = Vec::new();
        for reference in self.inner.query_refs(|_| true, true)?.into_iter().rev() {
            let category = if reference.name.starts_with(b"refs/heads/") {
                0
            } else if reference.name.starts_with(b"refs/tags/") {
                1
            } else if reference.name.starts_with(b"refs/remotes/") {
                2
            } else {
                3
            };
            stats.references[category] += 1;
            pending.push(ObjectId::from(reference.oid));
        }
        // Retain the first maximum in traversal order: newest commits
        // first, stable for equal dates, and children in tree order.
        let mut commits = BinaryHeap::new();
        let mut seen = HashSet::new();
        loop {
            while let Some(id) = pending.pop() {
                if !seen.insert(id) {
                    continue;
                }
                progress(seen.len())?;
                if seen.len() == 1024 {
                    reader.expect_long_walk();
                }
                let (kind, size, disk) = if id.is_empty_tree() {
                    // Git 2.56.1 reports zero even for a stored canonical empty tree.
                    (ObjectKind::Tree, 0, 0)
                } else {
                    let (kind, size) = reader.read_header(id.oid())?;
                    let physical = reader.replacement_oid(id.oid())?;
                    let disk = reader
                        .disk_size(physical)?
                        .ok_or(crate::store::Error::MissingObject(physical))?;
                    (ObjectKind::from(kind), size, disk)
                };
                let index = match kind {
                    ObjectKind::Commit => {
                        let data = reader.read(id.oid())?.data;
                        let (parents, time) = commit_parents_and_time(&data, hash)?;
                        let parents = overrides.take_parents(id, parents);
                        let tree = object_link(&data, b"tree ", hash)?;
                        commits.push((time, Reverse(seen.len()), id, size, tree, parents));
                        0
                    }
                    ObjectKind::Tree => {
                        let data = if id.is_empty_tree() {
                            Vec::new()
                        } else {
                            reader.read(id.oid())?.data
                        };
                        let entries = decode_tree(&data, hash)?;
                        record_maximum(&mut stats.entries, entries.len() as u64, id);
                        // Git measures direct blobs in tree order before
                        // descending into subdirectories in tree order.
                        for directories in [true, false] {
                            pending.extend(
                                entries
                                    .iter()
                                    .rev()
                                    .filter(|entry| {
                                        entry.mode != TreeMode::Gitlink
                                            && (entry.mode == TreeMode::Tree) == directories
                                    })
                                    .map(|entry| ObjectId::from(entry.oid)),
                            );
                        }
                        1
                    }
                    ObjectKind::Blob => 2,
                    ObjectKind::Tag => {
                        let tag = reader.read(id.oid())?;
                        pending.push(object_link(&tag.data, b"object ", hash)?);
                        3
                    }
                };
                stats.counts[index] += 1;
                stats.inflated[index] = stats.inflated[index]
                    .checked_add(size)
                    .ok_or(crate::store::Error::Limit("inflated object size total"))?;
                stats.disk[index] = stats.disk[index]
                    .checked_add(disk)
                    .ok_or(crate::store::Error::Limit("disk object size total"))?;
                if kind != ObjectKind::Commit {
                    record_maximum(&mut stats.largest[index], size, id);
                }
            }
            let Some((_, _, id, size, tree, parents)) = commits.pop() else {
                break;
            };
            record_maximum(&mut stats.largest[0], size, id);
            record_maximum(&mut stats.parents, parents.len() as u64, id);
            pending.extend(parents.into_iter().rev());
            pending.push(tree);
        }
        Ok(stats)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn id(value: u8) -> Result<ObjectId, Error> {
        ObjectId::from_hex(format!("{value:040x}").as_bytes()).map_err(|_| Error::InvalidShallow)
    }

    #[test]
    fn first_parent_prefix_counts_only_followed_edges() -> Result<(), Box<dyn std::error::Error>> {
        use crate::rev_list::{RevListOptions, merge_chain};
        use crate::store::{hotpath_counters, reset_hotpath_counters};
        for size in [64, 128, 256] {
            let dir = tempfile::tempdir()?;
            let (repo, ids) = merge_chain(dir.path(), size)?;
            let common = repo.common_anchor()?;
            // Every merge also has a second-parent shortcut to its grandparent.
            // It proves reachability but cannot shorten the counted range.
            let count = RevListOptions {
                first_parent: true,
                ..Default::default()
            };
            let probe = |limits, options| {
                repo.first_parent_distance(&common, ids[size - 51], ids[size - 1], limits, options)
            };
            reset_hotpath_counters();
            assert_eq!(probe(GraphLimits::default(), Some(&count))?, Some(50));
            assert_eq!(hotpath_counters().odb_frontier_visits, 50);
            reset_hotpath_counters();
            assert!(probe(GraphLimits::default(), None)?.is_some());
            let visits = hotpath_counters().odb_frontier_visits;
            assert!(
                (1..=50).contains(&visits),
                "{size} ancestor visits={visits}"
            );
            eprintln!("depth={size} first-parent=50 ancestor={visits}");
            reset_hotpath_counters();
            assert_eq!(
                repo.first_parent_distance(
                    &common,
                    ids[size - 1],
                    ids[size - 2],
                    GraphLimits::default(),
                    None
                )?,
                None
            );
            let miss = hotpath_counters().odb_frontier_visits;
            assert!(miss <= 64, "depth={size} speculative reads={miss}");
            assert_eq!(
                probe(
                    GraphLimits {
                        max_commits: 30,
                        max_parent_links: 128
                    },
                    Some(&count)
                )?,
                None
            );
            assert_eq!(
                probe(
                    GraphLimits {
                        max_commits: 100,
                        max_parent_links: 80
                    },
                    Some(&count)
                )?,
                None
            );
        }
        Ok(())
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
                paint.bases(&graph, &[(end, 1), (end - 2, 2)], limits)?,
                Some(vec![end - 2])
            );
            assert_eq!(paint.rows, 3);
            assert!(paint.slabs.iter().flatten().count() <= 2);
        }
        let mut paint = Paint::default();
        assert_eq!(
            paint.bases(&graph, &[(N - 1, 1), (0, 2)], limits)?,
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
            repo.painted_bases(&repo.commit_ids(&tips)?, limits, BaseOrder::ByDate)?,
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

    #[test]
    fn odb_frontier_merge_base_handles_clock_skew_shallow_corrupt_and_sha256()
    -> Result<(), Box<dyn std::error::Error>> {
        use crate::write::{CommitRequest, InitOptions, ObjectFormat, Signature};
        let limits = GraphLimits::default();
        let make_req = |msg: &[u8], seconds: i64| {
            let identity = Signature {
                name: b"Oracle".to_vec(),
                email: b"oracle@example.invalid".to_vec(),
                seconds,
                offset_minutes: 0,
            };
            CommitRequest {
                message: msg.to_vec(),
                author: identity.clone(),
                committer: identity,
                allow_empty: true,
            }
        };

        for object_format in [ObjectFormat::Sha1, ObjectFormat::Sha256] {
            let init_opts = InitOptions {
                object_format,
                ..Default::default()
            };

            // 1. Constant-work bound as ancient history below the merge base grows
            //    (no commit-graph file present).
            let mut mb_work = Vec::new();
            let mut anc_true_work = Vec::new();
            let mut anc_false_work = Vec::new();
            for n in [32usize, 128, 256] {
                let root = tempfile::tempdir()?;
                let repo = crate::write::init(root.path(), &init_opts)?;
                let tree = repo.mktree(b"", false, false)?;
                let mut chain = Vec::new();
                for i in 0..n {
                    let parents: Vec<_> = chain.last().copied().into_iter().collect();
                    chain.push(repo.commit_tree(
                        tree,
                        &parents,
                        &make_req(b"base\n", 1_700_000_000 + i as i64),
                    )?);
                }
                let base = chain[n - 1];
                let left1 = repo.commit_tree(tree, &[base], &make_req(b"l1\n", 1_700_001_000))?;
                let left2 = repo.commit_tree(tree, &[left1], &make_req(b"l2\n", 1_700_001_001))?;
                let right1 = repo.commit_tree(tree, &[base], &make_req(b"r1\n", 1_700_001_002))?;
                let right2 =
                    repo.commit_tree(tree, &[right1], &make_req(b"r2\n", 1_700_001_003))?;

                ODB_FRONTIER_VISITS.set(0);
                let got = repo.merge_bases(
                    BStr::new(&left2.to_string()),
                    BStr::new(&right2.to_string()),
                    limits,
                )?;
                mb_work.push(ODB_FRONTIER_VISITS.get());
                assert_eq!(got, vec![base]);

                ODB_FRONTIER_VISITS.set(0);
                assert!(repo.is_ancestor(
                    BStr::new(&base.to_string()),
                    BStr::new(&left2.to_string()),
                    limits,
                )?);
                anc_true_work.push(ODB_FRONTIER_VISITS.get());

                ODB_FRONTIER_VISITS.set(0);
                assert!(!repo.is_ancestor(
                    BStr::new(&right2.to_string()),
                    BStr::new(&left2.to_string()),
                    limits,
                )?);
                anc_false_work.push(ODB_FRONTIER_VISITS.get());
            }
            assert!(
                mb_work.iter().all(|&v| v == mb_work[0] && v <= 6),
                "{object_format:?} merge_bases work grew with history: {mb_work:?}"
            );
            assert!(
                anc_true_work
                    .iter()
                    .all(|&v| v == anc_true_work[0] && v <= 4),
                "{object_format:?} is_ancestor(true) work grew: {anc_true_work:?}"
            );
            assert!(
                anc_false_work
                    .iter()
                    .all(|&v| v == anc_false_work[0] && v <= 6),
                "{object_format:?} is_ancestor(false) work grew: {anc_false_work:?}"
            );

            // 2. Adversarial clock skew, identical timestamps, criss-cross,
            //    octopus merges, root/self/duplicate inputs, disjoint roots,
            //    and shallow boundaries.
            let root = tempfile::tempdir()?;
            let repo = crate::write::init(root.path(), &init_opts)?;
            let tree = repo.mktree(b"", false, false)?;
            let ancient = repo.commit_tree(tree, &[], &make_req(b"ancient\n", 4_000_000_000))?;
            let mid = repo.commit_tree(tree, &[ancient], &make_req(b"mid\n", 0))?;
            let lca = repo.commit_tree(tree, &[mid], &make_req(b"lca\n", 100))?;
            // Secondary skewed path reaching `ancient` directly from both sides.
            let left_tip = repo.commit_tree(tree, &[lca, ancient], &make_req(b"lt\n", 50))?;
            let right_tip = repo.commit_tree(tree, &[lca, ancient], &make_req(b"rt\n", 60))?;
            let full = {
                let g = repo.commit_graph(&[left_tip, right_tip], limits)?;
                repo.order_bases(&g, g.merge_bases()?)?
            };
            ODB_FRONTIER_VISITS.set(0);
            let fast = repo.merge_bases(
                BStr::new(&left_tip.to_string()),
                BStr::new(&right_tip.to_string()),
                limits,
            )?;
            assert_eq!(fast, vec![lca]);
            assert_eq!(fast, full);
            assert!(
                ODB_FRONTIER_VISITS.get() <= 5,
                "skewed single-LCA must collapse via bounded COVERED drain"
            );

            // Self / duplicate / root inputs.
            assert_eq!(
                repo.merge_bases(
                    BStr::new(&left_tip.to_string()),
                    BStr::new(&left_tip.to_string()),
                    limits,
                )?,
                vec![left_tip]
            );
            assert!(repo.is_ancestor(
                BStr::new(&left_tip.to_string()),
                BStr::new(&left_tip.to_string()),
                limits,
            )?);
            assert_eq!(
                repo.merge_bases(
                    BStr::new(&ancient.to_string()),
                    BStr::new(&left_tip.to_string()),
                    limits,
                )?,
                vec![ancient]
            );
            assert!(repo.is_ancestor(
                BStr::new(&ancient.to_string()),
                BStr::new(&left_tip.to_string()),
                limits,
            )?);
            assert!(!repo.is_ancestor(
                BStr::new(&left_tip.to_string()),
                BStr::new(&ancient.to_string()),
                limits,
            )?);

            // Criss-cross merge (two distinct LCAs with equal timestamps).
            let cc_a = repo.commit_tree(tree, &[lca], &make_req(b"cca\n", 200))?;
            let cc_b = repo.commit_tree(tree, &[lca], &make_req(b"ccb\n", 200))?;
            let cc_l = repo.commit_tree(tree, &[cc_a, cc_b], &make_req(b"ccl\n", 200))?;
            let cc_r = repo.commit_tree(tree, &[cc_b, cc_a], &make_req(b"ccr\n", 200))?;
            let cc_full = {
                let g = repo.commit_graph(&[cc_l, cc_r], limits)?;
                repo.order_bases(&g, g.merge_bases()?)?
            };
            let cc_fast = repo.merge_bases(
                BStr::new(&cc_l.to_string()),
                BStr::new(&cc_r.to_string()),
                limits,
            )?;
            assert_eq!(cc_fast.len(), 2);
            assert_eq!(cc_fast, cc_full);
            assert!(!repo.is_ancestor(
                BStr::new(&cc_l.to_string()),
                BStr::new(&cc_r.to_string()),
                limits,
            )?);

            // Octopus merge (3 parents) + hypothetical merge bases with duplicates.
            let octo_c = repo.commit_tree(tree, &[lca], &make_req(b"octoc\n", 150))?;
            let octo = repo.commit_tree(
                tree,
                &[left_tip, right_tip, octo_c],
                &make_req(b"octo\n", 300),
            )?;
            let many_roots = [octo_c, octo, right_tip, octo_c];
            let many_expected = {
                let g = repo.commit_graph(&many_roots, limits)?;
                repo.order_bases(&g, g.hypothetical_bases(g.roots[0], &g.roots[1..]))?
            };
            assert_eq!(
                repo.hypothetical_merge_bases(&many_roots, limits)?,
                many_expected
            );
            assert!(repo.is_ancestor(
                BStr::new(&octo_c.to_string()),
                BStr::new(&octo.to_string()),
                limits,
            )?);

            // Disjoint roots must return empty bases and false ancestry.
            let orphan = repo.commit_tree(tree, &[], &make_req(b"orphan\n", 300))?;
            assert!(
                repo.merge_bases(
                    BStr::new(&left_tip.to_string()),
                    BStr::new(&orphan.to_string()),
                    limits,
                )?
                .is_empty()
            );
            assert!(!repo.is_ancestor(
                BStr::new(&orphan.to_string()),
                BStr::new(&left_tip.to_string()),
                limits,
            )?);

            // Shallow boundary cutting off `lca`: `mid` and `ancient` become unreachable
            // through `lca` (only reachable via the direct second parent of `left_tip`/`right_tip`).
            std::fs::write(root.path().join(".git/shallow"), format!("{lca}\n"))?;
            let shallow_full = {
                let g = repo.commit_graph(&[mid, lca], limits)?;
                repo.order_bases(&g, g.merge_bases()?)?
            };
            assert!(shallow_full.is_empty());
            assert!(
                repo.merge_bases(
                    BStr::new(&mid.to_string()),
                    BStr::new(&lca.to_string()),
                    limits,
                )?
                .is_empty()
            );
            assert!(!repo.is_ancestor(
                BStr::new(&mid.to_string()),
                BStr::new(&lca.to_string()),
                limits,
            )?);
        }

        // 3. Corrupt / missing parent & non-commit parent must fail closed.
        let root = tempfile::tempdir()?;
        let repo = crate::write::init(root.path(), &InitOptions::default())?;
        let blob = repo.write_blob(b"not a commit\n")?;
        let tree = repo.mktree(b"", false, false)?;
        let missing_hex = "11".repeat(20);
        let raw_missing_parent = format!(
            "tree {tree}\nparent {missing_hex}\nauthor A <a@b> 100 +0000\ncommitter A <a@b> 100 +0000\n\nbroken\n"
        );
        let broken_missing =
            repo.write_loose_object(ObjectKind::Commit, raw_missing_parent.as_bytes())?;
        let raw_blob_parent = format!(
            "tree {tree}\nparent {blob}\nauthor A <a@b> 100 +0000\ncommitter A <a@b> 100 +0000\n\nbadkind\n"
        );
        let broken_kind =
            repo.write_loose_object(ObjectKind::Commit, raw_blob_parent.as_bytes())?;
        let healthy = repo.commit_tree(tree, &[], &make_req(b"ok\n", 100))?;
        // 4. Historic/synthetic commits accepted by `commit_parents()` (e.g.
        //    unusual author/committer timestamp or missing `\n\n` message
        //    separator) must remain accepted by `odb_frontier_walk`.
        let raw_quirky_child = format!(
            "tree {tree}\nparent {healthy}\nauthor Quirky <> bad-tz\ncommitter Quirky <> bad-tz"
        );
        let quirky_child =
            repo.write_loose_object(ObjectKind::Commit, raw_quirky_child.as_bytes())?;
        assert_eq!(
            repo.merge_bases(
                BStr::new(&healthy.to_string()),
                BStr::new(&quirky_child.to_string()),
                limits,
            )?,
            vec![healthy]
        );
        assert!(repo.is_ancestor(
            BStr::new(&healthy.to_string()),
            BStr::new(&quirky_child.to_string()),
            limits,
        )?);
        assert!(
            repo.merge_bases(
                BStr::new(&broken_missing.to_string()),
                BStr::new(&healthy.to_string()),
                limits,
            )
            .is_err()
        );
        assert!(matches!(
            repo.merge_bases(
                BStr::new(&broken_kind.to_string()),
                BStr::new(&healthy.to_string()),
                limits,
            ),
            Err(Error::UnexpectedKind {
                expected: ObjectKind::Commit,
                actual: ObjectKind::Blob,
            })
        ));
        assert!(matches!(
            repo.is_ancestor(
                BStr::new(&healthy.to_string()),
                BStr::new(&broken_kind.to_string()),
                limits,
            ),
            Err(Error::UnexpectedKind {
                expected: ObjectKind::Commit,
                actual: ObjectKind::Blob,
            })
        ));
        Ok(())
    }

    #[test]
    fn dst_odb_frontier_state_machine_invariants_cycles_and_faults() -> Result<(), Error> {
        let oid = |n: u8| id(n + 1);
        let limits = GraphLimits::default();

        // 1. Cyclic graphs must always terminate without panicking or looping.
        //    When a cycle among common ancestors is expanded while another live
        //    node remains, every cyclic candidate becomes COVERED and falls back
        //    so `commit_graph()` / `Dag` reports `Error::GraphCycle`.
        let a = oid(0)?;
        let b = oid(1)?;
        let c = oid(2)?;
        let l = oid(3)?;
        let r = oid(4)?;
        let tail = oid(5)?;
        let cyclic_expanded: HashMap<ObjectId, (Vec<ObjectId>, i64)> = HashMap::from([
            (a, (vec![b], 20)),
            (b, (vec![a], 25)),
            (tail, (vec![], 5)),
            (l, (vec![a, tail], 30)),
            (r, (vec![b], 40)),
        ]);
        let outcome = odb_frontier_walk_with(&[l, r], limits, false, 128, 32, |node| {
            cyclic_expanded
                .get(&node)
                .cloned()
                .ok_or(Error::InvalidShallow)
        })?;
        assert_eq!(outcome, OdbFrontierOutcome::Fallback);

        // Even when a cycle sits directly at the early-stop frontier, the walk
        // terminates in bounded steps without looping or panicking.
        let cyclic_frontier: HashMap<ObjectId, (Vec<ObjectId>, i64)> = HashMap::from([
            (a, (vec![b], 10)),
            (b, (vec![a], 20)),
            (l, (vec![a], 30)),
            (r, (vec![b], 40)),
        ]);
        let mut visits = 0usize;
        let _ = odb_frontier_walk_with(&[l, r], limits, false, 128, 32, |node| {
            visits += 1;
            cyclic_frontier
                .get(&node)
                .cloned()
                .ok_or(Error::InvalidShallow)
        })?;
        assert!(visits <= 4, "cyclic frontier must terminate in <= 4 visits");

        // Self-loop must terminate cleanly.
        let self_loop = HashMap::from([(a, (vec![a], 0)), (b, (vec![], 0))]);
        let outcome = odb_frontier_walk_with(&[a, b], limits, false, 128, 32, |node| {
            self_loop.get(&node).cloned().ok_or(Error::InvalidShallow)
        })?;
        assert_eq!(outcome, OdbFrontierOutcome::Exact(Vec::new()));

        // 2. Extreme timestamps (i64::MIN, -1, 0, i64::MAX) across skewed DAGs
        //    must match brute-force transitive closure 100%.
        let mut rng = 0x9e37_79b9_7f4a_7c15_u64;
        let mut next = || {
            rng ^= rng << 13;
            rng ^= rng >> 7;
            rng ^= rng << 17;
            rng
        };
        let extreme_times = [i64::MIN, -1_000_000, -1, 0, 1, 100, i64::MAX];
        for _ in 0..200 {
            let n = 4 + (next() as usize % 9);
            let ids: Vec<_> = (0..n).map(|i| oid(i as u8)).collect::<Result<_, _>>()?;
            let mut parents = vec![Vec::<usize>::new(); n];
            let mut times = vec![0i64; n];
            for i in 0..n {
                times[i] = extreme_times[next() as usize % extreme_times.len()];
                for p in 0..i {
                    if next() % 3 == 0 {
                        parents[i].push(p);
                    }
                }
            }
            let by_id: HashMap<ObjectId, usize> = ids
                .iter()
                .copied()
                .enumerate()
                .map(|(i, id)| (id, i))
                .collect();
            let reach = |start: usize| -> Vec<bool> {
                let mut vis = vec![false; n];
                let mut stack = vec![start];
                while let Some(u) = stack.pop() {
                    if !vis[u] {
                        vis[u] = true;
                        stack.extend(&parents[u]);
                    }
                }
                vis
            };
            let left = next() as usize % n;
            let right = next() as usize % n;
            let rl = reach(left);
            let rr = reach(right);
            let common: Vec<usize> = (0..n).filter(|&i| rl[i] && rr[i]).collect();
            let expected_lcas: Vec<ObjectId> = common
                .iter()
                .copied()
                .filter(|&cand| {
                    !common
                        .iter()
                        .any(|&other| other != cand && reach(other)[cand])
                })
                .map(|i| ids[i])
                .collect();
            let expected_anc = rr[left];

            let mb =
                odb_frontier_walk_with(&[ids[left], ids[right]], limits, false, 64, 32, |id| {
                    let idx = by_id[&id];
                    Ok((parents[idx].iter().map(|&p| ids[p]).collect(), times[idx]))
                })?;
            match mb {
                OdbFrontierOutcome::Exact(found) => assert_eq!(found, expected_lcas),
                OdbFrontierOutcome::Fallback => assert!(expected_lcas.len() >= 2),
                OdbFrontierOutcome::Ancestor(_) => unreachable!(),
            }

            let anc =
                odb_frontier_walk_with(&[ids[left], ids[right]], limits, true, 64, 32, |id| {
                    let idx = by_id[&id];
                    Ok((parents[idx].iter().map(|&p| ids[p]).collect(), times[idx]))
                })?;
            assert_eq!(anc, OdbFrontierOutcome::Ancestor(expected_anc));
        }

        // 3. Node limit, drain limit, GraphLimits, and fault injection boundaries.
        let chain: HashMap<ObjectId, (Vec<ObjectId>, i64)> = HashMap::from([
            (a, (vec![], 1000)),
            (b, (vec![a], 10)),
            (c, (vec![b], 100)),
            (l, (vec![c, a], 50)),
            (r, (vec![c, a], 60)),
        ]);
        // Node cap too small -> clean Fallback.
        assert_eq!(
            odb_frontier_walk_with(&[l, r], limits, false, 3, 32, |id| Ok(chain[&id].clone()))?,
            OdbFrontierOutcome::Fallback
        );
        // Zero drain limit with skewed duplicate candidate -> clean Fallback;
        // drain limit >= 2 -> collapses to Exact([c]).
        assert_eq!(
            odb_frontier_walk_with(&[l, r], limits, false, 64, 0, |id| Ok(chain[&id].clone()))?,
            OdbFrontierOutcome::Fallback
        );
        assert_eq!(
            odb_frontier_walk_with(&[l, r], limits, false, 64, 4, |id| Ok(chain[&id].clone()))?,
            OdbFrontierOutcome::Exact(vec![c])
        );
        // Fault injected on commit read propagates error without swallowing.
        assert!(matches!(
            odb_frontier_walk_with(&[l, r], limits, false, 64, 4, |id| {
                if id == c {
                    Err(Error::UnexpectedKind {
                        expected: ObjectKind::Commit,
                        actual: ObjectKind::Tree,
                    })
                } else {
                    Ok(chain[&id].clone())
                }
            }),
            Err(Error::UnexpectedKind {
                expected: ObjectKind::Commit,
                actual: ObjectKind::Tree,
            })
        ));
        // Tight GraphLimits are enforced without double-charging re-queued nodes.
        assert!(matches!(
            odb_frontier_walk_with(
                &[l, r],
                GraphLimits {
                    max_commits: 2,
                    max_parent_links: 100,
                },
                false,
                64,
                4,
                |id| Ok(chain[&id].clone()),
            ),
            Err(Error::GraphLimit {
                resource: "commits",
                limit: 2,
            })
        ));
        assert!(matches!(
            odb_frontier_walk_with(
                &[l, r],
                GraphLimits {
                    max_commits: 100,
                    max_parent_links: 3,
                },
                false,
                64,
                4,
                |id| Ok(chain[&id].clone()),
            ),
            Err(Error::GraphLimit {
                resource: "parent links",
                limit: 3,
            })
        ));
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
