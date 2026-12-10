//! Independent Git peers exercise the service entry points on real repositories.
#![cfg(unix)]

#[allow(dead_code)]
mod support;

use std::{
    fs,
    io::Write,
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
    fs::write(path, script)?;
    fs::set_permissions(path, fs::Permissions::from_mode(0o700))?;
    Ok(())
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
