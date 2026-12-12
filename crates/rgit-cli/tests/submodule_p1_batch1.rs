//! PWR-666. Independent fixtures built and inspected only through Git's public CLI.
use crate::support::{Result, git, git_command, rgit, same};
use std::{
    fs,
    path::{Path, PathBuf},
    process::Output,
};

const ALLOW: [&str; 2] = ["-c", "protocol.file.allow=always"];

fn commit(root: &Path, name: &str, contents: &str) -> Result {
    fs::write(root.join(name), contents)?;
    git(root, &["add", name])?;
    git(root, &["commit", "-m", contents.trim()])?;
    Ok(())
}

fn identity(root: &Path) -> Result {
    git(root, &["config", "user.name", "Test"])?;
    git(root, &["config", "user.email", "test@example.invalid"])?;
    Ok(())
}

fn setup(root: &Path, hash: &str) -> Result<PathBuf> {
    for name in ["child", "parent"] {
        git(root, &["init", "-b", "main", "--object-format", hash, name])?;
    }
    let child = root.join("child");
    let parent = root.join("parent");
    identity(&parent)?;
    commit(&child, "mapped", "first\n")?;
    git(
        &parent,
        &[&ALLOW[..], &["submodule", "add", "../child", "lib"]].concat(),
    )?;
    git(&parent, &["commit", "-m", "pin"])?;
    git(&parent, &["branch", "base"])?;
    Ok(parent)
}

fn advance(parent: &Path) -> Result {
    commit(
        &parent
            .parent()
            .ok_or("missing fixture parent")?
            .join("child"),
        "mapped",
        "second\n",
    )?;
    git(&parent.join("lib"), &["pull", "--ff-only"])?;
    git(parent, &["commit", "-am", "advance"])?;
    Ok(())
}

fn fixture(test: impl Fn(&Path) -> Result) -> Result {
    for hash in ["sha1", "sha256"] {
        let tmp = tempfile::tempdir()?;
        let root = dunce::canonicalize(tmp.path())?;
        let parent = setup(&root, hash)?;
        advance(&parent)?;
        test(&parent)?;
    }
    Ok(())
}

fn command(root: &Path, args: &[&str], reference: bool) -> Result<Output> {
    let args = [&ALLOW[..], args].concat();
    if reference {
        git(root, &args)
    } else {
        let out = rgit(root, &args)?;
        assert!(out.status.success(), "{args:?}: {out:?}");
        Ok(out)
    }
}

fn state(root: &Path) -> Result<Vec<Vec<u8>>> {
    let mut result = Vec::new();
    for args in [
        &["ls-files", "--stage"][..],
        &["rev-parse", "HEAD^{tree}"],
        &["status", "--porcelain"],
        &["-C", "lib", "rev-parse", "HEAD"],
        &["-C", "lib", "branch", "--show-current"],
    ] {
        result.push(git(root, args)?.stdout);
    }
    result.push(fs::read(root.join("lib/mapped"))?);
    Ok(result)
}

// Compare complete index records and both worktrees after independent runs.
fn transition(args: &[&str], prepare: impl Fn(&Path) -> Result) -> Result {
    for hash in ["sha1", "sha256"] {
        let run = |reference| -> Result<_> {
            let tmp = tempfile::tempdir()?;
            let root = dunce::canonicalize(tmp.path())?;
            let parent = setup(&root, hash)?;
            advance(&parent)?;
            prepare(&parent)?;
            command(&parent, args, reference)?;
            state(&parent)
        };
        let expected = run(true)?;
        assert_eq!(run(false)?, expected, "{hash} {args:?}");
    }
    Ok(())
}

// upstream=t1013
#[test]
fn read_tree_moves_index_leaving_module_alone() -> Result {
    transition(&["read-tree", "--reset", "-u", "base"], |_| Ok(()))?;
    transition(
        &["read-tree", "--recurse-submodules", "--reset", "-u", "base"],
        |_| Ok(()),
    )
}

// upstream=t2013
#[test]
fn checkout_detaches_module_at_pin() -> Result {
    transition(&["checkout", "--recurse-submodules", "base"], |_| Ok(()))?;
    transition(
        &["checkout", "--merge", "--recurse-submodules", "base"],
        |_| Ok(()),
    )
}

