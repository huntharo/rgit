//! Independent C Git oracles for notes and replacement refs.

#[allow(unused_imports)]
use crate::support;

use std::{fs, path::Path, process::Output};
use support::{Result, git, rgit};

fn run(repo: &Path, args: &[&str]) -> Result<Output> {
    let result = rgit(repo, args)?;
    assert!(
        result.status.success(),
        "{args:?}: {}",
        String::from_utf8_lossy(&result.stderr)
    );
    Ok(result)
}

fn history(repo: &Path, hash: &str, refs: &str) -> Result {
    git(
        repo,
        &[
            "init",
            "-b",
            "main",
            "--object-format",
            hash,
            "--ref-format",
            refs,
        ],
    )?;
    git(repo, &["config", "user.name", "Test"])?;
    git(repo, &["config", "user.email", "test@example.invalid"])?;
    for subject in ["one", "two", "three"] {
        fs::write(repo.join("mapped"), subject.repeat(4096))?;
        git(repo, &["add", "mapped"])?;
        git(repo, &["commit", "-m", subject])?;
    }
    Ok(())
}

#[test]
fn notes_exchange_and_replacement_traversal_match_c_git() -> Result {
    for hash in ["sha1", "sha256"] {
        for refs in ["files", "reftable"] {
            let fixture = tempfile::tempdir()?;
            let repo = fixture.path();
            history(repo, hash, refs)?;
            git(repo, &["notes", "add", "-m", "from git"])?;
            assert_eq!(run(repo, &["notes", "show"])?.stdout, b"from git\n");
            fs::write(repo.join("message"), b"from file\n")?;
            run(repo, &["notes", "append", "-F", "message"])?;
            assert_eq!(
                git(repo, &["notes", "show"])?.stdout,
                b"from git\n\nfrom file\n"
            );
            run(repo, &["notes", "copy", "HEAD", "HEAD~"])?;
            assert_eq!(
                git(repo, &["notes", "show", "HEAD~"])?.stdout,
                b"from git\n\nfrom file\n"
            );
            run(
                repo,
                &["notes", "--ref", "audit", "add", "--allow-empty", "HEAD~2"],
            )?;
            assert_eq!(
                git(repo, &["notes", "--ref", "audit", "show", "HEAD~2"])?.stdout,
                b""
            );
            assert_eq!(
                run(repo, &["log", "-n", "1", "--format=%N"])?.stdout,
                git(repo, &["log", "-n", "1", "--format=%N"])?.stdout
            );
            assert_eq!(
                run(repo, &["show", "--oneline", "--no-patch", "--show-notes"])?.stdout,
                git(repo, &["show", "--oneline", "--no-patch", "--show-notes"])?.stdout
            );

            git(
                repo,
                &["update-ref", "refs/notes/other", "refs/notes/commits"],
            )?;
            git(repo, &["notes", "add", "-f", "-m", "ours"])?;
            git(
                repo,
                &["notes", "--ref", "other", "add", "-f", "-m", "theirs"],
            )?;
            run(repo, &["notes", "merge", "-s", "union", "other"])?;
            assert_eq!(git(repo, &["notes", "show"])?.stdout, b"ours\n\ntheirs\n");
            run(repo, &["notes", "remove", "HEAD", "HEAD~"])?;
            assert!(git(repo, &["notes", "list"])?.stdout.is_empty());

            let original = String::from_utf8(git(repo, &["rev-parse", "HEAD"])?.stdout)?;
            let parent = String::from_utf8(git(repo, &["rev-parse", "HEAD~"])?.stdout)?;
            let original = original.trim();
            let parent = parent.trim();
            git(repo, &["replace", original, parent])?;
            for args in [
                &["cat-file", "commit", original][..],
                &["log", "--format=%H %s"],
                &["rev-list", "HEAD"],
                &["replace", "-l", "--format=long"],
            ] {
                assert_eq!(
                    run(repo, args)?.stdout,
                    git(repo, args)?.stdout,
                    "{hash}/{refs} {args:?}"
                );
            }
            assert_eq!(
                run(
                    repo,
                    &["--no-replace-objects", "cat-file", "commit", original]
                )?
                .stdout,
                git(
                    repo,
                    &["--no-replace-objects", "cat-file", "commit", original]
                )?
                .stdout
            );
            assert!(!rgit(repo, &["replace", parent, original])?.status.success());
            run(repo, &["replace", "-d", original])?;
            run(repo, &["replace", "--graft", original])?;
            assert_eq!(git(repo, &["rev-list", "--count", "HEAD"])?.stdout, b"1\n");
            run(repo, &["fsck", "--strict"])?;
            git(repo, &["fsck", "--strict"])?;
        }
    }
    Ok(())
}

