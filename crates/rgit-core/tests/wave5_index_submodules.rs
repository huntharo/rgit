//! Index-to-tree projection and publication boundaries.
use crate::common::{Result, git};
use rgit_core::{Error, Repository};
use std::fs;

const FORMATS: [&str; 2] = ["sha1", "sha256"];

#[test]
fn unsafe_prefixes_fail_before_index_refresh() -> Result {
    for format in FORMATS {
        let dir = tempfile::tempdir()?;
        let root = dir.path();
        git(
            root,
            &["init", "-q", "-b", "main", "--object-format", format],
        )?;
        fs::write(root.join("file"), b"content")?;
        git(root, &["add", "file"])?;
        let before = fs::read(root.join(".git/index"))?;
        let repo = Repository::discover(root)?;
        for prefix in [b".".as_slice(), b"..", b".git", b"sub/../x", b"x\0y"] {
            assert!(matches!(
                repo.write_tree(false, Some(prefix)),
                Err(Error::InvalidPath(_))
            ));
        }
        assert_eq!(fs::read(root.join(".git/index"))?, before);
    }
    Ok(())
}
