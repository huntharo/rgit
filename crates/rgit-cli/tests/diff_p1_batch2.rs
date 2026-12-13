//! PWR-679. Independent examples derived from the clean-room family catalog.
//! Git sees the same files and object store, including intentionally missing blobs.
use crate::support::{Result, git, git_command, rgit};
use std::{
    fs,
    io::Write,
    path::Path,
    process::{Command, Output, Stdio},
};
use tempfile::{TempDir, tempdir};

fn base(hash: &str, data: &str) -> Result<TempDir> {
    let dir = tempdir()?;
    let root = dir.path();
    git(root, &["init", "-b", "main", "--object-format", hash])?;
    git(root, &["config", "core.autocrlf", "false"])?;
    fs::write(root.join("notes"), data)?;
    commit(root, "start")?;
    Ok(dir)
}

fn commit(root: &Path, subject: &str) -> Result {
    git(root, &["add", "-A"])?;
    git(root, &["commit", "-m", subject])?;
    Ok(())
}

fn compare(root: &Path, args: &[&str], code: i32) -> Result<Vec<u8>> {
    check(
        args,
        code,
        git_command(root).args(args).output()?,
        rgit(root, args)?,
    )
}

fn check(args: &[&str], code: i32, expected: Output, actual: Output) -> Result<Vec<u8>> {
    assert_eq!(
        expected.status.code(),
        Some(code),
        "git {args:?}: {expected:?}"
    );
    assert_eq!(
        actual.status.code(),
        Some(code),
        "rgit {args:?}: {actual:?}"
    );
    assert_eq!(actual.stderr, expected.stderr, "{args:?}");
    assert!(
        actual.stdout == expected.stdout,
        "{args:?}\ngit {:?}\nrgit {:?}",
        String::from_utf8_lossy(&expected.stdout),
        String::from_utf8_lossy(&actual.stdout)
    );
    Ok(actual.stdout)
}

fn feed(cmd: &mut Command, input: &[u8]) -> Result<Output> {
    let mut child = cmd
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    child
        .stdin
        .take()
        .ok_or("missing piped stdin")?
        .write_all(input)?;
    Ok(child.wait_with_output()?)
}

fn stream(root: &Path, args: &[&str], input: &[u8]) -> Result<Vec<u8>> {
    let mut actual = Command::new(env!("CARGO_BIN_EXE_rgit"));
    actual
        .current_dir(root)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", root.join("no-global-config"));
    check(
        args,
        0,
        feed(git_command(root).args(args), input)?,
        feed(actual.args(args), input)?,
    )
}

// upstream=t4044
#[test]
fn unique_blob_prefixes() -> Result {
    // Birthday search over the blob encoding of "line N\n", independently for each hash.
    for (hash, a, b) in [("sha1", 23866, 30513), ("sha256", 5869, 9029)] {
        let dir = base(hash, &format!("line {a}\n"))?;
        let root = dir.path();
        fs::write(root.join("notes"), format!("line {b}\n"))?;
        git(root, &["add", "notes"])?;
        let old = git(root, &["rev-parse", "HEAD:notes"])?.stdout;
        let new = git(root, &["rev-parse", ":notes"])?.stdout;
        assert_eq!(old[..7], new[..7]);
        assert_ne!(old, new);
        compare(root, &["diff", "--cached"], 0)?;
        compare(root, &["diff", "--raw", "--cached", "--abbrev=5"], 0)?;
        compare(root, &["diff-index", "--cached", "--abbrev=7", "HEAD"], 0)?;
    }
    Ok(())
}

fn files(before: &str, after: &str) -> Result<TempDir> {
    let dir = tempdir()?;
    fs::write(dir.path().join("before"), before)?;
    fs::write(dir.path().join("after"), after)?;
    Ok(dir)
}

// upstream=t4050
#[test]
fn histogram_repeated_lines() -> Result {
    let dir = files("red\n.\n.\nblue\n.\n.\n", "blue\n.\n.\nred\n.\n.\n")?;
    for flag in ["--histogram", "--diff-algorithm=histogram"] {
        compare(
            dir.path(),
            &["diff", "--no-index", flag, "before", "after"],
            1,
        )?;
    }
    Ok(())
}

