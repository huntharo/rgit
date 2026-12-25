//! Exercise the CLI's SSH process boundary against C Git's remote services.
#![cfg(unix)]

#[allow(unused_imports)]
use crate::lifecycle_support;
#[allow(unused_imports)]
use crate::support;

use std::{
    fs,
    path::{Path, PathBuf},
    process::{Command, Output},
};

use support::{Result, git};

struct Shim {
    root: tempfile::TempDir,
    log: PathBuf,
}

impl Shim {
    fn new() -> Result<Self> {
        let root = tempfile::tempdir()?;
        let log = root.path().join("argv");
        for name in ["ssh", "riser", "custom", "plink", "tortoiseplink", "putty"] {
            let path = root.path().join(name);
            support::write_executable(
                &path,
                r#"#!/bin/sh
printf '%s\000' "${0##*/}" "${GIT_PROTOCOL-unset}" "$@" >> "$SSH_TEST_LOG"
printf '\n' >> "$SSH_TEST_LOG"
for remote do :; done
case "$remote" in
    'git-upload-pack '*|'git-receive-pack '*)
        if [ "${SSH_TEST_STATUS-0}" -ne 0 ]; then
            /bin/sh -c "$remote" || exit $?
            exit "$SSH_TEST_STATUS"
        fi
        exec /bin/sh -c "$remote";;
    *) exit 97;;
esac
"#,
            )?;
        }
        Ok(Self { root, log })
    }

    fn command(&self, dir: &Path) -> Command {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_rgit"));
        cmd.arg("-C")
            .arg(dir)
            .current_dir(self.root.path())
            .env("SSH_TEST_LOG", &self.log)
            .env("GIT_CONFIG_GLOBAL", self.root.path().join("global"))
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env_remove("GIT_CONFIG_COUNT")
            .env_remove("GIT_CONFIG_PARAMETERS")
            .env_remove("GIT_SSH_COMMAND")
            .env_remove("GIT_SSH_VARIANT")
            .env_remove("GIT_SSH")
            .env_remove("GIT_PROXY_COMMAND")
            .env_remove("RGIT_SSH_KEY")
            .env_remove("RGIT_SSH_KNOWN_HOSTS")
            .env_remove("RGIT_SSH");
        cmd
    }

    fn argv(&self) -> Result<Vec<Vec<Vec<u8>>>> {
        let bytes = fs::read(&self.log)?;
        Ok(bytes
            .split(|&byte| byte == b'\n')
            .filter(|line| !line.is_empty())
            .map(|line| {
                line.strip_suffix(&[0])
                    .unwrap_or(line)
                    .split(|&byte| byte == 0)
                    .map(<[u8]>::to_vec)
                    .collect()
            })
            .collect())
    }

    fn path(&self, name: &str) -> PathBuf {
        self.root.path().join(name)
    }
}

fn success(command: &mut Command) -> Result<Output> {
    let result = command.output()?;
    assert!(
        result.status.success(),
        "{command:?}\n{}",
        String::from_utf8_lossy(&result.stderr)
    );
    Ok(result)
}

fn init(path: &Path, hash: &str, refs: &str, bare: bool) -> Result {
    fs::create_dir_all(path)?;
    let mut args = vec![
        "init",
        "-b",
        "main",
        "--object-format",
        hash,
        "--ref-format",
        refs,
    ];
    if bare {
        args.push("--bare");
    }
    git(path, &args)?;
    Ok(())
}

fn commit(path: &Path, contents: &str) -> Result {
    fs::write(path.join("file"), contents)?;
    git(path, &["add", "file"])?;
    git(path, &["commit", "-m", contents])?;
    Ok(())
}

