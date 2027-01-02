//! Wave 25 Lane 4 (`PWR-1362` / `W25-D`) CLI end-to-end differential parity
//! and `--features failpoints` crash-recovery tests against black-box C Git:
//! - Dual-hash (SHA-1 & SHA-256) and files/reftable parity for `blame`,
//!   `count-objects -v`, `pack-objects --use-bitmap-index`, and
//!   `multi-pack-index write --bitmap`
//! - Smart HTTP v2 `clone` and `clone --no-checkout` over split-write loopback
//!   server asserting single discovery GET and full `git fsck --strict` parity
//! - Failpoint recovery for `multi-pack-index write --bitmap` and `blame`
#![forbid(unsafe_code)]

use crate::support::{Result, git, git_command};
use std::{
    fs,
    io::{BufRead, BufReader, Read, Write},
    net::TcpListener,
    path::{Path, PathBuf},
    process::{Command, Stdio},
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
    thread,
    time::Duration,
};

fn rgit(root: &Path, args: &[&str]) -> Result<std::process::Output> {
    Ok(Command::new(env!("CARGO_BIN_EXE_rgit"))
        .current_dir(root)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .args(args)
        .output()?)
}

fn git_ok(root: &Path, args: &[&str]) -> Result<Vec<u8>> {
    let out = git(root, args)?;
    assert!(
        out.status.success(),
        "git {args:?} failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    Ok(out.stdout)
}

fn rgit_ok(root: &Path, args: &[&str]) -> Result<Vec<u8>> {
    let out = rgit(root, args)?;
    assert!(
        out.status.success(),
        "rgit {args:?} failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    Ok(out.stdout)
}

fn fast_import(root: &Path, stream: &str) -> Result {
    let mut child = git_command(root)
        .args(["fast-import", "--quiet"])
        .stdin(Stdio::piped())
        .spawn()?;
    {
        let stdin = child.stdin.as_mut().ok_or("stdin")?;
        stdin.write_all(stream.as_bytes())?;
    }
    assert!(child.wait()?.success());
    Ok(())
}

#[test]
fn cli_blame_count_objects_and_bitmap_pack_objects_dual_hash_parity() -> Result {
    for hash in ["sha1", "sha256"] {
        for backend in ["files", "reftable"] {
            let dir = tempfile::tempdir()?;
            let root = dir.path();
            let mut init = vec!["init", "-q", "-b", "main", "--object-format", hash];
            if backend == "reftable" {
                init.extend(["--ref-format", "reftable"]);
            }
            git_ok(root, &init)?;
            git_ok(root, &["config", "user.name", "Wave25"])?;
            git_ok(root, &["config", "user.email", "w25@example.invalid"])?;
            git_ok(root, &["config", "gc.auto", "0"])?;
            git_ok(root, &["config", "maintenance.auto", "false"])?;

            let mut stream = String::new();
            let mut lines: Vec<String> = (0..24).map(|i| format!("line-{i}\n")).collect();
            for i in 0..96usize {
                let mark = i + 1;
                let ts = 1_700_000_000 + (i as u64) * 60;
                stream.push_str(&format!(
                    "commit refs/heads/main\nmark :{mark}\nauthor W25 <w25@e.invalid> {ts} +0000\ncommitter W25 <w25@e.invalid> {ts} +0000\ndata 6\nc{i:04}\n"
                ));
                if i > 0 {
                    stream.push_str(&format!("from :{i}\n"));
                }
                if i % 4 == 0 {
                    lines[(i / 4) % 24] = format!("rev-{i}-line\n");
                    let body: String = lines.concat();
                    stream.push_str(&format!(
                        "M 100644 inline Cargo.toml\ndata {}\n{body}",
                        body.len()
                    ));
                } else {
                    let body = format!("side-{i}\n");
                    stream.push_str(&format!(
                        "M 100644 inline side.txt\ndata {}\n{body}",
                        body.len()
                    ));
                }
            }
            stream.push_str("done\n");
            fast_import(root, &stream)?;
            git_ok(root, &["checkout", "-q", "main"])?;
            git_ok(root, &["repack", "-adbq"])?;
            git_ok(
                root,
                &["commit-graph", "write", "--reachable", "--changed-paths"],
            )?;

            // 1. Blame exact parity (human, --porcelain, -L).
            for args in [
                &["blame", "Cargo.toml"][..],
                &["blame", "--porcelain", "Cargo.toml"][..],
                &["blame", "-L", "3,14", "Cargo.toml"][..],
            ] {
                let expected = git_ok(root, args)?;
                let actual = rgit_ok(root, args)?;
                assert_eq!(
                    actual, expected,
                    "blame mismatch ({hash}/{backend}, args={args:?})"
                );
            }

            // 2. count-objects -v parity (with empty shard dirs + loose + garbage).
            for b in 0..36u8 {
                fs::create_dir_all(root.join(format!(".git/objects/{b:02x}")))?;
            }
            fs::write(root.join(".git/objects/pack/stray.junk"), b"junk")?;
            assert_eq!(
                rgit_ok(root, &["count-objects", "-v"])?,
                git_ok(root, &["count-objects", "-v"])?,
                "count-objects -v mismatch ({hash}/{backend})"
            );
            fs::remove_file(root.join(".git/objects/pack/stray.junk"))?;

            // 3. Single-pack bitmap pack-objects (REF_DELTA, OFS_DELTA, blob:none) validated by C Git.
            for extra in [
                &["--stdout", "--revs", "--all", "--use-bitmap-index", "-q"][..],
                &[
                    "--stdout",
                    "--revs",
                    "--all",
                    "--use-bitmap-index",
                    "--delta-base-offset",
                    "-q",
                ][..],
                &["--stdout", "--revs", "--all", "--filter=blob:none", "-q"][..],
            ] {
                let mut cmd_args = vec!["pack-objects"];
                cmd_args.extend_from_slice(extra);
                let pack_bytes = rgit_ok(root, &cmd_args)?;
                assert!(pack_bytes.starts_with(b"PACK\0\0\0\x02"));
                let check_dir = tempfile::tempdir()?;
                git_ok(
                    check_dir.path(),
                    &["init", "-q", "--bare", "--object-format", hash],
                )?;
                let is_filtered = extra.contains(&"--filter=blob:none");
                let idx_args: &[&str] = if is_filtered {
                    &["index-pack", "--stdin"]
                } else {
                    &["index-pack", "--strict", "--stdin"]
                };
                let mut idx = git_command(check_dir.path())
                    .args(idx_args)
                    .stdin(Stdio::piped())
                    .stdout(Stdio::piped())
                    .stderr(Stdio::piped())
                    .spawn()?;
                idx.stdin.as_mut().ok_or("stdin")?.write_all(&pack_bytes)?;
                let out = idx.wait_with_output()?;
                assert!(
                    out.status.success(),
                    "git {idx_args:?} rejected rgit pack ({hash}/{backend}, {extra:?}): {}",
                    String::from_utf8_lossy(&out.stderr)
                );
                let git_pack = git_ok(root, &cmd_args)?;
                assert_eq!(
                    &pack_bytes[8..12],
                    &git_pack[8..12],
                    "pack object count mismatch ({hash}/{backend}, {extra:?})"
                );
            }

            // 4. Multi-pack MIDX + bitmap write/reuse parity.
            for p in 0..3 {
                fs::write(root.join(format!("p{p}.txt")), format!("multi-{p}\n"))?;
                git_ok(root, &["add", "."])?;
                git_ok(root, &["commit", "-qm", &format!("p{p}")])?;
                git_ok(root, &["repack", "-dq"])?;
            }
            git_ok(root, &["multi-pack-index", "write", "--bitmap"])?;
            rgit_ok(root, &["multi-pack-index", "write", "--bitmap"])?;
            git_ok(root, &["multi-pack-index", "verify"])?;
            git_ok(root, &["fsck", "--strict"])?;
        }
    }
    Ok(())
}

struct CliSmartHttpServer {
    url: String,
    gets: Arc<AtomicUsize>,
    stop: Arc<AtomicBool>,
    handle: Option<thread::JoinHandle<()>>,
}

impl CliSmartHttpServer {
    fn start(repo: PathBuf) -> Result<Self> {
        let listener = TcpListener::bind("127.0.0.1:0")?;
        let addr = listener.local_addr()?;
        listener.set_nonblocking(true)?;
        let gets = Arc::new(AtomicUsize::new(0));
        let stop = Arc::new(AtomicBool::new(false));
        let g = Arc::clone(&gets);
        let s = Arc::clone(&stop);
        let handle = thread::spawn(move || {
            while !s.load(Ordering::Relaxed) {
                match listener.accept() {
                    Ok((stream, _)) => {
                        let repo = repo.clone();
                        let g = Arc::clone(&g);
                        thread::spawn(move || {
                            let _ = serve_cli_http(stream, &repo, &g);
                        });
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(1));
                    }
                    Err(_) => break,
                }
            }
        });
        Ok(Self {
            url: format!("http://{addr}/repo.git"),
            gets,
            stop,
            handle: Some(handle),
        })
    }
}

impl Drop for CliSmartHttpServer {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

fn serve_cli_http(
    stream: std::net::TcpStream,
    repo: &Path,
    gets: &AtomicUsize,
) -> std::io::Result<()> {
    // Accepted sockets inherit non-blocking mode from the listener on macOS/Windows.
    stream.set_nonblocking(false)?;
    stream.set_read_timeout(Some(Duration::from_secs(10)))?;
    stream.set_write_timeout(Some(Duration::from_secs(10)))?;
    let mut writer = stream.try_clone()?;
    let mut reader = BufReader::new(stream);
    loop {
        let mut req_line = String::new();
        if reader.read_line(&mut req_line)? == 0 {
            return Ok(());
        }
        let mut parts = req_line.split_whitespace();
        let Some(method) = parts.next() else {
            return Ok(());
        };
        let Some(path) = parts.next() else {
            return Ok(());
        };
        let mut len = 0usize;
        let mut proto = None;
        loop {
            let mut line = String::new();
            if reader.read_line(&mut line)? == 0 {
                return Ok(());
            }
            let t = line.trim_end_matches(['\r', '\n']);
            if t.is_empty() {
                break;
            }
            if let Some((k, v)) = t.split_once(':') {
                if k.eq_ignore_ascii_case("content-length") {
                    len = v.trim().parse().unwrap_or(0);
                } else if k.eq_ignore_ascii_case("git-protocol") {
                    proto = Some(v.trim().to_owned());
                }
            }
        }
        let mut body = vec![0u8; len];
        if len > 0 {
            reader.read_exact(&mut body)?;
        }
        if method == "GET" && path.contains("service=git-upload-pack") {
            gets.fetch_add(1, Ordering::Relaxed);
            let mut cmd = git_command(repo);
            if let Some(p) = &proto {
                cmd.env("GIT_PROTOCOL", p);
            }
            let out = cmd
                .args(["upload-pack", "--stateless-rpc", "--advertise-refs"])
                .arg(repo)
                .output()?;
            let mut resp = b"001e# service=git-upload-pack\n0000".to_vec();
            resp.extend_from_slice(&out.stdout);
            let hdr = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/x-git-upload-pack-advertisement\r\nContent-Length: {}\r\n\r\n",
                resp.len()
            );
            writer.write_all(hdr.as_bytes())?;
            writer.flush()?;
            writer.write_all(&resp)?;
            writer.flush()?;
        } else if method == "POST" && path.ends_with("/git-upload-pack") {
            let mut cmd = git_command(repo);
            if let Some(p) = &proto {
                cmd.env("GIT_PROTOCOL", p);
            }
            let mut child = cmd
                .args(["upload-pack", "--stateless-rpc"])
                .arg(repo)
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .spawn()?;
            if let Some(mut stdin) = child.stdin.take() {
                stdin.write_all(&body)?;
            }
            let out = child.wait_with_output()?;
            writer.write_all(b"HTTP/1.1 200 OK\r\nContent-Type: application/x-git-upload-pack-result\r\nTransfer-Encoding: chunked\r\n\r\n")?;
            writer.flush()?;
            if !out.stdout.is_empty() {
                let ch = format!("{:x}\r\n", out.stdout.len());
                writer.write_all(ch.as_bytes())?;
                writer.write_all(&out.stdout)?;
                writer.write_all(b"\r\n")?;
            }
            writer.write_all(b"0\r\n\r\n")?;
            writer.flush()?;
        } else {
            writer.write_all(b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\n\r\n")?;
            writer.flush()?;
        }
    }
}

#[test]
fn cli_smart_http_v2_clone_checkout_and_no_checkout_dual_hash_parity() -> Result {
    for hash in ["sha1", "sha256"] {
        let dir = tempfile::tempdir()?;
        let upstream = dir.path().join("upstream");
        git_ok(
            dir.path(),
            &[
                "init",
                "-q",
                "-b",
                "main",
                "--object-format",
                hash,
                "upstream",
            ],
        )?;
        git_ok(&upstream, &["config", "user.name", "Wave25"])?;
        git_ok(&upstream, &["config", "user.email", "w25@example.invalid"])?;
        git_ok(&upstream, &["config", "gc.auto", "0"])?;
        git_ok(&upstream, &["config", "maintenance.auto", "false"])?;
        for i in 0..12 {
            fs::write(upstream.join(format!("f{}.txt", i % 4)), format!("v-{i}\n"))?;
            git_ok(&upstream, &["add", "."])?;
            git_ok(&upstream, &["commit", "-qm", &format!("c{i}")])?;
        }
        let bare = dir.path().join("upstream.git");
        git_ok(
            dir.path(),
            &["clone", "-q", "--bare", "upstream", "upstream.git"],
        )?;

        let srv = CliSmartHttpServer::start(bare.clone())?;
        let dst_no_co = dir.path().join("dst_no_co");
        let dst_co = dir.path().join("dst_co");
        rgit_ok(
            dir.path(),
            &[
                "clone",
                "-q",
                "--no-checkout",
                &srv.url,
                dst_no_co.to_str().ok_or("path")?,
            ],
        )?;
        assert_eq!(
            srv.gets.load(Ordering::Relaxed),
            1,
            "{hash}: clone --no-checkout must send 1 discovery GET"
        );
        rgit_ok(
            dir.path(),
            &["clone", "-q", &srv.url, dst_co.to_str().ok_or("path")?],
        )?;
        assert_eq!(
            srv.gets.load(Ordering::Relaxed),
            2,
            "{hash}: clone with checkout must send 1 discovery GET"
        );

        let expected_head = git_ok(&bare, &["rev-parse", "HEAD"])?;
        assert_eq!(git_ok(&dst_no_co, &["rev-parse", "HEAD"])?, expected_head);
        assert_eq!(git_ok(&dst_co, &["rev-parse", "HEAD"])?, expected_head);
        assert_eq!(
            fs::read(dst_co.join("f0.txt"))?,
            fs::read(upstream.join("f0.txt"))?
        );
        git_ok(&dst_no_co, &["fsck", "--strict"])?;
        git_ok(&dst_co, &["fsck", "--strict"])?;
    }
    Ok(())
}

#[cfg(all(feature = "failpoints", debug_assertions))]
#[test]
fn cli_wave25_midx_bitmap_and_blame_failpoints_recover_cleanly() -> Result {
    let dir = tempfile::tempdir()?;
    let root = dir.path();
    git_ok(root, &["init", "-q", "-b", "main"])?;
    git_ok(root, &["config", "user.name", "Wave25"])?;
    git_ok(root, &["config", "user.email", "w25@example.invalid"])?;
    git_ok(root, &["config", "gc.auto", "0"])?;
    git_ok(root, &["config", "maintenance.auto", "false"])?;
    for i in 0..4 {
        fs::write(root.join(format!("file{i}.txt")), format!("content-{i}\n"))?;
        git_ok(root, &["add", "."])?;
        git_ok(root, &["commit", "-qm", &format!("c{i}")])?;
        git_ok(root, &["repack", "-dq"])?;
    }

    for fp in [
        "pack-plumbing.before-midx-bitmap",
        "pack-plumbing.before-midx",
    ] {
        // 1. Clean error injection (`:error`) must unwind and drop all locks.
        let out = Command::new(env!("CARGO_BIN_EXE_rgit"))
            .current_dir(root)
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("RGIT_FAILPOINT", format!("{fp}:error"))
            .args(["multi-pack-index", "write", "--bitmap"])
            .output()?;
        assert!(
            !out.status.success(),
            "failpoint {fp}:error must abort multi-pack-index write --bitmap"
        );
        for entry in fs::read_dir(root.join(".git/objects/pack"))? {
            let name = entry?.file_name();
            assert!(
                !name.to_string_lossy().ends_with(".lock"),
                "stale lock remained after {fp}:error: {name:?}"
            );
        }
        assert!(
            !root.join(".git/objects/pack/multi-pack-index").exists(),
            "MIDX must not be published after {fp}:error"
        );

        // 2. Hard crash simulation (`:abort`) leaves repo intact for C Git.
        let out = Command::new(env!("CARGO_BIN_EXE_rgit"))
            .current_dir(root)
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("RGIT_FAILPOINT", format!("{fp}:abort"))
            .args(["multi-pack-index", "write", "--bitmap"])
            .output()?;
        assert!(
            !out.status.success(),
            "failpoint {fp}:abort must abort multi-pack-index write --bitmap"
        );
        assert!(
            !root.join(".git/objects/pack/multi-pack-index").exists(),
            "MIDX must not be published after {fp}:abort"
        );
        git_ok(root, &["fsck", "--strict"])?;
        for entry in fs::read_dir(root.join(".git/objects/pack"))? {
            let path = entry?.path();
            if path.extension().is_some_and(|e| e == "lock") {
                fs::remove_file(path)?;
            }
        }
    }

    // Recovery after failpoints must succeed cleanly and pass C Git verification.
    rgit_ok(root, &["multi-pack-index", "write", "--bitmap"])?;
    git_ok(root, &["multi-pack-index", "verify"])?;
    git_ok(root, &["fsck", "--strict"])?;

    // Symlink blame failpoint fails closed without mutating the repository.
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink("file0.txt", root.join("link.txt"))?;
        git_ok(root, &["add", "link.txt"])?;
        git_ok(root, &["commit", "-qm", "add link"])?;
        let out = Command::new(env!("CARGO_BIN_EXE_rgit"))
            .current_dir(root)
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("RGIT_FAILPOINT", "inspect.before-leaf-open")
            .args(["blame", "link.txt"])
            .output()?;
        assert!(
            !out.status.success(),
            "inspect.before-leaf-open must fail closed"
        );
        git_ok(root, &["fsck", "--strict"])?;
    }
    Ok(())
}
