//! Replay lifecycle and deterministic work budgets for full worktrees.
use crate::common::{Result, fsck, git};
use rgit_core::{
    Repository,
    diff_plumbing::measure_worktree_io,
    write::{
        BisectAction, CommitRequest, HistoryKind, HistoryOutcome, ReplayOptions, Signature,
        SparseAction,
    },
};
use std::{fs, path::Path};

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

fn fixture(root: &Path, count: usize) -> Result {
    git(root, &["init", "-qb", "main"])?;
    fs::create_dir_all(root.join("deep/sub"))?;
    for i in 0..count {
        fs::write(root.join(format!("deep/sub/{i}")), "unchanged\n")?;
    }
    fs::write(root.join("file"), "zero\n")?;
    git(root, &["add", "."])?;
    git(root, &["commit", "-qm", "base"])?;
    for n in 1..=2 {
        fs::write(root.join("file"), format!("{n}\n"))?;
        git(root, &["commit", "-qam", "change"])?;
    }
    Ok(())
}

fn stage(root: &Path, kind: HistoryKind) -> Result<HistoryOutcome> {
    let repo = Repository::discover_integration(root)?;
    Ok(repo.replay_with_options(
        kind,
        &[b"main"],
        &request(),
        ReplayOptions {
            no_commit: true,
            ..Default::default()
        },
    )?)
}

#[test]
fn no_commit_has_only_git_state_and_no_head_movement() -> Result {
    let temp = tempfile::tempdir()?;
    let root = temp.path();
    fixture(root, 1)?;
    for kind in [HistoryKind::Revert, HistoryKind::CherryPick] {
        if kind == HistoryKind::CherryPick {
            git(root, &["checkout", "--detach", "main^"])?;
        }
        let before = git(root, &["rev-parse", "HEAD"])?.stdout;
        assert_eq!(stage(root, kind)?, HistoryOutcome::Complete);
        assert_eq!(git(root, &["rev-parse", "HEAD"])?.stdout, before);
        assert!(!root.join(".git/rgit-integration").exists());
        assert!(!root.join(".git/CHERRY_PICK_HEAD").exists());
        assert_eq!(
            root.join(".git/REVERT_HEAD").exists(),
            kind == HistoryKind::Revert
        );
        assert_eq!(
            fs::read(root.join("file"))?,
            if kind == HistoryKind::Revert {
                b"1\n"
            } else {
                b"2\n"
            }
        );
        git(root, &["reset", "--hard"])?;
        fsck(root)?;
    }
    Ok(())
}

#[test]
fn short_replay_and_bisect_ranges_do_not_open_the_shared_prefix() -> Result {
    let mut baseline = None;
    for depth in [1, 128] {
        let temp = tempfile::tempdir()?;
        let root = temp.path();
        fixture(root, 1)?;
        let repo = Repository::discover_integration(root)?;
        let resolve = |name| -> Result<_> {
            Ok(rgit_core::ObjectId::from_hex(
                git(root, &["rev-parse", name])?.stdout.trim_ascii(),
            )?)
        };
        let tree = resolve("HEAD^{tree}")?;
        let mut tip = resolve("HEAD")?;
        let mut req = request();
        req.message = b"shared\n".to_vec();
        for _ in 0..depth {
            tip = repo.commit_tree(tree, &[tip], &req)?;
        }
        git(root, &["reset", "--hard", &tip.to_string()])?;
        git(root, &["branch", "common"])?;
        for i in 0..3 {
            fs::write(root.join("file"), format!("local {i}\n"))?;
            git(root, &["commit", "-qam", "local"])?;
        }
        git(root, &["checkout", "-qb", "upstream", "common"])?;
        fs::write(root.join("upstream"), "upstream\n")?;
        git(root, &["add", "upstream"])?;
        git(root, &["commit", "-qm", "upstream"])?;
        git(root, &["checkout", "-q", "main"])?;
        let repo = Repository::discover_integration(root)?;
        let (result, bisect) = measure_worktree_io(|| {
            repo.bisect(BisectAction::Start(&[b"main".to_vec(), b"common".to_vec()]))
        });
        result?;
        git(root, &["bisect", "reset"])?;
        let repo = Repository::discover_integration(root)?;
        let (result, replay) = measure_worktree_io(|| repo.rebase(b"upstream", None, &request()));
        assert_eq!(result?, HistoryOutcome::Complete);
        assert_eq!(fs::read(root.join("file"))?, b"local 2\n");
        assert!(root.join("upstream").is_file());
        let opens = [bisect.file_opens, replay.file_opens];
        if let Some(short) = baseline {
            for (actual, base) in opens.into_iter().zip(short) {
                assert!(actual <= base + 32, "short={short:?}, long={opens:?}");
            }
        }
        baseline = Some(opens);
    }
    Ok(())
}

