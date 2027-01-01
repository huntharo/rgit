//! Path-limited history and parent rewriting shared by log and rev-list.
use std::collections::{HashMap, HashSet};

use super::RevListOptions;
use crate::{
    Error, ObjectId, Repository,
    history_filter::{IdSet, TreeChanges},
    inspection::IdMap,
    log_show::Decorate,
    pathspec::Pathspecs,
};

pub(crate) struct Decision {
    pub parents: Vec<ObjectId>,
    pub show: bool,
    /// Differs from the first parent but agrees with a later one, before
    /// parent rewriting. The walk still follows the TREESAME edge.
    pub pulls: bool,
    /// The one parent that children of a hidden commit take in its place.
    /// Without one, a hidden commit stays in their parent list.
    forward: Option<ObjectId>,
}

/// What a revision range leaves out.
pub(crate) struct Range<'a> {
    /// Commits that are never shown nor walked past.
    pub excluded: &'a dyn Fn(ObjectId) -> bool,
    /// Excluded commits that the command line names. As merge parents these
    /// count like selected commits, and other excluded ones count only when
    /// a merge has no such parent.
    pub bottoms: &'a HashSet<ObjectId>,
}

impl Range<'_> {
    fn relevant(&self, id: ObjectId) -> bool {
        self.bottoms.contains(&id) || !(self.excluded)(id)
    }

    /// The only parent, or the only relevant one.
    fn sole_parent(&self, parents: &[ObjectId]) -> Option<ObjectId> {
        if let [only] = parents {
            return Some(*only);
        }
        let mut relevant = parents.iter().filter(|&&id| self.relevant(id));
        let first = relevant.next().copied();
        first.filter(|_| relevant.next().is_none())
    }
}

impl RevListOptions {
    pub(crate) fn rewrite_merges(&self) -> bool {
        self.simplify_merges || self.simplify_by_decoration
    }

    /// Whether merges lose parents. Without a path, `--simplify-merges`
    /// decides only the order.
    pub(crate) fn simplifies(&self, paths: &[Vec<u8>]) -> bool {
        self.simplify_by_decoration || self.simplify_merges && !paths.is_empty()
    }

    /// Whether only the parents that `--first-parent` follows count in a
    /// topological order. Git needs a commit-graph to order commits while it
    /// walks. Without one, or with an option that needs the complete list
    /// first, it counts every listed parent, which another tip can reach.
    pub(crate) fn orders_first_parents(&self, graph: bool) -> bool {
        self.first_parent
            && graph
            && !self.ancestry_path
            && !self.rewrite_merges()
            && !self.maximal_only
            && self.cherry == super::PatchEquivalence::Ignore
    }
}

pub(crate) fn simplify(
    repo: &Repository,
    walk: &RevListOptions,
    paths: &[Vec<u8>],
    tips: impl Iterator<Item = ObjectId>,
    range: &Range<'_>,
    node: impl FnMut(ObjectId) -> Result<(ObjectId, Vec<ObjectId>, bool), Error>,
    graph: bool,
) -> Result<IdMap<Decision>, Error> {
    simplify_history(
        repo,
        walk,
        paths,
        tips,
        range,
        node,
        Mode {
            graph,
            show_pulls: false,
        },
    )
}

pub(crate) struct Mode {
    pub graph: bool,
    pub show_pulls: bool,
}

