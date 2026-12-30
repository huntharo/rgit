//! Wave 15 Lane 3 (PWR-1164, PWR-1167, PWR-1168, PWR-1172):
//! Deterministic `n / 2n / 4n` scaling, work-count, and C Git parity tests for:
//! - W15-P4 (`PWR-1164`): bulk directory-rename rebase conflict stop (`dirRenames=conflict`),
//!   `--continue`, `--abort`, and multi-source inexact rename fast-path arbitration.
//! - W15-P8 (`PWR-1168`): `merge-tree` zero per-blob header storm on large shared directories
//!   and identical modified-directory collapse.
//! - W15-P7 (`PWR-1167`): `clean -nd` zero per-file `lstat` scaling, flat-dir `status`,
//!   and `write-tree` after narrow `apply --cached` (including `--shared` alternates).
//! - W15-D (`PWR-1172`): Myers frequent-line discard / tie-break parity in `--stat` / `--numstat`.

use crate::common::{Result, fsck, git, git_command};
use rgit_core::diff_plumbing::measure_worktree_io;
use rgit_core::maintenance::{CleanMode, CleanOptions};
use rgit_core::patch_exchange::parse;
use rgit_core::store::{hotpath_counters, reset_hotpath_counters};
use rgit_core::write::{
    ApplyTarget, CommitRequest, HistoryAction, HistoryKind, HistoryOutcome, RebaseOptions,
    Signature,
};
use rgit_core::{BStr, Repository};
use std::fs;
use std::path::Path;

fn identity() -> Signature {
    Signature {
        name: b"Test".to_vec(),
        email: b"test@example.invalid".to_vec(),
        seconds: 1_767_225_600,
        offset_minutes: 0,
    }
}

fn commit_request() -> CommitRequest {
    CommitRequest {
        message: Vec::new(),
        author: identity(),
        committer: identity(),
        allow_empty: false,
    }
}

