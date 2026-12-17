//! Independent C Git fixtures and standalone prune recovery oracles.
use std::{
    fs,
    path::{Path, PathBuf},
    time::{Duration, UNIX_EPOCH},
};

#[cfg(debug_assertions)]
use crate::lifecycle_support::crash;
use crate::support::{Result, git, git_command, rgit, same};
#[cfg(any(debug_assertions, target_os = "macos"))]
use std::process::Command;

fn matrix(test: impl Fn(&Path) -> Result) -> Result {
    for hash in ["sha1", "sha256"] {
        for backend in ["files", "reftable"] {
            let temp = tempfile::tempdir()?;
            let root = temp.path();
            let mut init = git_command(root);
            init.args(["init", "-b", "main", "--object-format", hash]);
            if backend == "reftable" {
                init.arg("--ref-format=reftable");
            }
            let out = init.output()?;
            let err = String::from_utf8_lossy(&out.stderr);
            if !out.status.success() && backend == "reftable" && err.contains("unknown option") {
                eprintln!("SKIP {hash}/{backend}: installed Git lacks reftable");
                continue;
            }
            assert!(out.status.success(), "{err}");
            git(root, &["config", "maintenance.auto", "false"])?;
            git(root, &["config", "gc.auto", "0"])?;
            fs::write(root.join("mapped"), "initial\n")?;
            git(root, &["add", "mapped"])?;
            git(root, &["commit", "-qm", "initial"])?;
            test(root).map_err(|e| format!("{hash}/{backend}: {e}"))?;
        }
    }
    Ok(())
}

fn output(root: &Path, args: &[&str]) -> Result<String> {
    Ok(String::from_utf8(git(root, args)?.stdout)?
        .trim_end()
        .to_owned())
}

fn prune(root: &Path, args: &[&str]) -> Result<Vec<u8>> {
    let out = rgit(root, &[&["prune"][..], args].concat())?;
    assert!(
        out.status.success(),
        "{args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    Ok(out.stdout)
}

fn orphan(root: &Path, contents: &str) -> Result<String> {
    fs::write(root.join("orphan"), contents)?;
    let id = output(root, &["hash-object", "-w", "orphan"])?;
    fs::remove_file(root.join("orphan"))?;
    Ok(id)
}

fn loose(root: &Path, id: &str) -> PathBuf {
    root.join(".git/objects").join(&id[..2]).join(&id[2..])
}

// upstream=t5304
#[test]
fn prune_reports_only_unreachable_loose_objects() -> Result {
    matrix(|root| {
        git(root, &["repack", "-ad"])?;
        let pack = root.join(".git/objects/pack");
        let snapshot = || {
            fs::read_dir(&pack)?
                .map(|entry| {
                    let entry = entry?;
                    Ok((entry.file_name(), fs::read(entry.path())?))
                })
                .collect::<std::io::Result<std::collections::BTreeMap<_, _>>>()
        };
        let before = snapshot()?;
        assert!(!before.is_empty());
        let id = orphan(root, "garbage")?;
        let path = loose(root, &id);
        let fan = path.parent().ok_or("fanout")?;
        let expected = git(root, &["prune", "-n", "--expire=now"])?.stdout;
        assert_eq!(expected, format!("{id} blob\n").as_bytes());
        for name in ["tmp_obj_keep", "foreign.lock"] {
            fs::write(fan.join(name), "foreign")?;
        }
        assert_eq!(
            prune(root, &["-n", "--progress", "--exclude-promisor-objects"])?,
            expected
        );
        assert!(path.exists());
        assert_eq!(prune(root, &["--verbose", "--expire", "now"])?, expected);
        assert!(!path.exists());
        assert_eq!(snapshot()?, before);
        for name in ["tmp_obj_keep", "foreign.lock"] {
            assert_eq!(fs::read(fan.join(name))?, b"foreign");
        }
        git(root, &["fsck", "--strict"])?;
        Ok(())
    })
}

// upstream=t5304
#[test]
fn prune_respects_expiry_and_recent_object_closure() -> Result {
    matrix(|root| {
        let expired = orphan(root, "expired")?;
        let child = orphan(root, "protected by tree")?;
        git(
            root,
            &[
                "update-index",
                "--add",
                "--cacheinfo",
                &format!("100644,{child},child"),
            ],
        )?;
        let tree = output(root, &["write-tree"])?;
        git(root, &["reset", "--mixed", "HEAD"])?;
        for id in [&expired, &child] {
            let path = loose(root, id);
            #[cfg(windows)]
            {
                let mut permissions = fs::metadata(&path)?.permissions();
                #[expect(
                    clippy::permissions_set_readonly_false,
                    reason = "Windows read-only attribute"
                )]
                permissions.set_readonly(false);
                fs::set_permissions(&path, permissions)?;
            }
            fs::File::options()
                .read(true)
                .write(cfg!(windows))
                .open(path)?
                .set_modified(UNIX_EPOCH + Duration::from_secs(1_600_000_000))?;
        }
        git(root, &["config", "gc.pruneExpire", "never"])?;
        assert!(prune(root, &[])?.is_empty());
        assert!(loose(root, &expired).exists());
        assert_eq!(
            prune(root, &["--expire=1700000000", "-v"])?,
            format!("{expired} blob\n").as_bytes()
        );
        assert!(loose(root, &tree).exists());
        assert!(loose(root, &child).exists());
        prune(root, &["--expire=now"])?;
        assert!(!loose(root, &child).exists());
        assert!(!loose(root, &tree).exists());
        Ok(())
    })
}

