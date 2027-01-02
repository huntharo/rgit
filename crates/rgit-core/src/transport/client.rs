use std::{
    cell::RefCell,
    fmt,
    io::{self, Read, Write},
    net::{SocketAddr, TcpStream},
    sync::{
        Arc, Mutex, OnceLock, PoisonError, Weak,
        atomic::{AtomicUsize, Ordering},
    },
    time::{Duration, Instant},
};

use base64::{Engine, engine::general_purpose::STANDARD};
use rgit_kernel::transport::{Refusal, Scheme, scheme};
use rustls::{ClientConnection, StreamOwned};
use ureq::{
    Timeout,
    http::{Uri, header},
    tls::{Certificate, RootCerts, TlsConfig},
    unversioned::{
        resolver::{DefaultResolver, ResolvedSocketAddrs},
        transport::{
            Buffers, ConnectionDetails, Connector, Either, LazyBuffers, NextTimeout,
            ShutdownHandle, Transport as HttpTransport,
            time::{Duration as UreqDuration, Instant as UreqInstant},
        },
    },
};

use super::{
    Cancellation, Error, HttpCredential, Options, Repository, SshService as Service,
    h2::{self, H2Pool, HttpVersion, PoolOutcome, PreconnectedTlsTransport, TlsConfigs},
    ssh::Ssh,
};

const TIMEOUT: Duration = Duration::from_secs(15);
const READ_TIMEOUT: Duration = Duration::from_secs(180);
const GLOBAL_TIMEOUT: Duration = Duration::from_secs(600);
const USER_AGENT: &str = concat!("rgit/", env!("CARGO_PKG_VERSION"));
const MAX_CONGESTION_NAME_LEN: usize = 64;
const SUPPORTS_PER_SOCKET_CONGESTION: bool = cfg!(any(
    target_os = "linux",
    target_os = "android",
    target_os = "freebsd",
    target_os = "fuchsia",
    target_os = "illumos"
));

fn effective_congestion(policy: HttpCongestionControl) -> HttpCongestionControl {
    if SUPPORTS_PER_SOCKET_CONGESTION {
        policy
    } else {
        // Platforms without per-socket TCP_CONGESTION (macOS, Windows) always
        // leave sockets on the OS/template default, so normalize every policy
        // to Auto to keep sharing the single lazy platform HTTPS agent.
        HttpCongestionControl::Auto
    }
}

/// Best-effort client-socket TCP congestion control preference for Smart HTTP(S).
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub enum HttpCongestionControl {
    /// Probe `bbr3` -> `bbr2` -> `bbr`, silently falling back to the OS default.
    #[default]
    Auto,
    /// Leave the socket on the operating system's default congestion control.
    OsDefault,
    /// Request an explicit congestion control algorithm, silently falling back
    /// to the OS default if unsupported or disallowed by the kernel.
    Algorithm(String),
}

impl HttpCongestionControl {
    /// Ordered candidate list probed in [`Self::Auto`] mode.
    pub const AUTO_PREFERENCE: &'static [&'static str] = &["bbr3", "bbr2", "bbr"];

    /// Parse a `rgit.httpCongestionControl` config value.
    pub fn parse(raw: &[u8]) -> Result<Self, Error> {
        let trimmed = trim_horizontal_space(raw);
        if trimmed.is_empty() {
            return Ok(Self::Auto);
        }
        if !is_valid_congestion_token(trimmed) {
            return Err(Error::Protocol("invalid rgit.httpCongestionControl"));
        }
        let lower = String::from_utf8(trimmed.to_ascii_lowercase())
            .map_err(|_| Error::Protocol("invalid rgit.httpCongestionControl"))?;
        Ok(match lower.as_str() {
            "auto" | "true" | "yes" | "on" | "1" => Self::Auto,
            "default" | "off" | "none" | "false" | "no" | "0" => Self::OsDefault,
            _ => Self::Algorithm(lower),
        })
    }

    pub(super) fn parse_entry(entry: &crate::store::config::Entry) -> Result<Self, Error> {
        match entry.value.as_deref() {
            None => Ok(Self::Auto),
            Some(raw) => Self::parse(raw),
        }
    }
}

fn trim_horizontal_space(mut bytes: &[u8]) -> &[u8] {
    while let Some((&first, rest)) = bytes.split_first() {
        if matches!(first, b' ' | b'\t') {
            bytes = rest;
        } else {
            break;
        }
    }
    while let Some((&last, rest)) = bytes.split_last() {
        if matches!(last, b' ' | b'\t') {
            bytes = rest;
        } else {
            break;
        }
    }
    bytes
}

fn is_valid_congestion_token(bytes: &[u8]) -> bool {
    !bytes.is_empty()
        && bytes.len() <= MAX_CONGESTION_NAME_LEN
        && bytes
            .iter()
            .all(|&b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.'))
}

#[doc(hidden)]
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct HttpTransportWorkCounters {
    pub tcp_connects: usize,
    pub congestion_attempts: usize,
    pub congestion_applied: usize,
}

static TCP_CONNECTS: AtomicUsize = AtomicUsize::new(0);
static CONGESTION_ATTEMPTS: AtomicUsize = AtomicUsize::new(0);
static CONGESTION_APPLIED: AtomicUsize = AtomicUsize::new(0);

#[doc(hidden)]
pub fn reset_http_transport_work_counters() {
    TCP_CONNECTS.store(0, Ordering::Relaxed);
    CONGESTION_ATTEMPTS.store(0, Ordering::Relaxed);
    CONGESTION_APPLIED.store(0, Ordering::Relaxed);
}

#[doc(hidden)]
pub fn http_transport_work_counters() -> HttpTransportWorkCounters {
    HttpTransportWorkCounters {
        tcp_connects: TCP_CONNECTS.load(Ordering::Relaxed),
        congestion_attempts: CONGESTION_ATTEMPTS.load(Ordering::Relaxed),
        congestion_applied: CONGESTION_APPLIED.load(Ordering::Relaxed),
    }
}

#[doc(hidden)]
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct HttpTransportWork {
    pub tcp_connects: usize,
    pub attempted_algorithms: Vec<String>,
    pub applied_algorithms: Vec<String>,
}

thread_local! {
    static THREAD_TRANSPORT_WORK: RefCell<Option<HttpTransportWork>> = const { RefCell::new(None) };
}

/// Measure TCP connects and congestion-control attempts performed on the
/// current thread during `f`, isolated from concurrent tests in the process.
#[doc(hidden)]
pub fn measure_http_transport_work<T>(f: impl FnOnce() -> T) -> (T, HttpTransportWork) {
    struct Restore(Option<HttpTransportWork>);
    impl Drop for Restore {
        fn drop(&mut self) {
            THREAD_TRANSPORT_WORK.with(|slot| {
                *slot.borrow_mut() = self.0.take();
            });
        }
    }

    let previous =
        THREAD_TRANSPORT_WORK.with(|slot| slot.replace(Some(HttpTransportWork::default())));
    let _restore = Restore(previous);
    let value = f();
    let recorded = THREAD_TRANSPORT_WORK
        .with(|slot| slot.borrow_mut().take())
        .unwrap_or_default();
    (value, recorded)
}

pub(super) fn record_tcp_connect() {
    TCP_CONNECTS.fetch_add(1, Ordering::Relaxed);
    THREAD_TRANSPORT_WORK.with(|slot| {
        if let Some(work) = slot.borrow_mut().as_mut() {
            work.tcp_connects += 1;
        }
    });
}

#[cfg(any(
    target_os = "linux",
    target_os = "android",
    target_os = "freebsd",
    target_os = "fuchsia",
    target_os = "illumos"
))]
fn record_congestion_attempt(algorithm: &str) {
    CONGESTION_ATTEMPTS.fetch_add(1, Ordering::Relaxed);
    THREAD_TRANSPORT_WORK.with(|slot| {
        if let Some(work) = slot.borrow_mut().as_mut() {
            work.attempted_algorithms.push(algorithm.to_owned());
        }
    });
}

#[cfg(any(
    target_os = "linux",
    target_os = "android",
    target_os = "freebsd",
    target_os = "fuchsia",
    target_os = "illumos"
))]
fn record_congestion_applied(algorithm: &str) {
    CONGESTION_APPLIED.fetch_add(1, Ordering::Relaxed);
    THREAD_TRANSPORT_WORK.with(|slot| {
        if let Some(work) = slot.borrow_mut().as_mut() {
            work.applied_algorithms.push(algorithm.to_owned());
        }
    });
}

/// Apply the requested TCP congestion control algorithm to a connected socket
/// on a best-effort basis, returning the accepted algorithm name if one was set.
///
/// Never fails a connection: unsupported algorithms, `EPERM`/`EACCES`, `ENOENT`,
/// `ENOPROTOOPT`, and platforms without per-socket `TCP_CONGESTION` silently
/// leave the socket on its OS default.
pub fn apply_tcp_congestion<'a>(
    stream: &TcpStream,
    policy: &'a HttpCongestionControl,
) -> Option<&'a str> {
    #[cfg(any(
        target_os = "linux",
        target_os = "android",
        target_os = "freebsd",
        target_os = "fuchsia",
        target_os = "illumos"
    ))]
    {
        match policy {
            HttpCongestionControl::OsDefault => None,
            HttpCongestionControl::Auto => {
                for &algorithm in HttpCongestionControl::AUTO_PREFERENCE {
                    record_congestion_attempt(algorithm);
                    if rustix::net::sockopt::set_tcp_congestion(stream, algorithm).is_ok() {
                        record_congestion_applied(algorithm);
                        return Some(algorithm);
                    }
                }
                None
            }
            HttpCongestionControl::Algorithm(name) => {
                if !is_valid_congestion_token(name.as_bytes()) {
                    return None;
                }
                record_congestion_attempt(name.as_str());
                if rustix::net::sockopt::set_tcp_congestion(stream, name.as_str()).is_ok() {
                    record_congestion_applied(name.as_str());
                    return Some(name.as_str());
                }
                None
            }
        }
    }
    #[cfg(not(any(
        target_os = "linux",
        target_os = "android",
        target_os = "freebsd",
        target_os = "fuchsia",
        target_os = "illumos"
    )))]
    {
        // macOS/XNU does not expose a per-socket TCP_CONGESTION option, and
        // Windows manages congestion providers (including BBR2) globally via
        // netsh/Set-NetTCPSetting templates rather than a documented per-socket
        // Winsock API.
        let _ = (stream, policy);
        None
    }
}

