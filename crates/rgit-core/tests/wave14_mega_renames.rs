//! Wave 14 Lane 3 (PWR-1147): `mega-renames` bulk directory-rename rebase
//! deterministic scaling (`n / 2n / 4n`) and C Git parity tests.
//!
//! Proves:
//! 1. Subtree-level exact-tree-OID rename matching avoids flattening unchanged
//!    renamed subtrees (`tree_reads` stays O(1) as unchanged subdir count scales `n/2n/4n`).
//! 2. Persistent left-side rename cache builds ONCE (`rename_index_builds == 1`)
//!    across multi-commit rebases instead of recomputing rename matrices per pick.
//! 3. Clean in-memory tree-only rebase picks perform a single final worktree
//!    checkout (`worktree_checkouts == 1`), while preserving exact tree, commit,
//!    conflict, `--empty`, `--update-refs`, and `merge.directoryRenames` parity.

use crate::common::{Result, fsck, git};
use rgit_core::Repository;
use rgit_core::write::{
    CommitRequest, EmptyMode, HistoryAction, HistoryKind, HistoryOutcome, RebaseOptions, Signature,
};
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
    git(root, &["config", "gc.auto", "0"])?;
    git(root, &["config", "maintenance.auto", "false"])?;
    git(root, &["config", "core.autocrlf", "false"])?;
    git(root, &["config", "merge.renameLimit", "30000"])?;
    git(root, &["config", "merge.directoryRenames", "true"])?;
    Ok(())
}

/// Build a synthetic `mega-renames` fixture:
/// - `subdirs` unchanged subdirectories `drivers/sub_<i>/f_<j>.c` (10 files each)
/// - `drivers/hwmon/` with stable files + `Kconfig` (modified on BOTH branches for inexact rename!)
/// - `upstream` branch (`renamed`): modifies `drivers/hwmon/Kconfig` + renames `drivers/` -> `pilots/`
/// - `topic` branch (`hwmon-updates`): `commits` linear picks touching existing files,
///   repeatedly editing `drivers/hwmon/Kconfig`, and adding new files under `drivers/hwmon/`.
///
/// Leaves HEAD on `renamed` (matching `rebase --onto HEAD base hwmon-updates`).
fn build_mega_renames_fixture(
    root: &Path,
    hash: &str,
    ref_format: &str,
    subdirs: usize,
    commits: usize,
) -> Result {
    init_repo(root, hash, ref_format)?;

    for d in 0..subdirs {
        let dir = root.join(format!("drivers/sub_{d:03}"));
        fs::create_dir_all(&dir)?;
        for f in 0..10 {
            fs::write(
                dir.join(format!("file_{f:02}.c")),
                format!(
                    "/* unchanged subdir {d} file {f} */\nint fn_{d}_{f}(void) {{ return {f}; }}\n"
                ),
            )?;
        }
    }
    let hwmon = root.join("drivers/hwmon");
    fs::create_dir_all(&hwmon)?;
    for i in 0..12 {
        fs::write(
            hwmon.join(format!("sensor_{i:02}.c")),
            format!("/* sensor {i} */\nint read_sensor_{i}(void) {{ return {i}; }}\n"),
        )?;
    }
    let mut kconfig = String::new();
    for i in 0..40 {
        kconfig.push_str(&format!(
            "config SENSORS_ITEM_{i:02}\n\ttristate \"Item {i}\"\n\n"
        ));
    }
    fs::write(hwmon.join("Kconfig"), &kconfig)?;
    fs::write(
        hwmon.join("Makefile"),
        "obj-y += sensor_00.o\nobj-y += sensor_01.o\n",
    )?;
    fs::write(root.join("README.md"), "mega renames fixture\n")?;

    git(root, &["add", "."])?;
    git(root, &["commit", "-qm", "base"])?;
    git(root, &["branch", "base"])?;

    // Topic branch (`hwmon-updates`): `commits` commits touching existing files,
    // modifying inexactly-renamed `Kconfig`, and adding new files under `drivers/hwmon/`.
    git(root, &["checkout", "-qb", "hwmon-updates", "base"])?;
    for c in 0..commits {
        let target_sensor = root.join(format!("drivers/hwmon/sensor_{:02}.c", c % 4));
        let mut body = fs::read_to_string(&target_sensor)?;
        body.push_str(&format!("/* topic commit {c} */\n"));
        fs::write(&target_sensor, body)?;

        if c % 3 == 0 {
            // Also modify `drivers/hwmon/Kconfig` at the bottom (upstream edits top -> clean 3-way merge!).
            let mut kc = fs::read_to_string(root.join("drivers/hwmon/Kconfig"))?;
            kc.push_str(&format!(
                "config SENSORS_TOPIC_{c:02}\n\ttristate \"Topic {c}\"\n\n"
            ));
            fs::write(root.join("drivers/hwmon/Kconfig"), kc)?;
        }
        if c % 2 == 1 {
            // Add a brand-new file under `drivers/hwmon/` -> must relocate to `pilots/hwmon/`.
            fs::write(
                root.join(format!("drivers/hwmon/new_chip_{c:02}.c")),
                format!("/* new chip added in commit {c} */\n"),
            )?;
        }
        git(root, &["add", "."])?;
        git(root, &["commit", "-qm", &format!("hwmon commit {c:02}")])?;
    }

    // Upstream branch (`renamed`): edits top of `Kconfig` (so it becomes an inexact rename!),
    // then renames `drivers/` -> `pilots/`.
    git(root, &["checkout", "-qb", "renamed", "base"])?;
    let mut upstream_kc = String::from("# upstream header comment\n");
    upstream_kc.push_str(&kconfig);
    fs::write(root.join("drivers/hwmon/Kconfig"), upstream_kc)?;
    git(root, &["add", "drivers/hwmon/Kconfig"])?;
    git(root, &["commit", "-qm", "upstream tweak Kconfig"])?;
    git(root, &["mv", "drivers", "pilots"])?;
    git(root, &["commit", "-qm", "Rename drivers/ to pilots/"])?;
    Ok(())
}

