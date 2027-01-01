//! Commit-graph files and split chains (gitformat-commit-graph).
//!
//! A graph is one file at `objects/info/commit-graph` or a chain of layers
//! listed base-first in `objects/info/commit-graphs/commit-graph-chain`.
//! Parent positions are global over the chain. Each layer stores
//! topological levels (generation v1) in `CDAT` and may store corrected
//! commit-date offsets (generation v2) in `GDA2`, with 64-bit overflow
//! offsets in `GDO2`. Readers recompute both generations and reject a layer
//! whose stored values disagree.
use std::ops::Range;

use rgit_kernel::commit_graph::{
    Commit, append_chunks, chunk_range, corrected_date, fanout, hash_version,
};

use crate::fsx::Anchor;

use super::{
    Error, HashKind, Oid, loose,
    pack::{wide, word},
    read_optional,
};

pub(crate) const GRAPH: &[u8] = b"info/commit-graph";
pub(crate) const CHAIN_DIR: &[u8] = b"info/commit-graphs";
pub(crate) const CHAIN: &[u8] = b"info/commit-graphs/commit-graph-chain";
pub(crate) const MAX_FILE: usize = isize::MAX as usize;
pub(crate) const MAX_LAYERS: usize = u8::MAX as usize + 1;
use rgit_kernel::commit_graph::MAX_COMMITS;
const NONE: u32 = 0x7000_0000;
const EDGE: u32 = 1 << 31;
pub(crate) const MAX_LEVEL: u64 = (1 << 30) - 1;
const TIME_LIMIT: u64 = 1 << 34;
const OFFSET_MAX: u64 = (1 << 31) - 1;

fn check_row_count(start: usize, count: usize) -> Result<(), Error> {
    start
        .checked_add(count)
        .filter(|&total| total <= MAX_COMMITS && total < NONE as usize)
        .ok_or(Error::Limit("commit-graph size"))?;
    Ok(())
}

#[cfg(test)]
std::thread_local! {
    /// Commit rows evaluated by generation computations (scaling oracle).
    static VERIFIED_IN_FILE_ORDER: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    pub(crate) static ROWS_EVALUATED: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// One file of a graph and the global rows it contributes.
#[derive(Debug)]
pub(crate) struct Layer {
    pub(crate) checksum: Oid,
    pub(crate) start: usize,
    pub(crate) ids: Vec<Oid>,
    pub(crate) generation_data: bool,
}

impl Layer {
    pub(crate) fn rows(&self) -> Range<usize> {
        self.start..self.start + self.ids.len()
    }
}

/// A decoded, internally consistent graph (one file or a whole chain).
#[derive(Debug, Default)]
pub(crate) struct Graph {
    pub(crate) layers: Vec<Layer>,
    pub(crate) commits: Vec<Commit>,
    pub(crate) parents: Vec<Vec<u32>>,
    pub(crate) levels: Vec<u64>,
    pub(crate) corrected: Vec<u64>,
}

struct ParentRows {
    ends: Vec<u32>,
    edges: Vec<u32>,
}

impl ParentRows {
    fn new(count: usize) -> Self {
        Self {
            ends: Vec::with_capacity(count),
            edges: Vec::with_capacity(count),
        }
    }

    fn get(&self, i: usize) -> &[u32] {
        let start = if i == 0 { 0 } else { self.ends[i - 1] };
        &self.edges[start as usize..self.ends[i] as usize]
    }
}

struct DecodedLayer<'a> {
    layer: Layer,
    parents: ParentRows,
    times: Vec<u64>,
    data: &'a [u8],
    bloom: Option<(&'a [u8], &'a [u8])>,
    levels: Vec<u64>,
    corrected: Vec<u64>,
}

impl DecodedLayer<'_> {
    fn tree(&self, i: usize, hash: HashKind) -> Result<Oid, Error> {
        let width = hash.byte_len();
        Oid::from_bytes(hash, &self.data[i * (width + 16)..][..width]).map_err(Into::into)
    }
}

mod pages;
mod walk;
pub(crate) use walk::{Parents, WalkGraph};

// Allocate one 512-byte block per 4096 touched positions. Short walks
// need only the directory and the blocks containing their frontier.
const WORDS: usize = 64;
const BITS: usize = WORDS * 64;

#[derive(Clone, Default)]
pub(crate) struct BitSet {
    blocks: Vec<Option<Box<[u64; WORDS]>>>,
}

impl BitSet {
    pub(crate) fn with_bits(bits: usize) -> Self {
        Self {
            blocks: vec![None; bits.div_ceil(BITS)],
        }
    }

    pub(crate) fn resize_bits(&mut self, bits: usize) {
        self.blocks.resize_with(bits.div_ceil(BITS), || None);
    }

    #[inline]
    pub(crate) fn contains(&self, bit: u32) -> bool {
        let idx = (bit as usize) >> 6;
        self.blocks
            .get(idx / WORDS)
            .and_then(Option::as_ref)
            .map(|block| &block[idx % WORDS])
            .is_some_and(|&word| (word & (1u64 << (bit & 63))) != 0)
    }

    /// Insert `bit`, returning `true` if it was not previously present.
    #[inline]
    pub(crate) fn insert(&mut self, bit: u32) -> bool {
        let idx = (bit as usize) >> 6;
        let mask = 1u64 << (bit & 63);
        let block = self.blocks[idx / WORDS].get_or_insert_with(|| Box::new([0; WORDS]));
        let word = &mut block[idx % WORDS];
        let was_set = (*word & mask) != 0;
        *word |= mask;
        !was_set
    }

    /// Collect all set bit positions in ascending order.
    pub(crate) fn set_positions(&self) -> Vec<u32> {
        let mut out = Vec::new();
        for (index, block) in self.blocks.iter().enumerate() {
            let Some(block) = block else { continue };
            for (i, &raw) in block.iter().enumerate() {
                let word_idx = index * WORDS + i;
                let mut word = raw;
                let base = (word_idx as u32) << 6;
                while word != 0 {
                    let tz = word.trailing_zeros();
                    out.push(base + tz);
                    word &= word - 1;
                }
            }
        }
        out
    }
}

/// Extract literal positive path keys eligible for commit-graph changed-path
/// Bloom filtering. Returns `None` if any pathspec uses magic, wildcards,
/// negation, attributes, or matches the root tree.
pub(crate) fn bloom_path_keys<'a>(
    specs: &'a crate::pathspec::Pathspecs<'_>,
) -> Option<Vec<&'a [u8]>> {
    const MAX_BLOOM_PATHS: usize = 64;
    let items = specs.items();
    if items.is_empty() || items.len() > MAX_BLOOM_PATHS {
        return None;
    }
    let mut keys = Vec::with_capacity(items.len());
    for item in items {
        if !item.is_plain() || item.has_wildcards() {
            return None;
        }
        let key = item.pattern.strip_suffix(b"/").unwrap_or(&item.pattern);
        if key.is_empty() || key.starts_with(b"/") || key.windows(2).any(|w| w == b"//") {
            return None;
        }
        keys.push(key);
    }
    Some(keys)
}