#[test]
fn replay_and_bisect_do_not_reopen_unchanged_files_at_every_barrier() -> Result {
    for n in [16, 64, 256] {
        let temp = tempfile::tempdir()?;
        let root = temp.path();
        fixture(root, n)?;
        git(root, &["repack", "-adq"])?;
        let (result, replay) = measure_worktree_io(|| stage(root, HistoryKind::Revert));
        assert_eq!(result?, HistoryOutcome::Complete);
        git(root, &["reset", "--hard"])?;
        let repo = Repository::discover_integration(root)?;
        let (result, bisect) = measure_worktree_io(|| {
            repo.bisect(BisectAction::Start(&[b"main".to_vec(), b"main~2".to_vec()]))
        });
        result?;
        assert_eq!(fs::read(root.join("file"))?, b"1\n");
        git(root, &["bisect", "reset"])?;
        let repo = Repository::discover_integration(root)?;
        let (result, sparse) =
            measure_worktree_io(|| repo.sparse_checkout(SparseAction::Init(Some(true))));
        result?;
        assert!(!root.join("deep").exists());
        for counts in [replay, bisect] {
            // At most one content read per unchanged file. A separate
            // metadata probe can open each path too. The fixed allowance
            // covers the changed path and repository metadata.
            assert!(counts.file_reads <= n + 16, "n={n} {counts:?}");
            assert!(counts.file_opens <= 2 * n + 160, "n={n} {counts:?}");
        }
        assert!(sparse.file_opens <= n * 5 + 128, "n={n} {sparse:?}");
        assert!(sparse.dir_opens <= n * 4 + 256, "n={n} {sparse:?}");
    }
    Ok(())
}

#[cfg(all(feature = "failpoints", debug_assertions))]
#[test]
fn interrupted_revert_keeps_recovery_until_index_publication_finishes() -> Result {
    use rgit_core::{Error, write::HistoryAction};
    const CHILD: &str = "WAVE4_REVERT_ROOT";
    if let Some(path) = std::env::var_os(CHILD) {
        let dir = Path::new(&path);
        let Err(err) = stage(dir, HistoryKind::Revert) else {
            return Err("cut not reached".into());
        };
        assert!(
            matches!(err.downcast_ref::<Error>(), Some(Error::Injected(_))),
            "{err}"
        );
        return Ok(());
    }
    for cut in [
        "integration.marker-written",
        "integration.before-checkout",
        "integration.after-index",
    ] {
        let temp = tempfile::tempdir()?;
        let root = temp.path();
        fixture(root, 1)?;
        let output = std::process::Command::new(std::env::current_exe()?)
            .args(["--exact", "wave4_sequencer_worktree::interrupted_revert_keeps_recovery_until_index_publication_finishes"])
            .env(CHILD, root)
            .env("RGIT_FAILPOINT", format!("{cut}:error"))
            .output()?;
        assert!(output.status.success(), "{cut}: {output:?}");
        assert!(root.join(".git/rgit-integration").is_file());
        let repo = Repository::discover_integration(root)?;
        assert!(repo.bisect(BisectAction::Start(&[])).is_err());
        repo.recover_history(HistoryKind::Revert, HistoryAction::Abort, &request())?;
        assert_eq!(fs::read(root.join("file"))?, b"2\n");
        assert!(!root.join(".git/rgit-integration").exists());
        fsck(root)?;
    }
    Ok(())
}

#[test]
fn deleting_attributes_and_editing_a_neighbor_does_not_depend_on_index_age() -> Result {
    use rgit_core::{patch_exchange, write::ApplyTarget};
    use std::time::{Duration, UNIX_EPOCH};
    let temp = tempfile::tempdir()?;
    let root = temp.path();
    git(root, &["init", "-qb", "main"])?;
    git(root, &["config", "core.autocrlf", "false"])?;
    fs::create_dir(root.join("dir"))?;
    let rules = root.join("dir/.gitattributes");
    let file = root.join("dir/edit.txt");
    fs::write(&rules, b"*.txt text eol=crlf\n")?;
    fs::write(&file, b"old\r\n")?;
    git(root, &["add", "."])?;
    git(root, &["commit", "-qm", "preimage"])?;
    fs::remove_file(&rules)?;
    fs::write(&file, b"new\n")?;
    git(root, &["add", "-u"])?;
    let patch = git(root, &["diff", "--cached", "--binary"])?.stdout;
    let patches = patch_exchange::parse(&patch, 1, false)?;
    for age in [946_684_800, 2_000_000_000] {
        git(root, &["reset", "--hard"])?;
        fs::File::options()
            .write(true)
            .open(root.join(".git/index"))?
            .set_modified(UNIX_EPOCH + Duration::from_secs(age))?;
        Repository::discover_integration(root)?.apply_patches(
            &patches,
            ApplyTarget::Both,
            false,
        )?;
        assert_eq!(fs::read(&file)?, b"new\r\n");
        assert_eq!(git(root, &["show", ":dir/edit.txt"])?.stdout, b"new\n");
        assert!(!rules.exists());
    }
    Ok(())
}

