//! Black-box replay of the Wave 9 cli_diff_fuzz signatures on local histories.
use crate::support::{Result, fixture, git, git_command, rgit, same};
use std::{fs, path::Path};

fn history(hash: &str) -> Result<tempfile::TempDir> {
    let dir = fixture(hash)?;
    let root = dir.path();
    fs::create_dir(root.join("sub"))?;
    for i in 1..=4 {
        fs::write(root.join("sub/file"), format!("line {i}\n"))?;
        git(root, &["add", "sub/file"])?;
        git(root, &["commit", "-qm", &format!("change {i}")])?;
    }
    Ok(dir)
}

fn oid(root: &Path, name: &str) -> Result<String> {
    Ok(String::from_utf8(git(root, &["rev-parse", name])?.stdout)?
        .trim()
        .to_owned())
}

#[test]
fn all_31_corpus_clusters() -> Result {
    for hash in ["sha1", "sha256"] {
        let dir = history(hash)?;
        let root = dir.path();
        let head = oid(root, "HEAD")?;
        let older = oid(root, "HEAD~3")?;
        let range = format!("{older}..{head}");
        let back = format!("{head}..{older}");
        let zero = "0".repeat(head.len());
        // Cluster numbers follow corpus-summary.json filtered to cli_diff_fuzz.
        let cases: [&[&str]; 31] = [
            &["describe", "--always", "--abbrev=-1"],
            &["rev-parse", "--short=-1", "HEAD"],
            &["rev-list", "-n", "-1", "HEAD"],
            &["rev-list", "--skip=-10", "HEAD"],
            &["diff", "--abbrev=-2", "--skip=-1", "--skip=-1", &range],
            &["rev-list", ".."],
            &["log", "--skip=-3"],
            &["log", "--max-count=-5"],
            &["diff", "--skip=-1", "--", "-", "-"],
            &["rev-parse", "--", ".."],
            &["show", &range],
            &["show", "-1", "--", "--skip=-1"],
            &["diff", "--format=%(", "--format=%%", &range],
            &["log", "--skip=-1", "...", "-1", "..."],
            &["show", "..."],
            &["rev-parse", "--", &range, "--", "0"],
            &["log", ""],
            &["log", "..", &range],
            &["describe", "--abbrev=-2"],
            &["rev-parse", "--", "nonexistent/path", "--format=%%"],
            &["rev-parse", "--"],
            &["rev-list", "..", "..."],
            &["log", "...", ""],
            &["log", "", "..", "...", "--"],
            &["diff", "..", "--"],
            &["show", "-n", &zero, &range],
            &["rev-parse", "--", "-", "0", "--format=%("],
            &["rev-parse", "--", &zero, "", "--"],
            &["show", "--format=%(", "--format=%("],
            &["rev-parse", "--", "--bogus"],
            &["rev-parse", "--", "-1", "---", "-"],
        ];
        for (i, args) in cases.iter().enumerate() {
            eprintln!("{hash} cluster {}", i + 1);
            same(root, args)?;
        }
        for args in [
            &["log", &range, "...", "--abbrev=-2"][..],
            &["rev-list", "...", "--abbrev=-2"],
            &["log", &range, "..", ".."],
            &["diff", "--skip=-1", "--"],
            &["diff", "--skip=-1"],
            &["rev-parse", "--format=%(", ".."],
            &["rev-parse", "-", &range, ".."],
            &["show", &back],
            &["show", &range, "--format=%%"],
            &["show", &range, "-1", "--"],
            &["show", "-1", "--", "99999999999999999999", "--bogus"],
            &["diff", &back, "--format=%("],
            &["log", "--skip=-1", "--format=%("],
            &["rev-list", "--skip=-1", "..."],
            &["show", "--format=%(", "..."],
            &["rev-parse", "--", "..."],
            &["rev-parse", "--", &head],
            &["rev-parse", "--", &zero],
            &["diff", "--abbrev=-2", "--skip=-1", "--skip=-1"],
            &[
                "rev-parse",
                "--",
                "nonexistent/path",
                "--format=%%",
                "nonexistent/path",
            ],
        ] {
            same(root, args)?;
        }

        // A clean merge has no combined patch, but still emits the separator
        // after the literal template (the newline mismatch in cluster 29).
        git(root, &["checkout", "-qb", "side", "HEAD~2"])?;
        fs::write(root.join("side"), "independent\n")?;
        git(root, &["add", "side"])?;
        git(root, &["commit", "-qm", "side"])?;
        git(root, &["checkout", "-q", "main"])?;
        git(root, &["merge", "-qm", "merged", "side"])?;
        same(root, cases[28])?;
        same(root, &["show", "-1"])?;
        // A checkout reflog makes "-" resolvable by switch, but it must
        // remain an invalid revision for these read-only commands.
        for cmd in ["log", "show", "rev-list", "diff", "ls-tree", "describe"] {
            same(root, &[cmd, "-"])?;
        }
    }
    Ok(())
}

