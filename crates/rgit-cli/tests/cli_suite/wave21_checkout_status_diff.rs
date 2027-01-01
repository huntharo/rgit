//! Exercise the actual CLI dispatch with native filenames and stacked rules.
use crate::support::{Result, fixture, git, same_subprocess};
use std::fs;

#[test]
fn standard_others_enforces_the_same_metadata_limits_with_and_without_paths() -> Result {
    let tmp = fixture("sha1")?;
    let root = tmp.path();
    let refuses = |path: &str| -> Result {
        let args = ["ls-files", "-o", "--exclude-standard"];
        for extra in [&["--", path][..], &[]] {
            let out = crate::support::rgit_subprocess(root, &[&args[..], extra].concat())?;
            assert_eq!(out.status.code(), Some(128), "{extra:?}");
            assert!(out.stdout.is_empty());
        }
        Ok(())
    };
    fs::create_dir(root.join("d"))?;
    fs::write(root.join("d/x"), b"untracked")?;
    let comment = vec![b'#'; 5 * 1024 * 1024];
    fs::write(root.join(".gitignore"), &comment)?;
    fs::write(root.join("d/.gitignore"), &comment)?;
    refuses("d/x")?;
    fs::remove_file(root.join(".gitignore"))?;
    fs::remove_file(root.join("d/.gitignore"))?;
    #[cfg(unix)]
    {
        let parent = "a/".repeat(128);
        fs::create_dir_all(root.join(&parent))?;
        let path = format!("{parent}x");
        fs::write(root.join(&path), b"untracked")?;
        refuses(&path)?;
    }
    Ok(())
}

#[test]
fn nested_rules_untracked_directories_symlinks_and_dirty_stat() -> Result {
    for hash in ["sha1", "sha256"] {
        let tmp = fixture(hash)?;
        let root = tmp.path();
        fs::write(root.join(".gitignore"), "skip/\n*.tmp\n")?;
        fs::write(root.join(".git/info/exclude"), "*.local\n")?;
        for i in 0..12 {
            let d = root.join(format!("src/lib{i}"));
            fs::create_dir_all(&d)?;
            fs::write(d.join(".gitignore"), "!keep.tmp\n*.o\n")?;
            for j in 0..90 {
                fs::write(d.join(format!("f{j}")), "tracked\n")?;
            }
        }
        #[cfg(unix)]
        std::os::unix::fs::symlink("src/lib0/f1", root.join("tracked-link"))?;
        git(root, &["add", "."])?;
        git(root, &["commit", "-qm", "many files"])?;
        for args in [
            vec!["status", "--porcelain=v1"],
            vec!["diff", "--stat"],
            vec!["ls-files", "-o", "--exclude-standard"],
        ] {
            same_subprocess(root, &args)?;
        }
        let nested = root.join("src/lib0/nested");
        fs::create_dir(&nested)?;
        git(
            &nested,
            &["init", "-q", "-b", "main", "--object-format", hash],
        )?;
        fs::write(nested.join("private"), "not listed")?;
        fs::write(root.join("src/lib2/f3"), "an edit\n")?;
        fs::remove_file(root.join("src/lib3/f4"))?;
        for i in 0..12 {
            let d = root.join(format!("src/lib{i}"));
            fs::create_dir_all(d.join("new/skip"))?;
            fs::write(d.join("new/.gitignore"), "!show.o\n")?;
            for path in [
                "new/hidden.o",
                "new/show.o",
                "new/skip/hidden",
                "keep.tmp",
                "omit.tmp",
                "a.local",
                "with space",
            ] {
                fs::write(d.join(path), "other\n")?;
            }
        }
        #[cfg(unix)]
        {
            use std::os::unix::{ffi::OsStrExt, fs::symlink};
            fs::remove_file(root.join("tracked-link"))?;
            symlink("src/lib0/f2", root.join("tracked-link"))?;
            symlink("src/lib1", root.join("link"))?;
            symlink("absent", root.join("src/lib1/dangling"))?;
            let raw = root.join(std::ffi::OsStr::from_bytes(b"src/lib1/nonutf8-\xff"));
            match fs::write(raw, "bytes") {
                Ok(()) => {}
                Err(error) if cfg!(target_os = "macos") && error.raw_os_error() == Some(92) => {
                    eprintln!("SKIP: {hash} non-UTF-8 filename refused by macOS: {error}");
                    // Keep non-ASCII quoting and NUL-delimited output in the matrix.
                    fs::write(root.join("src/lib1/utf8-\u{2603}"), "bytes")?;
                }
                Err(error) => return Err(error.into()),
            }
        }
        for args in [
            vec!["ls-files", "-o", "--exclude-standard"],
            vec!["ls-files", "-o", "--exclude-standard", "-z"],
            vec!["status", "--porcelain=v1"],
            vec!["status", "--porcelain=v1", "-uall", "-z"],
            vec!["diff", "--stat"],
        ] {
            same_subprocess(root, &args)?;
        }
    }
    Ok(())
}

#[cfg(all(debug_assertions, any(target_os = "linux", target_os = "macos")))]
#[test]
fn shared_clone_probes_once_when_reflinks_are_unavailable() -> Result {
    let tmp = fixture("sha1")?;
    let root = tmp.path();
    for i in 0..160 {
        fs::write(root.join(format!("leaf{i}")), format!("payload{i}\n"))?;
    }
    git(root, &["add", "."])?;
    git(root, &["commit", "-qm", "target"])?;
    let dest = tempfile::tempdir()?;
    git(
        root,
        &[
            "clone",
            "--shared",
            "-q",
            ".",
            dest.path().to_str().ok_or("temp path")?,
        ],
    )?;
    git(dest.path(), &["checkout", "--detach", "-q", "HEAD~1"])?;
    let mut command = std::process::Command::new(env!("CARGO_BIN_EXE_rgit"));
    command
        .current_dir(dest.path())
        .env("GIT_CONFIG_GLOBAL", dest.path().join("none"))
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("RGIT_TEST_COUNT_IO", "1")
        .args(["checkout", "-q", "--detach", "main"]);
    let out = command.output()?;
    let trace = String::from_utf8(out.stderr)?;
    assert!(out.status.success(), "{trace}");
    assert_eq!(
        trace.matches("rgit-test-io checkout-preflight 160").count(),
        1,
        "{trace}"
    );
    git(dest.path(), &["checkout", "--detach", "-q", "main~1"])?;
    let out = command
        .env("RGIT_FAILPOINT", "cow.before-clone:error")
        .output()?;
    let trace = String::from_utf8(out.stderr)?;
    assert!(out.status.success(), "{trace}");
    assert_eq!(trace.matches("rgit-test-io checkout-reflink 0").count(), 1);
    assert!(!trace.contains("rgit-test-io cow-index "));
    assert!(!trace.contains("rgit-test-io cow-materialize "));
    assert!(!trace.contains("rgit-test-io cow-sample "));
    assert_eq!(fs::read(dest.path().join("leaf90"))?, b"payload90\n");
    assert!(
        git(dest.path(), &["status", "--porcelain"])?
            .stdout
            .is_empty()
    );
    Ok(())
}
