//! Keep wire-format chunks in a private snapshot. The full graph decoder
//! remains available for maintenance and verification.
use super::*;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use rgit_kernel::commit_graph::{
    checked_layer_end, clamp_level, direct_parent, index_high, select_offset,
};

/// An empty graph file is a truncated graph. Like any other damage it
/// selects the object walk; it is not an I/O failure.
fn snapshot(objects: &Anchor, path: &[u8]) -> Result<Option<crate::fsx::Snapshot>, Error> {
    match objects.snapshot(path) {
        Err(crate::Error::Io(error)) if error.kind() == std::io::ErrorKind::InvalidData => {
            Err(Error::Malformed("empty commit-graph file"))
        }
        other => Ok(other?),
    }
}

/// Run `work` on consecutive ranges of `rows`, on several threads when there
/// are many. Results are in row order.
fn in_order<R: Send, T: Send>(
    rows: &mut [R],
    work: impl Fn(usize, &mut [R]) -> Result<T, Error> + Sync,
) -> Vec<Result<T, Error>> {
    const ROWS: usize = 32 * 1024;
    const WORKERS: usize = 4;
    let size = rows.len().div_ceil(WORKERS).max(ROWS);
    if rows.len() <= size {
        return vec![work(0, rows)];
    }
    let work = &work;
    std::thread::scope(|scope| {
        let tasks: Vec<_> = rows
            .chunks_mut(size)
            .enumerate()
            .map(|(n, chunk)| scope.spawn(move || work(n * size, chunk)))
            .collect();
        tasks
            .into_iter()
            .map(|task| {
                task.join()
                    .unwrap_or(Err(Error::Malformed("commit-graph check failed")))
            })
            .collect()
    })
}

#[derive(Default)]
pub(crate) struct WalkGraph {
    layers: Vec<WalkLayer>,
    uses_v2: bool,
}

struct WalkLayer {
    raw: Arc<crate::fsx::Snapshot>,
    hash: HashKind,
    checksum: Oid,
    start: usize,
    end: usize,
    fan: usize,
    names: usize,
    data: usize,
    offsets: Option<usize>,
    wide: Range<usize>,
    octopus: std::collections::HashMap<usize, Vec<u32>>,
    /// Keys of the requested paths, when this layer can answer for them.
    probe: Option<PathProbe>,
    /// `BIDX` and `BDAT`, kept so a deferred check can replay them.
    bloom: (Option<Range<usize>>, Option<Range<usize>>),
}

/// Positive paths prepared for this layer's Bloom filters. `verify_bloom`
/// has accepted the chunks, so every row's filter range is in bounds.
struct PathProbe {
    index: usize,
    filters: usize,
    hashes: u32,
    keys: Vec<(u32, u32)>,
}

/// Ordinary commits need at most two words on the stack.
pub(crate) enum Parents<'a> {
    Pair([u32; 2], usize),
    Many(&'a [u32]),
}

impl std::ops::Deref for Parents<'_> {
    type Target = [u32];
    fn deref(&self) -> &[u32] {
        match self {
            Self::Pair(pair, n) => &pair[..*n],
            Self::Many(slice) => slice,
        }
    }
}

fn be(bytes: &[u8], at: usize) -> u32 {
    u32::from_be_bytes([bytes[at], bytes[at + 1], bytes[at + 2], bytes[at + 3]])
}

fn index(value: u32) -> usize {
    let mut bytes = value.to_be_bytes();
    bytes[0] = index_high(bytes[0]);
    u32::from_be_bytes(bytes) as usize
}

impl WalkLayer {
    fn names(&self) -> &[u8] {
        &self.raw[self.names..][..(self.end - self.start) * self.hash.byte_len()]
    }

    fn position(&self, id: Oid) -> Option<u32> {
        if self.hash != id.kind() {
            return None;
        }
        let bucket = id.as_bytes()[0] as usize;
        let hi = be(&self.raw, self.fan + 4 * bucket) as usize;
        let lo = if bucket == 0 {
            0
        } else {
            be(&self.raw, self.fan + 4 * bucket - 4) as usize
        };
        let row = match id {
            Oid::Sha1(key) => self.names().as_chunks::<20>().0[lo..hi].binary_search(&key),
            Oid::Sha256(key) => self.names().as_chunks::<32>().0[lo..hi].binary_search(&key),
        }
        .ok()?;
        Some((self.start + lo + row) as u32)
    }

