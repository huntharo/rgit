//! Anonymous, read-only `git://` daemon transport over a bounded TCP stream.
//!
//! The client opens one TCP connection per service exchange, sends the
//! daemon request packet and then speaks the requested service on the same
//! stream. Protocol v2 is requested through the `version=2` extra parameter;
//! a daemon that ignores it answers with a v0/v1 advertisement, which the
//! wire layer accepts for listing and complete (non-shallow, unfiltered)
//! fetches. Nothing in this module authenticates the peer.

use std::{
    io::{self, Write},
    net::{Shutdown, SocketAddr, TcpStream, ToSocketAddrs},
    time::Duration,
};

use rgit_kernel::{pktline, transport::Refusal};

use super::{Error, Options, SshService as Service};

/// The registered Git daemon port.
pub(super) const DEFAULT_PORT: u16 = 9418;
const CONNECT_TIMEOUT: Duration = Duration::from_secs(15);
/// Idle bound for one read or write; a stalled daemon cannot hold the client.
const IO_TIMEOUT: Duration = Duration::from_secs(60);
/// Resolution can yield many records; try only a bounded prefix.
const MAX_ADDRESSES: usize = 8;
const MAX_HOST: usize = 253;
const MAX_PATH: usize = 4096;

/// A validated `git://host[:port]/path` endpoint.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Target {
    /// Host spelling from the URL, including brackets for an IPv6 literal.
    pub(super) host: String,
    pub(super) port: Option<u16>,
    pub(super) path: Vec<u8>,
}

impl Target {
    pub(super) fn parse(url: &[u8]) -> Result<Self, Error> {
        let rest = url.strip_prefix(b"git://").ok_or(Refusal::InvalidUrl)?;
        if !rest
            .iter()
            .copied()
            .all(rgit_kernel::transport::url_byte_allowed)
            || rest.iter().any(|&byte| matches!(byte, b'?' | b'#' | b'@'))
        {
            return Err(Refusal::InvalidUrl.into());
        }
        let slash = rest
            .iter()
            .position(|&byte| byte == b'/')
            .ok_or(Refusal::InvalidUrl)?;
        let (authority, path) = rest.split_at(slash);
        if path.len() < 2 || path.len() > MAX_PATH {
            return Err(Refusal::InvalidUrl.into());
        }
        let (host, port) = if let Some(inner) = authority.strip_prefix(b"[") {
            let close = inner
                .iter()
                .position(|&byte| byte == b']')
                .ok_or(Refusal::InvalidUrl)?;
            let literal = &inner[..close];
            if literal.is_empty()
                || !literal
                    .iter()
                    .all(|&byte| byte.is_ascii_hexdigit() || matches!(byte, b':' | b'.'))
            {
                return Err(Refusal::InvalidUrl.into());
            }
            (&authority[..close + 2], &inner[close + 1..])
        } else {
            match authority.iter().position(|&byte| byte == b':') {
                Some(colon) => (&authority[..colon], &authority[colon..]),
                None => (authority, &b""[..]),
            }
        };
        let port = match port {
            [] => None,
            [b':', digits @ ..] => Some(parse_port(digits)?),
            _ => return Err(Refusal::InvalidUrl.into()),
        };
        if host.is_empty()
            || host.len() > MAX_HOST
            || (!host.starts_with(b"[")
                && (host.starts_with(b"-")
                    || !host
                        .iter()
                        .all(|&byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'-'))))
        {
            return Err(Refusal::InvalidUrl.into());
        }
        let host = String::from_utf8(host.to_vec()).map_err(|_| Refusal::InvalidUrl)?;
        Ok(Self {
            host,
            port,
            path: path.to_vec(),
        })
    }

    /// The `host=` extra parameter, which names the virtual host and port.
    fn host_parameter(&self) -> String {
        match self.port {
            Some(port) => format!("{}:{port}", self.host),
            None => self.host.clone(),
        }
    }

    fn addresses(&self) -> Result<Vec<SocketAddr>, Error> {
        let host = self
            .host
            .strip_prefix('[')
            .and_then(|host| host.strip_suffix(']'))
            .unwrap_or(&self.host);
        Ok((host, self.port.unwrap_or(DEFAULT_PORT))
            .to_socket_addrs()?
            .take(MAX_ADDRESSES)
            .collect())
    }
}

fn parse_port(digits: &[u8]) -> Result<u16, Error> {
    if digits.is_empty() || digits.len() > 5 || !digits.iter().all(u8::is_ascii_digit) {
        return Err(Refusal::InvalidUrl.into());
    }
    std::str::from_utf8(digits)
        .ok()
        .and_then(|digits| digits.parse::<u16>().ok())
        .filter(|&port| port != 0)
        .ok_or_else(|| Refusal::InvalidUrl.into())
}

