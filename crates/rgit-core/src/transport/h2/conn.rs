//! Full-duplex multiplexed HTTP/2 connection actor (RFC 9113) with zero async runtime.

use std::{
    collections::{HashMap, VecDeque},
    io::{self, Read, Write},
    net::TcpStream,
    sync::{
        Arc, Condvar, Mutex, PoisonError,
        atomic::{AtomicBool, AtomicU32, AtomicUsize, Ordering},
        mpsc,
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

use rustls::ClientConnection;
use ureq::http::header::{self, HeaderMap};

use super::{
    frame::{self, FrameHeader},
    hpack,
};
use crate::transport::Cancellation;

/// 4 MiB stream receive window saturates >320 Mbps over 100 ms RTT while bounding per-stream RAM.
pub(super) const OUR_INITIAL_WINDOW_SIZE: u32 = 4 * 1024 * 1024;
/// 16 MiB connection receive window keeps 4 parallel bundle-uri range streams full on high-BDP WANs.
pub(super) const OUR_CONN_WINDOW_SIZE: u32 = 16 * 1024 * 1024;
/// 64 KiB max frame size reduces frame-header overhead 4x on packfile streaming.
pub(super) const OUR_MAX_FRAME_SIZE: u32 = 65_536;
/// Maximum raw compressed header block accumulated across HEADERS + CONTINUATION frames.
const MAX_RAW_HEADER_BLOCK: usize = 64 * 1024;
const CONN_WINDOW_REFILL_THRESHOLD: u32 = 4 * 1024 * 1024;
const STREAM_WINDOW_REFILL_THRESHOLD: u32 = 1024 * 1024;
/// Coalesce small DATA frames up to 32 KiB per queued chunk to prevent per-byte Vec floods.
const DATA_COALESCE_CAP: usize = 32 * 1024;
/// Stop opening new streams slightly below 2^31 - 1.
const MAX_CLIENT_STREAM_ID: u32 = 0x7fff_fff0;
/// Close idle pooled connections after 30s so background actor threads never linger.
const IDLE_CLOSE_TIMEOUT: Duration = Duration::from_secs(30);
/// Wait interval when streams are active (for timeout/cancellation checks).
const ACTIVE_POLL_INTERVAL: Duration = Duration::from_millis(100);
/// Cap single write burst per actor turn so reading WINDOW_UPDATE is never starved.
const MAX_WRITE_BURST: usize = 256 * 1024;

#[derive(Debug)]
pub(super) enum H2Error {
    /// Peer provably did not process this stream (REFUSED_STREAM, GOAWAY last_stream_id < sid,
    /// or closed before HEADERS was written); safe to retry even for non-idempotent POSTs.
    Unprocessed(&'static str),
    /// Reused connection disconnected before response headers arrived; safe to retry ONLY for
    /// idempotent requests (never for receive-pack POST).
    AmbiguousDisconnect(&'static str),
    /// Server asked us to fall back to HTTP/1.1 (`HTTP_1_1_REQUIRED`).
    Http11Required,
    /// HTTP/2 framing, HPACK, or semantic violation.
    Protocol(&'static str),
    /// Underlying socket / TLS I/O error.
    Io(io::Error),
    /// Request cancelled by caller.
    Cancelled,
}

impl From<io::Error> for H2Error {
    fn from(error: io::Error) -> Self {
        Self::Io(error)
    }
}

/// Cross-platform wakeup signal to interrupt the connection actor's I/O wait.
#[derive(Clone)]
pub(super) struct WakeHandle {
    #[cfg(unix)]
    pub(super) tx: Arc<std::os::fd::OwnedFd>,
    #[cfg(not(unix))]
    pub(super) signal: Arc<(Mutex<bool>, Condvar)>,
}

impl WakeHandle {
    pub(super) fn wake(&self) {
        #[cfg(unix)]
        {
            let _ = rustix::io::write(&self.tx, &[1u8]);
        }
        #[cfg(not(unix))]
        {
            let (lock, cv) = &*self.signal;
            let mut flag = lock.lock().unwrap_or_else(PoisonError::into_inner);
            *flag = true;
            cv.notify_one();
        }
    }
}

/// Transport abstraction so the HTTP/2 actor runs identically over real `rustls + TcpStream`
/// and over deterministic in-memory fault-injecting transports in DST tests.
pub(super) trait H2Io: Send + 'static {
    fn read_plaintext(&mut self, buf: &mut [u8]) -> io::Result<usize>;
    fn write_plaintext(&mut self, buf: &[u8]) -> io::Result<usize>;
    /// Push encrypted bytes to the underlying socket; returns `true` if bytes remain buffered.
    fn flush_wire(&mut self) -> io::Result<bool>;
    /// Wait until readable, writable (when `need_write`), woken, or `timeout` elapses.
    fn wait_ready(&mut self, need_write: bool, timeout: Duration) -> io::Result<()>;
    fn wake_handle(&self) -> WakeHandle;
    fn close_gracefully(&mut self);
}

#[cfg(unix)]
pub(super) fn nonblocking_wake_pipe() -> io::Result<(std::os::fd::OwnedFd, std::os::fd::OwnedFd)> {
    let (rx, tx) = rustix::pipe::pipe().map_err(io::Error::from)?;
    for fd in [&rx, &tx] {
        rustix::io::fcntl_setfd(fd, rustix::io::FdFlags::CLOEXEC).map_err(io::Error::from)?;
        let flags = rustix::fs::fcntl_getfl(fd).map_err(io::Error::from)?;
        rustix::fs::fcntl_setfl(fd, flags | rustix::fs::OFlags::NONBLOCK)
            .map_err(io::Error::from)?;
    }
    Ok((rx, tx))
}

/// Real `TcpStream` + `rustls::ClientConnection` nonblocking transport.
pub(super) struct TlsIo {
    tcp: TcpStream,
    tls: ClientConnection,
    peer_closed_tls: bool,
    #[cfg(unix)]
    wake_rx: std::os::fd::OwnedFd,
    #[cfg(unix)]
    wake_tx: Arc<std::os::fd::OwnedFd>,
    #[cfg(not(unix))]
    wake_signal: Arc<(Mutex<bool>, Condvar)>,
}

impl TlsIo {
    pub(super) fn new(tcp: TcpStream, tls: ClientConnection) -> io::Result<Self> {
        tcp.set_nonblocking(true)?;
        #[cfg(unix)]
        let (wake_rx, wake_tx) = {
            let (rx, tx) = nonblocking_wake_pipe()?;
            (rx, Arc::new(tx))
        };
        Ok(Self {
            tcp,
            tls,
            peer_closed_tls: false,
            #[cfg(unix)]
            wake_rx,
            #[cfg(unix)]
            wake_tx,
            #[cfg(not(unix))]
            wake_signal: Arc::new((Mutex::new(false), Condvar::new())),
        })
    }

    fn drain_tls_socket(&mut self) -> io::Result<()> {
        loop {
            match self.tls.read_tls(&mut self.tcp) {
                Ok(0) => {
                    self.peer_closed_tls = true;
                    return Ok(());
                }
                Ok(_) => {
                    let state = self
                        .tls
                        .process_new_packets()
                        .map_err(|err| io::Error::new(io::ErrorKind::InvalidData, err))?;
                    if state.peer_has_closed() {
                        self.peer_closed_tls = true;
                    }
                    if state.plaintext_bytes_to_read() > 0 {
                        return Ok(());
                    }
                }
                Err(err) if err.kind() == io::ErrorKind::WouldBlock => return Ok(()),
                Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
                Err(err) => return Err(err),
            }
        }
    }
}

impl H2Io for TlsIo {
    fn read_plaintext(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        loop {
            match self.tls.reader().read(buf) {
                Ok(0) => return Ok(0),
                Ok(n) => return Ok(n),
                Err(err) if err.kind() == io::ErrorKind::WouldBlock => {
                    if self.peer_closed_tls {
                        return Ok(0);
                    }
                    self.drain_tls_socket()?;
                    match self.tls.reader().read(buf) {
                        Ok(0) => return Ok(0),
                        Ok(n) => return Ok(n),
                        Err(err) if err.kind() == io::ErrorKind::WouldBlock => {
                            if self.peer_closed_tls {
                                return Ok(0);
                            }
                            return Err(io::Error::from(io::ErrorKind::WouldBlock));
                        }
                        Err(err) => return Err(err),
                    }
                }
                Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
                Err(err) => return Err(err),
            }
        }
    }

    fn write_plaintext(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.tls.writer().write(buf)
    }

    fn flush_wire(&mut self) -> io::Result<bool> {
        while self.tls.wants_write() {
            match self.tls.write_tls(&mut self.tcp) {
                Ok(0) => {
                    return Err(io::Error::new(
                        io::ErrorKind::WriteZero,
                        "TLS peer closed during write",
                    ));
                }
                Ok(_) => {}
                Err(err) if err.kind() == io::ErrorKind::WouldBlock => return Ok(true),
                Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
                Err(err) => return Err(err),
            }
        }
        Ok(false)
    }

    fn wait_ready(&mut self, need_write: bool, timeout: Duration) -> io::Result<()> {
        #[cfg(unix)]
        {
            use rustix::event::{PollFd, PollFlags, Timespec, poll};
            let mut tcp_events = PollFlags::IN;
            if need_write {
                tcp_events |= PollFlags::OUT;
            }
            let mut fds = [
                PollFd::new(&self.tcp, tcp_events),
                PollFd::new(&self.wake_rx, PollFlags::IN),
            ];
            let ts = Timespec {
                tv_sec: timeout.as_secs() as i64,
                tv_nsec: timeout.subsec_nanos() as i64,
            };
            match poll(&mut fds, Some(&ts)) {
                Ok(_) => {}
                Err(err) if err == rustix::io::Errno::INTR => {}
                Err(err) => return Err(io::Error::from(err)),
            }
            if fds[1].revents().contains(PollFlags::IN) {
                let mut drain = [0u8; 64];
                while let Ok(n) = rustix::io::read(&self.wake_rx, &mut drain) {
                    if n == 0 {
                        break;
                    }
                }
            }
            Ok(())
        }
        #[cfg(not(unix))]
        {
            let slice = if need_write {
                timeout.min(Duration::from_millis(1))
            } else {
                timeout.min(Duration::from_millis(2))
            };
            let (lock, cv) = &*self.wake_signal;
            let mut flag = lock.lock().unwrap_or_else(PoisonError::into_inner);
            if !*flag {
                let (guard, _) = cv
                    .wait_timeout(flag, slice)
                    .unwrap_or_else(PoisonError::into_inner);
                flag = guard;
            }
            *flag = false;
            Ok(())
        }
    }

    fn wake_handle(&self) -> WakeHandle {
        #[cfg(unix)]
        {
            WakeHandle {
                tx: Arc::clone(&self.wake_tx),
            }
        }
        #[cfg(not(unix))]
        {
            WakeHandle {
                signal: Arc::clone(&self.wake_signal),
            }
        }
    }

    fn close_gracefully(&mut self) {
        self.tls.send_close_notify();
        let _ = self.flush_wire();
    }
}

pub(super) struct ResponseHead {
    pub(super) status: u16,
    pub(super) headers: HeaderMap,
}

struct StreamShared {
    head: Option<ResponseHead>,
    chunks: VecDeque<Vec<u8>>,
    eof: bool,
    abandoned: bool,
    error: Option<H2Error>,
    stream_id: u32,
}

struct StreamHandle {
    state: Mutex<StreamShared>,
    ready: Condvar,
}

impl StreamHandle {
    fn new() -> Self {
        Self {
            state: Mutex::new(StreamShared {
                head: None,
                chunks: VecDeque::new(),
                eof: false,
                abandoned: false,
                error: None,
                stream_id: 0,
            }),
            ready: Condvar::new(),
        }
    }

    fn fail(&self, error: H2Error) {
        let mut st = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        if st.error.is_none() {
            st.error = Some(error);
        }
        self.ready.notify_all();
    }
}

/// Drop guard wrapping an unadmitted `OpenStream` handle so that even if the actor exits
/// while commands remain in `cmd_rx` or `pending_opens`, waiting callers wake immediately
/// with `H2Error::Unprocessed`.
struct PendingOpenHandle(Option<Arc<StreamHandle>>);

impl PendingOpenHandle {
    fn new(handle: Arc<StreamHandle>) -> Self {
        Self(Some(handle))
    }

    fn take(&mut self) -> Option<Arc<StreamHandle>> {
        self.0.take()
    }
}

impl Drop for PendingOpenHandle {
    fn drop(&mut self) {
        if let Some(handle) = self.0.take() {
            handle.fail(H2Error::Unprocessed(
                "HTTP/2 connection closed before opening stream",
            ));
        }
    }
}

struct PendingOpen {
    header_block: Vec<u8>,
    body: Option<Arc<Vec<u8>>>,
    is_head: bool,
    handle: PendingOpenHandle,
}

enum Command {
    OpenStream(PendingOpen),
    ReturnWindow { stream_id: u32, increment: u32 },
    CancelStream { stream_id: u32 },
    Shutdown,
}

pub(in crate::transport) struct H2Response {
    pub(in crate::transport) status: u16,
    pub(in crate::transport) headers: HeaderMap,
    pub(in crate::transport) body: H2BodyReader,
}

/// Streaming reader for an HTTP/2 response body with flow-control backpressure,
/// cancellation, timeouts, and automatic `RST_STREAM(CANCEL)` on early drop.
pub(in crate::transport) struct H2BodyReader {
    conn: Arc<H2Connection>,
    handle: Arc<StreamHandle>,
    stream_id: u32,
    current: Vec<u8>,
    pos: usize,
    consumed_since_update: u32,
    finished: bool,
    cancel: Cancellation,
    read_timeout: Duration,
    deadline: Instant,
}

impl Read for H2BodyReader {
    fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
        if out.is_empty() {
            return Ok(0);
        }
        loop {
            if self.cancel.is_cancelled() {
                self.cancel_stream();
                return Err(io::Error::new(
                    io::ErrorKind::ConnectionAborted,
                    "HTTP/2 stream cancelled",
                ));
            }
            if self.pos < self.current.len() {
                let avail = self.current.len() - self.pos;
                let take = avail.min(out.len());
                out[..take].copy_from_slice(&self.current[self.pos..self.pos + take]);
                self.pos += take;
                if self.pos == self.current.len() {
                    self.current.clear();
                    self.pos = 0;
                }
                self.consumed_since_update = self.consumed_since_update.saturating_add(take as u32);
                if self.consumed_since_update >= STREAM_WINDOW_REFILL_THRESHOLD && !self.finished {
                    let inc = self.consumed_since_update;
                    self.consumed_since_update = 0;
                    self.conn.send_cmd(Command::ReturnWindow {
                        stream_id: self.stream_id,
                        increment: inc,
                    });
                }
                return Ok(take);
            }

            let now = Instant::now();
            if now >= self.deadline {
                self.cancel_stream();
                return Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    "HTTP/2 global timeout exceeded",
                ));
            }
            let read_deadline = now.checked_add(self.read_timeout).unwrap_or(self.deadline);
            let effective_deadline = read_deadline.min(self.deadline);

            let mut st = self
                .handle
                .state
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            loop {
                if let Some(err) = st.error.take() {
                    self.finished = true;
                    return Err(h2_err_to_io(err));
                }
                if let Some(chunk) = st.chunks.pop_front() {
                    self.current = chunk;
                    self.pos = 0;
                    break;
                }
                if st.eof {
                    self.finished = true;
                    return Ok(0);
                }
                if self.cancel.is_cancelled() {
                    drop(st);
                    self.cancel_stream();
                    return Err(io::Error::new(
                        io::ErrorKind::ConnectionAborted,
                        "HTTP/2 stream cancelled",
                    ));
                }
                let now = Instant::now();
                if now >= effective_deadline {
                    drop(st);
                    self.cancel_stream();
                    return Err(io::Error::new(
                        io::ErrorKind::TimedOut,
                        "HTTP/2 read timed out",
                    ));
                }
                let slice = effective_deadline
                    .saturating_duration_since(now)
                    .min(ACTIVE_POLL_INTERVAL);
                let (guard, _) = self
                    .handle
                    .ready
                    .wait_timeout(st, slice)
                    .unwrap_or_else(PoisonError::into_inner);
                st = guard;
            }
        }
    }
}

impl H2BodyReader {
    fn cancel_stream(&mut self) {
        if !self.finished && self.stream_id != 0 {
            self.finished = true;
            self.conn.send_cmd(Command::CancelStream {
                stream_id: self.stream_id,
            });
        }
    }
}

impl Drop for H2BodyReader {
    fn drop(&mut self) {
        self.cancel_stream();
    }
}

fn h2_err_to_io(err: H2Error) -> io::Error {
    match err {
        H2Error::Io(io_err) => io_err,
        H2Error::Cancelled => io::Error::new(io::ErrorKind::ConnectionAborted, "HTTP/2 cancelled"),
        H2Error::Protocol(msg) | H2Error::Unprocessed(msg) | H2Error::AmbiguousDisconnect(msg) => {
            io::Error::new(io::ErrorKind::InvalidData, msg)
        }
        H2Error::Http11Required => {
            io::Error::new(io::ErrorKind::Unsupported, "server requires HTTP/1.1")
        }
    }
}

pub(super) type ExitCallback = Arc<dyn Fn() + Send + Sync>;

pub(super) struct H2Connection {
    cmd_tx: mpsc::Sender<Command>,
    wake: WakeHandle,
    draining: AtomicBool,
    in_flight: AtomicUsize,
    max_concurrent: AtomicU32,
    #[cfg(test)]
    pub(super) frames_processed: AtomicUsize,
    #[cfg(test)]
    pub(super) data_chunks_allocated: AtomicUsize,
    thread: Mutex<Option<JoinHandle<()>>>,
}

impl H2Connection {
    pub(super) fn start<T: H2Io>(io: T, on_exit: Option<ExitCallback>) -> io::Result<Arc<Self>> {
        let wake = io.wake_handle();
        let (cmd_tx, cmd_rx) = mpsc::channel();
        let conn = Arc::new(Self {
            cmd_tx,
            wake,
            draining: AtomicBool::new(false),
            in_flight: AtomicUsize::new(0),
            max_concurrent: AtomicU32::new(100),
            #[cfg(test)]
            frames_processed: AtomicUsize::new(0),
            #[cfg(test)]
            data_chunks_allocated: AtomicUsize::new(0),
            thread: Mutex::new(None),
        });
        let weak = Arc::downgrade(&conn);
        let join = thread::Builder::new()
            .name("rgit-h2".into())
            .spawn(move || {
                let mut actor = H2Actor::new(io, cmd_rx, weak, on_exit);
                actor.run();
            })?;
        *conn.thread.lock().unwrap_or_else(PoisonError::into_inner) = Some(join);
        Ok(conn)
    }

    pub(super) fn is_usable(&self) -> bool {
        if self.draining.load(Ordering::Acquire) {
            return false;
        }
        let max = self.max_concurrent.load(Ordering::Acquire) as usize;
        if max == 0 {
            return false;
        }
        let in_flight = self.in_flight.load(Ordering::Acquire);
        in_flight < max
    }

    fn send_cmd(&self, cmd: Command) {
        if self.cmd_tx.send(cmd).is_ok() {
            self.wake.wake();
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn request(
        self: &Arc<Self>,
        method: &str,
        scheme: &str,
        authority: &str,
        path: &str,
        headers: &HeaderMap,
        body: Option<Arc<Vec<u8>>>,
        user_agent: &str,
        cancel: &Cancellation,
        read_timeout: Duration,
        deadline: Instant,
    ) -> Result<H2Response, H2Error> {
        if cancel.is_cancelled() {
            return Err(H2Error::Cancelled);
        }
        if Instant::now() >= deadline {
            return Err(H2Error::Io(io::Error::new(
                io::ErrorKind::TimedOut,
                "HTTP/2 global timeout exceeded",
            )));
        }
        if self.draining.load(Ordering::Acquire) {
            return Err(H2Error::Unprocessed("HTTP/2 connection is draining"));
        }
        let content_length = body.as_ref().map(|b| b.len());
        let header_block = hpack::encode_request_headers(
            method,
            scheme,
            authority,
            path,
            headers,
            content_length,
            user_agent,
        );
        let handle = Arc::new(StreamHandle::new());
        let is_head = method == "HEAD";
        self.in_flight.fetch_add(1, Ordering::AcqRel);
        if self
            .cmd_tx
            .send(Command::OpenStream(PendingOpen {
                header_block,
                body,
                is_head,
                handle: PendingOpenHandle::new(Arc::clone(&handle)),
            }))
            .is_err()
        {
            self.in_flight.fetch_sub(1, Ordering::AcqRel);
            return Err(H2Error::Unprocessed("HTTP/2 actor closed"));
        }
        self.wake.wake();

        let head_deadline = Instant::now()
            .checked_add(read_timeout)
            .unwrap_or(deadline)
            .min(deadline);

        let mut st = handle.state.lock().unwrap_or_else(PoisonError::into_inner);
        loop {
            if let Some(head) = st.head.take() {
                let stream_id = st.stream_id;
                drop(st);
                return Ok(H2Response {
                    status: head.status,
                    headers: head.headers,
                    body: H2BodyReader {
                        conn: Arc::clone(self),
                        handle,
                        stream_id,
                        current: Vec::new(),
                        pos: 0,
                        consumed_since_update: 0,
                        finished: false,
                        cancel: cancel.clone(),
                        read_timeout,
                        deadline,
                    },
                });
            }
            if let Some(err) = st.error.take() {
                return Err(err);
            }
            if cancel.is_cancelled() {
                st.abandoned = true;
                let sid = st.stream_id;
                drop(st);
                if sid != 0 {
                    self.send_cmd(Command::CancelStream { stream_id: sid });
                } else {
                    // Wake actor so it reaps the abandoned pending open promptly.
                    self.wake.wake();
                }
                return Err(H2Error::Cancelled);
            }
            let now = Instant::now();
            if now >= head_deadline {
                st.abandoned = true;
                let sid = st.stream_id;
                drop(st);
                if sid != 0 {
                    self.send_cmd(Command::CancelStream { stream_id: sid });
                } else {
                    self.wake.wake();
                }
                return Err(H2Error::Io(io::Error::new(
                    io::ErrorKind::TimedOut,
                    "HTTP/2 response headers timed out",
                )));
            }
            let slice = head_deadline
                .saturating_duration_since(now)
                .min(ACTIVE_POLL_INTERVAL);
            let (guard, _) = handle
                .ready
                .wait_timeout(st, slice)
                .unwrap_or_else(PoisonError::into_inner);
            st = guard;
        }
    }
}

impl Drop for H2Connection {
    fn drop(&mut self) {
        self.draining.store(true, Ordering::Release);
        let _ = self.cmd_tx.send(Command::Shutdown);
        self.wake.wake();
    }
}

struct ActiveStream {
    handle: Arc<StreamHandle>,
    is_head: bool,
    headers_received: bool,
    expected_content_length: Option<u64>,
    received_body_bytes: u64,
    recv_window: i64,
    send_window: i64,
    pending_body: Option<Arc<Vec<u8>>>,
    body_offset: usize,
    remote_closed: bool,
}

struct ContinuationState {
    stream_id: u32,
    end_stream: bool,
    buf: Vec<u8>,
}

struct H2Actor<T: H2Io> {
    io: T,
    cmd_rx: mpsc::Receiver<Command>,
    conn: std::sync::Weak<H2Connection>,
    on_exit: Option<ExitCallback>,
    hpack: hpack::Decoder,
    next_stream_id: u32,
    peer_max_concurrent: u32,
    peer_max_frame_size: u32,
    peer_initial_window_size: u32,
    encoder_table_size: usize,
    pending_table_size_min: Option<usize>,
    pending_table_size_final: Option<usize>,
    conn_send_window: i64,
    conn_recv_window: i64,
    conn_unacked_recv: u32,
    saw_server_settings: bool,
    draining: bool,
    streams: HashMap<u32, ActiveStream>,
    pending_opens: VecDeque<PendingOpen>,
    send_queue: VecDeque<u32>,
    out_buf: Vec<u8>,
    out_pos: usize,
    recv_buf: Vec<u8>,
    continuation: Option<ContinuationState>,
    last_activity: Instant,
}

impl<T: H2Io> Drop for H2Actor<T> {
    fn drop(&mut self) {
        self.set_draining();
        // Dropping `pending_opens` and draining `cmd_rx` invokes `PendingOpenHandle::drop`
        // for every unadmitted caller so none ever wait for the 180s timeout.
        self.pending_opens.clear();
        while self.cmd_rx.try_recv().is_ok() {}
        self.sync_in_flight();
        if let Some(cb) = self.on_exit.take() {
            cb();
        }
    }
}

impl<T: H2Io> H2Actor<T> {
    fn new(
        io: T,
        cmd_rx: mpsc::Receiver<Command>,
        conn: std::sync::Weak<H2Connection>,
        on_exit: Option<ExitCallback>,
    ) -> Self {
        let mut out_buf = Vec::with_capacity(4096);
        out_buf.extend_from_slice(frame::PREFACE);
        frame::write_settings(
            &mut out_buf,
            &[
                (
                    frame::SETTINGS_HEADER_TABLE_SIZE,
                    hpack::DEFAULT_HEADER_TABLE_SIZE as u32,
                ),
                (frame::SETTINGS_ENABLE_PUSH, 0),
                (frame::SETTINGS_INITIAL_WINDOW_SIZE, OUR_INITIAL_WINDOW_SIZE),
                (frame::SETTINGS_MAX_FRAME_SIZE, OUR_MAX_FRAME_SIZE),
                (
                    frame::SETTINGS_MAX_HEADER_LIST_SIZE,
                    hpack::MAX_DECODED_HEADER_BYTES as u32,
                ),
            ],
        );
        let conn_increment = OUR_CONN_WINDOW_SIZE - frame::DEFAULT_INITIAL_WINDOW_SIZE;
        frame::write_window_update(&mut out_buf, 0, conn_increment);

        Self {
            io,
            cmd_rx,
            conn,
            on_exit,
            hpack: hpack::Decoder::new(hpack::DEFAULT_HEADER_TABLE_SIZE),
            next_stream_id: 1,
            peer_max_concurrent: 100,
            peer_max_frame_size: frame::DEFAULT_MAX_FRAME_SIZE,
            peer_initial_window_size: frame::DEFAULT_INITIAL_WINDOW_SIZE,
            encoder_table_size: hpack::DEFAULT_HEADER_TABLE_SIZE,
            pending_table_size_min: None,
            pending_table_size_final: None,
            conn_send_window: i64::from(frame::DEFAULT_INITIAL_WINDOW_SIZE),
            conn_recv_window: i64::from(OUR_CONN_WINDOW_SIZE),
            conn_unacked_recv: 0,
            saw_server_settings: false,
            draining: false,
            streams: HashMap::new(),
            pending_opens: VecDeque::new(),
            send_queue: VecDeque::new(),
            out_buf,
            out_pos: 0,
            recv_buf: Vec::with_capacity(65_536),
            continuation: None,
            last_activity: Instant::now(),
        }
    }

    fn set_draining(&mut self) {
        self.draining = true;
        if let Some(conn) = self.conn.upgrade() {
            conn.draining.store(true, Ordering::Release);
        }
    }

    fn sync_in_flight(&self) {
        if let Some(conn) = self.conn.upgrade() {
            conn.in_flight.store(
                self.streams.len().saturating_add(self.pending_opens.len()),
                Ordering::Release,
            );
        }
    }

    fn is_opened_client_stream(&self, stream_id: u32) -> bool {
        stream_id != 0 && (stream_id & 1) == 1 && stream_id < self.next_stream_id
    }

    fn run(&mut self) {
        let mut read_scratch = vec![0u8; 65_536];
        loop {
            if !self.drain_commands() {
                self.send_goaway_and_close(frame::ERR_NO_ERROR);
                return;
            }
            self.admit_pending_opens();
            self.enqueue_outbound_data();

            let mut need_write = match self.flush_outbound() {
                Ok(more) => more,
                Err(err) => {
                    self.abort_all_io(err);
                    return;
                }
            };

            let mut made_progress = false;
            loop {
                match self.io.read_plaintext(&mut read_scratch) {
                    Ok(0) => {
                        self.handle_eof();
                        return;
                    }
                    Ok(n) => {
                        self.last_activity = Instant::now();
                        made_progress = true;
                        self.recv_buf.extend_from_slice(&read_scratch[..n]);
                        if let Err(err) = self.process_frames() {
                            self.abort_all(err);
                            return;
                        }
                        self.admit_pending_opens();
                        self.enqueue_outbound_data();
                        match self.flush_outbound() {
                            Ok(more) => need_write = more,
                            Err(err) => {
                                self.abort_all_io(err);
                                return;
                            }
                        }
                    }
                    Err(err) if err.kind() == io::ErrorKind::WouldBlock => break,
                    Err(err) => {
                        self.abort_all_io(err);
                        return;
                    }
                }
            }

            if self.draining && self.streams.is_empty() && !need_write {
                self.io.close_gracefully();
                return;
            }
            if self.streams.is_empty()
                && self.pending_opens.is_empty()
                && self.last_activity.elapsed() >= IDLE_CLOSE_TIMEOUT
            {
                self.send_goaway_and_close(frame::ERR_NO_ERROR);
                return;
            }
            if made_progress {
                continue;
            }

            let wait = if self.streams.is_empty() && self.pending_opens.is_empty() {
                IDLE_CLOSE_TIMEOUT.saturating_sub(self.last_activity.elapsed())
            } else {
                ACTIVE_POLL_INTERVAL
            };
            if let Err(err) = self.io.wait_ready(need_write, wait) {
                self.abort_all_io(err);
                return;
            }
        }
    }

    fn drain_commands(&mut self) -> bool {
        loop {
            match self.cmd_rx.try_recv() {
                Ok(Command::OpenStream(open)) => {
                    self.last_activity = Instant::now();
                    if self.draining || self.next_stream_id >= MAX_CLIENT_STREAM_ID {
                        self.set_draining();
                        // Dropping `open` triggers `PendingOpenHandle::drop` -> Unprocessed.
                        drop(open);
                        self.sync_in_flight();
                        continue;
                    }
                    self.pending_opens.push_back(open);
                    self.sync_in_flight();
                }
                Ok(Command::ReturnWindow {
                    stream_id,
                    increment,
                }) => {
                    if increment == 0 {
                        continue;
                    }
                    if let Some(stream) = self.streams.get_mut(&stream_id)
                        && !stream.remote_closed
                    {
                        let capped = increment.min(frame::MAX_WINDOW_SIZE);
                        stream.recv_window += i64::from(capped);
                        frame::write_window_update(&mut self.out_buf, stream_id, capped);
                    }
                }
                Ok(Command::CancelStream { stream_id }) => {
                    if let Some(stream) = self.streams.remove(&stream_id) {
                        frame::write_rst_stream(&mut self.out_buf, stream_id, frame::ERR_CANCEL);
                        stream.handle.fail(H2Error::Cancelled);
                        self.sync_in_flight();
                    }
                }
                Ok(Command::Shutdown) => return false,
                Err(mpsc::TryRecvError::Empty) => return true,
                Err(mpsc::TryRecvError::Disconnected) => return false,
            }
        }
    }

    fn admit_pending_opens(&mut self) {
        // Reap any abandoned pending opens even when at peer stream capacity.
        self.pending_opens.retain(|open| {
            open.handle.0.as_ref().is_some_and(|h| {
                !h.state
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .abandoned
            })
        });

        while !self.draining
            && self.streams.len() < (self.peer_max_concurrent as usize)
            && let Some(mut open) = self.pending_opens.pop_front()
        {
            if self.next_stream_id >= MAX_CLIENT_STREAM_ID {
                self.set_draining();
                drop(open);
                break;
            }
            let Some(handle) = open.handle.take() else {
                continue;
            };
            let sid = {
                let mut st = handle.state.lock().unwrap_or_else(PoisonError::into_inner);
                if st.abandoned {
                    continue;
                }
                let sid = self.next_stream_id;
                self.next_stream_id += 2;
                st.stream_id = sid;
                sid
            };

            super::H2_STREAMS_OPENED.fetch_add(1, Ordering::Relaxed);

            // Emit any RFC 7541 §4.2 Dynamic Table Size Updates required by peer SETTINGS
            // in exact wire order at the start of this header block.
            let header_block = if self.pending_table_size_final.is_some() {
                let mut prefixed = Vec::with_capacity(open.header_block.len() + 10);
                let final_size = self
                    .pending_table_size_final
                    .take()
                    .unwrap_or(self.encoder_table_size);
                if let Some(min_size) = self.pending_table_size_min.take()
                    && min_size < final_size
                {
                    hpack::encode_table_size_update(&mut prefixed, min_size);
                }
                hpack::encode_table_size_update(&mut prefixed, final_size);
                self.encoder_table_size = final_size;
                prefixed.extend_from_slice(&open.header_block);
                prefixed
            } else {
                open.header_block
            };

            let has_body = open.body.as_ref().is_some_and(|b| !b.is_empty());
            frame::write_headers_block(
                &mut self.out_buf,
                sid,
                &header_block,
                !has_body,
                self.peer_max_frame_size as usize,
            );
            let stream = ActiveStream {
                handle,
                is_head: open.is_head,
                headers_received: false,
                expected_content_length: None,
                received_body_bytes: 0,
                recv_window: i64::from(OUR_INITIAL_WINDOW_SIZE),
                send_window: i64::from(self.peer_initial_window_size),
                pending_body: if has_body { open.body } else { None },
                body_offset: 0,
                remote_closed: false,
            };
            self.streams.insert(sid, stream);
            if has_body {
                self.send_queue.push_back(sid);
            }
        }
        if self.draining {
            self.pending_opens.clear();
        }
        self.sync_in_flight();
    }

    fn enqueue_outbound_data(&mut self) {
        let mut budget = MAX_WRITE_BURST;
        let mut remaining_queue = self.send_queue.len();
        while remaining_queue > 0 && budget > 0 && self.conn_send_window > 0 {
            remaining_queue -= 1;
            let Some(sid) = self.send_queue.pop_front() else {
                break;
            };
            let Some(stream) = self.streams.get_mut(&sid) else {
                continue;
            };
            let Some(body) = stream.pending_body.as_ref() else {
                continue;
            };
            if stream.send_window <= 0 {
                self.send_queue.push_back(sid);
                continue;
            }
            let left = body.len().saturating_sub(stream.body_offset);
            let allowed = left
                .min(self.peer_max_frame_size as usize)
                .min(self.conn_send_window as usize)
                .min(stream.send_window as usize)
                .min(budget);
            if allowed == 0 {
                self.send_queue.push_back(sid);
                continue;
            }
            let end = stream.body_offset + allowed;
            let is_last = end == body.len();
            let flags = if is_last { frame::FLAG_END_STREAM } else { 0 };
            frame::write_frame(
                &mut self.out_buf,
                frame::FRAME_DATA,
                flags,
                sid,
                &body[stream.body_offset..end],
            );
            stream.body_offset = end;
            stream.send_window -= allowed as i64;
            self.conn_send_window -= allowed as i64;
            budget = budget.saturating_sub(allowed);
            if is_last {
                stream.pending_body = None;
            } else {
                self.send_queue.push_back(sid);
            }
        }
    }

    fn has_sendable_data(&self) -> bool {
        self.conn_send_window > 0
            && self.send_queue.iter().any(|sid| {
                self.streams
                    .get(sid)
                    .is_some_and(|s| s.pending_body.is_some() && s.send_window > 0)
            })
    }

    fn flush_outbound(&mut self) -> io::Result<bool> {
        // Flush any already-encrypted TLS records first so rustls's internal send buffer
        // has room before writing new plaintext frames.
        if self.io.flush_wire()? {
            return Ok(true);
        }
        while self.out_pos < self.out_buf.len() {
            match self.io.write_plaintext(&self.out_buf[self.out_pos..]) {
                Ok(0) => {
                    // rustls's plaintext writer returns Ok(0) when its internal 64 KiB
                    // encrypted send buffer is full. Drain TLS ciphertext before retrying.
                    if self.io.flush_wire()? {
                        break;
                    }
                    match self.io.write_plaintext(&self.out_buf[self.out_pos..]) {
                        Ok(0) => {
                            return Err(io::Error::new(
                                io::ErrorKind::WriteZero,
                                "HTTP/2 plaintext write zero after TLS flush",
                            ));
                        }
                        Ok(n) => {
                            self.out_pos += n;
                            self.last_activity = Instant::now();
                            if self.io.flush_wire()? {
                                break;
                            }
                        }
                        Err(err) if err.kind() == io::ErrorKind::WouldBlock => break,
                        Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
                        Err(err) => return Err(err),
                    }
                }
                Ok(n) => {
                    self.out_pos += n;
                    self.last_activity = Instant::now();
                    if self.io.flush_wire()? {
                        break;
                    }
                }
                Err(err) if err.kind() == io::ErrorKind::WouldBlock => break,
                Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
                Err(err) => return Err(err),
            }
        }
        if self.out_pos == self.out_buf.len() {
            self.out_buf.clear();
            self.out_pos = 0;
        } else if self.out_pos >= 32_768 {
            self.out_buf.drain(..self.out_pos);
            self.out_pos = 0;
        }
        let wire_pending = self.io.flush_wire()?;
        let has_more =
            wire_pending || self.out_pos < self.out_buf.len() || self.has_sendable_data();
        Ok(has_more)
    }

    fn process_frames(&mut self) -> Result<(), H2Error> {
        let buf = std::mem::take(&mut self.recv_buf);
        let mut cursor = 0usize;
        let mut result = Ok(());
        while buf.len() - cursor >= frame::HEADER_LEN {
            let mut hdr_bytes = [0u8; frame::HEADER_LEN];
            hdr_bytes.copy_from_slice(&buf[cursor..cursor + frame::HEADER_LEN]);
            let hdr = FrameHeader::decode(hdr_bytes);
            if hdr.length > OUR_MAX_FRAME_SIZE {
                self.send_goaway_and_close(frame::ERR_FRAME_SIZE_ERROR);
                result = Err(H2Error::Protocol("HTTP/2 frame exceeds MAX_FRAME_SIZE"));
                break;
            }
            let total = frame::HEADER_LEN + hdr.length as usize;
            if buf.len() - cursor < total {
                break;
            }
            let payload = &buf[cursor + frame::HEADER_LEN..cursor + total];
            cursor += total;
            #[cfg(test)]
            if let Some(conn) = self.conn.upgrade() {
                conn.frames_processed.fetch_add(1, Ordering::Relaxed);
            }
            if let Err(err) = self.handle_frame(hdr, payload) {
                result = Err(err);
                break;
            }
        }
        if cursor < buf.len() {
            let mut leftover = buf;
            leftover.drain(..cursor);
            self.recv_buf = leftover;
        } else {
            let mut reused = buf;
            reused.clear();
            self.recv_buf = reused;
        }
        result
    }

    fn handle_frame(&mut self, hdr: FrameHeader, payload: &[u8]) -> Result<(), H2Error> {
        if !self.saw_server_settings {
            if hdr.kind != frame::FRAME_SETTINGS
                || hdr.stream_id != 0
                || (hdr.flags & frame::FLAG_ACK) != 0
            {
                self.send_goaway_and_close(frame::ERR_PROTOCOL_ERROR);
                return Err(H2Error::Protocol(
                    "HTTP/2 server preface must begin with SETTINGS",
                ));
            }
            self.saw_server_settings = true;
        }

        if let Some(cont) = self.continuation.as_ref()
            && (hdr.kind != frame::FRAME_CONTINUATION || hdr.stream_id != cont.stream_id)
        {
            self.send_goaway_and_close(frame::ERR_PROTOCOL_ERROR);
            return Err(H2Error::Protocol("expected HTTP/2 CONTINUATION frame"));
        }

        match hdr.kind {
            frame::FRAME_SETTINGS => self.handle_settings(hdr, payload),
            frame::FRAME_PING => self.handle_ping(hdr, payload),
            frame::FRAME_WINDOW_UPDATE => self.handle_window_update(hdr, payload),
            frame::FRAME_HEADERS => self.handle_headers(hdr, payload),
            frame::FRAME_CONTINUATION => self.handle_continuation(hdr, payload),
            frame::FRAME_DATA => self.handle_data(hdr, payload),
            frame::FRAME_RST_STREAM => self.handle_rst_stream(hdr, payload),
            frame::FRAME_GOAWAY => self.handle_goaway(hdr, payload),
            frame::FRAME_PRIORITY => {
                if hdr.stream_id == 0 || payload.len() != 5 {
                    self.send_goaway_and_close(frame::ERR_PROTOCOL_ERROR);
                    return Err(H2Error::Protocol("invalid HTTP/2 PRIORITY frame"));
                }
                Ok(())
            }
            frame::FRAME_PUSH_PROMISE => {
                self.send_goaway_and_close(frame::ERR_PROTOCOL_ERROR);
                Err(H2Error::Protocol(
                    "unexpected HTTP/2 PUSH_PROMISE with ENABLE_PUSH=0",
                ))
            }
            // RFC 9113 §4.1: unknown extension frame types must be ignored.
            _ => Ok(()),
        }
    }

    fn handle_settings(&mut self, hdr: FrameHeader, payload: &[u8]) -> Result<(), H2Error> {
        if hdr.stream_id != 0 {
            self.send_goaway_and_close(frame::ERR_PROTOCOL_ERROR);
            return Err(H2Error::Protocol("HTTP/2 SETTINGS on non-zero stream"));
        }
        if (hdr.flags & frame::FLAG_ACK) != 0 {
            if !payload.is_empty() {
                self.send_goaway_and_close(frame::ERR_FRAME_SIZE_ERROR);
                return Err(H2Error::Protocol("HTTP/2 SETTINGS ACK with payload"));
            }
            return Ok(());
        }
        let settings = frame::parse_settings(payload).map_err(|code| {
            self.send_goaway_and_close(code);
            H2Error::Protocol("invalid HTTP/2 SETTINGS parameter")
        })?;
        for s in settings {
            match s {
                frame::Setting::EnablePush(true) => {
                    // RFC 9113 §6.5.2: server MUST NOT send SETTINGS_ENABLE_PUSH=1.
                    self.send_goaway_and_close(frame::ERR_PROTOCOL_ERROR);
                    return Err(H2Error::Protocol(
                        "server advertised SETTINGS_ENABLE_PUSH=1",
                    ));
                }
                frame::Setting::EnablePush(false) => {}
                frame::Setting::HeaderTableSize(new_size) => {
                    let target = (new_size as usize).min(hpack::DEFAULT_HEADER_TABLE_SIZE);
                    if target < self.encoder_table_size || self.pending_table_size_final.is_some() {
                        let min_so_far = self
                            .pending_table_size_min
                            .map_or(target, |prev| prev.min(target));
                        self.pending_table_size_min = Some(min_so_far);
                        self.pending_table_size_final = Some(target);
                    }
                }
                frame::Setting::MaxConcurrentStreams(max) => {
                    self.peer_max_concurrent = max;
                    if let Some(conn) = self.conn.upgrade() {
                        conn.max_concurrent.store(max, Ordering::Release);
                    }
                }
                frame::Setting::InitialWindowSize(new_size) => {
                    let delta = i64::from(new_size) - i64::from(self.peer_initial_window_size);
                    self.peer_initial_window_size = new_size;
                    for stream in self.streams.values_mut() {
                        stream.send_window += delta;
                        if stream.send_window > i64::from(frame::MAX_WINDOW_SIZE) {
                            self.send_goaway_and_close(frame::ERR_FLOW_CONTROL_ERROR);
                            return Err(H2Error::Protocol("HTTP/2 send window overflow"));
                        }
                    }
                }
                frame::Setting::MaxFrameSize(size) => {
                    self.peer_max_frame_size = size;
                }
                frame::Setting::MaxHeaderListSize(_) | frame::Setting::Unknown(_, _) => {}
            }
        }
        frame::write_settings_ack(&mut self.out_buf);
        Ok(())
    }

    fn handle_ping(&mut self, hdr: FrameHeader, payload: &[u8]) -> Result<(), H2Error> {
        if hdr.stream_id != 0 {
            self.send_goaway_and_close(frame::ERR_PROTOCOL_ERROR);
            return Err(H2Error::Protocol("HTTP/2 PING on non-zero stream"));
        }
        if payload.len() != 8 {
            self.send_goaway_and_close(frame::ERR_FRAME_SIZE_ERROR);
            return Err(H2Error::Protocol("invalid HTTP/2 PING length"));
        }
        if (hdr.flags & frame::FLAG_ACK) == 0 {
            let mut opaque = [0u8; 8];
            opaque.copy_from_slice(payload);
            frame::write_ping_ack(&mut self.out_buf, opaque);
        }
        Ok(())
    }

    fn handle_window_update(&mut self, hdr: FrameHeader, payload: &[u8]) -> Result<(), H2Error> {
        if payload.len() != 4 {
            self.send_goaway_and_close(frame::ERR_FRAME_SIZE_ERROR);
            return Err(H2Error::Protocol("invalid HTTP/2 WINDOW_UPDATE length"));
        }
        if hdr.stream_id != 0 && !self.is_opened_client_stream(hdr.stream_id) {
            self.send_goaway_and_close(frame::ERR_PROTOCOL_ERROR);
            return Err(H2Error::Protocol("HTTP/2 WINDOW_UPDATE on idle stream"));
        }
        let inc =
            u32::from_be_bytes([payload[0], payload[1], payload[2], payload[3]]) & 0x7fff_ffff;
        if inc == 0 {
            if hdr.stream_id == 0 {
                self.send_goaway_and_close(frame::ERR_PROTOCOL_ERROR);
                return Err(H2Error::Protocol("zero HTTP/2 connection WINDOW_UPDATE"));
            }
            if let Some(stream) = self.streams.remove(&hdr.stream_id) {
                frame::write_rst_stream(
                    &mut self.out_buf,
                    hdr.stream_id,
                    frame::ERR_PROTOCOL_ERROR,
                );
                stream
                    .handle
                    .fail(H2Error::Protocol("zero HTTP/2 stream WINDOW_UPDATE"));
                self.sync_in_flight();
            }
            return Ok(());
        }
        if hdr.stream_id == 0 {
            self.conn_send_window += i64::from(inc);
            if self.conn_send_window > i64::from(frame::MAX_WINDOW_SIZE) {
                self.send_goaway_and_close(frame::ERR_FLOW_CONTROL_ERROR);
                return Err(H2Error::Protocol("HTTP/2 connection send window overflow"));
            }
        } else if let Some(stream) = self.streams.get_mut(&hdr.stream_id) {
            stream.send_window += i64::from(inc);
            if stream.send_window > i64::from(frame::MAX_WINDOW_SIZE) {
                let Some(stream) = self.streams.remove(&hdr.stream_id) else {
                    return Ok(());
                };
                frame::write_rst_stream(
                    &mut self.out_buf,
                    hdr.stream_id,
                    frame::ERR_FLOW_CONTROL_ERROR,
                );
                stream
                    .handle
                    .fail(H2Error::Protocol("HTTP/2 stream send window overflow"));
                self.sync_in_flight();
            }
        }
        Ok(())
    }

    fn handle_headers(&mut self, hdr: FrameHeader, payload: &[u8]) -> Result<(), H2Error> {
        if !self.is_opened_client_stream(hdr.stream_id) {
            self.send_goaway_and_close(frame::ERR_PROTOCOL_ERROR);
            return Err(H2Error::Protocol(
                "HTTP/2 HEADERS on idle or unsolicited stream",
            ));
        }
        let frag = frame::headers_fragment(payload, hdr.flags).map_err(|code| {
            self.send_goaway_and_close(code);
            H2Error::Protocol("malformed HTTP/2 HEADERS framing")
        })?;
        let end_stream = (hdr.flags & frame::FLAG_END_STREAM) != 0;
        let end_headers = (hdr.flags & frame::FLAG_END_HEADERS) != 0;
        if end_headers {
            self.finish_header_block(hdr.stream_id, end_stream, frag)
        } else {
            if frag.len() > MAX_RAW_HEADER_BLOCK {
                self.send_goaway_and_close(frame::ERR_PROTOCOL_ERROR);
                return Err(H2Error::Protocol("HTTP/2 header block exceeds limit"));
            }
            self.continuation = Some(ContinuationState {
                stream_id: hdr.stream_id,
                end_stream,
                buf: frag.to_vec(),
            });
            Ok(())
        }
    }

    fn handle_continuation(&mut self, hdr: FrameHeader, payload: &[u8]) -> Result<(), H2Error> {
        let Some(mut cont) = self.continuation.take() else {
            self.send_goaway_and_close(frame::ERR_PROTOCOL_ERROR);
            return Err(H2Error::Protocol("unexpected HTTP/2 CONTINUATION"));
        };
        if cont.buf.len().saturating_add(payload.len()) > MAX_RAW_HEADER_BLOCK {
            self.send_goaway_and_close(frame::ERR_PROTOCOL_ERROR);
            return Err(H2Error::Protocol("HTTP/2 CONTINUATION exceeds limit"));
        }
        cont.buf.extend_from_slice(payload);
        if (hdr.flags & frame::FLAG_END_HEADERS) != 0 {
            self.finish_header_block(cont.stream_id, cont.end_stream, &cont.buf)
        } else {
            self.continuation = Some(cont);
            Ok(())
        }
    }

    fn finish_header_block(
        &mut self,
        stream_id: u32,
        end_stream: bool,
        block: &[u8],
    ) -> Result<(), H2Error> {
        // Always decode HPACK even if stream was locally cancelled so the dynamic table stays in sync.
        let raw = self.hpack.decode_block(block).map_err(|_| {
            self.send_goaway_and_close(0x9); // COMPRESSION_ERROR
            H2Error::Protocol("HTTP/2 HPACK decode error")
        })?;
        let Some(stream) = self.streams.get_mut(&stream_id) else {
            return Ok(());
        };
        if stream.headers_received {
            // Trailers (RFC 9113 §8.1): must end the stream and contain no pseudo-headers.
            if !end_stream || hpack::validate_response_headers(raw, true).is_err() {
                if let Some(stream) = self.streams.remove(&stream_id) {
                    frame::write_rst_stream(
                        &mut self.out_buf,
                        stream_id,
                        frame::ERR_PROTOCOL_ERROR,
                    );
                    stream
                        .handle
                        .fail(H2Error::Protocol("invalid HTTP/2 trailers"));
                    self.sync_in_flight();
                }
                return Ok(());
            }
            self.close_remote_stream(stream_id);
            return Ok(());
        }

        let (status, headers) = match hpack::validate_response_headers(raw, false) {
            Ok((Some(status), headers)) => (status, headers),
            _ => {
                if let Some(stream) = self.streams.remove(&stream_id) {
                    frame::write_rst_stream(
                        &mut self.out_buf,
                        stream_id,
                        frame::ERR_PROTOCOL_ERROR,
                    );
                    stream
                        .handle
                        .fail(H2Error::Protocol("malformed HTTP/2 response headers"));
                    self.sync_in_flight();
                }
                return Ok(());
            }
        };

        // RFC 9113 §8.1: skip interim 1xx informational responses (must not carry END_STREAM).
        if (100..200).contains(&status) {
            if end_stream && let Some(stream) = self.streams.remove(&stream_id) {
                frame::write_rst_stream(&mut self.out_buf, stream_id, frame::ERR_PROTOCOL_ERROR);
                stream
                    .handle
                    .fail(H2Error::Protocol("HTTP/2 1xx response with END_STREAM"));
                self.sync_in_flight();
            }
            return Ok(());
        }

        let expected_len = match parse_content_length(&headers) {
            Ok(len) => len,
            Err(()) => {
                if let Some(stream) = self.streams.remove(&stream_id) {
                    frame::write_rst_stream(
                        &mut self.out_buf,
                        stream_id,
                        frame::ERR_PROTOCOL_ERROR,
                    );
                    stream
                        .handle
                        .fail(H2Error::Protocol("invalid HTTP/2 Content-Length"));
                    self.sync_in_flight();
                }
                return Ok(());
            }
        };

        stream.headers_received = true;
        // HEAD, 204, and 304 responses cannot carry a message body on the wire, while
        // preserving any advertised Content-Length header (e.g. for bundle-uri HEAD probes).
        stream.expected_content_length = if stream.is_head || matches!(status, 204 | 304) {
            Some(0)
        } else {
            expected_len
        };
        {
            let mut st = stream
                .handle
                .state
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            st.head = Some(ResponseHead { status, headers });
            stream.handle.ready.notify_all();
        }
        if end_stream {
            self.close_remote_stream(stream_id);
        }
        Ok(())
    }

    fn handle_data(&mut self, hdr: FrameHeader, payload: &[u8]) -> Result<(), H2Error> {
        if !self.is_opened_client_stream(hdr.stream_id) {
            self.send_goaway_and_close(frame::ERR_PROTOCOL_ERROR);
            return Err(H2Error::Protocol("HTTP/2 DATA on idle or invalid stream"));
        }
        // RFC 9113 §6.9.1: connection flow control counts the full DATA payload including padding.
        let flow_len = hdr.length;
        self.conn_recv_window -= i64::from(flow_len);
        if self.conn_recv_window < 0 {
            self.send_goaway_and_close(frame::ERR_FLOW_CONTROL_ERROR);
            return Err(H2Error::Protocol(
                "HTTP/2 connection flow-control violation",
            ));
        }
        self.conn_unacked_recv = self.conn_unacked_recv.saturating_add(flow_len);
        if self.conn_unacked_recv >= CONN_WINDOW_REFILL_THRESHOLD {
            let inc = self.conn_unacked_recv;
            self.conn_unacked_recv = 0;
            self.conn_recv_window += i64::from(inc);
            frame::write_window_update(&mut self.out_buf, 0, inc);
        }

        let data = frame::strip_padding(payload, (hdr.flags & frame::FLAG_PADDED) != 0).map_err(
            |code| {
                self.send_goaway_and_close(code);
                H2Error::Protocol("malformed HTTP/2 DATA padding")
            },
        )?;
        let end_stream = (hdr.flags & frame::FLAG_END_STREAM) != 0;

        let Some(stream) = self.streams.get_mut(&hdr.stream_id) else {
            // Stream was opened by us and locally cancelled while DATA was in flight.
            return Ok(());
        };
        if !stream.headers_received {
            if let Some(stream) = self.streams.remove(&hdr.stream_id) {
                frame::write_rst_stream(
                    &mut self.out_buf,
                    hdr.stream_id,
                    frame::ERR_PROTOCOL_ERROR,
                );
                stream
                    .handle
                    .fail(H2Error::Protocol("HTTP/2 DATA before response HEADERS"));
                self.sync_in_flight();
            }
            return Ok(());
        }
        stream.recv_window -= i64::from(flow_len);
        if stream.recv_window < 0 {
            if let Some(stream) = self.streams.remove(&hdr.stream_id) {
                frame::write_rst_stream(
                    &mut self.out_buf,
                    hdr.stream_id,
                    frame::ERR_FLOW_CONTROL_ERROR,
                );
                stream
                    .handle
                    .fail(H2Error::Protocol("HTTP/2 stream flow-control violation"));
                self.sync_in_flight();
            }
            return Ok(());
        }
        // Padding bytes are never queued to the caller; immediately return their window credit.
        let pad_bytes = flow_len.saturating_sub(data.len() as u32);
        if pad_bytes > 0 && !end_stream {
            stream.recv_window += i64::from(pad_bytes);
            frame::write_window_update(&mut self.out_buf, hdr.stream_id, pad_bytes);
        }

        stream.received_body_bytes = stream.received_body_bytes.saturating_add(data.len() as u64);
        if stream
            .expected_content_length
            .is_some_and(|expected| stream.received_body_bytes > expected)
        {
            if let Some(stream) = self.streams.remove(&hdr.stream_id) {
                frame::write_rst_stream(
                    &mut self.out_buf,
                    hdr.stream_id,
                    frame::ERR_PROTOCOL_ERROR,
                );
                stream
                    .handle
                    .fail(H2Error::Protocol("HTTP/2 body exceeded Content-Length"));
                self.sync_in_flight();
            }
            return Ok(());
        }

        if !data.is_empty() {
            let mut st = stream
                .handle
                .state
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            // Coalesce small DATA frames up to 32 KiB per chunk so 1-byte DATA floods
            // cannot trigger millions of Vec allocations within a 4 MiB stream window.
            if let Some(back) = st.chunks.back_mut()
                && back.len().saturating_add(data.len()) <= DATA_COALESCE_CAP
            {
                back.extend_from_slice(data);
            } else {
                let mut chunk =
                    Vec::with_capacity(data.len().min(DATA_COALESCE_CAP).max(data.len()));
                chunk.extend_from_slice(data);
                st.chunks.push_back(chunk);
                #[cfg(test)]
                if let Some(conn) = self.conn.upgrade() {
                    conn.data_chunks_allocated.fetch_add(1, Ordering::Relaxed);
                }
            }
            stream.handle.ready.notify_all();
        }
        if end_stream {
            self.close_remote_stream(hdr.stream_id);
        }
        Ok(())
    }

    fn close_remote_stream(&mut self, stream_id: u32) {
        let Some(mut stream) = self.streams.remove(&stream_id) else {
            return;
        };
        if stream.pending_body.is_some() {
            frame::write_rst_stream(&mut self.out_buf, stream_id, frame::ERR_NO_ERROR);
        }
        stream.remote_closed = true;
        self.sync_in_flight();
        if let Some(expected) = stream.expected_content_length
            && stream.received_body_bytes != expected
        {
            stream.handle.fail(H2Error::Io(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "HTTP/2 response body truncated before Content-Length",
            )));
            return;
        }
        let mut st = stream
            .handle
            .state
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        st.eof = true;
        stream.handle.ready.notify_all();
    }

    fn handle_rst_stream(&mut self, hdr: FrameHeader, payload: &[u8]) -> Result<(), H2Error> {
        if !self.is_opened_client_stream(hdr.stream_id) {
            self.send_goaway_and_close(frame::ERR_PROTOCOL_ERROR);
            return Err(H2Error::Protocol(
                "HTTP/2 RST_STREAM on idle or invalid stream",
            ));
        }
        if payload.len() != 4 {
            self.send_goaway_and_close(frame::ERR_FRAME_SIZE_ERROR);
            return Err(H2Error::Protocol("invalid HTTP/2 RST_STREAM length"));
        }
        let code = u32::from_be_bytes([payload[0], payload[1], payload[2], payload[3]]);
        if let Some(stream) = self.streams.remove(&hdr.stream_id) {
            self.sync_in_flight();
            let err = if code == frame::ERR_REFUSED_STREAM && !stream.headers_received {
                H2Error::Unprocessed("HTTP/2 server refused stream")
            } else if code == frame::ERR_HTTP_1_1_REQUIRED {
                H2Error::Http11Required
            } else {
                H2Error::Protocol("HTTP/2 stream reset by peer")
            };
            stream.handle.fail(err);
        }
        Ok(())
    }

    fn handle_goaway(&mut self, hdr: FrameHeader, payload: &[u8]) -> Result<(), H2Error> {
        if hdr.stream_id != 0 {
            self.send_goaway_and_close(frame::ERR_PROTOCOL_ERROR);
            return Err(H2Error::Protocol("HTTP/2 GOAWAY on non-zero stream"));
        }
        if payload.len() < 8 {
            self.send_goaway_and_close(frame::ERR_FRAME_SIZE_ERROR);
            return Err(H2Error::Protocol("invalid HTTP/2 GOAWAY length"));
        }
        let last_stream_id =
            u32::from_be_bytes([payload[0], payload[1], payload[2], payload[3]]) & 0x7fff_ffff;
        let code = u32::from_be_bytes([payload[4], payload[5], payload[6], payload[7]]);
        self.set_draining();

        // Any queued opens not yet written to the wire are guaranteed unprocessed.
        self.pending_opens.clear();

        let unprocessed: Vec<u32> = self
            .streams
            .keys()
            .copied()
            .filter(|&sid| sid > last_stream_id)
            .collect();
        for sid in unprocessed {
            if let Some(stream) = self.streams.remove(&sid) {
                let err = if code == frame::ERR_HTTP_1_1_REQUIRED {
                    H2Error::Http11Required
                } else if !stream.headers_received {
                    H2Error::Unprocessed("HTTP/2 GOAWAY before stream processed")
                } else {
                    H2Error::Protocol("HTTP/2 peer sent GOAWAY")
                };
                stream.handle.fail(err);
            }
        }
        if code == frame::ERR_HTTP_1_1_REQUIRED {
            let rest: Vec<u32> = self.streams.keys().copied().collect();
            for sid in rest {
                if let Some(stream) = self.streams.remove(&sid) {
                    stream.handle.fail(H2Error::Http11Required);
                }
            }
        }
        self.sync_in_flight();
        Ok(())
    }

    fn handle_eof(&mut self) {
        self.set_draining();
        self.pending_opens.clear();
        for (sid, stream) in self.streams.drain() {
            // Reusing an idle pooled connection whose peer closed right before our stream arrived
            // is only retryable for idempotent requests (never for receive-pack POST).
            let err = if sid > 1 && !stream.headers_received {
                H2Error::AmbiguousDisconnect("HTTP/2 peer closed idle connection")
            } else {
                H2Error::Io(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "HTTP/2 connection closed unexpectedly",
                ))
            };
            stream.handle.fail(err);
        }
        self.sync_in_flight();
    }

    fn abort_all_io(&mut self, err: io::Error) {
        self.set_draining();
        self.pending_opens.clear();
        let kind = err.kind();
        let msg = err.to_string();
        for (sid, stream) in self.streams.drain() {
            let stream_err = if sid > 1
                && !stream.headers_received
                && matches!(
                    kind,
                    io::ErrorKind::BrokenPipe
                        | io::ErrorKind::ConnectionReset
                        | io::ErrorKind::UnexpectedEof
                ) {
                H2Error::AmbiguousDisconnect("HTTP/2 pooled connection reset before response")
            } else {
                H2Error::Io(io::Error::new(kind, msg.clone()))
            };
            stream.handle.fail(stream_err);
        }
        self.sync_in_flight();
    }

    fn abort_all(&mut self, err: H2Error) {
        self.set_draining();
        self.pending_opens.clear();
        let reason = match err {
            H2Error::Protocol(msg)
            | H2Error::Unprocessed(msg)
            | H2Error::AmbiguousDisconnect(msg) => msg,
            H2Error::Http11Required => "server requires HTTP/1.1",
            H2Error::Cancelled => "HTTP/2 cancelled",
            H2Error::Io(_) => "HTTP/2 I/O error",
        };
        for (_, stream) in self.streams.drain() {
            stream.handle.fail(H2Error::Protocol(reason));
        }
        self.sync_in_flight();
    }

    fn send_goaway_and_close(&mut self, code: u32) {
        self.set_draining();
        frame::write_goaway(&mut self.out_buf, 0, code);
        let _ = self.flush_outbound();
        self.io.close_gracefully();
    }
}

fn parse_content_length(headers: &HeaderMap) -> Result<Option<u64>, ()> {
    let mut parsed: Option<u64> = None;
    for val in headers.get_all(header::CONTENT_LENGTH) {
        let s = val.to_str().map_err(|_| ())?;
        if s.is_empty() || !s.bytes().all(|b| b.is_ascii_digit()) {
            return Err(());
        }
        let n = s.parse::<u64>().map_err(|_| ())?;
        if let Some(prev) = parsed
            && prev != n
        {
            return Err(());
        }
        parsed = Some(n);
    }
    Ok(parsed)
}
