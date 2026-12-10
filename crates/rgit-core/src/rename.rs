//! Pair additions and deletions with deterministic, bounded content matching.
use std::collections::{BTreeMap, BTreeSet, VecDeque};

use crate::{Error, IndexEntry, ObjectId};

const SEEDS: usize = 32;
const POSTINGS: usize = 8;
const CANDIDATES: usize = 16;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Rename {
    pub from: Vec<u8>,
    pub score: u8,
}

struct Signature {
    chunks: BTreeMap<u64, usize>,
    size: usize,
}

impl Signature {
    fn new(mut bytes: &[u8]) -> Self {
        let size = bytes.len();
        let mut chunks = BTreeMap::new();
        while !bytes.is_empty() {
            let limit = bytes.len().min(64);
            let end = bytes[..limit]
                .iter()
                .position(|&byte| byte == b'\n')
                .map_or(limit, |offset| offset + 1);
            let (chunk, rest) = bytes.split_at(end);
            // Deterministic FNV-1a fingerprint of a short content span.
            let key = chunk.iter().fold(0xcbf29ce484222325_u64, |hash, byte| {
                (hash ^ u64::from(*byte)).wrapping_mul(0x100000001b3)
            });
            *chunks.entry(key).or_default() += chunk.len();
            bytes = rest;
        }
        Self { chunks, size }
    }

    fn seeds(&self) -> impl Iterator<Item = &u64> {
        self.chunks.keys().take(SEEDS)
    }

    fn common_bytes(&self, other: &Self) -> usize {
        let (smaller, larger) = if self.chunks.len() <= other.chunks.len() {
            (&self.chunks, &other.chunks)
        } else {
            (&other.chunks, &self.chunks)
        };
        smaller
            .iter()
            .map(|(key, bytes)| (*bytes).min(larger.get(key).copied().unwrap_or_default()))
            .sum()
    }

    fn similarity(&self, other: &Self) -> u8 {
        let size = self.size.max(other.size);
        (100 * self.common_bytes(other) as u128 / size.max(1) as u128) as u8
    }
}

fn basename(path: &[u8]) -> &[u8] {
    path.rsplit(|&byte| byte == b'/').next().unwrap_or(path)
}

fn file_type(entry: &IndexEntry) -> u32 {
    entry.mode & 0o170000
}

pub(crate) fn detect(
    removed: &[&IndexEntry],
    added: &[&IndexEntry],
    threshold: u8,
    read_blob: impl FnMut(&IndexEntry) -> Result<Vec<u8>, Error>,
) -> Result<BTreeMap<Vec<u8>, Rename>, Error> {
    Ok(detect_with_work(removed, added, threshold, false, read_blob)?.0)
}

pub(crate) fn copies(
    sources: &[&IndexEntry],
    added: &[&IndexEntry],
    threshold: u8,
    read_blob: impl FnMut(&IndexEntry) -> Result<Vec<u8>, Error>,
) -> Result<BTreeMap<Vec<u8>, Rename>, Error> {
    Ok(detect_with_work(sources, added, threshold, true, read_blob)?.0)
}

pub(crate) fn rewrite_scores(old: &[u8], new: &[u8]) -> Option<(u8, u8)> {
    if old.is_empty() || new.len() < 400 {
        return None;
    }
    let old = Signature::new(old);
    let new = Signature::new(new);
    let common = old.common_bytes(&new);
    let deleted = old.size - common;
    let changed = deleted.saturating_add(new.size - common);
    let score = |value, total| (100 * value as u128 / total as u128).min(100) as u8;
    Some((
        score(changed, old.size.max(new.size)),
        score(deleted, old.size),
    ))
}

