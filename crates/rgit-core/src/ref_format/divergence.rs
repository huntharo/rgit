//! Batched reachability for ref-filter. Each pair owns two adjacent bits.
//! Propagate them child first so a row contributes exactly once. A row
//! reached from both ends contributes to neither count.
use super::{Candidate, Context, Field, Node, RefWarning, RowObjects, Tracking};
use crate::{
    BStr, Error, GraphLimits, ObjectId, ObjectKind, history_filter::LogGraph,
    rev_list::row_matches, store::commit_graph::WalkGraph,
};
use std::{
    collections::{BinaryHeap, HashSet},
    rc::Rc,
};

type Pair = (ObjectId, ObjectId);
type Counts = (usize, usize);

#[derive(Default)]
struct Requests<'a> {
    bases: HashSet<&'a str>,
    upstream: bool,
    push: bool,
}

impl<'a> Requests<'a> {
    fn field(&mut self, field: &'a Field) {
        match field {
            Field::AheadBehind(name) => {
                self.bases.insert(name);
            }
            Field::Upstream(Tracking::Track { .. } | Tracking::TrackShort) => self.upstream = true,
            Field::Push(Tracking::Track { .. } | Tracking::TrackShort) => self.push = true,
            _ => {}
        }
    }

    fn visit(&mut self, nodes: &'a [Node]) {
        for node in nodes {
            match node {
                Node::Literal(_) => {}
                Node::Atom(atom) => self.field(&atom.field),
                Node::Align { body, .. } => self.visit(body),
                Node::If {
                    test,
                    then,
                    otherwise,
                    ..
                } => {
                    self.visit(test);
                    self.visit(then);
                    self.visit(otherwise);
                }
            }
        }
    }
}

impl Context<'_> {
    pub(super) fn prepare_counts(
        &mut self,
        query: &super::RefQuery<'_>,
        candidates: &[Candidate<'_>],
        count: usize,
        warnings: &mut Vec<RefWarning>,
    ) -> Result<(), Error> {
        let mut requests = Requests::default();
        for key in query.sort {
            requests.field(&key.atom.field);
        }
        requests.visit(&query.format.nodes);
        if candidates.is_empty()
            || (requests.bases.is_empty() && !requests.upstream && !requests.push)
        {
            return Ok(());
        }
        for name in requests.bases {
            self.bases.insert(
                name.to_owned(),
                self.repo.commit_id(BStr::new(name.as_bytes()))?,
            );
        }
        // Git diagnoses every selected non-commit, including rows beyond
        // --count. Paint only distinct pairs needed for sorting or output.
        let mut pairs = Vec::new();
        let mut seen = HashSet::new();
        let mut add = |pair: Pair| {
            if pair.0 != pair.1 && seen.insert(pair) {
                pairs.push(pair);
            }
        };
        for (index, candidate) in candidates.iter().enumerate() {
            if !self.bases.is_empty() {
                let id = self
                    .peeled_id(candidate, &mut RowObjects::default())?
                    .unwrap_or(candidate.id);
                let kind = self.metadata(id)?.0;
                if kind != ObjectKind::Commit {
                    warnings.push(RefWarning::NonCommit(candidate.id, kind));
                } else if index < count {
                    for &base in self.bases.values() {
                        add((id, base));
                    }
                }
            }
            if index >= count {
                continue;
            }
            for (requested, push) in [(requests.upstream, false), (requests.push, true)] {
                if requested
                    && let Some(name) = self.destination(candidate, push).and_then(|d| d.tracking)
                    && let Some(id) = self.tracking_id(&name)?
                {
                    add((candidate.id, id));
                }
            }
        }
        if !pairs.is_empty() {
            let counts = self.count_pairs(&pairs)?;
            self.ahead_behind.extend(pairs.into_iter().zip(counts));
        }
        Ok(())
    }

    pub(super) fn counts(&mut self, pair: Pair) -> Result<Counts, Error> {
        if pair.0 == pair.1 {
            return Ok((0, 0));
        }
        if let Some(&value) = self.ahead_behind.get(&pair) {
            return Ok(value);
        }
        // A single verified tag can also be rendered outside a listing.
        let value = self.count_pairs(&[pair])?[0];
        self.ahead_behind.insert(pair, value);
        Ok(value)
    }

    fn count_pairs(&mut self, pairs: &[Pair]) -> Result<Vec<Counts>, Error> {
        let common = self.repo.common_anchor()?;
        let limits = GraphLimits::default();
        let mut cuts = self.repo.parent_overrides(&common, limits)?;
        let hash = self.repo.object_hash();
        let roots: Vec<_> = pairs.iter().flat_map(|&(a, b)| [a, b]).collect();
        if cuts.is_empty()
            && !self.objects.has_replacements()
            && self.repo.config_bool("core.commitgraph")? != Some(false)
            && let Some(rows) = WalkGraph::load(&common.sub(b"objects")?, hash)?
        {
            let mut graph = LogGraph::new(&rows);
            let starts =
                graph.load_with_overrides(&roots, &mut self.objects, hash, limits, None)?;
            let mut checked = HashSet::new();
            let mut valid = true;
            for pos in graph.indexed_entries(&starts) {
                if checked.insert(pos) {
                    let (kind, data) = self.objects.read(rows.id(pos).into())?;
                    if graph.saturated(pos)
                        || kind != ObjectKind::Commit
                        || !row_matches(&rows, hash, pos, &data)?
                    {
                        valid = false;
                        break;
                    }
                }
            }
            if valid {
                let (counts, visited) = paint(&graph, &starts, rows.len())?;
                if self
                    .repo
                    .inner
                    .object_database()?
                    .covers_graph_positions(&rows, &visited)?
                {
                    return Ok(counts);
                }
            }
        }
        let rows = WalkGraph::default();
        let mut graph = LogGraph::new(&rows);
        self.objects.expect_long_walk();
        let starts =
            graph.load_with_overrides(&roots, &mut self.objects, hash, limits, Some(&mut cuts))?;
        Ok(paint(&graph, &starts, 0)?.0)
    }
}

