//! Deterministic syscall, parallel verification, Bloom filter, ADR-0003
//! failpoint, and stat-cache gates for `add` (PWR-775).

use crate::common;

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use common::{Result, fsck, git};
use rgit_core::Repository;
use rgit_core::write::{AddOptions, InitOptions, ObjectFormat, init};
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
        "add_syscall_bloom_perf::child_runner",
        "--nocapture",
        "--test-threads=1",
    ])
    .env("RGIT_TEST_COUNT_IO", "1")
    .env("RGIT_TEST_COUNT_WRITE_IO", "1")
    .env("RGIT_ADD_BLOOM_SCENARIO", scenario)
    .env("RGIT_ADD_BLOOM_PATH", repo);
    if let Some(fp) = failpoint {
        cmd.env("RGIT_FAILPOINT", fp);
    }
    let output = cmd.output()?;
    let stdout = String::from_utf8(output.stdout)?;
    let counts = parse_io_counts(&output.stderr);
    let result = stdout
        .lines()
        .find_map(|line| {
            line.split_once("BLOOM_PERF_RESULT ")
                .map(|(_, value)| value.to_owned())
        })
        .unwrap_or_default();
    Ok((output.status.success(), result, counts))
}

#[test]
fn child_runner() -> Result {
    let Some(scenario) = std::env::var_os("RGIT_ADD_BLOOM_SCENARIO") else {
        return Ok(());
    };
    let path =
        PathBuf::from(std::env::var_os("RGIT_ADD_BLOOM_PATH").ok_or("RGIT_ADD_BLOOM_PATH unset")?);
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
        "add-dot" => repo.add(&[rgit_core::BStr::new(".")]),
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
            "BLOOM_PERF_RESULT ok staged={} removed={} warnings={}",
            out.staged.len(),
            out.removed.len(),
            out.warnings.len(),
        ),
        Err(error) => println!("BLOOM_PERF_RESULT err {error}"),
    }
    Ok(())
}

