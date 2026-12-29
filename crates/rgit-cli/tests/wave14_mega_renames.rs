//! Wave 14 Lane 3 (PWR-1147): CLI parity and ADR-0003 failpoint recovery tests
//! for bulk directory-rename rebase (`mega-renames`).

use crate::support::{Result, git, git_command, rgit};
use std::fs;
use std::path::Path;

fn init_repo(root: &Path, hash: &str, ref_format: &str) -> Result {
    git(
        root,
        &[
            "init",
            "-qb",
            "main",
            "--object-format",
            hash,
            "--ref-format",
            ref_format,
        ],
    )?;
    git(root, &["config", "user.name", "Test"])?;
    git(root, &["config", "user.email", "test@example.invalid"])?;
    git(root, &["config", "gc.auto", "0"])?;
    git(root, &["config", "maintenance.auto", "false"])?;
    git(root, &["config", "core.autocrlf", "false"])?;
    git(root, &["config", "merge.renameLimit", "30000"])?;
    git(root, &["config", "merge.directoryRenames", "true"])?;
    Ok(())
}

fn setup_cli_mega_renames(root: &Path, hash: &str, ref_format: &str, conflict: bool) -> Result {
    init_repo(root, hash, ref_format)?;

    for d in 0..10 {
        let dir = root.join(format!("drivers/sub_{d:02}"));
        fs::create_dir_all(&dir)?;
        for f in 0..8 {
            fs::write(
                dir.join(format!("f_{f:02}.c")),
                format!("int sub_{d}_{f}(void) {{ return {f}; }}\n"),
            )?;
        }
    }
    let hwmon = root.join("drivers/hwmon");
    fs::create_dir_all(&hwmon)?;
    fs::write(
        hwmon.join("k10temp.c"),
        "line1\nline2\nline3\nline4\nline5\nline6\nline7\nline8\n",
    )?;
    fs::write(hwmon.join("pwm.c"), "int pwm(void) { return 0; }\n")?;
    git(root, &["add", "."])?;
    git(root, &["commit", "-qm", "base"])?;
    git(root, &["branch", "base"])?;

    git(root, &["checkout", "-qb", "hwmon-updates", "base"])?;
    fs::write(hwmon.join("pwm.c"), "int pwm(void) { return 1; }\n")?;
    git(root, &["add", "."])?;
    git(root, &["commit", "-qm", "commit 1: update pwm"])?;
    git(root, &["branch", "mid-ref"])?;

    if conflict {
        fs::write(
            hwmon.join("k10temp.c"),
            "topic-line1\nline2\nline3\nline4\nline5\nline6\nline7\nline8\n",
        )?;
    } else {
        fs::write(
            hwmon.join("k10temp.c"),
            "line1\nline2\nline3\nline4\nline5\nline6\nline7\ntopic-line8\n",
        )?;
    }
    git(root, &["add", "."])?;
    git(root, &["commit", "-qm", "commit 2: update k10temp"])?;

    fs::write(
        hwmon.join("adm1177.c"),
        "int adm1177(void) { return 42; }\n",
    )?;
    git(root, &["add", "."])?;
    git(root, &["commit", "-qm", "commit 3: add adm1177"])?;

    git(root, &["checkout", "-qb", "5.4-renames", "base"])?;
    fs::write(
        hwmon.join("k10temp.c"),
        "upstream-line1\nline2\nline3\nline4\nline5\nline6\nline7\nline8\n",
    )?;
    git(root, &["add", "drivers/hwmon/k10temp.c"])?;
    git(root, &["commit", "-qm", "upstream tweak k10temp"])?;
    git(root, &["mv", "drivers", "pilots"])?;
    git(root, &["commit", "-qm", "Rename drivers/ to pilots/"])?;
    Ok(())
}

