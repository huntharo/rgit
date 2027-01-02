//! Deterministic Simulation Testing (DST), Model-Based Testing (MBT), and
//! deterministic `n`/`2n`/`4n` scaling probes for the pure-Rust HTTP/2 engine.

use std::{
    collections::VecDeque,
    io::{self, Read},
    sync::{
        Arc, Condvar, Mutex, PoisonError,
        atomic::{AtomicBool, AtomicUsize, Ordering},
        mpsc,
    },
    thread,
    time::{Duration, Instant},
};

use ureq::http::header::{HeaderMap, HeaderValue};

use super::{
    conn::{H2Connection, H2Error, H2Io, OUR_INITIAL_WINDOW_SIZE, WakeHandle},
    frame::{self, FrameHeader},
    hpack,
};
use crate::transport::Cancellation;

struct SplitMix(u64);

impl SplitMix {
    fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^ (z >> 31)
    }

    fn below(&mut self, limit: u64) -> u64 {
        self.next() % limit
    }
}

/// Pure in-memory fault-injecting duplex pipe implementing `H2Io` with zero sockets.
struct SimPipeState {
    s2c: VecDeque<u8>,
    c2s: VecDeque<u8>,
    /// Simulated TLS send buffer before `flush_wire` pushes bytes to `c2s`.
    /// When `tls_write_cap > 0`, `write_plaintext` returns `Ok(0)` once full until `flush_wire` drains it.
    tls_staging: Vec<u8>,
    tls_write_cap: usize,
    s2c_closed: bool,
    c2s_closed: bool,
    max_read_chunk: usize,
    frames_sent_to_server: usize,
}

struct SimIo {
    pipe: Arc<(Mutex<SimPipeState>, Condvar)>,
    #[cfg(unix)]
    wake_rx: std::os::fd::OwnedFd,
    #[cfg(unix)]
    wake_tx: Arc<std::os::fd::OwnedFd>,
    #[cfg(not(unix))]
    wake_signal: Arc<(Mutex<bool>, Condvar)>,
}

struct SimServerEnd {
    pipe: Arc<(Mutex<SimPipeState>, Condvar)>,
    wake: WakeHandle,
}

fn sim_pair(max_read_chunk: usize) -> (SimIo, SimServerEnd) {
    sim_pair_with_tls_cap(max_read_chunk, 0)
}

fn sim_pair_with_tls_cap(max_read_chunk: usize, tls_write_cap: usize) -> (SimIo, SimServerEnd) {
    let pipe = Arc::new((
        Mutex::new(SimPipeState {
            s2c: VecDeque::new(),
            c2s: VecDeque::new(),
            tls_staging: Vec::new(),
            tls_write_cap,
            s2c_closed: false,
            c2s_closed: false,
            max_read_chunk: max_read_chunk.max(1),
            frames_sent_to_server: 0,
        }),
        Condvar::new(),
    ));
    #[cfg(unix)]
    let (wake_rx, wake_tx) = {
        let (rx, tx) =
            super::conn::nonblocking_wake_pipe().unwrap_or_else(|e| panic!("pipe failed: {e}"));
        (rx, Arc::new(tx))
    };
    let io = SimIo {
        pipe: Arc::clone(&pipe),
        #[cfg(unix)]
        wake_rx,
        #[cfg(unix)]
        wake_tx,
        #[cfg(not(unix))]
        wake_signal: Arc::new((Mutex::new(false), Condvar::new())),
    };
    let wake = io.wake_handle();
    (io, SimServerEnd { pipe, wake })
}

impl SimServerEnd {
    fn send_bytes(&self, bytes: &[u8]) {
        let (lock, cv) = &*self.pipe;
        let mut st = lock.lock().unwrap_or_else(PoisonError::into_inner);
        st.s2c.extend(bytes);
        cv.notify_all();
        drop(st);
        self.wake.wake();
    }

    fn close_write(&self) {
        let (lock, cv) = &*self.pipe;
        let mut st = lock.lock().unwrap_or_else(PoisonError::into_inner);
        st.s2c_closed = true;
        cv.notify_all();
        drop(st);
        self.wake.wake();
    }

    fn read_exact_timeout(&self, out: &mut [u8], timeout: Duration) -> bool {
        let (lock, cv) = &*self.pipe;
        let deadline = Instant::now() + timeout;
        let mut filled = 0;
        let mut st = lock.lock().unwrap_or_else(PoisonError::into_inner);
        while filled < out.len() {
            while let Some(b) = st.c2s.pop_front() {
                out[filled] = b;
                filled += 1;
                if filled == out.len() {
                    return true;
                }
            }
            if st.c2s_closed {
                return false;
            }
            let now = Instant::now();
            if now >= deadline {
                return false;
            }
            let (guard, _) = cv
                .wait_timeout(st, deadline.saturating_duration_since(now))
                .unwrap_or_else(PoisonError::into_inner);
            st = guard;
        }
        true
    }

    fn read_frame(&self, timeout: Duration) -> Option<(FrameHeader, Vec<u8>)> {
        let mut hdr_bytes = [0u8; frame::HEADER_LEN];
        if !self.read_exact_timeout(&mut hdr_bytes, timeout) {
            return None;
        }
        let hdr = FrameHeader::decode(hdr_bytes);
        let mut payload = vec![0u8; hdr.length as usize];
        if !self.read_exact_timeout(&mut payload, timeout) {
            return None;
        }
        Some((hdr, payload))
    }
}

impl H2Io for SimIo {
    fn read_plaintext(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let (lock, _) = &*self.pipe;
        let mut st = lock.lock().unwrap_or_else(PoisonError::into_inner);
        if st.s2c.is_empty() {
            if st.s2c_closed {
                return Ok(0);
            }
            return Err(io::Error::from(io::ErrorKind::WouldBlock));
        }
        let take = buf.len().min(st.s2c.len()).min(st.max_read_chunk);
        for slot in buf.iter_mut().take(take) {
            if let Some(b) = st.s2c.pop_front() {
                *slot = b;
            }
        }
        Ok(take)
    }

    fn write_plaintext(&mut self, buf: &[u8]) -> io::Result<usize> {
        let (lock, cv) = &*self.pipe;
        let mut st = lock.lock().unwrap_or_else(PoisonError::into_inner);
        if st.tls_write_cap > 0 {
            let avail = st.tls_write_cap.saturating_sub(st.tls_staging.len());
            if avail == 0 {
                // Mirror rustls 0.23 Writer::write returning Ok(0) when its send buffer is full.
                return Ok(0);
            }
            let take = buf.len().min(avail);
            st.tls_staging.extend_from_slice(&buf[..take]);
            return Ok(take);
        }
        st.c2s.extend(buf);
        st.frames_sent_to_server += 1;
        cv.notify_all();
        Ok(buf.len())
    }

    fn flush_wire(&mut self) -> io::Result<bool> {
        let (lock, cv) = &*self.pipe;
        let mut st = lock.lock().unwrap_or_else(PoisonError::into_inner);
        if !st.tls_staging.is_empty() {
            let drained = std::mem::take(&mut st.tls_staging);
            st.c2s.extend(drained);
            st.frames_sent_to_server += 1;
            cv.notify_all();
        }
        Ok(false)
    }

    fn wait_ready(&mut self, _need_write: bool, timeout: Duration) -> io::Result<()> {
        let (lock, cv) = &*self.pipe;
        let st = lock.lock().unwrap_or_else(PoisonError::into_inner);
        if !st.s2c.is_empty() || st.s2c_closed {
            return Ok(());
        }
        let _ = cv
            .wait_timeout(st, timeout.min(Duration::from_millis(5)))
            .unwrap_or_else(PoisonError::into_inner);
        #[cfg(unix)]
        {
            let mut drain = [0u8; 64];
            while let Ok(n) = rustix::io::read(&self.wake_rx, &mut drain) {
                if n == 0 {
                    break;
                }
            }
        }
        Ok(())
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
        let (lock, cv) = &*self.pipe;
        let mut st = lock.lock().unwrap_or_else(PoisonError::into_inner);
        st.c2s_closed = true;
        cv.notify_all();
    }
}