/// Query the active TCP congestion control algorithm on a socket where supported.
pub fn current_tcp_congestion(stream: &TcpStream) -> Option<String> {
    #[cfg(any(
        target_os = "linux",
        target_os = "android",
        target_os = "freebsd",
        target_os = "fuchsia",
        target_os = "illumos"
    ))]
    {
        rustix::net::sockopt::tcp_congestion(stream).ok()
    }
    #[cfg(not(any(
        target_os = "linux",
        target_os = "android",
        target_os = "freebsd",
        target_os = "fuchsia",
        target_os = "illumos"
    )))]
    {
        let _ = stream;
        None
    }
}

pub(super) enum Connection<'a> {
    Http(Http<'a>),
    Ssh(Ssh<'a>),
    Daemon(super::daemon::Daemon<'a>),
}

pub(super) fn http_uri(url: &[u8]) -> Result<Uri, Error> {
    parse_http_uri(url, false)
}

fn parse_http_uri(url: &[u8], allow_root: bool) -> Result<Uri, Error> {
    let text = std::str::from_utf8(url).map_err(|_| Refusal::InvalidUrl)?;
    let uri: Uri = text.parse().map_err(|_| Refusal::InvalidUrl)?;
    let authority = uri.authority().ok_or(Refusal::InvalidUrl)?;
    let path = uri.path();
    if uri.query().is_some()
        || text.contains(['#', '\\'])
        || authority.host().is_empty()
        || !path.starts_with('/')
        || (!allow_root && path == "/")
        || authority.port().is_some_and(|port| port.as_u16() == 0)
    {
        return Err(Refusal::InvalidUrl.into());
    }
    let explicit_http_port = authority.as_str().ends_with(':')
        || authority
            .as_str()
            .rsplit_once(':')
            .is_some_and(|(_, port)| !port.ends_with(']') && port.parse::<u16>().is_err());
    if authority.as_str().contains('@') || explicit_http_port {
        return Err(Refusal::InvalidUrl.into());
    }
    Ok(uri)
}

pub(super) fn is_extra_header(entry: &crate::store::config::Entry) -> bool {
    entry.section.as_ref() == b"http" && entry.name == b"extraheader"
}

pub(super) fn is_http_version(entry: &crate::store::config::Entry) -> bool {
    entry.section.as_ref() == b"http" && entry.name == b"version"
}

/// Resolve `http.version` and `http.<url>.version` with longest-prefix URL matching.
/// Matches Git's case-sensitive `HTTP/2` / `HTTP/1.1` values; unknown values fall back to Auto.
pub(super) fn resolve_http_version<'a>(
    uri: &Uri,
    entries: impl Iterator<Item = &'a crate::store::config::Entry>,
) -> HttpVersion {
    let mut best_rank = 0usize;
    let mut selected: Option<&[u8]> = None;
    for entry in entries {
        if !is_http_version(entry) {
            continue;
        }
        let rank = if let Some(scope) = &entry.subsection {
            let Some(rank) = header_scope(uri, scope) else {
                continue;
            };
            rank
        } else {
            0
        };
        if rank >= best_rank {
            best_rank = rank;
            selected = entry.value.as_deref();
        }
    }
    selected
        .and_then(HttpVersion::parse)
        .unwrap_or(HttpVersion::Auto)
}

fn header_scope(uri: &Uri, scope: &[u8]) -> Option<usize> {
    let prefix = parse_http_uri(scope, true).ok()?;
    let default_port = if uri.scheme_str() == Some("https") {
        443
    } else {
        80
    };
    if prefix.scheme() != uri.scheme()
        || !prefix.host()?.eq_ignore_ascii_case(uri.host()?)
        || prefix.port_u16().unwrap_or(default_port) != uri.port_u16().unwrap_or(default_port)
    {
        return None;
    }
    let path = prefix.path().trim_end_matches('/');
    let rest = uri.path().strip_prefix(path)?;
    (rest.is_empty() || rest.starts_with('/')).then_some(path.len() + 1)
}

/// Apply global values and the most specific matching URL section in
/// config order. Resolve resets before interpreting any header value.
fn extra_headers(
    uri: &Uri,
    settings: &[crate::store::config_stack::Setting],
) -> Result<header::HeaderMap, Error> {
    let mut matches = Vec::new();
    let mut longest = 0;
    for setting in settings {
        let entry = &setting.entry;
        if !is_extra_header(entry) {
            continue;
        }
        let rank = if let Some(scope) = &entry.subsection {
            let Some(rank) = header_scope(uri, scope) else {
                continue;
            };
            rank
        } else {
            0
        };
        longest = longest.max(rank);
        matches.push((rank, entry));
    }
    matches.retain(|(rank, _)| *rank == 0 || *rank == longest);
    let first = matches
        .iter()
        .rposition(|(_, entry)| entry.value.as_deref() == Some(b""))
        .map_or(0, |reset| reset + 1);
    let mut headers = header::HeaderMap::new();
    let mut bytes = 0usize;
    for (_, entry) in &matches[first..] {
        let invalid = Error::Protocol("invalid http.extraHeader");
        let raw = entry
            .value
            .as_deref()
            .ok_or(Error::Protocol("missing http.extraHeader value"))?;
        bytes += raw.len();
        if bytes > 64 * 1024 || headers.len() >= 128 || raw.contains(&b'\r') || raw.contains(&b'\n')
        {
            return Err(invalid);
        }
        let Some(split) = raw.iter().position(|&b| b == b':') else {
            return Err(invalid);
        };
        let name = header::HeaderName::from_bytes(&raw[..split])
            .map_err(|_| Error::Protocol("invalid extra header name"))?;
        if matches!(
            name.as_str(),
            "host"
                | "content-length"
                | "content-type"
                | "transfer-encoding"
                | "connection"
                | "upgrade"
                | "te"
                | "trailer"
                | "proxy-authorization"
                | "proxy-connection"
                | "git-protocol"
                | "expect"
        ) {
            return Err(Error::Protocol("reserved transport header"));
        }
        let mut value = header::HeaderValue::from_bytes(raw[split + 1..].trim_ascii())
            .map_err(|_| Error::Protocol("invalid extra header value"))?;
        value.set_sensitive(true);
        headers.append(name, value);
    }
    if !headers.is_empty() {
        if uri.scheme_str() != Some("https") {
            return Err(Error::Protocol("extra headers require HTTPS"));
        }
        // Never authorize a path that can escape its configured prefix.
        if uri.path().split('/').any(|s| matches!(s, "." | ".."))
            || uri.path().to_ascii_lowercase().contains("%2e")
        {
            return Err(Refusal::InvalidUrl.into());
        }
    }
    Ok(headers)
}

impl<'a> Connection<'a> {
    #[cfg(test)]
    pub(super) fn new(
        url: &[u8],
        executable: Option<Vec<u8>>,
        options: &'a Options,
        repo: Option<&Repository>,
    ) -> Result<Self, Error> {
        Self::new_with_congestion(url, executable, options, repo, None)
    }

    pub(super) fn new_with_congestion(
        url: &[u8],
        executable: Option<Vec<u8>>,
        options: &'a Options,
        repo: Option<&Repository>,
        congestion_override: Option<&HttpCongestionControl>,
    ) -> Result<Self, Error> {
        options.cancellation.check()?;
        if super::ssh::is_ssh(url) {
            return Ok(Self::Ssh(Ssh::new(url, executable, options, repo)?));
        }
        let mode = scheme(url)?;
        if mode == Scheme::Git {
            let mut daemon = super::daemon::Daemon::new(url, options)?;
            daemon.protocol = super::protocol_parameter(repo, options)?;
            return Ok(Self::Daemon(daemon));
        }
        match mode {
            Scheme::Http | Scheme::Https => {
                let uri = http_uri(url)?;
                let config = super::config_stack(repo, options)?;
                let congestion = match congestion_override {
                    Some(policy) => policy.clone(),
                    None => super::http_congestion_control(repo, options, config.as_deref())?,
                };
                let mut http = Http::new(uri.clone(), options, mode, congestion)?;
                http.protocol = super::protocol_parameter_from_stack(repo, config.as_deref())?;
                let config = config.unwrap_or_default();
                if config
                    .iter()
                    .any(|s| is_extra_header(&s.entry) && !s.protected())
                    && let Some(repo) = repo
                    && !repo.execution_trusted(&crate::store::config_stack::safe_directories(
                        &config,
                    )?)?
                {
                    return Err(Refusal::UntrustedRepository.into());
                }
                http.extra = extra_headers(&uri, &config)?;
                http.http_version = if !config.is_empty() {
                    resolve_http_version(&uri, config.iter().map(|s| &s.entry))
                } else if let Some(repo) = repo {
                    resolve_http_version(&uri, super::configuration(repo))
                } else {
                    HttpVersion::Auto
                };
                if options.credential_runner.is_some()
                    && options.http_credential.is_none()
                    && !http.extra.contains_key(header::AUTHORIZATION)
                    && super::credential::configured(&config)
                {
                    if let Some(repo) = repo
                        && !repo.execution_trusted(
                            &crate::store::config_stack::safe_directories(&config)?,
                        )?
                    {
                        return Err(Refusal::UntrustedRepository.into());
                    }
                    http.helper = super::credential::Exchange::new(&uri, &config)?;
                }
                http.version_settings = config
                    .iter()
                    .filter(|s| is_http_version(&s.entry))
                    .map(|s| s.entry.clone())
                    .collect();
                if http.version_settings.is_empty()
                    && let Some(repo) = repo
                {
                    http.version_settings = super::configuration(repo)
                        .filter(|e| is_http_version(e))
                        .cloned()
                        .collect();
                }
                http.extra_settings = config
                    .into_iter()
                    .filter(|s| is_extra_header(&s.entry))
                    .collect();
                Ok(Self::Http(http))
            }
            Scheme::Ssh | Scheme::Git => Err(Refusal::InvalidUrl.into()),
        }
    }

    pub(super) fn server_options(&self) -> &'a [Vec<u8>] {
        match self {
            Self::Http(http) => &http.options.server_options,
            Self::Ssh(ssh) => &ssh.options.server_options,
            Self::Daemon(daemon) => &daemon.options.server_options,
        }
    }

    /// Close an idle session and report its status.
    pub(super) fn close(&mut self) -> Result<(), Error> {
        match self {
            Self::Ssh(ssh) => {
                ssh.disconnect();
                ssh.idle.take().map_or(Ok(()), super::wire::Idle::finish)
            }
            Self::Http(_) | Self::Daemon(_) => Ok(()),
        }
    }

    pub(super) fn cancel(&self) -> &'a Cancellation {
        match self {
            Self::Http(http) => &http.options.cancellation,
            Self::Ssh(ssh) => &ssh.options.cancellation,
            Self::Daemon(daemon) => &daemon.options.cancellation,
        }
    }
}

