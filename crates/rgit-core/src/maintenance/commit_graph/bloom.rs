//! First-parent changed paths in graph row order (gitformat-commit-graph).
//! Version 1 hashes path bytes with signed-byte sign-extension (Git default);
//! version 2 hashes raw path bytes as unsigned MurmurHash3 x86_32 input.
use rgit_kernel::{
    KernelError,
    commit_graph::Commit,
    oid::HashKind,
    tree::{self, TreeEntry, TreeMode},
};
use std::{cmp::Ordering, collections::HashMap, rc::Rc};

use crate::{
    Error, ObjectId, ObjectKind, Repository,
    inspection::{InspectionObjects, native_component_ok, next_tree_entry, validate_path},
    store::commit_graph::bloom_hashes,
    store::commit_graph::{BloomChunks, Graph, MAX_FILE},
};

const BITS: u32 = 10;
const HASHES: u32 = 7;
const MAX_PATHS: usize = 512;
const MAX_ROWS: usize = 16_000_000;
const MAX_PATH_BYTES: usize = 64 * 1024 * 1024;
const MAX_WORKERS: usize = 6;
/// Commits compared together, and the directories they may keep pending.
const MAX_BATCH: usize = 4096;
const MAX_DIRS: usize = 1 << 18;
/// Decoded versions of the current directory held by one reader.
const TREE_CACHE: usize = 32 * 1024 * 1024;

/// Hash `path` with the requested commit-graph Bloom filter version (1 or 2).
/// For pure-ASCII paths both versions agree identically, so v1 shares the fast
/// unsigned path unless a byte has its high bit set.
fn bloom_hashes_version(path: &[u8], version: u32) -> (u32, u32) {
    if version == 2 || path.is_ascii() {
        return bloom_hashes(path);
    }
    (murmur_v1(path, 0x293a_e76f), murmur_v1(path, 0x7e64_6e2c))
}

fn murmur_v1(path: &[u8], mut hash: u32) -> u32 {
    let mix = |k: u32| {
        k.wrapping_mul(0xcc9e_2d51)
            .rotate_left(15)
            .wrapping_mul(0x1b87_3593)
    };
    let (words, tail) = path.as_chunks::<4>();
    for &[b0, b1, b2, b3] in words {
        let word = (b0 as i8 as i32 as u32)
            | (b1 as i8 as i32 as u32).wrapping_shl(8)
            | (b2 as i8 as i32 as u32).wrapping_shl(16)
            | (b3 as i8 as i32 as u32).wrapping_shl(24);
        hash ^= mix(word);
        hash = hash
            .rotate_left(13)
            .wrapping_mul(5)
            .wrapping_add(0xe654_6b64);
    }
    let mut last = 0u32;
    for &byte in tail.iter().rev() {
        last = last.wrapping_shl(8) ^ (byte as i8 as i32 as u32);
    }
    hash ^= mix(last) ^ path.len() as u32;
    hash = (hash ^ (hash >> 16)).wrapping_mul(0x85eb_ca6b);
    hash = (hash ^ (hash >> 13)).wrapping_mul(0xc2b2_ae35);
    hash ^ (hash >> 16)
}

