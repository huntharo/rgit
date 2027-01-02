//! Verify a self-contained transfer and construct the native v2 index.

use std::{
    collections::{BTreeMap, HashMap, VecDeque},
    fs::File,
    io::{self, BufRead, BufReader, Read},
    rc::Rc,
};

use super::{
    Error, HashKind, Kind, ObjectKind, Oid, PACK_HEADER, apply_delta_bounded,
    apply_delta_bounded_into, checksum, compressed_limit_for_kind, inflate_stream, read_header,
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

pub(crate) fn verify_pair_checksums(
    dir: &crate::fsx::Anchor,
    name: &[u8],
    expected: Oid,
) -> Result<(), Error> {
    let kind = expected.kind();
    let width = kind.byte_len();
    let stem = name
        .strip_suffix(b".pack")
        .ok_or(Error::Malformed("pack name"))?;
    let idx = [stem, b".idx"].concat();
    let raw = super::read_index(dir, &idx, kind, super::super::odb::PACK_INDEX_LIMIT)?
        .ok_or(Error::Malformed("missing pack index"))?;
    let index = super::Index::parse(kind, raw)?;
    if index.pack_hash != expected {
        return Err(Error::Checksum("pack index name"));
    }
    let (mut file, meta) = dir.open_read(name)?;
    if meta.len > super::MAX_STREAM_PACK {
        return Err(Error::Limit("pack size"));
    }
    let end = meta
        .len
        .checked_sub(width as u64)
        .filter(|&n| n >= PACK_HEADER)
        .ok_or(Error::Malformed("pack trailer"))?;
    let idx_count = index.offsets.len();
    if (idx_count as u64) > end - PACK_HEADER
        || (idx_count == 0) != (end == PACK_HEADER)
        || index.by_offset.last().map_or(end != PACK_HEADER, |&row| {
            index.offsets[row as usize] >= end
        })
    {
        return Err(Error::Malformed("pack count or bounds"));
    }
    if meta.len <= 1024 * 1024 {
        // Single-syscall read + growth check for packs <= 1 MiB.
        let len_usize = meta.len as usize;
        let mut buf = vec![0u8; len_usize + 1];
        let mut got = 0usize;
        while got <= len_usize {
            let n = super::read_at_file(&mut file, &mut buf[got..], got as u64)?;
            if n == 0 {
                break;
            }
            got += n;
        }
        if got != len_usize {
            return Err(if got > len_usize {
                Error::Malformed("pack grew during read")
            } else {
                io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "unexpected EOF while verifying pack",
                )
                .into()
            });
        }
        if &buf[..8] != super::write::HEADER {
            return Err(Error::Malformed("pack header"));
        }
        let count = super::word(&buf, 8)? as usize;
        if count != idx_count {
            return Err(Error::Malformed("pack count"));
        }
        let end_usize = end as usize;
        let actual = checksum(kind, &buf[..end_usize])?;
        if &buf[end_usize..len_usize] != actual.as_bytes() || actual != expected {
            return Err(Error::Checksum("pack"));
        }
    } else {
        let count = super::read_pack_header(&mut file)?;
        if count != idx_count {
            return Err(Error::Malformed("pack count"));
        }
        let mut digest = Checksum::new(kind);
        let mut buf = vec![0u8; 1024 * 1024];
        let mut pos = 0u64;
        while pos < end {
            let want = usize::try_from((end - pos).min(buf.len() as u64)).unwrap_or(buf.len());
            let n = super::read_at_file(&mut file, &mut buf[..want], pos)?;
            if n == 0 {
                return Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "unexpected EOF while verifying pack",
                )
                .into());
            }
            digest.update(&buf[..n]);
            pos += n as u64;
        }
        let actual = digest.finish()?;
        let mut trailer = [0u8; 32];
        super::file_read_exact_at(&mut file, &mut trailer[..width], end)?;
        if &trailer[..width] != actual.as_bytes() || actual != expected {
            return Err(Error::Checksum("pack"));
        }
        if super::read_at_file(&mut file, &mut [0], meta.len)? != 0 {
            return Err(Error::Malformed("pack grew during read"));
        }
    }
    crate::store::count_work(|w| {
        w.pack_verifies += 1;
        w.pack_verify_bytes += end;
    });
    Ok(())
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

/// A local index gives us authenticated lengths and random access to bases.
/// Never use this for incoming pack streams: those have separate cumulative
/// allocation, object-count and recovery limits in index_transfer.
pub(crate) struct LocalPack {
    pack: super::Pack,
    index: super::Index,
    rows: Vec<LocalRow>,
}

const FULL: u32 = u32::MAX;
#[derive(Clone, Copy)]
struct LocalRow {
    base: u32,
    size: u32,
    kind: Option<ObjectKind>,
    depth: u8,
    is_base: bool,
    header_len: u8,
}

impl LocalPack {
    pub(crate) fn open_for_selection(
        file: File,
        raw: Vec<u8>,
        hash: HashKind,
    ) -> Result<Box<Self>, Error> {
        Self::open_inner(file, raw, hash, true).map(Box::new)
    }

    pub(crate) fn open(file: File, raw: Vec<u8>, hash: HashKind) -> Result<Self, Error> {
        Self::open_inner(file, raw, hash, false)
    }

