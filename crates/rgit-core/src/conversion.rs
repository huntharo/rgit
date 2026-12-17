//! Built-in conversion between canonical blob bytes and working-tree bytes.

use std::collections::BTreeMap;

use bstr::ByteSlice;

use crate::{
    Error, ObjectKind,
    store::{self, HashKind, attributes::Attribute},
};

#[derive(Clone, Copy, Eq, PartialEq)]
enum Eol {
    Lf,
    Crlf,
}

#[derive(Clone, Copy, Eq, PartialEq)]
enum Text {
    Binary,
    Auto,
    Force,
}

#[derive(Clone, Copy, Eq, PartialEq)]
enum Safe {
    Off,
    Warn,
    Reject,
}

#[derive(Clone, Copy)]
pub(crate) struct Config {
    autocrlf: Option<Eol>,
    eol: Eol,
    safe: Safe,
    diff_warn: bool,
    hash: HashKind,
}

impl Config {
    pub(crate) fn for_diff(self) -> Self {
        Self {
            safe: if self.diff_warn {
                Safe::Warn
            } else {
                Safe::Off
            },
            ..self
        }
    }

    pub(crate) fn read(repo: &store::Repository) -> Result<Self, Error> {
        let config = crate::filter::checkout_config(repo)?;
        let value = |name| {
            config
                .get(b"core", None, name)
                .and_then(|entry| entry.value.as_deref())
        };
        let boolean =
            |name| -> Result<bool, Error> { Ok(config.boolean(b"core", name)?.unwrap_or(false)) };
        let autocrlf =
            if value(b"autocrlf").is_some_and(|value| value.eq_ignore_ascii_case(b"input")) {
                Some(Eol::Lf)
            } else if boolean(b"autocrlf")? {
                Some(Eol::Crlf)
            } else {
                None
            };
        let eol = match value(b"eol") {
            Some(value) if value.eq_ignore_ascii_case(b"lf") => Eol::Lf,
            Some(value) if value.eq_ignore_ascii_case(b"crlf") => Eol::Crlf,
            _ if cfg!(windows) => Eol::Crlf,
            _ => Eol::Lf,
        };
        let safe = if value(b"safecrlf").is_some_and(|value| value.eq_ignore_ascii_case(b"warn")) {
            Safe::Warn
        } else if boolean(b"safecrlf")? {
            Safe::Reject
        } else {
            Safe::Off
        };
        let diff_warn = safe != Safe::Off || config.get(b"core", None, b"safecrlf").is_none();
        Ok(Self {
            autocrlf,
            eol,
            safe,
            diff_warn,
            hash: repo.format().hash,
        })
    }
}

#[derive(Clone, Copy)]
pub(crate) enum Width {
    Utf16,
    Utf32,
}

#[derive(Clone, Copy)]
pub(crate) enum Encoding {
    Bytes,
    Utf8Bom,
    Wide {
        width: Width,
        little: bool,
        bom: bool,
        either_bom: bool,
    },
}

impl Encoding {
    fn parse(attribute: &Attribute) -> Result<Self, Error> {
        let code = match attribute {
            Attribute::Unset | Attribute::Unspecified => return Ok(Self::Bytes),
            Attribute::Value(code) => code,
            Attribute::Set => {
                return Err(Error::UnsupportedCapability(
                    "working-tree-encoding requires an encoding name",
                ));
            }
        };
        // Generic output follows the Git build's iconv convention. Input
        // always takes its byte order from the file, including on checkout
        // of a repository created on another platform.
        let native = cfg!(all(target_os = "linux", target_endian = "little"));
        let wide = |width, little, bom, either_bom| Self::Wide {
            width,
            little,
            bom,
            either_bom,
        };
        use Width::{Utf16, Utf32};
        Ok(match code.to_ascii_uppercase().as_slice() {
            // Git bypasses transcoding (including validation) for UTF-8.
            b"UTF-8" | b"UTF8" => Self::Bytes,
            b"UTF-8-BOM" => Self::Utf8Bom,
            b"UTF-16" => wide(Utf16, native, true, true),
            b"UTF-16LE" => wide(Utf16, true, false, false),
            b"UTF-16BE" => wide(Utf16, false, false, false),
            b"UTF-16LE-BOM" => wide(Utf16, true, true, false),
            b"UTF-16BE-BOM" => wide(Utf16, false, true, false),
            b"UTF-32" => wide(Utf32, native, true, true),
            b"UTF-32LE" => wide(Utf32, true, false, false),
            b"UTF-32BE" => wide(Utf32, false, false, false),
            _ => {
                return Err(Error::UnsupportedCapability(
                    "unsupported working-tree-encoding",
                ));
            }
        })
    }

