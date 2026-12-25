//! Independent transport observations. C Git creates every source and reads
//! the resulting stores, including destinations populated by rgit.

use crate::{
    support::{Result, fixture, git, git_command, rgit, same},
    transport_http::Server,
    transport_local::file_url,
    transport_remote_fetch_head::Daemon,
};
use std::{
    fs,
    io::{BufRead, BufReader, Write},
    net::TcpListener,
    path::Path,
    process::Output,
    thread,
    time::Duration,
};

fn ok(root: &Path, args: &[&str]) -> Result<Output> {
    let out = rgit(root, args)?;
    assert!(out.status.success(), "{args:?} {out:?}");
    Ok(out)
}

fn reject(root: &Path, args: &[&str]) -> Result<Output> {
    let out = rgit(root, args)?;
    assert_eq!(out.status.code(), Some(128), "{args:?} {out:?}");
    Ok(out)
}

fn refs(root: &Path) -> Result<Vec<u8>> {
    Ok(git(root, &["for-each-ref", "--format=%(refname) %(objectname)"])?.stdout)
}

fn id(root: &Path, rev: &str) -> Result<String> {
    Ok(
        String::from_utf8(git(root, &["rev-parse", "--verify", rev])?.stdout)?
            .trim()
            .to_owned(),
    )
}

fn compare_stores(root: &Path) -> Result {
    let ours = root.join("ours");
    let control = root.join("control");
    assert_eq!(refs(&ours)?, refs(&control)?);
    assert_eq!(id(&ours, "HEAD")?, id(&control, "HEAD")?);
    git(&ours, &["fsck", "--strict"])?;
    Ok(())
}

fn clients(root: &Path) -> Result {
    for name in ["control", "ours"] {
        git(root, &["clone", "--no-local", ".", name])?;
        let path = root.join(name);
        git(&path, &["config", "user.name", "Client"])?;
        git(&path, &["config", "user.email", "client@example.invalid"])?;
    }
    Ok(())
}

fn advance(root: &Path) -> Result {
    fs::write(root.join("file.txt"), b"changed\n")?;
    git(root, &["commit", "-am", "advance"])?;
    Ok(())
}

// upstream=t5413
#[test]
fn connectivity_skips_gitlinks_but_requires_every_blob() -> Result {
    for hash in ["sha1", "sha256"] {
        let source = fixture(hash)?;
        let root = source.path();
        clients(root)?;
        let foreign = "1".repeat(id(root, "HEAD")?.len());
        git(
            root,
            &[
                "update-index",
                "--add",
                "--cacheinfo",
                &format!("160000,{foreign},module"),
            ],
        )?;
        git(root, &["commit", "-m", "external repository"])?;
        let ours = root.join("ours");
        git(&root.join("control"), &["fetch"])?;
        ok(&ours, &["fetch"])?;
        compare_stores(root)?;
        let before = refs(&ours)?;
        let head = fs::read(ours.join(".git/FETCH_HEAD"))?;
        advance(root)?;
        let blob = id(root, "HEAD:file.txt")?;
        fs::remove_file(root.join(".git/objects").join(&blob[..2]).join(&blob[2..]))?;
        assert!(
            !git_command(&root.join("control"))
                .arg("fetch")
                .output()?
                .status
                .success()
        );
        reject(&ours, &["fetch"])?;
        assert_eq!(before, refs(&ours)?);
        assert_eq!(head, fs::read(ours.join(".git/FETCH_HEAD"))?);
        git(&ours, &["fsck", "--strict"])?;
    }
    Ok(())
}

