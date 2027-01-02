use std::io::{BufRead, Read};

use rgit_kernel::oid::ObjectHeader;
use sha2::{Digest, Sha256};
use zlib_rs::{Inflate, InflateFlush, Status};

use super::{Error, HashKind, Oid};
use crate::fsx::Anchor;

use super::odb::{BLOB_OBJECT_LIMIT, Object, limit_for_kind, object_limit_for_kind};

const COMPRESSED_OVERHEAD: usize = 1024 * 1024;
const BLOB_COMPRESSED_LIMIT: usize = BLOB_OBJECT_LIMIT + COMPRESSED_OVERHEAD;
const LOOSE_STREAM_CHUNK: usize = 64 * 1024;

pub(crate) fn read(objects: &Anchor, oid: Oid) -> Result<Option<Object>, Error> {
    read_bounded(objects, oid, None)
}

pub(super) fn read_bounded(
    objects: &Anchor,
    oid: Oid,
    caller_limit: Option<usize>,
) -> Result<Option<Object>, Error> {
    let mut path = oid.to_hex()?;
    path.insert(2, b'/');
    let (file, meta) = match objects.open_read(&path) {
        Ok(entry) => entry,
        Err(crate::Error::Io(err)) if err.kind() == std::io::ErrorKind::NotFound => {
            return Ok(None);
        }
        Err(err) => return Err(err.into()),
    };
    let max_compressed = match caller_limit {
        Some(cap) if cap < BLOB_OBJECT_LIMIT => cap.saturating_add(COMPRESSED_OVERHEAD),
        _ => BLOB_COMPRESSED_LIMIT,
    };
    if meta.len > max_compressed as u64 {
        return Err(Error::Limit("repository file size"));
    }
    let max_inflated = match caller_limit {
        Some(cap) if cap < BLOB_OBJECT_LIMIT => cap.saturating_add(32),
        _ => BLOB_OBJECT_LIMIT.saturating_add(32),
    };
    let mut input =
        std::io::BufReader::with_capacity(LOOSE_STREAM_CHUNK, file.take(max_compressed as u64 + 1));
    let mut hash = Checksum::new(oid.kind());
    let mut header_buf = Vec::new();
    let mut parsed_header: Option<(ObjectHeader, u64)> = None;
    let mut data = Vec::new();
    let compressed_seen = std::cell::Cell::new(0u64);
    inflate_chunks(
        &mut input,
        max_inflated,
        &mut Inflate::new(true, 15),
        &mut vec![0; LOOSE_STREAM_CHUNK],
        |used| compressed_seen.set(compressed_seen.get().saturating_add(used.len() as u64)),
        |mut chunk| {
            hash.update(chunk);
            if parsed_header.is_none() {
                let n = chunk
                    .iter()
                    .position(|&b| b == 0)
                    .map_or(chunk.len(), |i| i + 1);
                if header_buf.len() + n > 32 {
                    return Err(rgit_kernel::KernelError::InvalidObjectHeader.into());
                }
                header_buf.extend_from_slice(&chunk[..n]);
                if !header_buf.ends_with(&[0]) {
                    return Ok(());
                }
                let (header, _) = ObjectHeader::parse(&header_buf)?;
                let kind_limit = limit_for_kind(header.kind, caller_limit);
                if header.size > kind_limit {
                    return Err(Error::Limit("object size"));
                }
                let kind_comp_limit = kind_limit.saturating_add(COMPRESSED_OVERHEAD) as u64;
                if meta.len > kind_comp_limit || compressed_seen.get() > kind_comp_limit {
                    return Err(Error::Limit("repository file size"));
                }
                parsed_header = Some((header, kind_comp_limit));
                chunk = &chunk[n..];
            }
            if let Some((header, kind_comp_limit)) = parsed_header {
                if compressed_seen.get() > kind_comp_limit {
                    return Err(Error::Limit("repository file size"));
                }
                let next_len = data.len().saturating_add(chunk.len());
                if next_len > header.size {
                    return Err(rgit_kernel::KernelError::ObjectLengthMismatch.into());
                }
                data.try_reserve(chunk.len())
                    .map_err(|_| Error::Limit("inflated object allocation"))?;
                data.extend_from_slice(chunk);
            }
            Ok(())
        },
    )?;
    if !input.fill_buf()?.is_empty() {
        return Err(Error::Malformed("trailing zlib data"));
    }
    let (header, kind_comp_limit) = match parsed_header {
        Some(parsed) => parsed,
        None => {
            let header = ObjectHeader::parse(&header_buf)?.0;
            let kind_limit = limit_for_kind(header.kind, caller_limit);
            (
                header,
                kind_limit.saturating_add(COMPRESSED_OVERHEAD) as u64,
            )
        }
    };
    if compressed_seen.get() > kind_comp_limit {
        return Err(Error::Limit("repository file size"));
    }
    if data.len() != header.size {
        return Err(rgit_kernel::KernelError::ObjectLengthMismatch.into());
    }
    if hash.finish()? != oid {
        return Err(Error::HashMismatch(oid));
    }
    Ok(Some(Object {
        kind: header.kind,
        data,
    }))
}

