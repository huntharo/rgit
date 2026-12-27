//! Cross-tool replay, worktree and object-name contracts.
use crate::support::{Result, git, git_command, rgit, same};
use std::{fs, io::Write, path::Path, process::Stdio};

/// Cross Git's first auto-abbreviation threshold without 16K filesystem entries.
fn packed_objects(root: &Path) -> Result {
    let mut import = git_command(root)
        .args(["fast-import", "--quiet"])
        .stdin(Stdio::piped())
        .spawn()?;
    let mut data = Vec::new();
    for n in 0..16384 {
        writeln!(data, "blob\ndata 5\n{n:05}")?;
    }
    import
        .stdin
        .take()
        .ok_or("fast-import input")?
        .write_all(&data)?;
    assert!(import.wait()?.success());
    Ok(())
}

#[test]
fn no_index_uses_the_effective_abbreviation_inside_and_outside() -> Result {
    for format in [None, Some("sha1"), Some("sha256")] {
        let dir = tempfile::tempdir()?;
        let root = dir.path();
        fs::write(root.join("a"), b"a\n")?;
        fs::write(root.join("b"), b"b\n")?;
        if let Some(hash) = format {
            git(root, &["init", "-q", "--object-format", hash])?;
            packed_objects(root)?;
        }
        same(root, &["diff", "--no-index", "a", "b"])?;
        for value in ["auto", "11", "no", "010", "80"] {
            let setting = format!("core.abbrev={value}");
            same(root, &["-c", &setting, "diff", "--no-index", "a", "b"])?;
            same(
                root,
                &["-c", &setting, "diff", "--no-index", "--raw", "a", "b"],
            )?;
        }
        let invalid = [
            "-c",
            "core.abbrev=3",
            "diff",
            "--no-index",
            "--abbrev=8",
            "a",
            "b",
        ];
        let expected = git_command(root).args(invalid).output()?;
        assert_eq!(expected.status.code(), Some(128));
        assert_eq!(rgit(root, &invalid)?.status.code(), expected.status.code());
        if format.is_some() {
            git(root, &["config", "core.abbrev", "13"])?;
            same(root, &["diff", "--no-index", "a", "b"])?;
            same(root, &["diff", "--no-index", "--abbrev=6", "a", "b"])?;
            same(root, &["diff", "--no-index", "--full-index", "a", "b"])?;
        }
    }
    Ok(())
}

fn commit(root: &Path, file: &str, value: &str) -> Result {
    fs::write(root.join(file), format!("{value}\n"))?;
    git(root, &["add", file])?;
    git(root, &["commit", "-qm", value])?;
    Ok(())
}

fn history(root: &Path, format: &str) -> Result {
    git(root, &["init", "-qb", "main", "--object-format", format])?;
    git(root, &["config", "user.name", "Test"])?;
    git(root, &["config", "user.email", "test@example.invalid"])?;
    git(root, &["config", "core.autocrlf", "false"])?;
    commit(root, "shared", "base")?;
    git(root, &["checkout", "-qb", "side"])?;
    commit(root, "shared", "side A")?;
    git(root, &["checkout", "-qb", "incoming", "main"])?;
    commit(root, "add", "incoming")?;
    git(root, &["checkout", "-q", "main"])?;
    commit(root, "shared", "side B")?;
    Ok(())
}

fn succeeds(root: &Path, args: &[&str]) -> Result {
    let out = rgit(root, args)?;
    assert!(out.status.success(), "{args:?}: {out:?}");
    Ok(())
}

#[test]
fn replay_markers_match_git_and_external_cleanup_releases_the_stop() -> Result {
    for hash in ["sha1", "sha256"] {
        let dir = tempfile::tempdir()?;
        let root = dir.path();
        history(root, hash)?;
        packed_objects(root)?;
        for args in [
            ["cherry-pick", "side"],
            ["revert", "side"],
            ["rebase", "side"],
        ] {
            for value in ["auto", "11", "no", "010"] {
                git(root, &["config", "core.abbrev", value])?;
                let expected = git_command(root).args(args).output()?;
                assert_eq!(expected.status.code(), Some(1), "{expected:?}");
                let marker = fs::read(root.join("shared"))?;
                git(root, &[args[0], "--abort"])?;
                let actual = rgit(root, &args)?;
                assert_eq!(actual.status.code(), Some(1), "{actual:?}");
                assert_eq!(
                    fs::read(root.join("shared"))?,
                    marker,
                    "{hash} {value} {args:?}"
                );
                assert!(root.join(".git/rgit-integration").is_file());
                assert!(!rgit(root, &["cherry-pick", "incoming"])?.status.success());
                if args[0] == "rebase" {
                    git(root, &["rebase", "--abort"])?;
                } else {
                    git(root, &["reset", "--hard", "main"])?;
                }
                succeeds(root, &["cherry-pick", "--no-commit", "incoming"])?;
                assert!(!root.join(".git/rgit-integration").exists());
                git(root, &["reset", "--hard"])?;
            }
        }
    }
    Ok(())
}