#[test]
fn external_ssh_parity_and_exact_arguments() -> Result {
    for (name, port_args) in [("ssh", vec![]), ("riser", vec!["-p", "2222"])] {
        for hash in ["sha1", "sha256"] {
            for refs in ["files", "reftable"] {
                let shim = Shim::new()?;
                let remote = shim.path("o'ne repo.git");
                let source = shim.path("source");
                let client = shim.path("client");
                init(&remote, hash, refs, true)?;
                init(&source, hash, refs, false)?;
                init(&client, hash, refs, false)?;
                commit(&source, "first")?;
                let remote_path = remote.to_str().ok_or("test path must be UTF-8")?;
                git(&source, &["push", remote_path, "main"])?;
                // SCP paths remain literal. The explicit URL uses percent encoding.
                let digest = |p: &Path, r: &str| git(p, &["rev-parse", r]).map(|o| o.stdout);
                let url = if name == "riser" {
                    format!(
                        "ssh://git@example.test:2222{}",
                        remote_path.replace(' ', "%20")
                    )
                } else {
                    format!("git@example.test:{remote_path}")
                };
                let command = |dir: &Path| {
                    let mut command = shim.command(dir);
                    if name == "riser" {
                        command.env("GIT_SSH", shim.path(name));
                    } else {
                        command.env("RGIT_SSH", shim.path(name));
                    }
                    command
                };
                assert_eq!(
                    success(command(shim.root.path()).args(["ls-remote", &url]))?.stdout,
                    git(&source, &["ls-remote", remote_path])?.stdout
                );
                success(command(shim.root.path()).args(["clone", &url]))?;
                let clone = shim.path("o'ne repo");
                assert_eq!(digest(&clone, "main")?, digest(&source, "main")?);
                assert_eq!(fs::read(clone.join("file"))?, b"first");
                commit(&source, "second")?;
                git(&source, &["push", remote_path, "main"])?;
                git(&client, &["remote", "add", "origin", &url])?;
                success(command(&client).args(["fetch", "origin"]))?;
                assert_eq!(digest(&client, "origin/main")?, digest(&source, "main")?);
                commit(&source, "third")?;
                success(command(&source).args(["push", &url, "main"]))?;
                assert_eq!(digest(&remote, "main")?, digest(&source, "main")?);
                for repo in [&client, &clone, &remote] {
                    git(repo, &["fsck", "--strict"])?;
                }
                // Discovery and transfer share one authenticated session.
                let argv = shim.argv()?;
                assert_eq!(argv.len(), 4);
                for (i, args) in argv.iter().enumerate() {
                    let upload = i != argv.len() - 1;
                    let mut expected = vec![name, if upload { "version=2" } else { "unset" }];
                    if upload {
                        expected.extend(["-o", "SendEnv=GIT_PROTOCOL"]);
                    }
                    expected.extend_from_slice(&port_args);
                    expected.extend(["-T", "--", "git@example.test"]);
                    let service = if upload {
                        "git-upload-pack"
                    } else {
                        "git-receive-pack"
                    };
                    let remote = format!("{service} '{}'", remote_path.replace('\'', "'\\''"));
                    expected.push(&remote);
                    assert_eq!(
                        *args,
                        expected
                            .iter()
                            .map(|arg| arg.as_bytes().to_vec())
                            .collect::<Vec<_>>()
                    );
                }
            }
        }
    }
    Ok(())
}

