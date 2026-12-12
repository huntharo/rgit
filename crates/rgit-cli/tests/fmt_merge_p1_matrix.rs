//! PWR-661. Build identical commit graphs independently, then let C Git
//! inspect both indexes, worktrees, parent lists, messages and state files.
use crate::{
    merge_p0_matrix::{compare_output, compare_state, fork, history},
    support::{Result, git, git_command, rgit},
};
use std::{
    fs,
    path::Path,
    time::{Duration, SystemTime},
};
use tempfile::TempDir;

struct Pair(TempDir, TempDir);

type Files<'a> = &'a [(&'a str, &'a str)];

impl Pair {
    fn new(make: impl Fn() -> Result<TempDir>) -> Result<Self> {
        Ok(Self(make()?, make()?))
    }

    fn fork(base: Files<'_>, left: Files<'_>, right: Files<'_>) -> Result<Self> {
        Self::new(|| fork(base, left, right))
    }

    fn roots(&self) -> [&Path; 2] {
        [self.0.path(), self.1.path()]
    }

    fn run(&self, args: &[&str], code: i32) -> Result {
        self.run_in("", args, code)
    }

    fn run_in(&self, cwd: &str, args: &[&str], code: i32) -> Result {
        let [a, b] = self.roots();
        let want = git_command(&a.join(cwd))
            .env("GIT_MERGE_AUTOEDIT", "no")
            .env("GIT_EDITOR", "true")
            .args(args)
            .output()?;
        let got = rgit(&b.join(cwd), args)?;
        assert_eq!(want.status.code(), Some(code), "git {args:?}: {want:?}");
        assert_eq!(got.status.code(), Some(code), "rgit {args:?}: {got:?}");
        compare_state(a, b)?;
        for name in ["MERGE_HEAD", "MERGE_MODE", "MERGE_MSG"] {
            let read =
                |dir: &Path| fs::read_to_string(dir.join(".git").join(name)).map_err(|e| e.kind());
            assert_eq!(read(b), read(a), "{args:?} {name}");
        }
        let body = |dir: &Path| git(dir, &["log", "-1", "--format=%B"]);
        assert_eq!(body(b)?.stdout, body(a)?.stdout, "{args:?} message");
        Ok(())
    }
}

// upstream=t4300
#[test]
fn merge_tree_union_respects_attributes_without_checkout() -> Result {
    for hash in ["sha1", "sha256"] {
        let dir = history(
            hash,
            &[
                ("base", &[], &[("note", "base\n")]),
                (
                    "main",
                    &[1],
                    &[(".gitattributes", "note merge=union\n"), ("note", "left\n")],
                ),
                ("side", &[1], &[("note", "right\n")]),
            ],
        )?;
        let index = dir.path().join(".git/index");
        let before = fs::read(&index)?;
        let out = compare_output(
            dir.path(),
            &[
                "merge-tree",
                "--write-tree",
                "--merge-base=base",
                "main",
                "side",
            ],
            0,
        )?;
        let tree = std::str::from_utf8(&out.stdout)?.trim();
        assert_eq!(
            git(dir.path(), &["show", &format!("{tree}:note")])?.stdout,
            b"left\nright\n"
        );
        assert_eq!(fs::read(index)?, before);
        assert_eq!(fs::read(dir.path().join("note"))?, b"left\n");
    }
    Ok(())
}

// upstream=t6200
#[test]
fn format_local_heads_with_log_and_destination() -> Result {
    let repo = fork(&[], &[("ours", "a")], &[("theirs", "b")])?;
    let dir = repo.path();
    let ids = git(dir, &["rev-parse", "side", "main"])?;
    let mut ids = std::str::from_utf8(&ids.stdout)?.lines();
    fs::write(
        dir.join("heads"),
        format!(
            "{}\t\tbranch 'side' of .\n{}\tnot-for-merge\tbranch 'main' of .\n",
            ids.next().ok_or("missing side id")?,
            ids.next().ok_or("missing main id")?
        ),
    )?;
    for opts in [
        &["--log=1", "--into-name", "release"][..],
        &["--no-log", "-m", "manual"],
        &["--log", "-m", "summary"],
    ] {
        let mut args = vec!["fmt-merge-msg", "-F", "heads"];
        args.extend(opts);
        compare_output(dir, &args, 0)?;
    }
    Ok(())
}

