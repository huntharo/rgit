//! Wave 24 Lane 2 (`PWR-1329`) deterministic scaling, syscall work-count, and
//! correctness regression coverage for parallel status `lstat`/walk refresh,
//! Linux leaf-directory LRU caching, clean/dirty `diff --stat`, and distant
//! incremental checkout.
use crate::common::{Result, fsck, git};
use rgit_core::{
    DiffSource, Repository, StatusOptions, UntrackedMode,
    diff_plumbing::measure_worktree_io,
    log_show::HistoryDiff,
    measure_status_perf,
    write::{CheckoutOptions, LocalRepository, SwitchTarget},
};
use std::{
    fs,
    path::Path,
    time::{Duration, SystemTime},
};

fn settle_index_future(root: &Path) -> Result {
    fs::File::options()
        .write(true)
        .open(root.join(".git/index"))?
        .set_modified(SystemTime::now() + Duration::from_secs(5))?;
    Ok(())
}

/// Build a winget-shaped 4-level deep tree:
/// `manifests/a/Auth{i}/Pkg{i}/1.0.0/{a,b,c}.yaml`.
/// Pure intermediate dirs (`manifests`, `manifests/a`, `Auth{i}`, `Pkg{i}`)
/// hold zero direct tracked files.
fn build_winget_tree(leaf_dirs: usize, hash: &str) -> Result<tempfile::TempDir> {
    let dir = tempfile::tempdir()?;
    let root = dir.path();
    git(root, &["init", "-q", "-b", "main", "--object-format", hash])?;
    for i in 0..leaf_dirs {
        let bucket = (b'a' + (i % 26) as u8) as char;
        let leaf = root.join(format!("manifests/{bucket}/Auth{i:04}/Pkg{i:04}/1.0.0"));
        fs::create_dir_all(&leaf)?;
        for name in ["a.yaml", "b.yaml", "c.yaml"] {
            fs::write(leaf.join(name), format!("pkg: {i}\nfile: {name}\n"))?;
        }
    }
    git(root, &["add", "."])?;
    git(root, &["commit", "-qm", "winget fixture"])?;
    settle_index_future(root)?;
    Ok(dir)
}

