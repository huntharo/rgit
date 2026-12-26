//! PWR-1006: E2E CLI differential tests for merge commit-identity gating
//! (`REQ-MERGE-999`), comparing `rgit` with black-box C Git across SHA-1 and
//! SHA-256 (and files/reftable backends) with empty `HOME`,
//! `GIT_CONFIG_NOSYSTEM=1`, and no configured `user.name`/`user.email`.

#[allow(unused_imports)]
use crate::support;

use std::{
    collections::BTreeMap,
    fs,
    path::{Path, PathBuf},
    process::{Command, Output},
};

use support::{Result, copy_dir_all, git, git_command, run_rgit_or_spawn};
use tempfile::TempDir;

const HASHES: [&str; 2] = ["sha1", "sha256"];
const BACKENDS: [&str; 2] = ["files", "reftable"];

fn init_clean_repo(hash: &str, backend: &str) -> Result<Option<TempDir>> {
    let root = tempfile::tempdir()?;
    let out = git_command(root.path())
        .args([
            "init",
            "-b",
            "main",
            "--object-format",
            hash,
            "--ref-format",
            backend,
        ])
        .output()?;
    if !out.status.success() {
        if std::env::var_os("CI").is_none()
            && String::from_utf8_lossy(&out.stderr).contains("unknown option")
        {
            if backend == "reftable" {
                eprintln!("SKIP {hash}/reftable: C Git lacks --ref-format");
                return Ok(None);
            }
            git(
                root.path(),
                &["init", "-b", "main", "--object-format", hash],
            )?;
        } else {
            return Err(format!("init {hash}/{backend}: {out:?}").into());
        }
    }
    // Deliberately DO NOT set [user] name/email in .git/config.
    git(root.path(), &["config", "gc.auto", "0"])?;
    git(root.path(), &["config", "maintenance.auto", "false"])?;
    Ok(Some(root))
}

fn commit(root: &Path, path: &str, data: &[u8], msg: &str) -> Result {
    if let Some(parent) = Path::new(path).parent()
        && !parent.as_os_str().is_empty()
    {
        fs::create_dir_all(root.join(parent))?;
    }
    fs::write(root.join(path), data)?;
    git(root, &["add", path])?;
    git(
        root,
        &[
            "-c",
            "gc.auto=0",
            "-c",
            "maintenance.auto=false",
            "commit",
            "-q",
            "-m",
            msg,
        ],
    )?;
    Ok(())
}

fn build_fixture(root: &Path) -> Result {
    commit(root, "shared.txt", b"base\n", "base")?;

    git(root, &["checkout", "-q", "-b", "feat"])?;
    commit(root, "feat.txt", b"feat\n", "feat")?;

    git(root, &["checkout", "-q", "-b", "feat2", "main"])?;
    commit(root, "feat2.txt", b"feat2\n", "feat2")?;

    git(root, &["checkout", "-q", "-b", "conflict", "main"])?;
    commit(root, "shared.txt", b"theirs\n", "theirs")?;

    git(root, &["checkout", "-q", "main"])?;
    commit(root, "shared.txt", b"ours\n", "ours")?;
    commit(root, "main.txt", b"main\n", "main")?;

    git(root, &["checkout", "-q", "-b", "ff_ahead"])?;
    commit(root, "ff.txt", b"ff\n", "ff ahead")?;

    git(root, &["checkout", "-q", "main"])?;
    Ok(())
}

fn pair(hash: &str, backend: &str) -> Result<Option<(TempDir, TempDir, TempDir)>> {
    let Some(expected) = init_clean_repo(hash, backend)? else {
        return Ok(None);
    };
    build_fixture(expected.path())?;
    let actual = tempfile::tempdir()?;
    copy_dir_all(expected.path(), actual.path())?;
    let empty_home = tempfile::tempdir()?;
    Ok(Some((expected, actual, empty_home)))
}

