//! Cross-platform pure Windows protocol, path, reparse, directory-record,
//! error-classification, and monitor-pipe state-machine logic.
//!
//! Keeping these decoders and state machines independent of Win32 handles lets
//! every platform exercise all boundary, truncation, overflow, surrogate, and
//! error-classification invariants alongside the native Windows syscall tests.

#![forbid(unsafe_code)]

use std::io;
use std::time::{Duration, Instant};

pub const MAX_LEAF: usize = 255;
pub const SYMLINK_HEADER: usize = 20;

pub const FILE_ATTRIBUTE_DIRECTORY: u32 = 0x0000_0010;
pub const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0000_0400;
pub const IO_REPARSE_TAG_SYMLINK: u32 = 0xA000_000C;

pub const ERROR_INVALID_FUNCTION: u32 = 1;
pub const ERROR_ACCESS_DENIED: u32 = 5;
pub const ERROR_SHARING_VIOLATION: u32 = 32;
pub const ERROR_NOT_SUPPORTED: u32 = 50;
pub const ERROR_INVALID_PARAMETER: u32 = 87;
pub const ERROR_BROKEN_PIPE: u32 = 109;
pub const ERROR_CALL_NOT_IMPLEMENTED: u32 = 120;
pub const ERROR_INVALID_LEVEL: u32 = 124;
pub const ERROR_NO_DATA: u32 = 232;
pub const ERROR_DELETE_PENDING: u32 = 303;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    File,
    Directory,
    Symlink,
    Other,
}

/// Validate a single NT relative leaf component encoded as UTF-16 code units.
/// Unpaired UTF-16 surrogates are preserved faithfully; only empty names,
/// `.`, `..`, names exceeding `MAX_LEAF`, and NUL / `/` / `\` / `:` are rejected.
pub fn validate_leaf_units(units: &[u16]) -> io::Result<()> {
    if units.is_empty()
        || units.len() > MAX_LEAF
        || units == [u16::from(b'.')]
        || units == [u16::from(b'.'), u16::from(b'.')]
        || units
            .iter()
            .any(|c| [0, u16::from(b'/'), u16::from(b'\\'), u16::from(b':')].contains(c))
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "expected one NT file name",
        ));
    }
    Ok(())
}

/// Classify a Windows filesystem entry from `FILE_ATTRIBUTE_TAG_INFO` fields.
/// Reparse points take precedence over `FILE_ATTRIBUTE_DIRECTORY` so directory
/// junctions and directory symlinks are never misclassified as plain directories.
pub fn classify_kind(file_attributes: u32, reparse_tag: u32) -> Kind {
    if file_attributes & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
        return if reparse_tag == IO_REPARSE_TAG_SYMLINK {
            Kind::Symlink
        } else {
            Kind::Other
        };
    }
    if file_attributes & FILE_ATTRIBUTE_DIRECTORY != 0 {
        Kind::Directory
    } else {
        Kind::File
    }
}

/// Parse a `REPARSE_DATA_BUFFER` payload returned by `FSCTL_GET_REPARSE_POINT`
/// for a symbolic link into UTF-16 code units.
pub fn parse_symlink_reparse_data(data: &[u8]) -> io::Result<Vec<u16>> {
    let malformed = || io::Error::new(io::ErrorKind::InvalidData, "invalid symlink reparse data");
    if data.len() < SYMLINK_HEADER {
        return Err(malformed());
    }
    if data[..4] != IO_REPARSE_TAG_SYMLINK.to_le_bytes() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "not a Windows symbolic link",
        ));
    }
    let word = |at: usize| u16::from_le_bytes([data[at], data[at + 1]]) as usize;
    let print_len = word(14);
    let (offset, len) = if print_len == 0 {
        (word(8), word(10))
    } else {
        (word(12), print_len)
    };
    let data_end = 8usize.checked_add(word(4)).ok_or_else(malformed)?;
    let path_end = offset.checked_add(len).ok_or_else(malformed)?;
    let path = data
        .get(SYMLINK_HEADER..data_end)
        .and_then(|path| path.get(offset..path_end))
        .filter(|_| offset.is_multiple_of(2) && len.is_multiple_of(2) && len > 0)
        .ok_or_else(malformed)?;
    let wide: Vec<u16> = path
        .as_chunks::<2>()
        .0
        .iter()
        .map(|&pair| u16::from_le_bytes(pair))
        .collect();
    // If there is no print name, convert the absolute NT substitute prefix
    // (`\??\`) to its equivalent Win32 verbatim prefix (`\\?\`, including UNC).
    let nt_prefix = [92, 63, 63, 92];
    if print_len == 0 && wide.starts_with(&nt_prefix) {
        let mut verbatim = Vec::with_capacity(wide.len());
        verbatim.extend_from_slice(&[92, 92, 63, 92]);
        verbatim.extend_from_slice(&wide[nt_prefix.len()..]);
        return Ok(verbatim);
    }
    Ok(wide)
}