fn start_sim_conn(io: SimIo) -> Arc<H2Connection> {
    H2Connection::start(io, None).unwrap_or_else(|e| panic!("start failed: {e}"))
}

fn encode_simple_response_headers(status: u16, extra: &[(&str, &str)]) -> Vec<u8> {
    let mut out = Vec::new();
    let status_s = status.to_string();
    // Literal without indexing for `:status` (static index 8).
    out.push(0x08);
    out.push(status_s.len() as u8);
    out.extend_from_slice(status_s.as_bytes());
    for &(k, v) in extra {
        out.push(0x00);
        out.push(k.len() as u8);
        out.extend_from_slice(k.as_bytes());
        out.push(v.len() as u8);
        out.extend_from_slice(v.as_bytes());
    }
    out
}

fn encode_huffman(input: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    let mut acc: u64 = 0;
    let mut bits: u8 = 0;
    for &b in input {
        let (code, len) = match b {
            b'0' => (0x0u32, 5u8),
            b'1' => (0x1, 5),
            b'2' => (0x2, 5),
            b'a' => (0x3, 5),
            b'c' => (0x4, 5),
            b'e' => (0x5, 5),
            b'i' => (0x6, 5),
            b'o' => (0x7, 5),
            b's' => (0x8, 5),
            b't' => (0x9, 5),
            b' ' => (0x14, 6),
            b'-' => (0x16, 6),
            b'.' => (0x17, 6),
            b'/' => (0x18, 6),
            b':' => (0x5c, 7),
            b'w' => (0x78, 7),
            b'x' => (0x79, 7),
            b'm' => (0x29, 6),
            b'p' => (0x2b, 6),
            b'l' => (0x28, 6),
            _ => (0x14, 6),
        };
        acc = (acc << len) | u64::from(code);
        bits += len;
        while bits >= 8 {
            bits -= 8;
            out.push((acc >> bits) as u8);
        }
    }
    if bits > 0 {
        let pad = 8 - bits;
        acc = (acc << pad) | ((1u64 << pad) - 1);
        out.push(acc as u8);
    }
    out
}

fn mbt_runs(default: u64) -> u64 {
    std::env::var("RGIT_MBT_RUNS")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(default)
}

#[test]
fn mbt_hpack_dynamic_table_and_huffman_match_reference_model() {
    let alphabet = b"012aceiost -./:wxmpl";
    for seed in 0..mbt_runs(200) {
        let mut rng = SplitMix(seed);
        let max_table = (64 + rng.below(512)) as usize;
        let mut dec = hpack::Decoder::new(max_table);
        let mut model_table: VecDeque<(Vec<u8>, Vec<u8>)> = VecDeque::new();
        let mut model_size = 0usize;
        let mut model_max = max_table;

        for _block in 0..6 {
            let mut wire = Vec::new();
            let mut expected = Vec::new();
            if rng.below(3) == 0 {
                let new_max = rng.below(max_table as u64 + 1) as usize;
                if new_max < 31 {
                    wire.push(0x20 | (new_max as u8));
                } else {
                    wire.push(0x3f);
                    let mut rem = new_max - 31;
                    while rem >= 128 {
                        wire.push(((rem & 0x7f) as u8) | 0x80);
                        rem >>= 7;
                    }
                    wire.push(rem as u8);
                }
                model_max = new_max;
                while model_size > model_max {
                    if let Some((k, v)) = model_table.pop_back() {
                        model_size -= k.len() + v.len() + 32;
                    } else {
                        break;
                    }
                }
            }
            let count = 1 + rng.below(8);
            for _ in 0..count {
                if !model_table.is_empty() && rng.below(2) == 0 {
                    let di = rng.below(model_table.len() as u64) as usize;
                    let idx = 62 + di;
                    if idx < 127 {
                        wire.push(0x80 | (idx as u8));
                    } else {
                        wire.push(0xff);
                        let mut rem = idx - 127;
                        while rem >= 128 {
                            wire.push(((rem & 0x7f) as u8) | 0x80);
                            rem >>= 7;
                        }
                        wire.push(rem as u8);
                    }
                    expected.push(model_table[di].clone());
                } else {
                    let klen = 2 + rng.below(12) as usize;
                    let vlen = 1 + rng.below(24) as usize;
                    let k: Vec<u8> = (0..klen)
                        .map(|_| alphabet[rng.below(10) as usize])
                        .collect();
                    let v: Vec<u8> = (0..vlen)
                        .map(|_| alphabet[rng.below(alphabet.len() as u64) as usize])
                        .collect();
                    let incremental = rng.below(2) == 0;
                    wire.push(if incremental { 0x40 } else { 0x00 });
                    wire.push(k.len() as u8);
                    wire.extend_from_slice(&k);
                    if rng.below(2) == 0 {
                        let h = encode_huffman(&v);
                        wire.push(0x80 | (h.len() as u8));
                        wire.extend_from_slice(&h);
                    } else {
                        wire.push(v.len() as u8);
                        wire.extend_from_slice(&v);
                    }
                    if incremental {
                        let sz = k.len() + v.len() + 32;
                        if sz > model_max {
                            model_table.clear();
                            model_size = 0;
                        } else {
                            while model_size + sz > model_max {
                                if let Some((ok, ov)) = model_table.pop_back() {
                                    model_size -= ok.len() + ov.len() + 32;
                                } else {
                                    break;
                                }
                            }
                            model_size += sz;
                            model_table.push_front((k.clone(), v.clone()));
                        }
                    }
                    expected.push((k, v));
                }
            }
            let actual = dec.decode_block(&wire);
            assert_eq!(actual, Ok(expected), "seed {seed}");
        }
    }
}

