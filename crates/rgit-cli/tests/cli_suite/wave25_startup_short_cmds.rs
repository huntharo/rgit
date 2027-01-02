//! Wave 25 Lane 1 (`PWR-1359` / `W25-A`) real-binary CLI parity & security
//! boundary tests for the five everyday short commands:
//! - `rev-list --first-parent HEAD~50..HEAD`
//! - `log -n 50 --oneline`
//! - `tag --sort=-v:refname`
//! - `branch -a`
//! - `for-each-ref`
#![forbid(unsafe_code)]

use crate::support::{Result, git, git_command};
use std::{
    fs,
    io::Write,
    path::Path,
    process::{Command, Output, Stdio},
};

fn run_rgit(root: &Path, args: &[&str]) -> Result<Output> {
    Ok(Command::new(env!("CARGO_BIN_EXE_rgit"))
        .current_dir(root)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", root.join("no-global-config"))
        .args(args)
        .output()?)
}

fn fast_import(root: &Path, stream: &str) -> Result {
    let mut child = git_command(root)
        .args(["fast-import", "--quiet"])
        .stdin(Stdio::piped())
        .spawn()?;
    {
        let stdin = child.stdin.as_mut().ok_or("stdin")?;
        stdin.write_all(stream.as_bytes())?;
    }
    assert!(child.wait()?.success());
    Ok(())
}

fn bulk_refs(root: &Path, lines: &str) -> Result {
    let mut child = git_command(root)
        .args(["update-ref", "--stdin"])
        .stdin(Stdio::piped())
        .spawn()?;
    {
        let stdin = child.stdin.as_mut().ok_or("stdin")?;
        stdin.write_all(lines.as_bytes())?;
    }
    assert!(child.wait()?.success());
    Ok(())
}

fn assert_exact_parity(root: &Path, args: &[&str], label: &str) -> Result {
    let expected = git_command(root)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", root.join("no-global-config"))
        .args(args)
        .output()?;
    let actual = run_rgit(root, args)?;
    assert_eq!(
        actual.status.code(),
        expected.status.code(),
        "{label}: exit code mismatch for {args:?}\ngit  stderr: {}\nrgit stderr: {}",
        String::from_utf8_lossy(&expected.stderr),
        String::from_utf8_lossy(&actual.stderr)
    );
    assert_eq!(
        actual.stdout, expected.stdout,
        "{label}: stdout mismatch for {args:?}"
    );
    Ok(())
}

#[test]
fn cli_five_short_commands_exact_parity_dual_hash_and_backend() -> Result {
    for hash in ["sha1", "sha256"] {
        for backend in ["files", "reftable"] {
            let dir = tempfile::tempdir()?;
            let root = dir.path();
            let mut init = vec!["init", "-q", "-b", "main", "--object-format", hash];
            if backend == "reftable" {
                init.extend(["--ref-format", "reftable"]);
            }
            git(root, &init)?;
            git(root, &["config", "user.name", "Wave25"])?;
            git(root, &["config", "user.email", "wave25@example.invalid"])?;

            let mut stream = String::new();
            for i in 1..=70usize {
                // Include mild clock skew on every 11th commit to verify heap order.
                let ts = if i % 11 == 0 {
                    1_710_000_000 + i * 20 - 35
                } else {
                    1_710_000_000 + i * 20
                };
                let msg = format!("subject {i:03}\n\nparagraph {i}");
                stream.push_str(&format!(
                    "commit refs/heads/main\nmark :{i}\nauthor Wave25 <w@example.invalid> {ts} +0000\ncommitter Wave25 <w@example.invalid> {ts} +0000\ndata {}\n{msg}\n",
                    msg.len()
                ));
                if i > 1 {
                    stream.push_str(&format!("from :{}\n", i - 1));
                }
                let body = format!("v{i}\n");
                stream.push_str(&format!(
                    "M 100644 inline f.txt\ndata {}\n{body}\n",
                    body.len()
                ));
            }
            fast_import(root, &stream)?;
            let head = String::from_utf8(git(root, &["rev-parse", "HEAD"])?.stdout)?
                .trim()
                .to_owned();
            let mut updates =
                format!("create refs/heads/topic {head}\ncreate refs/remotes/origin/main {head}\n");
            for i in 0..85usize {
                updates.push_str(&format!(
                    "create refs/tags/v{}.{}.{} {head}\n",
                    i / 20,
                    (i / 4) % 5,
                    i % 4
                ));
            }
            bulk_refs(root, &updates)?;
            git(root, &["tag", "-a", "-m", "signed-style tag", "v9.9.9"])?;
            git(
                root,
                &[
                    "symbolic-ref",
                    "refs/remotes/origin/HEAD",
                    "refs/remotes/origin/main",
                ],
            )?;
            git(root, &["pack-refs", "--all"])?;
            git(root, &["repack", "-adq"])?;
            git(root, &["commit-graph", "write", "--reachable"])?;

            let label = format!("{hash}/{backend}");
            for args in [
                &["rev-list", "--first-parent", "HEAD~50..HEAD"][..],
                &["rev-list", "--first-parent", "--reverse", "HEAD~15..HEAD"][..],
                &["rev-list", "--first-parent", "HEAD~0..HEAD"][..],
                &["log", "-n", "50", "--oneline"][..],
                &["log", "-n", "20", "--oneline", "--first-parent"][..],
                &["log", "-n", "10", "--oneline", "--abbrev=12"][..],
                &["log", "-n", "10", "--oneline", "--no-abbrev-commit"][..],
                &["tag", "--sort=-v:refname"][..],
                &["tag", "--sort=v:refname"][..],
                &["tag", "-l"][..],
                &["branch", "-a"][..],
                &["branch"][..],
                &["branch", "-r"][..],
                &["for-each-ref"][..],
            ] {
                assert_exact_parity(root, args, &label)?;
            }
        }
    }
    Ok(())
}

