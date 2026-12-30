//! Independent Git fixtures for filtered transfers and sparse clones.
use std::{fs, path::Path};

use crate::{
    support::{Result, git, git_command, rgit},
    transport_local::file_url,
};

fn run(root: &Path, args: &[&str]) -> Result<Vec<u8>> {
    let result = rgit(root, args)?;
    assert!(
        result.status.success(),
        "rgit {args:?}: {}",
        String::from_utf8_lossy(&result.stderr)
    );
    Ok(result.stdout)
}

fn seed(root: &Path, hash: &str) -> Result<String> {
    git(
        root,
        &["init", "-b", "main", "--object-format", hash, "source"],
    )?;
    let src = root.join("source");
    git(&src, &["config", "uploadpack.allowFilter", "true"])?;
    fs::create_dir(src.join("sub"))?;
    fs::write(src.join("Makefile"), b"all:\n")?;
    fs::write(src.join("sub/file"), vec![1; 4096])?;
    git(&src, &["add", "."])?;
    git(&src, &["commit", "-m", "base"])?;
    file_url(&src)
}

fn present(repo: &Path, object: &str) -> Result<bool> {
    Ok(git_command(repo)
        .env("GIT_NO_LAZY_FETCH", "1")
        .args(["cat-file", "-e", object])
        .output()?
        .status
        .success())
}

#[test]
fn sparse_clone_matches_git_before_any_nested_blob_is_read() -> Result {
    for hash in ["sha1", "sha256"] {
        let tmp = tempfile::tempdir()?;
        let root = tmp.path();
        let url = seed(root, hash)?;
        for (n, flags) in [
            vec![],
            vec!["--filter=blob:none", "--depth=1"],
            vec!["--no-checkout"],
            vec!["--filter=tree:0", "--depth=1", "--origin", "upstream"],
        ]
        .into_iter()
        .enumerate()
        {
            let actual = format!("actual{n}");
            let expected = format!("expected{n}");
            let mut args = vec!["clone", "--sparse"];
            args.extend(flags);
            args.extend([url.as_str(), &actual]);
            run(root, &args)?;
            args.pop();
            args.push(&expected);
            git(root, &args)?;
            let a = root.join(actual);
            let b = root.join(expected);
            assert_eq!(
                fs::read(a.join(".git/info/sparse-checkout"))?,
                fs::read(b.join(".git/info/sparse-checkout"))?
            );
            assert_eq!(
                git(&a, &["ls-files", "-t"])?.stdout,
                git(&b, &["ls-files", "-t"])?.stdout
            );
            assert_eq!(a.join("Makefile").exists(), n != 2);
            assert!(!a.join("sub").exists());
            if n == 1 || n == 3 {
                assert!(!present(&a, "HEAD:sub/file")?);
                assert_eq!(fs::read(a.join("Makefile"))?, b"all:\n");
            }
        }
    }
    Ok(())
}

#[cfg(debug_assertions)]
#[test]
fn sparse_initialization_crashes_leave_the_clone_unpublished() -> Result {
    let tmp = tempfile::tempdir()?;
    let root = tmp.path();
    let url = seed(root, "sha1")?;
    let args = [
        "clone",
        "--sparse",
        "--filter=blob:none",
        "--depth=1",
        &url,
        "retry",
    ];
    for point in [
        "sparse-checkout.patterns",
        "sparse-checkout.config",
        "transport.clone-before-publish",
    ] {
        let output = std::process::Command::new(env!("CARGO_BIN_EXE_rgit"))
            .current_dir(root)
            .args(args)
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", root.join("none"))
            .env("RGIT_FAILPOINT", format!("{point}:abort"))
            .output()?;
        crate::lifecycle_support::crash::expect_abort(&output, point)?;
        assert!(!root.join("retry").exists());
    }
    run(root, &args)?;
    git(&root.join("retry"), &["fsck", "--strict"])?;
    assert!(!root.join("retry/sub").exists());
    Ok(())
}

