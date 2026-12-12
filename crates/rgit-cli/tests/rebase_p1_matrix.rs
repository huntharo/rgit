//! Independent histories for the P1 t34xx catalog. C Git observes both
//! repositories. A later committer clock makes accidental rewrites visible.
use crate::lifecycle_support::proc::{DEADLINE, Result, describe, identity, isolate, run_within};
use std::{
    fs,
    path::PathBuf,
    process::{Command, Output},
};

const RGIT: &str = env!("CARGO_BIN_EXE_rgit");
struct Repo {
    dir: tempfile::TempDir,
    tool: &'static str,
}
impl Repo {
    fn path(&self) -> PathBuf {
        self.dir.path().join("repo")
    }
    fn command(&self, tool: &str) -> Command {
        let mut cmd = Command::new(tool);
        isolate(&mut cmd, self.dir.path());
        identity(&mut cmd, 1700000000);
        cmd.current_dir(self.path())
            .env("GIT_EDITOR", ":")
            .env("GIT_SEQUENCE_EDITOR", ":")
            .env_remove("GIT_CONFIG_PARAMETERS")
            .env("LC_ALL", "C");
        cmd
    }
    fn run(&self, args: &[&str]) -> Command {
        let mut cmd = self.command(self.tool);
        cmd.env("GIT_COMMITTER_DATE", "1700010000 +0000").args(args);
        cmd
    }
    fn git(&self, args: &[&str]) -> Result<Vec<u8>> {
        Ok(check(self.command("git").args(args), 0)?.stdout)
    }
    fn ok(&self, args: &[&str]) -> Result {
        check(&mut self.run(args), 0)?;
        Ok(())
    }
    fn write(&self, name: &str, data: &str) -> Result {
        fs::write(self.path().join(name), data)?;
        Ok(())
    }
    fn commit(&self, path: &str, text: &str, message: &str) -> Result {
        self.write(path, text)?;
        self.git(&["add", "-A"])?;
        self.git(&["commit", "-qm", message])?;
        Ok(())
    }
    fn diverge(&self, conflict: bool) -> Result {
        self.git(&["switch", "-qc", "topic"])?;
        self.commit("a", "topic\n", "résumé – 東京\n\nλ body")?;
        self.commit("b", "tail\n", "tail")?;
        self.git(&["switch", "-q", "main"])?;
        self.commit(if conflict { "a" } else { "upstream" }, "main\n", "advance")?;
        self.git(&["switch", "-q", "topic"])?;
        Ok(())
    }
    fn linear(&self) -> Result {
        self.commit("b", "b\n", "middle")?;
        self.commit("c", "c\n", "last")
    }
    fn graph(&self) -> Result {
        self.diverge(false)?;
        self.git(&["switch", "-qc", "side", "base"])?;
        self.commit("side", "side\n", "parallel")?;
        self.git(&["switch", "-q", "topic"])?;
        self.git(&["merge", "--no-ff", "-m", "combine", "side"])?;
        self.commit("after", "after\n", "after")
    }
    fn stop(&self, flags: &[&str]) -> Result {
        self.diverge(true)?;
        check(self.run(&["rebase"]).args(flags).arg("main"), 1)?;
        assert!(!self.git(&["ls-files", "-u"])?.is_empty());
        assert_eq!(
            self.git(&["rev-parse", "REBASE_HEAD"])?,
            self.git(&["rev-parse", "topic~"])?
        );
        Ok(())
    }
    fn snapshot(&self) -> Result<Vec<Vec<u8>>> {
        let mut data = vec![];
        for args in [
            &["rev-parse", "HEAD"][..],
            &["for-each-ref", "--format=%(refname) %(objectname)"],
            &["status", "--porcelain=v1", "-b"],
            &["ls-files", "-s"],
            &["diff", "--binary"],
        ] {
            data.push(self.git(args)?);
        }
        Ok(data)
    }
    #[cfg(unix)]
    fn editor(&self, name: &str, body: &str) -> Result<PathBuf> {
        let script = self.dir.path().join(name);
        crate::support::write_executable(&script, format!("#!/bin/sh\nset -eu\n{body}\n"))?;
        Ok(script)
    }
}
fn check(cmd: &mut Command, code: i32) -> Result<Output> {
    let out = run_within(cmd, DEADLINE)?;
    assert_eq!(out.status.code(), Some(code), "{cmd:?} {}", describe(&out));
    Ok(out)
}
fn pair(hash: &str, refs: &str, scenario: impl Fn(&Repo) -> Result) -> Result {
    let mut expected: Option<Vec<Vec<u8>>> = None;
    for tool in ["git", RGIT] {
        let r = Repo {
            dir: tempfile::tempdir()?,
            tool,
        };
        fs::create_dir(r.path())?;
        r.git(&[
            "init",
            "-qb",
            "main",
            "--object-format",
            hash,
            "--ref-format",
            refs,
        ])?;
        // C Git can leave an unreachable temporary root referencing the
        // empty tree. Give both fixtures that object before strict fsck.
        r.git(&["mktree"])?;
        r.write("local", "original\n")?;
        r.commit("a", "root\n", "initial")?;
        r.git(&["tag", "base"])?;
        scenario(&r)?;
        r.git(&["fsck", "--strict"])?;
        for name in ["rgit-integration", "rebase-merge"] {
            assert!(
                !r.path().join(".git").join(name).exists(),
                "{tool} left {name}"
            );
        }
        let actual = r.snapshot()?;
        if let Some(expected) = &expected {
            for (a, b) in actual.iter().zip(expected) {
                assert_eq!(
                    a,
                    b,
                    "{hash}/{refs}: {} vs {}",
                    String::from_utf8_lossy(a),
                    String::from_utf8_lossy(b)
                );
            }
        } else {
            expected = Some(actual);
        }
    }
    Ok(())
}
fn compare(scenario: impl Fn(&Repo) -> Result) -> Result {
    pair("sha1", "files", scenario)
}

