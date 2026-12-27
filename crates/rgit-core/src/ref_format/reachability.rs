//! Batched --[no-]merged and --[no-]contains over the shared ref graph.
use std::collections::HashSet;

use crate::{
    BStr, Error, ObjectId, Repository, history_filter::LogGraph, inspection::InspectionObjects,
};

const MERGED: u8 = 1;
const NOT_MERGED: u8 = 2;
const CONTAINS: u8 = 4;
const NOT_CONTAINS: u8 = 8;
const DONE: u8 = 16;
const VISITED: u8 = 32;

impl Repository {
    pub(crate) fn matching_ref_tips(
        &self,
        tips: &[ObjectId],
        objects: &mut InspectionObjects,
        [merged, no_merged, contains, no_contains]: [&[&BStr]; 4],
    ) -> Result<HashSet<ObjectId>, Error> {
        let endpoints = [merged, no_merged, contains, no_contains].concat();
        let ids = self.commit_ids(&endpoints)?;
        let split = merged.len() + no_merged.len();
        let mut roots = ids[..split].to_vec();
        // Only load the history on the side we walk from. In particular
        // --merged need not read all the commits behind unrelated refs.
        if split < ids.len() {
            roots.extend_from_slice(tips);
        }
        self.with_ref_graph(&roots, objects, |graph, starts, indexed| {
            let mut marks = Marks {
                flags: vec![0; graph.len()],
                indexed,
                visited: Vec::new(),
            };
            marks.ancestors(graph, &starts[..merged.len()], MERGED);
            marks.ancestors(graph, &starts[merged.len()..split], NOT_MERGED);
            if split < ids.len() {
                marks.descendants(graph, &starts[split..], &ids[split..], contains.len())?;
            }
            let matches = tips
                .iter()
                .copied()
                .filter(|&id| {
                    let bits = graph.position(id).map_or(0, |p| marks.flags[p as usize]);
                    (merged.is_empty() || bits & MERGED != 0)
                        && (contains.is_empty() || bits & CONTAINS != 0)
                        && bits & (NOT_MERGED | NOT_CONTAINS) == 0
                })
                .collect();
            Ok((matches, marks.visited))
        })
    }
}

struct Marks {
    flags: Vec<u8>,
    indexed: usize,
    visited: Vec<u32>,
}

impl Marks {
    fn visit(&mut self, pos: u32) {
        #[cfg(test)]
        crate::rev_list::REACHABILITY_WORK.with(|work| work.set(work.get() + 1));
        crate::store::bump_graph_visited_nodes();
        let flags = &mut self.flags[pos as usize];
        if *flags & VISITED == 0 && (pos as usize) < self.indexed {
            self.visited.push(pos);
            *flags |= VISITED;
        }
    }

    fn ancestors(&mut self, graph: &LogGraph<'_>, roots: &[u32], bit: u8) {
        let mut pending = roots.to_vec();
        while let Some(pos) = pending.pop() {
            if self.flags[pos as usize] & bit == 0 {
                self.visit(pos);
                self.flags[pos as usize] |= bit;
                pending.extend_from_slice(&graph.parents(pos));
            }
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
                    self.visit(pos);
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