pub(super) struct Http<'a> {
    agent: HttpAgent,
    base: String,
    options: &'a Options,
    authorization: Option<header::HeaderValue>,
    extra: header::HeaderMap,
    extra_settings: Vec<crate::store::config_stack::Setting>,
    version_settings: Vec<crate::store::config::Entry>,
    http_version: HttpVersion,
    helper: Option<super::credential::Exchange>,
    tried_helper: bool,
    pending_helper: bool,
    protocol: Option<&'static str>,
}

impl<'a> Http<'a> {
    fn new(
        uri: Uri,
        options: &'a Options,
        mode: Scheme,
        congestion: HttpCongestionControl,
    ) -> Result<Self, Error> {
        let authorization = options
            .http_credential
            .as_ref()
            .map(|auth| {
                if mode != Scheme::Https {
                    return Err(Error::Protocol("HTTP credentials require HTTPS"));
                }
                let authority = uri.authority().ok_or(Refusal::InvalidUrl)?;
                let origin = format!("https://{authority}");
                if options.http_credential_origin.as_deref() != Some(origin.as_str()) {
                    return Err(Error::Protocol(
                        "HTTP credentials require a matching explicit HTTPS origin",
                    ));
                }
                let value = match auth {
                    HttpCredential::Bearer(token) => format!("Bearer {token}"),
                    HttpCredential::Basic { username, password } => {
                        if username.contains(':') {
                            return Err(Error::Protocol("invalid Basic username"));
                        }
                        format!(
                            "Basic {}",
                            STANDARD.encode(format!("{username}:{password}"))
                        )
                    }
                };
                let mut value = header::HeaderValue::from_str(&value)
                    .map_err(|_| Error::Protocol("invalid HTTP authorization"))?;
                value.set_sensitive(true);
                Ok(value)
            })
            .transpose()?;
        let agent = HttpAgent::new(options, mode, congestion);
        Ok(Self {
            agent,
            base: uri.to_string().trim_end_matches('/').to_owned(),
            options,
            authorization,
            extra: header::HeaderMap::new(),
            extra_settings: Vec::new(),
            version_settings: Vec::new(),
            http_version: HttpVersion::Auto,
            helper: None,
            tried_helper: false,
            pending_helper: false,
            protocol: Some("version=2"),
        })
    }

    pub(super) fn redirect(
        &mut self,
        url: &str,
        location: &str,
        advertisement: &str,
        post: bool,
    ) -> Result<String, Error> {
        let current: Uri = url.parse().map_err(|_| Refusal::InvalidUrl)?;
        let target = if location.starts_with('/') && !location.starts_with("//") {
            format!(
                "{}://{}{location}",
                current.scheme_str().ok_or(Refusal::InvalidUrl)?,
                current.authority().ok_or(Refusal::InvalidUrl)?
            )
        } else {
            location.to_owned()
        };
        scheme(target.as_bytes())?;
        let parsed: Uri = target.parse().map_err(|_| Refusal::InvalidUrl)?;
        if post
            || target.contains(['#', '\\'])
            || parsed.scheme() != current.scheme()
            || parsed.authority() != current.authority()
        {
            return Err(Error::Protocol(
                "redirect must preserve origin and use discovery",
            ));
        }
        let base = target
            .strip_suffix(advertisement)
            .ok_or(Error::Protocol(
                "redirect changed Smart Git discovery route",
            ))?
            .to_owned();
        let base_uri = http_uri(base.as_bytes())?;
        let extra = extra_headers(&base_uri, &self.extra_settings)?;
        self.http_version = resolve_http_version(&base_uri, self.version_settings.iter());
        self.extra = extra;
        self.base = base;
        Ok(target)
    }

    pub(super) fn request(
        &mut self,
        service: Service,
        request: Option<Vec<u8>>,
    ) -> Result<impl Read + use<>, Error> {
        let service_name = service.name();
        let advertisement = format!("/info/refs?service={service_name}");
        let is_post = request.is_some();
        let body = request.map(Arc::new);
        let idempotent = !is_post || matches!(service, Service::Upload);
        let path = if is_post {
            format!("/{service_name}")
        } else {
            advertisement.clone()
        };
        let mut url = format!("{}{path}", self.base);
        let content = if is_post { "result" } else { "advertisement" };
        let mut redirects = 0;
        loop {
            self.options.cancellation.check()?;
            let mut headers = self.extra.clone();
            if let Some(auth) = &self.authorization {
                headers.insert(header::AUTHORIZATION, auth.clone());
            }
            if let Some(version) = self.protocol
                && (matches!(service, Service::Upload) || version == "version=1")
            {
                headers.insert("git-protocol", header::HeaderValue::from_static(version));
            }
            let method = if is_post {
                let mime =
                    header::HeaderValue::from_str(&format!("application/x-{service_name}-request"))
                        .map_err(|_| Error::Protocol("invalid Smart Git Content-Type"))?;
                headers.insert(header::CONTENT_TYPE, mime);
                "POST"
            } else {
                "GET"
            };
            let response = self.agent.send(
                method,
                &url,
                &headers,
                body.clone(),
                idempotent,
                self.http_version,
                &self.options.cancellation,
            )?;
            let status = response.status;
            if status == 401
                && let (Some(exchange), Some(runner)) =
                    (&mut self.helper, self.options.credential_runner.as_deref())
            {
                use super::CredentialOperation;
                if self.tried_helper {
                    if self.authorization.take().is_some() {
                        exchange.notify(runner, CredentialOperation::Erase)?;
                        self.pending_helper = false;
                    }
                } else {
                    self.tried_helper = true;
                    if let Some(HttpCredential::Basic { username, password }) =
                        exchange.get(runner)?
                    {
                        if username.contains(':') {
                            return Err(Error::Protocol("invalid Basic username"));
                        }
                        self.authorization = Some(
                            header::HeaderValue::from_str(&format!(
                                "Basic {}",
                                STANDARD.encode(format!("{username}:{password}"))
                            ))
                            .map_err(|_| Error::Protocol("invalid credential authorization"))?,
                        );
                        self.pending_helper = true;
                        continue;
                    }
                }
            }
            if matches!(status, 301 | 302 | 307 | 308) {
                if redirects == 4 {
                    return Err(Error::Protocol("too many Smart Git redirects"));
                }
                redirects += 1;
                let location = response
                    .headers
                    .get(header::LOCATION)
                    .and_then(|v| v.to_str().ok())
                    .ok_or(Error::Protocol("invalid redirect Location"))?;
                url = self.redirect(&url, location, &advertisement, is_post)?;
                continue;
            }
            if status != 200 {
                return Err(Error::HttpStatus(status));
            }
            let expected = format!("application/x-{service_name}-{content}");
            if response
                .headers
                .get(header::CONTENT_TYPE)
                .and_then(|v| v.to_str().ok())
                .and_then(|v| v.split(';').next())
                .map(str::trim)
                != Some(expected.as_str())
            {
                return Err(Error::Protocol("unexpected Smart Git Content-Type"));
            }
            if self.pending_helper
                && let (Some(exchange), Some(runner)) =
                    (&self.helper, self.options.credential_runner.as_deref())
            {
                exchange.notify(runner, super::CredentialOperation::Store)?;
                self.pending_helper = false;
            }
            return Ok(response.body);
        }
    }
}

pub(super) struct HttpResponse {
    pub(super) status: u16,
    pub(super) headers: header::HeaderMap,
    pub(super) body: HttpBody,
}

