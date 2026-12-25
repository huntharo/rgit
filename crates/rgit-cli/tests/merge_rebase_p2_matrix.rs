//! PWR-706. Suite names are catalog metadata. All histories and input bytes
//! are independent. Git observes both sides, including intermediate stops.
use crate::lifecycle_support::proc::{DEADLINE, Result, describe, finish, identity, isolate};
use std::{
    fs,
    path::PathBuf,
    process::{Command, Stdio},
};

struct Repo {
    home: tempfile::TempDir,
    tool: &'static str,
}

impl Repo {
    fn root(&self) -> PathBuf {
        self.home.path().join("repo")
    }

    fn run(
        &self,
        tool: &str,
        args: &[&str],
        code: i32,
        input: &[u8],
        clock: i64,
    ) -> Result<Vec<u8>> {
        let mut cmd = Command::new(tool);
        isolate(&mut cmd, self.home.path());
        identity(&mut cmd, 1700000000);
        cmd.current_dir(self.root())
            .args(args)
            .env("GIT_COMMITTER_DATE", format!("{clock} +0000"))
            .env("RGIT_EXEC_TRACE", self.home.path().join("exec-trace"))
            .env("GIT_EDITOR", ":")
            .env("GIT_SEQUENCE_EDITOR", ":")
            .env_remove("GIT_CONFIG_PARAMETERS");
        let out = if crate::support::can_run_in_process(&cmd) {
            crate::support::in_process(&cmd, input)?
        } else {
            let answers = self.home.path().join("answers");
            fs::write(&answers, input)?;
            cmd.stdin(fs::File::open(answers)?)
                .stdout(Stdio::piped())
                .stderr(Stdio::piped());
            finish(cmd.spawn()?, DEADLINE)?
        };
        assert_eq!(
            out.status.code(),
            Some(code),
            "{tool} {args:?}: {}",
            describe(&out)
        );
        Ok(out.stdout)
    }
    fn git(&self, args: &[&str]) -> Result<Vec<u8>> {
        self.run("git", args, 0, b"", 1700000000)
    }
    fn check(&self, args: &[&str], code: i32) -> Result<Vec<u8>> {
        self.run(self.tool, args, code, b"", 1700010000)
    }
    fn ok(&self, args: &[&str]) -> Result {
        self.check(args, 0)?;
        Ok(())
    }
    fn write(&self, name: &str, bytes: &str) -> Result {
        let path = self.root().join(name);
        fs::create_dir_all(path.parent().ok_or("missing fixture parent")?)?;
        fs::write(path, bytes)?;
        Ok(())
    }
    fn commit(&self, name: &str, bytes: &str, message: &str) -> Result {
        self.write(name, bytes)?;
        self.git(&["add", "-A"])?;
        self.git(&["commit", "-qm", message])?;
        Ok(())
    }
    fn diverge(&self) -> Result {
        self.git(&["switch", "-qc", "topic"])?;
        self.commit("feature", "first\n", "first")?;
        self.git(&["switch", "-q", "main"])?;
        self.commit("advance", "advance\n", "advance")?;
        self.git(&["switch", "-q", "topic"])?;
        Ok(())
    }
    fn file(&self, name: &str) -> Result<Vec<u8>> {
        Ok(fs::read(self.root().join(name))?)
    }
    fn conflict(&self, marker: &str, rev: &str) -> Result {
        assert_eq!(
            self.git(&["rev-parse", marker])?,
            self.git(&["rev-parse", rev])?
        );
        assert_eq!(
            self.git(&["ls-files", "-u"])?
                .split(|&b| b == b'\n')
                .count(),
            4
        );
        Ok(())
    }
}

fn fixture(tool: &'static str, hash: &str, refs: &str) -> Result<Repo> {
    let r = Repo {
        home: tempfile::tempdir()?,
        tool,
    };
    fs::create_dir(r.root())?;
    r.git(&[
        "init",
        "-qb",
        "main",
        "--object-format",
        hash,
        "--ref-format",
        refs,
    ])?;
    r.git(&["config", "core.autocrlf", "false"])?;
    r.git(&["mktree"])?;
    r.commit("text", "alpha\nbeta\ngamma\n", "base")?;
    r.git(&["tag", "base"])?;
    Ok(r)
}

