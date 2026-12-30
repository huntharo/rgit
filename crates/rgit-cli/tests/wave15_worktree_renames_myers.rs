//! Wave 15 Lane 3 CLI parity tests (PWR-1164, PWR-1167, PWR-1168, PWR-1172):
//! Verifies end-to-end CLI parity against C Git for:
//! - `log --stat --follow` & `log --numstat` Myers tie-break counts (`PWR-1172`)
//! - `-c merge.directoryRenames=true` override and default conflict stop + `--continue` (`PWR-1164`)
//! - `clean -nd`, flat-dir `status --porcelain=v1`, `checkout`, `write-tree`, and `merge-tree` (`PWR-1167`, `PWR-1168`)

use crate::support::{Result, git, git_command, rgit};
use std::fs;
use std::path::Path;

fn init_repo(root: &Path, hash: &str) -> Result {
    git(root, &["init", "-qb", "main", "--object-format", hash])?;
    git(root, &["config", "user.name", "Test"])?;
    git(root, &["config", "user.email", "test@example.invalid"])?;
    git(root, &["config", "gc.auto", "0"])?;
    git(root, &["config", "maintenance.auto", "false"])?;
    git(root, &["config", "core.autocrlf", "false"])?;
    Ok(())
}

/// PWR-1172: `rgit log --stat --follow` and `rgit log --numstat` produce exact
/// C Git insertion/deletion counts on repetitive C boilerplate and renamed paths.
#[test]
fn cli_log_stat_follow_and_numstat_match_git_myers_tiebreak() -> Result {
    let dir = tempfile::tempdir()?;
    let root = dir.path();
    init_repo(root, "sha1")?;

    let mut body = String::new();
    for i in 0..50 {
        body.push_str(&format!(
            "int func_{i}(int a)\n{{\n\tif (!a)\n\t\treturn 0;\n\treturn a + {i};\n}}\n\n"
        ));
    }
    fs::create_dir_all(root.join("init"))?;
    fs::write(root.join("init/main.c"), &body)?;
    git(root, &["add", "."])?;
    git(root, &["commit", "-qm", "initial"])?;

    let body2 = body.replace(
        "int func_20(int a)\n{\n\tif (!a)\n\t\treturn 0;\n\treturn a + 20;\n}\n\nint func_21(int a)\n{\n\tif (!a)\n\t\treturn 0;\n\treturn a + 21;\n}\n",
        "int func_20_new(int a)\n{\n\treturn 0;\n}\n\nint func_20_extra(int a)\n{\n\tif (a > 1)\n\t\treturn a;\n\treturn 0;\n}\n\nint func_21_new(int a)\n{\n\tif (!a)\n\t\treturn -1;\n\treturn a + 21;\n}\n",
    );
    fs::write(root.join("init/main.c"), &body2)?;
    git(root, &["add", "."])?;
    git(root, &["commit", "-qm", "refactor func_20 and func_21"])?;

    // Rename and edit again to exercise `--follow --stat`.
    git(root, &["mv", "init/main.c", "init/boot.c"])?;
    let body3 = body2.replace(
        "return a + 5;",
        "if (a < 0)\n\t\treturn 0;\n\treturn a + 50;",
    );
    fs::write(root.join("init/boot.c"), &body3)?;
    git(root, &["add", "."])?;
    git(root, &["commit", "-qm", "rename and tweak"])?;

    for args in [
        &["log", "--numstat", "--format=%H"][..],
        &[
            "log",
            "--stat",
            "--follow",
            "--format=%H",
            "--",
            "init/boot.c",
        ][..],
    ] {
        let expected = git(root, args)?.stdout;
        let actual = rgit(root, args)?;
        assert!(actual.status.success(), "{args:?}: {actual:?}");
        assert_eq!(
            String::from_utf8_lossy(&actual.stdout),
            String::from_utf8_lossy(&expected),
            "CLI output mismatch for {args:?}"
        );
    }
    Ok(())
}