    pub(crate) fn decode(self, mut bytes: Vec<u8>) -> Result<Vec<u8>, Error> {
        if bytes.is_empty() {
            return Ok(bytes);
        }
        let invalid = || {
            Error::UnsupportedCapability("invalid working-tree-encoding input or byte order mark")
        };
        match self {
            Self::Bytes => Ok(bytes),
            Self::Utf8Bom => {
                let content = bytes.strip_prefix(self.bom()).ok_or_else(invalid)?;
                std::str::from_utf8(content).map_err(|_| invalid())?;
                bytes.drain(..self.bom().len());
                Ok(bytes)
            }
            Self::Wide {
                width,
                mut little,
                bom,
                either_bom,
            } => {
                let (le, be) = width.markers();
                let marked = bytes
                    .strip_prefix(le)
                    .map(|rest| (true, rest))
                    .or_else(|| bytes.strip_prefix(be).map(|rest| (false, rest)));
                let bytes = match (bom, marked) {
                    (true, Some((order, rest))) if either_bom || order == little => {
                        little = order;
                        rest
                    }
                    (false, None) => &bytes[..],
                    _ => return Err(invalid()),
                };
                let text = match width {
                    Width::Utf16 => {
                        let (words, remainder) = bytes.as_chunks::<2>();
                        if !remainder.is_empty() {
                            return Err(invalid());
                        }
                        char::decode_utf16(words.iter().map(|&raw| {
                            if little {
                                u16::from_le_bytes(raw)
                            } else {
                                u16::from_be_bytes(raw)
                            }
                        }))
                        .collect::<Result<String, _>>()
                        .map_err(|_| invalid())?
                    }
                    Width::Utf32 => {
                        let (words, remainder) = bytes.as_chunks::<4>();
                        if !remainder.is_empty() {
                            return Err(invalid());
                        }
                        words
                            .iter()
                            .map(|&raw| {
                                char::from_u32(if little {
                                    u32::from_le_bytes(raw)
                                } else {
                                    u32::from_be_bytes(raw)
                                })
                            })
                            .collect::<Option<String>>()
                            .ok_or_else(invalid)?
                    }
                };
                Ok(text.into_bytes())
            }
        }
    }

    fn bom(self) -> &'static [u8] {
        match self {
            Self::Utf8Bom => b"\xef\xbb\xbf",
            Self::Wide {
                width,
                little,
                bom: true,
                ..
            } => {
                let (le, be) = width.markers();
                if little { le } else { be }
            }
            Self::Bytes | Self::Wide { bom: false, .. } => b"",
        }
    }

    fn encode(self, bytes: Vec<u8>) -> Result<Vec<u8>, Error> {
        if bytes.is_empty() || matches!(self, Self::Bytes) {
            return Ok(bytes);
        }
        let text = std::str::from_utf8(&bytes).map_err(|_| {
            Error::UnsupportedCapability("working-tree-encoding requires a UTF-8 blob")
        })?;
        let mut output = self.bom().to_vec();
        match self {
            Self::Bytes => return Ok(bytes),
            Self::Utf8Bom => output.extend_from_slice(&bytes),
            Self::Wide {
                width: Width::Utf16,
                little,
                ..
            } => {
                for word in text.encode_utf16() {
                    output.extend_from_slice(&if little {
                        word.to_le_bytes()
                    } else {
                        word.to_be_bytes()
                    });
                }
            }
            Self::Wide {
                width: Width::Utf32,
                little,
                ..
            } => {
                for word in text.chars().map(u32::from) {
                    output.extend_from_slice(&if little {
                        word.to_le_bytes()
                    } else {
                        word.to_be_bytes()
                    });
                }
            }
        }
        Ok(output)
    }
}

impl Width {
    fn markers(self) -> (&'static [u8], &'static [u8]) {
        match self {
            Self::Utf16 => (b"\xff\xfe", b"\xfe\xff"),
            Self::Utf32 => (b"\xff\xfe\0\0", b"\0\0\xfe\xff"),
        }
    }
}

#[derive(Clone, Copy)]
pub(crate) struct Conversion {
    text: Text,
    eol: Eol,
    safe: Safe,
    pub(crate) encoding: Encoding,
    /// Object format used to name the blob in `$Id$`, when `ident` is set.
    ident: Option<HashKind>,
}

