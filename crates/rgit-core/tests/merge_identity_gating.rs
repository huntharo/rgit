//! PWR-1006: Library unit/MBT and failpoint tests for merge commit-identity
//! gating (`REQ-MERGE-928`).

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

use crate::common::{Result, fsck, git};
use rgit_core::{
    BStr, Error, ObjectId, Repository,
    write::{
        CommitIdentity, HistoryAction, HistoryOutcome, MergePolicy, MergeRequest, MergeSettings,
        MergeStrategy, Signature,
    },
};

const FORMATS: [&str; 2] = ["sha1", "sha256"];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum OutcomeClass {
    UpToDate,
    FastForward,
    PausedNoCommit,
    SquashClean,
    SquashConflicted,
    Conflicted,
    WouldCommit,
}

fn init_fixture(root: &Path, format: &str) -> Result {
    git(
        root,
        &[
            "init",
            "-q",
            "-b",
            "main",
            &format!("--object-format={format}"),
        ],
    )?;
    // Freshly initialized repository has no [user] config.
    fs::write(root.join("shared.txt"), "base\n")?;
    git(root, &["add", "shared.txt"])?;
    git(root, &["commit", "-q", "-m", "base"])?;

    // Diverged clean branch: adds feat.txt
    git(root, &["checkout", "-q", "-b", "feat"])?;
    fs::write(root.join("feat.txt"), "feat\n")?;
    git(root, &["add", "feat.txt"])?;
    git(root, &["commit", "-q", "-m", "feat"])?;

    // Second diverged clean branch for octopus merge: adds feat2.txt
    git(root, &["checkout", "-q", "-b", "feat2", "main"])?;
    fs::write(root.join("feat2.txt"), "feat2\n")?;
    git(root, &["add", "feat2.txt"])?;
    git(root, &["commit", "-q", "-m", "feat2"])?;

    // Conflicting branch: edits shared.txt
    git(root, &["checkout", "-q", "-b", "conflict", "main"])?;
    fs::write(root.join("shared.txt"), "theirs\n")?;
    git(root, &["add", "shared.txt"])?;
    git(root, &["commit", "-q", "-m", "theirs"])?;

    // Advance main: edits shared.txt and adds main.txt
    git(root, &["checkout", "-q", "main"])?;
    fs::write(root.join("shared.txt"), "ours\n")?;
    fs::write(root.join("main.txt"), "main\n")?;
    git(root, &["add", "shared.txt", "main.txt"])?;
    git(root, &["commit", "-q", "-m", "ours"])?;

    // Fast-forward descendant of main
    git(root, &["checkout", "-q", "-b", "ff_ahead"])?;
    fs::write(root.join("ff.txt"), "ff\n")?;
    git(root, &["add", "ff.txt"])?;
    git(root, &["commit", "-q", "-m", "ff ahead"])?;

    git(root, &["checkout", "-q", "main"])?;
    Ok(())
}

fn no_identity_request() -> MergeRequest {
    MergeRequest {
        message: Vec::new(),
        commit: None,
        reflog_committer: None,
        allow_empty: false,
    }
}

fn valid_identity() -> CommitIdentity {
    let sig = Signature {
        name: b"Test Author".to_vec(),
        email: b"author@example.invalid".to_vec(),
        seconds: 1_700_000_000,
        offset_minutes: 0,
    };
    CommitIdentity {
        author: sig.clone(),
        committer: sig,
    }
}

fn tree_snapshot(dir: &Path) -> Result<BTreeMap<PathBuf, Vec<u8>>> {
    let mut out = BTreeMap::new();
    let mut stack = vec![dir.to_path_buf()];
    while let Some(current) = stack.pop() {
        for entry in fs::read_dir(&current)? {
            let entry = entry?;
            let path = entry.path();
            if entry.file_type()?.is_dir() {
                stack.push(path);
            } else {
                let rel = path.strip_prefix(dir)?.to_path_buf();
                out.insert(rel, fs::read(&path)?);
            }
        }
    }
    Ok(out)
}

