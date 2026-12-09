//! Black-box Smart HTTP oracle using C Git's CGI backend.
#![allow(clippy::unwrap_used)]

#[allow(dead_code)]
mod support;

use std::{
    fs,
    io::{BufRead, BufReader, Read, Write},
    net::TcpListener,
    path::{Path, PathBuf},
    process::Stdio,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    thread::{self, JoinHandle},
    time::Duration,
};

use rgit_core::{
    Repository,
    transport::{self, Cancellation, Error, Options, PushRef, PushStatus},
};
use support::{Result, fixture, git, git_command, rgit};

#[derive(Default)]
enum Fault {
    #[default]
    None,
    Corrupt,
    Pack(Vec<u8>),
    Cancel(Cancellation),
    BasicAuth(bool),
}

struct Server {
    url: String,
    stop: Arc<AtomicBool>,
    fault: Arc<Mutex<Fault>>,
    thread: Option<JoinHandle<std::result::Result<(), String>>>,
}

impl Server {
    fn new(root: &Path) -> Result<Self> {
        Self::with_tls(root, None)
    }

    fn with_tls(root: &Path, tls: Option<Arc<rustls::ServerConfig>>) -> Result<Self> {
        let listener = TcpListener::bind(("127.0.0.1", 0))?;
        listener.set_nonblocking(true)?;
        let scheme = if tls.is_some() { "https" } else { "http" };
        let url = format!("{scheme}://{}/server.git", listener.local_addr()?);
        let stop = Arc::new(AtomicBool::new(false));
        let fault = Arc::new(Mutex::new(Fault::None));
        let root = root.to_path_buf();
        let thread = {
            let stop = Arc::clone(&stop);
            let fault = Arc::clone(&fault);
            thread::spawn(move || {
                while !stop.load(Ordering::Acquire) {
                    match listener.accept() {
                        Ok((mut socket, _)) => {
                            let result = (|| -> Result {
                                socket.set_nonblocking(false)?;
                                socket.set_read_timeout(Some(Duration::from_secs(10)))?;
                                socket.set_write_timeout(Some(Duration::from_secs(10)))?;
                                if let Some(config) = &tls {
                                    let mut connection =
                                        rustls::ServerConnection::new(Arc::clone(config))?;
                                    if connection.complete_io(&mut socket).is_err() {
                                        // The negative trust test deliberately aborts the TLS handshake.
                                        return Ok(());
                                    }
                                    let mut tls = rustls::StreamOwned::new(connection, socket);
                                    serve(&mut tls, &root, &fault)?;
                                    tls.conn.send_close_notify();
                                    tls.flush()?;
                                    Ok(())
                                } else {
                                    serve(&mut socket, &root, &fault)
                                }
                            })();
                            result.map_err(|error| format!("CGI fixture: {error}"))?;
                        }
                        Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                            thread::sleep(Duration::from_millis(2));
                        }
                        Err(error) => return Err(error.to_string()),
                    }
                }
                Ok(())
            })
        };
        Ok(Self {
            url,
            stop,
            fault,
            thread: Some(thread),
        })
    }

    fn fault(&self, fault: Fault) {
        *self.fault.lock().unwrap() = fault;
    }

    fn finish(mut self) {
        self.stop.store(true, Ordering::Release);
        self.thread.take().unwrap().join().unwrap().unwrap();
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

fn serve(mut socket: impl Read + Write, root: &Path, fault: &Mutex<Fault>) -> Result {
    let mut request = BufReader::new(&mut socket);
    let mut first = String::new();
    request.read_line(&mut first)?;
    let mut words = first.split_whitespace();
    let method = words.next().ok_or("missing method")?;
    let uri = words.next().ok_or("missing URI")?;
    let (path, query) = uri.split_once('?').unwrap_or((uri, ""));
    let mut protocol = String::new();
    let mut content_type = String::new();
    let mut length = 0;
    let mut authorized = false;
    loop {
        let mut line = String::new();
        if request.read_line(&mut line)? == 0 {
            return Err("HTTP request header truncated".into());
        }
        if line == "\r\n" {
            break;
        }
        let Some((name, value)) = line.split_once(':') else {
            return Err("invalid header".into());
        };
        match name.to_ascii_lowercase().as_str() {
            "git-protocol" => protocol = value.trim().to_owned(),
            "authorization" => authorized = value.trim() == "Basic YWxpY2U6c2VjcmV0",
            "content-type" => content_type = value.trim().to_owned(),
            "content-length" => length = value.trim().parse()?,
            _ => {}
        }
    }
    if let Fault::BasicAuth(accept) = *fault.lock().unwrap()
        && (!authorized || !accept)
    {
        socket.write_all(b"HTTP/1.1 401 Unauthorized\r\nWWW-Authenticate: Basic realm=\"fixture\"\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")?;
        return Ok(());
    }
    let mut data = vec![0; length];
    request.read_exact(&mut data)?;
    let mut cgi = git_command(root);
    cgi.arg("http-backend")
        .env("GIT_PROJECT_ROOT", root)
        .env("GIT_HTTP_EXPORT_ALL", "1")
        .env("REQUEST_METHOD", method)
        .env("PATH_INFO", path)
        .env("QUERY_STRING", query)
        .env("CONTENT_TYPE", content_type)
        .env("CONTENT_LENGTH", length.to_string())
        .env("HTTP_GIT_PROTOCOL", protocol)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = cgi.spawn()?;
    child
        .stdin
        .take()
        .ok_or("missing CGI stdin")?
        .write_all(&data)?;
    let response = child.wait_with_output()?;
    assert!(
        response.status.success(),
        "{}",
        String::from_utf8_lossy(&response.stderr)
    );
    let offset = response
        .stdout
        .windows(4)
        .position(|part| part == b"\r\n\r\n")
        .ok_or("missing CGI headers")?;
    let headers = &response.stdout[..offset + 2];
    let mut body = response.stdout[offset + 4..].to_vec();
    let action = if data
        .windows(b"command=fetch".len())
        .any(|s| s == b"command=fetch")
    {
        std::mem::take(&mut *fault.lock().unwrap())
    } else {
        Fault::None
    };
    if let Fault::Pack(pack) = &action {
        body = b"000dpackfile\n".to_vec();
        for chunk in pack.chunks(60_000) {
            write!(&mut body, "{:04x}", chunk.len() + 5)?;
            body.push(1);
            body.extend_from_slice(chunk);
        }
        body.extend_from_slice(b"0000");
    }
    socket.write_all(b"HTTP/1.1 200 OK\r\nConnection: close\r\n")?;
    socket.write_all(headers)?;
    write!(socket, "Content-Length: {}\r\n\r\n", body.len())?;
    match action {
        Fault::None | Fault::Pack(_) | Fault::BasicAuth(_) => socket.write_all(&body)?,
        Fault::Corrupt => {
            let pack = body
                .windows(4)
                .position(|bytes| bytes == b"PACK")
                .ok_or("no pack signature in oracle response")?;
            body[pack + 4] ^= 1;
            socket.write_all(&body)?;
        }
        Fault::Cancel(cancel) => {
            let pack = body
                .windows(4)
                .position(|bytes| bytes == b"PACK")
                .ok_or("no pack signature in oracle response")?;
            socket.write_all(&body[..pack + 8])?;
            cancel.cancel();
        }
    }
    Ok(())
}

type Snapshot = Vec<(PathBuf, Option<Vec<u8>>)>;

fn snapshot(root: &Path, directory: &Path) -> Result<Snapshot> {
    let mut files = Vec::new();
    for entry in fs::read_dir(directory)? {
        let entry = entry?;
        let path = entry.path();
        let relative = path.strip_prefix(root)?.to_path_buf();
        if entry.file_type()?.is_dir() {
            files.push((relative, None));
            files.extend(snapshot(root, &path)?);
        } else {
            files.push((relative, Some(fs::read(&path)?)));
        }
    }
    files.sort();
    Ok(files)
}

fn assert_rgit(path: &Path, args: &[&str]) -> Result {
    let output = rgit(path, args)?;
    assert!(
        output.status.success(),
        "{args:?}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    Ok(())
}

#[test]
fn smart_http_c_git_oracle() -> Result {
    for hash in ["sha1", "sha256"] {
        let source = fixture(hash)?;
        let server_git = source.path().join("server.git");
        git(source.path(), &["clone", "--bare", ".", "server.git"])?;
        git(&server_git, &["config", "http.receivepack", "true"])?;
        let server = Server::new(source.path())?;
        let local = source.path().join("clone");
        let no_helper = std::process::Command::new(env!("CARGO_BIN_EXE_rgit"))
            .arg("-C")
            .arg(source.path())
            .args(["ls-remote", &server.url])
            .env("PATH", source.path().join("missing-path"))
            .output()?;
        assert!(
            no_helper.status.success(),
            "{}",
            String::from_utf8_lossy(&no_helper.stderr)
        );
        assert_rgit(source.path(), &["clone", &server.url, "clone"])?;
        assert_eq!(
            fs::read(local.join("file.txt"))?,
            fs::read(source.path().join("file.txt"))?
        );
        git(&local, &["fsck", "--strict"])?;

        // Install a different annotated tag on the server and create history
        // with related blobs, which C Git may delta-compress.
        let data: Vec<_> = (0..65_536).map(|n| (n % 251) as u8).collect();
        fs::write(source.path().join("data"), &data)?;
        git(source.path(), &["add", "data"])?;
        git(source.path(), &["commit", "-m", "add data"])?;
        let mut changed = data;
        changed[900] ^= 23;
        fs::write(source.path().join("data"), &changed)?;
        git(source.path(), &["commit", "-am", "change data"])?;
        git(
            source.path(),
            &["tag", "-f", "-a", "v1", "-m", "different tag"],
        )?;
        git(
            source.path(),
            &["push", "server.git", "main", "+refs/tags/v1"],
        )?;

        let options = Options::default();
        let local_repo = Repository::discover(&local)?;
        let git_dir = local_repo.git_dir();
        let repo = transport::TransportRepository::discover(&local)?;
        let before = snapshot(git_dir, git_dir)?;
        server.fault(Fault::Corrupt);
        assert!(matches!(
            transport::fetch(&repo, b"origin", &options),
            Err(Error::Store(_))
        ));
        assert_eq!(snapshot(git_dir, git_dir)?, before);
        let locked_ref = local.join(".git/refs/remotes/origin/main.lock");
        fs::write(&locked_ref, b"foreign lock")?;
        assert!(transport::fetch(&repo, b"origin", &options).is_err());
        assert_eq!(fs::read(&locked_ref)?, b"foreign lock");
        fs::remove_file(&locked_ref)?;
        assert_eq!(snapshot(git_dir, git_dir)?, before);
        let cancelled = Options::default();
        server.fault(Fault::Cancel(cancelled.cancellation.clone()));
        assert!(matches!(
            transport::fetch(&repo, b"origin", &cancelled),
            Err(Error::Cancelled)
        ));
        assert_eq!(snapshot(git_dir, git_dir)?, before);

        // Build packs independently of the service. A valid pack checksum is
        // insufficient if a requested ref or an object link is missing.
        let mut pack_command = git_command(&server_git);
        pack_command
            .args(["pack-objects", "--stdout"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped());
        let mut missing = pack_command.spawn()?;
        let only_tip = support::git(&server_git, &["rev-parse", "main"])?.stdout;
        missing
            .stdin
            .take()
            .ok_or("pack-objects input")?
            .write_all(&only_tip)?;
        let incomplete = missing.wait_with_output()?;
        assert!(incomplete.status.success());
        server.fault(Fault::Pack(incomplete.stdout));
        assert!(matches!(
            transport::fetch(&repo, b"origin", &options),
            Err(Error::Protocol(_))
        ));
        assert_eq!(snapshot(git_dir, git_dir)?, before);

        // Without --delta-base-offset, an independently generated pack uses
        // REF_DELTA for its delta records. Check C Git actually emitted one.
        let ref_pack = git(
            &server_git,
            &["pack-objects", "--stdout", "--all", "--no-reuse-delta"],
        )?
        .stdout;
        let validation = tempfile::tempdir()?;
        git(
            validation.path(),
            &["init", "--bare", "--object-format", hash],
        )?;
        let mut index_pack = git_command(validation.path());
        index_pack
            .args(["index-pack", "--stdin"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped());
        let mut validator = index_pack.spawn()?;
        validator
            .stdin
            .take()
            .ok_or("index-pack input")?
            .write_all(&ref_pack)?;
        let indexed = validator.wait_with_output()?;
        assert!(indexed.status.success());
        let pack_id = std::str::from_utf8(&indexed.stdout)?
            .split_whitespace()
            .last()
            .ok_or("pack hash")?;
        let idx_name = format!("objects/pack/pack-{pack_id}.idx");
        let pack_entries = git(validation.path(), &["verify-pack", "-v", &idx_name])?.stdout;
        assert!(
            String::from_utf8_lossy(&pack_entries)
                .lines()
                .any(|line| line.split_whitespace().count() == 7)
        );
        server.fault(Fault::Pack(ref_pack));
        let fetched = transport::fetch(&repo, b"origin", &options)?;
        assert_eq!(fetched.updated, [b"refs/remotes/origin/main".to_vec()]);
        assert_eq!(fetched.tags.len(), 1);
        assert_ne!(fetched.tags[0].local, fetched.tags[0].remote);
        assert_eq!(
            git(&local, &["rev-parse", "origin/main"])?.stdout,
            git(&server_git, &["rev-parse", "main"])?.stdout,
        );
        git(&local, &["fsck", "--strict"])?;
        let refused = transport::push(
            &repo,
            b"origin",
            &[PushRef {
                source: b"main",
                destination: b"refs/heads/main",
            }],
            &options,
        )?;
        assert_eq!(
            refused.refs[b"refs/heads/main".as_slice()],
            PushStatus::Rejected(b"non-fast-forward".to_vec())
        );
        git(&local, &["merge", "--ff-only", "origin/main"])?;
        fs::write(local.join("new-file"), b"test push")?;
        git(&local, &["add", "new-file"])?;
        git(&local, &["commit", "-m", "new commit"])?;

        let hook = server_git.join("hooks/update");
        fs::write(&hook, b"#!/bin/sh\ntest \"$1\" != refs/heads/reject\n")?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&hook, fs::Permissions::from_mode(0o755))?;
        }
        let pushed = transport::push(
            &repo,
            b"origin",
            &[
                PushRef {
                    source: b"main",
                    destination: b"refs/heads/main",
                },
                PushRef {
                    source: b"main",
                    destination: b"refs/heads/reject",
                },
            ],
            &options,
        )?;
        assert_eq!(
            pushed.refs[b"refs/heads/main".as_slice()],
            PushStatus::Accepted
        );
        assert!(matches!(
            pushed.refs[b"refs/heads/reject".as_slice()],
            PushStatus::Rejected(_)
        ));
        assert!(pushed.tracking_error.is_none());
        assert_eq!(pushed.tags.len(), 1);
        assert!(!local.join(".git/refs/remotes/origin/reject").exists());
        assert_eq!(
            git(&local, &["rev-parse", "origin/main"])?.stdout,
            git(&server_git, &["rev-parse", "main"])?.stdout,
        );
        git(&server_git, &["fsck", "--strict"])?;
        server.finish();
    }
    Ok(())
}

#[test]
fn execution_capabilities_refuse_before_dial_or_write() -> Result {
    for (section, key, value) in [
        ("core", "fsmonitor", "true"),
        ("filter.lfs", "process", "git-lfs filter-process"),
        ("filter.arbitrary", "clean", "arbitrary-filter"),
        ("filter.arbitrary", "smudge", "arbitrary-filter"),
        ("gpg", "program", "arbitrary-signer"),
    ] {
        let fixture = fixture("sha1")?;
        let path = fixture.path();
        git(path, &["config", &format!("{section}.{key}"), value])?;
        let socket = TcpListener::bind(("127.0.0.1", 0))?;
        socket.set_nonblocking(true)?;
        let url = format!("http://{}/remote.git", socket.local_addr()?);
        let before = snapshot(path, &path.join(".git"))?;
        let result = rgit(path, &["fetch", &url])?;
        assert_eq!(result.status.code(), Some(128));
        assert!(
            String::from_utf8_lossy(&result.stderr).contains("capability refused"),
            "{section}.{key}: {:?}",
            result
        );
        assert_eq!(
            socket.accept().unwrap_err().kind(),
            std::io::ErrorKind::WouldBlock
        );
        assert_eq!(snapshot(path, &path.join(".git"))?, before);
    }
    // A repository with a gitfile needs a protected ownership allowance.
    // Its local credential helper must be refused before contacting a peer.
    let separate = tempfile::tempdir()?;
    let path = separate.path();
    let metadata = path.join("metadata");
    git(
        path,
        &[
            "init",
            "--separate-git-dir",
            metadata.to_str().ok_or("metadata path")?,
        ],
    )?;
    git(path, &["config", "credential.helper", "!arbitrary-helper"])?;
    git(path, &["config", "safe.directory", "*"])?;
    let socket = TcpListener::bind(("127.0.0.1", 0))?;
    socket.set_nonblocking(true)?;
    let url = format!("http://{}/remote.git", socket.local_addr()?);
    let rejected = rgit(path, &["-c", "safe.directory=", "fetch", &url])?;
    assert_eq!(rejected.status.code(), Some(128));
    assert!(
        String::from_utf8_lossy(&rejected.stderr).contains("UntrustedRepository"),
        "{rejected:?}"
    );
    assert_eq!(
        socket.accept().unwrap_err().kind(),
        std::io::ErrorKind::WouldBlock
    );

    let fixture = fixture("sha1")?;
    let path = fixture.path();
    for remote in [
        "ext::printf marker",
        "fd::9",
        "arbitrary::somewhere",
        "file:///tmp/repo",
    ] {
        let output = rgit(path, &["clone", remote, "untouched"])?;
        assert_eq!(output.status.code(), Some(128));
        assert!(!path.join("untouched").exists());
    }
    git(path, &["config", "url.ext::denied.insteadOf", "alias/"])?;
    git(path, &["config", "url.fd::denied.pushInsteadOf", "alias/"])?;
    for args in [
        vec!["fetch", "alias/repo"],
        vec!["push", "alias/repo", "main:refs/heads/main"],
    ] {
        let output = rgit(path, &args)?;
        assert_eq!(output.status.code(), Some(128));
        assert!(String::from_utf8_lossy(&output.stderr).contains("RemoteHelper"));
    }
    Ok(())
}

#[test]
fn smart_https_requires_trusted_certificate_and_matching_hostname() -> Result {
    use rustls::pki_types::{CertificateDer, PrivatePkcs8KeyDer};
    const TEST_CA: &[u8] = include_bytes!("transport_fixtures/test-ca.der");
    const TEST_LEAF: &[u8] = include_bytes!("transport_fixtures/test-loopback.der");
    // Public fixture key for the loopback-only test service.
    const TEST_KEY: &[u8] = include_bytes!("transport_fixtures/test-loopback.pkcs8");
    #[expect(deprecated, reason = "the fixture uses the client's ring provider")]
    let provider = rustls::crypto::ring::default_provider();
    let config = rustls::ServerConfig::builder_with_provider(Arc::new(provider))
        .with_safe_default_protocol_versions()?
        .with_no_client_auth()
        .with_single_cert(
            vec![CertificateDer::from(TEST_LEAF)],
            PrivatePkcs8KeyDer::from(TEST_KEY).into(),
        )?;
    let config = Arc::new(config);
    for hash in ["sha1", "sha256"] {
        let source = fixture(hash)?;
        git(source.path(), &["clone", "--bare", ".", "server.git"])?;
        let server = Server::with_tls(source.path(), Some(Arc::clone(&config)))?;
        let target = source.path().join("https-clone");
        assert!(matches!(
            transport::clone(
                server.url.as_bytes(),
                &target,
                false,
                true,
                &Options::default()
            ),
            Err(Error::Http(_))
        ));
        assert!(!target.exists());

        let verified = Options {
            https_roots: vec![TEST_CA.to_vec()],
            ..Options::default()
        };
        let wrong_name = server.url.replace("127.0.0.1", "localhost");
        assert!(matches!(
            transport::ls_remote(None, wrong_name.as_bytes(), &verified),
            Err(Error::Http(_))
        ));
        transport::clone(server.url.as_bytes(), &target, false, true, &verified)?;
        git(&target, &["fsck", "--strict"])?;
        git(
            source.path(),
            &["commit", "--allow-empty", "-m", "outbound"],
        )?;
        git(source.path(), &["push", "server.git", "main"])?;
        let repo = transport::TransportRepository::discover(&target)?;
        assert_eq!(
            transport::fetch(&repo, b"origin", &verified)?.updated.len(),
            1
        );

        git(
            &source.path().join("server.git"),
            &["config", "http.receivepack", "true"],
        )?;
        git(&target, &["merge", "--ff-only", "origin/main"])?;
        git(&target, &["commit", "--allow-empty", "-m", "back over TLS"])?;
        let pushed = transport::push(
            &repo,
            b"origin",
            &[PushRef {
                source: b"main",
                destination: b"refs/heads/main",
            }],
            &verified,
        )?;
        assert_eq!(
            pushed.refs[b"refs/heads/main".as_slice()],
            PushStatus::Accepted
        );
        server.finish();
    }
    Ok(())
}

#[test]
fn redirect_to_denied_scheme_is_refused_before_clone_creates_destination() -> Result {
    let source = tempfile::tempdir()?;
    let listener = TcpListener::bind(("127.0.0.1", 0))?;
    let url = format!("http://{}/server.git", listener.local_addr()?);
    let responder = thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        let mut request = BufReader::new(&mut stream);
        loop {
            let mut header = String::new();
            assert_ne!(request.read_line(&mut header).unwrap(), 0);
            if header == "\r\n" {
                break;
            }
        }
        stream.write_all(b"HTTP/1.1 302 Found\r\nLocation: ext::denied\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").unwrap();
    });
    let target = source.path().join("untouched");
    let result = transport::clone(url.as_bytes(), &target, false, true, &Options::default());
    responder.join().unwrap();
    assert!(matches!(result, Err(Error::Refused(_))));
    assert!(!target.exists());
    Ok(())
}