// upstream=t4052
#[test]
fn stat_shortens_paths_and_counts_hidden_rows() -> Result {
    let dir = base("sha1", "old\n")?;
    let root = dir.path();
    fs::create_dir(root.join("chapters"))?;
    for file in ["notes", "chapters/first.txt", "chapters/lengthy-title.txt"] {
        fs::write(root.join(file), "one\ntwo\n")?;
    }
    git(root, &["add", "-A"])?;
    for flags in [
        &["--stat", "--stat-name-width=14"][..],
        &["--stat=40,14,2"],
        &["--stat", "--stat-count=1"],
    ] {
        compare(root, &[&["diff", "--cached"][..], flags].concat(), 0)?;
    }
    Ok(())
}

// upstream=t4052
#[test]
fn stat_bars_share_one_scale() -> Result {
    let dir = base("sha1", &"old\n".repeat(10))?;
    let root = dir.path();
    fs::write(root.join("notes"), "new\n".repeat(30))?;
    fs::write(root.join("appendix"), "many\n".repeat(100))?;
    fs::write(root.join("preface"), "short\n")?;
    git(root, &["add", "-A"])?;
    compare(
        root,
        &["diff", "--cached", "--stat", "--stat-graph-width=10"],
        0,
    )?;
    compare(root, &["diff", "--cached", "--stat=30"], 0)?;
    Ok(())
}

// upstream=t4053
#[test]
fn standalone_reverse_and_stat_patch() -> Result {
    let dir = files("first\n", "second\nthird\n")?;
    for flags in [
        &["-R"][..],
        &["-R", "--numstat"],
        &["--stat", "-p"],
        &["-z", "--numstat"],
        &["--name-status"],
    ] {
        compare(
            dir.path(),
            &[&["diff", "--no-index"][..], flags, &["before", "after"]].concat(),
            1,
        )?;
    }
    compare(
        dir.path(),
        &["diff", "--no-index", "--exit-code", "before", "before"],
        0,
    )?;
    Ok(())
}

// upstream=t4054
#[test]
fn raw_tree_does_not_need_missing_blob() -> Result {
    let dir = base("sha1", "body\n")?;
    let root = dir.path();
    let input = format!("100644 blob {}\tnotes\n", "ab".repeat(20));
    let tree = feed(
        git_command(root).args(["mktree", "--missing"]),
        input.as_bytes(),
    )?;
    assert!(tree.status.success());
    let id = String::from_utf8(tree.stdout)?;
    compare(root, &["diff-index", "--cached", id.trim()], 0)?;
    for (a, b) in [("HEAD", id.trim()), (id.trim(), "HEAD")] {
        compare(root, &["diff-tree", a, b], 0)?;
        compare(root, &["diff-tree", "-R", a, b], 0)?;
        let args = ["diff-tree", "-p", a, b];
        for output in [git_command(root).args(args).output()?, rgit(root, &args)?] {
            assert_eq!(output.status.code(), Some(128), "{output:?}");
            assert!(!output.stderr.is_empty());
        }
    }
    Ok(())
}

// upstream=t4056
#[test]
fn diff_order_then_rotate_or_skip() -> Result {
    let dir = base("sha1", "a\n")?;
    let root = dir.path();
    fs::create_dir(root.join("docs"))?;
    for file in ["one.txt", "two.rs", "docs/index", "notes"] {
        fs::write(root.join(file), "changed\n")?;
    }
    git(root, &["add", "-A"])?;
    fs::write(root.join("order"), "# source first\n*.rs\ndocs\n")?;
    compare(root, &["diff", "--cached", "-Oorder", "--name-only"], 0)?;
    compare(
        root,
        &["diff", "--cached", "-O", "order", "--rotate-to=docs/index"],
        0,
    )?;
    compare(
        root,
        &[
            "diff",
            "--cached",
            "--skip-to=one.txt",
            "--name-status",
            "-z",
        ],
        0,
    )?;
    compare(root, &["diff", "--cached", "--skip-to=missing"], 128)?;
    Ok(())
}

fn branches() -> Result<TempDir> {
    let dir = base("sha1", "base\n")?;
    let root = dir.path();
    git(root, &["branch", "side"])?;
    fs::write(root.join("notes"), "left\n")?;
    fs::write(root.join("ours"), "unchanged\n")?;
    commit(root, "first side")?;
    git(root, &["checkout", "side"])?;
    fs::write(root.join("notes"), "right\n")?;
    fs::write(root.join("theirs"), "unchanged\n")?;
    commit(root, "second side")?;
    git(root, &["checkout", "main"])?;
    Ok(dir)
}

