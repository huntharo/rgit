use std::{
    io::Read,
    sync::{
        Arc, OnceLock,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};

use base64::{Engine, engine::general_purpose::STANDARD};
use rgit_kernel::transport::{Refusal, Scheme, scheme};
use ureq::{
    http::{Uri, header},
    tls::{Certificate, RootCerts, TlsConfig},
    unversioned::{
        resolver::DefaultResolver,
        transport::{
            ConnectionDetails, Connector, RustlsConnector, TcpConnector, Transport as HttpTransport,
        },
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
    let text = std::str::from_utf8(url).map_err(|_| Refusal::InvalidUrl)?;
    let uri: Uri = text.parse().map_err(|_| Refusal::InvalidUrl)?;
    let authority = uri.authority().ok_or(Refusal::InvalidUrl)?;
    let path = uri.path();
    if uri.query().is_some()
        || text.contains(['#', '\\'])
        || authority.host().is_empty()
        || !path.starts_with('/')
        || path == "/"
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
                if options.credential_runner.is_some()
                    && options.http_credential.is_none()
                    && let Some(config) = super::config_stack(repo, options)?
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

    /// Close an idle session and report its status. Listing refs is a complete
    /// operation, unlike discovery that precedes a fetch.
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
        self.base = target
            .strip_suffix(advertisement)
            .ok_or(Error::Protocol(
                "redirect changed Smart Git discovery route",
            ))?
            .to_owned();
        Ok(target)
    }

    pub(super) fn request(
        &mut self,
        service: Service,
        request: Option<&[u8]>,
    ) -> Result<impl Read + use<>, Error> {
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
            let mut headers = header::HeaderMap::new();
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
            return Ok(response.into_body().into_reader());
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
            HttpAgent::Specific(http_config(RootCerts::Specific(Arc::default())).new_agent())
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