#[test]
fn deep_winget_status_uno_and_uall_scale_linearly_without_intermediate_dir_opens() -> Result {
    let mut uno_opens = Vec::new();
    let mut uno_lstats = Vec::new();
    let mut uall_dirs = Vec::new();
    for leaf_dirs in [360usize, 720, 1440] {
        let tmp = build_winget_tree(leaf_dirs, "sha1")?;
        let root = tmp.path();
        let repo = Repository::discover(root)?;

        // 1. Clean `status -uno`
        let ((report, _perf), io) = measure_worktree_io(|| {
            measure_status_perf(|| {
                repo.status_report(StatusOptions {
                    untracked: UntrackedMode::None,
                    ..Default::default()
                })
            })
        });
        let report = report?;
        assert!(report.tracked.is_empty());
        // On Linux, DirCache jumps directly to leaf dirs via openat2 without
        // opening intermediate dirs (`Auth{i}`, `Pkg{i}`), so `dir_opens` stays
        // ~1x `leaf_dirs` rather than ~3-4x `leaf_dirs`.
        #[cfg(target_os = "linux")]
        assert!(
            io.dir_opens >= leaf_dirs && io.dir_opens <= leaf_dirs + 32,
            "leaf_dirs={leaf_dirs}: expected ~1 open per leaf dir, got {io:?}"
        );
        // On Linux/Windows, `status -uno` issues one `lstat` per tracked file;
        // on macOS, APFS `getattrlistbulk` preloads directory metadata in bulk
        // without per-file `lstat`s.
        #[cfg(not(target_os = "macos"))]
        assert!(
            io.lstats >= leaf_dirs * 3 && io.lstats <= leaf_dirs * 3 + 64,
            "leaf_dirs={leaf_dirs}: expected ~3 lstats per leaf dir, got {io:?}"
        );
        #[cfg(target_os = "macos")]
        assert!(
            io.dir_opens >= leaf_dirs
                && io.dir_opens <= leaf_dirs * 4 + 64
                && io.lstats <= leaf_dirs * 3 + 64,
            "leaf_dirs={leaf_dirs}: expected linear APFS bulk dir opens and bounded lstats, got {io:?}"
        );
        uno_opens.push(io.dir_opens);
        uno_lstats.push(io.lstats);

        // 2. Clean `status -uall`
        let ((report_all, perf_all), _io_all) = measure_worktree_io(|| {
            measure_status_perf(|| {
                repo.status_report(StatusOptions {
                    untracked: UntrackedMode::All,
                    ..Default::default()
                })
            })
        });
        let report_all = report_all?;
        assert!(report_all.tracked.is_empty() && report_all.untracked.is_empty());
        if cfg!(target_os = "linux")
            && leaf_dirs * 3 >= 1024
            && std::thread::available_parallelism().is_ok_and(|n| n.get() > 1)
        {
            assert!(
                perf_all.single_pass_directories > leaf_dirs,
                "expected single-pass directory walk on leaf_dirs={leaf_dirs}, got {perf_all:?}"
            );
            uall_dirs.push(perf_all.single_pass_directories);
        }

        // 3. Add one deep untracked file and verify empty-dir pruning keeps it.
        let deep_untracked = root.join("manifests/a/Auth0000/Pkg0000/1.0.0/extra.tmp");
        fs::write(&deep_untracked, b"untracked\n")?;
        let report_dirty = repo.status_report(StatusOptions {
            untracked: UntrackedMode::All,
            ..Default::default()
        })?;
        assert_eq!(
            report_dirty.untracked.to_vec(),
            vec![b"manifests/a/Auth0000/Pkg0000/1.0.0/extra.tmp".to_vec()]
        );
    }

    // Strict linear scaling across n -> 2n -> 4n (no quadratic cliff).
    assert!(
        uno_opens[1] <= uno_opens[0] * 3 && uno_opens[2] <= uno_opens[1] * 3,
        "non-linear dir_opens scaling: {uno_opens:?}"
    );
    #[cfg(not(target_os = "macos"))]
    assert!(
        uno_lstats[1] <= uno_lstats[0] * 3 && uno_lstats[2] <= uno_lstats[1] * 3,
        "non-linear lstats scaling: {uno_lstats:?}"
    );
    #[cfg(target_os = "macos")]
    assert!(
        uno_lstats[1] <= uno_lstats[0] * 3 + 32 && uno_lstats[2] <= uno_lstats[1] * 3 + 32,
        "non-linear lstats scaling on macOS: {uno_lstats:?}"
    );
    if cfg!(target_os = "linux") && std::thread::available_parallelism().is_ok_and(|n| n.get() > 1)
    {
        assert_eq!(
            uall_dirs.len(),
            3,
            "expected all 3 qualifying sizes in uall_dirs, got {uall_dirs:?}"
        );
        assert!(
            uall_dirs[1] <= uall_dirs[0] * 3 && uall_dirs[2] <= uall_dirs[1] * 3,
            "non-linear single-pass directory walk: {uall_dirs:?}"
        );
    }
    Ok(())
}