fn resolved() -> Result<TempDir> {
    let dir = branches()?;
    let root = dir.path();
    let conflict = git_command(root).args(["merge", "side"]).output()?;
    assert_eq!(conflict.status.code(), Some(1));
    fs::write(root.join("notes"), "resolved\n")?;
    fs::write(root.join("extra"), "added in merge\n")?;
    commit(root, "resolve")?;
    Ok(dir)
}

// upstream=t4057
#[test]
fn combined_paths_intersect_all_parents() -> Result {
    let dir = resolved()?;
    for flag in ["-c", "--cc"] {
        let names = compare(
            dir.path(),
            &["diff", flag, "--name-only", "HEAD", "HEAD^", "HEAD^2"],
            0,
        )?;
        assert_eq!(names, b"extra\nnotes\n");
    }
    Ok(())
}

// upstream=t4058
#[test]
fn duplicate_blobs_remain_distinct_rename_sources() -> Result {
    let dir = base("sha1", "same\n")?;
    let root = dir.path();
    fs::copy(root.join("notes"), root.join("twin"))?;
    commit(root, "duplicate")?;
    git(root, &["mv", "notes", "alpha"])?;
    git(root, &["mv", "twin", "beta"])?;
    commit(root, "move both")?;
    for flag in ["-M", "--raw"] {
        compare(
            root,
            &["diff-tree", "-r", flag, "--no-abbrev", "HEAD^", "HEAD"],
            0,
        )?;
    }
    Ok(())
}

// upstream=t4058
#[test]
fn duplicate_tree_records_preserve_occurrence_order() -> Result {
    let dir = base("sha1", "alpha\n")?;
    let root = dir.path();
    let row = git(root, &["cat-file", "tree", "HEAD^{tree}"])?.stdout;
    fs::write(root.join("notes"), "beta\n")?;
    commit(root, "update")?;
    let other = git(root, &["cat-file", "tree", "HEAD^{tree}"])?.stdout;
    let malformed = [row.as_slice(), other.as_slice(), row.as_slice()].concat();
    let literal = feed(
        git_command(root).args(["hash-object", "--literally", "-w", "--stdin", "-t", "tree"]),
        &malformed,
    )?;
    assert!(literal.status.success());
    let id = String::from_utf8(literal.stdout)?;
    for (left, right) in [("HEAD^", id.trim()), (id.trim(), "HEAD^")] {
        for flag in ["--raw", "-M"] {
            let output = compare(
                root,
                &["diff-tree", "-r", "--no-abbrev", flag, left, right],
                0,
            )?;
            assert_eq!(output.iter().filter(|b| **b == b'\n').count(), 2);
        }
    }
    Ok(())
}

// upstream=t4061
#[test]
fn indent_controls_across_plumbing() -> Result {
    let dir = base("sha1", "top\n\nend\n")?;
    let root = dir.path();
    fs::write(root.join("notes"), "top\n\nblock\n\nend\n")?;
    for flag in ["--indent-heuristic", "--no-indent-heuristic"] {
        compare(root, &["diff", flag, "--", "notes"], 0)?;
        compare(root, &["diff-files", flag, "-p", "--", "notes"], 0)?;
        compare(root, &["diff-index", flag, "-p", "HEAD", "--", "notes"], 0)?;
    }
    commit(root, "insert block")?;
    compare(
        root,
        &["diff-tree", "-p", "--indent-heuristic", "HEAD^", "HEAD"],
        0,
    )?;
    Ok(())
}

// upstream=t4065
#[test]
fn anchored_prefers_requested_unique_line() -> Result {
    let dir = files("top\nkey\ncat\ndog\nend\n", "top\ncat\ndog\nkey\nend\n")?;
    let patch = compare(
        dir.path(),
        &[
            "diff",
            "--no-index",
            "--anchored=key",
            "--anchored=other",
            "before",
            "after",
        ],
        1,
    )?;
    assert!(patch.windows(5).any(|w| w == b" key\n"));
    compare(
        dir.path(),
        &[
            "diff",
            "--no-index",
            "--anchored=key",
            "--histogram",
            "before",
            "after",
        ],
        1,
    )?;
    Ok(())
}

