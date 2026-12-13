//! PWR-696. Independent fixtures based on the clean-room t2xxx/t3xxx/t7xxx
//! catalog. Only C Git creates the starting history and reads observations.
use crate::{
    checkout_index_refs_geometric::{native, stream},
    support::{Result, git, git_command},
};
use std::{
    fs,
    path::Path,
    process::{Command, Output},
};

struct Pair(tempfile::TempDir, tempfile::TempDir);

impl Pair {
    fn roots(&self) -> [&Path; 2] {
        [self.0.path(), self.1.path()]
    }

    fn write(&self, name: &str, data: &str) -> Result {
        for root in self.roots() {
            let path = root.join(name);
            if let Some(parent) = path.parent() {
                fs::create_dir_all(parent)?;
            }
            fs::write(path, data)?;
        }
        Ok(())
    }

    fn seed(&self, args: &[&str]) -> Result {
        for root in self.roots() {
            git(root, args)?;
        }
        Ok(())
    }

    fn commit(&self, title: &str) -> Result {
        self.seed(&["add", "-A"])?;
        self.seed(&["commit", "-qm", title])
    }

    fn commands(&self) -> [Command; 2] {
        let [left, right] = self.roots();
        let mut commands = [git_command(left), native(right)];
        for cmd in &mut commands {
            cmd.env("GIT_AUTHOR_NAME", "Writer")
                .env("GIT_AUTHOR_EMAIL", "writer@example.invalid")
                .env("GIT_AUTHOR_DATE", "2026-01-03T10:00:00+02:00")
                .env("GIT_EDITOR", ":")
                .env("GIT_MERGE_AUTOEDIT", "no")
                .env("LC_ALL", "C");
        }
        commands
    }

    fn check(&self, args: &[&str], ok: bool) -> Result {
        self.input(args, b"", ok, false)
    }

    fn run(&self, args: &[&str]) -> Result {
        self.check(args, true)
    }

    fn input(&self, args: &[&str], data: &[u8], ok: bool, stdout: bool) -> Result {
        let [oracle, actual] = self.commands();
        let want = stream(oracle, args, data)?;
        let got = stream(actual, args, data)?;
        assert_eq!(want.status.success(), ok, "git {args:?}: {want:?}");
        assert_eq!(
            got.status.code(),
            want.status.code(),
            "rgit {args:?}: {got:?}, Git {want:?}"
        );
        if stdout {
            assert_eq!(got.stdout, want.stdout, "{args:?}");
        }
        self.observe(args)
    }

    fn observe(&self, after: &[&str]) -> Result {
        let [left, right] = self.roots();
        for args in [
            &["cat-file", "commit", "HEAD"][..],
            &["ls-files", "-svz"],
            &["status", "--porcelain=v2", "-z"],
        ] {
            let expected = git(left, args)?.stdout;
            let actual = git(right, args)?.stdout;
            assert!(
                actual == expected,
                "{args:?} after {after:?}: Git {:?}, rgit {:?}",
                String::from_utf8_lossy(&expected),
                String::from_utf8_lossy(&actual)
            );
        }
        Ok(())
    }

    fn reference(&self, name: &str) -> Result {
        let read = |root| -> Result<Output> {
            Ok(git_command(root)
                .args(["rev-parse", "--verify", "-q", name])
                .output()?)
        };
        let [left, right] = self.roots();
        let want = read(left)?;
        let got = read(right)?;
        assert_eq!(got.status.code(), want.status.code(), "{name}");
        assert_eq!(got.stdout, want.stdout, "{name}");
        Ok(())
    }

    fn conflict(&self) -> Result {
        self.seed(&["switch", "-qc", "topic"])?;
        self.write("item", "topic\n")?;
        self.commit("topic change")?;
        self.write("second", "next\n")?;
        self.commit("second change")?;
        self.seed(&["switch", "-q", "main"])?;
        self.write("item", "local\n")?;
        self.commit("local change")
    }
}

fn compare(case: impl Fn(&Pair) -> Result) -> Result {
    for (hash, backend) in [("sha1", "files"), ("sha256", "reftable")] {
        let p = Pair(tempfile::tempdir()?, tempfile::tempdir()?);
        p.seed(&[
            "init",
            "-qb",
            "main",
            "--object-format",
            hash,
            "--ref-format",
            backend,
        ])?;
        p.seed(&["config", "core.autocrlf", "false"])?;
        p.seed(&["config", "core.filemode", "false"])?;
        p.write("item", "base\n")?;
        p.write("other", "unchanged\n")?;
        p.commit("foundation")?;
        case(&p)?;
        p.seed(&["fsck", "--strict"])?;
    }
    Ok(())
}

