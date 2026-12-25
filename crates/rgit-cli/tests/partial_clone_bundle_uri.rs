//! Black-box Git interoperability and promisor publication oracles.

#[allow(unused_imports)]
use crate::support;

use std::{
    fs,
    path::Path,
    process::{Command, Output},
};

#[cfg(debug_assertions)]
use support::git_command;
use support::{Result, git, rgit};

fn run(root: &Path, args: &[&str]) -> Result<Output> {
    let output = rgit(root, args)?;
    assert!(
        output.status.success(),
        "rgit {args:?}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    Ok(output)
}

fn id(root: &Path, revision: &str) -> Result<String> {
    Ok(
        String::from_utf8(git(root, &["rev-parse", revision])?.stdout)?
            .trim()
            .to_owned(),
    )
}

fn source(root: &Path, hash: &str, refs: &str) -> Result {
    fs::create_dir(root)?;
    git(
        root,
        &[
            "init",
            "-b",
            "main",
            "--object-format",
            hash,
            "--ref-format",
            refs,
        ],
    )?;
    for version in ["first", "second"] {
        commit(root, version)?;
    }
    git(root, &["branch", "older", "HEAD~"])?;
    git(root, &["config", "uploadpack.allowFilter", "true"])?;
    git(root, &["config", "uploadpack.allowAnySHA1InWant", "true"])?;
    Ok(())
}

fn commit(root: &Path, version: &str) -> Result {
    fs::write(root.join("mapped"), version.repeat(4096))?;
    fs::write(root.join("small"), version)?;
    git(root, &["add", "mapped", "small"])?;
    git(root, &["commit", "-m", version])?;
    Ok(())
}

fn file_url(path: &Path) -> String {
    let mut url = String::from("file://");
    let path = path.to_string_lossy().replace('\\', "/");
    if !path.starts_with('/') {
        url.push('/');
    }
    for byte in path.bytes() {
        if byte.is_ascii_alphanumeric() || b"/-_.:".contains(&byte) {
            url.push(char::from(byte));
        } else {
            use std::fmt::Write;
            let _ = write!(url, "%{byte:02X}");
        }
    }
    url
}

fn offline(root: &Path, args: &[&str]) -> Result<Output> {
    Ok(Command::new(env!("CARGO_BIN_EXE_rgit"))
        .arg("-C")
        .arg(root)
        .args(args)
        .env("GIT_NO_LAZY_FETCH", "1")
        .output()?)
}

fn pack_counts(repo: &Path) -> Result<(usize, usize, usize)> {
    let mut counts = (0, 0, 0);
    let dir = repo.join(".git/objects/pack");
    for entry in fs::read_dir(&dir)? {
        let path = entry?.path();
        match path.extension().and_then(std::ffi::OsStr::to_str) {
            Some("pack") => {
                counts.0 += 1;
                assert!(
                    path.with_extension("promisor").is_file(),
                    "{}",
                    path.display()
                );
            }
            Some("idx") => counts.1 += 1,
            Some("promisor") => counts.2 += 1,
            _ => {}
        }
    }
    Ok(counts)
}

// upstream=t5616
#[test]
fn partial_clones_interoperate_with_git_across_hashes_and_ref_backends() -> Result {
    for hash in ["sha1", "sha256"] {
        for refs in ["files", "reftable"] {
            let temp = tempfile::tempdir()?;
            let root = temp.path();
            let origin = root.join("source");
            source(&origin, hash, refs)?;
            let url = file_url(&origin);
            let mapped = id(&origin, "HEAD:mapped")?;
            let small = id(&origin, "HEAD:small")?;
            let tree = id(&origin, "HEAD^{tree}")?;
            for (index, spec) in ["blob:none", "tree:0", "blob:limit=64"]
                .into_iter()
                .enumerate()
            {
                let name = format!("rgit-{index}");
                let actual = root.join(&name);
                run(
                    root,
                    &[
                        "clone",
                        "--no-checkout",
                        "--ref-format",
                        refs,
                        "--filter",
                        spec,
                        &url,
                        &name,
                    ],
                )?;
                for (key, value) in [
                    ("core.repositoryformatversion", "1"),
                    ("extensions.partialClone", "origin"),
                    ("remote.origin.promisor", "true"),
                    ("remote.origin.partialclonefilter", spec),
                ] {
                    assert_eq!(
                        git(&actual, &["config", "--get", key])?.stdout,
                        format!("{value}\n").as_bytes()
                    );
                }
                assert_eq!(id(&actual, "HEAD")?, id(&origin, "HEAD")?);
                assert_eq!(pack_counts(&actual)?, (1, 1, 1));
                git(&actual, &["fsck", "--strict"])?;
                let missing = offline(&actual, &["cat-file", "-p", &mapped])?;
                assert!(!missing.status.success());
                assert!(String::from_utf8_lossy(&missing.stderr).contains("disabled"));
                assert_eq!(
                    offline(&actual, &["cat-file", "-p", &tree])?
                        .status
                        .success(),
                    spec != "tree:0"
                );
                assert_eq!(
                    offline(&actual, &["cat-file", "-p", &small])?
                        .status
                        .success(),
                    spec == "blob:limit=64"
                );

                let expected = git(&origin, &["cat-file", "-p", &mapped])?.stdout;
                assert_eq!(run(&actual, &["cat-file", "-p", &mapped])?.stdout, expected);
                assert_eq!(git(&actual, &["cat-file", "-p", &mapped])?.stdout, expected);
                let zero = "1".repeat(mapped.len());
                assert!(!rgit(&actual, &["cat-file", "-p", &zero])?.status.success());
                assert_eq!(pack_counts(&actual)?, (1, 1, 1));
            }
            let foreign = root.join("git-clone");
            git(
                root,
                &[
                    "clone",
                    "--no-checkout",
                    "--ref-format",
                    refs,
                    "--filter=blob:none",
                    &url,
                    "git-clone",
                ],
            )?;
            assert_eq!(
                run(&foreign, &["show", "HEAD~:mapped"])?.stdout,
                git(&origin, &["show", "HEAD~:mapped"])?.stdout,
            );
            assert_eq!(
                run(&foreign, &["diff", "HEAD~", "HEAD"])?.stdout,
                git(&origin, &["diff", "HEAD~", "HEAD"])?.stdout,
            );
            git(&foreign, &["fsck", "--strict"])?;
            run(
                root,
                &[
                    "clone",
                    "--ref-format",
                    refs,
                    "--filter=blob:none",
                    &url,
                    "checked",
                ],
            )?;
            assert_eq!(
                fs::read(root.join("checked/mapped"))?,
                b"second".repeat(4096)
            );
            assert_eq!(pack_counts(&root.join("checked"))?, (1, 1, 1));
        }
    }
    Ok(())
}

// upstream=t5616
#[test]
fn filtered_fetch_updates_tracking_and_checkout_batches_blobs() -> Result {
    let temp = tempfile::tempdir()?;
    let root = temp.path();
    let origin = root.join("source");
    source(&origin, "sha1", "files")?;
    run(root, &["clone", "./source", "client"])?;
    let client = root.join("client");
    commit(&origin, "third")?;
    run(&client, &["fetch", "--filter=blob:none"])?;
    assert_eq!(id(&client, "origin/main")?, id(&origin, "main")?);
    let mapped = id(&origin, "HEAD:mapped")?;
    assert!(
        !offline(&client, &["cat-file", "-p", &mapped])?
            .status
            .success()
    );
    run(&client, &["checkout", "--detach", "origin/main"])?;
    assert_eq!(fs::read(client.join("mapped"))?, b"third".repeat(4096));
    let entries =
        fs::read_dir(client.join(".git/objects/pack"))?.collect::<std::io::Result<Vec<_>>>()?;
    assert_eq!(
        entries
            .iter()
            .filter(|entry| entry
                .path()
                .extension()
                .is_some_and(|extension| extension == "promisor"))
            .count(),
        1
    );
    commit(&origin, "fourth")?;
    run(&client, &["fetch"])?;
    assert!(
        !offline(&client, &["cat-file", "-p", &id(&origin, "HEAD:mapped")?])?
            .status
            .success()
    );
    git(&client, &["fsck", "--strict"])?;
    Ok(())
}

#[test]
fn invalid_filter_and_bundle_urls_leave_the_clone_destination_absent() -> Result {
    let temp = tempfile::tempdir()?;
    let origin = temp.path().join("source");
    source(&origin, "sha1", "files")?;
    for value in [
        "",
        "tree:1",
        "blob:limit=+1",
        "blob:limit=18446744073709551616",
        "blob:none\n",
    ] {
        let output = rgit(
            temp.path(),
            &["clone", &format!("--filter={value}"), "source", "target"],
        )?;
        assert!(String::from_utf8_lossy(&output.stderr).contains("partial clone filter"));
        assert!(!temp.path().join("target").exists());
    }
    for value in [
        "file:///bundle",
        "http://127.0.0.1/bundle",
        "relative.bundle",
        "https://example.test/a/%2e%2e/b",
    ] {
        let output = rgit(
            temp.path(),
            &[
                "clone",
                &format!("--bundle-uri={value}"),
                "source",
                "target",
            ],
        )?;
        assert!(String::from_utf8_lossy(&output.stderr).contains("bundle URI"));
        assert!(!temp.path().join("target").exists());
    }
    Ok(())
}

#[cfg(debug_assertions)]
#[test]
fn partial_fetch_crash_leaves_no_unmarked_pack_and_preserves_tracking() -> Result {
    for cut in [
        "transport.promisor-before-pack",
        "transport.pack-before-index",
        "transport.fetch-before-refs",
    ] {
        let temp = tempfile::tempdir()?;
        let root = temp.path();
        let origin = root.join("source");
        source(&origin, "sha256", "reftable")?;
        run(
            root,
            &[
                "clone",
                "--filter=blob:none",
                "--no-checkout",
                "./source",
                "client",
            ],
        )?;
        let client = root.join("client");
        let old = id(&client, "origin/main")?;
        commit(&origin, "third")?;
        let output = Command::new(env!("CARGO_BIN_EXE_rgit"))
            .arg("-C")
            .arg(&client)
            .arg("fetch")
            .env("RGIT_FAILPOINT", cut)
            .output()?;
        assert!(!output.status.success(), "{cut}");
        assert_eq!(id(&client, "origin/main")?, old);
        let (packs, indexes, markers) = pack_counts(&client)?;
        assert_eq!(
            (packs, indexes, markers),
            match cut {
                "transport.promisor-before-pack" => (1, 1, 2),
                "transport.pack-before-index" => (2, 1, 2),
                _ => (2, 2, 2),
            }
        );
        let fsck = git_command(&client)
            .env("GIT_NO_LAZY_FETCH", "1")
            .args(["fsck", "--strict"])
            .output()?;
        assert!(
            fsck.status.success(),
            "{cut}: {}",
            String::from_utf8_lossy(&fsck.stderr)
        );
        // The failed process has exited. Remove only its stale locks.
        for entry in fs::read_dir(client.join(".git/objects/pack"))? {
            let path = entry?.path();
            if path
                .extension()
                .is_some_and(|extension| extension == "lock")
            {
                fs::remove_file(path)?;
            }
        }
        for path in [
            ".git/HEAD.lock",
            ".git/packed-refs.lock",
            ".git/refs/remotes/origin/main.lock",
            ".git/shallow.lock",
        ] {
            match fs::remove_file(client.join(path)) {
                Ok(()) => {}
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => return Err(e.into()),
            }
        }
        run(&client, &["fetch"])?;
        assert_eq!(id(&client, "origin/main")?, id(&origin, "main")?);
        git(&client, &["fsck", "--strict"])?;
    }
    Ok(())
}

#[cfg(target_os = "macos")]
#[test]
fn native_apfs_partial_fetch_and_materialization_preserve_live_and_unmapped_edits() -> Result {
    for hash in ["sha1", "sha256"] {
        for refs in ["files", "reftable"] {
            for phase in ["live", "final-unmap"] {
                let temp = tempfile::tempdir()?;
                let root = temp.path();
                let origin = root.join("source");
                source(&origin, hash, refs)?;
                run(
                    root,
                    &[
                        "clone",
                        "--filter=blob:none",
                        "--ref-format",
                        refs,
                        "./source",
                        "client",
                    ],
                )?;
                let client = root.join("client");
                let index = fs::read(client.join(".git/index"))?;
                let old = id(&client, "HEAD")?;
                let original = fs::read(client.join("mapped"))?;
                commit(&origin, "third")?;
                let next = id(&origin, "HEAD:mapped")?;
                let helper = Path::new(env!("CARGO_MANIFEST_DIR"))
                    .join("tests/lifecycle_support/apfs_write_gate.py");
                let mut command = Command::new("python3");
                command.arg("-I").arg(helper).arg(&client).arg(phase);
                for args in [
                    &["fetch", "--filter=blob:none"][..],
                    &["cat-file", "-p", &next][..],
                ] {
                    command
                        .args(["::command::", env!("CARGO_BIN_EXE_rgit"), "-C"])
                        .arg(&client)
                        .args(args);
                }
                let output = command.output()?;
                let evidence = String::from_utf8(output.stdout)?;
                if evidence.contains("STATUS SKIP") && std::env::var_os("CI").is_none() {
                    eprintln!("{hash}/{refs}: {evidence}");
                    continue;
                }
                assert!(
                    output.status.success(),
                    "{}",
                    String::from_utf8_lossy(&output.stderr)
                );
                assert!(evidence.contains("STATUS PASS"), "{evidence}");
                assert_eq!(evidence.matches("RESULT 0 ").count(), 2, "{evidence}");
                assert_eq!(
                    fs::read(client.join("mapped"))?,
                    original.iter().map(|byte| byte ^ 1).collect::<Vec<_>>()
                );
                assert_eq!(fs::read(client.join(".git/index"))?, index);
                assert_eq!(id(&client, "HEAD")?, old);
                assert_eq!(id(&client, "origin/main")?, id(&origin, "HEAD")?);
                assert_eq!(
                    offline(&client, &["cat-file", "-p", &next])?.stdout,
                    b"third".repeat(4096)
                );
                git(&client, &["fsck", "--strict"])?;
            }
        }
    }
    Ok(())
}

#[test]
fn cat_file_batches_available_full_ids_and_flushes_interactive_requests() -> Result {
    use std::{
        io::{BufRead, BufReader, Write},
        process::Stdio,
    };
    let temp = tempfile::tempdir()?;
    let root = temp.path();
    let origin = root.join("source");
    source(&origin, "sha1", "files")?;
    run(
        root,
        &["clone", "-n", "--filter=blob:none", "./source", "batch"],
    )?;
    let client = root.join("batch");
    let first = id(&origin, "HEAD:mapped")?;
    let second = id(&origin, "HEAD:small")?;
    let older = id(&origin, "HEAD~:small")?;
    let mut command = Command::new(env!("CARGO_BIN_EXE_rgit"));
    let mut child = command
        .arg("-C")
        .arg(&client)
        .args(["cat-file", "--batch-check"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()?;
    let mut stdin = child.stdin.take().ok_or("cat-file stdin")?;
    let mut stdout = BufReader::new(child.stdout.take().ok_or("cat-file stdout")?);
    stdin.write_all(format!("{first}\n{second}\n").as_bytes())?;
    let mut line = String::new();
    stdout.read_line(&mut line)?;
    assert_eq!(line, format!("{first} blob 24576\n"));
    line.clear();
    stdout.read_line(&mut line)?;
    assert_eq!(line, format!("{second} blob 6\n"));
    assert_eq!(pack_counts(&client)?, (1, 1, 1));
    writeln!(stdin, "{older}")?;
    line.clear();
    stdout.read_line(&mut line)?;
    assert_eq!(line, format!("{older} blob 5\n"));
    drop(stdin);
    assert!(child.wait()?.success());
    Ok(())
}

#[test]
fn detached_partial_clone_publishes_after_closing_staging_handles() -> Result {
    let temp = tempfile::tempdir()?;
    let root = temp.path();
    let origin = root.join("source");
    source(&origin, "sha1", "files")?;
    git(&origin, &["tag", "selected", "HEAD~"])?;

    run(
        root,
        &[
            "clone",
            "--filter=blob:none",
            "--branch=selected",
            "./source",
            "client",
        ],
    )?;
    let client = root.join("client");
    assert_eq!(id(&client, "HEAD")?, id(&origin, "selected")?);
    assert!(
        !rgit(&client, &["symbolic-ref", "-q", "HEAD"])?
            .status
            .success()
    );
    assert_eq!(fs::read(client.join("mapped"))?, b"first".repeat(4096));
    for entry in fs::read_dir(root)? {
        assert!(
            !entry?
                .file_name()
                .to_string_lossy()
                .starts_with(".rgit-clone-")
        );
    }
    Ok(())
}

#[test]
fn lazy_reads_keep_the_pack_catalog_readable_past_96_requests() -> Result {
    let temp = tempfile::tempdir()?;
    let origin = temp.path().join("source");
    source(&origin, "sha1", "files")?;
    for i in 0..100 {
        fs::write(origin.join(format!("blob-{i}")), i.to_string())?;
    }
    git(&origin, &["add", "."])?;
    git(&origin, &["commit", "-m", "many distinct blobs"])?;
    run(
        temp.path(),
        &["clone", "-n", "--filter=blob:none", "./source", "client"],
    )?;
    let client = temp.path().join("client");
    for i in 0..100 {
        let revision = format!("HEAD:blob-{i}");
        assert_eq!(
            run(&client, &["cat-file", "-p", &revision])?.stdout,
            i.to_string().as_bytes()
        );
    }
    assert_eq!(pack_counts(&client)?, (1, 1, 1));
    assert!(
        offline(&client, &["cat-file", "-p", "HEAD"])?
            .status
            .success()
    );
    git(&client, &["fsck", "--strict"])?;
    Ok(())
}

#[test]
fn filtered_checkout_retrieves_subtrees_below_an_already_present_root() -> Result {
    let temp = tempfile::tempdir()?;
    let origin = temp.path().join("source");
    source(&origin, "sha1", "files")?;
    fs::create_dir(origin.join("nested"))?;
    fs::write(origin.join("nested/file"), b"subtree contents")?;
    git(&origin, &["add", "."])?;
    git(&origin, &["commit", "-m", "add subtree"])?;
    git(&origin, &["tag", "root-tree", "HEAD^{tree}"])?;
    run(
        temp.path(),
        &["clone", "--filter=tree:0", "./source", "client"],
    )?;
    assert_eq!(
        fs::read(temp.path().join("client/nested/file"))?,
        b"subtree contents"
    );
    Ok(())
}

#[test]
fn partial_clone_can_push_a_fast_forward_with_promised_old_blobs() -> Result {
    let temp = tempfile::tempdir()?;
    let origin = temp.path().join("source");
    source(&origin, "sha1", "files")?;
    git(&origin, &["clone", "--bare", ".", "../receiver.git"])?;
    let receiver = temp.path().join("receiver.git");
    run(
        temp.path(),
        &["clone", "--filter=blob:none", "./receiver.git", "client"],
    )?;
    let client = temp.path().join("client");
    assert!(
        !offline(&client, &["cat-file", "-p", "HEAD~:mapped"])?
            .status
            .success()
    );
    commit(&client, "third")?;
    run(&client, &["push", "origin", "main"])?;
    assert_eq!(id(&receiver, "main")?, id(&client, "main")?);
    git(&receiver, &["fsck", "--strict"])?;
    Ok(())
}

#[test]
fn one_batch_can_fetch_from_two_promisors_in_effective_config() -> Result {
    let temp = tempfile::tempdir()?;
    let root = temp.path();
    let a = root.join("a");
    let b = root.join("b");
    source(&a, "sha1", "files")?;
    source(&b, "sha1", "files")?;
    commit(&a, "only in a")?;
    commit(&b, "only in b")?;
    run(root, &["init", "client"])?;
    let client = root.join("client");
    git(&client, &["config", "extensions.worktreeConfig", "true"])?;
    for (remote, scope) in [("a", "--local"), ("b", "--worktree")] {
        git(
            &client,
            &[
                "config",
                scope,
                &format!("remote.{remote}.url"),
                &format!("../{remote}"),
            ],
        )?;
        run(&client, &["fetch", "--filter=blob:none", remote])?;
    }
    let old = id(&a, "HEAD")?;
    let new = id(&b, "HEAD")?;
    let args = ["diff-tree", "-r", "--numstat", &old, &new];
    for (remote, commit) in [("a", &old), ("b", &new)] {
        let blob = id(&root.join(remote), "HEAD:small")?;
        assert!(
            !offline(&client, &["cat-file", "-p", &blob])?
                .status
                .success()
        );
        assert!(
            offline(&client, &["cat-file", "-t", commit])?
                .status
                .success()
        );
    }
    assert!(run(&client, &args)?.stdout.ends_with(b"1\t1\tsmall\n"));
    Ok(())
}

#[test]
fn unsupported_checkout_leaves_promised_blobs_unmaterialized() -> Result {
    let temp = tempfile::tempdir()?;
    let root = temp.path();
    let origin = root.join("source");
    source(&origin, "sha1", "files")?;
    run(
        root,
        &["clone", "-n", "--filter=blob:none", "./source", "client"],
    )?;
    let client = root.join("client");
    fs::create_dir_all(client.join(".git/info"))?;
    for rules in [
        b"mapped working-tree-encoding=UTF-16-UNKNOWN\n".as_slice(),
        b"mapped working-tree-encoding=SHIFT-JIS\n",
        b"mapped working-tree-encoding=ISO-8859-1\n",
    ] {
        fs::write(client.join(".git/info/attributes"), rules)?;
        let output = rgit(&client, &["checkout", "--force", "--detach", "HEAD"])?;
        assert!(!output.status.success());
        let diagnostic = String::from_utf8_lossy(&output.stderr);
        assert!(
            diagnostic.contains("conversion") || diagnostic.contains("working-tree-encoding"),
            "{diagnostic}"
        );
        assert!(
            !offline(&client, &["cat-file", "-p", "HEAD:mapped"])?
                .status
                .success()
        );
        assert_eq!(pack_counts(&client)?, (1, 1, 1));
    }
    Ok(())
}

#[cfg(unix)]
fn held<T>(value: &std::sync::Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    value
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// A TLS file server that records body requests and can withhold files.
#[cfg(unix)]
struct BundleHost {
    url: String,
    state: std::sync::Arc<HostState>,
    thread: Option<std::thread::JoinHandle<()>>,
}

#[cfg(unix)]
#[derive(Default)]
struct HostState {
    files: std::sync::Mutex<std::collections::BTreeMap<String, Vec<u8>>>,
    withheld: std::sync::Mutex<std::collections::BTreeSet<String>>,
    log: std::sync::Mutex<Vec<String>>,
    stop: std::sync::atomic::AtomicBool,
}

#[cfg(unix)]
impl BundleHost {
    fn new() -> Result<Self> {
        use rustls::pki_types::{CertificateDer, PrivatePkcs8KeyDer};
        use std::sync::{Arc, atomic::Ordering};
        #[expect(deprecated, reason = "the fixture uses the client's ring provider")]
        let provider = rustls::crypto::ring::default_provider();
        let config = rustls::ServerConfig::builder_with_provider(Arc::new(provider))
            .with_safe_default_protocol_versions()?
            .with_no_client_auth()
            .with_single_cert(
                vec![CertificateDer::from(
                    include_bytes!("transport_fixtures/test-loopback.der").as_slice(),
                )],
                PrivatePkcs8KeyDer::from(
                    include_bytes!("transport_fixtures/test-loopback.pkcs8").as_slice(),
                )
                .into(),
            )?;
        let config = Arc::new(config);
        let listener = std::net::TcpListener::bind(("127.0.0.1", 0))?;
        let url = format!("https://{}", listener.local_addr()?);
        let state = Arc::new(HostState::default());
        let thread = std::thread::spawn({
            let state = Arc::clone(&state);
            move || {
                for socket in listener.incoming().flatten() {
                    if state.stop.load(Ordering::Acquire) {
                        break;
                    }
                    let (state, config) = (Arc::clone(&state), Arc::clone(&config));
                    std::thread::spawn(move || {
                        // Clients may abandon a connection at any point.
                        let _ = state.serve(socket, config);
                    });
                }
            }
        });
        Ok(Self {
            url,
            state,
            thread: Some(thread),
        })
    }

    /// Take the bodies requested since the last call.
    fn requested(&self) -> std::collections::BTreeSet<String> {
        std::mem::take(&mut *held(&self.state.log))
            .into_iter()
            .collect()
    }
}

#[cfg(unix)]
impl HostState {
    fn serve(
        &self,
        socket: std::net::TcpStream,
        config: std::sync::Arc<rustls::ServerConfig>,
    ) -> Result {
        use std::io::{BufRead, BufReader, Write};
        socket.set_read_timeout(Some(std::time::Duration::from_secs(10)))?;
        let mut tls = rustls::StreamOwned::new(rustls::ServerConnection::new(config)?, socket);
        let mut lines = Vec::new();
        for line in BufReader::new(&mut tls).lines() {
            let line = line?;
            if line.is_empty() {
                break;
            }
            lines.push(line);
        }
        let mut words = lines.first().ok_or("request")?.split(' ');
        let (method, path) = (words.next().ok_or("method")?, words.next().ok_or("path")?);
        let name = path.trim_start_matches('/').to_owned();
        let body = held(&self.files).get(&name).cloned();
        let withheld = held(&self.withheld).contains(&name);
        if method == "GET" {
            held(&self.log).push(name);
        }
        match body {
            Some(body) if !withheld => {
                write!(
                    tls,
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    body.len()
                )?;
                if method == "GET" {
                    tls.write_all(&body)?;
                }
            }
            _ => tls.write_all(
                b"HTTP/1.1 500 Withheld\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
            )?,
        }
        tls.conn.send_close_notify();
        tls.flush()?;
        Ok(())
    }
}

#[cfg(unix)]
impl Drop for BundleHost {
    fn drop(&mut self) {
        self.state
            .stop
            .store(true, std::sync::atomic::Ordering::Release);
        let _ = std::net::TcpStream::connect(self.url.trim_start_matches("https://"));
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

/// C Git decides which bundles each list needs. Every other bundle then
/// returns an error, so an extra dependency in rgit fails the operation.
#[cfg(unix)]
#[test]
fn creation_token_lists_need_the_same_bundles_as_git() -> Result {
    use base64::{Engine, engine::general_purpose::STANDARD};
    use std::collections::BTreeSet;
    const COMMITS: u64 = 6;
    let temp = tempfile::tempdir()?;
    let root = temp.path();
    let ca = include_bytes!("transport_fixtures/test-ca.der");
    fs::write(root.join("ca.der"), ca)?;
    fs::write(
        root.join("ca.pem"),
        format!(
            "-----BEGIN CERTIFICATE-----\n{}\n-----END CERTIFICATE-----\n",
            STANDARD.encode(ca)
        ),
    )?;
    let host = BundleHost::new()?;
    let origin = root.join("origin");
    fs::create_dir(&origin)?;
    git(&origin, &["init", "-b", "main"])?;
    for n in 1..=COMMITS {
        fs::write(origin.join("file"), n.to_string())?;
        git(&origin, &["add", "file"])?;
        git(&origin, &["commit", "-m", &n.to_string()])?;
        git(&origin, &["tag", &format!("t{n}")])?;
    }
    git(
        &origin,
        &["config", "uploadpack.advertiseBundleURIs", "true"],
    )?;
    let config = origin.join(".git/config");
    let settings = fs::read_to_string(&config)?;
    let url = file_url(&origin);
    let runs = std::env::var("RGIT_MBT_RUNS")
        .ok()
        .and_then(|value| value.parse().ok())
        .unwrap_or(10);
    let (mut stopped_early, mut incomplete) = (0, 0);
    // In seed 51 an older bundle needs a commit that only a newer one supplies.
    // C Git 2.56.1 abandons that list.
    for seed in (0..runs).chain((runs <= 51).then_some(51)) {
        let mut state: u64 = seed;
        let mut below = |limit: u64| {
            // SplitMix64 keeps each scenario reproducible from its seed.
            state = state.wrapping_add(0x9e37_79b9_7f4a_7c15);
            let mut z = state;
            z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
            z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
            (z ^ (z >> 31)) % limit
        };
        let mode = ["all", "any"][below(2) as usize];
        let mut list =
            format!("[bundle]\n version = 1\n mode = {mode}\n heuristic = creationToken\n");
        let mut files = std::collections::BTreeMap::new();
        let mut spans = Vec::new();
        for n in 1..=COMMITS {
            if below(8) == 0 {
                continue;
            }
            // Self-contained, incremental, or reaching further back.
            let base = match below(4) {
                0 => 0,
                1 | 2 => n - 1,
                _ => below(n),
            };
            let name = format!("s{seed}-{n}");
            git(&origin, &["branch", "-f", "tip", &format!("t{n}")])?;
            let path = root.join("bundle");
            let mut args = vec![
                "bundle",
                "create",
                "-q",
                path.to_str().ok_or("path")?,
                "tip",
            ];
            let exclude = format!("^t{base}");
            if base != 0 {
                args.push(&exclude);
            }
            git(&origin, &args)?;
            files.insert(name.clone(), fs::read(&path)?);
            spans.push((base, n));
            list.push_str(&format!(
                "[bundle \"{name}\"]\n uri = {}/{name}\n creationToken = {}\n",
                host.url,
                n * 10 + below(5)
            ));
        }
        git(&origin, &["branch", "-D", "tip"]).ok();
        if files.is_empty() {
            continue;
        }
        let names: BTreeSet<_> = files.keys().cloned().collect();
        files.insert("list".into(), list.clone().into_bytes());
        *held(&host.state.files) = files;
        held(&host.state.withheld).clear();
        fs::write(&config, format!("{settings}{list}"))?;

        // A clone starts empty. A fetch may already hold older commits.
        let history = below(COMMITS);
        let (expected, actual) = (
            root.join(format!("git-{seed}")),
            root.join(format!("rgit-{seed}")),
        );
        for client in [&expected, &actual] {
            fs::create_dir(client)?;
            git(client, &["init", "-b", "main"])?;
            git(client, &["remote", "add", "origin", &url])?;
            if history != 0 {
                git(
                    client,
                    &["fetch", "--no-tags", &url, &format!("t{history}")],
                )?;
            }
        }
        git(
            &expected,
            &["config", "fetch.bundleURI", &format!("{}/list", host.url)],
        )?;
        host.requested();
        let output = support::git_command(&expected)
            .env("GIT_SSL_CAINFO", root.join("ca.pem"))
            .args(["fetch", "origin"])
            .output()?;
        assert!(output.status.success(), "seed {seed}: {output:?}");
        let mut needed = host.requested();
        assert!(
            needed.remove("list"),
            "seed {seed}: C Git skipped the list: {output:?}"
        );
        // C Git records the newest token only after a complete walk.
        let complete = support::git_command(&expected)
            .args(["config", "fetch.bundleCreationToken"])
            .output()?
            .status
            .success();
        stopped_early += usize::from(complete && needed.len() < names.len());
        incomplete += usize::from(!complete);
        *held(&host.state.withheld) = names.difference(&needed).cloned().collect();

        let output = Command::new(env!("CARGO_BIN_EXE_rgit"))
            .arg("-C")
            .arg(&actual)
            .args(["-c", "transfer.bundleURI=true", "fetch", "origin"])
            .env("RGIT_HTTP_CA_DER", root.join("ca.der"))
            .output()?;
        let error = String::from_utf8_lossy(&output.stderr);
        let requested = host.requested();
        let context = format!(
            "seed {seed} history {history}\n{list}\nneeded {needed:?}\nrequested {requested:?}\n{error}"
        );
        // Walk down to the first bundle whose base exists, then install the
        // walked bundles in any order that satisfies their prerequisites.
        let mut present: BTreeSet<_> = (0..=history).collect();
        let first = spans
            .iter()
            .rposition(|(base, _)| present.contains(base))
            .unwrap_or(0);
        let mut walked = spans.split_off(first);
        while let Some(next) = walked.iter().position(|(base, _)| present.contains(base)) {
            let (base, tip) = walked.remove(next);
            present.extend(base + 1..=tip);
        }
        let installable = walked.is_empty();
        // C Git gives up on some lists that a different order can install.
        assert!(installable || !complete, "{context}");
        assert_eq!(output.status.success(), installable, "{context}");
        if complete {
            assert!(requested.is_superset(&needed), "{context}");
        }
        if installable {
            assert_eq!(id(&actual, "origin/main")?, id(&origin, "main")?);
            git(&actual, &["fsck", "--strict"])?;
        } else {
            // C Git warns and fetches everything from the origin. rgit's
            // documented contract is to stop at an unusable list.
            assert!(error.contains("prerequisites"), "{context}");
        }
    }
    if runs >= 10 {
        assert!(
            stopped_early > 0 && incomplete > 0,
            "{stopped_early} {incomplete}"
        );
    }
    Ok(())
}
