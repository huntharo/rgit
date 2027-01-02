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
        Arc,
        atomic::{AtomicBool, AtomicUsize, Ordering},
        mpsc,
    },
    thread,
    time::Duration,
};

#[cfg(target_os = "linux")]
use rgit_core::transport::current_tcp_congestion;
use rgit_core::{
    BStr, ObjectId, Repository,
    transport::{
        self, CloneMode, CloneOptions, FetchOptions, HttpCongestionControl, Options, PushOptions,
        PushRef, TransportRepository, apply_tcp_congestion, clone, clone_with_mode, fetch_with,
        ls_remote, measure_http_transport_work, push_with,
        server::{HttpBackendEnv, ReceiveHook, ReceiveHookCall, ReceiveHooks, http_backend},
    },
    write::{self, CommitRequest, InitOptions, ObjectFormat, RefFormat, Signature},
};

type Result<T = ()> = std::result::Result<T, Box<dyn std::error::Error>>;

const SUPPORTS_PER_SOCKET_CONGESTION: bool = cfg!(any(
    target_os = "linux",
    target_os = "android",
    target_os = "freebsd",
    target_os = "fuchsia",
    target_os = "illumos"
));

/// Independent documented preference order (kept separate from the production constant).
const DOCUMENTED_AUTO_ORDER: &[&str] = &["bbr3", "bbr2", "bbr"];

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