/// Authenticate a loose stream before the caller publishes its private output.
pub(super) fn stream_blob(
    objects: &Anchor,
    oid: Oid,
    out: &mut dyn std::io::Write,
) -> Result<bool, Error> {
    let mut path = oid.to_hex()?;
    path.insert(2, b'/');
    let (file, meta) = match objects.open_read(&path) {
        Ok(opened) => opened,
        Err(crate::Error::Io(err)) if err.kind() == std::io::ErrorKind::NotFound => {
            return Ok(false);
        }
        Err(err) => return Err(err.into()),
    };
    if meta.len > BLOB_COMPRESSED_LIMIT as u64 {
        return Err(Error::Limit("compressed object size"));
    }
    let mut input = std::io::BufReader::with_capacity(
        LOOSE_STREAM_CHUNK,
        file.take(BLOB_COMPRESSED_LIMIT as u64 + 1),
    );
    let mut hash = Checksum::new(oid.kind());
    let mut header = Vec::new();
    let mut size = None;
    let mut emitted = 0usize;
    let total = inflate_chunks(
        &mut input,
        BLOB_OBJECT_LIMIT + 32,
        &mut Inflate::new(true, 15),
        &mut vec![0; LOOSE_STREAM_CHUNK],
        |_| {},
        |mut bytes| {
            hash.update(bytes);
            if size.is_none() {
                let n = bytes
                    .iter()
                    .position(|&b| b == 0)
                    .map_or(bytes.len(), |i| i + 1);
                if header.len() + n > 32 {
                    return Err(Error::Malformed("loose blob header"));
                }
                header.extend_from_slice(&bytes[..n]);
                if !header.ends_with(&[0]) {
                    return Ok(());
                }
                let (parsed, _) = ObjectHeader::parse(&header)?;
                if parsed.kind != super::ObjectKind::Blob {
                    return Err(Error::Malformed("checkout blob"));
                }
                if parsed.size > BLOB_OBJECT_LIMIT {
                    return Err(Error::Limit("object size"));
                }
                size = Some(parsed.size);
                bytes = &bytes[n..];
            }
            if let Some(expected) = size {
                emitted = emitted.saturating_add(bytes.len());
                if emitted > expected {
                    return Err(Error::Malformed("loose blob length"));
                }
            }
            out.write_all(bytes)?;
            Ok(())
        },
    )?;
    if size != Some(total - header.len()) || !input.fill_buf()?.is_empty() {
        return Err(Error::Malformed("loose blob length"));
    }
    if hash.finish()? != oid {
        return Err(Error::HashMismatch(oid));
    }
    super::count_work(|w| {
        w.streamed_blob_bytes = w.streamed_blob_bytes.saturating_add(total - header.len());
    });
    Ok(true)
}

