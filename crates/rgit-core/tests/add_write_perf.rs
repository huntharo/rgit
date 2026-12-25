//! Deterministic operation-count, parity, and ADR-0003 failpoint tests for
//! `add -u` staging and batched loose-object publication (PWR-757).

use crate::common;

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use common::{Result, fsck, git};
use rgit_core::write::{AddOptions, InitOptions, ObjectFormat, init};
use rgit_core::{BStr, Repository};
use tempfile::tempdir;

fn parse_io_counts(stderr: &[u8]) -> BTreeMap<String, usize> {
    let mut counts = BTreeMap::new();
    for line in String::from_utf8_lossy(stderr).lines() {
        if let Some(rest) = line
            .strip_prefix("rgit-test-io ")
            .or_else(|| line.strip_prefix("rgit-test-write-io "))
            && let Some((op, value)) = rest.split_once(' ')
            && let Ok(n) = value.trim().parse::<usize>()
        {
            *counts.entry(op.to_owned()).or_insert(0) += n;
        }
    }
    counts
}

fn spawn_counted(
    scenario: &str,
    repo: &Path,
    failpoint: Option<&str>,
) -> Result<(bool, String, BTreeMap<String, usize>)> {
    let mut cmd = std::process::Command::new(std::env::current_exe()?);
    cmd.args([
        "--exact",
        "add_write_perf::child_runner",
        "--nocapture",
        "--test-threads=1",
    ])
    .env("RGIT_TEST_COUNT_IO", "1")
    .env("RGIT_TEST_COUNT_WRITE_IO", "1")
    .env("RGIT_ADD_PERF_SCENARIO", scenario)
    .env("RGIT_ADD_PERF_PATH", repo);
    if let Some(fp) = failpoint {
        cmd.env("RGIT_FAILPOINT", fp);
    }
    let output = cmd.output()?;
    let stdout = String::from_utf8(output.stdout)?;
    let counts = parse_io_counts(&output.stderr);
    let result = stdout
        .lines()
        .find_map(|line| {
            line.split_once("PERF_RESULT ")
                .map(|(_, value)| value.to_owned())
        })
        .unwrap_or_default();
    Ok((output.status.success(), result, counts))
}

#[test]
fn child_runner() -> Result {
    let Some(scenario) = std::env::var_os("RGIT_ADD_PERF_SCENARIO") else {
        return Ok(());
    };
    let path =
        PathBuf::from(std::env::var_os("RGIT_ADD_PERF_PATH").ok_or("RGIT_ADD_PERF_PATH unset")?);
    let scenario = scenario.to_string_lossy();
    let repo = Repository::discover(&path)?;
    let outcome = match scenario.as_ref() {
        "add-u" => repo.add_with_options(
            &[],
            AddOptions {
                update: true,
                ..AddOptions::default()
            },
        ),
        "add-all" => repo.add_with_options(
            &[],
            AddOptions {
                all: true,
                ..AddOptions::default()
            },
        ),
        _ => return Err(format!("unknown scenario {scenario}").into()),
    };
    match outcome {
        Ok(out) => println!(
            "PERF_RESULT ok staged={} removed={}",
            out.staged.len(),
            out.removed.len()
        ),
        Err(error) => println!("PERF_RESULT err {error}"),
    }
    Ok(())
}

fn set_past_mtime(path: &Path, secs_ago: u64) -> Result {
    let past = SystemTime::now()
        .checked_sub(Duration::from_secs(secs_ago))
        .unwrap_or(SystemTime::UNIX_EPOCH);
    fs::File::options()
        .write(true)
        .open(path)?
        .set_modified(past)?;
    Ok(())
}

fn build_tracked_repo(root: &Path, dirs: usize, files_per_dir: usize) -> Result<Vec<String>> {
    init(root, &InitOptions::default())?;
    let mut paths = Vec::with_capacity(dirs * files_per_dir);
    for d in 0..dirs {
        let dir = root.join(format!("dir_{d:02}/sub"));
        fs::create_dir_all(&dir)?;
        for f in 0..files_per_dir {
            let rel = format!("dir_{d:02}/sub/file_{f:03}.txt");
            fs::write(root.join(&rel), format!("initial content d={d} f={f}\n"))?;
            paths.push(rel);
        }
    }
    git(root, &["add", "."])?;
    git(
        root,
        &[
            "-c",
            "user.name=Test",
            "-c",
            "user.email=test@example.com",
            "commit",
            "-q",
            "-m",
            "initial",
        ],
    )?;
    Ok(paths)
}

