//! PWR-694. Fresh fixtures from the clean-room behavioral catalog.
//! For writes C Git inspects both repositories, including rejected operations.
use std::{fs, path::Path};
use tempfile::{TempDir, tempdir};

use super::support::{Result, git, git_command, rgit, same};

const MATRIX: [(&str, &str); 4] = [
    ("sha1", "files"),
    ("sha256", "files"),
    ("sha1", "reftable"),
    ("sha256", "reftable"),
];

fn repo(hash: &str, backend: &str) -> Result<TempDir> {
    let dir = tempdir()?;
    let root = dir.path();
    git(
        root,
        &[
            "init",
            "-b",
            "main",
            &format!("--object-format={hash}"),
            &format!("--ref-format={backend}"),
        ],
    )?;
    git(root, &["config", "user.name", "Test"])?;
    git(root, &["config", "user.email", "test@example.invalid"])?;
    git(root, &["commit", "--allow-empty", "-m", "base"])?;
    git(root, &["branch", "early"])?;
    git(
        root,
        &[
            "commit",
            "--allow-empty",
            "-m",
            "tip's subject!",
            "-m",
            "details",
        ],
    )?;
    Ok(dir)
}

fn paired(hash: &str, backend: &str, run: impl FnOnce(&Path, &Path) -> Result) -> Result {
    let left = repo(hash, backend)?;
    let right = repo(hash, backend)?;
    run(left.path(), right.path())
}

fn inspect(left: &Path, right: &Path, args: &[&str]) -> Result {
    assert_eq!(
        git(left, args)?.stdout,
        git(right, args)?.stdout,
        "{args:?}"
    );
    Ok(())
}

fn change(left: &Path, right: &Path, args: &[&str], code: i32) -> Result {
    let expected = git_command(left).args(args).output()?;
    assert_eq!(
        expected.status.code(),
        Some(code),
        "git {args:?}: {expected:?}"
    );
    let actual = rgit(right, args)?;
    assert_eq!(
        actual.status.code(),
        Some(code),
        "rgit {args:?}: {actual:?}"
    );
    assert_eq!(actual.stdout, expected.stdout, "{args:?}");
    Ok(())
}

fn oid(root: &Path, name: &str) -> Result<String> {
    Ok(String::from_utf8(git(root, &["rev-parse", name])?.stdout)?
        .trim()
        .to_owned())
}

// upstream=t1403
// upstream=t1408
#[test]
fn show_ref_patterns_head_and_packed_overrides() -> Result {
    for (hash, backend) in MATRIX {
        let dir = repo(hash, backend)?;
        let root = dir.path();
        git(root, &["tag", "-a", "release/main", "-m", "milestone"])?;
        for args in [
            &["show-ref", "--head", "--branches", "--tags"][..],
            &["show-ref", "--head", "unmatched"],
            &["show-ref", "-d", "main"],
            &["show-ref", "--verify", "-s", "HEAD"],
            &["show-ref", "--verify", "-q", "main"],
            &["show-ref", "--verify", "--exists", "HEAD"],
            &["show-ref", "--verify", "-d", "refs/tags/release/main"],
        ] {
            same(root, args)?;
        }
        for action in [
            &["pack-refs", "--all"][..],
            &["update-ref", "refs/heads/early", "HEAD", "HEAD^"],
            &["refs", "optimize", "--all"],
            &["update-ref", "-d", "refs/heads/early", "HEAD"],
        ] {
            let before = oid(root, "HEAD")?;
            let result = rgit(root, action)?;
            assert!(result.status.success(), "{action:?}: {result:?}");
            assert_eq!(before, oid(root, "HEAD")?);
            same(root, &["show-ref", "-d"])?;
            same(root, &["refs", "verify", "--strict"])?;
        }
        same(root, &["show-ref", "--exists", "refs/heads/early"])?;
        assert!(
            !git_command(root)
                .args(["show-ref", "--verify", "refs/heads/early"])
                .output()?
                .status
                .success()
        );
    }
    Ok(())
}