/// Decode a chain of `FILE_FULL_DIR_INFO` records from an aligned byte buffer,
/// skipping `.` and `..` while validating offsets, alignment, and name bounds.
pub fn parse_directory_records(
    mut buffer: &[u8],
    name_offset: usize,
    length_offset: usize,
) -> io::Result<Vec<Vec<u16>>> {
    let malformed = || io::Error::new(io::ErrorKind::InvalidData, "invalid NT directory record");
    let mut output = Vec::new();
    loop {
        let next = u32::from_le_bytes(*buffer.first_chunk().ok_or_else(malformed)?) as usize;
        let record = if next == 0 {
            buffer
        } else {
            buffer.get(..next).ok_or_else(malformed)?
        };
        let bytes = u32::from_le_bytes(
            *record
                .get(length_offset..)
                .and_then(<[u8]>::first_chunk)
                .ok_or_else(malformed)?,
        ) as usize;
        if bytes == 0 || !bytes.is_multiple_of(2) || bytes > MAX_LEAF * size_of::<u16>() {
            return Err(malformed());
        }
        let name_end = name_offset.checked_add(bytes).ok_or_else(malformed)?;
        let wide: Vec<u16> = record
            .get(name_offset..name_end)
            .ok_or_else(malformed)?
            .as_chunks::<2>()
            .0
            .iter()
            .map(|&pair| u16::from_le_bytes(pair))
            .collect();
        if wide != [u16::from(b'.')] && wide != [u16::from(b'.'), u16::from(b'.')] {
            output.push(wide);
        }
        if next == 0 {
            return Ok(output);
        }
        buffer = &buffer[next..];
    }
}

/// Strip a leading Win32 verbatim prefix (`\\?\`) from UTF-16 path units.
pub fn strip_verbatim_prefix(units: &[u16]) -> &[u16] {
    let prefix = [
        u16::from(b'\\'),
        u16::from(b'\\'),
        u16::from(b'?'),
        u16::from(b'\\'),
    ];
    units.strip_prefix(&prefix).unwrap_or(units)
}

