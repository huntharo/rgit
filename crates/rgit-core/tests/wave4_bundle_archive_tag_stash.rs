//! Local interchange and staged stash invariants.
use crate::common::{Result, git};
use rgit_core::{BStr, Repository, archive::ArchiveFormat};
use std::fs;

#[test]
fn archive_mask_applies_to_prefix_directories_and_files_only() -> Result {
    let dir = tempfile::tempdir()?;
    let root = dir.path();
    git(root, &["init", "-b", "main"])?;
    fs::write(root.join("file"), b"data")?;
    git(root, &["add", "file"])?;
    git(root, &["commit", "-m", "base"])?;
    for mask in [0, 2, 0o22, 0o77, 0o111, 0o777] {
        git(root, &["config", "tar.umask", &format!("{mask:04o}")])?;
        let repo = Repository::discover_history(root)?;
        let tar = repo.archive(BStr::new(b"HEAD"), b"src/", &[], ArchiveFormat::Tar)?;
        for (block, expected) in [(0, 0o666), (2, 0o777 & !mask), (3, 0o666 & !mask)] {
            let start = block * 512 + 100;
            assert_eq!(
                &tar[start..start + 8],
                format!("{expected:07o}\0").as_bytes()
            );
        }
    }
    git(root, &["config", "tar.umask", "user"])?;
    let repo = Repository::discover_history(root)?;
    let head = BStr::new(b"HEAD");
    assert!(matches!(
        repo.archive(head, b"src/", &[], ArchiveFormat::Tar),
        Err(rgit_core::Error::UnsupportedCapability(_))
    ));
    let tar = repo.archive_with(
        head,
        b"src/",
        &[],
        ArchiveFormat::Tar,
        rgit_core::archive::ArchiveOptions {
            user_umask: Some(0o077),
            ..Default::default()
        },
    )?;
    assert_eq!(&tar[3 * 512 + 100..3 * 512 + 108], b"0000600\0");
    Ok(())
}

use rgit_core::{
    store::odb::{odb_perf_counters, reset_odb_perf_counters},
    write::{
        self, CommitRequest, InitOptions, LocalRepository, ObjectFormat, RefFormat, Signature,
        StashFiles,
    },
};

fn identity() -> Signature {
    Signature {
        name: b"Test".to_vec(),
        email: b"test@example.invalid".to_vec(),
        seconds: 1_767_225_600,
        offset_minutes: 0,
    }
}

fn commit(repo: &Repository, n: usize) -> Result {
    repo.commit(&CommitRequest {
        message: format!("change {n}\n").into_bytes(),
        author: identity(),
        committer: identity(),
        allow_empty: true,
    })?;
    Ok(())
}

#[test]
fn verify_probes_only_prerequisites_as_history_grows() -> Result {
    for object_format in [ObjectFormat::Sha1, ObjectFormat::Sha256] {
        let dir = tempfile::tempdir()?;
        let root = dir.path();
        let repo = write::init(
            root,
            &InitOptions {
                object_format,
                ..Default::default()
            },
        )?;
        let mut depth = 0;
        for count in [2, 20, 200] {
            while depth < count {
                commit(&repo, depth)?;
                depth += 1;
            }
            let bytes = repo.create_bundle(&[b"HEAD~1..HEAD".to_vec(), b"HEAD".to_vec()])?;
            let file = root.join("range");
            fs::write(&file, &bytes)?;
            reset_odb_perf_counters();
            let header = repo.verify_bundle(fs::File::open(&file)?)?;
            assert_eq!(header.prerequisites.len(), 1);
            let probes = odb_perf_counters().loose_probes;
            assert!(
                (1..=3).contains(&probes),
                "{object_format:?} {depth}: {probes}"
            );
            let mut damaged = bytes;
            *damaged.last_mut().ok_or("pack trailer")? ^= 1;
            fs::write(&file, damaged)?;
            assert!(repo.verify_bundle(fs::File::open(&file)?).is_err());
        }
    }
    Ok(())
}