pub(super) fn build(
    repo: &Repository,
    base: &Graph,
    commits: &[Commit],
    prior: Option<(&Graph, &[u8], &[u8])>,
    version: u32,
) -> Result<BloomChunks, Error> {
    let mut index = Vec::with_capacity(commits.len() * 4);
    let mut data = Vec::new();
    for value in [version, HASHES, BITS] {
        data.extend_from_slice(&value.to_be_bytes());
    }
    let prior = prior.filter(|(_, _, bytes)| bytes.starts_with(&data));
    let mut filters = vec![Vec::new(); commits.len()];
    let mut jobs = Vec::new();
    let mut remaining = MAX_FILE - data.len();
    for (i, commit) in commits.iter().enumerate() {
        // decode_layer validated the offsets and settings. Empty ranges
        // mean "not computed", and must not be copied as negative filters.
        if let Some((graph, offsets, bytes)) = prior
            && let Some(row) = graph.position(commit.id)
            && graph.commits[row] == *commit
        {
            let end = |i: usize| u32::from_be_bytes(offsets.as_chunks::<4>().0[i]) as usize;
            let start = if row == 0 { 0 } else { end(row - 1) };
            let stop = end(row);
            if stop > start && stop - start <= remaining {
                filters[i].extend_from_slice(&bytes[12 + start..12 + stop]);
                remaining -= stop - start;
                continue;
            }
        }
        crate::store::count_work(|work| work.bloom_diffs += 1);
        let before = commit
            .parents
            .first()
            .map(|parent| {
                commits
                    .binary_search_by_key(parent, |row| row.id)
                    .ok()
                    .map(|i| &commits[i])
                    .or_else(|| base.position(*parent).map(|i| &base.commits[i]))
                    .map(|row| row.tree.into())
                    .ok_or(crate::store::Error::Malformed(
                        "missing first parent in graph",
                    ))
            })
            .transpose()?;
        jobs.push((i, before, ObjectId::from(commit.tree)));
    }
    // Packs usually store a directory's newest version whole and derive the
    // older ones from it. Visit commits in that order, a batch at a time.
    jobs.sort_unstable_by_key(|&(i, _, _)| std::cmp::Reverse(commits[i].time));
    use std::sync::atomic::{AtomicUsize, Ordering::Relaxed};
    let budget = AtomicUsize::new(remaining);
    let run = |walk: &mut BloomWalk, batch: &[Pair], result: &mut Vec<(usize, Vec<u8>)>| {
        walk.batch(batch, version, &mut |i, filter| {
            budget
                .try_update(Relaxed, Relaxed, |n| n.checked_sub(filter.len()))
                .map_err(|_| crate::store::Error::Limit("commit-graph Bloom data"))?;
            result.push((i, filter));
            Ok(())
        })
    };
    if !jobs.is_empty() {
        let mut walk = BloomWalk::new(InspectionObjects::new(repo, &repo.common_anchor()?)?);
        // Warm the shared pack index before other readers borrow it.
        let (first, rest) = jobs.split_at(jobs.len().min(256));
        let workers = std::thread::available_parallelism().map_or(1, usize::from);
        let workers = workers
            .min(rest.len().div_ceil(2 * MAX_BATCH))
            .min(MAX_WORKERS);
        if !rest.is_empty() {
            walk.objects.expect_long_walk();
        }
        let mut done = Vec::with_capacity(first.len());
        run(&mut walk, first, &mut done)?;
        // Larger batches share more of each directory's history. Leave
        // enough of them to balance commits of uneven size.
        let size = rest.len().div_ceil(workers.max(1) * 4).clamp(1, MAX_BATCH);
        let next = AtomicUsize::new(0);
        let drain = |mut walk: BloomWalk| {
            let mut result = Vec::new();
            while let Some(batch) = rest.chunks(size).nth(next.fetch_add(1, Relaxed)) {
                run(&mut walk, batch, &mut result)?;
            }
            Ok::<_, Error>(result)
        };
        std::thread::scope(|scope| {
            let mut handles = Vec::new();
            for _ in 1..workers {
                let objects = walk.reader(repo)?;
                let drain = &drain;
                let worker = move || drain(BloomWalk::new(objects));
                handles.push(std::thread::Builder::new().spawn_scoped(scope, worker)?);
            }
            done.extend(drain(walk)?);
            for handle in handles {
                let result = handle
                    .join()
                    .map_err(|_| crate::store::Error::Malformed("Bloom worker failed"))??;
                done.extend(result);
            }
            Ok::<_, Error>(())
        })?;
        for (i, filter) in done {
            filters[i] = filter;
        }
    }
    for filter in filters {
        data.extend_from_slice(&filter);
        index.extend_from_slice(&((data.len() - 12) as u32).to_be_bytes());
    }
    Ok(BloomChunks { index, data })
}

/// A checked tree with the byte offset of each row, then its length.
#[derive(Default)]
struct Tree {
    data: Vec<u8>,
    starts: Vec<u32>,
}

impl Tree {
    /// Nearby versions of a directory differ in a few rows. Parse only the
    /// rows which are not byte-identical to those of the checked tree `like`.
    fn parse(data: Vec<u8>, like: &Self, hash: HashKind) -> Result<Self, Error> {
        if data.len() > u32::MAX as usize {
            return Err(crate::store::Error::Limit("tree size").into());
        }
        if let Some(starts) = like.starts_in(&data, hash) {
            return Ok(Self { data, starts });
        }
        let mut starts = Vec::new();
        let mut cursor = Cursor::new(&data, hash)?;
        while cursor.head.is_some() {
            starts.push(cursor.start as u32);
            cursor.advance(hash)?;
        }
        starts.push(data.len() as u32);
        Ok(Self { data, starts })
    }

