//! Repository-level refusal matrices and pre-mutation policy oracles.
#![forbid(unsafe_code)]

#[allow(dead_code)]
mod support;

use std::{collections::BTreeMap, fs, path::Path, process::Command};

use support::{Result, git_command};

fn git_ok(root: &Path, args: &[&str]) -> Result {
    let output = git_command(root)
        .args(args)
        .env("GIT_AUTHOR_NAME", "Policy")
        .env("GIT_AUTHOR_EMAIL", "policy@example.invalid")
        .env("GIT_COMMITTER_NAME", "Policy")
        .env("GIT_COMMITTER_EMAIL", "policy@example.invalid")
        .output()?;
    assert!(
        output.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    Ok(())
}

fn repository_bytes(root: &Path) -> Result<BTreeMap<String, Vec<u8>>> {
    fn visit(root: &Path, directory: &Path, out: &mut BTreeMap<String, Vec<u8>>) -> Result {
        let mut entries = fs::read_dir(directory)?.collect::<std::io::Result<Vec<_>>>()?;
        entries.sort_by_key(std::fs::DirEntry::file_name);
        for entry in entries {
            let path = entry.path();
            let relative = path.strip_prefix(root)?;
            if relative == Path::new(".git/maintenance.lock")
                || relative == Path::new(".git/description")
                || relative.starts_with(".git/hooks")
                || relative.starts_with(".git/info")
            {
                continue;
            }
            let kind = entry.file_type()?;
            if kind.is_dir() {
                visit(root, &path, out)?;
            } else if kind.is_file() {
                out.insert(relative.to_string_lossy().into_owned(), fs::read(path)?);
            }
        }
        Ok(())
    }
    let mut bytes = BTreeMap::new();
    visit(root, root, &mut bytes)?;
    Ok(bytes)
}

fn assert_backend_refusal(root: &Path, args: &[&str], expected: &[&str]) -> Result {
    let before = repository_bytes(root)?;
    let output = Command::new(env!("CARGO_BIN_EXE_rgit"))
        .arg("-C")
        .arg(root)
        .args(args)
        .env("GIT_AUTHOR_NAME", "Policy")
        .env("GIT_AUTHOR_EMAIL", "policy@example.invalid")
        .env("GIT_COMMITTER_NAME", "Policy")
        .env("GIT_COMMITTER_EMAIL", "policy@example.invalid")
        .output()?;
    assert_eq!(output.status.code(), Some(128), "{args:?}: {output:?}");
    let diagnostic = String::from_utf8_lossy(&output.stderr);
    assert!(
        expected.iter().any(|needle| diagnostic.contains(needle)),
        "{args:?}: {diagnostic}"
    );
    assert_eq!(
        repository_bytes(root)?,
        before,
        "{args:?} mutated repository bytes before refusal"
    );
    Ok(())
}

#[test]
fn every_files_ref_only_workflow_refuses_reftable_before_mutation() -> Result {
    let root = tempfile::tempdir()?;
    let output = git_command(root.path())
        .args([
            "init",
            "-q",
            "-b",
            "main",
            "--object-format=sha1",
            "--ref-format=reftable",
        ])
        .output()?;
    if !output.status.success() {
        eprintln!(
            "skipping: C Git cannot construct a reftable fixture: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        return Ok(());
    }
    git_ok(root.path(), &["config", "maintenance.auto", "false"])?;
    git_ok(root.path(), &["config", "gc.auto", "0"])?;
    fs::write(root.path().join("a"), b"base\n")?;
    git_ok(root.path(), &["add", "a"])?;
    git_ok(root.path(), &["commit", "-q", "-m", "base"])?;

    assert_backend_refusal(root.path(), &["reset", "--soft", "HEAD"], &["refstorage"])?;
    git_ok(
        root.path(),
        &["symbolic-ref", "HEAD", "refs/heads/main/nested"],
    )?;
    assert_backend_refusal(
        root.path(),
        &["commit", "--allow-empty", "-m", "namespace collision"],
        &["invalid reference name"],
    )?;
    git_ok(root.path(), &["symbolic-ref", "HEAD", "refs/heads/main"])?;
    git_ok(
        root.path(),
        &["config", "extensions.compatObjectFormat", "sha256"],
    )?;
    for args in [
        &["add", "a"][..],
        &["add", "-u"],
        &["checkout", "-b", "blocked"],
        &["checkout", "--", "a"],
        &["switch", "-c", "blocked"],
        &["branch", "blocked"],
        &["branch", "-u", "blocked"],
        &["commit", "--allow-empty", "-m", "blocked"],
        &["commit", "-a", "--allow-empty", "-m", "blocked"],
        &["stash", "list"],
        &["restore", "a"],
        &["rm", "--cached", "a"],
        &["mv", "a", "blocked"],
        &["worktree", "list"],
        &["status", "--porcelain=v2"],
        &["refs", "migrate", "--ref-format=files"],
    ] {
        assert_backend_refusal(root.path(), args, &["compatobjectformat"])?;
    }
    Ok(())
}
