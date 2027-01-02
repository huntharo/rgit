//! End-to-end TLS + ALPN HTTP/2 Smart HTTP v2 and bundle-uri differential tests
//! against black-box C Git (`git http-backend`), verifying SHA-1 and SHA-256 parity,
//! single-TLS-handshake multiplexing, `http.version` config, ALPN HTTP/1.1 fallback,
//! and transport security invariants.
#![allow(clippy::unwrap_used)]

use std::{
    collections::HashMap,
    fs,
    io::{BufRead, BufReader, Read, Write},
    net::{TcpListener, TcpStream},
    path::{Path, PathBuf},
    process::Stdio,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
    thread::{self, JoinHandle},
    time::Duration,
};

use rgit_core::transport::{self, Error, Options};

use crate::support::{Result, fixture, git, git_command};

const TEST_CA: &[u8] = include_bytes!("transport_fixtures/test-ca.der");
const TEST_LEAF: &[u8] = include_bytes!("transport_fixtures/test-loopback.der");
const TEST_KEY: &[u8] = include_bytes!("transport_fixtures/test-loopback.pkcs8");

const H2_PREFACE: &[u8; 24] = b"PRI * HTTP/2.0\r\n\r\nSM\r\n\r\n";

struct H2ServerMetrics {
    tls_accepts: AtomicUsize,
    h2_conns: AtomicUsize,
    h1_conns: AtomicUsize,
    h2_streams: AtomicUsize,
    h1_requests: AtomicUsize,
    saw_never_indexed_auth: AtomicBool,
    max_receive_pack_post_bytes: AtomicUsize,
    /// `(conn_id, start, end)` recorded for every `/seed.bundle` Range GET.
    bundle_ranges: Mutex<Vec<(usize, usize, usize)>>,
    /// Number of overlapping bundle Range GETs buffered simultaneously on one H2 connection.
    peak_concurrent_bundle_ranges: AtomicUsize,
}

impl Default for H2ServerMetrics {
    fn default() -> Self {
        Self {
            tls_accepts: AtomicUsize::new(0),
            h2_conns: AtomicUsize::new(0),
            h1_conns: AtomicUsize::new(0),
            h2_streams: AtomicUsize::new(0),
            h1_requests: AtomicUsize::new(0),
            saw_never_indexed_auth: AtomicBool::new(false),
            max_receive_pack_post_bytes: AtomicUsize::new(0),
            bundle_ranges: Mutex::new(Vec::new()),
            peak_concurrent_bundle_ranges: AtomicUsize::new(0),
        }
    }
}

struct BundleSpec {
    path: String,
    bytes: Vec<u8>,
    redirect: bool,
    /// Wait for this many overlapping range GET streams on the same H2 connection
    /// before answering them, proving true HTTP/2 stream multiplexing!
    overlap_gate: usize,
}

struct H2TestServer {
    url: String,
    origin: String,
    metrics: Arc<H2ServerMetrics>,
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl H2TestServer {
    fn start(
        root: &Path,
        alpn: Vec<Vec<u8>>,
        bundle: Option<BundleSpec>,
        redirect_from: Option<String>,
    ) -> Result<Self> {
        use rustls::pki_types::{CertificateDer, PrivatePkcs8KeyDer};
        #[expect(deprecated, reason = "test fixture matches client ring provider")]
        let provider = rustls::crypto::ring::default_provider();
        let mut config = rustls::ServerConfig::builder_with_provider(Arc::new(provider))
            .with_safe_default_protocol_versions()?
            .with_no_client_auth()
            .with_single_cert(
                vec![CertificateDer::from(TEST_LEAF)],
                PrivatePkcs8KeyDer::from(TEST_KEY).into(),
            )?;
        config.alpn_protocols = alpn;
        let tls = Arc::new(config);

        let listener = TcpListener::bind(("127.0.0.1", 0))?;
        listener.set_nonblocking(true)?;
        let addr = listener.local_addr()?;
        let origin = format!("https://{addr}");
        let url = format!("{origin}/server.git");
        let metrics = Arc::new(H2ServerMetrics::default());
        let stop = Arc::new(AtomicBool::new(false));
        let bundle = Arc::new(bundle);
        let redirect_from = Arc::new(redirect_from);
        let root = root.to_path_buf();

        let thread = thread::spawn({
            let metrics = Arc::clone(&metrics);
            let stop = Arc::clone(&stop);
            move || {
                let mut workers = Vec::new();
                while !stop.load(Ordering::Acquire) {
                    match listener.accept() {
                        Ok((socket, _)) => {
                            let tls = Arc::clone(&tls);
                            let metrics = Arc::clone(&metrics);
                            let root = root.clone();
                            let bundle = Arc::clone(&bundle);
                            let redirect_from = Arc::clone(&redirect_from);
                            let stop = Arc::clone(&stop);
                            workers.push(thread::spawn(move || {
                                let _ = handle_conn(
                                    socket,
                                    tls,
                                    metrics,
                                    root,
                                    bundle,
                                    redirect_from,
                                    stop,
                                );
                            }));
                        }
                        Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                            thread::sleep(Duration::from_millis(2));
                        }
                        Err(_) => break,
                    }
                }
                for w in workers {
                    let _ = w.join();
                }
            }
        });

        Ok(Self {
            url,
            origin,
            metrics,
            stop,
            thread: Some(thread),
        })
    }

