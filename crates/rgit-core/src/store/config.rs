//! Byte-oriented repository-local Git config (git-config CONFIGURATION FILE).

use std::{ops::Range, sync::Arc};

use rgit_kernel::config::{key_first_byte, key_name_byte, section_name_byte};

use super::{Error, HashKind};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Entry {
    pub section: Arc<[u8]>,
    pub subsection: Option<Arc<[u8]>>,
    pub name: Vec<u8>,
    /// A valueless variable represents an implicit Boolean true.
    pub value: Option<Vec<u8>>,
}

impl Entry {
    pub fn boolean(&self) -> Result<bool, Error> {
        boolean(self)
    }
}

#[derive(Debug, Default)]
pub struct Config {
    raw: Vec<u8>,
    entries: Vec<Entry>,
    pub(crate) variables: Vec<Range<usize>>,
    pub(crate) headers: Vec<(Section, Range<usize>)>,
}

impl Config {
    pub fn parse(raw: Vec<u8>) -> Result<Self, Error> {
        let input = raw.strip_prefix(b"\xef\xbb\xbf").unwrap_or(&raw);
        let mut entries = Vec::new();
        let mut variables = Vec::new();
        let mut headers = Vec::new();
        let mut section = None;
        let mut offset = raw.len() - input.len();
        let mut lines = input.split_inclusive(|&byte| byte == b'\n').enumerate();
        while let Some((number, first)) = lines.next() {
            let syntax = || Error::ConfigSyntax(number + 1);
            let first_offset = offset;
            offset += first.len();
            if first.contains(&0) {
                return Err(syntax());
            }
            let mut part = trim_start(first);
            while part.starts_with(b"[") {
                let (header, remaining) = parse_section(part).ok_or_else(syntax)?;
                headers.push((
                    header.clone(),
                    (offset - part.len())..(offset - remaining.len()),
                ));
                section = Some(header);
                part = trim_start(remaining);
            }
            let start = first_offset + first.len() - part.len();
            let mut line = Vec::new();
            let mut quoted = false;
            loop {
                if let Some(prefix) = continuation(part, &mut quoted) {
                    line.extend_from_slice(&part[..prefix]);
                    if let Some((_, next)) = lines.next() {
                        offset += next.len();
                        part = next;
                        continue;
                    }
                } else {
                    line.extend_from_slice(part);
                }
                break;
            }
            if line.contains(&0) {
                return Err(syntax());
            }
            let line = line.as_slice();
            if line.is_empty() || line.starts_with(b"#") || line.starts_with(b";") {
                continue;
            }
            let (section, subsection) = section.as_ref().ok_or_else(syntax)?;
            let key_end = line.iter().take_while(|&&b| key_name_byte(b)).count();
            if key_end == 0 || !key_first_byte(line[0]) {
                return Err(syntax());
            }
            let name = line[..key_end].to_ascii_lowercase();
            let tail = trim_start(&line[key_end..]);
            // A comment can follow a value, but not a bare key.
            let value = match tail {
                [] => None,
                [b'=', value @ ..] => Some(parse_value(value).ok_or_else(syntax)?),
                _ => return Err(syntax()),
            };
            variables.push(start..(offset - trailing_trivia(line).min(part.len())));
            entries.push(Entry {
                section: section.clone(),
                subsection: subsection.clone(),
                name,
                value,
            });
        }
        Ok(Self {
            raw,
            entries,
            variables,
            headers,
        })
    }

    /// A read-only view over already parsed entries, such as a merged
    /// configuration stack. It has no source bytes to edit.
    pub(crate) fn from_entries(entries: Vec<Entry>) -> Self {
        Self {
            raw: Vec::new(),
            entries,
            variables: Vec::new(),
            headers: Vec::new(),
        }
    }

    /// The original bytes, including comments, quoting and whitespace.
    pub fn raw(&self) -> &[u8] {
        &self.raw
    }

    /// Variables in file order, including repeat entries.
    pub fn entries(&self) -> &[Entry] {
        &self.entries
    }

    pub fn get(&self, section: &[u8], subsection: Option<&[u8]>, name: &[u8]) -> Option<&Entry> {
        self.entries.iter().rev().find(|entry| {
            entry.section.eq_ignore_ascii_case(section)
                && entry.subsection.as_deref() == subsection
                && entry.name.eq_ignore_ascii_case(name)
        })
    }

    pub fn boolean(&self, section: &[u8], name: &[u8]) -> Result<Option<bool>, Error> {
        self.get(section, None, name).map(boolean).transpose()
    }
}