// upstream=t5500
#[test]
fn depth_cuts_keep_all_requested_tips_and_deepen() -> Result {
    for hash in ["sha1", "sha256"] {
        let source = fixture(hash)?;
        let root = source.path();
        advance(root)?;
        git(root, &["commit", "--allow-empty", "-m", "third"])?;
        let url = file_url(root)?;
        git(
            root,
            &[
                "init",
                "--bare",
                &format!("--object-format={hash}"),
                "pack.git",
            ],
        )?;
        let pack = root.join("pack.git");
        git(&pack, &["fetch-pack", "--depth=1", "--all", &url])?;
        let args = ["clone", "--depth=1", "--no-single-branch", &url];
        git(root, &[&args[..], &["control"]].concat())?;
        ok(root, &[&args[..], &["ours"]].concat())?;
        let ours = root.join("ours");
        let control = root.join("control");
        for branch in ["main", "other"] {
            let tip = id(root, branch)?;
            assert_eq!(
                git(&pack, &["rev-list", &tip])?.stdout,
                git(&ours, &["rev-list", &tip])?.stdout
            );
        }
        for flags in [None, Some("--deepen=1"), Some("--unshallow")] {
            if let Some(flag) = flags {
                git(&control, &["fetch", flag])?;
                ok(&ours, &["fetch", flag])?;
            }
            compare_stores(root)?;
            for dir in [&ours, &control] {
                assert_eq!(id(dir, "origin/other")?, id(root, "other")?);
            }
            assert_eq!(
                git(&ours, &["rev-list", "HEAD"])?.stdout,
                git(&control, &["rev-list", "HEAD"])?.stdout
            );
            assert_eq!(
                ours.join(".git/shallow").exists(),
                control.join(".git/shallow").exists()
            );
        }
        git(&control, &["fetch", "--deepen=0"])?;
        ok(&ours, &["fetch", "--deepen=0"])?;
        compare_stores(root)?;
        for flag in ["--depth=0", "--deepen=-1"] {
            assert!(
                !git_command(&control)
                    .args(["fetch", flag])
                    .output()?
                    .status
                    .success()
            );
            assert!(!rgit(&ours, &["fetch", flag])?.status.success());
        }
    }
    Ok(())
}

// upstream=t5504
#[test]
fn strict_fetch_refuses_malformed_commit_before_publication() -> Result {
    let source = fixture("sha1")?;
    let root = source.path();
    clients(root)?;
    let body = format!(
        "tree {}\nparent {}\nauthor Missing 1 +0000\ncommitter Test <t@example.invalid> 1 +0000\n\ninvalid identity\n",
        id(root, "HEAD^{tree}")?,
        id(root, "HEAD")?
    );
    fs::write(root.join("bad-commit"), body)?;
    let bad = String::from_utf8(
        git(
            root,
            &[
                "hash-object",
                "--literally",
                "-t",
                "commit",
                "-w",
                "bad-commit",
            ],
        )?
        .stdout,
    )?;
    git(root, &["update-ref", "refs/heads/main", bad.trim()])?;
    let ours = root.join("ours");
    let before = refs(&ours)?;
    for key in ["fetch.fsckObjects=true", "transfer.fsckObjects=true"] {
        let args = ["-c", key, "fetch", "origin"];
        let control = git_command(&root.join("control")).args(args).output()?;
        assert!(!control.status.success(), "{control:?}");
        let out = reject(&ours, &args)?;
        assert!(
            String::from_utf8_lossy(&out.stderr).contains("missingEmail"),
            "{out:?}"
        );
        assert_eq!(before, refs(&ours)?);
        assert!(
            !git_command(&ours)
                .args(["cat-file", "-e", bad.trim()])
                .output()?
                .status
                .success()
        );
        assert!(!ours.join(".git/FETCH_HEAD").exists());
    }
    Ok(())
}

// upstream=t5505
#[test]
fn remote_url_lists_and_prune_preview() -> Result {
    let source = fixture("sha1")?;
    let root = source.path();
    git(root, &["clone", "--bare", ".", "up.git"])?;
    git(root, &["remote", "add", "up", "./up.git"])?;
    git(root, &["fetch", "up"])?;
    for (key, value) in [
        ("url", "./backup.git"),
        ("pushurl", "./primary.git"),
        ("pushurl", "./secondary.git"),
    ] {
        git(
            root,
            &["config", "--add", &format!("remote.up.{key}"), value],
        )?;
        same(root, &["remote", "get-url", "--push", "up"])?;
        same(root, &["remote", "get-url", "--all", "--push", "up"])?;
        same(root, &["remote", "get-url", "--all", "up"])?;
    }
    git(&root.join("up.git"), &["branch", "-D", "other"])?;
    let before = refs(root)?;
    same(root, &["remote", "prune", "--dry-run", "up"])?;
    assert_eq!(refs(root)?, before);
    ok(root, &["remote", "prune", "up"])?;
    assert!(
        !git_command(root)
            .args(["rev-parse", "--verify", "up/other"])
            .output()?
            .status
            .success()
    );
    assert_eq!(id(root, "up/main")?, id(root, "HEAD")?);
    same(root, &["remote", "get-url", "unknown"])?;
    Ok(())
}

