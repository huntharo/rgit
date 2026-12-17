use std::io::{BufRead, Read};

use rgit_kernel::oid::{ObjectHeader, parse_loose};
use sha2::{Digest, Sha256};
use zlib_rs::{Inflate, InflateFlush, Status};

use super::{Error, HashKind, Oid, read_optional};
use crate::fsx::Anchor;

use super::odb::{OBJECT_LIMIT, Object};

pub(crate) fn read(objects: &Anchor, oid: Oid) -> Result<Option<Object>, Error> {
    read_bounded(objects, oid, OBJECT_LIMIT)
}

pub(super) fn read_bounded(
    objects: &Anchor,
    oid: Oid,
    limit: usize,
) -> Result<Option<Object>, Error> {
    let mut path = oid.to_hex()?;
    path.insert(2, b'/');
    let Some(compressed) = read_optional(objects, &path, limit + 1024 * 1024)? else {
        return Ok(None);
    };
    let mut raw = inflate(&compressed, limit + 32)?;
    let (header, payload) = parse_loose(&raw)?;
    if header.size > limit {
        return Err(Error::Limit("object size"));
    }
    if checksum(oid.kind(), raw.as_slice())? != oid {
        return Err(Error::HashMismatch(oid));
    }
    let offset = raw.len() - payload.len();
    raw.drain(..offset);
    Ok(Some(Object {
        kind: header.kind,
        data: raw,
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
    if objects.lstat(&path)?.is_none() {
        return Ok(false);
    }
    let (file, meta) = objects.open_read(&path)?;
    if meta.len > (OBJECT_LIMIT + 1024 * 1024) as u64 {
        return Err(Error::Limit("compressed object size"));
    }
    let mut input = std::io::BufReader::new(file);
    let mut hash = Checksum::new(oid.kind());
    let mut header = Vec::new();
    let mut size = None;
    let total = inflate_chunks(
        &mut input,
        OBJECT_LIMIT + 32,
        &mut Inflate::new(true, 15),
        &mut vec![0; 32768],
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
                if parsed.kind != super::ObjectKind::Blob || parsed.size > OBJECT_LIMIT {
                    return Err(Error::Malformed("checkout blob"));
                }
                size = Some(parsed.size);
                bytes = &bytes[n..];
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
    let limit = (OBJECT_LIMIT + 1024 * 1024) as u64;
    if meta.len > limit {
        return Err(Error::Limit("repository file size"));
    }
    let mut input = std::io::BufReader::new(file.take(limit));
    let mut hash = Checksum::new(id.kind());
    let mut data = Vec::new();
    let mut header = None;
    let total = inflate_chunks(
        &mut input,
        OBJECT_LIMIT + 32,
        &mut Inflate::new(true, 15),
        &mut vec![0; 32 * 1024],
        |_| {},
        |chunk| {
            hash.update(chunk);
            if header.is_none() {
                data.extend_from_slice(chunk);
                if data.len() >= 32 || data.contains(&0) {
                    let (parsed, offset) = ObjectHeader::parse(&data)?;
                    if parsed.size > OBJECT_LIMIT {
                        return Err(Error::Limit("object size"));
                    }
                    if parsed.kind == super::ObjectKind::Blob {
                        data.clear();
                    } else {
                        data.drain(..offset);
                    }
                    header = Some((parsed, offset));
                }
            } else if header.is_some_and(|(h, _)| h.kind != super::ObjectKind::Blob) {
                data.try_reserve(chunk.len())
                    .map_err(|_| Error::Limit("inflated object allocation"))?;
                data.extend_from_slice(chunk);
            }
            Ok(())
        },
    )?;
    let (header, offset) = header.ok_or(rgit_kernel::KernelError::InvalidObjectHeader)?;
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