#[test]
fn no_index_extends_ambiguous_prefixes_for_unstored_blobs() -> Result {
    use rgit_core::{
        DiffRequest,
        diff_options::{ContentDiff, DiffFilter},
        log_show::HistoryDiff,
        submodule::SubmoduleFormat,
    };
    let temp = tempfile::tempdir()?;
    let root = temp.path();
    git(root, &["init", "-q", "--object-format=sha1"])?;
    // Different blob IDs with the same seven-digit Git prefix.
    fs::write(root.join("old"), "20738")?;
    fs::write(root.join("new"), "37901")?;
    git(root, &["add", "old"])?;
    let req = DiffRequest {
        relative: b"",
        pickaxe: Default::default(),
        style: HistoryDiff::Patch,
        renames: None,
        similarity: Default::default(),
        content: ContentDiff {
            auto_abbrev: true,
            abbreviation: Some(7),
            ..Default::default()
        },
        order: Default::default(),
        filter: &DiffFilter::default(),
        dirstat_changes: false,
        raw: false,
        check: false,
        submodule: SubmoduleFormat::Short,
        ignore_submodules: None,
        whitespace: None,
        combined: Default::default(),
    };
    let report = Repository::discover_history(root)?.diff_no_index(
        root,
        Path::new("old"),
        Path::new("new"),
        &req,
    )?;
    let oracle = crate::common::git_command(root)
        .args(["diff", "--no-index", "old", "new"])
        .output()?;
    assert_eq!(oracle.status.code(), Some(1));
    assert_eq!(report.diff.patch, oracle.stdout);
    Ok(())
}

#[test]
fn large_sparse_projection_verifies_distinct_blobs_in_pack_order() -> Result {
    use rgit_core::store::{hotpath_counters, reset_hotpath_counters};
    let temp = tempfile::tempdir()?;
    let root = temp.path();
    git(root, &["init", "-qb", "main"])?;
    // Exercise the Windows native EOL default on every host. Without
    // text attributes or autocrlf, checkout still preserves the bytes.
    git(root, &["config", "core.eol", "crlf"])?;
    git(root, &["config", "core.autocrlf", "false"])?;
    fs::create_dir(root.join("deep"))?;
    for i in 0..2304 {
        fs::write(
            root.join(format!("deep/f{i:04}")),
            format!("content {:04}\n", i % 2048),
        )?;
    }
    git(root, &["add", "deep"])?;
    git(root, &["commit", "-qm", "distinct and repeated blobs"])?;
    git(root, &["repack", "-adq"])?;
    let repo = Repository::discover_integration(root)?;
    reset_hotpath_counters();
    repo.sparse_checkout(SparseAction::Init(Some(true)))?;
    let work = hotpath_counters();
    if cfg!(target_os = "macos") {
        assert_eq!(work.pack_ordered_objects, 2048, "{work:?}");
    } else {
        // Non-macOS may remove clean, non-racy files via index stat alone (0 pack reads)
        // or fall back to pack-ordered content verification (2048 reads) if racy.
        assert!(
            work.pack_ordered_objects == 0 || work.pack_ordered_objects == 2048,
            "{work:?}"
        );
    }
    assert_eq!(work.pack_order_rewinds, 0, "{work:?}");
    assert!(!root.join("deep").exists());
    let listing = git(root, &["ls-files", "-t"])?;
    assert_eq!(
        listing
            .stdout
            .split(|&b| b == b'\n')
            .filter(|line| line.starts_with(b"S deep/"))
            .count(),
        2304
    );
    // These two paths share a blob. Only the path explicitly marked
    // as text should expand LF, even when its twin uses the batch.
    fs::create_dir_all(root.join(".git/info"))?;
    fs::write(root.join(".git/info/attributes"), b"deep/f2048 text\n")?;
    let repo = Repository::discover_integration(root)?;
    reset_hotpath_counters();
    repo.sparse_checkout(SparseAction::Disable)?;
    let work = hotpath_counters();
    assert_eq!(work.pack_ordered_objects, 2048, "{work:?}");
    assert_eq!(work.pack_order_rewinds, 0, "{work:?}");
    assert_eq!(fs::read(root.join("deep/f0000"))?, b"content 0000\n");
    assert_eq!(fs::read(root.join("deep/f2048"))?, b"content 0000\r\n");
    Ok(())
}