// upstream=t5510
#[test]
fn fetch_tag_choice_and_fetch_head_are_independent() -> Result {
    let source = fixture("sha1")?;
    let root = source.path();
    clients(root)?;
    advance(root)?;
    git(root, &["tag", "-a", "v2", "-m", "second"])?;
    git(root, &["branch", "-D", "other"])?;
    for name in ["control", "ours"] {
        fs::write(root.join(name).join(".git/FETCH_HEAD"), b"prior\n")?;
    }
    let ours = root.join("ours");
    let control = root.join("control");
    for args in [
        &[
            "fetch",
            "-q",
            "--no-tags",
            "--no-prune",
            "--no-write-fetch-head",
        ][..],
        &["fetch", "-q", "--prune", "-t", "--write-fetch-head"],
    ] {
        git(&control, args)?;
        ok(&ours, args)?;
        compare_stores(root)?;
        assert_eq!(
            fs::read(ours.join(".git/FETCH_HEAD"))?,
            fs::read(control.join(".git/FETCH_HEAD"))?
        );
        assert_eq!(
            fs::read(ours.join("file.txt"))?,
            fs::read(control.join("file.txt"))?
        );
    }
    Ok(())
}

// upstream=t5512
#[test]
fn discovery_filters_symrefs_peeled_tags_and_empty_results() -> Result {
    for hash in ["sha1", "sha256"] {
        let source = fixture(hash)?;
        let root = source.path();
        git(root, &["branch", "nested/other"])?;
        git(root, &["tag", "v10"])?;
        git(root, &["tag", "v2"])?;
        git(root, &["init", "--bare", "-b", "future", "empty.git"])?;
        for args in [
            &["ls-remote", "-h", ".", "other"][..],
            &["ls-remote", "--symref", ".", "HEAD"],
            &["ls-remote", "--sort=v:refname", "--tags", ".", "v*"],
            &["ls-remote", "--refs", "--tags", ".", "v1*"],
            &["ls-remote", "--exit-code", "--branches", ".", "v*"],
            &["ls-remote", "--symref", "--exit-code", "./empty.git"],
        ] {
            same(root, args)?;
        }
    }
    Ok(())
}

// upstream=t5520
#[test]
fn pull_explicit_branch_preserves_diverged_checkout() -> Result {
    let source = fixture("sha1")?;
    let root = source.path();
    clients(root)?;
    advance(root)?;
    let args = ["pull", "--ff-only", "origin", "main"];
    git(&root.join("control"), &args)?;
    ok(&root.join("ours"), &args)?;
    compare_stores(root)?;
    git(root, &["commit", "--allow-empty", "-m", "upstream"])?;
    for name in ["ours", "control"] {
        let dir = root.join(name);
        git(&dir, &["commit", "--allow-empty", "-m", "local"])?;
        let before = id(&dir, "HEAD")?;
        let out = if name == "control" {
            git_command(&dir).args(args).output()?
        } else {
            rgit(&dir, &args)?
        };
        assert!(!out.status.success(), "{out:?}");
        assert_eq!(id(&dir, "HEAD")?, before);
        assert_eq!(
            id(&dir, "FETCH_HEAD")?,
            id(root, "HEAD")?,
            "{name} did not fetch before refusing the merge: {out:?}"
        );
        assert_eq!(fs::read(dir.join("file.txt"))?, b"changed\n");
    }
    compare_stores(root)
}

// upstream=t5546
#[test]
fn receive_limit_rejection_leaves_an_empty_store() -> Result {
    let source = fixture("sha1")?;
    let root = source.path();
    for name in ["receiver.git", "control.git"] {
        git(root, &["init", "--bare", name])?;
        git(&root.join(name), &["config", "receive.maxInputSize", "1"])?;
    }
    let control = git_command(root)
        .args(["push", "./control.git", "main"])
        .output()?;
    assert!(!control.status.success(), "{control:?}");
    let receiver = root.join("receiver.git");
    let before = git(&receiver, &["count-objects", "-v"])?.stdout;
    reject(root, &["push", "./receiver.git", "main"])?;
    for size in ["1", "0", "1m"] {
        // rgit deliberately refuses configured receiver limits, even an
        // unlimited one. It may never acknowledge an unenforced policy.
        git(&receiver, &["config", "receive.maxInputSize", size])?;
        let out = reject(
            root,
            &["receive-pack", "--advertise-refs", "./receiver.git"],
        )?;
        assert!(out.stdout.is_empty());
        assert!(refs(&receiver)?.is_empty());
        assert_eq!(git(&receiver, &["count-objects", "-v"])?.stdout, before);
    }
    git(&receiver, &["config", "--unset", "receive.maxInputSize"])?;
    git(
        &root.join("control.git"),
        &["config", "receive.maxInputSize", "0"],
    )?;
    git(root, &["push", "./control.git", "main"])?;
    ok(root, &["push", "./receiver.git", "main"])?;
    assert_eq!(refs(&receiver)?, refs(&root.join("control.git"))?);
    git(&receiver, &["fsck", "--strict"])?;
    Ok(())
}

