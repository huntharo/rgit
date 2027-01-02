//! Git pack v2 and pack index v2 (gitformat-pack).
pub(crate) mod point;
pub(crate) mod repack_plan;
pub(crate) mod transfer;
pub(crate) mod write;
use std::{
    collections::{BTreeMap, HashMap, HashSet},
    fs::File,
    io::{BufRead, BufReader, Read},
    ops::Range,
    sync::{Arc, Mutex},
};

use super::{
    Error, HashKind, ObjectKind, Oid,
    loose::{checksum, inflate_buffered, inflate_stream},
    odb::{BLOB_OBJECT_LIMIT, OBJECT_LIMIT, limit_for_kind, object_limit_for_kind},
};
use crate::fsx::Anchor;
use rgit_kernel::pack as codec;
use zlib_rs::{Inflate, InflateFlush, Status};

pub(super) const PACK_HEADER: u64 = codec::HEADER_LEN;
pub(super) const LARGE: u32 = 1 << 31;
/// File-backed streams only. In-memory encoders keep their smaller bound.
pub(crate) const MAX_STREAM_PACK: u64 = 64 * 1024 * 1024 * 1024;
/// Cumulative inflated ceiling for streaming pack indexing & transfer
/// (accommodates Linux-scale histories while still rejecting zip bombs).
pub(crate) const MAX_INFLATED_STREAM_PACK: u64 = 512 * 1024 * 1024 * 1024;
pub(crate) const MAX_PACK_OBJECTS: usize = 16_777_216;
/// Maximum object count per pack `.idx` or MIDX layer for bounded-memory
/// positional (`PointIndex` / `PointMidx`) and streaming readers (`2^29` =
/// 536.8M objects, staying below `LARGE = 1 << 31` and `u32::MAX` while
/// keeping `MAX_POSITIONAL_PACK_OBJECTS * BLOB_OBJECT_LIMIT` well inside `u64`).
pub(crate) const MAX_POSITIONAL_PACK_OBJECTS: usize = 1 << 29;
/// Upper bound on on-disk `.idx` / MIDX file length for bounded-memory
/// positional and streaming readers (32 GiB).
pub(crate) const MAX_POSITIONAL_INDEX_BYTES: u64 = 32 * 1024 * 1024 * 1024;

#[inline]
pub(crate) fn inflated_pack_limit(pack_len: u64) -> u64 {
    MAX_STREAM_PACK
        .max(pack_len.saturating_mul(256))
        .min(MAX_INFLATED_STREAM_PACK)
}
pub(super) const MAX_ROW_SIDECAR: usize = 12 + MAX_PACK_OBJECTS * 4 + 2 * 32;
pub(super) const FANOUT_SIZE: usize = 256 * 4;
const COMPRESSED_LIMIT: usize = OBJECT_LIMIT + 1024 * 1024;
const BLOB_COMPRESSED_LIMIT: usize = BLOB_OBJECT_LIMIT + 1024 * 1024;
/// Fixed bounded chunk size (64 KiB) for O(1)-memory streaming verification & raw copy.
pub(super) const STREAM_VERIFY_CHUNK: usize = 64 * 1024;

#[inline]
pub(super) const fn compressed_limit_for_kind(kind: Kind) -> usize {
    match kind {
        Kind::Object(ObjectKind::Blob) => BLOB_COMPRESSED_LIMIT,
        Kind::Object(ObjectKind::Commit | ObjectKind::Tree | ObjectKind::Tag)
        | Kind::Offset(_)
        | Kind::Reference(_) => COMPRESSED_LIMIT,
    }
}
/// Fixed aligned window size for large packs (1 MiB).
const PACK_WINDOW_SIZE: usize = 1024 * 1024;
/// Maximum resident windows per open pack (16 MiB bounded LRU cap).
const PACK_WINDOW_MAX_COUNT: usize = 16;
/// Only tiny packs at or below 64 KiB are buffered in a single whole-pack
/// window on open. Larger packs always use lazy bounded sliding windows so
/// cold point reads never allocate or read megabytes of unused pack bytes.
const WHOLE_PACK_THRESHOLD: u64 = 64 * 1024;
/// Initial lazy window size for cold point / medium-pack reads (32 KiB).
const LAZY_PACK_WINDOW_SIZE: usize = 32 * 1024;
/// Escalated window size for sustained header scans (64 KiB).
const SUSTAINED_PACK_WINDOW_SIZE: usize = 64 * 1024;
/// Escalated window size for long commit/tree history walks (256 KiB; 64
/// windows = 16 MiB bounded cap, matching `PACK_WINDOW_SIZE * PACK_WINDOW_MAX_COUNT`).
const HISTORY_PACK_WINDOW_SIZE: usize = 256 * 1024;
const HISTORY_PACK_WINDOW_MAX_COUNT: usize = 64;
/// Average record size floor above which large (> 8 MiB) unindexed-point packs
/// immediately use 1 MiB windows instead of small lazy windows.
const LARGE_OBJECT_AVG_BYTES: u64 = 16 * 1024;

pub(super) fn read_at_file(file: &mut File, buf: &mut [u8], offset: u64) -> std::io::Result<usize> {
    file_read_at(file, buf, offset)
}

fn file_read_at(file: &mut File, buf: &mut [u8], offset: u64) -> std::io::Result<usize> {
    super::odb::bump_pack_file_read();
    #[cfg(unix)]
    {
        use std::os::unix::fs::FileExt;
        loop {
            match file.read_at(buf, offset) {
                Err(err) if err.kind() == std::io::ErrorKind::Interrupted => continue,
                result => return result,
            }
        }
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::FileExt;
        loop {
            match file.seek_read(buf, offset) {
                Err(err) if err.kind() == std::io::ErrorKind::Interrupted => continue,
                result => return result,
            }
        }
    }
    #[cfg(not(any(unix, windows)))]
    {
        use std::io::{Seek, SeekFrom};
        file.seek(SeekFrom::Start(offset))?;
        loop {
            match file.read(buf) {
                Err(err) if err.kind() == std::io::ErrorKind::Interrupted => continue,
                result => return result,
            }
        }
    }
}

pub(super) fn file_read_exact_at(
    file: &mut File,
    mut buf: &mut [u8],
    mut offset: u64,
) -> std::io::Result<()> {
    while !buf.is_empty() {
        let n = file_read_at(file, buf, offset)?;
        if n == 0 {
            return Err(std::io::Error::new(
                std::io::ErrorKind::UnexpectedEof,
                "failed to fill whole buffer",
            ));
        }
        buf = &mut buf[n..];
        offset = offset.checked_add(n as u64).ok_or_else(|| {
            std::io::Error::new(std::io::ErrorKind::InvalidInput, "pack offset overflow")
        })?;
    }
    Ok(())
}

/// Hash exactly the pack bytes accepted by the sink, excluding the trailer.
pub(crate) struct PackStream<W> {
    sink: W,
    digest: super::loose::Checksum,
}

impl<W: std::io::Write> PackStream<W> {
    pub(crate) fn start(sink: W, hash: HashKind, count: usize) -> std::io::Result<Self> {
        use std::io::Write;
        if count > MAX_PACK_OBJECTS {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "pack object count",
            ));
        }
        let mut stream = Self {
            sink,
            digest: super::loose::Checksum::new(hash),
        };
        stream.write_all(write::HEADER)?;
        stream.write_all(&(count as u32).to_be_bytes())?;
        Ok(stream)
    }

    pub(crate) fn finish(mut self) -> Result<Oid, Error> {
        let id = self.digest.finish()?;
        self.sink.write_all(id.as_bytes())?;
        self.sink.flush()?;
        Ok(id)
    }
}

impl<W: std::io::Write> std::io::Write for PackStream<W> {
    fn write(&mut self, data: &[u8]) -> std::io::Result<usize> {
        let written = self.sink.write(data)?;
        self.digest.update(&data[..written]);
        Ok(written)
    }

    fn flush(&mut self) -> std::io::Result<()> {
        self.sink.flush()
    }
}

pub(crate) fn verify_pair(dir: &Anchor, name: &[u8], expected: Oid) -> Result<(), Error> {
    let kind = expected.kind();
    let idx = [&name[..name.len() - 5], b".idx"].concat();
    let raw = read_index(dir, &idx, kind, super::odb::PACK_INDEX_LIMIT)?
        .ok_or(Error::Malformed("missing pack index"))?;
    let index = Index::parse(kind, raw)?;
    if index.pack_hash() != expected {
        return Err(Error::Checksum("pack index name"));
    }
    Pack::open_verified(dir, name, kind, Some(&index))?;
    Ok(())
}

pub(crate) fn check_pack_trailer(pack: &Anchor, name: &[u8], oid: Oid) -> Result<(), Error> {
    let (mut file, meta) = pack.open_read(name)?;
    let width = oid.kind().byte_len();
    let start = meta
        .len
        .checked_sub(width as u64)
        .filter(|&length| length >= PACK_HEADER)
        .ok_or(Error::Malformed("pack trailer bounds"))?;
    let mut trailer = [0; 32];
    file_read_exact_at(&mut file, &mut trailer[..width], start)?;
    if &trailer[..width] != oid.as_bytes() {
        return Err(Error::Checksum("pack trailer name"));
    }
    Ok(())
}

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

/// A reverse index is optional. When present its permutation must be the
/// exact offset order derived independently from the forward index.
pub(crate) fn verify_reverse(dir: &Anchor, name: &[u8], kind: HashKind) -> Result<(), Error> {
    verify_reverse_with_index(dir, name, kind, None)
}

pub(super) fn verify_reverse_with_index(
    dir: &Anchor,
    name: &[u8],
    kind: HashKind,
    forward: Option<&Index>,
) -> Result<(), Error> {
    let stem = name
        .strip_suffix(b".idx")
        .ok_or(Error::Malformed("index name"))?;
    let Some(raw) = super::read_optional(dir, &[stem, b".rev"].concat(), MAX_ROW_SIDECAR)? else {
        return Ok(());
    };
    let data = verify_index(kind, &raw)?;
    let disk;
    let index = match forward {
        Some(index) => index,
        None => {
            let bytes = read_index(dir, name, kind, super::odb::PACK_INDEX_LIMIT)?
                .ok_or(Error::Malformed("missing forward index"))?;
            disk = Index::parse(kind, bytes)?;
            &disk
        }
    };
    let rows = reverse_rows(data, index.pack_hash, index.by_offset.len())?;
    if rows
        .as_chunks::<4>()
        .0
        .iter()
        .zip(&index.by_offset)
        .any(|(bytes, row)| *bytes != row.to_be_bytes())
    {
        return Err(Error::Malformed("pack reverse index"));
    }
    Ok(())
}

fn reverse_rows(data: &[u8], pack_hash: Oid, count: usize) -> Result<&[u8], Error> {
    let kind = pack_hash.kind();
    let end = 12 + count * 4;
    if data.len() != end + kind.byte_len()
        || &data[..8] != b"RIDX\0\0\0\x01"
        || word(data, 8)? != u32::from(rgit_kernel::commit_graph::hash_version(kind))
        || &data[end..] != pack_hash.as_bytes()
    {
        return Err(Error::Malformed("pack reverse index"));
    }
    Ok(&data[12..end])
}

/// Encode a Git `.rev` v1 reverse index from pack entries keyed in `.idx` OID order.
pub(crate) fn encode_reverse(
    pack_hash: Oid,
    entries: &BTreeMap<Oid, (u64, u32)>,
) -> Result<Vec<u8>, Error> {
    let kind = pack_hash.kind();
    let count = entries.len();
    let mut order: Vec<(u64, u32)> = entries
        .values()
        .enumerate()
        .map(|(row, &(offset, _))| (offset, row as u32))
        .collect();
    order.sort_unstable_by_key(|&(offset, _)| offset);
    encode_reverse_rows(
        pack_hash,
        order.into_iter().map(|(_, row)| row),
        count,
        kind,
    )
}

/// Encode a Git `.rev` v1 reverse index directly from a validated v2 `.idx` image.
pub(crate) fn encode_reverse_from_index(
    kind: HashKind,
    index_raw: &[u8],
) -> Result<Vec<u8>, Error> {
    let index = Index::parse(kind, index_raw.to_vec())?;
    encode_reverse_rows(
        index.pack_hash,
        index.by_offset.iter().copied(),
        index.by_offset.len(),
        kind,
    )
}

fn encode_reverse_rows(
    pack_hash: Oid,
    rows: impl IntoIterator<Item = u32>,
    count: usize,
    kind: HashKind,
) -> Result<Vec<u8>, Error> {
    let width = kind.byte_len();
    let total = 12usize
        .checked_add(
            count
                .checked_mul(4)
                .ok_or(Error::Limit("reverse index size"))?,
        )
        .and_then(|len| len.checked_add(width * 2))
        .filter(|&len| len <= MAX_ROW_SIDECAR)
        .ok_or(Error::Limit("reverse index size"))?;
    let mut out = Vec::with_capacity(total);
    out.extend_from_slice(b"RIDX\0\0\0\x01");
    out.extend_from_slice(&u32::from(rgit_kernel::commit_graph::hash_version(kind)).to_be_bytes());
    for row in rows {
        out.extend_from_slice(&row.to_be_bytes());
    }
    out.extend_from_slice(pack_hash.as_bytes());
    let file_hash = checksum(kind, out.as_slice())?;
    out.extend_from_slice(file_hash.as_bytes());
    Ok(out)
}

/// Encode a Git `.mtimes` v1 cruft-pack sidecar in `.idx` OID-sorted order.
pub(crate) fn encode_mtimes(
    pack_hash: Oid,
    entries: &BTreeMap<Oid, (u64, u32)>,
    mtimes: &BTreeMap<Oid, u32>,
) -> Result<Vec<u8>, Error> {
    let kind = pack_hash.kind();
    let width = kind.byte_len();
    let total = 12usize
        .checked_add(
            entries
                .len()
                .checked_mul(4)
                .ok_or(Error::Limit("pack mtimes size"))?,
        )
        .and_then(|len| len.checked_add(width * 2))
        .filter(|&len| len <= MAX_ROW_SIDECAR)
        .ok_or(Error::Limit("pack mtimes size"))?;
    let mut out = Vec::with_capacity(total);
    out.extend_from_slice(b"MTME\0\0\0\x01");
    out.extend_from_slice(&u32::from(rgit_kernel::commit_graph::hash_version(kind)).to_be_bytes());
    for id in entries.keys() {
        let mtime = mtimes.get(id).copied().unwrap_or(0);
        out.extend_from_slice(&mtime.to_be_bytes());
    }
    out.extend_from_slice(pack_hash.as_bytes());
    let file_hash = checksum(kind, out.as_slice())?;
    out.extend_from_slice(file_hash.as_bytes());
    Ok(out)
}

/// Parse and verify a `.mtimes` v1 sidecar against the expected pack hash and object count.
pub(crate) fn parse_mtimes(
    kind: HashKind,
    raw: &[u8],
    pack_hash: Oid,
    count: usize,
) -> Result<Vec<u32>, Error> {
    let data = verify_index(kind, raw)?;
    let end = 12usize
        .checked_add(
            count
                .checked_mul(4)
                .ok_or(Error::Malformed("pack mtimes length"))?,
        )
        .ok_or(Error::Malformed("pack mtimes length"))?;
    if data.len() != end + kind.byte_len()
        || &data[..8] != b"MTME\0\0\0\x01"
        || word(data, 8)? != u32::from(rgit_kernel::commit_graph::hash_version(kind))
        || &data[end..] != pack_hash.as_bytes()
    {
        return Err(Error::Malformed("pack mtimes"));
    }
    Ok(data[12..end]
        .as_chunks::<4>()
        .0
        .iter()
        .map(|bytes| u32::from_be_bytes(*bytes))
        .collect())
}

/// Read per-object mtimes from an optional `<stem>.mtimes` sidecar, keyed by OID.
pub(crate) fn read_mtimes(
    dir: &Anchor,
    idx_name: &[u8],
    kind: HashKind,
) -> Result<Option<BTreeMap<Oid, u32>>, Error> {
    let stem = idx_name
        .strip_suffix(b".idx")
        .ok_or(Error::Malformed("index name"))?;
    let Some(raw) = super::read_optional(dir, &[stem, b".mtimes"].concat(), MAX_ROW_SIDECAR)?
    else {
        return Ok(None);
    };
    let idx_bytes = read_index(dir, idx_name, kind, super::odb::PACK_INDEX_LIMIT)?
        .ok_or(Error::Malformed("missing forward index"))?;
    let index = Index::parse(kind, idx_bytes)?;
    let values = parse_mtimes(kind, &raw, index.pack_hash, index.object_count())?;
    let mut map = BTreeMap::new();
    for (row, mtime) in index.rows().zip(values) {
        let (oid, _) = row?;
        map.insert(oid, mtime);
    }
    Ok(Some(map))
}

/// Verify an optional `.mtimes` v1 sidecar against its pack index.
pub(super) fn verify_mtimes_with_index(
    dir: &Anchor,
    name: &[u8],
    kind: HashKind,
    forward: Option<&Index>,
) -> Result<(), Error> {
    let stem = name
        .strip_suffix(b".idx")
        .ok_or(Error::Malformed("index name"))?;
    let Some(raw) = super::read_optional(dir, &[stem, b".mtimes"].concat(), MAX_ROW_SIDECAR)?
    else {
        return Ok(());
    };
    let disk;
    let index = match forward {
        Some(index) => index,
        None => {
            let bytes = read_index(dir, name, kind, super::odb::PACK_INDEX_LIMIT)?
                .ok_or(Error::Malformed("missing forward index"))?;
            disk = Index::parse(kind, bytes)?;
            &disk
        }
    };
    parse_mtimes(kind, &raw, index.pack_hash, index.object_count())?;
    Ok(())
}

pub(super) fn object_count(fanout: &[u8]) -> Result<usize, Error> {
    object_count_bounded(fanout, MAX_PACK_OBJECTS)
}

pub(super) fn positional_object_count(fanout: &[u8]) -> Result<usize, Error> {
    object_count_bounded(fanout, MAX_POSITIONAL_PACK_OBJECTS)
}

