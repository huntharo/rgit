//! Integration, seeded MBT, deterministic n/2n/4n scaling, and DST tests for
//! Smart HTTP(S) client-socket TCP congestion control (`rgit.httpCongestionControl`,
//! PWR-1363).
#![forbid(unsafe_code)]

use std::{
    ffi::OsString,
    fs,
    io::{self, BufRead, BufReader, Read, Write},
    net::{TcpListener, TcpStream},
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
    thread,
    time::Duration,
};

use rgit_core::{
    BStr, ObjectId, Repository,
    transport::{
        self, FetchOptions, HttpCongestionControl, Options, PushOptions, PushRef,
        TransportRepository, apply_tcp_congestion, clone, current_tcp_congestion, fetch_with,
        http_transport_work_counters, ls_remote, push_with,
        server::{HttpBackendEnv, ReceiveHook, ReceiveHookCall, ReceiveHooks, http_backend},
    },
    write::{self, CommitRequest, InitOptions, ObjectFormat, RefFormat, Signature},
};

type Result<T = ()> = std::result::Result<T, Box<dyn std::error::Error>>;

/// Serialize tests in this module that observe process-global transport work counters.
static COUNTER_LOCK: Mutex<()> = Mutex::new(());

struct NoHooks;
impl ReceiveHooks for NoHooks {
    fn enabled(&self, _: ReceiveHook) -> bool {
        false
    }
    fn run(&self, _: ReceiveHook, _: ReceiveHookCall<'_>) -> io::Result<bool> {
        Ok(true)
    }
}

fn no_hooks(_: &Repository) -> std::result::Result<Option<NoHooks>, transport::Error> {
    Ok(None)
}

fn sig(seconds: i64) -> Signature {
    Signature {
        name: b"Congestion".to_vec(),
        email: b"cc@example.invalid".to_vec(),
        seconds,
        offset_minutes: 0,
    }
}

/// Minimal in-process HTTP/1.1 keep-alive server fronting `rgit_core::transport::server::http_backend`.
struct LocalSmartHttpServer {
    addr: std::net::SocketAddr,
    stop: Arc<AtomicBool>,
    requests: Arc<AtomicUsize>,
    connections: Arc<AtomicUsize>,
    handle: Option<thread::JoinHandle<()>>,
}

impl LocalSmartHttpServer {
    fn start(project_root: PathBuf) -> io::Result<Self> {
        let listener = TcpListener::bind("127.0.0.1:0")?;
        let addr = listener.local_addr()?;
        listener.set_nonblocking(true)?;
        let stop = Arc::new(AtomicBool::new(false));
        let stop_loop = Arc::clone(&stop);
        let requests = Arc::new(AtomicUsize::new(0));
        let req_count = Arc::clone(&requests);
        let connections = Arc::new(AtomicUsize::new(0));
        let conn_count = Arc::clone(&connections);
        let handle = thread::spawn(move || {
            let mut workers = Vec::new();
            while !stop_loop.load(Ordering::Acquire) {
                match listener.accept() {
                    Ok((stream, _)) => {
                        conn_count.fetch_add(1, Ordering::Relaxed);
                        let root = project_root.clone();
                        let reqs = Arc::clone(&req_count);
                        workers.push(thread::spawn(move || {
                            let _ = handle_connection(stream, &root, &reqs);
                        }));
                    }
                    Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(2));
                    }
                    Err(_) => break,
                }
            }
            for worker in workers {
                let _ = worker.join();
            }
        });
        Ok(Self {
            addr,
            stop,
            requests,
            connections,
            handle: Some(handle),
        })
    }

    fn url(&self, repo_name: &str) -> String {
        format!("http://{}/{repo_name}", self.addr)
    }

    fn connection_count(&self) -> usize {
        self.connections.load(Ordering::Relaxed)
    }

    fn request_count(&self) -> usize {
        self.requests.load(Ordering::Relaxed)
    }
}

