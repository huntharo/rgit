//! Config value types, key patterns and URL-scoped lookups.
//!
//! The rules follow the public git-config manual: `--type` canonicalization,
//! `--get-regexp` key patterns and `<section>.<url>.<key>` matching.
use std::{fmt, path::Path};

use super::{
    config::Entry,
    config_stack::{Setting, interpolate_path},
};

/// A `--type` canonicalization.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ValueType {
    Bool,
    Int,
    BoolOrInt,
    Path,
    ExpiryDate,
    Color,
}

impl ValueType {
    pub fn parse(name: &str) -> Option<Self> {
        Some(match name {
            "bool" => Self::Bool,
            "int" => Self::Int,
            "bool-or-int" => Self::BoolOrInt,
            "path" => Self::Path,
            "expiry-date" => Self::ExpiryDate,
            "color" => Self::Color,
            _ => return None,
        })
    }
}

/// A value that cannot be represented in the requested type.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ValueError {
    Boolean {
        key: Vec<u8>,
        value: Vec<u8>,
    },
    Numeric {
        key: Vec<u8>,
        value: Vec<u8>,
        reason: &'static str,
    },
    Missing {
        key: Vec<u8>,
    },
    Color {
        value: Vec<u8>,
    },
    Timestamp {
        key: Vec<u8>,
        value: Vec<u8>,
    },
    Path {
        key: Vec<u8>,
    },
}

impl fmt::Display for ValueError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let show = |bytes: &[u8]| String::from_utf8_lossy(bytes).into_owned();
        match self {
            Self::Boolean { key, value } => write!(
                f,
                "bad boolean config value '{}' for '{}'",
                show(value),
                show(key)
            ),
            Self::Numeric { key, value, reason } => write!(
                f,
                "bad numeric config value '{}' for '{}': {reason}",
                show(value),
                show(key)
            ),
            Self::Missing { key } => write!(f, "missing value for '{}'", show(key)),
            Self::Color { value } => write!(f, "invalid color value: {}", show(value)),
            Self::Timestamp { key, value } => write!(
                f,
                "'{}' for '{}' is not a valid timestamp",
                show(value),
                show(key)
            ),
            Self::Path { key } => write!(f, "failed to expand user dir in: '{}'", show(key)),
        }
    }
}

impl std::error::Error for ValueError {}

/// Inputs to canonicalization that come from the caller's environment.
pub struct Context<'a> {
    pub home: Option<&'a Path>,
    /// Current Unix time for relative expiry dates.
    pub now: i64,
}

/// Canonicalize `value` (None for a key without `=`) as `kind`.
pub fn canonical(
    kind: ValueType,
    key: &[u8],
    value: Option<&[u8]>,
    context: &Context<'_>,
) -> Result<Vec<u8>, ValueError> {
    let numeric = |value: &[u8]| {
        parse_integer(value).map_err(|reason| ValueError::Numeric {
            key: key.to_vec(),
            value: value.to_vec(),
            reason,
        })
    };
    match kind {
        ValueType::Bool => match value {
            None => Ok(b"true".to_vec()),
            Some(value) => match boolean_name(value) {
                Some(flag) => Ok(bool_text(flag)),
                None => parse_integer(value)
                    .map(|number| bool_text(number != 0))
                    .map_err(|_| ValueError::Boolean {
                        key: key.to_vec(),
                        value: value.to_vec(),
                    }),
            },
        },
        ValueType::Int => numeric(value.unwrap_or_default()).map(|n| n.to_string().into_bytes()),
        ValueType::BoolOrInt => match value {
            None => Ok(b"true".to_vec()),
            Some(value) => match boolean_name(value) {
                Some(flag) => Ok(bool_text(flag)),
                None => numeric(value).map(|n| n.to_string().into_bytes()),
            },
        },
        ValueType::Path => {
            let value = value.ok_or_else(|| ValueError::Missing { key: key.to_vec() })?;
            if value.starts_with(b"~") && !value.starts_with(b"~/") && value != b"~" {
                return Err(ValueError::Path { key: key.to_vec() });
            }
            // Like Git, `~/` is replaced textually with the home directory
            // and a `/` separator on every platform.
            if let Some(tail) = value.strip_prefix(b"~") {
                let home = context
                    .home
                    .ok_or_else(|| ValueError::Path { key: key.to_vec() })?;
                return Ok([home.as_os_str().as_encoded_bytes(), tail].concat());
            }
            interpolate_path(value, context.home)
                .map(|path| path.into_os_string().into_encoded_bytes())
                .map_err(|_| ValueError::Path { key: key.to_vec() })
        }
        ValueType::ExpiryDate => {
            let value = value.ok_or_else(|| ValueError::Missing { key: key.to_vec() })?;
            expiry(value, context.now)
                .map(|seconds| seconds.to_string().into_bytes())
                .ok_or_else(|| ValueError::Timestamp {
                    key: key.to_vec(),
                    value: value.to_vec(),
                })
        }
        ValueType::Color => {
            let value = value.ok_or_else(|| ValueError::Missing { key: key.to_vec() })?;
            color(value).ok_or_else(|| ValueError::Color {
                value: value.to_vec(),
            })
        }
    }
}

