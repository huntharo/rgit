//! Cross-tool tree, index and patch series interchange.

#[allow(unused_imports)]
use crate::support;

#[cfg(debug_assertions)]
#[allow(unused_imports)]
use crate::lifecycle_support;

use std::fs;
use std::io::Write;
use std::path::Path;
use std::process::{Command, Output, Stdio};

use support::{Result, git, git_command, rgit, same};

const HASHES: [&str; 2] = ["sha1", "sha256"];
const BACKENDS: [&str; 2] = ["files", "reftable"];

fn init(root: &Path, hash: &str, backend: &str, bare: bool) -> Result {
    let mut command = git_command(root);
    command.args(["init", "-b", "main", "--object-format", hash]);
    command.arg(format!("--ref-format={backend}"));
    if bare {
        command.arg("--bare");
    }
    let output = command.output()?;
    assert!(output.status.success(), "{output:?}");
    Ok(())
}

fn commit(root: &Path, subject: &str) -> Result {
    git(root, &["add", "-A"])?;
    git(root, &["commit", "-qm", subject])?;
    Ok(())
}

fn rg(root: &Path, args: &[&str], status: i32) -> Result<Output> {
    let output = rgit(root, args)?;
    assert_eq!(output.status.code(), Some(status), "{args:?}: {output:?}");
    Ok(output)
}

fn rev(root: &Path, name: &str) -> Result<String> {
    Ok(String::from_utf8(git(root, &["rev-parse", name])?.stdout)?
        .trim_end()
        .to_owned())
}

fn index(root: &Path) -> Result<Vec<u8>> {
    Ok(git(root, &["ls-files", "--stage", "-z"])?.stdout)
}

fn pipe(mut command: Command, args: &[&str], input: &[u8]) -> Result<Output> {
    let mut child = command
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    child.stdin.take().ok_or("child stdin")?.write_all(input)?;
    Ok(child.wait_with_output()?)
}

fn binary(root: &Path) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_rgit"));
    command.arg("-C").arg(root).env_remove("RGIT_FAILPOINT");
    command
}

#[test]
fn merge_tree_interoperates_in_bare_and_worktree_repositories() -> Result {
    for hash in HASHES {
        for backend in BACKENDS {
            let fixture = tempfile::tempdir()?;
            let root = fixture.path();
            init(root, hash, backend, false)?;
            git(root, &["config", "core.filemode", "false"])?;
            fs::write(root.join("shared"), b"base\n")?;
            fs::write(root.join("rename-me"), b"start\nalpha\nbeta\nend\n")?;
            fs::write(root.join("mode"), b"regular\n")?;
            commit(root, "base")?;
            git(root, &["checkout", "-qb", "left"])?;
            fs::write(root.join("shared"), b"left\n")?;
            commit(root, "ours")?;
            git(root, &["checkout", "-qb", "right", "main"])?;
            fs::write(root.join("shared"), b"right\n")?;
            commit(root, "theirs")?;
            git(root, &["checkout", "-qb", "renamed", "main"])?;
            fs::rename(root.join("rename-me"), root.join("renamed-file"))?;
            commit(root, "rename")?;
            git(root, &["checkout", "-qb", "modified", "main"])?;
            fs::write(root.join("rename-me"), b"start\nalpha\nbeta\nchange\n")?;
            commit(root, "modify")?;
            git(root, &["checkout", "-qb", "deleted", "main"])?;
            fs::remove_file(root.join("rename-me"))?;
            commit(root, "delete")?;
            git(root, &["checkout", "-qb", "other-rename", "main"])?;
            fs::rename(root.join("rename-me"), root.join("different-file"))?;
            commit(root, "rename again")?;

            git(root, &["checkout", "-qb", "file-side", "main"])?;
            fs::write(root.join("item"), b"file\n")?;
            commit(root, "add file")?;
            git(root, &["checkout", "-qb", "directory-side", "main"])?;
            fs::create_dir(root.join("item"))?;
            fs::write(root.join("item/child"), b"directory\n")?;
            commit(root, "add directory")?;
            git(root, &["checkout", "-qb", "mode-side", "main"])?;
            git(root, &["update-index", "--chmod=+x", "mode"])?;
            git(root, &["commit", "-qm", "executable mode"])?;
            git(root, &["checkout", "-qb", "content-side", "main"])?;
            fs::write(root.join("mode"), b"updated\n")?;
            commit(root, "content edit")?;
            git(root, &["checkout", "-qb", "add-regular", "main"])?;
            fs::write(root.join("mode-clash"), b"identical data\n")?;
            commit(root, "add regular")?;
            git(root, &["checkout", "-qb", "add-executable"])?;
            git(root, &["update-index", "--chmod=+x", "mode-clash"])?;
            git(root, &["commit", "--amend", "-qm", "add executable"])?;
            let orphan = String::from_utf8(
                git(
                    root,
                    &["commit-tree", "main^{tree}", "-m", "unrelated root"],
                )?
                .stdout,
            )?;
            git(root, &["update-ref", "refs/heads/unrelated", orphan.trim()])?;

            let bare = tempfile::tempdir()?;
            init(bare.path(), hash, backend, true)?;
            git(
                bare.path(),
                &[
                    "fetch",
                    "-q",
                    root.to_str().ok_or("fixture path")?,
                    "+refs/heads/*:refs/heads/*",
                ],
            )?;

            let head = rev(root, "HEAD")?;
            fs::write(root.join("untracked"), b"keep me")?;
            let status_before = git(root, &["status", "--porcelain", "-z"])?.stdout;
            let before = fs::read(root.join(".git/index"))?;
            let bare_refs = git(bare.path(), &["show-ref"])?.stdout;
            let refs = git(root, &["show-ref"])?.stdout;
            for (left, right, status) in [
                ("left", "right", 1),
                ("main", "left", 0),
                ("renamed", "modified", 0),
                ("renamed", "deleted", 1),
                ("renamed", "other-rename", 1),
                ("file-side", "directory-side", 1),
                ("mode-side", "content-side", 0),
                ("add-regular", "add-executable", 1),
            ] {
                for options in [
                    vec![],
                    vec!["--name-only", "-z"],
                    vec!["--messages"],
                    vec!["--no-messages"],
                    vec!["--merge-base=main"],
                ] {
                    let mut args = vec!["merge-tree", "--write-tree"];
                    args.extend(options);
                    args.extend([left, right]);
                    let actual = rg(bare.path(), &args, status)?;
                    let tree = actual
                        .stdout
                        .split(|byte| matches!(byte, b'\n' | 0))
                        .next()
                        .ok_or("tree id")?;
                    let tree = std::str::from_utf8(tree)?;
                    // Read the rgit-written object with C Git before asking C Git to merge.
                    let bare_tree = git(bare.path(), &["ls-tree", "-r", tree])?.stdout;
                    let expected = git_command(root).args(&args).output()?;
                    assert_eq!(
                        actual.status.code(),
                        expected.status.code(),
                        "{hash}/{backend} {args:?}"
                    );
                    assert_eq!(actual.stdout, expected.stdout, "{hash}/{backend} {args:?}");
                    assert_eq!(bare_tree, git(root, &["ls-tree", "-r", tree])?.stdout);
                    assert_eq!(rg(root, &args, status)?.stdout, expected.stdout);
                    assert_eq!(
                        rg(bare.path(), &["cat-file", "-p", tree], 0)?.stdout,
                        git(root, &["cat-file", "-p", tree])?.stdout
                    );
                }
            }
            same(root, &["merge-tree", "--write-tree", "main", "unrelated"])?;
            same(
                bare.path(),
                &["merge-tree", "--write-tree", "main", "unrelated"],
            )?;
            assert_eq!(fs::read(root.join(".git/index"))?, before);
            assert_eq!(fs::read(root.join("untracked"))?, b"keep me");
            assert_eq!(rev(root, "HEAD")?, head);
            assert_eq!(git(root, &["show-ref"])?.stdout, refs);
            assert_eq!(git(bare.path(), &["show-ref"])?.stdout, bare_refs);
            assert_eq!(
                git(root, &["status", "--porcelain", "-z"])?.stdout,
                status_before
            );
            assert!(!bare.path().join("index").exists());
            git(bare.path(), &["fsck", "--strict"])?;
        }
    }
    Ok(())
}

