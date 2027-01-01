//! Native Git fast-import stream interchange.
mod anonymize;
mod export;
mod import;

pub use export::{ExportOptions, Reencode, SignedTags};
#[doc(hidden)]
pub use import::{FastImportWork, last_fast_import_work};
pub use import::{ImportOptions, ImportStats, SignedCommits};

use std::{
    collections::BTreeMap,
    hash::{BuildHasher, Hasher},
    io::{self, BufRead, BufReader, Read, Write},
    path::Path,
};

use rgit_kernel::oid::{HashKind, Oid};

use crate::{
    Error, ObjectId,
    fsx::{Anchor, Root},
    inspection::validate_path,
    plumbing::{quoted_path, split_once},
};

const MAX_LINE: usize = 64 * 1024;
const MAX_DATA: usize = 64 * 1024 * 1024;
const MAX_OBJECTS: usize = 500_000;
const MAX_PATH: usize = 4096;
const MAX_TREE_PATH_BYTES: usize = 32 * 1024 * 1024;
type Marks = BTreeMap<u32, Oid>;
type Tree = BTreeMap<Vec<u8>, (u32, Oid)>;

/// Fast deterministic hasher for already-cryptographic OID keys and u32 mark IDs.
#[derive(Clone, Copy, Default)]
pub(super) struct FastBuildHasher;

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) struct OidKey(pub(super) Oid);

impl std::hash::Hash for OidKey {
    #[inline]
    fn hash<H: Hasher>(&self, state: &mut H) {
        let b = self.0.as_bytes();
        state.write_u64(u64::from_le_bytes([
            b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7],
        ]));
    }
}

#[derive(Default)]
pub(super) struct FastHasher(u64);

impl BuildHasher for FastBuildHasher {
    type Hasher = FastHasher;

    #[inline]
    fn build_hasher(&self) -> Self::Hasher {
        FastHasher(0)
    }
}

impl Hasher for FastHasher {
    #[inline]
    fn finish(&self) -> u64 {
        self.0
    }

    #[inline]
    fn write(&mut self, bytes: &[u8]) {
        const K: u64 = 0x517c_c1b7_2722_0a95;
        if bytes.len() >= 8 {
            let v = u64::from_le_bytes([
                bytes[0], bytes[1], bytes[2], bytes[3], bytes[4], bytes[5], bytes[6], bytes[7],
            ]);
            self.0 = (self.0.rotate_left(5) ^ v).wrapping_mul(K);
            return;
        }
        let mut h = self.0;
        for &b in bytes {
            h = (h.rotate_left(5) ^ u64::from(b)).wrapping_mul(K);
        }
        self.0 = h;
    }

    #[inline]
    fn write_u32(&mut self, i: u32) {
        self.0 = (self.0.rotate_left(5) ^ u64::from(i)).wrapping_mul(0x517c_c1b7_2722_0a95);
    }

    #[inline]
    fn write_u64(&mut self, i: u64) {
        self.0 = (self.0.rotate_left(5) ^ i).wrapping_mul(0x517c_c1b7_2722_0a95);
    }
}

#[inline]
pub(super) fn write_u64_ascii(out: &mut impl Write, value: u64) -> io::Result<()> {
    let mut buf = [0u8; 20];
    let mut n = value;
    let mut i = buf.len();
    loop {
        i -= 1;
        buf[i] = b'0' + (n % 10) as u8;
        n /= 10;
        if n == 0 {
            break;
        }
    }
    out.write_all(&buf[i..])
}

#[inline]
pub(super) fn write_u32_octal(out: &mut impl Write, value: u32) -> io::Result<()> {
    let mut buf = [0u8; 11];
    let mut n = value;
    let mut i = buf.len();
    loop {
        i -= 1;
        buf[i] = b'0' + (n & 7) as u8;
        n >>= 3;
        if n == 0 {
            break;
        }
    }
    out.write_all(&buf[i..])
}

fn signature_start(message: &[u8]) -> Option<usize> {
    let mut offset = 0;
    for line in message.split_inclusive(|&byte| byte == b'\n') {
        let line_without_lf = line.strip_suffix(b"\n").unwrap_or(line);
        if matches!(
            line_without_lf,
            b"-----BEGIN PGP SIGNATURE-----"
                | b"-----BEGIN PGP MESSAGE-----"
                | b"-----BEGIN SIGNED MESSAGE-----"
                | b"-----BEGIN SSH SIGNATURE-----"
        ) {
            return Some(offset);
        }
        offset += line.len();
    }
    None
}

fn invalid(message: &'static str) -> Error {
    io::Error::new(io::ErrorKind::InvalidData, message).into()
}

fn decimal(bytes: &[u8]) -> Result<usize, Error> {
    if !bytes.is_empty()
        && bytes.iter().all(u8::is_ascii_digit)
        && let Ok(value) = std::str::from_utf8(bytes)
        && let Ok(value) = value.parse()
    {
        return Ok(value);
    }
    Err(invalid("invalid fast-import decimal field"))
}

