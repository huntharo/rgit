//! SSH loopback with an independent C Git upload-pack/receive-pack process.
#![allow(clippy::unwrap_used)]

#[allow(unused_imports)]
use crate::support;

use std::{
    fs,
    io::{self, Read, Write},
    net::{SocketAddr, TcpListener, TcpStream},
    path::{Path, PathBuf},
    process::{Child, ChildStdin, Stdio},
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicUsize, Ordering},
        mpsc::{self, Receiver, TryRecvError},
    },
    thread,
    time::{Duration, Instant},
};

use base64::{Engine, engine::general_purpose::STANDARD};
use puressh::{
    auth::{AuthAttempt, AuthDecision, Authenticator, ServerAuth, ServerStep},
    channel::{
        ChannelEvent, ChannelOpen, ChannelRequest, ConnectionState,
        SSH_OPEN_ADMINISTRATIVELY_PROHIBITED,
    },
    driver::{Event, ServerDriver},
    hostkey::{Ed25519HostKey, HostKey},
    key::PrivateKey,
    server::{CommandHandler, Config, ExecResult, ExecStreamHandler, SessionEnv, handle_session},
    stream::{ChannelEgress, ChannelStream},
};
use rgit_core::transport::{self, Error, Options, PushRef, PushStatus, SshCredential};
use support::{Result, fixture, git, git_command};

fn retry_interrupted<T>(mut action: impl FnMut() -> io::Result<T>) -> io::Result<T> {
    loop {
        match action() {
            Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
            result => return result,
        }
    }
}

struct KeyAuth(Vec<u8>);

impl Authenticator for KeyAuth {
    fn evaluate(&mut self, attempt: AuthAttempt) -> AuthDecision {
        match attempt {
            AuthAttempt::PublicKey {
                user,
                public_blob,
                probe_only,
                verified,
                ..
            } if user == "git" && public_blob == self.0 && (probe_only || verified) => {
                AuthDecision::Accept
            }
            _ => AuthDecision::Reject,
        }
    }
}

struct GitService {
    repo: PathBuf,
    log: Arc<Log>,
}

#[derive(Default)]
struct Log {
    authenticators: AtomicUsize,
    commands: AtomicUsize,
    refused: AtomicUsize,
}

fn git_service(repo: &Path, command: &str, protocol: Option<&str>) -> io::Result<Child> {
    let (service, version) = match command {
        "git-upload-pack '/server.git'" if protocol == Some("version=2") => {
            ("upload-pack", protocol)
        }
        "legacy-upload '/server.git'" => ("upload-pack", None),
        "git-receive-pack '/server.git'" => ("receive-pack", None),
        _ => return Err(io::Error::other("unexpected test Git service")),
    };
    let mut git = git_command(repo);
    git.env_remove("GIT_PROTOCOL");
    if let Some(version) = version {
        git.env("GIT_PROTOCOL", version);
    }
    git.args([service, "."])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
}

impl CommandHandler for GitService {
    fn handle(&self, _: &str, _: &SessionEnv, _: &str) -> ExecResult {
        ExecResult {
            stdout: Vec::new(),
            stderr: Vec::new(),
            exit_status: 128,
        }
    }
}

impl ExecStreamHandler for GitService {
    fn claims(&self, command: &str) -> bool {
        matches!(
            command,
            "git-upload-pack '/server.git'"
                | "git-receive-pack '/server.git'"
                | "legacy-upload '/server.git'"
        )
    }

    fn run(
        &self,
        _: &str,
        env: &SessionEnv,
        command: &str,
        stream: ChannelStream,
    ) -> puressh::Result<()> {
        self.log.commands.fetch_add(1, Ordering::Relaxed);
        let mut child = git_service(&self.repo, command, env.get("GIT_PROTOCOL"))?;
        let mut input = child
            .stdin
            .take()
            .ok_or(puressh::Error::Protocol("fixture stdin"))?;
        let mut output = child
            .stdout
            .take()
            .ok_or(puressh::Error::Protocol("fixture stdout"))?;
        let (requests, results) = stream.into_raw();
        thread::scope(|scope| {
            let input_copy = scope.spawn(move || {
                while let Ok(Some(bytes)) = requests.recv() {
                    if input.write_all(&bytes).is_err() {
                        break;
                    }
                }
            });
            let mut buffer = [0; 8192];
            loop {
                let len = retry_interrupted(|| output.read(&mut buffer))?;
                if len == 0
                    || results
                        .send(ChannelEgress::Data(buffer[..len].to_vec()))
                        .is_err()
                {
                    break;
                }
            }
            let _ = results.send(ChannelEgress::Eof);
            let _ = results.send(ChannelEgress::Close);
            let _ = input_copy.join();
            Ok::<_, std::io::Error>(())
        })?;
        let _ = retry_interrupted(|| child.wait())?;
        Ok(())
    }
}

