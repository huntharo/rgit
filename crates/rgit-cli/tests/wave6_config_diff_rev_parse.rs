//! Wave 6 Linux reproducers on independent repositories.
use crate::support::{Result, git, rgit, same};
use std::fs;

fn history(hash: &str) -> Result<tempfile::TempDir> {
    let dir = tempfile::tempdir()?;
    let root = dir.path();
    git(
        root,
        &["init", "-qb", "main", &format!("--object-format={hash}")],
    )?;
    for path in ["one", "two", "three", "cold/sub"] {
        fs::create_dir_all(root.join(path))?;
    }
    fs::write(root.join("cold/sub/source"), "unchanged\n")?;
    fs::write(root.join("one/moved"), "rename\n")?;
    fs::write(root.join("one/edited"), "first\nsecond\nthird\nfourth\n")?;
    fs::write(root.join("two/file"), "old\n")?;
    git(root, &["add", "."])?;
    git(root, &["commit", "-qm", "base"])?;
    fs::rename(root.join("one/moved"), root.join("two/moved"))?;
    fs::remove_file(root.join("one/edited"))?;
    fs::write(root.join("two/edited"), "first\nsecond\nthird\nchanged\n")?;
    fs::write(root.join("two/file"), "new\nmore\n")?;
    fs::write(root.join("three/empty"), "")?;
    fs::copy(root.join("cold/sub/source"), root.join("three/copy"))?;
    git(root, &["add", "-A"])?;
    git(root, &["commit", "-qm", "next"])?;
    Ok(dir)
}

#[test]
fn recursive_pairs_and_directory_statistics() -> Result {
    for hash in ["sha1", "sha256"] {
        let dir = history(hash)?;
        let root = dir.path();
        for packed in [false, true] {
            if packed {
                git(root, &["repack", "-ad"])?;
            }
            for args in [
                &["diff-tree", "-r", "-M", "--diff-filter=R", "HEAD"][..],
                &["diff-tree", "-r", "-t", "--name-status", "HEAD"],
                &[
                    "diff-tree",
                    "-r",
                    "-C",
                    "--find-copies-harder",
                    "--name-status",
                    "HEAD",
                ],
                &["diff", "--dirstat=files,10", "HEAD~", "HEAD"],
                &["diff", "--dirstat=files,0,cumulative", "HEAD~..HEAD"],
                &["diff", "--dirstat-by-file=0", "HEAD~", "HEAD"],
                &["diff", "--dirstat=changes,0", "HEAD~", "HEAD"],
                &["diff", "--dirstat=lines,0", "HEAD~", "HEAD"],
                &["diff", "--dirstat=files,0", "--no-renames", "HEAD~", "HEAD"],
                &["diff", "--numstat", "--dirstat=files,0", "HEAD~", "HEAD"],
            ] {
                same(root, args)?;
            }
        }
    }
    Ok(())
}

#[test]
fn revision_masks_compose_in_argument_order() -> Result {
    let dir = history("sha1")?;
    let root = dir.path();
    for mask in ["", "--no-revs", "--revs-only", "--no-revs --revs-only"] {
        for flags in ["", "--flags", "--no-flags", "--no-flags --flags"] {
            let mut args = vec!["rev-parse", "--sq"];
            args.extend(mask.split_whitespace());
            args.extend(flags.split_whitespace());
            args.extend([
                "--foo",
                "--max-count=3",
                "-n",
                "2",
                "--branches",
                "HEAD^..HEAD",
                "--",
                "one/it's here!",
                "--bar",
            ]);
            same(root, &args)?;
        }
    }
    for args in [
        &["rev-parse", "--no-revs", "HEAD", "--", "init/main.c"][..],
        &["rev-parse", "--no-revs", "HEAD", "two/file"],
        &["rev-parse", "--no-revs", "--verify", "HEAD"],
        &[
            "rev-parse",
            "--no-revs",
            "--symbolic-full-name",
            "HEAD",
            "--",
            "p",
        ],
        &[
            "rev-parse",
            "HEAD",
            "--no-revs",
            "--all",
            "--prefix",
            "two/",
            "--",
            "file",
        ],
        &[
            "rev-parse",
            "--no-revs",
            "--sq",
            "--",
            "--flags",
            "it's here!",
        ],
        &[
            "rev-parse",
            "--revs-only",
            "--pretty",
            "--no-merges",
            "--graph",
            "HEAD",
            "--",
            "file",
        ],
        &["rev-parse", "--no-revs", "--not", "HEAD", "--", "p"],
        &["rev-parse", "--sq", "^HEAD", "HEAD", "--", "--"],
    ] {
        same(root, args)?;
    }
    Ok(())
}

