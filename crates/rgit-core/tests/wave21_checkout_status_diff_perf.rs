//! Deterministic work budgets for checkout and index-to-worktree inspection.
use crate::common::{Result, git};
use rgit_core::{
    DiffSource, Repository, StatusOptions, UntrackedMode,
    diff_plumbing::measure_worktree_io,
    log_show::HistoryDiff,
    measure_status_perf,
    write::{CheckoutOptions, LocalRepository, SwitchTarget},
};
use std::{
    fs,
    time::{Duration, SystemTime},
};

fn tree(dirs: usize, files: usize) -> Result<tempfile::TempDir> {
    let dir = tempfile::tempdir()?;
    let root = dir.path();
    git(root, &["init", "-q", "-b", "main"])?;
    fs::write(root.join(".gitattributes"), "*.c diff=cpp\n")?;
    for i in 0..dirs {
        let folder = root.join(format!("d{i}"));
        fs::create_dir(&folder)?;
        for j in 0..files {
            fs::write(folder.join(format!("f{j}.c")), "original\n")?;
        }
    }
    git(root, &["add", "."])?;
    git(root, &["commit", "-qm", "base"])?;
    fs::File::options()
        .write(true)
        .open(root.join(".git/index"))?
        .set_modified(SystemTime::now() + Duration::from_secs(5))?;
    Ok(dir)
}

#[test]
fn standard_others_and_status_walk_each_directory_once() -> Result {
    let mut work = Vec::new();
    for dirs in [10, 100] {
        let tmp = tree(dirs, 11)?;
        let root = tmp.path();
        for i in 0..dirs {
            let folder = root.join(format!("d{i}"));
            fs::write(folder.join(".gitignore"), "*.tmp\n!keep.tmp\n")?;
            fs::write(folder.join("keep.tmp"), "keep")?;
            fs::write(folder.join("skip.tmp"), "hidden")?;
        }
        let repo = Repository::discover(root)?;
        let ((files, perf), io) =
            measure_worktree_io(|| measure_status_perf(|| repo.list_others_standard()));
        let files = files?;
        assert_eq!(files.len(), dirs * 2);
        assert_eq!(perf.single_pass_directories, dirs + 1);
        assert_eq!(perf.single_pass_jobs, dirs);
        assert!(io.dir_opens >= dirs && io.dir_opens <= dirs + 12, "{io:?}");
        assert!(io.lstats < dirs + 20, "{io:?}");
        work.push(io.dir_opens);
        let (report, perf) = measure_status_perf(|| {
            repo.status_report(StatusOptions {
                untracked: UntrackedMode::All,
                ..Default::default()
            })
        });
        assert_eq!(files, report?.untracked);
        if cfg!(target_os = "linux")
            && dirs == 100
            && std::thread::available_parallelism().is_ok_and(|n| n.get() > 1)
        {
            assert_eq!(perf.single_pass_directories, dirs + 1);
            assert_eq!(perf.single_pass_jobs, dirs);
        }
    }
    assert!(work[1] <= 11 * work[0], "{work:?}");
    Ok(())
}

#[test]
fn clean_stat_elides_metadata_and_dirty_stat_only_needs_attributes() -> Result {
    let tmp = tree(8, 80)?;
    let root = tmp.path();
    let repo = Repository::discover(root)?;
    // Root metadata retains its type check. A subdirectory ignore lookup
    // would refuse this directory even when all its tracked files are clean.
    fs::write(root.join(".gitignore"), "d0/\n")?;
    fs::create_dir(root.join("d0/.gitignore"))?;
    let stat = || repo.diff_with_options(DiffSource::IndexToWorktree, &[], HistoryDiff::Stat, None);
    let ((result, perf), io) = measure_worktree_io(|| measure_status_perf(stat));
    assert!(result?.0.is_empty());
    if !cfg!(target_os = "macos") {
        assert_eq!(perf.clean_diff_exits, 1);
        assert_eq!(perf.attribute_lookups, 0);
        assert_eq!(io.file_reads, 0);
    }
    fs::write(root.join("d0/f1.c"), "different content\n")?;
    let (result, perf) = measure_status_perf(stat);
    let changes = result?.0;
    assert_eq!(changes.len(), 1);
    assert_eq!(changes[0].path, b"d0/f1.c");
    assert_eq!(perf.clean_diff_exits, 0);
    fs::create_dir(root.join("d0/.gitattributes"))?;
    assert!(
        stat().is_err(),
        "dirty diff must still inspect conversion rules"
    );
    Ok(())
}

#[test]
fn only_conversion_attributes_require_checkout_lookups() -> Result {
    for convert in [false, true] {
        let tmp = tree(10, 32)?;
        let root = tmp.path();
        if convert {
            fs::write(
                root.join(".gitattributes"),
                "[attr]native text eol=crlf\n*.c native\n",
            )?;
        }
        for i in 0..10 {
            for j in 0..32 {
                fs::write(root.join(format!("d{i}/f{j}.c")), "next\n")?;
            }
        }
        git(root, &["add", "-A"])?;
        git(root, &["commit", "-qm", "change"])?;
        git(root, &["branch", "target"])?;
        git(root, &["checkout", "-q", "--detach", "HEAD~1"])?;
        let local = LocalRepository::discover(root)?;
        let (result, perf) = measure_status_perf(|| {
            local.checkout_with_options(
                SwitchTarget::Detached(b"target"),
                CheckoutOptions::default(),
            )
        });
        result?;
        if convert {
            assert!(perf.attribute_lookups >= 320, "{perf:?}");
            assert_eq!(fs::read(root.join("d9/f9.c"))?, b"next\r\n");
        } else {
            assert_eq!(perf.attribute_lookups, 0);
            assert_eq!(fs::read(root.join("d9/f9.c"))?, b"next\n");
        }
        assert!(git(root, &["status", "--porcelain"])?.stdout.is_empty());
    }
    Ok(())
}

#[cfg(target_os = "linux")]
#[test]
fn carried_proof_opens_parents_per_directory() -> Result {
    let tmp = tree(12, 100)?;
    let root = tmp.path();
    fs::write(root.join("extra"), "second\n")?;
    git(root, &["add", "extra"])?;
    git(root, &["commit", "-qm", "extra"])?;
    let local = LocalRepository::discover(root)?;
    // Deleting a root file leaves all surviving stat timestamps intact.
    let (result, io) = measure_worktree_io(|| {
        local.checkout_requested(
            SwitchTarget::Detached(b"HEAD~1"),
            CheckoutOptions::default(),
        )
    });
    assert!(matches!(
        result?,
        rgit_core::write::Switched::Done { clean: true }
    ));
    assert!(
        io.lstats >= 1200 && (12..96).contains(&io.dir_opens),
        "{io:?}"
    );
    Ok(())
}