// upstream=t3400
#[test]
fn onto_selects_only_the_requested_suffix() -> Result {
    for hash in ["sha1", "sha256"] {
        for refs in ["files", "reftable"] {
            pair(hash, refs, |r| {
                r.diverge(false)?;
                r.git(&["repack", "-ad"])?;
                r.ok(&["rebase", "--onto", "main", "topic~"])?;
                assert_eq!(
                    r.git(&["rev-parse", "HEAD^"])?,
                    r.git(&["rev-parse", "main"])?
                );
                Ok(())
            })?;
        }
    }
    Ok(())
}

// upstream=t3401
#[test]
fn modification_follows_upstream_rename() -> Result {
    compare(|r| {
        r.git(&["switch", "-qc", "topic"])?;
        r.commit("a", "edit\n", "edit old path")?;
        r.git(&["switch", "main"])?;
        r.git(&["mv", "a", "renamed"])?;
        r.git(&["commit", "-qm", "move"])?;
        r.ok(&["rebase", "--merge", "main", "topic"])?;
        assert_eq!(fs::read(r.path().join("renamed"))?, b"edit\n");
        Ok(())
    })
}

// upstream=t3403
#[test]
fn skip_preserves_tail_and_quit_preserves_index() -> Result {
    for action in ["--skip", "--quit", "--abort"] {
        compare(|r| {
            r.stop(&[])?;
            let stages = r.git(&["ls-files", "-u"])?;
            r.ok(&["rebase", action])?;
            if action == "--quit" {
                assert_eq!(r.git(&["ls-files", "-u"])?, stages);
                assert_eq!(
                    r.git(&["rev-parse", "REBASE_HEAD"])?,
                    r.git(&["rev-parse", "topic~"])?
                );
                assert!(r.path().join(".git/MERGE_MSG").is_file());
            }
            Ok(())
        })?;
    }
    Ok(())
}

// upstream=t3405
#[test]
fn invalid_onto_cannot_switch_branches() -> Result {
    compare(|r| {
        r.diverge(false)?;
        let before = r.snapshot()?;
        check(
            &mut r.run(&["rebase", "--onto", "missing", "base", "main"]),
            128,
        )?;
        assert_eq!(before, r.snapshot()?);
        Ok(())
    })
}

