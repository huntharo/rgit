//! W11-P4. Use Git's original index and a separately staged tree as oracles.
use crate::support::{Result, git, rgit};
use std::{fs, path::Path};

const APPLY: &[&str] = &["apply", "--index", ".git/edit.patch"];

fn fixture(root: &Path, hash: &str, version: &str) -> Result<Vec<u8>> {
    git(root, &["init", "-qb", "main", "--object-format", hash])?;
    git(root, &["config", "core.autocrlf", "false"])?;
    git(root, &["config", "index.version", version])?;
    fs::create_dir_all(root.join("untouched/sub"))?;
    fs::write(root.join("untouched/sub/cold"), b"cold\n")?;
    fs::write(root.join("mapped"), b"before\n")?;
    git(root, &["add", "."])?;
    git(root, &["commit", "-qm", "base"])?;
    fs::write(root.join("mapped"), b"after\n")?;
    fs::write(root.join(".git/edit.patch"), git(root, &["diff"])?.stdout)?;
    git(root, &["add", "mapped"])?;
    let tree = git(root, &["write-tree"])?.stdout;
    git(root, &["reset", "--hard", "-q"])?;
    git(root, &["write-tree"])?;
    Ok(tree)
}

fn candidate(root: &Path, args: &[&str]) -> Result<Vec<u8>> {
    let result = rgit(root, args)?;
    assert!(result.status.success(), "{args:?} {result:?}");
    Ok(result.stdout)
}

#[test]
fn apply_refresh_and_commit_match_independent_git_tree() -> Result {
    for hash in ["sha1", "sha256"] {
        for version in ["2", "4"] {
            let tmp = tempfile::tempdir()?;
            let root = tmp.path();
            let expected = fixture(root, hash, version)?;
            let path = root.join(".git/index");
            let before = fs::read(&path)?;
            candidate(root, APPLY)?;
            let patched = fs::read(&path)?;
            assert_eq!(&patched[..12], &before[..12]);
            assert_eq!(
                candidate(root, &["write-tree", "--prefix=untouched/"])?,
                git(root, &["rev-parse", "HEAD:untouched"])?.stdout
            );
            assert_eq!(fs::read(&path)?, patched);
            assert_eq!(candidate(root, &["write-tree"])?, expected);
            let refreshed = fs::read(&path)?;
            assert_eq!(&refreshed[..12], &before[..12]);
            for tag in [b"IEOT", b"EOIE"] {
                if before.windows(4).any(|w| w == tag) {
                    assert!(refreshed.windows(4).any(|w| w == tag));
                }
            }
            assert_eq!(git(root, &["write-tree"])?.stdout, expected);
            assert_eq!(fs::read(&path)?, refreshed);
            git(root, &["config", "user.name", "Test"])?;
            git(root, &["config", "user.email", "test@example.invalid"])?;
            candidate(root, &["commit", "-m", "edit"])?;
            assert_eq!(git(root, &["rev-parse", "HEAD^{tree}"])?.stdout, expected);
            assert!(git(root, &["status", "--porcelain"])?.stdout.is_empty());
            git(root, &["fsck", "--strict", "--no-dangling"])?;
        }
    }
    Ok(())
}