    fn open_inner(
        mut file: File,
        raw: Vec<u8>,
        hash: HashKind,
        verify_pack: bool,
    ) -> Result<Self, Error> {
        let len = file.metadata()?.len();
        if len > super::MAX_STREAM_PACK {
            return Err(Error::Limit("pack size"));
        }
        let end = len
            .checked_sub(hash.byte_len() as u64)
            .filter(|&n| n >= PACK_HEADER)
            .ok_or(Error::Malformed("pack trailer"))?;
        let count = super::read_pack_header(&mut file)?;

        // When `verify_pack` is requested on a non-tiny pack, overlap the
        // independent disk-read SHA verification of the packfile with
        // `Index::parse` + physical header discovery on another core.
        const MAX_WHOLE_PACK: u64 = 16 * 1024 * 1024;
        let (index, pre_verified, whole_bytes) = if cfg!(unix)
            && verify_pack
            && len >= 128 * 1024
            && std::thread::available_parallelism().is_ok_and(|n| n.get() > 1)
        {
            let mut verify_file = file.try_clone()?;
            let (idx_res, verify_res) = std::thread::scope(|scope| {
                type VerifiedWholePack = (Oid, Option<std::sync::Arc<Vec<u8>>>);
                let handle = scope.spawn(move || {
                    let res = (|| -> Result<VerifiedWholePack, Error> {
                        if len <= MAX_WHOLE_PACK {
                            let mut bytes = vec![0u8; len as usize];
                            super::file_read_exact_at(&mut verify_file, &mut bytes, 0)?;
                            if super::read_at_file(&mut verify_file, &mut [0], len)? != 0 {
                                return Err(Error::Malformed("pack grew during read"));
                            }
                            let end_usize = end as usize;
                            let actual = checksum(hash, &bytes[..end_usize])?;
                            if &bytes[end_usize..] != actual.as_bytes() {
                                return Err(Error::Checksum("pack"));
                            }
                            Ok((actual, Some(std::sync::Arc::new(bytes))))
                        } else {
                            let mut digest = crate::store::loose::Checksum::new(hash);
                            let mut buf = vec![0u8; end.min(1024 * 1024) as usize];
                            let mut pos = 0u64;
                            while pos < end {
                                let want = (end - pos).min(buf.len() as u64) as usize;
                                let n =
                                    super::read_at_file(&mut verify_file, &mut buf[..want], pos)?;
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
                            let width = hash.byte_len();
                            super::file_read_exact_at(
                                &mut verify_file,
                                &mut trailer[..width],
                                end,
                            )?;
                            if &trailer[..width] != actual.as_bytes() {
                                return Err(Error::Checksum("pack"));
                            }
                            if super::read_at_file(&mut verify_file, &mut [0], len)? != 0 {
                                return Err(Error::Malformed("pack grew during read"));
                            }
                            Ok((actual, None))
                        }
                    })();
                    (
                        res,
                        crate::store::hotpath_counters(),
                        crate::store::odb::odb_perf_counters(),
                    )
                });
                let idx_res = super::Index::parse(hash, raw);
                let joined = handle
                    .join()
                    .map_err(|_| Error::Malformed("pack verify worker failed"));
                (idx_res, joined)
            });
            let index = idx_res?;
            let (v_res, work, perf) = verify_res?;
            crate::store::add_scan_work(&work);
            crate::store::odb::add_scan_perf(&perf);
            let (actual, whole) = v_res?;
            if actual != index.pack_hash() {
                return Err(Error::Checksum("pack"));
            }
            crate::store::count_work(|w| {
                w.pack_verifies += 1;
                w.pack_verify_bytes += end;
            });
            if let Some(ref b) = whole {
                super::super::odb::bump_pack_window_fill(b.len());
            }
            (index, true, whole)
        } else if cfg!(unix)
            && (128 * 1024..=MAX_WHOLE_PACK).contains(&len)
            && std::thread::available_parallelism().is_ok_and(|n| n.get() > 1)
        {
            let mut read_file = file.try_clone()?;
            let (idx_res, read_res) = std::thread::scope(|scope| {
                let handle = scope.spawn(move || -> Result<Vec<u8>, Error> {
                    let mut bytes = vec![0; len as usize];
                    super::file_read_exact_at(&mut read_file, &mut bytes, 0)?;
                    Ok(bytes)
                });
                let idx_res = super::Index::parse(hash, raw);
                let joined = handle
                    .join()
                    .map_err(|_| Error::Malformed("pack read worker failed"));
                (idx_res, joined)
            });
            let index = idx_res?;
            let bytes = read_res??;
            super::super::odb::bump_pack_window_fill(bytes.len());
            (index, false, Some(std::sync::Arc::new(bytes)))
        } else {
            let index = super::Index::parse(hash, raw)?;
            let whole = if len <= MAX_WHOLE_PACK {
                let mut bytes = vec![0; len as usize];
                super::file_read_exact_at(&mut file, &mut bytes, 0)?;
                super::super::odb::bump_pack_window_fill(bytes.len());
                Some(std::sync::Arc::new(bytes))
            } else {
                None
            };
            (index, false, whole)
        };

        if count != index.object_count()
            || index
                .by_offset
                .last()
                .map_or(end != PACK_HEADER, |&i| index.offsets[i as usize] >= end)
        {
            return Err(Error::Malformed("pack count or bounds"));
        }
        let windows = match whole_bytes {
            Some(bytes) => super::PackWindowCache::with_whole_pack(len, bytes),
            None => super::PackWindowCache::new(len),
        };
        let mut pack = super::Pack {
            file,
            end,
            hash,
            expected: index.pack_hash(),
            verified: pre_verified,
            connectivity: false,
            windows,
        };
        if verify_pack && !pack.verified {
            pack.verify()?;
        }
        let positions = super::PackPositions::new(&index);
        let mut names = None;
        let mut rows = Vec::with_capacity(count);
        // Physical order is not dependency order for forward REF_DELTA.
        // Keep only ordinals and report fields, never the inflated pack.
        if let Some(bytes) = pack.windows.whole_pack_slice() {
            for pos in 0..count {
                let offset = index.offset_at_order(pos);
                let rec_end = index.offset_at_order_end(pos, end);
                let slice = bytes
                    .get(offset as usize..rec_end as usize)
                    .ok_or(Error::Malformed("pack record bounds"))?;
                let mut rest = slice;
                let (kind, size) = read_header(&mut rest, offset, hash)?;
                let header_len = u8::try_from(slice.len() - rest.len())
                    .map_err(|_| Error::Malformed("pack record header"))?;
                let (base, kind) = match kind {
                    Kind::Object(kind) => (FULL, Some(kind)),
                    Kind::Offset(base_off) => (positions.order_of(&index, base_off)? as u32, None),
                    Kind::Reference(id) => (
                        names
                            .get_or_insert_with(|| Positions::new(&index))
                            .get(id)?,
                        None,
                    ),
                };
                rows.push(LocalRow {
                    base,
                    size: size as u32,
                    kind,
                    depth: 0,
                    is_base: false,
                    header_len,
                });
            }
        } else {
            for entry in index.entries_in_pack_order() {
                let entry = entry?;
                let (kind, size) = pack.windowed_header(entry)?;
                let (base, kind) = match kind {
                    Kind::Object(kind) => (FULL, Some(kind)),
                    Kind::Offset(offset) => (positions.at(&index, offset)?.position, None),
                    Kind::Reference(id) => (
                        names
                            .get_or_insert_with(|| Positions::new(&index))
                            .get(id)?,
                        None,
                    ),
                };
                rows.push(LocalRow {
                    base,
                    size: size as u32,
                    kind,
                    depth: 0,
                    is_base: false,
                    header_len: 0,
                });
            }
        }
        let mut pending = Vec::new();
        for start in 0..count {
            let mut pos = start;
            while rows[pos].kind.is_none() {
                if pending.len() >= usize::from(MAX_DEPTH) {
                    return Err(Error::Limit("pack delta depth"));
                }
                pending.push(pos);
                pos = rows[pos].base as usize;
            }
            while let Some(child) = pending.pop() {
                rows[pos].is_base = true;
                let base = rows[pos];
                if base.depth >= MAX_DEPTH {
                    return Err(Error::Limit("pack delta depth"));
                }
                rows[child].kind = base.kind;
                rows[child].depth = base.depth + 1;
                pos = child;
            }
        }
        Ok(Self { pack, index, rows })
    }

    fn reader(&self) -> Result<LocalReader<'_>, Error> {
        Ok(LocalReader {
            source: self,
            pack: self.pack.concurrent_reader()?,
            decode: Default::default(),
            cached: Default::default(),
            order: Default::default(),
            bytes: 0,
            large: None,
        })
    }

