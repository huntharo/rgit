//! Read parity while objects transition through loose, pack and MIDX layouts.
#![forbid(unsafe_code)]

#[allow(unused_imports)]
use crate::support;

use std::{fs, path::Path, process::Command};

use support::{Result, git, git_command};

fn rgit(root: &Path, args: &[&str]) -> Result<Vec<u8>> {
    let output = Command::new(env!("CARGO_BIN_EXE_rgit"))
        .arg("-C")
        .arg(root)
        .args(args)
        .output()?;
    assert!(
        output.status.success(),
        "rgit {args:?}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    Ok(output.stdout)
}

fn inspect(root: &Path) -> Result<Vec<Vec<u8>>> {
    let blob = String::from_utf8(git(root, &["rev-parse", "HEAD:a"])?.stdout)?;
    let commands: [&[&str]; 6] = [
        &["status", "--porcelain", "-z", "--no-renames"],
        &["diff", "--name-status"],
        &["log", "--format=%s"],
        &["show", "--no-patch", "--format=%s", "HEAD"],
        &["merge-base", "main", "topic"],
        &["cat-file", "blob", blob.trim()],
    ];
    commands
        .iter()
        .map(|args| rgit(root, args))
        .collect::<Result<Vec<_>>>()
}

fn git_ok(root: &Path, args: &[&str]) -> Result {
    let output = git_command(root)
        .args(args)
        .env("GIT_AUTHOR_NAME", "Layout")
        .env("GIT_AUTHOR_EMAIL", "layout@example.invalid")
        .env("GIT_COMMITTER_NAME", "Layout")
        .env("GIT_COMMITTER_EMAIL", "layout@example.invalid")
        .output()?;
    assert!(
        output.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    Ok(())
}

#[test]
fn loose_pack_and_midx_reads_are_identical() -> Result {
    let root = tempfile::tempdir()?;
    git_ok(root.path(), &["init", "-q", "-b", "main"])?;
    fs::write(root.path().join("a"), b"base a\n")?;
    fs::write(root.path().join("b"), b"base b\n")?;
    git_ok(root.path(), &["add", "."])?;
    git_ok(root.path(), &["commit", "-q", "-m", "base"])?;
    git_ok(root.path(), &["branch", "topic"])?;
    fs::write(root.path().join("b"), b"main b\n")?;
    git_ok(root.path(), &["commit", "-qam", "main change"])?;

    let loose = inspect(root.path())?;
    git_ok(root.path(), &["repack", "-ad"])?;
    assert_eq!(inspect(root.path())?, loose, "packed reads");
    git_ok(root.path(), &["multi-pack-index", "write"])?;
    assert_eq!(inspect(root.path())?, loose, "MIDX reads");
    git(root.path(), &["fsck", "--strict"])?;
    Ok(())
}
