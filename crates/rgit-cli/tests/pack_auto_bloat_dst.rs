//! Layer 3 DST & Failpoint Crash-Recovery Audit (`dst-state-machine-audit`):
//! Exercises default auto-promoted `rgit -c gc.worktreePruneExpire=never gc --no-detach`
//! (NO `-f`, NO `--aggressive`!) under real subprocess `--features failpoints` in both
//! `:error` and `:abort` modes across every crash cut:
//! - `maintenance.gc-before-repack`
//! - `maintenance.plan-spill-created`
//! - `maintenance.plan-spill-before-reopen`
//! - `maintenance.temp-pack-synced`
//! - `maintenance.pack-before-index`
//! - `maintenance.before-midx`
//! - `maintenance.before-retire`
//! - `maintenance.gc-after-repack`
//!
//! Verifies ADR-0003 invariants: zero leaked temp files/dirs on error, foreign `.lock`
//! preservation and refusal on abort, intact repository passing C Git `fsck --strict`
//! and exact OID set after every cut, clean retry completing auto-promotion, and strict
//! Run #2 idempotency after recovery.

#[allow(unused_imports)]
use crate::support;

use std::{
    collections::BTreeSet,
    fs,
    io::Write,
    path::{Path, PathBuf},
    process::{Command, Stdio},
};
use support::{Result, git, git_command};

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

fn pack_dir_snapshot(root: &Path) -> Result<Vec<(String, Vec<u8>)>> {
    let mut entries = Vec::new();
    let dir = root.join(".git/objects/pack");
    if dir.exists() {
        for entry in fs::read_dir(dir)? {
            let entry = entry?;
            let name = entry.file_name().to_string_lossy().into_owned();
            entries.push((name, fs::read(entry.path())?));
        }
    }
    entries.sort_unstable_by(|a, b| a.0.cmp(&b.0));
    Ok(entries)
}

fn total_pack_bytes(root: &Path) -> Result<u64> {
    let mut sum = 0u64;
    for entry in fs::read_dir(root.join(".git/objects/pack"))? {
        let path = entry?.path();
        if path.extension().is_some_and(|e| e == "pack") {
            sum += fs::metadata(path)?.len();
        }
    }
    Ok(sum)
}