// upstream=t2405
#[test]
fn worktree_has_independent_unpopulated_gitlink() -> Result {
    fixture(|parent| {
        let mut rows = Vec::new();
        for (reference, name) in [(true, "oracle"), (false, "actual")] {
            let path = parent.parent().ok_or("missing fixture parent")?.join(name);
            command(
                parent,
                &[
                    "worktree",
                    "add",
                    "--detach",
                    path.to_str().ok_or("non-UTF-8 fixture path")?,
                    "base",
                ],
                reference,
            )?;
            assert!(path.join("lib").is_dir());
            assert!(!path.join("lib/.git").exists());
            rows.push(git(&path, &["ls-files", "--stage"])?.stdout);
        }
        assert_eq!(rows[0], rows[1]);
        Ok(())
    })
}

// upstream=t3007
#[test]
fn recursive_index_paths_and_stages() -> Result {
    fixture(|parent| {
        same(parent, &["ls-files", "--recurse-submodules"])?;
        same(
            parent,
            &[
                "ls-files",
                "--recurse-submodules",
                "--stage",
                "-z",
                "--",
                "lib/*",
            ],
        )?;
        git(parent, &["submodule", "deinit", "-f", "lib"])?;
        same(parent, &["ls-files", "--recurse-submodules"])
    })
}

// upstream=t3009
#[test]
fn untracked_nested_repo_is_a_single_directory() -> Result {
    fixture(|parent| {
        git(parent, &["init", "nested"])?;
        git(parent, &["init", "unborn"])?;
        fs::write(parent.join("unborn/file"), b"new")?;
        commit(&parent.join("nested"), "inside", "private\n")?;
        fs::write(parent.join("outside"), b"visible")?;
        same(parent, &["ls-files", "-o"])
    })
}

// upstream=t3040
#[test]
fn gitlink_tree_roundtrip_without_child_objects() -> Result {
    fixture(|parent| {
        let first = String::from_utf8(git(parent, &["rev-parse", "base:lib"])?.stdout)?;
        command(
            parent,
            &[
                "update-index",
                "--cacheinfo",
                &format!("160000,{},lib", first.trim()),
            ],
            false,
        )?;
        assert_eq!(
            git(parent, &["write-tree"])?.stdout,
            git(parent, &["rev-parse", "base^{tree}"])?.stdout
        );
        same(parent, &["diff", "--cached", "--raw", "--abbrev=12"])?;
        same(parent, &["write-tree"])?;
        same(parent, &["ls-tree", "-r", "HEAD"])
    })
}

// upstream=t3207
#[test]
fn recursive_branch_uses_recorded_commit() -> Result {
    fixture(|parent| {
        git(parent, &["config", "submodule.propagateBranches", "true"])?;
        for (reference, name) in [(true, "expected"), (false, "actual")] {
            command(
                parent,
                &["branch", "--recurse-submodules", name, "base"],
                reference,
            )?;
        }
        for root in [parent.to_owned(), parent.join("lib")] {
            assert_eq!(
                git(&root, &["rev-parse", "expected"])?.stdout,
                git(&root, &["rev-parse", "actual"])?.stdout
            );
        }
        Ok(())
    })
}

// upstream=t3426
#[test]
fn rebase_gitlink_over_unrelated_change() -> Result {
    transition(&["rebase", "side"], |p| {
        git(p, &["checkout", "-b", "side", "base"])?;
        commit(p, "title", "side\n")?;
        git(p, &["checkout", "main"])?;
        Ok(())
    })
}

fn at_base(parent: &Path) -> Result {
    git(parent, &["checkout", "--recurse-submodules", "base"])?;
    Ok(())
}

// upstream=t3512
#[test]
fn cherry_pick_updates_pin_only() -> Result {
    transition(&["cherry-pick", "main"], at_base)
}

// upstream=t3513
#[test]
fn revert_restores_pin_only() -> Result {
    transition(&["revert", "--no-edit", "HEAD"], |_| Ok(()))
}

// upstream=t4027
#[test]
fn short_dirty_gitlink() -> Result {
    fixture(|p| {
        fs::write(p.join("lib/mapped"), b"dirty\n")?;
        same(p, &["diff", "--submodule=short"])?;
        same(p, &["diff", "--ignore-submodules=dirty"])
    })
}

// upstream=t4041
#[test]
fn module_log_both_directions() -> Result {
    fixture(|p| {
        same(p, &["diff", "--submodule=log", "base", "main"])?;
        same(p, &["diff", "--submodule=log", "main", "base"])
    })
}

// upstream=t4060
#[test]
fn nested_patch_paths() -> Result {
    fixture(|p| same(p, &["diff", "--submodule=diff", "base", "main"]))
}