const USER_SEED: [u8; 32] = [3; 32];

fn host_blob(seed: [u8; 32]) -> String {
    STANDARD.encode(Ed25519HostKey::from_seed(seed).public_blob())
}

fn write_key(dir: &Path) -> Result<PathBuf> {
    let identity = PrivateKey::Ed25519 {
        seed: USER_SEED,
        public: Ed25519HostKey::from_seed(USER_SEED).public_bytes(),
        comment: "rgit loopback test key".into(),
    };
    let path = dir.join("test-key");
    fs::write(&path, identity.to_openssh_pem(None)?)?;
    Ok(path)
}

#[derive(Clone, Copy, Debug)]
enum Server {
    /// The library's own loop. It disconnects once its last channel closes.
    Library,
    /// Accepts further channels on one connection, as OpenSSH does.
    Persistent,
    /// Stays connected but refuses a second channel.
    SingleChannel,
    /// Hangs up once a channel closes.
    HangUp,
}

struct Running {
    channel: u32,
    child: Child,
    input: Option<ChildStdin>,
    output: Receiver<Vec<u8>>,
    pending: Vec<u8>,
    closed: bool,
}

impl Drop for Running {
    fn drop(&mut self) {
        self.input = None;
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// The library's own loop always ends a connection with its last channel. Drive
/// the protocol engine directly to control when the connection ends.
fn driven_session(
    mut socket: TcpStream,
    config: &Arc<Config>,
    repo: &Path,
    log: &Log,
    server: Server,
) -> Result {
    socket.set_read_timeout(Some(Duration::from_millis(5)))?;
    let mut driver = ServerDriver::new(Arc::clone(config));
    driver.start(Instant::now())?;
    let mut auth: Option<ServerAuth> = None;
    let mut authenticated = false;
    let mut connection = ConnectionState::new();
    let (mut opened, mut protocol) = (0, None);
    let mut running: Option<Running> = None;
    let mut buffer = [0; 8192];
    loop {
        while let Some(event) = driver.poll_event() {
            let Event::AppData(payload) = event else {
                let session = driver.session_id().to_vec();
                let authenticator = config.authenticator.build();
                auth = Some(ServerAuth::new(session, vec!["publickey"], authenticator));
                continue;
            };
            if !authenticated {
                match auth.as_mut().ok_or("handshake")?.on_packet(&payload)? {
                    ServerStep::Send(reply) => driver.enqueue_payload(&reply)?,
                    ServerStep::Authenticated { payload, .. } => {
                        driver.enqueue_payload(&payload)?;
                        driver.notify_auth_success();
                        authenticated = true;
                    }
                    ServerStep::Disconnect(reason) => return Err(reason.into()),
                }
                continue;
            }
            match connection.on_packet(&payload)? {
                ChannelEvent::OpenRequest {
                    channel,
                    kind: ChannelOpen::Session,
                } => {
                    opened += 1;
                    let reply = if opened > 1 && matches!(server, Server::SingleChannel) {
                        log.refused.fetch_add(1, Ordering::Relaxed);
                        connection.reject_open(
                            channel,
                            SSH_OPEN_ADMINISTRATIVELY_PROHIBITED,
                            "one session per connection",
                            "",
                        )?
                    } else {
                        connection.accept_open(channel)?
                    };
                    driver.enqueue_payload(&reply)?;
                }
                ChannelEvent::Request {
                    channel,
                    request,
                    want_reply,
                } => {
                    match request {
                        ChannelRequest::Env { name, value } if name == "GIT_PROTOCOL" => {
                            protocol = Some(value);
                        }
                        ChannelRequest::Exec { command } => {
                            log.commands.fetch_add(1, Ordering::Relaxed);
                            let mut child = git_service(repo, &command, protocol.as_deref())?;
                            let mut stdout = child.stdout.take().ok_or("fixture stdout")?;
                            let (sender, output) = mpsc::channel();
                            thread::spawn(move || {
                                let mut buffer = [0; 8192];
                                while let Ok(len) = retry_interrupted(|| stdout.read(&mut buffer)) {
                                    if len == 0 || sender.send(buffer[..len].to_vec()).is_err() {
                                        break;
                                    }
                                }
                            });
                            running = Some(Running {
                                channel,
                                input: child.stdin.take(),
                                child,
                                output,
                                pending: Vec::new(),
                                closed: false,
                            });
                        }
                        other => return Err(format!("unexpected request {other:?}").into()),
                    }
                    if want_reply {
                        driver.enqueue_payload(&connection.send_request_success(channel)?)?;
                    }
                }
                ChannelEvent::Data { channel, data } => {
                    if let Some(input) = running.as_mut().and_then(|run| run.input.as_mut()) {
                        // The service may already have exited.
                        let _ = input.write_all(&data);
                    }
                    let credit = connection.replenish_window(channel, data.len() as u32)?;
                    if let Some(credit) = credit {
                        driver.enqueue_payload(&credit)?;
                    }
                }
                ChannelEvent::Eof { .. } => {
                    if let Some(run) = &mut running {
                        run.input = None;
                    }
                }
                ChannelEvent::Close { channel } => {
                    let ended = running.take();
                    if ended.is_some_and(|run| !run.closed) {
                        driver.enqueue_payload(&connection.send_close(channel)?)?;
                    }
                    if matches!(server, Server::HangUp) {
                        return Ok(());
                    }
                }
                _ => {}
            }
        }
        if let Some(run) = running.as_mut().filter(|run| !run.closed) {
            if run.pending.is_empty() {
                match run.output.try_recv() {
                    Ok(bytes) => run.pending = bytes,
                    Err(TryRecvError::Empty) => {}
                    Err(TryRecvError::Disconnected) => {
                        driver.enqueue_payload(&connection.send_eof(run.channel)?)?;
                        driver.enqueue_payload(&connection.send_close(run.channel)?)?;
                        run.closed = true;
                    }
                }
            }
            if !run.pending.is_empty() {
                let (payload, sent) = connection.send_data(run.channel, &run.pending)?;
                if sent != 0 {
                    driver.enqueue_payload(&payload)?;
                    run.pending.drain(..sent);
                }
            }
        }
        while let Some(bytes) = driver.poll_transmit() {
            socket.write_all(&bytes)?;
        }
        match socket.read(&mut buffer) {
            Ok(0) => return Ok(()),
            Ok(len) => driver.handle_input(&buffer[..len], Instant::now())?,
            Err(error)
                if matches!(
                    error.kind(),
                    io::ErrorKind::WouldBlock
                        | io::ErrorKind::TimedOut
                        | io::ErrorKind::Interrupted
                ) => {}
            Err(error) => return Err(error.into()),
        }
    }
}

/// Serves one connection at a time until dropped.
struct Loopback {
    address: SocketAddr,
    log: Arc<Log>,
    stop: Arc<AtomicBool>,
    worker: Option<thread::JoinHandle<()>>,
}

impl Loopback {
    fn new(repo: &Path, server: Server) -> Result<Self> {
        let listener = TcpListener::bind(("127.0.0.1", 0))?;
        let address = listener.local_addr()?;
        listener.set_nonblocking(true)?;
        let (log, stop) = (Arc::new(Log::default()), Arc::new(AtomicBool::new(false)));
        let worker = thread::spawn({
            let (log, stop, repo) = (Arc::clone(&log), Arc::clone(&stop), repo.to_owned());
            move || {
                while !stop.load(Ordering::Acquire) {
                    match listener.accept() {
                        Ok((socket, _)) => {
                            retry_interrupted(|| socket.set_nonblocking(false)).unwrap();
                            retry_interrupted(|| {
                                socket.set_read_timeout(Some(Duration::from_secs(10)))
                            })
                            .unwrap();
                            let config = Arc::new(session_config(&repo, &log));
                            // A client can hang up at any point.
                            match server {
                                Server::Library => {
                                    let _ = handle_session(socket, config);
                                }
                                _ => {
                                    let _ = driven_session(socket, &config, &repo, &log, server);
                                }
                            }
                        }
                        Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                        Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                            thread::sleep(Duration::from_millis(2));
                        }
                        Err(error) => panic!("SSH fixture listener: {error}"),
                    }
                }
            }
        });
        Ok(Self {
            address,
            log,
            stop,
            worker: Some(worker),
        })
    }
}

impl Drop for Loopback {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        let result = self.worker.take().map(thread::JoinHandle::join);
        if !thread::panicking() {
            assert!(!matches!(result, Some(Err(_))), "SSH fixture failed");
        }
    }
}