#[test]
fn refused_destinations_and_rewrites_never_spawn() -> Result {
    let shim = Shim::new()?;
    let repo = shim.path("repo");
    init(&repo, "sha1", "files", false)?;
    let mut corpus = vec![
        "ssh://-host/project",
        "ssh://-user@host/project",
        "-host:project",
        "-user@host:project",
        "user@host:-project",
        "ssh://user@host/%00",
        "ssh://user@host/%0d",
        "ssh://user@host/%0A",
        "ssh://user@host/%",
        "ssh://user@host:0/project",
        "ssh://user@host:65536/project",
        "ssh://user@host:/project",
        "ssh://user@@host/project",
        "ssh://@host/project",
        "ssh://user@host/project?query",
        "user@host:\nproject",
        "user\r@host:project",
        "ssh://user@host/project#fragment",
        "ext::denied",
        "fd::9",
    ]
    .into_iter()
    .map(str::to_owned)
    .collect::<Vec<_>>();
    for byte in *b" \\\t;%$'&" {
        let c = char::from(byte);
        corpus.push(format!("ssh://u{c}ser@host/project"));
        corpus.push(format!("u@ho{c}st:project"));
    }
    for url in corpus {
        let output = shim
            .command(&repo)
            .env("RGIT_SSH", shim.path("ssh"))
            .args(["ls-remote", "--", &url])
            .output()?;
        assert_eq!(output.status.code(), Some(128), "{url:?}");
        assert!(
            String::from_utf8_lossy(&output.stderr).contains("capability refused"),
            "{url:?}"
        );
    }
    for replacement in ["-host:", "ssh://-host/", "ext::denied/", "fd::9/"] {
        git(
            &repo,
            &["config", &format!("url.{replacement}.insteadOf"), "alias/"],
        )?;
        let output = shim
            .command(&repo)
            .env("RGIT_SSH", shim.path("ssh"))
            .args(["fetch", "alias/repo"])
            .output()?;
        assert_eq!(output.status.code(), Some(128));
        git(
            &repo,
            &["config", "--unset", &format!("url.{replacement}.insteadOf")],
        )?;
    }
    assert!(!shim.log.exists());
    Ok(())
}

#[test]
fn external_fetch_crash_preserves_tracking_ref_and_retries() -> Result {
    use lifecycle_support::crash::{expect_abort, with_failpoint};
    for (hash, refs) in [("sha1", "files"), ("sha256", "reftable")] {
        let shim = Shim::new()?;
        let source = shim.path("source");
        let client = shim.path("client");
        init(&source, hash, refs, false)?;
        init(&client, hash, refs, false)?;
        commit(&source, "before")?;
        let url = format!("host:{}", source.display());
        git(&client, &["remote", "add", "origin", &url])?;
        let fetch = || {
            let mut command = shim.command(&client);
            command
                .env("RGIT_SSH", shim.path("ssh"))
                .args(["fetch", "origin"]);
            command
        };
        success(&mut fetch())?;
        let before = git(&client, &["rev-parse", "origin/main"])?.stdout;
        commit(&source, "after")?;
        let mut command = fetch();
        with_failpoint(&mut command, "transport.fetch-before-refs");
        expect_abort(&command.output()?, "transport.fetch-before-refs")?;
        assert_eq!(git(&client, &["rev-parse", "origin/main"])?.stdout, before);
        git(&client, &["fsck", "--strict"])?;
        // This fixture has one writer. Crash leftovers belong to the aborted
        // process and must be removed explicitly before a new writer retries.
        let locks = if refs == "files" {
            &["packed-refs.lock", "refs/remotes/origin/main.lock"][..]
        } else {
            &["reftable/tables.list.lock"][..]
        };
        for lock in locks {
            fs::remove_file(client.join(".git").join(lock))?;
        }

        success(&mut fetch())?;
        assert_eq!(
            git(&client, &["rev-parse", "origin/main"])?.stdout,
            git(&source, &["rev-parse", "main"])?.stdout
        );
        git(&client, &["fsck", "--strict"])?;
    }
    Ok(())
}

#[test]
fn external_child_failure_after_valid_protocol_prevents_publication() -> Result {
    let shim = Shim::new()?;
    let source = shim.path("source");
    init(&source, "sha1", "files", false)?;
    commit(&source, "first")?;
    let output = shim
        .command(shim.root.path())
        .env("RGIT_SSH", shim.path("ssh"))
        .env("SSH_TEST_STATUS", "42")
        .args([
            "clone",
            &format!("host:{}", source.display()),
            "unpublished",
        ])
        .output()?;
    assert_eq!(output.status.code(), Some(128));
    assert!(
        String::from_utf8_lossy(&output.stderr).contains("SSH client exited with exit status: 42")
    );
    assert!(!shim.path("unpublished").exists());
    Ok(())
}