#[test]
fn tree_and_index_commands_round_trip_c_git_state() -> Result {
    for hash in HASHES {
        for backend in BACKENDS {
            let fixture = tempfile::tempdir()?;
            let root = fixture.path();
            init(root, hash, backend, false)?;
            git(root, &["config", "core.filemode", "false"])?;
            fs::create_dir(root.join("dir"))?;
            fs::write(root.join("dir/name"), b"original\n")?;
            fs::write(root.join("rename"), b"original name\n")?;
            commit(root, "first")?;
            let first = rev(root, "HEAD")?;
            fs::rename(root.join("rename"), root.join("moved name"))?;
            fs::write(root.join("dir/name"), b"changed\n")?;
            commit(root, "second")?;
            let second = rev(root, "HEAD")?;
            for args in [
                vec!["diff-tree", &first, &second],
                vec![
                    "diff-tree",
                    "-r",
                    "-M100%",
                    "--name-status",
                    "-z",
                    &first,
                    &second,
                ],
                vec!["diff-tree", "--root", "-r", &first],
                vec!["diff-tree", "--no-commit-id", "--name-only", "HEAD"],
                vec!["diff-tree", "-r", &first, &second, "--", "dir"],
                vec!["write-tree"],
                vec!["write-tree", "--prefix=dir/"],
            ] {
                same(root, &args)?;
            }
            let input = format!(
                "{first}\n{second}\n{} {}\n",
                rev(root, "HEAD^1^{tree}")?,
                rev(root, "HEAD^{tree}")?
            );
            let args = ["diff-tree", "--stdin", "-r", "--root"];
            let actual = pipe(binary(root), &args, input.as_bytes())?;
            let expected = pipe(git_command(root), &args, input.as_bytes())?;
            assert!(actual.status.success(), "{actual:?}");
            assert_eq!(actual.stdout, expected.stdout, "{hash}/{backend}");

            rg(root, &["read-tree", "--empty"], 0)?;
            assert!(index(root)?.is_empty());
            rg(root, &["read-tree", "--prefix=copy/", &first], 0)?;
            assert_eq!(
                rg(root, &["write-tree", "--prefix=copy/"], 0)?.stdout,
                git(root, &["rev-parse", "HEAD^1^{tree}"])?.stdout
            );
            rg(root, &["read-tree", &second], 0)?;
            assert_eq!(
                rg(root, &["write-tree"], 0)?.stdout,
                git(root, &["rev-parse", "HEAD^{tree}"])?.stdout
            );
            rg(root, &["read-tree", "-m", "-u", &second, &first], 0)?;
            assert_eq!(fs::read(root.join("dir/name"))?, b"original\n");
            assert_eq!(fs::read(root.join("rename"))?, b"original name\n");
            assert!(!root.join("moved name").exists());
            rg(root, &["read-tree", "--reset", "-u", "HEAD"], 0)?;

            fs::write(root.join("new,name"), b"staged with rgit\n")?;
            rg(
                root,
                &["update-index", "--add", "--chmod=+x", "--", "new,name"],
                0,
            )?;
            let id = String::from_utf8(git(root, &["hash-object", "new,name"])?.stdout)?;
            let id = id.trim_end();
            let line = format!("100755 {id} 0\tnew,name\0");
            assert!(
                index(root)?
                    .windows(line.len())
                    .any(|window| window == line.as_bytes())
            );
            assert_eq!(
                git(root, &["cat-file", "blob", id])?.stdout,
                b"staged with rgit\n"
            );
            let cache = format!("100644,{id},cached,only");
            rg(root, &["update-index", "--add", "--cacheinfo", &cache], 0)?;
            rg(root, &["update-index", "--skip-worktree", "dir/name"], 0)?;
            rg(
                root,
                &["update-index", "--assume-unchanged", "moved name"],
                0,
            )?;
            let flags = git(root, &["ls-files", "-v"])?.stdout;
            assert!(
                flags.starts_with(b"H cached,only\nS dir/name\nh moved name\n"),
                "{flags:?}"
            );
            rg(root, &["update-index", "--no-skip-worktree", "dir/name"], 0)?;
            rg(
                root,
                &["update-index", "--no-assume-unchanged", "moved name"],
                0,
            )?;
            rg(root, &["update-index", "--force-remove", "cached,only"], 0)?;
            // Git's raw worktree diff can report unrefreshed stat entries as
            // modified. Populate its cache before creating the actual edits.
            let staged = index(root)?;
            git(root, &["update-index", "--refresh"])?;
            assert_eq!(index(root)?, staged);
            fs::write(root.join("dir/name"), b"dirty\n")?;
            fs::remove_file(root.join("moved name"))?;
            for args in [
                vec!["diff-files"],
                vec!["diff-files", "--name-only", "-z"],
                vec!["diff-files", "--name-status", "--exit-code", "--", "dir"],
                vec!["diff-files", "--quiet"],
                vec!["diff-index", "HEAD"],
                vec!["diff-index", "--cached", "HEAD"],
                vec!["diff-index", "--name-status", "-z", "--exit-code", "HEAD"],
            ] {
                same(root, &args)?;
            }
            rg(root, &["update-index", "--remove", "moved name"], 0)?;
            assert!(!index(root)?.ends_with(b"moved name\0"));
            same(root, &["write-tree"])?;
            git(root, &["fsck", "--strict"])?;
        }
    }
    Ok(())
}