    // Keep each run on one reader so adjacent objects share its cache.
    fn parallel<T>(
        &self,
        len: usize,
        batch: usize,
        visit: impl Fn(&mut LocalReader<'_>, usize, &mut T) -> Result<(), Error> + Sync,
    ) -> Result<Vec<T>, Error>
    where
        T: Default + Send,
    {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let next = AtomicUsize::new(0);
        let work = || -> Result<T, Error> {
            let mut reader = self.reader()?;
            let mut result = T::default();
            loop {
                let first = next.fetch_add(batch, Ordering::Relaxed);
                if first >= len {
                    break;
                }
                for i in first..len.min(first + batch) {
                    visit(&mut reader, i, &mut result)?;
                }
            }
            Ok(result)
        };
        let workers = if cfg!(unix) && len >= batch * 2 {
            std::thread::available_parallelism()
                .map_or(1, |n| n.get().min(12).min(len.div_ceil(batch)))
        } else {
            1
        };
        std::thread::scope(|scope| {
            let mut handles = Vec::new();
            for _ in 1..workers {
                handles.push(
                    std::thread::Builder::new()
                        .spawn_scoped(scope, || (work(), crate::store::hotpath_counters()))?,
                );
            }
            let mut results = vec![work()?];
            for thread in handles {
                let (result, counters) = thread
                    .join()
                    .map_err(|_| Error::Malformed("pack reader failed"))?;
                crate::store::add_scan_work(&counters);
                results.push(result?);
            }
            Ok(results)
        })
    }

    pub(crate) fn verify(&self) -> Result<(), Error> {
        self.pack.check_trailer()?;
        self.verify_selected(|_, _| true).map(drop)
    }

    pub(crate) fn pack_hash(&self) -> Oid {
        self.index.pack_hash
    }

    pub(in crate::store) fn index(&self) -> &super::Index {
        &self.index
    }

    pub(in crate::store) fn kind_at(&self, pos: usize) -> Result<ObjectKind, Error> {
        self.rows[pos]
            .kind
            .ok_or(Error::Malformed("missing pack kind"))
    }

    pub(crate) fn verify_selected_mask(&self, selected: &[u8]) -> Result<usize, Error> {
        if !self.pack.verified {
            self.pack.check_trailer()?;
        }
        self.verify_selected(|pos, _| selected[pos] == INCLUDED)
    }

    /// Build a complete, trailer-hashed pack image in memory for `selected`
    /// without touching `output`. Returns `Ok(None)` when the pack is not
    /// memory-resident, exceeds 16 MiB, or needs delta re-encoding.
    pub(crate) fn build_snapshot_packet(
        &self,
        selected: &[u8],
        offsets: bool,
        records_end: u64,
    ) -> Result<Option<(Vec<u8>, Oid)>, Error> {
        let Some(bytes) = self.pack.windows.whole_pack_slice() else {
            return Ok(None);
        };
        if self.pack.end > 16 * 1024 * 1024 {
            return Ok(None);
        }
        let mut count = 0usize;
        let mut all_selected = true;
        let mut ofs_count = 0usize;
        for (pos, row) in self.rows.iter().enumerate() {
            if selected[pos] != INCLUDED {
                all_selected = false;
                continue;
            }
            count += 1;
            if row.base != FULL {
                if row.base as usize >= pos
                    || selected[row.base as usize] != INCLUDED
                    || row.depth > super::write::MAX_DEPTH
                {
                    return Ok(None);
                }
                if !offsets {
                    ofs_count += 1;
                }
            }
        }
        if count > super::MAX_PACK_OBJECTS {
            return Err(Error::Limit("pack object count"));
        }
        let hash = self.index.kind;
        let width = hash.byte_len();
        if offsets {
            if !all_selected {
                return Ok(None);
            }
            if self.pack.end > records_end {
                return Err(Error::Limit("pack size"));
            }
            let end = self.pack.end as usize;
            if bytes.len() == end + width {
                return Ok(Some((bytes.to_vec(), self.pack.expected)));
            }
            let mut packet = Vec::with_capacity(end + width);
            packet.extend_from_slice(&bytes[..end]);
            let id = checksum(hash, packet.as_slice())?;
            packet.extend_from_slice(id.as_bytes());
            return Ok(Some((packet, id)));
        }
        let est = (self.pack.end as usize)
            .saturating_add(ofs_count.saturating_mul(width))
            .saturating_add(width);
        let mut packet = Vec::with_capacity(est);
        packet.extend_from_slice(super::write::HEADER);
        packet.extend_from_slice(&(count as u32).to_be_bytes());
        let raw_oids = self.index.raw_oids();
        let mut start = PACK_HEADER as usize;
        for (pos, row) in self.rows.iter().enumerate() {
            let at = self.index.offset_at_order(pos) as usize;
            if selected[pos] != INCLUDED {
                if start < at {
                    packet.extend_from_slice(&bytes[start..at]);
                }
                start = self.index.offset_at_order_end(pos, self.pack.end) as usize;
            } else if row.base != FULL && (bytes[at] >> 4) & 7 == 6 {
                if start < at {
                    packet.extend_from_slice(&bytes[start..at]);
                }
                let cur = at + usize::from(row.header_len);
                if row.header_len == 0 || cur > bytes.len() {
                    return Err(Error::Malformed("pack delta header"));
                }
                start = cur;
                let base_row = self.index.row_at_order(row.base as usize);
                object_header(&mut packet, 7, row.size as usize);
                packet.extend_from_slice(&raw_oids[base_row * width..(base_row + 1) * width]);
            }
        }
        packet.extend_from_slice(&bytes[start..self.pack.end as usize]);
        if packet.len() as u64 > records_end {
            return Err(Error::Limit("pack size"));
        }
        let id = checksum(hash, packet.as_slice())?;
        packet.extend_from_slice(id.as_bytes());
        Ok(Some((packet, id)))
    }

    /// Authenticate every selected object and its delta ancestors in parallel
    /// while overlapping memory-resident output pack assembly + SHA hashing on
    /// another core. Discards the output buffer if verification fails.
    pub(crate) fn verify_and_build_snapshot(
        &self,
        selected: &[u8],
        offsets: bool,
        records_end: u64,
    ) -> Result<Option<(Vec<u8>, Oid)>, Error> {
        if cfg!(unix)
            && self.pack.windows.whole_pack_slice().is_some()
            && self.pack.end <= 16 * 1024 * 1024
            && std::thread::available_parallelism().is_ok_and(|n| n.get() > 1)
        {
            let (verify_res, snap_res) = std::thread::scope(|scope| {
                let handle = scope.spawn(|| {
                    let res = (|| -> Result<Option<(Vec<u8>, Oid)>, Error> {
                        if !self.pack.verified {
                            self.pack.check_trailer()?;
                        }
                        self.build_snapshot_packet(selected, offsets, records_end)
                    })();
                    (res, crate::store::hotpath_counters())
                });
                let verify_res = self.verify_selected(|pos, _| selected[pos] == INCLUDED);
                let snap_res = handle
                    .join()
                    .map_err(|_| Error::Malformed("snapshot worker failed"));
                (verify_res, snap_res)
            });
            let (snap, counters) = snap_res?;
            crate::store::add_scan_work(&counters);
            verify_res?;
            snap
        } else {
            self.verify_selected_mask(selected)?;
            self.build_snapshot_packet(selected, offsets, records_end)
        }
    }

    /// Consume this pack and return `(pack_hash, raw_v2_index_bytes)`.
    pub(crate) fn into_index(self) -> (Oid, Vec<u8>) {
        (self.index.pack_hash, self.index.raw)
    }

    /// Read and authenticate one object by OID from this verified pack.
    pub(crate) fn read_oid(&self, id: Oid) -> Result<Object, Error> {
        let entry = self.index.find(id)?.ok_or(Error::MissingObject(id))?;
        let mut reader = self.reader()?;
        let obj = reader.read(entry.position as usize)?;
        Ok((*obj).clone())
    }

    /// Create a reusable delta-caching reader state for repeated `read_oid_cached` calls.
    pub(crate) fn new_read_cache(&self) -> Result<LocalPackCache, Error> {
        Ok(LocalPackCache {
            pack: Some(self.pack.concurrent_reader()?),
            decode: Default::default(),
            large: None,
            cached: Default::default(),
            order: Default::default(),
            bytes: 0,
        })
    }

    /// Read and authenticate one object by OID while retaining the 16 MiB
    /// decoded delta base cache across calls.
    pub(crate) fn read_oid_cached(
        &self,
        id: Oid,
        cache: &mut LocalPackCache,
    ) -> Result<Object, Error> {
        let entry = self.index.find(id)?.ok_or(Error::MissingObject(id))?;
        let pack = match cache.pack.take() {
            Some(pack) => pack,
            None => self.pack.concurrent_reader()?,
        };
        let mut reader = LocalReader {
            source: self,
            pack,
            decode: std::mem::take(&mut cache.decode),
            large: cache.large.take(),
            cached: std::mem::take(&mut cache.cached),
            order: std::mem::take(&mut cache.order),
            bytes: cache.bytes,
        };
        let res = reader.read(entry.position as usize);
        cache.pack = Some(reader.pack);
        cache.decode = reader.decode;
        cache.large = reader.large;
        cache.cached = reader.cached;
        cache.order = reader.order;
        cache.bytes = reader.bytes;
        Ok((*res?).clone())
    }

    /// Verify the pack trailer once, then traverse every delta tree in parallel
    /// preorder DFS with a bounded ancestor stack (depth <= MAX_DEPTH),
    /// authenticating every object ID and invoking `visit(oid, kind, bytes)`
    /// once per object. Large leaf blobs (>= 1 MiB) are stream-verified in
    /// O(1) memory and pass `&[]` to `visit` (blobs carry no outgoing links).
    pub(crate) fn visit_all<E>(
        &self,
        visit: impl Fn(Oid, ObjectKind, &[u8]) -> Result<(), E> + Sync,
    ) -> Result<(), E>
    where
        E: From<Error> + Send,
    {
        use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

        self.pack.check_trailer()?;
        let count = self.rows.len();
        let mut children = vec![FULL; count];
        let mut siblings = vec![FULL; count];
        let mut roots = Vec::new();
        for (pos, row) in self.rows.iter().enumerate().rev() {
            if row.base == FULL {
                roots.push(pos as u32);
            } else {
                siblings[pos] = std::mem::replace(&mut children[row.base as usize], pos as u32);
            }
        }
        roots.reverse();

        let hash = self.index.kind;
        let next = AtomicUsize::new(0);
        let failed = AtomicBool::new(false);
        let batch = 32usize;
        let workers = if cfg!(unix) && roots.len() >= batch * 2 {
            std::thread::available_parallelism()
                .map_or(1, |n| n.get().min(12).min(roots.len().div_ceil(batch)))
        } else {
            1
        };

        let work = || -> Result<(), E> {
            let mut pack = self.pack.concurrent_reader()?;
            let mut decode = super::DecodeBuffers::default();
            let mut stack: Vec<(usize, Vec<u8>, u32)> = Vec::new();
            loop {
                if failed.load(Ordering::Relaxed) {
                    return Ok(());
                }
                let start = next.fetch_add(batch, Ordering::Relaxed);
                if start >= roots.len() {
                    break;
                }
                let end = roots.len().min(start + batch);
                for &root_u32 in &roots[start..end] {
                    if failed.load(Ordering::Relaxed) {
                        return Ok(());
                    }
                    let root = root_u32 as usize;
                    let row = self.rows[root];
                    let entry = self.index.entry_at(root)?;
                    let id = entry.oid.ok_or(Error::Malformed("missing indexed id"))?;
                    let kind = row.kind.ok_or(Error::Malformed("unresolved delta"))?;
                    if !row.is_base && kind == ObjectKind::Blob && row.size >= 1024 * 1024 {
                        let (_, _, size, _) = pack
                            .verify_raw_base_streaming(entry, id, 0, false, &mut decode)?
                            .ok_or(Error::Malformed("expected blob"))?;
                        if size != row.size {
                            return Err(Error::Malformed("pack record changed").into());
                        }
                        visit(id, ObjectKind::Blob, &[])?;
                        continue;
                    }
                    let (header, data) = pack.read(entry, &mut decode, None)?;
                    if !matches!(header, Kind::Object(actual) if actual == kind)
                        || data.len() != row.size as usize
                    {
                        return Err(Error::Malformed("pack record changed").into());
                    }
                    if object_id(hash, kind, &data)? != id {
                        return Err(Error::HashMismatch(id).into());
                    }
                    visit(id, kind, &data)?;
                    let first_child = children[root];
                    if first_child != FULL {
                        stack.clear();
                        stack.push((root, data, first_child));
                        while let Some(top) = stack.last_mut() {
                            let child_u32 = top.2;
                            if child_u32 == FULL {
                                stack.pop();
                                continue;
                            }
                            let child = child_u32 as usize;
                            top.2 = siblings[child];
                            let parent_pos = top.0;
                            let child_row = self.rows[child];
                            let child_entry = self.index.entry_at(child)?;
                            let child_id = child_entry
                                .oid
                                .ok_or(Error::Malformed("missing indexed id"))?;
                            let (header, delta_bytes) =
                                pack.read(child_entry, &mut decode, None)?;
                            let valid = match header {
                                Kind::Offset(offset) => {
                                    self.index.offset_at_order(parent_pos) == offset
                                }
                                Kind::Reference(oid) => {
                                    self.index.entry_at(parent_pos)?.oid == Some(oid)
                                }
                                Kind::Object(_) => false,
                            };
                            if !valid || delta_bytes.len() != child_row.size as usize {
                                return Err(Error::Malformed("pack record changed").into());
                            }
                            let child_data = apply_delta_bounded(
                                &top.1,
                                &delta_bytes,
                                object_limit_for_kind(kind),
                            )?;
                            if object_id(hash, kind, &child_data)? != child_id {
                                return Err(Error::HashMismatch(child_id).into());
                            }
                            visit(child_id, kind, &child_data)?;
                            let grand = children[child];
                            if grand != FULL {
                                stack.push((child, child_data, grand));
                            }
                        }
                    }
                }
            }
            Ok(())
        };

        std::thread::scope(|scope| {
            let mut handles = Vec::new();
            for _ in 1..workers {
                handles.push(
                    std::thread::Builder::new()
                        .spawn_scoped(scope, || {
                            let res = work();
                            if res.is_err() {
                                failed.store(true, Ordering::Relaxed);
                            }
                            (res, crate::store::hotpath_counters())
                        })
                        .map_err(Error::from)?,
                );
            }
            let main_res = work();
            if main_res.is_err() {
                failed.store(true, Ordering::Relaxed);
            }
            let mut first_err = main_res.err();
            for handle in handles {
                let (res, counters) = handle
                    .join()
                    .map_err(|_| Error::Malformed("pack reader failed"))?;
                crate::store::add_scan_work(&counters);
                if first_err.is_none()
                    && let Err(err) = res
                {
                    first_err = Some(err);
                }
            }
            match first_err {
                Some(err) => Err(err),
                None => Ok(()),
            }
        })
    }

    /// Walk each delta tree in preorder, including through unselected
    /// ancestors. Only selected records and bases needed to reconstruct
    /// them are inflated. Uses a zero-HashMap, zero-Rc ancestor stack with
    /// reused per-worker decode buffers to avoid allocator churn.
    fn verify_selected(&self, selected: impl Fn(usize, &LocalRow) -> bool) -> Result<usize, Error> {
        use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

        let count = self.rows.len();
        let mut need = vec![false; count];
        let mut selected_count = 0usize;
        for (pos, row) in self.rows.iter().enumerate() {
            if selected(pos, row) {
                selected_count += 1;
                need[pos] = true;
            }
        }
        if selected_count == 0 {
            return Ok(0);
        }
        if selected_count < count {
            for pos in 0..count {
                if need[pos] {
                    let mut cur = self.rows[pos].base;
                    while cur != FULL && !need[cur as usize] {
                        need[cur as usize] = true;
                        cur = self.rows[cur as usize].base;
                    }
                }
            }
        }
        let mut children = vec![FULL; count];
        let mut siblings = vec![FULL; count];
        let mut sub_size = vec![1u32; count];
        let mut roots = Vec::new();
        if selected_count == count {
            for (pos, row) in self.rows.iter().enumerate().rev() {
                if row.base == FULL {
                    roots.push(pos as u32);
                } else {
                    let b = row.base as usize;
                    siblings[pos] = std::mem::replace(&mut children[b], pos as u32);
                    sub_size[b] = sub_size[b].saturating_add(sub_size[pos]);
                }
            }
        } else {
            for (pos, row) in self.rows.iter().enumerate().rev() {
                if !need[pos] {
                    continue;
                }
                if row.base == FULL {
                    roots.push(pos as u32);
                } else {
                    let b = row.base as usize;
                    siblings[pos] = std::mem::replace(&mut children[b], pos as u32);
                    sub_size[b] = sub_size[b].saturating_add(sub_size[pos]);
                }
            }
        }
        drop(need);
        // Schedule largest delta trees first (LPT) so multi-hundred-object blob/tree
        // chains spread evenly across all workers instead of straggling on one core.
        roots.sort_unstable_by(|&a, &b| sub_size[b as usize].cmp(&sub_size[a as usize]));
        let heavy_end = roots.partition_point(|&r| sub_size[r as usize] > 8);
        drop(sub_size);

        let hash = self.index.kind;
        let whole_pack = self.pack.windows.whole_pack_slice();
        let pack_end = self.pack.end;
        let next_heavy = AtomicUsize::new(0);
        let next_light = AtomicUsize::new(heavy_end);
        let failed = AtomicBool::new(false);
        let light_batch = 64usize;
        let total_units = heavy_end + (roots.len() - heavy_end).div_ceil(light_batch);
        let workers = if cfg!(unix) && selected_count >= 256 && total_units >= 2 {
            std::thread::available_parallelism().map_or(1, |n| n.get().min(12).min(total_units))
        } else {
            1
        };

        let verify_root = |root: usize,
                           pack: &mut Option<super::Pack>,
                           decode: &mut super::DecodeBuffers,
                           stack: &mut Vec<(usize, Vec<u8>, u32)>,
                           free_bufs: &mut Vec<Vec<u8>>,
                           scratch: &mut Vec<u8>,
                           delta_buf: &mut Vec<u8>,
                           leaf_buf: &mut Vec<u8>|
         -> Result<(), Error> {
            let row = self.rows[root];
            let kind = row.kind.ok_or(Error::Malformed("unresolved delta"))?;
            let first_child = children[root];
            if first_child == FULL && kind == ObjectKind::Blob && row.size >= 1024 * 1024 {
                let entry = self.index.entry_at(root)?;
                let id = entry.oid.ok_or(Error::Malformed("missing indexed id"))?;
                let p = match pack.as_mut() {
                    Some(p) => p,
                    None => pack.insert(self.pack.concurrent_reader()?),
                };
                let (_, _, size, _) = p
                    .verify_raw_base_streaming(entry, id, 0, false, decode)?
                    .ok_or(Error::Malformed("expected blob"))?;
                if size != row.size {
                    return Err(Error::Malformed("pack record changed"));
                }
                return Ok(());
            }
            let id = if let Some(bytes) = whole_pack {
                let offset = self.index.offset_at_order(root);
                let rec_end = self.index.offset_at_order_end(root, pack_end);
                let slice = bytes
                    .get(offset as usize..rec_end as usize)
                    .ok_or(Error::Malformed("pack record bounds"))?;
                let crc = self.index.crc_at_order(root)?;
                super::Pack::bump_record_read();
                if crc32fast::hash(slice) != crc {
                    return Err(Error::Checksum("pack entry"));
                }
                let size = row.size as usize;
                if size > object_limit_for_kind(kind) {
                    return Err(Error::Limit("object size"));
                }
                let rest = slice
                    .get(usize::from(row.header_len)..)
                    .ok_or(Error::Malformed("pack record header"))?;
                decode.inflate_bytes_into(rest, size, scratch)?;
                self.index.oid_at_order(root)?
            } else {
                let entry = self.index.entry_at(root)?;
                let id = entry.oid.ok_or(Error::Malformed("missing indexed id"))?;
                let p = match pack.as_mut() {
                    Some(p) => p,
                    None => pack.insert(self.pack.concurrent_reader()?),
                };
                let header = p.read_into(entry, decode, None, scratch)?;
                if !matches!(header, Kind::Object(actual) if actual == kind)
                    || scratch.len() != row.size as usize
                {
                    return Err(Error::Malformed("pack record changed"));
                }
                id
            };
            if object_id(hash, kind, scratch)? != id {
                return Err(Error::HashMismatch(id));
            }
            if first_child != FULL {
                let root_data = std::mem::take(scratch);
                stack.clear();
                stack.push((root, root_data, first_child));
                while let Some(top) = stack.last_mut() {
                    let child_u32 = top.2;
                    if child_u32 == FULL {
                        if let Some((_, mut popped, _)) = stack.pop()
                            && popped.capacity() <= 256 * 1024
                        {
                            popped.clear();
                            if scratch.capacity() < popped.capacity() {
                                let old = std::mem::replace(scratch, popped);
                                if old.capacity() > 0 && free_bufs.len() < 16 {
                                    free_bufs.push(old);
                                }
                            } else if free_bufs.len() < 16 {
                                free_bufs.push(popped);
                            }
                        }
                        continue;
                    }
                    let child = child_u32 as usize;
                    top.2 = siblings[child];
                    let parent_pos = top.0;
                    let child_row = self.rows[child];
                    let child_id = if let Some(bytes) = whole_pack {
                        let offset = self.index.offset_at_order(child);
                        let rec_end = self.index.offset_at_order_end(child, pack_end);
                        let slice = bytes
                            .get(offset as usize..rec_end as usize)
                            .ok_or(Error::Malformed("pack record bounds"))?;
                        let crc = self.index.crc_at_order(child)?;
                        super::Pack::bump_record_read();
                        if crc32fast::hash(slice) != crc {
                            return Err(Error::Checksum("pack entry"));
                        }
                        let rest = slice
                            .get(usize::from(child_row.header_len)..)
                            .ok_or(Error::Malformed("pack record header"))?;
                        decode.inflate_bytes_into(rest, child_row.size as usize, delta_buf)?;
                        self.index.oid_at_order(child)?
                    } else {
                        let child_entry = self.index.entry_at(child)?;
                        let child_id = child_entry
                            .oid
                            .ok_or(Error::Malformed("missing indexed id"))?;
                        let p = match pack.as_mut() {
                            Some(p) => p,
                            None => pack.insert(self.pack.concurrent_reader()?),
                        };
                        let header = p.read_into(child_entry, decode, None, delta_buf)?;
                        let valid = match header {
                            Kind::Offset(offset) => {
                                self.index.offset_at_order(parent_pos) == offset
                            }
                            Kind::Reference(oid) => self.index.oid_at_order(parent_pos)? == oid,
                            Kind::Object(_) => false,
                        };
                        if !valid || delta_buf.len() != child_row.size as usize {
                            return Err(Error::Malformed("pack record changed"));
                        }
                        child_id
                    };
                    let grand = children[child];
                    if grand == FULL {
                        apply_delta_bounded_into(
                            &top.1,
                            delta_buf,
                            object_limit_for_kind(kind),
                            leaf_buf,
                        )?;
                        if object_id(hash, kind, leaf_buf)? != child_id {
                            return Err(Error::HashMismatch(child_id));
                        }
                        if leaf_buf.capacity() > 1024 * 1024 {
                            *leaf_buf = Vec::new();
                        }
                    } else {
                        let mut child_data = free_bufs.pop().unwrap_or_default();
                        apply_delta_bounded_into(
                            &top.1,
                            delta_buf,
                            object_limit_for_kind(kind),
                            &mut child_data,
                        )?;
                        if object_id(hash, kind, &child_data)? != child_id {
                            return Err(Error::HashMismatch(child_id));
                        }
                        stack.push((child, child_data, grand));
                    }
                }
            }
            if scratch.capacity() > 1024 * 1024 {
                *scratch = Vec::new();
            }
            if delta_buf.capacity() > 1024 * 1024 {
                *delta_buf = Vec::new();
            }
            Ok(())
        };

        let work = || -> Result<(), Error> {
            let mut pack: Option<super::Pack> = None;
            let mut decode = super::DecodeBuffers::default();
            let mut stack: Vec<(usize, Vec<u8>, u32)> = Vec::new();
            let mut free_bufs: Vec<Vec<u8>> = Vec::with_capacity(16);
            let mut scratch = Vec::new();
            let mut delta_buf = Vec::new();
            let mut leaf_buf = Vec::new();
            loop {
                if failed.load(Ordering::Relaxed) {
                    return Ok(());
                }
                let hi = next_heavy.fetch_add(1, Ordering::Relaxed);
                if hi < heavy_end {
                    verify_root(
                        roots[hi] as usize,
                        &mut pack,
                        &mut decode,
                        &mut stack,
                        &mut free_bufs,
                        &mut scratch,
                        &mut delta_buf,
                        &mut leaf_buf,
                    )?;
                    continue;
                }
                let start = next_light.fetch_add(light_batch, Ordering::Relaxed);
                if start >= roots.len() {
                    break;
                }
                let end = roots.len().min(start + light_batch);
                for &root_u32 in &roots[start..end] {
                    if failed.load(Ordering::Relaxed) {
                        return Ok(());
                    }
                    verify_root(
                        root_u32 as usize,
                        &mut pack,
                        &mut decode,
                        &mut stack,
                        &mut free_bufs,
                        &mut scratch,
                        &mut delta_buf,
                        &mut leaf_buf,
                    )?;
                }
            }
            Ok(())
        };

        std::thread::scope(|scope| {
            let mut handles = Vec::new();
            for _ in 1..workers {
                handles.push(
                    std::thread::Builder::new()
                        .spawn_scoped(scope, || {
                            let res = work();
                            if res.is_err() {
                                failed.store(true, Ordering::Relaxed);
                            }
                            (res, crate::store::hotpath_counters())
                        })
                        .map_err(Error::from)?,
                );
            }
            let main_res = work();
            if main_res.is_err() {
                failed.store(true, Ordering::Relaxed);
            }
            let mut first_err = main_res.err();
            for handle in handles {
                let (res, counters) = handle
                    .join()
                    .map_err(|_| Error::Malformed("pack reader failed"))?;
                crate::store::add_scan_work(&counters);
                if first_err.is_none()
                    && let Err(err) = res
                {
                    first_err = Some(err);
                }
            }
            match first_err {
                Some(err) => Err(err),
                None => Ok(selected_count),
            }
        })
    }

    pub(crate) fn chain_counts(&self) -> BTreeMap<u8, usize> {
        let mut counts = [0usize; MAX_DEPTH as usize + 1];
        for row in &self.rows {
            counts[usize::from(row.depth)] += 1;
        }
        counts
            .into_iter()
            .enumerate()
            .filter_map(|(depth, n)| (n > 0).then_some((depth as u8, n)))
            .collect()
    }

    pub(crate) fn records(&self) -> impl Iterator<Item = Result<PackRecord, Error>> + '_ {
        self.rows.iter().enumerate().map(|(pos, row)| {
            let entry = self.index.entry_at(pos)?;
            let delta = if row.base == FULL {
                None
            } else {
                let base = self.index.entry_at(row.base as usize)?;
                Some((
                    base.oid.ok_or(Error::Malformed("missing base id"))?,
                    row.depth,
                ))
            };
            Ok(PackRecord {
                id: entry.oid.ok_or(Error::Malformed("missing indexed id"))?,
                crc: entry.crc.ok_or(Error::Malformed("missing indexed CRC"))?,
                kind: row.kind.ok_or(Error::Malformed("unresolved delta"))?,
                offset: entry.offset,
                packed_size: self.pack.record_len(entry)?,
                size: row.size as usize,
                delta,
            })
        })
    }
}

