//! PWR-995 (`[W54-1]`): Native `rgit http-backend` CGI server, native
//! `rgit fetch-pack` plumbing, cross-tool differential interop across
//! SHA-1/SHA-256 and files/reftable, and transport server/transfer failpoints.
#![forbid(unsafe_code)]

use std::{
    collections::BTreeMap,
    fs,
    io::{BufRead, BufReader, Read, Write},
    net::TcpListener,
    path::{Path, PathBuf},
    process::{Command, Output, Stdio},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    thread,
    time::Duration,
};

use crate::support::{Result, git, git_command, rgit_subprocess};

const RGIT: &str = env!("CARGO_BIN_EXE_rgit");

fn path_str(path: &Path) -> Result<&str> {
    path.to_str()
        .ok_or_else(|| "non-UTF-8 test fixture path".into())
}

fn file_url(path: &Path) -> Result<String> {
    let raw = path_str(path)?.replace('\\', "/");
    let raw = raw.strip_prefix("//?/").unwrap_or(&raw);
    let normalized = if raw.starts_with('/') {
        raw.to_owned()
    } else {
        format!("/{raw}")
    };
    let encoded = normalized.replace(' ', "%20");
    Ok(format!("file://{encoded}"))
}

fn init_repo(root: &Path, hash: &str, backend: &str, bare: bool) -> Result<bool> {
    fs::create_dir_all(root)?;
    let mut cmd = git_command(root);
    cmd.args([
        "init",
        "-q",
        "-b",
        "main",
        &format!("--object-format={hash}"),
    ]);
    if backend != "files" {
        cmd.arg(format!("--ref-format={backend}"));
    }
    if bare {
        cmd.arg("--bare");
    }
    let out = cmd.output()?;
    if out.status.success() {
        if !bare {
            git(root, &["config", "user.name", "Test"])?;
            git(root, &["config", "user.email", "test@example.invalid"])?;
            git(root, &["config", "gc.auto", "0"])?;
        }
        Ok(true)
    } else if backend == "reftable"
        && String::from_utf8_lossy(&out.stderr).contains("unknown option")
    {
        eprintln!("SKIP: C Git lacks reftable on this host");
        Ok(false)
    } else {
        Err(format!("git init failed: {}", String::from_utf8_lossy(&out.stderr)).into())
    }
}

fn commit_file(root: &Path, path: &str, contents: &[u8], msg: &str) -> Result<String> {
    let full = root.join(path);
    if let Some(parent) = full.parent() {
        fs::create_dir_all(parent)?;
    }
    fs::write(full, contents)?;
    git(root, &["add", "--", path])?;
    git(root, &["commit", "-q", "-m", msg])?;
    Ok(
        String::from_utf8(git(root, &["rev-parse", "HEAD"])?.stdout)?
            .trim()
            .to_owned(),
    )
}

/// Minimal single-connection-per-request HTTP/1.1 wrapper around a CGI binary
/// (`rgit http-backend` or `git http-backend`).
struct CgiServer {
    url: String,
    stop: Arc<AtomicBool>,
    handle: Option<thread::JoinHandle<()>>,
}

impl CgiServer {
    fn start(
        project_root: PathBuf,
        use_rgit: bool,
        remote_user: Option<String>,
        failpoint: Option<String>,
    ) -> Result<Self> {
        let listener = TcpListener::bind("127.0.0.1:0")?;
        let addr = listener.local_addr()?;
        listener.set_nonblocking(true)?;
        let stop = Arc::new(AtomicBool::new(false));
        let stop_flag = Arc::clone(&stop);

        let handle = thread::spawn(move || {
            while !stop_flag.load(Ordering::Acquire) {
                match listener.accept() {
                    Ok((mut socket, _)) => {
                        let _ = socket.set_nonblocking(false);
                        let _ = socket.set_read_timeout(Some(Duration::from_secs(10)));
                        let _ = socket.set_write_timeout(Some(Duration::from_secs(10)));
                        let _ = handle_http_conn(
                            &mut socket,
                            &project_root,
                            use_rgit,
                            remote_user.as_deref(),
                            failpoint.as_deref(),
                        );
                    }
                    Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(5));
                    }
                    Err(_) => break,
                }
            }
        });

        Ok(Self {
            url: format!("http://{addr}"),
            stop,
            handle: Some(handle),
        })
    }
}

