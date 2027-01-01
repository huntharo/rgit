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
    store::commit_graph::WalkGraph,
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
        let (mut picks, upstream_only) = if limit.is_none() {
            // Single symmetric-difference walk gathers both sides in one pass.
            let spec = format!("{upstream}...{head}");
            let listing = self.rev_list(
                &[BStr::new(spec.as_bytes())],
                &RevListOptions {
                    left_right: true,
                    no_merges: true,
                    read_grafts: true,
                    ..Default::default()
                },
                GraphLimits::default(),
            )?;
            let mut right = Vec::new();
            let mut left = Vec::new();
            for row in listing.commits {
                if row.side == Side::Right {
                    right.push(row.id);
                } else {
                    left.push(row.id);
                }
            }
            if right.is_empty() {
                return Ok(Vec::new());
            }
            right.reverse();
            (right, left)
        } else {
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
            (picks, upstream_only)
        };

        let mut signatures = Signatures::new(self)?;
        signatures.match_empty = match_empty;
        let equivalent = signatures.shared(&mut walk, [&upstream_only, &picks])?;

        let mut result = Vec::with_capacity(picks.len());
        for id in picks.drain(..) {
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
const COMMITS_PER_WORKER: usize = if cfg!(test) { 4 } else { 16 };

/// Minimum commits on the larger side before consulting commit-graph
/// changed-path Bloom filters to prune commits that cannot match any
/// changed-path outline from the smaller side.
const BLOOM_MIN_COMMITS: usize = if cfg!(test) { 4 } else { 16 };

/// Maximum distinct representative paths probed via commit-graph Bloom filters.
const MAX_BLOOM_PATHS: usize = 64;

/// The parent's tree, if any, and the commit's tree.
type TreePair = (Option<ObjectId>, ObjectId);
type Compared = (ObjectId, TreePair);

/// Outline hash of an empty diff (identical parent and child trees).
#[inline]
fn empty_outline_hash() -> u64 {
    DefaultHasher::new().finish()
}

type OutlineWithRep = (u64, Option<Vec<u8>>);
type CommitOutline = (ObjectId, u64, Option<Vec<u8>>);
type ComputedSig = (TreePair, ObjectId, usize);

/// Hash the files that a commit changes, and whether each one is added,
/// deleted or modified. Equal hashes only cause patches to be compared.
/// Also optionally returns the longest changed path so the caller can build
/// an exact commit-graph changed-path Bloom pre-filter for the opposite side.
fn outline_with_rep(
    trees: &mut TreeChanges,
    (old, tree): TreePair,
    match_empty: bool,
    want_rep: bool,
) -> Result<Option<OutlineWithRep>, Error> {
    if old == Some(tree) {
        return Ok(match_empty.then(|| (empty_outline_hash(), None)));
    }
    let changes = trees.between(old, tree, &[])?;
    if changes.is_empty() {
        return Ok(match_empty.then(|| (empty_outline_hash(), None)));
    }
    let mut outline = DefaultHasher::new();
    let mut rep: Option<&[u8]> = None;
    for (path, row) in &changes {
        let kind = (row.before.is_some(), row.after.is_some());
        (path, kind).hash(&mut outline);
        if want_rep && rep.is_none_or(|best| path.len() > best.len()) {
            rep = Some(path.as_slice());
        }
    }
    Ok(Some((outline.finish(), rep.map(<[u8]>::to_vec))))
}

/// Validate a tree path for `WalkGraph::open_listing` Bloom keys.
fn valid_bloom_path(path: &[u8]) -> bool {
    !path.is_empty()
        && !path.starts_with(b"/")
        && !path.ends_with(b"/")
        && !path.windows(2).any(|w| w == b"//")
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
    /// a commit across the range. When the smaller side has at most 64
    /// distinct representative changed paths and a commit-graph with
    /// changed-path Bloom filters is available, non-empty commits on the
    /// larger side whose Bloom filter misses every representative path are
    /// pruned with zero tree reads.
    fn shared(
        &mut self,
        walk: &mut QueryWalk,
        sides: [&[ObjectId]; 2],
    ) -> Result<HashSet<ObjectId>, Error> {
        let small = usize::from(sides[1].len() < sides[0].len());
        let large = 1 - small;
        if sides[small].is_empty() || sides[large].is_empty() {
            return Ok(HashSet::new());
        }
        let total = sides[0].len() + sides[1].len();
        if total >= 16 {
            self.trees.objects.expect_long_walk();
        }
        let mut outlines: HashMap<u64, [Vec<ObjectId>; 2]> = HashMap::new();

        // Phase 1: Compute outlines and one representative changed path per
        // non-empty commit on the smaller side.
        let mut small_commits = Vec::with_capacity(sides[small].len());
        let mut small_pairs: HashMap<ObjectId, TreePair> =
            HashMap::with_capacity(sides[small].len());
        for &id in sides[small] {
            if let Some(trees) = Self::trees(walk, id)? {
                small_pairs.insert(id, trees);
                small_commits.push((id, trees));
            }
        }
        if small_commits.is_empty() {
            return Ok(HashSet::new());
        }
        let mut rep_paths: Vec<Vec<u8>> = Vec::new();
        let mut can_bloom = true;
        let mut has_empty_small = false;
        let empty_hash = empty_outline_hash();
        for (id, outline, rep) in self.outlines(&small_commits, true)? {
            outlines.entry(outline).or_default()[small].push(id);
            if let Some(path) = rep {
                if valid_bloom_path(&path) {
                    rep_paths.push(path);
                } else {
                    can_bloom = false;
                }
            } else if outline == empty_hash {
                has_empty_small = true;
            } else {
                can_bloom = false;
            }
        }
        if outlines.is_empty() {
            return Ok(HashSet::new());
        }

        // Phase 2: Collect candidate commits on the larger side, pruning via
        // commit-graph changed-path Bloom filters whenever exact.
        let mut large_commits = Vec::with_capacity(sides[large].len());
        let mut large_pairs: HashMap<ObjectId, TreePair> =
            HashMap::with_capacity(sides[large].len());
        for &id in sides[large] {
            if let Some(trees) = Self::trees(walk, id)? {
                large_pairs.insert(id, trees);
                large_commits.push((id, trees));
            }
        }

        rep_paths.sort_unstable();
        rep_paths.dedup();
        let mut large_to_diff = Vec::with_capacity(large_commits.len());
        let mut bloom_skipped: Vec<Compared> = Vec::new();

        let common = self.repo.common_anchor()?;
        let bloom_graph = if can_bloom
            && !rep_paths.is_empty()
            && rep_paths.len() <= MAX_BLOOM_PATHS
            && large_commits.len() >= BLOOM_MIN_COMMITS
            && self.repo.config_bool("core.commitgraph")? != Some(false)
            && self.repo.config_bool("commitgraph.readchangedpaths")? != Some(false)
            && !self
                .repo
                .has_history_overrides(&common, crate::GraphLimits::default())?
            && !self.trees.objects.has_replacements()
        {
            let objects = common.sub(b"objects")?;
            let key_slices: Vec<&[u8]> = rep_paths.iter().map(Vec::as_slice).collect();
            match WalkGraph::open_listing(&objects, self.repo.object_hash(), &key_slices, false) {
                Ok(graph) => graph,
                Err(
                    crate::store::Error::Malformed(_)
                    | crate::store::Error::GenerationMismatch(_)
                    | crate::store::Error::Checksum(_),
                ) => None,
                Err(error) => return Err(error.into()),
            }
        } else {
            None
        };

        if let Some(graph) = bloom_graph {
            for (id, (old, tree)) in large_commits {
                if old == Some(tree) {
                    if self.match_empty && has_empty_small {
                        outlines.entry(empty_hash).or_default()[large].push(id);
                    }
                    continue;
                }
                // Commit-graph changed-path Bloom filters encode diffs against
                // the first parent. Every non-root, single-parent commit whose
                // filter misses every representative path from `sides[small]`
                // cannot match any non-empty commit on `sides[small]`.
                if old.is_some()
                    && !has_empty_small
                    && let Some(pos) = graph.position(id.oid())
                    && graph.unchanged(pos)
                {
                    bloom_skipped.push((id, (old, tree)));
                } else {
                    large_to_diff.push((id, (old, tree)));
                }
            }
            match graph.check_query() {
                Ok(()) => {}
                Err(
                    crate::store::Error::Malformed(_) | crate::store::Error::GenerationMismatch(_),
                ) => {
                    // Fail closed on corrupt/stale commit-graph: diff skipped commits normally.
                    large_to_diff.append(&mut bloom_skipped);
                }
                Err(error) => return Err(error.into()),
            }
        } else {
            for (id, (old, tree)) in large_commits {
                if old == Some(tree) {
                    if self.match_empty && has_empty_small {
                        outlines.entry(empty_hash).or_default()[large].push(id);
                    }
                    continue;
                }
                large_to_diff.push((id, (old, tree)));
            }
        }

        for (id, outline, _) in self.outlines(&large_to_diff, false)? {
            if let Some(group) = outlines.get_mut(&outline) {
                group[large].push(id);
            }
        }

        // Phase 3: Compute exact patch-ids only for outline-matched groups.
        let mut matched_groups: Vec<[Vec<ObjectId>; 2]> = outlines
            .into_values()
            .filter(|group| group.iter().all(|ids| !ids.is_empty()))
            .collect();
        if matched_groups.is_empty() {
            return Ok(HashSet::new());
        }

        // Collect distinct uncached TreePairs needed across all matched groups.
        let mut needed_pairs: Vec<TreePair> = Vec::new();
        let mut seen_pairs: HashSet<TreePair> = HashSet::new();
        for group in &matched_groups {
            for (side, ids) in group.iter().enumerate() {
                let pair_map = if side == small {
                    &small_pairs
                } else {
                    &large_pairs
                };
                for &id in ids {
                    if let Some(&pair) = pair_map.get(&id)
                        && !self.ids.contains_key(&pair)
                        && seen_pairs.insert(pair)
                    {
                        needed_pairs.push(pair);
                    }
                }
            }
        }
        self.populate_signatures(&needed_pairs)?;

        let mut result = HashSet::new();
        for group in matched_groups.drain(..) {
            let mut patches: HashMap<ObjectId, [Vec<ObjectId>; 2]> = HashMap::new();
            for (side, ids) in group.into_iter().enumerate() {
                let pair_map = if side == small {
                    &small_pairs
                } else {
                    &large_pairs
                };
                for id in ids {
                    if let Some(&pair) = pair_map.get(&id)
                        && let Some(&signature) = self.ids.get(&pair)
                    {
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
    /// other, so workers share a long list via forked pack readers.
    fn outlines(
        &mut self,
        commits: &[Compared],
        want_rep: bool,
    ) -> Result<Vec<CommitOutline>, Error> {
        let match_empty = self.match_empty;
        let list = |trees: &mut TreeChanges, commits: &[Compared]| {
            let outline = |&(id, pair): &Compared| {
                let found = outline_with_rep(trees, pair, match_empty, want_rep).transpose()?;
                Some(found.map(|(hash, rep)| (id, hash, rep)))
            };
            commits.iter().filter_map(outline).collect::<Result<_, _>>()
        };
        let workers = std::thread::available_parallelism()
            .map_or(1, |count| count.get().min(8))
            .min(commits.len() / COMMITS_PER_WORKER);
        if workers < 2 {
            return list(&mut self.trees, commits);
        }
        #[cfg(unix)]
        {
            self.trees.objects.expect_long_walk();
            self.trees
                .objects
                .prepare_parallel_reads(commits.len().saturating_mul(4));
        }
        let mut all: Vec<Result<(Vec<_>, crate::store::HotpathCounters), Error>> = Vec::new();
        let io = crate::fsx::current_io_scope();
        let (repo, list) = (self.repo, &list);
        let mut worker_readers: Vec<Option<crate::inspection::InspectionObjects>> =
            Vec::with_capacity(workers - 1);
        for _ in 1..workers {
            #[cfg(unix)]
            let forked = self.trees.objects.history_reader();
            #[cfg(not(unix))]
            let forked = None;
            worker_readers.push(forked);
        }
        std::thread::scope(|scope| -> Result<(), Error> {
            let mut chunks = commits.chunks(commits.len().div_ceil(workers));
            let first = chunks.next().unwrap_or_default();
            let mut tasks = Vec::new();
            for (chunk, forked) in chunks.zip(worker_readers) {
                let io = io.clone();
                let work = move || {
                    let _guard = crate::fsx::enter_io_scope(io);
                    let mut trees = match forked {
                        Some(reader) => TreeChanges::with_reader(reader),
                        None => TreeChanges::new(repo)?,
                    };
                    let rows = list(&mut trees, chunk)?;
                    Ok::<_, Error>((rows, crate::store::hotpath_counters()))
                };
                tasks.push(std::thread::Builder::new().spawn_scoped(scope, work)?);
            }
            all.push(list(&mut self.trees, first).map(|rows| (rows, Default::default())));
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
            let (mut rows, work) = part?;
            crate::store::add_scan_work(&work);
            crate::store::count_work(|total| {
                total.pack_catalog_opens += work.pack_catalog_opens;
            });
            result.append(&mut rows);
        }
        Ok(result)
    }

    fn populate_signatures(&mut self, pairs: &[TreePair]) -> Result<(), Error> {
        let workers = std::thread::available_parallelism()
            .map_or(1, |count| count.get().min(8))
            .min(pairs.len() / 8);
        if workers < 2 {
            for &pair in pairs {
                let (sig, _bytes) = Self::compute_signature(&mut self.trees, pair)?;
                #[cfg(test)]
                {
                    self.bytes += _bytes;
                }
                self.ids.insert(pair, sig);
            }
            return Ok(());
        }
        #[cfg(unix)]
        {
            self.trees.objects.expect_long_walk();
            self.trees
                .objects
                .prepare_parallel_reads(pairs.len().saturating_mul(4));
        }
        let io = crate::fsx::current_io_scope();
        let repo = self.repo;
        let mut worker_readers: Vec<Option<crate::inspection::InspectionObjects>> =
            Vec::with_capacity(workers - 1);
        for _ in 1..workers {
            #[cfg(unix)]
            let forked = self.trees.objects.history_reader();
            #[cfg(not(unix))]
            let forked = None;
            worker_readers.push(forked);
        }
        let mut all: Vec<Result<(Vec<ComputedSig>, crate::store::HotpathCounters), Error>> =
            Vec::new();
        std::thread::scope(|scope| -> Result<(), Error> {
            let mut chunks = pairs.chunks(pairs.len().div_ceil(workers));
            let first = chunks.next().unwrap_or_default();
            let mut tasks = Vec::new();
            for (chunk, forked) in chunks.zip(worker_readers) {
                let io = io.clone();
                let work = move || {
                    let _guard = crate::fsx::enter_io_scope(io);
                    let mut trees = match forked {
                        Some(reader) => TreeChanges::with_reader(reader),
                        None => TreeChanges::new(repo)?,
                    };
                    let mut out = Vec::with_capacity(chunk.len());
                    for &pair in chunk {
                        let (sig, bytes) = Self::compute_signature(&mut trees, pair)?;
                        out.push((pair, sig, bytes));
                    }
                    Ok::<_, Error>((out, crate::store::hotpath_counters()))
                };
                tasks.push(std::thread::Builder::new().spawn_scoped(scope, work)?);
            }
            let mut first_out = Vec::with_capacity(first.len());
            for &pair in first {
                let (sig, bytes) = Self::compute_signature(&mut self.trees, pair)?;
                first_out.push((pair, sig, bytes));
            }
            all.push(Ok((first_out, Default::default())));
            for task in tasks {
                all.push(
                    task.join()
                        .map_err(|_| store_corrupt("cherry worker failed"))?,
                );
            }
            Ok(())
        })?;
        for part in all {
            let (rows, work) = part?;
            crate::store::add_scan_work(&work);
            crate::store::count_work(|total| {
                total.pack_catalog_opens += work.pack_catalog_opens;
            });
            for (pair, sig, _bytes) in rows {
                #[cfg(test)]
                {
                    self.bytes += _bytes;
                }
                self.ids.insert(pair, sig);
            }
        }
        Ok(())
    }

    fn compute_signature(
        trees: &mut TreeChanges,
        (old, tree): TreePair,
    ) -> Result<(ObjectId, usize), Error> {
        let mut total_bytes = 0usize;
        if old == Some(tree) {
            let signature = hash_chunks(tree.kind(), &[])?;
            return Ok((signature, 0));
        }
        let mut file_ids = Vec::new();
        for (path, row) in trees.between(old, tree, &[])? {
            let mut patch = Vec::new();
            let mut version = |entry| diff_blob(&mut trees.objects, entry);
            let before = row.before.as_ref().map(&mut version).transpose()?;
            let after = row.after.as_ref().map(&mut version).transpose()?;
            let bytes = before.as_ref().map_or(0, |v| v.data.len())
                + after.as_ref().map_or(0, |v| v.data.len());
            total_bytes += bytes;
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
            patch_id::read(patch.as_slice(), tree.kind(), Mode::Stable, |entry| {
                file_ids.push(entry.patch);
                Ok(())
            })?;
        }
        file_ids.sort_unstable();
        // Commits that change nothing share one patch, as in C Git.
        let chunks = file_ids.iter().map(ObjectId::as_slice).collect::<Vec<_>>();
        let signature = hash_chunks(tree.kind(), &chunks)?;
        Ok((signature, total_bytes))
    }

    #[cfg(test)]
    fn signature(&mut self, walk: &mut QueryWalk, id: ObjectId) -> Result<Option<ObjectId>, Error> {
        let Some(pair) = Self::trees(walk, id)? else {
            return Ok(None);
        };
        if let Some(&signature) = self.ids.get(&pair) {
            return Ok(Some(signature));
        }
        let (signature, bytes) = Self::compute_signature(&mut self.trees, pair)?;
        self.bytes += bytes;
        self.ids.insert(pair, signature);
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