/// Assert that every TCP connect in `work` attempted the exact sequence required
/// by the documented contract for `expected_mode`.
fn assert_recorded_attempts(
    work: &transport::HttpTransportWork,
    expected_mode: &HttpCongestionControl,
    context: &str,
) {
    assert!(
        work.tcp_connects >= 1,
        "{context}: expected at least one TCP connect, got {work:?}"
    );
    if !SUPPORTS_PER_SOCKET_CONGESTION {
        assert!(
            work.attempted_algorithms.is_empty(),
            "{context}: no-op platform should not issue TCP_CONGESTION attempts: {work:?}"
        );
        return;
    }
    match expected_mode {
        HttpCongestionControl::OsDefault => {
            assert!(
                work.attempted_algorithms.is_empty(),
                "{context}: OsDefault must make zero TCP_CONGESTION attempts, got {work:?}"
            );
            assert!(
                work.applied_algorithms.is_empty(),
                "{context}: OsDefault must apply zero algorithms, got {work:?}"
            );
        }
        HttpCongestionControl::Auto => {
            assert!(
                !work.attempted_algorithms.is_empty(),
                "{context}: Auto must attempt at least one candidate from {DOCUMENTED_AUTO_ORDER:?}"
            );
            assert!(
                work.attempted_algorithms.len() <= work.tcp_connects * DOCUMENTED_AUTO_ORDER.len(),
                "{context}: Auto attempts exceeded 3 * tcp_connects: {work:?}"
            );
            // Partition into per-connect prefixes of ["bbr3", "bbr2", "bbr"].
            let mut idx = 0usize;
            let mut connects_seen = 0usize;
            while idx < work.attempted_algorithms.len() {
                assert_eq!(
                    work.attempted_algorithms[idx], DOCUMENTED_AUTO_ORDER[0],
                    "{context}: each Auto connect must start probing at {:?}, got {:?}",
                    DOCUMENTED_AUTO_ORDER[0], work.attempted_algorithms
                );
                let mut pos = 1usize;
                idx += 1;
                while idx < work.attempted_algorithms.len()
                    && pos < DOCUMENTED_AUTO_ORDER.len()
                    && work.attempted_algorithms[idx] == DOCUMENTED_AUTO_ORDER[pos]
                {
                    idx += 1;
                    pos += 1;
                }
                connects_seen += 1;
            }
            assert_eq!(
                connects_seen, work.tcp_connects,
                "{context}: expected one Auto probe prefix per TCP connect: {work:?}"
            );
        }
        HttpCongestionControl::Algorithm(name) => {
            let expected: Vec<&str> = vec![name.as_str(); work.tcp_connects];
            let actual: Vec<&str> = work
                .attempted_algorithms
                .iter()
                .map(String::as_str)
                .collect();
            assert_eq!(
                actual, expected,
                "{context}: explicit mode must attempt {name:?} exactly once per connect"
            );
        }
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
        for (label, cfg_override, expected_policy) in [
            ("auto", None, HttpCongestionControl::Auto),
            (
                "explicit-auto",
                Some("rgit.httpCongestionControl=auto"),
                HttpCongestionControl::Auto,
            ),
            (
                "default",
                Some("rgit.httpCongestionControl=default"),
                HttpCongestionControl::OsDefault,
            ),
            (
                "off",
                Some("rgit.httpCongestionControl=off"),
                HttpCongestionControl::OsDefault,
            ),
            (
                "cubic",
                Some("rgit.httpCongestionControl=cubic"),
                HttpCongestionControl::Algorithm("cubic".to_owned()),
            ),
            (
                "unknown-fallback",
                Some("rgit.httpCongestionControl=nonexistent_cc_algo"),
                HttpCongestionControl::Algorithm("nonexistent_cc_algo".to_owned()),
            ),
        ] {
            let dest = tmp.path().join(format!("{repo_name}-{label}"));
            let mut opts = Options {
                config_overrides: Some(cfg_override.into_iter().map(OsString::from).collect()),
                ..Options::default()
            };
            let (clone_res, clone_work) =
                measure_http_transport_work(|| clone(url.as_bytes(), &dest, false, true, &opts));
            clone_res?;
            assert_recorded_attempts(
                &clone_work,
                &expected_policy,
                &format!("http clone {repo_name} ({label})"),
            );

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
            let (push_res, push_work) = measure_http_transport_work(|| {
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
                )
            });
            push_res?;
            assert_recorded_attempts(
                &push_work,
                &expected_policy,
                &format!("http push {repo_name} ({label})"),
            );

            // Fetch back and verify tip parity.
            let fetch_spec = format!("+{target_ref}:refs/remotes/origin/test-{label}");
            let fetch_specs = [fetch_spec.as_bytes()];
            let (fetch_res, fetch_work) = measure_http_transport_work(|| {
                fetch_with(
                    &tr,
                    b"origin",
                    FetchOptions {
                        refspecs: &fetch_specs,
                        ..FetchOptions::default()
                    },
                    &opts,
                )
            });
            fetch_res?;
            assert_recorded_attempts(
                &fetch_work,
                &expected_policy,
                &format!("http fetch {repo_name} ({label})"),
            );
            let fetched = cloned.resolve(BStr::new(
                format!("refs/remotes/origin/test-{label}").as_bytes(),
            ))?;
            assert_eq!(
                fetched, pushed.id,
                "fetch parity mismatch for {repo_name} ({label})"
            );
        }
    }

    // Invalid syntax must fail cleanly BEFORE opening any TCP connection.
    let quiet_listener = TcpListener::bind("127.0.0.1:0")?;
    let quiet_addr = quiet_listener.local_addr()?;
    quiet_listener.set_nonblocking(true)?;
    let bad_opts = Options {
        config_overrides: Some(vec![OsString::from(
            "rgit.httpCongestionControl=bad value with spaces",
        )]),
        ..Options::default()
    };
    let (err, work) = measure_http_transport_work(|| {
        ls_remote(
            None,
            format!("http://{quiet_addr}/repo.git").as_bytes(),
            &bad_opts,
        )
    });
    assert!(
        matches!(
            err,
            Err(transport::Error::Protocol(
                "invalid rgit.httpCongestionControl"
            ))
        ),
        "expected invalid config error, got {err:?}"
    );
    assert_eq!(work.tcp_connects, 0);
    assert!(
        matches!(quiet_listener.accept(), Err(ref e) if e.kind() == io::ErrorKind::WouldBlock),
        "malformed rgit.httpCongestionControl must not open a TCP connection"
    );
    Ok(())
}

