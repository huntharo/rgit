//! Independent worktree oracles for the bounded content pass.
use crate::support::{Result, git, rgit, same};
use std::{fs, path::Path};

const DIFF: &[&str] = &["diff", "--name-only", "-z"];
const STATUS: &[&str] = &["status", "--porcelain=v1", "-uall", "-z"];

fn populated(hash: &str) -> Result<tempfile::TempDir> {
    let tmp = tempfile::tempdir()?;
    let root = tmp.path();
    git(root, &["init", "-qb", "main", "--object-format", hash])?;
    git(root, &["config", "rgit.apfsGenCache", "never"])?;
    git(root, &["config", "core.safecrlf", "false"])?;
    for group in 0..8 {
        let dir = root.join(format!("d{group}/sub"));
        fs::create_dir_all(&dir)?;
        for file in 0..40 {
            fs::write(dir.join(format!("f{file:02}")), b"old line\n")?;
        }
    }
    Ok(tmp)
}

fn commit(root: &Path) -> Result {
    git(root, &["add", "."])?;
    git(root, &["commit", "-qm", "fixture"])?;
    Ok(())
}

// A pathspec takes the serial path. Compare complete process output so
// warnings, native path bytes and ordering are covered too.
fn compare(root: &Path, args: &[&str]) -> Result {
    let serial = rgit(root, &[args, &["--", "."]].concat())?;
    assert!(serial.status.success(), "{serial:?}");
    for _ in 0..2 {
        assert_eq!(rgit(root, args)?, serial, "{args:?}");
    }
    Ok(())
}

#[test]
fn mixed_rows_match_serial_and_git() -> Result {
    for hash in ["sha1", "sha256"] {
        let tmp = populated(hash)?;
        let root = tmp.path();
        fs::write(root.join(".gitattributes"), b"* text=auto eol=lf\n")?;
        fs::write(root.join("d3/.gitattributes"), b"f04 ident text\n")?;
        fs::write(root.join("d3/sub/f04"), b"$Id$\n")?;
        #[cfg(unix)]
        std::os::unix::fs::symlink("f00", root.join("d1/sub/link"))?;
        commit(root)?;
        for args in [DIFF, STATUS] {
            same(root, args)?;
            compare(root, args)?;
        }
        for group in 0..8 {
            let dir = root.join(format!("d{group}/sub"));
            fs::write(dir.join("f00"), b"modified\r\n")?;
            fs::write(dir.join("f01"), b"old line\r\n")?;
            fs::write(dir.join("f02"), b"binary\0\r\n")?;
            fs::remove_file(dir.join("f03"))?;
            fs::write(dir.join("other"), b"untracked")?;
        }
        fs::write(root.join("d3/sub/f04"), b"$Id: expanded $\n")?;
        #[cfg(unix)]
        {
            fs::remove_file(root.join("d1/sub/link"))?;
            std::os::unix::fs::symlink("f01", root.join("d1/sub/link"))?;
        }
        // Ask C Git to compare content even on size changes.
        git(root, &["read-tree", "--empty"])?;
        git(root, &["read-tree", "HEAD"])?;
        for args in [DIFF, STATUS] {
            same(root, args)?;
            compare(root, args)?;
        }
        compare(root, &["diff", "HEAD"])?;
    }
    Ok(())
}

#[test]
fn warnings_follow_index_order() -> Result {
    let tmp = populated("sha1")?;
    let root = tmp.path();
    fs::write(root.join(".gitattributes"), b"* text eol=lf\n")?;
    commit(root)?;
    git(root, &["config", "core.safecrlf", "warn"])?;
    for group in 0..8 {
        fs::write(root.join(format!("d{group}/sub/f00")), b"changed\r\n")?;
    }
    compare(root, DIFF)?;
    let warnings = String::from_utf8(rgit(root, DIFF)?.stderr)?;
    assert_eq!(warnings.lines().count(), 8);
    for (group, line) in warnings.lines().enumerate() {
        assert!(line.contains(&format!("d{group}/sub/f00")), "{line}");
    }
    Ok(())
}

#[test]
fn gitlinks_stay_in_order() -> Result {
    let tmp = populated("sha1")?;
    let root = tmp.path();
    let sub = root.join("d4/module");
    fs::create_dir(&sub)?;
    git(&sub, &["init", "-qb", "main"])?;
    fs::write(sub.join("tracked"), "initial")?;
    commit(&sub)?;
    commit(root)?;
    fs::write(sub.join("tracked"), "dirty")?;
    fs::write(root.join("d0/sub/f10"), "first")?;
    fs::write(root.join("d7/sub/f30"), "last")?;
    for args in [DIFF, STATUS] {
        same(root, args)?;
        compare(root, args)?;
    }
    Ok(())
}

#[test]
fn clean_auto_text_needs_no_objects() -> Result {
    for hash in ["sha1", "sha256"] {
        let tmp = populated(hash)?;
        let root = tmp.path();
        fs::write(root.join(".gitattributes"), b"* text=auto\n")?;
        commit(root)?;
        git(root, &["repack", "-ad"])?;
        // No loose or packed object can be read, including the attribute blob.
        fs::rename(root.join(".git/objects"), root.join(".git/hidden"))?;
        fs::create_dir(root.join(".git/objects"))?;
        let out = rgit(root, DIFF)?;
        assert!(out.status.success() && out.stdout.is_empty(), "{out:?}");
        fs::write(root.join("d2/sub/f01"), "old line\r\n")?;
        assert!(!rgit(root, DIFF)?.status.success());
    }
    Ok(())
}

