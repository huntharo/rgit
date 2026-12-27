//! Worktree classification, conflict projection and replay budgets.
use crate::common::{Result, git};
use rgit_core::{IgnoredMode, Repository, StatusOptions, UntrackedMode};
use std::{fs, path::Path};

fn init(root: &Path, hash: &str) -> Result {
    git(root, &["init", "-qb", "main", "--object-format", hash])?;
    git(root, &["config", "core.autocrlf", "false"])?;
    Ok(())
}

#[test]
fn replacement_directory_rows_follow_the_index_and_untracked_mode() -> Result {
    for hash in ["sha1", "sha256"] {
        let temp = tempfile::tempdir()?;
        let root = temp.path();
        init(root, hash)?;
        fs::create_dir(root.join("p"))?;
        for path in ["p/file", "p/file-other"] {
            fs::write(root.join(path), "base\n")?;
        }
        fs::write(root.join(".gitignore"), "*.ignored\n")?;
        git(root, &["add", "."])?;
        git(root, &["commit", "-qm", "base"])?;
        let leaf = root.join("p/file");
        fs::remove_file(&leaf)?;
        fs::create_dir(&leaf)?;
        let repo = Repository::discover(root)?;
        // Exhaust both possible leaf populations, including an empty
        // directory, before and after staging the deletion.
        for indexed in [true, false] {
            if !indexed {
                git(root, &["rm", "--cached", "p/file"])?;
            }
            for mask in [0, 1, 3, 2] {
                for (bit, name) in [(1, "hidden.ignored"), (2, "child")] {
                    let path = leaf.join(name);
                    if mask & bit != 0 {
                        fs::write(path, "new\n")?;
                    } else if path.exists() {
                        fs::remove_file(path)?;
                    }
                }
                for mode in [
                    UntrackedMode::None,
                    UntrackedMode::Normal,
                    UntrackedMode::All,
                ] {
                    let status = repo.status_report(StatusOptions {
                        untracked: mode,
                        ignored: IgnoredMode::No,
                        ..Default::default()
                    })?;
                    let [change] = status.tracked.as_slice() else {
                        return Err(format!("unexpected status: {status:?}").into());
                    };
                    assert_eq!(change.entry.path, b"p/file");
                    assert_eq!(
                        if indexed {
                            change.entry.worktree
                        } else {
                            change.entry.index
                        },
                        b'D'
                    );
                    let expected = match (mode, indexed, mask & 2 != 0) {
                        (UntrackedMode::All, _, true) => vec![b"p/file/child".to_vec()],
                        (UntrackedMode::Normal, false, true) => vec![b"p/file/".to_vec()],
                        _ => vec![],
                    };
                    assert_eq!(
                        status.untracked, expected,
                        "{hash} {mode:?} {indexed} {mask}"
                    );
                }
            }
        }
    }
    Ok(())
}
