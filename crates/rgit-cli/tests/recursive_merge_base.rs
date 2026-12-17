//! Independent commit graphs and checkout oracles for PWR-601.
#![forbid(unsafe_code)]

use crate::support::{Result, git, git_command, same};
use crate::wave6_support::{
    Driver::{Git, Rgit},
    command, init, run, success,
};
use std::{fs, path::Path};

fn matrix(mut check: impl FnMut(&Path) -> Result) -> Result {
    for hash in ["sha1", "sha256"] {
        for backend in ["files", "reftable"] {
            let repo = tempfile::tempdir()?;
            let root = repo.path();
            if init(root, hash, backend)? {
                git(root, &["config", "user.name", "Test"])?;
                git(root, &["config", "user.email", "test@example.invalid"])?;
                check(root)?;
                git(root, &["fsck", "--strict"])?;
            }
        }
    }
    Ok(())
}

fn value(root: &Path, args: &[&str]) -> Result<String> {
    Ok(String::from_utf8(git(root, args)?.stdout)?
        .trim()
        .to_owned())
}

fn commit(root: &Path, name: &str, parents: &[&str], tree: &str, time: usize) -> Result {
    let mut cmd = git_command(root);
    cmd.args(["commit-tree", tree, "-m", name]).env(
        "GIT_COMMITTER_DATE",
        format!("{} +0000", 1_800_000_000 + time),
    );
    for parent in parents {
        cmd.args(["-p", parent]);
    }
    let out = cmd.output()?;
    assert!(out.status.success(), "{out:?}");
    git(
        root,
        &["branch", name, std::str::from_utf8(&out.stdout)?.trim()],
    )?;
    Ok(())
}

fn tree(root: &Path, content: &str) -> Result<String> {
    fs::write(root.join("mapped"), content)?;
    git(root, &["add", "mapped"])?;
    value(root, &["write-tree"])
}

fn cross(root: &Path, clean: bool, nested: bool) -> Result {
    let base = tree(root, "first\nanchor\nlast\n")?;
    commit(root, "origin-base", &["main"], &base, 0)?;
    let contents = if clean {
        [
            "A\nanchor\nlast\n",
            "first\nanchor\nB\n",
            "L\nanchor\nB\n",
            "A\nanchor\nR\n",
        ]
    } else {
        ["A\n", "B\n", "L\n", "R\n"]
    };
    let mut parents = ["origin-base", "origin-base"];
    for (i, (a, b)) in [("base-a", "base-b"), ("middle-a", "middle-b")]
        .iter()
        .enumerate()
    {
        if i == 1 && !nested {
            break;
        }
        let pa = if i == 0 { &parents[..1] } else { &parents[..] };
        commit(root, a, pa, &tree(root, contents[0])?, 1 + i * 2)?;
        parents.reverse();
        let pb = if i == 0 { &parents[..1] } else { &parents[..] };
        commit(root, b, pb, &tree(root, contents[1])?, 2 + i * 2)?;
        parents = [a, b];
    }
    commit(root, "left", &parents, &tree(root, contents[2])?, 10)?;
    parents.reverse();
    commit(root, "right", &parents, &tree(root, contents[3])?, 11)?;
    git(root, &["reset", "--hard", "left"])?;
    Ok(())
}