#[test]
fn fetch_head_to_branch_and_blob_units() -> Result {
    for hash in ["sha1", "sha256"] {
        let tmp = tempfile::tempdir()?;
        let root = tmp.path();
        let url = seed(root, hash)?;
        git(
            root,
            &["init", "-b", "main", "--object-format", hash, "client"],
        )?;
        let repo = root.join("client");
        run(&repo, &["fetch", "--depth=1", &url, "HEAD:refs/heads/tip"])?;
        assert_eq!(
            git(&repo, &["rev-parse", "tip"])?.stdout,
            git(&root.join("source"), &["rev-parse", "HEAD"])?.stdout
        );
        assert!(
            !rgit(&repo, &["fetch", &url, "HEAD:refs/heads/main"])?
                .status
                .success()
        );
        let src = root.join("source");
        let args = ["rev-list", "--objects", "--filter=blob:limit=4k", "HEAD"];
        assert_eq!(run(&src, &args)?, git(&src, &args)?.stdout);
        for command in ["fetch", "fetch-pack"] {
            git(
                root,
                &["init", "-b", "main", "--object-format", hash, command],
            )?;
            let target = root.join(command);
            git(&target, &["remote", "add", "origin", &url])?;
            if command == "fetch" {
                run(&target, &["fetch", "--filter=blob:limit=4k", "origin"])?;
            } else {
                run(
                    &target,
                    &[
                        "fetch-pack",
                        "--keep",
                        "--filter=blob:limit=4k",
                        &url,
                        "refs/heads/main",
                    ],
                )?;
            }
            let tip = String::from_utf8(git(&src, &["rev-parse", "HEAD"])?.stdout)?;
            assert!(present(&target, &format!("{}:Makefile", tip.trim()))?);
            assert!(!present(&target, &format!("{}:sub/file", tip.trim()))?);
        }
        for (i, spec) in ["4k", "4K", "1M", "1g"].into_iter().enumerate() {
            let dest = format!("client-{i}");
            run(
                root,
                &[
                    "clone",
                    "--no-checkout",
                    &format!("--filter=blob:limit={spec}"),
                    &url,
                    &dest,
                ],
            )?;
            let clone = root.join(dest);
            assert!(present(&clone, "HEAD:Makefile")?);
            assert_eq!(present(&clone, "HEAD:sub/file")?, !spec.starts_with('4'));
        }
        for spec in ["4kb", "k", "18446744073709551615G"] {
            assert!(
                !rgit(
                    root,
                    &[
                        "clone",
                        &format!("--filter=blob:limit={spec}"),
                        &url,
                        "invalid"
                    ]
                )?
                .status
                .success()
            );
            assert!(!root.join("invalid").exists());
        }
    }
    Ok(())
}

fn work(root: &Path, args: &[&str]) -> Result<rgit_core::transport::ServerTransferWorkCounters> {
    rgit_core::transport::reset_validation_counters();
    rgit_core::transport::reset_server_transfer_work_counters();
    // The counters are thread-local, so never send this operation to a child.
    let result = rgit_cli::run_in_process(rgit_cli::RunRequest {
        cwd: root.to_owned(),
        args: args.iter().map(Into::into).collect(),
        env: vec![
            ("GIT_CONFIG_NOSYSTEM".into(), Some("1".into())),
            (
                "GIT_CONFIG_GLOBAL".into(),
                Some(root.join("no-global-config").into_os_string()),
            ),
        ],
        stdin: Vec::new(),
    });
    assert_eq!(
        result.status_code,
        0,
        "{args:?} {}",
        String::from_utf8_lossy(&result.stderr)
    );
    Ok(rgit_core::transport::server_transfer_work_counters())
}

#[test]
fn filtered_clone_and_point_reads_scale_with_selected_objects() -> Result {
    for n in [8, 16, 32] {
        let tmp = tempfile::tempdir()?;
        let root = tmp.path();
        let url = seed(root, "sha1")?;
        let src = root.join("source");
        for i in 0..n {
            let dir = src.join(format!("dir{i}"));
            fs::create_dir(&dir)?;
            fs::write(dir.join("data"), format!("item {i}"))?;
        }
        git(&src, &["tag", "-a", "old", "-m", "unrelated"])?;
        git(&src, &["add", "."])?;
        git(&src, &["commit", "-m", "next"])?;
        git(&src, &["repack", "-ad"])?;
        git(&src, &["pack-refs", "--all"])?;
        let trees = work(
            root,
            &[
                "clone",
                "--filter=tree:0",
                "--depth=1",
                "--no-checkout",
                &url,
                "trees",
            ],
        )?;
        assert_eq!(trees.tag_peels, 0);
        assert_eq!(trees.filtered_reads, 1);
        let lazy = work(&root.join("trees"), &["show", "HEAD:Makefile"])?;
        assert_eq!(lazy.filtered_reads, 2, "{lazy:?}");
        assert!(!present(&root.join("trees"), "HEAD:sub")?);
        let blobs = work(
            root,
            &[
                "clone",
                "--filter=blob:none",
                "--depth=1",
                "--no-checkout",
                &url,
                "blobs",
            ],
        )?;
        assert_eq!(blobs.tag_peels, 0);
        assert_eq!(blobs.filtered_reads, n + 3);

        // A v2 client asking for a root blob must still prove reachability
        // when allowAnySHA1InWant is off. No siblings need to be read.
        use rgit_core::{
            store,
            transport::server::{self, Protocol, ServiceMode},
        };
        let repo = server::open(&src)?;
        let want = String::from_utf8(git(&src, &["rev-parse", "HEAD:Makefile"])?.stdout)?;
        let request = format!(
            "0012command=fetch\n00010032want {}\n0012filter tree:0\n0009done\n0000",
            want.trim()
        );
        store::reset_hotpath_counters();
        let mut response = Vec::new();
        server::upload_pack(
            &repo,
            Protocol::V2,
            ServiceMode::Stateless,
            &mut request.as_bytes(),
            &mut response,
        )?;
        let reads = store::hotpath_counters();
        assert!(response.windows(4).any(|w| w == b"PACK"));
        assert_eq!(reads.odb_tree_reads, 1, "{reads:?}");
        assert_eq!(reads.odb_blob_reads, 1, "{reads:?}");
        assert_eq!(reads.pack_verifies, 0);
    }
    Ok(())
}