fn has_temp_objects(git_dir: &Path) -> Result<bool> {
    let objects = git_dir.join("objects");
    if !objects.is_dir() {
        return Ok(false);
    }
    for entry in fs::read_dir(&objects)? {
        let path = entry?.path();
        if path.is_dir() {
            for child in fs::read_dir(&path)? {
                let name = child?.file_name();
                if name.to_string_lossy().starts_with("tmp_obj_") {
                    return Ok(true);
                }
            }
        }
    }
    Ok(false)
}

/// REQ-PERF-785: Unchanged tracked files during `add -u`, including stat-only
/// refreshes, never enter prepared blobs and trigger zero loose-object writes
/// or object/fan-out fsyncs.
#[test]
fn unchanged_add_update_writes_and_syncs_zero_objects() -> Result {
    let temp = tempdir()?;
    let root = temp.path().join("repo");
    let paths = build_tracked_repo(&root, 12, 10)?;
    let total = paths.len();

    // 1. Clean `add -u`: 0 prepared blobs, 0 writes, 0 object/fanout fsyncs.
    let (ok, res, counts) = spawn_counted("add-u", &root, None)?;
    assert!(ok, "child failed");
    assert_eq!(res, "ok staged=0 removed=0");
    if cfg!(debug_assertions) {
        assert_eq!(counts.get("add-prepared-blob").copied().unwrap_or(0), 0);
        assert_eq!(counts.get("obj-write-temp").copied().unwrap_or(0), 0);
        assert_eq!(counts.get("obj-file-sync").copied().unwrap_or(0), 0);
        assert_eq!(counts.get("obj-fan-sync").copied().unwrap_or(0), 0);
        assert_eq!(counts.get("obj-objects-sync").copied().unwrap_or(0), 0);
    }

    // 2. Stat-only refresh on ALL 120 unchanged files (rewriting identical bytes
    //    with a different mtime so every entry has `entry.stat != stat` while
    //    `entry.id == id`). Still 0 prepared blobs and 0 object writes/fsyncs!
    for rel in &paths {
        let p = root.join(rel);
        let bytes = fs::read(&p)?;
        fs::write(&p, &bytes)?;
        set_past_mtime(&p, 30)?;
    }
    let (ok, res, counts) = spawn_counted("add-u", &root, None)?;
    assert!(ok, "child failed");
    assert_eq!(res, "ok staged=0 removed=0");
    if cfg!(debug_assertions) {
        assert_eq!(counts.get("add-prepared-blob").copied().unwrap_or(0), 0);
        assert_eq!(counts.get("obj-write-temp").copied().unwrap_or(0), 0);
        assert_eq!(counts.get("obj-file-sync").copied().unwrap_or(0), 0);
        assert_eq!(counts.get("obj-fan-sync").copied().unwrap_or(0), 0);
        assert_eq!(counts.get("obj-objects-sync").copied().unwrap_or(0), 0);
        assert_eq!(counts.get("add-worktree-read").copied().unwrap_or(0), total);
    }

    // 3. Non-racy rows skip all content reads (files 30s old, index 10s old).
    set_past_mtime(&root.join(".git/index"), 10)?;
    let (ok, res, counts) = spawn_counted("add-u", &root, None)?;
    assert!(ok, "child failed");
    assert_eq!(res, "ok staged=0 removed=0");
    if cfg!(debug_assertions) {
        assert_eq!(counts.get("add-worktree-read").copied().unwrap_or(0), 0);
        assert_eq!(counts.get("add-blob-hash").copied().unwrap_or(0), 0);
        assert_eq!(counts.get("add-prepared-blob").copied().unwrap_or(0), 0);
        assert_eq!(counts.get("obj-write-temp").copied().unwrap_or(0), 0);
    }
    fsck(&root)?;
    Ok(())
}

