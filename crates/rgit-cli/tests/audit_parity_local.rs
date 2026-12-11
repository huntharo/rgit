//! SHA-1/SHA-256 parity for local index, commit and stash workflows.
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
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", root.join("no-global-config"))
        .env_remove("GIT_CONFIG_COUNT")
        .env_remove("GIT_CONFIG_PARAMETERS")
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

fn snapshot(hash: &'static str) -> Result<Vec<Vec<u8>>> {
    let root = tempfile::tempdir()?;
    let output = git_command(root.path())
        .args([
            "init",
            "-q",
            "-b",
            "main",
            &format!("--object-format={hash}"),
        ])
        .output()?;
    assert!(output.status.success(), "git init {hash}: {output:?}");
    fs::write(root.path().join("a"), b"base a\n")?;
    fs::write(root.path().join("b"), b"base b\n")?;
    git(root.path(), &["add", "."])?;
    git(root.path(), &["commit", "-q", "-m", "base"])?;

    fs::write(root.path().join("a"), b"first a\n")?;
    rgit(root.path(), &["add", "a"])?;
    rgit(root.path(), &["commit", "-q", "-m", "first"])?;
    fs::write(root.path().join("a"), b"amended a\n")?;
    rgit(root.path(), &["add", "a"])?;
    rgit(root.path(), &["commit", "-q", "--amend", "-m", "amended"])?;

    fs::write(root.path().join("b"), b"staged b\n")?;
    rgit(root.path(), &["add", "b"])?;
    fs::write(root.path().join("b"), b"working b\n")?;
    rgit(root.path(), &["stash", "push", "-m", "parity stash"])?;
    rgit(root.path(), &["stash", "pop"])?;
    rgit(root.path(), &["restore", "--staged", "b"])?;
    rgit(root.path(), &["restore", "--worktree", "b"])?;
    rgit(root.path(), &["branch", "topic"])?;
    rgit(root.path(), &["switch", "topic"])?;
    rgit(root.path(), &["switch", "main"])?;
    rgit(root.path(), &["reset", "--soft", "HEAD"])?;

    git(root.path(), &["fsck", "--strict"])?;
    Ok(vec![
        git(root.path(), &["status", "--porcelain", "-z"])?.stdout,
        git(root.path(), &["ls-tree", "-r", "--name-only", "HEAD"])?.stdout,
        git(root.path(), &["log", "--format=%s"])?.stdout,
        git(root.path(), &["branch", "--format=%(refname:short)"])?.stdout,
        fs::read(root.path().join("a"))?,
        fs::read(root.path().join("b"))?,
    ])
}

#[test]
fn local_workflows_match_across_hash_formats() -> Result {
    let sha1 = thread::spawn(|| snapshot("sha1").map_err(|error| error.to_string()));
    let sha256 = thread::spawn(|| snapshot("sha256").map_err(|error| error.to_string()));
    let sha1 = sha1
        .join()
        .map_err(|_| std::io::Error::other("SHA-1 fixture panicked"))?
        .map_err(std::io::Error::other)?;
    let sha256 = sha256
        .join()
        .map_err(|_| std::io::Error::other("SHA-256 fixture panicked"))?
        .map_err(std::io::Error::other)?;
    assert_eq!(sha1, sha256);
    Ok(())
}