    fn overlaps(&self, other: &Self) -> bool {
        match self.hash {
            HashKind::Sha1 => overlaps(
                self.names().as_chunks::<20>().0,
                other.names().as_chunks::<20>().0,
            ),
            HashKind::Sha256 => overlaps(
                self.names().as_chunks::<32>().0,
                other.names().as_chunks::<32>().0,
            ),
        }
    }

    fn verify_checksum(&self) -> Result<(), Error> {
        let body = &self.raw[..self.raw.len() - self.hash.byte_len()];
        Graph::verify_checksum(self.hash, body, self.checksum)
    }

    fn record(&self, row: usize) -> usize {
        self.data + row * (self.hash.byte_len() + 16) + self.hash.byte_len()
    }

    fn parents(&self, row: usize) -> Parents<'_> {
        let at = self.record(row);
        let a = be(&self.raw, at);
        let b = be(&self.raw, at + 4);
        if b & EDGE != 0 {
            return Parents::Many(&self.octopus[&row]);
        }
        Parents::Pair([a, b], usize::from(a != NONE) + usize::from(b != NONE))
    }

    /// Compare the stored generation data of `range` with what the parents'
    /// values in `known` imply. True when saturated levels leave a tie.
    fn check_generations(
        &self,
        range: std::ops::Range<usize>,
        known: &[(u64, u64)],
    ) -> Result<bool, Error> {
        for i in range {
            let mut level = 0;
            let mut date = 0;
            for &parent in self.parents(i).iter() {
                let (parent_level, parent_date) = known[parent as usize];
                level = level.max(parent_level);
                date = date.max(parent_date);
            }
            let (stored_level, stored_date) = known[self.start + i];
            if stored_level != clamp_level(level + 1, MAX_LEVEL) {
                return Err(Error::GenerationMismatch("commit-graph generation number"));
            }
            if self.offsets.is_some() {
                if corrected_date(date, self.time(i)).ok() != Some(stored_date) {
                    return Err(Error::GenerationMismatch(
                        "commit-graph corrected commit date",
                    ));
                }
            } else if level == MAX_LEVEL {
                return Ok(true);
            }
        }
        Ok(false)
    }

    fn level(&self, row: usize) -> u64 {
        u64::from(be(&self.raw, self.record(row) + 8) >> 2)
    }

    fn time(&self, row: usize) -> u64 {
        let at = self.record(row);
        (u64::from(self.raw[at + 11] & 3) << 32) | u64::from(be(&self.raw, at + 12))
    }

    fn date(&self, row: usize) -> Result<u64, Error> {
        let Some(start) = self.offsets else {
            return Ok(self.level(row));
        };
        let value = be(&self.raw, start + 4 * row);
        let overflow = if value & EDGE != 0 {
            let at = index(value)
                .checked_mul(8)
                .ok_or_else(|| Error::Malformed("commit-graph GDO2 position"))?;
            wide(&self.raw[self.wide.clone()], at)?
        } else {
            0
        };
        self.time(row)
            .checked_add(select_offset(value.into(), overflow))
            .ok_or_else(|| Error::GenerationMismatch("commit-graph corrected commit date"))
    }

    /// Whether every requested path misses this row's non-empty filter.
    /// Evaluated per visited row, so a bounded walk reads few filters.
    fn unchanged(&self, row: usize) -> bool {
        let Some(probe) = &self.probe else {
            return false;
        };
        let end = |row: usize| be(&self.raw, probe.index + 4 * row) as usize;
        let begin = row.checked_sub(1).map_or(0, end);
        let filter = &self.raw[probe.filters + begin..probe.filters + end(row)];
        !filter.is_empty()
            && probe
                .keys
                .iter()
                .all(|&key| bloom_misses(filter, probe.hashes, key))
    }

    fn check_edges(&mut self, extra: Range<usize>) -> Result<(), Error> {
        let extra = &self.raw[extra];
        if !extra.len().is_multiple_of(4) {
            return Err(Error::Malformed("commit-graph EDGE size"));
        }
        let mut used = BitSet::with_bits(extra.len() / 4);
        let mut consumed = 0;
        for row in 0..self.end - self.start {
            let at = self.record(row);
            let a = be(&self.raw, at);
            let b = be(&self.raw, at + 4);
            if a == NONE && b != NONE {
                return Err(Error::Malformed("commit-graph parent order"));
            }
            if a != NONE && (!direct_parent(self.raw[at]) || a as usize >= self.end)
                || b != NONE && b & EDGE == 0 && b as usize >= self.end
            {
                return Err(Error::Malformed("commit-graph parent position"));
            }
            if b & EDGE != 0 {
                let mut pos = index(b);
                let mut list = vec![a];
                loop {
                    if pos >= extra.len() / 4 || !used.insert(pos as u32) {
                        return Err(Error::Malformed("commit-graph EDGE position"));
                    }
                    consumed += 1;
                    let edge = be(extra, pos * 4);
                    if index(edge) >= self.end {
                        return Err(Error::Malformed("commit-graph parent position"));
                    }
                    list.push(edge & !EDGE);
                    if edge & EDGE != 0 {
                        break;
                    }
                    pos += 1;
                }
                if list.len() < 3 {
                    return Err(Error::Malformed("short commit-graph EDGE list"));
                }
                self.octopus.insert(row, list);
            }
        }
        if consumed != extra.len() / 4 {
            return Err(Error::Malformed("unused commit-graph EDGE entry"));
        }
        Ok(())
    }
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

    /// Prepare a small set of literal positive paths. A row is `unchanged` iff
    /// every requested path misses its non-empty Bloom filter.
    pub(crate) fn load_for_paths(
        objects: &Anchor,
        hash: HashKind,
        paths: &[&[u8]],
    ) -> Result<Option<Self>, Error> {
        Self::load_layers(objects, hash, paths, false)
    }

    /// [`Self::load_deferred`] for a walk limited to literal paths.
    pub(crate) fn load_deferred_for_paths(
        objects: &Anchor,
        hash: HashKind,
        paths: &[&[u8]],
    ) -> Result<Option<Self>, Error> {
        match Self::load_layers(objects, hash, paths, true) {
            // The eager order checks each trailer before it decodes. Load
            // again in that order so damage under a stale trailer stays a
            // checksum failure, which selects the object walk.
            Err(_) => Self::load_layers(objects, hash, paths, false),
            loaded => loaded,
        }
    }

    fn load_layers(
        objects: &Anchor,
        hash: HashKind,
        paths: &[&[u8]],
        deferred: bool,
    ) -> Result<Option<Self>, Error> {
        let mut graph = Self::default();
        if let Some(raw) = snapshot(objects, GRAPH)? {
            let raw = Arc::new(raw);
            if !deferred && raw.len() >= 1024 * 1024 {
                // A short ordered query cannot hide the checksum behind
                // the walk. Start it before the first linear pass and
                // overlap *all* structural checks on the same snapshot.
                return Graph::with_checksum(hash, &raw, None, |_, _| {
                    graph.append(Arc::clone(&raw), hash, None, paths, true)?;
                    graph.uses_v2 = graph.layers[0].offsets.is_some();
                    graph.verify_layer(0)?;
                    graph.validate_generations()?;
                    Ok(Some(graph))
                });
            }
            graph.append(raw, hash, None, paths, deferred)?;
        } else if !graph.append_chain(objects, hash, paths, deferred)? {
            return Ok(None);
        }
        graph.uses_v2 = graph.layers.iter().all(|l| l.offsets.is_some());
        if !deferred {
            graph.validate_generations()?;
        }
        Ok(Some(graph))
    }

    fn append_chain(
        &mut self,
        objects: &Anchor,
        hash: HashKind,
        paths: &[&[u8]],
        deferred: bool,
    ) -> Result<bool, Error> {
        let Some(chain) = read_optional(objects, CHAIN, 128 * MAX_LAYERS)? else {
            return Ok(false);
        };
        for id in parse_chain(hash, &chain)? {
            let raw = snapshot(objects, &layer_path(id))?
                .ok_or(Error::Malformed("missing commit-graph chain layer"))?;
            self.append(Arc::new(raw), hash, Some(id), paths, deferred)?;
        }
        Ok(true)
    }

    /// Decode only what makes positions, parents and IDs safe to read:
    /// header, chunk table, base links, sorted fanout and edge bounds.
    /// The answer of a query over this graph may be used only after
    /// [`Self::verify_deferred`] accepts the same snapshot.
    pub(crate) fn load_deferred(objects: &Anchor, hash: HashKind) -> Result<Option<Self>, Error> {
        Self::load_deferred_for_paths(objects, hash, &[])
    }

    /// Start a single layer's checksum before even the fanout and edge
    /// scans. The same private bytes back both workers and the walk. Never
    /// expose its result (including errors) before both verdicts are in.
    pub(crate) fn with_verified_walk<T>(
        objects: &Anchor,
        hash: HashKind,
        paths: &[&[u8]],
        walk: impl FnOnce(&Self, &AtomicBool) -> T,
    ) -> Result<Option<T>, Error> {
        let Some(raw) = snapshot(objects, GRAPH)? else {
            // A split chain has its own layer checksum schedule.
            let mut graph = Self::default();
            match graph.append_chain(objects, hash, paths, true) {
                Ok(false) => return Ok(None),
                Ok(true) => graph.uses_v2 = graph.layers.iter().all(|l| l.offsets.is_some()),
                // Preserve checksum failure precedence for malformed layers.
                Err(_) => {
                    return Self::load_for_paths(objects, hash, paths)
                        .map(|loaded| loaded.map(|graph| walk(&graph, &AtomicBool::new(false))));
                }
            }
            return graph
                .verified_beside(|damaged| walk(&graph, damaged))
                .map(Some);
        };
        let raw = Arc::new(raw);
        Graph::with_checksum(hash, &raw, None, |_, _| {
            let mut graph = Self::default();
            graph.append(Arc::clone(&raw), hash, None, paths, true)?;
            graph.uses_v2 = graph.layers[0].offsets.is_some();
            graph
                .check_beside(
                    || {
                        // Path probes already checked the Bloom offsets in append.
                        if paths.is_empty() {
                            graph.verify_layer(0)?;
                        }
                        graph.validate_generations()
                    },
                    |damaged| walk(&graph, damaged),
                )
                .map(Some)
        })
    }

    /// The checks `load_deferred` postponed: trailer checksums, duplicate
    /// commits across layers, Bloom layout and generation data. Together
    /// with `load_deferred` they accept exactly the graphs `load` accepts.
    /// Large layers are hashed on helper threads while this thread checks
    /// structure. A checksum failure is reported before a structural one.
    pub(crate) fn verify_deferred(&self) -> Result<(), Error> {
        const PARALLEL: usize = 1024 * 1024;
        std::thread::scope(|scope| {
            let mut inline = Vec::new();
            let mut tasks = Vec::new();
            for layer in &self.layers {
                let task = (layer.raw.len() >= PARALLEL)
                    .then(|| {
                        std::thread::Builder::new()
                            .spawn_scoped(scope, || layer.verify_checksum())
                            .ok()
                    })
                    .flatten();
                match task {
                    Some(task) => tasks.push(task),
                    None => inline.push(layer),
                }
            }
            let mut sums = inline.into_iter().try_for_each(WalkLayer::verify_checksum);
            let structure = (0..self.layers.len())
                .try_for_each(|i| self.verify_layer(i))
                .and_then(|()| self.validate_generations());
            for task in tasks {
                let sum = task
                    .join()
                    .map_err(|_| Error::Malformed("graph checksum worker failed"))?;
                sums = sums.and(sum);
            }
            sums.and(structure)
        })
    }

    /// Run `walk` over a graph from [`Self::load_deferred`] and verify the
    /// graph: beside the walk when it is large, before it otherwise. Damage
    /// outranks whatever the walk returned. The flag is set when damage is
    /// found, so that a walk which damaged edges could lead in circles can
    /// stop.
    pub(crate) fn verified_beside<T>(
        &self,
        walk: impl FnOnce(&AtomicBool) -> T,
    ) -> Result<T, Error> {
        self.check_beside(|| self.verify_deferred(), walk)
    }

    fn check_beside<T>(
        &self,
        verify: impl Fn() -> Result<(), Error> + Sync,
        walk: impl FnOnce(&AtomicBool) -> T,
    ) -> Result<T, Error> {
        const CONCURRENT: usize = 4096;
        let damaged = AtomicBool::new(false);
        if self.len() < CONCURRENT {
            verify()?;
            return Ok(walk(&damaged));
        }
        std::thread::scope(|scope| {
            let task = std::thread::Builder::new().spawn_scoped(scope, || {
                let checked = verify();
                damaged.store(checked.is_err(), Ordering::Relaxed);
                checked
            });
            let Ok(task) = task else {
                verify()?;
                return Ok(walk(&damaged));
            };
            let result = walk(&damaged);
            task.join()
                .map_err(|_| Error::Malformed("commit-graph check failed"))??;
            Ok(result)
        })
    }

    fn verify_layer(&self, i: usize) -> Result<(), Error> {
        let layer = &self.layers[i];
        if self.layers[..i].iter().any(|l| l.overlaps(layer)) {
            return Err(Error::Malformed("duplicate commit-graph commit"));
        }
        let (idx, bloom) = &layer.bloom;
        verify_bloom(
            idx.clone().map(|r| &layer.raw[r]),
            bloom.clone().map(|r| &layer.raw[r]),
            layer.end - layer.start,
        )
    }

    fn append(
        &mut self,
        raw: Arc<crate::fsx::Snapshot>,
        hash: HashKind,
        expected: Option<Oid>,
        paths: &[&[u8]],
        deferred: bool,
    ) -> Result<(), Error> {
        let width = hash.byte_len();
        let start = self.len();
        let decode = |body: &[u8], checksum: Oid| {
            let Some(&[b'C', b'G', b'P', b'H', 1, version, count, bases]) = body.get(..8) else {
                return Err(Error::Malformed("commit-graph header"));
            };
            if version != hash_version(hash) || bases as usize != self.layers.len() {
                return Err(Error::Malformed("commit-graph base count or hash version"));
            }
            let chunks = read_chunks(body, count.into())?;
            let get = |id: &[u8; 4]| {
                chunks
                    .iter()
                    .find(|(key, _)| key == id)
                    .map(|(_, r)| &body[r.clone()])
            };
            match get(b"BASE") {
                Some(data)
                    if bases != 0
                        && data
                            .iter()
                            .eq(self.layers.iter().flat_map(|l| l.checksum.as_bytes())) => {}
                None if bases == 0 => {}
                _ => return Err(Error::Malformed("commit-graph base layers")),
            }
            let ids = get(b"OIDL").ok_or(Error::Malformed("missing commit-graph OIDL"))?;
            if get(b"OIDF") != Some(fanout(ids, width)?.as_slice()) {
                return Err(Error::Malformed("commit-graph fanout"));
            }
            if !deferred
                && self.layers.iter().any(|l| match hash {
                    HashKind::Sha1 => {
                        overlaps(l.names().as_chunks::<20>().0, ids.as_chunks::<20>().0)
                    }
                    HashKind::Sha256 => {
                        overlaps(l.names().as_chunks::<32>().0, ids.as_chunks::<32>().0)
                    }
                })
            {
                return Err(Error::Malformed("duplicate commit-graph commit"));
            }
            Ok((chunks, checksum))
        };
        let (chunks, checksum) = if deferred {
            let (body, checksum) = Graph::split_checksum(hash, &raw, expected)?;
            decode(body, checksum)?
        } else {
            Graph::with_checksum(hash, &raw, expected, decode)?
        };
        let get = |id: &[u8; 4]| {
            chunks
                .iter()
                .find(|(key, _)| key == id)
                .map(|(_, r)| r.clone())
        };
        let names = get(b"OIDL").ok_or(Error::Malformed("missing commit-graph OIDL"))?;
        let fan = get(b"OIDF")
            .ok_or(Error::Malformed("missing commit-graph OIDF"))?
            .start;
        let count = names.len() / width;
        let end = checked_layer_end(start as u64, count as u64) as usize;
        if count != 0 && end == 0 {
            return Err(Error::Limit("commit-graph size"));
        }
        let data = get(b"CDAT").ok_or(Error::Malformed("missing commit-graph CDAT"))?;
        if count.checked_mul(width + 16) != Some(data.len()) {
            return Err(Error::Malformed("commit-graph CDAT size"));
        }
        let offsets = get(b"GDA2");
        let wide = get(b"GDO2");
        if offsets.as_ref().is_some_and(|r| r.len() != 4 * count)
            || wide
                .as_ref()
                .is_some_and(|r| offsets.is_none() || r.len() % 8 != 0)
        {
            return Err(Error::Malformed("commit-graph generation data size"));
        }
        let bloom_ranges = (get(b"BIDX"), get(b"BDAT"));
        let idx = bloom_ranges.0.clone().map(|r| &raw[r]);
        let bloom = bloom_ranges.1.clone().map(|r| &raw[r]);
        // Filter probes index by these offsets, so a path walk needs them
        // checked before its first row.
        if !deferred || !paths.is_empty() {
            verify_bloom(idx, bloom, count)?;
        }
        let probe = match (&bloom_ranges, bloom) {
            ((Some(i), Some(b)), Some(data)) if !paths.is_empty() => {
                let hashes = word(data, 4)?;
                let answers =
                    hashes <= 32 && (word(data, 0)? != 1 || paths.iter().all(|p| p.is_ascii()));
                answers.then(|| PathProbe {
                    index: i.start,
                    filters: b.start + 12,
                    hashes,
                    keys: paths.iter().map(|path| bloom_hashes(path)).collect(),
                })
            }
            _ => None,
        };
        let mut layer = WalkLayer {
            raw,
            hash,
            checksum,
            start,
            end,
            fan,
            names: names.start,
            data: data.start,
            offsets: offsets.map(|r| r.start),
            wide: wide.unwrap_or_default(),
            octopus: Default::default(),
            probe,
            bloom: bloom_ranges,
        };
        layer.check_edges(get(b"EDGE").unwrap_or_default())?;
        self.layers.push(layer);
        Ok(())
    }

    // A strict recurrence proves acyclicity in file order. Mixed chains
    // lacking lower dates and v1 saturation ties need iterative evaluation.
    fn validate_generations(&self) -> Result<(), Error> {
        let mut missing_dates = false;
        // Levels and dates by position. Decoding a layer in file order first
        // keeps the scattered parent lookups below to one dense table.
        let mut rows: Vec<(u64, u64)> = vec![(0, 0); self.len()];
        for layer in &self.layers {
            if layer.offsets.is_none() {
                missing_dates = true;
            } else if missing_dates {
                return self.validate_iteratively();
            }
            in_order(&mut rows[layer.start..layer.end], |first, chunk| {
                for (row, slot) in (first..).zip(chunk) {
                    *slot = (layer.level(row), layer.date(row)?);
                }
                Ok(())
            })
            .into_iter()
            .collect::<Result<(), _>>()?;
            let known = &rows[..layer.end];
            // Each row depends only on stored values, so ranges are
            // independent. The first finding in file order decides.
            for tied in in_order(&mut vec![(); layer.end - layer.start], |first, chunk| {
                layer.check_generations(first..first + chunk.len(), known)
            }) {
                if tied? {
                    return self.validate_iteratively();
                }
            }
        }
        Ok(())
    }

    fn validate_iteratively(&self) -> Result<(), Error> {
        let mut base = Graph::default();
        for l in &self.layers {
            let decoded = base.decode_body(
                l.hash,
                &l.raw[..l.raw.len() - l.hash.byte_len()],
                l.checksum,
            )?;
            base.layers.push(decoded.layer);
            base.levels.extend(decoded.levels);
            base.corrected.extend(decoded.corrected);
        }
        Ok(())
    }

    pub(crate) fn len(&self) -> usize {
        self.layers.last().map_or(0, |l| l.end)
    }
    pub(crate) fn position(&self, id: Oid) -> Option<u32> {
        self.layers.iter().rev().find_map(|l| l.position(id))
    }
    fn local(&self, pos: u32) -> (&WalkLayer, usize) {
        // The oldest layer typically covers almost all positions.
        if let Some(first) = self.layers.first()
            && (pos as usize) < first.end
        {
            return (first, pos as usize);
        }
        let i = self.layers.partition_point(|l| l.end <= pos as usize);
        let l = &self.layers[i];
        (l, pos as usize - l.start)
    }
    pub(crate) fn sort_by_id(&self, positions: &mut [u32]) {
        if self.layers.len() == 1 {
            positions.sort_unstable();
        } else {
            // Each layer is already in OID order. Preserve these sorted
            // runs and compare full IDs only for ties in the first word.
            let mut keys: Vec<_> = positions
                .iter()
                .map(|&pos| {
                    let (layer, row) = self.local(pos);
                    (
                        be(&layer.raw, layer.names + row * layer.hash.byte_len()),
                        pos,
                    )
                })
                .collect();
            keys.sort_by(|&(a, i), &(b, j)| a.cmp(&b).then_with(|| self.id(i).cmp(&self.id(j))));
            for (out, (_, pos)) in positions.iter_mut().zip(keys) {
                *out = pos;
            }
        }
    }
    pub(crate) fn id(&self, pos: u32) -> Oid {
        let (l, i) = self.local(pos);
        match l.hash {
            HashKind::Sha1 => Oid::Sha1(l.names().as_chunks::<20>().0[i]),
            HashKind::Sha256 => Oid::Sha256(l.names().as_chunks::<32>().0[i]),
        }
    }
    pub(crate) fn unchanged(&self, pos: u32) -> bool {
        let (l, i) = self.local(pos);
        l.unchanged(i)
    }
    /// Topological level. Unlike [`Self::generation`], this is only a table
    /// read, so a walk beside [`Self::verify_deferred`] may use it.
    pub(crate) fn level(&self, pos: u32) -> u64 {
        let (l, i) = self.local(pos);
        l.level(i)
    }
    /// Corrected commit date, or the topological level where a layer has
    /// none. Either ranks a child above its parents. Unlike
    /// [`Self::generation`], a walk beside [`Self::verify_deferred`] may use
    /// it, since damage is an error here.
    pub(crate) fn rank(&self, pos: u32) -> Result<u64, Error> {
        let (l, i) = self.local(pos);
        if self.uses_v2 {
            l.date(i)
        } else {
            Ok(l.level(i))
        }
    }
    pub(crate) fn time(&self, pos: u32) -> i64 {
        let (l, i) = self.local(pos);
        l.time(i) as i64
    }
    pub(crate) fn tree(&self, pos: u32) -> Result<Oid, Error> {
        let (l, i) = self.local(pos);
        let end = l.record(i);
        Ok(Oid::from_bytes(
            l.hash,
            &l.raw[end - l.hash.byte_len()..end],
        )?)
    }
    pub(crate) fn parents(&self, pos: u32) -> Parents<'_> {
        let (l, i) = self.local(pos);
        l.parents(i)
    }
    pub(crate) fn uses_v2(&self) -> bool {
        self.uses_v2
    }
    /// [`Self::generation`] for a graph whose deferred checks may still fail.
    pub(crate) fn unproven_generation(&self, pos: u32) -> Result<u64, Error> {
        let (l, i) = self.local(pos);
        if self.uses_v2 {
            l.date(i)
        } else {
            Ok(l.level(i))
        }
    }
    pub(crate) fn generation(&self, pos: u32) -> u64 {
        let (l, i) = self.local(pos);
        if self.uses_v2 {
            // The immutable snapshot passed validate_generations, including
            // every overflow index and checked date sum.
            l.date(i).unwrap_or_else(|_| unreachable!("validated date"))
        } else {
            l.level(i)
        }
    }
}
