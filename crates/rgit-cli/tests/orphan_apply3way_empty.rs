//! PWR-599 differential parity with black-box C Git for three porcelain
//! gaps: `checkout --orphan` / `switch --orphan`, `apply --3way`, and
//! `cherry-pick --empty` / `rebase --empty`. Every case runs for SHA-1 and
//! SHA-256 on the files and reftable reference backends. ADR-0003 failpoint
//! cuts cover each new publication, and native APFS gates (live mapping and
//! final unmap) prove that stale-stat mapped bytes are refused, not lost.

#[allow(unused_imports)]
use crate::support;

use std::fs;
use std::path::Path;
use std::process::{Command, Output};

use support::{Result, git, git_command};

const HASHES: [&str; 2] = ["sha1", "sha256"];
const BACKENDS: [&str; 2] = ["files", "reftable"];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Tool {
    Git,
    Rgit,
}

/// Both tools run with the same isolated configuration and identities.
fn command(tool: Tool, dir: &Path) -> Command {
    let mut command = match tool {
        Tool::Git => git_command(dir),
        Tool::Rgit => {
            let mut command = Command::new(env!("CARGO_BIN_EXE_rgit"));
            command.arg("-C").arg(dir);
            command
        }
    };
    command
        .current_dir(dir)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", dir.join("no-global-config"))
        .env("GIT_CONFIG_COUNT", "0")
        .env_remove("GIT_CONFIG_PARAMETERS")
        .env("GIT_OPTIONAL_LOCKS", "0")
        .env("GIT_AUTHOR_NAME", "Test")
        .env("GIT_AUTHOR_EMAIL", "test@example.invalid")
        .env("GIT_COMMITTER_NAME", "Committer")
        .env("GIT_COMMITTER_EMAIL", "committer@example.invalid")
        .env("GIT_AUTHOR_DATE", "2026-01-01T00:00:00Z")
        .env("GIT_COMMITTER_DATE", "2026-01-01T00:00:00Z")
        .env("GIT_EDITOR", "true")
        .env("GIT_SEQUENCE_EDITOR", "true");
    command
}

fn run(tool: Tool, dir: &Path, args: &[&str]) -> Result<Output> {
    let mut cmd = command(tool, dir);
    cmd.args(args);
    support::run_rgit_or_spawn(&mut cmd, &[])
}

fn ok(tool: Tool, dir: &Path, args: &[&str]) -> Result<Vec<u8>> {
    let output = run(tool, dir, args)?;
    assert!(
        output.status.success(),
        "{tool:?} {args:?}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    Ok(output.stdout)
}

fn text(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).into_owned()
}

/// Create a repository with C Git. Returns false when the local C Git cannot
/// create the requested reference backend (allowed only outside CI).
fn init(root: &Path, hash: &str, backend: &str) -> Result<bool> {
    let output = git_command(root)
        .args(["init", "-q", "-b", "main", "--object-format", hash])
        .arg(format!("--ref-format={backend}"))
        .output()?;
    if !output.status.success() {
        if backend == "reftable" && std::env::var_os("CI").is_none() {
            eprintln!("SKIP {hash}/{backend}: {}", text(&output.stderr));
            return Ok(false);
        }
        panic!("git init {hash} {backend}: {}", text(&output.stderr));
    }
    git(root, &["config", "user.name", "Test"])?;
    git(root, &["config", "user.email", "test@example.invalid"])?;
    Ok(true)
}

fn write(root: &Path, path: &str, bytes: &[u8]) -> Result {
    let path = root.join(path);
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    fs::write(path, bytes)?;
    Ok(())
}

fn commit_all(root: &Path, message: &str) -> Result {
    ok(Tool::Git, root, &["add", "-A"])?;
    ok(Tool::Git, root, &["commit", "-q", "-m", message])?;
    Ok(())
}

/// Two identical C Git fixtures, or None when the backend is unavailable.
fn twins(
    hash: &str,
    backend: &str,
    setup: impl Fn(&Path) -> Result,
) -> Result<Option<[tempfile::TempDir; 2]>> {
    let twins = [tempfile::tempdir()?, tempfile::tempdir()?];
    for twin in &twins {
        if !init(twin.path(), hash, backend)? {
            return Ok(None);
        }
        setup(twin.path())?;
    }
    Ok(Some(twins))
}

/// Regular files and symlinks below `root` (outside `.git`) with contents.
/// Empty directories are not compared: rgit's checkout engine leaves a
/// directory it emptied, which `docs/compatibility.md` records.
fn worktree(root: &Path) -> Result<String> {
    fn walk(base: &Path, dir: &Path, out: &mut Vec<String>) -> Result {
        for entry in fs::read_dir(dir)? {
            let entry = entry?;
            let path = entry.path();
            let name = path
                .strip_prefix(base)?
                .to_string_lossy()
                .replace('\\', "/");
            if name == ".git" || name == "no-global-config" {
                continue;
            }
            if entry.file_type()?.is_dir() {
                walk(base, &path, out)?;
            } else {
                out.push(format!("{name}={:?}", text(&fs::read(&path)?)));
            }
        }
        Ok(())
    }
    let mut files = Vec::new();
    walk(root, root, &mut files)?;
    files.sort();
    Ok(files.join("\n"))
}

