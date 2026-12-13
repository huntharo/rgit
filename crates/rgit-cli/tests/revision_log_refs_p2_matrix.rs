//! PWR-707. Independent fixtures keyed by suite topic. Only Git's public
//! commands supply expected answers, including reads after rgit writes.
use super::support::{Result, git, git_command, rgit, same};
use std::{
    fs,
    io::Write,
    path::Path,
    process::{Command, Output, Stdio},
};
use tempfile::{TempDir, tempdir};

const STORES: [(&str, &str); 4] = [
    ("sha1", "files"),
    ("sha256", "files"),
    ("sha1", "reftable"),
    ("sha256", "reftable"),
];

fn init(hash: &str, refs: &str) -> Result<TempDir> {
    let dir = tempdir()?;
    let p = dir.path();
    git(
        p,
        &[
            "init",
            "-b",
            "main",
            "--object-format",
            hash,
            "--ref-format",
            refs,
        ],
    )?;
    git(p, &["config", "user.name", "Test"])?;
    git(p, &["config", "user.email", "test@example.invalid"])?;
    git(p, &["config", "core.autocrlf", "false"])?;
    Ok(dir)
}

fn dated(p: &Path, tick: u32, args: &[&str]) -> Result {
    let when = format!("@{} +0000", 1767225600 + tick);
    let out = git_command(p)
        .env("GIT_AUTHOR_DATE", &when)
        .env("GIT_COMMITTER_DATE", when)
        .args(args)
        .output()?;
    assert!(out.status.success(), "{args:?} {out:?}");
    Ok(())
}

fn commit(p: &Path, tick: u32, title: &str) -> Result {
    git(p, &["add", "-A"])?;
    dated(p, tick, &["commit", "--allow-empty", "-m", title])
}

// Both parents of join have a path that is unchanged by the merge.
// The original survives the copy and is renamed on only one side.
fn graph(hash: &str, refs: &str) -> Result<TempDir> {
    let dir = init(hash, refs)?;
    let p = dir.path();
    fs::create_dir(p.join("dir"))?;
    fs::write(p.join("dir/original"), b"first\nsecond\nthird\n")?;
    commit(p, 0, "root")?;
    git(p, &["tag", "base"])?;
    fs::copy(p.join("dir/original"), p.join("copy"))?;
    commit(p, 1, "duplicate")?;
    git(p, &["branch", "early"])?;
    git(p, &["checkout", "-b", "topic"])?;
    fs::write(p.join("other"), b"topic\n")?;
    commit(p, 2, "side")?;
    git(p, &["checkout", "main"])?;
    git(p, &["mv", "dir/original", "renamed"])?;
    commit(p, 3, "move")?;
    dated(p, 4, &["merge", "--no-ff", "-m", "join", "topic"])?;
    commit(p, 5, "café")?;
    Ok(dir)
}

fn oid(p: &Path, rev: &str) -> Result<String> {
    Ok(String::from_utf8(git(p, &["rev-parse", rev])?.stdout)?
        .trim()
        .into())
}

fn input(cmd: &mut Command, data: &[u8]) -> Result<Output> {
    let mut child = cmd
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    child
        .stdin
        .take()
        .ok_or("missing input pipe")?
        .write_all(data)?;
    Ok(child.wait_with_output()?)
}

fn local(p: &Path) -> Command {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_rgit"));
    cmd.current_dir(p)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", p.join("no-global-config"))
        .env_remove("GIT_CONFIG_COUNT")
        .env_remove("GIT_CONFIG_PARAMETERS");
    cmd
}

fn compare_input(left: &Path, right: &Path, args: &[&str], data: &[u8], code: i32) -> Result {
    let expected = input(git_command(left).args(args), data)?;
    let actual = input(local(right).args(args), data)?;
    assert_eq!(
        expected.status.code(),
        Some(code),
        "git {args:?} {expected:?}"
    );
    assert_eq!(actual.status.code(), Some(code), "rgit {args:?} {actual:?}");
    assert_eq!(actual.stdout, expected.stdout, "{args:?}");
    Ok(())
}

fn inspect(left: &Path, right: &Path, args: &[&str]) -> Result {
    assert_eq!(
        git(left, args)?.stdout,
        git(right, args)?.stdout,
        "{args:?}"
    );
    same(right, args)
}