fn compare_merge(root: &Path, conflict: bool) -> Result {
    let args = [
        "merge-tree",
        "--write-tree",
        "--no-messages",
        "left",
        "right",
    ];
    let actual = run(Rgit, root, &args, b"")?;
    assert_eq!(
        actual.status.code(),
        Some(i32::from(conflict)),
        "{actual:?}"
    );
    let id = std::str::from_utf8(&actual.stdout)?
        .lines()
        .next()
        .ok_or("tree")?;
    git(root, &["cat-file", "-p", id])?;
    for line in std::str::from_utf8(&actual.stdout)?.lines().skip(1) {
        let oid = line.split_whitespace().nth(1).ok_or("stage")?;
        git(root, &["cat-file", "blob", oid])?;
    }
    let oracle = run(Git, root, &args, b"")?;
    assert_eq!(actual.status.code(), oracle.status.code());
    assert_eq!(
        String::from_utf8(actual.stdout)?,
        String::from_utf8(oracle.stdout)?
    );
    let args = ["merge", "-m", "combine", "right"];
    let merged = run(Rgit, root, &args, b"")?;
    assert_eq!(
        merged.status.code(),
        Some(i32::from(conflict)),
        "{merged:?}"
    );
    let index = git(root, &["ls-files", "--stage"])?.stdout;
    let content = fs::read(root.join("mapped"))?;
    if conflict {
        success(Rgit, root, &["merge", "--abort"], b"")?;
    } else {
        assert_eq!(
            value(root, &["show", "-s", "--format=%P", "HEAD"])?,
            format!(
                "{} {}",
                value(root, &["rev-parse", "left"])?,
                value(root, &["rev-parse", "right"])?
            )
        );
        git(root, &["reset", "--hard", "left"])?;
    }
    let oracle = run(Git, root, &args, b"")?;
    assert_eq!(merged.status.code(), oracle.status.code(), "{oracle:?}");
    assert_eq!(index, git(root, &["ls-files", "--stage"])?.stdout);
    assert_eq!(content, fs::read(root.join("mapped"))?);
    Ok(())
}

// upstream=t6401
#[test]
fn clean_cross_combines_both_base_edits() -> Result {
    matrix(|root| {
        cross(root, true, false)?;
        compare_merge(root, false)
    })
}

// upstream=t6401
#[test]
fn recursive_diff3_matches_nested_markers_and_stages() -> Result {
    matrix(|root| {
        cross(root, false, true)?;
        git(root, &["config", "merge.conflictStyle", "diff3"])?;
        git(root, &["repack", "-ad"])?;
        compare_merge(root, true)
    })
}

// upstream=t6401
#[test]
fn date_order_and_equal_date_parent_order_match_git() -> Result {
    matrix(|root| {
        let tree = value(root, &["rev-parse", "HEAD^{tree}"])?;
        for (name, t) in [("one", 2), ("two", 2), ("three", 3)] {
            commit(root, name, &["main"], &tree, t)?;
        }
        for (name, parents, t) in [
            ("older", ["one", "two", "three"], 4),
            ("newer", ["two", "three", "one"], 5),
            ("tie", ["one", "three", "two"], 5),
        ] {
            commit(root, name, &parents, &tree, t)?;
        }
        for (l, r) in [
            ("older", "newer"),
            ("newer", "older"),
            ("newer", "tie"),
            ("tie", "newer"),
        ] {
            same(root, &["merge-base", "--all", l, r])?;
            same(root, &["merge-base", l, r])?;
        }
        Ok(())
    })
}

// upstream=t6401
#[test]
fn three_bases_fold_in_reverse_date_order() -> Result {
    matrix(|root| {
        cross(root, false, false)?;
        commit(root, "base-c", &["origin-base"], &tree(root, "C\n")?, 3)?;
        for (name, parents) in [
            ("left", ["base-a", "base-c", "base-b"]),
            ("right", ["base-b", "base-a", "base-c"]),
        ] {
            let original = value(root, &["rev-parse", &format!("{name}^{{tree}}")])?;
            git(root, &["branch", "-D", name])?;
            commit(root, name, &parents, &original, 20)?;
        }
        git(root, &["reset", "--hard", "left"])?;
        same(root, &["merge-base", "--all", "left", "right"])?;
        compare_merge(root, true)
    })
}