/// Verify that BOTH HTTP and HTTPS connectors actually execute the configured
/// congestion-control attempts on every connect (catching removal of
/// `apply_tcp_congestion` from `try_connect_single`).
#[test]
fn http_and_https_connectors_attempt_selected_algorithms() -> Result {
    let listener = TcpListener::bind("127.0.0.1:0")?;
    let addr = listener.local_addr()?;
    listener.set_nonblocking(true)?;
    let stop = Arc::new(AtomicBool::new(false));
    let stop_accept = Arc::clone(&stop);
    let peer = thread::spawn(move || {
        while !stop_accept.load(Ordering::Acquire) {
            match listener.accept() {
                Ok((stream, _)) => drop(stream),
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                    thread::sleep(Duration::from_millis(1));
                }
                Err(_) => break,
            }
        }
    });

    for scheme in ["http", "https"] {
        let url = format!("{scheme}://{addr}/repo.git");
        for (label, policy) in [
            ("auto", HttpCongestionControl::Auto),
            ("off", HttpCongestionControl::OsDefault),
            (
                "cubic",
                HttpCongestionControl::Algorithm("cubic".to_owned()),
            ),
            (
                "unknown",
                HttpCongestionControl::Algorithm("rgit_no_such_cc_probe".to_owned()),
            ),
        ] {
            let opts = Options {
                http_congestion_control: Some(policy.clone()),
                ..Options::default()
            };
            let (res, work) =
                measure_http_transport_work(|| ls_remote(None, url.as_bytes(), &opts));
            // The loopback peer closes before HTTP/TLS completion, after TCP connect.
            assert!(
                matches!(
                    res,
                    Err(transport::Error::Http(_) | transport::Error::Io(_))
                ),
                "{scheme} ({label}): unexpected result {res:?}"
            );
            assert_recorded_attempts(&work, &policy, &format!("{scheme} connector ({label})"));
        }
    }

    stop.store(true, Ordering::Release);
    let _ = TcpStream::connect(addr);
    let _ = peer.join();
    Ok(())
}

/// Multi-URL push with a local destination followed by an HTTP destination must
/// reject malformed `rgit.httpCongestionControl` during destination approval
/// BEFORE the first destination publishes any ref and BEFORE any TCP connect.
#[test]
fn multi_url_push_validates_congestion_before_first_destination_writes() -> Result {
    let tmp = tempfile::tempdir()?;
    let bare_first = tmp.path().join("first.git");
    write::init(
        &bare_first,
        &InitOptions {
            bare: true,
            object_format: ObjectFormat::Sha1,
            initial_branch: b"main".to_vec(),
        },
    )?;

    let work_dir = tmp.path().join("work");
    let work = write::init(
        &work_dir,
        &InitOptions {
            bare: false,
            object_format: ObjectFormat::Sha1,
            initial_branch: b"main".to_vec(),
        },
    )?;
    fs::write(work_dir.join("a.txt"), b"hello\n")?;
    work.add(&[BStr::new(b"a.txt")])?;
    work.commit(&CommitRequest {
        message: b"commit\n".to_vec(),
        author: sig(1_700_000_200),
        committer: sig(1_700_000_200),
        allow_empty: false,
    })?;

    let quiet_listener = TcpListener::bind("127.0.0.1:0")?;
    let quiet_addr = quiet_listener.local_addr()?;
    quiet_listener.set_nonblocking(true)?;

    let bare_first_cfg = bare_first
        .to_string_lossy()
        .replace('\\', "\\\\")
        .replace('"', "\\\"");
    let cfg_path = work_dir.join(".git/config");
    let mut cfg = fs::read_to_string(&cfg_path)?;
    cfg.push_str(&format!(
        "\n[remote \"multi\"]\n\turl = \"{bare_first_cfg}\"\n\tpushurl = \"{bare_first_cfg}\"\n\tpushurl = http://{quiet_addr}/second.git\n"
    ));
    fs::write(&cfg_path, cfg)?;

    let tr = TransportRepository::discover(&work_dir)?;
    let opts = Options {
        directory: Some(work_dir.clone()),
        config_overrides: Some(vec![OsString::from(
            "rgit.httpCongestionControl=invalid value",
        )]),
        ..Options::default()
    };
    let (res, work_stats) = measure_http_transport_work(|| {
        push_with(
            &tr,
            Some(b"multi"),
            &[PushRef {
                source: b"refs/heads/main",
                destination: b"refs/heads/main",
                force: false,
            }],
            PushOptions::default(),
            &opts,
        )
    });
    assert!(
        matches!(
            res,
            Err(transport::Error::Protocol(
                "invalid rgit.httpCongestionControl"
            ))
        ),
        "expected malformed congestion error before push starts, got {res:?}"
    );
    assert_eq!(work_stats.tcp_connects, 0);
    assert!(
        matches!(quiet_listener.accept(), Err(ref e) if e.kind() == io::ErrorKind::WouldBlock),
        "second HTTP pushurl must not be contacted"
    );

    // First local bare destination must remain completely untouched (unborn main).
    let first_repo = Repository::discover(&bare_first)?;
    assert!(
        first_repo.resolve(BStr::new(b"refs/heads/main")).is_err(),
        "first push destination must not publish refs when a later HTTP URL has invalid congestion config"
    );
    Ok(())
}