/// Convert a canonicalized repository path (with optional `\\?\` prefix) into
/// Git for Windows' FSMonitor named-pipe path (`\\.\pipe\<path>\fsmonitor--daemon.ipc`).
pub fn format_monitor_pipe_name(canonical_units: &[u16]) -> io::Result<Vec<u16>> {
    let stripped = strip_verbatim_prefix(canonical_units);
    if stripped.get(1) != Some(&u16::from(b':')) || stripped.contains(&0) {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    let mut path = stripped.to_vec();
    path[1] = u16::from(b'_');
    let mut name: Vec<u16> = r"\\.\pipe\".encode_utf16().collect();
    name.extend(path);
    name.extend(r"\fsmonitor--daemon.ipc".encode_utf16());
    Ok(name)
}

pub fn is_namespace_busy_code(code: u32) -> bool {
    matches!(
        code,
        ERROR_ACCESS_DENIED | ERROR_SHARING_VIOLATION | ERROR_DELETE_PENDING
    )
}

pub fn is_deletion_deferred_code(code: u32) -> bool {
    matches!(code, ERROR_DELETE_PENDING | ERROR_SHARING_VIOLATION)
}

pub fn is_deletion_pending_code(code: u32) -> bool {
    code == ERROR_DELETE_PENDING
}

pub fn is_unsupported_error(kind: io::ErrorKind, raw_os_error: Option<i32>) -> bool {
    kind == io::ErrorKind::Unsupported
        || matches!(
            raw_os_error.map(|code| code as u32),
            Some(
                ERROR_INVALID_FUNCTION
                    | ERROR_NOT_SUPPORTED
                    | ERROR_INVALID_PARAMETER
                    | ERROR_CALL_NOT_IMPLEMENTED
                    | ERROR_INVALID_LEVEL
            )
        )
}

pub fn retry_namespace_with_sleep<T, E>(
    mut operation: impl FnMut() -> Result<T, E>,
    busy: impl Fn(&E) -> bool,
    mut sleep: impl FnMut(Duration),
) -> Result<T, E> {
    for _ in 0..8 {
        match operation() {
            Err(error) if busy(&error) => sleep(Duration::from_millis(1)),
            result => return result,
        }
    }
    operation()
}

/// Classify a single non-blocking `ReadFile` result on a `PIPE_NOWAIT` monitor
/// pipe:
/// - `Ok(Some(n))` with `n > 0`: bytes read
/// - `Ok(Some(0))`: peer closed (`ERROR_BROKEN_PIPE` -> clean EOF)
/// - `Ok(None)`: zero bytes available yet (retry until deadline)
/// - `Err(err)`: `ERROR_NO_DATA` (retry until deadline) or fatal I/O error
pub fn classify_pipe_read(
    success: bool,
    count: u32,
    last_error: Option<io::Error>,
) -> io::Result<Option<usize>> {
    if success {
        return Ok((count != 0).then_some(count as usize));
    }
    let error = last_error.unwrap_or_else(|| io::Error::other("missing pipe error"));
    if error.raw_os_error() == Some(ERROR_BROKEN_PIPE as i32) {
        Ok(Some(0))
    } else {
        Err(error)
    }
}

/// Drive a non-blocking monitor pipe operation until it yields bytes/EOF,
/// returns a fatal error, or exceeds `end`.
pub fn poll_until_deadline(
    end: Instant,
    mut now: impl FnMut() -> Instant,
    mut operation: impl FnMut() -> io::Result<Option<usize>>,
    mut sleep: impl FnMut(Duration),
) -> io::Result<usize> {
    loop {
        let current = now();
        if current >= end {
            return Err(io::ErrorKind::TimedOut.into());
        }
        match operation() {
            Ok(Some(count)) => return Ok(count),
            Ok(None) => {}
            Err(error) if error.raw_os_error() == Some(ERROR_NO_DATA as i32) => {}
            Err(error) => return Err(error),
        }
        sleep((end - current).min(Duration::from_millis(2)));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn utf16(s: &str) -> Vec<u16> {
        s.encode_utf16().collect()
    }

    fn build_symlink_reparse(
        tag: u32,
        sub_offset: u16,
        sub_len: u16,
        print_offset: u16,
        print_len: u16,
        flags: u32,
        path_buf: &[u8],
    ) -> Vec<u8> {
        let data_len = (12 + path_buf.len()) as u16;
        let mut buf = Vec::with_capacity(SYMLINK_HEADER + path_buf.len());
        buf.extend_from_slice(&tag.to_le_bytes());
        buf.extend_from_slice(&data_len.to_le_bytes());
        buf.extend_from_slice(&0u16.to_le_bytes()); // reserved
        buf.extend_from_slice(&sub_offset.to_le_bytes());
        buf.extend_from_slice(&sub_len.to_le_bytes());
        buf.extend_from_slice(&print_offset.to_le_bytes());
        buf.extend_from_slice(&print_len.to_le_bytes());
        buf.extend_from_slice(&flags.to_le_bytes());
        buf.extend_from_slice(path_buf);
        buf
    }

    fn utf16_le_bytes(units: &[u16]) -> Vec<u8> {
        let mut out = Vec::with_capacity(units.len() * 2);
        for &u in units {
            out.extend_from_slice(&u.to_le_bytes());
        }
        out
    }

    fn build_dir_buffer(entries: &[&[u16]]) -> Vec<u8> {
        // Match FILE_FULL_DIR_INFO layout: NextEntryOffset at 0, FileNameLength at 60, FileName at 68.
        const LENGTH_OFF: usize = 60;
        const NAME_OFF: usize = 68;
        let mut buf = Vec::new();
        for (idx, name) in entries.iter().enumerate() {
            let name_bytes = utf16_le_bytes(name);
            let raw_len = NAME_OFF + name_bytes.len();
            let aligned_len = (raw_len + 7) & !7;
            let next = if idx + 1 == entries.len() {
                0u32
            } else {
                aligned_len as u32
            };
            let start = buf.len();
            buf.resize(start + aligned_len, 0);
            buf[start..start + 4].copy_from_slice(&next.to_le_bytes());
            buf[start + LENGTH_OFF..start + LENGTH_OFF + 4]
                .copy_from_slice(&(name_bytes.len() as u32).to_le_bytes());
            buf[start + NAME_OFF..start + NAME_OFF + name_bytes.len()].copy_from_slice(&name_bytes);
        }
        buf
    }

    #[test]
    fn leaf_validation_covers_boundaries_forbidden_chars_and_unpaired_surrogates() {
        for bad in [
            utf16(""),
            utf16("."),
            utf16(".."),
            utf16("a/b"),
            utf16("a\\b"),
            utf16("a:stream"),
            utf16("C:foo"),
            vec![b'a' as u16, 0, b'b' as u16],
            vec![b'x' as u16; MAX_LEAF + 1],
        ] {
            let err = validate_leaf_units(&bad).err();
            assert_eq!(
                err.map(|e| e.kind()),
                Some(io::ErrorKind::InvalidInput),
                "{bad:?}"
            );
        }

        // Exact MAX_LEAF, leading/trailing dots beyond `.`/`..`, and unpaired UTF-16 surrogates pass.
        for good in [
            utf16("a"),
            utf16("..."),
            utf16(".git"),
            vec![b'x' as u16; MAX_LEAF],
            vec![0xD800],
            vec![0xDFFF, b'a' as u16],
        ] {
            assert!(validate_leaf_units(&good).is_ok(), "{good:?}");
        }
    }

    #[test]
    fn kind_classification_prioritizes_reparse_points_over_directory_bit() {
        assert_eq!(classify_kind(0, 0), Kind::File);
        assert_eq!(classify_kind(FILE_ATTRIBUTE_DIRECTORY, 0), Kind::Directory);
        assert_eq!(
            classify_kind(FILE_ATTRIBUTE_REPARSE_POINT, IO_REPARSE_TAG_SYMLINK),
            Kind::Symlink
        );
        // Directory symlink is still Symlink, never plain Directory.
        assert_eq!(
            classify_kind(
                FILE_ATTRIBUTE_DIRECTORY | FILE_ATTRIBUTE_REPARSE_POINT,
                IO_REPARSE_TAG_SYMLINK
            ),
            Kind::Symlink
        );
        // NTFS mount point / junction (0xA000_0003) must classify as Other, never Directory or Symlink.
        assert_eq!(
            classify_kind(
                FILE_ATTRIBUTE_DIRECTORY | FILE_ATTRIBUTE_REPARSE_POINT,
                0xA000_0003
            ),
            Kind::Other
        );
        assert_eq!(classify_kind(FILE_ATTRIBUTE_REPARSE_POINT, 0), Kind::Other);
    }

    #[test]
    fn symlink_reparse_prefers_print_name_and_rewrites_nt_prefix_when_absent() {
        let sub = utf16_le_bytes(&utf16(r"\??\C:\repo\target"));
        let print = utf16_le_bytes(&utf16(r"C:\repo\target"));
        let mut payload = Vec::new();
        payload.extend_from_slice(&sub);
        payload.extend_from_slice(&print);

        // When print name is present, return it verbatim.
        let with_print = build_symlink_reparse(
            IO_REPARSE_TAG_SYMLINK,
            0,
            sub.len() as u16,
            sub.len() as u16,
            print.len() as u16,
            0,
            &payload,
        );
        assert_eq!(
            parse_symlink_reparse_data(&with_print).ok(),
            Some(utf16(r"C:\repo\target"))
        );

        // When print name is absent and substitute name starts with `\??\`, rewrite to `\\?\`.
        let sub_only =
            build_symlink_reparse(IO_REPARSE_TAG_SYMLINK, 0, sub.len() as u16, 0, 0, 0, &sub);
        assert_eq!(
            parse_symlink_reparse_data(&sub_only).ok(),
            Some(utf16(r"\\?\C:\repo\target"))
        );

        // Verbatim UNC (`\??\UNC\server\share` -> `\\?\UNC\server\share`).
        let unc = utf16_le_bytes(&utf16(r"\??\UNC\server\share\file"));
        let unc_buf =
            build_symlink_reparse(IO_REPARSE_TAG_SYMLINK, 0, unc.len() as u16, 0, 0, 0, &unc);
        assert_eq!(
            parse_symlink_reparse_data(&unc_buf).ok(),
            Some(utf16(r"\\?\UNC\server\share\file"))
        );

        // Relative symlink without print name is preserved without prefix rewrite.
        let rel = utf16_le_bytes(&utf16(r"..\sibling"));
        let rel_buf =
            build_symlink_reparse(IO_REPARSE_TAG_SYMLINK, 0, rel.len() as u16, 0, 0, 1, &rel);
        assert_eq!(
            parse_symlink_reparse_data(&rel_buf).ok(),
            Some(utf16(r"..\sibling"))
        );

        // Unpaired surrogate in symlink target is preserved.
        let raw_units = [b'a' as u16, 0xD83D, b'b' as u16];
        let raw_bytes = utf16_le_bytes(&raw_units);
        let raw_buf = build_symlink_reparse(
            IO_REPARSE_TAG_SYMLINK,
            0,
            raw_bytes.len() as u16,
            0,
            0,
            1,
            &raw_bytes,
        );
        assert_eq!(
            parse_symlink_reparse_data(&raw_buf).ok(),
            Some(raw_units.to_vec())
        );
    }

    #[test]
    fn symlink_reparse_rejects_truncation_wrong_tag_odd_lengths_and_oob_slices() {
        let sub = utf16_le_bytes(&utf16("target"));
        let valid =
            build_symlink_reparse(IO_REPARSE_TAG_SYMLINK, 0, sub.len() as u16, 0, 0, 1, &sub);
        // Every prefix shorter than full valid payload must fail cleanly.
        for cut in 0..valid.len() {
            assert!(
                parse_symlink_reparse_data(&valid[..cut]).is_err(),
                "prefix {cut}"
            );
        }

        // Wrong reparse tag (mount point) -> InvalidInput.
        let mount = build_symlink_reparse(0xA000_0003, 0, sub.len() as u16, 0, 0, 0, &sub);
        assert_eq!(
            parse_symlink_reparse_data(&mount).err().map(|e| e.kind()),
            Some(io::ErrorKind::InvalidInput)
        );

        // Odd length, odd offset, zero length, and offset+len overflow -> InvalidData.
        for (sub_off, sub_len, pr_off, pr_len) in [
            (0, 0, 0, 0),
            (0, 3, 0, 0),
            (1, 2, 0, 0),
            (0, 2, 1, 2),
            (0, 2, 0, 3),
            (u16::MAX, 2, 0, 0),
            (0, (sub.len() + 2) as u16, 0, 0),
        ] {
            let bad = build_symlink_reparse(
                IO_REPARSE_TAG_SYMLINK,
                sub_off,
                sub_len,
                pr_off,
                pr_len,
                0,
                &sub,
            );
            assert_eq!(
                parse_symlink_reparse_data(&bad).err().map(|e| e.kind()),
                Some(io::ErrorKind::InvalidData),
                "({sub_off}, {sub_len}, {pr_off}, {pr_len})"
            );
        }
    }

    #[test]
    fn directory_record_parser_chains_entries_skips_dots_and_rejects_corruption() {
        const LENGTH_OFF: usize = 60;
        const NAME_OFF: usize = 68;
        let surrogate = [0xD800u16, b'x' as u16];
        let entries: [&[u16]; 5] = [
            &utf16("."),
            &utf16(".."),
            &utf16("alpha"),
            &surrogate,
            &utf16("omega"),
        ];
        let buf = build_dir_buffer(&entries);
        let parsed = parse_directory_records(&buf, NAME_OFF, LENGTH_OFF);
        assert_eq!(
            parsed.ok(),
            Some(vec![utf16("alpha"), surrogate.to_vec(), utf16("omega")])
        );

        // Empty or truncated buffers fail with InvalidData.
        assert_eq!(
            parse_directory_records(&[], NAME_OFF, LENGTH_OFF)
                .err()
                .map(|e| e.kind()),
            Some(io::ErrorKind::InvalidData)
        );
        // Last record's name ends 2 bytes before the 8-byte aligned buffer tail ("omega" is 10 bytes).
        for cut in [1, 3, 4, 60, 64, 68, buf.len() - 3] {
            assert_eq!(
                parse_directory_records(&buf[..cut], NAME_OFF, LENGTH_OFF)
                    .err()
                    .map(|e| e.kind()),
                Some(io::ErrorKind::InvalidData),
                "cut={cut}"
            );
        }

        // Odd byte length, zero byte length, oversized length, and out-of-bounds NextEntryOffset fail.
        for (off, val) in [
            (LENGTH_OFF, 0u32),
            (LENGTH_OFF, 3u32),
            (LENGTH_OFF, ((MAX_LEAF + 1) * 2) as u32),
            (0, (buf.len() + 8) as u32),
        ] {
            let mut bad = buf.clone();
            bad[off..off + 4].copy_from_slice(&val.to_le_bytes());
            assert_eq!(
                parse_directory_records(&bad, NAME_OFF, LENGTH_OFF)
                    .err()
                    .map(|e| e.kind()),
                Some(io::ErrorKind::InvalidData),
                "off={off} val={val}"
            );
        }
    }

    #[test]
    fn monitor_pipe_name_strips_verbatim_prefix_and_validates_drive_and_nul() {
        let verbatim = utf16(r"\\?\C:\Users\dev\repo\.git");
        let plain = utf16(r"C:\Users\dev\repo\.git");
        let expected = utf16(r"\\.\pipe\C_\Users\dev\repo\.git\fsmonitor--daemon.ipc");
        assert_eq!(
            format_monitor_pipe_name(&verbatim).ok(),
            Some(expected.clone())
        );
        assert_eq!(format_monitor_pipe_name(&plain).ok(), Some(expected));

        // Reject UNC/missing drive colon, empty path, short path, and interior NUL.
        for bad in [
            utf16(""),
            utf16("C"),
            utf16(r"\\?\UNC\server\share\repo\.git"),
            utf16(r"/unix/path/.git"),
            vec![b'C' as u16, b':' as u16, b'\\' as u16, 0, b'a' as u16],
        ] {
            assert_eq!(
                format_monitor_pipe_name(&bad).err().map(|e| e.kind()),
                Some(io::ErrorKind::InvalidInput),
                "{bad:?}"
            );
        }
    }

    #[test]
    fn error_code_classifiers_and_retry_loop_match_windows_semantics() {
        for code in 0u32..512 {
            assert_eq!(
                is_namespace_busy_code(code),
                matches!(
                    code,
                    ERROR_ACCESS_DENIED | ERROR_SHARING_VIOLATION | ERROR_DELETE_PENDING
                )
            );
            assert_eq!(
                is_deletion_deferred_code(code),
                matches!(code, ERROR_SHARING_VIOLATION | ERROR_DELETE_PENDING)
            );
            assert_eq!(is_deletion_pending_code(code), code == ERROR_DELETE_PENDING);
            assert_eq!(
                is_unsupported_error(io::ErrorKind::Other, Some(code as i32)),
                matches!(
                    code,
                    ERROR_INVALID_FUNCTION
                        | ERROR_NOT_SUPPORTED
                        | ERROR_INVALID_PARAMETER
                        | ERROR_CALL_NOT_IMPLEMENTED
                        | ERROR_INVALID_LEVEL
                )
            );
        }
        assert!(is_unsupported_error(io::ErrorKind::Unsupported, None));
        assert!(!is_unsupported_error(io::ErrorKind::NotFound, None));

        // Exhausted busy errors try exactly 9 times (initial + 8 sleeps) and preserve the error.
        let mut attempts = 0usize;
        let mut sleeps = 0usize;
        let err = retry_namespace_with_sleep(
            || {
                attempts += 1;
                Err::<(), u32>(ERROR_ACCESS_DENIED)
            },
            |&c| is_namespace_busy_code(c),
            |d| {
                assert_eq!(d, Duration::from_millis(1));
                sleeps += 1;
            },
        );
        assert_eq!(err, Err(ERROR_ACCESS_DENIED));
        assert_eq!(attempts, 9);
        assert_eq!(sleeps, 8);

        // Non-busy errors stop on attempt 1 with 0 sleeps.
        let mut attempts = 0usize;
        let mut sleeps = 0usize;
        let err = retry_namespace_with_sleep(
            || {
                attempts += 1;
                Err::<(), u32>(ERROR_INVALID_PARAMETER)
            },
            |&c| is_namespace_busy_code(c),
            |_| sleeps += 1,
        );
        assert_eq!(err, Err(ERROR_INVALID_PARAMETER));
        assert_eq!(attempts, 1);
        assert_eq!(sleeps, 0);

        // Transient busy error recovering on attempt 9 succeeds.
        let mut attempts = 0usize;
        let ok = retry_namespace_with_sleep(
            || {
                attempts += 1;
                if attempts < 9 {
                    Err(ERROR_DELETE_PENDING)
                } else {
                    Ok(42usize)
                }
            },
            |&c| is_namespace_busy_code(c),
            |_| {},
        );
        assert_eq!(ok, Ok(42));
        assert_eq!(attempts, 9);
    }

    #[test]
    fn monitor_pipe_state_machine_distinguishes_eof_retry_timeout_and_fatal_errors() {
        // Broken pipe maps to clean EOF (Some(0)); zero-byte success maps to retry (None).
        assert_eq!(
            classify_pipe_read(
                false,
                0,
                Some(io::Error::from_raw_os_error(ERROR_BROKEN_PIPE as i32))
            )
            .ok(),
            Some(Some(0))
        );
        assert_eq!(classify_pipe_read(true, 0, None).ok(), Some(None));
        assert_eq!(classify_pipe_read(true, 16, None).ok(), Some(Some(16)));
        assert_eq!(
            classify_pipe_read(
                false,
                0,
                Some(io::Error::from_raw_os_error(ERROR_NO_DATA as i32))
            )
            .err()
            .and_then(|e| e.raw_os_error()),
            Some(ERROR_NO_DATA as i32)
        );

        let origin = Instant::now();
        let deadline = origin + Duration::from_millis(5);

        // Silent peer returning ERROR_NO_DATA / Ok(None) hits TimedOut when virtual clock reaches deadline.
        let clock = std::cell::Cell::new(origin);
        let mut calls = 0usize;
        let timed_out = poll_until_deadline(
            deadline,
            || clock.get(),
            || {
                calls += 1;
                if calls % 2 == 1 {
                    Err(io::Error::from_raw_os_error(ERROR_NO_DATA as i32))
                } else {
                    Ok(None)
                }
            },
            |step| {
                assert!(step <= Duration::from_millis(2));
                clock.set(clock.get() + step);
            },
        );
        assert_eq!(
            timed_out.err().map(|e| e.kind()),
            Some(io::ErrorKind::TimedOut)
        );
        assert_eq!(calls, 3);
        assert_eq!(clock.get(), deadline);

        // Peer closing after initial ERROR_NO_DATA yields EOF (Ok(0)).
        let clock = std::cell::Cell::new(origin);
        let mut calls = 0usize;
        let eof = poll_until_deadline(
            deadline,
            || clock.get(),
            || {
                calls += 1;
                if calls == 1 {
                    Err(io::Error::from_raw_os_error(ERROR_NO_DATA as i32))
                } else {
                    classify_pipe_read(
                        false,
                        0,
                        Some(io::Error::from_raw_os_error(ERROR_BROKEN_PIPE as i32)),
                    )
                }
            },
            |step| clock.set(clock.get() + step),
        );
        assert_eq!(eof.ok(), Some(0));
        assert_eq!(calls, 2);

        // Fatal OS error aborts immediately without sleeping.
        let mut slept = false;
        let fatal = poll_until_deadline(
            deadline,
            || origin,
            || Err(io::Error::from_raw_os_error(ERROR_ACCESS_DENIED as i32)),
            |_| slept = true,
        );
        assert_eq!(
            fatal.err().and_then(|e| e.raw_os_error()),
            Some(ERROR_ACCESS_DENIED as i32)
        );
        assert!(!slept);
    }
}
