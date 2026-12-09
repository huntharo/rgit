//! Chunk-based multi-pack indexes, versions 1 and 2 (gitformat-pack).
use std::{collections::BTreeMap, ops::Range};

use super::{
    Error, HashKind, Oid,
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
        let names = parse_names(&body[require(*b"PNAM")?], packs, version)?;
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

fn parse_names(mut bytes: &[u8], count: usize, version: u8) -> Result<Vec<Vec<u8>>, Error> {
    let mut names: Vec<Vec<u8>> = Vec::with_capacity(count);
    for _ in 0..count {
        let end = bytes
            .iter()
            .position(|&b| b == 0)
            .ok_or(Error::Malformed("multi-pack-index pack name"))?;
        let name = &bytes[..end];
        if name.is_empty()
            || names.iter().any(|old| old == name)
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