    fn finish(mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

impl Drop for H2TestServer {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

fn handle_conn(
    mut socket: TcpStream,
    tls: Arc<rustls::ServerConfig>,
    metrics: Arc<H2ServerMetrics>,
    root: PathBuf,
    bundle: Arc<Option<BundleSpec>>,
    redirect_from: Arc<Option<String>>,
    stop: Arc<AtomicBool>,
) -> Result {
    socket.set_nonblocking(false)?;
    socket.set_nodelay(true)?;
    socket.set_read_timeout(Some(Duration::from_secs(10)))?;
    socket.set_write_timeout(Some(Duration::from_secs(10)))?;
    metrics.tls_accepts.fetch_add(1, Ordering::SeqCst);

    let mut conn = rustls::ServerConnection::new(tls)?;
    if conn.complete_io(&mut socket).is_err() {
        return Ok(());
    }
    let negotiated_h2 = conn.alpn_protocol() == Some(b"h2");
    let mut stream = rustls::StreamOwned::new(conn, socket);
    if negotiated_h2 {
        let conn_id = metrics.h2_conns.fetch_add(1, Ordering::SeqCst) + 1;
        serve_h2(
            conn_id,
            &mut stream,
            &metrics,
            &root,
            &bundle,
            &redirect_from,
            &stop,
        )?;
    } else {
        metrics.h1_conns.fetch_add(1, Ordering::SeqCst);
        serve_h1(&mut stream, &metrics, &root, &bundle, &redirect_from)?;
    }
    stream.conn.send_close_notify();
    let _ = stream.flush();
    Ok(())
}

fn write_h2_frame(out: &mut impl Write, kind: u8, flags: u8, sid: u32, payload: &[u8]) -> Result {
    let len = payload.len() as u32;
    let sid_b = (sid & 0x7fff_ffff).to_be_bytes();
    let hdr = [
        ((len >> 16) & 0xff) as u8,
        ((len >> 8) & 0xff) as u8,
        (len & 0xff) as u8,
        kind,
        flags,
        sid_b[0],
        sid_b[1],
        sid_b[2],
        sid_b[3],
    ];
    out.write_all(&hdr)?;
    out.write_all(payload)?;
    Ok(())
}

fn encode_hpack_str(out: &mut Vec<u8>, bytes: &[u8]) {
    let mut v = bytes.len();
    if v < 127 {
        out.push(v as u8);
    } else {
        out.push(127);
        v -= 127;
        while v >= 128 {
            out.push(((v & 0x7f) as u8) | 0x80);
            v >>= 7;
        }
        out.push(v as u8);
    }
    out.extend_from_slice(bytes);
}

fn encode_h2_resp_headers(status: u16, headers: &[(String, String)]) -> Vec<u8> {
    let mut out = Vec::new();
    // Literal without indexing for `:status` (static index 8).
    out.push(0x08);
    encode_hpack_str(&mut out, status.to_string().as_bytes());
    for (k, v) in headers {
        out.push(0x00);
        encode_hpack_str(&mut out, k.to_ascii_lowercase().as_bytes());
        encode_hpack_str(&mut out, v.as_bytes());
    }
    out
}

/// Minimal HPACK decoder for the test server (decodes client's static-indexed,
/// literal-without-indexing, and never-indexed headers).
fn decode_client_hpack(src: &[u8], saw_never_indexed_auth: &AtomicBool) -> Vec<(String, String)> {
    const STATIC: &[(&str, &str)] = &[
        (":authority", ""),
        (":method", "GET"),
        (":method", "POST"),
        (":path", "/"),
        (":path", "/index.html"),
        (":scheme", "http"),
        (":scheme", "https"),
        (":status", "200"),
        (":status", "204"),
        (":status", "206"),
        (":status", "304"),
        (":status", "400"),
        (":status", "404"),
        (":status", "500"),
        ("accept-charset", ""),
        ("accept-encoding", "gzip, deflate"),
        ("accept-language", ""),
        ("accept-ranges", ""),
        ("accept", ""),
        ("access-control-allow-origin", ""),
        ("age", ""),
        ("allow", ""),
        ("authorization", ""),
        ("cache-control", ""),
        ("content-disposition", ""),
        ("content-encoding", ""),
        ("content-language", ""),
        ("content-length", ""),
        ("content-location", ""),
        ("content-range", ""),
        ("content-type", ""),
        ("cookie", ""),
        ("date", ""),
        ("etag", ""),
        ("expect", ""),
        ("expires", ""),
        ("from", ""),
        ("host", ""),
        ("if-match", ""),
        ("if-modified-since", ""),
        ("if-none-match", ""),
        ("if-range", ""),
        ("if-unmodified-since", ""),
        ("last-modified", ""),
        ("link", ""),
        ("location", ""),
        ("max-forwards", ""),
        ("proxy-authenticate", ""),
        ("proxy-authorization", ""),
        ("range", ""),
        ("referer", ""),
        ("refresh", ""),
        ("retry-after", ""),
        ("server", ""),
        ("set-cookie", ""),
        ("strict-transport-security", ""),
        ("transfer-encoding", ""),
        ("user-agent", ""),
        ("vary", ""),
        ("via", ""),
        ("www-authenticate", ""),
    ];
    fn read_int(src: &[u8], pos: &mut usize, bits: u8) -> usize {
        let mask = ((1u16 << bits) - 1) as u8;
        let mut v = usize::from(src[*pos] & mask);
        *pos += 1;
        if v < usize::from(mask) {
            return v;
        }
        let mut shift = 0;
        loop {
            let b = src[*pos];
            *pos += 1;
            v += usize::from(b & 0x7f) << shift;
            if b & 0x80 == 0 {
                return v;
            }
            shift += 7;
        }
    }
    fn read_str(src: &[u8], pos: &mut usize) -> String {
        let len = read_int(src, pos, 7);
        let s = String::from_utf8_lossy(&src[*pos..*pos + len]).into_owned();
        *pos += len;
        s
    }
    let mut pos = 0;
    let mut out = Vec::new();
    while pos < src.len() {
        let b = src[pos];
        if b & 0x80 != 0 {
            let idx = read_int(src, &mut pos, 7);
            let (k, v) = STATIC[idx - 1];
            out.push((k.to_owned(), v.to_owned()));
        } else {
            let never_indexed = (b & 0xf0) == 0x10;
            let bits = if (b & 0xc0) == 0x40 { 6 } else { 4 };
            let idx = read_int(src, &mut pos, bits);
            let name = if idx == 0 {
                read_str(src, &mut pos)
            } else {
                STATIC[idx - 1].0.to_owned()
            };
            let val = read_str(src, &mut pos);
            if never_indexed && name == "authorization" {
                saw_never_indexed_auth.store(true, Ordering::SeqCst);
            }
            out.push((name, val));
        }
    }
    out
}

type DispatchedResponse = (u16, Vec<(String, String)>, Vec<u8>);

fn dispatch_request(
    method: &str,
    path_and_query: &str,
    headers: &[(String, String)],
    body: &[u8],
    root: &Path,
    bundle: &Option<BundleSpec>,
    redirect_from: &Option<String>,
) -> Result<DispatchedResponse> {
    if let Some(prefix) = redirect_from
        && let Some(rest) = path_and_query.strip_prefix(prefix)
    {
        return Ok((
            302,
            vec![
                ("location".into(), format!("/server.git{rest}")),
                ("content-length".into(), "0".into()),
            ],
            Vec::new(),
        ));
    }

    if let Some(b) = bundle
        && path_and_query == b.path
    {
        if b.redirect {
            return Ok((
                302,
                vec![
                    ("location".into(), "/other.bundle".into()),
                    ("content-length".into(), "0".into()),
                ],
                Vec::new(),
            ));
        }
        let len = b.bytes.len();
        if method == "HEAD" {
            return Ok((
                200,
                vec![
                    ("accept-ranges".into(), "bytes".into()),
                    ("etag".into(), "\"h2-seed\"".into()),
                    ("content-length".into(), len.to_string()),
                ],
                Vec::new(),
            ));
        }
        if let Some((_, range)) = headers.iter().find(|(k, _)| k == "range")
            && let Some(spec) = range.strip_prefix("bytes=")
            && let Some((s, e)) = spec.split_once('-')
        {
            let start: usize = s.parse()?;
            let end: usize = e.parse()?;
            let slice = b.bytes[start..=end].to_vec();
            return Ok((
                206,
                vec![
                    ("etag".into(), "\"h2-seed\"".into()),
                    ("content-range".into(), format!("bytes {start}-{end}/{len}")),
                    ("content-length".into(), slice.len().to_string()),
                ],
                slice,
            ));
        }
        return Ok((
            200,
            vec![
                ("accept-ranges".into(), "bytes".into()),
                ("etag".into(), "\"h2-seed\"".into()),
                ("content-length".into(), len.to_string()),
            ],
            b.bytes.clone(),
        ));
    }

    // Run C Git `http-backend` CGI as black-box Smart HTTP oracle.
    let (path, query) = path_and_query
        .split_once('?')
        .unwrap_or((path_and_query, ""));
    let mut cmd = git_command(root);
    cmd.arg("http-backend")
        .env("GIT_PROJECT_ROOT", root)
        .env("GIT_HTTP_EXPORT_ALL", "1")
        .env("REQUEST_METHOD", method)
        .env("PATH_INFO", path)
        .env("QUERY_STRING", query)
        .env("CONTENT_LENGTH", body.len().to_string())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    for (k, v) in headers {
        if k == "content-type" {
            cmd.env("CONTENT_TYPE", v);
        } else if k == "git-protocol" {
            cmd.env("HTTP_GIT_PROTOCOL", v);
        }
    }
    let mut child = cmd.spawn()?;
    if let Some(mut stdin) = child.stdin.take() {
        stdin.write_all(body)?;
    }
    let out = child.wait_with_output()?;
    assert!(out.status.success(), "http-backend failed: {out:?}");
    let split = out
        .stdout
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .ok_or("CGI header separator")?;
    let head = String::from_utf8_lossy(&out.stdout[..split]);
    let resp_body = out.stdout[split + 4..].to_vec();
    let mut status = 200u16;
    let mut resp_headers = Vec::new();
    for line in head.split("\r\n") {
        if let Some((k, v)) = line.split_once(':') {
            let kl = k.trim().to_ascii_lowercase();
            let vt = v.trim().to_owned();
            if kl == "status" {
                status = vt
                    .split_whitespace()
                    .next()
                    .and_then(|s| s.parse().ok())
                    .unwrap_or(200);
            } else {
                resp_headers.push((kl, vt));
            }
        }
    }
    resp_headers.push(("content-length".into(), resp_body.len().to_string()));
    Ok((status, resp_headers, resp_body))
}

fn serve_h2(
    conn_id: usize,
    stream: &mut (impl Read + Write),
    metrics: &H2ServerMetrics,
    root: &Path,
    bundle: &Option<BundleSpec>,
    redirect_from: &Option<String>,
    stop: &AtomicBool,
) -> Result {
    let mut preface = [0u8; 24];
    stream.read_exact(&mut preface)?;
    if &preface != H2_PREFACE {
        return Err("bad HTTP/2 client preface".into());
    }
    // Send server SETTINGS with large initial window + 64 KiB max frame size.
    let mut settings_payload = Vec::new();
    for &(id, val) in &[(3u16, 100u32), (4u16, 4 * 1024 * 1024), (5u16, 65_536)] {
        settings_payload.extend_from_slice(&id.to_be_bytes());
        settings_payload.extend_from_slice(&val.to_be_bytes());
    }
    write_h2_frame(stream, 4, 0, 0, &settings_payload)?;
    // Bump server connection receive window for large POST pushes.
    write_h2_frame(stream, 8, 0, 0, &(8 * 1024 * 1024u32).to_be_bytes())?;
    stream.flush()?;

    struct PendingReq {
        method: String,
        path: String,
        headers: Vec<(String, String)>,
        body: Vec<u8>,
    }
    let mut pending: HashMap<u32, PendingReq> = HashMap::new();
    let mut held_bundle_ranges: Vec<(u32, PendingReq)> = Vec::new();
    let overlap_gate = bundle.as_ref().map_or(0, |b| b.overlap_gate);

    while !stop.load(Ordering::Acquire) {
        let mut hdr = [0u8; 9];
        match stream.read_exact(&mut hdr) {
            Ok(()) => {}
            Err(e)
                if matches!(
                    e.kind(),
                    std::io::ErrorKind::UnexpectedEof
                        | std::io::ErrorKind::WouldBlock
                        | std::io::ErrorKind::TimedOut
                        | std::io::ErrorKind::ConnectionReset
                ) =>
            {
                break;
            }
            Err(e) => return Err(e.into()),
        }
        let len = ((hdr[0] as usize) << 16) | ((hdr[1] as usize) << 8) | (hdr[2] as usize);
        let kind = hdr[3];
        let flags = hdr[4];
        let sid = u32::from_be_bytes([hdr[5], hdr[6], hdr[7], hdr[8]]) & 0x7fff_ffff;
        let mut payload = vec![0u8; len];
        stream.read_exact(&mut payload)?;

        match kind {
            4 => {
                if (flags & 1) == 0 {
                    write_h2_frame(stream, 4, 1, 0, &[])?;
                    stream.flush()?;
                }
            }
            6 => {
                if (flags & 1) == 0 && payload.len() == 8 {
                    write_h2_frame(stream, 6, 1, 0, &payload)?;
                    stream.flush()?;
                }
            }
            7 => break,
            1 => {
                let decoded = decode_client_hpack(&payload, &metrics.saw_never_indexed_auth);
                let mut method = String::new();
                let mut path = String::new();
                let mut regular = Vec::new();
                for (k, v) in decoded {
                    match k.as_str() {
                        ":method" => method = v,
                        ":path" => path = v,
                        ":scheme" | ":authority" => {}
                        _ => regular.push((k, v)),
                    }
                }
                let req = PendingReq {
                    method,
                    path,
                    headers: regular,
                    body: Vec::new(),
                };
                if (flags & 1) != 0 {
                    metrics.h2_streams.fetch_add(1, Ordering::SeqCst);
                    let is_bundle_range = bundle.as_ref().is_some_and(|b| req.path == b.path)
                        && req.method == "GET"
                        && req.headers.iter().any(|(k, _)| k == "range");
                    if is_bundle_range {
                        if let Some((_, range)) = req.headers.iter().find(|(k, _)| k == "range")
                            && let Some(spec) = range.strip_prefix("bytes=")
                            && let Some((s, e)) = spec.split_once('-')
                            && let (Ok(start), Ok(end)) = (s.parse::<usize>(), e.parse::<usize>())
                        {
                            metrics
                                .bundle_ranges
                                .lock()
                                .unwrap()
                                .push((conn_id, start, end));
                        }
                        if overlap_gate > 1 {
                            held_bundle_ranges.push((sid, req));
                            let live = held_bundle_ranges.len();
                            metrics
                                .peak_concurrent_bundle_ranges
                                .fetch_max(live, Ordering::SeqCst);
                            if live >= overlap_gate {
                                for (held_sid, held_req) in held_bundle_ranges.drain(..) {
                                    let (status, resp_headers, resp_body) = dispatch_request(
                                        &held_req.method,
                                        &held_req.path,
                                        &held_req.headers,
                                        &held_req.body,
                                        root,
                                        bundle,
                                        redirect_from,
                                    )?;
                                    send_h2_response(
                                        stream,
                                        held_sid,
                                        status,
                                        &resp_headers,
                                        &resp_body,
                                    )?;
                                }
                            }
                            continue;
                        }
                    }
                    let (status, resp_headers, resp_body) = dispatch_request(
                        &req.method,
                        &req.path,
                        &req.headers,
                        &req.body,
                        root,
                        bundle,
                        redirect_from,
                    )?;
                    send_h2_response(stream, sid, status, &resp_headers, &resp_body)?;
                } else {
                    pending.insert(sid, req);
                }
            }
            0 => {
                if let Some(req) = pending.get_mut(&sid) {
                    req.body.extend_from_slice(&payload);
                    if (flags & 1) != 0 {
                        let req = pending.remove(&sid).unwrap();
                        if req.path.ends_with("/git-receive-pack") {
                            metrics
                                .max_receive_pack_post_bytes
                                .fetch_max(req.body.len(), Ordering::SeqCst);
                        }
                        metrics.h2_streams.fetch_add(1, Ordering::SeqCst);
                        let (status, resp_headers, resp_body) = dispatch_request(
                            &req.method,
                            &req.path,
                            &req.headers,
                            &req.body,
                            root,
                            bundle,
                            redirect_from,
                        )?;
                        send_h2_response(stream, sid, status, &resp_headers, &resp_body)?;
                    }
                }
            }
            _ => {}
        }
    }
    Ok(())
}

fn send_h2_response(
    stream: &mut impl Write,
    sid: u32,
    status: u16,
    headers: &[(String, String)],
    body: &[u8],
) -> Result {
    let hblock = encode_h2_resp_headers(status, headers);
    let hflags = 0x4 | if body.is_empty() { 0x1 } else { 0 };
    write_h2_frame(stream, 1, hflags, sid, &hblock)?;
    if !body.is_empty() {
        let mut chunks = body.chunks(16_384).peekable();
        while let Some(chunk) = chunks.next() {
            let dflags = if chunks.peek().is_none() { 0x1 } else { 0 };
            write_h2_frame(stream, 0, dflags, sid, chunk)?;
        }
    }
    stream.flush()?;
    Ok(())
}

fn serve_h1(
    stream: &mut (impl Read + Write),
    metrics: &H2ServerMetrics,
    root: &Path,
    bundle: &Option<BundleSpec>,
    redirect_from: &Option<String>,
) -> Result {
    let mut reader = BufReader::new(stream);
    let mut line = String::new();
    if reader.read_line(&mut line)? == 0 {
        return Ok(());
    }
    let mut parts = line.split_whitespace();
    let method = parts.next().unwrap_or_default().to_owned();
    let path = parts.next().unwrap_or_default().to_owned();
    let mut headers = Vec::new();
    let mut content_len = 0usize;
    loop {
        let mut h = String::new();
        if reader.read_line(&mut h)? <= 2 {
            break;
        }
        if let Some((k, v)) = h.split_once(':') {
            let kl = k.trim().to_ascii_lowercase();
            let vt = v.trim().to_owned();
            if kl == "content-length" {
                content_len = vt.parse().unwrap_or(0);
            }
            headers.push((kl, vt));
        }
    }
    let mut body = vec![0u8; content_len];
    reader.read_exact(&mut body)?;
    metrics.h1_requests.fetch_add(1, Ordering::SeqCst);
    let (status, resp_headers, resp_body) =
        dispatch_request(&method, &path, &headers, &body, root, bundle, redirect_from)?;
    let out = reader.into_inner();
    // Advertise keep-alive and then close the TLS connection after returning from `serve_h1`,
    // exercising `PreconnectedTlsTransport::is_open()` peer-shutdown detection on pooled HTTP/1.1.
    write!(out, "HTTP/1.1 {status} OK\r\nConnection: keep-alive\r\n")?;
    for (k, v) in resp_headers {
        write!(out, "{k}: {v}\r\n")?;
    }
    write!(out, "\r\n")?;
    out.write_all(&resp_body)?;
    out.flush()?;
    Ok(())
}

#[test]
fn smart_http2_clone_fetch_push_sha1_and_sha256_single_tls_handshake() -> Result {
    for hash in ["sha1", "sha256"] {
        let source = fixture(hash)?;
        let root = source.path();
        git(root, &["clone", "--bare", ".", "server.git"])?;
        git(
            &root.join("server.git"),
            &["config", "http.receivepack", "true"],
        )?;

        let server =
            H2TestServer::start(root, vec![b"h2".to_vec(), b"http/1.1".to_vec()], None, None)?;
        let verified = Options {
            https_roots: vec![TEST_CA.to_vec()],
            http_credential: Some(transport::HttpCredential::Bearer("h2-secret".into())),
            http_credential_origin: Some(server.origin.clone()),
            ..Options::default()
        };

        // 1. Clone over HTTP/2 — multiple Smart HTTP v2 requests over ONE TLS handshake!
        let target = root.join("cloned");
        transport::clone(server.url.as_bytes(), &target, false, true, &verified)?;
        assert_eq!(
            server.metrics.tls_accepts.load(Ordering::SeqCst),
            1,
            "{hash}: clone must reuse 1 TLS+H2 handshake"
        );
        assert_eq!(server.metrics.h2_conns.load(Ordering::SeqCst), 1);
        assert_eq!(server.metrics.h1_conns.load(Ordering::SeqCst), 0);
        assert!(
            server.metrics.h2_streams.load(Ordering::SeqCst) >= 3,
            "{hash}: expected multiple H2 streams on 1 connection"
        );
        assert!(
            server.metrics.saw_never_indexed_auth.load(Ordering::SeqCst),
            "{hash}: Authorization header must be HPACK Never-Indexed"
        );
        git(&target, &["fsck", "--strict"])?;
        assert_eq!(
            git(&target, &["rev-parse", "HEAD"])?.stdout,
            git(root, &["rev-parse", "HEAD"])?.stdout
        );

        // 2. Incremental fetch over HTTP/2.
        fs::write(root.join("update.txt"), b"http2-fetch-payload\n")?;
        git(root, &["add", "update.txt"])?;
        git(root, &["commit", "-m", "advance"])?;
        git(root, &["push", "./server.git", "main"])?;
        let repo = transport::TransportRepository::discover(&target)?;
        let fetched = transport::fetch(&repo, b"origin", &verified)?;
        assert_eq!(fetched.updated.len(), 1);
        git(&target, &["fsck", "--strict"])?;

        // 3. Push over HTTP/2 with incompressible >128 KiB payload so the wire POST exceeds
        //    65,536 bytes (rustls's default 64 KiB send buffer + 64 KiB MAX_FRAME_SIZE).
        let mut big = vec![0u8; 200 * 1024];
        let mut rng: u64 = 0x517c_c1b7_2722_0a95;
        for b in &mut big {
            rng = rng.wrapping_mul(6364136223846793005).wrapping_add(1);
            *b = (rng >> 56) as u8;
        }
        fs::write(target.join("big.bin"), &big)?;
        git(&target, &["config", "user.name", "H2"])?;
        git(&target, &["config", "user.email", "h2@example.invalid"])?;
        git(&target, &["add", "big.bin"])?;
        git(&target, &["commit", "-m", "push over h2"])?;
        let pushed = transport::push(
            &repo,
            b"origin",
            &[transport::PushRef {
                source: b"HEAD",
                destination: b"refs/heads/h2-branch",
                force: false,
            }],
            &verified,
        )?;
        assert_eq!(pushed.refs.len(), 1);
        assert_eq!(
            pushed.refs[b"refs/heads/h2-branch".as_slice()],
            transport::PushStatus::Accepted
        );
        let post_len = server
            .metrics
            .max_receive_pack_post_bytes
            .load(Ordering::SeqCst);
        assert!(
            post_len > 65_536,
            "{hash}: receive-pack POST must exceed 64 KiB to exercise rustls send buffer backpressure, got {post_len}"
        );
        git(&root.join("server.git"), &["fsck", "--strict"])?;

        server.finish();
    }
    Ok(())
}

#[test]
fn smart_http2_honors_http_version_http11_and_alpn_fallback() -> Result {
    let source = fixture("sha1")?;
    let root = source.path();
    git(root, &["clone", "--bare", ".", "server.git"])?;

    // 1. Server supports BOTH h2 and http/1.1, but client sets `http.version=HTTP/1.1`.
    let dual = H2TestServer::start(root, vec![b"h2".to_vec(), b"http/1.1".to_vec()], None, None)?;
    let force_h1 = Options {
        https_roots: vec![TEST_CA.to_vec()],
        config_overrides: Some(vec!["http.version=HTTP/1.1".into()]),
        ..Options::default()
    };
    let refs = transport::ls_remote(None, dual.url.as_bytes(), &force_h1)?;
    assert!(!refs.refs.is_empty());
    assert_eq!(dual.metrics.h2_conns.load(Ordering::SeqCst), 0);
    assert!(dual.metrics.h1_conns.load(Ordering::SeqCst) >= 1);
    dual.finish();

    // 2. Server only supports `http/1.1` (no `h2` ALPN). Client defaults to Auto and
    // seamlessly falls back WITHOUT wasting an extra TLS handshake on the first request!
    let h1_only = H2TestServer::start(root, vec![b"http/1.1".to_vec()], None, None)?;
    let auto = Options {
        https_roots: vec![TEST_CA.to_vec()],
        ..Options::default()
    };
    let refs2 = transport::ls_remote(None, h1_only.url.as_bytes(), &auto)?;
    assert!(!refs2.refs.is_empty());
    assert_eq!(h1_only.metrics.h2_conns.load(Ordering::SeqCst), 0);
    // Discovery + ls-refs = 2 HTTP/1.1 requests (server uses Connection: close), zero wasted handshakes!
    assert_eq!(
        h1_only.metrics.tls_accepts.load(Ordering::SeqCst),
        h1_only.metrics.h1_requests.load(Ordering::SeqCst),
        "ALPN fallback must reuse the handshaken TLS stream without a wasted handshake"
    );
    h1_only.finish();
    Ok(())
}

#[test]
fn smart_http2_bundle_uri_multiplexes_parallel_ranges_on_one_tls_handshake() -> Result {
    let source = fixture("sha1")?;
    let root = source.path();
    // Create a >12 MiB incompressible blob so `Fanout` (RANGE_MIN = 4 MiB) splits the bundle
    // into all 4 concurrent HTTP/2 range streams (`13 MiB / 4 MiB = 4` spans).
    let mut blob = vec![0u8; 13 * 1024 * 1024];
    let mut x: u64 = 0x1234_5678_9abc_def0;
    for b in &mut blob {
        x = x.wrapping_mul(6364136223846793005).wrapping_add(1);
        *b = (x >> 56) as u8;
    }
    fs::write(root.join("big-seed.bin"), &blob)?;
    git(root, &["add", "big-seed.bin"])?;
    git(root, &["commit", "-m", "large seed commit"])?;
    git(root, &["bundle", "create", "seed.bundle", "--all"])?;
    let bundle_bytes = fs::read(root.join("seed.bundle"))?;
    let bundle_len = bundle_bytes.len();
    let expected_ranges = bundle_len.div_ceil(4 * 1024 * 1024).clamp(2, 4);
    assert_eq!(expected_ranges, 4, "bundle must trigger 4 parallel ranges");
    git(root, &["clone", "--bare", ".", "server.git"])?;

    let server = H2TestServer::start(
        root,
        vec![b"h2".to_vec(), b"http/1.1".to_vec()],
        Some(BundleSpec {
            path: "/seed.bundle".into(),
            bytes: bundle_bytes,
            redirect: false,
            overlap_gate: expected_ranges,
        }),
        None,
    )?;
    let bundle_url = format!("{}/seed.bundle", server.origin);
    git(
        &root.join("server.git"),
        &["config", "uploadpack.advertiseBundleURIs", "true"],
    )?;
    git(&root.join("server.git"), &["config", "bundle.version", "1"])?;
    git(&root.join("server.git"), &["config", "bundle.mode", "all"])?;
    git(
        &root.join("server.git"),
        &["config", "bundle.seed.uri", &bundle_url],
    )?;

    let verified = Options {
        https_roots: vec![TEST_CA.to_vec()],
        bundle_uri: Some(true),
        ..Options::default()
    };
    let target = root.join("bundle-clone");
    transport::clone(server.url.as_bytes(), &target, false, true, &verified)?;
    git(&target, &["fsck", "--strict"])?;
    assert_eq!(fs::read(target.join("big-seed.bin"))?, blob);

    // Verify ALL 4 range GETs arrived CONCURRENTLY on the SAME single H2 connection
    // (overlap_gate = 4 would deadlock serial requests!), and their spans cover the entire bundle.
    assert_eq!(
        server
            .metrics
            .peak_concurrent_bundle_ranges
            .load(Ordering::SeqCst),
        4,
        "expected 4 overlapping range GETs multiplexed concurrently on one H2 connection"
    );
    let mut ranges = server.metrics.bundle_ranges.lock().unwrap().clone();
    assert_eq!(ranges.len(), 4);
    let bundle_conn_id = ranges[0].0;
    assert!(
        ranges.iter().all(|(cid, _, _)| *cid == bundle_conn_id),
        "all 4 range streams must share one H2 connection: {ranges:?}"
    );
    ranges.sort_by_key(|&(_, start, _)| start);
    let mut expected_start = 0usize;
    for (_, start, end) in ranges {
        assert_eq!(start, expected_start);
        assert!(end >= start);
        expected_start = end + 1;
    }
    assert_eq!(expected_start, bundle_len);
    let accepts = server.metrics.tls_accepts.load(Ordering::SeqCst);
    assert!(
        accepts <= 2,
        "expected <=2 TLS handshakes (1 smart-http + 1 multiplexed bundle-uri), got {accepts}"
    );
    server.finish();
    Ok(())
}

#[test]
fn smart_http2_preserves_redirect_and_tls_security_invariants() -> Result {
    let source = fixture("sha1")?;
    let root = source.path();
    git(root, &["clone", "--bare", ".", "server.git"])?;

    let server = H2TestServer::start(
        root,
        vec![b"h2".to_vec(), b"http/1.1".to_vec()],
        Some(BundleSpec {
            path: "/redir.bundle".into(),
            bytes: Vec::new(),
            redirect: true,
            overlap_gate: 0,
        }),
        Some("/moved.git".into()),
    )?;

    // 1. Untrusted CA fails closed.
    assert!(matches!(
        transport::ls_remote(None, server.url.as_bytes(), &Options::default()),
        Err(Error::Http(_))
    ));

    // 2. Same-origin discovery redirect succeeds over HTTP/2.
    let verified = Options {
        https_roots: vec![TEST_CA.to_vec()],
        ..Options::default()
    };
    let moved = format!("{}/moved.git", server.origin);
    let refs = transport::ls_remote(None, moved.as_bytes(), &verified)?;
    assert!(!refs.refs.is_empty());

    // 3. Bundle URI 302 redirect is refused immediately over HTTP/2 (zero automatic redirects!).
    let redir_bundle = format!("{}/redir.bundle", server.origin);
    git(
        &root.join("server.git"),
        &["config", "uploadpack.advertiseBundleURIs", "true"],
    )?;
    git(&root.join("server.git"), &["config", "bundle.version", "1"])?;
    git(&root.join("server.git"), &["config", "bundle.mode", "all"])?;
    git(
        &root.join("server.git"),
        &["config", "bundle.seed.uri", &redir_bundle],
    )?;
    let target = root.join("redir-clone");
    let err = transport::clone(
        server.url.as_bytes(),
        &target,
        false,
        true,
        &Options {
            https_roots: vec![TEST_CA.to_vec()],
            bundle_uri: Some(true),
            ..Options::default()
        },
    );
    assert!(matches!(err, Err(Error::InvalidBundleUri)));
    assert!(!target.exists());
    server.finish();
    Ok(())
}