#[test]
fn empty_revisions_and_parent_paths() -> Result {
    for hash in ["sha1", "sha256"] {
        let dir = history(hash)?;
        let root = dir.path();
        for cmd in ["log", "rev-list", "diff", "show", "rev-parse"] {
            for args in [&[cmd, ""][..], &[cmd, "", "--"]] {
                let expected = git_command(root).env("LC_ALL", "C").args(args).output()?;
                let actual = rgit(root, args)?;
                assert_eq!(expected.status.code(), Some(128));
                assert_eq!(actual.status.code(), expected.status.code(), "{args:?}");
                assert_eq!(actual.stdout, expected.stdout, "{args:?}");
                assert_eq!(actual.stderr, expected.stderr, "{args:?}");
            }
            same(root, &[cmd, ".."])?;
            same(root, &[cmd, "HEAD", "--", ".."])?;
            same(&root.join("sub"), &[cmd, "HEAD", "--", ".."])?;
            same(root, &[cmd, "..."])?;
        }
        for cmd in ["log", "rev-list", "show"] {
            same(root, &[cmd, "..", "--"])?;
        }
    }
    Ok(())
}

#[test]
fn signed_values_and_explicit_show_walks() -> Result {
    for hash in ["sha1", "sha256"] {
        let dir = history(hash)?;
        let root = dir.path();
        git(root, &["config", "core.abbrev", "11"])?;
        for cmd in ["log", "rev-list", "show", "diff"] {
            for args in [
                &[cmd, "-n", "-1", "HEAD"][..],
                &[cmd, "--max-count", "-5", "HEAD"],
                &[cmd, "--max-count=-5", "HEAD"],
                &[cmd, "--skip", "-1", "HEAD"],
                &[cmd, "--skip=-3", "HEAD"],
                &[cmd, "--abbrev=-1", "HEAD~2..HEAD"],
                &[cmd, "--abbrev", "-2", "HEAD"],
            ] {
                same(root, args)?;
            }
        }
        for args in [
            &["rev-parse", "--short", "-1", "HEAD"][..],
            &["log", "--max-count=-1", "-1", "--oneline"],
            &["log", "-1", "--max-count=-1", "--oneline"],
            &["describe", "--abbrev", "-1"],
            &["diff", "--max-count=-5", "HEAD~1", "HEAD"],
            &["rev-list", "--abbrev=-2", "--abbrev-commit", "HEAD"],
            &["log", "--abbrev=-1", "--oneline"],
            &["log", "--abbrev", "-2", "--oneline"],
            &["show", "-n", "2"],
            &["show", "--max-count=2", "--no-patch", "--format=%s"],
            &[
                "show",
                "-1",
                "--format=%s",
                "HEAD~2..HEAD",
                "--",
                "sub/file",
            ],
            &["show", "--skip=1", "--no-patch", "HEAD~3..HEAD"],
            &["show", "--max-count=0", "HEAD~2..HEAD"],
            &["show", "HEAD~2...HEAD"],
            &["show", "HEAD~2.."],
            &["show", "--no-patch", "HEAD~2", "HEAD"],
            &["diff", "--abbrev=-2", "HEAD~2", "HEAD"],
            &["diff", "--format=%%", "HEAD~2", "HEAD"],
        ] {
            same(root, args)?;
        }
    }
    Ok(())
}

#[test]
fn separator_order_and_masks() -> Result {
    for hash in ["sha1", "sha256"] {
        let dir = history(hash)?;
        let root = dir.path();
        for mask in [
            "--no-revs",
            "--no-flags",
            "--revs-only",
            "--flags",
            "--sq",
            "--sq-quote",
        ] {
            same(
                root,
                &["rev-parse", mask, "HEAD", "--", "HEAD", "--bogus", "", "--"],
            )?;
        }
        for args in [
            &["rev-parse", "--", "--", "HEAD", "--show-toplevel"][..],
            &["rev-parse", "HEAD~1..HEAD", "--", "HEAD~1..HEAD"],
            &["rev-parse", "..", "..."],
            &["rev-parse", "..", "--bogus"],
            &["rev-parse", "..", "HEAD~1..HEAD"],
            &[
                "rev-parse",
                "--no-flags",
                "--no-revs",
                "HEAD",
                "--",
                "--bogus",
            ],
            &["rev-parse", "--prefix", "sub/", "--", ".."],
            &["rev-parse", "--verify", "HEAD", "--", "other"],
            &["rev-parse", "--sq-quote", "--", "a'b", "!"],
        ] {
            same(root, args)?;
        }
    }
    Ok(())
}