#[test]
fn smart_http_reftable_publication_interoperates_with_c_git() -> Result {
    let source = fixture("sha256")?;
    git(source.path(), &["clone", "--bare", ".", "server.git"])?;
    let endpoint = source.path().join("server.git");
    git(&endpoint, &["config", "http.receivepack", "true"])?;
    let target = source.path().join("reftable");
    let init = git_command(source.path())
        .args([
            "init",
            "--ref-format=reftable",
            "--object-format=sha256",
            "-b",
            "main",
            "reftable",
        ])
        .output()?;
    if !init.status.success() {
        let err = String::from_utf8_lossy(&init.stderr);
        if err.contains("unknown option") {
            if std::env::var_os("CI").is_some() {
                return Err("CI Git must support constructing a reftable fixture".into());
            }
            eprintln!("skipped reftable fixture: {err}");
            return Ok(());
        }
        return Err(format!("C Git init: {err}").into());
    }
    let server = Server::new(source.path())?;
    git(&target, &["remote", "add", "origin", &server.url])?;
    assert_rgit(&target, &["fetch"])?;
    assert_eq!(
        git(&target, &["rev-parse", "origin/main"])?.stdout,
        git(&endpoint, &["rev-parse", "main"])?.stdout,
    );
    git(&target, &["fsck", "--strict"])?;
    git(&target, &["reset", "--hard", "origin/main"])?;
    git(
        &target,
        &[
            "commit",
            "--allow-empty",
            "-m",
            "updated from a reftable repo",
        ],
    )?;
    assert_rgit(&target, &["push", "origin", "main:refs/heads/main"])?;
    assert_eq!(
        git(&target, &["rev-parse", "origin/main"])?.stdout,
        git(&endpoint, &["rev-parse", "main"])?.stdout,
    );
    server.finish();
    Ok(())
}

