//! Native Git fast-import stream interchange.
mod export;
mod import;

pub use export::{ExportOptions, Reencode, SignedTags};
pub use import::{ImportOptions, ImportStats};

use std::{
    collections::BTreeMap,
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
        input.by_ref().take(size as u64).read_to_end(&mut result)?;
        if result.len() != size {
            return Err(invalid("truncated fast-import data"));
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

fn write_path(out: &mut impl Write, path: &[u8]) -> Result<(), Error> {
    out.write_all(b"\"")?;
    for &byte in path {
        match byte {
            b'"' | b'\\' => out.write_all(&[b'\\', byte])?,
            32..=126 => out.write_all(&[byte])?,
            _ => write!(out, "\\{byte:03o}")?,
        }
    }
    out.write_all(b"\"\n")?;
    Ok(())
}

fn write_data(out: &mut impl Write, bytes: &[u8]) -> Result<(), Error> {
    writeln!(out, "data {}", bytes.len())?;
    out.write_all(bytes)?;
    out.write_all(b"\n")?;
    Ok(())
}
