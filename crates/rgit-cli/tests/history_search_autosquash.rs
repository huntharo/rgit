//! Clean-room C Git fixtures and native checkout oracles for history search.

#[allow(dead_code)]
mod support;

use std::{
    fs,
    io::Write,
    path::Path,
    process::{Command, Output, Stdio},
};

use support::{Result, git, git_command, same};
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
    git(root.path(), &["config", "user.name", "Test"])?;
    git(
        root.path(),
        &["config", "user.email", "test@example.invalid"],
    )?;
    Ok(Some(root))
}

fn rgit(root: &Path) -> Command {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_rgit"));
    cmd.arg("-C")
        .arg(root)
        .env("GIT_AUTHOR_NAME", "Test")
        .env("GIT_AUTHOR_EMAIL", "test@example.invalid")
        .env("GIT_COMMITTER_NAME", "Test")
        .env("GIT_COMMITTER_EMAIL", "test@example.invalid")
        .env("GIT_AUTHOR_DATE", "2026-01-01T00:00:00Z")
        .env("GIT_COMMITTER_DATE", "2026-01-01T00:00:00Z");
    cmd
}

fn check(root: &Path, args: &[&str], status: i32) -> Result<Output> {
    let output = rgit(root).args(args).output()?;
    assert_eq!(output.status.code(), Some(status), "{args:?}: {output:?}");
    Ok(output)
}

fn add(root: &Path, path: &str, data: &[u8]) -> Result {
    fs::write(root.join(path), data)?;
    git(root, &["add", path])?;
    Ok(())
}

fn commit(root: &Path, path: &str, data: &[u8], msg: &str) -> Result {
    add(root, path, data)?;
    git(root, &["commit", "-m", msg])?;
    Ok(())
}

fn rev(root: &Path, spec: &str) -> Result<Vec<u8>> {
    Ok(git(root, &["rev-parse", spec])?.stdout)
}

fn clean(root: &Path) -> Result {
    assert!(git(root, &["status", "--porcelain"])?.stdout.is_empty());
    assert!(!root.join(".git/rgit-integration").exists());
    assert!(!root.join(".git/rebase-merge").exists());
    git(root, &["fsck", "--strict"])?;
    Ok(())
}

#[test]
fn filters_and_history_output_match_c_git() -> Result {
    for hash in HASHES {
        for backend in BACKENDS {
            let Some(repo) = repository(hash, backend)? else {
                continue;
            };
            let root = repo.path();
            commit(
                root,
                "old",
                b"first\nNEEDLE\nanchor\nthird line\nlast line\n",
                "root: add needle",
            )?;
            git(root, &["branch", "base"])?;
            git(root, &["switch", "-c", "side"])?;
            add(root, "side", b"side\n")?;
            let out = git_command(root)
                .args(["commit", "-m", "SIDE branch"])
                .env("GIT_AUTHOR_NAME", "Alice")
                .env("GIT_COMMITTER_NAME", "Carol")
                .env("GIT_AUTHOR_DATE", "2026-02-02T01:00:00+01:00")
                .env("GIT_COMMITTER_DATE", "2026-02-02T01:00:00+01:00")
                .output()?;
            assert!(out.status.success(), "{out:?}");
            git(root, &["update-ref", "refs/remotes/demo/side", "HEAD"])?;
            git(root, &["switch", "main"])?;
            git(root, &["mv", "old", "middle"])?;
            git(root, &["commit", "-m", "exact rename"])?;
            git(root, &["mv", "middle", "new"])?;
            commit(
                root,
                "new",
                b"first\nNEEDLE\nanchor\nthird line\nlast changed\n",
                "similar rename",
            )?;
            commit(
                root,
                "new",
                b"first\nNEEDLE NEEDLE\nanchor\nthird line\nlast changed\n",
                "search needle",
            )?;
            let out = git_command(root)
                .args(["merge", "--no-ff", "-m", "merge Side", "side"])
                .env("GIT_COMMITTER_DATE", "2026-03-01T00:00:00Z")
                .output()?;
            assert!(out.status.success(), "{out:?}");
            git(root, &["tag", "-a", "v1", "-m", "a tag"])?;
            git(root, &["tag", "v2"])?;
            git(root, &["branch", "zzz"])?;
            git(root, &["config", "core.abbrev", "no"])?;

            for args in [
                &["rev-list", "--all", "--author=^Alice"][..],
                &["rev-list", "--branches", "--committer=Carol", "--count"],
                &[
                    "rev-list",
                    "--branches",
                    "--tags",
                    "--remotes",
                    "--grep=SIDE",
                    "-i",
                    "-F",
                    "--reverse",
                ],
                &[
                    "rev-list",
                    "HEAD",
                    "--grep=needle",
                    "--invert-grep",
                    "--count",
                ],
                &["rev-list", "HEAD", "--grep=needle", "--count", "--skip=1"],
                &[
                    "rev-list",
                    "HEAD",
                    "--after=2026-02-01T00:00:00Z",
                    "--before=2026-03-02T00:00:00Z",
                ],
                &["rev-list", "HEAD", "--merges"],
                &[
                    "rev-list",
                    "--first-parent",
                    "--no-merges",
                    "--skip=1",
                    "-n",
                    "2",
                    "--reverse",
                    "HEAD",
                ],
                &["log", "--oneline", "--decorate=short", "-n", "1"],
                &["log", "--oneline", "--decorate=full", "-n", "1"],
                &["log", "--oneline", "--decorate=no", "-n", "1"],
                &["log", "--format=%s", "--all", "--first-parent", "--merges"],
                &[
                    "log",
                    "--format=%s",
                    "--grep=SIDE",
                    "-i",
                    "--invert-grep",
                    "--skip=1",
                    "-n",
                    "2",
                    "--reverse",
                ],
                &["log", "--format=%s", "--follow", "main^", "--", "new"],
                &[
                    "log",
                    "--format=%s",
                    "--follow",
                    "--name-status",
                    "main^",
                    "--",
                    "new",
                ],
                &["log", "--format=%s", "-S", "NEEDLE"],
                &["log", "--format=%s", "-S", "needle", "-i"],
                &["log", "--format=%s", "--grep=^$", "-n", "2"],
                &["log", "--format=%s", "-S", "NEEDLE", "--name-only"],
                &["log", "--format=%s", "--name-status", "-n", "1", "main^"],
                &["log", "--format=%s", "-p", "-n", "1", "main^"],
            ] {
                same(root, args)?;
            }
            let epoch = check(
                root,
                &["rev-list", "--count", "HEAD", "--since=1769904000"],
                0,
            )?;
            assert_eq!(epoch.stdout, b"2\n");
        }
    }
    Ok(())
}

