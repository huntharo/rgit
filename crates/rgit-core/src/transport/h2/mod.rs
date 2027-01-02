//! Pure-Rust, zero-async-runtime HTTP/2 client (RFC 9113 + RFC 7541 HPACK)
//! layered over `rustls` ALPN (`h2` / `http/1.1`) + `TcpStream`, with seamless
//! zero-extra-handshake fallback to `ureq` when an HTTPS peer selects HTTP/1.1.

pub(super) mod conn;
#[cfg(test)]
mod dst;
pub(super) mod frame;
pub(super) mod hpack;

use std::{
    collections::HashMap,
    fmt,
    io::{self, Read, Write},
    net::{TcpStream, ToSocketAddrs},
    sync::{
        Arc, Mutex, OnceLock, PoisonError,
        atomic::{AtomicUsize, Ordering},
    },
    time::{Duration, Instant},
};

use rustls::{ClientConfig, ClientConnection, RootCertStore, StreamOwned};
use rustls_pki_types::{CertificateDer, ServerName};
use rustls_platform_verifier::BuilderVerifierExt;
use ureq::{
    http::{Uri, header::HeaderMap},
    unversioned::transport::{Buffers, LazyBuffers, NextTimeout, Transport as UreqTransport},
};

use self::conn::{H2Connection, H2Error, H2Response, TlsIo};
use crate::transport::{Cancellation, Error};

/// `http.version` preference (matches Git's `HTTP/2` / `HTTP/1.1` config values).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) enum HttpVersion {
    /// Default: advertise ALPN `["h2", "http/1.1"]` on HTTPS; HTTP/1.1 on plaintext.
    #[default]
    Auto,
    /// Explicitly prefer HTTP/2 (ALPN `["h2", "http/1.1"]` on HTTPS; fallback to HTTP/1.1).
    Http2,
    /// Force HTTP/1.1 (never advertise `h2`).
    Http11,
}

impl HttpVersion {
    pub(super) fn parse(value: &[u8]) -> Option<Self> {
        match value {
            b"HTTP/2" => Some(Self::Http2),
            b"HTTP/1.1" => Some(Self::Http11),
            _ => None,
        }
    }
}

/// Shared TLS configs built from a single verifier initialization.
pub(super) struct TlsConfigs {
    pub(super) h2: Arc<ClientConfig>,
    pub(super) h1: Arc<ClientConfig>,
}

static PLATFORM_TLS: OnceLock<Result<TlsConfigs, rustls::Error>> = OnceLock::new();
static H2_CONNECTIONS_OPENED: AtomicUsize = AtomicUsize::new(0);
static H2_STREAMS_OPENED: AtomicUsize = AtomicUsize::new(0);
static H1_FALLBACKS: AtomicUsize = AtomicUsize::new(0);

/// Number of HTTP/2 TLS+ALPN connections opened in this process (diagnostic/test counter).
pub fn http2_connections_opened() -> usize {
    H2_CONNECTIONS_OPENED.load(Ordering::Relaxed)
}

/// Number of HTTP/2 streams opened in this process (diagnostic/test counter).
pub fn http2_streams_opened() -> usize {
    H2_STREAMS_OPENED.load(Ordering::Relaxed)
}

/// Number of HTTPS ALPN fallbacks to HTTP/1.1 in this process.
pub fn http1_alpn_fallbacks() -> usize {
    H1_FALLBACKS.load(Ordering::Relaxed)
}

pub(super) fn platform_tls(on_init: impl FnOnce()) -> Result<&'static TlsConfigs, rustls::Error> {
    let result = PLATFORM_TLS.get_or_init(|| {
        on_init();
        #[expect(deprecated, reason = "ring supports classical TLS key exchange only")]
        let provider = Arc::new(rustls::crypto::ring::default_provider());
        let mut cfg = ClientConfig::builder_with_provider(provider)
            .with_safe_default_protocol_versions()?
            .with_platform_verifier()?
            .with_no_client_auth();
        cfg.alpn_protocols = vec![b"h2".to_vec(), b"http/1.1".to_vec()];
        let h2 = Arc::new(cfg.clone());
        cfg.alpn_protocols = vec![b"http/1.1".to_vec()];
        let h1 = Arc::new(cfg);
        Ok(TlsConfigs { h2, h1 })
    });
    result.as_ref().map_err(Clone::clone)
}