// Resolve explicit attributes before applying repository defaults. The
// pre-default state is also the attr/ column of ls-files --eol.
fn text_attributes(
    text: &Attribute,
    crlf: &Attribute,
    eol: &Attribute,
) -> (Option<Text>, Option<Eol>) {
    let classify = |attr: &Attribute| match attr {
        Attribute::Unset => Some((Text::Binary, None)),
        Attribute::Set => Some((Text::Force, None)),
        Attribute::Value(value) if value == b"auto" => Some((Text::Auto, None)),
        Attribute::Value(value) if value == b"input" => Some((Text::Force, Some(Eol::Lf))),
        _ => None,
    };
    let action = classify(text).or_else(|| classify(crlf));
    if matches!(action, Some((Text::Binary, _))) {
        return (Some(Text::Binary), None);
    }
    let ending = match eol {
        Attribute::Value(value) if value == b"lf" => Some(Eol::Lf),
        Attribute::Value(value) if value == b"crlf" => Some(Eol::Crlf),
        _ => action.and_then(|(_, ending)| ending),
    };
    (
        action.map(|(text, _)| text).or(ending.map(|_| Text::Force)),
        ending,
    )
}

pub(crate) fn eol_attributes(text: &Attribute, crlf: &Attribute, eol: &Attribute) -> Vec<u8> {
    let (text, eol) = text_attributes(text, crlf, eol);
    let mut result = match text {
        None => Vec::new(),
        Some(Text::Binary) => b"-text".to_vec(),
        Some(Text::Force) => b"text".to_vec(),
        Some(Text::Auto) => b"text=auto".to_vec(),
    };
    match eol {
        Some(Eol::Lf) => result.extend_from_slice(b" eol=lf"),
        Some(Eol::Crlf) => result.extend_from_slice(b" eol=crlf"),
        None => {}
    }
    result
}

impl Conversion {
    pub(crate) const IDENTITY: Self = Self {
        text: Text::Binary,
        eol: Eol::Lf,
        safe: Safe::Off,
        encoding: Encoding::Bytes,
        ident: None,
    };

    pub(crate) fn new(
        config: Config,
        attributes: &BTreeMap<Vec<u8>, Attribute>,
    ) -> Result<Self, Error> {
        let attr = |key: &[u8]| attributes.get(key).unwrap_or(&Attribute::Unspecified);
        let (text, eol) = text_attributes(attr(b"text"), attr(b"crlf"), attr(b"eol"));
        let text = text.unwrap_or(if config.autocrlf.is_some() {
            Text::Auto
        } else {
            Text::Binary
        });
        Ok(Self {
            text,
            eol: eol.or(config.autocrlf).unwrap_or(config.eol),
            safe: config.safe,
            encoding: Encoding::parse(attr(b"working-tree-encoding"))?,
            // Only a set `ident` enables keywords; `ident=<value>` does not.
            ident: (attr(b"ident") == &Attribute::Set).then_some(config.hash),
        })
    }

    /// LF checkout never inserts bytes. Auto text cleaning preserves
    /// an exact blob match, including an indexed CRLF preimage.
    pub(crate) fn plain_lf(self) -> bool {
        self.eol != Eol::Crlf && matches!(self.encoding, Encoding::Bytes) && self.ident.is_none()
    }

    pub(crate) fn active(self) -> bool {
        self.text != Text::Binary
            || !matches!(self.encoding, Encoding::Bytes)
            || self.ident.is_some()
    }

    pub(crate) fn automatic_crlf(self, data: &[u8]) -> bool {
        self.text == Text::Auto && TextStats::scan(data).automatic_crlf()
    }

    /// Compare a tracked worktree image without restaging it. Forced text
    /// rules can postdate the blob, so cleaning an exact CRLF preimage
    /// would manufacture a change. Keep encoding and keyword checks intact.
    pub(crate) fn clean_tracked(
        self,
        data: Vec<u8>,
        matches_blob: bool,
        index_has_crlf: impl FnOnce() -> Result<bool, Error>,
    ) -> Result<Vec<u8>, Error> {
        if matches_blob
            && self.text == Text::Force
            && matches!(self.encoding, Encoding::Bytes)
            && self.ident.is_none()
        {
            return Ok(data);
        }
        let decoded = self.encoding.decode(data)?;
        Ok(self.clean_for_diff(decoded, false, index_has_crlf)?.0)
    }

    /// The index guard is based on the original decoded bytes, before
    /// ident collapse. Reuse that scan unless collapse changes the bytes.
    pub(crate) fn clean_for_diff(
        self,
        mut decoded: Vec<u8>,
        check_round_trip: bool,
        index_has_crlf: impl FnOnce() -> Result<bool, Error>,
    ) -> Result<(Vec<u8>, Option<&'static str>), Error> {
        if self.text != Text::Auto {
            return self.clean(decoded, false, check_round_trip);
        }
        let stats = TextStats::scan(&decoded);
        let keep = stats.automatic_crlf() && index_has_crlf()?;
        let len = decoded.len();
        if self.ident.is_some() {
            decoded = collapse_ident(decoded);
        }
        if keep {
            return Ok((decoded, None));
        }
        let stats = if decoded.len() == len {
            stats
        } else {
            TextStats::scan(&decoded)
        };
        self.normalize(decoded, stats, check_round_trip)
    }

