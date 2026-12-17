//! Canonical Git tree entry framing and order.

use crate::oid::{HashKind, Oid};
use crate::{KernelError, buffer, path};
use alloc::vec::Vec;
use core::cmp::Ordering;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum TreeMode {
    Tree,
    File,
    Executable,
    Symlink,
    Gitlink,
}

impl TreeMode {
    fn wire(self) -> &'static [u8] {
        match self {
            Self::Tree => b"40000",
            Self::File => b"100644",
            Self::Executable => b"100755",
            Self::Symlink => b"120000",
            Self::Gitlink => b"160000",
        }
    }

    /// Decode a wire mode. Early writers stored all nine permission bits
    /// for regular files. Only owner execute survives in the index.
    pub fn parse(bytes: &[u8]) -> Result<Self, KernelError> {
        match bytes {
            b"40000" => Ok(Self::Tree),
            [
                b'1',
                b'0',
                b'0',
                owner @ b'0'..=b'7',
                b'0'..=b'7',
                b'0'..=b'7',
            ] => {
                if user_executable(*owner) {
                    Ok(Self::Executable)
                } else {
                    Ok(Self::File)
                }
            }
            b"120000" => Ok(Self::Symlink),
            b"160000" => Ok(Self::Gitlink),
            _ => Err(KernelError::InvalidTreeMode),
        }
    }
}

/// ASCII octal digits retain the low bit of their numerical value.
fn user_executable(owner: u8) -> bool {
    owner & 1 != 0
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct TreeEntry<'a> {
    pub mode: TreeMode,
    pub name: &'a [u8],
    pub oid: Oid,
}

/// Compare names bytewise, adding an implicit slash to directory names.
pub fn compare(left: &TreeEntry<'_>, right: &TreeEntry<'_>) -> Ordering {
    #[cfg(test)]
    crate::scaling::COMPARISONS.with(|work| work.set(work.get() + 1));
    let mut offset = 0;
    while offset < left.name.len() && offset < right.name.len() {
        let order = left.name[offset].cmp(&right.name[offset]);
        if order != Ordering::Equal {
            return order;
        }
        offset += 1;
    }
    sort_byte(left, offset).cmp(&sort_byte(right, offset))
}

fn sort_byte(entry: &TreeEntry<'_>, offset: usize) -> u8 {
    match entry.name.get(offset) {
        Some(&byte) => byte,
        None => sort_suffix(entry.mode as u8),
    }
}

/// Only a directory sorts as if its name ended in a slash.
fn sort_suffix(mode: u8) -> u8 {
    const DIRECTORY: u8 = TreeMode::Tree as u8;
    if mode == DIRECTORY { b'/' } else { 0 }
}

