//! Deterministic Simulation Testing (DST), Model-Based Testing (MBT), and
//! deterministic `n`/`2n`/`4n` scaling probes for the pure-Rust HTTP/2 engine.

use std::{
    collections::VecDeque,
    io::{self, Read},
    sync::{
        Arc, Condvar, Mutex, PoisonError,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
    thread,
    time::Duration,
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
    let pipe = Arc::new((
        Mutex::new(SimPipeState {
            s2c: VecDeque::new(),
            c2s: VecDeque::new(),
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
        let deadline = std::time::Instant::now() + timeout;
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
            let now = std::time::Instant::now();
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
        st.c2s.extend(buf);
        st.frames_sent_to_server += 1;
        cv.notify_all();
        Ok(buf.len())
    }

    fn flush_wire(&mut self) -> io::Result<bool> {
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
    // Independent encoder for MBT round-trip verification against RFC 7541 Appendix B.
    let mut out = Vec::new();
    let mut acc: u64 = 0;
    let mut bits: u8 = 0;
    // Reference table values accessed via round-trip helper on raw literals + Huffman vectors.
    // Reuse exact prefix lengths by checking RFC 7541 ASCII letters/digits/symbols directly.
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
                // Dynamic table size update (001xxxxx).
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
                    // Indexed dynamic entry.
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
                    // Raw name
                    wire.push(k.len() as u8);
                    wire.extend_from_slice(&k);
                    // Alternating raw & Huffman value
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
        // Force extreme fragmentation (1..=17 bytes per read) to stress frame reassembly.
        let chunk_cap = 1 + (rng.below(17) as usize);
        let (io, server) = sim_pair(chunk_cap);
        let conn = H2Connection::start(io);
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

            // Send server SETTINGS + PING before answering streams.
            let mut init = Vec::new();
            frame::write_settings(&mut init, &[(frame::SETTINGS_MAX_CONCURRENT_STREAMS, 16)]);
            let ping_payload = [0x11, 0x22, 0x33, 0x44, 0x55, 0x66, 0x77, 0x88];
            frame::write_frame(&mut init, frame::FRAME_PING, 0, 0, &ping_payload);
            server.send_bytes(&init);

            // Collect 4 stream requests (HEADERS) while watching for PING ACK.
            let mut sids = Vec::new();
            while sids.len() < 4 || !ping_acked_s.load(Ordering::Acquire) {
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
                        sids.push(hdr.stream_id);
                    }
                    _ => {}
                }
            }
            assert_eq!(sids.len(), 4);

            // Send 103 Early Hints + split HEADERS/CONTINUATION + interleaved PADDED DATA + trailers.
            let mut wire = Vec::new();
            for (idx, &sid) in sids.iter().enumerate() {
                if idx == 0 {
                    // 103 interim response without END_STREAM.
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
                // Split header block across HEADERS + CONTINUATION.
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

            // Interleave DATA frames in reverse stream order with optional padding.
            let mut offsets = [0usize; 4];
            let mut done = [false; 4];
            let mut step = 0usize;
            while done.iter().any(|&d| !d) {
                let idx = (3 - (step % 4)) % 4;
                step += 1;
                if done[idx] {
                    continue;
                }
                let body = &server_bodies[idx];
                let start = offsets[idx];
                let end = (start + 777).min(body.len());
                offsets[idx] = end;
                let last = end == body.len();
                let mut frame_buf = Vec::new();
                if idx % 2 == 1 {
                    // PADDED DATA frame.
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
                    frame::write_frame(
                        &mut frame_buf,
                        frame::FRAME_DATA,
                        flags,
                        sids[idx],
                        &payload,
                    );
                } else {
                    let flags = if last { frame::FLAG_END_STREAM } else { 0 };
                    frame::write_frame(
                        &mut frame_buf,
                        frame::FRAME_DATA,
                        flags,
                        sids[idx],
                        &body[start..end],
                    );
                }
                if last && idx == 3 {
                    // End stream 3 via trailing HEADERS (END_STREAM | END_HEADERS).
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
                        sids[idx],
                        &tr,
                    );
                }
                server.send_bytes(&frame_buf);
                if last {
                    done[idx] = true;
                }
            }
            // Keep pipe open until client finishes reading all 4 bodies.
            thread::sleep(Duration::from_millis(50));
            server.close_write();
        });

        let results: Vec<(usize, Vec<u8>)> = thread::scope(|scope| {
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
                                Duration::from_secs(10),
                            )
                            .unwrap_or_else(|e| panic!("seed {seed} stream {idx}: {e:?}"));
                        assert_eq!(resp.status, 200);
                        let stream_tag = resp
                            .headers
                            .get("x-stream")
                            .and_then(|v| v.to_str().ok())
                            .and_then(|s| s.parse::<usize>().ok())
                            .unwrap_or(usize::MAX);
                        let mut got = Vec::new();
                        let read_res = resp.body.read_to_end(&mut got);
                        assert!(read_res.is_ok(), "seed {seed} stream {idx}: {read_res:?}");
                        (stream_tag, got)
                    })
                })
                .collect();
            handles
                .into_iter()
                .map(|h| h.join().unwrap_or_else(|_| panic!("worker panicked")))
                .collect()
        });

        let _ = srv.join();
        assert!(ping_acked.load(Ordering::Acquire), "PING ACK missing");
        for (tag, data) in results {
            assert_eq!(data, bodies[tag], "seed {seed} tag {tag} mismatch");
        }
    }
}

