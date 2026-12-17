//! Single-file Git commit-graphs, with positional parents and generation v1.
use alloc::{collections::BTreeMap, vec, vec::Vec};

use crate::{
    KernelError,
    oid::{HashKind, Oid},
};

const NONE: u32 = 0x7000_0000;
const EDGE: u32 = 1 << 31;
const MAX_GENERATION: u32 = (1 << 30) - 1;
const TIME_BITS: u32 = 34;

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Commit {
    pub id: Oid,
    pub tree: Oid,
    pub parents: Vec<Oid>,
    pub time: u64,
}

#[derive(Debug, Eq, PartialEq)]
pub struct Graph {
    pub commits: Vec<Commit>,
    pub generations: Vec<u32>,
    pub corrected_dates: Option<Vec<u64>>,
}

pub const fn hash_version(hash: HashKind) -> u8 {
    match hash {
        HashKind::Sha1 => 1,
        HashKind::Sha256 => 2,
    }
}

/// Largest interoperable chain length. The next value denotes no parent.
pub const MAX_COMMITS: usize = 0x6fff_ffff;

/// End of a nonempty split layer, or zero if the sum cannot be addressed.
pub fn checked_layer_end(base: u64, rows: u64) -> u64 {
    const LAST: u64 = 1_879_048_191;
    if base <= LAST && rows <= LAST - base {
        base + rows
    } else {
        0
    }
}

/// Saturate the computed topological level at the wire format ceiling.
pub fn clamp_level(level: u64, ceiling: u64) -> u64 {
    if level < ceiling { level } else { ceiling }
}

/// A high byte below the reserved 0x70 range starts a direct parent position.
pub fn direct_parent(high: u8) -> bool {
    high < 112
}

/// Select an inline corrected-date offset or the indexed GDO2 value.
pub fn select_offset(encoded: u64, overflow: u64) -> u64 {
    if encoded < 2_147_483_648 {
        encoded
    } else {
        overflow
    }
}

/// Strip the EDGE or GDO2 flag from the first byte of a 31-bit index.
pub fn index_high(marked: u8) -> u8 {
    marked & 127
}

/// The high bit of the first byte terminates a commit's extra-parent list.
pub fn last_edge(first: u8) -> bool {
    first & 128 != 0
}

/// The last generation byte also holds the top two bits of the 34-bit time.
fn time_high(low: u8) -> u8 {
    low & 3
}

pub fn encode(hash: HashKind, commits: &[Commit]) -> Result<Vec<u8>, KernelError> {
    let parents = positions(hash, commits)?;
    let generations = generation_levels(&parents)?;
    let oids: Vec<_> = commits
        .iter()
        .flat_map(|c| c.id.as_bytes().iter().copied())
        .collect();
    let fanout = fanout(&oids, hash.byte_len())?;
    let mut data = Vec::new();
    let mut extra = Vec::new();
    for ((commit, parents), generation) in commits.iter().zip(&parents).zip(generations) {
        data.extend_from_slice(commit.tree.as_bytes());
        push_word(&mut data, parents.first().copied().unwrap_or(NONE));
        let second = if parents.len() > 2 {
            let offset = u32::try_from(extra.len() / 4).map_err(|_| KernelError::Overflow)?;
            if offset >= EDGE {
                return Err(KernelError::Overflow);
            }
            for (i, &parent) in parents.iter().enumerate().skip(1) {
                push_word(
                    &mut extra,
                    parent | if i + 1 == parents.len() { EDGE } else { 0 },
                );
            }
            offset | EDGE
        } else {
            parents.get(1).copied().unwrap_or(NONE)
        };
        push_word(&mut data, second);
        push_word(
            &mut data,
            (generation as u32) << 2 | (commit.time >> 32) as u32,
        );
        push_word(&mut data, commit.time as u32);
    }
    let mut chunks = vec![
        (*b"OIDF", fanout.as_slice()),
        (*b"OIDL", oids.as_slice()),
        (*b"CDAT", data.as_slice()),
    ];
    if !extra.is_empty() {
        chunks.push((*b"EDGE", &extra));
    }
    let mut out = vec![
        b'C',
        b'G',
        b'P',
        b'H',
        1,
        hash_version(hash),
        chunks.len() as u8,
        0,
    ];
    append_chunks(&mut out, &chunks);
    Ok(out)
}