/// HEAD, index, worktree and branch reflog, as C Git reads them.
fn orphan_state(root: &Path) -> Result<String> {
    let head = run(Tool::Git, root, &["symbolic-ref", "-q", "HEAD"])?;
    let born = run(Tool::Git, root, &["rev-parse", "-q", "--verify", "HEAD"])?;
    Ok(format!(
        "head={} born={}\n{}{}\n{}reflog main:\n{}",
        text(&head.stdout).trim(),
        born.status.success(),
        text(&ok(Tool::Git, root, &["ls-files", "-s"])?),
        worktree(root)?,
        text(&ok(
            Tool::Git,
            root,
            &["for-each-ref", "--format=%(refname)"]
        )?),
        text(&ok(
            Tool::Git,
            root,
            &["reflog", "show", "--format=%gs", "refs/heads/main"]
        )?),
    ))
}

fn orphan_fixture(root: &Path) -> Result {
    write(root, "a", b"a\n")?;
    write(root, "d/b", b"b\n")?;
    commit_all(root, "base")?;
    write(root, "a", b"a2\n")?;
    commit_all(root, "second")?;
    write(root, "untracked", b"u\n")?;
    Ok(())
}

/// One orphan scenario: C Git preparation, then the command under test.
struct Step {
    prepare: &'static [&'static [&'static str]],
    dirty: Option<(&'static str, &'static [u8])>,
    args: &'static [&'static str],
}

const ORPHAN_STEPS: &[Step] = &[
    Step {
        prepare: &[],
        dirty: None,
        args: &["checkout", "--orphan", "o1"],
    },
    Step {
        prepare: &[],
        dirty: None,
        args: &["checkout", "--orphan", "o2", "HEAD~1"],
    },
    // Local changes carry through a start point that does not touch them,
    // and the orphan checkout without one keeps them as they are.
    Step {
        prepare: &[],
        dirty: Some(("a", b"dirty\n")),
        args: &["checkout", "--orphan", "o3"],
    },
    Step {
        prepare: &[],
        dirty: Some(("d/b", b"dirty\n")),
        args: &["checkout", "--orphan", "o4", "HEAD~1"],
    },
    Step {
        prepare: &[&["checkout", "-q", "--detach"]],
        dirty: None,
        args: &["checkout", "--orphan", "o5"],
    },
    Step {
        prepare: &[],
        dirty: None,
        args: &["switch", "--orphan", "s1"],
    },
    Step {
        prepare: &[],
        dirty: Some(("n", b"new\n")),
        args: &["switch", "--orphan", "s2"],
    },
    Step {
        prepare: &[],
        dirty: Some(("a", b"dirty\n")),
        args: &["switch", "--discard-changes", "--orphan", "s3"],
    },
    Step {
        prepare: &[],
        dirty: Some(("n", b"new\n")),
        args: &["switch", "-f", "--orphan", "s4"],
    },
    // From an unborn branch both commands only repoint HEAD.
    Step {
        prepare: &[&["switch", "-q", "--orphan", "u1"]],
        dirty: None,
        args: &["switch", "--orphan", "u2"],
    },
    Step {
        prepare: &[&["switch", "-q", "--orphan", "u3"]],
        dirty: None,
        args: &["checkout", "--orphan", "u4"],
    },
    Step {
        prepare: &[&["switch", "-q", "--orphan", "u5"]],
        dirty: None,
        args: &["switch", "--orphan", "u5"],
    },
];

fn reset_orphan(root: &Path) -> Result {
    ok(Tool::Git, root, &["checkout", "-q", "-f", "main"])?;
    ok(Tool::Git, root, &["reset", "-q", "--hard"])?;
    let _ = fs::remove_file(root.join("n"));
    Ok(())
}

// upstream=t2015
#[test]
fn orphan_checkout_and_switch_match_git() -> Result {
    for hash in HASHES {
        for backend in BACKENDS {
            let Some(twins) = twins(hash, backend, orphan_fixture)? else {
                continue;
            };
            for step in ORPHAN_STEPS {
                let mut states = Vec::new();
                for (tool, twin) in [(Tool::Git, &twins[0]), (Tool::Rgit, &twins[1])] {
                    let root = twin.path();
                    for args in step.prepare {
                        ok(Tool::Git, root, args)?;
                    }
                    if let Some((path, bytes)) = step.dirty {
                        write(root, path, bytes)?;
                        if path == "n" {
                            ok(Tool::Git, root, &["add", "n"])?;
                        }
                    }
                    let output = run(tool, root, step.args)?;
                    assert!(
                        output.status.success(),
                        "{tool:?} {:?}: {}",
                        step.args,
                        text(&output.stderr)
                    );
                    let mut state = format!("stderr={}\n", text(&output.stderr));
                    state.push_str(&orphan_state(root)?);
                    // The next commit on the orphan branch is a root commit.
                    if run(Tool::Git, root, &["rev-parse", "-q", "--verify", "HEAD"])?
                        .status
                        .success()
                    {
                        state.push_str("unexpected born HEAD\n");
                    }
                    ok(
                        Tool::Git,
                        root,
                        &["commit", "-q", "--allow-empty", "-m", "root"],
                    )?;
                    state.push_str(&text(&ok(
                        Tool::Git,
                        root,
                        &["log", "--format=%P|%T|%s", "HEAD"],
                    )?));
                    reset_orphan(root)?;
                    // HEAD's reflog gains nothing for the unborn branch.
                    state.push_str(&text(&ok(
                        Tool::Git,
                        root,
                        &["log", "-g", "--format=%gs", "-3", "HEAD"],
                    )?));
                    states.push(state);
                }
                assert_eq!(states[1], states[0], "{hash} {backend} {:?}", step.args);
                git(twins[1].path(), &["fsck", "--strict"])?;
            }
            eprintln!("PASS orphan checkout/switch {hash} {backend}");
        }
    }
    Ok(())
}