fn object_count_bounded(fanout: &[u8], max_objects: usize) -> Result<usize, Error> {
    if fanout.len() != FANOUT_SIZE {
        return Err(Error::Malformed("object index fanout"));
    }
    let count = word(fanout, FANOUT_SIZE - 4)? as usize;
    if count > max_objects {
        return Err(Error::Limit("object index count"));
    }
    Ok(count)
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

pub(super) fn find_oid(fanout: &[u8], oids: &[u8], oid: Oid) -> Result<Option<usize>, Error> {
    find_oid_bytes(fanout, oids, oid.as_bytes())
}

/// [`find_oid`] for a name still in its table. `target` has the table's width.
fn find_oid_bytes(fanout: &[u8], oids: &[u8], target: &[u8]) -> Result<Option<usize>, Error> {
    let first = usize::from(*target.first().ok_or(Error::Malformed("object ID width"))?);
    let mut lo = if first == 0 {
        0
    } else {
        word(fanout, (first - 1) * 4)? as usize
    };
    let mut hi = word(fanout, first * 4)? as usize;
    let width = target.len();
    if lo > hi || hi > oids.len() / width {
        return Err(Error::Malformed("object index fanout"));
    }
    while lo < hi {
        let mid = lo + (hi - lo) / 2;
        #[cfg(test)]
        OID_PROBES.set(OID_PROBES.get() + 1);
        match oids[mid * width..][..width].cmp(target) {
            std::cmp::Ordering::Less => lo = mid + 1,
            std::cmp::Ordering::Greater => hi = mid,
            std::cmp::Ordering::Equal => return Ok(Some(mid)),
        }
    }
    Ok(None)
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
    by_offset: Vec<u32>,
    sorted_offsets: Vec<u64>,
    row_to_order: Vec<u32>,
    pack_hash: Oid,
}

#[derive(Clone, Copy)]
pub(crate) struct Entry {
    /// Physical ordinal in a complete index. Point and MIDX-only reads
    /// never participate in compressed record reuse.
    pub(super) position: u32,
    pub(super) oid: Option<Oid>,
    pub(crate) offset: u64,
    end: Option<u64>,
    crc: Option<u32>,
    stream_crc: Option<u32>,
}

impl Entry {
    /// Offset of the next record in pack order, when this entry came from a
    /// pack index rather than a bare MIDX offset.
    pub(super) fn end(&self) -> Option<u64> {
        self.end
    }

    pub(super) fn has_crc(&self) -> bool {
        self.crc.or(self.stream_crc).is_some()
    }

    /// A multi-pack index provides an offset and, when directly selected by
    /// OID, the expected object ID. It has no per-entry CRC or boundary.
    pub(super) fn from_offset(offset: u64, oid: Option<Oid>) -> Self {
        Self {
            position: u32::MAX,
            oid,
            offset,
            end: None,
            crc: None,
            stream_crc: None,
        }
    }
}

fn index_size_u64(
    kind: HashKind,
    count: usize,
    large: usize,
    max_objects: usize,
) -> Result<u64, Error> {
    if count > max_objects || large > count {
        return Err(Error::Limit("pack index size"));
    }
    let count = count as u64;
    let large = large as u64;
    let width = kind.byte_len() as u64;
    (8 + FANOUT_SIZE as u64)
        .checked_add(
            (count + 2)
                .checked_mul(width)
                .ok_or(Error::Limit("pack index size"))?,
        )
        .and_then(|n| n.checked_add(count.checked_add(large)?.checked_mul(8)?))
        .ok_or(Error::Limit("pack index size"))
}

fn index_size(kind: HashKind, count: usize, large: usize) -> Result<usize, Error> {
    // MAX_PACK_OBJECTS keeps even the widest layout below 1 GiB.
    usize::try_from(index_size_u64(kind, count, large, MAX_PACK_OBJECTS)?)
        .map_err(|_| Error::Limit("pack index size"))
}

pub(super) fn index_layout(
    header: &[u8; 8 + FANOUT_SIZE],
    kind: HashKind,
    len: u64,
) -> Result<(usize, usize), Error> {
    index_layout_bounded(header, kind, len, MAX_PACK_OBJECTS)
}

pub(super) fn positional_index_layout(
    header: &[u8; 8 + FANOUT_SIZE],
    kind: HashKind,
    len: u64,
) -> Result<(usize, usize), Error> {
    index_layout_bounded(header, kind, len, MAX_POSITIONAL_PACK_OBJECTS)
}

fn index_layout_bounded(
    header: &[u8; 8 + FANOUT_SIZE],
    kind: HashKind,
    len: u64,
    max_objects: usize,
) -> Result<(usize, usize), Error> {
    if &header[..8] != b"\xfftOc\0\0\0\x02" {
        return Err(Error::Unsupported("pack index format other than v2"));
    }
    let count = object_count_bounded(&header[8..], max_objects)?;
    let fanout = header[8..].as_chunks::<4>().0;
    if !fanout.is_sorted() {
        return Err(Error::Malformed("object index fanout"));
    }
    let min = index_size_u64(kind, count, 0, max_objects)?;
    let max = min
        .checked_add(
            (count as u64)
                .checked_mul(8)
                .ok_or(Error::Limit("pack index size"))?,
        )
        .ok_or(Error::Limit("pack index size"))?;
    if len < min || len > max || !(len - min).is_multiple_of(8) {
        return Err(Error::Malformed("pack index length"));
    }
    Ok((count, ((len - min) / 8) as usize))
}

/// Header-only object count for a pack v2 `.idx` file (reads 1,032 bytes).
pub(super) fn idx_object_count(dir: &Anchor, name: &[u8], hash: HashKind) -> Result<usize, Error> {
    let (mut file, meta) = dir.open_read(name)?;
    if meta.len > MAX_POSITIONAL_INDEX_BYTES {
        return Err(Error::Limit("repository file size"));
    }
    let mut header = [0; 8 + FANOUT_SIZE];
    file.read_exact(&mut header)?;
    let (count, _) = positional_index_layout(&header, hash, meta.len)?;
    Ok(count)
}

/// Inventory only. Never use these unauthenticated counts or membership
/// probes for object reads, verification or pruning.
pub(crate) fn count_index(
    dir: &Anchor,
    name: &[u8],
    hash: HashKind,
    loose: &mut HashSet<crate::ObjectId>,
) -> Result<(usize, usize, u64), Error> {
    let (mut file, meta) = dir.open_read(name)?;
    let mut header = [0; 8 + FANOUT_SIZE];
    file.read_exact(&mut header)?;
    let width = hash.byte_len();
    let (fanout, start, stride) = if header.starts_with(b"\xfftOc") {
        match word(&header, 4)? {
            2 => {
                positional_index_layout(&header, hash, meta.len)?;
            }
            3 => {}
            _ => return Err(Error::Unsupported("pack index version")),
        }
        (&header[8..], header.len(), width)
    } else {
        // v1 interleaves each name with its preceding four-byte offset.
        (&header[..FANOUT_SIZE], FANOUT_SIZE + 4, width + 4)
    };
    let count = positional_object_count(fanout)?;
    let min_len = (start as u64)
        .checked_add(
            (stride as u64)
                .checked_mul(count as u64)
                .ok_or(Error::Malformed("pack index layout"))?,
        )
        .and_then(|n| n.checked_add(width as u64))
        .ok_or(Error::Malformed("pack index layout"))?;
    if !fanout.as_chunks::<4>().0.is_sorted() || meta.len < min_len {
        return Err(Error::Malformed("pack index layout"));
    }
    // Fast O(1) path: when there are no loose objects left to check for
    // prune-packable duplicates, the 1,032-byte fanout header already gave us
    // the exact `in-pack` count without touching the OID table.
    let original = loose.len();
    if original == 0 || count == 0 {
        return Ok((count, 0, meta.len));
    }
    let mut fanout_bounds = [0usize; 257];
    for i in 0..256 {
        fanout_bounds[i + 1] = word(fanout, i * 4)? as usize;
    }
    let mut sorted_loose: Vec<crate::ObjectId> = loose.iter().copied().collect();
    sorted_loose.sort_unstable();
    let mut matches = Vec::new();
    let oid_table_bytes = count.saturating_mul(stride);
    let oid_pages = oid_table_bytes.div_ceil(8192);
    if oid_table_bytes <= 4 * 1024 * 1024 && original >= 32 {
        // Small/medium OID table with dozens+ loose objects: one sequential read
        // avoids up to 256 per-bucket `pread64` syscalls.
        let mut table = vec![0u8; oid_table_bytes];
        file_read_exact_at(&mut file, &mut table, start as u64)?;
        let mut prev_bucket = usize::MAX;
        let mut prev_row = 0usize;
        for &id in &sorted_loose {
            let bytes = id.as_bytes();
            let bucket = usize::from(bytes[0]);
            let (mut lo, mut hi) = (fanout_bounds[bucket], fanout_bounds[bucket + 1]);
            if bucket == prev_bucket {
                lo = lo.max(prev_row);
            } else {
                prev_bucket = bucket;
            }
            while lo < hi {
                let mid = lo + (hi - lo) / 2;
                if &table[mid * stride..][..width] < bytes {
                    lo = mid + 1;
                } else {
                    hi = mid;
                }
            }
            if lo < fanout_bounds[bucket + 1] && &table[lo * stride..][..width] == bytes {
                matches.push(id);
                prev_row = lo + 1;
            } else {
                prev_row = lo;
            }
        }
    } else if original.saturating_mul(2) < oid_pages {
        // Sparse/moderate loose set: sorted 8 KiB interpolation-windowed lookup.
        // Reuses the active page across nearby loose OIDs and touches ~1 page per
        // loose object instead of 12-20 tiny pread64s or scanning the whole .idx.
        let win_rows = (8192 / stride).max(1);
        let mut buf = vec![0u8; win_rows * stride];
        let mut win_start = 0usize;
        let mut win_len = 0usize;
        let mut prev_bucket = usize::MAX;
        let mut prev_row = 0usize;
        for &id in &sorted_loose {
            let bytes = id.as_bytes();
            let bucket = usize::from(bytes[0]);
            let (mut lo, mut hi) = (fanout_bounds[bucket], fanout_bounds[bucket + 1]);
            if bucket == prev_bucket {
                lo = lo.max(prev_row);
            } else {
                prev_bucket = bucket;
            }
            if lo >= hi {
                continue;
            }
            let mut found = None;
            if win_len > 0 {
                let s = lo.max(win_start);
                let e = hi.min(win_start + win_len);
                if s < e {
                    let first_k = &buf[(s - win_start) * stride..][..width];
                    let last_k = &buf[(e - 1 - win_start) * stride..][..width];
                    if bytes >= first_k && bytes <= last_k {
                        let (mut l, mut r) = (s, e);
                        while l < r {
                            let mid = l + (r - l) / 2;
                            if &buf[(mid - win_start) * stride..][..width] < bytes {
                                l = mid + 1;
                            } else {
                                r = mid;
                            }
                        }
                        if l < e && &buf[(l - win_start) * stride..][..width] == bytes {
                            found = Some(l);
                        } else {
                            prev_row = l;
                            continue;
                        }
                    } else if bytes < first_k {
                        hi = s;
                    } else {
                        lo = e;
                    }
                }
            }
            if found.is_none() && lo < hi {
                let b_lo = fanout_bounds[bucket];
                let b_hi = fanout_bounds[bucket + 1];
                let frac = u64::from(u16::from_be_bytes([bytes[1], bytes[2]]));
                let est = (b_lo + (((b_hi - b_lo) as u64 * frac) >> 16) as usize).clamp(lo, hi - 1);
                let mut probe = est;
                loop {
                    let half = win_rows / 2;
                    let w_start = probe.saturating_sub(half).max(lo);
                    let w_len = (hi - w_start).min(win_rows);
                    let slice = &mut buf[..w_len * stride];
                    file_read_exact_at(
                        &mut file,
                        slice,
                        start as u64 + w_start as u64 * stride as u64,
                    )?;
                    win_start = w_start;
                    win_len = w_len;
                    let first_k = &slice[..width];
                    let last_k = &slice[(w_len - 1) * stride..][..width];
                    if bytes < first_k {
                        hi = w_start;
                        if lo >= hi {
                            break;
                        }
                        probe = lo + (hi - lo) / 2;
                    } else if bytes > last_k {
                        lo = w_start + w_len;
                        if lo >= hi {
                            break;
                        }
                        probe = lo + (hi - lo) / 2;
                    } else {
                        let (mut l, mut r) = (0usize, w_len);
                        while l < r {
                            let mid = l + (r - l) / 2;
                            if &slice[mid * stride..][..width] < bytes {
                                l = mid + 1;
                            } else {
                                r = mid;
                            }
                        }
                        if l < w_len && &slice[l * stride..][..width] == bytes {
                            found = Some(w_start + l);
                        } else {
                            prev_row = w_start + l;
                        }
                        break;
                    }
                }
            }
            if let Some(row) = found {
                prev_row = row + 1;
                matches.push(id);
            }
        }
    } else {
        // Dense loose set: scan only buckets that contain loose candidates in
        // 64 KiB sequential chunks and binary-search sorted candidates inside
        // each chunk (zero per-row HashSet hashing).
        let chunk_rows = (STREAM_VERIFY_CHUNK / stride).max(1);
        let mut buffer = vec![0u8; chunk_rows * stride];
        let mut li = 0usize;
        while li < sorted_loose.len() {
            let bucket = usize::from(sorted_loose[li].as_bytes()[0]);
            let mut l_end = li + 1;
            while l_end < sorted_loose.len()
                && usize::from(sorted_loose[l_end].as_bytes()[0]) == bucket
            {
                l_end += 1;
            }
            let (b_lo, b_hi) = (fanout_bounds[bucket], fanout_bounds[bucket + 1]);
            let mut pos = b_lo;
            let mut cur = li;
            while pos < b_hi && cur < l_end {
                let rows = (b_hi - pos).min(chunk_rows);
                let chunk = &mut buffer[..rows * stride];
                file_read_exact_at(&mut file, chunk, start as u64 + pos as u64 * stride as u64)?;
                let last_key = &chunk[(rows - 1) * stride..][..width];
                let mut row_lo = 0usize;
                while cur < l_end {
                    let target = sorted_loose[cur].as_bytes();
                    if target > last_key {
                        break;
                    }
                    let (mut l, mut r) = (row_lo, rows);
                    while l < r {
                        let mid = l + (r - l) / 2;
                        if &chunk[mid * stride..][..width] < target {
                            l = mid + 1;
                        } else {
                            r = mid;
                        }
                    }
                    if l < rows && &chunk[l * stride..][..width] == target {
                        matches.push(sorted_loose[cur]);
                        row_lo = l + 1;
                    } else {
                        row_lo = l;
                    }
                    cur += 1;
                }
                pos += rows;
            }
            li = l_end;
        }
    }
    if loose.capacity() > original.saturating_mul(4) {
        loose.shrink_to_fit();
    }
    for id in matches {
        loose.remove(&id);
    }
    Ok((count, original - loose.len(), meta.len))
}

/// Check the v2 layout on the same anchored handle before allocating the
/// full index. The caller still authenticates the complete bytes.
pub(crate) fn read_index(
    dir: &Anchor,
    name: &[u8],
    hash: HashKind,
    limit: usize,
) -> Result<Option<Vec<u8>>, Error> {
    read_metadata(dir, name, limit, |header, len| {
        let Some(header) = header.first_chunk() else {
            return Err(Error::Malformed("pack index fanout"));
        };
        index_layout(header, hash, len).map(drop)
    })
}

/// Read enough for a v2 fanout or a complete MIDX chunk directory. Check
/// framing before reserving a large buffer. A file that changes length
/// during the read is never accepted as the original snapshot.
pub(crate) fn read_metadata(
    dir: &Anchor,
    name: &[u8],
    limit: usize,
    check: impl FnOnce(&[u8], u64) -> Result<(), Error>,
) -> Result<Option<Vec<u8>>, Error> {
    let (mut file, meta) = match dir.open_read(name) {
        Ok(entry) => entry,
        Err(crate::Error::Io(err)) if err.kind() == std::io::ErrorKind::NotFound => {
            return Ok(None);
        }
        Err(err) => return Err(err.into()),
    };
    if meta.len > limit.min(super::odb::PACK_INDEX_LIMIT) as u64 {
        return Err(Error::Limit("repository file size"));
    }
    let mut header = [0; 4096];
    let prefix = &mut header[..(meta.len as usize).min(4096)];
    file.read_exact(prefix)?;
    if meta.len > 4096 {
        check(prefix, meta.len)?;
    }
    let mut raw = Vec::new();
    raw.try_reserve_exact(meta.len as usize)
        .map_err(|_| Error::Limit("repository file size"))?;
    raw.extend_from_slice(prefix);
    raw.resize(meta.len as usize, 0);
    file.read_exact(&mut raw[prefix.len()..])?;
    if file.read(&mut [0])? != 0 {
        return Err(Error::Malformed("pack index length"));
    }
    Ok(Some(raw))
}

/// Directory of physical ordinals for one open pack. A page contains
/// strictly increasing record starts, so the exact check never leaves
/// 4 KiB of pack address space, even on a malformed input. Only build
/// after opening the pack has checked the last offset against its length.
pub(super) struct PackPositions {
    first: Vec<u32>,
}

impl PackPositions {
    const SHIFT: u32 = 12;

    pub(super) fn new(index: &Index) -> Self {
        let pages = index
            .sorted_offsets
            .last()
            .map_or(0, |&off| (off >> Self::SHIFT) as usize + 1);
        let mut first = Vec::with_capacity(pages + 1);
        for (pos, &off) in index.sorted_offsets.iter().enumerate() {
            let page = (off >> Self::SHIFT) as usize;
            if page >= first.len() {
                first.resize(page + 1, pos as u32);
            }
        }
        first.push(index.object_count() as u32);
        Self { first }
    }

    pub(super) fn at(&self, index: &Index, offset: u64) -> Result<Entry, Error> {
        index.entry_at(self.order_of(index, offset)?)
    }

    /// The physical position of the record starting at `offset`.
    pub(super) fn order_of(&self, index: &Index, offset: u64) -> Result<usize, Error> {
        let page = (offset >> Self::SHIFT) as usize;
        let invalid = Error::Malformed("pack offset outside index");
        let Some(&end) = self.first.get(page + 1) else {
            return Err(invalid);
        };
        let start = self.first[page] as usize;
        index.sorted_offsets[start..end as usize]
            .iter()
            .position(|&off| off == offset)
            .map(|rel| start + rel)
            .ok_or(invalid)
    }
}

/// Rows in increasing offset order. Sorting row numbers through the offset
/// table costs a cache miss per comparison on a multi-million-row index, so
/// pack each row beside its offset and sort the words themselves.
fn physical_order(offsets: &[u64]) -> Vec<u32> {
    const ROW_BITS: u32 = MAX_PACK_OBJECTS.trailing_zeros();
    let count = offsets.len();
    if count > MAX_PACK_OBJECTS || offsets.iter().any(|&offset| offset >> (64 - ROW_BITS) != 0) {
        let mut rows: Vec<_> = (0..count as u32).collect();
        rows.sort_unstable_by_key(|&row| offsets[row as usize]);
        return rows;
    }
    let mut keys: Vec<u64> = offsets
        .iter()
        .zip(0u64..)
        .map(|(&offset, row)| offset << ROW_BITS | row)
        .collect();
    keys.sort_unstable();
    keys.into_iter()
        .map(|key| (key & ((1 << ROW_BITS) - 1)) as u32)
        .collect()
}

impl Index {
    /// Stream a checked OID table for bulk presence checks. No reverse
    /// offset map or retained index bytes are needed for this merge.
    pub(super) fn visit_ids(
        dir: &Anchor,
        name: &[u8],
        kind: HashKind,
        budget: &mut usize,
        mut visit: impl FnMut(&[u8]),
    ) -> Result<Oid, Error> {
        let (mut file, meta) = dir.open_read(name)?;
        if meta.len > (*budget).min(super::odb::PACK_INDEX_LIMIT) as u64 {
            return Err(Error::Limit("repository file size"));
        }
        *budget -= meta.len as usize;
        let width = kind.byte_len();
        let mut digest = super::loose::Checksum::new(kind);
        let mut header = [0; 8 + FANOUT_SIZE];
        file.read_exact(&mut header)?;
        digest.update(&header);
        let (count, _) = index_layout(&header, kind, meta.len)?;
        let mut buf = vec![0; 8192 * width];
        let mut remaining = count;
        while remaining != 0 {
            let n = remaining.min(8192);
            let block = &mut buf[..n * width];
            file.read_exact(block)?;
            digest.update(block);
            for id in block.chunks_exact(width) {
                visit(id);
            }
            remaining -= n;
        }
        let mut rest = meta.len as usize - header.len() - count * width - 2 * width;
        while rest != 0 {
            let n = rest.min(buf.len());
            file.read_exact(&mut buf[..n])?;
            digest.update(&buf[..n]);
            rest -= n;
        }
        file.read_exact(&mut buf[..2 * width])?;
        digest.update(&buf[..width]);
        if digest.finish()?.as_bytes() != &buf[width..2 * width] || file.read(&mut [0])? != 0 {
            return Err(Error::Checksum("object index"));
        }
        Ok(Oid::from_bytes(kind, &buf[..width])?)
    }

    pub(super) fn parse(kind: HashKind, raw: Vec<u8>) -> Result<Self, Error> {
        Self::parse_ordered(kind, raw, None)
    }

    /// A single-pack MIDX already contains a candidate physical order.
    /// Strictly increasing offsets over all rows prove it is a permutation.
    pub(super) fn parse_ordered(
        kind: HashKind,
        raw: Vec<u8>,
        order: Option<&[usize]>,
    ) -> Result<Self, Error> {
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
        // Fanout counts are u32 on disk, including on 64-bit hosts.
        let by_offset: Vec<u32> = if let Some(order) = order {
            if order.len() != count || order.iter().any(|&row| row >= count) {
                return Err(Error::Malformed("MIDX disagrees with pack index"));
            }
            order.iter().map(|&row| row as u32).collect()
        } else {
            physical_order(&offsets)
        };
        if by_offset
            .first()
            .is_some_and(|&row| offsets[row as usize] != PACK_HEADER)
            || by_offset
                .windows(2)
                .any(|pair| offsets[pair[0] as usize] >= offsets[pair[1] as usize])
        {
            return Err(Error::Malformed("pack index offsets"));
        }
        let mut sorted_offsets = Vec::with_capacity(count);
        let mut row_to_order = vec![0u32; count];
        for (order_idx, &row) in by_offset.iter().enumerate() {
            sorted_offsets.push(offsets[row as usize]);
            row_to_order[row as usize] = order_idx as u32;
        }
        let pack_hash = Oid::from_bytes(kind, &body[trailer..])?;
        Ok(Self {
            kind,
            raw,
            oids: start..crc,
            crc,
            offsets,
            by_offset,
            sorted_offsets,
            row_to_order,
            pack_hash,
        })
    }

    pub(super) fn pack_hash(&self) -> Oid {
        self.pack_hash
    }

    pub(super) fn into_bytes(self) -> Vec<u8> {
        self.raw
    }

    pub(super) fn as_bytes(&self) -> &[u8] {
        &self.raw
    }

    pub(super) fn raw_oids(&self) -> &[u8] {
        &self.raw[self.oids.clone()]
    }

    pub(super) fn object_count(&self) -> usize {
        self.offsets.len()
    }

    #[inline]
    pub(super) fn offset_at_order(&self, order: usize) -> u64 {
        self.sorted_offsets[order]
    }

    #[inline]
    pub(super) fn offset_at_order_end(&self, order: usize, data_end: u64) -> u64 {
        self.sorted_offsets
            .get(order + 1)
            .copied()
            .unwrap_or(data_end)
    }

    #[inline]
    pub(super) fn order_of_offset(&self, offset: u64) -> Option<usize> {
        self.sorted_offsets.binary_search(&offset).ok()
    }

    pub(super) fn offsets(&self) -> impl Iterator<Item = u64> + '_ {
        self.offsets.iter().copied()
    }

    /// The OID-table row of the record at physical position `order`.
    #[inline]
    pub(super) fn row_at_order(&self, order: usize) -> usize {
        self.by_offset[order] as usize
    }

    /// The physical position of the record named by OID-table row `row`.
    #[inline]
    pub(super) fn order_of_row(&self, row: usize) -> Option<usize> {
        self.row_to_order.get(row).map(|&o| o as usize)
    }

    /// The OID-table row naming `oid`, if this pack stores it.
    pub(super) fn row_of(&self, oid: Oid) -> Result<Option<usize>, Error> {
        find_oid(
            &self.raw[8..8 + FANOUT_SIZE],
            &self.raw[self.oids.clone()],
            oid,
        )
    }

    pub(super) fn oid_at_row(&self, row: usize) -> Result<Oid, Error> {
        let width = self.kind.byte_len();
        let name = self.raw[self.oids.clone()]
            .get(row * width..(row + 1) * width)
            .ok_or(Error::Malformed("pack index row"))?;
        Ok(Oid::from_bytes(self.kind, name)?)
    }

    #[inline]
    pub(super) fn oid_at_order(&self, order: usize) -> Result<Oid, Error> {
        let row = self.by_offset[order] as usize;
        let width = self.kind.byte_len();
        Ok(Oid::from_bytes(
            self.kind,
            &self.raw[self.oids.start + row * width..][..width],
        )?)
    }

    #[inline]
    pub(super) fn crc_at_order(&self, order: usize) -> Result<u32, Error> {
        let row = self.by_offset[order] as usize;
        word(&self.raw, self.crc + row * 4)
    }

    #[inline]
    pub(super) fn by_offset(&self) -> &[u32] {
        &self.by_offset
    }

    pub(super) fn rows(&self) -> impl Iterator<Item = Result<(Oid, u64), Error>> + '_ {
        self.raw[self.oids.clone()]
            .chunks_exact(self.kind.byte_len())
            .zip(self.offsets.iter().copied())
            .map(|(bytes, offset)| Ok((Oid::from_bytes(self.kind, bytes)?, offset)))
    }

    pub(super) fn find_offset(&self, oid: Oid) -> Result<Option<u64>, Error> {
        Ok(find_oid(
            &self.raw[8..8 + FANOUT_SIZE],
            &self.raw[self.oids.clone()],
            oid,
        )?
        .map(|row| self.offsets[row]))
    }

    pub(super) fn find(&self, oid: Oid) -> Result<Option<Entry>, Error> {
        let Some(row) = self.row_of(oid)? else {
            return Ok(None);
        };
        let order = self.row_to_order[row] as usize;
        self.entry_at(order).map(Some)
    }

    pub(super) fn with_prefix<'a>(
        &'a self,
        prefix: &'a [u8],
        digits: usize,
    ) -> impl Iterator<Item = Result<Oid, Error>> + 'a {
        oids_with_prefix(self.kind, &self.raw[self.oids.clone()], prefix, digits)
    }

    pub(super) fn at(&self, offset: u64) -> Result<Entry, Error> {
        #[cfg(test)]
        OFFSET_SEARCHES.set(OFFSET_SEARCHES.get() + 1);
        let order = self
            .sorted_offsets
            .binary_search(&offset)
            .map_err(|_| Error::Malformed("pack offset outside index"))?;
        self.entry_at(order)
    }

    pub(super) fn entries_in_pack_order(
        &self,
    ) -> impl ExactSizeIterator<Item = Result<Entry, Error>> + '_ {
        (0..self.by_offset.len()).map(|order| self.entry_at(order))
    }

    /// Rows `range` of the physical order. Skipping an iterator over the
    /// whole index would decode every earlier row once per batch.
    pub(super) fn entries_in(
        &self,
        range: std::ops::Range<usize>,
    ) -> impl ExactSizeIterator<Item = Result<Entry, Error>> + '_ {
        range.map(|order| self.entry_at(order))
    }

    pub(super) fn entry_at(&self, order: usize) -> Result<Entry, Error> {
        super::odb::bump_pack_index_row();
        let row = self.by_offset[order] as usize;
        let offset = self.sorted_offsets[order];
        let width = self.kind.byte_len();
        let oid = Oid::from_bytes(
            self.kind,
            &self.raw[self.oids.start + row * width..][..width],
        )?;
        let end = self.sorted_offsets.get(order + 1).copied();
        let crc = word(&self.raw, self.crc + row * 4)?;
        Ok(Entry {
            position: order as u32,
            oid: Some(oid),
            offset,
            end,
            crc: Some(crc),
            stream_crc: None,
        })
    }
}

const SHARED_POOL_SHARDS: usize = 32;
pub(super) const SCATTERED_WINDOW_SIZE: usize = 64 * 1024;

struct SharedWindowSlot {
    offset: u64,
    data: Arc<Vec<u8>>,
    last_used: u64,
}

struct SharedWindowShard {
    slots: Vec<SharedWindowSlot>,
    by_offset: HashMap<u64, usize>,
    max_slots: usize,
    clock: u64,
}

impl SharedWindowShard {
    fn new(max_slots: usize) -> Self {
        Self {
            slots: Vec::new(),
            by_offset: HashMap::new(),
            max_slots,
            clock: 0,
        }
    }

    fn get(&mut self, offset: u64) -> Option<Arc<Vec<u8>>> {
        let &idx = self.by_offset.get(&offset)?;
        self.clock = self.clock.wrapping_add(1);
        let slot = &mut self.slots[idx];
        slot.last_used = self.clock;
        Some(Arc::clone(&slot.data))
    }

    fn insert(&mut self, offset: u64, data: Arc<Vec<u8>>) {
        if self.max_slots == 0 {
            return;
        }
        if let Some(&idx) = self.by_offset.get(&offset) {
            self.clock = self.clock.wrapping_add(1);
            self.slots[idx].last_used = self.clock;
            return;
        }
        self.clock = self.clock.wrapping_add(1);
        let slot = SharedWindowSlot {
            offset,
            data,
            last_used: self.clock,
        };
        if self.slots.len() < self.max_slots {
            let idx = self.slots.len();
            self.slots.push(slot);
            self.by_offset.insert(offset, idx);
        } else {
            let evict = self
                .slots
                .iter()
                .enumerate()
                .min_by_key(|(_, s)| s.last_used)
                .map_or(0, |(i, _)| i);
            let old_off = self.slots[evict].offset;
            self.by_offset.remove(&old_off);
            self.slots[evict] = slot;
            self.by_offset.insert(offset, evict);
        }
    }
}

/// Sharded read-only 64 KiB pack window cache shared across parallel repack workers.
/// Strictly bounded in RAM (`budget_bytes`), lock-free on per-worker L0 hits, and
/// issues `pread64` completely outside shard locks on misses.
pub(super) struct SharedPackWindows {
    shards: [Mutex<SharedWindowShard>; SHARED_POOL_SHARDS],
}

impl SharedPackWindows {
    pub(super) fn new(budget_bytes: usize) -> Self {
        let total_windows = budget_bytes / SCATTERED_WINDOW_SIZE;
        let base = total_windows / SHARED_POOL_SHARDS;
        let rem = total_windows % SHARED_POOL_SHARDS;
        Self {
            shards: std::array::from_fn(|i| {
                let cap = base + usize::from(i < rem);
                Mutex::new(SharedWindowShard::new(cap))
            }),
        }
    }

    #[cfg(test)]
    fn total_capacity_windows(&self) -> usize {
        self.shards
            .iter()
            .map(|s| s.lock().map_or(0, |g| g.max_slots))
            .sum()
    }

    #[inline]
    fn shard_idx(offset: u64) -> usize {
        ((offset / SCATTERED_WINDOW_SIZE as u64) as usize) & (SHARED_POOL_SHARDS - 1)
    }

    fn get(&self, offset: u64) -> Option<Arc<Vec<u8>>> {
        self.shards[Self::shard_idx(offset)]
            .lock()
            .ok()
            .and_then(|mut s| s.get(offset))
    }

    fn insert(&self, offset: u64, data: Arc<Vec<u8>>) {
        if let Ok(mut s) = self.shards[Self::shard_idx(offset)].lock() {
            s.insert(offset, data);
        }
    }
}

enum WindowData {
    Owned(Vec<u8>),
    Shared(Arc<Vec<u8>>),
}

impl WindowData {
    #[inline]
    fn as_slice(&self) -> &[u8] {
        match self {
            Self::Owned(v) => v.as_slice(),
            Self::Shared(a) => a.as_slice(),
        }
    }

    #[inline]
    fn len(&self) -> usize {
        self.as_slice().len()
    }

    #[inline]
    fn get(&self, range: Range<usize>) -> Option<&[u8]> {
        self.as_slice().get(range)
    }

    fn take_owned_buf(&mut self, len: usize) -> Vec<u8> {
        match self {
            Self::Owned(v) => {
                let mut buf = std::mem::take(v);
                buf.resize(len, 0);
                buf
            }
            Self::Shared(_) => vec![0u8; len],
        }
    }
}

struct PackWindow {
    offset: u64,
    data: WindowData,
    last_used: u64,
}

/// Only unplanned point lookups graduate to sustained windows.
#[derive(Clone, Copy)]
enum HeaderReads {
    Adaptive(u8),
    Windowed,
    Direct,
}

struct PackWindowCache {
    file_len: u64,
    window_size: usize,
    max_windows: usize,
    whole_pack_threshold: u64,
    windows: Vec<PackWindow>,
    by_offset: HashMap<u64, usize>,
    last_idx: usize,
    clock: u64,
    header_reads: HeaderReads,
    shared: Option<Arc<SharedPackWindows>>,
}

impl PackWindowCache {
    // A small index can describe a multi-megabyte pack. Bound the
    // first fill for scattered tree and commit reads on incremental packs.
    fn indexed(file_len: u64) -> Self {
        let mut cache = Self::new(file_len);
        if file_len <= 64 * 1024 * 1024 {
            cache.window_size = LAZY_PACK_WINDOW_SIZE;
            cache.max_windows = 64;
        } else {
            cache.window_size = SUSTAINED_PACK_WINDOW_SIZE;
            cache.max_windows = 128;
        }
        cache
    }

    fn new(file_len: u64) -> Self {
        Self {
            file_len,
            window_size: PACK_WINDOW_SIZE,
            max_windows: PACK_WINDOW_MAX_COUNT,
            whole_pack_threshold: WHOLE_PACK_THRESHOLD,
            windows: Vec::new(),
            by_offset: HashMap::new(),
            last_idx: 0,
            clock: 0,
            header_reads: HeaderReads::Adaptive(0),
            shared: None,
        }
    }

    fn with_whole_pack(file_len: u64, data: Arc<Vec<u8>>) -> Self {
        let mut by_offset = HashMap::with_capacity(1);
        by_offset.insert(0, 0);
        Self {
            file_len,
            window_size: PACK_WINDOW_SIZE,
            max_windows: PACK_WINDOW_MAX_COUNT,
            whole_pack_threshold: file_len,
            windows: vec![PackWindow {
                offset: 0,
                data: WindowData::Shared(data),
                last_used: 1,
            }],
            by_offset,
            last_idx: 0,
            clock: 1,
            header_reads: HeaderReads::Adaptive(0),
            shared: None,
        }
    }

    #[cfg(test)]
    fn with_config(
        file_len: u64,
        window_size: usize,
        max_windows: usize,
        whole_pack_threshold: u64,
    ) -> Self {
        Self {
            file_len,
            window_size,
            max_windows,
            whole_pack_threshold,
            windows: Vec::new(),
            by_offset: HashMap::new(),
            last_idx: 0,
            clock: 0,
            header_reads: HeaderReads::Adaptive(0),
            shared: None,
        }
    }

    fn clear_windows(&mut self) {
        self.windows.clear();
        self.by_offset.clear();
        self.last_idx = 0;
    }

    fn whole_pack_slice(&self) -> Option<&[u8]> {
        if self.file_len > self.whole_pack_threshold {
            return None;
        }
        let w = self.windows.first()?;
        (w.offset == 0 && w.data.len() as u64 == self.file_len).then_some(w.data.as_slice())
    }

    fn truncate_windows(&mut self, keep: usize) {
        if self.windows.len() > keep {
            for w in &self.windows[keep..] {
                self.by_offset.remove(&w.offset);
            }
            self.windows.truncate(keep);
            if self.last_idx >= self.windows.len() {
                self.last_idx = 0;
            }
        }
    }

    fn record_crc(
        &mut self,
        file: &mut File,
        mut at: u64,
        end: u64,
    ) -> Result<crc32fast::Hasher, Error> {
        let mut crc = crc32fast::Hasher::new();
        while at < end {
            let bytes = self.slice_at(file, at)?;
            let n = bytes.len().min((end - at) as usize);
            if n == 0 {
                return Err(Error::Malformed("truncated pack entry"));
            }
            crc.update(&bytes[..n]);
            at += n as u64;
        }
        Ok(crc)
    }

    fn find_window(&self, pos: u64) -> Option<usize> {
        if let Some(w) = self.windows.get(self.last_idx)
            && pos >= w.offset
            && pos - w.offset < w.data.len() as u64
        {
            return Some(self.last_idx);
        }
        let key = if self.file_len <= self.whole_pack_threshold {
            0u64
        } else {
            let ws = self.window_size as u64;
            (pos / ws) * ws
        };
        if let Some(&idx) = self.by_offset.get(&key)
            && let Some(w) = self.windows.get(idx)
            && pos >= w.offset
            && pos - w.offset < w.data.len() as u64
        {
            return Some(idx);
        }
        None
    }

    fn ensure_window(&mut self, file: &mut File, pos: u64) -> std::io::Result<Option<usize>> {
        if pos >= self.file_len {
            return Ok(None);
        }
        if let Some(idx) = self.find_window(pos) {
            self.last_idx = idx;
            self.clock = self.clock.wrapping_add(1);
            self.windows[idx].last_used = self.clock;
            super::odb::bump_pack_window_hit();
            return Ok(Some(idx));
        }
        let (win_start, want) = if self.file_len <= self.whole_pack_threshold {
            (0u64, self.file_len as usize)
        } else {
            let ws = self.window_size as u64;
            let start = (pos / ws) * ws;
            let len = (self.file_len - start).min(ws) as usize;
            (start, len)
        };
        if want == 0 {
            return Ok(None);
        }
        let slot_idx = if self.windows.len() < self.max_windows {
            None
        } else {
            let evict = self
                .windows
                .iter()
                .enumerate()
                .min_by_key(|(_, w)| w.last_used)
                .map_or(0, |(i, _)| i);
            let old_off = self.windows[evict].offset;
            self.by_offset.remove(&old_off);
            Some(evict)
        };

        let (data, filled) = if let Some(pool) = self.shared.as_ref()
            && self.file_len > self.whole_pack_threshold
        {
            if let Some(hit) = pool.get(win_start) {
                super::odb::bump_pack_window_hit();
                let len = hit.len();
                (WindowData::Shared(hit), len)
            } else {
                let mut buf = vec![0u8; want];
                let mut filled = 0usize;
                while filled < want {
                    let n = file_read_at(file, &mut buf[filled..want], win_start + filled as u64)?;
                    if n == 0 {
                        break;
                    }
                    filled += n;
                }
                buf.truncate(filled);
                super::odb::bump_pack_window_fill(buf.len());
                let shared_arc = Arc::new(buf);
                pool.insert(win_start, Arc::clone(&shared_arc));
                (WindowData::Shared(shared_arc), filled)
            }
        } else {
            let mut buf = match slot_idx {
                Some(evict) => self.windows[evict].data.take_owned_buf(want),
                None => vec![0u8; want],
            };
            let mut filled = 0usize;
            while filled < want {
                let n = file_read_at(file, &mut buf[filled..want], win_start + filled as u64)?;
                if n == 0 {
                    break;
                }
                filled += n;
            }
            buf.truncate(filled);
            super::odb::bump_pack_window_fill(buf.len());
            (WindowData::Owned(buf), filled)
        };

        self.clock = self.clock.wrapping_add(1);
        let window = PackWindow {
            offset: win_start,
            data,
            last_used: self.clock,
        };
        let idx = match slot_idx {
            Some(evict) => {
                self.windows[evict] = window;
                evict
            }
            None => {
                self.windows.push(window);
                self.windows.len() - 1
            }
        };
        self.by_offset.insert(win_start, idx);
        self.last_idx = idx;
        if pos - win_start >= filled as u64 {
            return Ok(None);
        }
        Ok(Some(idx))
    }

