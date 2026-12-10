//! Byte predicates for Git bundle v3 capability records.

pub fn capability_delimiter(byte: u8) -> bool {
    byte == b'='
}

#[allow(
    clippy::manual_range_contains,
    reason = "Anneal uses scalar MIR comparisons"
)]
pub fn capability_key_byte(byte: u8) -> bool {
    ((byte >= b'a') & (byte <= b'z')) | (byte == b'-')
}

pub fn capability_value_byte(byte: u8) -> bool {
    (byte > 32) & (byte < 127)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn complete_byte_domain() {
        for byte in 0..=u8::MAX {
            assert_eq!(capability_delimiter(byte), [61].contains(&byte));
            assert_eq!(
                capability_key_byte(byte),
                byte.is_ascii_lowercase() || byte == 45
            );
            assert_eq!(capability_value_byte(byte), byte.is_ascii_graphic());
        }
    }
}