// upstream=t7500
#[test]
fn template_squash_fixup_and_signoff() -> Result {
    compare(|p| {
        p.write("form", "Draft\n\n# guidance\n")?;
        p.check(
            &["commit", "--allow-empty", "-t", "form", "--no-status"],
            false,
        )?;
        p.run(&["commit", "--allow-empty", "-t", "form", "-s", "-m", "title"])?;
        p.run(&["commit", "--allow-empty", "--fixup=HEAD", "-m", "body"])?;
        p.run(&["commit", "--allow-empty", "--squash=HEAD^", "-C", "HEAD^"])?;
        p.write("item", "pending\n")?;
        p.seed(&["add", "item"])?;
        p.run(&["commit", "--fixup=reword:HEAD"])?;
        p.run(&["commit", "--fixup=amend:HEAD^", "--no-edit"])?;
        p.check(&["commit", "--allow-empty", "-s", "-m", ""], false)?;
        p.run(&["commit", "--allow-empty", "--allow-empty-message", "-m", ""])
    })
}

// upstream=t7501
#[test]
fn partial_commit_keeps_unrelated_index_and_reuses_identity() -> Result {
    compare(|p| {
        p.write("item", "staged\n")?;
        p.seed(&["add", "item"])?;
        p.write("other", "picked\n")?;
        p.run(&["commit", "-o", "-m", "one", "--", "other"])?;
        p.run(&["commit", "--amend", "--only", "--no-edit"])?;
        p.write("other", "included\n")?;
        p.run(&["commit", "-i", "-C", "HEAD^", "other"])?;
        p.write("item", "all\n")?;
        p.run(&["commit", "-a", "-c", "HEAD", "--reset-author"])?;
        p.run(&[
            "commit",
            "--amend",
            "--no-edit",
            "--date=2025-06-02T12:00:00+05:30",
            "--author=Ali A <ali@example.invalid>",
        ])
    })
}

// upstream=t7502
#[test]
fn cleanup_respects_comment_prefix_status_and_file_bytes() -> Result {
    compare(|p| {
        p.seed(&["config", "core.commentChar", "!"])?;
        p.input(
            &["commit", "--allow-empty", "-F", "-", "--cleanup=strip"],
            b"  first  \n! discard\n# keep\n\n\nlast\n",
            true,
            false,
        )?;
        p.input(
            &["commit", "--allow-empty", "-F", "-", "--cleanup=verbatim"],
            b"raw  \n\n\nend",
            true,
            false,
        )?;
        p.run(&[
            "commit",
            "--allow-empty",
            "--edit",
            "--status",
            "-m",
            "subject",
        ])?;
        p.check(&["commit", "-a", "--date=bogus", "-m", "no"], false)
    })
}

// upstream=t7510
#[test]
fn openpgp_last_signing_switch_wins() -> Result {
    compare(|p| {
        p.seed(&["config", "commit.gpgSign", "true"])?;
        p.run(&[
            "commit",
            "--allow-empty",
            "-S",
            "--no-gpg-sign",
            "-m",
            "unsigned",
        ])?;
        p.check(&["commit", "--amend", "--no-edit", "--no-gpg-sign"], false)?;
        p.run(&[
            "commit",
            "--amend",
            "--allow-empty",
            "--no-edit",
            "--no-gpg-sign",
        ])
    })
}

// upstream=t7513
#[test]
fn configured_trailer_alias_and_duplicate_policy() -> Result {
    compare(|p| {
        p.seed(&["config", "trailer.ack.key", "Acked-by"])?;
        p.seed(&["config", "trailer.ack.ifexists", "replace"])?;
        p.run(&[
            "commit",
            "-s",
            "--allow-empty",
            "-m",
            "subject",
            "--trailer=ack=Alex",
            "--trailer=ack=Blair",
        ])?;
        p.input(
            &["interpret-trailers", "--parse"],
            b"title\n\nAcked-by: Blair\nIssue: 15\n",
            true,
            true,
        )
    })
}

