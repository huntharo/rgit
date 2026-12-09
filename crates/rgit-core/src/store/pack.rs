//! Git pack v2 and pack index v2 (gitformat-pack).
pub(crate) mod transfer;
pub(crate) mod write;
use std::{
    fs::File,
    io::{BufReader, Read, Seek, SeekFrom},
    ops::Range,
};

use super::{
    Error, HashKind, ObjectKind, Oid,
    loose::{checksum, inflate, inflate_stream},
    odb::OBJECT_LIMIT,
};
use crate::fsx::Anchor;

pub(super) const PACK_HEADER: u64 = 12;
pub(super) const LARGE: u32 = 1 << 31;
const FANOUT_SIZE: usize = 256 * 4;
const COMPRESSED_LIMIT: usize = OBJECT_LIMIT + 1024 * 1024;

pub(super) fn word(bytes: &[u8], offset: usize) -> Result<u32, Error> {
    let data = bytes
        .get(offset..)
        .and_then(|tail| tail.first_chunk())
        .ok_or(Error::Malformed("object index word"))?;
    Ok(u32::from_be_bytes(*data))
}

pub(super) fn wide(bytes: &[u8], offset: usize) -> Result<u64, Error> {
    let data = bytes
        .get(offset..)
        .and_then(|tail| tail.first_chunk())
        .ok_or(Error::Malformed("object index wide word"))?;
    Ok(u64::from_be_bytes(*data))
}

pub(super) fn verify_index(kind: HashKind, raw: &[u8]) -> Result<&[u8], Error> {
    let end = raw
        .len()
        .checked_sub(kind.byte_len())
        .ok_or(Error::Malformed("object index trailer"))?;
    let (data, trailer) = raw.split_at(end);
    if checksum(kind, data)?.as_bytes() != trailer {
        return Err(Error::Checksum("object index"));
    }
    Ok(data)
}

pub(super) fn object_count(fanout: &[u8]) -> Result<usize, Error> {
    if fanout.len() != FANOUT_SIZE {
        return Err(Error::Malformed("object index fanout"));
    }
    Ok(word(fanout, FANOUT_SIZE - 4)? as usize)
}

/// Check both ordering and the exact extent of every first-byte bucket.
pub(super) fn validate_oids(fanout: &[u8], oids: &[u8], width: usize) -> Result<(), Error> {
    let count = object_count(fanout)?;
    if Some(oids.len()) != count.checked_mul(width) {
        return Err(Error::Malformed("object index OID table"));
    }
    let mut entries = oids.chunks_exact(width).peekable();
    let mut ordinal = 0;
    let mut previous = None;
    for first in 0..=255 {
        while entries
            .peek()
            .is_some_and(|oid| usize::from(oid[0]) == first)
        {
            let oid = entries
                .next()
                .ok_or(Error::Malformed("object index OID table"))?;
            if previous.is_some_and(|prev| prev >= oid) {
                return Err(Error::Malformed("object index OID ordering"));
            }
            previous = Some(oid);
            ordinal += 1;
        }
        if ordinal != word(fanout, first * 4)? as usize {
            return Err(Error::Malformed("object index fanout"));
        }
    }
    if ordinal != count {
        return Err(Error::Malformed("object index OID ordering"));
    }
    Ok(())
}

pub(super) fn find_oid(fanout: &[u8], oids: &[u8], oid: Oid) -> Option<usize> {
    let target = oid.as_bytes();
    let first = usize::from(target[0]);
    let mut lo = if first == 0 {
        0
    } else {
        word(fanout, (first - 1) * 4).ok()? as usize
    };
    let mut hi = word(fanout, first * 4).ok()? as usize;
    let width = target.len();
    while lo < hi {
        let mid = lo + (hi - lo) / 2;
        match oids[mid * width..][..width].cmp(target) {
            std::cmp::Ordering::Less => lo = mid + 1,
            std::cmp::Ordering::Greater => hi = mid,
            std::cmp::Ordering::Equal => return Some(mid),
        }
    }
    None
}

pub(super) fn oids_with_prefix<'a>(
    kind: HashKind,
    oids: &'a [u8],
    prefix: &'a [u8],
    digits: usize,
) -> impl Iterator<Item = Result<Oid, Error>> + 'a {
    let width = kind.byte_len();
    let mut low = 0;
    let mut high = oids.len() / width;
    while low < high {
        let mid = low + (high - low) / 2;
        if &oids[mid * width..][..prefix.len()] < prefix {
            low = mid + 1;
        } else {
            high = mid;
        }
    }
    oids[low * width..]
        .chunks_exact(width)
        .take_while(move |bytes| {
            let whole = digits / 2;
            bytes.starts_with(&prefix[..whole])
                && (digits.is_multiple_of(2) || bytes[whole] & 0xf0 == prefix[whole] & 0xf0)
        })
        .map(move |bytes| Ok(Oid::from_bytes(kind, bytes)?))
}