/// PWR-1164: `-c merge.directoryRenames=true` CLI override takes effect in
/// fast rebase (matching C Git), and default `conflict` mode stops and
/// completes cleanly via `rgit rebase --continue`.
#[test]
fn cli_rebase_c_override_directory_renames_and_conflict_continue_match_git() -> Result {
    let build = |root: &Path| -> Result {
        init_repo(root, "sha1")?;
        fs::create_dir_all(root.join("drivers/hwmon"))?;
        fs::write(
            root.join("drivers/hwmon/a.c"),
            "int a(void) { return 1; }\n",
        )?;
        fs::write(
            root.join("drivers/hwmon/b.c"),
            "int b(void) { return 2; }\n",
        )?;
        git(root, &["add", "."])?;
        git(root, &["commit", "-qm", "base"])?;
        git(root, &["branch", "base"])?;

        git(root, &["checkout", "-qb", "topic", "base"])?;
        fs::write(
            root.join("drivers/hwmon/a.c"),
            "int a(void) { return 10; }\n",
        )?;
        git(root, &["add", "."])?;
        git(root, &["commit", "-qm", "edit a"])?;
        fs::write(
            root.join("drivers/hwmon/new.c"),
            "int n(void) { return 3; }\n",
        )?;
        git(root, &["add", "."])?;
        git(root, &["commit", "-qm", "add new"])?;

        git(root, &["checkout", "-qb", "renamed", "base"])?;
        git(root, &["mv", "drivers", "pilots"])?;
        git(root, &["commit", "-qm", "mv drivers pilots"])?;
        Ok(())
    };

    // 1. CLI `-c merge.directoryRenames=true` must succeed cleanly and match git.
    let g1 = tempfile::tempdir()?;
    let r1 = tempfile::tempdir()?;
    build(g1.path())?;
    build(r1.path())?;
    let args = [
        "-c",
        "merge.directoryRenames=true",
        "rebase",
        "--merge",
        "--onto",
        "HEAD",
        "base",
        "topic",
    ];
    let g_out = git_command(g1.path()).args(args).output()?;
    let r_out = rgit(r1.path(), &args)?;
    assert!(g_out.status.success(), "{g_out:?}");
    assert!(r_out.status.success(), "{r_out:?}");
    assert_eq!(
        git(r1.path(), &["rev-parse", "HEAD^{tree}"])?.stdout,
        git(g1.path(), &["rev-parse", "HEAD^{tree}"])?.stdout
    );

    // 2. Default `conflict` mode stops on `pilots/hwmon/new.c`, then `--continue` finishes.
    let g2 = tempfile::tempdir()?;
    let r2 = tempfile::tempdir()?;
    build(g2.path())?;
    build(r2.path())?;
    let args2 = ["rebase", "--merge", "--onto", "HEAD", "base", "topic"];
    let g_stop = git_command(g2.path()).args(args2).output()?;
    let r_stop = rgit(r2.path(), &args2)?;
    assert_eq!(g_stop.status.code(), Some(1));
    assert_eq!(r_stop.status.code(), Some(1));
    assert_eq!(
        git(r2.path(), &["status", "--porcelain=v1"])?.stdout,
        git(g2.path(), &["status", "--porcelain=v1"])?.stdout
    );
    git(g2.path(), &["add", "-A"])?;
    git(r2.path(), &["add", "-A"])?;
    let g_cont = git_command(g2.path())
        .env("GIT_EDITOR", "true")
        .args(["rebase", "--continue"])
        .output()?;
    let r_cont = rgit(r2.path(), &["rebase", "--continue"])?;
    assert!(g_cont.status.success(), "{g_cont:?}");
    assert!(r_cont.status.success(), "{r_cont:?}");
    assert_eq!(
        git(r2.path(), &["rev-parse", "HEAD^{tree}"])?.stdout,
        git(g2.path(), &["rev-parse", "HEAD^{tree}"])?.stdout
    );
    Ok(())
}

