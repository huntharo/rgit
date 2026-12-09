//! Byte-level policy for destinations and fixed Git service commands.

use alloc::vec::Vec;

use crate::transport::Refusal;

/// Restrict destination atoms even where an SSH client reuses them in local
/// configuration expansions, such as host and user tokens in ProxyCommand.
#[allow(
    clippy::manual_range_contains,
    reason = "Anneal uses scalar MIR comparisons"
)]
pub fn name_byte(byte: u8) -> bool {
    ((byte >= b'0') & (byte <= b'9'))
        | ((byte >= b'A') & (byte <= b'Z'))
        | ((byte >= b'a') & (byte <= b'z'))
        | (byte == b'-')
        | (byte == b'.')
        | (byte == b'_')
}

pub fn first_byte_allowed(byte: u8) -> bool {
    byte != 45
}

pub fn path_byte(byte: u8) -> bool {
    (byte >= 32) & (byte != 127)
}

pub fn quote_byte(byte: u8) -> bool {
    byte == 39
}

pub fn name(bytes: &[u8]) -> bool {
    bytes
        .first()
        .is_some_and(|&first| first_byte_allowed(first))
        && bytes.iter().copied().all(name_byte)
}

pub fn repository_path(bytes: &[u8]) -> bool {
    bytes
        .first()
        .is_some_and(|&first| first_byte_allowed(first))
        && bytes.iter().copied().all(path_byte)
}

/// Return one POSIX shell word, for interpretation by the remote server.
pub fn quote_path(path: &[u8]) -> Result<Vec<u8>, Refusal> {
    if !repository_path(path) {
        return Err(Refusal::InvalidUrl);
    }
    let capacity = path.len().checked_mul(4).and_then(|n| n.checked_add(2));
    let mut word = Vec::new();
    word.try_reserve_exact(capacity.ok_or(Refusal::Allocation)?)
        .map_err(|_| Refusal::Allocation)?;
    word.push(b'\'');
    for &byte in path {
        if quote_byte(byte) {
            word.extend_from_slice(b"'\\''");
        } else {
            word.push(byte);
        }
    }
    word.push(b'\'');
    Ok(word)
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Variant {
    Auto,
    Ssh,
    Simple,
    Plink,
    TortoisePlink,
    Putty,
    Riser,
}

impl Variant {
    pub fn parse(bytes: &[u8]) -> Option<Self> {
        for (name, variant) in [
            (b"auto".as_slice(), Self::Auto),
            (b"ssh", Self::Ssh),
            (b"simple", Self::Simple),
            (b"plink", Self::Plink),
            (b"tortoiseplink", Self::TortoisePlink),
            (b"putty", Self::Putty),
            (b"riser", Self::Riser),
        ] {
            if bytes.eq_ignore_ascii_case(name) {
                return Some(variant);
            }
        }
        None
    }

    pub fn detect(basename: &[u8]) -> Self {
        match Self::parse(basename) {
            Some(Self::Auto) | None => Self::Simple,
            Some(variant) => variant,
        }
    }
}
