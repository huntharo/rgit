//! Independent C Git fixtures for Wave 10, lane 2.
use crate::support::{Result, git, rgit, same};
use std::{fs, path::Path};

fn init(root: &Path, hash: &str) -> Result {
    git(
        root,
        &[
            "init",
            "-q",
            "-b",
            "main",
            &format!("--object-format={hash}"),
        ],
    )?;
    Ok(())
}

fn gitlink(root: &Path, hash: &str) -> Result {
    init(root, hash)?;
    git(root, &["commit", "--allow-empty", "-qm", "base"])?;
    let id = String::from_utf8(git(root, &["rev-parse", "HEAD"])?.stdout)?;
    git(
        root,
        &[
            "update-index",
            "--add",
            "--cacheinfo",
            &format!("160000,{},sub", id.trim()),
        ],
    )?;
    Ok(())
}

#[test]
fn historical_urls_are_inert_only_for_gitlink_inspection() -> Result {
    for hash in ["sha1", "sha256"] {
        let tmp = tempfile::tempdir()?;
        let root = tmp.path();
        gitlink(root, hash)?;
        let file = root.join(".gitmodules");
        let config = root.join(".git/config");
        let initial = fs::read(&config)?;
        for url in ["git://example.invalid/legacy", "ext::invalid", "-option"] {
            fs::write(
                &file,
                format!("[submodule \"m\"]\npath = sub\nurl = {url}\nignore = none\n"),
            )?;
            git(root, &["add", ".gitmodules"])?;
            for indexed in [false, true] {
                if indexed {
                    fs::remove_file(&file)?;
                }
                same(root, &["status", "--porcelain=v2"])?;
                same(root, &["diff", "--no-color"])?;
                same(root, &["diff", "--cached", "--submodule=log", "--", "sub"])?;
                for cmd in [
                    &["submodule", "init"][..],
                    &["submodule", "update", "--init"],
                    &["submodule", "update", "--init", "--remote"],
                    &["submodule", "add", "ext::invalid", "other"],
                    &["submodule", "sync"],
                ] {
                    let out = rgit(root, cmd)?;
                    assert_eq!(out.status.code(), Some(128), "{cmd:?} {out:?}");
                    assert!(
                        String::from_utf8_lossy(&out.stderr).contains("unsafe .gitmodules URL"),
                        "{cmd:?} {out:?}"
                    );
                    assert_eq!(fs::read(&config)?, initial);
                    assert!(!root.join(".git/modules").exists());
                }
            }
        }
        fs::write(
            &file,
            "[submodule \"m\"]\npath = sub\nurl = git://example.invalid/repo\nignore = all\n",
        )?;
        git(root, &["add", ".gitmodules"])?;
        // A configured ignore mode hides only the worktree deletion.
        same(root, &["status", "--porcelain=v2"])?;
        same(
            root,
            &["status", "--porcelain=v2", "--ignore-submodules=all"],
        )?;
        git(root, &["commit", "-qm", "track gitlink"])?;
        same(root, &["status", "--porcelain=v2"])?;
    }
    Ok(())
}

#[test]
fn inspection_keeps_path_and_file_checks() -> Result {
    for hash in ["sha1", "sha256"] {
        let tmp = tempfile::tempdir()?;
        let root = tmp.path();
        gitlink(root, hash)?;
        let file = root.join(".gitmodules");
        let refused = || -> Result {
            for args in [&["status", "--porcelain=v2"], &["diff", "--no-color"]] {
                let out = rgit(root, args)?;
                assert_eq!(out.status.code(), Some(128), "{args:?} {out:?}");
            }
            Ok(())
        };
        for path in ["../sub", "a/.git/b", ".gitmodules/nested"] {
            fs::write(
                &file,
                format!("[submodule \"m\"]\nurl = git://example.invalid/repo\npath = {path}\n"),
            )?;
            refused()?;
        }
        fs::File::create(&file)?.set_len(8 * 1024 * 1024 + 1)?;
        refused()?;
        fs::remove_file(&file)?;
        fs::create_dir(&file)?;
        refused()?;
        #[cfg(unix)]
        {
            fs::remove_dir(&file)?;
            std::os::unix::fs::symlink(".git/config", &file)?;
            refused()?;
        }
    }
    Ok(())
}

#[test]
fn octopus_aligns_parents_before_adding_context() -> Result {
    for hash in ["sha1", "sha256"] {
        let tmp = tempfile::tempdir()?;
        let root = tmp.path();
        init(root, hash)?;
        // A common tail changes which repeated lines qualify as anchors
        // in the first parent (DuckDB 858c748d). Cross the 1 KiB cut.
        for length in [1018, 1021, 2045] {
            let commit = |prefix: &str, parents: &[String]| -> Result<String> {
                fs::write(
                    root.join("file"),
                    format!("{prefix}last\nz\n{}\n", "x".repeat(length)),
                )?;
                git(root, &["add", "file"])?;
                let tree = String::from_utf8(git(root, &["write-tree"])?.stdout)?;
                let mut args = vec!["commit-tree", tree.trim(), "-m", "snapshot"];
                for id in parents {
                    args.extend(["-p", id]);
                }
                Ok(String::from_utf8(git(root, &args)?.stdout)?
                    .trim()
                    .to_owned())
            };
            let parents = [
                commit("a\na\na\nz\na\n", &[])?,
                commit("second\n", &[])?,
                commit("third\n", &[])?,
            ];
            let merge = commit("}\na\n}\nd\nd\nb\nb\nq\nb\nq\nq\nq\n\tc\n", &parents)?;
            for mode in ["--cc", "-c"] {
                same(
                    root,
                    &["show", mode, "--no-color", "--format=%H %P", &merge],
                )?;
            }
        }
    }
    Ok(())
}