fn mark(bytes: &[u8]) -> Result<u32, Error> {
    let value = bytes
        .strip_prefix(b":")
        .ok_or_else(|| invalid("expected fast-import mark"))?;
    u32::try_from(decimal(value)?)
        .ok()
        .filter(|&value| value != 0)
        .ok_or_else(|| invalid("invalid fast-import mark"))
}

fn oid(hash: HashKind, bytes: &[u8]) -> Result<Oid, Error> {
    let id = ObjectId::from_hex(bytes)?;
    if id.kind() != hash || id.is_null() {
        return Err(invalid("invalid fast-import object ID"));
    }
    Ok(id.oid())
}

fn line(input: &mut impl BufRead, limit: usize) -> Result<Option<Vec<u8>>, Error> {
    let mut line = Vec::new();
    let count = input
        .by_ref()
        .take(limit as u64 + 1)
        .read_until(b'\n', &mut line)?;
    if count == 0 {
        return Ok(None);
    }
    if line.pop() != Some(b'\n') {
        return Err(invalid("unterminated or oversized fast-import line"));
    }
    Ok(Some(line))
}

fn data(input: &mut impl BufRead, field: &[u8]) -> Result<Vec<u8>, Error> {
    let mut result = Vec::new();
    if let Some(delimiter) = field.strip_prefix(b"<<") {
        if delimiter.is_empty() {
            return Err(invalid("empty fast-import data delimiter"));
        }
        loop {
            let limit = (MAX_DATA - result.len()).max(delimiter.len()).min(MAX_DATA);
            let bytes =
                line(input, limit)?.ok_or_else(|| invalid("missing fast-import data delimiter"))?;
            if bytes == delimiter {
                break;
            }
            if bytes.len() >= MAX_DATA - result.len() {
                return Err(invalid("fast-import data exceeds object size limit"));
            }
            result.extend_from_slice(&bytes);
            result.push(b'\n');
        }
    } else {
        let size = decimal(field)?;
        if size > MAX_DATA {
            return Err(invalid("fast-import data exceeds object size limit"));
        }
        result.resize(size, 0);
        let mut read_total = 0;
        while read_total < size {
            let n = input.read(&mut result[read_total..])?;
            if n == 0 {
                return Err(invalid("truncated fast-import data"));
            }
            read_total += n;
        }
    }
    if input.fill_buf()?.first() == Some(&b'\n') {
        input.consume(1);
    }
    Ok(result)
}

fn load_marks(path: Option<&Path>, hash: HashKind) -> Result<Marks, Error> {
    let mut result = Marks::new();
    if let Some(path) = path {
        let parent = path
            .parent()
            .filter(|path| !path.as_os_str().is_empty())
            .unwrap_or(Path::new("."));
        let leaf = path
            .file_name()
            .ok_or_else(|| invalid("marks path must name a file"))?;
        let root = Anchor::open(parent, Root::Worktree)?;
        let (file, _) = root.open_read(&super::branch::native_bytes(leaf)?)?;
        let mut input = BufReader::new(file);
        while let Some(line) = line(&mut input, 128)? {
            let (key, value) =
                split_once(&line, b' ').ok_or_else(|| invalid("invalid marks file"))?;
            if result.len() == MAX_OBJECTS || result.insert(mark(key)?, oid(hash, value)?).is_some()
            {
                return Err(invalid("too many or duplicate marks"));
            }
        }
    }
    Ok(result)
}

fn write_marks(path: Option<&Path>, marks: &Marks) -> Result<(), Error> {
    if let Some(path) = path {
        let mut output = Vec::new();
        for (&mark, &id) in marks {
            writeln!(output, ":{mark} {}", ObjectId::from(id))?;
        }
        super::publish_interchange_file(path, &output)?;
    }
    Ok(())
}

fn path(input: &[u8], last: bool) -> Result<(Vec<u8>, &[u8]), Error> {
    let (path, rest) = if input.starts_with(b"\"") {
        quoted_path(input)?
    } else if last {
        (input.to_vec(), b"".as_slice())
    } else {
        let end = input
            .iter()
            .position(|&byte| byte == b' ')
            .ok_or_else(|| invalid("missing second fast-import path"))?;
        (input[..end].to_vec(), &input[end..])
    };
    if path.len() > MAX_PATH || (last && !rest.is_empty()) {
        return Err(invalid("invalid fast-import path length or suffix"));
    }
    validate_path(&path)?;
    Ok((path, rest))
}