fn strip_identity_env(cmd: &mut Command, empty_home: &Path) {
    cmd.env("HOME", empty_home)
        .env("XDG_CONFIG_HOME", empty_home)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", empty_home.join("no-global-config"))
        .env_remove("GIT_CONFIG_COUNT")
        .env_remove("GIT_CONFIG_PARAMETERS")
        .env_remove("GIT_AUTHOR_NAME")
        .env_remove("GIT_AUTHOR_EMAIL")
        .env_remove("GIT_AUTHOR_DATE")
        .env_remove("GIT_COMMITTER_NAME")
        .env_remove("GIT_COMMITTER_EMAIL")
        .env_remove("GIT_COMMITTER_DATE")
        .env_remove("EMAIL");
}

fn rgit_no_id(root: &Path, empty_home: &Path, args: &[&str]) -> Result<Output> {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_rgit"));
    cmd.arg("-C").arg(root);
    strip_identity_env(&mut cmd, empty_home);
    cmd.args(args);
    run_rgit_or_spawn(&mut cmd, &[])
}

fn git_no_id(
    root: &Path,
    empty_home: &Path,
    use_config_only: bool,
    args: &[&str],
) -> Result<Output> {
    let mut cmd = Command::new("git");
    cmd.current_dir(root);
    strip_identity_env(&mut cmd, empty_home);
    if use_config_only {
        cmd.args(["-c", "user.useConfigOnly=true"]);
    }
    cmd.args(args);
    Ok(cmd.output()?)
}

fn git_committer_only(root: &Path, empty_home: &Path, args: &[&str]) -> Result<Output> {
    let mut cmd = Command::new("git");
    cmd.current_dir(root);
    strip_identity_env(&mut cmd, empty_home);
    cmd.env("GIT_COMMITTER_NAME", "Committer")
        .env("GIT_COMMITTER_EMAIL", "committer@example.invalid")
        .args(["-c", "user.useConfigOnly=true"])
        .args(args);
    Ok(cmd.output()?)
}

type TrackedState = (Vec<u8>, Vec<u8>, BTreeMap<String, Vec<u8>>);

fn tracked_state(root: &Path) -> Result<TrackedState> {
    let head = git(root, &["rev-parse", "--verify", "HEAD"])?.stdout;
    let stage = git(root, &["ls-files", "--stage"])?.stdout;
    let ls = git(root, &["ls-files", "-z"])?.stdout;
    let mut files = BTreeMap::new();
    for raw in ls.split(|&b| b == 0).filter(|p| !p.is_empty()) {
        let name = String::from_utf8_lossy(raw).into_owned();
        if let Ok(bytes) = fs::read(root.join(&name)) {
            files.insert(name, bytes);
        }
    }
    Ok((head, stage, files))
}

