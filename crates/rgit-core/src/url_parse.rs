//! Clean-room Git URL parser and normalizer matching `git url-parse`.
//!
//! Supports explicit `scheme://` URLs and SCP-like `[user@]host:path` syntax,
//! normalizes percent-encoding, hostnames, default HTTP/HTTPS ports, dot
//! segments, and `ssh`/`git` tilde paths in linear time with zero unsafe code.

use std::fmt;

/// A selectable URL component for `rgit url-parse -c <component>`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum UrlComponent {
    Scheme,
    User,
    Password,
    Host,
    Port,
    Path,
}

impl UrlComponent {
    /// Parse an exact lowercase Git URL component name.
    pub fn parse(name: &str) -> Result<Self, InvalidComponentError> {
        match name {
            "scheme" => Ok(Self::Scheme),
            "user" => Ok(Self::User),
            "password" => Ok(Self::Password),
            "host" => Ok(Self::Host),
            "port" => Ok(Self::Port),
            "path" => Ok(Self::Path),
            _ => Err(InvalidComponentError(name.to_owned())),
        }
    }
}

/// Error returned for an unrecognized `-c <component>` name.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InvalidComponentError(pub String);

impl fmt::Display for InvalidComponentError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "invalid git URL component '{}'", self.0)
    }
}

impl std::error::Error for InvalidComponentError {}

/// A parsed and normalized Git URL.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GitUrl {
    pub scheme: Vec<u8>,
    pub user: Option<Vec<u8>>,
    pub password: Option<Vec<u8>>,
    pub host: Vec<u8>,
    pub port: Option<Vec<u8>>,
    pub path: Vec<u8>,
}

impl GitUrl {
    /// Extract the requested URL component (empty slice when absent).
    pub fn component(&self, component: UrlComponent) -> &[u8] {
        match component {
            UrlComponent::Scheme => &self.scheme,
            UrlComponent::User => self.user.as_deref().unwrap_or_default(),
            UrlComponent::Password => self.password.as_deref().unwrap_or_default(),
            UrlComponent::Host => &self.host,
            UrlComponent::Port => self.port.as_deref().unwrap_or_default(),
            UrlComponent::Path => &self.path,
        }
    }
}

/// Error returned when parsing a Git URL fails.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UrlParseError {
    NotAUrl { raw: Vec<u8>, absolute: bool },
    InvalidUrl { raw: Vec<u8>, reason: &'static str },
}

impl fmt::Display for UrlParseError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NotAUrl {
                raw,
                absolute: true,
            } => {
                let shown = String::from_utf8_lossy(raw);
                write!(
                    f,
                    "'{shown}' is not a URL; if you meant a local repository, use 'file://{shown}'"
                )
            }
            Self::NotAUrl {
                raw,
                absolute: false,
            } => {
                let shown = String::from_utf8_lossy(raw);
                write!(
                    f,
                    "'{shown}' is not a URL; if you meant a local repository, use a 'file://' URL with an absolute path"
                )
            }
            Self::InvalidUrl { raw, reason } => {
                let shown = String::from_utf8_lossy(raw);
                write!(f, "invalid git URL '{shown}': {reason}")
            }
        }
    }
}

impl std::error::Error for UrlParseError {}