// upstream=t4068
#[test]
fn explicit_base_tracks_divergence() -> Result {
    let dir = branches()?;
    let root = dir.path();
    git(root, &["tag", "-a", "topic", "side", "-m", "branch tip"])?;
    compare(root, &["range-diff", "side^!", "HEAD^!"], 0)?;
    let symmetric = compare(root, &["diff", "topic...HEAD"], 0)?;
    assert_eq!(
        compare(root, &["diff", "--merge-base", "topic", "HEAD"], 0)?,
        symmetric
    );
    compare(root, &["diff", "--cached", "--merge-base", "side"], 0)?;
    compare(root, &["diff-index", "--cached", "--merge-base", "side"], 0)?;
    compare(root, &["diff-tree", "--merge-base", "side", "HEAD"], 0)?;
    compare(root, &["diff", "--merge-base", "side..HEAD"], 128)?;
    Ok(())
}

// upstream=t4069
#[test]
fn remerge_replays_conflict_in_memory() -> Result {
    let dir = resolved()?;
    let root = dir.path();
    let before = git(root, &["count-objects", "-v"])?.stdout;
    let patch = compare(
        root,
        &[
            "diff-tree",
            "-r",
            "-p",
            "--remerge-diff",
            "--no-commit-id",
            "HEAD",
        ],
        0,
    )?;
    assert!(patch.windows(9).any(|w| w == b"+resolved"));
    compare(root, &["show", "--oneline", "--remerge-diff", "HEAD"], 0)?;
    compare(
        root,
        &["show", "--oneline", "--remerge-diff", "HEAD", "--", "notes"],
        0,
    )?;
    compare(
        root,
        &["log", "-1", "--oneline", "--remerge-diff", "HEAD"],
        0,
    )?;
    assert_eq!(git(root, &["count-objects", "-v"])?.stdout, before);
    Ok(())
}

// upstream=t4070
#[test]
fn nul_pairs_preserve_renames() -> Result {
    let dir = base("sha1", "content\n")?;
    let root = dir.path();
    fs::write(root.join("source"), "reuse\n")?;
    commit(root, "source")?;
    fs::copy(root.join("source"), root.join("copy"))?;
    git(root, &["mv", "notes", "new name"])?;
    fs::write(root.join("added"), "independent\n")?;
    commit(root, "move")?;
    let raw = compare(
        root,
        &["diff-tree", "-r", "-M", "-C", "-C", "-z", "HEAD^", "HEAD"],
        0,
    )?;
    assert!(raw.windows(4).any(|s| s == b"C100"));
    let expected = compare(
        root,
        &["diff-tree", "-p", "-M", "-C", "-C", "HEAD^", "HEAD"],
        0,
    )?;
    // Older Git releases do not install diff-pairs. The producing tree diff
    // supplies an independent patch oracle on those hosts too.
    let args = ["diff-pairs", "-z"];
    if feed(git_command(root).args(args), &raw)?.status.success() {
        assert_eq!(stream(root, &args, &raw)?, expected);
        assert_eq!(stream(root, &["diff-pairs", "-z", "--raw"], &raw)?, raw);
        assert_eq!(
            stream(root, &["diff-pairs", "-z", "--raw"], &raw[..raw.len() - 1])?,
            raw
        );
        let truncated = &raw[..=raw
            .iter()
            .position(|b| *b == 0)
            .ok_or("missing header terminator")?];
        for output in [
            feed(git_command(root).args(args), truncated)?,
            feed(
                Command::new(env!("CARGO_BIN_EXE_rgit"))
                    .current_dir(root)
                    .args(args),
                truncated,
            )?,
        ] {
            assert!(!output.status.success());
            assert!(!output.stderr.is_empty());
        }
    } else {
        assert_eq!(
            feed(
                Command::new(env!("CARGO_BIN_EXE_rgit"))
                    .current_dir(root)
                    .args(args),
                &raw
            )?
            .stdout,
            expected
        );
    }
    Ok(())
}

// upstream=t4071
#[test]
fn minimal_keeps_sparse_edits() -> Result {
    let source = (0..1200).map(|n| format!("row {n}\n")).collect::<String>();
    let dir = files(
        &source,
        &source
            .replace("row 200\n", "")
            .replace("row 980\n", "new\nrow 980\n"),
    )?;
    compare(
        dir.path(),
        &["diff", "--no-index", "--minimal", "before", "after"],
        1,
    )?;
    Ok(())
}