fn detect_with_work(
    removed: &[&IndexEntry],
    added: &[&IndexEntry],
    threshold: u8,
    reusable: bool,
    mut read_blob: impl FnMut(&IndexEntry) -> Result<Vec<u8>, Error>,
) -> Result<(BTreeMap<Vec<u8>, Rename>, usize), Error> {
    let mut exact: BTreeMap<(ObjectId, u32), VecDeque<usize>> = BTreeMap::new();
    let mut names: BTreeMap<_, VecDeque<usize>> = BTreeMap::new();
    for (index, entry) in removed.iter().enumerate() {
        let key = (entry.id, file_type(entry));
        exact.entry(key).or_default().push_back(index);
        names
            .entry((key, basename(&entry.path)))
            .or_default()
            .push_back(index);
    }
    let mut used = BTreeSet::new();
    let mut paired = BTreeMap::new();
    // Give duplicate blobs a same-basename match before taking the first
    // remaining source by pathname.
    for same_name in [true, false] {
        for entry in added {
            if paired.contains_key(&entry.path) {
                continue;
            }
            let key = (entry.id, file_type(entry));
            let sources = if same_name {
                names.get_mut(&(key, basename(&entry.path)))
            } else {
                exact.get_mut(&key)
            };
            if let Some(source) = sources.and_then(|queue| {
                if reusable {
                    return queue.front().copied();
                }
                while let Some(source) = queue.pop_front() {
                    if used.insert(source) {
                        return Some(source);
                    }
                }
                None
            }) {
                paired.insert(
                    entry.path.clone(),
                    Rename {
                        from: removed[source].path.clone(),
                        score: 100,
                    },
                );
            }
        }
    }
    let mut work = 0;
    if threshold == 100 || used.len() == removed.len() || paired.len() == added.len() {
        return Ok((paired, work));
    }
    let mut sources = BTreeMap::new();
    let mut inverted: BTreeMap<u64, Vec<usize>> = BTreeMap::new();
    for (index, entry) in removed.iter().enumerate() {
        if used.contains(&index) || file_type(entry) != 0o100000 {
            continue;
        }
        let signature = Signature::new(&read_blob(entry)?);
        work += signature.chunks.len();
        for &seed in signature.seeds() {
            let posting = inverted.entry(seed).or_default();
            if posting.len() < POSTINGS {
                posting.push(index);
            }
        }
        sources.insert(index, signature);
    }
    let mut matches = Vec::new();
    for (destination, entry) in added.iter().enumerate() {
        if paired.contains_key(&entry.path) || file_type(entry) != 0o100000 || sources.is_empty() {
            continue;
        }
        let signature = Signature::new(&read_blob(entry)?);
        work += signature.chunks.len();
        let mut votes = BTreeMap::new();
        for seed in signature.seeds() {
            if let Some(posting) = inverted.get(seed) {
                work += posting.len();
                for &source in posting {
                    *votes.entry(source).or_insert(0_u8) += 1;
                }
            }
        }
        let mut shortlist: Vec<_> = votes.into_iter().collect();
        shortlist.sort_unstable_by_key(|&(source, votes)| {
            (
                std::cmp::Reverse(votes),
                basename(&removed[source].path) != basename(&entry.path),
                source,
            )
        });
        for (source, _) in shortlist.into_iter().take(CANDIDATES) {
            let old = &sources[&source];
            work += old.chunks.len().min(signature.chunks.len());
            let score = old.similarity(&signature);
            if score >= threshold {
                matches.push((
                    std::cmp::Reverse(score),
                    basename(&removed[source].path) != basename(&entry.path),
                    source,
                    destination,
                ));
            }
        }
    }
    matches.sort_unstable();
    for (std::cmp::Reverse(score), _, source, destination) in matches {
        let entry = added[destination];
        if !paired.contains_key(&entry.path) && (reusable || used.insert(source)) {
            paired.insert(
                entry.path.clone(),
                Rename {
                    from: removed[source].path.clone(),
                    score,
                },
            );
        }
    }
    Ok((paired, work))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::HashKind;

    #[test]
    fn shared_seeds_keep_candidate_and_comparison_work_bounded() -> Result<(), Error> {
        let mut previous = None;
        for count in [10, 100, 1_000] {
            let old = ObjectId::from(rgit_kernel::oid::Oid::from_bytes(HashKind::Sha1, &[1; 20])?);
            let new = ObjectId::from(rgit_kernel::oid::Oid::from_bytes(HashKind::Sha1, &[2; 20])?);
            let entry = |side: u8, id, index: usize| IndexEntry {
                path: format!("{side}/{index:04}").into_bytes(),
                id,
                mode: 0o100644,
                stage: 0,
                intent_to_add: false,
                assume_unchanged: false,
                skip_worktree: false,
            };
            let removed: Vec<_> = (0..count).map(|index| entry(1, old, index)).collect();
            let added: Vec<_> = (0..count).map(|index| entry(2, new, index)).collect();
            let (_, work) = detect_with_work(
                &removed.iter().collect::<Vec<_>>(),
                &added.iter().collect::<Vec<_>>(),
                50,
                false,
                |entry| {
                    Ok([
                        b"content shared by every candidate\n".as_slice(),
                        &entry.path,
                    ]
                    .concat())
                },
            )?;
            eprintln!("{count} files on each side: {work} units of rename matching work");
            assert!(work <= count * 32, "{count} files: {work} comparisons");
            if let Some(previous) = previous {
                assert!(work <= previous * 10);
            }
            previous = Some(work);
        }
        Ok(())
    }
}
