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

fn validate_component(component: &[u8]) -> Result<(), KernelError> {
    if matches!(component.first(), None | Some(b'.')) || component.ends_with(b".lock") {
        return Err(KernelError::InvalidRefName);
    }
    Ok(())
}
