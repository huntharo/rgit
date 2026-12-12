//! Independent C Git fixtures for daily commands across the storage matrix.
#![allow(dead_code)]

use crate::lifecycle_support;
use crate::support;

use std::{
    fs,
    path::Path,
    process::{Command, Output},
};
use support::{Result, git, git_command, rgit, same};

fn init(hash: &str, refs: &str) -> Result<tempfile::TempDir> {
    let dir = tempfile::tempdir()?;
    let root = dir.path();
    git(
        root,
        &[
            "init",
            "-q",
            "-b",
            "main",
            "--object-format",
            hash,
            "--ref-format",
            refs,
        ],
    )?;
    git(root, &["config", "user.name", "Test"])?;
    git(root, &["config", "user.email", "test@example.invalid"])?;
    git(root, &["config", "core.autocrlf", "false"])?;
    Ok(dir)
}

fn seed(root: &Path) -> Result {
    fs::create_dir(root.join("dir"))?;
    fs::write(root.join("dir/nested"), b"abc\n")?;
    fs::write(root.join("mapped"), b"old content\n")?;
    fs::write(root.join("gone"), b"delete me\n")?;
    fs::write(root.join(".gitignore"), b"*.ignore\nignored/\n")?;
    fs::create_dir(root.join("ignored"))?;
    fs::write(root.join("ignored/inside"), b"ignored directory member\n")?;
    fs::write(root.join("marked.ignore"), b"tracked but ignored\n")?;
    git(root, &["add", "."])?;
    git(root, &["add", "-f", "marked.ignore"])?;
    git(root, &["commit", "-qm", "base"])?;
    git(root, &["branch", "topic"])?;
    git(root, &["tag", "-a", "-m", "inner", "v1"])?;
    fs::write(root.join("mapped"), b"new content\n")?;
    git(root, &["commit", "-qam", "next"])?;
    git(root, &["remote", "add", "origin", "."])?;
    git(
        root,
        &[
            "config",
            "--replace-all",
            "remote.origin.fetch",
            "+refs/heads/*:refs/remotes/origin/custom/*",
        ],
    )?;
    git(
        root,
        &["update-ref", "refs/remotes/origin/custom/main", "topic"],
    )?;
    git(
        root,
        &["update-ref", "refs/remotes/origin/custom/dwim", "topic"],
    )?;
    git(
        root,
        &[
            "symbolic-ref",
            "refs/remotes/origin/HEAD",
            "refs/remotes/origin/custom/main",
        ],
    )?;
    git(root, &["branch", "-u", "origin/custom/main", "main"])?;
    Ok(())
}