fn fast_forward(root: &Path) -> Result {
    for path in ["mapped", "removed", "local-delete"] {
        fs::write(root.join(path), "original\n")?;
    }
    git(root, &["add", "."])?;
    git(root, &["commit", "-qm", "start"])?;
    git(root, &["switch", "-qc", "incoming"])?;
    fs::write(root.join("mapped"), "incoming\n")?;
    fs::create_dir(root.join("folder"))?;
    fs::write(root.join("folder/new"), "new\n")?;
    git(root, &["rm", "-q", "removed"])?;
    git(root, &["add", "."])?;
    git(root, &["commit", "-qm", "incoming"])?;
    git(root, &["switch", "-q", "main"])?;
    fs::write(root.join("tracked"), "staged\n")?;
    fs::write(root.join("local-add"), "keep\n")?;
    git(root, &["add", "tracked", "local-add"])?;
    git(root, &["rm", "-q", "local-delete"])?;
    fs::write(root.join("tracked"), "unstaged after staging\n")?;
    Ok(())
}

fn state(root: &Path) -> Result<Vec<Vec<u8>>> {
    Ok(vec![
        git(root, &["rev-parse", "HEAD"])?.stdout,
        git(root, &["ls-files", "-s"])?.stdout,
        git(root, &["status", "--porcelain=v1"])?.stdout,
        fs::read(root.join("tracked"))?,
        fs::read(root.join("local-add"))?,
        fs::read(root.join("mapped"))?,
    ])
}

// upstream=t6424
#[test]
fn staged_add_edit_delete_and_worktree_edits_survive_fast_forward() -> Result {
    matrix(|root| {
        fast_forward(root)?;
        let before = value(root, &["rev-parse", "HEAD"])?;
        let args = ["merge", "--ff-only", "incoming"];
        success(Rgit, root, &args, b"")?;
        assert_eq!(value(root, &["rev-parse", "ORIG_HEAD"])?, before);
        let actual = state(root)?;
        assert!(!root.join("removed").exists());
        assert_eq!(fs::read(root.join("folder/new"))?, b"new\n");
        let oracle = tempfile::tempdir()?;
        let hash = value(root, &["rev-parse", "--show-object-format"])?;
        let backend = if root.join(".git/reftable").exists() {
            "reftable"
        } else {
            "files"
        };
        assert!(init(oracle.path(), &hash, backend)?);
        fast_forward(oracle.path())?;
        git(oracle.path(), &args)?;
        assert_eq!(actual, state(oracle.path())?);
        Ok(())
    })
}

fn unchanged(root: &Path, before: &[u8], head: &str) -> Result {
    assert_eq!(fs::read(root.join(".git/index"))?, before);
    assert_eq!(value(root, &["rev-parse", "HEAD"])?, head);
    for file in [
        "index.lock",
        "HEAD.lock",
        "rgit-integration",
        "worktrees.rgit.lock",
        "MERGE_HEAD",
        "ORIG_HEAD",
    ] {
        assert!(!root.join(".git").join(file).exists(), "{file}");
    }
    assert!(
        !git_command(root)
            .args(["rev-parse", "--verify", "ORIG_HEAD"])
            .output()?
            .status
            .success()
    );
    Ok(())
}

// upstream=t6424
#[test]
fn overlapping_edits_and_removals_refuse_before_publication() -> Result {
    matrix(|root| {
        fast_forward(root)?;
        let head = value(root, &["rev-parse", "HEAD"])?;
        for path in ["mapped", "removed", "folder"] {
            if path != "folder" {
                fs::remove_file(root.join(path))?;
                let before = fs::read(root.join(".git/index"))?;
                let out = run(Rgit, root, &["merge", "incoming"], b"")?;
                assert_eq!(out.status.code(), Some(128), "{out:?}");
                unchanged(root, &before, &head)?;
                assert!(!root.join(path).exists());
            }
            fs::write(root.join(path), "dirty\n")?;
            for staged in [false, true] {
                if staged {
                    git(root, &["add", path])?;
                }
                let before = fs::read(root.join(".git/index"))?;
                let objects = git(root, &["count-objects", "-v"])?.stdout;
                let out = run(Rgit, root, &["merge", "incoming"], b"")?;
                assert_eq!(out.status.code(), Some(128), "{out:?}");
                assert!(
                    String::from_utf8_lossy(&out.stderr).contains(path),
                    "{out:?}"
                );
                unchanged(root, &before, &head)?;
                assert_eq!(git(root, &["count-objects", "-v"])?.stdout, objects);
                assert_eq!(fs::read(root.join(path))?, b"dirty\n");
            }
            git(root, &["reset", "-q", "HEAD", "--", path])?;
            if path == "folder" {
                fs::remove_file(root.join(path))?;
            } else {
                git(root, &["checkout", "--", path])?;
            }
        }
        Ok(())
    })
}

