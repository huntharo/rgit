//! Black-box daily workflow interoperability with independently initialized C Git fixtures.
#![allow(clippy::unwrap_used, clippy::expect_used)]

#[allow(unused_imports)]
use crate::support;

use std::{
    fs,
    path::Path,
    process::{Command, Output},
};

use support::{Result, git, git_command};

fn command(root: &Path) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_rgit"));
    command
        .current_dir(root)
        .env("GIT_AUTHOR_NAME", "Test")
        .env("GIT_AUTHOR_EMAIL", "test@example.invalid")
        .env("GIT_COMMITTER_NAME", "Test")
        .env("GIT_COMMITTER_EMAIL", "test@example.invalid")
        .env("GIT_AUTHOR_DATE", "2026-01-01T00:00:00Z")
        .env("GIT_COMMITTER_DATE", "2026-01-01T00:00:00Z");
    command
}

fn ok(output: Output) -> Vec<u8> {
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    output.stdout
}

fn run(root: &Path, args: &[&str]) -> Vec<u8> {
    ok(command(root).args(args).output().unwrap())
}

fn compare(root: &Path, args: &[&str]) -> Result {
    let git = git(root, args)?.stdout;
    let rgit = run(root, args);
    assert_eq!(
        String::from_utf8_lossy(&rgit),
        String::from_utf8_lossy(&git),
        "{args:?}"
    );
    assert_eq!(rgit, git, "byte parity for {args:?}");
    Ok(())
}

fn fixture(root: &Path, hash: &str) -> Result {
    git(root, &["init", "-b", "main", "--object-format", hash])?;
    content(root)?;
    Ok(())
}

fn content(root: &Path) -> Result {
    fs::create_dir(root.join("dir"))?;
    fs::write(root.join("dir/b"), b"original b\n")?;
    fs::write(root.join("a"), b"original a\n")?;
    git(root, &["add", "."])?;
    git(root, &["commit", "-m", "root"])?;
    fs::write(root.join("a"), b"new a\n")?;
    git(root, &["add", "a"])?;
    git(root, &["commit", "-m", "second", "-m", "body"])?;
    Ok(())
}

fn pair(hash: &str) -> Result<(tempfile::TempDir, tempfile::TempDir)> {
    let expected = tempfile::tempdir()?;
    let actual = tempfile::tempdir()?;
    fixture(expected.path(), hash)?;
    fixture(actual.path(), hash)?;
    Ok((expected, actual))
}

fn same_state(expected: &Path, actual: &Path) -> Result {
    for args in [
        &["rev-parse", "HEAD"][..],
        &["ls-files", "--stage", "-z"],
        &["status", "--porcelain", "-z", "--no-renames"],
    ] {
        assert_eq!(
            git(actual, args)?.stdout,
            git(expected, args)?.stdout,
            "{args:?}"
        );
    }
    git(actual, &["fsck", "--strict"])?;
    Ok(())
}

#[test]
fn log_and_show_match_independent_history_views() -> Result {
    for hash in ["sha1", "sha256"] {
        let dir = tempfile::tempdir()?;
        let root = dir.path();
        fixture(root, hash)?;
        git(root, &["tag", "-a", "annotated", "-m", "tag body"])?;
        git(root, &["gc"])?;
        let tracked = fs::read(root.join("a"))?;
        let index = fs::read(root.join(".git/index"))?;
        for args in [
            &["log", "-n", "1"][..],
            &["log", "--oneline", "HEAD~1..HEAD"],
            &["log", "--oneline", "--graph"],
            &["log", "--oneline", "--", "dir"],
            &["log", "--oneline", "--stat"],
            &["log", "--format=oneline"],
            &["log", "--format=short"],
            &["log", "--format=medium"],
            &["log", "--format=full"],
            &["log", "--format=raw"],
            &["log", "--format=%H|%h|%s|%an|%ae|%at|%ai|%P|%B"],
            &["show", "--stat"],
            &["show", "--no-patch", "annotated"],
            &["show", "HEAD:"],
            &["show", "HEAD:dir"],
            &["show", "HEAD:a"],
        ] {
            compare(root, args)?;
        }
        let diff = run(root, &["show", "HEAD"]);
        let start = diff
            .windows(11)
            .position(|bytes| bytes == b"diff --git ")
            .unwrap();
        let patch = dir.path().join(".git/check.patch");
        fs::write(&patch, &diff[start..])?;
        git(
            root,
            &["apply", "--check", "--reverse", patch.to_str().unwrap()],
        )?;
        assert_eq!(fs::read(root.join(".git/index"))?, index);
        assert_eq!(fs::read(root.join("a"))?, tracked);
        git(root, &["fsck", "--strict"])?;
    }
    Ok(())
}

