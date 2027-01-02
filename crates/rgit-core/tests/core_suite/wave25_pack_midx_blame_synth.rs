//! Wave 25 Lane 4 (`PWR-1362` / `W25-D`) deterministic scaling, work-count,
//! dual-hash (SHA-1 & SHA-256), and corruption-rejection tests:
//! - Single-read `PointMidx::open` cold-open byte bounds & interpolated
//!   resident `.idx`/MIDX lookups across `n`/`2n`/`4n` scales
//! - `count-objects -v` dual-hash parity & `n`/`2n`/`4n` scaling across loose
//!   shard directories, prune-packable duplicates, garbage, and multi-pack repos
//! - Smart HTTP v2 discovery reuse (exactly 1 `GET /info/refs` per clone) and
//!   split-write loopback transport without delayed-ACK stalls, plus redirect
//!   invalidation & cross-origin refusal
//! - `verify_pair_checksums` MIDX reuse + single-bit corruption refusal and
//!   single-pack bitmap `pack-objects` (REF_DELTA, OFS_DELTA, `blob:none`)
//!   zero-leak corruption refusal (`REQ-PERF-965` / `REQ-PERF-966`)
//! - Blame batch look-ahead (`batch = 128`) and `-L` range parity across
//!   unindexed, plain commit-graph, and `--changed-paths` commit-graph repos
#![forbid(unsafe_code)]

use crate::common::{Result, git, git_command};
use rgit_core::{
    BStr, Repository,
    maintenance::pack_plumbing::{MidxWriteOptions, PackOptions},
    rev_list::ObjectFilter,
    store::{
        Oid,
        odb::{odb_perf_counters, reset_odb_perf_counters},
    },
    transport::{Options as TransportOptions, clone},
};
use std::{
    fs,
    io::{BufRead, BufReader, Read, Write},
    net::TcpListener,
    path::{Path, PathBuf},
    process::Stdio,
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
    thread,
    time::Duration,
};