fn assert_cli_parity(rgit_root: &Path, git_root: &Path, ctx: &str) -> Result {
    assert_eq!(
        git(rgit_root, &["rev-parse", "HEAD^{tree}"])?.stdout,
        git(git_root, &["rev-parse", "HEAD^{tree}"])?.stdout,
        "{ctx}: HEAD tree mismatch"
    );
    assert_eq!(
        git(rgit_root, &["rev-parse", "5.4-renames"])?.stdout,
        git(git_root, &["rev-parse", "5.4-renames"])?.stdout,
        "{ctx}: 5.4-renames ref must remain unchanged"
    );
    assert_eq!(
        git(rgit_root, &["log", "--format=%T %s", "5.4-renames..HEAD"])?.stdout,
        git(git_root, &["log", "--format=%T %s", "5.4-renames..HEAD"])?.stdout,
        "{ctx}: commit tree chain mismatch"
    );
    assert_eq!(
        git(rgit_root, &["symbolic-ref", "HEAD"])?.stdout,
        git(git_root, &["symbolic-ref", "HEAD"])?.stdout,
        "{ctx}: HEAD symref mismatch"
    );
    let status = git(rgit_root, &["status", "--porcelain"])?.stdout;
    assert!(
        status.is_empty(),
        "{ctx}: dirty worktree: {}",
        String::from_utf8_lossy(&status)
    );
    git(
        rgit_root,
        &["fsck", "--strict", "--no-dangling", "--no-progress"],
    )?;
    Ok(())
}

#[test]
fn cli_mega_renames_onto_branch_parity_sha1_sha256_files_reftable() -> Result {
    for (hash, ref_format) in [("sha1", "files"), ("sha256", "reftable")] {
        let rgit_dir = tempfile::tempdir()?;
        let git_dir = tempfile::tempdir()?;
        setup_cli_mega_renames(rgit_dir.path(), hash, ref_format, false)?;
        setup_cli_mega_renames(git_dir.path(), hash, ref_format, false)?;

        git(
            git_dir.path(),
            &[
                "rebase",
                "--merge",
                "--onto",
                "HEAD",
                "base",
                "hwmon-updates",
            ],
        )?;
        let out = rgit(
            rgit_dir.path(),
            &[
                "rebase",
                "--merge",
                "--onto",
                "HEAD",
                "base",
                "hwmon-updates",
            ],
        )?;
        assert!(
            out.status.success(),
            "{hash}/{ref_format}: rgit rebase failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert_cli_parity(
            rgit_dir.path(),
            git_dir.path(),
            &format!("{hash}/{ref_format} clean"),
        )?;
        assert!(rgit_dir.path().join("pilots/hwmon/adm1177.c").is_file());
        assert!(!rgit_dir.path().join("drivers").exists());
    }
    Ok(())
}