#[test]
fn git_abort_of_a_paused_rebase_releases_the_last_exec_step() -> Result {
    let dir = tempfile::tempdir()?;
    let root = dir.path();
    history(root, "sha1")?;
    let exe = dunce::canonicalize(env!("CARGO_BIN_EXE_rgit"))?
        .to_string_lossy()
        .replace('\\', "/");
    let probe = format!("'{exe}' rev-parse --verify refs/heads/missing");
    let stopped = rgit(root, &["rebase", "--exec", &probe, "incoming"])?;
    assert!(!stopped.status.success(), "{stopped:?}");
    assert!(root.join(".git/rebase-merge").is_dir(), "{stopped:?}");
    assert!(root.join(".git/rgit-integration").is_file());
    assert!(!rgit(root, &["cherry-pick", "incoming"])?.status.success());
    git(root, &["rebase", "--abort"])?;
    succeeds(root, &["cherry-pick", "incoming"])?;
    assert!(!root.join(".git/rgit-integration").exists());
    Ok(())
}

#[test]
fn no_commit_then_git_reset_or_checkout_allows_other_writers() -> Result {
    let dir = tempfile::tempdir()?;
    let root = dir.path();
    history(root, "sha1")?;
    let patch = git(root, &["format-patch", "-1", "--stdout", "incoming"])?.stdout;
    fs::write(root.join("mail.patch"), patch)?;
    for (i, next) in [
        &["apply", "--check", "mail.patch"][..],
        &["am", "mail.patch"],
        &["worktree", "add", "--detach", "linked", "HEAD"],
        &["bisect", "start", "HEAD", "HEAD^"],
        &["rebase", "incoming"],
        &["cherry-pick", "incoming"],
        &["revert", "--no-edit", "HEAD"],
    ]
    .into_iter()
    .enumerate()
    {
        git(root, &["checkout", "-qB", "trial", "main"])?;
        let before = git(root, &["rev-parse", "HEAD"])?.stdout;
        git(root, &["revert", "-n", "HEAD"])?;
        let expected = git(root, &["ls-files", "-s"])?.stdout;
        git(root, &["reset", "--hard"])?;
        succeeds(root, &["revert", "--no-commit", "HEAD"])?;
        assert_eq!(git(root, &["ls-files", "-s"])?.stdout, expected);
        assert_eq!(git(root, &["rev-parse", "HEAD"])?.stdout, before);
        assert_eq!(git(root, &["rev-parse", "REVERT_HEAD"])?.stdout, before);
        assert!(!root.join(".git/rgit-integration").exists());
        if i % 2 == 0 {
            git(root, &["reset", "--hard"])?;
        } else {
            git(root, &["checkout", "-qB", "trial", "main"])?;
            // checkout may carry the staged revert. Restore only that path.
            git(root, &["restore", "--staged", "--worktree", "--", "shared"])?;
        }
        assert!(!root.join(".git/REVERT_HEAD").exists());
        succeeds(root, next)?;
        if next[0] == "bisect" {
            git(root, &["bisect", "reset"])?;
        }
    }
    Ok(())
}

#[test]
fn sparse_projection_remains_editable_by_git_across_cycles() -> Result {
    let dir = tempfile::tempdir()?;
    let root = dir.path();
    history(root, "sha1")?;
    fs::create_dir(root.join("sub"))?;
    commit(root, "sub/tracked", "contents")?;
    git(root, &["sparse-checkout", "init", "--cone"])?;
    git(root, &["sparse-checkout", "disable"])?;
    git(
        root,
        &["config", "--worktree", "test.sparseCheckout", "unrelated"],
    )?;
    // Simulate a duplicate written by a previous version.
    git(
        root,
        &[
            "config",
            "--worktree",
            "--add",
            "core.sparseCheckout",
            "false",
        ],
    )?;
    for _ in 0..2 {
        succeeds(root, &["sparse-checkout", "init", "--cone"])?;
        assert!(!root.join("sub/tracked").exists());
        for key in ["core.sparseCheckout", "core.sparseCheckoutCone"] {
            assert_eq!(
                git(root, &["config", "--worktree", "--get-all", key])?.stdout,
                b"true\n"
            );
        }
        git(root, &["sparse-checkout", "disable"])?;
        assert_eq!(fs::read(root.join("sub/tracked"))?, b"contents\n");
        assert_eq!(
            git(root, &["config", "--worktree", "test.sparseCheckout"])?.stdout,
            b"unrelated\n"
        );
    }
    Ok(())
}