// Process parents before children without recursion, even with skewed dates.
// A hidden commit forwards to its sole relevant parent. An irrelevant root
// forwards to nothing. Excluded range boundaries remain distinct parents.
pub(crate) fn simplify_history(
    repo: &Repository,
    walk: &RevListOptions,
    paths: &[Vec<u8>],
    tips: impl Iterator<Item = ObjectId>,
    range: &Range<'_>,
    mut node: impl FnMut(ObjectId) -> Result<(ObjectId, Vec<ObjectId>, bool), Error>,
    mode: Mode,
) -> Result<IdMap<Decision>, Error> {
    let rewrite = walk.rewrite_merges();
    // An ancestry path needs every line that joins it.
    let full_history = walk.full_history || walk.ancestry_path;
    let specs = Pathspecs::with_attributes(&repo.inner, paths)?;
    let mut changes = TreeChanges::new(repo)?;
    let decorated = if walk.simplify_by_decoration {
        repo.log_decorations(Decorate::Full)?
    } else {
        HashMap::new()
    };
    enum PreDecision {
        /// Default simplification found a TREESAME relevant parent top-down,
        /// pruning every other parent branch before descending into it.
        Pruned { parent: ObjectId, pulls: bool },
        /// All parents were explored; record cached per-parent TREESAME flags
        /// when already evaluated top-down so `treesame` never runs twice.
        Full { same_flags: Option<Vec<bool>> },
    }
    let mut cached_nodes = IdMap::<(ObjectId, Vec<ObjectId>, bool)>::default();
    let mut pending: Vec<(ObjectId, Option<PreDecision>)> = tips.map(|id| (id, None)).collect();
    let mut visiting = IdSet::default();
    let mut decisions = IdMap::<Decision>::default();
    let mut lines = Lines::default();
    while let Some((id, state)) = pending.pop() {
        if (range.excluded)(id) || decisions.contains_key(&id) {
            continue;
        }
        if let std::collections::hash_map::Entry::Vacant(slot) = cached_nodes.entry(id) {
            slot.insert(node(id)?);
        }
        let (tree, raw_parents, bloom_unchanged) = {
            let (tree, parents, bloom) = &cached_nodes[&id];
            (*tree, parents.clone(), *bloom)
        };
        let parents = if walk.first_parent {
            &raw_parents[..raw_parents.len().min(1)]
        } else {
            raw_parents.as_slice()
        };
        let Some(pre) = state else {
            if !visiting.insert(id) {
                return Err(Error::GraphCycle);
            }
            let important =
                decorated.contains_key(&id) || (paths.is_empty() && !walk.simplify_by_decoration);
            if !rewrite && !full_history && !parents.is_empty() && !important {
                let mut first_differs = false;
                let mut pulls = false;
                let mut pruned = None;
                let mut same_flags = Vec::with_capacity(parents.len());
                for (index, &parent) in parents.iter().enumerate() {
                    let same = if paths.is_empty() || (index == 0 && bloom_unchanged) {
                        true
                    } else {
                        let parent_tree = match cached_nodes.get(&parent) {
                            Some((t, _, _)) => *t,
                            None => {
                                let entry = node(parent)?;
                                let t = entry.0;
                                cached_nodes.insert(parent, entry);
                                t
                            }
                        };
                        changes.treesame(parent_tree, tree, &specs)?
                    };
                    if index == 0 {
                        first_differs = !same;
                    } else if first_differs && same {
                        pulls = true;
                    }
                    if same && range.relevant(parent) {
                        pruned = Some(parent);
                        break;
                    }
                    same_flags.push(same);
                }
                if let Some(parent) = pruned {
                    pending.push((id, Some(PreDecision::Pruned { parent, pulls })));
                    pending.push((parent, None));
                    continue;
                }
                pending.push((
                    id,
                    Some(PreDecision::Full {
                        same_flags: Some(same_flags),
                    }),
                ));
                pending.extend(parents.iter().map(|&p| (p, None)));
                continue;
            }
            pending.push((id, Some(PreDecision::Full { same_flags: None })));
            pending.extend(parents.iter().map(|&p| (p, None)));
            continue;
        };
        visiting.remove(&id);
        if let PreDecision::Pruned { parent, pulls } = pre {
            let step = decisions.get(&parent).filter(|step| !step.show);
            let edges = match step {
                Some(step) if mode.graph => step.parents.clone(),
                _ => vec![parent],
            };
            let forward = range.sole_parent(&edges);
            let show = walk.sparse_history || mode.show_pulls && pulls;
            lines.insert(id, edges.clone());
            decisions.insert(
                id,
                Decision {
                    parents: edges,
                    show,
                    pulls,
                    forward,
                },
            );
            continue;
        }
        let PreDecision::Full { same_flags } = pre else {
            unreachable!()
        };
        let important =
            decorated.contains_key(&id) || (paths.is_empty() && !walk.simplify_by_decoration);
        let mut changed = Changed::default();
        let mut edges = Vec::new();
        let mut first_differs = false;
        let mut pulls = false;
        let mut equal = IdSet::default();
        let mut seen = IdSet::default();
        for (index, &parent) in parents.iter().enumerate() {
            let same = match &same_flags {
                Some(flags) => flags[index],
                None => {
                    !important
                        && (paths.is_empty() || (index == 0 && bloom_unchanged) || {
                            let parent_tree = match cached_nodes.get(&parent) {
                                Some((t, _, _)) => *t,
                                None => {
                                    let entry = node(parent)?;
                                    let t = entry.0;
                                    cached_nodes.insert(parent, entry);
                                    t
                                }
                            };
                            changes.treesame(parent_tree, tree, &specs)?
                        })
                }
            };
            if index == 0 {
                first_differs = !same;
            } else if first_differs && same {
                pulls = true;
            }
            let relevant = range.relevant(parent);
            changed.count(relevant, !same);
            let step = decisions.get(&parent).filter(|step| !step.show);
            // An excluded branch may have brought the whole change, so it
            // never hides the others.
            if !rewrite && !full_history && same && relevant {
                edges = match step {
                    Some(step) if mode.graph => step.parents.clone(),
                    _ => vec![parent],
                };
                changed = Changed::default();
                break;
            }
            let mut target = parent;
            if (rewrite || mode.graph)
                && let Some(step) = step
            {
                match step.forward {
                    Some(next) => target = next,
                    None if step.parents.is_empty() => continue,
                    None => {}
                }
            }
            if same {
                equal.insert(target);
            }
            if seen.insert(target) {
                edges.push(target);
            }
        }
        if rewrite {
            for &edge in &edges {
                if (range.excluded)(edge) {
                    lines.measure(edge, &mut |cid| match cached_nodes.get(&cid) {
                        Some(entry) => Ok(entry.clone()),
                        None => {
                            let entry = node(cid)?;
                            cached_nodes.insert(cid, entry.clone());
                            Ok(entry)
                        }
                    })?;
                }
            }
        }
        let mut show = changed.differs();
        let mut forward = range.sole_parent(&edges);
        if parents.is_empty() {
            // A root is tested against the empty tree even if decorated.
            show = if paths.is_empty() {
                !walk.simplify_by_decoration || !tree.is_empty_tree()
            } else {
                !changes.between_with(None, tree, &specs)?.is_empty()
            };
        } else if rewrite {
            if edges.len() > 1 {
                lines.reduce(&mut edges, &equal);
                forward = range.sole_parent(&edges);
            }
            // Keep a merge joining independent lines, or an actual change
            // relative to its sole remaining parent.
            show = match forward {
                _ if edges.is_empty() => {
                    important
                        || (!paths.is_empty()
                            && !changes.between_with(None, tree, &specs)?.is_empty())
                }
                Some(parent) => !equal.contains(&parent),
                None => true,
            };
        } else if mode.graph && changed.relevant > 1 {
            // Rewritten parents need the merge that joins their lines.
            show = true;
        }
        // Retain a pull before rewriting its children. Delaying this until
        // rendering would bypass earlier pulls in a chain of merges.
        show |= walk.sparse_history || mode.show_pulls && pulls;
        lines.insert(id, edges.clone());
        decisions.insert(
            id,
            Decision {
                parents: edges,
                show,
                pulls,
                forward,
            },
        );
    }
    Ok(decisions)
}