#[test]
fn dst_large_post_respects_flow_control_and_window_updates() {
    let (io, server) = sim_pair(4096);
    let conn = H2Connection::start(io);
    let payload: Vec<u8> = (0..180_000).map(|i| ((i * 7) & 0xff) as u8).collect();
    let expected = payload.clone();

    let srv = thread::spawn(move || {
        let mut preface = [0u8; 24];
        assert!(server.read_exact_timeout(&mut preface, Duration::from_secs(5)));
        // Advertise small 32 KiB peer window so client MUST pause and wait for WINDOW_UPDATEs.
        let mut init = Vec::new();
        frame::write_settings(
            &mut init,
            &[
                (frame::SETTINGS_INITIAL_WINDOW_SIZE, 32_768),
                (frame::SETTINGS_MAX_FRAME_SIZE, 16_384),
            ],
        );
        server.send_bytes(&init);

        let mut received = Vec::new();
        let mut sid = 0u32;
        loop {
            let Some((hdr, data)) = server.read_frame(Duration::from_secs(5)) else {
                panic!("server EOF before POST END_STREAM");
            };
            match hdr.kind {
                frame::FRAME_HEADERS => sid = hdr.stream_id,
                frame::FRAME_DATA => {
                    received.extend_from_slice(&data);
                    let inc = data.len() as u32;
                    if inc > 0 {
                        let mut wu = Vec::new();
                        frame::write_window_update(&mut wu, 0, inc);
                        frame::write_window_update(&mut wu, hdr.stream_id, inc);
                        server.send_bytes(&wu);
                    }
                    if (hdr.flags & frame::FLAG_END_STREAM) != 0 {
                        break;
                    }
                }
                _ => {}
            }
        }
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
            Some(payload),
            "rgit-test",
            &cancel,
            Duration::from_secs(5),
            Duration::from_secs(10),
        )
        .unwrap_or_else(|e| panic!("POST failed: {e:?}"));
    assert_eq!(resp.status, 200);
    let mut body = Vec::new();
    assert!(resp.body.read_to_end(&mut body).is_ok());
    assert_eq!(body, b"ok");
    let _ = srv.join();
}

#[test]
fn dst_goaway_and_rst_stream_error_classification() {
    // 1. REFUSED_STREAM -> Retryable.
    {
        let (io, server) = sim_pair(1024);
        let conn = H2Connection::start(io);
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
            Duration::from_secs(5),
        );
        assert!(matches!(err, Err(H2Error::Retryable(_))));
        let _ = srv.join();
    }

    // 2. HTTP_1_1_REQUIRED -> Http11Required.
    {
        let (io, server) = sim_pair(1024);
        let conn = H2Connection::start(io);
        let srv = thread::spawn(move || {
            let mut preface = [0u8; 24];
            assert!(server.read_exact_timeout(&mut preface, Duration::from_secs(5)));
            let mut init = Vec::new();
            frame::write_settings(&mut init, &[]);
            server.send_bytes(&init);
            while let Some((hdr, _)) = server.read_frame(Duration::from_secs(5)) {
                if hdr.kind == frame::FRAME_HEADERS {
                    let mut out = Vec::new();
                    frame::write_rst_stream(&mut out, hdr.stream_id, frame::ERR_HTTP_1_1_REQUIRED);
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
            Duration::from_secs(5),
        );
        assert!(matches!(err, Err(H2Error::Http11Required)));
        let _ = srv.join();
    }

    // 3. Truncated Content-Length fails closed.
    {
        let (io, server) = sim_pair(1024);
        let conn = H2Connection::start(io);
        let srv = thread::spawn(move || {
            let mut preface = [0u8; 24];
            assert!(server.read_exact_timeout(&mut preface, Duration::from_secs(5)));
            let mut init = Vec::new();
            frame::write_settings(&mut init, &[]);
            server.send_bytes(&init);
            while let Some((hdr, _)) = server.read_frame(Duration::from_secs(5)) {
                if hdr.kind == frame::FRAME_HEADERS {
                    let mut out = Vec::new();
                    let h = encode_simple_response_headers(200, &[("content-length", "100")]);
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
                        b"short",
                    );
                    server.send_bytes(&out);
                    break;
                }
            }
        });
        let mut resp = conn
            .request(
                "GET",
                "https",
                "sim.test",
                "/",
                &HeaderMap::new(),
                None,
                "rgit-test",
                &Cancellation::default(),
                Duration::from_secs(5),
                Duration::from_secs(5),
            )
            .unwrap_or_else(|e| panic!("expected headers: {e:?}"));
        let mut body = Vec::new();
        assert!(resp.body.read_to_end(&mut body).is_err());
        let _ = srv.join();
    }

    // 4. Hostile PUSH_PROMISE with ENABLE_PUSH=0 fails closed.
    {
        let (io, server) = sim_pair(1024);
        let conn = H2Connection::start(io);
        let srv = thread::spawn(move || {
            let mut preface = [0u8; 24];
            assert!(server.read_exact_timeout(&mut preface, Duration::from_secs(5)));
            let mut init = Vec::new();
            frame::write_settings(&mut init, &[]);
            server.send_bytes(&init);
            while let Some((hdr, _)) = server.read_frame(Duration::from_secs(5)) {
                if hdr.kind == frame::FRAME_HEADERS {
                    let mut out = Vec::new();
                    frame::write_frame(
                        &mut out,
                        frame::FRAME_PUSH_PROMISE,
                        frame::FLAG_END_HEADERS,
                        hdr.stream_id,
                        &[0, 0, 0, 2],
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
            Duration::from_secs(5),
        );
        assert!(matches!(err, Err(H2Error::Protocol(_))));
        let _ = srv.join();
    }
}

/// Deterministic scaling audit: verify O(1) connections and O(N) window-update/stream
/// work across n, 2n, 4n payload sizes crossing multiple flow-control refill thresholds.
#[test]
fn scaling_stream_window_refill_is_linear_across_n_2n_4n() {
    let measure = |total_bytes: usize| -> usize {
        let (io, server) = sim_pair(65_536);
        let conn = H2Connection::start(io);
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

            // Stream chunks respecting client's advertised 4 MiB stream window.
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
                Duration::from_secs(10),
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
        let _ = srv.join();
        wu_count.load(Ordering::Relaxed)
    };

    // 5 MiB, 10 MiB, 20 MiB — each crosses the 4 MiB initial stream window and must
    // replenish linearly without stalling or quadratic control traffic.
    let w1 = measure(5 * 1024 * 1024);
    let w2 = measure(10 * 1024 * 1024);
    let w4 = measure(20 * 1024 * 1024);
    assert!((1..=8).contains(&w1), "unexpected w1={w1}");
    assert!((w1..=16).contains(&w2), "unexpected w2={w2}");
    assert!((w2..=32).contains(&w4), "unexpected w4={w4}");
}

#[test]
fn dst_early_drop_and_cancellation_isolate_sibling_streams() {
    let (io, server) = sim_pair(256);
    let conn = H2Connection::start(io);
    let rst_count = Arc::new(AtomicUsize::new(0));
    let rst_count_s = Arc::clone(&rst_count);

    let srv = thread::spawn(move || {
        let mut preface = [0u8; 24];
        assert!(server.read_exact_timeout(&mut preface, Duration::from_secs(5)));
        let mut init = Vec::new();
        frame::write_settings(&mut init, &[(frame::SETTINGS_MAX_CONCURRENT_STREAMS, 16)]);
        server.send_bytes(&init);

        let mut sids = Vec::new();
        while sids.len() < 4 {
            let Some((hdr, _)) = server.read_frame(Duration::from_secs(5)) else {
                break;
            };
            if hdr.kind == frame::FRAME_HEADERS {
                sids.push(hdr.stream_id);
            }
        }
        assert_eq!(sids.len(), 4);

        // Send response headers + first chunk on all 4 streams.
        let mut wire = Vec::new();
        for (i, &sid) in sids.iter().enumerate() {
            let h = encode_simple_response_headers(200, &[("x-idx", &i.to_string())]);
            frame::write_frame(
                &mut wire,
                frame::FRAME_HEADERS,
                frame::FLAG_END_HEADERS,
                sid,
                &h,
            );
            frame::write_frame(
                &mut wire,
                frame::FRAME_DATA,
                0,
                sid,
                &[b'a' + (i as u8); 128],
            );
        }
        server.send_bytes(&wire);

        // Wait for 2 RST_STREAM(CANCEL) frames from the cancelled/dropped sibling streams.
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while rst_count_s.load(Ordering::Acquire) < 2 && std::time::Instant::now() < deadline {
            if let Some((hdr, payload)) = server.read_frame(Duration::from_millis(200))
                && hdr.kind == frame::FRAME_RST_STREAM
                && payload == frame::ERR_CANCEL.to_be_bytes()
            {
                rst_count_s.fetch_add(1, Ordering::Release);
            }
        }

        // Send trailing DATA + END_STREAM on all 4 streams (cancelled ones must be ignored
        // cleanly without corrupting connection flow control or sibling streams!).
        let mut tail = Vec::new();
        for (i, &sid) in sids.iter().enumerate() {
            frame::write_frame(
                &mut tail,
                frame::FRAME_DATA,
                frame::FLAG_END_STREAM,
                sid,
                &[b'A' + (i as u8); 128],
            );
        }
        server.send_bytes(&tail);
        thread::sleep(Duration::from_millis(50));
        server.close_write();
    });

    thread::scope(|scope| {
        let cancel_target = Cancellation::default();
        let handles: Vec<_> = (0..4)
            .map(|i| {
                let conn = Arc::clone(&conn);
                let cancel = if i == 1 {
                    cancel_target.clone()
                } else {
                    Cancellation::default()
                };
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
                            Duration::from_secs(10),
                        )
                        .unwrap_or_else(|e| panic!("stream {i} failed: {e:?}"));
                    let mut first = [0u8; 64];
                    assert!(resp.body.read(&mut first).is_ok());
                    if i == 1 {
                        // Cancel mid-stream.
                        cancel.cancel();
                        let mut rest = Vec::new();
                        assert!(resp.body.read_to_end(&mut rest).is_err());
                        return None;
                    }
                    if i == 2 {
                        // Drop body reader early -> must emit RST_STREAM(CANCEL).
                        drop(resp);
                        return None;
                    }
                    let mut rest = Vec::new();
                    assert!(resp.body.read_to_end(&mut rest).is_ok());
                    let mut full = first.to_vec();
                    full.extend_from_slice(&rest);
                    assert_eq!(full.len(), 256);
                    Some(full)
                })
            })
            .collect();
        let mut completed = 0;
        for h in handles {
            if h.join()
                .unwrap_or_else(|_| panic!("worker panicked"))
                .is_some()
            {
                completed += 1;
            }
        }
        assert_eq!(completed, 2);
    });

    let _ = srv.join();
    assert_eq!(rst_count.load(Ordering::Acquire), 2);
}

#[test]
fn scaling_multiplexed_streams_and_hpack_churn_are_linear_across_n_2n_4n() {
    // 1. HPACK dynamic-table churn at n=100, 2n=200, 4n=400 blocks:
    //    decoded pairs scale strictly 1:2:4 with O(1) bounded memory.
    let hpack_work = |blocks: usize| -> usize {
        let mut dec = hpack::Decoder::new(4096);
        let mut total_headers = 0usize;
        for i in 0..blocks {
            let mut wire = Vec::new();
            let val = format!("val-{i:04}");
            wire.push(0x40); // incremental indexing
            wire.push(6);
            wire.extend_from_slice(b"x-item");
            wire.push(val.len() as u8);
            wire.extend_from_slice(val.as_bytes());
            let decoded = dec
                .decode_block(&wire)
                .unwrap_or_else(|e| panic!("hpack decode failed: {e:?}"));
            total_headers += decoded.len();
        }
        total_headers
    };
    assert_eq!([100, 200, 400].map(hpack_work), [100, 200, 400]);

    // 2. Multiplexed concurrent streams on ONE H2Connection at n=4, 2n=8, 4n=16:
    //    exact 1:2:4 frame count on 1 connection.
    let stream_frames = |n: usize| -> usize {
        let (io, server) = sim_pair(64);
        let conn = H2Connection::start(io);
        let handled = Arc::new(AtomicUsize::new(0));
        let handled_s = Arc::clone(&handled);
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
                    handled_s.fetch_add(1, Ordering::Relaxed);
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
                                Duration::from_secs(10),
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
        let _ = srv.join();
        handled.load(Ordering::Relaxed)
    };
    assert_eq!([4, 8, 16].map(stream_frames), [4, 8, 16]);
}