/// Where the graph a reader uses came from.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) enum Source {
    Single(Vec<u8>),
    Chain(Vec<u8>, Vec<Oid>),
}

pub(crate) type BloomView<'a> = (&'a [u8], &'a [u8]);

/// Both layers have already passed the sorted OID fanout check. Seek
/// sparse increments by binary search and merge dense runs in one pass.
fn overlaps<T: Ord>(left: &[T], right: &[T]) -> bool {
    let (short, long) = if left.len() < right.len() {
        (left, right)
    } else {
        (right, left)
    };
    if short.len() * 16 < long.len() {
        return short.iter().any(|id| long.binary_search(id).is_ok());
    }
    let mut cursor = 0;
    for id in short {
        while cursor < long.len() && long[cursor] < *id {
            cursor += 1;
        }
        if long.get(cursor) == Some(id) {
            return true;
        }
    }
    false
}

impl Graph {
    pub(crate) fn len(&self) -> usize {
        self.commits.len()
    }

    pub(crate) fn position(&self, id: Oid) -> Option<usize> {
        self.layers
            .iter()
            .find_map(|layer| layer.ids.binary_search(&id).ok().map(|i| layer.start + i))
    }

    /// Whether every layer carries corrected commit dates.
    pub(crate) fn uses_v2(&self) -> bool {
        !self.layers.is_empty() && self.layers.iter().all(|layer| layer.generation_data)
    }

    pub(crate) fn layer_commits(&self, layer: usize) -> &[Commit] {
        &self.commits[self.layers[layer].rows()]
    }

    /// Keep only the lowest `layers` layers.
    pub(crate) fn truncate(&mut self, layers: usize) {
        let rows = self
            .layers
            .get(layers)
            .map_or(self.commits.len(), |l| l.start);
        self.layers.truncate(layers);
        self.commits.truncate(rows);
        self.parents.truncate(rows);
        self.levels.truncate(rows);
        self.corrected.truncate(rows);
    }

    /// Decode and append one layer. `expected` is the chain's name for it.
    pub(crate) fn push_layer(
        &mut self,
        hash: HashKind,
        raw: &[u8],
        expected: Option<Oid>,
    ) -> Result<(), Error> {
        self.append_checked(hash, raw, expected).map(drop)
    }

