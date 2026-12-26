//! Byte fields and checked arithmetic for the Git pack format.

use crate::KernelError;

pub mod delta;
pub mod plan;

pub const HEADER_LEN: u64 = 12;

/// The first record byte carries the object type between the continuation
/// bit and the four least significant size bits.
pub const fn entry_type(byte: u8) -> u8 {
    (byte >> 4) & 7
}

pub const fn size_nibble(byte: u8) -> u8 {
    byte & 15
}

pub const fn varint_continues(byte: u8) -> bool {
    byte & 128 != 0
}

/// A size or OFS_DELTA offset digit has seven payload bits.
pub const fn varint_digit(byte: u8) -> u8 {
    byte & 127
}

/// Even a zero digit needs a valid shift in the 64-bit size accumulator.
fn valid_size_shift(shift: u8) -> bool {
    shift < 64
}

/// Place one seven-bit payload without losing high bits. No placement of
/// seven bits can equal the all-ones error sentinel, even at shift 63.
fn checked_size_digit(shift: u64, raw: u64) -> u64 {
    let digit = raw & 127;
    if shift < 64 && digit <= u64::MAX >> shift {
        digit << shift
    } else {
        u64::MAX
    }
}

pub fn append_size_digit(value: u64, byte: u8, shift: u32) -> Result<u64, KernelError> {
    let placed = checked_size_digit(u64::from(shift), u64::from(byte));
    if placed == u64::MAX {
        return Err(KernelError::InvalidPackVarint);
    }
    debug_assert!(u8::try_from(shift).is_ok_and(valid_size_shift));
    Ok(value | placed)
}

/// The incremented prefix must fit in 57 bits. The seven low bits then
/// have room for any digit. Every successful step is at least 128.
fn checked_offset_digit(distance: u64, raw: u64) -> u64 {
    const MAX_PREFIX: u64 = u64::MAX >> 7;
    if distance < MAX_PREFIX {
        (distance + 1) * 128 + (raw & 127)
    } else {
        0
    }
}

/// OFS_DELTA uses a big-endian, biased base-128 encoding.
pub fn append_offset_digit(distance: u64, byte: u8) -> Result<u64, KernelError> {
    match checked_offset_digit(distance, u64::from(byte)) {
        0 => Err(KernelError::InvalidPackOffset),
        next => Ok(next),
    }
}

/// Resolve an OFS_DELTA distance. Zero is outside the record area and
/// represents rejection at the scalar boundary. Compare before subtracting.
/// Keep both branches value-producing so pre-optimization MIR stays scalar.
fn checked_delta_base(offset: u64, distance: u64) -> u64 {
    if distance > 0 && distance <= offset {
        let base = offset - distance;
        if base >= HEADER_LEN { base } else { 0 }
    } else {
        0
    }
}

pub fn delta_base(offset: u64, distance: u64) -> Result<u64, KernelError> {
    match checked_delta_base(offset, distance) {
        0 => Err(KernelError::InvalidPackOffset),
        base => Ok(base),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn size_shifts_never_wrap_or_discard_bits() {
        for shift in (0..=256).chain([u32::MAX]) {
            for byte in 0..=255 {
                let wide = u128::from(byte % 128).checked_shl(shift);
                let placed = wide
                    .filter(|_| shift < 64)
                    .and_then(|n| u64::try_from(n).ok());
                for value in [0, 15, 0xaaaa_5555_aaaa_5555, u64::MAX] {
                    let expected = placed
                        .map(|n| value | n)
                        .ok_or(KernelError::InvalidPackVarint);
                    assert_eq!(append_size_digit(value, byte, shift), expected);
                }
            }
        }
    }

    #[test]
    fn offset_digits_match_wide_arithmetic() {
        let boundary = 1u64 << 57;
        for distance in [
            0,
            1,
            127,
            128,
            boundary - 2,
            boundary - 1,
            boundary,
            u64::MAX,
        ] {
            for byte in 0..=255 {
                let wide = u128::from(distance) * 128 + 128 + u128::from(byte % 128);
                let expected = u64::try_from(wide).map_err(|_| KernelError::InvalidPackOffset);
                assert_eq!(append_offset_digit(distance, byte), expected);
            }
        }
    }

    #[test]
    fn pack_digits_round_trip_at_every_bit_boundary() -> Result<(), KernelError> {
        for bit in 0..64 {
            for n in [(1u64 << bit) - 1, 1u64 << bit, u64::MAX >> bit] {
                let mut size = n % 16;
                let mut rest = n / 16;
                let mut shift = 4;
                while rest != 0 {
                    size = append_size_digit(size, (rest % 128) as u8, shift)?;
                    rest /= 128;
                    shift += 7;
                }
                assert_eq!(size, n);

                // Encode from the least significant end by inverse division.
                let mut rest = n;
                let mut digits = alloc::vec::Vec::new();
                while rest >= 128 {
                    digits.push((rest % 128) as u8);
                    rest = rest / 128 - 1;
                }
                for digit in digits.into_iter().rev() {
                    rest = append_offset_digit(rest, digit)?;
                }
                assert_eq!(rest, n);
            }
        }
        Ok(())
    }

    #[test]
    fn header_fields_partition_every_byte() {
        for byte in u8::MIN..=u8::MAX {
            assert_eq!(
                u8::from(varint_continues(byte)) * 128 + entry_type(byte) * 16 + size_nibble(byte),
                byte
            );
            assert_eq!(
                u8::from(varint_continues(byte)) * 128 + varint_digit(byte),
                byte
            );
        }
    }

    #[test]
    fn checked_offsets_and_lengths_reject_overflow_and_non_record_bases() {
        assert_eq!(append_size_digit(15, 127, 4), Ok(2047));
        assert_eq!(append_size_digit(0, 1, 63), Ok(1 << 63));
        assert_eq!(
            append_size_digit(0, 2, 63),
            Err(KernelError::InvalidPackVarint)
        );
        assert_eq!(
            append_size_digit(0, 0, 64),
            Err(KernelError::InvalidPackVarint)
        );
        assert_eq!(append_offset_digit(0, 127), Ok(255));
        assert_eq!(append_offset_digit((u64::MAX >> 7) - 1, 127), Ok(u64::MAX));
        assert_eq!(
            append_offset_digit(u64::MAX >> 7, 0),
            Err(KernelError::InvalidPackOffset)
        );
        assert_eq!(delta_base(13, 1), Ok(12));
        assert_eq!(delta_base(13, 0), Err(KernelError::InvalidPackOffset));
        assert_eq!(delta_base(13, 2), Err(KernelError::InvalidPackOffset));
        assert_eq!(delta_base(13, 14), Err(KernelError::InvalidPackOffset));
    }
}