#[test]
fn cli_mega_renames_conflict_continue_skip_abort_parity() -> Result {
    for mode in ["continue", "skip", "abort"] {
        let rgit_dir = tempfile::tempdir()?;
        let git_dir = tempfile::tempdir()?;
        setup_cli_mega_renames(rgit_dir.path(), "sha1", "files", true)?;
        setup_cli_mega_renames(git_dir.path(), "sha1", "files", true)?;

        let git_stop = git_command(git_dir.path())
            .args([
                "rebase",
                "--merge",
                "--onto",
                "HEAD",
                "base",
                "hwmon-updates",
            ])
            .output()?;
        assert!(!git_stop.status.success(), "{mode}: expected git conflict");

        let rgit_stop = rgit(
            rgit_dir.path(),
            &[
                "rebase",
                "--merge",
                "--onto",
                "HEAD",
                "base",
                "hwmon-updates",
            ],
        )?;
        assert!(
            !rgit_stop.status.success(),
            "{mode}: expected rgit conflict"
        );
        assert_eq!(
            git(rgit_dir.path(), &["ls-files", "-u"])?.stdout,
            git(git_dir.path(), &["ls-files", "-u"])?.stdout,
            "{mode}: conflict stages mismatch"
        );

        match mode {
            "continue" => {
                let resolved = "resolved-line1\nline2\nline3\nline4\nline5\nline6\nline7\nline8\n";
                fs::write(rgit_dir.path().join("pilots/hwmon/k10temp.c"), resolved)?;
                fs::write(git_dir.path().join("pilots/hwmon/k10temp.c"), resolved)?;
                git(rgit_dir.path(), &["add", "pilots/hwmon/k10temp.c"])?;
                git(git_dir.path(), &["add", "pilots/hwmon/k10temp.c"])?;
                git(
                    git_dir.path(),
                    &["-c", "core.editor=true", "rebase", "--continue"],
                )?;
                let cont = rgit(rgit_dir.path(), &["rebase", "--continue"])?;
                assert!(
                    cont.status.success(),
                    "continue failed: {}",
                    String::from_utf8_lossy(&cont.stderr)
                );
                assert_cli_parity(rgit_dir.path(), git_dir.path(), "conflict+continue")?;
            }
            "skip" => {
                git(git_dir.path(), &["rebase", "--skip"])?;
                let skip = rgit(rgit_dir.path(), &["rebase", "--skip"])?;
                assert!(
                    skip.status.success(),
                    "skip failed: {}",
                    String::from_utf8_lossy(&skip.stderr)
                );
                assert_cli_parity(rgit_dir.path(), git_dir.path(), "conflict+skip")?;
            }
            "abort" => {
                git(git_dir.path(), &["rebase", "--abort"])?;
                let abort = rgit(rgit_dir.path(), &["rebase", "--abort"])?;
                assert!(
                    abort.status.success(),
                    "abort failed: {}",
                    String::from_utf8_lossy(&abort.stderr)
                );
                assert_eq!(
                    git(rgit_dir.path(), &["rev-parse", "HEAD^{tree}"])?.stdout,
                    git(git_dir.path(), &["rev-parse", "HEAD^{tree}"])?.stdout,
                    "abort: tree mismatch"
                );
                assert_eq!(
                    git(rgit_dir.path(), &["symbolic-ref", "HEAD"])?.stdout,
                    git(git_dir.path(), &["symbolic-ref", "HEAD"])?.stdout,
                    "abort: HEAD symref mismatch"
                );
                git(
                    rgit_dir.path(),
                    &["fsck", "--strict", "--no-dangling", "--no-progress"],
                )?;
            }
            _ => {}
        }
    }
    Ok(())
}

#[cfg(debug_assertions)]
fn collect_locks(dir: &Path, out: &mut Vec<std::path::PathBuf>) -> Result {
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let path = entry.path();
        if path.is_dir() {
            collect_locks(&path, out)?;
        } else if path
            .file_name()
            .and_then(|n| n.to_str())
            .is_some_and(|n| n.ends_with(".lock"))
        {
            out.push(path);
        }
    }
    Ok(())
}