fn session_config(repo: &Path, log: &Arc<Log>) -> Config {
    let service = Arc::new(GitService {
        repo: repo.to_owned(),
        log: Arc::clone(log),
    });
    let public = Ed25519HostKey::from_seed(USER_SEED).public_blob();
    let log = Arc::clone(log);
    let factory = move || -> Box<dyn Authenticator> {
        log.authenticators.fetch_add(1, Ordering::Relaxed);
        Box::new(KeyAuth(public.clone()))
    };
    Config::new(
        vec![Box::new(Ed25519HostKey::from_seed([1; 32]))],
        Arc::new(factory),
        vec!["publickey"],
        service.clone(),
    )
    .with_accept_env(vec!["GIT_PROTOCOL".to_owned()])
    .with_exec_stream_handler(service)
}

#[test]
fn ssh_strict_host_verification_and_c_git_transport() -> Result {
    for hash in ["sha1", "sha256"] {
        let source = fixture(hash)?;
        fs::write(source.path().join("patterns"), "/keep\n")?;
        fs::write(source.path().join("keep"), "kept\n")?;
        git(source.path(), &["add", "patterns", "keep"])?;
        git(source.path(), &["commit", "-m", "sparse patterns"])?;
        git(source.path(), &["clone", "--bare", ".", "server.git"])?;
        let server_git = source.path().join("server.git");
        git(&server_git, &["config", "uploadpack.allowfilter", "true"])?;
        git(
            &server_git,
            &["config", "uploadpack.allowanysha1inwant", "true"],
        )?;
        let server = Loopback::new(&server_git, Server::Library)?;
        let address = server.address;
        let url = format!("ssh://git@{address}/server.git");
        let pinned = host_blob([1; 32]);
        let changed = host_blob([2; 32]);
        let private_key = write_key(source.path())?;
        let known_hosts = source.path().join("known_hosts");

        {
            let target = source.path().join("ssh-clone");
            let options = Options {
                ssh_credential: Some(SshCredential {
                    identity_file: private_key.clone(),
                    known_hosts: known_hosts.clone(),
                }),
                ..Options::default()
            };
            fs::write(&known_hosts, "")?;
            let unknown = transport::clone(url.as_bytes(), &target, false, true, &options);
            assert!(
                matches!(&unknown, Err(Error::Ssh(cause)) if matches!(**cause, puressh::Error::HostKeyRejected)),
                "{:?}",
                unknown.err()
            );
            fs::write(
                &known_hosts,
                format!("[127.0.0.1]:{} ssh-ed25519 {changed}\n", address.port()),
            )?;
            let mismatch = transport::clone(url.as_bytes(), &target, false, true, &options);
            assert!(
                matches!(&mismatch, Err(Error::Ssh(cause)) if matches!(**cause, puressh::Error::HostKeyRejected)),
                "{:?}",
                mismatch.err()
            );
            assert!(!target.exists());
            assert_eq!(server.log.authenticators.load(Ordering::Relaxed), 0);

            fs::write(
                &known_hosts,
                format!("[127.0.0.1]:{} ssh-ed25519 {pinned}\n", address.port()),
            )?;
            let listed = transport::ls_remote(None, url.as_bytes(), &options)?;
            assert!(
                listed
                    .refs
                    .iter()
                    .any(|reference| reference.name == b"refs/heads/main")
            );
            transport::clone(url.as_bytes(), &target, false, true, &options)?;
            git(&target, &["fsck", "--strict"])?;
            let legacy = source.path().join("ssh-legacy");
            let legacy_options = Options {
                ssh_credential: Some(SshCredential {
                    identity_file: private_key.clone(),
                    known_hosts: known_hosts.clone(),
                }),
                upload_pack: Some(b"legacy-upload".to_vec()),
                ..Options::default()
            };
            transport::clone(url.as_bytes(), &legacy, false, true, &legacy_options)?;
            git(&legacy, &["fsck", "--strict"])?;
            assert_eq!(
                git(&legacy, &["rev-parse", "HEAD"])?.stdout,
                git(&server_git, &["rev-parse", "HEAD"])?.stdout
            );
            let partial = source.path().join("ssh-partial");
            let filter = b"combine:sparse:oid=HEAD:patterns+blob:limit=1024";
            let partial_repo = transport::clone_with(
                url.as_bytes(),
                &partial,
                transport::CloneOptions {
                    bare: false,
                    checkout: false,
                    no_hardlinks: false,
                    depth: None,
                    cut: Default::default(),
                    single_branch: false,
                    branch: None,
                    filter: Some(filter),
                    bundle_uri: None,
                    ref_format: rgit_core::write::RefFormat::Files,
                    references: &[],
                    dissociate: false,
                },
                &options,
            )?;
            assert_eq!(
                git(&partial, &["config", "remote.origin.partialclonefilter"])?.stdout,
                [filter.as_slice(), b"\n"].concat()
            );
            let missing = git(
                &partial,
                &["rev-list", "--objects", "--missing=print", "HEAD"],
            )?;
            let omitted = git(source.path(), &["rev-parse", "HEAD:file.txt"])?;
            assert!(
                missing
                    .stdout
                    .ends_with(&[b"?".as_slice(), &omitted.stdout].concat())
            );
            transport::with_promisor_options(
                move || {
                    Ok(Options {
                        ssh_credential: Some(SshCredential {
                            identity_file: private_key.clone(),
                            known_hosts: known_hosts.clone(),
                        }),
                        ..Options::default()
                    })
                },
                || {
                    partial_repo.object_data(
                        rgit_core::BStr::new(b"HEAD:file.txt"),
                        rgit_core::ObjectKind::Blob,
                    )
                },
            )?;
            git(source.path(), &["commit", "--allow-empty", "-m", "via SSH"])?;
            git(source.path(), &["push", "server.git", "main"])?;
            let local = transport::TransportRepository::discover(&target)?;
            assert_eq!(
                transport::fetch(&local, b"origin", &options)?.updated.len(),
                1
            );
            git(&target, &["merge", "--ff-only", "origin/main"])?;
            git(&target, &["commit", "--allow-empty", "-m", "back via SSH"])?;
            let report = transport::push(
                &local,
                b"origin",
                &[PushRef {
                    source: b"main",
                    destination: b"refs/heads/main",
                    force: false,
                }],
                &options,
            )?;
            assert_eq!(
                report.refs[b"refs/heads/main".as_slice()],
                PushStatus::Accepted
            );
            assert!(report.tracking_error.is_none());
            assert_eq!(
                git(&target, &["rev-parse", "origin/main"])?.stdout,
                git(&server_git, &["rev-parse", "main"])?.stdout
            );
            git(&server_git, &["fsck", "--strict"])?;
        }
    }
    Ok(())
}

