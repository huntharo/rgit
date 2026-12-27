//! Black-box comparisons on file/directory replacements and conflicts.
use crate::support::{Result, git, same};
use std::{fs, path::Path};

fn init(root: &Path, hash: &str) -> Result {
    git(root, &["init", "-qb", "main", "--object-format", hash])?;
    git(root, &["config", "core.autocrlf", "false"])?;
    Ok(())
}

#[test]
fn status_hides_only_the_collapsed_tracked_name() -> Result {
    for hash in ["sha1", "sha256"] {
        let dir = tempfile::tempdir()?;
        let root = dir.path();
        init(root, hash)?;
        fs::create_dir(root.join("nested"))?;
        let replaced = ["empty", "ignored", "matched", "nested/leaf", "sub_or_file"];
        for path in replaced.into_iter().chain(["nested/leaf-other", "changed"]) {
            fs::write(root.join(path), "base\n")?;
        }
        fs::write(root.join(".gitignore"), "*.hidden\nmatched/\n")?;
        git(root, &["add", "."])?;
        git(root, &["commit", "-qm", "base"])?;
        for path in replaced {
            fs::remove_file(root.join(path))?;
            fs::create_dir(root.join(path))?;
        }
        fs::create_dir(root.join("sub_or_file/sub"))?;
        for path in [
            "changed",
            "ignored/x.hidden",
            "matched/file",
            "nested/leaf/child",
            "nested/sibling",
            "sub_or_file/inner.txt",
            "sub_or_file/x.hidden",
            "sub_or_file/sub/file",
        ] {
            fs::write(root.join(path), "content\n")?;
        }
        for cache in ["false", "true"] {
            git(root, &["config", "core.untrackedCache", cache])?;
            for options in [
                &["--porcelain"][..],
                &["--porcelain", "-z"],
                &["--porcelain=v2", "-unormal"],
                &["--porcelain=v2", "-z", "-uall"],
                &["--porcelain", "-uno"],
                &["--porcelain", "--ignored"],
                &["--porcelain", "--ignored=matching"],
                &["--porcelain", "-z", "--ignored", "-uall"],
                &["--porcelain", "--", "nested"],
                &["--porcelain", "--", "sub_or_file/inner.txt"],
            ] {
                same(root, &[&["status"], options].concat())?;
            }
        }
    }
    Ok(())
}