/// The stored form of a value written with `--type`. Booleans and integers
/// are normalized; the other types are validated and stored as given.
pub fn normalize_for_write(
    kind: ValueType,
    key: &[u8],
    value: &[u8],
    context: &Context<'_>,
) -> Result<Vec<u8>, ValueError> {
    let canonical = canonical(kind, key, Some(value), context)?;
    Ok(match kind {
        ValueType::Bool | ValueType::Int | ValueType::BoolOrInt => canonical,
        ValueType::Path | ValueType::ExpiryDate | ValueType::Color => value.to_vec(),
    })
}

fn bool_text(flag: bool) -> Vec<u8> {
    if flag {
        b"true".to_vec()
    } else {
        b"false".to_vec()
    }
}

fn boolean_name(value: &[u8]) -> Option<bool> {
    if value.is_empty() {
        return Some(false);
    }
    for (name, flag) in [
        (b"true".as_slice(), true),
        (b"yes", true),
        (b"on", true),
        (b"false", false),
        (b"no", false),
        (b"off", false),
    ] {
        if value.eq_ignore_ascii_case(name) {
            return Some(flag);
        }
    }
    None
}

/// Parse a C-style integer (decimal, `0x` hex or leading-zero octal) with an
/// optional `k`, `m` or `g` binary unit suffix.
pub fn parse_integer(value: &[u8]) -> Result<i64, &'static str> {
    const UNIT: &str = "invalid unit";
    const RANGE: &str = "out of range";
    let mut rest = value.trim_ascii_start();
    let negative = match rest.first() {
        Some(b'-') => {
            rest = &rest[1..];
            true
        }
        Some(b'+') => {
            rest = &rest[1..];
            false
        }
        _ => false,
    };
    let (radix, digits) = if let Some(hex) = rest
        .strip_prefix(b"0x")
        .or_else(|| rest.strip_prefix(b"0X"))
        .filter(|hex| hex.first().is_some_and(u8::is_ascii_hexdigit))
    {
        (16, hex)
    } else if rest.len() > 1 && rest[0] == b'0' && rest[1].is_ascii_digit() {
        (8, &rest[1..])
    } else {
        (10, rest)
    };
    let count = digits
        .iter()
        .take_while(|&&byte| char::from(byte).is_digit(radix))
        .count();
    if count == 0 {
        return Err(UNIT);
    }
    let mut magnitude: u64 = 0;
    for &byte in &digits[..count] {
        let digit = char::from(byte).to_digit(radix).ok_or(UNIT)?;
        magnitude = magnitude
            .checked_mul(u64::from(radix))
            .and_then(|value| value.checked_add(u64::from(digit)))
            .ok_or(RANGE)?;
    }
    let factor: u64 = match &digits[count..] {
        b"" => 1,
        [b'k' | b'K'] => 1 << 10,
        [b'm' | b'M'] => 1 << 20,
        [b'g' | b'G'] => 1 << 30,
        _ => return Err(UNIT),
    };
    let magnitude = magnitude.checked_mul(factor).ok_or(RANGE)?;
    if negative {
        0i64.checked_sub_unsigned(magnitude).ok_or(RANGE)
    } else {
        i64::try_from(magnitude).map_err(|_| RANGE)
    }
}

