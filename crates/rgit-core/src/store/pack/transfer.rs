//! Verify a self-contained transfer and construct the native v2 index.

use std::{
    collections::BTreeMap,
    fs::File,
    io::{self, BufRead, BufReader, Read},
};

use super::{
    Error, HashKind, Kind, Oid, PACK_HEADER, apply_delta_bounded, checksum,
    compressed_limit_for_kind, inflate_stream, read_header,
};
use crate::store::{
    loose::{Checksum, object_id},
    odb::{Object, object_limit_for_kind},
};

pub(in crate::store) const MAX_OBJECTS: usize = 262_144;
pub(in crate::store) const MAX_INFLATED: usize = 512 * 1024 * 1024;
pub(in crate::store) const MAX_DEPTH: u8 = 64;

pub(crate) struct IndexedPack {
    pub hash: Oid,
    pub index: Vec<u8>,
    pub objects: BTreeMap<Oid, Object>,
    pub records: Vec<PackRecord>,
}

pub(crate) struct PackRecord {
    pub id: Oid,
    pub kind: super::ObjectKind,
    crc: u32,
    pub offset: u64,
    pub packed_size: u64,
    pub size: usize,
    pub delta: Option<(Oid, u8)>,
}

struct Record {
    offset: u64,
    crc: u32,
    packed_size: u64,
    size: usize,
    delta: Option<(Oid, u8)>,
    contents: Option<(Kind, Vec<u8>)>,
}

/// Feed the pack digest and per-record CRC directly from the bytes consumed
/// by the decoder, including zlib streams that end in the middle of a buffer.
struct PackInput<R> {
    reader: BufReader<R>,
    hash: Checksum,
    crc: crc32fast::Hasher,
    position: u64,
}

impl<R: Read> Read for PackInput<R> {
    fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
        let size = self.reader.read(out)?;
        self.hash.update(&out[..size]);
        self.crc.update(&out[..size]);
        self.position += size as u64;
        Ok(size)
    }
}

impl<R: Read> BufRead for PackInput<R> {
    fn fill_buf(&mut self) -> io::Result<&[u8]> {
        self.reader.fill_buf()
    }

    fn consume(&mut self, size: usize) {
        let used = &self.reader.buffer()[..size];
        self.hash.update(used);
        self.crc.update(used);
        self.position += size as u64;
        self.reader.consume(size);
    }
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
    input: impl Read,
    len: u64,
    hash: HashKind,
    check: impl FnMut() -> io::Result<()>,
    external: impl FnMut(Oid) -> Result<Option<Object>, Error>,
) -> Result<IndexedPack, Error> {
    index_transfer(input, Some(len), len, true, hash, check, external, false)
}

/// Decode as many objects as possible from a damaged pack: skip unreadable
/// records, ignore the trailer checksum and skip objects whose delta bases
/// are unavailable. The returned index is not meaningful.
pub(crate) fn recover_pack_objects(
    input: impl Read,
    len: u64,
    hash: HashKind,
    external: impl FnMut(Oid) -> Result<Option<Object>, Error>,
) -> Result<IndexedPack, Error> {
    index_transfer(
        input,
        Some(len),
        len,
        false,
        hash,
        || Ok(()),
        external,
        true,
    )
}

/// Decode exactly one self-delimiting pack from a live session. A stateful
/// sender can wait for the status report without closing its input pipe.
pub(crate) fn index_live_pack(
    input: impl Read,
    limit: u64,
    require_eof: bool,
    hash: HashKind,
    check: impl FnMut() -> io::Result<()>,
    external: impl FnMut(Oid) -> Result<Option<Object>, Error>,
) -> Result<IndexedPack, Error> {
    index_transfer(
        input,
        None,
        limit,
        require_eof,
        hash,
        check,
        external,
        false,
    )
}