    fn slice_at(&mut self, file: &mut File, pos: u64) -> std::io::Result<&[u8]> {
        let Some(idx) = self.ensure_window(file, pos)? else {
            return Ok(&[]);
        };
        let w = &self.windows[idx];
        let rel = (pos - w.offset) as usize;
        Ok(&w.data.as_slice()[rel..])
    }

    fn single_window_range(
        &mut self,
        file: &mut File,
        offset: u64,
        len: usize,
    ) -> Result<Option<&[u8]>, Error> {
        if len == 0 {
            return Ok(Some(&[]));
        }
        let Some(end_pos) = offset.checked_add(len as u64) else {
            return Err(Error::Malformed("pack entry range"));
        };
        let same_window = if self.file_len <= self.whole_pack_threshold {
            end_pos <= self.file_len
        } else {
            let ws = self.window_size as u64;
            offset / ws == (end_pos - 1) / ws
        };
        if !same_window {
            return Ok(None);
        }
        let Some(idx) = self.ensure_window(file, offset)? else {
            return Err(Error::Checksum("pack entry"));
        };
        let w = &self.windows[idx];
        let rel = (offset - w.offset) as usize;
        let Some(slice) = w.data.get(rel..rel + len) else {
            return Err(Error::Checksum("pack entry"));
        };
        Ok(Some(slice))
    }

    fn read_exact_into(
        &mut self,
        file: &mut File,
        mut offset: u64,
        out: &mut [u8],
    ) -> std::io::Result<()> {
        let mut written = 0usize;
        while written < out.len() {
            let src = self.slice_at(file, offset)?;
            if src.is_empty() {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::UnexpectedEof,
                    "failed to fill whole buffer",
                ));
            }
            let n = src.len().min(out.len() - written);
            out[written..written + n].copy_from_slice(&src[..n]);
            written += n;
            offset = offset.checked_add(n as u64).ok_or_else(|| {
                std::io::Error::new(std::io::ErrorKind::InvalidInput, "pack offset overflow")
            })?;
        }
        Ok(())
    }
}

struct WindowReader<'a> {
    file: &'a mut File,
    windows: &'a mut PackWindowCache,
    pos: u64,
    remaining: u64,
}

impl Read for WindowReader<'_> {
    fn read(&mut self, out: &mut [u8]) -> std::io::Result<usize> {
        let src = self.fill_buf()?;
        let n = src.len().min(out.len());
        out[..n].copy_from_slice(&src[..n]);
        self.consume(n);
        Ok(n)
    }
}

impl BufRead for WindowReader<'_> {
    fn fill_buf(&mut self) -> std::io::Result<&[u8]> {
        if self.remaining == 0 {
            return Ok(&[]);
        }
        let slice = self.windows.slice_at(self.file, self.pos)?;
        let cap = self.remaining.min(usize::MAX as u64) as usize;
        Ok(&slice[..slice.len().min(cap)])
    }

    fn consume(&mut self, amt: usize) {
        let step = (amt as u64).min(self.remaining);
        self.pos = self.pos.saturating_add(step);
        self.remaining -= step;
    }
}

pub(super) struct RecordHeader {
    pub kind: Kind,
    pub size: usize,
    /// Uncompressed source and result lengths, only for delta records.
    pub delta: Option<(u64, u64)>,
}

pub(super) struct Pack {
    file: File,
    connectivity: bool,
    windows: PackWindowCache,
    verified: bool,
    expected: Oid,
    end: u64,
    hash: HashKind,
}

pub(super) struct DecodeBuffers {
    stream: Inflate,
    compressed: Vec<u8>,
    scratch: Vec<u8>,
}

impl Default for DecodeBuffers {
    fn default() -> Self {
        Self {
            stream: Inflate::new(true, 15),
            compressed: Vec::new(),
            scratch: vec![0; STREAM_VERIFY_CHUNK],
        }
    }
}

impl DecodeBuffers {
    fn inflate(&mut self, start: usize, size: usize) -> Result<Vec<u8>, Error> {
        let compressed = std::mem::take(&mut self.compressed);
        let result = self.inflate_bytes(&compressed[start..], size);
        self.compressed = compressed;
        result
    }

    pub(super) fn inflate_bytes_into(
        &mut self,
        mut input: &[u8],
        size: usize,
        out: &mut Vec<u8>,
    ) -> Result<(), Error> {
        self.stream.reset(true);
        if size <= 128 * 1024 {
            out.resize(size + 1, 0);
            let status = self
                .stream
                .decompress(input, out, InflateFlush::Finish)
                .map_err(Error::Inflate)?;
            let written = self.stream.total_out() as usize;
            if written > size {
                return Err(Error::Limit("inflated object size"));
            }
            if status != Status::StreamEnd {
                return Err(Error::Malformed("truncated zlib stream"));
            }
            input = &input[self.stream.total_in() as usize..];
            out.truncate(written);
        } else if size > 2 * 1024 * 1024 {
            *out = self.inflate_large(&mut input, size)?;
        } else {
            *out = inflate_buffered(&mut input, size, &mut self.stream, &mut self.scratch)?;
        }
        if !input.is_empty() {
            return Err(Error::Malformed("trailing zlib data"));
        }
        if out.len() != size {
            return Err(Error::Malformed("pack entry size"));
        }
        Ok(())
    }

    fn inflate_bytes(&mut self, mut input: &[u8], size: usize) -> Result<Vec<u8>, Error> {
        self.stream.reset(true);
        let data = if size <= 128 * 1024 {
            let mut data = vec![0; size + 1];
            let status = self
                .stream
                .decompress(input, &mut data, InflateFlush::Finish)
                .map_err(Error::Inflate)?;
            let written = self.stream.total_out() as usize;
            if written > size {
                return Err(Error::Limit("inflated object size"));
            }
            if status != Status::StreamEnd {
                return Err(Error::Malformed("truncated zlib stream"));
            }
            input = &input[self.stream.total_in() as usize..];
            data.truncate(written);
            data
        } else if size > 2 * 1024 * 1024 {
            self.inflate_large(&mut input, size)?
        } else {
            inflate_buffered(&mut input, size, &mut self.stream, &mut self.scratch)?
        };
        if !input.is_empty() {
            return Err(Error::Malformed("trailing zlib data"));
        }
        if data.len() != size {
            return Err(Error::Malformed("pack entry size"));
        }
        Ok(data)
    }

    // A worker only needs one contiguous base. Reserve the validated
    // upper bound once and touch pages only as output arrives. This
    // avoids keeping all decoded blocks alongside their concatenation.
    fn inflate_base(&mut self, input: &mut impl BufRead, size: usize) -> Result<Vec<u8>, Error> {
        let mut bytes = Vec::new();
        bytes
            .try_reserve_exact(size)
            .map_err(|_| Error::Limit("inflated object allocation"))?;
        super::loose::inflate_chunks(
            input,
            size,
            &mut self.stream,
            &mut self.scratch,
            |_| {},
            |chunk| {
                bytes.extend_from_slice(chunk);
                Ok(())
            },
        )?;
        Ok(bytes)
    }

    // Growing a contiguous allocation geometrically can leave several
    // large freed buffers resident for each object. Decode into bounded
    // blocks, then allocate exactly the length the stream produced.
    fn inflate_large(&mut self, input: &mut impl BufRead, size: usize) -> Result<Vec<u8>, Error> {
        let mut chunks = Vec::new();
        let mut block = Vec::new();
        let mut used = 0;
        loop {
            if block.is_empty() {
                block.resize(
                    (size + 1 - self.stream.total_out() as usize).min(256 * 1024),
                    0,
                );
            }
            let before = self.stream.total_out() as usize;
            let consumed = self.stream.total_in() as usize;
            let status = self
                .stream
                .decompress(input.fill_buf()?, &mut block[used..], InflateFlush::NoFlush)
                .map_err(Error::Inflate)?;
            input.consume(self.stream.total_in() as usize - consumed);
            let written = self.stream.total_out() as usize;
            if written > size {
                return Err(Error::Limit("inflated object size"));
            }
            used += written - before;
            if used == block.len() || status == Status::StreamEnd {
                block.truncate(used);
                chunks.push(std::mem::take(&mut block));
                used = 0;
            }
            if status == Status::StreamEnd {
                break;
            }
            if written == before && self.stream.total_in() as usize == consumed {
                return Err(Error::Malformed("truncated zlib stream"));
            }
        }
        Ok(chunks.concat())
    }
}

pub(crate) struct CompressedRecord<'a> {
    offset: u64,
    pub(super) kind: Kind,
    pub(super) size: usize,
    bytes: &'a [u8],
    pub(super) data_offset: usize,
}

/// Stream-verify a non-delta pack object's zlib payload using a bounded
/// `<= STREAM_VERIFY_CHUNK` (64 KiB) scratch buffer — never allocating the
/// full uncompressed payload in RAM.
///
/// Enforces kind-aware size caps (`BLOB_OBJECT_LIMIT` for `Blob`, `OBJECT_LIMIT`
/// for `Commit`/`Tree`/`Tag`), complete zlib integrity, exact uncompressed length,
/// zero trailing garbage bytes, and cryptographic SHA-1 (`sha1dc`) / SHA-256 OID
/// match. Calls `on_compressed` with every consumed compressed byte slice.
pub(super) fn verify_object_id_streaming(
    input: &mut impl BufRead,
    oid: Oid,
    kind: ObjectKind,
    expected_size: usize,
    stream: &mut Inflate,
    scratch: &mut [u8],
    mut on_compressed: impl FnMut(&[u8]) -> Result<(), Error>,
) -> Result<usize, Error> {
    if expected_size > object_limit_for_kind(kind) {
        return Err(Error::Limit("object size"));
    }
    let chunk_cap = scratch.len().clamp(1, STREAM_VERIFY_CHUNK);
    let chunk_buf = &mut scratch[..chunk_cap];
    #[cfg(test)]
    {
        VERIFY_STREAM_CALLS.set(VERIFY_STREAM_CALLS.get() + 1);
        VERIFY_STREAM_MAX_SCRATCH.set(VERIFY_STREAM_MAX_SCRATCH.get().max(chunk_buf.len()));
    }
    let mut hash = super::loose::Checksum::new(oid.kind());
    hash.update(
        &rgit_kernel::oid::ObjectHeader {
            kind,
            size: expected_size,
        }
        .encode()?,
    );
    stream.reset(true);
    let mut total = 0usize;
    let mut compressed_total = 0usize;
    loop {
        let available = (expected_size - total + 1).min(chunk_buf.len());
        let before = stream.total_in();
        let compressed = input.fill_buf()?;
        let status = stream.decompress(
            compressed,
            &mut chunk_buf[..available],
            InflateFlush::NoFlush,
        );
        let read = (stream.total_in() - before) as usize;
        if read > 0 {
            on_compressed(&compressed[..read])?;
            compressed_total = compressed_total.saturating_add(read);
            #[cfg(test)]
            super::loose::INFLATE_BYTES.set(super::loose::INFLATE_BYTES.get() + read);
            input.consume(read);
        }
        let status = status.map_err(Error::Inflate)?;
        let written = stream.total_out() as usize - total;
        if written > expected_size - total {
            return Err(Error::Limit("inflated object size"));
        }
        if written > 0 {
            hash.update(&chunk_buf[..written]);
            total += written;
            #[cfg(test)]
            VERIFY_STREAM_BYTES.set(VERIFY_STREAM_BYTES.get().saturating_add(written));
        }
        if status == Status::StreamEnd {
            break;
        }
        if read == 0 && written == 0 {
            return Err(Error::Malformed("truncated zlib stream"));
        }
    }
    if !input.fill_buf()?.is_empty() {
        return Err(Error::Malformed("trailing zlib data"));
    }
    if total != expected_size {
        return Err(Error::Malformed("pack entry size"));
    }
    if hash.finish()? != oid {
        return Err(Error::HashMismatch(oid));
    }
    if kind == ObjectKind::Blob {
        super::count_work(|w| w.streamed_blob_bytes = w.streamed_blob_bytes.saturating_add(total));
    }
    Ok(compressed_total)
}

impl CompressedRecord<'_> {
    pub(super) fn inflate(&self, decode: &mut DecodeBuffers) -> Result<(Kind, Vec<u8>), Error> {
        Ok((self.kind, decode.inflate_bytes(self.data(), self.size)?))
    }

    /// Stream-inflate a non-delta base record into a cryptographic hash without
    /// allocating a full-object buffer, verifying zlib integrity, exact uncompressed
    /// length, zero trailing bytes, and exact OID match before raw-copying bytes.
    pub(super) fn verify_object_id(
        &self,
        oid: Oid,
        decode: &mut DecodeBuffers,
    ) -> Result<(), Error> {
        let Kind::Object(kind) = self.kind else {
            return Err(Error::Malformed("non-base raw record"));
        };
        let mut input = self.data();
        verify_object_id_streaming(
            &mut input,
            oid,
            kind,
            self.size,
            &mut decode.stream,
            &mut decode.scratch,
            |_| Ok(()),
        )?;
        Ok(())
    }

    pub(super) fn bytes(&self) -> &[u8] {
        self.bytes
    }

    pub(super) fn data(&self) -> &[u8] {
        &self.bytes[self.data_offset..]
    }
}

impl Pack {
    /// Offset of the pack trailer, which ends the final record.
    pub(super) fn data_end(&self) -> u64 {
        self.end
    }

    pub(super) fn open(
        anchor: &Anchor,
        name: &[u8],
        hash: HashKind,
        index: Option<&Index>,
    ) -> Result<Self, Error> {
        Self::open_indexed(anchor, name, hash, index, None, false, false)
    }

    pub(super) fn open_indexed(
        anchor: &Anchor,
        name: &[u8],
        hash: HashKind,
        index: Option<&Index>,
        point: Option<&point::PointIndex>,
        inspection: bool,
        connectivity: bool,
    ) -> Result<Self, Error> {
        let (mut file, meta) = anchor.open_read(name)?;
        if meta.len > MAX_STREAM_PACK {
            return Err(Error::Limit("pack size"));
        }
        let width = hash.byte_len() as u64;
        let end = meta
            .len
            .checked_sub(width)
            .filter(|&n| n >= PACK_HEADER)
            .ok_or(Error::Malformed("pack trailer"))?;
        let (count, trailer, whole_buf) = if !connectivity && meta.len <= WHOLE_PACK_THRESHOLD {
            let mut buf = vec![0u8; meta.len as usize];
            file_read_exact_at(&mut file, &mut buf, 0)?;
            let count = read_pack_header(&mut &buf[..PACK_HEADER as usize])?;
            let mut trailer = [0u8; 32];
            trailer[..width as usize].copy_from_slice(&buf[end as usize..]);
            (count, trailer, Some(buf))
        } else {
            let mut header = [0u8; PACK_HEADER as usize];
            file_read_exact_at(&mut file, &mut header, 0)?;
            let count = read_pack_header(&mut header.as_slice())?;
            let mut trailer = [0u8; 32];
            file_read_exact_at(&mut file, &mut trailer[..width as usize], end)?;
            (count, trailer, None)
        };
        if count as u64 > end - PACK_HEADER || (count == 0) != (end == PACK_HEADER) {
            return Err(Error::Malformed("pack count or bounds"));
        }
        if let Some(index) = index
            && (count != index.offsets.len()
                || index.by_offset.last().map_or(end != PACK_HEADER, |&row| {
                    index.offsets[row as usize] >= end
                }))
        {
            return Err(Error::Malformed("pack count or bounds"));
        }

        if point.is_some_and(|idx| idx.count() != count) {
            return Err(Error::Malformed("pack count or bounds"));
        }
        let expected = match (index, point) {
            (Some(index), _) => index.pack_hash,
            (None, Some(point)) => point.pack_hash,
            (None, None) => {
                let stem = name
                    .strip_suffix(b".pack")
                    .ok_or(Error::Malformed("pack name"))?;
                let idx_name = [stem, b".idx"].concat();
                super::midx::idx_oid(&idx_name, hash)?
            }
        };
        if expected.as_bytes() != &trailer[..width as usize] {
            return Err(Error::Checksum("pack"));
        }
        if file_read_at(&mut file, &mut [0], meta.len)? != 0 {
            return Err(Error::Malformed("pack grew during read"));
        }
        let windows = match whole_buf {
            Some(buf) => {
                super::odb::bump_pack_window_fill(buf.len());
                PackWindowCache::with_whole_pack(meta.len, Arc::new(buf))
            }
            // Large positional indexes serve scattered object reads. Avoid
            // fetching a full MiB for each unrelated commit or subtree.
            // Each connectivity worker can touch every incremental
            // pack. Never replicate whole packs across those readers.
            None if connectivity => PackWindowCache {
                window_size: 16 * 1024,
                max_windows: 4,
                whole_pack_threshold: 0,
                ..PackWindowCache::new(meta.len)
            },
            None if point.is_some() => PackWindowCache {
                window_size: 16 * 1024,
                max_windows: 32,
                ..PackWindowCache::new(meta.len)
            },
            None if inspection && index.is_some() => PackWindowCache::indexed(meta.len),
            // Medium packs (64 KiB ..= 8 MiB) or packs dominated by small objects
            // start with bounded 32 KiB lazy windows so short commands never fault
            // megabytes of pack data on first touch. Huge-blob packs (> 8 MiB with
            // >= 16 KiB average record size) retain 1 MiB windows immediately.
            None if meta.len <= 8 * 1024 * 1024
                || (count > 0 && meta.len / (count as u64) < LARGE_OBJECT_AVG_BYTES) =>
            {
                PackWindowCache {
                    window_size: LAZY_PACK_WINDOW_SIZE,
                    max_windows: 64,
                    ..PackWindowCache::new(meta.len)
                }
            }
            None => PackWindowCache::new(meta.len),
        };
        let mut pack = Self {
            file,
            connectivity,
            windows,
            verified: false,
            expected,
            end,
            hash,
        };
        // MIDX-only packs have no per-record CRC or exact record ends.
        if index.is_none() && point.is_none() {
            pack.verify()?;
        }
        Ok(pack)
    }

    fn from_verified_file(file: File, len: u64, end: u64, expected: Oid, hash: HashKind) -> Self {
        Self {
            file,
            connectivity: false,
            windows: PackWindowCache::new(len),
            verified: true,
            expected,
            end,
            hash,
        }
    }

    /// A transfer walk reads scattered commits and trees using the full
    /// index. Keep the positional read size until it reaches record reuse.
    pub(super) fn scattered_reads(&mut self) {
        if self.windows.windows.is_empty() {
            self.windows.window_size = 32 * 1024;
            self.windows.max_windows = 64;
        }
    }

    /// Reconfigure an already-opened large pack for high-locality scattered reads
    /// without 1 MiB read amplification.
    pub(super) fn enable_scattered_reads(&mut self) {
        if self.windows.file_len > WHOLE_PACK_THRESHOLD
            && (self.windows.window_size != 32 * 1024 || self.windows.max_windows < 256)
        {
            self.windows.clear_windows();
            self.windows.window_size = 32 * 1024;
            self.windows.max_windows = 256;
        }
    }

    // Long histories revisit nearby delta bases and walk contiguous commit
    // regions. Escalate past tiny 16 KiB/32 KiB cold windows even if the
    // pack was already opened before `expect_long_walk()` fired, keeping a
    // strict 16 MiB resident window ceiling.
    pub(super) fn history_reads(&mut self) {
        if self.windows.file_len > WHOLE_PACK_THRESHOLD
            && self.windows.window_size < HISTORY_PACK_WINDOW_SIZE
        {
            self.windows.clear_windows();
            self.windows.window_size = HISTORY_PACK_WINDOW_SIZE;
            self.windows.max_windows = HISTORY_PACK_WINDOW_MAX_COUNT;
        }
    }

    pub(super) fn sequential_reads(&mut self) {
        if self.windows.file_len > WHOLE_PACK_THRESHOLD
            && self.windows.window_size < PACK_WINDOW_SIZE
        {
            self.windows = PackWindowCache::new(self.windows.file_len);
        }
    }

    /// Stream nearby headers together. For scattered refs read an unaligned
    /// prefix directly so even a header straddling a page costs one read.
    pub(super) fn configure_header_batch(&mut self, avg_gap: u64) {
        self.windows.header_reads = HeaderReads::Windowed;
        if self.windows.file_len <= self.windows.whole_pack_threshold {
            return;
        }
        let (size, count) = match avg_gap {
            0..8192 => (128 * 1024, 16),
            8192..65536 => (8192, 64),
            _ => {
                self.windows.header_reads = HeaderReads::Direct;
                // Direct headers use a private prefix buffer. Preserve
                // the payload cache for later raw or peeled fields.
                return;
            }
        };
        if self.windows.window_size != size {
            self.windows.clear_windows();
            self.windows.window_size = size;
            self.windows.max_windows = count;
        }
    }

    #[cfg(unix)]
    pub(super) fn header_only_reader(&self, avg_gap: u64) -> Result<Self, Error> {
        let mut reader = self.private_window_reader(128 * 1024, 4)?;
        reader.configure_header_batch(avg_gap);
        if reader.windows.window_size == 128 * 1024 {
            reader.windows.max_windows = 4;
        }
        Ok(reader)
    }

    /// Parallel readers share the verified file description, never reopen
    /// the path. Each has a small independent cache of positional reads.
    pub(super) fn scan_reader(&self) -> Result<Self, Error> {
        if !self.verified {
            return Err(Error::Malformed("unverified pack scan"));
        }
        self.concurrent_reader()
    }

    pub(super) fn len(&self) -> u64 {
        self.windows.file_len
    }

    /// Check the pack checksum on another cursor, beside its readers.
    pub(super) fn check_trailer(&self) -> Result<(), Error> {
        let mut pack = self.concurrent_reader()?;
        pack.verified = self.verified;
        pack.verify()
    }

    /// Record a `check_trailer` that succeeded.
    pub(super) fn mark_verified(&mut self) {
        self.verified = true;
    }

    /// A scan reader for a caller that runs `check_trailer` itself and
    /// discards everything read here if that fails.
    pub(super) fn concurrent_reader(&self) -> Result<Self, Error> {
        let mut reader = Self::from_verified_file(
            self.file.try_clone()?,
            self.windows.file_len,
            self.end,
            self.expected,
            self.hash,
        );
        if let [
            PackWindow {
                offset: 0,
                data: WindowData::Shared(bytes),
                ..
            },
        ] = &self.windows.windows[..]
            && bytes.len() as u64 == self.windows.file_len
        {
            reader.windows = PackWindowCache::with_whole_pack(self.windows.file_len, bytes.clone());
            return Ok(reader);
        }
        reader.windows.whole_pack_threshold = 0;
        reader.windows.max_windows = 16;
        reader.windows.window_size = 256 * 1024;
        Ok(reader)
    }

    /// Concurrent reader tuned for scattered random object reads during parallel
    /// repack planning. Uses a bounded 32-shard `SharedPackWindows` pool (when
    /// provided) backed by a lock-free thread-local L0 cache so workers never
    /// duplicate `pread64`s across the same immutable packfile.
    pub(super) fn scattered_concurrent_reader(
        &self,
        shared: Option<Arc<SharedPackWindows>>,
    ) -> Result<Self, Error> {
        self.concurrent_window_reader(shared, SCATTERED_WINDOW_SIZE, 128)
    }

    #[cfg(unix)]
    pub(super) fn private_window_reader(
        &self,
        window_size: usize,
        max_windows: usize,
    ) -> Result<Self, Error> {
        self.concurrent_window_reader(None, window_size, max_windows)
    }

    fn concurrent_window_reader(
        &self,
        shared: Option<Arc<SharedPackWindows>>,
        window_size: usize,
        max_windows: usize,
    ) -> Result<Self, Error> {
        let mut reader = Self::from_verified_file(
            self.file.try_clone()?,
            self.windows.file_len,
            self.end,
            self.expected,
            self.hash,
        );
        reader.windows.whole_pack_threshold = 0;
        reader.windows.window_size = window_size.max(4096);
        if let Some(pool) = shared {
            reader.windows.max_windows = max_windows;
            reader.windows.shared = Some(pool);
        } else {
            reader.windows.max_windows = max_windows.min(64);
        }
        Ok(reader)
    }

    pub(super) fn open_verified(
        anchor: &Anchor,
        name: &[u8],
        hash: HashKind,
        index: Option<&Index>,
    ) -> Result<Self, Error> {
        let mut pack = Self::open(anchor, name, hash, index)?;
        pack.verify()?;
        Ok(pack)
    }

