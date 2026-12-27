//! Independent Git oracles for worktree transitions, merge logs and patch selection.
use crate::support::{Result, git, git_command, rgit};
use std::{fs, path::Path};
use tempfile::TempDir;

fn init(hash: &str, refs: &str) -> Result<TempDir> {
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
    fs::write(root.join("a.txt"), b"base\n")?;
    fs::write(root.join(".gitignore"), b"*.ignored\n")?;
    git(root, &["add", "."])?;
    git(root, &["commit", "-qm", "base"])?;
    Ok(dir)
}

fn ok(root: &Path, args: &[&str]) -> Result {
    let out = rgit(root, args)?;
    assert!(out.status.success(), "{args:?}: {out:?}");
    Ok(())
}

fn dirside(root: &Path) -> Result {
    git(root, &["switch", "-qc", "dirside"])?;
    for parent in ["item/sub", "keep/untracked", "keep/ignored", "keep/prune"] {
        fs::create_dir_all(root.join(parent))?;
        fs::write(root.join(parent).join("file"), b"tracked\n")?;
    }
    fs::write(root.join("a.txt"), b"side\n")?;
    git(root, &["add", "."])?;
    git(root, &["commit", "-qm", "nested files"])?;
    fs::write(root.join("keep/untracked/extra"), b"untracked")?;
    fs::write(root.join("keep/ignored/file.ignored"), b"ignored")?;
    Ok(())
}

#[test]
fn removal_prunes_only_empty_ancestors() -> Result {
    for hash in ["sha1", "sha256"] {
        let dir = init(hash, "files")?;
        let root = dir.path();
        dirside(root)?;
        for args in [
            &["checkout", "main"][..],
            &["switch", "main"],
            &["reset", "--hard", "main"],
            &["rm", "-r", "item", "keep"],
        ] {
            git(root, &["switch", "-q", "dirside"])?;
            git(root, &["branch", "-f", "saved", "HEAD"])?;
            let view = || -> Result<_> {
                Ok((
                    [
                        "item",
                        "item/sub",
                        "keep/prune",
                        "keep/ignored/file",
                        "keep/untracked/file",
                    ]
                    .map(|name| root.join(name).exists()),
                    fs::read(root.join("keep/untracked/extra"))?,
                    fs::read(root.join("keep/ignored/file.ignored"))?,
                ))
            };
            git(root, args)?;
            let expected = view()?;
            git(root, &["switch", "-q", "-f", "-C", "dirside", "saved"])?;
            ok(root, args)?;
            assert_eq!(view()?, expected, "{hash} {args:?}");
            fs::write(root.join("item"), b"file instead")?;
            fs::remove_file(root.join("item"))?;
            git(root, &["switch", "-q", "-f", "-C", "dirside", "saved"])?;
        }
    }
    Ok(())
}

#[test]
fn overwrite_refusal_matches_git_without_publication() -> Result {
    for hash in ["sha1", "sha256"] {
        for refs in ["files", "reftable"] {
            let dir = init(hash, refs)?;
            let root = dir.path();
            dirside(root)?;
            git(root, &["switch", "-q", "main"])?;
            fs::create_dir_all(root.join("item/sub"))?;
            for (path, staged) in [("item/sub/file", false), ("a.txt", false), ("a.txt", true)] {
                fs::write(root.join(path), b"local\n")?;
                if staged {
                    git(root, &["add", path])?;
                }
                for cmd in ["checkout", "switch"] {
                    let args = [cmd, "-"];
                    let expected = git_command(root).args(args).output()?;
                    assert_eq!(expected.status.code(), Some(1), "{expected:?}");
                    let snapshot = || -> Result<_> {
                        Ok((
                            fs::read(root.join(".git/index"))?,
                            fs::read(root.join(path))?,
                            git(root, &["symbolic-ref", "HEAD"])?.stdout,
                            git(root, &["reflog", "--all"])?.stdout,
                        ))
                    };
                    let before = snapshot()?;
                    let out = rgit(root, &args)?;
                    assert_eq!(
                        out.status.code(),
                        expected.status.code(),
                        "{hash} {refs} {args:?} {out:?}"
                    );
                    assert_eq!(snapshot()?, before);
                    assert!(!root.join(".git/checkout-projection.rgit").exists());
                }
                if path != "a.txt" {
                    fs::remove_file(root.join(path))?;
                }
            }
            assert_eq!(rgit(root, &["switch", "missing"])?.status.code(), Some(128));
        }
    }
    Ok(())
}

#[cfg(all(unix, debug_assertions, feature = "failpoints"))]
#[test]
fn prune_rechecks_the_parent_binding_after_unlink() -> Result {
    use crate::lifecycle_support::crash::Paused;
    use std::{os::unix::fs::symlink, process::Command};

    for redirect in [false, true] {
        let dir = init("sha1", "files")?;
        let root = dir.path();
        git(root, &["switch", "-qc", "side"])?;
        fs::create_dir_all(root.join("parent/sub"))?;
        fs::write(root.join("parent/sub/file"), b"tracked")?;
        git(root, &["add", "."])?;
        git(root, &["commit", "-qm", "nested"])?;
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_rgit"));
        cmd.current_dir(root).args(["switch", "main"]);
        let paused = Paused::spawn(&mut cmd, "checkout.after-leaf")?;
        fs::rename(root.join("parent"), root.join("moved"))?;
        let outside = tempfile::tempdir()?;
        fs::create_dir(outside.path().join("sub"))?;
        if redirect {
            symlink(outside.path(), root.join("parent"))?;
        } else {
            fs::create_dir_all(root.join("parent/sub"))?;
        }
        let out = paused.release()?;
        assert_eq!(out.status.code(), Some(128), "{out:?}");
        assert!(root.join("moved/sub").is_dir());
        assert!(outside.path().join("sub").is_dir());
        assert!(root.join("parent/sub").is_dir());
        assert_eq!(git(root, &["branch", "--show-current"])?.stdout, b"side\n");
    }
    Ok(())
}