// upstream=t5304
#[test]
fn prune_protects_every_worktree_and_reflog() -> Result {
    matrix(|root| {
        let commit = |message: &str| output(root, &["commit-tree", "HEAD^{tree}", "-m", message]);
        let logged = commit("only in reflog")?;
        git(
            root,
            &[
                "update-ref",
                "--create-reflog",
                "refs/heads/logged",
                &logged,
            ],
        )?;
        git(root, &["update-ref", "refs/heads/logged", "HEAD"])?;
        fs::write(root.join("mapped"), "stash only")?;
        git(root, &["stash", "push", "-m", "saved"])?;
        let stash = output(root, &["rev-parse", "stash"])?;
        let mut keep = vec![logged, stash];
        let a = tempfile::tempdir()?;
        let b = tempfile::tempdir()?;
        for (name, dir) in [("one", a.path()), ("two", b.path())] {
            let detached = commit(name)?;
            git(
                root,
                &[
                    "worktree",
                    "add",
                    "--detach",
                    dir.to_str().ok_or("linked path")?,
                    &detached,
                ],
            )?;
            keep.push(detached);
        }
        for (i, dir) in [root, a.path(), b.path()].into_iter().enumerate() {
            let private = commit(&format!("private {i}"))?;
            git(dir, &["update-ref", "refs/worktree/test", &private])?;
            keep.push(private);
            fs::write(dir.join("index-only"), format!("index {i}"))?;
            git(dir, &["add", "index-only"])?;
            keep.push(output(dir, &["rev-parse", ":index-only"])?);
        }
        for (i, dir) in [root, a.path()].into_iter().enumerate() {
            let id = orphan(root, &format!("remove {i}"))?;
            assert_eq!(
                prune(dir, &["-v", "--expire=now"])?,
                format!("{id} blob\n").as_bytes()
            );
            for kept in &keep {
                git(root, &["cat-file", "-e", kept])?;
            }
            git(root, &["fsck", "--strict"])?;
        }
        Ok(())
    })
}

// upstream=t5304
#[cfg(debug_assertions)]
#[test]
fn prune_recovers_at_both_unlink_cuts() -> Result {
    matrix(|root| {
        for point in ["prune.before-unlink", "prune.after-unlink"] {
            let id = orphan(root, point)?;
            let other = orphan(root, "other")?;
            let lock = root.join(".git/objects/maintenance.lock");
            let mut child = Command::new(env!("CARGO_BIN_EXE_rgit"));
            child.arg("-C").arg(root).args(["prune", "--expire=now"]);
            crash::with_failpoint(&mut child, point);
            crash::expect_abort(&child.output()?, point)?;
            assert_eq!(
                [&id, &other]
                    .iter()
                    .filter(|oid| loose(root, oid).exists())
                    .count(),
                if point.ends_with("before-unlink") {
                    2
                } else {
                    1
                }
            );
            git(root, &["fsck", "--strict"])?;
            assert!(!lock.exists());
            let writer = fs::File::open(root.join(".git/objects/.guard-maintenance"))?;
            writer.try_lock()?;
            assert!(!rgit(root, &["prune"])?.status.success());
            writer.unlock()?;
            drop(writer);
            prune(root, &[])?;
            assert!(!loose(root, &id).exists() && !loose(root, &other).exists());
            git(root, &["fsck", "--strict"])?;
        }
        Ok(())
    })
}

// upstream=t5304
#[cfg(debug_assertions)]
#[test]
fn prune_rechecks_roots_after_marking() -> Result {
    matrix(|root| {
        let id = orphan(root, "newly named")?;
        let mut child = Command::new(env!("CARGO_BIN_EXE_rgit"));
        child.arg("-C").arg(root).arg("prune");
        let paused = crash::Paused::spawn(&mut child, "prune.before-unlink")?;
        git(root, &["update-ref", "refs/tags/published", &id])?;
        assert!(!paused.release()?.status.success());
        assert!(!root.join(".git/objects/maintenance.lock").exists());
        prune(root, &[])?;
        git(root, &["cat-file", "-e", &id])?;
        Ok(())
    })
}