#[test]
fn range_diff_matches_reordered_amended_added_and_dropped_patches() -> Result {
    for hash in HASHES {
        for backend in BACKENDS {
            let fixture = tempfile::tempdir()?;
            let root = fixture.path();
            init(root, hash, backend, false)?;
            fs::write(root.join("file"), b"base\n")?;
            commit(root, "base")?;
            git(root, &["checkout", "-qb", "previous"])?;
            let contents =
                |line| format!("one\ntwo\nthree\nfour\nfive\n{line}\nseven\neight\nnine\n");
            fs::write(root.join("file"), contents("old"))?;
            commit(root, "old message")?;
            fs::write(root.join("obsolete"), b"obsolete\n")?;
            commit(root, "drop this")?;
            fs::write(root.join("unchanged"), b"unchanged\n")?;
            commit(root, "keep this")?;
            git(root, &["checkout", "-qb", "next", "main"])?;
            fs::write(root.join("unchanged"), b"unchanged\n")?;
            commit(root, "keep this")?;
            fs::write(root.join("file"), contents("new"))?;
            commit(root, "new message")?;
            fs::write(root.join("added"), b"new\n")?;
            commit(root, "add this")?;
            for args in [
                vec!["range-diff", "main", "previous", "next"],
                vec!["range-diff", "main..previous", "main..next"],
                vec!["range-diff", "previous...next"],
            ] {
                same(root, &args)?;
            }
        }
    }
    Ok(())
}

