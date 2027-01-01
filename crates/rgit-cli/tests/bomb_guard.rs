//! End-to-end, MBT, scaling, and failpoint DST tests for the default-on 3-layer
//! tree-expansion and write-size bomb guard.
//!
//! All synthetic DAG and write-size fixtures are constructed strictly in-memory /
//! inside per-test tempdirs — zero bomb packs are ever checked into the repo.

use crate::support::{Result, in_process};
use std::fs;
use std::path::Path;
use std::process::{Command, Output};

fn rgit_cmd(dir: &Path) -> Command {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_rgit"));
    cmd.env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", dir.join("no-global-config"))
        .env_remove("GIT_CONFIG_COUNT")
        .env_remove("GIT_CONFIG_PARAMETERS");
    cmd
}

fn run_in_proc(dir: &Path, global_before: &[&str], args: &[&str], stdin: &[u8]) -> Result<Output> {
    let mut cmd = rgit_cmd(dir);
    cmd.args(global_before).arg("-C").arg(dir).args(args);
    in_process(&cmd, stdin)
}

fn run_no_repo(dir: &Path, args: &[&str]) -> Result<Output> {
    let mut cmd = rgit_cmd(dir);
    cmd.args(args);
    in_process(&cmd, &[])
}

fn run_ok(dir: &Path, args: &[&str]) -> Result<String> {
    let out = run_in_proc(dir, &[], args, &[])?;
    assert!(
        out.status.success(),
        "rgit {args:?} failed ({:?}):\nstdout: {}\nstderr: {}",
        out.status.code(),
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr),
    );
    Ok(String::from_utf8(out.stdout)?.trim().to_owned())
}

fn run_raw(dir: &Path, global_before: &[&str], args: &[&str]) -> Result<(i32, String, String)> {
    let out = run_in_proc(dir, global_before, args, &[])?;
    Ok((
        out.status.code().unwrap_or(-1),
        String::from_utf8_lossy(&out.stdout).into_owned(),
        String::from_utf8_lossy(&out.stderr).into_owned(),
    ))
}

