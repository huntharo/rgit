//! Path-limited history and parent rewriting shared by log and rev-list.
use std::collections::{HashMap, HashSet};

use super::RevListOptions;
use crate::{
    Error, ObjectId, Repository, history_filter::TreeChanges, log_show::Decorate,
    pathspec::Pathspecs,
};

pub(crate) struct Decision {
    pub parents: Vec<ObjectId>,
    pub show: bool,
    /// Differs from the first parent but agrees with a later one, before
    /// parent rewriting. The walk still follows the TREESAME edge.
    pub pulls: bool,
}

impl RevListOptions {
    pub(crate) fn rewrite_merges(&self) -> bool {
        self.simplify_merges || self.simplify_by_decoration
    }
}

pub(crate) fn simplify(
    repo: &Repository,
    walk: &RevListOptions,
    paths: &[Vec<u8>],
    tips: impl Iterator<Item = ObjectId>,
    excluded: &HashSet<ObjectId>,
    node: impl FnMut(ObjectId) -> Result<(ObjectId, Vec<ObjectId>, bool), Error>,
    graph: bool,
) -> Result<HashMap<ObjectId, Decision>, Error> {
    simplify_history(
        repo,
        walk,
        paths,
        tips,
        excluded,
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
// A hidden commit forwards to its sole simplified parent. An irrelevant root
// forwards to nothing. Excluded range boundaries remain distinct parents.
pub(crate) fn simplify_history(
    repo: &Repository,
    walk: &RevListOptions,
    paths: &[Vec<u8>],
    tips: impl Iterator<Item = ObjectId>,
    excluded: &HashSet<ObjectId>,
    mut node: impl FnMut(ObjectId) -> Result<(ObjectId, Vec<ObjectId>, bool), Error>,
    mode: Mode,
) -> Result<HashMap<ObjectId, Decision>, Error> {
    let rewrite = walk.rewrite_merges();
    let specs = Pathspecs::with_attributes(&repo.inner, paths)?;
    let mut changes = TreeChanges::new(repo)?;
    let decorated = if walk.simplify_by_decoration {
        repo.log_decorations(Decorate::Full)?
    } else {
        HashMap::new()
    };
    let mut pending: Vec<_> = tips.map(|id| (id, false)).collect();
    let mut visiting = HashSet::new();
    let mut decisions = HashMap::<ObjectId, Decision>::new();
    let mut generation = HashMap::new();
    while let Some((id, done)) = pending.pop() {
        if excluded.contains(&id) || decisions.contains_key(&id) {
            continue;
        }
        let (tree, raw_parents, bloom_unchanged) = node(id)?;
        let parents = if walk.first_parent {
            &raw_parents[..raw_parents.len().min(1)]
        } else {
            raw_parents.as_slice()
        };
        if !done {
            if !visiting.insert(id) {
                return Err(Error::GraphCycle);
            }
            pending.push((id, true));
            pending.extend(parents.iter().map(|&p| (p, false)));
            continue;
        }
        visiting.remove(&id);
        let important =
            decorated.contains_key(&id) || (paths.is_empty() && !walk.simplify_by_decoration);
        let mut show = important;
        let mut edges = Vec::new();
        if parents.is_empty() {
            // A root is tested against the empty tree even if decorated.
            show = paths.is_empty() || !changes.between_with(None, tree, &specs)?.is_empty();
        }
        let mut first_differs = false;
        let mut pulls = false;
        let mut equal = HashSet::new();
        let mut seen = HashSet::new();
        for (index, &parent) in parents.iter().enumerate() {
            let same = !important
                && (paths.is_empty()
                    || (index == 0 && parents.len() == 1 && bloom_unchanged)
                    || changes
                        .between_with(Some(node(parent)?.0), tree, &specs)?
                        .is_empty());
            if index == 0 {
                first_differs = !same;
            } else if first_differs && same {
                pulls = true;
            }
            show |= !same;
            if !rewrite && !walk.full_history && same {
                edges = if mode.graph
                    && let Some(step) = decisions.get(&parent)
                    && !step.show
                {
                    step.parents.clone()
                } else {
                    vec![parent]
                };
                show = false;
                break;
            }
            let mut target = parent;
            if (rewrite || mode.graph)
                && let Some(step) = decisions.get(&parent)
                && !step.show
            {
                let Some(&next) = step.parents.first() else {
                    continue;
                };
                target = next;
            }
            if same {
                equal.insert(target);
            }
            if seen.insert(target) {
                edges.push(target);
            }
        }
        if rewrite && !parents.is_empty() {
            if edges.len() > 1 {
                reduce(&mut edges, &equal, &decisions, &generation);
            }
            // Keep a merge joining independent lines, or an actual change
            // relative to its sole remaining parent.
            show = match edges.as_slice() {
                [] => {
                    important
                        || (!paths.is_empty()
                            && !changes.between_with(None, tree, &specs)?.is_empty())
                }
                [parent] => !equal.contains(parent),
                _ => true,
            };
        } else if mode.graph && walk.full_history && parents.len() > 1 {
            show = true;
        }
        // Retain a pull before rewriting its children. Delaying this until
        // rendering would bypass earlier pulls in a chain of merges.
        show |= mode.show_pulls && pulls;
        let depth = edges
            .iter()
            .filter_map(|p| generation.get(p))
            .max()
            .copied()
            .unwrap_or(0usize);
        generation.insert(id, depth + 1);
        decisions.insert(
            id,
            Decision {
                parents: edges,
                show,
                pulls,
            },
        );
    }
    Ok(decisions)
}

// Eliminate parents reachable from other parents. Stop at the shallowest
// candidate generation and preserve at least one TREESAME edge when a merge
// discarded the other side's changes.
fn reduce(
    edges: &mut Vec<ObjectId>,
    equal: &HashSet<ObjectId>,
    decisions: &HashMap<ObjectId, Decision>,
    generation: &HashMap<ObjectId, usize>,
) {
    let depth = |id: &ObjectId| generation.get(id).copied().unwrap_or(0);
    let floor = edges.iter().map(depth).min().unwrap_or(0);
    let mut redundant = HashSet::new();
    let mut pending = edges.clone();
    while let Some(id) = pending.pop() {
        if depth(&id) <= floor {
            continue;
        }
        if let Some(step) = decisions.get(&id) {
            for &parent in &step.parents {
                if depth(&parent) >= floor && redundant.insert(parent) {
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

pub(crate) fn selected(
    tips: impl Iterator<Item = ObjectId>,
    decisions: &HashMap<ObjectId, Decision>,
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