    pub(crate) fn append_checked<'a>(
        &mut self,
        hash: HashKind,
        raw: &'a [u8],
        expected: Option<Oid>,
    ) -> Result<Option<BloomView<'a>>, Error> {
        let decoded = self.decode_layer(hash, raw, expected)?;
        let start = decoded.layer.start;
        for (i, &time) in decoded.times.iter().enumerate() {
            let row = decoded.parents.get(i);
            let parents = row
                .iter()
                .map(|&p| {
                    let p = p as usize;
                    if p >= start {
                        decoded.layer.ids[p - start]
                    } else {
                        self.commits[p].id
                    }
                })
                .collect();
            self.commits.push(Commit {
                id: decoded.layer.ids[i],
                tree: decoded.tree(i, hash)?,
                parents,
                time,
            });
            self.parents.push(row.to_vec());
        }
        self.levels.extend(decoded.levels);
        self.corrected.extend(decoded.corrected);
        self.layers.push(decoded.layer);
        Ok(decoded.bloom)
    }

    // The walk and maintenance readers share all validation. Only the
    // latter needs to expand global positions into lists of object IDs.
    fn decode_layer<'a>(
        &self,
        hash: HashKind,
        raw: &'a [u8],
        expected: Option<Oid>,
    ) -> Result<DecodedLayer<'a>, Error> {
        Self::with_checksum(hash, raw, expected, |body, checksum| {
            self.decode_body(hash, body, checksum)
        })
    }

    /// Split off the trailer and compare it with the name a chain gives the
    /// layer, without hashing the body.
    fn split_checksum(
        hash: HashKind,
        raw: &[u8],
        expected: Option<Oid>,
    ) -> Result<(&[u8], Oid), Error> {
        let end = raw
            .len()
            .checked_sub(hash.byte_len())
            .ok_or(Error::Malformed("truncated commit-graph"))?;
        let (body, trailer) = raw.split_at(end);
        let checksum = Oid::from_bytes(hash, trailer)?;
        if expected.is_some_and(|id| id != checksum) {
            return Err(Error::Checksum("commit-graph chain layer"));
        }
        Ok((body, checksum))
    }

    fn verify_checksum(hash: HashKind, body: &[u8], checksum: Oid) -> Result<(), Error> {
        let mut digest = loose::Checksum::new(hash);
        digest.update(body);
        if digest.finish()? != checksum {
            return Err(Error::Checksum("commit-graph"));
        }
        Ok(())
    }

    fn with_checksum<'a, T>(
        hash: HashKind,
        raw: &'a [u8],
        expected: Option<Oid>,
        decode: impl FnOnce(&'a [u8], Oid) -> Result<T, Error>,
    ) -> Result<T, Error> {
        let width = hash.byte_len();
        let end = raw
            .len()
            .checked_sub(width)
            .ok_or(Error::Malformed("truncated commit-graph"))?;
        let (body, trailer) = raw.split_at(end);
        let checksum = Oid::from_bytes(hash, trailer)?;
        let verify = || {
            Self::verify_checksum(hash, body, checksum)?;
            if expected.is_some_and(|id| id != checksum) {
                return Err(Error::Checksum("commit-graph chain layer"));
            }
            Ok(())
        };
        if body.len() >= 1024 * 1024 {
            return std::thread::scope(|scope| {
                if let Ok(worker) = std::thread::Builder::new().spawn_scoped(scope, verify) {
                    let decoded = decode(body, checksum);
                    worker
                        .join()
                        .map_err(|_| Error::Malformed("graph checksum worker failed"))??;
                    decoded
                } else {
                    verify()?;
                    decode(body, checksum)
                }
            });
        }
        verify()?;
        decode(body, checksum)
    }

    fn decode_body<'a>(
        &self,
        hash: HashKind,
        body: &'a [u8],
        checksum: Oid,
    ) -> Result<DecodedLayer<'a>, Error> {
        let width = hash.byte_len();
        let Some(&[b'C', b'G', b'P', b'H', 1, version, count, bases]) = body.get(..8) else {
            return Err(Error::Malformed("commit-graph header"));
        };
        if version != hash_version(hash) {
            return Err(Error::Malformed("commit-graph hash version"));
        }
        if usize::from(bases) != self.layers.len() || self.layers.len() >= MAX_LAYERS {
            return Err(Error::Malformed("commit-graph base count"));
        }
        let chunks = read_chunks(body, usize::from(count))?;
        let get = |id: &[u8; 4]| {
            chunks
                .iter()
                .find(|(name, _)| name == id)
                .map(|(_, range)| &body[range.clone()])
        };
        let expected_bases: Vec<u8> = self
            .layers
            .iter()
            .flat_map(|layer| layer.checksum.as_bytes().iter().copied())
            .collect();
        match get(b"BASE") {
            Some(data) if data == expected_bases.as_slice() && bases != 0 => {}
            None if bases == 0 => {}
            _ => return Err(Error::Malformed("commit-graph base layers")),
        }
        let oids = get(b"OIDL").ok_or(Error::Malformed("missing commit-graph OIDL"))?;
        let fan = get(b"OIDF").ok_or(Error::Malformed("missing commit-graph OIDF"))?;
        // Names and parent rows are independent once the chunk table is
        // bounded. Report name errors first, as in the serial reader.
        let names = || -> Result<_, Error> {
            if fanout(oids, width)?.as_slice() != fan {
                return Err(Error::Malformed("commit-graph fanout"));
            }
            let count = oids.len() / width;
            let start = self.levels.len();
            check_row_count(start, count)?;
            let ids = oids
                .chunks_exact(width)
                .map(|id| Oid::from_bytes(hash, id))
                .collect::<Result<Vec<_>, _>>()?;
            if self.layers.iter().any(|layer| overlaps(&layer.ids, &ids)) {
                return Err(Error::Malformed("duplicate commit-graph commit"));
            }
            Ok(ids)
        };
        let count = oids.len() / width;
        let rows = || self.decode_rows(width, count, checksum, get);
        let (ids, mut decoded) = std::thread::scope(|scope| -> Result<_, Error> {
            if count >= 16384
                && self.levels.len().saturating_add(count) <= MAX_COMMITS
                && let Ok(worker) = std::thread::Builder::new().spawn_scoped(scope, names)
            {
                let decoded = rows();
                let ids = worker
                    .join()
                    .map_err(|_| Error::Malformed("graph name worker failed"))??;
                return Ok((ids, decoded?));
            }
            Ok((names()?, rows()?))
        })?;
        decoded.layer.ids = ids;
        Ok(decoded)
    }

    fn decode_rows<'a>(
        &self,
        width: usize,
        count: usize,
        checksum: Oid,
        get: impl Fn(&[u8; 4]) -> Option<&'a [u8]>,
    ) -> Result<DecodedLayer<'a>, Error> {
        let start = self.levels.len();
        let total = start + count;
        let data = get(b"CDAT").ok_or(Error::Malformed("missing commit-graph CDAT"))?;
        let row_len = width + 16;
        if count.checked_mul(row_len) != Some(data.len()) {
            return Err(Error::Malformed("commit-graph CDAT size"));
        }
        let extra = get(b"EDGE").unwrap_or_default();
        if !extra.len().is_multiple_of(4) {
            return Err(Error::Malformed("commit-graph EDGE size"));
        }
        verify_bloom(get(b"BIDX"), get(b"BDAT"), count)?;
        let mut used = vec![false; extra.len() / 4];
        let mut rows = ParentRows::new(count);
        let mut times = Vec::with_capacity(count);
        for row in data.chunks_exact(row_len) {
            let first = word(row, width)?;
            let second = word(row, width + 4)?;
            let before = rows.edges.len();
            if first != NONE {
                rows.edges.push(first);
            }
            if second != NONE {
                if first == NONE {
                    return Err(Error::Malformed("commit-graph parent order"));
                }
                if second & EDGE == 0 {
                    rows.edges.push(second);
                } else {
                    let mut at = (second & !EDGE) as usize;
                    loop {
                        let slot = used
                            .get_mut(at)
                            .ok_or(Error::Malformed("commit-graph EDGE position"))?;
                        if std::mem::replace(slot, true) {
                            return Err(Error::Malformed("shared commit-graph EDGE list"));
                        }
                        let edge = word(extra, at * 4)?;
                        rows.edges.push(edge & !EDGE);
                        if edge & EDGE != 0 {
                            break;
                        }
                        at += 1;
                    }
                    if rows.edges.len() - before < 3 {
                        return Err(Error::Malformed("short commit-graph EDGE list"));
                    }
                }
            }
            if rows.edges[before..].iter().any(|&p| p as usize >= total) {
                return Err(Error::Malformed("commit-graph parent position"));
            }
            let high = word(row, width + 8)?;
            times.push((u64::from(high & 3) << 32) | u64::from(word(row, width + 12)?));
            rows.ends.push(
                u32::try_from(rows.edges.len()).map_err(|_| Error::Limit("commit-graph links"))?,
            );
        }
        if used.contains(&false) {
            return Err(Error::Malformed("unused commit-graph EDGE entry"));
        }
        let direct = get(b"GDA2").and_then(|offsets| {
            self.checked_generations(
                &rows,
                &times,
                data,
                row_len,
                offsets,
                get(b"GDO2").unwrap_or_default(),
            )
        });
        let (levels, corrected, generation_data) = if let Some((levels, corrected)) = direct {
            (levels, corrected, true)
        } else {
            let (levels, corrected) = self.evaluate(|i| rows.get(i), &times, start)?;
            for (&level, row) in levels.iter().zip(data.chunks_exact(row_len)) {
                if level.min(MAX_LEVEL) != u64::from(word(row, width + 8)? >> 2) {
                    return Err(Error::GenerationMismatch("commit-graph generation number"));
                }
            }
            let generation_data = match get(b"GDA2") {
                Some(offsets) => {
                    let wide_offsets = get(b"GDO2").unwrap_or_default();
                    if offsets.len() != count * 4 || !wide_offsets.len().is_multiple_of(8) {
                        return Err(Error::Malformed("commit-graph generation data size"));
                    }
                    for (i, (&time, &expected)) in times.iter().zip(&corrected).enumerate() {
                        let value = word(offsets, i * 4)?;
                        let offset = if value & EDGE != 0 {
                            let at = ((value & !EDGE) as usize)
                                .checked_mul(8)
                                .ok_or(Error::Malformed("commit-graph GDO2 position"))?;
                            wide(wide_offsets, at)?
                        } else {
                            u64::from(value)
                        };
                        if time.checked_add(offset) != Some(expected) {
                            return Err(Error::GenerationMismatch(
                                "commit-graph corrected commit date",
                            ));
                        }
                    }
                    true
                }
                None if get(b"GDO2").is_none() => false,
                None => return Err(Error::Malformed("commit-graph GDO2 without GDA2")),
            };
            (levels, corrected, generation_data)
        };
        Ok(DecodedLayer {
            layer: Layer {
                checksum,
                start,
                ids: Vec::new(),
                generation_data,
            },
            parents: rows,
            bloom: get(b"BIDX").zip(get(b"BDAT")),
            times,
            data,
            levels,
            corrected,
        })
    }

    /// Check the two generation recurrences directly in file order. Every
    /// parent must have strictly smaller level, which also proves acyclicity
    /// (saturated ties use the iterative fallback). A discrepancy falls
    /// back to the DFS for its precise structural or generation error.
    fn checked_generations(
        &self,
        parents: &ParentRows,
        times: &[u64],
        data: &[u8],
        stride: usize,
        offsets: &[u8],
        wide_offsets: &[u8],
    ) -> Option<(Vec<u64>, Vec<u64>)> {
        if offsets.len() != times.len() * 4 || !wide_offsets.len().is_multiple_of(8) {
            return None;
        }
        let start = self.levels.len();
        let mut levels = Vec::with_capacity(times.len());
        let mut dates = Vec::with_capacity(times.len());
        for (i, row) in data.chunks_exact(stride).enumerate() {
            levels.push(u64::from(word(row, stride - 8).ok()? >> 2));
            let value = word(offsets, i * 4).ok()?;
            let offset = if value & EDGE == 0 {
                u64::from(value)
            } else {
                wide(wide_offsets, ((value & !EDGE) as usize).checked_mul(8)?).ok()?
            };
            dates.push(times[i].checked_add(offset)?);
        }
        for (i, &time) in times.iter().enumerate() {
            let mut level = 0;
            let mut date = 0;
            for &parent in parents.get(i) {
                let p = parent as usize;
                let (l, d) = if p < start {
                    (self.levels[p], self.corrected[p])
                } else {
                    (levels[p - start], dates[p - start])
                };
                level = level.max(l);
                date = date.max(d);
            }
            if levels[i] != level + 1 || dates[i] != corrected_date(date, time).ok()? {
                return None;
            }
        }
        #[cfg(test)]
        ROWS_EVALUATED.set(ROWS_EVALUATED.get() + times.len());
        #[cfg(test)]
        VERIFIED_IN_FILE_ORDER.set(VERIFIED_IN_FILE_ORDER.get() + times.len());
        Some((levels, dates))
    }

    /// Topological levels and corrected commit dates of new rows whose
    /// global parent positions below `start` are already evaluated.
    fn evaluate<'a>(
        &self,
        parents: impl Fn(usize) -> &'a [u32],
        times: &[u64],
        start: usize,
    ) -> Result<(Vec<u64>, Vec<u64>), Error> {
        #[cfg(test)]
        ROWS_EVALUATED.set(ROWS_EVALUATED.get() + times.len());
        let n = times.len();
        let mut levels = vec![0u64; n];
        let mut corrected = vec![0u64; n];
        let mut state = vec![0u8; n];
        let mut stack: Vec<(usize, usize)> = Vec::new();
        for root in 0..n {
            if state[root] != 0 {
                continue;
            }
            state[root] = 1;
            stack.push((root, 0));
            while let Some(top) = stack.last_mut() {
                let (row, next) = *top;
                if let Some(&parent) = parents(row).get(next) {
                    top.1 += 1;
                    if let Some(local) = (parent as usize).checked_sub(start) {
                        match state[local] {
                            0 => {
                                state[local] = 1;
                                stack.push((local, 0));
                            }
                            1 => return Err(Error::Malformed("commit-graph cycle")),
                            _ => {}
                        }
                    }
                    continue;
                }
                let (mut level, mut date) = (0u64, 0u64);
                for &parent in parents(row) {
                    let parent = parent as usize;
                    let (l, d) = match parent.checked_sub(start) {
                        Some(local) => (levels[local], corrected[local]),
                        None => (self.levels[parent], self.corrected[parent]),
                    };
                    level = level.max(l);
                    date = date.max(d);
                }
                let overflow = Error::Malformed("commit-graph generation overflow");
                levels[row] = level.checked_add(1).ok_or(overflow)?;
                corrected[row] = corrected_date(date, times[row])
                    .map_err(|_| Error::Malformed("commit-graph generation overflow"))?;
                state[row] = 2;
                stack.pop();
            }
        }
        Ok((levels, corrected))
    }

    /// Encode a layer over this graph. `commits` must be sorted, absent from
    /// the graph, and closed under parents together with it. The result
    /// includes its trailing checksum.
    pub(crate) fn encode_layer(
        &self,
        hash: HashKind,
        commits: &[Commit],
        generation_data: bool,
        bloom: Option<&BloomChunks>,
    ) -> Result<Vec<u8>, Error> {
        let start = self.commits.len();
        if commits.is_empty()
            || commits.windows(2).any(|pair| pair[0].id >= pair[1].id)
            || self.layers.len() >= MAX_LAYERS
            || rgit_kernel::commit_graph::checked_layer_end(start as u64, commits.len() as u64) == 0
        {
            return Err(Error::Malformed("commit-graph layer rows"));
        }
        if commits
            .iter()
            .any(|c| c.id.kind() != hash || c.tree.kind() != hash)
        {
            return Err(Error::Malformed("commit-graph object format"));
        }
        if commits.iter().any(|c| c.time >= TIME_LIMIT) {
            return Err(Error::Unsupported("commit-graph timestamp beyond 34 bits"));
        }
        let mut rows = Vec::with_capacity(commits.len());
        for commit in commits {
            if self.position(commit.id).is_some() {
                return Err(Error::Malformed("duplicate commit-graph commit"));
            }
            let mut row = Vec::with_capacity(commit.parents.len());
            for &parent in &commit.parents {
                let position = match commits.binary_search_by_key(&parent, |c| c.id) {
                    Ok(i) => start + i,
                    Err(_) => self
                        .position(parent)
                        .ok_or(Error::Malformed("commit-graph parent outside the graph"))?,
                };
                row.push(position as u32);
            }
            rows.push(row);
        }
        let times: Vec<_> = commits.iter().map(|c| c.time).collect();
        let (levels, corrected) = self.evaluate(|i| &rows[i], &times, start)?;
        let oids: Vec<u8> = commits
            .iter()
            .flat_map(|c| c.id.as_bytes().iter().copied())
            .collect();
        let fan = fanout(&oids, hash.byte_len())?;
        let mut data = Vec::with_capacity(commits.len() * (hash.byte_len() + 16));
        let mut extra = Vec::new();
        for ((commit, row), level) in commits.iter().zip(&rows).zip(&levels) {
            data.extend_from_slice(commit.tree.as_bytes());
            data.extend_from_slice(&row.first().copied().unwrap_or(NONE).to_be_bytes());
            let second = if row.len() > 2 {
                let offset = u32::try_from(extra.len() / 4)
                    .ok()
                    .filter(|&offset| offset < EDGE)
                    .ok_or(Error::Limit("commit-graph EDGE size"))?;
                for (i, &parent) in row.iter().enumerate().skip(1) {
                    let last = if i + 1 == row.len() { EDGE } else { 0 };
                    extra.extend_from_slice(&(parent | last).to_be_bytes());
                }
                offset | EDGE
            } else {
                row.get(1).copied().unwrap_or(NONE)
            };
            data.extend_from_slice(&second.to_be_bytes());
            let level = level.min(&MAX_LEVEL);
            let high = ((*level as u32) << 2) | (commit.time >> 32) as u32;
            data.extend_from_slice(&high.to_be_bytes());
            data.extend_from_slice(&(commit.time as u32).to_be_bytes());
        }
        let mut offsets = Vec::new();
        let mut overflow = Vec::new();
        if generation_data {
            for (commit, &date) in commits.iter().zip(&corrected) {
                let offset = date - commit.time;
                let value = if offset > OFFSET_MAX {
                    let row = u32::try_from(overflow.len() / 8)
                        .ok()
                        .filter(|&row| row < EDGE)
                        .ok_or(Error::Limit("commit-graph GDO2 size"))?;
                    overflow.extend_from_slice(&offset.to_be_bytes());
                    row | EDGE
                } else {
                    offset as u32
                };
                offsets.extend_from_slice(&value.to_be_bytes());
            }
        }
        let bases: Vec<u8> = self
            .layers
            .iter()
            .flat_map(|layer| layer.checksum.as_bytes().iter().copied())
            .collect();
        let mut chunks = vec![
            (*b"OIDF", fan.as_slice()),
            (*b"OIDL", oids.as_slice()),
            (*b"CDAT", data.as_slice()),
        ];
        if generation_data {
            chunks.push((*b"GDA2", offsets.as_slice()));
            if !overflow.is_empty() {
                chunks.push((*b"GDO2", overflow.as_slice()));
            }
        }
        if !extra.is_empty() {
            chunks.push((*b"EDGE", extra.as_slice()));
        }
        if let Some(filters) = bloom {
            chunks.push((*b"BIDX", filters.index.as_slice()));
            chunks.push((*b"BDAT", filters.data.as_slice()));
        }
        if !bases.is_empty() {
            chunks.push((*b"BASE", bases.as_slice()));
        }
        let mut out = vec![
            b'C',
            b'G',
            b'P',
            b'H',
            1,
            hash_version(hash),
            chunks.len() as u8,
            u8::try_from(self.layers.len()).map_err(|_| Error::Limit("commit-graph layers"))?,
        ];
        append_chunks(&mut out, &chunks);
        let checksum = loose::checksum(hash, out.as_slice())?;
        out.extend_from_slice(checksum.as_bytes());
        if out.len() > MAX_FILE {
            return Err(Error::Limit("commit-graph size"));
        }
        Ok(out)
    }
}

