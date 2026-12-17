//! Independent C Git fixtures for history integration and restart recovery.

#[allow(unused_imports)]
use crate::support;

use std::{
    fs,
    path::Path,
    process::{Command, Output},
};

use support::{Result, git, git_command};
use tempfile::TempDir;

fn command(root: &Path) -> Command {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_rgit"));
    cmd.arg("-C")
        .arg(root)
        .env("GIT_AUTHOR_DATE", "2026-01-01T00:00:00Z")
        .env("GIT_COMMITTER_DATE", "2026-01-01T00:00:00Z");
    cmd
}

fn expect(root: &Path, args: &[&str], code: i32) -> Result<Output> {
    let output = command(root).args(args).output()?;
    assert_eq!(output.status.code(), Some(code), "{args:?}: {output:?}");
    Ok(output)
}

fn init(hash: &str, backend: &str) -> Result<Option<TempDir>> {
    let root = tempfile::tempdir()?;
    let output = git_command(root.path())
        .args([
            "init",
            "-b",
            "main",
            &format!("--object-format={hash}"),
            &format!("--ref-format={backend}"),
        ])
        .output()?;
    if !output.status.success() {
        if String::from_utf8_lossy(&output.stderr).contains("unknown option")
            && std::env::var_os("CI").is_none()
        {
            if backend == "reftable" {
                eprintln!("SKIP {hash} reftable: C Git lacks --ref-format");
                return Ok(None);
            }
            git(
                root.path(),
                &["init", "-b", "main", &format!("--object-format={hash}")],
            )?;
        } else {
            return Err(format!("C Git init {hash}/{backend}: {output:?}").into());
        }
    }
    git(root.path(), &["config", "user.name", "Test"])?;
    git(
        root.path(),
        &["config", "user.email", "test@example.invalid"],
    )?;
    Ok(Some(root))
}

fn commit_file(root: &Path, path: &str, content: &[u8], subject: &str) -> Result {
    fs::write(root.join(path), content)?;
    git(root, &["add", path])?;
    git(root, &["commit", "-m", subject])?;
    Ok(())
}

fn receipts(root: &Path) -> Result {
    assert!(
        git(root, &["status", "--porcelain", "-uno"])?
            .stdout
            .is_empty()
    );
    git(root, &["fsck", "--strict"])?;
    Ok(())
}

fn divergence(root: &Path, conflict: bool) -> Result {
    commit_file(root, "mapped", b"first\nanchor\nlast\n", "base")?;
    git(root, &["branch", "base"])?;
    git(root, &["switch", "-c", "other"])?;
    let theirs = if conflict {
        b"theirs\nanchor\nlast\n".as_slice()
    } else {
        b"first\nanchor\nincoming\n"
    };
    commit_file(root, "mapped", theirs, "theirs")?;
    git(root, &["switch", "main"])?;
    commit_file(root, "mapped", b"ours\nanchor\nlast\n", "ours")
}

fn rev(root: &Path, expression: &str) -> Result<Vec<u8>> {
    Ok(git(root, &["rev-parse", expression])?.stdout)
}

#[test]
fn merge_matches_c_git_on_both_hashes_and_ref_backends() -> Result {
    for hash in ["sha1", "sha256"] {
        for backend in ["files", "reftable"] {
            let (Some(actual), Some(oracle)) = (init(hash, backend)?, init(hash, backend)?) else {
                continue;
            };
            for root in [actual.path(), oracle.path()] {
                divergence(root, false)?;
            }
            let root = actual.path();
            let head = rev(root, "HEAD")?;
            expect(root, &["merge", "--ff-only", "other"], 128)?;
            assert_eq!(rev(root, "HEAD")?, head);
            assert!(!root.join(".git/ORIG_HEAD").exists());
            expect(root, &["merge", "-m", "combine", "other"], 0)?;
            git(oracle.path(), &["merge", "-m", "combine", "other"])?;
            assert_eq!(rev(root, "HEAD")?, rev(oracle.path(), "HEAD")?);
            receipts(root)?;

            git(root, &["switch", "-c", "ff", "base"])?;
            expect(root, &["merge", "--ff-only", "other"], 0)?;
            assert_eq!(rev(root, "HEAD")?, rev(root, "other")?);
            git(root, &["switch", "-c", "no-ff", "base"])?;
            expect(root, &["merge", "--no-ff", "other"], 0)?;
            assert_eq!(rev(root, "HEAD^1")?, rev(root, "base")?);
            assert_eq!(rev(root, "HEAD^2")?, rev(root, "other")?);
            receipts(root)?;
        }
    }
    Ok(())
}

