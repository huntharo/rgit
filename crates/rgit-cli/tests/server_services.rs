//! Independent Git peers exercise the service entry points on real repositories.
#![cfg(unix)]

#[allow(unused_imports)]
use crate::support;

use std::{
    fs,
    io::{self, Read, Write},
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
    process::{Command, Output, Stdio},
};

use support::{Result, git, git_command};

const RGIT: &str = env!("CARGO_BIN_EXE_rgit");

fn rgit(root: &Path) -> Command {
    let command = git_command(root);
    let mut rgit = Command::new(RGIT);
    for (key, value) in command.get_envs() {
        if let Some(value) = value {
            rgit.env(key, value);
        } else {
            rgit.env_remove(key);
        }
    }
    // Repository-specific executable config is controlled by these fixtures.
    rgit.current_dir(root)
        .env_remove("GIT_CONFIG_COUNT")
        .env_remove("GIT_SSH")
        .env_remove("GIT_SSH_COMMAND")
        .env_remove("GIT_SSH_VARIANT")
        .env_remove("RGIT_SSH")
        .env_remove("RGIT_SSH_KEY")
        .env_remove("GIT_NAMESPACE");
    rgit
}

fn ok(command: &mut Command) -> Result<Output> {
    let output = command.output()?;
    assert!(
        output.status.success(),
        "{command:?}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    Ok(output)
}

fn send(command: &mut Command, input: &[u8]) -> Result<Output> {
    let mut child = command
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    child
        .stdin
        .take()
        .ok_or("missing test input stream")?
        .write_all(input)?;
    Ok(child.wait_with_output()?)
}

fn write_executable(path: &Path, script: &str) -> Result {
    support::write_executable(path, script)
}

fn init(root: &Path, hash: &str, backend: &str, name: &str, bare: bool) -> Result<bool> {
    let mut cmd = git_command(root);
    cmd.args(["init", "-b", "main", &format!("--object-format={hash}")]);
    if backend != "files" {
        cmd.arg(format!("--ref-format={backend}"));
    }
    if bare {
        cmd.arg("--bare");
    }
    let result = cmd.arg(name).output()?;
    if result.status.success() {
        Ok(true)
    } else if backend == "reftable"
        && String::from_utf8_lossy(&result.stderr).contains("unknown option")
    {
        eprintln!("SKIP: C Git lacks reftable on this host");
        Ok(false)
    } else {
        Err(format!("git init: {}", String::from_utf8_lossy(&result.stderr)).into())
    }
}

fn commit(source: &Path, bytes: &[u8], message: &str) -> Result {
    fs::write(source.join("story.txt"), bytes)?;
    git(source, &["add", "story.txt"])?;
    git(source, &["commit", "-m", message])?;
    Ok(())
}

fn ssh_shim(root: &Path) -> Result<PathBuf> {
    let path = root.join("ssh");
    write_executable(
        &path,
        r#"#!/bin/sh
for last do :; done
case "$last" in
    'git-upload-pack '*|'git-receive-pack '*)
        service=${last%% *}
        suffix=${last#* }
        eval "set -- $suffix"
        exec "$SERVER_RGIT" "${service#git-}" "$@";;
    'git-upload-archive '*)
        exec /bin/sh -c "$last";;
    'rgit upload-archive '*)
        suffix=${last#rgit upload-archive }
        eval "set -- $suffix"
        exec "$SERVER_RGIT" upload-archive "$@";;
    *) exit 97;;
esac
"#,
    )?;
    Ok(path)
}

