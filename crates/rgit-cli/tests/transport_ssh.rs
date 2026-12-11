//! SSH loopback with an independent C Git upload-pack/receive-pack process.
#![allow(clippy::unwrap_used)]

#[allow(unused_imports)]
use crate::support;

use std::{
    fs,
    io::{Read, Write},
    net::TcpListener,
    path::PathBuf,
    process::Stdio,
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
    thread,
    time::Duration,
};

use base64::{Engine, engine::general_purpose::STANDARD};
use puressh::{
    auth::{AuthAttempt, AuthDecision, Authenticator},
    hostkey::{Ed25519HostKey, HostKey},
    key::PrivateKey,
    server::{CommandHandler, Config, ExecResult, ExecStreamHandler, SessionEnv, handle_session},
    stream::{ChannelEgress, ChannelStream},
};
use rgit_core::transport::{self, Error, Options, PushRef, PushStatus, SshCredential};
use support::{Result, fixture, git, git_command};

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

struct GitService(PathBuf);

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
            "git-upload-pack '/server.git'" | "git-receive-pack '/server.git'"
        )
    }

    fn run(
        &self,
        _: &str,
        env: &SessionEnv,
        command: &str,
        stream: ChannelStream,
    ) -> puressh::Result<()> {
        let service = match command {
            "git-upload-pack '/server.git'" if env.get("GIT_PROTOCOL") == Some("version=2") => {
                "upload-pack"
            }
            "git-receive-pack '/server.git'" => "receive-pack",
            _ => return Err(puressh::Error::Protocol("unexpected test Git service")),
        };
        let mut git = git_command(&self.0);
        if service == "upload-pack" {
            git.env("GIT_PROTOCOL", "version=2");
        }
        let mut child = git
            .args([service, "."])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()?;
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
                let len = output.read(&mut buffer)?;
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
        let _ = child.wait()?;
        Ok(())
    }
}

#[test]
fn ssh_strict_host_verification_and_c_git_transport() -> Result {
    for hash in ["sha1", "sha256"] {
        let source = fixture(hash)?;
        git(source.path(), &["clone", "--bare", ".", "server.git"])?;
        let server_git = source.path().join("server.git");
        let listener = TcpListener::bind(("127.0.0.1", 0))?;
        let address = listener.local_addr()?;
        let url = format!("ssh://git@{address}/server.git");
        listener.set_nonblocking(true)?;

        let host = Ed25519HostKey::from_seed([1; 32]);
        let pinned = STANDARD.encode(host.public_blob());
        let changed = STANDARD.encode(Ed25519HostKey::from_seed([2; 32]).public_blob());
        let seed = [3; 32];
        let user = Ed25519HostKey::from_seed(seed);
        let identity = PrivateKey::Ed25519 {
            seed,
            public: user.public_bytes(),
            comment: "rgit loopback test key".into(),
        };
        let private_key = source.path().join("test-key");
        fs::write(&private_key, identity.to_openssh_pem(None)?)?;
        let known_hosts = source.path().join("known_hosts");
        let auth_requests = Arc::new(AtomicUsize::new(0));
        let factory = {
            let count = Arc::clone(&auth_requests);
            let public = user.public_blob();
            move || -> Box<dyn Authenticator> {
                count.fetch_add(1, Ordering::Relaxed);
                Box::new(KeyAuth(public.clone()))
            }
        };
        let service = Arc::new(GitService(server_git.clone()));
        let config = Arc::new(
            Config::new(
                vec![Box::new(host)],
                Arc::new(factory),
                vec!["publickey"],
                service.clone(),
            )
            .with_accept_env(vec!["GIT_PROTOCOL".to_owned()])
            .with_exec_stream_handler(service),
        );
        let stop = Arc::new(AtomicBool::new(false));
        let worker = thread::spawn({
            let stop = Arc::clone(&stop);
            move || {
                while !stop.load(Ordering::Acquire) {
                    match listener.accept() {
                        Ok((socket, _)) => {
                            socket.set_nonblocking(false).unwrap();
                            socket
                                .set_read_timeout(Some(Duration::from_secs(10)))
                                .unwrap();
                            let _ = handle_session(socket, Arc::clone(&config));
                        }
                        Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                            thread::sleep(Duration::from_millis(2));
                        }
                        Err(error) => panic!("SSH fixture listener: {error}"),
                    }
                }
            }
        });

        let outcome = (|| -> Result {
            let target = source.path().join("ssh-clone");
            let options = Options {
                ssh_credential: Some(SshCredential {
                    identity_file: private_key,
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
            assert_eq!(auth_requests.load(Ordering::Relaxed), 0);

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
            Ok(())
        })();
        stop.store(true, Ordering::Release);
        worker.join().unwrap();
        outcome?;
    }
    Ok(())
}