type Chunks = Vec<([u8; 4], Range<usize>)>;

fn read_chunks(body: &[u8], count: usize) -> Result<Chunks, Error> {
    parse_table(body, count, body.len())
}

fn parse_table(body: &[u8], count: usize, end_of_body: usize) -> Result<Chunks, Error> {
    let mut chunks: Chunks = Vec::with_capacity(count);
    let mut start = 8 + (count + 1) * 12;
    for row in 0..count {
        let at = 8 + row * 12;
        let id = word(body, at)?.to_be_bytes();
        let offset = usize::try_from(wide(body, at + 4)?)
            .map_err(|_| Error::Malformed("commit-graph chunk offset"))?;
        let end = usize::try_from(wide(body, at + 16)?)
            .map_err(|_| Error::Malformed("commit-graph chunk offset"))?;
        let range = chunk_range(start, offset, end, end_of_body)
            .map_err(|_| Error::Malformed("commit-graph chunk table"))?;
        if id == [0; 4] || chunks.iter().any(|(name, _)| *name == id) {
            return Err(Error::Malformed("commit-graph chunk table"));
        }
        chunks.push((id, range));
        start = end;
    }
    if word(body, 8 + count * 12)? != 0 || start != end_of_body {
        return Err(Error::Malformed("commit-graph chunk terminator"));
    }
    Ok(chunks)
}

