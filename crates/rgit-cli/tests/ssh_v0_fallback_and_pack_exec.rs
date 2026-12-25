//! Loopback SSH services, including a server that discards SendEnv.
#![cfg(unix)]

use crate::support::{Result, fixture, git, write_executable};
use std::{
    fs,
    path::Path,
    process::{Command, Output},
};

struct Loopback {
    root: tempfile::TempDir,
    url: String,
}

impl Loopback {
    fn new(hash: &str, version: u8) -> Result<Self> {
        let root = fixture(hash)?;
        let dir = root.path();
        git(dir, &["clone", "--bare", ".", "up's repo.git"])?;
        let url = format!("ssh://git@example.test{}/up's%20repo.git", dir.display());
        write_executable(
            &dir.join("ssh"),
            format!(
                r#"#!/bin/sh
for remote do :; done
printf '%s\n' "$remote" >> "$TEST_ROOT/commands"
unset GIT_PROTOCOL
if [ {version} = 1 ]; then export GIT_PROTOCOL=version=1; fi
if [ -f "$TEST_ROOT/v2-once" ]; then
    rm "$TEST_ROOT/v2-once"
    export GIT_PROTOCOL=version=2
fi
if [ -f "$TEST_ROOT/advertisement" ]; then
    [ -s "$TEST_ROOT/advertisement" ] || exit 0
    cat "$TEST_ROOT/advertisement"
    # Wait for the first client packet. Discovery ends at its flush.
    prefix=$(dd bs=1 count=4 2>/dev/null)
    if [ "$prefix" != 0000 ] && [ -n "$prefix" ]; then
        while IFS= read -r line; do
            case "$line" in *0009done) break;; esac
        done
        cat "$TEST_ROOT/response"
    fi
    exit 0
fi
export GIT_TRACE_PACKET="$TEST_ROOT/trace"
exec /bin/sh -c "$remote"
"#
            ),
        )?;
        Ok(Self { root, url })
    }

    fn run(&self, dir: &Path, args: &[&str]) -> Result<Output> {
        let root = self.root.path();
        Ok(Command::new(env!("CARGO_BIN_EXE_rgit"))
            .current_dir(dir)
            .env("TEST_ROOT", root)
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", root.join("no-global-config"))
            .env_remove("GIT_CONFIG_COUNT")
            .env_remove("GIT_CONFIG_PARAMETERS")
            .env_remove("GIT_SSH_COMMAND")
            .env_remove("GIT_SSH_VARIANT")
            .env_remove("GIT_SSH")
            .env_remove("RGIT_SSH_KEY")
            .env_remove("RGIT_SSH_KNOWN_HOSTS")
            .env_remove("RGIT_SSH")
            .args([
                "-c",
                &format!("core.sshCommand='{}'", root.join("ssh").display()),
            ])
            .args(args)
            .output()?)
    }

    fn ok(&self, dir: &Path, args: &[&str]) -> Result<Vec<u8>> {
        let result = self.run(dir, args)?;
        assert!(
            result.status.success(),
            "{args:?} {}",
            String::from_utf8_lossy(&result.stderr)
        );
        Ok(result.stdout)
    }

    fn advance(&self) -> Result {
        let root = self.root.path();
        git(root, &["commit", "--allow-empty", "-m", "next"])?;
        git(root, &["tag", "-a", "v2", "-m", "new tag"])?;
        git(root, &["push", "up's repo.git", "main", "v2"])?;
        Ok(())
    }
}

#[test]
fn legacy_discovery_and_incremental_fetch_match_git() -> Result {
    for hash in ["sha1", "sha256"] {
        for version in [0, 1] {
            let ssh = Loopback::new(hash, version)?;
            let root = ssh.root.path();
            let expected = git(root, &["ls-remote", "--symref", "./up's repo.git"])?;
            assert_eq!(
                ssh.ok(root, &["ls-remote", "--symref", &ssh.url])?,
                expected.stdout
            );
            let backend = if version == 0 { "files" } else { "reftable" };
            ssh.ok(
                root,
                &["clone", "--ref-format", backend, &ssh.url, "client"],
            )?;
            let client = root.join("client");
            assert_eq!(
                git(&client, &["symbolic-ref", "HEAD"])?.stdout,
                b"refs/heads/main\n"
            );
            let old = git(root, &["rev-parse", "HEAD"])?.stdout;
            assert_eq!(git(&client, &["rev-parse", "v1^{}"])?.stdout, old);
            ssh.advance()?;
            ssh.ok(&client, &["fetch", "origin"])?;
            for name in ["refs/remotes/origin/main", "v2^{}"] {
                assert_eq!(
                    git(&client, &["rev-parse", name])?.stdout,
                    git(root, &["rev-parse", "HEAD"])?.stdout
                );
            }
            git(&client, &["fsck", "--strict"])?;
            let trace = fs::read_to_string(root.join("trace"))?;
            let old = std::str::from_utf8(&old)?.trim();
            assert!(trace.contains(&format!("have {old}")), "{trace}");
            assert!(trace.contains(&format!("ACK {old}")), "{trace}");
            assert!(!trace.contains("want-ref "));
        }
    }
    Ok(())
}