// upstream=t6400
#[test]
fn directory_file_conflict_relocates_obstruction() -> Result {
    Pair::fork(&[], &[("docs", "file")], &[("docs/page", "page")])?.run(&["merge", "side"], 1)
}

// upstream=t6404
#[test]
fn recursive_combines_nonadjacent_edits() -> Result {
    Pair::fork(
        &[("f", "a\nb\nc\n")],
        &[("f", "A\nb\nc\n")],
        &[("f", "a\nb\nC\n")],
    )?
    .run(&["merge", "-s", "recursive", "side"], 0)
}

// upstream=t6405
#[cfg(unix)]
#[test]
fn conflicting_links_keep_ours_and_three_stages() -> Result {
    Pair::fork(
        &[("120000 link", "seed")],
        &[("120000 link", "left")],
        &[("120000 link", "right")],
    )?
    .run(&["merge", "side"], 1)
}

// upstream=t6406
#[test]
fn built_in_merge_drivers_override_content_detection() -> Result {
    let attrs = (".gitattributes", "*.dat merge=binary\n*.txt merge=union\n");
    let files = |s| [attrs, ("f.dat", s), ("f.txt", s)];
    for (args, code) in [
        (&["merge", "side"][..], 1),
        (&["merge", "-Xtheirs", "side"], 0),
    ] {
        Pair::fork(&files("seed\n"), &files("one\n"), &files("two\n"))?.run(args, code)?;
    }
    Ok(())
}

// upstream=t6407
#[test]
fn binary_conflict_and_favor() -> Result {
    for (args, code) in [
        (&["merge", "side"][..], 1),
        (&["merge", "-Xtheirs", "side"], 0),
    ] {
        Pair::fork(
            &[("file", "a\0b")],
            &[("file", "x\0b")],
            &[("file", "a\0y")],
        )?
        .run(args, code)?;
    }
    Ok(())
}

// upstream=t6412
#[test]
fn large_rename_transports_other_sides_edit() -> Result {
    let data = "0123456789abcdef\n".repeat(65536);
    let edit = format!("{data}tail\n");
    Pair::fork(&[("old", &data)], &[("new", &data)], &[("old", &edit)])?
        .run(&["merge", "--no-stat", "side"], 0)
}

// upstream=t6413
#[test]
fn crlf_checkout_keeps_canonical_merge_blob() -> Result {
    let attrs = (".gitattributes", "f text eol=crlf\n");
    Pair::fork(
        &[attrs, ("f", "a\nb\nc\n")],
        &[attrs, ("f", "A\nb\nc\n")],
        &[attrs, ("f", "a\nb\nC\n")],
    )?
    .run(&["merge", "side"], 0)
}

// upstream=t6414
#[test]
fn same_destination_rename_leaves_no_source_or_backup() -> Result {
    Pair::fork(
        &[("old", "a\nb\nc\nd\n")],
        &[("new", "a\nb\nc\nd\n")],
        &[("new", "a\nb\nc\nD\n")],
    )?
    .run(&["merge", "side"], 0)
}

// upstream=t6417
#[test]
fn favor_only_resolves_overlapping_hunks() -> Result {
    for option in ["ours", "theirs"] {
        Pair::fork(
            &[("f", "a\nb\nc\nd\ne\n")],
            &[("f", "A\nb\nleft\nd\ne\n")],
            &[("f", "a\nb\nright\nd\nE\n")],
        )?
        .run(&["merge", "-X", option, "side"], 0)?;
    }
    Ok(())
}

