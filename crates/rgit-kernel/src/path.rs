//! Validate repository-relative path bytes without requiring UTF-8.

use crate::KernelError;

/// Fold an ASCII capital letter to lowercase and preserve every other byte.
pub const fn fold_ascii(byte: u8) -> u8 {
    if byte >= b'A' && byte <= b'Z' {
        byte | 0x20
    } else {
        byte
    }
}

/// Reject NUL, path separators, and drive or NTFS stream delimiters.
fn forbidden_component_byte(byte: u8) -> bool {
    (byte == 0) | (byte == b'/') | (byte == b'\\') | (byte == b':')
}

/// Validate one component, including alternate platform spellings of `.git`.
pub fn validate_component(component: &[u8]) -> Result<(), KernelError> {
    match component.last() {
        None | Some(b'.' | b' ') => return Err(KernelError::InvalidPath),
        Some(_) => {}
    }

    let mut folded = [0; 5];
    let mut length = 0;
    let mut offset = 0;
    while offset < component.len() {
        let byte = component[offset];
        if forbidden_component_byte(byte) {
            return Err(KernelError::InvalidPath);
        }
        if hfs_ignorable(component, offset) {
            offset += 3;
        } else {
            if length < folded.len() {
                folded[length] = fold_ascii(byte);
                length += 1;
            } else {
                // Keep scanning to reject invalid bytes in long names.
                length = folded.len() + 1;
            }
            offset += 1;
        }
    }
    if length == 0
        || (length == 1 && folded[0] == b'.')
        || (length == 2 && folded[..2] == *b"..")
        || (length == 4 && folded[..4] == *b".git")
        || (length == 5 && folded == *b"git~1")
    {
        return Err(KernelError::InvalidPath);
    }
    Ok(())
}

fn hfs_ignorable(bytes: &[u8], offset: usize) -> bool {
    // HFS Plus FastUnicodeCompare ignores these UTF-8 sequences.
    matches!(
        bytes[offset..].get(..3),
        Some(
            [0xe2, 0x80, 0x8c..=0x8f | 0xaa..=0xae]
            | [0xe2, 0x81, 0xaa..=0xaf]
            | [0xef, 0xbb, 0xbf],
        )
    )
}

/// Accept a nonempty slash-separated Git path with safe components.
pub fn validate_path(path: &[u8]) -> Result<(), KernelError> {
    let mut start = 0;
    let mut end = 0;
    while end < path.len() {
        if path[end] == b'/' {
            validate_component(&path[start..end])?;
            start = end + 1;
        }
        end += 1;
    }
    validate_component(&path[start..])
}

#[test]
fn interior_path_bytes_exclude_separators_streams_and_nul() {
    for byte in 0..=255 {
        assert_eq!(
            validate_component(&[b'a', byte, b'b']).is_ok(),
            !b"\0/\\:".contains(&byte)
        );
    }
}
