//! First-parent changed paths in graph row order (gitformat-commit-graph).
//! Version 2 hashes raw path bytes as unsigned MurmurHash3 x86_32 input.
use rgit_kernel::{
    KernelError,
    commit_graph::Commit,
    oid::HashKind,
    tree::{self, TreeEntry, TreeMode},
};
use std::{
    cmp::Ordering,
    collections::{BTreeSet, HashMap},
    rc::Rc,
};

use crate::{
    Error, ObjectId, Repository,
    history_filter::TreeChanges,
    inspection::{next_tree_entry, validate_path},
    store::commit_graph::bloom_hashes,
    store::commit_graph::{BloomChunks, Graph, MAX_FILE},
};

const BITS: u32 = 10;
const HASHES: u32 = 7;
const MAX_PATHS: usize = 512;

pub(super) fn build(
    repo: &Repository,
    base: &Graph,
    commits: &[Commit],
    prior: Option<(&Graph, &[u8], &[u8])>,
) -> Result<BloomChunks, Error> {
    let mut index = Vec::with_capacity(commits.len() * 4);
    let mut data = Vec::new();
    for value in [2u32, HASHES, BITS] {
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
    // Group nearby commits to share parent trees and pack delta bases.
    // Each worker owns its read session. Only the byte allowance is shared.
    jobs.sort_unstable_by_key(|&(i, _, _)| commits[i].time);
    use std::sync::atomic::{AtomicUsize, Ordering::Relaxed};
    let workers = jobs.len().div_ceil(4096).clamp(1, 8);
    let budget = AtomicUsize::new(remaining);
    // Commit size varies widely. Keep nearby comparisons together while
    // distributing expensive stretches of history across workers.
    let next = AtomicUsize::new(0);
    let run = |trees: TreeChanges| {
        let mut walk = BloomWalk::new(trees);
        let mut result = Vec::new();
        while let Some(batch) = jobs.get(next.fetch_add(256, Relaxed)..) {
            for &(i, before, after) in batch.iter().take(256) {
                let mut filter = Vec::new();
                walk.append(&mut filter, before, after)?;
                budget
                    .try_update(Relaxed, Relaxed, |n| n.checked_sub(filter.len()))
                    .map_err(|_| crate::store::Error::Limit("commit-graph Bloom data"))?;
                result.push((i, filter));
            }
        }
        Ok::<_, Error>(result)
    };
    if workers == 1 {
        if !jobs.is_empty() {
            for (i, filter) in run(TreeChanges::new(repo)?)? {
                filters[i] = filter;
            }
        }
    } else {
        std::thread::scope(|scope| {
            let mut handles = Vec::new();
            for _ in 0..workers {
                let trees = TreeChanges::new(repo)?;
                handles.push(std::thread::Builder::new().spawn_scoped(scope, move || run(trees))?);
            }
            for handle in handles {
                let result = handle
                    .join()
                    .map_err(|_| crate::store::Error::Malformed("Bloom worker failed"))??;
                for (i, filter) in result {
                    filters[i] = filter;
                }
            }
            Ok::<_, Error>(())
        })?;
    }
    for filter in filters {
        data.extend_from_slice(&filter);
        index.extend_from_slice(&((data.len() - 12) as u32).to_be_bytes());
    }
    Ok(BloomChunks { index, data })
}

// Walk only the changed sides of the first-parent diff. Keep history
// queries' cumulative budgets separate from these independent comparisons.
struct BloomWalk {
    trees: TreeChanges,
    cache: HashMap<ObjectId, Rc<Vec<u8>>>,
    bytes: usize,
}

impl BloomWalk {
    fn new(trees: TreeChanges) -> Self {
        Self {
            trees,
            cache: HashMap::new(),
            bytes: 0,
        }
    }

    fn read(&mut self, id: Option<ObjectId>) -> Result<Rc<Vec<u8>>, Error> {
        let Some(id) = id else {
            return Ok(Rc::default());
        };
        if let Some(data) = self.cache.get(&id) {
            return Ok(data.clone());
        }
        let data = Rc::new(self.trees.read_tree(id)?);
        if self.cache.len() >= 16_384 || self.bytes + data.capacity() > 64 * 1024 * 1024 {
            self.cache.clear();
            self.bytes = 0;
        }
        self.bytes += data.capacity();
        self.cache.insert(id, data.clone());
        Ok(data)
    }

    fn append(
        &mut self,
        data: &mut Vec<u8>,
        before: Option<ObjectId>,
        after: ObjectId,
    ) -> Result<(), Error> {
        let hash = after.kind();
        let mut keys = BTreeSet::new();
        let mut pending = vec![(Vec::new(), before, Some(after))];
        let mut rows = 0;
        let mut path_bytes = 0usize;
        while let Some((prefix, before, after)) = pending.pop() {
            if before == after {
                continue;
            }
            let left = self.read(before)?;
            let right = self.read(after)?;
            let mut a = Cursor::new(&left, hash)?;
            let mut b = Cursor::new(&right, hash)?;
            while a.head.is_some() || b.head.is_some() {
                let order = match (&a.head, &b.head) {
                    (Some(x), Some(y)) => tree::compare(x, y),
                    (Some(_), None) => Ordering::Less,
                    _ => Ordering::Greater,
                };
                let old = a.head.filter(|_| order != Ordering::Greater);
                let new = b.head.filter(|_| order != Ordering::Less);
                rows += usize::from(old.is_some()) + usize::from(new.is_some());
                if rows > 16_000_000 {
                    return Err(Error::GraphLimit {
                        resource: "Bloom tree entries",
                        limit: 16_000_000,
                    });
                }
                if old != new {
                    let entry = old.or(new).ok_or(KernelError::Truncated)?;
                    // Charge copied prefixes as well as rows, including pending
                    // empty directories which may never produce a Bloom key.
                    path_bytes += prefix.len() + entry.name.len() + 1;
                    if path_bytes > 64 * 1024 * 1024 {
                        return Err(Error::GraphLimit {
                            resource: "Bloom path bytes",
                            limit: 64 * 1024 * 1024,
                        });
                    }
                    let mut path = [prefix.as_slice(), entry.name].concat();
                    validate_path(&path)?;
                    if entry.mode == TreeMode::Tree {
                        path.push(b'/');
                        pending.push((path, old.map(|e| e.oid.into()), new.map(|e| e.oid.into())));
                    } else {
                        loop {
                            let end = path.iter().rposition(|&byte| byte == b'/');
                            if keys.contains(&path) {
                                break;
                            }
                            if keys.len() == MAX_PATHS {
                                data.push(0xff);
                                return Ok(());
                            }
                            let parent = end.map(|i| path[..i].to_vec());
                            keys.insert(path);
                            let Some(next) = parent else { break };
                            path = next;
                        }
                    }
                }
                if old.is_some() {
                    a.advance(hash)?;
                }
                if new.is_some() {
                    b.advance(hash)?;
                }
            }
        }
        append_filter(data, keys);
        Ok(())
    }
}

// A file "a" and a directory "a/" can be separated by "a.txt" in
// Git order. Only retain prefixes for which the slash can still follow.
struct Cursor<'a> {
    rest: &'a [u8],
    head: Option<TreeEntry<'a>>,
    prefixes: Vec<&'a [u8]>,
}

impl<'a> Cursor<'a> {
    fn new(rest: &'a [u8], hash: HashKind) -> Result<Self, Error> {
        let mut cursor = Self {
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

fn append_filter(data: &mut Vec<u8>, keys: BTreeSet<Vec<u8>>) {
    let start = data.len();
    let len = (keys.len() * BITS as usize).div_ceil(8).max(1);
    data.resize(start + len, 0);
    for path in keys {
        let (mut hash, step) = bloom_hashes(&path);
        for _ in 0..HASHES {
            let bit = hash as usize % (len * 8);
            data[start + bit / 8] |= 1 << (bit % 8);
            hash = hash.wrapping_add(step);
        }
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
}
