use std::{
    io::{self, Cursor, Read},
    sync::{
        Arc, OnceLock,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};

use base64::{Engine, engine::general_purpose::STANDARD};
use rgit_kernel::transport::{Refusal, Scheme, scheme};
#[cfg(not(target_os = "linux"))]
use ureq::unversioned::transport::TcpConnector;
use ureq::{
    http::{Uri, header},
    tls::{Certificate, RootCerts, TlsConfig},
    unversioned::{
        resolver::DefaultResolver,
        transport::{ConnectionDetails, Connector, RustlsConnector, Transport as HttpTransport},
    },
};

use super::{
    Cancellation, Error, HttpCredential, Options, Repository, SshService as Service, ssh::Ssh,
};

const TIMEOUT: Duration = Duration::from_secs(15);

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
    pub(super) fn new(
        url: &[u8],
        executable: Option<Vec<u8>>,
        options: &'a Options,
        repo: Option<&Repository>,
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
                let mut http = Http::new(uri.clone(), options, mode)?;
                http.protocol = super::protocol_parameter(repo, options)?;
                let config = super::config_stack(repo, options)?.unwrap_or_default();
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
    helper: Option<super::credential::Exchange>,
    tried_helper: bool,
    pending_helper: bool,
    protocol: Option<&'static str>,
    cached_v2_upload_ad: Option<CachedV2Discovery>,
}

struct CachedV2Discovery {
    base: String,
    protocol: Option<&'static str>,
    authorization: Option<header::HeaderValue>,
    body: Vec<u8>,
}

enum HttpBodyReader {
    Live(Box<dyn Read + Send>),
    Cached(Cursor<Vec<u8>>),
    Chained(io::Chain<Cursor<Vec<u8>>, Box<dyn Read + Send>>),
}

impl Read for HttpBodyReader {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        match self {
            Self::Live(reader) => reader.read(buf),
            Self::Cached(cursor) => cursor.read(buf),
            Self::Chained(chain) => chain.read(buf),
        }
    }
}

/// Cap on cached Smart HTTP v2 capability advertisements (typical response is ~200 B).
const MAX_CACHED_V2_ADVERTISEMENT: usize = 64 * 1024;

fn is_v2_upload_advertisement(body: &[u8]) -> bool {
    const SERVICE: &[u8] = b"001e# service=git-upload-pack\n0000";
    let Some(rest) = body.strip_prefix(SERVICE) else {
        return false;
    };
    rest.starts_with(b"000eversion 2\n") || rest.starts_with(b"000dversion 2")
}