fn pair(hash: &str, refs: &str, scenario: impl Fn(&Repo) -> Result) -> Result {
    let mut expected: Option<Vec<Vec<u8>>> = None;
    for tool in ["git", env!("CARGO_BIN_EXE_rgit")] {
        let r = fixture(tool, hash, refs)?;
        scenario(&r)?;
        r.git(&["fsck", "--strict"])?;
        for marker in [
            "rgit-integration",
            "rebase-merge",
            "sequencer",
            "CHERRY_PICK_HEAD",
            "REVERT_HEAD",
            "MERGE_HEAD",
        ] {
            assert!(
                !r.root().join(".git").join(marker).exists(),
                "{tool} left {marker}"
            );
        }
        let mut snapshot = Vec::new();
        for args in [
            &["rev-parse", "HEAD"][..],
            &["for-each-ref", "--format=%(refname) %(objectname)"],
            &["status", "--porcelain=v1", "-b", "-uall"],
            &["ls-files", "--stage"],
            &["diff", "--binary"],
            &["stash", "list", "--format=%H %s"],
        ] {
            snapshot.push(r.git(args)?);
        }
        if let Some(previous) = expected {
            for (actual, want) in snapshot.iter().zip(&previous) {
                assert_eq!(
                    actual,
                    want,
                    "{hash}/{refs} {} vs {}",
                    String::from_utf8_lossy(actual),
                    String::from_utf8_lossy(want)
                );
            }
        }
        expected = Some(snapshot);
    }
    Ok(())
}

fn compare(scenario: impl Fn(&Repo) -> Result) -> Result {
    pair("sha1", "files", scenario)
}

// upstream=t6408
#[test]
fn ancestor_merge_preserves_dirty_index() -> Result {
    compare(|r| {
        r.commit("later", "later\n", "later")?;
        r.write("text", "staged\n")?;
        r.git(&["add", "text"])?;
        r.write("text", "unstaged\n")?;
        r.ok(&["merge", "--no-ff", "base"])?;
        assert_eq!(r.file("text")?, b"unstaged\n");
        Ok(())
    })
}

// upstream=t6409
#[test]
fn subtree_import_keeps_outer_files() -> Result {
    for strategy in [&["-s", "subtree"], &["-X", "subtree=vendor"]] {
        compare(|r| {
            r.git(&["switch", "-qc", "library"])?;
            r.commit("new", "new\n", "extension")?;
            r.git(&["switch", "-q", "main"])?;
            fs::create_dir(r.root().join("vendor"))?;
            r.git(&["mv", "text", "vendor/text"])?;
            r.commit("host", "outer\n", "embed")?;
            r.ok(&["merge", strategy[0], strategy[1], "-m", "import", "library"])?;
            assert_eq!(r.file("vendor/new")?, b"new\n");
            assert!(!r.root().join("new").exists());
            Ok(())
        })?;
    }
    Ok(())
}

// upstream=t6411
#[test]
fn mode_change_and_content_edit_combine() -> Result {
    pair("sha256", "reftable", |r| {
        r.git(&["config", "core.filemode", "false"])?;
        r.git(&["switch", "-qc", "mode"])?;
        r.git(&["update-index", "--chmod=+x", "text"])?;
        r.git(&["commit", "-qm", "mode"])?;
        r.git(&["switch", "-q", "main"])?;
        r.commit("text", "edited\n", "content")?;
        r.ok(&["merge", "-s", "ort", "-m", "combined", "mode"])?;
        assert!(r.git(&["ls-files", "-s", "text"])?.starts_with(b"100755 "));
        Ok(())
    })
}

// upstream=t6429
#[test]
fn consecutive_picks_follow_renamed_file() -> Result {
    compare(|r| {
        r.git(&["switch", "-qc", "edits"])?;
        r.commit("text", "one\nbeta\ngamma\n", "first")?;
        r.commit("text", "one\nbeta\ntwo\n", "second")?;
        r.git(&["switch", "-q", "main"])?;
        r.git(&["mv", "text", "moved"])?;
        r.git(&["commit", "-qm", "move"])?;
        r.git(&["gc", "--quiet"])?;
        r.ok(&["cherry-pick", "edits~", "edits"])?;
        assert_eq!(r.file("moved")?, b"one\nbeta\ntwo\n");
        Ok(())
    })
}