// upstream=t7517
#[test]
fn configured_identity_without_environment() -> Result {
    compare(|p| {
        p.seed(&["config", "user.useConfigOnly", "true"])?;
        p.seed(&["config", "user.name", "Local Writer"])?;
        p.seed(&["config", "user.email", "local@example.invalid"])?;
        let args = ["commit", "--allow-empty", "-m", "config"];
        for mut cmd in p.commands() {
            for key in [
                "GIT_AUTHOR_NAME",
                "GIT_AUTHOR_EMAIL",
                "GIT_COMMITTER_NAME",
                "GIT_COMMITTER_EMAIL",
            ] {
                cmd.env_remove(key);
            }
            let out = cmd.args(args).output()?;
            assert!(out.status.success(), "{out:?}");
        }
        p.observe(&args)
    })
}

// upstream=t7518
#[test]
fn author_name_trimming_and_empty_refusal() -> Result {
    compare(|p| {
        for name in ["  .Casey.  ", "    "] {
            for mut cmd in p.commands() {
                let out = cmd
                    .env("GIT_AUTHOR_NAME", name)
                    .args(["commit", "--allow-empty", "-m", "name"])
                    .output()?;
                assert_eq!(out.status.success(), !name.trim().is_empty(), "{out:?}");
            }
            p.observe(&["commit", name])?;
        }
        Ok(())
    })
}

// upstream=t7520
#[test]
fn inactive_hook_does_not_block_commit() -> Result {
    compare(|p| {
        p.write(".git/hooks/pre-commit.sample", "exit 1\n")?;
        // Git for Windows attempts to run an extensionless pre-commit
        // file. Only Unix can mark it inactive via the executable bit.
        #[cfg(unix)]
        {
            p.write(".git/hooks/pre-commit", "not executable\n")?;
            p.seed(&["config", "advice.ignoredHook", "false"])?;
        }
        p.run(&["commit", "--allow-empty", "-m", "inactive"])
    })
}

// upstream=t7528
#[test]
fn ssh_signing_disabled_with_missing_key() -> Result {
    compare(|p| {
        p.seed(&["config", "gpg.format", "ssh"])?;
        p.seed(&["config", "user.signingKey", "absent.pub"])?;
        p.seed(&["config", "commit.gpgSign", "true"])?;
        p.run(&[
            "commit",
            "--allow-empty",
            "--no-gpg-sign",
            "-m",
            "unsigned ssh",
        ])
    })
}

// upstream=t3500
#[test]
fn cherry_marks_equivalent_patch() -> Result {
    compare(|p| {
        p.seed(&["switch", "-qc", "topic"])?;
        p.write("item", "same patch\n")?;
        p.commit("first subject")?;
        p.seed(&["switch", "-q", "main"])?;
        p.write("item", "same patch\n")?;
        p.commit("different subject")?;
        p.input(&["cherry", "main", "topic"], b"", true, true)
    })
}

// upstream=t3501
#[test]
fn replay_origin_and_no_commit_revert() -> Result {
    compare(|p| {
        p.write("item", "new\n")?;
        p.commit("update")?;
        p.seed(&["branch", "topic"])?;
        p.seed(&["reset", "--hard", "HEAD^"])?;
        p.run(&["cherry-pick", "-x", "-s", "topic"])?;
        p.run(&["revert", "--no-edit", "-n", "HEAD"])?;
        p.reference("REVERT_HEAD")?;
        p.run(&["reset", "--hard"])?;
        p.reference("REVERT_HEAD")?;
        p.run(&["revert", "--no-edit", "-s", "HEAD"])
    })
}

// upstream=t3502
#[test]
fn mainline_parent_controls_merge_patch() -> Result {
    compare(|p| {
        p.seed(&["switch", "-qc", "topic"])?;
        p.write("added", "side\n")?;
        p.commit("topic")?;
        p.seed(&["switch", "-q", "main"])?;
        p.write("item", "independent\n")?;
        p.commit("local")?;
        p.seed(&["merge", "--no-ff", "-m", "integrate", "topic"])?;
        p.seed(&["branch", "combined"])?;
        p.seed(&["reset", "--hard", "HEAD^"])?;
        p.check(&["cherry-pick", "combined"], false)?;
        p.run(&["cherry-pick", "-m", "1", "combined"])?;
        p.run(&["revert", "-m", "1", "--no-edit", "combined"])
    })
}