/// Parse and normalize a Git URL (including SCP-like `[user@]host:path`).
pub fn parse_git_url(raw: &[u8]) -> Result<GitUrl, UrlParseError> {
    let invalid = |reason: &'static str| UrlParseError::InvalidUrl {
        raw: raw.to_vec(),
        reason,
    };

    // Stage 0: Explicit `scheme://...` vs SCP-like `[user@]host:path` vs non-URL.
    let (scheme, rest_raw): (Vec<u8>, std::borrow::Cow<'_, [u8]>) =
        if let Some(pos) = find_scheme_sep(raw) {
            let scheme_raw = &raw[..pos];
            if !valid_scheme(scheme_raw) {
                return Err(invalid("invalid URL scheme name or missing '://' suffix"));
            }
            (
                scheme_raw.to_ascii_lowercase(),
                std::borrow::Cow::Borrowed(&raw[pos + 3..]),
            )
        } else if let Some((host_part, path_part)) = find_scp_split(raw) {
            let mut rewritten = Vec::with_capacity(host_part.len() + path_part.len() + 1);
            rewritten.extend_from_slice(host_part);
            if !path_part.starts_with(b"/") {
                rewritten.push(b'/');
            }
            rewritten.extend_from_slice(path_part);
            (b"ssh".to_vec(), std::borrow::Cow::Owned(rewritten))
        } else {
            return Err(UrlParseError::NotAUrl {
                raw: raw.to_vec(),
                absolute: raw.starts_with(b"/"),
            });
        };

    // Stage 1a: Decode `%XX` left-to-right only until the end of the authority
    // (the first raw or decoded `/`, `?`, or `#`), so authority validation
    // errors take precedence over malformed escapes in the path/query/fragment.
    let (authority, tail_prefix, tail_raw) =
        decode_authority_pass(&rest_raw).ok_or_else(|| invalid("invalid %XX escape sequence"))?;

    // Userinfo (before first `@`) and hostport (after first `@`).
    let (user, password, hostport) = match authority.iter().position(|&b| b == b'@') {
        Some(at) => {
            let userinfo = &authority[..at];
            let hostport = &authority[at + 1..];
            let (u_raw, p_raw) = match userinfo.iter().position(|&b| b == b':') {
                Some(colon) => (&userinfo[..colon], Some(&userinfo[colon + 1..])),
                None => (userinfo, None),
            };
            let user = normalize_percent_component(u_raw, false)
                .ok_or_else(|| invalid("invalid %XX escape sequence"))?;
            let password = match p_raw {
                Some(p) => Some(
                    normalize_percent_component(p, false)
                        .ok_or_else(|| invalid("invalid %XX escape sequence"))?,
                ),
                None => None,
            };
            (Some(user), password, hostport)
        }
        None => (None, None, authority.as_slice()),
    };

    // Split host and optional port.
    let (host_raw, port_raw) = split_host_port(hostport);
    if host_raw.is_empty() && scheme.as_slice() != b"file" {
        return Err(invalid("missing host and scheme is not 'file:'"));
    }
    if !host_raw.iter().copied().all(valid_host_byte) {
        return Err(invalid("invalid characters in host name"));
    }
    let host = host_raw.to_ascii_lowercase();

    let port = match port_raw {
        Some(p) if !p.is_empty() => {
            if !p.iter().all(u8::is_ascii_digit) {
                return Err(invalid("invalid port number"));
            }
            let trimmed = p
                .iter()
                .position(|&b| b != b'0')
                .map(|i| &p[i..])
                .unwrap_or_default();
            if trimmed.is_empty() {
                return Err(invalid("invalid port number"));
            }
            let num = std::str::from_utf8(trimmed)
                .ok()
                .and_then(|s| s.parse::<u16>().ok())
                .ok_or_else(|| invalid("invalid port number"))?;
            if (scheme.as_slice() == b"http" && num == 80)
                || (scheme.as_slice() == b"https" && num == 443)
            {
                None
            } else {
                Some(num.to_string().into_bytes())
            }
        }
        _ => None,
    };

    // Stage 1b: Decode `%XX` on the remaining path/query/fragment tail.
    let mut tail = Vec::with_capacity(tail_raw.len() + usize::from(tail_prefix.is_some()));
    if let Some(first) = tail_prefix {
        tail.push(first);
    }
    let tail_decoded =
        decode_percent_pass(tail_raw).ok_or_else(|| invalid("invalid %XX escape sequence"))?;
    tail.extend_from_slice(&tail_decoded);

    // Path component: strip query/fragment, normalize escapes, resolve `.`/`..`.
    let path_end = tail
        .iter()
        .position(|&b| b == b'?' || b == b'#')
        .unwrap_or(tail.len());
    let encoded_path = normalize_percent_component(&tail[..path_end], true)
        .ok_or_else(|| invalid("invalid %XX escape sequence"))?;
    let mut path =
        resolve_path_segments(&encoded_path).ok_or_else(|| invalid("invalid '..' path segment"))?;

    if matches!(scheme.as_slice(), b"ssh" | b"git" | b"ssh+git" | b"git+ssh")
        && path.starts_with(b"/~")
    {
        path.remove(0);
    }

    Ok(GitUrl {
        scheme,
        user,
        password,
        host,
        port,
        path,
    })
}