// upstream=t2015
#[test]
fn orphan_refuses_existing_invalid_and_dirty_requests_before_writing() -> Result {
    for hash in HASHES {
        for backend in BACKENDS {
            let Some(twins) = twins(hash, backend, orphan_fixture)? else {
                continue;
            };
            for (dirty, args, expected) in [
                (None, &["checkout", "--orphan", "main"][..], 128),
                (None, &["switch", "--orphan", "main"], 128),
                (None, &["checkout", "--orphan", "a..b"], 128),
                (None, &["switch", "--orphan", "bad~name"], 128),
                (None, &["switch", "--orphan", "s", "HEAD~1"], 128),
                (
                    Some(("a", b"dirty\n")),
                    &["checkout", "--orphan", "o", "HEAD~1"],
                    1,
                ),
                (Some(("a", b"dirty\n")), &["switch", "--orphan", "s"], 1),
                (Some(("d/b", b"dirty\n")), &["switch", "--orphan", "s"], 1),
            ] {
                let mut states = Vec::new();
                for (tool, twin) in [(Tool::Git, &twins[0]), (Tool::Rgit, &twins[1])] {
                    let root = twin.path();
                    if let Some((path, bytes)) = dirty {
                        write(root, path, bytes)?;
                    }
                    let before = orphan_state(root)?;
                    let output = run(tool, root, args)?;
                    let code = output.status.code();
                    // rgit reports a refused overwrite as a fatal error (128);
                    // C Git exits 1. Both refuse before any write.
                    if tool == Tool::Git {
                        assert_eq!(code, Some(expected), "{args:?}: {output:?}");
                    } else {
                        assert_eq!(code, Some(128), "{args:?}: {output:?}");
                    }
                    assert_eq!(orphan_state(root)?, before, "{tool:?} {args:?}");
                    states.push(before);
                    reset_orphan(root)?;
                }
                assert_eq!(states[1], states[0], "{hash} {backend} {args:?}");
            }
            let output = run(
                Tool::Rgit,
                twins[1].path(),
                &["switch", "--orphan", "s", "HEAD~1"],
            )?;
            assert_eq!(
                text(&output.stderr),
                "fatal: '--orphan' cannot take <start-point>\n"
            );
        }
    }
    Ok(())
}

// upstream=t2015
#[test]
fn orphan_recovers_from_every_publication_cut() -> Result {
    for hash in HASHES {
        for backend in BACKENDS {
            for args in [
                &["checkout", "--orphan", "o", "HEAD~1"][..],
                &["switch", "--orphan", "s"],
                &["switch", "--discard-changes", "--orphan", "s"],
            ] {
                for cut in [
                    "switch.before-worktree",
                    "checkout.journal-published",
                    "checkout.after-leaf",
                    "switch.after-worktree",
                    "switch.after-index",
                ] {
                    let Some(twins) = twins(hash, backend, orphan_fixture)? else {
                        continue;
                    };
                    let [reference, root] = [twins[0].path(), twins[1].path()];
                    ok(Tool::Rgit, reference, args)?;
                    let expected = orphan_state(reference)?;
                    let failed = command(Tool::Rgit, root)
                        .env("RGIT_FAILPOINT", format!("{cut}:error"))
                        .args(args)
                        .output()?;
                    assert_eq!(failed.status.code(), Some(128), "{cut}: {failed:?}");
                    // Re-running the command completes an interrupted
                    // projection (or performs it when nothing was written).
                    ok(Tool::Rgit, root, args)?;
                    assert!(!root.join(".git/checkout-projection.rgit").exists());
                    assert_eq!(
                        orphan_state(root)?,
                        expected,
                        "{hash} {backend} {args:?} {cut}"
                    );
                    git(root, &["fsck", "--strict"])?;
                }
            }
            eprintln!("PASS orphan cuts {hash} {backend}");
        }
    }
    Ok(())
}

const LINES: &[u8] = b"1\n2\n3\n4\n5\n6\n7\n8\n9\n";