fn from_stdin(mut cmd: Command, input: &[u8]) -> Result<Vec<u8>> {
    let mut child = cmd
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    child
        .stdin
        .take()
        .ok_or("missing test stdin")?
        .write_all(input)?;
    let out = child.wait_with_output()?;
    assert!(out.status.success(), "{out:?}");
    Ok(out.stdout)
}

#[test]
fn patch_id_and_cherry_match_c_git() -> Result {
    for hash in HASHES {
        for backend in BACKENDS {
            let Some(repo) = repository(hash, backend)? else {
                continue;
            };
            let root = repo.path();
            commit(root, "a", b"base\n", "base")?;
            git(root, &["branch", "base"])?;
            git(root, &["switch", "-c", "upstream"])?;
            commit(root, "a", b"base\nshared line\n", "upstream spelling")?;
            git(root, &["switch", "main"])?;
            add(root, "a", b"base\nshared   line\n")?;
            git(
                root,
                &["commit", "-m", "independently reconstructed change"],
            )?;
            git(root, &["branch", "limit"])?;
            add(root, "b", b"personal\n")?;
            commit(root, "c", b"\xff\nlast line", "head only")?;
            git(root, &["branch", "--set-upstream-to=upstream"])?;
            for args in [
                &["cherry", "upstream"][..],
                &["cherry", "-v"],
                &["cherry", "-v", "upstream", "main", "limit"],
            ] {
                same(root, args)?;
            }

            add(root, "00-binary", b"\0binary")?;
            commit(root, "z", b"binary neighbor\n", "mixed patch")?;
            let patch = git(root, &["log", "-p", "--binary", "base..main"])?.stdout;
            for mode in ["--stable", "--unstable"] {
                let mut expected = git_command(root);
                expected.args(["patch-id", mode]);
                let mut actual = rgit(root);
                actual.args(["patch-id", mode]);
                assert_eq!(
                    from_stdin(actual, &patch)?,
                    from_stdin(expected, &patch)?,
                    "{hash}/{backend} {mode}"
                );
            }
        }
    }
    Ok(())
}

