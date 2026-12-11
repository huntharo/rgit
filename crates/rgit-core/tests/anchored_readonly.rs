//! Black-box compatibility oracles for input read through inspection anchors.
use crate::common;

use std::fs;

use common::{Result, git};
use rgit_core::{BStr, Repository, UntrackedMode};

#[test]
fn anchored_common_attributes_take_precedence_over_nested_attributes() -> Result {
    let temp = tempfile::tempdir()?;
    let root = temp.path();
    git(root, &["init", "-q"])?;
    git(root, &["config", "core.autocrlf", "false"])?;
    fs::create_dir(root.join("sub"))?;
    fs::write(root.join("sub/.gitattributes"), b"f -text\n")?;
    fs::write(root.join(".git/info/attributes"), b"* text\n")?;
    fs::write(root.join("sub/f"), b"old\n")?;
    git(root, &["add", "."])?;
    git(root, &["commit", "-qm", "base"])?;
    fs::write(root.join("sub/f"), b"old\r\n")?;

    let repo = Repository::discover(root)?;
    assert!(git(root, &["diff", "--name-only"])?.stdout.is_empty());
    assert!(repo.diff_entries(false)?.is_empty());
    assert!(repo.status(UntrackedMode::None)?.is_empty());

    fs::write(root.join(".git/info/attributes"), b"other text\n")?;
    assert_eq!(git(root, &["diff", "--name-only"])?.stdout, b"sub/f\n");
    assert_eq!(repo.diff_entries(false)?[0].path, b"sub/f");
    assert_eq!(repo.status(UntrackedMode::None)?[0].path, b"sub/f");
    Ok(())
}

#[test]
fn anchored_pack_lookup_uses_a_multi_pack_index_without_individual_indexes() -> Result {
    for hash in ["sha1", "sha256"] {
        let temp = tempfile::tempdir()?;
        let root = temp.path();
        git(root, &["init", "-q", "--object-format", hash])?;
        fs::write(root.join("packed"), b"base\n")?;
        git(root, &["add", "packed"])?;
        git(root, &["commit", "-qm", "base"])?;
        git(root, &["repack", "-ad"])?;
        git(root, &["prune-packed"])?;
        git(root, &["multi-pack-index", "write"])?;
        let tree = git(root, &["ls-tree", "-r", "HEAD"])?;
        let mut removed = 0;
        for file in fs::read_dir(root.join(".git/objects/pack"))? {
            let path = file?.path();
            if path.extension().is_some_and(|suffix| suffix == "idx") {
                fs::remove_file(path)?;
                removed += 1;
            }
        }
        assert_eq!(removed, 1);
        let repo = Repository::discover(root)?;
        let entries = repo.tree_entries(BStr::new(b"HEAD"))?;
        assert_eq!(entries.len(), 1);
        assert_eq!(
            format!("{:o} blob {}\tpacked\n", entries[0].mode, entries[0].id).as_bytes(),
            tree.stdout
        );
        fs::write(root.join("packed"), b"changed\n")?;
        let patch = repo.diff_patch(false)?;
        assert!(patch.ends_with(b"-base\n+changed\n"));
    }
    Ok(())
}