// upstream=t6432
#[test]
fn recursive_ignores_trailing_space() -> Result {
    compare(|r| {
        r.git(&["switch", "-qc", "side"])?;
        r.commit("text", "new\nbeta\ngamma\n", "meaning")?;
        r.git(&["switch", "-q", "main"])?;
        r.commit("text", "alpha  \nbeta\ngamma\n", "spaces")?;
        r.ok(&[
            "merge",
            "-s",
            "recursive",
            "-Xignore-space-at-eol",
            "-m",
            "join",
            "side",
        ])?;
        assert!(r.file("text")?.starts_with(b"new\n"));
        Ok(())
    })
}

// upstream=t7603
#[test]
fn octopus_and_ours_reduce_redundant_heads() -> Result {
    for strategy in ["octopus", "ours"] {
        pair("sha256", "files", |r| {
            r.diverge()?;
            r.git(&["branch", "early"])?;
            r.commit("second", "second\n", "second")?;
            r.git(&["switch", "-qc", "other", "base"])?;
            r.commit("other", "other\n", "other")?;
            r.git(&["switch", "-q", "main"])?;
            r.ok(&[
                "merge", "-s", strategy, "-m", "union", "early", "topic", "other", "topic", "base",
            ])?;
            assert_eq!(
                r.git(&["show", "-s", "--format=%P", "HEAD"])?
                    .split(|&b| b == b' ')
                    .count(),
                3
            );
            assert_eq!(r.root().join("other").exists(), strategy == "octopus");
            Ok(())
        })?;
    }
    Ok(())
}

// upstream=t7605
#[test]
fn resolve_two_heads_and_recursive_criss_cross() -> Result {
    for strategy in ["resolve", "ort"] {
        compare(|r| {
            r.diverge()?;
            r.git(&["branch", "original"])?;
            if strategy == "ort" {
                r.git(&["merge", "-qm", "left", "main"])?;
                r.git(&["switch", "-q", "main"])?;
                r.git(&["merge", "-qm", "right", "original"])?;
                r.commit("right", "r\n", "right tip")?;
                r.git(&["switch", "-q", "topic"])?;
                r.commit("left", "l\n", "left tip")?;
                assert_eq!(
                    r.git(&["merge-base", "--all", "main", "topic"])?
                        .iter()
                        .filter(|&&b| b == b'\n')
                        .count(),
                    2
                );
            }
            r.ok(&["merge", "-s", strategy, "-m", "join", "main"])
        })?;
    }
    Ok(())
}

// upstream=t7608
#[test]
fn squash_message_and_index_without_merge_head() -> Result {
    compare(|r| {
        r.diverge()?;
        r.ok(&["merge", "--squash", "main"])?;
        let message = r.file(".git/SQUASH_MSG")?;
        assert!(message.starts_with(b"Squashed commit of the following:"));
        assert!(message.windows(7).any(|s| s == b"advance"));
        assert_eq!(r.git(&["diff", "--cached", "--name-only"])?, b"advance\n");
        Ok(())
    })
}

// upstream=t3402
#[test]
fn rebase_merge_reconstructs_join_with_autostash() -> Result {
    pair("sha256", "reftable", |r| {
        r.diverge()?;
        r.git(&["switch", "-qc", "side", "base"])?;
        r.commit("parallel", "side\n", "parallel")?;
        r.git(&["switch", "-q", "topic"])?;
        r.git(&["merge", "--no-ff", "-m", "join", "side"])?;
        r.write("text", "dirty\n")?;
        r.ok(&[
            "rebase",
            "--merge",
            "--rebase-merges",
            "--autostash",
            "main",
        ])?;
        assert_eq!(r.file("text")?, b"dirty\n");
        assert_eq!(
            r.git(&["rev-parse", "HEAD^2^"])?,
            r.git(&["rev-parse", "main"])?
        );
        Ok(())
    })
}

// upstream=t3416
#[test]
fn onto_three_dots_selects_unique_base() -> Result {
    for onto in ["main...topic", "main...", "...main"] {
        compare(|r| {
            r.diverge()?;
            r.commit("tail", "last\n", "tail")?;
            r.ok(&["rebase", "--onto", onto, "HEAD~"])?;
            assert_eq!(
                r.git(&["rev-parse", "HEAD^"])?,
                r.git(&["rev-parse", "base"])?
            );
            Ok(())
        })?;
    }
    Ok(())
}

