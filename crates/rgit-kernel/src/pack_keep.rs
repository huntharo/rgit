//! A transport note is the only kind of pack pin maintenance may reclaim.
//! Unknown bytes always mean a permanent pin.

/// Longest verb, ten decimal digits, a 255-byte hostname, separators and LF.
pub const MAX_NOTE: usize = b"receive-pack ".len() + 10 + b" on ".len() + 255 + 1;

/// Return a positive, single-process PID only for a canonical local note.
/// Neither a PID-only legacy note nor a hostname alias establishes ownership.
pub fn local_owner(note: &[u8], host: &[u8]) -> Option<i32> {
    if note.len() > MAX_NOTE || host.is_empty() || host.len() > 255 {
        return None;
    }
    let mut i = 0;
    while i < host.len() {
        let byte = host[i];
        if !byte.is_ascii_alphanumeric() && !matches!(byte, b'.' | b'-' | b'_') {
            return None;
        }
        i += 1;
    }
    let body = if let Some(rest) = note.strip_prefix(b"fetch-pack ") {
        rest
    } else {
        note.strip_prefix(b"receive-pack ")?
    };
    let digits = body
        .strip_suffix(b"\n")?
        .strip_suffix(host)?
        .strip_suffix(b" on ")?;
    if digits.is_empty() || digits[0] == b'0' || digits.len() > 10 {
        return None;
    }
    let mut pid = 0i32;
    let mut i = 0;
    while i < digits.len() {
        let byte = digits[i];
        if !byte.is_ascii_digit() {
            return None;
        }
        pid = pid.checked_mul(10)?.checked_add(i32::from(byte - b'0'))?;
        i += 1;
    }
    Some(pid)
}

/// An absent cutoff represents `never`. Equality still protects the pin.
pub fn expired(mtime: (i64, u32), cutoff: Option<(i64, u32)>) -> bool {
    match cutoff {
        None => false,
        Some((seconds, nanos)) => mtime.0 < seconds || (mtime.0 == seconds && mtime.1 < nanos),
    }
}

/// Only standalone temporary basenames, never a sidecar, lock or path.
pub fn temporary(name: &[u8]) -> bool {
    let suffix = if let Some(rest) = name.strip_prefix(b"tmp_pack_") {
        rest
    } else if let Some(rest) = name.strip_prefix(b"tmp_idx_") {
        rest
    } else {
        return false;
    };
    let mut i = 0;
    while i < suffix.len() {
        if !suffix[i].is_ascii_alphanumeric() {
            return false;
        }
        i += 1;
    }
    !suffix.is_empty()
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::{format, vec};

    #[test]
    fn only_canonical_local_transport_notes_have_owners() {
        for verb in ["fetch-pack", "receive-pack"] {
            for pid in [1, 9, 10, 100_001, i32::MAX] {
                for host in ["a", "host-02.LAN", "dev_node", &"x".repeat(255)] {
                    let note = format!("{verb} {pid} on {host}\n");
                    assert_eq!(local_owner(note.as_bytes(), host.as_bytes()), Some(pid));
                    assert_eq!(local_owner(note.as_bytes(), b"foreign"), None);
                    for end in 0..note.len() {
                        assert_eq!(local_owner(&note.as_bytes()[..end], host.as_bytes()), None);
                    }
                }
            }
            for bad in [
                "",
                "0",
                "00",
                "01",
                "+1",
                "-1",
                " 3",
                "4 ",
                "1.0",
                "4\0",
                "5\t",
                "2147483648",
                "4294967295",
                "9999999999999999999999",
            ] {
                assert_eq!(
                    local_owner(format!("{verb} {bad} on h\n").as_bytes(), b"h"),
                    None
                );
            }
            for host in [
                "",
                " ",
                "a b",
                "a\n",
                "a\r",
                "h\0",
                "h\t",
                "π",
                &"a".repeat(256),
            ] {
                assert_eq!(
                    local_owner(format!("{verb} 7 on {host}\n").as_bytes(), host.as_bytes()),
                    None
                );
            }
            // Replace every separator, letter and terminator by every other byte.
            let original = format!("{verb} 7 on h\n");
            for i in 0..original.len() {
                for b in 0..=255u8 {
                    let mut note = original.as_bytes().to_vec();
                    if note[i] == b || (note[i] == b'7' && matches!(b, b'1'..=b'9')) {
                        continue;
                    }
                    note[i] = b;
                    assert_eq!(local_owner(&note, b"h"), None, "{note:?}");
                }
            }
        }
        for bad in [
            b"".as_slice(),
            b"admin pin\n",
            b"fetch-pack 5\n",
            b"fetch-pack 1 on H\n",
            b"fetch-pack 1 on h\n\n",
            b"fetch-pack 1 on h\r\n",
            b"fetch-pack 1 on h\ncustom\n",
            b" fetch-pack 1 on h\n",
            b"fetch-pack 1 on h\n\0",
            &vec![b'x'; MAX_NOTE + 1],
        ] {
            assert_eq!(local_owner(bad, b"h"), None);
        }
        assert_eq!(local_owner(b"fetch-pack 9 on \xff\n", b"\xff"), None);
    }

    #[test]
    fn strict_expiry_and_temporary_names() {
        for time in [(9, 999_999_999), (10, 0), (10, 1), (10, 2), (11, 0)] {
            assert!(!expired(time, None));
            assert_eq!(expired(time, Some((10, 1))), time < (10, 1));
        }
        for prefix in ["tmp_pack_", "tmp_idx_"] {
            for suffix in ["p9nT1B", "abcdef", "000001"] {
                assert!(temporary(format!("{prefix}{suffix}").as_bytes()));
            }
            for suffix in ["", "../a", "a.idx", "a.keep", "a.lock", "a.pack", "foo\0"] {
                assert!(!temporary(format!("{prefix}{suffix}").as_bytes()));
            }
        }
        assert!(!temporary(b"pack-tmp_pack_foo"));
    }
}