fn expiry(value: &[u8], now: i64) -> Option<u64> {
    let text = std::str::from_utf8(value).ok()?.trim();
    match text {
        "never" | "false" => return Some(0),
        "now" | "all" => return Some(u64::MAX),
        _ => {}
    }
    if let Ok(seconds) = text.parse::<u64>() {
        return Some(seconds);
    }
    let words = text
        .split(|c: char| c == '.' || c.is_ascii_whitespace())
        .filter(|word| !word.is_empty())
        .collect::<Vec<_>>();
    if let [count, unit, "ago"] = words.as_slice() {
        let count = count.parse::<i64>().ok()?;
        let unit = match unit.trim_end_matches('s') {
            "second" => 1,
            "minute" => 60,
            "hour" => 3600,
            "day" => 86_400,
            "week" => 604_800,
            _ => return None,
        };
        return u64::try_from(now.saturating_sub(count.saturating_mul(unit))).ok();
    }
    crate::dates::parse_date(text)
        .map(|(seconds, _)| seconds)
        .and_then(|seconds| u64::try_from(seconds).ok())
}

/// Render a color specification as an ANSI SGR sequence.
pub fn color(value: &[u8]) -> Option<Vec<u8>> {
    const ATTRIBUTES: [(&[u8], u8); 7] = [
        (b"bold", 1),
        (b"dim", 2),
        (b"italic", 3),
        (b"ul", 4),
        (b"blink", 5),
        (b"reverse", 7),
        (b"strike", 9),
    ];
    let mut reset = false;
    let mut on = [false; 7];
    let mut off = [false; 7];
    let mut colors: Vec<Option<String>> = Vec::new();
    for word in value
        .split(|byte| byte.is_ascii_whitespace())
        .filter(|word| !word.is_empty())
    {
        if word == b"reset" {
            reset = true;
            continue;
        }
        if let Some(color) = color_word(word) {
            if colors.len() == 2 {
                return None;
            }
            colors.push(color);
            continue;
        }
        let (negated, name) = match word.strip_prefix(b"no") {
            Some(name) => (true, name.strip_prefix(b"-").unwrap_or(name)),
            None => (false, word),
        };
        let index = ATTRIBUTES.iter().position(|(attr, _)| *attr == name)?;
        if negated {
            off[index] = true;
        } else {
            on[index] = true;
        }
    }
    let mut codes: Vec<String> = Vec::new();
    for (index, (_, code)) in ATTRIBUTES.iter().enumerate() {
        if on[index] {
            codes.push(code.to_string());
        }
    }
    for (index, (_, code)) in ATTRIBUTES.iter().enumerate() {
        if off[index] {
            codes.push(if *code == 1 { 22 } else { code + 20 }.to_string());
        }
    }
    for (position, color) in colors.iter().enumerate() {
        if let Some(color) = color {
            codes.push(if position == 0 {
                color.clone()
            } else {
                background(color)
            });
        }
    }
    if !reset && codes.is_empty() {
        return Some(Vec::new());
    }
    let mut out = b"\x1b[".to_vec();
    if reset && !codes.is_empty() {
        out.push(b';');
    }
    out.extend_from_slice(codes.join(";").as_bytes());
    out.push(b'm');
    Some(out)
}

fn background(foreground: &str) -> String {
    if let Some(rest) = foreground.strip_prefix("38;") {
        return format!("48;{rest}");
    }
    match foreground.parse::<u8>() {
        Ok(code) => (code + 10).to_string(),
        Err(_) => foreground.to_string(),
    }
}