#[cfg(debug_assertions)]
#[test]
fn fetch_handled_failpoints_leave_the_original_repository() -> Result {
    use std::process::Command;

    let source = fixture("sha1")?;
    git(source.path(), &["clone", "--bare", ".", "server.git"])?;
    let server = Server::new(source.path())?;
    let local = source.path().join("fetch");
    assert_rgit(source.path(), &["clone", &server.url, "fetch"])?;
    git(
        source.path(),
        &["commit", "--allow-empty", "-m", "published by the fixture"],
    )?;
    git(source.path(), &["push", "server.git", "main"])?;

    let git_dir = local.join(".git");
    let before = snapshot(&git_dir, &git_dir)?;
    for point in [
        "transport.pack-validated",
        "transport.refs-locked",
        "transport.pack-before-index",
    ] {
        let output = Command::new(env!("CARGO_BIN_EXE_rgit"))
            .arg("-C")
            .arg(&local)
            .arg("fetch")
            .env("RGIT_FAILPOINT", format!("{point}:error"))
            .output()?;
        assert_eq!(output.status.code(), Some(128));
        assert!(String::from_utf8_lossy(&output.stderr).contains(point));
        assert_eq!(snapshot(&git_dir, &git_dir)?, before, "{point}");
        git(&local, &["fsck", "--strict"])?;
    }
    assert_rgit(&local, &["fetch"])?;
    git(&local, &["fsck", "--strict"])?;
    server.finish();
    Ok(())
}