/// `p.patch` changes line 2 of `f` and adds `h`; `miss.patch` names a
/// missing preimage blob; `noidx.patch` has no `index` lines.
fn apply_fixture(root: &Path) -> Result {
    write(root, "f", LINES)?;
    write(root, "g", b"g\n")?;
    commit_all(root, "base")?;
    write(
        root,
        "f",
        &text(LINES).replace("\n2\n", "\ntwo\n").into_bytes(),
    )?;
    write(root, "h", b"h\n")?;
    ok(Tool::Git, root, &["add", "-N", "h"])?;
    let patch = text(&ok(Tool::Git, root, &["diff"])?);
    ok(Tool::Git, root, &["reset", "-q", "--hard"])?;
    let _ = fs::remove_file(root.join("h"));
    let git_dir = root.join(".git");
    fs::write(git_dir.join("p.patch"), &patch)?;
    let missing: String = patch
        .lines()
        .map(|line| match line.strip_prefix("index ") {
            Some(rest) if !rest.starts_with("0000000") => {
                let (_, tail) = rest.split_once("..").unwrap_or(("", rest));
                format!("index 1234567..{tail}\n")
            }
            _ => format!("{line}\n"),
        })
        .collect();
    fs::write(git_dir.join("miss.patch"), missing)?;
    let bare: String = patch
        .lines()
        .filter(|line| !line.starts_with("index "))
        .map(|line| format!("{line}\n"))
        .collect();
    fs::write(git_dir.join("noidx.patch"), bare)?;
    Ok(())
}

fn apply_state(root: &Path) -> Result<String> {
    Ok(format!(
        "{}{}{}",
        text(&ok(Tool::Git, root, &["ls-files", "-s"])?),
        text(&ok(Tool::Git, root, &["status", "--porcelain"])?),
        worktree(root)?,
    ))
}

fn reset_apply(root: &Path) -> Result {
    ok(Tool::Git, root, &["reset", "-q", "--hard"])?;
    ok(Tool::Git, root, &["clean", "-fdq"])?;
    Ok(())
}

/// Run `apply` with both tools from identical states. Success and conflict
/// results must match C Git's exit code, standard error and state; refusals
/// must both fail and leave identical states.
fn compare_apply(twins: &[tempfile::TempDir; 2], args: &[&str], label: &str) -> Result {
    let mut results = Vec::new();
    for (tool, twin) in [(Tool::Git, &twins[0]), (Tool::Rgit, &twins[1])] {
        let root = twin.path();
        let output = run(tool, root, args)?;
        results.push((output, apply_state(root)?));
        reset_apply(root)?;
    }
    let [(expected, expected_state), (actual, actual_state)] =
        <[_; 2]>::try_from(results).map_err(|_| "two results")?;
    assert_eq!(actual_state, expected_state, "{label} {args:?}");
    let conflicted =
        expected.status.code() == Some(1) && text(&expected.stderr).contains("with conflicts");
    if expected.status.success() || conflicted {
        assert_eq!(
            actual.status.code(),
            expected.status.code(),
            "{label} {args:?}: {actual:?}"
        );
        assert_eq!(
            text(&actual.stderr),
            text(&expected.stderr),
            "{label} {args:?}"
        );
        assert_eq!(text(&actual.stdout), text(&expected.stdout), "{label}");
    } else {
        assert!(!expected.status.success(), "{label} {args:?}");
        assert!(!actual.status.success(), "{label} {args:?}: {actual:?}");
    }
    Ok(())
}

fn both(twins: &[tempfile::TempDir; 2], edit: impl Fn(&Path) -> Result) -> Result {
    for twin in twins {
        edit(twin.path())?;
    }
    Ok(())
}

fn replace_line(root: &Path, from: &str, to: &str, message: &str) -> Result {
    let current = text(&fs::read(root.join("f"))?);
    write(
        root,
        "f",
        current
            .replacen(&format!("\n{from}\n"), &format!("\n{to}\n"), 1)
            .as_bytes(),
    )?;
    commit_all(root, message)
}