fn full_tree_snapshot(dir: &Path) -> Result<BTreeMap<PathBuf, Vec<u8>>> {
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

fn assert_same_merge_state(
    expected: &Path,
    actual: &Path,
    check_orig_head: bool,
    check_merge_mode_bytes: bool,
    label: &str,
) -> Result {
    assert_eq!(
        tracked_state(actual)?,
        tracked_state(expected)?,
        "{label}: HEAD/index/worktree diverged from C Git"
    );
    for marker in ["MERGE_HEAD", "SQUASH_MSG"] {
        assert_eq!(
            fs::read(actual.join(".git").join(marker)).ok(),
            fs::read(expected.join(".git").join(marker)).ok(),
            "{label}: .git/{marker} mismatch"
        );
    }
    if check_merge_mode_bytes {
        assert_eq!(
            fs::read(actual.join(".git/MERGE_MODE")).ok(),
            fs::read(expected.join(".git/MERGE_MODE")).ok(),
            "{label}: .git/MERGE_MODE mismatch"
        );
    } else {
        assert_eq!(
            actual.join(".git/MERGE_MODE").exists(),
            expected.join(".git/MERGE_MODE").exists(),
            "{label}: .git/MERGE_MODE presence mismatch"
        );
    }
    if check_orig_head {
        let g_orig = git_command(expected)
            .args(["rev-parse", "--verify", "-q", "ORIG_HEAD"])
            .output()?
            .stdout;
        let r_orig = git_command(actual)
            .args(["rev-parse", "--verify", "-q", "ORIG_HEAD"])
            .output()?
            .stdout;
        assert_eq!(r_orig, g_orig, "{label}: ORIG_HEAD mismatch");
    }
    // Both must agree on whether MERGE_MSG exists.
    assert_eq!(
        actual.join(".git/MERGE_MSG").exists(),
        expected.join(".git/MERGE_MSG").exists(),
        "{label}: .git/MERGE_MSG presence mismatch"
    );
    git(
        actual,
        &["fsck", "--strict", "--no-dangling", "--no-progress"],
    )?;
    Ok(())
}

#[test]
fn merge_identity_gating_matches_git_across_modes() -> Result {
    for hash in HASHES {
        for backend in BACKENDS {
            // 1. Non-committing merges without user.name/user.email:
            // Compare rgit (zero identity) against black-box C Git with
            // user.useConfigOnly=true + committer-only (no author) AND verify
            // C Git without useConfigOnly produces the same exit/state.
            let non_commit_cases: &[(&str, &[&str], i32, bool)] = &[
                ("up-to-date", &["merge", "HEAD~1"], 0, false),
                (
                    "no-commit diverged",
                    &["merge", "--no-commit", "feat"],
                    0,
                    true,
                ),
                (
                    "no-ff no-commit ff-able",
                    &["merge", "--no-ff", "--no-commit", "ff_ahead"],
                    0,
                    true,
                ),
                (
                    "ours no-commit",
                    &["merge", "-s", "ours", "--no-commit", "feat"],
                    0,
                    true,
                ),
                (
                    "signoff no-commit",
                    &["merge", "--signoff", "--no-commit", "feat"],
                    0,
                    true,
                ),
                (
                    "octopus no-commit",
                    &["merge", "--no-commit", "feat", "feat2"],
                    0,
                    true,
                ),
                ("squash diverged", &["merge", "--squash", "feat"], 0, false),
                (
                    "squash ff-able",
                    &["merge", "--squash", "ff_ahead"],
                    0,
                    false,
                ),
                (
                    "squash conflict",
                    &["merge", "--squash", "conflict"],
                    1,
                    false,
                ),
                ("conflicted merge", &["merge", "conflict"], 1, false),
                (
                    "conflicted no-commit",
                    &["merge", "--no-commit", "conflict"],
                    1,
                    false,
                ),
            ];

            for &(name, args, expected_code, expect_paused_msg) in non_commit_cases {
                let Some((expected, actual, home)) = pair(hash, backend)? else {
                    continue;
                };
                let label = format!("{hash}/{backend} {name}");
                let git_out = git_committer_only(expected.path(), home.path(), args)?;
                let rgit_out = rgit_no_id(actual.path(), home.path(), args)?;
                assert_eq!(
                    git_out.status.code(),
                    Some(expected_code),
                    "{label} C Git unexpected exit: {git_out:?}"
                );
                assert_eq!(
                    rgit_out.status.code(),
                    Some(expected_code),
                    "{label} rgit unexpected exit: {rgit_out:?}"
                );
                if expect_paused_msg {
                    let stderr = String::from_utf8_lossy(&rgit_out.stderr);
                    assert!(
                        stderr.contains(
                            "Automatic merge went well; stopped before committing as requested"
                        ),
                        "{label}: missing paused message in stderr: {stderr:?}"
                    );
                    assert_eq!(
                        fs::read(actual.path().join(".git/MERGE_MSG"))?,
                        fs::read(expected.path().join(".git/MERGE_MSG"))?,
                        "{label}: MERGE_MSG mismatch"
                    );
                }
                assert_same_merge_state(
                    expected.path(),
                    actual.path(),
                    name != "up-to-date",
                    name != "ours no-commit",
                    &label,
                )?;

                // Verify --abort works without identity when MERGE_HEAD is present.
                if actual.path().join(".git/MERGE_HEAD").exists() {
                    let g_abort =
                        git_no_id(expected.path(), home.path(), true, &["merge", "--abort"])?;
                    let r_abort = rgit_no_id(actual.path(), home.path(), &["merge", "--abort"])?;
                    assert_eq!(
                        g_abort.status.code(),
                        Some(0),
                        "{label} git --abort: {g_abort:?}"
                    );
                    assert_eq!(
                        r_abort.status.code(),
                        Some(0),
                        "{label} rgit --abort: {r_abort:?}"
                    );
                    assert_same_merge_state(
                        expected.path(),
                        actual.path(),
                        true,
                        true,
                        &format!("{label} abort"),
                    )?;
                }
            }

            // 2. Fast-forward merges without identity across core.logAllRefUpdates=true & false.
            for log_setting in ["true", "false"] {
                for strip_logs in [false, true] {
                    if strip_logs && (log_setting == "true" || backend == "reftable") {
                        continue;
                    }
                    for args in [
                        &["merge", "ff_ahead"][..],
                        &["merge", "--ff-only", "ff_ahead"][..],
                        &["merge", "--no-commit", "ff_ahead"][..],
                    ] {
                        let Some((expected, actual, home)) = pair(hash, backend)? else {
                            continue;
                        };
                        let label = format!(
                            "{hash}/{backend} ff {args:?} logAllRefUpdates={log_setting} strip={strip_logs}"
                        );
                        for dir in [expected.path(), actual.path()] {
                            git(dir, &["config", "core.logAllRefUpdates", log_setting])?;
                            if strip_logs {
                                fs::remove_dir_all(dir.join(".git/logs"))?;
                            }
                        }
                        let g_out = git_no_id(expected.path(), home.path(), true, args)?;
                        let r_out = rgit_no_id(actual.path(), home.path(), args)?;
                        assert_eq!(g_out.status.code(), Some(0), "{label} git: {g_out:?}");
                        assert_eq!(r_out.status.code(), Some(0), "{label} rgit: {r_out:?}");
                        assert_same_merge_state(
                            expected.path(),
                            actual.path(),
                            true,
                            true,
                            &label,
                        )?;
                        if strip_logs {
                            assert_eq!(
                                actual.path().join(".git/logs").exists(),
                                expected.path().join(".git/logs").exists(),
                                "{label}: .git/logs creation mismatch"
                            );
                        }
                    }
                }
            }

            // 3. Real merge commits MUST require identity and fail cleanly BEFORE any mutation.
            let commit_cases: &[(&str, &[&str])] = &[
                ("diverged clean commit", &["merge", "--no-edit", "feat"]),
                (
                    "no-ff commit",
                    &["merge", "--no-ff", "--no-edit", "ff_ahead"],
                ),
                ("ours commit", &["merge", "-s", "ours", "--no-edit", "feat"]),
                ("octopus commit", &["merge", "--no-edit", "feat", "feat2"]),
            ];
            for &(name, args) in commit_cases {
                let Some((expected, actual, home)) = pair(hash, backend)? else {
                    continue;
                };
                let label = format!("{hash}/{backend} {name}");
                let before_rgit = full_tree_snapshot(actual.path())?;
                let g_out = git_no_id(expected.path(), home.path(), true, args)?;
                let r_out = rgit_no_id(actual.path(), home.path(), args)?;
                assert_eq!(
                    g_out.status.code(),
                    Some(128),
                    "{label} git expected 128: {g_out:?}"
                );
                assert_eq!(
                    r_out.status.code(),
                    Some(128),
                    "{label} rgit expected 128: {r_out:?}"
                );
                let stderr = String::from_utf8_lossy(&r_out.stderr);
                assert!(
                    stderr.contains("identity unknown"),
                    "{label}: expected identity error, got: {stderr:?}"
                );
                assert_eq!(
                    full_tree_snapshot(actual.path())?,
                    before_rgit,
                    "{label}: rgit mutated repository on refused merge commit"
                );
                git(
                    actual.path(),
                    &["fsck", "--strict", "--no-dangling", "--no-progress"],
                )?;
            }
        }
    }
    Ok(())
}

#[test]
fn merge_continue_and_branch_mergeoptions_gate_identity() -> Result {
    for hash in HASHES {
        let Some((expected, actual, home)) = pair(hash, "files")? else {
            continue;
        };

        // Start a paused merge via branch.main.mergeoptions without identity.
        for dir in [expected.path(), actual.path()] {
            git(
                dir,
                &["config", "branch.main.mergeoptions", "--no-ff --no-commit"],
            )?;
        }
        let g_start = git_committer_only(expected.path(), home.path(), &["merge", "ff_ahead"])?;
        let r_start = rgit_no_id(actual.path(), home.path(), &["merge", "ff_ahead"])?;
        assert_eq!(
            g_start.status.code(),
            Some(0),
            "{hash} git start: {g_start:?}"
        );
        assert_eq!(
            r_start.status.code(),
            Some(0),
            "{hash} rgit start: {r_start:?}"
        );
        assert_same_merge_state(
            expected.path(),
            actual.path(),
            true,
            true,
            &format!("{hash} mergeoptions"),
        )?;

        // Continuing without identity fails with exit 128 and leaves paused state intact.
        let paused_snap = full_tree_snapshot(actual.path())?;
        let g_cont_fail = git_no_id(expected.path(), home.path(), true, &["merge", "--continue"])?;
        let r_cont_fail = rgit_no_id(actual.path(), home.path(), &["merge", "--continue"])?;
        assert_eq!(g_cont_fail.status.code(), Some(128), "{g_cont_fail:?}");
        assert_eq!(r_cont_fail.status.code(), Some(128), "{r_cont_fail:?}");
        assert_eq!(full_tree_snapshot(actual.path())?, paused_snap);

        // Supplying identity via -c user.name / -c user.email lets --continue succeed.
        let r_cont_ok = rgit_no_id(
            actual.path(),
            home.path(),
            &[
                "-c",
                "user.name=Resolver",
                "-c",
                "user.email=resolver@example.invalid",
                "merge",
                "--continue",
            ],
        )?;
        assert_eq!(r_cont_ok.status.code(), Some(0), "{r_cont_ok:?}");
        assert!(!actual.path().join(".git/MERGE_HEAD").exists());
        let parents = git(actual.path(), &["rev-list", "--parents", "-n", "1", "HEAD"])?;
        assert_eq!(
            String::from_utf8_lossy(&parents.stdout)
                .split_whitespace()
                .count(),
            3,
            "{hash}: expected 2-parent merge commit"
        );
        git(
            actual.path(),
            &["fsck", "--strict", "--no-dangling", "--no-progress"],
        )?;
    }
    Ok(())
}

#[test]
fn partial_identity_env_fails_cleanly_only_when_committing() -> Result {
    let Some((_, actual, home)) = pair("sha1", "files")? else {
        return Ok(());
    };
    let before = full_tree_snapshot(actual.path())?;

    // Only GIT_COMMITTER_* set (author missing): real merge commit fails cleanly without mutations.
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_rgit"));
    cmd.arg("-C").arg(actual.path());
    strip_identity_env(&mut cmd, home.path());
    cmd.env("GIT_COMMITTER_NAME", "Committer")
        .env("GIT_COMMITTER_EMAIL", "committer@example.invalid")
        .args(["merge", "feat"]);
    let out = run_rgit_or_spawn(&mut cmd, &[])?;
    assert_eq!(out.status.code(), Some(128), "{out:?}");
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("author identity unknown"),
        "{out:?}"
    );
    assert_eq!(full_tree_snapshot(actual.path())?, before);

    // Only GIT_AUTHOR_* set (committer missing): real merge commit fails cleanly without mutations.
    let mut cmd2 = Command::new(env!("CARGO_BIN_EXE_rgit"));
    cmd2.arg("-C").arg(actual.path());
    strip_identity_env(&mut cmd2, home.path());
    cmd2.env("GIT_AUTHOR_NAME", "Author")
        .env("GIT_AUTHOR_EMAIL", "author@example.invalid")
        .args(["merge", "feat"]);
    let out2 = run_rgit_or_spawn(&mut cmd2, &[])?;
    assert_eq!(out2.status.code(), Some(128), "{out2:?}");
    assert!(
        String::from_utf8_lossy(&out2.stderr).contains("committer identity unknown"),
        "{out2:?}"
    );
    assert_eq!(full_tree_snapshot(actual.path())?, before);

    // With --no-commit, only GIT_AUTHOR_* set (committer missing) succeeds.
    let mut cmd3 = Command::new(env!("CARGO_BIN_EXE_rgit"));
    cmd3.arg("-C").arg(actual.path());
    strip_identity_env(&mut cmd3, home.path());
    cmd3.env("GIT_AUTHOR_NAME", "Author")
        .env("GIT_AUTHOR_EMAIL", "author@example.invalid")
        .args(["merge", "--no-commit", "feat"]);
    let out3 = run_rgit_or_spawn(&mut cmd3, &[])?;
    assert_eq!(out3.status.code(), Some(0), "{out3:?}");
    assert!(actual.path().join(".git/MERGE_HEAD").exists());
    Ok(())
}