#[cfg(target_os = "macos")]
#[test]
fn native_apfs_live_and_final_unmap_connected_workflows() -> Result {
    use std::process::Command;

    fn mapping(root: &Path, phase: &str, command: &[&str]) -> Result<bool> {
        let helper = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests/lifecycle_support/apfs_write_gate.py");
        let output = Command::new("python3")
            .arg("-I")
            .arg(helper)
            .arg(root)
            .arg(phase)
            .args(["::command::", env!("CARGO_BIN_EXE_rgit"), "-C"])
            .arg(root)
            .args(command)
            .output()?;
        let text = String::from_utf8(output.stdout)?;
        if text.contains("STATUS SKIP") {
            eprintln!("{text}");
            return Ok(false);
        }
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(text.contains("STATUS PASS"), "{text}");
        assert!(text.contains("RESULT 0 "), "{text}");
        let stat = text
            .lines()
            .find(|line| line.starts_with("STAT "))
            .ok_or("missing native stat evidence")?;
        let fields: Vec<_> = stat.split_whitespace().collect();
        let preserved = fields[2] == fields[3] && fields[5] == fields[6];
        eprintln!(
            "APFS {phase} {} preserved stat={preserved} ({stat})",
            command[0]
        );
        Ok(true)
    }

    for phase in ["live", "final-unmap"] {
        let source = fixture("sha1")?;
        let committed = vec![b'A'; 8192];
        let dirty = vec![b'@'; 8192];
        let mapped = source.path().join("mapped");
        fs::write(&mapped, &committed)?;
        fs::File::options()
            .write(true)
            .open(&mapped)?
            .set_modified(std::time::UNIX_EPOCH + Duration::from_secs(1_600_000_000))?;
        git(source.path(), &["add", "mapped"])?;
        git(source.path(), &["commit", "-m", "mapped baseline"])?;
        git(source.path(), &["clone", "--bare", ".", "server.git"])?;
        let remote = source.path().join("server.git");
        git(&remote, &["config", "http.receivepack", "true"])?;
        let server = Server::new(source.path())?;
        if !mapping(source.path(), phase, &["clone", &server.url, "local"])? {
            continue;
        }
        let local = source.path().join("local");
        assert_eq!(fs::read(local.join("mapped"))?, committed);
        git(
            source.path(),
            &["commit", "--allow-empty", "-m", "remote tip"],
        )?;
        git(source.path(), &["push", "server.git", "main"])?;
        let index = fs::read(local.join(".git/index"))?;
        let original = git(&local, &["rev-parse", "HEAD"])?.stdout;
        assert!(mapping(&local, phase, &["fetch"])?);
        assert_eq!(fs::read(local.join("mapped"))?, dirty);
        assert_eq!(fs::read(local.join(".git/index"))?, index);
        assert_eq!(git(&local, &["rev-parse", "HEAD"])?.stdout, original);
        assert_eq!(
            git(&local, &["rev-parse", "origin/main"])?.stdout,
            git(&remote, &["rev-parse", "main"])?.stdout
        );

        fs::write(local.join("mapped"), &committed)?;
        git(&local, &["merge", "--ff-only", "origin/main"])?;
        git(&local, &["commit", "--allow-empty", "-m", "local tip"])?;
        let index = fs::read(local.join(".git/index"))?;
        assert!(mapping(
            &local,
            phase,
            &["push", "origin", "main:refs/heads/main"]
        )?);
        assert_eq!(fs::read(local.join("mapped"))?, dirty);
        assert_eq!(fs::read(local.join(".git/index"))?, index);
        assert_eq!(git(&remote, &["show", "main:mapped"])?.stdout, committed);
        git(&local, &["fsck", "--strict"])?;
        git(&remote, &["fsck", "--strict"])?;
        server.finish();
    }
    Ok(())
}