// upstream=t1418
// upstream=t1421
#[test]
fn exact_reflogs_and_historical_writes() -> Result {
    for (hash, backend) in MATRIX {
        paired(hash, backend, |left, right| {
            let id = oid(left, "HEAD")?;
            let prior = oid(left, "early")?;
            let zero = "0".repeat(id.len());
            for name in ["HEAD", "main", "refs/heads/main", "refs/heads/missing"] {
                for separator in [None, Some("--"), Some("--end-of-options")] {
                    let mut args = vec!["reflog", "exists"];
                    args.extend(separator);
                    args.push(name);
                    same(right, &args)?;
                }
            }
            same(right, &["reflog", "exists"])?;
            same(right, &["reflog", "exists", "--unknown-option"])?;
            for (name, old, new, code) in [
                ("HEAD", "HEAD", id.as_str(), 128),
                ("main", &zero, &id, 128),
                ("refs/heads/main", &id, &prior, 0),
                ("HEAD", &zero, &prior, 0),
            ] {
                change(
                    left,
                    right,
                    &["reflog", "write", name, old, new, "  history   only "],
                    code,
                )?;
                assert_eq!(oid(right, "HEAD")?, id);
                if code == 0 {
                    inspect(
                        left,
                        right,
                        &["reflog", "show", "-1", "--format=%H %gs", name],
                    )?;
                    same(right, &["reflog", "show", "-1", "--format=%gs", name])?;
                }
            }
            Ok(())
        })?;
    }
    Ok(())
}

// upstream=t1419
// upstream=t1461
// upstream=t6300
// upstream=t6302
#[test]
fn list_exclusions_pagination_and_format_blocks() -> Result {
    for (hash, backend) in MATRIX {
        let dir = repo(hash, backend)?;
        let root = dir.path();
        git(root, &["branch", "topic/child"])?;
        git(root, &["tag", "-a", "release", "-m", "release notes"])?;
        git(root, &["update-ref", "ORIG_HEAD", "HEAD^"])?;
        git(root, &["pack-refs", "--all"])?;
        git(root, &["branch", "late"])?;
        for command in [&["for-each-ref"][..], &["refs", "list"]] {
            for options in [
                &["--include-root-refs", "--format=%(refname) %(symref)"][..],
                &[
                    "--exclude=refs/heads/topic",
                    "--exclude=refs/tags/*",
                    "--sort=-refname",
                ],
                &[
                    "--exclude=refs/heads/e*",
                    "--start-after=refs/heads/early",
                    "--count=2",
                ],
                &["--start-after=refs/heads/later", "--exclude=refs/tags"],
                &["--start-after=refs/heads/zzzz", "--sort=refname"],
                &["--start-after=refs/heads", "refs/tags"],
                &[
                    "--merged=HEAD",
                    "--no-merged=early",
                    "--format=%(refname) %(objecttype)",
                ],
                &["--contains=early", "--no-contains=HEAD", "--sort=refname"],
                &[
                    "--points-at=HEAD",
                    "--format=%(refname:short) %(contents:lines=1)",
                ],
                &[
                    "--omit-empty",
                    "--format=%(if:equals=main)%(refname:short)%(then)%(subject)%(end)",
                ],
                &["--format=%(align:22,right)%(refname:short)%(end) %(objectname:short=10)"],
                &[
                    "--shell",
                    "--format=%(align:20)%(subject)%(end) %(refname:short)",
                ],
                &["--perl", "--format=%(refname) %(subject)"],
                &["--python", "--format=%(refname) %(contents)"],
                &["--tcl", "--format=%(refname) %(subject)"],
                &["--ignore-case", "--format=%(refname)", "REFS/HEADS/TOPIC/*"],
            ] {
                same(root, &[command, options].concat())?;
            }
        }
    }
    Ok(())
}

// upstream=t1423
#[test]
fn migration_round_trip_keeps_refs_and_logs() -> Result {
    for hash in ["sha1", "sha256"] {
        paired(hash, "files", |left, right| {
            for backend in ["reftable", "files"] {
                let option = format!("--ref-format={backend}");
                let before = oid(right, "HEAD")?;
                let dry = rgit(right, &["refs", "migrate", &option, "--dry-run"])?;
                assert!(dry.status.success(), "{dry:?}");
                inspect(left, right, &["rev-parse", "--show-ref-format"])?;
                change(left, right, &["refs", "migrate", &option], 0)?;
                assert_eq!(oid(right, "HEAD")?, before);
                inspect(left, right, &["rev-parse", "--show-ref-format"])?;
                inspect(left, right, &["reflog", "show", "--format=%H %gs"])?;
                same(right, &["refs", "list", "--include-root-refs"])?;
                same(right, &["refs", "verify"])?;
                same(right, &["refs", "migrate", &option, "--dry-run"])?;
            }
            Ok(())
        })?;
    }
    Ok(())
}