    /// Convert decoded working-tree bytes to canonical blob bytes. Check-in
    /// collapses ident keywords before normalizing line endings.
    pub(crate) fn clean(
        self,
        mut decoded: Vec<u8>,
        keep_index_crlf: bool,
        check_round_trip: bool,
    ) -> Result<(Vec<u8>, Option<&'static str>), Error> {
        if self.ident.is_some() {
            decoded = collapse_ident(decoded);
        }
        if self.text == Text::Binary || self.text == Text::Auto && keep_index_crlf {
            return Ok((decoded, None));
        }
        let stats = TextStats::scan(&decoded);
        self.normalize(decoded, stats, check_round_trip)
    }

    fn normalize(
        self,
        decoded: Vec<u8>,
        stats: TextStats,
        check_round_trip: bool,
    ) -> Result<(Vec<u8>, Option<&'static str>), Error> {
        if self.text == Text::Auto && !stats.text {
            return Ok((decoded, None));
        }
        let mut warning = None;
        if check_round_trip && self.safe != Safe::Off {
            warning = match self.eol {
                Eol::Lf if stats.first_crlf.is_some() => Some("CRLF will be replaced by LF"),
                Eol::Crlf if stats.lone_lf => Some("LF will be replaced by CRLF"),
                _ => None,
            };
            if self.safe == Safe::Reject
                && let Some(reason) = warning
            {
                return Err(Error::UnsupportedCapability(reason));
            }
        }
        let Some(first) = stats.first_crlf else {
            return Ok((decoded, warning));
        };
        let mut normalized = Vec::with_capacity(decoded.len() - 1);
        normalized.extend_from_slice(&decoded[..first]);
        let mut rest = &decoded[first + 1..];
        while let Some(pos) = next_crlf(rest) {
            normalized.extend_from_slice(&rest[..pos]);
            rest = &rest[pos + 1..];
        }
        normalized.extend_from_slice(rest);
        Ok((normalized, warning))
    }

    /// Convert canonical blob bytes to working-tree bytes: line endings are
    /// expanded, then `ident` keywords name the canonical blob, then the
    /// result is encoded.
    pub(crate) fn checkout(self, mut bytes: Vec<u8>) -> Result<Vec<u8>, Error> {
        let blob = match self.ident {
            Some(hash) if contains(&bytes, b"$Id") => Some(
                crate::write::hash_object(hash, ObjectKind::Blob, &bytes)?
                    .to_string()
                    .into_bytes(),
            ),
            _ => None,
        };
        if self.eol == Eol::Crlf && self.text != Text::Binary && {
            let stats = TextStats::scan(&bytes);
            stats.lone_lf && (self.text == Text::Force || stats.text && stats.first_crlf.is_none())
        } {
            let mut expanded = Vec::with_capacity(bytes.len());
            for (index, &byte) in bytes.iter().enumerate() {
                if byte == b'\n' && (index == 0 || bytes[index - 1] != b'\r') {
                    expanded.push(b'\r');
                }
                expanded.push(byte);
            }
            bytes = expanded;
        }
        if let Some(blob) = blob {
            bytes = expand_ident(&bytes, &blob);
        }
        self.encoding.encode(bytes)
    }

    // Only the encoding marker survives projection of a delayed retry's empty input.
    pub(crate) fn checkout_bom(self) -> &'static [u8] {
        self.encoding.bom()
    }
}

fn contains(haystack: &[u8], needle: &[u8]) -> bool {
    haystack.find(needle).is_some()
}

/// Length of a `$Id:<value>$` keyword at the start of `data`, where the value
/// stays on one line. Returns `None` for an unterminated or multi-line value.
fn expanded_keyword(data: &[u8]) -> Option<usize> {
    let value = data.strip_prefix(b"$Id:")?;
    let end = value
        .iter()
        .position(|&byte| matches!(byte, b'$' | b'\n'))?;
    (value[end] == b'$').then_some(4 + end + 1)
}

/// Check-in: replace each single-line `$Id:<value>$` with `$Id$`.
pub(crate) fn collapse_ident(mut data: Vec<u8>) -> Vec<u8> {
    // Every expansion is longer than its replacement, so the write
    // cursor stays behind the unread input. Leave untouched runs in place.
    let (mut start, mut written, mut search) = (0, 0, 0);
    while let Some(offset) = data[search..].find(b"$Id:") {
        let pos = search + offset;
        if let Some(length) = expanded_keyword(&data[pos..]) {
            if written != start {
                data.copy_within(start..pos, written);
            }
            written += pos - start;
            data[written..written + 4].copy_from_slice(b"$Id$");
            written += 4;
            start = pos + length;
            search = start;
        } else {
            search = pos + 4;
        }
    }
    if written != start {
        data.copy_within(start.., written);
        data.truncate(written + data.len() - start);
    }
    data
}