#[cfg(debug_assertions)]
#[test]
fn fetch_cas_and_crash_visibility_have_independent_git_observers() -> Result {
    use std::{process::Command, time::Instant};

    let source = fixture("sha1")?;
    git(source.path(), &["clone", "--bare", ".", "server.git"])?;
    let server = Server::new(source.path())?;
    let root = source.path();
    let local = root.join("fetch");
    assert_rgit(root, &["clone", &server.url, "fetch"])?;
    assert_eq!(
        git(&local, &["symbolic-ref", "refs/remotes/origin/HEAD"])?.stdout,
        b"refs/remotes/origin/main\n"
    );
    let competing_tip = git(
        &local,
        &[
            "commit-tree",
            "HEAD^{tree}",
            "-p",
            "HEAD",
            "-m",
            "competing tip",
        ],
    )?
    .stdout;
    let competing_id = std::str::from_utf8(&competing_tip)?.trim();
    git(root, &["commit", "--allow-empty", "-m", "new tip"])?;
    git(root, &["push", "server.git", "main"])?;

    let git_dir = local.join(".git");
    let ready = root.join("fetch-ready");
    let release = root.join("fetch-release");
    let mut fetch = Command::new(env!("CARGO_BIN_EXE_rgit"));
    fetch.current_dir(root).arg("-C").arg(&local).arg("fetch");
    let mut paused = fetch
        .env("RGIT_FAILPOINT", "transport.pack-validated:pause")
        .env("RGIT_FAILPOINT_READY", &ready)
        .env("RGIT_FAILPOINT_RELEASE", &release)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    let end = Instant::now() + Duration::from_secs(15);
    while !ready.exists() {
        if Instant::now() >= end || paused.try_wait()?.is_some() {
            let _ = paused.kill();
            let output = paused.wait_with_output()?;
            return Err(format!(
                "fetch did not reach CAS gate: {}",
                String::from_utf8_lossy(&output.stderr)
            )
            .into());
        }
        thread::sleep(Duration::from_millis(10));
    }
    let competing = (|| -> Result<_> {
        // Change the CAS value while keeping origin/HEAD resolvable to C Git.
        git(
            &local,
            &["update-ref", "refs/remotes/origin/main", competing_id],
        )?;
        let mut expected = snapshot(&git_dir, &git_dir)?;
        expected.retain(|(path, _)| {
            !path.starts_with("objects")
                || !path.components().any(|part| {
                    part.as_os_str()
                        .to_string_lossy()
                        .starts_with(".rgit-quarantine-")
                })
        });
        Ok(expected)
    })();
    fs::write(&release, b"release")?;
    let refused = paused.wait_with_output()?;
    assert_eq!(refused.status.code(), Some(128));
    assert!(String::from_utf8_lossy(&refused.stderr).contains("changed"));
    let before_crash = competing?;
    assert_eq!(snapshot(&git_dir, &git_dir)?, before_crash);
    git(&local, &["fsck", "--strict"])?;

    let crashed = fetch
        .env("RGIT_FAILPOINT", "transport.pack-before-index")
        .output()?;
    assert!(!crashed.status.success());
    let all = snapshot(&git_dir, &git_dir)?;
    let added: Vec<_> = all
        .iter()
        .filter(|entry| !before_crash.contains(entry))
        .collect();
    assert!(
        added
            .iter()
            .any(|(path, _)| path.starts_with("objects/pack")
                && path.extension().is_some_and(|ext| ext == "pack"))
    );
    assert!(
        !added
            .iter()
            .any(|(path, _)| path.starts_with("objects/pack")
                && path.extension().is_some_and(|ext| ext == "idx"))
    );
    for revision in ["origin/main", "origin/HEAD"] {
        assert_eq!(git(&local, &["rev-parse", revision])?.stdout, competing_tip);
    }
    // A new process can still read the old repository and sees no new commit
    // until the index is published.
    let tip = std::str::from_utf8(&git(root, &["rev-parse", "main"])?.stdout)?
        .trim()
        .to_owned();
    assert!(
        !git_command(&local)
            .args(["cat-file", "-e", &tip])
            .output()?
            .status
            .success()
    );
    git(&local, &["fsck", "--strict"])?;

    // This fixture owns the terminated process and can identify its files.
    for (path, _) in added.into_iter().rev() {
        let path = git_dir.join(path);
        if path.is_dir() {
            fs::remove_dir(&path)?;
        } else {
            fs::remove_file(&path)?;
        }
    }
    assert_eq!(snapshot(&git_dir, &git_dir)?, before_crash);
    assert_rgit(&local, &["fetch"])?;
    for revision in ["origin/main", "origin/HEAD"] {
        assert_eq!(
            git(&local, &["rev-parse", revision])?.stdout,
            format!("{tip}\n").as_bytes()
        );
    }
    git(&local, &["fsck", "--strict"])?;
    server.finish();
    Ok(())
}