fn find_scheme_sep(bytes: &[u8]) -> Option<usize> {
    bytes.windows(3).position(|w| w == b"://")
}

fn valid_scheme(scheme: &[u8]) -> bool {
    !scheme.is_empty()
        && scheme[0].is_ascii_alphabetic()
        && scheme
            .iter()
            .all(|&b| b.is_ascii_alphanumeric() || matches!(b, b'+' | b'-' | b'.'))
}

fn find_scp_split(bytes: &[u8]) -> Option<(&[u8], &[u8])> {
    let slash = bytes.iter().position(|&b| b == b'/').unwrap_or(bytes.len());
    let prefix = &bytes[..slash];
    let search_start = prefix
        .iter()
        .position(|&b| b == b'@')
        .map(|at| at + 1)
        .unwrap_or(0);
    let host_region = &prefix[search_start..];
    // Handle bracketed IPv6 host `[...]:path` (with optional `user[:pass]@` prefix).
    let rel_colon = if let Some(open) = host_region.iter().position(|&b| b == b'[')
        && let Some(rel_close) = host_region[open + 1..].iter().position(|&b| b == b']')
    {
        let after_bracket = open + 1 + rel_close + 1;
        host_region[after_bracket..]
            .iter()
            .position(|&b| b == b':')
            .map(|rel| after_bracket + rel)
    } else {
        host_region.iter().position(|&b| b == b':')
    };
    if let Some(rel) = rel_colon {
        let colon = search_start + rel;
        return Some((&bytes[..colon], &bytes[colon + 1..]));
    }
    // If `user:pass@host` had a `:` inside userinfo before `@` and no `:` after `@`,
    // Git still treats it as SCP-like (`ssh://user:pass@host/<tail>`).
    if search_start > 0 && prefix[..search_start].contains(&b':') {
        return Some((prefix, &bytes[slash..]));
    }
    None
}

fn hex_value(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

fn decode_authority_pass(input: &[u8]) -> Option<(Vec<u8>, Option<u8>, &[u8])> {
    let mut authority = Vec::new();
    let mut i = 0;
    while i < input.len() {
        let (byte, step) = if input[i] == b'%' {
            let hi = hex_value(*input.get(i + 1)?)?;
            let lo = hex_value(*input.get(i + 2)?)?;
            ((hi << 4) | lo, 3)
        } else {
            (input[i], 1)
        };
        if matches!(byte, b'/' | b'?' | b'#') {
            return Some((authority, Some(byte), &input[i + step..]));
        }
        authority.push(byte);
        i += step;
    }
    Some((authority, None, &[]))
}

fn decode_percent_pass(input: &[u8]) -> Option<Vec<u8>> {
    let mut out = Vec::with_capacity(input.len());
    let mut i = 0;
    while i < input.len() {
        if input[i] == b'%' {
            let hi = hex_value(*input.get(i + 1)?)?;
            let lo = hex_value(*input.get(i + 2)?)?;
            out.push((hi << 4) | lo);
            i += 3;
        } else {
            out.push(input[i]);
            i += 1;
        }
    }
    Some(out)
}

fn push_percent_hex(out: &mut Vec<u8>, byte: u8) {
    const HEX: &[u8; 16] = b"0123456789ABCDEF";
    out.push(b'%');
    out.push(HEX[(byte >> 4) as usize]);
    out.push(HEX[(byte & 0x0f) as usize]);
}

fn is_rfc3986_unreserved(b: u8) -> bool {
    b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.' | b'_' | b'~')
}

fn is_raw_safe(b: u8, allow_slash: bool) -> bool {
    b.is_ascii_alphanumeric()
        || (allow_slash && b == b'/')
        || matches!(
            b,
            b'!' | b'$'
                | b'&'
                | b'\''
                | b'('
                | b')'
                | b'*'
                | b'+'
                | b','
                | b'-'
                | b'.'
                | b':'
                | b';'
                | b'='
                | b'@'
                | b'['
                | b']'
                | b'_'
                | b'~'
        )
}

fn normalize_percent_component(input: &[u8], allow_slash: bool) -> Option<Vec<u8>> {
    let mut out = Vec::with_capacity(input.len());
    let mut i = 0;
    while i < input.len() {
        let b = input[i];
        if b == b'%' {
            let hi = hex_value(*input.get(i + 1)?)?;
            let lo = hex_value(*input.get(i + 2)?)?;
            let decoded = (hi << 4) | lo;
            if is_rfc3986_unreserved(decoded) {
                out.push(decoded);
            } else {
                push_percent_hex(&mut out, decoded);
            }
            i += 3;
        } else if is_raw_safe(b, allow_slash) {
            out.push(b);
            i += 1;
        } else {
            push_percent_hex(&mut out, b);
            i += 1;
        }
    }
    Some(out)
}

fn split_host_port(hostport: &[u8]) -> (&[u8], Option<&[u8]>) {
    if hostport.starts_with(b"[")
        && let Some(close) = hostport.iter().position(|&b| b == b']')
    {
        if hostport.get(close + 1) == Some(&b':') {
            return (&hostport[..=close], Some(&hostport[close + 2..]));
        }
        return (hostport, None);
    }
    match hostport.iter().rposition(|&b| b == b':') {
        Some(colon) => (&hostport[..colon], Some(&hostport[colon + 1..])),
        None => (hostport, None),
    }
}

fn valid_host_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.' | b'_' | b'[' | b']' | b':')
}

