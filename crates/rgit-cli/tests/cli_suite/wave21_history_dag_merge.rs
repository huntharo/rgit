//! Byte parity across an annotated range longer than one worker batch.
use crate::support::{Result, git, git_command, rgit_subprocess};
use std::{io::Write, process::Stdio};

#[test]
fn packed_history_pages_match_git() -> Result {
    for hash in ["sha1", "sha256"] {
        let dir = tempfile::tempdir()?;
        let root = dir.path();
        git(root, &["init", "-qb", "main", "--object-format", hash])?;
        let mut data = Vec::new();
        for i in 1..=640 {
            writeln!(
                data,
                "commit refs/heads/main\nmark :{i}\ncommitter Author <a@a> {} +0000\ndata 1\nx",
                1700000000 + i
            )?;
            if i == 1 {
                writeln!(
                    data,
                    "M 100644 inline lib/old\ndata 1\nx\nM 100644 inline other/file\ndata 1\ny"
                )?;
            } else if i > 2 {
                writeln!(data, "merge :1")?;
            }
            writeln!(
                data,
                "M 100644 inline lib/hot\ndata {}\n{i}\n",
                i.to_string().len()
            )?;
        }
        let mut child = git_command(root)
            .args(["fast-import", "--quiet"])
            .stdin(Stdio::piped())
            .spawn()?;
        child.stdin.take().ok_or("stdin")?.write_all(&data)?;
        assert!(child.wait()?.success());
        git(root, &["tag", "-am", "from", "v1", "HEAD~78"])?;
        git(root, &["tag", "-am", "to", "v2", "HEAD"])?;
        git(root, &["repack", "-adq"])?;
        git(
            root,
            &["commit-graph", "write", "--reachable", "--changed-paths"],
        )?;
        let compare = |args: &[&str]| -> Result {
            let expected = git(root, args)?;
            let actual = rgit_subprocess(root, args)?;
            assert!(actual.status.success(), "{args:?} {actual:?}");
            assert_eq!(actual.stdout, expected.stdout, "{hash} {args:?}");
            Ok(())
        };
        compare(&[
            "log",
            "--raw",
            "--no-abbrev",
            "--no-renames",
            "-c",
            "--merges",
            "v1..v2",
        ])?;
        compare(&["log", "--oneline", "--no-abbrev", "-5"])?;
        compare(&["log", "-n", "50", "--", "lib/hot"])?;
        compare(&["log", "--date-order", "-20", "--oneline"])?;
        compare(&["rev-list", "--first-parent", "-50", "HEAD"])?;
        compare(&["rev-list", "--no-renames", "--no-abbrev", "-10", "HEAD"])?;
        compare(&["rev-list", "--count", "--all"])?;
        compare(&["rev-list", "v2", "v2", "^v1", "^v1"])?;
        compare(&["merge-base", "HEAD^1", "HEAD^2"])?;
        if git_command(root)
            .args(["last-modified", "-h"])
            .output()?
            .stdout
            .windows(13)
            .any(|w| w == b"last-modified")
        {
            compare(&["last-modified", "-r", "-z", "HEAD"])?;
            compare(&[
                "last-modified",
                "-z",
                "-t",
                "--max-depth=0",
                "HEAD",
                "--",
                "lib/",
            ])?;
        }
    }
    Ok(())
}