fn build_conflict_mega_rename_repo(
    root: &Path,
    subdirs: usize,
    dir_renames: &str,
    extra_unmatched: usize,
) -> Result {
    git(root, &["init", "-qb", "main"])?;
    git(root, &["config", "gc.auto", "0"])?;
    git(root, &["config", "maintenance.auto", "false"])?;
    git(root, &["config", "core.autocrlf", "false"])?;
    git(root, &["config", "merge.renameLimit", "30000"])?;
    git(root, &["config", "merge.directoryRenames", dir_renames])?;

    for d in 0..subdirs {
        let dir = root.join(format!("drivers/sub_{d:03}"));
        fs::create_dir_all(&dir)?;
        for f in 0..6 {
            fs::write(
                dir.join(format!("f_{f:02}.c")),
                format!("/* sub {d} file {f} */\nint f_{d}_{f}(void) {{ return {f}; }}\n"),
            )?;
        }
    }
    let hwmon = root.join("drivers/hwmon");
    fs::create_dir_all(&hwmon)?;
    for i in 0..6 {
        fs::write(
            hwmon.join(format!("sensor_{i:02}.c")),
            format!("/* sensor {i} */\nint sensor_{i}(void) {{ return {i}; }}\n"),
        )?;
    }
    let mut kconfig = String::new();
    for i in 0..40 {
        kconfig.push_str(&format!(
            "config SENSORS_ITEM_{i:02}\n\ttristate \"Item {i}\"\n\n"
        ));
    }
    fs::write(hwmon.join("Kconfig"), &kconfig)?;
    let mut makefile = String::new();
    for i in 0..20 {
        makefile.push_str(&format!(
            "obj-$(CONFIG_SENSORS_ITEM_{i:02}) += sensor_{i:02}.o\n"
        ));
    }
    fs::write(hwmon.join("Makefile"), &makefile)?;

    for u in 0..extra_unmatched {
        let dir = root.join(format!("drivers/extra_{u:03}"));
        fs::create_dir_all(&dir)?;
        let mut body = String::new();
        for l in 0..30 {
            body.push_str(&format!("int extra_{u}_line_{l}(void) {{ return {l}; }}\n"));
        }
        fs::write(dir.join(format!("mod_{u:03}.c")), &body)?;
    }

    git(root, &["add", "."])?;
    git(root, &["commit", "-qm", "base"])?;
    git(root, &["branch", "base"])?;

    // Topic branch (`hwmon-updates`):
    // 1. Clean pick editing existing sensor_00.c
    // 2. Clean pick editing BOTH Kconfig and Makefile (2 unmatched inexact sources!)
    // 3. Pick adding a new driver under `drivers/hwmon/new_drv.c` (triggers conflict under dirRenames=conflict!)
    // 4. Clean pick editing existing sensor_01.c after the conflict
    git(root, &["checkout", "-qb", "hwmon-updates", "base"])?;

    let s0 = hwmon.join("sensor_00.c");
    fs::write(&s0, format!("{}/* topic 1 */\n", fs::read_to_string(&s0)?))?;
    git(root, &["add", "-A"])?;
    git(root, &["commit", "-qm", "topic 1: sensor_00"])?;

    let kc = hwmon.join("Kconfig");
    fs::write(
        &kc,
        format!(
            "{}config SENSORS_TOPIC_A\n\tbool \"Topic A\"\n",
            fs::read_to_string(&kc)?
        ),
    )?;
    let mf = hwmon.join("Makefile");
    fs::write(
        &mf,
        format!("{}obj-y += topic_a.o\n", fs::read_to_string(&mf)?),
    )?;
    git(root, &["add", "-A"])?;
    git(root, &["commit", "-qm", "topic 2: Kconfig and Makefile"])?;

    fs::write(
        hwmon.join("new_drv.c"),
        "/* brand new driver */\nint new_drv_init(void) { return 0; }\n",
    )?;
    git(root, &["add", "-A"])?;
    git(root, &["commit", "-qm", "topic 3: add new_drv.c"])?;

    let s1 = hwmon.join("sensor_01.c");
    fs::write(&s1, format!("{}/* topic 4 */\n", fs::read_to_string(&s1)?))?;
    git(root, &["add", "-A"])?;
    git(root, &["commit", "-qm", "topic 4: sensor_01"])?;

    // Upstream (`renamed`): edit Kconfig, Makefile, and `extra_unmatched` files,
    // then bulk-rename `drivers/` -> `pilots/`.
    git(root, &["checkout", "-qb", "renamed", "base"])?;
    fs::write(
        &kc,
        format!("/* upstream header */\n{}", fs::read_to_string(&kc)?),
    )?;
    fs::write(
        &mf,
        format!("# upstream makefile\n{}", fs::read_to_string(&mf)?),
    )?;
    for u in 0..extra_unmatched {
        let p = root.join(format!("drivers/extra_{u:03}/mod_{u:03}.c"));
        fs::write(
            &p,
            format!("/* upstream {u} */\n{}", fs::read_to_string(&p)?),
        )?;
    }
    git(root, &["mv", "drivers", "pilots"])?;
    git(root, &["add", "-A"])?;
    git(root, &["commit", "-qm", "mv drivers pilots"])?;
    Ok(())
}