/// How a commit compares with the parents its simplified history follows.
#[derive(Default)]
struct Changed {
    relevant: usize,
    differs: bool,
    differs_from_excluded: bool,
}

impl Changed {
    fn count(&mut self, relevant: bool, differs: bool) {
        if relevant {
            self.relevant += 1;
            self.differs |= differs;
        } else {
            self.differs_from_excluded |= differs;
        }
    }

    /// Excluded parents have a say only when there is no other.
    fn differs(&self) -> bool {
        if self.relevant == 0 {
            self.differs_from_excluded
        } else {
            self.differs
        }
    }
}

/// Simplified parents, with each commit one deeper than its deepest parent.
/// Excluded commits join with the parents they have.
#[derive(Default)]
struct Lines(IdMap<(usize, Vec<ObjectId>)>);

impl Lines {
    fn depth(&self, id: &ObjectId) -> usize {
        self.0.get(id).map_or(0, |(depth, _)| *depth)
    }

    fn insert(&mut self, id: ObjectId, parents: Vec<ObjectId>) {
        let depth = parents.iter().map(|p| self.depth(p)).max().unwrap_or(0);
        self.0.insert(id, (depth + 1, parents));
    }

    /// Record an excluded commit and its ancestors, each once per walk.
    fn measure(
        &mut self,
        id: ObjectId,
        node: &mut impl FnMut(ObjectId) -> Result<(ObjectId, Vec<ObjectId>, bool), Error>,
    ) -> Result<(), Error> {
        let mut pending = vec![(id, None)];
        while let Some((id, parents)) = pending.pop() {
            if self.0.contains_key(&id) {
                continue;
            }
            if let Some(parents) = parents {
                self.insert(id, parents);
                continue;
            }
            let (_, parents, _) = node(id)?;
            let older: Vec<_> = parents.iter().map(|&parent| (parent, None)).collect();
            pending.push((id, Some(parents)));
            pending.extend(older);
        }
        Ok(())
    }

    /// Eliminate parents reachable from other parents. Stop at the depth of
    /// the shallowest candidate, and preserve at least one TREESAME edge
    /// when a merge discarded the other side's changes.
    fn reduce(&self, edges: &mut Vec<ObjectId>, equal: &IdSet) {
        let floor = edges.iter().map(|id| self.depth(id)).min().unwrap_or(0);
        let mut redundant = IdSet::default();
        let mut pending = edges.clone();
        while let Some(id) = pending.pop() {
            if let Some((depth, parents)) = self.0.get(&id)
                && *depth > floor
            {
                for &parent in parents {
                    if self.depth(&parent) >= floor && redundant.insert(parent) {
                        pending.push(parent);
                    }
                }
            }
        }
        if !equal.is_empty()
            && equal.is_subset(&redundant)
            && let Some(parent) = edges.iter().find(|p| equal.contains(p))
        {
            redundant.remove(parent);
        }
        edges.retain(|p| !redundant.contains(p));
    }
}

pub(crate) fn selected(
    tips: impl Iterator<Item = ObjectId>,
    decisions: &IdMap<Decision>,
) -> HashSet<ObjectId> {
    let mut pending: Vec<_> = tips.collect();
    let mut seen = HashSet::new();
    while let Some(id) = pending.pop() {
        if let Some(step) = decisions.get(&id)
            && seen.insert(id)
        {
            pending.extend(&step.parents);
        }
    }
    seen.retain(|id| decisions[id].show);
    seen
}
