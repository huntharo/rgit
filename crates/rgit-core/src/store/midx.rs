//! Chunk-based multi-pack indexes, versions 1 and 2 (gitformat-pack).
use std::{
    collections::{BTreeMap, BTreeSet},
    ops::Range,
};

use rgit_kernel::commit_graph::{append_chunks, fanout, hash_version};

use crate::fsx::Anchor;

use super::{
    Error, HashKind, Oid,
    bitmap::Layout,
    odb::PackInventory,
    pack::{
        LARGE, PACK_HEADER, find_oid, object_count, oids_with_prefix, validate_oids, verify_index,
        wide, word,
    },
};

pub(crate) struct Midx {
    raw: Vec<u8>,
    fanout: Range<usize>,
    oids: Range<usize>,
    locations: Range<usize>,
    large: Option<Range<usize>>,
    reverse: Option<Range<usize>>,
    bitmap_ranges: Option<Range<usize>>,
    pub(super) names: Vec<Vec<u8>>,
}

impl Midx {
    pub(crate) fn pack_names(&self) -> &[Vec<u8>] {
        &self.names
    }

    /// Verify the common four-chunk layout in one sequential pass for a
    /// single graph tip. Keep only the matching location. Other layouts,
    /// including large offsets and bitmap chunks, use the general reader.
    pub(super) fn stream_find(
        dir: &Anchor,
        target: Oid,
        pack_limit: usize,
    ) -> Result<Option<(Vec<u8>, u64)>, Error> {
        use std::io::Read;
        let hash = target.kind();
        let width = hash.byte_len();
        let (mut file, meta) = dir.open_read(b"multi-pack-index")?;
        if meta.len > super::odb::PACK_INDEX_LIMIT as u64 {
            return Err(Error::Limit("repository file size"));
        }
        let mut digest = super::loose::Checksum::new(hash);
        let mut read = |buf: &mut [u8]| -> Result<(), Error> {
            file.read_exact(buf)?;
            digest.update(buf);
            Ok(())
        };
        let mut header = [0; 72];
        read(&mut header)?;
        if &header[..4] != b"MIDX"
            || !matches!(header[4], 1 | 2)
            || header[5..8] != [hash_version(hash), 4, 0]
        {
            return Ok(None);
        }
        let packs = word(&header, 8)? as usize;
        if packs > pack_limit {
            return Err(Error::Limit("pack count"));
        }
        let mut starts = [0; 5];
        for (i, name) in [b"PNAM", b"OIDF", b"OIDL", b"OOFF", &[0; 4]]
            .iter()
            .enumerate()
        {
            let at = 12 + i * 12;
            if &header[at..at + 4] != *name {
                return Ok(None);
            }
            starts[i] = wide(&header, at + 4)?;
        }
        let [names, fan, ids, locations, end] = starts;
        if names != header.len() as u64
            || fan < names
            || fan > names + (packs * 80 + 3) as u64
            || ids != fan + 1024
            || end != meta.len.saturating_sub(width as u64)
        {
            return Ok(None);
        }
        let mut raw = vec![0; (fan - names) as usize];
        read(&mut raw)?;
        let names = parse_names(&raw, packs, header[4], &mut 0)?;
        if !names.iter().all(|name| valid_idx(name, hash)) {
            return Err(Error::Malformed("multi-pack-index pack name"));
        }
        let mut fanout = [0; 1024];
        read(&mut fanout)?;
        let count = object_count(&fanout)?;
        if locations != ids + count as u64 * width as u64 || end != locations + count as u64 * 8 {
            return Ok(None);
        }
        let mut buffer = vec![0; 8192 * width];
        let mut counts = [0u32; 256];
        let mut previous = [0u8; 32];
        let mut found = None;
        for start in (0..count).step_by(8192) {
            let block = &mut buffer[..(count - start).min(8192) * width];
            read(block)?;
            for (i, id) in block.chunks_exact(width).enumerate() {
                if start + i > 0 && &previous[..width] >= id {
                    return Err(Error::Malformed("object index OID ordering"));
                }
                previous[..width].copy_from_slice(id);
                counts[id[0] as usize] += 1;
                if id == target.as_bytes() {
                    found = Some(start + i);
                }
            }
        }
        let mut total = 0;
        for (i, n) in counts.into_iter().enumerate() {
            total += n;
            if word(&fanout, i * 4)? != total {
                return Err(Error::Malformed("object index fanout"));
            }
        }
        let mut hit = None;
        for start in (0..count).step_by(8192) {
            let block = &mut buffer[..(count - start).min(8192) * 8];
            read(block)?;
            for (i, record) in block.as_chunks::<8>().0.iter().enumerate() {
                let slot = word(record, 0)? as usize;
                let offset = u64::from(word(record, 4)?);
                if slot >= packs || offset < PACK_HEADER {
                    return Err(Error::Malformed("multi-pack-index object location"));
                }
                if found == Some(start + i) {
                    hit = Some((names[slot].clone(), offset));
                }
            }
        }
        let mut trailer = [0; 32];
        file.read_exact(&mut trailer[..width])?;
        if digest.finish()?.as_bytes() != &trailer[..width] || file.read(&mut [0])? != 0 {
            return Err(Error::Checksum("object index"));
        }
        Ok(hit)
    }