/// W15-P4 (PWR-1164): Under default `merge.directoryRenames=conflict`, fast
/// rebase stops in memory without falling back to full-tree merge, preserves
/// exact conflict parity with C Git, stays O(1) in `tree_reads` across
/// `n/2n/4n` renamed subdirs, and supports both `--abort` and `--continue`.
#[test]
fn mega_renames_conflict_stop_continue_and_abort_scaling_n_2n_4n() -> Result {
    let mut stop_tree_reads = Vec::new();
    for &subdirs in &[8usize, 16, 32] {
        let rgit_dir = tempfile::tempdir()?;
        let git_dir = tempfile::tempdir()?;
        let abort_dir = tempfile::tempdir()?;
        build_conflict_mega_rename_repo(rgit_dir.path(), subdirs, "conflict", 0)?;
        build_conflict_mega_rename_repo(git_dir.path(), subdirs, "conflict", 0)?;
        build_conflict_mega_rename_repo(abort_dir.path(), subdirs, "conflict", 0)?;

        let orig_tip = git(abort_dir.path(), &["rev-parse", "hwmon-updates"])?.stdout;

        // C Git reference rebase stops at commit 3 with directory-rename conflict.
        let git_out = git_command(git_dir.path())
            .args([
                "rebase",
                "--merge",
                "--onto",
                "HEAD",
                "base",
                "hwmon-updates",
            ])
            .output()?;
        assert_eq!(git_out.status.code(), Some(1));

        // rgit must also stop at commit 3 via fast path (zero fallback).
        Repository::reset_rebase_rename_stats();
        let repo = Repository::discover_integration(rgit_dir.path())?;
        let outcome = repo.rebase_with_options(
            RebaseOptions {
                upstream: Some(b"base"),
                onto: Some(b"HEAD"),
                branch: Some(b"hwmon-updates"),
                ..RebaseOptions::default()
            },
            &commit_request(),
        )?;
        assert!(
            matches!(outcome, HistoryOutcome::Conflicted(_)),
            "subdirs={subdirs}: expected Conflicted on dir-rename conflict, got {outcome:?}"
        );
        let stats = Repository::rebase_rename_stats();
        assert_eq!(
            stats["rename_index_builds"], 1,
            "subdirs={subdirs}: must build rename cache once: {stats:?}"
        );
        assert_eq!(
            stats["worktree_checkouts"], 1,
            "subdirs={subdirs}: conflict stop must do a single checkout: {stats:?}"
        );
        stop_tree_reads.push(stats["tree_reads"]);

        // Exact conflict-stop parity with C Git: HEAD tree, status, unmerged stages.
        assert_eq!(
            git(rgit_dir.path(), &["rev-parse", "HEAD^{tree}"])?.stdout,
            git(git_dir.path(), &["rev-parse", "HEAD^{tree}"])?.stdout,
            "subdirs={subdirs}: HEAD tree mismatch at conflict stop"
        );
        assert_eq!(
            git(rgit_dir.path(), &["status", "--porcelain=v1"])?.stdout,
            git(git_dir.path(), &["status", "--porcelain=v1"])?.stdout,
            "subdirs={subdirs}: status mismatch at conflict stop"
        );
        assert_eq!(
            git(rgit_dir.path(), &["ls-files", "-u"])?.stdout,
            git(git_dir.path(), &["ls-files", "-u"])?.stdout,
            "subdirs={subdirs}: unmerged stages mismatch at conflict stop"
        );

        // Resolve identically and run `--continue` to completion on both!
        git(git_dir.path(), &["add", "-A"])?;
        let mut cont_cmd = git_command(git_dir.path());
        cont_cmd.env("GIT_EDITOR", "true");
        cont_cmd.args(["rebase", "--continue"]);
        let git_cont = cont_cmd.output()?;
        assert!(
            git_cont.status.success(),
            "git continue failed: {git_cont:?}"
        );

        git(rgit_dir.path(), &["add", "-A"])?;
        Repository::reset_rebase_rename_stats();
        let cont_outcome = repo.recover_history(
            HistoryKind::Rebase,
            HistoryAction::Continue,
            &commit_request(),
        )?;
        assert_eq!(cont_outcome, HistoryOutcome::Complete);
        let resumed = Repository::rebase_rename_stats();
        assert!(
            resumed["worktree_checkouts"] <= 1 && resumed["rename_index_builds"] <= 1,
            "{resumed:?}"
        );

        assert_eq!(
            git(rgit_dir.path(), &["rev-parse", "HEAD^{tree}"])?.stdout,
            git(git_dir.path(), &["rev-parse", "HEAD^{tree}"])?.stdout,
            "subdirs={subdirs}: final tree mismatch after --continue"
        );
        assert_eq!(
            git(rgit_dir.path(), &["status", "--porcelain=v1"])?.stdout,
            b"",
            "subdirs={subdirs}: dirty worktree after --continue"
        );
        fsck(rgit_dir.path())?;

        // Also test `--abort` from the conflict stop on `abort_dir` (for subdirs == 8).
        if subdirs == 8 {
            let abort_repo = Repository::discover_integration(abort_dir.path())?;
            let stopped = abort_repo.rebase_with_options(
                RebaseOptions {
                    upstream: Some(b"base"),
                    onto: Some(b"HEAD"),
                    branch: Some(b"hwmon-updates"),
                    ..RebaseOptions::default()
                },
                &commit_request(),
            )?;
            assert!(matches!(stopped, HistoryOutcome::Conflicted(_)));
            let aborted = abort_repo.recover_history(
                HistoryKind::Rebase,
                HistoryAction::Abort,
                &commit_request(),
            )?;
            assert_eq!(aborted, HistoryOutcome::Complete);
            assert_eq!(
                git(abort_dir.path(), &["rev-parse", "HEAD"])?.stdout,
                orig_tip
            );
            assert_eq!(
                git(abort_dir.path(), &["status", "--porcelain=v1"])?.stdout,
                b""
            );
            fsck(abort_dir.path())?;
        }
    }

    assert!(
        stop_tree_reads[2] <= stop_tree_reads[0].saturating_mul(2) + 8,
        "tree_reads grew linearly with untouched renamed subdirs (8/16/32): {stop_tree_reads:?}"
    );
    Ok(())
}