// upstream=t5702
#[test]
fn git_and_rgit_clients_transfer_across_versions_hashes_and_ref_backends() -> Result {
    let root = tempfile::tempdir()?;
    let ssh = ssh_shim(root.path())?;
    for hash in ["sha1", "sha256"] {
        for backend in ["files", "reftable"] {
            let case = root.path().join(format!("{hash}-{backend}"));
            fs::create_dir(&case)?;
            if !init(&case, hash, backend, "source", false)? {
                continue;
            }
            let source = case.join("source");
            commit(&source, b"first\n", "first")?;
            commit(&source, b"second\n", "second")?;
            git(&source, &["tag", "-a", "mark", "-m", "mark", "HEAD"])?;
            git(&source, &["config", "uploadpack.allowFilter", "true"])?;
            let expected = git(&source, &["rev-parse", "HEAD"])?.stdout;
            for version in ["0", "1", "2"] {
                let local = case.join(format!("git-v{version}"));
                ok(git_command(&case)
                    .args([
                        "-c",
                        &format!("protocol.version={version}"),
                        "clone",
                        "--no-local",
                        "--depth=1",
                        &format!("--upload-pack={RGIT} upload-pack"),
                    ])
                    .arg(source.as_path())
                    .arg(&local))?;
                assert_eq!(git(&local, &["rev-parse", "HEAD"])?.stdout, expected);
                assert_eq!(
                    git(&local, &["rev-list", "--count", "HEAD"])?.stdout,
                    b"1\n"
                );
            }
            let shallow_client = case.join("git-v2");
            commit(
                &shallow_client,
                b"shallow child\n",
                "push from a shallow peer",
            )?;
            ok(git_command(&shallow_client)
                .args(["push", &format!("--receive-pack={RGIT} receive-pack")])
                .arg(&source)
                .arg("HEAD:refs/heads/shallow-child"))?;
            assert_eq!(
                git(&source, &["rev-parse", "shallow-child"])?.stdout,
                git(&shallow_client, &["rev-parse", "HEAD"])?.stdout,
            );
            let url = format!("ssh://localhost{}", source.display());
            let rgit_cmd = |cwd: &Path| {
                let mut cmd = rgit(cwd);
                cmd.env("RGIT_SSH", &ssh).env("SERVER_RGIT", RGIT);
                cmd
            };
            let client = case.join("rgit-client");
            ok(rgit_cmd(&case)
                .args(["clone", "--filter=blob:none", "--no-checkout", &url])
                .arg(&client))?;
            assert_eq!(git(&client, &["rev-parse", "HEAD"])?.stdout, expected);
            commit(&source, b"third\n", "third")?;
            ok(rgit_cmd(&client).args(["fetch", "origin"]))?;
            assert_eq!(
                git(&client, &["rev-parse", "origin/main"])?.stdout,
                git(&source, &["rev-parse", "HEAD"])?.stdout
            );
            init(&case, hash, backend, "target", true)?;
            let target = case.join("target");
            let target_url = format!("ssh://localhost{}", target.display());
            ok(rgit_cmd(&source).args(["push", &target_url, "main"]))?;
            assert_eq!(
                git(&target, &["rev-parse", "HEAD"])?.stdout,
                git(&source, &["rev-parse", "HEAD"])?.stdout
            );
            git(&target, &["fsck", "--strict"])?;
        }
    }
    Ok(())
}

#[test]
fn receive_hooks_and_atomic_policy_preserve_refs() -> Result {
    for hash in ["sha1", "sha256"] {
        for backend in ["files", "reftable"] {
            let root = tempfile::tempdir()?;
            if !init(root.path(), hash, backend, "server", true)? {
                continue;
            }
            let target = root.path().join("server");
            init(root.path(), hash, "files", "source", false)?;
            let source = root.path().join("source");
            commit(&source, b"old", "old")?;
            git(&target, &["config", "receive.advertisePushOptions", "true"])?;
            git(&target, &["config", "receive.denyNonFastForwards", "true"])?;
            let pre = target.join("hooks/pre-receive");
            let update = target.join("hooks/update");
            let post = target.join("hooks/post-receive");
            write_executable(
                &pre,
                "#!/bin/sh\ncat >pre.log\ntest \"$GIT_PUSH_OPTION_0\" = audit && test -d \"$GIT_QUARANTINE_PATH/pack\"\n",
            )?;
            write_executable(&update, "#!/bin/sh\ntest \"$1\" != refs/heads/denied\n")?;
            write_executable(&post, "#!/bin/sh\ncat >post.log\n")?;
            let push = |extra: &[&str]| {
                let mut cmd = git_command(&source);
                cmd.args([
                    "push",
                    "--push-option=audit",
                    &format!("--receive-pack={RGIT} receive-pack"),
                ])
                .args(extra)
                .arg(&target);
                cmd
            };
            ok(push(&[]).arg("HEAD:refs/heads/main"))?;
            commit(&source, b"updated", "update a loose ref in an atomic batch")?;
            let old = git(&source, &["rev-parse", "HEAD"])?.stdout;
            ok(push(&["--atomic"]).args(["HEAD:refs/heads/main", "HEAD:refs/heads/other"]))?;
            assert_eq!(
                fs::read(target.join("pre.log"))?,
                fs::read(target.join("post.log"))?
            );
            commit(&source, b"new", "new")?;
            let refusal = push(&["--atomic"])
                .args(["HEAD:refs/heads/main", "HEAD:refs/heads/denied"])
                .output()?;
            assert!(!refusal.status.success());
            assert!(
                String::from_utf8_lossy(&refusal.stderr).contains("hook declined"),
                "{refusal:?}"
            );
            assert_eq!(git(&target, &["rev-parse", "refs/heads/main"])?.stdout, old);
            assert_eq!(
                git(&target, &["rev-parse", "refs/heads/other"])?.stdout,
                old
            );
            assert!(
                !git_command(&target)
                    .args(["show-ref", "--verify", "refs/heads/denied"])
                    .output()?
                    .status
                    .success()
            );
            assert!(
                !fs::read_dir(target.join("objects"))?.any(|entry| entry.is_ok_and(|e| e
                    .file_name()
                    .to_string_lossy()
                    .starts_with(".rgit-quarantine-")))
            );
        }
    }
    Ok(())
}

