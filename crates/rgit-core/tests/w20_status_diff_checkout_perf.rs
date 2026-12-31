//! Wave 20 Lane 1 deterministic scaling, work-count, and parity tests for:
//! - `status -uno`, `status --ignorecase` (lowercase & mixed-case), and flat 10k-style
//!   directory single-pass parallel walks (`PWR-1237`)
//! - Parallel chunked tree-to-tree `diff --histogram` / `--stat` & FxHash alignment (`PWR-1238`)
//! - Distant incremental checkout V2 index splicing, conflict gating, & bounded work (`PWR-1238`).

use std::error::Error;
use std::fs;
use std::path::Path;
use std::process::Command;

use rgit_core::diff_options::{ContentDiff, DiffAlgorithm, DiffFilter, DiffOrder, alignment_work};
use rgit_core::diff_plumbing::measure_worktree_io;
use rgit_core::history_filter::PickaxeOptions;
use rgit_core::log_show::HistoryDiff;
use rgit_core::store::{hotpath_counters, reset_hotpath_counters};
use rgit_core::submodule::SubmoduleFormat;
use rgit_core::write::{CheckoutOptions, LocalRepository, SwitchTarget};
use rgit_core::{
    BStr, Combined, DiffRequest, DiffSource, Repository, SimilarityOptions, StatusOptions,
    StatusReport, UntrackedMode, measure_status_perf, with_sequential_content_checks,
};

type TestResult = Result<(), Box<dyn Error>>;

