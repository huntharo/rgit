//! Git binary patch framing. Deltas use the same instruction stream as packs.

use std::{io::Write, iter::Peekable};

use crate::{Error, ObjectId, ObjectKind, store, write::hash_object};

use super::{IMAGE_LIMIT, PATCH_LIMIT, invalid};

const ALPHABET: &[u8; 85] =
    b"0123456789ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz!#$%&()*+-;<=>?@^_`{|}~";

const DECODE: [u8; 256] = {
    let mut table = [85; 256];
    let mut index = 0;
    while index < ALPHABET.len() {
        table[ALPHABET[index] as usize] = index as u8;
        index += 1;
    }
    table
};

#[derive(Clone, Debug)]
pub(super) struct BinaryPatch {
    pub(super) old: ObjectId,
    pub(super) new: ObjectId,
    pub(super) forward: Option<Hunk>,
    pub(super) reverse: Option<Hunk>,
}

impl BinaryPatch {
    pub(super) fn edit(&self, old: ObjectId, input: &[u8]) -> Result<Vec<u8>, Error> {
        if old != self.old {
            return Err(invalid());
        }
        let hunk = self.forward.as_ref().ok_or_else(invalid)?;
        let output = hunk.apply(input, IMAGE_LIMIT)?;
        // Validate the unused direction too. A corrupt reverse delta must
        // fail the entire plan before any object, index or worktree write.
        if let Some(reverse) = &self.reverse
            && reverse.apply(&output, input.len())? != input
        {
            return Err(invalid());
        }
        check_output(self.new, &output)?;
        Ok(output)
    }
}

pub(super) fn check_output(id: ObjectId, output: &[u8]) -> Result<(), Error> {
    if id.is_null() {
        if !output.is_empty() {
            return Err(invalid());
        }
    } else if hash_object(id.kind(), ObjectKind::Blob, output)? != id {
        return Err(invalid());
    }
    Ok(())
}

impl Hunk {
    fn apply(&self, input: &[u8], limit: usize) -> Result<Vec<u8>, Error> {
        if !self.delta && self.size > limit {
            return Err(invalid());
        }
        let bytes = store::loose::inflate(&self.compressed, self.size)?;
        if bytes.len() != self.size {
            return Err(invalid());
        }
        Ok(if self.delta {
            store::pack::apply_delta_bounded(input, &bytes, limit)?
        } else {
            bytes
        })
    }
}

#[derive(Clone, Debug)]
pub(super) struct Hunk {
    delta: bool,
    size: usize,
    compressed: Vec<u8>,
}

pub(super) fn parse_hunk<'a>(
    lines: &mut Peekable<impl Iterator<Item = &'a [u8]>>,
) -> Result<Option<Hunk>, Error> {
    let Some(line) =
        lines.next_if(|line| line.starts_with(b"literal ") || line.starts_with(b"delta "))
    else {
        return Ok(None);
    };
    let (delta, size) = if let Some(size) = line.strip_prefix(b"delta ") {
        (true, size)
    } else {
        (false, line.strip_prefix(b"literal ").ok_or_else(invalid)?)
    };
    let size = size.strip_suffix(b"\n").ok_or_else(invalid)?;
    if size.is_empty() || !size.iter().all(u8::is_ascii_digit) {
        return Err(invalid());
    }
    let size = std::str::from_utf8(size)
        .ok()
        .and_then(|size| size.parse::<usize>().ok())
        .filter(|&size| size <= IMAGE_LIMIT)
        .ok_or_else(invalid)?;
    let mut compressed = Vec::new();
    for line in lines {
        if line == b"\n" {
            if compressed.is_empty() {
                return Err(invalid());
            }
            return Ok(Some(Hunk {
                delta,
                size,
                compressed,
            }));
        }
        decode_line(line, &mut compressed)?;
    }
    Err(invalid())
}