/// PWR-1167 & PWR-1168: CLI parity for `clean -nd`, flat-dir `status`, `checkout`,
/// `write-tree`, and `merge-tree --write-tree` across SHA-1 and SHA-256.
#[test]
fn cli_clean_status_checkout_write_tree_and_merge_tree_parity() -> Result {
    for hash in ["sha1", "sha256"] {
        let dir = tempfile::tempdir()?;
        let root = dir.path();
        init_repo(root, hash)?;

        for i in 0..320 {
            fs::write(root.join(format!("flat_{i:03}.txt")), format!("v1 {i}\n"))?;
        }
        fs::create_dir_all(root.join("dir/sub"))?;
        fs::write(root.join("dir/sub/keep.txt"), b"keep\n")?;
        git(root, &["add", "."])?;
        git(root, &["commit", "-qm", "v1"])?;
        git(root, &["branch", "v1"])?;

        git(root, &["checkout", "-qb", "v2"])?;
        for i in 0..300 {
            fs::write(root.join(format!("flat_{i:03}.txt")), format!("v2 {i}\n"))?;
        }
        fs::write(root.join("added_v2.txt"), b"v2\n")?;
        git(root, &["add", "."])?;
        git(root, &["commit", "-qm", "v2"])?;

        git(root, &["checkout", "-qb", "v3", "v1"])?;
        fs::write(root.join("dir/sub/keep.txt"), b"v3\n")?;
        git(root, &["add", "."])?;
        git(root, &["commit", "-qm", "v3"])?;

        // `merge-tree --write-tree --merge-base=v1 v2 v3`
        let mt_args = ["merge-tree", "--write-tree", "--merge-base=v1", "v2", "v3"];
        let mt_g = git(root, &mt_args)?;
        let mt_r = rgit(root, &mt_args)?;
        assert!(mt_r.status.success(), "{hash}: {mt_r:?}");
        assert_eq!(mt_r.stdout, mt_g.stdout, "{hash}: merge-tree mismatch");

        let missing = String::from_utf8(git(root, &["rev-parse", "v2:flat_280.txt"])?.stdout)?;
        let oid = missing.trim();
        let blob = root.join(".git/objects").join(&oid[..2]).join(&oid[2..]);
        let saved = root.join(".git/saved-blob");
        let index = fs::read(root.join(".git/index"))?;
        fs::rename(&blob, &saved)?;
        assert!(!rgit(root, &["checkout", "-q", "v2"])?.status.success());
        assert_eq!(index, fs::read(root.join(".git/index"))?);
        assert_eq!(
            git(root, &["symbolic-ref", "HEAD"])?.stdout,
            b"refs/heads/v3\n"
        );
        fs::rename(&saved, &blob)?;
        assert!(git(root, &["status", "--porcelain"])?.stdout.is_empty());

        fs::rename(&blob, &saved)?;
        let mt = rgit(root, &mt_args)?;
        assert!(
            !mt.status.success(),
            "missing winning blob accepted: {mt:?}"
        );
        fs::rename(&saved, &blob)?;
        // `checkout v2` via rgit -> clean worktree matching v2.
        let co = rgit(root, &["checkout", "-q", "v2"])?;
        assert!(co.status.success(), "{hash}: {co:?}");
        assert_eq!(git(root, &["status", "--porcelain=v1"])?.stdout, b"");

        // Untracked files & dirs -> `clean -nd` & `status --porcelain=v1` parity.
        for i in 0..5 {
            fs::write(root.join(format!("u_{i}.tmp")), b"tmp\n")?;
        }
        fs::create_dir_all(root.join("u_dir"))?;
        fs::write(root.join("u_dir/x"), b"x\n")?;
        for args in [
            &["clean", "-nd"][..],
            &["status", "--porcelain=v1"][..],
            &["status", "--porcelain=v1", "-uno"][..],
        ] {
            let g_out = git(root, args)?;
            let r_out = rgit(root, args)?;
            assert!(r_out.status.success(), "{hash} {args:?}: {r_out:?}");
            assert_eq!(r_out.stdout, g_out.stdout, "{hash} {args:?}: mismatch");
        }

        // `write-tree` parity.
        let wt_g = git(root, &["write-tree"])?;
        let wt_r = rgit(root, &["write-tree"])?;
        assert!(wt_r.status.success(), "{hash}: {wt_r:?}");
        assert_eq!(wt_r.stdout, wt_g.stdout, "{hash}: write-tree mismatch");
    }
    Ok(())
}

#[cfg(unix)]
#[test]
fn clean_keeps_obstructed_prefix_and_live_hardlink() -> Result {
    for prefix in [true, false] {
        let d = tempfile::tempdir()?;
        let root = d.path();
        init_repo(root, "sha1")?;
        fs::create_dir(root.join("dir"))?;
        fs::write(root.join("dir/file"), "original")?;
        git(root, &["add", "."])?;
        fs::write(root.join("replacement"), "local")?;
        let saved = if prefix {
            fs::remove_dir_all(root.join("dir"))?;
            fs::rename(root.join("replacement"), root.join("dir"))?;
            "dir"
        } else {
            fs::rename(root.join("replacement"), root.join("dir/file"))?;
            fs::hard_link(root.join("dir/file"), root.join("alias"))?;
            "alias"
        };
        for flag in ["-nd", "-fd"] {
            let out = rgit(root, &["clean", flag])?;
            assert!(out.status.success() && out.stdout.is_empty(), "{out:?}");
            assert_eq!(fs::read(root.join(saved))?, b"local");
        }
    }
    Ok(())
}