    pub(crate) fn parse(kind: HashKind, raw: Vec<u8>, pack_limit: usize) -> Result<Self, Error> {
        let body = verify_index(kind, &raw)?;
        let &[
            b'M',
            b'I',
            b'D',
            b'X',
            version,
            hash,
            chunk_count,
            bases,
            ..,
        ] = body
        else {
            return Err(Error::Malformed("multi-pack-index header"));
        };
        if !matches!(version, 1 | 2) || bases != 0 {
            return Err(Error::Unsupported(
                "multi-pack-index version or base indexes",
            ));
        }
        if !matches!((kind, hash), (HashKind::Sha1, 1) | (HashKind::Sha256, 2)) {
            return Err(Error::Malformed("multi-pack-index hash type"));
        }
        let packs = word(body, 8)? as usize;
        if packs > pack_limit {
            return Err(Error::Limit("pack count"));
        }
        let chunk_count = usize::from(chunk_count);
        let table_end = 12 + (chunk_count + 1) * 12;
        let table = body
            .get(12..table_end)
            .ok_or(Error::Malformed("multi-pack-index chunk table"))?;
        let mut chunks = BTreeMap::new();
        let mut expected = table_end;
        for row in 0..chunk_count {
            let at = row * 12;
            let id = word(table, at)?;
            let start = usize::try_from(wide(table, at + 4)?)
                .map_err(|_| Error::Malformed("multi-pack-index offset"))?;
            let end = usize::try_from(wide(table, at + 16)?)
                .map_err(|_| Error::Malformed("multi-pack-index offset"))?;
            if id == 0
                || start != expected
                || end < start
                || end > body.len()
                || chunks.insert(id, start..end).is_some()
            {
                return Err(Error::Malformed("multi-pack-index chunk boundaries"));
            }
            expected = end;
        }
        if expected != body.len() || word(table, chunk_count * 12)? != 0 {
            return Err(Error::Malformed("multi-pack-index chunk terminator"));
        }
        let require = |name| {
            chunks
                .get(&u32::from_be_bytes(name))
                .cloned()
                .ok_or(Error::Malformed("missing multi-pack-index chunk"))
        };
        let mut name_work = 0;
        let names = parse_names(&body[require(*b"PNAM")?], packs, version, &mut name_work)?;
        let fanout = require(*b"OIDF")?;
        let oids = require(*b"OIDL")?;
        let count = object_count(&body[fanout.clone()])?;
        validate_oids(&body[fanout.clone()], &body[oids.clone()], kind.byte_len())?;
        let locations = require(*b"OOFF")?;
        let offsets = &body[locations.clone()];
        if Some(offsets.len()) != count.checked_mul(8) {
            return Err(Error::Malformed("multi-pack-index OOFF size"));
        }
        let large = chunks
            .get(&u32::from_be_bytes(*b"LOFF"))
            .map(|range| &body[range.clone()]);
        if large.is_some_and(|large| large.len() % 8 != 0 || large.len() / 8 > count) {
            return Err(Error::Malformed("multi-pack-index LOFF size"));
        }
        let mut used_large = vec![false; large.map_or(0, |data| data.len() / 8)];
        for record in offsets.as_chunks::<8>().0 {
            let pack = word(record, 0)? as usize;
            let offset = word(record, 4)?;
            let offset = if let Some(large) = large.filter(|_| offset & LARGE != 0) {
                let index = (offset & !LARGE) as usize;
                let used = used_large
                    .get_mut(index)
                    .ok_or(Error::Malformed("multi-pack-index large offset index"))?;
                if std::mem::replace(used, true) {
                    return Err(Error::Malformed(
                        "duplicate multi-pack-index large offset index",
                    ));
                }
                wide(large, index * 8)?
            } else {
                u64::from(offset)
            };
            if pack >= packs || offset < PACK_HEADER {
                return Err(Error::Malformed("multi-pack-index object location"));
            }
        }
        if used_large.contains(&false) {
            return Err(Error::Malformed("unused multi-pack-index large offset"));
        }
        let reverse = chunks.get(&u32::from_be_bytes(*b"RIDX")).cloned();
        let bitmap_ranges = chunks.get(&u32::from_be_bytes(*b"BTMP")).cloned();
        Ok(Self {
            raw,
            fanout,
            oids,
            locations,
            large: chunks.get(&u32::from_be_bytes(*b"LOFF")).cloned(),
            reverse,
            bitmap_ranges,
            names,
        })
    }

