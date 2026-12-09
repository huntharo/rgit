use std::io::{BufRead, Read};

use rgit_kernel::oid::{ObjectHeader, parse_loose};
use sha2::{Digest, Sha256};
use zlib_rs::{Inflate, InflateFlush, Status};

use super::{Error, HashKind, Oid, read_optional};
use crate::fsx::Anchor;

use super::odb::{OBJECT_LIMIT, Object};

pub(super) fn read(objects: &Anchor, oid: Oid) -> Result<Option<Object>, Error> {
    let mut path = oid.to_hex()?;
    path.insert(2, b'/');
    let Some(compressed) = read_optional(objects, &path, OBJECT_LIMIT + 1024 * 1024)? else {
        return Ok(None);
    };
    let mut raw = inflate(&compressed, OBJECT_LIMIT + 32)?;
    let (header, payload) = parse_loose(&raw)?;
    if header.size > OBJECT_LIMIT {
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

pub(super) fn checksum(kind: HashKind, mut input: impl Read) -> Result<Oid, Error> {
    let mut buffer = [0; 32 * 1024];
    match kind {
        HashKind::Sha1 => {
            let mut hash = sha1dc::Hasher::new();
            loop {
                let count = input.read(&mut buffer)?;
                if count == 0 {
                    break;
                }
                hash.update(&buffer[..count]);
            }
            let digest = hash.finalize().map_err(|_| Error::Collision)?;
            Ok(Oid::Sha1(*digest.as_bytes()))
        }
        HashKind::Sha256 => {
            let mut hash = Sha256::new();
            loop {
                let count = input.read(&mut buffer)?;
                if count == 0 {
                    break;
                }
                hash.update(&buffer[..count]);
            }
            Ok(Oid::Sha256(hash.finalize().into()))
        }
    }
}

pub(super) fn verify(oid: Oid, object: &Object) -> Result<(), Error> {
    let header = ObjectHeader {
        kind: object.kind,
        size: object.data.len(),
    }
    .encode()?;
    if checksum(oid.kind(), header.as_slice().chain(object.data.as_slice()))? != oid {
        return Err(Error::HashMismatch(oid));
    }
    Ok(())
}

/// Inflate exactly one complete zlib stream. The bounded scratch buffer also
/// gives zlib space to finish its trailer when output lands on the limit.
pub(super) fn inflate(mut input: &[u8], limit: usize) -> Result<Vec<u8>, Error> {
    let output = inflate_stream(&mut input, limit)?;
    if !input.is_empty() {
        return Err(Error::Malformed("trailing zlib data"));
    }
    Ok(output)
}

/// Inflate one stream, leaving any later pack entries unread.
pub(super) fn inflate_stream(input: &mut impl BufRead, limit: usize) -> Result<Vec<u8>, Error> {
    let mut stream = Inflate::new(true, 15);
    let mut output = Vec::new();
    let mut scratch = [0; 32 * 1024];
    loop {
        let available = (limit - output.len() + 1).min(scratch.len());
        let before = stream.total_in();
        let status = stream
            .decompress(
                input.fill_buf()?,
                &mut scratch[..available],
                InflateFlush::NoFlush,
            )
            .map_err(Error::Inflate)?;
        let read = (stream.total_in() - before) as usize;
        input.consume(read);
        let written = stream.total_out() as usize - output.len();
        if written > limit - output.len() {
            return Err(Error::Limit("inflated object size"));
        }
        output
            .try_reserve(written)
            .map_err(|_| Error::Limit("inflated object allocation"))?;
        output.extend_from_slice(&scratch[..written]);
        if status == Status::StreamEnd {
            return Ok(output);
        }
        if read == 0 && written == 0 {
            return Err(Error::Malformed("truncated zlib stream"));
        }
    }
}