pub(super) enum HttpBody {
    Ureq(Box<dyn Read + Send + 'static>),
    H2(h2::conn::H2BodyReader),
}

impl Read for HttpBody {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        match self {
            Self::Ureq(reader) => reader.read(buf),
            Self::H2(reader) => reader.read(buf),
        }
    }
}

pub(super) struct SpecificHttps {
    roots_der: Option<Vec<Vec<u8>>>,
    congestion: HttpCongestionControl,
    tls: OnceLock<Result<TlsConfigs, rustls::Error>>,
    h2: H2Pool,
}

pub(super) enum HttpAgent {
    PlatformAuto,
    PlatformOsDefault,
    Specific {
        agent: ureq::Agent,
        https: Option<Arc<SpecificHttps>>,
    },
}

static PLATFORM_AGENT: OnceLock<ureq::Agent> = OnceLock::new();
static PLATFORM_OS_DEFAULT_AGENT: OnceLock<ureq::Agent> = OnceLock::new();
static PLATFORM_H2_POOL_AUTO: OnceLock<H2Pool> = OnceLock::new();
static PLATFORM_H2_POOL_OS_DEFAULT: OnceLock<H2Pool> = OnceLock::new();

fn platform_tls() -> Result<&'static TlsConfigs, rustls::Error> {
    h2::platform_tls(|| {
        TLS_INITS.fetch_add(1, Ordering::Relaxed);
        #[cfg(test)]
        {
            PLATFORM_CONFIG_BUILDS.fetch_add(1, Ordering::Relaxed);
            PLATFORM_TLS_INITS.fetch_add(1, Ordering::Relaxed);
        }
    })
}

impl HttpAgent {
    pub(super) fn new(options: &Options, mode: Scheme, congestion: HttpCongestionControl) -> Self {
        let effective = effective_congestion(congestion);
        if mode == Scheme::Http {
            HttpAgent::Specific {
                agent: plain_http_agent(effective),
                https: None,
            }
        } else if options.https_roots.is_empty() {
            match effective {
                HttpCongestionControl::Auto => HttpAgent::PlatformAuto,
                HttpCongestionControl::OsDefault => HttpAgent::PlatformOsDefault,
                HttpCongestionControl::Algorithm(_) => {
                    let https = Arc::new(SpecificHttps {
                        roots_der: None,
                        congestion: effective.clone(),
                        tls: OnceLock::new(),
                        h2: H2Pool::new(),
                    });
                    HttpAgent::Specific {
                        agent: https_agent_with_shared_tls(
                            RootCerts::PlatformVerifier,
                            TlsSource::Platform,
                            effective,
                        ),
                        https: Some(https),
                    }
                }
            }
        } else {
            let roots: RootCerts = options
                .https_roots
                .iter()
                .map(|der| Certificate::from_der(der).to_owned())
                .into();
            let https = Arc::new(SpecificHttps {
                roots_der: Some(options.https_roots.clone()),
                congestion: effective.clone(),
                tls: OnceLock::new(),
                h2: H2Pool::new(),
            });
            HttpAgent::Specific {
                agent: https_agent_with_shared_tls(
                    roots,
                    TlsSource::Specific(Arc::clone(&https)),
                    effective,
                ),
                https: Some(https),
            }
        }
    }

    pub(super) fn get(&self) -> &ureq::Agent {
        match self {
            Self::PlatformAuto => PLATFORM_AGENT.get_or_init(|| {
                https_agent_with_shared_tls(
                    RootCerts::PlatformVerifier,
                    TlsSource::Platform,
                    HttpCongestionControl::Auto,
                )
            }),
            Self::PlatformOsDefault => PLATFORM_OS_DEFAULT_AGENT.get_or_init(|| {
                https_agent_with_shared_tls(
                    RootCerts::PlatformVerifier,
                    TlsSource::Platform,
                    HttpCongestionControl::OsDefault,
                )
            }),
            Self::Specific { agent, .. } => agent,
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn send(
        &self,
        method: &str,
        url: &str,
        headers: &header::HeaderMap,
        body: Option<Arc<Vec<u8>>>,
        idempotent: bool,
        version: HttpVersion,
        cancel: &Cancellation,
    ) -> Result<HttpResponse, Error> {
        cancel.check()?;
        let global_deadline = std::time::Instant::now() + GLOBAL_TIMEOUT;
        let uri: Uri = url.parse().map_err(|_| Refusal::InvalidUrl)?;
        let is_https = uri.scheme_str() == Some("https");
        if is_https && version != HttpVersion::Http11 {
            let pool_outcome = match self {
                Self::PlatformAuto => {
                    let pool = PLATFORM_H2_POOL_AUTO.get_or_init(H2Pool::new);
                    pool.request(
                        method,
                        &uri,
                        headers,
                        body.clone(),
                        idempotent,
                        USER_AGENT,
                        || platform_tls().map(|c| Arc::clone(&c.h2)),
                        &HttpCongestionControl::Auto,
                        cancel,
                        TIMEOUT,
                        READ_TIMEOUT,
                        global_deadline,
                    )?
                }
                Self::PlatformOsDefault => {
                    let pool = PLATFORM_H2_POOL_OS_DEFAULT.get_or_init(H2Pool::new);
                    pool.request(
                        method,
                        &uri,
                        headers,
                        body.clone(),
                        idempotent,
                        USER_AGENT,
                        || platform_tls().map(|c| Arc::clone(&c.h2)),
                        &HttpCongestionControl::OsDefault,
                        cancel,
                        TIMEOUT,
                        READ_TIMEOUT,
                        global_deadline,
                    )?
                }
                Self::Specific {
                    https: Some(specific),
                    ..
                } => specific.h2.request(
                    method,
                    &uri,
                    headers,
                    body.clone(),
                    idempotent,
                    USER_AGENT,
                    || match &specific.roots_der {
                        None => platform_tls().map(|c| Arc::clone(&c.h2)),
                        Some(roots_der) => specific
                            .tls
                            .get_or_init(|| {
                                TLS_INITS.fetch_add(1, Ordering::Relaxed);
                                h2::custom_tls(roots_der)
                            })
                            .as_ref()
                            .map(|c| Arc::clone(&c.h2))
                            .map_err(Clone::clone),
                    },
                    &specific.congestion,
                    cancel,
                    TIMEOUT,
                    READ_TIMEOUT,
                    global_deadline,
                )?,
                Self::Specific { https: None, .. } => PoolOutcome::FallbackHttp11(None),
            };
            match pool_outcome {
                PoolOutcome::H2(resp) => {
                    return Ok(HttpResponse {
                        status: resp.status,
                        headers: resp.headers,
                        body: HttpBody::H2(resp.body),
                    });
                }
                PoolOutcome::FallbackHttp11(Some(preconnected)) => {
                    let oneshot = preconnected_agent(*preconnected);
                    return send_via_ureq(
                        &oneshot,
                        method,
                        url,
                        headers,
                        body.as_deref().map(Vec::as_slice),
                    );
                }
                PoolOutcome::FallbackHttp11(None) => {}
            }
        }
        send_via_ureq(
            self.get(),
            method,
            url,
            headers,
            body.as_deref().map(Vec::as_slice),
        )
    }
}

fn send_via_ureq(
    agent: &ureq::Agent,
    method: &str,
    url: &str,
    headers: &header::HeaderMap,
    body: Option<&[u8]>,
) -> Result<HttpResponse, Error> {
    let response = match (method, body) {
        ("POST", Some(data)) => {
            let mut req = agent.post(url);
            req.headers_mut()
                .ok_or(Refusal::InvalidUrl)?
                .extend(headers.clone());
            req.send(data)?
        }
        ("HEAD", None) => {
            let mut req = agent.head(url);
            req.headers_mut()
                .ok_or(Refusal::InvalidUrl)?
                .extend(headers.clone());
            req.call()?
        }
        ("GET", None) => {
            let mut req = agent.get(url);
            req.headers_mut()
                .ok_or(Refusal::InvalidUrl)?
                .extend(headers.clone());
            req.call()?
        }
        _ => return Err(Error::Protocol("unsupported HTTP method")),
    };
    let status = response.status().as_u16();
    let resp_headers = response.headers().clone();
    let reader = response.into_body().into_reader();
    Ok(HttpResponse {
        status,
        headers: resp_headers,
        body: HttpBody::Ureq(Box::new(reader)),
    })
}

fn preconnected_agent(stream: StreamOwned<ClientConnection, std::net::TcpStream>) -> ureq::Agent {
    let config = base_ureq_config(RootCerts::new_with_certs(&[]));
    ureq::Agent::with_parts(
        config,
        OneShotTlsConnector {
            stream: Mutex::new(Some(stream)),
        },
        DefaultResolver::default(),
    )
}

#[derive(Debug)]
struct OneShotTlsConnector {
    stream: Mutex<Option<StreamOwned<ClientConnection, std::net::TcpStream>>>,
}

impl Connector<()> for OneShotTlsConnector {
    type Out = PreconnectedTlsTransport;

    fn connect(
        &self,
        _details: &ConnectionDetails<'_>,
        _transport: Option<()>,
    ) -> Result<Option<Self::Out>, ureq::Error> {
        let stream = self
            .stream
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take()
            .ok_or_else(|| ureq::Error::Io(io::Error::other("preconnected TLS stream consumed")))?;
        Ok(Some(PreconnectedTlsTransport::new(stream)))
    }
}

fn plain_http_agent(congestion: HttpCongestionControl) -> ureq::Agent {
    let config = base_ureq_config(RootCerts::new_with_certs(&[]));
    ureq::Agent::with_parts(
        config,
        ().chain(CongestionTcpConnector::new(congestion)),
        DefaultResolver::default(),
    )
}

fn base_ureq_config(roots: RootCerts) -> ureq::config::Config {
    ureq::Agent::config_builder()
        .max_redirects(0)
        // Bundle range workers can each resume an established connection.
        .max_idle_connections_per_host(super::bundle_uri::MAX_CONNECTIONS)
        .http_status_as_error(false)
        .proxy(None)
        .timeout_global(Some(GLOBAL_TIMEOUT))
        // A server may be preparing a large pack without sideband progress.
        .timeout_per_read(Some(READ_TIMEOUT))
        .timeout_per_write(Some(TIMEOUT))
        .timeout_connect(Some(TIMEOUT))
        .timeout_resolve(Some(TIMEOUT))
        .tls_config(TlsConfig::builder().root_certs(roots).build())
        .build()
}

#[derive(Clone)]
enum TlsSource {
    Platform,
    Specific(Arc<SpecificHttps>),
}

impl fmt::Debug for TlsSource {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Platform => f.write_str("Platform"),
            Self::Specific(_) => f.write_str("Specific"),
        }
    }
}