/// Clone-local `-c` (`CloneMode::config`) must govern the initial peer
/// connection and validate malformed settings before opening any TCP socket.
#[test]
fn clone_local_config_governs_initial_connection_and_validates_before_connect() -> Result {
    let tmp = tempfile::tempdir()?;
    let root = tmp.path().join("srv");
    fs::create_dir_all(&root)?;
    let tip = seed_remote_repo(
        &root,
        "clone-local.git",
        ObjectFormat::Sha1,
        RefFormat::Files,
        16 * 1024,
    )?;
    let server = LocalSmartHttpServer::start(root)?;
    let url = server.url("clone-local.git");

    // 1. Clone-local `-c rgit.httpCongestionControl=off` without global config_overrides.
    let off_cfg = [OsString::from("rgit.httpCongestionControl=off")];
    let dest_off = tmp.path().join("cloned-off");
    let (res, work_off) = measure_http_transport_work(|| {
        clone_with_mode(
            url.as_bytes(),
            &dest_off,
            CloneOptions {
                bare: false,
                checkout: true,
                no_hardlinks: false,
                depth: None,
                cut: transport::ShallowCut::default(),
                single_branch: false,
                branch: None,
                filter: None,
                bundle_uri: None,
                ref_format: RefFormat::Files,
                references: &[],
                dissociate: false,
            },
            CloneMode {
                config: &off_cfg,
                ..CloneMode::default()
            },
            &Options::default(),
        )
    });
    let repo_off = res?;
    assert_eq!(repo_off.resolve(BStr::new(b"HEAD"))?, tip);
    assert_recorded_attempts(
        &work_off,
        &HttpCongestionControl::OsDefault,
        "clone -c rgit.httpCongestionControl=off",
    );

    // 2. Clone-local `-c rgit.httpCongestionControl=cubic` overrides default Auto.
    let cubic_cfg = [OsString::from("rgit.httpCongestionControl=cubic")];
    let dest_cubic = tmp.path().join("cloned-cubic");
    let (res, work_cubic) = measure_http_transport_work(|| {
        clone_with_mode(
            url.as_bytes(),
            &dest_cubic,
            CloneOptions {
                bare: false,
                checkout: true,
                no_hardlinks: false,
                depth: None,
                cut: transport::ShallowCut::default(),
                single_branch: false,
                branch: None,
                filter: None,
                bundle_uri: None,
                ref_format: RefFormat::Files,
                references: &[],
                dissociate: false,
            },
            CloneMode {
                config: &cubic_cfg,
                ..CloneMode::default()
            },
            &Options::default(),
        )
    });
    let repo_cubic = res?;
    assert_eq!(repo_cubic.resolve(BStr::new(b"HEAD"))?, tip);
    assert_recorded_attempts(
        &work_cubic,
        &HttpCongestionControl::Algorithm("cubic".to_owned()),
        "clone -c rgit.httpCongestionControl=cubic",
    );

    // 3. Malformed clone-local `-c` must fail BEFORE connecting or creating destination.
    let quiet_listener = TcpListener::bind("127.0.0.1:0")?;
    let quiet_addr = quiet_listener.local_addr()?;
    quiet_listener.set_nonblocking(true)?;
    let bad_cfg = [OsString::from("rgit.httpCongestionControl=bad value")];
    let dest_bad = tmp.path().join("cloned-bad");
    let (err, work_bad) = measure_http_transport_work(|| {
        clone_with_mode(
            format!("http://{quiet_addr}/repo.git").as_bytes(),
            &dest_bad,
            CloneOptions {
                bare: false,
                checkout: true,
                no_hardlinks: false,
                depth: None,
                cut: transport::ShallowCut::default(),
                single_branch: false,
                branch: None,
                filter: None,
                bundle_uri: None,
                ref_format: RefFormat::Files,
                references: &[],
                dissociate: false,
            },
            CloneMode {
                config: &bad_cfg,
                ..CloneMode::default()
            },
            &Options::default(),
        )
    });
    assert!(
        matches!(
            err,
            Err(transport::Error::Protocol(
                "invalid rgit.httpCongestionControl"
            ))
        ),
        "expected malformed clone-local config error, got {:?}",
        err.err()
    );
    assert_eq!(work_bad.tcp_connects, 0);
    assert!(
        !dest_bad.exists(),
        "destination directory must not be created"
    );
    assert!(
        matches!(quiet_listener.accept(), Err(ref e) if e.kind() == io::ErrorKind::WouldBlock),
        "malformed clone -c config must not open a TCP connection"
    );
    Ok(())
}