// upstream=t3503
#[test]
fn pick_root_and_original_empty() -> Result {
    compare(|p| {
        p.seed(&["switch", "--orphan", "originless"])?;
        p.write("new", "root\n")?;
        p.commit("root")?;
        p.seed(&["commit", "--allow-empty", "-m", "empty"])?;
        p.seed(&["switch", "main"])?;
        p.run(&["cherry-pick", "--strategy=ort", "originless^"])?;
        p.run(&["cherry-pick", "--allow-empty", "originless"])?;
        p.check(&["cherry-pick", "originless^"], false)?;
        p.reference("CHERRY_PICK_HEAD")?;
        p.run(&["cherry-pick", "--skip"])
    })
}

// upstream=t3504
#[test]
fn rerere_reuses_and_stages_recorded_resolution() -> Result {
    compare(|p| {
        p.conflict()?;
        p.seed(&["config", "rerere.enabled", "true"])?;
        p.check(&["cherry-pick", "--no-rerere-autoupdate", "topic^"], false)?;
        p.write("item", "both\n")?;
        p.seed(&["rerere"])?;
        p.run(&["cherry-pick", "--abort"])?;
        p.check(&["cherry-pick", "--rerere-autoupdate", "topic^"], false)?;
        p.run(&["cherry-pick", "--continue"])?;
        p.reference("CHERRY_PICK_HEAD")
    })
}

// upstream=t3509
#[test]
fn directory_replaces_deleted_leaf() -> Result {
    compare(|p| {
        for root in p.roots() {
            fs::remove_file(root.join("item"))?;
        }
        p.write("item/inner", "inside\n")?;
        p.commit("directory")?;
        p.seed(&["branch", "topic"])?;
        p.seed(&["reset", "--hard", "HEAD^"])?;
        p.run(&["cherry-pick", "--strategy=recursive", "topic"])?;
        for root in p.roots() {
            assert_eq!(fs::read(root.join("item/inner"))?, b"inside\n");
        }
        Ok(())
    })
}

// upstream=t3510
#[test]
fn sequence_skip_continue_abort_quit() -> Result {
    for action in ["--continue", "--abort", "--skip", "--quit"] {
        compare(|p| {
            p.conflict()?;
            p.check(&["cherry-pick", "-x", "topic^", "topic"], false)?;
            p.reference("CHERRY_PICK_HEAD")?;
            if action == "--continue" {
                p.write("item", "resolved\n")?;
                p.run(&["add", "item"])?;
            }
            p.run(&["cherry-pick", action])?;
            p.reference("CHERRY_PICK_HEAD")?;
            p.check(&["cherry-pick", "--continue"], false)
        })?;
    }
    Ok(())
}

// upstream=t3514
#[test]
fn replay_can_override_signing_config() -> Result {
    compare(|p| {
        p.write("added", "topic\n")?;
        p.commit("change")?;
        p.seed(&["branch", "topic"])?;
        p.seed(&["reset", "--hard", "HEAD^"])?;
        p.seed(&["config", "commit.gpgSign", "true"])?;
        p.run(&["cherry-pick", "--gpg-sign", "--no-gpg-sign", "topic"])?;
        p.run(&["revert", "--no-edit", "--no-gpg-sign", "HEAD"])
    })
}

// upstream=t2200
#[test]
fn update_stages_deletions_but_skips_untracked_files() -> Result {
    compare(|p| {
        p.write("item", "modified\n")?;
        p.write("new", "not selected\n")?;
        for root in p.roots() {
            fs::remove_file(root.join("other"))?;
        }
        p.run(&["add", "-u"])?;
        p.run(&["add", "-A"])?;
        p.run(&["reset", "new"])?;
        p.run(&["add", "-N", "new"])
    })
}

// upstream=t2204
#[test]
fn ignored_literal_force_and_tracked_update() -> Result {
    compare(|p| {
        p.write(".gitignore", "*.tmp\nitem\n")?;
        p.write("ignored.tmp", "skip\n")?;
        p.check(&["add", "ignored.tmp"], false)?;
        p.run(&["add", "-f", "ignored.tmp"])?;
        p.write("item", "tracked\n")?;
        p.run(&["add", "item"])
    })
}