#[cfg(target_os = "macos")]
#[test]
fn notes_and_graft_preserve_native_apfs_mapped_worktree_edits() -> Result {
    for hash in ["sha1", "sha256"] {
        for refs in ["files", "reftable"] {
            for phase in ["live", "final-unmap"] {
                let fixture = tempfile::tempdir()?;
                let repo = fixture.path();
                history(repo, hash, refs)?;
                let before = fs::read(repo.join("mapped"))?;
                let index = fs::read(repo.join(".git/index"))?;
                let helper = Path::new(env!("CARGO_MANIFEST_DIR"))
                    .join("tests/lifecycle_support/apfs_write_gate.py");
                let mut cmd = std::process::Command::new("python3");
                cmd.args(["-I"]).arg(helper).arg(repo).arg(phase);
                for args in [
                    &["notes", "add", "-m", "mapped"][..],
                    &["replace", "--graft", "HEAD"],
                ] {
                    cmd.args(["::command::", env!("CARGO_BIN_EXE_rgit"), "-C"])
                        .arg(repo)
                        .args(args);
                }
                let result = cmd.output()?;
                let evidence = String::from_utf8(result.stdout)?;
                if evidence.contains("STATUS SKIP") && std::env::var_os("CI").is_none() {
                    eprintln!("{hash}/{refs}/{phase}: {evidence}");
                    continue;
                }
                assert!(
                    result.status.success(),
                    "{}",
                    String::from_utf8_lossy(&result.stderr)
                );
                assert!(evidence.contains("STATUS PASS"), "{evidence}");
                assert_eq!(evidence.matches("RESULT 0 ").count(), 2, "{evidence}");
                assert_ne!(fs::read(repo.join("mapped"))?, before);
                assert_eq!(fs::read(repo.join(".git/index"))?, index);
                assert_eq!(git(repo, &["notes", "show"])?.stdout, b"mapped\n");
                assert_eq!(git(repo, &["rev-list", "--count", "HEAD"])?.stdout, b"1\n");
                git(repo, &["fsck", "--strict"])?;
            }
        }
    }
    Ok(())
}

#[test]
fn manual_notes_merge_exchanges_conflict_state_with_c_git() -> Result {
    for hash in ["sha1", "sha256"] {
        for refs in ["files", "reftable"] {
            let fixture = tempfile::tempdir()?;
            let repo = fixture.path();
            history(repo, hash, refs)?;
            let target = String::from_utf8(git(repo, &["rev-parse", "HEAD"])?.stdout)?;
            let conflict = repo.join(".git/NOTES_MERGE_WORKTREE").join(target.trim());
            for started_by_git in [false, true] {
                git(repo, &["notes", "add", "-f", "-m", "base"])?;
                git(
                    repo,
                    &["update-ref", "refs/notes/other", "refs/notes/commits"],
                )?;
                git(repo, &["notes", "add", "-f", "-m", "ours"])?;
                git(
                    repo,
                    &["notes", "--ref", "other", "add", "-f", "-m", "theirs"],
                )?;
                let before = git(repo, &["rev-parse", "refs/notes/commits"])?.stdout;
                let output = if started_by_git {
                    support::git_command(repo)
                        .args(["notes", "merge", "other"])
                        .output()?
                } else {
                    rgit(repo, &["notes", "merge", "other"])?
                };
                assert_eq!(output.status.code(), Some(1), "{hash}/{refs} {output:?}");
                assert_eq!(
                    before,
                    git(repo, &["rev-parse", "refs/notes/commits"])?.stdout
                );
                assert_eq!(fs::read(&conflict)?, b"<<<<<<< refs/notes/commits\nours\n=======\ntheirs\n>>>>>>> refs/notes/other\n");
                fs::write(&conflict, b"resolved\n")?;
                if started_by_git {
                    run(repo, &["notes", "merge", "--commit"])?;
                } else {
                    git(repo, &["notes", "merge", "--commit"])?;
                }
                assert_eq!(git(repo, &["notes", "show"])?.stdout, b"resolved\n");
                assert!(!conflict.exists());
            }
            git(repo, &["fsck", "--strict"])?;
        }
    }
    Ok(())
}

