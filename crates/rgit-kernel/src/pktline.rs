//! Framing shared by Git protocol v2 and receive-pack.

use alloc::vec::Vec;

pub const MAX_PACKET: usize = 65_520;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Error {
    InvalidHex,
    InvalidLength,
    Allocation,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Header {
    Flush,
    Delimiter,
    ResponseEnd,
    Data(usize),
}

/// Decode one ASCII digit. A value outside 0..16 is the invalid sentinel.
pub fn hex_digit(byte: u8) -> u8 {
    match byte {
        b'0'..=b'9' => byte & 15,
        b'a'..=b'f' | b'A'..=b'F' => (byte & 31) + 9,
        _ => u8::MAX,
    }
}

pub fn header(raw: [u8; 4]) -> Result<Header, Error> {
    let mut length = 0;
    for byte in raw {
        let digit = hex_digit(byte);
        if digit >= 16 {
            return Err(Error::InvalidHex);
        }
        length = (length << 4) | usize::from(digit);
    }
    match length {
        0 => Ok(Header::Flush),
        1 => Ok(Header::Delimiter),
        2 => Ok(Header::ResponseEnd),
        4..=MAX_PACKET => Ok(Header::Data(length - 4)),
        _ => Err(Error::InvalidLength),
    }
}

pub fn append(out: &mut Vec<u8>, payload: &[u8]) -> Result<(), Error> {
    if payload.len() > MAX_PACKET - 4 {
        return Err(Error::InvalidLength);
    }
    let length = payload.len() + 4;
    out.try_reserve(length).map_err(|_| Error::Allocation)?;
    let alphabet = b"0123456789abcdef";
    for shift in [12, 8, 4, 0] {
        out.push(alphabet[(length >> shift) & 15]);
    }
    out.extend_from_slice(payload);
    Ok(())
}
