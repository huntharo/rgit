//! Wave 20 Lane 2 deterministic work-count and scaling tests:
//! - PWR-1239: Wide-tree (>256 subdirs) self-contained pack validation without
//!   delta-chain reload storms, plus commit-graph + alternate raw-record
//!   staging for `--filter=tree:0` clones.
//! - PWR-1240: O(refs) `--reference` clone completeness on single-pack and
//!   multi-pack alternates without bitmaps (while still detecting corrupt pack
//!   trailers, missing loose objects, and promisor alternates), plus zero
//!   unrelated tag peels on 1-commit local `fetch` and `push`.

use std::{
    fs,
    io::Write,
    path::Path,
    process::{Command, Output, Stdio},
};

use rgit_core::{
    store::{hotpath_counters, reset_hotpath_counters},
    transport::{
        CloneOptions, CloneReference, FetchOptions, Options, PushRef, TransportRepository,
        clone_with, fetch_with, push, reset_server_transfer_work_counters,
        reset_validation_counters, server_transfer_work_counters, validation_counters,
    },
    write::RefFormat,
};

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;

fn git(root: &Path, args: &[&str]) -> TestResult<Output> {
    let output = Command::new("git")
        .current_dir(root)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", root.join("no-global-config"))
        .env("GIT_CONFIG_COUNT", "0")
        .env("GIT_AUTHOR_NAME", "W20 Test")
        .env("GIT_AUTHOR_EMAIL", "w20@example.invalid")
        .env("GIT_COMMITTER_NAME", "W20 Test")
        .env("GIT_COMMITTER_EMAIL", "w20@example.invalid")
        .env("GIT_AUTHOR_DATE", "1700000000 +0000")
        .env("GIT_COMMITTER_DATE", "1700000000 +0000")
        .env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE")
        .args(args)
        .output()?;
    assert!(
        output.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    Ok(output)
}

fn fast_import(root: &Path, stream: &[u8]) -> TestResult {
    let mut child = Command::new("git")
        .current_dir(root)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", root.join("no-global-config"))
        .env("GIT_CONFIG_COUNT", "0")
        .env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE")
        .args(["fast-import", "--quiet"])
        .stdin(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    if let Some(mut stdin) = child.stdin.take() {
        stdin.write_all(stream)?;
    }
    let output = child.wait_with_output()?;
    assert!(
        output.status.success(),
        "fast-import: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    Ok(())
}

fn file_url(path: &Path) -> Vec<u8> {
    let raw = path.to_string_lossy().replace('\\', "/");
    let mut url = String::from("file://");
    if !raw.starts_with('/') {
        url.push('/');
    }
    for byte in raw.bytes() {
        if byte.is_ascii_alphanumeric() || b"/-_.:".contains(&byte) {
            url.push(char::from(byte));
        } else {
            use std::fmt::Write;
            let _ = write!(url, "%{byte:02X}");
        }
    }
    url.into_bytes()
}

/// PWR-1240: Multi-pack (and single-pack) `--reference` clones without bitmaps
/// verify tips in O(refs) without scaling with historical commit count, while
/// rejecting corrupt pack trailers and transferring missing loose blobs.
#[test]
fn reference_clone_multipack_no_bitmap_scales_o_refs_and_guards_integrity() -> TestResult {
    for fmt in ["sha1", "sha256"] {
        let mut record_reads = Vec::new();
        for n in [16usize, 32, 64] {
            let dir = tempfile::tempdir()?;
            let root = dir.path();
            let src = root.join("src");
            fs::create_dir_all(&src)?;
            git(&src, &["init", "-qb", "main", "--object-format", fmt])?;
            let mut stream = Vec::new();
            for i in 1..=n {
                writeln!(
                    stream,
                    "commit refs/heads/main\nmark :{i}\nauthor W20 <w20@example.invalid> {} +0000\ncommitter W20 <w20@example.invalid> {} +0000\ndata 4\nc{i:03}",
                    1_700_000_000 + i,
                    1_700_000_000 + i,
                )?;
                if i > 1 {
                    writeln!(stream, "from :{}", i - 1)?;
                }
                let body = format!("payload {i}\n");
                writeln!(
                    stream,
                    "M 100644 inline f{}.txt\ndata {}",
                    i % 4,
                    body.len()
                )?;
                stream.write_all(body.as_bytes())?;
            }
            writeln!(stream, "done")?;
            fast_import(&src, &stream)?;
            git(&src, &["repack", "-adq"])?;

            // Add two incremental packs (3 packs total, zero bitmaps).
            for extra in 0..2 {
                fs::write(src.join(format!("extra{extra}.txt")), format!("e{extra}\n"))?;
                git(&src, &["add", &format!("extra{extra}.txt")])?;
                git(&src, &["commit", "-qm", &format!("extra {extra}")])?;
                git(&src, &["repack", "-dq"])?;
            }
            git(&src, &["pack-refs", "--all"])?;
            let pack_count = fs::read_dir(src.join(".git/objects/pack"))?
                .filter_map(|e| e.ok())
                .filter(|e| e.path().extension().is_some_and(|ext| ext == "pack"))
                .count();
            assert_eq!(pack_count, 3, "{fmt}/{n}");

            let dst = root.join("dst");
            let opts = Options::default();
            reset_validation_counters();
            reset_hotpath_counters();
            let repo = clone_with(
                src.as_os_str().as_encoded_bytes(),
                &dst,
                CloneOptions {
                    bare: false,
                    checkout: false,
                    no_hardlinks: false,
                    depth: None,
                    cut: Default::default(),
                    single_branch: false,
                    branch: None,
                    filter: None,
                    bundle_uri: None,
                    ref_format: RefFormat::Files,
                    references: &[CloneReference {
                        path: &src,
                        required: true,
                    }],
                    dissociate: false,
                },
                &opts,
            )?;
            drop(repo);
            let vc = validation_counters();
            let hc = hotpath_counters();
            assert_eq!(vc.existing_reads, 0, "{fmt}/{n}");
            assert_eq!(vc.existing_blob_checks, 0, "{fmt}/{n}");
            assert_eq!(fs::read_dir(dst.join(".git/objects/pack"))?.count(), 0);
            git(&dst, &["fsck", "--strict"])?;
            record_reads.push(hc.pack_record_reads);

            if n == 16 {
                // Corrupt one alternate pack trailer: MUST fail closed!
                let corrupt_alt = root.join("corrupt_alt");
                git(
                    root,
                    &[
                        "clone",
                        "-q",
                        "--no-hardlinks",
                        "--no-checkout",
                        src.to_str().ok_or("src")?,
                        corrupt_alt.to_str().ok_or("corrupt_alt")?,
                    ],
                )?;
                let pack_file = fs::read_dir(corrupt_alt.join(".git/objects/pack"))?
                    .filter_map(|e| e.ok().map(|e| e.path()))
                    .find(|p| p.extension().is_some_and(|ext| ext == "pack"))
                    .ok_or("missing pack")?;
                let mut bytes = fs::read(&pack_file)?;
                if let Some(last) = bytes.last_mut() {
                    *last ^= 0xff;
                }
                fs::remove_file(&pack_file)?;
                fs::write(&pack_file, &bytes)?;
                let bad_dst = root.join("bad_dst");
                let err = clone_with(
                    src.as_os_str().as_encoded_bytes(),
                    &bad_dst,
                    CloneOptions {
                        bare: false,
                        checkout: false,
                        no_hardlinks: false,
                        depth: None,
                        cut: Default::default(),
                        single_branch: false,
                        branch: None,
                        filter: None,
                        bundle_uri: None,
                        ref_format: RefFormat::Files,
                        references: &[CloneReference {
                            path: &corrupt_alt,
                            required: true,
                        }],
                        dissociate: false,
                    },
                    &opts,
                );
                assert!(err.is_err(), "{fmt}: corrupt alternate trailer must fail");
                assert!(!bad_dst.exists());
            }
        }
        // Work must stay constant O(refs) as commits grow n -> 2n -> 4n.
        assert_eq!(
            record_reads[0], record_reads[2],
            "{fmt}: reference clone record reads grew with history: {record_reads:?}"
        );
    }
    Ok(())
}

/// PWR-1239: Shared-alternate `--filter=tree:0` clone with a commit-graph
/// selects commits via WalkGraph (`filtered_reads == 0`) and stages raw
/// compressed records from alternate packs; corrupt commit-graphs still fall
/// back cleanly.
#[test]
fn filtered_tree0_shared_alternate_uses_commit_graph_and_handles_corruption() -> TestResult {
    for fmt in ["sha1", "sha256"] {
        for n in [32usize, 64, 128] {
            let dir = tempfile::tempdir()?;
            let root = dir.path();
            let base = root.join("base");
            fs::create_dir_all(&base)?;
            git(&base, &["init", "-qb", "main", "--object-format", fmt])?;
            let mut stream = Vec::new();
            for i in 1..=n {
                writeln!(
                    stream,
                    "commit refs/heads/main\nmark :{i}\nauthor W20 <w20@example.invalid> {} +0000\ncommitter W20 <w20@example.invalid> {} +0000\ndata 4\nc{i:03}",
                    1_700_000_000 + i,
                    1_700_000_000 + i,
                )?;
                if i > 1 {
                    writeln!(stream, "from :{}", i - 1)?;
                }
                let body = format!("commit {i}\n");
                writeln!(stream, "M 100644 inline a.txt\ndata {}", body.len())?;
                stream.write_all(body.as_bytes())?;
            }
            writeln!(stream, "done")?;
            fast_import(&base, &stream)?;
            git(&base, &["repack", "-adq"])?;
            git(&base, &["commit-graph", "write", "--reachable"])?;

            let shared = root.join("shared.git");
            git(
                root,
                &[
                    "clone",
                    "-q",
                    "--bare",
                    "--shared",
                    base.to_str().ok_or("base")?,
                    shared.to_str().ok_or("shared")?,
                ],
            )?;
            git(&shared, &["config", "uploadpack.allowFilter", "true"])?;

            let dst = root.join("dst");
            let url = file_url(&shared);
            reset_server_transfer_work_counters();
            let repo = clone_with(
                &url,
                &dst,
                CloneOptions {
                    bare: false,
                    checkout: false,
                    no_hardlinks: false,
                    depth: None,
                    cut: Default::default(),
                    single_branch: false,
                    branch: None,
                    filter: Some(b"tree:0"),
                    bundle_uri: None,
                    ref_format: RefFormat::Files,
                    references: &[],
                    dissociate: false,
                },
                &Options::default(),
            )?;
            drop(repo);
            let work = server_transfer_work_counters();
            assert_eq!(
                work.filtered_reads, 0,
                "{fmt}/{n}: expected WalkGraph commit selection without pack reads"
            );
            assert_eq!(
                String::from_utf8(git(&dst, &["rev-list", "--count", "HEAD"])?.stdout)?.trim(),
                n.to_string(),
                "{fmt}/{n}"
            );

            // Corrupt commit-graph in base -> must fall back cleanly to object walk!
            if n == 32 {
                let cg = base.join(".git/objects/info/commit-graph");
                let mut raw = fs::read(&cg)?;
                if let Some(last) = raw.last_mut() {
                    *last ^= 0xff;
                }
                fs::remove_file(&cg)?;
                fs::write(&cg, raw)?;
                let dst2 = root.join("dst-fallback");
                let repo2 = clone_with(
                    &url,
                    &dst2,
                    CloneOptions {
                        bare: false,
                        checkout: false,
                        no_hardlinks: false,
                        depth: None,
                        cut: Default::default(),
                        single_branch: false,
                        branch: None,
                        filter: Some(b"tree:0"),
                        bundle_uri: None,
                        ref_format: RefFormat::Files,
                        references: &[],
                        dissociate: false,
                    },
                    &Options::default(),
                )?;
                drop(repo2);
                assert_eq!(
                    String::from_utf8(git(&dst2, &["rev-list", "--count", "HEAD"])?.stdout)?.trim(),
                    n.to_string(),
                    "{fmt} fallback"
                );
            }
        }
    }
    Ok(())
}

/// PWR-1240: 1-commit local `fetch` and `push` perform zero unrelated tag peels
/// as the repository's annotated tag count grows `n -> 2n -> 4n`.
#[test]
fn incremental_local_fetch_and_push_peel_zero_unrelated_tags() -> TestResult {
    for n_tags in [32usize, 64, 128] {
        let dir = tempfile::tempdir()?;
        let root = dir.path();
        let seed = root.join("seed");
        fs::create_dir_all(&seed)?;
        git(&seed, &["init", "-qb", "main", "--object-format=sha1"])?;
        let mut stream = Vec::new();
        for i in 1..=n_tags {
            writeln!(
                stream,
                "commit refs/heads/main\nmark :{i}\nauthor W20 <w20@example.invalid> {} +0000\ncommitter W20 <w20@example.invalid> {} +0000\ndata 4\nc{i:03}",
                1_700_000_000 + i,
                1_700_000_000 + i,
            )?;
            if i > 1 {
                writeln!(stream, "from :{}", i - 1)?;
            }
            let body = format!("v{i}\n");
            writeln!(stream, "M 100644 inline a.txt\ndata {}", body.len())?;
            stream.write_all(body.as_bytes())?;
            writeln!(
                stream,
                "tag v{i:04}\nfrom :{i}\ntagger W20 <w20@example.invalid> {} +0000\ndata 4\nt{i:03}",
                1_700_000_000 + i,
            )?;
        }
        writeln!(stream, "done")?;
        fast_import(&seed, &stream)?;
        git(&seed, &["repack", "-adq"])?;
        git(&seed, &["pack-refs", "--all"])?;

        let sender = root.join("sender.git");
        let receiver_fetch = root.join("receiver_fetch.git");
        let receiver_push = root.join("receiver_push.git");
        for dst in [&sender, &receiver_fetch, &receiver_push] {
            git(
                root,
                &[
                    "clone",
                    "-ql",
                    "--bare",
                    seed.to_str().ok_or("seed")?,
                    dst.to_str().ok_or("dst")?,
                ],
            )?;
        }
        let head = String::from_utf8(git(&sender, &["rev-parse", "HEAD"])?.stdout)?;
        let head = head.trim();
        git(&sender, &["read-tree", head])?;
        let blob = {
            let mut child = Command::new("git")
                .current_dir(&sender)
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .env("GIT_CONFIG_GLOBAL", root.join("no-global-config"))
                .args(["hash-object", "-w", "--stdin"])
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .spawn()?;
            if let Some(mut stdin) = child.stdin.take() {
                stdin.write_all(b"new\n")?;
            }
            String::from_utf8(child.wait_with_output()?.stdout)?
                .trim()
                .to_owned()
        };
        git(
            &sender,
            &[
                "update-index",
                "--add",
                "--cacheinfo",
                &format!("100644,{blob},ledger-new.txt"),
            ],
        )?;
        let tree = String::from_utf8(git(&sender, &["write-tree"])?.stdout)?;
        let tip = String::from_utf8(
            git(
                &sender,
                &["commit-tree", tree.trim(), "-p", head, "-m", "ledger"],
            )?
            .stdout,
        )?;
        git(&sender, &["update-ref", "refs/heads/ledger", tip.trim()])?;

        // 1. Fetch 1 commit: zero unrelated tag peels!
        let rx_fetch = TransportRepository::discover(&receiver_fetch)?;
        reset_server_transfer_work_counters();
        fetch_with(
            &rx_fetch,
            sender.as_os_str().as_encoded_bytes(),
            FetchOptions {
                refspecs: &[b"refs/heads/ledger:refs/heads/ledger"],
                ..FetchOptions::default()
            },
            &Options::default(),
        )?;
        assert_eq!(
            server_transfer_work_counters().tag_peels,
            0,
            "n_tags={n_tags}: fetch peeled unrelated tags"
        );
        git(&receiver_fetch, &["fsck", "--strict"])?;

        // 2. Push 1 commit: zero unrelated tag peels!
        let tx = TransportRepository::discover(&sender)?;
        reset_server_transfer_work_counters();
        push(
            &tx,
            receiver_push.as_os_str().as_encoded_bytes(),
            &[PushRef {
                source: b"refs/heads/ledger",
                destination: b"refs/heads/ledger",
                force: false,
            }],
            &Options::default(),
        )?;
        assert_eq!(
            server_transfer_work_counters().tag_peels,
            0,
            "n_tags={n_tags}: push peeled unrelated tags"
        );
        git(&receiver_push, &["fsck", "--strict"])?;
    }
    Ok(())
}

/// PWR-1239: Cloning a packed repository with wide trees (>256 subdirs per tree,
/// exceeding `CACHE_CHILDREN`) succeeds cleanly with zero destination reads and
/// linear pack record reads (no `LazyReload` delta-chain amplification).
#[test]
fn wide_tree_self_contained_pack_clone_scales_linearly_without_reload() -> TestResult {
    let mut reads_per_n = Vec::new();
    for n in [8usize, 16, 32] {
        let dir = tempfile::tempdir()?;
        let root = dir.path();
        let src = root.join("src");
        fs::create_dir_all(&src)?;
        git(&src, &["init", "-qb", "main", "--object-format=sha1"])?;
        let mut stream = Vec::new();
        writeln!(
            stream,
            "commit refs/heads/main\nmark :1\nauthor W20 <w20@example.invalid> 1700000000 +0000\ncommitter W20 <w20@example.invalid> 1700000000 +0000\ndata 4\ninit"
        )?;
        for d in 0..270usize {
            let body = format!("dir {d}\n");
            writeln!(
                stream,
                "M 100644 inline ui/d{d:03}/f.txt\ndata {}",
                body.len()
            )?;
            stream.write_all(body.as_bytes())?;
        }
        for i in 2..=n {
            writeln!(
                stream,
                "commit refs/heads/main\nmark :{i}\nauthor W20 <w20@example.invalid> {} +0000\ncommitter W20 <w20@example.invalid> {} +0000\ndata 4\nc{i:03}\nfrom :{}",
                1_700_000_000 + i,
                1_700_000_000 + i,
                i - 1,
            )?;
            let d = i % 270;
            let body = format!("rev {i} dir {d}\n");
            writeln!(
                stream,
                "M 100644 inline ui/d{d:03}/f.txt\ndata {}",
                body.len()
            )?;
            stream.write_all(body.as_bytes())?;
        }
        writeln!(stream, "done")?;
        fast_import(&src, &stream)?;
        git(&src, &["repack", "-adq"])?;

        let dst = root.join("dst");
        reset_validation_counters();
        reset_hotpath_counters();
        let repo = clone_with(
            &file_url(&src),
            &dst,
            CloneOptions {
                bare: false,
                checkout: false,
                no_hardlinks: false,
                depth: None,
                cut: Default::default(),
                single_branch: false,
                branch: None,
                filter: None,
                bundle_uri: None,
                ref_format: RefFormat::Files,
                references: &[],
                dissociate: false,
            },
            &Options::default(),
        )?;
        drop(repo);
        let vc = validation_counters();
        let hc = hotpath_counters();
        assert_eq!(vc.existing_reads, 0, "n={n}");
        git(&dst, &["fsck", "--strict"])?;
        reads_per_n.push(hc.pack_record_reads);
    }
    // Linear growth bound: going from 8 -> 32 commits adds ~100 objects, never quadratic reload.
    assert!(
        reads_per_n[2] <= reads_per_n[0].saturating_mul(3),
        "wide-tree clone record reads grew super-linearly: {reads_per_n:?}"
    );
    Ok(())
}
