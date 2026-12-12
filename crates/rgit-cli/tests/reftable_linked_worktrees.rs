//! Independent Git fixtures and fresh-process recovery oracles for PWR-608.
// upstream=t1415
use crate::support::{Result, git, git_command};
use std::{fs, path::Path, process::Command};

fn command(dir: &Path, args: &[&str]) -> Command {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_rgit"));
    cmd.arg("-C")
        .arg(dir)
        .args(args)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", dir.join("no-global-config"))
        .env_remove("GIT_CONFIG_COUNT")
        .env_remove("GIT_CONFIG_PARAMETERS")
        .env_remove("RGIT_FAILPOINT")
        .env("GIT_AUTHOR_NAME", "Test")
        .env("GIT_AUTHOR_EMAIL", "test@example.invalid")
        .env("GIT_COMMITTER_NAME", "Test")
        .env("GIT_COMMITTER_EMAIL", "test@example.invalid")
        .env("GIT_AUTHOR_DATE", "2026-01-02T00:00:00Z")
        .env("GIT_COMMITTER_DATE", "2026-01-02T00:00:00Z");
    cmd
}

fn success(dir: &Path, args: &[&str]) -> Result<Vec<u8>> {
    let out = command(dir, args).output()?;
    assert!(
        out.status.success(),
        "{dir:?} {args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    Ok(out.stdout)
}

fn compare(dir: &Path, args: &[&str]) -> Result {
    let expected = git(dir, args)?.stdout;
    let actual = success(dir, args)?;
    assert_eq!(
        String::from_utf8_lossy(&actual),
        String::from_utf8_lossy(&expected),
        "{args:?}"
    );
    assert_eq!(actual, expected);
    Ok(())
}

fn matrix(backends: &[&str], run: impl Fn(&Path, &Path) -> Result) -> Result {
    for hash in ["sha1", "sha256"] {
        for backend in backends {
            let root = tempfile::tempdir()?;
            let root = dunce::canonicalize(root.path())?;
            let main = root.join("main");
            let linked = root.join("linked");
            let init = git_command(&root)
                .args([
                    "init",
                    "-qb",
                    "main",
                    &format!("--object-format={hash}"),
                    &format!("--ref-format={backend}"),
                    "main",
                ])
                .output()?;
            if !init.status.success()
                && *backend == "reftable"
                && String::from_utf8_lossy(&init.stderr).contains("unknown")
            {
                eprintln!("SKIP {hash}/{backend}: Git lacks reftable");
                continue;
            }
            assert!(init.status.success(), "{init:?}");
            git(&main, &["config", "gc.auto", "0"])?;
            fs::write(main.join("tracked"), b"one\n")?;
            git(&main, &["add", "tracked"])?;
            git(&main, &["commit", "-qm", "one"])?;
            fs::write(main.join("tracked"), b"two\n")?;
            git(&main, &["commit", "-qam", "two"])?;
            git(
                &main,
                &["worktree", "add", "-qb", "topic", "../linked", "HEAD~"],
            )?;
            eprintln!("{hash}/{backend}");
            run(&main, &linked)?;
        }
    }
    Ok(())
}

const BOTH: &[&str] = &["files", "reftable"];

#[test]
fn qualified_head_and_history_match_git() -> Result {
    matrix(BOTH, |main, linked| {
        git(main, &["worktree", "add", "--detach", "../third", "HEAD"])?;
        for root in [main, linked] {
            for name in [
                "main-worktree/HEAD",
                "worktrees/linked/HEAD",
                "worktrees/third/HEAD",
                "main-worktree/HEAD~",
            ] {
                compare(root, &["rev-parse", "--verify", name])?;
                compare(root, &["log", "-n", "1", "--format=%H", name])?;
                if !name.ends_with('~') {
                    compare(root, &["show-ref", "--exists", name])?;
                }
                // Git accepts qualified names for lookup, but --verify
                // requires a normal fully qualified ref or root ref.
                for out in [
                    git_command(root)
                        .args(["show-ref", "--verify", name])
                        .output()?,
                    command(root, &["show-ref", "--verify", name]).output()?,
                ] {
                    assert!(!out.status.success() && out.stdout.is_empty(), "{out:?}");
                }
            }
            compare(
                root,
                &["diff", "main-worktree/HEAD", "worktrees/linked/HEAD"],
            )?;
            compare(root, &["show-ref"])?;
        }
        Ok(())
    })
}

#[test]
fn qualified_private_names_do_not_leak() -> Result {
    matrix(BOTH, |main, linked| {
        for name in [
            "refs/bisect/good",
            "refs/worktree/current",
            "refs/rewritten/saved",
            "ORIG_HEAD",
            "BISECT_HEAD",
            "CHERRY_PICK_HEAD",
            "REVERT_HEAD",
        ] {
            for root in [main, linked] {
                git(root, &["update-ref", name, "HEAD"])?;
            }
            for root in [main, linked] {
                for prefix in ["", "main-worktree/", "worktrees/linked/"] {
                    compare(root, &["rev-parse", "--verify", &format!("{prefix}{name}")])?;
                }
            }
        }
        git(
            linked,
            &[
                "symbolic-ref",
                "refs/worktree/alias",
                "refs/worktree/current",
            ],
        )?;
        for root in [main, linked] {
            compare(
                root,
                &[
                    "rev-parse",
                    "--verify",
                    "worktrees/linked/refs/worktree/alias",
                ],
            )?;
            compare(root, &["show-ref"])?;
            let id = git(root, &["rev-parse", "HEAD"])?.stdout;
            let admin = if root == main {
                main.join(".git")
            } else {
                main.join(".git/worktrees/linked")
            };
            fs::write(admin.join("MERGE_HEAD"), &id)?;
            fs::write(admin.join("FETCH_HEAD"), &id)?;
            for name in ["MERGE_HEAD", "FETCH_HEAD"] {
                compare(root, &["rev-parse", "--verify", name])?;
                // Git 2.56 reads qualified file-backed pseudorefs only
                // on files. Use the selected tree as oracle on both.
                let (other, prefix) = if root == main {
                    (linked, "main-worktree")
                } else {
                    (main, "worktrees/linked")
                };
                let qualified = format!("{prefix}/{name}");
                assert_eq!(success(other, &["rev-parse", "--verify", &qualified])?, id);
            }
        }
        Ok(())
    })
}

#[test]
fn invalid_worktree_paths_are_refused() -> Result {
    matrix(BOTH, |main, _| {
        let repo = rgit_core::Repository::discover_scripting(main)?;
        for name in [
            "worktrees/../HEAD",
            "worktrees//HEAD",
            "worktrees/./HEAD",
            "worktrees/linked/../HEAD",
            "worktrees/linked\\../HEAD",
            "worktrees/linked\0x/HEAD",
            "worktrees/linked/refs/heads/main",
            "main-worktree/../HEAD",
            "worktrees/missing/HEAD",
        ] {
            assert!(repo.resolve(rgit_core::BStr::new(name)).is_err(), "{name}");
        }
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink("linked", main.join(".git/worktrees/alias"))?;
            assert!(
                repo.resolve(rgit_core::BStr::new("worktrees/alias/HEAD"))
                    .is_err()
            );
        }
        Ok(())
    })
}

