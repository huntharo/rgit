//! Native worktree inspection and descriptor-based APFS generation oracle.

use crate::support::Result;

#[test]
fn default_status_and_diff_see_native_shared_mapping_edits() -> Result {
    #[cfg(target_os = "macos")]
    {
        use std::fs::{self, File, FileTimes};
        use std::os::fd::AsFd;
        use std::process::Command;
        use std::time::{Duration, SystemTime};

        use crate::{lifecycle_support::proc::run_within, support::git};

        let root = tempfile::tempdir()?;
        let root = root.path();
        let path = root.join("tracked");
        fs::write(&path, b"old line\n")?;
        let file = File::open(&path)?;
        if !rgit_fs_macos::is_apfs(file.as_fd())? {
            eprintln!("SKIP: APFS write-generation oracle requires APFS");
            return Ok(());
        }
        // The stage-zero row must be eligible for a cache hit by mtime.
        file.set_times(
            FileTimes::new()
                .set_modified(SystemTime::UNIX_EPOCH + Duration::from_secs(1_500_000_000)),
        )?;
        drop(file);
        git(root, &["init", "-b", "main"])?;
        git(root, &["add", "tracked"])?;
        git(root, &["commit", "-qm", "baseline"])?;
        let index = root.join(".git/index");
        let index_bytes = fs::read(&index)?;
        let output = run_within(
            Command::new("python3")
                .arg("-c")
                .arg(include_str!("../../rgit-fs-macos/tests/worktree_mmap.py"))
                .arg(env!("CARGO_BIN_EXE_rgit"))
                .arg(std::env::current_exe()?)
                .arg(root),
            Duration::from_secs(60),
        )?;
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        eprintln!("{}", String::from_utf8_lossy(&output.stdout));
        assert_eq!(fs::read(index)?, index_bytes);
        assert_eq!(fs::read(path)?, b"new line\n");
    }
    #[cfg(not(target_os = "macos"))]
    eprintln!("SKIP: APFS write-generation oracle requires macOS");
    Ok(())
}

#[cfg(target_os = "macos")]
#[test]
#[ignore = "subprocess of default_status_and_diff_see_native_shared_mapping_edits"]
fn read_generation_child() -> Result {
    use std::fs::File;
    use std::os::fd::AsFd;

    let file = File::open(std::env::var_os("RGIT_APFS_PROBE_PATH").ok_or("missing probe path")?)?;
    let generation = rgit_fs_macos::write_generation(file.as_fd())?;
    println!(
        "APFS_GENERATION={}",
        generation.map_or(0, |value| value.get())
    );
    Ok(())
}