#[test]
fn checkout_and_push_selectors() -> Result {
    for (hash, refs) in STORES {
        let dir = graph(hash, refs)?;
        let p = dir.path();
        // upstream=t0101
        same(p, &["rev-parse", "@", "@^", "@~1^2", "@{0}"])?;
        // upstream=t1505
        same(p, &["rev-parse", "@{-1}", "@{-2}", "@{-1}^"])?;
        same(p, &["rev-parse", "--symbolic-full-name", "@{-1}"])?;
        same(p, &["rev-parse", "--verify", "@{-8}"])?;
        let normalized = |s: Vec<u8>| {
            s.into_iter()
                .map(|b| if b == b'\\' { b'/' } else { b })
                .collect::<Vec<_>>()
        };
        // upstream=t1509
        fs::create_dir_all(p.join("nested/leaf"))?;
        for base in [p.to_owned(), p.join("nested/leaf")] {
            same(
                &base,
                &[
                    "rev-parse",
                    "--show-prefix",
                    "--show-cdup",
                    "--is-inside-work-tree",
                ],
            )?;
            let args = ["rev-parse", "--show-toplevel"];
            let actual = rgit(&base, &args)?;
            assert!(actual.status.success());
            assert_eq!(
                normalized(actual.stdout),
                normalized(git(&base, &args)?.stdout)
            );
        }
        // Exercise a filesystem root without creating anything there.
        // Only the worktree setting changes, and the query is read-only.
        let volume = p.ancestors().last().ok_or("missing filesystem root")?;
        let root_query = |mut cmd: Command| {
            cmd.env("GIT_DIR", p.join(".git"))
                .env("GIT_WORK_TREE", volume)
                .args(["rev-parse", "--is-inside-work-tree", "--show-toplevel"])
                .output()
        };
        let expected = root_query(git_command(p))?;
        let actual = root_query(local(p))?;
        assert!(
            expected.status.success() && actual.status.success(),
            "{expected:?} {actual:?}"
        );
        assert_eq!(normalized(actual.stdout), normalized(expected.stdout));
        // upstream=t1514
        git(p, &["remote", "add", "mirror", "."])?;
        git(p, &["config", "branch.main.pushRemote", "mirror"])?;
        git(p, &["update-ref", "refs/remotes/mirror/publish", "topic"])?;
        for spec in [
            "+refs/heads/main:refs/heads/publish",
            "refs/heads/topic:refs/heads/side",
        ] {
            git(p, &["config", "--add", "remote.mirror.push", spec])?;
        }
        same(p, &["rev-parse", "--symbolic-full-name", "@{push}"])?;
        same(p, &["rev-parse", "--verify", "main@{push}"])?;
        same(p, &["rev-parse", "--verify", "early@{push}"])?;
    }
    Ok(())
}

#[test]
fn history_selection_and_storage() -> Result {
    for (hash, refs) in STORES {
        let dir = graph(hash, refs)?;
        let p = dir.path();
        git(p, &["branch", "review/one", "early"])?;
        git(p, &["branch", "review/nested/two", "topic"])?;
        same(p, &["rev-list", "--branches=review/*", "--not", "base"])?;
        same(p, &["rev-parse", "--branches=review/*"])?;
        same(p, &["merge-base", "--all", "topic", "HEAD~2"])?;
        // upstream=t6009
        same(p, &["rev-list", "--min-parents=2", "--parents", "@"])?;
        same(p, &["rev-list", "--max-parents=0", "--timestamp", "@"])?;
        same(
            p,
            &[
                "rev-list",
                "--since=2026-01-01T00:00:02Z",
                "--until=2026-01-01T00:00:03Z",
                "HEAD",
            ],
        )?;
        // upstream=t6016
        same(
            p,
            &[
                "rev-list",
                "--parents",
                "--full-history",
                "--simplify-merges",
                "HEAD",
                "--",
                "renamed",
            ],
        )?;
        // upstream=t6017
        compare_input(
            p,
            p,
            &["rev-list", "--stdin", "--parents"],
            b"main\n^topic\n",
            0,
        )?;
        // upstream=t6019
        same(
            p,
            &[
                "rev-list",
                "--ancestry-path=topic",
                "--boundary",
                "base..HEAD",
            ],
        )?;
        same(p, &["rev-list", "--ancestry-path", "topic..main"])?;
        // upstream=t6111
        for path in ["copy", "other", "renamed"] {
            same(p, &["rev-list", "--parents", "HEAD", "--", path])?;
        }
        // upstream=t6115
        for packed in [false, true] {
            if packed {
                git(p, &["repack", "-ad"])?;
            }
            same(p, &["rev-list", "--disk-usage", "--objects", "base..main"])?;
            same(p, &["rev-list", "--disk-usage", "--all"])?;
        }
    }
    Ok(())
}