/// Verify that when sorted index paths interleave parent-directory files with
/// subdirectory files (`d{i}/a.ts`, `d{i}/sub0/b.ts`, `d{i}/sub1/c.ts`, `d{i}/z.ts`),
/// the Linux bounded LRU `DirCache` keeps `d{i}` open and avoids re-opening it.
#[test]
fn interleaved_parent_and_subdir_lstat_avoids_duplicate_dir_reopens() -> Result {
    let dir = tempfile::tempdir()?;
    let root = dir.path();
    git(root, &["init", "-q", "-b", "main"])?;
    let groups = 150usize;
    let subdirs_per_group = 3usize;
    for i in 0..groups {
        let base = root.join(format!("pkg/mod{i:03}"));
        fs::create_dir_all(&base)?;
        fs::write(base.join("a_first.ts"), "export const a = 1;\n")?;
        fs::write(base.join("z_last.ts"), "export const z = 2;\n")?;
        for s in 0..subdirs_per_group {
            let sub = base.join(format!("sub{s}"));
            fs::create_dir(&sub)?;
            fs::write(sub.join("item.ts"), format!("export const s = {s};\n"))?;
        }
    }
    git(root, &["add", "."])?;
    git(root, &["commit", "-qm", "interleaved"])?;
    settle_index_future(root)?;

    let total_leaf_dirs = groups * (1 + subdirs_per_group);
    let repo = Repository::discover(root)?;
    let ((diff, perf), io) = measure_worktree_io(|| {
        measure_status_perf(|| {
            repo.diff_with_options(DiffSource::IndexToWorktree, &[], HistoryDiff::Stat, None)
        })
    });
    assert!(diff?.0.is_empty());
    #[cfg(target_os = "linux")]
    {
        assert_eq!(perf.clean_diff_exits, 1);
        assert_eq!(perf.attribute_lookups, 0);
        assert_eq!(io.file_reads, 0);
        // Without LRU retention of `pkg/mod{i}`, returning to `z_last.ts`
        // after `sub0..sub2` would re-open every `mod{i}` (+150 extra opens).
        assert!(
            io.dir_opens <= total_leaf_dirs + 24,
            "expected <= {} dir_opens (no parent re-opens), got {io:?}",
            total_leaf_dirs + 24
        );
    }
    let _ = (perf, io, total_leaf_dirs);
    Ok(())
}

#[test]
fn clean_and_dirty_diff_stat_scale_linearly_with_targeted_attributes() -> Result {
    let mut clean_lstats = Vec::new();
    let mut dirty_lstats = Vec::new();
    for files in [200usize, 400, 800] {
        let dir = tempfile::tempdir()?;
        let root = dir.path();
        git(root, &["init", "-q", "-b", "main"])?;
        let dirs = 20usize;
        let per_dir = files / dirs;
        for d in 0..dirs {
            let folder = root.join(format!("d{d:02}"));
            fs::create_dir(&folder)?;
            fs::write(folder.join(".gitattributes"), "*.txt text\n")?;
            for f in 0..per_dir {
                fs::write(
                    folder.join(format!("f{f:03}.txt")),
                    format!("line {d}/{f}\n"),
                )?;
            }
        }
        git(root, &["add", "."])?;
        git(root, &["commit", "-qm", "base"])?;
        settle_index_future(root)?;

        let repo = Repository::discover(root)?;
        let ((clean, clean_perf), clean_io) = measure_worktree_io(|| {
            measure_status_perf(|| {
                repo.diff_with_options(DiffSource::IndexToWorktree, &[], HistoryDiff::Stat, None)
            })
        });
        assert!(clean?.0.is_empty());
        #[cfg(not(target_os = "macos"))]
        {
            assert_eq!(clean_perf.clean_diff_exits, 1);
            assert_eq!(clean_perf.attribute_lookups, 0);
            assert_eq!(clean_io.file_reads, 0);
        }
        let _ = clean_perf;
        clean_lstats.push(clean_io.lstats);

        // Dirty exactly 1 file and confirm only that file is read.
        fs::write(root.join("d03/f001.txt"), "changed content\n")?;
        let ((dirty, dirty_perf), dirty_io) = measure_worktree_io(|| {
            measure_status_perf(|| {
                repo.diff_with_options(DiffSource::IndexToWorktree, &[], HistoryDiff::Stat, None)
            })
        });
        let changes = dirty?.0;
        assert_eq!(changes.len(), 1);
        assert_eq!(changes[0].path, b"d03/f001.txt");
        assert_eq!(dirty_perf.clean_diff_exits, 0);
        assert!(
            dirty_io.file_reads <= 6,
            "expected O(1) file_reads for 1 dirty file, got {dirty_io:?}"
        );
        dirty_lstats.push(dirty_io.lstats);
    }
    assert!(
        clean_lstats[1] <= clean_lstats[0] * 3 && clean_lstats[2] <= clean_lstats[1] * 3,
        "non-linear clean diff --stat lstats: {clean_lstats:?}"
    );
    assert!(
        dirty_lstats[1] <= dirty_lstats[0] * 3 && dirty_lstats[2] <= dirty_lstats[1] * 3,
        "non-linear dirty diff --stat lstats: {dirty_lstats:?}"
    );
    Ok(())
}

