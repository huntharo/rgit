//! Worktree classification, conflict projection and replay budgets.
use crate::common::{Result, git};
use rgit_core::{
    IgnoredMode, Repository, StatusOptions, UntrackedMode,
    diff_plumbing::measure_worktree_io,
    write::{
        CheckoutStage, CommitRequest, HistoryKind, HistoryOutcome, LocalRepository, Signature,
    },
};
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

fn request() -> CommitRequest {
    let who = Signature {
        name: b"Test".to_vec(),
        email: b"test@example.invalid".to_vec(),
        seconds: 1_750_000_000,
        offset_minutes: 0,
    };
    CommitRequest {
        message: Vec::new(),
        author: who.clone(),
        committer: who,
        allow_empty: false,
    }
}

fn divergent(root: &Path, hash: &str, count: usize) -> Result {
    init(root, hash)?;
    fs::create_dir(root.join("unchanged"))?;
    for i in 0..count {
        fs::write(root.join(format!("unchanged/{i}")), "same\n")?;
    }
    fs::write(root.join("c"), "base\n")?;
    git(root, &["add", "."])?;
    git(root, &["commit", "-qm", "base"])?;
    git(root, &["checkout", "-qb", "incoming"])?;
    fs::write(root.join("c"), "incoming\n")?;
    git(root, &["commit", "-qam", "incoming"])?;
    git(root, &["checkout", "-q", "main"])?;
    fs::write(root.join("c"), "local\n")?;
    git(root, &["commit", "-qam", "local"])?;
    Ok(())
}

fn conflict(root: &Path, kind: HistoryKind) -> Result<HistoryOutcome> {
    let repo = Repository::discover_integration(root)?;
    Ok(if kind == HistoryKind::Rebase {
        repo.rebase(b"incoming", None, &request())?
    } else {
        repo.replay(kind, &[b"incoming"], &request())?
    })
}

#[test]
fn clean_rebase_checks_staging_without_rereading_unchanged_files() -> Result {
    let temp = tempfile::tempdir()?;
    let root = temp.path();
    let n = 128;
    divergent(root, "sha1", n)?;
    git(root, &["reset", "--hard", "HEAD^"])?;
    fs::write(root.join("topic"), "topic\n")?;
    git(root, &["add", "topic"])?;
    git(root, &["commit", "-qm", "topic"])?;

    // A staged edit to the path the onto step would replace must survive.
    fs::write(root.join("c"), "staged\n")?;
    git(root, &["add", "c"])?;
    let repo = Repository::discover_integration(root)?;
    assert!(repo.rebase(b"incoming", None, &request()).is_err());
    assert_eq!(git(root, &["show", ":c"])?.stdout, b"staged\n");
    assert_eq!(fs::read(root.join("c"))?, b"staged\n");

    git(root, &["reset", "--hard", "HEAD"])?;
    let (outcome, counts) = measure_worktree_io(|| {
        Repository::discover_integration(root)?.rebase(b"incoming", None, &request())
    });
    assert_eq!(outcome?, HistoryOutcome::Complete);
    assert_eq!(fs::read(root.join("c"))?, b"incoming\n");
    assert_eq!(fs::read(root.join("topic"))?, b"topic\n");
    assert!(counts.file_reads <= n + 32, "{counts:?}");
    Ok(())
}

#[test]
fn conflict_barriers_only_reopen_affected_files() -> Result {
    for (hash, n) in [
        ("sha1", 16),
        ("sha256", 64),
        ("sha1", 64),
        ("sha1", 128),
        ("sha1", 256),
    ] {
        let temp = tempfile::tempdir()?;
        let root = temp.path();
        divergent(root, hash, n)?;
        git(root, &["repack", "-adq"])?;
        for kind in [
            HistoryKind::CherryPick,
            HistoryKind::Revert,
            HistoryKind::Rebase,
        ] {
            let (outcome, counts) = measure_worktree_io(|| conflict(root, kind));
            assert_eq!(outcome?, HistoryOutcome::Conflicted(vec![b"c".to_vec()]));
            // Budget one initial inspection even on filesystems which
            // cannot trust stat data, plus metadata and the single conflict.
            eprintln!(
                "{hash} files={n} {kind:?} reads={} opens={}",
                counts.file_reads, counts.file_opens
            );
            assert!(counts.file_reads <= n + 32, "{n} {kind:?} {counts:?}");
            // A rebase also projects the upstream tree before its first pick.
            let budget = if kind == HistoryKind::Rebase {
                3 * n + 320
            } else {
                2 * n + 160
            };
            assert!(counts.file_opens <= budget, "{n} {kind:?} {counts:?}");
            if kind != HistoryKind::Rebase {
                git(root, &["reset", "--hard", "main"])?;
            }
        }
    }
    Ok(())
}