#[test]
fn check_ref_format_matches_c_git_boundary_cases() -> Result {
    for hash in HASHES {
        for backend in BACKENDS {
            let fixture = tempfile::tempdir()?;
            let root = fixture.path();
            init(root, hash, backend, false)?;
            fs::write(root.join("file"), b"initial")?;
            commit(root, "initial")?;
            git(root, &["checkout", "-qb", "topic"])?;
            for args in [
                vec!["refs/heads/topic"],
                vec!["refs/heads/café"],
                vec!["refs/heads/.hidden"],
                vec!["refs/heads/end."],
                vec!["refs/heads/isolated./next"],
                vec!["refs/heads/control\u{1f}"],
                vec!["refs/heads/next\nline"],
                vec!["refs/heads/topic.lock"],
                vec!["refs/heads//topic"],
                vec!["refs/../topic"],
                vec!["refs/topic@{0}"],
                vec!["refs/heads/two words"],
                vec!["--normalize", "///refs//heads/topic"],
                vec!["--normalize", "/refs/heads/topic/"],
                vec!["--refspec-pattern", "refs/heads/t*pi?"],
                vec!["--refspec-pattern", "refs/heads/t*pic"],
                vec!["--refspec-pattern", "refs/*/t*pic"],
                vec!["--allow-onelevel", "topic"],
                vec!["--allow-onelevel", "@"],
                vec!["--allow-onelevel", "-topic"],
                vec!["--normalize", "--/path"],
                vec!["--allow-onelevel", "--no-allow-onelevel", "topic"],
                vec!["--no-allow-onelevel", "--allow-onelevel", "topic"],
                vec!["--branch", "topic"],
                vec!["--branch", "HEAD"],
                vec!["--branch", "-topic"],
                vec!["--branch", "@{-1}"],
            ] {
                let mut command = vec!["check-ref-format"];
                command.extend(args);
                same(root, &command)?;
            }
            #[cfg(unix)]
            {
                use std::{ffi::OsStr, os::unix::ffi::OsStrExt};
                for bytes in [
                    b"refs/heads/\xff".as_slice(),
                    b"refs/heads/\xff.lock",
                    b"refs/heads/\x7f",
                ] {
                    let name = OsStr::from_bytes(bytes);
                    let expected = git_command(root)
                        .arg("check-ref-format")
                        .arg(name)
                        .output()?;
                    let actual = binary(root).arg("check-ref-format").arg(name).output()?;
                    assert_eq!(actual.status.code(), expected.status.code(), "{bytes:?}");
                    assert_eq!(actual.stdout, expected.stdout, "{bytes:?}");
                }
            }
        }
    }
    Ok(())
}

#[test]
fn refresh_updates_stat_data_without_staging_dirty_content() -> Result {
    for hash in HASHES {
        for backend in BACKENDS {
            let fixture = tempfile::tempdir()?;
            let root = fixture.path();
            init(root, hash, backend, false)?;
            git(root, &["config", "core.filemode", "false"])?;
            fs::write(root.join("clean"), b"clean content\n")?;
            fs::write(root.join("dirty"), b"old\n")?;
            commit(root, "initial")?;
            let clean = rev(root, "HEAD:clean")?;
            git(
                root,
                &[
                    "update-index",
                    "--cacheinfo",
                    &format!("100644,{clean},clean"),
                ],
            )?;
            let before = index(root)?;
            fs::write(root.join("dirty"), b"changed\n")?;
            let output = rg(root, &["update-index", "--refresh"], 1)?;
            assert_eq!(output.stdout, b"dirty: needs update\n");
            assert_eq!(index(root)?, before);
            assert_eq!(
                git(root, &["diff-files", "--name-only"])?.stdout,
                b"dirty\n"
            );
            assert_eq!(git(root, &["show", ":dirty"])?.stdout, b"old\n");
            fs::write(root.join("dirty"), b"old\n")?;
            same(root, &["update-index", "--refresh"])?;
            assert_eq!(index(root)?, before);
        }
    }
    Ok(())
}

#[test]
fn index_info_stream_publishes_the_same_stages_as_c_git() -> Result {
    for hash in HASHES {
        for backend in BACKENDS {
            let actual = tempfile::tempdir()?;
            let expected = tempfile::tempdir()?;
            for repo in [actual.path(), expected.path()] {
                init(repo, hash, backend, false)?;
                fs::write(repo.join("tracked"), b"base\n")?;
                commit(repo, "initial")?;
            }
            let a = actual.path();
            let b = expected.path();
            let id = rev(a, "HEAD:tracked")?;
            let null = "0".repeat(id.len());
            let input = format!(
                "0 {null}\ttracked\x00100644 {id} 1\ttracked\x00100644 {id} 2\ttracked\x00100644 blob {id}\tnew name\0"
            );
            let args = ["update-index", "-z", "--index-info"];
            let oracle = pipe(git_command(b), &args, input.as_bytes())?;
            assert!(oracle.status.success(), "{hash}/{backend}: {oracle:?}");
            let output = pipe(binary(a), &args, input.as_bytes())?;
            assert!(output.status.success(), "{hash}/{backend}: {output:?}");
            assert_eq!(index(a)?, index(b)?);
            let snapshot = fs::read(a.join(".git/index"))?;
            let invalid = format!("0 {null}\ttracked\0invalid record\0");
            let output = pipe(binary(a), &args, invalid.as_bytes())?;
            assert_eq!(output.status.code(), Some(128), "{output:?}");
            assert_eq!(fs::read(a.join(".git/index"))?, snapshot);
            assert!(!a.join(".git/index.lock").exists());
            let input = format!("100644 {id}\t\"space\\tand name\"\n");
            // Tabs in native paths are supported on Unix.
            #[cfg(unix)]
            {
                let args = ["update-index", "--index-info"];
                assert!(
                    pipe(git_command(b), &args, input.as_bytes())?
                        .status
                        .success()
                );
                assert!(pipe(binary(a), &args, input.as_bytes())?.status.success());
                assert_eq!(index(a)?, index(b)?);
            }
            #[cfg(not(unix))]
            let _ = input;
            assert_eq!(fs::read(a.join("tracked"))?, b"base\n");
            git(a, &["fsck", "--strict"])?;
        }
    }
    Ok(())
}