pub(super) struct Index {
    kind: HashKind,
    raw: Vec<u8>,
    oids: Range<usize>,
    crc: usize,
    offsets: Vec<u64>,
    by_offset: Vec<usize>,
    pack_hash: Oid,
}

#[derive(Clone, Copy)]
pub(super) struct Entry {
    pub(super) oid: Option<Oid>,
    pub(super) offset: u64,
    end: Option<u64>,
    crc: Option<u32>,
}

impl Entry {
    /// A multi-pack index provides an offset and, when directly selected by
    /// OID, the expected object ID. It has no per-entry CRC or boundary.
    pub(super) fn from_offset(offset: u64, oid: Option<Oid>) -> Self {
        Self {
            oid,
            offset,
            end: None,
            crc: None,
        }
    }
}

impl Index {
    pub(super) fn parse(kind: HashKind, raw: Vec<u8>) -> Result<Self, Error> {
        let body = verify_index(kind, &raw)?;
        if !body.starts_with(b"\xfftOc") || word(body, 4)? != 2 {
            return Err(Error::Unsupported("pack index format other than v2"));
        }
        let fanout = body
            .get(8..8 + FANOUT_SIZE)
            .ok_or(Error::Malformed("pack index fanout"))?;
        let count = object_count(fanout)?;
        let width = kind.byte_len();
        let start = 8 + FANOUT_SIZE;
        let crc = count
            .checked_mul(width)
            .and_then(|n| start.checked_add(n))
            .ok_or(Error::Malformed("pack index object count"))?;
        let words = count
            .checked_mul(4)
            .ok_or(Error::Malformed("pack index object count"))?;
        let offsets_start = crc
            .checked_add(words)
            .ok_or(Error::Malformed("pack index CRC table"))?;
        let wide_start = offsets_start
            .checked_add(words)
            .ok_or(Error::Malformed("pack index offset table"))?;
        let trailer = body
            .len()
            .checked_sub(width)
            .ok_or(Error::Malformed("pack index trailer"))?;
        let large = body
            .get(wide_start..trailer)
            .ok_or(Error::Malformed("pack index offset table"))?;
        if large.len() % 8 != 0 || large.len() / 8 > count {
            return Err(Error::Malformed("pack index large offsets"));
        }
        validate_oids(fanout, &body[start..crc], width)?;
        let mut offsets = Vec::with_capacity(count);
        let mut used_large = vec![false; large.len() / 8];
        for row in 0..count {
            let value = word(body, offsets_start + row * 4)?;
            let offset = if value & LARGE == 0 {
                u64::from(value)
            } else {
                let index = (value & !LARGE) as usize;
                let used = used_large
                    .get_mut(index)
                    .ok_or(Error::Malformed("pack index large offset index"))?;
                if std::mem::replace(used, true) {
                    return Err(Error::Malformed("duplicate pack index large offset index"));
                }
                wide(large, index * 8)?
            };
            offsets.push(offset);
        }
        if used_large.contains(&false) {
            return Err(Error::Malformed("unused pack index large offset"));
        }
        let mut by_offset: Vec<_> = (0..count).collect();
        by_offset.sort_unstable_by_key(|&row| offsets[row]);
        if by_offset
            .first()
            .is_some_and(|&row| offsets[row] != PACK_HEADER)
            || by_offset
                .windows(2)
                .any(|pair| offsets[pair[0]] == offsets[pair[1]])
        {
            return Err(Error::Malformed("pack index offsets"));
        }
        let pack_hash = Oid::from_bytes(kind, &body[trailer..])?;
        Ok(Self {
            kind,
            raw,
            oids: start..crc,
            crc,
            offsets,
            by_offset,
            pack_hash,
        })
    }

