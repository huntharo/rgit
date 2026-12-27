//! Independent C Git comparisons for special index rows and gitlinks.
use crate::support::{Result, fixture, git, git_command, rgit};
use std::fs;

const FORMATS: [&str; 2] = ["sha1", "sha256"];

#[test]
fn write_tree_dot_reports_a_missing_prefix_without_relaxing_path_checks() -> Result {
    for format in FORMATS {
        let dir = fixture(format)?;
        let root = dir.path();
        fs::create_dir(root.join("sub"))?;
        fs::write(root.join("sub/file"), b"nested")?;
        git(root, &["add", "sub"])?;
        for arg in ["--prefix=.", "--prefix=./", "--prefix=sub", "--prefix=sub/"] {
            let args = ["write-tree", arg];
            let expected = git_command(root).args(args).output()?;
            let actual = rgit(root, &args)?;
            assert_eq!(actual.status.code(), expected.status.code(), "{arg}");
            assert_eq!(actual.stdout, expected.stdout, "{arg}");
            assert_eq!(actual.stderr, expected.stderr, "{arg}");
        }
        for arg in ["--prefix=..", "--prefix=sub/../sub", "--prefix=.git"] {
            let out = rgit(root, &["write-tree", arg])?;
            assert_eq!(out.status.code(), Some(128));
            assert!(String::from_utf8_lossy(&out.stderr).contains("unsafe repository path"));
        }
    }
    Ok(())
}
