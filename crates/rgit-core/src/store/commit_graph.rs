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
pub(crate) const MAX_FILE: usize = 128 * 1024 * 1024;
pub(crate) const MAX_LAYERS: usize = 64;
// Bound decoded rows across split layers by the number of minimum-size
// OIDL + CDAT records that fit in the existing single-file byte budget.
// A SHA-1 row needs two 20-byte names and 16 bytes of parent/time data.
const MAX_COMMITS: usize = MAX_FILE / (20 + 20 + 16);
fn check_row_count(start: usize, count: usize) -> Result<(), Error> {
    if count > MAX_COMMITS.saturating_sub(start) || start > MAX_COMMITS {
        return Err(Error::Limit("commit-graph size"));
    }
    Ok(())
}

const NONE: u32 = 0x7000_0000;
const EDGE: u32 = 1 << 31;
pub(crate) const MAX_LEVEL: u64 = (1 << 30) - 1;
const TIME_LIMIT: u64 = 1 << 34;
const OFFSET_MAX: u64 = (1 << 31) - 1;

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

/// Indexed by global parent positions, including across split boundaries.
/// Keep just one copy of each ID and no per-commit heap allocations.
#[derive(Default)]
pub(crate) struct WalkGraph {
    layers: Vec<Layer>,
    data: Vec<WalkLayer>,
    layer_of: Vec<u8>,
    levels: Vec<u64>,
    corrected: Vec<u64>,
    uses_v2: bool,
}

/// Dense 1-bit-per-row bitset over `WalkGraph` `u32` commit positions.
#[derive(Clone, Default)]
pub(crate) struct BitSet {
    words: Vec<u64>,
}

impl BitSet {
    pub(crate) fn with_bits(bits: usize) -> Self {
        Self {
            words: vec![0; bits.div_ceil(64)],
        }
    }

    pub(crate) fn resize_bits(&mut self, bits: usize) {
        self.words.resize(bits.div_ceil(64), 0);
    }

    #[inline]
    pub(crate) fn contains(&self, bit: u32) -> bool {
        let idx = (bit as usize) >> 6;
        self.words
            .get(idx)
            .is_some_and(|&word| (word & (1u64 << (bit & 63))) != 0)
    }

    /// Insert `bit`, returning `true` if it was not previously present.
    #[inline]
    pub(crate) fn insert(&mut self, bit: u32) -> bool {
        let idx = (bit as usize) >> 6;
        let mask = 1u64 << (bit & 63);
        let word = &mut self.words[idx];
        let was_set = (*word & mask) != 0;
        *word |= mask;
        !was_set
    }

    /// Collect all set bit positions in ascending order.
    pub(crate) fn set_positions(&self) -> Vec<u32> {
        let mut out = Vec::new();
        for (word_idx, &raw) in self.words.iter().enumerate() {
            let mut word = raw;
            let base = (word_idx as u32) << 6;
            while word != 0 {
                let tz = word.trailing_zeros();
                out.push(base + tz);
                word &= word - 1;
            }
        }
        out
    }

