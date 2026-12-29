//! Independent Git fixtures for the worktree and plumbing paths.
use crate::support::{Result, git, rgit, same};
use std::{fs, path::Path};

fn commit(root: &Path, message: &str) -> Result {
    git(root, &["add", "-A"])?;
    git(root, &["commit", "-qm", message])?;
    Ok(())
}

#[test]
fn patch_follows_all_requested_tree_summaries() -> Result {
    for hash in ["sha1", "sha256"] {
        let temp = tempfile::tempdir()?;
        let root = temp.path();
        git(root, &["init", "-qb", "main", "--object-format", hash])?;
        fs::write(root.join("a"), b"old\n")?;
        commit(root, "base")?;
        fs::write(root.join("a"), b"new\n")?;
        commit(root, "modify")?;
        fs::create_dir(root.join("dir"))?;
        fs::write(root.join("dir/added"), b"another\n")?;
        commit(root, "add")?;
        for rev in ["HEAD~1", "HEAD"] {
            for flags in [
                &["--stat"][..],
                &["--shortstat"],
                &["--summary"],
                &["--numstat", "--stat", "--shortstat", "--summary"],
                &["--raw", "--stat", "-z"],
                &["--format=%s", "--stat"],
            ] {
                let mut args = vec!["diff-tree", "-p"];
                args.extend_from_slice(flags);
                args.push(rev);
                same(root, &args)?;
            }
        }
        same(root, &["diff-tree", "--stat", "-p", "HEAD~2", "HEAD"])?;
        // Reproduce the wider default on a large packed repository without
        // requiring tens of thousands of objects in this fixture.
        git(root, &["config", "core.abbrev", "12"])?;
        same(root, &["diff-tree", "--stat", "-p", "HEAD"])?;
        same(root, &["diff-tree", "--abbrev=9", "--stat", "-p", "HEAD"])?;
    }
    Ok(())
}

#[test]
fn quiet_rebase_replays_and_silences_up_to_date() -> Result {
    let temp = tempfile::tempdir()?;
    let root = temp.path();
    git(root, &["init", "-qb", "main"])?;
    git(root, &["config", "user.name", "Test"])?;
    git(root, &["config", "user.email", "test@example.invalid"])?;
    fs::write(root.join("a"), b"base\n")?;
    commit(root, "base")?;
    git(root, &["branch", "topic"])?;
    fs::write(root.join("b"), b"main\n")?;
    commit(root, "main")?;
    git(root, &["checkout", "-q", "topic"])?;
    fs::write(root.join("c"), b"topic\n")?;
    commit(root, "topic")?;
    for flag in ["-q", "--quiet"] {
        let result = rgit(root, &["rebase", flag, "main", "topic"])?;
        assert!(result.status.success(), "{result:?}");
        assert!(
            result.stdout.is_empty() && result.stderr.is_empty(),
            "{result:?}"
        );
        assert_eq!(
            git(root, &["rev-parse", "HEAD^"])?.stdout,
            git(root, &["rev-parse", "main"])?.stdout
        );
        assert_eq!(fs::read(root.join("c"))?, b"topic\n");
    }
    Ok(())
}

#[test]
fn sparse_directory_reappears_and_staged_edits_survive() -> Result {
    let temp = tempfile::tempdir()?;
    let root = temp.path();
    git(root, &["init", "-qb", "main"])?;
    for dir in ["in", "out"] {
        fs::create_dir(root.join(dir))?;
        fs::write(root.join(dir).join("file"), b"base\n")?;
    }
    commit(root, "base")?;
    git(
        root,
        &["sparse-checkout", "set", "--cone", "--sparse-index", "in"],
    )?;
    fs::write(root.join("in/file"), b"edit\n")?;
    same(root, &["diff", "--name-only"])?;
    same(root, &["status", "--porcelain=v1"])?;
    git(root, &["add", "in/file"])?;
    same(root, &["status", "--porcelain=v1"])?;
    same(root, &["diff-index", "--cached", "HEAD"])?;
    fs::create_dir(root.join("out"))?;
    fs::write(root.join("out/file"), b"reappeared\n")?;
    let output = rgit(root, &["diff", "--name-only"])?;
    assert!(output.status.success(), "{output:?}");
    assert_eq!(output.stdout, b"out/file\n");
    Ok(())
}