#[test]
fn empty_and_v2_only_requests_are_distinct() -> Result {
    for hash in ["sha1", "sha256"] {
        let ssh = Loopback::new(hash, 0)?;
        let root = ssh.root.path();
        git(
            root,
            &["init", "--bare", "--object-format", hash, "empty.git"],
        )?;
        let empty = format!("git@example.test:{}/empty.git", root.display());
        assert!(ssh.ok(root, &["ls-remote", &empty])?.is_empty());
        ssh.ok(root, &["clone", &empty, "client"])?;
        assert_eq!(
            git(&root.join("client"), &["rev-parse", "--show-object-format"])?.stdout,
            format!("{hash}\n").as_bytes()
        );
        let upload = format!("{} upload-pack", env!("CARGO_BIN_EXE_rgit"));
        ssh.ok(root, &["clone", "-u", &upload, &empty, "native-empty"])?;
        assert_eq!(
            git(
                &root.join("native-empty"),
                &["rev-parse", "--show-object-format"]
            )?
            .stdout,
            format!("{hash}\n").as_bytes()
        );
        for (option, message) in [
            ("--depth=1", "protocol v2"),
            ("--filter=blob:none", "v2 fetch filter"),
            ("--server-option=test", "server options"),
        ] {
            let result = ssh.run(root, &["clone", option, &ssh.url, "refused"])?;
            assert!(!result.status.success());
            let error = String::from_utf8_lossy(&result.stderr);
            assert!(error.contains(message), "{error}");
            assert!(!root.join("refused").exists());
        }
    }
    Ok(())
}

// A later session can lose ref-in-want, and the fetch must then stop. The
// session tests in rgit-core cover that. A v2 clone does not open one.
#[test]
fn v2_clone_fetches_on_the_session_that_offered_ref_in_want() -> Result {
    let ssh = Loopback::new("sha1", 0)?;
    let root = ssh.root.path();
    git(
        &root.join("up's repo.git"),
        &["config", "uploadpack.allowRefInWant", "true"],
    )?;
    fs::write(root.join("v2-once"), b"")?;
    ssh.ok(root, &["clone", &ssh.url, "client"])?;
    let commands = fs::read_to_string(root.join("commands"))?;
    assert_eq!(commands.lines().count(), 1, "{commands}");
    assert!(fs::read_to_string(root.join("trace"))?.contains("want-ref refs/heads/main"));
    git(&root.join("client"), &["fsck", "--strict"])?;
    Ok(())
}

#[test]
fn remote_service_overrides_interoperate_with_git_and_rgit() -> Result {
    let ssh = Loopback::new("sha256", 0)?;
    let root = ssh.root.path();
    let bin = root.join("remote tools");
    fs::create_dir(&bin)?;
    std::os::unix::fs::symlink(env!("CARGO_BIN_EXE_rgit"), bin.join("rgit"))?;
    let upload = format!("{}/rgit upload-pack", bin.display());
    let receive = format!("{}/rgit receive-pack", bin.display());
    let expected = git(root, &["ls-remote", "./up's repo.git"])?.stdout;
    assert_eq!(
        ssh.ok(root, &["ls-remote", "-u", &upload, &ssh.url])?,
        expected
    );
    ssh.ok(
        root,
        &[
            "clone",
            &format!("--upload-pack={upload}"),
            &ssh.url,
            "client",
        ],
    )?;
    let client = root.join("client");
    git(&client, &["config", "remote.origin.uploadpack", &upload])?;
    git(&client, &["config", "remote.origin.receivepack", &receive])?;
    ssh.advance()?;
    ssh.ok(&client, &["fetch", "--tags", "origin"])?;
    assert_eq!(
        git(&client, &["rev-parse", "origin/main"])?.stdout,
        git(root, &["rev-parse", "HEAD"])?.stdout
    );
    ssh.ok(
        &client,
        &[
            "push",
            &format!("--receive-pack={receive}"),
            "origin",
            "main:refs/heads/by-flag",
        ],
    )?;
    ssh.ok(&client, &["push", "origin", "main:refs/heads/by-config"])?;
    ssh.ok(&client, &["fetch", "-u", "git-upload-pack", "origin"])?;
    ssh.ok(
        &client,
        &[
            "push",
            "--receive-pack=git-receive-pack",
            "origin",
            "main:refs/heads/by-git",
        ],
    )?;
    let upstream = root.join("up's repo.git");
    for name in ["by-flag", "by-config", "by-git"] {
        assert_eq!(
            git(&upstream, &["rev-parse", name])?.stdout,
            git(&client, &["rev-parse", "HEAD"])?.stdout
        );
    }
    git(&upstream, &["fsck", "--strict"])?;
    let commands = fs::read_to_string(root.join("commands"))?;
    assert_eq!(
        commands.matches("rgit' receive-pack ").count(),
        2,
        "{commands}"
    );
    assert!(
        commands.matches("rgit' upload-pack ").count() >= 5,
        "{commands}"
    );
    assert!(commands.contains("git-receive-pack "));
    assert!(commands.contains("git-upload-pack "));
    Ok(())
}

