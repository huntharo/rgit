//! PWR-483: merge strategies and `--squash`, extended diff presentation,
//! and maintainer commands, checked against black-box C Git on independent
//! fixtures across SHA-1/SHA-256 and files/reftable.

#[allow(unused_imports)]
use crate::support;

use std::{
    fs,
    path::Path,
    process::{Command, Output},
};

use support::{Result, git, git_command};
use tempfile::TempDir;

const HASHES: [&str; 2] = ["sha1", "sha256"];
const BACKENDS: [&str; 2] = ["files", "reftable"];

fn repository(hash: &str, backend: &str) -> Result<Option<TempDir>> {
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
    use std::io::Write;
    let mut config = fs::OpenOptions::new()
        .append(true)
        .open(root.path().join(".git/config"))?;
    writeln!(
        config,
        "[user]\n\tname = Test\n\temail = test@example.invalid\n[gc]\n\tauto = 0\n[maintenance]\n\tauto = false"
    )?;
    Ok(Some(root))
}

/// Two identical repositories: one for C Git, one for rgit.
fn pair(
    hash: &str,
    backend: &str,
    build: impl Fn(&Path) -> Result,
) -> Result<Option<(TempDir, TempDir)>> {
    let Some(expected) = repository(hash, backend)? else {
        return Ok(None);
    };
    build(expected.path())?;
    let actual = tempfile::tempdir()?;
    support::copy_dir_all(expected.path(), actual.path())?;
    Ok(Some((expected, actual)))
}

fn rgit(root: &Path) -> Command {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_rgit"));
    cmd.arg("-C")
        .arg(root)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", root.join("no-global-config"))
        .env_remove("GIT_CONFIG_COUNT")
        .env_remove("GIT_CONFIG_PARAMETERS")
        .env("GIT_AUTHOR_NAME", "Test")
        .env("GIT_AUTHOR_EMAIL", "test@example.invalid")
        .env("GIT_COMMITTER_NAME", "Test")
        .env("GIT_COMMITTER_EMAIL", "test@example.invalid")
        .env("GIT_AUTHOR_DATE", "2026-01-01T00:00:00Z")
        .env("GIT_COMMITTER_DATE", "2026-01-01T00:00:00Z")
        .env("GIT_EDITOR", "true");
    cmd
}

fn run(mut command: Command, args: &[&str]) -> Result<Output> {
    command.args(args);
    support::run_rgit_or_spawn(&mut command, &[])
}

fn write(root: &Path, path: &str, data: &[u8]) -> Result {
    if let Some(parent) = Path::new(path).parent() {
        fs::create_dir_all(root.join(parent))?;
    }
    fs::write(root.join(path), data)?;
    Ok(())
}