#[test]
fn incremental_distant_checkout_scales_with_changed_not_repo() -> Result {
    let mut work_lstats = Vec::new();
    for changed in [40usize, 80, 160] {
        let dir = tempfile::tempdir()?;
        let root = dir.path();
        git(root, &["init", "-q", "-b", "main"])?;
        // 1,200 untouched baseline files across 40 directories.
        for d in 0..40 {
            let folder = root.join(format!("stable/d{d:02}"));
            fs::create_dir_all(&folder)?;
            for f in 0..30 {
                fs::write(folder.join(format!("s{f:02}.rs")), format!("// {d}/{f}\n"))?;
            }
        }
        // `changed` files across 20 directories (modified, deleted, added).
        for i in 0..changed {
            let folder = root.join(format!("mut/m{:02}", i % 20));
            fs::create_dir_all(&folder)?;
            fs::write(folder.join(format!("c{i:03}.rs")), format!("v1 {i}\n"))?;
        }
        git(root, &["add", "."])?;
        git(root, &["commit", "-qm", "v1"])?;
        git(root, &["checkout", "-qb", "target"])?;
        let half = changed / 2;
        for i in 0..half {
            let folder = root.join(format!("mut/m{:02}", i % 20));
            fs::write(folder.join(format!("c{i:03}.rs")), format!("v2 {i}\n"))?;
        }
        for i in half..changed {
            let folder = root.join(format!("mut/m{:02}", i % 20));
            fs::remove_file(folder.join(format!("c{i:03}.rs")))?;
            fs::write(folder.join(format!("add{i:03}.rs")), format!("added {i}\n"))?;
        }
        git(root, &["add", "-A"])?;
        git(root, &["commit", "-qm", "v2"])?;
        git(root, &["checkout", "-q", "main"])?;
        settle_index_future(root)?;

        let local = LocalRepository::discover(root)?;
        let (result, io) = measure_worktree_io(|| {
            local.checkout_with_options(
                SwitchTarget::Detached(b"target"),
                CheckoutOptions {
                    quiet: true,
                    ..Default::default()
                },
            )
        });
        result?;
        assert!(git(root, &["status", "--porcelain"])?.stdout.is_empty());
        assert!(
            git(root, &["diff-files", "--name-status"])?
                .stdout
                .is_empty()
        );
        fsck(root)?;
        // Must scale with changed files (not walk all 1,200 untouched files).
        work_lstats.push(io.lstats);
    }
    // Incremental checkout does 1 stat/entry in `stale_view_entries_except`
    // plus strictly linear `O(changed)` lstats across 40 -> 80 -> 160 changes.
    assert!(
        work_lstats[0] < 2_200,
        "expected ~1 stat/untouched + O(changed) lstats, got {work_lstats:?}"
    );
    let delta_1 = work_lstats[1].saturating_sub(work_lstats[0]);
    let delta_2 = work_lstats[2].saturating_sub(work_lstats[1]);
    assert!(
        delta_1 > 0 && delta_2 <= delta_1 * 3 && work_lstats[2] <= work_lstats[1] * 2,
        "non-linear checkout lstats scaling: {work_lstats:?} (deltas {delta_1}, {delta_2})"
    );
    Ok(())
}