#[test]
fn equal_changed_subtrees_can_hide_rename_delete() -> Result {
    let d = tempfile::tempdir()?;
    let root = d.path();
    init_repo(root, "sha1")?;
    fs::create_dir(root.join("d"))?;
    fs::write(root.join("d/f"), "move")?;
    fs::write(root.join("d/keep"), "keep")?;
    git(root, &["add", "."])?;
    git(root, &["commit", "-qm", "base"])?;
    git(root, &["checkout", "-qb", "left"])?;
    fs::create_dir(root.join("e"))?;
    git(root, &["mv", "d/f", "e/f"])?;
    git(root, &["commit", "-qm", "rename"])?;
    git(root, &["checkout", "-q", "main"])?;
    git(root, &["rm", "d/f"])?;
    git(root, &["commit", "-qm", "delete"])?;
    let args = ["merge-tree", "--write-tree", "left", "main"];
    let expected = git_command(root).args(args).output()?;
    let actual = rgit(root, &args)?;
    assert_eq!(expected.status.code(), Some(1));
    assert_eq!(actual.status.code(), Some(1), "{actual:?}");
    assert_eq!(
        actual.stdout.split(|b| *b == b'\n').next(),
        expected.stdout.split(|b| *b == b'\n').next()
    );
    Ok(())
}

#[cfg(debug_assertions)]
#[test]
fn interrupted_prefix_move_requires_abort_and_preserves_topic() -> Result {
    for later in [false, true] {
        for cut in [
            "integration.before-prefix-move",
            "integration.after-prefix-move",
        ] {
            let d = tempfile::tempdir()?;
            let root = d.path();
            init_repo(root, "sha1")?;
            fs::create_dir(root.join("drivers"))?;
            fs::write(root.join("drivers/a"), "base")?;
            git(root, &["add", "."])?;
            git(root, &["commit", "-qm", "base"])?;
            git(root, &["checkout", "-qb", "onto"])?;
            git(root, &["mv", "drivers", "pilots"])?;
            git(root, &["commit", "-qm", "rename"])?;
            git(root, &["checkout", "-q", "main"])?;
            if later {
                fs::write(root.join("drivers/a"), "edit")?;
                git(root, &["commit", "-qam", "edit"])?;
            }
            fs::write(root.join("drivers/new"), "local")?;
            git(root, &["add", "."])?;
            git(root, &["commit", "-qm", "add"])?;
            let tip = git(root, &["rev-parse", "main"])?.stdout;
            let index = git(root, &["ls-files", "--stage"])?.stdout;
            let crash = std::process::Command::new(env!("CARGO_BIN_EXE_rgit"))
                .current_dir(root)
                .args(["rebase", "--merge", "onto"])
                .env("RGIT_FAILPOINT", cut)
                .output()?;
            assert!(
                !crash.status.success() && crash.status.code() != Some(1),
                "{cut} {crash:?}"
            );
            assert!(root.join(".git/rgit-integration").exists());
            // The fixture's single writer is dead. Simulate operator cleanup
            // of its own stale Git index lock before opening a fresh process.
            fs::remove_file(root.join(".git/index.lock"))?;
            let cont = rgit(root, &["rebase", "--continue"])?;
            assert_eq!(cont.status.code(), Some(128), "{cont:?}");
            assert!(
                String::from_utf8_lossy(&cont.stderr).contains("--abort"),
                "{cont:?}"
            );
            assert_eq!(tip, git(root, &["rev-parse", "main"])?.stdout);
            let abort = rgit(root, &["rebase", "--abort"])?;
            assert!(abort.status.success(), "{abort:?}");
            assert_eq!(tip, git(root, &["rev-parse", "HEAD"])?.stdout);
            assert_eq!(index, git(root, &["ls-files", "--stage"])?.stdout);
            assert!(git(root, &["status", "--porcelain"])?.stdout.is_empty());
            assert_eq!(fs::read(root.join("drivers/new"))?, b"local");
        }
    }
    Ok(())
}