// upstream=t3417
#[test]
fn whitespace_fix_changes_only_added_lines() -> Result {
    compare(|r| {
        r.commit("space", "retained  \n", "preexisting")?;
        r.git(&["switch", "-qc", "fix"])?;
        r.commit("space", "retained  \nnew  \t\n", "trailing")?;
        r.git(&["switch", "-q", "main"])?;
        r.commit("other", "unrelated\n", "advance")?;
        r.ok(&["rebase", "--whitespace=fix", "main", "fix"])?;
        assert_eq!(r.file("space")?, b"retained  \nnew\n");
        Ok(())
    })
}

// upstream=t3419
#[test]
fn equivalent_patch_skipped_and_initially_empty_pick_dropped() -> Result {
    compare(|r| {
        r.diverge()?;
        r.git(&["commit", "--allow-empty", "-qm", "marker"])?;
        r.commit("tail", "tail\n", "last")?;
        r.git(&["switch", "-q", "main"])?;
        r.commit("feature", "first\n", "independent")?;
        r.ok(&["rebase", "--no-keep-empty", "main", "topic"])?;
        assert_eq!(r.git(&["log", "--format=%s", "main..HEAD"])?, b"last\n");
        Ok(())
    })
}

// upstream=t3429
#[test]
fn edit_remaining_todo_then_skip_conflict() -> Result {
    compare(|r| {
        r.git(&["switch", "-qc", "topic"])?;
        r.commit("text", "topic\n", "collide")?;
        r.commit("tail", "tail\n", "tail")?;
        r.git(&["switch", "-q", "main"])?;
        r.commit("text", "upstream\n", "upstream")?;
        r.git(&["switch", "-q", "topic"])?;
        r.check(&["rebase", "-i", "main"], 1)?;
        r.conflict("REBASE_HEAD", "topic~")?;
        r.ok(&["rebase", "--edit-todo"])?;
        r.ok(&["rebase", "--skip"])?;
        assert_eq!(r.file("tail")?, b"tail\n");
        Ok(())
    })
}

// upstream=t3431
#[test]
fn fork_point_excludes_abandoned_upstream() -> Result {
    for flag in ["--fork-point", "--no-fork-point"] {
        pair("sha256", "reftable", |r| {
            r.commit("obsolete", "old\n", "abandoned")?;
            r.git(&["switch", "-qc", "topic"])?;
            r.commit("topic", "keep\n", "keep")?;
            r.git(&["switch", "-q", "main"])?;
            r.git(&["reset", "--hard", "base"])?;
            r.commit("replacement", "new\n", "replacement")?;
            r.ok(&["rebase", flag, "main", "topic"])?;
            assert_eq!(
                r.root().join("obsolete").exists(),
                flag == "--no-fork-point"
            );
            Ok(())
        })?;
    }
    Ok(())
}

// The two CLIs run the same native probe. Observe the actual worktree at
// each exec, independent of where the parent redirects child stdout.
#[test]
fn exec_probe() -> Result {
    use std::io::Write;
    if let Some(path) = std::env::var_os("RGIT_EXEC_TRACE") {
        let mut log = fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(path)?;
        assert!(std::path::Path::new("feature").is_file());
        writeln!(log, "tail={}", std::path::Path::new("tail").is_file())?;
    }
    Ok(())
}

// upstream=t3436
#[test]
fn exec_runs_after_each_pick_and_updates_intermediate_ref() -> Result {
    compare(|r| {
        r.diverge()?;
        r.git(&["branch", "checkpoint"])?;
        r.commit("tail", "tail\n", "tail")?;
        let exe = dunce::canonicalize(std::env::current_exe()?)?
            .to_string_lossy()
            .replace('\\', "/");
        let probe = format!("'{exe}' --exact merge_rebase_p2_matrix::exec_probe");
        r.ok(&["rebase", "--update-refs", "--exec", &probe, "main"])?;
        assert_eq!(
            fs::read(r.home.path().join("exec-trace"))?,
            b"tail=false\ntail=true\n"
        );
        assert_eq!(
            r.git(&["rev-parse", "checkpoint"])?,
            r.git(&["rev-parse", "HEAD~"])?
        );
        Ok(())
    })
}

// upstream=t3437
#[test]
fn autosquash_amend_replaces_message() -> Result {
    compare(|r| {
        r.diverge()?;
        r.commit("tail", "tail\n", "tail")?;
        r.commit(
            "feature",
            "replacement\n",
            "amend! first\n\nreplacement title",
        )?;
        r.ok(&["rebase", "-i", "--autosquash", "main"])?;
        assert_eq!(
            r.git(&["log", "--format=%s", "main..HEAD"])?,
            b"tail\nreplacement title\n"
        );
        Ok(())
    })
}

