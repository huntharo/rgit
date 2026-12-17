//! PWR-653. Independent histories from the clean-room catalog. C Git reads
//! both results so a matching diagnostic cannot hide a broken index or tree.
use crate::support::{Result, git, git_command, rgit};
use std::{
    fs,
    io::Write,
    path::Path,
    process::{Output, Stdio},
};
use tempfile::TempDir;

type Files<'a> = &'a [(&'a str, &'a str)];

pub(super) fn history(hash: &str, commits: &[(&str, &[usize], Files<'_>)]) -> Result<TempDir> {
    let root = tempfile::tempdir()?;
    let dir = root.path();
    git(dir, &["init", "-b", "main", "--object-format", hash])?;
    git(dir, &["config", "user.name", "Test"])?;
    git(dir, &["config", "user.email", "test@example.invalid"])?;
    git(dir, &["config", "core.autocrlf", "false"])?;
    let mut stream = Vec::new();
    for (i, (name, parents, files)) in commits.iter().enumerate() {
        writeln!(
            stream,
            "commit refs/heads/{name}\nmark :{}\ncommitter Test <test@example.invalid> {} +0000\ndata {}\n{name}",
            i + 1,
            1700000000 + i,
            name.len()
        )?;
        for (n, p) in parents.iter().enumerate() {
            writeln!(stream, "{} :{p}", if n == 0 { "from" } else { "merge" })?;
        }
        writeln!(stream, "deleteall")?;
        for &(path, data) in *files {
            let (mode, path) = path.split_once(' ').unwrap_or(("100644", path));
            writeln!(
                stream,
                "M {mode} inline {path}\ndata {}\n{data}",
                data.len()
            )?;
        }
        writeln!(stream)?;
    }
    let mut child = git_command(dir)
        .args(["fast-import", "--quiet"])
        .stdin(Stdio::piped())
        .spawn()?;
    child
        .stdin
        .take()
        .ok_or("missing input")?
        .write_all(&stream)?;
    assert!(child.wait()?.success());
    git(dir, &["reset", "--hard", "main"])?;
    git(dir, &["update-ref", "-d", "ORIG_HEAD"])?;
    Ok(root)
}

pub(super) fn fork(base: Files<'_>, left: Files<'_>, right: Files<'_>) -> Result<TempDir> {
    history(
        "sha1",
        &[
            ("base", &[], base),
            ("main", &[1], left),
            ("side", &[1], right),
        ],
    )
}

pub(super) fn compare_output(dir: &Path, args: &[&str], code: i32) -> Result<Output> {
    // Run rgit first, so it cannot reuse objects created by the oracle.
    let got = rgit(dir, args)?;
    let want = git_command(dir).args(args).output()?;
    assert_eq!(want.status.code(), Some(code), "git {args:?}: {want:?}");
    assert_eq!(got.status.code(), Some(code), "rgit {args:?}: {got:?}");
    assert_eq!(got.stdout, want.stdout, "{args:?}: {got:?} vs {want:?}");
    Ok(got)
}

// upstream=t4301
#[test]
fn write_tree_records_and_unrelated_roots() -> Result {
    for hash in ["sha1", "sha256"] {
        let root = history(
            hash,
            &[
                ("base", &[], &[("f", "old\n")]),
                ("main", &[1], &[("f", "left\n")]),
                ("side", &[1], &[("f", "right\n")]),
                ("other", &[], &[("g", "other\n")]),
            ],
        )?;
        let dir = root.path();
        let index = fs::read(dir.join(".git/index"))?;
        for (opts, right, code) in [
            (&["--messages", "-z"][..], "side", 1),
            (&["--name-only", "--no-messages"], "side", 1),
            (&["--merge-base=main", "--messages"], "side", 0),
            (&[], "other", 128),
            (&["--allow-unrelated-histories", "-z"], "other", 0),
        ] {
            let mut args = vec!["merge-tree", "--write-tree"];
            args.extend(opts);
            args.extend(["main", right]);
            compare_output(dir, &args, code)?;
        }
        assert_eq!(index, fs::read(dir.join(".git/index"))?);
        assert_eq!(fs::read(dir.join("f"))?, b"left\n");
    }
    Ok(())
}

pub(super) fn compare_state(a: &Path, b: &Path) -> Result {
    for args in [
        &["show", "-s", "--format=%T %P %s", "HEAD"][..],
        &["ls-files", "--stage", "-z"],
        &["status", "--porcelain", "-z"],
    ] {
        assert_eq!(git(a, args)?.stdout, git(b, args)?.stdout, "{args:?}");
    }
    for name in ["MERGE_HEAD", "MERGE_MODE", "SQUASH_MSG"] {
        assert_eq!(
            fs::read(a.join(".git").join(name)).ok(),
            fs::read(b.join(".git").join(name)).ok(),
            "{name}"
        );
    }
    let names = git(a, &["ls-files", "-z", "--deduplicate"])?.stdout;
    for name in names.split(|&v| v == 0).filter(|v| !v.is_empty()) {
        let path = std::str::from_utf8(name)?;
        let content = |dir: &Path| {
            let p = dir.join(path);
            if p.is_symlink() {
                fs::read_link(p).map(|s| s.as_os_str().as_encoded_bytes().to_vec())
            } else {
                fs::read(p)
            }
        };
        assert_eq!(content(a).ok(), content(b).ok(), "{path}");
    }
    Ok(())
}

fn integrate(a: &Path, b: &Path, args: &[&str], code: i32) -> Result {
    let want = git_command(a)
        .env("GIT_EDITOR", "true")
        .args(args)
        .output()?;
    let got = rgit(b, args)?;
    assert_eq!(want.status.code(), Some(code), "git {args:?}: {want:?}");
    assert_eq!(got.status.code(), Some(code), "rgit {args:?}: {got:?}");
    compare_state(a, b)
}

fn conflict(base: Files<'_>, left: Files<'_>, right: Files<'_>) -> Result {
    let a = fork(base, left, right)?;
    let b = fork(base, left, right)?;
    integrate(a.path(), b.path(), &["merge", "-s", "recursive", "side"], 1)?;
    compare_output(
        b.path(),
        &["merge-tree", "--write-tree", "-z", "HEAD", "side"],
        1,
    )?;
    Ok(())
}

// upstream=t6402
#[test]
fn rename_conflict_stages_and_destinations() -> Result {
    let old = &[("old", "one\n")];
    let moved = &[("new", "one\n")];
    conflict(old, moved, &[("second", "one\n")])?;
    conflict(
        &[("a", "one\n"), ("b", "two\n")],
        &[("target", "one\n"), ("b", "two\n")],
        &[("target", "two\n"), ("a", "one\n")],
    )?;
    conflict(old, moved, &[])?;
    conflict(old, moved, &[("old", "one\n"), ("new", "added\n")])?;
    conflict(
        &[("d/file", "one\n")],
        &[("e/file", "one\n")],
        &[("d/file", "one\n"), ("d/extra", "two\n")],
    )
}

// upstream=t6403
#[test]
fn merge_file_inputs_styles_and_objects() -> Result {
    for hash in ["sha1", "sha256"] {
        let root = history(hash, &[("main", &[], &[])])?;
        let dir = root.path();
        for (p, s) in [
            ("mine", "same\nleft\n"),
            ("base", "old\n"),
            ("other", "same\nright\n"),
            ("binary", "a\0b"),
        ] {
            fs::write(dir.join(p), s)?;
        }
        for (opts, code) in [
            (&["--ours"][..], 0),
            (&["--theirs"], 0),
            (&["--union"], 0),
            (&["--ours", "--theirs"], 0),
            (
                &[
                    "-L",
                    "one",
                    "-L",
                    "two",
                    "-L",
                    "three",
                    "--diff3",
                    "--marker-size=12",
                ],
                1,
            ),
            (&["--zdiff3", "-q"], 1),
        ] {
            let mut args = vec!["merge-file", "-p"];
            args.extend(opts);
            args.extend(["mine", "base", "other"]);
            compare_output(dir, &args, code)?;
        }
        for opt in ["-q", "-p"] {
            let args = ["merge-file", opt, "mine", "binary", "other"];
            let out = compare_output(dir, &args, 255)?;
            assert_eq!(out.stderr, git_command(dir).args(args).output()?.stderr);
            assert_eq!(fs::read(dir.join("mine"))?, b"same\nleft\n");
        }
        let ids =
            String::from_utf8(git(dir, &["hash-object", "-w", "mine", "base", "other"])?.stdout)?;
        for opts in [&["-p", "--diff3"][..], &[]] {
            let mut args = vec!["merge-file", "--object-id"];
            args.extend(opts);
            args.extend(ids.lines());
            let got = rgit(dir, &args)?;
            assert_eq!(got.status.code(), Some(1), "{got:?}");
            if opts.is_empty() {
                let id = std::str::from_utf8(&got.stdout)?.trim();
                git(dir, &["cat-file", "blob", id])?;
            }
            let want = git_command(dir).args(&args).output()?;
            assert_eq!(want.status.code(), Some(1), "{want:?}");
            assert_eq!(got.stdout, want.stdout);
        }
    }
    Ok(())
}

// upstream=t6416
#[test]
fn directory_and_entry_conflicts() -> Result {
    conflict(&[], &[("item", "file\n")], &[("item/child", "nested\n")])?;
    conflict(&[], &[("item", "file\n")], &[("item", "another\n")])?;
    conflict(&[("item", "base\n")], &[("item", "edit\n")], &[])
}

// upstream=t6416
#[cfg(unix)]
#[test]
fn symlink_and_executable_conflicts() -> Result {
    conflict(&[], &[("120000 item", "target")], &[("item", "regular\n")])?;
    conflict(&[], &[("100755 run", "script\n")], &[("run", "other\n")])
}

// upstream=t6430
#[test]
fn recursive_criss_cross_combines_both_bases() -> Result {
    let build = || {
        history(
            "sha1",
            &[
                ("base", &[], &[]),
                ("a", &[1], &[("a", "one")]),
                ("b", &[1], &[("b", "two")]),
                ("main", &[2, 3], &[("a", "edit one"), ("b", "two")]),
                ("side", &[3, 2], &[("a", "one"), ("b", "edit two")]),
            ],
        )
    };
    let a = build()?;
    let b = build()?;
    assert_eq!(
        String::from_utf8(git(a.path(), &["merge-base", "--all", "main", "side"])?.stdout)?
            .lines()
            .count(),
        2
    );
    compare_output(b.path(), &["merge-tree", "--write-tree", "main", "side"], 0)?;
    integrate(a.path(), b.path(), &["merge", "-s", "recursive", "side"], 0)
}

// upstream=t7600
#[test]
fn merge_policies_and_octopus() -> Result {
    let build = || {
        history(
            "sha1",
            &[
                ("base", &[], &[]),
                ("main", &[1], &[("a", "a\n")]),
                ("ahead", &[2], &[("a", "a\n"), ("b", "b\n")]),
                ("side", &[1], &[("c", "c\n")]),
                ("third", &[1], &[("d", "d\n")]),
                ("other", &[], &[("e", "e\n")]),
            ],
        )
    };
    for (opts, code) in [
        (&["--ff-only", "ahead"][..], 0),
        (&["--ff-only", "side"], 128),
        (&["--no-ff", "ahead"], 0),
        (&["--squash", "side"], 0),
        (&["--no-commit", "ahead"], 0),
        (&["--allow-unrelated-histories", "other"], 0),
        (&["-s", "octopus", "side", "third"], 0),
    ] {
        let a = build()?;
        let b = build()?;
        let mut args = vec!["merge"];
        args.extend(opts);
        integrate(a.path(), b.path(), &args, code)?;
    }
    Ok(())
}

// upstream=t7600
#[test]
fn stopped_merge_controls() -> Result {
    for action in ["--abort", "--continue", "--quit"] {
        for clean in [true, false] {
            let build = || {
                fork(
                    &[],
                    &[("a", "left\n")],
                    &[(if clean { "b" } else { "a" }, "right\n")],
                )
            };
            let a = build()?;
            let b = build()?;
            integrate(
                a.path(),
                b.path(),
                &["merge", "--no-commit", "side"],
                i32::from(!clean),
            )?;
            if !clean && action == "--continue" {
                for dir in [a.path(), b.path()] {
                    fs::write(dir.join("a"), "resolved\n")?;
                    git(dir, &["add", "a"])?;
                }
            }
            if action == "--quit" {
                git(b.path(), &["config", "--unset", "user.name"])?;
                let lock = b.path().join(".git/MERGE_MODE.lock");
                fs::write(&lock, b"another writer")?;
                let refused = rgit(b.path(), &["merge", "--quit"])?;
                assert_eq!(refused.status.code(), Some(128), "{refused:?}");
                assert_eq!(fs::read(&lock)?, b"another writer");
                assert!(b.path().join(".git/MERGE_MSG").is_file());
                fs::remove_file(lock)?;
                compare_state(a.path(), b.path())?;
            }
            integrate(a.path(), b.path(), &["merge", action], 0)?;
            assert!(!b.path().join(".git/MERGE_MSG").exists());
        }
    }
    Ok(())
}

// upstream=t7600
#[test]
fn strategy_options_merge_content() -> Result {
    for opt in ["ours", "theirs", "patience", "ignore-space-change"] {
        let build = || fork(&[("f", "a b\n")], &[("f", "a  b\n")], &[("f", "changed\n")]);
        let a = build()?;
        let b = build()?;
        integrate(
            a.path(),
            b.path(),
            &["merge", "-X", opt, "side"],
            i32::from(opt == "patience"),
        )?;
    }
    // Swapping the unique lines across repeated lines makes patience
    // anchor on b. A line-count alignment instead pairs the x runs.
    let build = || {
        fork(
            &[("f", "a\nx\nx\nb\nx\nx\nc\n")],
            &[("f", "b\nx\nx\na\nx\nx\nc\n")],
            &[("f", "A\nx\nx\nb\nx\nx\nc\n")],
        )
    };
    let a = build()?;
    let b = build()?;
    integrate(a.path(), b.path(), &["merge", "-X", "patience", "side"], 1)
}

// upstream=t7610
#[test]
fn mergetool_refuses_configured_commands() -> Result {
    let root = fork(&[], &[("f", "one\n")], &[("f", "two\n")])?;
    let dir = root.path();
    assert_eq!(
        git_command(dir)
            .args(["merge", "side"])
            .output()?
            .status
            .code(),
        Some(1)
    );
    git(
        dir,
        &["config", "mergetool.probe.cmd", "echo invoked > invoked"],
    )?;
    let before = git(dir, &["ls-files", "-u"])?.stdout;
    let file = fs::read(dir.join("f"))?;
    for arg in ["--tool=probe", "--tool-help"] {
        let got = rgit(dir, &["mergetool", arg])?;
        assert_eq!(got.status.code(), Some(128), "{got:?}");
        assert!(String::from_utf8(got.stderr)?.contains("external merge tools"));
        assert!(!dir.join("invoked").exists());
        assert_eq!(before, git(dir, &["ls-files", "-u"])?.stdout);
        assert_eq!(file, fs::read(dir.join("f"))?);
    }
    Ok(())
}

// upstream=t7612
#[test]
fn unsigned_heads_refused_before_fast_forward() -> Result {
    let build = || {
        history(
            "sha1",
            &[("main", &[], &[]), ("side", &[1], &[("f", "new")])],
        )
    };
    let a = build()?;
    let b = build()?;
    integrate(
        a.path(),
        b.path(),
        &["merge", "--verify-signatures", "HEAD"],
        0,
    )?;
    integrate(
        a.path(),
        b.path(),
        &["merge", "--ff-only", "--verify-signatures", "side"],
        128,
    )?;
    for dir in [a.path(), b.path()] {
        git(dir, &["config", "merge.verifySignatures", "true"])?;
    }
    integrate(a.path(), b.path(), &["merge", "side"], 128)?;
    assert!(!b.path().join(".git/ORIG_HEAD").exists());
    integrate(
        a.path(),
        b.path(),
        &["merge", "--no-verify-signatures", "side"],
        0,
    )
}

// upstream=t7600
#[test]
fn interrupted_no_commit_restores_or_finishes_the_index() -> Result {
    let build = || fork(&[], &[("a", "ours")], &[("b", "theirs")]);
    for (point, action) in [
        ("integration.before-checkout", "--abort"),
        ("integration.stopped", "--continue"),
        ("integration.stopped", "--quit"),
    ] {
        let a = build()?;
        let b = build()?;
        git(a.path(), &["merge", "--no-commit", "side"])?;
        let out = std::process::Command::new(env!("CARGO_BIN_EXE_rgit"))
            .current_dir(b.path())
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", b.path().join("no-global-config"))
            .env("RGIT_FAILPOINT", format!("{point}:error"))
            .args(["merge", "--no-commit", "side"])
            .output()?;
        assert_eq!(out.status.code(), Some(128), "{out:?}");
        assert!(std::str::from_utf8(&out.stderr)?.contains(point));
        assert!(b.path().join(".git/rgit-integration").is_file());
        integrate(a.path(), b.path(), &["merge", action], 0)?;
        assert!(!b.path().join(".git/rgit-integration").exists());
    }
    Ok(())
}

// upstream=t7600
#[cfg(target_os = "macos")]
#[test]
fn no_commit_checks_live_and_unmapped_apfs_changes() -> Result {
    let helper =
        Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/lifecycle_support/apfs_write_gate.py");
    for phase in ["live", "final-unmap"] {
        let root = fork(
            &[("mapped", "base\n")],
            &[("mapped", "base\n"), ("a", "ours")],
            &[("mapped", "side\n")],
        )?;
        let dir = root.path();
        let index = fs::read(dir.join(".git/index"))?;
        let out = std::process::Command::new("python3")
            .arg(&helper)
            .arg(dir)
            .arg(phase)
            .arg("::command::")
            .arg(env!("CARGO_BIN_EXE_rgit"))
            .arg("-C")
            .arg(dir)
            .args(["merge", "--no-commit", "side"])
            .output()?;
        assert!(out.status.success(), "{out:?}");
        let report = std::str::from_utf8(&out.stdout)?;
        if report.contains("STATUS SKIP") && std::env::var_os("CI").is_none() {
            eprintln!("{report}");
            continue;
        }
        assert!(
            report.contains("STATUS PASS APFS") && report.contains("RESULT 128 "),
            "{report}"
        );
        assert_eq!(index, fs::read(dir.join(".git/index"))?);
        assert_eq!(fs::read(dir.join("mapped"))?, b"base\n".map(|b| b ^ 1));
        for name in [
            "MERGE_HEAD",
            "MERGE_MSG",
            "ORIG_HEAD",
            "rgit-integration",
            "index.lock",
        ] {
            assert!(!dir.join(".git").join(name).exists(), "{name}");
        }
    }
    Ok(())
}

// PWR-879. Inserting a second "b" can align on either side of the original.
// Only the later placement leaves the insertion of "c" independent.
fn repeated_line_merge(with_conflict: bool) -> Result {
    let make = || {
        let mut base = vec![("repeat", "a\nb\na\n")];
        let mut left = vec![("repeat", "a\nc\nb\na\n")];
        let mut right = vec![("repeat", "y\na\nb\nb\na\n")];
        if with_conflict {
            base.push(("other", "base\n"));
            left.push(("other", "left\n"));
            right.push(("other", "right\n"));
        }
        fork(&base, &left, &right)
    };
    let (a, b) = (make()?, make()?);
    integrate(
        a.path(),
        b.path(),
        &["merge", "--no-commit", "side"],
        i32::from(with_conflict),
    )
}

#[test]
fn repeated_lines_merge_cleanly() -> Result {
    repeated_line_merge(false)
}

#[test]
fn repeated_lines_leave_only_genuine_conflict_stages() -> Result {
    repeated_line_merge(true)
}

#[test]
fn repeated_lines_match_conflict_marker_boundaries() -> Result {
    conflict(
        &[("f", "a\nb\nb\n")],
        &[("f", "a\nb\na\n")],
        &[("f", "y\na\ny\nb\nc\n")],
    )
}

#[test]
fn sparse_edits_span_more_than_four_thousand_lines() -> Result {
    let middle = (0..4100).map(|n| format!("line {n}\n")).collect::<String>();
    let base = format!("first\n{middle}last\n");
    let ours = format!("left\n{middle}end\n");
    let theirs = base.replace("line 100\n", "right\n");
    let make = || fork(&[("f", &base)], &[("f", &ours)], &[("f", &theirs)]);
    let (a, b) = (make()?, make()?);
    integrate(a.path(), b.path(), &["merge", "--no-commit", "side"], 0)
}

#[test]
fn clean_deletion_separates_nearby_conflicts() -> Result {
    let (base, left, right) = ("a\nx\nd\ny\nb\n", "A\nx\ny\nB\n", "Z\nx\nd\ny\nY\n");
    conflict(&[("f", base)], &[("f", left)], &[("f", right)])?;
    let repo = tempfile::tempdir()?;
    for (name, data) in [("o", base), ("a", left), ("b", right)] {
        fs::write(repo.path().join(name), data)?;
    }
    compare_output(repo.path(), &["merge-file", "-p", "a", "o", "b"], 2)?;
    Ok(())
}

#[test]
fn rename_content_conflicts_label_each_side_with_its_own_path() -> Result {
    let base = &[("old", "one\ntwo\nthree\nbase\nfour\nfive\nsix\n")];
    for (ours, theirs) in [("old", "new"), ("new", "old"), ("new", "new")] {
        let left = &[(ours, "one\ntwo\nthree\nleft\nfour\nfive\nsix\n")];
        let right = &[(theirs, "one\ntwo\nthree\nright\nfour\nfive\nsix\n")];
        let a = fork(base, left, right)?;
        let b = fork(base, left, right)?;
        for style in ["merge", "diff3", "zdiff3"] {
            for dir in [a.path(), b.path()] {
                git(dir, &["reset", "--hard", "main"])?;
                git(dir, &["config", "merge.conflictStyle", style])?;
            }
            integrate(a.path(), b.path(), &["merge", "--no-commit", "side"], 1)?;
            compare_output(
                b.path(),
                &["merge-tree", "--write-tree", "-z", "HEAD", "side"],
                1,
            )?;
        }
    }
    Ok(())
}
