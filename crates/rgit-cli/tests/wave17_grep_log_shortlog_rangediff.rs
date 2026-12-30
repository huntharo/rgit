//! Wave 17 Lane 3 (PWR-1201, PWR-1203, PWR-1206, PWR-1208) CLI differential parity suite:
//! - W17-F1: BRE alternation `\|`, grouping `\( ... \)`, `\+`, `\?`, `\{n,m\}`, literal `\\|`
//!   in `grep` and `log --grep`.
//! - W17-F4: `log`/`show`/`reflog` `--oneline` + `--format` last-flag-wins precedence.
//! - W17-F5: Dot-separated relative approxidate (`--since=30.days`, `2.weeks`, `1.hour.ago`).
//! - W17-F7: `%G?` and related `%G*` signature placeholders.
//! - W17-F10: `grep` missing pathspec without `--` & post-pattern `-A`/`-B`/`-C` flag refusal.
//! - W17-F11 & W17-E: `--topo-order --all` disconnected notes root placement &
//!   `--simplify-by-decoration --oneline --all` equal-timestamp tie-break.
//! - W17-F12 & W17-D: `range-diff -s` / `--no-patch` and `--no-color` / `--color`.
//! - W17-F13: `log -L /regex/,+N:path` (plus `-N`, `/regex/,/regex/`, `/regex/`).
//! - W17-C: `shortlog -sne --all` and standard revision flags.

use std::fs;
use std::path::Path;

use crate::support::{Result, git, git_command, rgit, same};
use crate::w50_read_hotspot_audit::init;

fn commit_at(root: &Path, message: &str, timestamp: i64) -> Result {
    let date = format!("{timestamp} +0000");
    let status = git_command(root)
        .env("GIT_AUTHOR_DATE", &date)
        .env("GIT_COMMITTER_DATE", &date)
        .args(["commit", "-qm", message])
        .status()?;
    assert!(status.success(), "git commit failed for {message}");
    Ok(())
}

fn add_note_at(root: &Path, note: &str, timestamp: i64) -> Result {
    let date = format!("{timestamp} +0000");
    let status = git_command(root)
        .env("GIT_AUTHOR_DATE", &date)
        .env("GIT_COMMITTER_DATE", &date)
        .args(["notes", "add", "-m", note, "HEAD"])
        .status()?;
    assert!(status.success(), "git notes add failed");
    Ok(())
}

fn same_status(root: &Path, args: &[&str]) -> Result {
    let expected = git_command(root).args(args).output()?;
    let actual = rgit(root, args)?;
    assert_eq!(
        actual.status.code(),
        expected.status.code(),
        "{args:?}\ngit  stderr: {}\nrgit stderr: {}",
        String::from_utf8_lossy(&expected.stderr),
        String::from_utf8_lossy(&actual.stderr)
    );
    Ok(())
}

#[test]
fn w17_f1_bre_alternation_in_grep_and_log_grep() -> Result {
    let dir = init("sha1")?;
    let root = dir.path();
    fs::create_dir_all(root.join("src"))?;
    fs::write(
        root.join("src/lib.rs"),
        "alpha\nbeta\ngamma\na|b\na\\|b\naaa\nab\nb\na^b\na$b\n*star\n",
    )?;
    git(root, &["add", "."])?;
    commit_at(root, "feat: add sample", 1_700_000_000)?;
    fs::write(root.join("src/more.rs"), "delta\n")?;
    git(root, &["add", "."])?;
    commit_at(root, "chore: add more", 1_700_000_100)?;
    fs::write(root.join("src/fix.rs"), "epsilon\n")?;
    git(root, &["add", "."])?;
    commit_at(root, "fix: patch bug", 1_700_000_200)?;

    for pattern in [
        r"alpha\|beta",
        r"\(alpha\|gamma\)",
        r"a\\|b",
        r"a|b",
        r"a\+",
        r"a\?b",
        r"^alpha\|^beta",
        r"a^b",
        r"a$b",
        r"*star",
        r"a\{2,3\}",
    ] {
        same(root, &["grep", "-n", pattern])?;
    }
    #[cfg(not(target_os = "macos"))]
    same(root, &["grep", "-n", r"beta$\|gamma$"])?;

    same(root, &["grep", "-ni", r"ALPHA\|BETA"])?;
    same(root, &["grep", "-nw", r"alpha\|beta"])?;
    same(root, &["grep", "-n", "-e", r"alpha\|beta", "--", "src/"])?;
    same(root, &["log", "--oneline", r"--grep=feat\|chore"])?;
    same(root, &["log", "--oneline", r"--grep=\(feat\|fix\)"])?;
    same(root, &["log", "--oneline", "-i", r"--grep=FEAT\|CHORE"])?;

    // Unbalanced grouping fails closed with exit 128 matching Git.
    for invalid in [r"\(alpha\|beta", r"alpha\|beta\)"] {
        let out = rgit(root, &["grep", "-n", invalid])?;
        assert_eq!(out.status.code(), Some(128), "invalid BRE {invalid}");
        same_status(root, &["grep", "-n", invalid])?;
    }
    Ok(())
}