#[test]
fn cli_log_all_ref_updates_overrides_and_invalid_reflog_identity_preflight() -> Result {
    // 1. `-c core.logAllRefUpdates=always` succeeds on a fast-forward merge
    // without identity and creates reflogs even when the repo has no logs yet.
    {
        let Some((expected, actual, home)) = pair("sha1", "files")? else {
            return Ok(());
        };
        for dir in [expected.path(), actual.path()] {
            git(dir, &["config", "core.logAllRefUpdates", "false"])?;
            fs::remove_dir_all(dir.join(".git/logs"))?;
        }
        let g_out = git_no_id(
            expected.path(),
            home.path(),
            true,
            &["-c", "core.logAllRefUpdates=always", "merge", "ff_ahead"],
        )?;
        let r_out = rgit_no_id(
            actual.path(),
            home.path(),
            &["-c", "core.logAllRefUpdates=always", "merge", "ff_ahead"],
        )?;
        assert_eq!(g_out.status.code(), Some(0), "git: {g_out:?}");
        assert_eq!(r_out.status.code(), Some(0), "rgit: {r_out:?}");
        assert!(actual.path().join(".git/logs/HEAD").exists());
        assert!(actual.path().join(".git/logs/refs/heads/main").exists());
        assert_same_merge_state(
            expected.path(),
            actual.path(),
            true,
            true,
            "-c core.logAllRefUpdates=always",
        )?;
    }

    // 2. `-c core.logAllRefUpdates=false` overrides repo `core.logAllRefUpdates=always`
    // and skips creating reflogs when none exist yet.
    {
        let Some((expected, actual, home)) = pair("sha1", "files")? else {
            return Ok(());
        };
        for dir in [expected.path(), actual.path()] {
            git(dir, &["config", "core.logAllRefUpdates", "always"])?;
            fs::remove_dir_all(dir.join(".git/logs"))?;
        }
        let g_out = git_no_id(
            expected.path(),
            home.path(),
            true,
            &["-c", "core.logAllRefUpdates=false", "merge", "ff_ahead"],
        )?;
        let r_out = rgit_no_id(
            actual.path(),
            home.path(),
            &["-c", "core.logAllRefUpdates=false", "merge", "ff_ahead"],
        )?;
        assert_eq!(g_out.status.code(), Some(0), "git: {g_out:?}");
        assert_eq!(r_out.status.code(), Some(0), "rgit: {r_out:?}");
        assert!(!actual.path().join(".git/logs").exists());
        assert_same_merge_state(
            expected.path(),
            actual.path(),
            true,
            true,
            "-c core.logAllRefUpdates=false overriding always",
        )?;
    }

    // 3. Invalid fallback reflog identity (empty or angle-bracketed committer
    // name) on a fast-forward merge with reflogs enabled fails cleanly BEFORE
    // mutating ORIG_HEAD, journal, worktree, or index.
    for bad_name in ["", "<<<>>>"] {
        let Some((_, actual, home)) = pair("sha1", "files")? else {
            return Ok(());
        };
        let before = full_tree_snapshot(actual.path())?;
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_rgit"));
        cmd.arg("-C").arg(actual.path());
        strip_identity_env(&mut cmd, home.path());
        cmd.env("GIT_COMMITTER_NAME", bad_name)
            .args(["merge", "ff_ahead"]);
        let out = run_rgit_or_spawn(&mut cmd, &[])?;
        assert_eq!(
            out.status.code(),
            Some(128),
            "bad_name={bad_name:?} expected 128: {out:?}"
        );
        assert_eq!(
            full_tree_snapshot(actual.path())?,
            before,
            "bad_name={bad_name:?} mutated repository before failing"
        );
        git(
            actual.path(),
            &["fsck", "--strict", "--no-dangling", "--no-progress"],
        )?;
    }
    Ok(())
}