fn https_agent_with_shared_tls(
    roots: RootCerts,
    source: TlsSource,
    congestion: HttpCongestionControl,
) -> ureq::Agent {
    let config = base_ureq_config(roots);
    ureq::Agent::with_parts(
        config,
        SharedH1TlsConnector { source, congestion },
        DefaultResolver::default(),
    )
}

static TLS_INITS: AtomicUsize = AtomicUsize::new(0);

/// Number of lazy TLS connector initializations in this process.
pub fn tls_initializations() -> usize {
    TLS_INITS.load(Ordering::Relaxed)
}

/// TCP connector that applies best-effort client-socket congestion control
/// immediately on connect before any TLS handshake or HTTP bytes are sent.
#[derive(Debug)]
struct CongestionTcpConnector {
    congestion: HttpCongestionControl,
}

impl CongestionTcpConnector {
    fn new(congestion: HttpCongestionControl) -> Self {
        Self { congestion }
    }
}

impl<In: HttpTransport> Connector<In> for CongestionTcpConnector {
    type Out = Either<In, CongestionTcpTransport>;

    fn connect(
        &self,
        details: &ConnectionDetails<'_>,
        chained: Option<In>,
    ) -> Result<Option<Self::Out>, ureq::Error> {
        if chained.is_some() {
            return Ok(chained.map(Either::A));
        }

        let config = details.config;
        let stream = try_connect_tcp(
            &details.addrs,
            details.now,
            details.timeout,
            &*details.current_time,
            config,
            &self.congestion,
        )?;

        let buffers = LazyBuffers::new(config.input_buffer_size(), config.output_buffer_size());
        let transport = CongestionTcpTransport::new(stream, buffers);
        (details.register_shutdown)(transport.shutdown_handle())?;

        Ok(Some(Either::B(transport)))
    }
}

fn instant_duration_since(now: UreqInstant, earlier: UreqInstant) -> UreqDuration {
    match (now, earlier) {
        (UreqInstant::AlreadyHappened, _) | (UreqInstant::Exact(_), UreqInstant::NotHappening) => {
            UreqDuration::Exact(Duration::ZERO)
        }
        (UreqInstant::Exact(v1), UreqInstant::Exact(v2)) => {
            UreqDuration::Exact(v1.saturating_duration_since(v2))
        }
        (UreqInstant::Exact(_), UreqInstant::AlreadyHappened) | (UreqInstant::NotHappening, _) => {
            UreqDuration::NotHappening
        }
    }
}

fn remaining_at(mut timeout: NextTimeout, started: UreqInstant, now: UreqInstant) -> NextTimeout {
    if let UreqDuration::Exact(limit) = timeout.after {
        timeout.after =
            UreqDuration::Exact(limit.saturating_sub(*instant_duration_since(now, started)));
    }
    timeout
}

fn check_timeout(timeout: NextTimeout) -> Result<NextTimeout, ureq::Error> {
    if timeout.after.is_zero() {
        Err(ureq::Error::Timeout(timeout.reason))
    } else {
        Ok(timeout)
    }
}

fn normalize_would_block<T>(result: io::Result<T>) -> io::Result<T> {
    match result {
        Ok(value) => Ok(value),
        Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
            Err(io::Error::new(io::ErrorKind::TimedOut, error))
        }
        Err(error) => Err(error),
    }
}

fn map_timeout_err(error: io::Error, reason: Timeout) -> ureq::Error {
    if error.kind() == io::ErrorKind::TimedOut {
        ureq::Error::Timeout(reason)
    } else {
        ureq::Error::Io(error)
    }
}

fn try_connect_tcp(
    addrs: &ResolvedSocketAddrs,
    start: UreqInstant,
    timeout: NextTimeout,
    current_time: &(dyn Fn() -> UreqInstant + Send + Sync),
    config: &ureq::config::Config,
    congestion: &HttpCongestionControl,
) -> Result<TcpStream, ureq::Error> {
    try_connect_with(addrs, start, timeout, current_time, |addr, per_addr| {
        try_connect_single(addr, per_addr, config, congestion)
    })
}

fn try_connect_with<T>(
    addrs: &ResolvedSocketAddrs,
    start: UreqInstant,
    timeout: NextTimeout,
    current_time: impl Fn() -> UreqInstant,
    mut connect: impl FnMut(SocketAddr, Option<UreqDuration>) -> Result<T, ureq::Error>,
) -> Result<T, ureq::Error> {
    const MIN_PER_ADDRESS_TIMEOUT: UreqDuration = UreqDuration::from_millis(10);

    let num_addrs = addrs.len();
    let total_weight = 2.0 * (1.0 - 0.5_f64.powi(i32::try_from(num_addrs).unwrap_or(i32::MAX)));
    let mut weight = 1.0_f64;
    let mut last_err: Option<ureq::Error> = None;

    let remaining = || check_timeout(remaining_at(timeout, start, current_time()));

    for addr in addrs {
        let left = remaining()?;
        let per_addr = timeout.not_zero().map(|budget| {
            let secs = budget.as_secs_f64() * weight / total_weight;
            let millis = (secs * 1000.0).clamp(0.0, u64::MAX as f64) as u64;
            UreqDuration::from_millis(millis)
                .max(MIN_PER_ADDRESS_TIMEOUT)
                .min(left.after)
        });

        match connect(*addr, per_addr) {
            Ok(stream) => {
                remaining()?;
                return Ok(stream);
            }
            Err(ureq::Error::Io(error)) if is_addr_specific_error(&error) => {
                last_err = Some(ureq::Error::Io(error));
            }
            Err(error @ ureq::Error::Timeout(_)) => {
                last_err = Some(error);
                weight /= 2.0;
            }
            Err(error) => return Err(error),
        }
        remaining()?;
    }

    Err(last_err.unwrap_or_else(|| {
        ureq::Error::Io(io::Error::new(
            io::ErrorKind::ConnectionRefused,
            "Connection refused",
        ))
    }))
}

fn is_addr_specific_error(error: &io::Error) -> bool {
    #[cfg(windows)]
    const WSAEACCES: i32 = 10013;
    #[cfg(windows)]
    if error.raw_os_error() == Some(WSAEACCES) {
        return true;
    }

    matches!(
        error.kind(),
        io::ErrorKind::ConnectionRefused
            | io::ErrorKind::HostUnreachable
            | io::ErrorKind::NetworkUnreachable
            | io::ErrorKind::NetworkDown
            | io::ErrorKind::AddrNotAvailable
    )
}

fn try_connect_single(
    addr: SocketAddr,
    per_addr: Option<UreqDuration>,
    config: &ureq::config::Config,
    congestion: &HttpCongestionControl,
) -> Result<TcpStream, ureq::Error> {
    let maybe_stream = normalize_would_block(if let Some(when) = per_addr {
        TcpStream::connect_timeout(&addr, *when)
    } else {
        TcpStream::connect(addr)
    });

    let stream = match maybe_stream {
        Ok(stream) => stream,
        Err(error) => return Err(map_timeout_err(error, Timeout::Connect)),
    };

    record_tcp_connect();
    if config.no_delay() {
        stream.set_nodelay(true)?;
    }
    let _ = apply_tcp_congestion(&stream, congestion);
    Ok(stream)
}

struct CongestionTcpTransport {
    stream: Arc<TcpStream>,
    buffers: LazyBuffers,
    timeout_write: Option<UreqDuration>,
    timeout_read: Option<UreqDuration>,
}

impl CongestionTcpTransport {
    fn new(stream: TcpStream, buffers: LazyBuffers) -> Self {
        Self {
            stream: Arc::new(stream),
            buffers,
            timeout_write: None,
            timeout_read: None,
        }
    }

    fn shutdown_handle(&self) -> Weak<dyn ShutdownHandle> {
        Arc::downgrade(&self.stream) as Weak<dyn ShutdownHandle>
    }
}

impl fmt::Debug for CongestionTcpTransport {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("CongestionTcpTransport")
            .field("addr", &self.stream.peer_addr().ok())
            .finish()
    }
}

const TOLERATES_REJECTED_TIMEOUT_UPDATE: bool = cfg!(any(
    target_os = "macos",
    target_os = "ios",
    target_os = "tvos",
    target_os = "watchos",
    target_os = "visionos"
));

fn maybe_update_timeout(
    timeout: NextTimeout,
    previous: &mut Option<UreqDuration>,
    stream: &TcpStream,
    set: impl Fn(&TcpStream, Option<Duration>) -> io::Result<()>,
) -> io::Result<()> {
    let maybe_timeout = timeout.not_zero();
    if maybe_timeout != *previous {
        update_timeout(previous, maybe_timeout, || {
            set(stream, maybe_timeout.map(|duration| *duration))
        })?;
    }
    Ok(())
}