#[cfg(debug_assertions)]
#[allow(unused_imports)]
use crate::lifecycle_support;

#[cfg(debug_assertions)]
#[test]
fn notes_and_graft_object_crashes_leave_original_names_and_allow_retry() -> Result {
    for hash in ["sha1", "sha256"] {
        for refs in ["files", "reftable"] {
            let fixture = tempfile::tempdir()?;
            let repo = fixture.path();
            history(repo, hash, refs)?;
            let head = git(repo, &["rev-parse", "HEAD"])?.stdout;
            for (point, args) in [
                (
                    "notes.objects-written",
                    &["notes", "add", "-m", "recovered"][..],
                ),
                (
                    "replace.graft-object-written",
                    &["replace", "--graft", "HEAD"][..],
                ),
            ] {
                let result = std::process::Command::new(env!("CARGO_BIN_EXE_rgit"))
                    .arg("-C")
                    .arg(repo)
                    .args(args)
                    .env("RGIT_FAILPOINT", format!("{point}:abort"))
                    .output()?;
                lifecycle_support::crash::expect_abort(&result, point)?;
                assert_eq!(git(repo, &["rev-parse", "HEAD"])?.stdout, head);
                if point.starts_with("notes") {
                    assert!(git(repo, &["notes", "list"])?.stdout.is_empty());
                } else {
                    assert!(git(repo, &["replace", "-l"])?.stdout.is_empty());
                }
                git(repo, &["fsck", "--strict"])?;
                run(repo, args)?;
                git(repo, &["fsck", "--strict"])?;
            }
        }
    }
    Ok(())
}

#[test]
fn notes_update_preserves_two_level_fanout_created_by_c_git() -> Result {
    use std::{io::Write, process::Stdio};

    for (hash, refs) in [("sha1", "reftable"), ("sha256", "files")] {
        let fixture = tempfile::tempdir()?;
        let repo = fixture.path();
        history(repo, hash, refs)?;
        git(repo, &["notes", "add", "-m", "initial"])?;
        let target = String::from_utf8(git(repo, &["rev-parse", "HEAD"])?.stdout)?;
        let blob = String::from_utf8(git(repo, &["notes", "list", "HEAD"])?.stdout)?;
        let target = target.trim();
        let tree = |child: &str, kind: &str, mode: &str, name: &str| -> Result<String> {
            let mut command = support::git_command(repo)
                .arg("mktree")
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .spawn()?;
            writeln!(
                command.stdin.take().ok_or("mktree stdin")?,
                "{mode} {kind} {child}\t{name}"
            )?;
            let out = command.wait_with_output()?;
            assert!(out.status.success(), "{out:?}");
            Ok(String::from_utf8(out.stdout)?.trim().to_owned())
        };
        let small = tree(blob.trim(), "blob", "100644", &target[4..])?;
        let middle = tree(&small, "tree", "040000", &target[2..4])?;
        let outer = tree(&middle, "tree", "040000", &target[..2])?;
        let commit =
            String::from_utf8(git(repo, &["commit-tree", &outer, "-m", "two fanouts"])?.stdout)?;
        git(repo, &["update-ref", "refs/notes/commits", commit.trim()])?;
        assert_eq!(run(repo, &["notes", "show"])?.stdout, b"initial\n");
        run(repo, &["notes", "append", "-m", "new"])?;
        assert_eq!(git(repo, &["notes", "show"])?.stdout, b"initial\n\nnew\n");
        let path = format!("{}/{}/{}", &target[..2], &target[2..4], &target[4..]);
        assert_eq!(
            git(repo, &["show", &format!("refs/notes/commits:{path}")])?.stdout,
            b"initial\n\nnew\n"
        );
    }
    Ok(())
}

