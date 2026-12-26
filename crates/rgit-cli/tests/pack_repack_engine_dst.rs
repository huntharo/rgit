//! Layer 2 DST & Failpoint Crash-Recovery Audit (`dst-state-machine-audit`):
//! Exercises every crash boundary introduced by the hierarchical repack engine
//! under real subprocess `--features failpoints` (both `:error` and `:abort`):
//! - `maintenance.plan-spill-created` (anchored `plan.tmp` spill creation)
//! - `maintenance.plan-spill-before-reopen` (anchored `plan.tmp` write flush -> read reopen)
//! - `maintenance.temp-pack-synced` (staged `.rgit-pack-*` synced before publication)
//! - `maintenance.pack-before-index` (`.pack` renamed, before `.idx` publication)
//! - `maintenance.split-pack-staged` (`encode_split` partial failure mid-split)
//!
//! Verifies ADR-0003 invariants: zero leaked temp files/dirs on error, intact repository
//! passing C Git `fsck --strict` and exact OID set after abort, stale lock refusal without
//! clobbering foreign locks, and clean recovery on retry.

#[allow(unused_imports)]
use crate::support;

use std::{
    collections::BTreeSet,
    fs,
    path::{Path, PathBuf},
    process::Command,
};
use support::{Result, git};

fn rgit_cmd(root: &Path) -> Command {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_rgit"));
    cmd.current_dir(root)
        .arg("-C")
        .arg(root)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", root.join("no-global-config"))
        .env("GIT_AUTHOR_NAME", "Test")
        .env("GIT_AUTHOR_EMAIL", "test@example.invalid")
        .env("GIT_COMMITTER_NAME", "Test")
        .env("GIT_COMMITTER_EMAIL", "test@example.invalid")
        .env("GIT_AUTHOR_DATE", "2026-01-01T00:00:00Z")
        .env("GIT_COMMITTER_DATE", "2026-01-01T00:00:00Z");
    cmd
}

fn all_oids(root: &Path) -> Result<BTreeSet<String>> {
    let out = git(
        root,
        &[
            "cat-file",
            "--batch-all-objects",
            "--batch-check=%(objectname)",
        ],
    )?;
    Ok(String::from_utf8(out.stdout)?
        .lines()
        .map(str::to_owned)
        .collect())
}

fn pack_dir_entries(root: &Path) -> Result<Vec<String>> {
    let mut entries = Vec::new();
    let dir = root.join(".git/objects/pack");
    if dir.exists() {
        for entry in fs::read_dir(dir)? {
            entries.push(entry?.file_name().to_string_lossy().into_owned());
        }
    }
    entries.sort_unstable();
    Ok(entries)
}

fn list_lock_files(root: &Path) -> Result<Vec<PathBuf>> {
    let mut locks = Vec::new();
    for dir in [root.join(".git/objects"), root.join(".git/objects/pack")] {
        if dir.exists() {
            for entry in fs::read_dir(dir)? {
                let path = entry?.path();
                if path
                    .file_name()
                    .and_then(|n| n.to_str())
                    .is_some_and(|n| n.ends_with(".lock"))
                {
                    locks.push(path);
                }
            }
        }
    }
    locks.sort_unstable();
    Ok(locks)
}

fn remove_temp_and_locks(root: &Path) -> Result {
    for lock in list_lock_files(root)? {
        let _ = fs::remove_file(lock);
    }
    let pack_dir = root.join(".git/objects/pack");
    if pack_dir.exists() {
        for entry in fs::read_dir(&pack_dir)? {
            let path = entry?.path();
            if path
                .file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| n.starts_with(".rgit-"))
            {
                if path.is_dir() {
                    let _ = fs::remove_dir_all(&path);
                } else {
                    let _ = fs::remove_file(&path);
                }
            }
        }
    }
    Ok(())
}