    /// Upgrade the same handle if a point read preceded inventory or reuse.
    /// Streams directly via positional reads without polluting the window cache.
    pub(super) fn verify(&mut self) -> Result<(), Error> {
        if !self.verified {
            #[cfg(test)]
            FULL_SCANS.set(FULL_SCANS.get() + 1);
            super::count_work(|work| {
                work.pack_verifies += 1;
                work.pack_verify_bytes += self.end;
            });
            let width = self.hash.byte_len();
            if let Some(whole) = self.windows.whole_pack_slice()
                && whole.len() as u64 == self.end + width as u64
            {
                let end = self.end as usize;
                let actual = super::loose::checksum(self.hash, &whole[..end])?;
                if actual != self.expected || &whole[end..] != actual.as_bytes() {
                    return Err(Error::Checksum("pack"));
                }
                if file_read_at(&mut self.file, &mut [0], self.end + width as u64)? != 0 {
                    return Err(Error::Malformed("pack grew during read"));
                }
                self.verified = true;
                return Ok(());
            }
            let mut digest = super::loose::Checksum::new(self.hash);
            let mut buf = vec![0u8; self.end.min(1024 * 1024) as usize];
            let mut pos = 0u64;
            while pos < self.end {
                let want = (self.end - pos).min(buf.len() as u64) as usize;
                let n = file_read_at(&mut self.file, &mut buf[..want], pos)?;
                if n == 0 {
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::UnexpectedEof,
                        "unexpected EOF while verifying pack",
                    )
                    .into());
                }
                digest.update(&buf[..n]);
                pos += n as u64;
            }
            let actual = digest.finish()?;
            let mut trailer = [0u8; 32];
            let bytes = &mut trailer[..width];
            file_read_exact_at(&mut self.file, bytes, self.end)?;
            if actual != self.expected || bytes != actual.as_bytes() {
                return Err(Error::Checksum("pack"));
            }
            if file_read_at(&mut self.file, &mut [0], self.end + width as u64)? != 0 {
                return Err(Error::Malformed("pack grew during read"));
            }
            self.verified = true;
        }
        Ok(())
    }

    /// Read the entire pack into `buf` with one positional read, verify the
    /// pack trailer digest against `self.expected` on `buf`, and check EOF.
    /// Reusing `buf` across packs eliminates per-pack heap churn and extra reads.
    pub(super) fn read_whole_and_verify(&mut self, buf: &mut Vec<u8>) -> Result<(), Error> {
        let len = usize::try_from(self.windows.file_len).map_err(|_| Error::Limit("pack size"))?;
        buf.resize(len, 0);
        file_read_exact_at(&mut self.file, buf, 0)?;
        if file_read_at(&mut self.file, &mut [0], self.windows.file_len)? != 0 {
            return Err(Error::Malformed("pack grew during read"));
        }
        if !self.verified {
            #[cfg(test)]
            FULL_SCANS.set(FULL_SCANS.get() + 1);
            super::count_work(|work| {
                work.pack_verifies += 1;
                work.pack_verify_bytes += self.end;
            });
            let end = self.end as usize;
            let width = self.hash.byte_len();
            if end + width != len {
                return Err(Error::Malformed("pack trailer"));
            }
            let actual = checksum(self.hash, &buf[..end])?;
            if actual != self.expected || &buf[end..] != actual.as_bytes() {
                return Err(Error::Checksum("pack"));
            }
            self.verified = true;
        }
        Ok(())
    }

    pub(super) fn end_offset(&self) -> u64 {
        self.end
    }

    #[inline]
    pub(super) fn bump_record_read() {
        #[cfg(test)]
        RECORD_READS.set(RECORD_READS.get() + 1);
        super::bump_pack_record_reads();
    }

    /// Like `read`, but inflates into the caller's reusable `out` buffer so
    /// tight verification loops avoid per-object `Vec` allocations.
    pub(super) fn read_into(
        &mut self,
        entry: Entry,
        decode: &mut DecodeBuffers,
        limit: Option<usize>,
        out: &mut Vec<u8>,
    ) -> Result<Kind, Error> {
        #[cfg(test)]
        RECORD_READS.set(RECORD_READS.get() + 1);
        super::bump_pack_record_reads();
        if let Some(crc) = entry.crc {
            let len = self.record_len(entry)?;
            if limit.is_some() || len > COMPRESSED_LIMIT as u64 {
                let (kind, size) = self.record_header(entry)?;
                if len > compressed_limit_for_kind(kind) as u64 {
                    return Err(Error::Limit("compressed pack entry size"));
                }
                if let Kind::Object(obj_kind) = kind
                    && size > limit_for_kind(obj_kind, limit)
                {
                    return Err(Error::Limit("object size"));
                }
            }
            if let Some(slice) =
                self.windows
                    .single_window_range(&mut self.file, entry.offset, len as usize)?
            {
                if crc32fast::hash(slice) != crc {
                    return Err(Error::Checksum("pack entry"));
                }
                let mut rest = slice;
                let (kind, size) = read_header(&mut rest, entry.offset, self.hash)?;
                if let Kind::Object(obj_kind) = kind
                    && size > limit_for_kind(obj_kind, limit)
                {
                    return Err(Error::Limit("object size"));
                }
                decode.inflate_bytes_into(rest, size, out)?;
                return Ok(kind);
            }
            let (kind, size, start) = self.read_record(entry, &mut decode.compressed)?;
            if let Kind::Object(obj_kind) = kind
                && size > limit_for_kind(obj_kind, limit)
            {
                return Err(Error::Limit("object size"));
            }
            let data = decode.inflate(start, size)?;
            if decode.compressed.capacity() > 1024 * 1024 {
                decode.compressed = Vec::new();
            }
            *out = data;
            return Ok(kind);
        }
        let (kind, data, end) = self.read_stream(entry, decode, limit)?;
        self.verify_record_crc(entry, end)?;
        *out = data;
        Ok(kind)
    }

    pub(super) fn read(
        &mut self,
        entry: Entry,
        decode: &mut DecodeBuffers,
        limit: Option<usize>,
    ) -> Result<(Kind, Vec<u8>), Error> {
        #[cfg(test)]
        RECORD_READS.set(RECORD_READS.get() + 1);
        super::bump_pack_record_reads();
        if let Some(crc) = entry.crc {
            let len = self.record_len(entry)?;
            if limit.is_some() || len > COMPRESSED_LIMIT as u64 {
                // Check a bounded reader's limit and kind-aware compressed cap
                // before loading the record into the CRC buffer.
                let (kind, size) = self.record_header(entry)?;
                if len > compressed_limit_for_kind(kind) as u64 {
                    return Err(Error::Limit("compressed pack entry size"));
                }
                if let Kind::Object(obj_kind) = kind
                    && size > limit_for_kind(obj_kind, limit)
                {
                    return Err(Error::Limit("object size"));
                }
            }
            if let Some(slice) =
                self.windows
                    .single_window_range(&mut self.file, entry.offset, len as usize)?
            {
                if crc32fast::hash(slice) != crc {
                    return Err(Error::Checksum("pack entry"));
                }
                let mut rest = slice;
                let (kind, size) = read_header(&mut rest, entry.offset, self.hash)?;
                if let Kind::Object(obj_kind) = kind
                    && size > limit_for_kind(obj_kind, limit)
                {
                    return Err(Error::Limit("object size"));
                }
                let data = decode.inflate_bytes(rest, size)?;
                return Ok((kind, data));
            }
            let (kind, size, start) = self.read_record(entry, &mut decode.compressed)?;
            if let Kind::Object(obj_kind) = kind
                && size > limit_for_kind(obj_kind, limit)
            {
                return Err(Error::Limit("object size"));
            }
            let data = decode.inflate(start, size)?;
            if decode.compressed.capacity() > 1024 * 1024 {
                decode.compressed = Vec::new();
            }
            return Ok((kind, data));
        }
        let (kind, data, end) = self.read_stream(entry, decode, limit)?;
        self.verify_record_crc(entry, end)?;
        Ok((kind, data))
    }

    /// Decode one record and report where the next one starts. The caller
    /// must authenticate the content.
    pub(super) fn read_stream(
        &mut self,
        entry: Entry,
        decode: &mut DecodeBuffers,
        limit: Option<usize>,
    ) -> Result<(Kind, Vec<u8>, u64), Error> {
        let len = self.record_len(entry)?;
        // The MIDX selects an offset into a validated pack. Decode one
        // zlib stream even when the next record has no MIDX entry.
        let mut reader = WindowReader {
            file: &mut self.file,
            windows: &mut self.windows,
            pos: entry.offset,
            remaining: len.min(BLOB_COMPRESSED_LIMIT as u64),
        };
        let (kind, size) = read_header(&mut reader, entry.offset, self.hash)?;
        let hdr_len = reader.pos - entry.offset;
        let comp_limit = compressed_limit_for_kind(kind) as u64;
        if hdr_len > comp_limit {
            return Err(Error::Limit("compressed pack entry size"));
        }
        reader.remaining = (len - hdr_len).min(comp_limit - hdr_len);
        if let Kind::Object(obj_kind) = kind
            && size > limit_for_kind(obj_kind, limit)
        {
            return Err(Error::Limit("object size"));
        }
        decode.stream.reset(true);
        let data = if self.connectivity && size > 128 * 1024 {
            decode.inflate_base(&mut reader, size)?
        } else if size > 2 * 1024 * 1024 {
            decode.inflate_large(&mut reader, size)?
        } else {
            inflate_buffered(&mut reader, size, &mut decode.stream, &mut decode.scratch)?
        };
        let end = reader.pos;
        if data.len() != size {
            return Err(Error::Malformed("pack entry size"));
        }
        Ok((kind, data, end))
    }

    /// Walk `Kind::Offset` delta headers without inflating any payload to check
    /// whether the chain terminates at `ObjectKind::Commit`. Avoids inflating
    /// multi-megabyte `Tree`/`Blob` delta chains when a sequential commit pack
    /// run encounters an adjacent delta-encoded tree or blob.
    fn offset_chain_is_commit(&mut self, mut offset: u64) -> Result<bool, Error> {
        for _ in 0..=super::odb::DELTA_LIMIT {
            let entry = Entry::from_offset(offset, None);
            let len = self.record_len(entry)?;
            let mut reader = WindowReader {
                file: &mut self.file,
                windows: &mut self.windows,
                pos: entry.offset,
                remaining: len.min(64),
            };
            let (kind, _) = read_header(&mut reader, entry.offset, self.hash)?;
            match kind {
                Kind::Object(ObjectKind::Commit) => return Ok(true),
                Kind::Object(_) => return Ok(false),
                Kind::Offset(base) => offset = base,
                Kind::Reference(_) => return Ok(true),
            }
        }
        Ok(false)
    }

    /// Fast zero-allocation sequential pack commit decode into a reusable
    /// scratch buffer `out`. Non-commit base objects (`Tree`/`Blob`/`Tag`) and
    /// `OFS_DELTA` chains rooted at non-commits stop immediately after reading
    /// varint headers without inflating.
    pub(super) fn read_commit_stream_into(
        &mut self,
        entry: Entry,
        decode: &mut DecodeBuffers,
        limit: usize,
        out: &mut Vec<u8>,
    ) -> Result<Option<(Kind, u64)>, Error> {
        let len = self.record_len(entry)?;
        let mut reader = WindowReader {
            file: &mut self.file,
            windows: &mut self.windows,
            pos: entry.offset,
            remaining: len.min(BLOB_COMPRESSED_LIMIT as u64),
        };
        let (kind, size) = read_header(&mut reader, entry.offset, self.hash)?;
        let hdr_len = reader.pos - entry.offset;
        match kind {
            Kind::Object(ObjectKind::Commit) => {}
            Kind::Object(_) => return Ok(None),
            Kind::Offset(base) => {
                if !self.offset_chain_is_commit(base)? {
                    return Ok(None);
                }
            }
            Kind::Reference(_) => {}
        }
        let comp_limit = compressed_limit_for_kind(kind) as u64;
        if hdr_len > comp_limit {
            return Err(Error::Limit("compressed pack entry size"));
        }
        let mut reader = WindowReader {
            file: &mut self.file,
            windows: &mut self.windows,
            pos: entry.offset + hdr_len,
            remaining: (len - hdr_len).min(comp_limit - hdr_len),
        };
        if size > limit {
            return Ok(None);
        }
        decode.stream.reset(true);
        if size <= 128 * 1024 {
            out.resize(size + 1, 0);
            let mut total_out = 0usize;
            loop {
                let before_in = decode.stream.total_in();
                let before_out = decode.stream.total_out();
                let src = reader.fill_buf()?;
                let status = decode
                    .stream
                    .decompress(src, &mut out[total_out..], InflateFlush::NoFlush)
                    .map_err(Error::Inflate)?;
                let consumed = (decode.stream.total_in() - before_in) as usize;
                let produced = (decode.stream.total_out() - before_out) as usize;
                if consumed > 0 {
                    #[cfg(test)]
                    super::loose::INFLATE_BYTES.set(super::loose::INFLATE_BYTES.get() + consumed);
                    reader.consume(consumed);
                }
                total_out += produced;
                if total_out > size {
                    return Err(Error::Limit("inflated object size"));
                }
                if status == Status::StreamEnd {
                    break;
                }
                if consumed == 0 && produced == 0 {
                    return Err(Error::Malformed("truncated zlib stream"));
                }
            }
            if total_out != size {
                return Err(Error::Malformed("pack entry size"));
            }
            out.truncate(total_out);
        } else {
            *out = inflate_buffered(&mut reader, size, &mut decode.stream, &mut decode.scratch)?;
            if out.len() != size {
                return Err(Error::Malformed("pack entry size"));
            }
        }
        let end = reader.pos;
        if entry.stream_crc.or(entry.crc).is_some() {
            self.verify_record_crc(entry, end)?;
        }
        Ok(Some((kind, end)))
    }

    pub(super) fn point_record_size(
        &mut self,
        entry: Entry,
        end: Option<u64>,
        decode: &mut DecodeBuffers,
    ) -> Result<u64, Error> {
        let end = match end {
            Some(end) => end,
            None => self.read_stream(entry, decode, None)?.2,
        };
        let len = self.record_len(Entry {
            end: Some(end),
            ..entry
        })?;
        if len > BLOB_COMPRESSED_LIMIT as u64 {
            return Err(Error::Limit("compressed pack entry size"));
        }
        self.verify_record_crc(entry, end)?;
        Ok(len)
    }

    fn verify_record_crc(&mut self, entry: Entry, end: u64) -> Result<(), Error> {
        if let Some(expected) = entry.stream_crc.or(entry.crc) {
            // The positional lookup has no reverse table. The zlib stream
            // supplies its exact end, including when it crosses a window.
            let crc = self.windows.record_crc(&mut self.file, entry.offset, end)?;
            if crc.finalize() != expected {
                return Err(Error::Checksum("pack entry"));
            }
        }
        Ok(())
    }

    // Connectivity has no outgoing edges to discover in a blob. Authenticate
    // its complete stream, retaining only the ordinary decoder scratch space.
    pub(super) fn stream_direct_blob(
        &mut self,
        entry: Entry,
        oid: Oid,
        decode: &mut DecodeBuffers,
        out: &mut dyn std::io::Write,
    ) -> Result<Option<usize>, Error> {
        let len = self.record_len(entry)?;
        // Connectivity consumes each direct blob once. Limit the ordinary
        // MiB windows here without changing positional or bulk readers.
        if self.windows.window_size == PACK_WINDOW_SIZE && self.windows.max_windows > 2 {
            self.windows.max_windows = 2;
            self.windows.truncate_windows(2);
        }
        let mut input = WindowReader {
            file: &mut self.file,
            windows: &mut self.windows,
            pos: entry.offset,
            remaining: len.min(BLOB_COMPRESSED_LIMIT as u64),
        };
        let (kind, size) = read_header(&mut input, entry.offset, self.hash)?;
        if !matches!(kind, Kind::Object(ObjectKind::Blob)) {
            return Ok(None);
        }
        if entry.end.is_some() && len > BLOB_COMPRESSED_LIMIT as u64 {
            return Err(Error::Limit("compressed pack entry size"));
        }
        super::bump_pack_record_reads();
        // Include the pack header, then only the compressed bytes zlib
        // consumes. Positional indexes may also buffer the next record.
        let expected = entry.stream_crc.or(entry.crc);
        let mut crc = expected
            .map(|_| {
                input
                    .windows
                    .record_crc(input.file, entry.offset, input.pos)
            })
            .transpose()?;
        let mut hash = blob_hash(oid, size)?;
        decode.stream.reset(true);
        let actual = super::loose::inflate_chunks(
            &mut input,
            size,
            &mut decode.stream,
            &mut decode.scratch,
            |bytes| {
                if let Some(crc) = &mut crc {
                    crc.update(bytes);
                }
            },
            |chunk| {
                hash.update(chunk);
                out.write_all(chunk)?;
                Ok(())
            },
        )?;
        if actual != size {
            return Err(Error::Malformed("pack entry size"));
        }
        let expected_end = if entry.crc.is_some() {
            Some(entry.end.unwrap_or(self.end))
        } else {
            entry.end
        };
        if expected_end.is_some_and(|end| end != input.pos) {
            return Err(Error::Malformed("trailing zlib data"));
        }
        if crc.map(crc32fast::Hasher::finalize) != expected {
            return Err(Error::Checksum("pack entry"));
        }
        if hash.finish()? != oid {
            return Err(Error::HashMismatch(oid));
        }
        super::count_work(|w| w.streamed_blob_bytes = w.streamed_blob_bytes.saturating_add(actual));
        Ok(Some(actual))
    }

    /// Verify an indexed non-delta `Blob` record (`size >= min_size`) in O(1) memory
    /// using `STREAM_VERIFY_CHUNK` (64 KiB) chunks without buffering the full compressed
    /// or inflated payload. Returns `Ok(Some((data_offset, comp_len, raw_len, crc)))`.
    pub(super) fn verify_raw_base_streaming(
        &mut self,
        entry: Entry,
        oid: Oid,
        min_size: usize,
        verified: bool,
        decode: &mut DecodeBuffers,
    ) -> Result<Option<(u64, u32, u32, u32)>, Error> {
        let Some(expected_crc) = entry.crc else {
            return Ok(None);
        };
        let len = self.record_len(entry)?;
        let mut hdr_reader = WindowReader {
            file: &mut self.file,
            windows: &mut self.windows,
            pos: entry.offset,
            remaining: len.min(48),
        };
        let (kind, size) = read_header(&mut hdr_reader, entry.offset, self.hash)?;
        if !matches!(kind, Kind::Object(ObjectKind::Blob)) || size < min_size {
            return Ok(None);
        }
        if len > BLOB_COMPRESSED_LIMIT as u64 {
            return Err(Error::Limit("compressed pack entry size"));
        }
        let hdr_len = hdr_reader.pos - entry.offset;
        let data_offset = entry.offset + hdr_len;
        let comp_len_u64 = len
            .checked_sub(hdr_len)
            .ok_or(Error::Malformed("pack entry range"))?;
        let comp_len =
            u32::try_from(comp_len_u64).map_err(|_| Error::Limit("compressed pack entry size"))?;
        let raw_len = u32::try_from(size).map_err(|_| Error::Limit("object size"))?;
        let mut crc = self
            .windows
            .record_crc(&mut self.file, entry.offset, data_offset)?;
        let mut payload = WindowReader {
            file: &mut self.file,
            windows: &mut self.windows,
            pos: data_offset,
            remaining: comp_len_u64,
        };
        if !verified {
            verify_object_id_streaming(
                &mut payload,
                oid,
                ObjectKind::Blob,
                size,
                &mut decode.stream,
                &mut decode.scratch,
                |chunk| {
                    crc.update(chunk);
                    Ok(())
                },
            )?;
        } else {
            while payload.remaining > 0 {
                let buf = payload.fill_buf()?;
                if buf.is_empty() {
                    return Err(Error::Checksum("pack entry"));
                }
                crc.update(buf);
                let n = buf.len();
                payload.consume(n);
            }
        }
        if crc.finalize() != expected_crc {
            return Err(Error::Checksum("pack entry"));
        }
        Ok(Some((data_offset, comp_len, raw_len, expected_crc)))
    }

    /// Stream raw compressed payload bytes of a previously verified non-delta
    /// record in `<= STREAM_VERIFY_CHUNK` (64 KiB) chunks while re-checking
    /// the full source record CRC32 (header + payload) against `expected_crc`.
    pub(super) fn stream_verified_raw_payload(
        &mut self,
        record_offset: u64,
        data_offset: u64,
        comp_len: u64,
        expected_crc: u32,
        out: &mut dyn std::io::Write,
    ) -> Result<(), Error> {
        let end = data_offset
            .checked_add(comp_len)
            .filter(|&e| record_offset < data_offset && e <= self.end)
            .ok_or(Error::Malformed("pack entry range"))?;
        let mut crc = self
            .windows
            .record_crc(&mut self.file, record_offset, data_offset)?;
        let mut pos = data_offset;
        while pos < end {
            let slice = self.windows.slice_at(&mut self.file, pos)?;
            if slice.is_empty() {
                return Err(Error::Checksum("pack entry"));
            }
            let n = slice
                .len()
                .min((end - pos) as usize)
                .min(STREAM_VERIFY_CHUNK);
            let chunk = &slice[..n];
            crc.update(chunk);
            out.write_all(chunk)?;
            pos += n as u64;
        }
        if crc.finalize() != expected_crc {
            return Err(Error::Checksum("pack entry"));
        }
        Ok(())
    }

    /// Stream an entire raw non-delta record (header + compressed payload) in
    /// `<= STREAM_VERIFY_CHUNK` chunks while verifying its `.idx` CRC32.
    pub(super) fn stream_raw_record(
        &mut self,
        entry: Entry,
        out: &mut dyn std::io::Write,
    ) -> Result<(), Error> {
        let expected_crc = entry
            .crc
            .ok_or(Error::Malformed("missing pack entry CRC"))?;
        let len = self.record_len(entry)?;
        if len > BLOB_COMPRESSED_LIMIT as u64 {
            return Err(Error::Limit("compressed pack entry size"));
        }
        let end = entry
            .offset
            .checked_add(len)
            .filter(|&e| e <= self.end)
            .ok_or(Error::Malformed("pack entry range"))?;
        let mut crc = crc32fast::Hasher::new();
        let mut pos = entry.offset;
        while pos < end {
            let slice = self.windows.slice_at(&mut self.file, pos)?;
            if slice.is_empty() {
                return Err(Error::Checksum("pack entry"));
            }
            let n = slice
                .len()
                .min((end - pos) as usize)
                .min(STREAM_VERIFY_CHUNK);
            let chunk = &slice[..n];
            crc.update(chunk);
            out.write_all(chunk)?;
            pos += n as u64;
        }
        if crc.finalize() != expected_crc {
            return Err(Error::Checksum("pack entry"));
        }
        Ok(())
    }

    /// [`Self::read_compressed`] for an entry from either kind of index. A
    /// positional index knows a record's CRC but not where it ends, so
    /// decode its zlib stream once to find the end before checking the CRC.
    pub(super) fn read_located<'a>(
        &mut self,
        entry: Entry,
        decode: &mut DecodeBuffers,
        bytes: &'a mut Vec<u8>,
    ) -> Result<CompressedRecord<'a>, Error> {
        if entry.crc.is_some() {
            return self.read_compressed(entry, bytes);
        }
        let crc = entry
            .stream_crc
            .ok_or(Error::Malformed("missing pack entry CRC"))?;
        let (_, _, end) = self.read_stream(entry, decode, None)?;
        self.read_compressed(
            Entry {
                end: Some(end),
                crc: Some(crc),
                ..entry
            },
            bytes,
        )
    }

    /// Like [`Self::read_located`], but returns the decoded payload from the
    /// single zlib pass alongside the CRC-checked compressed record bytes so
    /// callers do not inflate the same stream twice.
    pub(super) fn read_located_with_data<'a>(
        &mut self,
        entry: Entry,
        decode: &mut DecodeBuffers,
        bytes: &'a mut Vec<u8>,
    ) -> Result<(CompressedRecord<'a>, Vec<u8>), Error> {
        let crc = entry
            .crc
            .or(entry.stream_crc)
            .ok_or(Error::Malformed("missing pack entry CRC"))?;
        let (kind, data, end) = self.read_stream(entry, decode, None)?;
        let record = self.read_compressed(
            Entry {
                end: Some(end),
                crc: Some(crc),
                ..entry
            },
            bytes,
        )?;
        if record.kind != kind {
            return Err(Error::Malformed("pack record changed"));
        }
        Ok((record, data))
    }

    pub(super) fn read_compressed<'a>(
        &mut self,
        entry: Entry,
        bytes: &'a mut Vec<u8>,
    ) -> Result<CompressedRecord<'a>, Error> {
        super::bump_pack_record_reads();
        let (kind, size, data_offset) = self.read_record(entry, bytes)?;
        Ok(CompressedRecord {
            offset: entry.offset,
            kind,
            size,
            bytes,
            data_offset,
        })
    }

    fn read_record(
        &mut self,
        entry: Entry,
        bytes: &mut Vec<u8>,
    ) -> Result<(Kind, usize, usize), Error> {
        let crc = entry
            .crc
            .ok_or(Error::Malformed("missing pack entry CRC"))?;
        let len = self.record_len(entry)?;
        if len > COMPRESSED_LIMIT as u64 {
            let (kind, _) = self.record_header(entry)?;
            if len > compressed_limit_for_kind(kind) as u64 {
                return Err(Error::Limit("compressed pack entry size"));
            }
        }
        bytes.resize(len as usize, 0);
        if let Err(error) = self
            .windows
            .read_exact_into(&mut self.file, entry.offset, bytes)
        {
            return if error.kind() == std::io::ErrorKind::UnexpectedEof {
                Err(Error::Checksum("pack entry"))
            } else {
                Err(error.into())
            };
        }
        if crc32fast::hash(bytes) != crc {
            return Err(Error::Checksum("pack entry"));
        }
        let mut rest = bytes.as_slice();
        let (kind, size) = read_header(&mut rest, entry.offset, self.hash)?;
        let data_offset = bytes.len() - rest.len();
        Ok((kind, size, data_offset))
    }

    /// Read only enough of a record to identify its dependency. Full record
    /// verification still checks the CRC, zlib stream and reconstructed ID.
    /// Widely scattered type queries would otherwise evict a megabyte
    /// window for each header. The longest header has two varints or an
    /// object ID after its size.
    pub(super) fn point_kind(&mut self, entry: Entry) -> Result<Kind, Error> {
        let mut buf = [0; 48];
        let n = self.record_len(entry)?.min(buf.len() as u64) as usize;
        file_read_exact_at(&mut self.file, &mut buf[..n], entry.offset)?;
        Ok(read_header(&mut &buf[..n], entry.offset, self.hash)?.0)
    }

    /// Read a record's `(Kind, size)` header through the sequential sliding window cache.
    pub(super) fn windowed_header(&mut self, entry: Entry) -> Result<(Kind, usize), Error> {
        let n = self.record_len(entry)?.min(48) as usize;
        if let Some(slice) = self
            .windows
            .single_window_range(&mut self.file, entry.offset, n)?
        {
            let mut rest = slice;
            return read_header(&mut rest, entry.offset, self.hash);
        }
        let mut buf = [0u8; 48];
        self.windows
            .read_exact_into(&mut self.file, entry.offset, &mut buf[..n])?;
        read_header(&mut &buf[..n], entry.offset, self.hash)
    }

    /// Header-only, zero-inflation `O(n)` scan of all physical records in this packfile
    /// to classify bloated deltas and clustered large compressible un-deltified blobs.
    /// Never inflates zlib streams, never allocates per-object buffers, and skips huge
    /// record payloads via targeted 48-byte positional reads so multi-GB packs scan in
    /// milliseconds.
    pub(super) fn scan_bloat_headers(
        &mut self,
        index: &Index,
        buckets: &mut [(u64, u64, u64); FULL_BLOB_BUCKETS],
        report: &mut PackBloatReport,
    ) -> Result<(), Error> {
        const READ_AHEAD: usize = 64 * 1024;
        const SMALL_REC_CUTOFF: u64 = 16 * 1024;

        let count = index.object_count();
        let pack_payload_bytes = self.end.saturating_sub(PACK_HEADER);
        report.eligible_pack_bytes = report
            .eligible_pack_bytes
            .saturating_add(pack_payload_bytes);
        report.scanned_packs = report.scanned_packs.saturating_add(1);
        if count == 0 {
            return Ok(());
        }

        // 1 byte per physical record: lower 4 bits hold resolved object kind
        // (1=Commit, 2=Tree, 3=Blob, 4=Tag) for OFS_DELTA resolution, and bit 7
        // (`HAS_DELTA_CHILD`) marks bases that already anchor at least one healthy delta.
        let mut resolved_kinds = vec![0u8; count];
        let mut deferred_deltas: Vec<(u32, u32)> = Vec::new();
        let mut candidate_blobs: Vec<(u32, u8, u64)> = Vec::new();
        let mut io_buf: Vec<u8> = Vec::new();
        let mut io_start: u64 = 0;
        let mut io_len: usize = 0;
        let mut hdr_small = [0u8; 48];
        let whole_resident = self.windows.whole_pack_slice().is_some();

        for order in 0..count {
            let offset = index.offset_at_order(order);
            let end = index.offset_at_order_end(order, self.end);
            if end <= offset || end > self.end {
                return Err(Error::Malformed("pack entry range"));
            }
            let record_len = end - offset;
            let need = record_len.min(48) as usize;

            let header_slice: &[u8] = if whole_resident {
                let whole = self
                    .windows
                    .whole_pack_slice()
                    .ok_or(Error::Malformed("pack window"))?;
                let start =
                    usize::try_from(offset).map_err(|_| Error::Malformed("pack entry offset"))?;
                whole
                    .get(start..start.saturating_add(need))
                    .ok_or(Error::Malformed("pack entry range"))?
            } else if io_len > 0
                && offset >= io_start
                && offset.saturating_add(need as u64) <= io_start.saturating_add(io_len as u64)
            {
                let rel = (offset - io_start) as usize;
                &io_buf[rel..rel + need]
            } else if record_len <= SMALL_REC_CUTOFF {
                if io_buf.len() < READ_AHEAD {
                    io_buf.resize(READ_AHEAD, 0);
                }
                let want = (self.end - offset).min(READ_AHEAD as u64) as usize;
                let mut filled = 0usize;
                while filled < want {
                    let n = file_read_at(
                        &mut self.file,
                        &mut io_buf[filled..want],
                        offset.saturating_add(filled as u64),
                    )?;
                    if n == 0 {
                        break;
                    }
                    filled += n;
                }
                if filled < need {
                    return Err(Error::Malformed("truncated pack header"));
                }
                io_start = offset;
                io_len = filled;
                &io_buf[..need]
            } else {
                file_read_exact_at(&mut self.file, &mut hdr_small[..need], offset)?;
                &hdr_small[..need]
            };

            let mut rest = header_slice;
            let (kind, raw_size) = read_header(&mut rest, offset, self.hash)?;
            let hdr_len = (header_slice.len() - rest.len()) as u64;
            let comp_bytes = record_len.saturating_sub(hdr_len);
            let raw_bytes = raw_size as u64;
            report.scanned_objects = report.scanned_objects.saturating_add(1);

            match kind {
                Kind::Object(obj_kind) => {
                    resolved_kinds[order] = object_kind_tag(obj_kind);
                    if obj_kind == ObjectKind::Commit {
                        report.commit_count = report.commit_count.saturating_add(1);
                    } else if obj_kind == ObjectKind::Blob
                        && raw_bytes > 0
                        && comp_bytes.saturating_mul(100) < raw_bytes.saturating_mul(90)
                        && (comp_bytes >= BLOATED_FULL_BLOB_MIN_COMP_BYTES
                            || (comp_bytes >= BLOATED_FULL_BLOB_LARGE_RAW_MIN_COMP_BYTES
                                && raw_bytes >= BLOATED_FULL_BLOB_LARGE_RAW_BYTES))
                    {
                        candidate_blobs.push((
                            order as u32,
                            full_blob_size_bucket(raw_bytes) as u8,
                            record_len,
                        ));
                    }
                }
                Kind::Offset(base_off) => {
                    let bloated = is_bloated_delta_record(comp_bytes, raw_bytes);
                    if let Some(base_order) = index.order_of_offset(base_off)
                        && base_order < order
                    {
                        if !bloated {
                            resolved_kinds[base_order] |= HAS_DELTA_CHILD;
                        }
                        let base_tag = resolved_kinds[base_order] & OBJECT_KIND_MASK;
                        if base_tag != 0 {
                            resolved_kinds[order] |= base_tag;
                            if base_tag == object_kind_tag(ObjectKind::Commit) {
                                report.commit_count = report.commit_count.saturating_add(1);
                            }
                        } else {
                            deferred_deltas.push((order as u32, base_order as u32));
                        }
                    }
                    if bloated {
                        report.bloated_delta_bytes =
                            report.bloated_delta_bytes.saturating_add(record_len);
                    }
                }
                Kind::Reference(base_oid) => {
                    let bloated = is_bloated_delta_record(comp_bytes, raw_bytes);
                    if let Some(base_entry) = index.find(base_oid)?
                        && let Some(base_order) = index.order_of_offset(base_entry.offset)
                    {
                        if !bloated {
                            resolved_kinds[base_order] |= HAS_DELTA_CHILD;
                        }
                        let base_tag = resolved_kinds[base_order] & OBJECT_KIND_MASK;
                        if base_tag != 0 {
                            resolved_kinds[order] |= base_tag;
                            if base_tag == object_kind_tag(ObjectKind::Commit) {
                                report.commit_count = report.commit_count.saturating_add(1);
                            }
                        } else {
                            deferred_deltas.push((order as u32, base_order as u32));
                        }
                    }
                    if bloated {
                        report.bloated_delta_bytes =
                            report.bloated_delta_bytes.saturating_add(record_len);
                    }
                }
            }
        }

        // Resolve forward `OBJ_REF_DELTA` chains (and any deltas chained off them)
        // in bounded fixed-point passes so commit counts stay accurate even when
        // bases appear after their deltas.
        if !deferred_deltas.is_empty() {
            let mut pending = deferred_deltas;
            for _ in 0..64 {
                let before = pending.len();
                let mut next = Vec::new();
                for (ord, base_ord) in pending {
                    let base_tag = resolved_kinds[base_ord as usize] & OBJECT_KIND_MASK;
                    if base_tag != 0 {
                        resolved_kinds[ord as usize] |= base_tag;
                        if base_tag == object_kind_tag(ObjectKind::Commit) {
                            report.commit_count = report.commit_count.saturating_add(1);
                        }
                    } else {
                        next.push((ord, base_ord));
                    }
                }
                pending = next;
                if pending.is_empty() || pending.len() == before {
                    break;
                }
            }
        }

        // Exclude full blobs that already serve as roots of healthy delta chains;
        // only orphan un-deltified large compressible blobs count as bloat candidates.
        for (order, bucket, record_len) in candidate_blobs {
            if resolved_kinds[order as usize] & HAS_DELTA_CHILD != 0 {
                continue;
            }
            report.compressible_full_blob_bytes = report
                .compressible_full_blob_bytes
                .saturating_add(record_len);
            let slot = &mut buckets[bucket as usize];
            slot.0 = slot.0.saturating_add(1);
            slot.1 = slot.1.saturating_add(record_len);
            if record_len > slot.2 {
                slot.2 = record_len;
            }
        }
        Ok(())
    }

    /// Read a scattered record without filling a large payload window on
    /// cold single-object probes, then engage the bounded sliding window cache
    /// on sustained multi-header batches so nearby records and delta bases
    /// share window fills without issuing one `pread64` per record.
    pub(super) fn header(
        &mut self,
        entry: Entry,
        stream: &mut Option<Inflate>,
    ) -> Result<RecordHeader, Error> {
        super::count_work(|w| w.pack_headers += 1);
        let len = self.record_len(entry)?;
        let n = len.min(512) as usize;
        if let HeaderReads::Adaptive(reads) = &mut self.windows.header_reads {
            *reads += 1;
            if *reads > 8 {
                self.windows.header_reads = HeaderReads::Windowed;
                if self.windows.file_len > self.windows.whole_pack_threshold
                    && self.windows.windows.is_empty()
                    && self.windows.window_size < SUSTAINED_PACK_WINDOW_SIZE
                {
                    self.windows.window_size = SUSTAINED_PACK_WINDOW_SIZE;
                    self.windows.max_windows = self.windows.max_windows.max(256);
                }
            }
        }
        if matches!(self.windows.header_reads, HeaderReads::Windowed) {
            let slice = self.windows.slice_at(&mut self.file, entry.offset)?;
            if slice.len() >= n {
                if let Some(record) =
                    try_header_from_slice(entry.offset, self.hash, &slice[..n], stream)?
                {
                    return Ok(record);
                }
                let mut buf = [0u8; 512];
                buf[..n].copy_from_slice(&slice[..n]);
                return self.header_from(entry.offset, len, &buf[..n], stream);
            }
            let mut buf = [0u8; 512];
            self.windows
                .read_exact_into(&mut self.file, entry.offset, &mut buf[..n])?;
            return self.header_from(entry.offset, len, &buf[..n], stream);
        }
        let mut buf = [0u8; 512];
        if let Some(bytes) = self.windows.find_window(entry.offset).and_then(|i| {
            let window = &self.windows.windows[i];
            let start = (entry.offset - window.offset) as usize;
            window.data.get(start..start + n)
        }) {
            if let Some(record) = try_header_from_slice(entry.offset, self.hash, bytes, stream)? {
                return Ok(record);
            }
            buf[..n].copy_from_slice(bytes);
        } else {
            file_read_exact_at(&mut self.file, &mut buf[..n], entry.offset)?;
            super::odb::count_bytes(|perf| perf.direct_header_bytes += n);
        }
        self.header_from(entry.offset, len, &buf[..n], stream)
    }

    /// [`Self::header`] for a scan over every record in offset order. The
    /// window cache then reads the pack once, front to back, and a record
    /// larger than a window costs only the window holding its first bytes.
    pub(super) fn scan_header(
        &mut self,
        offset: u64,
        end: u64,
        stream: &mut Option<Inflate>,
    ) -> Result<RecordHeader, Error> {
        super::count_work(|w| w.pack_headers += 1);
        let len = end
            .checked_sub(offset)
            .filter(|&len| len > 0 && end <= self.end)
            .ok_or(Error::Malformed("pack entry range"))?;
        // Enough for the header and the start of most delta streams. A
        // longer Huffman table continues through the window reader.
        let n = len.min(128) as usize;
        let slice = self.windows.slice_at(&mut self.file, offset)?;
        if slice.len() >= n {
            if let Some(record) = try_header_from_slice(offset, self.hash, &slice[..n], stream)? {
                return Ok(record);
            }
            let mut buf = [0u8; 128];
            buf[..n].copy_from_slice(&slice[..n]);
            return self.header_from(offset, len, &buf[..n], stream);
        }
        let mut buf = [0u8; 128];
        self.windows
            .read_exact_into(&mut self.file, offset, &mut buf[..n])?;
        self.header_from(offset, len, &buf[..n], stream)
    }

    /// Parse a record header from the first bytes of its `len`-byte record.
    fn header_from(
        &mut self,
        offset: u64,
        len: u64,
        prefix: &[u8],
        stream: &mut Option<Inflate>,
    ) -> Result<RecordHeader, Error> {
        let n = prefix.len();
        let mut input = prefix;
        let (kind, size) = read_header(&mut input, offset, self.hash)?;
        // CMF/FLG, at least one deflate block and the Adler-32 trailer.
        if input.len() < 8
            || input[0] & 15 != 8
            || input[0] >> 4 > 7
            || input[1] & 32 != 0
            || !u16::from_be_bytes([input[0], input[1]]).is_multiple_of(31)
        {
            return Err(Error::Malformed("pack entry zlib header"));
        }
        let delta = if matches!(kind, Kind::Object(_)) {
            None
        } else {
            let stream = stream.get_or_insert_with(|| Inflate::new(true, 15));
            stream.reset(true);
            // A dynamic Huffman table can extend past the positional read.
            let mut rest = WindowReader {
                file: &mut self.file,
                windows: &mut self.windows,
                pos: offset + n as u64,
                remaining: len.min(COMPRESSED_LIMIT as u64) - n as u64,
            };
            Some(delta_sizes(stream, size, input.chain(&mut rest))?)
        };
        Ok(RecordHeader { kind, size, delta })
    }

    pub(super) fn record_kind(&mut self, entry: Entry) -> Result<Kind, Error> {
        self.record_header(entry).map(|(kind, _)| kind)
    }

    pub(super) fn record_header(&mut self, entry: Entry) -> Result<(Kind, usize), Error> {
        let len = self.record_len(entry)?;
        let mut reader = WindowReader {
            file: &mut self.file,
            windows: &mut self.windows,
            pos: entry.offset,
            remaining: len,
        };
        read_header(&mut reader, entry.offset, self.hash)
    }

    pub(super) fn record_len(&self, entry: Entry) -> Result<u64, Error> {
        let end = entry.end.unwrap_or(self.end);
        let len = end
            .checked_sub(entry.offset)
            .filter(|&len| len > 0)
            .ok_or(Error::Malformed("pack entry range"))?;
        if end > self.end {
            return Err(Error::Malformed("pack entry range"));
        }
        Ok(len)
    }
}