/// Decode a graph body after the caller verifies and removes the checksum.
pub fn decode(hash: HashKind, body: &[u8]) -> Result<Graph, KernelError> {
    let Some(&[b'C', b'G', b'P', b'H', 1, version, count, 0, ..]) = body.get(..8) else {
        return Err(KernelError::InvalidGraph);
    };
    if version != hash_version(hash) {
        return Err(KernelError::InvalidGraph);
    }
    let chunks = read_chunks(body, 8, usize::from(count))?;
    let required = |id| chunks.get(id).copied().ok_or(KernelError::InvalidGraph);
    let width = hash.byte_len();
    let oids = required(b"OIDL")?;
    if required(b"OIDF")? != fanout(oids, width)? {
        return Err(KernelError::InvalidGraph);
    }
    let ids = oids
        .chunks_exact(width)
        .map(|id| Oid::from_bytes(hash, id))
        .collect::<Result<Vec<_>, _>>()?;
    let row_len = width + 16;
    let data = required(b"CDAT")?;
    if ids.len().checked_mul(row_len) != Some(data.len()) || ids.len() >= NONE as usize {
        return Err(KernelError::InvalidGraph);
    }
    verify_bloom(&chunks, ids.len())?;
    let extra = chunks.get(b"EDGE").copied().unwrap_or_default();
    if extra.len() % 4 != 0 || extra.len() / 4 > EDGE as usize {
        return Err(KernelError::InvalidGraph);
    }
    let mut used_edges = vec![false; extra.len() / 4];
    let mut commits = Vec::with_capacity(ids.len());
    let mut parents = Vec::with_capacity(ids.len());
    let mut generations = Vec::with_capacity(ids.len());
    for (&id, row) in ids.iter().zip(data.chunks_exact(row_len)) {
        let tree = Oid::from_bytes(hash, &row[..width])?;
        let first = word(row, width)?;
        let second = word(row, width + 4)?;
        let mut edges = Vec::new();
        if first != NONE {
            edges.push(first);
        }
        if second != NONE {
            if first == NONE {
                return Err(KernelError::InvalidGraph);
            }
            if second & EDGE == 0 {
                edges.push(second);
            } else {
                for i in (second & !EDGE) as usize.. {
                    let used = used_edges.get_mut(i).ok_or(KernelError::InvalidGraph)?;
                    if core::mem::replace(used, true) {
                        return Err(KernelError::InvalidGraph);
                    }
                    let edge = word(extra, i * 4)?;
                    edges.push(edge & !EDGE);
                    if last_edge(extra[i * 4]) {
                        break;
                    }
                }
                if edges.len() < 3 {
                    return Err(KernelError::InvalidGraph);
                }
            }
        }
        let parent_ids = edges
            .iter()
            .map(|&p| {
                ids.get(p as usize)
                    .copied()
                    .ok_or(KernelError::InvalidGraph)
            })
            .collect::<Result<_, _>>()?;
        let high = word(row, width + 8)?;
        let time = (u64::from(time_high(high as u8)) << 32) | u64::from(word(row, width + 12)?);
        generations.push(high >> 2);
        parents.push(edges);
        commits.push(Commit {
            id,
            tree,
            parents: parent_ids,
            time,
        });
    }
    if used_edges.contains(&false) {
        return Err(KernelError::InvalidGraph);
    }
    let expected = generation_levels(&parents)?;
    if generations
        .iter()
        .zip(expected)
        .any(|(&actual, expected)| u64::from(actual) != expected)
    {
        return Err(KernelError::InvalidGraph);
    }
    let corrected_dates = chunks
        .get(b"GDA2")
        .map(|data| {
            let overflow = chunks.get(b"GDO2").copied().unwrap_or_default();
            if data.len() != commits.len() * 4 || overflow.len() % 8 != 0 {
                return Err(KernelError::InvalidGraph);
            }
            let actual = commits
                .iter()
                .enumerate()
                .map(|(i, c)| {
                    let delta = word(data, i * 4)?;
                    let delta = if delta & EDGE != 0 {
                        let position = ((delta & !EDGE) as usize)
                            .checked_mul(8)
                            .ok_or(KernelError::Overflow)?;
                        wide(overflow, position)?
                    } else {
                        u64::from(delta)
                    };
                    c.time.checked_add(delta).ok_or(KernelError::Overflow)
                })
                .collect::<Result<Vec<_>, _>>()?;
            let expected = corrected_levels(&parents, &commits)?;
            if actual != expected {
                return Err(KernelError::InvalidGraph);
            }
            Ok(actual)
        })
        .transpose()?;
    Ok(Graph {
        commits,
        generations,
        corrected_dates,
    })
}