// upstream=t4108
#[test]
fn apply_three_way_matches_git() -> Result {
    for hash in HASHES {
        for backend in BACKENDS {
            let Some(twins) = twins(hash, backend, apply_fixture)? else {
                continue;
            };
            let label = format!("{hash} {backend}");
            // Applies directly: the 3-way path still reports C Git's lines.
            compare_apply(&twins, &["apply", "-3", ".git/p.patch"], &label)?;
            compare_apply(&twins, &["apply", "-3", ".git/miss.patch"], &label)?;
            compare_apply(&twins, &["apply", "-3", ".git/noidx.patch"], &label)?;
            both(&twins, |root| replace_line(root, "8", "eight", "other"))?;
            compare_apply(&twins, &["apply", "--3way", ".git/p.patch"], &label)?;
            compare_apply(&twins, &["apply", "--index", "-3", ".git/p.patch"], &label)?;
            compare_apply(&twins, &["apply", "-3", "--cached", ".git/p.patch"], &label)?;
            both(&twins, |root| replace_line(root, "2", "TWO", "conflicting"))?;
            for style in ["merge", "diff3", "zdiff3"] {
                both(&twins, |root| {
                    git(root, &["config", "merge.conflictStyle", style]).map(drop)
                })?;
                compare_apply(&twins, &["apply", "-3", ".git/p.patch"], &label)?;
                compare_apply(
                    &twins,
                    &["apply", "--3way", "--cached", ".git/p.patch"],
                    &label,
                )?;
            }
            both(&twins, |root| {
                git(root, &["config", "--unset", "merge.conflictStyle"]).map(drop)
            })?;
            compare_apply(&twins, &["apply", "-3", "--check", ".git/p.patch"], &label)?;
            // A missing preimage falls back to direct application.
            compare_apply(&twins, &["apply", "-3", ".git/miss.patch"], &label)?;
            compare_apply(&twins, &["apply", "-3", ".git/noidx.patch"], &label)?;
            // The worktree must match the index for touched paths.
            both(&twins, |root| write(root, "f", b"junk\n"))?;
            compare_apply(&twins, &["apply", "-3", ".git/p.patch"], &label)?;
            // An unmerged index is refused before any write.
            both(&twins, |root| {
                let _ = run(Tool::Git, root, &["apply", "-3", ".git/p.patch"])?;
                Ok(())
            })?;
            compare_apply(&twins, &["apply", "-3", ".git/p.patch"], &label)?;
            // Reverse: the postimage blob is the base.
            both(&twins, |root| {
                ok(Tool::Git, root, &["reset", "-q", "--hard", "HEAD~2"])?;
                ok(Tool::Git, root, &["apply", "--index", ".git/p.patch"])?;
                ok(Tool::Git, root, &["commit", "-q", "-m", "applied"])?;
                replace_line(root, "8", "eight", "after")
            })?;
            compare_apply(&twins, &["apply", "-R", "-3", ".git/p.patch"], &label)?;
            compare_apply(
                &twins,
                &["apply", "-R", "-3", "--cached", ".git/p.patch"],
                &label,
            )?;
            // A modified path that is not in the index is refused.
            both(&twins, |root| {
                ok(Tool::Git, root, &["rm", "-q", "--cached", "f"])?;
                Ok(())
            })?;
            compare_apply(&twins, &["apply", "-3", "--cached", ".git/p.patch"], &label)?;
            git(twins[1].path(), &["fsck", "--strict"])?;
            eprintln!("PASS apply --3way {label}");
        }
    }
    Ok(())
}

// upstream=t4108
#[test]
fn apply_three_way_recovers_from_every_publication_cut() -> Result {
    for hash in HASHES {
        for backend in BACKENDS {
            for cached in [false, true] {
                for cut in [
                    "apply.three-way-planned",
                    "apply.journal-published",
                    "checkout.after-leaf",
                    "apply.worktree-published",
                    "apply.index-published",
                ] {
                    if cached && cut == "checkout.after-leaf" {
                        continue;
                    }
                    let Some(twins) = twins(hash, backend, |root| {
                        apply_fixture(root)?;
                        replace_line(root, "2", "TWO", "conflicting")?;
                        replace_line(root, "8", "eight", "other")
                    })?
                    else {
                        continue;
                    };
                    let [reference, root] = [twins[0].path(), twins[1].path()];
                    let mut args = vec!["apply", "-3"];
                    if cached {
                        args.push("--cached");
                    }
                    args.push(".git/p.patch");
                    let first = run(Tool::Rgit, reference, &args)?;
                    assert_eq!(first.status.code(), Some(1), "{first:?}");
                    let expected = apply_state(reference)?;
                    let failed = command(Tool::Rgit, root)
                        .env("RGIT_FAILPOINT", format!("{cut}:error"))
                        .args(&args)
                        .output()?;
                    assert_eq!(failed.status.code(), Some(128), "{cut}: {failed:?}");
                    // The next apply completes a published journal; a cut
                    // before the journal wrote nothing, so it applies anew.
                    let resumed = run(Tool::Rgit, root, &args)?;
                    let journaled = cut != "apply.three-way-planned";
                    assert_eq!(
                        resumed.status.code(),
                        Some(if journaled { 0 } else { 1 }),
                        "{cut}: {resumed:?}"
                    );
                    assert!(!root.join(".git/rgit-apply").exists(), "{cut}");
                    assert_eq!(
                        apply_state(root)?,
                        expected,
                        "{hash} {backend} cached={cached} {cut}"
                    );
                    git(root, &["fsck", "--strict"])?;
                }
            }
            eprintln!("PASS apply --3way cuts {hash} {backend}");
        }
    }
    Ok(())
}

/// `side` holds a commit that becomes empty on `main` (a2), an ordinary
/// commit (add x), a commit that started empty, and another ordinary one.
fn empty_fixture(root: &Path) -> Result {
    write(root, "a", b"1\n")?;
    commit_all(root, "base")?;
    ok(Tool::Git, root, &["checkout", "-q", "-b", "side"])?;
    write(root, "a", b"2\n")?;
    commit_all(root, "a2")?;
    write(root, "x", b"x\n")?;
    commit_all(root, "add x")?;
    ok(
        Tool::Git,
        root,
        &["commit", "-q", "--allow-empty", "-m", "was empty"],
    )?;
    write(root, "y", b"y\n")?;
    commit_all(root, "add y")?;
    ok(Tool::Git, root, &["checkout", "-q", "main"])?;
    write(root, "a", b"2\n")?;
    write(root, "c", b"c\n")?;
    commit_all(root, "a2 and c")
}