fn run(root: &Path, args: &[&str]) -> Result<Output> {
    let mut command = Command::new(env!("CARGO_BIN_EXE_rgit"));
    command
        .arg("-C")
        .arg(root)
        .args(args)
        .env("GIT_AUTHOR_DATE", "2026-01-01T00:00:00Z")
        .env("GIT_COMMITTER_DATE", "2026-01-01T00:00:00Z");
    let output = command.output()?;
    assert!(
        output.status.success(),
        "{args:?}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    Ok(output)
}

fn pair(left: &Path, right: &Path, args: &[&str]) -> Result {
    let expected = git(left, args)?;
    let actual = run(right, args)?;
    assert_eq!(actual.stdout, expected.stdout, "{args:?}");
    Ok(())
}

fn equal_state(left: &Path, right: &Path) -> Result {
    for args in [
        &["status", "--porcelain=v2", "--branch", "-z"][..],
        &["ls-files", "-sz"],
        &["show-ref", "-d"],
        &["rev-parse", "HEAD"],
    ] {
        assert_eq!(
            git(left, args)?.stdout,
            git(right, args)?.stdout,
            "{args:?}"
        );
    }
    Ok(())
}

#[test]
fn listings_and_revisions_match_in_all_layouts() -> Result {
    for hash in ["sha1", "sha256"] {
        for refs in ["files", "reftable"] {
            let root = init(hash, refs)?;
            let root = root.path();
            seed(root)?;
            git(root, &["checkout", "-q", "topic"])?;
            git(root, &["checkout", "-q", "--detach", "main"])?;
            same(root, &["branch", "-vv"])?;
            git(root, &["checkout", "-q", "main"])?;
            fs::remove_file(root.join("gone"))?;
            fs::write(root.join("mapped"), b"modified\n")?;
            fs::write(root.join("fresh"), b"new\n")?;
            fs::write(root.join("fresh.ignore"), b"ignored\n")?;
            for args in [
                &["show-ref", "-d"][..],
                &["show-ref", "--heads", "--tags", "--abbrev=9"],
                &["show-ref", "-s8", "main"],
                &["show-ref", "-ds8", "v1"],
                &["show-ref", "--hash=12", "--abbrev=8", "main"],
                &["show-ref", "--verify"],
                &["show-ref", "--hash", "refs/tags/v1"],
                &["show-ref", "--verify", "refs/heads/main", "HEAD"],
                &["show-ref", "--verify", "-q", "refs/heads/no"],
                &["show-ref", "--exists", "refs/heads/no"],
                &["show-ref", "--exists", "HEAD"],
                &["branch", "-avv"],
                &["branch", "-rv"],
                &["branch", "--list", "top*"],
                &["branch", "--show-current"],
                &["branch", "--merged", "topic"],
                &["branch", "--no-merged"],
                &["branch", "--contains", "main"],
                &["ls-files", "-odms", "--exclude-standard"],
                &["ls-files", "-oi", "--exclude-standard"],
                &["ls-files", "-ci", "--exclude-standard"],
                &["ls-files", "-dms", "--", "gone"],
                &["ls-files", "-cz", "*.ignore"],
                &["ls-files", "-o"],
                &["ls-tree", "HEAD"],
                &["ls-tree", "-rtl", "HEAD"],
                &["ls-tree", "-rdl", "HEAD"],
                &["ls-tree", "-rd", "HEAD", "dir/"],
                &["ls-tree", "-rd", "HEAD", "dir/nested"],
                &["ls-tree", "-d", "HEAD", "dir/nested"],
                &["ls-tree", "-d", "HEAD", "mapped"],
                &["ls-tree", "--name-only", "-z", "HEAD", "dir/nested"],
                &["ls-tree", "-t", "HEAD", "dir/"],
                &["rev-parse", "--verify", "@{u}"],
                &["rev-parse", "main@{upstream}^{tree}"],
                &["rev-parse", "--abbrev-ref", "@{u}"],
                &["rev-parse", "@{-1}", "@{-2}", "@{-3}"],
            ] {
                same(root, args)?;
            }
            for args in [
                &["ls-files", "../mapped"][..],
                &["ls-tree", "HEAD"],
                &["ls-tree", "--full-tree", "HEAD"],
                &["ls-tree", "--full-name", "HEAD"],
                &["ls-tree", "HEAD", "../mapped"],
            ] {
                same(&root.join("dir"), args)?;
            }
        }
    }
    Ok(())
}

#[test]
fn daily_writes_match_git_state_in_all_layouts() -> Result {
    for hash in ["sha1", "sha256"] {
        for refs in ["files", "reftable"] {
            let left = init(hash, refs)?;
            let right = init(hash, refs)?;
            let (left, right) = (left.path(), right.path());
            for root in [left, right] {
                seed(root)?;
                fs::write(root.join("unrelated"), b"new path\n")?;
            }
            for args in [
                &["checkout", "-b", "local", "topic"][..],
                &["checkout", "-"],
                &["checkout", "--detach", "topic"],
                &["switch", "-"],
                &["checkout", "-B", "local", "main"],
                &["checkout", "dwim"],
                &["branch", "-u", "main", "dwim"],
                &["branch", "--unset-upstream", "dwim"],
                &["checkout", "main"],
            ] {
                let expected = git(left, args)?;
                let actual = run(right, args)?;
                if args[0] == "branch" {
                    assert_eq!(actual.stdout, expected.stdout, "{args:?}");
                }
                equal_state(left, right)?;
            }
            for root in [left, right] {
                fs::write(root.join("mapped"), b"dirty tracked\n")?;
                fs::remove_file(root.join("gone"))?;
            }
            assert!(!rgit(right, &["checkout", "topic"])?.status.success());
            equal_state(left, right)?;
            for args in [
                &["checkout", "-f", "topic"][..],
                &["checkout", "main", "--", "mapped"],
                &["checkout", "--", "mapped"],
            ] {
                git(left, args)?;
                run(right, args)?;
                equal_state(left, right)?;
            }
            for root in [left, right] {
                fs::write(root.join("mapped"), b"restaged\n")?;
                fs::remove_file(root.join("gone"))?;
                fs::write(root.join("new.ignore"), b"forced\n")?;
            }
            for args in [
                &["add", "-u", "--", "gone"][..],
                &["add", "-u"],
                &["add", "-f", "new.ignore"],
                &["commit", "-qam", "tracked"],
                &["add", "-A"],
                &["commit", "-qam", "all"],
            ] {
                pair(left, right, args)?;
                equal_state(left, right)?;
            }
            git(right, &["fsck", "--strict"])?;
        }
    }
    Ok(())
}

#[test]
fn branch_self_upstream_is_a_successful_noop() -> Result {
    for hash in ["sha1", "sha256"] {
        for refs in ["files", "reftable"] {
            let left = init(hash, refs)?;
            let right = init(hash, refs)?;
            let (left, right) = (left.path(), right.path());
            for root in [left, right] {
                seed(root)?;
            }

            let expected = git_command(left).args(["branch", "-u", "main"]).output()?;
            let actual = rgit(right, &["branch", "-u", "main"])?;
            assert_eq!(actual.status.code(), expected.status.code());
            assert_eq!(actual.stdout, expected.stdout);
            assert_eq!(actual.stderr, expected.stderr);
            equal_state(left, right)?;
            for key in ["branch.main.remote", "branch.main.merge"] {
                assert_eq!(
                    git(left, &["config", "--get", key])?.stdout,
                    git(right, &["config", "--get", key])?.stdout,
                    "{key}"
                );
            }
        }
    }
    Ok(())
}

#[test]
fn unborn_staging_and_previous_branch_consumers_match_git() -> Result {
    for hash in ["sha1", "sha256"] {
        for refs in ["files", "reftable"] {
            let left = init(hash, refs)?;
            let right = init(hash, refs)?;
            let (left, right) = (left.path(), right.path());
            pair(left, right, &["checkout", "-b", "initial"])?;
            pair(left, right, &["branch", "--show-current"])?;
            for root in [left, right] {
                fs::write(root.join(".gitignore"), b"*.ignore\n")?;
                fs::write(root.join("sample.ignore"), b"ignored\n")?;
                same(root, &["ls-files", "-o", "--exclude-standard"])?;
                fs::write(root.join("tracked"), b"first version\n")?;
                git(root, &["add", "tracked"])?;
                fs::write(root.join("tracked"), b"committed version\n")?;
            }
            assert_eq!(
                rgit(right, &["add", "sample.ignore"])?.status.code(),
                Some(1)
            );
            assert_eq!(
                rgit(right, &["add", "-u", "sample.ignore"])?.status.code(),
                Some(128)
            );
            pair(left, right, &["commit", "-qam", "unborn commit"])?;
            equal_state(left, right)?;
            for root in [left, right] {
                git(root, &["branch", "before"])?;
                fs::write(root.join("tracked"), b"next\n")?;
                git(root, &["commit", "-qam", "next"])?;
            }
            pair(left, right, &["checkout", "before"])?;
            pair(left, right, &["rev-parse", "--verify", "@{-1}"])?;
            same(right, &["rev-parse", "--verify", "-"])?;
            git(left, &["merge", "--ff-only", "-"])?;
            run(right, &["merge", "--ff-only", "-"])?;
            equal_state(left, right)?;
            git(left, &["branch", "-m", "@{-1}", "renamed"])?;
            run(right, &["branch", "-m", "-", "renamed"])?;
            equal_state(left, right)?;
            git(left, &["checkout", "renamed"])?;
            run(right, &["checkout", "renamed"])?;
            git(left, &["branch", "-d", "@{-1}"])?;
            run(right, &["branch", "-d", "-"])?;
            equal_state(left, right)?;
        }
    }
    Ok(())
}

#[test]
fn conflict_side_checkout_keeps_every_index_stage() -> Result {
    for hash in ["sha1", "sha256"] {
        for refs in ["files", "reftable"] {
            let root = init(hash, refs)?;
            let root = root.path();
            seed(root)?;
            git(root, &["checkout", "-q", "topic"])?;
            fs::write(root.join("mapped"), b"conflicting content\n")?;
            git(root, &["commit", "-qam", "topic edit"])?;
            git(root, &["checkout", "-q", "main"])?;
            let merge = git_command(root).args(["merge", "topic"]).output()?;
            assert_eq!(merge.status.code(), Some(1));
            let stages = git(root, &["ls-files", "-u"])?.stdout;
            assert!(!stages.is_empty());
            for (side, object) in [("--ours", ":2:mapped"), ("--theirs", ":3:mapped")] {
                run(root, &["checkout", side, "--", "mapped"])?;
                assert_eq!(
                    fs::read(root.join("mapped"))?,
                    git(root, &["show", object])?.stdout
                );
                assert_eq!(git(root, &["ls-files", "-u"])?.stdout, stages);
            }
            same(root, &["ls-files", "-u"])?;
            run(root, &["checkout", "HEAD", "--", "mapped"])?;
            assert!(git(root, &["ls-files", "-u"])?.stdout.is_empty());
        }
    }
    Ok(())
}

#[cfg(target_os = "macos")]
#[test]
fn native_apfs_live_and_final_unmap_ergonomics() -> Result {
    let helper =
        Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/lifecycle_support/apfs_write_gate.py");
    for hash in ["sha1", "sha256"] {
        for refs in ["files", "reftable"] {
            for phase in ["live", "final-unmap"] {
                let root = init(hash, refs)?;
                let root = root.path();
                seed(root)?;
                let mut command = Command::new("python3");
                command.arg(&helper).arg(root).arg(phase);
                for args in [
                    &["checkout", "topic"][..],
                    &["add", "-u", "mapped"],
                    &["commit", "-qam", "mapped edit"],
                    &["branch", "--unset-upstream"],
                    &["branch", "-u", "topic"],
                    &["checkout", "topic"],
                ] {
                    command
                        .arg("::command::")
                        .arg(env!("CARGO_BIN_EXE_rgit"))
                        .arg("-C")
                        .arg(root)
                        .args(args);
                }
                let output = command.output()?;
                assert!(output.status.success(), "{output:?}");
                let log = std::str::from_utf8(&output.stdout)?;
                if log.contains("STATUS SKIP") && std::env::var_os("CI").is_none() {
                    eprintln!("{log}");
                    continue;
                }
                assert!(log.contains("STATUS PASS APFS"), "{log}");
                let codes = log
                    .lines()
                    .filter_map(|line| line.strip_prefix("RESULT "))
                    .filter_map(|line| line.split_once(' ').map(|(code, _)| code))
                    .collect::<Vec<_>>();
                assert_eq!(codes, ["128", "0", "0", "0", "0", "0"], "{log}");
                let previous = git(root, &["show", "main:mapped"])?.stdout;
                assert_eq!(
                    previous,
                    b"new content\n"
                        .iter()
                        .map(|byte| byte ^ 1)
                        .collect::<Vec<_>>()
                );
                assert!(git(root, &["status", "--porcelain"])?.stdout.is_empty());
                git(root, &["fsck", "--strict"])?;
            }
        }
    }
    Ok(())
}

#[cfg(not(target_os = "macos"))]
#[test]
fn native_apfs_live_and_final_unmap_ergonomics() {
    eprintln!("SKIP native APFS checkout and tracked staging require macOS");
}

#[test]
fn checkout_file_directory_transitions_keep_untracked_content() -> Result {
    for hash in ["sha1", "sha256"] {
        for refs in ["files", "reftable"] {
            let root = init(hash, refs)?;
            let root = root.path();
            fs::write(root.join("shape"), b"file\n")?;
            git(root, &["add", "."])?;
            git(root, &["commit", "-qm", "file"])?;
            git(root, &["branch", "as-file"])?;
            fs::remove_file(root.join("shape"))?;
            fs::create_dir(root.join("shape"))?;
            fs::write(root.join("shape/one"), b"first\n")?;
            fs::write(root.join("shape/two"), b"second\n")?;
            git(root, &["add", "-A"])?;
            git(root, &["commit", "-qm", "directory"])?;
            fs::write(root.join("shape/untracked"), b"untracked\n")?;
            for args in [&["checkout", "as-file"][..], &["checkout", "-f", "as-file"]] {
                assert_eq!(rgit(root, args)?.status.code(), Some(128));
                assert_eq!(fs::read(root.join("shape/untracked"))?, b"untracked\n");
            }
            fs::remove_file(root.join("shape/untracked"))?;
            run(root, &["checkout", "as-file"])?;
            assert_eq!(fs::read(root.join("shape"))?, b"file\n");
            run(root, &["checkout", "-"])?;
            assert_eq!(fs::read(root.join("shape/one"))?, b"first\n");
            assert_eq!(fs::read(root.join("shape/two"))?, b"second\n");
            assert!(git(root, &["status", "--porcelain"])?.stdout.is_empty());
        }
    }
    Ok(())
}

#[test]
fn checkout_restores_missing_tracked_paths_when_the_destination_changed() -> Result {
    for hash in ["sha1", "sha256"] {
        for refs in ["files", "reftable"] {
            for args in [
                &["checkout", "main"][..],
                &["checkout", "-b", "created", "main"],
                &["checkout", "-B", "reset", "main"],
            ] {
                let left = init(hash, refs)?;
                let right = init(hash, refs)?;
                let (left, right) = (left.path(), right.path());
                for root in [left, right] {
                    seed(root)?;
                    git(root, &["checkout", "-q", "--detach", "topic"])?;
                    fs::remove_file(root.join("mapped"))?;
                }
                git(left, args)?;
                run(right, args)?;
                equal_state(left, right)?;
                assert_eq!(fs::read(right.join("mapped"))?, b"new content\n");
            }
        }
    }
    Ok(())
}

#[test]
fn repeated_detached_checkout_keeps_the_previous_checkout_alias() -> Result {
    for hash in ["sha1", "sha256"] {
        for refs in ["files", "reftable"] {
            let left = init(hash, refs)?;
            let right = init(hash, refs)?;
            let (left, right) = (left.path(), right.path());
            for root in [left, right] {
                seed(root)?;
            }
            git(left, &["checkout", "-q", "--detach", "topic"])?;
            run(right, &["checkout", "--detach", "topic"])?;
            for root in [left, right] {
                fs::write(root.join("mapped"), b"dirty detached bytes\n")?;
            }
            git(left, &["checkout", "-q", "--detach", "HEAD"])?;
            run(right, &["checkout", "--detach", "HEAD"])?;
            assert_eq!(fs::read(right.join("mapped"))?, b"dirty detached bytes\n");
            assert_eq!(
                run(right, &["rev-parse", "@{-1}"])?.stdout,
                git(left, &["rev-parse", "@{-1}"])?.stdout
            );

            git(left, &["checkout", "-q", "-f", "--detach", "HEAD"])?;
            run(right, &["checkout", "-f", "--detach", "HEAD"])?;
            assert_eq!(fs::read(right.join("mapped"))?, b"old content\n");
            assert_eq!(
                run(right, &["rev-parse", "@{-1}"])?.stdout,
                git(left, &["rev-parse", "@{-1}"])?.stdout
            );
            assert_eq!(
                git(right, &["reflog", "--format=%gs", "HEAD"])?.stdout,
                git(left, &["reflog", "--format=%gs", "HEAD"])?.stdout
            );
        }
    }
    Ok(())
}

#[cfg(debug_assertions)]
#[test]
fn checkout_revalidates_a_leaf_immediately_before_publication() -> Result {
    for hash in ["sha1", "sha256"] {
        for refs in ["files", "reftable"] {
            let root = init(hash, refs)?;
            let root = root.path();
            seed(root)?;
            let mut command = Command::new(env!("CARGO_BIN_EXE_rgit"));
            command.arg("-C").arg(root).args(["checkout", "topic"]);
            let paused =
                lifecycle_support::crash::Paused::spawn(&mut command, "checkout.before-leaf")?;
            fs::write(root.join("mapped"), b"raced bytes\n")?;
            let output = paused.release()?;
            assert_eq!(output.status.code(), Some(128), "{output:?}");
            assert!(
                String::from_utf8_lossy(&output.stderr).contains("local changes or an obstruction"),
                "{output:?}"
            );
            assert_eq!(fs::read(root.join("mapped"))?, b"raced bytes\n");
            assert_eq!(
                git(root, &["symbolic-ref", "HEAD"])?.stdout,
                b"refs/heads/main\n"
            );
            git(root, &["fsck", "--strict"])?;
        }
    }
    Ok(())
}

fn crash_ergonomic(root: &Path, args: &[&str], point: &str) -> Result {
    let mut command = Command::new(env!("CARGO_BIN_EXE_rgit"));
    let output = command
        .arg("-C")
        .arg(root)
        .args(args)
        .env("RGIT_FAILPOINT", point)
        .output()?;
    assert!(
        !output.status.success() && output.status.code() != Some(128),
        "{point}: {output:?}"
    );
    Ok(())
}

fn clear_fixture_locks(root: &Path) -> Result {
    let mut dirs = vec![root.join(".git")];
    while let Some(dir) = dirs.pop() {
        for entry in fs::read_dir(dir)? {
            let entry = entry?;
            if entry.file_type()?.is_dir() {
                dirs.push(entry.path());
            } else if entry.file_name().to_string_lossy().ends_with(".lock")
                && entry.file_name() != "foreign.lock"
            {
                fs::remove_file(entry.path())?;
            }
        }
    }
    Ok(())
}

#[cfg(debug_assertions)]
#[test]
fn checkout_retry_preserves_an_edit_after_journal_publication() -> Result {
    for hash in ["sha1", "sha256"] {
        for refs in ["files", "reftable"] {
            let fixture = init(hash, refs)?;
            let root = fixture.path();
            seed(root)?;
            let args = ["checkout", "-b", "recovered", "topic"];
            crash_ergonomic(root, &args, "checkout.journal-published")?;
            clear_fixture_locks(root)?;
            let index = git(root, &["ls-files", "-sz"])?.stdout;
            fs::write(root.join("mapped"), b"other writer")?;
            let retry = Command::new(env!("CARGO_BIN_EXE_rgit"))
                .arg("-C")
                .arg(root)
                .args(args)
                .output()?;
            assert_eq!(retry.status.code(), Some(128), "{retry:?}");
            assert_eq!(fs::read(root.join("mapped"))?, b"other writer");
            assert_eq!(git(root, &["ls-files", "-sz"])?.stdout, index);
        }
    }
    Ok(())
}

#[test]
fn ergonomic_write_journals_recover_in_all_layouts() -> Result {
    for hash in ["sha1", "sha256"] {
        for refs in ["files", "reftable"] {
            for point in [
                "switch.before-worktree",
                "checkout.journal-published",
                "checkout.after-leaf",
                "switch.after-worktree",
                "switch.after-index",
            ] {
                let root = init(hash, refs)?;
                let root = root.path();
                seed(root)?;
                fs::write(root.join(".git/foreign.lock"), b"owned elsewhere")?;
                crash_ergonomic(root, &["checkout", "-b", "recovered", "topic"], point)?;
                clear_fixture_locks(root)?;
                run(root, &["checkout", "-b", "recovered", "topic"])?;
                assert_eq!(
                    git(root, &["symbolic-ref", "HEAD"])?.stdout,
                    b"refs/heads/recovered\n"
                );
                assert!(git(root, &["status", "--porcelain"])?.stdout.is_empty());
                assert_eq!(
                    fs::read(root.join(".git/foreign.lock"))?,
                    b"owned elsewhere"
                );
                assert_eq!(
                    git(root, &["rev-parse", "@{-1}"])?.stdout,
                    git(root, &["rev-parse", "main"])?.stdout
                );
                git(root, &["fsck", "--strict"])?;
            }

            for point in [
                "checkout.paths-before-worktree",
                "checkout.paths-after-worktree",
            ] {
                let root = init(hash, refs)?;
                let root = root.path();
                seed(root)?;
                fs::write(root.join("mapped"), b"dirty path checkout\n")?;
                crash_ergonomic(root, &["checkout", "HEAD", "--", "mapped"], point)?;
                clear_fixture_locks(root)?;
                run(root, &["checkout", "HEAD", "--", "mapped"])?;
                assert_eq!(
                    fs::read(root.join("mapped"))?,
                    git(root, &["show", "HEAD:mapped"])?.stdout
                );
                assert!(git(root, &["status", "--porcelain"])?.stdout.is_empty());
                git(root, &["fsck", "--strict"])?;
            }

            for point in ["commit-all.before-ref", "commit-all.after-ref"] {
                let root = init(hash, refs)?;
                let root = root.path();
                seed(root)?;
                fs::write(root.join("mapped"), b"automatic stage\n")?;
                fs::remove_file(root.join("gone"))?;
                let old = git(root, &["rev-parse", "HEAD"])?.stdout;
                let index = git(root, &["ls-files", "-sz"])?.stdout;
                crash_ergonomic(root, &["commit", "-qam", "recovered"], point)?;
                let crash_tip = git(root, &["rev-parse", "HEAD"])?.stdout;
                assert_eq!(crash_tip == old, point == "commit-all.before-ref");
                if crash_tip == old {
                    assert_eq!(git(root, &["ls-files", "-sz"])?.stdout, index);
                }
                clear_fixture_locks(root)?;
                run(root, &["commit", "-qam", "recovered"])?;
                assert_eq!(git(root, &["rev-parse", "HEAD^"])?.stdout, old);
                assert_eq!(
                    git(root, &["show", "HEAD:mapped"])?.stdout,
                    b"automatic stage\n"
                );
                assert!(git(root, &["status", "--porcelain"])?.stdout.is_empty());
                git(root, &["fsck", "--strict"])?;
            }

            let root = init(hash, refs)?;
            let root = root.path();
            seed(root)?;
            let config = fs::read(root.join(".git/config"))?;
            crash_ergonomic(
                root,
                &["branch", "--unset-upstream"],
                "config.before-publish",
            )?;
            assert_eq!(fs::read(root.join(".git/config"))?, config);
            clear_fixture_locks(root)?;
            run(root, &["branch", "--unset-upstream"])?;
            fs::write(root.join("mapped"), b"stage after crash\n")?;
            let index = git(root, &["ls-files", "-sz"])?.stdout;
            crash_ergonomic(root, &["add", "-u"], "add.index-locked")?;
            assert_eq!(git(root, &["ls-files", "-sz"])?.stdout, index);
            clear_fixture_locks(root)?;
            run(root, &["add", "-u"])?;
            assert_eq!(
                git(root, &["show", ":mapped"])?.stdout,
                b"stage after crash\n"
            );
        }
    }
    Ok(())
}
