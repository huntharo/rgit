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
                assert_eq!(codes, ["1", "0", "0", "0", "0", "0"], "{log}");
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
                let expected = if args.contains(&"-f") { 128 } else { 1 };
                assert_eq!(rgit(root, args)?.status.code(), Some(expected));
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

/// Real processes isolate peak RSS and exercise the on-disk recovery protocol.
/// Run explicitly because this writes several GiB across the two implementations.
#[cfg(unix)]
#[test]
#[ignore = "large checkout, recovery and merge RSS gate"]
fn streaming_checkout_and_merge_above_512_mib() -> Result {
    let dir = init("sha256", "files")?;
    let root = dir.path();
    let measured = |args: &[&str], expected: i32, interrupt: bool| -> Result {
        let output = Command::new("python3")
            .current_dir(root)
            .args([
                "-c",
                r#"
import os, resource, signal, subprocess, sys
if sys.argv[1] == "interrupt":
    os.environ["RGIT_FAILPOINT"] = "checkout.after-leaf"
result = subprocess.run(sys.argv[2:])
rss = resource.getrusage(resource.RUSAGE_CHILDREN).ru_maxrss
print(rss if sys.platform == 'darwin' else rss * 1024)
if sys.argv[1] == "interrupt":
    assert result.returncode == -signal.SIGABRT, result
else:
    sys.exit(result.returncode)
"#,
            ])
            .arg(if interrupt { "interrupt" } else { "normal" })
            .arg(env!("CARGO_BIN_EXE_rgit"))
            .args(args)
            .output()?;
        assert_eq!(output.status.code(), Some(expected), "{args:?} {output:?}");
        let rss: u64 = std::str::from_utf8(&output.stdout)?
            .lines()
            .next_back()
            .ok_or("missing RSS")?
            .parse()?;
        eprintln!("{args:?} interrupt={interrupt} exit={expected} peak RSS {rss} bytes");
        assert!(rss > 0 && rss < 384 * 1024 * 1024, "{args:?}: {rss}");
        Ok(())
    };
    fs::write(root.join("conflict"), b"base\n")?;
    git(root, &["add", "."])?;
    git(root, &["commit", "-qm", "base"])?;
    git(root, &["switch", "-qc", "bulk"])?;
    let mut bytes = vec![0u8; 8 * 1024 * 1024];
    for i in 0..65 {
        bytes[0] = i;
        fs::write(root.join(format!("file-{i:02}")), &bytes)?;
    }
    fs::write(root.join("conflict"), b"theirs\n")?;
    git(root, &["add", "."])?;
    git(root, &["commit", "-qm", "bulk"])?;
    let index = || git(root, &["ls-files", "--stage", "-z"]).map(|out| out.stdout);
    let bulk = index()?;
    git(root, &["switch", "-q", "main"])?;
    measured(&["switch", "bulk"], 0, false)?;
    assert_eq!(index()?, bulk);
    let args = ["checkout", "main"];
    #[cfg(debug_assertions)]
    {
        measured(&args, 0, true)?;
        assert_eq!(index()?, bulk);
        clear_fixture_locks(root)?;
        fs::write(root.join(".git/index.lock"), b"foreign")?;
        measured(&args, 128, false)?;
        assert_eq!(fs::read(root.join(".git/index.lock"))?, b"foreign");
        fs::remove_file(root.join(".git/index.lock"))?;
    }
    measured(&args, 0, false)?;
    assert!(!root.join(".git/checkout-projection.rgit").exists());
    assert_eq!(git(root, &["branch", "--show-current"])?.stdout, b"main\n");
    assert!(git(root, &["status", "--porcelain"])?.stdout.is_empty());
    fs::write(root.join("conflict"), b"ours\n")?;
    git(root, &["commit", "-qam", "ours"])?;
    git(root, &["-c", "pack.threads=2", "repack", "-adq"])?;
    let merge = ["merge", "bulk"];
    let reference = git_command(root).args(merge).output()?;
    assert_eq!(reference.status.code(), Some(1));
    let stages = index()?;
    let markers = fs::read(root.join("conflict"))?;
    git(root, &["merge", "--abort"])?;
    measured(&merge, 1, false)?;
    assert_eq!(index()?, stages);
    assert_eq!(fs::read(root.join("conflict"))?, markers);
    for i in 0..65 {
        bytes[0] = i;
        assert!(fs::read(root.join(format!("file-{i:02}")))? == bytes);
    }
    git(root, &["fsck", "--strict"])?;
    Ok(())
}