// upstream=t6401
#[test]
fn virtual_depth_and_node_limits_precede_writes() -> Result {
    let repo = tempfile::tempdir()?;
    let root = repo.path();
    init(root, "sha1", "files")?;
    let a = tree(root, "A\n")?;
    let b = tree(root, "B\n")?;
    let mut previous = vec!["main".to_string()];
    for i in 0..10 {
        let parents: Vec<_> = previous.iter().map(String::as_str).collect();
        let pair = vec![format!("a{i}"), format!("b{i}")];
        commit(root, &pair[0], &parents, &a, i)?;
        commit(root, &pair[1], &parents, &b, i)?;
        previous = pair;
    }
    let wide: Vec<_> = (0..66).map(|i| format!("wide{i}")).collect();
    for (i, name) in wide.iter().enumerate() {
        commit(root, name, &["main"], &a, i)?;
    }
    let parents: Vec<_> = wide.iter().map(String::as_str).collect();
    commit(root, "wide-left", &parents, &a, 100)?;
    commit(root, "wide-right", &parents, &b, 101)?;
    for (left, right, limit) in [("a9", "b9", "depth"), ("wide-left", "wide-right", "nodes")] {
        git(root, &["reset", "--hard", left])?;
        git(root, &["update-ref", "-d", "ORIG_HEAD"])?;
        let before = fs::read(root.join(".git/index"))?;
        let head = value(root, &["rev-parse", "HEAD"])?;
        let objects = git(root, &["count-objects", "-v"])?.stdout;
        for args in [
            &["merge", right][..],
            &["merge-tree", "--write-tree", left, right],
        ] {
            let out = run(Rgit, root, args, b"")?;
            assert_eq!(out.status.code(), Some(128), "{out:?}");
            assert!(
                String::from_utf8_lossy(&out.stderr).contains(limit),
                "{out:?}"
            );
            unchanged(root, &before, &head)?;
            assert_eq!(git(root, &["count-objects", "-v"])?.stdout, objects);
        }
    }
    Ok(())
}

#[cfg(debug_assertions)]
fn crash(root: &Path, branch: &str, point: &str) -> Result {
    let out = command(Rgit, root)
        .args(["merge", branch])
        .env("RGIT_FAILPOINT", point)
        .output()?;
    assert!(!out.status.success(), "{out:?}");
    assert!(root.join(".git/rgit-integration").is_file(), "{out:?}");
    git(root, &["fsck", "--strict"])?;
    assert!(!root.join(".git/worktrees.rgit.lock").exists());
    let lock = root.join(".git/.guard-worktrees.rgit");
    let live_writer = fs::File::open(&lock)?;
    // Windows denies reads through other handles while this lock is held.
    let owner = fs::read(&lock)?;
    live_writer.try_lock()?;
    let refused = run(Rgit, root, &["merge", "--abort"], b"")?;
    assert_eq!(refused.status.code(), Some(128));
    live_writer.unlock()?;
    drop(live_writer);
    assert_eq!(fs::read(&lock)?, owner);

    Ok(())
}