/// A foreground SGR code, None for `normal`, or no match.
fn color_word(word: &[u8]) -> Option<Option<String>> {
    const NAMES: [&[u8]; 8] = [
        b"black", b"red", b"green", b"yellow", b"blue", b"magenta", b"cyan", b"white",
    ];
    let lower = word.to_ascii_lowercase();
    if lower == b"normal" || lower == b"-1" {
        return Some(None);
    }
    if lower == b"default" {
        return Some(Some("39".into()));
    }
    let (bright, name) = match lower.strip_prefix(b"bright") {
        Some(name) => (true, name),
        None => (false, lower.as_slice()),
    };
    if let Some(index) = NAMES.iter().position(|candidate| *candidate == name) {
        let base = if bright { 90 } else { 30 };
        return Some(Some((base + index).to_string()));
    }
    if let Some(hex) = word.strip_prefix(b"#") {
        let channel = |digits: &[u8]| {
            std::str::from_utf8(digits)
                .ok()
                .and_then(|text| u8::from_str_radix(text, 16).ok())
        };
        let rgb = match hex.len() {
            6 => [
                channel(&hex[0..2])?,
                channel(&hex[2..4])?,
                channel(&hex[4..6])?,
            ],
            3 => {
                let one = |index: usize| channel(&[hex[index], hex[index]]);
                [one(0)?, one(1)?, one(2)?]
            }
            _ => return None,
        };
        return Some(Some(format!("38;2;{};{};{}", rgb[0], rgb[1], rgb[2])));
    }
    if word.iter().all(u8::is_ascii_digit) && !word.is_empty() && word.len() <= 3 {
        let number = std::str::from_utf8(word).ok()?.parse::<u16>().ok()?;
        return match number {
            0..=7 => Some(Some((30 + number).to_string())),
            8..=15 => Some(Some((90 + number - 8).to_string())),
            16..=255 => Some(Some(format!("38;5;{number}"))),
            _ => None,
        };
    }
    None
}

/// The canonical `section[.subsection].name` spelling of an entry.
pub fn canonical_key(entry: &Entry) -> Vec<u8> {
    let mut key = entry.section.to_ascii_lowercase();
    key.push(b'.');
    if let Some(subsection) = &entry.subsection {
        key.extend_from_slice(subsection);
        key.push(b'.');
    }
    key.extend_from_slice(&entry.name.to_ascii_lowercase());
    key
}

/// A compiled `--get-regexp` key or value pattern.
pub struct Pattern {
    regex: crate::grep::Pattern,
    negated: bool,
}

/// Which pattern failed to compile.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PatternKind {
    Key,
    Value,
}

#[derive(Debug)]
pub struct PatternError {
    pub kind: PatternKind,
    pub pattern: Vec<u8>,
}

impl fmt::Display for PatternError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let pattern = String::from_utf8_lossy(&self.pattern);
        match self.kind {
            PatternKind::Key => write!(f, "invalid key pattern: {pattern}"),
            PatternKind::Value => write!(f, "invalid pattern: {pattern}"),
        }
    }
}

impl std::error::Error for PatternError {}

const PATTERN_WORK: usize = 64 * 1024 * 1024;

impl Pattern {
    /// Compile a key pattern. Like a key, the part before the first dot and
    /// after the last dot is case-folded; a subsection stays case-sensitive.
    pub fn key(raw: &[u8]) -> Result<Self, PatternError> {
        let mut folded = raw.to_vec();
        match (
            raw.iter().position(|&b| b == b'.'),
            raw.iter().rposition(|&b| b == b'.'),
        ) {
            (Some(first), Some(last)) => {
                folded[..first].make_ascii_lowercase();
                folded[last..].make_ascii_lowercase();
            }
            _ => folded.make_ascii_lowercase(),
        }
        let regex = crate::grep::Pattern::extended(&folded).map_err(|_| PatternError {
            kind: PatternKind::Key,
            pattern: raw.to_vec(),
        })?;
        Ok(Self {
            regex,
            negated: false,
        })
    }