/// REQ-PERF-786: Batch `add -u` over multiple modified files reads and hashes
/// each modified file once, opens the object database at most once, syncs
/// `objects/` at most once, and syncs each distinct touched fan-out dir once.
#[test]
fn batch_add_deduplicates_directory_syncs_and_reads_once() -> Result {
    let temp = tempdir()?;
    let root = temp.path().join("repo");
    let paths = build_tracked_repo(&root, 20, 10)?;
    let total = paths.len();
    // Pack existing objects so modified files hit fresh fan-out directories.
    git(&root, &["gc", "-q"])?;

    // Choose 25 modified contents, including two distinct blobs that share a
    // fan-out prefix so we explicitly verify fan-out directory sync dedup.
    let modified_count = 25usize;
    let mut distinct_fanouts = BTreeSet::new();
    let mut chosen_contents: Vec<String> = Vec::new();
    let mut fanout_to_seen: BTreeMap<String, usize> = BTreeMap::new();
    let mut seq = 0usize;
    let mut found_collision = false;
    while chosen_contents.len() < modified_count {
        let candidate = format!("batch-modified-payload-{seq}\n");
        seq += 1;
        let rel = &paths[chosen_contents.len()];
        let full = root.join(rel);
        fs::write(&full, &candidate)?;
        let oid_hex = String::from_utf8(git(&root, &["hash-object", rel])?.stdout)?
            .trim()
            .to_owned();
        let fanout = oid_hex[..2].to_owned();
        if chosen_contents.len() + 1 == modified_count && !found_collision {
            if fanout_to_seen.contains_key(&fanout) {
                found_collision = true;
            } else {
                continue;
            }
        }
        let count = fanout_to_seen.entry(fanout.clone()).or_insert(0);
        if *count >= 1 {
            found_collision = true;
        }
        *count += 1;
        distinct_fanouts.insert(fanout);
        chosen_contents.push(candidate);
    }
    assert!(
        distinct_fanouts.len() < modified_count,
        "test fixture must share at least one fan-out dir to verify dedup"
    );

    // Enable loose-object fsync to verify batch file-sync and fan-out dedup
    // budgets (default core.fsync skips loose-object fsyncs).
    git(&root, &["config", "core.fsync", "all"])?;
    // Force content verification for every row, even across a clock tick.
    set_past_mtime(&root.join(".git/index"), 3600)?;
    let (ok, res, counts) = spawn_counted("add-u", &root, None)?;
    assert!(ok, "child failed");
    assert_eq!(res, format!("ok staged={modified_count} removed=0"));
    if cfg!(debug_assertions) {
        assert_eq!(
            counts.get("add-prepared-blob").copied().unwrap_or(0),
            modified_count,
            "only modified files enter prepared.blobs: {counts:?}"
        );
        assert_eq!(
            counts.get("add-worktree-read").copied().unwrap_or(0),
            total,
            "each tracked file read exactly once (no double read for modified files): {counts:?}"
        );
        assert_eq!(
            counts.get("add-blob-hash").copied().unwrap_or(0),
            total,
            "each tracked file hashed exactly once: {counts:?}"
        );
        assert!(
            counts.get("obj-odb-open").copied().unwrap_or(0) <= 1,
            "ODB opened at most once for the whole batch: {counts:?}"
        );
        assert_eq!(
            counts.get("obj-write-temp").copied().unwrap_or(0),
            modified_count,
            "one loose object written per modified file: {counts:?}"
        );
        assert_eq!(
            counts.get("obj-file-sync").copied().unwrap_or(0),
            modified_count,
            "every written loose object is synced when core.fsync=all: {counts:?}"
        );
        assert!(
            counts.get("obj-objects-sync").copied().unwrap_or(0) <= 1,
            "objects/ synced at most once for the entire batch: {counts:?}"
        );
        assert_eq!(
            counts.get("obj-fan-sync").copied().unwrap_or(0),
            distinct_fanouts.len(),
            "each distinct fan-out dir synced once when core.fsync=all: {counts:?}"
        );
    }
    assert!(!has_temp_objects(&root.join(".git"))?);
    fsck(&root)?;

    // Reset to default core.fsync and verify second batch performs zero loose-object fsyncs.
    git(&root, &["config", "--unset", "core.fsync"])?;
    // Once non-racy, only the newly modified files need content reads.
    for rel in &paths {
        set_past_mtime(&root.join(rel), 30)?;
    }
    git(&root, &["update-index", "--refresh"])?;
    set_past_mtime(&root.join(".git/index"), 10)?;
    let second_batch = 10usize;
    for rel in paths.iter().take(second_batch) {
        fs::write(root.join(rel), format!("second-edit-{rel}\n"))?;
    }
    let (ok, res, counts) = spawn_counted("add-u", &root, None)?;
    assert!(ok, "child failed");
    assert_eq!(res, format!("ok staged={second_batch} removed=0"));
    if cfg!(debug_assertions) {
        assert_eq!(
            counts.get("add-worktree-read").copied().unwrap_or(0),
            second_batch,
            "add -u reads ONLY the modified files: {counts:?}"
        );
        assert_eq!(
            counts.get("add-blob-hash").copied().unwrap_or(0),
            second_batch,
            "add -u hashes ONLY the modified files: {counts:?}"
        );
        assert_eq!(
            counts.get("obj-file-sync").copied().unwrap_or(0),
            0,
            "default core.fsync skips loose-object file fsyncs: {counts:?}"
        );
        assert_eq!(
            counts.get("obj-fan-sync").copied().unwrap_or(0),
            0,
            "default core.fsync skips loose-object fan-out dir fsyncs: {counts:?}"
        );
        assert_eq!(
            counts.get("obj-objects-sync").copied().unwrap_or(0),
            0,
            "default core.fsync skips objects/ dir fsyncs: {counts:?}"
        );
    }
    fsck(&root)?;
    Ok(())
}