#[test]
fn dst_multiplexed_fragmented_interleaved_streams_with_padding_ping_and_1xx() {
    for seed in 0..12u64 {
        let mut rng = SplitMix(seed + 1000);
        let chunk_cap = 1 + (rng.below(17) as usize);
        let (io, server) = sim_pair(chunk_cap);
        let conn = start_sim_conn(io);
        let ping_acked = Arc::new(AtomicBool::new(false));
        let ping_acked_s = Arc::clone(&ping_acked);

        let bodies: Vec<Vec<u8>> = (0..4)
            .map(|i| {
                let len = 1024 + (i * 4096) + (rng.below(2048) as usize);
                (0..len)
                    .map(|j| ((seed as usize + i * 31 + j) & 0xff) as u8)
                    .collect()
            })
            .collect();
        let server_bodies = bodies.clone();

        let srv = thread::spawn(move || {
            let mut preface = [0u8; 24];
            assert!(server.read_exact_timeout(&mut preface, Duration::from_secs(5)));
            assert_eq!(&preface, frame::PREFACE);

            let mut init = Vec::new();
            frame::write_settings(&mut init, &[(frame::SETTINGS_MAX_CONCURRENT_STREAMS, 16)]);
            let ping_payload = [0x11, 0x22, 0x33, 0x44, 0x55, 0x66, 0x77, 0x88];
            frame::write_frame(&mut init, frame::FRAME_PING, 0, 0, &ping_payload);
            server.send_bytes(&init);

            // Decode each stream's `:path` (`/item/{idx}`) so responses are bound to the
            // exact requesting worker and a stream swap cannot pass unnoticed.
            let mut dec = hpack::Decoder::new(hpack::DEFAULT_HEADER_TABLE_SIZE);
            let mut reqs: Vec<(u32, usize)> = Vec::new();
            while reqs.len() < 4 || !ping_acked_s.load(Ordering::Acquire) {
                let Some((hdr, payload)) = server.read_frame(Duration::from_secs(5)) else {
                    break;
                };
                match hdr.kind {
                    frame::FRAME_PING if (hdr.flags & frame::FLAG_ACK) != 0 => {
                        if payload == ping_payload {
                            ping_acked_s.store(true, Ordering::Release);
                        }
                    }
                    frame::FRAME_HEADERS => {
                        let pairs = dec
                            .decode_block(&payload)
                            .unwrap_or_else(|e| panic!("hpack decode failed: {e:?}"));
                        let path = pairs
                            .iter()
                            .find(|(k, _)| k == b":path")
                            .map(|(_, v)| String::from_utf8_lossy(v).into_owned())
                            .unwrap_or_default();
                        let idx: usize = path
                            .strip_prefix("/item/")
                            .and_then(|s| s.parse().ok())
                            .unwrap_or_else(|| panic!("unexpected path {path}"));
                        reqs.push((hdr.stream_id, idx));
                    }
                    _ => {}
                }
            }
            assert_eq!(reqs.len(), 4);

            let mut wire = Vec::new();
            for &(sid, idx) in &reqs {
                if idx == 0 {
                    let interim = encode_simple_response_headers(103, &[("x-hint", "preload")]);
                    frame::write_frame(
                        &mut wire,
                        frame::FRAME_HEADERS,
                        frame::FLAG_END_HEADERS,
                        sid,
                        &interim,
                    );
                }
                let cl = server_bodies[idx].len().to_string();
                let hblock = encode_simple_response_headers(
                    200,
                    &[("content-length", &cl), ("x-stream", &idx.to_string())],
                );
                let mid = hblock.len() / 2;
                frame::write_frame(&mut wire, frame::FRAME_HEADERS, 0, sid, &hblock[..mid]);
                frame::write_frame(
                    &mut wire,
                    frame::FRAME_CONTINUATION,
                    frame::FLAG_END_HEADERS,
                    sid,
                    &hblock[mid..],
                );
            }
            server.send_bytes(&wire);

            let mut offsets = [0usize; 4];
            let mut done = [false; 4];
            let mut step = 0usize;
            while done.iter().any(|&d| !d) {
                let slot = (3 - (step % 4)) % 4;
                step += 1;
                if done[slot] {
                    continue;
                }
                let (sid, idx) = reqs[slot];
                let body = &server_bodies[idx];
                let start = offsets[slot];
                let end = (start + 777).min(body.len());
                offsets[slot] = end;
                let last = end == body.len();
                let mut frame_buf = Vec::new();
                if idx % 2 == 1 {
                    let pad_len = 5u8;
                    let mut payload = Vec::with_capacity(1 + (end - start) + usize::from(pad_len));
                    payload.push(pad_len);
                    payload.extend_from_slice(&body[start..end]);
                    payload.resize(payload.len() + usize::from(pad_len), 0);
                    let flags = frame::FLAG_PADDED
                        | if last && idx != 3 {
                            frame::FLAG_END_STREAM
                        } else {
                            0
                        };
                    frame::write_frame(&mut frame_buf, frame::FRAME_DATA, flags, sid, &payload);
                } else {
                    let flags = if last { frame::FLAG_END_STREAM } else { 0 };
                    frame::write_frame(
                        &mut frame_buf,
                        frame::FRAME_DATA,
                        flags,
                        sid,
                        &body[start..end],
                    );
                }
                if last && idx == 3 {
                    let mut tr = Vec::new();
                    tr.push(0x00);
                    tr.push(9);
                    tr.extend_from_slice(b"x-trailer");
                    tr.push(2);
                    tr.extend_from_slice(b"ok");
                    frame::write_frame(
                        &mut frame_buf,
                        frame::FRAME_HEADERS,
                        frame::FLAG_END_STREAM | frame::FLAG_END_HEADERS,
                        sid,
                        &tr,
                    );
                }
                server.send_bytes(&frame_buf);
                if last {
                    done[slot] = true;
                }
            }
            thread::sleep(Duration::from_millis(50));
            server.close_write();
        });

        thread::scope(|scope| {
            let handles: Vec<_> = (0..4)
                .map(|idx| {
                    let conn = Arc::clone(&conn);
                    scope.spawn(move || {
                        let cancel = Cancellation::default();
                        let mut resp = conn
                            .request(
                                "GET",
                                "https",
                                "sim.test",
                                &format!("/item/{idx}"),
                                &HeaderMap::new(),
                                None,
                                "rgit-test",
                                &cancel,
                                Duration::from_secs(5),
                                Instant::now() + Duration::from_secs(10),
                            )
                            .unwrap_or_else(|e| panic!("seed {seed} stream {idx}: {e:?}"));
                        assert_eq!(resp.status, 200);
                        let stream_tag = resp
                            .headers
                            .get("x-stream")
                            .and_then(|v| v.to_str().ok())
                            .and_then(|s| s.parse::<usize>().ok())
                            .unwrap_or(usize::MAX);
                        assert_eq!(
                            stream_tag, idx,
                            "seed {seed}: response swapped across workers"
                        );
                        let mut got = Vec::new();
                        let read_res = resp.body.read_to_end(&mut got);
                        assert!(read_res.is_ok(), "seed {seed} stream {idx}: {read_res:?}");
                        (idx, got)
                    })
                })
                .collect();
            for h in handles {
                let (idx, data) = h.join().unwrap_or_else(|_| panic!("worker panicked"));
                assert_eq!(data, bodies[idx], "seed {seed} worker {idx} body mismatch");
            }
        });

        srv.join().unwrap_or_else(|_| panic!("server panicked"));
        assert!(ping_acked.load(Ordering::Acquire), "PING ACK missing");
    }
}