// One private decoder serves the file, live-session and recovery entry points.
#[allow(clippy::too_many_arguments)]
fn index_transfer(
    input: impl Read,
    expected: Option<u64>,
    limit: u64,
    require_eof: bool,
    hash: HashKind,
    mut check: impl FnMut() -> io::Result<()>,
    mut external: impl FnMut(Oid) -> Result<Option<Object>, Error>,
    recover: bool,
) -> Result<IndexedPack, Error> {
    let width = hash.byte_len();
    let end = limit
        .checked_sub(width as u64)
        .filter(|&len| len >= PACK_HEADER)
        .ok_or(Error::Malformed("pack trailer"))?;
    let mut file = PackInput {
        reader: BufReader::new(input),
        hash: Checksum::new(hash),
        crc: crc32fast::Hasher::new(),
        position: 0,
    };
    let count = super::read_pack_header(&mut file)?;
    if count > MAX_OBJECTS || count as u64 > (end - PACK_HEADER) / 9 {
        return Err(Error::Limit("pack object count"));
    }
    let mut records = Vec::with_capacity(count);
    let mut stored = 0usize;
    let mut offsets = BTreeMap::new();
    let mut truncated = false;
    for _ in 0..count {
        check()?;
        let offset = file.position;
        file.crc.reset();
        let avail = end - offset;
        let parsed = (|| {
            let hdr_cap = avail.min(48);
            let mut hdr_reader = (&mut file).take(hdr_cap);
            let (kind, size) = read_header(&mut hdr_reader, offset, hash)?;
            let hdr_len = hdr_cap - hdr_reader.limit();
            let comp_limit = compressed_limit_for_kind(kind) as u64;
            if hdr_len > comp_limit {
                return Err(Error::Limit("compressed pack entry size"));
            }
            if size > MAX_INFLATED - stored {
                return Err(Error::Limit("inflated pack size"));
            }
            let body_limit = (avail - hdr_len).min(comp_limit - hdr_len);
            let mut reader = (&mut file).take(body_limit);
            let bytes = inflate_stream(&mut reader, size)?;
            if bytes.len() != size {
                return Err(Error::Malformed("pack object size"));
            }
            let record_len = hdr_len + (body_limit - reader.limit());
            Ok((kind, size, bytes, record_len))
        })();
        let (kind, size, bytes, record_len) = match parsed {
            Ok(parsed) => parsed,
            // Skip the damaged record; the next one starts wherever its zlib
            // stream ended, so later intact records remain readable.
            Err(_) if recover => {
                if file.position >= end {
                    truncated = true;
                    break;
                }
                continue;
            }
            Err(error) => return Err(error),
        };
        stored += size;
        let crc = std::mem::take(&mut file.crc).finalize();
        records.push(Record {
            offset,
            crc,
            packed_size: record_len,
            size,
            delta: None,
            contents: Some((kind, bytes)),
        });
        offsets.insert(offset, records.len() - 1);
    }
    if !recover && expected.is_some() && file.position != end {
        return Err(Error::Malformed("unconsumed pack bytes"));
    }
    let pack_hash = file.hash.finish()?;
    if !truncated {
        let mut trailer = [0; 32];
        let read = file.reader.read_exact(&mut trailer[..width]);
        if !recover {
            read?;
            if pack_hash.as_bytes() != &trailer[..width] {
                return Err(Error::Checksum("received pack"));
            }
        }
    }
    if require_eof && file.reader.read(&mut [0])? != 0 {
        return Err(Error::Malformed("pack grew during read"));
    }
    let count = records.len();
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
                Kind::Offset(offset) => match offsets.get(offset) {
                    Some(index) => rows[*index],
                    None if recover => None,
                    None => return Err(Error::Malformed("delta base offset")),
                },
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
                    let inflated = match apply_delta_bounded(
                        &object.data,
                        data,
                        object_limit_for_kind(object.kind),
                    ) {
                        Ok(inflated) => inflated,
                        Err(_) if recover => {
                            records[row].contents = None;
                            continue;
                        }
                        Err(error) => return Err(error),
                    };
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
            let oid = object_id(hash, kind, &data)?;
            rows[row] = Some((oid, depth));
            records[row].delta = base.map(|(id, _)| (id, depth));
            depths.insert(oid, depth);
            if objects.insert(oid, Object { kind, data }).is_some() && !recover {
                return Err(Error::Malformed("duplicate object in pack"));
            }
        }
        if pending.len() == before {
            if recover {
                missing = Vec::new();
                break;
            }
            return Err(Error::Malformed("cyclic or missing pack delta base"));
        }
        missing = pending;
    }
    if !missing.is_empty() && !recover {
        return Err(Error::Limit("pack delta resolution"));
    }
    let mut entries = BTreeMap::new();
    let mut stats = Vec::with_capacity(count);
    for (resolved, record) in rows.into_iter().zip(records) {
        let (oid, _) = match resolved {
            Some(resolved) => resolved,
            None if recover => continue,
            None => return Err(Error::Malformed("missing indexed object")),
        };
        entries.insert(oid, (record.offset, record.crc));
        stats.push(PackRecord {
            id: oid,
            kind: objects[&oid].kind,
            crc: record.crc,
            offset: record.offset,
            packed_size: record.packed_size,
            size: record.size,
            delta: record.delta,
        });
    }
    let index = encode_index(pack_hash, &entries)?;
    Ok(IndexedPack {
        hash: pack_hash,
        index,
        objects,
        records: stats,
    })
}

