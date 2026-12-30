//! Batched --[no-]merged and --[no-]contains over the shared ref graph.
use std::collections::HashSet;

use crate::{
    BStr, Error, ObjectId, Repository, history_filter::LogGraph, inspection::InspectionObjects,
    store::commit_graph::WalkGraph,
};

const MERGED: u8 = 1;
const NOT_MERGED: u8 = 2;
const CONTAINS: u8 = 4;
const NOT_CONTAINS: u8 = 8;
const DONE: u8 = 16;
const TARGET: u8 = 32;

impl Repository {
    pub(crate) fn matching_ref_tips(
        &self,
        tips: &[ObjectId],
        objects: &mut InspectionObjects,
        [merged, no_merged, contains, no_contains]: [&[&BStr]; 4],
    ) -> Result<HashSet<ObjectId>, Error> {
        let endpoints = [merged, no_merged, contains, no_contains].concat();
        let ids = self.commit_ids(&endpoints)?;
        // Share positions across aliases, including tags peeling to the
        // same commit. Load each distinct contains root once.
        let tips: HashSet<_> = tips.iter().copied().collect();
        let split = merged.len() + no_merged.len();
        let mut roots = ids[..split].to_vec();
        // Only load the history on the side we walk from. In particular
        // --merged need not read all the commits behind unrelated refs.
        if split < ids.len() {
            roots.extend(tips.iter().copied());
        }
        self.with_filter_graph(&roots, objects, |graph, starts, rows| {
            let mut marks = Marks {
                flags: vec![0; graph.len()],
            };
            let mut targets = Vec::new();
            let positions: Vec<_> = tips
                .iter()
                .map(|&id| {
                    let pos = graph.position(id);
                    if let Some(p) = pos {
                        marks.flags[p as usize] |= TARGET;
                        targets.push((graph.rank(p)?, p));
                    }
                    Ok((id, pos))
                })
                .collect::<Result<_, Error>>()?;
            targets.sort_unstable();
            marks.ancestors(graph, rows, &starts[..merged.len()], MERGED, &targets);
            marks.ancestors(
                graph,
                rows,
                &starts[merged.len()..split],
                NOT_MERGED,
                &targets,
            );
            if split < ids.len() {
                marks.descendants(graph, &starts[split..], &ids[split..], contains.len())?;
            }
            let matches = positions
                .into_iter()
                .filter_map(|(id, pos)| {
                    let bits = pos.map_or(0, |p| marks.flags[p as usize]);
                    ((merged.is_empty() || bits & MERGED != 0)
                        && (contains.is_empty() || bits & CONTAINS != 0)
                        && bits & (NOT_MERGED | NOT_CONTAINS) == 0)
                        .then_some(id)
                })
                .collect();
            Ok(matches)
        })
    }

    // Like ordinary history queries, check every entry point against its
    // object and validate generations on expansion. A shared clone may
    // have all of its graph layers in a borrowed object directory.
    fn with_filter_graph<T>(
        &self,
        roots: &[ObjectId],
        objects: &mut InspectionObjects,
        walk: impl Fn(&LogGraph<'_>, &[u32], &WalkGraph) -> Result<T, Error>,
    ) -> Result<T, Error> {
        use crate::{GraphLimits, ObjectKind, store};
        let common = self.common_anchor()?;
        let limits = GraphLimits::default();
        let mut cuts = self.parent_overrides(&common, limits)?;
        let hash = self.object_hash();
        if cuts.is_empty()
            && !objects.has_replacements()
            && self.config_bool("core.commitgraph")? != Some(false)
        {
            let local = common.sub(b"objects")?;
            let query = || -> Result<_, store::Error> {
                if let Some(graph) = WalkGraph::open_query(&local, hash, &[])? {
                    return Ok(Some(graph));
                }
                for alternate in store::alternates::load(&local)? {
                    if let Some(graph) = WalkGraph::open_query(&alternate, hash, &[])? {
                        return Ok(Some(graph));
                    }
                }
                Ok(None)
            };
            let result = query().and_then(|rows| {
                let Some(rows) = rows else { return Ok(None) };
                rows.run_query(|_| -> Result<Option<T>, Error> {
                    let mut graph = LogGraph::new(&rows);
                    let starts = graph.load_with_overrides(roots, objects, hash, limits, None)?;
                    let mut checked = HashSet::new();
                    for pos in graph.indexed_entries(&starts) {
                        if checked.insert(pos) {
                            let (kind, data) = objects.read(graph.id(pos))?;
                            if graph.saturated(pos)
                                || kind != ObjectKind::Commit
                                || !crate::rev_list::row_matches(&rows, hash, pos, &data)?
                            {
                                return Ok(None);
                            }
                        }
                    }
                    walk(&graph, &starts, &rows).map(Some)
                })
                .map(Some)
            });
            match result {
                Ok(Some(answer)) => {
                    if let Some(value) = answer? {
                        return Ok(value);
                    }
                }
                Ok(None)
                | Err(
                    store::Error::Malformed(_)
                    | store::Error::GenerationMismatch(_)
                    | store::Error::Checksum(_),
                ) => {}
                Err(error) => return Err(error.into()),
            }
        }
        let rows = WalkGraph::default();
        let mut graph = LogGraph::new(&rows);
        objects.expect_long_walk();
        let starts = graph.load_with_overrides(roots, objects, hash, limits, Some(&mut cuts))?;
        walk(&graph, &starts, &rows)
    }
}

struct Marks {
    flags: Vec<u8>,
}

impl Marks {
    fn visit() {
        #[cfg(test)]
        crate::rev_list::REACHABILITY_WORK.with(|work| work.set(work.get() + 1));
        crate::store::bump_graph_visited_nodes();
    }