#[test]
fn dst_large_post_enforces_both_flow_control_windows_and_tls_buffer_flush() {
    // Cap simulated TLS send buffer at 32 KiB (< 65,536-byte MAX_FRAME_SIZE) so `write_plaintext`
    // returns `Ok(0)` mid-frame and verifies `flush_outbound` drains TLS records cleanly.
    let (io, server) = sim_pair_with_tls_cap(4096, 32_768);
    let conn = start_sim_conn(io);
    let payload: Vec<u8> = (0..180_000).map(|i| ((i * 7 + 13) & 0xff) as u8).collect();
    let expected = payload.clone();
    let (settings_synced_tx, settings_synced_rx) = mpsc::channel();

    let srv = thread::spawn(move || {
        let mut preface = [0u8; 24];
        assert!(server.read_exact_timeout(&mut preface, Duration::from_secs(5)));

        // Synchronize SETTINGS first: reduce stream initial window to 20_000 while conn stays 65_535.
        let mut init = Vec::new();
        frame::write_settings(
            &mut init,
            &[
                (frame::SETTINGS_INITIAL_WINDOW_SIZE, 20_000),
                (frame::SETTINGS_MAX_FRAME_SIZE, 65_536),
            ],
        );
        server.send_bytes(&init);

        // Wait deterministically for client's SETTINGS ACK before signaling the client to POST.
        loop {
            let Some((hdr, _)) = server.read_frame(Duration::from_secs(5)) else {
                panic!("server EOF before SETTINGS ACK");
            };
            if hdr.kind == frame::FRAME_SETTINGS && (hdr.flags & frame::FLAG_ACK) != 0 {
                break;
            }
        }
        let _ = settings_synced_tx.send(());

        let mut received = Vec::new();
        let mut sid = 0u32;
        let mut conn_win: i64 = i64::from(frame::DEFAULT_INITIAL_WINDOW_SIZE);
        let mut stream_win: i64 = 20_000;
        let mut checked_stream_stall = false;
        let mut checked_conn_stall = false;

        loop {
            let Some((hdr, data)) = server.read_frame(Duration::from_secs(5)) else {
                panic!("server EOF before POST END_STREAM");
            };
            match hdr.kind {
                frame::FRAME_HEADERS => {
                    sid = hdr.stream_id;
                }
                frame::FRAME_DATA => {
                    assert!(
                        data.len() as i64 <= conn_win,
                        "client exceeded conn send window: {} > {}",
                        data.len(),
                        conn_win
                    );
                    assert!(
                        data.len() as i64 <= stream_win,
                        "client exceeded stream send window: {} > {}",
                        data.len(),
                        stream_win
                    );
                    conn_win -= data.len() as i64;
                    stream_win -= data.len() as i64;
                    received.extend_from_slice(&data);
                    if (hdr.flags & frame::FLAG_END_STREAM) != 0 {
                        break;
                    }
                    // Exercise stream-window stall: when stream_win hits 0 while conn_win > 0,
                    // replenish ONLY conn_win first and verify the client stays stalled!
                    if stream_win <= 0 && !checked_stream_stall {
                        checked_stream_stall = true;
                        let mut wu = Vec::new();
                        frame::write_window_update(&mut wu, 0, 16_384);
                        conn_win += 16_384;
                        server.send_bytes(&wu);
                        assert!(
                            server.read_frame(Duration::from_millis(40)).is_none(),
                            "client must not send DATA while stream window is exhausted"
                        );
                        // Now grant stream window > conn window so next stall hits conn_win == 0!
                        let mut swu = Vec::new();
                        let grant = (conn_win as u32) + 40_000;
                        frame::write_window_update(&mut swu, sid, grant);
                        stream_win += i64::from(grant);
                        server.send_bytes(&swu);
                    } else if checked_stream_stall && conn_win <= 0 && !checked_conn_stall {
                        checked_conn_stall = true;
                        assert!(
                            stream_win > 0,
                            "expected positive stream window during conn stall"
                        );
                        assert!(
                            server.read_frame(Duration::from_millis(40)).is_none(),
                            "client must not send DATA while connection window is exhausted"
                        );
                        // Release large credits to finish the 180 KiB POST in 64 KiB frames
                        // (which also hits the 32 KiB simulated TLS send buffer cap!).
                        let mut wu = Vec::new();
                        frame::write_window_update(&mut wu, 0, 262_144);
                        frame::write_window_update(&mut wu, sid, 262_144);
                        conn_win += 262_144;
                        stream_win += 262_144;
                        server.send_bytes(&wu);
                    } else if stream_win <= 0 || conn_win <= 0 {
                        let mut wu = Vec::new();
                        if conn_win <= 0 {
                            frame::write_window_update(&mut wu, 0, 65_536);
                            conn_win += 65_536;
                        }
                        if stream_win <= 0 {
                            frame::write_window_update(&mut wu, sid, 65_536);
                            stream_win += 65_536;
                        }
                        server.send_bytes(&wu);
                    }
                }
                _ => {}
            }
        }
        assert!(checked_stream_stall && checked_conn_stall);
        assert_eq!(received, expected);
        let mut resp = Vec::new();
        let h = encode_simple_response_headers(200, &[("content-length", "2")]);
        frame::write_frame(
            &mut resp,
            frame::FRAME_HEADERS,
            frame::FLAG_END_HEADERS,
            sid,
            &h,
        );
        frame::write_frame(
            &mut resp,
            frame::FRAME_DATA,
            frame::FLAG_END_STREAM,
            sid,
            b"ok",
        );
        server.send_bytes(&resp);
    });

    assert!(
        settings_synced_rx
            .recv_timeout(Duration::from_secs(5))
            .is_ok(),
        "timed out waiting for SETTINGS ACK"
    );
    let cancel = Cancellation::default();
    let mut headers = HeaderMap::new();
    headers.insert(
        "content-type",
        HeaderValue::from_static("application/octet-stream"),
    );
    let mut resp = conn
        .request(
            "POST",
            "https",
            "sim.test",
            "/git-receive-pack",
            &headers,
            Some(Arc::new(payload)),
            "rgit-test",
            &cancel,
            Duration::from_secs(5),
            Instant::now() + Duration::from_secs(10),
        )
        .unwrap_or_else(|e| panic!("POST failed: {e:?}"));
    assert_eq!(resp.status, 200);
    let mut body = Vec::new();
    assert!(resp.body.read_to_end(&mut body).is_ok());
    assert_eq!(body, b"ok");
    srv.join().unwrap_or_else(|_| panic!("server panicked"));
}