// upstream=t3506
#[test]
fn pick_fast_forwards_then_replays_divergent_parent() -> Result {
    pair("sha256", "files", |r| {
        r.diverge()?;
        r.commit("tail", "tail\n", "second")?;
        r.git(&["switch", "-qc", "dest", "base"])?;
        r.ok(&["cherry-pick", "--ff", "topic~", "topic", "main"])?;
        assert_eq!(
            r.git(&["rev-parse", "HEAD~"])?,
            r.git(&["rev-parse", "topic"])?
        );
        Ok(())
    })
}

// upstream=t3508
#[test]
fn sequencer_skip_pick_and_abort_revert_restore_heads() -> Result {
    compare(|r| {
        r.git(&["switch", "-qc", "source"])?;
        r.commit("text", "source\n", "conflict")?;
        r.commit("tail", "tail\n", "clean")?;
        r.git(&["switch", "-q", "main"])?;
        r.commit("text", "local\n", "local")?;
        r.check(&["cherry-pick", "source~", "source"], 1)?;
        r.conflict("CHERRY_PICK_HEAD", "source~")?;
        r.ok(&["cherry-pick", "--skip"])?;
        r.git(&["tag", "before"])?;
        r.check(&["revert", "--no-edit", "before", "source~"], 1)?;
        r.conflict("REVERT_HEAD", "source~")?;
        r.ok(&["revert", "--abort"])?;
        assert_eq!(
            r.git(&["rev-parse", "HEAD"])?,
            r.git(&["rev-parse", "before"])?
        );
        assert_eq!(r.file("tail")?, b"tail\n");
        Ok(())
    })
}

// upstream=t3511
#[test]
fn origin_trailer_survives_resolution_and_continue() -> Result {
    compare(|r| {
        r.git(&["switch", "-qc", "source"])?;
        r.commit(
            "text",
            "source\n",
            "change\n\nReviewed-by: A <a@example.org>",
        )?;
        r.git(&["switch", "-q", "main"])?;
        r.commit("text", "local\n", "local")?;
        r.check(&["cherry-pick", "-x", "source"], 1)?;
        r.conflict("CHERRY_PICK_HEAD", "source")?;
        r.write("text", "resolution\n")?;
        r.git(&["add", "text"])?;
        r.ok(&["cherry-pick", "--continue"])?;
        assert!(
            String::from_utf8(r.git(&["show", "-s", "--format=%B"])?)?
                .contains("(cherry picked from commit ")
        );
        Ok(())
    })
}

// upstream=t3901
#[test]
fn utf8_stash_patch_apply_index_and_branch() -> Result {
    pair("sha1", "reftable", |r| {
        r.write("text", "café\n")?;
        r.git(&["add", "text"])?;
        r.write("text", "日本語\n")?;
        r.write("notes", "ν\n")?;
        r.ok(&["stash", "push", "-u", "-m", "résumé"])?;
        assert_eq!(
            r.check(&["stash", "show", "-p"], 0)?,
            r.git(&["diff", "--patch", "--abbrev", "HEAD", "stash"])?
        );
        r.ok(&["stash", "apply", "--index"])?;
        assert_eq!(r.git(&["show", ":text"])?, "café\n".as_bytes());
        assert_eq!(r.file("notes")?, "ν\n".as_bytes());
        r.git(&["reset", "--hard"])?;
        fs::remove_file(r.root().join("notes"))?;
        r.commit("later", "later\n", "later")?;
        r.ok(&["stash", "branch", "recover"])?;
        assert_eq!(r.file("text")?, "日本語\n".as_bytes());
        assert_eq!(r.file("notes")?, "ν\n".as_bytes());
        Ok(())
    })
}

// upstream=t3904
#[test]
fn stash_patch_selects_one_of_two_hunks() -> Result {
    compare(|r| {
        r.commit("lines", "old\n1\n2\n3\n4\n5\n6\n7\n8\nend\n", "long")?;
        r.write("lines", "new\n1\n2\n3\n4\n5\n6\n7\n8\nother\n")?;
        r.run(r.tool, &["stash", "push", "-p"], 128, b"n\nn\n", 1700010000)?;
        assert!(r.git(&["stash", "list"])?.is_empty());
        r.run(r.tool, &["stash", "push", "-p"], 0, b"y\nn\n", 1700010000)?;
        assert_eq!(
            r.git(&["show", "stash:lines"])?,
            b"new\n1\n2\n3\n4\n5\n6\n7\n8\nend\n"
        );
        assert_eq!(r.file("lines")?, b"old\n1\n2\n3\n4\n5\n6\n7\n8\nother\n");
        Ok(())
    })
}