    /// Compile a value pattern; a leading `!` selects non-matching values.
    pub fn value(raw: &[u8]) -> Result<Self, PatternError> {
        let (negated, body) = match raw.strip_prefix(b"!") {
            Some(body) => (true, body),
            None => (false, raw),
        };
        let regex = crate::grep::Pattern::extended(body).map_err(|_| PatternError {
            kind: PatternKind::Value,
            pattern: raw.to_vec(),
        })?;
        Ok(Self { regex, negated })
    }

    pub fn matches(&self, text: &[u8]) -> Result<bool, crate::Error> {
        let mut states = Vec::new();
        let mut budget = PATTERN_WORK;
        // A multiline value is a single match subject. In particular,
        // anchors must not select one line for removal by --unset-all.
        let found = self.regex.matches(text, &mut states, &mut budget)?;
        Ok(found != self.negated)
    }

    /// Match a value; a key without a value never matches a positive pattern.
    pub fn matches_value(&self, value: Option<&[u8]>) -> Result<bool, crate::Error> {
        match value {
            Some(value) => self.matches(value),
            None => Ok(self.negated),
        }
    }
}

/// A parsed, normalized URL used by `--get-urlmatch`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UrlParts {
    scheme: Vec<u8>,
    user: Option<Vec<u8>>,
    host: Vec<u8>,
    port: Option<Vec<u8>>,
    path: Vec<u8>,
}

#[derive(Debug)]
pub struct UrlError;

impl fmt::Display for UrlError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("invalid URL scheme name or missing '://' suffix")
    }
}

impl std::error::Error for UrlError {}

impl UrlParts {
    pub fn parse(url: &[u8]) -> Result<Self, UrlError> {
        let colon = find(url, b"://").ok_or(UrlError)?;
        let scheme = &url[..colon];
        if scheme.is_empty()
            || !scheme[0].is_ascii_alphabetic()
            || !scheme
                .iter()
                .all(|b| b.is_ascii_alphanumeric() || b"+-.".contains(b))
        {
            return Err(UrlError);
        }
        let scheme = scheme.to_ascii_lowercase();
        let rest = &url[colon + 3..];
        for (i, &byte) in rest.iter().enumerate() {
            if byte == b'%'
                && !rest
                    .get(i + 1..i + 3)
                    .is_some_and(|digits| digits.iter().all(u8::is_ascii_hexdigit))
            {
                return Err(UrlError);
            }
        }
        let end = rest
            .iter()
            .position(|b| b"/?#".contains(b))
            .unwrap_or(rest.len());
        let (authority, tail) = rest.split_at(end);
        let (user, hostport) = match authority.iter().rposition(|&b| b == b'@') {
            Some(at) => {
                let userinfo = &authority[..at];
                let user = userinfo
                    .iter()
                    .position(|&b| b == b':')
                    .map_or(userinfo, |colon| &userinfo[..colon]);
                (Some(percent_normalize(user)), &authority[at + 1..])
            }
            None => (None, authority),
        };
        let (host, port) = split_port(hostport);
        if host.is_empty() && scheme != b"file" {
            return Err(UrlError);
        }
        let host = host.to_ascii_lowercase();
        let default_port: Option<&[u8]> = match scheme.as_slice() {
            b"http" => Some(b"80"),
            b"https" => Some(b"443"),
            b"ftp" => Some(b"21"),
            b"ftps" => Some(b"990"),
            b"git" => Some(b"9418"),
            b"ssh" => Some(b"22"),
            _ => None,
        };
        let port = port
            .filter(|port| !port.is_empty())
            .map(|port| {
                if !port.iter().all(u8::is_ascii_digit) {
                    return Err(UrlError);
                }
                let number = std::str::from_utf8(port)
                    .map_err(|_| UrlError)?
                    .parse::<std::num::NonZeroU16>()
                    .map_err(|_| UrlError)?;
                Ok(number.to_string().into_bytes())
            })
            .transpose()?
            .filter(|port| Some(port.as_slice()) != default_port);
        let path_end = tail
            .iter()
            .position(|b| b"?#".contains(b))
            .unwrap_or(tail.len());
        let path = normalize_path(&percent_normalize(&tail[..path_end]))?;
        Ok(Self {
            scheme,
            user,
            host,
            port,
            path,
        })
    }