#[cfg(debug_assertions)]
#[test]
fn compact_journal_replays_and_refresh_respects_foreign_lock() -> Result {
    use crate::lifecycle_support::crash::crash;
    for hash in ["sha1", "sha256"] {
        for cut in [
            "apply.journal-header-written",
            "apply.journal-published",
            "apply.worktree-published",
            "apply.index-published",
        ] {
            let tmp = tempfile::tempdir()?;
            let root = tmp.path();
            fixture(root, hash, "4")?;
            git(root, &["config", "core.fsync", "all"])?;
            let blob = String::from_utf8(git(root, &["rev-parse", ":mapped"])?.stdout)?;
            let rows: String = (0..5000)
                .map(|i| format!("100644 {}\tzbulk/{i:05}\n", blob.trim()))
                .collect();
            let installed = crate::wave6_support::pipe(
                crate::support::git_command(root).args(["update-index", "--index-info"]),
                rows.as_bytes(),
            )?;
            assert!(installed.status.success(), "{installed:?}");
            git(root, &["write-tree"])?;
            let index = root.join(".git/index");
            let before = fs::read(&index)?;
            git(root, &["apply", "--cached", ".git/edit.patch"])?;
            let expected = git(root, &["write-tree"])?.stdout;
            fs::write(&index, &before)?;
            crash(root, APPLY, cut)?;
            assert_eq!(
                fs::read(root.join(".git/index"))? == before,
                cut != "apply.index-published"
            );
            let journal = root.join(".git/rgit-apply");
            if cut == "apply.journal-header-written" {
                // Crash before the lock is renamed. No incomplete journal
                // or changes to the worktree may become visible.
                assert!(!journal.exists());
                assert_eq!(fs::read(root.join("mapped"))?, b"before\n");
                candidate(root, APPLY)?;
                assert_eq!(candidate(root, &["write-tree"])?, expected);
                continue;
            }
            let saved = fs::read(&journal)?;
            assert!(saved.starts_with(b"rgit apply 3\n"));
            assert!(saved.len() < before.len() / 4);
            // zbulk sorts after the edit, so block zero must be present.
            // Check both images even when the new index is already live.
            let mut offset = b"rgit apply 3\n".len();
            let word = |pos| -> Result<usize> {
                Ok(u32::from_be_bytes(saved[pos..pos + 4].try_into()?) as usize)
            };
            offset += 4 + word(offset)? + 4; // embedded plan and common length
            let mut corrupt = Vec::new();
            for _ in 0..2 {
                offset += 4 + word(offset)?;
                corrupt.push(offset - 1); // trailing digest
            }
            assert_eq!(word(offset)?, 0);
            corrupt.extend([offset + 3, offset + 4 + 99, offset + 4 + 4096 + 99]);
            let current = fs::read(&index)?;
            let worktree = fs::read(root.join("mapped"))?;
            let foreign = root.join(".git/index.lock");
            fs::write(&foreign, b"other writer")?;
            assert!(!rgit(root, APPLY)?.status.success());
            assert_eq!(fs::read(&foreign)?, b"other writer");
            assert_eq!(fs::read(&journal)?, saved);
            assert_eq!(fs::read(&index)?, current);
            assert_eq!(fs::read(root.join("mapped"))?, worktree);
            fs::remove_file(foreign)?;
            for at in corrupt {
                let mut damaged = saved.clone();
                damaged[at] ^= 1;
                fs::write(&journal, &damaged)?;
                assert!(!rgit(root, APPLY)?.status.success(), "{hash} {cut} {at}");
                assert_eq!(fs::read(&journal)?, damaged);
                assert_eq!(fs::read(&index)?, current);
                assert_eq!(fs::read(root.join("mapped"))?, worktree);
                assert!(!root.join(".git/index.lock").exists());
            }
            fs::write(&journal, &saved)?;
            if cut == "apply.journal-published" {
                // Change a shared block, complete with a new valid Git
                // checksum. The journal must not bless the other writer.
                let other =
                    String::from_utf8(git(root, &["rev-parse", ":untouched/sub/cold"])?.stdout)?;
                git(
                    root,
                    &[
                        "update-index",
                        "--cacheinfo",
                        "100644",
                        other.trim(),
                        "zbulk/02500",
                    ],
                )?;
                let competing = fs::read(&index)?;
                assert!(!rgit(root, APPLY)?.status.success());
                assert_eq!(fs::read(&journal)?, saved);
                assert_eq!(fs::read(&index)?, competing);
                assert_eq!(fs::read(root.join("mapped"))?, b"before\n");
                fs::write(&index, &before)?;
                fs::write(&journal, &saved[..saved.len() - 1])?;
                assert!(!rgit(root, APPLY)?.status.success());
                assert_eq!(fs::read(&index)?, before);
                assert_eq!(fs::read(root.join("mapped"))?, b"before\n");
                fs::write(&journal, saved)?;
            }
            candidate(root, APPLY)?;
            assert!(!journal.exists());
            assert_eq!(fs::read(root.join("mapped"))?, b"after\n");
            let lock = root.join(".git/index.lock");
            fs::write(&lock, b"competitor")?;
            let patched = fs::read(root.join(".git/index"))?;
            assert_eq!(candidate(root, &["write-tree"])?, expected);
            assert_eq!(fs::read(&lock)?, b"competitor");
            assert_eq!(fs::read(root.join(".git/index"))?, patched);
            fs::remove_file(lock)?;
            assert_eq!(candidate(root, &["write-tree"])?, expected);
            git(root, &["fsck", "--strict", "--no-dangling"])?;
        }
    }
    Ok(())
}

#[cfg(target_os = "macos")]
#[test]
fn native_apfs_mapped_preimage_blocks_indexed_apply() -> Result {
    use crate::lifecycle_write_gates::apfs;
    for hash in ["sha1", "sha256"] {
        for phase in ["live", "final-unmap"] {
            let tmp = tempfile::tempdir()?;
            let root = tmp.path();
            fixture(root, hash, "4")?;
            let before = fs::read(root.join(".git/index"))?;
            let mut command = vec![
                env!("CARGO_BIN_EXE_rgit").into(),
                "-C".into(),
                root.display().to_string(),
            ];
            command.extend(APPLY.iter().map(|s| s.to_string()));
            let evidence = apfs::map_and_run(root, phase, 1_700_000_000, &[command])?;
            if let Some(reason) = evidence.skipped {
                assert!(std::env::var_os("CI").is_none(), "{reason}");
                eprintln!("SKIP {reason}");
                continue;
            }
            assert_ne!(evidence.results[0].0, 0, "{:?}", evidence.results);
            assert_eq!(fs::read(root.join("mapped"))?, b"before\n".map(|b| b ^ 1));
            assert_eq!(fs::read(root.join(".git/index"))?, before);
            assert!(!root.join(".git/rgit-apply").exists());
            assert!(!root.join(".git/index.lock").exists());
            eprintln!("PASS APFS {phase} {hash} {}", evidence.stat);
        }
    }
    Ok(())
}

#[cfg(debug_assertions)]
#[test]
fn full_index_and_private_image_journals_remain_replayable() -> Result {
    use crate::lifecycle_support::crash::crash;
    for hash in ["sha1", "sha256"] {
        for (args, version) in [(APPLY, 1), (&["apply", ".git/edit.patch"][..], 2)] {
            let tmp = tempfile::tempdir()?;
            let root = tmp.path();
            let expected = fixture(root, hash, "2")?;
            let index = root.join(".git/index");
            let before = fs::read(&index)?;
            crash(root, args, "apply.journal-published")?;
            let journal = root.join(".git/rgit-apply");
            assert!(fs::read(&journal)?.starts_with(format!("rgit apply {version}\n").as_bytes()));
            assert_eq!(fs::read(&index)?, before);
            candidate(root, args)?;
            assert!(!journal.exists());
            assert_eq!(fs::read(root.join("mapped"))?, b"after\n");
            if version == 1 {
                assert_eq!(git(root, &["write-tree"])?.stdout, expected);
            } else {
                assert_eq!(fs::read(&index)?, before);
            }
            git(root, &["fsck", "--strict", "--no-dangling"])?;
        }
    }
    Ok(())
}
