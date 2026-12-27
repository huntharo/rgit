//! Independent C Git comparisons for committed objects and displayed fields.
use std::{fs, path::Path};

use crate::support::{Result, git, git_command, rgit};

fn compare(root: &Path, args: &[&str]) -> Result {
    let expected = git_command(root).args(args).output()?;
    let actual = rgit(root, args)?;
    assert_eq!(
        actual.status.code(),
        expected.status.code(),
        "{args:?}: {actual:?} vs {expected:?}"
    );
    assert_eq!(actual.stderr, expected.stderr, "{args:?}");
    assert_eq!(actual.stdout, expected.stdout, "{args:?}");
    Ok(())
}

#[test]
fn blame_visible_authors_dates_and_abbreviations() -> Result {
    for hash in ["sha1", "sha256"] {
        let tmp = tempfile::tempdir()?;
        let root = tmp.path();
        git(
            root,
            &[
                "init",
                "-q",
                "-b",
                "main",
                &format!("--object-format={hash}"),
            ],
        )?;
        let mut lines: Vec<_> = (1..=102).map(|n| format!("line {n}\n")).collect();
        for (idx, email, stamp) in [
            (1, "m@ex.org", "1500000000 +0230"),
            (0, "first.person@example.org", "1598540080 -0500"),
            (
                99,
                "longest.address.outside.range@example.org",
                "1700000000 +0000",
            ),
        ] {
            lines[idx] = format!("edited {idx}\n");
            fs::write(root.join("page"), lines.concat())?;
            git(root, &["add", "page"])?;
            assert!(
                git_command(root)
                    .env("GIT_AUTHOR_DATE", stamp)
                    .env("GIT_AUTHOR_EMAIL", email)
                    .args(["commit", "-qm", email])
                    .status()?
                    .success()
            );
        }
        for flags in [
            "-e",
            "-t",
            "-e -t",
            "-e -t -l",
            "-s",
            "-e -t --root",
            "-e -t -n -b",
        ] {
            for range in ["1,9", "1,25", "99,101"] {
                let mut args = vec!["blame"];
                args.extend(flags.split_whitespace());
                args.extend(["-L", range, "HEAD", "--", "page"]);
                compare(root, &args)?;
            }
        }
        for abbrev in ["core.abbrev=13", "core.abbrev=no"] {
            for range in ["1,1", "1,25"] {
                compare(
                    root,
                    &[
                        "-c", abbrev, "blame", "-e", "-t", "-L", range, "HEAD", "--", "page",
                    ],
                )?;
            }
        }
    }
    Ok(())
}

#[cfg(unix)]
#[test]
fn blame_introduced_and_renamed_symlink_in_packed_history() -> Result {
    let tmp = tempfile::tempdir()?;
    let root = tmp.path();
    git(root, &["init", "-q", "-b", "main"])?;
    git(root, &["commit", "--allow-empty", "-qm", "base"])?;
    std::os::unix::fs::symlink("missing", root.join("link"))?;
    git(root, &["add", "link"])?;
    git(root, &["commit", "-qm", "add"])?;
    git(root, &["mv", "link", "moved"])?;
    git(root, &["commit", "-qm", "rename"])?;
    git(root, &["repack", "-adq"])?;
    git(
        root,
        &["commit-graph", "write", "--reachable", "--changed-paths"],
    )?;
    for (rev, path) in [("HEAD^", "link"), ("HEAD", "moved")] {
        compare(root, &["blame", "--porcelain", rev, "--", path])?;
    }
    Ok(())
}
