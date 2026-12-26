//! Core unit/integration coverage for symlink (`120000`) blame, type-change
//! boundaries, directory/gitlink rejection, and anchored worktree reads
//! (PWR-1010).
use std::{fs, io::Write as _, path::Path, process::Command};

use rgit_core::{
    BStr, Error, Repository,
    blame::{BlameOptions, Contents},
};

type Result<T = ()> = std::result::Result<T, Box<dyn std::error::Error>>;

fn git(root: &Path, args: &[&str]) -> Result<Vec<u8>> {
    let mut cmd = Command::new("git");
    for (k, _) in std::env::vars_os() {
        if k.to_string_lossy().starts_with("GIT_") {
            cmd.env_remove(k);
        }
    }
    let out = cmd
        .current_dir(root)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", root.join("missing-global"))
        .env("GIT_AUTHOR_NAME", "Core Tester")
        .env("GIT_AUTHOR_EMAIL", "core@example.invalid")
        .env("GIT_COMMITTER_NAME", "Core Tester")
        .env("GIT_COMMITTER_EMAIL", "core@example.invalid")
        .env("GIT_AUTHOR_DATE", "1700000000 +0000")
        .env("GIT_COMMITTER_DATE", "1700000000 +0000")
        .args(args)
        .output()?;
    assert!(
        out.status.success(),
        "git {args:?} failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    Ok(out.stdout)
}

fn fast_import(root: &Path, stream: &[u8]) -> Result {
    let mut cmd = Command::new("git");
    for (k, _) in std::env::vars_os() {
        if k.to_string_lossy().starts_with("GIT_") {
            cmd.env_remove(k);
        }
    }
    let mut child = cmd
        .current_dir(root)
        .args(["fast-import", "--quiet"])
        .stdin(std::process::Stdio::piped())
        .spawn()?;
    if let Some(mut stdin) = child.stdin.take() {
        stdin.write_all(stream)?;
    }
    assert!(child.wait()?.success());
    Ok(())
}

#[test]
fn core_blame_handles_committed_symlinks_and_rejects_dirs_and_gitlinks() -> Result {
    for hash in ["sha1", "sha256"] {
        let dir = tempfile::tempdir()?;
        let root = dir.path();
        git(
            root,
            &[
                "init",
                "--bare",
                "-q",
                "-b",
                "main",
                &format!("--object-format={hash}"),
            ],
        )?;

        let sub = tempfile::tempdir()?;
        git(
            sub.path(),
            &[
                "init",
                "-q",
                "-b",
                "main",
                &format!("--object-format={hash}"),
            ],
        )?;
        fs::write(sub.path().join("a"), b"a\n")?;
        git(sub.path(), &["add", "a"])?;
        git(sub.path(), &["commit", "-qm", "sub"])?;
        let sub_oid = String::from_utf8(git(sub.path(), &["rev-parse", "HEAD"])?)?
            .trim()
            .to_owned();

        let stream = format!(
            "commit refs/heads/main\nmark :1\n\
             author A <a@x.invalid> 1700000000 +0000\n\
             committer C <c@x.invalid> 1700000000 +0000\n\
             data 2\nc1\n\
             M 120000 inline AGENTS.md\ndata 6\nREADME\n\
             M 100644 inline dir/f\ndata 2\nx\n\
             M 160000 {sub_oid} mod\n\
             \n\
             commit refs/heads/main\nmark :2\n\
             author A <a@x.invalid> 1700000060 +0000\n\
             committer C <c@x.invalid> 1700000060 +0000\n\
             data 2\nc2\nfrom :1\n\
             M 100644 inline AGENTS.md\ndata 6\nREADME\n"
        );
        fast_import(root, stream.as_bytes())?;

        let repo = Repository::discover_history(root)?;
        let c1 = repo.blame(Some(BStr::new(b"main~1")), b"AGENTS.md", Some(1..=30))?;
        assert_eq!(c1.lines.len(), 1);
        assert_eq!(c1.lines[0].text, b"README");
        assert!(c1.origins[c1.lines[0].origin].boundary);

        // Regular file replacing symlink with identical bytes stops at c2 (no previous).
        let c2 = repo.blame(Some(BStr::new(b"main")), b"AGENTS.md", None)?;
        assert_eq!(c2.lines.len(), 1);
        assert_eq!(c2.lines[0].text, b"README");
        assert!(!c2.origins[c2.lines[0].origin].boundary);
        assert!(c2.origins[c2.lines[0].origin].previous.is_none());

        // Directories and gitlinks remain refused.
        for non_blameable in [b"dir".as_slice(), b"mod".as_slice()] {
            let err = repo
                .blame(Some(BStr::new(b"main")), non_blameable, None)
                .err()
                .ok_or("expected error for non-blameable entry")?;
            assert!(
                matches!(err, Error::UnsupportedCapability(_)),
                "unexpected error for {}: {err:?}",
                String::from_utf8_lossy(non_blameable)
            );
        }
    }
    Ok(())
}

#[cfg(unix)]
#[test]
fn core_blame_worktree_symlink_reads_link_bytes_and_refuses_symlinked_parent() -> Result {
    use std::os::unix::fs::symlink;

    let outside = tempfile::tempdir()?;
    let outside_file = outside.path().join("outside.txt");
    fs::write(&outside_file, b"OUTSIDE_CONTENT\n")?;

    let dir = tempfile::tempdir()?;
    let root = dir.path();
    git(root, &["init", "-q", "-b", "main"])?;
    symlink(&outside_file, root.join("link"))?;
    fs::create_dir_all(root.join("real_dir"))?;
    fs::write(root.join("real_dir/f.txt"), b"hello\n")?;
    git(root, &["add", "."])?;
    git(root, &["commit", "-qm", "c1"])?;

    let repo = Repository::discover(root)?;
    let blame = repo.blame_with_options(None, b"link", &BlameOptions::default())?;
    assert_eq!(blame.lines.len(), 1);
    assert_eq!(
        blame.lines[0].text,
        outside_file.as_os_str().as_encoded_bytes()
    );
    assert!(blame.origins[blame.lines[0].origin].commit.is_some());

    // Replacing a tracked parent directory with a symlink must be refused by anchored fsx.
    fs::remove_dir_all(root.join("real_dir"))?;
    symlink(outside.path(), root.join("real_dir"))?;
    assert!(repo.blame(None, b"real_dir/f.txt", None).is_err());
    Ok(())
}

#[test]
fn core_blame_contents_propagates_corrupt_index_error() -> Result {
    let dir = tempfile::tempdir()?;
    let root = dir.path();
    git(root, &["init", "-q", "-b", "main"])?;
    let stream = b"commit refs/heads/main\nmark :1\n\
                   author A <a@x.invalid> 1700000000 +0000\n\
                   committer C <c@x.invalid> 1700000000 +0000\n\
                   data 2\nc1\n\
                   M 120000 inline link\ndata 6\nREADME\n";
    fast_import(root, stream)?;
    // Corrupt `.git/index` and ensure `--contents` surfaces the error instead
    // of silently falling back to `FileKind::Regular`.
    fs::write(root.join(".git/index"), b"CORRUPT_INDEX_BYTES")?;
    let repo = Repository::discover(root)?;
    let options = BlameOptions {
        contents: Some(Contents {
            data: b"README".to_vec(),
            label: b"standard input".to_vec(),
        }),
        ..BlameOptions::default()
    };
    assert!(
        repo.blame_with_options(Some(BStr::new(b"HEAD")), b"link", &options)
            .is_err(),
        "corrupt index must propagate error during blame --contents"
    );
    Ok(())
}
