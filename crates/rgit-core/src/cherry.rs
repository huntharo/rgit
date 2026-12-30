//! Find commits with an equivalent patch on the other side of a branch.

use std::{
    collections::{HashMap, HashSet},
    hash::{DefaultHasher, Hash, Hasher},
};

use crate::{
    BStr, Error, GraphLimits, ObjectId, Repository,
    diff::{diff_blob, render_patch},
    history_filter::TreeChanges,
    inspection::{hash_chunks, store_corrupt},
    log_show::{Commit, commit_subject},
    patch_id::{self, Mode},
    rev_list::{ListedCommit, QueryWalk, RevListOptions, Side},
};

pub struct CherryCommit {
    pub id: ObjectId,
    pub equivalent: bool,
    pub subject: Vec<u8>,
}

impl Repository {
    pub fn cherry(
        &self,
        upstream: Option<&BStr>,
        head: Option<&BStr>,
        limit: Option<&BStr>,
        verbose: bool,
    ) -> Result<Vec<CherryCommit>, Error> {
        let upstream = match upstream {
            Some(name) => self.commit_id(name)?,
            None => {
                let (branch, _) = self.inner.head_reference()?;
                let (_, name) = branch
                    .as_deref()
                    .and_then(|name| name.strip_prefix(b"refs/heads/"))
                    .and_then(|name| crate::status::upstream(self.inner.config(), name))
                    .ok_or(Error::UnsupportedCapability(
                        "no upstream configured for the current branch",
                    ))?;
                self.commit_id(BStr::new(&name))?
            }
        };
        let head = self.commit_id(head.unwrap_or_else(|| BStr::new(b"HEAD")))?;
        let limit = limit.map(|rev| self.commit_id(rev)).transpose()?;
        self.cherry_rows(upstream, head, limit, verbose, true)
    }

    /// Unlike [`Repository::cherry`], commits that change nothing have no
    /// equivalent. A rebase keeps them.
    pub(crate) fn equivalent_replay_picks(
        &self,
        upstream: ObjectId,
        head: ObjectId,
        upstream_only: Option<&[ObjectId]>,
        picks: &[rgit_kernel::oid::Oid],
    ) -> Result<HashSet<ObjectId>, Error> {
        if let Some(other) = upstream_only {
            let mut walk = QueryWalk::new(self, GraphLimits::default())?;
            let ours: Vec<_> = picks.iter().copied().map(ObjectId::from).collect();
            let mut signatures = Signatures::new(self)?;
            signatures.match_empty = false;
            return signatures.shared(&mut walk, [other, &ours]);
        }
        Ok(self
            .cherry_rows(upstream, head, None, false, false)?
            .into_iter()
            .filter(|row| row.equivalent)
            .map(|row| row.id)
            .collect())
    }

    fn cherry_rows(
        &self,
        upstream: ObjectId,
        head: ObjectId,
        limit: Option<ObjectId>,
        verbose: bool,
        match_empty: bool,
    ) -> Result<Vec<CherryCommit>, Error> {
        let mut walk = QueryWalk::new(self, GraphLimits::default())?;
        // Use the listing walk's generation frontier and stale-graph retry.
        // The limit cuts only the head side. A merge contributes parents to
        // the walk but never a candidate patch.
        let side = |tip: ObjectId, other: ObjectId, bottom: Option<ObjectId>| {
            let mut specs = vec![tip.to_string(), format!("^{other}")];
            if let Some(id) = bottom {
                specs.push(format!("^{id}"));
            }
            let listing = self.rev_list(
                &specs
                    .iter()
                    .map(|s| BStr::new(s.as_bytes()))
                    .collect::<Vec<_>>(),
                &RevListOptions {
                    no_merges: true,
                    read_grafts: true,
                    ..Default::default()
                },
                GraphLimits::default(),
            )?;
            Ok::<_, Error>(
                listing
                    .commits
                    .into_iter()
                    .map(|row| row.id)
                    .collect::<Vec<_>>(),
            )
        };
        let mut picks = side(head, upstream, limit)?;
        if picks.is_empty() {
            return Ok(Vec::new());
        }
        picks.reverse();
        let upstream_only = side(upstream, head, None)?;

        let mut signatures = Signatures::new(self)?;
        signatures.match_empty = match_empty;
        let equivalent = signatures.shared(&mut walk, [&upstream_only, &picks])?;

        let mut result = Vec::new();
        for id in picks {
            let equivalent = equivalent.contains(&id);
            let subject = if verbose {
                let (_, data) = signatures.trees.objects.read(id)?;
                commit_subject(Commit::parse(&data, self.object_hash())?.message)
            } else {
                Vec::new()
            };
            result.push(CherryCommit {
                id,
                equivalent,
                subject,
            });
        }
        Ok(result)
    }
}

