//! Byte predicates for Git object headers, identities and reflog records.

/// Decimal digits of the declared payload size in a loose object header.
#[allow(
    clippy::manual_range_contains,
    reason = "Anneal uses scalar MIR comparisons"
)]
pub fn header_size_digit(byte: u8) -> bool {
    (byte >= b'0') & (byte <= b'9')
}

/// Bytes that would delimit or end an identity name or email in a commit,
/// tag or reflog record.
pub fn identity_forbidden_byte(byte: u8) -> bool {
    (byte == 0) | (byte == b'\n') | (byte == b'<') | (byte == b'>')
}

/// Bytes copied verbatim into a one-line reflog message. NUL ends the message
/// and each run of space, tab, line feed or carriage return becomes one space.
pub fn reflog_message_byte(byte: u8) -> bool {
    (byte != 0) & (byte != b'\t') & (byte != b'\n') & (byte != b'\r') & (byte != b' ')
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn complete_byte_domain() {
        for byte in 0..=u8::MAX {
            assert_eq!(header_size_digit(byte), byte.is_ascii_digit());
            assert_eq!(
                identity_forbidden_byte(byte),
                [0, 10, 60, 62].contains(&byte)
            );
            assert_eq!(
                reflog_message_byte(byte),
                ![0, 9, 10, 13, 32].contains(&byte)
            );
        }
    }
}