#[cfg(debug_assertions)]
#[test]
fn index_publication_recovers_after_errors_and_a_crash() -> Result {
    for hash in HASHES {
        for backend in BACKENDS {
            let fixture = tempfile::tempdir()?;
            let root = fixture.path();
            init(root, hash, backend, false)?;
            fs::write(root.join("first"), b"old")?;
            commit(root, "old")?;
            let old = rev(root, "HEAD")?;
            fs::write(root.join("first"), b"new")?;
            fs::write(root.join("second"), b"added")?;
            commit(root, "new")?;
            let new = rev(root, "HEAD")?;
            git(root, &["reset", "--hard", &old])?;
            let before = index(root)?;
            for (point, first, second) in [
                ("read-tree.before-lock", b"old", false),
                ("read-tree.before-worktree", b"old", false),
                ("checkout.after-leaf", b"new", false),
                ("read-tree.after-worktree", b"new", true),
            ] {
                git(root, &["reset", "--hard", &old])?;
                if root.join("second").exists() {
                    fs::remove_file(root.join("second"))?;
                }
                let result = binary(root)
                    .args(["read-tree", "--reset", "-u", &new])
                    .env("RGIT_FAILPOINT", format!("{point}:error"))
                    .output()?;
                assert_eq!(result.status.code(), Some(128), "{point}: {result:?}");
                assert_eq!(index(root)?, before, "{point}");
                assert_eq!(fs::read(root.join("first"))?, first, "{point}");
                assert_eq!(root.join("second").exists(), second, "{point}");
                assert!(!root.join(".git/index.lock").exists());
                rg(root, &["read-tree", "--reset", "-u", &new], 0)?;
                assert_eq!(
                    git(root, &["write-tree"])?.stdout,
                    git(root, &["rev-parse", &format!("{new}^{{tree}}")])?.stdout
                );
                assert_eq!(fs::read(root.join("second"))?, b"added");
            }
            git(root, &["reset", "--hard", &old])?;
            fs::write(root.join("first"), b"worktree bytes")?;
            let result = binary(root)
                .args(["update-index", "first"])
                .env("RGIT_FAILPOINT", "update-index.before-publish")
                .output()?;
            assert!(!result.status.success(), "{result:?}");
            assert_eq!(index(root)?, before);
            let lock = root.join(".git/index.lock");
            let crashed = fs::read(&lock)?;
            assert!(crashed.starts_with(b"DIRC"));
            rg(root, &["update-index", "first"], 128)?;
            assert_eq!(fs::read(&lock)?, crashed);
            assert_eq!(index(root)?, before);
            fs::remove_file(&lock)?;
            rg(root, &["update-index", "first"], 0)?;
            assert_eq!(git(root, &["show", ":first"])?.stdout, b"worktree bytes");
            git(root, &["fsck", "--strict"])?;
        }
    }
    Ok(())
}

#[cfg(debug_assertions)]
#[test]
fn index_compare_and_swap_preserves_a_competing_c_git_update() -> Result {
    use lifecycle_support::crash::Paused;

    for hash in HASHES {
        for backend in BACKENDS {
            let fixture = tempfile::tempdir()?;
            let root = fixture.path();
            init(root, hash, backend, false)?;
            fs::write(root.join("a"), b"old a")?;
            fs::write(root.join("b"), b"old b")?;
            commit(root, "before")?;
            let head = rev(root, "HEAD")?;
            fs::write(root.join("a"), b"new a")?;
            fs::write(root.join("b"), b"new b")?;
            let loser = Paused::spawn(
                binary(root).args(["update-index", "a"]),
                "update-index.before-lock",
            )?;
            git(root, &["update-index", "b"])?;
            let winner = fs::read(root.join(".git/index"))?;
            let output = loser.release()?;
            assert_eq!(
                output.status.code(),
                Some(128),
                "{hash}/{backend}: {output:?}"
            );
            assert_eq!(fs::read(root.join(".git/index"))?, winner);
            assert!(!root.join(".git/index.lock").exists());
            assert_eq!(rev(root, "HEAD")?, head);
            assert_eq!(git(root, &["show", ":a"])?.stdout, b"old a");
            assert_eq!(git(root, &["show", ":b"])?.stdout, b"new b");
            rg(root, &["update-index", "a"], 0)?;
            assert_eq!(git(root, &["show", ":a"])?.stdout, b"new a");
            assert_eq!(git(root, &["show", ":b"])?.stdout, b"new b");
            git(root, &["fsck", "--strict"])?;
        }
    }
    Ok(())
}

