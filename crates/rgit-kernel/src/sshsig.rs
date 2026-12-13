//! OpenSSH SSHSIG v1 envelope, restricted to Git's signing domain.

use alloc::vec::Vec;

const MAGIC: &[u8] = b"SSHSIG";
const NAMESPACE: &[u8] = b"git";
pub const ARMOR_BEGIN: &[u8] = b"-----BEGIN SSH SIGNATURE-----";
const ARMOR_END: &[u8] = b"-----END SSH SIGNATURE-----";
const ALPHABET: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
pub const MAX_ARMOR: usize = 64 * 1024;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Error {
    Armor,
    Magic,
    Version,
    Namespace,
    Hash,
    Framing,
    Size,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Hash {
    Sha256,
    Sha512,
}

impl Hash {
    fn wire(self) -> &'static [u8] {
        match self {
            Self::Sha256 => b"sha256",
            Self::Sha512 => b"sha512",
        }
    }
}

pub struct Envelope<'a> {
    pub key: &'a [u8],
    pub reserved: &'a [u8],
    pub hash: Hash,
    pub signature: &'a [u8],
}

#[inline(never)]
fn version_byte(byte: u8) -> bool {
    byte == 1
}

#[inline(never)]
fn padding_bits(byte: u8) -> bool {
    byte & 3 == 0
}

/// Two base64 padding characters leave four unused bits in the second sextet.
fn double_padding_bits(byte: u8) -> bool {
    byte & 15 == 0
}

pub fn string<'a>(input: &mut &'a [u8]) -> Result<&'a [u8], Error> {
    let (len, rest) = input.split_first_chunk::<4>().ok_or(Error::Framing)?;
    let len = usize::try_from(u32::from_be_bytes(*len)).map_err(|_| Error::Size)?;
    let (field, rest) = rest.split_at_checked(len).ok_or(Error::Framing)?;
    *input = rest;
    Ok(field)
}

pub fn decode(mut input: &[u8]) -> Result<Envelope<'_>, Error> {
    input = input.strip_prefix(MAGIC).ok_or(Error::Magic)?;
    let (version, mut input) = input.split_first_chunk::<4>().ok_or(Error::Framing)?;
    if version[..3] != [0, 0, 0] || !version_byte(version[3]) {
        return Err(Error::Version);
    }
    let key = string(&mut input)?;
    if string(&mut input)? != NAMESPACE {
        return Err(Error::Namespace);
    }
    let reserved = string(&mut input)?;
    let hash = match string(&mut input)? {
        b"sha256" => Hash::Sha256,
        b"sha512" => Hash::Sha512,
        _ => return Err(Error::Hash),
    };
    let signature = string(&mut input)?;
    if !input.is_empty() || key.is_empty() || signature.is_empty() {
        return Err(Error::Framing);
    }
    Ok(Envelope {
        key,
        reserved,
        hash,
        signature,
    })
}

fn field(output: &mut Vec<u8>, bytes: &[u8]) -> Result<(), Error> {
    let len = u32::try_from(bytes.len()).map_err(|_| Error::Size)?;
    output
        .try_reserve(4usize.checked_add(bytes.len()).ok_or(Error::Size)?)
        .map_err(|_| Error::Size)?;
    output.extend_from_slice(&len.to_be_bytes());
    output.extend_from_slice(bytes);
    Ok(())
}

impl Envelope<'_> {
    pub fn encode(&self) -> Result<Vec<u8>, Error> {
        let mut output = MAGIC.to_vec();
        output.extend_from_slice(&[0, 0, 0, 1]);
        field(&mut output, self.key)?;
        self.domain(&mut output)?;
        field(&mut output, self.signature)?;
        Ok(output)
    }

    pub fn signed_data(&self, digest: &[u8]) -> Result<Vec<u8>, Error> {
        if digest.len()
            != match self.hash {
                Hash::Sha256 => 32,
                Hash::Sha512 => 64,
            }
        {
            return Err(Error::Hash);
        }
        let mut output = MAGIC.to_vec();
        self.domain(&mut output)?;
        field(&mut output, digest)?;
        Ok(output)
    }

    fn domain(&self, output: &mut Vec<u8>) -> Result<(), Error> {
        field(output, NAMESPACE)?;
        field(output, self.reserved)?;
        field(output, self.hash.wire())
    }
}