// upstream=t3907
#[test]
fn stash_show_defaults_overrides_and_untracked_pop_collision() -> Result {
    pair("sha256", "files", |r| {
        r.write("text", "changed\n")?;
        r.write("extra", "saved\n")?;
        r.git(&["stash", "push", "-u"])?;
        r.git(&["config", "stash.showStat", "false"])?;
        assert!(r.check(&["stash", "show"], 0)?.is_empty());
        r.git(&["config", "stash.showPatch", "true"])?;
        let patch = r.git(&["stash", "show", "-p"])?;
        assert!(!patch.is_empty());
        assert_eq!(r.check(&["stash", "show"], 0)?, patch);
        r.git(&["config", "stash.showIncludeUntracked", "true"])?;
        for args in [
            &["stash", "show"][..],
            &["stash", "show", "--only-untracked", "-p"],
            &["stash", "show", "--no-include-untracked", "-p"],
            &["stash", "show", "-u", "--stat", "-p"],
        ] {
            assert_eq!(r.check(args, 0)?, r.git(args)?, "{args:?}");
        }
        r.write("extra", "do not overwrite\n")?;
        r.check(&["stash", "pop"], 128)?;
        assert_eq!(r.file("extra")?, b"do not overwrite\n");
        assert!(!r.git(&["stash", "list"])?.is_empty());
        // Git can restore tracked edits before noticing an untracked collision.
        r.git(&["reset", "--hard"])?;
        fs::remove_file(r.root().join("extra"))?;
        r.ok(&["stash", "pop"])?;
        assert_eq!(r.file("extra")?, b"saved\n");
        Ok(())
    })
}

#[test]
fn patch_stash_publication_cuts_preserve_selected_bytes() -> Result {
    for refs in ["files", "reftable"] {
        let oracle = fixture("git", "sha1", refs)?;
        oracle.write("text", "change\n")?;
        oracle.run("git", &["stash", "push", "-p"], 0, b"y\n", 1700010000)?;
        for (cut, saved, cleaned) in [
            ("stash.before-save", false, false),
            ("stash.after-save", true, false),
            ("stash.after-worktree", true, true),
        ] {
            let r = fixture(env!("CARGO_BIN_EXE_rgit"), "sha1", refs)?;
            r.write("text", "change\n")?;
            let index = r.file(".git/index")?;
            let mut command = Command::new(r.tool);
            isolate(&mut command, r.home.path());
            identity(&mut command, 1700000000);
            let answers = r.home.path().join("answer");
            fs::write(&answers, "y\n")?;
            let output = finish(
                command
                    .current_dir(r.root())
                    .args(["stash", "push", "-p"])
                    .env("RGIT_FAILPOINT", format!("{cut}:error"))
                    .stdin(fs::File::open(answers)?)
                    .stdout(Stdio::piped())
                    .stderr(Stdio::piped())
                    .spawn()?,
                DEADLINE,
            )?;
            assert_eq!(output.status.code(), Some(128), "{output:?}");
            assert!(
                String::from_utf8_lossy(&output.stderr).contains(cut),
                "{output:?}"
            );
            assert_eq!(!r.git(&["stash", "list"])?.is_empty(), saved);
            if saved {
                for rev in ["stash", "stash^2"] {
                    assert_eq!(r.git(&["ls-tree", rev])?, oracle.git(&["ls-tree", rev])?);
                }
            }
            assert_eq!(
                r.file("text")?,
                if cleaned {
                    oracle.file("text")?
                } else {
                    b"change\n".to_vec()
                }
            );
            assert_eq!(r.file(".git/index")?, index);
            assert!(!r.root().join(".git/index.lock").exists());
            r.git(&["fsck", "--strict"])?;
        }
    }
    Ok(())
}