fn patch(parent: &Path) -> Result {
    fs::write(
        parent
            .parent()
            .ok_or("missing fixture parent")?
            .join("update.patch"),
        git(parent, &["format-patch", "-1", "--stdout"])?.stdout,
    )?;
    at_base(parent)
}

// upstream=t4137
#[test]
fn apply_index_changes_gitlink_without_checkout() -> Result {
    transition(&["apply", "--index", "../update.patch"], patch)?;
    fixture(|p| {
        patch(p)?;
        git(p, &["apply", "--index", "../update.patch"])?;
        rejects_without_changes(p, &["apply", "--index", "../update.patch"])
    })
}

// upstream=t4255
#[test]
fn am_commits_gitlink_without_checkout() -> Result {
    transition(&["am", "../update.patch"], patch)
}

fn transfer(args: &[&str]) -> Result {
    for hash in ["sha1", "sha256"] {
        let tmp = tempfile::tempdir()?;
        let root = dunce::canonicalize(tmp.path())?;
        let parent = setup(&root, hash)?;
        for name in ["expected", "actual"] {
            git(
                &root,
                &[
                    &ALLOW[..],
                    &["clone", "--recurse-submodules", "parent", name],
                ]
                .concat(),
            )?;
        }
        advance(&parent)?;
        let run = |reference, name: &str| -> Result<_> {
            let clone = root.join(name);
            identity(&clone)?;
            command(&clone, args, reference)?;
            let mut rows = state(&clone)?;
            for path in [&clone, &clone.join("lib")] {
                rows.push(git(path, &["rev-parse", "origin/main"])?.stdout);
            }
            Ok(rows)
        };
        let expected = run(true, "expected")?;
        assert_eq!(run(false, "actual")?, expected);
    }
    Ok(())
}

// upstream=t5526
#[test]
fn fetch_moves_remote_refs_only() -> Result {
    transfer(&["fetch", "--recurse-submodules", "origin"])
}

// upstream=t5531
#[test]
fn push_checks_before_publishing_then_pushes_child_first() -> Result {
    for hash in ["sha1", "sha256"] {
        let run = |reference| -> Result<_> {
            let tmp = tempfile::tempdir()?;
            let root = dunce::canonicalize(tmp.path())?;
            let parent = setup(&root, hash)?;
            let child = parent.join("lib");
            let receiver = root.join("receiver");
            let remote = root.join("remote");
            git(&root, &["clone", "--bare", "child", "remote"])?;
            git(
                &root,
                &["init", "--bare", "--object-format", hash, "receiver"],
            )?;
            git(
                &parent,
                &[
                    "remote",
                    "add",
                    "origin",
                    receiver.to_str().ok_or("non-UTF-8 fixture path")?,
                ],
            )?;
            git(
                &child,
                &[
                    "remote",
                    "set-url",
                    "origin",
                    remote.to_str().ok_or("non-UTF-8 fixture path")?,
                ],
            )?;
            commit(&child, "mapped", "unpublished\n")?;
            git(&parent, &["commit", "-am", "advance"])?;
            let check = ["push", "--recurse-submodules=check", "origin", "main"];
            let out = if reference {
                git_command(&parent).args(check).output()?
            } else {
                rgit(&parent, &check)?
            };
            assert!(
                !out.status.success() && String::from_utf8_lossy(&out.stderr).contains("submodule"),
                "{out:?}"
            );
            assert!(git(&receiver, &["for-each-ref"])?.stdout.is_empty());
            command(
                &parent,
                &["push", "--recurse-submodules=on-demand", "origin", "main"],
                reference,
            )?;
            command(&parent, &check, reference)?;
            let mut tips = Vec::new();
            for (source, dest) in [(&parent, &receiver), (&child, &remote)] {
                let tip = git(dest, &["rev-parse", "main"])?.stdout;
                assert_eq!(git(source, &["rev-parse", "main"])?.stdout, tip);
                tips.push(tip);
            }
            Ok(tips)
        };
        let expected = run(true)?;
        assert_eq!(run(false)?, expected);
    }
    Ok(())
}

// upstream=t5572
#[test]
fn pull_fast_forwards_module_and_parent() -> Result {
    transfer(&[
        "pull",
        "--ff-only",
        "--recurse-submodules",
        "origin",
        "main",
    ])
}