// upstream=t5548
#[test]
fn mixed_porcelain_results_match_the_actual_receiver() -> Result {
    for hash in ["sha1", "sha256"] {
        let source = fixture(hash)?;
        let root = source.path();
        advance(root)?;
        clients(root)?;
        for name in ["control", "ours"] {
            let dir = root.join(name);
            git(&dir, &["branch", "old", "HEAD~1"])?;
            git(&dir, &["clone", "--bare", ".", "remote.git"])?;
        }
        let ours = root.join("ours");
        let control = root.join("control");
        for flags in [&["--dry-run"][..], &["--atomic"], &[], &["--force"]] {
            let args = [
                &["push", "--porcelain"][..],
                flags,
                &["./remote.git", "main", "old:mainline", "old:blocked"],
            ]
            .concat();
            for dir in [&ours, &control] {
                git(
                    &dir.join("remote.git"),
                    &["update-ref", "refs/heads/blocked", &id(root, "HEAD")?],
                )?;
            }
            let want = git_command(&control).args(&args).output()?;
            let got = rgit(&ours, &args)?;
            assert_eq!(
                got.status.code(),
                want.status.code(),
                "{args:?} {got:?} {want:?}"
            );
            assert_eq!(
                String::from_utf8(got.stdout)?,
                String::from_utf8(want.stdout)?,
                "{args:?}"
            );
            assert_eq!(
                refs(&ours.join("remote.git"))?,
                refs(&control.join("remote.git"))?
            );
        }
        git(&ours.join("remote.git"), &["fsck", "--strict"])?;
    }
    Ok(())
}

// A static info/refs and HEAD server with a controllable HTTP envelope.
// Wake accept on shutdown even when a client rejects the first response.
fn advertisement(
    root: &Path,
    kind: &str,
    body: &[u8],
    length: usize,
    args: &[&str],
) -> Result<(Output, Output)> {
    let listener = TcpListener::bind(("127.0.0.1", 0))?;
    let address = listener.local_addr()?;
    let url = format!("http://{address}/source.git");
    thread::scope(|scope| -> Result<_> {
        let server = scope.spawn(move || -> std::io::Result<()> {
            for conn in listener.incoming() {
                let mut socket = conn?;
                socket.set_read_timeout(Some(Duration::from_secs(10)))?;
                let mut lines = BufReader::new(&socket).lines();
                let Some(first) = lines.next() else { break };
                let first = first?;
                for line in lines {
                    if line?.is_empty() {
                        break;
                    }
                }
                let (mime, data, n) = if first.contains("/HEAD ") {
                    let head = b"ref: refs/heads/main\n";
                    ("text/plain", head.as_slice(), head.len())
                } else {
                    (kind, body, length)
                };
                let mut response = format!(
                    "HTTP/1.1 200 OK\r\nConnection: close\r\n\
                     Content-Type: {mime}\r\nContent-Length: {n}\r\n\r\n"
                )
                .into_bytes();
                response.extend_from_slice(data);
                socket.write_all(&response)?;
            }
            Ok(())
        });
        let args = [args, &[&url]].concat();
        let control = git_command(root).env("NO_PROXY", "*").args(&args).output();
        let ours = rgit(root, &args);
        drop(std::net::TcpStream::connect(address)?);
        server.join().map_err(|_| "advertisement worker")??;
        Ok((control?, ours?))
    })
}

// upstream=t5550
#[test]
fn dumb_http_is_recognized_and_refused() -> Result {
    let source = fixture("sha1")?;
    let root = source.path();
    git(root, &["update-server-info"])?;
    let data = fs::read(root.join(".git/info/refs"))?;
    let (control, ours) = advertisement(root, "text/plain", &data, data.len(), &["ls-remote"])?;
    assert!(control.status.success(), "{control:?}");
    assert_eq!(control.stdout, git(root, &["ls-remote", "."])?.stdout);
    assert!(!ours.status.success());
    assert!(
        String::from_utf8_lossy(&ours.stderr).contains("Content-Type"),
        "{ours:?}"
    );
    assert!(ours.stdout.is_empty());
    Ok(())
}