// upstream=t6418
#[test]
fn text_auto_renormalizes_historical_crlf() -> Result {
    for args in [
        &["-c", "merge.renormalize=true", "merge", "side"][..],
        &["merge", "-Xrenormalize", "side"],
    ] {
        Pair::fork(
            &[("f", "a\r\nb\r\nc\r\n")],
            &[(".gitattributes", "f text=auto\n"), ("f", "A\nb\nc\n")],
            &[("f", "a\r\nb\r\nC\r\n")],
        )?
        .run(args, 0)?;
    }
    Ok(())
}

// upstream=t6422
#[test]
fn split_rename_retains_all_three_names() -> Result {
    Pair::fork(
        &[("old", "same")],
        &[("left", "same")],
        &[("right", "same")],
    )?
    .run(&["merge", "side"], 1)
}

// upstream=t6425
#[test]
fn rename_delete_stages_follow_destination() -> Result {
    for (a, b) in [("main", "side"), ("side", "main")] {
        Pair::new(|| {
            history(
                "sha1",
                &[
                    ("base", &[], &[("old", "same")]),
                    (a, &[1], &[("new", "same")]),
                    (b, &[1], &[]),
                ],
            )
        })?
        .run(&["merge", "side"], 1)?;
    }
    Ok(())
}

// upstream=t6426
#[test]
fn unchanged_output_keeps_worktree_timestamp() -> Result {
    let pair = Pair::fork(
        &[("keep", "base")],
        &[("keep", "both"), ("left", "a")],
        &[("keep", "both"), ("right", "b")],
    )?;
    let time = SystemTime::UNIX_EPOCH + Duration::from_secs(1_600_000_000);
    for dir in pair.roots() {
        fs::File::options()
            .write(true)
            .open(dir.join("keep"))?
            .set_modified(time)?;
        git(dir, &["update-index", "--refresh"])?;
    }
    pair.run(&["merge", "side"], 0)?;
    for dir in pair.roots() {
        assert_eq!(fs::metadata(dir.join("keep"))?.modified()?, time);
    }
    Ok(())
}

// upstream=t6431
#[test]
fn criss_cross_synthesizes_both_bases() -> Result {
    Pair::new(|| {
        history(
            "sha256",
            &[
                ("seed", &[], &[]),
                ("one", &[1], &[("a", "1")]),
                ("two", &[1], &[("b", "2")]),
                ("main", &[2, 3], &[("a", "left"), ("b", "2")]),
                ("side", &[3, 2], &[("a", "1"), ("b", "right")]),
            ],
        )
    })?
    .run(&["merge", "side"], 0)
}

// upstream=t6433
#[test]
fn merge_from_subdirectory_updates_root() -> Result {
    Pair::fork(
        &[("dir/f", "a")],
        &[("dir/f", "b")],
        &[("dir/f", "a"), ("root", "new")],
    )?
    .run_in("dir", &["merge", "--no-ff", "side"], 0)
}

// upstream=t6434
#[test]
fn rename_threshold_controls_edit_transport() -> Result {
    for (option, code) in [
        ("rename-threshold=60", 0),
        ("rename-threshold=90", 1),
        ("find-renames=90%", 1),
        ("no-renames", 1),
    ] {
        Pair::fork(
            &[("old", "a\nb\nc\nd\ne\n")],
            &[("new", "A\nb\nc\nd\ne\n")],
            &[("old", "a\nb\nc\nd\nE\n")],
        )?
        .run(&["merge", "-s", "recursive", "-X", option, "side"], code)?;
    }
    Ok(())
}

// upstream=t6435
#[test]
fn sparse_merge_updates_hidden_index_and_aborts() -> Result {
    let pair = Pair::fork(
        &[("dir/f", "a"), ("other/f", "base")],
        &[("dir/f", "b"), ("other/f", "base")],
        &[("dir/f", "a"), ("other/f", "side")],
    )?;
    for dir in pair.roots() {
        git(dir, &["sparse-checkout", "set", "--cone", "dir"])?;
    }
    pair.run(&["merge", "--no-commit", "side"], 0)?;
    for dir in pair.roots() {
        assert!(!dir.join("other/f").exists());
        assert!(
            git(dir, &["ls-files", "-t", "other/f"])?
                .stdout
                .starts_with(b"S ")
        );
    }
    pair.run(&["merge", "--abort"], 0)
}