fn run_case(
    format: &str,
    targets: &[&[u8]],
    policy: MergePolicy,
    settings: &MergeSettings,
    expected: OutcomeClass,
) -> Result {
    let dir = tempfile::tempdir()?;
    let root = dir.path();
    init_fixture(root, format)?;

    let before_head = Repository::discover_integration(root)?.resolve(BStr::new(b"HEAD"))?;
    let before_snap = tree_snapshot(root)?;

    let repo = Repository::discover_integration(root)?;
    let mut ff_seen = false;
    let res = repo.merge_heads_with_request(
        targets,
        policy,
        &no_identity_request(),
        None,
        None,
        settings,
        &mut |_, _| ff_seen = true,
    );

    match expected {
        OutcomeClass::UpToDate => {
            assert_eq!(res?, HistoryOutcome::UpToDate);
            assert!(!ff_seen);
        }
        OutcomeClass::FastForward => {
            assert_eq!(res?, HistoryOutcome::Complete);
            assert!(ff_seen);
            let after_head = repo.resolve(BStr::new(b"HEAD"))?;
            assert_ne!(after_head, before_head);
            assert!(root.join(".git/ORIG_HEAD").exists());
            assert!(!root.join(".git/MERGE_HEAD").exists());
        }
        OutcomeClass::PausedNoCommit => {
            assert_eq!(res?, HistoryOutcome::Paused);
            assert_eq!(repo.resolve(BStr::new(b"HEAD"))?, before_head);
            assert!(root.join(".git/MERGE_HEAD").exists());
            assert!(root.join(".git/MERGE_MSG").exists());
            assert!(root.join(".git/ORIG_HEAD").exists());

            // Continuing without commit identity must fail cleanly without mutating.
            let paused_snap = tree_snapshot(root)?;
            let Err(err) = repo.recover_merge_with_request(
                HistoryAction::Continue,
                &no_identity_request(),
                None,
            ) else {
                return Err("merge --continue without identity must fail".into());
            };
            assert!(
                err.is_missing_commit_identity(),
                "expected MissingCommitIdentity, got: {err}"
            );
            assert_eq!(tree_snapshot(root)?, paused_snap);

            // Aborting without commit identity must succeed and restore HEAD/worktree.
            assert_eq!(
                repo.recover_merge_with_request(
                    HistoryAction::Abort,
                    &no_identity_request(),
                    None
                )?,
                HistoryOutcome::Complete
            );
            assert!(!root.join(".git/MERGE_HEAD").exists());
            assert_eq!(repo.resolve(BStr::new(b"HEAD"))?, before_head);
        }
        OutcomeClass::SquashClean => {
            assert_eq!(res?, HistoryOutcome::Complete);
            assert_eq!(repo.resolve(BStr::new(b"HEAD"))?, before_head);
            assert!(root.join(".git/SQUASH_MSG").exists());
            assert!(!root.join(".git/MERGE_HEAD").exists());
        }
        OutcomeClass::SquashConflicted => {
            let outcome = res?;
            assert!(
                matches!(outcome, HistoryOutcome::Conflicted(ref paths) if paths == &[b"shared.txt".to_vec()]),
                "unexpected outcome: {outcome:?}"
            );
            assert_eq!(repo.resolve(BStr::new(b"HEAD"))?, before_head);
            assert!(root.join(".git/SQUASH_MSG").exists());
            assert!(root.join(".git/MERGE_MSG").exists());
            assert!(!root.join(".git/MERGE_HEAD").exists());
        }
        OutcomeClass::Conflicted => {
            let outcome = res?;
            assert!(
                matches!(outcome, HistoryOutcome::Conflicted(ref paths) if paths == &[b"shared.txt".to_vec()]),
                "unexpected outcome: {outcome:?}"
            );
            assert_eq!(repo.resolve(BStr::new(b"HEAD"))?, before_head);
            assert!(root.join(".git/MERGE_HEAD").exists());
            assert!(root.join(".git/MERGE_MSG").exists());

            // Continuing while still unmerged reports UnmergedIndex before identity.
            let Err(err) = repo.recover_merge_with_request(
                HistoryAction::Continue,
                &no_identity_request(),
                None,
            ) else {
                return Err("unresolved conflict continue must fail".into());
            };
            assert!(
                matches!(err, Error::UnmergedIndex),
                "expected UnmergedIndex before identity check, got: {err}"
            );

            // Aborting without commit identity succeeds cleanly.
            assert_eq!(
                repo.recover_merge_with_request(
                    HistoryAction::Abort,
                    &no_identity_request(),
                    None
                )?,
                HistoryOutcome::Complete
            );
            assert!(!root.join(".git/MERGE_HEAD").exists());
        }
        OutcomeClass::WouldCommit => {
            let Err(err) = res else {
                return Err("real merge commit without identity must fail".into());
            };
            assert!(
                err.is_missing_commit_identity(),
                "expected MissingCommitIdentity, got: {err}"
            );
            // ADR-0003 clean refusal: zero mutations to objects, markers, index, worktree, or HEAD.
            assert_eq!(
                tree_snapshot(root)?,
                before_snap,
                "failed commit-requiring merge mutated repository state"
            );
            assert_eq!(repo.resolve(BStr::new(b"HEAD"))?, before_head);

            // Re-running with a valid commit identity succeeds and creates a merge commit.
            let with_id = MergeRequest {
                message: b"valid merge\n".to_vec(),
                commit: Some(valid_identity()),
                reflog_committer: None,
                allow_empty: false,
            };
            assert_eq!(
                repo.merge_heads_with_request(
                    targets,
                    policy,
                    &with_id,
                    None,
                    None,
                    settings,
                    &mut |_, _| {},
                )?,
                HistoryOutcome::Complete
            );
            let after_head = repo.resolve(BStr::new(b"HEAD"))?;
            assert_ne!(after_head, before_head);
        }
    }
    fsck(root)?;
    Ok(())
}