// upstream=t1462
// upstream=t1464
// upstream=t1466
// upstream=t1467
#[test]
fn exact_refs_create_rename_and_guarded_delete() -> Result {
    for (hash, backend) in MATRIX {
        paired(hash, backend, |left, right| {
            let old = "refs/heads/draft";
            let new = "refs/heads/final";
            let other = "refs/review/logged";
            let zero = "0".repeat(oid(left, "HEAD")?.len());
            for root in [left, right] {
                git(root, &["symbolic-ref", "refs/heads/link", old])?;
            }
            for name in [
                "main",
                "HEAD",
                old,
                "refs/heads/link",
                "refs/heads/main",
                "FETCH_HEAD",
            ] {
                same(right, &["refs", "exists", name])?;
            }
            for (args, code) in [
                (&["refs", "create", old, &zero][..], 128),
                (&["refs", "create", "--message=", old, "HEAD"], 128),
                (
                    &["refs", "create", "--no-deref", "refs/heads/link", "HEAD"],
                    1,
                ),
                (
                    &[
                        "refs",
                        "create",
                        "--message=first",
                        "refs/heads/link",
                        "HEAD",
                    ],
                    0,
                ),
                (&["refs", "create", old, "early"], 1),
                (
                    &["refs", "delete", "--no-deref", "refs/heads/link", "early"],
                    1,
                ),
                (
                    &["refs", "delete", "--no-deref", "refs/heads/link", "HEAD"],
                    0,
                ),
                (&["refs", "create", "--create-reflog", other, "HEAD"], 0),
                (
                    &["refs", "update", "--message=second", old, "early", "HEAD"],
                    0,
                ),
                (&["refs", "update", old, "main", "main"], 1),
                (&["refs", "rename", old, "refs/heads/main"], 128),
                (&["refs", "rename", "--message=move", old, new], 0),
                (&["refs", "rename", old, new], 128),
                (&["refs", "delete", new, &zero], 128),
                (&["refs", "delete", new, "HEAD"], 1),
                (&["refs", "delete", "--message=", new], 128),
                (&["refs", "delete", "--message=done", new, "early"], 0),
            ] {
                change(left, right, args, code)?;
                inspect(left, right, &["show-ref", "--head"])?;
                if args.contains(&"--message=move") {
                    inspect(left, right, &["reflog", "show", "--format=%H %gs", new])?;
                    same(right, &["refs", "exists", old])?;
                }
            }
            inspect(left, right, &["reflog", "exists", other])?;
            same(right, &["refs", "exists", "refs/heads/link"])?;
            same(right, &["refs", "verify"])?;
            Ok(())
        })?;
    }
    Ok(())
}

// upstream=t3200
// upstream=t3204
#[test]
fn tracking_copy_move_and_previous_checkout_deletion() -> Result {
    for (hash, backend) in MATRIX {
        paired(hash, backend, |left, right| {
            for root in [left, right] {
                git(root, &["remote", "add", "origin", "../upstream"])?;
                git(root, &["update-ref", "refs/remotes/origin/topic", "early"])?;
            }
            for args in [
                &["branch", "--track", "watch", "origin/topic"][..],
                &["branch", "-c", "watch", "spare"],
                &["branch", "-m", "watch", "kept"],
                &["branch", "--set-upstream-to=main", "kept"],
                &["branch", "--unset-upstream", "spare"],
                &["branch", "-d", "spare"],
                &["branch", "--no-track", "scratch", "origin/topic"],
                &["branch", "-D", "scratch"],
            ] {
                change(left, right, args, 0)?;
                inspect(
                    left,
                    right,
                    &["branch", "--format=%(refname) %(objectname) %(upstream)"],
                )?;
            }
            for root in [left, right] {
                git(root, &["checkout", "early"])?;
                git(root, &["checkout", "main"])?;
            }
            change(
                left,
                right,
                &["branch", "--set-upstream-to", "main", "@{-1}"],
                0,
            )?;
            inspect(left, right, &["config", "--get", "branch.early.merge"])?;
            change(left, right, &["branch", "-D", "@{-1}"], 0)?;
            change(left, right, &["branch", "-D", "main"], 1)?;
            change(left, right, &["branch", "-d", "missing"], 1)?;
            inspect(left, right, &["config", "--get-regexp", "^branch[.]"])?;
            change(left, right, &["branch", "origin/topic", "main"], 0)?;
            change(left, right, &["branch", "-rd", "origin/topic"], 0)?;
            inspect(left, right, &["show-ref"])?;
            inspect(left, right, &["show-ref", "--head"])?;
            Ok(())
        })?;
    }
    Ok(())
}