#[test]
fn tags_round_trip_with_both_hashes_and_ref_backends() -> Result {
    for hash in ["sha1", "sha256"] {
        for backend in ["files", "reftable"] {
            let actual = tempfile::tempdir()?;
            let root = actual.path();
            let init = git_command(root)
                .args(["init", "-b", "main", "--object-format", hash])
                .args((backend == "reftable").then_some("--ref-format=reftable"))
                .output()?;
            if backend == "reftable"
                && String::from_utf8_lossy(&init.stderr).contains("unknown option")
            {
                eprintln!(
                    "C Git does not support --ref-format=reftable, skipping {hash} reftable tags"
                );
                continue;
            }
            ok(init);
            content(root)?;
            run(root, &["tag", "light", "HEAD~"]);
            assert_eq!(
                git(root, &["rev-parse", "light"])?.stdout,
                git(root, &["rev-parse", "HEAD~"])?.stdout
            );
            run(root, &["tag", "-a", "anno", "-m", "same message"]);
            let object = git(root, &["rev-parse", "anno"])?.stdout;
            git(root, &["tag", "-d", "anno"])?;
            git(root, &["tag", "-a", "anno", "-m", "same message"])?;
            assert_eq!(git(root, &["rev-parse", "anno"])?.stdout, object);
            compare(root, &["tag", "-l", "a*"])?;
            run(root, &["tag", "-f", "anno", "HEAD~"]);
            assert_eq!(
                git(root, &["rev-parse", "anno"])?.stdout,
                git(root, &["rev-parse", "HEAD~"])?.stdout
            );
            git(root, &["pack-refs", "--all"])?;
            run(root, &["tag", "-d", "light"]);
            assert!(
                !git_command(root)
                    .args(["show-ref", "--verify", "--quiet", "refs/tags/light"])
                    .status()?
                    .success()
            );
            git(root, &["fsck", "--strict"])?;
        }
    }
    Ok(())
}

#[test]
fn restore_rm_mv_and_amend_converge_to_the_same_index_and_commits() -> Result {
    for hash in ["sha1", "sha256"] {
        let (expected, actual) = pair(hash)?;
        let (expected, actual) = (expected.path(), actual.path());
        for root in [expected, actual] {
            fs::write(root.join("a"), b"local edit\n")?;
            git(root, &["add", "a"])?;
            fs::write(root.join("a"), b"unstaged edit\n")?;
        }
        for args in [
            &["restore", "--staged", "a"][..],
            &["restore", "--worktree", "a"],
            &["restore", "--source=HEAD~", "-S", "-W", "a"],
            &["mv", "dir", "moved"],
        ] {
            git(expected, args)?;
            run(actual, args);
            same_state(expected, actual)?;
        }
        assert_eq!(fs::read(actual.join("a"))?, b"original a\n");
        assert_eq!(fs::read(actual.join("moved/b"))?, b"original b\n");
        for root in [expected, actual] {
            fs::write(root.join("moved/b"), b"dirty\n")?;
        }
        let refusal = ["rm", "-r", "moved"];
        assert!(
            !git_command(expected)
                .args(refusal)
                .output()?
                .status
                .success()
        );
        assert!(!command(actual).args(refusal).output()?.status.success());
        same_state(expected, actual)?;
        for args in [
            &["rm", "-rf", "moved"][..],
            &["commit", "--amend", "--no-edit"],
            &["commit", "--amend", "--reset-author", "-m", "updated"],
            &["rm", "--cached", "a"],
        ] {
            git(expected, args)?;
            run(actual, args);
            same_state(expected, actual)?;
        }
        assert_eq!(fs::read(actual.join("a"))?, b"original a\n");
        assert_eq!(
            git(actual, &["reflog", "-3", "--format=%gs"])?.stdout,
            git(expected, &["reflog", "-3", "--format=%gs"])?.stdout
        );
    }
    Ok(())
}

