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
    net::{IpAddr, SocketAddr, TcpStream, ToSocketAddrs},
    sync::{
        Arc, Mutex, OnceLock, PoisonError, Weak,
        atomic::{AtomicUsize, Ordering},
        mpsc,
    },
    thread,
    time::{Duration, Instant},
};

use rustls::{ClientConfig, ClientConnection, RootCertStore, StreamOwned};
use rustls_pki_types::{CertificateDer, ServerName};
use rustls_platform_verifier::BuilderVerifierExt;
use ureq::{
    http::{Uri, header::HeaderMap},
    unversioned::transport::{Buffers, LazyBuffers, NextTimeout, Transport as UreqTransport},
};

use self::conn::{ExitCallback, H2Connection, H2Error, H2Response, TlsIo};
use crate::transport::{
    Cancellation, Error,
    client::{HttpCongestionControl, apply_tcp_congestion, record_tcp_connect},
};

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
pub(super) static H2_STREAMS_OPENED: AtomicUsize = AtomicUsize::new(0);
static H1_FALLBACKS: AtomicUsize = AtomicUsize::new(0);

/// Number of HTTP/2 TLS+ALPN connections opened in this process (diagnostic/test counter).
pub fn http2_connections_opened() -> usize {
    H2_CONNECTIONS_OPENED.load(Ordering::Relaxed)
}

/// Number of HTTP/2 streams actually opened on the wire in this process.
pub fn http2_streams_opened() -> usize {
    H2_STREAMS_OPENED.load(Ordering::Relaxed)
}

/// Number of HTTPS TLS ALPN negotiations that selected HTTP/1.1 instead of `h2`.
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

/// Resolve host addresses within `deadline` without letting blocking `getaddrinfo`
/// exceed the configured timeout. Literal IP addresses bypass thread spawning entirely.
fn resolve_addrs_bounded(host: &str, port: u16, deadline: Instant) -> io::Result<Vec<SocketAddr>> {
    let bare_host = host.trim_start_matches('[').trim_end_matches(']');
    if let Ok(ip) = bare_host.parse::<IpAddr>() {
        return Ok(vec![SocketAddr::new(ip, port)]);
    }
    let rem = deadline.saturating_duration_since(Instant::now());
    if rem.is_zero() {
        return Err(io::Error::new(
            io::ErrorKind::TimedOut,
            "DNS resolution timed out",
        ));
    }
    let owned_host = bare_host.to_owned();
    let (tx, rx) = mpsc::channel();
    thread::Builder::new()
        .name("rgit-dns".into())
        .spawn(move || {
            let res = (owned_host.as_str(), port)
                .to_socket_addrs()
                .map(|iter| iter.collect::<Vec<_>>());
            let _ = tx.send(res);
        })?;
    match rx.recv_timeout(rem) {
        Ok(Ok(addrs)) if addrs.is_empty() => Err(io::Error::new(
            io::ErrorKind::AddrNotAvailable,
            "host resolved to no addresses",
        )),
        Ok(Ok(addrs)) => Ok(addrs),
        Ok(Err(err)) => Err(err),
        Err(_) => Err(io::Error::new(
            io::ErrorKind::TimedOut,
            "DNS resolution timed out",
        )),
    }
}