// upstream=t3202
// upstream=t3203
#[test]
fn branch_views_remote_symbols_and_topology() -> Result {
    for (hash, backend) in MATRIX {
        let dir = repo(hash, backend)?;
        let root = dir.path();
        git(root, &["update-ref", "refs/remotes/origin/main", "HEAD"])?;
        git(
            root,
            &[
                "symbolic-ref",
                "refs/remotes/origin/HEAD",
                "refs/remotes/origin/main",
            ],
        )?;
        for args in [
            &["show-branch", "--list", "early", "main"][..],
            &["show-branch", "--list", "-r", "origin/main"],
            &["show-branch", "--list", "-a", "early"],
            &["show-branch", "--merge-base", "early", "main"],
            &["branch", "-a"],
            &["branch", "-r"],
            &["branch", "--show-current"],
            &["branch", "--merged", "early"],
            &["branch", "--no-merged", "early"],
            &["branch", "--contains", "main"],
            &["branch", "--points-at=early"],
            &[
                "branch",
                "--format=%(refname) %(ahead-behind:HEAD)",
                "--sort=ahead-behind:HEAD",
            ],
            &[
                "branch",
                "--format=%(refname) %(if)%(worktreepath)%(then)checked-out%(end)",
            ],
            &[
                "branch",
                "-a",
                "--sort=-refname",
                "--format=%(refname) %(objectname:short) %(symref)",
            ],
            &[
                "branch",
                "--sort=objectsize",
                "--format=%(HEAD) %(refname:short)",
            ],
            &[
                "branch",
                "--omit-empty",
                "--format=%(if)%(HEAD)%(then)%(refname)%(end)",
            ],
            &["branch", "--list", "-i", "E*"],
        ] {
            same(root, args)?;
        }
        git(root, &["checkout", "--detach", "early"])?;
        same(root, &["branch", "--show-current"])?;
        same(root, &["branch", "--list"])?;
    }
    Ok(())
}

fn diverge(root: &Path) -> Result {
    git(root, &["notes", "add", "-m", "seed"])?;
    git(
        root,
        &["update-ref", "refs/notes/incoming", "refs/notes/commits"],
    )?;
    git(root, &["notes", "add", "-f", "-m", "local"])?;
    git(
        root,
        &["notes", "--ref=incoming", "add", "-f", "-m", "remote"],
    )?;
    Ok(())
}

// upstream=t3309
#[test]
fn notes_edits_and_configured_merge_precedence() -> Result {
    for (hash, backend) in MATRIX {
        paired(hash, backend, |left, right| {
            for args in [
                &["notes", "add", "-m", "seed"][..],
                &["notes", "append", "-m", "line two"],
                &["notes", "copy", "HEAD", "early"],
                &["notes", "remove", "early"],
                &["notes", "prune", "--dry-run"],
                &["notes", "prune"],
                &["notes", "remove", "HEAD"],
            ] {
                change(left, right, args, 0)?;
                if args[1] == "add" {
                    change(left, right, &["notes", "add", "-m", "no overwrite"], 1)?;
                    change(left, right, &["notes", "copy", "HEAD", "HEAD"], 1)?;
                }
                inspect(left, right, &["notes", "list"])?;
                same(right, &["notes", "list"])?;
                same(right, &["notes", "show"])?;
            }
            change(left, right, &["notes", "remove", "HEAD"], 1)?;
            change(left, right, &["notes", "merge", "--abort"], 1)?;
            for root in [left, right] {
                diverge(root)?;
                git(root, &["config", "notes.mergeStrategy", "theirs"])?;
                git(root, &["config", "notes.special.mergeStrategy", "union"])?;
            }
            for (name, option) in [
                ("plain", None),
                ("special", None),
                ("sorted", Some("--strategy=cat_sort_uniq")),
                ("override", Some("--strategy=ours")),
            ] {
                let full = format!("refs/notes/{name}");
                for root in [left, right] {
                    git(root, &["update-ref", &full, "refs/notes/commits"])?;
                    git(root, &["config", "core.notesRef", &full])?;
                }
                same(right, &["notes", "get-ref"])?;
                let mut args = vec!["notes", "merge"];
                args.extend(option);
                args.push("incoming");
                change(left, right, &args, 0)?;
                inspect(left, right, &["notes", "show"])?;
                inspect(left, right, &["log", "-1", "--format=%s", &full])?;
            }
            same(right, &["notes", "merge", "--strategy=unknown", "incoming"])?;
            Ok(())
        })?;
    }
    Ok(())
}