#[test]
fn in_process_ssh_reuses_a_connection_or_replaces_a_refused_one() -> Result {
    let source = fixture("sha1")?;
    git(source.path(), &["clone", "--bare", ".", "server.git"])?;
    let identity_file = write_key(source.path())?;
    let known_hosts = source.path().join("known_hosts");
    // Discovery and the fetch are separate commands. They share a connection
    // unless the server refuses the second one.
    for (server, connections, refused) in [
        (Server::Persistent, 1, 0),
        (Server::SingleChannel, 2, 1),
        (Server::HangUp, 2, 0),
    ] {
        for upload_pack in [None, Some(b"legacy-upload".to_vec())] {
            let context = format!("{server:?}-{}", upload_pack.is_some());
            let host = Loopback::new(&source.path().join("server.git"), server)?;
            fs::write(
                &known_hosts,
                format!(
                    "[127.0.0.1]:{} ssh-ed25519 {}\n",
                    host.address.port(),
                    host_blob([1; 32])
                ),
            )?;
            let options = Options {
                ssh_credential: Some(SshCredential {
                    identity_file: identity_file.clone(),
                    known_hosts: known_hosts.clone(),
                }),
                upload_pack,
                ..Options::default()
            };
            let url = format!("ssh://git@{}/server.git", host.address);
            let target = source.path().join(&context);
            transport::clone(url.as_bytes(), &target, false, true, &options)?;
            git(&target, &["fsck", "--strict"])?;
            let log = &host.log;
            let counts = [&log.authenticators, &log.commands, &log.refused]
                .map(|count| count.load(Ordering::Relaxed));
            assert_eq!(counts, [connections, 2, refused], "{context}");
        }
    }
    Ok(())
}