/// Dial TCP across pre-resolved addresses within `deadline`, enable `TCP_NODELAY`,
/// and apply best-effort TCP congestion control (`rgit.httpCongestionControl`).
/// Single socket-creation seam so TCP congestion control / quickack compose cleanly.
pub(super) fn connect_tcp_addrs(
    addrs: &[SocketAddr],
    deadline: Instant,
    congestion: &HttpCongestionControl,
) -> io::Result<TcpStream> {
    if addrs.is_empty() {
        return Err(io::Error::new(
            io::ErrorKind::AddrNotAvailable,
            "host resolved to no addresses",
        ));
    }
    let mut last_err = None;
    for &addr in addrs {
        let rem = deadline.saturating_duration_since(Instant::now());
        if rem.is_zero() {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "TCP connect timed out",
            ));
        }
        match TcpStream::connect_timeout(&addr, rem) {
            Ok(stream) => {
                record_tcp_connect();
                let _ = stream.set_nodelay(true);
                let _ = apply_tcp_congestion(&stream, congestion);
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

pub(super) fn dial_tls_addrs(
    host: &str,
    addrs: &[SocketAddr],
    tls_config: Arc<ClientConfig>,
    congestion: &HttpCongestionControl,
    deadline: Instant,
) -> Result<DialedTls, ureq::Error> {
    let mut tcp = connect_tcp_addrs(addrs, deadline, congestion).map_err(ureq::Error::Io)?;
    let bare_host = host.trim_start_matches('[').trim_end_matches(']');
    let server_name = ServerName::try_from(bare_host.to_owned())
        .map_err(|_| ureq::Error::Tls("invalid TLS server name"))?;
    let mut tls = ClientConnection::new(tls_config, server_name).map_err(ureq::Error::Rustls)?;
    while tls.is_handshaking() {
        let rem = deadline.saturating_duration_since(Instant::now());
        if rem.is_zero() {
            return Err(ureq::Error::Io(io::Error::new(
                io::ErrorKind::TimedOut,
                "TLS handshake timed out",
            )));
        }
        tcp.set_read_timeout(Some(rem)).map_err(ureq::Error::Io)?;
        tcp.set_write_timeout(Some(rem)).map_err(ureq::Error::Io)?;
        tls.complete_io(&mut tcp).map_err(ureq::Error::Io)?;
    }
    if tls.alpn_protocol() == Some(b"h2") {
        Ok(DialedTls::H2(tcp, tls))
    } else {
        Ok(DialedTls::Http11(StreamOwned::new(tls, tcp)))
    }
}

pub(super) fn dial_tls(
    host: &str,
    port: u16,
    tls_config: Arc<ClientConfig>,
    congestion: &HttpCongestionControl,
    deadline: Instant,
) -> Result<DialedTls, ureq::Error> {
    let addrs = resolve_addrs_bounded(host, port, deadline).map_err(ureq::Error::Io)?;
    dial_tls_addrs(host, &addrs, tls_config, congestion, deadline)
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

    fn apply_write_timeout(&self, timeout: NextTimeout) -> Result<NextTimeout, ureq::Error> {
        let t = timeout.for_write();
        if t.after.is_zero() {
            return Err(ureq::Error::Timeout(t.reason));
        }
        let dur = (!t.after.is_not_happening()).then_some(*t.after);
        self.stream
            .get_ref()
            .set_write_timeout(dur)
            .map_err(ureq::Error::Io)?;
        Ok(t)
    }

    fn apply_read_timeout(&self, timeout: NextTimeout) -> Result<NextTimeout, ureq::Error> {
        let t = timeout.for_read();
        if t.after.is_zero() {
            return Err(ureq::Error::Timeout(t.reason));
        }
        let dur = (!t.after.is_not_happening()).then_some(*t.after);
        self.stream
            .get_ref()
            .set_read_timeout(dur)
            .map_err(ureq::Error::Io)?;
        Ok(t)
    }
}

impl fmt::Debug for PreconnectedTlsTransport {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PreconnectedTlsTransport").finish()
    }
}

/// Nonblocking TCP liveness probe matching `ureq`'s pooled socket check: an idle
/// keep-alive connection must return `WouldBlock` on `peek`; EOF (`Ok(0)`), unexpected
/// bytes (`Ok(>0)` such as a TLS `close_notify` alert), or socket errors mark it closed.
fn probe_tcp_open(tcp: &TcpStream) -> bool {
    if tcp.set_nonblocking(true).is_err() {
        return false;
    }
    let mut byte = [0u8; 1];
    let alive = matches!(
        tcp.peek(&mut byte),
        Err(err) if err.kind() == io::ErrorKind::WouldBlock
    );
    if tcp.set_nonblocking(false).is_err() {
        return false;
    }
    alive
}

impl UreqTransport for PreconnectedTlsTransport {
    fn buffers(&mut self) -> &mut dyn Buffers {
        &mut self.buffers
    }

    fn transmit_output(&mut self, amount: usize, timeout: NextTimeout) -> Result<(), ureq::Error> {
        let t = self.apply_write_timeout(timeout)?;
        let output = &self.buffers.output()[..amount];
        let map_err = |err: io::Error| {
            if matches!(
                err.kind(),
                io::ErrorKind::TimedOut | io::ErrorKind::WouldBlock
            ) {
                ureq::Error::Timeout(t.reason)
            } else {
                ureq::Error::Io(err)
            }
        };
        if let Err(err) = self.stream.write_all(output) {
            self.open = false;
            return Err(map_err(err));
        }
        if let Err(err) = self.stream.flush() {
            self.open = false;
            return Err(map_err(err));
        }
        Ok(())
    }

    fn await_input(&mut self, timeout: NextTimeout) -> Result<bool, ureq::Error> {
        let t = self.apply_read_timeout(timeout)?;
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
            Err(err)
                if matches!(
                    err.kind(),
                    io::ErrorKind::TimedOut | io::ErrorKind::WouldBlock
                ) =>
            {
                self.open = false;
                Err(ureq::Error::Timeout(t.reason))
            }
            Err(err) => {
                self.open = false;
                Err(ureq::Error::Io(err))
            }
        }
    }

    fn is_open(&mut self) -> bool {
        if !self.open {
            return false;
        }
        if !probe_tcp_open(self.stream.get_ref()) {
            self.open = false;
            return false;
        }
        true
    }

    fn is_tls(&self) -> bool {
        true
    }
}