#[test]
fn empty_service_and_receive_policy_match_c_git() -> Result {
    for hash in ["sha1", "sha256"] {
        for backend in ["files", "reftable"] {
            let fixture = tempfile::tempdir()?;
            let root = fixture.path();
            if !init(root, hash, backend, "source", false)? {
                continue;
            }
            let source = root.join("source");
            for (server, target) in [(false, "git-target"), (true, "rgit-target")] {
                init(root, hash, backend, target, false)?;
                let destination = root.join(target);
                let empty = format!("{target}-empty");
                let mut clone = git_command(root);
                clone.args(["clone", "--no-local", "--no-checkout"]);
                if server {
                    clone.arg(format!("--upload-pack={RGIT} upload-pack"));
                }
                ok(clone.args([target, &empty]))?;
                let empty = root.join(empty);
                assert_eq!(
                    git(&empty, &["symbolic-ref", "HEAD"])?.stdout,
                    b"refs/heads/main\n"
                );
                assert!(
                    git_command(&empty)
                        .arg("show-ref")
                        .output()?
                        .stdout
                        .is_empty()
                );
                let mut fetch = git_command(&empty);
                fetch.arg("fetch");
                if server {
                    fetch.arg(format!("--upload-pack={RGIT} upload-pack"));
                }
                ok(fetch.arg("origin"))?;
                let push = |args: &[&str]| {
                    let mut cmd = git_command(&source);
                    cmd.args(["push", "--atomic", "--porcelain"]);
                    if server {
                        cmd.arg(format!("--receive-pack={RGIT} receive-pack"));
                    }
                    cmd.arg(&destination).args(args);
                    cmd
                };
                if !server {
                    commit(&source, b"first", "first")?;
                    git(&source, &["branch", "old"])?;
                    commit(&source, b"second", "second")?;
                }
                ok(&mut push(&["HEAD:topic"]))?;
                git(
                    &destination,
                    &["config", "receive.denyCurrentBranch", "refuse"],
                )?;
                git(
                    &destination,
                    &["config", "receive.denyNonFastForwards", "true"],
                )?;
                git(&destination, &["config", "receive.denyDeletes", "true"])?;
                let old = git(&destination, &["show-ref"])?.stdout;
                for blocked in ["HEAD:main", "+old:topic", ":topic"] {
                    let result = push(&["HEAD:allowed", blocked]).output()?;
                    assert!(
                        !result.status.success(),
                        "{hash}/{backend}/{target}/{blocked}"
                    );
                    assert_eq!(git(&destination, &["show-ref"])?.stdout, old);
                }
                git(&destination, &["fsck", "--full", "--strict"])?;
            }
        }
    }
    Ok(())
}