// upstream=t6439
#[test]
fn untracked_checkout_obstruction_reports_path_and_preserves_file() -> Result {
    for pair in [
        Pair::fork(&[], &[("left", "a")], &[("blocked", "incoming")])?,
        Pair::new(|| {
            history(
                "sha1",
                &[
                    ("main", &[], &[]),
                    ("side", &[1], &[("blocked", "incoming")]),
                ],
            )
        })?,
    ] {
        let [a, b] = pair.roots();
        for dir in [a, b] {
            fs::write(dir.join("blocked"), "local")?;
        }
        let want = git_command(a)
            .env("LC_ALL", "C")
            .args(["merge", "side"])
            .output()?;
        let got = rgit(b, &["merge", "side"])?;
        for out in [&want, &got] {
            assert!(
                !out.status.success() && String::from_utf8_lossy(&out.stderr).contains("blocked"),
                "{out:?}"
            );
        }
        assert_eq!(got.status.code(), want.status.code());
        assert_eq!(fs::read(b.join("blocked"))?, b"local");
        assert_eq!(got.stderr, want.stderr);
        compare_state(a, b)?;
    }
    Ok(())
}

// upstream=t7601
#[test]
fn merge_configuration_and_overrides() -> Result {
    for (config, args, code) in [
        ("merge.ff=false", &["merge", "side"][..], 0),
        (
            "branch.main.mergeoptions=--no-ff --no-commit",
            &["merge", "side"],
            0,
        ),
        ("merge.ff=false", &["merge", "--ff", "side"], 0),
        ("merge.ff=only", &["merge", "side"], 128),
        ("merge.log=1", &["merge", "side"], 0),
        ("merge.log=1", &["merge", "--no-log", "side"], 0),
        (
            "branch.main.mergeoptions=--no-ff --no-commit",
            &["merge", "--commit", "side"],
            0,
        ),
    ] {
        let pair = Pair::new(|| {
            history(
                "sha1",
                &[
                    ("main", &[], &[("a", "base")]),
                    ("topic", &[1], &[("a", "first")]),
                    ("side", &[2], &[("a", "second")]),
                ],
            )
        })?;
        if code == 128 || config.starts_with("merge.log") {
            for dir in pair.roots() {
                git(dir, &["commit", "--allow-empty", "-m", "diverge"])?;
            }
        }
        let mut cmd = vec!["-c", config];
        cmd.extend(args);
        pair.run(&cmd, code)?;
    }
    Ok(())
}

// upstream=t7604
#[test]
fn custom_merge_messages_and_log() -> Result {
    for args in [
        &["merge", "-m", "title", "-m", "body", "side"][..],
        &["merge", "-F", "message", "side"],
        &["merge", "--log", "-m", "summary", "side"],
    ] {
        let pair = Pair::fork(&[], &[("a", "left")], &[("b", "right")])?;
        for dir in pair.roots() {
            fs::write(dir.join("message"), "title\n\nbody\n")?;
        }
        pair.run(args, 0)?;
    }
    Ok(())
}

// upstream=t7607
#[test]
fn conflicted_merge_state_and_abort() -> Result {
    let pair = Pair::fork(
        &[("a", "seed"), ("z", "seed")],
        &[("a", "main"), ("z", "main")],
        &[("a", "side"), ("z", "side")],
    )?;
    pair.run(&["merge", "--no-ff", "-m", "resolve", "side"], 1)?;
    pair.run(&["merge", "--abort"], 0)?;
    pair.run(&["merge", "side"], 1)?;
    for dir in pair.roots() {
        for path in ["a", "z"] {
            fs::write(dir.join(path), "resolved")?;
        }
        git(dir, &["add", "a", "z"])?;
    }
    pair.run(&["merge", "--continue"], 0)
}
