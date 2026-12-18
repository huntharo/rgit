//! Keep wire-format chunks in a private snapshot. The full graph decoder
//! remains available for maintenance and verification.
use super::*;
use rgit_kernel::commit_graph::{
    checked_layer_end, clamp_level, direct_parent, index_high, select_offset,
};

#[derive(Default)]
pub(crate) struct WalkGraph {
    layers: Vec<WalkLayer>,
    uses_v2: bool,
}

struct WalkLayer {
    raw: crate::fsx::Snapshot,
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
    unchanged: BitSet,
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
                .ok_or(Error::Malformed("commit-graph GDO2 position"))?;
            wide(&self.raw[self.wide.clone()], at)?
        } else {
            0
        };
        self.time(row)
            .checked_add(select_offset(value.into(), overflow))
            .ok_or(Error::GenerationMismatch(
                "commit-graph corrected commit date",
            ))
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

    /// Evaluate one path while each layer is in memory. Ordinary history
    /// walks need no per-row Bloom result.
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
        let mut graph = Self::default();
        if let Some(raw) = objects.snapshot(GRAPH)? {
            graph.append(raw, hash, None, paths)?;
        } else if let Some(chain) = read_optional(objects, CHAIN, 128 * MAX_LAYERS)? {
            for id in parse_chain(hash, &chain)? {
                let raw = objects
                    .snapshot(&layer_path(id))?
                    .ok_or(Error::Malformed("missing commit-graph chain layer"))?;
                graph.append(raw, hash, Some(id), paths)?;
            }
        } else {
            return Ok(None);
        }
        graph.uses_v2 = graph.layers.iter().all(|l| l.offsets.is_some());
        graph.validate_generations()?;
        Ok(Some(graph))
    }

    pub(crate) fn load_for_count(objects: &Anchor, hash: HashKind) -> Result<Option<Self>, Error> {
        Self::load(objects, hash)
    }

    fn append(
        &mut self,
        raw: crate::fsx::Snapshot,
        hash: HashKind,
        expected: Option<Oid>,
        paths: &[&[u8]],
    ) -> Result<(), Error> {
        let width = hash.byte_len();
        let start = self.len();
        let (chunks, checksum) = Graph::with_checksum(hash, &raw, expected, |body, checksum| {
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
            if self.layers.iter().any(|l| match hash {
                HashKind::Sha1 => overlaps(l.names().as_chunks::<20>().0, ids.as_chunks::<20>().0),
                HashKind::Sha256 => {
                    overlaps(l.names().as_chunks::<32>().0, ids.as_chunks::<32>().0)
                }
            }) {
                return Err(Error::Malformed("duplicate commit-graph commit"));
            }
            Ok((chunks, checksum))
        })?;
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
        let idx = get(b"BIDX").map(|r| &raw[r]);
        let bloom = get(b"BDAT").map(|r| &raw[r]);
        verify_bloom(idx, bloom, count)?;
        let unchanged = match (paths.is_empty(), idx, bloom) {
            (false, Some(i), Some(b)) => bloom_misses_all(paths, i, b)?,
            _ => BitSet::default(),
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
            unchanged,
        };
        layer.check_edges(get(b"EDGE").unwrap_or_default())?;
        self.layers.push(layer);
        Ok(())
    }

    // A strict recurrence proves acyclicity in file order. Mixed chains
    // lacking lower dates and v1 saturation ties need iterative evaluation.
    fn validate_generations(&self) -> Result<(), Error> {
        let mut missing_dates = false;
        for layer in &self.layers {
            if layer.offsets.is_none() {
                missing_dates = true;
            } else if missing_dates {
                return self.validate_iteratively();
            }
            for i in 0..layer.end - layer.start {
                let mut level = 0;
                let mut date = 0;
                for &parent in layer.parents(i).iter() {
                    // Edges within the current layer need no chain search.
                    let (p, j) = if (parent as usize) >= layer.start {
                        (layer, parent as usize - layer.start)
                    } else {
                        self.local(parent)
                    };
                    level = level.max(p.level(j));
                    if layer.offsets.is_some() {
                        date = date.max(p.date(j)?);
                    }
                }
                if layer.level(i) != clamp_level(level + 1, MAX_LEVEL) {
                    return Err(Error::GenerationMismatch("commit-graph generation number"));
                }
                if layer.offsets.is_some() {
                    if corrected_date(date, layer.time(i)).ok() != Some(layer.date(i)?) {
                        return Err(Error::GenerationMismatch(
                            "commit-graph corrected commit date",
                        ));
                    }
                } else if level == MAX_LEVEL {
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
        l.unchanged.contains(i as u32)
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