#[test]
fn service_advertisements_and_pack_io_scale_with_refs_and_objects() -> Result {
    use rgit_core::transport::server::{self, Protocol, ServiceMode};

    fn packet(out: &mut Vec<u8>, data: &[u8]) -> io::Result<()> {
        write!(out, "{:04x}", data.len() + 4)?;
        out.write_all(data)
    }

    #[derive(Default)]
    struct CountedOutput {
        bytes: Vec<u8>,
        writes: usize,
    }
    impl Write for CountedOutput {
        fn write(&mut self, input: &[u8]) -> io::Result<usize> {
            self.writes += 1;
            self.bytes.write(input)
        }
        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }
    struct FragmentedInput<'a> {
        remaining: &'a [u8],
        consumed: usize,
        reads: usize,
    }
    impl Read for FragmentedInput<'_> {
        fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
            self.reads += 1;
            let limit = out.len().min(7);
            let read = self.remaining.read(&mut out[..limit])?;
            self.consumed += read;
            Ok(read)
        }
    }

    let fixture = tempfile::tempdir()?;
    let mut observations = Vec::new();
    for count in [8, 16, 32] {
        let case = fixture.path().join(count.to_string());
        fs::create_dir(&case)?;
        init(&case, "sha1", "files", "source", false)?;
        init(&case, "sha1", "files", "target", true)?;
        let source = case.join("source");
        let target = case.join("target");
        for index in 0..count {
            let payload: Vec<_> = (0..1024u32)
                .map(|offset| {
                    let word = offset.wrapping_mul(2_654_435_761).rotate_left(index);
                    (word ^ (word >> 11) ^ (word >> 19)) as u8
                })
                .collect();
            fs::write(source.join(format!("blob-{index:03}")), payload)?;
        }
        git(&source, &["add", "."])?;
        git(&source, &["commit", "-m", "scaling fixture"])?;
        let tip = String::from_utf8(git(&source, &["rev-parse", "HEAD"])?.stdout)?;
        let tip = tip.trim_end();
        let mut commands = Vec::new();
        for index in 0..count {
            writeln!(commands, "create refs/heads/ref-{index:03} {tip}")?;
        }
        assert!(
            send(
                git_command(&source).args(["update-ref", "--stdin"]),
                &commands
            )?
            .status
            .success()
        );
        let origin = server::open(&source)?;
        let mut upload_advertisement = CountedOutput::default();
        let mut receive_advertisement = CountedOutput::default();
        server::upload_pack(
            &origin,
            Protocol::V0,
            ServiceMode::Advertise,
            &mut io::empty(),
            &mut upload_advertisement,
        )?;
        server::receive_pack(
            &origin,
            Protocol::V0,
            ServiceMode::Advertise,
            None,
            &mut io::empty(),
            &mut receive_advertisement,
        )?;

        let mut want = Vec::new();
        packet(&mut want, format!("want {tip} ofs-delta\n").as_bytes())?;
        want.extend_from_slice(b"0000");
        packet(&mut want, b"done\n")?;
        let mut download = CountedOutput::default();
        server::upload_pack(
            &origin,
            Protocol::V0,
            ServiceMode::Stateless,
            &mut want.as_slice(),
            &mut download,
        )?;
        let pack = download
            .bytes
            .strip_prefix(b"0008NAK\n")
            .ok_or("legacy pack response")?;
        assert!(pack.starts_with(b"PACK"));
        assert_eq!(u32::from_be_bytes(pack[8..12].try_into()?), count + 2);
        assert_eq!(download.writes, 2, "one NAK and one pack");

        let mut push = Vec::new();
        let zero = "0".repeat(tip.len());
        packet(
            &mut push,
            format!("{zero} {tip} refs/heads/main\0report-status\n").as_bytes(),
        )?;
        push.extend_from_slice(b"0000");
        push.extend_from_slice(pack);
        let mut input = FragmentedInput {
            remaining: &push,
            consumed: 0,
            reads: 0,
        };
        let mut status = Vec::new();
        server::receive_pack(
            &server::open(&target)?,
            Protocol::V0,
            ServiceMode::Stateless,
            None,
            &mut input,
            &mut status,
        )?;
        assert!(
            status
                .windows(b"ok refs/heads/main".len())
                .any(|w| w == b"ok refs/heads/main")
        );
        assert_eq!(input.consumed, push.len());
        assert_eq!(
            git(&target, &["rev-parse", "HEAD"])?.stdout,
            format!("{tip}\n").as_bytes()
        );
        git(&target, &["fsck", "--strict"])?;
        observations.push((
            upload_advertisement.writes,
            receive_advertisement.writes,
            input.reads,
        ));
    }
    let [(u1, r1, p1), (u2, r2, p2), (u4, r4, p4)] = observations.as_slice() else {
        return Err("expected three scaling observations".into());
    };
    assert_eq!(u2 - u1, 8);
    assert_eq!(u4 - u2, 16);
    assert_eq!(r2 - r1, 8);
    assert_eq!(r4 - r2, 16);
    assert!(*p1 < *p2 && *p2 < *p4 && *p4 <= 5 * p1, "{observations:?}");
    Ok(())
}