#[test]
fn pull_explicit_policies_use_quarantined_smart_http_fetch() -> Result {
    for hash in ["sha1", "sha256"] {
        let source = fixture(hash)?;
        git(source.path(), &["clone", "--bare", ".", "server.git"])?;
        let server = Server::new(source.path())?;
        for backend in ["files", "reftable"] {
            let local = tempfile::tempdir()?;
            let actual = local.path().join("actual");
            let oracle = local.path().join("oracle");
            let mut init = git_command(local.path());
            init.args([
                "init",
                "-b",
                "main",
                &format!("--object-format={hash}"),
                &format!("--ref-format={backend}"),
                "actual",
            ]);
            let output = init.output()?;
            if !output.status.success() {
                if std::env::var_os("CI").is_none()
                    && String::from_utf8_lossy(&output.stderr).contains("unknown option")
                {
                    eprintln!("SKIP {hash}/{backend} pull fixture: Git lacks --ref-format");
                    continue;
                }
                return Err(format!("C Git init: {output:?}").into());
            }
            for root in [&actual, &oracle] {
                if root == &oracle {
                    git(
                        local.path(),
                        &[
                            "init",
                            "-b",
                            "main",
                            &format!("--object-format={hash}"),
                            "oracle",
                        ],
                    )?;
                }
                git(root, &["config", "user.name", "Test"])?;
                git(root, &["config", "user.email", "test@example.invalid"])?;
                git(root, &["remote", "add", "origin", &server.url])?;
                git(root, &["fetch", "origin"])?;
                git(root, &["reset", "--hard", "origin/main"])?;
            }
            fs::write(source.path().join("incoming"), backend.as_bytes())?;
            git(source.path(), &["add", "incoming"])?;
            git(
                source.path(),
                &["commit", "-m", &format!("remote {backend}")],
            )?;
            git(source.path(), &["push", "server.git", "main"])?;

            server.fault(Fault::Corrupt);
            assert!(
                !rgit(&actual, &["pull", "--ff-only", "origin", "main"])?
                    .status
                    .success()
            );
            assert_eq!(
                git(&actual, &["rev-parse", "HEAD"])?.stdout,
                git(&oracle, &["rev-parse", "HEAD"])?.stdout
            );
            assert_eq!(
                git(&actual, &["rev-parse", "origin/main"])?.stdout,
                git(&oracle, &["rev-parse", "origin/main"])?.stdout
            );
            server.fault(Fault::None);
            assert_rgit(&actual, &["pull", "--ff-only", "origin", "main"])?;
            git(&oracle, &["pull", "--ff-only", "origin", "main"])?;
            assert_eq!(
                git(&actual, &["rev-parse", "HEAD"])?.stdout,
                git(&oracle, &["rev-parse", "HEAD"])?.stdout
            );

            for (path, policy) in [("merge-local", "--no-rebase"), ("rebase-local", "--rebase")] {
                for worktree in [&actual, &oracle] {
                    fs::write(worktree.join(path), b"local\n")?;
                    git(worktree, &["add", path])?;
                    git(worktree, &["commit", "-m", "local change"])?;
                }
                fs::write(source.path().join("incoming"), path.as_bytes())?;
                git(source.path(), &["commit", "-am", path])?;
                git(source.path(), &["push", "server.git", "main"])?;

                let old = git(&actual, &["rev-parse", "HEAD"])?.stdout;
                assert!(
                    !rgit(&actual, &["pull", "--ff-only", "origin", "main"])?
                        .status
                        .success()
                );
                assert_eq!(git(&actual, &["rev-parse", "HEAD"])?.stdout, old);
                assert_rgit(&actual, &["pull", policy, "origin", "main"])?;
                git(&oracle, &["pull", policy, "origin", "main"])?;
                assert_eq!(
                    git(&actual, &["rev-parse", "HEAD^{tree}"])?.stdout,
                    git(&oracle, &["rev-parse", "HEAD^{tree}"])?.stdout
                );
                git(&actual, &["fsck", "--strict"])?;
                // Exercise a first-parent line for the rebase policy.
                for worktree in [&actual, &oracle] {
                    git(worktree, &["reset", "--hard", "origin/main"])?;
                }
            }
        }
        server.finish();
    }
    Ok(())
}