#[cfg(all(feature = "failpoints", debug_assertions))]
fn assert_injected(mut err: &(dyn std::error::Error + 'static)) {
    while let Some(source) = err.source() {
        err = source;
    }
    assert!(
        matches!(
            err.downcast_ref::<rgit_core::Error>(),
            Some(rgit_core::Error::Injected(_))
        ),
        "{err}"
    );
}

#[cfg(all(feature = "failpoints", debug_assertions))]
#[test]
fn interrupted_pick_keeps_conflict_recovery() -> Result {
    use rgit_core::write::HistoryAction;
    const CHILD: &str = "WAVE6_INTERRUPTED_PICK";
    let kinds = [
        ("CHERRY_PICK_HEAD", HistoryKind::CherryPick),
        ("REVERT_HEAD", HistoryKind::Revert),
        ("REBASE_HEAD", HistoryKind::Rebase),
    ];
    if let Some(root) = std::env::var_os(CHILD) {
        let marker = std::env::var("WAVE6_REPLAY")?;
        let (_, kind) = kinds
            .into_iter()
            .find(|(name, _)| *name == marker)
            .ok_or("replay")?;
        let Err(err) = conflict(Path::new(&root), kind) else {
            return Err("pick failpoint not reached".into());
        };
        assert_injected(err.as_ref());
        return Ok(());
    }
    for (marker, kind) in kinds {
        for cut in [
            "integration.marker-written",
            "integration.before-checkout",
            "checkout.after-leaf",
            "integration.stopped",
        ] {
            let temp = tempfile::tempdir()?;
            let root = temp.path();
            // Rebase checks out its upstream before attempting the first pick.
            // Target the marker and stopped cuts of the actual conflict.
            if kind == HistoryKind::Rebase
                && matches!(cut, "integration.before-checkout" | "checkout.after-leaf")
            {
                continue;
            }
            divergent(root, "sha256", 3)?;
            let before = git(root, &["rev-parse", "HEAD"])?.stdout;
            let child = std::process::Command::new(std::env::current_exe()?)
                .args([
                    "--exact",
                    "wave6_status_restore_worktree::interrupted_pick_keeps_conflict_recovery",
                ])
                .env(CHILD, root)
                .env("WAVE6_REPLAY", marker)
                .env("RGIT_FAILPOINT", format!("{cut}:error"))
                .output()?;
            assert!(child.status.success(), "{cut}: {child:?}");
            assert!(root.join(".git").join(marker).is_file(), "{kind:?} {cut}");
            assert!(root.join(".git/rgit-integration").is_file());
            assert_eq!(git(root, &["rev-parse", "main"])?.stdout, before);
            let unmerged = git(root, &["ls-files", "-u", "-z"])?.stdout;
            assert_eq!(
                unmerged.iter().filter(|&&b| b == 0).count(),
                if cut == "integration.stopped" { 3 } else { 0 }
            );
            crate::common::fsck(root)?;
            Repository::discover_integration(root)?.recover_history(
                kind,
                HistoryAction::Abort,
                &request(),
            )?;
            assert_eq!(git(root, &["rev-parse", "HEAD"])?.stdout, before);
            assert_eq!(fs::read(root.join("c"))?, b"local\n");
            assert!(!root.join(".git/rgit-integration").exists());
            assert!(git(root, &["status", "--porcelain"])?.stdout.is_empty());
        }
    }
    Ok(())
}

fn restore_side(root: &Path, stage: CheckoutStage) -> Result {
    LocalRepository::discover_tags(root)?.checkout_paths_with_overlay(
        &[b"c".to_vec()],
        None,
        stage,
        false,
        false,
    )?;
    Ok(())
}

#[test]
fn selecting_a_side_preserves_the_sequencer_and_foreign_lock() -> Result {
    for hash in ["sha1", "sha256"] {
        let temp = tempfile::tempdir()?;
        let root = temp.path();
        divergent(root, hash, 1)?;
        assert_eq!(
            conflict(root, HistoryKind::CherryPick)?,
            HistoryOutcome::Conflicted(vec![b"c".to_vec()])
        );
        let stages = git(root, &["ls-files", "-s", "-z"])?.stdout;
        let journal = fs::read(root.join(".git/rgit-integration"))?;
        let marker = fs::read(root.join("c"))?;
        let lock = root.join(".git/index.lock");
        fs::write(&lock, "other writer")?;
        assert!(restore_side(root, CheckoutStage::Ours).is_err());
        assert_eq!(fs::read(&lock)?, b"other writer");
        assert_eq!(fs::read(root.join("c"))?, marker);
        fs::remove_file(lock)?;
        fs::write(root.join("unchanged/0"), "unrelated\n")?;
        for (stage, expected) in [
            (CheckoutStage::Theirs, "incoming\n"),
            (CheckoutStage::Ours, "local\n"),
        ] {
            restore_side(root, stage)?;
            assert_eq!(fs::read(root.join("c"))?, expected.as_bytes());
            assert_eq!(fs::read(root.join("unchanged/0"))?, b"unrelated\n");
            assert_eq!(git(root, &["ls-files", "-s", "-z"])?.stdout, stages);
            assert_eq!(fs::read(root.join(".git/rgit-integration"))?, journal);
        }
    }
    Ok(())
}

#[cfg(all(feature = "failpoints", debug_assertions))]
#[test]
fn interrupted_side_selection_retries_with_the_original_stages() -> Result {
    const CHILD: &str = "WAVE6_INTERRUPTED_RESTORE";
    if let Some(root) = std::env::var_os(CHILD) {
        let stage = if std::env::var("WAVE6_SIDE")? == "ours" {
            CheckoutStage::Ours
        } else {
            CheckoutStage::Theirs
        };
        let Err(err) = restore_side(Path::new(&root), stage) else {
            return Err("restore failpoint not reached".into());
        };
        assert_injected(err.as_ref());
        return Ok(());
    }
    for (name, stage, expected) in [
        ("ours", CheckoutStage::Ours, "local\n"),
        ("theirs", CheckoutStage::Theirs, "incoming\n"),
    ] {
        for cut in [
            "checkout.paths-before-worktree",
            "checkout.journal-published",
            "checkout.after-leaf",
            "checkout.paths-after-worktree",
        ] {
            let temp = tempfile::tempdir()?;
            let root = temp.path();
            divergent(root, "sha1", 1)?;
            assert!(matches!(
                conflict(root, HistoryKind::CherryPick)?,
                HistoryOutcome::Conflicted(_)
            ));
            let before = fs::read(root.join(".git/index"))?;
            let marker = fs::read(root.join("c"))?;
            let child = std::process::Command::new(std::env::current_exe()?)
            .args(["--exact", "wave6_status_restore_worktree::interrupted_side_selection_retries_with_the_original_stages"])
            .env(CHILD, root)
            .env("WAVE6_SIDE",name)
            .env("RGIT_FAILPOINT", format!("{cut}:error"))
            .output()?;
            assert!(child.status.success(), "{cut}: {child:?}");
            assert_eq!(fs::read(root.join(".git/index"))?, before);
            let file = fs::read(root.join("c"))?;
            if matches!(cut, "checkout.after-leaf" | "checkout.paths-after-worktree") {
                assert_eq!(file, expected.as_bytes());
            } else {
                assert_eq!(file, marker);
            }
            restore_side(root, stage)?;
            assert_eq!(fs::read(root.join("c"))?, expected.as_bytes());
            assert!(!root.join(".git/checkout-projection.rgit").exists());
            assert!(root.join(".git/CHERRY_PICK_HEAD").is_file());
            assert_eq!(
                git(root, &["ls-files", "-u", "-z"])?
                    .stdout
                    .iter()
                    .filter(|&&b| b == 0)
                    .count(),
                3
            );
            crate::common::fsck(root)?;
        }
    }
    Ok(())
}