fn verify_bloom(chunks: &BTreeMap<[u8; 4], &[u8]>, count: usize) -> Result<(), KernelError> {
    let index = chunks.get(b"BIDX");
    let Some(data) = chunks.get(b"BDAT") else {
        return Ok(());
    };
    let index = index.ok_or(KernelError::InvalidGraph)?;
    let payload = data
        .len()
        .checked_sub(12)
        .ok_or(KernelError::InvalidGraph)?;
    if count.checked_mul(4) != Some(index.len())
        || !matches!(word(data, 0)?, 1 | 2)
        || word(data, 4)? == 0
        || word(data, 8)? == 0
    {
        return Err(KernelError::InvalidGraph);
    }
    let mut last = 0;
    for i in 0..count {
        let end = word(index, i * 4)? as usize;
        if end < last || end > payload {
            return Err(KernelError::InvalidGraph);
        }
        last = end;
    }
    if last != payload {
        return Err(KernelError::InvalidGraph);
    }
    Ok(())
}

/// The least date at least as late as the commit and strictly later than
/// every parent. Roots have a virtual parent at zero. Zero signals overflow.
fn checked_corrected_date(parent: u64, time: u64) -> u64 {
    if parent < u64::MAX {
        let next = parent + 1;
        if time > next { time } else { next }
    } else {
        0
    }
}

/// Advance from the maximum corrected parent date, or zero for a root.
pub fn corrected_date(parent: u64, time: u64) -> Result<u64, KernelError> {
    match checked_corrected_date(parent, time) {
        0 => Err(KernelError::Overflow),
        date => Ok(date),
    }
}

fn generation_levels(parents: &[Vec<u32>]) -> Result<Vec<u64>, KernelError> {
    // Generation v1 uses the same recurrence with no timestamp floor.
    levels(parents, |_| 0, u64::from(MAX_GENERATION))
}

fn corrected_levels(parents: &[Vec<u32>], commits: &[Commit]) -> Result<Vec<u64>, KernelError> {
    levels(parents, |i| commits[i].time, u64::MAX)
}

fn positions(hash: HashKind, commits: &[Commit]) -> Result<Vec<Vec<u32>>, KernelError> {
    if commits.len() >= NONE as usize
        || commits.windows(2).any(|pair| pair[0].id >= pair[1].id)
        || commits
            .iter()
            .any(|c| c.id.kind() != hash || c.tree.kind() != hash || c.time >= (1 << TIME_BITS))
    {
        return Err(KernelError::InvalidGraph);
    }
    commits
        .iter()
        .map(|commit| {
            commit
                .parents
                .iter()
                .map(|id| {
                    commits
                        .binary_search_by_key(id, |c| c.id)
                        .map(|p| p as u32)
                        .map_err(|_| KernelError::InvalidGraph)
                })
                .collect()
        })
        .collect()
}

/// Postorder evaluation over parent positions, independent of commit times.
fn levels(
    parents: &[Vec<u32>],
    time: impl Fn(usize) -> u64,
    ceiling: u64,
) -> Result<Vec<u64>, KernelError> {
    let mut active = vec![false; parents.len()];
    let mut result = vec![0u64; parents.len()];
    let mut stack = Vec::new();
    for i in 0..parents.len() {
        if result[i] != 0 {
            continue;
        }
        active[i] = true;
        stack.push((i, parents[i].iter(), 0u64));
        while let Some((row, remaining, max_parent)) = stack.last_mut() {
            if let Some(&p) = remaining.as_slice().first() {
                let p = p as usize;
                if p >= parents.len() {
                    return Err(KernelError::InvalidGraph);
                }
                if result[p] != 0 {
                    *max_parent = (*max_parent).max(result[p]);
                    remaining.next();
                } else {
                    if core::mem::replace(&mut active[p], true) {
                        return Err(KernelError::Cycle);
                    }
                    stack.push((p, parents[p].iter(), 0));
                }
            } else {
                result[*row] = corrected_date(*max_parent, time(*row))?.min(ceiling);
                active[*row] = false;
                stack.pop();
            }
        }
    }
    Ok(result)
}

