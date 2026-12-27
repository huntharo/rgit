//! Assign revision expressions by walking from named references.
use std::{
    cmp::Reverse,
    collections::{BinaryHeap, HashMap, HashSet},
    rc::Rc,
};

use crate::{
    BStr, Error, GraphLimits, ObjectId, ObjectKind, Repository,
    log_show::{Commit, Person},
    rev_list::QueryWalk,
    store::{commit_graph::WalkGraph, glob, odb::ReadSession},
};

const MERGE_COST: u64 = 65_535;

#[derive(Default)]
pub struct NameRevOptions<'a> {
    pub tags: bool,
    pub name_only: bool,
    pub patterns: &'a [&'a BStr],
    pub exclude: &'a [&'a BStr],
}

#[derive(Clone, Eq, Ord, PartialEq, PartialOrd)]
struct Name {
    // Tags outrank other refs. Among equally distant names the older tip wins.
    class: u8,
    distance: u64,
    date: i64,
    reference: usize,
    generation: usize,
    path: usize,
    peeled: bool,
}

enum Path {
    Ref(Rc<[u8]>),
    MergeParent {
        previous: usize,
        generation: usize,
        parent: usize,
    },
}

fn generation_suffix(path: &mut Vec<u8>, generation: usize) {
    if generation != 0 {
        path.extend(format!("~{generation}").bytes());
    }
}

impl Name {
    fn expression(&self, paths: &[Path]) -> Vec<u8> {
        let mut components = Vec::new();
        let mut cursor = self.path;
        let mut result = loop {
            match &paths[cursor] {
                Path::Ref(name) => break name.to_vec(),
                Path::MergeParent {
                    previous,
                    generation,
                    parent,
                } => {
                    components.push((*generation, *parent));
                    cursor = *previous;
                }
            }
        };
        for (generation, parent) in components.into_iter().rev() {
            generation_suffix(&mut result, generation);
            result.extend(format!("^{parent}").bytes());
        }
        generation_suffix(&mut result, self.generation);
        if self.peeled {
            result.extend(b"^0");
        }
        result
    }

    fn parent(&self, index: usize, merge_cost: u64, paths: &mut Vec<Path>) -> Self {
        let mut parent = self.clone();
        parent.peeled = false;
        if index == 0 {
            parent.distance += 1;
            parent.generation += 1;
        } else {
            parent.distance += merge_cost;
            parent.path = paths.len();
            paths.push(Path::MergeParent {
                previous: self.path,
                generation: self.generation,
                parent: index + 1,
            });
            parent.generation = 0;
        }
        parent
    }
}

pub struct RevisionNames {
    known: HashMap<ObjectId, Name>,
    direct: HashMap<ObjectId, Rc<[u8]>>,
    paths: Vec<Path>,
}

impl RevisionNames {
    pub fn name(&self, id: ObjectId) -> Option<Vec<u8>> {
        self.known
            .get(&id)
            .map(|name| name.expression(&self.paths))
            .or_else(|| self.direct.get(&id).map(|name| name.to_vec()))
    }
}

/// A validated graph is closed under parents. No indexed commit can
/// reach an unindexed target, and equal generations must stay eligible
/// (saturated topological levels can tie).
enum Cutoff {
    All,
    Generation(WalkGraph, u64),
    Time(i64),
}

impl Cutoff {
    fn below(&self, id: ObjectId, time: i64) -> bool {
        match self {
            Self::All => false,
            Self::Generation(graph, min) => graph
                .position(id.oid())
                .is_some_and(|row| graph.generation(row) < *min),
            Self::Time(min) => time < *min,
        }
    }
}

impl Repository {
    pub fn revision_names(&self, opts: &NameRevOptions<'_>) -> Result<RevisionNames, Error> {
        self.revision_names_for(opts, &[])
    }