fn commit(root: &Path, path: &str, data: &[u8], msg: &str) -> Result {
    write(root, path, data)?;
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

/// Commit at a distinct, increasing timestamp so date ordering is total.
fn commit_at(root: &Path, path: &str, data: &[u8], msg: &str, tick: u32) -> Result {
    write(root, path, data)?;
    git(root, &["add", path])?;
    let date = format!("2026-01-01T00:{:02}:{:02}Z", tick / 60, tick % 60);
    let out = git_command(root)
        .env("GIT_AUTHOR_DATE", &date)
        .env("GIT_COMMITTER_DATE", &date)
        .args([
            "-c",
            "gc.auto=0",
            "-c",
            "maintenance.auto=false",
            "commit",
            "-q",
            "-m",
            msg,
        ])
        .output()?;
    assert!(out.status.success(), "{out:?}");
    Ok(())
}

fn rev(root: &Path, spec: &str) -> Result<Vec<u8>> {
    let out = git_command(root)
        .args(["rev-parse", "--verify", "-q", spec])
        .output()?;
    Ok(out.stdout)
}

fn git_dir_file(root: &Path, name: &str) -> Option<Vec<u8>> {
    fs::read(root.join(".git").join(name)).ok()
}

/// Everything a merge can publish: HEAD, its tree and parents, the index,
/// tracked worktree bytes and the merge-state files C Git defines.
fn snapshot(root: &Path) -> Result<Vec<(String, Vec<u8>)>> {
    let mut state = vec![
        ("HEAD".to_owned(), rev(root, "HEAD")?),
        ("tree".to_owned(), rev(root, "HEAD^{tree}")?),
        (
            "parents".to_owned(),
            git(root, &["rev-parse", "HEAD^@"])?.stdout,
        ),
        (
            "message".to_owned(),
            git(root, &["log", "-1", "--format=%B"])?.stdout,
        ),
        ("index".to_owned(), git(root, &["ls-files", "-s"])?.stdout),
    ];
    let files = git(root, &["ls-files", "-z"])?.stdout;
    for name in files.split(|&b| b == 0).filter(|name| !name.is_empty()) {
        let name = String::from_utf8_lossy(name).into_owned();
        state.push((name.clone(), fs::read(root.join(&name)).unwrap_or_default()));
    }
    for marker in [
        "MERGE_HEAD",
        "MERGE_MSG",
        "MERGE_MODE",
        "SQUASH_MSG",
        "CHERRY_PICK_HEAD",
    ] {
        state.push((
            marker.to_owned(),
            git_dir_file(root, marker).unwrap_or_default(),
        ));
    }
    Ok(state)
}

/// C Git appends a commented conflict list to `MERGE_MSG` for every stopped
/// integration; rgit writes that list only for `--squash` (see
/// docs/compatibility.md), so compare the message body.
fn without_conflict_list(
    mut state: Vec<(String, Vec<u8>)>,
    squash: bool,
) -> Vec<(String, Vec<u8>)> {
    for (name, value) in &mut state {
        if name == "MERGE_MSG"
            && !squash
            && let Some(at) = value.windows(14).position(|w| w == b"\n# Conflicts:\n")
        {
            value.truncate(at);
        }
    }
    state
}

fn assert_same_state(expected: &Path, actual: &Path, context: &str) -> Result {
    let squash = expected.join(".git/SQUASH_MSG").exists();
    let (expected, actual) = (
        without_conflict_list(snapshot(expected)?, squash),
        without_conflict_list(snapshot(actual)?, squash),
    );
    for (left, right) in expected.iter().zip(&actual) {
        assert_eq!(left, right, "{context}: {}", left.0);
    }
    assert_eq!(expected.len(), actual.len(), "{context}");
    Ok(())
}

fn no_rgit_state(root: &Path) {
    for name in [
        "rgit-integration",
        "index.lock",
        "HEAD.lock",
        "worktrees.rgit.lock",
    ] {
        assert!(!root.join(".git").join(name).exists(), "{name}");
    }
}

/// base / ours / theirs for one file, with an unrelated path on each side.
fn three_way(root: &Path, base: &[u8], ours: &[u8], theirs: &[u8]) -> Result {
    commit(root, "file", base, "base")?;
    commit(root, "shared", b"shared\n", "shared")?;
    git(root, &["checkout", "-q", "-b", "side"])?;
    commit(root, "file", theirs, "their change")?;
    commit(root, "theirs-only", b"theirs\n", "their addition")?;
    git(root, &["checkout", "-q", "main"])?;
    commit(root, "file", ours, "our change")?;
    Ok(())
}

const SCENARIOS: &[(&[u8], &[u8], &[u8])] = &[
    // Adjacent edits conflict; whitespace-only edits vanish under -X.
    (b"x\ny\nz\n", b"x \ny\nz\n", b"x\nY\nz\n"),
    (
        b"a b\nkeep\nc\n",
        b"a  b\nkeep\nc\n",
        b"a\tb\nkeep\nchanged\n",
    ),
    (
        b"l1\r\nl2\r\nl3\r\n",
        b"l1\nl2\nl3\n",
        b"l1\r\nL2\r\nl3\r\n",
    ),
    (
        b"one\ntwo\nthree\n",
        b"one\nTWO\nthree\n",
        b"one\n2\nthree\n",
    ),
    (
        b"1\n2\n3\n4\n5\n6\n7\n",
        b"1\n2 \nX\n4\n5\n6\n7\n",
        b"1\n2\n3\n4\n5\n6 \nY\n",
    ),
    (b"1\n2\n3\n", b"1\nnew\n2\n3\n", b"1\n2x\n3\n"),
    (b"\0bin\n", b"\0ours\n", b"\0theirs\n"),
];

const OPTIONS: &[&[&str]] = &[
    &[],
    &["-X", "ours"],
    &["-X", "theirs"],
    &["-X", "ignore-space-at-eol"],
    &["--strategy-option=ignore-space-change"],
    &["-X", "ignore-all-space"],
    &["-X", "ignore-all-space", "-X", "theirs"],
    &["-s", "ours"],
    &["--strategy=ort", "-X", "ours"],
];

#[test]
fn merge_strategies_and_options_match_c_git() -> Result {
    for hash in HASHES {
        for backend in BACKENDS {
            // Every scenario runs on the diagonal combinations; the others
            // keep a representative subset to bound the oracle's runtime.
            let diagonal = (hash == "sha1") == (backend == "files");
            let count = if diagonal { SCENARIOS.len() } else { 3 };
            for (index, &(base, ours, theirs)) in SCENARIOS.iter().enumerate().take(count) {
                for options in OPTIONS {
                    let Some((expected, actual)) =
                        pair(hash, backend, |root| three_way(root, base, ours, theirs))?
                    else {
                        continue;
                    };
                    let mut args = vec!["merge"];
                    args.extend_from_slice(options);
                    args.extend(["-m", "merge side", "side"]);
                    let oracle = run(git_command(expected.path()), &args)?;
                    let result = run(rgit(actual.path()), &args)?;
                    let context = format!("{hash}/{backend} scenario {index} {options:?}");
                    assert_eq!(
                        oracle.status.code(),
                        result.status.code(),
                        "{context}: {result:?}"
                    );
                    assert_same_state(expected.path(), actual.path(), &context)?;
                    if result.status.success() {
                        no_rgit_state(actual.path());
                        git(actual.path(), &["fsck", "--strict"])?;
                    } else {
                        // A conflicted merge stays resumable and abortable.
                        let abort = run(rgit(actual.path()), &["merge", "--abort"])?;
                        assert!(abort.status.success(), "{context}: {abort:?}");
                        no_rgit_state(actual.path());
                    }
                }
            }
        }
    }
    Ok(())
}

#[test]
fn ours_strategy_records_every_head_without_changing_the_tree() -> Result {
    for hash in HASHES {
        for backend in BACKENDS {
            let build = |root: &Path| -> Result {
                commit(root, "file", b"base\n", "base")?;
                for (branch, body) in [("one", b"one\n".as_slice()), ("two", b"two\n")] {
                    git(root, &["checkout", "-q", "-b", branch, "main"])?;
                    commit(root, branch, body, branch)?;
                }
                git(root, &["checkout", "-q", "main"])?;
                Ok(())
            };
            for targets in [&["one"][..], &["one", "two"]] {
                let Some((expected, actual)) = pair(hash, backend, build)? else {
                    continue;
                };
                // Even a fast-forwardable head becomes a real merge under -s ours.
                let mut args = vec!["merge", "-s", "ours"];
                args.extend_from_slice(targets);
                let oracle = run(git_command(expected.path()), &args)?;
                assert!(oracle.status.success(), "{oracle:?}");
                let result = run(rgit(actual.path()), &args)?;
                assert!(result.status.success(), "{result:?}");
                assert_same_state(expected.path(), actual.path(), &format!("{targets:?}"))?;
                assert_eq!(
                    rev(actual.path(), "HEAD^{tree}")?,
                    rev(actual.path(), "HEAD^1^{tree}")?
                );
            }
            // Unsupported strategies are refused before any write.
            let Some((_, actual)) = pair(hash, backend, build)? else {
                continue;
            };
            let before = snapshot(actual.path())?;
            let refused = run(rgit(actual.path()), &["merge", "-s", "unsupported", "one"])?;
            assert_eq!(refused.status.code(), Some(128), "{refused:?}");
            let refused = run(rgit(actual.path()), &["merge", "-X", "unknown", "one"])?;
            assert_eq!(refused.status.code(), Some(128), "{refused:?}");
            assert_eq!(before, snapshot(actual.path())?);
        }
    }
    Ok(())
}

fn squash_fixture(root: &Path, conflict: bool) -> Result {
    commit(root, "file", b"a\nb\nc\nd\ne\n", "base")?;
    git(root, &["checkout", "-q", "-b", "side"])?;
    commit(root, "file", b"a\nB\nc\nd\ne\n", "side change")?;
    commit(root, "added", b"new\n", "side addition")?;
    commit(root, "nested/deep", b"deep\n", "side nested")?;
    git(root, &["checkout", "-q", "main"])?;
    if conflict {
        commit(root, "file", b"a\nb2\nc\nd\ne\n", "main conflict")?;
    } else {
        commit(root, "file", b"a\nb\nc\nd\nE\n", "main change")?;
    }
    Ok(())
}

#[test]
fn squash_merge_stages_without_merge_head_and_commit_consumes_squash_msg() -> Result {
    for hash in HASHES {
        for backend in BACKENDS {
            for (conflict, options) in [
                (false, &[][..]),
                (true, &[][..]),
                (true, &["-X", "theirs"][..]),
                (false, &["-X", "ignore-all-space"][..]),
            ] {
                let Some((expected, actual)) =
                    pair(hash, backend, |root| squash_fixture(root, conflict))?
                else {
                    continue;
                };
                let (e, a) = (expected.path(), actual.path());
                let head = rev(a, "HEAD")?;
                let mut args = vec!["merge", "--squash"];
                args.extend_from_slice(options);
                args.push("side");
                let oracle = run(git_command(e), &args)?;
                let result = run(rgit(a), &args)?;
                let context = format!("{hash}/{backend} conflict={conflict} {options:?}");
                assert_eq!(
                    oracle.status.code(),
                    result.status.code(),
                    "{context}: {result:?}"
                );
                assert!(
                    String::from_utf8_lossy(&result.stdout)
                        .contains("Squash commit -- not updating HEAD"),
                    "{context}"
                );
                assert_same_state(e, a, &context)?;
                assert_eq!(rev(a, "HEAD")?, head, "{context}: HEAD must not move");
                assert!(!a.join(".git/MERGE_HEAD").exists(), "{context}");
                assert!(a.join(".git/SQUASH_MSG").is_file(), "{context}");
                no_rgit_state(a);
                if !result.status.success() {
                    for root in [e, a] {
                        write(root, "file", b"a\nresolved\nc\nd\ne\n")?;
                        git(root, &["add", "file"])?;
                    }
                }
                // Without -m the editor template is SQUASH_MSG; the editor keeps it.
                let mut oracle_cmd = git_command(e);
                oracle_cmd.env("GIT_EDITOR", "true");
                let oracle = run(oracle_cmd, &["-c", "core.editor=true", "commit", "-q"])?;
                assert!(oracle.status.success(), "{context}: {oracle:?}");
                let result = run(rgit(a), &["commit", "-q"])?;
                assert!(result.status.success(), "{context}: {result:?}");
                assert_eq!(rev(e, "HEAD")?, rev(a, "HEAD")?, "{context}: commit bytes");
                assert_eq!(
                    git(a, &["rev-list", "--parents", "-n1", "HEAD"])?
                        .stdout
                        .split(|&b| b == b' ')
                        .count(),
                    2
                );
                assert_same_state(e, a, &context)?;
                for name in ["SQUASH_MSG", "MERGE_MSG"] {
                    assert!(!a.join(".git").join(name).exists(), "{context}: {name}");
                }
                git(a, &["fsck", "--strict"])?;
            }
            // Fast-forward squash moves only the worktree and index; reset
            // retires the squash message.
            let Some((expected, actual)) = pair(hash, backend, |root| {
                squash_fixture(root, false)?;
                git(root, &["reset", "-q", "--hard", "main~1"])?;
                Ok(())
            })?
            else {
                continue;
            };
            let (e, a) = (expected.path(), actual.path());
            let oracle = run(git_command(e), &["merge", "--squash", "side"])?;
            let result = run(rgit(a), &["merge", "--squash", "side"])?;
            assert_eq!(oracle.status.code(), result.status.code(), "{result:?}");
            assert_same_state(e, a, "fast-forward squash")?;
            for mode in ["--mixed", "--soft", "--hard"] {
                for root in [e, a] {
                    git(root, &["reset", "-q", "--hard", "HEAD"])?;
                    git(root, &["clean", "-fdq"])?;
                }
                run(git_command(e), &["merge", "--squash", "side"])?;
                let squashed = run(rgit(a), &["merge", "--squash", "side"])?;
                assert!(squashed.status.success(), "{squashed:?}");
                assert!(a.join(".git/SQUASH_MSG").is_file(), "{mode}");
                run(git_command(e), &["reset", "-q", mode, "HEAD"])?;
                let reset = run(rgit(a), &["reset", mode, "HEAD"])?;
                assert!(reset.status.success(), "{reset:?}");
                assert!(!a.join(".git/SQUASH_MSG").exists(), "{mode}");
                assert_same_state(e, a, mode)?;
            }
            let up_to_date = run(rgit(a), &["merge", "--squash", "main"])?;
            assert!(up_to_date.status.success());
            assert_eq!(
                String::from_utf8_lossy(&up_to_date.stdout),
                "Already up to date. (nothing to squash)\n"
            );
            let refused = run(rgit(a), &["merge", "--squash", "--no-ff", "side"])?;
            assert_eq!(refused.status.code(), Some(2), "{refused:?}");
        }
    }
    Ok(())
}

#[test]
fn replay_commands_accept_strategy_options_like_c_git() -> Result {
    let build = |root: &Path| -> Result {
        commit(root, "file", b"a\nb\nc\nd\n", "base")?;
        git(root, &["checkout", "-q", "-b", "side"])?;
        commit(root, "file", b"a\nB\nc\nd\n", "side one")?;
        commit(root, "file", b"a\nB\nc\nD\n", "side two")?;
        git(root, &["checkout", "-q", "main"])?;
        commit(root, "file", b"a\nb2\nc\nd\n", "main one")?;
        commit(root, "other", b"other\n", "main two")?;
        Ok(())
    };
    for hash in HASHES {
        for backend in BACKENDS {
            for args in [
                &["cherry-pick", "-X", "theirs", "side~1"][..],
                &["cherry-pick", "--strategy-option=theirs", "side~1", "side"],
                &["revert", "-X", "theirs", "HEAD~1"],
                &["rebase", "-X", "theirs", "side"],
                &["rebase", "-X", "ours", "side"],
                &[
                    "rebase",
                    "-X",
                    "ignore-all-space",
                    "--onto",
                    "side",
                    "main~2",
                ],
            ] {
                let Some((expected, actual)) = pair(hash, backend, build)? else {
                    continue;
                };
                let (e, a) = (expected.path(), actual.path());
                let oracle = run(git_command(e), args)?;
                let result = run(rgit(a), args)?;
                let context = format!("{hash}/{backend} {args:?}");
                assert_eq!(
                    oracle.status.code(),
                    result.status.code(),
                    "{context}: {result:?}"
                );
                assert_same_state(e, a, &context)?;
                assert_eq!(
                    git(e, &["log", "--format=%T %s"])?.stdout,
                    git(a, &["log", "--format=%T %s"])?.stdout,
                    "{context}"
                );
                if result.status.success() {
                    no_rgit_state(a);
                }
            }
        }
    }
    Ok(())
}

#[test]
fn renormalize_merges_line_ending_normalization_like_c_git() -> Result {
    let build = |root: &Path| -> Result {
        commit(root, "file", b"l1\r\nl2\r\nl3\r\nl4\r\n", "crlf base")?;
        git(root, &["checkout", "-q", "-b", "side"])?;
        commit(root, "file", b"l1\r\nL2\r\nl3\r\nl4\r\n", "side edit")?;
        git(root, &["checkout", "-q", "main"])?;
        commit(root, ".gitattributes", b"* text=auto\n", "attributes")?;
        git(root, &["add", "--renormalize", "file"])?;
        git(root, &["commit", "-q", "-m", "normalize"])?;
        commit(root, "file", b"l1\nl2\nl3\nL4\n", "main edit")?;
        Ok(())
    };
    for hash in HASHES {
        for backend in BACKENDS {
            for options in [
                &[][..],
                &["-X", "renormalize"],
                &["-X", "renormalize", "-X", "no-renormalize"],
            ] {
                let Some((expected, actual)) = pair(hash, backend, build)? else {
                    continue;
                };
                let mut args = vec!["merge"];
                args.extend_from_slice(options);
                args.extend(["-m", "merge side", "side"]);
                let oracle = run(git_command(expected.path()), &args)?;
                let result = run(rgit(actual.path()), &args)?;
                let context = format!("{hash}/{backend} {options:?}");
                assert_eq!(
                    oracle.status.code(),
                    result.status.code(),
                    "{context}: {result:?}"
                );
                assert_same_state(expected.path(), actual.path(), &context)?;
            }
        }
    }
    Ok(())
}

#[test]
fn interrupted_squash_recovers_with_continue_or_abort() -> Result {
    for hash in HASHES {
        for backend in BACKENDS {
            for (point, recovery) in [
                ("integration.before-checkout", "--abort"),
                ("merge.squash-before-message", "--continue"),
                ("merge.squash-before-message", "--abort"),
                ("merge.squash-before-journal", "--continue"),
            ] {
                for conflict in [false, true] {
                    let Some((expected, actual)) =
                        pair(hash, backend, |root| squash_fixture(root, conflict))?
                    else {
                        continue;
                    };
                    let (e, a) = (expected.path(), actual.path());
                    let before = snapshot(a)?;
                    let context =
                        format!("{hash}/{backend} {point} {recovery} conflict={conflict}");
                    let interrupted = rgit(a)
                        .args(["merge", "--squash", "side"])
                        .env("RGIT_FAILPOINT", format!("{point}:error"))
                        .output()?;
                    assert_eq!(
                        interrupted.status.code(),
                        Some(128),
                        "{context}: {interrupted:?}"
                    );
                    assert!(
                        String::from_utf8_lossy(&interrupted.stderr).contains(point),
                        "{context}"
                    );
                    assert!(a.join(".git/rgit-integration").is_file(), "{context}");
                    assert_eq!(rev(a, "HEAD")?, before[0].1, "{context}: HEAD never moves");
                    // Another integration or a commit cannot start meanwhile.
                    let blocked = run(rgit(a), &["commit", "-q", "-m", "blocked"])?;
                    assert_ne!(blocked.status.code(), Some(0), "{context}");
                    let recovered = run(rgit(a), &["merge", recovery])?;
                    if recovery == "--abort" {
                        assert!(recovered.status.success(), "{context}: {recovered:?}");
                        assert_eq!(before, snapshot(a)?, "{context}");
                        assert!(!a.join(".git/SQUASH_MSG").exists(), "{context}");
                    } else {
                        assert_eq!(
                            recovered.status.code(),
                            Some(u8::from(conflict).into()),
                            "{context}: {recovered:?}"
                        );
                        let oracle = run(git_command(e), &["merge", "--squash", "side"])?;
                        assert_eq!(oracle.status.code(), recovered.status.code(), "{context}");
                        assert_same_state(e, a, &context)?;
                    }
                    no_rgit_state(a);
                }
            }
            // A crashed writer leaves its lock; recovery refuses until the
            // operator removes it, then converges.
            let Some((expected, actual)) = pair(hash, backend, |root| squash_fixture(root, false))?
            else {
                continue;
            };
            let (e, a) = (expected.path(), actual.path());
            let crashed = rgit(a)
                .args(["merge", "--squash", "side"])
                .env("RGIT_FAILPOINT", "merge.squash-before-message")
                .output()?;
            assert!(!crashed.status.success(), "{crashed:?}");
            assert!(!a.join(".git/worktrees.rgit.lock").exists());
            let stale = a.join(".git/.guard-worktrees.rgit");
            let live_writer = fs::File::open(&stale)?;
            // Windows denies reads through other handles while this lock is held.
            let contents = fs::read(&stale)?;
            live_writer.try_lock()?;
            let refused = run(rgit(a), &["merge", "--continue"])?;
            assert_eq!(refused.status.code(), Some(128), "{refused:?}");
            live_writer.unlock()?;
            drop(live_writer);
            assert_eq!(fs::read(&stale)?, contents);

            let resumed = run(rgit(a), &["merge", "--continue"])?;
            assert!(resumed.status.success(), "{resumed:?}");
            run(git_command(e), &["merge", "--squash", "side"])?;
            assert_same_state(e, a, "crash recovery")?;
            no_rgit_state(a);
        }
    }
    Ok(())
}

#[test]
#[cfg(target_os = "macos")]
fn native_apfs_squash_detects_live_and_final_unmapped_changes() -> Result {
    let helper =
        Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/lifecycle_support/apfs_write_gate.py");
    for hash in HASHES {
        for backend in BACKENDS {
            for phase in ["live", "final-unmap"] {
                let Some(repo) = repository(hash, backend)? else {
                    continue;
                };
                let root = repo.path();
                commit(root, "mapped", b"mapped base bytes\n", "base")?;
                git(root, &["checkout", "-q", "-b", "side"])?;
                commit(root, "mapped", b"mapped side bytes\n", "side")?;
                git(root, &["checkout", "-q", "main"])?;
                commit(root, "other", b"main\n", "main")?;
                let head = rev(root, "HEAD")?;
                let body = fs::read(root.join("mapped"))?;
                let index = fs::read(root.join(".git/index"))?;
                let output = Command::new("python3")
                    .arg(&helper)
                    .arg(root)
                    .arg(phase)
                    .arg("::command::")
                    .arg(env!("CARGO_BIN_EXE_rgit"))
                    .arg("-C")
                    .arg(root)
                    .args(["merge", "--squash", "side"])
                    .output()?;
                assert!(output.status.success(), "{output:?}");
                let evidence = std::str::from_utf8(&output.stdout)?;
                if evidence.contains("STATUS SKIP") && std::env::var_os("CI").is_none() {
                    eprintln!("{evidence}");
                    continue;
                }
                assert!(evidence.contains("STATUS PASS APFS"), "{evidence}");
                let diagnostic: String = b"local changes or an obstruction at mapped"
                    .iter()
                    .map(|b| format!("{b:02x}"))
                    .collect();
                assert!(
                    evidence
                        .lines()
                        .any(|line| line.starts_with("RESULT 128 ") && line.contains(&diagnostic)),
                    "{evidence}"
                );
                assert_eq!(
                    fs::read(root.join("mapped"))?,
                    body.iter().map(|b| b ^ 1).collect::<Vec<_>>()
                );
                assert_eq!(fs::read(root.join(".git/index"))?, index);
                assert_eq!(head, rev(root, "HEAD")?);
                for name in [
                    "SQUASH_MSG",
                    "MERGE_MSG",
                    "ORIG_HEAD",
                    "rgit-integration",
                    "index.lock",
                ] {
                    assert!(!root.join(".git").join(name).exists(), "{name}");
                }
                eprintln!("PASS native APFS squash {hash}/{backend} {phase}");
            }
        }
    }
    Ok(())
}

#[test]
#[cfg(not(target_os = "macos"))]
fn native_apfs_squash_detects_live_and_final_unmapped_changes() {
    eprintln!("SKIP squash live/final-unmap requires native APFS");
}

fn same(expected: &Path, actual: &Path, args: &[&str], input: Option<&[u8]>) -> Result {
    let execute = |mut command: Command| -> Result<Output> {
        command.args(args);
        support::run_rgit_or_spawn(&mut command, input.unwrap_or(&[]))
    };
    let oracle = execute(git_command(expected))?;
    let result = execute(rgit(actual))?;
    assert_eq!(
        oracle.status.code(),
        result.status.code(),
        "{args:?}: {}",
        String::from_utf8_lossy(&result.stderr)
    );
    assert_eq!(
        String::from_utf8_lossy(&oracle.stdout),
        String::from_utf8_lossy(&result.stdout),
        "{args:?}"
    );
    Ok(())
}

fn diff_fixture(root: &Path) -> Result {
    commit_at(
        root,
        "docs/guide.txt",
        b"the quick brown fox\njumps over\nthe lazy dog\nkeep\nline five here\n",
        "guide",
        1,
    )?;
    commit_at(
        root,
        "src/a/one.rs",
        &(1..=20)
            .map(|n| format!("{n}\n"))
            .collect::<String>()
            .into_bytes(),
        "one",
        2,
    )?;
    commit_at(
        root,
        "src/a/two.rs",
        &(1..=20)
            .map(|n| format!("{n}\n"))
            .collect::<String>()
            .into_bytes(),
        "two",
        3,
    )?;
    commit_at(root, "src/b/three.rs", b"alpha beta\ngamma\n", "three", 4)?;
    commit_at(root, "crlf.txt", b"one\r\ntwo\r\nthree\r\n", "crlf", 5)?;
    commit_at(root, "space.txt", b"a b c\nkeep\n\nend\n", "space", 6)?;
    commit_at(root, "gone.txt", b"bye\n", "gone", 7)?;
    // Staged changes.
    write(
        root,
        "src/a/one.rs",
        &(1..=10)
            .map(|n| format!("{n}\n"))
            .collect::<String>()
            .into_bytes(),
    )?;
    write(
        root,
        "src/a/two.rs",
        &(5..=30)
            .map(|n| format!("{n}\n"))
            .collect::<String>()
            .into_bytes(),
    )?;
    write(root, "src/b/three.rs", b"alpha delta beta\ngamma\n")?;
    write(root, "new/file.txt", b"fresh words here\n")?;
    fs::remove_file(root.join("gone.txt"))?;
    git(root, &["add", "-A"])?;
    // Unstaged changes.
    write(
        root,
        "docs/guide.txt",
        b"the quick red fox\njumps  over\nthe lazy cat dog\nkeep\nnew line\nline five\n",
    )?;
    write(root, "crlf.txt", b"one\ntwo\r\nTHREE\r\n")?;
    write(root, "space.txt", b"a  b c \nkeep\n\n\nend\n")?;
    Ok(())
}

#[test]
fn extended_diff_presentation_matches_c_git() -> Result {
    let cases: &[&[&str]] = &[
        &["diff", "--word-diff"],
        &["diff", "--word-diff=plain", "--", "docs"],
        &["diff", "--word-diff=porcelain"],
        &["diff", "--word-diff=none"],
        &["diff", "--cached", "--word-diff"],
        &["diff", "--word-diff", "-U1", "HEAD"],
        &["diff", "--cached", "--shortstat"],
        &["diff", "--shortstat", "HEAD"],
        &["diff", "--cached", "--summary"],
        &["diff", "--cached", "--summary", "-p"],
        &["diff", "--cached", "--stat", "--summary", "-p"],
        &[
            "diff",
            "--cached",
            "--numstat",
            "--stat",
            "--shortstat",
            "--dirstat",
            "--summary",
        ],
        &["diff", "--cached", "--dirstat"],
        &["diff", "--cached", "--dirstat=lines"],
        &["diff", "--cached", "--dirstat=files,0"],
        &["diff", "--cached", "--dirstat=cumulative"],
        &["diff", "--cached", "--dirstat=lines,cumulative,1.5"],
        &["diff", "--cached", "--dirstat=10"],
        &["diff", "--dirstat=lines", "HEAD"],
        &["diff", "--dirstat=files,cumulative", "HEAD"],
        &["diff", "-b"],
        &["diff", "--ignore-space-change", "--stat"],
        &["diff", "-w"],
        &["diff", "--ignore-all-space", "--word-diff"],
        &["diff", "--ignore-space-at-eol"],
        &["diff", "--ignore-space-at-eol", "--numstat"],
        &["diff", "--ignore-blank-lines"],
        &["diff", "--ignore-blank-lines", "-w", "--exit-code"],
        &["diff", "--stat", "HEAD~3", "HEAD"],
        &["diff", "--word-diff", "HEAD~3", "HEAD"],
    ];
    for hash in HASHES {
        for backend in BACKENDS {
            let Some((expected, actual)) = pair(hash, backend, diff_fixture)? else {
                continue;
            };
            for args in cases {
                same(expected.path(), actual.path(), args, None)?;
            }
            // The read-only presentation never touches the index.
            let index = fs::read(actual.path().join(".git/index"))?;
            same(
                expected.path(),
                actual.path(),
                &["diff", "--word-diff", "--dirstat=lines"],
                None,
            )?;
            assert_eq!(fs::read(actual.path().join(".git/index"))?, index);
            same(
                expected.path(),
                actual.path(),
                &["diff", "--word-diff=color"],
                None,
            )?;
        }
    }
    Ok(())
}

/// Model check of word-level alignment against C Git on generated edits.
#[test]
fn word_diff_model_matches_c_git_on_generated_edits() -> Result {
    let Some(repo) = repository("sha1", "files")? else {
        return Ok(());
    };
    let root = repo.path();
    let vocabulary = ["alpha", "beta", "gamma", "delta", "eps", "zeta", "eta"];
    let mut seed = 0x483u64;
    let mut next = |bound: u64| {
        seed = seed.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1);
        (seed >> 33) % bound
    };
    for round in 0..40 {
        let mut old = Vec::new();
        for line in 0..1 + next(4) {
            let words: Vec<String> = (0..1 + next(5))
                .map(|w| format!("{}{line}{w}", vocabulary[next(7) as usize]))
                .collect();
            old.push(words);
        }
        let mut new = old.clone();
        for words in &mut new {
            match next(4) {
                0 => {
                    let at = next(words.len() as u64) as usize;
                    words[at] = format!("changed{round}");
                }
                1 => words.push(format!("added{round}")),
                2 if words.len() > 1 => {
                    words.remove(next(words.len() as u64) as usize);
                }
                _ => {}
            }
        }
        let render = |lines: &[Vec<String>], gap: &str| -> Vec<u8> {
            lines
                .iter()
                .map(|words| words.join(gap) + "\n")
                .collect::<String>()
                .into_bytes()
        };
        commit(
            root,
            "words.txt",
            &render(&old, " "),
            &format!("round {round}"),
        )?;
        write(
            root,
            "words.txt",
            &render(&new, if next(2) == 0 { " " } else { "  " }),
        )?;
        for mode in ["--word-diff=plain", "--word-diff=porcelain"] {
            same(root, root, &["diff", mode], None)?;
        }
    }
    Ok(())
}