/// REQ-PERF-787: Tracked `add -u` scans reuse anchored directory handles
/// across siblings in `prescan` and preflight so directory opens scale with
/// unique directories rather than tracked file count.
#[test]
fn prepare_add_reuses_directory_handles_across_siblings() -> Result {
    let measure = |files_per_dir: usize, racy: bool| -> Result<BTreeMap<String, usize>> {
        let temp = tempdir()?;
        let root = temp.path().join("repo");
        let paths = build_tracked_repo(&root, 2, files_per_dir)?;
        for rel in &paths {
            set_past_mtime(&root.join(rel), 60)?;
        }
        git(&root, &["update-index", "--refresh"])?;
        set_past_mtime(&root.join(".git/index"), if racy { 120 } else { 10 })?;
        for rel in paths.iter().take(5) {
            fs::write(root.join(rel), format!("sibling-edit-{rel}\n"))?;
        }
        let (ok, res, counts) = spawn_counted("add-u", &root, None)?;
        assert!(ok, "child failed");
        assert_eq!(res, "ok staged=5 removed=0");
        fsck(&root)?;
        if cfg!(debug_assertions) {
            let reads = if racy { paths.len() } else { 5 };
            assert_eq!(counts.get("add-worktree-read").copied().unwrap_or(0), reads);
            assert_eq!(counts.get("add-prepared-blob").copied().unwrap_or(0), 5);
        }
        Ok(counts)
    };

    for racy in [false, true] {
        let small = measure(20, racy)?;
        let large = measure(200, racy)?;
        // Under `--features failpoints`, `fsx` also emits exact `sub` (directory
        // open) counts: a 10x increase in sibling files across the same 2 dirs
        // must keep directory opens bounded rather than scaling 10x with files.
        if cfg!(all(feature = "failpoints", debug_assertions)) {
            let small_subs = small.get("sub").copied().unwrap_or(0);
            let large_subs = large.get("sub").copied().unwrap_or(0);
            eprintln!(
                "add -u racy={racy}: directory opens for 40/400 files: {small_subs}/{large_subs}"
            );
            assert!(small_subs > 0);
            assert!(
                large_subs <= small_subs + 12,
                "dir opens scaled with file count instead of unique dirs: small={small_subs} large={large_subs}"
            );
        }
    }
    Ok(())
}

