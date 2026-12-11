//! Black-box oracles for both hash formats and ref backends.
#[allow(unused_imports)]
use crate::support;

use std::{fs, path::Path, process::Command};

use support::{Result, git_command};

fn command(root: &Path, args: &[&str]) -> Command {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_rgit"));
    cmd.arg("-C")
        .arg(root)
        .args(args)
        .env("GIT_AUTHOR_NAME", "Test")
        .env("GIT_AUTHOR_EMAIL", "test@example.invalid")
        .env("GIT_AUTHOR_DATE", "2026-01-01T00:00:00Z")
        .env("GIT_COMMITTER_NAME", "Test")
        .env("GIT_COMMITTER_EMAIL", "test@example.invalid")
        .env("GIT_COMMITTER_DATE", "2026-01-02T00:00:00Z");
    cmd
}

fn rgit(root: &Path, args: &[&str]) -> Result<Vec<u8>> {
    let output = command(root, args).output()?;
    assert!(
        output.status.success(),
        "{args:?}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    Ok(output.stdout)
}

fn git(root: &Path, args: &[&str]) -> Result<Vec<u8>> {
    Ok(support::git(root, args)?.stdout)
}

fn compare(root: &Path, args: &[&str]) -> Result {
    let expected = git(root, args)?;
    let actual = rgit(root, args)?;
    assert_eq!(
        String::from_utf8_lossy(&actual),
        String::from_utf8_lossy(&expected),
        "{args:?}"
    );
    assert_eq!(actual, expected, "{args:?}");
    Ok(())
}

fn setup(root: &Path, hash: &str, backend: &str) -> Result<bool> {
    let probe = tempfile::tempdir()?;
    if backend == "reftable"
        && !git_command(probe.path())
            .args(["init", "-q", "--ref-format=reftable"])
            .output()?
            .status
            .success()
    {
        eprintln!("SKIP {hash}/{backend}: C Git cannot open reftable");
        return Ok(false);
    }
    rgit(
        root,
        &[
            "init",
            "-q",
            "-b",
            "main",
            "--object-format",
            hash,
            "--ref-format",
            backend,
        ],
    )?;
    git(root, &["config", "maintenance.auto", "false"])?;
    git(root, &["config", "gc.auto", "0"])?;
    assert_eq!(
        git(root, &["rev-parse", "--show-object-format"])?,
        format!("{hash}\n").as_bytes()
    );
    if backend == "reftable" {
        assert_eq!(
            fs::read(root.join(".git/HEAD"))?,
            b"ref: refs/heads/.invalid\n"
        );
        assert_eq!(
            git(root, &["config", "extensions.refStorage"])?,
            b"reftable\n"
        );
    }
    compare(root, &["status", "--porcelain=v2", "--branch", "-z"])?;
    git(root, &["fsck", "--strict"])?;
    Ok(true)
}

fn write(root: &Path, name: &str, data: &[u8]) -> Result {
    fs::write(root.join(name), data)?;
    Ok(())
}

#[test]
fn local_writes_interoperate_on_all_four_layouts() -> Result {
    for hash in ["sha1", "sha256"] {
        for backend in ["files", "reftable"] {
            let fixture = tempfile::tempdir()?;
            let root = fixture.path();
            if !setup(root, hash, backend)? {
                continue;
            }
            write(root, "base", b"base\n")?;
            rgit(root, &["add", "base"])?;
            rgit(root, &["commit", "-qm", "base"])?;
            let first = git(root, &["rev-parse", "HEAD"])?;
            write(root, "base", b"updated\n")?;
            rgit(root, &["restore", "base"])?;
            assert_eq!(fs::read(root.join("base"))?, b"base\n");
            rgit(root, &["mv", "base", "renamed"])?;
            rgit(root, &["commit", "--amend", "-qm", "new name"])?;
            assert_eq!(fs::read(root.join("renamed"))?, b"base\n");
            compare(root, &["status", "--porcelain=v2", "--branch"])?;
            let tip = git(root, &["rev-parse", "HEAD"])?;
            write(root, "extra", b"extra\n")?;
            rgit(root, &["add", "extra"])?;
            rgit(root, &["commit", "-qm", "extra"])?;
            let middle = git(root, &["rev-parse", "HEAD"])?;
            rgit(root, &["rm", "extra"])?;
            rgit(root, &["commit", "-qm", "remove extra"])?;
            assert!(!root.join("extra").exists());
            let full =
                |bytes: Vec<u8>| -> String { String::from_utf8_lossy(&bytes).trim().to_owned() };
            let (first, tip, middle) = (full(first), full(tip), full(middle));
            assert_ne!(first, tip);
            rgit(root, &["bisect", "start", "HEAD", &tip])?;
            assert_eq!(
                git(root, &["rev-parse", "HEAD"])?,
                format!("{middle}\n").as_bytes()
            );
            rgit(root, &["bisect", "good"])?;
            rgit(root, &["bisect", "reset"])?;
            assert_eq!(git(root, &["symbolic-ref", "HEAD"])?, b"refs/heads/main\n");

            for message in ["first", "second", "third"] {
                write(root, "renamed", message.as_bytes())?;
                rgit(root, &["stash", "push", "-m", message])?;
                assert_eq!(fs::read(root.join("renamed"))?, b"base\n");
            }
            compare(root, &["stash", "list"])?;
            rgit(root, &["stash", "show", "-p", "stash@{1}"])?;
            rgit(root, &["stash", "drop", "stash@{1}"])?;
            compare(root, &["stash", "list"])?;
            rgit(root, &["stash", "apply", "stash@{1}"])?;
            assert_eq!(fs::read(root.join("renamed"))?, b"first");
            rgit(root, &["restore", "renamed"])?;
            rgit(root, &["stash", "pop"])?;
            assert_eq!(fs::read(root.join("renamed"))?, b"third");
            rgit(root, &["restore", "renamed"])?;
            rgit(root, &["stash", "clear"])?;
            compare(root, &["stash", "list"])?;

            rgit(
                root,
                &["remote", "add", "origin", "https://example.invalid/rgit"],
            )?;
            git(
                root,
                &[
                    "update-ref",
                    "--create-reflog",
                    "-m",
                    "tracking",
                    "refs/remotes/origin/main",
                    "HEAD",
                ],
            )?;
            git(
                root,
                &[
                    "symbolic-ref",
                    "refs/remotes/origin/HEAD",
                    "refs/remotes/origin/main",
                ],
            )?;
            let old_log = git(
                root,
                &[
                    "reflog",
                    "show",
                    "--format=%H %gs",
                    "refs/remotes/origin/main",
                ],
            )?;
            rgit(root, &["remote", "rename", "origin", "mirror"])?;
            assert_eq!(
                git(root, &["symbolic-ref", "refs/remotes/mirror/HEAD"])?,
                b"refs/remotes/mirror/main\n"
            );
            assert_eq!(
                git(
                    root,
                    &[
                        "reflog",
                        "show",
                        "--format=%H %gs",
                        "refs/remotes/mirror/main"
                    ]
                )?,
                old_log
            );
            rgit(root, &["remote", "remove", "mirror"])?;
            let worktrees = tempfile::tempdir()?;
            let checkout = worktrees.path().join("secondary");
            let dest = checkout.to_str().ok_or("fixture path is not UTF-8")?;
            rgit(root, &["worktree", "add", "-b", "secondary", dest])?;
            compare(root, &["worktree", "list", "--porcelain"])?;
            assert!(git(&checkout, &["status", "--porcelain=v2"])?.is_empty());
            rgit(root, &["worktree", "remove", dest])?;
            assert!(!checkout.exists());

            compare(root, &["show-ref"])?;
            assert!(
                git(root, &["reflog", "show", "HEAD"])?
                    .windows(b"commit (amend)".len())
                    .any(|window| window == b"commit (amend)")
            );
            git(root, &["fsck", "--strict"])?;
        }
    }
    Ok(())
}

#[test]
fn porcelain_and_diff_rename_output_match_git() -> Result {
    for hash in ["sha1", "sha256"] {
        let fixture = tempfile::tempdir()?;
        let root = fixture.path();
        setup(root, hash, "files")?;
        write(
            root,
            "old space",
            b"first line\nsecond same line\nthird line\n",
        )?;
        write(root, "other", b"old\n")?;
        write(root, ".gitignore", b"ignored\nignored-dir/\nempty/\n")?;
        git(root, &["add", "."])?;
        git(root, &["commit", "-qm", "base"])?;
        git(
            root,
            &["remote", "add", "origin", "https://example.invalid/rgit"],
        )?;
        git(root, &["config", "branch.main.remote", "origin"])?;
        git(root, &["config", "branch.main.merge", "refs/heads/main"])?;
        git(root, &["update-ref", "refs/remotes/origin/main", "HEAD"])?;
        git(root, &["commit", "--allow-empty", "-qm", "ahead"])?;
        git(root, &["mv", "old space", "new space"])?;
        write(root, "other", b"unstaged\n")?;
        write(root, "untracked", b"?\n")?;
        write(root, "ignored", b"!\n")?;
        for args in [
            &["status", "--porcelain=v2", "--branch", "--ignored"][..],
            &["status", "--porcelain=v2", "--branch", "--ignored", "-z"],
            &["status", "--porcelain=v1"],
            &["status", "--porcelain=v1", "-z"],
            &["status", "--porcelain=v2", "--no-renames"],
            &["diff", "--cached", "-M", "--name-status"],
            &["diff", "--cached", "-M90%", "--name-status", "-z"],
            &["diff", "--cached", "-M", "--name-only"],
            &["diff", "--cached", "-M"],
        ] {
            compare(root, args)?;
        }
        write(
            root,
            "new space",
            b"first line\nsecond same line\nthird EDIT\n",
        )?;
        git(root, &["add", "new space"])?;
        compare(
            root,
            &["diff", "--cached", "--find-renames=50%", "--name-status"],
        )?;
        compare(root, &["diff", "--cached", "-M100%", "--name-status"])?;
        compare(root, &["status", "--porcelain=v2", "--branch"])?;
        compare(root, &["diff", "--cached", "-M", "--stat"])?;

        git(root, &["reset", "--hard", "-q", "HEAD"])?;
        git(root, &["branch", "other"])?;
        write(root, "other", b"ours\n")?;
        git(root, &["add", "other"])?;
        git(root, &["commit", "-qm", "ours"])?;
        git(root, &["switch", "-q", "other"])?;
        write(root, "other", b"theirs\n")?;
        git(root, &["add", "other"])?;
        git(root, &["commit", "-qm", "theirs"])?;
        assert!(
            !git_command(root)
                .args(["merge", "main"])
                .output()?
                .status
                .success()
        );
        compare(root, &["status", "--porcelain=v2", "--branch"])?;
        compare(root, &["status", "--porcelain=v2", "-z"])?;
        git(root, &["merge", "--abort"])?;
        git(root, &["switch", "--detach", "-q", "HEAD"])?;
        compare(root, &["status", "--porcelain=v2", "--branch"])?;
    }
    Ok(())
}

fn ref_snapshot(root: &Path) -> Result<Vec<Vec<u8>>> {
    [
        &["show-ref"][..],
        &["symbolic-ref", "HEAD"],
        &["symbolic-ref", "refs/remotes/origin/HEAD"],
        &["reflog", "show", "--format=%H %gN %gE %gs", "HEAD"],
        &[
            "reflog",
            "show",
            "--format=%H %gN %gE %gs",
            "refs/heads/main",
        ],
        &["reflog", "show", "--format=%H %gN %gE %gs", "refs/stash"],
    ]
    .iter()
    .map(|args| git(root, args))
    .collect()
}

fn migration_fixture(root: &Path, hash: &str) -> Result<bool> {
    if !setup(root, hash, "files")? {
        return Ok(false);
    }
    let probe = tempfile::tempdir()?;
    if !git_command(probe.path())
        .args(["init", "-q", "--ref-format=reftable"])
        .output()?
        .status
        .success()
    {
        eprintln!("SKIP {hash}: C Git cannot open reftable");
        return Ok(false);
    }
    write(root, "f", b"initial\n")?;
    git(root, &["add", "f"])?;
    git(root, &["commit", "-qm", "first"])?;
    git(root, &["commit", "--allow-empty", "-qm", "later"])?;
    git(root, &["tag", "-am", "annotated", "v1"])?;
    git(root, &["pack-refs", "--all"])?;
    git(root, &["update-ref", "refs/remotes/origin/main", "HEAD"])?;
    git(
        root,
        &[
            "symbolic-ref",
            "refs/remotes/origin/HEAD",
            "refs/remotes/origin/main",
        ],
    )?;
    write(root, "f", b"stash it\n")?;
    git(root, &["stash", "push", "-qm", "fixture"])?;
    Ok(true)
}

// upstream=t1460
#[test]
fn migration_preserves_refs_reflogs_and_symrefs() -> Result {
    for hash in ["sha1", "sha256"] {
        let fixture = tempfile::tempdir()?;
        let root = fixture.path();
        if !migration_fixture(root, hash)? {
            continue;
        }
        let previous = ref_snapshot(root)?;
        for backend in ["reftable", "files", "reftable"] {
            let arg = format!("--ref-format={backend}");
            let config = fs::read(root.join(".git/config"))?;
            rgit(root, &["refs", "migrate", &arg, "--dry-run"])?;
            assert_eq!(fs::read(root.join(".git/config"))?, config);
            write(root, ".git/index.lock", b"held by another writer")?;
            let refused = command(root, &["refs", "migrate", &arg]).output()?;
            assert_eq!(refused.status.code(), Some(128));
            assert_eq!(
                fs::read(root.join(".git/index.lock"))?,
                b"held by another writer"
            );
            assert_eq!(fs::read(root.join(".git/config"))?, config);
            fs::remove_file(root.join(".git/index.lock"))?;
            write(root, ".git/MERGE_HEAD", b"in progress")?;
            assert_eq!(
                command(root, &["refs", "migrate", &arg])
                    .output()?
                    .status
                    .code(),
                Some(128)
            );
            fs::remove_file(root.join(".git/MERGE_HEAD"))?;
            rgit(root, &["refs", "migrate", &arg])?;
            assert_eq!(ref_snapshot(root)?, previous, "{hash}/{backend}");
            compare(root, &["status", "--porcelain=v2", "--branch", "-z"])?;
            git(root, &["fsck", "--strict"])?;
        }
    }
    Ok(())
}

#[test]
fn migration_crash_observes_complete_snapshot_whichever_backend_is_selected() -> Result {
    for hash in ["sha1", "sha256"] {
        for backend in ["reftable", "files"] {
            for cut in [
                "refs-migrate.prepared",
                "refs-migrate.before-config",
                "refs-migrate.after-config",
            ] {
                let fixture = tempfile::tempdir()?;
                let root = fixture.path();
                if !migration_fixture(root, hash)? {
                    continue;
                }
                if backend == "files" {
                    rgit(root, &["refs", "migrate", "--ref-format=reftable"])?;
                }
                let previous = ref_snapshot(root)?;
                let old_config = fs::read(root.join(".git/config"))?;
                let result = command(
                    root,
                    &["refs", "migrate", &format!("--ref-format={backend}")],
                )
                .env("RGIT_FAILPOINT", cut)
                .output()?;
                assert!(!result.status.success(), "{hash}/{backend}/{cut}");
                assert_eq!(ref_snapshot(root)?, previous, "{hash}/{backend}/{cut}");
                assert_eq!(
                    old_config == fs::read(root.join(".git/config"))?,
                    !cut.ends_with("after-config")
                );
                git(root, &["fsck", "--strict"])?;
            }
        }
    }
    Ok(())
}

#[test]
fn interrupted_reftable_writes_keep_git_visible_recovery_state() -> Result {
    for hash in ["sha1", "sha256"] {
        let fixture = tempfile::tempdir()?;
        let root = fixture.path();
        if !setup(root, hash, "reftable")? {
            continue;
        }
        write(root, "f", b"first\n")?;
        rgit(root, &["add", "f"])?;
        rgit(root, &["commit", "-qm", "first"])?;
        let first = String::from_utf8(git(root, &["rev-parse", "HEAD"])?)?;
        let first = first.trim();

        let fail = |cut: &str, args: &[&str]| -> Result {
            let output = command(root, args)
                .env("RGIT_FAILPOINT", format!("{cut}:error"))
                .output()?;
            assert_eq!(output.status.code(), Some(128), "{cut}: {output:?}");
            assert!(String::from_utf8_lossy(&output.stderr).contains(cut));
            Ok(())
        };
        write(root, "f", b"second\n")?;
        rgit(root, &["add", "f"])?;
        let log = git(root, &["reflog", "show", "--format=%H %gs", "HEAD"])?;
        fail("commit.ref-locked", &["commit", "-qm", "second"])?;
        assert_eq!(
            git(root, &["reflog", "show", "--format=%H %gs", "HEAD"])?,
            log
        );
        rgit(root, &["commit", "-qm", "second"])?;
        let second = git(root, &["rev-parse", "HEAD"])?;
        write(root, "f", b"third\n")?;
        rgit(root, &["add", "f"])?;
        rgit(root, &["commit", "-qm", "third"])?;
        let third = git(root, &["rev-parse", "HEAD"])?;

        fail("bisect.after-index", &["bisect", "start", "HEAD", first])?;
        assert_eq!(git(root, &["rev-parse", "HEAD"])?, third);
        rgit(root, &["bisect", "good", first])?;
        assert_eq!(git(root, &["rev-parse", "HEAD"])?, second);
        rgit(root, &["bisect", "reset"])?;
        assert_eq!(git(root, &["rev-parse", "HEAD"])?, third);

        write(root, "f", b"preserve this\n")?;
        fail("stash.before-save", &["stash", "push", "-m", "save"])?;
        assert!(git(root, &["stash", "list"])?.is_empty());
        fail("stash.after-save", &["stash", "push", "-m", "save"])?;
        compare(root, &["stash", "list"])?;
        assert_eq!(git(root, &["show", "stash:f"])?, b"preserve this\n");
        assert_eq!(fs::read(root.join("f"))?, b"preserve this\n");
        git(root, &["fsck", "--strict"])?;
    }
    Ok(())
}