#[test]
fn conflict_index_markers_and_cross_tool_recovery_match_c_git() -> Result {
    for hash in ["sha1", "sha256"] {
        for backend in ["files", "reftable"] {
            let (Some(actual), Some(oracle)) = (init(hash, backend)?, init(hash, backend)?) else {
                continue;
            };
            for root in [actual.path(), oracle.path()] {
                divergence(root, true)?;
            }
            let root = actual.path();
            let head = rev(root, "HEAD")?;
            expect(root, &["merge", "other"], 1)?;
            let stopped = git_command(oracle.path())
                .args(["merge", "other"])
                .output()?;
            assert_eq!(stopped.status.code(), Some(1));
            for args in [
                &["status", "--porcelain"][..],
                &["ls-files", "-u"],
                &["diff", "--no-ext-diff"],
            ] {
                assert_eq!(
                    git(root, args)?.stdout,
                    git(oracle.path(), args)?.stdout,
                    "{hash}/{backend} {args:?}"
                );
            }
            assert_eq!(
                fs::read(root.join("mapped"))?,
                fs::read(oracle.path().join("mapped"))?
            );
            expect(root, &["commit", "-m", "unresolved"], 128)?;
            assert_eq!(rev(root, "HEAD")?, head);
            git(root, &["merge", "--abort"])?;
            git(oracle.path(), &["merge", "--abort"])?;
            receipts(root)?;
            expect(root, &["merge", "other"], 1)?;
            expect(root, &["merge", "--abort"], 0)?;
            assert_eq!(rev(root, "HEAD")?, head);
            receipts(root)?;

            expect(root, &["merge", "other"], 1)?;
            fs::write(root.join("mapped"), b"resolved\n")?;
            expect(root, &["add", "mapped"], 0)?;
            expect(root, &["commit"], 0)?;
            assert_eq!(rev(root, "HEAD^1")?, head);
            assert_eq!(rev(root, "HEAD^2")?, rev(root, "other")?);
            receipts(root)?;

            git(root, &["reset", "--hard", "HEAD^1"])?;
            expect(root, &["merge", "other"], 1)?;
            expect(root, &["merge", "--continue"], 128)?;
            assert!(root.join(".git/MERGE_HEAD").is_file());
            fs::write(root.join("mapped"), b"continued by rgit\n")?;
            expect(root, &["add", "mapped"], 0)?;
            expect(root, &["merge", "--continue", "-m", "continue merge"], 0)?;
            assert_eq!(rev(root, "HEAD^2")?, rev(root, "other")?);
            receipts(root)?;

            git(root, &["reset", "--hard", "HEAD^1"])?;
            expect(root, &["merge", "other"], 1)?;
            fs::write(root.join("mapped"), b"resolved by Git\n")?;
            git(root, &["add", "mapped"])?;
            let result = git_command(root)
                .env("GIT_EDITOR", "true")
                .args(["merge", "--continue"])
                .output()?;
            assert!(result.status.success(), "cross-tool continue: {result:?}");
            receipts(root)?;
        }
    }
    Ok(())
}

#[test]
fn replay_commits_match_c_git() -> Result {
    for hash in ["sha1", "sha256"] {
        for backend in ["files", "reftable"] {
            let (Some(actual), Some(oracle)) = (init(hash, backend)?, init(hash, backend)?) else {
                continue;
            };
            for root in [actual.path(), oracle.path()] {
                divergence(root, false)?;
                git(root, &["switch", "other"])?;
                commit_file(root, "extra", b"second change\n", "extra")?;
                git(root, &["switch", "main"])?;
                git(root, &["branch", "original"])?;
            }
            let root = actual.path();
            for args in [
                &["cherry-pick", "other^", "other"][..],
                &["revert", "HEAD"],
                &["rebase", "--onto", "other", "base"],
            ] {
                expect(root, args, 0)?;
                git(oracle.path(), args)?;
                assert_eq!(
                    rev(root, "HEAD^{tree}")?,
                    rev(oracle.path(), "HEAD^{tree}")?,
                    "{hash}/{backend} {args:?}"
                );
                if args[0] != "rebase" {
                    assert_eq!(rev(root, "HEAD")?, rev(oracle.path(), "HEAD")?);
                }
                receipts(root)?;
            }
            assert_eq!(
                git(root, &["symbolic-ref", "HEAD"])?.stdout,
                b"refs/heads/main\n"
            );
        }
    }
    Ok(())
}