    /// Restrict naming to the ancestry needed for explicit operands. Empty
    /// means unrestricted (the --all and streaming annotation interfaces).
    pub fn revision_names_for(
        &self,
        opts: &NameRevOptions<'_>,
        targets: &[ObjectId],
    ) -> Result<RevisionNames, Error> {
        let db = self.inner.object_database()?;
        let mut reader = ReadSession::new(&db);
        let mut walk = QueryWalk::new(self, GraphLimits::default())?;
        reader.expect_long_walk();
        let cutoff = if targets.is_empty() || !walk.uses_stored_edges() {
            Cutoff::All
        } else {
            let graph = if self.config_bool("core.commitgraph")? == Some(false) {
                None
            } else {
                match WalkGraph::load(&self.common_anchor()?.sub(b"objects")?, self.object_hash()) {
                    Ok(graph) => graph,
                    Err(
                        crate::store::Error::Malformed(_)
                        | crate::store::Error::Checksum(_)
                        | crate::store::Error::GenerationMismatch(_),
                    ) => None,
                    Err(error) => return Err(error.into()),
                }
            };
            if let Some(graph) = graph {
                let min = targets
                    .iter()
                    .filter_map(|id| graph.position(id.oid()))
                    .map(|row| graph.generation(row))
                    .min()
                    .unwrap_or(u64::MAX);
                Cutoff::Generation(graph, min)
            } else {
                // Without generations allow a day for skew, as in name-rev.
                // Non-commit operands are resolved by the direct ref table.
                let mut oldest = i64::MAX;
                for target in targets {
                    if reader.read_header(target.oid())?.0 == ObjectKind::Commit.kernel() {
                        oldest = oldest.min(walk.node(*target)?.time);
                    }
                }
                Cutoff::Time(oldest.saturating_sub(86_400))
            }
        };
        let mut pending = BinaryHeap::new();
        let mut tag_tips = BinaryHeap::new();
        let mut direct = HashMap::new();
        let mut paths = Vec::new();
        let mut budget = glob::budget();
        let refs = self
            .inner
            .query_refs(|name| !opts.tags || name.starts_with(b"refs/tags/"), true)?;
        for (reference, row) in refs.into_iter().enumerate() {
            if match_ref(opts.exclude, &row.name, &mut budget)?.is_some() {
                continue;
            }
            let matched = match_ref(opts.patterns, &row.name, &mut budget)?;
            if !opts.patterns.is_empty() && matched.is_none() {
                continue;
            }
            let is_tag = row.name.starts_with(b"refs/tags/");
            let mut label = match matched {
                Some(offset) if offset != 0 => &row.name[offset..],
                _ if opts.tags && opts.name_only && opts.patterns.is_empty() => {
                    &row.name[b"refs/tags/".len()..]
                }
                _ => row
                    .name
                    .strip_prefix(b"refs/heads/")
                    .or_else(|| row.name.strip_prefix(b"refs/"))
                    .unwrap_or(&row.name),
            };
            if label == b"HEAD" && row.name.starts_with(b"refs/heads/") {
                label = &row.name[b"refs/".len()..];
            }
            let path: Rc<[u8]> = Rc::from(label);
            let (id, object) = reader.peel(row.oid, None)?;
            if id != row.oid || object.kind != ObjectKind::Commit.kernel() {
                let entry = direct.entry(row.oid.into()).or_insert_with(|| path.clone());
                if path.len() < entry.len() {
                    *entry = path.clone();
                }
            }
            if object.kind != ObjectKind::Commit.kernel() {
                continue;
            }
            let id = id.into();
            let time = Commit::parse(&object.data, self.object_hash())?
                .committer
                .seconds;
            if cutoff.below(id, time) {
                crate::store::bump_graph_pruned_edges(1);
                continue;
            }
            let tagger = if id != row.oid.into() {
                let raw = reader.read(row.oid)?;
                raw.data
                    .split(|&byte| byte == b'\n')
                    .take_while(|line| !line.is_empty())
                    .find_map(|line| line.strip_prefix(b"tagger "))
                    .map(Person::parse)
                    .transpose()?
                    .map_or(time, |person| person.seconds)
            } else {
                time
            };
            let index = paths.len();
            paths.push(Path::Ref(path));
            let name = Name {
                class: u8::from(!is_tag),
                distance: 0,
                date: if is_tag { tagger } else { time },
                reference,
                generation: 0,
                path: index,
                peeled: id != row.oid.into(),
            };
            if is_tag {
                tag_tips.push(Reverse((name.clone(), id)));
            }
            pending.push(Reverse((name, id)));
        }
        let mut known = HashMap::new();
        while let Some(Reverse((name, id))) = pending.pop() {
            if let std::collections::hash_map::Entry::Vacant(entry) = known.entry(id) {
                let node = walk.node(id)?;
                if cutoff.below(id, node.time) {
                    crate::store::bump_graph_pruned_edges(1);
                    continue;
                }
                crate::store::bump_graph_visited_nodes();
                for (index, parent) in node.parents.iter().enumerate() {
                    let merge_cost = if name.class == 0 { 1 } else { MERGE_COST };
                    pending.push(Reverse((
                        name.parent(index, merge_cost, &mut paths),
                        *parent,
                    )));
                }
                entry.insert(name);
            }
        }
        // Tags compete by unweighted distance. Once named, prefer a
        // first-parent expression within the commits named by that tag.
        // Every commit and parent edge is visited at most once in this pass.
        if paths
            .iter()
            .any(|path| matches!(path, Path::MergeParent { .. }))
        {
            let mut assigned = HashSet::new();
            while let Some(Reverse((name, id))) = tag_tips.pop() {
                if let Some(best) = known.get_mut(&id)
                    && best.reference == name.reference
                    && assigned.insert(id)
                {
                    best.generation = name.generation;
                    best.path = name.path;
                    best.peeled = name.peeled;
                    for (index, parent) in walk.node(id)?.parents.iter().enumerate() {
                        if known
                            .get(parent)
                            .is_some_and(|best| best.reference == name.reference)
                        {
                            tag_tips.push(Reverse((
                                name.parent(index, MERGE_COST, &mut paths),
                                *parent,
                            )));
                        }
                    }
                }
            }
        }
        Ok(RevisionNames {
            known,
            direct,
            paths,
        })
    }
}

fn match_ref(patterns: &[&BStr], name: &[u8], budget: &mut usize) -> Result<Option<usize>, Error> {
    let offsets = std::iter::once(0).chain(
        name.iter()
            .enumerate()
            .filter_map(|(i, &byte)| (byte == b'/').then_some(i + 1)),
    );
    for offset in offsets {
        for pattern in patterns {
            let suffix = &name[offset..];
            *budget = budget
                .checked_sub(pattern.len().saturating_mul(suffix.len() + 1))
                .ok_or(crate::store::Error::Limit("name-rev ref matching"))?;
            if glob::wild(pattern, suffix, false, false) {
                return Ok(Some(offset));
            }
        }
    }
    Ok(None)
}