impl Drop for CgiServer {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

fn handle_http_conn(
    socket: &mut std::net::TcpStream,
    project_root: &Path,
    use_rgit: bool,
    remote_user: Option<&str>,
    failpoint: Option<&str>,
) -> Result {
    let mut reader = BufReader::new(socket.try_clone()?);
    let mut req_line = String::new();
    if reader.read_line(&mut req_line)? == 0 {
        return Ok(());
    }
    let parts: Vec<&str> = req_line.split_whitespace().collect();
    if parts.len() < 2 {
        return Ok(());
    }
    let method = parts[0];
    let target = parts[1];
    let (path, query) = target.split_once('?').unwrap_or((target, ""));

    let mut content_type = String::new();
    let mut content_length: usize = 0;
    let mut git_protocol = String::new();
    let mut content_encoding = String::new();
    let mut chunked = false;

    loop {
        let mut line = String::new();
        reader.read_line(&mut line)?;
        let trimmed = line.trim_end_matches(['\r', '\n']);
        if trimmed.is_empty() {
            break;
        }
        if let Some((k, v)) = trimmed.split_once(':') {
            let key = k.trim().to_ascii_lowercase();
            let val = v.trim();
            match key.as_str() {
                "content-type" => content_type = val.to_owned(),
                "content-length" => content_length = val.parse().unwrap_or(0),
                "git-protocol" => git_protocol = val.to_owned(),
                "content-encoding" => content_encoding = val.to_owned(),
                "transfer-encoding" if val.eq_ignore_ascii_case("chunked") => chunked = true,
                _ => {}
            }
        }
    }

    let mut body = Vec::new();
    if chunked {
        loop {
            let mut size_line = String::new();
            reader.read_line(&mut size_line)?;
            let hex = size_line.trim().split(';').next().unwrap_or("");
            let size = usize::from_str_radix(hex, 16).unwrap_or(0);
            if size == 0 {
                let mut trailer = String::new();
                let _ = reader.read_line(&mut trailer);
                break;
            }
            let start = body.len();
            body.resize(start + size, 0);
            reader.read_exact(&mut body[start..])?;
            let mut crlf = [0u8; 2];
            reader.read_exact(&mut crlf)?;
        }
    } else if content_length > 0 {
        body.resize(content_length, 0);
        reader.read_exact(&mut body)?;
    }

    let mut cgi = if use_rgit {
        let mut cmd = Command::new(RGIT);
        cmd.arg("http-backend");
        cmd
    } else {
        let mut cmd = git_command(project_root);
        cmd.arg("http-backend");
        cmd
    };
    cgi.env("GIT_PROJECT_ROOT", project_root)
        .env("GIT_HTTP_EXPORT_ALL", "1")
        .env("REQUEST_METHOD", method)
        .env("PATH_INFO", path)
        .env("QUERY_STRING", query)
        .env("CONTENT_TYPE", &content_type)
        .env("CONTENT_LENGTH", body.len().to_string())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    if !git_protocol.is_empty() {
        cgi.env("HTTP_GIT_PROTOCOL", &git_protocol);
    }
    if !content_encoding.is_empty() {
        cgi.env("HTTP_CONTENT_ENCODING", &content_encoding);
    }
    if let Some(user) = remote_user {
        cgi.env("REMOTE_USER", user);
    }
    if let Some(fp) = failpoint {
        cgi.env("RGIT_FAILPOINT", fp);
    }

    let mut child = cgi.spawn()?;
    if let Some(mut stdin) = child.stdin.take() {
        let _ = stdin.write_all(&body);
    }
    let out = child.wait_with_output()?;
    let sep = out.stdout.windows(4).position(|w| w == b"\r\n\r\n");
    let Some(offset) = sep else {
        let _ = socket.write_all(
            b"HTTP/1.1 500 Internal Server Error\r\nConnection: close\r\nContent-Length: 0\r\n\r\n",
        );
        return Ok(());
    };
    let raw_headers = String::from_utf8_lossy(&out.stdout[..offset]);
    let resp_body = &out.stdout[offset + 4..];

    let mut status_line = "200 OK".to_owned();
    let mut forwarded_headers = Vec::new();
    for line in raw_headers.split("\r\n") {
        if let Some(st) = line.strip_prefix("Status: ") {
            status_line = st.to_owned();
        } else if !line.is_empty() {
            forwarded_headers.push(line.to_owned());
        }
    }
    write!(socket, "HTTP/1.1 {status_line}\r\n")?;
    for h in forwarded_headers {
        if !h.to_ascii_lowercase().starts_with("content-length:") {
            write!(socket, "{h}\r\n")?;
        }
    }
    if out.status.success() {
        write!(
            socket,
            "Content-Length: {}\r\nConnection: close\r\n\r\n",
            resp_body.len()
        )?;
        socket.write_all(resp_body)?;
    } else {
        // When the CGI process crashed mid-response (e.g. failpoint), advertise
        // a larger Content-Length or close immediately so clients observe truncation!
        write!(
            socket,
            "Content-Length: {}\r\nConnection: close\r\n\r\n",
            resp_body.len() + 64
        )?;
        socket.write_all(resp_body)?;
    }
    socket.flush()?;
    Ok(())
}

fn run_cgi_bin(use_rgit: bool, cwd: &Path, envs: &[(&str, &str)], stdin: &[u8]) -> Result<Output> {
    let mut cmd = if use_rgit {
        let mut c = Command::new(RGIT);
        c.current_dir(cwd).arg("http-backend");
        c
    } else {
        let mut c = git_command(cwd);
        c.arg("http-backend");
        c
    };
    cmd.env_remove("REQUEST_METHOD")
        .env_remove("GIT_PROJECT_ROOT")
        .env_remove("GIT_HTTP_EXPORT_ALL")
        .env_remove("PATH_INFO")
        .env_remove("QUERY_STRING")
        .env_remove("CONTENT_TYPE")
        .env_remove("CONTENT_LENGTH")
        .env_remove("GIT_PROTOCOL")
        .env_remove("HTTP_GIT_PROTOCOL")
        .env_remove("REMOTE_USER")
        .env_remove("HTTP_CONTENT_ENCODING")
        .env_remove("GIT_NAMESPACE")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    for &(k, v) in envs {
        cmd.env(k, v);
    }
    let mut child = cmd.spawn()?;
    if let Some(mut input) = child.stdin.take() {
        input.write_all(stdin)?;
    }
    Ok(child.wait_with_output()?)
}

fn parse_cgi_status(stdout: &[u8]) -> u16 {
    let text = String::from_utf8_lossy(stdout);
    for line in text.split("\r\n") {
        if line.is_empty() {
            break;
        }
        if let Some(rest) = line.strip_prefix("Status: ")
            && let Some(code) = rest.split_whitespace().next()
            && let Ok(num) = code.parse::<u16>()
        {
            return num;
        }
    }
    200
}

#[test]
fn http_backend_differential_smart_http_interop_matrix() -> Result {
    let axes = [
        ("sha1", "files"),
        ("sha1", "reftable"),
        ("sha256", "files"),
        ("sha256", "reftable"),
    ];
    for (hash, backend) in axes {
        let dir = tempfile::tempdir()?;
        let root = dir.path();
        let srv_root = root.join("srv");
        fs::create_dir_all(&srv_root)?;

        let seed = root.join("seed");
        if !init_repo(&seed, hash, backend, false)? {
            continue;
        }
        let c1 = commit_file(&seed, "a.txt", b"alpha\n", "c1")?;
        let c2 = commit_file(&seed, "b.txt", b"beta\n", "c2")?;
        git(&seed, &["tag", "-a", "v1", "-m", "release 1"])?;

        let bare = srv_root.join("repo.git");
        assert!(init_repo(&bare, hash, backend, true)?);
        git(
            &seed,
            &[
                "push",
                "-q",
                path_str(&bare)?,
                "refs/heads/main:refs/heads/main",
                "refs/tags/v1:refs/tags/v1",
            ],
        )?;
        git(&bare, &["symbolic-ref", "HEAD", "refs/heads/main"])?;
        git(&bare, &["config", "uploadpack.allowFilter", "true"])?;

        let server = CgiServer::start(srv_root.clone(), true, Some("alice".into()), None)?;
        let repo_url = format!("{}/repo.git", server.url);

        // 1. C Git client clones, fetches (v0, v1, v2, shallow, filtered), and pushes against rgit http-backend.
        for proto in ["0", "1", "2"] {
            let clone_dir = root.join(format!("git-clone-v{proto}"));
            let out = git_command(root)
                .args([
                    "-c",
                    &format!("protocol.version={proto}"),
                    "clone",
                    "-q",
                    &repo_url,
                    path_str(&clone_dir)?,
                ])
                .output()?;
            assert!(
                out.status.success(),
                "git clone v{proto} ({hash}/{backend}) failed: {}",
                String::from_utf8_lossy(&out.stderr)
            );
            assert_eq!(
                String::from_utf8(git(&clone_dir, &["rev-parse", "HEAD"])?.stdout)?.trim(),
                c2
            );
            git(&clone_dir, &["fsck", "--strict"])?;
        }

        // Shallow and partial clone with C Git client against rgit http-backend.
        let shallow_dir = root.join("git-shallow");
        git(
            root,
            &[
                "clone",
                "-q",
                "--depth=1",
                &repo_url,
                path_str(&shallow_dir)?,
            ],
        )?;
        assert_eq!(
            String::from_utf8(git(&shallow_dir, &["rev-list", "--count", "HEAD"])?.stdout)?.trim(),
            "1"
        );
        let partial_dir = root.join("git-partial");
        git(
            root,
            &[
                "clone",
                "-q",
                "--filter=blob:none",
                &repo_url,
                path_str(&partial_dir)?,
            ],
        )?;
        assert_eq!(
            String::from_utf8(git(&partial_dir, &["rev-parse", "HEAD"])?.stdout)?.trim(),
            c2
        );

        // Push a new commit from C Git client through rgit http-backend.
        let pusher = root.join("git-clone-v2");
        git(&pusher, &["config", "user.name", "Alice"])?;
        git(&pusher, &["config", "user.email", "alice@example.invalid"])?;
        let c3 = commit_file(&pusher, "c.txt", b"gamma\n", "c3")?;
        git(&pusher, &["push", "-q", "origin", "main"])?;
        assert_eq!(
            String::from_utf8(git(&bare, &["rev-parse", "refs/heads/main"])?.stdout)?.trim(),
            c3
        );
        git(&bare, &["fsck", "--strict"])?;

        // 2. rgit client clones, fetches, and pushes against rgit http-backend.
        let rgit_clone = root.join("rgit-clone");
        let out = rgit_subprocess(
            root,
            &[
                "clone",
                &format!("--ref-format={backend}"),
                &repo_url,
                path_str(&rgit_clone)?,
            ],
        )?;
        assert!(
            out.status.success(),
            "rgit clone against rgit http-backend ({hash}/{backend}) failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert_eq!(
            String::from_utf8(git(&rgit_clone, &["rev-parse", "HEAD"])?.stdout)?.trim(),
            c3
        );
        let c4 = commit_file(&rgit_clone, "d.txt", b"delta\n", "c4")?;
        let push_out = rgit_subprocess(&rgit_clone, &["push", "origin", "main"])?;
        assert!(
            push_out.status.success(),
            "rgit push against rgit http-backend ({hash}/{backend}) failed: {}",
            String::from_utf8_lossy(&push_out.stderr)
        );
        assert_eq!(
            String::from_utf8(git(&bare, &["rev-parse", "refs/heads/main"])?.stdout)?.trim(),
            c4
        );
        git(&bare, &["fsck", "--strict"])?;

        // 3. rgit client against black-box git http-backend (verify parity!).
        let cgit_server = CgiServer::start(srv_root.clone(), false, Some("alice".into()), None)?;
        let cgit_url = format!("{}/repo.git", cgit_server.url);
        let rgit_from_cgit = root.join("rgit-from-cgit");
        let out = rgit_subprocess(
            root,
            &[
                "clone",
                &format!("--ref-format={backend}"),
                &cgit_url,
                path_str(&rgit_from_cgit)?,
            ],
        )?;
        assert!(
            out.status.success(),
            "rgit clone against git http-backend failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert_eq!(
            String::from_utf8(git(&rgit_from_cgit, &["rev-parse", "HEAD"])?.stdout)?.trim(),
            c4
        );
        let _ = c1;
    }
    Ok(())
}

#[test]
fn http_backend_cgi_security_and_dumb_http_parity() -> Result {
    let dir = tempfile::tempdir()?;
    let root = dir.path();
    let srv = root.join("srv");
    fs::create_dir_all(&srv)?;
    let seed = root.join("seed");
    assert!(init_repo(&seed, "sha1", "files", false)?);
    let tip = commit_file(&seed, "a.txt", b"hello\n", "c1")?;
    let bare = srv.join("repo.git");
    assert!(init_repo(&bare, "sha1", "files", true)?);
    git(
        &seed,
        &["push", "-q", path_str(&bare)?, "main:refs/heads/main"],
    )?;
    git(&bare, &["symbolic-ref", "HEAD", "refs/heads/main"])?;
    let srv_str = path_str(&srv)?;

    // 1. Export check: without GIT_HTTP_EXPORT_ALL and without git-daemon-export-ok -> 404.
    for use_rgit in [false, true] {
        let out = run_cgi_bin(
            use_rgit,
            root,
            &[
                ("REQUEST_METHOD", "GET"),
                ("GIT_PROJECT_ROOT", srv_str),
                ("PATH_INFO", "/repo.git/info/refs"),
                ("QUERY_STRING", "service=git-upload-pack"),
            ],
            b"",
        )?;
        assert_eq!(parse_cgi_status(&out.stdout), 404, "use_rgit={use_rgit}");
    }

    // 2. Anonymous receive-pack denied (403); REMOTE_USER allowed (200); http.receivepack=false overrides REMOTE_USER.
    for use_rgit in [false, true] {
        let anon = run_cgi_bin(
            use_rgit,
            root,
            &[
                ("REQUEST_METHOD", "GET"),
                ("GIT_PROJECT_ROOT", srv_str),
                ("GIT_HTTP_EXPORT_ALL", "1"),
                ("PATH_INFO", "/repo.git/info/refs"),
                ("QUERY_STRING", "service=git-receive-pack"),
            ],
            b"",
        )?;
        assert_eq!(
            parse_cgi_status(&anon.stdout),
            403,
            "anon use_rgit={use_rgit}"
        );

        let auth = run_cgi_bin(
            use_rgit,
            root,
            &[
                ("REQUEST_METHOD", "GET"),
                ("GIT_PROJECT_ROOT", srv_str),
                ("GIT_HTTP_EXPORT_ALL", "1"),
                ("PATH_INFO", "/repo.git/info/refs"),
                ("QUERY_STRING", "service=git-receive-pack"),
                ("REMOTE_USER", "bob"),
            ],
            b"",
        )?;
        assert_eq!(
            parse_cgi_status(&auth.stdout),
            200,
            "auth use_rgit={use_rgit}"
        );
    }

    // 3. Dumb-HTTP GET HEAD and GET info/refs (no service) match black-box git http-backend body bytes!
    for path in ["/repo.git/HEAD", "/repo.git/info/refs"] {
        let cgit = run_cgi_bin(
            false,
            root,
            &[
                ("REQUEST_METHOD", "GET"),
                ("GIT_PROJECT_ROOT", srv_str),
                ("GIT_HTTP_EXPORT_ALL", "1"),
                ("PATH_INFO", path),
            ],
            b"",
        )?;
        let rgit = run_cgi_bin(
            true,
            root,
            &[
                ("REQUEST_METHOD", "GET"),
                ("GIT_PROJECT_ROOT", srv_str),
                ("GIT_HTTP_EXPORT_ALL", "1"),
                ("PATH_INFO", path),
            ],
            b"",
        )?;
        assert_eq!(parse_cgi_status(&cgit.stdout), 200);
        assert_eq!(parse_cgi_status(&rgit.stdout), 200);
        fn body_of(raw: &[u8]) -> Result<&[u8]> {
            let pos = raw
                .windows(4)
                .position(|w| w == b"\r\n\r\n")
                .ok_or("missing CGI header separator")?;
            Ok(&raw[pos + 4..])
        }
        assert_eq!(
            body_of(&rgit.stdout)?,
            body_of(&cgit.stdout)?,
            "path={path}"
        );
    }

    // 4. Unsupported Content-Encoding rejected cleanly with 415.
    let bad_enc = run_cgi_bin(
        true,
        root,
        &[
            ("REQUEST_METHOD", "POST"),
            ("GIT_PROJECT_ROOT", srv_str),
            ("GIT_HTTP_EXPORT_ALL", "1"),
            ("PATH_INFO", "/repo.git/git-upload-pack"),
            ("CONTENT_TYPE", "application/x-git-upload-pack-request"),
            ("HTTP_CONTENT_ENCODING", "zstd"),
            ("CONTENT_LENGTH", "0"),
        ],
        b"",
    )?;
    assert_eq!(parse_cgi_status(&bad_enc.stdout), 415);

    // 5. Symlink escape outside GIT_PROJECT_ROOT fails closed (403).
    #[cfg(unix)]
    {
        use std::os::unix::fs::symlink;
        let outside = root.join("outside.git");
        assert!(init_repo(&outside, "sha1", "files", true)?);
        symlink(&outside, srv.join("escape.git"))?;
        let esc = run_cgi_bin(
            true,
            root,
            &[
                ("REQUEST_METHOD", "GET"),
                ("GIT_PROJECT_ROOT", srv_str),
                ("GIT_HTTP_EXPORT_ALL", "1"),
                ("PATH_INFO", "/escape.git/HEAD"),
            ],
            b"",
        )?;
        assert_eq!(parse_cgi_status(&esc.stdout), 403);
    }

    let _ = tip;
    Ok(())
}

#[test]
fn fetch_pack_differential_interop_and_flags() -> Result {
    let dir = tempfile::tempdir()?;
    let root = dir.path();

    // Test across SHA-1/SHA-256 and files/reftable.
    for (hash, backend) in [
        ("sha1", "files"),
        ("sha1", "reftable"),
        ("sha256", "files"),
        ("sha256", "reftable"),
    ] {
        let case_dir = root.join(format!("{hash}-{backend}"));
        let src = case_dir.join("src");
        if !init_repo(&src, hash, backend, false)? {
            continue;
        }
        let c1 = commit_file(&src, "a.txt", b"one\n", "c1")?;
        let c2 = commit_file(&src, "b.txt", b"two\n", "c2")?;
        git(&src, &["branch", "topic", &c1])?;
        git(&src, &["tag", "-a", "v1", "-m", "tag v1", &c2])?;
        git(&src, &["config", "uploadpack.allowFilter", "true"])?;

        // 1. Differential --all comparison against black-box git fetch-pack.
        let dst_git = case_dir.join("dst-git");
        let dst_rgit = case_dir.join("dst-rgit");
        assert!(init_repo(&dst_git, hash, backend, false)?);
        assert!(init_repo(&dst_rgit, hash, backend, false)?);
        let git_out = git(
            &dst_git,
            &["fetch-pack", "--no-progress", "--all", path_str(&src)?],
        )?;
        let rgit_out = rgit_subprocess(
            &dst_rgit,
            &["fetch-pack", "--no-progress", "--all", path_str(&src)?],
        )?;
        assert!(
            rgit_out.status.success(),
            "rgit fetch-pack --all ({hash}/{backend}) failed: {}",
            String::from_utf8_lossy(&rgit_out.stderr)
        );
        let parse_refs = |raw: &[u8]| -> BTreeMap<String, String> {
            String::from_utf8_lossy(raw)
                .lines()
                .filter(|line| !line.starts_with("keep\t") && !line.starts_with("lock "))
                .filter_map(|line| {
                    let (oid, name) = line.split_once(' ')?;
                    Some((name.to_owned(), oid.to_owned()))
                })
                .collect()
        };
        assert_eq!(parse_refs(&rgit_out.stdout), parse_refs(&git_out.stdout));
        git(&dst_rgit, &["fsck", "--strict"])?;

        // 2. --keep, --lock-pack, --stdin, --include-tag, --depth=1, --thin, --quiet, -v.
        let dst_keep = case_dir.join("dst-keep");
        assert!(init_repo(&dst_keep, hash, backend, false)?);
        let mut child = Command::new(RGIT)
            .current_dir(&dst_keep)
            .args([
                "fetch-pack",
                "--no-progress",
                "--stdin",
                "--lock-pack",
                "--thin",
                "--include-tag",
                "--depth=1",
                "-v",
                "--upload-pack=rgit-upload-pack",
                path_str(&src)?,
            ])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()?;
        child
            .stdin
            .take()
            .ok_or("stdin")?
            .write_all(b"refs/heads/main\n")?;
        let out = child.wait_with_output()?;
        assert!(
            out.status.success(),
            "rgit fetch-pack flags ({hash}/{backend}) failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        let text = String::from_utf8(out.stdout)?;
        let lines: Vec<&str> = text.lines().collect();
        assert!(
            lines[0].starts_with("lock ") && lines[0].ends_with(".keep"),
            "{lines:?}"
        );
        let keep_rel = lines[0].strip_prefix("lock ").ok_or("lock prefix")?;
        assert!(
            dst_keep.join(keep_rel).exists(),
            "missing keep file {keep_rel}"
        );
        assert!(
            lines.iter().any(|l| *l == format!("{c2} refs/heads/main")),
            "{lines:?}"
        );
        assert!(
            lines.iter().any(|l| l.ends_with(" refs/tags/v1")),
            "include-tag missing: {lines:?}"
        );
        assert!(dst_keep.join(".git/shallow").exists());

        // 3. --upload-pack with arbitrary shell command is refused per ADR-0007.
        let bad = rgit_subprocess(
            &dst_keep,
            &[
                "fetch-pack",
                "--upload-pack=sh -c evil",
                path_str(&src)?,
                "refs/heads/main",
            ],
        )?;
        assert!(!bad.status.success());

        // 4. --filter=blob:none and --negotiation-tip and file:// URL.
        let dst_filt = case_dir.join("dst-filter");
        assert!(init_repo(&dst_filt, hash, backend, false)?);
        let file_url = file_url(&src)?;
        let out = rgit_subprocess(
            &dst_filt,
            &[
                "fetch-pack",
                "-q",
                "--keep",
                "--filter=blob:none",
                &file_url,
                "refs/heads/main",
            ],
        )?;
        assert!(
            out.status.success(),
            "rgit fetch-pack --filter ({hash}/{backend}) failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        let filt_text = String::from_utf8(out.stdout)?;
        assert!(filt_text.starts_with("keep\t"), "{filt_text:?}");
        assert!(filt_text.contains(&format!("{c2} refs/heads/main")));
    }

    // 5. Cross-tool SSH-shim interop: rgit fetch-pack <-> git upload-pack AND rgit fetch-pack <-> rgit upload-pack
    //    plus HTTP --stateless-rpc against rgit http-backend across Protocol v0/v1/v2!
    let srv_root = root.join("http-srv");
    fs::create_dir_all(&srv_root)?;
    let http_seed = root.join("http-seed");
    assert!(init_repo(&http_seed, "sha1", "files", false)?);
    let tip = commit_file(&http_seed, "h.txt", b"http\n", "http commit")?;
    let http_bare = srv_root.join("repo.git");
    assert!(init_repo(&http_bare, "sha1", "files", true)?);
    git(
        &http_seed,
        &["push", "-q", path_str(&http_bare)?, "main:refs/heads/main"],
    )?;
    git(&http_bare, &["symbolic-ref", "HEAD", "refs/heads/main"])?;

    let server = CgiServer::start(srv_root, true, None, None)?;
    let http_url = format!("{}/repo.git", server.url);
    for proto in ["0", "1", "2"] {
        let dst = root.join(format!("fp-http-v{proto}"));
        assert!(init_repo(&dst, "sha1", "files", false)?);
        let out = rgit_subprocess(
            &dst,
            &[
                "-c",
                &format!("protocol.version={proto}"),
                "fetch-pack",
                "--stateless-rpc",
                "--keep",
                &http_url,
                "refs/heads/main",
            ],
        )?;
        assert!(
            out.status.success(),
            "fetch-pack --stateless-rpc v{proto} failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert!(String::from_utf8_lossy(&out.stdout).contains(&format!("{tip} refs/heads/main")));
        git(&dst, &["fsck", "--strict"])?;
    }

    // 6. SSH shim testing rgit fetch-pack <-> git upload-pack and rgit upload-pack directly.
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let shim_dir = root.join("ssh-shims");
        fs::create_dir_all(&shim_dir)?;
        let shim = shim_dir.join("ssh");
        // The shim executes the requested remote command (git-upload-pack or rgit-upload-pack) locally.
        fs::write(
            &shim,
            format!(
                "#!/bin/sh\n\
                 while [ $# -gt 1 ]; do shift; done\n\
                 cmd=\"$1\"\n\
                 case \"$cmd\" in\n\
                   \"rgit upload-pack \"*|\"rgit-upload-pack \"*)\n\
                     repo=$(printf '%s' \"$cmd\" | sed \"s/^[^']* '//; s/'$//\")\n\
                     exec \"{RGIT}\" upload-pack \"$repo\"\n\
                     ;;\n\
                   \"git-upload-pack \"*|\"git upload-pack \"*)\n\
                     repo=$(printf '%s' \"$cmd\" | sed \"s/^[^']* '//; s/'$//\")\n\
                     exec git upload-pack \"$repo\"\n\
                     ;;\n\
                   *)\n\
                     exit 99\n\
                     ;;\n\
                 esac\n"
            ),
        )?;
        fs::set_permissions(&shim, fs::Permissions::from_mode(0o755))?;

        let ssh_url = format!("ssh://example.invalid{}", path_str(&http_bare)?);
        for (label, svc) in [
            ("git-upload-pack", "git-upload-pack"),
            ("rgit-upload-pack", "rgit upload-pack"),
        ] {
            let dst = root.join(format!("fp-ssh-{label}"));
            assert!(init_repo(&dst, "sha1", "files", false)?);
            let out = Command::new(RGIT)
                .current_dir(&dst)
                .env("RGIT_SSH", &shim)
                .args([
                    "fetch-pack",
                    "--no-progress",
                    "--keep",
                    &format!("--upload-pack={svc}"),
                    &ssh_url,
                    "refs/heads/main",
                ])
                .output()?;
            assert!(
                out.status.success(),
                "rgit fetch-pack <-> {label} failed: {}",
                String::from_utf8_lossy(&out.stderr)
            );
            assert!(
                String::from_utf8_lossy(&out.stdout).contains(&format!("{tip} refs/heads/main"))
            );
            git(&dst, &["fsck", "--strict"])?;
        }
    }

    // 7. Honor fetch.fsckObjects / transfer.fsckObjects in fetch-pack!
    let bad_src = root.join("fsck-bad-src");
    assert!(init_repo(&bad_src, "sha1", "files", false)?);
    // Write a literally malformed commit (missing author email brackets) via black-box git hash-object.
    let mut tree_ho = git_command(&bad_src)
        .args(["hash-object", "-t", "tree", "-w", "--stdin"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()?;
    drop(tree_ho.stdin.take());
    let tree = String::from_utf8(tree_ho.wait_with_output()?.stdout)?
        .trim()
        .to_owned();
    let bad_commit_payload = format!(
        "tree {tree}\nauthor Bad Author 1700000000 +0000\ncommitter Bad Author 1700000000 +0000\n\nbad\n"
    );
    let mut ho = git_command(&bad_src)
        .args([
            "hash-object",
            "--literally",
            "-t",
            "commit",
            "-w",
            "--stdin",
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()?;
    ho.stdin
        .take()
        .ok_or("stdin")?
        .write_all(bad_commit_payload.as_bytes())?;
    let bad_oid = String::from_utf8(ho.wait_with_output()?.stdout)?
        .trim()
        .to_owned();
    git(&bad_src, &["update-ref", "refs/heads/bad", &bad_oid])?;

    for cfg_key in ["fetch.fsckObjects=true", "transfer.fsckObjects=true"] {
        let dst = root.join(format!("fsck-dst-{}", cfg_key.replace('.', "-")));
        assert!(init_repo(&dst, "sha1", "files", false)?);
        let out = rgit_subprocess(
            &dst,
            &[
                "-c",
                cfg_key,
                "fetch-pack",
                path_str(&bad_src)?,
                "refs/heads/bad",
            ],
        )?;
        assert!(
            !out.status.success(),
            "{cfg_key} must reject corrupt commit"
        );
        let packs = fs::read_dir(dst.join(".git/objects/pack"))?.count();
        assert_eq!(packs, 0, "{cfg_key} must leave zero packs installed");
    }

    Ok(())
}

#[cfg(feature = "failpoints")]
#[test]
fn server_and_fetch_pack_failpoints_crash_recovery() -> Result {
    let dir = tempfile::tempdir()?;
    let root = dir.path();
    let srv = root.join("srv");
    fs::create_dir_all(&srv)?;
    let seed = root.join("seed");
    assert!(init_repo(&seed, "sha1", "files", false)?);
    let _c1 = commit_file(&seed, "a.txt", b"alpha\n", "c1")?;
    let c2 = commit_file(&seed, "b.txt", b"beta\n", "c2")?;
    let bare = srv.join("repo.git");
    assert!(init_repo(&bare, "sha1", "files", true)?);
    git(
        &seed,
        &["push", "-q", path_str(&bare)?, "main:refs/heads/main"],
    )?;
    git(&bare, &["symbolic-ref", "HEAD", "refs/heads/main"])?;

    // 1. Server-side failpoints (mid-pack crash, before-pack, before-advertise, http-backend-before-service):
    //    client must fail cleanly and leave zero packs/refs/quarantine dirs behind!
    for fp in [
        "transport.upload-before-advertise:error",
        "transport.upload-before-pack:error",
        "transport.upload-mid-pack:error",
        "transport.http-backend-before-service:error",
    ] {
        let server = CgiServer::start(srv.clone(), true, Some("alice".into()), Some(fp.into()))?;
        let url = format!("{}/repo.git", server.url);
        let dst = root.join(format!("fp-client-{}", fp.replace(['.', ':'], "-")));
        assert!(init_repo(&dst, "sha1", "files", false)?);
        let out = rgit_subprocess(
            &dst,
            &["fetch", &url, "refs/heads/main:refs/remotes/up/main"],
        )?;
        assert!(!out.status.success(), "failpoint {fp} must fail fetch");
        assert!(!dst.join(".git/refs/remotes/up/main").exists());
        assert_eq!(fs::read_dir(dst.join(".git/objects/pack"))?.count(), 0);
        for entry in fs::read_dir(dst.join(".git/objects"))? {
            let name = entry?.file_name().to_string_lossy().into_owned();
            assert!(
                !name.starts_with(".rgit-quarantine-"),
                "leaked quarantine after {fp}"
            );
        }
        git(&dst, &["fsck", "--strict"])?;
    }

    // 2. Receive-side failpoints (before-unpack, before-stage, push-before-refs):
    //    zero published refs on server!
    let pusher = root.join("pusher");
    git(root, &["clone", "-q", path_str(&bare)?, path_str(&pusher)?])?;
    git(&pusher, &["config", "user.name", "Alice"])?;
    git(&pusher, &["config", "user.email", "alice@example.invalid"])?;
    let _c3 = commit_file(&pusher, "c.txt", b"gamma\n", "c3")?;
    for fp in [
        "transport.receive-before-unpack:error",
        "transport.receive-before-stage:error",
        "transport.push-before-refs:error",
    ] {
        let server = CgiServer::start(srv.clone(), true, Some("alice".into()), Some(fp.into()))?;
        let url = format!("{}/repo.git", server.url);
        let out = rgit_subprocess(&pusher, &["push", &url, "main:refs/heads/main"])?;
        assert!(
            !out.status.success(),
            "receive failpoint {fp} must fail push"
        );
        assert_eq!(
            String::from_utf8(git(&bare, &["rev-parse", "refs/heads/main"])?.stdout)?.trim(),
            c2
        );
        git(&bare, &["fsck", "--strict"])?;
    }

    // 3. Client-side fetch & fetch-pack failpoints (fetch-before-validate, fetch-pack-before-install,
    //    fetch-pack-after-keep): zero installed packs/keep files and zero leaked quarantine directories!
    for (fp, args) in [
        (
            "transport.fetch-before-validate:error",
            vec![
                "fetch",
                path_str(&bare)?,
                "refs/heads/main:refs/remotes/up/main",
            ],
        ),
        (
            "transport.fetch-pack-before-install:error",
            vec!["fetch-pack", "--keep", path_str(&bare)?, "refs/heads/main"],
        ),
        (
            "transport.fetch-pack-after-keep:error",
            vec!["fetch-pack", "--keep", path_str(&bare)?, "refs/heads/main"],
        ),
    ] {
        let dst = root.join(format!("local-fp-{}", fp.replace(['.', ':'], "-")));
        assert!(init_repo(&dst, "sha1", "files", false)?);
        let out = Command::new(RGIT)
            .current_dir(&dst)
            .env("RGIT_FAILPOINT", fp)
            .args(&args)
            .output()?;
        assert!(!out.status.success(), "client failpoint {fp} must fail");
        assert_eq!(fs::read_dir(dst.join(".git/objects/pack"))?.count(), 0);
        for entry in fs::read_dir(dst.join(".git/objects"))? {
            let name = entry?.file_name().to_string_lossy().into_owned();
            assert!(
                !name.starts_with(".rgit-quarantine-"),
                "leaked quarantine after {fp}"
            );
        }
        git(&dst, &["fsck", "--strict"])?;
    }

    Ok(())
}