// upstream=t6060
#[test]
fn merge_index_selects_only_unresolved_paths() -> Result {
    let dir = graph("sha1", "files")?;
    let p = dir.path();
    let before = git(p, &["ls-files", "--stage"])?.stdout;
    // A resolved path must never need a merge program.
    same(p, &["merge-index", "unused-program", "-a"])?;
    same(p, &["merge-index", "-q", "unused-program", "--", "copy"])?;
    same(p, &["merge-index", "unused-program", "--", "absent"])?;
    assert_eq!(before, git(p, &["ls-files", "--stage"])?.stdout);
    git(p, &["read-tree", "-m", "early", "main", "topic"])?;
    let id = oid(p, "main:copy")?;
    let rows = format!("0 {}\tcopy\n100644 {id} 2\tcopy\n", "0".repeat(id.len()));
    let out = input(
        git_command(p).args(["update-index", "--index-info"]),
        rows.as_bytes(),
    )?;
    assert!(out.status.success(), "{out:?}");
    let pending = git(p, &["ls-files", "-u"])?.stdout;
    assert!(!pending.is_empty());
    same(p, &["merge-index", "unused-program", "--", "other"])?;
    let refused = rgit(p, &["merge-index", "unused-program", "-a"])?;
    assert!(!refused.status.success());
    assert!(String::from_utf8_lossy(&refused.stderr).contains("external merge"));
    assert_eq!(pending, git(p, &["ls-files", "-u"])?.stdout);
    Ok(())
}

#[test]
fn follow_copies_and_merge_parents() -> Result {
    for (hash, refs) in STORES {
        let dir = graph(hash, refs)?;
        let p = dir.path();
        // upstream=t4206
        same(p, &["log", "--format=%s", "--follow", "--", "copy"])?;
        same(
            p,
            &[
                "log",
                "--follow",
                "--find-copies-harder",
                "--name-status",
                "--format=%s",
                "--",
                "copy",
            ],
        )?;
        same(
            p,
            &[
                "log",
                "-p",
                "--abbrev=10",
                "--follow",
                "--format=%s",
                "--",
                "copy",
            ],
        )?;
        // upstream=t4219
        for path in ["other", "renamed"] {
            same(p, &["log", "--follow", "--format=%s", "--", path])?;
        }
    }
    Ok(())
}

#[test]
fn decorations_graph_and_show() -> Result {
    let dir = graph("sha256", "files")?;
    let p = dir.path();
    git(p, &["tag", "v2"])?;
    git(p, &["update-ref", "refs/remotes/origin/main", "HEAD"])?;
    // upstream=t4207
    same(
        p,
        &["log", "--color=always", "--decorate", "--oneline", "-1"],
    )?;
    same(
        p,
        &[
            "-c",
            "color.decorate.branch=blue",
            "-c",
            "color.decorate.tag=red",
            "log",
            "--color=always",
            "--decorate=full",
            "-1",
        ],
    )?;
    same(p, &["log", "--color=always", "--format=%C(auto)%d", "-1"])?;
    // upstream=t4218
    same(p, &["log", "--graph", "--format=%s%n  detail", "HEAD"])?;
    same(p, &["show-branch", "--list", "main", "topic"])?;
    same(p, &["show-branch", "--merge-base", "topic", "main"])?;
    // upstream=t7007
    same(
        p,
        &[
            "show",
            "--no-patch",
            "--format=%s",
            "--encoding=ISO-8859-1",
            "HEAD",
        ],
    )?;
    same(p, &["show", "HEAD:renamed"])?;
    same(p, &["show", "--format=%s", "topic"])?;
    same(p, &["log", "--format=%s", "--encoding=ISO-8859-1", "-1"])?;
    git(p, &["checkout", "-b", "replay", "early"])?;
    dated(p, 8, &["cherry-pick", "topic"])?;
    same(p, &["log", "--cherry", "--oneline", "topic...replay"])?;
    same(
        p,
        &[
            "rev-list",
            "--cherry-pick",
            "--left-right",
            "topic...replay",
        ],
    )?;
    Ok(())
}