#[test]
fn remote_archive_interoperates_in_both_directions() -> Result {
    let root = tempfile::tempdir()?;
    let repo = root.path().join("repo");
    init(root.path(), "sha1", "files", "repo", false)?;
    commit(&repo, b"story\n", "archive")?;
    let expected = git(&repo, &["archive", "--format=tar", "HEAD"])?.stdout;
    let ssh = ssh_shim(root.path())?;
    let archive = ok(rgit(root.path()).env("RGIT_SSH", &ssh).args([
        "archive",
        &format!("--remote=ssh://localhost{}", repo.display()),
        "--exec=git-upload-archive",
        "HEAD",
    ]))?;
    assert_eq!(archive.stdout, expected);
    let native_ssh = ok(rgit(root.path())
        .env("RGIT_SSH", &ssh)
        .env("SERVER_RGIT", RGIT)
        .args([
            "archive",
            &format!("--remote=ssh://localhost{}", repo.display()),
            "--exec=rgit upload-archive",
            "HEAD",
        ]))?;
    let qualified = format!("file://{}", repo.display());
    let bytes =
        ok(rgit(root.path()).args(["archive", &format!("--remote={qualified}"), "HEAD"]))?.stdout;
    let git_to_rgit = git(
        root.path(),
        &[
            "archive",
            &format!("--remote={qualified}"),
            &format!("--exec={RGIT} upload-archive"),
            "HEAD",
        ],
    )?
    .stdout;
    assert_eq!(bytes, git_to_rgit);
    assert_eq!(bytes, native_ssh.stdout);
    assert!(
        bytes
            .windows(b"story\n".len())
            .any(|window| window == b"story\n")
    );
    let archive = "remote.zip";
    let cgit_archive = ok(rgit(root.path()).env("RGIT_SSH", &ssh).args([
        "archive",
        &format!("--remote=ssh://localhost{}", repo.display()),
        "--exec=git-upload-archive",
        "--format=zip",
        "HEAD",
    ]))?;
    let native_archive = git(
        root.path(),
        &[
            "archive",
            &format!("--remote={qualified}"),
            &format!("--exec={RGIT} upload-archive"),
            "--format=zip",
            "HEAD",
        ],
    )?;
    for bytes in [cgit_archive.stdout, native_archive.stdout] {
        fs::write(root.path().join(archive), bytes)?;
        let decoded = ok(Command::new("python3").current_dir(root.path()).args([
            "-c", "import sys,zipfile; sys.stdout.buffer.write(zipfile.ZipFile(sys.argv[1]).read('story.txt'))",
            archive,
        ]))?;
        assert_eq!(decoded.stdout, b"story\n");
    }
    let refused = git_command(root.path())
        .args([
            "archive",
            &format!("--remote={qualified}"),
            &format!("--exec={RGIT} upload-archive"),
            "HEAD~0",
        ])
        .output()?;
    assert!(!refused.status.success());
    for exec in [
        "-option",
        "archive\ninvalid",
        "archive;false",
        "eval",
        "rgit upload-archive extra",
    ] {
        let refused = rgit(root.path())
            .env("RGIT_SSH", &ssh)
            .args([
                "archive",
                &format!("--remote=ssh://localhost{}", repo.display()),
                &format!("--exec={exec}"),
                "HEAD",
            ])
            .output()?;
        assert!(!refused.status.success());
    }
    Ok(())
}

#[test]
fn credential_store_and_cache_exchange_records_with_git() -> Result {
    let root = tempfile::tempdir()?;
    let root = root.path();
    let record = b"protocol=https\nhost=example.test:8443\npath=one/two+~ !%\nusername=a !@%:/+~_.-\npassword=hello=/@#? !~\n\n";
    let query = b"protocol=https\nhost=example.test:8443\n\n";
    let reply = b"username=a !@%:/+~_.-\npassword=hello=/@#? !~\n";
    assert!(
        send(
            rgit(root).args(["credential-store", "--file=ours", "store"]),
            record
        )?
        .status
        .success()
    );
    assert!(
        send(
            git_command(root).args(["credential-store", "--file=git", "store"]),
            record
        )?
        .status
        .success()
    );
    assert_eq!(fs::read(root.join("ours"))?, fs::read(root.join("git"))?);
    assert_eq!(
        fs::metadata(root.join("ours"))?.permissions().mode() & 0o777,
        0o600
    );
    assert_eq!(
        send(
            rgit(root).args(["credential-store", "--file=git", "get"]),
            query
        )?
        .stdout,
        reply
    );
    assert_eq!(
        send(
            git_command(root).args(["credential-store", "--file=ours", "get"]),
            query
        )?
        .stdout,
        reply
    );
    let fill = send(
        rgit(root).args([
            "-c",
            "credential.helper=store --file=ours",
            "credential",
            "fill",
        ]),
        query,
    )?;
    assert!(fill.status.success(), "{fill:?}");
    assert!(fill.stdout.ends_with(reply));
    for bad in [
        b"protocol=https\nhost=example.test\npassword=private\rsecret\n".as_slice(),
        b"url=https://alice:private%0asecret@example.test\n",
        b"url=https://example.test/%00secret\n",
        b"protocol=https\nhost=example.test\n\npassword=private\n",
    ] {
        let result = send(
            rgit(root).args(["credential-store", "--file=ours", "store"]),
            bad,
        )?;
        assert!(!result.status.success());
        assert!(result.stdout.is_empty());
        let stderr = String::from_utf8(result.stderr)?;
        assert!(!stderr.contains("secret") && !stderr.contains("private"));
    }

    for ours in [true, false] {
        let directory = root.join(if ours { "rgit-cache" } else { "git-cache" });
        let socket = directory.join("socket");
        let option = format!("--socket={}", socket.display());
        let client = |rgit_client| {
            if rgit_client {
                rgit(root)
            } else {
                git_command(root)
            }
        };
        let stored = send(
            client(ours).args(["credential-cache", &option, "store"]),
            record,
        )?;
        assert!(stored.status.success(), "{stored:?}");
        assert_eq!(
            fs::metadata(&directory)?.permissions().mode() & 0o777,
            0o700
        );
        if ours {
            assert_eq!(fs::metadata(&socket)?.permissions().mode() & 0o777, 0o600);
        }
        let found = send(
            client(!ours).args(["credential-cache", &option, "get"]),
            query,
        )?;
        let exit = send(
            client(!ours).args(["credential-cache", &option, "exit"]),
            b"",
        )?;
        assert!(exit.status.success(), "{exit:?}");
        assert!(found.stdout.ends_with(reply), "{found:?}");
    }
    Ok(())
}