fn resolve_path_segments(path: &[u8]) -> Option<Vec<u8>> {
    if path.is_empty() {
        return Some(b"/".to_vec());
    }
    let body = path.strip_prefix(b"/").unwrap_or(path);
    let mut segments: Vec<&[u8]> = Vec::new();
    for segment in body.split(|&b| b == b'/') {
        match segment {
            b"." => {}
            b".." => {
                segments.pop()?;
            }
            other => segments.push(other),
        }
    }
    if segments.is_empty() {
        return Some(b"/".to_vec());
    }
    let total_len: usize = segments.iter().map(|s| s.len() + 1).sum();
    let mut out = Vec::with_capacity(total_len);
    for (idx, seg) in segments.iter().enumerate() {
        if idx == 0 || !segments.is_empty() {
            out.push(b'/');
        }
        out.extend_from_slice(seg);
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_standard_and_scp_urls() -> Result<(), UrlParseError> {
        let u = parse_git_url(b"https://user:pass@Example.COM:8443/a/b.git?x=1#frag")?;
        assert_eq!(u.component(UrlComponent::Scheme), b"https");
        assert_eq!(u.component(UrlComponent::User), b"user");
        assert_eq!(u.component(UrlComponent::Password), b"pass");
        assert_eq!(u.component(UrlComponent::Host), b"example.com");
        assert_eq!(u.component(UrlComponent::Port), b"8443");
        assert_eq!(u.component(UrlComponent::Path), b"/a/b.git");

        let scp = parse_git_url(b"git@github.com:org/repo.git")?;
        assert_eq!(scp.component(UrlComponent::Scheme), b"ssh");
        assert_eq!(scp.component(UrlComponent::User), b"git");
        assert_eq!(scp.component(UrlComponent::Host), b"github.com");
        assert_eq!(scp.component(UrlComponent::Path), b"/org/repo.git");

        let tilde = parse_git_url(b"host:~alice/repo")?;
        assert_eq!(tilde.component(UrlComponent::Path), b"~alice/repo");
        Ok(())
    }

    #[test]
    fn rejects_non_urls_and_invalid_segments() {
        let Err(err) = parse_git_url(b"/tmp/repo") else {
            panic!("expected NotAUrl for /tmp/repo");
        };
        assert_eq!(
            err.to_string(),
            "'/tmp/repo' is not a URL; if you meant a local repository, use 'file:///tmp/repo'"
        );
        let Err(err) = parse_git_url(b"not a url") else {
            panic!("expected NotAUrl for 'not a url'");
        };
        assert_eq!(
            err.to_string(),
            "'not a url' is not a URL; if you meant a local repository, use a 'file://' URL with an absolute path"
        );
        let Err(err) = parse_git_url(b"https://example.com/..") else {
            panic!("expected InvalidUrl for /..");
        };
        assert_eq!(
            err.to_string(),
            "invalid git URL 'https://example.com/..': invalid '..' path segment"
        );
    }
}