// upstream=t2207
#[test]
fn resolve_conflicts_without_staging_clean_paths() -> Result {
    compare(|p| {
        p.conflict()?;
        p.seed(&["read-tree", "-m", "HEAD^", "HEAD", "topic^"])?;
        p.write(
            "item",
            "<<<<<<< local\nlocal\n=======\ntopic\n>>>>>>> topic\n",
        )?;
        p.write("other", "unrelated\n")?;
        let supported = git_command(p.0.path()).args(["add", "-h"]).output()?;
        if String::from_utf8_lossy(&supported.stdout).contains("resolved")
            || String::from_utf8_lossy(&supported.stderr).contains("resolved")
        {
            p.check(&["add", "--resolved"], false)?;
            p.write("item", "both\n")?;
            p.run(&["add", "--resolved"])?;
        } else {
            eprintln!("SKIP git add --resolved comparison on older Git");
            p.write("item", "both\n")?;
            p.run(&["add", "item"])?;
        }
        p.input(&["ls-files", "--resolve-undo"], b"", true, true)
    })
}

// upstream=t3700
#[test]
fn chmod_pathspec_file_and_renormalization() -> Result {
    compare(|p| {
        p.write("space name", "two\r\n")?;
        p.input(
            &[
                "add",
                "--ignore-errors",
                "--chmod=+x",
                "--pathspec-from-file=-",
                "--pathspec-file-nul",
            ],
            b"space name\0item\0",
            true,
            false,
        )?;
        p.run(&["add", "--chmod=-x", "item"])?;
        p.write(".gitattributes", "* text\n")?;
        p.run(&["add", "--renormalize", "."])?;
        p.input(&["show", ":space name"], b"", true, true)
    })
}

// upstream=t3701
#[test]
fn patch_accept_then_decline() -> Result {
    compare(|p| {
        p.write("item", "first\n")?;
        p.write("other", "second\n")?;
        p.input(&["add", "-p"], b"y\nn\n", true, false)
    })
}

// upstream=t3705
#[test]
fn sparse_update_preserves_excluded_entries() -> Result {
    compare(|p| {
        p.write("inside/data", "visible\n")?;
        p.write("outside/data", "hidden\n")?;
        p.commit("folders")?;
        p.seed(&["sparse-checkout", "set", "--cone", "inside"])?;
        p.write("inside/data", "changed\n")?;
        p.run(&["add", "-u"])?;
        p.run(&["add", "-A"])?;
        for root in p.roots() {
            assert!(!root.join("outside/data").exists());
        }
        Ok(())
    })
}

// upstream=t7102
#[test]
fn reset_orig_head_intent_and_path_selection() -> Result {
    compare(|p| {
        p.write("item", "tip\n")?;
        p.write("added", "new\n")?;
        p.commit("tip")?;
        p.run(&["reset", "--soft", "HEAD^"])?;
        p.reference("ORIG_HEAD")?;
        p.run(&["reset", "-N", "--", "added"])?;
        p.reference("ORIG_HEAD")?;
        p.run(&["reset", "--mixed", "ORIG_HEAD"])?;
        p.reference("ORIG_HEAD")?;
        p.run(&["reset", "-N", "HEAD^"])?;
        p.input(
            &["reset", "--pathspec-from-file=-"],
            b"added\nitem\n",
            true,
            false,
        )?;
        p.reference("ORIG_HEAD")
    })
}

// upstream=t7103
#[test]
fn bare_soft_reset_and_worktree_refusals() -> Result {
    compare(|p| {
        p.write("item", "next\n")?;
        p.commit("tip")?;
        let temp = tempfile::tempdir()?;
        let mut tips = Vec::new();
        for (i, root) in p.roots().into_iter().enumerate() {
            let bare = temp.path().join(format!("repo-{i}.git"));
            let clone = git_command(root)
                .args(["clone", "--bare", "--no-local", "."])
                .arg(&bare)
                .output()?;
            assert!(clone.status.success(), "{clone:?}");
            let cmd = if i == 0 { git_command } else { native };
            for mode in ["--hard", "--keep", "--merge", "--mixed", "--soft"] {
                let output = cmd(&bare).args(["reset", mode, "HEAD^"]).output()?;
                assert_eq!(
                    output.status.success(),
                    mode == "--soft",
                    "{mode}: {output:?}"
                );
            }
            tips.push(git(&bare, &["rev-parse", "HEAD", "ORIG_HEAD"])?.stdout);
        }
        assert_eq!(tips[0], tips[1]);
        Ok(())
    })
}