/// REQ-PERF-788: Batched `add -u`, `add -A`, and `add .` match C Git
/// byte-for-byte on index entries and object IDs across SHA-1 and SHA-256
/// for modifications, deletions, mode changes, executables, symlinks, and
/// duplicate blob content.
#[test]
fn batch_add_matches_c_git_across_modes_and_formats() -> Result {
    for format in [ObjectFormat::Sha1, ObjectFormat::Sha256] {
        let temp = tempdir()?;
        let rgit_root = temp.path().join("rgit");
        let cgit_root = temp.path().join("cgit");
        let opts = InitOptions {
            object_format: format,
            ..InitOptions::default()
        };
        init(&rgit_root, &opts)?;
        init(&cgit_root, &opts)?;

        let seed = |root: &Path| -> Result {
            for d in 0..4 {
                fs::create_dir_all(root.join(format!("pkg_{d}/src")))?;
                for f in 0..5 {
                    fs::write(
                        root.join(format!("pkg_{d}/src/f_{f}.txt")),
                        format!("base d={d} f={f}\n"),
                    )?;
                }
            }
            fs::write(root.join("run.sh"), b"#!/bin/sh\necho v1\n")?;
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                fs::set_permissions(root.join("run.sh"), fs::Permissions::from_mode(0o755))?;
                std::os::unix::fs::symlink("pkg_0/src/f_0.txt", root.join("link.txt"))?;
            }
            git(root, &["add", "."])?;
            git(
                root,
                &[
                    "-c",
                    "user.name=Test",
                    "-c",
                    "user.email=test@example.com",
                    "commit",
                    "-q",
                    "-m",
                    "seed",
                ],
            )?;
            Ok(())
        };
        seed(&rgit_root)?;
        seed(&cgit_root)?;

        let mutate = |root: &Path| -> Result {
            // 10 distinct modified files + 2 files modified to identical bytes
            // (exercises batch OID deduplication).
            for d in 0..4 {
                for f in 0..3 {
                    let body = if d == 3 && f >= 1 {
                        "shared duplicate payload\n".to_owned()
                    } else {
                        format!("modified d={d} f={f}\n")
                    };
                    fs::write(root.join(format!("pkg_{d}/src/f_{f}.txt")), body)?;
                }
            }
            // Delete 3 tracked files.
            fs::remove_file(root.join("pkg_0/src/f_4.txt"))?;
            fs::remove_file(root.join("pkg_1/src/f_4.txt"))?;
            fs::remove_file(root.join("pkg_2/src/f_4.txt"))?;
            // Mode-only changes & symlink retarget on Unix.
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                fs::set_permissions(
                    root.join("pkg_0/src/f_3.txt"),
                    fs::Permissions::from_mode(0o755),
                )?;
                fs::set_permissions(root.join("run.sh"), fs::Permissions::from_mode(0o644))?;
                fs::remove_file(root.join("link.txt"))?;
                std::os::unix::fs::symlink("pkg_1/src/f_1.txt", root.join("link.txt"))?;
            }
            // Untracked files (ignored by `add -u`, picked up by `add -A`).
            for i in 0..5 {
                fs::write(
                    root.join(format!("pkg_0/src/new_{i}.txt")),
                    format!("new {i}\n"),
                )?;
            }
            Ok(())
        };
        mutate(&rgit_root)?;
        mutate(&cgit_root)?;

        // 1. `add -u` parity
        Repository::discover(&rgit_root)?.add_with_options(
            &[],
            AddOptions {
                update: true,
                ..AddOptions::default()
            },
        )?;
        git(&cgit_root, &["add", "-u"])?;
        assert_eq!(
            git(&rgit_root, &["ls-files", "--stage"])?.stdout,
            git(&cgit_root, &["ls-files", "--stage"])?.stdout,
            "{format:?}: add -u index mismatch"
        );
        assert_eq!(
            git(&rgit_root, &["status", "--porcelain=v1"])?.stdout,
            git(&cgit_root, &["status", "--porcelain=v1"])?.stdout,
            "{format:?}: add -u status mismatch"
        );
        fsck(&rgit_root)?;

        // 2. `add -A` parity
        Repository::discover(&rgit_root)?.add_with_options(
            &[],
            AddOptions {
                all: true,
                ..AddOptions::default()
            },
        )?;
        git(&cgit_root, &["add", "-A"])?;
        assert_eq!(
            git(&rgit_root, &["ls-files", "--stage"])?.stdout,
            git(&cgit_root, &["ls-files", "--stage"])?.stdout,
            "{format:?}: add -A index mismatch"
        );
        fsck(&rgit_root)?;

        // 3. `add .` parity across 30 fresh files in 6 directories
        for d in 0..6 {
            fs::create_dir_all(rgit_root.join(format!("fresh_{d}")))?;
            fs::create_dir_all(cgit_root.join(format!("fresh_{d}")))?;
            for f in 0..5 {
                let rel = format!("fresh_{d}/item_{f}.txt");
                let body = format!("fresh d={d} f={f}\n");
                fs::write(rgit_root.join(&rel), &body)?;
                fs::write(cgit_root.join(&rel), &body)?;
            }
        }
        Repository::discover(&rgit_root)?.add(&[BStr::new(".")])?;
        git(&cgit_root, &["add", "."])?;
        assert_eq!(
            git(&rgit_root, &["ls-files", "--stage"])?.stdout,
            git(&cgit_root, &["ls-files", "--stage"])?.stdout,
            "{format:?}: add . index mismatch"
        );
        fsck(&rgit_root)?;
    }
    Ok(())
}

