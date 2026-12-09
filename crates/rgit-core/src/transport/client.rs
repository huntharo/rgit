use std::{
    io::{self, Read, Write},
    net::{TcpStream, ToSocketAddrs},
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

use base64::{Engine, engine::general_purpose::STANDARD};
use puressh::{
    client::{Client, Config, Transport},
    key::PrivateKey,
    known_hosts::KnownHosts,
};
use rgit_kernel::transport::{Refusal, Scheme, scheme};
use ureq::http::{Uri, header};

use super::{Cancellation, Error, HttpCredential, Options};

const TIMEOUT: Duration = Duration::from_secs(15);

#[derive(Clone, Copy)]
pub(super) enum Service {
    Upload,
    Receive,
}

impl Service {
    fn name(self) -> &'static str {
        match self {
            Self::Upload => "git-upload-pack",
            Self::Receive => "git-receive-pack",
        }
    }
}

pub(super) enum Connection<'a> {
    Http(Http<'a>),
    Ssh(Ssh<'a>),
}

pub(super) trait Stream: Read + Write {}
impl<T: Read + Write> Stream for T {}

impl<'a> Connection<'a> {
    pub(super) fn new(url: &[u8], options: &'a Options) -> Result<Self, Error> {
        options.cancellation.check()?;
        let mode = scheme(url)?;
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
        match mode {
            Scheme::Http | Scheme::Https => {
                if authority.as_str().contains('@') || explicit_http_port {
                    return Err(Refusal::InvalidUrl.into());
                }
                Ok(Self::Http(Http::new(uri, options, mode)?))
            }
            Scheme::Ssh => {
                let (user, host_port) = authority
                    .as_str()
                    .split_once('@')
                    .ok_or(Refusal::InvalidUrl)?;
                if user.is_empty()
                    || !user
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || b"_.-".contains(&b))
                    || host_port.contains('@')
                    || explicit_http_port
                    || !path
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || b"/_.-".contains(&b))
                {
                    return Err(Refusal::InvalidUrl.into());
                }
                Ok(Self::Ssh(Ssh {
                    host: authority.host().trim_matches(['[', ']']).to_owned(),
                    port: authority.port_u16().unwrap_or(22),
                    user: user.to_owned(),
                    path: path.to_owned(),
                    options,
                }))
            }
        }
    }

    pub(super) fn cancel(&self) -> &'a Cancellation {
        match self {
            Self::Http(http) => &http.options.cancellation,
            Self::Ssh(ssh) => &ssh.options.cancellation,
        }
    }
}

pub(super) struct Http<'a> {
    agent: ureq::Agent,
    base: String,
    options: &'a Options,
    authorization: Option<header::HeaderValue>,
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
        let roots = if options.https_roots.is_empty() {
            ureq::tls::RootCerts::WebPki
        } else {
            options
                .https_roots
                .iter()
                .map(|der| ureq::tls::Certificate::from_der(der).to_owned())
                .into()
        };
        #[expect(deprecated, reason = "ring supports classical TLS key exchange only")]
        let provider = rustls::crypto::ring::default_provider();
        let config = ureq::Agent::config_builder()
            .max_redirects(0)
            .http_status_as_error(false)
            .proxy(None)
            .timeout_global(Some(Duration::from_secs(600)))
            .timeout_per_read(Some(TIMEOUT))
            .timeout_per_write(Some(TIMEOUT))
            .timeout_connect(Some(TIMEOUT))
            .timeout_resolve(Some(TIMEOUT))
            .tls_config(
                ureq::tls::TlsConfig::builder()
                    .root_certs(roots)
                    .unversioned_rustls_crypto_provider(Arc::new(provider))
                    .build(),
            )
            .build();
        Ok(Self {
            agent: config.new_agent(),
            base: uri.to_string().trim_end_matches('/').to_owned(),
            options,
            authorization,
        })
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
        for _ in 0..=4 {
            self.options.cancellation.check()?;
            let mut headers = header::HeaderMap::new();
            if let Some(auth) = &self.authorization {
                headers.insert(header::AUTHORIZATION, auth.clone());
            }
            if matches!(service, Service::Upload) {
                headers.insert(
                    "git-protocol",
                    header::HeaderValue::from_static("version=2"),
                );
            }
            let response = if let Some(data) = request {
                let mime = format!("application/x-{service_name}-request");
                let mut request = self.agent.post(&url).header(header::CONTENT_TYPE, mime);
                request
                    .headers_mut()
                    .ok_or(Refusal::InvalidUrl)?
                    .extend(headers);
                request.send(data)?
            } else {
                let mut request = self.agent.get(&url);
                request
                    .headers_mut()
                    .ok_or(Refusal::InvalidUrl)?
                    .extend(headers);
                request.call()?
            };
            let status = response.status().as_u16();
            if matches!(status, 301 | 302 | 307 | 308) {
                let location = response
                    .headers()
                    .get(header::LOCATION)
                    .and_then(|v| v.to_str().ok())
                    .ok_or(Error::Protocol("invalid redirect Location"))?;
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
                if request.is_some()
                    || target.contains(['#', '\\'])
                    || parsed.scheme() != current.scheme()
                    || parsed.authority() != current.authority()
                {
                    return Err(Error::Protocol(
                        "redirect must preserve origin and use discovery",
                    ));
                }
                self.base = target
                    .strip_suffix(&advertisement)
                    .ok_or(Error::Protocol(
                        "redirect changed Smart Git discovery route",
                    ))?
                    .to_owned();
                url = target;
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
            return Ok(response.into_body().into_reader());
        }
        Err(Error::Protocol("too many Smart Git redirects"))
    }
}