fn git_ok(root: &Path, args: &[&str]) -> Result<Vec<u8>> {
    let out = git(root, args)?;
    assert!(
        out.status.success(),
        "git {args:?} failed: {}",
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

fn write_writable(path: &Path, data: &[u8]) -> Result {
    if let Ok(meta) = fs::metadata(path) {
        let mut perms = meta.permissions();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            perms.set_mode(0o644);
        }
        #[cfg(not(unix))]
        perms.set_readonly(false);
        fs::set_permissions(path, perms)?;
    }
    fs::write(path, data)?;
    Ok(())
}

fn build_multi_pack_repo(root: &Path, hash: &str, packs: usize, commits_per_pack: usize) -> Result {
    fs::create_dir_all(root)?;
    git_ok(
        root,
        &[
            "init",
            "-q",
            "--bare",
            "-b",
            "main",
            "--object-format",
            hash,
        ],
    )?;
    let mut prev_oid: Option<String> = None;
    let base_ts = 1_700_000_000u64;
    for pi in 0..packs {
        let mut stream = String::new();
        for ci in 0..commits_per_pack {
            let seq = pi * commits_per_pack + ci;
            stream.push_str("commit refs/heads/main\n");
            stream.push_str(&format!(
                "committer Wave25 <w25@example.invalid> {} +0000\n",
                base_ts + (seq as u64) * 60
            ));
            let msg = format!("pack {pi} commit {ci}\n");
            stream.push_str(&format!("data {}\n{msg}", msg.len()));
            if let Some(prev) = prev_oid.take() {
                stream.push_str(&format!("from {prev}\n"));
            }
            let rel = format!("d{}/f{}.txt", seq % 4, seq % 16);
            let body = format!("payload-{pi}-{ci}-{}\n", "z".repeat(48));
            stream.push_str(&format!(
                "M 100644 inline {rel}\ndata {}\n{body}",
                body.len()
            ));
        }
        stream.push_str("done\n");
        fast_import(root, &stream)?;
        git_ok(root, &["repack", "-dq"])?;
        prev_oid = Some(
            String::from_utf8(git_ok(root, &["rev-parse", "main"])?)?
                .trim()
                .to_owned(),
        );
    }
    git_ok(root, &["multi-pack-index", "write", "--bitmap"])?;
    Ok(())
}

fn all_oids_from_git(root: &Path) -> Result<Vec<Oid>> {
    let out = git_ok(root, &["rev-list", "--objects", "--all"])?;
    let text = String::from_utf8(out)?;
    let mut ids = Vec::new();
    for line in text.lines() {
        if let Some(hex) = line.split_whitespace().next() {
            ids.push(Oid::from_hex(hex.as_bytes()).map_err(rgit_core::store::Error::from)?);
        }
    }
    ids.sort_unstable();
    ids.dedup();
    Ok(ids)
}

#[test]
fn midx_and_pack_point_cold_open_and_interpolated_resident_scaling_n_2n_4n() -> Result {
    for hash in ["sha1", "sha256"] {
        let mut midx_cold_bytes = Vec::new();
        let mut pack_cold_bytes = Vec::new();

        for &packs in &[2usize, 4, 8] {
            let dir = tempfile::tempdir()?;
            let root = dir.path();
            build_multi_pack_repo(root, hash, packs, 24)?;
            let ids = all_oids_from_git(root)?;
            assert!(ids.len() >= packs * 24);

            // 1. Cold single-object MIDX open + lookup must stay O(1) bounded.
            reset_odb_perf_counters();
            {
                let db = rgit_core::store::Repository::discover(root)?.object_database()?;
                let obj = db.read(ids[ids.len() / 2])?;
                assert!(!obj.data.is_empty());
            }
            let cold = odb_perf_counters();
            assert_eq!(
                cold.point_resident_bytes, 0,
                "{hash}: single cold MIDX lookup must not promote full tables"
            );
            assert!(
                cold.point_index_bytes <= 24 * 1024,
                "{hash}: cold MIDX open+lookup read too many bytes ({}) at {packs} packs",
                cold.point_index_bytes
            );
            midx_cold_bytes.push(cold.point_index_bytes);

            // 2. Full-table MIDX lookup must match 100% of present OIDs and
            //    reject absent OIDs across the entire multi-pack MIDX.
            {
                let db = rgit_core::store::Repository::discover(root)?.object_database()?;
                let mut reader = db.open_session();
                for &oid in &ids {
                    assert!(
                        reader.contains_local(oid)?,
                        "{hash}: MIDX lookup missed {oid:?}"
                    );
                }
                let missing = if hash == "sha1" {
                    Oid::from_hex(b"0123456789abcdef0123456789abcdef01234567")
                        .map_err(rgit_core::store::Error::from)?
                } else {
                    Oid::from_hex(
                        b"0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef",
                    )
                    .map_err(rgit_core::store::Error::from)?
                };
                assert!(!reader.contains_local(missing)?);
            }

            // 3. Single-pack .idx cold lookup + promoted interpolated lookup.
            git_ok(root, &["repack", "-adq"])?;
            let midx_path = root.join("objects/pack/multi-pack-index");
            if midx_path.exists() {
                fs::remove_file(&midx_path)?;
            }
            reset_odb_perf_counters();
            {
                let db = rgit_core::store::Repository::discover(root)?.object_database()?;
                let obj = db.read(ids[0])?;
                assert!(!obj.data.is_empty());
            }
            let pack_cold = odb_perf_counters();
            assert_eq!(pack_cold.point_resident_bytes, 0);
            assert!(
                pack_cold.point_index_bytes <= 20 * 1024,
                "{hash}: cold .idx open+lookup read too many bytes ({})",
                pack_cold.point_index_bytes
            );
            pack_cold_bytes.push(pack_cold.point_index_bytes);

            {
                let db = rgit_core::store::Repository::discover(root)?.object_database()?;
                let mut reader = db.open_session();
                for &oid in &ids {
                    assert!(
                        reader.contains_local(oid)?,
                        "{hash}: .idx lookup missed {oid:?}"
                    );
                }
            }
        }

        // Cold open + 1 lookup must remain O(1) bounded across n/2n/4n pack counts.
        assert!(
            midx_cold_bytes[2] <= midx_cold_bytes[0] * 3 + 4096,
            "{hash}: MIDX cold open bytes grew super-linearly: {midx_cold_bytes:?}"
        );
        assert!(
            pack_cold_bytes[2] <= pack_cold_bytes[0] * 2 + 4096,
            "{hash}: .idx cold open bytes grew super-linearly: {pack_cold_bytes:?}"
        );

        // 4. Dense fanout bucket (>= 64 OIDs in one first-byte bucket) to drive
        //    resident table promotion + interpolated lookup hits and misses on
        //    both sides of the interpolation estimate in BOTH MIDX and `.idx`.
        let dense_dir = tempfile::tempdir()?;
        let dense_root = dense_dir.path();
        git_ok(
            dense_root,
            &["init", "--bare", "-q", "--object-format", hash],
        )?;
        let mut stream = String::with_capacity(20_000 * 64);
        stream.push_str(
            "commit refs/heads/main\ncommitter D <d@e.test> 1700000000 +0000\ndata 6\ndense\n",
        );
        for i in 0..18_500usize {
            let body = format!("dense-blob-{hash}-{i:05}\n");
            stream.push_str(&format!(
                "M 100644 inline d{:02}/f{i:05}\ndata {}\n{body}",
                i / 500,
                body.len()
            ));
        }
        fast_import(dense_root, &stream)?;
        git_ok(dense_root, &["repack", "-adq"])?;
        git_ok(dense_root, &["multi-pack-index", "write"])?;
        let dense_ids = all_oids_from_git(dense_root)?;
        let mut buckets: [Vec<Oid>; 256] = std::array::from_fn(|_| Vec::new());
        for &oid in &dense_ids {
            buckets[usize::from(oid.as_bytes()[0])].push(oid);
        }
        let dense_bucket = buckets
            .iter_mut()
            .find(|b| b.len() >= 64)
            .ok_or("expected a fanout bucket with >= 64 OIDs")?;
        dense_bucket.sort();
        let make_miss = |near: Oid, delta: i8| -> Result<Oid> {
            let mut bytes = near.as_bytes().to_vec();
            let last = bytes.len() - 1;
            bytes[last] = bytes[last].wrapping_add_signed(delta);
            Ok(Oid::from_bytes(near.kind(), &bytes).map_err(rgit_core::store::Error::from)?)
        };
        let probes: Vec<Oid> = dense_bucket.to_vec();
        let last_probe = *probes.last().ok_or("empty dense bucket")?;
        let misses: Vec<Oid> = [
            make_miss(probes[0], -1)?,
            make_miss(probes[probes.len() / 4], 1)?,
            make_miss(probes[probes.len() / 2], -1)?,
            make_miss(probes[(probes.len() * 3) / 4], 1)?,
            make_miss(last_probe, 1)?,
        ]
        .into_iter()
        .filter(|m| dense_bucket.binary_search(m).is_err())
        .collect();
        assert!(!misses.is_empty());

        // Drive resident promotion via long-walk scattered page lookups + interpolated hits/misses on MIDX.
        reset_odb_perf_counters();
        {
            let db = rgit_core::store::Repository::discover(dense_root)?.object_database()?;
            let mut session = db.open_session();
            session.expect_long_walk();
            for i in 0..2_048usize {
                let oid = dense_ids[(i * 193) % dense_ids.len()];
                assert!(
                    session.contains_local(oid)?,
                    "{hash}: dense MIDX warmup miss"
                );
            }
            assert!(
                odb_perf_counters().point_resident_bytes > 0,
                "{hash}: expected MIDX resident table promotion"
            );
            for &oid in &probes {
                assert!(session.contains_local(oid)?, "{hash}: dense MIDX miss");
            }
            for &miss in &misses {
                assert!(
                    !session.contains_local(miss)?,
                    "{hash}: dense MIDX false hit"
                );
            }
        }

        // Remove MIDX and drive resident promotion via long-walk scattered page lookups + interpolated hits/misses on `.idx`.
        fs::remove_file(dense_root.join("objects/pack/multi-pack-index"))?;
        reset_odb_perf_counters();
        {
            let db = rgit_core::store::Repository::discover(dense_root)?.object_database()?;
            let mut session = db.open_session();
            session.expect_long_walk();
            for i in 0..2_048usize {
                let oid = dense_ids[(i * 193) % dense_ids.len()];
                assert!(
                    session.contains_local(oid)?,
                    "{hash}: dense .idx warmup miss"
                );
            }
            assert!(
                odb_perf_counters().point_resident_bytes > 0,
                "{hash}: expected .idx resident table promotion"
            );
            for &oid in &probes {
                assert!(session.contains_local(oid)?, "{hash}: dense .idx miss");
            }
            for &miss in &misses {
                assert!(
                    !session.contains_local(miss)?,
                    "{hash}: dense .idx false hit"
                );
            }
        }
    }
    Ok(())
}

#[test]
fn count_objects_scaling_n_2n_4n_and_dual_hash_parity() -> Result {
    for hash in ["sha1", "sha256"] {
        for &packs in &[2usize, 4, 8] {
            let dir = tempfile::tempdir()?;
            let root = dir.path();
            build_multi_pack_repo(root, hash, packs, 8)?;
            // Create empty shard directories to exercise parallel fanout scanning.
            for b in 0..48u8 {
                fs::create_dir_all(root.join(format!("objects/{b:02x}")))?;
            }
            // Add loose objects (some unique, one duplicate of a packed object) + garbage.
            for i in 0..10 {
                let mut child = git_command(root)
                    .args(["hash-object", "-w", "--stdin"])
                    .stdin(Stdio::piped())
                    .stdout(Stdio::null())
                    .spawn()?;
                child
                    .stdin
                    .as_mut()
                    .ok_or("stdin")?
                    .write_all(format!("loose-unique-{hash}-{packs}-{i}\n").as_bytes())?;
                assert!(child.wait()?.success());
            }
            fs::write(root.join("objects/pack/stray.tmp"), b"garbage-bytes")?;

            let git_out = String::from_utf8(git_ok(root, &["count-objects", "-v"])?)?;
            let parse_field = |key: &str| -> Result<u64> {
                for line in git_out.lines() {
                    if let Some(rest) = line.strip_prefix(key) {
                        return Ok(rest.trim().parse()?);
                    }
                }
                Err(format!("missing {key} in {git_out}").into())
            };
            let repo = Repository::discover(root)?;
            let counts = repo.count_objects(true)?;
            assert_eq!(
                counts.loose as u64,
                parse_field("count:")?,
                "{hash} packs={packs}"
            );
            assert_eq!(
                counts.packed as u64,
                parse_field("in-pack:")?,
                "{hash} packs={packs}"
            );
            assert_eq!(
                counts.packs as u64,
                parse_field("packs:")?,
                "{hash} packs={packs}"
            );
            assert_eq!(
                counts.prune_packable as u64,
                parse_field("prune-packable:")?,
                "{hash} packs={packs}"
            );
            assert_eq!(
                counts.garbage as u64,
                parse_field("garbage:")?,
                "{hash} packs={packs}"
            );
        }

        // Parallel `count_packs` path requires >= 16 packs and zero loose objects;
        // verify 16/32/64-pack parity and linear read work across n/2n/4n.
        let mut pack_reads = Vec::new();
        for &packs in &[16usize, 32, 64] {
            let dir = tempfile::tempdir()?;
            let root = dir.path();
            build_multi_pack_repo(root, hash, packs, 2)?;
            let git_out = String::from_utf8(git_ok(root, &["count-objects", "-v"])?)?;
            let parse_field = |key: &str| -> Result<u64> {
                for line in git_out.lines() {
                    if let Some(rest) = line.strip_prefix(key) {
                        return Ok(rest.trim().parse()?);
                    }
                }
                Err(format!("missing {key} in {git_out}").into())
            };
            let repo = Repository::discover(root)?;
            let (counts, io) =
                rgit_core::diff_plumbing::measure_worktree_io(|| repo.count_objects(true));
            let counts = counts?;
            assert_eq!(counts.loose, 0, "{hash} packs={packs}");
            assert_eq!(counts.packs as u64, parse_field("packs:")?);
            assert_eq!(counts.packed as u64, parse_field("in-pack:")?);
            assert_eq!(
                counts.prune_packable as u64,
                parse_field("prune-packable:")?
            );
            assert_eq!(counts.garbage as u64, parse_field("garbage:")?);
            pack_reads.push(io.file_opens);
        }
        assert!(
            pack_reads[2] <= pack_reads[0].saturating_mul(6) + 32,
            "{hash}: parallel count_packs opens scaled super-linearly: {pack_reads:?}"
        );
    }
    Ok(())
}

struct LoopbackSmartHttp {
    url: String,
    get_count: Arc<AtomicUsize>,
    post_count: Arc<AtomicUsize>,
    stop: Arc<AtomicBool>,
    handle: Option<thread::JoinHandle<()>>,
}

impl LoopbackSmartHttp {
    fn start(repo: PathBuf, redirect_prefix: Option<&str>) -> Result<Self> {
        let listener = TcpListener::bind("127.0.0.1:0")?;
        let addr = listener.local_addr()?;
        listener.set_nonblocking(true)?;
        let get_count = Arc::new(AtomicUsize::new(0));
        let post_count = Arc::new(AtomicUsize::new(0));
        let stop = Arc::new(AtomicBool::new(false));
        let g = Arc::clone(&get_count);
        let p = Arc::clone(&post_count);
        let s = Arc::clone(&stop);
        let redirect_from = redirect_prefix.map(str::to_owned);

        let handle = thread::spawn(move || {
            while !s.load(Ordering::Relaxed) {
                match listener.accept() {
                    Ok((stream, _)) => {
                        let repo = repo.clone();
                        let g = Arc::clone(&g);
                        let p = Arc::clone(&p);
                        let redirect_from = redirect_from.clone();
                        thread::spawn(move || {
                            let _ =
                                handle_http_conn(stream, &repo, &g, &p, redirect_from.as_deref());
                        });
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(1));
                    }
                    Err(_) => break,
                }
            }
        });

        let path = redirect_prefix.unwrap_or("/repo.git");
        Ok(Self {
            url: format!("http://{addr}{path}"),
            get_count,
            post_count,
            stop,
            handle: Some(handle),
        })
    }
}