/// Start a client and send its whole request without waiting for it.
/// Racing clients must be spawned from one thread: macOS cannot create a
/// close-on-exec pipe atomically, so a parallel spawn could leak a client's
/// pipe into the daemon and leave its reader waiting for the daemon.
fn start_client(command: &mut Command, input: &str) -> Result<std::process::Child> {
    let mut child = command
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    // A client may legitimately exit before reading its input.
    let _ = child
        .stdin
        .take()
        .ok_or("stdin")?
        .write_all(input.as_bytes());
    Ok(child)
}

/// Repeat whole daemon lifetimes. C Git's daemon closes as soon as it has
/// answered, which macOS reports to a late `shutdown` as `ENOTCONN`. Racing
/// first stores must also agree on one daemon.
#[test]
fn credential_cache_survives_racing_clients_and_daemon_exits() -> Result {
    let rounds = std::env::var("RGIT_CREDENTIAL_CACHE_ROUNDS")
        .ok()
        .and_then(|value| value.parse().ok())
        .unwrap_or(4);
    let root = tempfile::tempdir()?;
    let root = root.path();
    let host = |i: usize| format!("protocol=https\nhost=h{i}.test\n");
    for round in 0..rounds {
        for ours in [true, false] {
            let socket = root.join(format!("{ours}-{round}")).join("socket");
            let option = format!("--socket={}", socket.display());
            let start = |rgit_client: bool, action: &str, input: &str| {
                let mut command = if rgit_client {
                    rgit(root)
                } else {
                    git_command(root)
                };
                command.args(["credential-cache", &option, action]);
                start_client(&mut command, input)
            };
            let finish = |child: std::process::Child| -> Result<Vec<u8>> {
                let output = child.wait_with_output()?;
                assert!(
                    output.status.success(),
                    "round {round} ours {ours}: {output:?}"
                );
                Ok(output.stdout)
            };
            let mut stores = Vec::new();
            for i in 0..4 {
                let record = format!("{}username=u{i}\npassword=p{i}\n\n", host(i));
                let store = start(ours, "store", &record)?;
                if ours {
                    stores.push(store);
                } else {
                    finish(store)?;
                }
            }
            for store in stores {
                finish(store)?;
            }
            for i in 0..4 {
                let found = finish(start(true, "get", &format!("{}\n", host(i)))?)?;
                let reply = format!("username=u{i}\npassword=p{i}\n");
                assert!(
                    found.ends_with(reply.as_bytes()),
                    "round {round} ours {ours} client {i}: {found:?}"
                );
            }
            finish(start(true, "erase", &format!("{}\n", host(0)))?)?;
            // Readers racing an exit see a reply or a miss, never an error.
            let mut readers = Vec::new();
            for i in 1..4 {
                readers.push(start(true, "get", &format!("{}\n", host(i)))?);
            }
            finish(start(true, "exit", "")?)?;
            for reader in readers {
                finish(reader)?;
            }
        }
    }
    Ok(())
}

#[test]
fn credential_store_duplicates_and_invalid_lines_match_c_git() -> Result {
    let fixture = tempfile::tempdir()?;
    let root = fixture.path();
    let initial = b"https://u:first@example.test/p\ninvalid record\nhttps://u:second@example.test/p\nhttps://x:keep@other.test\n\n";
    fs::write(root.join("git"), initial)?;
    fs::write(root.join("ours"), initial)?;
    let selector = b"protocol=https\nhost=example.test\npath=p\nusername=u\n";
    let replacement = [selector.as_slice(), b"password=updated\n"].concat();
    for (action, record) in [
        ("get", selector.as_slice()),
        ("store", replacement.as_slice()),
        ("get", selector.as_slice()),
        ("erase", selector.as_slice()),
        ("get", selector.as_slice()),
    ] {
        let record = [record, b"\n"].concat();
        let reference = send(
            git_command(root).args(["credential-store", "--file=git", action]),
            &record,
        )?;
        let actual = send(
            rgit(root).args(["credential-store", "--file=ours", action]),
            &record,
        )?;
        assert!(reference.status.success() && actual.status.success());
        assert_eq!(actual.stdout, reference.stdout);
        assert_eq!(fs::read(root.join("ours"))?, fs::read(root.join("git"))?);
    }
    Ok(())
}