#[cfg(target_os = "macos")]
#[test]
fn native_apfs_read_tree_and_update_index_with_mapped_bytes() -> Result {
    let helper =
        Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/lifecycle_support/apfs_write_gate.py");
    for hash in HASHES {
        for backend in BACKENDS {
            for phase in ["live", "final-unmap"] {
                let fixture = tempfile::tempdir()?;
                let root = fixture.path();
                init(root, hash, backend, false)?;
                let old_bytes = vec![b'A'; 8192];
                fs::write(root.join("mapped"), &old_bytes)?;
                commit(root, "old")?;
                let old = rev(root, "HEAD")?;
                fs::write(root.join("mapped"), vec![b'B'; 8192])?;
                commit(root, "new")?;
                let new = rev(root, "HEAD")?;
                let blob = rev(root, &format!("{old}:mapped"))?;
                git(root, &["reset", "--hard", &old])?;
                let output = Command::new("python3")
                    .arg(&helper)
                    .arg(root)
                    .arg(phase)
                    .arg("::command::")
                    .arg(env!("CARGO_BIN_EXE_rgit"))
                    .arg("-C")
                    .arg(root)
                    .args(["read-tree", "-m", "-u", &old, &new])
                    .arg("::command::")
                    .arg(env!("CARGO_BIN_EXE_rgit"))
                    .arg("-C")
                    .arg(root)
                    .args(["update-index", "--refresh"])
                    .arg("::command::")
                    .args(["python3", "-c",
                        "import subprocess, sys; binary, root, oid = sys.argv[1:]; sys.exit(subprocess.run([binary, '-C', root, 'update-index', '-z', '--index-info'], input=f'100644 {oid}\tcache-only'.encode() + bytes([0])).returncode)"])
                    .arg(env!("CARGO_BIN_EXE_rgit"))
                    .arg(root)
                    .arg(&blob)
                    .arg("::command::")
                    .arg(env!("CARGO_BIN_EXE_rgit"))
                    .arg("-C")
                    .arg(root)
                    .args(["update-index", "mapped"])
                    .output()?;
                assert!(output.status.success(), "{output:?}");
                let evidence = String::from_utf8(output.stdout)?;
                if evidence.contains("STATUS SKIP") && std::env::var_os("CI").is_none() {
                    eprintln!("{evidence}");
                    continue;
                }
                assert!(evidence.contains("STATUS PASS APFS"), "{evidence}");
                let codes = evidence
                    .lines()
                    .filter(|line| line.starts_with("RESULT "))
                    .collect::<Vec<_>>();
                assert!(
                    matches!(codes.as_slice(), [read_tree, refresh, info, update]
                        if read_tree.starts_with("RESULT 128 ")
                            && refresh.starts_with("RESULT 1 ")
                            && info.starts_with("RESULT 0 ")
                            && update.starts_with("RESULT 0 ")),
                    "{evidence}"
                );
                let mapped = old_bytes.iter().map(|byte| byte ^ 1).collect::<Vec<_>>();
                assert_eq!(fs::read(root.join("mapped"))?, mapped);
                assert_eq!(git(root, &["show", ":mapped"])?.stdout, mapped);
                assert_eq!(git(root, &["show", ":cache-only"])?.stdout, old_bytes);
                assert!(!root.join("cache-only").exists());
                assert_eq!(rev(root, "HEAD")?, old);
                eprintln!("PASS native APFS {hash}/{backend} {phase}");
            }
        }
    }
    Ok(())
}

#[cfg(not(target_os = "macos"))]
#[test]
fn native_apfs_read_tree_and_update_index_with_mapped_bytes() {
    eprintln!("SKIP read-tree/update-index mapping cases require native APFS");
}

#[test]
fn read_tree_preserves_file_directory_stages_and_write_tree_checks_objects() -> Result {
    for hash in HASHES {
        for backend in BACKENDS {
            let fixture = tempfile::tempdir()?;
            let root = fixture.path();
            init(root, hash, backend, false)?;
            fs::write(root.join("file"), b"base")?;
            commit(root, "base")?;
            git(root, &["checkout", "-qb", "left"])?;
            fs::write(root.join("file"), b"left")?;
            fs::write(root.join("collision"), b"file")?;
            commit(root, "left")?;
            git(root, &["checkout", "-qb", "right", "main"])?;
            fs::write(root.join("file"), b"right")?;
            fs::create_dir(root.join("collision"))?;
            fs::write(root.join("collision/child"), b"child")?;
            commit(root, "right")?;
            git(root, &["checkout", "-q", "left"])?;

            let merge = &["read-tree", "-m", "main", "left", "right"];
            git(root, merge)?;
            let expected = index(root)?;
            git(root, &["read-tree", "--reset", "left"])?;
            rg(root, merge, 0)?;
            assert_eq!(index(root)?, expected);
            rg(root, &["write-tree"], 128)?;
            for args in [
                &["diff-files", "--name-status"][..],
                &["diff-index", "--cached", "left"][..],
                &["diff-index", "--name-status", "left"][..],
            ] {
                same(root, args)?;
            }
            rg(root, &["read-tree", "--reset", "left"], 0)?;

            let fake = "12".repeat(if hash == "sha1" { 20 } else { 32 });
            let cache = format!("100644,{fake},unavailable");
            let before = index(root)?;
            rg(root, &["update-index", "--add", "--cacheinfo", &cache], 128)?;
            assert_eq!(index(root)?, before);
            git(root, &["update-index", "--add", "--cacheinfo", &cache])?;
            rg(root, &["write-tree"], 128)?;
            same(root, &["write-tree", "--missing-ok"])?;
            rg(root, &["update-index", "--force-remove", "unavailable"], 0)?;
        }
    }
    Ok(())
}

#[test]
fn range_diff_compares_a_split_patch_after_an_upstream_rebase() -> Result {
    for hash in HASHES {
        for backend in BACKENDS {
            let fixture = tempfile::tempdir()?;
            let root = fixture.path();
            init(root, hash, backend, false)?;
            fs::write(root.join("initial"), b"initial")?;
            commit(root, "base")?;
            git(root, &["checkout", "-qb", "previous"])?;
            fs::write(root.join("component"), b"line\n".repeat(22))?;
            fs::write(root.join("tiny"), b"one\n")?;
            commit(root, "combined")?;
            git(root, &["checkout", "-qb", "upstream", "main"])?;
            fs::write(root.join("upstream"), b"new upstream file")?;
            commit(root, "upstream")?;
            git(root, &["checkout", "-qb", "next"])?;
            fs::write(root.join("component"), b"line\n".repeat(22))?;
            commit(root, "combined")?;
            fs::write(root.join("tiny"), b"one\n")?;
            commit(root, "split")?;
            same(root, &["range-diff", "main..previous", "upstream..next"])?;
            same(root, &["range-diff", "previous^!", "next^!"])?;
        }
    }
    Ok(())
}