#[test]
fn config_and_remote_edits_keep_comments_and_match_effective_state() -> Result {
    for hash in ["sha1", "sha256"] {
        let (expected, actual) = pair(hash)?;
        let (expected, actual) = (expected.path(), actual.path());
        for root in [expected, actual] {
            let config = root.join(".git/config");
            let data = fs::read(&config)?;
            fs::write(&config, [data.as_slice(), b"# keep this comment\n[other \"sub.name\"]\n\tkey = first # keep inline\n\tsecond = \"literal#value\"\n\tmulti = one\n\tmulti = two\n"].concat())?;
        }
        for args in [
            &["config", "--local", "--get", "other.sub.name.key"][..],
            &["config", "--get-all", "other.sub.name.multi"],
            &["config", "--local", "--list"],
        ] {
            compare(actual, args)?;
        }
        for args in [
            &["config", "other.sub.name.key", "changed # here"][..],
            &["config", "--unset", "other.sub.name.second"],
            &["config", "--unset-all", "other.sub.name.multi"],
            &["remote", "add", "origin", "https://example.invalid/one"],
            &["remote", "set-url", "origin", "https://example.invalid/two"],
        ] {
            git(expected, args)?;
            run(actual, args);
        }
        for root in [expected, actual] {
            git(root, &["update-ref", "refs/remotes/origin/main", "HEAD"])?;
            git(
                root,
                &[
                    "symbolic-ref",
                    "refs/remotes/origin/HEAD",
                    "refs/remotes/origin/main",
                ],
            )?;
            git(root, &["branch", "--set-upstream-to=origin/main"])?;
            git(root, &["pack-refs", "--all"])?;
        }
        compare(actual, &["remote", "-v"])?;
        compare(actual, &["remote", "get-url", "origin"])?;
        for args in [
            &["remote", "rename", "origin", "upstream"][..],
            &["remote", "rm", "upstream"],
        ] {
            git(expected, args)?;
            run(actual, args);
            for observe in [&["remote", "-v"][..], &["show-ref"], &["config", "--list"]] {
                let mut actual_out = git(actual, observe)?.stdout;
                let mut expected_out = git(expected, observe)?.stdout;
                if observe[0] == "config" {
                    let sorted = |bytes: &[u8]| {
                        let mut lines: Vec<_> = bytes.split(|&byte| byte == b'\n').collect();
                        lines.sort_unstable();
                        lines.join(&b'\n')
                    };
                    actual_out = sorted(&actual_out);
                    expected_out = sorted(&expected_out);
                }
                assert_eq!(
                    String::from_utf8_lossy(&actual_out),
                    String::from_utf8_lossy(&expected_out),
                    "{args:?} {observe:?}"
                );
            }
        }
        assert!(
            String::from_utf8_lossy(&fs::read(actual.join(".git/config"))?)
                .contains("# keep inline")
        );
        same_state(expected, actual)?;
    }
    Ok(())
}

