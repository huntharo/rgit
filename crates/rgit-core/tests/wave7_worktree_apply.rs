//! Worktree publication and patch selection at the library boundary.
use crate::common::{Result, git};
use rgit_core::write::{LocalRepository, SwitchTarget};
use std::fs;

fn branch_fixture(hash: &str) -> Result<tempfile::TempDir> {
    let dir = tempfile::tempdir()?;
    let root = dir.path();
    git(root, &["init", "-q", "-b", "main", "--object-format", hash])?;
    git(root, &["commit", "-q", "--allow-empty", "-m", "base"])?;
    git(root, &["switch", "-qc", "side"])?;
    fs::create_dir_all(root.join("one/two/three"))?;
    fs::write(root.join("one/two/three/file"), b"tracked\n")?;
    git(root, &["add", "."])?;
    git(root, &["commit", "-qm", "file"])?;
    Ok(dir)
}

#[test]
fn every_combination_of_untracked_siblings_stops_pruning_at_the_deepest() -> Result {
    for hash in ["sha1", "sha256"] {
        let dir = branch_fixture(hash)?;
        let root = dir.path();
        let levels = ["one", "one/two", "one/two/three"];
        for mask in 0..8 {
            for (i, name) in levels.iter().enumerate() {
                if mask & (1 << i) != 0 {
                    fs::write(root.join(name).join("extra"), [i as u8])?;
                }
            }
            LocalRepository::discover(root)?.switch(SwitchTarget::Existing(b"main"))?;
            assert!(root.is_dir());
            for (i, name) in levels.iter().enumerate() {
                let path = root.join(name);
                assert_eq!(path.is_dir(), mask >> i != 0, "{hash} {mask} {name}");
                if mask & (1 << i) != 0 {
                    assert_eq!(fs::read(path.join("extra"))?, [i as u8]);
                    fs::remove_file(path.join("extra"))?;
                }
            }
            LocalRepository::discover(root)?.switch(SwitchTarget::Existing(b"side"))?;
        }
    }
    Ok(())
}

#[cfg(all(feature = "failpoints", debug_assertions))]
#[test]
fn interrupted_checkout_retries_pruning() -> Result {
    if let Some(root) = std::env::var_os("RGIT_W7_CHECKOUT_ROOT") {
        let result = LocalRepository::discover(std::path::Path::new(&root))?
            .checkout(SwitchTarget::Existing(b"main"), false);
        assert!(result.is_err());
        return Ok(());
    }
    for hash in ["sha1", "sha256"] {
        let dir = branch_fixture(hash)?;
        let root = dir.path();
        let out = std::process::Command::new(std::env::current_exe()?)
            .args([
                "--exact",
                "wave7_worktree_apply::interrupted_checkout_retries_pruning",
            ])
            .env("RGIT_W7_CHECKOUT_ROOT", root)
            .env("RGIT_FAILPOINT", "checkout.after-leaf:error")
            .output()?;
        assert!(out.status.success(), "{out:?}");
        assert!(root.join("one/two/three").is_dir());
        assert!(!root.join("one/two/three/file").exists());
        assert!(root.join(".git/checkout-projection.rgit").is_file());
        LocalRepository::discover(root)?.checkout(SwitchTarget::Existing(b"main"), false)?;
        assert!(!root.join("one").exists());
        assert!(!root.join(".git/checkout-projection.rgit").exists());
        assert_eq!(git(root, &["branch", "--show-current"])?.stdout, b"main\n");
        git(root, &["fsck", "--strict"])?;
    }
    Ok(())
}