#[test]
fn external_reset_of_reftable_replay_requires_matching_recovery_copy() -> Result {
    let dir = tempfile::tempdir()?;
    let root = dir.path();
    history(root, "sha1")?;
    let migrate = git_command(root)
        .args(["refs", "migrate", "--ref-format=reftable"])
        .output()?;
    if !migrate.status.success()
        && std::env::var_os("CI").is_none()
        && String::from_utf8_lossy(&migrate.stderr).contains("not a git command")
    {
        eprintln!("SKIP reftable migration unavailable");
        return Ok(());
    }
    assert!(migrate.status.success(), "{migrate:?}");
    succeeds(root, &["revert", "--no-commit", "main"])?;
    assert!(!root.join(".git/rgit-integration").exists());
    assert!(!root.join(".git/REVERT_HEAD").exists());
    git(root, &["rev-parse", "--verify", "REVERT_HEAD"])?;
    git(root, &["reset", "--hard"])?;
    let original = String::from_utf8(git(root, &["rev-parse", "HEAD"])?.stdout)?;
    for action in [
        &["revert", "--quit"][..],
        &["commit", "-m", "manual revert"],
    ] {
        succeeds(root, &["revert", "-n", "HEAD"])?;
        succeeds(root, action)?;
        let marker = git_command(root)
            .args(["rev-parse", "--verify", "REVERT_HEAD"])
            .output()?;
        assert!(!marker.status.success(), "{action:?}: {marker:?}");
        assert!(!root.join(".git/rgit-integration").exists());
        git(root, &["reset", "--hard", original.trim()])?;
    }
    let conflict = rgit(root, &["cherry-pick", "side"])?;
    assert_eq!(conflict.status.code(), Some(1), "{conflict:?}");
    let name = root.join(".git/CHERRY_PICK_HEAD");
    let marker = fs::read(&name)?;
    git(root, &["reset", "--hard"])?;
    fs::write(&name, b"foreign\n")?;
    assert!(!rgit(root, &["cherry-pick", "incoming"])?.status.success());
    assert_eq!(fs::read(&name)?, b"foreign\n");
    fs::write(&name, marker)?;
    succeeds(root, &["cherry-pick", "incoming"])?;
    assert!(!name.exists());
    assert!(!root.join(".git/rgit-integration").exists());
    Ok(())
}

#[cfg(all(feature = "failpoints", debug_assertions))]
#[test]
fn interrupted_cone_init_recovers_one_editable_config() -> Result {
    use crate::lifecycle_support::proc::{DEADLINE, isolate, run_within};
    for cut in [
        "sparse-checkout.patterns",
        "sparse-checkout.config",
        "sparse-checkout.index",
    ] {
        let dir = tempfile::tempdir()?;
        let root = dir.path();
        history(root, "sha256")?;
        fs::create_dir(root.join("sub"))?;
        commit(root, "sub/tracked", "saved")?;
        git(root, &["sparse-checkout", "init", "--cone"])?;
        git(root, &["sparse-checkout", "disable"])?;
        git(
            root,
            &[
                "config",
                "--worktree",
                "--add",
                "core.sparseCheckout",
                "false",
            ],
        )?;
        git(
            root,
            &["config", "--worktree", "other.sparseCheckout", "keep"],
        )?;
        let mut cmd = std::process::Command::new(env!("CARGO_BIN_EXE_rgit"));
        isolate(&mut cmd, root);
        cmd.current_dir(root)
            .args(["sparse-checkout", "init", "--cone"])
            .env("RGIT_FAILPOINT", format!("{cut}:error"));
        let output = run_within(&mut cmd, DEADLINE)?;
        assert_eq!(output.status.code(), Some(128), "{cut} {output:?}");
        assert!(
            String::from_utf8_lossy(&output.stderr).contains(cut),
            "{output:?}"
        );
        let journal = root.join(".git/rgit-sparse-checkout");
        assert!(journal.exists());
        succeeds(root, &["sparse-checkout", "reapply"])?;
        assert!(!journal.exists());
        assert!(!root.join("sub/tracked").exists());
        assert_eq!(
            git(
                root,
                &["config", "--worktree", "--get-all", "core.sparseCheckout"]
            )?
            .stdout,
            b"true\n"
        );
        git(root, &["sparse-checkout", "disable"])?;
        assert_eq!(fs::read(root.join("sub/tracked"))?, b"saved\n");
        assert_eq!(
            git(root, &["config", "--worktree", "other.sparseCheckout"])?.stdout,
            b"keep\n"
        );
    }
    Ok(())
}

