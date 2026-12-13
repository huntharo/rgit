//! Object IDs and the uncompressed loose-object representation.

use crate::{KernelError, buffer, object::header_size_digit};
use alloc::vec::Vec;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum HashKind {
    Sha1,
    Sha256,
}

impl HashKind {
    pub const fn byte_len(self) -> usize {
        match self {
            Self::Sha1 => 20,
            Self::Sha256 => 32,
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub enum Oid {
    Sha1([u8; 20]),
    Sha256([u8; 32]),
}

impl Oid {
    pub const fn kind(self) -> HashKind {
        match self {
            Self::Sha1(_) => HashKind::Sha1,
            Self::Sha256(_) => HashKind::Sha256,
        }
    }

    pub fn as_bytes(&self) -> &[u8] {
        match self {
            Self::Sha1(bytes) => bytes,
            Self::Sha256(bytes) => bytes,
        }
    }

    pub fn from_bytes(kind: HashKind, bytes: &[u8]) -> Result<Self, KernelError> {
        match kind {
            HashKind::Sha1 => {
                let value = bytes.try_into().map_err(|_| KernelError::InvalidOid)?;
                Ok(Self::Sha1(value))
            }
            HashKind::Sha256 => {
                let value = bytes.try_into().map_err(|_| KernelError::InvalidOid)?;
                Ok(Self::Sha256(value))
            }
        }
    }

    /// Decode a full lowercase hexadecimal object ID.
    pub fn from_hex(hex: &[u8]) -> Result<Self, KernelError> {
        let kind = match hex.len() {
            40 => HashKind::Sha1,
            64 => HashKind::Sha256,
            _ => return Err(KernelError::InvalidOid),
        };
        let mut bytes = [0; 32];
        let mut offset = 0;
        while offset < kind.byte_len() {
            bytes[offset] =
                (decode_digit(hex[offset * 2])? << 4) | decode_digit(hex[offset * 2 + 1])?;
            offset += 1;
        }
        Self::from_bytes(kind, &bytes[..kind.byte_len()])
    }

    pub fn to_hex(&self) -> Result<Vec<u8>, KernelError> {
        let bytes = self.as_bytes();
        let mut hex = buffer(bytes.len() * 2)?;
        let mut offset = 0;
        while offset < bytes.len() {
            hex.extend_from_slice(&hex_byte(bytes[offset]));
            offset += 1;
        }
        Ok(hex)
    }
}

/// Encode one byte as two lowercase ASCII hex digits, most significant first.
pub const fn hex_byte(byte: u8) -> [u8; 2] {
    let high = byte >> 4;
    let low = byte & 15;
    // The letters start 39 ASCII positions past the continuation of the digits.
    [
        b'0' + high + 39 * (high >= 10) as u8,
        b'0' + low + 39 * (low >= 10) as u8,
    ]
}

fn decode_digit(byte: u8) -> Result<u8, KernelError> {
    match hex_digit(byte) {
        u8::MAX => Err(KernelError::InvalidHex),
        digit => Ok(digit),
    }
}

/// Object IDs require lowercase hexadecimal. Return 255 for an invalid digit.
fn hex_digit(byte: u8) -> u8 {
    match byte {
        b'0'..=b'9' => byte - b'0',
        b'a'..=b'f' => byte - b'a' + 10,
        _ => u8::MAX,
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ObjectKind {
    Blob,
    Tree,
    Commit,
    Tag,
}

impl ObjectKind {
    fn name(self) -> &'static [u8] {
        match self {
            Self::Blob => b"blob",
            Self::Tree => b"tree",
            Self::Commit => b"commit",
            Self::Tag => b"tag",
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ObjectHeader {
    pub kind: ObjectKind,
    pub size: usize,
}

/// Append a decoded decimal digit. Zero denotes an invalid digit, overflow,
/// or the single valid zero size (distinguished by the parser).
fn checked_decimal_step(prefix: u64, digit: u64) -> u64 {
    const LAST_PREFIX: u64 = u64::MAX / 10;
    if digit <= 9 && (prefix < LAST_PREFIX || (prefix == LAST_PREFIX && digit <= 5)) {
        prefix * 10 + digit
    } else {
        0
    }
}

impl ObjectHeader {
    /// Return the header and the offset of the first payload byte.
    pub fn parse(bytes: &[u8]) -> Result<(Self, usize), KernelError> {
        let mut separator = 0;
        while separator < bytes.len() && bytes[separator] != b' ' {
            separator += 1;
        }
        if separator == bytes.len() {
            return Err(KernelError::InvalidObjectHeader);
        }
        let kind = match &bytes[..separator] {
            b"blob" => ObjectKind::Blob,
            b"tree" => ObjectKind::Tree,
            b"commit" => ObjectKind::Commit,
            b"tag" => ObjectKind::Tag,
            _ => return Err(KernelError::InvalidObjectHeader),
        };
        let start = separator + 1;
        let mut end = start;
        let mut size: usize = 0;
        while end < bytes.len() && bytes[end] != 0 {
            let digit = bytes[end];
            if !header_size_digit(digit) || (end > start && bytes[start] == b'0') {
                return Err(KernelError::InvalidObjectHeader);
            }
            let next = checked_decimal_step(size as u64, u64::from(digit - b'0'));
            if next == 0 && size != 0 {
                return Err(KernelError::Overflow);
            }
            size = usize::try_from(next).map_err(|_| KernelError::Overflow)?;
            end += 1;
        }
        if end == start || end == bytes.len() {
            return Err(KernelError::InvalidObjectHeader);
        }
        Ok((Self { kind, size }, end + 1))
    }

    pub fn encode(self) -> Result<Vec<u8>, KernelError> {
        let name = self.kind.name();
        // At most one decimal digit per bit, with room for zero.
        let mut digits = [0; usize::BITS as usize];
        let mut size = self.size;
        let mut start = digits.len() - 1;
        digits[start] = b'0' + (size % 10) as u8;
        size /= 10;
        while size != 0 {
            start -= 1;
            digits[start] = b'0' + (size % 10) as u8;
            size /= 10;
        }
        let mut output = buffer(name.len() + 2 + digits.len() - start)?;
        output.extend_from_slice(name);
        output.push(b' ');
        output.extend_from_slice(&digits[start..]);
        output.push(0);
        Ok(output)
    }
}

/// Split a complete uncompressed loose object and verify its declared size.
pub fn parse_loose(bytes: &[u8]) -> Result<(ObjectHeader, &[u8]), KernelError> {
    let (header, offset) = ObjectHeader::parse(bytes)?;
    let payload = &bytes[offset..];
    if payload.len() != header.size {
        return Err(KernelError::ObjectLengthMismatch);
    }
    Ok((header, payload))
}

#[test]
fn decimal_steps_match_wide_arithmetic() {
    let limit = u64::MAX / 10;
    for prefix in [0, 1, limit - 1, limit, limit + 1, u64::MAX] {
        for digit in (0..=10).chain([u64::MAX]) {
            let wide = u128::from(prefix) * 10 + u128::from(digit);
            let expected = if digit < 10 {
                u64::try_from(wide).unwrap_or(0)
            } else {
                0
            };
            assert_eq!(checked_decimal_step(prefix, digit), expected);
        }
    }
}

#[test]
fn header_size_preserves_zero_and_native_limits() -> Result<(), KernelError> {
    for size in [0, 10, usize::MAX] {
        let bytes = alloc::format!("blob {size}\0");
        let (header, offset) = ObjectHeader::parse(bytes.as_bytes())?;
        assert_eq!((header.size, offset), (size, bytes.len()));
    }
    for bytes in [b"blob 00\0", b"blob 01\0", b"blob 1x\0"] {
        assert_eq!(
            ObjectHeader::parse(bytes),
            Err(KernelError::InvalidObjectHeader)
        );
    }
    let too_large = alloc::format!("blob {}x\0", usize::MAX as u128 + 1);
    assert_eq!(
        ObjectHeader::parse(too_large.as_bytes()),
        Err(KernelError::Overflow)
    );
    Ok(())
}

#[test]
fn oid_digits_use_only_lowercase_hex() {
    for byte in 0..=255 {
        let expected = b"0123456789abcdef".iter().position(|&b| b == byte);
        assert_eq!(
            decode_digit(byte).map(usize::from),
            expected.ok_or(KernelError::InvalidHex)
        );
    }
}