    pub(crate) fn bitmap_layout(
        &self,
        hash: HashKind,
        pack: &Anchor,
        checksum: Oid,
    ) -> Result<Option<Layout>, Error> {
        let external;
        let reverse = if let Some(range) = &self.reverse {
            &self.raw[range.clone()]
        } else {
            let name = format!("multi-pack-index-{}.rev", crate::ObjectId::from(checksum));
            let Some(raw) =
                super::read_optional(pack, name.as_bytes(), super::odb::PACK_INDEX_LIMIT)?
            else {
                return Ok(None);
            };
            external = raw;
            let data = verify_index(hash, &external)?;
            let (header, body) = data
                .split_at_checked(12)
                .ok_or(Error::Malformed("MIDX reverse index"))?;
            let end = body
                .len()
                .checked_sub(hash.byte_len())
                .ok_or(Error::Malformed("MIDX reverse index"))?;
            if &header[..8] != b"RIDX\0\0\0\x01"
                || word(header, 8)? != u32::from(hash_version(hash))
                || &body[end..] != checksum.as_bytes()
            {
                return Err(Error::Malformed("MIDX reverse index"));
            }
            &body[..end]
        };
        if reverse.len() != self.locations.len() / 8 * 4 {
            return Err(Error::Malformed("MIDX reverse index length"));
        }
        let mut seen = vec![false; self.locations.len() / 8];
        let mut order = Vec::with_capacity(seen.len());
        let mut ranges = vec![(0, 0); self.names.len()];
        let mut previous = None;
        for entry in reverse.as_chunks::<4>().0 {
            let row = word(entry, 0)? as usize;
            let slot = seen
                .get_mut(row)
                .ok_or(Error::Malformed("MIDX reverse index position"))?;
            if std::mem::replace(slot, true) {
                return Err(Error::Malformed("duplicate MIDX reverse index position"));
            }
            let (pack, offset) = self.location(row)?;
            let (start, count) = &mut ranges[pack];
            if *count == 0 {
                *start = order.len();
            } else if !previous
                .is_some_and(|(prior, prior_offset)| prior == pack && prior_offset < offset)
            {
                return Err(Error::Malformed("MIDX reverse index pack order"));
            }
            *count += 1;
            previous = Some((pack, offset));
            order.push(row);
        }
        if let Some(range) = &self.bitmap_ranges {
            let data = &self.raw[range.clone()];
            if data.len() != ranges.len() * 8 {
                return Err(Error::Malformed("MIDX bitmap pack ranges"));
            }
            for ((start, count), row) in ranges.into_iter().zip(data.as_chunks::<8>().0) {
                if word(row, 4)? as usize != count || count != 0 && word(row, 0)? as usize != start
                {
                    return Err(Error::Malformed("MIDX bitmap pack ranges"));
                }
            }
        }
        let ids = self.raw[self.oids.clone()]
            .chunks_exact(hash.byte_len())
            .map(|id| Oid::from_bytes(hash, id))
            .collect::<Result<Vec<_>, _>>()?;
        Ok(Some(Layout::midx(ids, order)))
    }