fn assert_rebase_parity(rgit_root: &Path, git_root: &Path, ctx: &str) -> Result {
    let rgit_tree = git(rgit_root, &["rev-parse", "HEAD^{tree}"])?.stdout;
    let git_tree = git(git_root, &["rev-parse", "HEAD^{tree}"])?.stdout;
    assert_eq!(rgit_tree, git_tree, "{ctx}: final HEAD tree mismatch");

    let rgit_chain = git(rgit_root, &["log", "--format=%T %s", "renamed..HEAD"])?.stdout;
    let git_chain = git(git_root, &["log", "--format=%T %s", "renamed..HEAD"])?.stdout;
    assert_eq!(
        String::from_utf8_lossy(&rgit_chain),
        String::from_utf8_lossy(&git_chain),
        "{ctx}: rebased commit tree chain mismatch"
    );

    let rgit_head = git(rgit_root, &["symbolic-ref", "HEAD"])?.stdout;
    let git_head = git(git_root, &["symbolic-ref", "HEAD"])?.stdout;
    assert_eq!(rgit_head, git_head, "{ctx}: HEAD symref mismatch");

    let rgit_status = git(rgit_root, &["status", "--porcelain"])?.stdout;
    assert!(
        rgit_status.is_empty(),
        "{ctx}: dirty status after rebase: {}",
        String::from_utf8_lossy(&rgit_status)
    );
    fsck(rgit_root)?;
    Ok(())
}