    pub(super) fn rows(&self) -> impl Iterator<Item = Result<(Oid, u64), Error>> + '_ {
        self.raw[self.oids.clone()]
            .chunks_exact(self.kind.byte_len())
            .zip(self.offsets.iter().copied())
            .map(|(bytes, offset)| Ok((Oid::from_bytes(self.kind, bytes)?, offset)))
    }

    pub(super) fn find(&self, oid: Oid) -> Result<Option<Entry>, Error> {
        find_oid(
            &self.raw[8..8 + FANOUT_SIZE],
            &self.raw[self.oids.clone()],
            oid,
        )
        .map(|row| self.at(self.offsets[row]))
        .transpose()
    }

    pub(super) fn with_prefix<'a>(
        &'a self,
        prefix: &'a [u8],
        digits: usize,
    ) -> impl Iterator<Item = Result<Oid, Error>> + 'a {
        oids_with_prefix(self.kind, &self.raw[self.oids.clone()], prefix, digits)
    }

    pub(super) fn at(&self, offset: u64) -> Result<Entry, Error> {
        let order = self
            .by_offset
            .binary_search_by_key(&offset, |&row| self.offsets[row])
            .map_err(|_| Error::Malformed("pack offset outside index"))?;
        let row = self.by_offset[order];
        let width = self.kind.byte_len();
        let oid = Oid::from_bytes(
            self.kind,
            &self.raw[self.oids.start + row * width..][..width],
        )?;
        let end = self.by_offset.get(order + 1).map(|&row| self.offsets[row]);
        let crc = word(&self.raw, self.crc + row * 4)?;
        Ok(Entry {
            oid: Some(oid),
            offset,
            end,
            crc: Some(crc),
        })
    }
}

pub(super) struct Pack {
    file: File,
    end: u64,
    hash: HashKind,
}

impl Pack {
    pub(super) fn open(
        anchor: &Anchor,
        name: &[u8],
        hash: HashKind,
        index: Option<&Index>,
    ) -> Result<Self, Error> {
        let (mut file, meta) = anchor.open_read(name)?;
        let width = hash.byte_len() as u64;
        let end = meta
            .len
            .checked_sub(width)
            .filter(|&n| n >= PACK_HEADER)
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
        if count as u64 > end - PACK_HEADER || (count == 0) != (end == PACK_HEADER) {
            return Err(Error::Malformed("pack count or bounds"));
        }
        if let Some(index) = index
            && (count != index.offsets.len()
                || index
                    .by_offset
                    .last()
                    .map_or(end != PACK_HEADER, |&row| index.offsets[row] >= end))
        {
            return Err(Error::Malformed("pack count or bounds"));
        }

        let expected = match index {
            Some(index) => index.pack_hash,
            None => {
                let spelling = name
                    .strip_prefix(b"pack-")
                    .and_then(|name| name.strip_suffix(b".pack"))
                    .ok_or(Error::Malformed("pack name"))?;
                super::oid_from_hex(hash, spelling)?
            }
        };
        file.rewind()?;
        let actual = checksum(hash, (&mut file).take(end))?;
        let mut trailer = [0; 32];
        file.read_exact(&mut trailer[..width as usize])?;
        if actual != expected || actual.as_bytes() != &trailer[..width as usize] {
            return Err(Error::Checksum("pack"));
        }
        if file.read(&mut [0])? != 0 {
            return Err(Error::Malformed("pack grew during read"));
        }
        Ok(Self { file, end, hash })
    }

    pub(super) fn read(&mut self, entry: Entry) -> Result<(Kind, Vec<u8>), Error> {
        let end = entry.end.unwrap_or(self.end);
        let len = end
            .checked_sub(entry.offset)
            .filter(|&len| len > 0)
            .ok_or(Error::Malformed("pack entry range"))?;
        if end > self.end {
            return Err(Error::Malformed("pack entry range"));
        }
        self.file.seek(SeekFrom::Start(entry.offset))?;
        let (kind, size, data) = if let Some(crc) = entry.crc {
            if len > COMPRESSED_LIMIT as u64 {
                return Err(Error::Limit("compressed pack entry size"));
            }
            let mut record = Vec::new();
            (&mut self.file).take(len).read_to_end(&mut record)?;
            if record.len() as u64 != len || crc32fast::hash(&record) != crc {
                return Err(Error::Checksum("pack entry"));
            }
            let mut rest = record.as_slice();
            let (kind, size) = read_header(&mut rest, entry.offset, self.hash)?;
            (kind, size, inflate(rest, size)?)
        } else {
            // The MIDX selects an offset into a validated pack. Decode one
            // zlib stream even when the next record has no MIDX entry.
            let mut reader =
                BufReader::new((&mut self.file).take(len.min(COMPRESSED_LIMIT as u64)));
            let (kind, size) = read_header(&mut reader, entry.offset, self.hash)?;
            (kind, size, inflate_stream(&mut reader, size)?)
        };
        if data.len() != size {
            return Err(Error::Malformed("pack entry size"));
        }
        Ok((kind, data))
    }
}