#[test]
fn existing_crlf_is_preserved_without_pack_reads() -> Result {
    let tmp = populated("sha1")?;
    let root = tmp.path();
    fs::write(root.join("d5/sub/f02"), b"old\r\n")?;
    commit(root)?;
    fs::write(root.join(".gitattributes"), b"* text=auto\n")?;
    git(root, &["repack", "-ad"])?;
    fs::rename(root.join(".git/objects/pack"), root.join(".git/hidden"))?;
    let out = rgit(root, DIFF)?;
    assert!(out.status.success() && out.stdout.is_empty(), "{out:?}");
    fs::rename(root.join(".git/hidden"), root.join(".git/objects/pack"))?;
    fs::write(root.join("d5/sub/f02"), b"new\r\n")?;
    same(root, &["diff"])?;
    Ok(())
}

#[cfg(unix)]
#[test]
fn deep_walk_bounds_held_parents() -> Result {
    let tmp = tempfile::tempdir()?;
    let root = tmp.path();
    git(root, &["init", "-q"])?;
    let mut path = root.to_owned();
    for _ in 0..96 {
        path.push("a");
        fs::create_dir(&path)?;
        // Pending siblings could otherwise pin one handle per level.
        fs::create_dir(path.join("b"))?;
        fs::write(path.join("b/file"), b"untracked")?;
    }
    fs::write(path.join("leaf"), b"deep")?;
    same(root, STATUS)
}

#[cfg(all(unix, debug_assertions))]
#[test]
fn child_swap_before_descent_is_refused() -> Result {
    use crate::lifecycle_support::crash::Paused;
    let tmp = tempfile::tempdir()?;
    let root = tmp.path();
    git(root, &["init", "-q"])?;
    let outside = tempfile::tempdir()?;
    fs::create_dir(root.join("child"))?;
    fs::write(outside.path().join("sentinel"), b"outside")?;
    let paused = Paused::spawn(
        std::process::Command::new(env!("CARGO_BIN_EXE_rgit"))
            .current_dir(root)
            .args(STATUS),
        "inspect.before-untracked-descend",
    )?;
    fs::rename(root.join("child"), root.join("original"))?;
    std::os::unix::fs::symlink(outside.path(), root.join("child"))?;
    let out = paused.release()?;
    assert!(!out.status.success() && out.stdout.is_empty(), "{out:?}");
    Ok(())
}

#[cfg(target_os = "macos")]
#[test]
fn parallel_live_and_final_unmap() -> Result {
    use std::{
        os::fd::AsFd,
        process::Command,
        time::{Duration, SystemTime},
    };
    for cache in ["never", "auto"] {
        let tmp = populated("sha1")?;
        let root = tmp.path();
        git(root, &["config", "rgit.apfsGenCache", cache])?;
        let path = root.join("tracked");
        fs::write(&path, b"old line\n")?;
        let file = fs::File::open(&path)?;
        if !rgit_fs_macos::is_apfs(file.as_fd())? {
            eprintln!("SKIP: native APFS required");
            return Ok(());
        }
        file.set_times(
            fs::FileTimes::new()
                .set_modified(SystemTime::UNIX_EPOCH + Duration::from_secs(1_500_000_000)),
        )?;
        drop(file);
        commit(root)?;
        let out = crate::lifecycle_support::proc::run_within(
            Command::new("python3")
                .arg("-c")
                .arg(include_str!("../../rgit-fs-macos/tests/worktree_mmap.py"))
                .arg(env!("CARGO_BIN_EXE_rgit"))
                .arg(std::env::current_exe()?)
                .arg(root),
            Duration::from_secs(60),
        )?;
        assert!(out.status.success(), "{out:?}");
    }
    Ok(())
}

#[test]
fn lazy_diff_skips_unneeded_alternates() -> Result {
    let tmp = populated("sha1")?;
    let root = tmp.path();
    fs::write(root.join(".gitattributes"), b"* text=auto\n")?;
    commit(root)?;
    // Opening an ODB would have to classify and refuse this directory.
    fs::create_dir(root.join(".git/objects/info/alternates"))?;
    let out = rgit(root, DIFF)?;
    assert!(out.status.success() && out.stdout.is_empty(), "{out:?}");
    fs::write(root.join("d2/sub/f02"), b"edited\r\n")?;
    assert!(!rgit(root, DIFF)?.status.success());
    Ok(())
}

#[cfg(unix)]
#[test]
fn process_filter_runs_in_one_ordered_session() -> Result {
    let tmp = populated("sha1")?;
    let root = tmp.path();
    fs::write(root.join(".gitattributes"), b"f10 filter=fixture\n")?;
    for i in 0..8 {
        fs::write(root.join(format!("d{i}/sub/f10")), b"repo:bytes")?;
    }
    commit(root)?;
    fs::write(
        root.join(".git/mock.py"),
        include_bytes!("filter_support/mock.py"),
    )?;
    git(
        root,
        &[
            "config",
            "filter.fixture.process",
            "python3 .git/mock.py process .git/packets",
        ],
    )?;
    git(root, &["config", "filter.fixture.required", "true"])?;
    for i in 0..8 {
        fs::write(root.join(format!("d{i}/sub/f10")), b"work:bytes")?;
    }
    let log = root.join(".git/packets");
    for args in [DIFF, STATUS] {
        fs::write(&log, "")?;
        let out = crate::support::rgit_subprocess(root, args)?;
        assert!(out.status.success() && out.stdout.is_empty(), "{out:?}");
        let events = fs::read_to_string(&log)?;
        assert_eq!(events.matches("start:").count(), 1, "{events}");
        let paths = events
            .lines()
            .filter(|s| s.starts_with("clean:"))
            .collect::<Vec<_>>();
        assert_eq!(
            paths,
            (0..8)
                .map(|i| format!("clean:d{i}/sub/f10"))
                .collect::<Vec<_>>()
        );
    }
    Ok(())
}
