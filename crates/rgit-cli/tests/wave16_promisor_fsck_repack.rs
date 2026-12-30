//! Wave 16 Lane 4 (`W16-B` / PWR-1188 & `W16-G` / PWR-1192):
//! End-to-end CLI interoperability tests for `rgit fsck --full`, `rgit repack`,
//! `rgit gc --no-detach`, and ADR-0003 failpoint crash-cut recovery on SHA-1 and
//! SHA-256 partial clones (`blob:none` and `tree:0`).

#[allow(unused_imports)]
use crate::support;

use std::{
    fs,
    path::Path,
    process::{Command, Output, Stdio},
};

use support::{Result, git, rgit};

const HASHES: [&str; 2] = ["sha1", "sha256"];

fn rgit_ok(root: &Path, args: &[&str]) -> Result<Output> {
    let out = rgit(root, args)?;
    assert!(
        out.status.success(),
        "rgit {args:?} failed ({:?}):\nstdout: {}\nstderr: {}",
        out.status.code(),
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr),
    );
    Ok(out)
}

fn rgit_no_lazy(root: &Path, args: &[&str]) -> Result<Output> {
    Ok(Command::new(env!("CARGO_BIN_EXE_rgit"))
        .arg("-C")
        .arg(root)
        .args(args)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_NO_LAZY_FETCH", "1")
        .output()?)
}

fn git_no_lazy(root: &Path, args: &[&str], input: Option<&[u8]>) -> Result<Output> {
    let mut cmd = Command::new("git");
    cmd.current_dir(root)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_AUTHOR_NAME", "Tester")
        .env("GIT_AUTHOR_EMAIL", "tester@example.invalid")
        .env("GIT_COMMITTER_NAME", "Tester")
        .env("GIT_COMMITTER_EMAIL", "tester@example.invalid")
        .env("GIT_NO_LAZY_FETCH", "1")
        .args(args)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    if input.is_some() {
        cmd.stdin(Stdio::piped());
    } else {
        cmd.stdin(Stdio::null());
    }
    let mut child = cmd.spawn()?;
    if let Some(bytes) = input {
        use std::io::Write;
        child
            .stdin
            .take()
            .ok_or("missing git stdin")?
            .write_all(bytes)?;
    }
    Ok(child.wait_with_output()?)
}

