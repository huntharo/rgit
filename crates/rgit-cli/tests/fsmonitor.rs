//! Exercise fsmonitor fallback through tracked files and independent C Git.

#![cfg(unix)]

#[allow(unused_imports)]
use crate::support;

use std::{
    fs,
    io::{Read, Write},
    os::unix::net::UnixListener,
    path::Path,
    thread,
    time::{Duration, Instant},
};

use support::{Result, git, rgit_subprocess as rgit};

fn fixture() -> Result<tempfile::TempDir> {
    let fixture = tempfile::Builder::new().prefix("rfs-").tempdir_in("/tmp")?;
    let repo = fixture.path();
    git(repo, &["init", "-b", "main"])?;
    fs::create_dir(repo.join("sub"))?;
    fs::write(repo.join("sub/a"), b"original\n")?;
    git(repo, &["add", "sub/a"])?;
    git(repo, &["commit", "-m", "original"])?;
    fs::write(repo.join("sub/a"), b"modified\n")?;
    Ok(fixture)
}

fn check(repo: &Path, args: &[&str], want: &[u8]) -> Result {
    let result = rgit(repo, args)?;
    assert!(result.status.success(), "{args:?}: {result:?}");
    assert_eq!(result.stdout, want);
    Ok(())
}

// upstream=t7527
#[test]
fn daemon_framing_timeouts_and_unavailability_keep_status_and_diff_complete() -> Result {
    let fixture = fixture()?;
    let repo = fixture.path();
    let status = git(repo, &["status", "--porcelain", "-uno"])?.stdout;
    let diff = git(repo, &["diff", "--name-only"])?.stdout;
    git(repo, &["config", "core.fsmonitor", "true"])?;
    check(repo, &["status", "--porcelain", "-uno"], &status)?;
    for (name, args, want) in [
        (
            "status",
            &["status", "--porcelain", "-uno"][..],
            status.as_slice(),
        ),
        ("diff", &["diff", "--name-only"][..], diff.as_slice()),
    ] {
        for (reply, slow) in [
            (&b"000anext\0s0008ub/\x000000"[..], false),
            (&b"000enext\0sub/\0"[..], false),
            (&b"000bnext\0/\x000000"[..], false),
            (&b"0012next\0sub/a\x000000"[..], false),
            (&b"000dnext\0sub/a\x000000"[..], true),
        ] {
            let socket = repo.join(".git/fsmonitor--daemon.ipc");
            let listener = UnixListener::bind(&socket)?;
            listener.set_nonblocking(true)?;
            let server = thread::spawn(move || -> std::io::Result<()> {
                let end = Instant::now() + Duration::from_secs(3);
                let mut stream = loop {
                    match listener.accept() {
                        Ok((stream, _)) => break stream,
                        Err(error)
                            if error.kind() == std::io::ErrorKind::Interrupted
                                && Instant::now() < end =>
                        {
                            continue;
                        }
                        Err(error)
                            if error.kind() == std::io::ErrorKind::WouldBlock
                                && Instant::now() < end =>
                        {
                            thread::sleep(Duration::from_millis(2));
                        }
                        Err(error) => return Err(error),
                    }
                };
                stream.set_nonblocking(false)?;
                stream.set_read_timeout(Some(Duration::from_secs(2)))?;
                let mut request = [0; 9];
                stream.read_exact(&mut request)?;
                assert_eq!(&request, b"000500000", "{name}");
                if slow {
                    // Feed a complete prefix then hold the payload past the client's deadline.
                    stream.write_all(&reply[..4])?;
                    // read_exact retries interrupted reads. A single byte
                    // would mean the client sent data instead of closing.
                    assert!(matches!(
                        stream.read_exact(&mut [0]),
                        Err(error) if error.kind() == std::io::ErrorKind::UnexpectedEof
                    ));
                } else {
                    stream.write_all(reply)?;
                }
                Ok(())
            });
            let result = check(repo, args, want);
            server
                .join()
                .map_err(|_| "mock fsmonitor daemon panicked")??;
            result?;
            fs::remove_file(socket)?;
        }
    }
    Ok(())
}

#[test]
fn hook_versions_run_through_the_cli_and_malformed_output_falls_back() -> Result {
    let fixture = fixture()?;
    let repo = fixture.path();
    let expected = git(repo, &["status", "--porcelain", "-uno"])?.stdout;
    git(
        repo,
        &["config", "core.fsmonitor", "./.git/hooks/fsmonitor-test"],
    )?;
    let path = repo.join(".git/hooks/fsmonitor-test");
    support::write_executable(&path, b"#!/bin/sh\nprintf '%s %s' \"$1\" \"$2\" > .git/hook-args\ncase \"$1\" in\n 1) printf 'sub/a\\000' ;;\n 2) printf 'token\\000sub/a' ;;\nesac\n")?;
    for version in ["1", "2"] {
        git(repo, &["config", "core.fsmonitorHookVersion", version])?;
        check(repo, &["status", "--porcelain", "-uno"], &expected)?;
        assert_eq!(
            fs::read_to_string(repo.join(".git/hook-args"))?,
            format!("{version} 0")
        );
    }
    Ok(())
}

#[test]
fn untrusted_git_pointer_does_not_start_fsmonitor_hook() -> Result {
    let fixture = fixture()?;
    let repo = fixture.path();
    let expected = git(repo, &["status", "--porcelain", "-uno"])?.stdout;
    let hook = repo.join("hook-test");
    support::write_executable(
        &hook,
        b"#!/bin/sh\nprintf reached > hook-ran\nprintf '\\000'\n",
    )?;
    git(repo, &["config", "core.fsmonitor", "./hook-test"])?;
    fs::rename(repo.join(".git"), repo.join("separate-gitdir"))?;
    fs::write(repo.join(".git"), b"gitdir: separate-gitdir\n")?;
    check(repo, &["status", "--porcelain", "-uno"], &expected)?;
    assert!(!repo.join("hook-ran").exists());
    Ok(())
}