#[test]
fn w17_f4_f5_f7_oneline_format_approxidate_and_signature_placeholders() -> Result {
    let dir = init("sha1")?;
    let root = dir.path();
    fs::write(root.join("a.txt"), "one\n")?;
    git(root, &["add", "a.txt"])?;
    commit_at(root, "first commit", 1_700_000_000)?;
    fs::write(root.join("b.txt"), "two\n")?;
    git(root, &["add", "b.txt"])?;
    commit_at(root, "second commit", 1_700_000_500)?;

    // W17-F4: last-flag-wins precedence for --oneline and --format/--pretty
    same(root, &["log", "--oneline", "-5", "--format=%s"])?;
    same(root, &["log", "--format=%s", "-5", "--oneline"])?;
    same(root, &["log", "--oneline", "--format=oneline"])?;
    same(root, &["log", "--format=oneline"])?;
    same(root, &["show", "--oneline", "-s", "--format=%s"])?;
    same(root, &["show", "--format=%s", "-s", "--oneline"])?;
    same(root, &["reflog", "--oneline", "-2", "--format=%gs"])?;
    same(root, &["reflog", "--format=%gs", "-2", "--oneline"])?;

    // W17-F5: dot-separated relative approxidate
    for expr in ["30.days", "2.weeks", "1.hour.ago", "30.days.ago", "7.days"] {
        same(
            root,
            &["rev-list", "--count", &format!("--since={expr}"), "HEAD"],
        )?;
        same(root, &["log", &format!("--since={expr}"), "--oneline"])?;
    }

    // W17-F7: %G? and %G* placeholders on unsigned commits
    same(root, &["log", "--format=%h %G? %s", "-n", "2"])?;
    same(
        root,
        &[
            "log",
            "-n",
            "2",
            "--format=q:%G?|G:%GG|S:%GS|K:%GK|F:%GF|P:%GP|T:%GT|end",
        ],
    )?;
    Ok(())
}

