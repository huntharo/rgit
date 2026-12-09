//! Chunk-based multi-pack indexes, versions 1 and 2 (gitformat-pack).
use std::{
    collections::{BTreeMap, BTreeSet},
    ops::Range,
};

use rgit_kernel::commit_graph::{append_chunks, fanout, hash_version};

use super::{
    Error, HashKind, Oid,
    odb::PackInventory,
    pack::{
        LARGE, PACK_HEADER, find_oid, object_count, oids_with_prefix, validate_oids, verify_index,
        wide, word,
    },
};

pub(super) struct Midx {
    raw: Vec<u8>,
    fanout: Range<usize>,
    oids: Range<usize>,
    locations: Vec<(usize, u64)>,
    pub(super) names: Vec<Vec<u8>>,
}

impl Midx {
    pub(super) fn parse(kind: HashKind, raw: Vec<u8>, pack_limit: usize) -> Result<Self, Error> {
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
        let offsets = &body[require(*b"OOFF")?];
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
        let mut locations = Vec::with_capacity(count);
        for record in offsets.chunks_exact(8) {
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
            locations.push((pack, offset));
        }
        if used_large.contains(&false) {
            return Err(Error::Malformed("unused multi-pack-index large offset"));
        }
        Ok(Self {
            raw,
            fanout,
            oids,
            locations,
            names,
        })
    }

    pub(super) fn with_prefix<'a>(
        &'a self,
        hash: HashKind,
        prefix: &'a [u8],
        digits: usize,
    ) -> impl Iterator<Item = Result<Oid, Error>> + 'a {
        oids_with_prefix(hash, &self.raw[self.oids.clone()], prefix, digits)
    }

    pub(super) fn find(&self, oid: Oid) -> Option<(usize, u64)> {
        let row = find_oid(
            &self.raw[self.fanout.clone()],
            &self.raw[self.oids.clone()],
            oid,
        )?;
        self.locations.get(row).copied()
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
    encode_version(hash, packs, 1)
}

pub(crate) fn encode_v2(hash: HashKind, packs: &PackInventory) -> Result<Vec<u8>, Error> {
    encode_version(hash, packs, 2)
}

fn encode_version(hash: HashKind, packs: &PackInventory, version: u8) -> Result<Vec<u8>, Error> {
    let mut locations = BTreeMap::new();
    let mut names = Vec::new();
    for ((name, rows), slot) in packs.iter().zip(0u32..) {
        names.extend_from_slice(name);
        names.push(0);
        for (&oid, &offset) in rows {
            locations.entry(oid).or_insert((slot, offset));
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
    if out.len() + hash.byte_len() > 32 * 1024 * 1024 {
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
                assert_eq!(midx.find(id), Some((0, offset)));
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