    fn ancestors(
        &mut self,
        graph: &LogGraph<'_>,
        rows: &WalkGraph,
        roots: &[u32],
        bit: u8,
        mut targets: &[(u64, u32)],
    ) {
        let mut pending = roots.to_vec();
        while let Some(pos) = pending.pop() {
            if self.flags[pos as usize] & bit != 0 {
                continue;
            }
            Self::visit();
            self.flags[pos as usize] |= bit;
            if self.flags[pos as usize] & TARGET != 0 {
                // As old targets are reached, raise the floor for all
                // remaining side branches. Ties can occur at saturation.
                while let Some((_, target)) = targets.first() {
                    if self.flags[*target as usize] & bit == 0 {
                        break;
                    }
                    targets = &targets[1..];
                }
            }
            let Some(&(floor, _)) = targets.first() else {
                return;
            };
            let parents = if (pos as usize) < rows.len() {
                let (rank, parents) = rows.ranked_parents(pos);
                if rank < floor {
                    crate::store::bump_graph_pruned_edges(parents.len());
                    continue;
                }
                parents
            } else {
                graph.parents(pos)
            };
            // Release tags often follow first parents. Save merged side
            // histories until a target still needs them.
            pending.extend(parents.iter().rev().copied());
        }
    }

    // Propagate both predicates from parents to children in postorder.
    // Each position is completed once across all tips, even on a merge DAG.
    fn descendants(
        &mut self,
        graph: &LogGraph<'_>,
        tips: &[u32],
        targets: &[ObjectId],
        positive: usize,
    ) -> Result<(), Error> {
        let mut cutoff = u64::MAX;
        for (i, &target) in targets.iter().enumerate() {
            if let Some(pos) = graph.position(target) {
                self.flags[pos as usize] |= if i < positive { CONTAINS } else { NOT_CONTAINS };
                cutoff = cutoff.min(graph.rank(pos)?);
            }
        }
        let mut pending = Vec::new();
        for &tip in tips {
            pending.push((tip, false));
            while let Some((pos, returning)) = pending.pop() {
                if self.flags[pos as usize] & DONE != 0 {
                    continue;
                }
                if returning {
                    let mut inherited = 0;
                    for &parent in graph.parents(pos).iter() {
                        inherited |= self.flags[parent as usize];
                    }
                    self.flags[pos as usize] |= inherited & (CONTAINS | NOT_CONTAINS);
                } else {
                    Self::visit();
                    if graph.rank(pos)? >= cutoff {
                        pending.push((pos, true));
                        pending.extend(graph.parents(pos).iter().map(|&p| (p, false)));
                        continue;
                    }
                    crate::store::bump_graph_pruned_edges(graph.parents(pos).len());
                }
                self.flags[pos as usize] |= DONE;
            }
        }
        Ok(())
    }
}