fn empty_state(root: &Path) -> Result<String> {
    Ok(format!(
        "{}{}{}merge_msg={} rebasing={} head={}\n",
        text(&ok(
            Tool::Git,
            root,
            &["log", "--format=%H|%s|%an|%ae|%cn|%T", "main~1..HEAD"]
        )?),
        text(&ok(Tool::Git, root, &["status", "--porcelain"])?),
        worktree(root)?,
        root.join(".git/MERGE_MSG").exists(),
        root.join(".git/rebase-merge").exists(),
        text(&ok(
            Tool::Git,
            root,
            &["rev-parse", "--symbolic-full-name", "HEAD"]
        )?)
        .trim(),
    ))
}

fn stopped(root: &Path) -> bool {
    root.join(".git/MERGE_MSG").exists() || root.join(".git/rebase-merge").exists()
}

/// Start a replay and resolve each stop with `--continue` then `--skip`,
/// logging exit codes and states.
fn drive_empty(tool: Tool, root: &Path, command_name: &str, args: &[&str]) -> Result<String> {
    let mut log = String::new();
    let mut start = vec![command_name];
    start.extend_from_slice(args);
    let first = run(tool, root, &start)?;
    log.push_str(&format!(
        "start {:?}\n{}",
        first.status.code(),
        empty_state(root)?
    ));
    for _ in 0..4 {
        if !stopped(root) {
            break;
        }
        for action in ["--continue", "--skip"] {
            if !stopped(root) {
                break;
            }
            let next = run(tool, root, &[command_name, action])?;
            log.push_str(&format!(
                "{action} {:?}\n{}",
                next.status.code(),
                empty_state(root)?
            ));
        }
    }
    Ok(log)
}

fn reset_empty(root: &Path) -> Result {
    ok(Tool::Git, root, &["checkout", "-q", "-f", "main"])?;
    ok(Tool::Git, root, &["reset", "-q", "--hard", "main"])?;
    Ok(())
}

const PICKS: &[&str] = &["side~3", "side~2", "side~1", "side"];

// upstream=t3505
#[test]
fn cherry_pick_empty_modes_match_git() -> Result {
    for hash in HASHES {
        for backend in BACKENDS {
            let Some(twins) = twins(hash, backend, empty_fixture)? else {
                continue;
            };
            for mode in ["--empty=drop", "--empty=keep", "--empty=stop"] {
                let mut args = vec![mode];
                args.extend_from_slice(PICKS);
                let expected = drive_empty(Tool::Git, twins[0].path(), "cherry-pick", &args)?;
                let actual = drive_empty(Tool::Rgit, twins[1].path(), "cherry-pick", &args)?;
                assert_eq!(actual, expected, "{hash} {backend} {mode}");
                both(&twins, reset_empty)?;
            }
            // The stop diagnostic and abort.
            for (tool, twin) in [(Tool::Git, &twins[0]), (Tool::Rgit, &twins[1])] {
                let root = twin.path();
                let output = run(tool, root, &["cherry-pick", "--empty=stop", "side~3"])?;
                assert_eq!(output.status.code(), Some(1), "{tool:?}");
                assert_eq!(
                    text(&output.stderr),
                    "The previous cherry-pick is now empty, possibly due to conflict resolution.\n\
                     If you wish to commit it anyway, use:\n\n    git commit --allow-empty\n\n\
                     Otherwise, please use 'git cherry-pick --skip'\n",
                    "{tool:?}"
                );
                let message = fs::read(root.join(".git/MERGE_MSG"))?;
                assert_eq!(text(&message), "a2\n", "{tool:?}");
                ok(tool, root, &["cherry-pick", "--abort"])?;
            }
            assert_eq!(empty_state(twins[1].path())?, empty_state(twins[0].path())?);
            git(twins[1].path(), &["fsck", "--strict"])?;
            eprintln!("PASS cherry-pick --empty {hash} {backend}");
        }
    }
    Ok(())
}

