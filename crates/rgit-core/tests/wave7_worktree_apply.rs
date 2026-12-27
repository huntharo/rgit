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

#[test]
fn merge_log_names_the_remaining_target_even_without_commit_identity() -> Result {
    use rgit_core::{
        Repository,
        write::{MergePolicy, MergeRequest, MergeSettings, Signature},
    };
    for hash in ["sha1", "sha256"] {
        let dir = branch_fixture(hash)?;
        let root = dir.path();
        git(root, &["switch", "-q", "main"])?;
        let request = MergeRequest {
            reflog_committer: Some(Signature {
                name: b"Test".to_vec(),
                email: b"test@example.invalid".to_vec(),
                seconds: 1_700_000_000,
                offset_minutes: 0,
            }),
            ..MergeRequest::default()
        };
        Repository::discover_integration(root)?.merge_heads_with_request(
            &[b"HEAD", b"side", b"side"],
            MergePolicy::FastForward,
            &request,
            None,
            None,
            &MergeSettings::default(),
            &mut |_, _| {},
        )?;
        for log in ["HEAD", "refs/heads/main"] {
            let bytes = fs::read(root.join(".git/logs").join(log))?;
            assert!(bytes.ends_with(b"\tmerge side: Fast-forward\n"));
        }
    }
    Ok(())
}

#[test]
fn apply_filters_follow_first_match_for_every_short_rule_sequence() -> Result {
    let patch = b"diff --git a/old.h b/nested/deep/file.txt\nsimilarity index 100%\nrename from old.h\nrename to nested/deep/file.txt\n";
    for reverse in [false, true] {
        let parsed = rgit_core::patch_exchange::parse(patch, 1, reverse)?;
        let [file] = parsed.as_slice() else {
            return Err("expected one rename".into());
        };
        let patterns: &[(&[u8], bool)] = &[
            (b"*.txt", !reverse),
            (b"old.h", reverse),
            (b"file.txt", false),
            (b"nested?deep/[!a-c]*.txt", !reverse),
            (b"*", true),
            (b"nested/*file.txt", !reverse),
            (b"nested/", false),
        ];
        // The independent model starts with the default and folds from the
        // last rule back to the first, using known membership of both names.
        for seed in 0..(2 * patterns.len()).pow(3) {
            let mut value = seed;
            let mut rules = Vec::new();
            let mut expected = None;
            let mut default = true;
            for _ in 0..3 {
                let include = value % 2 == 0;
                let (pattern, matches) = patterns[value / 2 % patterns.len()];
                value /= 2 * patterns.len();
                rules.push((include, pattern));
                if matches {
                    expected = Some(include);
                }
                default &= !include;
            }
            rules.reverse();
            assert_eq!(
                file.matches_apply_patterns(&rules),
                expected.unwrap_or(default),
                "{seed} {reverse}"
            );
        }
    }
    Ok(())
}

#[test]
fn checkout_classifies_only_preflight_overwrites_as_conflicts() -> Result {
    for hash in ["sha1", "sha256"] {
        let dir = branch_fixture(hash)?;
        let root = dir.path();
        let path = root.join("one/two/three/file");
        fs::write(&path, b"mine\n")?;
        let repo = LocalRepository::discover(root)?;
        for target in ["missing", "main"] {
            let snapshot = || -> Result<_> {
                Ok((
                    fs::read(root.join(".git/HEAD"))?,
                    fs::read(root.join(".git/index"))?,
                    fs::read(root.join(".git/logs/HEAD"))?,
                    fs::read(&path)?,
                ))
            };
            let before = snapshot()?;
            let error = repo
                .switch(SwitchTarget::Existing(target.as_bytes()))
                .err()
                .ok_or("expected refusal")?;
            assert_eq!(error.is_checkout_conflict(), target == "main");
            assert_eq!(snapshot()?, before);
        }
    }
    Ok(())
}
