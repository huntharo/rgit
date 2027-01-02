use std::{
    fmt,
    io::{self, Read},
    sync::{
        Arc, Mutex, OnceLock, PoisonError,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};

use base64::{Engine, engine::general_purpose::STANDARD};
use rgit_kernel::transport::{Refusal, Scheme, scheme};
use rustls::{ClientConnection, StreamOwned};
use ureq::{
    http::{Uri, header},
    tls::{Certificate, RootCerts, TlsConfig},
    unversioned::{
        resolver::DefaultResolver,
        transport::{ConnectionDetails, Connector, TcpConnector},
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
    roots_der: Vec<Vec<u8>>,
    tls: OnceLock<Result<TlsConfigs, rustls::Error>>,
    h2: H2Pool,
}

pub(super) enum HttpAgent {
    Platform,
    Specific {
        agent: ureq::Agent,
        https: Option<Arc<SpecificHttps>>,
    },
}

static PLATFORM_AGENT: OnceLock<ureq::Agent> = OnceLock::new();
static PLATFORM_H2_POOL: OnceLock<H2Pool> = OnceLock::new();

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
    pub(super) fn new(options: &Options, mode: Scheme) -> Self {
        if mode == Scheme::Http {
            HttpAgent::Specific {
                agent: plain_http_agent(),
                https: None,
            }
        } else if options.https_roots.is_empty() {
            HttpAgent::Platform
        } else {
            let roots: RootCerts = options
                .https_roots
                .iter()
                .map(|der| Certificate::from_der(der).to_owned())
                .into();
            let https = Arc::new(SpecificHttps {
                roots_der: options.https_roots.clone(),
                tls: OnceLock::new(),
                h2: H2Pool::new(),
            });
            HttpAgent::Specific {
                agent: https_agent_with_shared_tls(roots, TlsSource::Specific(Arc::clone(&https))),
                https: Some(https),
            }
        }
    }

    pub(super) fn get(&self) -> &ureq::Agent {
        match self {
            Self::Platform => PLATFORM_AGENT.get_or_init(|| {
                https_agent_with_shared_tls(RootCerts::PlatformVerifier, TlsSource::Platform)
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
                Self::Platform => {
                    let pool = PLATFORM_H2_POOL.get_or_init(H2Pool::new);
                    pool.request(
                        method,
                        &uri,
                        headers,
                        body.clone(),
                        idempotent,
                        USER_AGENT,
                        || platform_tls().map(|c| Arc::clone(&c.h2)),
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
                    || {
                        specific
                            .tls
                            .get_or_init(|| {
                                TLS_INITS.fetch_add(1, Ordering::Relaxed);
                                h2::custom_tls(&specific.roots_der)
                            })
                            .as_ref()
                            .map(|c| Arc::clone(&c.h2))
                            .map_err(Clone::clone)
                    },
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

fn plain_http_agent() -> ureq::Agent {
    let config = base_ureq_config(RootCerts::new_with_certs(&[]));
    ureq::Agent::with_parts(
        config,
        ().chain(TcpConnector::default()),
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

fn https_agent_with_shared_tls(roots: RootCerts, source: TlsSource) -> ureq::Agent {
    let config = base_ureq_config(roots);
    ureq::Agent::with_parts(
        config,
        SharedH1TlsConnector { source },
        DefaultResolver::default(),
    )
}

static TLS_INITS: AtomicUsize = AtomicUsize::new(0);

/// Number of lazy TLS connector initializations in this process.
pub fn tls_initializations() -> usize {
    TLS_INITS.load(Ordering::Relaxed)
}

/// Shared TLS connector for HTTP/1.1 HTTPS fallback that reuses the exact same
/// single `OnceLock` platform/custom `ClientConfig` (with `alpn = ["http/1.1"]`).
#[derive(Debug)]
struct SharedH1TlsConnector {
    source: TlsSource,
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
            TlsSource::Specific(specific) => specific
                .tls
                .get_or_init(|| {
                    TLS_INITS.fetch_add(1, Ordering::Relaxed);
                    h2::custom_tls(&specific.roots_der)
                })
                .as_ref()
                .map(|c| Arc::clone(&c.h1))
                .map_err(|err| ureq::Error::Rustls(err.clone()))?,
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
            h2::dial_tls_addrs(host, &details.addrs, cfg, deadline)?
        } else {
            h2::dial_tls(host, port, cfg, deadline)?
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
            let mut client = Http::new(uri.clone(), options, mode)?;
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