// Bit-sliced counters. Add a bit to each of 64 independent counters in
// parallel. Only carry bits need to advance to the next plane.
#[derive(Default)]
struct Counters([u64; 32]);

impl Counters {
    fn add(&mut self, bits: u64) {
        const EVEN: u64 = 0x5555_5555_5555_5555;
        let both = bits & (bits >> 1) & EVEN;
        let mut carry = bits ^ (both | both << 1);
        for plane in &mut self.0 {
            if carry == 0 {
                break;
            }
            let next = *plane & carry;
            *plane ^= carry;
            carry = next;
        }
    }

    fn get(&self, bit: usize) -> usize {
        self.0
            .iter()
            .rev()
            .fold(0, |n, word| (n << 1) | ((word >> bit) & 1) as usize)
    }
}

fn paint(
    graph: &LogGraph<'_>,
    starts: &[u32],
    indexed: usize,
) -> Result<(Vec<Counts>, Vec<u32>), Error> {
    // Limit the width of each frontier. The graph, including all commits
    // missing from the index, is loaded only once even for huge ref sets.
    const BITS: usize = 4096;
    let mut counts = Vec::with_capacity(starts.len() / 2);
    let mut visited = Vec::new();
    let mut pending = BinaryHeap::new();
    let mut masks: Vec<Option<Rc<Vec<u64>>>> = vec![None; graph.len()];
    for chunk in starts.chunks(BITS) {
        let width = chunk.len().div_ceil(64);
        let mut totals: Vec<_> = (0..width).map(|_| Counters::default()).collect();
        let mut live = 0usize;
        for (i, &pos) in chunk.iter().enumerate() {
            let slot = &mut masks[pos as usize];
            if slot.is_none() {
                pending.push((graph.rank(pos)?, pos));
                live += 1;
            }
            let mask = slot.get_or_insert_with(|| Rc::new(vec![0; width]));
            Rc::make_mut(mask)[i / 64] |= 1 << (i % 64);
        }
        let full = |mask: &[u64]| mask.iter().all(|&w| w == u64::MAX);
        // Padding bits are permanently set so "all reached" is one test.
        if !chunk.len().is_multiple_of(64) {
            for &pos in chunk {
                if let Some(mask) = &mut masks[pos as usize] {
                    Rc::make_mut(mask)[width - 1] |= u64::MAX << (chunk.len() % 64);
                }
            }
        }
        while live > 0 {
            let Some((_, pos)) = pending.pop() else {
                return Err(Error::GraphCycle);
            };
            let Some(mask) = masks[pos as usize].take() else {
                return Err(Error::GraphCycle);
            };
            crate::store::bump_graph_visited_nodes();
            if (pos as usize) < indexed {
                visited.push(pos);
            }
            let complete = full(&mask);
            if !complete {
                live -= 1;
                for (total, &word) in totals.iter_mut().zip(mask.iter()) {
                    total.add(word);
                }
            }
            for &parent in graph.parents(pos).iter() {
                let slot = &mut masks[parent as usize];
                if let Some(prior) = slot {
                    if !Rc::ptr_eq(prior, &mask) && !full(prior) {
                        for (dst, src) in Rc::make_mut(prior).iter_mut().zip(mask.iter()) {
                            *dst |= src;
                        }
                        if full(prior) {
                            live -= 1;
                        }
                    }
                } else {
                    pending.push((graph.rank(parent)?, parent));
                    *slot = Some(mask.clone());
                    live += usize::from(!complete);
                }
            }
        }
        // Only common ancestors remain. No parent below them can count.
        for (_, pos) in pending.drain() {
            masks[pos as usize] = None;
        }
        for i in (0..chunk.len()).step_by(2) {
            let total = &totals[i / 64];
            counts.push((total.get(i % 64), total.get(i % 64 + 1)));
        }
    }
    Ok((counts, visited))
}