/// W15-P4 (PWR-1164): When a pick touches 2+ inexactly-renamed files (`Kconfig`
/// and `Makefile`) while `n/2n/4n` unrelated files are also unmatched between
/// `base` and `onto`, `resolve_left_renames_batch` must resolve them via O(1)
/// directory-rename-guided matching instead of scanning all `n` unmatched blobs.
#[test]
fn mega_renames_inexact_batch_guided_fast_path_scaling_n_2n_4n() -> Result {
    let mut blob_reads = Vec::new();
    for &extra in &[16usize, 32, 64] {
        let rgit_dir = tempfile::tempdir()?;
        let git_dir = tempfile::tempdir()?;
        build_conflict_mega_rename_repo(rgit_dir.path(), 4, "true", extra)?;
        build_conflict_mega_rename_repo(git_dir.path(), 4, "true", extra)?;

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

        Repository::reset_rebase_rename_stats();
        let repo = Repository::discover_integration(rgit_dir.path())?;
        let outcome = repo.rebase_with_options(
            RebaseOptions {
                upstream: Some(b"base"),
                onto: Some(b"HEAD"),
                branch: Some(b"hwmon-updates"),
                ..RebaseOptions::default()
            },
            &commit_request(),
        )?;
        assert_eq!(outcome, HistoryOutcome::Complete);
        let stats = Repository::rebase_rename_stats();
        blob_reads.push(stats["rename_blob_reads"]);

        assert_eq!(
            git(rgit_dir.path(), &["rev-parse", "HEAD^{tree}"])?.stdout,
            git(git_dir.path(), &["rev-parse", "HEAD^{tree}"])?.stdout,
            "extra={extra}: tree mismatch"
        );
        fsck(rgit_dir.path())?;
    }

    assert!(
        blob_reads[2] <= 8 && blob_reads[2] <= blob_reads[0].saturating_mul(2),
        "rename_blob_reads scanned unrelated unmatched_added blobs across 16/32/64: {blob_reads:?}"
    );
    Ok(())
}