/// Seeded Model-Based Test (MBT) comparing config resolution and real socket
/// congestion-control transitions against an independent reference model using
/// actual socket capabilities as the Linux oracle.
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

    // Real socket state-machine MBT: probe actual socket capabilities under this
    // process's permissions on control sockets, then compare random transition
    // sequences against the independent state model.
    let listener = TcpListener::bind("127.0.0.1:0")?;
    let addr = listener.local_addr()?;
    listener.set_nonblocking(true)?;
    let stop = Arc::new(AtomicBool::new(false));
    let stop_accept = Arc::clone(&stop);
    let accept = thread::spawn(move || -> io::Result<Vec<TcpStream>> {
        let mut accepted = Vec::new();
        while !stop_accept.load(Ordering::Acquire) {
            match listener.accept() {
                Ok((stream, _)) => accepted.push(stream),
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                    thread::sleep(Duration::from_millis(1));
                }
                Err(error) => return Err(error),
            }
        }
        Ok(accepted)
    });

    let stream = TcpStream::connect(addr)?;

    #[cfg(target_os = "linux")]
    {
        let mut model_active = current_tcp_congestion(&stream)
            .ok_or("Linux TCP_CONGESTION getsockopt must succeed on connected socket")?;

        // Build candidate universe from known CCs + baseline + any readable /proc entries,
        // then determine ground-truth kernel acceptability by probing a control socket.
        let mut universe = vec![
            "bbr3".to_owned(),
            "bbr2".to_owned(),
            "bbr".to_owned(),
            "cubic".to_owned(),
            "reno".to_owned(),
            model_active.clone(),
        ];
        if let Ok(raw) = fs::read_to_string("/proc/sys/net/ipv4/tcp_allowed_congestion_control") {
            for name in raw.split_whitespace() {
                if !universe.iter().any(|existing| existing == name) {
                    universe.push(name.to_owned());
                }
            }
        }
        universe.sort();
        universe.dedup();

        let mut supported = Vec::new();
        for name in &universe {
            let probe = TcpStream::connect(addr)?;
            let policy = HttpCongestionControl::Algorithm(name.clone());
            if apply_tcp_congestion(&probe, &policy).is_some()
                && current_tcp_congestion(&probe).as_deref() == Some(name.as_str())
            {
                supported.push(name.clone());
            }
        }

        let mut actions: Vec<HttpCongestionControl> = vec![
            HttpCongestionControl::Auto,
            HttpCongestionControl::OsDefault,
            HttpCongestionControl::Algorithm("rgit_invalid_cc_1".to_owned()),
            HttpCongestionControl::Algorithm("rgit_invalid_cc_2".to_owned()),
        ];
        for name in &universe {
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
                    let expected = DOCUMENTED_AUTO_ORDER
                        .iter()
                        .copied()
                        .find(|cand| supported.iter().any(|s| s == cand));
                    assert_eq!(applied, expected, "step {step}: Auto selection mismatch");
                    if let Some(next) = expected {
                        model_active = next.to_owned();
                    }
                }
                HttpCongestionControl::Algorithm(name) => {
                    if supported.iter().any(|s| s == name) {
                        assert_eq!(
                            applied,
                            Some(name.as_str()),
                            "step {step}: supported {name}"
                        );
                        model_active = name.clone();
                    } else {
                        assert_eq!(
                            applied, None,
                            "step {step}: unsupported {name} must fall back"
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

    drop(stream);
    stop.store(true, Ordering::Release);
    let _ = TcpStream::connect(addr);
    let _ = accept
        .join()
        .map_err(|_| io::Error::other("accept panicked"))??;
    Ok(())
}

/// Deterministic `n / 2n / 4n` scaling audit using thread-isolated transport
/// work counters (safe under parallel `core_suite` execution), proving
/// per-connection TCP congestion setup is strictly `O(1)` per TCP connect across
/// payload sizes and pooled keep-alive requests.
#[test]
fn scaling_audit_congestion_setup_is_o1_across_n_2n_4n_payloads_and_requests() -> Result {
    let tmp = tempfile::tempdir()?;
    let root = tmp.path().join("srv");
    fs::create_dir_all(&root)?;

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

        let (auto_res, auto_work) = measure_http_transport_work(|| {
            clone(
                url.as_bytes(),
                &tmp.path().join(format!("auto-{idx}")),
                false,
                true,
                &Options {
                    http_congestion_control: Some(HttpCongestionControl::Auto),
                    ..Options::default()
                },
            )
        });
        auto_res?;
        assert_recorded_attempts(
            &auto_work,
            &HttpCongestionControl::Auto,
            &format!("scaling Auto n={payload_bytes}"),
        );
        // Keep-alive pools the discovery GET and upload-pack POST onto one TCP socket.
        assert_eq!(
            server.connection_count(),
            1,
            "Smart HTTP clone should reuse keep-alive TCP connection (requests={})",
            server.request_count()
        );
        auto_attempts.push((auto_work.tcp_connects, auto_work.attempted_algorithms.len()));

        let (def_res, def_work) = measure_http_transport_work(|| {
            clone(
                url.as_bytes(),
                &tmp.path().join(format!("def-{idx}")),
                false,
                true,
                &Options {
                    http_congestion_control: Some(HttpCongestionControl::OsDefault),
                    ..Options::default()
                },
            )
        });
        def_res?;
        assert_recorded_attempts(
            &def_work,
            &HttpCongestionControl::OsDefault,
            &format!("scaling OsDefault n={payload_bytes}"),
        );
        default_attempts.push((def_work.tcp_connects, def_work.attempted_algorithms.len()));
    }

    // Scaling invariant across n, 2n, 4n payload sizes: congestion attempts stay constant.
    assert_eq!(
        auto_attempts[0], auto_attempts[1],
        "Auto work grew from n to 2n: {auto_attempts:?}"
    );
    assert_eq!(
        auto_attempts[1], auto_attempts[2],
        "Auto work grew from 2n to 4n: {auto_attempts:?}"
    );
    assert!(
        default_attempts.iter().all(|&(_, a)| a == 0),
        "OsDefault attempts must stay 0 across n/2n/4n: {default_attempts:?}"
    );
    Ok(())
}

/// Deterministic fault / interleaving test (DST) exercising:
/// 1. Pre-cancelled requests opening zero TCP connections,
/// 2. True mid-flight cancellation after the server has read an active HTTP request,
/// 3. Concurrent peer resets across every congestion policy without deadlocks or panics.
#[test]
fn dst_fault_resilience_concurrent_resets_and_cancellation() -> Result {
    // 1. Pre-cancelled request must never connect to the peer.
    let quiet_listener = TcpListener::bind("127.0.0.1:0")?;
    let quiet_addr = quiet_listener.local_addr()?;
    quiet_listener.set_nonblocking(true)?;
    for policy in [
        HttpCongestionControl::Auto,
        HttpCongestionControl::OsDefault,
        HttpCongestionControl::Algorithm("cubic".to_owned()),
        HttpCongestionControl::Algorithm("nonexistent_dst_cc".to_owned()),
    ] {
        let cancelled = Options {
            http_congestion_control: Some(policy),
            ..Options::default()
        };
        cancelled.cancellation.cancel();
        let (res, work) = measure_http_transport_work(|| {
            ls_remote(
                None,
                format!("http://{quiet_addr}/repo.git").as_bytes(),
                &cancelled,
            )
        });
        assert!(matches!(res, Err(transport::Error::Cancelled)));
        assert_eq!(work.tcp_connects, 0);
    }
    assert!(
        matches!(quiet_listener.accept(), Err(ref e) if e.kind() == io::ErrorKind::WouldBlock),
        "pre-cancelled requests must not open any TCP connection"
    );

    // 2. True mid-flight cancellation: synchronize with server AFTER it reads
    // the active HTTP discovery request, cancel in flight, then let the server
    // send a valid discovery response so the client hits the in-flight cancellation check.
    let inflight_listener = TcpListener::bind("127.0.0.1:0")?;
    let inflight_addr = inflight_listener.local_addr()?;
    let (req_tx, req_rx) = mpsc::channel::<()>();
    let (cancel_tx, cancel_rx) = mpsc::channel::<()>();
    let inflight_server = thread::spawn(move || -> io::Result<usize> {
        let (mut stream, _) = inflight_listener.accept()?;
        stream.set_read_timeout(Some(Duration::from_secs(5)))?;
        let mut reader = BufReader::new(stream.try_clone()?);
        loop {
            let mut line = String::new();
            if reader.read_line(&mut line)? == 0 {
                break;
            }
            if line == "\r\n" || line == "\n" {
                break;
            }
        }
        let _ = req_tx.send(());
        let _ = cancel_rx.recv_timeout(Duration::from_secs(5));
        let body = b"001e# service=git-upload-pack\n0000000eversion 2\n0000";
        let _ = write!(
            stream,
            "HTTP/1.1 200 OK\r\nContent-Type: application/x-git-upload-pack-advertisement\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            body.len()
        );
        let _ = stream.write_all(body);
        let _ = stream.flush();
        Ok(1)
    });

    let inflight_opts = Options {
        http_congestion_control: Some(HttpCongestionControl::Auto),
        ..Options::default()
    };
    let cancel_handle = inflight_opts.cancellation.clone();
    let cancel_trigger = thread::spawn(move || {
        if req_rx.recv_timeout(Duration::from_secs(5)).is_ok() {
            cancel_handle.cancel();
            let _ = cancel_tx.send(());
        }
    });
    let (inflight_res, inflight_work) = measure_http_transport_work(|| {
        ls_remote(
            None,
            format!("http://{inflight_addr}/repo.git").as_bytes(),
            &inflight_opts,
        )
    });
    assert!(cancel_trigger.join().is_ok());
    let handled = inflight_server
        .join()
        .map_err(|_| io::Error::other("in-flight server panicked"))??;
    assert_eq!(
        handled, 1,
        "server must have received the in-flight request"
    );
    assert_recorded_attempts(
        &inflight_work,
        &HttpCongestionControl::Auto,
        "mid-flight cancelled request",
    );
    assert!(
        matches!(inflight_res, Err(transport::Error::Cancelled)),
        "expected Cancelled after mid-flight cancel, got {inflight_res:?}"
    );

    // 3. Server that accepts connections and immediately closes them concurrently.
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
                let live = Options {
                    http_congestion_control: Some(policy.clone()),
                    ..Options::default()
                };
                for _ in 0..3 {
                    let (result, work) =
                        measure_http_transport_work(|| ls_remote(None, url.as_bytes(), &live));
                    assert!(
                        matches!(
                            result,
                            Err(transport::Error::Http(_) | transport::Error::Io(_))
                        ),
                        "worker {idx}: unexpected result on peer reset: {result:?}"
                    );
                    assert_recorded_attempts(&work, &policy, &format!("reset worker {idx}"));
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