// upstream=t5304
#[cfg(target_os = "macos")]
#[test]
fn prune_native_apfs_live_and_final_unmap() -> Result {
    matrix(|root| {
        for phase in ["live", "final-unmap"] {
            let id = orphan(root, phase)?;
            let before = fs::read(root.join("mapped"))?;
            let index = git(root, &["ls-files", "--stage"])?.stdout;
            let result = Command::new("python3")
                .arg("-I")
                .arg(
                    Path::new(env!("CARGO_MANIFEST_DIR"))
                        .join("tests/lifecycle_support/apfs_write_gate.py"),
                )
                .arg(root)
                .args([phase, "::command::", env!("CARGO_BIN_EXE_rgit"), "-C"])
                .arg(root)
                .args(["prune", "--expire=now"])
                .output()?;
            let log = String::from_utf8(result.stdout)?;
            assert!(
                result.status.success(),
                "{}",
                String::from_utf8_lossy(&result.stderr)
            );
            if log.contains("STATUS SKIP") {
                eprintln!("{log}");
                return Ok(());
            }
            assert!(
                log.contains("STATUS PASS") && log.contains("RESULT 0 "),
                "{log}"
            );
            assert!(!loose(root, &id).exists());
            assert_eq!(
                fs::read(root.join("mapped"))?,
                before.iter().map(|b| b ^ 1).collect::<Vec<_>>()
            );
            assert_eq!(git(root, &["ls-files", "--stage"])?.stdout, index);
            git(root, &["fsck", "--strict"])?;
        }
        Ok(())
    })
}

fn merge_history(root: &Path) -> Result {
    git(root, &["tag", "-a", "release-1", "-m", "annotated"])?;
    git(root, &["checkout", "-qb", "side"])?;
    fs::write(root.join("mapped"), "pulled\n")?;
    git(root, &["commit", "-qam", "side change"])?;
    git(root, &["tag", "side-tip"])?;
    git(root, &["checkout", "-q", "main"])?;
    fs::write(root.join("other"), "unrelated\n")?;
    git(root, &["add", "other"])?;
    git(root, &["commit", "-qm", "unrelated"])?;
    git(root, &["merge", "--no-ff", "-qm", "pull", "side"])?;
    Ok(())
}

// upstream=t6012
#[test]
fn show_pulls_selects_only_merges_that_import_changes() -> Result {
    matrix(|root| {
        merge_history(root)?;
        let args = ["log", "--format=%H", "--show-pulls", "--", "mapped"];
        assert_eq!(output(root, &args)?.lines().count(), 3);
        same(root, &args)?;
        same(root, &["log", "--format=%H", "--show-pulls", "--", "other"])?;
        for mode in [
            "--first-parent",
            "--full-history",
            "--simplify-merges",
            "--merges",
            "--no-merges",
        ] {
            same(
                root,
                &["log", "--format=%H", mode, "--show-pulls", "--", "mapped"],
            )?;
        }
        same(
            root,
            &[
                "log",
                "--format=%H",
                "--show-pulls",
                "HEAD~2..HEAD",
                "--",
                "mapped",
            ],
        )?;
        git(root, &["checkout", "-qb", "next"])?;
        fs::write(root.join("mapped"), "second pull\n")?;
        git(root, &["commit", "-qam", "second change"])?;
        git(root, &["checkout", "-q", "main"])?;
        git(root, &["commit", "--allow-empty", "-qm", "intervening"])?;
        git(root, &["merge", "--no-ff", "-qm", "pull again", "next"])?;
        same(
            root,
            &[
                "log",
                "--format=%H",
                "--simplify-merges",
                "--show-pulls",
                "--",
                "mapped",
            ],
        )?;
        Ok(())
    })
}

// upstream=t4201
#[test]
fn shortlog_groups_canonical_identities_once_per_commit() -> Result {
    matrix(|root| {
        fs::write(
            root.join(".mailmap"),
            "Canonical <user@example.invalid> <alias@example.invalid>\n",
        )?;
        git(
            root,
            &[
                "commit",
                "--allow-empty",
                "--author=Other <alias@example.invalid>",
                "-qm",
                "[PATCH] subject\n  continued\n\nReview: Alias <alias@example.invalid>\nReview: Test <test@example.invalid>\nReview: Alias <alias@example.invalid>\nReview: Team\nReview: <empty@example.invalid>",
            ],
        )?;
        git(
            root,
            &[
                "commit",
                "--allow-empty",
                "--allow-empty-message",
                "-qm",
                "",
            ],
        )?;
        for args in [
            &["shortlog", "-sne", "HEAD"][..],
            &["shortlog", "-c", "HEAD"],
            &[
                "shortlog",
                "--summary",
                "--committer",
                "--numbered",
                "--email",
                "HEAD~2..HEAD",
            ],
            &[
                "shortlog",
                "--group=author",
                "--group=committer",
                "HEAD~2..HEAD",
            ],
            &[
                "shortlog",
                "-ne",
                "--group=trailer:review",
                "--group=author",
                "HEAD",
            ],
            &["shortlog", "-se", "--group=trailer:Review", "HEAD~2..HEAD"],
            &["shortlog", "--group=trailer:Review", "HEAD"],
        ] {
            same(root, args)?;
        }
        Ok(())
    })
}