#[test]
fn receive_failpoint_refusal_releases_locks_and_retries() -> Result {
    for hash in ["sha1", "sha256"] {
        for backend in ["files", "reftable"] {
            let root = tempfile::tempdir()?;
            if !init(root.path(), hash, backend, "target", true)? {
                continue;
            }
            init(root.path(), hash, "files", "source", false)?;
            let source = root.path().join("source");
            let target = root.path().join("target");
            commit(&source, b"object before refs\n", "push transaction")?;
            for (point, indexed) in [
                ("transport.pack-before-index", false),
                ("transport.push-before-refs", true),
            ] {
                let name = if indexed {
                    "after-index"
                } else {
                    "before-index"
                };
                init(root.path(), hash, backend, name, true)?;
                let crash_target = root.path().join(name);
                let output = git_command(&source)
                    .args([
                        "push",
                        "--atomic",
                        &format!("--receive-pack={RGIT} receive-pack"),
                    ])
                    .arg(&crash_target)
                    .args(["HEAD:main", "HEAD:other"])
                    .env("RGIT_FAILPOINT", format!("{point}:abort"))
                    .output()?;
                assert!(!output.status.success(), "{point}: {output:?}");
                assert!(
                    git_command(&crash_target)
                        .arg("show-ref")
                        .output()?
                        .stdout
                        .is_empty()
                );
                let tip = String::from_utf8(git(&source, &["rev-parse", "HEAD"])?.stdout)?;
                let available = git_command(&crash_target)
                    .args(["cat-file", "-e", tip.trim_end()])
                    .output()?;
                assert_eq!(available.status.success(), indexed, "{point}");
                git(&crash_target, &["fsck", "--full", "--strict"])?;
            }
            let push = || {
                let mut cmd = git_command(&source);
                cmd.args([
                    "push",
                    "--atomic",
                    &format!("--receive-pack={RGIT} receive-pack"),
                ])
                .arg(&target)
                .args(["HEAD:main", "HEAD:other"]);
                cmd
            };
            for point in [
                "transport.pack-validated",
                "transport.refs-locked",
                "transport.push-before-refs",
            ] {
                let refused = push()
                    .env("RGIT_FAILPOINT", format!("{point}:error"))
                    .output()?;
                assert!(!refused.status.success(), "{point}: {refused:?}");
                let refs = git_command(&target).args(["show-ref"]).output()?;
                assert!(!refs.status.success() && refs.stdout.is_empty());
                let pending = fs::read_dir(target.join("objects"))?;
                assert!(!pending.flatten().any(|entry| {
                    entry
                        .file_name()
                        .to_string_lossy()
                        .starts_with(".rgit-quarantine-")
                }));
                fn no_locks(dir: &Path) -> Result {
                    for entry in fs::read_dir(dir)? {
                        let entry = entry?;
                        assert!(
                            !entry.file_name().to_string_lossy().ends_with(".lock"),
                            "{:?}",
                            entry.path()
                        );
                        if entry.file_type()?.is_dir() {
                            no_locks(&entry.path())?;
                        }
                    }
                    Ok(())
                }
                no_locks(&target)?;
            }
            let crash = push()
                .env("RGIT_FAILPOINT", "transport.receive-before-stage")
                .output()?;
            assert!(!crash.status.success(), "{crash:?}");
            assert!(
                git_command(&target)
                    .args(["show-ref"])
                    .output()?
                    .stdout
                    .is_empty()
            );
            assert!(!target.join("HEAD.lock").exists());
            assert!(!target.join("packed-refs.lock").exists());
            let crash = push()
                .env("RGIT_FAILPOINT", "transport.receive-after-publish")
                .output()?;
            assert!(!crash.status.success(), "{crash:?}");
            let expected = git(&source, &["rev-parse", "HEAD"])?.stdout;
            for name in ["refs/heads/main", "refs/heads/other"] {
                assert_eq!(git(&target, &["rev-parse", name])?.stdout, expected);
            }
            assert!(!target.join("HEAD.lock").exists());
            assert!(!target.join("packed-refs.lock").exists());
            assert!(!target.join("reftable/tables.list.lock").exists());
            ok(&mut push())?;
            if backend == "files" {
                commit(&source, b"loose\n", "create a loose update")?;
                ok(git_command(&source)
                    .args(["push", &format!("--receive-pack={RGIT} receive-pack")])
                    .arg(&target)
                    .arg("HEAD:main"))?;
                let before = git(&target, &["show-ref"])?.stdout;
                commit(
                    &source,
                    b"atomic\n",
                    "atomic update after normalizing loose refs",
                )?;
                let refused = push()
                    .env("RGIT_FAILPOINT", "transport.atomic-packed-prepared:error")
                    .output()?;
                assert!(!refused.status.success(), "{refused:?}");
                assert_eq!(git(&target, &["show-ref"])?.stdout, before);
                ok(&mut push())?;
            }
            git(&target, &["fsck", "--strict"])?;
        }
    }
    Ok(())
}