// upstream=t5614
#[test]
fn shallow_module_keeps_parent_history() -> Result {
    fixture(|p| {
        let root = p.parent().ok_or("missing fixture parent")?;
        git(
            p,
            &[
                "config",
                "-f",
                ".gitmodules",
                "submodule.lib.url",
                &format!(
                    "file://{}{}",
                    if cfg!(windows) { "/" } else { "" },
                    root.join("child")
                        .to_str()
                        .ok_or("non-UTF-8 fixture path")?
                        .replace('\\', "/")
                ),
            ],
        )?;
        git(p, &["commit", "-am", "file transport"])?;
        let mut rows = Vec::new();
        for (reference, name) in [(true, "expected"), (false, "actual")] {
            command(
                root,
                &[
                    "clone",
                    "--recurse-submodules",
                    "--shallow-submodules",
                    "parent",
                    name,
                ],
                reference,
            )?;
            let target = root.join(name);
            for repo in [&target, &target.join("lib")] {
                rows.push(git(repo, &["rev-list", "--count", "HEAD"])?.stdout);
            }
        }
        assert_eq!(rows[1], b"1\n");
        assert_eq!(rows[..2], rows[2..]);
        Ok(())
    })
}

fn rejects_without_changes(parent: &Path, args: &[&str]) -> Result {
    let before = state(parent)?;
    let expected = git_command(parent).args(args).output()?;
    assert!(!expected.status.success(), "{expected:?}");
    assert_eq!(state(parent)?, before);
    let actual = rgit(parent, args)?;
    assert!(!actual.status.success(), "{actual:?}");
    assert_eq!(state(parent)?, before);
    Ok(())
}

#[test]
fn dirty_child_blocks_recursive_checkout() -> Result {
    fixture(|p| {
        fs::write(p.join("lib/mapped"), b"local edit\n")?;
        rejects_without_changes(p, &["checkout", "--recurse-submodules", "base"])
    })
}

#[cfg(debug_assertions)]
#[test]
fn recursive_checkout_retries_after_child_publication() -> Result {
    fixture(|p| {
        let args = ["checkout", "--recurse-submodules", "base"];
        let before = git(p, &["rev-parse", "HEAD"])?.stdout;
        let interrupted = std::process::Command::new(env!("CARGO_BIN_EXE_rgit"))
            .arg("-C")
            .arg(p)
            .env("GIT_CONFIG_GLOBAL", p.join("no-global-config"))
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("RGIT_FAILPOINT", "checkout.journal-published:error")
            .args(args)
            .output()?;
        assert_eq!(interrupted.status.code(), Some(128), "{interrupted:?}");
        assert_eq!(git(p, &["rev-parse", "HEAD"])?.stdout, before);
        command(p, &args, false)?;
        assert_eq!(
            git(p, &["rev-parse", "HEAD"])?.stdout,
            git(p, &["rev-parse", "base"])?.stdout
        );
        assert_eq!(
            git(p, &["rev-parse", "base:lib"])?.stdout,
            git(&p.join("lib"), &["rev-parse", "HEAD"])?.stdout
        );
        git(p, &["fsck", "--strict"])?;
        Ok(())
    })
}

#[cfg(target_os = "macos")]
#[test]
fn recursive_checkout_keeps_apfs_mapped_child_edits() -> Result {
    let helper =
        Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/lifecycle_support/apfs_write_gate.py");
    for phase in ["live", "final-unmap"] {
        fixture(|p| {
            let head = git(p, &["rev-parse", "HEAD"])?.stdout;
            let child = p.join("lib");
            let output = std::process::Command::new("python3")
                .arg(&helper)
                .arg(&child)
                .arg(phase)
                .arg("::command::")
                .arg(env!("CARGO_BIN_EXE_rgit"))
                .arg("-C")
                .arg(p)
                .args(["checkout", "--recurse-submodules", "base"])
                .output()?;
            assert!(output.status.success(), "{output:?}");
            let log = String::from_utf8(output.stdout)?;
            if log.contains("STATUS SKIP") && std::env::var_os("CI").is_none() {
                eprintln!("{log}");
                return Ok(());
            }
            assert!(
                log.contains("STATUS PASS APFS") && log.contains("RESULT 128 "),
                "{log}"
            );
            assert_eq!(git(p, &["rev-parse", "HEAD"])?.stdout, head);
            assert_eq!(
                fs::read(child.join("mapped"))?,
                b"second\n".iter().map(|b| b ^ 1).collect::<Vec<_>>()
            );
            Ok(())
        })?;
    }
    Ok(())
}
