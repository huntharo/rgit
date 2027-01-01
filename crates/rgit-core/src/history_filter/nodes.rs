//! The commits that the general `log` walk orders, simplifies and shows.
//!
//! A commit-graph supplies the parents, tree and date of every commit it
//! holds, so only the commits it lacks are read here. A range loads what it
//! selects and the parents next to that, never the history it excludes.

use std::{
    borrow::Cow,
    collections::{HashMap, HashSet},
    hash::{BuildHasherDefault, Hasher},
};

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

use super::{IdSet, Node};
use crate::{
    Error, GraphLimits, ObjectId, ObjectKind, Repository,
    graph::ParentOverrides,
    inspection::{IdMap, InspectionObjects, store_corrupt},
    log_show::Commit,
    rev_list::{RangePaint, StaleGraph, row_matches},
    store::{HashKind, commit_graph::WalkGraph},
};

/// Commit text kept between loading and output. A walk past this much reads
/// a commit again when it shows it.
const RETAINED: usize = 64 * 1024 * 1024;

pub(super) struct Loaded {
    pub(super) nodes: IdMap<Node>,
    /// Loaded commits that the exclusions reach.
    pub(super) excluded: IdSet,
    /// Author dates, kept only for a walk that orders by them.
    pub(super) authors: IdMap<i64>,
}

pub(super) struct Request<'a> {
    pub(super) tips: &'a [ObjectId],
    pub(super) exclude: &'a [ObjectId],
    /// Nothing looks past an excluded commit, so its ancestors stay out.
    pub(super) bounded: bool,
    pub(super) author_dates: bool,
    pub(super) limits: GraphLimits,
}

struct Loader<'a> {
    objects: &'a mut InspectionObjects,
    overrides: &'a mut ParentOverrides,
    hash: HashKind,
    limits: GraphLimits,
    author_dates: bool,
    loaded: Loaded,
    edges: usize,
    retained: usize,
    pos_ids: PosMap<ObjectId>,
}

fn limit_exceeded() -> Error {
    store_corrupt("History query limit exceeded")
}

fn stale() -> Error {
    Error::Other(Box::new(StaleGraph))
}

impl Loader<'_> {
    fn charge(&mut self, parents: usize) -> Result<(), Error> {
        self.edges = self.edges.saturating_add(parents);
        if self.loaded.nodes.len() >= self.limits.max_commits
            || self.edges > self.limits.max_parent_links
        {
            return Err(limit_exceeded());
        }
        Ok(())
    }

    /// Read a commit that no graph row describes. Returns its parents.
    fn read(&mut self, id: ObjectId) -> Result<Vec<ObjectId>, Error> {
        let (kind, mut data) = self.objects.read(id)?;
        if kind != ObjectKind::Commit {
            return Err(Error::UnexpectedKind {
                expected: ObjectKind::Commit,
                actual: kind,
            });
        }
        let commit = Commit::parse(&data, self.hash)?;
        let time = commit.committer.seconds;
        let tree = commit.tree;
        if self.author_dates {
            self.loaded.authors.insert(id, commit.author.seconds);
        }
        let parents = self.overrides.take_parents(id, commit.parents);
        self.charge(parents.len())?;
        self.retained = self.retained.saturating_add(data.len());
        if self.retained > RETAINED {
            data = Vec::new();
        }
        self.loaded.nodes.insert(
            id,
            Node {
                shallow: self.overrides.is_shallow(id),
                data,
                parents: parents.clone(),
                time,
                tree,
            },
        );
        Ok(parents)
    }

    #[inline]
    fn graph_id(&mut self, graph: &WalkGraph, pos: u32) -> ObjectId {
        *self
            .pos_ids
            .entry(pos)
            .or_insert_with(|| graph.id(pos).into())
    }

    /// Take a commit from its graph row. Returns the rows of its parents.
    fn row(&mut self, graph: &WalkGraph, pos: u32) -> Result<Vec<u32>, Error> {
        let rows = graph.parents(pos).to_vec();
        self.charge(rows.len())?;
        crate::store::bump_graph_visited_nodes();
        let id = self.graph_id(graph, pos);
        let parents = rows.iter().map(|&row| self.graph_id(graph, row)).collect();
        let node = Node {
            shallow: false,
            data: Vec::new(),
            parents,
            time: graph.time(pos),
            tree: graph.tree(pos)?.into(),
        };
        self.loaded.nodes.insert(id, node);
        Ok(rows)
    }

    /// Compare a row that the walk enters the graph through with its commit.
    fn enter(&mut self, graph: &WalkGraph, pos: u32) -> Result<(), Error> {
        let (kind, data) = self.objects.read(graph.id(pos).into())?;
        if kind != ObjectKind::Commit || !row_matches(graph, self.hash, pos, &data)? {
            return Err(stale());
        }
        Ok(())
    }
}