/// Even when a local worktree edit preserves the exact byte length and mtime
/// (stealth edit), checkout must refuse to overwrite or remove the edited file.
#[test]
fn checkout_rejects_stealth_same_size_same_mtime_edit() -> Result {
    let dir = tempfile::tempdir()?;
    let root = dir.path();
    git(root, &["init", "-q", "-b", "main"])?;
    for i in 0..320 {
        let folder = root.join(format!("dir{:02}", i % 16));
        fs::create_dir_all(&folder)?;
        fs::write(
            folder.join(format!("f{i:03}.txt")),
            format!("base-{i:04}\n"),
        )?;
    }
    git(root, &["add", "."])?;
    git(root, &["commit", "-qm", "base"])?;
    git(root, &["checkout", "-qb", "side"])?;
    for i in 0..320 {
        let folder = root.join(format!("dir{:02}", i % 16));
        if i % 4 == 0 {
            fs::remove_file(folder.join(format!("f{i:03}.txt")))?;
        } else {
            fs::write(
                folder.join(format!("f{i:03}.txt")),
                format!("side-{i:04}\n"),
            )?;
        }
    }
    git(root, &["add", "-A"])?;
    git(root, &["commit", "-qm", "side"])?;
    git(root, &["checkout", "-q", "main"])?;

    // Stealth-edit one file that `side` modifies, and one file that `side` deletes.
    for (target_file, stealth_bytes) in [
        ("dir01/f001.txt", b"HACK-0001\n".as_slice()),
        ("dir00/f000.txt", b"HACK-0000\n".as_slice()),
    ] {
        let path = root.join(target_file);
        let orig_bytes = fs::read(&path)?;
        assert_eq!(orig_bytes.len(), stealth_bytes.len());
        let orig_mtime = fs::metadata(&path)?.modified()?;
        fs::write(&path, stealth_bytes)?;
        fs::File::options()
            .write(true)
            .open(&path)?
            .set_modified(orig_mtime)?;

        let local = LocalRepository::discover(root)?;
        let res = local
            .checkout_with_options(SwitchTarget::Existing(b"side"), CheckoutOptions::default());
        assert!(
            res.is_err(),
            "stealth same-size/same-mtime edit on {target_file} must be refused"
        );
        assert_eq!(
            fs::read(&path)?,
            stealth_bytes,
            "stealth edit on {target_file} must be preserved untouched"
        );
        // Restore original file before next case.
        fs::write(&path, &orig_bytes)?;
        fs::File::options()
            .write(true)
            .open(&path)?
            .set_modified(orig_mtime)?;
    }

    // Once clean, checkout succeeds.
    let local = LocalRepository::discover(root)?;
    local.checkout_with_options(SwitchTarget::Existing(b"side"), CheckoutOptions::default())?;
    assert!(git(root, &["status", "--porcelain"])?.stdout.is_empty());
    fsck(root)?;
    Ok(())
}

#[test]
fn dual_hash_status_diff_checkout_core_parity() -> Result {
    for hash in ["sha1", "sha256"] {
        let tmp = build_winget_tree(180, hash)?;
        let root = tmp.path();
        fs::write(root.join(".gitattributes"), "*.crlf text eol=crlf\n")?;
        fs::write(root.join("line.crlf"), b"one\r\ntwo\r\n")?;
        #[cfg(unix)]
        std::os::unix::fs::symlink("line.crlf", root.join("sym"))?;
        git(root, &["add", "."])?;
        git(root, &["commit", "-qm", "crlf and symlink"])?;
        settle_index_future(root)?;

        let repo = Repository::discover(root)?;
        let clean_uno = repo.status_report(StatusOptions {
            untracked: UntrackedMode::None,
            ..Default::default()
        })?;
        assert!(clean_uno.tracked.is_empty());
        let (clean_diff, _) =
            repo.diff_with_options(DiffSource::IndexToWorktree, &[], HistoryDiff::Stat, None)?;
        assert!(clean_diff.is_empty());

        // Dirty CRLF file + tracked yaml file.
        fs::write(root.join("line.crlf"), b"one\r\nthree\r\n")?;
        fs::write(
            root.join("manifests/a/Auth0000/Pkg0000/1.0.0/a.yaml"),
            b"edited\n",
        )?;
        let dirty_uno = repo.status_report(StatusOptions {
            untracked: UntrackedMode::None,
            ..Default::default()
        })?;
        assert_eq!(dirty_uno.tracked.len(), 2);
        let (dirty_diff, _) =
            repo.diff_with_options(DiffSource::IndexToWorktree, &[], HistoryDiff::Stat, None)?;
        assert_eq!(dirty_diff.len(), 2);
        fsck(root)?;
    }
    Ok(())
}