fn list_lock_files(root: &Path) -> Result<Vec<PathBuf>> {
    let mut locks = Vec::new();
    for dir in [
        root.join(".git/objects"),
        root.join(".git/objects/pack"),
        root.join(".git/objects/info"),
        root.join(".git"),
    ] {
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
    for dir in [
        root.join(".git/objects/pack"),
        root.join(".git/objects/info"),
    ] {
        if dir.exists() {
            for entry in fs::read_dir(&dir)? {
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
    }
    Ok(())
}

/// Build a bloated single-pack repository whose auto-promoted hierarchical repack exceeds
/// `repack.plannerMemoryLimit=2m` spill threshold (`1 MiB`), ensuring BOTH auto-bloat
/// promotion AND anchored `plan.tmp` spill execute under default `gc --no-detach`!
fn build_bloated_spillable_repo() -> Result<tempfile::TempDir> {
    let dir = tempfile::tempdir()?;
    let root = dir.path();
    git(root, &["init", "-q", "-b", "main"])?;
    git(root, &["config", "gc.auto", "0"])?;
    git(root, &["config", "maintenance.auto", "false"])?;

    let mut st = 0x55aa_1234_9876_fedcu64;
    let mut next_u64 = || -> u64 {
        st = st.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = st;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^ (z >> 31)
    };
    let mut base = String::with_capacity(4200 * 90);
    for i in 0..4200usize {
        base.push_str(&format!(
            "{{\"id\":{i:05},\"tag\":\"dst_auto_bloat_{}\",\"hash\":\"{:016x}\",\"ok\":true}}\n",
            i % 48,
            next_u64()
        ));
    }
    let mut stream = String::new();
    for r in 0..12usize {
        let body = format!("{base}{{\"rev\":{r}}}\n");
        stream.push_str(&format!(
            "commit refs/heads/main\ncommitter Dev <d@example.org> {} +0000\ndata 5\nr{r:04}\nM 100644 inline traces/agent.tm.jsonl\ndata {}\n{body}\n",
            1_700_000_000 + r * 60,
            body.len()
        ));
    }
    // Add 8 * 160 KiB incompressible blobs (~1.28 MiB) so auto-promoted planning spills `plan.tmp`
    // under `repack.plannerMemoryLimit=2m` while remaining well above the 10% bloat threshold!
    let mut child = git_command(root)
        .args(["fast-import", "--quiet"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    if let Some(mut stdin) = child.stdin.take() {
        stdin.write_all(stream.as_bytes())?;
    }
    assert!(child.wait_with_output()?.status.success());

    for i in 0..8usize {
        let mut buf = vec![0u8; 160 * 1024];
        for chunk in buf.as_chunks_mut::<8>().0 {
            chunk.copy_from_slice(&next_u64().to_le_bytes());
        }
        fs::write(root.join(format!("bin_{i:02}.dat")), &buf)?;
    }
    git(root, &["add", "."])?;
    git(root, &["commit", "-qm", "add spillable binaries"])?;
    git(root, &["repack", "-a", "-d", "-q", "--window=0"])?;
    Ok(dir)
}

#[test]
fn dst_auto_promoted_gc_failpoints_recovery_and_run2_idempotency() -> Result {
    let points = [
        "maintenance.gc-before-repack",
        "maintenance.plan-spill-created",
        "maintenance.plan-spill-before-reopen",
        "maintenance.temp-pack-synced",
        "maintenance.pack-before-index",
        "maintenance.before-midx",
        "maintenance.before-retire",
        "maintenance.gc-after-repack",
    ];
    // Exact PwrGit default `gc --no-detach` (NO `-f`, NO `--aggressive`!) with tight
    // spill limit and small bloat floor so auto-bloat promotion triggers every time.
    let args = [
        "-c",
        "rgit.repackAutoBloatMinBytes=64k",
        "-c",
        "repack.plannerMemoryLimit=2m",
        "-c",
        "pack.threads=2",
        "-c",
        "gc.worktreePruneExpire=never",
        "gc",
        "--no-detach",
    ];

    for fp in points {
        for mode in ["error", "abort"] {
            let dir = build_bloated_spillable_repo()?;
            let root = dir.path();
            let orig_oids = all_oids(root)?;
            let orig_bytes = total_pack_bytes(root)?;
            let orig_entries = pack_dir_entries(root)?;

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

            // Repository MUST remain strictly valid with exact OIDs after any crash cut!
            git(root, &["fsck", "--strict"])?;
            assert_eq!(all_oids(root)?, orig_oids, "{fp}:{mode}: OID set drifted");

            if mode == "error" {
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
                if matches!(
                    fp,
                    "maintenance.gc-before-repack"
                        | "maintenance.plan-spill-created"
                        | "maintenance.plan-spill-before-reopen"
                        | "maintenance.temp-pack-synced"
                ) {
                    assert_eq!(
                        after_entries, orig_entries,
                        "{fp}:error mutated pack directory before publication"
                    );
                    assert!(
                        !root.join(".git/objects/info/rgit-repack-planned").exists(),
                        "{fp}:error wrote planned stamp before pack publication"
                    );
                }
            } else {
                let locks = list_lock_files(root)?;
                if matches!(
                    fp,
                    "maintenance.pack-before-index"
                        | "maintenance.before-midx"
                        | "maintenance.before-retire"
                ) {
                    assert!(!locks.is_empty(), "{fp}:abort expected stale .lock on disk");
                    let blocked = rgit_cmd(root).args(args).output()?;
                    assert!(
                        !blocked.status.success(),
                        "{fp}:abort must refuse behind stale foreign .lock"
                    );
                    for lock in &locks {
                        assert!(
                            lock.exists(),
                            "{fp}:abort deleted foreign stale lock {}",
                            lock.display()
                        );
                    }
                }
                remove_temp_and_locks(root)?;
            }

            // Clean retry MUST succeed, finish shrinking the bloated pack, and leave zero leaks!
            let retry = rgit_cmd(root).args(args).output()?;
            assert!(
                retry.status.success(),
                "{fp}:{mode} retry failed: {}",
                String::from_utf8_lossy(&retry.stderr)
            );
            git(root, &["fsck", "--strict"])?;
            git(root, &["multi-pack-index", "verify"])?;
            git(root, &["rev-list", "--test-bitmap", "HEAD"])?;
            assert_eq!(all_oids(root)?, orig_oids);
            let shrunk = total_pack_bytes(root)?;
            assert!(
                shrunk + 400 * 1024 < orig_bytes,
                "{fp}:{mode}: retry did not shrink bloated pack ({orig_bytes} -> {shrunk})"
            );
            for name in pack_dir_entries(root)? {
                assert!(
                    !name.starts_with(".rgit-") && name != "plan.tmp",
                    "{fp}:{mode} retry leaked temp entry: {name}"
                );
            }

            // Run #2 after recovery MUST be strictly idempotent (pack dir unchanged!).
            let snap_after_retry = pack_dir_snapshot(root)?;
            let run2 = rgit_cmd(root).args(args).output()?;
            assert!(
                run2.status.success(),
                "{fp}:{mode} Run #2 failed: {}",
                String::from_utf8_lossy(&run2.stderr)
            );
            assert_eq!(
                pack_dir_snapshot(root)?,
                snap_after_retry,
                "{fp}:{mode}: Run #2 mutated packs after recovery"
            );
            git(root, &["fsck", "--strict"])?;
        }
    }
    Ok(())
}