fn update_timeout(
    previous: &mut Option<UreqDuration>,
    timeout: Option<UreqDuration>,
    set_timeout: impl FnOnce() -> io::Result<()>,
) -> io::Result<()> {
    match set_timeout() {
        Ok(()) => *previous = timeout,
        Err(error)
            if TOLERATES_REJECTED_TIMEOUT_UPDATE && error.kind() == io::ErrorKind::InvalidInput => {
        }
        Err(error) => return Err(error),
    }
    Ok(())
}

fn read_retrying_interrupts<R: Read>(
    reader: &mut R,
    buf: &mut [u8],
    timeout: Option<Duration>,
    mut elapsed: impl FnMut() -> Duration,
    mut set_timeout: impl FnMut(&mut R, Duration) -> io::Result<()>,
) -> io::Result<usize> {
    loop {
        match reader.read(buf) {
            Err(error) if error.kind() == io::ErrorKind::Interrupted => {
                let Some(timeout) = timeout else {
                    return Err(error);
                };
                let left = timeout.saturating_sub(elapsed());
                if left.is_zero() {
                    return Err(io::ErrorKind::TimedOut.into());
                }
                set_timeout(reader, left)?;
            }
            result => return result,
        }
    }
}

impl HttpTransport for CongestionTcpTransport {
    fn buffers(&mut self) -> &mut dyn Buffers {
        &mut self.buffers
    }

    fn transmit_output(&mut self, amount: usize, timeout: NextTimeout) -> Result<(), ureq::Error> {
        let timeout = check_timeout(timeout.for_write())?;
        maybe_update_timeout(
            timeout,
            &mut self.timeout_write,
            &self.stream,
            TcpStream::set_write_timeout,
        )?;
        let output = &self.buffers.output()[..amount];
        normalize_would_block((&*self.stream).write_all(output))
            .map_err(|error| map_timeout_err(error, timeout.reason))?;
        Ok(())
    }

    fn await_input(&mut self, timeout: NextTimeout) -> Result<bool, ureq::Error> {
        let timeout = check_timeout(timeout.for_read())?;
        maybe_update_timeout(
            timeout,
            &mut self.timeout_read,
            &self.stream,
            TcpStream::set_read_timeout,
        )?;
        let input = self.buffers.input_append_buf();
        let started = Instant::now();
        let mut stream = &*self.stream;
        let result = read_retrying_interrupts(
            &mut stream,
            input,
            timeout.not_zero().map(|duration| *duration),
            || started.elapsed(),
            |stream, left| {
                update_timeout(&mut self.timeout_read, Some(left.into()), || {
                    stream.set_read_timeout(Some(left))
                })
            },
        );
        let amount = normalize_would_block(result)
            .map_err(|error| map_timeout_err(error, timeout.reason))?;
        self.buffers.input_appended(amount);
        Ok(amount > 0)
    }

    fn is_open(&mut self) -> bool {
        probe_tcp_stream(&self.stream).unwrap_or(false)
    }
}

fn probe_tcp_stream(mut stream: &TcpStream) -> io::Result<bool> {
    stream.set_nonblocking(true)?;
    let mut buf = [0u8; 1];
    let open = loop {
        match stream.read(&mut buf) {
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => break true,
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Ok(_) | Err(_) => break false,
        }
    };
    if open {
        stream.set_nonblocking(false)?;
    }
    Ok(open)
}

/// Shared TLS connector for HTTP/1.1 HTTPS fallback that reuses the exact same
/// single `OnceLock` platform/custom `ClientConfig` (with `alpn = ["http/1.1"]`).
#[derive(Debug)]
struct SharedH1TlsConnector {
    source: TlsSource,
    congestion: HttpCongestionControl,
}

impl Connector<()> for SharedH1TlsConnector {
    type Out = PreconnectedTlsTransport;

    fn connect(
        &self,
        details: &ConnectionDetails<'_>,
        _transport: Option<()>,
    ) -> Result<Option<Self::Out>, ureq::Error> {
        if details.request_level {
            return Err(ureq::Error::Tls(
                "platform verification requires agent-level TLS settings",
            ));
        }
        let authority = details
            .uri
            .authority()
            .ok_or(ureq::Error::Tls("missing HTTPS authority"))?;
        let host = authority.host();
        let port = authority.port_u16().unwrap_or(443);
        let cfg = match &self.source {
            TlsSource::Platform => platform_tls()
                .map(|c| Arc::clone(&c.h1))
                .map_err(ureq::Error::Rustls)?,
            TlsSource::Specific(specific) => match &specific.roots_der {
                None => platform_tls()
                    .map(|c| Arc::clone(&c.h1))
                    .map_err(ureq::Error::Rustls)?,
                Some(roots_der) => specific
                    .tls
                    .get_or_init(|| {
                        TLS_INITS.fetch_add(1, Ordering::Relaxed);
                        h2::custom_tls(roots_der)
                    })
                    .as_ref()
                    .map(|c| Arc::clone(&c.h1))
                    .map_err(|err| ureq::Error::Rustls(err.clone()))?,
            },
        };
        let timeout_budget = if details.timeout.after.is_not_happening() {
            TIMEOUT
        } else {
            (*details.timeout.after).min(TIMEOUT)
        };
        if timeout_budget.is_zero() {
            return Err(ureq::Error::Timeout(details.timeout.reason));
        }
        let deadline = std::time::Instant::now() + timeout_budget;
        let dialed = if !details.addrs.is_empty() {
            h2::dial_tls_addrs(host, &details.addrs, cfg, &self.congestion, deadline)?
        } else {
            h2::dial_tls(host, port, cfg, &self.congestion, deadline)?
        };
        match dialed {
            h2::DialedTls::Http11(stream) => Ok(Some(PreconnectedTlsTransport::new(stream))),
            h2::DialedTls::H2(tcp, tls) => Ok(Some(PreconnectedTlsTransport::new(
                StreamOwned::new(tls, tcp),
            ))),
        }
    }
}

#[cfg(test)]
static PLATFORM_CONFIG_BUILDS: std::sync::atomic::AtomicUsize =
    std::sync::atomic::AtomicUsize::new(0);
#[cfg(test)]
static PLATFORM_TLS_INITS: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

#[cfg(test)]
mod tests {
    use std::{
        io,
        net::TcpListener,
        sync::{Barrier, atomic::Ordering, mpsc},
        thread,
    };

    use super::*;

    #[test]
    fn extra_headers_match_origin_and_path_components() -> Result<(), Error> {
        use crate::store::config_stack::{load_entries, pair};
        let uri = http_uri(b"https://EXAMPLE.org/org/repo")?;
        let settings = load_entries(
            vec![
                pair(b"http.extraheader=X-Test: global")?,
                pair(b"http.https://example.org/.extraheader=X-Test: parent")?,
                pair(b"http.https://example.org:443/org/.extraheader=X-Test: org")?,
                pair(b"http.https://example.org/org/re.extraheader=X-Test: partial")?,
                pair(b"http.https://example.org:8443/org/repo.extraheader=X-Test: other port")?,
                pair(b"http.https://example.org.evil/org/repo.extraheader=X-Test: other host")?,
            ],
            None,
            false,
        )?;
        let headers = extra_headers(&uri, &settings)?;
        let values = headers.get_all("x-test").iter().collect::<Vec<_>>();
        assert_eq!(values, ["global", "org"]);
        assert!(values.iter().all(|v| v.is_sensitive()));
        assert!(extra_headers(&http_uri(b"http://example.org/org/repo")?, &settings).is_err());
        let options = Options::default();
        let mut client = Http::new(
            uri.clone(),
            &options,
            Scheme::Https,
            HttpCongestionControl::Auto,
        )?;
        client.extra = headers;
        client.extra_settings = settings;
        let route = "/info/refs?service=git-upload-pack";
        client.redirect(
            &format!("{uri}{route}"),
            &format!("/other/repo{route}"),
            route,
            false,
        )?;
        assert_eq!(
            client.extra.get_all("x-test").iter().collect::<Vec<_>>(),
            ["global", "parent"]
        );
        for value in [
            b"Host: another".as_slice(),
            b"Content-Length: 4",
            b"X-Test: first\r\nOther: second",
            b"invalid",
        ] {
            let settings = load_entries(
                vec![pair(&[b"http.extraHeader=".as_slice(), value].concat())?],
                None,
                false,
            )?;
            assert!(extra_headers(&uri, &settings).is_err());
        }
        Ok(())
    }

    #[test]
    fn http_version_config_scoping_and_parity() -> Result<(), Error> {
        use crate::store::config_stack::{load_entries, pair};
        let uri = http_uri(b"https://example.org/org/repo")?;
        let settings = load_entries(
            vec![
                pair(b"http.version=HTTP/1.1")?,
                pair(b"http.https://example.org/org/.version=HTTP/2")?,
                pair(b"http.https://example.org/other/.version=HTTP/1.1")?,
                pair(b"http.https://example.org:8443/org/repo.version=HTTP/1.1")?,
            ],
            None,
            false,
        )?;
        let entries: Vec<_> = settings.iter().map(|s| &s.entry).collect();
        assert_eq!(
            resolve_http_version(&uri, entries.iter().copied()),
            HttpVersion::Http2
        );
        let other = http_uri(b"https://example.org/other/repo")?;
        assert_eq!(
            resolve_http_version(&other, entries.iter().copied()),
            HttpVersion::Http11
        );
        // Case-sensitive matching (matches black-box git 2.56.1): unknown values fall back to Auto.
        for raw in [
            b"http/2".as_slice(),
            b"HTTP/2.0",
            b"HTTP/1.0",
            b"bogus",
            b"",
        ] {
            let s = load_entries(
                vec![pair(&[b"http.version=".as_slice(), raw].concat())?],
                None,
                false,
            )?;
            assert_eq!(
                resolve_http_version(&uri, s.iter().map(|x| &x.entry)),
                HttpVersion::Auto,
                "raw={raw:?}"
            );
        }
        Ok(())
    }