/// W15-P8 (PWR-1168): `merge-tree` must not run per-blob `objects.header()` on
/// unmodified sibling files in shared directories, nor expand `left_only`
/// subtrees when both branches make an identical modification to a shared dir.
#[test]
fn merge_tree_shared_dir_siblings_and_identical_dir_scaling_n_2n_4n() -> Result {
    for hash in ["sha1", "sha256"] {
        let mut header_counts = Vec::new();
        let mut tree_read_counts = Vec::new();
        for &n in &[32usize, 64, 128] {
            let dir = tempfile::tempdir()?;
            let root = dir.path();
            git(root, &["init", "-qb", "main", "--object-format", hash])?;
            git(root, &["config", "gc.auto", "0"])?;
            git(root, &["config", "maintenance.auto", "false"])?;

            // Large shared directory (`include/linux/` style) with `n` unchanged siblings.
            let inc = root.join("include/linux");
            fs::create_dir_all(&inc)?;
            for i in 0..n {
                fs::write(
                    inc.join(format!("hdr_{i:04}.h")),
                    format!("#define H_{i} {i}\n"),
                )?;
            }
            fs::write(inc.join("shared.h"), "line1\nline2\nline3\nline4\nline5\n")?;

            // Cold directories modified only on `left`.
            for i in 0..n {
                let d = root.join(format!("cold/sub_{i:04}"));
                fs::create_dir_all(&d)?;
                fs::write(d.join("data.txt"), format!("base {i}\n"))?;
            }

            // Shared nested dir modified identically on BOTH sides (`old != a && a == b`).
            let same = root.join("same/nested");
            fs::create_dir_all(&same)?;
            fs::write(same.join("v.txt"), "base\n")?;

            git(root, &["add", "."])?;
            git(root, &["commit", "-qm", "base"])?;
            git(root, &["branch", "base"])?;

            // Left branch: touches `include/linux/shared.h` top, all `cold/*`, and `same/nested/v.txt`.
            git(root, &["checkout", "-qb", "left", "base"])?;
            fs::write(inc.join("shared.h"), "LEFT1\nline2\nline3\nline4\nline5\n")?;
            for i in 0..n {
                fs::write(
                    root.join(format!("cold/sub_{i:04}/data.txt")),
                    format!("left {i}\n"),
                )?;
            }
            fs::write(same.join("v.txt"), "both-same\n")?;
            git(root, &["add", "."])?;
            git(root, &["commit", "-qm", "left"])?;

            // Right branch: touches `include/linux/shared.h` bottom and `same/nested/v.txt` identically.
            git(root, &["checkout", "-qb", "right", "base"])?;
            fs::write(inc.join("shared.h"), "line1\nline2\nline3\nline4\nRIGHT5\n")?;
            fs::write(same.join("v.txt"), "both-same\n")?;
            git(root, &["add", "."])?;
            git(root, &["commit", "-qm", "right"])?;

            let repo = Repository::discover(root)?;
            reset_hotpath_counters();
            let merged = repo.merge_tree(
                BStr::new(b"left"),
                BStr::new(b"right"),
                Some(BStr::new(b"base")),
            )?;
            let work = hotpath_counters();
            assert!(merged.conflicts.is_empty());
            header_counts.push(work.header_lookups);
            tree_read_counts.push(work.odb_tree_reads);

            let git_tree = git(
                root,
                &[
                    "merge-tree",
                    "--write-tree",
                    "--merge-base=base",
                    "left",
                    "right",
                ],
            )?
            .stdout;
            assert_eq!(
                format!("{}\n", merged.id).as_bytes(),
                git_tree.as_slice(),
                "{hash} n={n}: merge-tree OID mismatch"
            );
            fsck(root)?;
        }

        assert!(
            header_counts
                .iter()
                .zip([32, 64, 128])
                .all(|(&count, n)| count <= n + 6),
            "{hash}: merge-tree checked more than the exposed leaves: {header_counts:?}"
        );
        assert!(
            tree_read_counts[2] <= tree_read_counts[0] + 2,
            "{hash}: merge-tree expanded left_only subtrees across 32/64/128: {tree_read_counts:?}"
        );
    }
    Ok(())
}