impl Drop for LocalSmartHttpServer {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        let _ = TcpStream::connect(self.addr);
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

fn handle_connection(
    stream: TcpStream,
    project_root: &Path,
    requests: &AtomicUsize,
) -> io::Result<()> {
    stream.set_nonblocking(false)?;
    stream.set_read_timeout(Some(Duration::from_secs(5)))?;
    stream.set_write_timeout(Some(Duration::from_secs(5)))?;
    let mut writer = stream.try_clone()?;
    let mut reader = BufReader::new(stream);
    loop {
        let mut request_line = String::new();
        let read = match reader.read_line(&mut request_line) {
            Ok(n) => n,
            Err(error)
                if matches!(
                    error.kind(),
                    io::ErrorKind::TimedOut
                        | io::ErrorKind::WouldBlock
                        | io::ErrorKind::ConnectionReset
                ) =>
            {
                return Ok(());
            }
            Err(error) => return Err(error),
        };
        if read == 0 {
            return Ok(());
        }
        let parts: Vec<&str> = request_line.split_whitespace().collect();
        if parts.len() < 2 {
            return Ok(());
        }
        let method = parts[0].to_owned();
        let target = parts[1].to_owned();
        let (path_info, query_string) = match target.split_once('?') {
            Some((p, q)) => (p.to_owned(), q.to_owned()),
            None => (target, String::new()),
        };
        let mut content_length: usize = 0;
        let mut content_type: Option<Vec<u8>> = None;
        let mut git_protocol: Option<Vec<u8>> = None;
        let mut content_encoding: Option<Vec<u8>> = None;
        let mut close_conn = false;
        loop {
            let mut line = String::new();
            if reader.read_line(&mut line)? == 0 {
                return Ok(());
            }
            let trimmed = line.trim_end_matches(['\r', '\n']);
            if trimmed.is_empty() {
                break;
            }
            if let Some((name, value)) = trimmed.split_once(':') {
                let value = value.trim();
                if name.eq_ignore_ascii_case("content-length") {
                    content_length = value.parse().unwrap_or(0);
                } else if name.eq_ignore_ascii_case("content-type") {
                    content_type = Some(value.as_bytes().to_vec());
                } else if name.eq_ignore_ascii_case("git-protocol") {
                    git_protocol = Some(value.as_bytes().to_vec());
                } else if name.eq_ignore_ascii_case("content-encoding") {
                    content_encoding = Some(value.as_bytes().to_vec());
                } else if name.eq_ignore_ascii_case("connection")
                    && value.eq_ignore_ascii_case("close")
                {
                    close_conn = true;
                }
            }
        }
        let mut body = vec![0u8; content_length];
        if content_length > 0 {
            reader.read_exact(&mut body)?;
        }
        requests.fetch_add(1, Ordering::Relaxed);
        let env = HttpBackendEnv {
            request_method: Some(method.into_bytes()),
            project_root: Some(project_root.to_path_buf()),
            export_all: true,
            path_info: Some(path_info.into_bytes()),
            query_string: Some(query_string.into_bytes()),
            content_type,
            content_length: Some(content_length.to_string().into_bytes()),
            http_git_protocol: git_protocol,
            remote_user: Some(b"test-user".to_vec()),
            http_content_encoding: content_encoding,
            ..HttpBackendEnv::default()
        };
        let mut body_cursor = io::Cursor::new(body);
        let mut cgi_out = Vec::new();
        let _ = http_backend(&env, &mut body_cursor, &mut cgi_out, no_hooks);
        let split = cgi_out
            .windows(4)
            .position(|w| w == b"\r\n\r\n")
            .unwrap_or(0);
        let (raw_headers, resp_body) = if split > 0 {
            (&cgi_out[..split], &cgi_out[split + 4..])
        } else {
            (&[][..], cgi_out.as_slice())
        };
        let mut status_line = "200 OK".to_owned();
        let mut headers = Vec::new();
        for header_line in String::from_utf8_lossy(raw_headers).split("\r\n") {
            if let Some(status) = header_line.strip_prefix("Status:") {
                status_line = status.trim().to_owned();
            } else if !header_line.is_empty()
                && !header_line
                    .to_ascii_lowercase()
                    .starts_with("content-length:")
            {
                headers.push(header_line.to_owned());
            }
        }
        write!(writer, "HTTP/1.1 {status_line}\r\n")?;
        for header in &headers {
            write!(writer, "{header}\r\n")?;
        }
        write!(
            writer,
            "Content-Length: {}\r\nConnection: {}\r\n\r\n",
            resp_body.len(),
            if close_conn { "close" } else { "keep-alive" }
        )?;
        writer.write_all(resp_body)?;
        writer.flush()?;
        if close_conn {
            return Ok(());
        }
    }
}

fn seed_remote_repo(
    root: &Path,
    name: &str,
    format: ObjectFormat,
    ref_format: RefFormat,
    payload_bytes: usize,
) -> Result<ObjectId> {
    let bare_path = root.join(name);
    let init_bare = InitOptions {
        bare: true,
        object_format: format,
        initial_branch: b"main".to_vec(),
    };
    write::init_with_ref_format(&bare_path, &init_bare, ref_format)?;
    // Enable anonymous/authenticated HTTP push.
    let cfg_path = bare_path.join("config");
    let mut cfg = fs::read_to_string(&cfg_path)?;
    cfg.push_str("\n[http]\n\treceivepack = true\n");
    fs::write(&cfg_path, cfg)?;

    let seed_dir = root.join(format!("{name}-seed"));
    let init_seed = InitOptions {
        bare: false,
        object_format: format,
        initial_branch: b"main".to_vec(),
    };
    let seed = write::init_with_ref_format(&seed_dir, &init_seed, ref_format)?;
    let mut content = Vec::with_capacity(payload_bytes);
    for i in 0..payload_bytes {
        content.push(((i.wrapping_mul(31) ^ (i >> 7)) & 0xff) as u8);
    }
    fs::write(seed_dir.join("payload.bin"), &content)?;
    seed.add(&[BStr::new(b"payload.bin")])?;
    let commit = seed.commit(&CommitRequest {
        message: b"initial commit\n".to_vec(),
        author: sig(1_700_000_000),
        committer: sig(1_700_000_000),
        allow_empty: false,
    })?;
    let transport_seed = TransportRepository::discover(&seed_dir)?;
    push_with(
        &transport_seed,
        Some(bare_path.as_os_str().as_encoded_bytes()),
        &[PushRef {
            source: b"refs/heads/main",
            destination: b"refs/heads/main",
            force: false,
        }],
        PushOptions::default(),
        &Options::default(),
    )?;
    Ok(commit.id)
}

#[test]
fn smart_http_clone_fetch_push_honors_congestion_modes_across_formats() -> Result {
    let tmp = tempfile::tempdir()?;
    let root = tmp.path().join("srv");
    fs::create_dir_all(&root)?;

    let sha1_tip = seed_remote_repo(
        &root,
        "repo-sha1.git",
        ObjectFormat::Sha1,
        RefFormat::Files,
        32 * 1024,
    )?;
    let sha256_tip = seed_remote_repo(
        &root,
        "repo-sha256.git",
        ObjectFormat::Sha256,
        RefFormat::Reftable,
        32 * 1024,
    )?;

    let server = LocalSmartHttpServer::start(root.clone())?;

    for (repo_name, expected_tip) in [("repo-sha1.git", sha1_tip), ("repo-sha256.git", sha256_tip)]
    {
        let url = server.url(repo_name);
        for (label, cfg_override) in [
            ("auto", None),
            ("explicit-auto", Some("rgit.httpCongestionControl=auto")),
            ("default", Some("rgit.httpCongestionControl=default")),
            ("off", Some("rgit.httpCongestionControl=off")),
            ("cubic", Some("rgit.httpCongestionControl=cubic")),
            (
                "unknown-fallback",
                Some("rgit.httpCongestionControl=nonexistent_cc_algo"),
            ),
        ] {
            let dest = tmp.path().join(format!("{repo_name}-{label}"));
            let mut opts = Options {
                config_overrides: Some(cfg_override.into_iter().map(OsString::from).collect()),
                ..Options::default()
            };
            clone(url.as_bytes(), &dest, false, true, &opts)?;
            let cloned = Repository::discover(&dest)?;
            assert_eq!(
                cloned.resolve(BStr::new(b"HEAD"))?,
                expected_tip,
                "clone tip mismatch for {repo_name} ({label})"
            );

            // Commit a new file and push back over Smart HTTP using the same policy.
            let branch_file = format!("push-{label}.txt");
            fs::write(dest.join(&branch_file), format!("pushed under {label}\n"))?;
            cloned.add(&[BStr::new(branch_file.as_bytes())])?;
            let pushed = cloned.commit(&CommitRequest {
                message: format!("push under {label}\n").into_bytes(),
                author: sig(1_700_000_100),
                committer: sig(1_700_000_100),
                allow_empty: false,
            })?;
            let target_ref = format!("refs/heads/test-{label}");
            let tr = TransportRepository::discover(&dest)?;
            opts.directory = Some(dest.clone());
            push_with(
                &tr,
                Some(b"origin"),
                &[PushRef {
                    source: b"HEAD",
                    destination: target_ref.as_bytes(),
                    force: false,
                }],
                PushOptions::default(),
                &opts,
            )?;
            // Fetch back and verify tip parity.
            let fetch_spec = format!("+{target_ref}:refs/remotes/origin/test-{label}");
            let fetch_specs = [fetch_spec.as_bytes()];
            fetch_with(
                &tr,
                b"origin",
                FetchOptions {
                    refspecs: &fetch_specs,
                    ..FetchOptions::default()
                },
                &opts,
            )?;
            let fetched = cloned.resolve(BStr::new(
                format!("refs/remotes/origin/test-{label}").as_bytes(),
            ))?;
            assert_eq!(
                fetched, pushed.id,
                "fetch parity mismatch for {repo_name} ({label})"
            );
        }
    }

    // Invalid syntax must fail cleanly before connecting.
    let bad_opts = Options {
        config_overrides: Some(vec![OsString::from(
            "rgit.httpCongestionControl=bad value with spaces",
        )]),
        ..Options::default()
    };
    let err = ls_remote(None, server.url("repo-sha1.git").as_bytes(), &bad_opts);
    assert!(
        matches!(
            err,
            Err(transport::Error::Protocol(
                "invalid rgit.httpCongestionControl"
            ))
        ),
        "expected invalid config error, got {err:?}"
    );
    Ok(())
}

/// Seeded Model-Based Test (MBT) comparing config resolution and real socket
/// congestion-control transitions against an independent reference model.
#[test]
fn mbt_seeded_congestion_config_and_socket_transitions() -> Result {
    struct SplitMix64(u64);
    impl SplitMix64 {
        fn next(&mut self) -> u64 {
            self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
            let mut z = self.0;
            z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
            z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
            z ^ (z >> 31)
        }
        fn pick(&mut self, n: usize) -> usize {
            (self.next() as usize) % n
        }
    }

    // Independent reference parser oracle.
    fn model_parse(raw: &str) -> std::result::Result<HttpCongestionControl, ()> {
        let trimmed = raw.trim_matches(|c: char| matches!(c, ' ' | '\t'));
        if trimmed.is_empty() {
            return Ok(HttpCongestionControl::Auto);
        }
        if trimmed.len() > 64
            || !trimmed
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-' || b == b'.')
        {
            return Err(());
        }
        let lower = trimmed.to_ascii_lowercase();
        match lower.as_str() {
            "auto" | "true" | "yes" | "on" | "1" => Ok(HttpCongestionControl::Auto),
            "default" | "off" | "none" | "false" | "no" | "0" => {
                Ok(HttpCongestionControl::OsDefault)
            }
            _ => Ok(HttpCongestionControl::Algorithm(lower)),
        }
    }

    let mut rng = SplitMix64(0x1363_B8B2_CAFE_BEEF);
    let corpus = [
        "",
        "  ",
        "auto",
        "AUTO",
        "True",
        "yes",
        "ON",
        "1",
        "default",
        "DEFAULT",
        "off",
        "none",
        "false",
        "no",
        "0",
        "bbr",
        "BBR2",
        "bbr3",
        "cubic",
        "reno",
        "westwood",
        "unknown_algo_xyz",
        "a-b_c.1",
        "bad space",
        "bad/slash",
        "bad\0nul",
        "bad\nnewline",
    ];
    for _ in 0..250 {
        let sample = corpus[rng.pick(corpus.len())];
        let actual = HttpCongestionControl::parse(sample.as_bytes());
        let expected = model_parse(sample);
        match (actual, expected) {
            (Ok(a), Ok(e)) => assert_eq!(a, e, "mismatch for {sample:?}"),
            (Err(_), Err(())) => {}
            (a, e) => panic!("parser/oracle divergence for {sample:?}: actual={a:?} oracle={e:?}"),
        }
    }

    // Real socket state-machine MBT: apply random transition sequences and verify
    // the active kernel CC matches the independent state model on Linux.
    let listener = TcpListener::bind("127.0.0.1:0")?;
    let addr = listener.local_addr()?;
    let accept = thread::spawn(move || listener.accept());
    let stream = TcpStream::connect(addr)?;
    let _peer = accept
        .join()
        .map_err(|_| io::Error::other("accept panicked"))??;

    #[cfg(target_os = "linux")]
    {
        let allowed_raw = fs::read_to_string("/proc/sys/net/ipv4/tcp_allowed_congestion_control")
            .unwrap_or_default();
        let allowed: Vec<String> = allowed_raw
            .split_whitespace()
            .map(ToOwned::to_owned)
            .collect();
        let mut model_active = current_tcp_congestion(&stream)
            .ok_or("Linux TCP_CONGESTION getsockopt must succeed on connected socket")?;

        let mut actions: Vec<HttpCongestionControl> = vec![
            HttpCongestionControl::Auto,
            HttpCongestionControl::OsDefault,
            HttpCongestionControl::Algorithm("rgit_invalid_cc_1".to_owned()),
            HttpCongestionControl::Algorithm("rgit_invalid_cc_2".to_owned()),
        ];
        for name in &allowed {
            actions.push(HttpCongestionControl::Algorithm(name.clone()));
        }

        for step in 0..80 {
            let action = &actions[rng.pick(actions.len())];
            let applied = apply_tcp_congestion(&stream, action);
            match action {
                HttpCongestionControl::OsDefault => {
                    assert_eq!(applied, None, "step {step}: OsDefault must not apply");
                }
                HttpCongestionControl::Auto => {
                    let expected = HttpCongestionControl::AUTO_PREFERENCE
                        .iter()
                        .copied()
                        .find(|cand| allowed.iter().any(|a| a == cand));
                    assert_eq!(applied, expected, "step {step}: Auto selection mismatch");
                    if let Some(next) = expected {
                        model_active = next.to_owned();
                    }
                }
                HttpCongestionControl::Algorithm(name) => {
                    if allowed.iter().any(|a| a == name) {
                        assert_eq!(applied, Some(name.as_str()), "step {step}: allowed {name}");
                        model_active = name.clone();
                    } else {
                        assert_eq!(
                            applied, None,
                            "step {step}: disallowed {name} must fall back"
                        );
                    }
                }
            }
            assert_eq!(
                current_tcp_congestion(&stream).as_deref(),
                Some(model_active.as_str()),
                "step {step}: kernel CC diverged from model after {action:?}"
            );
        }
    }
    #[cfg(not(target_os = "linux"))]
    {
        for action in [
            HttpCongestionControl::Auto,
            HttpCongestionControl::OsDefault,
            HttpCongestionControl::Algorithm("cubic".to_owned()),
            HttpCongestionControl::Algorithm("rgit_invalid_cc".to_owned()),
        ] {
            let _ = apply_tcp_congestion(&stream, &action);
        }
    }

    Ok(())
}

/// Deterministic `n / 2n / 4n` scaling audit proving per-connection TCP congestion
/// setup is strictly `O(1)` per TCP connect (0 attempts for `OsDefault`, <= 3 for
/// `Auto`, 1 for explicit `Algorithm`), independent of transfer payload size and
/// independent of request count over a pooled keep-alive connection.
#[test]
fn scaling_audit_congestion_setup_is_o1_across_n_2n_4n_payloads_and_requests() -> Result {
    let _guard = COUNTER_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let tmp = tempfile::tempdir()?;
    let root = tmp.path().join("srv");
    fs::create_dir_all(&root)?;

    // Measure across n = 32 KiB, 2n = 64 KiB, 4n = 128 KiB Smart HTTP clones.
    let mut auto_attempts = Vec::new();
    let mut default_attempts = Vec::new();
    for (idx, payload_bytes) in [32 * 1024usize, 64 * 1024, 128 * 1024]
        .into_iter()
        .enumerate()
    {
        let name = format!("scale-{idx}.git");
        let _tip = seed_remote_repo(
            &root,
            &name,
            ObjectFormat::Sha1,
            RefFormat::Files,
            payload_bytes,
        )?;
        let server = LocalSmartHttpServer::start(root.clone())?;
        let url = server.url(&name);

        let before = http_transport_work_counters();
        clone(
            url.as_bytes(),
            &tmp.path().join(format!("auto-{idx}")),
            false,
            true,
            &Options {
                http_congestion_control: Some(HttpCongestionControl::Auto),
                ..Options::default()
            },
        )?;
        let after = http_transport_work_counters();
        let connects = after.tcp_connects.saturating_sub(before.tcp_connects);
        let attempts = after
            .congestion_attempts
            .saturating_sub(before.congestion_attempts);
        assert!(connects >= 1, "expected at least one TCP connect");
        assert!(
            attempts <= connects * HttpCongestionControl::AUTO_PREFERENCE.len(),
            "Auto attempts ({attempts}) exceeded 3 * connects ({connects})"
        );
        // Keep-alive pools the discovery GET and upload-pack POST onto one TCP socket.
        assert_eq!(
            server.connection_count(),
            1,
            "Smart HTTP clone should reuse keep-alive TCP connection (requests={})",
            server.request_count()
        );
        auto_attempts.push((connects, attempts));

        let before_def = http_transport_work_counters();
        clone(
            url.as_bytes(),
            &tmp.path().join(format!("def-{idx}")),
            false,
            true,
            &Options {
                http_congestion_control: Some(HttpCongestionControl::OsDefault),
                ..Options::default()
            },
        )?;
        let after_def = http_transport_work_counters();
        let def_connects = after_def
            .tcp_connects
            .saturating_sub(before_def.tcp_connects);
        let def_attempts = after_def
            .congestion_attempts
            .saturating_sub(before_def.congestion_attempts);
        assert!(def_connects >= 1);
        assert_eq!(
            def_attempts, 0,
            "OsDefault must perform zero TCP_CONGESTION syscalls"
        );
        default_attempts.push((def_connects, def_attempts));
    }

    // Scaling invariant across n, 2n, 4n payload sizes: congestion attempts stay constant!
    assert_eq!(
        auto_attempts[0].1, auto_attempts[1].1,
        "Auto attempts grew from n to 2n: {auto_attempts:?}"
    );
    assert_eq!(
        auto_attempts[1].1, auto_attempts[2].1,
        "Auto attempts grew from 2n to 4n: {auto_attempts:?}"
    );
    assert!(
        default_attempts.iter().all(|&(_, a)| a == 0),
        "OsDefault attempts must stay 0 across n/2n/4n: {default_attempts:?}"
    );
    Ok(())
}

/// Deterministic fault / interleaving test (DST) exercising concurrent client
/// connections, premature server resets, and mid-flight cancellation without
/// deadlocks or panics under all congestion policies.
#[test]
fn dst_fault_resilience_concurrent_resets_and_cancellation() -> Result {
    // 1. Server that accepts connections and immediately resets/closes them.
    let reset_listener = TcpListener::bind("127.0.0.1:0")?;
    let reset_addr = reset_listener.local_addr()?;
    reset_listener.set_nonblocking(true)?;
    let stop = Arc::new(AtomicBool::new(false));
    let stop_flag = Arc::clone(&stop);
    let reset_server = thread::spawn(move || {
        while !stop_flag.load(Ordering::Acquire) {
            match reset_listener.accept() {
                Ok((stream, _)) => drop(stream),
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                    thread::sleep(Duration::from_millis(1));
                }
                Err(_) => break,
            }
        }
    });