#[cfg(target_os = "macos")]
#[test]
fn patch_stash_captures_live_and_unmapped_apfs_edits() -> Result {
    use crate::lifecycle_support::proc::run_within;
    let gate = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests/lifecycle_support/apfs_write_gate.py");
    for phase in ["live", "final-unmap"] {
        let r = fixture(env!("CARGO_BIN_EXE_rgit"), "sha1", "files")?;
        r.commit("mapped", "original\n", "tracked")?;
        let mut cmd = Command::new("python3");
        isolate(&mut cmd, r.home.path());
        identity(&mut cmd, 1700000000);
        cmd.arg(&gate)
            .arg(r.root())
            .args([phase, "::command::", "::stdin-yes::", r.tool, "-C"])
            .arg(r.root())
            .args(["stash", "push", "-p"]);
        let out = run_within(&mut cmd, DEADLINE)?;
        let report = String::from_utf8_lossy(&out.stdout);
        if report.contains("STATUS SKIP") && std::env::var_os("CI").is_none() {
            eprintln!("{report}");
            continue;
        }
        assert!(
            out.status.success()
                && report.contains("STATUS PASS APFS")
                && report.contains("RESULT 0 "),
            "{out:?}"
        );
        assert_eq!(
            r.git(&["show", "stash:mapped"])?,
            b"original\n".map(|b| b ^ 1)
        );
        assert_eq!(r.file("mapped")?, b"original\n");
        r.git(&["fsck", "--strict"])?;
    }
    Ok(())
}

// Record stable mtimes before introducing attributes that would change
// a fresh check-in. A racy entry makes Git re-clean even untouched bytes.
fn settle_tracked_crlf(r: &Repo, paths: &[&str]) -> Result {
    for path in paths {
        fs::File::options()
            .write(true)
            .open(r.root().join(path))?
            .set_modified(std::time::UNIX_EPOCH + std::time::Duration::from_secs(1700000000))?;
    }
    r.git(&["update-index", "--refresh"])?;
    Ok(())
}

#[test]
fn merge_preserves_tracked_crlf_under_new_text_rules() -> Result {
    for autocrlf in ["false", "true", "input"] {
        let mut stages = Vec::new();
        for tool in ["git", env!("CARGO_BIN_EXE_rgit")] {
            let r = fixture(tool, "sha1", "files")?;
            r.commit("legacy", "one\r\ntwo\r\n", "legacy")?;
            r.commit("mixed", "one\r\ntwo\n", "mixed")?;
            r.git(&["switch", "-qc", "topic"])?;
            r.commit("text", "topic\n", "topic")?;
            r.git(&["switch", "-q", "main"])?;
            r.commit("text", "main\n", "main")?;
            settle_tracked_crlf(&r, &["legacy", "mixed"])?;
            r.write(".gitattributes", "legacy text eol=lf\nmixed text eol=lf\n")?;
            r.git(&["add", ".gitattributes"])?;
            r.git(&["commit", "-qm", "new text policy"])?;
            r.git(&["config", "core.autocrlf", autocrlf])?;
            assert!(r.check(&["status", "--porcelain"], 0)?.is_empty(), "{tool}");
            r.check(&["merge", "--no-commit", "topic"], 1)?;
            r.conflict("MERGE_HEAD", "topic")?;
            for path in ["legacy", "mixed"] {
                assert_eq!(r.file(path)?, r.git(&["show", &format!(":{path}")])?);
            }
            stages.push(r.git(&["ls-files", "--stage"])?);
        }
        assert_eq!(stages[0], stages[1], "core.autocrlf={autocrlf}");
    }
    Ok(())
}

#[test]
fn stash_and_apply_keep_the_indexed_crlf_preimage() -> Result {
    for tool in ["git", env!("CARGO_BIN_EXE_rgit")] {
        let r = fixture(tool, "sha1", "files")?;
        r.commit("legacy", "one\r\ntwo\r\n", "legacy")?;
        settle_tracked_crlf(&r, &["legacy"])?;
        let delete = r.git(&["diff", "HEAD", "HEAD^", "--", "legacy"])?;
        r.write(".gitattributes", "legacy text eol=lf\n")?;
        r.git(&["add", ".gitattributes"])?;
        r.git(&["commit", "-qm", "force text"])?;
        r.ok(&["stash", "push"])?;
        assert!(r.git(&["stash", "list"])?.is_empty(), "{tool}");
        assert_eq!(r.file("legacy")?, b"one\r\ntwo\r\n");
        r.run(tool, &["apply", "--index"], 0, &delete, 1700010000)?;
        assert!(!r.root().join("legacy").exists());
        assert!(r.git(&["ls-files", "legacy"])?.is_empty());
    }
    Ok(())
}