#[test]
fn external_child_failure_prevents_publication_without_a_transfer() -> Result {
    let shim = Shim::new()?;
    let run = |status: &str, dir: &Path, args: &[&str]| {
        shim.command(dir)
            .env("RGIT_SSH", shim.path("ssh"))
            .env("SSH_TEST_STATUS", status)
            .args(args)
            .output()
    };
    let refused = |output: &Output| {
        assert_eq!(output.status.code(), Some(128), "{output:?}");
        assert!(
            String::from_utf8_lossy(&output.stderr)
                .contains("SSH client exited with exit status: 42"),
            "{output:?}"
        );
    };

    let empty = shim.path("empty");
    init(&empty, "sha1", "files", true)?;
    let url = format!("host:{}", empty.display());
    refused(&run("42", shim.root.path(), &["clone", &url, "cloned"])?);
    assert!(!shim.path("cloned").exists());
    let output = run("0", shim.root.path(), &["clone", &url, "cloned"])?;
    assert!(output.status.success(), "{output:?}");

    // The client already holds the whole closure and lacks only the ref.
    for (hash, refs) in [("sha1", "files"), ("sha256", "reftable")] {
        let source = shim.path(&format!("source-{hash}"));
        let client = shim.path(&format!("client-{hash}"));
        init(&source, hash, refs, false)?;
        commit(&source, "first")?;
        init(&client, hash, refs, false)?;
        let path = source.to_str().ok_or("path")?;
        git(&client, &["fetch", path, "main:refs/heads/held"])?;
        git(
            &client,
            &["remote", "add", "origin", &format!("host:{path}")],
        )?;
        let tracking = || git(&client, &["for-each-ref", "refs/remotes"]).map(|out| out.stdout);
        refused(&run("42", &client, &["fetch", "origin"])?);
        assert!(tracking()?.is_empty());
        let output = run("0", &client, &["fetch", "origin"])?;
        assert!(output.status.success(), "{output:?}");
        assert!(!tracking()?.is_empty());
    }
    Ok(())
}