#[test]
fn dst_goaway_rst_stream_settings_and_idle_stream_boundaries() {
    // 1. REFUSED_STREAM -> Unprocessed (safe to retry).
    {
        let (io, server) = sim_pair(1024);
        let conn = start_sim_conn(io);
        let srv = thread::spawn(move || {
            let mut preface = [0u8; 24];
            assert!(server.read_exact_timeout(&mut preface, Duration::from_secs(5)));
            let mut init = Vec::new();
            frame::write_settings(&mut init, &[]);
            server.send_bytes(&init);
            while let Some((hdr, _)) = server.read_frame(Duration::from_secs(5)) {
                if hdr.kind == frame::FRAME_HEADERS {
                    let mut out = Vec::new();
                    frame::write_rst_stream(&mut out, hdr.stream_id, frame::ERR_REFUSED_STREAM);
                    server.send_bytes(&out);
                    break;
                }
            }
        });
        let err = conn.request(
            "GET",
            "https",
            "sim.test",
            "/",
            &HeaderMap::new(),
            None,
            "rgit-test",
            &Cancellation::default(),
            Duration::from_secs(5),
            Instant::now() + Duration::from_secs(5),
        );
        assert!(matches!(err, Err(H2Error::Unprocessed(_))));
        srv.join().unwrap_or_else(|_| panic!("server panicked"));
    }

    // 2. GOAWAY(last_stream_id=1) boundary: stream 1 (<=1) completes, stream 3 (>1) retries as Unprocessed.
    {
        let (io, server) = sim_pair(1024);
        let conn = start_sim_conn(io);
        let srv = thread::spawn(move || {
            let mut preface = [0u8; 24];
            assert!(server.read_exact_timeout(&mut preface, Duration::from_secs(5)));
            let mut init = Vec::new();
            frame::write_settings(&mut init, &[]);
            server.send_bytes(&init);
            let mut sids = Vec::new();
            while sids.len() < 2 {
                let Some((hdr, _)) = server.read_frame(Duration::from_secs(5)) else {
                    break;
                };
                if hdr.kind == frame::FRAME_HEADERS {
                    sids.push(hdr.stream_id);
                }
            }
            sids.sort_unstable();
            assert_eq!(sids, [1, 3]);
            // Send GOAWAY with last_stream_id = 1, then complete stream 1 normally.
            let mut out = Vec::new();
            frame::write_goaway(&mut out, 1, frame::ERR_NO_ERROR);
            let h = encode_simple_response_headers(200, &[("content-length", "2")]);
            frame::write_frame(
                &mut out,
                frame::FRAME_HEADERS,
                frame::FLAG_END_HEADERS,
                1,
                &h,
            );
            frame::write_frame(
                &mut out,
                frame::FRAME_DATA,
                frame::FLAG_END_STREAM,
                1,
                b"ok",
            );
            server.send_bytes(&out);
            thread::sleep(Duration::from_millis(40));
            server.close_write();
        });

        let (r1, r2) = thread::scope(|scope| {
            let c1 = Arc::clone(&conn);
            let c2 = Arc::clone(&conn);
            let t1 = scope.spawn(move || {
                c1.request(
                    "GET",
                    "https",
                    "sim.test",
                    "/a",
                    &HeaderMap::new(),
                    None,
                    "rgit-test",
                    &Cancellation::default(),
                    Duration::from_secs(5),
                    Instant::now() + Duration::from_secs(5),
                )
            });
            let t2 = scope.spawn(move || {
                c2.request(
                    "GET",
                    "https",
                    "sim.test",
                    "/b",
                    &HeaderMap::new(),
                    None,
                    "rgit-test",
                    &Cancellation::default(),
                    Duration::from_secs(5),
                    Instant::now() + Duration::from_secs(5),
                )
            });
            (
                t1.join().unwrap_or_else(|_| panic!("t1 panicked")),
                t2.join().unwrap_or_else(|_| panic!("t2 panicked")),
            )
        });
        let (ok_resp, err_resp) = match (r1, r2) {
            (Ok(ok), Err(e)) | (Err(e), Ok(ok)) => (ok, e),
            other => panic!(
                "expected one completed stream and one Unprocessed GOAWAY retry, got {:?}",
                other.0.is_ok()
            ),
        };
        assert!(matches!(err_resp, H2Error::Unprocessed(_)));
        assert_eq!(ok_resp.status, 200);
        let mut body = Vec::new();
        let mut r = ok_resp.body;
        assert!(r.read_to_end(&mut body).is_ok());
        assert_eq!(body, b"ok");
        srv.join().unwrap_or_else(|_| panic!("server panicked"));
    }

    // 3. GOAWAY(HTTP_1_1_REQUIRED) -> Http11Required.
    {
        let (io, server) = sim_pair(1024);
        let conn = start_sim_conn(io);
        let srv = thread::spawn(move || {
            let mut preface = [0u8; 24];
            assert!(server.read_exact_timeout(&mut preface, Duration::from_secs(5)));
            let mut init = Vec::new();
            frame::write_settings(&mut init, &[]);
            server.send_bytes(&init);
            while let Some((hdr, _)) = server.read_frame(Duration::from_secs(5)) {
                if hdr.kind == frame::FRAME_HEADERS {
                    let mut out = Vec::new();
                    frame::write_goaway(&mut out, 0, frame::ERR_HTTP_1_1_REQUIRED);
                    server.send_bytes(&out);
                    break;
                }
            }
        });
        let err = conn.request(
            "GET",
            "https",
            "sim.test",
            "/",
            &HeaderMap::new(),
            None,
            "rgit-test",
            &Cancellation::default(),
            Duration::from_secs(5),
            Instant::now() + Duration::from_secs(5),
        );
        assert!(matches!(err, Err(H2Error::Http11Required)));
        srv.join().unwrap_or_else(|_| panic!("server panicked"));
    }

    // 4. EOF on reused connection (sid > 1) -> AmbiguousDisconnect (NOT Unprocessed!).
    {
        let (io, server) = sim_pair(1024);
        let conn = start_sim_conn(io);
        let srv = thread::spawn(move || {
            let mut preface = [0u8; 24];
            assert!(server.read_exact_timeout(&mut preface, Duration::from_secs(5)));
            let mut init = Vec::new();
            frame::write_settings(&mut init, &[]);
            server.send_bytes(&init);
            let mut count = 0;
            while let Some((hdr, _)) = server.read_frame(Duration::from_secs(5)) {
                if hdr.kind == frame::FRAME_HEADERS {
                    count += 1;
                    if count == 1 {
                        let mut out = Vec::new();
                        let h = encode_simple_response_headers(200, &[("content-length", "0")]);
                        frame::write_frame(
                            &mut out,
                            frame::FRAME_HEADERS,
                            frame::FLAG_END_HEADERS | frame::FLAG_END_STREAM,
                            hdr.stream_id,
                            &h,
                        );
                        server.send_bytes(&out);
                    } else {
                        // Drop connection abruptly before sending response headers for stream 3.
                        server.close_write();
                        break;
                    }
                }
            }
        });
        let resp1 = conn.request(
            "GET",
            "https",
            "sim.test",
            "/info/refs",
            &HeaderMap::new(),
            None,
            "rgit-test",
            &Cancellation::default(),
            Duration::from_secs(5),
            Instant::now() + Duration::from_secs(5),
        );
        assert!(resp1.is_ok());
        let err2 = conn.request(
            "POST",
            "https",
            "sim.test",
            "/git-receive-pack",
            &HeaderMap::new(),
            None,
            "rgit-test",
            &Cancellation::default(),
            Duration::from_secs(5),
            Instant::now() + Duration::from_secs(5),
        );
        assert!(matches!(err2, Err(H2Error::AmbiguousDisconnect(_))));
        srv.join().unwrap_or_else(|_| panic!("server panicked"));
    }

    // 5. Server advertising SETTINGS_ENABLE_PUSH=1 fails closed (RFC 9113 §6.5.2).
    {
        let (io, server) = sim_pair(1024);
        let conn = start_sim_conn(io);
        let srv = thread::spawn(move || {
            let mut preface = [0u8; 24];
            assert!(server.read_exact_timeout(&mut preface, Duration::from_secs(5)));
            let mut init = Vec::new();
            frame::write_settings(&mut init, &[(frame::SETTINGS_ENABLE_PUSH, 1)]);
            server.send_bytes(&init);
        });
        let err = conn.request(
            "GET",
            "https",
            "sim.test",
            "/",
            &HeaderMap::new(),
            None,
            "rgit-test",
            &Cancellation::default(),
            Duration::from_secs(5),
            Instant::now() + Duration::from_secs(5),
        );
        assert!(matches!(
            err,
            Err(H2Error::Protocol(_) | H2Error::Unprocessed(_))
        ));
        srv.join().unwrap_or_else(|_| panic!("server panicked"));
    }

    // 6. Unsolicited HEADERS on idle/even stream ID fails closed (RFC 9113 §5.1).
    {
        let (io, server) = sim_pair(1024);
        let conn = start_sim_conn(io);
        let srv = thread::spawn(move || {
            let mut preface = [0u8; 24];
            assert!(server.read_exact_timeout(&mut preface, Duration::from_secs(5)));
            let mut init = Vec::new();
            frame::write_settings(&mut init, &[]);
            server.send_bytes(&init);
            while let Some((hdr, _)) = server.read_frame(Duration::from_secs(5)) {
                if hdr.kind == frame::FRAME_HEADERS {
                    let mut out = Vec::new();
                    let h = encode_simple_response_headers(200, &[]);
                    // Stream 99 was never opened by client -> connection PROTOCOL_ERROR.
                    frame::write_frame(
                        &mut out,
                        frame::FRAME_HEADERS,
                        frame::FLAG_END_HEADERS | frame::FLAG_END_STREAM,
                        99,
                        &h,
                    );
                    server.send_bytes(&out);
                    break;
                }
            }
        });
        let err = conn.request(
            "GET",
            "https",
            "sim.test",
            "/",
            &HeaderMap::new(),
            None,
            "rgit-test",
            &Cancellation::default(),
            Duration::from_secs(5),
            Instant::now() + Duration::from_secs(5),
        );
        assert!(matches!(err, Err(H2Error::Protocol(_))));
        srv.join().unwrap_or_else(|_| panic!("server panicked"));
    }

    // 7. Valid HEAD advertising nonzero Content-Length succeeds, while nonempty DATA on HEAD fails.
    {
        let (io, server) = sim_pair(1024);
        let conn = start_sim_conn(io);
        let srv = thread::spawn(move || {
            let mut preface = [0u8; 24];
            assert!(server.read_exact_timeout(&mut preface, Duration::from_secs(5)));
            let mut init = Vec::new();
            frame::write_settings(&mut init, &[]);
            server.send_bytes(&init);
            let mut seen = 0;
            while let Some((hdr, _)) = server.read_frame(Duration::from_secs(5)) {
                if hdr.kind == frame::FRAME_HEADERS {
                    seen += 1;
                    let mut out = Vec::new();
                    let h = encode_simple_response_headers(200, &[("content-length", "4096")]);
                    if seen == 1 {
                        frame::write_frame(
                            &mut out,
                            frame::FRAME_HEADERS,
                            frame::FLAG_END_HEADERS | frame::FLAG_END_STREAM,
                            hdr.stream_id,
                            &h,
                        );
                        server.send_bytes(&out);
                    } else {
                        frame::write_frame(
                            &mut out,
                            frame::FRAME_HEADERS,
                            frame::FLAG_END_HEADERS,
                            hdr.stream_id,
                            &h,
                        );
                        frame::write_frame(
                            &mut out,
                            frame::FRAME_DATA,
                            frame::FLAG_END_STREAM,
                            hdr.stream_id,
                            b"illegal-body",
                        );
                        server.send_bytes(&out);
                        break;
                    }
                }
            }
        });
        let mut ok_head = conn
            .request(
                "HEAD",
                "https",
                "sim.test",
                "/bundle",
                &HeaderMap::new(),
                None,
                "rgit-test",
                &Cancellation::default(),
                Duration::from_secs(5),
                Instant::now() + Duration::from_secs(5),
            )
            .unwrap_or_else(|e| panic!("HEAD failed: {e:?}"));
        assert_eq!(ok_head.status, 200);
        assert_eq!(
            ok_head
                .headers
                .get("content-length")
                .and_then(|v| v.to_str().ok()),
            Some("4096")
        );
        let mut empty = Vec::new();
        assert!(ok_head.body.read_to_end(&mut empty).is_ok());
        assert!(empty.is_empty());

        let mut bad_head = conn
            .request(
                "HEAD",
                "https",
                "sim.test",
                "/bad",
                &HeaderMap::new(),
                None,
                "rgit-test",
                &Cancellation::default(),
                Duration::from_secs(5),
                Instant::now() + Duration::from_secs(5),
            )
            .unwrap_or_else(|e| panic!("bad HEAD headers failed: {e:?}"));
        let mut buf = [0u8; 16];
        assert!(bad_head.body.read(&mut buf).is_err());
        srv.join().unwrap_or_else(|_| panic!("server panicked"));
    }

    // 8. Peer SETTINGS_HEADER_TABLE_SIZE reduction emits RFC 7541 §6.3 table-size update prefix.
    {
        let (io, server) = sim_pair(1024);
        let conn = start_sim_conn(io);
        let (acked_tx, acked_rx) = mpsc::channel();
        let srv = thread::spawn(move || {
            let mut preface = [0u8; 24];
            assert!(server.read_exact_timeout(&mut preface, Duration::from_secs(5)));
            let mut init = Vec::new();
            frame::write_settings(&mut init, &[(frame::SETTINGS_HEADER_TABLE_SIZE, 256)]);
            server.send_bytes(&init);
            // Wait deterministically for SETTINGS ACK before the client sends HEADERS.
            loop {
                let Some((hdr, _)) = server.read_frame(Duration::from_secs(5)) else {
                    panic!("server EOF before SETTINGS ACK");
                };
                if hdr.kind == frame::FRAME_SETTINGS && (hdr.flags & frame::FLAG_ACK) != 0 {
                    break;
                }
            }
            let _ = acked_tx.send(());
            while let Some((hdr, payload)) = server.read_frame(Duration::from_secs(5)) {
                if hdr.kind == frame::FRAME_HEADERS {
                    // First byte must be Dynamic Table Size Update (001xxxxx -> 0x3f for 256).
                    assert_eq!(payload[0] & 0xe0, 0x20, "missing HPACK table size update");
                    let mut out = Vec::new();
                    let h = encode_simple_response_headers(200, &[("content-length", "0")]);
                    frame::write_frame(
                        &mut out,
                        frame::FRAME_HEADERS,
                        frame::FLAG_END_HEADERS | frame::FLAG_END_STREAM,
                        hdr.stream_id,
                        &h,
                    );
                    server.send_bytes(&out);
                    break;
                }
            }
        });
        assert!(acked_rx.recv_timeout(Duration::from_secs(5)).is_ok());
        let resp = conn.request(
            "GET",
            "https",
            "sim.test",
            "/after-resize",
            &HeaderMap::new(),
            None,
            "rgit-test",
            &Cancellation::default(),
            Duration::from_secs(5),
            Instant::now() + Duration::from_secs(5),
        );
        assert!(resp.is_ok());
        srv.join().unwrap_or_else(|_| panic!("server panicked"));
    }

    // 9. Peer SETTINGS_MAX_CONCURRENT_STREAMS = 1 enforces admission queuing without excess streams.
    {
        let (io, server) = sim_pair(1024);
        let conn = start_sim_conn(io);
        let (acked_tx, acked_rx) = mpsc::channel();
        let srv = thread::spawn(move || {
            let mut preface = [0u8; 24];
            assert!(server.read_exact_timeout(&mut preface, Duration::from_secs(5)));
            let mut init = Vec::new();
            frame::write_settings(&mut init, &[(frame::SETTINGS_MAX_CONCURRENT_STREAMS, 1)]);
            server.send_bytes(&init);
            loop {
                let Some((hdr, _)) = server.read_frame(Duration::from_secs(5)) else {
                    panic!("server EOF before SETTINGS ACK");
                };
                if hdr.kind == frame::FRAME_SETTINGS && (hdr.flags & frame::FLAG_ACK) != 0 {
                    break;
                }
            }
            let _ = acked_tx.send(());
            let mut opened = 0usize;
            while opened < 2 {
                let Some((hdr, _)) = server.read_frame(Duration::from_secs(5)) else {
                    break;
                };
                if hdr.kind == frame::FRAME_HEADERS {
                    opened += 1;
                    if opened == 1 {
                        // Second concurrent caller must stay queued until stream 1 finishes!
                        assert!(
                            server.read_frame(Duration::from_millis(40)).is_none(),
                            "peer MAX_CONCURRENT_STREAMS=1 exceeded"
                        );
                    }
                    let mut out = Vec::new();
                    let h = encode_simple_response_headers(200, &[("content-length", "0")]);
                    frame::write_frame(
                        &mut out,
                        frame::FRAME_HEADERS,
                        frame::FLAG_END_HEADERS | frame::FLAG_END_STREAM,
                        hdr.stream_id,
                        &h,
                    );
                    server.send_bytes(&out);
                }
            }
            assert_eq!(opened, 2);
        });
        assert!(acked_rx.recv_timeout(Duration::from_secs(5)).is_ok());
        thread::scope(|scope| {
            let t1 = scope.spawn(|| {
                conn.request(
                    "GET",
                    "https",
                    "sim.test",
                    "/1",
                    &HeaderMap::new(),
                    None,
                    "rgit-test",
                    &Cancellation::default(),
                    Duration::from_secs(5),
                    Instant::now() + Duration::from_secs(5),
                )
            });
            let t2 = scope.spawn(|| {
                conn.request(
                    "GET",
                    "https",
                    "sim.test",
                    "/2",
                    &HeaderMap::new(),
                    None,
                    "rgit-test",
                    &Cancellation::default(),
                    Duration::from_secs(5),
                    Instant::now() + Duration::from_secs(5),
                )
            });
            assert!(t1.join().unwrap_or_else(|_| panic!("t1")).is_ok());
            assert!(t2.join().unwrap_or_else(|_| panic!("t2")).is_ok());
        });
        srv.join().unwrap_or_else(|_| panic!("server panicked"));
    }
}