// upstream=t6120
#[test]
fn describe_candidates_filters_and_first_parent_match_git() -> Result {
    matrix(|root| {
        merge_history(root)?;
        for args in [
            &["describe", "--tags", "--candidates=1"][..],
            &["describe", "--tags", "--candidates=32", "--abbrev=12"],
            &["describe", "--all", "--long"],
            &["describe", "--tags", "--first-parent", "--abbrev=0"],
            &[
                "describe",
                "--match",
                "release-*",
                "--exclude=*-2",
                "--long",
            ],
            &["describe", "--always", "--match=missing", "--abbrev=5"],
            &["describe", "--tags", "--candidates=0", "side"],
            &["describe", "--exact-match", "HEAD~2"],
            &["describe", "--candidates=0", "--always"],
            &["describe", "--exact-match", "--candidates=2"],
        ] {
            same(root, args)?;
        }
        Ok(())
    })
}

// upstream=t6120
#[test]
fn describe_dirty_and_broken_marks_match_git() -> Result {
    matrix(|root| {
        git(root, &["tag", "-a", "v1", "-m", "initial"])?;
        fs::write(root.join("untracked"), "ignored")?;
        for state in ["clean", "modified", "staged", "broken"] {
            match state {
                "modified" => fs::write(root.join("mapped"), "dirty")?,
                "staged" => {
                    git(root, &["add", "mapped"])?;
                }
                "broken" => fs::write(root.join(".git/index"), b"invalid index")?,
                _ => {}
            }
            same(root, &["describe", "--broken"])?;
            same(root, &["describe", "--broken=!", "--dirty=+"])?;
            if state != "broken" {
                same(root, &["describe", "--dirty"])?;
                same(root, &["describe", "--dirty=+", "--long"])?;
            }
        }
        Ok(())
    })
}

// upstream=t5304
#[test]
fn prune_does_not_fetch_promised_blobs() -> Result {
    matrix(|root| {
        git(root, &["config", "uploadpack.allowFilter", "true"])?;
        let client = tempfile::tempdir()?;
        let path = client.path();
        git(
            root,
            &[
                "clone",
                "--no-local",
                "--no-checkout",
                "--filter=blob:none",
                ".",
                path.to_str().ok_or("client path")?,
            ],
        )?;
        let missing = || output(path, &["rev-list", "--objects", "--missing=print", "HEAD"]);
        let before = missing()?;
        assert!(before.lines().any(|line| line.starts_with('?')));
        let id = orphan(path, "discard")?;
        assert!(!rgit(path, &["prune"])?.status.success());
        assert!(loose(path, &id).exists());
        assert_eq!(
            prune(path, &["--exclude-promisor-objects", "-v"])?,
            format!("{id} blob\n").as_bytes()
        );
        assert_eq!(missing()?, before);
        Ok(())
    })
}

// upstream=t5304
#[test]
fn prune_preflight_preserves_foreign_locks_and_rejects_bad_inputs() -> Result {
    matrix(|root| {
        let id = orphan(root, "keep until safe")?;
        let lock = root.join(".git/objects/maintenance.lock");
        fs::write(&lock, "foreign")?;
        assert!(!rgit(root, &["prune"])?.status.success());
        assert_eq!(fs::read(&lock)?, b"foreign");
        assert_eq!(
            prune(root, &["--dry-run"])?,
            format!("{id} blob\n").as_bytes()
        );
        fs::remove_file(&lock)?;
        for args in [
            &["prune", "--expire=invalid"][..],
            &["-c", "gc.recentObjectsHook=unavailable", "prune"],
        ] {
            assert!(!rgit(root, args)?.status.success());
            assert!(!lock.exists());
            assert!(loose(root, &id).exists());
        }
        let corrupt = orphan(root, "corrupt")?;
        let path = loose(root, &corrupt);
        fs::rename(&path, root.join("original"))?;
        fs::write(&path, "invalid object")?;
        assert!(!rgit(root, &["prune"])?.status.success());
        assert!(loose(root, &id).exists());
        assert!(!lock.exists());
        Ok(())
    })
}