#[test]
fn range_diff_distinguishes_empty_traversal_from_invalid_two_dot_ranges() -> Result {
    for hash in HASHES {
        for backend in BACKENDS {
            let fixture = tempfile::tempdir()?;
            let root = fixture.path();
            init(root, hash, backend, false)?;
            fs::write(root.join("file"), b"one\n")?;
            commit(root, "first")?;
            git(root, &["branch", "base"])?;
            git(root, &["tag", "base-alias"])?;
            fs::write(root.join("file"), b"two\n")?;
            commit(root, "second")?;
            for args in [
                ["range-diff", "base..base", "base..HEAD"],
                ["range-diff", "base..HEAD", "base..base-alias"],
                ["range-diff", "HEAD..base", "base..HEAD"],
                ["range-diff", "HEAD..base", "HEAD..base"],
            ] {
                same(root, &args)?;
            }
            same(root, &["range-diff", "base", "base", "HEAD"])?;
            same(root, &["range-diff", "HEAD...HEAD"])?;
        }
    }
    Ok(())
}

#[test]
fn plumbing_diff_summaries_match_c_git() -> Result {
    for hash in HASHES {
        for backend in BACKENDS {
            let fixture = tempfile::tempdir()?;
            let root = fixture.path();
            init(root, hash, backend, false)?;
            git(root, &["config", "core.filemode", "false"])?;
            fs::create_dir(root.join("dir"))?;
            fs::write(root.join("dir/note"), b"before\n")?;
            fs::write(root.join("binary"), b"\0binary")?;
            commit(root, "before")?;
            fs::write(root.join("dir/note"), b"after\nwith another line\n")?;
            fs::write(root.join("binary"), b"\0changed binary")?;
            commit(root, "after")?;
            fs::write(root.join("dir/note"), b"worktree\n")?;
            fs::remove_file(root.join("binary"))?;
            for args in [
                &["diff-tree", "--numstat", "-z", "HEAD^", "HEAD"][..],
                &["diff-tree", "--stat", "HEAD^", "HEAD"],
                &["diff-tree", "--numstat", "--stat", "HEAD^", "HEAD"],
                &["diff-index", "--numstat", "--cached", "HEAD^"],
                &["diff-index", "--stat", "--exit-code", "HEAD"],
                &["diff-files", "--numstat", "-z"],
                &["diff-files", "--stat"],
            ] {
                same(root, args)?;
            }
        }
    }
    Ok(())
}

#[test]
fn explicit_raw_output_and_diff_tree_status_match_c_git() -> Result {
    for hash in HASHES {
        for backend in BACKENDS {
            let fixture = tempfile::tempdir()?;
            let root = fixture.path();
            init(root, hash, backend, false)?;
            fs::write(root.join("file"), b"one\n")?;
            commit(root, "first")?;
            fs::write(root.join("file"), b"two\n")?;
            commit(root, "second")?;
            for args in [
                &["diff-tree", "-r", "--raw", "-z", "HEAD^", "HEAD"][..],
                &[
                    "diff-tree",
                    "-r",
                    "--exit-code",
                    "--name-only",
                    "HEAD^",
                    "HEAD",
                ],
                &[
                    "diff-tree",
                    "-r",
                    "--exit-code",
                    "--name-only",
                    "HEAD",
                    "HEAD",
                ],
                &["diff-tree", "-r", "--quiet", "HEAD^", "HEAD"],
                &["diff-index", "--raw", "--cached", "HEAD^"],
                &["diff-files", "--raw", "-z"],
            ] {
                same(root, args)?;
            }
        }
    }
    Ok(())
}

#[test]
fn seeded_index_edit_sequences_match_an_independent_path_model() -> Result {
    use std::collections::BTreeMap;

    for hash in HASHES {
        for backend in BACKENDS {
            let fixture = tempfile::tempdir()?;
            let root = fixture.path();
            init(root, hash, backend, false)?;
            let mut expected = BTreeMap::new();
            let mut state = 0x3456631au32;
            for step in 0..32 {
                state = state.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                let name = format!("path-{}", state >> 29);
                let path = root.join(&name);
                match (state >> 26) & 3 {
                    kind @ (0 | 1) => {
                        fs::write(&path, format!("seed={state} step={step}\n"))?;
                        let oid = String::from_utf8(git(root, &["hash-object", &name])?.stdout)?;
                        let (mode, chmod) = if kind == 0 {
                            ("100644", "--chmod=-x")
                        } else {
                            ("100755", "--chmod=+x")
                        };
                        rg(root, &["update-index", "--add", chmod, &name], 0)?;
                        expected.insert(name, (mode, oid.trim_end().to_owned()));
                    }
                    2 => {
                        rg(root, &["update-index", "--force-remove", &name], 0)?;
                        expected.remove(&name);
                    }
                    _ => {
                        if path.exists() {
                            fs::remove_file(&path)?;
                        }
                        rg(root, &["update-index", "--remove", &name], 0)?;
                        expected.remove(&name);
                    }
                }
                let mut listing = Vec::new();
                for (path, (mode, oid)) in &expected {
                    write!(listing, "{mode} {oid} 0\t{path}\0")?;
                }
                assert_eq!(index(root)?, listing, "{hash} step {step} seed {state}");
            }
            same(root, &["write-tree"])?;
            git(root, &["fsck", "--strict"])?;
        }
    }
    Ok(())
}