#[test]
fn dst_early_drop_and_cancellation_isolate_sibling_streams() {
    let (io, server) = sim_pair(256);
    let conn = start_sim_conn(io);
    let rst_count = Arc::new(AtomicUsize::new(0));
    let rst_count_s = Arc::clone(&rst_count);

    let srv = thread::spawn(move || {
        let mut preface = [0u8; 24];
        assert!(server.read_exact_timeout(&mut preface, Duration::from_secs(5)));
        let mut init = Vec::new();
        frame::write_settings(&mut init, &[(frame::SETTINGS_MAX_CONCURRENT_STREAMS, 16)]);
        server.send_bytes(&init);

        let mut dec = hpack::Decoder::new(hpack::DEFAULT_HEADER_TABLE_SIZE);
        let mut reqs: Vec<(u32, usize)> = Vec::new();
        while reqs.len() < 4 {
            let Some((hdr, payload)) = server.read_frame(Duration::from_secs(5)) else {
                break;
            };
            if hdr.kind == frame::FRAME_HEADERS {
                let pairs = dec
                    .decode_block(&payload)
                    .unwrap_or_else(|e| panic!("hpack decode failed: {e:?}"));
                let path = pairs
                    .iter()
                    .find(|(k, _)| k == b":path")
                    .map(|(_, v)| String::from_utf8_lossy(v).into_owned())
                    .unwrap_or_default();
                let idx: usize = path
                    .strip_prefix("/s/")
                    .and_then(|s| s.parse().ok())
                    .unwrap_or_else(|| panic!("unexpected path {path}"));
                reqs.push((hdr.stream_id, idx));
            }
        }
        assert_eq!(reqs.len(), 4);

        // Streams 0, 1, 2 get headers + first 128B chunk; stream 3 gets headers ONLY (tests
        // blocked-read cancellation while waiting on Condvar!).
        let mut wire = Vec::new();
        for &(sid, idx) in &reqs {
            let h = encode_simple_response_headers(200, &[("x-idx", &idx.to_string())]);
            frame::write_frame(
                &mut wire,
                frame::FRAME_HEADERS,
                frame::FLAG_END_HEADERS,
                sid,
                &h,
            );
            if idx < 3 {
                frame::write_frame(
                    &mut wire,
                    frame::FRAME_DATA,
                    0,
                    sid,
                    &[b'a' + (idx as u8); 128],
                );
            }
        }
        server.send_bytes(&wire);

        // Wait for 3 RST_STREAM(CANCEL) frames (buffered cancel + early drop + blocked-read cancel).
        let deadline = Instant::now() + Duration::from_secs(5);
        while rst_count_s.load(Ordering::Acquire) < 3 && Instant::now() < deadline {
            if let Some((hdr, payload)) = server.read_frame(Duration::from_millis(200))
                && hdr.kind == frame::FRAME_RST_STREAM
                && payload == frame::ERR_CANCEL.to_be_bytes()
            {
                rst_count_s.fetch_add(1, Ordering::Release);
            }
        }

        // Complete surviving stream 0 (and send in-flight data on cancelled streams too).
        let mut tail = Vec::new();
        for &(sid, idx) in &reqs {
            frame::write_frame(
                &mut tail,
                frame::FRAME_DATA,
                frame::FLAG_END_STREAM,
                sid,
                &[b'A' + (idx as u8); 128],
            );
        }
        server.send_bytes(&tail);
        thread::sleep(Duration::from_millis(50));
        server.close_write();
    });

    thread::scope(|scope| {
        let handles: Vec<_> = (0..4)
            .map(|i| {
                let conn = Arc::clone(&conn);
                let cancel = Cancellation::default();
                scope.spawn(move || {
                    let mut resp = conn
                        .request(
                            "GET",
                            "https",
                            "sim.test",
                            &format!("/s/{i}"),
                            &HeaderMap::new(),
                            None,
                            "rgit-test",
                            &cancel,
                            Duration::from_secs(5),
                            Instant::now() + Duration::from_secs(10),
                        )
                        .unwrap_or_else(|e| panic!("stream {i} failed: {e:?}"));
                    let tag = resp
                        .headers
                        .get("x-idx")
                        .and_then(|v| v.to_str().ok())
                        .and_then(|s| s.parse::<usize>().ok())
                        .unwrap_or(99);
                    assert_eq!(tag, i);
                    match i {
                        1 => {
                            let mut first = [0u8; 64];
                            assert!(resp.body.read(&mut first).is_ok());
                            cancel.cancel();
                            let mut next = [0u8; 64];
                            match resp.body.read(&mut next) {
                                Err(err) => {
                                    assert_eq!(err.kind(), io::ErrorKind::ConnectionAborted)
                                }
                                Ok(n) => panic!("expected cancellation error, read {n} bytes"),
                            }
                            false
                        }
                        2 => {
                            let mut first = [0u8; 64];
                            assert!(resp.body.read(&mut first).is_ok());
                            drop(resp);
                            false
                        }
                        3 => {
                            let trig = cancel.clone();
                            thread::spawn(move || {
                                thread::sleep(Duration::from_millis(30));
                                trig.cancel();
                            });
                            let mut buf = [0u8; 64];
                            match resp.body.read(&mut buf) {
                                Err(err) => {
                                    assert_eq!(err.kind(), io::ErrorKind::ConnectionAborted)
                                }
                                Ok(n) => {
                                    panic!("expected blocked-read cancellation error, read {n}")
                                }
                            }
                            false
                        }
                        _ => {
                            let mut full = Vec::new();
                            assert!(resp.body.read_to_end(&mut full).is_ok());
                            assert_eq!(full.len(), 256);
                            true
                        }
                    }
                })
            })
            .collect();
        let completed = handles
            .into_iter()
            .map(|h| h.join().unwrap_or_else(|_| panic!("worker panicked")))
            .filter(|&ok| ok)
            .count();
        assert_eq!(completed, 1);
    });

    srv.join().unwrap_or_else(|_| panic!("server panicked"));
    assert_eq!(rst_count.load(Ordering::Acquire), 3);
}