fn maintainer_fixture(root: &Path) -> Result {
    commit_at(root, "f", b"one\n", "one", 1)?;
    commit_at(root, "f", b"one\ntwo\n", "two", 2)?;
    git(root, &["checkout", "-q", "-b", "topic"])?;
    commit_at(root, "t", b"t1\n", "t1", 3)?;
    commit_at(root, "sub/t", b"t2\n", "t2", 4)?;
    git(root, &["checkout", "-q", "main"])?;
    commit_at(root, "f", b"one\ntwo\nthree\n", "three", 5)?;
    git(root, &["checkout", "-q", "-b", "other", "main~1"])?;
    commit_at(root, "o", b"o1\n", "o1", 6)?;
    let date = "2026-01-01T00:01:00Z";
    let merged = git_command(root)
        .env("GIT_AUTHOR_DATE", date)
        .env("GIT_COMMITTER_DATE", date)
        .args(["merge", "-q", "--no-ff", "-m", "merge topic", "topic"])
        .output()?;
    assert!(merged.status.success(), "{merged:?}");
    let date = "2026-01-01T00:02:00Z";
    let other = git_command(root)
        .env("GIT_AUTHOR_DATE", date)
        .env("GIT_COMMITTER_DATE", date)
        .env("GIT_AUTHOR_NAME", "Alice")
        .env("GIT_COMMITTER_NAME", "Bob")
        .args(["commit", "-q", "--allow-empty", "-m", "by alice via bob"])
        .output()?;
    assert!(other.status.success(), "{other:?}");
    git(root, &["checkout", "-q", "main"])?;
    git(root, &["update-ref", "refs/remotes/origin/main", "main~1"])?;
    git(root, &["tag", "-a", "v1", "-m", "release notes", "topic"])?;
    Ok(())
}