fn autosquash_fixture(root: &Path, native_markers: bool) -> Result {
    commit(root, "mapped", b"first\nanchor\nlast\n", "base")?;
    git(root, &["branch", "base"])?;
    git(root, &["switch", "-c", "onto"])?;
    commit(root, "onto", b"new base\n", "new base")?;
    git(root, &["switch", "main"])?;
    add(root, "target", b"target\n")?;
    git(root, &["commit", "-m", "target", "-m", "original body"])?;
    git(root, &["branch", "target"])?;
    commit(root, "separate", b"separate\n", "separate")?;
    for (path, mode, body) in [
        ("fix", "--fixup=target", "discarded"),
        ("squash", "--squash=target", "additional body"),
    ] {
        add(root, path, b"more\n")?;
        let args = ["commit", mode, "-m", body];
        if native_markers {
            git(root, &args)?;
        } else {
            check(root, &args, 0)?;
        }
    }
    Ok(())
}

#[test]
fn autosquash_messages_trees_and_ref_publication_match_c_git() -> Result {
    for hash in HASHES {
        for backend in BACKENDS {
            let (Some(actual), Some(expected)) =
                (repository(hash, backend)?, repository(hash, backend)?)
            else {
                continue;
            };
            let a = actual.path();
            let b = expected.path();
            autosquash_fixture(a, false)?;
            autosquash_fixture(b, true)?;
            assert_eq!(rev(a, "HEAD")?, rev(b, "HEAD")?);
            let args = ["rebase", "--autosquash", "--onto", "onto", "base"];
            let oracle = git_command(b)
                .args(args)
                .env("GIT_EDITOR", ":")
                .env("GIT_SEQUENCE_EDITOR", ":")
                .output()?;
            assert!(oracle.status.success(), "{oracle:?}");
            check(a, &args, 0)?;
            assert_eq!(rev(a, "HEAD")?, rev(b, "HEAD")?);
            assert_eq!(
                git(a, &["log", "--format=%B", "onto..main"])?.stdout,
                b"separate\n\ntarget\n\noriginal body\n\nadditional body\n\n"
            );
            clean(a)?;
        }
    }
    Ok(())
}

fn stop_before_target(root: &Path) -> Result {
    commit(root, "mapped", b"original\n", "base")?;
    git(root, &["branch", "base"])?;
    git(root, &["switch", "-c", "onto"])?;
    commit(root, "mapped", b"onto\n", "onto")?;
    git(root, &["switch", "main"])?;
    commit(root, "earlier", b"earlier\n", "earlier")?;
    commit(root, "mapped", b"target\n", "target")?;
    git(root, &["branch", "target"])?;
    add(root, "fixup", b"fixup\n")?;
    check(root, &["commit", "--fixup=target"], 0)?;
    Ok(())
}

#[test]
fn skipping_a_conflicted_target_keeps_the_next_fold_in_the_plan() -> Result {
    for hash in HASHES {
        for backend in BACKENDS {
            let (Some(actual), Some(expected)) =
                (repository(hash, backend)?, repository(hash, backend)?)
            else {
                continue;
            };
            let a = actual.path();
            let b = expected.path();
            stop_before_target(a)?;
            stop_before_target(b)?;
            let args = ["rebase", "--autosquash", "--onto", "onto", "base"];
            check(a, &args, 1)?;
            let stopped = git_command(b).args(args).env("GIT_EDITOR", ":").output()?;
            assert_eq!(stopped.status.code(), Some(1), "{stopped:?}");
            check(a, &["rebase", "--skip"], 0)?;
            git(b, &["rebase", "--skip"])?;
            assert_eq!(rev(a, "HEAD")?, rev(b, "HEAD")?);
            assert_eq!(
                git(a, &["log", "--format=%s", "onto..HEAD"])?.stdout,
                b"earlier\n"
            );
            clean(a)?;
        }
    }
    Ok(())
}

fn stopped_fixup(root: &Path) -> Result<Vec<u8>> {
    commit(root, "mapped", b"first\nanchor\nlast\n", "base")?;
    git(root, &["branch", "base"])?;
    git(root, &["switch", "-c", "onto"])?;
    commit(root, "mapped", b"upstream\nanchor\nlast\n", "upstream")?;
    git(root, &["switch", "main"])?;
    commit(root, "target", b"target\n", "target")?;
    git(root, &["branch", "target"])?;
    commit(root, "separate", b"separate\n", "separate")?;
    add(root, "mapped", b"fixup\nanchor\nlast\n")?;
    check(root, &["commit", "--fixup=target"], 0)?;
    rev(root, "HEAD")
}