type OriginKey = (String, u16);
type DialLockMap = HashMap<OriginKey, Arc<Mutex<()>>>;

/// Origin-keyed HTTP/2 connection pool + negative ALPN cache for HTTP/1.1-only peers,
/// with per-origin single-flight dialing and automatic cross-origin reclamation.
pub(super) struct H2Pool {
    entries: Arc<Mutex<HashMap<OriginKey, PoolEntry>>>,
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
        Self {
            entries: Arc::new(Mutex::new(HashMap::new())),
            dial_locks: Mutex::new(HashMap::new()),
        }
    }

    fn prune_entries(map: &mut HashMap<OriginKey, PoolEntry>) {
        map.retain(|_, entry| match entry {
            PoolEntry::H1Only(since) => since.elapsed() < H1_CACHE_TTL,
            PoolEntry::H2(conns) => {
                conns.retain(|c| c.is_usable());
                !conns.is_empty()
            }
        });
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

    fn take_h2_conn(
        &self,
        key: &OriginKey,
        exclude: Option<&Arc<H2Connection>>,
    ) -> Option<Result<Arc<H2Connection>, ()>> {
        let mut map = self.entries.lock().unwrap_or_else(PoisonError::into_inner);
        if map.len() > 16 {
            Self::prune_entries(&mut map);
        }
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
                let found = conns
                    .iter()
                    .find(|c| exclude.is_none_or(|bad| !Arc::ptr_eq(c, bad)))
                    .cloned();
                if conns.is_empty() {
                    map.remove(key);
                }
                found.map(Ok)
            }
            None => None,
        }
    }

    fn store_h2_conn(&self, key: OriginKey, conn: Arc<H2Connection>) {
        let mut map = self.entries.lock().unwrap_or_else(PoisonError::into_inner);
        Self::prune_entries(&mut map);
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

    fn evict_conn(&self, key: &OriginKey, bad: &Arc<H2Connection>) {
        let mut map = self.entries.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(PoolEntry::H2(conns)) = map.get_mut(key) {
            conns.retain(|c| !Arc::ptr_eq(c, bad) && c.is_usable());
            if conns.is_empty() {
                map.remove(key);
            }
        }
    }

    fn mark_h1_only(&self, key: OriginKey, from_alpn: bool) {
        if from_alpn {
            H1_FALLBACKS.fetch_add(1, Ordering::Relaxed);
        }
        let mut map = self.entries.lock().unwrap_or_else(PoisonError::into_inner);
        Self::prune_entries(&mut map);
        map.insert(key, PoolEntry::H1Only(Instant::now()));
    }

    fn exit_reclaim_callback(&self, key: OriginKey) -> ExitCallback {
        let weak_entries: Weak<Mutex<HashMap<OriginKey, PoolEntry>>> =
            Arc::downgrade(&self.entries);
        Arc::new(move || {
            if let Some(entries) = weak_entries.upgrade() {
                let mut map = entries.lock().unwrap_or_else(PoisonError::into_inner);
                if let Some(PoolEntry::H2(conns)) = map.get_mut(&key) {
                    conns.retain(|c| c.is_usable());
                    if conns.is_empty() {
                        map.remove(&key);
                    }
                }
            }
        })
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn request(
        &self,
        method: &str,
        uri: &Uri,
        headers: &HeaderMap,
        body: Option<Arc<Vec<u8>>>,
        idempotent: bool,
        user_agent: &str,
        tls_config: impl Fn() -> Result<Arc<ClientConfig>, rustls::Error>,
        congestion: &HttpCongestionControl,
        cancel: &Cancellation,
        connect_timeout: Duration,
        read_timeout: Duration,
        global_deadline: Instant,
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
        let mut failed_conn: Option<Arc<H2Connection>> = None;

        for attempt in 0..2 {
            cancel.check()?;
            if Instant::now() >= global_deadline {
                return Err(Error::Http(Box::new(ureq::Error::Io(io::Error::new(
                    io::ErrorKind::TimedOut,
                    "HTTP/2 global timeout exceeded",
                )))));
            }
            let existing = match self.take_h2_conn(&key, failed_conn.as_ref()) {
                Some(Err(())) => return Ok(PoolOutcome::FallbackHttp11(None)),
                Some(Ok(conn)) => Some(conn),
                None => None,
            };

            let conn = if let Some(conn) = existing {
                conn
            } else {
                let lock = self.dial_lock(&key);
                let _dial_guard = lock.lock().unwrap_or_else(PoisonError::into_inner);
                cancel.check()?;
                // Re-check under the dial lock on BOTH attempts so concurrent workers
                // retrying after a shared GOAWAY coalesce onto a single replacement handshake.
                match self.take_h2_conn(&key, failed_conn.as_ref()) {
                    Some(Err(())) => return Ok(PoolOutcome::FallbackHttp11(None)),
                    Some(Ok(conn)) => conn,
                    None => {
                        let cfg = tls_config()
                            .map_err(|e| Error::Http(Box::new(ureq::Error::Rustls(e))))?;
                        let dial_deadline = Instant::now()
                            .checked_add(connect_timeout)
                            .unwrap_or(global_deadline)
                            .min(global_deadline);
                        match dial_tls(&host, port, cfg, congestion, dial_deadline)? {
                            DialedTls::H2(tcp, tls) => {
                                let io = TlsIo::new(tcp, tls)?;
                                let on_exit = self.exit_reclaim_callback(key.clone());
                                let conn = H2Connection::start(io, Some(on_exit))?;
                                H2_CONNECTIONS_OPENED.fetch_add(1, Ordering::Relaxed);
                                self.store_h2_conn(key.clone(), Arc::clone(&conn));
                                conn
                            }
                            DialedTls::Http11(stream) => {
                                self.mark_h1_only(key, true);
                                return Ok(PoolOutcome::FallbackHttp11(Some(Box::new(stream))));
                            }
                        }
                    }
                }
            };

            match conn.request(
                method,
                "https",
                &authority_header,
                path,
                headers,
                body.clone(),
                user_agent,
                cancel,
                read_timeout,
                global_deadline,
            ) {
                Ok(resp) => return Ok(PoolOutcome::H2(resp)),
                Err(H2Error::Unprocessed(_)) if attempt == 0 => {
                    self.evict_conn(&key, &conn);
                    failed_conn = Some(conn);
                    continue;
                }
                Err(H2Error::AmbiguousDisconnect(_)) if attempt == 0 && idempotent => {
                    self.evict_conn(&key, &conn);
                    failed_conn = Some(conn);
                    continue;
                }
                Err(H2Error::AmbiguousDisconnect(msg)) => {
                    self.evict_conn(&key, &conn);
                    return Err(Error::Http(Box::new(ureq::Error::Io(io::Error::new(
                        io::ErrorKind::UnexpectedEof,
                        msg,
                    )))));
                }
                Err(H2Error::Http11Required) => {
                    self.evict_conn(&key, &conn);
                    self.mark_h1_only(key, false);
                    return Ok(PoolOutcome::FallbackHttp11(None));
                }
                Err(H2Error::Cancelled) => return Err(Error::Cancelled),
                Err(H2Error::Protocol(msg) | H2Error::Unprocessed(msg)) => {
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