    pub(super) fn with_prefix<'a>(
        &'a self,
        hash: HashKind,
        prefix: &'a [u8],
        digits: usize,
    ) -> impl Iterator<Item = Result<Oid, Error>> + 'a {
        oids_with_prefix(hash, &self.raw[self.oids.clone()], prefix, digits)
    }

    // The complete OOFF and LOFF chunks were checked at parse time.
    // Reuse the immutable bytes instead of expanding every pair to 16 bytes.
    fn location(&self, row: usize) -> Result<(usize, u64), Error> {
        let offsets = &self.raw[self.locations.clone()];
        let slot = word(offsets, row * 8)? as usize;
        let value = word(offsets, row * 8 + 4)?;
        let offset = if let Some(range) = &self.large
            && value & LARGE != 0
        {
            wide(&self.raw[range.clone()], (value & !LARGE) as usize * 8)?
        } else {
            u64::from(value)
        };
        Ok((slot, offset))
    }

    pub(super) fn find(&self, oid: Oid) -> Result<Option<(usize, u64)>, Error> {
        let row = find_oid(
            &self.raw[self.fanout.clone()],
            &self.raw[self.oids.clone()],
            oid,
        )?;
        row.map(|row| self.location(row)).transpose()
    }

    pub(super) fn validate_inventory(
        &self,
        hash: HashKind,
        packs: &PackInventory,
    ) -> Result<(), Error> {
        Self::validate_layers(std::slice::from_ref(self), hash, packs)
    }

    pub(super) fn validate_layers(
        layers: &[Self],
        hash: HashKind,
        packs: &PackInventory,
    ) -> Result<(), Error> {
        let mut indexed_ids = BTreeSet::new();
        for layer in layers {
            layer.validate_locations(hash, packs, &mut indexed_ids)?;
        }
        // Later packs may repeat objects already covered by an older layer.
        for name in layers.iter().flat_map(|layer| &layer.names) {
            let rows = packs
                .get(name)
                .ok_or(Error::Malformed("MIDX pack has no index"))?;
            if rows.keys().any(|id| !indexed_ids.contains(id)) {
                return Err(Error::Malformed("object absent from MIDX"));
            }
        }
        Ok(())
    }

    fn validate_locations(
        &self,
        hash: HashKind,
        packs: &PackInventory,
        indexed_ids: &mut BTreeSet<Oid>,
    ) -> Result<(), Error> {
        let selected = self.raw[self.oids.clone()].chunks_exact(hash.byte_len());
        for (row, id) in selected.enumerate() {
            let (slot, offset) = self.location(row)?;
            let id = Oid::from_bytes(hash, id)?;
            if packs.get(&self.names[slot]).and_then(|rows| rows.get(&id)) != Some(&offset) {
                return Err(Error::Malformed("MIDX disagrees with pack index"));
            }
            indexed_ids.insert(id);
        }
        Ok(())
    }
}

pub(super) fn valid_idx(name: &[u8], kind: HashKind) -> bool {
    name.strip_prefix(b"pack-")
        .and_then(|rest| rest.strip_suffix(b".idx"))
        .is_some_and(|hex| super::oid_from_hex(kind, hex).is_ok())
}

fn parse_names(
    mut bytes: &[u8],
    count: usize,
    version: u8,
    duplicate_work: &mut usize,
) -> Result<Vec<Vec<u8>>, Error> {
    let mut names: Vec<Vec<u8>> = Vec::with_capacity(count);
    let mut seen = BTreeSet::new();
    for _ in 0..count {
        let end = bytes
            .iter()
            .position(|&b| b == 0)
            .ok_or(Error::Malformed("multi-pack-index pack name"))?;
        let name = &bytes[..end];
        *duplicate_work += 1;
        if name.is_empty()
            || !seen.insert(name)
            || (version == 1 && names.last().is_some_and(|prev| prev.as_slice() >= name))
        {
            return Err(Error::Malformed("multi-pack-index pack name order"));
        }
        names.push(name.to_vec());
        bytes = &bytes[end + 1..];
    }
    if bytes.len() > 3 || bytes.iter().any(|&b| b != 0) {
        return Err(Error::Malformed("multi-pack-index pack name padding"));
    }
    Ok(names)
}

pub(crate) fn encode(hash: HashKind, packs: &PackInventory) -> Result<Vec<u8>, Error> {
    encode_version(hash, packs, 1, None)
}

pub(crate) fn encode_v2(hash: HashKind, packs: &PackInventory) -> Result<Vec<u8>, Error> {
    encode_version(hash, packs, 2, None)
}

pub(crate) fn encode_bitmapped(
    hash: HashKind,
    packs: &PackInventory,
    preferred: &[u8],
) -> Result<Vec<u8>, Error> {
    encode_version(hash, packs, 1, Some(preferred))
}