// upstream=t3406
// upstream=t3434
#[test]
fn replay_preserves_multiline_utf8_message_and_author() -> Result {
    compare(|r| {
        r.diverge(false)?;
        let msg = r.git(&["log", "-1", "--format=%an%n%at%n%B", "HEAD^"])?;
        r.ok(&["rebase", "main"])?;
        assert_eq!(
            msg,
            r.git(&["log", "-1", "--format=%an%n%at%n%B", "HEAD^"])?
        );
        Ok(())
    })
}

// upstream=t3412
#[test]
fn root_replay_with_and_without_new_parent() -> Result {
    for onto in [false, true] {
        compare(|r| {
            r.linear()?;
            if onto {
                r.git(&["switch", "--orphan", "newroot"])?;
                r.commit("fresh", "fresh\n", "new root")?;
                r.ok(&["rebase", "--root", "--onto", "newroot", "main"])?;
            } else {
                r.ok(&["rebase", "--root"])?;
            }
            Ok(())
        })?;
    }
    Ok(())
}

// upstream=t3415
#[test]
fn autosquash_moves_non_adjacent_fixup() -> Result {
    for flag in ["--autosquash", "--no-autosquash"] {
        compare(|r| {
            r.linear()?;
            r.commit("b", "corrected\n", "fixup! middle")?;
            r.ok(&["rebase", "-i", flag, "base"])?;
            Ok(())
        })?;
    }
    Ok(())
}

// upstream=t3418
// upstream=t3428
#[test]
fn signoff_survives_conflict_and_continue() -> Result {
    compare(|r| {
        r.stop(&["--signoff"])?;
        r.write("a", "resolved\n")?;
        r.git(&["add", "a"])?;
        r.ok(&["rebase", "--continue"])?;
        let log = r.git(&["log", "--format=%B", "main..HEAD"])?;
        assert_eq!(
            String::from_utf8_lossy(&log)
                .matches("Signed-off-by:")
                .count(),
            2
        );
        Ok(())
    })
}

// upstream=t3420
#[test]
fn autostash_restores_tracked_changes_without_consuming_an_older_stash() -> Result {
    for abort in [false, true] {
        compare(|r| {
            r.diverge(abort)?;
            r.write("local", "older\n")?;
            r.git(&["stash", "push", "-m", "older"])?;
            r.write("local", "pending\n")?;
            check(
                &mut r.run(&["rebase", "--autostash", "main"]),
                i32::from(abort),
            )?;
            if abort {
                r.ok(&["rebase", "--abort"])?;
            }
            assert_eq!(fs::read(r.path().join("local"))?, b"pending\n");
            Ok(())
        })?;
    }
    Ok(())
}

// upstream=t3421
// upstream=t3425
// upstream=t3430
#[test]
fn flatten_and_recreate_a_fork_and_join() -> Result {
    for flag in ["--no-rebase-merges", "--rebase-merges"] {
        compare(|r| {
            r.graph()?;
            r.ok(&["rebase", flag, "main"])?;
            assert_eq!(
                r.git(&["rev-list", "--count", "--merges", "main..HEAD"])?,
                if flag == "--rebase-merges" {
                    b"1\n"
                } else {
                    b"0\n"
                }
            );
            Ok(())
        })?;
    }
    Ok(())
}

// upstream=t3422
#[test]
fn incompatible_backends_refuse_before_writing() -> Result {
    compare(|r| {
        r.diverge(false)?;
        let before = r.snapshot()?;
        for flag in [
            "--merge",
            "--interactive",
            "--rebase-merges",
            "--update-refs",
        ] {
            let out = check(&mut r.run(&["rebase", "--apply", flag, "main"]), 128)?;
            assert!(String::from_utf8_lossy(&out.stderr).contains(
                if matches!(flag, "--merge" | "--interactive") {
                    "cannot be used together"
                } else {
                    "requires the merge backend"
                }
            ));
            assert_eq!(before, r.snapshot()?);
        }
        Ok(())
    })
}

// upstream=t3432
#[test]
fn force_rebase_and_no_ff_recreate_unchanged_picks() -> Result {
    for flag in ["-f", "--force-rebase", "--no-ff", "--ff"] {
        compare(|r| {
            r.linear()?;
            let old = r.git(&["rev-parse", "HEAD"])?;
            r.ok(&["rebase", flag, "base"])?;
            assert_eq!(r.git(&["rev-parse", "HEAD"])? == old, flag == "--ff");
            Ok(())
        })?;
    }
    Ok(())
}