// A space after the colon followed by interior whitespace identifies a
// foreign expansion. Leave it alone on checkout, but still collapse on add.
fn foreign_ident(keyword: &[u8]) -> bool {
    keyword.strip_prefix(b"$Id: ").is_some_and(|value| {
        value
            .iter()
            .take(value.len().saturating_sub(2))
            .take_while(|&&b| b != 0)
            .any(|&b| matches!(b, b' ' | b'\t' | b'\r'))
    })
}

/// Checkout: replace each `$Id$` and single-line `$Id:<value>$` with
/// `$Id: <blob> $`.
fn expand_ident(data: &[u8], blob: &[u8]) -> Vec<u8> {
    let mut output = Vec::with_capacity(data.len() + blob.len() + 3);
    let mut index = 0;
    while index < data.len() {
        let rest = &data[index..];
        let length = if rest.starts_with(b"$Id$") {
            Some(4)
        } else {
            expanded_keyword(rest)
        };
        if let Some(length) = length {
            if foreign_ident(&rest[..length]) {
                output.extend_from_slice(&rest[..length]);
                index += length;
                continue;
            }
            output.extend_from_slice(b"$Id: ");
            output.extend_from_slice(blob);
            output.extend_from_slice(b" $");
            index += length;
        } else {
            output.push(data[index]);
            index += 1;
        }
    }
    output
}

/// Only a text blob can protect a pre-existing CRLF from automatic cleaning.
pub(crate) fn index_preserves_crlf(data: &[u8]) -> bool {
    TextStats::scan(data).automatic_crlf()
}

pub(crate) fn has_crlf(data: &[u8]) -> bool {
    next_crlf(data).is_some()
}

fn next_crlf(data: &[u8]) -> Option<usize> {
    let mut start = 0;
    while let Some(offset) = data[start..].find_byte(b'\r') {
        let cr = start + offset;
        if data.get(cr + 1) == Some(&b'\n') {
            return Some(cr);
        }
        start = cr + 1;
    }
    None
}

struct TextStats {
    text: bool,
    first_crlf: Option<usize>,
    lone_lf: bool,
}

impl TextStats {
    fn automatic_crlf(&self) -> bool {
        self.text && self.first_crlf.is_some()
    }

