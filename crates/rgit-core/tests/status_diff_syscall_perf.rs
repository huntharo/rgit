//! Deterministic syscall/operation counter and C Git parity tests for `status`
//! and `diff` worktree inspection (PWR-756, REQ-PERF-780..784).

#[cfg(unix)]
use std::collections::BTreeMap;
use std::fs::{self, File, FileTimes};
use std::path::Path;
use std::time::{Duration, SystemTime};

use rgit_core::diff_plumbing::measure_worktree_io;
use rgit_core::{BStr, DiffSource, Repository, StatusOptions, UntrackedMode};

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

fn build_nested_repo(
    dirs: usize,
    files_per_dir: usize,
    old_mtime: bool,
) -> Result<tempfile::TempDir> {
    let tmp = tempfile::tempdir()?;
    let root = tmp.path();
    git(root, &["init", "-q", "-b", "main"])?;
    // Disable APFS generation sidecar so macOS exercises the content
    // verification and stat-cache paths deterministically.
    git(root, &["config", "rgit.apfsGenCache", "never"])?;
    let past = SystemTime::now() - Duration::from_secs(3600);
    for d in 0..dirs {
        for f in 0..files_per_dir {
            let rel = format!("d{d:02}/sub/f{f:04}.txt");
            let content = format!("dir {d} file {f} payload line\n");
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

// REQ-PERF-780
#[test]
fn racy_status_and_diff_reuse_dirs_and_avoid_per_file_lstats() -> Result {
    for (dirs, files_per_dir) in [(8, 8), (8, 40)] {
        let total_files = dirs * files_per_dir;
        let tmp = build_nested_repo(dirs, files_per_dir, true)?;
        set_mtime(
            &tmp.path().join(".git/index"),
            SystemTime::UNIX_EPOCH + Duration::from_secs(1),
        )?;
        let repo = Repository::discover(tmp.path())?;

        // 1. status --porcelain (default UntrackedMode::Normal)
        let (status_normal, c_status_normal) = measure_worktree_io(|| {
            repo.status_report(StatusOptions {
                untracked: UntrackedMode::Normal,
                ..StatusOptions::default()
            })
        });
        let status_normal = status_normal?;
        assert!(status_normal.tracked.is_empty());
        assert!(status_normal.untracked.is_empty());

        // 2. status -uno (UntrackedMode::None)
        let (status_uno, c_status_uno) = measure_worktree_io(|| {
            repo.status_report(StatusOptions {
                untracked: UntrackedMode::None,
                ..StatusOptions::default()
            })
        });
        let status_uno = status_uno?;
        assert!(status_uno.tracked.is_empty());

        // 3. diff (IndexToWorktree)
        let (diff_entries, c_diff) = measure_worktree_io(|| repo.diff_entries(false));
        assert!(diff_entries?.is_empty());

        // 4. diff-files (plumbing)
        let (plumbing, c_plumbing) = measure_worktree_io(|| repo.diff_files(&[]));
        assert!(plumbing?.is_empty());

        // All rows are racy. Each command must read all tracked files
        // in exactly 1 read() call per regular file (not 2).
        for (label, counts) in [
            ("status-normal", c_status_normal),
            ("status-uno", c_status_uno),
            ("diff", c_diff),
            ("diff-files", c_plumbing),
        ] {
            assert_eq!(
                counts.file_reads, total_files,
                "{label} ({total_files} files): expected 1 read per regular file, got {counts:?}"
            );
            assert!(
                counts.file_opens >= total_files && counts.file_opens <= total_files + 48,
                "{label} ({total_files} files): unexpected file_opens {counts:?}"
            );
            #[cfg(unix)]
            {
                // Directory opens scale with O(dirs) (nested 2 levels = 2*dirs;
                // parallel workers + walk + metadata stay tightly bounded), NOT O(files).
                let max_dir_opens = dirs * 8 + 24;
                assert!(
                    counts.dir_opens <= max_dir_opens,
                    "{label} ({total_files} files, {dirs} dirs): dir_opens={:?} exceeded O(dirs) cap {max_dir_opens}",
                    counts
                );
                // No per-file pre-open lstat and no per-file DirCache re-lstat!
                // Only O(dirs) metadata probes + small constant Git-dir checks.
                let max_lstats = dirs * 6 + 32;
                assert!(
                    counts.lstats <= max_lstats,
                    "{label} ({total_files} files, {dirs} dirs): lstats={:?} exceeded O(dirs) cap {max_lstats}",
                    counts
                );
            }
        }
    }
    Ok(())
}

// REQ-PERF-781
#[test]
fn regular_file_reads_complete_in_single_read_and_handle_empty_and_large() -> Result {
    let tmp = tempfile::tempdir()?;
    let root = tmp.path();
    git(root, &["init", "-q", "-b", "main"])?;
    git(root, &["config", "rgit.apfsGenCache", "never"])?;

    write_file(root, "a/empty.txt", b"")?;
    write_file(root, "a/one.txt", b"x")?;
    write_file(
        root,
        "b/medium.txt",
        &b"line of data 0123456789\n".repeat(1500),
    )?;
    write_file(root, "b/large.txt", &vec![b'z'; 200 * 1024])?;
    git(root, &["add", "-A"])?;
    git(root, &["commit", "-q", "-m", "sizes"])?;
    set_mtime(
        &root.join(".git/index"),
        SystemTime::UNIX_EPOCH + Duration::from_secs(1),
    )?;

    let repo = Repository::discover(root)?;
    let (status, c_status) = measure_worktree_io(|| repo.status(UntrackedMode::None));
    assert!(status?.is_empty());
    assert_eq!(c_status.file_reads, 4, "status counts: {c_status:?}");

    let (diff, c_diff) = measure_worktree_io(|| repo.diff_entries(false));
    assert!(diff?.is_empty());
    assert_eq!(c_diff.file_reads, 4, "diff counts: {c_diff:?}");

    // Modify the empty file and large file and confirm both are detected in 1 read each.
    write_file(root, "a/empty.txt", b"now non-empty\n")?;
    write_file(root, "b/large.txt", &vec![b'y'; 200 * 1024])?;
    let (diff, c_diff_dirty) = measure_worktree_io(|| repo.diff_entries(false));
    let diff = diff?;
    assert_eq!(diff.len(), 2);
    assert_eq!(diff[0].path, b"a/empty.txt");
    assert_eq!(diff[1].path, b"b/large.txt");
    assert_eq!(
        c_diff_dirty.file_reads, 4,
        "dirty diff counts: {c_diff_dirty:?}"
    );
    Ok(())
}

// REQ-PERF-782
#[test]
fn diff_stat_cache_skips_clean_reads_and_detects_dirty_racy_and_mode_changes() -> Result {
    let tmp = build_nested_repo(8, 8, true)?;
    let root = tmp.path();

    // 1. Clean repo: 0 worktree content reads!
    let repo = Repository::discover(root)?;
    let (entries, counts) = measure_worktree_io(|| repo.diff_entries(false));
    assert!(entries?.is_empty());
    assert_eq!(
        counts.file_reads, 0,
        "clean diff must skip reading files: {counts:?}"
    );
    #[cfg(unix)]
    assert!(
        counts.dir_opens <= 8 * 4 + 8,
        "dir_opens should stay O(dirs): {counts:?}"
    );

    // 2. TreeToWorktree (diff HEAD) on clean repo: also 0 worktree reads!
    let (head_diff, head_counts) = measure_worktree_io(|| {
        repo.diff_selected(DiffSource::TreeToWorktree(BStr::new(b"HEAD")), &[], false)
    });
    assert!(head_diff?.0.is_empty());
    assert_eq!(
        head_counts.file_reads, 0,
        "clean diff HEAD must skip reading files: {head_counts:?}"
    );

    // 3. Modify 2 files: only those 2 files are read and reported.
    write_file(root, "d01/sub/f0002.txt", b"modified content two\n")?;
    write_file(root, "d05/sub/f0007.txt", b"modified content seven\n")?;
    let (entries, dirty_counts) = measure_worktree_io(|| repo.diff_entries(false));
    let entries = entries?;
    let paths: Vec<&[u8]> = entries.iter().map(|e| e.path.as_slice()).collect();
    assert_eq!(
        paths,
        vec![b"d01/sub/f0002.txt".as_slice(), b"d05/sub/f0007.txt"]
    );
    assert_eq!(
        dirty_counts.file_reads, 2,
        "only the 2 modified files should be read: {dirty_counts:?}"
    );

    // 4. Staged edit + clean worktree: diff HEAD reports it without reading worktree!
    git(root, &["add", "d01/sub/f0002.txt", "d05/sub/f0007.txt"])?;
    let past = SystemTime::now() - Duration::from_secs(3600);
    set_mtime(&root.join("d01/sub/f0002.txt"), past)?;
    set_mtime(&root.join("d05/sub/f0007.txt"), past)?;
    git(root, &["update-index", "--refresh"])?;
    let repo = Repository::discover(root)?;
    let (head_diff, staged_counts) = measure_worktree_io(|| {
        repo.diff_selected(DiffSource::TreeToWorktree(BStr::new(b"HEAD")), &[], true)
    });
    let (head_entries, head_patch) = head_diff?;
    assert_eq!(head_entries.len(), 2);
    assert!(head_patch.windows(20).any(|w| w == b"modified content two"));
    assert_eq!(
        staged_counts.file_reads, 0,
        "staged clean worktree files should not be read in diff HEAD: {staged_counts:?}"
    );

    // 5. Racily clean entry (mtime >= index mtime, same size, core.trustctime=false)
    //    MUST still be read and detected!
    git(root, &["config", "core.trustctime", "false"])?;
    let future = SystemTime::now() + Duration::from_secs(3600);
    let racy_rel = "d02/sub/f0003.txt";
    write_file(root, racy_rel, b"aaaa\n")?;
    set_mtime(&root.join(racy_rel), future)?;
    git(root, &["add", racy_rel])?;
    git(root, &["commit", "-q", "-m", "racy baseline"])?;
    rewrite_keeping_mtime(&root.join(racy_rel), b"bbbb\n")?;
    let repo = Repository::discover(root)?;
    let (racy_entries, racy_counts) = measure_worktree_io(|| repo.diff_entries(false));
    let racy_entries = racy_entries?;
    assert_eq!(racy_entries.len(), 1);
    assert_eq!(racy_entries[0].path, racy_rel.as_bytes());
    assert_eq!(racy_entries[0].code, b'M');
    assert_eq!(
        racy_counts.file_reads, 1,
        "only the racily clean file should be read: {racy_counts:?}"
    );

    // 6. Mode change, symlink replacement, and deletion are detected.
    #[cfg(unix)]
    {
        use std::os::unix::fs::{PermissionsExt, symlink};

        let chmod_rel = "d03/sub/f0001.txt";
        let sym_rel = "d04/sub/f0002.txt";
        let del_rel = "d06/sub/f0000.txt";
        fs::set_permissions(root.join(chmod_rel), fs::Permissions::from_mode(0o755))?;
        fs::remove_file(root.join(sym_rel))?;
        symlink("target", root.join(sym_rel))?;
        fs::remove_file(root.join(del_rel))?;

        let (entries, _) = measure_worktree_io(|| repo.diff_entries(false));
        let by_path: BTreeMap<Vec<u8>, u8> =
            entries?.into_iter().map(|e| (e.path, e.code)).collect();
        assert_eq!(by_path.get(chmod_rel.as_bytes()), Some(&b'M'));
        assert_eq!(by_path.get(sym_rel.as_bytes()), Some(&b'T'));
        assert_eq!(by_path.get(del_rel.as_bytes()), Some(&b'D'));
    }
    Ok(())
}

// REQ-PERF-783
#[test]
fn stat_matches_and_mismatches_preserve_anchored_symlink_boundaries() -> Result {
    let tmp = tempfile::tempdir()?;
    let root = tmp.path();
    git(root, &["init", "-q", "-b", "main"])?;
    git(root, &["config", "rgit.apfsGenCache", "never"])?;
    git(root, &["config", "core.trustctime", "false"])?;

    let past = SystemTime::now() - Duration::from_secs(3600);
    write_file(root, "dir/file.txt", b"aaaa\n")?;
    write_file(root, "other.txt", b"other\n")?;
    set_mtime(&root.join("dir/file.txt"), past)?;
    set_mtime(&root.join("other.txt"), past)?;
    git(root, &["add", "-A"])?;
    git(root, &["commit", "-q", "-m", "base"])?;

    // With ctime ignored, a same-size rewrite with restored mtime matches Git.
    rewrite_keeping_mtime(&root.join("dir/file.txt"), b"bbbb\n")?;
    assert_eq!(cgit_no_locks(root, &["diff", "--name-only"])?, b"");
    let repo = Repository::discover(root)?;
    let (status, counts) = measure_worktree_io(|| repo.status(UntrackedMode::None));
    assert!(status?.is_empty());
    assert_eq!(counts.file_reads, 0);
    let (diff, counts) = measure_worktree_io(|| repo.diff_entries(false));
    assert!(diff?.is_empty());
    assert_eq!(counts.file_reads, 0);

    // A size mismatch still forces verification of just the edited file.
    write_file(root, "dir/file.txt", b"longer\n")?;
    set_mtime(&root.join("dir/file.txt"), past)?;
    let (status, counts) = measure_worktree_io(|| repo.status(UntrackedMode::None));
    let status = status?;
    assert_eq!(status.len(), 1);
    assert_eq!(status[0].path, b"dir/file.txt");
    assert_eq!(status[0].worktree, b'M');
    assert_eq!(counts.file_reads, 1);
    let (diff, counts) = measure_worktree_io(|| repo.diff_entries(false));
    let diff = diff?;
    assert_eq!(diff.len(), 1);
    assert_eq!(diff[0].path, b"dir/file.txt");
    assert_eq!(diff[0].code, b'M');
    assert_eq!(counts.file_reads, 1);

    // Anchored boundary checks (ADR-0004): symlinked tracked parent and FIFO leaf
    // must still be refused explicitly without following or blocking.
    #[cfg(unix)]
    {
        use std::os::unix::fs::symlink;

        let outside = tempfile::tempdir()?;
        fs::write(outside.path().join("file.txt"), b"outside\n")?;
        fs::rename(root.join("dir"), root.join("moved-dir"))?;
        symlink(outside.path(), root.join("dir"))?;

        let repo = Repository::discover(root)?;
        let Err(status_err) = repo.status(UntrackedMode::None) else {
            panic!("symlinked parent must fail status");
        };
        assert!(
            status_err.to_string().contains("symlinked tracked parent"),
            "unexpected status error: {status_err}"
        );
        let Err(diff_err) = repo.diff_entries(false) else {
            panic!("symlinked parent must fail diff");
        };
        assert!(
            diff_err.to_string().contains("symlinked tracked parent"),
            "unexpected diff error: {diff_err}"
        );

        // Restore real dir and replace leaf with a FIFO (must not block).
        fs::remove_file(root.join("dir"))?;
        fs::rename(root.join("moved-dir"), root.join("dir"))?;
        fs::remove_file(root.join("dir/file.txt"))?;
        let mkfifo = std::process::Command::new("mkfifo")
            .arg(root.join("dir/file.txt"))
            .status()?;
        assert!(mkfifo.success());

        let repo = Repository::discover(root)?;
        let Err(diff_err) = repo.diff_entries(false) else {
            panic!("FIFO leaf must fail diff");
        };
        assert!(
            diff_err
                .to_string()
                .contains("special tracked worktree file"),
            "unexpected FIFO diff error: {diff_err}"
        );
        let Err(status_err) = repo.status(UntrackedMode::None) else {
            panic!("FIFO leaf must fail status");
        };
        assert!(
            status_err
                .to_string()
                .contains("special tracked worktree file"),
            "unexpected FIFO status error: {status_err}"
        );
    }
    Ok(())
}

// REQ-PERF-784
#[test]
fn status_and_diff_match_c_git_across_clean_dirty_symlink_mode_racy_and_subdirs() -> Result {
    let tmp = tempfile::tempdir()?;
    let root = tmp.path();
    git(root, &["init", "-q", "-b", "main"])?;
    git(root, &["config", "rgit.apfsGenCache", "never"])?;

    let past = SystemTime::now() - Duration::from_secs(3600);
    for d in 0..4 {
        for f in 0..8 {
            let rel = format!("pkg{d}/src/file_{f:02}.rs");
            write_file(root, &rel, format!("fn f_{d}_{f}() {{}}\n").as_bytes())?;
            set_mtime(&root.join(&rel), past)?;
        }
    }
    write_file(root, "root_clean.txt", b"clean\n")?;
    set_mtime(&root.join("root_clean.txt"), past)?;
    write_file(root, "root_empty.txt", b"")?;
    set_mtime(&root.join("root_empty.txt"), past)?;
    write_file(root, "pkg0/src/will_delete.txt", b"gone\n")?;
    set_mtime(&root.join("pkg0/src/will_delete.txt"), past)?;
    write_file(root, "pkg1/src/become_dir", b"file\n")?;
    set_mtime(&root.join("pkg1/src/become_dir"), past)?;
    write_file(root, "pkg2/src/racy.txt", b"old-racy\n")?;
    set_mtime(
        &root.join("pkg2/src/racy.txt"),
        SystemTime::now() + Duration::from_secs(3600),
    )?;

    #[cfg(unix)]
    {
        use std::os::unix::fs::symlink;
        symlink("root_clean.txt", root.join("sym_clean"))?;
        symlink("root_clean.txt", root.join("pkg0/sym_edit"))?;
        symlink("root_clean.txt", root.join("pkg1/sym_to_file"))?;
        write_file(root, "pkg2/file_to_sym", b"regular\n")?;
        set_mtime(&root.join("pkg2/file_to_sym"), past)?;
    }

    git(root, &["add", "-A"])?;
    git(root, &["commit", "-q", "-m", "rich fixture"])?;

    // Apply edits of every category.
    write_file(
        root,
        "pkg0/src/file_03.rs",
        b"fn f_0_3() { /* edited */ }\n",
    )?;
    fs::remove_file(root.join("pkg0/src/will_delete.txt"))?;
    fs::remove_file(root.join("pkg1/src/become_dir"))?;
    fs::create_dir(root.join("pkg1/src/become_dir"))?;
    rewrite_keeping_mtime(&root.join("pkg2/src/racy.txt"), b"new-racy\n")?;
    write_file(root, "pkg3/untracked.txt", b"u\n")?;
    write_file(root, "pkg3/untracked_dir/nested.txt", b"nested\n")?;

    #[cfg(unix)]
    {
        use std::os::unix::fs::{PermissionsExt, symlink};
        fs::set_permissions(
            root.join("pkg3/src/file_01.rs"),
            fs::Permissions::from_mode(0o755),
        )?;
        fs::remove_file(root.join("pkg0/sym_edit"))?;
        symlink("root_empty.txt", root.join("pkg0/sym_edit"))?;
        fs::remove_file(root.join("pkg1/sym_to_file"))?;
        write_file(root, "pkg1/sym_to_file", b"now regular\n")?;
        fs::remove_file(root.join("pkg2/file_to_sym"))?;
        symlink("root_clean.txt", root.join("pkg2/file_to_sym"))?;
    }

    // Parse C Git's porcelain v1 status and name-status diffs.
    let expected_status = String::from_utf8(cgit_no_locks(root, &["status", "--porcelain=v1"])?)?;
    let expected_diff = String::from_utf8(cgit_no_locks(root, &["diff", "--name-status"])?)?;
    let expected_head_diff =
        String::from_utf8(cgit_no_locks(root, &["diff", "--name-status", "HEAD"])?)?;

    for check_stat in ["default", "minimal"] {
        git(root, &["config", "core.checkStat", check_stat])?;
        let repo = Repository::discover(root)?;

        let report = repo.status_report(StatusOptions {
            untracked: UntrackedMode::Normal,
            ..StatusOptions::default()
        })?;
        let mut rendered_status = String::new();
        for row in &report.tracked {
            rendered_status.push(row.entry.index as char);
            rendered_status.push(row.entry.worktree as char);
            rendered_status.push(' ');
            rendered_status.push_str(std::str::from_utf8(&row.entry.path)?);
            rendered_status.push('\n');
        }
        for path in &report.untracked {
            rendered_status.push_str("?? ");
            rendered_status.push_str(std::str::from_utf8(path)?);
            rendered_status.push('\n');
        }
        assert_eq!(
            rendered_status, expected_status,
            "status mismatch (checkStat={check_stat})"
        );

        let diff_entries = repo.diff_entries(false)?;
        let rendered_diff: String = diff_entries
            .iter()
            .map(|e| format!("{}\t{}\n", e.code as char, String::from_utf8_lossy(&e.path)))
            .collect();
        assert_eq!(
            rendered_diff, expected_diff,
            "diff mismatch (checkStat={check_stat})"
        );

        let (head_entries, _) =
            repo.diff_selected(DiffSource::TreeToWorktree(BStr::new(b"HEAD")), &[], false)?;
        let rendered_head_diff: String = head_entries
            .iter()
            .map(|e| format!("{}\t{}\n", e.code as char, String::from_utf8_lossy(&e.path)))
            .collect();
        assert_eq!(
            rendered_head_diff, expected_head_diff,
            "diff HEAD mismatch (checkStat={check_stat})"
        );
    }
    Ok(())
}

#[cfg(target_os = "macos")]
#[test]
fn clean_stat_plan_skips_attributes_and_leaf_opens() -> Result {
    use std::os::fd::AsFd;
    let tmp = build_nested_repo(16, 40, true)?;
    let root = tmp.path();
    if !rgit_fs_macos::is_apfs(File::open(root)?.as_fd())? {
        eprintln!("SKIP: live generation guard requires APFS");
        return Ok(());
    }
    for setting in ["auto", "off"] {
        git(root, &["config", "rgit.apfsGenCache", setting])?;
        let repo = Repository::discover(root)?;
        for status in [false, true] {
            let inspect = |paths: &[Vec<u8>]| -> Result {
                if status {
                    assert!(
                        repo.status_report_paths(
                            StatusOptions {
                                untracked: UntrackedMode::None,
                                ..Default::default()
                            },
                            paths
                        )?
                        .tracked
                        .is_empty()
                    );
                } else {
                    assert!(
                        repo.diff_selected(DiffSource::IndexToWorktree, paths, false)?
                            .0
                            .is_empty()
                    );
                }
                Ok(())
            };
            // The IO scope counts repository metadata too. Compare with
            // the same command selecting no tracked leaves.
            let (result, fixed) = measure_worktree_io(|| inspect(&[b"absent".to_vec()]));
            result?;
            let ((result, perf), io) =
                measure_worktree_io(|| rgit_core::measure_status_perf(|| inspect(&[])));
            result?;
            assert_eq!(perf.attribute_lookups, 0, "{setting}: {perf:?}");
            assert_eq!(io.file_reads, 0, "{setting}: {io:?}");
            assert_eq!(io.file_opens, fixed.file_opens, "{setting}: {io:?}");
        }
    }
    Ok(())
}

#[test]
fn cached_diff_skips_shared_index_ranges() -> Result {
    for width in [10, 100] {
        let tmp = build_nested_repo(width, 1, true)?;
        let root = tmp.path();
        let repo = Repository::discover(root)?;
        for staged in [false, true] {
            if staged {
                write_file(root, "d01/sub/f0000.txt", b"changed\n")?;
                git(root, &["add", "d01"])?;
            }
            for source in [
                DiffSource::HeadToIndex,
                DiffSource::TreeToIndex(BStr::new(b"HEAD")),
            ] {
                let (diff, perf) =
                    rgit_core::measure_status_perf(|| repo.diff_selected(source, &[], false));
                let rows = diff?.0;
                assert_eq!(rows.len(), usize::from(staged));
                if staged {
                    assert_eq!(rows[0].path, b"d01/sub/f0000.txt");
                }
                assert_eq!(
                    perf.tree_reads,
                    if staged { 3 } else { 0 },
                    "{width}: {perf:?}"
                );
            }
        }
    }
    Ok(())
}

#[test]
fn tree_diff_reads_only_changed_and_selected_ancestors() -> Result {
    for width in [10, 100] {
        let tmp = build_nested_repo(width, 1, true)?;
        let root = tmp.path();
        for d in ["d01", "d02"] {
            write_file(root, &format!("{d}/sub/f0000.txt"), b"changed\n")?;
        }
        git(root, &["commit", "-qam", "two changes"])?;
        let repo = Repository::discover(root)?;
        let (left, right) = (BStr::new(b"HEAD~1"), BStr::new(b"HEAD"));
        for source in [
            DiffSource::Trees(left, right),
            DiffSource::TreesById(repo.resolve(left)?, repo.resolve(right)?),
        ] {
            for (paths, count, reads) in [
                // Both changed `sub` trees are alike, so each is read once.
                (vec![], 2, 8),
                (vec![b"d01".to_vec()], 1, 6),
                (vec![b"d03".to_vec()], 0, 2),
            ] {
                let (diff, perf) =
                    rgit_core::measure_status_perf(|| repo.diff_selected(source, &paths, false));
                assert_eq!(diff?.0.len(), count);
                assert_eq!(perf.tree_reads, reads, "{width}: {perf:?}");
            }
        }
    }
    Ok(())
}