pub(crate) struct BloomChunks {
    pub index: Vec<u8>,
    pub data: Vec<u8>,
}

pub(crate) fn bloom_hashes(path: &[u8]) -> (u32, u32) {
    // Seeds confirmed against independently generated C Git BDAT bytes.
    (murmur(path, 0x293a_e76f), murmur(path, 0x7e64_6e2c))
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

/// Whether a non-empty filter proves that its commit left the hashed path
/// alone. V1 signed-byte hashing is portable for ASCII paths only.
fn bloom_misses(filter: &[u8], hashes: u32, (start, step): (u32, u32)) -> bool {
    let bits = filter.len() * 8;
    (0..hashes).any(|i| {
        let bit = start.wrapping_add(i.wrapping_mul(step)) as usize % bits;
        filter[bit / 8] & (1 << (bit % 8)) == 0
    })
}

fn verify_bloom(index: Option<&[u8]>, data: Option<&[u8]>, count: usize) -> Result<(), Error> {
    let (index, data) = match (index, data) {
        (None, None) => return Ok(()),
        (Some(index), Some(data)) => (index, data),
        _ => return Err(Error::Malformed("commit-graph Bloom chunks")),
    };
    let payload = data
        .len()
        .checked_sub(12)
        .ok_or(Error::Malformed("commit-graph BDAT header"))?;
    if count.checked_mul(4) != Some(index.len())
        || !matches!(word(data, 0)?, 1 | 2)
        || word(data, 4)? == 0
        || word(data, 8)? == 0
    {
        return Err(Error::Malformed("commit-graph Bloom settings"));
    }
    let mut last = 0;
    for i in 0..count {
        let end = word(index, i * 4)? as usize;
        if end < last || end > payload {
            return Err(Error::Malformed("commit-graph BIDX offsets"));
        }
        last = end;
    }
    if last != payload {
        return Err(Error::Malformed("commit-graph BDAT size"));
    }
    Ok(())
}

pub(crate) fn layer_path(id: Oid) -> Vec<u8> {
    format!(
        "info/commit-graphs/graph-{}.graph",
        crate::ObjectId::from(id)
    )
    .into_bytes()
}

pub(crate) fn parse_chain(hash: HashKind, raw: &[u8]) -> Result<Vec<Oid>, Error> {
    let text = raw
        .strip_suffix(b"\n")
        .ok_or(Error::Malformed("commit-graph chain terminator"))?;
    let mut ids = Vec::new();
    for line in text.split(|&b| b == b'\n') {
        let id = super::oid_from_hex(hash, line)?;
        if ids.contains(&id) || ids.len() >= MAX_LAYERS {
            return Err(Error::Malformed("commit-graph chain"));
        }
        ids.push(id);
    }
    Ok(ids)
}

pub(crate) fn encode_chain(ids: &[Oid]) -> Vec<u8> {
    let mut out = Vec::new();
    for &id in ids {
        out.extend_from_slice(crate::ObjectId::from(id).to_string().as_bytes());
        out.push(b'\n');
    }
    out
}

/// Decode a single graph file.
pub(crate) fn decode_single(hash: HashKind, raw: &[u8]) -> Result<Graph, Error> {
    let mut graph = Graph::default();
    graph.push_layer(hash, raw, None)?;
    Ok(graph)
}

/// Decode every layer a chain lists.
pub(crate) fn decode_chain(objects: &Anchor, hash: HashKind, ids: &[Oid]) -> Result<Graph, Error> {
    let mut graph = Graph::default();
    for &id in ids {
        let raw = read_optional(objects, &layer_path(id), MAX_FILE)?
            .ok_or(Error::Malformed("missing commit-graph chain layer"))?;
        graph.push_layer(hash, &raw, Some(id))?;
    }
    Ok(graph)
}

/// The graph a reader uses: the single file when present, else the chain.
pub(crate) fn load(objects: &Anchor, hash: HashKind) -> Result<Option<(Graph, Source)>, Error> {
    if let Some(raw) = read_optional(objects, GRAPH, MAX_FILE)? {
        let graph = decode_single(hash, &raw)?;
        return Ok(Some((graph, Source::Single(raw))));
    }
    let Some(raw) = read_optional(objects, CHAIN, 128 * MAX_LAYERS)? else {
        return Ok(None);
    };
    let ids = parse_chain(hash, &raw)?;
    let graph = decode_chain(objects, hash, &ids)?;
    Ok(Some((graph, Source::Chain(raw, ids))))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn oid(hash: HashKind, n: u8) -> Result<Oid, Error> {
        let mut bytes = [0u8; 32];
        bytes[0] = n;
        bytes[31] = n;
        Ok(Oid::from_bytes(hash, &bytes[..hash.byte_len()])?)
    }

    fn chain(hash: HashKind, times: &[u64]) -> Result<Vec<Commit>, Error> {
        let tree = oid(hash, 250)?;
        let mut commits = Vec::new();
        for (i, &time) in times.iter().enumerate() {
            commits.push(Commit {
                id: oid(hash, i as u8 + 1)?,
                tree,
                parents: if i == 0 {
                    Vec::new()
                } else {
                    vec![oid(hash, i as u8)?]
                },
                time,
            });
        }
        Ok(commits)
    }

    #[test]
    fn graph_row_budget_accepts_linux_and_bounds_split_layers() -> Result<(), Error> {
        check_row_count(0, 1_510_789)?;
        check_row_count(1_000_000, 510_789)?;
        check_row_count(0, MAX_COMMITS)?;
        for (base, count) in [(MAX_COMMITS, 1), (1, usize::MAX), (usize::MAX, 1)] {
            assert!(matches!(
                check_row_count(base, count),
                Err(Error::Limit("commit-graph size"))
            ));
        }
        Ok(())
    }

    #[test]
    fn graph_checksum_borrows_body_and_rejects_bad_trailers() -> Result<(), Error> {
        for hash in [HashKind::Sha1, HashKind::Sha256] {
            for size in [1024, 1024 * 1024] {
                let mut raw = vec![7; size];
                let expected = loose::checksum(hash, raw.as_slice())?;
                raw.extend_from_slice(expected.as_bytes());
                let mut visits = 0;
                Graph::with_checksum(hash, &raw, Some(expected), |body, _| {
                    assert_eq!(body.as_ptr(), raw.as_ptr());
                    visits += body.len();
                    Ok(())
                })?;
                assert_eq!(visits, size);
                raw[0] ^= 1;
                assert!(matches!(
                    Graph::with_checksum(hash, &raw, Some(expected), |_, _| Ok(())),
                    Err(Error::Checksum("commit-graph"))
                ));
            }
        }
        Ok(())
    }

    #[test]
    fn corrected_dates_round_trip_with_overflow_and_layers() -> Result<(), Error> {
        for hash in [HashKind::Sha1, HashKind::Sha256] {
            // A parent far in the future forces child offsets past 2^31 - 1.
            let commits = chain(hash, &[8_000_000_000, 100, 200, 8_000_000_100])?;
            let raw = Graph::default().encode_layer(hash, &commits, true, None)?;
            let graph = decode_single(hash, &raw)?;
            assert!(graph.uses_v2() && raw.windows(4).any(|chunk| chunk == b"GDO2"));
            assert_eq!(
                graph.corrected,
                [8_000_000_000, 8_000_000_001, 8_000_000_002, 8_000_000_100]
            );
            assert_eq!(graph.levels, [1, 2, 3, 4]);

            let mut base = decode_single(
                hash,
                &Graph::default().encode_layer(hash, &commits[..2], true, None)?,
            )?;
            let top = base.encode_layer(hash, &commits[2..], true, None)?;
            base.push_layer(hash, &top, None)?;
            assert_eq!(base.layers.len(), 2);
            assert_eq!(base.corrected, graph.corrected);
            assert_eq!(base.corrected[3], 8_000_000_100);

            // A v1-only layer disables v2 for the whole chain.
            let mut mixed = decode_single(
                hash,
                &Graph::default().encode_layer(hash, &commits[..2], false, None)?,
            )?;
            let top = mixed.encode_layer(hash, &commits[2..], true, None)?;
            mixed.push_layer(hash, &top, None)?;
            assert!(!mixed.uses_v2());
            assert_eq!(mixed.levels[3], 4);
        }
        Ok(())
    }

    #[test]
    fn unread_tree_id_preserves_truncated_page_error() -> Result<(), Box<dyn std::error::Error>> {
        for hash in [HashKind::Sha1, HashKind::Sha256] {
            let raw = Graph::default().encode_layer(hash, &chain(hash, &[1; 220])?, true, None)?;
            let dir = tempfile::tempdir()?;
            std::fs::create_dir(dir.path().join("info"))?;
            let file = dir.path().join("info/commit-graph");
            std::fs::write(&file, raw)?;
            let objects = Anchor::open(dir.path(), crate::fsx::Root::CommonDir)?;
            let graph = WalkGraph::open_query(&objects, hash, &[])?.ok_or("missing graph")?;
            std::fs::File::create(&file)?.set_len(0)?;
            assert!(
                matches!(graph.tree(100), Err(Error::Io(e)) if e.kind() == std::io::ErrorKind::UnexpectedEof)
            );
        }
        Ok(())
    }

    #[test]
    fn paged_saturated_levels_keep_strict_corrected_dates() -> Result<(), Box<dyn std::error::Error>>
    {
        let hash = HashKind::Sha1;
        let mut raw = Graph::default().encode_layer(hash, &chain(hash, &[10, 20])?, true, None)?;
        let (_, rows) = read_chunks(&raw[..raw.len() - hash.byte_len()], raw[6] as usize)?
            .into_iter()
            .find(|(key, _)| key == b"CDAT")
            .ok_or("missing data")?;
        // Model the last two rows of a chain longer than MAX_LEVEL.
        for row in raw[rows].chunks_exact_mut(hash.byte_len() + 16) {
            let start = hash.byte_len() + 8;
            row[start..start + 4].copy_from_slice(&((MAX_LEVEL as u32) << 2).to_be_bytes());
        }
        let dir = tempfile::tempdir()?;
        std::fs::create_dir(dir.path().join("info"))?;
        std::fs::write(dir.path().join("info/commit-graph"), raw)?;
        let objects = Anchor::open(dir.path(), crate::fsx::Root::CommonDir)?;
        let graph = WalkGraph::open_query(&objects, hash, &[])?.ok_or("missing graph")?;
        assert_eq!(graph.rank(1)?, 20);
        graph.check_query()?;
        Ok(())
    }

    #[test]
    fn tampered_generation_data_is_rejected() -> Result<(), Error> {
        let hash = HashKind::Sha1;
        let commits = chain(hash, &[10, 20, 30])?;
        let raw = Graph::default().encode_layer(hash, &commits, true, None)?;
        let at = raw
            .windows(4)
            .position(|w| w == b"GDA2")
            .ok_or(Error::Malformed("test chunk"))?;
        let offset = u64::from_be_bytes(
            raw[at + 4..at + 12]
                .try_into()
                .map_err(|_| Error::Malformed("test offset"))?,
        ) as usize;
        let mut bad = raw.clone();
        bad[offset + 3] ^= 1;
        let end = bad.len() - hash.byte_len();
        let checksum = loose::checksum(hash, &bad[..end])?;
        bad[end..].copy_from_slice(checksum.as_bytes());
        assert!(matches!(
            decode_single(hash, &bad),
            Err(Error::GenerationMismatch(
                "commit-graph corrected commit date"
            ))
        ));
        Ok(())
    }

    #[test]
    fn verified_levels_prove_acyclicity_in_one_pass() -> Result<(), Error> {
        for hash in [HashKind::Sha1, HashKind::Sha256] {
            for n in [16, 160] {
                let commits = chain(hash, &vec![42; n])?;
                let mut raw = Graph::default().encode_layer(hash, &commits, true, None)?;
                VERIFIED_IN_FILE_ORDER.set(0);
                let graph = decode_single(hash, &raw)?;
                assert_eq!(graph.corrected[n - 1], 42 + n as u64 - 1);
                assert_eq!(VERIFIED_IN_FILE_ORDER.get(), n);
                // Give the first row the last row as a parent. Recompute the
                // checksum to force the reader to check the actual edges.
                let at = raw
                    .windows(4)
                    .position(|w| w == b"CDAT")
                    .ok_or(Error::Malformed("test chunk"))?;
                let parent = wide(&raw, at + 4)? as usize + hash.byte_len();
                raw[parent..parent + 4].copy_from_slice(&((n - 1) as u32).to_be_bytes());
                let end = raw.len() - hash.byte_len();
                let checksum = loose::checksum(hash, &raw[..end])?;
                raw[end..].copy_from_slice(checksum.as_bytes());
                assert!(matches!(
                    decode_single(hash, &raw),
                    Err(Error::Malformed("commit-graph cycle"))
                ));
                assert_eq!(VERIFIED_IN_FILE_ORDER.get(), n);
            }
        }
        Ok(())
    }

    /// Exceed both production scheduling thresholds. If either check
    /// runs synchronously, the corresponding fault prevents the callback.
    /// If a worker's verdict is lost, its speculative result escapes.
    #[test]
    fn speculative_bloom_walk_cannot_escape_failed_workers()
    -> Result<(), Box<dyn std::error::Error>> {
        const N: u32 = 18_800;
        let mut bloom = BloomChunks {
            index: (1..=N).flat_map(u32::to_be_bytes).collect(),
            data: [2u32, 7, 10]
                .into_iter()
                .flat_map(u32::to_be_bytes)
                .collect(),
        };
        bloom.data.resize(12 + N as usize, 0);
        bloom.data[12] = 0xff;
        for hash in [HashKind::Sha1, HashKind::Sha256] {
            let width = hash.byte_len();
            let tree = oid(hash, 250)?;
            let mut commits = Vec::new();
            for i in 1..=N {
                let mut bytes = [0; 32];
                bytes[..4].copy_from_slice(&i.to_be_bytes());
                commits.push(Commit {
                    id: Oid::from_bytes(hash, &bytes[..width]).map_err(Error::from)?,
                    tree,
                    parents: Vec::new(),
                    time: 10,
                });
            }
            let mut raw = Graph::default().encode_layer(hash, &commits, true, Some(&bloom))?;
            let end = raw.len() - width;
            assert!(end >= 1024 * 1024);
            let dir = tempfile::tempdir()?;
            std::fs::create_dir(dir.path().join("info"))?;
            let objects = Anchor::open(dir.path(), crate::fsx::Root::CommonDir)?;
            let run = |bytes: &[u8]| -> Result<Option<u32>, Error> {
                std::fs::write(dir.path().join("info/commit-graph"), bytes)?;
                let mut visited = false;
                let verdict =
                    WalkGraph::with_verified_walk(&objects, hash, &[b"file"], |graph, _| {
                        visited = true;
                        assert!(!graph.unchanged(0));
                        assert!(graph.unchanged(1));
                        42
                    });
                assert!(visited, "no speculative Bloom probe: {verdict:?}");
                verdict
            };
            assert_eq!(run(&raw)?, Some(42));
            raw[end] ^= 1;
            assert!(matches!(run(&raw), Err(Error::Checksum(_))));

            let (_, rows) = read_chunks(&raw[..end], raw[6] as usize)?
                .into_iter()
                .find(|(id, _)| id == b"CDAT")
                .ok_or("missing CDAT")?;
            // A root at level two, with a correct checksum.
            let level = rows.start + width + 8;
            raw[level..level + 4].copy_from_slice(&(2_u32 << 2).to_be_bytes());
            let trailer = loose::checksum(hash, &raw[..end])?;
            raw[end..].copy_from_slice(trailer.as_bytes());
            assert!(matches!(run(&raw), Err(Error::GenerationMismatch(_))));
        }
        Ok(())
    }

    /// Everything `load_deferred` postpones, `verify_deferred` must decide.
    /// Together they accept exactly the files `load` accepts and expose the
    /// same rows. Sweep bit flips and truncations over every layer of a
    /// single file and of a chain, with a stale trailer and a recomputed one.
    #[test]
    fn deferred_verification_agrees_with_eager_loading_under_faults()
    -> Result<(), Box<dyn std::error::Error>> {
        #[derive(Debug, PartialEq)]
        enum Verdict {
            Absent,
            Accepted(Vec<(Oid, Vec<u32>, i64)>),
            Refused,
            Failed(String),
        }
        fn observed(graph: &WalkGraph) -> Verdict {
            Verdict::Accepted(
                (0..graph.len() as u32)
                    .map(|pos| (graph.id(pos), graph.parents(pos).to_vec(), graph.time(pos)))
                    .collect(),
            )
        }
        fn judge(loaded: Result<Option<WalkGraph>, Error>, deferred: bool) -> Verdict {
            let checked = loaded.and_then(|graph| match graph {
                Some(graph) if deferred => graph.verify_deferred().map(|()| Some(graph)),
                other => Ok(other),
            });
            match checked {
                Ok(None) => Verdict::Absent,
                Ok(Some(graph)) => observed(&graph),
                // Each of these selects the object walk in every caller.
                Err(Error::Malformed(_) | Error::GenerationMismatch(_) | Error::Checksum(_)) => {
                    Verdict::Refused
                }
                Err(error) => Verdict::Failed(error.to_string()),
            }
        }
        let mut refused = 0;
        let mut accepted = 0;
        for (hash, stride) in [(HashKind::Sha1, 1), (HashKind::Sha256, 5)] {
            let width = hash.byte_len();
            let tree = oid(hash, 250)?;
            let commit = |n: u8, parents: &[u8], time: u64| -> Result<Commit, Error> {
                Ok(Commit {
                    id: oid(hash, n)?,
                    tree,
                    parents: parents
                        .iter()
                        .map(|&parent| oid(hash, parent))
                        .collect::<Result<_, _>>()?,
                    time,
                })
            };
            // Skewed dates, a merge and two octopus merges across the split.
            let commits = [
                commit(1, &[], 10)?,
                commit(2, &[1], 20)?,
                commit(3, &[1], 5)?,
                commit(4, &[2, 3], 30)?,
                commit(5, &[2, 3, 4], 30)?,
                commit(6, &[5], 40)?,
                commit(7, &[5, 6, 1], 41)?,
                commit(8, &[7], 7)?,
            ];
            for split in [None, Some(5)] {
                let dir = tempfile::tempdir()?;
                let objects = Anchor::open(dir.path(), crate::fsx::Root::CommonDir)?;
                let file = |relative: &[u8]| -> Result<std::path::PathBuf, Error> {
                    let relative =
                        std::str::from_utf8(relative).map_err(|_| Error::Malformed("test path"))?;
                    Ok(dir.path().join(relative))
                };
                let name = |raw: &[u8]| -> Result<Oid, Error> {
                    Ok(Oid::from_bytes(hash, &raw[raw.len() - width..])?)
                };
                std::fs::create_dir_all(file(CHAIN_DIR)?)?;
                let mut layers = Vec::new();
                if let Some(split) = split {
                    let base =
                        Graph::default().encode_layer(hash, &commits[..split], true, None)?;
                    let top = decode_single(hash, &base)?.encode_layer(
                        hash,
                        &commits[split..],
                        true,
                        None,
                    )?;
                    for raw in [base, top] {
                        layers.push((file(&layer_path(name(&raw)?))?, raw));
                    }
                } else {
                    let raw = Graph::default().encode_layer(hash, &commits, true, None)?;
                    layers.push((file(GRAPH)?, raw));
                }
                let chain = file(CHAIN)?;
                let publish = |names: &[Oid]| -> std::io::Result<()> {
                    if split.is_none() {
                        return Ok(());
                    }
                    let text: String = names
                        .iter()
                        .map(|&id| format!("{}\n", crate::ObjectId::from(id)))
                        .collect();
                    std::fs::write(&chain, text)
                };
                let names = layers
                    .iter()
                    .map(|(_, raw)| name(raw))
                    .collect::<Result<Vec<_>, _>>()?;
                for (path, raw) in &layers {
                    std::fs::write(path, raw)?;
                }
                publish(&names)?;
                let compare = |label: &str| -> (Verdict, bool) {
                    let eager = judge(WalkGraph::load(&objects, hash), false);
                    let deferred = judge(WalkGraph::load_deferred(&objects, hash), true);
                    assert_eq!(eager, deferred, "{hash:?} split={split:?} {label}");
                    let paths = [b"file".as_slice()];
                    let limited = WalkGraph::load_deferred_for_paths(&objects, hash, &paths);
                    assert_eq!(eager, judge(limited, true), "{hash:?} paths {label}");
                    for keys in [&[][..], &paths[..]] {
                        let walked =
                            WalkGraph::with_verified_walk(&objects, hash, keys, |graph, _| {
                                observed(graph)
                            });
                        let verdict = match walked {
                            Ok(value) => value.unwrap_or(Verdict::Absent),
                            Err(error) => judge(Err(error), false),
                        };
                        assert_eq!(eager, verdict, "{hash:?} walk split={split:?} {label}");
                    }
                    let ok = matches!(eager, Verdict::Accepted(_));
                    (eager, ok)
                };
                let (intact, ok) = compare("intact");
                assert!(ok, "{intact:?}");
                for (nth, (path, raw)) in layers.iter().enumerate() {
                    for at in (0..raw.len() - width).step_by(stride) {
                        let mut bad = raw.clone();
                        bad[at] ^= 1 << (at % 8);
                        // A stale trailer is refused without looking further.
                        if at % 7 == 0 {
                            std::fs::write(path, &bad)?;
                            let (verdict, _) = compare(&format!("stale layer={nth} at={at}"));
                            assert_eq!(verdict, Verdict::Refused, "stale layer={nth} at={at}");
                        }
                        // A recomputed one leaves the decision to the decoders.
                        let end = bad.len() - width;
                        let trailer = loose::checksum(hash, &bad[..end])?;
                        bad[end..].copy_from_slice(trailer.as_bytes());
                        let renamed = if split.is_some() {
                            std::fs::remove_file(path)?;
                            file(&layer_path(trailer))?
                        } else {
                            path.clone()
                        };
                        std::fs::write(&renamed, &bad)?;
                        let mut listed = names.clone();
                        listed[nth] = trailer;
                        publish(&listed)?;
                        let (verdict, ok) = compare(&format!("repaired layer={nth} at={at}"));
                        if ok {
                            accepted += 1;
                        } else {
                            refused += 1;
                            assert_ne!(verdict, Verdict::Absent);
                        }
                        std::fs::remove_file(&renamed)?;
                        std::fs::write(path, raw)?;
                        publish(&names)?;
                    }
                    // An empty file is refused like any other truncation.
                    for cut in (0..raw.len()).step_by(stride * 3).chain([raw.len() - 1]) {
                        std::fs::write(path, &raw[..cut])?;
                        let (verdict, _) = compare(&format!("cut layer={nth} at={cut}"));
                        assert_eq!(verdict, Verdict::Refused, "cut layer={nth} at={cut}");
                    }
                    std::fs::write(path, raw)?;
                }
                assert_eq!(compare("restored").0, intact);
            }
        }
        // The sweep reached both outcomes: damage the decoders refuse and
        // damage only a trusted trailer can vouch for.
        assert!(refused > 100 && accepted > 100, "{refused} {accepted}");
        Ok(())
    }

    #[test]
    fn layer_evaluation_is_linear_in_new_rows() -> Result<(), Error> {
        let hash = HashKind::Sha1;
        let mut work = Vec::new();
        for n in [32usize, 64, 128] {
            let times: Vec<u64> = (0..n as u64).collect();
            let mut commits = chain(hash, &times[..n.min(200)])?;
            commits.sort_by_key(|c| c.id);
            let mut base = Graph::default();
            ROWS_EVALUATED.set(0);
            let raw = base.encode_layer(hash, &commits, true, None)?;
            base.push_layer(hash, &raw, None)?;
            work.push(ROWS_EVALUATED.get());
        }
        assert_eq!(work, [64, 128, 256]);
        Ok(())
    }
}