fn write_path(out: &mut impl Write, path: &[u8], force_quote: bool) -> Result<(), Error> {
    if !force_quote
        && path
            .iter()
            .all(|&byte| byte.is_ascii_graphic() && !matches!(byte, b'"' | b'\\'))
    {
        out.write_all(path)?;
        out.write_all(b"\n")?;
        return Ok(());
    }
    out.write_all(b"\"")?;
    for &byte in path {
        match byte {
            b'"' | b'\\' => out.write_all(&[b'\\', byte])?,
            7 => out.write_all(b"\\a")?,
            8 => out.write_all(b"\\b")?,
            b'\t' => out.write_all(b"\\t")?,
            b'\n' => out.write_all(b"\\n")?,
            11 => out.write_all(b"\\v")?,
            12 => out.write_all(b"\\f")?,
            b'\r' => out.write_all(b"\\r")?,
            32..=126 => out.write_all(&[byte])?,
            _ => write!(out, "\\{byte:03o}")?,
        }
    }
    out.write_all(b"\"\n")?;
    Ok(())
}

fn write_data(out: &mut impl Write, bytes: &[u8]) -> Result<(), Error> {
    writeln!(out, "data {}", bytes.len())?;
    for chunk in bytes.chunks(64 * 1024) {
        out.write_all(chunk)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::write::{InitOptions, ObjectFormat, RefFormat, init_with_ref_format};

    #[test]
    fn malformed_fast_import_batches_preserve_existing_refs_and_visible_objects()
    -> Result<(), Error> {
        let base = b"commit refs/heads/master\ncommitter Oracle <oracle@example.invalid> 1700000000 +0000\ndata 4\nbase\n\ndone\n";
        let prefix = b"blob\nmark :1\ndata 4\nnext\ncommit refs/heads/master\ncommitter Oracle <oracle@example.invalid> 1700000000 +0000\ndata 4\nnext\nfrom refs/heads/master^0\nM 644 :1 path\n\n";
        for object_format in [ObjectFormat::Sha1, ObjectFormat::Sha256] {
            for refs in [RefFormat::Files, RefFormat::Reftable] {
                let fixture = tempfile::tempdir()?;
                let repo = init_with_ref_format(
                    fixture.path(),
                    &InitOptions {
                        object_format,
                        ..InitOptions::default()
                    },
                    refs,
                )?;
                repo.fast_import(base.as_slice(), &Default::default())?;
                let root = repo.common_anchor()?.sub(b"objects")?;
                let refs_before = repo.inner.exact_ref_id(b"refs/heads/master")?;
                assert!(refs_before.is_some());
                let mut before = root.read_dir(b"pack")?;
                before.sort_unstable_by(|left, right| left.0.cmp(&right.0));
                let options = ImportOptions {
                    require_done: true,
                    ..ImportOptions::default()
                };
                let mut cases = vec![
                    (b"".to_vec(), "done"),
                    (b"blob\ndata 67108865\n".to_vec(), "size limit"),
                    (
                        b"blob\ndata 99999999999999999999999999999999999\n".to_vec(),
                        "decimal",
                    ),
                    (b"blob\ndata <<END\nunterminated\n".to_vec(), "delimiter"),
                    (b"blob\nmark :0\ndata 1\nx\n".to_vec(), "mark"),
                    (b"reset refs/heads/other\nfrom :2\n".to_vec(), "undefined"),
                ];
                for (path, error) in [
                    (b"../escape".as_slice(), "path"),
                    (b"outer/.git/config", "path"),
                    (b"raw\0nul", "path"),
                    (br#""escaped\000nul""#, "path"),
                    (br#""invalid\477octal""#, "path"),
                    (br#""invalid\07octal""#, "path"),
                    (br#""unterminated"#, "path"),
                ] {
                    cases.push(([b"commit refs/heads/other\ncommitter Oracle <oracle@example.invalid> 1700000000 +0000\ndata 4\nnext\nM 644 :1 ".as_slice(), path, b"\n\ndone\n"].concat(), error));
                }
                for (suffix, expected) in cases {
                    let stream = [prefix.as_slice(), suffix.as_slice()].concat();
                    for capacity in [1, 13, 1024] {
                        let result = repo.fast_import(
                            BufReader::with_capacity(capacity, stream.as_slice()),
                            &options,
                        );
                        let error = result
                            .err()
                            .ok_or_else(|| invalid("invalid stream committed"))?;
                        let invalid_data =
                            |err: &io::Error| err.kind() == io::ErrorKind::InvalidData;
                        assert!(
                            matches!(&error, Error::Io(err) if invalid_data(err))
                                || matches!(&error, Error::Other(err) if err.downcast_ref::<io::Error>().is_some_and(invalid_data))
                                || matches!(&error, Error::InvalidPath(_)),
                            "{error:?}"
                        );
                        assert!(
                            error.to_string().to_ascii_lowercase().contains(expected),
                            "{object_format:?}/{refs_before:?}/{suffix:?}: {error}"
                        );
                        assert_eq!(repo.inner.exact_ref_id(b"refs/heads/master")?, refs_before);
                        assert_eq!(repo.inner.exact_ref_id(b"refs/heads/other")?, None);
                        let mut visible = root.read_dir(b"pack")?;
                        visible.sort_unstable_by(|left, right| left.0.cmp(&right.0));
                        assert_eq!(visible, before);
                    }
                }
            }
        }
        Ok(())
    }
}