// upstream=t7104
#[test]
fn hard_reset_removes_conflicts_and_merge_markers() -> Result {
    compare(|p| {
        p.conflict()?;
        p.check(&["merge", "topic"], false)?;
        p.reference("MERGE_HEAD")?;
        p.run(&["reset", "--hard", "HEAD"])?;
        p.reference("MERGE_HEAD")?;
        p.reference("ORIG_HEAD")?;
        for root in p.roots() {
            assert!(!root.join(".git/MERGE_MSG").exists());
            assert_eq!(fs::read(root.join("item"))?, b"local\n");
        }
        Ok(())
    })
}

// upstream=t7110
#[test]
fn merge_reset_preserves_unrelated_edits_and_refuses_overlap() -> Result {
    compare(|p| {
        p.write("item", "tip\n")?;
        p.commit("tip")?;
        p.write("other", "keep\n")?;
        p.write("item", "overlap\n")?;
        p.check(&["reset", "--merge", "HEAD^"], false)?;
        p.seed(&["add", "item"])?;
        p.check(&["reset", "--keep", "HEAD^"], false)?;
        p.run(&["reset", "--merge", "HEAD^"])?;
        for root in p.roots() {
            assert_eq!(fs::read(root.join("item"))?, b"base\n");
            assert_eq!(fs::read(root.join("other"))?, b"keep\n");
        }
        Ok(())
    })
}

// upstream=t7111
#[test]
fn reset_table_for_staged_and_unstaged_edits() -> Result {
    for mode in ["--soft", "--mixed", "--hard", "--merge", "--keep"] {
        compare(|p| {
            p.write("item", "second\n")?;
            p.commit("second")?;
            p.write("other", "staged\n")?;
            p.seed(&["add", "other"])?;
            p.write("other", "worktree\n")?;
            p.check(&["reset", mode, "HEAD^"], mode != "--merge")?;
            p.reference("ORIG_HEAD")?;
            let [left, right] = p.roots();
            for name in ["item", "other"] {
                assert_eq!(
                    fs::read(left.join(name))?,
                    fs::read(right.join(name))?,
                    "{mode} {name}"
                );
            }
            Ok(())
        })?;
    }
    Ok(())
}

#[test]
fn stopped_reset_respects_foreign_locks() -> Result {
    compare(|p| {
        p.conflict()?;
        p.check(&["merge", "topic"], false)?;
        let root = p.1.path();
        let lock = root.join(".git/MERGE_MSG.lock");
        fs::write(&lock, b"foreign")?;
        let out = native(root).args(["reset", "--merge"]).output()?;
        assert!(!out.status.success(), "{out:?}");
        assert_eq!(fs::read(&lock)?, b"foreign");
        fs::remove_file(lock)?;
        p.reference("MERGE_HEAD")?;
        p.observe(&["reset", "held lock"])?;
        p.run(&["reset", "--merge"])?;
        p.reference("MERGE_HEAD")
    })
}

#[cfg(debug_assertions)]
#[test]
fn interrupted_merge_reset_retains_the_stopped_operation() -> Result {
    use crate::lifecycle_support::{crash, observe, proc};
    compare(|p| {
        p.conflict()?;
        p.check(&["cherry-pick", "topic^"], false)?;
        let root = p.1.path();
        let mut cmd = native(root);
        cmd.args(["reset", "--merge"]);
        let cut = "reset.after-index";
        crash::with_failpoint(&mut cmd, cut);
        crash::expect_abort(&proc::run(&mut cmd)?, cut)?;
        p.reference("CHERRY_PICK_HEAD")?;
        p.reference("HEAD")?;
        let locks = observe::locks(&root.join(".git"))?;
        assert!(!locks.is_empty());
        assert!(
            !native(root)
                .args(["reset", "--hard"])
                .output()?
                .status
                .success()
        );
        assert_eq!(observe::locks(&root.join(".git"))?, locks);
        for path in locks {
            fs::remove_file(path)?;
        }
        p.run(&["reset", "--hard"])?;
        p.reference("CHERRY_PICK_HEAD")
    })
}