pub(super) struct Ssh<'a> {
    host: String,
    port: u16,
    user: String,
    path: String,
    options: &'a Options,
}

impl Ssh<'_> {
    pub(super) fn session<T>(
        &self,
        service: Service,
        use_stream: impl FnOnce(&mut dyn Stream) -> Result<T, Error>,
    ) -> Result<T, Error> {
        let credential = self.options.ssh_credential.as_ref().ok_or(Error::Protocol(
            "SSH requires an explicit identity and known_hosts file",
        ))?;
        let known =
            KnownHosts::from_bytes(&read_credential(&credential.known_hosts, 4 * 1024 * 1024)?);
        let key_bytes = read_credential(&credential.identity_file, 128 * 1024)?;
        let pem =
            std::str::from_utf8(&key_bytes).map_err(|_| Error::Protocol("invalid SSH key file"))?;
        let key = PrivateKey::parse_openssh_pem(pem, None)?;
        let config = Config::with_known_hosts(Arc::new(Mutex::new(known)));
        let mut socket = None;
        let mut failure = None;
        let until = Instant::now() + TIMEOUT;
        for addr in (self.host.as_str(), self.port).to_socket_addrs()?.take(16) {
            self.options.cancellation.check()?;
            let remaining = until.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                break;
            }
            match TcpStream::connect_timeout(&addr, remaining) {
                Ok(stream) => {
                    socket = Some(stream);
                    break;
                }
                Err(error) => failure = Some(error),
            }
        }
        let socket = socket.ok_or_else(|| {
            failure.unwrap_or_else(|| {
                io::Error::new(io::ErrorKind::NotFound, "SSH address unavailable")
            })
        })?;
        socket.set_read_timeout(Some(Duration::from_millis(250)))?;
        socket.set_write_timeout(Some(Duration::from_millis(250)))?;
        let transport = CheckedSocket {
            socket,
            cancel: self.options.cancellation.clone(),
            until: Instant::now() + Duration::from_secs(600),
        };
        let mut client = Client::connect_via(Box::new(transport), &self.host, self.port, config)?;
        client.authenticate_publickey(&self.user, key.into_host_key()?)?;
        if matches!(service, Service::Upload) {
            client.set_session_env(vec![("GIT_PROTOCOL".into(), "version=2".into())]);
        }
        let command = format!("{} '{}'", service.name(), self.path);
        let mut channel = client.exec_stream(&command)?;
        use_stream(&mut channel)
    }
}

fn read_credential(path: &std::path::Path, limit: u64) -> Result<Vec<u8>, Error> {
    let file = std::fs::File::open(path)?;
    if !file.metadata()?.is_file() {
        return Err(Error::Protocol(
            "SSH credential path must be a regular file",
        ));
    }
    let mut data = Vec::new();
    file.take(limit + 1).read_to_end(&mut data)?;
    if data.len() as u64 > limit {
        return Err(Error::Protocol("SSH credential file exceeds size limit"));
    }
    Ok(data)
}

struct CheckedSocket {
    socket: TcpStream,
    cancel: Cancellation,
    until: Instant,
}

impl CheckedSocket {
    fn poll<T>(
        &mut self,
        mut action: impl FnMut(&mut TcpStream) -> io::Result<T>,
    ) -> io::Result<T> {
        let deadline = self.until.min(Instant::now() + TIMEOUT);
        loop {
            if self.cancel.is_cancelled() {
                return Err(io::Error::other("SSH transport cancelled"));
            }
            if Instant::now() >= deadline {
                return Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    "SSH transport timed out",
                ));
            }
            match action(&mut self.socket) {
                Err(error)
                    if matches!(
                        error.kind(),
                        io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
                    ) => {}
                result => return result,
            }
        }
    }
}

impl Read for CheckedSocket {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        self.poll(|socket| socket.read(buffer))
    }
}

impl Write for CheckedSocket {
    fn write(&mut self, buffer: &[u8]) -> io::Result<usize> {
        self.poll(|socket| socket.write(buffer))
    }

    fn flush(&mut self) -> io::Result<()> {
        self.socket.flush()
    }
}

impl Transport for CheckedSocket {
    fn set_read_timeout(&mut self, timeout: Option<Duration>) -> io::Result<()> {
        self.socket.set_read_timeout(Some(
            timeout.unwrap_or(TIMEOUT).min(Duration::from_millis(250)),
        ))
    }
}