#[test]
fn stash_round_trips_across_tools_and_conflicting_pop_preserves_the_stack() -> Result {
    for hash in ["sha1", "sha256"] {
        let (expected, actual) = pair(hash)?;
        let (expected, actual) = (expected.path(), actual.path());
        let prepare = |root: &Path| -> Result {
            fs::write(root.join("a"), b"index\n")?;
            fs::write(root.join("new"), b"new\n")?;
            git(root, &["add", "a", "new"])?;
            fs::write(root.join("a"), b"working\n")?;
            fs::create_dir(root.join("extra"))?;
            fs::write(root.join("extra/untracked"), b"untracked\n")?;
            Ok(())
        };
        prepare(expected)?;
        prepare(actual)?;
        git(expected, &["stash", "push", "-u", "-m", "interop"])?;
        run(actual, &["stash", "push", "-u", "-m", "interop"]);
        same_state(expected, actual)?;
        for revision in ["refs/stash", "stash^1", "stash^2", "stash^3"] {
            assert_eq!(
                git(expected, &["rev-parse", revision])?.stdout,
                git(actual, &["rev-parse", revision])?.stdout
            );
        }
        compare(actual, &["stash", "list"])?;
        compare(actual, &["stash", "show"])?;
        git(actual, &["stash", "apply"])?;
        run(expected, &["stash", "apply"]);
        same_state(expected, actual)?;
        for path in ["a", "new", "extra/untracked"] {
            assert_eq!(fs::read(actual.join(path))?, fs::read(expected.join(path))?);
        }
        let old = git(expected, &["stash", "list"])?.stdout;
        fs::write(expected.join("a"), b"conflicting edit\n")?;
        let fail = command(expected).args(["stash", "pop"]).output()?;
        assert!(!fail.status.success());
        assert_eq!(git(expected, &["stash", "list"])?.stdout, old);
        assert_eq!(fs::read(expected.join("a"))?, b"conflicting edit\n");
        git(expected, &["reset", "--hard"])?;
        fs::remove_file(expected.join("extra/untracked"))?;
        run(expected, &["stash", "pop"]);
        assert!(git(expected, &["stash", "list"])?.stdout.is_empty());
        git(expected, &["fsck", "--strict"])?;
        git(actual, &["reset", "--hard"])?;
        fs::remove_file(actual.join("extra/untracked"))?;
        git(actual, &["stash", "pop"])?;
        same_state(actual, expected)?;

        for number in 1..=3 {
            fs::write(actual.join("a"), format!("entry {number}\n"))?;
            run(actual, &["stash", "save", "stack entry"]);
        }
        run(actual, &["stash", "drop", "stash@{1}"]);
        assert_eq!(
            String::from_utf8(git(actual, &["stash", "list"])?.stdout)?
                .lines()
                .count(),
            2
        );
        compare(actual, &["stash", "list"])?;
        run(actual, &["stash", "clear"]);
        assert!(git(actual, &["stash", "list"])?.stdout.is_empty());
        git(actual, &["fsck", "--strict"])?;
    }
    Ok(())
}