impl<'a> Http<'a> {
    fn new(uri: Uri, options: &'a Options, mode: Scheme) -> Result<Self, Error> {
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
        let agent = HttpAgent::new(options, mode);
        Ok(Self {
            agent,
            base: uri.to_string().trim_end_matches('/').to_owned(),
            options,
            authorization,
            extra: header::HeaderMap::new(),
            extra_settings: Vec::new(),
            helper: None,
            tried_helper: false,
            pending_helper: false,
            protocol: Some("version=2"),
            cached_v2_upload_ad: None,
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
        let extra = extra_headers(&http_uri(base.as_bytes())?, &self.extra_settings)?;
        self.extra = extra;
        self.base = base;
        self.cached_v2_upload_ad = None;
        Ok(target)
    }

    pub(super) fn request(
        &mut self,
        service: Service,
        request: Option<&[u8]>,
    ) -> Result<impl Read + use<>, Error> {
        self.options.cancellation.check()?;
        if matches!(service, Service::Upload)
            && request.is_none()
            && let Some(cached) = &self.cached_v2_upload_ad
            && cached.base == self.base
            && cached.protocol == self.protocol
            && cached.authorization == self.authorization
        {
            return Ok(HttpBodyReader::Cached(Cursor::new(cached.body.clone())));
        }
        let service_name = service.name();
        let advertisement = format!("/info/refs?service={service_name}");
        let path = if request.is_some() {
            format!("/{service_name}")
        } else {
            advertisement.clone()
        };
        let mut url = format!("{}{path}", self.base);
        let content = if request.is_some() {
            "result"
        } else {
            "advertisement"
        };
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
            let agent = self.agent.get();
            let response = if let Some(data) = request {
                let mime = format!("application/x-{service_name}-request");
                let mut request = agent.post(&url).header(header::CONTENT_TYPE, mime);
                request
                    .headers_mut()
                    .ok_or(Refusal::InvalidUrl)?
                    .extend(headers);
                request.send(data)?
            } else {
                let mut request = agent.get(&url);
                request
                    .headers_mut()
                    .ok_or(Refusal::InvalidUrl)?
                    .extend(headers);
                request.call()?
            };
            let status = response.status().as_u16();
            if status == 401
                && let (Some(exchange), Some(runner)) =
                    (&mut self.helper, self.options.credential_runner.as_deref())
            {
                use super::CredentialOperation;
                if self.tried_helper {
                    if self.authorization.take().is_some() {
                        self.cached_v2_upload_ad = None;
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
                        self.cached_v2_upload_ad = None;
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
                    .headers()
                    .get(header::LOCATION)
                    .and_then(|v| v.to_str().ok())
                    .ok_or(Error::Protocol("invalid redirect Location"))?;
                url = self.redirect(&url, location, &advertisement, request.is_some())?;
                continue;
            }
            if status != 200 {
                return Err(Error::HttpStatus(status));
            }
            let expected = format!("application/x-{service_name}-{content}");
            if response
                .headers()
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
            let mut reader = response.into_body().into_reader();
            if matches!(service, Service::Upload)
                && request.is_none()
                && self.protocol == Some("version=2")
            {
                let mut buffered = Vec::new();
                let mut probe = (&mut reader).take((MAX_CACHED_V2_ADVERTISEMENT + 1) as u64);
                probe.read_to_end(&mut buffered)?;
                if buffered.len() <= MAX_CACHED_V2_ADVERTISEMENT {
                    if is_v2_upload_advertisement(&buffered) {
                        self.cached_v2_upload_ad = Some(CachedV2Discovery {
                            base: self.base.clone(),
                            protocol: self.protocol,
                            authorization: self.authorization.clone(),
                            body: buffered.clone(),
                        });
                    }
                    return Ok(HttpBodyReader::Cached(Cursor::new(buffered)));
                }
                return Ok(HttpBodyReader::Chained(
                    Cursor::new(buffered).chain(Box::new(reader)),
                ));
            }
            return Ok(HttpBodyReader::Live(Box::new(reader)));
        }
    }
}

pub(super) enum HttpAgent {
    Platform,
    Specific(ureq::Agent),
}

static PLATFORM_AGENT: OnceLock<ureq::Agent> = OnceLock::new();

impl HttpAgent {
    pub(super) fn new(options: &Options, mode: Scheme) -> Self {
        if mode == Scheme::Http {
            HttpAgent::Specific(plain_http_agent())
        } else if options.https_roots.is_empty() {
            HttpAgent::Platform
        } else {
            let roots = options
                .https_roots
                .iter()
                .map(|der| Certificate::from_der(der).to_owned())
                .into();
            HttpAgent::Specific(https_agent(roots))
        }
    }

    pub(super) fn get(&self) -> &ureq::Agent {
        match self {
            Self::Platform => {
                PLATFORM_AGENT.get_or_init(|| https_agent(RootCerts::PlatformVerifier))
            }
            Self::Specific(agent) => agent,
        }
    }
}

#[cfg(target_os = "linux")]
mod linux_tcp {
    use std::{
        fmt,
        io::{self, Read, Write},
        net::{Shutdown, SocketAddr, TcpStream},
        sync::{Arc, Weak},
        time::Instant,
    };

    use ureq::{
        Error, Timeout,
        unversioned::transport::{
            Buffers, ConnectionDetails, Connector, Either, LazyBuffers, NextTimeout,
            ShutdownHandle, Transport,
        },
    };

    #[derive(Default, Debug)]
    pub(super) struct QuickAckTcpConnector(());

    struct StreamShutdown(Arc<TcpStream>);

    impl ShutdownHandle for StreamShutdown {
        fn shutdown(&self) {
            let _ = self.0.shutdown(Shutdown::Both);
        }
    }

    pub(super) struct QuickAckTcpTransport {
        stream: Arc<TcpStream>,
        shutdown: Arc<StreamShutdown>,
        buffers: LazyBuffers,
        timeout_read: Option<std::time::Duration>,
        timeout_write: Option<std::time::Duration>,
    }

    impl fmt::Debug for QuickAckTcpTransport {
        fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            f.debug_struct("QuickAckTcpTransport")
                .field("addr", &self.stream.peer_addr().ok())
                .finish()
        }
    }

    #[inline]
    fn arm_quickack(stream: &TcpStream) {
        let _ = rustix::net::sockopt::set_tcp_quickack(stream, true);
    }

    fn is_addr_specific(e: &io::Error) -> bool {
        matches!(
            e.kind(),
            io::ErrorKind::ConnectionRefused
                | io::ErrorKind::HostUnreachable
                | io::ErrorKind::NetworkUnreachable
                | io::ErrorKind::NetworkDown
                | io::ErrorKind::AddrNotAvailable
        )
    }

    fn connect_single(
        addr: SocketAddr,
        timeout: Option<std::time::Duration>,
        no_delay: bool,
    ) -> Result<TcpStream, Error> {
        let stream = match timeout {
            Some(dur) => TcpStream::connect_timeout(&addr, dur),
            None => TcpStream::connect(addr),
        }
        .map_err(|e| {
            if e.kind() == io::ErrorKind::TimedOut {
                Error::Timeout(Timeout::Connect)
            } else {
                Error::Io(e)
            }
        })?;
        if no_delay {
            let _ = stream.set_nodelay(true);
        }
        arm_quickack(&stream);
        Ok(stream)
    }

    impl<In: Transport> Connector<In> for QuickAckTcpConnector {
        type Out = Either<In, QuickAckTcpTransport>;

        fn connect(
            &self,
            details: &ConnectionDetails<'_>,
            chained: Option<In>,
        ) -> Result<Option<Self::Out>, Error> {
            if let Some(prev) = chained {
                return Ok(Some(Either::A(prev)));
            }
            let config = details.config;
            let deadline = details
                .timeout
                .not_zero()
                .map(|d| std::time::Instant::now() + *d);
            let mut last_err = None;
            let mut connected = None;
            for &addr in details.addrs.iter() {
                let remaining = match deadline {
                    Some(dl) => match dl.checked_duration_since(std::time::Instant::now()) {
                        Some(rem) if !rem.is_zero() => Some(rem),
                        _ => {
                            return Err(last_err.unwrap_or(Error::Timeout(Timeout::Connect)));
                        }
                    },
                    None => None,
                };
                match connect_single(addr, remaining, config.no_delay()) {
                    Ok(stream) => {
                        connected = Some(stream);
                        break;
                    }
                    Err(Error::Io(e)) if is_addr_specific(&e) => {
                        last_err = Some(Error::Io(e));
                    }
                    Err(e @ Error::Timeout(_)) => {
                        last_err = Some(e);
                        if deadline.is_some_and(|dl| std::time::Instant::now() >= dl) {
                            break;
                        }
                    }
                    Err(e) => return Err(e),
                }
            }
            let stream = match connected {
                Some(s) => s,
                None => {
                    return Err(last_err.unwrap_or_else(|| {
                        Error::Io(io::Error::new(
                            io::ErrorKind::ConnectionRefused,
                            "Connection refused",
                        ))
                    }));
                }
            };
            let stream = Arc::new(stream);
            let shutdown = Arc::new(StreamShutdown(Arc::clone(&stream)));
            let buffers = LazyBuffers::new(config.input_buffer_size(), config.output_buffer_size());
            (details.register_shutdown)(Arc::downgrade(&shutdown) as Weak<dyn ShutdownHandle>)?;
            Ok(Some(Either::B(QuickAckTcpTransport {
                stream,
                shutdown,
                buffers,
                timeout_read: None,
                timeout_write: None,
            })))
        }
    }

    impl Transport for QuickAckTcpTransport {
        fn buffers(&mut self) -> &mut dyn Buffers {
            &mut self.buffers
        }

        fn transmit_output(&mut self, amount: usize, timeout: NextTimeout) -> Result<(), Error> {
            let timeout = timeout.for_write();
            if timeout.after.is_zero() {
                return Err(Error::Timeout(timeout.reason));
            }
            let want = timeout.not_zero().map(|d| *d);
            if want != self.timeout_write {
                self.stream.set_write_timeout(want)?;
                self.timeout_write = want;
            }
            let output = &self.buffers.output()[..amount];
            match (&*self.stream).write_all(output) {
                Ok(()) => {
                    arm_quickack(&self.stream);
                    Ok(())
                }
                Err(e)
                    if matches!(
                        e.kind(),
                        io::ErrorKind::TimedOut | io::ErrorKind::WouldBlock
                    ) =>
                {
                    Err(Error::Timeout(timeout.reason))
                }
                Err(e) => Err(e.into()),
            }
        }

        fn await_input(&mut self, timeout: NextTimeout) -> Result<bool, Error> {
            let _keep_alive = &self.shutdown;
            let timeout = timeout.for_read();
            if timeout.after.is_zero() {
                return Err(Error::Timeout(timeout.reason));
            }
            let want = timeout.not_zero().map(|d| *d);
            if want != self.timeout_read {
                self.stream.set_read_timeout(want)?;
                self.timeout_read = want;
            }
            arm_quickack(&self.stream);
            let started = Instant::now();
            let input = self.buffers.input_append_buf();
            let amount = loop {
                match (&*self.stream).read(input) {
                    Ok(n) => break n,
                    Err(e) if e.kind() == io::ErrorKind::Interrupted => {
                        if let Some(total) = want {
                            let elapsed = started.elapsed();
                            if elapsed >= total {
                                return Err(Error::Timeout(timeout.reason));
                            }
                            let left = total - elapsed;
                            self.stream.set_read_timeout(Some(left))?;
                            self.timeout_read = Some(left);
                        }
                    }
                    Err(e)
                        if matches!(
                            e.kind(),
                            io::ErrorKind::TimedOut | io::ErrorKind::WouldBlock
                        ) =>
                    {
                        return Err(Error::Timeout(timeout.reason));
                    }
                    Err(e) => return Err(e.into()),
                }
            };
            arm_quickack(&self.stream);
            self.buffers.input_appended(amount);
            Ok(amount > 0)
        }

        fn is_open(&mut self) -> bool {
            let mut stream = &*self.stream;
            if stream.set_nonblocking(true).is_err() {
                return false;
            }
            let mut buf = [0u8; 1];
            let open = matches!(
                stream.read(&mut buf),
                Err(e) if e.kind() == io::ErrorKind::WouldBlock
            );
            if stream.set_nonblocking(false).is_err() {
                return false;
            }
            open
        }
    }
}

#[cfg(target_os = "linux")]
use linux_tcp::QuickAckTcpConnector as TcpConnector;

fn plain_http_agent() -> ureq::Agent {
    let config = ureq::Agent::config_builder()
        .max_redirects(0)
        .max_idle_connections_per_host(super::bundle_uri::MAX_CONNECTIONS)
        .http_status_as_error(false)
        .proxy(None)
        .timeout_global(Some(Duration::from_secs(600)))
        .timeout_per_read(Some(Duration::from_secs(180)))
        .timeout_per_write(Some(TIMEOUT))
        .timeout_connect(Some(TIMEOUT))
        .timeout_resolve(Some(TIMEOUT))
        .tls_config(
            TlsConfig::builder()
                .root_certs(RootCerts::new_with_certs(&[]))
                .build(),
        )
        .build();
    ureq::Agent::with_parts(
        config,
        ().chain(TcpConnector::default()),
        DefaultResolver::default(),
    )
}

fn https_agent(roots: RootCerts) -> ureq::Agent {
    let connector = TlsInitialization {
        #[cfg(test)]
        platform: matches!(roots, RootCerts::PlatformVerifier),
        inner: RustlsConnector::default(),
        initialized: OnceLock::new(),
    };
    let connector = ().chain(TcpConnector::default()).chain(connector);
    ureq::Agent::with_parts(http_config(roots), connector, DefaultResolver::default())
}

static TLS_INITS: AtomicUsize = AtomicUsize::new(0);

/// Number of lazy TLS connector initializations in this process.
pub fn tls_initializations() -> usize {
    TLS_INITS.load(Ordering::Relaxed)
}

fn http_config(roots: RootCerts) -> ureq::config::Config {
    #[cfg(test)]
    if matches!(roots, RootCerts::PlatformVerifier) {
        PLATFORM_CONFIG_BUILDS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    }
    #[expect(deprecated, reason = "ring supports classical TLS key exchange only")]
    let provider = rustls::crypto::ring::default_provider();
    ureq::Agent::config_builder()
        .max_redirects(0)
        // Bundle range workers can each resume an established connection.
        .max_idle_connections_per_host(super::bundle_uri::MAX_CONNECTIONS)
        .http_status_as_error(false)
        .proxy(None)
        .timeout_global(Some(Duration::from_secs(600)))
        // A server may be preparing a large pack without sideband progress.
        .timeout_per_read(Some(Duration::from_secs(180)))
        .timeout_per_write(Some(TIMEOUT))
        .timeout_connect(Some(TIMEOUT))
        .timeout_resolve(Some(TIMEOUT))
        .tls_config(
            TlsConfig::builder()
                .root_certs(roots)
                .unversioned_rustls_crypto_provider(Arc::new(provider))
                .build(),
        )
        .build()
}

#[derive(Debug)]
struct TlsInitialization {
    #[cfg(test)]
    platform: bool,
    inner: RustlsConnector,
    initialized: OnceLock<Result<(), rustls::Error>>,
}

impl<In: HttpTransport> Connector<In> for TlsInitialization {
    type Out = <RustlsConnector as Connector<In>>::Out;

    fn connect(
        &self,
        details: &ConnectionDetails<'_>,
        mut transport: Option<In>,
    ) -> Result<Option<Self::Out>, ureq::Error> {
        // Request-level TLS settings bypass ureq's agent config cache.
        if details.request_level {
            return Err(ureq::Error::Tls(
                "platform verification requires agent-level TLS settings",
            ));
        }
        // ureq 3.6 can build its TLS config concurrently on a cold connector.
        // Let the first connection complete TLS setup before allowing other handshakes.
        let mut first = None;
        let initialized = self.initialized.get_or_init(|| {
            TLS_INITS.fetch_add(1, Ordering::Relaxed);
            #[cfg(test)]
            if self.platform {
                PLATFORM_TLS_INITS.fetch_add(1, Ordering::Relaxed);
            }
            let connected = self.inner.connect(details, transport.take());
            let initialized = match &connected {
                // ureq returns setup errors directly and handshake errors as I/O errors.
                Err(ureq::Error::Rustls(error)) => Err(error.clone()),
                _ => Ok(()),
            };
            first = Some(connected);
            initialized
        });
        if let Some(connected) = first {
            return connected;
        }
        initialized.as_ref().map_err(|error| error.clone())?;
        self.inner.connect(details, transport)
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
        let mut client = Http::new(uri.clone(), &options, Scheme::Https)?;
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
            let mut client = Http::new(uri.clone(), options, mode)?;
            let HttpAgent::Specific(agent) = &client.agent else {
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
            Http::new(https_uri.clone(), &default, Scheme::Https)?;
        }
        let cancelled = Options::default();
        let mut client = Http::new(https_uri.clone(), &cancelled, Scheme::Https)?;
        cancelled.cancellation.cancel();
        assert!(matches!(
            client.request(Service::Upload, None),
            Err(Error::Cancelled)
        ));
        assert_eq!(platform_work(), (0, 0));

        let request = || -> Result<(), Error> {
            let mut client = Http::new(https_uri.clone(), &default, Scheme::Https)?;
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
        let bundle = HttpAgent::new(&default, Scheme::Https);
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
        drop(done);
        assert_eq!(
            peer.join()
                .map_err(|_| io::Error::other("loopback peer panicked"))??,
            107
        );
        Ok(())
    }
}
