//! First-parent changed paths in graph row order (gitformat-commit-graph).
//! Version 2 hashes raw path bytes as unsigned MurmurHash3 x86_32 input.
use std::collections::BTreeSet;

use rgit_kernel::commit_graph::Commit;

use crate::{
    Error, Repository,
    history_filter::TreeChanges,
    store::commit_graph::{BloomChunks, Graph, MAX_FILE},
};

const BITS: u32 = 10;
const HASHES: u32 = 7;
const MAX_PATHS: usize = 512;

pub(super) fn build(
    repo: &Repository,
    base: &Graph,
    commits: &[Commit],
) -> Result<BloomChunks, Error> {
    let mut trees = TreeChanges::new(repo)?;
    let mut index = Vec::with_capacity(commits.len() * 4);
    let mut data = Vec::new();
    for value in [2u32, HASHES, BITS] {
        data.extend_from_slice(&value.to_be_bytes());
    }
    for commit in commits {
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
        let mut hash = murmur(path, 0x293a_e76f);
        // Some editions of gitformat-commit-graph omit the final hex digit.
        // Verified against independently generated C Git BDAT bytes.
        let step = murmur(path, 0x7e64_6e2c);
        for _ in 0..HASHES {
            let bit = hash as usize % (len * 8);
            data[start + bit / 8] |= 1 << (bit % 8);
            hash = hash.wrapping_add(step);
        }
    }
}

fn murmur(path: &[u8], mut hash: u32) -> u32 {
    let mix = |k: u32| {
        k.wrapping_mul(0xcc9e_2d51)
            .rotate_left(15)
            .wrapping_mul(0x1b87_3593)
    };
    let (words, tail) = path.as_chunks::<4>();
    for word in words {
        hash ^= mix(u32::from_le_bytes(*word));
        hash = hash
            .rotate_left(13)
            .wrapping_mul(5)
            .wrapping_add(0xe654_6b64);
    }
    let mut last = [0; 4];
    last[..tail.len()].copy_from_slice(tail);
    hash ^= mix(u32::from_le_bytes(last)) ^ path.len() as u32;
    hash = (hash ^ (hash >> 16)).wrapping_mul(0x85eb_ca6b);
    hash = (hash ^ (hash >> 13)).wrapping_mul(0xc2b2_ae35);
    hash ^ (hash >> 16)
}