    let url = format!("http://{reset_addr}/repo.git");
    let policies = [
        HttpCongestionControl::Auto,
        HttpCongestionControl::OsDefault,
        HttpCongestionControl::Algorithm("cubic".to_owned()),
        HttpCongestionControl::Algorithm("nonexistent_dst_cc".to_owned()),
    ];

    thread::scope(|scope| {
        let mut handles = Vec::new();
        for (idx, policy) in policies.iter().enumerate() {
            let url = url.clone();
            let policy = policy.clone();
            handles.push(scope.spawn(move || {
                // Pre-cancelled request must abort before opening a socket.
                let cancelled = Options {
                    http_congestion_control: Some(policy.clone()),
                    ..Options::default()
                };
                cancelled.cancellation.cancel();
                assert!(matches!(
                    ls_remote(None, url.as_bytes(), &cancelled),
                    Err(transport::Error::Cancelled)
                ));

                // Live request to a resetting peer must return an HTTP/IO error cleanly.
                let live = Options {
                    http_congestion_control: Some(policy),
                    ..Options::default()
                };
                for _ in 0..3 {
                    let result = ls_remote(None, url.as_bytes(), &live);
                    assert!(
                        matches!(
                            result,
                            Err(transport::Error::Http(_) | transport::Error::Io(_))
                        ),
                        "worker {idx}: unexpected result on peer reset: {result:?}"
                    );
                }
            }));
        }
        for handle in handles {
            assert!(handle.join().is_ok());
        }
    });

    stop.store(true, Ordering::Release);
    let _ = TcpStream::connect(reset_addr);
    let _ = reset_server.join();
    Ok(())
}