/// Minimum compressed delta payload (32 KiB) considered potentially bloated.
const BLOATED_DELTA_MIN_COMP_BYTES: u64 = 32 * 1024;
/// Raw delta payload threshold (128 KiB) above which any >=32 KiB compressed delta counts as bloated.
const BLOATED_DELTA_LARGE_RAW_BYTES: u64 = 128 * 1024;
/// Minimum compressed size (64 KiB) for a compressible un-deltified full blob candidate.
const BLOATED_FULL_BLOB_MIN_COMP_BYTES: u64 = 64 * 1024;
/// Minimum compressed size (16 KiB) for highly compressible large (>=128 KiB raw) un-deltified blobs.
const BLOATED_FULL_BLOB_LARGE_RAW_MIN_COMP_BYTES: u64 = 16 * 1024;
/// Minimum raw size (128 KiB) paired with `BLOATED_FULL_BLOB_LARGE_RAW_MIN_COMP_BYTES`.
const BLOATED_FULL_BLOB_LARGE_RAW_BYTES: u64 = 128 * 1024;
/// Lower 4-bit mask for `object_kind_tag` inside `resolved_kinds`.
const OBJECT_KIND_MASK: u8 = 0x0f;
/// Bit flag in `resolved_kinds` marking a record that anchors at least one healthy delta.
const HAS_DELTA_CHILD: u8 = 0x80;
/// Log-size histogram buckets for clustering similar-size orphan compressible full blobs
/// (8 equal-width sub-buckets per power-of-2 across `[16 KiB .. 1 TiB)`).
pub(super) const FULL_BLOB_BUCKETS: usize = 256;

/// Header-only, zero-inflation bloat analysis across eligible packfiles.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub(crate) struct PackBloatReport {
    pub scanned_packs: usize,
    pub skipped_planned_packs: usize,
    pub eligible_pack_bytes: u64,
    pub scanned_objects: u64,
    pub commit_count: u64,
    pub bloated_delta_bytes: u64,
    pub bloated_full_blob_bytes: u64,
    pub compressible_full_blob_bytes: u64,
}

impl PackBloatReport {
    #[inline]
    pub(crate) fn total_bloated_bytes(&self) -> u64 {
        self.bloated_delta_bytes
            .saturating_add(self.bloated_full_blob_bytes)
    }

    /// Decide whether an ordinary `rgit.repackPlanner=auto` full repack should
    /// auto-promote to deterministic hierarchical delta recomputation.
    ///
    /// At the default `min_eligible_bytes = 16 MiB`, triggers when total bloated
    /// bytes reach `>= 64 MiB` (`4 * min_eligible_bytes`) OR `>= 10%` of eligible
    /// pack bytes once eligible pack bytes are `>= 16 MiB`. Setting
    /// `min_eligible_bytes = 0` disables the pack-size floor and uses the `>= 10%`
    /// ratio check across any non-empty eligible pack.
    pub(crate) fn should_promote(&self, min_eligible_bytes: u64) -> bool {
        let bloated = self.total_bloated_bytes();
        if bloated == 0 || self.eligible_pack_bytes == 0 {
            return false;
        }
        let abs_threshold = if min_eligible_bytes == 0 {
            u64::MAX
        } else {
            min_eligible_bytes.saturating_mul(4)
        };
        bloated >= abs_threshold
            || (self.eligible_pack_bytes >= min_eligible_bytes
                && bloated.saturating_mul(10) >= self.eligible_pack_bytes)
    }
}

#[inline]
fn is_bloated_delta_record(comp_bytes: u64, raw_bytes: u64) -> bool {
    comp_bytes >= BLOATED_DELTA_MIN_COMP_BYTES
        && (raw_bytes >= BLOATED_DELTA_LARGE_RAW_BYTES || comp_bytes.saturating_mul(2) > raw_bytes)
}

#[inline]
fn object_kind_tag(kind: ObjectKind) -> u8 {
    match kind {
        ObjectKind::Commit => 1,
        ObjectKind::Tree => 2,
        ObjectKind::Blob => 3,
        ObjectKind::Tag => 4,
    }
}

#[inline]
fn full_blob_size_bucket(raw_bytes: u64) -> usize {
    if raw_bytes < 16 * 1024 {
        return 0;
    }
    let exp = (raw_bytes.ilog2() as usize).saturating_sub(14);
    if exp >= 31 {
        return FULL_BLOB_BUCKETS - 1;
    }
    let shift = exp + 14 - 3;
    let sub = ((raw_bytes >> shift) as usize) & 0b111;
    exp * 8 + sub
}

pub(super) fn finalize_full_blob_buckets(
    buckets: &[(u64, u64, u64); FULL_BLOB_BUCKETS],
    report: &mut PackBloatReport,
) {
    if report.commit_count >= 2 || report.scanned_packs >= 2 {
        let mut excess = 0u64;
        for &(count, total_bytes, max_bytes) in buckets {
            if count >= 3 {
                excess = excess.saturating_add(total_bytes.saturating_sub(max_bytes));
            }
        }
        report.bloated_full_blob_bytes = excess;
    }
}

/// The self-contained, seekable case only. Unlike the recovery and thin
/// decoders this path never needs to return an inventory of object bodies.
pub(crate) struct StreamIndex {
    pub hash: Oid,
    pub index: Vec<u8>,
}

/// Pass-1 scan metadata of a received packfile. Keeps compact 24-byte rows,
/// base OIDs, and any `REF_DELTA` OIDs so Pass 2 can resolve delta trees in
/// parallel without re-scanning record boundaries.
pub(crate) struct ScannedPack {
    rows: Vec<ScannedRow>,
    base_oids: Vec<Oid>,
    ref_deltas: Vec<Oid>,
    digest: Oid,
    len: u64,
    end: u64,
    hash: HashKind,
    base_inflated: u64,
}

/// Output of indexing a received pack (optionally with fused object visiting).
pub(crate) struct ReceivedPack {
    pub hash: Oid,
    pub index: Vec<u8>,
    /// True when thin-pack external bases were materialized into a replacement
    /// pack; callers running a fused visitor should re-validate the thickened
    /// index so appended bases and their dependents are checked uniformly.
    pub thickened: bool,
}

#[derive(Clone, Copy)]
struct ScannedRow {
    offset: u64,
    crc: u32,
    size: u32,
    /// For full objects (`tag < 4`): index into `base_oids`.
    /// For `OFS_DELTA` (`tag == 4`): resolved physical row index of base.
    /// For `REF_DELTA` (`tag == 5`): index into `ref_deltas`.
    aux: u32,
    /// 0=Commit, 1=Tree, 2=Blob, 3=Tag, 4=OffsetDelta, 5=RefDelta.
    tag: u8,
}

const TAG_COMMIT: u8 = 0;
const TAG_TREE: u8 = 1;
const TAG_BLOB: u8 = 2;
const TAG_TAG: u8 = 3;
const TAG_OFS_DELTA: u8 = 4;
const TAG_REF_DELTA: u8 = 5;

#[inline]
fn kind_to_tag(kind: ObjectKind) -> u8 {
    match kind {
        ObjectKind::Commit => TAG_COMMIT,
        ObjectKind::Tree => TAG_TREE,
        ObjectKind::Blob => TAG_BLOB,
        ObjectKind::Tag => TAG_TAG,
    }
}

#[inline]
fn tag_to_kind(tag: u8) -> Option<ObjectKind> {
    match tag {
        TAG_COMMIT => Some(ObjectKind::Commit),
        TAG_TREE => Some(ObjectKind::Tree),
        TAG_BLOB => Some(ObjectKind::Blob),
        TAG_TAG => Some(ObjectKind::Tag),
        _ => None,
    }
}

trait ScanBuffer: BufRead {
    fn current_buffer(&self) -> &[u8];
}

impl<R: Read> ScanBuffer for BufReader<R> {
    fn current_buffer(&self) -> &[u8] {
        self.buffer()
    }
}

impl ScanBuffer for ChannelReader {
    fn current_buffer(&self) -> &[u8] {
        &self.buf[self.pos..]
    }
}

struct Scan<R> {
    input: R,
    digest: super::loose::Checksum,
    crc: crc32fast::Hasher,
}

impl<R: ScanBuffer> Read for Scan<R> {
    fn read(&mut self, out: &mut [u8]) -> std::io::Result<usize> {
        let n = self.fill_buf()?.read(out)?;
        self.consume(n);
        Ok(n)
    }
}

impl<R: ScanBuffer> BufRead for Scan<R> {
    fn fill_buf(&mut self) -> std::io::Result<&[u8]> {
        self.input.fill_buf()
    }

    fn consume(&mut self, n: usize) {
        let bytes = &self.input.current_buffer()[..n];
        self.digest.update(bytes);
        self.crc.update(bytes);
        self.input.consume(n);
    }
}

/// Bounded-channel `BufRead` consumer for overlapping network download with
/// Pass-1 pack framing, CRC32, SHA digest, and base-object hashing.
struct ChannelReader {
    rx: std::sync::mpsc::Receiver<Vec<u8>>,
    buf: Vec<u8>,
    pos: usize,
    eof: bool,
}

impl ChannelReader {
    fn new(rx: std::sync::mpsc::Receiver<Vec<u8>>) -> Self {
        Self {
            rx,
            buf: Vec::new(),
            pos: 0,
            eof: false,
        }
    }
}

impl Read for ChannelReader {
    fn read(&mut self, out: &mut [u8]) -> std::io::Result<usize> {
        let available = self.fill_buf()?;
        let n = available.len().min(out.len());
        out[..n].copy_from_slice(&available[..n]);
        self.consume(n);
        Ok(n)
    }
}

impl BufRead for ChannelReader {
    fn fill_buf(&mut self) -> std::io::Result<&[u8]> {
        while self.pos >= self.buf.len() {
            if self.eof {
                return Ok(&[]);
            }
            match self.rx.recv() {
                Ok(chunk) if chunk.is_empty() => continue,
                Ok(chunk) => {
                    self.buf = chunk;
                    self.pos = 0;
                }
                Err(_) => {
                    self.eof = true;
                    return Ok(&[]);
                }
            }
        }
        Ok(&self.buf[self.pos..])
    }

    fn consume(&mut self, amt: usize) {
        self.pos = (self.pos + amt).min(self.buf.len());
    }
}

/// Writer that tees received pack bytes to a file and into a bounded channel
/// (at most 4 × 256 KiB = 1 MiB in flight) for concurrent Pass-1 scanning.
/// If the scanner fails early, raw bytes continue to the file so downstream
/// failpoints fire in the exact same order before validation surfaces the error.
struct PipelineTee<W> {
    inner: W,
    tx: Option<std::sync::mpsc::SyncSender<Vec<u8>>>,
    pending: Vec<u8>,
}

const PIPELINE_CHUNK: usize = 256 * 1024;

impl<W: std::io::Write> PipelineTee<W> {
    fn new(inner: W, tx: std::sync::mpsc::SyncSender<Vec<u8>>) -> Self {
        Self {
            inner,
            tx: Some(tx),
            pending: Vec::with_capacity(PIPELINE_CHUNK),
        }
    }

    fn finish_tee(&mut self) {
        if let Some(tx) = self.tx.take()
            && !self.pending.is_empty()
        {
            let chunk = std::mem::take(&mut self.pending);
            let _ = tx.send(chunk);
        }
    }
}

impl<W: std::io::Write> std::io::Write for PipelineTee<W> {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.inner.write_all(buf)?;
        if let Some(tx) = &self.tx {
            let mut rest = buf;
            while !rest.is_empty() {
                let space = PIPELINE_CHUNK.saturating_sub(self.pending.len());
                let take = rest.len().min(space);
                self.pending.extend_from_slice(&rest[..take]);
                rest = &rest[take..];
                if self.pending.len() >= PIPELINE_CHUNK {
                    let chunk =
                        std::mem::replace(&mut self.pending, Vec::with_capacity(PIPELINE_CHUNK));
                    if tx.send(chunk).is_err() {
                        self.tx = None;
                        self.pending.clear();
                        break;
                    }
                }
            }
        }
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        self.inner.flush()
    }
}

/// Run a producer writing pack bytes into `file` while simultaneously scanning
/// Pass 1 (record framing, CRCs, pack SHA digest, and base-object OIDs) on a
/// scoped worker thread with a 1 MiB bounded buffer.
pub(crate) fn stream_and_scan_pack<T, E>(
    file: &mut File,
    hash: HashKind,
    check: impl Fn() -> std::io::Result<()> + Sync,
    produce: impl FnOnce(&mut dyn std::io::Write) -> Result<T, E>,
) -> Result<(T, Result<ScannedPack, Error>), E> {
    let (tx, rx) = std::sync::mpsc::sync_channel::<Vec<u8>>(4);
    std::thread::scope(|scope| {
        let scanner = std::thread::Builder::new().spawn_scoped(scope, || {
            let reader = ChannelReader::new(rx);
            scan_pack_reader(reader, hash, None, &check)
        });
        let mut tee = PipelineTee::new(file, tx);
        let produced = produce(&mut tee);
        tee.finish_tee();
        drop(tee);
        let scanned = match scanner {
            Ok(handle) => match handle.join() {
                Ok(res) => res,
                Err(_) => Err(Error::Malformed("pack scanner failed")),
            },
            Err(err) => Err(Error::Io(err)),
        };
        Ok((produced?, scanned))
    })
}

fn scan_pack_reader<R: ScanBuffer>(
    input: R,
    hash: HashKind,
    expected_len: Option<u64>,
    mut check: impl FnMut() -> std::io::Result<()>,
) -> Result<ScannedPack, Error> {
    let width = hash.byte_len() as u64;
    let max_end = match expected_len {
        Some(len) => {
            if len > MAX_STREAM_PACK {
                return Err(Error::Limit("pack size"));
            }
            len.checked_sub(width)
                .filter(|&n| n >= PACK_HEADER)
                .ok_or(Error::Malformed("pack trailer"))?
        }
        None => MAX_STREAM_PACK - width,
    };
    let mut scan = Scan {
        input,
        digest: super::loose::Checksum::new(hash),
        crc: crc32fast::Hasher::new(),
    };
    let count = match read_pack_header(&mut scan) {
        Ok(c) => c,
        Err(Error::Io(e))
            if expected_len.is_none() && e.kind() == std::io::ErrorKind::UnexpectedEof =>
        {
            return Err(Error::Malformed("pack trailer"));
        }
        Err(e) => return Err(e),
    };
    if count > MAX_PACK_OBJECTS
        || (expected_len.is_some() && count as u64 > (max_end - PACK_HEADER) / 9)
    {
        return Err(Error::Limit("pack object count"));
    }
    let mut rows = Vec::with_capacity(count.min(16_384));
    let mut base_oids = Vec::new();
    let mut ref_deltas = Vec::new();
    let mut offset = PACK_HEADER;
    let mut base_inflated = 0u64;
    let mut stream = Inflate::new(true, 15);
    let mut scratch = vec![0u8; STREAM_VERIFY_CHUNK];
    for _row in 0..count {
        check()?;
        if offset >= max_end {
            return Err(if expected_len.is_some() {
                Error::Malformed("pack object size")
            } else {
                Error::Limit("pack size")
            });
        }
        scan.crc.reset();
        let avail = max_end - offset;
        let hdr_cap = avail.min(48);
        let mut hdr_reader = (&mut scan).take(hdr_cap);
        let (kind, size) = read_header(&mut hdr_reader, offset, hash)?;
        let hdr_len = hdr_cap - hdr_reader.limit();
        let comp_limit = compressed_limit_for_kind(kind) as u64;
        if hdr_len > comp_limit {
            return Err(Error::Limit("compressed pack entry size"));
        }
        let body_limit = (avail - hdr_len).min(comp_limit - hdr_len);
        let mut body_reader = (&mut scan).take(body_limit);
        stream.reset(true);
        let (actual, row_tag, aux) = match kind {
            Kind::Object(obj_kind) => {
                let mut hasher = super::loose::Checksum::new(hash);
                hasher.update(
                    &rgit_kernel::oid::ObjectHeader {
                        kind: obj_kind,
                        size,
                    }
                    .encode()?,
                );
                let actual = super::loose::inflate_chunks(
                    &mut body_reader,
                    size,
                    &mut stream,
                    &mut scratch,
                    |_| {},
                    |chunk| {
                        hasher.update(chunk);
                        Ok(())
                    },
                )?;
                let id = hasher.finish()?;
                let idx = base_oids.len() as u32;
                base_oids.push(id);
                base_inflated = base_inflated
                    .checked_add(size as u64)
                    .ok_or(Error::Limit("inflated pack size"))?;
                (actual, kind_to_tag(obj_kind), idx)
            }
            Kind::Offset(base_offset) => {
                let base_row = rows
                    .binary_search_by_key(&base_offset, |r: &ScannedRow| r.offset)
                    .map_err(|_| Error::Malformed("delta base offset"))?
                    as u32;
                let actual = super::loose::inflate_chunks(
                    &mut body_reader,
                    size,
                    &mut stream,
                    &mut scratch,
                    |_| {},
                    |_| Ok(()),
                )?;
                (actual, TAG_OFS_DELTA, base_row)
            }
            Kind::Reference(base_id) => {
                let ref_idx = ref_deltas.len() as u32;
                ref_deltas.push(base_id);
                let actual = super::loose::inflate_chunks(
                    &mut body_reader,
                    size,
                    &mut stream,
                    &mut scratch,
                    |_| {},
                    |_| Ok(()),
                )?;
                (actual, TAG_REF_DELTA, ref_idx)
            }
        };
        if actual != size {
            return Err(Error::Malformed("pack object size"));
        }
        let next = offset + hdr_len + (body_limit - body_reader.limit());
        let crc = std::mem::take(&mut scan.crc).finalize();
        rows.push(ScannedRow {
            offset,
            crc,
            size: size as u32,
            aux,
            tag: row_tag,
        });
        offset = next;
    }
    if expected_len.is_some() && offset != max_end {
        return Err(Error::Malformed("unconsumed pack bytes"));
    }
    let end = offset;
    let total_len = end + width;
    if total_len > MAX_STREAM_PACK {
        return Err(Error::Limit("pack size"));
    }
    if count as u64 > (end - PACK_HEADER) / 9 {
        return Err(Error::Limit("pack object count"));
    }
    if base_inflated > inflated_pack_limit(total_len) {
        return Err(Error::Limit("inflated pack size"));
    }
    let digest = scan.digest.finish()?;
    let mut trailer = [0u8; 32];
    match scan.input.read_exact(&mut trailer[..hash.byte_len()]) {
        Ok(()) => {}
        Err(e) if expected_len.is_none() && e.kind() == std::io::ErrorKind::UnexpectedEof => {
            return Err(Error::Malformed("pack trailer"));
        }
        Err(e) => return Err(Error::Io(e)),
    }
    if digest.as_bytes() != &trailer[..hash.byte_len()] || scan.input.read(&mut [0])? != 0 {
        return Err(Error::Checksum("received pack"));
    }
    super::count_work(|work| {
        work.pack_verifies += 1;
        work.pack_verify_bytes += end;
    });
    Ok(ScannedPack {
        rows,
        base_oids,
        ref_deltas,
        digest,
        len: total_len,
        end,
        hash,
        base_inflated,
    })
}

pub(crate) fn index_stream(
    file: File,
    hash: HashKind,
    check: impl FnMut() -> std::io::Result<()>,
) -> Result<StreamIndex, Error> {
    index_received(file, hash, None, check)
}

/// A negotiated thin pack can borrow bases from the destination. Resolve
/// forward references first, then materialize missing bases one at a time
/// in a private replacement pack. Never patch the received bytes in place.
pub(crate) fn index_received(
    file: File,
    hash: HashKind,
    local: Option<(&Anchor, &super::odb::ObjectDatabase)>,
    mut check: impl FnMut() -> std::io::Result<()>,
) -> Result<StreamIndex, Error> {
    let len = file.metadata()?.len();
    let scan_file = file.try_clone()?;
    let scanned = scan_pack_reader(
        BufReader::with_capacity(256 * 1024, scan_file),
        hash,
        Some(len),
        &mut check,
    )?;
    check()?;
    let noop_check = || Ok(());
    let received = index_scanned_with_visitor::<Error>(
        file,
        scanned,
        local,
        &noop_check,
        false,
        |_, _, _| Ok(()),
    )?;
    check()?;
    Ok(StreamIndex {
        hash: received.hash,
        index: received.index,
    })
}

/// Scan Pass 1 from `file`, then run parallel delta-tree resolution and
/// optional fused object visiting (`visit_objects == true`) in one pass.
pub(crate) fn index_received_with_visitor<E>(
    file: File,
    hash: HashKind,
    local: Option<(&Anchor, &super::odb::ObjectDatabase)>,
    check: &(dyn Fn() -> std::io::Result<()> + Sync),
    visit_objects: bool,
    visit: impl Fn(Oid, ObjectKind, &[u8]) -> Result<(), E> + Sync,
) -> Result<ReceivedPack, E>
where
    E: From<Error> + Send,
{
    let len = file.metadata().map_err(Error::from)?.len();
    let scan_file = file.try_clone().map_err(Error::from)?;
    let scanned = scan_pack_reader(
        BufReader::with_capacity(256 * 1024, scan_file),
        hash,
        Some(len),
        check,
    )?;
    index_scanned_with_visitor(file, scanned, local, check, visit_objects, visit)
}