#[test]
fn linked_commit_keeps_head_and_reflog_private() -> Result {
    matrix(BOTH, |main, linked| {
        let log = ["reflog", "show", "--format=%H %gs", "HEAD"];
        let before = git(main, &log)?.stdout;
        fs::write(linked.join("tracked"), b"linked\n")?;
        compare(linked, &["status", "--porcelain"])?;
        compare(linked, &["diff"])?;
        success(linked, &["add", "tracked"])?;
        compare(linked, &["diff", "--cached"])?;
        success(linked, &["commit", "-qm", "linked"])?;
        assert_eq!(git(main, &log)?.stdout, before);
        assert_eq!(
            git(main, &["rev-parse", "topic"])?.stdout,
            git(linked, &["rev-parse", "HEAD"])?.stdout
        );
        assert_eq!(git(linked, &["show", "HEAD:tracked"])?.stdout, b"linked\n");
        assert_eq!(fs::read(main.join("tracked"))?, b"two\n");
        compare(linked, &["status", "--porcelain=v2", "--branch"])?;
        compare(linked, &["reflog", "show", "HEAD"])?;
        git(main, &["fsck", "--strict"])?;
        Ok(())
    })
}

#[test]
fn linked_updates_check_both_namespaces() -> Result {
    matrix(BOTH, |main, linked| {
        for name in [
            "refs/bisect/test",
            "refs/worktree/test",
            "refs/rewritten/test",
        ] {
            git(main, &["update-ref", name, "HEAD"])?;
            success(linked, &["update-ref", name, "HEAD"])?;
            assert_eq!(
                git(linked, &["rev-parse", name])?.stdout,
                git(main, &["rev-parse", "topic"])?.stdout
            );
            assert_eq!(
                git(main, &["rev-parse", name])?.stdout,
                git(main, &["rev-parse", "HEAD"])?.stdout
            );
        }
        for name in [
            "refs/heads/other",
            "refs/notes/test",
            "refs/remotes/upstream/topic",
            "refs/tags/tag",
            "refs/stash",
        ] {
            success(linked, &["refs", "update", name, "HEAD"])?;
            assert_eq!(
                git(main, &["rev-parse", name])?.stdout,
                git(linked, &["rev-parse", "HEAD"])?.stdout
            );
        }
        success(linked, &["refs", "verify"])?;
        compare(linked, &["show-ref"])?;
        git(linked, &["fsck", "--strict"])?;
        Ok(())
    })
}