// upstream=t3407
#[test]
fn stopped_replay_can_skip_abort_or_continue() -> Result {
    for hash in ["sha1", "sha256"] {
        for backend in ["files", "reftable"] {
            let Some(actual) = init(hash, backend)? else {
                continue;
            };
            let root = actual.path();
            divergence(root, true)?;
            let original = rev(root, "HEAD")?;
            expect(root, &["cherry-pick", "other"], 1)?;
            assert_eq!(
                fs::read(root.join(".git/CHERRY_PICK_HEAD"))?,
                rev(root, "other")?
            );
            assert!(!git(root, &["ls-files", "-u"])?.stdout.is_empty());
            expect(root, &["cherry-pick", "--skip"], 0)?;
            assert_eq!(rev(root, "HEAD")?, original);
            expect(root, &["revert", "other"], 1)?;
            assert_eq!(
                fs::read(root.join(".git/REVERT_HEAD"))?,
                rev(root, "other")?
            );
            expect(root, &["revert", "--abort"], 0)?;
            assert_eq!(rev(root, "HEAD")?, original);

            expect(root, &["rebase", "other"], 1)?;
            assert!(root.join(".git/rebase-merge/stopped-sha").exists());
            assert_eq!(rev(root, "HEAD")?, rev(root, "other")?);
            expect(root, &["rebase", "--abort"], 0)?;
            assert_eq!(rev(root, "HEAD")?, original);
            expect(root, &["rebase", "other"], 1)?;
            fs::write(root.join("mapped"), b"replayed resolution\n")?;
            expect(root, &["add", "mapped"], 0)?;
            expect(root, &["rebase", "--continue"], 0)?;
            assert_eq!(rev(root, "HEAD^")?, rev(root, "other")?);
            receipts(root)?;
        }
    }
    Ok(())
}

#[test]
#[cfg(debug_assertions)]
fn interrupted_merge_and_rebase_recover_from_fresh_processes() -> Result {
    for (args, point) in [
        (&["merge", "other"][..], "integration.stopped"),
        (&["rebase", "other"][..], "integration.after-ref"),
    ] {
        let actual = init("sha256", "files")?.ok_or("files fixture required")?;
        let root = actual.path();
        divergence(root, true)?;
        let original = rev(root, "HEAD")?;
        let status = command(root)
            .args(args)
            .env("RGIT_FAILPOINT", point)
            .status()?;
        assert!(!status.success());
        assert!(root.join(".git/rgit-integration").is_file());
        assert!(root.join(".git/ORIG_HEAD").is_file());
        assert!(!root.join(".git/worktrees.rgit.lock").exists());
        let owner = fs::File::open(root.join(".git/.guard-worktrees.rgit"))?;
        owner.try_lock()?;
        expect(root, &[args[0], "--abort"], 128)?;
        owner.unlock()?;
        drop(owner);
        expect(root, &[args[0], "--abort"], 0)?;
        assert_eq!(rev(root, "HEAD")?, original);
        receipts(root)?;

        let error = command(root)
            .args(args)
            .env("RGIT_FAILPOINT", format!("{point}:error"))
            .output()?;
        assert_eq!(error.status.code(), Some(128), "{error:?}");
        assert!(root.join(".git/rgit-integration").is_file());
        assert!(!root.join(".git/worktrees.rgit.lock").exists());
        if args[0] == "rebase" {
            expect(root, &["rebase", "--continue"], 1)?;
            fs::write(root.join("mapped"), b"resolved after reboot\n")?;
            expect(root, &["add", "mapped"], 0)?;
            expect(root, &["rebase", "--continue"], 0)?;
            assert_eq!(rev(root, "HEAD^")?, rev(root, "other")?);
        } else {
            expect(root, &["merge", "--abort"], 0)?;
        }
        receipts(root)?;
    }
    Ok(())
}

#[test]
fn merge_attributes_do_not_disable_restore() -> Result {
    let actual = init("sha1", "files")?.ok_or("files fixture required")?;
    let root = actual.path();
    divergence(root, false)?;
    fs::write(root.join(".gitattributes"), b"mapped merge=custom\n")?;
    fs::write(root.join("mapped"), b"unstaged\n")?;
    expect(root, &["restore", "mapped"], 0)?;
    assert_eq!(fs::read(root.join("mapped"))?, b"ours\nanchor\nlast\n");
    expect(root, &["merge", "other"], 128)?;
    assert!(!root.join(".git/rgit-integration").exists());
    receipts(root)
}

#[test]
#[cfg(debug_assertions)]
fn daily_writes_refuse_an_interrupted_fast_forward() -> Result {
    let actual = init("sha256", "files")?.ok_or("files fixture required")?;
    let root = actual.path();
    divergence(root, false)?;
    git(root, &["reset", "--hard", "base"])?;
    let original = rev(root, "HEAD")?;
    let output = command(root)
        .args(["merge", "--ff-only", "other"])
        .env("RGIT_FAILPOINT", "integration.after-index:error")
        .output()?;
    assert_eq!(output.status.code(), Some(128), "{output:?}");
    assert!(root.join(".git/rgit-integration").is_file());
    assert!(!root.join(".git/MERGE_HEAD").exists());
    expect(root, &["commit", "--amend", "--no-edit"], 128)?;
    expect(root, &["restore", "mapped"], 128)?;
    expect(root, &["stash", "push"], 128)?;
    assert_eq!(rev(root, "HEAD")?, original);
    expect(root, &["merge", "--continue"], 0)?;
    assert_eq!(rev(root, "HEAD")?, rev(root, "other")?);
    receipts(root)
}