    fn rows(&self) -> usize {
        self.starts.len().saturating_sub(1)
    }

    /// The bytes from row `i` onward.
    fn tail(&self, i: usize) -> &[u8] {
        let start = self
            .starts
            .get(i)
            .map_or(self.data.len(), |&at| at as usize);
        &self.data[start..]
    }

    fn row(&self, i: usize, hash: HashKind) -> Result<Option<TreeEntry<'_>>, Error> {
        if i >= self.rows() {
            return Ok(None);
        }
        next_tree_entry(&mut self.tail(i), hash).map(Some)
    }

    /// The end of the run of whole rows from `i` which `other` starts with.
    fn shared(&self, i: usize, other: &[u8]) -> usize {
        if i >= self.rows() {
            return i;
        }
        let end = self.starts[i] as usize + common_prefix(self.tail(i), other);
        // Edits are often adjacent, so look at the next row before searching.
        if self.starts[i + 1] as usize > end {
            return i;
        }
        i + self.starts[i + 1..].partition_point(|&start| start as usize <= end)
    }

    /// Row offsets of `data`, or `None` unless its validity follows from
    /// this tree and from checking each new row against its neighbors.
    fn starts_in(&self, data: &[u8], hash: HashKind) -> Option<Vec<u32>> {
        if self.starts.is_empty() {
            return None;
        }
        let mut starts = Vec::with_capacity(self.starts.len() + 8);
        let (mut i, mut at) = (0, 0);
        let mut inserted = false;
        loop {
            let run = self.shared(i, &data[at..]);
            if run > i {
                if inserted && !self.follows(&starts, data, self.row(i, hash).ok()??, hash) {
                    return None;
                }
                inserted = false;
                let from = self.starts[i];
                starts.extend(self.starts[i..run].iter().map(|s| s - from + at as u32));
                at += (self.starts[run] - from) as usize;
                i = run;
            }
            if at == data.len() {
                break;
            }
            let mut rest = &data[at..];
            let new = next_tree_entry(&mut rest, hash).ok()?;
            let order = match self.row(i, hash).ok()? {
                Some(old) => tree::compare(&old, &new),
                None => Ordering::Greater,
            };
            // Removing a row leaves its neighbors in order.
            if order == Ordering::Less {
                i += 1;
                continue;
            }
            // Replacing one in place keeps its name and position.
            let added = order == Ordering::Greater;
            if (added || inserted) && !self.follows(&starts, data, new, hash) {
                return None;
            }
            inserted = added;
            i += usize::from(!added);
            starts.push(at as u32);
            at = data.len() - rest.len();
        }
        starts.push(at as u32);
        Some(starts)
    }

    /// Whether `next` can follow the last row found so far. A file and a
    /// directory of one name can be apart, but only with names extending
    /// theirs in between. Leave such neighbors to the full check.
    fn follows(&self, starts: &[u32], data: &[u8], next: TreeEntry<'_>, hash: HashKind) -> bool {
        let Some(&at) = starts.last() else {
            return true;
        };
        next_tree_entry(&mut &data[at as usize..], hash).is_ok_and(|prev| {
            tree::compare(&prev, &next).is_lt()
                && prev.name != next.name
                && !follows_file(next.name, prev.name)
                && !follows_file(prev.name, next.name)
        })
    }

    fn bytes(&self) -> usize {
        self.data.capacity() + self.starts.capacity() * size_of::<u32>() + size_of::<Self>()
    }
}

fn common_prefix(a: &[u8], b: &[u8]) -> usize {
    const WIDTH: usize = 64;
    let (left, right) = (a.as_chunks::<WIDTH>().0, b.as_chunks::<WIDTH>().0);
    let at = WIDTH * left.iter().zip(right).take_while(|(x, y)| x == y).count();
    let rest = a[at..].iter().zip(&b[at..]);
    at + rest.take_while(|(x, y)| x == y).count()
}

/// A graph row and its first-parent and own trees.
type Pair = (usize, Option<ObjectId>, ObjectId);