#[test]
fn staged_snapshot_model_and_lock_ownership() -> Result {
    for hash in [ObjectFormat::Sha1, ObjectFormat::Sha256] {
        for refs in [RefFormat::Files, RefFormat::Reftable] {
            let dir = tempfile::tempdir()?;
            let root = dir.path();
            let repo = write::init_with_ref_format(
                root,
                &InitOptions {
                    object_format: hash,
                    ..Default::default()
                },
                refs,
            )?;
            let tracked = root.join("tracked");
            let dirty = root.join("dirty");
            fs::write(&tracked, b"base")?;
            fs::write(&dirty, b"initial")?;
            repo.add(&[BStr::new(b"tracked"), BStr::new(b"dirty")])?;
            commit(&repo, 1)?;
            let local = LocalRepository::discover_tags(root)?;
            fs::write(&dirty, b"unstaged")?;
            fs::write(root.join("private"), b"untracked")?;
            for n in 0..4 {
                let staged = format!("version {n}");
                fs::write(&tracked, &staged)?;
                repo.add(&[BStr::new(b"tracked")])?;
                let push = || {
                    local.push_stash_paths(
                        Some(b"st"),
                        StashFiles::Staged,
                        false,
                        &identity(),
                        &identity(),
                        &[],
                    )
                };
                let lock = root.join(".git/index.lock");
                fs::write(&lock, b"another writer")?;
                assert!(push().is_err());
                assert_eq!(fs::read(&lock)?, b"another writer");
                assert!(local.stashes()?.is_empty());
                fs::remove_file(lock)?;
                assert!(push()?.is_some());
                assert_eq!(fs::read(&tracked)?, b"base");
                assert_eq!(fs::read(&dirty)?, b"unstaged");
                assert_eq!(fs::read(root.join("private"))?, b"untracked");
                assert!(local.apply_stash(0, true, n % 2 == 0)?.is_some());
                assert_eq!(fs::read(&tracked)?, staged.as_bytes());
                assert!(local.stashes()?.is_empty());
            }
        }
    }
    Ok(())
}

#[cfg(all(feature = "failpoints", debug_assertions))]
#[test]
fn staged_crash_after_save_keeps_index_and_recovery_entry() -> Result {
    const CHILD: &str = "RGIT_TEST_STAGED_RECOVERY_ROOT";
    if let Some(root) = std::env::var_os(CHILD) {
        let local = LocalRepository::discover_tags(std::path::Path::new(&root))?;
        local.push_stash_paths(
            Some(b"crash"),
            StashFiles::Staged,
            false,
            &identity(),
            &identity(),
            &[],
        )?;
        return Err("staged save did not reach its failpoint".into());
    }
    for cut in ["stash.after-save", "stash.after-worktree"] {
        for refs in [RefFormat::Files, RefFormat::Reftable] {
            let dir = tempfile::tempdir()?;
            let root = dir.path();
            let repo = write::init_with_ref_format(root, &InitOptions::default(), refs)?;
            commit(&repo, 1)?;
            fs::write(root.join("tracked"), b"index")?;
            repo.add(&[BStr::new(b"tracked")])?;
            let before = fs::read(root.join(".git/index"))?;
            let child = std::process::Command::new(std::env::current_exe()?)
            .args(["--exact", "wave4_bundle_archive_tag_stash::staged_crash_after_save_keeps_index_and_recovery_entry"])
            .current_dir(root)
            .env(CHILD, root)
            .env("RGIT_FAILPOINT", cut)
            .output()?;
            assert!(!child.status.success(), "{child:?}");
            assert!(root.join(".git/index.lock").exists(), "{child:?}");
            assert_eq!(fs::read(root.join(".git/index"))?, before);
            if cut == "stash.after-save" {
                assert_eq!(fs::read(root.join("tracked"))?, b"index");
            } else {
                assert!(!root.join("tracked").exists());
            }
            assert_eq!(git(root, &["show", "stash:tracked"])?.stdout, b"index");
            assert_eq!(git(root, &["show", "stash^2:tracked"])?.stdout, b"index");
            let local = LocalRepository::discover_tags(root)?;
            assert_eq!(local.stashes()?.len(), 1);
            // Reopening cannot silently break the crashed writer's lock.
            assert!(root.join(".git/index.lock").exists());
        }
    }
    Ok(())
}
