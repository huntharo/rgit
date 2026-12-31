//! Batched reachability for ref-filter. Each pair owns two adjacent bits.
//! Propagate them child first so a row contributes exactly once. A row
//! reached from both ends contributes to neither count.
use super::{Candidate, Context, Field, Node, RefWarning, RowObjects, Tracking};
use crate::{
    BStr, Error, GraphLimits, ObjectId, ObjectKind, history_filter::LogGraph,
    rev_list::row_matches, store::commit_graph::WalkGraph,
};
use rgit_kernel::dag::divergence::{Divergence, MAX_TIPS};
use std::collections::{BinaryHeap, HashSet};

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
                // The test always runs. Render resolves only the selected
                // arm, including any tracking refs that may be missing.
                Node::If { test, .. } => self.visit(test),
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
        let roots: Vec<_> = pairs.iter().flat_map(|&(a, b)| [a, b]).collect();
        if let Some(counts) = self.repo.with_ref_graph_indexed(
            &roots,
            self.objects()?,
            |graph, starts, indexed| {
                let result = paint(graph, starts, indexed)?;
                crate::store::count_work(|work| {
                    work.divergence_coverage_positions += result.1.len()
                });
                Ok(result)
            },
        )? {
            return Ok(counts);
        }
        if pairs.len() <= 16 {
            let repo = self.repo;
            let objects = self.objects()?;
            let mut out = Vec::with_capacity(pairs.len());
            for &(a, b) in pairs {
                out.push(repo.ahead_behind_with_objects(a, b, Some(objects))?);
            }
            return Ok(out);
        }
        self.repo
            .with_ref_graph(&roots, self.objects()?, |graph, starts, indexed| {
                let result = paint(graph, starts, indexed)?;
                crate::store::count_work(|work| {
                    work.divergence_coverage_positions += result.1.len()
                });
                Ok(result)
            })
    }
}

impl crate::Repository {
    /// Share entry checks, loose history and physical coverage across an
    /// entire ref query. A stale graph invalidates the complete result.
    pub(crate) fn with_ref_graph_indexed<T>(
        &self,
        roots: &[ObjectId],
        objects: &mut crate::inspection::InspectionObjects,
        walk: impl Fn(&LogGraph<'_>, &[u32], usize) -> Result<(T, Vec<u32>), Error>,
    ) -> Result<Option<T>, Error> {
        let common = self.common_anchor()?;
        let limits = GraphLimits::default();
        let cuts = self.parent_overrides(&common, limits)?;
        let hash = self.object_hash();
        if cuts.is_empty()
            && !objects.has_replacements()
            && self.config_bool("core.commitgraph")? != Some(false)
            && let Some(rows) = match WalkGraph::load(&common.sub(b"objects")?, hash) {
                Ok(rows) => rows,
                Err(
                    crate::store::Error::Malformed(_)
                    | crate::store::Error::GenerationMismatch(_)
                    | crate::store::Error::Checksum(_),
                ) => None,
                Err(error) => return Err(error.into()),
            }
        {
            let mut graph = LogGraph::new(&rows);
            let starts = graph.load_with_overrides(roots, objects, hash, limits, None)?;
            let mut checked = HashSet::new();
            let mut valid = true;
            for pos in graph.indexed_entries(&starts) {
                if checked.insert(pos) {
                    let (kind, data) = objects.read(rows.id(pos).into())?;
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
                let (result, visited) = walk(&graph, &starts, rows.len())?;
                if rows.covered(&self.inner.object_database()?, &visited)? {
                    return Ok(Some(result));
                }
            }
        }
        Ok(None)
    }

    pub(crate) fn with_ref_graph<T>(
        &self,
        roots: &[ObjectId],
        objects: &mut crate::inspection::InspectionObjects,
        walk: impl Fn(&LogGraph<'_>, &[u32], usize) -> Result<(T, Vec<u32>), Error>,
    ) -> Result<T, Error> {
        if let Some(result) = self.with_ref_graph_indexed(roots, objects, &walk)? {
            return Ok(result);
        }
        let common = self.common_anchor()?;
        let limits = GraphLimits::default();
        let mut cuts = self.parent_overrides(&common, limits)?;
        let hash = self.object_hash();
        let rows = WalkGraph::default();
        let mut graph = LogGraph::new(&rows);
        objects.expect_long_walk();
        let starts = graph.load_with_overrides(roots, objects, hash, limits, Some(&mut cuts))?;
        Ok(walk(&graph, &starts, 0)?.0)
    }
}

fn paint(
    graph: &LogGraph<'_>,
    starts: &[u32],
    indexed: usize,
) -> Result<(Vec<Counts>, Vec<u32>), Error> {
    // The kernel holds only reachability state. Core chooses the ranked
    // traversal order and validates object coverage once across all batches.
    let mut counts = Vec::with_capacity(starts.len() / 2);
    let mut visited = Vec::new();
    let mut seen = vec![0u64; indexed.div_ceil(64)];
    let mut pending = BinaryHeap::new();
    let mut batch = Divergence::new(graph.len())?;
    for chunk in starts.chunks(MAX_TIPS) {
        batch.begin(chunk.len())?;
        for (i, &pos) in chunk.iter().enumerate() {
            if batch.seed(pos, i)? {
                pending.push((graph.rank(pos)?, pos));
            }
        }
        while !batch.done() {
            let (_, pos) = pending.pop().ok_or(Error::GraphCycle)?;
            batch.visit(pos)?;
            crate::store::bump_graph_visited_nodes();
            if (pos as usize) < indexed {
                let word = &mut seen[pos as usize / 64];
                let bit = 1 << (pos % 64);
                if *word & bit == 0 {
                    *word |= bit;
                    visited.push(pos);
                }
            }
            for &parent in graph.parents(pos).iter() {
                if batch.parent(parent)? {
                    pending.push((graph.rank(parent)?, parent));
                }
            }
        }
        for (_, pos) in pending.drain() {
            batch.visit(pos)?;
        }
        counts.extend(batch.counts()?);
    }
    Ok((counts, visited))
}
