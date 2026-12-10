//! Execution policy over raw inputs. Approval grants only a transport to the validated endpoint.

use alloc::vec::Vec;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Scheme {
    Http,
    Https,
    Ssh,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Refusal {
    RemoteHelper,
    UnsupportedScheme,
    InvalidUrl,
    Hooks,
    Filter,
    FsMonitor,
    CredentialHelper,
    Signing,
    ExternalSsh,
    UntrustedRepository,
    ConfigInclude,
    NetworkOverride,
    Allocation,
}

/// Wire URL spellings contain only visible ASCII except backslash.
pub fn url_byte_allowed(byte: u8) -> bool {
    (byte > 32) & (byte < 127) & (byte != 92)
}

/// Recognize explicit schemes before interpreting any host, port or path.
pub fn scheme(url: &[u8]) -> Result<Scheme, Refusal> {
    if url.is_empty() || url.len() > 8192 {
        return Err(Refusal::InvalidUrl);
    }
    let mut colon = 0;
    while colon < url.len() && url[colon] != b':' {
        colon += 1;
    }
    if colon == url.len() {
        return Err(Refusal::UnsupportedScheme);
    }
    let tail = &url[colon + 1..];
    if tail.starts_with(b":") {
        return Err(Refusal::RemoteHelper);
    }
    if !tail.starts_with(b"//") {
        return Err(Refusal::UnsupportedScheme);
    }
    if !url.iter().copied().all(url_byte_allowed) {
        return Err(Refusal::InvalidUrl);
    }
    match &url[..colon] {
        b"http" => Ok(Scheme::Http),
        b"https" => Ok(Scheme::Https),
        b"ssh" => Ok(Scheme::Ssh),
        _ => Err(Refusal::UnsupportedScheme),
    }
}

pub struct Rewrite<'a> {
    pub prefix: &'a [u8],
    pub replacement: &'a [u8],
}

/// Longest matching prefix wins, with the first entry winning a tie.
/// Callers choose the push-specific rule set first when applicable.
pub fn rewrite(url: &[u8], rules: &[Rewrite<'_>]) -> Result<Option<Vec<u8>>, Refusal> {
    let mut best: Option<&Rewrite<'_>> = None;
    for rule in rules {
        if url.starts_with(rule.prefix)
            && best.is_none_or(|previous| previous.prefix.len() < rule.prefix.len())
        {
            best = Some(rule);
        }
    }
    let Some(rule) = best else {
        return Ok(None);
    };
    let suffix = &url[rule.prefix.len()..];
    let length = rule.replacement.len().saturating_add(suffix.len());
    if length > 8192 {
        return Err(Refusal::InvalidUrl);
    }
    let mut out = Vec::new();
    out.try_reserve_exact(length)
        .map_err(|_| Refusal::Allocation)?;
    out.extend_from_slice(rule.replacement);
    out.extend_from_slice(suffix);
    Ok(Some(out))
}

/// Sections and names are canonical lowercase bytes from the config parser.
pub fn config_refusal(section: &[u8], name: &[u8], explicitly_disabled: bool) -> Option<Refusal> {
    match (section, name) {
        (b"include" | b"includeif", _) => Some(Refusal::ConfigInclude),
        (b"core", b"hookspath") => Some(Refusal::Hooks),
        (b"core", b"fsmonitor") if !explicitly_disabled => Some(Refusal::FsMonitor),
        (b"core", b"sshcommand") => Some(Refusal::ExternalSsh),
        (b"filter", b"clean" | b"smudge" | b"process" | b"required") => Some(Refusal::Filter),
        (b"lfs", _) => Some(Refusal::Filter),
        (b"credential", b"helper") => Some(Refusal::CredentialHelper),
        (b"gpg", b"program") | (b"gpg", b"defaultkeycommand") => Some(Refusal::Signing),
        (b"commit" | b"tag" | b"push", b"gpgsign") if !explicitly_disabled => {
            Some(Refusal::Signing)
        }
        (b"remote", b"vcs" | b"uploadpack" | b"receivepack") => Some(Refusal::RemoteHelper),
        (
            b"http",
            b"proxy" | b"extraheader" | b"sslcert" | b"sslkey" | b"cookiefile" | b"sslcainfo"
            | b"sslcapath",
        )
        | (b"remote", b"proxy")
        | (b"protocol", b"allow") => Some(Refusal::NetworkOverride),
        (b"http", b"sslverify") if explicitly_disabled => Some(Refusal::NetworkOverride),
        _ => None,
    }
}

/// Bytes permitted in protocol-v2 capability names.
#[allow(
    clippy::manual_range_contains,
    reason = "Anneal uses scalar MIR comparisons"
)]
pub fn capability_key_byte(byte: u8) -> bool {
    ((byte >= b'a') & (byte <= b'z'))
        | ((byte >= b'A') & (byte <= b'Z'))
        | ((byte >= b'0') & (byte <= b'9'))
        | (byte == b'-')
        | (byte == b'_')
}

/// Bytes permitted in a Git server or push option.
pub fn server_option_byte(byte: u8) -> bool {
    (byte != 0) & (byte != 10)
}

/// Bytes permitted in the revision argument of a deepen-not request.
pub fn shallow_revision_byte(byte: u8) -> bool {
    (byte > 32) & (byte != 127)
}