pub(crate) fn verify_pack(
    file: File,
    index: Vec<u8>,
    hash: HashKind,
) -> Result<Vec<PackRecord>, Error> {
    let index = super::Index::parse(hash, index)?;
    let actual = index_pack(file, hash, || Ok(()))?;
    if actual.hash != index.pack_hash || actual.records.len() != index.offsets.len() {
        return Err(Error::Checksum("pack index and pack disagree"));
    }
    for row in &actual.records {
        let expected = index.at(row.offset)?;
        if expected.oid != Some(row.id) || expected.crc != Some(row.crc) {
            return Err(Error::Checksum("pack index entry"));
        }
    }
    Ok(actual.records)
}

pub(crate) fn index_ids(hash: HashKind, index: Vec<u8>) -> Result<Vec<Oid>, Error> {
    super::Index::parse(hash, index)?
        .rows()
        .map(|row| row.map(|(id, _)| id))
        .collect()
}

pub(crate) fn encode_index(
    pack_hash: Oid,
    entries: &BTreeMap<Oid, (u64, u32)>,
) -> Result<Vec<u8>, Error> {
    encode_index_with_limit(pack_hash, entries, None)
}

pub(crate) fn encode_index_with_limit(
    pack_hash: Oid,
    entries: &BTreeMap<Oid, (u64, u32)>,
    limit: Option<u32>,
) -> Result<Vec<u8>, Error> {
    let hash = pack_hash.kind();
    let cutoff = limit.unwrap_or(super::LARGE - 1).min(super::LARGE - 1);
    let large = entries
        .values()
        .filter(|&&(offset, _)| offset > u64::from(cutoff))
        .count();
    let mut index = Vec::with_capacity(super::index_size(hash, entries.len(), large)?);
    index.extend_from_slice(b"\xfftOc\0\0\0\x02");
    let start = 8 + super::FANOUT_SIZE;
    index.resize(start, 0);
    for id in entries.keys() {
        index.extend_from_slice(id.as_bytes());
    }
    let fanout = rgit_kernel::commit_graph::fanout(&index[start..], hash.byte_len())?;
    index[8..start].copy_from_slice(&fanout);
    for &(_, crc) in entries.values() {
        index.extend_from_slice(&crc.to_be_bytes());
    }
    append_offsets(
        pack_hash,
        index,
        entries.values().map(|&(offset, _)| offset),
        limit,
    )
}

// Reformat only when an explicit v2 cutoff was requested. This also covers
// strict, streamed and thickened input without retaining decoded bodies.
pub(crate) fn reformat_index(
    pack_hash: Oid,
    raw: Vec<u8>,
    limit: Option<u32>,
) -> Result<Vec<u8>, Error> {
    if limit.is_none() {
        return Ok(raw);
    }
    let parsed = super::Index::parse(pack_hash.kind(), raw)?;
    let mut prefix = parsed.raw;
    prefix.truncate(parsed.crc + parsed.offsets.len() * 4);
    append_offsets(pack_hash, prefix, parsed.offsets, limit)
}

fn append_offsets(
    pack_hash: Oid,
    mut index: Vec<u8>,
    offsets: impl IntoIterator<Item = u64>,
    limit: Option<u32>,
) -> Result<Vec<u8>, Error> {
    let limit = limit.unwrap_or(super::LARGE - 1).min(super::LARGE - 1);
    let mut large = Vec::new();
    for offset in offsets {
        let value = if offset <= u64::from(limit) {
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
    let index_hash = checksum(pack_hash.kind(), index.as_slice())?;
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