/// Produce a cumulative fanout over a sorted, fixed-width object ID table.
pub fn fanout(oids: &[u8], width: usize) -> Result<[u8; 1024], KernelError> {
    if !matches!(width, 20 | 32) || !oids.len().is_multiple_of(width) {
        return Err(KernelError::InvalidGraph);
    }
    let mut counts = [0u32; 256];
    let mut previous: Option<&[u8]> = None;
    for id in oids.chunks_exact(width) {
        if previous.is_some_and(|old| old >= id) {
            return Err(KernelError::InvalidGraph);
        }
        let count = &mut counts[usize::from(id[0])];
        *count = count.checked_add(1).ok_or(KernelError::Overflow)?;
        previous = Some(id);
    }
    let mut out = [0; 1024];
    let mut sum = 0u32;
    for (bucket, count) in out.as_chunks_mut::<4>().0.iter_mut().zip(counts) {
        sum = sum.checked_add(count).ok_or(KernelError::Overflow)?;
        *bucket = sum.to_be_bytes();
    }
    Ok(out)
}

/// Append the lookup and payloads for a Git chunk-based file.
pub fn append_chunks(out: &mut Vec<u8>, chunks: &[([u8; 4], &[u8])]) {
    let mut offset = out.len() as u64 + (chunks.len() as u64 + 1) * 12;
    for (id, data) in chunks {
        out.extend_from_slice(id);
        out.extend_from_slice(&offset.to_be_bytes());
        offset += data.len() as u64;
    }
    out.extend_from_slice(&[0; 4]);
    out.extend_from_slice(&offset.to_be_bytes());
    for (_, data) in chunks {
        out.extend_from_slice(data);
    }
}

/// Adjacent table offsets delimit a possibly empty chunk. A real chunk
/// starts after the table, so its length can never be the all-ones sentinel.
fn checked_chunk_span(cursor: u64, offset: u64, end: u64, limit: u64) -> u64 {
    if offset == cursor && offset <= end && end <= limit {
        end - offset
    } else {
        u64::MAX
    }
}

/// Validate one chunk against the previous end and checksum-free body.
pub fn chunk_range(
    cursor: usize,
    offset: usize,
    end: usize,
    limit: usize,
) -> Result<core::ops::Range<usize>, KernelError> {
    match checked_chunk_span(cursor as u64, offset as u64, end as u64, limit as u64) {
        u64::MAX => Err(KernelError::InvalidGraph),
        _ => Ok(cursor..end),
    }
}

fn read_chunks(
    body: &[u8],
    header: usize,
    count: usize,
) -> Result<BTreeMap<[u8; 4], &[u8]>, KernelError> {
    let mut chunks = BTreeMap::new();
    let mut start = header + (count + 1) * 12;
    for row in 0..count {
        let at = header + row * 12;
        let id = word(body, at)?.to_be_bytes();
        let offset = usize::try_from(wide(body, at + 4)?).map_err(|_| KernelError::Overflow)?;
        let end = usize::try_from(wide(body, at + 16)?).map_err(|_| KernelError::Overflow)?;
        let range = chunk_range(start, offset, end, body.len())?;
        let data = body.get(range).ok_or(KernelError::InvalidGraph)?;
        if id == [0; 4] || chunks.insert(id, data).is_some() {
            return Err(KernelError::InvalidGraph);
        }
        start = end;
    }
    if word(body, header + count * 12)? != 0 || start != body.len() {
        return Err(KernelError::InvalidGraph);
    }
    Ok(chunks)
}