pub(super) fn custom_tls(roots_der: &[Vec<u8>]) -> Result<TlsConfigs, rustls::Error> {
    #[expect(deprecated, reason = "ring supports classical TLS key exchange only")]
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let mut store = RootCertStore::empty();
    let certs = roots_der
        .iter()
        .map(|der| CertificateDer::from(der.as_slice()));
    let _ = store.add_parsable_certificates(certs);
    let mut cfg = ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()?
        .with_root_certificates(store)
        .with_no_client_auth();
    cfg.alpn_protocols = vec![b"h2".to_vec(), b"http/1.1".to_vec()];
    let h2 = Arc::new(cfg.clone());
    cfg.alpn_protocols = vec![b"http/1.1".to_vec()];
    let h1 = Arc::new(cfg);
    Ok(TlsConfigs { h2, h1 })
}

/// Dial TCP with `connect_timeout` and `TCP_NODELAY`.
/// Single socket-creation seam so TCP congestion control / quickack compose cleanly.
pub(super) fn connect_tcp(
    host: &str,
    port: u16,
    connect_timeout: Duration,
) -> io::Result<TcpStream> {
    let bare_host = host.trim_start_matches('[').trim_end_matches(']');
    let addrs: Vec<_> = (bare_host, port).to_socket_addrs()?.collect();
    if addrs.is_empty() {
        return Err(io::Error::new(
            io::ErrorKind::AddrNotAvailable,
            "host resolved to no addresses",
        ));
    }
    let deadline = Instant::now() + connect_timeout;
    let mut last_err = None;
    for addr in addrs {
        let rem = deadline.saturating_duration_since(Instant::now());
        if rem.is_zero() {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "TCP connect timed out",
            ));
        }
        match TcpStream::connect_timeout(&addr, rem) {
            Ok(stream) => {
                let _ = stream.set_nodelay(true);
                return Ok(stream);
            }
            Err(err) => last_err = Some(err),
        }
    }
    Err(last_err.unwrap_or_else(|| io::Error::other("TCP connect failed")))
}

/// Complete a blocking TLS handshake with ALPN `["h2", "http/1.1"]`.
pub(super) enum DialedTls {
    H2(TcpStream, ClientConnection),
    Http11(StreamOwned<ClientConnection, TcpStream>),
}

pub(super) fn dial_tls(
    host: &str,
    port: u16,
    tls_config: Arc<ClientConfig>,
    connect_timeout: Duration,
) -> Result<DialedTls, ureq::Error> {
    let mut tcp = connect_tcp(host, port, connect_timeout).map_err(ureq::Error::Io)?;
    tcp.set_read_timeout(Some(connect_timeout))
        .map_err(ureq::Error::Io)?;
    tcp.set_write_timeout(Some(connect_timeout))
        .map_err(ureq::Error::Io)?;

    let bare_host = host.trim_start_matches('[').trim_end_matches(']');
    let server_name = ServerName::try_from(bare_host.to_owned())
        .map_err(|_| ureq::Error::Tls("invalid TLS server name"))?;
    let mut tls = ClientConnection::new(tls_config, server_name).map_err(ureq::Error::Rustls)?;
    while tls.is_handshaking() {
        tls.complete_io(&mut tcp).map_err(ureq::Error::Io)?;
    }
    if tls.alpn_protocol() == Some(b"h2") {
        Ok(DialedTls::H2(tcp, tls))
    } else {
        Ok(DialedTls::Http11(StreamOwned::new(tls, tcp)))
    }
}

/// Wraps an already-handshaken `rustls::StreamOwned<ClientConnection, TcpStream>`
/// as a `ureq::unversioned::transport::Transport` so HTTPS peers that negotiate
/// `http/1.1` via ALPN incur **zero** extra TLS handshakes.
pub(super) struct PreconnectedTlsTransport {
    buffers: LazyBuffers,
    stream: StreamOwned<ClientConnection, TcpStream>,
    open: bool,
}

impl PreconnectedTlsTransport {
    pub(super) fn new(stream: StreamOwned<ClientConnection, TcpStream>) -> Self {
        Self {
            buffers: LazyBuffers::new(16 * 1024, 64 * 1024),
            stream,
            open: true,
        }
    }

    fn apply_timeout(&self, timeout: NextTimeout) {
        let dur = (!timeout.after.is_not_happening() && !timeout.after.is_zero())
            .then_some(*timeout.after);
        let _ = self.stream.get_ref().set_read_timeout(dur);
        let _ = self.stream.get_ref().set_write_timeout(dur);
    }
}

impl fmt::Debug for PreconnectedTlsTransport {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PreconnectedTlsTransport").finish()
    }
}

