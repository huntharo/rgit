use std::fs::{self, File, FileTimes};
use std::time::{Duration, SystemTime};

use crate::common::{Result, git};
use rgit_core::{
    BStr, Repository, StatusOptions,
    diff_plumbing::measure_worktree_io,
    store::{hotpath_counters, reset_hotpath_counters},
};

#[test]
fn raw_diff_skips_clean_payloads_and_shared_subtrees() -> Result {
    let tmp = tempfile::tempdir()?;
    let root = tmp.path();
    git(root, &["init", "-q", "-b", "main"])?;
    let old = SystemTime::now() - Duration::from_secs(3600);
    for n in 0..64 {
        let dir = root.join(format!("d{n:03}"));
        fs::create_dir(&dir)?;
        let file = dir.join("file");
        fs::write(&file, b"abc\n")?;
        File::options()
            .write(true)
            .open(file)?
            .set_times(FileTimes::new().set_modified(old))?;
    }
    git(root, &["add", "-A"])?;
    git(root, &["commit", "-qm", "base"])?;
    let repo = Repository::discover(root)?;
    let (rows, io) = measure_worktree_io(|| repo.diff_files(&[]));
    assert!(rows?.is_empty());
    if cfg!(target_os = "linux") {
        assert!(io.file_reads < 16, "{io:?}");
    }
    reset_hotpath_counters();
    assert!(repo.diff_index(BStr::new(b"HEAD"), &[], true)?.is_empty());
    assert!(hotpath_counters().odb_tree_reads <= 1);
    fs::write(root.join("d001/file"), b"xyz\n")?;
    let rows = repo.diff_files(&[])?;
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].path, b"d001/file");
    git(root, &["add", "d001/file"])?;
    let rows = repo.diff_index(BStr::new(b"HEAD"), &[], true)?;
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].path, b"d001/file");
    Ok(())
}

#[test]
fn absent_cones_do_not_require_leaf_tree_reads() -> Result {
    let tmp = tempfile::tempdir()?;
    let root = tmp.path();
    git(root, &["init", "-q", "-b", "main"])?;
    for n in 0..32 {
        let dir = root.join(format!("d{n:03}/child"));
        fs::create_dir_all(&dir)?;
        fs::write(dir.join("file"), format!("row {n}\n"))?;
    }
    git(root, &["add", "-A"])?;
    git(root, &["commit", "-qm", "base"])?;
    git(
        root,
        &["sparse-checkout", "set", "--cone", "--sparse-index", "d000"],
    )?;
    let repo = Repository::discover(root)?;
    reset_hotpath_counters();
    assert!(repo.diff_entries(false)?.is_empty());
    assert!(
        repo.status_report(StatusOptions::default())?
            .tracked
            .is_empty()
    );
    assert!(
        hotpath_counters().odb_tree_reads < 8,
        "{:?}",
        hotpath_counters()
    );
    Ok(())
}