pub(crate) struct LocalPackCache {
    pack: Option<super::Pack>,
    decode: super::DecodeBuffers,
    large: Option<(usize, Rc<Object>)>,
    cached: HashMap<usize, Rc<Object>>,
    order: VecDeque<usize>,
    bytes: usize,
}

struct LocalReader<'a> {
    source: &'a LocalPack,
    pack: super::Pack,
    decode: super::DecodeBuffers,
    // A single large delta predecessor lets a physical chain advance
    // without caching the entire chain or replaying it for each child.
    large: Option<(usize, Rc<Object>)>,
    cached: HashMap<usize, Rc<Object>>,
    order: VecDeque<usize>,
    bytes: usize,
}

impl LocalReader<'_> {
    fn read(&mut self, pos: usize) -> Result<Rc<Object>, Error> {
        self.read_with_capacity(pos, 16 * 1024 * 1024)
    }

    fn read_with_capacity(&mut self, pos: usize, capacity: usize) -> Result<Rc<Object>, Error> {
        // Follow only ordinals to the nearest cached ancestor. In particular,
        // don't keep a stack of up to MAX_DEPTH oversized delta payloads.
        let mut chain = [0usize; MAX_DEPTH as usize + 1];
        let mut len = 0;
        let mut at = pos;
        let mut base = loop {
            if let Some((key, object)) = &self.large
                && *key == at
            {
                break Some(object.clone());
            }
            if let Some(object) = self.cached.get(&at) {
                break Some(object.clone());
            }
            chain[len] = at;
            len += 1;
            let parent = self.source.rows[at].base;
            if parent == FULL {
                break None;
            }
            at = parent as usize;
        };
        for &at in chain[..len].iter().rev() {
            let row = self.source.rows[at];
            let entry = self.source.index.entry_at(at)?;
            let id = entry.oid.ok_or(Error::Malformed("missing indexed id"))?;
            let (header, data) = self.pack.read(entry, &mut self.decode, None)?;
            let kind = row.kind.ok_or(Error::Malformed("unresolved delta"))?;
            let valid = match header {
                Kind::Object(actual) => row.base == FULL && kind == actual,
                Kind::Offset(offset) => {
                    row.base != FULL
                        && self.source.index.offset_at_order(row.base as usize) == offset
                }
                Kind::Reference(oid) => {
                    row.base != FULL
                        && self.source.index.entry_at(row.base as usize)?.oid == Some(oid)
                }
            };
            if !valid || data.len() != row.size as usize {
                return Err(Error::Malformed("pack record changed"));
            }
            let data = match base.take() {
                None => data,
                Some(parent) => {
                    apply_delta_bounded(&parent.data, &data, object_limit_for_kind(kind))?
                }
            };
            let object = Rc::new(Object { kind, data });
            crate::store::loose::verify(id, &object)?;
            // A leaf will never be requested as an ancestor. In a wide
            // fan-out retaining leaves evicts the very base they share.
            if !row.is_base {
                return Ok(object);
            }
            let size = object.data.capacity();
            if size <= capacity {
                while self.bytes + size > capacity || self.order.len() >= 8192 {
                    let key = self
                        .order
                        .pop_front()
                        .ok_or(Error::Malformed("delta cache"))?;
                    if let Some(old) = self.cached.remove(&key) {
                        self.bytes -= old.data.capacity();
                    }
                }
                self.bytes += size;
                self.order.push_back(at);
                self.cached.insert(at, object.clone());
            } else {
                self.large = Some((at, object.clone()));
            }
            base = Some(object);
        }
        base.ok_or(Error::Malformed("missing delta base"))
    }
}