#[cfg(debug_assertions)]
#[test]
fn daily_publications_reopen_after_refusals_and_interruptions() -> Result {
    let probe = tempfile::tempdir()?;
    fixture(probe.path(), "sha1")?;
    let output = command(probe.path())
        .args(["config", "core.abbrev", "9"])
        .env("RGIT_FAILPOINT", "config.before-publish:error")
        .output()?;
    if output.status.success() {
        eprintln!("SKIP: build without the rgit-core failpoints feature");
        return Ok(());
    }
    assert!(String::from_utf8_lossy(&output.stderr).contains("injected failure"));
    for hash in ["sha1", "sha256"] {
        for (point, args, guards) in [
            (
                "config.before-publish",
                &["config", "user.name", "New"][..],
                &["config.lock"][..],
            ),
            (
                "config.before-publish",
                &["remote", "add", "origin", "https://example.invalid"][..],
                &["config.lock"][..],
            ),
            (
                "tag.before-publish",
                &["tag", "-a", "-m", "prepared", "new"][..],
                &["packed-refs.lock", "refs/tags/new.lock"][..],
            ),
            (
                "restore.before-worktree",
                &["restore", "-S", "-W", "a"][..],
                &["index.lock"][..],
            ),
            (
                "rm.before-worktree",
                &["rm", "-f", "a"][..],
                &["index.lock"][..],
            ),
            (
                "mv.before-worktree",
                &["mv", "a", "moved"][..],
                &["index.lock"][..],
            ),
            (
                "commit.ref-locked",
                &["commit", "--amend", "-m", "replacement"][..],
                &["HEAD.lock", "refs/heads/main.lock"][..],
            ),
        ] {
            let temp = tempfile::tempdir()?;
            let root = temp.path();
            fixture(root, hash)?;
            let old_head = git(root, &["rev-parse", "HEAD"])?.stdout;
            let old_index = fs::read(root.join(".git/index"))?;
            let old_config = fs::read(root.join(".git/config"))?;
            let old_file = fs::read(root.join("a"))?;
            let output = command(root)
                .args(args)
                .env("RGIT_FAILPOINT", point)
                .output()?;
            assert!(!output.status.success(), "{point}");
            assert_eq!(git(root, &["rev-parse", "HEAD"])?.stdout, old_head);
            assert_eq!(fs::read(root.join(".git/index"))?, old_index);
            assert_eq!(fs::read(root.join(".git/config"))?, old_config);
            assert_eq!(fs::read(root.join("a"))?, old_file);
            assert!(!root.join("moved").exists());
            // A duplicate attempt may report a held lock but may not break it.
            let held = guards
                .iter()
                .map(|path| fs::read(root.join(".git").join(path)))
                .collect::<std::io::Result<Vec<_>>>()?;
            assert!(
                !command(root).args(args).output()?.status.success(),
                "{point}"
            );
            for (path, bytes) in guards.iter().zip(held) {
                let path = root.join(".git").join(path);
                assert_eq!(fs::read(&path)?, bytes);
                // The child exited at a known abort point; retire only its locks.
                fs::remove_file(path)?;
            }
            run(root, args);
            git(root, &["fsck", "--strict"])?;
        }

        let temp = tempfile::tempdir()?;
        let root = temp.path();
        fixture(root, hash)?;
        fs::write(root.join("a"), b"saved\n")?;
        let output = command(root)
            .args(["stash", "push", "-m", "recovery"])
            .env("RGIT_FAILPOINT", "stash.after-save")
            .output()?;
        assert!(!output.status.success());
        let saved = git(root, &["rev-parse", "refs/stash"])?.stdout;
        assert_eq!(git(root, &["show", "stash:a"])?.stdout, b"saved\n");
        assert_eq!(fs::read(root.join("a"))?, b"saved\n");
        git(root, &["fsck", "--strict"])?;
        for lock in [
            "index.lock",
            "HEAD.lock",
            "refs/heads/main.lock",
            "packed-refs.lock",
        ] {
            fs::remove_file(root.join(".git").join(lock))?;
        }
        git(root, &["restore", "a"])?;
        for (failpoint, expected) in [
            ("stash.before-apply", b"new a\n".as_slice()),
            ("stash.after-apply", b"saved\n"),
        ] {
            let out = command(root)
                .args(["stash", "pop"])
                .env("RGIT_FAILPOINT", failpoint)
                .output()?;
            assert!(!out.status.success());
            assert_eq!(git(root, &["rev-parse", "refs/stash"])?.stdout, saved);
            assert_eq!(fs::read(root.join("a"))?, expected);
            fs::remove_file(root.join(".git/index.lock"))?;
            git(root, &["restore", "a"])?;
            git(root, &["fsck", "--strict"])?;
        }
        run(root, &["stash", "pop"]);
        assert!(git(root, &["stash", "list"])?.stdout.is_empty());
        git(root, &["fsck", "--strict"])?;
    }
    Ok(())
}