/// REQ-PERF-789: Batched loose-object installation preserves ADR-0003
/// objects-before-names ordering, failpoint boundaries, and clean
/// temporary-file removal on injected failures.
#[test]
fn batch_add_preserves_adr0003_failpoints_and_cleanup() -> Result {
    let temp = tempdir()?;
    let root = temp.path().join("repo");
    let paths = build_tracked_repo(&root, 2, 6)?;
    let modified = &paths[..10];
    let mut expected_oids = Vec::new();
    for (i, rel) in modified.iter().enumerate() {
        fs::write(root.join(rel), format!("failpoint-batch-edit-{i}\n"))?;
        let hex = String::from_utf8(git(&root, &["hash-object", rel])?.stdout)?
            .trim()
            .to_owned();
        expected_oids.push(hex);
    }

    if cfg!(all(feature = "failpoints", debug_assertions)) {
        let index_path = root.join(".git/index");
        let index_before = fs::read(&index_path)?;

        // Failing before fanout or publish leaves index unchanged and zero temp files.
        for point in ["object.before-fanout", "object.before-publish"] {
            let (ok, res, _) = spawn_counted("add-u", &root, Some(&format!("{point}:error")))?;
            assert!(ok, "{point}: child exited abnormally");
            assert!(
                res.contains(&format!("injected failure at {point}")),
                "{point}: unexpected result: {res}"
            );
            assert_eq!(
                fs::read(&index_path)?,
                index_before,
                "{point}: index changed"
            );
            assert!(
                !root.join(".git/index.lock").exists(),
                "{point}: index.lock left"
            );
            assert!(
                !has_temp_objects(&root.join(".git"))?,
                "{point}: temp object leaked"
            );
            fsck(&root)?;
        }

        // Failing at `add.objects-written` or `add.index-locked` must leave the
        // old index intact while ALL 10 new blobs are ALREADY durable in ODB.
        for point in ["add.objects-written", "add.index-locked"] {
            let (ok, res, _) = spawn_counted("add-u", &root, Some(&format!("{point}:error")))?;
            assert!(ok, "{point}: child exited abnormally");
            assert!(
                res.contains(&format!("injected failure at {point}")),
                "{point}: unexpected result: {res}"
            );
            assert_eq!(
                fs::read(&index_path)?,
                index_before,
                "{point}: index changed"
            );
            assert!(
                !root.join(".git/index.lock").exists(),
                "{point}: index.lock left"
            );
            assert!(
                !has_temp_objects(&root.join(".git"))?,
                "{point}: temp object leaked"
            );
            for oid in &expected_oids {
                git(&root, &["cat-file", "-e", oid])?;
            }
            fsck(&root)?;
        }
    }

    // Complete the batch `add -u` normally and verify clean state + fsck.
    let outcome = Repository::discover(&root)?.add_with_options(
        &[],
        AddOptions {
            update: true,
            ..AddOptions::default()
        },
    )?;
    assert_eq!(outcome.staged.len(), 10);
    assert!(outcome.removed.is_empty());
    assert!(!has_temp_objects(&root.join(".git"))?);
    assert!(!root.join(".git/index.lock").exists());
    for oid in &expected_oids {
        git(&root, &["cat-file", "-e", oid])?;
    }
    fsck(&root)?;
    Ok(())
}