#[test]
fn linked_branch_switch_checkout_and_reset() -> Result {
    matrix(BOTH, |main, linked| {
        success(linked, &["branch", "side", "main"])?;
        success(linked, &["switch", "side"])?;
        assert_eq!(
            git(linked, &["symbolic-ref", "HEAD"])?.stdout,
            b"refs/heads/side\n"
        );
        success(linked, &["branch", "-m", "renamed"])?;
        assert_eq!(
            git(linked, &["symbolic-ref", "HEAD"])?.stdout,
            b"refs/heads/renamed\n"
        );
        success(linked, &["reset", "--hard", "HEAD~"])?;
        assert_eq!(
            git(linked, &["rev-parse", "ORIG_HEAD"])?.stdout,
            git(main, &["rev-parse", "HEAD"])?.stdout
        );
        assert_eq!(fs::read(linked.join("tracked"))?, b"one\n");
        success(linked, &["checkout", "--detach", "main"])?;
        assert_eq!(fs::read(linked.join("tracked"))?, b"two\n");
        assert_eq!(
            git(main, &["symbolic-ref", "HEAD"])?.stdout,
            b"refs/heads/main\n"
        );
        compare(linked, &["worktree", "list", "--porcelain"])?;
        git(main, &["fsck", "--strict"])?;
        Ok(())
    })
}

#[test]
fn linked_worktree_add_repair_and_prune() -> Result {
    matrix(BOTH, |main, linked| {
        success(linked, &["worktree", "add", "-b", "next", "../third"])?;
        let third = linked.with_file_name("third");
        compare(&third, &["rev-parse", "HEAD"])?;
        compare(linked, &["worktree", "list", "--porcelain"])?;
        let moved = linked.with_file_name("moved");
        fs::rename(&third, &moved)?;
        success(linked, &["worktree", "repair", "../moved"])?;
        compare(&moved, &["worktree", "list", "--porcelain"])?;
        fs::remove_dir_all(&moved)?;
        success(linked, &["worktree", "prune", "--expire=now"])?;
        assert!(!main.join(".git/worktrees/third").exists());
        compare(linked, &["worktree", "list", "--porcelain"])?;
        Ok(())
    })
}

#[test]
fn foreign_list_lock_blocks_both_publications() -> Result {
    matrix(&["reftable"], |main, linked| {
        let shared = main.join(".git/reftable");
        let private = main.join(".git/worktrees/linked/reftable");
        let old = [
            fs::read(shared.join("tables.list"))?,
            fs::read(private.join("tables.list"))?,
        ];
        for dir in [&shared, &private] {
            let lock = dir.join("tables.list.lock");
            fs::write(&lock, b"foreign")?;
            let out = command(linked, &["update-ref", "HEAD", "main"]).output()?;
            assert!(!out.status.success());
            assert_eq!(fs::read(&lock)?, b"foreign");
            assert_eq!(fs::read(shared.join("tables.list"))?, old[0]);
            assert_eq!(fs::read(private.join("tables.list"))?, old[1]);
            fs::remove_file(lock)?;
        }
        // A stale private expectation must also abort a valid shared
        // change in the same batch. An explicit abort exercises prepare.
        let new = String::from_utf8(git(main, &["rev-parse", "HEAD"])?.stdout)?;
        let old_tip = String::from_utf8(git(linked, &["rev-parse", "HEAD"])?.stdout)?;
        let (new, old_tip) = (new.trim(), old_tip.trim());
        git(linked, &["update-ref", "refs/worktree/batch", old_tip])?;
        for (expected, action) in [(new, "commit"), (old_tip, "abort"), (old_tip, "commit")] {
            use std::{io::Write, process::Stdio};
            let mut child = command(linked, &["refs", "update", "--stdin"])
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .spawn()?;
            let input = format!(
                "start\ncreate refs/heads/batch {new}\nupdate refs/worktree/batch {new} {expected}\nprepare\n{action}\n"
            );
            child
                .stdin
                .take()
                .ok_or("missing stdin")?
                .write_all(input.as_bytes())?;
            let out = child.wait_with_output()?;
            assert_eq!(out.status.success(), expected == old_tip, "{out:?}");
            let published = action == "commit" && expected == old_tip;
            let branch = git_command(main)
                .args(["rev-parse", "--verify", "refs/heads/batch"])
                .output()?;
            assert_eq!(branch.status.success(), published);
            let private = git(linked, &["rev-parse", "refs/worktree/batch"])?.stdout;
            assert_eq!(
                private.trim_ascii(),
                if published { new } else { old_tip }.as_bytes()
            );
        }
        let stale = command(linked, &["update-ref", "HEAD", "main", "main"]).output()?;
        assert!(!stale.status.success());
        success(linked, &["update-ref", "HEAD", "main", "topic"])?;
        assert_eq!(
            git(linked, &["rev-parse", "HEAD"])?.stdout,
            git(main, &["rev-parse", "HEAD"])?.stdout
        );
        Ok(())
    })
}