// upstream=t3310
// upstream=t3320
#[test]
fn manual_resolution_and_competing_worktrees() -> Result {
    for (hash, backend) in MATRIX {
        paired(hash, backend, |left, right| {
            for root in [left, right] {
                diverge(root)?;
                git(root, &["worktree", "add", "-b", "linked", "peer"])?;
            }
            for args in [
                &["notes", "merge", "--commit", "--abort"][..],
                &["notes", "merge", "--commit", "--strategy=ours"],
                &["notes", "merge", "--abort", "--strategy=union"],
            ] {
                same(right, args)?;
            }
            let id = oid(left, "HEAD")?;
            let file = Path::new(".git/NOTES_MERGE_WORKTREE").join(id);
            for finish in ["--abort", "--commit"] {
                change(left, right, &["notes", "merge", "incoming"], 1)?;
                assert_eq!(fs::read(left.join(&file))?, fs::read(right.join(&file))?);
                // C Git leaves a private conflict directory after rejecting
                // the second writer. Clear that fixture before the next trial.
                change(
                    &left.join("peer"),
                    &right.join("peer"),
                    &["notes", "merge", "incoming"],
                    128,
                )?;
                assert!(
                    !right
                        .join(".git/worktrees/peer/NOTES_MERGE_WORKTREE")
                        .exists()
                );
                if left
                    .join(".git/worktrees/peer/NOTES_MERGE_WORKTREE")
                    .exists()
                {
                    git(&left.join("peer"), &["notes", "merge", "--abort"])?;
                }
                for root in [left, right] {
                    fs::write(root.join(&file), b"chosen\n")?;
                }
                change(left, right, &["notes", "merge", finish], 0)?;
                inspect(left, right, &["notes", "show"])?;
                assert!(!right.join(&file).exists());
            }
            git(right, &["fsck", "--strict"])?;
            Ok(())
        })?;
    }
    Ok(())
}

#[test]
fn stdin_patterns_and_missing_ref_lines() -> Result {
    use std::{
        io::Write,
        process::{Command, Stdio},
    };
    let dir = repo("sha1", "files")?;
    let root = dir.path();
    for (args, input) in [
        (
            &["show-ref", "--exclude-existing=refs/heads/"][..],
            b"old refs/heads/main\nnext refs/heads/new^{}\nrefs/tags/skip\n".as_slice(),
        ),
        (
            &["refs", "list", "--stdin", "--format=%(refname)"],
            b"refs/heads/e*\n",
        ),
        (
            &["for-each-ref", "--stdin", "--exclude=refs/heads/early"],
            b"refs/heads\n",
        ),
    ] {
        let run = |mut process: Command| -> Result<Vec<u8>> {
            let mut child = process
                .args(args)
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .spawn()?;
            child
                .stdin
                .take()
                .ok_or("missing input pipe")?
                .write_all(input)?;
            let output = child.wait_with_output()?;
            assert!(output.status.success(), "{args:?}: {output:?}");
            Ok(output.stdout)
        };
        let mut actual = Command::new(env!("CARGO_BIN_EXE_rgit"));
        actual
            .current_dir(root)
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", root.join("no-global-config"));
        assert_eq!(run(actual)?, run(git_command(root))?, "{args:?}");
    }
    Ok(())
}

