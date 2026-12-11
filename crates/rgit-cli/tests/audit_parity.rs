//! Cross-axis semantic parity for object hashes, ref stores and object layouts.
#![forbid(unsafe_code)]

#[allow(unused_imports)]
use crate::support;

use std::{fs, path::Path, process::Command, thread};

use support::{Result, git, git_command};

fn rgit(root: &Path, args: &[&str]) -> Result<Vec<u8>> {
    let output = Command::new(env!("CARGO_BIN_EXE_rgit"))
        .arg("-C")
        .arg(root)
        .args(args)
        .env("GIT_AUTHOR_NAME", "Parity")
        .env("GIT_AUTHOR_EMAIL", "parity@example.invalid")
        .env("GIT_COMMITTER_NAME", "Parity")
        .env("GIT_COMMITTER_EMAIL", "parity@example.invalid")
        .env("GIT_AUTHOR_DATE", "2026-02-03T04:05:06Z")
        .env("GIT_COMMITTER_DATE", "2026-02-03T04:05:06Z")
        .output()?;
    assert!(
        output.status.success(),
        "rgit {args:?}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    Ok(output.stdout)
}

fn git_ok(root: &Path, args: &[&str]) -> Result<Vec<u8>> {
    let output = git_command(root)
        .args(args)
        .env("GIT_AUTHOR_NAME", "Parity")
        .env("GIT_AUTHOR_EMAIL", "parity@example.invalid")
        .env("GIT_COMMITTER_NAME", "Parity")
        .env("GIT_COMMITTER_EMAIL", "parity@example.invalid")
        .env("GIT_AUTHOR_DATE", "2026-02-03T04:05:06Z")
        .env("GIT_COMMITTER_DATE", "2026-02-03T04:05:06Z")
        .output()?;
    assert!(
        output.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    Ok(output.stdout)
}

fn git_commit(root: &Path, path: &str, content: &[u8], message: &str) -> Result {
    fs::write(root.join(path), content)?;
    git_ok(root, &["add", path])?;
    git_ok(root, &["commit", "-q", "-m", message])?;
    Ok(())
}

fn cgit(root: &Path, args: &[&str]) -> Result<Vec<u8>> {
    Ok(git(root, args)?.stdout)
}

fn semantic_snapshot(root: &Path) -> Result<Vec<Vec<u8>>> {
    Ok(vec![
        cgit(root, &["status", "--porcelain", "-z", "--no-renames"])?,
        cgit(root, &["ls-tree", "-r", "--name-only", "HEAD"])?,
        cgit(root, &["log", "--format=%s", "--topo-order"])?,
        cgit(root, &["rev-list", "--count", "HEAD"])?,
        cgit(root, &["tag", "-l"])?,
        fs::read(root.join("a"))?,
        fs::read(root.join("b"))?,
    ])
}

fn fixture(hash: &str, refs: &str) -> Result<tempfile::TempDir> {
    let root = tempfile::tempdir()?;
    let output = git_command(root.path())
        .args([
            "init",
            "-q",
            "-b",
            "main",
            &format!("--object-format={hash}"),
            &format!("--ref-format={refs}"),
        ])
        .output()?;
    assert!(
        output.status.success(),
        "C Git must construct {hash}/{refs}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    git_ok(root.path(), &["config", "maintenance.auto", "false"])?;
    git_ok(root.path(), &["config", "gc.auto", "0"])?;
    fs::write(root.path().join("a"), b"base a\n")?;
    fs::write(root.path().join("b"), b"base b\n")?;
    git_ok(root.path(), &["add", "."])?;
    git_ok(root.path(), &["commit", "-q", "-m", "base"])?;

    git_ok(root.path(), &["branch", "topic"])?;
    git_ok(root.path(), &["switch", "topic"])?;
    git_commit(root.path(), "a", b"topic a\n", "topic change")?;
    git_ok(root.path(), &["switch", "main"])?;
    git_commit(root.path(), "b", b"main b\n", "main change")?;
    git_ok(root.path(), &["switch", "topic"])?;
    rgit(root.path(), &["rebase", "main"])?;
    git_ok(root.path(), &["switch", "main"])?;
    rgit(root.path(), &["merge", "topic"])?;
    rgit(root.path(), &["tag", "-a", "audit-v1", "-m", "audit tag"])?;
    git(root.path(), &["fsck", "--strict"])?;
    Ok(root)
}

fn reftable_supported() -> Result<bool> {
    let root = tempfile::tempdir()?;
    Ok(git_command(root.path())
        .args(["init", "-q", "--ref-format=reftable"])
        .output()?
        .status
        .success())
}

#[test]
fn hashes_and_ref_backends_have_no_semantic_drift() -> Result {
    let mut snapshots = Vec::new();
    let mut heads = Vec::new();
    let supports_reftable = reftable_supported()?;
    if !supports_reftable {
        eprintln!("skipping reftable parity axis: C Git lacks --ref-format=reftable");
    }
    let mut variants = vec![("sha1", "files"), ("sha256", "files")];
    if supports_reftable {
        variants.extend([("sha1", "reftable"), ("sha256", "reftable")]);
    }
    let fixtures = variants.into_iter().map(|(hash, refs)| {
        thread::spawn(move || -> std::result::Result<_, String> {
            let root = fixture(hash, refs).map_err(|error| error.to_string())?;
            let snapshot = semantic_snapshot(root.path()).map_err(|error| error.to_string())?;
            let head =
                cgit(root.path(), &["rev-parse", "HEAD"]).map_err(|error| error.to_string())?;
            Ok((hash, refs, snapshot, head))
        })
    });
    for fixture in fixtures {
        let (hash, refs, snapshot, head) = fixture
            .join()
            .map_err(|_| std::io::Error::other("parity fixture thread panicked"))?
            .map_err(std::io::Error::other)?;
        snapshots.push((hash, refs, snapshot));
        heads.push((hash, refs, head));
    }

    if supports_reftable {
        for hash in ["sha1", "sha256"] {
            let files = snapshots
                .iter()
                .find(|(candidate, refs, _)| *candidate == hash && *refs == "files")
                .ok_or("missing files snapshot")?;
            let reftable = snapshots
                .iter()
                .find(|(candidate, refs, _)| *candidate == hash && *refs == "reftable")
                .ok_or("missing reftable snapshot")?;
            assert_eq!(files.2, reftable.2, "{hash} ref backend semantics");
            let files_head = heads
                .iter()
                .find(|(candidate, refs, _)| *candidate == hash && *refs == "files")
                .ok_or("missing files head")?;
            let reftable_head = heads
                .iter()
                .find(|(candidate, refs, _)| *candidate == hash && *refs == "reftable")
                .ok_or("missing reftable head")?;
            assert_eq!(
                files_head.2, reftable_head.2,
                "{hash} exact commit identity"
            );
        }
    }
    let sha1 = snapshots
        .iter()
        .find(|(hash, refs, _)| *hash == "sha1" && *refs == "files")
        .ok_or("missing SHA-1 snapshot")?;
    let sha256 = snapshots
        .iter()
        .find(|(hash, refs, _)| *hash == "sha256" && *refs == "files")
        .ok_or("missing SHA-256 snapshot")?;
    assert_eq!(sha1.2, sha256.2, "SHA-1/SHA-256 semantics");
    Ok(())
}
