use std::{io::Read, sync::Arc, time::Duration};

use base64::{Engine, engine::general_purpose::STANDARD};
use rgit_kernel::transport::{Refusal, Scheme, scheme};
use ureq::http::{Uri, header};

use super::{
    Cancellation, Error, HttpCredential, Options, Repository, SshService as Service, ssh::Ssh,
};

const TIMEOUT: Duration = Duration::from_secs(15);

pub(super) enum Connection<'a> {
    Http(Http<'a>),
    Ssh(Ssh<'a>),
}

impl<'a> Connection<'a> {
    pub(super) fn new(
        url: &[u8],
        options: &'a Options,
        repo: Option<&Repository>,
    ) -> Result<Self, Error> {
        options.cancellation.check()?;
        if super::ssh::is_ssh(url) {
            return Ok(Self::Ssh(Ssh::new(url, options, repo)?));
        }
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
            Scheme::Ssh => Err(Refusal::InvalidUrl.into()),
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
                    .unversioned_rustls_crypto_provider(Arc::new(rustls_rustcrypto::provider()))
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