/// Map the authenticated, sorted name table to physical ordinals. Keep a
/// narrow prefix directory instead of a second hash table of full OIDs.
struct Positions<'a> {
    index: &'a super::Index,
    by_name: Vec<u32>,
    buckets: Vec<u32>,
    shift: u32,
}

impl<'a> Positions<'a> {
    fn new(index: &'a super::Index) -> Self {
        let count = index.object_count();
        let buckets = count.next_power_of_two().max(256) / 4;
        let shift = 32 - buckets.ilog2();
        let mut starts = Vec::with_capacity(buckets + 1);
        for (i, name) in index
            .raw_oids()
            .chunks_exact(index.kind.byte_len())
            .enumerate()
        {
            let slot = Self::prefix(name) >> shift;
            if slot as usize >= starts.len() {
                starts.resize(slot as usize + 1, i as u32);
            }
        }
        starts.resize(buckets + 1, count as u32);
        let mut by_name = vec![0; count];
        for (pos, &row) in index.by_offset.iter().enumerate() {
            by_name[row as usize] = pos as u32;
        }
        Self {
            index,
            by_name,
            buckets: starts,
            shift,
        }
    }

    fn prefix(name: &[u8]) -> u32 {
        u32::from_be_bytes([name[0], name[1], name[2], name[3]])
    }

