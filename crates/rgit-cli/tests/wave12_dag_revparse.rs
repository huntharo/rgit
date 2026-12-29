//! Black-box parity for `rev-parse` operands made of dots.
use crate::support::{Result, git, git_command, rgit_subprocess};
use crate::w50_read_hotspot_audit::init;
use std::fs;

/// Operands that are a range, a path or neither, by where they are read.
const OPERANDS: &[&str] = &[
    "..",
    "...",
    "HEAD..",
    "..HEAD",
    "HEAD...",
    "...HEAD",
    ".",
    "./",
    "../",
    "../..",
    "nosuch",
    "-- ..",
    "HEAD -- ..",
    ".. HEAD",
    "HEAD ..",
    "sub",
    "..sub",
    "../sub",
    "../f",
    "HEAD../",
    "HEAD..nosuch",
    "nosuch..HEAD",
    "nosuch..",
    "..nosuch",
    "nosuch...HEAD",
    "HEAD...nosuch",
    "HEAD..HEAD",
    "HEAD...HEAD",
    ".. ..",
    "... HEAD",
    "--verify ..",
    "--verify HEAD..",
    "-q --verify ..",
    "-q nosuch..HEAD",
    "-q nosuch..HEAD -- .",
    "-q --verify nosuch..HEAD",
    "-q nosuch",
    "-q HEAD..",
    "--short ..",
    "--symbolic ..",
    "--symbolic HEAD..",
    "--revs-only ..",
    "--no-revs ..",
    "--flags ..",
    "--no-flags ..",
    "--sq ..",
    "--default HEAD ..",
    "--default HEAD .. .",
    "--default HEAD",
    "--prefix sub/ ..",
    "--prefix sub/ -- ..",
    "HEAD^..",
    "..HEAD^",
    "HEAD^...HEAD",
    "HEAD^..HEAD -- ..",
    "refs/../HEAD",
    "HEAD:sub/..f",
    "^HEAD",
    "^..",
    "^...",
    "....",
    ".....",
    "HEAD....",
    "a..b..c",
    "HEAD..HEAD..HEAD",
    "HEAD . nosuch",
    ". HEAD",
];

fn worktree(hash: &str) -> Result<tempfile::TempDir> {
    let dir = init(hash)?;
    let root = dir.path();
    fs::create_dir(root.join("sub"))?;
    for (file, message) in [("f", "one"), ("sub/f", "two")] {
        fs::write(root.join(file), message)?;
        git(root, &["add", file])?;
        git(root, &["commit", "-qm", message])?;
    }
    git(root, &["clone", "-q", "--bare", ".", "bare.git"])?;
    Ok(dir)
}

#[test]
fn rev_parse_reads_dots_as_git_does() -> Result {
    for hash in ["sha1", "sha256"] {
        let dir = worktree(hash)?;
        let root = dir.path();
        let mut differences = Vec::new();
        for place in ["", "sub", ".git", "bare.git"] {
            let at = root.join(place);
            for operands in OPERANDS {
                let mut args = vec!["rev-parse"];
                args.extend(operands.split(' '));
                let expected = git_command(&at).args(&args).output()?;
                let actual = rgit_subprocess(&at, &args)?;
                // What is printed before a failure is part of the answer.
                if actual.status.code() != expected.status.code()
                    || actual.stdout != expected.stdout
                    || actual.stderr != expected.stderr
                {
                    differences.push(format!(
                        "[{hash} {place:?}] rev-parse {operands}\n  git:  {:?} {:?} {:?}\n  rgit: {:?} {:?} {:?}",
                        expected.status.code(),
                        String::from_utf8_lossy(&expected.stdout),
                        String::from_utf8_lossy(&expected.stderr),
                        actual.status.code(),
                        String::from_utf8_lossy(&actual.stdout),
                        String::from_utf8_lossy(&actual.stderr),
                    ));
                }
            }
        }
        assert!(
            differences.is_empty(),
            "{} differences\n{}",
            differences.len(),
            differences.join("\n")
        );
    }
    Ok(())
}

/// The parent directory is a path. Nothing about it is an error.
#[test]
fn rev_parse_of_the_parent_directory_succeeds() -> Result {
    let dir = worktree("sha1")?;
    for place in ["", "sub", ".git", "bare.git"] {
        let out = rgit_subprocess(&dir.path().join(place), &["rev-parse", ".."])?;
        assert_eq!(out.status.code(), Some(0), "{place}: {out:?}");
        assert_eq!(out.stdout, b"..\n", "{place}");
        assert!(out.stderr.is_empty(), "{place}: {out:?}");
    }
    Ok(())
}