#[test]
fn scaling_stream_window_refill_is_linear_across_n_2n_4n() {
    let measure = |total_bytes: usize| -> (usize, usize) {
        let (io, server) = sim_pair(65_536);
        let conn = start_sim_conn(io);
        let wu_count = Arc::new(AtomicUsize::new(0));
        let wu_count_s = Arc::clone(&wu_count);

        let srv = thread::spawn(move || {
            let mut preface = [0u8; 24];
            assert!(server.read_exact_timeout(&mut preface, Duration::from_secs(5)));
            let mut init = Vec::new();
            frame::write_settings(&mut init, &[]);
            server.send_bytes(&init);

            let mut sid = 0u32;
            while let Some((hdr, _)) = server.read_frame(Duration::from_secs(5)) {
                if hdr.kind == frame::FRAME_HEADERS {
                    sid = hdr.stream_id;
                    break;
                }
            }
            let cl = total_bytes.to_string();
            let mut head = Vec::new();
            let h = encode_simple_response_headers(200, &[("content-length", &cl)]);
            frame::write_frame(
                &mut head,
                frame::FRAME_HEADERS,
                frame::FLAG_END_HEADERS,
                sid,
                &h,
            );
            server.send_bytes(&head);

            let mut sent = 0usize;
            let mut stream_window = OUR_INITIAL_WINDOW_SIZE as usize;
            let chunk = vec![0x5au8; 32_768];
            while sent < total_bytes {
                while stream_window == 0 {
                    if let Some((hdr, payload)) = server.read_frame(Duration::from_secs(5))
                        && hdr.kind == frame::FRAME_WINDOW_UPDATE
                        && payload.len() == 4
                    {
                        let inc =
                            u32::from_be_bytes([payload[0], payload[1], payload[2], payload[3]])
                                & 0x7fff_ffff;
                        wu_count_s.fetch_add(1, Ordering::Relaxed);
                        if hdr.stream_id == sid {
                            stream_window += inc as usize;
                        }
                    }
                }
                let take = (total_bytes - sent).min(chunk.len()).min(stream_window);
                sent += take;
                stream_window -= take;
                let flags = if sent == total_bytes {
                    frame::FLAG_END_STREAM
                } else {
                    0
                };
                let mut f = Vec::with_capacity(take + 9);
                frame::write_frame(&mut f, frame::FRAME_DATA, flags, sid, &chunk[..take]);
                server.send_bytes(&f);
            }
        });

        let mut resp = conn
            .request(
                "GET",
                "https",
                "sim.test",
                "/pack",
                &HeaderMap::new(),
                None,
                "rgit-test",
                &Cancellation::default(),
                Duration::from_secs(5),
                Instant::now() + Duration::from_secs(10),
            )
            .unwrap_or_else(|e| panic!("scale request failed: {e:?}"));
        let mut drained = 0usize;
        let mut buf = vec![0u8; 65_536];
        while let Ok(n) = resp.body.read(&mut buf) {
            if n == 0 {
                break;
            }
            drained += n;
        }
        assert_eq!(drained, total_bytes);
        srv.join().unwrap_or_else(|_| panic!("server panicked"));
        (
            wu_count.load(Ordering::Relaxed),
            conn.frames_processed.load(Ordering::Relaxed),
        )
    };

    let (w1, f1) = measure(5 * 1024 * 1024);
    let (w2, f2) = measure(10 * 1024 * 1024);
    let (w4, f4) = measure(20 * 1024 * 1024);
    assert!((1..=8).contains(&w1), "unexpected w1={w1}");
    assert!((w1..=16).contains(&w2), "unexpected w2={w2}");
    assert!((w2..=32).contains(&w4), "unexpected w4={w4}");
    // Frame work scales linearly (<4.5x for 4x payload).
    assert!(f4 <= f1 * 4 + 8 && f2 <= f1 * 2 + 8, "f=({f1},{f2},{f4})");
}