fn mktree_entries(dir: &Path, entries: &[String]) -> Result<String> {
    let input = format!("{}\n", entries.join("\n"));
    let output = run_in_proc(dir, &[], &["mktree"], input.as_bytes())?;
    assert!(
        output.status.success(),
        "mktree failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    Ok(String::from_utf8(output.stdout)?.trim().to_owned())
}

fn hash_blob(dir: &Path, content: &[u8]) -> Result<String> {
    let output = run_in_proc(dir, &[], &["hash-object", "-w", "--stdin"], content)?;
    assert!(
        output.status.success(),
        "hash-object failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    Ok(String::from_utf8(output.stdout)?.trim().to_owned())
}

/// Create a synthetic DAG bomb repo (no checkout, empty index) with `fanout^depth`
/// logical leaves using only `depth + 1` unique tree objects.
fn build_dag_bomb_repo(
    object_format: &str,
    ref_format: &str,
    fanout: usize,
    depth: usize,
) -> Result<(tempfile::TempDir, String)> {
    let temp = tempfile::tempdir()?;
    let root = temp.path();
    let out = run_no_repo(
        root,
        &[
            "init",
            "-b",
            "main",
            "--object-format",
            object_format,
            "--ref-format",
            ref_format,
            root.to_str().ok_or("utf8")?,
        ],
    )?;
    assert!(
        out.status.success(),
        "init failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    run_ok(root, &["config", "user.name", "Bomb Test"])?;
    run_ok(root, &["config", "user.email", "bomb@example.test"])?;

    let blob = hash_blob(root, b"payload\n")?;
    let leaf_rows: Vec<String> = (0..fanout)
        .map(|i| format!("100644 blob {blob}\tf{i:02}"))
        .collect();
    let mut tree = mktree_entries(root, &leaf_rows)?;

    for _ in 0..depth {
        let rows: Vec<String> = (0..fanout)
            .map(|i| format!("040000 tree {tree}\td{i:02}"))
            .collect();
        tree = mktree_entries(root, &rows)?;
    }

    let commit = run_ok(root, &["commit-tree", &tree, "-m", "synthetic dag bomb"])?;
    run_ok(root, &["update-ref", "refs/heads/main", &commit])?;
    Ok((temp, commit))
}

/// Create a synthetic write-size bomb repo (no checkout) whose root tree points
/// `copies` files to one `blob_bytes`-sized blob (`copies * blob_bytes` projected).
fn build_write_bomb_repo(copies: usize, blob_bytes: usize) -> Result<(tempfile::TempDir, String)> {
    let temp = tempfile::tempdir()?;
    let root = temp.path();
    let out = run_no_repo(root, &["init", "-b", "main", root.to_str().ok_or("utf8")?])?;
    assert!(out.status.success());
    run_ok(root, &["config", "user.name", "Bomb Test"])?;
    run_ok(root, &["config", "user.email", "bomb@example.test"])?;

    let payload = vec![b'Z'; blob_bytes];
    let blob = hash_blob(root, &payload)?;
    let rows: Vec<String> = (0..copies)
        .map(|i| format!("100644 blob {blob}\tbig_{i:04}.bin"))
        .collect();
    let tree = mktree_entries(root, &rows)?;
    let commit = run_ok(root, &["commit-tree", &tree, "-m", "synthetic write bomb"])?;
    run_ok(root, &["update-ref", "refs/heads/main", &commit])?;
    Ok((temp, commit))
}

#[test]
fn dag_bomb_refused_across_commands_while_cheap_reads_succeed_sha1_and_sha256() -> Result {
    // 10^10 logical leaves from 10 unique trees (same shape as Katee/git-bomb).
    for (hash, ref_fmt) in [("sha1", "files"), ("sha256", "reftable")] {
        let (temp, commit) = build_dag_bomb_repo(hash, ref_fmt, 10, 9)?;
        let root = temp.path();

        // Cheap commit/object reads MUST succeed cleanly.
        assert_eq!(run_ok(root, &["rev-list", "HEAD"])?, commit);
        assert!(run_ok(root, &["log", "--oneline", "-n", "1"])?.contains("synthetic dag bomb"));
        assert!(run_ok(root, &["cat-file", "-p", "HEAD"])?.contains("synthetic dag bomb"));

        // Non-recursive ls-tree of root MUST succeed (only 10 direct entries).
        let top = run_ok(root, &["ls-tree", "HEAD"])?;
        assert_eq!(top.lines().count(), 10);

        // Clone with --no-checkout MUST succeed (no tree expansion).
        let clone_parent = tempfile::tempdir()?;
        let no_checkout_dest = clone_parent.path().join("no-checkout");
        let clone_out = run_no_repo(
            clone_parent.path(),
            &[
                "clone",
                "--no-checkout",
                root.to_str().ok_or("utf8")?,
                no_checkout_dest.to_str().ok_or("utf8")?,
            ],
        )?;
        assert!(
            clone_out.status.success(),
            "clone --no-checkout failed ({hash}/{ref_fmt}): {}",
            String::from_utf8_lossy(&clone_out.stderr)
        );

        // Clone WITH checkout MUST refuse cleanly with typed BombGuard error.
        let checkout_dest = clone_parent.path().join("with-checkout");
        let clone_bomb = run_no_repo(
            clone_parent.path(),
            &[
                "clone",
                root.to_str().ok_or("utf8")?,
                checkout_dest.to_str().ok_or("utf8")?,
            ],
        )?;
        assert_eq!(clone_bomb.status.code(), Some(128));
        let clone_err = String::from_utf8_lossy(&clone_bomb.stderr);
        assert!(
            clone_err.contains("bomb guard refused")
                && clone_err.contains("--bomb-guard-max-entries")
                && clone_err.contains("--unsafe-disable-bomb-guard"),
            "unexpected clone error ({hash}/{ref_fmt}): {clone_err}"
        );
        assert!(
            !checkout_dest.exists(),
            "refused clone must not publish destination directory"
        );

        // Create a second commit with a distinct empty root so merge-tree cannot
        // O(1) short-circuit identical tips and must traverse the bomb tree.
        let empty_blob = hash_blob(root, b"other\n")?;
        let other_tree = mktree_entries(root, &[format!("100644 blob {empty_blob}\tother.txt")])?;
        let other_commit = run_ok(root, &["commit-tree", &other_tree, "-m", "other side"])?;

        // Recursive tree materialization commands MUST all refuse with exit 128 + typed BombGuard.
        for cmd in [
            &["ls-tree", "-r", "HEAD"][..],
            &["status"][..],
            &["checkout", "HEAD"][..],
            &["reset", "--hard", "HEAD"][..],
            &["read-tree", "HEAD"][..],
            &["archive", "HEAD"][..],
            &["diff", "HEAD"][..],
            &["grep", "payload", "HEAD"][..],
            &[
                "merge-tree",
                "--write-tree",
                "--allow-unrelated-histories",
                "HEAD",
                other_commit.as_str(),
            ][..],
        ] {
            let (code, _stdout, stderr) = run_raw(root, &[], cmd)?;
            assert_eq!(
                code, 128,
                "{hash}/{ref_fmt} {cmd:?} must exit 128, got {code}; stderr={stderr}"
            );
            assert!(
                stderr.contains("bomb guard refused")
                    && stderr.contains("rgit.bombGuardMaxEntries")
                    && stderr.contains("--unsafe-disable-bomb-guard"),
                "{hash}/{ref_fmt} {cmd:?} missing bomb guard diagnostic: {stderr}"
            );
        }

        // Worktree must still have zero materialized bomb files.
        let entries: Vec<_> = fs::read_dir(root)?
            .filter_map(std::result::Result::ok)
            .filter(|e| e.file_name() != ".git")
            .collect();
        assert!(
            entries.is_empty(),
            "refused bomb commands must not materialize any worktree files: {entries:?}"
        );
    }
    Ok(())
}

#[test]
fn write_size_bomb_refused_before_first_file_create_and_override_works() -> Result {
    // 20 files * 64 KiB = 1.28 MiB projected write (small & instant in-process).
    let (temp, _commit) = build_write_bomb_repo(20, 64 * 1024)?;
    let root = temp.path();

    // Lower write-byte cap to 256 KiB -> checkout, reset --hard, archive -o must refuse.
    let (code, _, stderr) = run_raw(
        root,
        &["--bomb-guard-max-write-bytes=256k"],
        &["checkout", "HEAD"],
    )?;
    assert_eq!(code, 128, "expected refusal, got {code}: {stderr}");
    assert!(
        stderr.contains("bomb guard refused")
            && stderr.contains("projected write size")
            && stderr.contains("--bomb-guard-max-write-bytes")
            && stderr.contains("rgit.bombGuardMaxWriteBytes"),
        "missing write-byte bomb diagnostic: {stderr}"
    );
    assert!(
        !root.join("big_0000.bin").exists(),
        "no file may be created when write-byte preflight refuses"
    );

    // Archive to file must also refuse before creating output file.
    let archive_path = root.join("out.tar");
    let (code, _, stderr) = run_raw(
        root,
        &["-c", "rgit.bombGuardMaxWriteBytes=256k"],
        &[
            "archive",
            "-o",
            archive_path.to_str().ok_or("utf8")?,
            "HEAD",
        ],
    )?;
    assert_eq!(code, 128, "archive must refuse: {stderr}");
    assert!(stderr.contains("bomb guard refused"), "{stderr}");
    assert!(
        !archive_path.exists(),
        "refused archive must not create output file"
    );

    // Raising the numeric cap allows checkout to succeed cleanly!
    let (code, _, stderr) = run_raw(
        root,
        &["--bomb-guard-max-write-bytes=4M"],
        &["checkout", "HEAD"],
    )?;
    assert_eq!(code, 0, "raised cap must allow checkout: {stderr}");
    assert!(root.join("big_0000.bin").is_file());
    assert!(root.join("big_0019.bin").is_file());

    // checkout-index -a -f with tight cap refuses cleanly too.
    let (code, _, stderr) = run_raw(
        root,
        &["-c", "rgit.bombGuardMaxWriteBytes=256k"],
        &["checkout-index", "-a", "-f"],
    )?;
    assert_eq!(code, 128, "checkout-index must refuse: {stderr}");
    assert!(stderr.contains("bomb guard refused"), "{stderr}");

    // Explicit unsafe bypass disables Layer 1 & Layer 2 checks.
    let (code, _, stderr) = run_raw(
        root,
        &[
            "-c",
            "rgit.bombGuardMaxWriteBytes=1k",
            "--unsafe-disable-bomb-guard",
        ],
        &["checkout-index", "-a", "-f"],
    )?;
    assert_eq!(code, 0, "unsafe bypass must allow checkout-index: {stderr}");
    Ok(())
}

#[test]
fn mbt_small_dag_entry_boundary_matches_exact_oracle() -> Result {
    // 4-way fanout, depth 3:
    //   leaf tree: 4 blobs = 4 entries
    //   level 1: 4 subtrees * (1 + 4) = 20 entries
    //   level 2: 4 subtrees * (1 + 20) = 84 entries
    //   root (level 3): 4 subtrees * (1 + 84) = 340 entries (256 leaves + 84 dirs)
    let (temp, _commit) = build_dag_bomb_repo("sha1", "files", 4, 3)?;
    let root = temp.path();

    // Exact oracle count: 4^4 = 256 leaves, 4 + 16 + 64 = 84 subtrees, total = 340.
    let (code, stdout, stderr) = run_raw(
        root,
        &["--bomb-guard-max-entries=1000"],
        &["ls-tree", "-r", "HEAD"],
    )?;
    assert_eq!(code, 0, "cap 1000 must allow 340-entry DAG: {stderr}");
    assert_eq!(stdout.lines().count(), 256);

    // Cap below 340 (e.g. 200) MUST refuse!
    let (code, _, stderr) = run_raw(
        root,
        &["--bomb-guard-max-entries=200"],
        &["ls-tree", "-r", "HEAD"],
    )?;
    assert_eq!(code, 128, "cap 200 must refuse 340-entry DAG: {stderr}");
    assert!(stderr.contains("bomb guard refused"), "{stderr}");

    // Explicit unsafe bypass allows listing even with cap=10!
    let (code, stdout, stderr) = run_raw(
        root,
        &[
            "-c",
            "rgit.bombGuardMaxEntries=10",
            "--unsafe-disable-bomb-guard",
        ],
        &["ls-tree", "-r", "HEAD"],
    )?;
    assert_eq!(code, 0, "unsafe bypass must succeed: {stderr}");
    assert_eq!(stdout.lines().count(), 256);
    Ok(())
}

#[test]
fn dst_failpoint_never_reached_before_bomb_guard_refusal() -> Result {
    // Prove bomb guard refuses BEFORE any worktree mutation, index lock, or
    // write failpoint fires across checkout, reset, read-tree, archive,
    // checkout-index, and clone.
    let (temp, _commit) = build_write_bomb_repo(10, 32 * 1024)?;
    let root = temp.path();

    for (failpoint, args) in [
        ("checkout.before-leaf:error", vec!["checkout", "HEAD"]),
        (
            "reset.before-worktree:error",
            vec!["reset", "--hard", "HEAD"],
        ),
        (
            "read-tree.before-worktree:error",
            vec!["read-tree", "-u", "--reset", "HEAD"],
        ),
    ] {
        let output = rgit_cmd(root)
            .env("RGIT_FAILPOINT", failpoint)
            .args([
                "--bomb-guard-max-write-bytes=64k",
                "-C",
                root.to_str().ok_or("utf8")?,
            ])
            .args(&args)
            .output()?;
        assert_eq!(output.status.code(), Some(128));
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            stderr.contains("bomb guard refused") && !stderr.contains("injected failure"),
            "{args:?} must refuse before {failpoint}: {stderr}"
        );
        assert!(
            !root.join(".git/index.lock").exists(),
            "no index.lock may remain after bomb guard refusal on {args:?}"
        );
        assert!(
            !root.join("big_0000.bin").exists(),
            "no worktree file may be created after refusal on {args:?}"
        );
    }

    // Archive failpoint must never fire when write-byte preflight refuses.
    let archive_path = root.join("dst_out.tar");
    let output = rgit_cmd(root)
        .env("RGIT_FAILPOINT", "archive.before-check:error")
        .args([
            "--bomb-guard-max-write-bytes=64k",
            "-C",
            root.to_str().ok_or("utf8")?,
            "archive",
            "-o",
            archive_path.to_str().ok_or("utf8")?,
            "HEAD",
        ])
        .output()?;
    assert_eq!(output.status.code(), Some(128));
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("bomb guard refused") && !stderr.contains("injected failure"),
        "archive must refuse before archive.before-check: {stderr}"
    );
    assert!(!archive_path.exists());

    // Clone failpoint must never fire when DAG/write-byte preflight refuses.
    let clone_parent = tempfile::tempdir()?;
    let clone_dest = clone_parent.path().join("clone-dst");
    let output = rgit_cmd(clone_parent.path())
        .env("RGIT_FAILPOINT", "transport.clone-before-publish:error")
        .args([
            "--bomb-guard-max-write-bytes=64k",
            "clone",
            root.to_str().ok_or("utf8")?,
            clone_dest.to_str().ok_or("utf8")?,
        ])
        .output()?;
    assert_eq!(output.status.code(), Some(128));
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("bomb guard refused") && !stderr.contains("injected failure"),
        "clone must refuse before transport.clone-before-publish: {stderr}"
    );
    assert!(!clone_dest.exists());

    // Verify repository stays 100% clean under black-box C Git fsck --strict.
    let fsck = crate::support::git(root, &["fsck", "--strict"])?;
    assert!(fsck.status.success());
    Ok(())
}