    fn get(&self, id: Oid) -> Result<u32, Error> {
        let bucket = (Self::prefix(id.as_bytes()) >> self.shift) as usize;
        let mut lo = self.buckets[bucket] as usize;
        let mut hi = self.buckets[bucket + 1] as usize;
        let width = self.index.kind.byte_len();
        let ids = self.index.raw_oids();
        while lo < hi {
            let mid = (lo + hi) / 2;
            match ids[mid * width..][..width].cmp(id.as_bytes()) {
                std::cmp::Ordering::Equal => return Ok(self.by_name[mid]),
                std::cmp::Ordering::Less => lo = mid + 1,
                std::cmp::Ordering::Greater => hi = mid,
            }
        }
        Err(Error::MissingObject(id))
    }
}

#[derive(Default)]
struct TreeBatch {
    next: Vec<u32>,
    // Adjacent revisions of a directory repeat most of their entries.
    recent: Vec<Option<(Oid, u32)>>,
}

impl TreeBatch {
    fn lookup(&mut self, positions: &Positions<'_>, id: Oid) -> Result<u32, Error> {
        if self.recent.is_empty() {
            self.recent.resize(8192, None);
        }
        let slot = &mut self.recent[Positions::prefix(id.as_bytes()) as usize & 8191];
        if let Some((key, pos)) = *slot
            && key == id
        {
            return Ok(pos);
        }
        let pos = positions.get(id)?;
        *slot = Some((id, pos));
        Ok(pos)
    }
}

const EXCLUDED: u8 = 1;
const INCLUDED: u8 = 2;

impl LocalPack {
    /// A bitmap supplies membership, never object integrity. Keep the
    /// selection in ordinal space and authenticate it just like a graph walk.
    pub(crate) fn bitmap_selection(
        &self,
        objects: Vec<(ObjectKind, Oid)>,
    ) -> Result<Vec<u8>, Error> {
        if !self.pack.verified {
            self.pack.check_trailer()?;
        }
        let mut selected = vec![0; self.rows.len()];
        let mut mark = |pos: usize, expected| {
            let actual = self.rows[pos]
                .kind
                .ok_or(Error::Malformed("missing pack kind"))?;
            if actual != expected {
                return Err(Error::UnexpectedKind { expected, actual });
            }
            selected[pos] = INCLUDED;
            Ok(())
        };
        if objects.len() * 8 >= self.rows.len()
            && objects
                .windows(2)
                .all(|p| p[0].1.as_bytes() < p[1].1.as_bytes())
        {
            // A dense bitmap in name order needs only a merge and the
            // inverse of the already validated physical permutation.
            let mut inverse = vec![0u32; self.rows.len()];
            for (pos, &row) in self.index.by_offset.iter().enumerate() {
                inverse[row as usize] = pos as u32;
            }
            let mut names = self
                .index
                .raw_oids()
                .chunks_exact(self.index.kind.byte_len())
                .zip(inverse);
            for (expected, id) in objects {
                let (name, pos) = names
                    .find(|(name, _)| *name >= id.as_bytes())
                    .ok_or(Error::MissingObject(id))?;
                if name != id.as_bytes() {
                    return Err(Error::MissingObject(id));
                }
                mark(pos as usize, expected)?;
            }
        } else {
            let positions = Positions::new(&self.index);
            for (expected, id) in objects {
                mark(positions.get(id)? as usize, expected)?;
            }
        }
        self.verify_selected(|pos, _| selected[pos] == INCLUDED)?;
        Ok(selected)
    }