#[test]
fn completed_revert_accepts_staging_and_continue_without_a_journal() -> Result {
    for backend in ["files", "reftable"] {
        let dir = tempfile::tempdir()?;
        let root = dir.path();
        history(root, "sha256")?;
        if backend == "reftable" {
            git(root, &["refs", "migrate", "--ref-format=reftable"])?;
        }
        git(root, &["config", "rerere.enabled", "true"])?;
        git(root, &["config", "rerere.autoupdate", "true"])?;
        let original = String::from_utf8(git(root, &["rev-parse", "HEAD"])?.stdout)?;
        for finish in [&["revert", "--continue"][..], &["commit", "-m", "manual"]] {
            git(root, &["reset", "--hard", original.trim()])?;
            succeeds(root, &["revert", "-n", "HEAD"])?;
            assert!(!root.join(".git/rgit-integration").exists());
            for action in ["--abort", "--skip"] {
                assert!(!rgit(root, &["revert", action])?.status.success());
            }
            fs::write(root.join("extra"), "resolution\n")?;
            succeeds(root, &["add", "extra"])?;
            let tree = git(root, &["write-tree"])?.stdout;
            succeeds(root, finish)?;
            assert_eq!(git(root, &["rev-parse", "HEAD^{tree}"])?.stdout, tree);
            assert_eq!(
                git(root, &["rev-parse", "HEAD^"])?.stdout,
                original.as_bytes()
            );
            assert!(!root.join(".git/rgit-integration").exists());
            assert!(
                !git_command(root)
                    .args(["rev-parse", "--verify", "REVERT_HEAD"])
                    .output()?
                    .status
                    .success()
            );
        }
    }
    Ok(())
}

#[test]
fn foreign_loose_revert_copy_blocks_reftable_publication() -> Result {
    let dir = tempfile::tempdir()?;
    let root = dir.path();
    history(root, "sha1")?;
    git(root, &["refs", "migrate", "--ref-format=reftable"])?;
    let head = git(root, &["rev-parse", "HEAD"])?.stdout;
    let foreign = git(root, &["rev-parse", "HEAD^"])?.stdout;
    succeeds(root, &["revert", "-n", "HEAD"])?;
    let marker = root.join(".git/REVERT_HEAD");
    fs::write(&marker, &foreign)?;
    for args in [
        &["commit", "-m", "manual"][..],
        &["revert", "--continue"],
        &["add", "shared"],
    ] {
        assert!(!rgit(root, args)?.status.success(), "{args:?}");
        assert_eq!(git(root, &["rev-parse", "HEAD"])?.stdout, head);
        assert_eq!(fs::read(&marker)?, foreign);
        assert!(!root.join(".git/rgit-integration").exists());
    }
    fs::write(&marker, &head)?;
    succeeds(root, &["revert", "--continue"])?;
    assert!(!marker.exists());
    Ok(())
}

#[test]
fn external_revert_conflicts_are_not_completed_no_commit_reverts() -> Result {
    for backend in ["files", "reftable"] {
        let dir = tempfile::tempdir()?;
        let root = dir.path();
        history(root, "sha1")?;
        if backend == "reftable" {
            git(root, &["refs", "migrate", "--ref-format=reftable"])?;
        }
        let before = git(root, &["rev-parse", "HEAD"])?.stdout;
        let conflict = git_command(root)
            .args(["revert", "--no-edit", "side"])
            .output()?;
        assert_eq!(conflict.status.code(), Some(1));
        let msg = root.join(".git/MERGE_MSG");
        let original = fs::read_to_string(&msg)?;
        let (clean, _) = original
            .split_once("# Conflicts:")
            .ok_or("missing conflict list")?;
        for staged in [false, true] {
            if staged {
                fs::write(&msg, &original)?;
                fs::write(root.join("shared"), b"resolved\n")?;
                git(root, &["add", "shared"])?;
            } else {
                fs::write(&msg, clean)?;
            }
            let index = fs::read(root.join(".git/index"))?;
            for args in [["add", "shared"], ["revert", "--continue"]] {
                let result = rgit(root, &args)?;
                assert!(!result.status.success(), "{backend} {args:?} {staged}");
                assert_eq!(fs::read(root.join(".git/index"))?, index);
                assert_eq!(git(root, &["rev-parse", "HEAD"])?.stdout, before);
            }
        }
        git(root, &["revert", "--abort"])?;
    }
    Ok(())
}