/// Complete Pass 2 (parallel delta-tree resolution, optional fused visiting,
/// thin-pack thickening, and v2 `.idx` construction) from a Pass-1 `ScannedPack`.
pub(crate) fn index_scanned_with_visitor<E>(
    file: File,
    scanned: ScannedPack,
    local: Option<(&Anchor, &super::odb::ObjectDatabase)>,
    check: &(dyn Fn() -> std::io::Result<()> + Sync),
    visit_objects: bool,
    visit: impl Fn(Oid, ObjectKind, &[u8]) -> Result<(), E> + Sync,
) -> Result<ReceivedPack, E>
where
    E: From<Error> + Send,
{
    use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};

    let actual_len = file.metadata().map_err(Error::from)?.len();
    if actual_len != scanned.len {
        return Err(Error::Checksum("received pack").into());
    }
    let ScannedPack {
        rows,
        base_oids,
        ref_deltas,
        digest,
        len,
        end,
        hash,
        base_inflated,
    } = scanned;
    let count = rows.len();
    let inflated_limit = inflated_pack_limit(len);

    // Map base OIDs to physical row index only when REF_DELTA records exist.
    let mut base_map: HashMap<crate::ObjectId, u32> = if ref_deltas.is_empty() {
        HashMap::new()
    } else {
        let mut map = HashMap::with_capacity(base_oids.len());
        for (row_idx, row) in rows.iter().enumerate() {
            if row.tag < TAG_OFS_DELTA {
                let oid = crate::ObjectId::from(base_oids[row.aux as usize]);
                if map.insert(oid, row_idx as u32).is_some() {
                    return Err(Error::Malformed("duplicate object in pack").into());
                }
            }
        }
        map
    };

    const FULL: u32 = u32::MAX;
    let mut children = vec![FULL; count];
    let mut siblings = vec![FULL; count];
    let mut pending_refs: Vec<usize> = Vec::new();
    let mut resolved_flags = if ref_deltas.is_empty() {
        Vec::new()
    } else {
        vec![false; count]
    };

    // Link all OFS_DELTA and base-parented REF_DELTA rows into delta trees.
    // Note: an OFS_DELTA whose ancestor is an unresolved REF_DELTA stays
    // detached from any base root until the REF_DELTA fallback wave resolves it.
    for row_idx in (0..count).rev() {
        let row = rows[row_idx];
        match row.tag {
            TAG_OFS_DELTA => {
                let p = row.aux as usize;
                siblings[row_idx] = std::mem::replace(&mut children[p], row_idx as u32);
            }
            TAG_REF_DELTA => {
                let target = crate::ObjectId::from(ref_deltas[row.aux as usize]);
                if let Some(&p) = base_map.get(&target) {
                    siblings[row_idx] =
                        std::mem::replace(&mut children[p as usize], row_idx as u32);
                } else {
                    pending_refs.push(row_idx);
                }
            }
            _ => {}
        }
    }
    base_map.clear();
    base_map.shrink_to_fit();

    let mut leaf_entries: Vec<(Oid, u64, u32)> = Vec::new();
    let mut work_roots: Vec<u32> = Vec::new();
    // When unresolved REF_DELTA chains or thin-pack external bases are present,
    // defer delta resolution to the bounded iterative cache pass below so
    // chained REF_DELTA bases are never decoded twice across waves.
    let run_parallel_deltas = pending_refs.is_empty();
    for (row_idx, row) in rows.iter().enumerate() {
        if row.tag < TAG_OFS_DELTA {
            let oid = base_oids[row.aux as usize];
            let has_children = run_parallel_deltas && children[row_idx] != FULL;
            if !has_children && (!visit_objects || row.tag == TAG_BLOB) {
                // Already inflated and SHA-verified in Pass 1!
                leaf_entries.push((oid, row.offset, row.crc));
                if !resolved_flags.is_empty() {
                    resolved_flags[row_idx] = true;
                }
                if visit_objects {
                    visit(oid, ObjectKind::Blob, &[])?;
                }
            } else {
                work_roots.push(row_idx as u32);
            }
        }
    }

    let mut pack = Pack::from_verified_file(file, len, end, digest, hash);
    let next = AtomicUsize::new(0);
    let inflated_bytes = AtomicU64::new(base_inflated);
    let failed = AtomicBool::new(false);
    let batch = 32usize;
    let workers = if cfg!(unix) && work_roots.len() >= batch * 2 {
        std::thread::available_parallelism()
            .map_or(1, |n| n.get().min(8).min(work_roots.len().div_ceil(batch)))
    } else {
        1
    };

    struct WorkerOut {
        entries: Vec<(Oid, u64, u32)>,
        resolved_rows: Vec<u32>,
    }

    let track_resolved = !resolved_flags.is_empty();
    let work = || -> Result<WorkerOut, E> {
        let mut reader = pack.concurrent_reader()?;
        let mut decode = DecodeBuffers::default();
        let mut stack: Vec<(Vec<u8>, u8, usize, u32)> = Vec::new();
        let mut out = WorkerOut {
            entries: Vec::new(),
            resolved_rows: Vec::new(),
        };
        loop {
            if failed.load(Ordering::Relaxed) {
                return Ok(out);
            }
            let start = next.fetch_add(batch, Ordering::Relaxed);
            if start >= work_roots.len() {
                break;
            }
            let stop = work_roots.len().min(start + batch);
            for &root_u32 in &work_roots[start..stop] {
                if failed.load(Ordering::Relaxed) {
                    return Ok(out);
                }
                check().map_err(Error::from)?;
                let root = root_u32 as usize;
                let row = rows[root];
                let root_kind = tag_to_kind(row.tag).ok_or(Error::Malformed("pack entry kind"))?;
                let root_oid = base_oids[row.aux as usize];
                let entry = Entry {
                    position: root as u32,
                    offset: row.offset,
                    end: rows.get(root + 1).map(|r| r.offset),
                    crc: Some(row.crc),
                    stream_crc: None,
                    oid: None,
                };
                let (hdr, root_data) = reader.read(entry, &mut decode, None)?;
                if !matches!(hdr, Kind::Object(k) if k == root_kind)
                    || root_data.len() != row.size as usize
                {
                    return Err(Error::Malformed("pack record changed").into());
                }
                out.entries.push((root_oid, row.offset, row.crc));
                if track_resolved {
                    out.resolved_rows.push(root_u32);
                }
                if visit_objects {
                    visit(root_oid, root_kind, &root_data)?;
                }
                let first_child = if run_parallel_deltas {
                    children[root]
                } else {
                    FULL
                };
                if first_child != FULL {
                    stack.clear();
                    stack.push((root_data, 0u8, OBJECT_LIMIT, first_child));
                    while let Some(top) = stack.last_mut() {
                        let child_u32 = top.3;
                        if child_u32 == FULL {
                            stack.pop();
                            continue;
                        }
                        let child = child_u32 as usize;
                        top.3 = siblings[child];
                        let next_depth = top.1 + 1;
                        if next_depth > transfer::MAX_DEPTH {
                            return Err(Error::Limit("pack delta depth").into());
                        }
                        check().map_err(Error::from)?;
                        let child_row = rows[child];
                        let child_entry = Entry {
                            position: child as u32,
                            offset: child_row.offset,
                            end: rows.get(child + 1).map(|r| r.offset),
                            crc: Some(child_row.crc),
                            stream_crc: None,
                            oid: None,
                        };
                        let (_hdr, delta_bytes) = reader.read(child_entry, &mut decode, None)?;
                        let next_instr = top
                            .2
                            .checked_sub(delta_bytes.len())
                            .ok_or(Error::Limit("delta chain instructions"))?;
                        let child_data = apply_delta_bounded(
                            &top.0,
                            &delta_bytes,
                            object_limit_for_kind(root_kind),
                        )?;
                        let added = child_data.len() as u64;
                        let prev = inflated_bytes.fetch_add(added, Ordering::Relaxed);
                        if prev.saturating_add(added) > inflated_limit {
                            return Err(Error::Limit("inflated pack size").into());
                        }
                        let child_oid = super::loose::object_id(hash, root_kind, &child_data)?;
                        out.entries
                            .push((child_oid, child_row.offset, child_row.crc));
                        if track_resolved {
                            out.resolved_rows.push(child_u32);
                        }
                        if visit_objects {
                            visit(child_oid, root_kind, &child_data)?;
                        }
                        let grand = children[child];
                        if grand != FULL {
                            stack.push((child_data, next_depth, next_instr, grand));
                        }
                    }
                }
            }
        }
        Ok(out)
    };

    let worker_outs = std::thread::scope(|scope| {
        let mut handles = Vec::new();
        for _ in 1..workers {
            handles.push(
                std::thread::Builder::new()
                    .spawn_scoped(scope, || {
                        let res = work();
                        if res.is_err() {
                            failed.store(true, Ordering::Relaxed);
                        }
                        (res, super::hotpath_counters())
                    })
                    .map_err(Error::from)?,
            );
        }
        let main_res = work();
        if main_res.is_err() {
            failed.store(true, Ordering::Relaxed);
        }
        let mut results = Vec::with_capacity(workers);
        let mut first_err = None;
        match main_res {
            Ok(out) => results.push(out),
            Err(err) => first_err = Some(err),
        }
        for handle in handles {
            let (res, counters) = handle
                .join()
                .map_err(|_| Error::Malformed("pack reader failed"))?;
            super::add_scan_work(&counters);
            match res {
                Ok(out) => results.push(out),
                Err(err) if first_err.is_none() => first_err = Some(err),
                Err(_) => {}
            }
        }
        match first_err {
            Some(err) => Err(err),
            None => Ok(results),
        }
    })?;

    drop((children, siblings, work_roots));
    let mut all_entries = leaf_entries;
    all_entries.reserve(count.saturating_sub(all_entries.len()));
    for out in worker_outs {
        all_entries.extend(out.entries);
        if track_resolved {
            for r in out.resolved_rows {
                resolved_flags[r as usize] = true;
            }
        }
    }

    // Collect any remaining unresolved rows (chained REF_DELTA, OFS_DELTA
    // descending from an unresolved REF_DELTA, or thin-pack external bases).
    let mut remaining_pending: Vec<usize> = if track_resolved && all_entries.len() < count {
        resolved_flags
            .iter()
            .enumerate()
            .filter_map(|(i, &done)| (!done).then_some(i))
            .collect()
    } else {
        let _ = pending_refs;
        Vec::new()
    };

    let mut digest = digest;
    let mut thickened = false;
    let index = if remaining_pending.is_empty() {
        if all_entries.len() != count {
            return Err(Error::Malformed("cyclic or missing pack delta base").into());
        }
        all_entries.sort_unstable_by_key(|&(oid, _, _)| oid);
        if all_entries.windows(2).any(|w| w[0].0 == w[1].0) {
            return Err(Error::Malformed("duplicate object in pack").into());
        }
        transfer::encode_index_from_sorted(digest, &all_entries, None)?
    } else {
        // Rare path: chained/forward REF_DELTA or thin pack with external bases.
        let mut entries = write::Entries::new();
        for (oid, off, crc) in all_entries {
            if entries.insert(oid, (off, crc)).is_some() {
                return Err(Error::Malformed("duplicate object in pack").into());
            }
        }
        pack.enable_scattered_reads();
        let mut decode = DecodeBuffers::default();
        struct Base {
            row: usize,
            kind: ObjectKind,
            depth: usize,
            instructions_left: usize,
            data: Vec<u8>,
        }
        let mut external = std::collections::BTreeSet::new();
        let mut local = local.map(|(dir, db)| (dir, super::odb::ReadSession::new(db)));
        let mut stalled = false;
        let mut remaining_bytes =
            inflated_limit.saturating_sub(inflated_bytes.load(Ordering::Relaxed));
        const BASE_SLOTS: usize = 512;
        const BASE_BYTES: usize = 8 * 1024 * 1024;
        let mut bases: Vec<Option<Base>> = (0..count.min(BASE_SLOTS)).map(|_| None).collect();
        let mut retained = 0usize;
        let mut order = std::collections::VecDeque::<usize>::new();
        let mut chain = Vec::new();
        for _ in 0..=transfer::MAX_DEPTH {
            if remaining_pending.is_empty() {
                break;
            }
            let before = remaining_pending.len();
            let mut retry = Vec::new();
            'record: for row in remaining_pending {
                check().map_err(Error::from)?;
                chain.clear();
                let mut at = row;
                let (base_kind, depth, mut instructions, mut object) = loop {
                    if let Some(base) = &bases[at % BASE_SLOTS]
                        && base.row == at
                    {
                        break (
                            base.kind,
                            base.depth,
                            base.instructions_left,
                            std::borrow::Cow::Borrowed(base.data.as_slice()),
                        );
                    }
                    chain.push(at);
                    if chain.len() > usize::from(transfer::MAX_DEPTH) + 1 {
                        return Err(Error::Limit("pack delta depth").into());
                    }
                    let r = rows[at];
                    let base_row = match r.tag {
                        TAG_COMMIT | TAG_TREE | TAG_BLOB | TAG_TAG => {
                            let kind =
                                tag_to_kind(r.tag).ok_or(Error::Malformed("pack entry kind"))?;
                            break (kind, 0, OBJECT_LIMIT, std::borrow::Cow::Owned(Vec::new()));
                        }
                        TAG_OFS_DELTA => r.aux as usize,
                        TAG_REF_DELTA => {
                            let id = ref_deltas[r.aux as usize];
                            match entries.get(&id) {
                                Some(&(base_offset, _)) => rows
                                    .binary_search_by_key(&base_offset, |rec| rec.offset)
                                    .map_err(|_| Error::Malformed("delta base offset"))?,
                                None if (stalled || external.contains(&id)) && local.is_some() => {
                                    let Some((_, reader)) = &mut local else {
                                        unreachable!()
                                    };
                                    match reader.read(id) {
                                        Ok(base) => {
                                            super::loose::verify(id, &base)?;
                                            external.insert(id);
                                            break (
                                                base.kind,
                                                0,
                                                OBJECT_LIMIT,
                                                std::borrow::Cow::Owned(base.data),
                                            );
                                        }
                                        Err(Error::MissingObject(_)) => {
                                            retry.push(row);
                                            continue 'record;
                                        }
                                        Err(err) => return Err(err.into()),
                                    }
                                }
                                None => {
                                    retry.push(row);
                                    continue 'record;
                                }
                            }
                        }
                        _ => return Err(Error::Malformed("pack entry kind").into()),
                    };
                    at = base_row;
                    if !resolved_flags[at] {
                        retry.push(row);
                        continue 'record;
                    }
                };
                let depth = depth + chain.len() - usize::from(rows[at].tag < TAG_OFS_DELTA);
                if depth > usize::from(transfer::MAX_DEPTH) {
                    return Err(Error::Limit("pack delta depth").into());
                }
                for &pos in chain.iter().rev() {
                    let frame = &rows[pos];
                    let entry = Entry {
                        position: pos as u32,
                        offset: frame.offset,
                        end: rows.get(pos + 1).map(|next| next.offset),
                        crc: Some(frame.crc),
                        stream_crc: None,
                        oid: None,
                    };
                    let (kind, data) = pack.read(entry, &mut decode, None)?;
                    object = std::borrow::Cow::Owned(if matches!(kind, Kind::Object(_)) {
                        data
                    } else {
                        instructions = instructions
                            .checked_sub(data.len())
                            .ok_or(Error::Limit("delta chain instructions"))?;
                        apply_delta_bounded(&object, &data, object_limit_for_kind(base_kind))?
                    });
                }
                let object = object.into_owned();
                remaining_bytes = remaining_bytes
                    .checked_sub(object.len() as u64)
                    .ok_or(Error::Limit("inflated pack size"))?;
                let id = super::loose::object_id(hash, base_kind, &object)?;
                let frame = rows[row];
                if entries.insert(id, (frame.offset, frame.crc)).is_some() {
                    return Err(Error::Malformed("duplicate object in pack").into());
                }
                resolved_flags[row] = true;
                if visit_objects && external.is_empty() {
                    visit(id, base_kind, &object)?;
                }
                let key = row % BASE_SLOTS;
                if let Some(old) = bases[key].take() {
                    retained -= old.data.capacity();
                }
                if object.capacity() <= 1024 * 1024 {
                    while retained + object.capacity() > BASE_BYTES || order.len() >= BASE_SLOTS {
                        let Some(expired) = order.pop_front() else {
                            break;
                        };
                        if let Some(old) = bases[expired % BASE_SLOTS].take_if(|b| b.row == expired)
                        {
                            retained -= old.data.capacity();
                        }
                    }
                    order.push_back(row);
                    retained += object.capacity();
                    bases[key] = Some(Base {
                        row,
                        kind: base_kind,
                        depth,
                        instructions_left: instructions,
                        data: object,
                    });
                }
            }
            if retry.len() == before {
                if stalled || local.is_none() {
                    return Err(Error::Malformed("cyclic or missing pack delta base").into());
                }
                stalled = true;
            }
            remaining_pending = retry;
        }
        if !remaining_pending.is_empty() {
            return Err(Error::Limit("pack delta resolution").into());
        }
        drop(bases);
        external.retain(|id| !entries.contains_key(id));
        if !external.is_empty() {
            use std::io::{Seek, Write};
            thickened = true;
            let (dir, mut reader) =
                local.ok_or(Error::Malformed("thin pack without destination"))?;
            let total = count + external.len();
            if total > MAX_PACK_OBJECTS {
                return Err(Error::Limit("thickened pack count").into());
            }
            let mut output = dir.create_new(b"thick.lock", 0o600).map_err(Error::from)?;
            let mut sink = PackStream::start(&mut output, hash, total).map_err(Error::from)?;
            pack.file.rewind().map_err(Error::from)?;
            let mut original = super::loose::Checksum::new(hash);
            let mut header = [0; PACK_HEADER as usize];
            pack.file.read_exact(&mut header).map_err(Error::from)?;
            original.update(&header);
            let mut scratch = vec![0u8; STREAM_VERIFY_CHUNK];
            let mut left = end - PACK_HEADER;
            while left > 0 {
                check().map_err(Error::from)?;
                let n = left.min(scratch.len() as u64) as usize;
                pack.file
                    .read_exact(&mut scratch[..n])
                    .map_err(Error::from)?;
                original.update(&scratch[..n]);
                sink.write_all(&scratch[..n]).map_err(Error::from)?;
                left -= n as u64;
            }
            if original.finish()? != digest {
                return Err(Error::Checksum("received pack changed").into());
            }
            let mut offset = end;
            for id in external {
                check().map_err(Error::from)?;
                let base = reader.read(id)?;
                super::loose::verify(id, &base)?;
                remaining_bytes = remaining_bytes
                    .checked_sub(base.data.len() as u64)
                    .ok_or(Error::Limit("inflated pack size"))?;
                let mut record = Vec::new();
                transfer::full_object_header(&mut record, base.kind, base.data.len());
                crate::write::object::compress_at(&mut record, b"", &base.data, 1)
                    .map_err(Error::from)?;
                entries.insert(id, (offset, crc32fast::hash(&record)));
                offset += record.len() as u64;
                if offset + hash.byte_len() as u64 > MAX_STREAM_PACK {
                    return Err(Error::Limit("thickened pack size").into());
                }
                sink.write_all(&record).map_err(Error::from)?;
            }
            digest = sink.finish()?;
            crate::fsx::sync_file(&output, crate::fsx::FsyncComponent::Pack)
                .map_err(Error::from)?;
            drop(output);
            drop(pack);
            dir.replace_worktree(b"thick.lock", b"pack")
                .map_err(Error::from)?;
        }
        transfer::encode_index(digest, &entries)?
    };
    if index.len() > super::odb::PACK_INDEX_LIMIT {
        return Err(Error::Limit("pack index size").into());
    }
    Ok(ReceivedPack {
        hash: digest,
        index,
        thickened,
    })
}

fn read_pack_header(input: &mut impl Read) -> Result<usize, Error> {
    let mut header = [0; PACK_HEADER as usize];
    input.read_exact(&mut header)?;
    if !header.starts_with(b"PACK") {
        return Err(Error::Malformed("pack signature"));
    }
    if word(&header, 4)? != 2 {
        return Err(Error::Unsupported("pack format other than v2"));
    }
    Ok(word(&header, 8)? as usize)
}

/// Zero-copy fast path for `Pack::header` / `Pack::scan_header` directly on a
/// resident window slice. Returns `Ok(None)` only in the rare case where a
/// delta's dynamic Huffman table extends past `prefix`.
fn try_header_from_slice(
    offset: u64,
    hash: HashKind,
    prefix: &[u8],
    stream: &mut Option<Inflate>,
) -> Result<Option<RecordHeader>, Error> {
    let mut input = prefix;
    let (kind, size) = read_header(&mut input, offset, hash)?;
    if input.len() < 8
        || input[0] & 15 != 8
        || input[0] >> 4 > 7
        || input[1] & 32 != 0
        || !u16::from_be_bytes([input[0], input[1]]).is_multiple_of(31)
    {
        return Err(Error::Malformed("pack entry zlib header"));
    }
    if matches!(kind, Kind::Object(_)) {
        return Ok(Some(RecordHeader {
            kind,
            size,
            delta: None,
        }));
    }
    let stream = stream.get_or_insert_with(|| Inflate::new(true, 15));
    stream.reset(true);
    let Some(delta) = delta_sizes_from_slice(stream, size, input)? else {
        return Ok(None);
    };
    Ok(Some(RecordHeader {
        kind,
        size,
        delta: Some(delta),
    }))
}

/// One-shot inflate of up to 20 bytes (the maximum length of two `u64` varints)
/// directly from a contiguous compressed slice, avoiding per-byte `zlib_rs` calls
/// and `BufRead`/`Chain` dispatch on 99.99% of delta records.
fn delta_sizes_from_slice(
    stream: &mut Inflate,
    size: usize,
    input: &[u8],
) -> Result<Option<(u64, u64)>, Error> {
    let cap = size.min(20);
    if cap == 0 {
        return Err(Error::Malformed("truncated delta header"));
    }
    let mut out = [0u8; 20];
    let status = stream
        .decompress(input, &mut out[..cap], InflateFlush::NoFlush)
        .map_err(Error::Inflate)?;
    let produced = stream.total_out() as usize;
    if status == Status::StreamEnd && produced != size {
        return Err(Error::Malformed("pack entry size"));
    }
    let mut pos = 0usize;
    let mut sizes = [0u64; 2];
    for value in &mut sizes {
        let mut shift = 0u32;
        loop {
            if pos >= produced {
                if status == Status::StreamEnd || produced >= size {
                    return Err(Error::Malformed("truncated delta header"));
                }
                return Ok(None);
            }
            let b = out[pos];
            pos += 1;
            *value = codec::append_size_digit(*value, b, shift)?;
            if !codec::varint_continues(b) {
                break;
            }
            shift += 7;
        }
    }
    let [source, target] = sizes;
    super::count_work(|w| w.delta_header_bytes += pos);
    if target > BLOB_OBJECT_LIMIT as u64 {
        return Err(Error::Limit("delta result size"));
    }
    if target != 0 && pos == size {
        return Err(Error::Malformed("missing delta instructions"));
    }
    Ok(Some((source, target)))
}

/// Decode at most two u64 varints. Never allocate according to either size.
fn delta_sizes(
    stream: &mut Inflate,
    size: usize,
    mut input: impl BufRead,
) -> Result<(u64, u64), Error> {
    let mut sizes = [0; 2];
    for value in &mut sizes {
        let mut shift = 0;
        loop {
            // A one-byte output buffer stops exactly at the target varint,
            // even when the entire instruction stream fits in the input.
            if stream.total_out() >= size as u64 {
                return Err(Error::Malformed("truncated delta header"));
            }
            let mut byte = [0];
            let before = stream.total_in();
            let start = stream.total_out();
            let status = stream
                .decompress(input.fill_buf()?, &mut byte, InflateFlush::NoFlush)
                .map_err(Error::Inflate)?;
            let consumed = (stream.total_in() - before) as usize;
            input.consume(consumed);
            if status == Status::StreamEnd && stream.total_out() != size as u64 {
                return Err(Error::Malformed("pack entry size"));
            }
            if stream.total_out() == start {
                if consumed == 0 || status == Status::StreamEnd {
                    return Err(Error::Malformed("truncated delta header"));
                }
                continue;
            }
            *value = codec::append_size_digit(*value, byte[0], shift)?;
            if !codec::varint_continues(byte[0]) {
                break;
            }
            shift += 7;
        }
    }
    let [source, target] = sizes;
    super::count_work(|w| w.delta_header_bytes += stream.total_out() as usize);
    if target > BLOB_OBJECT_LIMIT as u64 {
        return Err(Error::Limit("delta result size"));
    }
    if target != 0 && stream.total_out() == size as u64 {
        return Err(Error::Malformed("missing delta instructions"));
    }
    Ok((source, target))
}