// upstream=t5551
#[test]
fn smart_http_incremental_fetch_respects_tag_selection() -> Result {
    for hash in ["sha1", "sha256"] {
        let source = fixture(hash)?;
        let root = source.path();
        git(root, &["clone", "--bare", ".", "server.git"])?;
        let server = Server::start(root, None, false)?;
        git(root, &["clone", &server.url, "control"])?;
        ok(root, &["clone", "--quiet", &server.url, "ours"])?;
        advance(root)?;
        git(root, &["tag", "new"])?;
        git(root, &["push", "./server.git", "main", "new"])?;
        for mode in ["--no-tags", "--tags"] {
            let args = ["fetch", "-q", mode, "origin"];
            git(&root.join("control"), &args)?;
            ok(&root.join("ours"), &args)?;
            compare_stores(root)?;
        }
        server.finish();
    }
    Ok(())
}

// upstream=t5559
#[test]
fn http2_preference_allows_http11_with_git_v2() -> Result {
    // HTTP version and Git wire version are independent. The loopback
    // server declines an h2c upgrade and serves Git protocol v2 over 1.1.
    let source = fixture("sha1")?;
    let root = source.path();
    git(root, &["clone", "--bare", ".", "server.git"])?;
    let server = Server::start(root, None, false)?;
    let flags = ["-c", "http.version=HTTP/2"];
    for pattern in ["HEAD", "absent"] {
        let args = [
            &flags[..],
            &["ls-remote", "--exit-code", "--symref", &server.url, pattern],
        ]
        .concat();
        let expected = git_command(root).args(&args).output()?;
        assert_eq!(
            expected.status.code(),
            Some(if pattern == "HEAD" { 0 } else { 2 }),
            "{expected:?}"
        );
        let actual = rgit(root, &args)?;
        assert_eq!(actual.status.code(), expected.status.code(), "{actual:?}");
        assert_eq!(actual.stdout, expected.stdout);
    }
    git(
        root,
        &["-c", flags[1], "clone", "--depth=1", &server.url, "control"],
    )?;
    ok(
        root,
        &["-c", flags[1], "clone", "--depth=1", &server.url, "ours"],
    )?;
    compare_stores(root)?;
    server.finish();
    Ok(())
}

// upstream=t5562
#[test]
fn smart_discovery_requires_a_complete_http_body() -> Result {
    let source = fixture("sha1")?;
    let root = source.path();
    let mut data = b"001e# service=git-upload-pack\n0000".to_vec();
    data.extend(
        git(
            root,
            &["upload-pack", "--stateless-rpc", "--advertise-refs", "."],
        )?
        .stdout,
    );
    for length in [data.len(), 0, data.len() - 1, data.len() + 1] {
        let (control, ours) = advertisement(
            root,
            "application/x-git-upload-pack-advertisement",
            &data,
            length,
            &["ls-remote"],
        )?;
        assert_eq!(
            control.status.success(),
            length == data.len(),
            "{length} {control:?}"
        );
        assert_eq!(
            ours.status.success(),
            control.status.success(),
            "{length} {ours:?}"
        );
        assert_eq!(ours.stdout, control.stdout);
    }
    Ok(())
}

// upstream=t5570
#[test]
fn daemon_reconnects_after_repack_and_refuses_writes() -> Result {
    let source = fixture("sha1")?;
    let root = source.path();
    git(root, &["clone", "--bare", ".", "server.git"])?;
    let daemon = Daemon::start(root, false)?;
    let url = daemon.url("server.git");
    git(root, &["clone", &url, "control"])?;
    ok(root, &["clone", &url, "ours"])?;
    advance(root)?;
    git(root, &["push", "./server.git", "main"])?;
    git(&root.join("server.git"), &["repack", "-ad"])?;
    git(&root.join("control"), &["fetch"])?;
    ok(&root.join("ours"), &["fetch"])?;
    compare_stores(root)?;
    let before = refs(&root.join("server.git"))?;
    assert!(
        !git_command(root)
            .args(["push", &url, "main:unpublished"])
            .output()?
            .status
            .success()
    );
    reject(root, &["push", &url, "main:unpublished"])?;
    assert_eq!(before, refs(&root.join("server.git"))?);
    Ok(())
}

