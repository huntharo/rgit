//! Verify a self-contained transfer and construct the native v2 index.

use std::{
    collections::BTreeMap,
    fs::File,
    io::{BufReader, Read, Seek},
};

use rgit_kernel::oid::ObjectHeader;

use super::{
    COMPRESSED_LIMIT, Error, HashKind, Kind, Oid, PACK_HEADER, apply_delta, checksum,
    inflate_stream, read_header, word,
};
use crate::store::odb::Object;

const MAX_OBJECTS: usize = 262_144;
const MAX_INFLATED: usize = 512 * 1024 * 1024;
const MAX_DEPTH: u8 = 64;

pub(crate) struct IndexedPack {
    pub hash: Oid,
    pub index: Vec<u8>,
    pub objects: BTreeMap<Oid, Object>,
}

struct Record {
    offset: u64,
    crc: u32,
    contents: Option<(Kind, Vec<u8>)>,
}

pub(crate) fn index_pack(
    file: File,
    hash: HashKind,
    check: impl FnMut() -> std::io::Result<()>,
) -> Result<IndexedPack, Error> {
    let len = file.metadata()?.len();
    index_pack_from(file, len, hash, check, |_| Ok(None))
}

/// Index a pack from a stable stream, permitting only caller-authorized
/// external REF_DELTA bases. A thin result must be thickened before publication.
pub(crate) fn index_pack_from(
    input: impl Read + Seek,
    len: u64,
    hash: HashKind,
    mut check: impl FnMut() -> std::io::Result<()>,
    mut external: impl FnMut(Oid) -> Result<Option<Object>, Error>,
) -> Result<IndexedPack, Error> {
    let mut file = BufReader::new(input);
    let end = len
        .checked_sub(hash.byte_len() as u64)
        .filter(|&len| len >= PACK_HEADER)
        .ok_or(Error::Malformed("pack trailer"))?;
    let mut header = [0; PACK_HEADER as usize];
    file.read_exact(&mut header)?;
    if !header.starts_with(b"PACK") {
        return Err(Error::Malformed("pack signature"));
    }
    if word(&header, 4)? != 2 {
        return Err(Error::Unsupported("pack format other than v2"));
    }
    let count = word(&header, 8)? as usize;
    if count > MAX_OBJECTS || count as u64 > (end - PACK_HEADER) / 9 {
        return Err(Error::Limit("pack object count"));
    }
    file.rewind()?;
    let pack_hash = checksum(hash, (&mut file).take(end))?;
    let mut trailer = [0; 32];
    file.read_exact(&mut trailer[..hash.byte_len()])?;
    if pack_hash.as_bytes() != &trailer[..hash.byte_len()] {
        return Err(Error::Checksum("received pack"));
    }
    file.seek(std::io::SeekFrom::Start(PACK_HEADER))?;
    let mut records = Vec::with_capacity(count);
    let mut stored = 0usize;
    let mut offsets = BTreeMap::new();
    let mut scratch = [0; 32 * 1024];
    for row in 0..count {
        check()?;
        let offset = file.stream_position()?;
        let limit = (end - offset).min(COMPRESSED_LIMIT as u64);
        let mut reader = (&mut file).take(limit);
        let (kind, size) = read_header(&mut reader, offset, hash)?;
        if size > MAX_INFLATED - stored {
            return Err(Error::Limit("inflated pack size"));
        }
        let bytes = inflate_stream(&mut reader, size)?;
        if bytes.len() != size {
            return Err(Error::Malformed("pack object size"));
        }
        stored += size;
        let record_len = limit - reader.limit();
        file.seek_relative(-(record_len as i64))?;
        let mut crc = crc32fast::Hasher::new();
        let mut left = record_len as usize;
        while left != 0 {
            let take = left.min(scratch.len());
            file.read_exact(&mut scratch[..take])?;
            crc.update(&scratch[..take]);
            left -= take;
        }
        records.push(Record {
            offset,
            crc: crc.finalize(),
            contents: Some((kind, bytes)),
        });
        offsets.insert(offset, row);
    }
    if file.stream_position()? != end {
        return Err(Error::Malformed("unconsumed pack bytes"));
    }
    let mut rows = vec![None; count];
    let mut objects = BTreeMap::<Oid, Object>::new();
    let mut depths = BTreeMap::new();
    let mut missing: Vec<_> = (0..count).collect();
    let mut external_objects = BTreeMap::new();
    let mut external_size = 0usize;
    for _ in 0..=MAX_DEPTH {
        if missing.is_empty() {
            break;
        }
        let before = missing.len();
        let mut pending = Vec::new();
        for row in missing {
            check()?;
            let (kind, data) = records[row]
                .contents
                .as_ref()
                .ok_or(Error::Malformed("pack record resolved twice"))?;
            let base = match kind {
                Kind::Object(_) => None,
                Kind::Offset(offset) => {
                    let index = offsets
                        .get(offset)
                        .ok_or(Error::Malformed("delta base offset"))?;
                    rows[*index]
                }
                Kind::Reference(base) => {
                    if let Some(&depth) = depths.get(base) {
                        Some((*base, depth))
                    } else {
                        use std::collections::btree_map::Entry;
                        let cached = match external_objects.entry(*base) {
                            Entry::Occupied(entry) => entry.into_mut(),
                            Entry::Vacant(entry) => {
                                let object = external(*base)?;
                                external_size = external_size
                                    .saturating_add(object.as_ref().map_or(0, |o| o.data.len()));
                                if external_size > MAX_INFLATED {
                                    return Err(Error::Limit("external pack delta bases"));
                                }
                                entry.insert(object)
                            }
                        };
                        cached.as_ref().map(|_| (*base, 0))
                    }
                }
            };
            if !matches!(kind, Kind::Object(_)) && base.is_none() {
                pending.push(row);
                continue;
            }
            let (kind, data, depth) = match (kind, base) {
                (Kind::Object(kind), _) => {
                    let kind = *kind;
                    let (_, data) = records[row]
                        .contents
                        .take()
                        .ok_or(Error::Malformed("pack record"))?;
                    (kind, data, 0)
                }
                (_, Some((oid, depth))) if depth < MAX_DEPTH => {
                    let object = objects
                        .get(&oid)
                        .or_else(|| external_objects.get(&oid).and_then(Option::as_ref))
                        .ok_or(Error::Malformed("missing delta base"))?;
                    let inflated = apply_delta(&object.data, data)?;
                    stored -= data.len();
                    if inflated.len() > MAX_INFLATED - stored {
                        return Err(Error::Limit("inflated delta size"));
                    }
                    stored += inflated.len();
                    records[row].contents = None;
                    (object.kind, inflated, depth + 1)
                }
                _ => return Err(Error::Limit("pack delta depth")),
            };
            let header = ObjectHeader {
                kind,
                size: data.len(),
            }
            .encode()?;
            let oid = checksum(hash, header.as_slice().chain(data.as_slice()))?;
            rows[row] = Some((oid, depth));
            depths.insert(oid, depth);
            if objects.insert(oid, Object { kind, data }).is_some() {
                return Err(Error::Malformed("duplicate object in pack"));
            }
        }
        if pending.len() == before {
            return Err(Error::Malformed("cyclic or missing pack delta base"));
        }
        missing = pending;
    }
    if !missing.is_empty() {
        return Err(Error::Limit("pack delta resolution"));
    }
    let mut entries = BTreeMap::new();
    for (resolved, record) in rows.into_iter().zip(records) {
        let (oid, _) = resolved.ok_or(Error::Malformed("missing indexed object"))?;
        entries.insert(oid, (record.offset, record.crc));
    }
    let index = encode_index(pack_hash, &entries)?;
    Ok(IndexedPack {
        hash: pack_hash,
        index,
        objects,
    })
}