    /// The match quality of this configured URL for `url`, if it applies:
    /// (matched path length, user matched).
    fn score(&self, url: &Self) -> Option<(usize, bool)> {
        if self.scheme != url.scheme
            || self.port != url.port
            || !host_matches(&self.host, &url.host)
        {
            return None;
        }
        let user = match &self.user {
            Some(user) => {
                if url.user.as_ref() != Some(user) {
                    return None;
                }
                true
            }
            None => false,
        };
        let prefix = self.path.strip_suffix(b"/").unwrap_or(&self.path);
        let target = url.path.as_slice();
        let matched = target == prefix
            || (target.starts_with(prefix) && target.get(prefix.len()) == Some(&b'/'));
        matched.then_some((prefix.len(), user))
    }
}

fn find(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack
        .windows(needle.len())
        .position(|window| window == needle)
}

fn split_port(hostport: &[u8]) -> (&[u8], Option<&[u8]>) {
    if hostport.starts_with(b"[") {
        if let Some(close) = hostport.iter().position(|&b| b == b']') {
            let (host, rest) = hostport.split_at(close + 1);
            return (host, rest.strip_prefix(b":"));
        }
        return (hostport, None);
    }
    match hostport.iter().rposition(|&b| b == b':') {
        Some(colon) => (&hostport[..colon], Some(&hostport[colon + 1..])),
        None => (hostport, None),
    }
}

fn percent_normalize(bytes: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'%'
            && let (Some(&high), Some(&low)) = (bytes.get(index + 1), bytes.get(index + 2))
            && high.is_ascii_hexdigit()
            && low.is_ascii_hexdigit()
        {
            let hex = |b: u8| char::from(b).to_digit(16).map_or(0, |d| d as u8);
            let decoded = hex(high) * 16 + hex(low);
            if decoded.is_ascii_alphanumeric() || b"-._~".contains(&decoded) {
                out.push(decoded);
            } else {
                out.push(b'%');
                out.push(high.to_ascii_uppercase());
                out.push(low.to_ascii_uppercase());
            }
            index += 3;
        } else {
            out.push(bytes[index]);
            index += 1;
        }
    }
    out
}

fn normalize_path(path: &[u8]) -> Result<Vec<u8>, UrlError> {
    let mut segments: Vec<&[u8]> = Vec::new();
    let trailing = path.ends_with(b"/") || path.ends_with(b"/.") || path.ends_with(b"/..");
    for segment in path.split(|&b| b == b'/').filter(|s| !s.is_empty()) {
        match segment {
            b"." => {}
            b".." => {
                segments.pop().ok_or(UrlError)?;
            }
            segment => segments.push(segment),
        }
    }
    let mut out = Vec::new();
    for segment in &segments {
        out.push(b'/');
        out.extend_from_slice(segment);
    }
    if out.is_empty() || trailing {
        out.push(b'/');
    }
    Ok(out)
}

fn host_matches(pattern: &[u8], host: &[u8]) -> bool {
    let patterns = pattern.split(|&b| b == b'.').collect::<Vec<_>>();
    let labels = host.split(|&b| b == b'.').collect::<Vec<_>>();
    patterns.len() == labels.len()
        && patterns
            .iter()
            .zip(&labels)
            .all(|(pattern, label)| super::glob::wild(pattern, label, false, true))
}

/// A URL score (None for the plain section key) and its setting.
type Candidate<'a> = (Option<(usize, bool)>, &'a Setting);

