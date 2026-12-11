//! Byte predicates for Git configuration file syntax (git-config
//! CONFIGURATION FILE).
#![allow(
    clippy::manual_range_contains,
    reason = "Anneal uses scalar MIR comparisons"
)]

/// Bytes admitted in a bracketed section header name. The dot is part of the
/// legacy `[section.subsection]` form.
pub fn section_name_byte(byte: u8) -> bool {
    ((byte >= b'a') & (byte <= b'z'))
        | ((byte >= b'A') & (byte <= b'Z'))
        | ((byte >= b'0') & (byte <= b'9'))
        | ((byte >= b'-') & (byte <= b'.'))
}

/// A variable name begins with an ASCII letter.
pub fn key_first_byte(byte: u8) -> bool {
    ((byte >= b'A') & (byte <= b'Z')) | ((byte >= b'a') & (byte <= b'z'))
}

/// Variable names and dotless section names admit ASCII alphanumerics and
/// hyphen.
pub fn key_name_byte(byte: u8) -> bool {
    ((byte >= b'a') & (byte <= b'z'))
        | ((byte >= b'A') & (byte <= b'Z'))
        | ((byte >= b'0') & (byte <= b'9'))
        | (byte == b'-')
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn complete_byte_domain() {
        for byte in 0..=u8::MAX {
            let name = byte.is_ascii_alphanumeric() || byte == 45;
            assert_eq!(key_name_byte(byte), name);
            assert_eq!(section_name_byte(byte), name || byte == 46);
            assert_eq!(key_first_byte(byte), byte.is_ascii_alphabetic());
            assert!(!key_first_byte(byte) || key_name_byte(byte));
            assert!(!key_name_byte(byte) || section_name_byte(byte));
        }
    }
}