impl UreqTransport for PreconnectedTlsTransport {
    fn buffers(&mut self) -> &mut dyn Buffers {
        &mut self.buffers
    }

    fn transmit_output(&mut self, amount: usize, timeout: NextTimeout) -> Result<(), ureq::Error> {
        self.apply_timeout(timeout);
        let output = &self.buffers.output()[..amount];
        self.stream.write_all(output).map_err(ureq::Error::Io)?;
        self.stream.flush().map_err(ureq::Error::Io)?;
        Ok(())
    }

    fn await_input(&mut self, timeout: NextTimeout) -> Result<bool, ureq::Error> {
        self.apply_timeout(timeout);
        let input = self.buffers.input_append_buf();
        match self.stream.read(input) {
            Ok(0) => {
                self.open = false;
                Ok(false)
            }
            Ok(n) => {
                self.buffers.input_appended(n);
                Ok(true)
            }
            Err(err) => {
                self.open = false;
                Err(ureq::Error::Io(err))
            }
        }
    }

    fn is_open(&mut self) -> bool {
        self.open
    }

    fn is_tls(&self) -> bool {
        true
    }
}

type OriginKey = (String, u16);
type DialLockMap = HashMap<OriginKey, Arc<Mutex<()>>>;

/// Origin-keyed HTTP/2 connection pool + negative ALPN cache for HTTP/1.1-only peers,
/// with per-origin single-flight dialing so parallel workers (e.g. bundle-uri range fetches)
/// coalesce onto a single TLS handshake.
#[derive(Default)]
pub(super) struct H2Pool {
    entries: Mutex<HashMap<OriginKey, PoolEntry>>,
    dial_locks: Mutex<DialLockMap>,
}

enum PoolEntry {
    H2(Vec<Arc<H2Connection>>),
    H1Only(Instant),
}

const H1_CACHE_TTL: Duration = Duration::from_secs(300);

pub(super) enum PoolOutcome {
    H2(H2Response),
    /// Peer negotiated HTTP/1.1 (with the already-handshaken TLS stream when available).
    FallbackHttp11(Option<Box<StreamOwned<ClientConnection, TcpStream>>>),
}

impl H2Pool {
    pub(super) fn new() -> Self {
        Self::default()
    }

    fn dial_lock(&self, key: &OriginKey) -> Arc<Mutex<()>> {
        let mut locks = self
            .dial_locks
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if locks.len() > 64 {
            locks.retain(|k, v| k == key || Arc::strong_count(v) > 1);
        }
        Arc::clone(
            locks
                .entry(key.clone())
                .or_insert_with(|| Arc::new(Mutex::new(()))),
        )
    }

    fn take_h2_conn(&self, key: &(String, u16)) -> Option<Result<Arc<H2Connection>, ()>> {
        let mut map = self.entries.lock().unwrap_or_else(PoisonError::into_inner);
        match map.get_mut(key) {
            Some(PoolEntry::H1Only(since)) => {
                if since.elapsed() < H1_CACHE_TTL {
                    Some(Err(()))
                } else {
                    map.remove(key);
                    None
                }
            }
            Some(PoolEntry::H2(conns)) => {
                conns.retain(|c| c.is_usable());
                conns.first().cloned().map(Ok)
            }
            None => None,
        }
    }

    fn store_h2_conn(&self, key: (String, u16), conn: Arc<H2Connection>) {
        let mut map = self.entries.lock().unwrap_or_else(PoisonError::into_inner);
        match map.get_mut(&key) {
            Some(PoolEntry::H2(conns)) => {
                conns.retain(|c| c.is_usable());
                conns.push(conn);
            }
            _ => {
                map.insert(key, PoolEntry::H2(vec![conn]));
            }
        }
    }

    fn evict_conn(&self, key: &(String, u16), bad: &Arc<H2Connection>) {
        let mut map = self.entries.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(PoolEntry::H2(conns)) = map.get_mut(key) {
            conns.retain(|c| !Arc::ptr_eq(c, bad) && c.is_usable());
        }
    }