#[test]
fn ownership_and_protected_config_scopes_control_ssh_selection() -> Result {
    let shim = Shim::new()?;
    let repo = shim.path("repo");
    let linked = shim.path("linked");
    init(&repo, "sha1", "files", false)?;
    commit(&repo, "seed")?;
    git(&repo, &["worktree", "add", linked.to_str().ok_or("path")?])?;
    let url = format!("host:{}", repo.display());
    let core = format!("'{}' -F 'config with spaces'", shim.path("ssh").display());
    git(&repo, &["config", "core.sshCommand", &core])?;
    git(&repo, &["config", "safe.directory", "*"])?;
    success(shim.command(&repo).args(["ls-remote", &url]))?;
    assert_eq!(
        shim.argv()?[0][..4],
        [
            b"ssh".as_slice(),
            b"version=2",
            b"-F",
            b"config with spaces"
        ]
    );

    let refused = shim.command(&linked).args(["ls-remote", &url]).output()?;
    assert_eq!(refused.status.code(), Some(128));
    assert!(String::from_utf8_lossy(&refused.stderr).contains("UntrustedRepository"));
    assert_eq!(shim.argv()?.len(), 1);

    let global = shim.path("global");
    fs::write(
        &global,
        format!("[safe]\n directory = {}\n", linked.display()),
    )?;
    success(shim.command(&linked).args(["ls-remote", &url]))?;
    let refused = shim
        .command(&linked)
        .env("GIT_CONFIG_COUNT", "1")
        .env("GIT_CONFIG_KEY_0", "safe.directory")
        .env("GIT_CONFIG_VALUE_0", "")
        .args(["ls-remote", &url])
        .output()?;
    assert_eq!(refused.status.code(), Some(128));
    success(
        shim.command(&linked)
            .env("GIT_CONFIG_COUNT", "2")
            .env("GIT_CONFIG_KEY_0", "safe.directory")
            .env("GIT_CONFIG_VALUE_0", "")
            .env("GIT_CONFIG_KEY_1", "safe.directory")
            .env("GIT_CONFIG_VALUE_1", &linked)
            .args(["ls-remote", &url]),
    )?;

    let cfg = format!(
        "core.sshCommand='{}' -F 'from CLI'",
        shim.path("riser").display()
    );
    success(shim.command(&repo).args(["-c", &cfg, "ls-remote", &url]))?;
    success(
        shim.command(&repo)
            .env(
                "GIT_SSH_COMMAND",
                format!("'{}' -F 'from env'", shim.path("ssh").display()),
            )
            .args(["-c", &cfg, "ls-remote", &url]),
    )?;
    success(
        shim.command(&repo)
            .env("RGIT_SSH", shim.path("riser"))
            .env("GIT_SSH_COMMAND", "unsupported ; command")
            .args(["-c", &cfg, "ls-remote", &url]),
    )?;
    let argv = shim.argv()?;
    assert_eq!(argv[3][0], b"riser");
    assert_eq!(argv[3][3], b"from CLI");
    assert_eq!(argv[4][3], b"from env");
    assert_eq!(argv[5][0], b"riser");
    assert_eq!(argv[5][2], b"-o");

    let invalid = shim
        .command(&repo)
        .env("GIT_SSH_COMMAND", "ssh ; literal")
        .args(["ls-remote", &url])
        .output()?;
    assert_eq!(invalid.status.code(), Some(128));
    assert_eq!(shim.argv()?.len(), 6);
    Ok(())
}

#[test]
fn ssh_program_detection_and_variant_override_match_client_arguments() -> Result {
    let shim = Shim::new()?;
    let remote = shim.path("remote");
    init(&remote, "sha1", "files", false)?;
    commit(&remote, "first")?;
    let url = format!("ssh://git@host:1234{}", remote.display());
    let scp = format!("git@host:{}", remote.display());
    let upload = format!("git-upload-pack '{}'", remote.display());

    for (name, variant, port, options) in [
        ("plink", None, true, vec!["-P", "1234"]),
        ("putty", None, true, vec!["-P", "1234"]),
        ("tortoiseplink", None, true, vec!["-batch", "-P", "1234"]),
        (
            "custom",
            Some("tortoiseplink"),
            true,
            vec!["-batch", "-P", "1234"],
        ),
        ("custom", None, false, vec![]),
        ("ssh", Some("simple"), false, vec![]),
    ] {
        let mut command = shim.command(shim.root.path());
        command.env("GIT_SSH", shim.path(name));
        if let Some(variant) = variant {
            command.env("GIT_SSH_VARIANT", variant);
        }
        success(command.args(["ls-remote", if port { &url } else { &scp }]))?;
        let mut expected = vec![name, "version=2"];
        expected.extend(options);
        expected.extend(["git@host", &upload]);
        let actual = shim.argv()?;
        assert_eq!(
            actual.last().ok_or("missing process entry")?,
            &expected
                .iter()
                .map(|arg| arg.as_bytes().to_vec())
                .collect::<Vec<_>>()
        );
    }

    let refused = shim
        .command(shim.root.path())
        .env("GIT_SSH", shim.path("custom"))
        .args(["ls-remote", &url])
        .output()?;
    assert_eq!(refused.status.code(), Some(128));

    fs::write(
        shim.path("global"),
        format!(
            "[core]\n sshCommand = '{}'\n[ssh]\n variant = ssh\n",
            shim.path("custom").display()
        ),
    )?;
    success(
        shim.command(shim.root.path())
            .env("GIT_SSH", shim.path("plink"))
            .args(["ls-remote", &url]),
    )?;
    let argv = shim.argv()?;
    assert_eq!(argv.len(), 7);
    assert_eq!(argv[6][0], b"custom");
    assert_eq!(argv[6][4], b"-p");

    fs::remove_file(shim.path("global"))?;
    let path = std::env::join_paths(std::iter::once(shim.root.path().to_owned()).chain(
        std::env::split_paths(&std::env::var_os("PATH").unwrap_or_default()),
    ))?;
    success(
        shim.command(shim.root.path())
            .env("PATH", path)
            .args(["ls-remote", &url]),
    )?;
    assert_eq!(shim.argv()?[7][0], b"ssh");
    Ok(())
}