fn build_spillable_repo(num_random_blobs: usize, blob_kib: usize) -> Result<tempfile::TempDir> {
    let dir = tempfile::tempdir()?;
    let root = dir.path();
    git(root, &["init", "-q", "-b", "main"])?;
    git(root, &["config", "gc.auto", "0"])?;
    git(root, &["config", "maintenance.auto", "false"])?;

    let mut rng = 0x1234_5678_9abc_def0u64;
    let mut next_byte = || -> u8 {
        rng ^= rng << 13;
        rng ^= rng >> 7;
        rng ^= rng << 17;
        (rng & 0xFF) as u8
    };
    for i in 0..num_random_blobs {
        let mut data = vec![0u8; blob_kib * 1024];
        for b in &mut data {
            *b = next_byte();
        }
        fs::write(root.join(format!("chunk_{i:02}.bin")), &data)?;
    }
    let base_text: String = (0..200)
        .map(|l| format!("dst-delta-line-{l:03}-payload\n"))
        .collect();
    fs::write(root.join("doc.txt"), format!("{base_text}v0\n"))?;
    git(root, &["add", "."])?;
    git(root, &["commit", "-qm", "initial"])?;
    for rev in 1..6usize {
        fs::write(root.join("doc.txt"), format!("{base_text}v{rev}\n"))?;
        git(root, &["add", "doc.txt"])?;
        git(root, &["commit", "-qm", &format!("rev {rev}")])?;
    }
    git(root, &["repack", "-adq"])?;
    Ok(dir)
}

fn verify_all_packs_and_fsck(root: &Path) -> Result {
    git(root, &["fsck", "--strict"])?;
    for entry in fs::read_dir(root.join(".git/objects/pack"))? {
        let path = entry?.path();
        if path.extension().is_some_and(|e| e == "idx") {
            git(
                root,
                &["verify-pack", "-v", path.to_str().ok_or("idx path")?],
            )?;
        }
    }
    Ok(())
}

#[test]
fn dst_repack_spill_and_staged_pack_failpoints_error_and_abort() -> Result {
    // 10 * 160 KiB = 1.6 MiB incompressible -> exceeds the 1 MiB spill threshold derived
    // from `repack.plannerMemoryLimit=2m`, genuinely triggering `plan.tmp` spill!
    let points = [
        "maintenance.plan-spill-created",
        "maintenance.plan-spill-before-reopen",
        "maintenance.temp-pack-synced",
        "maintenance.pack-before-index",
    ];
    let args = [
        "-c",
        "repack.plannerMemoryLimit=2m",
        "-c",
        "pack.threads=2",
        "repack",
        "-a",
        "-d",
        "-f",
    ];

    for fp in points {
        for mode in ["error", "abort"] {
            let dir = build_spillable_repo(10, 160)?;
            let root = dir.path();
            let before_oids = all_oids(root)?;
            let before_entries = pack_dir_entries(root)?;

            let spec = if mode == "error" {
                format!("{fp}:error")
            } else {
                fp.to_owned()
            };
            let out = rgit_cmd(root)
                .env("RGIT_FAILPOINT", &spec)
                .args(args)
                .output()?;
            assert!(
                !out.status.success(),
                "{fp}:{mode}: expected injected failure/abort, got success"
            );

            // Repository MUST remain strictly valid with exact OID set after any crash cut!
            git(root, &["fsck", "--strict"])?;
            assert_eq!(all_oids(root)?, before_oids, "{fp}:{mode}: OID set drifted");

            if mode == "error" {
                // Graceful error path MUST leave zero leaked temp dirs, zero `plan.tmp`, zero locks!
                assert!(
                    list_lock_files(root)?.is_empty(),
                    "{fp}:error leaked lock files: {:?}",
                    list_lock_files(root)?
                );
                let after_entries = pack_dir_entries(root)?;
                for name in &after_entries {
                    assert!(
                        !name.starts_with(".rgit-") && name != "plan.tmp",
                        "{fp}:error leaked temp entry: {name}"
                    );
                }
                if fp != "maintenance.pack-before-index" {
                    assert_eq!(
                        after_entries, before_entries,
                        "{fp}:error mutated pack directory before publication"
                    );
                }
            } else {
                // Hard abort: pre-publish cuts hold only the kernel-released
                // `.guard-rgit-maintenance` flock (auto-released on crash) plus
                // private `.rgit-*` staging dirs; publish-phase cuts hold `.lock`
                // files that MUST block a retry without ever being deleted!
                let locks = list_lock_files(root)?;
                if fp == "maintenance.pack-before-index" {
                    assert!(
                        !locks.is_empty(),
                        "{fp}:abort expected .idx.lock / multi-pack-index.lock on disk"
                    );
                    let blocked = rgit_cmd(root).args(args).output()?;
                    assert!(
                        !blocked.status.success(),
                        "{fp}:abort: writer must refuse behind stale .lock"
                    );
                    for lock in &locks {
                        assert!(
                            lock.exists(),
                            "{fp}:abort: writer deleted foreign stale lock {}",
                            lock.display()
                        );
                    }
                } else {
                    let has_temp = pack_dir_entries(root)?
                        .iter()
                        .any(|n| n.starts_with(".rgit-"));
                    assert!(
                        has_temp,
                        "{fp}:abort expected aborted staging dir in objects/pack"
                    );
                }
                remove_temp_and_locks(root)?;
            }

            // Clean retry MUST succeed and leave zero temp artifacts.
            let retry = rgit_cmd(root).args(args).output()?;
            assert!(
                retry.status.success(),
                "{fp}:{mode} retry failed: {}",
                String::from_utf8_lossy(&retry.stderr)
            );
            verify_all_packs_and_fsck(root)?;
            assert_eq!(all_oids(root)?, before_oids);
            for name in pack_dir_entries(root)? {
                assert!(
                    !name.starts_with(".rgit-") && name != "plan.tmp",
                    "{fp}:{mode} retry leaked temp entry: {name}"
                );
            }
        }
    }
    Ok(())
}