#[test]
fn maintainer_commands_match_c_git() -> Result {
    for hash in HASHES {
        for backend in BACKENDS {
            let Some((expected, actual)) = pair(hash, backend, maintainer_fixture)? else {
                continue;
            };
            let (e, a) = (expected.path(), actual.path());
            for args in [
                &["whatchanged", "--i-still-use-this"][..],
                &["whatchanged", "--i-still-use-this", "--oneline", "other"],
                &["whatchanged", "--i-still-use-this", "-n", "2", "other"],
                &[
                    "whatchanged",
                    "--i-still-use-this",
                    "--format=%s",
                    "other",
                    "--",
                    "sub",
                ],
                &["show-branch"],
                &["show-branch", "--list"],
                &["show-branch", "--all"],
                &["show-branch", "-r"],
                &["show-branch", "--more=3", "main", "topic"],
                &["show-branch", "--sha1-name", "main", "topic", "other"],
                &["show-branch", "--no-name", "main", "topic"],
                &["show-branch", "--current", "topic"],
                &["show-branch", "--more=-1", "main", "other"],
                &["show-branch", "--sparse"],
                &["show-branch", "other", "topic"],
                &["show-branch", "--more=10", "other", "main"],
                &["show-branch", "main"],
            ] {
                same(e, a, args, None)?;
            }
            let id = |spec: &str| -> Result<String> {
                Ok(String::from_utf8(rev(e, spec)?)?.trim().to_owned())
            };
            let record = |spec: &str, flag: &str, description: &str| -> Result<String> {
                Ok(format!("{}\t{flag}\t{description}\n", id(spec)?))
            };
            let inputs = [
                record("topic", "", "branch 'topic' of ../up")?,
                record("other", "", "branch 'other' of ../up")?
                    + &record("topic", "", "branch 'topic' of ../up")?,
                record("v1", "", "tag 'v1' of ../up")?
                    + &record("other", "", "remote-tracking branch 'origin/other' of .")?,
                record("topic~1", "", "'refs/pull/1' of ../up")?
                    + &record("other", "not-for-merge", "branch 'other' of ../up")?,
                record("main~1", "", "branch 'old' of .")?,
                record("other", "", "branch 'other'")?,
            ];
            for input in &inputs {
                for args in [
                    &["fmt-merge-msg"][..],
                    &["fmt-merge-msg", "--log"],
                    &["fmt-merge-msg", "--log=1"],
                    &["fmt-merge-msg", "-m", "custom title", "--log"],
                    &["fmt-merge-msg", "--into-name", "release"],
                    &["-c", "merge.log=2", "fmt-merge-msg"],
                    &["-c", "merge.log=true", "fmt-merge-msg", "--no-log"],
                ] {
                    same(e, a, args, Some(input.as_bytes()))?;
                }
            }
            git(e, &["checkout", "-q", "other"])?;
            git(a, &["checkout", "-q", "other"])?;
            same(
                e,
                a,
                &["fmt-merge-msg", "--log"],
                Some(inputs[0].as_bytes()),
            )?;
            git(e, &["checkout", "-q", "main"])?;
            git(a, &["checkout", "-q", "main"])?;
            // request-pull reads the published refs of an independent remote.
            let remote = tempfile::tempdir()?;
            let published = remote.path().join("published.git");
            let published_text = published.to_string_lossy().into_owned();
            git(e, &["clone", "-q", "--bare", ".", &published_text])?;
            for args in [
                &["request-pull", "main", &published_text, "topic"][..],
                &["request-pull", "-p", "main~1", &published_text, "main"],
                &["request-pull", "main", &published_text, "topic:topic"],
                &["request-pull", "main", &published_text],
            ] {
                same(e, a, args, None)?;
            }
            // An unpublished end commit warns and exits 1 but still reports.
            for root in [e, a] {
                commit_at(root, "f", b"unpublished\n", "local only", 30)?;
            }
            same(
                e,
                a,
                &["request-pull", "main~1", &published_text, "main"],
                None,
            )?;
        }
    }
    Ok(())
}