// upstream=t5573
#[test]
fn pull_verifies_the_fetched_tip_before_integration() -> Result {
    let source = fixture("sha1")?;
    let root = source.path();
    clients(root)?;
    advance(root)?;
    let ours = root.join("ours");
    let control = root.join("control");
    let before = id(&ours, "HEAD")?;
    for args in [
        &["pull", "--ff-only", "--verify-signatures"][..],
        &["-c", "merge.verifySignatures=true", "pull", "--ff-only"],
        &[
            "-c",
            "merge.verifySignatures=true",
            "-c",
            "pull.verifySignatures=false",
            "pull",
            "--ff-only",
        ],
    ] {
        let want = git_command(&control).args(args).output()?;
        assert!(!want.status.success(), "{want:?}");
        let got = reject(&ours, args)?;
        assert!(
            String::from_utf8_lossy(&got.stderr).contains("signature"),
            "{got:?}"
        );
        assert_eq!(id(&ours, "HEAD")?, before);
        assert_eq!(id(&ours, "FETCH_HEAD")?, id(root, "HEAD")?);
        compare_stores(root)?;
    }
    let args = [
        "-c",
        "merge.verifySignatures=true",
        "pull",
        "--ff-only",
        "--no-verify-signatures",
    ];
    git(&control, &args)?;
    ok(&ours, &args)?;
    compare_stores(root)
}

// upstream=t5601
#[test]
fn clone_selection_and_refusal_are_private() -> Result {
    for (hash, backend) in [("sha1", "files"), ("sha256", "reftable")] {
        let source = fixture(hash)?;
        let root = source.path();
        advance(root)?;
        let format = format!("--ref-format={backend}");
        for branch in ["other", "v1"] {
            let args = ["clone", &format, "--single-branch", "-b", branch, "."];
            git(root, &[&args[..], &["control"]].concat())?;
            ok(root, &[&args[..], &["ours"]].concat())?;
            compare_stores(root)?;
            for name in ["control", "ours"] {
                let dir = root.join(name);
                assert_eq!(
                    git_command(&dir)
                        .args(["symbolic-ref", "-q", "HEAD"])
                        .output()?
                        .status
                        .success(),
                    branch == "other"
                );
                assert_eq!(id(&dir, "HEAD")?, id(root, "other")?);
                fs::remove_dir_all(dir)?;
            }
        }
        for dest in ["absent", "occupied"] {
            if dest == "occupied" {
                fs::create_dir(root.join(dest))?;
                fs::write(root.join(dest).join("keep"), "prior")?;
            }
            let args = [
                "clone",
                "--branch",
                if dest == "absent" { "missing" } else { "main" },
                ".",
                dest,
            ];
            assert!(!git_command(root).args(args).output()?.status.success());
            reject(root, &args)?;
            assert!(!root.join(dest).join(".git").exists());
        }
        assert!(!root.join("absent").exists());
        assert_eq!(fs::read(root.join("occupied/keep"))?, b"prior");
    }
    Ok(())
}

// upstream=t5605
#[test]
fn local_copy_and_negotiated_clone_have_distinct_object_sets() -> Result {
    let source = fixture("sha1")?;
    let root = source.path();
    fs::write(root.join("extra"), b"unreachable")?;
    let loose = String::from_utf8(git(root, &["hash-object", "-w", "extra"])?.stdout)?;
    for mode in ["--local", "--no-hardlinks", "--no-local"] {
        git(root, &["clone", mode, ".", "control"])?;
        ok(root, &["clone", mode, ".", "ours"])?;
        compare_stores(root)?;
        for name in ["control", "ours"] {
            let dir = root.join(name);
            assert_eq!(
                git_command(&dir)
                    .args(["cat-file", "-e", loose.trim()])
                    .output()?
                    .status
                    .success(),
                mode != "--no-local"
            );
            #[cfg(unix)]
            if mode == "--no-hardlinks" {
                use std::os::unix::fs::MetadataExt;
                let path = format!(".git/objects/{}/{}", &loose[..2], &loose.trim()[2..]);
                assert_ne!(
                    fs::metadata(root.join(&path))?.ino(),
                    fs::metadata(dir.join(&path))?.ino()
                );
            }
            fs::remove_dir_all(dir)?;
        }
    }
    Ok(())
}