#[test]
fn autosquash_continue_skip_and_abort_match_c_git() -> Result {
    for hash in HASHES {
        for backend in BACKENDS {
            for recovery in ["--continue", "--skip", "--abort"] {
                let (Some(actual), Some(expected)) =
                    (repository(hash, backend)?, repository(hash, backend)?)
                else {
                    continue;
                };
                let a = actual.path();
                let b = expected.path();
                let initial = stopped_fixup(a)?;
                stopped_fixup(b)?;
                let args = ["rebase", "--autosquash", "--onto", "onto", "base"];
                check(a, &args, 1)?;
                let oracle = git_command(b).args(args).env("GIT_EDITOR", ":").output()?;
                assert_eq!(oracle.status.code(), Some(1), "{oracle:?}");
                assert_eq!(
                    git(a, &["ls-files", "--unmerged"])?.stdout,
                    git(b, &["ls-files", "--unmerged"])?.stdout
                );
                if recovery == "--continue" {
                    for root in [a, b] {
                        add(root, "mapped", b"resolved\nanchor\nlast\n")?;
                    }
                }
                check(a, &["rebase", recovery], 0)?;
                let oracle = git_command(b)
                    .args(["rebase", recovery])
                    .env("GIT_EDITOR", ":")
                    .output()?;
                assert!(oracle.status.success(), "{oracle:?}");
                assert_eq!(
                    rev(a, "HEAD^{tree}")?,
                    rev(b, "HEAD^{tree}")?,
                    "{hash}/{backend} {recovery}"
                );
                assert_eq!(
                    git(a, &["log", "--format=%s"])?.stdout,
                    git(b, &["log", "--format=%s"])?.stdout
                );
                if recovery == "--abort" {
                    assert_eq!(rev(a, "HEAD")?, initial);
                }
                clean(a)?;
            }
        }
    }
    Ok(())
}

#[test]
#[cfg(debug_assertions)]
fn autosquash_interrupted_publication_restarts_without_repeating_fold() -> Result {
    for hash in HASHES {
        for backend in BACKENDS {
            let (Some(actual), Some(expected)) =
                (repository(hash, backend)?, repository(hash, backend)?)
            else {
                continue;
            };
            let a = actual.path();
            let b = expected.path();
            autosquash_fixture(a, false)?;
            autosquash_fixture(b, true)?;
            let args = ["rebase", "--autosquash", "--onto", "onto", "base"];
            let original = rev(a, "HEAD")?;
            let oracle = git_command(b).args(args).env("GIT_EDITOR", ":").output()?;
            assert!(oracle.status.success(), "{oracle:?}");
            for point in [
                "integration.autosquash-after-index",
                "integration.autosquash-after-ref",
            ] {
                git(
                    a,
                    &["reset", "--hard", std::str::from_utf8(&original)?.trim()],
                )?;
                let interrupted = rgit(a).args(args).env("RGIT_FAILPOINT", point).output()?;
                assert!(!interrupted.status.success(), "{interrupted:?}");
                assert!(a.join(".git/rgit-integration").is_file());
                assert_eq!(rev(a, "main")?, original);
                let stale = a.join(".git/worktrees.rgit.lock");
                let contents = fs::read(&stale)?;
                check(a, &["rebase", "--continue"], 128)?;
                assert_eq!(fs::read(&stale)?, contents);
                fs::remove_file(stale)?;
                check(a, &["rebase", "--continue"], 0)?;
                assert_eq!(rev(a, "HEAD")?, rev(b, "HEAD")?);
            }
            clean(a)?;
        }
    }
    Ok(())
}

#[test]
#[cfg(target_os = "macos")]
fn native_apfs_autosquash_detects_live_and_final_unmapped_changes() -> Result {
    let helper =
        Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/lifecycle_support/apfs_write_gate.py");
    for hash in HASHES {
        for backend in BACKENDS {
            for phase in ["live", "final-unmap"] {
                let Some(repo) = repository(hash, backend)? else {
                    continue;
                };
                let root = repo.path();
                autosquash_fixture(root, false)?;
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
                    .args(["rebase", "--autosquash", "--onto", "onto", "base"])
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
                    "ORIG_HEAD",
                    "rgit-integration",
                    "rebase-merge",
                    "index.lock",
                    "HEAD.lock",
                ] {
                    assert!(!root.join(".git").join(name).exists(), "{name}");
                }
                eprintln!("PASS native APFS autosquash {hash}/{backend} {phase}");
            }
        }
    }
    Ok(())
}

#[test]
#[cfg(not(target_os = "macos"))]
fn native_apfs_autosquash_detects_live_and_final_unmapped_changes() {
    eprintln!("SKIP autosquash live/final-unmap requires native APFS");
}