fn encode_version(
    hash: HashKind,
    packs: &PackInventory,
    version: u8,
    preferred: Option<&[u8]>,
) -> Result<Vec<u8>, Error> {
    let mut locations = BTreeMap::new();
    let mut names = Vec::new();
    for ((name, rows), slot) in packs.iter().zip(0u32..) {
        names.extend_from_slice(name);
        names.push(0);
        for (&oid, &offset) in rows {
            if preferred == Some(name.as_slice()) {
                locations.insert(oid, (slot, offset));
            } else {
                locations.entry(oid).or_insert((slot, offset));
            }
        }
    }
    names.resize(names.len().next_multiple_of(4), 0);
    let oids = locations
        .keys()
        .flat_map(|oid| oid.as_bytes().iter().copied())
        .collect::<Vec<_>>();
    let fan = fanout(&oids, hash.byte_len())?;
    let use_large = locations
        .values()
        .any(|&(_, offset)| offset > u64::from(u32::MAX));
    let mut offsets = Vec::new();
    let mut large = Vec::new();
    for &(slot, offset) in locations.values() {
        offsets.extend_from_slice(&slot.to_be_bytes());
        let value = if use_large && offset >= (1 << 31) {
            let row = (large.len() / 8) as u32;
            large.extend_from_slice(&offset.to_be_bytes());
            row | (1 << 31)
        } else {
            offset as u32
        };
        offsets.extend_from_slice(&value.to_be_bytes());
    }
    let mut chunks = vec![
        (*b"PNAM", names.as_slice()),
        (*b"OIDF", fan.as_slice()),
        (*b"OIDL", oids.as_slice()),
        (*b"OOFF", offsets.as_slice()),
    ];
    if use_large {
        chunks.push((*b"LOFF", large.as_slice()));
    }
    let mut reverse = Vec::new();
    let mut bitmapped = Vec::new();
    if let Some(preferred) = preferred {
        let preferred = packs
            .keys()
            .position(|name| name == preferred)
            .ok_or(Error::Malformed("preferred bitmap pack"))? as u32;
        let mut order: Vec<_> = locations.values().copied().enumerate().collect();
        order.sort_unstable_by_key(|&(_, (slot, offset))| (slot != preferred, slot, offset));
        let mut ranges = vec![(0u32, 0u32); packs.len()];
        for (position, (row, (slot, _))) in order.into_iter().enumerate() {
            reverse.extend_from_slice(&(row as u32).to_be_bytes());
            let (start, count) = &mut ranges[slot as usize];
            if *count == 0 {
                *start = position as u32;
            }
            *count += 1;
        }
        for (start, count) in ranges {
            bitmapped.extend_from_slice(&start.to_be_bytes());
            bitmapped.extend_from_slice(&count.to_be_bytes());
        }
        chunks.push((*b"RIDX", reverse.as_slice()));
        chunks.push((*b"BTMP", bitmapped.as_slice()));
    }
    let mut out = vec![
        b'M',
        b'I',
        b'D',
        b'X',
        version,
        hash_version(hash),
        chunks.len() as u8,
        0,
    ];
    out.extend_from_slice(&(packs.len() as u32).to_be_bytes());
    append_chunks(&mut out, &chunks);
    if out.len() + hash.byte_len() > super::odb::PACK_INDEX_LIMIT {
        return Err(Error::Limit("multi-pack-index size"));
    }
    let checksum = super::loose::checksum(hash, out.as_slice())?;
    out.extend_from_slice(checksum.as_bytes());
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn midx_large_table_encodes_all_high_bit_offsets_when_present() -> Result<(), Error> {
        for hash in [HashKind::Sha1, HashKind::Sha256] {
            let first = Oid::from_bytes(hash, &[1; 32][..hash.byte_len()])?;
            let second = Oid::from_bytes(hash, &[2; 32][..hash.byte_len()])?;
            let offsets = [(first, (1 << 31) + 7), (second, (1 << 32) + 9)];
            let name = format!("pack-{}.idx", crate::ObjectId::from(first)).into_bytes();
            let inventory = BTreeMap::from([(name, BTreeMap::from(offsets))]);
            let raw = encode(hash, &inventory)?;
            let midx = Midx::parse(hash, raw, 96)?;
            for (id, offset) in offsets {
                assert_eq!(midx.find(id)?, Some((0, offset)));
            }
        }
        Ok(())
    }

    fn names(count: usize) -> Vec<u8> {
        let mut bytes = Vec::new();
        for index in 0..count {
            bytes.extend_from_slice(format!("pack-{index:04}.idx").as_bytes());
            bytes.push(0);
        }
        bytes
    }

    fn work(count: usize) -> usize {
        let bytes = names(count);
        let mut work = 0;
        let Ok(parsed) = parse_names(&bytes, count, 2, &mut work) else {
            panic!("valid v2 pack names were rejected");
        };
        assert_eq!(parsed.len(), count);
        work
    }

    #[test]
    fn v2_pack_name_validation_has_a_subquadratic_work_budget() {
        let small = work(10);
        let large = work(100);
        let huge = work(1_000);
        assert!(
            large <= small.saturating_mul(20).max(100),
            "10x names performed {large} duplicate checks after {small}"
        );
        assert!(
            huge <= large.saturating_mul(20),
            "10x names performed {huge} duplicate checks after {large}"
        );
    }
}