#[cfg(debug_assertions)]
#[test]
fn manual_notes_merge_recovers_before_state_and_after_ref_publication() -> Result {
    for (hash, refs) in [("sha1", "files"), ("sha256", "reftable")] {
        let fixture = tempfile::tempdir()?;
        let repo = fixture.path();
        history(repo, hash, refs)?;
        git(repo, &["notes", "add", "-m", "base"])?;
        git(
            repo,
            &["update-ref", "refs/notes/other", "refs/notes/commits"],
        )?;
        git(repo, &["notes", "add", "-f", "-m", "ours"])?;
        git(
            repo,
            &["notes", "--ref", "other", "add", "-f", "-m", "theirs"],
        )?;
        let crash = |point: &str, args: &[&str]| -> Result {
            let output = std::process::Command::new(env!("CARGO_BIN_EXE_rgit"))
                .arg("-C")
                .arg(repo)
                .args(args)
                .env("RGIT_FAILPOINT", format!("{point}:abort"))
                .output()?;
            lifecycle_support::crash::expect_abort(&output, point)
        };
        let lock = repo.join(".git/rgit-notes-merge.lock");
        let worktree = repo.join(".git/NOTES_MERGE_WORKTREE");
        let result = repo.join(".git/rgit-notes-merge-result");
        let initial = git(repo, &["rev-parse", "refs/notes/commits"])?.stdout;
        crash(
            "notes.merge-worktree-published",
            &["notes", "merge", "other"],
        )?;
        assert_eq!(
            git(repo, &["rev-parse", "refs/notes/commits"])?.stdout,
            initial
        );
        assert!(worktree.is_dir());
        assert!(!lock.exists());
        for path in [
            repo.join(".git/NOTES_MERGE_PARTIAL.lock"),
            repo.join(".git/NOTES_MERGE_REF.lock"),
            repo.join(".git/reftable/tables.list.lock"),
        ] {
            if path.exists() {
                fs::remove_file(path)?;
            }
        }
        run(repo, &["notes", "merge", "--abort"])?;
        assert!(!worktree.exists());
        git(repo, &["fsck", "--strict"])?;

        assert_eq!(
            rgit(repo, &["notes", "merge", "other"])?.status.code(),
            Some(1)
        );
        let target = String::from_utf8(git(repo, &["rev-parse", "HEAD"])?.stdout)?;
        fs::write(worktree.join(target.trim()), b"recovered resolution\n")?;
        crash("notes.merge-ref-published", &["notes", "merge", "--commit"])?;
        let published = git(repo, &["rev-parse", "refs/notes/commits"])?.stdout;
        assert_ne!(published, initial);
        assert_eq!(
            git(repo, &["notes", "show"])?.stdout,
            b"recovered resolution\n"
        );
        assert!(result.is_file());
        assert!(!lock.exists());
        run(repo, &["notes", "merge", "--commit"])?;
        assert_eq!(
            git(repo, &["rev-parse", "refs/notes/commits"])?.stdout,
            published
        );
        assert!(!worktree.exists());
        assert!(!result.exists());
        git(repo, &["fsck", "--strict"])?;
    }
    Ok(())
}