// upstream=t5500
#[cfg(unix)]
#[test]
fn ssh_upload_pack_uses_only_the_loopback_service() -> Result {
    let source = fixture("sha1")?;
    let root = source.path();
    let shim = root.join("ssh-fixture");
    crate::support::write_executable(&shim, b"#!/bin/sh\nexec git upload-pack \"${0%/*}\"\n")?;
    let ssh = format!("core.sshCommand='{}'", shim.display());
    let args = [
        "-c",
        &ssh,
        "-c",
        "ssh.variant=ssh",
        "ls-remote",
        "--symref",
        "ssh://git@127.0.0.1/source.git",
    ];
    same(root, &args)?;
    Ok(())
}

// upstream=t5573
#[test]
fn pull_accepts_a_trusted_signed_fast_forward() -> Result {
    let source = fixture("sha1")?;
    let root = source.path();
    clients(root)?;
    let key = std::process::Command::new("ssh-keygen")
        .current_dir(root)
        .args(["-q", "-t", "ed25519", "-N", "", "-f", "signing-key"])
        .output();
    if key
        .as_ref()
        .is_err_and(|e| e.kind() == std::io::ErrorKind::NotFound)
    {
        eprintln!("SKIP signed fast-forward: ssh-keygen unavailable");
        return Ok(());
    }
    let key = key?;
    assert!(key.status.success(), "{key:?}");
    git(root, &["config", "gpg.format", "ssh"])?;
    git(root, &["config", "user.signingKey", "signing-key"])?;
    git(root, &["commit", "-S", "--allow-empty", "-m", "signed"])?;
    let allowed = [
        b"test@example.invalid namespaces=\"git\" ".as_slice(),
        &fs::read(root.join("signing-key.pub"))?,
    ]
    .concat();
    for name in ["ours", "control"] {
        let dir = root.join(name);
        fs::write(dir.join("allowed-signers"), &allowed)?;
        git(
            &dir,
            &["config", "gpg.ssh.allowedSignersFile", "allowed-signers"],
        )?;
    }
    let args = ["pull", "--ff-only", "--verify-signatures", "origin", "main"];
    git(&root.join("control"), &args)?;
    ok(&root.join("ours"), &args)?;
    compare_stores(root)?;
    assert_eq!(id(&root.join("ours"), "HEAD")?, id(root, "HEAD")?);
    Ok(())
}

// upstream=t5562
#[test]
fn stateless_post_matches_content_length_framed_cgi() -> Result {
    use rgit_core::transport::server::{self, Protocol, ServiceMode};
    use std::process::Stdio;
    let source = fixture("sha1")?;
    let root = source.path();
    git(root, &["clone", "--bare", ".", "server.git"])?;
    let repo = server::open(&root.join("server.git"))?;
    let body = b"0014command=ls-refs\n0001000csymrefs\n0000";
    for length in [body.len(), 0, body.len() - 1] {
        let mut cgi = git_command(root)
            .arg("http-backend")
            .env("GIT_PROJECT_ROOT", root)
            .env("GIT_HTTP_EXPORT_ALL", "1")
            .env("REQUEST_METHOD", "POST")
            .env("PATH_INFO", "/server.git/git-upload-pack")
            .env("CONTENT_TYPE", "application/x-git-upload-pack-request")
            .env("CONTENT_LENGTH", length.to_string())
            .env("HTTP_GIT_PROTOCOL", "version=2")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()?;
        cgi.stdin.take().ok_or("CGI stdin")?.write_all(body)?;
        let expected = cgi.wait_with_output()?;
        let end = expected
            .stdout
            .windows(4)
            .position(|w| w == b"\r\n\r\n")
            .ok_or("CGI headers")?
            + 4;
        // A web server owns HTTP framing and passes only the declared body
        // to rgit's stateless service.
        let mut output = Vec::new();
        let result = server::upload_pack(
            &repo,
            Protocol::V2,
            ServiceMode::Stateless,
            &mut &body[..length],
            &mut output,
        );
        assert_eq!(
            expected.status.success(),
            length != body.len() - 1,
            "{expected:?}"
        );
        assert_eq!(result.is_ok(), expected.status.success(), "{result:?}");
        if result.is_ok() {
            assert_eq!(output, expected.stdout[end..]);
        } else {
            assert!(!output.windows(5).any(|w| w == b"HEAD "));
        }
    }
    Ok(())
}