// Build a notes tree through an independent index. No assumptions about
// repository hash length or the path layout chosen by notes add.
fn imported_notes(p: &Path) -> Result {
    let tip = oid(p, "HEAD")?;
    let early = oid(p, "early")?;
    let side = oid(p, "topic")?;
    let blob = oid(p, "main:copy")?;
    let index = p.join("notes-index");
    let mut rows = format!(
        "100644 {blob}\t{tip}\n100644 {blob}\t{}/{}\n100644 {blob}\t{}/{}/{}\n100644 {blob}\t{}\n100644 {blob}\tREADME\n",
        &early[..2],
        &early[2..],
        &side[..2],
        &side[2..4],
        &side[4..],
        "f".repeat(tip.len())
    );
    // Populate every first-byte directory. These valid note paths point
    // at absent objects, so pruning later collapses the fanout.
    for byte in 0..=255 {
        rows.push_str(&format!(
            "100644 {blob}\t{byte:02x}/{}\n",
            "e".repeat(tip.len() - 2)
        ));
    }
    let out = input(
        git_command(p)
            .env("GIT_INDEX_FILE", &index)
            .args(["update-index", "--index-info"]),
        rows.as_bytes(),
    )?;
    assert!(out.status.success(), "{out:?}");
    let tree = git_command(p)
        .env("GIT_INDEX_FILE", &index)
        .arg("write-tree")
        .output()?;
    assert!(tree.status.success(), "{tree:?}");
    let id = git(
        p,
        &[
            "commit-tree",
            String::from_utf8(tree.stdout)?.trim(),
            "-m",
            "import",
        ],
    )?;
    git(
        p,
        &[
            "update-ref",
            "refs/notes/commits",
            String::from_utf8(id.stdout)?.trim(),
        ],
    )?;
    Ok(())
}

#[test]
fn mixed_notes_and_fanout_merge() -> Result {
    for (hash, refs) in STORES {
        let a = graph(hash, refs)?;
        let b = graph(hash, refs)?;
        let (left, right) = (a.path(), b.path());
        for p in [left, right] {
            imported_notes(p)?;
        }
        // upstream=t3303
        for target in ["HEAD", "early", "topic"] {
            same(right, &["notes", "show", target])?;
        }
        // upstream=t3304
        inspect(left, right, &["notes", "list"])?;
        // upstream=t3302
        let index = fs::read(right.join(".git/index"))?;
        compare_input(left, right, &["notes", "copy", "topic", "base"], b"", 0)?;
        inspect(left, right, &["notes", "list"])?;
        for p in [left, right] {
            git(
                p,
                &["update-ref", "refs/notes/review", "refs/notes/commits"],
            )?;
            git(
                p,
                &[
                    "notes",
                    "--ref=review",
                    "add",
                    "-f",
                    "-m",
                    "incoming",
                    "topic",
                ],
            )?;
            git(p, &["notes", "add", "-f", "-m", "local", "topic"])?;
            git(p, &["config", "notes.displayRef", "refs/notes/review"])?;
        }
        // upstream=t3311
        compare_input(
            left,
            right,
            &["notes", "merge", "-s", "union", "review"],
            b"",
            0,
        )?;
        inspect(left, right, &["notes", "list"])?;
        inspect(left, right, &["notes", "show", "topic"])?;
        inspect(left, right, &["show", "refs/notes/commits:README"])?;
        inspect(
            left,
            right,
            &["log", "-1", "--notes", "--format=%N", "topic"],
        )?;
        let tree = ["ls-tree", "-r", "--name-only", "refs/notes/commits"];
        let dense = git(right, &tree)?.stdout;
        assert!(
            dense
                .split(|&b| b == b'\n')
                .filter(|name| name.get(2) == Some(&b'/'))
                .count()
                >= 256
        );
        for flag in ["-n", "-v"] {
            compare_input(left, right, &["notes", "prune", flag], b"", 0)?;
            inspect(left, right, &["notes", "list"])?;
        }
        assert_eq!(index, fs::read(right.join(".git/index"))?);
        assert_eq!(git(right, &tree)?.stdout, git(left, &tree)?.stdout);
        git(right, &["fsck", "--strict"])?;
    }
    Ok(())
}

