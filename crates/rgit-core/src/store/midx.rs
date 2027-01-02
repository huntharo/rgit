//! Chunk-based multi-pack indexes, versions 1 and 2 (gitformat-pack).
pub(crate) mod point;
pub(crate) use point::PointMidx;

use std::{
    collections::{BTreeMap, BTreeSet},
    ops::Range,
};

use rgit_kernel::commit_graph::{append_chunks, fanout, hash_version};

use crate::fsx::Anchor;

use super::{
    Error, HashKind, ObjectKind, Oid,
    bitmap::{Layout, ewah::Bits},
    odb::{ObjectDatabase, PackInventory, ReadSession},
    pack::{
        LARGE, PACK_HEADER, find_oid, object_count, oids_with_prefix, validate_oids, verify_index,
        wide, word,
    },
};

pub(crate) fn read(
    dir: &Anchor,
    name: &[u8],
    hash: HashKind,
    limit: usize,
) -> Result<Option<Vec<u8>>, Error> {
    super::pack::read_metadata(dir, name, limit, |header, len| {
        let chunks = header[6] as usize;
        let table_end = 12 + (chunks + 1) * 12;
        if &header[..4] != b"MIDX"
            || !matches!(header[4], 1 | 2)
            || header[5] != hash_version(hash)
            || header[7] != 0
            || word(header, 8)? as usize > super::odb::PACK_LIMIT
            || chunks < 4
            || wide(header, 16)? != table_end as u64
            || wide(header, table_end - 8)? != len - hash.byte_len() as u64
        {
            return Err(Error::Malformed("multi-pack-index header"));
        }
        let mut count = None;
        let mut offsets = None;
        for at in (12..table_end - 12).step_by(12) {
            let size = wide(header, at + 16)?
                .checked_sub(wide(header, at + 4)?)
                .ok_or(Error::Malformed("multi-pack-index chunk boundaries"))?;
            match &header[at..at + 4] {
                b"OIDL" => count = Some(size / hash.byte_len() as u64),
                b"OOFF" => offsets = Some(size),
                _ => {}
            }
        }
        if !count
            .is_some_and(|n| n <= super::pack::MAX_PACK_OBJECTS as u64 && offsets == Some(n * 8))
        {
            return Err(Error::Malformed("multi-pack-index object tables"));
        }
        Ok(())
    })
}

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

    pub(crate) fn object_count(&self) -> usize {
        self.locations.len() / 8
    }

    pub(super) fn oid_bytes(&self) -> &[u8] {
        &self.raw[self.oids.clone()]
    }

    pub(super) fn parse_names_checked(
        bytes: &[u8],
        count: usize,
        version: u8,
        hash: HashKind,
    ) -> Result<Vec<Vec<u8>>, Error> {
        let names = parse_names(bytes, count, version, &mut 0)?;
        if !names.iter().all(|name| valid_midx_idx(name, hash)) {
            return Err(Error::Malformed("multi-pack-index pack name"));
        }
        Ok(names)
    }

    pub(crate) fn oids(&self, hash: HashKind) -> Result<Vec<Oid>, Error> {
        self.raw[self.oids.clone()]
            .chunks_exact(hash.byte_len())
            .map(|id| Ok(Oid::from_bytes(hash, id)?))
            .collect()
    }

    /// Decode this layer's `RIDX` chunk as local OID-table row indices in bitmap
    /// order, subtracting `base_objects` from each global entry.
    pub(crate) fn reverse_order_with_base(
        &self,
        base_objects: usize,
    ) -> Result<Option<Vec<usize>>, Error> {
        let Some(range) = &self.reverse else {
            return Ok(None);
        };
        let reverse = &self.raw[range.clone()];
        let count = self.object_count();
        if reverse.len() != count * 4 {
            return Err(Error::Malformed("MIDX reverse index length"));
        }
        let mut seen = vec![false; count];
        let mut order = Vec::with_capacity(count);
        for entry in reverse.as_chunks::<4>().0 {
            let global_row = word(entry, 0)? as usize;
            let row = global_row
                .checked_sub(base_objects)
                .ok_or(Error::Malformed("MIDX reverse index position"))?;
            let slot = seen
                .get_mut(row)
                .ok_or(Error::Malformed("MIDX reverse index position"))?;
            if std::mem::replace(slot, true) {
                return Err(Error::Malformed("duplicate MIDX reverse index position"));
            }
            order.push(row);
        }
        Ok(Some(order))
    }

    /// Check that the optional accelerator adds no unique pack. Do not
    /// use its OID or offset tables for a physical-index lookup.
    pub(super) fn covered_by_indexes(
        dir: &Anchor,
        hash: HashKind,
        indexes: &BTreeSet<&[u8]>,
    ) -> Result<bool, Error> {
        use std::io::Read;
        let (mut file, meta) = dir.open_read(b"multi-pack-index")?;
        let mut header = [0; 36];
        file.read_exact(&mut header)?;
        if &header[..4] != b"MIDX"
            || !matches!(header[4], 1 | 2)
            || header[5] != hash_version(hash)
            || header[7] != 0
            || &header[12..16] != b"PNAM"
            || meta.len > super::pack::MAX_POSITIONAL_INDEX_BYTES
        {
            return Ok(false);
        }
        let count = word(&header, 8)? as usize;
        let start = wide(&header, 16)?;
        let end = wide(&header, 28)?;
        if header[6] == 0
            || count > indexes.len()
            || start != 24 + 12 * u64::from(header[6])
            || end < start
            || end - start > (count * 80 + 3) as u64
            || end > meta.len
        {
            return Ok(false);
        }
        let mut bytes = vec![0; end as usize - header.len()];
        file.read_exact(&mut bytes)?;
        let names = parse_names(
            &bytes[start as usize - header.len()..],
            count,
            header[4],
            &mut 0,
        )?;
        Ok(names.iter().all(|name| indexes.contains(name.as_slice())))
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
        if !names.iter().all(|name| valid_midx_idx(name, hash)) {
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
        let mut chunks: Vec<(u32, Range<usize>)> = Vec::with_capacity(chunk_count);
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
                || chunks.iter().any(|(existing, _)| *existing == id)
            {
                return Err(Error::Malformed("multi-pack-index chunk boundaries"));
            }
            chunks.push((id, start..end));
            expected = end;
        }
        if expected != body.len() || word(table, chunk_count * 12)? != 0 {
            return Err(Error::Malformed("multi-pack-index chunk terminator"));
        }
        let find_chunk = |name: [u8; 4]| -> Option<Range<usize>> {
            let target = u32::from_be_bytes(name);
            chunks
                .iter()
                .find_map(|(id, range)| (*id == target).then(|| range.clone()))
        };
        let require =
            |name| find_chunk(name).ok_or(Error::Malformed("missing multi-pack-index chunk"));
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
        let large_range = find_chunk(*b"LOFF");
        let large = large_range.as_ref().map(|range| &body[range.clone()]);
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
        let reverse = find_chunk(*b"RIDX");
        let bitmap_ranges = find_chunk(*b"BTMP");
        Ok(Self {
            raw,
            fanout,
            oids,
            locations,
            large: large_range,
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
        self.bitmap_order(hash, pack, checksum)?
            .map(|order| self.layout_for_order(hash, order))
            .transpose()
    }

    pub(super) fn bitmap_order(
        &self,
        hash: HashKind,
        pack: &Anchor,
        checksum: Oid,
    ) -> Result<Option<Vec<usize>>, Error> {
        let external;
        let reverse = if let Some(range) = &self.reverse {
            &self.raw[range.clone()]
        } else {
            let name = format!("multi-pack-index-{}.rev", crate::ObjectId::from(checksum));
            let Some(raw) =
                super::read_optional(pack, name.as_bytes(), super::pack::MAX_ROW_SIDECAR)?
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
        let count = self.locations.len() / 8;
        let mut seen = vec![false; count];
        let mut order = Vec::with_capacity(count);
        let mut ranges = vec![(0, 0); self.names.len()];
        let mut previous = None;
        let offsets_slice = &self.raw[self.locations.clone()];
        let large_slice = self.large.as_ref().map(|r| &self.raw[r.clone()]);
        for entry in reverse.as_chunks::<4>().0 {
            let row = u32::from_be_bytes(*entry) as usize;
            let slot = seen
                .get_mut(row)
                .ok_or(Error::Malformed("MIDX reverse index position"))?;
            if std::mem::replace(slot, true) {
                return Err(Error::Malformed("duplicate MIDX reverse index position"));
            }
            let rec = &offsets_slice[row * 8..row * 8 + 8];
            let pack = u32::from_be_bytes([rec[0], rec[1], rec[2], rec[3]]) as usize;
            let val = u32::from_be_bytes([rec[4], rec[5], rec[6], rec[7]]);
            let offset = if let Some(large) = large_slice.filter(|_| val & LARGE != 0) {
                wide(large, (val & !LARGE) as usize * 8)?
            } else {
                u64::from(val)
            };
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
        Ok(Some(order))
    }

    pub(super) fn layout_for_order(
        &self,
        hash: HashKind,
        order: Vec<usize>,
    ) -> Result<Layout, Error> {
        let ids = self.raw[self.oids.clone()]
            .chunks_exact(hash.byte_len())
            .map(|id| Oid::from_bytes(hash, id))
            .collect::<Result<Vec<_>, _>>()?;
        Ok(Layout::midx(ids, order))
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
    pub(super) fn location(&self, row: usize) -> Result<(usize, u64), Error> {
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
        let row = self.find_row(oid)?;
        row.map(|row| self.location(row)).transpose()
    }

    pub(crate) fn find_row(&self, oid: Oid) -> Result<Option<usize>, Error> {
        find_oid(
            &self.raw[self.fanout.clone()],
            &self.raw[self.oids.clone()],
            oid,
        )
    }

    pub(crate) fn checksum(&self, hash: HashKind) -> Result<Oid, Error> {
        let width = hash.byte_len();
        let start = self
            .raw
            .len()
            .checked_sub(width)
            .ok_or(Error::Malformed("multi-pack-index checksum"))?;
        Ok(Oid::from_bytes(hash, &self.raw[start..])?)
    }

    /// Name of the preferred pack recorded in `BTMP` (the pack whose bitmap
    /// range starts at position 0 with at least one object), if present.
    pub(crate) fn preferred_pack_name(&self) -> Result<Option<&[u8]>, Error> {
        let Some(range) = &self.bitmap_ranges else {
            return Ok(None);
        };
        let data = &self.raw[range.clone()];
        if data.len() != self.names.len() * 8 {
            return Err(Error::Malformed("MIDX bitmap pack ranges"));
        }
        for (name, row) in self.names.iter().zip(data.as_chunks::<8>().0) {
            let start = word(row, 0)?;
            let count = word(row, 4)?;
            if start == 0 && count > 0 {
                return Ok(Some(name.as_slice()));
            }
        }
        Ok(None)
    }

    /// A one-pack bitmap has identical OID order in both indexes.
    /// Compare the tables directly, including every large offset.
    pub(super) fn validate_single_index(&self, index: &super::pack::Index) -> Result<(), Error> {
        if self.raw[self.oids.clone()] != *index.raw_oids() {
            return Err(Error::Malformed("MIDX disagrees with pack index"));
        }
        for (row, offset) in index.offsets().enumerate() {
            if self.location(row)? != (0, offset) {
                return Err(Error::Malformed("MIDX disagrees with pack index"));
            }
        }
        Ok(())
    }

    /// In a disjoint pack set the MIDX OID table is an interleaving
    /// of the physical indexes. Compare every name and offset in one
    /// forward pass, retaining just one cursor per pack.
    pub(super) fn validate_disjoint(
        &self,
        hash: HashKind,
        indexes: &[&super::pack::Index],
    ) -> Result<(), Error> {
        let mut cursors: Vec<_> = indexes
            .iter()
            .map(|index| {
                index
                    .raw_oids()
                    .chunks_exact(hash.byte_len())
                    .zip(index.offsets())
            })
            .collect();
        for (row, bytes) in self.raw[self.oids.clone()]
            .chunks_exact(hash.byte_len())
            .enumerate()
        {
            let (slot, offset) = self.location(row)?;
            let physical = cursors.get_mut(slot).and_then(Iterator::next);
            if physical != Some((bytes, offset)) {
                return Err(Error::Malformed("MIDX disagrees with pack index"));
            }
        }
        if cursors.iter_mut().any(|rows| rows.next().is_some()) {
            return Err(Error::Malformed("object absent from MIDX"));
        }
        Ok(())
    }

    pub(super) fn validate_inventory(
        &self,
        hash: HashKind,
        packs: &PackInventory,
    ) -> Result<(), Error> {
        Self::validate_layers(&[self], hash, packs)
    }

    pub(super) fn validate_layers(
        layers: &[&Self],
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

pub(super) fn valid_midx_idx(name: &[u8], kind: HashKind) -> bool {
    idx_oid(name, kind).is_ok()
}

pub(super) fn idx_oid(name: &[u8], kind: HashKind) -> Result<Oid, Error> {
    let Some(stem) = name.strip_suffix(b".idx") else {
        return Err(Error::Malformed("pack index name"));
    };
    let hex = if let Some(hex) = stem.strip_prefix(b"pack-") {
        hex
    } else if let Some(temporary) = stem.strip_prefix(b".tmp-") {
        let Some(separator) = temporary
            .windows(b"-pack-".len())
            .position(|part| part == b"-pack-")
        else {
            return Err(Error::Malformed("pack index name"));
        };
        if separator == 0 || !temporary[..separator].iter().all(u8::is_ascii_digit) {
            return Err(Error::Malformed("pack index name"));
        }
        &temporary[separator + b"-pack-".len()..]
    } else {
        return Err(Error::Malformed("pack index name"));
    };
    super::oid_from_hex(kind, hex)
}

fn parse_names(
    mut bytes: &[u8],
    count: usize,
    version: u8,
    duplicate_work: &mut usize,
) -> Result<Vec<Vec<u8>>, Error> {
    let mut names: Vec<Vec<u8>> = Vec::with_capacity(count);
    let mut seen = (version != 1).then(BTreeSet::new);
    for _ in 0..count {
        let end = bytes
            .iter()
            .position(|&b| b == 0)
            .ok_or(Error::Malformed("multi-pack-index pack name"))?;
        let name = &bytes[..end];
        *duplicate_work += 1;
        if name.is_empty()
            || (version == 1 && names.last().is_some_and(|prev| prev.as_slice() >= name))
            || seen.as_mut().is_some_and(|set| !set.insert(name))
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
    encode_version(hash, packs, 1, None).map(|(bytes, _, _)| bytes)
}

pub(crate) fn encode_v2(hash: HashKind, packs: &PackInventory) -> Result<Vec<u8>, Error> {
    encode_version(hash, packs, 2, None).map(|(bytes, _, _)| bytes)
}

pub(crate) fn encode_bitmapped_with_layout(
    hash: HashKind,
    packs: &PackInventory,
    preferred: &[u8],
) -> Result<(Vec<u8>, Oid, Layout), Error> {
    let (bytes, checksum, layout) = encode_version(hash, packs, 1, Some(preferred))?;
    let layout = layout.ok_or(Error::Malformed("missing MIDX bitmap layout"))?;
    Ok((bytes, checksum, layout))
}

fn encode_version(
    hash: HashKind,
    packs: &PackInventory,
    version: u8,
    preferred: Option<&[u8]>,
) -> Result<(Vec<u8>, Oid, Option<Layout>), Error> {
    let preferred_slot = match preferred {
        Some(target) => Some(
            packs
                .keys()
                .position(|name| name == target)
                .ok_or(Error::Malformed("preferred bitmap pack"))? as u32,
        ),
        None => None,
    };
    let total_rows: usize = packs.values().map(BTreeMap::len).sum();
    let mut entries: Vec<(Oid, u32, u64)> = Vec::with_capacity(total_rows);
    let mut names = Vec::with_capacity(packs.keys().map(|n| n.len() + 1).sum::<usize>() + 4);
    for ((name, rows), slot) in packs.iter().zip(0u32..) {
        names.extend_from_slice(name);
        names.push(0);
        for (&oid, &offset) in rows {
            entries.push((oid, slot, offset));
        }
    }
    entries.sort_unstable_by(|a, b| {
        a.0.cmp(&b.0)
            .then_with(|| {
                let ap = preferred_slot.is_some_and(|pref| a.1 == pref);
                let bp = preferred_slot.is_some_and(|pref| b.1 == pref);
                bp.cmp(&ap)
            })
            .then_with(|| a.1.cmp(&b.1))
    });
    entries.dedup_by(|b, a| a.0 == b.0);
    if entries.len() > super::pack::MAX_PACK_OBJECTS {
        return Err(Error::Limit("multi-pack-index object count"));
    }
    names.resize(names.len().next_multiple_of(4), 0);
    let width = hash.byte_len();
    let mut oids = Vec::with_capacity(entries.len() * width);
    let mut use_large = false;
    for &(oid, _, offset) in &entries {
        oids.extend_from_slice(oid.as_bytes());
        if offset > u64::from(u32::MAX) {
            use_large = true;
        }
    }
    let fan = fanout(&oids, width)?;
    let mut offsets = Vec::with_capacity(entries.len() * 8);
    let mut large = Vec::new();
    for &(_, slot, offset) in &entries {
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
    let mut layout = None;
    if let Some(preferred) = preferred_slot {
        let mut order: Vec<(usize, u32, u64)> = entries
            .iter()
            .enumerate()
            .map(|(row, &(_, slot, offset))| (row, slot, offset))
            .collect();
        order.sort_unstable_by_key(|&(_, slot, offset)| (slot != preferred, slot, offset));
        reverse.reserve(order.len() * 4);
        bitmapped.reserve(packs.len() * 8);
        let mut ranges = vec![(0u32, 0u32); packs.len()];
        let mut bitmap_order = Vec::with_capacity(order.len());
        for (position, (row, slot, _)) in order.into_iter().enumerate() {
            reverse.extend_from_slice(&(row as u32).to_be_bytes());
            bitmap_order.push(row);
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
        let ids: Vec<Oid> = entries.into_iter().map(|(oid, _, _)| oid).collect();
        layout = Some(Layout::midx(ids, bitmap_order));
    }
    let total_chunk_bytes: usize = chunks.iter().map(|(_, data)| data.len()).sum();
    let mut out = Vec::with_capacity(12 + (chunks.len() + 1) * 12 + total_chunk_bytes + width);
    out.extend_from_slice(&[
        b'M',
        b'I',
        b'D',
        b'X',
        version,
        hash_version(hash),
        chunks.len() as u8,
        0,
    ]);
    out.extend_from_slice(&(packs.len() as u32).to_be_bytes());
    append_chunks(&mut out, &chunks);
    if out.len() + width > super::odb::PACK_INDEX_LIMIT {
        return Err(Error::Limit("multi-pack-index size"));
    }
    let checksum = super::loose::checksum(hash, out.as_slice())?;
    out.extend_from_slice(checksum.as_bytes());
    Ok((out, checksum, layout))
}

/// Encoded incremental MIDX layer ready for publication and optional bitmap generation.
pub(crate) struct EncodedMidxLayer {
    pub(crate) bytes: Vec<u8>,
    pub(crate) checksum: Oid,
    pub(crate) oids: Vec<Oid>,
    /// Local OID-table row for each bitmap position in this layer (present when RIDX was emitted).
    pub(crate) ridx_local_order: Option<Vec<usize>>,
}

/// Encode one incremental MIDX layer covering `packs` in their given order,
/// omitting any OIDs already covered by earlier layers in the chain.
pub(crate) fn encode_incremental_layer(
    hash: HashKind,
    packs: &[(Vec<u8>, &BTreeMap<Oid, u64>)],
    excluded_oids: &BTreeSet<Oid>,
    preferred: Option<&[u8]>,
    write_ridx_btmp: bool,
    base_objects: usize,
) -> Result<EncodedMidxLayer, Error> {
    if packs.is_empty() {
        return Err(Error::Malformed("empty multi-pack-index layer"));
    }
    let sorted = packs.windows(2).all(|pair| pair[0].0 < pair[1].0);
    let version = if sorted { 1 } else { 2 };
    let mut locations: BTreeMap<Oid, (u32, u64)> = BTreeMap::new();
    let mut names = Vec::new();
    for ((name, rows), slot) in packs.iter().zip(0u32..) {
        names.extend_from_slice(name);
        names.push(0);
        for (&oid, &offset) in *rows {
            if excluded_oids.contains(&oid) {
                continue;
            }
            if preferred == Some(name.as_slice()) {
                locations.insert(oid, (slot, offset));
            } else {
                locations.entry(oid).or_insert((slot, offset));
            }
        }
    }
    names.resize(names.len().next_multiple_of(4), 0);
    if locations.len() > super::pack::MAX_PACK_OBJECTS {
        return Err(Error::Limit("multi-pack-index object count"));
    }
    let oids_vec: Vec<Oid> = locations.keys().copied().collect();
    let oids_raw: Vec<u8> = oids_vec
        .iter()
        .flat_map(|oid| oid.as_bytes().iter().copied())
        .collect();
    let fan = fanout(&oids_raw, hash.byte_len())?;
    let use_large = locations
        .values()
        .any(|&(_, offset)| offset > u64::from(u32::MAX));
    let mut offsets = Vec::with_capacity(locations.len() * 8);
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
        (*b"OIDL", oids_raw.as_slice()),
        (*b"OOFF", offsets.as_slice()),
    ];
    if use_large {
        chunks.push((*b"LOFF", large.as_slice()));
    }
    let mut reverse = Vec::new();
    let mut bitmapped = Vec::new();
    let mut ridx_local_order = None;
    if write_ridx_btmp {
        let preferred_slot = match preferred {
            Some(target) => Some(
                packs
                    .iter()
                    .position(|(name, _)| name.as_slice() == target)
                    .ok_or(Error::Malformed("preferred bitmap pack"))? as u32,
            ),
            None => None,
        };
        let mut order: Vec<(usize, (u32, u64))> = locations.values().copied().enumerate().collect();
        order.sort_unstable_by_key(|&(_, (slot, offset))| {
            (
                preferred_slot.is_some_and(|pref| slot != pref),
                slot,
                offset,
            )
        });
        let mut ranges = vec![(0u32, 0u32); packs.len()];
        let mut local_order = Vec::with_capacity(order.len());
        for (local_pos, (local_row, (slot, _))) in order.into_iter().enumerate() {
            let global_row = u32::try_from(
                base_objects
                    .checked_add(local_row)
                    .ok_or(Error::Limit("multi-pack-index object count"))?,
            )
            .map_err(|_| Error::Limit("multi-pack-index object count"))?;
            let global_pos = u32::try_from(
                base_objects
                    .checked_add(local_pos)
                    .ok_or(Error::Limit("multi-pack-index object count"))?,
            )
            .map_err(|_| Error::Limit("multi-pack-index object count"))?;
            reverse.extend_from_slice(&global_row.to_be_bytes());
            local_order.push(local_row);
            let (start, count) = &mut ranges[slot as usize];
            if *count == 0 {
                *start = global_pos;
            }
            *count += 1;
        }
        for (start, count) in ranges {
            bitmapped.extend_from_slice(&start.to_be_bytes());
            bitmapped.extend_from_slice(&count.to_be_bytes());
        }
        chunks.push((*b"RIDX", reverse.as_slice()));
        chunks.push((*b"BTMP", bitmapped.as_slice()));
        ridx_local_order = Some(local_order);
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
    Ok(EncodedMidxLayer {
        bytes: out,
        checksum,
        oids: oids_vec,
        ridx_local_order,
    })
}

/// Encode a Git incremental MIDX reachability bitmap (`multi-pack-index-<checksum>.bitmap`).
///
/// The type bitmaps mark only the objects introduced by this layer at their global
/// bitmap positions; each selected commit entry stores its global OID-table position
/// and full transitive reachability bitmap across base layers plus this layer.
pub(crate) fn encode_incremental_bitmap(
    db: &ObjectDatabase,
    layer: &EncodedMidxLayer,
    base_layers: &[&Midx],
    roots: &[Oid],
) -> Result<Option<Vec<u8>>, crate::Error> {
    const FULL_DAG: u16 = 1;
    const HASH_CACHE: u16 = 4;
    const MAX_OBJECTS: usize = crate::store::pack::MAX_PACK_OBJECTS;
    const MAX_EDGES: usize = MAX_OBJECTS * 4;
    const MAX_SELECTED: usize = 32;

    let hash = layer.checksum.kind();
    let Some(layer_ridx) = &layer.ridx_local_order else {
        return Ok(None);
    };
    let mut oid_to_bit: BTreeMap<Oid, usize> = BTreeMap::new();
    let mut base_objects = 0usize;
    for base in base_layers {
        let Some(base_order) = base.reverse_order_with_base(base_objects)? else {
            return Ok(None);
        };
        let base_oids = base.oids(hash)?;
        for (local_pos, &local_row) in base_order.iter().enumerate() {
            oid_to_bit.insert(base_oids[local_row], base_objects + local_pos);
        }
        base_objects = base_objects
            .checked_add(base_oids.len())
            .ok_or(Error::Limit("bitmap object count"))?;
    }
    let total_objects = base_objects
        .checked_add(layer.oids.len())
        .filter(|&n| n <= MAX_OBJECTS)
        .ok_or(Error::Limit("bitmap object count"))?;
    for (local_pos, &local_row) in layer_ridx.iter().enumerate() {
        oid_to_bit.insert(layer.oids[local_row], base_objects + local_pos);
    }

    let mut types = std::array::from_fn::<_, 4, _>(|_| Bits::new(total_objects));
    let mut read = ReadSession::new(db);
    let mut links_cache: BTreeMap<Oid, Vec<Oid>> = BTreeMap::new();
    let mut edges = 0usize;
    for &id in &layer.oids {
        let object = match read.read(id) {
            Ok(object) => object,
            Err(Error::MissingObject(_)) => return Ok(None),
            Err(error) => return Err(error.into()),
        };
        let kind_slot = match object.kind {
            ObjectKind::Commit => 0,
            ObjectKind::Tree => 1,
            ObjectKind::Blob => 2,
            ObjectKind::Tag => 3,
        };
        types[kind_slot].set(oid_to_bit[&id]);
        let children = crate::transport::object_links(hash, &object)
            .map_err(|err| crate::Error::Other(Box::new(err)))?;
        let mut child_ids = Vec::with_capacity(children.len());
        for (child, _) in children {
            if !oid_to_bit.contains_key(&child) {
                return Ok(None);
            }
            edges += 1;
            if edges > MAX_EDGES {
                return Err(Error::Limit("bitmap graph edges").into());
            }
            child_ids.push(child);
        }
        links_cache.insert(id, child_ids);
    }

    let mut selected = BTreeSet::new();
    for root in roots {
        let (commit, _) = match read.peel(*root, None) {
            Ok(peeled) => peeled,
            Err(Error::MissingObject(_)) => return Ok(None),
            Err(error) => return Err(error.into()),
        };
        if let Ok(local_row) = layer.oids.binary_search(&commit) {
            let bit = oid_to_bit[&commit];
            if types[0].has(bit) {
                selected.insert(local_row);
                if selected.len() == MAX_SELECTED {
                    break;
                }
            }
        }
    }
    if selected.is_empty() {
        return Ok(None);
    }

    let mut out = b"BITM".to_vec();
    out.extend_from_slice(&1u16.to_be_bytes());
    let flags = FULL_DAG | HASH_CACHE;
    out.extend_from_slice(&flags.to_be_bytes());
    out.extend_from_slice(&(selected.len() as u32).to_be_bytes());
    out.extend_from_slice(layer.checksum.as_bytes());
    for bits in &types {
        bits.encode(&mut out);
    }
    let mut previous: Option<Bits> = None;
    for local_row in selected {
        let mut pending = vec![layer.oids[local_row]];
        let mut reached = Bits::new(total_objects);
        while let Some(oid) = pending.pop() {
            let Some(&bit) = oid_to_bit.get(&oid) else {
                return Ok(None);
            };
            if reached.has(bit) {
                continue;
            }
            reached.set(bit);
            if let Some(children) = links_cache.get(&oid) {
                pending.extend(children.iter().copied());
            } else {
                let object = match read.read(oid) {
                    Ok(object) => object,
                    Err(Error::MissingObject(_)) => return Ok(None),
                    Err(error) => return Err(error.into()),
                };
                let children = crate::transport::object_links(hash, &object)
                    .map_err(|err| crate::Error::Other(Box::new(err)))?;
                let mut child_ids = Vec::with_capacity(children.len());
                for (child, _) in children {
                    if !oid_to_bit.contains_key(&child) {
                        return Ok(None);
                    }
                    edges += 1;
                    if edges > MAX_EDGES {
                        return Err(Error::Limit("bitmap graph edges").into());
                    }
                    child_ids.push(child);
                }
                pending.extend(child_ids.iter().copied());
                links_cache.insert(oid, child_ids);
            }
        }
        let mut full = Vec::new();
        reached.encode(&mut full);
        let mut delta = Vec::new();
        if let Some(base) = &previous {
            let mut difference = reached.clone();
            difference.xor(base);
            difference.encode(&mut delta);
        }
        let commit_pos = u32::try_from(
            base_objects
                .checked_add(local_row)
                .ok_or(Error::Limit("bitmap object count"))?,
        )
        .map_err(|_| Error::Limit("bitmap object count"))?;
        out.extend_from_slice(&commit_pos.to_be_bytes());
        if !delta.is_empty() && delta.len() < full.len() {
            out.extend_from_slice(&[1, 0]);
            out.extend_from_slice(&delta);
        } else {
            out.extend_from_slice(&[0, 0]);
            out.extend_from_slice(&full);
        }
        previous = Some(reached);
    }
    // Name-hash cache covers only objects introduced by this layer.
    Ok(Some(super::bitmap::finish(out, hash, layer.oids.len())?))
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