    fn mark_h1_only(&self, key: (String, u16)) {
        H1_FALLBACKS.fetch_add(1, Ordering::Relaxed);
        let mut map = self.entries.lock().unwrap_or_else(PoisonError::into_inner);
        map.insert(key, PoolEntry::H1Only(Instant::now()));
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn request(
        &self,
        method: &str,
        uri: &Uri,
        headers: &HeaderMap,
        body: Option<&[u8]>,
        user_agent: &str,
        tls_config: impl Fn() -> Result<Arc<ClientConfig>, rustls::Error>,
        cancel: &Cancellation,
        connect_timeout: Duration,
        read_timeout: Duration,
        global_timeout: Duration,
    ) -> Result<PoolOutcome, Error> {
        let authority = uri
            .authority()
            .ok_or(rgit_kernel::transport::Refusal::InvalidUrl)?;
        let host = authority.host().to_ascii_lowercase();
        let port = authority.port_u16().unwrap_or(443);
        let key = (host.clone(), port);
        let authority_header = if port == 443 {
            host.clone()
        } else {
            format!("{host}:{port}")
        };
        let path = uri.path_and_query().map_or("/", |pq| pq.as_str());

        for attempt in 0..2 {
            cancel.check()?;
            let existing = if attempt == 0 {
                match self.take_h2_conn(&key) {
                    Some(Err(())) => return Ok(PoolOutcome::FallbackHttp11(None)),
                    Some(Ok(conn)) => Some(conn),
                    None => None,
                }
            } else {
                None
            };

            let conn = if let Some(conn) = existing {
                conn
            } else {
                let lock = self.dial_lock(&key);
                let _dial_guard = lock.lock().unwrap_or_else(PoisonError::into_inner);
                cancel.check()?;
                // Re-check after acquiring the per-origin dial lock so concurrent workers
                // share the single TLS handshake opened by the leader.
                if attempt == 0 {
                    match self.take_h2_conn(&key) {
                        Some(Err(())) => return Ok(PoolOutcome::FallbackHttp11(None)),
                        Some(Ok(conn)) => conn,
                        None => {
                            let cfg = tls_config()
                                .map_err(|e| Error::Http(Box::new(ureq::Error::Rustls(e))))?;
                            match dial_tls(&host, port, cfg, connect_timeout)? {
                                DialedTls::H2(tcp, tls) => {
                                    let io = TlsIo::new(tcp, tls)?;
                                    let conn = H2Connection::start(io);
                                    H2_CONNECTIONS_OPENED.fetch_add(1, Ordering::Relaxed);
                                    self.store_h2_conn(key.clone(), Arc::clone(&conn));
                                    conn
                                }
                                DialedTls::Http11(stream) => {
                                    self.mark_h1_only(key);
                                    return Ok(PoolOutcome::FallbackHttp11(Some(Box::new(stream))));
                                }
                            }
                        }
                    }
                } else {
                    let cfg =
                        tls_config().map_err(|e| Error::Http(Box::new(ureq::Error::Rustls(e))))?;
                    match dial_tls(&host, port, cfg, connect_timeout)? {
                        DialedTls::H2(tcp, tls) => {
                            let io = TlsIo::new(tcp, tls)?;
                            let conn = H2Connection::start(io);
                            H2_CONNECTIONS_OPENED.fetch_add(1, Ordering::Relaxed);
                            self.store_h2_conn(key.clone(), Arc::clone(&conn));
                            conn
                        }
                        DialedTls::Http11(stream) => {
                            self.mark_h1_only(key);
                            return Ok(PoolOutcome::FallbackHttp11(Some(Box::new(stream))));
                        }
                    }
                }
            };

            H2_STREAMS_OPENED.fetch_add(1, Ordering::Relaxed);
            match conn.request(
                method,
                "https",
                &authority_header,
                path,
                headers,
                body.map(<[u8]>::to_vec),
                user_agent,
                cancel,
                read_timeout,
                global_timeout,
            ) {
                Ok(resp) => return Ok(PoolOutcome::H2(resp)),
                Err(H2Error::Retryable(_)) if attempt == 0 => {
                    self.evict_conn(&key, &conn);
                    continue;
                }
                Err(H2Error::Http11Required) => {
                    self.evict_conn(&key, &conn);
                    self.mark_h1_only(key);
                    return Ok(PoolOutcome::FallbackHttp11(None));
                }
                Err(H2Error::Cancelled) => return Err(Error::Cancelled),
                Err(H2Error::Protocol(msg) | H2Error::Retryable(msg)) => {
                    self.evict_conn(&key, &conn);
                    return Err(Error::Protocol(msg));
                }
                Err(H2Error::Io(io_err)) => {
                    self.evict_conn(&key, &conn);
                    return Err(Error::Http(Box::new(ureq::Error::Io(io_err))));
                }
            }
        }
        Err(Error::Protocol("HTTP/2 request exhausted retries"))
    }
}