/// One commit's version of the directory being compared, and that version's
/// place in `Batch::dirs`.
struct Job {
    commit: u32,
    dir: u32,
    before: Option<ObjectId>,
    after: Option<ObjectId>,
}

/// A changed directory is a key only once a changed file is found below it.
struct Dir {
    parent: u32,
    key: (u32, u32),
    counted: bool,
}

/// Distinct changed paths of one commit, and its share of the limits.
#[derive(Default)]
struct Keys {
    hashes: Vec<(u32, u32)>,
    truncated: bool,
    rows: usize,
    path_bytes: usize,
}

impl Keys {
    fn insert(&mut self, key: (u32, u32)) {
        if self.hashes.len() == MAX_PATHS {
            self.hashes = Vec::new();
            self.truncated = true;
        } else if !self.truncated {
            self.hashes.push(key);
        }
    }

    fn charge(&mut self, path: usize) -> Result<(), Error> {
        self.path_bytes += path + 1;
        if self.path_bytes > MAX_PATH_BYTES {
            return Err(Error::GraphLimit {
                resource: "Bloom path bytes",
                limit: MAX_PATH_BYTES,
            });
        }
        Ok(())
    }
}

#[derive(Default)]
struct Batch {
    keys: Vec<Keys>,
    dirs: Vec<Dir>,
}

impl Batch {
    /// Count a changed file, then every directory above it not yet counted.
    fn found(&mut self, commit: u32, key: (u32, u32), dir: u32) {
        let keys = &mut self.keys[commit as usize];
        keys.insert(key);
        let mut at = &mut self.dirs[dir as usize];
        while !at.counted {
            at.counted = true;
            keys.insert(at.key);
            let parent = at.parent;
            at = &mut self.dirs[parent as usize];
        }
    }
}

// Walk only the changed sides of the first-parent diffs. All commits of a
// batch compare one directory before any moves on to the next, so versions
// of the same path meet in the bounded tree and delta base caches. Keep
// history queries' cumulative budgets separate from these comparisons.
struct BloomWalk {
    objects: InspectionObjects,
    // Two generations: a full recent one replaces the older.
    recent: HashMap<ObjectId, Rc<Tree>>,
    older: HashMap<ObjectId, Rc<Tree>>,
    bytes: usize,
}

impl BloomWalk {
    fn new(objects: InspectionObjects) -> Self {
        Self {
            objects,
            recent: HashMap::new(),
            older: HashMap::new(),
            bytes: 0,
        }
    }

    /// Another reader over the same packs, sharing their open indexes.
    fn reader(&self, repo: &Repository) -> Result<InspectionObjects, Error> {
        #[cfg(unix)]
        if let Some(reader) = self.objects.history_reader() {
            return Ok(reader);
        }
        InspectionObjects::new(repo, &repo.common_anchor()?)
    }

    fn cached(&mut self, id: ObjectId) -> Option<Rc<Tree>> {
        if let Some(tree) = self.recent.get(&id) {
            return Some(tree.clone());
        }
        let tree = self.older.remove(&id)?;
        self.retain(id, &tree);
        Some(tree)
    }

    fn retain(&mut self, id: ObjectId, tree: &Rc<Tree>) {
        let bytes = tree.bytes();
        if self.bytes + bytes > TREE_CACHE / 2 {
            self.older = std::mem::take(&mut self.recent);
            self.bytes = 0;
        }
        self.bytes += bytes;
        self.recent.insert(id, tree.clone());
    }

    fn read(&mut self, id: ObjectId, like: &Tree) -> Result<Rc<Tree>, Error> {
        if let Some(tree) = self.cached(id) {
            return Ok(tree);
        }
        let (kind, data) = self.objects.read(id)?;
        if kind != ObjectKind::Tree {
            return Err(Error::UnexpectedKind {
                expected: ObjectKind::Tree,
                actual: kind,
            });
        }
        let tree = Rc::new(Tree::parse(data, like, id.kind())?);
        self.retain(id, &tree);
        Ok(tree)
    }