#[test]
fn mega_renames_scaling_by_directory_size_n_2n_4n() -> Result {
    let mut tree_reads = Vec::new();
    let mut blob_reads = Vec::new();

    for &subdirs in &[8usize, 16, 32] {
        let commits = 6;
        let rgit_dir = tempfile::tempdir()?;
        let git_dir = tempfile::tempdir()?;
        build_mega_renames_fixture(rgit_dir.path(), "sha1", "files", subdirs, commits)?;
        build_mega_renames_fixture(git_dir.path(), "sha1", "files", subdirs, commits)?;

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

        assert_rebase_parity(
            rgit_dir.path(),
            git_dir.path(),
            &format!("subdirs={subdirs} commits={commits}"),
        )?;

        assert_eq!(
            stats["rename_index_builds"], 1,
            "subdirs={subdirs}: must build left rename index once, not per commit: {stats:?}"
        );
        assert!(
            stats["exact_subtree_matches"] >= subdirs as u64,
            "subdirs={subdirs}: expected >= {subdirs} exact subtree OID matches: {stats:?}"
        );
        assert_eq!(
            stats["worktree_checkouts"], 1,
            "subdirs={subdirs}: must perform a single final worktree checkout: {stats:?}"
        );
        assert_eq!(
            stats["in_memory_commits"], commits as u64,
            "subdirs={subdirs}: all {commits} commits should run in memory: {stats:?}"
        );
        assert!(
            stats["rename_blob_reads"] <= 8,
            "subdirs={subdirs}: inexact rename for Kconfig must not scan unrelated subdirs: {stats:?}"
        );
        tree_reads.push(stats["tree_reads"]);
        blob_reads.push(stats["rename_blob_reads"]);
    }

    // Unchanged renamed subtrees (`drivers/sub_<i>` -> `pilots/sub_<i>`) are
    // matched by exact tree OID and never opened, so `tree_reads` stays O(1)
    // as `subdirs` quadruples from 8 -> 16 -> 32!
    assert!(
        tree_reads[2] <= tree_reads[0] + 10,
        "tree_reads exploded as unchanged subdirs scaled n/2n/4n: {tree_reads:?}"
    );
    assert_eq!(
        blob_reads[0], blob_reads[2],
        "rename_blob_reads must stay invariant as unchanged subdirs scale: {blob_reads:?}"
    );
    Ok(())
}

#[test]
fn mega_renames_scaling_by_commit_count_n_2n_4n() -> Result {
    let mut tree_reads = Vec::new();

    for &commits in &[4usize, 8, 16] {
        let subdirs = 20;
        let rgit_dir = tempfile::tempdir()?;
        let git_dir = tempfile::tempdir()?;
        build_mega_renames_fixture(rgit_dir.path(), "sha1", "files", subdirs, commits)?;
        build_mega_renames_fixture(git_dir.path(), "sha1", "files", subdirs, commits)?;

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

        assert_rebase_parity(
            rgit_dir.path(),
            git_dir.path(),
            &format!("subdirs={subdirs} commits={commits}"),
        )?;

        assert_eq!(
            stats["rename_index_builds"], 1,
            "commits={commits}: rename index must be built once and reused across all picks: {stats:?}"
        );
        assert_eq!(
            stats["worktree_checkouts"], 1,
            "commits={commits}: must perform single final worktree checkout: {stats:?}"
        );
        assert_eq!(
            stats["in_memory_commits"], commits as u64,
            "commits={commits}: expected {commits} in-memory commits: {stats:?}"
        );
        assert!(
            stats["rename_cache_hits"] >= commits as u64,
            "commits={commits}: expected persistent rename cache hits >= {commits}: {stats:?}"
        );
        let candidates = stats["exact_candidate_visits"];
        assert!(
            candidates >= 24 && candidates <= 30 + 4 * commits as u64,
            "non-incremental pairing: {stats:?}"
        );
        tree_reads.push(stats["tree_reads"]);
    }

    // Linear in commit count K (4 -> 8 -> 16 = 4x commits => well under 5x tree reads,
    // proving zero O(K^2) or O(K * N) tree re-walks!).
    assert!(
        tree_reads[2] <= tree_reads[0].saturating_mul(5),
        "tree_reads scaled superlinearly with commit count (4/8/16): {tree_reads:?}"
    );
    Ok(())
}