#[cfg(debug_assertions)]
#[test]
fn interrupted_dual_publication_has_complete_git_readable_lists() -> Result {
    for (cut, branch_new, log_new) in [
        ("reftable.table-written", false, false),
        ("reftable.after-common", true, false),
        ("reftable.after-local", true, true),
    ] {
        matrix(&["reftable"], |main, linked| {
            let old = git(linked, &["rev-parse", "HEAD"])?.stdout;
            let new = git(main, &["rev-parse", "HEAD"])?.stdout;
            let log = ["reflog", "show", "-1", "--format=%H", "HEAD"];
            assert_eq!(git(linked, &log)?.stdout, old);
            let out = command(
                linked,
                &["update-ref", "-m", "advance", "HEAD", "main", "topic"],
            )
            .env("RGIT_FAILPOINT", cut)
            .output()?;
            assert!(!out.status.success(), "{cut} {out:?}");
            #[cfg(unix)]
            assert_eq!(out.status.code(), None, "{cut} {out:?}");
            assert_eq!(
                git(linked, &["rev-parse", "HEAD"])?.stdout,
                if branch_new { &new } else { &old }.as_slice(),
                "{cut}"
            );
            assert_eq!(
                git(linked, &log)?.stdout,
                if log_new { &new } else { &old }.as_slice(),
                "{cut}"
            );
            assert_eq!(git(main, &["rev-parse", "HEAD"])?.stdout, new);
            git(main, &["fsck", "--strict"])?;
            // Simulate operator cleanup only after the child has exited.
            for dir in [
                main.join(".git/reftable"),
                main.join(".git/worktrees/linked/reftable"),
            ] {
                for entry in fs::read_dir(dir)? {
                    let file = entry?.path();
                    if file.extension().is_some_and(|ext| ext == "lock") {
                        fs::remove_file(file)?;
                    }
                }
            }
            success(linked, &["update-ref", "HEAD", "main"])?;
            compare(linked, &["rev-parse", "HEAD"])?;
            assert_eq!(git(linked, &["rev-parse", "HEAD"])?.stdout, new);
            Ok(())
        })?;
    }
    Ok(())
}

#[test]
fn linked_reshare_apfs_live_and_final_unmap() -> Result {
    #[cfg(target_os = "macos")]
    for phase in ["live", "final-unmap"] {
        matrix(&["reftable"], |main, linked| {
            let original = vec![0x35; 131072];
            for name in ["big.bin", "tool.sh"] {
                fs::write(main.join(name), &original)?;
            }
            git(main, &["add", "big.bin", "tool.sh"])?;
            git(main, &["commit", "-qm", "duplicates"])?;
            git(linked, &["reset", "--hard", "main"])?;
            for name in ["big.bin", "tool.sh"] {
                fs::remove_file(linked.join(name))?;
                fs::write(linked.join(name), &original)?;
            }
            // The first argument after the binary selects -C, the second
            // locates the mapped duplicate. Run both from the linked tree.
            let out = Command::new("python3")
                .arg("-I")
                .arg(Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/support/reshare_mmap.py"))
                .arg(env!("CARGO_BIN_EXE_rgit"))
                .arg(linked)
                .arg(linked)
                .arg(phase)
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .env("GIT_CONFIG_GLOBAL", main.join("no-global-config"))
                .env_remove("RGIT_FAILPOINT")
                .output()?;
            assert!(
                out.status.success(),
                "{phase}: {}",
                String::from_utf8_lossy(&out.stderr)
            );
            let evidence = String::from_utf8(out.stdout)?;
            eprintln!("{evidence}");
            if evidence.starts_with("SKIP:") {
                return Ok(());
            }
            assert!(evidence.starts_with("PASS: APFS reshare"));
            assert_eq!(fs::read(main.join("big.bin"))?, original);
            let mut expected = original;
            expected[..4096].iter_mut().for_each(|b| *b ^= 0xff);
            if phase == "live" {
                expected[4096..8192].iter_mut().for_each(|b| *b ^= 0x0f);
            }
            assert_eq!(fs::read(linked.join("big.bin"))?, expected);
            assert_eq!(
                git(linked, &["status", "--porcelain"])?.stdout,
                b" M big.bin\n"
            );
            Ok(())
        })?;
    }
    #[cfg(not(target_os = "macos"))]
    eprintln!("SKIP: linked reshare MAP_SHARED gates require APFS on macOS");
    Ok(())
}