#[cfg(target_os = "macos")]
#[test]
fn streaming_projection_preserves_apfs_mapped_edits() -> Result {
    let helper =
        Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/lifecycle_support/apfs_write_gate.py");
    for phase in ["live", "final-unmap"] {
        let dir = init("sha1", "files")?;
        let root = dir.path();
        seed(root)?;
        git(root, &["switch", "topic"])?;
        let index = fs::read(root.join(".git/index"))?;
        let head = git(root, &["rev-parse", "HEAD"])?.stdout;
        let mut command = Command::new("python3");
        command.arg(&helper).arg(root).arg(phase);
        for op in ["merge", "switch", "checkout"] {
            command
                .arg("::command::")
                .arg(env!("CARGO_BIN_EXE_rgit"))
                .arg("-C")
                .arg(root)
                .args([op, "main"]);
        }
        let output = command.output()?;
        let log = std::str::from_utf8(&output.stdout)?;
        assert!(
            output.status.success() && log.contains("STATUS PASS APFS"),
            "{output:?}"
        );
        let results: Vec<_> = log
            .lines()
            .filter_map(|l| l.strip_prefix("RESULT "))
            .collect();
        assert_eq!(results.len(), 3, "{log}");
        assert!(
            results
                .iter()
                .all(|r| r.starts_with("128 ") || r.starts_with("1 ")),
            "{log}"
        );
        assert_eq!(fs::read(root.join(".git/index"))?, index);
        assert_eq!(git(root, &["rev-parse", "HEAD"])?.stdout, head);
        assert_eq!(
            fs::read(root.join("mapped"))?,
            b"old content\n".iter().map(|b| b ^ 1).collect::<Vec<_>>()
        );
        eprintln!("APFS {phase} passed");
    }
    Ok(())
}

#[cfg(debug_assertions)]
#[test]
fn streamed_blob_is_authenticated_again_before_rename() -> Result {
    for hash in ["sha1", "sha256"] {
        let dir = init(hash, "files")?;
        let root = dir.path();
        seed(root)?;
        let loose = |revision: &str| -> Result<_> {
            let output = git(root, &["rev-parse", revision])?;
            let hex = std::str::from_utf8(&output.stdout)?.trim();
            Ok(root.join(".git/objects").join(&hex[..2]).join(&hex[2..]))
        };
        let target = loose("topic:mapped")?;
        let valid = fs::read(&target)?;
        let wrong = fs::read(loose("main:gone")?)?;
        let index = fs::read(root.join(".git/index"))?;
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_rgit"));
        cmd.current_dir(root).args(["checkout", "topic"]);
        let paused = lifecycle_support::crash::Paused::spawn(&mut cmd, "checkout.before-leaf")?;
        fs::remove_file(&target)?;
        fs::write(&target, wrong)?;
        let result = paused.release()?;
        assert_eq!(result.status.code(), Some(128), "{result:?}");
        assert_eq!(fs::read(root.join("mapped"))?, b"new content\n");
        assert_eq!(fs::read(root.join(".git/index"))?, index);
        assert!(!fs::read_dir(root)?.flatten().any(|e| {
            e.file_name()
                .to_string_lossy()
                .starts_with(".rgit-checkout-")
        }));
        fs::write(&target, valid)?;
        run(root, &["checkout", "topic"])?;
        assert_eq!(fs::read(root.join("mapped"))?, b"old content\n");
        git(root, &["fsck", "--strict"])?;
    }
    Ok(())
}

#[cfg(debug_assertions)]
#[test]
fn streamed_private_checkout_rejects_corrupt_spooled_images() -> Result {
    let dir = init("sha256", "files")?;
    let root = dir.path();
    fs::write(
        root.join(".gitattributes"),
        b"*.txt text eol=crlf filter=unset-driver\n",
    )?;
    let path = root.join("large.txt");
    let mut original = vec![b'a'; 5 * 1024 * 1024];
    original.extend_from_slice(b"\r\n");
    fs::write(&path, &original)?;
    git(root, &["add", "."])?;
    git(root, &["commit", "-qm", "base"])?;
    git(root, &["branch", "topic"])?;
    fs::write(&path, b"next\r\n")?;
    git(root, &["commit", "-qam", "next"])?;
    let before = fs::read(root.join(".git/index"))?;
    let args = ["checkout", "topic"];
    crash_ergonomic(root, &args, "checkout.journal-published")?;
    clear_fixture_locks(root)?;
    let journal = root.join(".git/checkout-projection.rgit");
    let mut bytes = fs::read(&journal)?;
    assert!(bytes.starts_with(b"rgit checkout v3\n"));
    assert!(bytes.len() > original.len());
    let end = bytes.len() - 1;
    bytes[end] ^= 1;
    fs::write(&journal, &bytes)?;
    let result = support::rgit_subprocess(root, &args)?;
    assert_eq!(result.status.code(), Some(128), "{result:?}");
    assert_eq!(fs::read(root.join(".git/index"))?, before);
    assert_eq!(fs::read(&path)?, b"next\r\n");
    bytes[end] ^= 1;
    fs::write(&journal, bytes)?;
    run(root, &args)?;
    assert!(fs::read(&path)? == original);
    assert!(!journal.exists());
    Ok(())
}