#[test]
#[cfg(target_os = "macos")]
fn native_apfs_live_and_final_unmap_dirty_integration_refusal() -> Result {
    let helper =
        Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/lifecycle_support/apfs_write_gate.py");
    for hash in ["sha1", "sha256"] {
        for phase in ["live", "final-unmap"] {
            let actual = init(hash, "files")?.ok_or("files fixture required")?;
            let root = actual.path();
            divergence(root, false)?;
            let mapped = fs::read(root.join("mapped"))?;
            let index = fs::read(root.join(".git/index"))?;
            let head = rev(root, "HEAD")?;
            let mut driver = Command::new("python3");
            driver.arg(&helper).arg(root).arg(phase);
            for args in [
                &["merge", "other"][..],
                &["rebase", "other"],
                &["cherry-pick", "other"],
                &["revert", "other"],
                &["pull", "--ff-only", "origin", "main"],
            ] {
                driver
                    .arg("::command::")
                    .arg(env!("CARGO_BIN_EXE_rgit"))
                    .arg("-C")
                    .arg(root)
                    .args(args);
            }
            let output = driver.output()?;
            assert!(output.status.success(), "{output:?}");
            let stdout = std::str::from_utf8(&output.stdout)?;
            if stdout.contains("STATUS SKIP") && std::env::var_os("CI").is_none() {
                eprintln!("{stdout}");
                continue;
            }
            assert!(stdout.contains("STATUS PASS APFS"), "{stdout}");
            let diagnostic: String = b"local changes or an obstruction at mapped"
                .iter()
                .map(|byte| format!("{byte:02x}"))
                .collect();
            let results: Vec<_> = stdout
                .lines()
                .filter(|line| line.starts_with("RESULT "))
                .collect();
            assert_eq!(results.len(), 5, "{stdout}");
            assert!(
                results
                    .iter()
                    .all(|line| line.starts_with("RESULT 128 ") && line.contains(&diagnostic)),
                "{stdout}"
            );
            assert_eq!(
                fs::read(root.join("mapped"))?,
                mapped.iter().map(|byte| byte ^ 1).collect::<Vec<_>>()
            );
            assert_eq!(fs::read(root.join(".git/index"))?, index);
            assert_eq!(rev(root, "HEAD")?, head);
            assert!(!root.join(".git/ORIG_HEAD").exists());
            assert!(!root.join(".git/rgit-integration").exists());
            eprintln!("PASS native APFS integration {hash} {phase}");
        }
    }
    Ok(())
}

#[test]
#[cfg(not(target_os = "macos"))]
fn native_apfs_live_and_final_unmap_dirty_integration_refusal() {
    eprintln!("SKIP integration live/final-unmap requires native APFS");
}

#[test]
fn structural_and_content_conflicts_match_c_git_index() -> Result {
    for backend in ["files", "reftable"] {
        let (Some(actual), Some(oracle)) = (init("sha256", backend)?, init("sha256", backend)?)
        else {
            continue;
        };
        for root in [actual.path(), oracle.path()] {
            commit_file(root, "removed", b"base\n", "base")?;
            git(root, &["switch", "-c", "other"])?;
            fs::create_dir(root.join("collision"))?;
            fs::write(root.join("collision/child"), b"child\n")?;
            fs::write(root.join("added"), b"theirs\n")?;
            git(root, &["add", "."])?;
            git(root, &["rm", "removed"])?;
            git(root, &["commit", "-m", "theirs"])?;
            git(root, &["switch", "main"])?;
            fs::write(root.join("collision"), b"ours\n")?;
            fs::write(root.join("added"), b"ours\n")?;
            fs::write(root.join("removed"), b"ours\n")?;
            git(root, &["add", "."])?;
            git(root, &["commit", "-m", "ours"])?;
        }
        expect(actual.path(), &["merge", "other"], 1)?;
        let result = git_command(oracle.path())
            .args(["merge", "other"])
            .output()?;
        assert_eq!(result.status.code(), Some(1), "{result:?}");
        assert_eq!(
            git(actual.path(), &["ls-files", "-s"])?.stdout,
            git(oracle.path(), &["ls-files", "-s"])?.stdout
        );
        expect(actual.path(), &["merge", "--abort"], 0)?;
        receipts(actual.path())?;
    }
    Ok(())
}