#[test]
fn partial_clone_uses_the_injected_ssh_runner_for_lazy_reads() -> Result {
    let shim = Shim::new()?;
    let source = shim.path("source");
    let client = shim.path("client");
    init(&source, "sha256", "reftable", false)?;
    commit(&source, "lazy SSH bytes")?;
    git(&source, &["config", "uploadpack.allowFilter", "true"])?;
    git(
        &source,
        &["config", "uploadpack.allowAnySHA1InWant", "true"],
    )?;
    let url = format!("git@example.test:{}", source.display());
    let ssh = shim.path("ssh");
    success(shim.command(shim.root.path()).env("RGIT_SSH", &ssh).args([
        "clone",
        "--filter=tree:0",
        "--no-checkout",
        &url,
        "client",
    ]))?;
    let before = shim.argv()?.len();
    assert_eq!(
        success(
            shim.command(&client)
                .env("RGIT_SSH", &ssh)
                .args(["show", "HEAD:file"])
        )?
        .stdout,
        b"lazy SSH bytes",
    );
    assert_eq!(shim.argv()?.len(), before + 2);
    Ok(())
}

#[test]
fn ssh_shallow_options_and_push_options_interoperate_with_c_git() -> Result {
    for (launcher, hash, refs) in [
        ("ssh", "sha1", "files"),
        ("ssh", "sha256", "reftable"),
        ("riser", "sha1", "reftable"),
        ("riser", "sha256", "files"),
    ] {
        let shim = Shim::new()?;
        let source = shim.path("source");
        let server = shim.path("server");
        init(&source, hash, refs, false)?;
        init(&server, hash, refs, true)?;
        for contents in ["one", "two", "three", "four"] {
            commit(&source, contents)?;
        }
        git(
            &source,
            &["push", server.to_str().ok_or("server path")?, "main"],
        )?;
        git(&server, &["config", "receive.advertisePushOptions", "true"])?;
        let url = format!("ssh://git@example.test{}", server.display());
        let command = |dir: &Path| {
            let mut cmd = shim.command(dir);
            cmd.env("GIT_SSH", shim.path(launcher));
            cmd
        };
        success(command(shim.root.path()).args(["ls-remote", "-o", "hello=world", &url]))?;
        success(command(shim.root.path()).args([
            "clone",
            "--depth=1",
            "--ref-format",
            refs,
            "--server-option=hello=world",
            &url,
            "client",
        ]))?;
        let client = shim.path("client");
        success(command(&client).args(["fetch", "--deepen=2", "-o", "hello=world"]))?;
        assert_eq!(
            git(&client, &["rev-list", "--count", "HEAD"])?.stdout,
            b"3\n"
        );
        success(command(&client).args(["fetch", "--unshallow"]))?;
        assert_eq!(
            git(&client, &["rev-list", "HEAD"])?.stdout,
            git(&source, &["rev-list", "HEAD"])?.stdout
        );
        success(command(&client).args(["push", "-o", "hello=world", "origin", "main:other"]))?;
        git(&server, &["fsck", "--strict"])?;
    }
    Ok(())
}