fn build_repo_with_format(
    root: &Path,
    dirs: usize,
    files_per_dir: usize,
    format: ObjectFormat,
) -> Result<Vec<String>> {
    init(
        root,
        &InitOptions {
            object_format: format,
            ..InitOptions::default()
        },
    )?;
    let mut paths = Vec::with_capacity(dirs * files_per_dir);
    for d in 0..dirs {
        let dir = root.join(format!("dir_{d:02}/sub"));
        fs::create_dir_all(&dir)?;
        for f in 0..files_per_dir {
            let rel = format!("dir_{d:02}/sub/file_{f:03}.txt");
            fs::write(root.join(&rel), format!("base-{d:02}-{f:03}\n"))?;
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

fn build_repo(root: &Path, dirs: usize, files_per_dir: usize) -> Result<Vec<String>> {
    build_repo_with_format(root, dirs, files_per_dir, ObjectFormat::Sha1)
}

fn copy_dir_all(src: &Path, dst: &Path) -> Result {
    fs::create_dir_all(dst)?;
    for entry in fs::read_dir(src)? {
        let entry = entry?;
        let file_type = entry.file_type()?;
        let from = entry.path();
        let to = dst.join(entry.file_name());
        if file_type.is_symlink() {
            #[cfg(unix)]
            {
                let target = fs::read_link(&from)?;
                std::os::unix::fs::symlink(target, to)?;
            }
        } else if file_type.is_dir() {
            copy_dir_all(&from, &to)?;
        } else {
            fs::copy(&from, &to)?;
            #[cfg(unix)]
            {
                let perms = fs::metadata(&from)?.permissions();
                fs::set_permissions(&to, perms)?;
            }
        }
    }
    Ok(())
}

/// REQ-PERF-815: `add -u` on N clean + K dirty files performs `<= 1` `lstat` +
/// `<= 1` `open_read` per file (no redundant pre-open + post-open stat storm)
/// and completes normal regular-file reads in a single `read()` syscall.
#[test]
fn add_update_eliminates_redundant_stats_and_uses_single_read_buffer() -> Result {
    let temp = tempdir()?;
    let root = temp.path().join("repo");
    let dirs = 20usize;
    let files_per_dir = 10usize;
    let paths = build_repo(&root, dirs, files_per_dir)?;
    let total = paths.len();
    // Refresh with rgit once so index stats are populated cleanly on all platforms.
    let (ok, res, _) = spawn_counted("add-u", &root, None)?;
    assert!(ok, "warm-up failed: {res}");

    let force_racy = || -> Result {
        fs::File::options()
            .write(true)
            .open(root.join(".git/index"))?
            .set_modified(SystemTime::UNIX_EPOCH + Duration::from_secs(1))?;
        Ok(())
    };
    force_racy()?;
    // 1. All N files racily clean: 1 read syscall per file, 0 post-read `file.metadata()`
    //    calls, and O(D) lstats (not O(N))!
    let (ok, res, clean_counts) = spawn_counted("add-u", &root, None)?;
    assert!(ok, "clean add -u failed: {res}");
    assert_eq!(res, "ok staged=0 removed=0 warnings=0");
    if cfg!(debug_assertions) {
        assert_eq!(
            clean_counts.get("add-worktree-read").copied().unwrap_or(0),
            total,
            "every tracked file verified once: {clean_counts:?}"
        );
        assert_eq!(
            clean_counts.get("add-read-syscall").copied().unwrap_or(0),
            total,
            "each regular file completes in 1 read() syscall (no EOF second read): {clean_counts:?}"
        );
        assert_eq!(
            clean_counts.get("add-post-read-stat").copied().unwrap_or(0),
            0,
            "clean tracked files skip redundant post-read statx: {clean_counts:?}"
        );
        assert_eq!(
            clean_counts
                .get("add-parallel-workers")
                .copied()
                .unwrap_or(0),
            0,
            "no thread spawns below 512 files: {clean_counts:?}"
        );
    }
    let unique_dirs = dirs * 2 + 1;
    if cfg!(all(feature = "failpoints", debug_assertions)) {
        let lstats = clean_counts.get("lstat").copied().unwrap_or(0);
        let opens = clean_counts.get("open_read").copied().unwrap_or(0);
        assert!(
            lstats <= 24,
            "clean add -u must avoid per-file and per-dir lstats: lstats={lstats} counts={clean_counts:?}"
        );
        assert!(
            opens <= total + unique_dirs + 24,
            "at most 1 open_read per tracked file + 1 .gitattributes probe per unique dir: opens={opens} counts={clean_counts:?}"
        );
    }

    force_racy()?;
    // 2. N clean + K=15 dirty files: still 1 read() per file, post-read statx
    //    only on the K dirty files, and <= 1 lstat + <= 1 open_read per file.
    let dirty = 15usize;
    for (idx, rel) in paths.iter().take(dirty).enumerate() {
        fs::write(root.join(rel), format!("dirty-payload-{idx}\n"))?;
    }
    let (ok, res, dirty_counts) = spawn_counted("add-u", &root, None)?;
    assert!(ok, "dirty add -u failed: {res}");
    assert_eq!(res, format!("ok staged={dirty} removed=0 warnings=0"));
    if cfg!(debug_assertions) {
        assert_eq!(
            dirty_counts.get("add-worktree-read").copied().unwrap_or(0),
            total,
            "each file read once: {dirty_counts:?}"
        );
        assert_eq!(
            dirty_counts.get("add-read-syscall").copied().unwrap_or(0),
            total,
            "single read() per file across clean and dirty files: {dirty_counts:?}"
        );
        assert_eq!(
            dirty_counts.get("add-post-read-stat").copied().unwrap_or(0),
            dirty,
            "only dirty files perform post-read metadata check: {dirty_counts:?}"
        );
        assert_eq!(
            dirty_counts.get("add-prepared-blob").copied().unwrap_or(0),
            dirty,
            "only dirty files prepared as blobs: {dirty_counts:?}"
        );
    }
    if cfg!(all(feature = "failpoints", debug_assertions)) {
        let lstats = dirty_counts.get("lstat").copied().unwrap_or(0);
        let opens = dirty_counts.get("open_read").copied().unwrap_or(0);
        assert!(
            lstats <= dirty * 5 + 32,
            "lstat count must scale with dirty object publication, not N={total} (got {lstats}): {dirty_counts:?}"
        );
        assert!(
            opens <= total + unique_dirs + dirty * 2 + 32,
            "open_read count must stay <= 1 per file + unique dir probes + dirty ODB checks: opens={opens} {dirty_counts:?}"
        );
    }
    fsck(&root)?;
    Ok(())
}

/// REQ-PERF-816: Parallel clean-file verification (`>= 600` files) produces
/// 100% bit-for-bit identical index, OIDs, and `AddOutcome` vs sequential
/// execution and C Git across mode changes, symlinks, deletions, CRLF, and
/// SHA-1/SHA-256.
#[test]
fn parallel_verification_matches_sequential_and_c_git_with_edge_cases() -> Result {
    for format in [ObjectFormat::Sha1, ObjectFormat::Sha256] {
        let temp = tempdir()?;
        let base = temp.path().join("base");
        // 16 dirs * 40 files = 640 files (>= 512 parallel threshold).
        let paths = build_repo_with_format(&base, 16, 40, format)?;
        git(&base, &["config", "core.autocrlf", "true"])?;
        fs::write(base.join(".gitattributes"), b"*.lf text eol=lf\n")?;
        fs::write(base.join("dir_01/sub/crlf_case.lf"), b"line1\r\nline2\r\n")?;
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink("file_000.txt", base.join("dir_02/sub/link_clean"))?;
            std::os::unix::fs::symlink("file_001.txt", base.join("dir_03/sub/link_edit"))?;
        }
        git(&base, &["add", "."])?;
        git(
            &base,
            &[
                "-c",
                "user.name=Test",
                "-c",
                "user.email=test@example.com",
                "commit",
                "-q",
                "-m",
                "edge fixtures",
            ],
        )?;

        // Apply mixed worktree mutations across multiple directories:
        // - content edits (including CRLF normalization)
        // - deletions
        // - executable mode flips (Unix)
        // - symlink target update (Unix)
        for (i, rel) in paths.iter().step_by(37).enumerate() {
            fs::write(base.join(rel), format!("parallel-edit-{i}\n"))?;
        }
        fs::write(
            base.join("dir_01/sub/crlf_case.lf"),
            b"line1\r\nline2\r\nline3\r\n",
        )?;
        for rel in paths.iter().skip(5).step_by(97) {
            fs::remove_file(base.join(rel))?;
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            for rel in paths.iter().skip(11).step_by(89) {
                fs::set_permissions(base.join(rel), fs::Permissions::from_mode(0o755))?;
            }
            fs::remove_file(base.join("dir_03/sub/link_edit"))?;
            std::os::unix::fs::symlink("file_002.txt", base.join("dir_03/sub/link_edit"))?;
        }

        let rgit_par = temp.path().join("rgit-par");
        let cgit_ref = temp.path().join("cgit-ref");
        copy_dir_all(&base, &rgit_par)?;
        copy_dir_all(&base, &cgit_ref)?;

        let (ok, par_res, par_counts) = spawn_counted("add-u", &rgit_par, None)?;
        assert!(ok, "{format:?} parallel add -u failed: {par_res}");
        assert!(par_res.starts_with("ok "), "{format:?}: {par_res}");

        let avail = std::thread::available_parallelism().map_or(1, std::num::NonZeroUsize::get);
        if cfg!(debug_assertions) && avail >= 2 {
            let workers = par_counts.get("add-parallel-workers").copied().unwrap_or(0);
            assert!(
                (2..=4).contains(&workers),
                "{format:?}: expected 2..=4 parallel workers for >=600 files, got {workers}: {par_counts:?}"
            );
        }

        git(&cgit_ref, &["add", "-u"])?;
        let par_stage = git(&rgit_par, &["ls-files", "--stage"])?.stdout;
        let cgit_stage = git(&cgit_ref, &["ls-files", "--stage"])?.stdout;
        assert_eq!(
            par_stage, cgit_stage,
            "{format:?}: parallel rgit add -u diverged from C Git"
        );
        fsck(&rgit_par)?;

        // Under failpoints builds, force sequential execution via a benign
        // failpoint name and assert 100% bit-for-bit parity with parallel.
        if cfg!(all(feature = "failpoints", debug_assertions)) {
            let rgit_seq = temp.path().join("rgit-seq");
            copy_dir_all(&base, &rgit_seq)?;
            let (ok, seq_res, seq_counts) =
                spawn_counted("add-u", &rgit_seq, Some("nonexistent.noop:error"))?;
            assert!(ok, "{format:?} sequential add -u failed: {seq_res}");
            assert_eq!(
                seq_counts.get("add-parallel-workers").copied().unwrap_or(0),
                0,
                "active failpoint must serialize verification"
            );
            assert_eq!(
                par_res, seq_res,
                "{format:?}: AddOutcome differed between parallel and sequential"
            );
            let seq_stage = git(&rgit_seq, &["ls-files", "--stage"])?.stdout;
            assert_eq!(
                par_stage, seq_stage,
                "{format:?}: index stage differed between parallel and sequential"
            );
            fsck(&rgit_seq)?;
        }
    }
    Ok(())
}

/// REQ-PERF-817: Tracked-index Bloom filter has 0% false negatives and cuts
/// exact tracked-map probes on untracked directory trees (`add .`).
#[test]
fn tracked_bloom_filter_zero_false_negatives_and_skips_untracked_probes() -> Result {
    let temp = tempdir()?;
    let base = temp.path().join("base");
    // 10 dirs * 20 files = 200 tracked files.
    let _tracked = build_repo(&base, 10, 20)?;

    // Add 600 untracked files across 15 new directories plus mixed tracked dirs.
    let mut expected_untracked = 0usize;
    for d in 0..15 {
        let dir = base.join(format!("untracked_{d:02}/nested"));
        fs::create_dir_all(&dir)?;
        for f in 0..35 {
            fs::write(
                dir.join(format!("new_{f:03}.txt")),
                format!("untracked d={d} f={f}\n"),
            )?;
            expected_untracked += 1;
        }
    }
    for d in 0..5 {
        for f in 0..15 {
            fs::write(
                base.join(format!("dir_{d:02}/sub/mixed_new_{f:03}.txt")),
                format!("mixed d={d} f={f}\n"),
            )?;
            expected_untracked += 1;
        }
    }
    assert_eq!(expected_untracked, 600);

    let rgit_dir = temp.path().join("rgit");
    let cgit_dir = temp.path().join("cgit");
    copy_dir_all(&base, &rgit_dir)?;
    copy_dir_all(&base, &cgit_dir)?;

    let (ok, res, counts) = spawn_counted("add-dot", &rgit_dir, None)?;
    assert!(ok, "add . failed: {res}");
    assert_eq!(
        res,
        format!("ok staged={expected_untracked} removed=0 warnings=0")
    );
    if cfg!(debug_assertions) {
        let skips = counts.get("add-bloom-skip").copied().unwrap_or(0);
        let probes = counts.get("add-bloom-probe").copied().unwrap_or(0);
        // At ~10-20 bits/entry (2-probe), >90% of the 600 untracked files +
        // directories bypass the tracked BTreeMap completely!
        assert!(
            skips >= 500,
            "Bloom filter should skip >80% of untracked lookups: skips={skips} probes={probes} counts={counts:?}"
        );
        // Exact probes should cover the 200 tracked files + a small FP fraction (<10%).
        assert!(
            probes <= 300,
            "Bloom filter should keep exact map probes bounded: skips={skips} probes={probes} counts={counts:?}"
        );
    }

    git(&cgit_dir, &["add", "."])?;
    let rgit_stage = git(&rgit_dir, &["ls-files", "--stage"])?.stdout;
    let cgit_stage = git(&cgit_dir, &["ls-files", "--stage"])?.stdout;
    assert_eq!(
        rgit_stage, cgit_stage,
        "add . with tracked Bloom filter must match C Git byte-for-byte (0% false negatives)"
    );
    fsck(&rgit_dir)?;
    Ok(())
}

/// REQ-PERF-818: Strict ADR-0003 durability & Windows/Unix failpoints are
/// preserved (`add.before-descend`, `add.before-leaf-open`,
/// `add.objects-written`, `add.index-locked`), including above the parallel
/// threshold and concurrent-growth refusal.
#[test]
fn adr0003_durability_and_all_add_failpoints_preserved() -> Result {
    let temp = tempdir()?;
    // 16 dirs * 40 files = 640 files (above parallel threshold) to prove
    // `failpoint_active()` forces serial execution and every failpoint fires.
    let root = temp.path().join("repo");
    let paths = build_repo(&root, 16, 40)?;
    for (idx, rel) in paths.iter().take(6).enumerate() {
        fs::write(root.join(rel), format!("fp-modified-{idx}\n"))?;
    }

    if cfg!(all(feature = "failpoints", debug_assertions)) {
        let index_before = fs::read(root.join(".git/index"))?;
        for point in [
            "add.before-descend",
            "add.before-leaf-open",
            "add.objects-written",
            "add.index-locked",
        ] {
            let (ok, res, counts) = spawn_counted("add-u", &root, Some(&format!("{point}:error")))?;
            assert!(ok, "{point} child crashed: {res}");
            assert!(
                res.contains("injected") || res.contains(point),
                "{point} should fire injected error, got: {res}"
            );
            assert_eq!(
                counts.get("add-parallel-workers").copied().unwrap_or(0),
                0,
                "{point} must serialize verification"
            );
            assert_eq!(
                fs::read(root.join(".git/index"))?,
                index_before,
                "{point} must leave index unchanged"
            );
            assert!(
                !root.join(".git/index.lock").exists(),
                "{point} must clean up its own index.lock"
            );
            fsck(&root)?;
        }

        // Pause at `add.before-leaf-open` and concurrently grow the file so
        // the single-read buffer detects growth and refuses with ChangedWhileReading.
        let control = tempdir()?;
        let ready = control.path().join("ready");
        let release = control.path().join("release");
        let growth_repo = temp.path().join("growth");
        let growth_paths = build_repo(&growth_repo, 1, 2)?;
        let target = growth_repo.join(&growth_paths[0]);
        fs::write(&target, b"short\n")?;
        let mut child = std::process::Command::new(std::env::current_exe()?)
            .args([
                "--exact",
                "add_syscall_bloom_perf::child_runner",
                "--nocapture",
                "--test-threads=1",
            ])
            .env("RGIT_FAILPOINT", "add.before-leaf-open:pause")
            .env("RGIT_FAILPOINT_READY", &ready)
            .env("RGIT_FAILPOINT_RELEASE", &release)
            .env("RGIT_ADD_BLOOM_SCENARIO", "add-u")
            .env("RGIT_ADD_BLOOM_PATH", &growth_repo)
            .stdout(std::process::Stdio::piped())
            .spawn()?;
        let deadline = std::time::Instant::now() + Duration::from_secs(30);
        while !ready.exists() {
            if child.try_wait()?.is_some() || std::time::Instant::now() > deadline {
                let _ = child.kill();
                return Err("child never reached add.before-leaf-open".into());
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        // Grow the file concurrently while paused.
        fs::write(&target, b"short\nplus extra bytes grown concurrently!\n")?;
        fs::write(&release, b"go")?;
        let output = child.wait_with_output()?;
        let stdout = String::from_utf8(output.stdout)?;
        assert!(
            stdout.contains("changed while being added"),
            "concurrent growth must be refused: {stdout}"
        );
        fsck(&growth_repo)?;
    }

    // Normal retry without failpoints succeeds and passes strict fsck.
    let (ok, res, _) = spawn_counted("add-u", &root, None)?;
    assert!(ok, "retry failed: {res}");
    assert_eq!(res, "ok staged=6 removed=0 warnings=0");
    assert!(!root.join(".git/index.lock").exists());
    fsck(&root)?;
    Ok(())
}

/// REQ-PERF-819: Even with ctime ignored, racy timestamps force reads in both paths.
#[test]
fn racy_add_detects_same_size_same_mtime_edits_seq_and_par() -> Result {
    let avail = std::thread::available_parallelism().map_or(1, std::num::NonZeroUsize::get);

    for (label, dirs, files_per_dir, expect_parallel) in [
        ("sequential", 5usize, 20usize, false),
        ("parallel", 16usize, 40usize, true),
    ] {
        let temp = tempdir()?;
        let root = temp.path().join("repo");
        let paths = build_repo(&root, dirs, files_per_dir)?;

        // Ensure every file has a well-known past mtime and index is refreshed.
        let past = SystemTime::now()
            .checked_sub(Duration::from_secs(60))
            .unwrap_or(SystemTime::UNIX_EPOCH);
        for rel in &paths {
            let full = root.join(rel);
            fs::File::options()
                .write(true)
                .open(&full)?
                .set_modified(past)?;
        }
        let (ok, res, _) = spawn_counted("add-u", &root, None)?;
        assert!(ok, "{label} refresh failed: {res}");

        // Overwrite 5 files with DIFFERENT content of the EXACT SAME BYTE LENGTH
        // and restore the exact original mtime.
        let edited = 5usize;
        let mut expected_oids = Vec::with_capacity(edited);
        for rel in paths.iter().take(edited) {
            let full = root.join(rel);
            let orig_bytes = fs::read(&full)?;
            let orig_mtime = fs::metadata(&full)?.modified()?;
            let mut mutated = orig_bytes.clone();
            mutated[0] = if mutated[0] == b'X' { b'Y' } else { b'X' };
            assert_eq!(mutated.len(), orig_bytes.len());
            fs::write(&full, &mutated)?;
            fs::File::options()
                .write(true)
                .open(&full)?
                .set_modified(orig_mtime)?;
            let oid = String::from_utf8(git(&root, &["hash-object", rel])?.stdout)?
                .trim()
                .to_owned();
            expected_oids.push((rel.clone(), oid));
        }

        // A non-racy match ignores ctime when configured. Verify that
        // workers run the stat check and skip every clean leaf.
        git(&root, &["config", "core.trustctime", "false"])?;
        let (ok, res, clean) = spawn_counted("add-u", &root, None)?;
        assert!(ok, "{label} add -u failed: {res}");
        assert_eq!(res, "ok staged=0 removed=0 warnings=0");
        if cfg!(debug_assertions) {
            assert_eq!(clean.get("add-worktree-read").copied().unwrap_or(0), 0);
        }

        // Equality at the index timestamp is already racy.
        fs::File::options()
            .write(true)
            .open(root.join(".git/index"))?
            .set_modified(past)?;
        let (ok, res, counts) = spawn_counted("add-u", &root, None)?;
        assert!(ok, "{label} add -u failed: {res}");
        assert_eq!(
            res,
            format!("ok staged={edited} removed=0 warnings=0"),
            "{label}: same-size/same-mtime edits must be detected when the row is racy"
        );
        if cfg!(debug_assertions) {
            let workers = counts.get("add-parallel-workers").copied().unwrap_or(0);
            if expect_parallel && avail >= 2 {
                assert!(
                    workers >= 2,
                    "{label}: expected parallel workers >= 2, got {workers}"
                );
            } else if !expect_parallel {
                assert_eq!(
                    workers, 0,
                    "{label}: expected 0 parallel workers below threshold"
                );
            }
        }

        let staged = String::from_utf8(git(&root, &["ls-files", "--stage"])?.stdout)?;
        for (rel, oid) in expected_oids {
            assert!(
                staged.contains(&format!("{oid} 0\t{rel}\n")),
                "{label}: expected updated OID {oid} for {rel}"
            );
        }
        fsck(&root)?;
    }
    Ok(())
}
