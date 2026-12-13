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

/// Assemble the four outputs of hex_digit. A high bit in any digit
/// indicates invalid hex. Length 3 is reserved, so it can also represent
/// an oversized frame without colliding with a control or data packet.
fn checked_length(a: u64, b: u64, c: u64, d: u64) -> u64 {
    const LIMIT: u64 = MAX_PACKET as u64;
    if (a | b | c | d) >= 16 {
        u64::MAX
    } else {
        let length = a * 4096 + b * 256 + c * 16 + d;
        if length > LIMIT { 3 } else { length }
    }
}

pub fn header(raw: [u8; 4]) -> Result<Header, Error> {
    // Keep generic array mapping out of Anneal's MIR capture.
    match checked_length(
        u64::from(hex_digit(raw[0])),
        u64::from(hex_digit(raw[1])),
        u64::from(hex_digit(raw[2])),
        u64::from(hex_digit(raw[3])),
    ) {
        0 => Ok(Header::Flush),
        1 => Ok(Header::Delimiter),
        2 => Ok(Header::ResponseEnd),
        3 => Err(Error::InvalidLength),
        u64::MAX => Err(Error::InvalidHex),
        length => Ok(Header::Data(length as usize - 4)),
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn all_hex_lengths_match_frame_classes() {
        for length in 0..=u16::MAX {
            let expected = match length {
                0 => Ok(Header::Flush),
                1 => Ok(Header::Delimiter),
                2 => Ok(Header::ResponseEnd),
                4..=65_520 => Ok(Header::Data(usize::from(length) - 4)),
                _ => Err(Error::InvalidLength),
            };
            for text in [
                alloc::format!("{length:04X}"),
                alloc::format!("{length:04x}"),
            ] {
                let mut raw = [0; 4];
                raw.copy_from_slice(text.as_bytes());
                assert_eq!(header(raw), expected);
            }
        }
    }

    #[test]
    fn invalid_digits_take_priority_in_every_position() {
        for position in 0..4 {
            for byte in 0..=255u8 {
                if !byte.is_ascii_hexdigit() {
                    let mut raw = *b"FfFf";
                    raw[position] = byte;
                    assert_eq!(header(raw), Err(Error::InvalidHex));
                }
            }
            for invalid in [16, 255, 1 << 63, u64::MAX] {
                let mut digits = [0; 4];
                digits[position] = invalid;
                let [a, b, c, d] = digits;
                assert_eq!(checked_length(a, b, c, d), u64::MAX);
            }
        }
    }

    #[test]
    fn packet_payloads_round_trip_across_hex_carries() -> Result<(), Error> {
        for length in [4, 5, 15, 16, 255, 256, 4095, 4096, MAX_PACKET] {
            let payload = alloc::vec![0x80; length - 4];
            let mut bytes = Vec::new();
            append(&mut bytes, &payload)?;
            assert_eq!(bytes.len(), length);
            let mut raw = [0; 4];
            raw.copy_from_slice(&bytes[..4]);
            assert_eq!(header(raw)?, Header::Data(payload.len()));
            assert_eq!(&bytes[4..], payload);
        }
        Ok(())
    }
}