pub fn validate_order(entries: &[TreeEntry<'_>]) -> Result<(), KernelError> {
    let mut offset = 1;
    while offset < entries.len() {
        if compare(&entries[offset - 1], &entries[offset]) != Ordering::Less {
            return Err(KernelError::InvalidTreeOrder);
        }
        offset += 1;
    }
    offset = 0;
    while offset < entries.len() {
        let entry = entries[offset];
        // A file and directory of the same name can be separated by siblings.
        if entry.mode == TreeMode::Tree {
            let file = TreeEntry {
                mode: TreeMode::File,
                ..entry
            };
            let mut low = 0;
            let mut high = offset;
            while low < high {
                let mid = low + (high - low) / 2;
                match compare(&entries[mid], &file) {
                    Ordering::Less => low = mid + 1,
                    Ordering::Equal => return Err(KernelError::InvalidTreeOrder),
                    Ordering::Greater => high = mid,
                }
            }
        }
        offset += 1;
    }
    Ok(())
}

/// A space separates the mode from the name in a raw tree entry.
pub fn mode_separator(byte: u8) -> bool {
    byte == b' '
}

/// A NUL separates the name from the binary object ID.
pub fn name_terminator(byte: u8) -> bool {
    byte == 0
}

/// Per-tree findings for fsck. Numeric modes that normal readers reject
/// can still identify edges for connectivity checks. Never materialize
/// entries decoded through this interface.
#[derive(Default)]
pub struct ModeAudit {
    pub zero_padded: bool,
    pub bad_mode: bool,
    pub legacy_664: bool,
}

impl ModeAudit {
    pub fn parse_entry<'a>(
        &mut self,
        bytes: &'a [u8],
        kind: HashKind,
    ) -> Result<(TreeEntry<'a>, &'a [u8]), KernelError> {
        parse_entry_with_audit(bytes, kind, Some(self))
    }

    pub fn inspect(&mut self, bytes: &[u8]) -> Result<TreeMode, KernelError> {
        self.zero_padded |= bytes.first() == Some(&b'0');
        let mut digits = bytes;
        while let [b'0', rest @ ..] = digits {
            digits = rest;
        }
        let mode = match TreeMode::parse(digits) {
            Ok(mode) => mode,
            Err(_) => {
                if bytes.is_empty() || digits.len() > 6 {
                    return Err(KernelError::InvalidTreeMode);
                }
                let mut value = 0u32;
                for &digit in digits {
                    if !crate::resolve_undo::mode_digit(digit) {
                        return Err(KernelError::InvalidTreeMode);
                    }
                    value = value * 8 + u32::from(digit - b'0');
                }
                // Unknown types, like gitlinks, contribute no local edge.
                match value & 0o170000 {
                    0o040000 => TreeMode::Tree,
                    0o100000 => TreeMode::File,
                    0o120000 => TreeMode::Symlink,
                    _ => TreeMode::Gitlink,
                }
            }
        };
        if digits == b"100664" {
            self.legacy_664 = true;
        } else if digits != mode.wire() {
            self.bad_mode = true;
        }
        Ok(mode)
    }
}

/// Parse one raw tree entry and return the remaining bytes.
pub fn parse_entry(bytes: &[u8], kind: HashKind) -> Result<(TreeEntry<'_>, &[u8]), KernelError> {
    parse_entry_with_audit(bytes, kind, None)
}

fn parse_entry_with_audit<'a>(
    bytes: &'a [u8],
    kind: HashKind,
    audit: Option<&mut ModeAudit>,
) -> Result<(TreeEntry<'a>, &'a [u8]), KernelError> {
    let mut separator = 0;
    while separator < bytes.len() && !mode_separator(bytes[separator]) {
        separator += 1;
    }
    if separator == bytes.len() {
        return Err(KernelError::Truncated);
    }
    let mode = match audit {
        Some(checks) => checks.inspect(&bytes[..separator])?,
        None => TreeMode::parse(&bytes[..separator])?,
    };
    let start = separator + 1;
    let mut end = start;
    while end < bytes.len() && !name_terminator(bytes[end]) {
        end += 1;
    }
    if end == bytes.len() {
        return Err(KernelError::Truncated);
    }
    let name = &bytes[start..end];
    path::validate_component(name)?;
    let raw = &bytes[end + 1..];
    let (oid, remaining) = raw
        .split_at_checked(kind.byte_len())
        .ok_or(KernelError::Truncated)?;
    Ok((
        TreeEntry {
            mode,
            name,
            oid: Oid::from_bytes(kind, oid)?,
        },
        remaining,
    ))
}

pub fn decode(mut bytes: &[u8], kind: HashKind) -> Result<Vec<TreeEntry<'_>>, KernelError> {
    let mut entries = Vec::new();
    while !bytes.is_empty() {
        let (entry, remaining) = parse_entry(bytes, kind)?;
        entries
            .try_reserve(1)
            .map_err(|_| KernelError::Allocation)?;
        entries.push(entry);
        bytes = remaining;
    }
    validate_order(&entries)?;
    Ok(entries)
}

/// The mode and binary ID occupy `fixed` bytes. Reserve a space and a NUL
/// around the name. Zero denotes overflow and cannot be an entry length.
fn checked_entry_len(fixed: u64, name_len: u64) -> u64 {
    const MAX_FIELDS: u64 = u64::MAX - 2;
    if fixed <= MAX_FIELDS && name_len <= MAX_FIELDS - fixed {
        fixed + name_len + 2
    } else {
        0
    }
}

