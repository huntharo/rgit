//! Built-in conversion between canonical blob bytes and working-tree bytes.

use std::collections::BTreeMap;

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
        let config = |name: &[u8]| {
            repo.worktree_config()
                .filter(|config| config.get(b"core", None, name).is_some())
                .unwrap_or_else(|| repo.config())
        };
        let value = |name| {
            config(name)
                .get(b"core", None, name)
                .and_then(|entry| entry.value.as_deref())
        };
        let boolean = |name| -> Result<bool, Error> {
            Ok(config(name).boolean(b"core", name)?.unwrap_or(false))
        };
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
        let diff_warn = safe != Safe::Off
            || config(b"safecrlf")
                .get(b"core", None, b"safecrlf")
                .is_none();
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
pub(crate) enum Encoding {
    Bytes,
    Utf8 {
        bom: bool,
    },
    Utf16 {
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
        let utf16 = |little, bom, either_bom| Self::Utf16 {
            little,
            bom,
            either_bom,
        };
        let code = code.to_ascii_uppercase();
        Ok(match code.as_slice() {
            b"UTF-8" | b"UTF8" => Self::Utf8 { bom: false },
            b"UTF-8-BOM" => Self::Utf8 { bom: true },
            b"UTF-16" => utf16(
                cfg!(target_os = "linux") && cfg!(target_endian = "little"),
                true,
                true,
            ),
            b"UTF-16LE" => utf16(true, false, false),
            b"UTF-16BE" => utf16(false, false, false),
            b"UTF-16LE-BOM" => utf16(true, true, false),
            b"UTF-16BE-BOM" => utf16(false, true, false),
            _ => {
                return Err(Error::UnsupportedCapability(
                    "unsupported working-tree-encoding",
                ));
            }
        })
    }

    pub(crate) fn decode(self, bytes: Vec<u8>) -> Result<Vec<u8>, Error> {
        const UTF8_BOM: &[u8] = b"\xef\xbb\xbf";
        let invalid = || {
            Error::UnsupportedCapability("invalid working-tree-encoding input or byte order mark")
        };
        match self {
            Self::Bytes => Ok(bytes),
            Self::Utf8 { bom } => {
                let content = if bom {
                    bytes.strip_prefix(UTF8_BOM).ok_or_else(invalid)?
                } else {
                    &bytes
                };
                std::str::from_utf8(content).map_err(|_| invalid())?;
                if bom { Ok(content.to_vec()) } else { Ok(bytes) }
            }
            Self::Utf16 {
                mut little,
                bom,
                either_bom,
            } => {
                let marker = if bytes.starts_with(b"\xff\xfe") {
                    Some(true)
                } else if bytes.starts_with(b"\xfe\xff") {
                    Some(false)
                } else {
                    None
                };
                let bytes = match (bom, marker) {
                    (true, Some(order)) if either_bom || order == little => {
                        little = order;
                        &bytes[2..]
                    }
                    (false, None) => &bytes,
                    _ => return Err(invalid()),
                };
                let words = bytes.chunks_exact(2);
                if !words.remainder().is_empty() {
                    return Err(invalid());
                }
                let text = char::decode_utf16(words.map(|word| {
                    let raw = [word[0], word[1]];
                    if little {
                        u16::from_le_bytes(raw)
                    } else {
                        u16::from_be_bytes(raw)
                    }
                }))
                .collect::<Result<String, _>>()
                .map_err(|_| invalid())?;
                Ok(text.into_bytes())
            }
        }
    }