pub(crate) fn equivalent(
    repo: &Repository,
    walk: &mut QueryWalk,
    commits: &[ListedCommit],
) -> Result<HashSet<ObjectId>, Error> {
    let mut sides = [Vec::new(), Vec::new()];
    for row in commits {
        sides[usize::from(row.side == Side::Right)].push(row.id);
    }
    Signatures::new(repo)?.shared(walk, [&sides[0], &sides[1]])
}

/// Blob bytes that may be in memory for one file of a patch. They are dropped
/// before the next file is read, so the number of commits has no limit.
const FILE_BYTES: usize = 512 * 1024 * 1024;

/// Commits that make another worker worth its start.
const COMMITS_PER_WORKER: usize = if cfg!(test) { 8 } else { 256 };

/// The parent's tree, if any, and the commit's tree.
type TreePair = (Option<ObjectId>, ObjectId);
type Compared = (ObjectId, TreePair);

/// Hash the files that a commit changes, and whether each one is added,
/// deleted or modified. Equal hashes only cause patches to be compared.
fn outline(
    trees: &mut TreeChanges,
    (old, tree): TreePair,
    match_empty: bool,
) -> Result<Option<u64>, Error> {
    let changes = trees.between(old, tree, &[])?;
    if changes.is_empty() && !match_empty {
        return Ok(None);
    }
    let mut outline = DefaultHasher::new();
    for (path, row) in &changes {
        let kind = (row.before.is_some(), row.after.is_some());
        (path, kind).hash(&mut outline);
    }
    Ok(Some(outline.finish()))
}

struct Signatures<'a> {
    repo: &'a Repository,
    trees: TreeChanges,
    ids: HashMap<TreePair, ObjectId>,
    /// Whether commits that change nothing are equivalent to each other.
    match_empty: bool,
    #[cfg(test)]
    bytes: usize,
}

impl<'a> Signatures<'a> {
    fn new(repo: &'a Repository) -> Result<Self, Error> {
        Ok(Self {
            repo,
            trees: TreeChanges::new(repo)?,
            ids: HashMap::new(),
            match_empty: true,
            #[cfg(test)]
            bytes: 0,
        })
    }

    /// Commits whose patch also occurs on the other side.
    ///
    /// Equal patches change the same files in the same way. The trees alone
    /// tell that, so blobs are read only for commits that agree on it with
    /// a commit across the range.
    fn shared(
        &mut self,
        walk: &mut QueryWalk,
        sides: [&[ObjectId]; 2],
    ) -> Result<HashSet<ObjectId>, Error> {
        let small = usize::from(sides[1].len() < sides[0].len());
        let mut outlines: HashMap<u64, [Vec<ObjectId>; 2]> = HashMap::new();
        for side in [small, 1 - small] {
            // Without a patch on the smaller side nothing can match.
            if side != small && outlines.is_empty() {
                break;
            }
            let mut commits = Vec::with_capacity(sides[side].len());
            for &id in sides[side] {
                if let Some(trees) = Self::trees(walk, id)? {
                    commits.push((id, trees));
                }
            }
            for (id, outline) in self.outlines(&commits)? {
                if side == small {
                    outlines.entry(outline).or_default()[side].push(id);
                } else if let Some(group) = outlines.get_mut(&outline) {
                    group[side].push(id);
                }
            }
        }
        let mut result = HashSet::new();
        for group in outlines.into_values() {
            if group.iter().any(Vec::is_empty) {
                continue;
            }
            let mut patches: HashMap<ObjectId, [Vec<ObjectId>; 2]> = HashMap::new();
            for (side, ids) in group.into_iter().enumerate() {
                for id in ids {
                    if let Some(signature) = self.signature(walk, id)? {
                        patches.entry(signature).or_default()[side].push(id);
                    }
                }
            }
            for group in patches.into_values() {
                if group.iter().all(|ids| !ids.is_empty()) {
                    result.extend(group.into_iter().flatten());
                }
            }
        }
        Ok(result)
    }

