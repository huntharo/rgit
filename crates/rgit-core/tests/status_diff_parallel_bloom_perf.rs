//! Deterministic performance, Bloom filter, parallel Content verification,
//! CLI `-c` config override precedence, and C Git parity tests (PWR-774,
//! REQ-PERF-810..814).

use std::ffi::OsString;
use std::fs::{self, File, FileTimes};
use std::path::Path;
use std::time::{Duration, SystemTime};

use rgit_core::diff_plumbing::measure_worktree_io;
use rgit_core::write::AddOptions;
use rgit_core::{
    BStr, DiffSource, Repository, StatusOptions, UntrackedMode, measure_status_perf,
    with_config_overrides, with_sequential_content_checks,
};

use crate::common::{Result, git, git_command};

fn write_file(root: &Path, rel: &str, bytes: &[u8]) -> Result {
    let path = root.join(rel);
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    fs::write(path, bytes)?;
    Ok(())
}

fn set_mtime(path: &Path, time: SystemTime) -> Result {
    File::options()
        .write(true)
        .open(path)?
        .set_times(FileTimes::new().set_modified(time))?;
    Ok(())
}

fn rewrite_keeping_mtime(path: &Path, bytes: &[u8]) -> Result {
    let modified = fs::metadata(path)?.modified()?;
    assert_eq!(fs::metadata(path)?.len(), bytes.len() as u64);
    fs::write(path, bytes)?;
    set_mtime(path, modified)
}