// upstream=t3438
#[test]
fn damaged_original_head_blocks_abort_until_repaired() -> Result {
    compare(|r| {
        r.stop(&[])?;
        let path = r.path().join(".git/rebase-merge/orig-head");
        let original = fs::read(&path)?;
        fs::write(&path, b"invalid\n")?;
        let before = r.snapshot()?;
        assert!(
            !run_within(&mut r.run(&["rebase", "--abort"]), DEADLINE)?
                .status
                .success()
        );
        assert_eq!(before, r.snapshot()?);
        fs::write(path, original)?;
        r.ok(&["rebase", "--abort"])
    })
}

// upstream=t3440
#[test]
fn repeated_trailers_are_added_in_order() -> Result {
    let help = run_within(Command::new("git").args(["rebase", "-h"]), DEADLINE)?;
    if ![help.stdout, help.stderr]
        .concat()
        .windows(7)
        .any(|w| w == b"trailer")
    {
        eprintln!("SKIP: C Git lacks rebase --trailer");
        return Ok(());
    }
    compare(|r| {
        r.linear()?;
        r.ok(&[
            "rebase",
            "--root",
            "--trailer",
            "Review=Jörg",
            "--trailer",
            "Ticket: 659",
        ])?;
        let log = r.git(&["log", "--format=%B"])?;
        assert_eq!(
            String::from_utf8_lossy(&log)
                .matches("Review: Jörg\nTicket: 659")
                .count(),
            3
        );
        Ok(())
    })
}