/// Deterministic SplitMix64 PRNG for seeded MBT without extra dependencies.
struct SplitMix64(u64);
impl SplitMix64 {
    fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^ (z >> 31)
    }
    fn range(&mut self, lo: usize, hi: usize) -> usize {
        lo + (self.next() as usize % (hi - lo + 1))
    }
}

#[test]
fn mbt_seeded_random_dags_and_write_sizes_match_exact_oracle() -> Result {
    // 24 deterministic seeds exercising random DAG depths, fanouts, and shared
    // subtrees; compares exact oracle counts against rgit accept/refuse and
    // black-box C Git ls-tree parity on every accepted tree.
    let runs: usize = std::env::var("RGIT_MBT_RUNS")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(24);
    let mut rng = SplitMix64(0xB0AB_60A4_D15E_ED01);
    for seed in 0..runs {
        let levels = rng.range(1, 3);
        let leaf_width = rng.range(1, 4);
        let temp = tempfile::tempdir()?;
        let root = temp.path();
        let out = run_no_repo(root, &["init", "-b", "main", root.to_str().ok_or("utf8")?])?;
        assert!(out.status.success());
        run_ok(root, &["config", "user.name", "MBT"])?;
        run_ok(root, &["config", "user.email", "mbt@example.test"])?;

        let blob_size = rng.range(16, 256);
        let blob = hash_blob(root, &vec![b'a' + (seed % 26) as u8; blob_size])?;

        // Build bottom-up pool of subtrees with exact oracle (logical_entries, leaf_count).
        let mut pool: Vec<(String, u64, u64)> = Vec::new();
        for variant in 0..2 {
            let rows: Vec<String> = (0..leaf_width)
                .map(|i| format!("100644 blob {blob}\tf{variant}_{i}"))
                .collect();
            let tree = mktree_entries(root, &rows)?;
            pool.push((tree, leaf_width as u64, leaf_width as u64));
        }

        let mut root_tree = pool[0].clone();
        for lvl in 0..levels {
            let mut next_pool = Vec::new();
            for variant in 0..2 {
                let fanout = rng.range(1, 3);
                let mut rows = Vec::new();
                let mut entries_total = 0u64;
                let mut leaves_total = 0u64;
                for i in 0..fanout {
                    let pick = rng.range(0, pool.len() - 1);
                    let (ref child_id, child_entries, child_leaves) = pool[pick];
                    rows.push(format!("040000 tree {child_id}\td{lvl}_{variant}_{i}"));
                    entries_total += 1 + child_entries;
                    leaves_total += child_leaves;
                }
                let tree = mktree_entries(root, &rows)?;
                next_pool.push((tree, entries_total, leaves_total));
            }
            root_tree = next_pool[0].clone();
            pool = next_pool;
        }

        let (tree_id, exact_entries, exact_leaves) = root_tree;
        let commit = run_ok(root, &["commit-tree", &tree_id, "-m", "mbt"])?;
        run_ok(root, &["update-ref", "refs/heads/main", &commit])?;

        // 1. Cap >= exact_entries MUST succeed and match black-box C Git byte-for-byte!
        let allow_cap = format!("--bomb-guard-max-entries={exact_entries}");
        let (code, stdout, stderr) = run_raw(root, &[&allow_cap], &["ls-tree", "-r", "HEAD"])?;
        assert_eq!(
            code, 0,
            "seed {seed}: cap={exact_entries} must allow exact={exact_entries}: {stderr}"
        );
        assert_eq!(stdout.lines().count() as u64, exact_leaves);
        let git_out = crate::support::git(root, &["ls-tree", "-r", "HEAD"])?;
        assert_eq!(
            stdout.as_bytes(),
            git_out.stdout.as_slice(),
            "seed {seed}: rgit ls-tree -r must match C Git byte-for-byte"
        );

        // 2. Cap < exact_entries (when exact_entries > 1) MUST refuse with typed BombGuard!
        if exact_entries > 1 {
            let tight = exact_entries - 1;
            let deny_cap = format!("--bomb-guard-max-entries={tight}");
            let (code, _, stderr) = run_raw(root, &[&deny_cap], &["ls-tree", "-r", "HEAD"])?;
            assert_eq!(
                code, 128,
                "seed {seed}: cap={tight} must refuse exact={exact_entries}: {stderr}"
            );
            assert!(
                stderr.contains("bomb guard refused"),
                "seed {seed}: missing bomb guard message: {stderr}"
            );
        }

        // 3. Write-size oracle: exact_leaves * blob_size bytes.
        let exact_bytes = exact_leaves * blob_size as u64;
        if exact_bytes > 1 {
            let tight_bytes = format!("--bomb-guard-max-write-bytes={}", exact_bytes - 1);
            let (code, _, stderr) = run_raw(root, &[&tight_bytes], &["checkout", "HEAD"])?;
            assert_eq!(
                code,
                128,
                "seed {seed}: write cap {} must refuse exact={exact_bytes}: {stderr}",
                exact_bytes - 1
            );
            assert!(stderr.contains("bomb guard refused"), "{stderr}");
        }
        let allow_bytes = format!("--bomb-guard-max-write-bytes={exact_bytes}");
        let (code, _, stderr) = run_raw(root, &[&allow_bytes], &["checkout", "HEAD"])?;
        assert_eq!(
            code, 0,
            "seed {seed}: write cap={exact_bytes} must allow checkout: {stderr}"
        );
    }
    Ok(())
}