fn cgit_no_locks(root: &Path, args: &[&str]) -> Result<Vec<u8>> {
    let output = git_command(root)
        .env("GIT_OPTIONAL_LOCKS", "0")
        .args(args)
        .output()?;
    assert!(
        output.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    Ok(output.stdout)
}

fn render_porcelain_v1(report: &rgit_core::StatusReport) -> Result<String> {
    let mut rendered = String::new();
    for row in &report.tracked {
        rendered.push(row.entry.index as char);
        rendered.push(row.entry.worktree as char);
        rendered.push(' ');
        rendered.push_str(std::str::from_utf8(&row.entry.path)?);
        rendered.push('\n');
    }
    for path in &report.untracked {
        rendered.push_str("?? ");
        rendered.push_str(std::str::from_utf8(path)?);
        rendered.push('\n');
    }
    Ok(rendered)
}

fn render_name_status(entries: &[rgit_core::DiffEntry]) -> String {
    entries
        .iter()
        .map(|e| format!("{}\t{}\n", e.code as char, String::from_utf8_lossy(&e.path)))
        .collect()
}

fn build_nested_repo(
    dirs: usize,
    files_per_dir: usize,
    old_mtime: bool,
) -> Result<tempfile::TempDir> {
    let tmp = tempfile::tempdir()?;
    let root = tmp.path();
    git(root, &["init", "-q", "-b", "main"])?;
    git(root, &["config", "rgit.apfsGenCache", "never"])?;
    let past = SystemTime::now() - Duration::from_secs(3600);
    for d in 0..dirs {
        for f in 0..files_per_dir {
            let rel = format!("d{d:02}/sub/f{f:04}.txt");
            let content = format!("dir {d} file {f} content line\n");
            write_file(root, &rel, content.as_bytes())?;
            if old_mtime {
                set_mtime(&root.join(&rel), past)?;
            }
        }
    }
    git(root, &["add", "-A"])?;
    git(root, &["commit", "-q", "-m", "initial"])?;
    Ok(tmp)
}

fn os_overrides(pairs: &[&str]) -> Vec<OsString> {
    pairs.iter().map(OsString::from).collect()
}

// REQ-PERF-810
#[test]
fn parallel_content_mode_status_and_diff_match_sequential_and_c_git() -> Result {
    let tmp = tempfile::tempdir()?;
    let root = tmp.path();
    git(root, &["init", "-q", "-b", "main"])?;
    git(root, &["config", "rgit.apfsGenCache", "never"])?;
    git(root, &["config", "core.autocrlf", "false"])?;

    let past = SystemTime::now() - Duration::from_secs(3600);
    // 12 dirs * 54 files = 648 regular files (>= 512 parallel threshold) plus special cases.
    for d in 0..12usize {
        for f in 0..54usize {
            let rel = format!("pkg{d:02}/src/file_{f:04}.rs");
            let body = format!("pub fn f_{d}_{f}() -> usize {{ {} }}\n", d * 100 + f);
            write_file(root, &rel, body.as_bytes())?;
            set_mtime(&root.join(&rel), past)?;
        }
    }
    // CRLF conversion coverage via .gitattributes (`*.crlf text`).
    write_file(root, ".gitattributes", b"*.crlf text\n")?;
    write_file(root, "pkg01/src/clean.crlf", b"line1\r\nline2\r\n")?;
    write_file(root, "pkg07/src/dirty.crlf", b"before1\r\nbefore2\r\n")?;
    write_file(root, "root_clean.txt", b"root clean\n")?;
    write_file(root, "pkg00/src/will_delete.txt", b"delete me\n")?;
    write_file(root, "pkg10/src/become_dir", b"was file\n")?;

    #[cfg(unix)]
    {
        use std::os::unix::fs::symlink;
        symlink("root_clean.txt", root.join("pkg02/src/sym_clean"))?;
        symlink("root_clean.txt", root.join("pkg03/src/sym_to_file"))?;
        write_file(root, "pkg04/src/file_to_sym", b"regular body\n")?;
    }

    git(root, &["add", "-A"])?;
    git(root, &["commit", "-q", "-m", "large mixed fixture"])?;

    // Apply edits across multiple directories so different parallel workers observe them.
    write_file(
        root,
        "pkg01/src/file_0010.rs",
        b"pub fn f_1_10() -> usize { 99999 }\n",
    )?;
    write_file(
        root,
        "pkg06/src/file_0025.rs",
        b"pub fn f_6_25() -> usize { 88888 }\n",
    )?;
    write_file(
        root,
        "pkg11/src/file_0050.rs",
        b"pub fn f_11_50() -> usize { 77777 }\n",
    )?;
    write_file(root, "pkg07/src/dirty.crlf", b"after1\r\nafter2\r\n")?;
    fs::remove_file(root.join("pkg00/src/will_delete.txt"))?;
    fs::remove_file(root.join("pkg10/src/become_dir"))?;
    fs::create_dir(root.join("pkg10/src/become_dir"))?;
    write_file(root, "pkg05/untracked.tmp", b"u\n")?;
    write_file(root, "pkg08/untracked_dir/nested.tmp", b"n\n")?;

    #[cfg(unix)]
    {
        use std::os::unix::fs::{PermissionsExt, symlink};
        fs::set_permissions(
            root.join("pkg09/src/file_0003.rs"),
            fs::Permissions::from_mode(0o755),
        )?;
        fs::remove_file(root.join("pkg03/src/sym_to_file"))?;
        write_file(root, "pkg03/src/sym_to_file", b"now regular\n")?;
        fs::remove_file(root.join("pkg04/src/file_to_sym"))?;
        symlink("root_clean.txt", root.join("pkg04/src/file_to_sym"))?;
    }

    let expected_status = String::from_utf8(cgit_no_locks(root, &["status", "--porcelain=v1"])?)?;
    let expected_diff = String::from_utf8(cgit_no_locks(root, &["diff", "--name-status"])?)?;
    let expected_head_diff =
        String::from_utf8(cgit_no_locks(root, &["diff", "--name-status", "HEAD"])?)?;

    let repo = Repository::discover(root)?;
    let multi_core = std::thread::available_parallelism().is_ok_and(|n| n.get() > 1);

    // Parallel Content-mode status
    let (par_status, par_status_perf) = measure_status_perf(|| {
        repo.status_report(StatusOptions {
            untracked: UntrackedMode::Normal,
            ..StatusOptions::default()
        })
    });
    let par_status = render_porcelain_v1(&par_status?)?;

    // Sequential Content-mode status
    let (seq_status, seq_status_perf) = measure_status_perf(|| {
        with_sequential_content_checks(|| {
            repo.status_report(StatusOptions {
                untracked: UntrackedMode::Normal,
                ..StatusOptions::default()
            })
        })
    });
    let seq_status = render_porcelain_v1(&seq_status?)?;

    assert_eq!(par_status, seq_status, "parallel vs sequential status");
    assert_eq!(par_status, expected_status, "parallel status vs C Git");
    assert_eq!(seq_status_perf.parallel_content_batches, 0);
    assert_eq!(seq_status_perf.parallel_content_workers, 0);
    if multi_core {
        assert!(
            par_status_perf.parallel_content_batches >= 1
                && par_status_perf.parallel_content_workers >= 1
                && par_status_perf.dir_aligned_partitions >= 1,
            "expected directory-aligned parallel status batch on multi-core host: {par_status_perf:?}"
        );
    }

    // Parallel vs sequential Content-mode diff (IndexToWorktree + patch)
    let (par_diff, par_diff_perf) =
        measure_status_perf(|| repo.diff_selected(DiffSource::IndexToWorktree, &[], true));
    let (par_entries, par_patch) = par_diff?;
    let (seq_diff, seq_diff_perf) = measure_status_perf(|| {
        with_sequential_content_checks(|| {
            repo.diff_selected(DiffSource::IndexToWorktree, &[], true)
        })
    });
    let (seq_entries, seq_patch) = seq_diff?;

    assert_eq!(
        par_entries, seq_entries,
        "parallel vs sequential diff entries"
    );
    assert_eq!(
        par_patch, seq_patch,
        "parallel vs sequential diff patch bytes"
    );
    assert_eq!(
        render_name_status(&par_entries),
        expected_diff,
        "parallel diff vs C Git"
    );
    assert_eq!(seq_diff_perf.parallel_content_workers, 0);
    if multi_core {
        assert!(
            par_diff_perf.parallel_content_batches >= 1
                && par_diff_perf.parallel_content_workers >= 1,
            "expected parallel diff batch on multi-core host: {par_diff_perf:?}"
        );
    }

    // Parallel vs sequential TreeToWorktree (diff HEAD)
    let (par_head, _) =
        repo.diff_selected(DiffSource::TreeToWorktree(BStr::new(b"HEAD")), &[], true)?;
    let (seq_head, _) = with_sequential_content_checks(|| {
        repo.diff_selected(DiffSource::TreeToWorktree(BStr::new(b"HEAD")), &[], true)
    })?;
    assert_eq!(par_head, seq_head);
    assert_eq!(render_name_status(&par_head), expected_head_diff);

    // Below threshold (< 512 files): zero thread spawns.
    let small = build_nested_repo(4, 25, true)?;
    let small_repo = Repository::discover(small.path())?;
    let (small_status, small_perf) = measure_status_perf(|| small_repo.status(UntrackedMode::None));
    assert!(small_status?.is_empty());
    assert_eq!(
        small_perf.parallel_content_batches, 0,
        "must not spawn parallel workers below 512 files: {small_perf:?}"
    );
    assert_eq!(small_perf.parallel_content_workers, 0);
    Ok(())
}

// REQ-PERF-811
#[test]
fn parallel_content_mode_preserves_bounded_dir_opens_and_single_read_reuse() -> Result {
    let dirs = 12usize;
    let files_per_dir = 55usize;
    let total_files = dirs * files_per_dir; // 660 files >= 512 threshold
    let tmp = build_nested_repo(dirs, files_per_dir, true)?;
    let root = tmp.path();
    git(root, &["config", "core.trustctime", "false"])?;

    let repo = Repository::discover(root)?;
    let multi_core = std::thread::available_parallelism().is_ok_and(|n| n.get() > 1);

    for label in ["status-normal", "status-uno", "diff"] {
        let ((res, perf), io) = measure_worktree_io(|| {
            measure_status_perf(|| -> Result {
                match label {
                    "status-normal" => {
                        let report = repo.status_report(StatusOptions {
                            untracked: UntrackedMode::Normal,
                            ..StatusOptions::default()
                        })?;
                        assert!(report.tracked.is_empty());
                        assert!(report.untracked.is_empty());
                    }
                    "status-uno" => {
                        let report = repo.status_report(StatusOptions {
                            untracked: UntrackedMode::None,
                            ..StatusOptions::default()
                        })?;
                        assert!(report.tracked.is_empty());
                    }
                    "diff" => {
                        let entries = repo.diff_entries(false)?;
                        assert!(entries.is_empty());
                    }
                    _ => unreachable!(),
                }
                Ok(())
            })
        });
        res?;

        assert_eq!(
            io.file_reads, total_files,
            "{label}: expected 1 read per regular file across parallel workers, got {io:?}"
        );
        assert!(
            io.file_opens >= total_files && io.file_opens <= total_files + dirs * 5 + 24,
            "{label}: unexpected file_opens {io:?}"
        );
        #[cfg(unix)]
        {
            // Nested 2 levels (dXX and dXX/sub): directory-aligned partitions
            // keep total dir opens O(D), never O(N).
            let max_dir_opens = dirs * 6 + 24;
            assert!(
                io.dir_opens <= max_dir_opens,
                "{label}: dir_opens={:?} exceeded O(D) cap {max_dir_opens}",
                io
            );
            let max_lstats = dirs * 6 + 32;
            assert!(
                io.lstats <= max_lstats,
                "{label}: lstats={:?} exceeded O(D) cap {max_lstats}",
                io
            );
        }
        if multi_core {
            assert!(
                perf.parallel_content_batches == 1 && perf.dir_aligned_partitions >= 1,
                "{label}: expected directory-aligned parallel batch: {perf:?}"
            );
        }
    }

    // ADR-0008 default invariant in parallel mode: a same-size same-mtime edit
    // among 660 files MUST still be detected when rgit.trustStatCache is unset.
    let target = "d07/sub/f0033.txt";
    let original = fs::read(root.join(target))?;
    let mut mutated = original.clone();
    mutated[0] = b'X';
    rewrite_keeping_mtime(&root.join(target), &mutated)?;
    assert_eq!(cgit_no_locks(root, &["diff", "--name-only"])?, b"");

    let diff = repo.diff_entries(false)?;
    assert_eq!(diff.len(), 1);
    assert_eq!(diff[0].path, target.as_bytes());
    assert_eq!(diff[0].code, b'M');
    Ok(())
}

// REQ-PERF-812
#[test]
fn index_bloom_filter_eliminates_untracked_index_probes_with_zero_false_negatives() -> Result {
    let tmp = build_nested_repo(12, 50, true)?; // 600 tracked files
    let root = tmp.path();

    // Add 300 untracked files in tracked directories + 30 untracked directories.
    for d in 0..12usize {
        for u in 0..25usize {
            let rel = format!("d{d:02}/sub/untracked_{u:03}.tmp");
            write_file(root, &rel, b"untracked file\n")?;
        }
    }
    for u in 0..30usize {
        let rel = format!("extra_untracked_{u:02}/nested/item.tmp");
        write_file(root, &rel, b"nested untracked\n")?;
    }

    for ignorecase in [false, true] {
        git(
            root,
            &[
                "config",
                "core.ignoreCase",
                if ignorecase { "true" } else { "false" },
            ],
        )?;
        let expected_all =
            String::from_utf8(cgit_no_locks(root, &["status", "--porcelain=v1", "-uall"])?)?;
        let expected_normal = String::from_utf8(cgit_no_locks(
            root,
            &["status", "--porcelain=v1", "-unormal"],
        )?)?;

        let repo = Repository::discover(root)?;

        // 1. UntrackedMode::All probes every file in the worktree (600 tracked + 330 untracked).
        let (report_all, perf_all) = measure_status_perf(|| {
            repo.status_report(StatusOptions {
                ignore_case: Some(ignorecase),
                untracked: UntrackedMode::All,
                ..StatusOptions::default()
            })
        });
        let report_all = report_all?;
        assert_eq!(
            render_porcelain_v1(&report_all)?,
            expected_all,
            "status -uall parity failed (ignorecase={ignorecase})"
        );
        assert_eq!(report_all.untracked.len(), 330);
        assert_eq!(
            perf_all.index_path_probes,
            perf_all.bloom_path_queries - perf_all.bloom_path_negatives,
            "every Bloom miss must skip IndexView probe: {perf_all:?}"
        );
        // At ~10 bits/entry (2 probes), >90% of the 330 untracked files miss in Bloom;
        // require >= 260 (>78%) deterministically eliminated without probing IndexView.
        assert!(
            perf_all.bloom_path_negatives >= 260,
            "Bloom filter failed to eliminate untracked path probes (ignorecase={ignorecase}): {perf_all:?}"
        );

        // 2. UntrackedMode::Normal also probes tracked directories via dir_bloom.
        let (report_normal, perf_normal) = measure_status_perf(|| {
            repo.status_report(StatusOptions {
                ignore_case: Some(ignorecase),
                untracked: UntrackedMode::Normal,
                ..StatusOptions::default()
            })
        });
        let report_normal = report_normal?;
        assert_eq!(
            render_porcelain_v1(&report_normal)?,
            expected_normal,
            "status -unormal parity failed (ignorecase={ignorecase})"
        );
        assert_eq!(
            perf_normal.index_dir_probes,
            perf_normal.bloom_dir_queries - perf_normal.bloom_dir_negatives,
            "every dir Bloom miss must skip IndexView prefix probe: {perf_normal:?}"
        );
        assert!(
            perf_normal.bloom_dir_negatives >= 20,
            "dir Bloom filter failed to eliminate untracked dir probes (ignorecase={ignorecase}): {perf_normal:?}"
        );
    }
    Ok(())
}

// REQ-PERF-813
#[test]
fn config_overrides_enable_trust_stat_cache_for_status_diff_and_add() -> Result {
    let dirs = 8usize;
    let files_per_dir = 8usize;
    let total_files = dirs * files_per_dir; // 64 files
    let tmp = build_nested_repo(dirs, files_per_dir, true)?;
    let root = tmp.path();

    for explicit_false in [false, true] {
        if explicit_false {
            git(root, &["config", "rgit.trustStatCache", "false"])?;
        }
        let repo = Repository::discover(root)?;

        // Default (unset or explicit false in .git/config) stays in ADR-0008 Content mode.
        let (status_default, c_status_default) =
            measure_worktree_io(|| repo.status(UntrackedMode::None));
        assert!(status_default?.is_empty());
        assert_eq!(c_status_default.file_reads, total_files);

        let (diff_default, c_diff_default) = measure_worktree_io(|| repo.diff_entries(false));
        assert!(diff_default?.is_empty());
        assert_eq!(c_diff_default.file_reads, total_files);

        let (add_default, c_add_default) = measure_worktree_io(|| {
            repo.add_with_options(
                &[],
                AddOptions {
                    update: true,
                    ..AddOptions::default()
                },
            )
        });
        let _ = add_default?;
        assert!(
            c_add_default.file_opens >= total_files,
            "default Content-mode add -u must open all tracked files: {c_add_default:?}"
        );

        // `-c rgit.trustStatCache=true` and valueless `-c rgit.trustStatCache`
        // override `.git/config` for status, diff, and add -u -> skip clean reads!
        for flag in ["rgit.trustStatCache=true", "rgit.trustStatCache"] {
            let overrides = os_overrides(&[flag]);
            let (status_fast, c_status_fast) = measure_worktree_io(|| {
                with_config_overrides(&overrides, || repo.status(UntrackedMode::None))?
            });
            assert!(status_fast?.is_empty());
            assert_eq!(
                c_status_fast.file_reads, 0,
                "explicit_false={explicit_false}, flag={flag}: status should skip clean reads: {c_status_fast:?}"
            );

            let (diff_fast, c_diff_fast) = measure_worktree_io(|| {
                with_config_overrides(&overrides, || repo.diff_entries(false))?
            });
            assert!(diff_fast?.is_empty());
            assert_eq!(
                c_diff_fast.file_reads, 0,
                "explicit_false={explicit_false}, flag={flag}: diff should skip clean reads: {c_diff_fast:?}"
            );

            let (add_fast, c_add_fast) = measure_worktree_io(|| {
                with_config_overrides(&overrides, || {
                    repo.add_with_options(
                        &[],
                        AddOptions {
                            update: true,
                            ..AddOptions::default()
                        },
                    )
                })?
            });
            let _ = add_fast?;
            assert!(
                c_add_fast.file_opens + total_files <= c_add_default.file_opens,
                "explicit_false={explicit_false}, flag={flag}: add -u should skip clean file opens (fast={c_add_fast:?}, default={c_add_default:?})"
            );
        }
    }

    // Dirty edit is still detected and read (exactly 1 file read) under `-c rgit.trustStatCache=true`.
    let dirty_rel = "d03/sub/f0004.txt";
    write_file(root, dirty_rel, b"updated via edit\n")?;
    let repo = Repository::discover(root)?;
    let overrides = os_overrides(&["rgit.trustStatCache=true"]);
    let (dirty_diff, c_dirty_diff) =
        measure_worktree_io(|| with_config_overrides(&overrides, || repo.diff_entries(false))?);
    let dirty_diff = dirty_diff?;
    assert_eq!(dirty_diff.len(), 1);
    assert_eq!(dirty_diff[0].path, dirty_rel.as_bytes());
    assert_eq!(dirty_diff[0].code, b'M');
    assert_eq!(c_dirty_diff.file_reads, 1);

    // `-c core.fileMode=false` overrides repo config on Unix.
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode_rel = "d01/sub/f0001.txt";
        fs::set_permissions(root.join(mode_rel), fs::Permissions::from_mode(0o755))?;
        let without = repo.diff_entries(false)?;
        assert!(without.iter().any(|e| e.path == mode_rel.as_bytes()));

        let mode_off = os_overrides(&["core.fileMode=false"]);
        let with_off = with_config_overrides(&mode_off, || repo.diff_entries(false))??;
        assert!(
            !with_off.iter().any(|e| e.path == mode_rel.as_bytes()),
            "-c core.fileMode=false must suppress mode-only diff: {with_off:?}"
        );
    }
    Ok(())
}