#[test]
fn service_overrides_are_scoped_literal_words() -> Result {
    let ssh = Loopback::new("sha1", 0)?;
    let root = ssh.root.path();
    git(root, &["remote", "add", "peer", &ssh.url])?;
    for bad in [
        "",
        "-x",
        "sh",
        "git-upload-pack; exit",
        "rgit upload-pack --strict",
        "rgit receive-pack",
        "rgit\nupload-pack",
        "rgit $(id)",
        "git-upload-pack'",
    ] {
        let result = ssh.run(
            root,
            &["ls-remote", &format!("--upload-pack={bad}"), "peer"],
        )?;
        assert!(!result.status.success(), "{bad:?}");
    }
    git(
        root,
        &[
            "config",
            "remote.peer.uploadpack",
            "rgit upload-pack --flag",
        ],
    )?;
    assert!(!ssh.run(root, &["fetch", "peer"])?.status.success());
    assert!(
        !ssh.run(
            root,
            &["push", "--receive-pack=rgit upload-pack", "peer", "main"]
        )?
        .status
        .success()
    );
    assert!(
        !ssh.run(root, &["ls-remote", "-u", "git-upload-pack", "."])?
            .status
            .success()
    );
    let separate = root.join("separate");
    git(root, &["init", "--separate-git-dir=metadata", "separate"])?;
    git(&separate, &["remote", "add", "peer", &ssh.url])?;
    git(
        &separate,
        &["config", "remote.peer.uploadpack", "git-upload-pack"],
    )?;
    git(&separate, &["config", "safe.directory", "*"])?;
    let rejected = ssh.run(&separate, &["-c", "safe.directory=", "ls-remote", "peer"])?;
    assert!(
        String::from_utf8_lossy(&rejected.stderr).contains("UntrustedRepository"),
        "{rejected:?}"
    );
    assert!(!root.join("commands").exists());
    ssh.ok(
        root,
        &[
            "-c",
            "remote.peer.uploadpack=git-upload-pack",
            "ls-remote",
            "peer",
        ],
    )?;
    ssh.ok(root, &["ls-remote", "-u", "git-upload-pack", "peer"])?;
    Ok(())
}

fn packet(line: &[u8]) -> Vec<u8> {
    [format!("{:04x}", line.len() + 4).as_bytes(), line].concat()
}

#[test]
fn raw_pack_and_malformed_responses_preserve_quarantine() -> Result {
    let ssh = Loopback::new("sha1", 0)?;
    let root = ssh.root.path();
    let oid = String::from_utf8(git(root, &["rev-parse", "HEAD"])?.stdout)?;
    let oid = oid.trim();
    let ad = |caps: &str| {
        [
            packet(format!("{oid} HEAD\0symref=HEAD:refs/heads/main {caps}\n").as_bytes()),
            packet(format!("{oid} refs/heads/main\n").as_bytes()),
            b"0000".to_vec(),
        ]
        .concat()
    };
    for malformed in [
        ad("object-format=sha256"),
        ad("object-format=sha1 object-format=sha1"),
        ad("symref=HEAD:refs/heads/main"),
        Vec::new(),
        b"zzzz".to_vec(),
        b"0001".to_vec(),
    ] {
        fs::write(root.join("advertisement"), malformed)?;
        assert!(!ssh.run(root, &["ls-remote", &ssh.url])?.status.success());
    }
    fs::write(root.join("advertisement"), ad("object-format=sha1"))?;
    let pack = git(root, &["pack-objects", "--all", "--stdout"])?.stdout;
    let mut response = packet(b"NAK\n");
    response.extend_from_slice(&pack);
    fs::write(root.join("response"), &response)?;
    ssh.ok(root, &["clone", &ssh.url, "raw"])?;
    git(&root.join("raw"), &["fsck", "--strict"])?;
    response.pop();
    git(root, &["init", "-b", "main", "destination"])?;
    let dest = root.join("destination");
    git(&dest, &["remote", "add", "origin", &ssh.url])?;
    for (caps, bytes) in [
        ("", response),
        (
            "",
            [packet(format!("ACK {oid}\n").as_bytes()), pack].concat(),
        ),
        (
            "side-band-64k",
            [packet(b"NAK\n"), packet(b"\x03failed"), b"0000".to_vec()].concat(),
        ),
        (
            "side-band-64k",
            [packet(b"NAK\n"), packet(b"\x04PACK"), b"0000".to_vec()].concat(),
        ),
    ] {
        fs::write(root.join("advertisement"), ad(caps))?;
        fs::write(root.join("response"), bytes)?;
        assert!(!ssh.run(&dest, &["fetch", "origin"])?.status.success());
        assert!(git(&dest, &["for-each-ref"])?.stdout.is_empty());
        assert!(!dest.join(".git/FETCH_HEAD").exists());
        assert!(
            fs::read_dir(dest.join(".git/objects/pack"))?
                .next()
                .is_none()
        );
    }
    Ok(())
}