#[cfg(debug_assertions)]
#[test]
fn interrupted_log_append_and_rename_preserve_previous_state() -> Result {
    use crate::lifecycle_support::{crash, observe};
    use std::process::Command;
    for (hash, backend) in MATRIX {
        let dir = repo(hash, backend)?;
        let root = dir.path();
        let git_dir = root.join(".git");
        let id = oid(root, "main")?;
        for (args, point) in [
            (
                &["reflog", "write", "refs/heads/main", &id, &id, "marker"][..],
                if backend == "files" {
                    "reflog-write.before-append"
                } else {
                    "reftable.table-written"
                },
            ),
            (
                &["refs", "rename", "refs/heads/early", "refs/heads/new"],
                if backend == "files" {
                    "branch.before-publish"
                } else {
                    "branch.reftable-before-publish"
                },
            ),
            (
                &["branch", "--track", "observer", "main"],
                "config.before-publish",
            ),
        ] {
            let before = git(root, &["show-ref", "--head"])?.stdout;
            let logs = git(root, &["reflog", "show", "--format=%H %gs", "main"])?.stdout;
            let config = fs::read(git_dir.join("config"))?;
            assert!(observe::locks(&git_dir)?.is_empty());
            let mut cmd = Command::new(env!("CARGO_BIN_EXE_rgit"));
            cmd.arg("-C")
                .arg(root)
                .args(args)
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .env("GIT_CONFIG_GLOBAL", root.join("no-global-config"));
            crash::with_failpoint(&mut cmd, point);
            crash::expect_abort(&cmd.output()?, point)?;
            assert_eq!(before, git(root, &["show-ref", "--head"])?.stdout);
            assert_eq!(
                logs,
                git(root, &["reflog", "show", "--format=%H %gs", "main"])?.stdout
            );
            assert_eq!(config, fs::read(git_dir.join("config"))?);
            // All locks in this isolated fixture belong to the exited child.
            for lock in observe::locks(&git_dir)? {
                fs::remove_file(lock)?;
            }
            let retry = rgit(root, args)?;
            assert!(retry.status.success(), "{args:?}: {retry:?}");
        }
        assert_eq!(oid(root, "observer")?, id);
        assert_eq!(oid(root, "new")?, oid(root, "HEAD^")?);
        assert_eq!(
            git(root, &["reflog", "show", "-1", "--format=%gs", "main"])?.stdout,
            b"marker\n"
        );
    }
    Ok(())
}

#[cfg(target_os = "macos")]
#[test]
fn ref_writes_leave_live_and_final_unmap_apfs_edits_intact() -> Result {
    for backend in ["files", "reftable"] {
        for phase in ["live", "final-unmap"] {
            let dir = repo("sha256", backend)?;
            let root = dir.path();
            let id = oid(root, "HEAD")?;
            fs::write(root.join("mapped"), vec![b'a'; 16384])?;
            git(root, &["add", "mapped"])?;
            let index = fs::read(root.join(".git/index"))?;
            let mut cmd = std::process::Command::new("python3");
            cmd.arg("-I")
                .arg(
                    Path::new(env!("CARGO_MANIFEST_DIR"))
                        .join("tests/lifecycle_support/apfs_write_gate.py"),
                )
                .arg(root)
                .arg(phase);
            for args in [
                &["refs", "create", "refs/heads/draft", "HEAD"][..],
                &["refs", "rename", "refs/heads/draft", "refs/heads/final"],
                &["reflog", "write", "refs/heads/final", &id, &id, "mapped"],
                &["branch", "--track", "observer", "final"],
                &["branch", "-d", "observer"],
                &["refs", "delete", "refs/heads/final", &id],
            ] {
                cmd.args(["::command::", env!("CARGO_BIN_EXE_rgit"), "-C"])
                    .arg(root)
                    .args(args);
            }
            let output = cmd.output()?;
            let report = String::from_utf8(output.stdout)?;
            if report.contains("STATUS SKIP") && std::env::var_os("CI").is_none() {
                eprintln!("{report}");
                continue;
            }
            assert!(
                output.status.success() && report.contains("STATUS PASS"),
                "{report}: {:?}",
                output.stderr
            );
            assert_eq!(report.matches("RESULT 0 ").count(), 6, "{report}");
            assert_eq!(index, fs::read(root.join(".git/index"))?);
            assert_eq!(fs::read(root.join("mapped"))?, vec![b'a' ^ 1; 16384]);
            assert_eq!(id, oid(root, "HEAD")?);
        }
    }
    Ok(())
}