// REQ-PERF-814
#[test]
fn repeated_config_overrides_follow_last_wins_and_case_insensitive_precedence() -> Result {
    let dirs = 8usize;
    let files_per_dir = 8usize;
    let total_files = dirs * files_per_dir;
    let tmp = build_nested_repo(dirs, files_per_dir, true)?;
    let root = tmp.path();
    let repo = Repository::discover(root)?;

    // 1. `-c rgit.trustStatCache=true -c rgit.truststatcache=false` -> stays Content mode!
    let back_to_content = os_overrides(&["rgit.trustStatCache=true", "rgit.truststatcache=false"]);
    let (status, c_status) = measure_worktree_io(|| {
        with_config_overrides(&back_to_content, || repo.status(UntrackedMode::None))?
    });
    assert!(status?.is_empty());
    assert_eq!(
        c_status.file_reads, total_files,
        "last-wins false override must stay in Content mode: {c_status:?}"
    );
    let (diff, c_diff) = measure_worktree_io(|| {
        with_config_overrides(&back_to_content, || repo.diff_entries(false))?
    });
    assert!(diff?.is_empty());
    assert_eq!(c_diff.file_reads, total_files);

    // 2. `-c RGIT.TRUSTSTATCACHE=false -c rgit.TrustStatCache=true` -> StatCache mode!
    let back_to_stat = os_overrides(&["RGIT.TRUSTSTATCACHE=false", "rgit.TrustStatCache=true"]);
    let (status_fast, c_status_fast) = measure_worktree_io(|| {
        with_config_overrides(&back_to_stat, || repo.status(UntrackedMode::None))?
    });
    assert!(status_fast?.is_empty());
    assert_eq!(
        c_status_fast.file_reads, 0,
        "last-wins true override must enable StatCache mode: {c_status_fast:?}"
    );

    // 3. `.git/config` has `true`, CLI override `-c rgit.truststatcache=false` forces Content mode.
    git(root, &["config", "rgit.trustStatCache", "true"])?;
    let repo_true = Repository::discover(root)?;
    let (_, c_repo_true) = measure_worktree_io(|| repo_true.status(UntrackedMode::None));
    assert_eq!(c_repo_true.file_reads, 0);

    let force_false = os_overrides(&["rgit.truststatcache=false"]);
    let (status_forced, c_forced) = measure_worktree_io(|| {
        with_config_overrides(&force_false, || repo_true.status(UntrackedMode::None))?
    });
    assert!(status_forced?.is_empty());
    assert_eq!(
        c_forced.file_reads, total_files,
        "-c rgit.truststatcache=false must override .git/config=true: {c_forced:?}"
    );

    // 4. After scope exits, `.git/config` (`true`) applies again.
    let (_, c_restored) = measure_worktree_io(|| repo_true.status(UntrackedMode::None));
    assert_eq!(c_restored.file_reads, 0);

    // 5. Invalid boolean value in `-c` propagates an error instead of falling back.
    let invalid = os_overrides(&["rgit.trustStatCache=not-a-bool"]);
    let err = with_config_overrides(&invalid, || repo_true.config_bool("rgit.trustStatCache"))?;
    assert!(err.is_err(), "invalid boolean override must error");
    Ok(())
}

#[test]
fn orca_parallel_stat_and_content_fallback_match_git() -> Result {
    let tmp = build_nested_repo(16, 40, true)?;
    let root = tmp.path();
    git(root, &["config", "rgit.trustStatCache", "true"])?;
    fs::write(root.join("d05/sub/f0031.txt"), "changed\n")?;
    fs::remove_file(root.join("d12/sub/f0007.txt"))?;
    let repo = Repository::discover(root)?;
    let (status, stats) = measure_status_perf(|| repo.status_report(StatusOptions::default()));
    assert_eq!(
        render_porcelain_v1(&status?)?.as_bytes(),
        cgit_no_locks(root, &["status", "--porcelain=v1"])?
    );
    let (diff, checks) =
        measure_status_perf(|| repo.diff_selected(DiffSource::IndexToWorktree, &[], true));
    assert_eq!(
        render_name_status(&diff?.0).as_bytes(),
        cgit_no_locks(root, &["diff", "--name-status"])?
    );
    if std::thread::available_parallelism().is_ok_and(|n| n.get() > 1) {
        assert_eq!(stats.parallel_stat_batches, 1);
        assert_eq!(checks.parallel_stat_batches, 1);
    }
    Ok(())
}