/// Authenticate one physical loose object for fsck. Keep only the header
/// of a blob. A later .gitmodules or lost-found read needs its payload.
pub(crate) fn inspect(objects: &Anchor, path: &[u8], id: Oid) -> Result<Object, Error> {
    let (file, meta) = objects.open_read(path)?;
    let limit = BLOB_COMPRESSED_LIMIT as u64;
    if meta.len > limit {
        return Err(Error::Limit("repository file size"));
    }
    let mut input = std::io::BufReader::with_capacity(LOOSE_STREAM_CHUNK, file.take(limit + 1));
    let mut hash = Checksum::new(id.kind());
    let mut data = Vec::new();
    let mut header = None;
    let mut payload_seen = 0usize;
    let compressed_seen = std::cell::Cell::new(0u64);
    let total = inflate_chunks(
        &mut input,
        BLOB_OBJECT_LIMIT + 32,
        &mut Inflate::new(true, 15),
        &mut vec![0; LOOSE_STREAM_CHUNK],
        |used| compressed_seen.set(compressed_seen.get().saturating_add(used.len() as u64)),
        |chunk| {
            hash.update(chunk);
            if header.is_none() {
                data.extend_from_slice(chunk);
                if data.len() >= 32 || data.contains(&0) {
                    let (parsed, offset) = ObjectHeader::parse(&data)?;
                    let kind_limit = object_limit_for_kind(parsed.kind);
                    if parsed.size > kind_limit {
                        return Err(Error::Limit("object size"));
                    }
                    let kind_comp_limit = (kind_limit + COMPRESSED_OVERHEAD) as u64;
                    if meta.len > kind_comp_limit || compressed_seen.get() > kind_comp_limit {
                        return Err(Error::Limit("repository file size"));
                    }
                    payload_seen = data.len() - offset;
                    if payload_seen > parsed.size {
                        return Err(rgit_kernel::KernelError::ObjectLengthMismatch.into());
                    }
                    if parsed.kind == super::ObjectKind::Blob {
                        data.clear();
                    } else {
                        data.drain(..offset);
                    }
                    header = Some((parsed, offset, kind_comp_limit));
                }
            } else if let Some((parsed, _, kind_comp_limit)) = header {
                if compressed_seen.get() > kind_comp_limit {
                    return Err(Error::Limit("repository file size"));
                }
                payload_seen = payload_seen.saturating_add(chunk.len());
                if payload_seen > parsed.size {
                    return Err(rgit_kernel::KernelError::ObjectLengthMismatch.into());
                }
                if parsed.kind != super::ObjectKind::Blob {
                    data.try_reserve(chunk.len())
                        .map_err(|_| Error::Limit("inflated object allocation"))?;
                    data.extend_from_slice(chunk);
                }
            }
            Ok(())
        },
    )?;
    let (header, offset, kind_comp_limit) =
        header.ok_or(rgit_kernel::KernelError::InvalidObjectHeader)?;
    if compressed_seen.get() > kind_comp_limit {
        return Err(Error::Limit("repository file size"));
    }
    if !input.fill_buf()?.is_empty() {
        return Err(Error::Malformed("trailing zlib data"));
    }
    if total - offset != header.size {
        return Err(rgit_kernel::KernelError::ObjectLengthMismatch.into());
    }
    if hash.finish()? != id {
        return Err(Error::HashMismatch(id));
    }
    if header.kind == super::ObjectKind::Blob {
        super::count_work(|w| {
            w.streamed_blob_bytes = w.streamed_blob_bytes.saturating_add(header.size)
        });
    }
    super::bump_odb_object_read(header.kind);
    Ok(Object {
        kind: header.kind,
        data,
    })
}

pub(crate) enum Checksum {
    Sha1(Box<sha1dc::Hasher>),
    Sha256(Sha256),
}

impl Checksum {
    pub(crate) fn new(kind: HashKind) -> Self {
        match kind {
            HashKind::Sha1 => Self::Sha1(Box::new(sha1dc::Hasher::new())),
            HashKind::Sha256 => Self::Sha256(Sha256::new()),
        }
    }

    pub(crate) fn update(&mut self, bytes: &[u8]) {
        match self {
            Self::Sha1(hash) => hash.update(bytes),
            Self::Sha256(hash) => hash.update(bytes),
        }
    }

    pub(crate) fn finish(self) -> Result<Oid, Error> {
        match self {
            Self::Sha1(hash) => {
                let digest = hash.finalize().map_err(|_| Error::Collision)?;
                Ok(Oid::Sha1(*digest.as_bytes()))
            }
            Self::Sha256(hash) => Ok(Oid::Sha256(hash.finalize().into())),
        }
    }
}