    fn platform_work() -> (usize, usize) {
        (
            PLATFORM_CONFIG_BUILDS.load(Ordering::Relaxed),
            PLATFORM_TLS_INITS.load(Ordering::Relaxed),
        )
    }

    #[test]
    fn platform_verification_is_lazy_and_has_a_process_wide_budget() -> Result<(), Error> {
        // One test owns the cold process-wide state. The peer only accepts and
        // closes TCP sockets, so results are independent of the host's roots.
        let listener = TcpListener::bind("127.0.0.1:0")?;
        let address = listener.local_addr()?;
        listener.set_nonblocking(true)?;
        let (done, stop) = mpsc::channel::<()>();
        let peer = thread::spawn(move || -> io::Result<usize> {
            let mut accepted = 0;
            loop {
                match listener.accept() {
                    Ok(_) => accepted += 1,
                    Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                        if stop.recv_timeout(Duration::from_millis(1))
                            != Err(mpsc::RecvTimeoutError::Timeout)
                        {
                            return Ok(accepted);
                        }
                    }
                    Err(error) => return Err(error),
                }
            }
        });
        let http_uri: Uri = format!("http://{address}/repo")
            .parse()
            .map_err(|_| Refusal::InvalidUrl)?;
        let https_uri: Uri = format!("https://{address}/repo")
            .parse()
            .map_err(|_| Refusal::InvalidUrl)?;
        let default = Options::default();
        let custom = Options {
            https_roots: vec![vec![1, 2, 3]],
            ..Options::default()
        };
        assert_eq!(platform_work(), (0, 0));
        for (uri, mode, options, expected_roots) in [
            (&http_uri, Scheme::Http, &default, 0),
            (&http_uri, Scheme::Http, &custom, 0),
            (&https_uri, Scheme::Https, &custom, 1),
        ] {
            let mut client = Http::new(uri.clone(), options, mode, HttpCongestionControl::Auto)?;
            let HttpAgent::Specific { agent, .. } = &client.agent else {
                panic!("plaintext and custom-root HTTPS require specific roots");
            };
            let RootCerts::Specific(roots) = agent.config().tls_config().root_certs() else {
                panic!("expected specific roots");
            };
            assert_eq!(roots.len(), expected_roots);
            assert!(matches!(
                client.request(Service::Upload, None),
                Err(Error::Http(_))
            ));
            assert_eq!(platform_work(), (0, 0));
        }

        for _ in 0..100 {
            Http::new(
                https_uri.clone(),
                &default,
                Scheme::Https,
                HttpCongestionControl::Auto,
            )?;
        }
        let cancelled = Options::default();
        let mut client = Http::new(
            https_uri.clone(),
            &cancelled,
            Scheme::Https,
            HttpCongestionControl::Auto,
        )?;
        cancelled.cancellation.cancel();
        assert!(matches!(
            client.request(Service::Upload, None),
            Err(Error::Cancelled)
        ));
        assert_eq!(platform_work(), (0, 0));

        let request = || -> Result<(), Error> {
            let mut client = Http::new(
                https_uri.clone(),
                &default,
                Scheme::Https,
                HttpCongestionControl::Auto,
            )?;
            assert!(matches!(
                client.request(Service::Upload, None),
                Err(Error::Http(_))
            ));
            Ok(())
        };
        let barrier = Barrier::new(10);
        thread::scope(|scope| -> Result<(), Error> {
            let clients: Vec<_> = (0..10)
                .map(|_| {
                    scope.spawn(|| {
                        barrier.wait();
                        request()
                    })
                })
                .collect();
            for client in clients {
                client
                    .join()
                    .map_err(|_| io::Error::other("HTTPS client panicked"))??;
            }
            Ok(())
        })?;
        assert_eq!(platform_work(), (1, 1));
        for _ in 10..100 {
            request()?;
        }
        assert_eq!(platform_work(), (1, 1));
        let bundle = HttpAgent::new(&default, Scheme::Https, HttpCongestionControl::Auto);
        thread::scope(|scope| {
            let jobs: Vec<_> = (0..4)
                .map(|index| {
                    let bundle = &bundle;
                    let url = https_uri.to_string();
                    scope.spawn(move || {
                        assert!(
                            bundle
                                .get()
                                .get(url)
                                .header(header::RANGE, format!("bytes={index}-{index}"))
                                .call()
                                .is_err()
                        );
                    })
                })
                .collect();
            for job in jobs {
                assert!(job.join().is_ok());
            }
        });
        assert_eq!(platform_work(), (1, 1));

        // Opt-out (OsDefault) also reuses a lazy platform verifier process-wide
        // and keeps its connection pool isolated on platforms with per-socket CC,
        // while no-op platforms share the single platform agent directly.
        let auto_agent = HttpAgent::new(&default, Scheme::Https, HttpCongestionControl::Auto);
        let opt_out_agent =
            HttpAgent::new(&default, Scheme::Https, HttpCongestionControl::OsDefault);
        if SUPPORTS_PER_SOCKET_CONGESTION {
            assert!(!std::ptr::eq(auto_agent.get(), opt_out_agent.get()));
        } else {
            assert!(std::ptr::eq(auto_agent.get(), opt_out_agent.get()));
        }
        let opt_out_request = || -> Result<(), Error> {
            let mut client = Http::new(
                https_uri.clone(),
                &default,
                Scheme::Https,
                HttpCongestionControl::OsDefault,
            )?;
            assert!(matches!(
                client.request(Service::Upload, None),
                Err(Error::Http(_))
            ));
            Ok(())
        };
        let opt_out_barrier = Barrier::new(5);
        thread::scope(|scope| -> Result<(), Error> {
            let clients: Vec<_> = (0..5)
                .map(|_| {
                    scope.spawn(|| {
                        opt_out_barrier.wait();
                        opt_out_request()
                    })
                })
                .collect();
            for client in clients {
                client
                    .join()
                    .map_err(|_| io::Error::other("HTTPS opt-out client panicked"))??;
            }
            Ok(())
        })?;
        for _ in 0..10 {
            opt_out_request()?;
        }
        // Both Auto and OsDefault share the single lazy platform TLS verifier
        // process-wide even when their connection pools stay isolated on Linux.
        assert_eq!(platform_work(), (1, 1));