#[test]
fn smart_http_shallow_fetch_interoperates_with_c_git() -> Result {
    for hash in ["sha1", "sha256"] {
        let source = fixture(hash)?;
        for revision in ["second", "third", "fourth"] {
            git(source.path(), &["commit", "--allow-empty", "-m", revision])?;
        }
        git(source.path(), &["clone", "--bare", ".", "server.git"])?;
        let receiver = source.path().join("server.git");
        git(&receiver, &["config", "http.receivepack", "true"])?;
        let server = Server::new(source.path())?;
        assert_rgit(
            source.path(),
            &["clone", "--depth=1", &server.url, "shallow"],
        )?;
        let local = source.path().join("shallow");
        assert_eq!(
            git(&local, &["rev-list", "--count", "HEAD"])?.stdout,
            b"1\n"
        );
        assert_rgit(&local, &["fetch", "--depth=2"])?;
        assert_eq!(
            git(&local, &["rev-list", "--count", "HEAD"])?.stdout,
            b"2\n"
        );
        git(&local, &["fsck", "--strict"])?;
        assert_rgit(&local, &["push", "origin", "main:temporary"])?;
        assert_eq!(
            git(&receiver, &["rev-parse", "temporary"])?.stdout,
            git(&local, &["rev-parse", "HEAD"])?.stdout
        );
        assert_rgit(&local, &["push", "--delete", "origin", "temporary"])?;
        assert_rgit(&local, &["fetch", "--unshallow"])?;
        assert_eq!(
            git(&local, &["rev-list", "--count", "HEAD"])?.stdout,
            b"4\n"
        );
        assert_eq!(
            git(&local, &["rev-parse", "--is-shallow-repository"])?.stdout,
            b"false\n"
        );
        git(&local, &["fsck", "--strict"])?;
        server.finish();
    }
    Ok(())
}

