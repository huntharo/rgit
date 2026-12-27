//! Black-box comparisons on file/directory replacements and conflicts.
use crate::support::{Result, git, git_command, rgit, same};
use std::{fs, path::Path};

fn init(root: &Path, hash: &str) -> Result {
    git(root, &["init", "-qb", "main", "--object-format", hash])?;
    git(root, &["config", "core.autocrlf", "false"])?;
    Ok(())
}

#[test]
fn status_hides_only_the_collapsed_tracked_name() -> Result {
    for hash in ["sha1", "sha256"] {
        let dir = tempfile::tempdir()?;
        let root = dir.path();
        init(root, hash)?;
        fs::create_dir(root.join("nested"))?;
        let replaced = ["empty", "ignored", "matched", "nested/leaf", "sub_or_file"];
        for path in replaced.into_iter().chain(["nested/leaf-other", "changed"]) {
            fs::write(root.join(path), "base\n")?;
        }
        fs::write(root.join(".gitignore"), "*.hidden\nmatched/\n")?;
        git(root, &["add", "."])?;
        git(root, &["commit", "-qm", "base"])?;
        for path in replaced {
            fs::remove_file(root.join(path))?;
            fs::create_dir(root.join(path))?;
        }
        fs::create_dir(root.join("sub_or_file/sub"))?;
        for path in [
            "changed",
            "ignored/x.hidden",
            "matched/file",
            "nested/leaf/child",
            "nested/sibling",
            "sub_or_file/inner.txt",
            "sub_or_file/x.hidden",
            "sub_or_file/sub/file",
        ] {
            fs::write(root.join(path), "content\n")?;
        }
        for cache in ["false", "true"] {
            git(root, &["config", "core.untrackedCache", cache])?;
            for options in [
                &["--porcelain"][..],
                &["--porcelain", "-z"],
                &["--porcelain=v2", "-unormal"],
                &["--porcelain=v2", "-z", "-uall"],
                &["--porcelain", "-uno"],
                &["--porcelain", "--ignored"],
                &["--porcelain", "--ignored=matching"],
                &["--porcelain", "-z", "--ignored", "-uall"],
                &["--porcelain", "--", "nested"],
                &["--porcelain", "--", "sub_or_file/inner.txt"],
            ] {
                same(root, &[&["status"], options].concat())?;
            }
        }
    }
    Ok(())
}

fn diverge(root: &Path, hash: &str) -> Result {
    init(root, hash)?;
    git(root, &["config", "user.name", "Test"])?;
    git(root, &["config", "user.email", "test@example.invalid"])?;
    for path in ["c.txt", "ordinary", "deleted-here", "deleted-there"] {
        fs::write(root.join(path), "base\n")?;
    }
    git(root, &["add", "."])?;
    git(root, &["commit", "-qm", "base"])?;
    git(root, &["checkout", "-qb", "incoming"])?;
    fs::write(root.join("c.txt"), "incoming\n")?;
    fs::write(root.join("deleted-here"), "incoming\n")?;
    fs::remove_file(root.join("deleted-there"))?;
    git(root, &["commit", "-qam", "incoming"])?;
    git(root, &["checkout", "-q", "main"])?;
    fs::write(root.join("c.txt"), "local\n")?;
    fs::write(root.join("deleted-there"), "local\n")?;
    fs::remove_file(root.join("deleted-here"))?;
    git(root, &["commit", "-qam", "local"])?;
    Ok(())
}