#[test]
fn mega_renames_directory_policies_conflicts_empty_and_update_refs_parity() -> Result {
    // 1. Directory rename policies (`true`, `false`, `conflict`) across sha1/files and sha256/reftable.
    for (hash, ref_format) in [("sha1", "files"), ("sha256", "reftable")] {
        for policy in ["true", "false", "conflict"] {
            let rgit_dir = tempfile::tempdir()?;
            let git_dir = tempfile::tempdir()?;
            build_mega_renames_fixture(rgit_dir.path(), hash, ref_format, 6, 4)?;
            build_mega_renames_fixture(git_dir.path(), hash, ref_format, 6, 4)?;
            git(
                rgit_dir.path(),
                &["config", "merge.directoryRenames", policy],
            )?;
            git(
                git_dir.path(),
                &["config", "merge.directoryRenames", policy],
            )?;

            let git_out = crate::common::git_command(git_dir.path())
                .args([
                    "rebase",
                    "--merge",
                    "--onto",
                    "HEAD",
                    "base",
                    "hwmon-updates",
                ])
                .output()?;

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

            if policy == "conflict" {
                assert!(
                    !git_out.status.success(),
                    "{hash}/{ref_format} policy=conflict: expected C Git conflict"
                );
                assert!(
                    matches!(outcome, HistoryOutcome::Conflicted(_)),
                    "{hash}/{ref_format} policy=conflict: expected rgit conflict, got {outcome:?}"
                );
                let rgit_stages = git(rgit_dir.path(), &["ls-files", "-u"])?.stdout;
                let git_stages = git(git_dir.path(), &["ls-files", "-u"])?.stdout;
                assert_eq!(
                    String::from_utf8_lossy(&rgit_stages),
                    String::from_utf8_lossy(&git_stages),
                    "{hash}/{ref_format} policy=conflict: unmerged stages mismatch"
                );
                // Resolve by staging the relocated file and continuing!
                git(rgit_dir.path(), &["add", "pilots/hwmon/new_chip_01.c"])?;
                git(git_dir.path(), &["add", "pilots/hwmon/new_chip_01.c"])?;
                let next_rgit = repo.recover_history(
                    HistoryKind::Rebase,
                    HistoryAction::Continue,
                    &commit_request(),
                )?;
                let next_git = crate::common::git_command(git_dir.path())
                    .args(["rebase", "--continue"])
                    .env("GIT_EDITOR", "true")
                    .output()?;
                // Commit 3 also adds `new_chip_03.c`, causing a second directory-rename conflict.
                assert!(!next_git.status.success());
                assert!(matches!(next_rgit, HistoryOutcome::Conflicted(_)));
                git(rgit_dir.path(), &["add", "pilots/hwmon/new_chip_03.c"])?;
                git(git_dir.path(), &["add", "pilots/hwmon/new_chip_03.c"])?;
                let done_rgit = repo.recover_history(
                    HistoryKind::Rebase,
                    HistoryAction::Continue,
                    &commit_request(),
                )?;
                assert_eq!(done_rgit, HistoryOutcome::Complete);
                git(
                    git_dir.path(),
                    &["-c", "core.editor=true", "rebase", "--continue"],
                )?;
                assert_rebase_parity(
                    rgit_dir.path(),
                    git_dir.path(),
                    &format!("{hash}/{ref_format} policy={policy}"),
                )?;
            } else {
                assert!(
                    git_out.status.success(),
                    "{hash}/{ref_format} policy={policy}: C Git failed: {}",
                    String::from_utf8_lossy(&git_out.stderr)
                );
                assert_eq!(outcome, HistoryOutcome::Complete);
                assert_rebase_parity(
                    rgit_dir.path(),
                    git_dir.path(),
                    &format!("{hash}/{ref_format} policy={policy}"),
                )?;
            }
        }
    }

    // 2. `--update-refs` + `--empty=drop` during bulk directory-rename rebase.
    let rgit_dir = tempfile::tempdir()?;
    let git_dir = tempfile::tempdir()?;
    for root in [rgit_dir.path(), git_dir.path()] {
        build_mega_renames_fixture(root, "sha1", "files", 6, 4)?;
        // Add a stacked branch pointing at an intermediate commit on `hwmon-updates`.
        git(root, &["branch", "mid-stack", "hwmon-updates~2"])?;
        // Add a commit on `hwmon-updates` that duplicates upstream's exact change (becomes empty).
        git(root, &["checkout", "-q", "hwmon-updates"])?;
        let mut kc = String::from("# upstream header comment\n");
        for i in 0..40 {
            kc.push_str(&format!(
                "config SENSORS_ITEM_{i:02}\n\ttristate \"Item {i}\"\n\n"
            ));
        }
        kc.push_str("config SENSORS_TOPIC_00\n\ttristate \"Topic 0\"\n\n");
        kc.push_str("config SENSORS_TOPIC_03\n\ttristate \"Topic 3\"\n\n");
        fs::write(root.join("drivers/hwmon/Kconfig"), kc)?;
        git(root, &["add", "drivers/hwmon/Kconfig"])?;
        git(root, &["commit", "-qm", "already in upstream"])?;
        git(root, &["checkout", "-q", "renamed"])?;
    }

    git(
        git_dir.path(),
        &[
            "rebase",
            "--merge",
            "--update-refs",
            "--empty=drop",
            "--onto",
            "HEAD",
            "base",
            "hwmon-updates",
        ],
    )?;

    let repo = Repository::discover_integration(rgit_dir.path())?;
    let outcome = repo.rebase_with_options(
        RebaseOptions {
            upstream: Some(b"base"),
            onto: Some(b"HEAD"),
            branch: Some(b"hwmon-updates"),
            update_refs: true,
            empty: Some(EmptyMode::Drop),
            ..RebaseOptions::default()
        },
        &commit_request(),
    )?;
    assert_eq!(outcome, HistoryOutcome::Complete);
    assert_rebase_parity(rgit_dir.path(), git_dir.path(), "update-refs+empty=drop")?;
    assert_eq!(
        git(rgit_dir.path(), &["rev-parse", "mid-stack^{tree}"])?.stdout,
        git(git_dir.path(), &["rev-parse", "mid-stack^{tree}"])?.stdout,
        "stacked ref mid-stack tree mismatch"
    );
    Ok(())
}