fn trailing_trivia(line: &[u8]) -> usize {
    let mut escaped = false;
    let mut quoted = false;
    for (position, &byte) in line.iter().enumerate() {
        if escaped {
            escaped = false;
            continue;
        }
        match byte {
            b'\\' => escaped = true,
            b'"' => quoted = !quoted,
            b'#' | b';' if !quoted => {
                return line.len() - trim_end(&line[..position]).len();
            }
            _ => {}
        }
    }
    line.len() - trim_end(line).len()
}

/// Config syntax whitespace. Unlike Rust's ASCII whitespace, Git keeps form
/// feed as an ordinary byte in names, values and between tokens.
fn space(byte: u8) -> bool {
    matches!(byte, b' ' | b'\t' | b'\n' | b'\r')
}

fn trim_start(bytes: &[u8]) -> &[u8] {
    let start = bytes.iter().position(|&byte| !space(byte));
    &bytes[start.unwrap_or(bytes.len())..]
}

fn trim_end(bytes: &[u8]) -> &[u8] {
    let end = bytes.iter().rposition(|&byte| !space(byte));
    &bytes[..end.map_or(0, |end| end + 1)]
}

/// A continuation is an unescaped backslash immediately before a newline,
/// unless a comment has already begun.
fn continuation(line: &[u8], quoted: &mut bool) -> Option<usize> {
    let end = line.strip_suffix(b"\n")?;
    let end = end.strip_suffix(b"\r").unwrap_or(end);
    if !end.ends_with(b"\\") {
        return None;
    }
    let mut escaped = false;
    for &b in end {
        if escaped {
            escaped = false;
            continue;
        }
        match b {
            b'\\' => escaped = true,
            b'"' => *quoted = !*quoted,
            b'#' | b';' if !*quoted => return None,
            _ => {}
        }
    }
    escaped.then_some(end.len() - 1)
}

type Section = (Arc<[u8]>, Option<Arc<[u8]>>);

fn parse_section(line: &[u8]) -> Option<(Section, &[u8])> {
    let mut cursor = 1;
    while line.get(cursor).copied().is_some_and(section_name_byte) {
        cursor += 1;
    }
    let name = &line[1..cursor];
    if name.is_empty() {
        return None;
    }
    if line.get(cursor) == Some(&b']') {
        let mut parts = name.splitn(2, |&b| b == b'.');
        let section = parts.next()?.to_ascii_lowercase();
        if section.is_empty() {
            return None;
        }
        return Some((
            (
                section.into(),
                parts.next().map(|part| part.to_ascii_lowercase().into()),
            ),
            &line[cursor + 1..],
        ));
    }
    let remainder = trim_start(&line[cursor..]);
    if remainder.len() == line.len() - cursor {
        return None;
    }
    let mut quoted = remainder.strip_prefix(b"\"")?.iter();
    let mut subsection = Vec::new();
    loop {
        match *quoted.next()? {
            b'"' => break,
            b'\\' => subsection.push(*quoted.next()?),
            b'\r' | b'\n' => return None,
            b => subsection.push(b),
        }
    }
    let remaining = quoted.as_slice().strip_prefix(b"]")?;
    Some((
        (name.to_ascii_lowercase().into(), Some(subsection.into())),
        remaining,
    ))
}

fn parse_value(input: &[u8]) -> Option<Vec<u8>> {
    let mut value = Vec::new();
    let mut content_end = 0;
    let mut quoted = false;
    let mut bytes = trim_start(input).iter().copied();
    while let Some(b) = bytes.next() {
        match b {
            b'#' | b';' if !quoted => break,
            b'"' => {
                quoted = !quoted;
                content_end = value.len();
                continue;
            }
            b'\\' => {
                value.push(match bytes.next()? {
                    b'n' => b'\n',
                    b't' => b'\t',
                    b'b' => 8,
                    b'\\' => b'\\',
                    b'"' => b'"',
                    _ => return None,
                });
            }
            b if space(b) && !quoted => {
                value.push(b);
                continue;
            }
            b => value.push(b),
        }
        content_end = value.len();
    }
    value.truncate(content_end);
    (!quoted).then_some(value)
}