// upstream=t3423
// upstream=t3451
// upstream=t3453
// upstream=t3454
// upstream=t3455
#[cfg(unix)]
#[test]
fn todo_edits_rewrite_messages_and_parentage() -> Result {
    for action in ["reword", "fixup", "drop", "squash"] {
        compare(|r| {
            r.linear()?;
            r.commit("tail", "tail\n", "after")?;
            let todo = r.editor(
                "sequence",
                &format!(
                    r#"sed '2s/^pick/{action}/' "$1" >"$1.tmp"
mv "$1.tmp" "$1""#
                ),
            )?;
            let message = r.editor("message", r#"printf 'nëw subject\n\nbody\n' >"$1""#)?;
            check(
                r.run(&["rebase", "-i", "base"])
                    .env("GIT_SEQUENCE_EDITOR", todo)
                    .env("GIT_EDITOR", message),
                0,
            )?;
            Ok(())
        })?;
    }
    Ok(())
}

// upstream=t3452
#[cfg(unix)]
#[test]
fn edit_stop_accepts_a_split_before_replaying_the_tail() -> Result {
    compare(|r| {
        r.write("first", "first\n")?;
        r.commit("second", "second\n", "combined")?;
        r.commit("tail", "tail\n", "after")?;
        let todo = r.editor(
            "split",
            r#"sed '1s/^pick/edit/' "$1" >"$1.tmp"
mv "$1.tmp" "$1""#,
        )?;
        check(
            r.run(&["rebase", "-i", "base"])
                .env("GIT_SEQUENCE_EDITOR", todo),
            0,
        )?;
        assert!(r.path().join(".git/rebase-merge").exists());
        r.git(&["reset", "--mixed", "HEAD^"])?;
        for path in ["first", "second"] {
            r.git(&["add", path])?;
            r.git(&["commit", "-qm", path])?;
        }
        r.ok(&["rebase", "--continue"])
    })
}

// upstream=t3435
#[test]
fn unsigned_override_and_signed_ssh_replay() -> Result {
    compare(|r| {
        r.linear()?;
        r.git(&["config", "commit.gpgSign", "true"])?;
        r.ok(&["rebase", "-f", "--no-gpg-sign", "base"])
    })?;
    let keydir = tempfile::tempdir()?;
    let key = keydir.path().join("signer");
    if Command::new("ssh-keygen").arg("-?").output().is_err() {
        eprintln!("SKIP signed case: ssh-keygen unavailable");
        return Ok(());
    }
    check(
        Command::new("ssh-keygen")
            .args(["-q", "-t", "ed25519", "-N", "", "-f"])
            .arg(&key),
        0,
    )?;
    compare(|r| {
        r.linear()?;
        r.git(&["config", "gpg.format", "ssh"])?;
        check(
            r.command("git")
                .args(["config", "user.signingKey"])
                .arg(&key),
            0,
        )?;
        r.ok(&["rebase", "-f", "--gpg-sign", "base"])?;
        let commit = r.git(&["cat-file", "commit", "HEAD"])?;
        assert!(String::from_utf8_lossy(&commit).contains("gpgsig -----BEGIN SSH SIGNATURE-----"));
        Ok(())
    })
}

fn has_history(subcommand: &str) -> Result<bool> {
    let dir = tempfile::tempdir()?;
    let mut git = Command::new("git");
    isolate(&mut git, dir.path());
    let help = run_within(
        git.current_dir(dir.path()).args(["history", "-h"]),
        DEADLINE,
    )?;
    let bytes = [help.stdout, help.stderr].concat();
    Ok(String::from_utf8_lossy(&bytes).contains(&format!("history {subcommand} ")))
}

// upstream=t3450
// upstream=t3455
#[test]
fn history_requires_a_subcommand_and_reports_missing_squash() -> Result {
    let available = has_history("drop")?;
    let squash = has_history("squash")?;
    compare(|r| {
        r.linear()?;
        let before = r.snapshot()?;
        for args in [&["history"][..], &["history", "squash", "HEAD~1", "HEAD"]] {
            if args.len() > 1 && squash {
                continue;
            }
            let out = run_within(&mut r.run(args), DEADLINE)?;
            assert!(!out.status.success());
            if available || r.tool == RGIT {
                assert_eq!(out.status.code(), Some(129));
            }
            assert_eq!(r.snapshot()?, before);
        }
        Ok(())
    })
}

// upstream=t3451
// upstream=t3452
// upstream=t3453
// upstream=t3454
#[test]
fn experimental_history_rewrites_the_selected_commit_and_descendants() -> Result {
    use std::{io::Write, process::Stdio};
    for action in ["drop", "fixup", "split", "reword"] {
        if !has_history(action)? {
            eprintln!("SKIP direct history {action}: unavailable in C Git");
            continue;
        }
        compare(|r| {
            r.write("part", "one\n")?;
            r.commit("other", "two\n", "combined")?;
            r.commit("tail", "three\n", "later")?;
            let mut cmd = r.run(&["history", action, "HEAD~1"]);
            if action == "fixup" {
                r.write("extra", "staged\n")?;
                r.git(&["add", "extra"])?;
            }
            if action == "split" {
                let mut child = cmd
                    .args(["--", "part"])
                    .stdin(Stdio::piped())
                    .stdout(Stdio::piped())
                    .stderr(Stdio::piped())
                    .spawn()?;
                child
                    .stdin
                    .take()
                    .ok_or("missing pipe")?
                    .write_all(b"y\n")?;
                let output = crate::lifecycle_support::proc::finish(child, DEADLINE)?;
                assert!(output.status.success(), "{}", describe(&output));
            } else {
                #[cfg(unix)]
                if action == "reword" {
                    cmd.env(
                        "GIT_EDITOR",
                        r.editor("rewrite", r#"printf 'new title\n' >"$1""#)?,
                    );
                }
                check(&mut cmd, 0)?;
            }
            Ok(())
        })?;
    }
    Ok(())
}

// upstream=t3427
#[test]
fn subtree_replay_keeps_the_destination_prefix() -> Result {
    compare(|r| {
        r.linear()?;
        r.git(&["switch", "--orphan", "vendor"])?;
        fs::create_dir(r.path().join("lib"))?;
        r.write("lib/local", "original\n")?;
        r.commit("lib/a", "root\n", "import")?;
        r.git(&["switch", "main"])?;
        r.ok(&["rebase", "-Xsubtree=lib", "--onto", "vendor", "base"])?;
        assert_eq!(fs::read(r.path().join("lib/c"))?, b"c\n");
        Ok(())
    })
}

#[test]
fn history_publication_respects_foreign_locks() -> Result {
    compare(|r| {
        r.linear()?;
        if r.tool == RGIT {
            let before = r.snapshot()?;
            let lock = r.path().join(".git/refs/heads/main.lock");
            fs::write(&lock, b"unrelated")?;
            assert!(
                !run_within(&mut r.run(&["history", "reword", "HEAD~"]), DEADLINE)?
                    .status
                    .success()
            );
            assert_eq!(before, r.snapshot()?);
            assert_eq!(fs::read(&lock)?, b"unrelated");
            fs::remove_file(lock)?;
        }
        Ok(())
    })
}

#[test]
fn history_publication_failure_leaves_a_retryable_head_and_index() -> Result {
    compare(|r| {
        r.linear()?;
        if r.tool == RGIT {
            let before = r.snapshot()?;
            let out = run_within(
                r.run(&["history", "reword", "HEAD~"])
                    .env("RGIT_FAILPOINT", "integration.history-before-ref:error"),
                DEADLINE,
            )?;
            assert!(!out.status.success());
            assert_eq!(before, r.snapshot()?);
            r.ok(&["history", "reword", "HEAD~"])?;
        } else {
            r.ok(&["rebase", "-f", "base"])?;
        }
        Ok(())
    })
}

#[cfg(target_os = "macos")]
#[test]
fn history_and_autostash_observe_live_and_unmapped_apfs_writes() -> Result {
    for phase in ["live", "final-unmap"] {
        let r = Repo {
            dir: tempfile::tempdir()?,
            tool: RGIT,
        };
        fs::create_dir(r.path())?;
        r.git(&["init", "-qb", "main"])?;
        r.commit("mapped", "before\n", "base")?;
        r.linear()?;
        let old = r.git(&["rev-parse", "HEAD"])?;
        let helper = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests/lifecycle_support/apfs_write_gate.py");
        let out = check(
            r.command("python3")
                .arg("-I")
                .arg(helper)
                .arg(r.path())
                .arg(phase)
                .args([
                    "::command::",
                    RGIT,
                    "history",
                    "drop",
                    "HEAD~",
                    "::command::",
                    RGIT,
                    "rebase",
                    "--autostash",
                    "-f",
                    "HEAD~2",
                ]),
            0,
        )?;
        let text = String::from_utf8(out.stdout)?;
        if text.contains("STATUS SKIP") && std::env::var_os("CI").is_none() {
            eprintln!("{text}");
            continue;
        }
        assert!(text.contains("STATUS PASS APFS"), "{text}");
        assert!(
            text.contains("RESULT 128 ") && text.contains("RESULT 0 "),
            "{text}"
        );
        assert_eq!(old, r.git(&["rev-parse", "HEAD"])?);
        assert_eq!(
            fs::read(r.path().join("mapped"))?,
            b"before\n".map(|b| b ^ 1)
        );
        assert!(r.git(&["stash", "list"])?.is_empty());
    }
    Ok(())
}

// upstream=t3405
#[cfg(unix)]
#[test]
fn rejected_sequence_editor_cannot_publish_a_partial_todo() -> Result {
    compare(|r| {
        r.linear()?;
        let before = r.snapshot()?;
        let editor = r.editor(
            "reject",
            r#"printf 'drop invalid\n' >"$1"
exit 9"#,
        )?;
        let out = run_within(
            r.run(&["rebase", "-i", "HEAD^"])
                .env("GIT_SEQUENCE_EDITOR", editor),
            DEADLINE,
        )?;
        assert!(!out.status.success());
        assert_eq!(before, r.snapshot()?);
        Ok(())
    })
}

// upstream=t3427
#[test]
fn subtree_skip_resumes_with_the_same_prefix() -> Result {
    compare(|r| {
        r.linear()?;
        r.git(&["switch", "--orphan", "vendor"])?;
        fs::create_dir(r.path().join("lib"))?;
        r.write("lib/local", "original\n")?;
        r.write("lib/b", "b\n")?;
        r.commit("lib/a", "root\n", "import")?;
        r.git(&["switch", "main"])?;
        check(
            &mut r.run(&[
                "rebase",
                "-Xsubtree=lib",
                "--empty=stop",
                "--onto",
                "vendor",
                "base",
            ]),
            1,
        )?;
        r.ok(&["rebase", "--skip"])?;
        assert_eq!(fs::read(r.path().join("lib/c"))?, b"c\n");
        Ok(())
    })
}