#[test]
fn w17_f10_grep_missing_pathspec_and_post_pattern_flags() -> Result {
    let dir = init("sha1")?;
    let root = dir.path();
    fs::create_dir_all(root.join("src"))?;
    fs::write(
        root.join("src/lib.rs"),
        "line1\npub fn alpha() {\n    1\n}\nline5\n",
    )?;
    git(root, &["add", "."])?;
    commit_at(root, "initial", 1_700_000_000)?;

    same(&root.join("src"), &["grep", "alpha", "../src/lib.rs"])?;
    same(root, &["grep", "--no-index", "alpha", "src/"])?;
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink("src", root.join("alias"))?;
        for args in [
            &["grep", "alpha", "alias/lib.rs"][..],
            &["grep", "--no-index", "alpha", "alias/lib.rs"],
        ] {
            let out = rgit(root, args)?;
            assert_eq!(out.status.code(), Some(128), "{out:?}");
            let error = String::from_utf8(out.stderr)?;
            assert!(!error.contains("no such path") && !error.contains("unknown revision"));
        }
    }
    // Missing pathspec without `--` fails with rc=128 matching Git.
    same_status(
        root,
        &["grep", "-n", "alpha", "nonexistent_dir/", "src/lib.rs"],
    )?;
    same_status(root, &["grep", "-n", "alpha", "nonexistent_dir/"])?;
    same_status(
        root,
        &[
            "grep",
            "-n",
            "--no-index",
            "alpha",
            "nonexistent_dir/",
            "src/lib.rs",
        ],
    )?;

    // Missing pathspec WITH `--` succeeds / returns normal match status.
    same(
        root,
        &[
            "grep",
            "-n",
            "alpha",
            "--",
            "nonexistent_dir/",
            "src/lib.rs",
        ],
    )?;
    same(
        root,
        &[
            "grep",
            "-n",
            "--no-index",
            "alpha",
            "--",
            "nonexistent_dir/",
            "src/lib.rs",
        ],
    )?;

    // Post-pattern flags (-A25, -B2, -C2) fail closed with rc=128 matching Git.
    for args in [
        &["grep", "-n", "alpha", "-A25", "--", "src/"][..],
        &["grep", "-n", "alpha", "-A25", "src/"][..],
        &["grep", "-n", "alpha", "-B2", "--", "src/"][..],
        &["grep", "-n", "alpha", "-C2", "--", "src/"][..],
    ] {
        same_status(root, args)?;
        let out = rgit(root, args)?;
        assert_eq!(out.status.code(), Some(128), "{args:?}");
    }

    // With `-e`, flags after `-e <pattern>` are still before non-option args and succeed.
    same(root, &["grep", "-n", "-e", "alpha", "-A2", "--", "src/"])?;
    same(root, &["grep", "-n", "-e", "alpha", "-B1", "--", "src/"])?;
    same(root, &["grep", "-n", "-e", "alpha", "-C1", "--", "src/"])?;
    Ok(())
}

#[test]
fn w17_f11_e_c_topo_notes_simplify_tie_breaks_and_shortlog_all() -> Result {
    let dir = init("sha1")?;
    let root = dir.path();
    fs::write(root.join("base.txt"), "base\n")?;
    git(root, &["add", "."])?;
    commit_at(root, "root", 1_700_000_000)?;

    git(root, &["checkout", "-qb", "topic"])?;
    fs::write(root.join("topic.txt"), "topic\n")?;
    git(root, &["add", "."])?;
    commit_at(root, "topic tip", 1_700_001_000)?;

    git(root, &["checkout", "-q", "main"])?;
    fs::write(root.join("main.txt"), "main\n")?;
    git(root, &["add", "."])?;
    commit_at(root, "main tip", 1_700_001_000)?;

    // W17-E: simplify-by-decoration --oneline --all equal-timestamp tie-break
    same(
        root,
        &["log", "--simplify-by-decoration", "--oneline", "--all"],
    )?;
    same(root, &["log", "--topo-order", "--oneline", "--all"])?;

    // W17-F11: disconnected notes root across equal, older, and newer timestamps
    for note_ts in [1_700_001_000, 1_700_000_500, 1_700_002_000] {
        let _ = git(root, &["update-ref", "-d", "refs/notes/commits"]);
        add_note_at(root, "note", note_ts)?;
        for with_graph in [false, true] {
            if with_graph {
                git(root, &["commit-graph", "write", "--reachable"])?;
            }
            same(root, &["log", "--topo-order", "--oneline", "--all"])?;
            same(
                root,
                &["log", "--simplify-by-decoration", "--oneline", "--all"],
            )?;
        }
        let _ = fs::remove_file(root.join(".git/objects/info/commit-graph"));
    }

    // W17-C: shortlog --all and standard revision flags
    same(root, &["shortlog", "-sne", "--all"])?;
    same(root, &["shortlog", "-s", "--branches"])?;
    same(root, &["shortlog", "-sne", "--all", "--no-merges"])?;
    same(root, &["shortlog", "-sne", "--all", "--since=30.days"])?;
    Ok(())
}