pub(crate) fn integer(value: &[u8]) -> Option<i64> {
    let (number, multiplier) = match value.last() {
        Some(b'k' | b'K') => (&value[..value.len() - 1], 1024),
        Some(b'm' | b'M') => (&value[..value.len() - 1], 1024 * 1024),
        Some(b'g' | b'G') => (&value[..value.len() - 1], 1024 * 1024 * 1024),
        _ => (value, 1),
    };
    let number = std::str::from_utf8(number).ok()?.trim_ascii();
    let digits = number.strip_prefix(['-', '+']).unwrap_or(number);
    let (digits, radix) = if let Some(hex) = digits
        .strip_prefix("0x")
        .or_else(|| digits.strip_prefix("0X"))
    {
        (hex, 16)
    } else if digits.starts_with('0') {
        (digits, 8)
    } else {
        (digits, 10)
    };
    let magnitude = i128::from_str_radix(digits, radix).ok()?;
    let signed = if number.starts_with('-') {
        -magnitude
    } else {
        magnitude
    };
    i64::try_from(signed.checked_mul(multiplier)?).ok()
}

pub(crate) fn boolean(entry: &Entry) -> Result<bool, Error> {
    let Some(value) = entry.value.as_deref() else {
        return Ok(true);
    };
    match value.to_ascii_lowercase().as_slice() {
        b"true" | b"yes" | b"on" => Ok(true),
        b"" | b"false" | b"no" | b"off" => Ok(false),
        _ => integer(value)
            .map(|n| n != 0)
            .ok_or(Error::Malformed("config Boolean")),
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Format {
    pub version: i64,
    pub hash: HashKind,
    pub relative_worktrees: bool,
    pub worktree_config: bool,
    pub(crate) reftable: bool,
}

impl Config {
    pub(crate) fn format(&self, transport: bool) -> Result<Format, Error> {
        let version = self
            .get(b"core", None, b"repositoryformatversion")
            .map(|entry| {
                entry
                    .value
                    .as_deref()
                    .and_then(integer)
                    .ok_or(Error::Malformed("repository format version"))
            })
            .transpose()?
            .unwrap_or(0);
        if version > 1 {
            return Err(Error::UnsupportedFormat(version));
        }
        for entry in self
            .entries
            .iter()
            .filter(|e| e.section.as_ref() == b"extensions")
        {
            let historical = matches!(
                entry.name.as_slice(),
                b"noop" | b"preciousobjects" | b"worktreeconfig" | b"partialclone"
            );
            let v1 = matches!(
                entry.name.as_slice(),
                b"objectformat" | b"refstorage" | b"relativeworktrees" | b"submodulepathconfig"
            );
            let known_v1 = v1 || entry.name == b"compatobjectformat";
            match entry.name.as_slice() {
                b"preciousobjects" | b"worktreeconfig" | b"relativeworktrees" => {
                    entry.boolean()?;
                }
                b"partialclone" if entry.value.is_none() => {
                    return Err(Error::Malformed("extensions.partialclone"));
                }
                _ => {}
            }
            if if version <= 0 {
                known_v1
            } else {
                entry.subsection.is_some() || !(historical || v1)
            } {
                return Err(Error::UnsupportedExtension(entry.name.clone()));
            }
        }
        // Only the conventional anchored layout is supported. Never treat
        // an extension-supplied path as authority to open another directory.
        if self.boolean(b"extensions", b"submodulepathconfig")? == Some(true) {
            for entry in self
                .entries
                .iter()
                .filter(|entry| entry.section.as_ref() == b"submodule" && entry.name == b"gitdir")
            {
                let name = entry
                    .subsection
                    .as_deref()
                    .ok_or(Error::Malformed("module name"))?;
                if rgit_kernel::path::validate_path(name).is_err()
                    || entry
                        .value
                        .as_deref()
                        .and_then(|v| v.strip_prefix(b".git/modules/"))
                        != Some(name)
                {
                    return Err(Error::Unsupported("custom submodule gitdir"));
                }
            }
        }
        let value = |key: &[u8]| {
            self.get(b"extensions", None, key)
                .map(|e| e.value.as_deref())
        };
        let reftable = match value(b"refstorage") {
            None | Some(Some(b"files")) => false,
            Some(Some(b"reftable")) if transport => true,
            _ => return Err(Error::UnsupportedExtension(b"refstorage".to_vec())),
        };
        let hash = match value(b"objectformat") {
            None | Some(Some(b"sha1")) => HashKind::Sha1,
            Some(Some(b"sha256")) => HashKind::Sha256,
            _ => return Err(Error::UnsupportedExtension(b"objectformat".to_vec())),
        };
        Ok(Format {
            version,
            hash,
            reftable,
            relative_worktrees: self
                .boolean(b"extensions", b"relativeworktrees")?
                .unwrap_or(false),
            worktree_config: self
                .boolean(b"extensions", b"worktreeconfig")?
                .unwrap_or(false),
        })
    }
}