pub fn armor(data: &[u8]) -> Result<Vec<u8>, Error> {
    if data.is_empty() || data.len() > MAX_ARMOR / 2 {
        return Err(Error::Size);
    }
    let mut encoded = Vec::new();
    for group in data.chunks(3) {
        let a = group[0];
        let b = *group.get(1).unwrap_or(&0);
        let c = *group.get(2).unwrap_or(&0);
        encoded.push(ALPHABET[usize::from(a >> 2)]);
        encoded.push(ALPHABET[usize::from((a & 3) << 4 | b >> 4)]);
        encoded.push(if group.len() >= 2 {
            ALPHABET[usize::from((b & 15) << 2 | c >> 6)]
        } else {
            b'='
        });
        encoded.push(if group.len() == 3 {
            ALPHABET[usize::from(c & 63)]
        } else {
            b'='
        });
    }
    let mut output = ARMOR_BEGIN.to_vec();
    output.push(b'\n');
    // OpenSSH emits 70 character lines. Match it for identical Git objects.
    for line in encoded.chunks(70) {
        output.extend_from_slice(line);
        output.push(b'\n');
    }
    output.extend_from_slice(ARMOR_END);
    output.push(b'\n');
    Ok(output)
}

pub fn unarmor(armor: &[u8]) -> Result<Vec<u8>, Error> {
    if armor.len() > MAX_ARMOR {
        return Err(Error::Size);
    }
    let newline = armor
        .iter()
        .position(|&byte| byte == b'\n')
        .ok_or(Error::Armor)?;
    let (begin, rest) = armor.split_at(newline);
    let body = &rest[1..];
    if begin != ARMOR_BEGIN {
        return Err(Error::Armor);
    }
    let body = body.strip_suffix(b"\n").unwrap_or(body);
    let body = body
        .strip_suffix(ARMOR_END)
        .and_then(|data| data.strip_suffix(b"\n"))
        .ok_or(Error::Armor)?;
    let mut encoded = Vec::new();
    for line in body.split(|&byte| byte == b'\n') {
        if line.is_empty() {
            return Err(Error::Armor);
        }
        encoded.extend_from_slice(line);
    }
    if encoded.is_empty() || encoded.len() % 4 != 0 {
        return Err(Error::Armor);
    }
    let mut output = Vec::new();
    let mut groups = encoded.as_chunks::<4>().0.iter().peekable();
    while let Some(group) = groups.next() {
        let a = digit(group[0])?;
        let b = digit(group[1])?;
        output.push((a << 2) | (b >> 4));
        if groups.peek().is_none() && group[2..] == *b"==" && double_padding_bits(b) {
            break;
        }
        let c = digit(group[2])?;
        output.push((b << 4) | (c >> 2));
        if groups.peek().is_none() && group[3] == b'=' && padding_bits(c) {
            break;
        }
        output.push((c << 6) | digit(group[3])?);
    }
    Ok(output)
}

fn digit(byte: u8) -> Result<u8, Error> {
    match byte {
        b'A'..=b'Z' => Ok(byte - b'A'),
        b'a'..=b'z' => Ok(byte - b'a' + 26),
        b'0'..=b'9' => Ok(byte - b'0' + 52),
        b'+' => Ok(62),
        b'/' => Ok(63),
        _ => Err(Error::Armor),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn double_padding_requires_a_canonical_sextet() {
        for byte in 0..=255 {
            assert_eq!(double_padding_bits(byte), byte % 16 == 0);
        }
        for (i, &digit) in ALPHABET.iter().enumerate() {
            let mut armor = ARMOR_BEGIN.to_vec();
            armor.extend([b'\n', b'A', digit, b'=', b'=', b'\n']);
            armor.extend_from_slice(ARMOR_END);
            assert_eq!(unarmor(&armor).is_ok(), [0, 16, 32, 48].contains(&i));
        }
    }

    #[test]
    fn envelope_admits_only_v1_git_signatures_with_supported_hashes() -> Result<(), Error> {
        for version in 0u8..=255 {
            for namespace in [b"git".as_slice(), b"file", b"", b"Git"] {
                for hash in [b"sha256".as_slice(), b"sha512", b"sha1", b""] {
                    let mut wire = b"SSHSIG\0\0\0".to_vec();
                    wire.push(version);
                    for part in [b"key", namespace, b"", hash, b"signature"] {
                        field(&mut wire, part)?;
                    }
                    assert_eq!(
                        decode(&wire).is_ok(),
                        version == 1
                            && namespace == b"git"
                            && matches!(hash, b"sha256" | b"sha512"),
                    );
                }
            }
        }
        Ok(())
    }

    #[test]
    fn armor_requires_zero_unused_base64_bits() {
        for (digit, &letter) in ALPHABET.iter().enumerate() {
            let mut armor = ARMOR_BEGIN.to_vec();
            armor.extend_from_slice(&[b'\n', b'A', b'A', letter, b'=', b'\n']);
            armor.extend_from_slice(ARMOR_END);
            assert_eq!(unarmor(&armor).is_ok(), digit % 4 == 0);
        }
    }

    #[test]
    fn armor_round_trips_across_lines_and_padding_widths() -> Result<(), Error> {
        let all: Vec<_> = (0..=255).collect();
        for size in 1..=all.len() {
            let bytes = &all[..size];
            assert_eq!(unarmor(&armor(bytes)?)?, bytes);
        }
        Ok(())
    }
}