        drop(done);
        assert_eq!(
            peer.join()
                .map_err(|_| io::Error::other("loopback peer panicked"))??,
            122
        );
        Ok(())
    }

    #[test]
    fn congestion_control_config_parsing_covers_auto_off_explicit_and_invalid() -> Result<(), Error>
    {
        for raw in [
            b"".as_slice(),
            b"   ",
            b"auto",
            b"AUTO",
            b" Auto ",
            b"true",
            b"YES",
            b"on",
            b"1",
        ] {
            assert_eq!(
                HttpCongestionControl::parse(raw)?,
                HttpCongestionControl::Auto,
                "expected Auto for {raw:?}"
            );
        }
        for raw in [
            b"default".as_slice(),
            b"DEFAULT",
            b"off",
            b"Off",
            b"none",
            b"NONE",
            b"false",
            b"no",
            b"0",
            b"  default\t",
        ] {
            assert_eq!(
                HttpCongestionControl::parse(raw)?,
                HttpCongestionControl::OsDefault,
                "expected OsDefault for {raw:?}"
            );
        }
        for (raw, expected) in [
            (b"bbr".as_slice(), "bbr"),
            (b"BBR2", "bbr2"),
            (b"bbr3", "bbr3"),
            (b"Cubic", "cubic"),
            (b"reno", "reno"),
            (b"tcp_bbr-v2.1", "tcp_bbr-v2.1"),
            (b"nonexistent_cc", "nonexistent_cc"),
        ] {
            assert_eq!(
                HttpCongestionControl::parse(raw)?,
                HttpCongestionControl::Algorithm(expected.to_owned()),
                "expected Algorithm({expected}) for {raw:?}"
            );
        }
        let overlong = vec![b'a'; MAX_CONGESTION_NAME_LEN + 1];
        for bad in [
            b"bbr\0cubic".as_slice(),
            b"bbr cubic",
            b"bbr\n",
            b"bbr/2",
            b"\xff\xfe",
            overlong.as_slice(),
        ] {
            assert!(
                matches!(
                    HttpCongestionControl::parse(bad),
                    Err(Error::Protocol("invalid rgit.httpCongestionControl"))
                ),
                "expected Protocol error for {bad:?}"
            );
        }
        let valueless = crate::store::config::Entry {
            section: b"rgit".as_slice().into(),
            subsection: None,
            name: b"httpcongestioncontrol".to_vec(),
            value: None,
        };
        assert_eq!(
            HttpCongestionControl::parse_entry(&valueless)?,
            HttpCongestionControl::Auto
        );
        Ok(())
    }

    #[test]
    fn apply_tcp_congestion_selects_and_falls_back_silently() -> io::Result<()> {
        let listener = TcpListener::bind("127.0.0.1:0")?;
        let addr = listener.local_addr()?;
        let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let stop_accept = Arc::clone(&stop);
        listener.set_nonblocking(true)?;
        let accept = thread::spawn(move || -> io::Result<Vec<TcpStream>> {
            let mut accepted = Vec::new();
            loop {
                match listener.accept() {
                    Ok((stream, _)) => accepted.push(stream),
                    Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                        if stop_accept.load(Ordering::Acquire) {
                            break;
                        }
                        thread::sleep(Duration::from_millis(1));
                    }
                    Err(error) => return Err(error),
                }
            }
            Ok(accepted)
        });

        // Probe actual kernel/socket capability under this process's permissions
        // on a dedicated control socket rather than relying on /proc sysctl files.
        #[cfg(target_os = "linux")]
        let probe_socket_supports = |name: &str| -> io::Result<bool> {
            let probe = TcpStream::connect(addr)?;
            Ok(rustix::net::sockopt::set_tcp_congestion(&probe, name).is_ok())
        };

        // 1. OsDefault leaves the socket untouched.
        let s_default = TcpStream::connect(addr)?;
        let baseline = current_tcp_congestion(&s_default);
        assert_eq!(
            apply_tcp_congestion(&s_default, &HttpCongestionControl::OsDefault),
            None
        );
        assert_eq!(current_tcp_congestion(&s_default), baseline);

        // 2. Auto selects first socket-supported algorithm from ["bbr3", "bbr2", "bbr"],
        // or silently stays on OS default when none is accepted by this process.
        let s_auto = TcpStream::connect(addr)?;
        let applied_auto = apply_tcp_congestion(&s_auto, &HttpCongestionControl::Auto);
        #[cfg(target_os = "linux")]
        {
            let mut expected = None;
            for cand in ["bbr3", "bbr2", "bbr"] {
                if probe_socket_supports(cand)? {
                    expected = Some(cand);
                    break;
                }
            }
            assert_eq!(applied_auto, expected);
            if let Some(expected_algo) = expected {
                assert_eq!(
                    current_tcp_congestion(&s_auto).as_deref(),
                    Some(expected_algo)
                );
            } else {
                assert_eq!(current_tcp_congestion(&s_auto), baseline);
            }
        }
        #[cfg(not(target_os = "linux"))]
        {
            let _ = applied_auto;
        }

        // 3. Explicit unknown algorithm silently falls back to OS default.
        let s_unknown = TcpStream::connect(addr)?;
        let unknown = HttpCongestionControl::Algorithm("rgit_no_such_cc".to_owned());
        assert_eq!(apply_tcp_congestion(&s_unknown, &unknown), None);
        assert_eq!(current_tcp_congestion(&s_unknown), baseline);

        // 4. Explicit algorithm verified against actual socket capability oracle.
        let s_explicit = TcpStream::connect(addr)?;
        #[cfg(target_os = "linux")]
        {
            let mut candidates = vec!["cubic".to_owned(), "reno".to_owned(), "bbr".to_owned()];
            if let Some(base) = baseline.clone()
                && !candidates.contains(&base)
            {
                candidates.push(base);
            }
            let mut supported_target = None;
            for cand in &candidates {
                if probe_socket_supports(cand)? {
                    supported_target = Some(cand.clone());
                    break;
                }
            }
            if let Some(target) = supported_target {
                let explicit = HttpCongestionControl::Algorithm(target.clone());
                assert_eq!(
                    apply_tcp_congestion(&s_explicit, &explicit),
                    Some(target.as_str())
                );
                assert_eq!(
                    current_tcp_congestion(&s_explicit).as_deref(),
                    Some(target.as_str())
                );
            } else {
                let explicit = HttpCongestionControl::Algorithm("cubic".to_owned());
                assert_eq!(apply_tcp_congestion(&s_explicit, &explicit), None);
                assert_eq!(current_tcp_congestion(&s_explicit), baseline);
            }
        }
        #[cfg(not(target_os = "linux"))]
        {
            let explicit = HttpCongestionControl::Algorithm("cubic".to_owned());
            let _ = apply_tcp_congestion(&s_explicit, &explicit);
        }

        // 5. Direct Rust API guards against invalid / NUL / overlong algorithm names without panicking.
        let s_guard = TcpStream::connect(addr)?;
        for invalid in [
            String::new(),
            "bbr\0bad".to_owned(),
            "a".repeat(MAX_CONGESTION_NAME_LEN + 10),
        ] {
            let policy = HttpCongestionControl::Algorithm(invalid);
            assert_eq!(apply_tcp_congestion(&s_guard, &policy), None);
        }
        assert_eq!(current_tcp_congestion(&s_guard), baseline);

        drop((s_default, s_auto, s_unknown, s_explicit, s_guard));
        stop.store(true, Ordering::Release);
        let _ = TcpStream::connect(addr);
        let accepted = accept
            .join()
            .map_err(|_| io::Error::other("accept thread panicked"))??;
        assert!(accepted.len() >= 5);
        Ok(())
    }

    #[test]
    fn try_connect_with_respects_deadlines_and_addr_specific_fallbacks() {
        use std::sync::atomic::AtomicU64;

        let mut addrs = ResolvedSocketAddrs::from_fn(|_| SocketAddr::from(([127, 0, 0, 1], 0)));
        addrs.push(SocketAddr::from(([127, 0, 0, 1], 10001)));
        addrs.push(SocketAddr::from(([127, 0, 0, 1], 10002)));
        addrs.push(SocketAddr::from(([127, 0, 0, 1], 10003)));

        let start = UreqInstant::now();
        let elapsed = Arc::new(AtomicU64::new(0));
        let clock = Arc::clone(&elapsed);
        let mut attempts = 0usize;
        let result = try_connect_with(
            &addrs,
            start,
            NextTimeout {
                after: UreqDuration::from_millis(200),
                reason: Timeout::Connect,
                ..NextTimeout::default()
            },
            move || start + UreqDuration::from_millis(clock.load(Ordering::SeqCst)),
            |addr, budget| {
                attempts += 1;
                assert!(budget.is_some());
                match attempts {
                    1 => {
                        assert_eq!(addr.port(), 10001);
                        Err(ureq::Error::Io(io::Error::from(
                            io::ErrorKind::NetworkUnreachable,
                        )))
                    }
                    2 => {
                        assert_eq!(addr.port(), 10002);
                        elapsed.fetch_add(50, Ordering::SeqCst);
                        Err(ureq::Error::Timeout(Timeout::Connect))
                    }
                    _ => {
                        assert_eq!(addr.port(), 10003);
                        Ok(addr.port())
                    }
                }
            },
        );
        assert!(matches!(result, Ok(10003)));
        assert_eq!(attempts, 3);

        // Non-address-specific errors abort immediately without trying further addrs.
        let mut bail_attempts = 0usize;
        let bail: Result<(), ureq::Error> = try_connect_with(
            &addrs,
            start,
            NextTimeout {
                after: UreqDuration::from_secs(5),
                reason: Timeout::Global,
                ..NextTimeout::default()
            },
            || start,
            |_, _| {
                bail_attempts += 1;
                Err(ureq::Error::Io(io::Error::from(
                    io::ErrorKind::PermissionDenied,
                )))
            },
        );
        assert_eq!(bail_attempts, 1);
        assert!(matches!(
            bail,
            Err(ureq::Error::Io(error)) if error.kind() == io::ErrorKind::PermissionDenied
        ));

        // Expired overall timeout stops before any attempt.
        let mut expired_attempts = 0usize;
        let expired: Result<(), ureq::Error> = try_connect_with(
            &addrs,
            start,
            NextTimeout {
                after: UreqDuration::from_millis(100),
                reason: Timeout::Global,
                ..NextTimeout::default()
            },
            || start + UreqDuration::from_millis(150),
            |_, _| {
                expired_attempts += 1;
                Ok(())
            },
        );
        assert_eq!(expired_attempts, 0);
        assert!(matches!(
            expired,
            Err(ureq::Error::Timeout(Timeout::Global))
        ));
    }

    #[test]
    fn read_retrying_interrupts_retries_eintr_with_shrinking_budget() {
        struct ScriptedRead(std::vec::IntoIter<io::Result<usize>>);
        impl Read for ScriptedRead {
            fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
                match self.0.next() {
                    Some(Ok(n)) => {
                        buf[..n].fill(b'x');
                        Ok(n)
                    }
                    Some(Err(err)) => Err(err),
                    None => Ok(0),
                }
            }
        }

        let mut reader = ScriptedRead(
            vec![
                Err(io::ErrorKind::Interrupted.into()),
                Err(io::ErrorKind::Interrupted.into()),
                Ok(5),
            ]
            .into_iter(),
        );
        let mut elapsed = vec![Duration::from_secs(2), Duration::from_secs(6)].into_iter();
        let mut timeouts = Vec::new();
        let mut buf = [0u8; 16];
        let count = read_retrying_interrupts(
            &mut reader,
            &mut buf,
            Some(Duration::from_secs(10)),
            || elapsed.next().unwrap_or(Duration::from_secs(10)),
            |_, left| {
                timeouts.push(left);
                Ok(())
            },
        );
        assert!(matches!(count, Ok(5)));
        assert_eq!(
            timeouts,
            vec![Duration::from_secs(8), Duration::from_secs(4)]
        );

        // Exhausted timeout during EINTR returns TimedOut.
        let mut reader2 =
            ScriptedRead(vec![Err(io::ErrorKind::Interrupted.into()), Ok(1)].into_iter());
        let timed_out = read_retrying_interrupts(
            &mut reader2,
            &mut buf,
            Some(Duration::from_secs(2)),
            || Duration::from_secs(2),
            |_, _| Ok(()),
        );
        assert!(matches!(
            timed_out,
            Err(error) if error.kind() == io::ErrorKind::TimedOut
        ));
    }
}