pub(crate) fn checksum(kind: HashKind, mut input: impl Read) -> Result<Oid, Error> {
    let mut hash = Checksum::new(kind);
    let mut buffer = [0; 32 * 1024];
    loop {
        let count = input.read(&mut buffer)?;
        if count == 0 {
            return hash.finish();
        }
        hash.update(&buffer[..count]);
    }
}

pub(super) fn verify(oid: Oid, object: &Object) -> Result<(), Error> {
    if object_id(oid.kind(), object.kind, &object.data)? != oid {
        return Err(Error::HashMismatch(oid));
    }
    Ok(())
}

pub(super) fn object_id(
    kind: HashKind,
    object: super::ObjectKind,
    data: &[u8],
) -> Result<Oid, Error> {
    let header = ObjectHeader {
        kind: object,
        size: data.len(),
    }
    .encode()?;
    match kind {
        HashKind::Sha1 => {
            let mut hash = sha1dc::Hasher::new();
            hash.update(&header);
            hash.update(data);
            let digest = hash.finalize().map_err(|_| Error::Collision)?;
            Ok(Oid::Sha1(*digest.as_bytes()))
        }
        HashKind::Sha256 => {
            let mut hash = Sha256::new();
            hash.update(&header);
            hash.update(data);
            Ok(Oid::Sha256(hash.finalize().into()))
        }
    }
}

/// Inflate exactly one complete zlib stream. The bounded scratch buffer also
/// gives zlib space to finish its trailer when output lands on the limit.
pub(crate) fn inflate(mut input: &[u8], limit: usize) -> Result<Vec<u8>, Error> {
    let output = inflate_stream(&mut input, limit)?;
    if !input.is_empty() {
        return Err(Error::Malformed("trailing zlib data"));
    }
    Ok(output)
}

/// Inflate one stream, leaving any later pack entries unread.
pub(super) fn inflate_stream(input: &mut impl BufRead, limit: usize) -> Result<Vec<u8>, Error> {
    let mut stream = Inflate::new(true, 15);
    let mut scratch = [0; 32 * 1024];
    inflate_buffered(input, limit, &mut stream, &mut scratch)
}

pub(super) fn inflate_buffered(
    input: &mut impl BufRead,
    limit: usize,
    stream: &mut Inflate,
    scratch: &mut [u8],
) -> Result<Vec<u8>, Error> {
    let mut output = Vec::new();
    inflate_chunks(
        input,
        limit,
        stream,
        scratch,
        |_| {},
        |bytes| {
            output
                .try_reserve(bytes.len())
                .map_err(|_| Error::Limit("inflated object allocation"))?;
            output.extend_from_slice(bytes);
            Ok(())
        },
    )?;
    Ok(output)
}

pub(super) fn inflate_chunks(
    input: &mut impl BufRead,
    limit: usize,
    stream: &mut Inflate,
    scratch: &mut [u8],
    mut consumed: impl FnMut(&[u8]),
    mut emit: impl FnMut(&[u8]) -> Result<(), Error>,
) -> Result<usize, Error> {
    let mut total = 0;
    loop {
        let available = (limit - total + 1).min(scratch.len());
        let before = stream.total_in();
        let compressed = input.fill_buf()?;
        let status =
            stream.decompress(compressed, &mut scratch[..available], InflateFlush::NoFlush);
        let read = (stream.total_in() - before) as usize;
        consumed(&compressed[..read]);
        // Consume what zlib read even on failure, so pack recovery can
        // resume at the byte after a stream whose final check failed.
        #[cfg(test)]
        INFLATE_BYTES.set(INFLATE_BYTES.get() + read);
        input.consume(read);
        let status = status.map_err(Error::Inflate)?;
        let written = stream.total_out() as usize - total;
        if written > limit - total {
            return Err(Error::Limit("inflated object size"));
        }
        emit(&scratch[..written])?;
        total += written;
        if status == Status::StreamEnd {
            return Ok(total);
        }
        if read == 0 && written == 0 {
            return Err(Error::Malformed("truncated zlib stream"));
        }
    }
}

#[cfg(test)]
std::thread_local! {pub(crate) static INFLATE_BYTES:std::cell::Cell<usize>=const {std::cell::Cell::new(0)};}