#[test]
fn merge_identity_gating_matrix_and_clean_refusal() -> Result {
    let squash_settings = MergeSettings {
        squash: Some(b"Squashed commit of the following:\n\nfeat\n".to_vec()),
        ..MergeSettings::default()
    };
    let no_commit_settings = MergeSettings {
        no_commit: true,
        ..MergeSettings::default()
    };
    let signoff_no_commit = MergeSettings {
        no_commit: true,
        signoff: true,
        ..MergeSettings::default()
    };
    let ours_no_commit = MergeSettings {
        strategy: MergeStrategy::Ours,
        no_commit: true,
        ..MergeSettings::default()
    };
    let ours_commit = MergeSettings {
        strategy: MergeStrategy::Ours,
        ..MergeSettings::default()
    };

    let cases: &[(&[&[u8]], MergePolicy, &MergeSettings, OutcomeClass)] = &[
        // Non-committing outcomes: must succeed without commit identity.
        (
            &[b"HEAD~1"],
            MergePolicy::FastForward,
            &MergeSettings::default(),
            OutcomeClass::UpToDate,
        ),
        (
            &[b"ff_ahead"],
            MergePolicy::FastForward,
            &MergeSettings::default(),
            OutcomeClass::FastForward,
        ),
        (
            &[b"ff_ahead"],
            MergePolicy::FastForwardOnly,
            &MergeSettings::default(),
            OutcomeClass::FastForward,
        ),
        (
            &[b"ff_ahead"],
            MergePolicy::FastForward,
            &no_commit_settings,
            OutcomeClass::FastForward,
        ),
        (
            &[b"feat"],
            MergePolicy::FastForward,
            &no_commit_settings,
            OutcomeClass::PausedNoCommit,
        ),
        (
            &[b"ff_ahead"],
            MergePolicy::NoFastForward,
            &no_commit_settings,
            OutcomeClass::PausedNoCommit,
        ),
        (
            &[b"feat"],
            MergePolicy::FastForward,
            &signoff_no_commit,
            OutcomeClass::PausedNoCommit,
        ),
        (
            &[b"feat"],
            MergePolicy::FastForward,
            &ours_no_commit,
            OutcomeClass::PausedNoCommit,
        ),
        (
            &[b"feat", b"feat2"],
            MergePolicy::FastForward,
            &no_commit_settings,
            OutcomeClass::PausedNoCommit,
        ),
        (
            &[b"feat"],
            MergePolicy::FastForward,
            &squash_settings,
            OutcomeClass::SquashClean,
        ),
        (
            &[b"ff_ahead"],
            MergePolicy::FastForward,
            &squash_settings,
            OutcomeClass::SquashClean,
        ),
        (
            &[b"conflict"],
            MergePolicy::FastForward,
            &squash_settings,
            OutcomeClass::SquashConflicted,
        ),
        (
            &[b"conflict"],
            MergePolicy::FastForward,
            &MergeSettings::default(),
            OutcomeClass::Conflicted,
        ),
        (
            &[b"conflict"],
            MergePolicy::NoFastForward,
            &no_commit_settings,
            OutcomeClass::Conflicted,
        ),
        // Committing outcomes: must fail cleanly with MissingCommitIdentity before any write.
        (
            &[b"feat"],
            MergePolicy::FastForward,
            &MergeSettings::default(),
            OutcomeClass::WouldCommit,
        ),
        (
            &[b"ff_ahead"],
            MergePolicy::NoFastForward,
            &MergeSettings::default(),
            OutcomeClass::WouldCommit,
        ),
        (
            &[b"feat"],
            MergePolicy::FastForward,
            &ours_commit,
            OutcomeClass::WouldCommit,
        ),
        (
            &[b"feat", b"feat2"],
            MergePolicy::FastForward,
            &MergeSettings::default(),
            OutcomeClass::WouldCommit,
        ),
    ];

    for format in FORMATS {
        for &(targets, policy, settings, expected) in cases {
            run_case(format, targets, policy, settings, expected)?;
        }
    }
    Ok(())
}