/// The daemon request packet: `<service> <path>\0host=<host>\0[\0version=2\0]`.
pub(super) fn request(
    target: &Target,
    service: Service,
    version: Option<&str>,
) -> Result<Vec<u8>, Error> {
    let mut payload = Vec::new();
    payload.extend_from_slice(service.name().as_bytes());
    payload.push(b' ');
    payload.extend_from_slice(&target.path);
    payload.push(0);
    payload.extend_from_slice(b"host=");
    payload.extend_from_slice(target.host_parameter().as_bytes());
    payload.push(0);
    if let Some(version) = version {
        payload.push(0);
        payload.extend_from_slice(version.as_bytes());
        payload.push(0);
    }
    let mut packet = Vec::new();
    pktline::append(&mut packet, &payload)?;
    Ok(packet)
}

pub(super) struct Daemon<'a> {
    target: Target,
    pub(super) protocol: Option<&'static str>,
    pub(super) options: &'a Options,
}

impl<'a> Daemon<'a> {
    pub(super) fn new(url: &[u8], options: &'a Options) -> Result<Self, Error> {
        options.cancellation.check()?;
        if options.http_credential.is_some() || options.ssh_credential.is_some() {
            return Err(Error::Protocol(
                "the git:// transport does not accept credentials",
            ));
        }
        Ok(Self {
            target: Target::parse(url)?,
            protocol: Some("version=2"),
            options,
        })
    }

    /// Run one exchange on a fresh connection. Only upload services are
    /// reachable: the daemon transport never publishes remote refs.
    pub(super) fn session<T>(
        &self,
        service: Service,
        use_stream: impl FnOnce(&mut TcpStream) -> Result<T, Error>,
    ) -> Result<T, Error> {
        if matches!(service, Service::Receive) {
            return Err(Error::Protocol("the git:// transport is read-only"));
        }
        self.options.cancellation.check()?;
        let mut stream = self.connect()?;
        let version = if matches!(service, Service::Upload) {
            self.protocol
        } else {
            None
        };
        stream.write_all(&request(&self.target, service, version)?)?;
        let value = use_stream(&mut stream)?;
        stream.flush()?;
        let _ = stream.shutdown(Shutdown::Both);
        Ok(value)
    }

    fn connect(&self) -> Result<TcpStream, Error> {
        let mut last = None;
        for address in self.target.addresses()? {
            self.options.cancellation.check()?;
            match TcpStream::connect_timeout(&address, CONNECT_TIMEOUT) {
                Ok(stream) => {
                    stream.set_read_timeout(Some(IO_TIMEOUT))?;
                    stream.set_write_timeout(Some(IO_TIMEOUT))?;
                    stream.set_nodelay(true)?;
                    return Ok(stream);
                }
                Err(error) => last = Some(error),
            }
        }
        Err(last
            .unwrap_or_else(|| {
                io::Error::new(io::ErrorKind::NotFound, "git:// host has no address")
            })
            .into())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn daemon_urls_are_parsed_fail_closed() {
        let ok = |url: &str, host: &str, port: Option<u16>, path: &str| {
            assert_eq!(
                Target::parse(url.as_bytes()).ok(),
                Some(Target {
                    host: host.into(),
                    port,
                    path: path.as_bytes().to_vec()
                }),
                "{url}"
            );
        };
        ok(
            "git://example.com/repo.git",
            "example.com",
            None,
            "/repo.git",
        );
        ok("git://127.0.0.1:9419/a/b", "127.0.0.1", Some(9419), "/a/b");
        ok("git://[::1]:1/r", "[::1]", Some(1), "/r");
        ok("git://host/~user/r", "host", None, "/~user/r");
        for bad in [
            "git://",
            "git://host",
            "git://host/",
            "git://:9418/r",
            "git://host:0/r",
            "git://host:65536/r",
            "git://host:/r",
            "git://host:12a/r",
            "git://user@host/r",
            "git://host/r?x=1",
            "git://host/r#f",
            "git://host/white space",
            "git://-host/r",
            "git://ho_st/r",
            "git://[zz]/r",
            "git://[::1/r",
            "git://host/r\\x",
            "http://host/r",
        ] {
            assert!(Target::parse(bad.as_bytes()).is_err(), "{bad}");
        }
    }

    #[test]
    fn daemon_request_names_service_host_and_version() -> Result<(), Error> {
        let target = Target::parse(b"git://example.com:9419/r.git")?;
        assert_eq!(
            request(&target, Service::Upload, Some("version=2"))?,
            b"003cgit-upload-pack /r.git\0host=example.com:9419\0\0version=2\0".to_vec()
        );
        let target = Target::parse(b"git://example.com/r.git")?;
        assert_eq!(
            request(&target, Service::Archive, None)?,
            b"002fgit-upload-archive /r.git\0host=example.com\0".to_vec()
        );
        Ok(())
    }
}