#[test]
fn forced_updates_restore_dirty_files_across_batches() -> Result {
    let temp = tempfile::tempdir()?;
    let root = temp.path();
    git(root, &["init", "-qb", "main"])?;
    for i in 0..270 {
        fs::write(root.join(format!("f{i}")), format!("{i}\n"))?;
    }
    commit(root, "base")?;
    git(root, &["branch", "old"])?;
    fs::write(root.join("f2"), b"new\n")?;
    commit(root, "new")?;
    for args in [
        ["checkout", "-q", "-f", "old"],
        ["reset", "-q", "--hard", "main"],
    ] {
        fs::write(root.join("f0"), b"x\n")?;
        fs::remove_file(root.join("f1"))?;
        #[cfg(target_os = "linux")]
        let (kept, linked, alias) = {
            let alias = root.join("linked-copy");
            fs::hard_link(root.join("f4"), &alias)?;
            (
                fs::File::open(root.join("f3"))?,
                fs::File::open(root.join("f4"))?,
                alias,
            )
        };
        let result = rgit(root, &args)?;
        assert!(result.status.success(), "{result:?}");
        #[cfg(target_os = "linux")]
        {
            use std::os::unix::fs::MetadataExt;
            assert_eq!(kept.metadata()?.ino(), fs::metadata(root.join("f3"))?.ino());
            assert_ne!(
                linked.metadata()?.ino(),
                fs::metadata(root.join("f4"))?.ino()
            );
            assert_eq!(linked.metadata()?.ino(), fs::metadata(&alias)?.ino());
            fs::remove_file(alias)?;
        }
        assert_eq!(fs::read(root.join("f0"))?, b"0\n");
        assert_eq!(fs::read(root.join("f1"))?, b"1\n");
        assert_eq!(
            fs::read(root.join("f2"))?,
            git(root, &["show", "HEAD:f2"])?.stdout
        );
        assert!(git(root, &["status", "--porcelain"])?.stdout.is_empty());
    }
    #[cfg(all(target_os = "linux", feature = "failpoints", debug_assertions))]
    {
        // A retry of checkout recovers its journal instead of running a
        // second forced projection. Exercise it separately from replacement.
        git(root, &["branch", "base", "main^"])?;
        for args in [
            ["checkout", "-q", "-f", "base"],
            ["reset", "-q", "--hard", "main"],
        ] {
            fs::write(root.join("f0"), b"x\n")?;
            fs::remove_file(root.join("f1"))?;
            let kept = fs::File::open(root.join("f3"))?;
            use std::os::unix::fs::MetadataExt;
            let cut = std::process::Command::new(env!("CARGO_BIN_EXE_rgit"))
                .arg("-C")
                .arg(root)
                .args(args)
                .env("GIT_CONFIG_GLOBAL", root.join("no-global-config"))
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .env("RGIT_FAILPOINT", "checkout.batch-published:error")
                .output()?;
            assert!(
                !cut.status.success()
                    && String::from_utf8_lossy(&cut.stderr).contains("checkout.batch-published"),
                "{cut:?}"
            );
            assert_eq!(fs::read(root.join("f0"))?, b"0\n");
            assert!(!root.join("f1").exists());
            assert_eq!(kept.metadata()?.ino(), fs::metadata(root.join("f3"))?.ino());
            let retry = rgit(root, &args)?;
            assert!(retry.status.success(), "{retry:?}");
            assert_eq!(fs::read(root.join("f1"))?, b"1\n");
            assert_eq!(
                fs::read(root.join("f2"))?,
                git(root, &["show", "HEAD:f2"])?.stdout
            );
            assert!(git(root, &["status", "--porcelain"])?.stdout.is_empty());
            assert!(!root.join(".git/checkout-projection.rgit").exists());
        }
    }
    Ok(())
}

#[test]
fn clean_dry_run_keeps_tracked_aliases_and_switches_parents() -> Result {
    let temp = tempfile::tempdir()?;
    let root = temp.path();
    git(root, &["init", "-qb", "main"])?;
    for dir in ["a/sub", "a/sub2", "aa/sub"] {
        fs::create_dir_all(root.join(dir))?;
        for file in ["one", "two"] {
            fs::write(root.join(dir).join(file), dir)?;
        }
    }
    commit(root, "base")?;
    fs::write(root.join("a/sub2/untracked"), b"local")?;
    fs::write(root.join("aa/sub/untracked"), b"local")?;
    same(root, &["clean", "-nd"])?;
    fs::hard_link(root.join("a/sub/one"), root.join("aa/sub/alias"))?;
    let preview = rgit(root, &["clean", "-nd"])?;
    assert!(preview.status.success(), "{preview:?}");
    assert_eq!(
        preview.stdout,
        b"Would remove a/sub2/untracked\nWould remove aa/sub/untracked\n"
    );
    assert!(root.join("aa/sub/alias").exists());
    Ok(())
}

#[test]
fn cached_diff_checks_nested_replacements_and_tree_depth() -> Result {
    let dir = tempfile::tempdir()?;
    let root = dir.path();
    git(root, &["init", "-qb", "main"])?;
    fs::create_dir(root.join("dir"))?;
    fs::write(root.join("dir/file"), "original")?;
    commit(root, "original")?;
    fs::write(root.join("dir/file"), "modified")?;
    commit(root, "modified")?;
    git(root, &["replace", "HEAD:dir", "HEAD^:dir"])?;
    let full = rgit(root, &["diff-index", "--cached", "HEAD"])?;
    let scoped = rgit(root, &["diff-index", "--cached", "HEAD", "--", "dir/file"])?;
    assert!(full.status.success() && scoped.status.success() && !scoped.stdout.is_empty());
    assert_eq!(full.stdout, scoped.stdout);
    git(root, &["replace", "-d", "HEAD:dir"])?;
    // Keep the deep tree entirely in the object store, including on Windows.
    let blob = String::from_utf8(git(root, &["rev-parse", "HEAD:dir/file"])?.stdout)?;
    git(
        root,
        &[
            "update-index",
            "--add",
            "--cacheinfo",
            "100644",
            blob.trim(),
            &format!("{}file", "d/".repeat(129)),
        ],
    )?;
    let deep = String::from_utf8(git(root, &["write-tree"])?.stdout)?;
    git(root, &["read-tree", "--empty"])?;
    let out = rgit(root, &["diff-index", "--cached", deep.trim()])?;
    assert!(
        !out.status.success()
            && String::from_utf8_lossy(&out.stderr).contains("tree plumbing depth limit"),
        "{out:?}"
    );
    Ok(())
}