// upstream=t3321
#[test]
fn notes_whitespace_and_display_refs() -> Result {
    let a = graph("sha1", "files")?;
    let b = graph("sha1", "files")?;
    let (left, right) = (a.path(), b.path());
    for args in [
        &["notes", "add", "-m", "\nsubject  \n\n\nbody\t\n"][..],
        &[
            "notes",
            "add",
            "-f",
            "--no-stripspace",
            "-m",
            " raw  ",
            "-m",
            "text ",
        ],
        &["notes", "append", "--no-stripspace", "-F", "-"],
        &["notes", "append", "--stripspace", "-m", "\nnext  \n"],
    ] {
        let data = if args.contains(&"-F") {
            b"\tverbatim  \n\n".as_slice()
        } else {
            b""
        };
        compare_input(left, right, args, data, 0)?;
        inspect(left, right, &["notes", "show"])?;
    }
    for p in [left, right] {
        git(p, &["notes", "--ref=extra", "add", "-m", "annotation"])?;
        git(p, &["config", "notes.displayRef", "refs/notes/ex*"])?;
    }
    inspect(left, right, &["log", "--format=%N", "--notes", "-1"])?;
    inspect(
        left,
        right,
        &["show", "--no-patch", "--notes=extra", "--format=%N"],
    )
}

#[test]
fn packed_exclusions_and_reflog_transactions() -> Result {
    for (hash, refs) in STORES {
        let a = graph(hash, refs)?;
        let b = graph(hash, refs)?;
        let (left, right) = (a.path(), b.path());
        // upstream=t1409
        if refs == "files" {
            compare_input(
                left,
                right,
                &["pack-refs", "--all", "--exclude=refs/heads/topic"],
                b"",
                0,
            )?;
            for p in [left, right] {
                assert!(p.join(".git/refs/heads/topic").exists());
                assert!(!p.join(".git/refs/heads/early").exists());
                let packed = fs::read_to_string(p.join(".git/packed-refs"))?;
                assert!(!packed.contains("refs/heads/topic"));
                assert!(packed.contains("refs/heads/early"));
            }
        }
        // upstream=t1411
        inspect(
            left,
            right,
            &["reflog", "show", "--format=%H %gD %gs", "main"],
        )?;
        // upstream=t1413
        for p in [left, right] {
            git(p, &["checkout", "--detach", "topic"])?;
        }
        inspect(
            left,
            right,
            &["reflog", "show", "--format=%H %gd %gs", "HEAD"],
        )?;
        // upstream=t1417
        let old = oid(left, "early")?;
        let new = oid(left, "main")?;
        let tx = format!(
            "start\nupdate refs/heads/early {new} {old}\ncreate refs/heads/fresh {old}\nprepare\ncommit\n"
        );
        let args = ["update-ref", "-m", "publish", "--stdin"];
        compare_input(left, right, &args, tx.as_bytes(), 0)?;
        let stale = format!(
            "start\nupdate refs/heads/early {old} {old}\ndelete refs/heads/fresh {old}\nprepare\ncommit\n"
        );
        compare_input(left, right, &args, stale.as_bytes(), 128)?;
        inspect(left, right, &["show-ref", "--head"])?;
        for name in ["early", "fresh", "HEAD"] {
            inspect(
                left,
                right,
                &["reflog", "show", "--format=%H %gd %gs", name],
            )?;
        }
        same(right, &["refs", "verify"])?;
        same(right, &["fsck", "--strict"])?;
        git(right, &["fsck", "--strict"])?;
    }
    Ok(())
}

// upstream=t3201
#[test]
fn branch_containment_intersections() -> Result {
    for (hash, refs) in STORES {
        let dir = graph(hash, refs)?;
        let p = dir.path();
        git(p, &["branch", "local", "HEAD~2"])?;
        git(p, &["tag", "-a", "-m", "side", "side-tag", "topic"])?;
        for detached in [false, true] {
            if detached {
                git(p, &["checkout", "--detach", "topic"])?;
            }
            same(p, &["branch", "--contains", "side-tag"])?;
            same(
                p,
                &["branch", "--contains", "topic", "--no-contains", "main"],
            )?;
            same(p, &["branch", "--contains", "local", "--contains", "topic"])?;
            same(p, &["branch", "--no-contains", "topic", "--merged", "main"])?;
            same(
                p,
                &[
                    "branch",
                    "--contains",
                    "early",
                    "--no-merged",
                    "topic",
                    "--format=%(refname:short)",
                ],
            )?;
        }
    }
    Ok(())
}