#[test]
fn fast_forward_respects_log_all_ref_updates_without_commit_identity() -> Result {
    for format in FORMATS {
        // core.logAllRefUpdates=false without pre-existing logs: creates no log files.
        let dir = tempfile::tempdir()?;
        let root = dir.path();
        init_fixture(root, format)?;
        git(root, &["config", "core.logAllRefUpdates", "false"])?;
        fs::remove_dir_all(root.join(".git/logs"))?;

        let repo = Repository::discover_integration(root)?;
        assert_eq!(
            repo.merge_heads_with_request(
                &[b"ff_ahead"],
                MergePolicy::FastForwardOnly,
                &no_identity_request(),
                None,
                None,
                &MergeSettings::default(),
                &mut |_, _| {},
            )?,
            HistoryOutcome::Complete
        );
        assert!(
            !root.join(".git/logs").exists(),
            "{format}: core.logAllRefUpdates=false created logs directory"
        );
        fsck(root)?;

        // core.logAllRefUpdates=true: appends reflog using fallback reflog identity.
        let dir2 = tempfile::tempdir()?;
        let root2 = dir2.path();
        init_fixture(root2, format)?;
        git(root2, &["config", "core.logAllRefUpdates", "true"])?;
        let head_lines_before = fs::read_to_string(root2.join(".git/logs/HEAD"))?
            .lines()
            .count();
        let main_lines_before = fs::read_to_string(root2.join(".git/logs/refs/heads/main"))?
            .lines()
            .count();

        let repo2 = Repository::discover_integration(root2)?;
        assert_eq!(
            repo2.merge_heads_with_request(
                &[b"ff_ahead"],
                MergePolicy::FastForwardOnly,
                &no_identity_request(),
                None,
                None,
                &MergeSettings::default(),
                &mut |_, _| {},
            )?,
            HistoryOutcome::Complete
        );
        let head_log = fs::read_to_string(root2.join(".git/logs/HEAD"))?;
        let main_log = fs::read_to_string(root2.join(".git/logs/refs/heads/main"))?;
        assert_eq!(head_log.lines().count(), head_lines_before + 1);
        assert_eq!(main_log.lines().count(), main_lines_before + 1);
        fsck(root2)?;

        // Invalid fallback reflog identity (empty user.name) fails cleanly
        // BEFORE mutating ORIG_HEAD, journal, worktree, or index.
        let dir3 = tempfile::tempdir()?;
        let root3 = dir3.path();
        init_fixture(root3, format)?;
        git(root3, &["config", "user.name", ""])?;
        let before_snap = tree_snapshot(root3)?;
        let repo3 = Repository::discover_integration(root3)?;
        let Err(err) = repo3.merge_heads_with_request(
            &[b"ff_ahead"],
            MergePolicy::FastForwardOnly,
            &no_identity_request(),
            None,
            None,
            &MergeSettings::default(),
            &mut |_, _| {},
        ) else {
            return Err("invalid fallback reflog identity must fail".into());
        };
        assert!(
            matches!(err, Error::UnsupportedCapability(_)),
            "unexpected error: {err}"
        );
        assert_eq!(
            tree_snapshot(root3)?,
            before_snap,
            "{format}: invalid fallback reflog identity mutated repository"
        );
        fsck(root3)?;
    }
    Ok(())
}