// upstream=t4072
#[test]
fn depth_relative_to_literal_subtree() -> Result {
    let dir = base("sha1", "base\n")?;
    let root = dir.path();
    fs::create_dir_all(root.join("book/part"))?;
    for file in ["book/title", "book/part/body", "cover"] {
        fs::write(root.join(file), "chapter\n")?;
    }
    commit(root, "book")?;
    for depth in ["--max-depth=0", "--max-depth=1", "--max-depth=-1"] {
        let args = [
            "diff-tree",
            depth,
            "--name-only",
            "HEAD^",
            "HEAD",
            "--",
            "book",
        ];
        if !git_command(root).args(args).output()?.status.success() {
            // Pre-option Git: check the depth-zero tree row independently.
            assert_eq!(
                rgit(
                    root,
                    &["diff-tree", "--max-depth=0", "--name-only", "HEAD^", "HEAD"]
                )?
                .stdout,
                b"book\ncover\n"
            );
            break;
        }
        compare(root, &args, 0)?;
        compare(root, &["diff", depth, "--name-only", "HEAD^", "HEAD"], 0)?;
        if depth == "--max-depth=0" {
            compare(
                root,
                &[
                    "diff-tree",
                    depth,
                    "--name-only",
                    "HEAD^",
                    "HEAD",
                    "--",
                    "book/*",
                ],
                128,
            )?;
            compare(
                root,
                &["diff-index", "--cached", depth, "--name-only", "HEAD"],
                128,
            )?;
            compare(root, &["diff-files", depth, "--name-only"], 128)?;
        }
    }
    Ok(())
}

// upstream=t4074
#[test]
fn shifted_histogram_context_uses_new_side() -> Result {
    let dir = files("one\n  two\n  three\nend\n", "zero\none\ntwo\nthree\nend\n")?;
    compare(
        dir.path(),
        &["diff", "--no-index", "--histogram", "before", "after"],
        1,
    )?;
    compare(
        dir.path(),
        &[
            "diff",
            "--no-index",
            "--histogram",
            "--ignore-all-space",
            "before",
            "after",
        ],
        1,
    )?;
    Ok(())
}

// upstream=t4204
#[test]
fn patch_ids_include_binary_and_whitespace() -> Result {
    for hash in ["sha1", "sha256"] {
        let dir = base(hash, "before\n")?;
        let root = dir.path();
        fs::write(root.join("notes"), "after   word\n")?;
        fs::write(root.join("binary"), b"a\0b\xff")?;
        commit(root, "mixed")?;
        let patch = git(root, &["log", "-1", "-p", "--binary", "--full-index"])?.stdout;
        for mode in ["--stable", "--unstable", "--verbatim"] {
            assert!(!stream(root, &["patch-id", mode], &patch)?.is_empty());
        }
    }
    Ok(())
}

// upstream=t6427
#[test]
fn diff3_merge_marker_labels() -> Result {
    let dir = branches()?;
    let root = dir.path();
    git(root, &["config", "user.name", "Test"])?;
    git(root, &["config", "user.email", "test@example.invalid"])?;
    git(root, &["config", "merge.conflictStyle", "diff3"])?;
    let expected = git_command(root).args(["merge", "side"]).output()?;
    assert_eq!(expected.status.code(), Some(1));
    let markers = fs::read(root.join("notes"))?;
    assert!(markers.windows(7).any(|s| s == b"|||||||"));
    git(root, &["merge", "--abort"])?;
    let actual = rgit(root, &["merge", "side"])?;
    assert_eq!(actual.status.code(), Some(1), "{actual:?}");
    assert_eq!(fs::read(root.join("notes"))?, markers);
    Ok(())
}

// upstream=t7800
#[test]
fn difftool_only_needs_a_helper_for_changed_paths() -> Result {
    let dir = base("sha1", "old\n")?;
    let root = dir.path();
    fs::write(root.join("notes"), "new\n")?;
    compare(
        root,
        &["difftool", "--no-prompt", "--cached", "--", "notes"],
        0,
    )?;
    let refused = rgit(root, &["difftool", "-y", "--extcmd=unused", "--", "notes"])?;
    assert_eq!(refused.status.code(), Some(128));
    assert!(String::from_utf8_lossy(&refused.stderr).contains("unsupported capability"));
    Ok(())
}

#[test]
fn moved_and_whitespace_color_bytes() -> Result {
    let dir = base("sha1", "one\nmove\ntwo\nthree\nold  \n")?;
    let root = dir.path();
    fs::write(root.join("notes"), "one\ntwo\nthree\nmove\nnew  \n")?;
    for flag in [
        "--ws-error-highlight=all",
        "--ws-error-highlight=none",
        "--color-moved=plain",
        "--word-diff=color",
    ] {
        compare(root, &["diff", "--color=always", flag], 0)?;
    }
    Ok(())
}