fn word(bytes: &[u8], at: usize) -> Result<u32, KernelError> {
    Ok(u32::from_be_bytes(
        bytes
            .get(at..)
            .and_then(|tail| tail.get(..4))
            .and_then(|word| word.try_into().ok())
            .ok_or(KernelError::Truncated)?,
    ))
}

fn wide(bytes: &[u8], at: usize) -> Result<u64, KernelError> {
    Ok(u64::from_be_bytes(
        bytes
            .get(at..)
            .and_then(|tail| tail.get(..8))
            .and_then(|word| word.try_into().ok())
            .ok_or(KernelError::Truncated)?,
    ))
}

fn push_word(bytes: &mut Vec<u8>, word: u32) {
    bytes.extend_from_slice(&word.to_be_bytes());
}

#[test]
fn generation_bits_do_not_change_time() {
    for byte in 0..=255 {
        assert_eq!(time_high(byte), byte % 4);
    }
}

#[test]
fn chunk_spans_match_bounded_ranges() {
    let edges = [0, 1, 2, 44, 45, u64::MAX - 1, u64::MAX];
    for cursor in edges {
        for offset in edges {
            for end in edges {
                for limit in edges {
                    let expected = end
                        .checked_sub(cursor)
                        .filter(|_| cursor == offset && limit >= end)
                        .unwrap_or(u64::MAX);
                    assert_eq!(checked_chunk_span(cursor, offset, end, limit), expected);
                }
            }
        }
    }
}

#[test]
fn chunk_table_accepts_empty_and_rejects_bad_offsets() -> Result<(), KernelError> {
    let mut body = vec![0; 8];
    append_chunks(&mut body, &[(*b"OIDL", &[]), (*b"CDAT", &[1, 2])]);
    let chunks = read_chunks(&body, 8, 2)?;
    assert!(chunks[b"OIDL"].is_empty());
    assert_eq!(chunks[b"CDAT"], [1, 2]);
    for (at, offset) in [(12, 43u64), (12, 45), (24, 43), (36, 47), (36, 45)] {
        let mut bad = body.clone();
        bad[at..at + 8].copy_from_slice(&offset.to_be_bytes());
        assert_eq!(read_chunks(&bad, 8, 2), Err(KernelError::InvalidGraph));
    }
    Ok(())
}

#[test]
fn corrected_dates_match_wide_successors() {
    let edges = [0, 1, 2, 1 << 34, u64::MAX - 2, u64::MAX - 1, u64::MAX];
    for parent in edges {
        for time in edges {
            let expected = u128::from(time).max(u128::from(parent) + 1);
            assert_eq!(
                corrected_date(parent, time),
                u64::try_from(expected).map_err(|_| KernelError::Overflow)
            );
        }
    }
    let parents = [vec![], vec![0], vec![], vec![1, 2], vec![3]];
    let times = [0, 0, 7, 1, 12];
    assert_eq!(generation_levels(&parents), Ok(vec![1, 2, 1, 3, 4]));
    assert_eq!(
        levels(&parents, |i| times[i], u64::MAX),
        Ok(vec![1, 2, 7, 8, 12])
    );
    assert_eq!(
        levels(&parents, |_| u64::MAX, u64::MAX),
        Err(KernelError::Overflow)
    );
}

#[test]
fn graph_format_boundaries() {
    for a in [
        0,
        1,
        1_500_001,
        0x6fff_fffe,
        0x6fff_ffff,
        0x7000_0000,
        u64::MAX,
    ] {
        for b in [0, 1, 0x7000_0000, u64::MAX] {
            let sum = u128::from(a) + u128::from(b);
            assert_eq!(
                checked_layer_end(a, b),
                if sum < 0x7000_0000 { sum as u64 } else { 0 }
            );
        }
        assert_eq!(clamp_level(a, 0x3fff_ffff), a.min(0x3fff_ffff));
    }
    for high in 0..=255 {
        assert_eq!(direct_parent(high), u32::from(high) << 24 < NONE);
        assert_eq!(index_high(high), high % 128);
    }
    assert_eq!(select_offset(0x7fff_ffff, u64::MAX), 0x7fff_ffff);
    assert_eq!(select_offset(0x8000_0000, u64::MAX), u64::MAX);
}