#[cfg(debug_assertions)]
#[test]
fn cli_mega_renames_adr0003_failpoints_recovery() -> Result {
    use crate::support::rgit_subprocess;
    for (hash, ref_format) in [("sha1", "files"), ("sha256", "reftable")] {
        for point in [
            "integration.rebase-orig-head",
            "integration.rebase-detached",
            "integration.before-checkout",
            "integration.after-index",
            "integration.after-ref",
            "integration.rebase-before-update-refs",
        ] {
            let rgit_dir = tempfile::tempdir()?;
            let git_dir = tempfile::tempdir()?;
            setup_cli_mega_renames(rgit_dir.path(), hash, ref_format, false)?;
            setup_cli_mega_renames(git_dir.path(), hash, ref_format, false)?;

            git(
                git_dir.path(),
                &[
                    "rebase",
                    "--merge",
                    "--update-refs",
                    "--onto",
                    "HEAD",
                    "base",
                    "hwmon-updates",
                ],
            )?;

            let crash = std::process::Command::new(env!("CARGO_BIN_EXE_rgit"))
                .arg("-C")
                .arg(rgit_dir.path())
                .args([
                    "rebase",
                    "--merge",
                    "--update-refs",
                    "--onto",
                    "HEAD",
                    "base",
                    "hwmon-updates",
                ])
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .env(
                    "GIT_CONFIG_GLOBAL",
                    rgit_dir.path().join("no-global-config"),
                )
                .env("RGIT_FAILPOINT", point)
                .output()?;
            assert!(
                !crash.status.success(),
                "{hash}/{ref_format} {point}: failpoint did not interrupt rebase"
            );

            // Immediately after crash, ODB must be strictly valid.
            git(
                rgit_dir.path(),
                &["fsck", "--strict", "--no-dangling", "--no-progress"],
            )?;

            // Clear stale locks owned by the crashed child.
            let mut locks = Vec::new();
            collect_locks(&rgit_dir.path().join(".git"), &mut locks)?;
            for lock in locks {
                fs::remove_file(lock)?;
            }

            if point == "integration.before-checkout" {
                let abort = rgit_subprocess(rgit_dir.path(), &["rebase", "--abort"])?;
                assert!(
                    abort.status.success(),
                    "{hash}/{ref_format} {point}: --abort failed: {}",
                    String::from_utf8_lossy(&abort.stderr)
                );
                let retry = rgit_subprocess(
                    rgit_dir.path(),
                    &[
                        "rebase",
                        "--merge",
                        "--update-refs",
                        "--onto",
                        "5.4-renames",
                        "base",
                        "hwmon-updates",
                    ],
                )?;
                assert!(
                    retry.status.success(),
                    "{hash}/{ref_format} {point}: retry failed: {}",
                    String::from_utf8_lossy(&retry.stderr)
                );
            } else {
                let cont = rgit_subprocess(rgit_dir.path(), &["rebase", "--continue"])?;
                assert!(
                    cont.status.success(),
                    "{hash}/{ref_format} {point}: --continue failed: {}",
                    String::from_utf8_lossy(&cont.stderr)
                );
            }

            assert_cli_parity(
                rgit_dir.path(),
                git_dir.path(),
                &format!("{hash}/{ref_format} {point}"),
            )?;
            assert_eq!(
                git(rgit_dir.path(), &["rev-parse", "mid-ref^{tree}"])?.stdout,
                git(git_dir.path(), &["rev-parse", "mid-ref^{tree}"])?.stdout,
                "{hash}/{ref_format} {point}: mid-ref tree mismatch"
            );
        }
    }
    Ok(())
}

#[test]
fn rebase_refuses_occupied_branch_and_busy_index_before_detaching() -> Result {
    let tmp = tempfile::tempdir()?;
    let root = tmp.path();
    setup_cli_mega_renames(root, "sha1", "files", false)?;
    let args = ["rebase", "--onto", "HEAD", "base", "hwmon-updates"];
    let lock = root.join(".git/index.lock");
    fs::write(&lock, b"another writer")?;
    assert!(!rgit(root, &args)?.status.success());
    assert_eq!(fs::read(&lock)?, b"another writer");
    fs::remove_file(lock)?;
    assert_eq!(
        git(root, &["symbolic-ref", "--short", "HEAD"])?.stdout,
        b"5.4-renames\n"
    );
    assert!(!root.join(".git/rebase-merge").exists());
    let linked = tempfile::tempdir()?;
    git(
        root,
        &[
            "worktree",
            "add",
            "-q",
            linked.path().to_str().ok_or("worktree")?,
            "hwmon-updates",
        ],
    )?;
    let before = git(root, &["rev-parse", "hwmon-updates"])?.stdout;
    assert!(!rgit(root, &args)?.status.success());
    assert_eq!(before, git(root, &["rev-parse", "hwmon-updates"])?.stdout);
    assert_eq!(
        git(root, &["symbolic-ref", "--short", "HEAD"])?.stdout,
        b"5.4-renames\n"
    );
    Ok(())
}

