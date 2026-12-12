//! Real OpenSSH agent and independent Git / ssh-keygen signature oracles.
#![cfg(unix)]

use std::{
    fs,
    os::unix::net::UnixStream,
    path::{Path, PathBuf},
    process::{Child, Command, Output, Stdio},
    time::{Duration, Instant},
};

use crate::{
    lifecycle_support::proc::{DEADLINE, Result, describe, run_within},
    signing_worktree::Fixture,
    support::write_executable,
};

struct Agent {
    child: Child,
    socket: PathBuf,
    _dir: tempfile::TempDir,
}

impl Drop for Agent {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

impl Agent {
    fn start() -> Result<Option<Self>> {
        for tool in ["ssh-agent", "ssh-add", "ssh-keygen"] {
            if let Err(err) = Command::new(tool)
                .arg("-?")
                .env_remove("SSH_AUTH_SOCK")
                .output()
            {
                if err.kind() == std::io::ErrorKind::NotFound {
                    eprintln!("SKIP: {tool} unavailable");
                    return Ok(None);
                }
                return Err(err.into());
            }
        }
        // Keep the socket below macOS's sun_path limit even with a long TMPDIR.
        let dir = tempfile::tempdir_in("/tmp")?;
        let socket = dir.path().join("agent");
        let child = Command::new("ssh-agent")
            .args(["-D", "-a"])
            .arg(&socket)
            .env_remove("SSH_AUTH_SOCK")
            .stdout(Stdio::null())
            .spawn()?;
        let mut agent = Self {
            child,
            socket,
            _dir: dir,
        };
        let start = Instant::now();
        while UnixStream::connect(&agent.socket).is_err() {
            if agent.child.try_wait()?.is_some() || start.elapsed() > Duration::from_secs(5) {
                return Err("test ssh-agent failed to start".into());
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        Ok(Some(agent))
    }

    fn run(&self, f: &Fixture, program: &str, args: &[&str]) -> Result<Output> {
        let output = run_within(
            f.command(program, &f.root)
                .env("SSH_AUTH_SOCK", &self.socket)
                .env("SSH_ASKPASS", f.root.join("askpass"))
                .env("SSH_ASKPASS_REQUIRE", "force")
                .env("DISPLAY", "unused")
                .args(args),
            DEADLINE,
        )?;
        assert!(
            output.status.success(),
            "{program} {args:?}: {}",
            describe(&output)
        );
        Ok(output)
    }
}

fn encrypted_key(f: &Fixture, algorithm: &str, bits: &str) -> Result<String> {
    f.run(
        "ssh-keygen",
        &f.root,
        &[
            "-q",
            "-t",
            algorithm,
            "-b",
            bits,
            "-a",
            "1",
            "-N",
            "fixture-passphrase",
            "-f",
            "id",
        ],
        Some(0),
    )?;
    write_executable(
        &f.root.join("askpass"),
        "#!/bin/sh\necho fixture-passphrase\n",
    )?;
    let public = fs::read_to_string(f.root.join("id.pub"))?;
    fs::write(
        f.root.join("allowed"),
        format!("oracle@example.invalid {public}"),
    )?;
    for (setting, value) in [
        ("gpg.format", "ssh"),
        ("commit.gpgSign", "true"),
        ("tag.gpgSign", "true"),
        ("gpg.ssh.allowedSignersFile", "allowed"),
        ("user.signingKey", "id"),
    ] {
        f.git(&["config", setting, value])?;
    }
    Ok(public)
}

fn cross_verify(f: &Fixture, agent: &Agent, tag: &str, deterministic: bool) -> Result {
    for (kind, name, command) in [
        ("commit", "HEAD", "verify-commit"),
        ("tag", tag, "verify-tag"),
    ] {
        // Neither verifier inherits an agent. Compare their exact unsigned bytes.
        let payload = f.git(&[command, "-v", name])?.stdout;
        assert_eq!(payload, f.rgit(&[command, "-v", name], 0)?.stdout);
        let object = f.git(&["cat-file", kind, name])?.stdout;
        let text = std::str::from_utf8(&object)?;
        let (_, tail) = text
            .split_once("-----BEGIN SSH SIGNATURE-----")
            .ok_or("missing armor")?;
        let (body, _) = tail
            .split_once("-----END SSH SIGNATURE-----")
            .ok_or("missing footer")?;
        let armor = format!(
            "-----BEGIN SSH SIGNATURE-----{}-----END SSH SIGNATURE-----\n",
            body.replace("\n ", "\n")
        );
        fs::write(f.root.join("signature"), &armor)?;
        f.input(
            "ssh-keygen",
            &[
                "-Y",
                "verify",
                "-n",
                "git",
                "-f",
                "allowed",
                "-I",
                "oracle@example.invalid",
                "-s",
                "signature",
            ],
            &payload,
        )?;
        if deterministic {
            fs::write(f.root.join("message"), &payload)?;
            agent.run(
                f,
                "ssh-keygen",
                &["-Y", "sign", "-n", "git", "-f", "oracle.pub", "message"],
            )?;
            assert_eq!(armor.as_bytes(), fs::read(f.root.join("message.sig"))?);
            fs::remove_file(f.root.join("message.sig"))?;
        }
    }
    Ok(())
}

#[test]
fn agent_signs_commits_and_tags_verified_by_git_and_openssh() -> Result {
    let Some(agent) = Agent::start()? else {
        return Ok(());
    };
    for (algorithm, bits, hash, backend) in [
        ("ed25519", "256", "sha1", "files"),
        ("rsa", "2048", "sha256", "reftable"),
        ("ecdsa", "256", "sha1", "reftable"),
    ] {
        let f = Fixture::new(hash, backend)?;
        let public = encrypted_key(&f, algorithm, bits)?;
        agent.run(&f, "ssh-add", &["id"])?;
        fs::write(f.root.join("oracle.pub"), &public)?;
        let literal = format!(
            "key::{}",
            public
                .split_whitespace()
                .take(2)
                .collect::<Vec<_>>()
                .join(" ")
        );
        fs::remove_file(f.root.join("id.pub"))?;
        for (tag, key) in [
            ("encrypted", "id"),
            ("public", "id.pub"),
            ("literal", &literal),
        ] {
            match tag {
                "public" => {
                    fs::remove_file(f.root.join("id"))?;
                    fs::write(f.root.join("id.pub"), &public)?;
                }
                "literal" => fs::remove_file(f.root.join("id.pub"))?,
                _ => {}
            }
            f.git(&["config", "user.signingKey", key])?;
            agent.run(
                &f,
                env!("CARGO_BIN_EXE_rgit"),
                &["commit", "--allow-empty", "-m", tag],
            )?;
            agent.run(&f, env!("CARGO_BIN_EXE_rgit"), &["tag", "-m", tag, tag])?;
            cross_verify(&f, &agent, tag, algorithm != "ecdsa")?;
        }
    }
    Ok(())
}

#[test]
fn unavailable_encrypted_identity_refuses_before_writes() -> Result {
    let Some(agent) = Agent::start()? else {
        return Ok(());
    };
    let other = Fixture::new("sha1", "files")?;
    encrypted_key(&other, "ed25519", "256")?;
    agent.run(&other, "ssh-add", &["id"])?;
    let f = Fixture::new("sha256", "files")?;
    encrypted_key(&f, "ed25519", "256")?;
    fs::write(f.root.join("tracked"), b"modified\n")?;
    let head = f.git(&["rev-parse", "HEAD"])?.stdout;
    let index = fs::read(f.root.join(".git/index"))?;
    let objects = f.git(&["count-objects", "-v"])?.stdout;
    for (socket, reason) in [
        (None, "unset"),
        (Some(Path::new("absent.sock")), "SSH_AUTH_SOCK"),
        (Some(agent.socket.as_path()), "not loaded"),
    ] {
        for args in [
            &["commit", "-a", "-m", "failed"][..],
            &["tag", "-m", "failed", "failed"],
        ] {
            let mut command = f.command(env!("CARGO_BIN_EXE_rgit"), &f.root);
            if let Some(socket) = socket {
                command.env("SSH_AUTH_SOCK", socket);
            }
            let output = run_within(command.args(args), DEADLINE)?;
            assert_eq!(output.status.code(), Some(128), "{}", describe(&output));
            for part in ["encrypted", "ssh-add", "SSH_AUTH_SOCK", reason] {
                assert!(
                    String::from_utf8_lossy(&output.stderr).contains(part),
                    "{}",
                    describe(&output)
                );
            }
        }
        assert_eq!(f.git(&["rev-parse", "HEAD"])?.stdout, head);
        assert!(f.git(&["tag", "--list", "failed"])?.stdout.is_empty());
        assert_eq!(fs::read(f.root.join(".git/index"))?, index);
        assert_eq!(f.git(&["count-objects", "-v"])?.stdout, objects);
    }
    Ok(())
}