pub(crate) fn encode_index(
    pack_hash: Oid,
    entries: &BTreeMap<Oid, (u64, u32)>,
) -> Result<Vec<u8>, Error> {
    let hash = pack_hash.kind();
    let mut index = b"\xfftOc\0\0\0\x02".to_vec();
    let oids = entries
        .keys()
        .flat_map(|oid| oid.as_bytes().iter().copied())
        .collect::<Vec<_>>();
    index.extend_from_slice(&rgit_kernel::commit_graph::fanout(&oids, hash.byte_len())?);
    index.extend_from_slice(&oids);
    for &(_, crc) in entries.values() {
        index.extend_from_slice(&crc.to_be_bytes());
    }
    let mut large = Vec::new();
    for &(offset, _) in entries.values() {
        let value = if offset < u64::from(super::LARGE) {
            offset as u32
        } else {
            let slot = u32::try_from(large.len() / 8)
                .ok()
                .filter(|&n| n < super::LARGE)
                .ok_or(Error::Limit("large pack offset table"))?;
            large.extend_from_slice(&offset.to_be_bytes());
            slot | super::LARGE
        };
        index.extend_from_slice(&value.to_be_bytes());
    }
    index.extend_from_slice(&large);
    index.extend_from_slice(pack_hash.as_bytes());
    let index_hash = checksum(hash, index.as_slice())?;
    index.extend_from_slice(index_hash.as_bytes());
    Ok(index)
}

/// Append one full-object pack header. Delta encoders have separate headers.
pub(crate) fn full_object_header(pack: &mut Vec<u8>, kind: super::super::ObjectKind, size: usize) {
    let kind = match kind {
        super::super::ObjectKind::Commit => 1,
        super::super::ObjectKind::Tree => 2,
        super::super::ObjectKind::Blob => 3,
        super::super::ObjectKind::Tag => 4,
    };
    object_header(pack, kind, size);
}

pub(super) fn object_header(pack: &mut Vec<u8>, kind: u8, mut size: usize) {
    let mut byte = (kind << 4) | (size & 15) as u8;
    size >>= 4;
    while size > 0 {
        pack.push(byte | 128);
        byte = (size & 127) as u8;
        size >>= 7;
    }
    pack.push(byte);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn v2_index_round_trips_a_large_offset() -> Result<(), Error> {
        for hash in [HashKind::Sha1, HashKind::Sha256] {
            let pack = checksum(hash, &b"pack"[..])?;
            let first = Oid::from_bytes(hash, &[1; 32][..hash.byte_len()])?;
            let second = Oid::from_bytes(hash, &[2; 32][..hash.byte_len()])?;
            let offset = (u64::from(u32::MAX) + 1) + 17;
            let entries = BTreeMap::from([(first, (PACK_HEADER, 1)), (second, (offset, 2))]);
            let index = super::super::Index::parse(hash, encode_index(pack, &entries)?)?;
            assert_eq!(index.at(PACK_HEADER)?.end, Some(offset));
            assert_eq!(index.at(offset)?.oid, Some(second));
            assert_eq!(index.at(offset)?.crc, Some(2));
        }
        Ok(())
    }
}