#[cfg(debug_assertions)]
fn interrupt_rebase(root: &Path, args: &[&str], point: &str) -> Result {
    let cut = std::process::Command::new(env!("CARGO_BIN_EXE_rgit"))
        .arg("-C")
        .arg(root)
        .args(args)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", root.join("no-config"))
        .env("RGIT_FAILPOINT", point)
        .output()?;
    assert!(!cut.status.success(), "{point} {cut:?}");
    assert!(root.join(".git/rebase-merge").exists());
    let mut locks = Vec::new();
    collect_locks(&root.join(".git"), &mut locks)?;
    for lock in locks {
        fs::remove_file(lock)?;
    }
    Ok(())
}

#[cfg(debug_assertions)]
#[test]
fn recovery_observes_onto_and_original_head_on_both_sides_of_detach() -> Result {
    for (explicit, point) in [
        (true, "integration.rebase-orig-head"),
        (false, "integration.rebase-detached"),
    ] {
        let tmp = tempfile::tempdir()?;
        let root = tmp.path();
        setup_cli_mega_renames(root, "sha1", "files", false)?;
        let mut args = vec!["rebase", "--onto", "5.4-renames", "base"];
        if explicit {
            git(root, &["checkout", "-q", "main"])?;
            args.push("hwmon-updates");
        } else {
            git(root, &["checkout", "-q", "hwmon-updates"])?;
        }
        interrupt_rebase(root, &args, point)?;
        let out = rgit(root, &["rebase", "--continue"])?;
        assert!(out.status.success(), "{point}: {out:?}");
        git(
            root,
            &["merge-base", "--is-ancestor", "5.4-renames", "HEAD"],
        )?;
        assert_eq!(
            git(root, &["symbolic-ref", "--short", "HEAD"])?.stdout,
            b"hwmon-updates\n"
        );
        assert!(root.join("pilots/hwmon/adm1177.c").exists());
    }
    Ok(())
}

#[cfg(debug_assertions)]
#[test]
fn recovery_keeps_prefix_across_final_drop_and_conflict() -> Result {
    for conflict in [true, false] {
        let tmp = tempfile::tempdir()?;
        let root = tmp.path();
        init_repo(root, "sha1", "files")?;
        for (name, content) in [("base", "base"), ("prefix", "unique"), ("last", "topic")] {
            fs::write(root.join(name), content)?;
            git(root, &["add", name])?;
            git(root, &["commit", "-qm", name])?;
        }
        git(root, &["checkout", "-qb", "release", "HEAD~2"])?;
        fs::write(
            root.join("last"),
            if conflict { "different" } else { "topic" },
        )?;
        fs::write(root.join("release"), "release")?;
        git(root, &["add", "."])?;
        git(root, &["commit", "-qm", "release"])?;
        git(root, &["checkout", "-q", "main"])?;
        interrupt_rebase(
            root,
            &["rebase", "--onto", "release", "release^"],
            if conflict {
                "integration.stopped"
            } else {
                "integration.after-index"
            },
        )?;
        if conflict {
            assert_eq!(
                git(root, &["log", "-1", "--format=%s"])?.stdout,
                b"prefix\n"
            );
        }
        let out = rgit(
            root,
            &["rebase", if conflict { "--skip" } else { "--continue" }],
        )?;
        assert!(out.status.success(), "{out:?}");
        assert_eq!(
            git(root, &["rev-parse", "HEAD^"])?.stdout,
            git(root, &["rev-parse", "release"])?.stdout
        );
        assert_eq!(fs::read(root.join("prefix"))?, b"unique");
        assert!(git(root, &["status", "--porcelain"])?.stdout.is_empty());
    }
    Ok(())
}