    /// Walk exclusions first. An ordinal is claimed before queueing it, so
    /// overlapping tips and reused subtrees cost one expansion each. Blobs
    /// are leaves and are authenticated in delta dependency order.
    pub(crate) fn reachable(
        &self,
        positive: &[Oid],
        negative: &[Oid],
        omit_blobs: bool,
        links: impl Fn(&Object) -> Result<Vec<(Oid, ObjectKind)>, crate::Error>,
    ) -> Result<Vec<u8>, crate::Error> {
        use rgit_kernel::tree::TreeMode;
        use std::sync::atomic::{AtomicU8, Ordering::Relaxed};
        self.pack.check_trailer()?;
        let positions = Positions::new(&self.index);
        let marked: Vec<_> = (0..self.rows.len()).map(|_| AtomicU8::new(0)).collect();
        // A negative commit excludes its ancestry, but only the parents
        // adjacent to selected commits exclude their trees. Delay claiming
        // positive trees until those boundary parents have been discovered.
        let mut boundary = std::collections::BTreeSet::new();
        let mut omit = Vec::new();
        let mut include = Vec::new();
        let claim = |pos: u32, mark: u8| {
            let seen = &marked[pos as usize];
            seen.load(Relaxed) == 0 && seen.compare_exchange(0, mark, Relaxed, Relaxed).is_ok()
        };
        let kind_at = |pos: u32| {
            self.rows[pos as usize]
                .kind
                .ok_or(Error::Malformed("missing pack kind"))
        };
        for (roots, mark, trees) in [
            (negative, EXCLUDED, &mut omit),
            (positive, INCLUDED, &mut include),
        ] {
            let mut reader = self.reader()?;
            let mut stack = Vec::new();
            for &id in roots {
                let pos = positions.get(id)?;
                if kind_at(pos)? == ObjectKind::Tree {
                    trees.push(pos);
                } else if claim(pos, mark) && kind_at(pos)? != ObjectKind::Blob {
                    stack.push(pos);
                }
            }
            while let Some(pos) = stack.pop() {
                let object = reader.read(pos as usize)?;
                crate::store::count_work(|w| w.odb_frontier_visits += 1);
                for (id, kind) in links(&object)? {
                    if kind == ObjectKind::Tree
                        && mark == EXCLUDED
                        && object.kind == ObjectKind::Commit
                    {
                        continue;
                    }
                    let child = positions.get(id)?;
                    let actual = kind_at(child)?;
                    if actual != kind {
                        return Err(Error::UnexpectedKind {
                            expected: kind,
                            actual,
                        }
                        .into());
                    }
                    if kind == ObjectKind::Tree {
                        trees.push(child);
                    } else if claim(child, mark) {
                        if kind != ObjectKind::Blob {
                            stack.push(child);
                        }
                    } else if mark == INCLUDED
                        && object.kind == ObjectKind::Commit
                        && kind == ObjectKind::Commit
                        && marked[child as usize].load(Relaxed) == EXCLUDED
                    {
                        boundary.insert(child);
                    }
                }
            }
        }
        if !boundary.is_empty() {
            let mut reader = self.reader()?;
            for pos in boundary {
                let commit = reader.read(pos as usize)?;
                for (id, kind) in links(&commit)? {
                    if kind == ObjectKind::Tree {
                        let pos = positions.get(id)?;
                        let actual = kind_at(pos)?;
                        if actual != kind {
                            return Err(Error::UnexpectedKind {
                                expected: kind,
                                actual,
                            }
                            .into());
                        }
                        omit.push(pos);
                    }
                }
            }
        }
        for (mut trees, mark) in [(omit, EXCLUDED), (include, INCLUDED)] {
            trees.retain(|&pos| claim(pos, mark));
            while !trees.is_empty() {
                trees.sort_unstable();
                crate::store::count_work(|w| w.rev_list_tree_reads += trees.len());
                let batches =
                    self.parallel(trees.len(), 2048, |reader, i, batch: &mut TreeBatch| {
                        let tree = reader.read(trees[i] as usize)?;
                        let entries = crate::inspection::decode_tree(&tree.data, self.index.kind)
                            .map_err(Error::Filesystem)?;
                        for entry in entries {
                            let kind = match entry.mode {
                                TreeMode::Gitlink => continue,
                                TreeMode::Tree => ObjectKind::Tree,
                                TreeMode::File | TreeMode::Executable | TreeMode::Symlink => {
                                    ObjectKind::Blob
                                }
                            };
                            if omit_blobs && kind == ObjectKind::Blob {
                                continue;
                            }
                            let pos = batch.lookup(&positions, entry.oid)?;
                            let actual = kind_at(pos)?;
                            if actual != kind {
                                return Err(Error::UnexpectedKind {
                                    expected: kind,
                                    actual,
                                });
                            }
                            if claim(pos, mark) && kind == ObjectKind::Tree {
                                batch.next.push(pos);
                            }
                        }
                        Ok(())
                    })?;
                trees.clear();
                for batch in batches {
                    trees.extend(batch.next);
                }
            }
        }
        drop(positions);
        let selected: Vec<_> = marked.into_iter().map(AtomicU8::into_inner).collect();
        let blobs = self.verify_selected(|pos, row| {
            selected[pos] == INCLUDED && row.kind == Some(ObjectKind::Blob)
        })?;
        crate::store::count_work(|w| w.rev_list_blob_reads += blobs);
        Ok(selected)
    }

    pub(crate) fn selected_count(selected: &[u8]) -> usize {
        selected.iter().filter(|&&v| v == INCLUDED).count()
    }

    /// Both selection paths authenticate every selected object on the
    /// same immutable bytes. For stdout without an output index, copy
    /// consecutive records together and rewrite only OFS base headers.
    /// Decline before writing if any dependency needs re-encoding.
    pub(crate) fn stream_snapshot(
        &self,
        selected: &[u8],
        offsets: bool,
        output: &mut impl io::Write,
        limit: u64,
    ) -> Result<bool, Error> {
        let Some(bytes) = self.pack.windows.whole_pack_slice() else {
            return Ok(false);
        };
        let mut all_selected = true;
        for (pos, row) in self.rows.iter().enumerate() {
            if selected[pos] != INCLUDED {
                all_selected = false;
                continue;
            }
            if row.base != FULL
                && (row.base as usize >= pos
                    || selected[row.base as usize] != INCLUDED
                    || row.depth > super::write::MAX_DEPTH)
            {
                return Ok(false);
            }
        }
        if offsets {
            if !all_selected {
                return Ok(false);
            }
            if self.pack.end > limit {
                return Err(Error::Limit("pack size"));
            }
            output.write_all(&bytes[PACK_HEADER as usize..self.pack.end as usize])?;
            return Ok(true);
        }
        let mut written = PACK_HEADER;
        let width = self.index.kind.byte_len();
        let est_cap = (self.pack.end as usize)
            .saturating_sub(PACK_HEADER as usize)
            .saturating_add(self.rows.len().saturating_mul(width));
        let mut out_buf = Vec::with_capacity(est_cap.min(16 * 1024 * 1024));
        let mut emit = |part: &[u8]| -> Result<(), Error> {
            written = written
                .checked_add(part.len() as u64)
                .filter(|&end| end <= limit)
                .ok_or(Error::Limit("pack size"))?;
            if out_buf.len() + part.len() > 16 * 1024 * 1024 {
                output.write_all(&out_buf)?;
                out_buf.clear();
            }
            out_buf.extend_from_slice(part);
            Ok(())
        };
        let mut start = PACK_HEADER as usize;
        let mut header = Vec::with_capacity(48);
        for (pos, row) in self.rows.iter().enumerate() {
            let at = self.index.offset_at_order(pos) as usize;
            if selected[pos] != INCLUDED {
                if start < at {
                    emit(&bytes[start..at])?;
                }
                start = self.index.offset_at_order_end(pos, self.pack.end) as usize;
            } else if row.base != FULL && (bytes[at] >> 4) & 7 == 6 {
                if start < at {
                    emit(&bytes[start..at])?;
                }
                let mut record = &bytes[at..];
                let (_, size) = read_header(&mut record, at as u64, self.index.kind)?;
                start = bytes.len() - record.len();
                let base = self.index.row_at_order(row.base as usize);
                header.clear();
                object_header(&mut header, 7, size);
                header.extend_from_slice(self.index.oid_at_row(base)?.as_bytes());
                emit(&header)?;
            }
        }
        emit(&bytes[start..self.pack.end as usize])?;
        if !out_buf.is_empty() {
            output.write_all(&out_buf)?;
        }
        Ok(true)
    }