#[test]
fn receive_update_instead_matches_checkout_and_refuses_dirty_state() -> Result {
    let root = tempfile::tempdir()?;
    for hash in ["sha1", "sha256"] {
        for backend in ["files", "reftable"] {
            let case = root.path().join(format!("{hash}-{backend}"));
            fs::create_dir(&case)?;
            if !init(&case, hash, backend, "target", false)? {
                continue;
            }
            let target = case.join("target");
            commit(&target, b"before\n", "seed")?;
            let source = case.join("source");
            git(&case, &["clone", "--no-local", "target", "source"])?;
            commit(&source, b"after!\n", "incoming")?;
            let push = || {
                let mut cmd = git_command(&source);
                cmd.args([
                    "push",
                    &format!("--receive-pack={RGIT} receive-pack"),
                    "origin",
                    "HEAD:main",
                ]);
                cmd
            };
            assert!(!push().output()?.status.success());
            git(
                &target,
                &["config", "receive.denyCurrentBranch", "updateInstead"],
            )?;
            fs::write(target.join("story.txt"), b"dirt!\n")?;
            assert!(!push().output()?.status.success());
            assert_eq!(fs::read(target.join("story.txt"))?, b"dirt!\n");
            git(&target, &["checkout", "--", "story.txt"])?;
            ok(&mut push())?;
            assert_eq!(fs::read(target.join("story.txt"))?, b"after!\n");
            assert!(git(&target, &["status", "--porcelain"])?.stdout.is_empty());
            assert_eq!(
                git(&target, &["rev-parse", "HEAD"])?.stdout,
                git(&source, &["rev-parse", "HEAD"])?.stdout
            );
        }
    }
    Ok(())
}

#[cfg(target_os = "macos")]
#[test]
fn native_apfs_receive_checkout_preserves_live_and_unmapped_changes() -> Result {
    let root = tempfile::tempdir()?;
    let volume = ok(Command::new("df").arg("-P").arg(root.path()))?;
    let volume = String::from_utf8(volume.stdout)?;
    let device = volume
        .lines()
        .nth(1)
        .and_then(|line| line.split_whitespace().next())
        .ok_or("missing APFS fixture volume")?;
    let disk = Command::new("/usr/sbin/diskutil")
        .args(["info", "-plist", device])
        .output()?;
    if !disk.status.success() || !String::from_utf8(disk.stdout)?.contains("<string>apfs</string>")
    {
        eprintln!("SKIP: native receive checkout fixture is on a non-APFS volume");
        return Ok(());
    }
    const SCRIPT: &str = r#"
import mmap, os, pathlib, subprocess, sys

source, target, phase, server, old = sys.argv[1:]
path = pathlib.Path(target, 'story.txt')
meta = path.stat()
with path.open('r+b') as file:
    mapped = mmap.mmap(file.fileno(), 0)
mapped[:5] = b'dirty'
os.utime(path, ns=(meta.st_atime_ns, meta.st_mtime_ns))
if phase == 'final-unmap':
    mapped.close()
result = subprocess.run(['git', '-C', source, 'push', '--receive-pack=' + server + ' receive-pack',
                         'origin', 'HEAD:main'], capture_output=True, timeout=30)
assert result.returncode != 0 and b'dirty' in result.stderr, result
tip = subprocess.check_output(['git', '-C', target, 'rev-parse', 'HEAD']).decode().strip()
assert tip == old, (tip, old)
assert path.read_bytes() == b'dirty\n'
if not mapped.closed:
    mapped.close()
"#;
    for hash in ["sha1", "sha256"] {
        for backend in ["files", "reftable"] {
            for phase in ["live", "final-unmap"] {
                let case = root.path().join(format!("{hash}-{backend}-{phase}"));
                fs::create_dir(&case)?;
                if !init(&case, hash, backend, "target", false)? {
                    continue;
                }
                let target = case.join("target");
                commit(&target, b"clean\n", "seed")?;
                let old = String::from_utf8(git(&target, &["rev-parse", "HEAD"])?.stdout)?;
                git(
                    &target,
                    &["config", "receive.denyCurrentBranch", "updateInstead"],
                )?;
                let source = case.join("source");
                git(&case, &["clone", "target", "source"])?;
                commit(&source, b"fresh\n", "incoming")?;
                ok(Command::new("python3")
                    .args(["-c", SCRIPT])
                    .arg(&source)
                    .arg(&target)
                    .args([phase, RGIT, old.trim()])
                    .env("GIT_CONFIG_NOSYSTEM", "1")
                    .env("GIT_CONFIG_GLOBAL", case.join("no-global-config"))
                    .env_remove("GIT_CONFIG_PARAMETERS")
                    .env_remove("GIT_CONFIG_COUNT")
                    .env_remove("GIT_NAMESPACE"))?;
                eprintln!("PASS APFS receive checkout {hash}/{backend}/{phase}");
            }
        }
    }
    Ok(())
}