    /// Read both sides, checking a new one against whichever is at hand.
    fn pair(&mut self, job: &Job, last: &Tree) -> Result<(Rc<Tree>, Rc<Tree>), Error> {
        let Some(after) = job.after else {
            let before = job.before.map(|id| self.read(id, last)).transpose()?;
            return Ok((before.unwrap_or_default(), Rc::default()));
        };
        let left = job.before.and_then(|id| self.cached(id));
        let right = self.read(after, left.as_deref().unwrap_or(last))?;
        let left = match (left, job.before) {
            (Some(left), _) => left,
            (None, Some(before)) => self.read(before, &right)?,
            (None, None) => Rc::default(),
        };
        Ok((left, right))
    }

    fn batch(
        &mut self,
        pairs: &[Pair],
        version: u32,
        emit: &mut impl FnMut(usize, Vec<u8>) -> Result<(), Error>,
    ) -> Result<(), Error> {
        let Some(keys) = self.compare(pairs, version)? else {
            // Unusually wide commits. Keep fewer of them pending at once.
            let (left, right) = pairs.split_at(pairs.len() / 2);
            self.batch(left, version, emit)?;
            return self.batch(right, version, emit);
        };
        for (&(row, _, _), keys) in pairs.iter().zip(keys) {
            emit(row, keys.filter())?;
        }
        Ok(())
    }

    /// Changed paths of each commit, or `None` if several commits together
    /// have too many directories to hold.
    fn compare(&mut self, pairs: &[Pair], version: u32) -> Result<Option<Vec<Keys>>, Error> {
        let mut batch = Batch::default();
        batch.keys.resize_with(pairs.len(), Keys::default);
        batch.dirs.push(Dir {
            parent: 0,
            key: (0, 0),
            counted: true,
        });
        let roots = pairs
            .iter()
            .enumerate()
            .map(|(i, &(_, before, after))| Job {
                commit: i as u32,
                dir: 0,
                before,
                after: Some(after),
            });
        let mut groups = vec![(Vec::new(), roots.collect::<Vec<_>>())];
        while let Some((mut path, jobs)) = groups.pop() {
            let mut below = HashMap::<Vec<u8>, Vec<Job>>::new();
            let mut last = Rc::<Tree>::default();
            for job in jobs {
                if job.before == job.after || batch.keys[job.commit as usize].truncated {
                    continue;
                }
                let (left, right) = self.pair(&job, &last)?;
                batch.directory(&mut path, &job, &left, &right, version, &mut below)?;
                if batch.dirs.len() > MAX_DIRS && pairs.len() > 1 {
                    return Ok(None);
                }
                last = if job.before.is_some() { left } else { right };
            }
            self.recent.clear();
            self.older.clear();
            self.bytes = 0;
            groups.extend(below.into_iter().map(|(name, jobs)| {
                let path = [path.as_slice(), &name, b"/"].concat();
                (path, jobs)
            }));
        }
        Ok(Some(batch.keys))
    }
}

impl Batch {
    /// Record the changed files of one directory and queue its changed
    /// subdirectories. `path` ends with a slash and is restored on return.
    fn directory(
        &mut self,
        path: &mut Vec<u8>,
        job: &Job,
        left: &Tree,
        right: &Tree,
        version: u32,
        below: &mut HashMap<Vec<u8>, Vec<Job>>,
    ) -> Result<(), Error> {
        let hash = job
            .before
            .or(job.after)
            .map_or(HashKind::Sha1, |id| id.kind());
        let prefix = path.len();
        let (mut i, mut j) = (0, 0);
        let mut files = Vec::new();
        let mut replaced = Vec::new();
        loop {
            let run = left.shared(i, right.tail(j)) - i;
            (i, j) = (i + run, j + run);
            let (old, new) = (left.row(i, hash)?, right.row(j, hash)?);
            let order = match (&old, &new) {
                (Some(x), Some(y)) => tree::compare(x, y),
                (Some(_), None) => Ordering::Less,
                (None, Some(_)) => Ordering::Greater,
                (None, None) => break,
            };
            let old = old.filter(|_| order != Ordering::Greater);
            let new = new.filter(|_| order != Ordering::Less);
            let keys = &mut self.keys[job.commit as usize];
            keys.rows += usize::from(old.is_some()) + usize::from(new.is_some());
            if keys.rows > MAX_ROWS {
                return Err(Error::GraphLimit {
                    resource: "Bloom tree entries",
                    limit: MAX_ROWS,
                });
            }
            i += usize::from(old.is_some());
            j += usize::from(new.is_some());
            // Rows written with different permission bits can still agree.
            if old == new {
                continue;
            }
            let entry = old.or(new).ok_or(KernelError::Truncated)?;
            // Charge copied prefixes as well as rows, including pending
            // empty directories which may never produce a Bloom key.
            keys.charge(prefix + entry.name.len())?;
            path.extend_from_slice(entry.name);
            // The components above were checked with their own rows.
            if !native_component_ok(entry.name) {
                validate_path(path)?;
            }
            let key = bloom_hashes_version(path, version);
            path.truncate(prefix);
            if entry.mode == TreeMode::Tree {
                let dir = u32::try_from(self.dirs.len())
                    .map_err(|_| crate::store::Error::Limit("commit-graph Bloom data"))?;
                self.dirs.push(Dir {
                    parent: job.dir,
                    key,
                    counted: false,
                });
                if old.is_none() || new.is_none() {
                    replaced.push((entry.name, dir));
                }
                let job = Job {
                    commit: job.commit,
                    dir,
                    before: old.map(|e| e.oid.into()),
                    after: new.map(|e| e.oid.into()),
                };
                match below.get_mut(entry.name) {
                    Some(jobs) => jobs.push(job),
                    None => {
                        below.insert(entry.name.to_vec(), vec![job]);
                    }
                }
            } else {
                files.push(entry.name);
                self.found(job.commit, key, job.dir);
                if self.keys[job.commit as usize].truncated {
                    return Ok(());
                }
            }
        }
        // A file replaced by a directory, or the reverse, is a single path.
        for (name, dir) in replaced {
            if files.binary_search(&name).is_ok() {
                self.dirs[dir as usize].counted = true;
            }
        }
        Ok(())
    }
}