    fn bom(self) -> &'static [u8] {
        match self {
            Self::Utf8 { bom: true } => b"\xef\xbb\xbf",
            Self::Utf16 {
                little: true,
                bom: true,
                ..
            } => b"\xff\xfe",
            Self::Utf16 {
                little: false,
                bom: true,
                ..
            } => b"\xfe\xff",
            Self::Bytes | Self::Utf8 { bom: false } | Self::Utf16 { bom: false, .. } => b"",
        }
    }

    fn encode(self, bytes: Vec<u8>) -> Result<Vec<u8>, Error> {
        if matches!(self, Self::Bytes) {
            return Ok(bytes);
        }
        let text = std::str::from_utf8(&bytes).map_err(|_| {
            Error::UnsupportedCapability("working-tree-encoding requires a UTF-8 blob")
        })?;
        Ok(match self {
            Self::Bytes | Self::Utf8 { bom: false } => bytes,
            Self::Utf8 { bom: true } => [self.bom(), bytes.as_slice()].concat(),
            Self::Utf16 { little, .. } => {
                let mut output = self.bom().to_vec();
                for word in text.encode_utf16() {
                    output.extend_from_slice(&if little {
                        word.to_le_bytes()
                    } else {
                        word.to_be_bytes()
                    });
                }
                output
            }
        })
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
        let eol = match attr(b"eol") {
            Attribute::Value(value) if value.eq_ignore_ascii_case(b"lf") => Some(Eol::Lf),
            Attribute::Value(value) if value.eq_ignore_ascii_case(b"crlf") => Some(Eol::Crlf),
            _ => None,
        };
        let mut legacy_input = false;
        let text = match attr(b"text") {
            Attribute::Unspecified => match attr(b"crlf") {
                Attribute::Value(value) if value == b"input" => {
                    legacy_input = true;
                    &Attribute::Set
                }
                legacy => legacy,
            },
            text => text,
        };
        let text = match text {
            Attribute::Unset => Text::Binary,
            Attribute::Set => Text::Force,
            Attribute::Value(value) if value == b"auto" => Text::Auto,
            _ if eol.is_some() => Text::Force,
            _ if config.autocrlf.is_some() => Text::Auto,
            _ => Text::Binary,
        };
        Ok(Self {
            text,
            eol: eol
                .or(legacy_input.then_some(Eol::Lf))
                .or(config.autocrlf)
                .unwrap_or(config.eol),
            safe: config.safe,
            encoding: Encoding::parse(attr(b"working-tree-encoding"))?,
            // Only a set `ident` enables keywords; `ident=<value>` does not.
            ident: (attr(b"ident") == &Attribute::Set).then_some(config.hash),
        })
    }

    pub(crate) fn active(self) -> bool {
        self.text != Text::Binary
            || !matches!(self.encoding, Encoding::Bytes)
            || self.ident.is_some()
    }

    pub(crate) fn automatic_crlf(self, data: &[u8]) -> bool {
        self.text == Text::Auto && has_crlf(data) && looks_like_text(data)
    }

    /// Convert decoded working-tree bytes to canonical blob bytes. Check-in
    /// collapses `ident` keywords before normalizing line endings.
    pub(crate) fn clean(
        self,
        mut decoded: Vec<u8>,
        keep_index_crlf: bool,
        check_round_trip: bool,
    ) -> Result<(Vec<u8>, Option<&'static str>), Error> {
        if self.ident.is_some() {
            decoded = collapse_ident(decoded);
        }
        if self.text == Text::Binary
            || self.text == Text::Auto && (keep_index_crlf || !looks_like_text(&decoded))
        {
            return Ok((decoded, None));
        }
        let mut warning = None;
        if check_round_trip && self.safe != Safe::Off {
            warning = match self.eol {
                Eol::Lf if has_crlf(&decoded) => Some("CRLF will be replaced by LF"),
                Eol::Crlf if has_lone_lf(&decoded) => Some("LF will be replaced by CRLF"),
                _ => None,
            };
            if self.safe == Safe::Reject
                && let Some(reason) = warning
            {
                return Err(Error::UnsupportedCapability(reason));
            }
        }
        if !has_crlf(&decoded) {
            return Ok((decoded, warning));
        }
        let normalized = decoded
            .iter()
            .enumerate()
            .filter_map(|(index, &byte)| {
                (byte != b'\r' || decoded.get(index + 1) != Some(&b'\n')).then_some(byte)
            })
            .collect();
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
        if self.eol == Eol::Crlf
            && self.text != Text::Binary
            && has_lone_lf(&bytes)
            && (self.text == Text::Force || looks_like_text(&bytes) && !has_crlf(&bytes))
        {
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
    haystack
        .windows(needle.len())
        .any(|window| window == needle)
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
pub(crate) fn collapse_ident(data: Vec<u8>) -> Vec<u8> {
    if !contains(&data, b"$Id:") {
        return data;
    }
    let mut output = Vec::with_capacity(data.len());
    let mut index = 0;
    while index < data.len() {
        if let Some(length) = expanded_keyword(&data[index..]) {
            output.extend_from_slice(b"$Id$");
            index += length;
        } else {
            output.push(data[index]);
            index += 1;
        }
    }
    output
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

pub(crate) fn has_crlf(data: &[u8]) -> bool {
    data.windows(2).any(|pair| pair == b"\r\n")
}

fn has_lone_lf(data: &[u8]) -> bool {
    data.first() == Some(&b'\n')
        || data
            .windows(2)
            .any(|pair| pair[1] == b'\n' && pair[0] != b'\r')
}

fn looks_like_text(data: &[u8]) -> bool {
    let mut printable = 0usize;
    let mut nonprintable = 0usize;
    for (index, &byte) in data.iter().enumerate() {
        match byte {
            0 => return false,
            b'\r' if data.get(index + 1) != Some(&b'\n') => return false,
            b'\r' | b'\n' => {}
            8 | 9 | 12 | 27 | 32..=126 | 128..=255 => printable += 1,
            26 if index + 1 == data.len() => {}
            _ => nonprintable += 1,
        }
    }
    (printable >> 7) >= nonprintable
}

#[cfg(test)]
mod tests {
    use super::*;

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