fn assert_both_fsck_ok(repo: &Path, context: &str) -> Result {
    let r = rgit_no_lazy(repo, &["fsck", "--full"])?;
    assert_eq!(
        r.status.code(),
        Some(0),
        "{context}: rgit fsck --full failed ({:?}):\nstdout: {}\nstderr: {}",
        r.status.code(),
        String::from_utf8_lossy(&r.stdout),
        String::from_utf8_lossy(&r.stderr),
    );
    let g = git_no_lazy(repo, &["fsck", "--full"], None)?;
    assert_eq!(
        g.status.code(),
        Some(0),
        "{context}: git fsck --full failed ({:?}):\nstdout: {}\nstderr: {}",
        g.status.code(),
        String::from_utf8_lossy(&g.stdout),
        String::from_utf8_lossy(&g.stderr),
    );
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

fn create_origin(root: &Path, hash: &str) -> Result {
    fs::create_dir_all(root)?;
    git(root, &["init", "-b", "main", "--object-format", hash])?;
    git(root, &["config", "uploadpack.allowFilter", "true"])?;
    git(root, &["config", "uploadpack.allowAnySHA1InWant", "true"])?;

    fs::create_dir_all(root.join("src/nested"))?;
    fs::write(root.join("README.md"), "hello v1\n")?;
    fs::write(root.join("src/lib.rs"), "pub fn v() -> u32 { 1 }\n")?;
    fs::write(root.join("src/nested/deep.txt"), "deep v1\n")?;
    git(root, &["add", "."])?;
    git(root, &["commit", "-m", "initial"])?;

    fs::write(root.join("src/lib.rs"), "pub fn v() -> u32 { 2 }\n")?;
    fs::write(root.join("src/nested/deep.txt"), "deep v2\n")?;
    git(root, &["add", "."])?;
    git(root, &["commit", "-m", "second"])?;
    Ok(())
}

fn pack_counts(repo: &Path) -> Result<(usize, usize)> {
    let mut promisor = 0usize;
    let mut non_promisor = 0usize;
    for entry in fs::read_dir(repo.join(".git/objects/pack"))? {
        let path = entry?.path();
        if path.extension().and_then(std::ffi::OsStr::to_str) == Some("idx") {
            if path.with_extension("promisor").is_file() {
                promisor += 1;
            } else {
                non_promisor += 1;
            }
        }
    }
    Ok((promisor, non_promisor))
}

#[test]
fn cli_tree0_lazy_reads_then_fsck_repack_gc_dual_hash() -> Result {
    for hash in HASHES {
        let temp = tempfile::tempdir()?;
        let origin = temp.path().join("origin");
        let client = temp.path().join("client");
        create_origin(&origin, hash)?;
        let url = file_url(&origin);

        // Real rgit --filter=tree:0 partial clone.
        rgit_ok(
            temp.path(),
            &["clone", "--no-checkout", "--filter=tree:0", &url, "client"],
        )?;
        assert_both_fsck_ok(&client, &format!("{hash} after tree:0 clone"))?;

        // Trigger lazy tree/blob reads via show, diff, log -p, blame, and checkout.
        rgit_ok(&client, &["show", "--stat", "HEAD"])?;
        assert_both_fsck_ok(&client, &format!("{hash} after show --stat"))?;

        rgit_ok(&client, &["diff", "HEAD~1", "HEAD", "--", "src/lib.rs"])?;
        assert_both_fsck_ok(&client, &format!("{hash} after diff"))?;

        rgit_ok(&client, &["log", "-p", "-n", "1", "--", "src/lib.rs"])?;
        assert_both_fsck_ok(&client, &format!("{hash} after log -p"))?;

        rgit_ok(&client, &["blame", "HEAD", "--", "src/lib.rs"])?;
        assert_both_fsck_ok(&client, &format!("{hash} after blame"))?;

        rgit_ok(&client, &["checkout", "HEAD"])?;
        assert_both_fsck_ok(&client, &format!("{hash} after checkout"))?;

        // Add a local commit on top of the partial clone.
        git(&client, &["config", "user.name", "Tester"])?;
        git(&client, &["config", "user.email", "tester@example.invalid"])?;
        fs::write(client.join("local.txt"), "created locally\n")?;
        rgit_ok(&client, &["add", "local.txt"])?;
        rgit_ok(&client, &["commit", "-m", "local commit"])?;
        assert_both_fsck_ok(&client, &format!("{hash} after local commit"))?;

        // Exercise promisor-aware repack (-ad, -Ad, -a -d -b, --geometric=2 -d),
        // multi-pack-index write, and gc (--no-detach, --auto, --prune=now).
        for args in [
            &["repack", "-ad"][..],
            &["repack", "-Ad"][..],
            &["repack", "-a", "-d", "--write-bitmap-index"][..],
            &["repack", "--geometric=2", "-d"][..],
            &["multi-pack-index", "write"][..],
            &["gc", "--no-detach"][..],
            &["gc", "--auto"][..],
            &["gc", "--no-detach", "--prune=now"][..],
        ] {
            let out = rgit_no_lazy(&client, args)?;
            assert!(
                out.status.success(),
                "{hash} rgit {args:?} failed ({:?}):\nstdout: {}\nstderr: {}",
                out.status.code(),
                String::from_utf8_lossy(&out.stdout),
                String::from_utf8_lossy(&out.stderr),
            );
            let (promisor, _) = pack_counts(&client)?;
            assert!(promisor >= 1, "{hash} {args:?}: lost promisor pack");
            assert_both_fsck_ok(&client, &format!("{hash} after {args:?}"))?;
        }

        // Negative test: a local commit pointing to a non-promised missing blob MUST fail fsck!
        let bogus = "2".repeat(if hash == "sha256" { 64 } else { 40 });
        let bad_tree = String::from_utf8(
            git_no_lazy(
                &client,
                &["mktree", "--missing"],
                Some(format!("100644 blob {bogus}\tmissing.txt\n").as_bytes()),
            )?
            .stdout,
        )?
        .trim()
        .to_owned();
        let bad_commit = String::from_utf8(
            git_no_lazy(
                &client,
                &["commit-tree", &bad_tree, "-p", "HEAD"],
                Some(b"bad local\n"),
            )?
            .stdout,
        )?
        .trim()
        .to_owned();
        git(&client, &["update-ref", "refs/heads/bad", &bad_commit])?;

        let r_bad = rgit_no_lazy(&client, &["fsck", "--full"])?;
        assert_eq!(
            r_bad.status.code(),
            Some(2),
            "{hash}: rgit fsck --full must fail on missing non-promised blob"
        );
        assert!(
            String::from_utf8_lossy(&r_bad.stdout).contains(&bogus),
            "{hash}: expected {bogus} in stdout: {}",
            String::from_utf8_lossy(&r_bad.stdout)
        );
        let g_bad = git_no_lazy(&client, &["fsck", "--full"], None)?;
        assert_eq!(g_bad.status.code(), Some(2), "{hash}: git fsck --full");
    }
    Ok(())
}

#[test]
fn cli_blob_none_partial_clone_repack_gc_dual_hash() -> Result {
    for hash in HASHES {
        let temp = tempfile::tempdir()?;
        let origin = temp.path().join("origin");
        let client = temp.path().join("client");
        create_origin(&origin, hash)?;
        let url = file_url(&origin);

        rgit_ok(
            temp.path(),
            &[
                "clone",
                "--no-checkout",
                "--filter=blob:none",
                &url,
                "client",
            ],
        )?;
        assert_both_fsck_ok(&client, &format!("{hash} after blob:none clone"))?;

        // Lazily fetch one blob while keeping others absent.
        rgit_ok(&client, &["show", "HEAD:README.md"])?;
        assert_both_fsck_ok(&client, &format!("{hash} after lazy blob read"))?;

        // Create a local commit referencing an absent promised blob plus a new local blob.
        let promised_blob =
            String::from_utf8(git(&origin, &["rev-parse", "HEAD:src/nested/deep.txt"])?.stdout)?
                .trim()
                .to_owned();
        let local_blob = String::from_utf8(
            git_no_lazy(
                &client,
                &["hash-object", "-w", "--stdin"],
                Some(b"new local\n"),
            )?
            .stdout,
        )?
        .trim()
        .to_owned();
        let local_tree = String::from_utf8(
            git_no_lazy(
                &client,
                &["mktree", "--missing"],
                Some(
                    format!(
                        "100644 blob {local_blob}\tnew.txt\n100644 blob {promised_blob}\tdeep.txt\n"
                    )
                    .as_bytes(),
                ),
            )?
            .stdout,
        )?
        .trim()
        .to_owned();
        let local_commit = String::from_utf8(
            git_no_lazy(
                &client,
                &["commit-tree", &local_tree, "-p", "HEAD"],
                Some(b"local over blob:none\n"),
            )?
            .stdout,
        )?
        .trim()
        .to_owned();
        git(&client, &["update-ref", "refs/heads/main", &local_commit])?;
        assert_both_fsck_ok(
            &client,
            &format!("{hash} after local commit over blob:none"),
        )?;

        for args in [
            &["repack", "-ad"][..],
            &["gc", "--no-detach"][..],
            &["gc", "--no-detach", "--cruft"][..],
        ] {
            let out = rgit_no_lazy(&client, args)?;
            assert!(
                out.status.success(),
                "{hash} rgit {args:?} failed ({:?}):\nstdout: {}\nstderr: {}",
                out.status.code(),
                String::from_utf8_lossy(&out.stdout),
                String::from_utf8_lossy(&out.stderr),
            );
            assert_eq!(pack_counts(&client)?, (1, 1), "{hash} {args:?}");
            assert_both_fsck_ok(&client, &format!("{hash} after {args:?}"))?;
        }
    }
    Ok(())
}

#[cfg(debug_assertions)]
#[test]
fn cli_promisor_repack_and_gc_failpoint_crash_cuts_preserve_provenance() -> Result {
    let cuts = [
        (
            "repack",
            &["repack", "-ad"][..],
            "maintenance.temp-pack-synced",
        ),
        (
            "repack",
            &["repack", "-ad"][..],
            "maintenance.pack-before-promisor-pack",
        ),
        (
            "repack",
            &["repack", "-ad"][..],
            "maintenance.pack-before-index",
        ),
        ("repack", &["repack", "-ad"][..], "maintenance.before-prune"),
        (
            "repack",
            &["repack", "-ad"][..],
            "maintenance.before-retire",
        ),
        (
            "repack",
            &["repack", "-ad"][..],
            "maintenance.old-index-removed",
        ),
        (
            "gc",
            &["gc", "--no-detach"][..],
            "maintenance.gc-before-repack",
        ),
        (
            "gc",
            &["gc", "--no-detach"][..],
            "maintenance.pack-before-promisor-pack",
        ),
        ("gc", &["gc", "--no-detach"][..], "maintenance.before-midx"),
        (
            "gc",
            &["gc", "--no-detach"][..],
            "maintenance.gc-after-repack",
        ),
    ];

    for hash in HASHES {
        for (label, args, cut) in cuts {
            let temp = tempfile::tempdir()?;
            let origin = temp.path().join("origin");
            let client = temp.path().join("client");
            create_origin(&origin, hash)?;
            let url = file_url(&origin);

            rgit_ok(
                temp.path(),
                &["clone", "--no-checkout", "--filter=tree:0", &url, "client"],
            )?;
            // Trigger lazy tree fetch so repack must migrate a loose tree into the new `.promisor` pack.
            rgit_ok(&client, &["show", "--stat", "HEAD"])?;

            // Add a local commit too so both promisor and non-promisor packs are staged.
            let local_blob = String::from_utf8(
                git_no_lazy(
                    &client,
                    &["hash-object", "-w", "--stdin"],
                    Some(b"crash-test\n"),
                )?
                .stdout,
            )?
            .trim()
            .to_owned();
            let local_tree = String::from_utf8(
                git_no_lazy(
                    &client,
                    &["mktree"],
                    Some(format!("100644 blob {local_blob}\tlocal.txt\n").as_bytes()),
                )?
                .stdout,
            )?
            .trim()
            .to_owned();
            let local_commit = String::from_utf8(
                git_no_lazy(
                    &client,
                    &["commit-tree", &local_tree, "-p", "HEAD"],
                    Some(b"local commit\n"),
                )?
                .stdout,
            )?
            .trim()
            .to_owned();
            git(&client, &["update-ref", "refs/heads/main", &local_commit])?;

            // Abort at the exact crash cut!
            let crashed = Command::new(env!("CARGO_BIN_EXE_rgit"))
                .arg("-C")
                .arg(&client)
                .args(args)
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .env("GIT_CONFIG_GLOBAL", "/dev/null")
                .env("GIT_NO_LAZY_FETCH", "1")
                .env("RGIT_FAILPOINT", cut)
                .output()?;
            assert!(
                !crashed.status.success(),
                "{hash}/{label}/{cut}: failpoint did not abort"
            );

            // IMMEDIATELY after crash: at least one indexed `.promisor` pack must
            // survive and BOTH `rgit fsck --full` and `git fsck --full` MUST pass!
            let (promisor_packs, _) = pack_counts(&client)?;
            assert!(
                promisor_packs >= 1,
                "{hash}/{label}/{cut}: lost all .promisor packs after crash"
            );
            assert_both_fsck_ok(&client, &format!("{hash}/{label}/{cut} post-crash"))?;

            // Clean up stale locks and advisory sentinels left by the dead process,
            // then retry and verify clean completion.
            for dir in [
                client.join(".git/objects"),
                client.join(".git/objects/pack"),
            ] {
                if let Ok(entries) = fs::read_dir(&dir) {
                    for entry in entries.flatten() {
                        let name = entry.file_name();
                        let name = name.to_string_lossy();
                        if name.ends_with(".lock")
                            || name.starts_with(".rgit-pack-")
                            || name.starts_with(".rgit-plan-")
                            || name.starts_with("rgit-maintenance")
                            || name == "maintenance.lock"
                        {
                            let path = entry.path();
                            if path.is_dir() {
                                let _ = fs::remove_dir_all(&path);
                            } else {
                                let _ = fs::remove_file(&path);
                            }
                        }
                    }
                }
            }

            let retried = rgit_no_lazy(&client, args)?;
            assert!(
                retried.status.success(),
                "{hash}/{label}/{cut}: retry failed ({:?}):\nstdout: {}\nstderr: {}",
                retried.status.code(),
                String::from_utf8_lossy(&retried.stdout),
                String::from_utf8_lossy(&retried.stderr),
            );
            let (promisor_after, _) = pack_counts(&client)?;
            assert_eq!(
                promisor_after, 1,
                "{hash}/{label}/{cut}: post-retry promisor packs"
            );
            assert_both_fsck_ok(&client, &format!("{hash}/{label}/{cut} post-retry"))?;
        }
    }
    Ok(())
}