/// The best value for each key in `section` (or the single `key`) whose
/// configured URL matches `url`. Results are sorted by canonical key.
pub fn url_matches<'a>(
    settings: &'a [Setting],
    section: &[u8],
    key: Option<&[u8]>,
    url: &UrlParts,
) -> Vec<(Vec<u8>, &'a Setting)> {
    let mut best: std::collections::BTreeMap<Vec<u8>, Candidate<'a>> =
        std::collections::BTreeMap::new();
    for setting in settings {
        let entry = &setting.entry;
        if !entry.section.eq_ignore_ascii_case(section)
            || key.is_some_and(|key| !entry.name.eq_ignore_ascii_case(key))
        {
            continue;
        }
        let score = match &entry.subsection {
            None => None,
            Some(subsection) => match UrlParts::parse(subsection)
                .ok()
                .and_then(|configured| configured.score(url))
            {
                Some(score) => Some(score),
                None => continue,
            },
        };
        let name = entry.name.to_ascii_lowercase();
        match best.get(&name) {
            Some((current, _)) if *current > score => {}
            _ => {
                best.insert(name, (score, setting));
            }
        }
    }
    best.into_iter()
        .map(|(name, (_, setting))| {
            let mut full = section.to_ascii_lowercase();
            full.push(b'.');
            full.extend_from_slice(&name);
            (full, setting)
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn context() -> Context<'static> {
        Context {
            home: Some(Path::new("/home/u")),
            now: 1_000_000,
        }
    }

    fn typed(kind: ValueType, value: Option<&str>) -> Result<String, ValueError> {
        canonical(kind, b"t.k", value.map(str::as_bytes), &context())
            .map(|bytes| String::from_utf8_lossy(&bytes).into_owned())
    }

    #[test]
    fn booleans_and_integers_follow_git_config() {
        for (value, expected) in [
            (None, "true"),
            (Some(""), "false"),
            (Some("YES"), "true"),
            (Some("off"), "false"),
            (Some("10k"), "true"),
            (Some("-0"), "false"),
        ] {
            assert_eq!(typed(ValueType::Bool, value).as_deref(), Ok(expected));
        }
        for (value, expected) in [
            ("0x10", 16),
            ("010", 8),
            (" 5", 5),
            ("+5", 5),
            ("1K", 1024),
            ("1g", 1 << 30),
            ("-3", -3),
        ] {
            assert_eq!(parse_integer(value.as_bytes()), Ok(expected), "{value}");
        }
        for (value, reason) in [
            ("5 ", "invalid unit"),
            ("1t", "invalid unit"),
            ("", "invalid unit"),
            ("2gk", "invalid unit"),
            ("99999999999999999999", "out of range"),
        ] {
            assert_eq!(parse_integer(value.as_bytes()), Err(reason), "{value}");
        }
        assert_eq!(
            typed(ValueType::BoolOrInt, Some("10k")).as_deref(),
            Ok("10240")
        );
        assert_eq!(
            typed(ValueType::BoolOrInt, Some("on")).as_deref(),
            Ok("true")
        );
        assert!(typed(ValueType::Bool, Some("maybe")).is_err());
    }

    #[test]
    fn colors_render_ansi_sequences() {
        for (spec, expected) in [
            ("red bold", "\x1b[1;31m"),
            ("0", "\x1b[30m"),
            ("8", "\x1b[90m"),
            ("196", "\x1b[38;5;196m"),
            ("#ff0000", "\x1b[38;2;255;0;0m"),
            ("#FFF", "\x1b[38;2;255;255;255m"),
            ("red blue", "\x1b[31;44m"),
            ("normal red", "\x1b[41m"),
            ("reset", "\x1b[m"),
            ("reset red", "\x1b[;31m"),
            ("nobold", "\x1b[22m"),
            ("no-ul", "\x1b[24m"),
            ("ul bold", "\x1b[1;4m"),
            ("red bold ul nobold", "\x1b[1;4;22;31m"),
            ("default default", "\x1b[39;49m"),
            ("brightblue brightred", "\x1b[94;101m"),
            ("Red", "\x1b[31m"),
            ("normal", ""),
            ("", ""),
        ] {
            assert_eq!(
                typed(ValueType::Color, Some(spec)).as_deref(),
                Ok(expected),
                "{spec}"
            );
        }
        for invalid in ["BOLD", "256", "red blue green", "yes"] {
            assert!(typed(ValueType::Color, Some(invalid)).is_err(), "{invalid}");
        }
    }

    #[test]
    fn paths_and_expiry_dates() {
        assert_eq!(
            typed(ValueType::Path, Some("~/x")).as_deref(),
            Ok("/home/u/x")
        );
        assert_eq!(typed(ValueType::Path, Some("rel")).as_deref(), Ok("rel"));
        assert!(typed(ValueType::Path, None).is_err());
        assert_eq!(
            typed(ValueType::ExpiryDate, Some("never")).as_deref(),
            Ok("0")
        );
        assert_eq!(
            typed(ValueType::ExpiryDate, Some("now")).as_deref(),
            Ok("18446744073709551615")
        );
        assert_eq!(
            typed(ValueType::ExpiryDate, Some("1700000000")).as_deref(),
            Ok("1700000000")
        );
        assert_eq!(
            typed(ValueType::ExpiryDate, Some("2.days.ago")).as_deref(),
            Ok("827200")
        );
        assert!(typed(ValueType::ExpiryDate, Some("bogus")).is_err());
    }

    #[test]
    fn key_patterns_fold_section_and_name_only() {
        let matches = |pattern: &str, key: &str| {
            Pattern::key(pattern.as_bytes())
                .ok()
                .and_then(|p| p.matches(key.as_bytes()).ok())
                .unwrap_or(false)
        };
        assert!(matches("T\\.A", "t.a"));
        assert!(matches("sub\\.MiXed\\.KEY", "sub.MiXed.key"));
        assert!(!matches("sub\\.MiXed", "sub.MiXed.key"));
        assert!(!matches("MiXed", "sub.MiXed.key"));
        assert!(Pattern::key(b"[").is_err());
        let negated = Pattern::value(b"!^yes").ok();
        assert!(
            negated
                .as_ref()
                .is_some_and(|p| p.matches(b"no").unwrap_or(false))
        );
        assert!(
            negated
                .as_ref()
                .is_some_and(|p| !p.matches(b"yes").unwrap_or(true))
        );
    }

    #[test]
    fn urls_normalize_like_git() {
        let parse = |url: &str| UrlParts::parse(url.as_bytes()).ok();
        assert_eq!(
            parse("HTTPS://A.Example.COM:443/a/../p"),
            parse("https://a.example.com/p")
        );
        assert_eq!(
            parse("https://a.example.com/%70"),
            parse("https://a.example.com/p")
        );
        assert_eq!(
            parse("https://a.example.com"),
            parse("https://a.example.com/")
        );
        for invalid in [
            "not-a-url",
            "https://",
            "https://a:0",
            "https://a:65536",
            "https://a/%2e%2e/x",
            "https://a/%a",
        ] {
            assert!(parse(invalid).is_none(), "{invalid}");
        }
        assert!(parse("https://a:65535").is_some());
        assert!(parse("file:///work").is_some());
        let score = |config: &str, url: &str| parse(config)?.score(&parse(url)?);
        assert_eq!(
            score("https://a.example.com/foo/", "https://a.example.com/foo"),
            Some((4, false))
        );
        assert_eq!(
            score("https://a.example.com/fo", "https://a.example.com/foo"),
            None
        );
        assert_eq!(
            score("https://*.example.com", "https://a.example.com/x"),
            Some((0, false))
        );
        assert_eq!(
            score("https://*.example.com", "https://a.b.example.com"),
            None
        );
        assert_eq!(
            score("https://u@a.example.com", "https://a.example.com"),
            None
        );
        assert_eq!(
            score("https://u@a.example.com", "https://u@a.example.com"),
            Some((0, true))
        );
        assert_eq!(
            score("https://a.example.com:8443", "https://a.example.com"),
            None
        );
    }
}