    /// Materialize a `Vec<bool>` view for callers that still accept a boolean slice.
    pub(crate) fn to_bools(&self, len: usize) -> Vec<bool> {
        let mut out = vec![false; len];
        for pos in self.set_positions() {
            if let Some(slot) = out.get_mut(pos as usize) {
                *slot = true;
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

struct WalkLayer {
    parents: ParentRows,
    times: Vec<u64>,
    trees: Vec<u8>,
    unchanged: BitSet,
}

impl WalkGraph {
    /// For a bounded, unfiltered log the lazy commit heap is cheaper than
    /// decoding a large graph (including all generation data) up front.
    pub(crate) fn large_base(objects: &Anchor, hash: HashKind) -> Result<bool, Error> {
        const LARGE: u64 = 1024 * 1024;
        if let Some(meta) = objects.lstat(GRAPH)? {
            return Ok(meta.len >= LARGE);
        }
        let Some(chain) = read_optional(objects, CHAIN, 128 * MAX_LAYERS)? else {
            return Ok(false);
        };
        let Some(&first) = parse_chain(hash, &chain)?.first() else {
            return Ok(false);
        };
        Ok(objects
            .lstat(&layer_path(first))?
            .is_some_and(|m| m.len >= LARGE))
    }

    pub(crate) fn load(objects: &Anchor, hash: HashKind) -> Result<Option<Self>, Error> {
        Self::load_for_paths(objects, hash, &[])
    }

    /// Evaluate one path while each layer is in memory. Ordinary history
    /// walks retain neither the chunks nor a per-row Bloom result.
    pub(crate) fn load_for_path(
        objects: &Anchor,
        hash: HashKind,
        path: Option<&[u8]>,
    ) -> Result<Option<Self>, Error> {
        Self::load_for_paths(objects, hash, path.as_slice())
    }

    /// Evaluate a small set of literal positive paths while each layer is in
    /// memory. A row is marked `unchanged` iff every requested path misses its
    /// non-empty Bloom filter.
    pub(crate) fn load_for_paths(
        objects: &Anchor,
        hash: HashKind,
        paths: &[&[u8]],
    ) -> Result<Option<Self>, Error> {
        Self::load_walk(objects, hash, paths, true)
    }

    /// Count traversals need only positions and parent lists. Verify each
    /// layer normally but release dates and generation data after decoding.
    pub(crate) fn load_for_count(objects: &Anchor, hash: HashKind) -> Result<Option<Self>, Error> {
        Self::load_walk(objects, hash, &[], false)
    }

    fn load_walk(
        objects: &Anchor,
        hash: HashKind,
        paths: &[&[u8]],
        details: bool,
    ) -> Result<Option<Self>, Error> {
        let mut graph = Self::default();
        let mut base = Graph::default();
        let mut links = 0usize;
        let mut append = |body: &[u8], checksum| {
            let layer = base.decode_body(hash, body, checksum)?;
            links += layer.parents.edges.len();
            if links > crate::GraphLimits::default().max_parent_links {
                return Err(Error::Limit("commit-graph links"));
            }
            let width = hash.byte_len();
            let mut trees = Vec::new();
            if details {
                trees.reserve(layer.times.len() * width);
                for row in layer.data.chunks_exact(width + 16) {
                    trees.extend_from_slice(&row[..width]);
                }
            }
            graph
                .layer_of
                .resize(layer.layer.rows().end, base.layers.len() as u8);
            let unchanged = match (paths.is_empty(), layer.bloom) {
                (false, Some((index, data))) => bloom_misses_all(paths, index, data)?,
                _ => BitSet::default(),
            };
            graph.data.push(WalkLayer {
                unchanged,
                parents: layer.parents,
                times: if details { layer.times } else { Vec::new() },
                trees,
            });
            if base.layers.is_empty() {
                base.levels = layer.levels;
                base.corrected = layer.corrected;
            } else {
                base.levels.extend(layer.levels);
                base.corrected.extend(layer.corrected);
            }
            base.layers.push(layer.layer);
            Ok(())
        };
        if let Some(raw) = read_optional(objects, GRAPH, MAX_FILE)? {
            Graph::with_checksum(hash, &raw, None, append)?;
        } else if let Some(raw) = read_optional(objects, CHAIN, 128 * MAX_LAYERS)? {
            let ids = parse_chain(hash, &raw)?;
            let read = |id| {
                read_optional(objects, &layer_path(id), MAX_FILE)?
                    .ok_or(Error::Malformed("missing commit-graph chain layer"))
            };
            // A split graph often has one large base. Keep its checksum
            // worker busy across the dependent layer decodes. Only the
            // base and one incremental file are live at any point, and
            // no graph escapes before every checksum has succeeded.
            if let Some((&first, tail)) = ids.split_first() {
                let raw = read(first)?;
                Graph::with_checksum(hash, &raw, Some(first), |body, checksum| {
                    append(body, checksum)?;
                    for &id in tail {
                        Graph::with_checksum(hash, &read(id)?, Some(id), &mut append)?;
                    }
                    Ok(())
                })?;
            }
        } else {
            return Ok(None);
        }
        graph.uses_v2 =
            !base.layers.is_empty() && base.layers.iter().all(|layer| layer.generation_data);
        graph.layers = base.layers;
        if details {
            graph.levels = base.levels;
            graph.corrected = base.corrected;
        }
        Ok(Some(graph))
    }

    pub(crate) fn len(&self) -> usize {
        self.layer_of.len()
    }

    pub(crate) fn position(&self, id: Oid) -> Option<u32> {
        self.layers.iter().rev().find_map(|layer| {
            layer
                .ids
                .binary_search(&id)
                .ok()
                .map(|i| (layer.start + i) as u32)
        })
    }

    fn local(&self, pos: u32) -> (usize, usize) {
        let layer = self.layer_of[pos as usize] as usize;
        (layer, pos as usize - self.layers[layer].start)
    }

    /// Within one layer the positions are already in object ID order.
    pub(crate) fn sort_by_id(&self, positions: &mut [u32]) {
        if self.layers.len() == 1 {
            positions.sort_unstable();
        } else if self.layers.len() <= 4 && positions.is_sorted() {
            // Bitsets yield a sorted run per layer. Stable sort can merge
            // those runs while moving only positions, without allocating
            // a second array of full object names.
            let key = |pos| {
                let (layer, row) = self.local(pos);
                &self.layers[layer].ids[row]
            };
            positions.sort_by(|&left, &right| key(left).cmp(key(right)));
        } else {
            // Cache the keys once. Looking up the layer and copying its
            // object ID at every comparison dominates split-graph counts.
            positions.sort_by_cached_key(|&pos| self.id(pos));
        }
    }

    pub(crate) fn id(&self, pos: u32) -> Oid {
        let (layer, i) = self.local(pos);
        self.layers[layer].ids[i]
    }

    pub(crate) fn unchanged(&self, pos: u32) -> bool {
        let (layer, i) = self.local(pos);
        self.data[layer].unchanged.contains(i as u32)
    }

    pub(crate) fn time(&self, pos: u32) -> i64 {
        let (layer, i) = self.local(pos);
        self.data[layer].times[i] as i64
    }

    pub(crate) fn tree(&self, pos: u32) -> Result<Oid, Error> {
        let (layer, i) = self.local(pos);
        let hash = self.layers[layer].ids[i].kind();
        let width = hash.byte_len();
        Ok(Oid::from_bytes(
            hash,
            &self.data[layer].trees[i * width..][..width],
        )?)
    }

    pub(crate) fn parents(&self, pos: u32) -> &[u32] {
        let (layer, i) = self.local(pos);
        self.data[layer].parents.get(i)
    }

    pub(crate) fn uses_v2(&self) -> bool {
        self.uses_v2
    }

    pub(crate) fn generation(&self, pos: u32) -> u64 {
        let idx = pos as usize;
        if self.uses_v2 {
            self.corrected[idx]
        } else {
            self.levels[idx].min(MAX_LEVEL)
        }
    }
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
fn overlaps(left: &[Oid], right: &[Oid]) -> bool {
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

    /// Reachability generation: corrected commit dates when every layer has
    /// them, else topological levels. Both strictly increase from parent to
    /// child (levels saturate at the format's maximum).
    pub(crate) fn generation(&self, row: usize) -> u64 {
        if self.uses_v2() {
            self.corrected[row]
        } else {
            self.levels[row].min(MAX_LEVEL)
        }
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
            let mut digest = loose::Checksum::new(hash);
            digest.update(body);
            if digest.finish()? != checksum {
                return Err(Error::Checksum("commit-graph"));
            }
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
    /// (the row limit is below the saturation level). A discrepancy falls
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
            || start + commits.len() >= NONE as usize
            || start + commits.len() > MAX_COMMITS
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
    let mut chunks: Chunks = Vec::with_capacity(count);
    let mut start = 8 + (count + 1) * 12;
    for row in 0..count {
        let at = 8 + row * 12;
        let id = word(body, at)?.to_be_bytes();
        let offset = usize::try_from(wide(body, at + 4)?)
            .map_err(|_| Error::Malformed("commit-graph chunk offset"))?;
        let end = usize::try_from(wide(body, at + 16)?)
            .map_err(|_| Error::Malformed("commit-graph chunk offset"))?;
        let range = chunk_range(start, offset, end, body.len())
            .map_err(|_| Error::Malformed("commit-graph chunk table"))?;
        if id == [0; 4] || chunks.iter().any(|(name, _)| *name == id) {
            return Err(Error::Malformed("commit-graph chunk table"));
        }
        chunks.push((id, range));
        start = end;
    }
    if word(body, 8 + count * 12)? != 0 || start != body.len() {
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

/// Offsets and header have already passed verify_bloom. An empty filter
/// carries no information. V1 signed-byte hashing is portable for ASCII only.
/// A row is marked set iff EVERY requested path misses the filter.
fn bloom_misses_all(paths: &[&[u8]], index: &[u8], data: &[u8]) -> Result<BitSet, Error> {
    let hashes = word(data, 4)?;
    if hashes > 32 || (word(data, 0)? == 1 && paths.iter().any(|path| !path.is_ascii())) {
        return Ok(BitSet::default());
    }
    let keys: Vec<(u32, u32)> = paths.iter().map(|path| bloom_hashes(path)).collect();
    let count = index.len() / 4;
    let mut misses = BitSet::with_bits(count);
    let mut begin = 0usize;
    for (row, offset) in index.as_chunks::<4>().0.iter().enumerate() {
        let end = u32::from_be_bytes(*offset) as usize;
        let filter = &data[12 + begin..12 + end];
        begin = end;
        if filter.is_empty() {
            continue;
        }
        let bits = filter.len() * 8;
        let all_miss = keys.iter().all(|&(start, step)| {
            (0..hashes).any(|i| {
                let bit = start.wrapping_add(i.wrapping_mul(step)) as usize % bits;
                filter[bit / 8] & (1 << (bit % 8)) == 0
            })
        });
        if all_miss {
            misses.insert(row as u32);
        }
    }
    Ok(misses)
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
        check_row_count(0, MAX_FILE / 56)?;
        for (base, count) in [(MAX_FILE / 56, 1), (1, usize::MAX), (usize::MAX, 1)] {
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
            assert_eq!(base.generation(3), 8_000_000_100);

            // A v1-only layer disables v2 for the whole chain.
            let mut mixed = decode_single(
                hash,
                &Graph::default().encode_layer(hash, &commits[..2], false, None)?,
            )?;
            let top = mixed.encode_layer(hash, &commits[2..], true, None)?;
            mixed.push_layer(hash, &top, None)?;
            assert!(!mixed.uses_v2());
            assert_eq!(mixed.generation(3), 4);
        }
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