#[test]
fn resolved_conflict_continue_requires_identity_then_commits_cleanly() -> Result {
    for format in FORMATS {
        let dir = tempfile::tempdir()?;
        let root = dir.path();
        init_fixture(root, format)?;

        let repo = Repository::discover_integration(root)?;
        let before_head = repo.resolve(BStr::new(b"HEAD"))?;
        let outcome = repo.merge_heads_with_request(
            &[b"conflict"],
            MergePolicy::FastForward,
            &no_identity_request(),
            None,
            None,
            &MergeSettings::default(),
            &mut |_, _| {},
        )?;
        assert!(matches!(outcome, HistoryOutcome::Conflicted(_)));

        // Resolve conflict and stage with git add.
        fs::write(root.join("shared.txt"), "resolved\n")?;
        git(root, &["add", "shared.txt"])?;
        let resolved_snap = tree_snapshot(root)?;

        // Continue without identity: must fail cleanly with zero mutations.
        let Err(err) =
            repo.recover_merge_with_request(HistoryAction::Continue, &no_identity_request(), None)
        else {
            return Err("resolved merge --continue without identity must fail".into());
        };
        assert!(err.is_missing_commit_identity(), "unexpected error: {err}");
        assert_eq!(tree_snapshot(root)?, resolved_snap);
        assert_eq!(repo.resolve(BStr::new(b"HEAD"))?, before_head);

        // Continue with identity: completes the two-parent merge commit.
        let with_id = MergeRequest {
            message: Vec::new(),
            commit: Some(valid_identity()),
            reflog_committer: None,
            allow_empty: false,
        };
        assert_eq!(
            repo.recover_merge_with_request(HistoryAction::Continue, &with_id, None)?,
            HistoryOutcome::Complete
        );
        let merged = repo.resolve(BStr::new(b"HEAD"))?;
        assert_ne!(merged, before_head);
        assert!(!root.join(".git/MERGE_HEAD").exists());
        let parents = git(root, &["rev-list", "--parents", "-n", "1", "HEAD"])?;
        let fields: Vec<&str> = std::str::from_utf8(&parents.stdout)?
            .split_whitespace()
            .collect();
        assert_eq!(
            fields.len(),
            3,
            "expected 2-parent merge commit: {fields:?}"
        );
        let expected_tip: ObjectId = ObjectId::from_hex(fields[0].as_bytes())?;
        assert_eq!(expected_tip, merged);
        fsck(root)?;
    }
    Ok(())
}

#[cfg(all(feature = "failpoints", debug_assertions))]
mod failpoint_recovery {
    use super::*;

    fn spawn_child(point: &str, scenario: &str, path: &Path) -> Result<String> {
        let output = std::process::Command::new(std::env::current_exe()?)
            .args([
                "--exact",
                "merge_identity_gating::failpoint_recovery::child_action",
                "--nocapture",
                "--test-threads=1",
            ])
            .env("RGIT_FAILPOINT", format!("{point}:error"))
            .env("RGIT_TEST_SCENARIO", scenario)
            .env("RGIT_TEST_PATH", path)
            .output()?;
        let stdout = String::from_utf8(output.stdout)?;
        assert!(output.status.success(), "child failed: {stdout}");
        Ok(stdout
            .lines()
            .find_map(|line| line.split_once("RESULT ").map(|(_, value)| value))
            .ok_or("missing child RESULT line")?
            .to_owned())
    }

    #[test]
    fn child_action() -> Result {
        let Ok(scenario) = std::env::var("RGIT_TEST_SCENARIO") else {
            return Ok(());
        };
        let path = PathBuf::from(std::env::var_os("RGIT_TEST_PATH").ok_or("missing path")?);
        let repo = Repository::discover_integration(&path)?;
        let res = match scenario.as_str() {
            "ff_no_id" => repo.merge_heads_with_request(
                &[b"ff_ahead"],
                MergePolicy::FastForwardOnly,
                &no_identity_request(),
                None,
                None,
                &MergeSettings::default(),
                &mut |_, _| {},
            ),
            "squash_no_id" => repo.merge_heads_with_request(
                &[b"feat"],
                MergePolicy::FastForward,
                &no_identity_request(),
                None,
                None,
                &MergeSettings {
                    squash: Some(b"Squashed commit\n".to_vec()),
                    ..MergeSettings::default()
                },
                &mut |_, _| {},
            ),
            "no_commit_no_id" => repo.merge_heads_with_request(
                &[b"feat"],
                MergePolicy::NoFastForward,
                &no_identity_request(),
                None,
                None,
                &MergeSettings {
                    no_commit: true,
                    ..MergeSettings::default()
                },
                &mut |_, _| {},
            ),
            other => return Err(format!("unknown scenario: {other}").into()),
        };
        let tag = match res {
            Err(Error::Injected(name)) => format!("INJECTED:{name}"),
            other => format!("OTHER:{other:?}"),
        };
        println!("RESULT {tag}");
        Ok(())
    }