#[test]
fn w17_f12_d_range_diff_no_patch_and_color() -> Result {
    let dir = init("sha1")?;
    let root = dir.path();
    fs::write(root.join("a.txt"), "1\n2\n3\n4\n5\n6\n7\n8\n9\n10\n")?;
    git(root, &["add", "a.txt"])?;
    commit_at(root, "base", 1_700_000_000)?;

    git(root, &["checkout", "-qb", "v1"])?;
    fs::write(root.join("a.txt"), "1\n2\n3-v1\n4\n5\n6\n7\n8\n9\n10\n")?;
    git(root, &["add", "a.txt"])?;
    commit_at(root, "change line 3", 1_700_000_100)?;

    git(root, &["checkout", "-qb", "v2", "main"])?;
    fs::write(root.join("a.txt"), "1\n2\n3-v2\n4\n5\n6\n7\n8\n9\n10\n")?;
    git(root, &["add", "a.txt"])?;
    commit_at(root, "change line 3", 1_700_000_200)?;

    for flags in [
        &[][..],
        &["-s"][..],
        &["--no-patch"][..],
        &["-p"][..],
        &["--no-color"][..],
        &["--color"][..],
        &["--color=always"][..],
        &["--color=never"][..],
        &["-s", "--color=always"][..],
    ] {
        let mut args = vec!["range-diff"];
        args.extend_from_slice(flags);
        args.extend_from_slice(&["main..v1", "main..v2"]);
        same(root, &args)?;
    }

    // Also test =, <, > status lines with --color and -s.
    git(root, &["checkout", "-qb", "v3", "main"])?;
    fs::write(root.join("a.txt"), "1\n2\n3-v1\n4\n5\n6\n7\n8\n9\n10\n")?;
    git(root, &["add", "a.txt"])?;
    commit_at(root, "change line 3", 1_700_000_300)?;
    fs::write(root.join("extra.txt"), "extra\n")?;
    git(root, &["add", "extra.txt"])?;
    commit_at(root, "added commit", 1_700_000_400)?;

    for flags in [&["-s"][..], &["--no-color"][..], &["--color"][..]] {
        let mut args1 = vec!["range-diff"];
        args1.extend_from_slice(flags);
        args1.extend_from_slice(&["main..v1", "main..v3"]);
        same(root, &args1)?;

        let mut args2 = vec!["range-diff"];
        args2.extend_from_slice(flags);
        args2.extend_from_slice(&["main..v3", "main..v1"]);
        same(root, &args2)?;
    }
    Ok(())
}

#[test]
fn w17_f13_log_line_trace_regex_anchors() -> Result {
    let dir = init("sha1")?;
    let root = dir.path();
    fs::create_dir_all(root.join("src"))?;
    fs::write(
        root.join("src/lib.rs"),
        "line1\npub fn alpha() {\n    let x = 1;\n    let y = 2;\n}\nline6\ntype: T\nend: T\n",
    )?;
    git(root, &["add", "."])?;
    commit_at(root, "initial", 1_700_000_000)?;
    fs::write(
        root.join("src/lib.rs"),
        "line1\npub fn alpha() {\n    let x = 42;\n    let y = 2;\n}\nline6\ntype: T\nend: T\n",
    )?;
    git(root, &["add", "."])?;
    commit_at(root, "bump x", 1_700_000_100)?;

    for spec in [
        "/[[:digit:]]/,+1:src/lib.rs",
        "/^type:/,+2:src/lib.rs",
        "1,/^end:/:src/lib.rs",
        "/^type:/,/^end:/:src/lib.rs",
        "/pub fn alpha/,+3:src/lib.rs",
        "/let y/,-2:src/lib.rs",
        "/pub fn alpha/,/}/:src/lib.rs",
        "/pub fn alpha/:src/lib.rs",
        r"/alpha\|beta/,+2:src/lib.rs",
    ] {
        same(root, &["log", "-L", spec])?;
    }

    // Non-matching regex and empty +0 range fail closed with exit 128.
    same_status(root, &["log", "-L", "/does_not_exist/,+2:src/lib.rs"])?;
    same_status(root, &["log", "-L", "/pub fn alpha/,+0:src/lib.rs"])?;
    Ok(())
}