    /// The trees that the patch of `id` compares. Merges have no patch.
    fn trees(walk: &mut QueryWalk, id: ObjectId) -> Result<Option<TreePair>, Error> {
        let links = walk.links(id)?;
        if links.parents > 1 {
            return Ok(None);
        }
        let old = links
            .first
            .map(|id| walk.links(id).map(|links| links.tree))
            .transpose()?;
        Ok(Some((old, links.tree)))
    }

    /// The outline of each commit that has one. Outlines do not depend on each
    /// other, so workers share a long list. Each reads its own trees.
    fn outlines(&mut self, commits: &[Compared]) -> Result<Vec<(ObjectId, u64)>, Error> {
        let match_empty = self.match_empty;
        let list = |trees: &mut TreeChanges, commits: &[Compared]| {
            let outline = |&(id, pair): &Compared| {
                let outline = outline(trees, pair, match_empty).transpose()?;
                Some(outline.map(|outline| (id, outline)))
            };
            commits.iter().filter_map(outline).collect::<Result<_, _>>()
        };
        let workers = std::thread::available_parallelism()
            .map_or(1, |count| count.get().min(4))
            .min(commits.len() / COMMITS_PER_WORKER);
        if workers < 2 {
            return list(&mut self.trees, commits);
        }
        let mut all: Vec<Result<Vec<_>, Error>> = Vec::new();
        let io = crate::fsx::current_io_scope();
        let (repo, list) = (self.repo, &list);
        std::thread::scope(|scope| -> Result<(), Error> {
            let mut chunks = commits.chunks(commits.len().div_ceil(workers));
            let first = chunks.next().unwrap_or_default();
            let mut tasks = Vec::new();
            for chunk in chunks {
                let io = io.clone();
                let work = move || {
                    let _guard = crate::fsx::enter_io_scope(io);
                    list(&mut TreeChanges::new(repo)?, chunk)
                };
                tasks.push(std::thread::Builder::new().spawn_scoped(scope, work)?);
            }
            all.push(list(&mut self.trees, first));
            for task in tasks {
                all.push(
                    task.join()
                        .map_err(|_| store_corrupt("cherry worker failed"))?,
                );
            }
            Ok(())
        })?;
        let mut result = Vec::with_capacity(commits.len());
        for part in all {
            result.append(&mut part?);
        }
        Ok(result)
    }