// upstream=t3424
#[test]
fn rebase_empty_modes_match_git() -> Result {
    for hash in HASHES {
        for backend in BACKENDS {
            let Some(twins) = twins(hash, backend, empty_fixture)? else {
                continue;
            };
            for args in [
                &["--empty=drop", "main"][..],
                &["--empty=keep", "main"],
                &["--empty=stop", "main"],
                &["--empty=ask", "main"],
                &["--no-keep-empty", "--empty=keep", "main"],
                &["-i", "main"],
                &["-i", "--empty=keep", "main"],
                &["-i", "--empty=drop", "main"],
                &["main"],
            ] {
                let mut logs = Vec::new();
                for (tool, twin) in [(Tool::Git, &twins[0]), (Tool::Rgit, &twins[1])] {
                    let root = twin.path();
                    ok(Tool::Git, root, &["checkout", "-q", "-B", "t", "side"])?;
                    logs.push(drive_empty(tool, root, "rebase", args)?);
                    let _ = run(Tool::Git, root, &["rebase", "--abort"])?;
                    reset_empty(root)?;
                }
                assert_eq!(logs[1], logs[0], "{hash} {backend} {args:?}");
            }
            // Skip and abort from the stopped empty commit.
            for action in ["--skip", "--abort"] {
                let mut states = Vec::new();
                for (tool, twin) in [(Tool::Git, &twins[0]), (Tool::Rgit, &twins[1])] {
                    let root = twin.path();
                    ok(Tool::Git, root, &["checkout", "-q", "-B", "t", "side"])?;
                    let stop = run(tool, root, &["rebase", "--empty=stop", "main"])?;
                    assert_eq!(stop.status.code(), Some(1), "{tool:?} {stop:?}");
                    ok(tool, root, &["rebase", action])?;
                    states.push(empty_state(root)?);
                    reset_empty(root)?;
                }
                assert_eq!(states[1], states[0], "{hash} {backend} {action}");
            }
            for (tool, twin) in [(Tool::Git, &twins[0]), (Tool::Rgit, &twins[1])] {
                let root = twin.path();
                ok(Tool::Git, root, &["checkout", "-q", "-B", "t", "main"])?;
                let ask = run(tool, root, &["rebase", "--empty=ask", "side"])?;
                assert!(
                    text(&ask.stderr).starts_with(
                        "warning: --empty=ask is deprecated; use '--empty=stop' instead.\n"
                    ),
                    "{tool:?} {ask:?}"
                );
                assert!(ask.status.success(), "{tool:?} {ask:?}");
                reset_empty(root)?;
                let bad = run(tool, root, &["rebase", "--empty=bogus", "side"])?;
                assert_eq!(bad.status.code(), Some(128), "{tool:?}");
                assert_eq!(
                    text(&bad.stderr),
                    "fatal: unrecognized empty type 'bogus'; valid values are \"drop\", \"keep\", and \"stop\".\n"
                );
            }
            git(twins[1].path(), &["fsck", "--strict"])?;
            eprintln!("PASS rebase --empty {hash} {backend}");
        }
    }
    Ok(())
}

// upstream=t3505
#[test]
fn empty_mode_arguments_match_git() -> Result {
    let fixture = tempfile::tempdir()?;
    let root = fixture.path();
    init(root, "sha1", "files")?;
    empty_fixture(root)?;
    for args in [
        &["cherry-pick", "--empty=bogus", "side"][..],
        &["revert", "--empty=drop", "HEAD"],
    ] {
        let expected = run(Tool::Git, root, args)?;
        let actual = run(Tool::Rgit, root, args)?;
        assert_eq!(actual.status.code(), expected.status.code(), "{args:?}");
        assert!(!root.join(".git/MERGE_MSG").exists());
    }
    let before = empty_state(root)?;
    let output = run(
        Tool::Rgit,
        root,
        &["cherry-pick", "--empty=keep", "--continue"],
    )?;
    assert!(!output.status.success());
    assert_eq!(empty_state(root)?, before);
    Ok(())
}

// upstream=t3505
#[test]
fn empty_mode_stops_recover_from_every_cut() -> Result {
    for hash in HASHES {
        for backend in BACKENDS {
            for (name, args, cut, resume) in [
                (
                    "cherry-pick",
                    &["--empty=stop", "side~3", "side~2"][..],
                    "integration.stopped",
                    "--skip",
                ),
                (
                    "cherry-pick",
                    &["--empty=keep", "side~3", "side~2"],
                    "integration.after-index",
                    "--continue",
                ),
                (
                    "cherry-pick",
                    &["--empty=keep", "side~3", "side~2"],
                    "integration.after-ref",
                    "--continue",
                ),
                (
                    "rebase",
                    &["--empty=stop", "main"],
                    "integration.stopped",
                    "--continue",
                ),
                (
                    "rebase",
                    &["--empty=keep", "main"],
                    "integration.after-index",
                    "--continue",
                ),
            ] {
                let Some(twins) = twins(hash, backend, |root| {
                    empty_fixture(root)?;
                    ok(Tool::Git, root, &["checkout", "-q", "-B", "t", "side"])?;
                    if name == "cherry-pick" {
                        ok(Tool::Git, root, &["checkout", "-q", "main"])?;
                    }
                    Ok(())
                })?
                else {
                    continue;
                };
                let [reference, root] = [twins[0].path(), twins[1].path()];
                let expected_log = drive_empty(Tool::Rgit, reference, name, args)?;
                let expected = empty_state(reference)?;
                let mut start = vec![name];
                start.extend_from_slice(args);
                let failed = command(Tool::Rgit, root)
                    .env("RGIT_FAILPOINT", format!("{cut}:error"))
                    .args(&start)
                    .output()?;
                assert_eq!(failed.status.code(), Some(128), "{cut}: {failed:?}");
                for _ in 0..6 {
                    if !root.join(".git/rgit-integration").exists() {
                        break;
                    }
                    let _ = run(Tool::Rgit, root, &[name, resume])?;
                }
                assert!(!stopped(root), "{name} {cut}");
                assert_eq!(
                    empty_state(root)?,
                    expected,
                    "{hash} {backend} {name} {cut}\n{expected_log}"
                );
                git(root, &["fsck", "--strict"])?;
            }
            // A cut between recording the stop's drop and advancing.
            let Some(twins) = twins(hash, backend, |root| {
                empty_fixture(root)?;
                ok(Tool::Git, root, &["checkout", "-q", "-B", "t", "side"])?;
                Ok(())
            })?
            else {
                continue;
            };
            let [reference, root] = [twins[0].path(), twins[1].path()];
            drive_empty(Tool::Rgit, reference, "rebase", &["--empty=stop", "main"])?;
            let expected = empty_state(reference)?;
            let stop = run(Tool::Rgit, root, &["rebase", "--empty=stop", "main"])?;
            assert_eq!(stop.status.code(), Some(1));
            let failed = command(Tool::Rgit, root)
                .env("RGIT_FAILPOINT", "integration.empty-before-drop:error")
                .args(["rebase", "--continue"])
                .output()?;
            assert_eq!(failed.status.code(), Some(128), "{failed:?}");
            ok(Tool::Rgit, root, &["rebase", "--continue"])?;
            assert_eq!(empty_state(root)?, expected, "{hash} {backend} drop cut");
            eprintln!("PASS --empty cuts {hash} {backend}");
        }
    }
    Ok(())
}