#[test]
fn replay_conflicts_preserve_markers_and_all_index_stages() -> Result {
    for hash in ["sha1", "sha256"] {
        let temp = tempfile::tempdir()?;
        let root = temp.path();
        diverge(root, hash)?;
        for op in ["cherry-pick", "revert", "rebase"] {
            let args = [op, "incoming"];
            let expected = git_command(root).args(args).output()?;
            assert_eq!(expected.status.code(), Some(1), "{expected:?}");
            let marker = fs::read(root.join("c.txt"))?;
            let stages = git(root, &["ls-files", "-u", "-z"])?.stdout;
            git(root, &[op, "--abort"])?;
            let actual = rgit(root, &args)?;
            assert_eq!(
                actual.status.code(),
                expected.status.code(),
                "{op} {actual:?}"
            );
            assert_eq!(fs::read(root.join("c.txt"))?, marker, "{hash} {op}");
            assert_eq!(
                git(root, &["ls-files", "-u", "-z"])?.stdout,
                stages,
                "{hash} {op}"
            );
            let abort = rgit(root, &[op, "--abort"])?;
            assert!(abort.status.success(), "{abort:?}");
            assert!(git(root, &["status", "--porcelain"])?.stdout.is_empty());
        }
    }
    Ok(())
}
fn files(root: &Path) -> Result<Vec<Option<Vec<u8>>>> {
    ["c.txt", "ordinary", "deleted-here", "deleted-there"]
        .map(|path| {
            let path = root.join(path);
            Ok(path.try_exists()?.then(|| fs::read(path)).transpose()?)
        })
        .into_iter()
        .collect()
}

#[test]
fn restore_selects_a_worktree_side_without_resolving_the_index() -> Result {
    for hash in ["sha1", "sha256"] {
        let temp = tempfile::tempdir()?;
        let root = temp.path();
        diverge(root, hash)?;
        for op in ["merge", "cherry-pick", "rebase"] {
            let stopped = git_command(root).args([op, "incoming"]).output()?;
            assert_eq!(stopped.status.code(), Some(1), "{op} {stopped:?}");
            let stages = git(root, &["ls-files", "-s", "-z"])?.stdout;
            for flags in [
                &["--ours"][..],
                &["--worktree", "--theirs"],
                &["-3", "-2"],
                &["--ours", "--theirs"],
            ] {
                let args = [&["restore"][..], flags, &["--", "."]].concat();
                let dirty = || -> Result {
                    for path in ["c.txt", "ordinary", "deleted-here", "deleted-there"] {
                        fs::write(root.join(path), "dirty\n")?;
                    }
                    Ok(())
                };
                dirty()?;
                let expected = git(root, &args)?;
                let projected = files(root)?;
                dirty()?;
                let actual = rgit(root, &args)?;
                assert_eq!(
                    actual.status.code(),
                    expected.status.code(),
                    "{op} {args:?} {actual:?}"
                );
                assert_eq!(actual.stdout, expected.stdout);
                assert_eq!(actual.stderr, expected.stderr);
                assert_eq!(files(root)?, projected, "{hash} {op} {args:?}");
                assert_eq!(git(root, &["ls-files", "-s", "-z"])?.stdout, stages);
            }
            git(root, &[op, "--abort"])?;
        }
    }
    Ok(())
}

#[test]
fn restore_stage_option_errors_and_ordinary_paths_match_git() -> Result {
    for hash in ["sha1", "sha256"] {
        let temp = tempfile::tempdir()?;
        let root = temp.path();
        diverge(root, hash)?;
        fs::write(root.join("ordinary"), "dirty\n")?;
        let before = fs::read(root.join(".git/index"))?;
        for args in [
            &["restore", "--ours", "--staged", "ordinary"][..],
            &["restore", "--theirs", "-SW", "ordinary"],
            &["restore", "--ours", "--source=HEAD", "ordinary"],
            &["restore", "--theirs", "absent"],
            &["restore", "--ours"],
            &["restore", "--unknown", "ordinary"],
        ] {
            let expected = git_command(root).args(args).output()?;
            let actual = rgit(root, args)?;
            assert!(!expected.status.success());
            assert_eq!(
                actual.status.code(),
                expected.status.code(),
                "{args:?} {actual:?}"
            );
            if expected.status.code() != Some(129) {
                assert_eq!(actual.stderr, expected.stderr, "{args:?}");
            }
            assert_eq!(fs::read(root.join(".git/index"))?, before);
            assert_eq!(fs::read(root.join("ordinary"))?, b"dirty\n");
        }
        let args = ["restore", "--theirs", "ordinary"];
        git(root, &args)?;
        let expected = fs::read(root.join("ordinary"))?;
        fs::write(root.join("ordinary"), "edit\n")?;
        let actual = rgit(root, &args)?;
        assert!(actual.status.success(), "{actual:?}");
        assert_eq!(fs::read(root.join("ordinary"))?, expected);
    }
    Ok(())
}
