//! Byte fields and checked arithmetic for the Git pack format.

use crate::KernelError;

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

pub fn append_size_digit(value: u64, byte: u8, shift: u32) -> Result<u64, KernelError> {
    let digit = u64::from(varint_digit(byte));
    if !u8::try_from(shift).is_ok_and(valid_size_shift) || digit > u64::MAX >> shift {
        return Err(KernelError::InvalidPackVarint);
    }
    Ok(value | (digit << shift))
}

/// OFS_DELTA uses a big-endian, biased base-128 encoding.
pub fn append_offset_digit(distance: u64, byte: u8) -> Result<u64, KernelError> {
    distance
        .checked_add(1)
        .and_then(|n| n.checked_mul(128))
        .and_then(|n| n.checked_add(u64::from(varint_digit(byte))))
        .ok_or(KernelError::InvalidPackOffset)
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
                let fits = shift < 64 && wide.is_some_and(|value| value <= u128::from(u64::MAX));
                assert_eq!(append_size_digit(0, byte, shift).is_ok(), fits);
            }
        }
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