fn merge_fixture(root: &Path) -> Result {
    git(root, &["branch", "base"])?;
    for branch in ["feat", "extra"] {
        git(root, &["switch", "-qc", branch, "main"])?;
        fs::write(root.join(branch), b"feature\n")?;
        git(root, &["add", branch])?;
        git(root, &["commit", "-qm", branch])?;
    }
    git(root, &["switch", "-q", "main"])?;
    Ok(())
}

fn merge_logs(root: &Path) -> Result<[Vec<u8>; 2]> {
    let log = |name| git(root, &["reflog", "show", "-1", "--format=%gs", name]).map(|o| o.stdout);
    Ok([log("HEAD")?, log("main")?])
}

#[test]
fn merge_actions_match_git_in_both_logs() -> Result {
    for hash in ["sha1", "sha256"] {
        for refs in ["files", "reftable"] {
            let dir = init(hash, refs)?;
            let root = dir.path();
            merge_fixture(root)?;
            for args in [
                &["merge", "feat"][..],
                &["merge", "--no-ff", "-m", "m1", "feat"],
                &["merge", "-s", "ours", "-m", "m2", "feat"],
                &[
                    "merge",
                    "-s",
                    "recursive",
                    "--no-ff",
                    "-m",
                    "m3",
                    "refs/heads/feat",
                ],
                &["merge", "-s", "subtree", "-m", "subtree", "feat"],
                &["merge", "-s", "resolve", "--no-ff", "-m", "resolve", "feat"],
                &["merge", "-m", "octopus", "feat", "extra"],
                &["merge", "-s", "ours", "-m", "ours", "extra", "feat"],
            ] {
                git(root, args)?;
                let expected = merge_logs(root)?;
                git(root, &["reset", "--hard", "-q", "base"])?;
                ok(root, args)?;
                let actual = merge_logs(root)?;
                crate::support::same(root, &["reflog", "show", "-1", "HEAD"])?;
                for (log, reference) in actual.iter().zip(expected) {
                    assert_eq!(
                        String::from_utf8_lossy(log),
                        String::from_utf8_lossy(&reference),
                        "{hash} {refs} {args:?}"
                    );
                }
                git(root, &["reset", "--hard", "-q", "base"])?;
            }
            let args = [
                "merge",
                "--no-commit",
                "--no-ff",
                "-m",
                "custom title",
                "feat",
            ];
            git(root, &args)?;
            git(root, &["commit", "--no-edit"])?;
            let expected = merge_logs(root)?;
            git(root, &["reset", "--hard", "-q", "base"])?;
            ok(root, &args)?;
            ok(root, &["merge", "--continue"])?;
            assert_eq!(merge_logs(root)?, expected);
            git(root, &["fsck", "--strict"])?;
        }
    }
    Ok(())
}

#[cfg(all(feature = "failpoints", debug_assertions))]
#[test]
fn publishing_recovery_keeps_the_octopus_action_once() -> Result {
    for (hash, refs) in [("sha1", "files"), ("sha256", "reftable")] {
        let dir = init(hash, refs)?;
        let root = dir.path();
        merge_fixture(root)?;
        let args = ["merge", "-m", "custom", "feat", "extra"];
        git(root, &args)?;
        let expected = merge_logs(root)?;
        git(root, &["reset", "--hard", "-q", "base"])?;
        let out = std::process::Command::new(env!("CARGO_BIN_EXE_rgit"))
            .current_dir(root)
            .env("GIT_CONFIG_GLOBAL", root.join("no-global-config"))
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("RGIT_FAILPOINT", "integration.after-index:error")
            .args(args)
            .output()?;
        assert!(!out.status.success(), "{out:?}");
        assert_ne!(merge_logs(root)?, expected);
        ok(root, &["merge", "--continue"])?;
        assert_eq!(merge_logs(root)?, expected);
        git(root, &["fsck", "--strict"])?;
    }
    Ok(())
}

#[test]
fn resolve_records_the_strategy_when_blobs_need_merging() -> Result {
    let dir = init("sha1", "files")?;
    let root = dir.path();
    for (branch, body) in [
        ("base", "a\nb\nc\nd\ne\nf\ng\nh\n"),
        ("side", "A\nb\nc\nd\ne\nf\ng\nh\n"),
        ("other", "a\nb\nc\nd\ne\nf\ng\nH\n"),
    ] {
        if branch != "base" {
            git(root, &["switch", "-q", "-C", branch, "main"])?;
        }
        fs::write(root.join("a.txt"), body)?;
        git(root, &["commit", "-qam", branch])?;
    }
    let args = ["merge", "-s", "resolve", "-m", "merged", "side"];
    git(root, &args)?;
    let expected = git(root, &["reflog", "-1", "--format=%gs"])?.stdout;
    git(root, &["reset", "--hard", "-q", "HEAD^"])?;
    ok(root, &args)?;
    assert_eq!(
        git(root, &["reflog", "-1", "--format=%gs"])?.stdout,
        expected
    );
    Ok(())
}

#[test]
fn checkout_directory_is_scoped_to_one_invocation() -> Result {
    let dir = init("sha256", "reftable")?;
    let root = dir.path();
    dirside(root)?;
    ok(root, &["-C", "item", "switch", "main"])?;
    assert!(root.join("item").is_dir());
    assert!(!root.join("item/sub").exists());
    ok(root, &["switch", "dirside"])?;
    ok(root, &["switch", "main"])?;
    assert!(!root.join("item").exists());
    Ok(())
}