#[cfg(unix)]
#[test]
fn smart_http_credentials_query_store_and_erase_through_the_cli() -> Result {
    use std::{os::unix::fs::PermissionsExt, process::Command};
    let source = fixture("sha1")?;
    let root = source.path();
    git(root, &["clone", "--bare", ".", "server.git"])?;
    let server = Server::new(root)?;
    let runner = root.join("helper");
    fs::write(&runner, b"#!/bin/sh\nprintf '%s\\n' \"$1\" >> requests\ncat >> requests\nif [ \"$1\" = get ]; then printf 'password=secret\\n\\n'; fi\n")?;
    fs::set_permissions(&runner, fs::Permissions::from_mode(0o755))?;
    let forbidden = root.join("forbidden");
    fs::write(&forbidden, b"#!/bin/sh\ntouch forbidden-ran\nexit 1\n")?;
    fs::set_permissions(&forbidden, fs::Permissions::from_mode(0o755))?;
    let settings = format!(
        "[credential]\nhelper = {}\n[credential \"{}\"]\nhelper =\nhelper = {}\nuseHttpPath = true\nusername = alice\n",
        forbidden.display(),
        server.url,
        runner.display()
    );
    let global = root.join("credential-config");
    fs::write(&global, settings)?;
    let run = || {
        Command::new(env!("CARGO_BIN_EXE_rgit"))
            .args(["-C"])
            .arg(root)
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", &global)
            .env_remove("GIT_CONFIG_COUNT")
            .env_remove("GIT_CONFIG_PARAMETERS")
            .args(["ls-remote", &server.url])
            .output()
    };
    server.fault(Fault::BasicAuth(true));
    let good = run()?;
    assert!(
        good.status.success(),
        "{}",
        String::from_utf8_lossy(&good.stderr)
    );
    let host = server
        .url
        .trim_start_matches("http://")
        .trim_end_matches("/server.git");
    let context = format!("protocol=http\nhost={host}\npath=server.git\nusername=alice\n");
    assert_eq!(
        fs::read_to_string(root.join("requests"))?,
        format!("get\n{context}\nstore\n{context}password=secret\n\n")
    );
    assert!(!root.join("forbidden-ran").exists());

    server.fault(Fault::BasicAuth(false));
    fs::remove_file(root.join("requests"))?;
    let rejected = run()?;
    assert!(!rejected.status.success());
    assert_eq!(
        fs::read_to_string(root.join("requests"))?,
        format!("get\n{context}\nerase\n{context}password=secret\n\n")
    );
    server.finish();
    Ok(())
}