#[cfg(unix)]
#[test]
fn worktree_edits_refuse_symlink_parents_fifos_and_untracked_obstructions() -> Result {
    use std::os::unix::fs::symlink;

    let temp = tempfile::tempdir()?;
    let outside = tempfile::tempdir()?;
    let root = temp.path();
    fixture(root, "sha1")?;
    let index = fs::read(root.join(".git/index"))?;
    fs::rename(root.join("dir"), root.join("old-dir"))?;
    fs::write(outside.path().join("b"), b"outside sentinel")?;
    symlink(outside.path(), root.join("dir"))?;
    for args in [
        &["restore", "dir/b"][..],
        &["rm", "-f", "dir/b"],
        &["mv", "dir/b", "moved"],
        &["stash", "push"],
    ] {
        let output = command(root).args(args).output()?;
        assert!(!output.status.success(), "{args:?}");
        assert_eq!(fs::read(outside.path().join("b"))?, b"outside sentinel");
        assert_eq!(fs::read(root.join(".git/index"))?, index);
    }
    fs::remove_file(root.join("dir"))?;
    fs::rename(root.join("old-dir"), root.join("dir"))?;
    fs::remove_file(root.join("a"))?;
    assert!(
        Command::new("mkfifo")
            .arg(root.join("a"))
            .status()?
            .success()
    );
    for args in [
        &["restore", "a"][..],
        &["rm", "-f", "a"],
        &["mv", "a", "moved"],
        &["stash", "push"],
    ] {
        assert!(
            !command(root).args(args).output()?.status.success(),
            "{args:?}"
        );
        assert_eq!(fs::read(root.join(".git/index"))?, index);
    }
    fs::remove_file(root.join("a"))?;
    git(root, &["restore", "a"])?;
    git(root, &["rm", "--cached", "a"])?;
    fs::write(root.join("a"), b"untracked sentinel")?;
    assert!(
        !command(root)
            .args(["restore", "--source=HEAD", "a"])
            .output()?
            .status
            .success()
    );
    assert_eq!(fs::read(root.join("a"))?, b"untracked sentinel");
    git(root, &["fsck", "--strict"])?;
    Ok(())
}

#[test]
fn merge_history_and_amend_keep_both_parents() -> Result {
    for hash in ["sha1", "sha256"] {
        let (expected, actual) = pair(hash)?;
        let (expected, actual) = (expected.path(), actual.path());
        for root in [expected, actual] {
            git(root, &["switch", "-c", "side"])?;
            fs::write(root.join("side"), b"side branch\n")?;
            git(root, &["add", "side"])?;
            git(root, &["commit", "-m", "side"])?;
            git(root, &["switch", "main"])?;
            fs::write(root.join("main"), b"main branch\n")?;
            git(root, &["add", "main"])?;
            git(root, &["commit", "-m", "main"])?;
            git(root, &["merge", "--no-ff", "side", "-m", "merged"])?;
        }
        compare(actual, &["log", "--graph", "--oneline"])?;
        compare(actual, &["log", "--graph", "--oneline", "--", "a"])?;
        git(expected, &["commit", "--amend", "-m", "amended merge"])?;
        run(actual, &["commit", "--amend", "-m", "amended merge"]);
        same_state(expected, actual)?;
        compare(actual, &["log", "-n", "1", "--format=%P"])?;
    }
    Ok(())
}

#[cfg(debug_assertions)]
#[test]
fn config_loses_a_stale_snapshot_and_preserves_competing_bytes() -> Result {
    let temp = tempfile::tempdir()?;
    let root = temp.path();
    fixture(root, "sha256")?;
    let ready = root.join(".git/ready");
    let release = root.join(".git/release");
    let mut child = command(root)
        .args(["config", "user.name", "ours"])
        .env("RGIT_FAILPOINT", "config.before-publish:pause")
        .env("RGIT_FAILPOINT_READY", &ready)
        .env("RGIT_FAILPOINT_RELEASE", &release)
        .spawn()?;
    let start = std::time::Instant::now();
    while !ready.is_file() {
        if let Some(status) = child.try_wait()? {
            return Err(format!("config writer exited before the pause with {status}").into());
        }
        if start.elapsed() > std::time::Duration::from_secs(10) {
            child.kill()?;
            child.wait()?;
            return Err("config writer did not reach the pause".into());
        }
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    let other = git_command(root)
        .args(["config", "user.name", "blocked"])
        .output()?;
    assert!(!other.status.success());
    let config = root.join(".git/config");
    let competing = [
        fs::read(&config)?.as_slice(),
        b"\n[user]\n  name = competing\n",
    ]
    .concat();
    fs::write(&config, &competing)?;
    fs::write(release, b"continue")?;
    assert!(!child.wait()?.success());
    assert_eq!(fs::read(&config)?, competing);
    assert!(!root.join(".git/config.lock").exists());
    assert_eq!(
        git(root, &["config", "--get", "user.name"])?.stdout,
        b"competing\n"
    );
    Ok(())
}