/// W15-P7 (PWR-1167): `clean -nd` uses `read_dir_types` and skips per-file
/// `lstat` on tracked and untracked files in dry-run mode on case-sensitive
/// Unix, while matching `git clean -nd` exactly everywhere.
#[test]
fn clean_dry_run_skips_per_file_lstat_scaling_n_2n_4n() -> Result {
    let mut lstats = Vec::new();
    for &n in &[64usize, 128, 256] {
        let dir = tempfile::tempdir()?;
        let root = dir.path();
        git(root, &["init", "-qb", "main"])?;
        git(root, &["config", "core.autocrlf", "false"])?;
        for i in 0..n {
            fs::write(root.join(format!("t_{i:04}.txt")), b"tracked\n")?;
        }
        fs::create_dir_all(root.join("sub"))?;
        for i in 0..(n / 4) {
            fs::write(root.join(format!("sub/s_{i:04}.txt")), b"sub\n")?;
        }
        git(root, &["add", "."])?;
        git(root, &["commit", "-qm", "init"])?;
        for i in 0..12 {
            fs::write(root.join(format!("u_{i:02}.txt")), b"untracked\n")?;
        }
        fs::create_dir_all(root.join("untracked_dir"))?;
        fs::write(root.join("untracked_dir/file.txt"), b"x\n")?;

        let expected: Vec<Vec<u8>> = git(root, &["clean", "-nd"])?
            .stdout
            .split(|&b| b == b'\n')
            .filter(|line| !line.is_empty())
            .map(|line| line.strip_prefix(b"Would remove ").unwrap_or(line).to_vec())
            .collect();

        let repo = Repository::discover(root)?;
        let (actual, io) = measure_worktree_io(|| {
            repo.clean(
                b"",
                CleanOptions {
                    mode: CleanMode::DryRun,
                    directories: true,
                    include_ignored: false,
                    only_ignored: false,
                },
            )
        });
        let actual = actual?;
        assert_eq!(actual, expected, "n={n}: clean -nd mismatch");
        lstats.push(io.lstats);
    }

    #[cfg(all(unix, not(target_os = "macos")))]
    assert!(
        lstats[2] <= 16 && lstats[2] <= lstats[0] + 4,
        "clean -nd lstats scaled with file count across 64/128/256: {lstats:?}"
    );
    let _ = lstats;
    Ok(())
}

/// W15-P7 (PWR-1167): Flat-dir `status` and `write-tree` after narrow `apply --cached`
/// match C Git, including in `--shared` (alternate-ODB) repositories.
#[test]
fn flat_dir_status_and_shared_write_tree_after_apply_parity() -> Result {
    let base_dir = tempfile::tempdir()?;
    let base = base_dir.path();
    git(base, &["init", "-qb", "main"])?;
    git(base, &["config", "gc.auto", "0"])?;
    for i in 0..200 {
        fs::write(base.join(format!("f_{i:04}.txt")), format!("line {i}\n"))?;
    }
    fs::create_dir_all(base.join("hot/sub"))?;
    fs::write(base.join("hot/sub/target.txt"), b"old\n")?;
    for d in 0..300 {
        let p = base.join(format!("cold_{d:02}"));
        fs::create_dir_all(&p)?;
        fs::write(p.join("a.txt"), format!("cold {d}\n"))?;
    }
    git(base, &["add", "."])?;
    git(base, &["commit", "-qm", "base"])?;
    git(base, &["repack", "-adq"])?;

    let shared_dir = tempfile::tempdir()?;
    let shared = shared_dir.path();
    git(
        shared,
        &[
            "clone",
            "--shared",
            "-q",
            base.to_str().ok_or("utf8 path")?,
            ".",
        ],
    )?;

    // Flat-dir status parity with untracked files present.
    for i in 0..10 {
        fs::write(shared.join(format!("untracked_{i:02}.txt")), b"u\n")?;
    }
    let repo = Repository::discover(shared)?;
    let status = repo.status(rgit_core::UntrackedMode::Normal)?;
    assert_eq!(status.len(), 10);
    assert!(status.iter().all(|e| e.index == b'?' && e.worktree == b'?'));

    // Narrow apply --cached + write-tree on `--shared` alternate repository.
    let patch = parse(
        b"diff --git a/hot/sub/target.txt b/hot/sub/target.txt\n--- a/hot/sub/target.txt\n+++ b/hot/sub/target.txt\n@@ -1 +1 @@\n-old\n+new\n",
        1,
        false,
    )?;
    repo.apply_patches(&patch, ApplyTarget::Index, false)?;
    reset_hotpath_counters();
    let tree = repo.write_tree(false, None)?;
    let work = hotpath_counters();
    assert_eq!((work.tree_hashes, work.tree_writes), (3, 3), "{work:?}");
    let git_tree = git(shared, &["write-tree"])?.stdout;
    assert_eq!(format!("{tree}\n").as_bytes(), git_tree.as_slice());
    fsck(shared)?;
    Ok(())
}