#[test]
fn scaling_normal_repo_status_and_ls_tree_add_zero_extra_tree_reads() -> Result {
    // n / 2n / 4n normal repository scaling probe: verify bomb guard adds
    // zero extra tree reads on normal non-DAG repos and stays strictly O(n).
    use rgit_core::store::{hotpath_counters, reset_hotpath_counters};

    let mut reads_by_n = Vec::new();
    for n in [20usize, 40, 80] {
        let temp = tempfile::tempdir()?;
        let root = temp.path();
        let out = run_no_repo(root, &["init", "-b", "main", root.to_str().ok_or("utf8")?])?;
        assert!(out.status.success());
        run_ok(root, &["config", "user.name", "Scale"])?;
        run_ok(root, &["config", "user.email", "scale@example.test"])?;

        for i in 0..n {
            let dir = root.join(format!("dir_{:03}", i / 4));
            fs::create_dir_all(&dir)?;
            fs::write(
                dir.join(format!("file_{i:03}.txt")),
                format!("content-{i}\n"),
            )?;
        }
        run_ok(root, &["add", "."])?;
        run_ok(root, &["commit", "-m", "scale"])?;
        run_ok(root, &["repack", "-ad"])?;

        // Clean status with cache-tree must do ZERO tree or blob reads even with bomb guard ON!
        // (At most 1 pack record read for the HEAD commit object itself.)
        reset_hotpath_counters();
        let (code, _, stderr) = run_raw(root, &[], &["status", "--porcelain=v1", "-uno"])?;
        assert_eq!(code, 0, "{stderr}");
        let status_work = hotpath_counters();
        assert_eq!(
            status_work.odb_tree_reads, 0,
            "clean status with bomb guard must read 0 trees: {status_work:?}"
        );
        assert_eq!(
            status_work.odb_blob_reads, 0,
            "clean status with bomb guard must read 0 blobs: {status_work:?}"
        );
        assert!(
            status_work.pack_record_reads <= 1,
            "clean status should read at most the HEAD commit: {status_work:?}"
        );

        // ls-tree -r reads each unique tree at most once (zero extra DAG preflight reads!).
        reset_hotpath_counters();
        let (code, stdout, stderr) = run_raw(root, &[], &["ls-tree", "-r", "HEAD"])?;
        assert_eq!(code, 0, "{stderr}");
        assert_eq!(stdout.lines().count(), n);
        let ls_work = hotpath_counters();
        let unique_trees = 1 + (n / 4);
        assert!(
            ls_work.pack_record_reads <= unique_trees + 2,
            "ls-tree -r read more than unique_trees ({unique_trees}): {ls_work:?}"
        );
        reads_by_n.push(ls_work.pack_record_reads);
    }
    // 4x files -> <= 5x pack_record_reads (strictly linear O(n)).
    assert!(
        reads_by_n[2] <= reads_by_n[0] * 5,
        "non-linear ls-tree scaling under bomb guard: {reads_by_n:?}"
    );
    Ok(())
}