#[test]
fn merge_reset_refuses_live_and_unmapped_apfs_edits() -> Result {
    if !cfg!(target_os = "macos") {
        eprintln!("SKIP live/final-unmap requires native APFS");
        return Ok(());
    }
    let helper =
        Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/lifecycle_support/apfs_write_gate.py");
    compare(|p| {
        p.write("mapped", &"B".repeat(8192))?;
        p.commit("destination")?;
        p.write("mapped", &"A".repeat(8192))?;
        p.commit("source")?;
        let root = p.1.path();
        let before = git(root, &["ls-files", "-s"])?.stdout;
        for phase in ["live", "final-unmap"] {
            fs::remove_file(root.join("mapped"))?;
            git(root, &["reset", "--hard", "HEAD"])?;
            let output = Command::new("python3")
                .arg(&helper)
                .arg(root)
                .arg(phase)
                .arg("::command::")
                .arg(env!("CARGO_BIN_EXE_rgit"))
                .arg("-C")
                .arg(root)
                .args(["reset", "--merge", "HEAD^"])
                .output()?;
            assert!(output.status.success(), "{output:?}");
            let evidence = String::from_utf8(output.stdout)?;
            if evidence.contains("STATUS SKIP") && std::env::var_os("CI").is_none() {
                eprintln!("{evidence}");
                continue;
            }
            assert!(
                evidence.contains("STATUS PASS APFS") && evidence.contains("RESULT 128 "),
                "{evidence}"
            );
            assert_eq!(fs::read(root.join("mapped"))?, vec![b'A' ^ 1; 8192]);
            assert_eq!(git(root, &["ls-files", "-s"])?.stdout, before);
            p.reference("HEAD")?;
        }
        Ok(())
    })
}

#[test]
fn keep_carries_edits_when_index_matches_destination() -> Result {
    compare(|p| {
        p.write("item", "tip\n")?;
        p.commit("tip")?;
        p.write("item", "base\n")?;
        p.seed(&["add", "item"])?;
        p.write("item", "local edits\n")?;
        p.run(&["reset", "--keep", "HEAD^"])?;
        for root in p.roots() {
            assert_eq!(fs::read(root.join("item"))?, b"local edits\n");
        }
        Ok(())
    })
}

#[cfg(unix)]
#[test]
fn ignore_errors_keeps_readable_files() -> Result {
    use std::os::unix::fs::PermissionsExt;
    compare(|p| {
        p.write("blocked", "unreadable\n")?;
        p.write("item", "readable\n")?;
        for root in p.roots() {
            fs::set_permissions(root.join("blocked"), fs::Permissions::from_mode(0o000))?;
        }
        if fs::File::open(p.0.path().join("blocked")).is_ok() {
            eprintln!("SKIP permission denial unavailable to this user");
            return Ok(());
        }
        p.check(&["add", "--ignore-errors", "blocked", "item"], false)?;
        for root in p.roots() {
            fs::set_permissions(root.join("blocked"), fs::Permissions::from_mode(0o600))?;
        }
        Ok(())
    })
}

#[test]
fn empty_revert_consumes_the_step_without_a_commit() -> Result {
    compare(|p| {
        p.seed(&["commit", "--allow-empty", "-m", "empty"])?;
        p.check(&["revert", "--no-edit", "HEAD"], false)?;
        p.reference("REVERT_HEAD")?;
        p.check(&["revert", "--continue"], false)?;
        p.check(&["revert", "--no-edit", "HEAD", "HEAD^"], false)?;
        p.reference("REVERT_HEAD")?;
        p.run(&["revert", "--continue"])
    })
}

#[test]
fn no_commit_replay_conflict_markers_and_resolution() -> Result {
    for command in ["cherry-pick", "revert"] {
        compare(|p| {
            p.conflict()?;
            p.check(&[command, "-n", "topic^"], false)?;
            p.reference("CHERRY_PICK_HEAD")?;
            p.reference("REVERT_HEAD")?;
            p.write("item", "resolved\n")?;
            p.run(&["add", "item"])?;
            p.check(&[command, "--continue"], command == "revert")?;
            p.reference("REVERT_HEAD")
        })?;
    }
    Ok(())
}

#[test]
fn manual_commit_completes_a_single_replay() -> Result {
    compare(|p| {
        p.conflict()?;
        p.check(&["cherry-pick", "topic^"], false)?;
        p.write("item", "resolved\n")?;
        p.run(&["add", "item"])?;
        p.run(&["commit", "-m", "manual"])?;
        p.reference("CHERRY_PICK_HEAD")?;
        p.run(&["revert", "-n", "HEAD"])?;
        p.run(&["commit", "-m", "manual revert"])?;
        p.reference("REVERT_HEAD")
    })
}
