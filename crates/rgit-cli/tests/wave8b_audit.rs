//! Black-box C Git oracles for the metadata indexes and scripting queries.
#![forbid(unsafe_code)]

#[allow(unused_imports)]
use crate::support;

use std::fs;

use support::{Result, fixture, git, git_command, rgit, same};

#[test]
fn mixed_literal_and_wildcard_precedence_matches_git() -> Result {
    let fixture = fixture("sha1")?;
    let root = fixture.path();
    fs::create_dir_all(root.join("nested/blocked"))?;
    fs::write(root.join(".git/info/exclude"), b"*\n!/nested/\n")?;
    fs::write(
        root.join(".gitignore"),
        b"\xef\xbb\xbf!*.keep\r\n*.log\n!/root.log\nroot.*\n!root.log\nonly-dir/\nblocked/\n!blocked/file\n",
    )?;
    fs::write(
        root.join("nested/.gitignore"),
        b"!*.log\n/file.log\n!file.log\nfile.*\n",
    )?;
    same(
        root,
        &[
            "check-ignore",
            "-v",
            "-n",
            "--no-index",
            "--",
            "root.log",
            "nested/root.log",
            "nested/file.log",
            "nested/blocked/file",
            "only-dir",
            "only-dir/",
        ],
    )?;

    fs::write(
        root.join(".git/info/attributes"),
        b"[attr]base -text custom=info\nroot.log final=info\n",
    )?;
    fs::write(
        root.join(".gitattributes"),
        b"[attr]base text custom=root\n* general\n*.log base common=glob\n/root.log common=literal\nroot.* common=later\nonly-dir/ directory\n",
    )?;
    fs::write(
        root.join("nested/.gitattributes"),
        b"/file.log -general !common\nfile.* final=nested\n",
    )?;
    for path in [
        "root.log",
        "nested/root.log",
        "nested/file.log",
        "only-dir",
        "only-dir/",
    ] {
        same(
            root,
            &[
                "check-attr",
                "general",
                "common",
                "custom",
                "final",
                "text",
                "directory",
                "--",
                path,
            ],
        )?;
    }
    // A missing worktree file falls back to its stage-zero blob for each query.
    git(root, &["add", "-f", ".gitattributes"])?;
    fs::remove_file(root.join(".gitattributes"))?;
    same(
        root,
        &[
            "check-attr",
            "custom",
            "text",
            "--",
            "root.log",
            "nested/file.log",
        ],
    )?;
    Ok(())
}

#[test]
fn check_attr_resolves_the_worktree_root() -> Result {
    let fixture = fixture("sha256")?;
    let root = dunce::canonicalize(fixture.path())?;
    let nested = root.join("nested");
    fs::create_dir(&nested)?;
    fs::write(
        root.join(".gitattributes"),
        b"* common=set\n. dot\n/ root\n*/ any-directory\n/nested/ directory\n",
    )?;
    fs::write(nested.join(".gitattributes"), b"* common=nested\n")?;
    let absolute = root
        .to_str()
        .ok_or("fixture path encoding")?
        .replace('\\', "/");
    let with_slash = format!("{absolute}/");
    same(
        &root,
        &[
            "check-attr",
            "common",
            "dot",
            "root",
            "directory",
            "any-directory",
            "--",
            "",
            ".",
            "./",
            "nested/.",
            &absolute,
            &with_slash,
        ],
    )?;
    same(
        &nested,
        &[
            "check-attr",
            "-a",
            "--",
            "../",
            "../.",
            "",
            ".",
            "./",
            &absolute,
            &with_slash,
        ],
    )
}

#[test]
fn rev_parse_path_format_is_positional_and_leaves_absolute_git_dir_absolute() -> Result {
    let fixture = fixture("sha1")?;
    let root = fixture.path();
    let nested = root.join("nested");
    fs::create_dir(&nested)?;
    for directory in [root, nested.as_path(), root.join(".git").as_path()] {
        same(
            directory,
            &[
                "rev-parse",
                "--path-format=relative",
                "--git-dir",
                "--git-common-dir",
                "--absolute-git-dir",
                "--path-format=absolute",
                "--git-dir",
                "--git-common-dir",
            ],
        )?;
    }
    for directory in [root, nested.as_path()] {
        same(
            directory,
            &["rev-parse", "--path-format=relative", "--show-toplevel"],
        )?;
    }
    for option in ["--path-format=unknown", "--path-format"] {
        let args = ["rev-parse", option, "--git-dir"];
        let expected = git_command(root).args(args).output()?;
        let actual = rgit(root, &args)?;
        assert_eq!(actual.status.code(), expected.status.code());
        assert_eq!(actual.stdout, expected.stdout);
        assert_eq!(actual.stderr, expected.stderr);
    }
    Ok(())
}

#[test]
fn rev_parse_reports_ambiguous_shorthand_without_changing_revision_resolution() -> Result {
    let fixture = fixture("sha1")?;
    let root = fixture.path();
    git(root, &["tag", "main"])?;
    git(root, &["commit", "--allow-empty", "-qm", "second"])?;
    for args in [
        &["rev-parse", "main"][..],
        &["rev-parse", "--verify", "main"],
        &["rev-parse", "main~0"],
        &["rev-parse", "--verify", "-q", "main"],
        &["rev-parse", "--abbrev-ref", "main"],
        &["rev-parse", "--abbrev-ref=strict", "main"],
        &["rev-parse", "--abbrev-ref=loose", "main"],
        &["rev-parse", "refs/heads/main"],
    ] {
        let expected = git_command(root).args(args).output()?;
        let actual = rgit(root, args)?;
        assert_eq!(actual.status.code(), expected.status.code(), "{args:?}");
        assert_eq!(actual.stdout, expected.stdout, "{args:?}");
        assert_eq!(actual.stderr, expected.stderr, "{args:?}");
    }
    git(root, &["config", "core.warnAmbiguousRefs", "false"])?;
    for option in ["--abbrev-ref", "--abbrev-ref=strict", "--abbrev-ref=loose"] {
        same(
            root,
            &[
                "rev-parse",
                option,
                "main",
                "refs/heads/main",
                "refs/tags/main",
            ],
        )?;
    }
    Ok(())
}