fn snapshot(root: &Path, subject: &str) -> Result {
    git(root, &["add", "-A"])?;
    git(root, &["commit", "-qm", subject])?;
    Ok(())
}

#[test]
fn right_rename_reads_and_unique_names_precede_matrix_limit() -> Result {
    for directory_policy in ["false", "true"] {
        let tmp = tempfile::tempdir()?;
        let root = tmp.path();
        init_repo(root, "sha1", "files")?;
        git(root, &["config", "merge.renameLimit", "1"])?;
        git(
            root,
            &["config", "merge.directoryRenames", directory_policy],
        )?;
        fs::create_dir_all(root.join("old/sub"))?;
        let body = |name: &str| (0..30).map(|i| format!("{name} {i}\n")).collect::<String>();
        for name in ["a", "b"] {
            fs::write(root.join("old/sub").join(name), body(name))?;
        }
        snapshot(root, "base")?;
        git(root, &["branch", "base"])?;
        git(root, &["checkout", "-qb", "topic"])?;
        fs::rename(root.join("old"), root.join("new"))?;
        for name in ["a", "b"] {
            fs::write(
                root.join("new/sub").join(name),
                format!("topic\n{}", body(name)),
            )?;
        }
        snapshot(root, "move")?;
        git(root, &["checkout", "-q", "main"])?;
        for name in ["a", "b"] {
            fs::write(
                root.join("old/sub").join(name),
                format!("{}upstream\n", body(name)),
            )?;
        }
        snapshot(root, "upstream")?;
        Repository::reset_rebase_rename_stats();
        let repo = Repository::discover_integration(root)?;
        let outcome = repo.rebase_with_options(
            RebaseOptions {
                upstream: Some(b"base"),
                onto: Some(b"HEAD"),
                branch: Some(b"topic"),
                ..Default::default()
            },
            &commit_request(),
        )?;
        assert_eq!(outcome, HistoryOutcome::Complete);
        for name in ["a", "b"] {
            assert_eq!(
                fs::read_to_string(root.join("new/sub").join(name))?,
                format!("topic\n{}upstream\n", body(name))
            );
        }
        if directory_policy == "false" {
            let stats = Repository::rebase_rename_stats();
            assert_eq!(stats["rename_blob_reads"], 4, "{stats:?}");
            assert_eq!(stats["worktree_checkouts"], 1);
        }
    }
    Ok(())
}

