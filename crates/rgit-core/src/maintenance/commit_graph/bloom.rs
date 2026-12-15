//! First-parent changed paths in graph row order (gitformat-commit-graph).
//! Version 2 hashes raw path bytes as unsigned MurmurHash3 x86_32 input.
use std::collections::BTreeSet;

use rgit_kernel::commit_graph::Commit;

use crate::{
    Error, Repository,
    history_filter::TreeChanges,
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
    let mut trees = TreeChanges::new(repo)?;
    let mut index = Vec::with_capacity(commits.len() * 4);
    let mut data = Vec::new();
    for value in [2u32, HASHES, BITS] {
        data.extend_from_slice(&value.to_be_bytes());
    }
    let prior = prior.filter(|(_, _, bytes)| bytes.starts_with(&data));
    for commit in commits {
        // decode_layer validated the offsets and settings. Empty ranges
        // mean "not computed", and must not be copied as negative filters.
        if let Some((graph, offsets, bytes)) = prior
            && let Some(row) = graph.position(commit.id)
            && graph.commits[row] == *commit
        {
            let end = |i: usize| u32::from_be_bytes(offsets.as_chunks::<4>().0[i]) as usize;
            let start = if row == 0 { 0 } else { end(row - 1) };
            let stop = end(row);
            if stop > start && data.len() + (stop - start) <= MAX_FILE {
                data.extend_from_slice(&bytes[12 + start..12 + stop]);
                index.extend_from_slice(&((data.len() - 12) as u32).to_be_bytes());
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
        let changes = trees.between(before, commit.tree.into(), &[])?;
        append_filter(&mut data, changes.keys().map(Vec::as_slice));
        if data.len() > MAX_FILE {
            return Err(crate::store::Error::Limit("commit-graph Bloom data").into());
        }
        // BIDX offsets are cumulative and exclude the three settings words.
        index.extend_from_slice(&((data.len() - 12) as u32).to_be_bytes());
    }
    Ok(BloomChunks { index, data })
}

fn append_filter<'a>(data: &mut Vec<u8>, paths: impl Iterator<Item = &'a [u8]>) {
    let mut keys = BTreeSet::new();
    for mut path in paths {
        loop {
            if !keys.insert(path) {
                break;
            }
            if keys.len() > MAX_PATHS {
                data.push(0xff);
                return;
            }
            let Some(i) = path.iter().rposition(|&b| b == b'/') else {
                break;
            };
            path = &path[..i];
        }
    }
    let start = data.len();
    let len = (keys.len() * BITS as usize).div_ceil(8).max(1);
    data.resize(start + len, 0);
    for path in keys {
        let (mut hash, step) = bloom_hashes(path);
        for _ in 0..HASHES {
            let bit = hash as usize % (len * 8);
            data[start + bit / 8] |= 1 << (bit % 8);
            hash = hash.wrapping_add(step);
        }
    }
}