    #[test]
    fn interrupted_non_committing_merges_recover_without_commit_identity() -> Result {
        // Interrupted fast-forward recovers via --continue without commit identity.
        {
            let dir = tempfile::tempdir()?;
            let root = dir.path();
            init_fixture(root, "sha1")?;
            let tag = spawn_child("integration.after-index", "ff_no_id", root)?;
            assert_eq!(tag, "INJECTED:integration.after-index");

            let repo = Repository::discover_integration(root)?;
            assert_eq!(
                repo.recover_merge_with_request(
                    HistoryAction::Continue,
                    &no_identity_request(),
                    None
                )?,
                HistoryOutcome::Complete
            );
            assert!(root.join("ff.txt").exists());
            fsck(root)?;
        }

        // Interrupted squash recovers via --continue without commit identity.
        {
            let dir = tempfile::tempdir()?;
            let root = dir.path();
            init_fixture(root, "sha1")?;
            let tag = spawn_child("merge.squash-before-message", "squash_no_id", root)?;
            assert_eq!(tag, "INJECTED:merge.squash-before-message");

            let repo = Repository::discover_integration(root)?;
            assert_eq!(
                repo.recover_merge_with_request(
                    HistoryAction::Continue,
                    &no_identity_request(),
                    None
                )?,
                HistoryOutcome::Complete
            );
            assert!(root.join(".git/SQUASH_MSG").exists());
            assert!(!root.join(".git/MERGE_HEAD").exists());
            fsck(root)?;
        }

        // Interrupted --no-commit recovers via --abort without commit identity.
        {
            let dir = tempfile::tempdir()?;
            let root = dir.path();
            init_fixture(root, "sha1")?;
            let tag = spawn_child("integration.before-checkout", "no_commit_no_id", root)?;
            assert_eq!(tag, "INJECTED:integration.before-checkout");

            let repo = Repository::discover_integration(root)?;
            assert_eq!(
                repo.recover_merge_with_request(
                    HistoryAction::Abort,
                    &no_identity_request(),
                    None
                )?,
                HistoryOutcome::Complete
            );
            assert!(!root.join(".git/MERGE_HEAD").exists());
            assert!(!root.join("feat.txt").exists());
            fsck(root)?;
        }

        // Interrupted fast-forward after ref move (`!restored` in abort):
        // invalid fallback reflog identity fails BEFORE restore() mutates
        // the worktree or index.
        {
            let dir = tempfile::tempdir()?;
            let root = dir.path();
            init_fixture(root, "sha1")?;
            let tag = spawn_child("integration.after-ref", "ff_no_id", root)?;
            assert_eq!(tag, "INJECTED:integration.after-ref");

            git(root, &["config", "user.name", ""])?;
            let interrupted_snap = tree_snapshot(root)?;
            let repo = Repository::discover_integration(root)?;
            let Err(err) =
                repo.recover_merge_with_request(HistoryAction::Abort, &no_identity_request(), None)
            else {
                return Err("abort with invalid fallback reflog identity must fail".into());
            };
            assert!(
                matches!(err, Error::UnsupportedCapability(_)),
                "unexpected error: {err}"
            );
            assert_eq!(
                tree_snapshot(root)?,
                interrupted_snap,
                "failed abort mutated worktree/index before move_head"
            );

            // Clearing the bad config lets abort complete cleanly without commit identity.
            git(root, &["config", "--unset", "user.name"])?;
            let repo2 = Repository::discover_integration(root)?;
            assert_eq!(
                repo2.recover_merge_with_request(
                    HistoryAction::Abort,
                    &no_identity_request(),
                    None
                )?,
                HistoryOutcome::Complete
            );
            assert!(!root.join("ff.txt").exists());
            fsck(root)?;
        }
        Ok(())
    }
}