// A file "a" and a directory "a/" can be separated by "a.txt" in
// Git order. Only retain prefixes for which the slash can still follow.
struct Cursor<'a> {
    len: usize,
    start: usize,
    rest: &'a [u8],
    head: Option<TreeEntry<'a>>,
    prefixes: Vec<&'a [u8]>,
}

impl<'a> Cursor<'a> {
    fn new(rest: &'a [u8], hash: HashKind) -> Result<Self, Error> {
        let mut cursor = Self {
            len: rest.len(),
            start: 0,
            rest,
            head: None,
            prefixes: Vec::new(),
        };
        cursor.advance(hash)?;
        Ok(cursor)
    }

    fn advance(&mut self, hash: HashKind) -> Result<(), Error> {
        if self.rest.is_empty() {
            self.head = None;
            return Ok(());
        }
        self.start = self.len - self.rest.len();
        let next = next_tree_entry(&mut self.rest, hash)?;
        if let Some(prev) = self.head {
            if !tree::compare(&prev, &next).is_lt() || prev.name == next.name {
                return Err(KernelError::InvalidTreeOrder.into());
            }
            if prev.mode != TreeMode::Tree && follows_file(next.name, prev.name) {
                self.prefixes.push(prev.name);
            }
            while let Some(&name) = self.prefixes.last() {
                if name == next.name {
                    return Err(KernelError::InvalidTreeOrder.into());
                }
                if follows_file(next.name, name) {
                    break;
                }
                self.prefixes.pop();
            }
        }
        self.head = Some(next);
        Ok(())
    }
}

fn follows_file(next: &[u8], file: &[u8]) -> bool {
    next.get(file.len()).is_some_and(|&b| b < b'/') && next.starts_with(file)
}