/// Load the commits of a walk from `tips` that leaves out what `exclude`
/// reaches. A graph that disagrees with a commit fails with [`StaleGraph`],
/// and the caller then loads without one.
pub(super) fn load(
    repo: &Repository,
    objects: &mut InspectionObjects,
    overrides: &mut ParentOverrides,
    graph: Option<&WalkGraph>,
    request: &Request<'_>,
) -> Result<Loaded, Error> {
    let mut loader = Loader {
        objects,
        overrides,
        hash: repo.object_hash(),
        limits: request.limits,
        author_dates: request.author_dates,
        loaded: Loaded {
            nodes: IdMap::default(),
            excluded: IdSet::default(),
            authors: IdMap::default(),
        },
        edges: 0,
        retained: 0,
        pos_ids: PosMap::default(),
    };
    // The commits outside the graph, down to the rows they lead into.
    let mut entries = Vec::new();
    let mut entered = HashSet::new();
    let mut pending: Vec<_> = request.tips.to_vec();
    pending.extend(request.exclude);
    while let Some(id) = pending.pop() {
        if loader.loaded.nodes.contains_key(&id) {
            continue;
        }
        if let Some(graph) = graph
            && let Some(pos) = graph.position(id.oid())
        {
            if entered.insert(pos) {
                loader.enter(graph, pos)?;
                entries.push(pos);
            }
            continue;
        }
        pending.extend(loader.read(id)?);
    }
    let Some(graph) = graph else {
        exclude_loaded(&mut loader.loaded, request.exclude);
        return Ok(loader.loaded);
    };
    if request.exclude.is_empty() || !request.bounded {
        let mut seen = vec![0u64; graph.len().div_ceil(64)];
        let mut pending = entries;
        while let Some(pos) = pending.pop() {
            let (word, bit) = (pos as usize / 64, 1u64 << (pos % 64));
            if seen[word] & bit != 0 {
                continue;
            }
            seen[word] |= bit;
            pending.extend(loader.row(graph, pos)?);
        }
        exclude_loaded(&mut loader.loaded, request.exclude);
        return Ok(loader.loaded);
    }

    // Outside the graph every commit is loaded, so paint there first and
    // carry the colors over to the rows those commits lead into.
    let mut paint = RangePaint::default();
    let starts = [
        (request.exclude, RangePaint::EXCLUDED),
        (request.tips, RangePaint::WANTED),
    ];
    for (starts, color) in starts {
        let mut seen = HashSet::new();
        let mut pending = starts.to_vec();
        while let Some(id) = pending.pop() {
            if !seen.insert(id) {
                continue;
            }
            match loader.loaded.nodes.get(&id) {
                Some(node) => {
                    pending.extend(&node.parents);
                    if color == RangePaint::EXCLUDED {
                        loader.loaded.excluded.insert(id);
                    }
                }
                None => {
                    let pos = graph.position(id.oid()).ok_or_else(stale)?;
                    if !paint.paint(graph, pos, color)? {
                        return Err(stale());
                    }
                }
            }
        }
    }
    let mut range = Vec::new();
    let mut visits = 0usize;
    let complete = paint.settle(graph, |pos, selected| {
        visits += 1;
        if visits > request.limits.max_commits {
            return Err(limit_exceeded());
        }
        crate::store::bump_graph_visited_nodes();
        if selected {
            range.push(pos);
        }
        Ok(())
    })?;
    if !complete {
        return Err(stale());
    }
    loader.pos_ids.reserve(range.len());
    let mut beside = Vec::new();
    for &pos in &range {
        for parent in loader.row(graph, pos)? {
            if !paint.selected(parent) {
                beside.push(parent);
            }
        }
    }
    // Starting points and the parents next to the range are looked at, but
    // nothing follows them further down.
    beside.extend(entered.iter().filter(|&&pos| !paint.selected(pos)));
    for pos in beside {
        let id = loader.graph_id(graph, pos);
        if !loader.loaded.nodes.contains_key(&id) {
            loader.row(graph, pos)?;
        }
        loader.loaded.excluded.insert(id);
    }
    Ok(loader.loaded)
}

/// Mark everything loaded that the exclusions reach.
fn exclude_loaded(loaded: &mut Loaded, exclude: &[ObjectId]) {
    let mut pending = exclude.to_vec();
    while let Some(id) = pending.pop() {
        if loaded.excluded.insert(id)
            && let Some(node) = loaded.nodes.get(&id)
        {
            pending.extend(&node.parents);
        }
    }
}

/// The text of a commit that is shown or matched. Whatever a graph row
/// supplied about that commit must agree with it.
pub(super) fn text<'a>(
    objects: &mut InspectionObjects,
    graph: Option<&WalkGraph>,
    hash: HashKind,
    id: ObjectId,
    node: &'a Node,
) -> Result<Cow<'a, [u8]>, Error> {
    if !node.data.is_empty() {
        return Ok(Cow::Borrowed(&node.data));
    }
    let (kind, data) = objects.read(id)?;
    if kind != ObjectKind::Commit {
        return Err(Error::UnexpectedKind {
            expected: ObjectKind::Commit,
            actual: kind,
        });
    }
    if let Some(graph) = graph
        && let Some(pos) = graph.position(id.oid())
        && !row_matches(graph, hash, pos, &data)?
    {
        return Err(stale());
    }
    Ok(Cow::Owned(data))
}
