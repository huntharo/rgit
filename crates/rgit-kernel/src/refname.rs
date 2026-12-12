//! Full Git reference names, following the default `check-ref-format` rules.

use crate::KernelError;

/// Whether this byte is forbidden anywhere in a reference name.
pub const fn forbidden_byte(byte: u8) -> bool {
    byte <= b' '
        || (byte == 127)
            | (byte == b'~')
            | (byte == b'^')
            | (byte == b':')
            | (byte == b'?')
            | (byte == b'*')
            | (byte == b'[')
            | (byte == b'\\')
}

/// Validate a full reference name (at least two slash-separated components).
pub fn validate_refname(name: &[u8]) -> Result<(), KernelError> {
    if name.last() == Some(&b'.') {
        return Err(KernelError::InvalidRefName);
    }
    let mut start = 0;
    let mut offset = 0;
    while offset < name.len() {
        let byte = name[offset];
        if forbidden_byte(byte)
            || (offset > 0 && matches!((name[offset - 1], byte), (b'.', b'.') | (b'@', b'{')))
        {
            return Err(KernelError::InvalidRefName);
        }
        if byte == b'/' {
            validate_component(&name[start..offset])?;
            start = offset + 1;
        }
        offset += 1;
    }
    if start == 0 {
        return Err(KernelError::InvalidRefName);
    }
    validate_component(&name[start..])
}

/// A nonempty ref component must not start with a dot.
fn leading_dot(byte: u8) -> bool {
    byte == b'.'
}

fn validate_component(component: &[u8]) -> Result<(), KernelError> {
    if component.first().copied().is_none_or(leading_dot) || component.ends_with(b".lock") {
        return Err(KernelError::InvalidRefName);
    }
    Ok(())
}

/// Validate the optional forms accepted by check-ref-format. The default
/// validator remains the entry point for stored full references.
pub fn validate_refname_pattern(
    name: &[u8],
    allow_onelevel: bool,
    allow_pattern: bool,
) -> Result<(), KernelError> {
    if !allow_onelevel && !allow_pattern {
        return validate_refname(name);
    }
    if name == b"@" || name.last() == Some(&b'.') {
        return Err(KernelError::InvalidRefName);
    }
    let mut wildcard = false;
    let mut start = 0;
    for (offset, &byte) in name.iter().enumerate() {
        if byte == b'*' && allow_pattern && !wildcard {
            wildcard = true;
        } else if forbidden_byte(byte) {
            return Err(KernelError::InvalidRefName);
        }
        if offset > 0 && matches!((name[offset - 1], byte), (b'.', b'.') | (b'@', b'{')) {
            return Err(KernelError::InvalidRefName);
        }
        if byte == b'/' {
            validate_component(&name[start..offset])?;
            start = offset + 1;
        }
    }
    if start == 0 && !allow_onelevel {
        return Err(KernelError::InvalidRefName);
    }
    validate_component(&name[start..])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ref_components_reject_leading_dots() {
        for byte in 0..=255 {
            assert_eq!(validate_component(&[byte, b'x']).is_ok(), byte != 46);
        }
    }

    #[test]
    fn refname_byte_and_option_matrix() {
        for onelevel in [false, true] {
            for pattern in [false, true] {
                for full in [false, true] {
                    for byte in 0..=255 {
                        let mut name = if full {
                            b"refs/heads/x".to_vec()
                        } else {
                            b"x".to_vec()
                        };
                        name.extend([byte, b'y']);
                        let allowed = (full || onelevel || byte == b'/')
                            && byte > 32
                            && byte != 127
                            && !b"~^:?[".contains(&byte)
                            && byte != b'\\'
                            && (pattern || byte != b'*');
                        assert_eq!(
                            validate_refname_pattern(&name, onelevel, pattern).is_ok(),
                            allowed,
                            "byte {byte} full={full} onelevel={onelevel} pattern={pattern}"
                        );
                    }
                }
                for invalid in [
                    b"".as_slice(),
                    b"@",
                    b"/foo",
                    b"foo/",
                    b"foo//bar",
                    b"refs/.hidden",
                    b"refs/foo.lock/bar",
                    b"refs/a..b",
                    b"refs/a@{b",
                    b"refs/a.",
                    b"refs/*/a*",
                ] {
                    assert!(
                        validate_refname_pattern(invalid, onelevel, pattern).is_err(),
                        "{invalid:?}"
                    );
                }
            }
        }
    }
}