/// Encode entries already in canonical order. Reject duplicate or unsafe names.
pub fn encode(entries: &[TreeEntry<'_>], kind: HashKind) -> Result<Vec<u8>, KernelError> {
    let mut size = 0usize;
    let mut offset = 0;
    while offset < entries.len() {
        let entry = entries[offset];
        path::validate_component(entry.name)?;
        if entry.oid.kind() != kind {
            return Err(KernelError::InvalidOid);
        }
        let fixed = entry.mode.wire().len() + kind.byte_len();
        let len = checked_entry_len(fixed as u64, entry.name.len() as u64);
        if len == 0 {
            return Err(KernelError::Overflow);
        }
        let len = usize::try_from(len).map_err(|_| KernelError::Overflow)?;
        size = size.checked_add(len).ok_or(KernelError::Overflow)?;
        offset += 1;
    }
    validate_order(entries)?;

    let mut output = buffer(size)?;
    offset = 0;
    while offset < entries.len() {
        let entry = entries[offset];
        output.extend_from_slice(entry.mode.wire());
        output.push(b' ');
        output.extend_from_slice(entry.name);
        output.push(0);
        output.extend_from_slice(entry.oid.as_bytes());
        offset += 1;
    }
    Ok(output)
}

#[test]
fn entry_lengths_include_both_delimiters() -> Result<(), KernelError> {
    for fixed in [0, 25, 26, 37, 38, u64::MAX - 2, u64::MAX - 1, u64::MAX] {
        let last = u64::MAX.saturating_sub(fixed).saturating_sub(2);
        for name in [0, 1, last, last + 1, last + 2, u64::MAX] {
            let wide = u128::from(fixed) + u128::from(name) + 2;
            assert_eq!(
                checked_entry_len(fixed, name),
                u64::try_from(wide).unwrap_or(0)
            );
        }
    }
    for (oid, width) in [(Oid::Sha1([1; 20]), 20), (Oid::Sha256([2; 32]), 32)] {
        let entries = [
            TreeEntry {
                mode: TreeMode::Tree,
                name: b"a",
                oid,
            },
            TreeEntry {
                mode: TreeMode::File,
                name: b"bb",
                oid,
            },
        ];
        let bytes = encode(&entries, oid.kind())?;
        let first = b"40000 a\0".len() + width;
        assert_eq!(bytes.len(), first + b"100644 bb\0".len() + width);
        assert!(bytes[first..].starts_with(b"100644 bb\0"));
        assert_eq!(decode(&bytes, oid.kind())?, entries);
    }
    Ok(())
}

#[test]
fn only_directories_sort_after_a_dot_suffix() {
    for mode in 0..=255 {
        assert_eq!(sort_suffix(mode), if mode == 0 { 47 } else { 0 });
    }
    for mode in [
        TreeMode::Tree,
        TreeMode::File,
        TreeMode::Executable,
        TreeMode::Symlink,
        TreeMode::Gitlink,
    ] {
        let entry = TreeEntry {
            mode,
            name: b"a",
            oid: Oid::Sha1([0; 20]),
        };
        let sibling = TreeEntry {
            name: b"a.b",
            ..entry
        };
        assert_eq!(compare(&entry, &sibling).is_gt(), mode == TreeMode::Tree);
    }
}

#[test]
fn historic_permissions_preserve_only_owner_execute() -> Result<(), KernelError> {
    for bits in 0..=0o777 {
        let raw = alloc::format!("100{bits:03o}");
        let expected = if bits & 0o100 == 0 {
            b"100644"
        } else {
            b"100755"
        };
        assert_eq!(TreeMode::parse(raw.as_bytes())?.wire(), expected);
    }
    for slot in 3..6 {
        for byte in 0..=255 {
            let mut raw = *b"100664";
            raw[slot] = byte;
            assert_eq!(TreeMode::parse(&raw).is_ok(), (b'0'..=b'7').contains(&byte));
        }
    }
    for raw in [
        b"040000".as_slice(),
        b"0100644",
        b"000000",
        b"10064",
        b"104755",
        b"120777",
        b"140000",
        b"160001",
    ] {
        assert_eq!(TreeMode::parse(raw), Err(KernelError::InvalidTreeMode));
    }
    Ok(())
}