    fn scan(data: &[u8]) -> Self {
        let mut stats = Self {
            text: true,
            first_crlf: None,
            lone_lf: false,
        };
        let mut printable = data.len();
        let mut nonprintable = 0;
        // Ordinary bytes are printable. Visit only ASCII controls and DEL.
        // Load little-endian so the lowest matching lane is always first.
        let mut control = |i: usize| {
            match data[i] {
                8 | 9 | 12 | 27 => return,
                0 => stats.text = false,
                b'\r' if data.get(i + 1) == Some(&b'\n') => {
                    stats.first_crlf.get_or_insert(i);
                }
                b'\r' => stats.text = false,
                b'\n' => stats.lone_lf |= i == 0 || data[i - 1] != b'\r',
                26 if i + 1 == data.len() => {}
                _ => nonprintable += 1,
            }
            printable -= 1;
        };
        let (words, tail) = data.as_chunks::<8>();
        const HIGH: u64 = 0x8080_8080_8080_8080;
        for (i, word) in words.iter().enumerate() {
            let bytes = u64::from_le_bytes(*word);
            let low = bytes & !HIGH;
            // No carries between lanes. Adding 96 sets the high bit for
            // values >= 32, adding 1 sets it only for 127. Exclude bytes
            // whose high bit was already set (including non-ASCII text).
            let mut mask =
                HIGH & !bytes & (!(low + 0x6060_6060_6060_6060) | (low + 0x0101_0101_0101_0101));
            while mask != 0 {
                control(i * 8 + mask.trailing_zeros() as usize / 8);
                mask &= mask - 1;
            }
        }
        for (i, &b) in tail.iter().enumerate() {
            if b < 32 || b == 127 {
                control(words.len() * 8 + i);
            }
        }
        stats.text &= (printable >> 7) >= nonprintable;
        stats
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // Deliberately scalar, independently count each class and remove CRs
    // one byte at a time. The expected input has already had ident applied.
    fn check_clean(input: &[u8], collapsed: &[u8], ident: bool) {
        let mut printable = 0;
        let mut other = 0;
        let mut binary = false;
        let mut lone_lf = false;
        let mut normalized = Vec::new();
        for (i, &b) in collapsed.iter().enumerate() {
            match b {
                b'\r' if collapsed.get(i + 1) == Some(&b'\n') => continue,
                b'\r' | 0 => binary = true,
                b'\n' => lone_lf |= i == 0 || collapsed[i - 1] != b'\r',
                8 | 9 | 12 | 27 | 32..=126 | 128..=255 => printable += 1,
                26 if i + 1 == collapsed.len() => {}
                _ => other += 1,
            }
            normalized.push(b);
        }
        binary |= other > printable / 128;
        let crlf = normalized.len() != collapsed.len();
        for text in [Text::Auto, Text::Force] {
            for eol in [Eol::Lf, Eol::Crlf] {
                for safe in [Safe::Off, Safe::Warn, Safe::Reject] {
                    let rule = Conversion {
                        text,
                        eol,
                        safe,
                        ident: ident.then_some(HashKind::Sha1),
                        ..Conversion::IDENTITY
                    };
                    let skip = binary && text == Text::Auto;
                    let warning = match eol {
                        _ if skip || safe == Safe::Off => None,
                        Eol::Lf if crlf => Some("CRLF will be replaced by LF"),
                        Eol::Crlf if lone_lf => Some("LF will be replaced by CRLF"),
                        _ => None,
                    };
                    for result in [
                        rule.clean(input.to_vec(), false, true),
                        rule.clean_for_diff(input.to_vec(), true, || Ok(false)),
                    ] {
                        match (safe, warning, result) {
                            (
                                Safe::Reject,
                                Some(reason),
                                Err(Error::UnsupportedCapability(actual)),
                            ) => assert_eq!(actual, reason),
                            (Safe::Reject, Some(_), _) | (_, _, Err(_)) => {
                                panic!("unexpected clean result for {input:?}")
                            }
                            (_, _, Ok((bytes, observed))) => {
                                assert_eq!(observed, warning, "{input:?}");
                                assert_eq!(bytes, if skip { collapsed } else { &normalized });
                            }
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn clean_matches_scalar_oracle_for_binary_and_mixed_endings() {
        // Exhaust all pairs at a word boundary, including every possible
        // predecessor/successor of CR and LF and all high-bit bytes.
        for a in 0..=255 {
            for b in 0..=255 {
                let mut data = *b"abcdefg..\r\n";
                data[7] = a;
                data[8] = b;
                let stats = TextStats::scan(&data);
                assert_eq!(stats.first_crlf, data.windows(2).position(|w| w == b"\r\n"));
                assert_eq!(
                    stats.lone_lf,
                    data.windows(2).any(|w| w[0] != b'\r' && w[1] == b'\n')
                );
            }
        }
        for offset in 0..16 {
            for b in 0..=255 {
                let mut data = *b"abcdefghijklmnop\r\n";
                data[offset] = b;
                check_clean(&data, &data, false);
            }
        }
        let mut seed = 629u32;
        for len in 0..256 {
            let data: Vec<u8> = (0..len)
                .map(|_| {
                    seed = seed.wrapping_mul(1664525).wrapping_add(1013904223);
                    (seed >> 24) as u8
                })
                .collect();
            check_clean(&data, &data, false);
        }
        for len in [127, 128, 129, 7999, 8000, 8001] {
            for b in [0, 1, 127, b'\r', b'\n'] {
                let mut data = vec![b'x'; len];
                data.extend_from_slice(&[b, b'\r', b'\n', 26]);
                check_clean(&data, &data, false);
            }
        }
        check_clean(b"$Id: a $\r\n$Id$\n", b"$Id$\r\n$Id$\n", true);
        check_clean(b"$Id: \0 $\r\n", b"$Id$\r\n", true);
    }

    #[test]
    fn clean_reuses_unmodified_input_and_skips_index_lookup() -> Result<(), Error> {
        let rule = Conversion {
            text: Text::Auto,
            eol: Eol::Crlf,
            safe: Safe::Warn,
            ..Conversion::IDENTITY
        };
        for input in [b"abc\n".as_slice(), b"\0\r\n", b"\r", b"$Id$"] {
            let data = input.to_vec();
            let addr = data.as_ptr();
            let (out, _) = rule.clean_for_diff(data, true, || panic!("unnecessary index read"))?;
            assert_eq!(out.as_ptr(), addr);
            assert_eq!(out, input);
        }
        let data = b"$Id: keyword $ and $Id: unfinished".to_vec();
        let addr = data.as_ptr();
        let ident = Conversion {
            ident: Some(HashKind::Sha1),
            ..rule
        };
        let (out, _) = ident.clean(data, false, false)?;
        assert_eq!(out.as_ptr(), addr);
        assert_eq!(out, b"$Id$ and $Id: unfinished");
        let (out, warning) = rule.clean_for_diff(b"a\n\r\n".to_vec(), true, || Ok(true))?;
        assert_eq!(out, b"a\n\r\n");
        assert!(warning.is_none());
        Ok(())
    }

    #[test]
    fn declared_utf_encodings_round_trip_canonical_text() -> Result<(), Error> {
        let config = Config {
            autocrlf: None,
            eol: Eol::Lf,
            safe: Safe::Reject,
            diff_warn: true,
            hash: HashKind::Sha1,
        };
        for (name, prefix) in [
            (b"UTF-8".as_slice(), b"".as_slice()),
            (b"UTF-8-BOM", b"\xef\xbb\xbf"),
            (b"UTF-16LE", b"a\0"),
            (b"UTF-16BE", b"\0a"),
            (b"UTF-16LE-BOM", b"\xff\xfe"),
            (b"UTF-16BE-BOM", b"\xfe\xff"),
        ] {
            let attributes = BTreeMap::from([
                (b"text".to_vec(), Attribute::Set),
                (b"eol".to_vec(), Attribute::Value(b"crlf".to_vec())),
                (
                    b"working-tree-encoding".to_vec(),
                    Attribute::Value(name.to_vec()),
                ),
            ]);
            let conversion = Conversion::new(config, &attributes)?;
            for canonical in ["", "a\nβ\n𐐷🚀", "a\r\n", "a\r"] {
                let worktree = conversion.checkout(canonical.as_bytes().to_vec())?;
                if canonical.starts_with('a') {
                    assert!(worktree.starts_with(prefix), "{name:?}");
                }
                let decoded = conversion.encoding.decode(worktree)?;
                let (result, warning) = conversion.clean(decoded, false, true)?;
                assert_eq!(
                    result,
                    canonical.replace("\r\n", "\n").as_bytes(),
                    "{name:?}"
                );
                assert!(warning.is_none());
            }
        }
        let either = Encoding::parse(&Attribute::Value(b"UTF-16".to_vec()))?;
        assert_eq!(either.decode(b"\xff\xfea\0".to_vec())?, b"a");
        assert_eq!(either.decode(b"\xfe\xff\0a".to_vec())?, b"a");
        assert!(either.decode(b"a\0".to_vec()).is_err());
        assert!(either.decode(b"\xff\xfe\0\xd8".to_vec()).is_err());
        assert!(either.decode(b"\xff\xfe\0".to_vec()).is_err());
        Ok(())
    }

    #[test]
    fn safecrlf_checks_newlines_against_the_worktree_projection() -> Result<(), Error> {
        for (eol, input, warning) in [
            (
                Eol::Crlf,
                b"a\nb\r\n".as_slice(),
                "LF will be replaced by CRLF",
            ),
            (Eol::Lf, b"a\r\nb\n", "CRLF will be replaced by LF"),
        ] {
            let config = Config {
                autocrlf: Some(eol),
                eol,
                safe: Safe::Warn,
                diff_warn: true,
                hash: HashKind::Sha1,
            };
            let normalize = Conversion::new(config, &BTreeMap::new())?;
            let (canonical, observed) = normalize.clean(input.to_vec(), false, true)?;
            assert_eq!(canonical, b"a\nb\n");
            assert_eq!(observed, Some(warning));
            let strict = Conversion {
                safe: Safe::Reject,
                ..normalize
            };
            assert!(strict.clean(input.to_vec(), false, true).is_err());
            assert_eq!(strict.clean(input.to_vec(), true, true)?.0, input);
            assert_eq!(
                strict.clean(b"\0a\r\n".to_vec(), false, true)?.0,
                b"\0a\r\n"
            );
        }
        Ok(())
    }

    fn ident_conversion(hash: HashKind, extra: &[(&[u8], Attribute)]) -> Result<Conversion, Error> {
        let config = Config {
            autocrlf: None,
            eol: Eol::Lf,
            safe: Safe::Off,
            diff_warn: false,
            hash,
        };
        let mut attributes = BTreeMap::from([(b"ident".to_vec(), Attribute::Set)]);
        for (name, value) in extra {
            attributes.insert(name.to_vec(), value.clone());
        }
        Conversion::new(config, &attributes)
    }

    #[test]
    fn ident_check_in_collapses_single_line_keywords() -> Result<(), Error> {
        let conversion = ident_conversion(HashKind::Sha1, &[])?;
        for (input, expected) in [
            (b"a $Id$ b".as_slice(), b"a $Id$ b".as_slice()),
            (b"a $Id: foo $ b", b"a $Id$ b"),
            (b"a $Id:foo$ b", b"a $Id$ b"),
            (b"a $Id: $ c", b"a $Id$ c"),
            (b"a $Id:$ c", b"a $Id$ c"),
            (b"a $Id: x $ $Id: y $ c", b"a $Id$ $Id$ c"),
            (b"a $Id$Id: z $ c", b"a $Id$Id$ c"),
            (b"a $Id: foo\r $ b", b"a $Id$ b"),
            // A newline ends the candidate; scanning resumes after it.
            (b"a $Id: foo\nbar $ b", b"a $Id: foo\nbar $ b"),
            (b"$Id: a\n$Id: b $", b"$Id: a\n$Id$"),
            // Unterminated, differently cased or spaced keywords stay.
            (b"a $Id: foo", b"a $Id: foo"),
            (b"a $ID: foo $ b", b"a $ID: foo $ b"),
            (b"a $Id : foo $ b", b"a $Id : foo $ b"),
            // Binary content is not exempt.
            (b"a\0$Id: q $ b", b"a\0$Id$ b"),
        ] {
            let (output, warning) = conversion.clean(input.to_vec(), false, true)?;
            assert_eq!(output, expected, "{:?}", String::from_utf8_lossy(input));
            assert!(warning.is_none());
        }
        let plain = ident_conversion(
            HashKind::Sha1,
            &[(b"ident", Attribute::Value(b"yes".to_vec()))],
        )?;
        assert!(!plain.active());
        assert_eq!(
            plain.clean(b"$Id: q $".to_vec(), false, true)?.0,
            b"$Id: q $"
        );
        Ok(())
    }

    #[test]
    fn ident_checkout_names_the_canonical_blob() -> Result<(), Error> {
        for (hash, width) in [(HashKind::Sha1, 40), (HashKind::Sha256, 64)] {
            let conversion = ident_conversion(hash, &[])?;
            assert!(conversion.active());
            for canonical in [
                b"a $Id$ b".as_slice(),
                b"a $Id: stale $ b",
                b"a $Id:$ b",
                b"$Id$ $Id$",
                b"a $Id$Id$ c",
                b"x\0$Id$",
            ] {
                let blob =
                    crate::write::hash_object(hash, ObjectKind::Blob, canonical)?.to_string();
                assert_eq!(blob.len(), width);
                let worktree = conversion.checkout(canonical.to_vec())?;
                let keyword = format!("$Id: {blob} $");
                assert!(
                    worktree
                        .windows(keyword.len())
                        .any(|window| window == keyword.as_bytes()),
                    "{:?}",
                    String::from_utf8_lossy(canonical)
                );
                // Expanded keywords collapse back to `$Id$` on check-in.
                let cleaned = conversion.clean(worktree, false, false)?.0;
                assert_eq!(cleaned, collapse_ident(canonical.to_vec()));
            }
            let doubled = conversion.checkout(b"$Id$ $Id$".to_vec())?;
            let blob = crate::write::hash_object(hash, ObjectKind::Blob, b"$Id$ $Id$")?;
            assert_eq!(doubled, format!("$Id: {blob} $ $Id: {blob} $").into_bytes());
            let tail = conversion.checkout(b"a $Id$Id$ c".to_vec())?;
            let blob = crate::write::hash_object(hash, ObjectKind::Blob, b"a $Id$Id$ c")?;
            assert_eq!(tail, format!("a $Id: {blob} $Id$ c").into_bytes());
            for unchanged in [
                b"a $Id: x\ny $ b".as_slice(),
                b"a $Id: foo",
                b"a $ID$ b",
                b"no keyword",
            ] {
                assert_eq!(conversion.checkout(unchanged.to_vec())?, unchanged);
            }
        }
        Ok(())
    }

    #[test]
    fn ident_runs_between_line_endings_and_encoding() -> Result<(), Error> {
        let crlf = ident_conversion(
            HashKind::Sha1,
            &[
                (b"text", Attribute::Set),
                (b"eol", Attribute::Value(b"crlf".to_vec())),
            ],
        )?;
        let canonical = b"a\n$Id$\nb\n";
        let blob = crate::write::hash_object(HashKind::Sha1, ObjectKind::Blob, canonical)?;
        let worktree = crlf.checkout(canonical.to_vec())?;
        assert_eq!(
            worktree,
            format!("a\r\n$Id: {blob} $\r\nb\r\n").into_bytes()
        );
        assert_eq!(crlf.clean(worktree, false, true)?.0, canonical);

        let utf16 = ident_conversion(
            HashKind::Sha1,
            &[(
                b"working-tree-encoding",
                Attribute::Value(b"UTF-16LE-BOM".to_vec()),
            )],
        )?;
        let canonical = b"$Id$\n";
        let blob = crate::write::hash_object(HashKind::Sha1, ObjectKind::Blob, canonical)?;
        let worktree = utf16.checkout(canonical.to_vec())?;
        let decoded = utf16.encoding.decode(worktree)?;
        assert_eq!(decoded, format!("$Id: {blob} $\n").into_bytes());
        assert_eq!(utf16.clean(decoded, false, true)?.0, canonical);
        Ok(())
    }
}
