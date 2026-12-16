//! PWR-836. Count real anchored operations, including worker threads.
use crate::support::{Result, git, rgit};
use rgit_core::diff_plumbing::measure_worktree_io;
#[cfg(unix)]
use rgit_core::grep::with_worktree_stats;
use std::{fs, path::Path};

fn compare(root: &Path, args: &[&str]) -> Result {
    let expected = git(root, args)?;
    let actual = rgit(root, args)?;
    assert_eq!(actual.status.code(), expected.status.code(), "{args:?}");
    assert_eq!(actual.stderr, expected.stderr, "{args:?}");
    assert_eq!(actual.stdout, expected.stdout, "{args:?}");
    Ok(())
}

#[cfg(unix)]
#[test]
fn grep_sibling_io() -> Result {
    let tmp = tempfile::tempdir()?;
    let root = tmp.path();
    git(root, &["init", "-qb", "main"])?;
    let dir = root.join("a/b/c/d/e");
    fs::create_dir_all(&dir)?;
    fs::write(dir.join(".gitattributes"), "*7 -diff\n")?;
    let mut small = None;
    for n in [10, 100] {
        for i in 0..n {
            fs::write(dir.join(format!("file{i:03}")), b"the match\n")?;
        }
        git(root, &["add", "."])?;
        for threads in ["--threads=1", "--threads=3"] {
            let args = ["grep", threads, "-F", "the"];
            let ((result, stats), io) =
                measure_worktree_io(|| with_worktree_stats(|| compare(root, &args)));
            result?;
            eprintln!("{n} {threads} {io:?} {stats:?}");
            assert_eq!(stats.file_opens, n + 1);
            assert_eq!(stats.read_calls, n + 1);
            assert!(io.file_opens >= stats.file_opens);
            // One chain of ancestors and metadata probes per lane, even
            // when every sibling matches. No stat per ancestor per file.
            assert!(io.lstats < 90, "{io:?}");
            if threads == "--threads=1" {
                if let Some((reads, stats)) = small {
                    assert!(io.lstats <= stats + 2);
                    assert!(io.file_opens <= reads * 11);
                } else {
                    small = Some((io.file_opens, io.lstats));
                }
            }
        }
    }
    Ok(())
}

#[test]
fn incremental_add_and_diff() -> Result {
    let tmp = tempfile::tempdir()?;
    let root = tmp.path();
    git(root, &["init", "-qb", "main"])?;
    let old = std::time::UNIX_EPOCH + std::time::Duration::from_secs(1_600_000_000);
    for i in 0..16 {
        let dir = root.join(format!("src/d{i}"));
        fs::create_dir_all(&dir)?;
        for j in 0..34 {
            let path = dir.join(format!("f{j}"));
            fs::write(&path, b"old\n")?;
            fs::File::options()
                .write(true)
                .open(path)?
                .set_modified(old)?;
        }
    }
    git(root, &["add", "."])?;
    git(root, &["commit", "-qm", "fixture"])?;
    fs::write(root.join("src/d0/f0"), b"new\n")?;
    fs::remove_file(root.join("src/d1/f1"))?;
    fs::write(root.join("src/d2/new"), b"extra\n")?;
    fs::write(root.join("src/d3/.gitattributes"), b"f9 text\n")?;
    fs::write(root.join("src/d3/f9"), b"text\r\n")?;
    compare(root, &["diff", "--stat"])?;
    compare(root, &["status", "--porcelain=v2", "-b"])?;
    let index = root.join(".git/index");
    let original = fs::read(&index)?;
    let args = ["add", "-A", "-f"];
    git(root, &args)?;
    let expected = git(root, &["ls-files", "--stage", "-z"])?;
    fs::write(index, original)?;
    let (out, io) = measure_worktree_io(|| rgit(root, &args));
    let out = out?;
    assert!(out.status.success(), "{out:?}");
    assert_eq!(
        expected.stdout,
        git(root, &["ls-files", "--stage", "-z"])?.stdout
    );
    compare(root, &["diff", "--cached", "--stat"])?;
    eprintln!("incremental add {io:?}");
    #[cfg(target_os = "macos")]
    {
        use std::os::fd::AsFd;
        if rgit_fs_macos::is_apfs(fs::File::open(root)?.as_fd())?
            && std::thread::available_parallelism()?.get() > 1
        {
            assert!(io.lstats < 200, "{io:?}");
        }
    }
    Ok(())
}

#[cfg(target_os = "macos")]
#[test]
fn full_add_mapped_sibling() -> Result {
    use crate::lifecycle_write_gates::apfs;
    use std::time::{Duration, UNIX_EPOCH};

    let tmp = tempfile::tempdir()?;
    let root = tmp.path();
    git(root, &["init", "-qb", "main"])?;
    let past = UNIX_EPOCH + Duration::from_secs(1_600_000_000);
    for i in 0..16 {
        let dir = root.join(format!("d{i}"));
        fs::create_dir(&dir)?;
        for j in 0..32 {
            let path = dir.join(format!("f{j}"));
            fs::write(&path, b"stable\n")?;
            fs::File::options()
                .write(true)
                .open(path)?
                .set_modified(past)?;
        }
    }
    for phase in ["live", "final-unmap"] {
        let path = root.join("mapped");
        fs::write(&path, [b'A'; 8192])?;
        fs::File::options()
            .write(true)
            .open(path)?
            .set_modified(past)?;
        git(root, &["add", "-A"])?;
        let evidence = apfs::map_and_run(
            root,
            phase,
            1_700_000_000,
            &[vec![
                env!("CARGO_BIN_EXE_rgit").into(),
                "-C".into(),
                root.display().to_string(),
                "add".into(),
                "-A".into(),
                "-f".into(),
            ]],
        )?;
        if let Some(reason) = evidence.skipped {
            eprintln!("{reason}");
            return Ok(());
        }
        assert_eq!(evidence.results, [(0, String::new())], "{phase}");
        let staged = git(root, &["show", ":mapped"])?;
        assert!(
            staged.stdout == apfs::changed_bytes(),
            "{phase} {}",
            evidence.stat
        );
    }
    Ok(())
}