/// A fixture whose tracked file `mapped` (the gate's target) differs from
/// HEAD~1, with a patch that changes it, a side commit to cherry-pick and a
/// branch to rebase onto.
#[cfg(target_os = "macos")]
fn apfs_fixture(root: &Path) -> Result<Vec<u8>> {
    let old_bytes = vec![b'A'; 8192];
    write(root, "mapped", &vec![b'Z'; 8192])?;
    write(root, "f", b"1\n2\n3\n")?;
    commit_all(root, "base")?;
    ok(Tool::Git, root, &["checkout", "-q", "-b", "side"])?;
    write(root, "x", b"x\n")?;
    commit_all(root, "side")?;
    ok(Tool::Git, root, &["checkout", "-q", "main"])?;
    write(root, "mapped", &old_bytes)?;
    commit_all(root, "main")?;
    write(root, "mapped", &vec![b'B'; 8192])?;
    let patch = ok(Tool::Git, root, &["diff"])?;
    fs::write(root.join(".git/mapped.patch"), patch)?;
    ok(Tool::Git, root, &["reset", "-q", "--hard"])?;
    Ok(old_bytes)
}

#[cfg(target_os = "macos")]
#[test]
fn native_apfs_orphan_apply_and_empty_modes_refuse_stale_mapped_bytes() -> Result {
    let helper =
        Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/lifecycle_support/apfs_write_gate.py");
    let rgit = env!("CARGO_BIN_EXE_rgit");
    let commands: [&[&str]; 6] = [
        &["switch", "--orphan", "s"],
        &["checkout", "--orphan", "o", "HEAD~1"],
        &["apply", "-3", ".git/mapped.patch"],
        &["apply", "-3", "--index", ".git/mapped.patch"],
        &["cherry-pick", "--empty=stop", "side"],
        &["rebase", "--empty=stop", "side"],
    ];
    for hash in HASHES {
        for backend in BACKENDS {
            for phase in ["live", "final-unmap"] {
                let fixture = tempfile::tempdir()?;
                let root = fixture.path();
                if !init(root, hash, backend)? {
                    continue;
                }
                let old_bytes = apfs_fixture(root)?;
                let head = text(&ok(Tool::Git, root, &["rev-parse", "HEAD"])?);
                let index = fs::read(root.join(".git/index"))?;
                let mut gate = Command::new("python3");
                gate.arg(&helper).arg(root).arg(phase);
                for args in commands {
                    gate.arg("::command::")
                        .arg(rgit)
                        .arg("-C")
                        .arg(root)
                        .args(args);
                }
                let output = gate.output()?;
                assert!(output.status.success(), "{output:?}");
                let evidence = text(&output.stdout);
                if evidence.contains("STATUS SKIP") && std::env::var_os("CI").is_none() {
                    eprintln!("{evidence}");
                    continue;
                }
                assert!(evidence.contains("STATUS PASS APFS"), "{evidence}");
                // Every command refuses: the mapped bytes are a local change.
                assert_eq!(
                    evidence
                        .lines()
                        .filter(|line| line.starts_with("RESULT 128 "))
                        .count(),
                    commands.len(),
                    "{evidence}"
                );
                assert_eq!(
                    fs::read(root.join("mapped"))?,
                    old_bytes.iter().map(|byte| byte ^ 1).collect::<Vec<_>>()
                );
                assert_eq!(fs::read(root.join(".git/index"))?, index);
                assert_eq!(text(&ok(Tool::Git, root, &["rev-parse", "HEAD"])?), head);
                assert_eq!(
                    text(&ok(Tool::Git, root, &["symbolic-ref", "HEAD"])?),
                    "refs/heads/main\n"
                );
                for leftover in [
                    "rgit-apply",
                    "rgit-integration",
                    "checkout-projection.rgit",
                    "MERGE_MSG",
                    "rebase-merge",
                ] {
                    assert!(!root.join(".git").join(leftover).exists(), "{leftover}");
                }
                git(root, &["fsck", "--strict"])?;
                eprintln!("PASS native APFS orphan/apply/empty {hash} {backend} {phase}");
            }
        }
    }
    Ok(())
}

#[cfg(not(target_os = "macos"))]
#[test]
fn native_apfs_orphan_apply_and_empty_modes_refuse_stale_mapped_bytes() {
    eprintln!("SKIP orphan/apply -3/--empty live/final-unmap requires native APFS");
}