fn decode_line(line: &[u8], output: &mut Vec<u8>) -> Result<(), Error> {
    let (&length, digits) = line
        .strip_suffix(b"\n")
        .and_then(<[u8]>::split_first)
        .ok_or_else(invalid)?;
    let length = usize::from(match length {
        b'A'..=b'Z' => length - b'A' + 1,
        b'a'..=b'z' => length - b'a' + 27,
        _ => return Err(invalid()),
    });
    if digits.len() != length.div_ceil(4) * 5 {
        return Err(invalid());
    }
    for (index, digits) in digits.as_chunks::<5>().0.iter().enumerate() {
        let mut value = 0u32;
        for &byte in digits {
            let digit = DECODE[usize::from(byte)];
            if digit == 85 {
                return Err(invalid());
            }
            value = value
                .checked_mul(85)
                .and_then(|value| value.checked_add(u32::from(digit)))
                .ok_or_else(invalid)?;
        }
        let bytes = value.to_be_bytes();
        let used = (length - 4 * index).min(4);
        if bytes[used..].iter().any(|&byte| byte != 0) {
            return Err(invalid());
        }
        output.extend_from_slice(&bytes[..used]);
    }
    Ok(())
}

pub(crate) fn write_patch(out: &mut Vec<u8>, old: &[u8], new: &[u8]) -> Result<(), Error> {
    out.extend_from_slice(b"GIT binary patch\n");
    for (base, data) in [(old, new), (new, old)] {
        if data.len() > PATCH_LIMIT {
            return Err(Error::UnsupportedCapability(
                "oversized binary patch payload",
            ));
        }
        let mut compressed = Vec::new();
        crate::write::object::compress_object(&mut compressed, b"", data)?;
        let mut header = ("literal", data.len());
        if let Some(delta) = store::pack::write::patch_delta(base, data)
            && delta.len() < compressed.len()
        {
            let mut candidate = Vec::new();
            crate::write::object::compress_object(&mut candidate, b"", &delta)?;
            if candidate.len() < compressed.len() {
                compressed = candidate;
                header = ("delta", delta.len());
            }
        }
        writeln!(out, "{} {}", header.0, header.1)?;
        for line in compressed.chunks(52) {
            let size = line.len() as u8;
            out.push(if size <= 26 {
                b'A' + size - 1
            } else {
                b'a' + size - 27
            });
            for chunk in line.chunks(4) {
                let mut word = [0; 4];
                word[..chunk.len()].copy_from_slice(chunk);
                let mut value = u32::from_be_bytes(word);
                let mut digits = [0; 5];
                for digit in digits.iter_mut().rev() {
                    *digit = ALPHABET[(value % 85) as usize];
                    value /= 85;
                }
                out.extend_from_slice(&digits);
            }
            out.push(b'\n');
        }
        out.push(b'\n');
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::HashKind;

    #[test]
    fn binary_literal_framing_round_trips_every_line_length() -> Result<(), Error> {
        for length in 0..=260 {
            let data: Vec<_> = (0..length)
                .map(|index| (index * 61 + length) as u8)
                .collect();
            for hash in [HashKind::Sha1, HashKind::Sha256] {
                let mut patch = Vec::new();
                write_patch(&mut patch, b"", &data)?;
                let mut lines = patch
                    .split_inclusive(|&byte| byte == b'\n')
                    .skip(1)
                    .peekable();
                let forward = parse_hunk(&mut lines)?;
                let reverse = parse_hunk(&mut lines)?;
                assert!(lines.next().is_none());
                let old = ObjectId::null(hash);
                let new = hash_object(hash, ObjectKind::Blob, &data)?;
                let parsed = BinaryPatch {
                    old,
                    new,
                    forward,
                    reverse,
                };
                assert_eq!(parsed.edit(old, b"")?, data);
                assert!(parsed.edit(new, b"wrong preimage").is_err());
            }
        }
        Ok(())
    }

    #[test]
    fn binary_framing_refuses_invalid_lengths_alphabets_and_words() {
        for bad in [
            b"0zzzzz\n".as_slice(),
            b"AZZZZ\n",
            b"Azz z9\n",
            b"A~~~~~\n",
            b"A00000",
        ] {
            assert!(decode_line(bad, &mut Vec::new()).is_err(), "{bad:?}");
        }
    }
}