#[test]
fn directory_rename_carries_upstream_addition_above_matching_subtree() -> Result {
    let tmp = tempfile::tempdir()?;
    let root = tmp.path();
    init_repo(root, "sha1", "files")?;
    git(root, &["config", "merge.directoryRenames", "true"])?;
    fs::create_dir_all(root.join("old/sub"))?;
    fs::write(root.join("old/sub/a"), "content\n")?;
    snapshot(root, "base")?;
    git(root, &["branch", "base"])?;
    git(root, &["checkout", "-qb", "topic"])?;
    fs::rename(root.join("old"), root.join("new"))?;
    snapshot(root, "move")?;
    git(root, &["checkout", "-q", "main"])?;
    fs::write(root.join("old/extra"), "upstream\n")?;
    snapshot(root, "addition")?;
    let repo = Repository::discover_integration(root)?;
    let outcome = repo.rebase_with_options(
        RebaseOptions {
            upstream: Some(b"base"),
            onto: Some(b"HEAD"),
            branch: Some(b"topic"),
            ..Default::default()
        },
        &commit_request(),
    )?;
    assert_eq!(outcome, HistoryOutcome::Complete);
    assert_eq!(fs::read(root.join("new/extra"))?, b"upstream\n");
    assert!(!root.join("old/extra").exists());
    Ok(())
}

#[test]
fn competing_rename_sources_choose_higher_similarity_after_clean_pick() -> Result {
    let tmp = tempfile::tempdir()?;
    let root = tmp.path();
    init_repo(root, "sha1", "files")?;
    let body = |n| {
        (0..20)
            .map(|i| format!("{} {i:02}\n", if i < n { "same" } else { "diff" }))
            .collect::<String>()
    };
    for (path, n) in [("a", 12), ("b", 18)] {
        fs::write(root.join(path), body(n))?;
    }
    snapshot(root, "base")?;
    git(root, &["branch", "base"])?;
    git(root, &["checkout", "-qb", "topic"])?;
    fs::write(root.join("prefix"), "prefix\n")?;
    snapshot(root, "prefix")?;
    for (path, n) in [("a", 12), ("b", 18)] {
        fs::write(root.join(path), format!("edit {path}\n{}", body(n)))?;
    }
    snapshot(root, "edit both")?;
    git(root, &["checkout", "-q", "main"])?;
    git(root, &["rm", "a", "b"])?;
    fs::write(root.join("c"), body(20))?;
    snapshot(root, "rename b")?;
    let repo = Repository::discover_integration(root)?;
    let outcome = repo.rebase_with_options(
        RebaseOptions {
            upstream: Some(b"base"),
            onto: Some(b"HEAD"),
            branch: Some(b"topic"),
            ..Default::default()
        },
        &commit_request(),
    )?;
    assert!(matches!(outcome, HistoryOutcome::Conflicted(_)));
    assert_eq!(
        fs::read_to_string(root.join("c"))?,
        format!("edit b\n{}", body(20))
    );
    assert_eq!(
        git(root, &["diff", "--name-only", "--diff-filter=U"])?.stdout,
        b"a\n"
    );
    Ok(())
}