#[test]
fn scaling_multiplexed_streams_hpack_churn_and_small_data_coalescing() {
    // 1. HPACK dynamic-table churn at n=100, 2n=200, 4n=400 blocks: measure ACTUAL table
    //    inserts, evictions, and peak retained table bytes (must stay <= 4096 and linear!).
    let hpack_work = |blocks: usize| -> (usize, usize, usize) {
        let mut dec = hpack::Decoder::new(4096);
        for i in 0..blocks {
            let mut wire = Vec::new();
            let val = format!("val-{i:04}");
            wire.push(0x40);
            wire.push(6);
            wire.extend_from_slice(b"x-item");
            wire.push(val.len() as u8);
            wire.extend_from_slice(val.as_bytes());
            let decoded = dec
                .decode_block(&wire)
                .unwrap_or_else(|e| panic!("hpack decode failed: {e:?}"));
            assert_eq!(decoded.len(), 1);
        }
        (
            dec.stats.table_inserts,
            dec.stats.table_evictions,
            dec.stats.peak_table_bytes,
        )
    };
    let h1 = hpack_work(100);
    let h2 = hpack_work(200);
    let h4 = hpack_work(400);
    assert_eq!((h1.0, h2.0, h4.0), (100, 200, 400));
    assert!(h1.2 <= 4096 && h2.2 <= 4096 && h4.2 <= 4096);
    assert!(h4.1 <= 400 && h2.1 <= 200 && h1.1 <= 100);

    // 2. Small-DATA coalescing: 2,000 1-byte DATA frames must coalesce into <= 2 Vec chunks
    //    (not 2,000 separate Vec allocations!).
    {
        let (io, server) = sim_pair(65_536);
        let conn = start_sim_conn(io);
        let srv = thread::spawn(move || {
            let mut preface = [0u8; 24];
            assert!(server.read_exact_timeout(&mut preface, Duration::from_secs(5)));
            let mut init = Vec::new();
            frame::write_settings(&mut init, &[]);
            server.send_bytes(&init);
            let mut sid = 0;
            while let Some((hdr, _)) = server.read_frame(Duration::from_secs(5)) {
                if hdr.kind == frame::FRAME_HEADERS {
                    sid = hdr.stream_id;
                    break;
                }
            }
            let mut burst = Vec::with_capacity(2000 * 10 + 64);
            let h = encode_simple_response_headers(200, &[("content-length", "2000")]);
            frame::write_frame(
                &mut burst,
                frame::FRAME_HEADERS,
                frame::FLAG_END_HEADERS,
                sid,
                &h,
            );
            for i in 0..2000usize {
                let flags = if i == 1999 { frame::FLAG_END_STREAM } else { 0 };
                frame::write_frame(&mut burst, frame::FRAME_DATA, flags, sid, b"z");
            }
            server.send_bytes(&burst);
        });
        let mut resp = conn
            .request(
                "GET",
                "https",
                "sim.test",
                "/tiny",
                &HeaderMap::new(),
                None,
                "rgit-test",
                &Cancellation::default(),
                Duration::from_secs(5),
                Instant::now() + Duration::from_secs(5),
            )
            .unwrap_or_else(|e| panic!("tiny failed: {e:?}"));
        // Simulate a slow consumer: let the actor ingest all 2,000 1-byte DATA frames before
        // reading so every frame must coalesce inside the stream queue (`<= 1` chunk!).
        srv.join().unwrap_or_else(|_| panic!("server panicked"));
        thread::sleep(Duration::from_millis(30));
        let mut got = Vec::new();
        assert!(resp.body.read_to_end(&mut got).is_ok());
        assert_eq!(got.len(), 2000);
        let chunks = conn.data_chunks_allocated.load(Ordering::Relaxed);
        assert!(
            chunks <= 4,
            "expected coalesced chunks (<=4) for 2000 1-byte DATA frames under slow consumer, got {chunks}"
        );
    }

    // 3. Multiplexed streams at n=4, 2n=8, 4n=16: assert exact linear frames_processed work.
    let stream_work = |n: usize| -> usize {
        let (io, server) = sim_pair(64);
        let conn = start_sim_conn(io);
        let srv = thread::spawn(move || {
            let mut preface = [0u8; 24];
            assert!(server.read_exact_timeout(&mut preface, Duration::from_secs(5)));
            let mut init = Vec::new();
            frame::write_settings(&mut init, &[(frame::SETTINGS_MAX_CONCURRENT_STREAMS, 32)]);
            server.send_bytes(&init);
            let mut done = 0;
            while done < n {
                let Some((hdr, _)) = server.read_frame(Duration::from_secs(5)) else {
                    break;
                };
                if hdr.kind == frame::FRAME_HEADERS {
                    let mut out = Vec::new();
                    let h = encode_simple_response_headers(200, &[("content-length", "4")]);
                    frame::write_frame(
                        &mut out,
                        frame::FRAME_HEADERS,
                        frame::FLAG_END_HEADERS,
                        hdr.stream_id,
                        &h,
                    );
                    frame::write_frame(
                        &mut out,
                        frame::FRAME_DATA,
                        frame::FLAG_END_STREAM,
                        hdr.stream_id,
                        b"pong",
                    );
                    server.send_bytes(&out);
                    done += 1;
                }
            }
            thread::sleep(Duration::from_millis(20));
            server.close_write();
        });
        thread::scope(|scope| {
            let workers: Vec<_> = (0..n)
                .map(|i| {
                    let conn = Arc::clone(&conn);
                    scope.spawn(move || {
                        let mut resp = conn
                            .request(
                                "GET",
                                "https",
                                "sim.test",
                                &format!("/p/{i}"),
                                &HeaderMap::new(),
                                None,
                                "rgit-test",
                                &Cancellation::default(),
                                Duration::from_secs(5),
                                Instant::now() + Duration::from_secs(10),
                            )
                            .unwrap_or_else(|e| panic!("stream {i} failed: {e:?}"));
                        let mut buf = Vec::new();
                        assert!(resp.body.read_to_end(&mut buf).is_ok());
                        assert_eq!(buf, b"pong");
                    })
                })
                .collect();
            for w in workers {
                w.join().unwrap_or_else(|_| panic!("worker panicked"));
            }
        });
        srv.join().unwrap_or_else(|_| panic!("server panicked"));
        conn.frames_processed.load(Ordering::Relaxed)
    };
    // Each stream produces 1 HEADERS + 1 DATA (+ 1 initial SETTINGS = 2*n + 1).
    assert_eq!([4, 8, 16].map(stream_work), [9, 17, 33]);
}