impl Keys {
    fn filter(self) -> Vec<u8> {
        if self.truncated {
            return vec![0xff];
        }
        let len = (self.hashes.len() * BITS as usize).div_ceil(8).max(1);
        let mut data = vec![0; len];
        for (mut hash, step) in self.hashes {
            for _ in 0..HASHES {
                let bit = hash as usize % (len * 8);
                data[bit / 8] |= 1 << (bit % 8);
                hash = hash.wrapping_add(step);
            }
        }
        data
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cursor_rejects_truncated_unsorted_and_duplicate_tree_entries() {
        for hash in [HashKind::Sha1, HashKind::Sha256] {
            let entry = |mode: &str, name: &str| {
                let mut raw = format!("{mode} {name}\0").into_bytes();
                raw.extend(vec![1; hash.byte_len()]);
                raw
            };
            let file = entry("100644", "a");
            let sibling = entry("100644", "a.txt");
            let directory = entry("40000", "a");
            let walk = |bytes: &[u8]| -> Result<(), Error> {
                let mut cursor = Cursor::new(bytes, hash)?;
                while cursor.head.is_some() {
                    cursor.advance(hash)?;
                }
                Ok(())
            };
            assert!(walk(&[sibling.clone(), directory.clone()].concat()).is_ok());
            assert!(walk(&file[..file.len() - 1]).is_err());
            assert!(walk(&[directory.clone(), sibling.clone()].concat()).is_err());
            assert!(walk(&[file.clone(), file.clone()].concat()).is_err());
            assert!(walk(&[file, sibling, directory].concat()).is_err());
            assert!(walk(&entry("100644", "bad/path")).is_err());
        }
    }

    /// Edits of a checked tree, some of which break its order, must be judged
    /// as if nothing were known about it.
    #[test]
    fn trees_checked_against_a_neighbor_match_a_full_check() -> Result<(), Error> {
        const NAMES: &[&str] = &[
            "a", "a-", "a-b", "a.", "a.b", "a.txt", "a0", "aa", "b", "b.c", "c",
        ];
        let runs = std::env::var("RGIT_MBT_RUNS")
            .ok()
            .and_then(|n| n.parse().ok())
            .unwrap_or(20_000);
        let mut state = 1u64;
        let mut below = |limit: usize| {
            state = state.wrapping_add(0x9e37_79b9_7f4a_7c15);
            let mut value = (state ^ (state >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
            value = (value ^ (value >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
            ((value ^ (value >> 31)) % limit as u64) as usize
        };
        let (mut accepted, mut rejected) = (0, 0);
        for run in 0..runs {
            let hash = [HashKind::Sha1, HashKind::Sha256][run % 2];
            let mut row = |name: usize| {
                let mode = ["100644", "100664", "40000"][below(3)];
                let mut raw = format!("{mode} {}\0", NAMES[name]).into_bytes();
                raw.extend(vec![below(3) as u8 + 1; hash.byte_len()]);
                raw
            };
            // Keep whichever rows leave a valid tree.
            let mut rows = Vec::<Vec<u8>>::new();
            for name in 0..NAMES.len() {
                let next = row(name);
                let order = |raw: &Vec<u8>| Tree::parse(raw.clone(), &Tree::default(), hash);
                let at = (0..=rows.len()).rev().find(|&at| {
                    let mut trial = rows.clone();
                    trial.insert(at, next.clone());
                    order(&trial.concat()).is_ok()
                });
                if let Some(at) = at {
                    rows.insert(at, next);
                }
            }
            let mut like = rows;
            for _ in 0..below(4) {
                like.remove(below(like.len()));
            }
            let mut edited = like.clone();
            for _ in 0..below(4) {
                let at = below(edited.len() + 1);
                match below(5) {
                    // Point a row at another object, keeping its position.
                    4 if at < edited.len() => {
                        if let Some(byte) = edited[at].last_mut() {
                            *byte ^= 8;
                        }
                    }
                    0 if at < edited.len() => {
                        edited.remove(at);
                    }
                    1 if at < edited.len() => {
                        let other = below(edited.len());
                        edited.swap(at, other);
                    }
                    _ => {
                        let name = below(NAMES.len());
                        let mode = ["100644", "40000"][below(2)];
                        let mut raw = format!("{mode} {}\0", NAMES[name]).into_bytes();
                        raw.extend(vec![7; hash.byte_len()]);
                        edited.insert(at, raw);
                    }
                }
            }
            let mut data = edited.concat();
            if below(16) == 0 {
                data.truncate(below(data.len() + 1));
            }
            let like = Tree::parse(like.concat(), &Tree::default(), hash)?;
            let full = Tree::parse(data.clone(), &Tree::default(), hash);
            let near = Tree::parse(data.clone(), &like, hash);
            assert_eq!(near.is_ok(), full.is_ok(), "run {run}: {data:?}");
            match (near, full) {
                (Ok(near), Ok(full)) if !data.is_empty() => {
                    assert_eq!(near.starts, full.starts, "run {run}");
                    accepted += 1;
                }
                (Err(_), _) => rejected += 1,
                _ => {}
            }
        }
        assert!(runs < 100 || (accepted > runs / 5 && rejected > runs / 50));
        Ok(())
    }
}