#[test]
fn incremental_push_probes_only_changed_paths_in_wide_trees() -> Result {
    for n in [64, 128, 256] {
        let tmp = tempfile::tempdir()?;
        let root = tmp.path();
        seed(root, "sha1")?;
        let src = root.join("source");
        for i in 0..n {
            fs::write(src.join(format!("sub/item{i}")), format!("{i}"))?;
        }
        git(&src, &["add", "."])?;
        git(&src, &["commit", "-m", "wide"])?;
        git(root, &["clone", "--bare", "source", "receiver"])?;
        fs::write(src.join("sub/file"), "new")?;
        git(&src, &["commit", "-am", "change one"])?;
        let sender = work(&src, &["push", "../receiver", "main"])?;
        let delta = rgit_core::transport::validation_counters();
        assert_eq!(delta.aligned_trees, 2, "{delta:?}");
        assert_eq!(delta.existing_blob_checks, 0);
        assert!(
            delta.rows <= 8 && (1..=4).contains(&sender.delta_probes),
            "{delta:?} {sender:?}"
        );
        git(&root.join("receiver"), &["fsck", "--strict"])?;
    }
    Ok(())
}

#[test]
fn gitdir_headers_are_scoped_and_stop_at_origin_redirects() -> Result {
    use rgit_core::transport::{self, Options, TransportRepository};
    use rustls::pki_types::{CertificateDer, PrivatePkcs8KeyDer};
    use std::{
        io::{BufRead, BufReader, Write},
        net::TcpListener,
        thread,
        time::Duration,
    };

    let tmp = tempfile::tempdir()?;
    let root = tmp.path();
    git(root, &["init", "-b", "main"])?;
    let listener = TcpListener::bind("127.0.0.1:0")?;
    let other = TcpListener::bind("127.0.0.1:0")?;
    let url = format!("https://{}", listener.local_addr()?);
    let redirect = other.local_addr()?;
    fs::write(
        root.join(".git/auth"),
        format!(
            r#"[http]
    extraHeader = X-Old: cleared
[http "{url}/"]
    extraHeader = X-Parent: skipped
[http "{url}/org"]
    extraHeader =
    extraHeader = Authorization: Basic dGVzdDp0ZXN0
    extraHeader = X-Multi: one
    extraHeader = X-Multi: two
[http "{url}/org/re"]
    extraHeader = X-Partial: skipped
[http "https://{redirect}"]
    extraHeader = X-Other: skipped
"#
        ),
    )?;
    git(root, &["config", "includeIf.gitdir:**/.git.path", "auth"])?;
    let repo = TransportRepository::discover(root)?;
    let opts = Options {
        config_overrides: Some(vec![]),
        https_roots: vec![include_bytes!("transport_fixtures/test-ca.der").to_vec()],
        ..Default::default()
    };
    #[expect(deprecated, reason = "match the loopback test TLS provider")]
    let provider = rustls::crypto::ring::default_provider();
    let tls = rustls::ServerConfig::builder_with_provider(std::sync::Arc::new(provider))
        .with_safe_default_protocol_versions()?
        .with_no_client_auth()
        .with_single_cert(
            vec![CertificateDer::from(
                &include_bytes!("transport_fixtures/test-loopback.der")[..],
            )],
            PrivatePkcs8KeyDer::from(&include_bytes!("transport_fixtures/test-loopback.pkcs8")[..])
                .into(),
        )?;
    let server = thread::spawn(move || -> std::io::Result<String> {
        let (socket, _) = listener.accept()?;
        socket.set_read_timeout(Some(Duration::from_secs(5)))?;
        let conn = rustls::ServerConnection::new(tls.into()).map_err(std::io::Error::other)?;
        let mut stream = rustls::StreamOwned::new(conn, socket);
        let mut req = String::new();
        let mut reader = BufReader::new(&mut stream);
        while !req.ends_with("\r\n\r\n") && reader.read_line(&mut req)? != 0 {}
        write!(
            stream,
            "HTTP/1.1 302 Found\r\nLocation: https://{redirect}/org/repo/info/refs?service=git-upload-pack\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
        )?;
        stream.flush()?;
        Ok(req)
    });
    let result = transport::ls_remote(Some(&repo), format!("{url}/org/repo").as_bytes(), &opts);
    assert!(
        matches!(
            result,
            Err(transport::Error::Protocol(
                "redirect must preserve origin and use discovery"
            ))
        ),
        "{:?}",
        result.err()
    );
    let headers = server
        .join()
        .map_err(|_| "loopback server panicked")??
        .to_ascii_lowercase();
    assert!(
        headers.contains("authorization: basic dgvzddp0zxn0"),
        "{headers}"
    );
    assert!(headers.contains("x-multi: one") && headers.contains("x-multi: two"));
    assert!(!headers.contains("skipped") && !headers.contains("cleared"));
    other.set_nonblocking(true)?;
    assert!(matches!(other.accept(),Err(e) if e.kind()==std::io::ErrorKind::WouldBlock));
    Ok(())
}