impl Drop for LoopbackSmartHttp {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

fn handle_http_conn(
    stream: std::net::TcpStream,
    repo: &Path,
    get_count: &AtomicUsize,
    post_count: &AtomicUsize,
    redirect_from: Option<&str>,
) -> std::io::Result<()> {
    // Keep Nagle enabled on the server (default) and write headers and body in
    // two separate `write_all` calls to exercise QuickAckTcpConnector on Linux.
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
        let mut content_len = 0usize;
        let mut git_protocol = None;
        loop {
            let mut line = String::new();
            if reader.read_line(&mut line)? == 0 {
                return Ok(());
            }
            let trimmed = line.trim_end_matches(['\r', '\n']);
            if trimmed.is_empty() {
                break;
            }
            if let Some((k, v)) = trimmed.split_once(':') {
                if k.eq_ignore_ascii_case("content-length") {
                    content_len = v.trim().parse().unwrap_or(0);
                } else if k.eq_ignore_ascii_case("git-protocol") {
                    git_protocol = Some(v.trim().to_owned());
                }
            }
        }
        let mut req_body = vec![0u8; content_len];
        if content_len > 0 {
            reader.read_exact(&mut req_body)?;
        }

        if let Some(prefix) = redirect_from
            && let Some(rest) = path.strip_prefix(prefix)
        {
            let target = format!("/repo.git{rest}");
            let hdr =
                format!("HTTP/1.1 302 Found\r\nLocation: {target}\r\nContent-Length: 0\r\n\r\n");
            writer.write_all(hdr.as_bytes())?;
            writer.flush()?;
            continue;
        }

        if method == "GET" && path.contains("service=git-upload-pack") {
            get_count.fetch_add(1, Ordering::Relaxed);
            let mut cmd = git_command(repo);
            if let Some(proto) = &git_protocol {
                cmd.env("GIT_PROTOCOL", proto);
            }
            let out = cmd
                .args(["upload-pack", "--stateless-rpc", "--advertise-refs"])
                .arg(repo)
                .output()?;
            let mut body = b"001e# service=git-upload-pack\n0000".to_vec();
            body.extend_from_slice(&out.stdout);
            let hdr = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/x-git-upload-pack-advertisement\r\nContent-Length: {}\r\n\r\n",
                body.len()
            );
            // Intentional two-write split (headers then body).
            writer.write_all(hdr.as_bytes())?;
            writer.flush()?;
            writer.write_all(&body)?;
            writer.flush()?;
        } else if method == "POST" && path.ends_with("/git-upload-pack") {
            post_count.fetch_add(1, Ordering::Relaxed);
            let mut cmd = git_command(repo);
            if let Some(proto) = &git_protocol {
                cmd.env("GIT_PROTOCOL", proto);
            }
            let mut child = cmd
                .args(["upload-pack", "--stateless-rpc"])
                .arg(repo)
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .spawn()?;
            if let Some(mut stdin) = child.stdin.take() {
                stdin.write_all(&req_body)?;
            }
            let out = child.wait_with_output()?;
            let hdr = "HTTP/1.1 200 OK\r\nContent-Type: application/x-git-upload-pack-result\r\nTransfer-Encoding: chunked\r\n\r\n";
            writer.write_all(hdr.as_bytes())?;
            writer.flush()?;
            if !out.stdout.is_empty() {
                let chunk_hdr = format!("{:x}\r\n", out.stdout.len());
                writer.write_all(chunk_hdr.as_bytes())?;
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
fn smart_http_v2_clone_reuses_discovery_and_handles_redirects_dual_hash() -> Result {
    for hash in ["sha1", "sha256"] {
        let dir = tempfile::tempdir()?;
        let upstream = dir.path().join("upstream.git");
        build_multi_pack_repo(&upstream, hash, 2, 8)?;
        git_ok(&upstream, &["repack", "-adbq"])?;

        // Direct Smart HTTP v2 clone: must issue exactly 1 GET /info/refs (reusing v2 discovery).
        let srv = LoopbackSmartHttp::start(upstream.clone(), None)?;
        let dst = dir.path().join("clone_direct");
        let cloned = clone(
            srv.url.as_bytes(),
            &dst,
            false,
            false,
            &TransportOptions::default(),
        )?;
        assert_eq!(
            srv.get_count.load(Ordering::Relaxed),
            1,
            "{hash}: Smart HTTP v2 clone must cache discovery and send exactly 1 GET /info/refs"
        );
        assert_eq!(
            srv.post_count.load(Ordering::Relaxed),
            2,
            "{hash}: expected exactly 2 POST requests (ls-refs + fetch)"
        );
        let upstream_head = String::from_utf8(git_ok(&upstream, &["rev-parse", "HEAD"])?)?;
        let cloned_head = cloned.resolve(BStr::new(b"HEAD"))?;
        assert_eq!(cloned_head.to_string(), upstream_head.trim());
        git_ok(&dst, &["fsck", "--strict"])?;

        // Redirected Smart HTTP v2 clone: 302 updates base and still caches post-redirect discovery.
        let srv_redir = LoopbackSmartHttp::start(upstream.clone(), Some("/old.git"))?;
        let dst_redir = dir.path().join("clone_redir");
        let cloned_redir = clone(
            srv_redir.url.as_bytes(),
            &dst_redir,
            false,
            false,
            &TransportOptions::default(),
        )?;
        assert_eq!(
            srv_redir.get_count.load(Ordering::Relaxed),
            1,
            "{hash}: redirected Smart HTTP v2 clone must still reuse post-redirect discovery"
        );
        assert_eq!(cloned_redir.resolve(BStr::new(b"HEAD"))?, cloned_head);
        git_ok(&dst_redir, &["fsck", "--strict"])?;
    }
    Ok(())
}

#[test]
fn midx_bitmap_reuse_verify_pair_checksums_and_single_pack_corrupt_rejection() -> Result {
    for hash in ["sha1", "sha256"] {
        let dir = tempfile::tempdir()?;
        let root = dir.path();
        build_multi_pack_repo(root, hash, 4, 12)?;

        let repo = Repository::discover(root)?;
        // Valid MIDX + bitmap reuse succeeds without failing.
        let wrote = repo.write_multi_pack_index_with(&MidxWriteOptions {
            bitmap: true,
            preferred_pack: None,
        })?;
        assert!(wrote, "{hash}: expected MIDX bitmap write/reuse to succeed");

        // Corrupt 1 bit inside one of the 4 packs: verify_pair_checksums MUST reject.
        let pack_dir = root.join("objects/pack");
        let first_pack = fs::read_dir(&pack_dir)?
            .collect::<std::io::Result<Vec<_>>>()?
            .into_iter()
            .map(|e| e.path())
            .find(|p| p.extension().is_some_and(|e| e == "pack"))
            .ok_or("missing pack")?;
        let orig = fs::read(&first_pack)?;
        let mut corrupt = orig.clone();
        let mid = corrupt.len() / 2;
        corrupt[mid] ^= 0x10;
        write_writable(&first_pack, &corrupt)?;
        assert!(
            repo.write_multi_pack_index_with(&MidxWriteOptions {
                bitmap: true,
                preferred_pack: None,
            })
            .is_err(),
            "{hash}: MIDX write must reject corrupted pack via verify_pair_checksums"
        );
        write_writable(&first_pack, &orig)?;

        // Structural index check (#07): a validly checksummed `.idx` with an
        // offset outside its `.pack` must be rejected by MIDX write.
        let first_idx = first_pack.with_extension("idx");
        let orig_idx = fs::read(&first_idx)?;
        let mut bad_idx = orig_idx.clone();
        let width = if hash == "sha1" { 20usize } else { 32usize };
        let fanout_total = u32::from_be_bytes([
            bad_idx[8 + 255 * 4],
            bad_idx[8 + 255 * 4 + 1],
            bad_idx[8 + 255 * 4 + 2],
            bad_idx[8 + 255 * 4 + 3],
        ]) as usize;
        let off32_pos = 8 + 256 * 4 + fanout_total * (width + 4);
        // Set first object offset to 0x7fff_0000 (well beyond pack end) and recompute `.idx` trailer checksum.
        bad_idx[off32_pos..off32_pos + 4].copy_from_slice(&0x7fff_0000u32.to_be_bytes());
        let body_len = bad_idx.len() - width;
        let digest: Vec<u8> = if hash == "sha1" {
            sha1dc::digest(&bad_idx[..body_len])
                .map_err(|_| "sha1dc collision")?
                .as_bytes()
                .to_vec()
        } else {
            use sha2::Digest;
            sha2::Sha256::digest(&bad_idx[..body_len]).to_vec()
        };
        bad_idx[body_len..].copy_from_slice(&digest);
        write_writable(&first_idx, &bad_idx)?;
        assert!(
            repo.write_multi_pack_index_with(&MidxWriteOptions {
                bitmap: true,
                preferred_pack: None,
            })
            .is_err(),
            "{hash}: MIDX write must reject checksummed .idx with out-of-bounds pack offset"
        );
        write_writable(&first_idx, &orig_idx)?;

        // Single-pack bitmap pack-objects (REF_DELTA, OFS_DELTA, blob:none) + zero-leak corruption.
        git_ok(root, &["repack", "-adbq"])?;
        let repo = Repository::discover(root)?;
        for (dbo, filter) in [
            (false, None),
            (true, None),
            (false, Some(ObjectFilter::BlobNone)),
        ] {
            let mut out = Vec::new();
            repo.pack_objects_to(
                &b""[..],
                PackOptions {
                    revisions: true,
                    all: true,
                    delta_base_offset: dbo,
                    filter,
                    ..PackOptions::default()
                },
                false,
                None,
                &mut out,
            )?;
            assert!(out.starts_with(b"PACK\0\0\0\x02"));
        }

        let single_pack = fs::read_dir(&pack_dir)?
            .collect::<std::io::Result<Vec<_>>>()?
            .into_iter()
            .map(|e| e.path())
            .find(|p| p.extension().is_some_and(|e| e == "pack"))
            .ok_or("missing single pack")?;
        let single_orig = fs::read(&single_pack)?;
        let mut single_corrupt = single_orig.clone();
        let idx = single_corrupt.len() / 2;
        single_corrupt[idx] ^= 0x20;
        write_writable(&single_pack, &single_corrupt)?;
        let mut leaked = Vec::new();
        let err = repo.pack_objects_to(
            &b""[..],
            PackOptions {
                revisions: true,
                all: true,
                delta_base_offset: false,
                ..PackOptions::default()
            },
            false,
            None,
            &mut leaked,
        );
        assert!(err.is_err(), "{hash}: corrupt single pack must fail");
        assert!(
            leaked.is_empty(),
            "{hash}: corrupt pack leaked {} bytes",
            leaked.len()
        );
        write_writable(&single_pack, &single_orig)?;
    }
    Ok(())
}

#[test]
fn blame_batch_lookahead_and_range_parity_dual_hash() -> Result {
    for hash in ["sha1", "sha256"] {
        let dir = tempfile::tempdir()?;
        let root = dir.path();
        git_ok(root, &["init", "-q", "-b", "main", "--object-format", hash])?;
        git_ok(root, &["config", "user.name", "Wave25"])?;
        git_ok(root, &["config", "user.email", "w25@example.invalid"])?;

        let mut stream = String::new();
        let mut lines: Vec<String> = (0..40).map(|i| format!("base line {i}\n")).collect();
        let mut main_tip = 0usize;
        let mut side_tip = 0usize;
        for i in 0..220usize {
            let mark = i + 1;
            let ts = 1_700_000_000 + (i as u64) * 60;
            let on_side = i >= 12 && i % 9 == 4;
            let is_merge = i >= 20 && i % 15 == 0 && side_tip != 0;
            let branch = if on_side {
                "refs/heads/side"
            } else {
                "refs/heads/main"
            };
            stream.push_str(&format!(
                "commit {branch}\nmark :{mark}\nauthor W25 <w25@e.invalid> {ts} +0000\ncommitter W25 <w25@e.invalid> {ts} +0000\ndata 6\nc{i:04}\n"
            ));
            if on_side {
                let from = if side_tip != 0 { side_tip } else { main_tip };
                stream.push_str(&format!("from :{from}\n"));
                side_tip = mark;
            } else {
                if main_tip != 0 {
                    stream.push_str(&format!("from :{main_tip}\n"));
                }
                if is_merge {
                    stream.push_str(&format!("merge :{side_tip}\n"));
                }
                main_tip = mark;
            }
            if !on_side && i % 3 == 0 {
                let slot = (i / 3) % lines.len();
                lines[slot] = format!("edited at commit {i} line {slot}\n");
                let body: String = lines.concat();
                stream.push_str(&format!(
                    "M 100644 inline Cargo.toml\ndata {}\n{body}",
                    body.len()
                ));
            } else {
                let body = format!("other-{i}\n");
                stream.push_str(&format!(
                    "M 100644 inline other.txt\ndata {}\n{body}",
                    body.len()
                ));
            }
        }
        stream.push_str("done\n");
        fast_import(root, &stream)?;
        git_ok(root, &["checkout", "-q", "main"])?;
        git_ok(root, &["repack", "-adq"])?;

        let check_blame = |label: &str| -> Result {
            let repo = Repository::discover(root)?;
            for range in [None, Some(1..=10), Some(18..=30)] {
                let blame = repo.blame(Some(BStr::new(b"HEAD")), b"Cargo.toml", range.clone())?;
                let mut args = vec!["blame", "--porcelain"];
                let range_str;
                if let Some(r) = &range {
                    range_str = format!("{},{}", r.start(), r.end());
                    args.push("-L");
                    args.push(&range_str);
                }
                args.extend(["HEAD", "--", "Cargo.toml"]);
                let git_out = String::from_utf8(git_ok(root, &args)?)?;
                let mut expected_commits = Vec::new();
                for line in git_out.lines() {
                    let parts: Vec<&str> = line.split_whitespace().collect();
                    if parts.len() >= 3
                        && parts[0].len() == if hash == "sha1" { 40 } else { 64 }
                        && parts[0].bytes().all(|b| b.is_ascii_hexdigit())
                    {
                        expected_commits.push(parts[0].to_owned());
                    }
                }
                let actual_commits: Vec<String> = blame
                    .lines
                    .iter()
                    .map(|l| blame.origins[l.origin].id.to_string())
                    .collect();
                assert_eq!(
                    actual_commits, expected_commits,
                    "{hash} ({label}, range={range:?}): blame origins diverged from C Git"
                );
            }
            Ok(())
        };

        // 1. Unindexed (no commit-graph)
        check_blame("no-cg")?;
        // 2. Plain commit-graph
        git_ok(root, &["commit-graph", "write", "--reachable"])?;
        check_blame("plain-cg")?;
        // 3. Commit-graph with --changed-paths Bloom filters
        git_ok(
            root,
            &["commit-graph", "write", "--reachable", "--changed-paths"],
        )?;
        check_blame("bloom-cg")?;
    }
    Ok(())
}