// upstream=t6401
#[cfg(debug_assertions)]
#[test]
fn virtual_conflict_crash_preserves_stage_one_until_abort() -> Result {
    matrix(|root| {
        cross(root, false, true)?;
        let before = git(root, &["ls-files", "-s"])?.stdout;
        crash(root, "right", "integration.stopped")?;
        let base = git(root, &["show", ":1:mapped"])?.stdout;
        assert!(base.starts_with(b"<<<<<<<<< Temporary merge branch 1\n"));
        success(Rgit, root, &["merge", "--abort"], b"")?;
        assert_eq!(before, git(root, &["ls-files", "-s"])?.stdout);
        assert_eq!(fs::read(root.join("mapped"))?, b"L\n");
        assert!(!root.join(".git/rgit-integration").exists());
        Ok(())
    })
}

// upstream=t6424
#[cfg(debug_assertions)]
#[test]
fn staged_fast_forward_crash_recovery_retains_local_changes() -> Result {
    matrix(|root| {
        fast_forward(root)?;
        let before = state(root)?;
        for point in [
            "integration.before-checkout",
            "integration.after-index",
            "integration.after-ref",
        ] {
            if point == "integration.before-checkout" {
                let out = command(Rgit, root)
                    .args(["merge", "incoming"])
                    .env("RGIT_FAILPOINT", format!("{point}:error"))
                    .output()?;
                assert_eq!(out.status.code(), Some(128), "{out:?}");
                assert!(String::from_utf8_lossy(&out.stderr).contains(point));
            } else {
                crash(root, "incoming", point)?;
            }
            success(Rgit, root, &["merge", "--abort"], b"")?;
            assert_eq!(state(root)?, before, "{point}");
            assert!(!root.join(".git/rgit-integration").exists());
        }
        crash(root, "incoming", "integration.after-index")?;
        success(Rgit, root, &["merge", "--continue"], b"")?;
        assert_eq!(
            value(root, &["rev-parse", "HEAD"])?,
            value(root, &["rev-parse", "incoming"])?
        );
        assert_eq!(git(root, &["show", ":tracked"])?.stdout, b"staged\n");
        assert_eq!(fs::read(root.join("tracked"))?, before[3]);
        assert!(!root.join(".git/rgit-integration").exists());
        Ok(())
    })
}

// upstream=t6401
// upstream=t6424
#[test]
#[cfg(target_os = "macos")]
fn native_apfs_mapped_overlap_live_and_final_unmap() -> Result {
    use std::process::Command;
    let helper =
        Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/lifecycle_support/apfs_write_gate.py");
    for phase in ["live", "final-unmap"] {
        for branch in ["incoming", "right"] {
            matrix(|root| {
                if branch == "incoming" {
                    fast_forward(root)?;
                } else {
                    cross(root, false, true)?;
                    git(root, &["update-ref", "-d", "ORIG_HEAD"])?;
                }
                let before = fs::read(root.join(".git/index"))?;
                let mapped = fs::read(root.join("mapped"))?;
                let head = value(root, &["rev-parse", "HEAD"])?;
                let out = Command::new("python3")
                    .arg(&helper)
                    .arg(root)
                    .arg(phase)
                    .args(["::command::", env!("CARGO_BIN_EXE_rgit"), "-C"])
                    .arg(root)
                    .args(["merge", branch])
                    .output()?;
                assert!(out.status.success(), "{out:?}");
                let stdout = String::from_utf8(out.stdout)?;
                if stdout.contains("STATUS SKIP") && std::env::var_os("CI").is_none() {
                    eprintln!("{stdout}");
                    return Ok(());
                }
                assert!(
                    stdout.contains("STATUS PASS APFS")
                        && stdout.contains("RESULT 128 ")
                        && stdout.contains("6d6170706564"),
                    "{stdout}"
                );
                unchanged(root, &before, &head)?;
                assert_eq!(
                    fs::read(root.join("mapped"))?,
                    mapped.iter().map(|byte| byte ^ 1).collect::<Vec<_>>()
                );
                eprintln!("PASS APFS {phase} {branch}");
                Ok(())
            })?;
        }
    }
    Ok(())
}

#[test]
#[cfg(not(target_os = "macos"))]
fn native_apfs_mapped_overlap_live_and_final_unmap() {
    eprintln!("SKIP live/final-unmap requires native APFS");
}