#[test]
fn cli_fast_read_edge_cases_and_config_security_boundaries() -> Result {
    let dir = tempfile::tempdir()?;
    let root = dir.path();
    git(root, &["init", "-q", "-b", "main"])?;
    git(root, &["config", "user.name", "Wave25"])?;
    git(root, &["config", "user.email", "wave25@example.invalid"])?;
    for i in 1..=6usize {
        fs::write(root.join("a.txt"), format!("{i}\n"))?;
        git(root, &["add", "a.txt"])?;
        git(root, &["commit", "-qm", &format!("c{i}")])?;
    }
    git(root, &["tag", "v1.0"])?;
    git(root, &["tag", "v2.0"])?;
    git(root, &["pack-refs", "--all"])?;
    git(root, &["repack", "-adq"])?;

    // 1. Explicit bombGuardMemoryLimit=1M must STILL fail with exit 128 on all 5 fast reads.
    for args in [
        &["-c", "rgit.bombGuardMemoryLimit=1M", "branch", "-a"][..],
        &[
            "-c",
            "rgit.bombGuardMemoryLimit=1M",
            "tag",
            "--sort=-v:refname",
        ][..],
        &["-c", "rgit.bombGuardMemoryLimit=1M", "for-each-ref"][..],
        &[
            "-c",
            "rgit.bombGuardMemoryLimit=1M",
            "rev-list",
            "--first-parent",
            "HEAD~2..HEAD",
        ][..],
        &[
            "-c",
            "rgit.bombGuardMemoryLimit=1M",
            "log",
            "-n",
            "3",
            "--oneline",
        ][..],
    ] {
        let out = run_rgit(root, args)?;
        assert_eq!(out.status.code(), Some(128), "expected 128 for {args:?}");
        assert!(
            String::from_utf8_lossy(&out.stderr).contains("at least 16 MiB"),
            "missing diagnostic for {args:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    }

    // 2. Repo-local config `rgit.bombGuardMemoryLimit = 1M` (with no `-c` override!)
    //    must ALSO be enforced inside `try_run_fast_read`.
    git(root, &["config", "rgit.bombGuardMemoryLimit", "1M"])?;
    for args in [
        &["branch", "-a"][..],
        &["tag", "--sort=-v:refname"][..],
        &["log", "-n", "3", "--oneline"][..],
    ] {
        let out = run_rgit(root, args)?;
        assert_eq!(
            out.status.code(),
            Some(128),
            "repo config limit missed for {args:?}"
        );
    }
    git(root, &["config", "--unset", "rgit.bombGuardMemoryLimit"])?;

    // 3. Explicit color=always & --decorate=short fall back cleanly to full parity.
    assert_exact_parity(
        root,
        &["-c", "color.branch=always", "branch", "-a"],
        "color branch",
    )?;
    assert_exact_parity(
        root,
        &["-c", "color.ui=always", "log", "-n", "3", "--oneline"],
        "color log",
    )?;
    assert_exact_parity(
        root,
        &["log", "--decorate=short", "-n", "3", "--oneline"],
        "decorate log",
    )?;
    assert_exact_parity(
        root,
        &["-c", "core.abbrev=9", "log", "-n", "3", "--oneline"],
        "abbrev log",
    )?;

    // 4. Detached HEAD branch -a fallback parity.
    git(root, &["checkout", "-q", "--detach", "HEAD"])?;
    assert_exact_parity(root, &["branch", "-a"], "detached branch -a")?;
    git(root, &["checkout", "-q", "main"])?;

    // 5. Combined patch modes (`--cc`, `-c`) on a merge with a combined hunk
    //    must not be swallowed by plain oneline fast dispatch (#04).
    git(root, &["checkout", "-qb", "side-cc"])?;
    fs::write(root.join("f.txt"), "side line\n")?;
    git(root, &["add", "f.txt"])?;
    git(root, &["commit", "-qm", "side edit"])?;
    git(root, &["checkout", "-q", "main"])?;
    fs::write(root.join("f.txt"), "main line\n")?;
    git(root, &["add", "f.txt"])?;
    git(root, &["commit", "-qm", "main edit"])?;
    let _ = git_command(root)
        .args(["merge", "--no-commit", "side-cc"])
        .output()?;
    fs::write(root.join("f.txt"), "resolved combined line\n")?;
    git(root, &["add", "f.txt"])?;
    git(root, &["commit", "-qm", "merge combined"])?;
    assert_exact_parity(
        root,
        &["log", "-1", "--oneline", "--cc"],
        "log oneline --cc",
    )?;
    assert_exact_parity(root, &["log", "-1", "--oneline", "-c"], "log oneline -c")?;

    // 6. Symlink .mailmap still emits warning on `log -n 3 --oneline`.
    #[cfg(unix)]
    {
        fs::write(root.join("real-mailmap"), "A <a@b.c>\n")?;
        std::os::unix::fs::symlink(root.join("real-mailmap"), root.join(".mailmap"))?;
        let out = run_rgit(root, &["log", "-n", "3", "--oneline"])?;
        assert!(out.status.success());
        assert!(
            String::from_utf8_lossy(&out.stderr).contains("mailmap"),
            "expected symlink .mailmap warning, got: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        fs::remove_file(root.join(".mailmap"))?;
    }

    Ok(())
}