#[test]
fn dst_repack_split_partial_failure_leaves_zero_leaks_and_intact_repo() -> Result {
    // 16 * 160 KiB = 2.56 MiB incompressible -> produces >= 2 split packs under `--max-pack-size=1m`
    // AND spills `plan.tmp` under `repack.plannerMemoryLimit=2m`!
    let points = [
        "maintenance.plan-spill-created",
        "maintenance.split-pack-staged",
        "maintenance.pack-before-index",
    ];
    let args = [
        "-c",
        "repack.plannerMemoryLimit=2m",
        "-c",
        "pack.threads=2",
        "repack",
        "-a",
        "-d",
        "-f",
        "--max-pack-size=1m",
    ];

    for fp in points {
        for mode in ["error", "abort"] {
            let dir = build_spillable_repo(16, 160)?;
            let root = dir.path();
            let before_oids = all_oids(root)?;
            let before_entries = pack_dir_entries(root)?;

            let spec = if mode == "error" {
                format!("{fp}:error")
            } else {
                fp.to_owned()
            };
            let out = rgit_cmd(root)
                .env("RGIT_FAILPOINT", &spec)
                .args(args)
                .output()?;
            assert!(
                !out.status.success(),
                "split {fp}:{mode}: expected injected failure/abort"
            );

            git(root, &["fsck", "--strict"])?;
            assert_eq!(
                all_oids(root)?,
                before_oids,
                "split {fp}:{mode}: OID set drifted"
            );

            if mode == "error" {
                assert!(
                    list_lock_files(root)?.is_empty(),
                    "split {fp}:error leaked locks: {:?}",
                    list_lock_files(root)?
                );
                let after_entries = pack_dir_entries(root)?;
                for name in &after_entries {
                    assert!(
                        !name.starts_with(".rgit-") && name != "plan.tmp",
                        "split {fp}:error leaked temp entry: {name}"
                    );
                }
                if fp != "maintenance.pack-before-index" {
                    assert_eq!(
                        after_entries, before_entries,
                        "split {fp}:error mutated pack directory before publication"
                    );
                }
            } else {
                let locks = list_lock_files(root)?;
                if fp == "maintenance.pack-before-index" {
                    assert!(!locks.is_empty(), "split {fp}:abort expected stale .lock");
                    let blocked = rgit_cmd(root).args(args).output()?;
                    assert!(
                        !blocked.status.success(),
                        "split {fp}:abort must refuse behind stale lock"
                    );
                    for lock in &locks {
                        assert!(
                            lock.exists(),
                            "split {fp}:abort deleted foreign lock {}",
                            lock.display()
                        );
                    }
                } else {
                    let has_temp = pack_dir_entries(root)?
                        .iter()
                        .any(|n| n.starts_with(".rgit-"));
                    assert!(
                        has_temp,
                        "split {fp}:abort expected aborted staging dir in objects/pack"
                    );
                }
                remove_temp_and_locks(root)?;
            }

            let retry = rgit_cmd(root).args(args).output()?;
            assert!(
                retry.status.success(),
                "split {fp}:{mode} retry failed: {}",
                String::from_utf8_lossy(&retry.stderr)
            );
            verify_all_packs_and_fsck(root)?;
            assert_eq!(all_oids(root)?, before_oids);
            let idx_count = pack_dir_entries(root)?
                .iter()
                .filter(|n| n.ends_with(".idx"))
                .count();
            assert!(
                idx_count >= 2,
                "split {fp}:{mode} retry expected >=2 split packs, got {idx_count}"
            );
            for name in pack_dir_entries(root)? {
                assert!(
                    !name.starts_with(".rgit-") && name != "plan.tmp",
                    "split {fp}:{mode} retry leaked temp entry: {name}"
                );
            }
        }
    }
    Ok(())
}
