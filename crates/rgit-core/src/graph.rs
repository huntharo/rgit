//! Ancestry comes from parent edges. A verified commit-graph may only prune
//! an `is_ancestor` walk below the ancestor's generation (decision 0002);
//! every followed edge is still read from the commit object.

use std::collections::{HashMap, HashSet};
use std::io::Read;

use bstr::ByteSlice;
use rgit_kernel::{KernelError, dag::Dag};

use crate::inspection::{object_link_line, store_corrupt};
use crate::store::HashKind;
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
            max_commits: 1_000_000,
            max_parent_links: 4_000_000,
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

impl Repository {
    /// All best common ancestors, sorted by object ID. An empty set is valid.
    pub fn merge_bases(
        &self,
        left: &BStr,
        right: &BStr,
        limits: GraphLimits,
    ) -> Result<Vec<ObjectId>, Error> {
        let roots = [self.commit_id(left)?, self.commit_id(right)?];
        let graph = self.commit_graph(&roots, limits)?;
        graph.merge_bases()
    }

    pub fn is_ancestor(
        &self,
        ancestor: &BStr,
        descendant: &BStr,
        limits: GraphLimits,
    ) -> Result<bool, Error> {
        let roots = [self.commit_id(ancestor)?, self.commit_id(descendant)?];
        if let Some(answer) = self.generation_is_ancestor(roots[0], roots[1], limits)? {
            return Ok(answer);
        }
        let graph = self.commit_graph(&roots, limits)?;
        Ok(graph.dag()?.is_ancestor(graph.roots[0], graph.roots[1])?)
    }

    /// Answer `is_ancestor` with a walk pruned by commit-graph generations.
    ///
    /// Generations strictly increase from parent to child, so a commit whose
    /// generation is below the ancestor's cannot reach it. The walk reads
    /// parents from commit objects and stops using the graph (returns `None`)
    /// when a visited row disagrees with its object. An unreadable or invalid
    /// graph, shallow history or replacement refs also return `None`.
    fn generation_is_ancestor(
        &self,
        ancestor: ObjectId,
        descendant: ObjectId,
        limits: GraphLimits,
    ) -> Result<Option<bool>, Error> {
        let common = self.common_anchor()?;
        if !self.history_boundaries(&common, limits)?.is_empty()
            || !crate::replace::for_reads(&self.inner)?.is_empty()
        {
            return Ok(None);
        }
        let Ok(objects_dir) = common.sub(b"objects") else {
            return Ok(None);
        };
        let Ok(Some((generations, _))) =
            crate::store::commit_graph::load(&objects_dir, self.object_hash())
        else {
            return Ok(None);
        };
        let Some(target) = generations.position(ancestor.oid()) else {
            return Ok(None);
        };
        let cutoff = generations.generation(target);
        let mut objects = crate::inspection::InspectionObjects::new(self, &common)?;
        let mut seen = HashSet::new();
        let mut pending = vec![descendant];
        while let Some(id) = pending.pop() {
            if id == ancestor {
                return Ok(Some(true));
            }
            if !seen.insert(id) {
                continue;
            }
            if seen.len() > limits.max_commits {
                return Err(Error::GraphLimit {
                    resource: "commits",
                    limit: limits.max_commits,
                });
            }
            let row = generations.position(id.oid());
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
                && !generations.commits[row]
                    .parents
                    .iter()
                    .copied()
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
        let root = self.commit_id(revision)?;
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
        self.commit_graph(&[left, right], GraphLimits::default())?
            .merge_bases()
    }

    pub(crate) fn commit_id(&self, revision: &BStr) -> Result<ObjectId, Error> {
        let id = self.resolve(revision)?;
        let (oid, _) = self
            .inner
            .object_database()?
            .peel(id.oid(), ObjectKind::Commit.kernel())?;
        Ok(oid.into())
    }

    fn commit_graph(&self, roots: &[ObjectId], limits: GraphLimits) -> Result<Graph, Error> {
        let common = self.common_anchor()?;
        let shallow = self.history_boundaries(&common, limits)?;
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
            Ok(if shallow.contains(&id) {
                Vec::new()
            } else {
                parents
            })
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

    fn merge_bases(&self) -> Result<Vec<ObjectId>, Error> {
        let mut result: Vec<_> = self
            .dag()?
            .merge_base_all(self.roots[0], self.roots[1])?
            .into_iter()
            .map(|index| self.nodes[index])
            .collect();
        result.sort_unstable();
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
