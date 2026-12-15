//! Black-box Smart HTTP oracle using C Git's CGI backend.
#![allow(clippy::unwrap_used)]

#[allow(unused_imports)]
use crate::support;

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
    #[cfg_attr(
        not(unix),
        expect(dead_code, reason = "only the Unix helper test sets this fault")
    )]
    BasicAuth(bool),
    DropProtocol,
    NegotiationReady,
}

struct BundleFixture {
    url: String,
    contents: Vec<u8>,
    requests: Vec<String>,
    fetches: Vec<Vec<u8>>,
    pack_bytes: Vec<usize>,
    ignore_ranges: bool,
    rotate: bool,
}

pub(super) struct Server {
    pub(super) url: String,
    stop: Arc<AtomicBool>,
    fault: Arc<Mutex<Fault>>,
    bundles: Arc<Mutex<Option<BundleFixture>>>,
    thread: Option<JoinHandle<std::result::Result<(), String>>>,
}

impl Server {
    fn new(root: &Path) -> Result<Self> {
        Self::start(root, None, false)
    }

    fn with_tls(root: &Path, tls: Option<Arc<rustls::ServerConfig>>) -> Result<Self> {
        Self::start(root, tls, false)
    }

    pub(super) fn start(
        root: &Path,
        tls: Option<Arc<rustls::ServerConfig>>,
        native: bool,
    ) -> Result<Self> {
        let listener = TcpListener::bind(("127.0.0.1", 0))?;
        listener.set_nonblocking(true)?;
        let scheme = if tls.is_some() { "https" } else { "http" };
        let url = format!("{scheme}://{}/server.git", listener.local_addr()?);
        let stop = Arc::new(AtomicBool::new(false));
        let fault = Arc::new(Mutex::new(Fault::None));
        let bundles = Arc::new(Mutex::new(None));
        let root = root.to_path_buf();
        let thread = {
            let stop = Arc::clone(&stop);
            let fault = Arc::clone(&fault);
            let bundles = Arc::clone(&bundles);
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
                                    serve(&mut tls, &root, &fault, &bundles, native)?;
                                    tls.conn.send_close_notify();
                                    tls.flush()?;
                                    Ok(())
                                } else {
                                    serve(&mut socket, &root, &fault, &bundles, native)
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
            bundles,
            thread: Some(thread),
        })
    }

    fn fault(&self, fault: Fault) {
        *self.fault.lock().unwrap() = fault;
    }

    pub(super) fn finish(mut self) {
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

fn serve(
    mut socket: impl Read + Write,
    root: &Path,
    fault: &Mutex<Fault>,
    bundles: &Mutex<Option<BundleFixture>>,
    native: bool,
) -> Result {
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
    let mut range = String::new();
    let mut if_range = String::new();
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
            "range" => range = value.trim().to_owned(),
            "if-range" => if_range = value.trim().to_owned(),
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
    let mut bundle = bundles.lock().unwrap();
    let bundle = bundle.as_mut();
    if let Some(bundle) = bundle.as_ref()
        && data
            .windows(b"command=bundle-uri".len())
            .any(|word| word == b"command=bundle-uri")
    {
        let mut packet = Vec::new();
        for row in [
            "bundle.version=1".to_owned(),
            "bundle.mode=all".to_owned(),
            "bundle.heuristic=creationToken".to_owned(),
            "bundle.seed.creationToken=1".to_owned(),
            format!("bundle.seed.uri={}", bundle.url),
        ] {
            writeln!(&mut packet, "{:04x}{row}", row.len() + 5)?;
        }
        packet.extend_from_slice(b"0000");
        write!(
            socket,
            "HTTP/1.1 200 OK\r\nConnection: close\r\nContent-Type: application/x-git-upload-pack-result\r\nContent-Length: {}\r\n\r\n",
            packet.len()
        )?;
        socket.write_all(&packet)?;
        return Ok(());
    }
    if path == "/source.bundle" {
        let bundle = bundle.ok_or("bundle fixture missing")?;
        bundle.requests.push(format!("{method} {range}"));
        let len = bundle.contents.len();
        if method == "HEAD" {
            write!(
                socket,
                "HTTP/1.1 200 OK\r\nConnection: close\r\nAccept-Ranges: bytes\r\nETag: \"seed\"\r\nContent-Length: {len}\r\n\r\n"
            )?;
            return Ok(());
        }
        if !bundle.ignore_ranges
            && let Some(range) = range.strip_prefix("bytes=")
        {
            assert_eq!(if_range, "\"seed\"");
            let (start, end) = range.split_once('-').ok_or("invalid range")?;
            let (start, end) = (start.parse::<usize>()?, end.parse::<usize>()?);
            let version = if bundle.rotate { "rotated" } else { "seed" };
            write!(
                socket,
                "HTTP/1.1 206 Partial Content\r\nConnection: close\r\nContent-Range: bytes {start}-{end}/{len}\r\nETag: \"{version}\"\r\nContent-Length: {}\r\n\r\n",
                end + 1 - start
            )?;
            if !bundle.rotate {
                socket.write_all(&bundle.contents[start..=end])?;
            }
            return Ok(());
        }
        write!(
            socket,
            "HTTP/1.1 200 OK\r\nConnection: close\r\nContent-Length: {len}\r\n\r\n"
        )?;
        // A client that asked for a range may close the fallback response.
        if range.is_empty() {
            socket.write_all(&bundle.contents)?;
        }
        return Ok(());
    }
    if matches!(*fault.lock().unwrap(), Fault::DropProtocol) {
        protocol.clear();
    }
    if native {
        return serve_native(socket, root, method, path, query, &protocol, &data);
    }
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
    if let Some(bundle) = bundle {
        if method == "GET" && body.starts_with(b"000eversion 2\n") {
            let last = body.len() - 4;
            body.splice(last..last, *b"000fbundle-uri\n");
        }
        if data
            .windows(b"command=fetch".len())
            .any(|s| s == b"command=fetch")
        {
            bundle.fetches.push(data.clone());
            bundle.pack_bytes.push(body.len());
        }
    }
    let action = if data
        .windows(b"command=fetch".len())
        .any(|s| s == b"command=fetch")
    {
        let mut fault = fault.lock().unwrap();
        // Authentication is a server policy, unlike one-shot pack faults.
        if matches!(*fault, Fault::BasicAuth(_)) {
            Fault::None
        } else {
            std::mem::take(&mut *fault)
        }
    } else {
        Fault::None
    };
    if let Fault::NegotiationReady = action {
        assert!(!data.windows(9).any(|w| w == b"0009done\n"));
        body = b"0014acknowledgments\n000aready\n0000".to_vec();
    }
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
        Fault::None
        | Fault::Pack(_)
        | Fault::BasicAuth(_)
        | Fault::DropProtocol
        | Fault::NegotiationReady => socket.write_all(&body)?,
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
fn smart_http_legacy_upload_without_protocol_header() -> Result {
    let source = fixture("sha256")?;
    let root = source.path();
    git(root, &["clone", "--bare", ".", "server.git"])?;
    let server = Server::new(root)?;
    server.fault(Fault::DropProtocol);
    let target = root.join("client");
    assert_rgit(root, &["clone", &server.url, "client"])?;
    git(root, &["commit", "--allow-empty", "-m", "new tip"])?;
    git(root, &["push", "server.git", "main"])?;
    assert_rgit(&target, &["fetch", "origin"])?;
    assert_eq!(
        git(root, &["rev-parse", "HEAD"])?.stdout,
        git(&target, &["rev-parse", "origin/main"])?.stdout
    );
    git(&target, &["fsck", "--strict"])?;
    server.finish();
    Ok(())
}

// upstream=t5702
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
                force: false,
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
        support::write_executable(&hook, b"#!/bin/sh\ntest \"$1\" != refs/heads/reject\n")?;
        let pushed = transport::push(
            &repo,
            b"origin",
            &[
                PushRef {
                    source: b"main",
                    destination: b"refs/heads/main",
                    force: false,
                },
                PushRef {
                    source: b"main",
                    destination: b"refs/heads/reject",
                    force: false,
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

const TEST_CA: &[u8] = include_bytes!("transport_fixtures/test-ca.der");
const TEST_LEAF: &[u8] = include_bytes!("transport_fixtures/test-loopback.der");
// Public fixture key for the loopback-only test service.
const TEST_KEY: &[u8] = include_bytes!("transport_fixtures/test-loopback.pkcs8");

fn loopback_tls() -> Result<Arc<rustls::ServerConfig>> {
    use rustls::pki_types::{CertificateDer, PrivatePkcs8KeyDer};
    #[expect(deprecated, reason = "the fixture uses the client's ring provider")]
    let provider = rustls::crypto::ring::default_provider();
    let config = rustls::ServerConfig::builder_with_provider(Arc::new(provider))
        .with_safe_default_protocol_versions()?
        .with_no_client_auth()
        .with_single_cert(
            vec![CertificateDer::from(TEST_LEAF)],
            PrivatePkcs8KeyDer::from(TEST_KEY).into(),
        )?;
    Ok(Arc::new(config))
}

#[test]
fn smart_https_requires_trusted_certificate_and_matching_hostname() -> Result {
    let config = loopback_tls()?;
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
                force: false,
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
    for (hash, refs) in [
        ("sha1", "files"),
        ("sha1", "reftable"),
        ("sha256", "files"),
        ("sha256", "reftable"),
    ] {
        let source = fixture(hash)?;
        for revision in ["second", "third", "fourth"] {
            git(source.path(), &["commit", "--allow-empty", "-m", revision])?;
        }
        git(
            source.path(),
            &["clone", "--bare", "--ref-format", refs, ".", "server.git"],
        )?;
        let receiver = source.path().join("server.git");
        git(&receiver, &["config", "http.receivepack", "true"])?;
        git(
            &receiver,
            &["config", "receive.advertisePushOptions", "true"],
        )?;
        let server = Server::new(source.path())?;
        assert_rgit(
            source.path(),
            &[
                "clone",
                "--depth=1",
                "--ref-format",
                refs,
                "--server-option",
                "hello=world",
                &server.url,
                "shallow",
            ],
        )?;
        let local = source.path().join("shallow");
        assert_eq!(
            git(&local, &["rev-list", "--count", "HEAD"])?.stdout,
            b"1\n"
        );
        assert_rgit(
            &local,
            &["fetch", "--deepen=1", "--server-option=hello=world"],
        )?;
        assert_eq!(
            git(&local, &["rev-list", "--count", "HEAD"])?.stdout,
            b"2\n"
        );
        git(&local, &["fsck", "--strict"])?;
        assert_rgit(
            &local,
            &["push", "-o", "hello=world", "origin", "main:temporary"],
        )?;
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
    use std::process::Command;
    let source = fixture("sha1")?;
    let root = source.path();
    git(root, &["clone", "--bare", ".", "server.git"])?;
    let server = Server::new(root)?;
    let runner = root.join("helper");
    support::write_executable(&runner, b"#!/bin/sh\nprintf '%s\\n' \"$1\" >> requests\ncat >> requests\nif [ \"$1\" = get ]; then printf 'password=secret\\n\\n'; fi\n")?;
    let forbidden = root.join("forbidden");
    support::write_executable(&forbidden, b"#!/bin/sh\ntouch forbidden-ran\nexit 1\n")?;
    let settings = format!(
        "[credential]\nhelper = {}\n[credential \"{}\"]\nhelper =\nhelper = {}\nuseHttpPath = true\nusername = alice\n",
        forbidden.display(),
        server.url,
        runner.display()
    );
    let global = root.join("credential-config");
    fs::write(&global, settings)?;
    let run = |directory: &Path, args: &[&str]| {
        Command::new(env!("CARGO_BIN_EXE_rgit"))
            .args(["-C"])
            .arg(directory)
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", &global)
            .env_remove("GIT_CONFIG_COUNT")
            .env_remove("GIT_NO_LAZY_FETCH")
            .env_remove("GIT_CONFIG_PARAMETERS")
            .args(args)
            .output()
    };
    server.fault(Fault::BasicAuth(true));
    let good = run(root, &["ls-remote", &server.url])?;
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
    let rejected = run(root, &["ls-remote", &server.url])?;
    assert!(!rejected.status.success());
    assert_eq!(
        fs::read_to_string(root.join("requests"))?,
        format!("get\n{context}\nerase\n{context}password=secret\n\n")
    );
    // The CLI must also carry its helper options into on-demand object reads.
    server.fault(Fault::BasicAuth(true));
    let remote = root.join("server.git");
    git(&remote, &["config", "uploadpack.allowFilter", "true"])?;
    git(
        &remote,
        &["config", "uploadpack.allowAnySHA1InWant", "true"],
    )?;
    let filtered = run(
        root,
        &["clone", "-n", "--filter=blob:none", &server.url, "filtered"],
    )?;
    assert!(
        filtered.status.success(),
        "{}",
        String::from_utf8_lossy(&filtered.stderr)
    );
    let clone = root.join("filtered");
    assert!(!clone.join("requests").exists());
    let read = run(&clone, &["cat-file", "blob", "HEAD:file.txt"])?;
    assert!(
        read.status.success(),
        "{}",
        String::from_utf8_lossy(&read.stderr)
    );
    assert_eq!(read.stdout, fs::read(root.join("file.txt"))?);
    assert_eq!(
        fs::read_to_string(clone.join("requests"))?,
        format!("get\n{context}\nstore\n{context}password=secret\n\n")
    );
    assert!(!clone.join("forbidden-ran").exists());
    server.finish();
    Ok(())
}

#[test]
fn smart_http_filtered_clone_and_exact_oid_fetch_interoperate_with_c_git() -> Result {
    for hash in ["sha1", "sha256"] {
        let source = fixture(hash)?;
        let root = source.path();
        git(root, &["clone", "--bare", ".", "server.git"])?;
        let remote = root.join("server.git");
        let server = Server::new(root)?;
        let denied = rgit(
            root,
            &["clone", "--filter=blob:none", &server.url, "denied"],
        )?;
        assert!(String::from_utf8_lossy(&denied.stderr).contains("fetch filter"));
        assert!(!root.join("denied").exists());
        git(&remote, &["config", "uploadpack.allowFilter", "true"])?;
        git(
            &remote,
            &["config", "uploadpack.allowAnySHA1InWant", "true"],
        )?;
        for filter in ["blob:none", "tree:0"] {
            let path = root.join(filter.replace(':', "-"));
            let dest = path.to_str().ok_or("fixture path encoding")?;
            let output = rgit(
                root,
                &["clone", "-n", "--filter", filter, &server.url, dest],
            )?;
            assert!(
                output.status.success(),
                "{}",
                String::from_utf8_lossy(&output.stderr)
            );
            let show = rgit(&path, &["show", "HEAD:file.txt"])?;
            assert!(
                show.status.success(),
                "{}",
                String::from_utf8_lossy(&show.stderr)
            );
            assert_eq!(show.stdout, fs::read(root.join("file.txt"))?);
            git(&path, &["fsck", "--strict"])?;
        }
        server.finish();
    }
    Ok(())
}

#[test]
fn bundle_uri_is_opt_in_and_seeds_incremental_fetch_over_https() -> Result {
    let fixture = fixture("sha1")?;
    let root = fixture.path();
    // Independent and deterministic incompressible payload for the fanout threshold.
    let mut rng = 13u64;
    let mut contents = vec![0; 5 * 1024 * 1024];
    for chunk in contents.as_chunks_mut::<8>().0 {
        rng ^= rng << 13;
        rng ^= rng >> 7;
        rng ^= rng << 17;
        *chunk = rng.to_ne_bytes();
    }
    fs::write(root.join("large"), contents)?;
    git(root, &["add", "large"])?;
    git(root, &["commit", "-m", "seed"])?;
    let seed = String::from_utf8(git(root, &["rev-parse", "HEAD"])?.stdout)?
        .trim()
        .to_owned();
    git(root, &["bundle", "create", "source.bundle", "main"])?;
    fs::write(root.join("new"), b"incremental\n")?;
    git(root, &["add", "new"])?;
    git(root, &["commit", "-m", "later tip"])?;
    git(root, &["clone", "--bare", ".", "server.git"])?;
    let server = Server::with_tls(root, Some(loopback_tls()?))?;
    let url = server.url.replace("/server.git", "/source.bundle");
    *server.bundles.lock().unwrap() = Some(BundleFixture {
        url: url.clone(),
        contents: fs::read(root.join("source.bundle"))?,
        requests: Vec::new(),
        fetches: Vec::new(),
        pack_bytes: Vec::new(),
        ignore_ranges: false,
        rotate: false,
    });
    let mut options = Options {
        https_roots: vec![TEST_CA.to_vec()],
        ..Options::default()
    };
    let plain = root.join("plain");
    transport::clone(server.url.as_bytes(), &plain, false, false, &options)?;
    assert!(
        server
            .bundles
            .lock()
            .unwrap()
            .as_ref()
            .unwrap()
            .requests
            .is_empty()
    );

    options.bundle_uri = Some(true);
    let ranged = root.join("ranged");
    transport::clone(server.url.as_bytes(), &ranged, false, false, &options)?;
    {
        let guard = server.bundles.lock().unwrap();
        let log = guard.as_ref().unwrap();
        assert_eq!(log.requests.len(), 3);
        assert_eq!(
            log.requests
                .iter()
                .filter(|line| line.starts_with("GET bytes="))
                .count(),
            2
        );
        let have = format!("have {seed}\n");
        assert!(
            log.fetches[1]
                .windows(have.len())
                .any(|bytes| bytes == have.as_bytes())
        );
        assert!(log.pack_bytes[1] < log.pack_bytes[0] / 100);
    }
    assert_eq!(
        git(&ranged, &["show-ref"])?.stdout,
        git(&plain, &["show-ref"])?.stdout
    );
    git(&ranged, &["fsck", "--strict"])?;

    server
        .bundles
        .lock()
        .unwrap()
        .as_mut()
        .unwrap()
        .ignore_ranges = true;
    let single = root.join("single");
    transport::clone(server.url.as_bytes(), &single, false, false, &options)?;
    assert_eq!(
        snapshot(&ranged, &ranged.join(".git/objects"))?,
        snapshot(&single, &single.join(".git/objects"))?
    );

    {
        let mut guard = server.bundles.lock().unwrap();
        let fixture = guard.as_mut().unwrap();
        fixture.ignore_ranges = false;
        fixture.rotate = true;
    }
    let mismatch = root.join("mismatch");
    assert!(matches!(
        transport::clone(server.url.as_bytes(), &mismatch, false, false, &options),
        Err(Error::BundleChanged)
    ));
    assert!(!mismatch.exists());

    #[cfg(debug_assertions)]
    {
        server.bundles.lock().unwrap().as_mut().unwrap().rotate = false;
        for cut in [
            "bundle-uri.before-quarantine",
            "bundle.before-pack-install",
            "transport.pack-before-index",
        ] {
            let isolated = tempfile::tempdir_in(root)?;
            let target = isolated.path().join("private");
            let output = std::process::Command::new(std::env::current_exe()?)
                .args(["--exact", "transport_http::bundle_uri_failpoint_child"])
                .env("RGIT_BUNDLE_TEST_TARGET", &target)
                .env("RGIT_BUNDLE_TEST_REMOTE", &server.url)
                .env("RGIT_BUNDLE_TEST_URI", &url)
                .env("RGIT_FAILPOINT", cut)
                .output()?;
            assert!(!output.status.success(), "{cut}");
            assert!(!target.exists(), "{cut}");
            let mut scratch = fs::read_dir(isolated.path())?;
            let staged = scratch
                .next()
                .ok_or("interrupted clone was not staged")??
                .path();
            assert!(scratch.next().is_none());
            let packs = fs::read_dir(staged.join(".git/objects/pack"))?
                .collect::<std::io::Result<Vec<_>>>()?;
            assert!(
                packs
                    .iter()
                    .all(|entry| entry.path().extension().is_none_or(|ext| ext != "idx"))
            );
            assert_eq!(
                packs
                    .iter()
                    .filter(|entry| entry.path().extension().is_some_and(|ext| ext == "pack"))
                    .count(),
                usize::from(cut == "transport.pack-before-index")
            );
            let refs = git_command(&staged).args(["show-ref", "--head"]).output()?;
            assert_eq!(refs.status.code(), Some(1));
            assert!(refs.stdout.is_empty());
            git(&staged, &["fsck", "--strict"])?;
        }
    }

    {
        let mut guard = server.bundles.lock().unwrap();
        let fixture = guard.as_mut().unwrap();
        fixture.rotate = false;
        *fixture
            .contents
            .last_mut()
            .ok_or("bundle unexpectedly empty")? ^= 1;
    }
    let corrupted = root.join("corrupted");
    assert!(transport::clone(server.url.as_bytes(), &corrupted, false, false, &options).is_err());
    assert!(!corrupted.exists());
    server.finish();
    Ok(())
}

#[cfg(any(debug_assertions, target_os = "macos"))]
#[test]
fn bundle_uri_failpoint_child() -> Result {
    let Some(target) = std::env::var_os("RGIT_BUNDLE_TEST_TARGET") else {
        return Ok(());
    };
    if std::env::var_os("RGIT_BUNDLE_TEST_FETCH").is_some() {
        let repo = transport::TransportRepository::discover(Path::new(&target))?;
        transport::fetch(
            &repo,
            b"origin",
            &Options {
                https_roots: vec![TEST_CA.to_vec()],
                ..Options::default()
            },
        )?;
        return Ok(());
    }
    let url = std::env::var("RGIT_BUNDLE_TEST_REMOTE")?;
    let bundle = std::env::var("RGIT_BUNDLE_TEST_URI")?;
    transport::clone_with(
        url.as_bytes(),
        Path::new(&target),
        transport::CloneOptions {
            bare: false,
            checkout: false,
            no_hardlinks: false,
            depth: None,
            cut: transport::ShallowCut::default(),
            single_branch: false,
            branch: None,
            filter: None,
            bundle_uri: Some(&bundle),
            ref_format: rgit_core::write::RefFormat::Files,
            references: &[],
            dissociate: false,
        },
        &Options {
            https_roots: vec![TEST_CA.to_vec()],
            ..Options::default()
        },
    )?;
    Ok(())
}

#[cfg(target_os = "macos")]
#[test]
fn native_apfs_bundle_seed_preserves_live_and_unmapped_worktree_edits() -> Result {
    for hash in ["sha1", "sha256"] {
        for refs in ["files", "reftable"] {
            for phase in ["live", "final-unmap"] {
                let fixture = fixture(hash)?;
                let root = fixture.path();
                fs::write(root.join("mapped"), b"original".repeat(4096))?;
                git(root, &["add", "mapped"])?;
                git(root, &["commit", "-m", "original"])?;
                git(root, &["clone", "--ref-format", refs, ".", "receiver"])?;
                let receiver = root.join("receiver");
                let saved = fs::read(receiver.join(".git/index"))?;
                let old = git(&receiver, &["rev-parse", "HEAD"])?.stdout;
                fs::write(root.join("seed"), b"seed content")?;
                git(root, &["add", "seed"])?;
                git(root, &["commit", "-m", "seed"])?;
                git(root, &["bundle", "create", "source.bundle", "main"])?;
                git(root, &["commit", "--allow-empty", "-m", "incremental"])?;
                git(root, &["clone", "--bare", ".", "server.git"])?;
                let server = Server::with_tls(root, Some(loopback_tls()?))?;
                *server.bundles.lock().unwrap() = Some(BundleFixture {
                    url: server.url.replace("/server.git", "/source.bundle"),
                    contents: fs::read(root.join("source.bundle"))?,
                    requests: Vec::new(),
                    fetches: Vec::new(),
                    pack_bytes: Vec::new(),
                    ignore_ranges: false,
                    rotate: false,
                });
                git(&receiver, &["remote", "set-url", "origin", &server.url])?;
                git(&receiver, &["config", "transfer.bundleURI", "true"])?;
                let helper = Path::new(env!("CARGO_MANIFEST_DIR"))
                    .join("tests/lifecycle_support/apfs_write_gate.py");
                let output = std::process::Command::new("python3")
                    .arg("-I")
                    .arg(helper)
                    .arg(&receiver)
                    .arg(phase)
                    .arg("::command::")
                    .arg(std::env::current_exe()?)
                    .args(["--exact", "transport_http::bundle_uri_failpoint_child"])
                    .env("RGIT_BUNDLE_TEST_TARGET", &receiver)
                    .env("RGIT_BUNDLE_TEST_FETCH", "1")
                    .output()?;
                let evidence = String::from_utf8(output.stdout)?;
                if evidence.contains("STATUS SKIP") && std::env::var_os("CI").is_none() {
                    eprintln!("{hash}/{refs}: {evidence}");
                    continue;
                }
                assert!(
                    output.status.success(),
                    "{}",
                    String::from_utf8_lossy(&output.stderr)
                );
                assert!(
                    evidence.contains("STATUS PASS") && evidence.contains("RESULT 0 "),
                    "{evidence}"
                );
                assert_eq!(
                    fs::read(receiver.join("mapped"))?,
                    b"original"
                        .repeat(4096)
                        .into_iter()
                        .map(|byte| byte ^ 1)
                        .collect::<Vec<_>>()
                );
                assert_eq!(fs::read(receiver.join(".git/index"))?, saved);
                assert_eq!(git(&receiver, &["rev-parse", "HEAD"])?.stdout, old);
                assert_eq!(
                    git(&receiver, &["rev-parse", "origin/main"])?.stdout,
                    git(root, &["rev-parse", "HEAD"])?.stdout
                );
                assert!(
                    !server
                        .bundles
                        .lock()
                        .unwrap()
                        .as_ref()
                        .unwrap()
                        .requests
                        .is_empty()
                );
                git(&receiver, &["fsck", "--strict"])?;
                server.finish();
            }
        }
    }
    Ok(())
}

#[test]
fn filtered_bundle_seeding_keeps_omitted_objects_promised() -> Result {
    let fixture = fixture("sha256")?;
    let root = fixture.path();
    git(
        root,
        &[
            "bundle",
            "create",
            "--version=3",
            "source.bundle",
            "--filter=blob:none",
            "main",
        ],
    )?;
    let original = fs::read(root.join("file.txt"))?;
    fs::write(root.join("file.txt"), b"after seed")?;
    git(root, &["add", "file.txt"])?;
    git(root, &["commit", "-m", "post-bundle tip"])?;
    git(root, &["clone", "--bare", ".", "server.git"])?;
    let origin = root.join("server.git");
    git(&origin, &["config", "uploadpack.allowFilter", "true"])?;
    git(
        &origin,
        &["config", "uploadpack.allowAnySHA1InWant", "true"],
    )?;
    let server = Server::with_tls(root, Some(loopback_tls()?))?;
    let url = server.url.replace("/server.git", "/source.bundle");
    *server.bundles.lock().unwrap() = Some(BundleFixture {
        url: url.clone(),
        contents: fs::read(root.join("source.bundle"))?,
        requests: Vec::new(),
        fetches: Vec::new(),
        pack_bytes: Vec::new(),
        ignore_ranges: false,
        rotate: false,
    });
    let options = || Options {
        https_roots: vec![TEST_CA.to_vec()],
        ..Options::default()
    };
    let mut clone = transport::CloneOptions {
        bare: false,
        checkout: false,
        no_hardlinks: false,
        depth: None,
        cut: transport::ShallowCut::default(),
        single_branch: false,
        branch: None,
        filter: None,
        bundle_uri: Some(&url),
        ref_format: rgit_core::write::RefFormat::Reftable,
        references: &[],
        dissociate: false,
    };
    let rejected = root.join("unfiltered");
    assert!(transport::clone_with(server.url.as_bytes(), &rejected, clone, &options()).is_err());
    assert!(!rejected.exists());
    clone.filter = Some(b"blob:none");
    let target = root.join("filtered");
    let repo = transport::clone_with(server.url.as_bytes(), &target, clone, &options())?;
    let missing = git(
        &target,
        &["rev-list", "--objects", "--missing=print", "HEAD"],
    )?
    .stdout;
    let old = String::from_utf8(git(root, &["rev-parse", "HEAD~:file.txt"])?.stdout)?;
    assert!(
        String::from_utf8_lossy(&missing)
            .lines()
            .any(|line| line.strip_prefix('?') == Some(old.trim()))
    );
    for entry in fs::read_dir(target.join(".git/objects/pack"))? {
        let path = entry?.path();
        if path
            .extension()
            .is_some_and(|extension| extension == "pack")
        {
            assert!(
                path.with_extension("promisor").is_file(),
                "{}",
                path.display()
            );
        }
    }
    git(&target, &["fsck", "--strict"])?;
    let contents = transport::with_promisor_options(
        move || Ok(options()),
        || {
            repo.object_data(
                rgit_core::BStr::new(b"HEAD~:file.txt"),
                rgit_core::ObjectKind::Blob,
            )
        },
    )?;
    assert_eq!(contents, original);
    server.finish();
    Ok(())
}

#[test]
fn bundle_seeded_fetch_follows_origin_annotated_tags() -> Result {
    let fixture = fixture("sha1")?;
    let root = fixture.path();
    git(root, &["bundle", "create", "source.bundle", "main", "v1"])?;
    git(
        root,
        &["commit", "--allow-empty", "-m", "advance beyond seed"],
    )?;
    git(root, &["clone", "--bare", ".", "server.git"])?;
    let server = Server::with_tls(root, Some(loopback_tls()?))?;
    *server.bundles.lock().unwrap() = Some(BundleFixture {
        url: server.url.replace("/server.git", "/source.bundle"),
        contents: fs::read(root.join("source.bundle"))?,
        requests: Vec::new(),
        fetches: Vec::new(),
        pack_bytes: Vec::new(),
        ignore_ranges: false,
        rotate: false,
    });
    for (name, seeded) in [("plain", false), ("seeded", true)] {
        let local = root.join(name);
        git(root, &["init", name])?;
        git(&local, &["remote", "add", "origin", &server.url])?;
        let repo = transport::TransportRepository::discover(&local)?;
        transport::fetch(
            &repo,
            b"origin",
            &Options {
                https_roots: vec![TEST_CA.to_vec()],
                bundle_uri: Some(seeded),
                ..Options::default()
            },
        )?;
    }
    let args = ["show-ref", "refs/tags/v1"];
    let expected = git(root, &args)?.stdout;
    assert_eq!(git(&root.join("plain"), &args)?.stdout, expected);
    assert_eq!(git(&root.join("seeded"), &args)?.stdout, expected);
    server.finish();
    Ok(())
}

fn serve_native(
    mut socket: impl Write,
    root: &Path,
    method: &str,
    path: &str,
    query: &str,
    protocol: &str,
    data: &[u8],
) -> Result {
    let (service, response) = match (method, path, query) {
        ("GET", "/server.git/info/refs", "service=git-upload-pack") => {
            ("upload-pack", "advertisement")
        }
        ("GET", "/server.git/info/refs", "service=git-receive-pack") => {
            ("receive-pack", "advertisement")
        }
        ("POST", "/server.git/git-upload-pack", "") => ("upload-pack", "result"),
        ("POST", "/server.git/git-receive-pack", "") => ("receive-pack", "result"),
        _ => return Err(format!("unexpected Smart HTTP request {method} {path}?{query}").into()),
    };
    let mut command = std::process::Command::new(env!("CARGO_BIN_EXE_rgit"));
    command.arg(service).arg("--stateless-rpc");
    if response == "advertisement" {
        command.arg("--advertise-refs");
    }
    let mut child = command
        .arg(root.join("server.git"))
        .env("GIT_PROTOCOL", protocol)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", root.join("no-global-config"))
        .env_remove("GIT_NAMESPACE")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    child
        .stdin
        .take()
        .ok_or("missing RPC stdin")?
        .write_all(data)?;
    let output = child.wait_with_output()?;
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let mut body = Vec::new();
    if response == "advertisement" && !output.stdout.starts_with(b"000eversion 2\n") {
        let preamble = format!("# service=git-{service}\n");
        write!(body, "{:04x}{preamble}0000", preamble.len() + 4)?;
    }
    body.extend_from_slice(&output.stdout);
    write!(
        socket,
        "HTTP/1.1 200 OK\r\nConnection: close\r\nContent-Type: application/x-git-{service}-{response}\r\nContent-Length: {}\r\n\r\n",
        body.len(),
    )?;
    socket.write_all(&body)?;
    Ok(())
}

#[test]
fn rgit_stateless_services_round_trip_with_git_and_rgit_clients() -> Result {
    let source = fixture("sha1")?;
    let root = tempfile::tempdir()?;
    let destination = root.path().join("server.git");
    git(root.path(), &["init", "--bare", "-b", "main", "server.git"])?;
    git(&destination, &["config", "uploadpack.allowFilter", "true"])?;
    git(
        &destination,
        &["config", "receive.advertisePushOptions", "true"],
    )?;
    let server = Server::start(root.path(), None, true)?;
    git(
        source.path(),
        &[
            "push",
            "--atomic",
            "-o",
            "http-probe",
            &server.url,
            "HEAD:main",
            "HEAD:other",
        ],
    )?;
    let expected = git(source.path(), &["rev-parse", "HEAD"])?.stdout;

    for version in ["0", "1", "2"] {
        let clone = format!("git-v{version}");
        git(
            root.path(),
            &[
                "-c",
                &format!("protocol.version={version}"),
                "clone",
                &server.url,
                &clone,
            ],
        )?;
        assert_eq!(
            git(&root.path().join(clone), &["rev-parse", "HEAD"])?.stdout,
            expected
        );
    }
    let remote = rgit(
        root.path(),
        &[
            "clone",
            "--filter=blob:none",
            "--no-checkout",
            &server.url,
            "rgit-copy",
        ],
    )?;
    assert!(
        remote.status.success(),
        "{}",
        String::from_utf8_lossy(&remote.stderr)
    );
    let clone = root.path().join("rgit-copy");
    assert_eq!(git(&clone, &["rev-parse", "HEAD"])?.stdout, expected);
    let remote = rgit(
        source.path(),
        &["push", &server.url, "HEAD:refs/heads/rgit"],
    )?;
    assert!(
        remote.status.success(),
        "{}",
        String::from_utf8_lossy(&remote.stderr)
    );
    assert_eq!(git(&destination, &["rev-parse", "rgit"])?.stdout, expected);
    server.finish();
    Ok(())
}

#[test]
fn orca_v2_incremental_thin_fetch_uses_verified_local_bases() -> Result {
    for hash in ["sha1", "sha256"] {
        let src = fixture(hash)?;
        let root = src.path();
        let mut bytes = (0..8192)
            .flat_map(|n: u32| n.wrapping_mul(2654435761).to_le_bytes())
            .collect::<Vec<_>>();
        fs::write(root.join("large"), &bytes)?;
        git(root, &["add", "large"])?;
        git(root, &["commit", "-m", "base"])?;
        let old = String::from_utf8(git(root, &["rev-parse", "HEAD"])?.stdout)?;
        git(root, &["clone", "--bare", ".", "server.git"])?;
        let server = Server::new(root)?;
        let dst = root.join("dst");
        assert_rgit(root, &["clone", &server.url, "dst"])?;
        *server.bundles.lock().unwrap() = Some(BundleFixture {
            url: format!("{}/source.bundle", server.url),
            contents: Vec::new(),
            requests: Vec::new(),
            fetches: Vec::new(),
            pack_bytes: Vec::new(),
            ignore_ranges: false,
            rotate: false,
        });
        bytes[42] ^= 1;
        fs::write(root.join("large"), &bytes)?;
        git(root, &["commit", "-am", "change"])?;
        git(root, &["push", "server.git", "main"])?;
        assert_rgit(&dst, &["fetch", "origin"])?;
        assert_eq!(git(&dst, &["show", "origin/main:large"])?.stdout, bytes);
        git(&dst, &["fsck", "--strict"])?;
        assert_rgit(&dst, &["fetch", "origin"])?;
        {
            let log = server.bundles.lock().unwrap();
            let log = log.as_ref().ok_or("missing capture")?;
            assert_eq!(log.fetches.len(), 1, "no pack request on second fetch");
            let body = String::from_utf8_lossy(&log.fetches[0]);
            assert!(
                body.contains(&format!("have {}", old.trim())) && body.contains("thin-pack\n"),
                "{body}"
            );
            assert!(
                log.pack_bytes[0] < 4096,
                "expected a delta against the local base"
            );
        }
        server.finish();
    }
    Ok(())
}

#[test]
fn orca_shallow_pull_noop_then_fast_forward() -> Result {
    for hash in ["sha1", "sha256"] {
        let src = fixture(hash)?;
        let root = src.path();
        git(root, &["commit", "--allow-empty", "-m", "cut"])?;
        git(root, &["clone", "--bare", ".", "server.git"])?;
        let server = Server::new(root)?;
        assert_rgit(root, &["clone", "--depth=1", &server.url, "shallow"])?;
        let dst = root.join("shallow");
        git(&dst, &["config", "user.name", "Test"])?;
        git(&dst, &["config", "user.email", "test@example.com"])?;
        let cut = fs::read(dst.join(".git/shallow"))?;
        assert_rgit(&dst, &["pull", "--ff-only"])?;
        fs::write(root.join("advanced"), "advance\n")?;
        git(root, &["add", "advanced"])?;
        git(root, &["commit", "-m", "advance"])?;
        git(root, &["push", "server.git", "main"])?;
        assert_rgit(&dst, &["pull", "--ff-only"])?;
        assert_eq!(fs::read(dst.join("advanced"))?, b"advance\n");
        assert_eq!(fs::read(dst.join(".git/shallow"))?, cut);
        assert_eq!(git(&dst, &["rev-list", "--count", "HEAD"])?.stdout, b"2\n");
        git(&dst, &["fsck", "--strict"])?;
        server.finish();
    }
    Ok(())
}

#[test]
fn orca_v2_multiple_rounds_repeat_wants_and_offer_more_history() -> Result {
    let src = fixture("sha1")?;
    let root = src.path();
    for branch in ["other", "main"] {
        git(root, &["checkout", branch])?;
        for n in 0..17 {
            git(
                root,
                &["commit", "--allow-empty", "-m", &format!("{branch}{n}")],
            )?;
        }
    }
    git(root, &["clone", "--bare", ".", "server.git"])?;
    let server = Server::new(root)?;
    let dst = root.join("dst");
    assert_rgit(root, &["clone", &server.url, "dst"])?;
    assert_rgit(root, &["clone", &server.url, "ready"])?;
    *server.bundles.lock().unwrap() = Some(BundleFixture {
        url: format!("{}/source.bundle", server.url),
        contents: Vec::new(),
        requests: Vec::new(),
        fetches: Vec::new(),
        pack_bytes: Vec::new(),
        ignore_ranges: false,
        rotate: false,
    });
    for branch in ["other", "main"] {
        git(root, &["checkout", branch])?;
        git(root, &["commit", "--allow-empty", "-m", "advance"])?;
    }
    git(root, &["push", "server.git", "main", "other"])?;
    assert_rgit(&dst, &["fetch", "origin"])?;
    {
        let log = server.bundles.lock().unwrap();
        let log = log.as_ref().ok_or("missing capture")?;
        assert_eq!(log.fetches.len(), 2);
        let first = String::from_utf8_lossy(&log.fetches[0]);
        let last = String::from_utf8_lossy(&log.fetches[1]);
        assert_eq!(first.matches("have ").count(), 32);
        assert_eq!(last.matches("have ").count(), 35);
        assert_eq!(first.matches("want ").count(), 2);
        assert_eq!(last.matches("want ").count(), 2);
        assert!(!first.contains("0009done\n"));
        assert!(last.contains("0009done\n"));
    }
    git(&dst, &["fsck", "--strict"])?;
    server.fault(Fault::NegotiationReady);
    let ready = root.join("ready");
    assert_rgit(&ready, &["fetch", "origin"])?;
    {
        let log = server.bundles.lock().unwrap();
        let log = log.as_ref().ok_or("missing capture")?;
        assert_eq!(log.fetches.len(), 4);
        let first = String::from_utf8_lossy(&log.fetches[2]);
        let last = String::from_utf8_lossy(&log.fetches[3]);
        assert_eq!(first.matches("have ").count(), 32);
        assert_eq!(
            last.strip_suffix("0009done\n0000"),
            first.strip_suffix("0000")
        );
    }
    git(&ready, &["fsck", "--strict"])?;
    server.finish();
    Ok(())
}

#[cfg(debug_assertions)]
#[test]
fn orca_shallow_pull_recovers_each_fast_forward_phase() -> Result {
    let src = fixture("sha1")?;
    let root = src.path();
    git(root, &["commit", "--allow-empty", "-m", "cut"])?;
    git(root, &["clone", "--bare", ".", "server.git"])?;
    let server = Server::new(root)?;
    let cases = [
        ("integration.before-checkout", "--abort"),
        ("integration.after-index", "--abort"),
        ("integration.after-index", "--continue"),
        ("integration.after-ref", "--continue"),
    ];
    for i in 0..cases.len() {
        assert_rgit(root, &["clone", "--depth=1", &server.url, &i.to_string()])?;
    }
    fs::write(root.join("advanced"), "advance\n")?;
    git(root, &["add", "advanced"])?;
    git(root, &["commit", "-m", "advance"])?;
    git(root, &["push", "server.git", "main"])?;
    let tip = git(root, &["rev-parse", "HEAD"])?.stdout;
    for (i, (point, recovery)) in cases.into_iter().enumerate() {
        let dst = root.join(i.to_string());
        git(&dst, &["config", "user.name", "Test"])?;
        git(&dst, &["config", "user.email", "test@example.com"])?;
        let cut = fs::read(dst.join(".git/shallow"))?;
        let before = git(&dst, &["rev-parse", "HEAD"])?.stdout;
        let interrupted = std::process::Command::new(env!("CARGO_BIN_EXE_rgit"))
            .arg("-C")
            .arg(&dst)
            .args(["pull", "--ff-only"])
            .env("RGIT_FAILPOINT", format!("{point}:error"))
            .output()?;
        assert!(
            !interrupted.status.success()
                && String::from_utf8_lossy(&interrupted.stderr).contains(point),
            "{interrupted:?}"
        );
        let journal = dst.join(".git/rgit-integration");
        let original = fs::read_to_string(&journal)?;
        if point == "integration.after-index" {
            // A merge journal alone does not authorize shallow recovery.
            let invalid = original.replacen("\n0 1 1\n", "\n0 1 0\n", 1);
            assert_ne!(invalid, original);
            fs::write(&journal, &invalid)?;
            let refused = rgit(&dst, &["merge", recovery])?;
            assert!(!refused.status.success());
            assert_eq!(fs::read_to_string(&journal)?, invalid);
            assert_eq!(git(&dst, &["rev-parse", "HEAD"])?.stdout, before);
            fs::write(journal, original)?;
        }
        assert_rgit(&dst, &["merge", recovery])?;
        let forward = recovery == "--continue";
        assert_eq!(
            &git(&dst, &["rev-parse", "HEAD"])?.stdout,
            if forward { &tip } else { &before }
        );
        assert_eq!(dst.join("advanced").exists(), forward);
        assert!(git(&dst, &["status", "--porcelain"])?.stdout.is_empty());
        assert!(!dst.join(".git/rgit-integration").exists());
        assert_eq!(fs::read(dst.join(".git/shallow"))?, cut);
        git(&dst, &["fsck", "--strict"])?;
    }
    server.finish();
    Ok(())
}

#[test]
fn orca_unfiltered_second_remote_supplies_missing_promisor_blobs() -> Result {
    let src = fixture("sha1")?;
    let root = src.path();
    git(root, &["clone", "--bare", ".", "server.git"])?;
    git(
        &root.join("server.git"),
        &["config", "uploadpack.allowFilter", "true"],
    )?;
    let server = Server::new(root)?;
    let dst = root.join("partial");
    assert_rgit(
        root,
        &["clone", "--filter=blob:none", "-n", &server.url, "partial"],
    )?;
    git(&dst, &["remote", "add", "full", &server.url])?;
    let missing = |rev: &str| -> Result<bool> {
        let rows = git(&dst, &["rev-list", "--objects", "--missing=print", rev])?.stdout;
        Ok(rows
            .split(|b| *b == b'\n')
            .any(|line| line.starts_with(b"?")))
    };
    assert!(missing("HEAD")?);
    git(root, &["commit", "--allow-empty", "-m", "same tree"])?;
    git(root, &["push", "server.git", "main"])?;
    assert_rgit(&dst, &["fetch", "full"])?;
    assert!(!missing("full/main")?);
    server.finish();
    Ok(())
}

#[test]
fn orca_fetch_checks_selected_tips_and_repairs_a_known_history_gap() -> Result {
    let src = fixture("sha1")?;
    let root = src.path();
    git(root, &["branch", "-D", "other"])?;
    git(root, &["tag", "-d", "v1"])?;
    git(root, &["commit", "--allow-empty", "-m", "second"])?;
    git(root, &["clone", "--bare", ".", "server.git"])?;
    git(root, &["clone", "--no-hardlinks", ".", "dst"])?;
    let server = Server::new(root)?;
    let dst = root.join("dst");
    git(&dst, &["remote", "set-url", "origin", &server.url])?;
    let loose = |rev: &str| -> Result<PathBuf> {
        let hex = String::from_utf8(git(root, &["rev-parse", rev])?.stdout)?;
        Ok(dst
            .join(".git/objects")
            .join(&hex[..2])
            .join(hex[2..].trim()))
    };
    let tip = loose("HEAD")?;
    let data = fs::read(&tip)?;
    fs::remove_file(&tip)?;
    let head = dst.join(".git/FETCH_HEAD");
    fs::write(&head, b"unchanged\n")?;
    assert!(!rgit(&dst, &["fetch", "origin"])?.status.success());
    assert_eq!(fs::read(head)?, b"unchanged\n");
    fs::write(tip, data)?;
    fs::remove_file(loose("HEAD^")?)?;
    git(root, &["commit", "--allow-empty", "-m", "third"])?;
    git(root, &["push", "server.git", "main"])?;
    assert_rgit(&dst, &["fetch", "origin"])?;
    assert_eq!(
        git(&dst, &["rev-list", "--count", "origin/main"])?.stdout,
        b"3\n"
    );
    git(&dst, &["fsck", "--strict"])?;
    server.finish();
    Ok(())
}
