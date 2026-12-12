//! With core.symlinks=false, both real symlinks and target-text files
//! tracked as symlinks retain mode 120000. Compare C Git index entries.
use crate::common;

use std::fs;
use std::path::Path;

use common::{Result, fsck, git, git_command};
use rgit_core::{BStr, Error, Repository};
use tempfile::{TempDir, tempdir};

const HASHES: [&str; 2] = ["sha1", "sha256"];

fn repo(hash: &str) -> Result<TempDir> {
    let root = tempdir()?;
    git(
        root.path(),
        &["init", "-q", "-b", "main", "--object-format", hash],
    )?;
    git(root.path(), &["config", "core.symlinks", "false"])?;
    git(root.path(), &["config", "maintenance.auto", "false"])?;
    Ok(root)
}

fn add(root: &Path, paths: &[&str]) -> std::result::Result<(), Error> {
    let repo = Repository::discover(root)?;
    let paths: Vec<&BStr> = paths
        .iter()
        .map(|path| BStr::new(path.as_bytes()))
        .collect();
    repo.add(&paths).map(|_| ())
}

fn staged(root: &Path) -> Result<Vec<u8>> {
    Ok(git(root, &["ls-files", "-s"])?.stdout)
}

#[test]
fn regular_paths_stage_like_c_git() -> Result {
    for hash in HASHES {
        let ours = repo(hash)?;
        let theirs = repo(hash)?;
        for root in [ours.path(), theirs.path()] {
            fs::create_dir(root.join("dir"))?;
            fs::write(root.join("regular.txt"), b"regular\n")?;
            fs::write(root.join("dir/nested.txt"), b"nested\n")?;
        }
        add(ours.path(), &["regular.txt", "dir"])?;
        git(theirs.path(), &["add", "regular.txt", "dir"])?;
        assert_eq!(staged(ours.path())?, staged(theirs.path())?, "{hash}");
        assert!(!staged(ours.path())?.is_empty(), "{hash}");
        fsck(ours.path())?;
    }
    Ok(())
}

#[test]
fn tracked_link_stages_edited_target_text() -> Result {
    for hash in HASHES {
        let root = repo(hash)?;
        let path = root.path();
        // How C Git checks out a symlink with core.symlinks=false: index mode
        // 120000, worktree file holding the target text.
        let mut hash_object = git_command(path);
        let output = hash_object
            .args(["hash-object", "-w", "--stdin"])
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .spawn()
            .and_then(|mut child| {
                use std::io::Write;
                child
                    .stdin
                    .take()
                    .ok_or_else(|| std::io::Error::other("no stdin"))?
                    .write_all(b"target.txt")?;
                child.wait_with_output()
            })?;
        assert!(output.status.success(), "{hash}");
        let blob = String::from_utf8(output.stdout)?.trim().to_owned();
        git(
            path,
            &[
                "update-index",
                "--add",
                "--cacheinfo",
                &format!("120000,{blob},link"),
            ],
        )?;
        fs::write(path.join("sibling.txt"), b"sibling\n")?;
        // Edit the link text so a successful add would have to write a blob.
        fs::write(path.join("link"), b"other-target.txt")?;

        let index = fs::read(path.join(".git/index"))?;
        add(path, &["sibling.txt", "link"])?;
        let actual = staged(path)?;
        fs::write(path.join(".git/index"), index)?;
        git(path, &["add", "sibling.txt", "link"])?;
        assert_eq!(actual, staged(path)?, "{hash}");
        assert_eq!(
            git(path, &["cat-file", "blob", ":link"])?.stdout,
            b"other-target.txt"
        );
        fsck(path)?;
    }
    Ok(())
}

#[cfg(unix)]
#[test]
fn actual_link_stages_target_without_following() -> Result {
    for hash in HASHES {
        let root = repo(hash)?;
        let path = root.path();
        fs::write(path.join("target.txt"), b"target\n")?;
        fs::write(path.join("sibling.txt"), b"sibling\n")?;
        std::os::unix::fs::symlink("target.txt", path.join("link"))?;

        add(path, &["."])?;
        let actual = staged(path)?;
        fs::remove_file(path.join(".git/index"))?;
        git(path, &["add", "."])?;
        assert_eq!(actual, staged(path)?, "{hash}");
        assert_eq!(
            git(path, &["cat-file", "blob", ":link"])?.stdout,
            b"target.txt"
        );
        fsck(path)?;
    }
    Ok(())
}