pub(super) fn read_header(
    input: &mut impl Read,
    offset: u64,
    hash: HashKind,
) -> Result<(Kind, usize), Error> {
    let first = byte(input)?;
    let size = integer(
        input,
        codec::varint_continues(first),
        u64::from(codec::size_nibble(first)),
        4,
    )?;
    let kind = match codec::entry_type(first) {
        1 => Kind::Object(ObjectKind::Commit),
        2 => Kind::Object(ObjectKind::Tree),
        3 => Kind::Object(ObjectKind::Blob),
        4 => Kind::Object(ObjectKind::Tag),
        6 => {
            let mut next = byte(input)?;
            let mut distance = u64::from(codec::varint_digit(next));
            while codec::varint_continues(next) {
                next = byte(input)?;
                distance = codec::append_offset_digit(distance, next)?;
            }
            let base = codec::delta_base(offset, distance)?;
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
    let max_size = match kind {
        Kind::Object(obj_kind) => object_limit_for_kind(obj_kind),
        Kind::Offset(_) | Kind::Reference(_) => OBJECT_LIMIT,
    };
    if size > max_size as u64 {
        return Err(Error::Limit("pack entry size"));
    }
    Ok((kind, size as usize))
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Kind {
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
        value = codec::append_size_digit(value, next, shift)?;
        shift += 7;
        more = codec::varint_continues(next);
    }
    Ok(value)
}

#[cfg(test)]
pub(crate) fn apply_delta(base: &[u8], delta: &[u8]) -> Result<Vec<u8>, Error> {
    apply_delta_bounded(base, delta, OBJECT_LIMIT)
}

fn blob_hash(oid: Oid, size: usize) -> Result<super::loose::Checksum, Error> {
    let mut hash = super::loose::Checksum::new(oid.kind());
    hash.update(
        &rgit_kernel::oid::ObjectHeader {
            kind: ObjectKind::Blob,
            size,
        }
        .encode()?,
    );
    Ok(hash)
}

pub(super) fn stream_blob_delta(
    oid: Oid,
    base: &[u8],
    mut delta: &[u8],
    out: &mut dyn std::io::Write,
) -> Result<(), Error> {
    let target = delta_target(base, &mut delta, BLOB_OBJECT_LIMIT)?;
    let mut hash = blob_hash(oid, target)?;
    walk_delta(base, delta, target, |slice| {
        hash.update(slice);
        out.write_all(slice)?;
        Ok(())
    })?;
    if hash.finish()? != oid {
        return Err(Error::HashMismatch(oid));
    }
    super::count_work(|w| w.streamed_blob_bytes = w.streamed_blob_bytes.saturating_add(target));
    Ok(())
}

pub(crate) fn apply_delta_bounded(
    base: &[u8],
    delta: &[u8],
    limit: usize,
) -> Result<Vec<u8>, Error> {
    let mut result = Vec::new();
    apply_delta_bounded_into(base, delta, limit, &mut result)?;
    Ok(result)
}

pub(crate) fn apply_delta_bounded_into(
    base: &[u8],
    mut delta: &[u8],
    limit: usize,
    result: &mut Vec<u8>,
) -> Result<(), Error> {
    result.clear();
    let target = delta_target(base, &mut delta, limit)?;
    // Avoid a sequence of large reallocations for a single delta. Walk
    // its instructions before allocating so a bogus length alone cannot
    // reserve a large output. Small results grow only as bytes are proved.
    if target > 128 * 1024 {
        walk_delta(base, delta, target, |_| Ok(()))?;
        result
            .try_reserve_exact(target)
            .map_err(|_| Error::Limit("delta allocation"))?;
    }
    walk_delta(base, delta, target, |data| {
        result
            .try_reserve(data.len())
            .map_err(|_| Error::Limit("delta allocation"))?;
        result.extend_from_slice(data);
        Ok(())
    })?;
    Ok(())
}

fn delta_target(base: &[u8], delta: &mut &[u8], limit: usize) -> Result<usize, Error> {
    let source = integer(delta, true, 0, 0)?;
    let target = integer(delta, true, 0, 0)?;
    if source != base.len() as u64 {
        return Err(Error::Malformed("delta base size"));
    }
    if target > limit as u64 {
        return Err(Error::Limit("delta result size"));
    }
    Ok(target as usize)
}

fn walk_delta(
    base: &[u8],
    mut delta: &[u8],
    target: usize,
    mut emit: impl FnMut(&[u8]) -> Result<(), Error>,
) -> Result<(), Error> {
    let mut left = target;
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
        left = left
            .checked_sub(data.len())
            .ok_or(Error::Malformed("delta result length"))?;
        emit(data)?;
    }
    if left != 0 {
        return Err(Error::Malformed("delta result length"));
    }
    Ok(())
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reuse_pages_require_exact_record_starts_across_gaps() -> Result<(), Error> {
        let offsets = [12, 4080, 4096, 4110, 16384, 16396];
        let entries = offsets
            .iter()
            .enumerate()
            .map(|(i, &offset)| (Oid::Sha1([100 - i as u8; 20]), (offset, i as u32)))
            .collect();
        let raw = transfer::encode_index(Oid::Sha1([0; 20]), &entries)?;
        let order = [5, 4, 3, 2, 1, 0];
        let index = Index::parse_ordered(HashKind::Sha1, raw.clone(), Some(&order))?;
        for invalid in [[5, 4, 4, 2, 1, 0], [5, 3, 4, 2, 1, 0], [5, 4, 3, 2, 1, 6]] {
            assert!(Index::parse_ordered(HashKind::Sha1, raw.clone(), Some(&invalid)).is_err());
        }
        let positions = PackPositions::new(&index);
        for offset in 0..=20480 {
            let found = positions.at(&index, offset);
            let expected = offsets.iter().position(|&start| start == offset);
            assert_eq!(
                found.ok().map(|entry| entry.position as usize),
                expected,
                "{offset}"
            );
        }
        Ok(())
    }

    #[test]
    fn verify_packed_delta_rejects_corrupt_copies_and_literals() -> Result<(), Error> {
        for hash in [HashKind::Sha1, HashKind::Sha256] {
            let id = crate::store::loose::object_id(hash, ObjectKind::Blob, b"bXYe!ab")?;
            let delta = [6, 7, 0x91, 1, 4, 1, b'!', 0x90, 2];
            let mut output = Vec::new();
            stream_blob_delta(id, b"abXYef", &delta, &mut output)?;
            assert_eq!(output, b"bXYe!ab");
            assert!(matches!(
                stream_blob_delta(id, b"abXYdf", &delta, &mut std::io::sink()),
                Err(Error::HashMismatch(_))
            ));
            for bad in [
                vec![6, 1, 0],
                vec![6, 1, 0x91, 6, 1],
                vec![6, 1, 0x91, 255, 1],
                vec![6, 3, 3, b'a'],
                vec![7, 0],
                vec![6, 0, 1, b'a'],
            ] {
                assert!(matches!(
                    stream_blob_delta(id, b"abXYef", &bad, &mut std::io::sink()),
                    Err(Error::Malformed(_))
                ));
            }
        }
        Ok(())
    }

    #[test]
    fn multi_million_index_layout_checks_count_and_wide_offsets() -> Result<(), Error> {
        for hash in [HashKind::Sha1, HashKind::Sha256] {
            for count in [2_500_000usize, 10_000_000, MAX_PACK_OBJECTS] {
                let mut header = [0; 8 + FANOUT_SIZE];
                header[..8].copy_from_slice(b"\xfftOc\0\0\0\x02");
                header[8 + 252 * 4..8 + 253 * 4].copy_from_slice(&1u32.to_be_bytes());
                for word in header[8 + 253 * 4..].as_chunks_mut::<4>().0 {
                    word.copy_from_slice(&(count as u32).to_be_bytes());
                }
                let min = 1032 + (count + 2) * hash.byte_len() + 8 * count;
                assert!(min > 64 * 1024 * 1024);
                for wide in [0, count / 2, count] {
                    let bytes = min + 8 * wide;
                    assert!(bytes <= super::super::odb::PACK_INDEX_LIMIT);
                    assert_eq!(index_size(hash, count, wide)?, bytes);
                    assert_eq!(index_layout(&header, hash, bytes as u64)?, (count, wide));
                }
                for invalid in [min - 1, min + 1, min + count * 8 + 8] {
                    assert!(index_layout(&header, hash, invalid as u64).is_err());
                }
                header[8 + 255 * 4..].copy_from_slice(&u32::MAX.to_be_bytes());
                assert!(matches!(
                    index_layout(&header, hash, min as u64),
                    Err(Error::Limit(_))
                ));
            }
            assert!(index_size(hash, MAX_PACK_OBJECTS + 1, 0).is_err());
        }
        Ok(())
    }

    #[test]
    fn checked_indexes_reject_reordered_or_duplicate_oids() -> Result<(), Error> {
        for hash in [HashKind::Sha1, HashKind::Sha256] {
            let width = hash.byte_len();
            let first = Oid::from_bytes(hash, &[0x80; 32][..width])?;
            let mut bytes = [0x80; 32];
            bytes[width - 1] += 1;
            let next = Oid::from_bytes(hash, &bytes[..width])?;
            let entries = write::Entries::from([(first, (12, 0)), (next, (22, 0))]);
            let original = transfer::encode_index(first, &entries)?;
            for duplicate in [false, true] {
                let mut raw = original.clone();
                let start = 8 + FANOUT_SIZE;
                raw[start + width - 1] = if duplicate { 0x81 } else { 0x82 };
                let split = raw.len() - width;
                let digest = checksum(hash, &raw[..split])?;
                raw[split..].copy_from_slice(digest.as_bytes());
                assert!(matches!(
                    Index::parse(hash, raw),
                    Err(Error::Malformed("object index OID ordering"))
                ));
            }
        }
        Ok(())
    }

    #[test]
    fn large_indexed_records_check_exact_output_and_zlib_end() -> Result<(), crate::Error> {
        let data = vec![b'x'; 3 * 1024 * 1024];
        let mut decode = DecodeBuffers::default();
        crate::write::object::compress_at(&mut decode.compressed, &[], &data, 1)?;
        assert_eq!(decode.inflate(0, data.len())?, data);
        assert!(decode.inflate(0, data.len() - 1).is_err());
        assert!(decode.inflate(0, data.len() + 1).is_err());
        decode.compressed.push(0);
        assert!(decode.inflate(0, data.len()).is_err());
        decode.compressed.truncate(decode.compressed.len() - 2);
        assert!(decode.inflate(0, data.len()).is_err());
        Ok(())
    }

    #[test]
    fn reused_indexed_decoder_checks_size_and_stream_end() -> Result<(), Error> {
        // zlib-compressed independently of the pack encoder.
        let compressed = [
            120, 156, 43, 206, 77, 204, 201, 81, 40, 72, 76, 206, 78, 77, 81, 72, 202, 201, 79, 2,
            0, 58, 75, 6, 97,
        ];
        let content = b"small packed blob";
        let mut decode = DecodeBuffers {
            compressed: compressed.to_vec(),
            ..DecodeBuffers::default()
        };
        assert_eq!(decode.inflate(0, content.len())?, content);
        assert!(matches!(
            decode.inflate(0, content.len() - 1),
            Err(Error::Limit(_))
        ));
        assert!(matches!(
            decode.inflate(0, content.len() + 1),
            Err(Error::Malformed("pack entry size"))
        ));
        decode.compressed.push(0);
        assert!(matches!(
            decode.inflate(0, content.len()),
            Err(Error::Malformed("trailing zlib data"))
        ));
        decode.compressed.truncate(compressed.len() - 1);
        assert!(matches!(
            decode.inflate(0, content.len()),
            Err(Error::Malformed("truncated zlib stream"))
        ));
        decode.compressed = compressed.to_vec();
        assert_eq!(decode.inflate(0, content.len())?, content);
        Ok(())
    }

    #[test]
    fn indexed_incremental_pack_bounds_scattered_reads() -> Result<(), Error> {
        for mib in [9, 32, 64] {
            let len = mib * 1024 * 1024;
            let mut file = tempfile::tempfile()?;
            file.set_len(len)?;
            let mut cache = PackWindowCache::indexed(len);
            for i in 0..8 {
                cache.slice_at(&mut file, i * 1024 * 1024)?;
            }
            assert_eq!(cache.windows.len(), 8);
            assert_eq!(
                cache.windows.iter().map(|w| w.data.len()).sum::<usize>(),
                8 * 32768
            );
        }
        Ok(())
    }

    #[test]
    fn sliding_window_cache_enforces_lru_cap_and_cross_window_reads() -> Result<(), Error> {
        use std::io::Write;
        let data: Vec<u8> = (0..2048u32)
            .map(|i| ((i.wrapping_mul(31) ^ (i >> 3)) & 0xff) as u8)
            .collect();
        let mut file = tempfile::tempfile()?;
        file.write_all(&data)?;

        // 256-byte aligned windows, max 2 resident windows, force multi-window mode.
        let mut cache = PackWindowCache::with_config(data.len() as u64, 256, 2, 0);
        super::super::odb::reset_odb_perf_counters();

        // Single-window slice at offset 100..200 (window 0).
        let s0 = cache
            .single_window_range(&mut file, 100, 100)?
            .ok_or(Error::Malformed("expected single window"))?;
        assert_eq!(s0, &data[100..200]);
        assert_eq!(cache.windows.len(), 1);

        // Cross-window range 200..400 spans windows 0 and 1 -> single_window_range returns None.
        assert!(cache.single_window_range(&mut file, 200, 200)?.is_none());
        let mut cross = vec![0u8; 200];
        cache.read_exact_into(&mut file, 200, &mut cross)?;
        assert_eq!(cross, data[200..400]);
        assert_eq!(cache.windows.len(), 2);

        // Touch window 0 so window 1 becomes LRU, then load window 4 (offset 1024).
        let s0_again = cache
            .single_window_range(&mut file, 10, 20)?
            .ok_or(Error::Malformed("expected single window"))?;
        assert_eq!(s0_again, &data[10..30]);
        let s4 = cache
            .single_window_range(&mut file, 1024, 64)?
            .ok_or(Error::Malformed("expected single window"))?;
        assert_eq!(s4, &data[1024..1088]);

        // Cap strictly enforced at 2 windows; window 0 was retained and window 1 evicted.
        assert_eq!(cache.windows.len(), 2);
        let offsets: Vec<u64> = cache.windows.iter().map(|w| w.offset).collect();
        assert!(offsets.contains(&0));
        assert!(offsets.contains(&1024));
        assert!(!offsets.contains(&256));

        let counters = super::super::odb::odb_perf_counters();
        assert_eq!(counters.pack_window_fills, 3);
        assert!(counters.pack_window_hits >= 2);
        Ok(())
    }
}

#[cfg(test)]
std::thread_local! {
    pub(super) static OFFSET_SEARCHES: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    static RECORD_READS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    static OID_PROBES: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    static FULL_SCANS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    pub(super) static VERIFY_STREAM_CALLS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    pub(super) static VERIFY_STREAM_MAX_SCRATCH: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    pub(super) static VERIFY_STREAM_BYTES: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

#[cfg(test)]
pub(crate) fn chain_pack(count: u8) -> Result<Vec<u8>, Error> {
    chain_pack_order(count, 0..count)
}

#[cfg(test)]
fn chain_pack_order(count: u8, order: impl Iterator<Item = u8>) -> Result<Vec<u8>, Error> {
    use std::io::Write;
    let mut bytes = Vec::new();
    let hash = HashKind::Sha1;
    let mut out = PackStream::start(&mut bytes, hash, count.into())?;
    // Two independent REF_DELTA chains of unique one-byte blobs.
    for i in order {
        let mut record = Vec::new();
        if i % (count / 2) == 0 {
            transfer::full_object_header(&mut record, ObjectKind::Blob, 1);
            crate::write::object::compress_at(&mut record, &[], &[i], 1)?;
        } else {
            transfer::object_header(&mut record, 7, 4);
            record.extend_from_slice(
                super::loose::object_id(hash, ObjectKind::Blob, &[i - 1])?.as_bytes(),
            );
            crate::write::object::compress_at(&mut record, &[], &[1, 1, 1, i], 1)?;
        }
        out.write_all(&record)?;
    }
    out.finish()?;
    Ok(bytes)
}

#[test]
fn received_interleaved_chains_decode_each_record_once() -> Result<(), Error> {
    use std::io::{Seek, Write};
    for n in [10, 50, 100] {
        let mut file = tempfile::tempfile()?;
        let order = (0..n / 2).flat_map(|i| [i, i + n / 2]);
        let raw = chain_pack_order(n, order)?;
        file.write_all(&raw)?;
        file.rewind()?;
        RECORD_READS.set(0);
        let result = index_stream(file, HashKind::Sha1, || Ok(()))?;
        assert_eq!(RECORD_READS.get(), usize::from(n));
        let oracle = transfer::index_live_pack(
            raw.as_slice(),
            raw.len() as u64,
            true,
            HashKind::Sha1,
            || Ok(()),
            |_| Ok(None),
        )?;
        assert_eq!(result.index, oracle.index);
    }
    Ok(())
}

#[test]
fn scaling_delta_replays() -> Result<(), Error> {
    use std::io::{Seek, Write};
    let work = |n| -> Result<usize, Error> {
        let raw = chain_pack(n)?;
        let mut file = tempfile::tempfile()?;
        file.write_all(&raw)?;
        file.rewind()?;
        RECORD_READS.set(0);
        let indexed = index_stream(file, HashKind::Sha1, || Ok(()))?;
        let reads = RECORD_READS.get();
        let live = transfer::index_live_pack(
            raw.as_slice(),
            raw.len() as u64,
            true,
            HashKind::Sha1,
            || Ok(()),
            |_| Ok(None),
        )?;
        assert_eq!(indexed.index, live.index);
        let tmp = tempfile::tempdir()?;
        std::fs::write(tmp.path().join("test.pack"), raw)?;
        let dir = Anchor::open(tmp.path(), crate::fsx::Root::CommonDir)?;
        let idx = Index::parse(HashKind::Sha1, live.index)?;
        let mut pack = Pack::open(&dir, b"test.pack", HashKind::Sha1, Some(&idx))?;
        FULL_SCANS.set(0);
        for _ in 0..n {
            pack.verify()?;
        }
        assert_eq!(FULL_SCANS.get(), 1);
        Ok(reads)
    };
    crate::tenfold_budget("delta record reads", work(10)?, work(100)?, 12);
    // Chaining cache hits must not reset the depth limit.
    let mut file = tempfile::tempfile()?;
    file.write_all(&chain_pack(2 * (transfer::MAX_DEPTH + 2))?)?;
    file.rewind()?;
    assert!(matches!(
        index_stream(file, HashKind::Sha1, || Ok(())),
        Err(Error::Limit("pack delta depth"))
    ));
    Ok(())
}

#[test]
fn scaling_crowded_pack_fanout() -> Result<(), Error> {
    use std::collections::BTreeMap;
    let work = |n: u64| -> Result<[usize; 2], Error> {
        let hash = HashKind::Sha1;
        let mut entries = write::Entries::new();
        for row in 0..n {
            let mut bytes = [0; 20];
            bytes[12..].copy_from_slice(&row.to_be_bytes());
            entries.insert(Oid::from_bytes(hash, &bytes)?, (12 + row * 10, 0));
        }
        let digest = Oid::from_bytes(hash, &[7; 20])?;
        assert!(matches!(
            find_oid(&[], &[], digest),
            Err(Error::Malformed(_))
        ));
        let idx = Index::parse(hash, transfer::encode_index(digest, &entries)?)?;
        let name = format!("pack-{}.idx", crate::ObjectId::from(digest)).into_bytes();
        let rows = entries
            .iter()
            .map(|(&id, &(offset, _))| (id, offset))
            .collect();
        let raw = super::midx::encode_v2(hash, &BTreeMap::from([(name, rows)]))?;
        let midx = super::midx::Midx::parse(hash, raw, 1)?;
        OID_PROBES.set(0);
        for (&id, &(offset, _)) in &entries {
            assert_eq!(midx.find(id)?, Some((0, offset)));
        }
        let midx_work = OID_PROBES.replace(0);
        for (&id, &(offset, _)) in &entries {
            assert_eq!(idx.find(id)?.map(|e| e.offset), Some(offset));
        }
        Ok([midx_work, OID_PROBES.get()])
    };
    let small = work(100)?;
    let large = work(1000)?;
    for i in 0..2 {
        crate::tenfold_budget(["MIDX", "idx"][i], small[i], large[i], 18);
    }
    Ok(())
}

#[test]
fn shared_pack_windows_never_overshoots_budget() {
    for budget in [
        0,
        SCATTERED_WINDOW_SIZE / 2,
        SCATTERED_WINDOW_SIZE,
        512 * 1024,
        2 * 1024 * 1024,
        128 * 1024 * 1024,
    ] {
        let pool = SharedPackWindows::new(budget);
        let expected = budget / SCATTERED_WINDOW_SIZE;
        assert_eq!(pool.total_capacity_windows(), expected, "budget={budget}");
        assert!(
            pool.total_capacity_windows() * SCATTERED_WINDOW_SIZE <= budget,
            "pool exceeded budget {budget}"
        );
        // Inserting across all 32 shard offsets must never panic even when some shards have 0 cap.
        for s in 0..SHARED_POOL_SHARDS {
            let off = (s as u64) * (SCATTERED_WINDOW_SIZE as u64);
            pool.insert(off, Arc::new(vec![s as u8; 16]));
            if expected > 0 && s < expected {
                assert!(pool.get(off).is_some(), "expected hit on shard {s}");
            }
        }
    }
}

#[test]
fn pack_bloat_report_threshold_and_bucket_boundaries() {
    // Size buckets are monotonically non-decreasing across [0 .. 1 TiB].
    let mut prev = 0usize;
    for shift in 10..36u32 {
        for frac in 0..4u64 {
            let sz = (1u64 << shift) + ((1u64 << shift) * frac / 4);
            let b = full_blob_size_bucket(sz);
            assert!(b < FULL_BLOB_BUCKETS);
            assert!(b >= prev, "bucket decreased at sz={sz}: {b} < {prev}");
            prev = b;
        }
    }
    // Same-file edits within ~10% share the same size bucket.
    assert_eq!(
        full_blob_size_bucket(500 * 1024),
        full_blob_size_bucket(508 * 1024)
    );

    // Default 16 MiB threshold (abs 64 MiB):
    let min16 = 16 * 1024 * 1024;
    let healthy_large = PackBloatReport {
        scanned_packs: 1,
        eligible_pack_bytes: 200 * 1024 * 1024,
        bloated_delta_bytes: 5 * 1024 * 1024,
        ..Default::default()
    };
    assert!(!healthy_large.should_promote(min16));

    // >= 10% when eligible >= 16 MiB promotes:
    let bloated_ratio = PackBloatReport {
        scanned_packs: 1,
        eligible_pack_bytes: 20 * 1024 * 1024,
        bloated_delta_bytes: 2 * 1024 * 1024,
        ..Default::default()
    };
    assert!(bloated_ratio.should_promote(min16));

    // Below 16 MiB floor does not promote even at 50% bloat under default threshold:
    let tiny_repo = PackBloatReport {
        scanned_packs: 1,
        eligible_pack_bytes: 4 * 1024 * 1024,
        bloated_delta_bytes: 2 * 1024 * 1024,
        ..Default::default()
    };
    assert!(!tiny_repo.should_promote(min16));
    assert!(tiny_repo.should_promote(0));

    // >= 64 MiB absolute promotes even inside a huge 2 GiB pack (< 10%):
    let huge_pack_abs_bloat = PackBloatReport {
        scanned_packs: 1,
        eligible_pack_bytes: 2 * 1024 * 1024 * 1024,
        bloated_delta_bytes: 64 * 1024 * 1024,
        ..Default::default()
    };
    assert!(huge_pack_abs_bloat.should_promote(min16));

    // Delta record predicate boundaries:
    assert!(!is_bloated_delta_record(31 * 1024, 512 * 1024));
    assert!(is_bloated_delta_record(32 * 1024, 128 * 1024));
    assert!(is_bloated_delta_record(32 * 1024, 60 * 1024));
    assert!(!is_bloated_delta_record(32 * 1024, 64 * 1024));
    assert!(!is_bloated_delta_record(40 * 1024, 100 * 1024));

    // Single-commit single-pack repo never counts unique full blobs as bloat:
    let mut buckets = [(0u64, 0u64, 0u64); FULL_BLOB_BUCKETS];
    buckets[full_blob_size_bucket(2 * 1024 * 1024)] = (50, 50 * 400 * 1024, 400 * 1024);
    let mut single_commit = PackBloatReport {
        scanned_packs: 1,
        commit_count: 1,
        eligible_pack_bytes: 20 * 1024 * 1024,
        ..Default::default()
    };
    finalize_full_blob_buckets(&buckets, &mut single_commit);
    assert_eq!(single_commit.bloated_full_blob_bytes, 0);
    assert!(!single_commit.should_promote(min16));

    // Two unrelated orphan full blobs in the same bucket do not count as bloat (`count < 3`):
    let mut pair_buckets = [(0u64, 0u64, 0u64); FULL_BLOB_BUCKETS];
    pair_buckets[full_blob_size_bucket(2 * 1024 * 1024)] = (2, 2 * 400 * 1024, 400 * 1024);
    let mut pair_multi = PackBloatReport {
        scanned_packs: 1,
        commit_count: 10,
        eligible_pack_bytes: 1024 * 1024,
        ..Default::default()
    };
    finalize_full_blob_buckets(&pair_buckets, &mut pair_multi);
    assert_eq!(pair_multi.bloated_full_blob_bytes, 0);
    assert!(!pair_multi.should_promote(0));

    let mut multi_commit = PackBloatReport {
        scanned_packs: 1,
        commit_count: 50,
        eligible_pack_bytes: 20 * 1024 * 1024,
        ..Default::default()
    };
    finalize_full_blob_buckets(&buckets, &mut multi_commit);
    assert_eq!(multi_commit.bloated_full_blob_bytes, 49 * 400 * 1024);
    assert!(multi_commit.should_promote(min16));
}

#[cfg(test)]
mod oversized_and_streaming_tests {
    use super::*;
    use crate::fsx::Anchor;
    use crate::store::loose::{self, Checksum};
    use crate::store::odb::{ObjectDatabase, ReadSession};
    use std::io::{Seek as _, Write as _};

    /// Stream-compress `total_len` copies of `fill` in 64 KiB chunks so even
    /// 65 MiB / 256 MiB+1 test payloads take milliseconds and O(1) memory.
    fn stream_compress_repeating(
        hash: HashKind,
        kind: ObjectKind,
        fill: u8,
        total_len: usize,
    ) -> Result<(Vec<u8>, Oid), Error> {
        let mut deflater = zlib_rs::Deflate::new(1, true, 15);
        let mut comp = Vec::with_capacity(64 * 1024);
        let mut out_chunk = [0u8; 64 * 1024];
        let in_chunk = [fill; 64 * 1024];
        let mut checksum = Checksum::new(hash);
        let header = rgit_kernel::oid::ObjectHeader {
            kind,
            size: total_len,
        }
        .encode()?;
        checksum.update(&header);

        let mut remaining = total_len;
        while remaining > 0 {
            let n = remaining.min(in_chunk.len());
            let mut slice = &in_chunk[..n];
            checksum.update(slice);
            while !slice.is_empty() {
                let before_in = deflater.total_in();
                let before_out = deflater.total_out();
                let _ = deflater.compress(slice, &mut out_chunk, zlib_rs::DeflateFlush::NoFlush);
                let consumed = (deflater.total_in() - before_in) as usize;
                let produced = (deflater.total_out() - before_out) as usize;
                comp.extend_from_slice(&out_chunk[..produced]);
                slice = &slice[consumed..];
            }
            remaining -= n;
        }
        loop {
            let before_out = deflater.total_out();
            let status = deflater.compress(&[], &mut out_chunk, zlib_rs::DeflateFlush::Finish);
            let produced = (deflater.total_out() - before_out) as usize;
            comp.extend_from_slice(&out_chunk[..produced]);
            if matches!(status, Ok(zlib_rs::Status::StreamEnd)) {
                break;
            }
        }
        Ok((comp, checksum.finish()?))
    }

    fn write_loose_streaming(
        objects_dir: &std::path::Path,
        hash: HashKind,
        kind: ObjectKind,
        declared_size: usize,
        fill: u8,
        actual_payload_len: usize,
    ) -> Result<Oid, Error> {
        let header = rgit_kernel::oid::ObjectHeader {
            kind,
            size: declared_size,
        }
        .encode()?;
        let mut deflater = zlib_rs::Deflate::new(1, true, 15);
        let mut comp = Vec::with_capacity(64 * 1024);
        let mut out_chunk = [0u8; 64 * 1024];
        let in_chunk = [fill; 64 * 1024];
        let mut checksum = Checksum::new(hash);

        let mut feed = |mut slice: &[u8]| {
            checksum.update(slice);
            while !slice.is_empty() {
                let before_in = deflater.total_in();
                let before_out = deflater.total_out();
                let _ = deflater.compress(slice, &mut out_chunk, zlib_rs::DeflateFlush::NoFlush);
                let consumed = (deflater.total_in() - before_in) as usize;
                let produced = (deflater.total_out() - before_out) as usize;
                comp.extend_from_slice(&out_chunk[..produced]);
                slice = &slice[consumed..];
            }
        };
        feed(&header);
        let mut remaining = actual_payload_len;
        while remaining > 0 {
            let n = remaining.min(in_chunk.len());
            feed(&in_chunk[..n]);
            remaining -= n;
        }
        loop {
            let before_out = deflater.total_out();
            let status = deflater.compress(&[], &mut out_chunk, zlib_rs::DeflateFlush::Finish);
            let produced = (deflater.total_out() - before_out) as usize;
            comp.extend_from_slice(&out_chunk[..produced]);
            if matches!(status, Ok(zlib_rs::Status::StreamEnd)) {
                break;
            }
        }
        let oid = checksum.finish()?;
        let hex = String::from_utf8(oid.to_hex()?).map_err(|_| Error::Malformed("hex"))?;
        let dir = objects_dir.join(&hex[..2]);
        std::fs::create_dir_all(&dir)?;
        std::fs::write(dir.join(&hex[2..]), &comp)?;
        Ok(oid)
    }

    fn build_single_record_pack(
        hash: HashKind,
        type_code: u8,
        declared_size: usize,
        compressed_payload: &[u8],
    ) -> Result<Vec<u8>, Error> {
        let mut pack = Vec::with_capacity(64 + compressed_payload.len());
        pack.extend_from_slice(b"PACK");
        pack.extend_from_slice(&2u32.to_be_bytes());
        pack.extend_from_slice(&1u32.to_be_bytes());
        transfer::object_header(&mut pack, type_code, declared_size);
        pack.extend_from_slice(compressed_payload);
        let trailer = loose::checksum(hash, pack.as_slice())?;
        pack.extend_from_slice(trailer.as_bytes());
        Ok(pack)
    }

    #[test]
    fn kind_aware_limits_accept_oversized_blob_and_reject_oversized_metadata_and_256m_blob()
    -> Result<(), Box<dyn std::error::Error>> {
        let blob_65m = OBJECT_LIMIT + 1024 * 1024; // 65 MiB (> 64 MiB OBJECT_LIMIT)
        let meta_over = OBJECT_LIMIT + 1; // 64 MiB + 1
        let blob_over = BLOB_OBJECT_LIMIT + 1; // 256 MiB + 1

        for hash in [HashKind::Sha1, HashKind::Sha256] {
            let dir = tempfile::tempdir()?;
            let objects_dir = dir.path().join("objects");
            std::fs::create_dir_all(objects_dir.join("pack"))?;
            let objects = Anchor::open(&objects_dir, crate::fsx::Root::GitDir)?;
            let common = Anchor::open(dir.path(), crate::fsx::Root::GitDir)?;

            // 1. Valid 65 MiB blob accepted across loose read/stream/inspect AND pack ingest/read/verify.
            let loose_blob_oid = write_loose_streaming(
                &objects_dir,
                hash,
                ObjectKind::Blob,
                blob_65m,
                b'A',
                blob_65m,
            )?;
            let read_back = loose::read(&objects, loose_blob_oid)?
                .ok_or(Error::MissingObject(loose_blob_oid))?;
            assert_eq!(read_back.kind, ObjectKind::Blob);
            assert_eq!(read_back.data.len(), blob_65m);
            drop(read_back);

            struct SinkCount(usize);
            impl std::io::Write for SinkCount {
                fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
                    self.0 += buf.len();
                    Ok(buf.len())
                }
                fn flush(&mut self) -> std::io::Result<()> {
                    Ok(())
                }
            }
            let mut sink = SinkCount(0);
            assert!(loose::stream_blob(&objects, loose_blob_oid, &mut sink)?);
            assert_eq!(sink.0, blob_65m);

            let hex = String::from_utf8(loose_blob_oid.to_hex().map_err(Error::from)?)?;
            let rel_path = format!("{}/{}", &hex[..2], &hex[2..]);
            let inspected = loose::inspect(&objects, rel_path.as_bytes(), loose_blob_oid)?;
            assert_eq!(inspected.kind, ObjectKind::Blob);
            assert!(inspected.data.is_empty());

            // Caller-supplied tighter bound still caps even blobs.
            let db = ObjectDatabase::open(&common, hash)?;
            let mut tight = ReadSession::bounded(&db, 1024);
            assert!(matches!(tight.read(loose_blob_oid), Err(Error::Limit(_))));

            // Pack-level 65 MiB blob: read_header, verify_object_id_streaming (<= 64 KiB scratch),
            // index_received, ReadSession::read, and pack_inventory_verified(true).
            let (blob_65m_zlib, blob_65m_oid) =
                stream_compress_repeating(hash, ObjectKind::Blob, b'B', blob_65m)?;
            let mut hdr_bytes = Vec::new();
            transfer::full_object_header(&mut hdr_bytes, ObjectKind::Blob, blob_65m);
            let (parsed_kind, parsed_size) = read_header(&mut hdr_bytes.as_slice(), 12, hash)?;
            assert!(matches!(parsed_kind, Kind::Object(ObjectKind::Blob)));
            assert_eq!(parsed_size, blob_65m);

            VERIFY_STREAM_CALLS.set(0);
            VERIFY_STREAM_MAX_SCRATCH.set(0);
            VERIFY_STREAM_BYTES.set(0);
            let mut stream = Inflate::new(true, 15);
            let mut scratch = vec![0u8; STREAM_VERIFY_CHUNK];
            let mut comp_seen = 0usize;
            verify_object_id_streaming(
                &mut blob_65m_zlib.as_slice(),
                blob_65m_oid,
                ObjectKind::Blob,
                blob_65m,
                &mut stream,
                &mut scratch,
                |chunk| {
                    comp_seen += chunk.len();
                    Ok(())
                },
            )?;
            assert_eq!(comp_seen, blob_65m_zlib.len());
            assert_eq!(VERIFY_STREAM_CALLS.get(), 1);
            assert!(
                VERIFY_STREAM_MAX_SCRATCH.get() <= STREAM_VERIFY_CHUNK,
                "streaming verifier exceeded 64 KiB scratch cap: {}",
                VERIFY_STREAM_MAX_SCRATCH.get()
            );
            assert_eq!(VERIFY_STREAM_BYTES.get(), blob_65m);

            let pack_65m = build_single_record_pack(hash, 3, blob_65m, &blob_65m_zlib)?;
            let mut pack_tmp = tempfile::tempfile()?;
            pack_tmp.write_all(&pack_65m)?;
            pack_tmp.seek(std::io::SeekFrom::Start(0))?;
            let received = index_received(pack_tmp, hash, None, || Ok(()))?;
            let parsed_idx = Index::parse(hash, received.index.clone())?;
            assert_eq!(parsed_idx.object_count(), 1);
            assert!(parsed_idx.find(blob_65m_oid)?.is_some());

            let pack_hex = String::from_utf8(received.hash.to_hex().map_err(Error::from)?)?;
            std::fs::write(
                objects_dir.join(format!("pack/pack-{pack_hex}.pack")),
                &pack_65m,
            )?;
            std::fs::write(
                objects_dir.join(format!("pack/pack-{pack_hex}.idx")),
                &received.index,
            )?;
            let db_pack = ObjectDatabase::open(&common, hash)?;
            let mut session = ReadSession::new(&db_pack);
            let inv = session.pack_inventory_verified()?;
            assert_eq!(inv.len(), 1);
            let mut pack_sink = SinkCount(0);
            session.checkout_blob(blob_65m_oid, &mut pack_sink)?;
            assert_eq!(pack_sink.0, blob_65m);

            // 2. Structured metadata (Commit, Tree, Tag) > 64 MiB MUST fail closed everywhere.
            for (kind, type_code) in [
                (ObjectKind::Commit, 1u8),
                (ObjectKind::Tree, 2u8),
                (ObjectKind::Tag, 4u8),
            ] {
                let over_oid =
                    write_loose_streaming(&objects_dir, hash, kind, meta_over, b'X', 64)?;
                assert!(
                    matches!(
                        loose::read(&objects, over_oid),
                        Err(Error::Limit("object size"))
                    ),
                    "{hash:?} {kind:?} loose::read must reject >64 MiB"
                );
                let hex = String::from_utf8(over_oid.to_hex().map_err(Error::from)?)?;
                let rel = format!("{}/{}", &hex[..2], &hex[2..]);
                assert!(
                    matches!(
                        loose::inspect(&objects, rel.as_bytes(), over_oid),
                        Err(Error::Limit("object size"))
                    ),
                    "{hash:?} {kind:?} loose::inspect must reject >64 MiB"
                );
                // Even a caller cap larger than OBJECT_LIMIT cannot loosen metadata cap!
                let mut generous = ReadSession::bounded(&db, BLOB_OBJECT_LIMIT);
                assert!(
                    matches!(generous.read(over_oid), Err(Error::Limit("object size"))),
                    "{hash:?} {kind:?} generous caller cap must not bypass OBJECT_LIMIT"
                );

                // Pack header & streaming verifier & index_received reject >64 MiB metadata.
                let mut meta_hdr = Vec::new();
                transfer::full_object_header(&mut meta_hdr, kind, meta_over);
                assert!(
                    matches!(
                        read_header(&mut meta_hdr.as_slice(), 12, hash),
                        Err(Error::Limit("pack entry size"))
                    ),
                    "{hash:?} {kind:?} read_header must reject >64 MiB"
                );
                assert!(
                    matches!(
                        verify_object_id_streaming(
                            &mut [].as_slice(),
                            over_oid,
                            kind,
                            meta_over,
                            &mut stream,
                            &mut scratch,
                            |_| Ok(()),
                        ),
                        Err(Error::Limit("object size"))
                    ),
                    "{hash:?} {kind:?} verify_object_id_streaming must reject >64 MiB"
                );
                let bad_meta_pack =
                    build_single_record_pack(hash, type_code, meta_over, &[0u8; 16])?;
                let mut f = tempfile::tempfile()?;
                f.write_all(&bad_meta_pack)?;
                f.seek(std::io::SeekFrom::Start(0))?;
                assert!(
                    matches!(
                        index_received(f, hash, None, || Ok(())),
                        Err(Error::Limit("pack entry size"))
                    ),
                    "{hash:?} {kind:?} index_received must reject >64 MiB"
                );
                // Delta targeting >64 MiB for Commit/Tree/Tag must reject via object_limit_for_kind.
                let mut delta_hdr = Vec::new();
                encode_delta_varint(&mut delta_hdr, 16);
                encode_delta_varint(&mut delta_hdr, meta_over as u64);
                assert!(matches!(
                    apply_delta_bounded(&[0u8; 16], &delta_hdr, object_limit_for_kind(kind)),
                    Err(Error::Limit("delta result size"))
                ));
            }

            // Delta instruction stream headers > 64 MiB must also fail closed in read_header.
            for delta_code in [6u8, 7u8] {
                let mut dhdr = Vec::new();
                transfer::object_header(&mut dhdr, delta_code, meta_over);
                if delta_code == 6 {
                    dhdr.push(1);
                } else {
                    dhdr.extend(std::iter::repeat_n(0x11, hash.byte_len()));
                }
                assert!(matches!(
                    read_header(&mut dhdr.as_slice(), 64, hash),
                    Err(Error::Limit("pack entry size"))
                ));
            }

            // Lying-header loose Commit ("commit 10\0" followed by 128 KiB payload) aborts early.
            let lying_oid = write_loose_streaming(
                &objects_dir,
                hash,
                ObjectKind::Commit,
                10,
                b'L',
                128 * 1024,
            )?;
            assert!(loose::read(&objects, lying_oid).is_err());
            let hex = String::from_utf8(lying_oid.to_hex().map_err(Error::from)?)?;
            let rel = format!("{}/{}", &hex[..2], &hex[2..]);
            assert!(loose::inspect(&objects, rel.as_bytes(), lying_oid).is_err());

            // 3. Oversized > 256 MiB (BLOB_OBJECT_LIMIT + 1) Blob MUST fail closed everywhere.
            let over_blob_oid =
                write_loose_streaming(&objects_dir, hash, ObjectKind::Blob, blob_over, b'Z', 64)?;
            assert!(matches!(
                loose::read(&objects, over_blob_oid),
                Err(Error::Limit("object size"))
            ));
            let mut over_sink = SinkCount(0);
            assert!(matches!(
                loose::stream_blob(&objects, over_blob_oid, &mut over_sink),
                Err(Error::Limit("object size"))
            ));
            let hex = String::from_utf8(over_blob_oid.to_hex().map_err(Error::from)?)?;
            let rel = format!("{}/{}", &hex[..2], &hex[2..]);
            assert!(matches!(
                loose::inspect(&objects, rel.as_bytes(), over_blob_oid),
                Err(Error::Limit("object size"))
            ));
            let mut blob_over_hdr = Vec::new();
            transfer::full_object_header(&mut blob_over_hdr, ObjectKind::Blob, blob_over);
            assert!(matches!(
                read_header(&mut blob_over_hdr.as_slice(), 12, hash),
                Err(Error::Limit("pack entry size"))
            ));
            assert!(matches!(
                verify_object_id_streaming(
                    &mut [].as_slice(),
                    over_blob_oid,
                    ObjectKind::Blob,
                    blob_over,
                    &mut stream,
                    &mut scratch,
                    |_| Ok(()),
                ),
                Err(Error::Limit("object size"))
            ));
            let mut over_delta = Vec::new();
            encode_delta_varint(&mut over_delta, 16);
            encode_delta_varint(&mut over_delta, blob_over as u64);
            assert!(matches!(
                apply_delta_bounded(&[0u8; 16], &over_delta, BLOB_OBJECT_LIMIT),
                Err(Error::Limit("delta result size"))
            ));
        }
        Ok(())
    }

    fn encode_delta_varint(out: &mut Vec<u8>, mut value: u64) {
        loop {
            let mut byte = (value & 0x7f) as u8;
            value >>= 7;
            if value != 0 {
                byte |= 0x80;
            }
            out.push(byte);
            if value == 0 {
                break;
            }
        }
    }

    #[test]
    fn verify_object_id_streaming_rejects_every_corruption_class()
    -> Result<(), Box<dyn std::error::Error>> {
        let len = 256 * 1024 + 37;
        for hash in [HashKind::Sha1, HashKind::Sha256] {
            // Non-periodic deterministic bytes so every LZ77/Huffman bit flip alters
            // deflate syntax, output bytes, or Adler-32.
            let mut state = 0x9e37_79b9_7f4a_7c15u64;
            let payload: Vec<u8> = (0..len)
                .map(|_| {
                    state = state.wrapping_add(0x9e37_79b9_7f4a_7c15);
                    let mut z = state;
                    z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
                    z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
                    (z ^ (z >> 31)) as u8
                })
                .collect();
            let oid = loose::object_id(hash, ObjectKind::Blob, &payload)?;
            let mut deflater = zlib_rs::Deflate::new(6, true, 15);
            let mut comp = Vec::new();
            let mut z_scratch = [0u8; 64 * 1024];
            crate::write::object::compress_with(
                &mut comp,
                b"",
                &payload,
                &mut deflater,
                &mut z_scratch,
            )?;

            let mut stream = Inflate::new(true, 15);
            let mut scratch = vec![0u8; STREAM_VERIFY_CHUNK];

            // Valid stream passes.
            verify_object_id_streaming(
                &mut comp.as_slice(),
                oid,
                ObjectKind::Blob,
                len,
                &mut stream,
                &mut scratch,
                |_| Ok(()),
            )?;

            // 1. 1-bit flip inside compressed stream fails closed.
            let mut bitflip = comp.clone();
            let mid = bitflip.len() / 2;
            bitflip[mid] ^= 0x01;
            assert!(
                verify_object_id_streaming(
                    &mut bitflip.as_slice(),
                    oid,
                    ObjectKind::Blob,
                    len,
                    &mut stream,
                    &mut scratch,
                    |_| Ok(()),
                )
                .is_err()
            );

            // 2. Valid zlib stream with 1-bit flipped inflated byte fails with HashMismatch.
            let mut altered = payload.clone();
            altered[len / 2] ^= 0x01;
            let mut altered_comp = Vec::new();
            deflater.reset();
            crate::write::object::compress_with(
                &mut altered_comp,
                b"",
                &altered,
                &mut deflater,
                &mut z_scratch,
            )?;
            assert!(matches!(
                verify_object_id_streaming(
                    &mut altered_comp.as_slice(),
                    oid,
                    ObjectKind::Blob,
                    len,
                    &mut stream,
                    &mut scratch,
                    |_| Ok(()),
                ),
                Err(Error::HashMismatch(bad)) if bad == oid
            ));

            // 3. Size header mismatch (size - 1 and size + 1) fails closed.
            for bad_size in [len - 1, len + 1] {
                assert!(
                    verify_object_id_streaming(
                        &mut comp.as_slice(),
                        oid,
                        ObjectKind::Blob,
                        bad_size,
                        &mut stream,
                        &mut scratch,
                        |_| Ok(()),
                    )
                    .is_err(),
                    "expected size mismatch rejection for {bad_size}"
                );
            }

            // 4. Truncated stream fails closed.
            assert!(
                verify_object_id_streaming(
                    &mut &comp[..comp.len() - 1],
                    oid,
                    ObjectKind::Blob,
                    len,
                    &mut stream,
                    &mut scratch,
                    |_| Ok(()),
                )
                .is_err()
            );

            // 5. Trailing garbage after valid zlib stream fails closed.
            let mut trailing = comp.clone();
            trailing.push(0x42);
            assert!(matches!(
                verify_object_id_streaming(
                    &mut trailing.as_slice(),
                    oid,
                    ObjectKind::Blob,
                    len,
                    &mut stream,
                    &mut scratch,
                    |_| Ok(()),
                ),
                Err(Error::Malformed("trailing zlib data"))
            ));

            // 6. Kind-aware limit checks fail before inflating.
            assert!(matches!(
                verify_object_id_streaming(
                    &mut comp.as_slice(),
                    oid,
                    ObjectKind::Commit,
                    OBJECT_LIMIT + 1,
                    &mut stream,
                    &mut scratch,
                    |_| Ok(()),
                ),
                Err(Error::Limit("object size"))
            ));
            assert!(matches!(
                verify_object_id_streaming(
                    &mut comp.as_slice(),
                    oid,
                    ObjectKind::Blob,
                    BLOB_OBJECT_LIMIT + 1,
                    &mut stream,
                    &mut scratch,
                    |_| Ok(()),
                ),
                Err(Error::Limit("object size"))
            ));
        }
        Ok(())
    }

    /// Deterministic SplitMix64 PRNG for zero-bloat seeded MBT.
    struct SplitMix64(u64);
    impl SplitMix64 {
        fn next(&mut self) -> u64 {
            self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
            let mut z = self.0;
            z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
            z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
            z ^ (z >> 31)
        }
    }

    /// BufRead wrapper that yields fixed small/odd/large slices (`chunk_size`)
    /// to stress zlib header/trailer/chunk-boundary streaming splits.
    struct FragmentedBufReader<'a> {
        data: &'a [u8],
        pos: usize,
        chunk_size: usize,
    }
    impl Read for FragmentedBufReader<'_> {
        fn read(&mut self, out: &mut [u8]) -> std::io::Result<usize> {
            let buf = self.fill_buf()?;
            let n = buf.len().min(out.len());
            out[..n].copy_from_slice(&buf[..n]);
            self.consume(n);
            Ok(n)
        }
    }
    impl BufRead for FragmentedBufReader<'_> {
        fn fill_buf(&mut self) -> std::io::Result<&[u8]> {
            let end = (self.pos + self.chunk_size).min(self.data.len());
            Ok(&self.data[self.pos..end])
        }
        fn consume(&mut self, amt: usize) {
            self.pos = (self.pos + amt).min(self.data.len());
        }
    }

    /// Independent full-buffer oracle derived directly from the object/limit spec.
    fn full_buffer_verify_oracle(
        compressed: &[u8],
        oid: Oid,
        kind: ObjectKind,
        expected_size: usize,
    ) -> bool {
        if expected_size > object_limit_for_kind(kind) {
            return false;
        }
        let Ok(raw) = loose::inflate(compressed, expected_size) else {
            return false;
        };
        if raw.len() != expected_size {
            return false;
        }
        loose::object_id(oid.kind(), kind, &raw).is_ok_and(|actual| actual == oid)
    }

    #[test]
    fn mbt_streaming_verify_and_kind_limits_agree_with_oracle_and_c_git()
    -> Result<(), Box<dyn std::error::Error>> {
        let runs = std::env::var("RGIT_MBT_RUNS")
            .ok()
            .and_then(|v| v.parse::<usize>().ok())
            .unwrap_or(64);
        let chunk_sizes = [1usize, 2, 7, 513, 4096, 65_535, 65_536, 65_537, 131_072];
        let scratch_sizes = [1usize, 17, 4096, 65_536, 131_072];
        let kinds = [
            ObjectKind::Blob,
            ObjectKind::Commit,
            ObjectKind::Tree,
            ObjectKind::Tag,
        ];
        let mut deflater = zlib_rs::Deflate::new(1, true, 15);
        let mut z_scratch = [0u8; 64 * 1024];
        let mut stream = Inflate::new(true, 15);

        for seed in 0..runs as u64 {
            let mut rng = SplitMix64(seed ^ 0x517c_c1b7_2722_0a95);
            let hash = if rng.next() & 1 == 0 {
                HashKind::Sha1
            } else {
                HashKind::Sha256
            };
            let kind = kinds[(rng.next() as usize) % kinds.len()];
            let len_choice = (rng.next() as usize) % 7;
            let len = match len_choice {
                0 => 0,
                1 => 1,
                2 => 64 * 1024 - 1,
                3 => 64 * 1024,
                4 => 64 * 1024 + 1,
                5 => 128 * 1024 + ((rng.next() as usize) % 512),
                _ => (rng.next() as usize) % 4096,
            };
            let mut payload = vec![0u8; len];
            for b in &mut payload {
                *b = rng.next() as u8;
            }
            let oid = loose::object_id(hash, kind, &payload)?;
            let mut comp = Vec::new();
            deflater.reset();
            crate::write::object::compress_with(
                &mut comp,
                b"",
                &payload,
                &mut deflater,
                &mut z_scratch,
            )?;

            let mutation = (rng.next() as usize) % 8;
            let mut declared_size = len;
            match mutation {
                0 => {} // Valid
                1 if !comp.is_empty() => {
                    // 1-bit flip inside compressed payload
                    let idx = (rng.next() as usize) % comp.len();
                    let bit = 1u8 << ((rng.next() as usize) % 8);
                    comp[idx] ^= bit;
                }
                2 if !payload.is_empty() => {
                    // Forged valid zlib stream with 1-bit flipped inflated payload (OID mismatch)
                    let idx = (rng.next() as usize) % payload.len();
                    payload[idx] ^= 1u8 << ((rng.next() as usize) % 8);
                    comp.clear();
                    deflater.reset();
                    crate::write::object::compress_with(
                        &mut comp,
                        b"",
                        &payload,
                        &mut deflater,
                        &mut z_scratch,
                    )?;
                }
                3 => {
                    declared_size = len.saturating_add(1);
                }
                4 if len > 0 => {
                    declared_size = len - 1;
                }
                5 if comp.len() > 1 => {
                    let cut = 1 + ((rng.next() as usize) % comp.len().min(16));
                    comp.truncate(comp.len().saturating_sub(cut));
                }
                6 => {
                    let extra = 1 + ((rng.next() as usize) % 32);
                    for _ in 0..extra {
                        comp.push(rng.next() as u8);
                    }
                }
                7 => {
                    declared_size = object_limit_for_kind(kind) + 1;
                }
                _ => {}
            }

            let chunk_size = chunk_sizes[(rng.next() as usize) % chunk_sizes.len()];
            let scratch_len = scratch_sizes[(rng.next() as usize) % scratch_sizes.len()];
            let mut scratch = vec![0u8; scratch_len];
            let mut reader = FragmentedBufReader {
                data: &comp,
                pos: 0,
                chunk_size,
            };

            VERIFY_STREAM_MAX_SCRATCH.set(0);
            let mut comp_seen = 0usize;
            let streaming_res = verify_object_id_streaming(
                &mut reader,
                oid,
                kind,
                declared_size,
                &mut stream,
                &mut scratch,
                |slice| {
                    comp_seen += slice.len();
                    Ok(())
                },
            );
            let oracle_ok = full_buffer_verify_oracle(&comp, oid, kind, declared_size);
            assert_eq!(
                streaming_res.is_ok(),
                oracle_ok,
                "MBT mismatch seed={seed} hash={hash:?} kind={kind:?} len={len} mutation={mutation} chunk={chunk_size} scratch={scratch_len}: streaming={streaming_res:?} oracle={oracle_ok}"
            );
            assert!(
                VERIFY_STREAM_MAX_SCRATCH.get() <= STREAM_VERIFY_CHUNK,
                "seed={seed}: scratch exceeded 64 KiB cap: {}",
                VERIFY_STREAM_MAX_SCRATCH.get()
            );
            if streaming_res.is_ok() {
                assert_eq!(
                    comp_seen,
                    comp.len(),
                    "seed={seed}: compressed byte accounting mismatch"
                );
            }
        }

        // Pinned regression + black-box C Git oracle:
        // Last physical record in a packfile is a >= 1 MiB direct blob with 16 bytes
        // of trailing garbage before the pack trailer AND a forged `.idx` CRC32 covering
        // only `entry.offset..zlib_end`. Both `Pack::stream_direct_blob` (used by
        // `pack_inventory_verified` / `fsck`), `Pack::read` (WindowReader path), and
        // `verify_raw_base_streaming` MUST reject it fail-closed, agreeing with `git verify-pack`.
        let large_len = 1024 * 1024 + 1024;
        for hash in [HashKind::Sha1, HashKind::Sha256] {
            let (zbytes, blob_oid) =
                stream_compress_repeating(hash, ObjectKind::Blob, b'T', large_len)?;
            let mut pack = Vec::new();
            pack.extend_from_slice(b"PACK");
            pack.extend_from_slice(&2u32.to_be_bytes());
            pack.extend_from_slice(&1u32.to_be_bytes());
            let rec_start = pack.len();
            transfer::full_object_header(&mut pack, ObjectKind::Blob, large_len);
            pack.extend_from_slice(&zbytes);
            let zlib_end = pack.len();
            // Append 16 trailing garbage bytes before pack trailer!
            pack.extend_from_slice(&[0xde; 16]);
            let pack_hash = loose::checksum(hash, pack.as_slice())?;
            pack.extend_from_slice(pack_hash.as_bytes());
            // Forge CRC matching ONLY `rec_start..zlib_end` (excluding trailing garbage).
            let forged_crc = crc32fast::hash(&pack[rec_start..zlib_end]);
            let mut entries = BTreeMap::new();
            entries.insert(blob_oid, (rec_start as u64, forged_crc));
            let idx = transfer::encode_index(pack_hash, &entries)?;

            let dir = tempfile::tempdir()?;
            let hash_name = match hash {
                HashKind::Sha1 => "sha1",
                HashKind::Sha256 => "sha256",
            };
            let init = std::process::Command::new("git")
                .current_dir(dir.path())
                .args(["init", "-q", "-b", "main", "--object-format", hash_name])
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .env("GIT_CONFIG_GLOBAL", dir.path().join("no-global"))
                .output()?;
            assert!(init.status.success(), "{init:?}");
            let pack_hex = String::from_utf8(pack_hash.to_hex().map_err(Error::from)?)?;
            let pack_dir = dir.path().join(".git/objects/pack");
            std::fs::create_dir_all(&pack_dir)?;
            let pack_file = pack_dir.join(format!("pack-{pack_hex}.pack"));
            std::fs::write(&pack_file, &pack)?;
            std::fs::write(pack_dir.join(format!("pack-{pack_hex}.idx")), &idx)?;

            // Black-box C Git oracle MUST reject this pack.
            let cgit = std::process::Command::new("git")
                .current_dir(dir.path())
                .args(["verify-pack", "-v", &pack_file.to_string_lossy()])
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .env("GIT_CONFIG_GLOBAL", dir.path().join("no-global"))
                .output()?;
            assert!(
                !cgit.status.success(),
                "{hash:?}: C Git verify-pack unexpectedly accepted trailing-garbage last record"
            );

            // rgit MUST agree across `pack_inventory_verified` (`Pack::stream_direct_blob`),
            // indexed `Pack::read` (`ReadSession::bounded`), and `verify_raw_base_streaming`.
            let common = Anchor::open(&dir.path().join(".git"), crate::fsx::Root::GitDir)?;
            let db = ObjectDatabase::open(&common, hash)?;
            assert!(
                ReadSession::new(&db).pack_inventory_verified().is_err(),
                "{hash:?}: pack_inventory_verified / stream_direct_blob bypassed last-record trailing garbage!"
            );
            assert!(
                ReadSession::bounded(&db, BLOB_OBJECT_LIMIT)
                    .read(blob_oid)
                    .is_err(),
                "{hash:?}: indexed Pack::read bypassed last-record trailing garbage!"
            );
            assert!(
                ReadSession::new(&db)
                    .verify_raw_base_streaming(blob_oid, 0)
                    .is_err(),
                "{hash:?}: verify_raw_base_streaming bypassed last-record trailing garbage!"
            );
        }
        Ok(())
    }

    #[test]
    fn scaling_streaming_blob_verification_constant_scratch_and_linear_bytes()
    -> Result<(), Box<dyn std::error::Error>> {
        let base = 1024 * 1024; // 1 MiB -> 2 MiB -> 4 MiB
        let mut stream = Inflate::new(true, 15);
        // Deliberately pass a 256 KiB scratch buffer to prove streaming caps to <= 64 KiB!
        let mut scratch = vec![0u8; 256 * 1024];
        for hash in [HashKind::Sha1, HashKind::Sha256] {
            let mut verified_bytes = Vec::new();
            let mut inflated_in_bytes = Vec::new();
            for mult in [1usize, 2, 4] {
                let sz = base * mult;
                let (comp, oid) = stream_compress_repeating(hash, ObjectKind::Blob, b'S', sz)?;
                VERIFY_STREAM_MAX_SCRATCH.set(0);
                VERIFY_STREAM_BYTES.set(0);
                loose::INFLATE_BYTES.set(0);
                verify_object_id_streaming(
                    &mut comp.as_slice(),
                    oid,
                    ObjectKind::Blob,
                    sz,
                    &mut stream,
                    &mut scratch,
                    |_| Ok(()),
                )?;
                assert!(
                    VERIFY_STREAM_MAX_SCRATCH.get() <= STREAM_VERIFY_CHUNK,
                    "{hash:?} mult={mult}: scratch grew past O(1) 64 KiB cap: {}",
                    VERIFY_STREAM_MAX_SCRATCH.get()
                );
                verified_bytes.push(VERIFY_STREAM_BYTES.get());
                inflated_in_bytes.push(loose::INFLATE_BYTES.get());
            }
            // Exact 1x : 2x : 4x linear scaling of verified output bytes.
            assert_eq!(
                verified_bytes[1],
                verified_bytes[0] * 2,
                "{hash:?}: 2n verified bytes"
            );
            assert_eq!(
                verified_bytes[2],
                verified_bytes[0] * 4,
                "{hash:?}: 4n verified bytes"
            );
            // Compressed bytes consumed must scale linearly (<= 4.5x for 4n, zero O(n^2) rescan).
            assert!(
                inflated_in_bytes[2] * 10 <= inflated_in_bytes[0] * 45,
                "{hash:?}: superlinear compressed input reads across n/2n/4n: {inflated_in_bytes:?}"
            );
        }
        Ok(())
    }

    #[test]
    fn stream_raw_record_enforces_blob_compressed_limit_before_reading()
    -> Result<(), Box<dyn std::error::Error>> {
        // Use a sparse temp file larger than `BLOB_COMPRESSED_LIMIT` (257 MiB) so
        // zero disk blocks are allocated and verify `Pack::stream_raw_record` rejects
        // an oversized record span upfront with `Error::Limit("compressed pack entry size")`.
        let over_len = BLOB_COMPRESSED_LIMIT as u64 + 1;
        for hash in [HashKind::Sha1, HashKind::Sha256] {
            let hash_len = hash.byte_len() as u64;
            let file_len = PACK_HEADER + over_len + hash_len;
            let file = tempfile::tempfile()?;
            file.set_len(file_len)?;
            let mut pack = Pack::from_verified_file(
                file,
                file_len,
                PACK_HEADER + over_len,
                Oid::from_bytes(hash, &vec![0u8; hash.byte_len()]).map_err(Error::from)?,
                hash,
            );
            let entry = Entry {
                position: 0,
                oid: None,
                offset: PACK_HEADER,
                end: Some(PACK_HEADER + over_len),
                crc: Some(0),
                stream_crc: None,
            };
            let mut sink = std::io::sink();
            assert!(
                matches!(
                    pack.stream_raw_record(entry, &mut sink),
                    Err(Error::Limit("compressed pack entry size"))
                ),
                "{hash:?}: stream_raw_record must reject > BLOB_COMPRESSED_LIMIT upfront"
            );
        }
        Ok(())
    }
}