fn read_header(input: &mut impl Read, offset: u64, hash: HashKind) -> Result<(Kind, usize), Error> {
    let first = byte(input)?;
    let size = integer(input, first & 0x80 != 0, u64::from(first & 15), 4)?;
    if size > OBJECT_LIMIT as u64 {
        return Err(Error::Limit("pack entry size"));
    }
    let kind = match (first >> 4) & 7 {
        1 => Kind::Object(ObjectKind::Commit),
        2 => Kind::Object(ObjectKind::Tree),
        3 => Kind::Object(ObjectKind::Blob),
        4 => Kind::Object(ObjectKind::Tag),
        6 => {
            let mut next = byte(input)?;
            let mut distance = u64::from(next & 127);
            while next & 128 != 0 {
                next = byte(input)?;
                distance = distance
                    .checked_add(1)
                    .and_then(|n| n.checked_mul(128))
                    .and_then(|n| n.checked_add(u64::from(next & 127)))
                    .ok_or(Error::Malformed("OFS_DELTA distance"))?;
            }
            let base = offset
                .checked_sub(distance)
                .filter(|&base| distance != 0 && base >= PACK_HEADER)
                .ok_or(Error::Malformed("OFS_DELTA base offset"))?;
            Kind::Offset(base)
        }
        7 => {
            let mut id = [0; 32];
            let raw = &mut id[..hash.byte_len()];
            input.read_exact(raw)?;
            Kind::Reference(Oid::from_bytes(hash, raw)?)
        }
        _ => return Err(Error::Malformed("pack entry kind")),
    };
    Ok((kind, size as usize))
}

pub(super) enum Kind {
    Object(ObjectKind),
    Offset(u64),
    Reference(Oid),
}

fn byte(input: &mut impl Read) -> Result<u8, Error> {
    let mut next = [0];
    input.read_exact(&mut next)?;
    Ok(next[0])
}

fn integer(
    bytes: &mut impl Read,
    mut more: bool,
    mut value: u64,
    mut shift: u32,
) -> Result<u64, Error> {
    while more {
        let next = byte(bytes)?;
        let digit = u64::from(next & 127);
        if shift >= u64::BITS || digit > u64::MAX >> shift {
            return Err(Error::Malformed("pack variable-length integer"));
        }
        value |= digit << shift;
        shift += 7;
        more = next & 128 != 0;
    }
    Ok(value)
}

pub(super) fn apply_delta(base: &[u8], mut delta: &[u8]) -> Result<Vec<u8>, Error> {
    let source = integer(&mut delta, true, 0, 0)?;
    let target = integer(&mut delta, true, 0, 0)?;
    if source != base.len() as u64 {
        return Err(Error::Malformed("delta base size"));
    }
    if target > OBJECT_LIMIT as u64 {
        return Err(Error::Limit("delta result size"));
    }
    let mut result = Vec::new();
    // Consume instructions before reserving their output. A tiny corrupt
    // stream claiming a large result cannot force a large upfront allocation.
    while !delta.is_empty() {
        let command = byte(&mut delta)?;
        let data = if command & 128 != 0 {
            let offset = copy_operand(&mut delta, command, 4)?;
            let size = copy_operand(&mut delta, command >> 4, 3)?;
            let size = if size == 0 { 0x10000 } else { size };
            let (_, tail) = base
                .split_at_checked(offset)
                .ok_or(Error::Malformed("delta copy offset"))?;
            tail.get(..size)
                .ok_or(Error::Malformed("delta copy length"))?
        } else {
            if command == 0 {
                return Err(Error::Malformed("reserved delta instruction"));
            }
            let (literal, rest) = delta
                .split_at_checked(usize::from(command))
                .ok_or(Error::Malformed("truncated delta literal"))?;
            delta = rest;
            literal
        };
        if data.len() > target as usize - result.len() {
            return Err(Error::Malformed("delta result length"));
        }
        result
            .try_reserve(data.len())
            .map_err(|_| Error::Limit("delta allocation"))?;
        result.extend_from_slice(data);
    }
    if result.len() as u64 != target {
        return Err(Error::Malformed("delta result length"));
    }
    Ok(result)
}

fn copy_operand(bytes: &mut &[u8], flags: u8, count: u32) -> Result<usize, Error> {
    let mut value = 0;
    for shift in 0..count {
        if flags & (1 << shift) != 0 {
            value |= usize::from(byte(bytes)?) << (shift * 8);
        }
    }
    Ok(value)
}