#[test]
fn config_edits_match_disk_bytes_and_diagnostics() -> Result {
    let dir = tempfile::tempdir()?;
    let root = dir.path();
    git(root, &["init", "-q"])?;
    let path = root.join(".git/config");
    let mut initial = fs::read(&path)?;
    initial.extend_from_slice(b"# lead\n[multi] # header\n  k = v1\n; between\n  keep = x # keep\n  k = v.2\n[multi \"Case\"]\n k = v1\n[multi]\n k = v12\n k = v.2\n# end\n[other]\n x = a\n");
    for args in [
        &["config", "--replace-all", "multi.k", "v3"][..],
        &["config", "--replace-all", "multi.k", "x # y", "^v1"],
        &["config", "--replace-all", "multi.k", "v3", "!^v1"],
        &["config", "--replace-all", "multi.k", "v3", "absent"],
        &["config", "--replace-all", "other.new", "a b"],
        &["config", "--replace-all", "fresh.Sub.k", " x "],
        &[
            "config",
            "--fixed-value",
            "--replace-all",
            "multi.k",
            "v3",
            "v.2",
        ],
        &["config", "--replace-all", "multi.k", "bad", "["],
        &["config", "--rename-section", "multi", "multi2"],
        &[
            "config",
            "--rename-section",
            "multi.Case",
            "new.Case with dots.x",
        ],
        &["config", "--rename-section", "multi.case", "new"],
        &["config", "--rename-section", "absent", "new"],
        &["config", "--rename-section", "multi", "bad name"],
    ] {
        fs::write(&path, &initial)?;
        let expected = crate::support::git_command(root).args(args).output()?;
        let bytes = fs::read(&path)?;
        fs::write(&path, &initial)?;
        let actual = rgit(root, args)?;
        assert_eq!(
            actual.status.code(),
            expected.status.code(),
            "{args:?} {actual:?}"
        );
        assert_eq!(actual.stdout, expected.stdout, "{args:?}");
        assert_eq!(actual.stderr, expected.stderr, "{args:?}");
        assert_eq!(fs::read(&path)?, bytes, "{args:?}");
        assert!(!root.join(".git/config.lock").exists());
    }
    Ok(())
}

#[cfg(feature = "failpoints")]
#[test]
fn config_edits_fail_before_rename_and_retry_cleanly() -> Result {
    use std::process::Command;
    let dir = tempfile::tempdir()?;
    let root = dir.path();
    git(root, &["init", "-q"])?;
    let path = root.join(".git/config");
    let mut initial = fs::read(&path)?;
    initial.extend_from_slice(b"[multi]\n k = v1\n k = v2\n");
    for args in [
        ["config", "--replace-all", "multi.k", "v3"],
        ["config", "--rename-section", "multi", "multi2"],
    ] {
        fs::write(&path, &initial)?;
        let out = Command::new(env!("CARGO_BIN_EXE_rgit"))
            .current_dir(root)
            .args(args)
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", root.join("none"))
            .env("RGIT_FAILPOINT", "config.before-publish:error")
            .output()?;
        assert!(
            !out.status.success()
                && String::from_utf8_lossy(&out.stderr).contains("injected failure"),
            "{out:?}"
        );
        assert_eq!(fs::read(&path)?, initial);
        assert!(!root.join(".git/config.lock").exists());
        assert!(rgit(root, &args)?.status.success());
        assert_ne!(fs::read(&path)?, initial);
    }
    Ok(())
}

#[test]
fn patch_prefixes_follow_sides_and_option_order() -> Result {
    let dir = history("sha1")?;
    let root = dir.path();
    for args in [
        &[
            "diff",
            "--src-prefix=SRC/",
            "--dst-prefix=DST/",
            "HEAD~..HEAD",
        ][..],
        &["diff", "--no-prefix", "HEAD~..HEAD"],
        &["diff", "--no-prefix", "--src-prefix=x/", "HEAD~", "HEAD"],
        &[
            "diff",
            "--src-prefix=x/",
            "--no-prefix",
            "--dst-prefix=y/",
            "HEAD~",
            "HEAD",
        ],
        &[
            "diff",
            "--src-prefix=\tx/",
            "--dst-prefix=",
            "HEAD~",
            "HEAD",
        ],
        &[
            "diff",
            "-R",
            "--src-prefix=SRC/",
            "--dst-prefix=DST/",
            "HEAD~",
            "HEAD",
        ],
        &[
            "diff-tree",
            "-p",
            "--src-prefix=s/",
            "--dst-prefix=d/",
            "HEAD",
        ],
        &["diff-tree", "-p", "--no-prefix", "HEAD"],
        &[
            "-c",
            "diff.noPrefix=true",
            "diff",
            "--dst-prefix=y/",
            "HEAD~",
            "HEAD",
        ],
        &[
            "-c",
            "diff.noPrefix=true",
            "diff",
            "--default-prefix",
            "HEAD~",
            "HEAD",
        ],
        &[
            "-c",
            "diff.mnemonicPrefix=true",
            "diff",
            "--no-index",
            "two/file",
            "two/edited",
        ],
    ] {
        same(root, args)?;
    }
    fs::write(root.join("two/file"), "staged\n")?;
    git(root, &["add", "two/file"])?;
    fs::write(root.join("two/file"), "unstaged\n")?;
    for args in [
        &["-c", "diff.mnemonicPrefix=true", "diff"][..],
        &["-c", "diff.mnemonicPrefix=true", "diff", "--cached"],
        &[
            "-c",
            "diff.mnemonicPrefix=true",
            "diff",
            "--src-prefix=LEFT/",
            "HEAD",
        ],
        &[
            "-c",
            "diff.mnemonicPrefix=true",
            "-c",
            "diff.noprefix=1",
            "diff",
        ],
    ] {
        same(root, args)?;
    }
    Ok(())
}