    /// Reuse authenticated records in physical order. A cut or forward
    /// dependency becomes a full object. Build the new index directly in
    /// source OID order without per-object BTreeMap nodes or an OID sort.
    pub(crate) fn emit(
        &self,
        selected: &[u8],
        mut writer: super::write::PackWriter<super::PackStream<&mut dyn io::Write>>,
        limit: Option<u32>,
        reverse: bool,
        build_index: bool,
    ) -> Result<LocalOutput, crate::Error> {
        let mut reader = self.reader()?;
        let mut bytes = Vec::new();
        let mut offsets = vec![0u64; self.rows.len()];
        let mut crcs = if build_index {
            vec![0u32; self.rows.len()]
        } else {
            Vec::new()
        };
        let mut depths = vec![0u8; self.rows.len()];
        for (pos, row) in self.rows.iter().enumerate() {
            if selected[pos] != INCLUDED {
                continue;
            }
            let entry = self.index.entry_at(pos)?;
            let len = reader.pack.record_len(entry)?;
            let reused = if row.base == FULL && len > 1024 * 1024 {
                Some(
                    writer
                        .emit_reused_stream(len, |out| reader.pack.stream_raw_record(entry, out))?,
                )
            } else {
                let record = reader.pack.read_compressed(entry, &mut bytes)?;
                let parent = row.base as usize;
                let base = if parent < pos && offsets[parent] != 0 {
                    let id = self
                        .index
                        .entry_at(parent)?
                        .oid
                        .ok_or(Error::Malformed("missing base id"))?;
                    Some((id, offsets[parent], depths[parent]))
                } else {
                    None
                };
                writer.emit_reused(&record, base)?
            };
            let (offset, crc, depth) = match reused {
                Some(result) => result,
                None => writer.emit_base(&*reader.read(pos)?)?,
            };
            offsets[pos] = offset;
            if build_index {
                crcs[pos] = crc;
            }
            depths[pos] = depth;
        }
        drop(reader);
        drop(depths);
        let (stream, _, _) = writer.finish()?;
        let hash = stream.finish()?;
        if !build_index {
            return Ok(LocalOutput {
                hash,
                index: Vec::new(),
                reverse: None,
            });
        }
        let count = Self::selected_count(selected);
        let width = hash.kind().byte_len();
        let start = 8 + super::FANOUT_SIZE;
        let cutoff = u64::from(limit.unwrap_or(super::LARGE - 1).min(super::LARGE - 1));
        let large = offsets.iter().filter(|&&offset| offset > cutoff).count();
        let mut index = Vec::with_capacity(super::index_size(hash.kind(), count, large)?);
        index.extend_from_slice(b"\xfftOc\0\0\0\x02");
        index.resize(start, 0);
        let mut order = vec![0u32; self.rows.len()];
        let mut next = 0u32;
        for (pos, &row) in self.index.by_offset.iter().enumerate() {
            order[row as usize] = pos as u32;
        }
        let mut rev = reverse.then(|| vec![0; self.rows.len()]);
        for (oid, &pos) in self.index.raw_oids().chunks_exact(width).zip(&order) {
            if offsets[pos as usize] == 0 {
                continue;
            }
            index.extend_from_slice(oid);
            if let Some(rev) = &mut rev {
                rev[pos as usize] = next;
            }
            next += 1;
        }
        let fanout = rgit_kernel::commit_graph::fanout(&index[start..], width)?;
        index[8..start].copy_from_slice(&fanout);
        for &pos in &order {
            if offsets[pos as usize] != 0 {
                index.extend_from_slice(&crcs[pos as usize].to_be_bytes());
            }
        }
        drop(crcs);
        let index = append_offsets(
            hash,
            index,
            order
                .into_iter()
                .map(|pos| offsets[pos as usize])
                .filter(|&n| n != 0),
            limit,
        )?;
        let reverse = rev
            .map(|rows| {
                super::encode_reverse_rows(
                    hash,
                    rows.into_iter()
                        .zip(offsets)
                        .filter_map(|(row, off)| (off != 0).then_some(row)),
                    count,
                    hash.kind(),
                )
            })
            .transpose()?;
        Ok(LocalOutput {
            hash,
            index,
            reverse,
        })
    }
}

pub(crate) struct LocalOutput {
    pub hash: Oid,
    pub index: Vec<u8>,
    pub reverse: Option<Vec<u8>>,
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

/// Encode a v2 pack index directly from an already-sorted, duplicate-free slice
/// of `(oid, offset, crc)` triples without building a per-object `BTreeMap`.
pub(crate) fn encode_index_from_sorted(
    pack_hash: Oid,
    entries: &[(Oid, u64, u32)],
    limit: Option<u32>,
) -> Result<Vec<u8>, Error> {
    let hash = pack_hash.kind();
    let cutoff = limit.unwrap_or(super::LARGE - 1).min(super::LARGE - 1);
    let large = entries
        .iter()
        .filter(|&&(_, offset, _)| offset > u64::from(cutoff))
        .count();
    let mut index = Vec::with_capacity(super::index_size(hash, entries.len(), large)?);
    index.extend_from_slice(b"\xfftOc\0\0\0\x02");
    let start = 8 + super::FANOUT_SIZE;
    index.resize(start, 0);
    for &(id, _, _) in entries {
        index.extend_from_slice(id.as_bytes());
    }
    let fanout = rgit_kernel::commit_graph::fanout(&index[start..], hash.byte_len())?;
    index[8..start].copy_from_slice(&fanout);
    for &(_, _, crc) in entries {
        index.extend_from_slice(&crc.to_be_bytes());
    }
    append_offsets(
        pack_hash,
        index,
        entries.iter().map(|&(_, offset, _)| offset),
        limit,
    )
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

pub(in crate::store) fn object_header(pack: &mut Vec<u8>, kind: u8, mut size: usize) {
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

    fn local_fixture(raw: &[u8], hash: HashKind) -> Result<LocalPack, Error> {
        use std::io::{Seek, Write};
        let index = index_pack_from(raw, raw.len() as u64, hash, || Ok(()), |_| Ok(None))?;
        let mut file = tempfile::tempfile()?;
        file.write_all(raw)?;
        file.rewind()?;
        LocalPack::open(file, index.index, hash)
    }

    #[test]
    fn local_verification_reuses_ancestors_and_streams_full_blobs() -> Result<(), Error> {
        use super::super::{
            PackStream, RECORD_READS, STREAM_VERIFY_CHUNK, VERIFY_STREAM_BYTES,
            VERIFY_STREAM_MAX_SCRATCH, chain_pack,
        };
        use std::io::Write;
        for count in [8, 32, 128] {
            let pack = local_fixture(&chain_pack(count)?, HashKind::Sha1)?;
            RECORD_READS.set(0);
            pack.verify()?;
            assert_eq!(RECORD_READS.get(), usize::from(count));
            // Shrink the regular cache so every record is oversized. Each
            // physical delta chain must still reconstruct each version once.
            let mut reader = pack.reader()?;
            RECORD_READS.set(0);
            for pos in 0..usize::from(count) {
                reader.read_with_capacity(pos, 0)?;
            }
            assert_eq!(RECORD_READS.get(), usize::from(count));
        }
        for hash in [HashKind::Sha1, HashKind::Sha256] {
            for size in [1024 * 1024, 4 * 1024 * 1024] {
                let mut bytes = Vec::new();
                let mut pack = PackStream::start(&mut bytes, hash, 1)?;
                let mut record = Vec::new();
                full_object_header(&mut record, ObjectKind::Blob, size);
                crate::write::object::compress_at(&mut record, &[], &vec![13; size], 1)?;
                pack.write_all(&record)?;
                pack.finish()?;
                let pack = local_fixture(&bytes, hash)?;
                VERIFY_STREAM_MAX_SCRATCH.set(0);
                VERIFY_STREAM_BYTES.set(0);
                RECORD_READS.set(0);
                pack.verify()?;
                assert_eq!(RECORD_READS.get(), 0);
                assert_eq!(VERIFY_STREAM_BYTES.get(), size);
                assert_eq!(VERIFY_STREAM_MAX_SCRATCH.get(), STREAM_VERIFY_CHUNK);
            }
        }
        Ok(())
    }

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