// Write the exact wire bytes. Git's normal tree builders can normalize modes.
fn historic_topic(root: &Path, hash: &str, backend: &str, modes: &[&str]) -> Result {
    init(root, hash, backend, false)?;
    git(root, &["commit", "--allow-empty", "-qm", "base"])?;
    let mut data = Vec::new();
    let blob = pipe(
        git_command(root),
        &["hash-object", "-w", "--stdin"],
        b"historic\n",
    )?;
    assert!(blob.status.success());
    let blob = String::from_utf8(blob.stdout)?;
    for (i, mode) in modes.iter().enumerate() {
        let id = match *mode {
            "40000" | "040000" => rev(root, "HEAD^{tree}")?,
            "160000" => rev(root, "HEAD")?,
            _ => blob.trim().to_owned(),
        };
        write!(data, "{mode} file{i}\0")?;
        for pair in id.as_bytes().as_chunks::<2>().0 {
            data.push(u8::from_str_radix(std::str::from_utf8(pair)?, 16)?);
        }
    }
    let tree = pipe(
        git_command(root),
        &["hash-object", "--literally", "-w", "-t", "tree", "--stdin"],
        &data,
    )?;
    assert!(tree.status.success());
    let tree = String::from_utf8(tree.stdout)?;
    let topic = git(
        root,
        &["commit-tree", tree.trim(), "-p", "HEAD", "-m", "topic"],
    )?;
    git(
        root,
        &[
            "update-ref",
            "refs/heads/topic",
            String::from_utf8(topic.stdout)?.trim(),
        ],
    )?;
    Ok(())
}

fn compare_mode_diagnostics(root: &Path) -> Result {
    for args in [
        &["fsck"][..],
        &["fsck", "--strict"],
        &["fsck", "--strict", "--connectivity-only"],
    ] {
        let expected = git_command(root).args(args).output()?;
        let actual = rgit(root, args)?;
        assert_eq!(
            actual.status.code(),
            expected.status.code(),
            "{args:?}: {actual:?}"
        );
        assert_eq!(actual.stderr, expected.stderr, "{args:?}");
        assert_eq!(actual.stdout, expected.stdout, "{args:?}");
    }
    Ok(())
}

#[test]
fn historic_modes_match_git_across_readers_and_worktree_updates() -> Result {
    for (hash, backend) in [("sha1", "files"), ("sha256", "reftable")] {
        let fixture = tempfile::tempdir()?;
        let root = fixture.path();
        let modes = [
            "100664", "100640", "100600", "100775", "100645", "0100644", "104755",
        ];
        historic_topic(root, hash, backend, &modes)?;
        same(root, &["ls-tree", "topic"])?;
        same(root, &["cat-file", "-p", "topic^{tree}"])?;
        same(root, &["diff", "main", "topic"])?;
        same(root, &["blame", "--line-porcelain", "topic", "--", "file0"])?;
        compare_mode_diagnostics(root)?;

        git(root, &["checkout", "-q", "topic"])?;
        let expected = index(root)?;
        git(root, &["checkout", "-q", "main"])?;
        rg(root, &["checkout", "topic"], 0)?;
        assert_eq!(index(root)?, expected);
        for i in 0..modes.len() {
            assert_eq!(fs::read(root.join(format!("file{i}")))?, b"historic\n");
        }
        rg(root, &["checkout", "main"], 0)?;
        fs::write(root.join("ours"), b"ours\n")?;
        commit(root, "ours")?;
        git(root, &["config", "user.name", "Test"])?;
        git(root, &["config", "user.email", "test@example.invalid"])?;
        let ours = rev(root, "HEAD")?;
        git(root, &["merge", "-m", "merge", "topic"])?;
        let merged = rev(root, "HEAD^{tree}")?;
        let staged = index(root)?;
        git(root, &["reset", "--hard", &ours])?;
        rg(root, &["merge", "-m", "merge", "topic"], 0)?;
        assert_eq!(rev(root, "HEAD^{tree}")?, merged);
        assert_eq!(index(root)?, staged);
    }
    Ok(())
}

#[test]
fn historic_modes_keep_non_regular_types_distinct() -> Result {
    let fixture = tempfile::tempdir()?;
    let root = fixture.path();
    historic_topic(
        root,
        "sha1",
        "files",
        &["40000", "040000", "120000", "160000", "100664"],
    )?;
    same(root, &["ls-tree", "topic"])?;
    compare_mode_diagnostics(root)
}

#[test]
fn historic_modes_fsck_preserves_the_100664_exception() -> Result {
    let fixture = tempfile::tempdir()?;
    historic_topic(fixture.path(), "sha1", "files", &["100664", "100664"])?;
    compare_mode_diagnostics(fixture.path())?;
    git(fixture.path(), &["repack", "-adq"])?;
    compare_mode_diagnostics(fixture.path())
}

#[test]
fn historic_modes_reject_invalid_wire_modes_before_writing() -> Result {
    for mode in ["000000", "010644", "020600", "060644", "140000", "100888"] {
        let fixture = tempfile::tempdir()?;
        let root = fixture.path();
        historic_topic(root, "sha1", "files", &[mode])?;
        let head = rev(root, "HEAD")?;
        for args in [
            &["ls-tree", "topic"][..],
            &["diff", "main", "topic"],
            &["blame", "topic", "--", "file0"],
            &["checkout", "topic"],
            &["merge", "topic"],
        ] {
            let output = rgit(root, args)?;
            assert!(!output.status.success(), "{mode} {args:?}: {output:?}");
        }
        assert_eq!(rev(root, "HEAD")?, head);
        assert!(index(root)?.is_empty());
        assert!(!root.join("file0").exists());
        compare_mode_diagnostics(root)?;
    }
    Ok(())
}
