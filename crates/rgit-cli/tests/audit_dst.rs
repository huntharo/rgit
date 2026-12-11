//! Deterministic interruption and fresh-process recovery scenarios.
#![forbid(unsafe_code)]

#[allow(unused_imports)]
use crate::support;

use std::{fs, path::Path, process::Command};

use support::{Result, git};

fn rgit(root: &Path, args: &[&str], failpoint: Option<&str>) -> Result<std::process::Output> {
    let mut command = Command::new(env!("CARGO_BIN_EXE_rgit"));
    command
        .arg("-C")
        .arg(root)
        .args(args)
        .env("GIT_AUTHOR_NAME", "DST")
        .env("GIT_AUTHOR_EMAIL", "dst@example.invalid")
        .env("GIT_COMMITTER_NAME", "DST")
        .env("GIT_COMMITTER_EMAIL", "dst@example.invalid")
        .env("GIT_AUTHOR_DATE", "2026-03-04T05:06:07Z")
        .env("GIT_COMMITTER_DATE", "2026-03-04T05:06:07Z");
    if let Some(point) = failpoint {
        command.env("RGIT_FAILPOINT", format!("{point}:error"));
    }
    Ok(command.output()?)
}

fn ok(root: &Path, args: &[&str]) -> Result<Vec<u8>> {
    let output = rgit(root, args, None)?;
    assert!(
        output.status.success(),
        "rgit {args:?}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    Ok(output.stdout)
}

fn injected(root: &Path, args: &[&str], point: &str) -> Result {
    let output = rgit(root, args, Some(point))?;
    assert_eq!(output.status.code(), Some(128), "{point}: {output:?}");
    assert!(
        String::from_utf8_lossy(&output.stderr).contains("injected failure"),
        "{point}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    Ok(())
}

fn init(root: &Path) -> Result {
    git(root, &["init", "-q", "-b", "main"])?;
    git(root, &["config", "maintenance.auto", "false"])?;
    fs::write(root.join("a"), b"base a\n")?;
    fs::write(root.join("b"), b"base b\n")?;
    git(root, &["add", "."])?;
    git(root, &["commit", "-q", "-m", "base"])?;
    Ok(())
}

fn git_bytes(root: &Path, args: &[&str]) -> Result<Vec<u8>> {
    Ok(git(root, args)?.stdout)
}

#[test]
fn interrupted_merge_aborts_from_a_fresh_process() -> Result {
    let root = tempfile::tempdir()?;
    let root = root.path();
    init(root)?;
    git(root, &["switch", "-q", "-c", "other"])?;
    fs::write(root.join("a"), b"other a\n")?;
    git(root, &["add", "a"])?;
    git(root, &["commit", "-q", "-m", "other"])?;
    git(root, &["switch", "-q", "main"])?;
    fs::write(root.join("b"), b"main b\n")?;
    git(root, &["add", "b"])?;
    git(root, &["commit", "-q", "-m", "main"])?;
    let head = git_bytes(root, &["rev-parse", "HEAD"])?;
    let index = git_bytes(root, &["ls-files", "--stage", "-z"])?;
    let tree = git_bytes(root, &["write-tree"])?;
    let a = fs::read(root.join("a"))?;
    let b = fs::read(root.join("b"))?;

    injected(root, &["merge", "other"], "integration.before-checkout")?;
    ok(root, &["merge", "--abort"])?;
    assert_eq!(git_bytes(root, &["rev-parse", "HEAD"])?, head);
    assert_eq!(git_bytes(root, &["ls-files", "--stage", "-z"])?, index);
    assert_eq!(git_bytes(root, &["write-tree"])?, tree);
    assert_eq!(fs::read(root.join("a"))?, a);
    assert_eq!(fs::read(root.join("b"))?, b);
    git(root, &["fsck", "--strict"])?;
    Ok(())
}

#[test]
fn interrupted_reset_restore_and_move_have_deterministic_recovery() -> Result {
    let root = tempfile::tempdir()?;
    let root = root.path();
    init(root)?;
    let base = String::from_utf8(git_bytes(root, &["rev-parse", "HEAD"])?)?;
    let base = base.trim();
    fs::write(root.join("a"), b"second a\n")?;
    git(root, &["add", "a"])?;
    git(root, &["commit", "-q", "-m", "second"])?;

    injected(root, &["reset", "--hard", base], "reset.after-worktree")?;
    ok(root, &["reset", "--hard", base])?;
    assert_eq!(fs::read(root.join("a"))?, b"base a\n");

    fs::write(root.join("a"), b"dirty\n")?;
    injected(root, &["restore", "a"], "restore.after-worktree")?;
    ok(root, &["restore", "a"])?;
    assert_eq!(fs::read(root.join("a"))?, b"base a\n");

    injected(root, &["mv", "a", "moved"], "mv.after-worktree")?;
    assert!(!root.join("a").exists());
    assert_eq!(fs::read(root.join("moved"))?, b"base a\n");
    fs::rename(root.join("moved"), root.join("a"))?;
    ok(root, &["mv", "a", "moved"])?;
    assert_eq!(git_bytes(root, &["ls-files"])?, b"b\nmoved\n");
    git(root, &["fsck", "--strict"])?;
    Ok(())
}

#[test]
fn interrupted_stash_pop_retains_saved_work_and_is_retryable() -> Result {
    let root = tempfile::tempdir()?;
    let root = root.path();
    init(root)?;
    fs::write(root.join("a"), b"saved a\n")?;
    ok(root, &["stash", "push", "-m", "saved"])?;
    injected(root, &["stash", "pop"], "stash.after-apply")?;
    assert_eq!(fs::read(root.join("a"))?, b"saved a\n");
    assert!(!ok(root, &["stash", "list"])?.is_empty());
    ok(root, &["restore", "--worktree", "a"])?;
    ok(root, &["stash", "pop"])?;
    assert_eq!(fs::read(root.join("a"))?, b"saved a\n");
    assert!(ok(root, &["stash", "list"])?.is_empty());
    git(root, &["fsck", "--strict"])?;
    Ok(())
}