fn git(dir: &Path, args: &[&str]) -> Result<Vec<u8>, Box<dyn Error>> {
    let out = Command::new("git")
        .current_dir(dir)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_OPTIONAL_LOCKS", "0")
        .env("GIT_AUTHOR_NAME", "Wave20")
        .env("GIT_AUTHOR_EMAIL", "w20@example.invalid")
        .env("GIT_COMMITTER_NAME", "Wave20")
        .env("GIT_COMMITTER_EMAIL", "w20@example.invalid")
        .args(args)
        .output()?;
    assert!(
        out.status.success(),
        "git {args:?} failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    Ok(out.stdout)
}

fn render_porcelain_v1(report: &StatusReport) -> Result<String, Box<dyn Error>> {
    let mut lines = Vec::new();
    for row in &report.tracked {
        let path = std::str::from_utf8(&row.entry.path)?;
        if let Some(rename) = &row.rename {
            let from = std::str::from_utf8(&rename.from)?;
            lines.push(format!(
                "{}{} {} -> {}\n",
                char::from(row.entry.index),
                char::from(row.entry.worktree),
                from,
                path
            ));
        } else {
            lines.push(format!(
                "{}{} {}\n",
                char::from(row.entry.index),
                char::from(row.entry.worktree),
                path
            ));
        }
    }
    for path in &report.untracked {
        lines.push(format!("?? {}\n", std::str::from_utf8(path)?));
    }
    Ok(lines.concat())
}

fn age_index(root: &Path) -> TestResult {
    // Ensure index mtime is strictly newer than worktree files so stat cache is non-racy.
    let index_path = root.join(".git/index");
    let now = std::time::SystemTime::now() + std::time::Duration::from_secs(5);
    let file = fs::OpenOptions::new().write(true).open(index_path)?;
    file.set_modified(now)?;
    Ok(())
}

fn make_c_body(idx: usize, ver: usize) -> String {
    let mut out = format!("// file {idx} ver {ver}\n#include <stdint.h>\n\n");
    for f in 0..4 {
        out.push_str(&format!(
            "static int fn_{idx}_{f}(int x) {{\n    int acc = 0;\n"
        ));
        for k in 0..8 {
            if ver == 1 && (f + k) % 5 == 0 {
                out.push_str(&format!("    acc += (x + {}) * {};\n", k + 50, f + 2));
            } else {
                out.push_str(&format!("    acc += (x + {k}) * {};\n", f + 1));
            }
        }
        out.push_str("    return acc;\n}\n\n");
    }
    out
}

#[test]
fn status_uno_uses_parallel_stat_on_large_index_and_stays_serial_on_tiny() -> TestResult {
    // 1. Tiny repo (<512 files): zero parallel stat batch thread spawns.
    let tiny = tempfile::tempdir()?;
    git(tiny.path(), &["init", "-q", "-b", "main"])?;
    for i in 0..32 {
        fs::write(tiny.path().join(format!("f{i:02}.txt")), format!("v{i}\n"))?;
    }
    git(tiny.path(), &["add", "-A"])?;
    git(tiny.path(), &["commit", "-q", "-m", "init"])?;
    age_index(tiny.path())?;
    let tiny_repo = Repository::discover(tiny.path())?;
    let (tiny_entries, tiny_perf) = measure_status_perf(|| tiny_repo.status(UntrackedMode::None));
    assert!(tiny_entries?.is_empty());
    assert_eq!(
        tiny_perf.parallel_stat_batches, 0,
        "tiny repo should not spawn parallel stat workers"
    );

    // 2. Large repo (1,200 files): -uno uses parallel stat batching with zero file reads on clean tree.
    let big = tempfile::tempdir()?;
    git(big.path(), &["init", "-q", "-b", "main"])?;
    for d in 0..24 {
        let sub = big.path().join(format!("p{d:02}/q00"));
        fs::create_dir_all(&sub)?;
        for f in 0..50 {
            fs::write(sub.join(format!("f{f:03}.txt")), format!("{d}/{f}\n"))?;
        }
    }
    git(big.path(), &["add", "-A"])?;
    git(big.path(), &["commit", "-q", "-m", "init"])?;
    age_index(big.path())?;

    let big_repo = Repository::discover(big.path())?;
    let ((report, perf), io) = measure_worktree_io(|| {
        measure_status_perf(|| {
            big_repo.status_report(StatusOptions {
                untracked: UntrackedMode::None,
                ..StatusOptions::default()
            })
        })
    });
    let report = report?;
    assert!(report.tracked.is_empty() && report.untracked.is_empty());
    assert_eq!(io.file_reads, 0, "clean status -uno must not read files");
    if cfg!(not(target_os = "macos"))
        && std::thread::available_parallelism().is_ok_and(|n| n.get() > 1)
    {
        assert_eq!(
            perf.parallel_stat_batches, 1,
            "large status -uno must run one parallel stat batch: {perf:?}"
        );
    }

    // Dirty + deleted + untracked parity check against C Git.
    fs::write(big.path().join("p03/q00/f010.txt"), "edited\n")?;
    fs::remove_file(big.path().join("p09/q00/f025.txt"))?;
    fs::write(big.path().join("untracked.tmp"), "ignore me\n")?;
    let actual = render_porcelain_v1(&big_repo.status_report(StatusOptions {
        untracked: UntrackedMode::None,
        ..StatusOptions::default()
    })?)?;
    let expected = String::from_utf8(git(big.path(), &["status", "--porcelain=v1", "-uno"])?)?;
    assert_eq!(actual, expected);
    Ok(())
}

#[test]
fn status_flat_directory_parallel_single_pass_parity_and_bounded_reads() -> TestResult {
    let tmp = tempfile::tempdir()?;
    let root = tmp.path();
    git(root, &["init", "-q", "-b", "main"])?;
    fs::write(root.join(".gitignore"), "*.ignored\n")?;
    for i in 0..1400 {
        fs::write(root.join(format!("f{i:05}.txt")), "flat\n")?;
    }
    git(root, &["add", "-A"])?;
    git(root, &["commit", "-q", "-m", "flat"])?;
    age_index(root)?;

    let repo = Repository::discover(root)?;
    let ((clean, clean_perf), clean_io) = measure_worktree_io(|| {
        measure_status_perf(|| repo.status_report(StatusOptions::default()))
    });
    let clean = clean?;
    assert!(clean.tracked.is_empty() && clean.untracked.is_empty());
    assert_eq!(
        clean_io.file_reads, 0,
        "clean flat single-pass status must not read tracked files"
    );
    if cfg!(not(target_os = "macos"))
        && std::thread::available_parallelism().is_ok_and(|n| n.get() > 1)
    {
        assert_eq!(
            clean_perf.parallel_stat_batches, 1,
            "flat 1400-file root must fan out in parallel: {clean_perf:?}"
        );
    }

    // Mutate 1 file, delete 1 file, add 2 untracked + 1 ignored file.
    fs::write(root.join("f00777.txt"), "modified flat content\n")?;
    fs::remove_file(root.join("f01234.txt"))?;
    fs::write(root.join("new_a.txt"), "u1\n")?;
    fs::write(root.join("new_b.txt"), "u2\n")?;
    fs::write(root.join("skip.ignored"), "ign\n")?;

    let (dirty, dirty_io) = measure_worktree_io(|| repo.status_report(StatusOptions::default()));
    let actual = render_porcelain_v1(&dirty?)?;
    let expected = String::from_utf8(git(root, &["status", "--porcelain=v1"])?)?;
    assert_eq!(actual, expected);
    assert!(
        dirty_io.file_reads <= 2,
        "only the 1 modified file (+ optional .gitignore) should be read: {dirty_io:?}"
    );
    Ok(())
}

#[test]
fn status_ignorecase_single_pass_parity_lowercase_and_mixed_case() -> TestResult {
    for mixed_case in [false, true] {
        let tmp = tempfile::tempdir()?;
        let root = tmp.path();
        git(root, &["init", "-q", "-b", "main"])?;
        fs::write(root.join(".gitignore"), "*.log\nbuild/\n")?;
        for d in 0..24 {
            let dir_name = if mixed_case && d % 3 == 0 {
                format!("Pkg_{d:02}/SubDir")
            } else {
                format!("pkg_{d:02}/sub")
            };
            let sub = root.join(&dir_name);
            fs::create_dir_all(&sub)?;
            for f in 0..50 {
                let file_name = if mixed_case && f % 5 == 0 {
                    format!("File_{f:03}.RS")
                } else {
                    format!("file_{f:03}.txt")
                };
                fs::write(sub.join(&file_name), format!("{d}:{f}\n"))?;
            }
        }
        git(root, &["add", "-A"])?;
        git(root, &["commit", "-q", "-m", "init"])?;
        git(root, &["config", "core.ignorecase", "true"])?;
        age_index(root)?;

        // Add untracked dir, ignored dir, modified file, deleted file, and case-variant disk file.
        fs::create_dir_all(root.join("untracked_dir"))?;
        fs::write(root.join("untracked_dir/u.txt"), "u\n")?;
        fs::create_dir_all(root.join("build/out"))?;
        fs::write(root.join("build/out/a.o"), "ignored\n")?;
        fs::write(root.join("pkg_01/sub/file_002.txt"), "changed\n")?;
        fs::remove_file(root.join("pkg_02/sub/file_003.txt"))?;
        // On case-sensitive Linux FS, a file differing only in ASCII case from a
        // tracked file is treated as tracked (not untracked) under core.ignorecase=true.
        fs::write(root.join("pkg_02/sub/FILE_003.TXT"), "case variant\n")?;

        let repo = Repository::discover(root)?;
        let (report, perf) = measure_status_perf(|| {
            repo.status_report(StatusOptions {
                ignore_case: Some(true),
                ..StatusOptions::default()
            })
        });
        let actual = render_porcelain_v1(&report?)?;
        let expected = String::from_utf8(git(
            root,
            &["-c", "core.ignorecase=true", "status", "--porcelain=v1"],
        )?)?;
        assert_eq!(
            actual, expected,
            "ignorecase status parity failed (mixed_case={mixed_case})"
        );
        if cfg!(not(target_os = "macos"))
            && std::thread::available_parallelism().is_ok_and(|n| n.get() > 1)
        {
            assert_eq!(
                perf.parallel_stat_batches, 1,
                "ignorecase single-pass must run one parallel batch (mixed_case={mixed_case}): {perf:?}"
            );
        }
    }
    Ok(())
}

#[test]
fn tree_diff_histogram_and_stat_parallel_matches_serial_git_and_scales_linearly() -> TestResult {
    // 1. Exact byte-for-byte parity across SHA-1 & SHA-256 for both Histogram Patch and Stat.
    for hash in ["sha1", "sha256"] {
        let tmp = tempfile::tempdir()?;
        let root = tmp.path();
        git(root, &["init", "-q", "-b", "main", "--object-format", hash])?;
        for i in 0..120 {
            let dir = root.join(format!("m{:02}", i % 10));
            fs::create_dir_all(&dir)?;
            fs::write(dir.join(format!("f{i:03}.c")), make_c_body(i, 0))?;
        }
        git(root, &["add", "-A"])?;
        git(root, &["commit", "-q", "-m", "v1"])?;
        for i in 0..80 {
            let dir = root.join(format!("m{:02}", i % 10));
            fs::write(dir.join(format!("f{i:03}.c")), make_c_body(i, 1))?;
        }
        for i in 80..100 {
            fs::remove_file(root.join(format!("m{:02}/f{i:03}.c", i % 10)))?;
        }
        for i in 120..140 {
            let dir = root.join(format!("m{:02}", i % 10));
            fs::write(dir.join(format!("f{i:03}.c")), make_c_body(i, 1))?;
        }
        git(root, &["add", "-A"])?;
        git(root, &["commit", "-q", "-m", "v2"])?;
        git(root, &["repack", "-adq"])?;

        let repo = Repository::discover(root)?;
        let filter = DiffFilter::default();
        let make_req = |style| DiffRequest {
            relative: b"",
            pickaxe: PickaxeOptions::default(),
            style,
            renames: None,
            similarity: SimilarityOptions::default(),
            content: ContentDiff {
                algorithm: Some(DiffAlgorithm::Histogram),
                abbreviation: Some(7),
                auto_abbrev: false,
                ..ContentDiff::default()
            },
            order: DiffOrder::default(),
            filter: &filter,
            dirstat_changes: false,
            raw: false,
            check: false,
            submodule: SubmoduleFormat::Short,
            ignore_submodules: None,
            whitespace: None,
            combined: Combined::Dense,
        };

        for style in [HistoryDiff::Patch, HistoryDiff::Stat] {
            let req = make_req(style);
            reset_hotpath_counters();
            let serial = with_sequential_content_checks(|| {
                repo.diff_report(
                    DiffSource::Trees(BStr::new(b"HEAD~1"), BStr::new(b"HEAD")),
                    &[],
                    &req,
                )
            })?;
            assert_eq!(hotpath_counters().patch_worker_pairs, 0);

            reset_hotpath_counters();
            let parallel = repo.diff_report(
                DiffSource::Trees(BStr::new(b"HEAD~1"), BStr::new(b"HEAD")),
                &[],
                &req,
            )?;
            if cfg!(unix) && std::thread::available_parallelism().is_ok_and(|n| n.get() > 1) {
                assert_eq!(
                    hotpath_counters().patch_worker_pairs,
                    120,
                    "{hash}: expected all 120 changed pairs from parallel workers"
                );
            }
            assert_eq!(parallel.entries, serial.entries);
            assert_eq!(parallel.diff.patch, serial.diff.patch);
            let stat_key = |s: &rgit_core::log_show::FileStat| {
                (
                    s.path.clone(),
                    s.from.clone(),
                    s.insertions,
                    s.deletions,
                    s.binary_sizes,
                )
            };
            let par_stats: Vec<_> = parallel.diff.stats.iter().map(stat_key).collect();
            let ser_stats: Vec<_> = serial.diff.stats.iter().map(stat_key).collect();
            assert_eq!(par_stats, ser_stats);

            if style == HistoryDiff::Patch {
                let oracle = git(
                    root,
                    &[
                        "diff",
                        "--no-renames",
                        "--diff-algorithm=histogram",
                        "--abbrev=7",
                        "HEAD~1",
                        "HEAD",
                    ],
                )?;
                assert_eq!(
                    parallel.diff.patch, oracle,
                    "{hash}: parallel histogram patch diverged from C Git"
                );
            }
        }
    }

    // 2. Deterministic n -> 2n -> 4n linear scaling check on patch_worker_pairs & alignment_work.
    let mut work_counts = Vec::new();
    let mut pair_counts = Vec::new();
    for n in [80usize, 160, 320] {
        let tmp = tempfile::tempdir()?;
        let root = tmp.path();
        git(root, &["init", "-q", "-b", "main"])?;
        for i in 0..n {
            fs::write(root.join(format!("f{i:04}.c")), make_c_body(i, 0))?;
        }
        git(root, &["add", "-A"])?;
        git(root, &["commit", "-q", "-m", "v1"])?;
        for i in 0..n {
            fs::write(root.join(format!("f{i:04}.c")), make_c_body(i, 1))?;
        }
        git(root, &["add", "-A"])?;
        git(root, &["commit", "-q", "-m", "v2"])?;
        git(root, &["repack", "-adq"])?;

        let repo = Repository::discover(root)?;
        let filter = DiffFilter::default();
        let req = DiffRequest {
            relative: b"",
            pickaxe: PickaxeOptions::default(),
            style: HistoryDiff::Patch,
            renames: None,
            similarity: SimilarityOptions::default(),
            content: ContentDiff {
                algorithm: Some(DiffAlgorithm::Histogram),
                abbreviation: Some(7),
                auto_abbrev: false,
                ..ContentDiff::default()
            },
            order: DiffOrder::default(),
            filter: &filter,
            dirstat_changes: false,
            raw: false,
            check: false,
            submodule: SubmoduleFormat::Short,
            ignore_submodules: None,
            whitespace: None,
            combined: Combined::Dense,
        };
        let w0 = alignment_work();
        let _ = with_sequential_content_checks(|| {
            repo.diff_report(
                DiffSource::Trees(BStr::new(b"HEAD~1"), BStr::new(b"HEAD")),
                &[],
                &req,
            )
        })?;
        work_counts.push(alignment_work() - w0);

        reset_hotpath_counters();
        let _ = repo.diff_report(
            DiffSource::Trees(BStr::new(b"HEAD~1"), BStr::new(b"HEAD")),
            &[],
            &req,
        )?;
        pair_counts.push(hotpath_counters().patch_worker_pairs);
    }
    // Linear growth: 4n work must stay <= 4.5x of n work (no O(n^2) blowup).
    assert!(
        work_counts[2] * 10 <= work_counts[0] * 45,
        "histogram alignment work grew super-linearly: {work_counts:?}"
    );
    if cfg!(unix) && std::thread::available_parallelism().is_ok_and(|n| n.get() > 1) {
        assert_eq!(pair_counts, vec![80, 160, 320]);
    }
    Ok(())
}

#[test]
fn distant_incremental_checkout_v2_parity_conflict_and_unchanged_scaling() -> TestResult {
    // 1. Parity across adds, mods, deletes + dirty conflict refusal under branch_immediate.
    let mut read_counts = Vec::new();
    for unchanged_dirs in [4usize, 8] {
        let tmp = tempfile::tempdir()?;
        let root = tmp.path();
        git(root, &["init", "-q", "-b", "main"])?;
        for d in 0..unchanged_dirs {
            let sub = root.join(format!("keep_{d:02}"));
            fs::create_dir_all(&sub)?;
            for f in 0..40 {
                fs::write(sub.join(format!("k{f:03}.txt")), format!("keep {d}/{f}\n"))?;
            }
        }
        for d in 0..4 {
            let sub = root.join(format!("chg_{d:02}"));
            fs::create_dir_all(&sub)?;
            for f in 0..30 {
                fs::write(sub.join(format!("c{f:03}.txt")), make_c_body(d * 30 + f, 0))?;
            }
        }
        git(root, &["add", "-A"])?;
        git(root, &["commit", "-q", "-m", "v1"])?;
        git(root, &["tag", "v1"])?;

        // Modify chg_00..01, delete chg_02..03, add new_00..01
        for d in 0..2 {
            let sub = root.join(format!("chg_{d:02}"));
            for f in 0..30 {
                fs::write(sub.join(format!("c{f:03}.txt")), make_c_body(d * 30 + f, 1))?;
            }
        }
        for d in 2..4 {
            fs::remove_dir_all(root.join(format!("chg_{d:02}")))?;
        }
        for d in 0..2 {
            let sub = root.join(format!("new_{d:02}"));
            fs::create_dir_all(&sub)?;
            for f in 0..30 {
                fs::write(
                    sub.join(format!("n{f:03}.txt")),
                    make_c_body(200 + d * 30 + f, 1),
                )?;
            }
        }
        git(root, &["add", "-A"])?;
        git(root, &["commit", "-q", "-m", "v2"])?;
        git(root, &["repack", "-adq"])?;
        age_index(root)?;

        // First verify dirty worktree refusal preserves CheckoutConflict classification & state!
        let dirty_file = root.join("chg_00/c005.txt");
        let saved = fs::read(&dirty_file)?;
        fs::write(&dirty_file, b"uncommitted local edit\n")?;
        let local = LocalRepository::discover(root)?;
        let Err(err) =
            local.checkout_with_options(SwitchTarget::Detached(b"v1"), CheckoutOptions::default())
        else {
            return Err("dirty checkout must fail".into());
        };
        assert!(
            err.is_checkout_conflict(),
            "dirty checkout must classify as CheckoutConflict, got: {err}"
        );
        assert_eq!(fs::read(&dirty_file)?, b"uncommitted local edit\n");
        // Restore clean file and perform real distant checkout v2 -> v1.
        fs::write(&dirty_file, &saved)?;
        git(root, &["update-index", "-q", "--refresh"])?;
        age_index(root)?;

        let (res, io) = measure_worktree_io(|| {
            local.checkout_with_options(SwitchTarget::Detached(b"v1"), CheckoutOptions::default())
        });
        res?;
        read_counts.push(io.file_reads);

        // Verify exact state parity with C Git after checkout.
        assert_eq!(
            String::from_utf8(git(root, &["status", "--porcelain=v1"])?)?,
            ""
        );
        assert_eq!(
            git(root, &["rev-parse", "HEAD"])?,
            git(root, &["rev-parse", "v1"])?
        );
        let _ = git(root, &["fsck", "--strict"])?;
    }
    // Doubling unchanged files (160 -> 320) must not increase file_reads for the fixed 180-file delta!
    assert_eq!(
        read_counts[0], read_counts[1],
        "distant checkout file_reads must be O(changed), independent of unchanged files: {read_counts:?}"
    );
    Ok(())
}