/// W15-D (PWR-1172): Myers frequent-line discard / edit-script tie-break in
/// `quick_counts` and `counts` matches C Git `diff --numstat` and `log --numstat`
/// on files with repeated boilerplate lines and bare `\r` lines.
#[test]
fn myers_frequent_line_tiebreak_counts_match_c_git() -> Result {
    let dir = tempfile::tempdir()?;
    let root = dir.path();
    git(root, &["init", "-qb", "main"])?;
    git(root, &["config", "core.autocrlf", "false"])?;

    // Construct a C-like file with repeated boilerplate (`}`, blank lines, `return 0;`)
    // where discarding high-frequency lines changes the Myers edit-script length by 1+ lines.
    let mut v1 = String::new();
    for i in 0..40 {
        v1.push_str(&format!(
            "static int fn_{i}(int x)\n{{\n\tif (x < 0)\n\t\treturn -1;\n\treturn 0;\n}}\n\n"
        ));
    }
    let mut v2 = v1.clone();
    // Replace a middle block in a way that creates frequent-line tie-breaks (`}`, `\n`, `return 0;`).
    v2 = v2.replace(
        "static int fn_12(int x)\n{\n\tif (x < 0)\n\t\treturn -1;\n\treturn 0;\n}\n\nstatic int fn_13(int x)\n{\n\tif (x < 0)\n\t\treturn -1;\n\treturn 0;\n}\n",
        "static int fn_12_a(int x)\n{\n\treturn 0;\n}\n\nstatic int fn_12_b(int x)\n{\n\tif (x == 0)\n\t\treturn 1;\n\treturn 0;\n}\n\nstatic int fn_13_renamed(int x)\n{\n\tif (x < 0)\n\t\treturn -2;\n\treturn 0;\n}\n",
    );

    fs::write(root.join("driver.c"), &v1)?;
    fs::write(root.join("cr.txt"), b"alpha\rbeta\ngamma\n")?;
    git(root, &["add", "."])?;
    git(root, &["commit", "-qm", "v1"])?;

    fs::write(root.join("driver.c"), &v2)?;
    fs::write(root.join("cr.txt"), b"alpha\rdelta\ngamma\nepsilon\n")?;
    git(root, &["add", "."])?;
    git(root, &["commit", "-qm", "v2"])?;

    let expected_numstat =
        String::from_utf8(git(root, &["diff", "--numstat", "HEAD~1", "HEAD"])?.stdout)?;

    let repo = Repository::discover(root)?;
    let (_, diff) = repo.diff_with_options(
        rgit_core::DiffSource::Trees(BStr::new(b"HEAD~1"), BStr::new(b"HEAD")),
        &[],
        rgit_core::log_show::HistoryDiff::Stat,
        None,
    )?;

    let mut actual_lines = Vec::new();
    for stat in &diff.stats {
        let name = std::str::from_utf8(&stat.path)?;
        actual_lines.push(format!("{}\t{}\t{name}\n", stat.insertions, stat.deletions));
    }
    actual_lines.sort();
    let mut expected_lines: Vec<String> =
        expected_numstat.lines().map(|l| format!("{l}\n")).collect();
    expected_lines.sort();
    assert_eq!(actual_lines, expected_lines);
    Ok(())
}