    fn signature(&mut self, walk: &mut QueryWalk, id: ObjectId) -> Result<Option<ObjectId>, Error> {
        let Some((old, tree)) = Self::trees(walk, id)? else {
            return Ok(None);
        };
        if let Some(&signature) = self.ids.get(&(old, tree)) {
            return Ok(Some(signature));
        }
        let mut file_ids = Vec::new();
        for (path, row) in self.trees.between(old, tree, &[])? {
            let mut patch = Vec::new();
            let mut version = |entry| diff_blob(&mut self.trees.objects, entry);
            let before = row.before.as_ref().map(&mut version).transpose()?;
            let after = row.after.as_ref().map(&mut version).transpose()?;
            let bytes = before.as_ref().map_or(0, |v| v.data.len())
                + after.as_ref().map_or(0, |v| v.data.len());
            #[cfg(test)]
            {
                self.bytes += bytes;
            }
            if bytes > FILE_BYTES {
                return Err(Error::GraphLimit {
                    resource: "cherry blob bytes",
                    limit: FILE_BYTES,
                });
            }
            if before
                .as_ref()
                .zip(after.as_ref())
                .is_some_and(|(a, b)| a.mode & 0o170000 != b.mode & 0o170000)
            {
                render_patch(&mut patch, &path, before.as_ref(), None)?;
                render_patch(&mut patch, &path, None, after.as_ref())?;
            } else {
                render_patch(&mut patch, &path, before.as_ref(), after.as_ref())?;
            }
            patch_id::read(patch.as_slice(), id.kind(), Mode::Stable, |entry| {
                file_ids.push(entry.patch);
                Ok(())
            })?;
        }
        file_ids.sort_unstable();
        // Commits that change nothing share one patch, as in C Git.
        let chunks = file_ids.iter().map(ObjectId::as_slice).collect::<Vec<_>>();
        let signature = hash_chunks(id.kind(), &chunks)?;
        self.ids.insert((old, tree), signature);
        Ok(Some(signature))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::write::{CommitRequest, InitOptions, Signature};

    #[test]
    fn cherry_signature_work_scales_with_distinct_tree_pairs() -> Result<(), Error> {
        let root = tempfile::tempdir()?;
        let repo = crate::write::init(root.path(), &InitOptions::default())?;
        let signature = Signature {
            name: b"Oracle".to_vec(),
            email: b"oracle@example.invalid".to_vec(),
            seconds: 1_000_000_000,
            offset_minutes: 0,
        };
        let request = CommitRequest {
            message: b"append\n".to_vec(),
            author: signature.clone(),
            committer: signature,
            allow_empty: false,
        };
        let mut commits = Vec::new();
        for i in 0..1000 {
            let blob = repo.write_blob(format!("{i:04}\n").as_bytes())?;
            let tree = repo.mktree(
                format!("100644 blob {blob}\ttest\n").as_bytes(),
                false,
                false,
            )?;
            let parents: Vec<_> = commits.last().copied().into_iter().collect();
            commits.push(repo.commit_tree(tree, &parents, &request)?);
        }
        for count in [10, 100, 1000] {
            let mut walk = QueryWalk::new(&repo, GraphLimits::default())?;
            let rows = walk.ordered(commits[count - 1])?;
            let mut signatures = Signatures::new(&repo)?;
            let mut distinct = HashSet::new();
            for &id in &rows {
                distinct.extend(signatures.signature(&mut walk, id)?);
            }
            assert_eq!(distinct.len(), count);
            assert_eq!(walk.nodes.len(), count);
            assert_eq!(signatures.ids.len(), count);
            assert_eq!(signatures.bytes, 10 * count - 5);
            for id in rows {
                assert!(signatures.signature(&mut walk, id)?.is_some());
            }
            assert_eq!(signatures.bytes, 10 * count - 5);
        }
        Ok(())
    }

    /// Blobs are read only for commits that change the same files on both
    /// sides, however long the branches are.
    #[test]
    fn unmatched_commits_read_no_blob() -> Result<(), Error> {
        let root = tempfile::tempdir()?;
        let repo = crate::write::init(root.path(), &InitOptions::default())?;
        let signature = Signature {
            name: b"Oracle".to_vec(),
            email: b"oracle@example.invalid".to_vec(),
            seconds: 1_000_000_000,
            offset_minutes: 0,
        };
        let request = CommitRequest {
            message: b"change\n".to_vec(),
            author: signature.clone(),
            committer: signature,
            allow_empty: false,
        };
        let commit = |names: &[String], parents: &[ObjectId]| -> Result<ObjectId, Error> {
            let mut rows = names
                .iter()
                .map(|name| {
                    let blob = repo.write_blob(format!("{:<9}\n", &name[..1]).as_bytes())?;
                    Ok(format!("100644 blob {blob}\t{name}\n"))
                })
                .collect::<Result<Vec<_>, Error>>()?;
            rows.sort();
            let tree = repo.mktree(rows.concat().as_bytes(), false, false)?;
            repo.commit_tree(tree, parents, &request)
        };
        for count in [10, 20, 40] {
            let base = commit(&["base".to_owned()], &[])?;
            let mut sides = [Vec::new(), Vec::new()];
            for (side, ids) in ["left", "right"].into_iter().zip(&mut sides) {
                let mut names = vec!["base".to_owned()];
                let mut parent = base;
                let own = (0..count).map(|n| format!("{side}{n:03}"));
                for name in own.chain(["shared".to_owned()]) {
                    names.push(name);
                    parent = commit(&names, &[parent])?;
                    ids.push(parent);
                }
            }
            let mut walk = QueryWalk::new(&repo, GraphLimits::default())?;
            let mut signatures = Signatures::new(&repo)?;
            let shared = signatures.shared(&mut walk, [&sides[0], &sides[1]])?;
            assert_eq!(shared, HashSet::from([sides[0][count], sides[1][count]]));
            assert_eq!(signatures.bytes, 2 * 10);
            // An empty side ends the search before the other is looked at.
            let read = signatures.trees.tree_rows();
            let alone = signatures.shared(&mut walk, [&[], &sides[1]])?;
            assert_eq!((alone.len(), signatures.trees.tree_rows()), (0, read));
        }
        Ok(())
    }
}
