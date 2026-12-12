//! Worktree inspection parity with an independently staged C Git index.
#[cfg(unix)]
use crate::support::rgit;
use crate::support::{Result, git, same};
use std::{fs, path::Path};

// A size mismatch can make C Git status report a change without cleaning
// the bytes. Start from a stat-less index to compare content decisions.
fn compare_content(root: &Path) -> Result {
    git(root, &["read-tree", "--empty"])?;
    git(root, &["read-tree", "HEAD"])?;
    same(root, &["diff", "--name-only"])?;
    same(root, &["status", "--porcelain=v1"])
}

#[test]
fn nested_siblings_match_git_across_hashes_and_ref_stores() -> Result {
    for hash in ["sha1", "sha256"] {
        for refs in ["files", "reftable"] {
            let tmp = tempfile::tempdir()?;
            let root = tmp.path();
            git(
                root,
                &[
                    "init",
                    "-qb",
                    "main",
                    "--object-format",
                    hash,
                    "--ref-format",
                    refs,
                ],
            )?;
            git(root, &["config", "rgit.apfsGenCache", "never"])?;
            git(root, &["config", "core.safecrlf", "false"])?;
            fs::write(root.join(".gitattributes"), b"* text=auto\n")?;
            for branch in ["a/b/c", "a/b/c2", "a/b2/c"] {
                let dir = root.join(branch);
                fs::create_dir_all(&dir)?;
                fs::write(dir.join(".gitattributes"), b"*.txt text eol=lf ident\n")?;
                for i in 0..10 {
                    fs::write(dir.join(format!("{i}.txt")), b"$Id$\nline\n")?;
                }
            }
            git(root, &["add", "."])?;
            git(root, &["commit", "-qm", "base"])?;
            fs::write(root.join("a/b/c/1.txt"), b"$Id: expanded $\r\nline\r\n")?;
            fs::write(root.join("a/b/c2/2.txt"), b"$Id: expanded $\r\nchanged\r\n")?;
            fs::remove_file(root.join("a/b2/c/3.txt"))?;
            fs::write(root.join("a/b/c/new"), b"new")?;
            compare_content(root)?;
        }
    }
    Ok(())
}

#[test]
fn automatic_clean_matches_git_at_nul_and_control_boundaries() -> Result {
    let tmp = tempfile::tempdir()?;
    let root = tmp.path();
    git(root, &["init", "-qb", "main"])?;
    git(root, &["config", "core.safecrlf", "false"])?;
    fs::write(root.join(".gitattributes"), b"*.dat text=auto eol=lf\n")?;
    // Start with LF in the index so the existing-CRLF guard cannot
    // mask a misclassification. Only binary paths should appear dirty.
    let mut paths = Vec::new();
    for len in [127, 128, 7999, 8000, 8001] {
        for byte in [0, 1, 13, 127, 255] {
            let path = root.join(format!("{len}-{byte}.dat"));
            let mut data = vec![b'x'; len];
            data.push(byte);
            data.extend_from_slice(b"\n\n");
            fs::write(&path, &data)?;
            data.insert(data.len() - 1, b'\r');
            paths.push((path, data));
        }
    }
    git(root, &["add", "."])?;
    git(root, &["commit", "-qm", "automatic conversion"])?;
    for (path, data) in paths {
        fs::write(path, data)?;
    }
    let changed = String::from_utf8(git(root, &["diff", "--name-only"])?.stdout)?;
    for offset in [7999, 8000, 8001] {
        assert!(
            changed
                .lines()
                .any(|path| path == format!("{offset}-0.dat"))
        );
    }
    assert!(changed.lines().any(|path| path == "127-1.dat"));
    assert!(!changed.lines().any(|path| path == "128-1.dat"));
    assert!(!changed.contains("8000-255.dat"));
    compare_content(root)
}

#[cfg(unix)]
#[test]
fn worktree_inspection_rejects_symlinked_parents() -> Result {
    let tmp = tempfile::tempdir()?;
    let outside = tempfile::tempdir()?;
    let root = tmp.path();
    git(root, &["init", "-qb", "main"])?;
    fs::create_dir_all(root.join("a/b/c"))?;
    fs::write(root.join("a/b/c/file"), b"tracked")?;
    git(root, &["add", "."])?;
    git(root, &["commit", "-qm", "base"])?;
    fs::rename(root.join("a/b"), root.join("original"))?;
    fs::create_dir(outside.path().join("c"))?;
    fs::write(outside.path().join("c/file"), b"outside sentinel")?;
    std::os::unix::fs::symlink(outside.path(), root.join("a/b"))?;
    for args in [["diff", "--name-only"], ["status", "--porcelain=v1"]] {
        let out = rgit(root, &args)?;
        assert!(!out.status.success(), "{args:?}");
        assert!(
            String::from_utf8_lossy(&out.stderr).contains("symlinked tracked parent"),
            "{out:?}"
        );
        assert!(out.stdout.is_empty());
    }
    Ok(())
}
