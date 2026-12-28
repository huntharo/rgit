//! Offline checks of the parser, preflight and bounded merge escape path.
use crate::common::{Result, git, git_command};
use rgit_core::Repository;
use std::{fs, path::Path};

fn init(root: &Path, hash: &str) -> Result {
    git(root, &["init", "-qb", "main", "--object-format", hash])?;
    git(root, &["config", "core.autocrlf", "false"])?;
    Ok(())
}

#[test]
fn dense_disjoint_and_overlapping_edits_outlive_the_kernel_budget() -> Result {
    // Repeated small changes separated by unique lines force successively
    // smaller histogram scans. Prove that this exercises the actual limit.
    use rgit_kernel::merge::{MergeError, merge_blob};
    for hash in ["sha1", "sha256"] {
        let dir = tempfile::tempdir()?;
        let root = dir.path();
        init(root, hash)?;
        let text = |prefix: &str, end: &str| {
            let mut data = String::new();
            for i in 0..3200 {
                data.push_str(&format!("{prefix}-{i}\nshared-{i}\n"));
            }
            data.push_str(end);
            data
        };
        let base = text("base", "unchanged\nend\n");
        let left = text("left", "unchanged\nend\n");
        for (name, contents) in [("main", &base), ("left", &left)] {
            if name == "left" {
                git(root, &["switch", "-qc", name])?;
            }
            fs::write(root.join("f"), contents)?;
            git(root, &["add", "f"])?;
            git(root, &["commit", "-qm", name])?;
        }
        for (name, prefix, conflict) in [("clean", "base", false), ("overlap", "right", true)] {
            let right = text(prefix, "unchanged\nnew end\n");
            assert_eq!(
                merge_blob(
                    base.as_bytes(),
                    left.as_bytes(),
                    right.as_bytes(),
                    b"L",
                    b"R"
                ),
                Err(MergeError::LineWorkLimit)
            );
            git(root, &["switch", "-qc", name, "main"])?;
            fs::write(root.join("f"), right)?;
            git(root, &["commit", "-qam", name])?;
            let args = ["merge-tree", "--write-tree", "--no-messages", "left", name];
            let oracle = git_command(root).args(args).output()?;
            assert_eq!(oracle.status.code(), Some(i32::from(conflict)));
            let got = Repository::discover(root)?.merge_tree(
                rgit_core::BStr::new(b"left"),
                rgit_core::BStr::new(name.as_bytes()),
                None,
            )?;
            assert_eq!(!got.conflicts.is_empty(), conflict);
            assert_eq!(
                got.id.to_string().as_bytes(),
                oracle
                    .stdout
                    .split(|&b| b == b'\n')
                    .next()
                    .ok_or("missing tree")?
            );
        }
    }
    Ok(())
}
